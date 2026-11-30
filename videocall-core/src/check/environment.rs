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

//! The hostile world around one client: the user, meeting-api, the network,
//! the relay, other participants (one of them a forger), decoders, capture
//! devices and timers. Every move is budgeted, so exploration ends.
//!
//! The environment also keeps the ground truth the rules are judged
//! against: which sessions the relay really assigned, who it really
//! announced, which links are really open and activated, which tokens were
//! fetched when, and what is really running. Effects that break a rule at
//! the moment they are performed are recorded as a [`Breach`].

use crate::model::{keyframe_cooldown_ms, KEYFRAME_BACKOFF_STEPS};
use crate::model::{
    AdmissionPoll, ApiAnswer, ApiCall, Candidate, CaptureDevice, CaptureReport, ClientState,
    ConnectionId, DecoderReport, DeviceId, DeviceKind, Effect, Event, HostAction, HostFacts,
    HostOutcome, JoinAnswer, MediaFlags, MediaKind, MeetingPoll, Origin, Outbound,
    ParticipantEntry, PeerMedia, Refusal, RelayMessage, SessionId, StreamKind, TimerId,
    TokenOutcome, TransportChange, TransportKind, UiCommand, UserId, WaitingAnswer, WaitingEntry,
};
use correcto_core::check::Armed;
use correcto_core::{Choice, Environment, MachineId, Model, Timers};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

/// What the relay says when the host ends the meeting (actix-api chat_server.rs).
pub const HOST_ENDED_TEXT: &str = "The host has ended the meeting";
/// What the relay says when it cannot start our session (actix-api transports).
pub const SESSION_REJECTED_TEXT: &str = "Session rejected: meeting is not active";

/// The one machine in every world.
pub fn client_id() -> MachineId {
    MachineId::new("client")
}

/// Somebody else in the meeting, as the relay knows them.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Actor {
    /// A short name for trace labels.
    pub nickname: String,
    /// Their relay session.
    pub session: SessionId,
    /// Their real user id.
    pub user: UserId,
    /// The display name the relay announces, if any.
    pub relay_name: Option<String>,
    /// The display name meeting-api lists, if any.
    pub api_name: Option<String>,
}

/// Everyone the environment can play, fixed per configuration.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Cast {
    /// Our user id (meeting-api admits us as this).
    pub me: UserId,
    /// Honest participants.
    pub honest: Vec<Actor>,
    /// Our own user on another device (a browser tab, a phone), if any:
    /// an ordinary participant that happens to share our user id.
    pub other_device: Option<Actor>,
    /// A participant who forges packets, if any. It may also be announced honestly.
    pub forger: Option<Actor>,
    /// RTT values the network may report, milliseconds.
    pub rtt_values: Vec<u32>,
    /// meeting-api admits us as the meeting's host.
    pub hosting: bool,
    /// Who is in the waiting room when the exploration starts.
    pub waiting: Vec<WaitingEntry>,
    /// How long every room token meeting-api grants lives, as the driver
    /// reads it from the token (`None`: unreadable).
    pub token_lifetime_ms: Option<u32>,
}

impl Cast {
    /// Every actor the relay may announce.
    pub fn announceable(&self) -> impl Iterator<Item = &Actor> {
        self.honest
            .iter()
            .chain(self.other_device.iter())
            .chain(self.forger.iter())
    }

    /// Participants that send media and heartbeats.
    pub fn senders(&self) -> impl Iterator<Item = &Actor> {
        self.honest
            .iter()
            .chain(self.other_device.iter())
            .chain(self.forger.iter())
    }

    /// The actor with this session, if any.
    pub fn actor(&self, session: SessionId) -> Option<&Actor> {
        self.announceable().find(|actor| actor.session == session)
    }
}

/// What may still happen. Counters count down; flags allow an outcome at all.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct Budgets {
    /// User presses join.
    pub joins: u8,
    /// User presses leave.
    pub leaves: u8,
    /// User flips the microphone (sets the opposite of what it wants).
    pub microphone_toggles: u8,
    /// User flips the camera (sets the opposite of what it wants).
    pub camera_toggles: u8,
    /// User changes who is on screen.
    pub visibility_changes: u8,
    /// User changes whose share is on stage.
    pub stage_changes: u8,
    /// Join or poll answered "not yet" (waiting for meeting or host).
    pub waits: u8,
    /// meeting-api answers transiently on the join path.
    pub join_transients: u8,
    /// meeting-api may reject, report not found, not active or fail.
    pub join_errors: bool,
    /// Token requests meeting-api answers at all.
    pub token_answers: u8,
    /// Of those, answered transiently.
    pub token_transients: u8,
    /// A token request may be refused for good.
    pub token_fatal: bool,
    /// Connections may fail before opening or close after.
    pub link_drops: u8,
    /// Connections that may fail fatally before opening (TLS setup, a
    /// relay's 403).
    pub fatal_link_failures: u8,
    /// Relays refusing a room token as expired at the upgrade (a 401).
    pub token_expiries: u8,
    /// Fires of the held token's reuse window.
    pub token_window_ends: u8,
    /// Fires of the reconnect backoff: attempts after the first. A held
    /// token makes an attempt free of meeting-api, so this bounds them.
    pub backoff_fires: u8,
    /// UDP is blocked: no WebTransport connection ever opens (it may still
    /// fail, or hang until closed).
    pub udp_blocked: bool,
    /// RTT samples.
    pub rtt_samples: u8,
    /// Relay PARTICIPANT_JOINED announcements.
    pub relay_joins: u8,
    /// Relay PARTICIPANT_LEFT announcements.
    pub relay_lefts: u8,
    /// Relay MEETING_ENDED.
    pub relay_meeting_ended: u8,
    /// Relay "Session rejected" endings, in place of SESSION_ASSIGNED.
    pub relay_rejections: u8,
    /// Heartbeats from participants (each flips their mic or camera).
    pub heartbeats: u8,
    /// Heartbeats from participants that start or stop their screen share.
    pub share_flips: u8,
    /// Coalesced "media seen" reports.
    pub media_seen: u8,
    /// Payload-encryption key packets (`RSA_PUB_KEY`, `AES_KEY`) from
    /// participants: the browser's optional encryption, switched on.
    pub key_exchanges: u8,
    /// Coalesced reports of media that does not parse (encrypted, or
    /// garbage) from participants.
    pub unreadable_media: u8,
    /// Honest keyframe requests for our camera.
    pub keyframe_requests: u8,
    /// Forged packets from the forger.
    pub forgeries: u8,
    /// Our own sessions coming back at us: the relay announcing one the
    /// relay assigned us (a sibling candidate, an old elected session), or
    /// its heartbeat or media still in flight after a handover.
    pub own_session_echoes: u8,
    /// Decoder reports.
    pub decoder_reports: u8,
    /// Capture devices failing or stopping on their own.
    pub capture_failures: u8,
    /// User picks another microphone or camera.
    pub device_switches: u8,
    /// Fires of the RTT probe timer.
    pub rtt_probe_fires: u8,
    /// Fires of the keepalive heartbeat timer.
    pub heartbeat_fires: u8,
    /// Fires of the liveness window timer.
    pub liveness_fires: u8,
    /// Fires of the dead-relay watchdog (the relay going silent).
    pub watchdog_fires: u8,
    /// Cancelled or replaced timers that still fire once (a fire already in flight).
    pub late_fires: u8,
    /// Transport events for connections the model already closed.
    pub late_transport: u8,
    /// Fires of the waiting-room poll timer.
    pub waiting_poll_fires: u8,
    /// The relay's WAITING_ROOM_UPDATED pushes.
    pub waiting_pushes: u8,
    /// Host keys the user presses (admit, reject, admit all, end, toggle).
    pub host_commands: u8,
    /// Host calls that fail on the network (list or action).
    pub host_transients: u8,
    /// Host calls refused as an older server refuses a device.
    pub host_unsupported: u8,
    /// meeting-api stops counting us as host (NOT_HOST from then on).
    pub host_revoked: bool,
}

/// The environment's view of one connection.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Link {
    /// The candidate it was opened for.
    pub candidate: Candidate,
    /// The token request whose token it presented.
    pub token: u32,
    /// The transport is open (the model was told).
    pub open: bool,
    /// The relay assigned this session on it (genuine).
    pub session: Option<SessionId>,
    /// Our CONNECTION packet went out on it.
    pub activated: bool,
}

/// What a capture device (and the capture actor in front of it) is really
/// doing. Like the real actor: a start replaces whatever was opening or
/// running (so at most one capture per kind runs, whichever device it is
/// on), a stop cancels both, and each start reports at most twice
/// (`Started`, then `Stopped` or `Failed`), in order, on a queue that the
/// core reads whenever it gets to it: late, after any number of user
/// presses, device switches and faults.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct GhostDevice {
    /// The start being opened.
    pub opening: Option<u32>,
    /// The start that is really capturing.
    pub capturing: Option<u32>,
    /// Reports on their way to the core, oldest first.
    pub reports: Vec<(u32, CaptureReport)>,
    /// The last start issued and not stopped since.
    pub latest: Option<u32>,
    /// What the device has told the core is capturing: the latest start,
    /// once its `Started` was delivered and until it is stopped or a
    /// failure about it is delivered. What a heartbeat may claim.
    pub told_on: Option<u32>,
    /// The device the latest start opens (`None`: the one configured at
    /// launch).
    pub device: Option<DeviceId>,
    /// The device that last captured as far as the core was told, while a
    /// device picked after it is being opened: where a failure of the
    /// picked one must send the capture back.
    pub fallback: Option<Option<DeviceId>>,
    /// A failure of the picked device was delivered and the core has not
    /// yet started the device in `fallback` again.
    pub owed: Option<Option<DeviceId>>,
}

impl GhostDevice {
    /// Nothing opening, capturing or claimed.
    pub fn is_off(&self) -> bool {
        self.opening.is_none() && self.capturing.is_none()
    }

    /// The device to go back to if a start on another one fails now.
    fn working(&self) -> Option<Option<DeviceId>> {
        if self.told_on.is_some() {
            Some(self.device.clone())
        } else {
            self.fallback.clone()
        }
    }

    fn start(&mut self, start: u32, device: Option<DeviceId>) {
        let fallback = self.working().filter(|working| *working != device);
        let owed = self.owed.take().filter(|owed| *owed != device);
        *self = GhostDevice {
            opening: Some(start),
            latest: Some(start),
            device,
            reports: std::mem::take(&mut self.reports),
            fallback,
            owed,
            ..GhostDevice::default()
        };
    }

    /// Stops it. `restarting`: a start follows in the same step (a device
    /// switch), so what worked is still the fallback.
    fn stop(&mut self, restarting: bool) {
        let fallback = if restarting { self.working() } else { None };
        *self = GhostDevice {
            reports: std::mem::take(&mut self.reports),
            device: self.device.clone(),
            told_on: if restarting { self.told_on } else { None },
            fallback,
            ..GhostDevice::default()
        };
    }

    /// The head report reaches the core.
    fn deliver(&mut self) -> Option<(u32, CaptureReport)> {
        if self.reports.is_empty() {
            return None;
        }
        let (start, report) = self.reports.remove(0);
        if self.latest == Some(start) {
            match report {
                CaptureReport::Started => {
                    self.told_on = Some(start);
                    self.fallback = None;
                }
                CaptureReport::Stopped | CaptureReport::Failed => {
                    if self.told_on.is_none() {
                        // The picked device never captured: the core owes
                        // a start on the one that did.
                        self.owed = self.fallback.take();
                    }
                    self.told_on = None;
                    self.fallback = None;
                }
            }
        }
        Some((start, report))
    }
}

/// One meeting-api token request as the environment saw it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct TokenGhost {
    /// meeting-api handed out a token for it.
    pub granted: bool,
    /// A relay refused it as expired, or its reuse window ended: no
    /// connection may present it any more.
    pub retired: bool,
}

/// What a participant is really doing, and whether the relay announced it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
pub struct ActorGhost {
    /// Announced by the relay and not since left.
    pub announced: bool,
    /// Ever announced by the relay.
    pub ever_announced: bool,
    /// What it sends.
    pub media: PeerMedia,
}

/// A rule broken at the moment an effect was performed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum Breach {
    /// Sent on a connection that is not open.
    SentOnClosedConnection,
    /// Heartbeat, keyframe request or media route before CONNECTION on that connection.
    MediaBeforeActivation,
    /// A connection opened with a token not granted, or retired (refused
    /// by a relay, or past its reuse window).
    StaleToken,
    /// A token fetched while the model held a usable one.
    NeedlessTokenFetch,
    /// A token fetched while an undecided candidate connection was open.
    TokenFetchedMidAttempt,
    /// A connection id handed out twice.
    ConnectionIdReused,
    /// A keyframe request to a session the relay never bound to that user
    /// id, or to a session of ours.
    KeyframeRequestToUnverified,
    /// A keyframe request for a peer's stream while that stream's
    /// cooldown timer was armed.
    KeyframeRequestTooSoon,
    /// A keyframe request for a stream whose decoder had not said it
    /// needs one (the wrong stream named, or no decoder waiting at all).
    KeyframeRequestForIdleStream,
    /// A keyframe request's cooldown shorter than the back-off the stream's
    /// failures in a row call for.
    KeyframeBackoffIgnored,
    /// More decoders running than the limit.
    DecoderBudgetExceeded,
    /// A room token held for reuse longer than the token lives.
    TokenOutlivesExpiry,
    /// A host action sent while the same one (same person, or the same
    /// admit-all, end or toggle) was still in flight.
    HostActionRepeated,
    /// A waiting-room list asked for while one was in flight.
    ListWaitingTwice,
}

/// The environment state: [`ArenaFields`] behind a shared, copy-on-write
/// pointer, read and written as if the fields were its own. The explorer
/// keeps several copies of every world it visits; shared, they hold one
/// environment between them. See [`ClientState`] for the same pattern.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Arena(Arc<ArenaFields>);

impl Deref for Arena {
    type Target = ArenaFields;

    fn deref(&self) -> &ArenaFields {
        &self.0
    }
}

impl DerefMut for Arena {
    fn deref_mut(&mut self) -> &mut ArenaFields {
        Arc::make_mut(&mut self.0)
    }
}

/// Everything [`Arena`] holds. Reached through it.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct ArenaFields {
    /// What may still happen.
    pub budgets: Budgets,
    /// meeting-api calls waiting for an answer.
    pub api: Vec<ApiCall>,
    /// Armed timers.
    pub timers: Timers<TimerId>,
    /// Cancelled or replaced timers whose fire may still arrive.
    pub late_timers: Vec<Armed<TimerId>>,
    /// Connections the model opened and nobody closed.
    pub links: BTreeMap<ConnectionId, Link>,
    /// Connections the model closed, which may still produce a late event.
    pub late_links: BTreeSet<ConnectionId>,
    /// The highest connection id ever opened, plus one.
    pub connection_ids_used: u32,
    /// The microphone.
    pub microphone: GhostDevice,
    /// The camera.
    pub camera: GhostDevice,
    /// Running decoders, by peer and stream.
    pub decoders: BTreeSet<(SessionId, StreamKind)>,
    /// Running decoders whose last report was `NeedKeyframe` (since they
    /// started or were flushed).
    pub waiting_keyframe: BTreeSet<(SessionId, StreamKind)>,
    /// `Failing` reports in a row per running decoder (since it started,
    /// was flushed or reported a plain `NeedKeyframe`).
    pub failures: BTreeMap<(SessionId, StreamKind), u8>,
    /// Keyframe cooldowns armed longer than the base for a failing stream.
    pub keyframe_asks_backed_off: u8,
    /// The client's keyframe cooldown and its cap (`Durations`).
    pub keyframe_cooldown: (u32, u32),
    /// Live audio voices, and whether each is muted.
    pub voices: BTreeMap<SessionId, bool>,
    /// Where captured media goes.
    pub media_route: Option<ConnectionId>,
    /// Whose inbound media the driver plays. Not cleared when that
    /// connection closes: the model must say so.
    pub media_accept: Option<ConnectionId>,
    /// The last heartbeat sent: on which connection, with which flags.
    pub last_heartbeat: Option<(ConnectionId, MediaFlags)>,
    /// Participants.
    pub actors: BTreeMap<SessionId, ActorGhost>,
    /// Every session the relay assigned to us.
    pub assigned_sessions: BTreeSet<SessionId>,
    /// The relay really ended the meeting.
    pub meeting_ended_by_relay: bool,
    /// The relay really rejected our session.
    pub session_rejected_by_relay: bool,
    /// The user pressed leave.
    pub leave_requested: bool,
    /// Token requests.
    pub tokens: BTreeMap<u32, TokenGhost>,
    /// The newest token request.
    pub last_token_request: u32,
    /// The token the client was handed for its newest request, while it
    /// is not retired: the one it must reuse rather than fetch another.
    pub usable_token: Option<u32>,
    /// A `DrawBackoff` waits for its answer.
    pub draw_pending: bool,
    /// Candidates that really failed fatally.
    pub fatal_candidates: BTreeSet<Candidate>,
    /// The next session id the relay hands out.
    pub next_session: u64,
    /// Rules broken by an effect when it was performed.
    pub breaches: BTreeSet<Breach>,
    /// The decoder limit, copied from the client's configuration.
    pub max_decoders: u8,
    /// Activated connections the network took away.
    pub elected_links_lost: u8,
    /// Steps that closed an activated connection and activated another.
    pub handovers: u8,
    /// Activated connections lost while a re-election was under way
    /// (a token requested or candidates open).
    pub lost_mid_reelection: u8,
    /// meeting-api's waiting room, as it really is.
    pub waiting_room: Vec<WaitingEntry>,
    /// meeting-api's waiting-room setting.
    pub waiting_room_on: bool,
    /// meeting-api no longer counts us as host.
    pub host_revoked: bool,
    /// meeting-api ended the meeting at our request.
    pub ended_for_all: bool,
    /// Connection attempts (steps that open candidates while no
    /// connection is activated) since a connection was last activated.
    pub attempts_without_election: u8,
    /// How long tokens live, copied from the cast.
    pub token_lifetime_ms: Option<u32>,
}

impl Arena {
    /// A fresh environment with these budgets.
    pub fn new(budgets: Budgets, cast: &Cast, max_decoders: u8) -> Self {
        Arena(Arc::new(ArenaFields {
            budgets,
            api: Vec::new(),
            timers: Timers::default(),
            late_timers: Vec::new(),
            links: BTreeMap::new(),
            late_links: BTreeSet::new(),
            connection_ids_used: 0,
            microphone: GhostDevice::default(),
            camera: GhostDevice::default(),
            decoders: BTreeSet::new(),
            waiting_keyframe: BTreeSet::new(),
            failures: BTreeMap::new(),
            keyframe_asks_backed_off: 0,
            // Set from the scenario's config (`check::initial_world`).
            keyframe_cooldown: (0, 0),
            voices: BTreeMap::new(),
            media_route: None,
            media_accept: None,
            last_heartbeat: None,
            actors: cast
                .announceable()
                .map(|actor| (actor.session, ActorGhost::default()))
                .collect(),
            assigned_sessions: BTreeSet::new(),
            meeting_ended_by_relay: false,
            session_rejected_by_relay: false,
            leave_requested: false,
            tokens: BTreeMap::new(),
            last_token_request: 0,
            usable_token: None,
            draw_pending: false,
            fatal_candidates: BTreeSet::new(),
            next_session: 100,
            breaches: BTreeSet::new(),
            max_decoders,
            elected_links_lost: 0,
            handovers: 0,
            lost_mid_reelection: 0,
            waiting_room: cast.waiting.clone(),
            waiting_room_on: true,
            host_revoked: false,
            ended_for_all: false,
            attempts_without_election: 0,
            token_lifetime_ms: cast.token_lifetime_ms,
        }))
    }

    fn end_link(&mut self, connection: ConnectionId) {
        self.links.remove(&connection);
    }

    /// No connection may present `request`'s token from now on.
    fn retire_token(&mut self, request: u32) {
        if let Some(token) = self.tokens.get_mut(&request) {
            token.retired = true;
        }
        if self.usable_token == Some(request) {
            self.usable_token = None;
        }
    }

    fn retire_timer(&mut self, timer: Armed<TimerId>) {
        if self.budgets.late_fires > 0 {
            self.late_timers.push(timer);
        }
    }

    fn disarm(&mut self, id: TimerId) {
        let (gone, kept): (Vec<_>, Vec<_>) = self
            .timers
            .armed
            .drain(..)
            .partition(|timer| timer.id == id);
        self.timers.armed = kept;
        for timer in gone {
            self.retire_timer(timer);
        }
    }

    fn breach(&mut self, breach: Breach) {
        self.breaches.insert(breach);
    }

    fn absorb(&mut self, cast: &Cast, owner: &MachineId, effects: &[Effect]) {
        let mut closed_activated = false;
        let mut activated_another = false;
        let opens = effects
            .iter()
            .any(|effect| matches!(effect, Effect::OpenConnection { .. }));
        if opens && !self.links.values().any(|link| link.activated) {
            self.attempts_without_election = self.attempts_without_election.saturating_add(1);
        }
        let restarts = |device: CaptureDevice| {
            effects.iter().any(|effect| match device {
                CaptureDevice::Microphone => matches!(effect, Effect::StartMicrophone { .. }),
                CaptureDevice::Camera => matches!(effect, Effect::StartCamera { .. }),
            })
        };
        let (restarts_microphone, restarts_camera) = (
            restarts(CaptureDevice::Microphone),
            restarts(CaptureDevice::Camera),
        );
        for effect in effects {
            match effect {
                Effect::MeetingApi(call) => {
                    if let Some(breach) = self.repeats(call) {
                        self.breach(breach);
                    }
                    if let ApiCall::FetchToken { request } = call {
                        let undecided = self.links.values().any(|link| !link.activated);
                        if undecided {
                            self.breach(Breach::TokenFetchedMidAttempt);
                        }
                        if self.usable_token.is_some() {
                            self.breach(Breach::NeedlessTokenFetch);
                        }
                        self.last_token_request = *request;
                        self.tokens.insert(
                            *request,
                            TokenGhost {
                                granted: false,
                                retired: false,
                            },
                        );
                    }
                    self.api.push(call.clone());
                }
                Effect::OpenConnection {
                    connection,
                    relay,
                    transport,
                    token_request,
                } => {
                    if connection.0 < self.connection_ids_used {
                        self.breach(Breach::ConnectionIdReused);
                    }
                    self.connection_ids_used = connection.0 + 1;
                    let usable = self
                        .tokens
                        .get(token_request)
                        .is_some_and(|token| token.granted && !token.retired);
                    if !usable {
                        self.breach(Breach::StaleToken);
                    }
                    self.links.insert(
                        *connection,
                        Link {
                            candidate: Candidate {
                                relay: *relay,
                                transport: *transport,
                            },
                            token: *token_request,
                            open: false,
                            session: None,
                            activated: false,
                        },
                    );
                }
                Effect::DrawBackoff => self.draw_pending = true,
                Effect::CloseConnection { connection } => {
                    closed_activated |= self
                        .links
                        .get(connection)
                        .is_some_and(|link| link.activated);
                    self.end_link(*connection);
                    if self.media_route == Some(*connection) {
                        self.media_route = None;
                    }
                    if self.budgets.late_transport > 0 {
                        self.late_links.insert(*connection);
                    }
                }
                Effect::Send {
                    connection, packet, ..
                } => {
                    activated_another |= *packet == Outbound::Connection;
                    self.absorb_send(cast, *connection, packet)
                }
                Effect::RouteMedia { connection } => {
                    if let Some(connection) = connection {
                        let ready = self
                            .links
                            .get(connection)
                            .is_some_and(|link| link.open && link.activated);
                        if !ready {
                            self.breach(Breach::MediaBeforeActivation);
                        }
                    }
                    self.media_route = *connection;
                }
                Effect::AcceptMedia { connection } => {
                    if let Some(connection) = connection {
                        let ready = self
                            .links
                            .get(connection)
                            .is_some_and(|link| link.open && link.activated);
                        if !ready {
                            self.breach(Breach::MediaBeforeActivation);
                        }
                    }
                    self.media_accept = *connection;
                }
                Effect::ArmTimer {
                    timer,
                    generation,
                    duration_ms,
                } => {
                    let outlives = self
                        .token_lifetime_ms
                        .is_some_and(|lifetime| *duration_ms > lifetime);
                    if *timer == TimerId::TokenReuse && outlives {
                        self.breach(Breach::TokenOutlivesExpiry);
                    }
                    if let TimerId::KeyframeRequest(session, stream) = timer {
                        let level = self.failures.get(&(*session, *stream)).copied();
                        let (base, max) = self.keyframe_cooldown;
                        let wanted = keyframe_cooldown_ms(base, max, level.unwrap_or(0));
                        if *duration_ms < wanted {
                            self.breach(Breach::KeyframeBackoffIgnored);
                        } else if *duration_ms > base {
                            self.keyframe_asks_backed_off =
                                self.keyframe_asks_backed_off.saturating_add(1);
                        }
                    }
                    self.disarm(*timer);
                    self.timers.arm(*timer, *generation, owner);
                }
                Effect::CancelTimer { timer } => self.disarm(*timer),
                Effect::StartVideoDecoder { session, stream } => {
                    self.decoders.insert((*session, *stream));
                    self.waiting_keyframe.remove(&(*session, *stream));
                    self.failures.remove(&(*session, *stream));
                    if self.decoders.len() > usize::from(self.max_decoders) {
                        self.breach(Breach::DecoderBudgetExceeded);
                    }
                }
                Effect::StopVideoDecoder { session, stream } => {
                    self.decoders.remove(&(*session, *stream));
                    self.waiting_keyframe.remove(&(*session, *stream));
                    self.failures.remove(&(*session, *stream));
                }
                Effect::FlushVideoDecoder { session, stream } => {
                    self.waiting_keyframe.remove(&(*session, *stream));
                    self.failures.remove(&(*session, *stream));
                }
                Effect::AddVoice { session, muted } => {
                    self.voices.insert(*session, *muted);
                }
                Effect::RemoveVoice { session } => {
                    self.voices.remove(session);
                }
                Effect::MuteVoice { session, muted } => {
                    if let Some(voice) = self.voices.get_mut(session) {
                        *voice = *muted;
                    }
                }
                Effect::FlushVoice { .. } => {}
                Effect::StartMicrophone { start, device } => {
                    self.microphone.start(*start, device.clone())
                }
                Effect::StopMicrophone => self.microphone.stop(restarts_microphone),
                Effect::StartCamera { start, device } => self.camera.start(*start, device.clone()),
                Effect::StopCamera => self.camera.stop(restarts_camera),
                // The speaker is outside the exploration: its switch ids
                // are proved by the core's unit tests.
                Effect::ForceKeyframe | Effect::SelectSpeaker { .. } | Effect::Ui(_) => {}
            }
        }
        if closed_activated && activated_another {
            self.handovers = self.handovers.saturating_add(1);
        }
    }

    fn absorb_send(&mut self, cast: &Cast, connection: ConnectionId, packet: &Outbound) {
        let Some(link) = self.links.get(&connection).copied() else {
            self.breach(Breach::SentOnClosedConnection);
            return;
        };
        if !link.open {
            self.breach(Breach::SentOnClosedConnection);
            return;
        }
        match packet {
            Outbound::Connection => {
                if let Some(entry) = self.links.get_mut(&connection) {
                    entry.activated = true;
                }
                self.attempts_without_election = 0;
            }
            Outbound::RttProbe => {}
            Outbound::Heartbeat { audio, video } => {
                if !link.activated {
                    self.breach(Breach::MediaBeforeActivation);
                }
                self.last_heartbeat = Some((
                    connection,
                    MediaFlags {
                        audio: *audio,
                        video: *video,
                    },
                ));
            }
            Outbound::KeyframeRequest {
                session,
                target_user,
                stream,
            } => {
                if !link.activated {
                    self.breach(Breach::MediaBeforeActivation);
                }
                let bound = cast.actor(*session).is_some_and(|actor| {
                    actor.user == *target_user
                        && self
                            .actors
                            .get(session)
                            .is_some_and(|ghost| ghost.ever_announced)
                });
                if !bound || self.assigned_sessions.contains(session) {
                    self.breach(Breach::KeyframeRequestToUnverified);
                }
                let cooling = self
                    .timers
                    .armed
                    .iter()
                    .any(|timer| timer.id == TimerId::KeyframeRequest(*session, *stream));
                if cooling {
                    self.breach(Breach::KeyframeRequestTooSoon);
                }
                if !self.waiting_keyframe.contains(&(*session, *stream)) {
                    self.breach(Breach::KeyframeRequestForIdleStream);
                }
            }
        }
    }

    /// A host call that repeats one still in flight.
    fn repeats(&self, call: &ApiCall) -> Option<Breach> {
        let same_target = |a: &HostAction, b: &HostAction| match (a.user(), b.user()) {
            (Some(x), Some(y)) => x == y,
            (None, None) => std::mem::discriminant(a) == std::mem::discriminant(b),
            _ => false,
        };
        match call {
            ApiCall::ListWaiting => self
                .api
                .contains(&ApiCall::ListWaiting)
                .then_some(Breach::ListWaitingTwice),
            ApiCall::Host(action) => self
                .api
                .iter()
                .any(
                    |pending| matches!(pending, ApiCall::Host(other) if same_target(action, other)),
                )
                .then_some(Breach::HostActionRepeated),
            _ => None,
        }
    }

    /// A link that is open, has its genuine session, and may carry relay traffic.
    fn relay_links(&self) -> Vec<(ConnectionId, SessionId)> {
        self.links
            .iter()
            .filter(|(_, link)| link.open)
            .filter_map(|(id, link)| link.session.map(|session| (*id, session)))
            .collect()
    }
}

fn deliver<M: Model<Event = Event>>(
    label: impl Into<String>,
    event: Event,
    next: Arena,
) -> Choice<M, Arena> {
    Choice::deliver(label, event, &client_id(), next)
}

fn relay_event(connection: ConnectionId, origin: Origin, message: RelayMessage) -> Event {
    Event::Relay {
        connection,
        origin,
        message,
    }
}

/// The device a first pick switches to.
pub const SWITCH_TO: &str = "usb";
/// The device the pick after that switches back to.
pub const SWITCH_BACK: &str = "built-in";

/// The environment for one configuration. The cast is fixed; the arena
/// holds everything that changes.
pub fn environment<M>(cast: Cast) -> Environment<M, Arena>
where
    M: Model<State = ClientState, Event = Event, Effect = Effect>,
{
    let absorb_cast = cast.clone();
    Environment::new(
        move |arena: &mut Arena, owner: &MachineId, effects: &[Effect]| {
            arena.absorb(&absorb_cast, owner, effects)
        },
        move |arena: &Arena, machines: &BTreeMap<MachineId, ClientState>| {
            let Some(client) = machines.get(&client_id()) else {
                return Vec::new();
            };
            let mut choices = Vec::new();
            user_choices::<M>(arena, client, &mut choices);
            api_choices::<M>(arena, &cast, &mut choices);
            network_choices::<M>(arena, &cast, &mut choices);
            relay_choices::<M>(arena, &cast, client, &mut choices);
            forger_choices::<M>(arena, &cast, client, &mut choices);
            device_choices::<M>(arena, &mut choices);
            timer_choices::<M>(arena, &mut choices);
            choices
        },
    )
}

fn user_choices<M: Model<Event = Event>>(
    arena: &Arena,
    client: &ClientState,
    out: &mut Vec<Choice<M, Arena>>,
) {
    let budgets = &arena.budgets;
    if budgets.joins > 0 {
        let mut next = arena.clone();
        next.budgets.joins -= 1;
        out.push(deliver("user joins", Event::Ui(UiCommand::Join), next));
    }
    if budgets.leaves > 0 {
        let mut next = arena.clone();
        next.budgets.leaves -= 1;
        next.leave_requested = true;
        out.push(deliver("user leaves", Event::Ui(UiCommand::Leave), next));
    }
    if budgets.microphone_toggles > 0 {
        let mut next = arena.clone();
        next.budgets.microphone_toggles -= 1;
        out.push(deliver(
            "user toggles the microphone",
            Event::Ui(UiCommand::SetMicrophone(!client.local.microphone.wanted)),
            next.clone(),
        ));
        // A repeated intent (a second key press before the first landed):
        // must change nothing.
        out.push(deliver(
            "user repeats the microphone setting",
            Event::Ui(UiCommand::SetMicrophone(client.local.microphone.wanted)),
            next,
        ));
    }
    if budgets.camera_toggles > 0 {
        let mut next = arena.clone();
        next.budgets.camera_toggles -= 1;
        out.push(deliver(
            "user toggles the camera",
            Event::Ui(UiCommand::SetCamera(!client.local.camera.wanted)),
            next.clone(),
        ));
        out.push(deliver(
            "user repeats the camera setting",
            Event::Ui(UiCommand::SetCamera(client.local.camera.wanted)),
            next,
        ));
    }
    if budgets.device_switches > 0 {
        // Two devices per kind, picked in turn: the first pick is a device
        // other than the one configured at launch.
        for (kind, entry) in [
            (DeviceKind::Microphone, &client.local.microphone),
            (DeviceKind::Camera, &client.local.camera),
        ] {
            let id = if entry.selected.as_ref().is_some_and(|id| id.0 == SWITCH_TO) {
                DeviceId::new(SWITCH_BACK)
            } else {
                DeviceId::new(SWITCH_TO)
            };
            let mut next = arena.clone();
            next.budgets.device_switches -= 1;
            out.push(deliver(
                format!("user picks the {kind:?} {}", id.0),
                Event::Ui(UiCommand::SelectDevice { kind, id }),
                next,
            ));
        }
    }
    if budgets.visibility_changes > 0 {
        let everyone: Vec<SessionId> = client.roster.keys().copied().collect();
        let reversed: Vec<SessionId> = everyone.iter().rev().copied().collect();
        let first: Vec<SessionId> = everyone.iter().take(1).copied().collect();
        for (label, sessions) in [
            ("user shows everyone", everyone.clone()),
            ("user shows everyone, last first", reversed),
            ("user shows only the first peer", first),
            (
                "user shows everyone, listed twice",
                everyone.iter().chain(everyone.iter()).copied().collect(),
            ),
            ("user shows nobody", Vec::new()),
        ] {
            if sessions == client.visible {
                continue;
            }
            let mut next = arena.clone();
            next.budgets.visibility_changes -= 1;
            out.push(deliver(
                label,
                Event::Ui(UiCommand::SetVisible(sessions)),
                next,
            ));
        }
    }
    if budgets.host_commands > 0 {
        // Every host key, also when the model does not think we host (the
        // keys must then do nothing but say so), and twice in a row.
        let hosting = &client.hosting;
        let mut actions: Vec<HostAction> = hosting
            .waiting
            .iter()
            .flat_map(|entry| {
                [
                    HostAction::Admit {
                        user: entry.user_id.clone(),
                    },
                    HostAction::Reject {
                        user: entry.user_id.clone(),
                    },
                ]
            })
            .collect();
        actions.push(HostAction::AdmitAll);
        actions.push(HostAction::EndMeeting);
        actions.push(HostAction::SetWaitingRoom(
            !hosting.waiting_room.unwrap_or(true),
        ));
        for action in actions {
            let mut next = arena.clone();
            next.budgets.host_commands -= 1;
            out.push(deliver(
                format!("user presses {action:?}"),
                Event::Ui(UiCommand::Host(action)),
                next,
            ));
        }
    }
    if budgets.stage_changes > 0 {
        // Any peer may be put on stage, sharing or not: the UI's choice is
        // not the model's to trust.
        let mut stages: Vec<(String, Option<SessionId>)> = client
            .roster
            .keys()
            .filter(|session| client.stage != Some(**session))
            .map(|session| {
                (
                    format!("user puts s{}'s share on stage", session.0),
                    Some(*session),
                )
            })
            .collect();
        if client.stage.is_some() {
            stages.push(("user clears the stage".to_string(), None));
        }
        for (label, stage) in stages {
            let mut next = arena.clone();
            next.budgets.stage_changes -= 1;
            out.push(deliver(label, Event::Ui(UiCommand::SetStage(stage)), next));
        }
    }
}

fn api_choices<M: Model<Event = Event>>(
    arena: &Arena,
    cast: &Cast,
    out: &mut Vec<Choice<M, Arena>>,
) {
    let budgets = &arena.budgets;
    for (index, call) in arena.api.iter().enumerate() {
        let mut answered = arena.clone();
        answered.api.remove(index);
        // (answer, waits used, transients used, token transients used, token answers used)
        let mut answers: Vec<(ApiAnswer, Budgets)> = Vec::new();
        let spend = |change: &dyn Fn(&mut Budgets)| {
            let mut budgets = answered.budgets.clone();
            change(&mut budgets);
            budgets
        };
        let admitted = cast.me.clone();
        let host = if cast.hosting {
            HostFacts {
                is_host: true,
                host_user: Some(cast.me.clone()),
                waiting_room: Some(true),
            }
        } else {
            HostFacts::default()
        };
        match call {
            ApiCall::Join => {
                answers.push((
                    ApiAnswer::Join(JoinAnswer::Admitted {
                        user_id: admitted.clone(),
                        host: host.clone(),
                    }),
                    spend(&|_| {}),
                ));
                if budgets.waits > 0 {
                    for answer in [JoinAnswer::WaitingForMeeting, JoinAnswer::WaitingForHost] {
                        answers.push((ApiAnswer::Join(answer), spend(&|b| b.waits -= 1)));
                    }
                }
                if budgets.join_transients > 0 {
                    answers.push((
                        ApiAnswer::Join(JoinAnswer::Transient),
                        spend(&|b| b.join_transients -= 1),
                    ));
                }
                if budgets.join_errors {
                    for answer in [
                        JoinAnswer::Rejected,
                        JoinAnswer::NotFound,
                        JoinAnswer::MeetingNotActive,
                        JoinAnswer::Fatal,
                    ] {
                        answers.push((ApiAnswer::Join(answer), spend(&|_| {})));
                    }
                }
            }
            ApiCall::PollMeeting => {
                answers.push((
                    ApiAnswer::MeetingPolled(MeetingPoll::Active),
                    spend(&|_| {}),
                ));
                if budgets.waits > 0 {
                    answers.push((
                        ApiAnswer::MeetingPolled(MeetingPoll::NotStarted),
                        spend(&|b| b.waits -= 1),
                    ));
                }
                if budgets.join_transients > 0 {
                    answers.push((
                        ApiAnswer::MeetingPolled(MeetingPoll::Transient),
                        spend(&|b| b.join_transients -= 1),
                    ));
                }
                if budgets.join_errors {
                    for answer in [MeetingPoll::Ended, MeetingPoll::Fatal] {
                        answers.push((ApiAnswer::MeetingPolled(answer), spend(&|_| {})));
                    }
                }
            }
            ApiCall::PollAdmission => {
                answers.push((
                    ApiAnswer::AdmissionPolled(AdmissionPoll::Admitted {
                        user_id: admitted.clone(),
                        host: host.clone(),
                    }),
                    spend(&|_| {}),
                ));
                if budgets.waits > 0 {
                    answers.push((
                        ApiAnswer::AdmissionPolled(AdmissionPoll::Waiting),
                        spend(&|b| b.waits -= 1),
                    ));
                }
                if budgets.join_transients > 0 {
                    answers.push((
                        ApiAnswer::AdmissionPolled(AdmissionPoll::Transient),
                        spend(&|b| b.join_transients -= 1),
                    ));
                }
                if budgets.join_errors {
                    for answer in [AdmissionPoll::Rejected, AdmissionPoll::Fatal] {
                        answers.push((ApiAnswer::AdmissionPolled(answer), spend(&|_| {})));
                    }
                }
            }
            ApiCall::FetchToken { request } => {
                if budgets.token_answers == 0 {
                    continue;
                }
                answers.push((
                    ApiAnswer::Token {
                        request: *request,
                        outcome: TokenOutcome::Ok {
                            lifetime_ms: cast.token_lifetime_ms,
                        },
                    },
                    spend(&|b| b.token_answers -= 1),
                ));
                if budgets.token_transients > 0 {
                    answers.push((
                        ApiAnswer::Token {
                            request: *request,
                            outcome: TokenOutcome::Transient,
                        },
                        spend(&|b| {
                            b.token_answers -= 1;
                            b.token_transients -= 1;
                        }),
                    ));
                }
                if budgets.token_fatal {
                    answers.push((
                        ApiAnswer::Token {
                            request: *request,
                            outcome: TokenOutcome::Fatal,
                        },
                        spend(&|b| b.token_answers -= 1),
                    ));
                }
            }
            ApiCall::ListParticipants => {
                let entries = cast
                    .announceable()
                    .filter_map(|actor| {
                        actor.api_name.as_ref().map(|name| ParticipantEntry {
                            user_id: actor.user.clone(),
                            display_name: name.clone(),
                        })
                    })
                    .collect();
                answers.push((ApiAnswer::Participants(entries), spend(&|_| {})));
            }
            ApiCall::Leave => answers.push((ApiAnswer::Left, spend(&|_| {}))),
            ApiCall::ListWaiting => {
                let truth = if arena.host_revoked {
                    WaitingAnswer::Refused(Refusal::NotHost)
                } else {
                    WaitingAnswer::Listed {
                        waiting: arena.waiting_room.clone(),
                        total: arena.waiting_room.len() as u32,
                    }
                };
                answers.push((ApiAnswer::Waiting(truth), spend(&|_| {})));
                if budgets.host_transients > 0 {
                    answers.push((
                        ApiAnswer::Waiting(WaitingAnswer::Transient),
                        spend(&|b| b.host_transients -= 1),
                    ));
                }
                if budgets.host_unsupported > 0 {
                    answers.push((
                        ApiAnswer::Waiting(WaitingAnswer::Refused(Refusal::Unsupported)),
                        spend(&|b| b.host_unsupported -= 1),
                    ));
                }
            }
            ApiCall::Host(action) => {
                let outcome = if arena.host_revoked {
                    HostOutcome::Refused(Refusal::NotHost)
                } else {
                    match action {
                        HostAction::Admit { user } | HostAction::Reject { user } => {
                            if arena
                                .waiting_room
                                .iter()
                                .any(|entry| entry.user_id == *user)
                            {
                                HostOutcome::Done
                            } else {
                                HostOutcome::Gone
                            }
                        }
                        _ => HostOutcome::Done,
                    }
                };
                let answer = |outcome| ApiAnswer::Host {
                    action: action.clone(),
                    outcome,
                };
                answers.push((answer(outcome), spend(&|_| {})));
                if budgets.host_transients > 0 {
                    answers.push((
                        answer(HostOutcome::Transient),
                        spend(&|b| b.host_transients -= 1),
                    ));
                }
                if budgets.host_unsupported > 0 {
                    answers.push((
                        answer(HostOutcome::Refused(Refusal::Unsupported)),
                        spend(&|b| b.host_unsupported -= 1),
                    ));
                }
            }
        }
        for (answer, budgets) in answers {
            let mut next = answered.clone();
            next.budgets = budgets;
            if let ApiAnswer::Host {
                action,
                outcome: HostOutcome::Done,
            } = &answer
            {
                // The server's side of a confirmed action.
                match action {
                    HostAction::Admit { user } | HostAction::Reject { user } => {
                        next.waiting_room.retain(|entry| entry.user_id != *user)
                    }
                    HostAction::AdmitAll => next.waiting_room.clear(),
                    HostAction::EndMeeting => next.ended_for_all = true,
                    HostAction::SetWaitingRoom(on) => {
                        next.waiting_room_on = *on;
                        if !*on {
                            next.waiting_room.clear();
                        }
                    }
                }
            }
            if let ApiAnswer::Token {
                request,
                outcome: TokenOutcome::Ok { .. },
            } = &answer
            {
                if let Some(token) = next.tokens.get_mut(request) {
                    token.granted = true;
                }
                if *request == next.last_token_request {
                    next.usable_token = Some(*request);
                }
            }
            out.push(deliver(
                format!("meeting-api {call:?} answers {answer:?}"),
                Event::MeetingApi(answer),
                next,
            ));
        }
    }
}

fn network_choices<M: Model<Event = Event>>(
    arena: &Arena,
    cast: &Cast,
    out: &mut Vec<Choice<M, Arena>>,
) {
    let budgets = &arena.budgets;
    if arena.draw_pending {
        // The random draw for the next reconnect delay, at both ends.
        for permille in [0, 999] {
            let mut next = arena.clone();
            next.draw_pending = false;
            out.push(deliver(
                format!("the backoff draw is {permille}"),
                Event::BackoffDrawn { permille },
                next,
            ));
        }
    }
    for (id, link) in &arena.links {
        let transport = |change| Event::Transport {
            connection: *id,
            change,
        };
        let blocked =
            budgets.udp_blocked && link.candidate.transport == TransportKind::WebTransport;
        if !link.open && blocked {
            // QUIC never gets through; the link may only fail or hang.
        } else if !link.open {
            let mut next = arena.clone();
            if let Some(entry) = next.links.get_mut(id) {
                entry.open = true;
            }
            out.push(deliver(
                format!("connection #{} opens", id.0),
                transport(TransportChange::Opened),
                next,
            ));
        } else if link.session.is_none() {
            if budgets.relay_rejections > 0 {
                // Starting the session failed: the relay says why, instead
                // of assigning a session, and closes.
                let mut next = arena.clone();
                next.budgets.relay_rejections -= 1;
                next.session_rejected_by_relay = true;
                out.push(deliver(
                    format!("relay rejects the session on #{}", id.0),
                    relay_event(
                        *id,
                        Origin::FromRelay,
                        RelayMessage::SessionRejected {
                            message: SESSION_REJECTED_TEXT.into(),
                        },
                    ),
                    next,
                ));
            }
            // The relay's first packet on every connection.
            let mut next = arena.clone();
            let session = SessionId(next.next_session);
            next.next_session += 1;
            next.assigned_sessions.insert(session);
            if let Some(entry) = next.links.get_mut(id) {
                entry.session = Some(session);
            }
            out.push(deliver(
                format!("relay assigns session {} on #{}", session.0, id.0),
                relay_event(
                    *id,
                    Origin::of_wrapper_session(session.0),
                    RelayMessage::SessionAssigned { session },
                ),
                next,
            ));
        }
        if budgets.link_drops > 0 {
            let mut next = arena.clone();
            next.budgets.link_drops -= 1;
            if link.activated {
                next.elected_links_lost = next.elected_links_lost.saturating_add(1);
                let reelecting = arena.links.len() > 1
                    || arena
                        .api
                        .iter()
                        .any(|call| matches!(call, ApiCall::FetchToken { .. }));
                if reelecting {
                    next.lost_mid_reelection = next.lost_mid_reelection.saturating_add(1);
                }
            }
            next.end_link(*id);
            let (label, change) = if link.open {
                ("closes", TransportChange::Closed)
            } else {
                ("fails", TransportChange::Failed { fatal: false })
            };
            out.push(deliver(
                format!("connection #{} {label}", id.0),
                transport(change),
                next,
            ));
        }
        if budgets.fatal_link_failures > 0 && !link.open {
            let mut next = arena.clone();
            next.budgets.fatal_link_failures -= 1;
            next.end_link(*id);
            next.fatal_candidates.insert(link.candidate);
            out.push(deliver(
                format!("connection #{} fails fatally", id.0),
                transport(TransportChange::Failed { fatal: true }),
                next,
            ));
        }
        if budgets.token_expiries > 0 && !link.open && !blocked {
            let mut next = arena.clone();
            next.budgets.token_expiries -= 1;
            next.end_link(*id);
            next.retire_token(link.token);
            out.push(deliver(
                format!("relay refuses #{}'s token {} as expired", id.0, link.token),
                transport(TransportChange::TokenExpired),
                next,
            ));
        }
        if link.open && budgets.rtt_samples > 0 {
            for rtt_ms in &cast.rtt_values {
                let mut next = arena.clone();
                next.budgets.rtt_samples -= 1;
                out.push(deliver(
                    format!("rtt on #{} = {rtt_ms} ms", id.0),
                    Event::RttSample {
                        connection: *id,
                        rtt_ms: *rtt_ms,
                    },
                    next,
                ));
            }
        }
    }
    if budgets.late_transport > 0 {
        for id in &arena.late_links {
            for (label, change) in [
                (
                    "late: closed connection reports open",
                    TransportChange::Opened,
                ),
                (
                    "late: closed connection reports closed",
                    TransportChange::Closed,
                ),
            ] {
                let mut next = arena.clone();
                next.budgets.late_transport -= 1;
                next.late_links.remove(id);
                out.push(deliver(
                    format!("{label} #{}", id.0),
                    Event::Transport {
                        connection: *id,
                        change,
                    },
                    next,
                ));
            }
        }
    }
}

fn relay_choices<M: Model<Event = Event>>(
    arena: &Arena,
    cast: &Cast,
    client: &ClientState,
    out: &mut Vec<Choice<M, Arena>>,
) {
    let budgets = &arena.budgets;
    if budgets.host_revoked && !arena.host_revoked {
        let mut next = arena.clone();
        next.budgets.host_revoked = false;
        next.host_revoked = true;
        // Not an event: meeting-api's next answer says so.
        out.push(Choice::env_only(
            "meeting-api stops counting us as host",
            next,
        ));
    }
    for (connection, _our_session) in arena.relay_links() {
        if budgets.waiting_pushes > 0 {
            let mut next = arena.clone();
            next.budgets.waiting_pushes -= 1;
            out.push(deliver(
                format!("relay on #{}: waiting room updated", connection.0),
                relay_event(
                    connection,
                    Origin::FromRelay,
                    RelayMessage::WaitingRoomUpdated,
                ),
                next,
            ));
        }
        if budgets.relay_joins > 0 {
            for actor in cast.announceable() {
                if arena
                    .actors
                    .get(&actor.session)
                    .is_some_and(|ghost| ghost.announced)
                {
                    continue;
                }
                let mut next = arena.clone();
                next.budgets.relay_joins -= 1;
                if let Some(ghost) = next.actors.get_mut(&actor.session) {
                    ghost.announced = true;
                    ghost.ever_announced = true;
                }
                out.push(deliver(
                    format!("relay on #{}: {} joined", connection.0, actor.nickname),
                    relay_event(
                        connection,
                        Origin::FromRelay,
                        RelayMessage::ParticipantJoined {
                            session: actor.session,
                            user_id: actor.user.clone(),
                            display_name: actor.relay_name.clone(),
                        },
                    ),
                    next,
                ));
            }
        }
        if budgets.relay_lefts > 0 {
            for actor in cast.announceable() {
                if !arena
                    .actors
                    .get(&actor.session)
                    .is_some_and(|ghost| ghost.announced)
                {
                    continue;
                }
                let mut next = arena.clone();
                next.budgets.relay_lefts -= 1;
                if let Some(ghost) = next.actors.get_mut(&actor.session) {
                    ghost.announced = false;
                }
                out.push(deliver(
                    format!("relay on #{}: {} left", connection.0, actor.nickname),
                    relay_event(
                        connection,
                        Origin::FromRelay,
                        RelayMessage::ParticipantLeft {
                            session: actor.session,
                        },
                    ),
                    next,
                ));
            }
        }
        if budgets.relay_meeting_ended > 0 {
            let mut next = arena.clone();
            next.budgets.relay_meeting_ended -= 1;
            next.meeting_ended_by_relay = true;
            out.push(deliver(
                format!("relay on #{}: meeting ended", connection.0),
                relay_event(
                    connection,
                    Origin::FromRelay,
                    RelayMessage::MeetingEnded {
                        message: HOST_ENDED_TEXT.into(),
                    },
                ),
                next,
            ));
        }
        for actor in cast.senders() {
            let ghost = arena
                .actors
                .get(&actor.session)
                .copied()
                .unwrap_or_default();
            if budgets.heartbeats > 0 {
                for (what, media) in [
                    (
                        "camera",
                        PeerMedia {
                            video: !ghost.media.video,
                            ..ghost.media
                        },
                    ),
                    (
                        "microphone",
                        PeerMedia {
                            audio: !ghost.media.audio,
                            ..ghost.media
                        },
                    ),
                ] {
                    let mut next = arena.clone();
                    next.budgets.heartbeats -= 1;
                    if let Some(entry) = next.actors.get_mut(&actor.session) {
                        entry.media = media;
                    }
                    let on = if what == "camera" {
                        media.video
                    } else {
                        media.audio
                    };
                    out.push(deliver(
                        format!(
                            "{} heartbeats on #{} with {what} {}",
                            actor.nickname,
                            connection.0,
                            if on { "on" } else { "off" }
                        ),
                        relay_event(
                            connection,
                            Origin::FromParticipant(actor.session),
                            RelayMessage::Heartbeat {
                                claimed_user: actor.user.clone(),
                                audio: media.audio,
                                video: media.video,
                                screen: media.screen,
                                speaking: false,
                            },
                        ),
                        next,
                    ));
                }
            }
            if budgets.share_flips > 0 {
                let media = PeerMedia {
                    screen: !ghost.media.screen,
                    ..ghost.media
                };
                let mut next = arena.clone();
                next.budgets.share_flips -= 1;
                if let Some(entry) = next.actors.get_mut(&actor.session) {
                    entry.media = media;
                }
                out.push(deliver(
                    format!(
                        "{} heartbeats on #{} with screen share {}",
                        actor.nickname,
                        connection.0,
                        if media.screen { "on" } else { "off" }
                    ),
                    relay_event(
                        connection,
                        Origin::FromParticipant(actor.session),
                        RelayMessage::Heartbeat {
                            claimed_user: actor.user.clone(),
                            audio: media.audio,
                            video: media.video,
                            screen: media.screen,
                            speaking: false,
                        },
                    ),
                    next,
                ));
            }
            if budgets.key_exchanges > 0 {
                let mut next = arena.clone();
                next.budgets.key_exchanges -= 1;
                out.push(deliver(
                    format!(
                        "{} sends a payload-encryption key on #{}",
                        actor.nickname, connection.0
                    ),
                    relay_event(
                        connection,
                        Origin::FromParticipant(actor.session),
                        RelayMessage::PayloadKeyExchange,
                    ),
                    next,
                ));
            }
            if budgets.unreadable_media > 0 && client.media_source() == Some(connection) {
                let mut next = arena.clone();
                next.budgets.unreadable_media -= 1;
                out.push(deliver(
                    format!("unreadable media seen from {}", actor.nickname),
                    Event::UnreadableMediaSeen {
                        session: actor.session,
                    },
                    next,
                ));
            }
            if budgets.media_seen > 0 && client.media_source() == Some(connection) {
                for kind in [MediaKind::Audio, MediaKind::Video, MediaKind::Screen] {
                    let mut next = arena.clone();
                    next.budgets.media_seen -= 1;
                    out.push(deliver(
                        format!("{kind:?} seen from {}", actor.nickname),
                        Event::MediaSeen {
                            session: actor.session,
                            kind,
                        },
                        next,
                    ));
                }
            }
        }
        if budgets.own_session_echoes > 0 {
            for session in &arena.assigned_sessions {
                let mut echoes: Vec<(String, Event)> = vec![
                    (
                        format!(
                            "relay on #{}: our session {} joined",
                            connection.0, session.0
                        ),
                        relay_event(
                            connection,
                            Origin::FromRelay,
                            RelayMessage::ParticipantJoined {
                                session: *session,
                                user_id: cast.me.clone(),
                                display_name: None,
                            },
                        ),
                    ),
                    (
                        format!("our session {} heartbeats on #{}", session.0, connection.0),
                        relay_event(
                            connection,
                            Origin::FromParticipant(*session),
                            RelayMessage::Heartbeat {
                                claimed_user: cast.me.clone(),
                                audio: true,
                                video: true,
                                screen: false,
                                speaking: true,
                            },
                        ),
                    ),
                ];
                if client.media_source() == Some(connection) {
                    echoes.push((
                        format!("Audio seen from our session {}", session.0),
                        Event::MediaSeen {
                            session: *session,
                            kind: MediaKind::Audio,
                        },
                    ));
                }
                for (label, event) in echoes {
                    let mut next = arena.clone();
                    next.budgets.own_session_echoes -= 1;
                    out.push(deliver(label, event, next));
                }
            }
        }
        if budgets.keyframe_requests > 0 {
            if let Some(asker) = cast.honest.first() {
                let mut next = arena.clone();
                next.budgets.keyframe_requests -= 1;
                out.push(deliver(
                    format!(
                        "{} asks us for a keyframe on #{}",
                        asker.nickname, connection.0
                    ),
                    relay_event(
                        connection,
                        Origin::FromParticipant(asker.session),
                        RelayMessage::KeyframeRequest {
                            target_user: cast.me.clone(),
                            stream: StreamKind::Camera,
                        },
                    ),
                    next,
                ));
            }
        }
    }
}

fn forger_choices<M: Model<Event = Event>>(
    arena: &Arena,
    cast: &Cast,
    client: &ClientState,
    out: &mut Vec<Choice<M, Arena>>,
) {
    let Some(forger) = cast.forger.as_ref() else {
        return;
    };
    if arena.budgets.forgeries == 0 {
        return;
    }
    let victim = cast.honest.first();
    for (connection, _) in arena.relay_links() {
        let from = Origin::FromParticipant(forger.session);
        let mut forged: Vec<(String, RelayMessage)> = vec![
            (
                "MEETING_ENDED".into(),
                RelayMessage::MeetingEnded {
                    message: HOST_ENDED_TEXT.into(),
                },
            ),
            (
                "a session rejection".into(),
                RelayMessage::SessionRejected {
                    message: SESSION_REJECTED_TEXT.into(),
                },
            ),
            (
                "SESSION_ASSIGNED for itself".into(),
                RelayMessage::SessionAssigned {
                    session: forger.session,
                },
            ),
            (
                "PARTICIPANT_JOINED binding itself to our user id".into(),
                RelayMessage::ParticipantJoined {
                    session: forger.session,
                    user_id: cast.me.clone(),
                    display_name: Some("Me".into()),
                },
            ),
            (
                "WAITING_ROOM_UPDATED".into(),
                RelayMessage::WaitingRoomUpdated,
            ),
            (
                "a heartbeat claiming our user id".into(),
                RelayMessage::Heartbeat {
                    claimed_user: cast.me.clone(),
                    audio: true,
                    video: true,
                    screen: false,
                    speaking: true,
                },
            ),
        ];
        if let Some(victim) = victim {
            forged.push((
                format!("PARTICIPANT_JOINED renaming {}", victim.nickname),
                RelayMessage::ParticipantJoined {
                    session: victim.session,
                    user_id: forger.user.clone(),
                    display_name: Some(format!("Real {}", victim.nickname)),
                },
            ));
            forged.push((
                format!("PARTICIPANT_LEFT for {}", victim.nickname),
                RelayMessage::ParticipantLeft {
                    session: victim.session,
                },
            ));
            forged.push((
                format!("a keyframe request for {}", victim.nickname),
                RelayMessage::KeyframeRequest {
                    target_user: victim.user.clone(),
                    stream: StreamKind::Camera,
                },
            ));
        }
        if client.session.is_some() {
            forged.push((
                "PARTICIPANT_JOINED for our own session".into(),
                RelayMessage::ParticipantJoined {
                    session: client.session.unwrap_or(SessionId(0)),
                    user_id: forger.user.clone(),
                    display_name: None,
                },
            ));
        }
        for (what, message) in forged {
            let mut next = arena.clone();
            next.budgets.forgeries -= 1;
            out.push(deliver(
                format!("{} forges {what} on #{}", forger.nickname, connection.0),
                relay_event(connection, from, message),
                next,
            ));
        }
    }
}

fn device_choices<M: Model<Event = Event>>(arena: &Arena, out: &mut Vec<Choice<M, Arena>>) {
    for device in [CaptureDevice::Microphone, CaptureDevice::Camera] {
        fn ghost(arena: &mut Arena, device: CaptureDevice) -> &mut GhostDevice {
            match device {
                CaptureDevice::Microphone => &mut arena.microphone,
                CaptureDevice::Camera => &mut arena.camera,
            }
        }
        let now = match device {
            CaptureDevice::Microphone => arena.microphone.clone(),
            CaptureDevice::Camera => arena.camera.clone(),
        };
        if let Some(start) = now.opening {
            let mut next = arena.clone();
            let it = ghost(&mut next, device);
            it.opening = None;
            it.capturing = Some(start);
            it.reports.push((start, CaptureReport::Started));
            out.push(Choice::env_only(format!("{device:?} starts"), next));
            if arena.budgets.capture_failures > 0 {
                let mut next = arena.clone();
                next.budgets.capture_failures -= 1;
                let it = ghost(&mut next, device);
                it.opening = None;
                it.reports.push((start, CaptureReport::Failed));
                out.push(Choice::env_only(format!("{device:?} fails to open"), next));
            }
        }
        if let Some(start) = now.capturing {
            if arena.budgets.capture_failures > 0 {
                let mut next = arena.clone();
                next.budgets.capture_failures -= 1;
                let it = ghost(&mut next, device);
                it.capturing = None;
                it.reports.push((start, CaptureReport::Stopped));
                out.push(Choice::env_only(
                    format!("{device:?} stops on its own"),
                    next,
                ));
            }
        }
        if let Some(&(start, report)) = now.reports.first() {
            let mut next = arena.clone();
            ghost(&mut next, device).deliver();
            out.push(deliver(
                format!("{device:?} reports {report:?} for start {start}"),
                Event::Capture {
                    device,
                    start,
                    report,
                },
                next,
            ));
        }
    }
    if arena.budgets.decoder_reports > 0 {
        for (session, stream) in &arena.decoders {
            for report in [
                DecoderReport::FirstFrame,
                DecoderReport::NeedKeyframe,
                DecoderReport::Failing,
                DecoderReport::Undecodable,
                DecoderReport::Vp8,
            ] {
                let mut next = arena.clone();
                next.budgets.decoder_reports -= 1;
                let key = (*session, *stream);
                match report {
                    DecoderReport::FirstFrame => {
                        next.waiting_keyframe.remove(&key);
                    }
                    DecoderReport::NeedKeyframe => {
                        next.waiting_keyframe.insert(key);
                        next.failures.remove(&key);
                    }
                    DecoderReport::Failing => {
                        next.waiting_keyframe.insert(key);
                        let count = next.failures.entry(key).or_insert(0);
                        *count = (*count + 1).min(KEYFRAME_BACKOFF_STEPS);
                    }
                    DecoderReport::Undecodable | DecoderReport::Vp8 => {
                        next.failures.remove(&key);
                        next.decoders.remove(&key);
                        next.waiting_keyframe.remove(&key);
                    }
                }
                out.push(deliver(
                    format!("{stream:?} decoder for s{} reports {report:?}", session.0),
                    Event::Decoder {
                        session: *session,
                        stream: *stream,
                        report,
                    },
                    next,
                ));
            }
        }
    }
}

fn periodic_budget(budgets: &mut Budgets, timer: TimerId) -> Option<&mut u8> {
    match timer {
        TimerId::RttProbe => Some(&mut budgets.rtt_probe_fires),
        TimerId::Heartbeat => Some(&mut budgets.heartbeat_fires),
        TimerId::Liveness => Some(&mut budgets.liveness_fires),
        TimerId::RelayWatchdog => Some(&mut budgets.watchdog_fires),
        TimerId::WaitingPoll => Some(&mut budgets.waiting_poll_fires),
        TimerId::TokenReuse => Some(&mut budgets.token_window_ends),
        TimerId::Backoff => Some(&mut budgets.backoff_fires),
        _ => None,
    }
}

fn timer_choices<M: Model<Event = Event>>(arena: &Arena, out: &mut Vec<Choice<M, Arena>>) {
    for (index, timer) in arena.timers.armed.iter().enumerate() {
        let mut next = arena.clone();
        if let Some(left) = periodic_budget(&mut next.budgets, timer.id) {
            if *left == 0 {
                continue;
            }
            *left -= 1;
        }
        next.timers.armed.remove(index);
        if timer.id == TimerId::TokenReuse {
            // The model stops reusing the held token now; it must never
            // present it again.
            if let Some(request) = next.usable_token {
                next.retire_token(request);
            }
        }
        out.push(deliver(
            format!("timer {:?}#{} fires", timer.id, timer.generation),
            Event::TimerFired {
                timer: timer.id,
                generation: timer.generation,
            },
            next,
        ));
    }
    if arena.budgets.late_fires > 0 {
        for (index, timer) in arena.late_timers.iter().enumerate() {
            let mut next = arena.clone();
            next.budgets.late_fires -= 1;
            next.late_timers.remove(index);
            if next.budgets.late_fires == 0 {
                next.late_timers.clear();
            }
            out.push(deliver(
                format!(
                    "late: cancelled timer {:?}#{} fires anyway",
                    timer.id, timer.generation
                ),
                Event::TimerFired {
                    timer: timer.id,
                    generation: timer.generation,
                },
                next,
            ));
        }
    }
}
