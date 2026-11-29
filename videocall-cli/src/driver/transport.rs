/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */
//! The transport actor: one task that owns every relay connection
//! ([`crate::session::Link`]), over WebTransport or WebSocket, the room
//! tokens they open with, and where outbound media goes.
//!
//! The core opens one connection per candidate at once, all with the same
//! token, and reconnects with the token it holds while it is valid, so a
//! token stays here after an open (only the newest [`MAX_TOKENS`] are
//! kept).
//!
//! The mailbox ([`TransportMsg`]) is unbounded: only the driver's steps and
//! the meeting-api actor (one token per fetch) write to it, never the
//! network, and every message is handled without waiting on the network.
//! Packets the driver sends go to a link's own bounded writer queues with
//! `try_send` and drop when full.
//!
//! Outbound media never passes through this mailbox: the capture daemons
//! write into two bounded queues ([`MEDIA_AUDIO_QUEUE`], [`MEDIA_VIDEO_QUEUE`])
//! that two forwarder tasks drain into whichever connection is routed (a
//! `watch` the actor updates), dropping when a writer queue is full.
//!
//! Each link reports `Opened`, `Closed` and `Failed` to the driver itself. A
//! connection asked of an actor that is gone fails at once instead of
//! leaving the core waiting.

use std::collections::HashMap;

use secrecy::SecretString;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tracing::{debug, warn};
use videocall_core::model::{
    Candidate, ConnectionId, Delivery, Event, RelayIndex, TransportChange, TransportKind,
};

use super::keyframe::KeyframePacer;
use super::{EventSender, Input};
use crate::producers::EncodedVideo;
use crate::relays::{self, Relays};
use crate::session::websocket::KeyframeRequest;
use crate::session::{self, ConnectionQueues, InboundTx, Link, LinkConfig};

/// Room tokens kept for connections not yet opened.
const MAX_TOKENS: usize = 4;
/// Encoded microphone packets waiting for the route.
pub const MEDIA_AUDIO_QUEUE: usize = 64;
/// Encoded camera frames waiting for the route.
pub const MEDIA_VIDEO_QUEUE: usize = 32;

/// What connections need to know.
#[derive(Clone)]
pub struct TransportConfig {
    /// Every candidate's URL.
    pub relays: Relays,
    pub insecure_skip_verify: bool,
    pub keylog: bool,
    /// Asks the camera's encoder for a keyframe, or `None`: the bare ask.
    /// The actor puts one [`KeyframePacer`] in front of it, shared by the
    /// video forwarder and every WebSocket writer.
    pub keyframe: Option<KeyframeRequest>,
}

/// The transport actor's mailbox.
#[derive(Debug)]
pub enum TransportMsg {
    /// meeting-api admitted us as this user.
    SetUser(String),
    /// A room token for the connection that asks for `request`.
    Token {
        request: u32,
        token: SecretString,
    },
    Open {
        connection: ConnectionId,
        relay: RelayIndex,
        transport: TransportKind,
        token_request: u32,
    },
    Close(ConnectionId),
    Send {
        connection: ConnectionId,
        bytes: Vec<u8>,
        delivery: Delivery,
    },
    /// Outbound media goes here from now on; `None` drops it.
    Route(Option<ConnectionId>),
    /// Close everything and answer when done.
    Shutdown(oneshot::Sender<()>),
}

/// The handle. Cheap to clone; every method only sends.
#[derive(Clone)]
pub struct TransportHandle {
    mailbox: mpsc::UnboundedSender<TransportMsg>,
    events: EventSender,
    /// Into the forwarders (see the module docs).
    pub media_audio: mpsc::Sender<Vec<u8>>,
    pub media_video: mpsc::Sender<EncodedVideo>,
}

impl TransportHandle {
    /// Starts the actor. Inbound packets go to `inbound`, connection
    /// changes to `events`.
    pub fn spawn(mut config: TransportConfig, inbound: InboundTx, events: EventSender) -> Self {
        config.keyframe = config
            .keyframe
            .map(|ask| KeyframePacer::new(ask).into_request());
        let proxies = relays::proxy_variables();
        if !proxies.is_empty() {
            warn!(
                "{} set, but proxies are not supported: connecting to the relays directly",
                proxies.join(", ")
            );
        }
        let (mailbox, rx) = mpsc::unbounded_channel();
        let (route, route_rx) = watch::channel(None);
        let (media_audio, audio_rx) = mpsc::channel(MEDIA_AUDIO_QUEUE);
        let (media_video, video_rx) = mpsc::channel(MEDIA_VIDEO_QUEUE);
        let mut forwarders = JoinSet::new();
        forwarders.spawn(forward_audio(audio_rx, route_rx.clone()));
        forwarders.spawn(forward_video(video_rx, route_rx, config.keyframe.clone()));
        let actor = Actor {
            config,
            user_id: None,
            tokens: HashMap::new(),
            links: HashMap::new(),
            closing: JoinSet::new(),
            route,
            forwarders,
            inbound,
            events: events.clone(),
        };
        tokio::spawn(actor.run(rx));
        Self {
            mailbox,
            events,
            media_audio,
            media_video,
        }
    }

    fn send_msg(&self, msg: TransportMsg) -> bool {
        self.mailbox.send(msg).is_ok()
    }

    pub fn set_user(&self, user_id: &str) {
        self.send_msg(TransportMsg::SetUser(user_id.to_string()));
    }

    pub fn token(&self, request: u32, token: SecretString) {
        self.send_msg(TransportMsg::Token { request, token });
    }

    /// Opens a connection; it reports as `Event::Transport`.
    pub fn open(
        &self,
        connection: ConnectionId,
        relay: RelayIndex,
        transport: TransportKind,
        token_request: u32,
    ) {
        let sent = self.send_msg(TransportMsg::Open {
            connection,
            relay,
            transport,
            token_request,
        });
        if !sent {
            // A dead actor still answers.
            report(
                &self.events,
                connection,
                TransportChange::Failed { fatal: false },
            );
        }
    }

    pub fn close(&self, connection: ConnectionId) {
        self.send_msg(TransportMsg::Close(connection));
    }

    pub fn send(&self, connection: ConnectionId, bytes: Vec<u8>, delivery: Delivery) {
        if !self.send_msg(TransportMsg::Send {
            connection,
            bytes,
            delivery,
        }) {
            debug!("transport gone; packet dropped");
        }
    }

    pub fn route(&self, connection: Option<ConnectionId>) {
        self.send_msg(TransportMsg::Route(connection));
    }

    /// Closes every connection (each one bounded, see [`Link::closed`]).
    pub async fn shutdown(&self) {
        let (done, wait) = oneshot::channel();
        if self.send_msg(TransportMsg::Shutdown(done)) {
            let _ = wait.await;
        }
    }
}

fn report(events: &EventSender, connection: ConnectionId, change: TransportChange) {
    let events = events.clone();
    tokio::spawn(async move { events.send(Event::Transport { connection, change }).await });
}

/// Forwards encoded audio to whichever connection is routed; drops it
/// when none is, or when the writer queue is full.
async fn forward_audio(
    mut media: mpsc::Receiver<Vec<u8>>,
    route: watch::Receiver<Option<ConnectionQueues>>,
) {
    while let Some(bytes) = media.recv().await {
        let queues = route.borrow().clone();
        if let Some(queues) = queues {
            let _ = queues.audio.try_send(bytes);
        }
    }
}

/// Whether camera frames may pass on: after one is dropped, the deltas
/// that follow cannot decode, so they are dropped too until a keyframe.
#[derive(Debug, Default)]
struct VideoGate {
    skipping: bool,
}

impl VideoGate {
    /// May a frame (a keyframe if `key`) go on?
    fn admit(&mut self, key: bool) -> bool {
        if self.skipping && !key {
            return false;
        }
        self.skipping = false;
        true
    }

    /// A frame was dropped. True when this opens the hole: ask the encoder
    /// for a keyframe once per hole, not per frame (and the pacer spaces
    /// the asks: a keyframe dropped too opens a new hole).
    fn dropped(&mut self) -> bool {
        !std::mem::replace(&mut self.skipping, true)
    }
}

/// Forwards encoded camera frames to whichever connection is routed. A
/// frame dropped here opens a hole: the deltas after it are dropped until
/// a keyframe comes, so a peer never gets a delta whose reference it
/// lacks. Only a drop at a routed writer queue asks the encoder (through
/// the pacer): with nothing routed every forced keyframe would drop too,
/// and the election that routes again forces one (`ForceKeyframe`).
async fn forward_video(
    mut media: mpsc::Receiver<EncodedVideo>,
    route: watch::Receiver<Option<ConnectionQueues>>,
    keyframe: Option<KeyframeRequest>,
) {
    let mut gate = VideoGate::default();
    while let Some(frame) = media.recv().await {
        if !gate.admit(frame.key) {
            continue;
        }
        let queues = route.borrow().clone();
        let Some(queues) = queues else {
            gate.dropped();
            continue;
        };
        if queues.video.try_send(frame).is_err() && gate.dropped() {
            if let Some(keyframe) = &keyframe {
                keyframe();
            }
        }
    }
}

struct Actor {
    config: TransportConfig,
    user_id: Option<String>,
    /// Room tokens by the request id the core gave them.
    tokens: HashMap<u32, SecretString>,
    links: HashMap<ConnectionId, Link>,
    closing: JoinSet<()>,
    /// The routed connection's writer queues.
    route: watch::Sender<Option<ConnectionQueues>>,
    forwarders: JoinSet<()>,
    inbound: InboundTx,
    events: EventSender,
}

impl Actor {
    async fn run(mut self, mut mailbox: mpsc::UnboundedReceiver<TransportMsg>) {
        while let Some(msg) = mailbox.recv().await {
            match msg {
                TransportMsg::SetUser(user_id) => self.user_id = Some(user_id),
                TransportMsg::Token { request, token } => self.keep_token(request, token),
                TransportMsg::Open {
                    connection,
                    relay,
                    transport,
                    token_request,
                } => self.open(connection, relay, transport, token_request).await,
                TransportMsg::Close(connection) => {
                    if let Some(link) = self.links.remove(&connection) {
                        self.closing.spawn(link.closed());
                    }
                    while self.closing.try_join_next().is_some() {}
                }
                TransportMsg::Send {
                    connection,
                    bytes,
                    delivery,
                } => self.send(connection, bytes, delivery),
                TransportMsg::Route(connection) => {
                    let queues = connection
                        .and_then(|id| self.links.get(&id))
                        .map(|link| link.queues.clone());
                    self.route.send_replace(queues);
                }
                TransportMsg::Shutdown(done) => {
                    self.shutdown().await;
                    let _ = done.send(());
                    return;
                }
            }
        }
        // Every handle is gone: close anyway.
        self.shutdown().await;
    }

    fn keep_token(&mut self, request: u32, token: SecretString) {
        self.tokens.insert(request, token);
        // Only the newest few can still be opened.
        if self.tokens.len() > MAX_TOKENS {
            if let Some(oldest) = self.tokens.keys().min().copied() {
                self.tokens.remove(&oldest);
            }
        }
    }

    async fn open(
        &mut self,
        connection: ConnectionId,
        relay: RelayIndex,
        transport: TransportKind,
        token_request: u32,
    ) {
        // The core forgets a connection that closed or failed on its own
        // without asking us to close it; drop those here.
        self.links.retain(|_, link| !link.is_finished());
        // Every candidate of an attempt, and later attempts, use it.
        let token = self.tokens.get(&token_request).cloned();
        let candidate = Candidate { relay, transport };
        let Some(relay_url) = self.config.relays.url(candidate).cloned() else {
            let text = format!("no --url for relay {} over {transport:?}", relay.0);
            warn!("{text}");
            self.events.input(Input::Failure(text)).await;
            report(
                &self.events,
                connection,
                TransportChange::Failed { fatal: true },
            );
            return;
        };
        let (Some(token), Some(user_id)) = (token, self.user_id.clone()) else {
            warn!(
                "connection {}: no room token for request {token_request}",
                connection.0
            );
            report(
                &self.events,
                connection,
                TransportChange::Failed { fatal: false },
            );
            return;
        };
        let link = session::open(
            connection,
            transport,
            LinkConfig {
                relay_url,
                keyframe: self.config.keyframe.clone(),
                user_id,
                insecure_skip_verify: self.config.insecure_skip_verify,
                keylog: self.config.keylog,
            },
            token,
            self.events.clone(),
            self.inbound.clone(),
        );
        self.links.insert(connection, link);
    }

    fn send(&mut self, connection: ConnectionId, bytes: Vec<u8>, delivery: Delivery) {
        let Some(link) = self.links.get(&connection) else {
            debug!("connection {} is gone; packet dropped", connection.0);
            return;
        };
        let sent = match delivery {
            Delivery::Reliable => link.queues.send_control(bytes),
            Delivery::Datagram => link.queues.send_datagram(bytes),
        };
        if !sent {
            debug!("connection {}: {delivery:?} queue full", connection.0);
        }
    }

    async fn shutdown(&mut self) {
        self.route.send_replace(None);
        self.forwarders.abort_all();
        self.tokens.clear();
        for (_, link) in self.links.drain() {
            self.closing.spawn(link.closed());
        }
        while self.closing.join_next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::keyframe::KeyframePacer;
    use crate::driver::queue;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// A frame the forwarder drops opens a hole: one keyframe
    /// request, and the deltas behind it wait for the keyframe.
    #[test]
    fn a_dropped_frame_asks_for_one_keyframe_and_skips_its_deltas() {
        let mut gate = VideoGate::default();
        assert!(gate.admit(true));
        assert!(gate.admit(false));
        assert!(gate.dropped(), "the first drop asks");
        assert!(!gate.admit(false), "a delta after the hole");
        assert!(!gate.admit(false));
        assert!(gate.admit(true), "the keyframe closes it");
        assert!(gate.admit(false));
        assert!(gate.dropped());
        assert!(!gate.dropped(), "once per hole");
    }

    /// A link whose writer queue is `video`, routed in place of a real one.
    fn routed(video: mpsc::Sender<EncodedVideo>) -> ConnectionQueues {
        let (events, _rx) = queue();
        let (inbound, _inbound_rx) = session::inbound_queue();
        let mut link = session::open(
            ConnectionId(1),
            TransportKind::WebSocket,
            LinkConfig {
                relay_url: "ws://127.0.0.1:9".parse().expect("url"),
                keyframe: None,
                user_id: "me".into(),
                insecure_skip_verify: false,
                keylog: false,
            },
            SecretString::from("t"),
            events,
            inbound,
        );
        // Only the queues matter: route into a fresh channel instead.
        link.queues.video = video;
        link.queues.clone()
    }

    fn frame(tag: u8, key: bool) -> EncodedVideo {
        EncodedVideo {
            bytes: vec![tag],
            key,
        }
    }

    /// Counts the asks that reach the encoder, through the call's pacer.
    fn paced_counter() -> (KeyframeRequest, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        let pacer = KeyframePacer::new(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        (pacer.into_request(), asked)
    }

    /// Nothing routed (a reconnect): frames drop without asking, since the
    /// election that routes again forces a keyframe. Routed, the delta
    /// before the next keyframe stays out.
    #[tokio::test]
    async fn the_forwarder_does_not_ask_while_nothing_is_routed() {
        let (keyframe, asked) = paced_counter();
        let (media, media_rx) = mpsc::channel(8);
        let (route, route_rx) = watch::channel(None);
        let forwarder = tokio::spawn(forward_video(media_rx, route_rx, Some(keyframe)));
        // Minutes of reconnecting, in which every forced keyframe dropped.
        for tag in 0..100 {
            media.send(frame(tag, tag % 2 == 0)).await.expect("send");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(asked.load(Ordering::SeqCst), 0, "no route, no asks");
        let (video_tx, mut video_rx) = mpsc::channel(8);
        route.send_replace(Some(routed(video_tx)));
        media.send(frame(101, false)).await.expect("send");
        media.send(frame(102, true)).await.expect("send");
        media.send(frame(103, false)).await.expect("send");
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut got = Vec::new();
        while let Ok(frame) = video_rx.try_recv() {
            got.push(frame.bytes[0]);
        }
        assert_eq!(got, [102, 103], "the delta before the keyframe stays out");
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        forwarder.abort();
    }

    /// Routed to a writer queue that stays full: an encoder that answers
    /// every ask sends only keyframes, each dropped, each a new hole. The
    /// pacer lets one ask through per spacing, not one per frame.
    #[tokio::test]
    async fn a_full_writer_queue_asks_at_the_paced_rate() {
        let (keyframe, asked) = paced_counter();
        let (media, media_rx) = mpsc::channel(8);
        let (video_tx, _video_rx) = mpsc::channel(1);
        let (_route, route_rx) = watch::channel(Some(routed(video_tx)));
        let forwarder = tokio::spawn(forward_video(media_rx, route_rx, Some(keyframe)));
        let start = std::time::Instant::now();
        for tag in 0..100 {
            media.send(frame(tag, true)).await.expect("send");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let spacing = videocall_rate_control::client::camera::KEYFRAME_REQUEST_SPACING_MS;
        let paced = (start.elapsed().as_secs_f64() * 1000.0 / spacing) as usize + 1;
        let asks = asked.load(Ordering::SeqCst);
        assert!((1..=paced).contains(&asks), "{asks} asks, at most {paced}");
        forwarder.abort();
    }

    fn transport() -> (TransportHandle, mpsc::Receiver<Input>) {
        let (events, rx) = queue();
        let (inbound, _inbound_rx) = session::inbound_queue();
        let handle = TransportHandle::spawn(
            TransportConfig {
                relays: Relays::single("https://relay.invalid/".parse().expect("url"))
                    .expect("relays"),
                insecure_skip_verify: false,
                keylog: false,
                keyframe: None,
            },
            inbound,
            events,
        );
        (handle, rx)
    }

    async fn next(rx: &mut mpsc::Receiver<Input>) -> Option<Input> {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .ok()
            .flatten()
    }

    const FAILED: TransportChange = TransportChange::Failed { fatal: false };

    /// Without a token the connection fails at once, never hangs.
    #[tokio::test]
    async fn an_open_without_a_token_fails() {
        let (transport, mut rx) = transport();
        transport.set_user("me@x");
        transport.open(
            ConnectionId(1),
            RelayIndex(0),
            TransportKind::WebTransport,
            9,
        );
        assert_eq!(
            next(&mut rx).await,
            Some(Input::Event(Event::Transport {
                connection: ConnectionId(1),
                change: FAILED
            }))
        );
    }

    /// Only a candidate without a `--url` is refused, and for good.
    #[tokio::test]
    async fn an_unknown_candidate_fails_fatally() {
        let (transport, mut rx) = transport();
        transport.set_user("me@x");
        transport.open(ConnectionId(3), RelayIndex(0), TransportKind::WebSocket, 1);
        assert!(matches!(next(&mut rx).await, Some(Input::Failure(_))));
        assert_eq!(
            next(&mut rx).await,
            Some(Input::Event(Event::Transport {
                connection: ConnectionId(3),
                change: TransportChange::Failed { fatal: true }
            }))
        );
    }

    /// A connection asked of an actor that is gone fails too.
    #[tokio::test]
    async fn a_gone_actor_still_answers() {
        let (transport, mut rx) = transport();
        transport.shutdown().await;
        transport.open(
            ConnectionId(2),
            RelayIndex(0),
            TransportKind::WebTransport,
            1,
        );
        assert_eq!(
            next(&mut rx).await,
            Some(Input::Event(Event::Transport {
                connection: ConnectionId(2),
                change: FAILED
            }))
        );
    }
}
