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

//! One WebSocket connection to the relay's `/lobby`: the fallback when UDP
//! is blocked and WebTransport never opens.
//!
//! The wire is the browser's: one binary message per `PacketWrapper`, RTT
//! probes echoed back by the relay as binary messages, the relay's pings
//! every 5 s answered with pongs (tungstenite queues them as it reads, and
//! the reader never stops reading, so an idle call stays past the relay's
//! 30 s timeout).
//!
//! The connection is TCP: one slow link backs up everything behind it, so
//! the writer owns an [`Outbox`] with a byte budget ([`WRITE_BUDGET`]) and
//! decides what to drop instead of letting the queues drop the newest:
//! video first, oldest first, and every frame after a dropped one until
//! the next keyframe (asking the encoder for one); then the oldest audio.
//! Control packets and RTT probes are never dropped by the budget.
//!
//! The upgrade's answer maps onto the core's failure split: 401 is
//! [`TransportChange::TokenExpired`] (the relay says so only for an
//! expired token), 403 is fatal for this candidate (refused for good),
//! anything else, certificate errors included (a captive portal), is a
//! failure worth retrying.

use std::collections::VecDeque;
use std::sync::Arc;

use futures::{SinkExt, StreamExt};
use protobuf::Message as _;
use secrecy::{ExposeSecret, SecretString};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{self, protocol::WebSocketConfig, Message};
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, info, warn};
use videocall_core::model::{ConnectionId, Event, TransportChange};
use videocall_types::protos::diagnostics_packet::DiagnosticsPacket;
use videocall_types::protos::packet_wrapper::packet_wrapper::PacketType;
use videocall_types::protos::packet_wrapper::PacketWrapper;

use super::{
    connect, packets, rtt_sample_ms, transport, InboundTx, LinkConfig, Queues, CLOSE_LINGER,
    CONNECT_TIMEOUT, MAX_INBOUND_PACKET,
};
use crate::driver::EventSender;

/// Bytes of media the writer holds back for a slow link before it drops.
/// About a second of 720p video plus audio: enough to ride out a hiccup,
/// small enough that what does go out is still current.
pub const WRITE_BUDGET: usize = 1024 * 1024;
/// Inbound messages larger than this are refused: the relay's own frame
/// limit (`MAX_FRAME_SIZE`).
pub const MAX_MESSAGE: usize = MAX_INBOUND_PACKET;
/// Inbound messages up to this size are checked for our RTT echo; video
/// is never parsed for it.
const MAX_ECHO: usize = 1024;

/// Control messages that must go (heartbeats, keyframe requests, session
/// control) held before the link counts as dead: at about one a second,
/// minutes of a writer that is not draining. Nothing is dropped to stay
/// under it; the link closes and the core reconnects.
pub const CONTROL_LIMIT: usize = 512;
/// RTT probes held; past this the oldest goes (a stale probe only times
/// the queue it waited in).
pub const PROBE_LIMIT: usize = 8;

/// Asks the camera's encoder for a keyframe (the writer dropped video).
/// The transport actor hands every writer the same paced one
/// ([`crate::driver::keyframe::KeyframePacer`]): a writer at its budget
/// would otherwise ask on every push.
pub type KeyframeRequest = Arc<dyn Fn() + Send + Sync>;

/// What a dropped message was, for the logs and the tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Control,
    /// A DIAGNOSTICS report: only the newest per stream matters.
    Diagnostics,
    Probe,
    Audio,
    Video,
}

/// The writer's queue for one WebSocket: what is waiting to be written,
/// and what the budget drops. Pure; the writer task drives it.
#[derive(Default)]
pub struct Outbox {
    control: VecDeque<Vec<u8>>,
    /// The newest DIAGNOSTICS report per (stream owner, media type).
    diagnostics: VecDeque<(DiagnosticsKey, Vec<u8>)>,
    probes: VecDeque<Vec<u8>>,
    audio: VecDeque<Vec<u8>>,
    /// Each frame and whether it is a keyframe.
    video: VecDeque<(Vec<u8>, bool)>,
    /// Media bytes held (audio and video).
    media_bytes: usize,
    /// A video frame was dropped: every frame until the next keyframe
    /// would not decode, so they are dropped too.
    skipping_video: bool,
    budget: usize,
    /// Dropped so far, by class.
    pub dropped_video: u64,
    pub dropped_audio: u64,
    /// Reports replaced by a newer one for the same stream.
    pub replaced_diagnostics: u64,
    pub dropped_probes: u64,
}

/// Which stream a DIAGNOSTICS report is about: its owner and media type.
type DiagnosticsKey = (String, i32);

/// The control queue is past [`CONTROL_LIMIT`]: the link is not draining.
#[derive(Debug, PartialEq, Eq)]
pub struct Overloaded;

/// The stream a DIAGNOSTICS packet reports on, or `None` for any other
/// packet. Control messages are small, so parsing them is cheap.
fn diagnostics_key(bytes: &[u8]) -> Option<DiagnosticsKey> {
    let wrapper = PacketWrapper::parse_from_bytes(bytes).ok()?;
    if wrapper.packet_type.enum_value() != Ok(PacketType::DIAGNOSTICS) {
        return None;
    }
    let report = DiagnosticsPacket::parse_from_bytes(&wrapper.data).ok()?;
    Some((report.sender_id, report.media_type.value()))
}

/// What pushing a frame did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pushed {
    /// The encoder must send a keyframe: the stream has a hole.
    pub need_keyframe: bool,
}

impl Outbox {
    /// An empty outbox holding at most about `budget` media bytes.
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            ..Self::default()
        }
    }

    /// A control message. A DIAGNOSTICS report replaces a queued one about
    /// the same stream; anything else waits its turn, and past
    /// [`CONTROL_LIMIT`] of those the link is [`Overloaded`].
    pub fn push_control(&mut self, bytes: Vec<u8>) -> Result<(), Overloaded> {
        if let Some(key) = diagnostics_key(&bytes) {
            match self
                .diagnostics
                .iter_mut()
                .find(|(queued, _)| *queued == key)
            {
                Some((_, queued)) => {
                    *queued = bytes;
                    self.replaced_diagnostics += 1;
                }
                None => self.diagnostics.push_back((key, bytes)),
            }
            return Ok(());
        }
        if self.control.len() >= CONTROL_LIMIT {
            return Err(Overloaded);
        }
        self.control.push_back(bytes);
        Ok(())
    }

    /// An RTT probe; the oldest goes past [`PROBE_LIMIT`].
    pub fn push_probe(&mut self, bytes: Vec<u8>) {
        if self.probes.len() >= PROBE_LIMIT {
            self.probes.pop_front();
            self.dropped_probes += 1;
        }
        self.probes.push_back(bytes);
    }

    pub fn push_audio(&mut self, bytes: Vec<u8>) -> Pushed {
        let pushed = self.make_room(bytes.len());
        self.media_bytes += bytes.len();
        self.audio.push_back(bytes);
        pushed
    }

    /// A camera frame; `key` if it starts a new group of pictures.
    pub fn push_video(&mut self, bytes: Vec<u8>, key: bool) -> Pushed {
        if self.skipping_video && !key {
            self.dropped_video += 1;
            return Pushed::default();
        }
        self.skipping_video = false;
        let pushed = self.make_room(bytes.len());
        if self.skipping_video && !key {
            // Making room dropped the frames this delta needs.
            self.dropped_video += 1;
            return pushed;
        }
        self.media_bytes += bytes.len();
        self.video.push_back((bytes, key));
        pushed
    }

    /// Drops media until `incoming` more bytes fit the budget: the oldest
    /// video first (with the frames that depend on it), then the oldest
    /// audio. A frame larger than the budget still goes in alone.
    fn make_room(&mut self, incoming: usize) -> Pushed {
        let mut pushed = Pushed::default();
        while self.media_bytes + incoming > self.budget {
            if let Some((bytes, _)) = self.video.pop_front() {
                self.forget(bytes.len());
                self.dropped_video += 1;
                // The rest of this group of pictures cannot decode.
                while self.video.front().is_some_and(|(_, key)| !key) {
                    if let Some((bytes, _)) = self.video.pop_front() {
                        self.forget(bytes.len());
                        self.dropped_video += 1;
                    }
                }
                if self.video.is_empty() {
                    // Until a keyframe arrives, deltas are useless.
                    self.skipping_video = true;
                }
                pushed.need_keyframe = true;
            } else if let Some(bytes) = self.audio.pop_front() {
                self.forget(bytes.len());
                self.dropped_audio += 1;
            } else {
                break;
            }
        }
        pushed
    }

    fn forget(&mut self, len: usize) {
        self.media_bytes = self.media_bytes.saturating_sub(len);
    }

    /// The next message to write: control, then probes, then audio, then
    /// video.
    pub fn pop(&mut self) -> Option<(Class, Vec<u8>)> {
        if let Some(bytes) = self.control.pop_front() {
            return Some((Class::Control, bytes));
        }
        if let Some((_, bytes)) = self.diagnostics.pop_front() {
            return Some((Class::Diagnostics, bytes));
        }
        if let Some(bytes) = self.probes.pop_front() {
            return Some((Class::Probe, bytes));
        }
        if let Some(bytes) = self.audio.pop_front() {
            self.forget(bytes.len());
            return Some((Class::Audio, bytes));
        }
        if let Some((bytes, _)) = self.video.pop_front() {
            self.forget(bytes.len());
            return Some((Class::Video, bytes));
        }
        None
    }

    /// The next control message only (closing: media is not worth it).
    pub fn pop_control(&mut self) -> Option<(Class, Vec<u8>)> {
        self.control
            .pop_front()
            .map(|bytes| (Class::Control, bytes))
    }

    /// Media bytes waiting.
    pub fn media_bytes(&self) -> usize {
        self.media_bytes
    }
}

/// Why the upgrade failed, as the core sees it.
fn upgrade_failure(error: &tungstenite::Error) -> TransportChange {
    match error {
        tungstenite::Error::Http(response) => match response.status().as_u16() {
            401 => TransportChange::TokenExpired,
            403 => TransportChange::Failed { fatal: true },
            _ => TransportChange::Failed { fatal: false },
        },
        _ => TransportChange::Failed { fatal: false },
    }
}

/// The tungstenite limits: the relay's frame size, nothing larger.
fn ws_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_MESSAGE),
        max_frame_size: Some(MAX_MESSAGE),
        ..WebSocketConfig::default()
    }
}

/// Runs connection `id` to the relay's WebSocket `/lobby` and reports it
/// on `events`: `Opened` then `Closed`, or one failure.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_link(
    id: ConnectionId,
    config: LinkConfig,
    token: SecretString,
    events: EventSender,
    inbound: InboundTx,
    queues: Queues,
    probes: mpsc::Receiver<Vec<u8>>,
    mut close: oneshot::Receiver<()>,
) {
    let url = connect::lobby_url(&config.relay_url, token.expose_secret());
    drop(token);
    info!("connection {}: connecting to {}", id.0, config.relay_url);
    let connecting = tokio::time::timeout(CONNECT_TIMEOUT, upgrade(&config, url));
    let outcome = tokio::select! {
        _ = &mut close => {
            events.send(transport(id, TransportChange::Closed)).await;
            return;
        }
        outcome = connecting => outcome,
    };
    let change = match outcome {
        Ok(Ok(Socket::Plain(socket))) => {
            return serve(id, *socket, &config, events, inbound, queues, probes, close).await;
        }
        Ok(Ok(Socket::Tls(socket))) => {
            return serve(id, *socket, &config, events, inbound, queues, probes, close).await;
        }
        Ok(Err(failure)) => {
            warn!("connection {}: WebSocket failed: {}", id.0, failure.text);
            failure.change
        }
        Err(_) => {
            warn!(
                "connection {}: WebSocket handshake timed out after {}s",
                id.0,
                CONNECT_TIMEOUT.as_secs()
            );
            TransportChange::Failed { fatal: false }
        }
    };
    events.send(transport(id, change)).await;
}

/// A WebSocket over plain TCP (`ws://`, a local relay) or TLS.
enum Socket {
    Plain(Box<WebSocketStream<TcpStream>>),
    Tls(Box<WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>>),
}

struct Failure {
    change: TransportChange,
    text: String,
}

fn failed(fatal: bool, text: impl Into<String>) -> Failure {
    Failure {
        change: TransportChange::Failed { fatal },
        text: text.into(),
    }
}

/// TCP (no delay), TLS for `wss`, then the HTTP upgrade.
async fn upgrade(config: &LinkConfig, url: url::Url) -> Result<Socket, Failure> {
    let host = url
        .host_str()
        .ok_or_else(|| failed(true, "the relay URL has no host"))?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| failed(true, "the relay URL has no port"))?;
    let tcp = TcpStream::connect((host.as_str(), port))
        .await
        .map_err(|e| failed(false, format!("TCP connect to {host}:{port}: {e}")))?;
    if let Err(e) = tcp.set_nodelay(true) {
        debug!("TCP_NODELAY not set: {e}");
    }
    let request = url.as_str();
    if url.scheme() == "ws" {
        let (socket, _) =
            tokio_tungstenite::client_async_with_config(request, tcp, Some(ws_config()))
                .await
                .map_err(|e| Failure {
                    change: upgrade_failure(&e),
                    text: e.to_string(),
                })?;
        return Ok(Socket::Plain(Box::new(socket)));
    }
    let tls = connect::tls_config(config.insecure_skip_verify, config.keylog, b"http/1.1")
        .map_err(|e| failed(matches!(e, connect::ConnectError::Fatal(_)), e.to_string()))?;
    let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.clone())
        .map_err(|e| failed(true, format!("bad relay host {host}: {e}")))?;
    let stream = tokio_rustls::TlsConnector::from(Arc::new(tls))
        .connect(name, tcp)
        .await
        // A certificate the system does not trust is often a captive
        // portal or a middlebox: worth retrying, never the end of the call.
        .map_err(|e| failed(false, format!("TLS with {host}: {e}")))?;
    let (socket, _) =
        tokio_tungstenite::client_async_with_config(request, stream, Some(ws_config()))
            .await
            .map_err(|e| Failure {
                change: upgrade_failure(&e),
                text: e.to_string(),
            })?;
    Ok(Socket::Tls(Box::new(socket)))
}

/// An open WebSocket: report it, read until it ends, write what the
/// driver sends, close on request.
#[allow(clippy::too_many_arguments)]
async fn serve<S>(
    id: ConnectionId,
    socket: WebSocketStream<S>,
    config: &LinkConfig,
    events: EventSender,
    inbound: InboundTx,
    mut queues: Queues,
    mut probes: mpsc::Receiver<Vec<u8>>,
    mut close: oneshot::Receiver<()>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    info!("connection {}: WebSocket open", id.0);
    events.send(transport(id, TransportChange::Opened)).await;
    let (sink, stream) = socket.split();
    let reader = tokio::spawn(read_loop(
        id,
        stream,
        inbound,
        config.user_id.clone(),
        events.clone(),
    ));
    let writer = write_loop(
        sink,
        &mut queues,
        &mut probes,
        &mut close,
        config.keyframe.clone(),
        WRITE_BUDGET,
    );
    tokio::pin!(writer);
    tokio::pin!(reader);
    let graceful = tokio::select! {
        result = &mut writer => match result {
            Ok(()) => true,
            Err(e) => {
                info!("connection {}: writer stopped: {e}", id.0);
                false
            }
        },
        _ = &mut reader => {
            info!("connection {}: the relay closed the WebSocket", id.0);
            false
        }
    };
    if graceful {
        // The close frame is out; give the relay a moment to answer it.
        let _ = tokio::time::timeout(CLOSE_LINGER, &mut reader).await;
    }
    reader.abort();
    events.send(transport(id, TransportChange::Closed)).await;
}

/// The single writer: everything waiting goes into the [`Outbox`] at once
/// (so the budget, not the queues, decides what is dropped), and one
/// message at a time goes out. On `close` (or its sender gone) it writes
/// what control is queued, then a close frame, and returns `Ok`; a write
/// error returns it.
async fn write_loop<S>(
    sink: futures::stream::SplitSink<WebSocketStream<S>, Message>,
    queues: &mut Queues,
    probes: &mut mpsc::Receiver<Vec<u8>>,
    close: &mut oneshot::Receiver<()>,
    keyframe: Option<KeyframeRequest>,
    budget: usize,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Sink<S> = futures::stream::SplitSink<WebSocketStream<S>, Message>;
    type Sending<S> = std::pin::Pin<
        Box<dyn std::future::Future<Output = (Sink<S>, Result<(), tungstenite::Error>)> + Send>,
    >;
    let mut outbox = Outbox::new(budget);
    let mut idle: Option<Sink<S>> = Some(sink);
    let mut sending: Option<Sending<S>> = None;
    let mut open = true;
    let ask_keyframe = |pushed: Pushed| {
        if pushed.need_keyframe {
            if let Some(ask) = &keyframe {
                ask();
            }
        }
    };
    loop {
        if sending.is_none() {
            if let Some(mut sink) = idle.take() {
                let next = if open {
                    outbox.pop()
                } else {
                    outbox.pop_control()
                };
                match next {
                    Some((_, bytes)) => {
                        sending = Some(Box::pin(async move {
                            let result = sink.send(Message::Binary(bytes)).await;
                            (sink, result)
                        }));
                    }
                    None if !open => {
                        let _ = sink.close().await;
                        return Ok(());
                    }
                    None => idle = Some(sink),
                }
            }
        }
        tokio::select! {
            biased;
            _ = &mut *close, if open => open = false,
            item = queues.control.recv(), if open => match item {
                Some(bytes) => {
                    if outbox.push_control(bytes).is_err() {
                        // Persistent overload: the link is dead, and the
                        // core hears `Closed` and reconnects.
                        return Err(format!(
                            "{CONTROL_LIMIT} control messages unsent: the link is not draining"
                        ));
                    }
                }
                None => open = false,
            },
            Some(bytes) = probes.recv(), if open => outbox.push_probe(bytes),
            Some(bytes) = queues.audio.recv(), if open => ask_keyframe(outbox.push_audio(bytes)),
            Some(frame) = queues.video.recv(), if open => {
                ask_keyframe(outbox.push_video(frame.bytes, frame.key));
            }
            done = async {
                match sending.as_mut() {
                    Some(sending) => sending.await,
                    None => std::future::pending().await,
                }
            } => {
                sending = None;
                let (sink, result) = done;
                result.map_err(|e| e.to_string())?;
                idle = Some(sink);
            }
        }
        if outbox.dropped_video.is_power_of_two() && outbox.dropped_video > 0 {
            debug!(
                "WebSocket slow: {} video and {} audio messages dropped so far",
                outbox.dropped_video, outbox.dropped_audio
            );
        }
    }
}

/// Reads every message as it arrives. Our RTT echoes become samples timed
/// on arrival; the rest go to the inbound queue. Pings are answered by
/// tungstenite while this reads.
async fn read_loop<S>(
    id: ConnectionId,
    mut stream: futures::stream::SplitStream<WebSocketStream<S>>,
    inbound: InboundTx,
    user_id: String,
    events: EventSender,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    while let Some(message) = stream.next().await {
        match message {
            Ok(Message::Binary(data)) => {
                if data.len() <= MAX_ECHO {
                    if let Some(sent) = packets::rtt_echo_sent_ms(&data, &user_id) {
                        if let Some(rtt_ms) = rtt_sample_ms(sent) {
                            events.try_send(Event::RttSample {
                                connection: id,
                                rtt_ms,
                            });
                        }
                        continue;
                    }
                }
                inbound.offer(id, &data);
            }
            Ok(Message::Close(frame)) => {
                debug!("connection {}: close frame {frame:?}", id.0);
                return;
            }
            Ok(_) => {}
            Err(e) => {
                debug!("connection {}: read failed: {e}", id.0);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
