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

//! One connection to the relay, over WebTransport or (when UDP is blocked)
//! WebSocket ([`websocket`]): the mechanics, none of the decisions.
//!
//! Which connection to open, when to retry, when to send a heartbeat and
//! when a link counts as lost are the client core's (`videocall-core`)
//! calls; the [`driver`](crate::driver) asks for them. What lives here:
//!
//! - Every inbound uni stream and datagram is read as soon as it arrives and
//!   handed on with `try_send`. A full inbound queue drops packets here
//!   instead of leaving streams unread, so a slow consumer never stalls the
//!   relay's writer (which would make it drop media and send CONGESTION to
//!   every publisher in the room).
//! - One writer per connection sends control before audio before video, and
//!   opens one uni stream per packet like every other client.
//! - Our own RTT echoes are timed the moment they arrive, so queueing delay
//!   in the pipeline never reads as network delay.

pub mod connect;
pub mod packets;
pub mod websocket;

use crate::producers::EncodedVideo;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use protobuf::Message;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};
use videocall_core::model::{ConnectionId, Event, TransportChange, TransportKind};
use videocall_types::protos::media_packet::media_packet::MediaType;
use videocall_types::protos::media_packet::MediaPacket;
use videocall_types::protos::packet_wrapper::packet_wrapper::PacketType;
use videocall_types::protos::packet_wrapper::PacketWrapper;

use crate::driver::EventSender;
use connect::ConnectError;

/// Largest inbound uni stream we read: the relay's own frame limit.
pub const MAX_INBOUND_PACKET: usize = 4_000_000;
/// Inbound packets buffered between the readers and the driver.
pub const INBOUND_QUEUE: usize = 1024;
/// Bytes the inbound queue may hold. 1024 packets of up to 4 MB would be
/// 4 GB; a second of 1080p video from a dozen peers is well under this.
pub const INBOUND_BYTE_BUDGET: usize = 64 * 1024 * 1024;
/// Largest packet that is not video. Audio frames are a few hundred bytes;
/// heartbeats and meeting events less.
pub const MAX_NON_VIDEO_PACKET: usize = 64 * 1024;
/// How long one inbound stream may take to arrive in full. Generous: a
/// large keyframe on a slow, lossy 200 ms+ link can take seconds.
pub const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Handshake budget per connection. A QUIC + HTTP/3 handshake is a few
/// round trips; this covers many retransmissions at 500 ms RTT.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Writes allowed in flight at once. Past this the writer waits, its
/// queues fill, and producers drop frames instead of piling up memory.
pub const MAX_INFLIGHT_WRITES: usize = 64;
/// Grace for the close frame to leave on a graceful close.
pub const CLOSE_LINGER: Duration = Duration::from_secs(1);
/// Queue sizes into one connection's writer.
const CONTROL_QUEUE: usize = 256;
const AUDIO_QUEUE: usize = 64;
const VIDEO_QUEUE: usize = 32;
const DATAGRAM_QUEUE: usize = 16;

fn clock_start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Milliseconds on a process-wide monotonic clock.
pub fn mono_ms() -> f64 {
    clock_start().elapsed().as_secs_f64() * 1000.0
}

/// `at` on the [`mono_ms`] clock, in whole milliseconds (0 before it
/// started). The screen's slots carry times on this clock.
pub fn mono_ms_at(at: Instant) -> u64 {
    at.saturating_duration_since(clock_start()).as_millis() as u64
}

/// Milliseconds on the wall clock (heartbeat timestamps).
pub fn wall_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// The longest round trip counted as a sample, the browser's: an echo
/// later than this is from a probe the link sat on, not a measurement.
pub const MAX_RTT_SAMPLE_MS: f64 = 10_000.0;

/// An RTT sample in whole milliseconds, if `sent_ms` (our monotonic clock,
/// read back from an echo) gives a plausible one.
pub fn rtt_sample_ms(sent_ms: f64) -> Option<u32> {
    let sample = mono_ms() - sent_ms;
    (sample.is_finite() && (0.0..MAX_RTT_SAMPLE_MS).contains(&sample))
        .then(|| sample.round() as u32)
}

/// The readers' end of the inbound queue, shared by every connection.
#[derive(Clone)]
pub struct InboundTx {
    tx: mpsc::Sender<(ConnectionId, PacketWrapper)>,
    dropped: Arc<AtomicU64>,
    /// Payload bytes waiting in the queue; see [`INBOUND_BYTE_BUDGET`].
    queued: Arc<AtomicUsize>,
}

/// The driver's end of the inbound queue.
pub struct InboundRx {
    rx: mpsc::Receiver<(ConnectionId, PacketWrapper)>,
    queued: Arc<AtomicUsize>,
}

/// A bounded inbound queue: [`INBOUND_QUEUE`] packets and
/// [`INBOUND_BYTE_BUDGET`] bytes.
pub fn inbound_queue() -> (InboundTx, InboundRx) {
    inbound_queue_with(INBOUND_QUEUE)
}

fn inbound_queue_with(capacity: usize) -> (InboundTx, InboundRx) {
    let (tx, rx) = mpsc::channel(capacity);
    let queued = Arc::new(AtomicUsize::new(0));
    (
        InboundTx {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
            queued: queued.clone(),
        },
        InboundRx { rx, queued },
    )
}

/// Only video (camera or screen) may be large.
fn is_video(packet: &PacketWrapper) -> bool {
    packet.packet_type.enum_value() == Ok(PacketType::MEDIA)
        && MediaPacket::parse_from_bytes(&packet.data).is_ok_and(|media| {
            matches!(
                media.media_type.enum_value(),
                Ok(MediaType::VIDEO | MediaType::SCREEN)
            )
        })
}

impl InboundTx {
    /// Never waits: a full queue (by count or bytes) drops the packet and
    /// counts it. Oversized non-video packets are dropped unread.
    pub fn offer(&self, connection: ConnectionId, data: &[u8]) {
        let Ok(packet) = PacketWrapper::parse_from_bytes(data) else {
            debug!("dropping an inbound payload that is not a PacketWrapper");
            return;
        };
        let len = packet.data.len();
        // The MediaPacket parse only runs for the rare large packet.
        if len > MAX_NON_VIDEO_PACKET && !is_video(&packet) {
            debug!("dropping a {len}-byte packet that is not video");
            return;
        }
        let before = self.queued.fetch_add(len, Ordering::Relaxed);
        let queued = before.saturating_add(len) <= INBOUND_BYTE_BUDGET
            && self.tx.try_send((connection, packet)).is_ok();
        if !queued {
            self.queued.fetch_sub(len, Ordering::Relaxed);
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() {
                warn!("inbound queue full: {dropped} packets dropped so far");
            }
        }
    }

    /// Packets dropped because the driver fell behind.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl InboundRx {
    /// The next packet and the connection it came on.
    pub async fn recv(&mut self) -> Option<(ConnectionId, PacketWrapper)> {
        let item = self.rx.recv().await;
        if let Some((_, packet)) = &item {
            self.queued.fetch_sub(packet.data.len(), Ordering::Relaxed);
        }
        item
    }
}

/// Senders into one connection's writer. Producers `try_send` and drop on a
/// full queue.
#[derive(Clone, Debug)]
pub struct ConnectionQueues {
    control: mpsc::Sender<Vec<u8>>,
    /// Encoded microphone packets.
    pub audio: mpsc::Sender<Vec<u8>>,
    /// Encoded camera frames.
    pub video: mpsc::Sender<EncodedVideo>,
    datagram: mpsc::Sender<Vec<u8>>,
}

impl ConnectionQueues {
    /// A small control packet on a reliable stream, ahead of media. False if
    /// the queue is full or the connection is gone.
    pub fn send_control(&self, bytes: Vec<u8>) -> bool {
        self.control.try_send(bytes).is_ok()
    }

    /// A datagram (RTT probes). False if it was dropped.
    pub fn send_datagram(&self, bytes: Vec<u8>) -> bool {
        self.datagram.try_send(bytes).is_ok()
    }
}

struct Queues {
    control: mpsc::Receiver<Vec<u8>>,
    audio: mpsc::Receiver<Vec<u8>>,
    video: mpsc::Receiver<EncodedVideo>,
}

/// What one connection needs to know.
#[derive(Clone)]
pub struct LinkConfig {
    /// The relay's URL for this transport (path and query are replaced).
    pub relay_url: url::Url,
    /// Asks the encoder for a keyframe when a WebSocket writer dropped
    /// video. `None` when nothing encodes.
    pub keyframe: Option<websocket::KeyframeRequest>,
    /// Our user id: RTT echoes carry it.
    pub user_id: String,
    pub insecure_skip_verify: bool,
    /// NSS key log to `SSLKEYLOGFILE`, for debugging.
    pub keylog: bool,
}

/// A connection the driver opened: its writer queues and a way to close it.
pub struct Link {
    /// Into its writer.
    pub queues: ConnectionQueues,
    close: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Link {
    /// Asks the connection to close gracefully. It reports
    /// [`TransportChange::Closed`] when it is gone.
    pub fn close(&mut self) {
        if let Some(close) = self.close.take() {
            let _ = close.send(());
        }
    }

    /// The connection is gone (it reported `Closed` or `Failed`).
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Closes and waits (bounded) for the task to finish.
    pub async fn closed(mut self) {
        self.close();
        let _ = tokio::time::timeout(CLOSE_LINGER * 2, &mut self.task).await;
        self.task.abort();
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // A dropped link still closes; `closed` is the graceful path.
        self.close();
    }
}

/// Opens connection `id` over `kind` with `token`. Every outcome is
/// reported on `events` as `Transport` events: `Opened` then `Closed`, or
/// one failure (`Failed`, or `TokenExpired` from a 401 at the WebSocket
/// upgrade or the WebTransport CONNECT).
pub fn open(
    id: ConnectionId,
    kind: TransportKind,
    config: LinkConfig,
    token: SecretString,
    events: EventSender,
    inbound: InboundTx,
) -> Link {
    let (control_tx, control_rx) = mpsc::channel(CONTROL_QUEUE);
    let (audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE);
    let (video_tx, video_rx) = mpsc::channel(VIDEO_QUEUE);
    let (datagram_tx, datagram_rx) = mpsc::channel(DATAGRAM_QUEUE);
    let (close_tx, close_rx) = oneshot::channel();
    let queues = Queues {
        control: control_rx,
        audio: audio_rx,
        video: video_rx,
    };
    let task = match kind {
        TransportKind::WebTransport => tokio::spawn(run_link(
            id,
            config,
            token,
            events,
            inbound,
            queues,
            datagram_rx,
            close_rx,
        )),
        // RTT probes ride the datagram queue; on a WebSocket they are
        // binary messages like everything else.
        TransportKind::WebSocket => tokio::spawn(websocket::run_link(
            id,
            config,
            token,
            events,
            inbound,
            queues,
            datagram_rx,
            close_rx,
        )),
    };
    Link {
        queues: ConnectionQueues {
            control: control_tx,
            audio: audio_tx,
            video: video_tx,
            datagram: datagram_tx,
        },
        close: Some(close_tx),
        task,
    }
}

/// The core's failure for a CONNECT the relay answered with `status`,
/// the same split as the WebSocket upgrade's: 401 is an expired token (the
/// relay says so only for that), 403 is refused for good, anything else
/// may work later.
fn refusal_for_status(status: u16) -> TransportChange {
    match status {
        401 => TransportChange::TokenExpired,
        403 => TransportChange::Failed { fatal: true },
        _ => TransportChange::Failed { fatal: false },
    }
}

/// A failed WebTransport handshake as the core's failure: the CONNECT's
/// HTTP status when the relay sent one, else a failure that may pass.
fn connect_refusal(error: &web_transport_quinn::ClientError) -> TransportChange {
    match error {
        web_transport_quinn::ClientError::HttpError(connect) => {
            connect_status(&connect.to_string())
                .map_or(TransportChange::Failed { fatal: false }, refusal_for_status)
        }
        _ => TransportChange::Failed { fatal: false },
    }
}

/// The status in web-transport-quinn's CONNECT error text ("http error
/// status: 401 Unauthorized"). Read from the text because the crate keeps
/// its `ConnectError` private (0.8.1); a change of wording reads as no
/// status, and the failure is then treated as one that may pass.
fn connect_status(text: &str) -> Option<u16> {
    let rest = text.split("http error status: ").nth(1)?;
    let code = rest.get(..3)?;
    let status: u16 = code.parse().ok()?;
    (100..600).contains(&status).then_some(status)
}

fn transport(connection: ConnectionId, change: TransportChange) -> Event {
    Event::Transport { connection, change }
}

#[allow(clippy::too_many_arguments)]
async fn run_link(
    id: ConnectionId,
    config: LinkConfig,
    token: SecretString,
    events: EventSender,
    inbound: InboundTx,
    mut queues: Queues,
    mut datagrams: mpsc::Receiver<Vec<u8>>,
    mut close: oneshot::Receiver<()>,
) {
    let url = connect::lobby_url(&config.relay_url, token.expose_secret());
    drop(token);
    let (client, endpoint) = match connect::build_client(config.insecure_skip_verify, config.keylog)
    {
        Ok(built) => built,
        Err(e) => {
            warn!("connection {}: {e:?}", id.0);
            let fatal = matches!(e, ConnectError::Fatal(_));
            events
                .send(transport(id, TransportChange::Failed { fatal }))
                .await;
            return;
        }
    };
    info!("connection {}: connecting to {}", id.0, config.relay_url);
    let session = tokio::select! {
        _ = &mut close => {
            // Closed before it opened: report it like any other close.
            events.send(transport(id, TransportChange::Closed)).await;
            return;
        }
        connected = tokio::time::timeout(CONNECT_TIMEOUT, client.connect(url)) => match connected {
            Ok(Ok(session)) => session,
            Ok(Err(e)) => {
                warn!("connection {}: WebTransport connection failed: {:?}", id.0, e.to_string());
                events.send(transport(id, connect_refusal(&e))).await;
                return;
            }
            Err(_) => {
                warn!("connection {}: handshake timed out after {}s", id.0, CONNECT_TIMEOUT.as_secs());
                events.send(transport(id, TransportChange::Failed { fatal: false })).await;
                return;
            }
        },
    };
    info!("connection {}: WebTransport session established", id.0);
    // Opened goes on the event queue before the readers start, so the
    // driver hears of the connection before any packet from it.
    events.send(transport(id, TransportChange::Opened)).await;

    let mut readers = JoinSet::new();
    readers.spawn(accept_streams(id, session.clone(), inbound.clone()));
    readers.spawn(read_datagrams(
        id,
        session.clone(),
        inbound,
        config.user_id.clone(),
        events.clone(),
    ));
    let writer = write_loop(session.clone(), &mut queues);
    tokio::pin!(writer);
    let graceful = loop {
        tokio::select! {
            biased;
            _ = &mut close => break true,
            err = session.closed() => {
                info!("connection {}: closed: {:?}", id.0, err.to_string());
                break false;
            }
            result = &mut writer => {
                if let Err(e) = result {
                    info!("connection {}: writer stopped: {e:?}", id.0);
                }
                break false;
            }
            Some(bytes) = datagrams.recv() => {
                if let Err(e) = session.send_datagram(Bytes::from(bytes)) {
                    debug!("connection {}: datagram not sent: {e}", id.0);
                }
            }
        }
    };
    readers.abort_all();
    if graceful {
        session.close(0, b"leaving");
        let _ = tokio::time::timeout(CLOSE_LINGER, endpoint.wait_idle()).await;
    } else {
        session.close(1, b"lost");
    }
    events.send(transport(id, TransportChange::Closed)).await;
}

const PRIORITY_CONTROL: i32 = 2;
const PRIORITY_AUDIO: i32 = 1;
const PRIORITY_VIDEO: i32 = 0;

/// The single writer: control, then audio, then video. Returns on a session
/// error or when every queue is closed.
async fn write_loop(
    session: web_transport_quinn::Session,
    queues: &mut Queues,
) -> Result<(), String> {
    let mut inflight: JoinSet<()> = JoinSet::new();
    loop {
        let (bytes, priority) = tokio::select! {
            biased;
            Some(item) = queues.control.recv() => (item, PRIORITY_CONTROL),
            Some(audio) = queues.audio.recv() => (audio, PRIORITY_AUDIO),
            Some(video) = queues.video.recv() => (video.bytes, PRIORITY_VIDEO),
            else => return Ok(()),
        };
        while inflight.try_join_next().is_some() {}
        if inflight.len() >= MAX_INFLIGHT_WRITES {
            inflight.join_next().await;
        }
        let mut stream = session
            .open_uni()
            .await
            .map_err(|e| format!("couldn't open a stream: {e}"))?;
        stream.set_priority(priority).ok();
        inflight.spawn(async move {
            let write = async {
                stream.write_all(&bytes).await.map_err(|e| e.to_string())?;
                stream.finish().map_err(|e| e.to_string())
            };
            match tokio::time::timeout(STREAM_READ_TIMEOUT, write).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => debug!("stream write failed: {e}"),
                Err(_) => debug!("stream write timed out"),
            }
        });
    }
}

/// Accepts every inbound uni stream and reads it on its own task.
async fn accept_streams(
    id: ConnectionId,
    session: web_transport_quinn::Session,
    inbound: InboundTx,
) {
    let mut reads = JoinSet::new();
    while let Ok(mut stream) = session.accept_uni().await {
        while reads.try_join_next().is_some() {}
        let inbound = inbound.clone();
        reads.spawn(async move {
            match tokio::time::timeout(STREAM_READ_TIMEOUT, stream.read_to_end(MAX_INBOUND_PACKET))
                .await
            {
                Ok(Ok(data)) => inbound.offer(id, &data),
                Ok(Err(e)) => debug!("inbound stream failed: {e}"),
                Err(_) => debug!("inbound stream timed out"),
            }
        });
    }
}

/// Reads datagrams. Our own RTT echoes become `RttSample` events, timed on
/// arrival; the rest go to the inbound queue.
async fn read_datagrams(
    id: ConnectionId,
    session: web_transport_quinn::Session,
    inbound: InboundTx,
    user_id: String,
    events: EventSender,
) {
    while let Ok(data) = session.read_datagram().await {
        if let Some(sent) = packets::rtt_echo_sent_ms(&data, &user_id) {
            if let Some(rtt_ms) = rtt_sample_ms(sent) {
                // A lost sample is harmless; never wait on the event queue here.
                events.try_send(Event::RttSample {
                    connection: id,
                    rtt_ms,
                });
            }
            continue;
        }
        inbound.offer(id, &data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(packet_type: PacketType, media_type: Option<MediaType>, size: usize) -> Vec<u8> {
        let data = match media_type {
            Some(media_type) => MediaPacket {
                media_type: media_type.into(),
                data: vec![0u8; size],
                ..Default::default()
            }
            .write_to_bytes()
            .expect("media packet"),
            None => vec![0u8; size],
        };
        PacketWrapper {
            packet_type: packet_type.into(),
            session_id: 9,
            data,
            ..Default::default()
        }
        .write_to_bytes()
        .expect("wrapper")
    }

    const C: ConnectionId = ConnectionId(3);

    #[tokio::test]
    async fn oversized_non_video_is_dropped_and_video_is_kept() {
        let (tx, mut rx) = inbound_queue_with(8);
        let big = MAX_NON_VIDEO_PACKET + 1;
        tx.offer(C, &packet(PacketType::MEDIA, Some(MediaType::AUDIO), big));
        tx.offer(C, &packet(PacketType::MEETING, None, big));
        tx.offer(C, &packet(PacketType::MEDIA, Some(MediaType::VIDEO), big));
        drop(tx);
        let mut got = Vec::new();
        while let Some((connection, p)) = rx.recv().await {
            assert_eq!(connection, C, "packets keep their connection");
            got.push(p.data.len());
        }
        assert_eq!(got.len(), 1, "only the video packet is queued");
        assert!(got[0] > big);
        assert_eq!(rx.queued.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn the_queue_has_a_byte_budget() {
        let (tx, mut rx) = inbound_queue();
        let frame = packet(PacketType::MEDIA, Some(MediaType::VIDEO), 3_000_000);
        for _ in 0..40 {
            tx.offer(C, &frame);
        }
        let queued = rx.queued.load(Ordering::Relaxed);
        assert!(queued <= INBOUND_BYTE_BUDGET, "{queued}");
        assert!(tx.dropped() > 0);
        // Draining gives the budget back.
        drop(tx);
        while rx.recv().await.is_some() {}
        assert_eq!(rx.queued.load(Ordering::Relaxed), 0);
    }

    /// A WebTransport CONNECT refused with 401 is an expired token, as
    /// at the WebSocket upgrade, so the core drops the held one.
    #[test]
    fn a_refused_connect_maps_like_the_websocket_upgrade() {
        assert_eq!(refusal_for_status(401), TransportChange::TokenExpired);
        assert_eq!(
            refusal_for_status(403),
            TransportChange::Failed { fatal: true }
        );
        assert_eq!(
            refusal_for_status(503),
            TransportChange::Failed { fatal: false }
        );
        // The crate's own wording (its `ConnectError::ErrorStatus` with
        // http's `StatusCode` display).
        let text = |status: u16| {
            let status = web_transport_quinn::http::StatusCode::from_u16(status).expect("status");
            format!("http error status: {status}")
        };
        assert_eq!(connect_status(&text(401)), Some(401));
        assert_eq!(connect_status(&text(403)), Some(403));
        assert_eq!(connect_status("connection error"), None);
        assert_eq!(connect_status("http error status: 4"), None);
        assert_eq!(
            connect_refusal(&web_transport_quinn::ClientError::UnexpectedEnd),
            TransportChange::Failed { fatal: false }
        );
    }

    #[test]
    fn rtt_samples_must_be_plausible() {
        let now = mono_ms();
        assert!(rtt_sample_ms(now - 120.0).is_some_and(|ms| (119..=1_000).contains(&ms)));
        assert_eq!(rtt_sample_ms(now + 10_000.0), None, "from the future");
        assert_eq!(rtt_sample_ms(f64::NAN), None);
        assert_eq!(rtt_sample_ms(now - 120_000.0), None, "too old");
        assert_eq!(
            rtt_sample_ms(now - 10_500.0),
            None,
            "past the browser's 10 s"
        );
    }
}
