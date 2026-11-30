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
//! The real effect handlers. Each effect becomes a message to the actor
//! that owns it: meeting-api ([`ApiHandle`]), the relay connections
//! ([`TransportHandle`]), capture ([`CaptureHandle`]), playback
//! ([`AudioHandle`]) and decode ([`VideoDecoders`]). Inbound media takes the
//! fast path: audio is cut into NetEq inserts here and handed to the mixer's
//! bounded insert queue, video goes to its decoder's bounded frame queue
//! (one per camera and one per screen share being decoded).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tracing::warn;
use videocall_core::model::{
    ApiCall, CaptureDevice, ConnectionId, Delivery, DeviceId, Event, RelayIndex, SessionId,
    StreamKind, TransportKind,
};
use videocall_types::protos::media_packet::MediaPacket;

use super::api::{ApiHandle, DeviceApi, LEAVE_GRACE};
use super::capture::{CaptureConfig, CaptureHandle};
use super::io::{Io, Shutdown};
use super::transport::{TransportConfig, TransportHandle};
use super::{EventSender, Input};
use crate::auth::Credentials;
use crate::call::audio::{self, AudioHandle, AudioIngest};
use crate::call::state::FrameSlot;
use crate::call::video::{Stream, VideoDecoders};
use crate::producers::{
    camera::CameraConfig, camera_rate::CameraRate, encoder_thread::EncoderControl,
    preview::SelfPreview,
};
use crate::session::InboundTx;

pub use super::api::API_TIMEOUT;

/// Bound on stopping capture and closing connections at the end.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// What the native handlers need to know.
#[derive(Clone)]
pub struct NativeConfig {
    /// The candidates and their URLs (`--url`).
    pub relays: crate::relays::Relays,
    pub meeting_id: String,
    /// Name to join under (`meeting join --display-name`), or `None`.
    pub display_name: Option<String>,
    pub insecure_skip_verify: bool,
    pub keylog: bool,
    /// Input device name (`"default"` for the system default), or `None`.
    pub microphone: Option<String>,
    pub camera: Option<CameraConfig>,
    /// Settings for a camera picked mid-call without `-v`, or `None` when
    /// the camera may not be opened.
    pub camera_defaults: Option<CameraConfig>,
    /// Send a test pattern instead of opening the camera (`stream`).
    pub test_pattern: bool,
    /// The self view the camera's encoder feeds, or `None` (no screen).
    pub preview: Option<Arc<SelfPreview>>,
}

/// One peer's playback state, on the driver's side of the mixer.
#[derive(Default)]
struct Voice {
    ingest: AudioIngest,
    muted: bool,
}

/// The real effect handlers: the actors' handles.
pub struct NativeIo {
    api: ApiHandle,
    transport: TransportHandle,
    capture: CaptureHandle,
    control: Arc<EncoderControl>,
    audio: Option<AudioHandle>,
    voices: HashMap<SessionId, Voice>,
    video: VideoDecoders,
    events: EventSender,
}

impl NativeIo {
    /// Starts the actors for one call. `audio` is the playback actor, if
    /// any; every actor reports on `events`.
    pub fn new(
        config: NativeConfig,
        creds: Credentials,
        inbound: InboundTx,
        audio: Option<AudioHandle>,
        events: EventSender,
    ) -> Self {
        // One controller for the whole call, capped at the configured
        // bitrate, at the configured capture rate (the browser's defaults,
        // 1 Mbps at 30 fps, without a camera).
        let (max_kbps, fps) = config
            .camera
            .as_ref()
            .map_or((1_000, 30), |c| (c.bitrate_kbps, c.framerate));
        let mut control = EncoderControl::new(Arc::new(CameraRate::new(max_kbps, fps)));
        if let Some(preview) = &config.preview {
            control.preview = preview.clone();
        }
        let control = Arc::new(control);
        let asks = control.clone();
        let transport = TransportHandle::spawn(
            TransportConfig {
                relays: config.relays.clone(),
                insecure_skip_verify: config.insecure_skip_verify,
                keylog: config.keylog,
                keyframe: Some(Arc::new(move || {
                    asks.force_keyframe.store(true, Ordering::Relaxed)
                })),
            },
            inbound,
            events.clone(),
        );
        let api = ApiHandle::spawn(
            DeviceApi {
                creds,
                meeting_id: config.meeting_id.clone(),
                display_name: config.display_name.clone(),
                transport: transport.clone(),
            },
            events.clone(),
        );
        let capture = CaptureHandle::spawn(
            CaptureConfig {
                microphone: config.microphone.clone(),
                camera: config.camera.clone(),
                camera_defaults: config.camera_defaults.clone(),
                test_pattern: config.test_pattern,
            },
            control.clone(),
            transport.media_audio.clone(),
            transport.media_video.clone(),
            events.clone(),
        );
        Self {
            api,
            transport,
            capture,
            control,
            audio,
            voices: HashMap::new(),
            video: VideoDecoders::new(events.clone()),
            events,
        }
    }
}

impl Io for NativeIo {
    fn set_user(&mut self, user_id: &str) {
        self.transport.set_user(user_id);
        self.capture.set_user(user_id);
    }

    fn meeting_api(&mut self, call: ApiCall) {
        self.api.call(call);
    }

    fn open(
        &mut self,
        connection: ConnectionId,
        relay: RelayIndex,
        transport: TransportKind,
        token_request: u32,
    ) {
        self.transport
            .open(connection, relay, transport, token_request);
    }

    fn close(&mut self, connection: ConnectionId) {
        self.transport.close(connection);
    }

    fn send(&mut self, connection: ConnectionId, bytes: Vec<u8>, delivery: Delivery) {
        self.transport.send(connection, bytes, delivery);
    }

    fn route_media(&mut self, connection: Option<ConnectionId>) {
        self.transport.route(connection);
    }

    fn start_capture(&mut self, device: CaptureDevice, start: u32, chosen: Option<&DeviceId>) {
        self.capture.start(device, start, chosen);
    }

    fn stop_capture(&mut self, device: CaptureDevice) {
        self.capture.stop(device);
    }

    fn force_keyframe(&mut self) {
        self.control.force_keyframe.store(true, Ordering::Relaxed);
    }

    fn select_speaker(&mut self, switch: u32, device: &DeviceId) {
        match &self.audio {
            Some(audio) => audio.switch_output(switch, &device.0),
            None => {
                // No playback at all (`stream`): nothing to switch.
                let events = self.events.clone();
                tokio::spawn(async move {
                    events
                        .input(Input::Failure("speaker: no audio output".into()))
                        .await;
                    events.send(Event::Speaker { switch, ok: false }).await;
                });
            }
        }
    }

    fn camera_rate(&self) -> Arc<CameraRate> {
        self.control.rate.clone()
    }

    fn add_voice(&mut self, session: SessionId, level: Arc<AtomicU32>, muted: bool) {
        if let Some(audio) = &self.audio {
            audio.add_peer(session.0, level);
        }
        self.voices.insert(
            session,
            Voice {
                muted,
                ..Voice::default()
            },
        );
    }

    fn flush_voice(&mut self, session: SessionId) {
        if let Some(audio) = &self.audio {
            audio.flush(session.0);
        }
        if let Some(voice) = self.voices.get_mut(&session) {
            // Fresh RTP mapping and duplicate history for the restarted stream.
            voice.ingest = AudioIngest::new();
        }
    }

    fn remove_voice(&mut self, session: SessionId) {
        if let Some(audio) = &self.audio {
            audio.remove_peer(session.0);
        }
        self.voices.remove(&session);
    }

    fn mute_voice(&mut self, session: SessionId, muted: bool) {
        if let Some(voice) = self.voices.get_mut(&session) {
            voice.muted = muted;
        }
    }

    fn start_decoder(&mut self, session: SessionId, stream: StreamKind, slot: Arc<FrameSlot>) {
        self.video.start(Stream::new(session, stream), slot);
    }

    fn stop_decoder(&mut self, session: SessionId, stream: StreamKind) {
        self.video.stop(Stream::new(session, stream));
    }

    fn flush_decoder(&mut self, session: SessionId, stream: StreamKind) {
        self.video.flush(Stream::new(session, stream));
    }

    fn set_tiles(&mut self, stream: StreamKind, tiles: &[(SessionId, u16, u16)]) {
        self.video.set_tiles(stream, tiles);
    }

    fn audio(&mut self, session: SessionId, media: &MediaPacket) {
        let (Some(engine), Some(voice)) = (self.audio.as_ref(), self.voices.get_mut(&session))
        else {
            return;
        };
        if voice.muted {
            return;
        }
        let received = audio::receive_time_us();
        for (mapping, payload) in voice.ingest.ingest(media) {
            engine.insert(session.0, mapping, payload, received);
        }
    }

    fn video(&mut self, session: SessionId, stream: StreamKind, media: MediaPacket) {
        self.video.on_video(Stream::new(session, stream), media);
    }

    fn is_current_decoder(&self, session: SessionId, stream: StreamKind, generation: u64) -> bool {
        self.video
            .is_current(Stream::new(session, stream), generation)
    }

    fn mic_level(&self) -> f32 {
        self.capture.mic_level()
    }

    fn voices(&self) -> BTreeSet<SessionId> {
        self.voices.keys().copied().collect()
    }

    fn decoders(&self) -> BTreeSet<(SessionId, StreamKind)> {
        self.video
            .streams()
            .map(|stream| (stream.session, stream.kind))
            .collect()
    }

    fn shutdown(&mut self) -> Shutdown {
        let (api, transport, capture) = (
            self.api.clone(),
            self.transport.clone(),
            self.capture.clone(),
        );
        let audio = self.audio.take();
        self.voices.clear();
        // Stopping a decoder never waits on its thread.
        self.video.stop_all();
        Box::pin(async move {
            let stopped = tokio::task::spawn_blocking(move || {
                // The playback thread stops (and is joined) with its handle.
                drop(audio);
            });
            let all = async {
                tokio::join!(transport.shutdown(), capture.shutdown(SHUTDOWN_TIMEOUT));
                let _ = stopped.await;
            };
            let bounded_rest = async {
                if tokio::time::timeout(SHUTDOWN_TIMEOUT, all).await.is_err() {
                    warn!("shutdown took longer than {SHUTDOWN_TIMEOUT:?}");
                }
            };
            tokio::join!(bounded_rest, api.finish(LEAVE_GRACE));
        })
    }
}

/// The core's configuration for a native client.
pub struct ClientSetup {
    /// The relays and transports to elect among (`--url`).
    pub candidates: Vec<videocall_core::model::Candidate>,
    /// A microphone is configured.
    pub microphone: bool,
    /// The camera's configured bitrate (the rate control's cap), if a
    /// camera is configured. The core only needs to know there is one.
    pub camera_kbps: Option<u32>,
    /// Turn the microphone on at join.
    pub start_with_microphone: bool,
    /// Turn the camera on at join.
    pub start_with_camera: bool,
    /// Streams decoded at once: cameras and the share on stage together.
    pub max_decoders: usize,
}

impl ClientSetup {
    /// The browser's defaults ([`Config::with_candidates`]) with this
    /// client's candidates, devices and limits.
    ///
    /// [`Config::with_candidates`]: videocall_core::model::Config::with_candidates
    pub fn config(&self) -> videocall_core::model::Config {
        let mut config = videocall_core::model::Config::with_candidates(self.candidates.clone());
        config.microphone_available = self.microphone;
        config.camera_available = self.camera_kbps.is_some();
        config.start_with_microphone = self.start_with_microphone && self.microphone;
        config.start_with_camera = self.start_with_camera && self.camera_kbps.is_some();
        config.limits.max_decoders = u8::try_from(self.max_decoders).unwrap_or(u8::MAX);
        config
    }
}
