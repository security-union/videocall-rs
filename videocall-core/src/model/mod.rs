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

//! The client as one pure state machine: [`step`] takes the state and one
//! event and returns the next state and the effects to perform.
//!
//! `step` is split by concern: [`session`] (join, token, connections,
//! election, reconnect, leave), [`roster`], [`local_media`] and [`video`].
//! Each handler edits a [`Turn`]; at the end of every step two level rules
//! run ([`video::reconcile`] and the RTT probe timer) and the UI deltas are
//! computed by comparing the state before and after.

mod effect;
mod event;
mod hosting;
mod local_media;
mod roster;
mod session;
mod state;
mod video;

pub use effect::{ApiCall, Delivery, Effect, HostAction, Notice, Outbound, UiDelta};
pub use event::{
    AdmissionPoll, ApiAnswer, CaptureDevice, CaptureReport, DecoderReport, DeviceKind, Event,
    HostFacts, HostOutcome, JoinAnswer, MediaKind, MeetingPoll, Origin, ParticipantEntry, Refusal,
    RelayMessage, StreamKind, TokenOutcome, TransportChange, UiCommand, WaitingAnswer,
    WaitingEntry,
};
pub use state::{
    backoff_cap_ms, keyframe_cooldown_ms, next_backoff_ms, token_reuse_window_ms, Attempt,
    CallPhase, Candidate, Capture, ClientFields, ClientState, Config, Connection, ConnectionId,
    ConnectionPhase, Device, DeviceId, Durations, EndReason, HostRole, Hosting, Identity,
    KeyframeAsk, Limits, LocalMedia, MediaFlags, Peer, PeerMedia, PendingAction, Reelection,
    RelayIndex, RttSummary, SessionId, Speaker, TimerBook, TimerId, TransportKind, UserId,
    VideoSlot, VideoStream, BACKOFF_FIRST_MS, KEYFRAME_BACKOFF_STEPS, RTT_WINDOW, STREAMS,
};

use correcto_core::{Model, Step};
use serde::{Deserialize, Serialize};

/// Which version of `step` runs. `Fixed` ships; the others are deliberate
/// bugs the checker must catch, driven by the same function.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Variant {
    /// The shipped behaviour.
    Fixed,
    /// Buggy: ends the call on a MEETING_ENDED forwarded from a participant.
    HonoursParticipantMeetingEnded,
    /// Buggy: forgets to cancel the heartbeat timer when the elected connection is lost.
    KeepsHeartbeatOnLinkLoss,
    /// Buggy: acts on every timer fire, whatever its generation.
    IgnoresTimerGenerations,
    /// Buggy: leaves our user on another device out of the roster (keyed
    /// by user id where the browser keys by session).
    HidesOwnUserDevices,
    /// Buggy: treats only the current session as ours, so a sibling
    /// candidate's or an old elected session becomes a peer.
    ForgetsOwnSessions,
    /// Buggy: takes every capture report as news about the current start,
    /// so a late failure of an old start turns off the new one while it
    /// keeps capturing.
    IgnoresCaptureStartIds,
    /// Buggy: moves a running microphone or camera to a newly picked
    /// device under its old start id, so a late report from the old device
    /// reads as news about the new one.
    KeepsStartIdAcrossSwitch,
    /// Buggy: keeps decoding the share on stage after its sharer stopped
    /// sharing (checks only that the stage still names the peer).
    KeepsScreenDecoderAfterShareEnds,
    /// Buggy: every keyframe request names the camera, also when the
    /// screen share's decoder is the one waiting (the sender forces a
    /// camera keyframe and the share stays blank).
    AsksCameraForEveryKeyframe,
    /// Buggy: a decoder that reported a gap stays "waiting for a keyframe"
    /// when it decodes again, so a share on stage never shows (the stage
    /// shows only a decoding slot) while its pictures decode.
    StaysWaitingAfterPicture,
    /// Buggy: asks a stream whose keyframes keep failing for one every
    /// cooldown, never backing off (a 2 s request loop against a sender
    /// it cannot decode).
    IgnoresKeyframeBackoff,
    /// Buggy: sends a host action again while the same one is in flight
    /// (a second key press on the same row before the server answered).
    IssuesHostActionTwice,
    /// Buggy: drops a person from the waiting list as soon as the host
    /// presses admit or reject, before the server confirms.
    DropsWaiterOnClick,
    /// Buggy: ends the call when any one candidate fails fatally, though
    /// another may still work.
    EndsCallOnAnyFatalCandidate,
    /// Buggy: an election between candidates may elect one with no RTT
    /// sample.
    ElectsSilentCandidate,
    /// Buggy: keeps reusing a room token after a relay refused it as expired.
    KeepsRefusedToken,
    /// Buggy: an attempt in which a candidate opened starts the
    /// unreachable count again, elected or not, so a relay that opens but
    /// never answers a probe is retried forever.
    CountsOpenedAsReached,
    /// Buggy: reuses every room token for the configured window, however
    /// soon the token itself expires.
    IgnoresTokenLifetime,
    /// Buggy: a newly picked device that fails to open leaves the user
    /// off, though the one picked before was working.
    NoFallbackOnFailedSwitch,
    /// Buggy: turning a capturing device off forgets to stop it.
    ForgetsToStopCapture,
    /// Buggy: picking another device while one runs changes only the
    /// label; the old device keeps capturing.
    SwitchesOnlyTheLabel,
    /// Buggy: sends host calls without checking that we host.
    IgnoresHostRole,
    /// Buggy: takes an end-for-all that failed on the network for done,
    /// and ends the call as ended-for-all though the meeting goes on.
    EndsForAllOnFailure,
    /// Buggy: keeps the waiting list after host-ness is lost.
    KeepsWaitingListAfterHostLost,
    /// Buggy: elects as soon as a candidate has enough samples, before
    /// the election's deadline.
    ElectsBeforeDeadline,
    /// Buggy: leaves an election's losers open.
    KeepsLosersOpen,
    /// Buggy: marks a peer whose payload encryption it cannot read, but
    /// still picks decoders for it as for anyone shown (a decoder that can
    /// only fail, and keyframe requests the peer cannot answer usefully).
    DecodesUnreadablePeers,
}

/// The shipped client.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CallClient;

/// Buggy: honours MEETING_ENDED from a participant.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyParticipantMeetingEnded;

/// Buggy: keeps the heartbeat timer armed after link loss.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyHeartbeatAfterLinkLoss;

/// Buggy: ignores timer generations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyStaleTimers;

/// Buggy: hides our user's other devices.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyHidesOwnUserDevices;

/// Buggy: forgets the sessions we held besides the current one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyForgetsOwnSessions;

/// Buggy: ignores capture start ids.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyIgnoresCaptureStartIds;

/// Buggy: keeps the start id across a device switch.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyKeepsStartIdAcrossSwitch;

/// Buggy: keeps the screen decoder after the share ends.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyKeepsScreenDecoder;

/// Buggy: asks for camera keyframes when the share needs one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyAsksCameraForScreenKeyframes;

/// Buggy: stays waiting for a keyframe after the decoder decodes again.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyStaysWaitingAfterPicture;

/// Buggy: never backs off keyframe requests for a failing stream.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyIgnoresKeyframeBackoff;

/// Buggy: repeats a host action that is in flight.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyIssuesHostActionTwice;

/// Buggy: drops a waiting person before the server confirms.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyDropsWaiterOnClick;

/// Buggy: one fatal candidate ends the call.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyEndsCallOnAnyFatalCandidate;

/// Buggy: elects a candidate with no RTT sample.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyElectsSilentCandidate;

/// Buggy: reuses a refused room token.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyKeepsRefusedToken;

/// Buggy: a candidate that opens resets the unreachable count.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyCountsOpenedAsReached;

/// Buggy: reuses tokens past their own expiry.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyIgnoresTokenLifetime;

/// Buggy: no fallback when a picked device fails to open.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyNoFallbackOnFailedSwitch;

/// Buggy: turning a device off does not stop it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyForgetsToStopCapture;

/// Buggy: a device switch changes only the label.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggySwitchesOnlyTheLabel;

/// Buggy: host calls without host-ness.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyIgnoresHostRole;

/// Buggy: a failed end-for-all ends the call as ended-for-all.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyEndsForAllOnFailure;

/// Buggy: keeps the waiting list after host-ness is lost.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyKeepsWaitingListAfterHostLost;

/// Buggy: elects before the deadline.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyElectsBeforeDeadline;

/// Buggy: leaves losers open.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyKeepsLosersOpen;

/// Buggy: decodes peers whose payload encryption it cannot read.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BuggyDecodesUnreadablePeers;

macro_rules! client_model {
    ($model:ty, $variant:expr) => {
        impl Model for $model {
            type State = ClientState;
            type Event = Event;
            type Effect = Effect;

            fn step(state: &ClientState, event: &Event) -> Step<ClientState, Effect> {
                step($variant, state, event)
            }
        }
    };
}

client_model!(CallClient, Variant::Fixed);
client_model!(
    BuggyParticipantMeetingEnded,
    Variant::HonoursParticipantMeetingEnded
);
client_model!(
    BuggyHeartbeatAfterLinkLoss,
    Variant::KeepsHeartbeatOnLinkLoss
);
client_model!(BuggyStaleTimers, Variant::IgnoresTimerGenerations);
client_model!(BuggyHidesOwnUserDevices, Variant::HidesOwnUserDevices);
client_model!(BuggyForgetsOwnSessions, Variant::ForgetsOwnSessions);
client_model!(BuggyIgnoresCaptureStartIds, Variant::IgnoresCaptureStartIds);
client_model!(
    BuggyKeepsStartIdAcrossSwitch,
    Variant::KeepsStartIdAcrossSwitch
);
client_model!(
    BuggyKeepsScreenDecoder,
    Variant::KeepsScreenDecoderAfterShareEnds
);
client_model!(
    BuggyAsksCameraForScreenKeyframes,
    Variant::AsksCameraForEveryKeyframe
);
client_model!(
    BuggyStaysWaitingAfterPicture,
    Variant::StaysWaitingAfterPicture
);
client_model!(BuggyIssuesHostActionTwice, Variant::IssuesHostActionTwice);
client_model!(BuggyIgnoresKeyframeBackoff, Variant::IgnoresKeyframeBackoff);
client_model!(BuggyDropsWaiterOnClick, Variant::DropsWaiterOnClick);
client_model!(
    BuggyEndsCallOnAnyFatalCandidate,
    Variant::EndsCallOnAnyFatalCandidate
);
client_model!(BuggyElectsSilentCandidate, Variant::ElectsSilentCandidate);
client_model!(BuggyKeepsRefusedToken, Variant::KeepsRefusedToken);
client_model!(BuggyCountsOpenedAsReached, Variant::CountsOpenedAsReached);
client_model!(BuggyIgnoresTokenLifetime, Variant::IgnoresTokenLifetime);
client_model!(
    BuggyNoFallbackOnFailedSwitch,
    Variant::NoFallbackOnFailedSwitch
);
client_model!(BuggyForgetsToStopCapture, Variant::ForgetsToStopCapture);
client_model!(BuggySwitchesOnlyTheLabel, Variant::SwitchesOnlyTheLabel);
client_model!(BuggyIgnoresHostRole, Variant::IgnoresHostRole);
client_model!(BuggyEndsForAllOnFailure, Variant::EndsForAllOnFailure);
client_model!(
    BuggyKeepsWaitingListAfterHostLost,
    Variant::KeepsWaitingListAfterHostLost
);
client_model!(BuggyElectsBeforeDeadline, Variant::ElectsBeforeDeadline);
client_model!(BuggyKeepsLosersOpen, Variant::KeepsLosersOpen);
client_model!(BuggyDecodesUnreadablePeers, Variant::DecodesUnreadablePeers);

/// One step in progress: the next state as it is being built and the effects so far.
pub(crate) struct Turn {
    pub(crate) variant: Variant,
    pub(crate) state: ClientState,
    pub(crate) effects: Vec<Effect>,
}

impl Turn {
    fn new(variant: Variant, state: &ClientState) -> Self {
        Turn {
            variant,
            state: state.clone(),
            effects: Vec::new(),
        }
    }

    pub(crate) fn emit(&mut self, effect: Effect) {
        self.effects.push(effect);
    }

    /// Arms `timer` with a fresh generation, replacing any armed one.
    pub(crate) fn arm(&mut self, timer: TimerId, duration_ms: u32) {
        self.arm_with(timer, duration_ms);
    }

    fn arm_with(&mut self, timer: TimerId, duration_ms: u32) {
        let generation = self.state.timers.last_generation.wrapping_add(1);
        self.state.timers.last_generation = generation;
        self.state.timers.armed.insert(timer, generation);
        self.emit(Effect::ArmTimer {
            timer,
            generation,
            duration_ms,
        });
    }

    /// Cancels `timer` if it is armed.
    pub(crate) fn cancel(&mut self, timer: TimerId) {
        if self.state.timers.armed.remove(&timer).is_some() {
            self.emit(Effect::CancelTimer { timer });
        }
    }

    pub(crate) fn send(&mut self, connection: ConnectionId, packet: Outbound, delivery: Delivery) {
        self.emit(Effect::Send {
            connection,
            packet,
            delivery,
        });
    }

    pub(crate) fn notice(&mut self, notice: Notice) {
        self.emit(Effect::Ui(UiDelta::Notice(notice)));
    }

    /// Ends level rules and appends the UI deltas.
    fn finish(mut self, before: &ClientState) -> Step<ClientState, Effect> {
        if !self.state.phase.is_finishing() {
            video::reconcile(&mut self);
            session::settle_probe_timer(&mut self);
        }
        ui_deltas(before, &self.state, &mut self.effects);
        Step::new(self.state, self.effects)
    }
}

/// The client's transition function. Pure: same state and event, same answer.
pub fn step(variant: Variant, state: &ClientState, event: &Event) -> Step<ClientState, Effect> {
    if matches!(state.phase, CallPhase::Ended { .. }) {
        return Step::ignore(state);
    }
    let mut turn = Turn::new(variant, state);
    match event {
        Event::Ui(command) => match command {
            UiCommand::Join => session::on_join(&mut turn),
            UiCommand::Leave => session::leave(&mut turn, EndReason::Left),
            UiCommand::SetMicrophone(on) => {
                local_media::set(&mut turn, CaptureDevice::Microphone, *on)
            }
            UiCommand::SetCamera(on) => local_media::set(&mut turn, CaptureDevice::Camera, *on),
            UiCommand::SetVisible(sessions) => video::set_visible(&mut turn, sessions),
            UiCommand::SetStage(session) => video::set_stage(&mut turn, *session),
            UiCommand::SelectDevice { kind, id } => local_media::select(&mut turn, *kind, id),
            UiCommand::Host(action) => hosting::on_command(&mut turn, action),
        },
        Event::MeetingApi(answer) => match answer {
            ApiAnswer::Join(answer) => session::on_join_answer(&mut turn, answer),
            ApiAnswer::MeetingPolled(poll) => session::on_meeting_polled(&mut turn, poll),
            ApiAnswer::AdmissionPolled(poll) => session::on_admission_polled(&mut turn, poll),
            ApiAnswer::Token { request, outcome } => {
                session::on_token(&mut turn, *request, *outcome)
            }
            ApiAnswer::Participants(entries) => roster::on_participants(&mut turn, entries),
            ApiAnswer::ParticipantsFailed => roster::on_participants(&mut turn, &[]),
            ApiAnswer::Left => session::on_left(&mut turn),
            ApiAnswer::Waiting(answer) => hosting::on_waiting(&mut turn, answer),
            ApiAnswer::Host { action, outcome } => hosting::on_answer(&mut turn, action, outcome),
        },
        Event::Transport { connection, change } => {
            session::on_transport(&mut turn, *connection, *change)
        }
        Event::RttSample { connection, rtt_ms } => {
            session::on_rtt_sample(&mut turn, *connection, *rtt_ms)
        }
        Event::Relay {
            connection,
            origin,
            message,
        } => on_relay(&mut turn, *connection, *origin, message),
        Event::MediaSeen { session, kind } => roster::on_media_seen(&mut turn, *session, *kind),
        Event::UnreadableMediaSeen { session } => {
            roster::on_unreadable_media_seen(&mut turn, *session)
        }
        Event::Decoder {
            session,
            stream,
            report,
        } => video::on_decoder(&mut turn, *session, *stream, *report),
        Event::Capture {
            device,
            start,
            report,
        } => local_media::on_capture(&mut turn, *device, *start, *report),
        Event::Speaker { switch, ok } => local_media::on_speaker(&mut turn, *switch, *ok),
        Event::SpeakerLost => local_media::on_speaker_lost(&mut turn),
        Event::BackoffDrawn { permille } => session::on_backoff_drawn(&mut turn, *permille),
        Event::TimerFired { timer, generation } => {
            let live = turn.state.timers.is_live(*timer, *generation);
            let honoured = live || variant == Variant::IgnoresTimerGenerations;
            if !honoured {
                return Step::ignore(state);
            }
            turn.state.timers.armed.remove(timer);
            on_timer(&mut turn, *timer);
        }
    }
    turn.finish(state)
}

fn on_timer(turn: &mut Turn, timer: TimerId) {
    match timer {
        TimerId::JoinPoll => session::on_join_poll(turn),
        TimerId::Backoff => session::on_backoff(turn),
        TimerId::Election => session::on_election_deadline(turn),
        TimerId::RttProbe => session::on_rtt_probe(turn),
        TimerId::Heartbeat => local_media::on_heartbeat_timer(turn),
        TimerId::Liveness => roster::on_liveness(turn),
        TimerId::KeyframeRequest(session, stream) => {
            video::on_keyframe_request_timer(turn, session, stream)
        }
        TimerId::KeyframeCooldown => local_media::on_keyframe_cooldown(turn),
        TimerId::LeaveTimeout => session::on_left(turn),
        TimerId::RelayWatchdog => session::on_relay_silent(turn),
        TimerId::WaitingPoll => hosting::on_waiting_poll(turn),
        TimerId::TokenReuse => session::on_token_reuse_over(turn),
    }
}

fn on_relay(turn: &mut Turn, connection: ConnectionId, origin: Origin, message: &RelayMessage) {
    if let RelayMessage::SessionAssigned { session } = message {
        session::on_session_assigned(turn, connection, *session);
        return;
    }
    if !session::accepts_control_from(&turn.state, connection) {
        return;
    }
    match (origin, message) {
        (_, RelayMessage::SessionAssigned { .. }) | (_, RelayMessage::MeetingStarted) => {}
        (Origin::FromRelay, RelayMessage::MeetingEnded { message }) => {
            session::ended_by_relay(turn, EndReason::MeetingEnded, message)
        }
        (Origin::FromRelay, RelayMessage::SessionRejected { message }) => {
            session::ended_by_relay(turn, EndReason::SessionRejected, message)
        }
        (Origin::FromParticipant(_), RelayMessage::MeetingEnded { message }) => {
            if turn.variant == Variant::HonoursParticipantMeetingEnded {
                session::ended_by_relay(turn, EndReason::MeetingEnded, message);
            }
        }
        (Origin::FromParticipant(_), RelayMessage::SessionRejected { .. }) => {}
        (
            Origin::FromRelay,
            RelayMessage::ParticipantJoined {
                session,
                user_id,
                display_name,
            },
        ) => roster::on_participant_joined(turn, *session, user_id, display_name.as_deref()),
        (Origin::FromRelay, RelayMessage::ParticipantLeft { session }) => {
            roster::on_participant_left(turn, *session)
        }
        // Meeting events forwarded from a participant are forgeries.
        (Origin::FromParticipant(_), RelayMessage::ParticipantJoined { .. })
        | (Origin::FromParticipant(_), RelayMessage::ParticipantLeft { .. }) => {}
        (
            _,
            RelayMessage::KeyframeRequest {
                target_user,
                stream,
            },
        ) => local_media::on_keyframe_request(turn, target_user, *stream),
        (
            Origin::FromParticipant(sender),
            RelayMessage::Heartbeat {
                audio,
                video,
                screen,
                speaking,
                ..
            },
        ) => roster::on_heartbeat(
            turn,
            sender,
            PeerMedia {
                audio: *audio,
                video: *video,
                screen: *screen,
            },
            *speaking,
        ),
        (Origin::FromRelay, RelayMessage::Heartbeat { .. }) => {}
        (Origin::FromParticipant(sender), RelayMessage::PayloadKeyExchange) => {
            roster::on_key_exchange(turn, sender)
        }
        // Session 0 is the relay's own stamp, never a participant's key.
        (Origin::FromRelay, RelayMessage::PayloadKeyExchange) => {}
        (Origin::FromRelay, RelayMessage::WaitingRoomUpdated) => hosting::on_pushed(turn),
        // Only the relay announces the waiting room; a forwarded one is a
        // forgery and lists nothing.
        (Origin::FromParticipant(_), RelayMessage::WaitingRoomUpdated) => {}
    }
}

/// What the UI shows of a peer; a change here is a `PeerChanged`.
type PeerLook<'a> = (
    &'a Identity,
    PeerMedia,
    bool,
    bool,
    VideoSlot,
    VideoSlot,
    bool,
);

fn peer_view(peer: &Peer) -> PeerLook<'_> {
    (
        &peer.identity,
        peer.media,
        peer.speaking,
        peer.is_stale(),
        peer.camera.slot,
        peer.screen.slot,
        peer.unreadable,
    )
}

/// What the UI shows of host-ness and the waiting room changed: everything
/// but the list's bookkeeping (in flight, coalesced, failures).
fn hosting_changed(before: &ClientState, after: &ClientState) -> bool {
    let (a, b) = (&before.hosting, &after.hosting);
    a.host_user != b.host_user
        || a.role != b.role
        || a.waiting_room != b.waiting_room
        || a.waiting != b.waiting
        || a.waiting_total != b.waiting_total
        || a.pending != b.pending
        || a.admit_all_pending != b.admit_all_pending
        || a.end_pending != b.end_pending
        || a.toggle_pending != b.toggle_pending
}

fn ui_deltas(before: &ClientState, after: &ClientState, effects: &mut Vec<Effect>) {
    if before.phase != after.phase {
        effects.push(Effect::Ui(UiDelta::Phase));
    }
    let local_view = |state: &ClientState| {
        (
            state.local.microphone.clone(),
            state.local.camera.clone(),
            state.local.speaker.clone(),
        )
    };
    if local_view(before) != local_view(after) {
        effects.push(Effect::Ui(UiDelta::Local));
    }
    if hosting_changed(before, after) {
        effects.push(Effect::Ui(UiDelta::Hosting));
    }
    for (session, peer) in &after.roster {
        match before.roster.get(session) {
            None => effects.push(Effect::Ui(UiDelta::PeerAdded(*session))),
            Some(old) if peer_view(old) != peer_view(peer) => {
                effects.push(Effect::Ui(UiDelta::PeerChanged(*session)))
            }
            Some(_) => {}
        }
    }
    for session in before.roster.keys() {
        if !after.roster.contains_key(session) {
            effects.push(Effect::Ui(UiDelta::PeerRemoved(*session)));
        }
    }
}
