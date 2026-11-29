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

//! The driver against fake effect handlers: no network, no devices.
//!
//! The replays take paths the core's checker found (`check::witness`) and
//! feed their events through the real driver. Each step must produce the
//! checker's effects and state, and each effect must reach the fake as the
//! right call, with the protobuf the driver built.

use std::collections::BTreeSet;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::Duration;

use protobuf::Message;
use videocall_core::check::configurations;
use videocall_core::check::environment::{client_id, Arena};
use videocall_core::check::{witness, Scenario};
use videocall_core::model::{
    ApiAnswer, ApiCall, CallClient, CallPhase, Capture, CaptureDevice, CaptureReport, ClientState,
    ConnectionId, DecoderReport, Delivery, DeviceId, DeviceKind, Effect, EndReason, Event,
    JoinAnswer, Notice, Outbound, RelayIndex, SessionId, StreamKind, TimerId, TokenOutcome,
    TransportChange, TransportKind, UiCommand, UiDelta,
};
use videocall_types::protos::{
    connection_packet::ConnectionPacket,
    diagnostics_packet::{DiagnosticsPacket, VideoMetrics},
    media_packet::{media_packet::MediaType, AudioMetadata, HeartbeatMetadata, MediaPacket},
    meeting_packet::{meeting_packet::MeetingEventType, MeetingPacket},
    packet_wrapper::{packet_wrapper::PacketType, PacketWrapper},
};

use super::io::{Io, Shutdown};
use super::{queue, Driver, EventSender, Input, Measurements, Observer};
use crate::call::state::FrameSlot;
use crate::producers::camera_rate::CameraRate;
use crate::session;

const MEETING: &str = "standup";

/// A packet the fake decoded from the driver's bytes.
#[derive(Debug, Clone, PartialEq)]
enum Sent {
    Connection {
        meeting_id: String,
    },
    Heartbeat {
        audio: bool,
        video: bool,
    },
    RttProbe,
    KeyframeRequest {
        target_user: String,
        /// The packet's data: `VIDEO` or `SCREEN`.
        stream: String,
    },
    /// A rate-control report about the camera stream of session `about`.
    Diagnostics {
        about: String,
        capacity_kbps: u32,
    },
    /// What we receive of a stream of session `about`, as the packet says:
    /// its media type and the fps, bitrate and rate report it carries.
    Reception {
        about: String,
        media: MediaType,
        fps: f32,
        bitrate_kbps: u32,
        capacity_kbps: u32,
    },
    Unreadable,
}

/// Every DIAGNOSTICS packet the driver sent, read back in full.
fn receptions(driver: &TestDriver) -> Vec<Sent> {
    driver
        .io()
        .sent_bytes
        .iter()
        .filter_map(|bytes| {
            let wrapper = PacketWrapper::parse_from_bytes(bytes).ok()?;
            if wrapper.packet_type.enum_value() != Ok(PacketType::DIAGNOSTICS) {
                return None;
            }
            let packet = DiagnosticsPacket::parse_from_bytes(&wrapper.data).ok()?;
            let metrics = packet.video_metrics.as_ref()?;
            Some(Sent::Reception {
                about: packet.sender_id.clone(),
                media: packet.media_type.enum_value().ok()?,
                fps: metrics.fps_received,
                bitrate_kbps: metrics.bitrate_kbps,
                capacity_kbps: metrics.capacity_kbps,
            })
        })
        .collect()
}

fn decode(bytes: &[u8], user_id: &str) -> Sent {
    let Ok(wrapper) = PacketWrapper::parse_from_bytes(bytes) else {
        return Sent::Unreadable;
    };
    if wrapper.user_id != user_id.as_bytes() {
        return Sent::Unreadable;
    }
    if wrapper.packet_type.enum_value() == Ok(PacketType::DIAGNOSTICS) {
        return DiagnosticsPacket::parse_from_bytes(&wrapper.data).map_or(Sent::Unreadable, |d| {
            match (d.media_type.enum_value(), d.video_metrics.as_ref()) {
                (Ok(MediaType::VIDEO), Some(metrics)) if d.target_id == user_id => {
                    Sent::Diagnostics {
                        about: d.sender_id.clone(),
                        capacity_kbps: metrics.capacity_kbps,
                    }
                }
                _ => Sent::Unreadable,
            }
        });
    }
    if wrapper.packet_type.enum_value() == Ok(PacketType::CONNECTION) {
        return ConnectionPacket::parse_from_bytes(&wrapper.data).map_or(Sent::Unreadable, |c| {
            Sent::Connection {
                meeting_id: c.meeting_id,
            }
        });
    }
    let Ok(media) = MediaPacket::parse_from_bytes(&wrapper.data) else {
        return Sent::Unreadable;
    };
    match media.media_type.enum_value() {
        Ok(MediaType::HEARTBEAT) => {
            media
                .heartbeat_metadata
                .as_ref()
                .map_or(Sent::Unreadable, |meta| Sent::Heartbeat {
                    audio: meta.audio_enabled,
                    video: meta.video_enabled,
                })
        }
        Ok(MediaType::RTT) => Sent::RttProbe,
        Ok(MediaType::KEYFRAME_REQUEST) => Sent::KeyframeRequest {
            target_user: String::from_utf8_lossy(&media.user_id).into_owned(),
            stream: String::from_utf8_lossy(&media.data).into_owned(),
        },
        _ => Sent::Unreadable,
    }
}

/// One call the driver made on the fake.
#[derive(Debug, Clone, PartialEq)]
enum Call {
    Api(ApiCall),
    Open {
        connection: ConnectionId,
        token_request: u32,
    },
    Close(ConnectionId),
    Send {
        connection: ConnectionId,
        sent: Sent,
        delivery: Delivery,
    },
    Route(Option<ConnectionId>),
    StartCapture(CaptureDevice),
    StopCapture(CaptureDevice),
    SelectSpeaker(u32, String),
    ForceKeyframe,
    AddVoice(SessionId, bool),
    FlushVoice(SessionId),
    RemoveVoice(SessionId),
    Mute(SessionId, bool),
    StartDecoder(SessionId, StreamKind),
    StopDecoder(SessionId, StreamKind),
    FlushDecoder(SessionId, StreamKind),
}

/// The camera the tests publish: 1 Mbps cap at 30 fps, the browser's
/// defaults.
const TEST_CAMERA_KBPS: u32 = 1_000;

impl Default for CameraRate {
    fn default() -> Self {
        CameraRate::new(TEST_CAMERA_KBPS, 30)
    }
}

/// Records every call. With `auto`, answers like a friendly meeting-api
/// and relay would: admitted, tokens, connections that open.
#[derive(Default)]
struct FakeIo {
    user_id: Option<String>,
    calls: Vec<Call>,
    voices: BTreeSet<SessionId>,
    decoders: BTreeSet<(SessionId, StreamKind)>,
    audio: Vec<SessionId>,
    /// Video packets handed to a running decoder.
    video: Vec<(SessionId, StreamKind)>,
    /// The running decoders' generations, as the real decoders keep them.
    generations: std::collections::BTreeMap<(SessionId, StreamKind), u64>,
    /// The last tile sizes per stream.
    tiles: std::collections::BTreeMap<StreamKind, Vec<(SessionId, u16, u16)>>,
    started: u64,
    auto: bool,
    /// The driver's queue, for the answers `auto` gives.
    events: Option<EventSender>,
    shut_down: bool,
    /// A copy of `calls` the test keeps when the driver runs on its own task.
    log: Option<Arc<std::sync::Mutex<Vec<Call>>>>,
    /// Capture was asked for before `set_user`.
    capture_before_user: bool,
    /// With `auto`, meeting-api says we host.
    host: bool,
    /// Every capture start: device, start id, the device picked.
    starts: Vec<(CaptureDevice, u32, Option<String>)>,
    /// The real camera rate controller, as the capture side would own it.
    camera_rate: Arc<CameraRate>,
    /// Real decode threads behind the fake's books, for tests that need a
    /// picture to come out (see [`FakeIo::with_real_video`]).
    real_video: Option<crate::call::video::VideoDecoders>,
    /// Every packet sent, as bytes.
    sent_bytes: Vec<Vec<u8>>,
}

impl FakeIo {
    fn record(&mut self, call: Call) {
        if let Some(log) = &self.log {
            if let Ok(mut log) = log.lock() {
                log.push(call.clone());
            }
        }
        self.calls.push(call);
    }

    fn answer(&self, event: Event) {
        if let (true, Some(events)) = (self.auto, self.events.clone()) {
            tokio::spawn(async move { events.send(event).await });
        }
    }

    /// From now on, decoders are the real ones (`call::video`), reporting
    /// on the driver's queue; the fake keeps its books as before.
    fn with_real_video(&mut self) {
        let events = self.events.clone().expect("the driver's queue");
        self.real_video = Some(crate::call::video::VideoDecoders::new(events));
    }
}

impl Io for FakeIo {
    fn set_user(&mut self, user_id: &str) {
        self.user_id = Some(user_id.to_string());
    }

    fn meeting_api(&mut self, call: ApiCall) {
        self.record(Call::Api(call.clone()));
        let answer = match call {
            ApiCall::Join => ApiAnswer::Join(JoinAnswer::Admitted {
                user_id: videocall_core::model::UserId::new("me@x"),
                host: videocall_core::model::HostFacts {
                    is_host: self.host,
                    host_user: self
                        .host
                        .then(|| videocall_core::model::UserId::new("me@x")),
                    waiting_room: self.host.then_some(true),
                },
            }),
            ApiCall::FetchToken { request } => ApiAnswer::Token {
                request,
                outcome: TokenOutcome::Ok { lifetime_ms: None },
            },
            ApiCall::Leave => ApiAnswer::Left,
            ApiCall::ListParticipants => ApiAnswer::ParticipantsFailed,
            ApiCall::PollMeeting | ApiCall::PollAdmission => return,
            // A guest never lists or acts; a host test answers by hand.
            ApiCall::ListWaiting | ApiCall::Host(_) => return,
        };
        self.answer(Event::MeetingApi(answer));
    }

    fn open(
        &mut self,
        connection: ConnectionId,
        _relay: RelayIndex,
        _transport: TransportKind,
        token_request: u32,
    ) {
        self.record(Call::Open {
            connection,
            token_request,
        });
        self.answer(Event::Transport {
            connection,
            change: TransportChange::Opened,
        });
    }

    fn close(&mut self, connection: ConnectionId) {
        self.record(Call::Close(connection));
    }

    fn send(&mut self, connection: ConnectionId, bytes: Vec<u8>, delivery: Delivery) {
        let sent = decode(&bytes, self.user_id.as_deref().unwrap_or_default());
        self.sent_bytes.push(bytes);
        self.record(Call::Send {
            connection,
            sent,
            delivery,
        });
    }

    fn route_media(&mut self, connection: Option<ConnectionId>) {
        self.record(Call::Route(connection));
    }

    fn start_capture(&mut self, device: CaptureDevice, start: u32, chosen: Option<&DeviceId>) {
        self.capture_before_user |= self.user_id.is_none();
        self.starts
            .push((device, start, chosen.map(|id| id.0.clone())));
        self.record(Call::StartCapture(device));
        self.answer(Event::Capture {
            device,
            start,
            report: CaptureReport::Started,
        });
    }

    fn stop_capture(&mut self, device: CaptureDevice) {
        self.record(Call::StopCapture(device));
    }

    fn force_keyframe(&mut self) {
        self.record(Call::ForceKeyframe);
    }

    fn select_speaker(&mut self, switch: u32, device: &DeviceId) {
        self.record(Call::SelectSpeaker(switch, device.0.clone()));
    }

    fn camera_rate(&self) -> Arc<CameraRate> {
        self.camera_rate.clone()
    }

    fn add_voice(&mut self, session: SessionId, _level: Arc<AtomicU32>, muted: bool) {
        self.voices.insert(session);
        self.record(Call::AddVoice(session, muted));
    }

    fn flush_voice(&mut self, session: SessionId) {
        self.record(Call::FlushVoice(session));
    }

    fn remove_voice(&mut self, session: SessionId) {
        self.voices.remove(&session);
        self.record(Call::RemoveVoice(session));
    }

    fn mute_voice(&mut self, session: SessionId, muted: bool) {
        self.record(Call::Mute(session, muted));
    }

    fn start_decoder(&mut self, session: SessionId, stream: StreamKind, slot: Arc<FrameSlot>) {
        if self.decoders.insert((session, stream)) {
            self.started += 1;
            self.generations.insert((session, stream), self.started);
        }
        if let Some(real) = &mut self.real_video {
            real.start(crate::call::video::Stream::new(session, stream), slot);
        }
        self.record(Call::StartDecoder(session, stream));
    }

    fn stop_decoder(&mut self, session: SessionId, stream: StreamKind) {
        self.decoders.remove(&(session, stream));
        self.generations.remove(&(session, stream));
        if let Some(real) = &mut self.real_video {
            real.stop(crate::call::video::Stream::new(session, stream));
        }
        self.record(Call::StopDecoder(session, stream));
    }

    fn flush_decoder(&mut self, session: SessionId, stream: StreamKind) {
        if let Some(real) = &mut self.real_video {
            real.flush(crate::call::video::Stream::new(session, stream));
        }
        self.record(Call::FlushDecoder(session, stream));
    }

    fn set_tiles(&mut self, stream: StreamKind, tiles: &[(SessionId, u16, u16)]) {
        if let Some(real) = &mut self.real_video {
            real.set_tiles(stream, tiles);
        }
        self.tiles.insert(stream, tiles.to_vec());
    }

    fn audio(&mut self, session: SessionId, _media: &MediaPacket) {
        if self.voices.contains(&session) {
            self.audio.push(session);
        }
    }

    fn video(&mut self, session: SessionId, stream: StreamKind, media: MediaPacket) {
        if self.decoders.contains(&(session, stream)) {
            self.video.push((session, stream));
        }
        if let Some(real) = &mut self.real_video {
            real.on_video(crate::call::video::Stream::new(session, stream), media);
        }
    }

    fn is_current_decoder(&self, session: SessionId, stream: StreamKind, generation: u64) -> bool {
        match &self.real_video {
            Some(real) => {
                real.is_current(crate::call::video::Stream::new(session, stream), generation)
            }
            None => self.generations.get(&(session, stream)) == Some(&generation),
        }
    }

    fn mic_level(&self) -> f32 {
        0.0
    }

    fn voices(&self) -> BTreeSet<SessionId> {
        self.voices.clone()
    }

    fn decoders(&self) -> BTreeSet<(SessionId, StreamKind)> {
        self.decoders.clone()
    }

    fn shutdown(&mut self) -> Shutdown {
        self.shut_down = true;
        Box::pin(async {})
    }
}

/// Records the UI deltas and ticks.
#[derive(Default)]
struct Recorder {
    deltas: Vec<UiDelta>,
    ticks: usize,
    /// The tick count, readable while the run loop owns the driver.
    shared_ticks: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl Observer for Recorder {
    fn on_step(&mut self, _state: &ClientState, deltas: &[UiDelta], _measure: &Measurements) {
        self.deltas.extend_from_slice(deltas);
    }

    fn on_tick(&mut self, _state: &ClientState, _measure: &Measurements) {
        self.ticks += 1;
        if let Some(shared) = &self.shared_ticks {
            shared.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

type TestDriver = Driver<FakeIo, Recorder>;

fn driver_with(config: videocall_core::model::Config, mut io: FakeIo) -> (TestDriver, EventSender) {
    let (events, queue) = queue();
    io.events = Some(events.clone());
    let driver = Driver::new(
        config,
        MEETING,
        io,
        Recorder::default(),
        events.clone(),
        queue,
    );
    (driver, events)
}

/// The fake calls each effect should become. Timers and UI deltas never reach the fake.
fn expected_calls(effects: &[Effect]) -> Vec<Call> {
    effects
        .iter()
        .filter_map(|effect| {
            Some(match effect {
                Effect::MeetingApi(call) => Call::Api(call.clone()),
                Effect::OpenConnection {
                    connection,
                    token_request,
                    ..
                } => Call::Open {
                    connection: *connection,
                    token_request: *token_request,
                },
                Effect::CloseConnection { connection } => Call::Close(*connection),
                Effect::Send {
                    connection,
                    packet,
                    delivery,
                } => Call::Send {
                    connection: *connection,
                    sent: match packet {
                        Outbound::Connection => Sent::Connection {
                            meeting_id: MEETING.into(),
                        },
                        Outbound::Heartbeat { audio, video } => Sent::Heartbeat {
                            audio: *audio,
                            video: *video,
                        },
                        Outbound::RttProbe => Sent::RttProbe,
                        Outbound::KeyframeRequest {
                            target_user,
                            stream,
                            ..
                        } => Sent::KeyframeRequest {
                            target_user: target_user.0.clone(),
                            stream: match stream {
                                StreamKind::Camera => "VIDEO",
                                StreamKind::Screen => "SCREEN",
                            }
                            .into(),
                        },
                    },
                    delivery: *delivery,
                },
                Effect::RouteMedia { connection } => Call::Route(*connection),
                Effect::StartVideoDecoder { session, stream } => {
                    Call::StartDecoder(*session, *stream)
                }
                Effect::StopVideoDecoder { session, stream } => {
                    Call::StopDecoder(*session, *stream)
                }
                Effect::FlushVideoDecoder { session, stream } => {
                    Call::FlushDecoder(*session, *stream)
                }
                Effect::AddVoice { session, muted } => Call::AddVoice(*session, *muted),
                Effect::FlushVoice { session } => Call::FlushVoice(*session),
                Effect::RemoveVoice { session } => Call::RemoveVoice(*session),
                Effect::MuteVoice { session, muted } => Call::Mute(*session, *muted),
                Effect::StartMicrophone { .. } => Call::StartCapture(CaptureDevice::Microphone),
                Effect::StopMicrophone => Call::StopCapture(CaptureDevice::Microphone),
                Effect::StartCamera { .. } => Call::StartCapture(CaptureDevice::Camera),
                Effect::StopCamera => Call::StopCapture(CaptureDevice::Camera),
                Effect::ForceKeyframe => Call::ForceKeyframe,
                Effect::SelectSpeaker { switch, device } => {
                    Call::SelectSpeaker(*switch, device.0.clone())
                }
                // Kept by the driver itself (see `media_source`).
                Effect::AcceptMedia { .. } => return None,
                Effect::ArmTimer { .. }
                | Effect::CancelTimer { .. }
                | Effect::DrawBackoff
                | Effect::Ui(_) => return None,
            })
        })
        .collect()
}

fn book(state: &ClientState) -> BTreeSet<(TimerId, u32)> {
    state
        .timers
        .armed
        .iter()
        .map(|(timer, generation)| (*timer, *generation))
        .collect()
}

/// One client step of a checker trace.
struct TraceStep {
    event: Event,
    effects: Vec<Effect>,
    after: ClientState,
}

/// The shortest path in `scenario` to `situation`, as client steps.
fn path(
    scenario: &Scenario,
    situation: impl Fn(&ClientState, &Arena) -> bool + 'static,
) -> (ClientState, Vec<TraceStep>) {
    let trace = witness::<CallClient>(scenario, situation).expect("the checker reaches it");
    let initial = trace.initial.machines[&client_id()].clone();
    let steps = trace
        .steps
        .iter()
        .filter(|step| step.machine.as_ref() == Some(&client_id()))
        .filter_map(|step| {
            Some(TraceStep {
                event: step.event.clone()?,
                effects: step.effects.clone(),
                after: step.world.machines[&client_id()].clone(),
            })
        })
        .collect();
    (initial, steps)
}

/// Feeds every step through the driver and checks effects, state, fake
/// calls and the timer table against the checker's. Returns the driver.
fn replay(initial: &ClientState, steps: &[TraceStep]) -> TestDriver {
    let (mut driver, _events) = driver_with(initial.config.clone(), FakeIo::default());
    assert_eq!(driver.state(), initial, "replays start from a fresh client");
    for (index, step) in steps.iter().enumerate() {
        let before = driver.io().calls.len();
        let performed = driver.handle(step.event.clone());
        let at = format!("step {index}: {:?}", step.event);
        assert_eq!(performed, step.effects, "effects differ at {at}");
        assert_eq!(driver.state(), &step.after, "state differs at {at}");
        assert_eq!(
            driver.io().calls[before..],
            expected_calls(&step.effects)[..],
            "fake calls differ at {at}"
        );
        assert_eq!(
            driver.armed_timers(),
            book(&step.after),
            "timer table differs at {at}"
        );
        assert!(
            driver.io().calls[before..].iter().all(|call| !matches!(
                call,
                Call::Send {
                    sent: Sent::Unreadable,
                    ..
                }
            )),
            "the driver built a packet the relay could not read at {at}"
        );
    }
    driver
}

/// `single_relay_connect` from a fresh client (no prelude), with the
/// budgets cut to what the three paths need so the search stays small.
fn connect_scenario() -> Scenario {
    let mut scenario = configurations::single_relay_connect();
    scenario.prelude.clear();
    scenario.budgets.joins = 1;
    scenario.budgets.token_fatal = false;
    scenario.budgets.fatal_link_failures = 0;
    scenario.budgets.token_expiries = 0;
    scenario.budgets.token_window_ends = 0;
    scenario.budgets.relay_meeting_ended = 0;
    scenario.budgets.late_fires = 0;
    scenario.budgets.late_transport = 0;
    scenario.budgets.token_transients = 0;
    scenario
}

fn opens(driver: &TestDriver) -> Vec<(ConnectionId, u32)> {
    driver
        .io()
        .calls
        .iter()
        .filter_map(|call| match call {
            Call::Open {
                connection,
                token_request,
            } => Some((*connection, *token_request)),
            _ => None,
        })
        .collect()
}

fn token_requests(driver: &TestDriver) -> Vec<u32> {
    driver
        .io()
        .calls
        .iter()
        .filter_map(|call| match call {
            Call::Api(ApiCall::FetchToken { request }) => Some(*request),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn witness_connect() {
    let (initial, steps) = path(&connect_scenario(), |state, _| {
        state.phase == CallPhase::Connected && state.session.is_some()
    });
    let driver = replay(&initial, &steps);
    let calls = &driver.io().calls;
    // Join, a token, one connection, then CONNECTION and a heartbeat on it.
    assert_eq!(calls.first(), Some(&Call::Api(ApiCall::Join)));
    let [(connection, request)] = opens(&driver)[..] else {
        panic!("one connection: {calls:?}");
    };
    assert_eq!(token_requests(&driver), vec![request]);
    let sent: Vec<&Sent> = calls
        .iter()
        .filter_map(|call| match call {
            Call::Send {
                connection: c,
                sent,
                delivery: Delivery::Reliable,
            } if *c == connection => Some(sent),
            _ => None,
        })
        .collect();
    assert_eq!(
        sent[..2],
        [
            &Sent::Connection {
                meeting_id: MEETING.into()
            },
            &Sent::Heartbeat {
                audio: false,
                video: false
            }
        ]
    );
    assert_eq!(driver.media_route(), Some(connection));
    assert!(driver.observer().deltas.contains(&UiDelta::Phase));
}

#[tokio::test(start_paused = true)]
async fn witness_link_loss_reconnects_with_the_held_token() {
    let (initial, steps) = path(&connect_scenario(), |state, arena| {
        state.phase == CallPhase::Connected && arena.elected_links_lost == 1
    });
    let driver = replay(&initial, &steps);
    let opened = opens(&driver);
    assert_eq!(opened.len(), 2, "{:?}", driver.io().calls);
    let requests = token_requests(&driver);
    assert_eq!(requests.len(), 1, "the browser reuses a valid token");
    assert_eq!(
        opened[1].1, requests[0],
        "the new connection presents the held token"
    );
    assert_ne!(opened[0].0, opened[1].0);
    // Media went nowhere while the link was down, then to the new one.
    let routes: Vec<Option<ConnectionId>> = driver
        .io()
        .calls
        .iter()
        .filter_map(|call| match call {
            Call::Route(route) => Some(*route),
            _ => None,
        })
        .collect();
    assert_eq!(
        routes,
        vec![Some(opened[0].0), None, Some(opened[1].0)],
        "routes"
    );
    // The first reconnect waits the browser's flat 500 ms, no draw.
    assert!(steps
        .iter()
        .any(|step| step.effects.iter().any(|effect| matches!(
            effect,
            Effect::ArmTimer {
                timer: TimerId::Backoff,
                duration_ms: 500,
                ..
            }
        ))));
}

/// The second failure in a row asks the environment for a draw: the
/// driver answers it after the step, and the core arms the browser's
/// jittered delay from it.
#[tokio::test(start_paused = true)]
async fn the_driver_answers_the_backoff_draw() {
    let mut scenario = connect_scenario();
    scenario.budgets.link_drops = 2;
    scenario.budgets.backoff_fires = 1;
    let (initial, steps) = path(&scenario, |state, _| {
        state.attempt == videocall_core::model::Attempt::AwaitingDraw
    });
    let mut driver = replay(&initial, &steps);
    assert!(driver
        .armed_timers()
        .iter()
        .all(|(timer, _)| *timer != TimerId::Backoff));
    driver.answer_pending();
    let state = driver.state();
    assert_eq!(state.attempt, videocall_core::model::Attempt::Backoff);
    // 2 × 500 ms, plus up to half of it.
    assert!(
        (1_000..1_500).contains(&state.backoff_delay_ms),
        "{}",
        state.backoff_delay_ms
    );
    assert!(driver
        .armed_timers()
        .iter()
        .any(|(timer, _)| *timer == TimerId::Backoff));
}

#[tokio::test(start_paused = true)]
async fn witness_leave_mid_reconnect() {
    let (initial, steps) = path(&connect_scenario(), |state, arena| {
        matches!(state.phase, CallPhase::Leaving { .. }) && arena.elected_links_lost == 1
    });
    let leave = steps
        .iter()
        .position(|step| step.event == Event::Ui(UiCommand::Leave))
        .expect("the user leaves");
    let before_leave = if leave == 0 {
        &initial
    } else {
        &steps[leave - 1].after
    };
    assert_eq!(
        before_leave.phase,
        CallPhase::Reconnecting,
        "left mid-reconnect"
    );
    let mut driver = replay(&initial, &steps);
    assert_eq!(driver.media_route(), None);
    // Everything but the leave timeout is cancelled.
    let armed: Vec<TimerId> = driver.armed_timers().into_iter().map(|(t, _)| t).collect();
    assert_eq!(armed, vec![TimerId::LeaveTimeout]);
    assert_eq!(
        driver.io().calls.last(),
        Some(&Call::Api(ApiCall::Leave)),
        "meeting-api hears we left"
    );
    // A backoff timer cancelled by the leave may still fire: harmless.
    let stale = steps
        .iter()
        .flat_map(|step| &step.effects)
        .find_map(|effect| match effect {
            Effect::ArmTimer {
                timer: TimerId::Backoff,
                generation,
                ..
            } => Some(*generation),
            _ => None,
        })
        .expect("a backoff was armed");
    let calls = driver.io().calls.len();
    assert!(driver
        .handle(Event::TimerFired {
            timer: TimerId::Backoff,
            generation: stale,
        })
        .is_empty());
    assert_eq!(driver.io().calls.len(), calls);
    driver.handle(Event::MeetingApi(ApiAnswer::Left));
    assert_eq!(
        driver.state().phase,
        CallPhase::Ended {
            reason: EndReason::Left,
            error: false
        }
    );
}

fn wrap(packet_type: PacketType, session_id: u64, user_id: &str, data: Vec<u8>) -> PacketWrapper {
    PacketWrapper {
        packet_type: packet_type.into(),
        session_id,
        user_id: user_id.as_bytes().to_vec(),
        data,
        ..Default::default()
    }
}

fn joined(session: u64, user_id: &str) -> PacketWrapper {
    let meeting = MeetingPacket {
        event_type: MeetingEventType::PARTICIPANT_JOINED.into(),
        target_user_id: user_id.as_bytes().to_vec(),
        session_id: session,
        display_name: b"Ana".to_vec(),
        ..Default::default()
    };
    wrap(
        PacketType::MEETING,
        0,
        "system",
        meeting.write_to_bytes().expect("meeting"),
    )
}

fn audio(session: u64, user_id: &str, seq: u64) -> PacketWrapper {
    let media = MediaPacket {
        media_type: MediaType::AUDIO.into(),
        user_id: user_id.as_bytes().to_vec(),
        data: vec![1, 2, 3],
        audio_metadata: Some(AudioMetadata {
            sequence: seq,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    wrap(
        PacketType::MEDIA,
        session,
        user_id,
        media.write_to_bytes().expect("media"),
    )
}

fn heartbeat(session: u64, user_id: &str, video: bool) -> PacketWrapper {
    let media = MediaPacket {
        media_type: MediaType::HEARTBEAT.into(),
        user_id: user_id.as_bytes().to_vec(),
        heartbeat_metadata: Some(HeartbeatMetadata {
            audio_enabled: true,
            video_enabled: video,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    wrap(
        PacketType::MEDIA,
        session,
        user_id,
        media.write_to_bytes().expect("media"),
    )
}

/// Drives a driver to Connected as session 100 through `handle`.
fn connected() -> (TestDriver, ConnectionId) {
    let (initial, steps) = path(&connect_scenario(), |state, _| {
        state.phase == CallPhase::Connected && state.session.is_some()
    });
    let driver = replay(&initial, &steps);
    let connection = driver.state().elected.expect("elected");
    (driver, connection)
}

#[tokio::test(start_paused = true)]
async fn media_takes_the_fast_path_and_is_reported_once_per_window() {
    let (mut driver, connection) = connected();
    let own = driver.state().session.expect("our session").0;
    // Media before the peer is known: the core hears of it first, adds an
    // unverified peer with a voice, and the packet then goes to it.
    driver.on_packet(connection, &audio(7, "ana@x", 1));
    assert!(driver.state().peer(SessionId(7)).is_some());
    assert!(driver.io().voices.contains(&SessionId(7)));
    for seq in 2..=50 {
        driver.on_packet(connection, &audio(7, "ana@x", seq));
    }
    assert_eq!(driver.io().audio.len(), 50, "straight to the voice");
    // Our own session's media is never played.
    driver.on_packet(connection, &audio(own, "me@x", 1));
    assert!(!driver.io().voices.contains(&SessionId(own)));
    // One MediaSeen per window: a hundred packets were one model step.
    let window = driver
        .state()
        .timers
        .armed
        .get(&TimerId::Liveness)
        .copied()
        .expect("liveness armed");
    assert!(driver
        .state()
        .peer(SessionId(7))
        .is_some_and(|p| p.seen_this_window));
    driver.handle(Event::TimerFired {
        timer: TimerId::Liveness,
        generation: window,
    });
    let peer = driver.state().peer(SessionId(7)).expect("still here");
    assert!(!peer.seen_this_window && peer.missed_windows == 0);
    driver.on_packet(connection, &audio(7, "ana@x", 51));
    assert!(
        driver
            .state()
            .peer(SessionId(7))
            .is_some_and(|p| p.seen_this_window),
        "the next window hears of it again"
    );
}

/// A browser peer with payload encryption on: its key packets mark it and
/// are never answered, its media plays nowhere, and its encrypted media
/// keeps it in the call. Garbage from anyone else adds nobody.
#[tokio::test(start_paused = true)]
async fn a_peer_with_payload_encryption_is_kept_but_never_played_or_answered() {
    let (mut driver, connection) = connected();
    let ana = SessionId(7);
    driver.on_packet(connection, &joined(7, "ana@x"));
    driver.on_packet(connection, &heartbeat(7, "ana@x", true));
    driver.handle(Event::Ui(UiCommand::SetVisible(vec![ana])));
    assert!(driver.io().decoders.contains(&(ana, StreamKind::Camera)));
    assert!(driver.io().voices.contains(&ana));
    let sends = |driver: &TestDriver| {
        driver
            .io()
            .calls
            .iter()
            .filter(|call| matches!(call, Call::Send { .. }))
            .count()
    };
    let before = sends(&driver);
    for packet_type in [PacketType::RSA_PUB_KEY, PacketType::AES_KEY] {
        for _ in 0..10 {
            driver.on_packet(connection, &wrap(packet_type, 7, "ana@x", vec![0x30; 64]));
        }
    }
    assert_eq!(
        sends(&driver),
        before,
        "no key exchange reply, nothing sent"
    );
    assert!(driver.state().peer(ana).is_some_and(|peer| peer.unreadable));
    assert!(driver.io().decoders.is_empty());
    assert!(!driver.io().voices.contains(&ana));
    assert_eq!(driver.encryption_logged.len(), 1, "one log line per peer");

    // Its encrypted media: never played, and it keeps the peer heard from.
    let played = driver.io().audio.len();
    let encrypted = |driver: &mut TestDriver| {
        for _ in 0..20 {
            driver.on_packet(
                connection,
                &wrap(PacketType::MEDIA, 7, "ana@x", vec![0xff; 40]),
            );
        }
    };
    for _ in 0..4 {
        encrypted(&mut driver);
        let window = driver.state().timers.armed[&TimerId::Liveness];
        driver.handle(Event::TimerFired {
            timer: TimerId::Liveness,
            generation: window,
        });
        let peer = driver.state().peer(ana).expect("kept by its packets");
        assert_eq!(peer.missed_windows, 0);
    }
    driver.on_packet(connection, &audio(7, "ana@x", 1));
    assert_eq!(driver.io().audio.len(), played, "nothing of it plays");
    assert!(driver.io().decoders.is_empty());

    // Garbage from a session that never sent a key is no evidence.
    driver.on_packet(
        connection,
        &wrap(PacketType::MEDIA, 8, "bo@x", vec![0xff; 40]),
    );
    assert!(driver.state().peer(SessionId(8)).is_none());
}

#[tokio::test(start_paused = true)]
async fn decoders_follow_the_core_and_report_back() {
    let (mut driver, connection) = connected();
    driver.on_packet(connection, &joined(7, "ana@x"));
    driver.on_packet(connection, &heartbeat(7, "ana@x", true));
    assert!(driver.io().decoders.is_empty(), "not visible yet");
    driver.handle(Event::Ui(UiCommand::SetVisible(vec![SessionId(7)])));
    assert!(driver
        .io()
        .decoders
        .contains(&(SessionId(7), StreamKind::Camera)));
    // A stale report (an older decoder of the same session) never reaches
    // the core: no keyframe is asked for.
    let generation = driver.io().generations[&(SessionId(7), StreamKind::Camera)];
    driver.input(Input::Decoder {
        session: SessionId(7),
        stream: StreamKind::Camera,
        generation: generation - 1,
        report: DecoderReport::NeedKeyframe,
    });
    assert!(!driver.io().calls.iter().any(|call| matches!(
        call,
        Call::Send {
            sent: Sent::KeyframeRequest { .. },
            ..
        }
    )));
    // The decoder needs a keyframe: it reports, the core asks.
    driver.input(Input::Decoder {
        session: SessionId(7),
        stream: StreamKind::Camera,
        generation,
        report: DecoderReport::NeedKeyframe,
    });
    driver.tick();
    assert!(driver.io().calls.iter().any(|call| matches!(
        call,
        Call::Send {
            sent: Sent::KeyframeRequest { target_user, stream },
            ..
        } if target_user == "ana@x" && stream == "VIDEO"
    )));
    assert!(driver.observer().ticks > 0);
    // Hidden again: the decoder stops.
    driver.handle(Event::Ui(UiCommand::SetVisible(Vec::new())));
    assert!(driver.io().decoders.is_empty());
}

#[tokio::test(start_paused = true)]
async fn our_user_in_a_browser_tab_is_a_peer_we_hear_and_see() {
    // The same account in Chrome shows up in the CLI.
    // As in the browser, only our own session is left out.
    let (mut driver, connection) = connected();
    let own = driver.state().session.expect("our session").0;
    let tab = 7;
    driver.on_packet(connection, &joined(tab, "me@x"));
    driver.on_packet(connection, &heartbeat(tab, "me@x", true));
    let peer = driver
        .state()
        .peer(SessionId(tab))
        .expect("the tab is a peer");
    assert_eq!(
        peer.verified_user().map(|user| user.0.as_str()),
        Some("me@x")
    );
    assert!(driver.io().voices.contains(&SessionId(tab)));
    driver.on_packet(connection, &audio(tab, "me@x", 1));
    assert_eq!(driver.io().audio.len(), 1, "its audio is played");
    driver.handle(Event::Ui(UiCommand::SetVisible(vec![SessionId(tab)])));
    assert!(driver
        .io()
        .decoders
        .contains(&(SessionId(tab), StreamKind::Camera)));
    // Our own session, announced or heard, never is.
    driver.on_packet(connection, &joined(own, "me@x"));
    driver.on_packet(connection, &audio(own, "me@x", 2));
    assert!(driver.state().peer(SessionId(own)).is_none());
    assert!(!driver.io().voices.contains(&SessionId(own)));
    assert_eq!(driver.io().audio.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_run_loop_joins_connects_and_leaves() {
    let io = FakeIo {
        auto: true,
        ..FakeIo::default()
    };
    let config = configurations::single_relay_connect().config;
    let (driver, events) = driver_with(config, io);
    let (inbound_tx, inbound_rx) = session::inbound_queue();
    let run = tokio::spawn(driver.run(inbound_rx));
    // Give the fake's answers time to come back (paused time auto-advances).
    tokio::time::sleep(Duration::from_millis(50)).await;
    let assigned = wrap(PacketType::SESSION_ASSIGNED, 100, "system", Vec::new());
    inbound_tx.offer(
        ConnectionId(0),
        &assigned.write_to_bytes().expect("wrapper"),
    );
    // Stay a while: heartbeats and RTT probes run on their timers.
    tokio::time::sleep(Duration::from_secs(12)).await;
    events.send(Event::Ui(UiCommand::Leave)).await;
    let last = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the loop ends")
        .expect("no panic");
    assert_eq!(
        last.phase,
        CallPhase::Ended {
            reason: EndReason::Left,
            error: false
        }
    );
}

#[tokio::test(start_paused = true)]
async fn capture_starts_after_admission_and_toggles_reach_the_fake() {
    let mut config = configurations::single_relay_connect().config;
    config.microphone_available = true;
    config.start_with_microphone = true;
    let (mut driver, _events) = driver_with(config, FakeIo::default());
    driver.handle(Event::Ui(UiCommand::Join));
    assert_eq!(
        driver.io().calls[..],
        [Call::Api(ApiCall::Join)][..],
        "nothing is captured before admission"
    );
    driver.handle(Event::MeetingApi(ApiAnswer::Join(JoinAnswer::Admitted {
        user_id: videocall_core::model::UserId::new("me@x"),
        host: Default::default(),
    })));
    assert_eq!(driver.io().user_id.as_deref(), Some("me@x"));
    assert!(driver
        .io()
        .calls
        .contains(&Call::StartCapture(CaptureDevice::Microphone)));
    assert!(
        !driver.io().capture_before_user,
        "the user id reaches the handlers before capture starts"
    );
    driver.handle(Event::Capture {
        device: CaptureDevice::Microphone,
        start: 1,
        report: CaptureReport::Started,
    });
    driver.handle(Event::Ui(UiCommand::SetMicrophone(false)));
    assert_eq!(
        driver.io().calls.last(),
        Some(&Call::StopCapture(CaptureDevice::Microphone))
    );
}

/// A capture race, end to end through the driver: the mic runs as
/// start 1 and faults; before its `Failed` is read the user turns the mic
/// off and on (start 2). The late `Failed` is about start 1 and must not
/// turn start 2 off in the core while the device captures; start 2's
/// `Started` then turns it on, and the heartbeat says so.
#[tokio::test(start_paused = true)]
async fn a_late_failure_of_an_old_start_leaves_the_new_start_alone() {
    let mut scenario = connect_scenario();
    scenario.config.microphone_available = true;
    let (initial, steps) = path(&scenario, |state, _| {
        state.phase == CallPhase::Connected && state.session.is_some()
    });
    let mut driver = replay(&initial, &steps);
    let connection = driver.state().elected.expect("elected");
    let mic = |start, report| Event::Capture {
        device: CaptureDevice::Microphone,
        start,
        report,
    };
    driver.handle(Event::Ui(UiCommand::SetMicrophone(true)));
    driver.handle(mic(1, CaptureReport::Started));
    assert_eq!(driver.state().local.microphone.capture, Capture::On);
    // The fault's `Failed` for start 1 is queued; the user acts first.
    driver.handle(Event::Ui(UiCommand::SetMicrophone(false)));
    driver.handle(Event::Ui(UiCommand::SetMicrophone(true)));
    assert_eq!(
        driver.io().calls.last(),
        Some(&Call::StartCapture(CaptureDevice::Microphone))
    );
    driver.handle(mic(1, CaptureReport::Failed));
    assert_eq!(
        driver.state().local.microphone.capture,
        Capture::Starting,
        "a report about start 1 says nothing about start 2"
    );
    assert!(driver.state().local.microphone.wanted);
    driver.handle(mic(2, CaptureReport::Started));
    assert_eq!(driver.state().local.microphone.capture, Capture::On);
    let heartbeat = driver.io().calls.iter().rev().find_map(|call| match call {
        Call::Send {
            connection: on,
            sent: Sent::Heartbeat { audio, .. },
            ..
        } if *on == connection => Some(*audio),
        _ => None,
    });
    assert_eq!(heartbeat, Some(true), "the room hears the mic is on");
}

/// A connected driver with the microphone configured and no camera.
fn connected_with_microphone() -> TestDriver {
    let mut scenario = connect_scenario();
    scenario.config.microphone_available = true;
    let (initial, steps) = path(&scenario, |state, _| {
        state.phase == CallPhase::Connected && state.session.is_some()
    });
    replay(&initial, &steps)
}

fn capture(device: CaptureDevice, start: u32, report: CaptureReport) -> Event {
    Event::Capture {
        device,
        start,
        report,
    }
}

fn pick(kind: DeviceKind, id: &str) -> Event {
    Event::Ui(UiCommand::SelectDevice {
        kind,
        id: DeviceId::new(id),
    })
}

/// The last heartbeat's (audio, video) flags.
fn last_heartbeat(driver: &TestDriver) -> Option<(bool, bool)> {
    driver.io().calls.iter().rev().find_map(|call| match call {
        Call::Send {
            sent: Sent::Heartbeat { audio, video },
            ..
        } => Some((*audio, *video)),
        _ => None,
    })
}

/// A running microphone moves to the picked device: the fake sees a stop,
/// then a start on the new device under a new id. The old device's late
/// reports change nothing; the new one's `Started` turns it on.
#[tokio::test(start_paused = true)]
async fn switching_a_running_microphone_restarts_it_on_the_new_device() {
    let mut driver = connected_with_microphone();
    let mic = CaptureDevice::Microphone;
    driver.handle(Event::Ui(UiCommand::SetMicrophone(true)));
    driver.handle(capture(mic, 1, CaptureReport::Started));
    let before = driver.io().calls.len();
    driver.handle(pick(DeviceKind::Microphone, "USB Mic"));
    let calls: Vec<&Call> = driver.io().calls[before..]
        .iter()
        .filter(|call| matches!(call, Call::StartCapture(_) | Call::StopCapture(_)))
        .collect();
    assert_eq!(
        calls,
        [&Call::StopCapture(mic), &Call::StartCapture(mic)],
        "stop, then start: never two microphones"
    );
    assert_eq!(
        driver.io().starts.last(),
        Some(&(mic, 2, Some("USB Mic".to_string())))
    );
    // The old device's reports arrive late.
    driver.handle(capture(mic, 1, CaptureReport::Started));
    driver.handle(capture(mic, 1, CaptureReport::Failed));
    assert_eq!(driver.state().local.microphone.capture, Capture::Starting);
    assert!(driver.state().local.microphone.wanted);
    driver.handle(capture(mic, 2, CaptureReport::Started));
    assert_eq!(driver.state().local.microphone.capture, Capture::On);
    assert_eq!(last_heartbeat(&driver), Some((true, false)));
}

/// Picking while off only remembers; the next start opens the picked
/// device. A camera picked without one configured at launch can be turned
/// on.
#[tokio::test(start_paused = true)]
async fn switching_while_off_opens_the_picked_device_at_the_next_start() {
    let mut driver = connected_with_microphone();
    assert!(!driver.state().local.camera.available);
    let before = driver.io().calls.len();
    driver.handle(pick(DeviceKind::Camera, "1"));
    assert!(
        !driver.io().calls[before..]
            .iter()
            .any(|call| matches!(call, Call::StartCapture(_))),
        "nothing opens while the camera is off"
    );
    driver.handle(Event::Ui(UiCommand::SetCamera(true)));
    assert_eq!(
        driver.io().starts.last(),
        Some(&(CaptureDevice::Camera, 1, Some("1".to_string())))
    );
}

/// The picked device fails to open while the old one worked: the
/// driver reopens the old one, the selection goes back to it, and the
/// screen says so. The room never hears the microphone go off.
#[tokio::test(start_paused = true)]
async fn a_picked_device_that_fails_to_open_falls_back_to_the_working_one() {
    let mut driver = connected_with_microphone();
    let mic = CaptureDevice::Microphone;
    let first = driver.state().local.microphone.selected.clone();
    driver.handle(Event::Ui(UiCommand::SetMicrophone(true)));
    driver.handle(capture(mic, 1, CaptureReport::Started));
    driver.handle(pick(DeviceKind::Microphone, "Broken"));
    driver.handle(capture(mic, 2, CaptureReport::Failed));
    let local = &driver.state().local.microphone;
    assert_eq!(local.capture, Capture::Starting, "reopening the old one");
    assert_eq!(local.selected, first);
    assert_eq!(
        driver
            .io()
            .starts
            .last()
            .map(|(device, start, _)| (*device, *start)),
        Some((mic, 3))
    );
    assert!(driver
        .observer()
        .deltas
        .contains(&UiDelta::Notice(Notice::MicrophoneSwitchFailed)));
    driver.handle(capture(mic, 3, CaptureReport::Started));
    assert_eq!(driver.state().local.microphone.capture, Capture::On);
    assert_eq!(last_heartbeat(&driver), Some((true, false)));
}

/// With nothing to fall back to (the old one failed too), the
/// microphone is off, the room hears so, and the selection stays.
#[tokio::test(start_paused = true)]
async fn a_failed_fallback_is_off_with_a_notice() {
    let mut driver = connected_with_microphone();
    let mic = CaptureDevice::Microphone;
    driver.handle(Event::Ui(UiCommand::SetMicrophone(true)));
    driver.handle(capture(mic, 1, CaptureReport::Started));
    driver.handle(pick(DeviceKind::Microphone, "Broken"));
    driver.handle(capture(mic, 2, CaptureReport::Failed));
    driver.handle(capture(mic, 3, CaptureReport::Failed));
    let local = &driver.state().local.microphone;
    assert_eq!(local.capture, Capture::Off);
    assert!(!local.wanted, "the model never claims it on");
    assert_eq!(last_heartbeat(&driver), Some((false, false)));
    assert!(driver
        .observer()
        .deltas
        .contains(&UiDelta::Notice(Notice::MicrophoneFailed)));
}

/// A speaker switch reaches the fake with its id; a failed answer puts the
/// selection back and says so, and a stale answer is ignored.
#[tokio::test(start_paused = true)]
async fn speaker_switches_reach_the_audio_output_and_are_answered() {
    let mut driver = connected_with_microphone();
    driver.handle(pick(DeviceKind::Speaker, "Desk"));
    assert_eq!(
        driver.io().calls.last(),
        Some(&Call::SelectSpeaker(1, "Desk".into()))
    );
    driver.handle(Event::Speaker {
        switch: 1,
        ok: true,
    });
    driver.handle(pick(DeviceKind::Speaker, "Headset"));
    assert_eq!(
        driver.io().calls.last(),
        Some(&Call::SelectSpeaker(2, "Headset".into()))
    );
    driver.handle(Event::Speaker {
        switch: 1,
        ok: false,
    });
    assert_eq!(
        driver.state().local.speaker.selected,
        Some(DeviceId::new("Headset")),
        "an answer about switch 1 says nothing about switch 2"
    );
    driver.handle(Event::Speaker {
        switch: 2,
        ok: false,
    });
    assert_eq!(
        driver.state().local.speaker.selected,
        Some(DeviceId::new("Desk"))
    );
    assert!(driver
        .observer()
        .deltas
        .contains(&UiDelta::Notice(Notice::SpeakerFailed)));
}

fn video(session: u64, user_id: &str, seq: u64) -> PacketWrapper {
    let media = MediaPacket {
        media_type: MediaType::VIDEO.into(),
        user_id: user_id.as_bytes().to_vec(),
        data: vec![1, 2, 3],
        frame_type: "key".into(),
        video_metadata: Some(videocall_types::protos::media_packet::VideoMetadata {
            sequence: seq,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    wrap(
        PacketType::MEDIA,
        session,
        user_id,
        media.write_to_bytes().expect("media"),
    )
}

fn relay_meeting_ended(message: &str) -> PacketWrapper {
    let meeting = MeetingPacket {
        event_type: MeetingEventType::MEETING_ENDED.into(),
        message: message.into(),
        ..Default::default()
    };
    wrap(
        PacketType::MEETING,
        0,
        "system",
        meeting.write_to_bytes().expect("meeting"),
    )
}

#[tokio::test(start_paused = true)]
async fn media_on_a_connection_not_accepted_is_dropped() {
    let (mut driver, connection) = connected();
    assert_eq!(driver.media_source(), Some(connection));
    let other = ConnectionId(connection.0 + 7);
    for seq in 1..=10 {
        driver.on_packet(other, &audio(7, "ana@x", seq));
    }
    assert!(driver.state().peer(SessionId(7)).is_none(), "not even seen");
    assert!(driver.io().audio.is_empty() && driver.io().voices.is_empty());
    // The accepted one still works.
    driver.on_packet(connection, &audio(7, "ana@x", 11));
    assert_eq!(driver.io().audio, vec![SessionId(7)]);
}

#[tokio::test(start_paused = true)]
async fn voices_start_muted_unless_the_mic_is_known_to_be_on() {
    let (mut driver, connection) = connected();
    // Announced by the relay, nothing heard yet: muted.
    driver.on_packet(connection, &joined(7, "ana@x"));
    // Heard speaking first: unmuted.
    driver.on_packet(connection, &audio(8, "bob@x", 1));
    let calls = &driver.io().calls;
    assert!(
        calls.contains(&Call::AddVoice(SessionId(7), true)),
        "{calls:?}"
    );
    assert!(
        calls.contains(&Call::AddVoice(SessionId(8), false)),
        "{calls:?}"
    );
    // Ana's audio then unmutes her.
    driver.on_packet(connection, &audio(7, "ana@x", 1));
    assert!(driver.io().calls.contains(&Call::Mute(SessionId(7), false)));
}

#[tokio::test(start_paused = true)]
async fn a_reconnect_flushes_every_voice() {
    let (mut driver, connection) = connected();
    driver.on_packet(connection, &audio(7, "ana@x", 1));
    driver.handle(Event::Transport {
        connection,
        change: TransportChange::Closed,
    });
    assert_eq!(driver.state().phase, CallPhase::Reconnecting);
    assert_eq!(driver.media_source(), None, "nothing accepted while down");
    let backoff = driver.state().timers.armed[&TimerId::Backoff];
    driver.handle(Event::TimerFired {
        timer: TimerId::Backoff,
        generation: backoff,
    });
    let request = *token_requests(&driver).last().expect("a fresh token");
    driver.handle(Event::MeetingApi(ApiAnswer::Token {
        request,
        outcome: TokenOutcome::Ok { lifetime_ms: None },
    }));
    let (fresh, _) = *opens(&driver).last().expect("a new connection");
    driver.handle(Event::Transport {
        connection: fresh,
        change: TransportChange::Opened,
    });
    assert_eq!(driver.state().phase, CallPhase::Connected);
    assert!(driver.io().calls.contains(&Call::FlushVoice(SessionId(7))));
    assert_eq!(driver.media_source(), Some(fresh));
}

#[tokio::test(start_paused = true)]
async fn media_seen_is_coalesced_per_kind() {
    let (mut driver, connection) = connected();
    for seq in 1..=20 {
        driver.on_packet(connection, &audio(7, "ana@x", seq));
    }
    assert_eq!(driver.seen.reported.len(), 1);
    let peer = driver.state().peer(SessionId(7)).expect("peer");
    assert!(peer.media.audio && !peer.media.video);
    for seq in 1..=20 {
        driver.on_packet(connection, &video(7, "ana@x", seq));
    }
    assert_eq!(driver.seen.reported.len(), 2, "one report per kind");
    let peer = driver.state().peer(SessionId(7)).expect("peer");
    assert!(
        peer.media.video,
        "the video report reached the core before any heartbeat"
    );
}

#[tokio::test(start_paused = true)]
async fn a_rejected_session_exits_with_an_error_and_the_relays_text() {
    let (mut driver, connection) = connected();
    driver.on_packet(
        connection,
        &relay_meeting_ended("Session rejected: duplicate\u{1b}[2J session"),
    );
    assert!(matches!(driver.state().phase, CallPhase::Leaving { .. }));
    driver.handle(Event::MeetingApi(ApiAnswer::Left));
    assert_eq!(
        driver.state().phase,
        CallPhase::Ended {
            reason: EndReason::SessionRejected,
            error: true
        }
    );
    let conn = crate::call::view::phase(driver.state(), MEETING, None);
    let Some(videocall_core::view::Phase::Ended { reason, error }) = conn else {
        panic!("{conn:?}");
    };
    assert!(error);
    assert!(reason.contains("Session rejected: duplicate"), "{reason:?}");
    assert!(!reason.chars().any(char::is_control), "{reason:?}");
}

#[tokio::test(start_paused = true)]
async fn a_silent_relay_trips_the_watchdog_and_the_loop_reconnects() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let io = FakeIo {
        auto: true,
        log: Some(log.clone()),
        ..FakeIo::default()
    };
    let config = configurations::single_relay_connect().config;
    let silence = config.durations.relay_silence_ms;
    let (driver, events) = driver_with(config, io);
    let (_inbound_tx, inbound_rx) = session::inbound_queue();
    let run = tokio::spawn(driver.run(inbound_rx));
    tokio::time::sleep(Duration::from_millis(50)).await;
    // One echo arms the watchdog; then the relay goes quiet.
    events
        .send(Event::RttSample {
            connection: ConnectionId(0),
            rtt_ms: 120,
        })
        .await;
    tokio::time::sleep(Duration::from_millis(u64::from(silence) + 5_000)).await;
    let calls = log.lock().expect("log").clone();
    assert!(
        calls.contains(&Call::Close(ConnectionId(0))),
        "the silent connection is closed: {calls:?}"
    );
    let opened: Vec<(ConnectionId, u32)> = calls
        .iter()
        .filter_map(|call| match call {
            Call::Open {
                connection,
                token_request,
            } => Some((*connection, *token_request)),
            _ => None,
        })
        .collect();
    assert_eq!(opened.len(), 2, "{calls:?}");
    assert_eq!(opened[0].1, opened[1].1, "with the held token");
    events.send(Event::Ui(UiCommand::Leave)).await;
    let last = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the loop ends")
        .expect("no panic");
    assert!(matches!(
        last.phase,
        CallPhase::Ended {
            reason: EndReason::Left,
            ..
        }
    ));
}

#[test]
fn the_fake_reads_back_what_the_driver_builds() {
    let built = super::outbound::build(
        &Outbound::Heartbeat {
            audio: true,
            video: true,
        },
        "me@x",
        MEETING,
    );
    assert_eq!(
        decode(&built, "me@x"),
        Sent::Heartbeat {
            audio: true,
            video: true
        }
    );
    assert_eq!(decode(&built, "other@x"), Sent::Unreadable);
}

// The camera's rate control: the browser's controller, fed by the driver.

/// A viewer's report about the camera stream of `stream_owner`, as the
/// browser's diagnostics send it, from `viewer`'s session.
fn camera_report(
    viewer: u64,
    stream_owner: u64,
    capacity_kbps: u32,
    backlog_ms: u32,
) -> PacketWrapper {
    let mut packet = DiagnosticsPacket::new();
    packet.sender_id = stream_owner.to_string();
    packet.target_id = "viewer@x".into();
    packet.media_type = MediaType::VIDEO.into();
    let mut metrics = VideoMetrics::new();
    metrics.fps_received = 30.0;
    metrics.capacity_kbps = capacity_kbps;
    metrics.backlog_ms = backlog_ms;
    packet.video_metrics = protobuf::MessageField::some(metrics);
    wrap(
        PacketType::DIAGNOSTICS,
        viewer,
        "viewer@x",
        packet.write_to_bytes().expect("diagnostics"),
    )
}

/// The plan the encoder thread would get for a frame captured now.
fn plan_now(driver: &TestDriver) -> videocall_rate_control::client::camera::FramePlan {
    let camera = driver.rate_control().camera();
    let now = camera.now_ms();
    camera.lock().expect("controller").on_camera_frame(now, now)
}

fn camera_stats(driver: &TestDriver) -> videocall_rate_control::client::camera::CameraRateStats {
    let camera = driver.rate_control().camera();
    let now = camera.now_ms();
    camera.lock().expect("controller").stats(now)
}

#[tokio::test(start_paused = true)]
async fn a_viewer_report_lowers_our_encoder_bitrate() {
    use crate::producers::encoder_thread::{encoder_kbps, reconfigure, Applied};
    let (mut driver, connection) = connected();
    let own = driver.state().session.expect("our session").0;
    let before = plan_now(&driver);
    assert_eq!(
        before.bitrate_bps,
        TEST_CAMERA_KBPS * 1000,
        "the cap, no report yet"
    );
    let applied = Some(Applied {
        bitrate_bps: before.bitrate_bps,
        fps: before.fps,
    });
    // A report from a peer we do not know yet does not count.
    driver.on_packet(connection, &camera_report(7, own, 400, 0));
    assert_eq!(camera_stats(&driver).viewers_reporting, 0);
    // Nor one about someone else's stream.
    driver.on_packet(connection, &joined(7, "ana@x"));
    driver.on_packet(connection, &camera_report(7, own + 1, 400, 0));
    assert_eq!(camera_stats(&driver).viewers_reporting, 0);
    // Ana reports 400 kbps for our camera.
    tokio::time::advance(Duration::from_millis(300)).await;
    driver.on_packet(connection, &camera_report(7, own, 400, 0));
    assert_eq!(camera_stats(&driver).viewers_reporting, 1);
    let plan = plan_now(&driver);
    assert!(plan.encode);
    // Fresh news and an empty queue: the controller probes one step above
    // the reported capacity.
    let probe_ceiling = 400_000.0 * (1.0 + plan.probe_fraction);
    assert!(
        f64::from(plan.bitrate_bps) <= probe_ceiling + 1.0,
        "the encoder follows the report: {plan:?}"
    );
    assert!(plan.bitrate_bps < before.bitrate_bps / 2);
    assert!(reconfigure(applied, &plan), "the encoder is reconfigured");
    assert_eq!(
        encoder_kbps(&plan, 30.0),
        (f64::from(plan.bitrate_bps) / 1000.0).round() as u32
    );
    // Ana leaves: her report no longer counts.
    let left = MeetingPacket {
        event_type: MeetingEventType::PARTICIPANT_LEFT.into(),
        session_id: 7,
        ..Default::default()
    };
    driver.on_packet(
        connection,
        &wrap(
            PacketType::MEETING,
            0,
            "system",
            left.write_to_bytes().expect("left"),
        ),
    );
    assert!(driver.state().peer(SessionId(7)).is_none());
    assert_eq!(camera_stats(&driver).viewers_reporting, 0);
}

#[tokio::test(start_paused = true)]
async fn congestion_for_our_session_cuts_and_for_another_does_nothing() {
    use videocall_rate_control::LimitSource;
    let (mut driver, connection) = connected();
    let own = driver.state().session.expect("our session").0;
    driver.on_packet(
        connection,
        &wrap(PacketType::CONGESTION, own + 1, "bob@x", vec![]),
    );
    let stats = camera_stats(&driver);
    assert_eq!(stats.limit, None, "addressed to someone else");
    assert_eq!(stats.target_bps, TEST_CAMERA_KBPS * 1000);
    driver.on_packet(
        connection,
        &wrap(PacketType::CONGESTION, own, "bob@x", vec![]),
    );
    let stats = camera_stats(&driver);
    assert_eq!(
        stats.limit.map(|limit| (limit.source, limit.kbps)),
        Some((LimitSource::RelaySignal, TEST_CAMERA_KBPS / 2)),
        "the controller's fallback: half"
    );
    assert_eq!(plan_now(&driver).bitrate_bps, TEST_CAMERA_KBPS * 1000 / 2);
    // Nothing reached the core: no step, no effect.
    assert!(!driver
        .io()
        .calls
        .iter()
        .any(|call| matches!(call, Call::ForceKeyframe)));
}

/// A camera frame of `session` with a sender timestamp in microseconds.
fn camera_frame(session: u64, user_id: &str, seq: u64, timestamp_us: f64) -> PacketWrapper {
    let media = MediaPacket {
        media_type: MediaType::VIDEO.into(),
        user_id: user_id.as_bytes().to_vec(),
        data: vec![7; 2_000],
        frame_type: if seq == 0 { "key" } else { "delta" }.into(),
        timestamp: timestamp_us,
        video_metadata: Some(videocall_types::protos::media_packet::VideoMetadata {
            sequence: seq,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    wrap(
        PacketType::MEDIA,
        session,
        user_id,
        media.write_to_bytes().expect("media"),
    )
}

/// Reports sent about `about`'s stream so far.
fn reports_about(driver: &TestDriver, about: &str) -> usize {
    driver
        .io()
        .calls
        .iter()
        .filter(|call| {
            matches!(call, Call::Send {
                sent: Sent::Diagnostics { about: a, capacity_kbps },
                delivery: Delivery::Reliable,
                ..
            } if a == about && *capacity_kbps > 0)
        })
        .count()
}

/// Runs the loop's periodic work for `ms` of paused time while `session`
/// sends 30 fps: frames on arrival, ticks every 100 ms, reports every 500.
async fn receive_camera(
    driver: &mut TestDriver,
    connection: ConnectionId,
    session: u64,
    first_seq: u64,
    ms: u64,
) -> u64 {
    let mut seq = first_seq;
    for step in 0..ms {
        tokio::time::advance(Duration::from_millis(1)).await;
        let elapsed = first_seq * 33 + step;
        if step % 33 == 0 {
            driver.on_packet(
                connection,
                &camera_frame(session, "ana@x", seq, elapsed as f64 * 1000.0),
            );
            seq += 1;
        }
        if step % 100 == 0 {
            driver.tick();
        }
        if step % 500 == 499 {
            driver.report_tick();
        }
    }
    seq
}

#[tokio::test(start_paused = true)]
async fn viewer_reports_go_out_at_the_cadence_and_keep_going_while_hidden() {
    let (mut driver, connection) = connected();
    driver.on_packet(connection, &joined(7, "ana@x"));
    driver.on_packet(connection, &heartbeat(7, "ana@x", true));
    // Bob is in the call and sends no camera: nothing is reported on him.
    driver.on_packet(connection, &joined(8, "bob@x"));
    driver.handle(Event::Ui(UiCommand::SetVisible(vec![SessionId(7)])));
    assert!(driver
        .io()
        .decoders
        .contains(&(SessionId(7), StreamKind::Camera)));
    // 4 s visible: the first stats window takes 2 s, then one report per
    // 500 ms.
    let seq = receive_camera(&mut driver, connection, 7, 0, 4_000).await;
    let visible = reports_about(&driver, "7");
    assert!(
        (3..=5).contains(&visible),
        "{visible} reports in 2 s measured"
    );
    // Hidden: the decoder stops, the reports do not.
    driver.handle(Event::Ui(UiCommand::SetVisible(Vec::new())));
    assert!(driver.io().decoders.is_empty());
    receive_camera(&mut driver, connection, 7, seq, 3_000).await;
    let hidden = reports_about(&driver, "7") - visible;
    assert!((5..=7).contains(&hidden), "{hidden} reports in 3 s hidden");
    assert_eq!(reports_about(&driver, "8"), 0, "never received");
    assert!(
        !driver
            .io()
            .calls
            .iter()
            .any(|call| matches!(call, Call::Send { sent: Sent::Diagnostics { about, .. }, .. } if about == "8")),
        "not even an empty one"
    );
}

/// A peer sends its camera, a busy share and its microphone. The report
/// about its camera carries the camera's own fps and bitrate (the share's
/// bytes are not in it), and the share gets a report of its own with no
/// rate-control part, as the browser sends one per peer and media type.
#[tokio::test(start_paused = true)]
async fn receptions_are_reported_per_stream() {
    let (mut driver, connection) = connected();
    driver.on_packet(connection, &joined(7, "ana@x"));
    driver.on_packet(connection, &share(7, "ana@x", true));
    for step in 0..4_000u64 {
        tokio::time::advance(Duration::from_millis(1)).await;
        if step % 33 == 0 {
            let seq = step / 33;
            driver.on_packet(
                connection,
                &camera_frame(7, "ana@x", seq, step as f64 * 1000.0),
            );
            // Ten times the camera's bytes.
            let mut screen = screen_frame(7, "ana@x", seq);
            let mut media = MediaPacket::parse_from_bytes(&screen.data).expect("media");
            media.data = vec![5; 20_000];
            screen.data = media.write_to_bytes().expect("media");
            driver.on_packet(connection, &screen);
            driver.on_packet(connection, &audio(7, "ana@x", seq));
        }
        if step % 100 == 0 {
            driver.tick();
        }
        if step % 500 == 499 {
            driver.report_tick();
        }
    }
    let sent = receptions(&driver);
    let camera: Vec<&Sent> = sent
        .iter()
        .filter(|s| {
            matches!(
                s,
                Sent::Reception {
                    media: MediaType::VIDEO,
                    ..
                }
            )
        })
        .collect();
    assert!(!camera.is_empty(), "{sent:?}");
    for report in &camera {
        let Sent::Reception {
            about,
            fps,
            bitrate_kbps,
            ..
        } = report
        else {
            unreachable!()
        };
        assert_eq!(about, "7");
        // 2 000 bytes at about 30 fps: about 480 kbps.
        assert!((400..=560).contains(bitrate_kbps), "{report:?}");
        assert!((25.0..=35.0).contains(fps), "{report:?}");
    }
    let screen: Vec<&Sent> = sent
        .iter()
        .filter(|s| {
            matches!(
                s,
                Sent::Reception {
                    media: MediaType::SCREEN,
                    ..
                }
            )
        })
        .collect();
    assert!(!screen.is_empty(), "{sent:?}");
    for report in &screen {
        let Sent::Reception {
            bitrate_kbps,
            capacity_kbps,
            ..
        } = report
        else {
            unreachable!()
        };
        assert!(*bitrate_kbps > 4_000, "{report:?}");
        assert_eq!(*capacity_kbps, 0, "no rate report for a share");
    }
}

/// A connection that never stops delivering (a flood, or a backlog after a
/// stall) cannot starve the tick: decoder reports, stats and the screen
/// keep their cadence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_packet_flood_does_not_starve_the_tick() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let ticks = Arc::new(AtomicUsize::new(0));
    let (events, queue) = queue();
    let recorder = Recorder {
        shared_ticks: Some(ticks.clone()),
        ..Recorder::default()
    };
    let io = FakeIo {
        auto: true,
        events: Some(events.clone()),
        ..FakeIo::default()
    };
    let driver = Driver::new(
        configurations::single_relay_connect().config,
        MEETING,
        io,
        recorder,
        events.clone(),
        queue,
    );
    let (inbound_tx, inbound_rx) = session::inbound_queue();
    let stop = Arc::new(AtomicBool::new(false));
    let flood = {
        let stop = stop.clone();
        let bytes = audio(7, "ana@x", 1).write_to_bytes().expect("encode");
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                inbound_tx.offer(ConnectionId(0), &bytes);
            }
        })
    };
    let run = tokio::spawn(driver.run(inbound_rx));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let before = ticks.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let during = ticks.load(Ordering::Relaxed) - before;
    stop.store(true, Ordering::Relaxed);
    flood.join().expect("flood thread");
    events.send(Event::Ui(UiCommand::Leave)).await;
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the loop ends")
        .expect("no panic");
    // TICK is 100 ms: about 10 in the second. Allow for a loaded machine.
    assert!(during >= 5, "{during} ticks in 1 s under a flood");
}

/// A heartbeat saying whether the sender shares its screen (camera on).
fn share(session: u64, user_id: &str, on: bool) -> PacketWrapper {
    let media = MediaPacket {
        media_type: MediaType::HEARTBEAT.into(),
        user_id: user_id.as_bytes().to_vec(),
        heartbeat_metadata: Some(HeartbeatMetadata {
            audio_enabled: true,
            video_enabled: true,
            screen_enabled: on,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    wrap(
        PacketType::MEDIA,
        session,
        user_id,
        media.write_to_bytes().expect("media"),
    )
}

/// A screen-share frame, as the browser sends one: `MediaType::SCREEN`.
fn screen_frame(session: u64, user_id: &str, seq: u64) -> PacketWrapper {
    let media = MediaPacket {
        media_type: MediaType::SCREEN.into(),
        user_id: user_id.as_bytes().to_vec(),
        data: vec![5; 3_000],
        frame_type: "key".into(),
        video_metadata: Some(videocall_types::protos::media_packet::VideoMetadata {
            sequence: seq,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    wrap(
        PacketType::MEDIA,
        session,
        user_id,
        media.write_to_bytes().expect("media"),
    )
}

fn participant_left(session: u64) -> PacketWrapper {
    let left = MeetingPacket {
        event_type: MeetingEventType::PARTICIPANT_LEFT.into(),
        session_id: session,
        ..Default::default()
    };
    wrap(
        PacketType::MEETING,
        0,
        "system",
        left.write_to_bytes().expect("left"),
    )
}

fn keyframe_requests(driver: &TestDriver) -> Vec<String> {
    driver
        .io()
        .calls
        .iter()
        .filter_map(|call| match call {
            Call::Send {
                sent: Sent::KeyframeRequest { stream, .. },
                ..
            } => Some(stream.clone()),
            _ => None,
        })
        .collect()
}

const CAMERA_7: (SessionId, StreamKind) = (SessionId(7), StreamKind::Camera);
const SCREEN_7: (SessionId, StreamKind) = (SessionId(7), StreamKind::Screen);

/// Screen frames go to the screen decoder only: none while the share is
/// not on stage (a hidden share is not decoded), its own decoder once it
/// is, a keyframe request whose data says `SCREEN`, and a share that
/// stops frees its decoder while the camera keeps going.
#[tokio::test(start_paused = true)]
async fn a_share_on_stage_is_decoded_on_its_own_stream() {
    let (mut driver, connection) = connected();
    driver.on_packet(connection, &joined(7, "ana@x"));
    driver.on_packet(connection, &share(7, "ana@x", true));
    driver.handle(Event::Ui(UiCommand::SetVisible(vec![SessionId(7)])));
    assert_eq!(driver.io().decoders, BTreeSet::from([CAMERA_7]));
    driver.on_packet(connection, &screen_frame(7, "ana@x", 0));
    assert!(
        driver.io().video.is_empty(),
        "a share off stage is not decoded"
    );

    driver.input(Input::Tiles {
        stream: StreamKind::Screen,
        tiles: vec![(SessionId(7), 160, 90)],
    });
    driver.handle(Event::Ui(UiCommand::SetStage(Some(SessionId(7)))));
    assert_eq!(driver.io().decoders, BTreeSet::from([CAMERA_7, SCREEN_7]));
    assert_eq!(
        driver.io().tiles[&StreamKind::Screen],
        [(SessionId(7), 160, 90)]
    );
    driver.on_packet(connection, &screen_frame(7, "ana@x", 1));
    driver.on_packet(connection, &video(7, "ana@x", 1));
    assert_eq!(driver.io().video, [SCREEN_7, CAMERA_7], "each to its own");

    let generation = driver.io().generations[&SCREEN_7];
    driver.input(Input::Decoder {
        session: SessionId(7),
        stream: StreamKind::Screen,
        generation,
        report: DecoderReport::NeedKeyframe,
    });
    assert_eq!(keyframe_requests(&driver), ["SCREEN"]);

    driver.on_packet(connection, &share(7, "ana@x", false));
    assert_eq!(driver.io().decoders, BTreeSet::from([CAMERA_7]));
    assert!(driver
        .io()
        .calls
        .contains(&Call::StopDecoder(SessionId(7), StreamKind::Screen)));
}

/// A sharer who leaves mid-share takes its screen decoder and the stage
/// along; a share that starts again needs the stage asked for again.
#[tokio::test(start_paused = true)]
async fn a_sharer_who_leaves_takes_the_stage_along() {
    let (mut driver, connection) = connected();
    driver.on_packet(connection, &joined(7, "ana@x"));
    driver.on_packet(connection, &share(7, "ana@x", true));
    driver.handle(Event::Ui(UiCommand::SetStage(Some(SessionId(7)))));
    assert_eq!(driver.io().decoders, BTreeSet::from([SCREEN_7]));

    driver.on_packet(connection, &participant_left(7));
    assert!(driver.state().peer(SessionId(7)).is_none());
    assert!(driver.io().decoders.is_empty());
    assert_eq!(driver.state().stage, None);

    driver.on_packet(connection, &joined(7, "ana@x"));
    driver.on_packet(connection, &share(7, "ana@x", true));
    assert!(driver.io().decoders.is_empty(), "not on stage until asked");
    driver.on_packet(connection, &screen_frame(7, "ana@x", 0));
    assert!(driver.io().video.is_empty());
}

/// The browser's screen-share packets, end to end, through the real decode
/// threads (the VP9 inside comes from the pure-Rust encoder, standing in
/// for Chrome's). Live, a 1280x720 share at 15 fps sat on "waiting for video"
/// while the same peer's camera decoded.
mod browser_screen_share {
    use super::*;
    use std::time::Instant;
    use videocall_codecs::encoder::{Encodable, EncoderConfig};
    use videocall_codecs::testing::i420::gradient;
    use videocall_codecs::vp9::Vp9Encoder;
    use videocall_types::protos::media_packet::{VideoCodec, VideoMetadata};

    /// One packet exactly as `videocall-client/src/encode/transform.rs`
    /// `transform_screen_chunk` builds it from a WebCodecs chunk (Chrome:
    /// VP9 profile 0), and as the relay forwards it (the wrapper's session
    /// stamped): an empty `MediaPacket.user_id`, `frame_type` "key" or
    /// "delta", the chunk's microsecond timestamp and duration, and the
    /// screen encoder's own sequence, starting at 0
    /// (`screen_encoder.rs`, `sequence_number`).
    pub(super) fn browser_screen_packet(
        session: u64,
        user_id: &str,
        sequence: u64,
        data: Vec<u8>,
        key: bool,
    ) -> PacketWrapper {
        let media = MediaPacket {
            user_id: Vec::new(),
            data,
            frame_type: if key { "key" } else { "delta" }.into(),
            media_type: MediaType::SCREEN.into(),
            timestamp: sequence as f64 * 66_666.0,
            duration: 66_666.0,
            video_metadata: Some(VideoMetadata {
                sequence,
                codec: VideoCodec::VP9_PROFILE0_LEVEL10_8BIT.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        wrap(
            PacketType::MEDIA,
            session,
            user_id,
            media.write_to_bytes().expect("media"),
        )
    }

    /// A VP9 profile 0 encoder standing in for Chrome's: keyframes only
    /// when asked, like a WebCodecs screen encoder.
    fn screen_encoder(width: u32, height: u32) -> Vp9Encoder {
        Vp9Encoder::new(EncoderConfig {
            width,
            height,
            framerate: 15,
            bitrate_kbps: 1_000,
            keyframe_interval: u32::MAX,
            min_quantizer: 20,
            max_quantizer: 50,
            cpu_used: 7,
        })
        .expect("encoder")
    }

    /// Encodes one `w`x`h` picture; `key` forces a keyframe. Returns the
    /// packet and whether it is a keyframe.
    fn encode(
        encoder: &mut Vp9Encoder,
        (w, h): (u32, u32),
        frame: u32,
        key: bool,
    ) -> Option<(Vec<u8>, bool)> {
        if key {
            encoder.force_keyframe();
        }
        encoder
            .encode(frame as i64, &gradient(w, h, frame))
            .expect("encode")
            .map(|f| (f.data, f.is_keyframe))
    }

    /// Feeds the driver what its queue holds (decoder reports) until
    /// `done`, for up to 5 s of wall time.
    fn pump_until(driver: &mut TestDriver, mut done: impl FnMut(&TestDriver) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            while let Ok(input) = driver.queue.try_recv() {
                driver.input(input);
            }
            if done(driver) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Our own account in a browser on another device shares a 1280x720
    /// screen: the stage asks for it the way the TUI does, the share's
    /// packets come in as the browser sends them, and a decoded picture
    /// reaches the stage's frame slot.
    #[tokio::test]
    async fn a_browser_share_on_stage_reaches_the_stage_tile() {
        let (mut driver, connection) = connected();
        driver.io.with_real_video();
        let own_user = driver.state().own_user().expect("our user").0.clone();
        driver.on_packet(connection, &joined(7, &own_user));
        driver.on_packet(connection, &share(7, &own_user, true));
        for input in
            crate::call::inputs(crate::call::state::UiCommand::SetStage(Some((7, 160, 90))))
        {
            driver.input(input);
        }
        assert!(driver.io().decoders.contains(&SCREEN_7));

        let size = (1280, 720);
        let mut encoder = screen_encoder(size.0, size.1);
        let mut sequence = 0;
        for frame in 0..6u32 {
            if let Some((data, key)) = encode(&mut encoder, size, frame, frame == 0) {
                driver.on_packet(
                    connection,
                    &browser_screen_packet(7, &own_user, sequence, data, key),
                );
                sequence += 1;
            }
        }
        let slot = driver
            .measurements()
            .get(SessionId(7))
            .expect("meters")
            .screen
            .clone();
        let decoded = pump_until(&mut driver, |driver| {
            slot.0.lock().map(|frame| frame.is_some()).unwrap_or(false)
                && driver.state().peer(SessionId(7)).is_some_and(|peer| {
                    peer.screen.slot == videocall_core::model::VideoSlot::Decoding
                })
        });
        assert!(
            decoded,
            "no picture on stage: {:?}",
            driver.state().peer(SessionId(7)).map(|peer| peer.screen)
        );
        let tile = slot.0.lock().expect("slot").clone().expect("a frame");
        assert_eq!((tile.w, tile.h), (160, 90), "fitted to the stage tile");
    }

    /// The share was already running when the stage asked
    /// for it, so the new decoder first sees deltas, waits more than a
    /// report interval, asks for a keyframe and then decodes. The stage
    /// must stay live from then on: a decoder that decodes never reports
    /// that it needs a keyframe.
    #[tokio::test]
    async fn a_share_joined_mid_stream_stays_live_after_its_keyframe() {
        let (mut driver, connection) = connected();
        driver.io.with_real_video();
        let own_user = driver.state().own_user().expect("our user").0.clone();
        driver.on_packet(connection, &joined(7, &own_user));
        driver.on_packet(connection, &share(7, &own_user, true));
        for input in
            crate::call::inputs(crate::call::state::UiCommand::SetStage(Some((7, 160, 90))))
        {
            driver.input(input);
        }
        let size = (1280, 720);
        let mut encoder = screen_encoder(size.0, size.1);
        let mut sequence = 0;
        let mut frame = 0u32;
        let mut send = |driver: &mut TestDriver, key: bool| {
            if let Some((data, key)) = encode(&mut encoder, size, frame, key) {
                // The share's first keyframe went out before the stage
                // asked for it: nobody decoded it.
                if sequence > 0 {
                    driver.on_packet(
                        connection,
                        &browser_screen_packet(7, &own_user, sequence, data, key),
                    );
                }
                sequence += 1;
            }
            frame += 1;
        };
        send(&mut driver, true);
        // 1.5 s of deltas at the share's 15 fps.
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(1_500) {
            send(&mut driver, false);
            pump_until(&mut driver, |_| true);
            std::thread::sleep(Duration::from_millis(66));
        }
        assert!(
            keyframe_requests(&driver).contains(&"SCREEN".to_string()),
            "the waiting decoder asked for a keyframe"
        );
        // The browser answers with a keyframe; the share goes on.
        send(&mut driver, true);
        let live = Instant::now();
        while live.elapsed() < Duration::from_millis(2_500) {
            send(&mut driver, false);
            pump_until(&mut driver, |_| true);
            std::thread::sleep(Duration::from_millis(66));
        }
        let peer = driver.state().peer(SessionId(7)).expect("the sharer");
        assert_eq!(
            peer.screen.slot,
            videocall_core::model::VideoSlot::Decoding,
            "pictures are flowing, so the stage is live"
        );
        assert_eq!(
            videocall_core::view::PeerView::of(peer).screen,
            videocall_core::view::StreamState::Live
        );
    }
}

fn waiting_room_updated() -> PacketWrapper {
    let meeting = MeetingPacket {
        event_type: MeetingEventType::WAITING_ROOM_UPDATED.into(),
        ..Default::default()
    };
    wrap(
        PacketType::MEETING,
        0,
        "system",
        meeting.write_to_bytes().expect("meeting"),
    )
}

/// As host: one list in flight however many pushes arrive, and an admit
/// pressed twice goes out once. A guest lists nothing.
#[tokio::test(start_paused = true)]
async fn the_host_lists_once_and_acts_once() {
    use videocall_core::model::{HostAction, UserId, WaitingAnswer, WaitingEntry};
    let count = |log: &Arc<std::sync::Mutex<Vec<Call>>>, f: fn(&Call) -> bool| {
        log.lock().expect("log").iter().filter(|c| f(c)).count()
    };
    let lists = |c: &Call| matches!(c, Call::Api(ApiCall::ListWaiting));
    let acts = |c: &Call| matches!(c, Call::Api(ApiCall::Host(_)));
    for host in [true, false] {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let io = FakeIo {
            auto: true,
            host,
            log: Some(log.clone()),
            ..FakeIo::default()
        };
        let config = configurations::single_relay_connect().config;
        let (driver, events) = driver_with(config, io);
        let (inbound_tx, inbound_rx) = session::inbound_queue();
        let run = tokio::spawn(driver.run(inbound_rx));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let assigned = wrap(PacketType::SESSION_ASSIGNED, 100, "system", Vec::new());
        inbound_tx.offer(
            ConnectionId(0),
            &assigned.write_to_bytes().expect("wrapper"),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        for _ in 0..3 {
            let push = waiting_room_updated().write_to_bytes().expect("push");
            inbound_tx.offer(ConnectionId(0), &push);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(count(&log, lists), usize::from(host), "host {host}");
        let dave = UserId::new("dave@x");
        events
            .send(Event::MeetingApi(ApiAnswer::Waiting(
                WaitingAnswer::Listed {
                    waiting: vec![WaitingEntry {
                        user_id: dave.clone(),
                        display_name: "Dave".into(),
                    }],
                    total: 1,
                },
            )))
            .await;
        for _ in 0..2 {
            events
                .send(Event::Ui(UiCommand::Host(HostAction::Admit {
                    user: dave.clone(),
                })))
                .await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(count(&log, acts), usize::from(host), "host {host}");
        events.send(Event::Ui(UiCommand::Leave)).await;
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("the loop ends")
            .expect("no panic");
    }
}
