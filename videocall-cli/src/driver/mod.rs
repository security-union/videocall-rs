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

//! The native driver for the client core (`videocall-core`).
//!
//! The core decides; this performs. [`Driver`] holds one
//! [`ClientState`], takes one input at a time from a single event queue,
//! calls [`step`], keeps the new state and performs the effects in order
//! through an [`Io`]. Nothing here chooses when to reconnect, which peer is
//! alive or which decoder runs. The camera's bitrate is chosen by the
//! browser's rate control (`videocall-rate-control`), a leaf the driver
//! feeds ([`rate`]), not by the core.
//!
//! # Actors
//!
//! Every subsystem is an actor: it owns its state, has one typed mailbox,
//! runs on one task or thread, and is reached through a small handle whose
//! methods only send. It reports back only by putting an [`Input`] on the
//! driver's queue (bounded at [`QUEUE`]; senders wait for room, so nothing
//! that must arrive is lost). No callbacks cross between them. The real
//! [`Io`] ([`native::NativeIo`]) turns each effect into a message to one of
//! these:
//!
//! | Actor | Runs on | Mailbox, bound, when full | In | Out |
//! |---|---|---|---|---|
//! | meeting-api ([`api`]) | a tokio task | `ApiMsg`, unbounded (core effects only) | calls, finish | `MeetingApi` answers, `Failure` |
//! | transport ([`transport`]) | a tokio task, plus one per link | `TransportMsg`, unbounded (driver and api only) | user, token, open, close, send, route, shutdown | `Transport` changes, `RttSample`, `Failure` |
//! | capture ([`capture`]) | a tokio task; devices on their own threads | `CaptureMsg`, unbounded; faults unbounded, one per start | user, start, stop, shutdown | `Capture` reports, `Failure` |
//! | audio output (`call::audio`) | the cpal callback; `audio-out` frees | control unbounded, never dropped; inserts bounded at 1024, dropped | add, remove, flush voice; inserts | `Notice` when the device goes |
//! | video decode (`call::video`) | one thread per decoded stream (a peer's camera, or its share on stage) | control unbounded, never dropped; frames bounded at 64 per stream, dropped | flush, tile size; frames; stop is a flag under the slot lock | `Decoder` reports by stream and generation |
//! | timers ([`timers`]) | a tokio task | `TimerMsg`, unbounded (driver only) | arm, cancel | `TimerFired` |
//!
//! Media never shares a mailbox with control: inbound audio and video go
//! to bounded queues with `try_send` and drop when full, outbound media
//! goes from the capture threads to the transport's bounded media queues,
//! and control messages travel on mailboxes of their own that are never
//! dropped. The unbounded mailboxes are fed only by the core's effects,
//! never directly by the network.
//!
//! Lifecycle. Each actor stops when told ([`Io::shutdown`], bounded) or when
//! every handle is gone. An actor that dies says so: a call to a gone
//! meeting-api actor is answered as transient, a connection asked of a gone
//! transport fails, a start sent to a gone capture actor fails, a capture
//! or decode thread that panics reports `Failed` or `Undecodable`, and a
//! lost output device becomes a notice.
//!
//! Media takes a fast path: the inbound queue hands packets to
//! [`Driver::on_packet`], which runs [`classify`] and gives audio and video
//! straight to the voices and decoders the core started: camera (VIDEO) and
//! screen (SCREEN) packets go to the same decode code, each to the decoder
//! of its own stream, and a stream without one is dropped at a map lookup.
//! The core hears about media only as [`Event::MediaSeen`], at most once
//! per session and kind per liveness window, and only from the connection
//! the core accepts media on (`AcceptMedia`). Media that does not parse
//! (a peer with the browser's payload encryption on) is reported the same
//! way as [`Event::UnreadableMediaSeen`], never parsed further or logged;
//! a peer the core marks unreadable gets none of its media played. Camera packets also feed the
//! rate control's
//! viewer side there, and the relay's CONGESTION and the viewers'
//! DIAGNOSTICS go straight to its publisher side.
//!
//! No TUI and no clap in here: the screen side is an [`Observer`]. The
//! CLI's observer (`call::view::View`) writes the screen's slots
//! (`videocall_core::view`, natively `call::screen` over `watch`), each of
//! which notifies only when its value changes; the screen is the last
//! actor, reached only through those slots and its own bounded command
//! queue (16, `try_send` from a coalescing outbox).

pub mod api;
pub mod capture;
pub mod io;
pub mod keyframe;
pub mod measure;
pub mod native;
pub mod outbound;
pub mod rate;
pub mod timers;
pub mod transport;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{debug, info, trace};
use videocall_core::classify::{classify, Classified};
use videocall_core::model::{
    step, CallPhase, ClientState, Config, ConnectionId, DecoderReport, Delivery, Effect, Event,
    MediaKind, Outbound, RelayMessage, SessionId, StreamKind, TimerId, UiCommand, UiDelta, Variant,
};
use videocall_rate_control::Report;
use videocall_types::protos::packet_wrapper::PacketWrapper;

pub use io::Io;
pub use measure::Measurements;

use crate::session::{self, InboundRx};
use outbound::Reception;
use rate::RateControl;
use timers::Timers;

/// Inputs the event queue holds before the driver blocks producers.
pub const QUEUE: usize = 1024;
/// Decoder reports and the observer's tick.
pub const TICK: Duration = Duration::from_millis(100);
/// The viewers' rate-control report period, the browser's.
pub const REPORT_TICK: Duration = Duration::from_millis(rate::DIAGNOSTICS_REPORT_INTERVAL_MS);
/// (Session, kind) pairs remembered per liveness window for [`Event::MediaSeen`],
/// whatever a hostile relay sends.
const MAX_SEEN_PER_WINDOW: usize = 1024;
/// Sessions logged once each as using payload encryption, per call.
const MAX_ENCRYPTION_LOGGED: usize = 1024;

/// One item on the event queue.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// For the core.
    Event(Event),
    /// Pixel sizes of the tiles on screen showing one stream kind (the
    /// camera tiles, or the share on stage). Display only: the core sees
    /// the set through `UiCommand::SetVisible` and `UiCommand::SetStage`.
    Tiles {
        stream: StreamKind,
        tiles: Vec<(SessionId, u16, u16)>,
    },
    /// The text of what just failed, for the exit line and the notice. Sent
    /// just before the event that tells the core.
    Failure(String),
    /// A decoder reported. Becomes `Event::Decoder` only if `generation` is
    /// still the running decoder of that session's stream: a stopped
    /// decoder's late report never reaches the core.
    Decoder {
        session: SessionId,
        stream: StreamKind,
        generation: u64,
        report: DecoderReport,
    },
    /// Something the screen should say that the core has no part in
    /// (playback died).
    Notice(String),
}

/// The producers' end of the event queue. Cheap to clone.
#[derive(Clone, Debug)]
pub struct EventSender(mpsc::Sender<Input>);

impl EventSender {
    /// Queues `event`, waiting for room. Events must not be lost.
    pub async fn send(&self, event: Event) {
        self.input(Input::Event(event)).await;
    }

    /// Queues any input, waiting for room.
    pub async fn input(&self, input: Input) {
        if self.0.send(input).await.is_err() {
            trace!("driver gone; input dropped");
        }
    }

    /// Queues `event` unless the queue is full. For samples that may be lost.
    pub fn try_send(&self, event: Event) -> bool {
        self.try_input(Input::Event(event))
    }

    /// Queues any input unless the queue is full.
    pub fn try_input(&self, input: Input) -> bool {
        self.0.try_send(input).is_ok()
    }

    /// Queues `event` from a plain thread (not a tokio task), waiting for room.
    pub fn blocking_send(&self, event: Event) {
        self.blocking_input(Input::Event(event));
    }

    /// Queues any input from a plain thread, waiting for room. False once
    /// the driver is gone.
    pub fn blocking_input(&self, input: Input) -> bool {
        if self.0.blocking_send(input).is_err() {
            trace!("driver gone; input dropped");
            return false;
        }
        true
    }
}

/// A new event queue.
pub fn queue() -> (EventSender, mpsc::Receiver<Input>) {
    let (tx, rx) = mpsc::channel(QUEUE);
    (EventSender(tx), rx)
}

/// The screen side. Called on the driver's task; must not block.
pub trait Observer: Send {
    /// After a step that changed what the UI shows.
    fn on_step(&mut self, state: &ClientState, deltas: &[UiDelta], measure: &Measurements);
    /// Every [`TICK`], and once more after the call ended.
    fn on_tick(&mut self, state: &ClientState, measure: &Measurements);
    /// A notice the core has no part in ([`Input::Notice`]).
    fn on_notice(&mut self, _text: &str) {}
}

/// Reports `MediaSeen` once per session and media kind per liveness window,
/// and `UnreadableMediaSeen` once per session (kind `None`). The window
/// turns when the driver delivers the core's live `Liveness` timer, so the
/// report lands in exactly the window the core is counting.
#[derive(Debug, Default)]
struct SeenWindow {
    reported: HashSet<(SessionId, Option<MediaKind>)>,
}

impl SeenWindow {
    /// True the first time `session` sends `kind` in this window; `None`
    /// is media that does not parse.
    fn first(&mut self, session: SessionId, kind: Option<MediaKind>) -> bool {
        if self.reported.contains(&(session, kind)) || self.reported.len() >= MAX_SEEN_PER_WINDOW {
            return false;
        }
        self.reported.insert((session, kind));
        true
    }

    fn next_window(&mut self) {
        self.reported.clear();
    }
}

/// Owns the client state and performs what the core asks for.
pub struct Driver<I: Io, O: Observer> {
    state: ClientState,
    io: I,
    observer: O,
    timers: Timers,
    events: EventSender,
    queue: mpsc::Receiver<Input>,
    measure: Measurements,
    seen: SeenWindow,
    /// Sessions already logged as sending payload-encryption keys: one
    /// line per peer, however many key packets it sends.
    encryption_logged: HashSet<SessionId>,
    /// Where outbound media goes: the last `RouteMedia`.
    route: Option<ConnectionId>,
    /// Where inbound media counts from: the last `AcceptMedia`.
    accept: Option<ConnectionId>,
    /// The meeting, for the CONNECTION packet.
    meeting_id: String,
    /// The user id handed to `io` (capture stamps it on every packet).
    user_announced: bool,
    /// The camera's rate control, both sides.
    rate: RateControl,
    /// The answer to a `DrawBackoff`, for the run loop to hand back. Not a
    /// queue send: the queue may be full, and the core waits on it.
    pending_draw: Option<Event>,
}

impl<I: Io, O: Observer> Driver<I, O> {
    /// A driver for a client with `config`. `events` must be the sender of
    /// `queue`, from [`queue`].
    pub fn new(
        config: Config,
        meeting_id: impl Into<String>,
        io: I,
        observer: O,
        events: EventSender,
        queue: mpsc::Receiver<Input>,
    ) -> Self {
        let rate = RateControl::new(io.camera_rate());
        Self {
            rate,
            state: ClientState::new(config),
            io,
            observer,
            timers: Timers::default(),
            events,
            queue,
            measure: Measurements::default(),
            seen: SeenWindow::default(),
            encryption_logged: HashSet::new(),
            route: None,
            accept: None,
            meeting_id: meeting_id.into(),
            user_announced: false,
            pending_draw: None,
        }
    }

    /// The client state right now.
    pub fn state(&self) -> &ClientState {
        &self.state
    }

    /// The effect handlers.
    pub fn io(&self) -> &I {
        &self.io
    }

    /// The observer.
    pub fn observer(&self) -> &O {
        &self.observer
    }

    /// Driver-side measurements.
    pub fn measurements(&self) -> &Measurements {
        &self.measure
    }

    /// The timers armed right now, by id and generation.
    pub fn armed_timers(&self) -> BTreeSet<(TimerId, u32)> {
        self.timers.armed().collect()
    }

    /// The connection outbound media goes to.
    pub fn media_route(&self) -> Option<ConnectionId> {
        self.route
    }

    /// The connection inbound media is accepted from.
    pub fn media_source(&self) -> Option<ConnectionId> {
        self.accept
    }

    /// The camera's rate control.
    pub fn rate_control(&self) -> &RateControl {
        &self.rate
    }

    /// One event: step, keep the state, perform the effects in order.
    /// Returns the effects, for tests and logs.
    pub fn handle(&mut self, event: Event) -> Vec<Effect> {
        match &event {
            Event::TimerFired { timer, generation } => {
                self.timers.fired(*timer, *generation);
                if *timer == TimerId::Liveness && self.state.timers.is_live(*timer, *generation) {
                    self.seen.next_window();
                }
            }
            Event::RttSample { connection, rtt_ms } if self.state.elected == Some(*connection) => {
                self.measure.rtt_sample(*rtt_ms);
            }
            _ => {}
        }
        let before_elected = self.state.elected;
        let next = step(Variant::Fixed, &self.state, &event);
        self.state = next.state;
        if self.state.elected != before_elected {
            self.measure.rtt_reset();
        }
        if !self.user_announced {
            if let Some(user) = self.state.own_user() {
                self.user_announced = true;
                self.io.set_user(&user.0);
            }
        }
        let mut deltas = Vec::new();
        for effect in &next.effects {
            match effect {
                Effect::Ui(delta) => deltas.push(*delta),
                other => self.perform(other),
            }
        }
        #[cfg(debug_assertions)]
        self.check_rules();
        if !deltas.is_empty() {
            self.observer.on_step(&self.state, &deltas, &self.measure);
        }
        next.effects
    }

    fn perform(&mut self, effect: &Effect) {
        let events = &self.events;
        match effect {
            Effect::MeetingApi(call) => self.io.meeting_api(call.clone()),
            Effect::OpenConnection {
                connection,
                relay,
                transport,
                token_request,
            } => self
                .io
                .open(*connection, *relay, *transport, *token_request),
            Effect::CloseConnection { connection } => self.io.close(*connection),
            Effect::Send {
                connection,
                packet,
                delivery,
            } => {
                let Some(user) = self.state.own_user() else {
                    debug!("no user id yet; {packet:?} not sent");
                    return;
                };
                let bytes = outbound::build(packet, &user.0, &self.meeting_id);
                if let Outbound::KeyframeRequest {
                    session, stream, ..
                } = packet
                {
                    self.measure.count_keyframe_request(*session, *stream);
                }
                self.io.send(*connection, bytes, *delivery);
            }
            Effect::RouteMedia { connection } => {
                self.route = *connection;
                self.rate.on_route(*connection);
                self.io.route_media(*connection);
            }
            Effect::ArmTimer {
                timer,
                generation,
                duration_ms,
            } => self.timers.arm(*timer, *generation, *duration_ms, events),
            // The environment's draw, answered after this step (not inside
            // it): the run loop hands it back as the next event.
            Effect::DrawBackoff => {
                self.pending_draw = Some(Event::BackoffDrawn {
                    permille: timers::clock_draw_permille(),
                })
            }
            Effect::CancelTimer { timer } => self.timers.cancel(*timer),
            Effect::StartVideoDecoder { session, stream } => {
                let slot = self.measure.peer(*session).slot(*stream).clone();
                self.io.start_decoder(*session, *stream, slot);
            }
            Effect::StopVideoDecoder { session, stream } => self.io.stop_decoder(*session, *stream),
            Effect::FlushVideoDecoder { session, stream } => {
                self.io.flush_decoder(*session, *stream)
            }
            Effect::AddVoice { session, muted } => {
                let level = self.measure.peer(*session).level.clone();
                self.io.add_voice(*session, level, *muted);
            }
            Effect::FlushVoice { session } => self.io.flush_voice(*session),
            Effect::AcceptMedia { connection } => self.accept = *connection,
            Effect::RemoveVoice { session } => {
                self.io.remove_voice(*session);
                self.measure.forget(*session);
                self.rate.remove_peer(*session);
            }
            Effect::MuteVoice { session, muted } => self.io.mute_voice(*session, *muted),
            Effect::StartMicrophone { start, device } => self.io.start_capture(
                videocall_core::model::CaptureDevice::Microphone,
                *start,
                device.as_ref(),
            ),
            Effect::StopMicrophone => self
                .io
                .stop_capture(videocall_core::model::CaptureDevice::Microphone),
            Effect::StartCamera { start, device } => self.io.start_capture(
                videocall_core::model::CaptureDevice::Camera,
                *start,
                device.as_ref(),
            ),
            Effect::StopCamera => self
                .io
                .stop_capture(videocall_core::model::CaptureDevice::Camera),
            Effect::ForceKeyframe => self.io.force_keyframe(),
            Effect::SelectSpeaker { switch, device } => self.io.select_speaker(*switch, device),
            Effect::Ui(_) => {}
        }
    }

    /// Hands the core what it asked the environment for during the last
    /// steps (the backoff draw). The run loop calls it after every input;
    /// replays feed the checker's answers themselves and do not.
    pub fn answer_pending(&mut self) {
        while let Some(event) = self.pending_draw.take() {
            self.handle(event);
        }
    }

    /// One inbound packet from `connection`: control to the core, media
    /// straight to its voice or decoder, our RTT echoes as samples.
    pub fn on_packet(&mut self, connection: ConnectionId, packet: &PacketWrapper) {
        let classified = classify(packet, self.state.own_user().map(|user| user.0.as_str()));
        match classified {
            Classified::Control { origin, message } => {
                if message == RelayMessage::PayloadKeyExchange {
                    self.log_encryption(origin);
                }
                self.handle(Event::Relay {
                    connection,
                    origin,
                    message,
                });
            }
            Classified::Media {
                session,
                kind,
                media,
            } => {
                // Only the accepted connection's media counts; none while
                // nothing is accepted.
                if self.accept != Some(connection) || self.state.is_own_session(session) {
                    return;
                }
                if self.state.phase.is_in_call() && self.seen.first(session, Some(kind)) {
                    self.handle(Event::MediaSeen { session, kind });
                }
                // Parsed by chance, or sent in the clear by a peer that
                // also encrypts: nothing of an unreadable peer plays.
                if self.state.peer(session).is_some_and(|peer| peer.unreadable) {
                    return;
                }
                self.measure.record_media(session, kind, &media);
                match kind {
                    MediaKind::Audio => self.io.audio(session, &media),
                    MediaKind::Video => {
                        // Every camera frame of a roster peer feeds its
                        // estimator here, before any decode gating: a
                        // hidden tile is measured and reported on too.
                        if self.state.peer(session).is_some() {
                            if let Some(early) = self.rate.on_video(session, &media) {
                                self.send_report(session, early);
                            }
                        }
                        self.io.video(session, StreamKind::Camera, media)
                    }
                    // The same decode path as the camera, its own stream:
                    // no rate-control feed (the browser drives only the
                    // camera's rate from viewers).
                    MediaKind::Screen => self.io.video(session, StreamKind::Screen, media),
                }
            }
            Classified::Congestion { session, receiver } => {
                self.rate.set_relay_rtt(self.measure.rtt_ms);
                self.rate
                    .on_congestion(&self.state, session, receiver.as_ref());
            }
            Classified::Diagnostics { viewer, packet } => {
                self.rate.set_relay_rtt(self.measure.rtt_ms);
                self.rate.on_diagnostics(&self.state, viewer, &packet);
            }
            // Its bytes are never looked at again, nor logged.
            Classified::Unreadable { session } => {
                if self.accept != Some(connection) || self.state.is_own_session(session) {
                    return;
                }
                if self.state.phase.is_in_call() && self.seen.first(session, None) {
                    self.handle(Event::UnreadableMediaSeen { session });
                }
            }
            Classified::RttEcho { sent_ms } => {
                if let Some(rtt_ms) = session::rtt_sample_ms(sent_ms) {
                    self.handle(Event::RttSample { connection, rtt_ms });
                }
            }
            Classified::Ignored(why) => trace!("ignored packet: {why}"),
        }
    }

    /// One log line per peer that sends payload-encryption keys. Names the
    /// session only: the packet's contents are never logged.
    fn log_encryption(&mut self, origin: videocall_core::model::Origin) {
        let videocall_core::model::Origin::FromParticipant(session) = origin else {
            return;
        };
        if self.encryption_logged.len() >= MAX_ENCRYPTION_LOGGED
            || !self.encryption_logged.insert(session)
        {
            return;
        }
        info!(
            "session {} has payload encryption on; this client can't read it, so its media is not played",
            session.0
        );
    }

    /// One input from the queue.
    pub fn input(&mut self, input: Input) {
        match input {
            Input::Event(event) => {
                self.handle(event);
            }
            Input::Tiles { stream, tiles } => self.io.set_tiles(stream, &tiles),
            Input::Failure(text) => self.measure.failure = Some(text),
            Input::Decoder {
                session,
                stream,
                generation,
                report,
            } => {
                if self.io.is_current_decoder(session, stream, generation) {
                    self.handle(Event::Decoder {
                        session,
                        stream,
                        report,
                    });
                } else {
                    trace!(
                        "stale report {report:?} from {stream:?} decoder {generation} of {session:?}"
                    );
                }
            }
            Input::Notice(text) => self.observer.on_notice(&text),
        }
    }

    /// Periodic upkeep: stats and the observer.
    pub fn tick(&mut self) {
        self.measure.mic_level = self.io.mic_level();
        self.measure.roll_stats();
        self.observer.on_tick(&self.state, &self.measure);
    }

    /// Every [`REPORT_TICK`]: the viewer side's report about each camera
    /// stream we receive that has something new to say, and what we
    /// receive of each share that is on (no rate-control part), as the
    /// browser reports every stream it receives.
    pub fn report_tick(&mut self) {
        let sessions: Vec<SessionId> = self.state.peers().map(|(session, _)| session).collect();
        for (session, report) in self.rate.reports(sessions.into_iter()) {
            self.send_report(session, report);
        }
        let sharing: Vec<SessionId> = self
            .state
            .peers()
            .filter(|(_, peer)| peer.media.screen)
            .map(|(session, _)| session)
            .collect();
        for session in sharing {
            self.send_share_report(session);
        }
    }

    /// What we receive of `session`'s share, once a window of it was
    /// measured, on the routed connection.
    fn send_share_report(&mut self, session: SessionId) {
        let (Some(connection), Some(user)) = (self.route, self.state.own_user()) else {
            return;
        };
        let Some(stats) = self.measure.measured_share(session) else {
            return;
        };
        let bytes = outbound::diagnostics(
            &user.0,
            session,
            StreamKind::Screen,
            Reception {
                fps: stats.fps,
                kbps: stats.kbps,
            },
            None,
            session::wall_ms() as u64,
        );
        self.io.send(connection, bytes, Delivery::Reliable);
    }

    /// Sends a rate-control report about `session`'s camera stream on the
    /// routed connection, with what we measured of it. Skipped while that
    /// is still being measured (the browser's rule: an fps of 0 would read
    /// as an outage to an older publisher; the next tick carries the
    /// report), and while no connection is routed.
    fn send_report(&mut self, session: SessionId, report: Report) {
        let (Some(connection), Some(user)) = (self.route, self.state.own_user()) else {
            return;
        };
        let Some(stats) = self.measure.measured(session) else {
            return;
        };
        let bytes = outbound::diagnostics(
            &user.0,
            session,
            StreamKind::Camera,
            Reception {
                fps: stats.fps,
                kbps: stats.kbps,
            },
            Some(report),
            session::wall_ms() as u64,
        );
        self.io.send(connection, bytes, Delivery::Reliable);
    }

    /// The call: join, then serve the event queue, the inbound queue and the
    /// tick until the core says it ended. Returns the final state.
    pub async fn run(mut self, mut inbound: InboundRx) -> ClientState {
        self.handle(Event::Ui(UiCommand::Join));
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut report_tick = tokio::time::interval(REPORT_TICK);
        report_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while !matches!(self.state.phase, CallPhase::Ended { .. }) {
            tokio::select! {
                // Biased. The ticks come first: they are ready only once
                // per period, so they never starve the queues, while a
                // queue that is never empty (a flood) would starve them.
                // Then events before packets: a connection's Opened is
                // handled before its first packet.
                biased;
                _ = tick.tick() => self.tick(),
                _ = report_tick.tick() => self.report_tick(),
                input = self.queue.recv() => match input {
                    Some(input) => self.input(input),
                    // Unreachable while the driver holds a sender.
                    None => break,
                },
                Some((connection, packet)) = inbound.recv() => self.on_packet(connection, &packet),
            }
            self.answer_pending();
        }
        self.timers.cancel_all();
        self.io.shutdown().await;
        self.measure.mic_level = 0.0;
        self.observer.on_tick(&self.state, &self.measure);
        self.state
    }

    /// The state rules that can be judged from the state and the driver's
    /// own books, after every step in debug builds. The rest need the
    /// checker's environment (see the core's `rules`).
    #[cfg(debug_assertions)]
    fn check_rules(&self) {
        use videocall_core::model::ConnectionPhase;
        use videocall_core::rules;
        let state = &self.state;
        if matches!(state.phase, CallPhase::Ended { .. }) {
            return;
        }
        let limits = state.config.limits;
        debug_assert!(
            state.running_decoders() <= usize::from(limits.max_decoders),
            "{}: {state:?}",
            rules::DECODER_BUDGET
        );
        let running: BTreeSet<(SessionId, StreamKind)> = state.running_streams().collect();
        debug_assert_eq!(self.io.decoders(), running, "{}", rules::DECODER_BUDGET);
        if !state.phase.is_finishing() {
            let chosen: BTreeSet<(SessionId, StreamKind)> =
                state.decoder_choice().into_iter().collect();
            debug_assert_eq!(
                self.io.decoders(),
                chosen,
                "{}: decoders follow the screen-order choice",
                rules::DECODER_BUDGET
            );
        }
        debug_assert_eq!(
            self.accept,
            state.media_source(),
            "{}: inbound media is accepted only from the activated elected connection",
            rules::ONE_ELECTED
        );
        debug_assert!(
            state.roster.len() <= usize::from(limits.max_peers),
            "{}",
            rules::ROSTER_BOUNDED
        );
        let voiced: BTreeSet<SessionId> = state
            .roster
            .keys()
            .copied()
            .filter(|session| state.voiced(*session))
            .collect();
        debug_assert_eq!(self.io.voices(), voiced, "{}", rules::ROSTER_BOUNDED);
        for timer in state.timers.armed.keys() {
            debug_assert!(
                rules::expects_timer(state, *timer),
                "{}: {timer:?} in {state:?}",
                rules::TIMERS_HAVE_OWNERS
            );
        }
        let book: BTreeSet<(TimerId, u32)> = state
            .timers
            .armed
            .iter()
            .map(|(timer, generation)| (*timer, *generation))
            .collect();
        debug_assert_eq!(self.armed_timers(), book, "{}", rules::TIMER_BOOK_TRUE);
        debug_assert!(
            state.phase != CallPhase::Connected || state.has_activated_elected(),
            "{}",
            rules::CONNECTED_MEANS_ELECTED
        );
        let activated = state
            .connections
            .values()
            .filter(|connection| connection.activated)
            .count();
        debug_assert!(activated <= 1, "{}", rules::ONE_ELECTED);
        debug_assert!(
            self.route.is_none()
                || self.route == state.elected
                    && state.elected_connection().is_some_and(|(_, connection)| {
                        connection.activated && connection.phase == ConnectionPhase::Open
                    }),
            "{}: route {:?}",
            rules::ONE_ELECTED,
            self.route
        );
    }
}
