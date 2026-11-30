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

//! What the driver needs from the outside world, one method per effect.
//!
//! [`super::native::NativeIo`] is the real one: each method turns an effect
//! into a message to the actor that owns it (see the map in [`super`]). The
//! tests use a fake that records calls. Actors report back only by sending
//! inputs to the driver's queue, never by deciding anything themselves, so
//! no method here takes or returns a report.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use videocall_core::model::{
    ApiCall, CaptureDevice, ConnectionId, Delivery, DeviceId, RelayIndex, SessionId, StreamKind,
    TransportKind,
};
use videocall_types::protos::media_packet::MediaPacket;

use crate::call::state::FrameSlot;
use crate::producers::camera_rate::CameraRate;

/// A future the driver awaits once, at the end of the call.
pub type Shutdown = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The effect handlers.
pub trait Io: Send {
    /// meeting-api admitted us as `user_id`. Capture stamps it on every
    /// packet; the core starts capture only after this.
    fn set_user(&mut self, user_id: &str);

    /// Calls meeting-api; the answer comes back as `Event::MeetingApi`.
    fn meeting_api(&mut self, call: ApiCall);

    /// Opens a connection with the room token fetched for `token_request`.
    /// Reports `Opened` then `Closed`, or `Failed`, as `Event::Transport`.
    fn open(
        &mut self,
        connection: ConnectionId,
        relay: RelayIndex,
        transport: TransportKind,
        token_request: u32,
    );

    /// Closes a connection. A late `Closed` for it is harmless.
    fn close(&mut self, connection: ConnectionId);

    /// Sends a packet the driver built on `connection`.
    fn send(&mut self, connection: ConnectionId, bytes: Vec<u8>, delivery: Delivery);

    /// Outbound media goes to `connection` from now on; `None` drops it.
    fn route_media(&mut self, connection: Option<ConnectionId>);

    /// Starts a capture device on `chosen` (`None`: the one configured at
    /// launch), replacing whatever capture of that kind runs; reports
    /// `Event::Capture`.
    fn start_capture(&mut self, device: CaptureDevice, start: u32, chosen: Option<&DeviceId>);

    /// Stops a capture device. No report.
    fn stop_capture(&mut self, device: CaptureDevice);

    /// The camera's next frame is a keyframe.
    fn force_keyframe(&mut self);

    /// Plays through `device` from now on; reports `Event::Speaker` with
    /// `switch`. The old device keeps playing until the new one opens.
    fn select_speaker(&mut self, switch: u32, device: &DeviceId);

    /// The camera's rate control, owned by the capture side and shared
    /// with the driver, which feeds it (see [`super::rate`]). The same one
    /// for the whole call.
    fn camera_rate(&self) -> Arc<CameraRate>;

    /// Starts playing a peer, muted or not; its level meter is `level`.
    fn add_voice(&mut self, session: SessionId, level: Arc<AtomicU32>, muted: bool);

    /// Drops what a peer's voice buffered (after a reconnect).
    fn flush_voice(&mut self, session: SessionId);

    /// Stops playing a peer.
    fn remove_voice(&mut self, session: SessionId);

    /// Mutes or unmutes a peer's voice.
    fn mute_voice(&mut self, session: SessionId, muted: bool);

    /// Starts decoding one of a peer's streams (camera or screen share)
    /// into `slot`. One decoder per (session, stream), each with its own
    /// frame queue.
    fn start_decoder(&mut self, session: SessionId, stream: StreamKind, slot: Arc<FrameSlot>);

    /// Stops decoding one of a peer's streams.
    fn stop_decoder(&mut self, session: SessionId, stream: StreamKind);

    /// Drops what a decoder buffered; it restarts from a keyframe.
    fn flush_decoder(&mut self, session: SessionId, stream: StreamKind);

    /// Pixel sizes of the tiles showing `stream`, for scaling decoded
    /// pictures. Replaces that stream kind's sizes only.
    fn set_tiles(&mut self, stream: StreamKind, tiles: &[(SessionId, u16, u16)]);

    /// An AUDIO packet from `session`. Dropped unless it has a voice.
    fn audio(&mut self, session: SessionId, media: &MediaPacket);

    /// A VIDEO (camera) or SCREEN packet from `session`, by value: its
    /// payload moves into that stream's decoder queue uncopied. Dropped
    /// unless that stream has a decoder.
    fn video(&mut self, session: SessionId, stream: StreamKind, media: MediaPacket);

    /// `generation` is the running decoder for `session`'s `stream`: a
    /// report from it is news; one from a stopped or replaced decoder is
    /// stale.
    fn is_current_decoder(&self, session: SessionId, stream: StreamKind, generation: u64) -> bool;

    /// The microphone's input level, 0.0..=1.0 (0 while off).
    fn mic_level(&self) -> f32;

    /// Sessions with a voice (for the debug rule checks).
    fn voices(&self) -> BTreeSet<SessionId>;

    /// Streams with a running decoder (for the debug rule checks).
    fn decoders(&self) -> BTreeSet<(SessionId, StreamKind)>;

    /// Stops what is still running, bounded. Called once, after the end.
    fn shutdown(&mut self) -> Shutdown;
}
