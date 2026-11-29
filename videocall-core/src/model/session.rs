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

//! Join, room tokens, connections, election, re-election, reconnect and leave.

use super::effect::{ApiCall, Delivery, Effect, Notice, Outbound};
use super::event::{
    AdmissionPoll, HostFacts, JoinAnswer, MeetingPoll, TokenOutcome, TransportChange,
};
use super::state::{
    next_backoff_ms, token_reuse_window_ms, Attempt, CallPhase, Candidate, Capture, ConnectionId,
    ConnectionPhase, EndReason, SessionId, TimerId, UserId, VideoSlot, BACKOFF_FIRST_MS, STREAMS,
};
use super::state::{ClientState, Connection, RttSummary};
use super::{local_media, Turn, Variant};

// ---------------------------------------------------------------------------
// Join

pub(super) fn on_join(turn: &mut Turn) {
    if turn.state.phase != CallPhase::Idle {
        return;
    }
    turn.state.phase = CallPhase::Joining;
    call_join_api(turn, ApiCall::Join);
}

fn call_join_api(turn: &mut Turn, call: ApiCall) {
    turn.state.join_call_in_flight = true;
    turn.emit(Effect::MeetingApi(call));
}

fn waiting_for_join_answer(state: &ClientState) -> bool {
    state.join_call_in_flight
        && matches!(
            state.phase,
            CallPhase::Joining | CallPhase::WaitingForMeeting | CallPhase::WaitingForHost
        )
}

fn poll_later(turn: &mut Turn) {
    let period = turn.state.config.durations.join_poll_ms;
    turn.arm(TimerId::JoinPoll, period);
}

pub(super) fn on_join_answer(turn: &mut Turn, answer: &JoinAnswer) {
    if !waiting_for_join_answer(&turn.state) || turn.state.phase != CallPhase::Joining {
        return;
    }
    turn.state.join_call_in_flight = false;
    match answer {
        JoinAnswer::Admitted { user_id, host } => admitted(turn, user_id, host),
        JoinAnswer::WaitingForMeeting => {
            turn.state.phase = CallPhase::WaitingForMeeting;
            poll_later(turn);
        }
        JoinAnswer::WaitingForHost => {
            turn.state.phase = CallPhase::WaitingForHost;
            poll_later(turn);
        }
        JoinAnswer::Transient => poll_later(turn),
        JoinAnswer::Rejected => leave(turn, EndReason::Rejected),
        JoinAnswer::NotFound => leave(turn, EndReason::MeetingNotFound),
        JoinAnswer::MeetingNotActive => leave(turn, EndReason::MeetingNotActive),
        JoinAnswer::Fatal => leave(turn, EndReason::JoinFailed),
    }
}

pub(super) fn on_meeting_polled(turn: &mut Turn, poll: &MeetingPoll) {
    if !waiting_for_join_answer(&turn.state) || turn.state.phase != CallPhase::WaitingForMeeting {
        return;
    }
    turn.state.join_call_in_flight = false;
    match poll {
        MeetingPoll::Active => {
            // Started: join again, to enter it or its waiting room.
            turn.state.phase = CallPhase::Joining;
            call_join_api(turn, ApiCall::Join);
        }
        MeetingPoll::NotStarted | MeetingPoll::Transient => poll_later(turn),
        MeetingPoll::Ended => leave(turn, EndReason::MeetingNotActive),
        MeetingPoll::Fatal => leave(turn, EndReason::JoinFailed),
    }
}

pub(super) fn on_admission_polled(turn: &mut Turn, poll: &AdmissionPoll) {
    if !waiting_for_join_answer(&turn.state) || turn.state.phase != CallPhase::WaitingForHost {
        return;
    }
    turn.state.join_call_in_flight = false;
    match poll {
        AdmissionPoll::Admitted { user_id, host } => admitted(turn, user_id, host),
        AdmissionPoll::Waiting | AdmissionPoll::Transient => poll_later(turn),
        AdmissionPoll::Rejected => leave(turn, EndReason::Rejected),
        AdmissionPoll::Fatal => leave(turn, EndReason::JoinFailed),
    }
}

pub(super) fn on_join_poll(turn: &mut Turn) {
    let call = match turn.state.phase {
        CallPhase::Joining => ApiCall::Join,
        CallPhase::WaitingForMeeting => ApiCall::PollMeeting,
        CallPhase::WaitingForHost => ApiCall::PollAdmission,
        _ => return,
    };
    if turn.state.join_call_in_flight {
        return;
    }
    call_join_api(turn, call);
}

fn admitted(turn: &mut Turn, user_id: &UserId, host: &HostFacts) {
    turn.state.own_user = Some(user_id.clone());
    turn.state.phase = CallPhase::Connecting;
    // Capture waits for identity: the capture pipeline stamps every packet
    // with our user id.
    local_media::start_wanted(turn);
    start_attempt(turn);
    super::hosting::admitted(turn, host);
}

// ---------------------------------------------------------------------------
// Tokens and connection attempts

/// Starts a connection attempt: with the held room token when there is
/// one (the browser reuses its token across attempts), else with a new one.
fn start_attempt(turn: &mut Turn) {
    match turn.state.held_token {
        Some(request) => open_candidates(turn, request),
        None => request_token(turn),
    }
}

fn request_token(turn: &mut Turn) {
    let request = turn.state.last_token_request.wrapping_add(1);
    turn.state.last_token_request = request;
    turn.state.attempt = Attempt::AwaitingToken { request };
    turn.emit(Effect::MeetingApi(ApiCall::FetchToken { request }));
}

pub(super) fn on_token(turn: &mut Turn, request: u32, outcome: TokenOutcome) {
    if !turn.state.phase.is_in_call() || request != turn.state.last_token_request {
        return;
    }
    let awaited = turn.state.attempt == (Attempt::AwaitingToken { request });
    match outcome {
        TokenOutcome::Ok { lifetime_ms } => {
            // Held even when the attempt that asked moved on (the link was
            // lost meanwhile): the next attempt needs no meeting-api call.
            hold_token(turn, request, lifetime_ms);
            if awaited {
                open_candidates(turn, request);
            }
        }
        TokenOutcome::Transient if awaited => attempt_failed(turn),
        TokenOutcome::Fatal if awaited => leave(turn, EndReason::TokenRefused),
        TokenOutcome::Transient | TokenOutcome::Fatal => {}
    }
}

/// Holds `request`'s token for later attempts, for as long as the token
/// itself allows (see [`token_reuse_window_ms`]).
fn hold_token(turn: &mut Turn, request: u32, lifetime_ms: Option<u32>) {
    turn.state.held_token = Some(request);
    let longest = turn.state.config.durations.token_reuse_ms;
    let window = if turn.variant == Variant::IgnoresTokenLifetime {
        longest
    } else {
        token_reuse_window_ms(longest, lifetime_ms)
    };
    turn.arm(TimerId::TokenReuse, window);
}

fn drop_token(turn: &mut Turn) {
    turn.state.held_token = None;
    turn.cancel(TimerId::TokenReuse);
}

/// The held token is too old to reuse; the next attempt fetches one.
pub(super) fn on_token_reuse_over(turn: &mut Turn) {
    turn.state.held_token = None;
}

/// The candidates of this attempt: every configured one that has not
/// failed fatally.
fn live_candidates(state: &ClientState) -> Vec<Candidate> {
    state.live_candidates().collect()
}

fn open_candidates(turn: &mut Turn, token_request: u32) {
    let candidates = live_candidates(&turn.state);
    if candidates.is_empty() {
        leave(turn, EndReason::ConnectFailed);
        return;
    }
    for candidate in candidates {
        let connection = ConnectionId(turn.state.next_connection);
        turn.state.next_connection = turn.state.next_connection.wrapping_add(1);
        turn.state.connections.insert(
            connection,
            Connection {
                relay: candidate.relay,
                transport: candidate.transport,
                phase: ConnectionPhase::Connecting,
                activated: false,
                awaiting_session: false,
                session: None,
                rtt: RttSummary::default(),
            },
        );
        turn.emit(Effect::OpenConnection {
            connection,
            relay: candidate.relay,
            transport: candidate.transport,
            token_request,
        });
    }
    turn.state.attempt = Attempt::Electing;
    turn.state.election_extensions = 0;
    let deadline = turn.state.config.durations.election_ms;
    turn.arm(TimerId::Election, deadline);
}

/// Closes every connection except the elected one.
fn close_candidates(turn: &mut Turn) {
    let first_election = turn.state.phase != CallPhase::Connected
        && turn.state.elected.is_some()
        && turn.state.attempt == Attempt::Electing;
    if turn.variant == Variant::KeepsLosersOpen && first_election {
        // Buggy: the first election's losers stay open.
        return;
    }
    let candidates: Vec<ConnectionId> = turn
        .state
        .connections
        .keys()
        .copied()
        .filter(|id| Some(*id) != turn.state.elected)
        .collect();
    for connection in candidates {
        close_connection(turn, connection);
    }
}

fn close_connection(turn: &mut Turn, connection: ConnectionId) {
    if turn.state.connections.remove(&connection).is_some() {
        turn.emit(Effect::CloseConnection { connection });
    }
}

/// The attempt in progress produced no connection.
fn attempt_failed(turn: &mut Turn) {
    turn.cancel(TimerId::Election);
    close_candidates(turn);
    if turn.state.phase == CallPhase::Connected {
        // A re-election found nothing; the elected connection carries on.
        turn.state.attempt = Attempt::Idle;
        turn.notice(Notice::ReelectionAbandoned);
        return;
    }
    // Only an election (`elect`) starts the count again: a candidate that
    // opened but never answered a probe reached nothing.
    turn.state.unreachable_attempts = turn.state.unreachable_attempts.saturating_add(1);
    let limit = turn.state.config.limits.max_unreachable_attempts.max(1);
    if turn.state.unreachable_attempts >= limit {
        leave(turn, EndReason::RelayUnreachable);
        return;
    }
    schedule_backoff(turn);
    turn.notice(Notice::AttemptFailed);
}

/// The wait before the next attempt: 500 ms first, then the browser's
/// doubling with a drawn jitter.
fn schedule_backoff(turn: &mut Turn) {
    let failed = turn.state.backoff_attempt;
    turn.state.backoff_attempt = failed.saturating_add(1);
    if failed == 0 {
        wait_before_next_attempt(turn, BACKOFF_FIRST_MS);
    } else {
        turn.state.attempt = Attempt::AwaitingDraw;
        turn.emit(Effect::DrawBackoff);
    }
}

fn wait_before_next_attempt(turn: &mut Turn, delay_ms: u32) {
    turn.state.backoff_delay_ms = delay_ms;
    turn.state.attempt = Attempt::Backoff;
    turn.arm(TimerId::Backoff, delay_ms);
}

pub(super) fn on_backoff_drawn(turn: &mut Turn, permille: u16) {
    if turn.state.attempt != Attempt::AwaitingDraw || !turn.state.phase.is_in_call() {
        return;
    }
    let failed = turn.state.backoff_attempt.saturating_sub(1);
    let delay = next_backoff_ms(turn.state.backoff_delay_ms, failed, permille);
    wait_before_next_attempt(turn, delay);
}

pub(super) fn on_backoff(turn: &mut Turn) {
    if turn.state.attempt != Attempt::Backoff || !turn.state.phase.is_in_call() {
        return;
    }
    start_attempt(turn);
}

// ---------------------------------------------------------------------------
// Transport and election

pub(super) fn on_transport(turn: &mut Turn, connection: ConnectionId, change: TransportChange) {
    let Some(known) = turn.state.connections.get(&connection).copied() else {
        return;
    };
    match change {
        TransportChange::Opened => {
            if known.phase != ConnectionPhase::Connecting {
                return;
            }
            if let Some(entry) = turn.state.connections.get_mut(&connection) {
                entry.phase = ConnectionPhase::Probing;
                entry.awaiting_session = true;
            }
            if turn.variant == Variant::CountsOpenedAsReached {
                // Buggy: opening counts as reaching the relay.
                turn.state.unreachable_attempts = 0;
            }
            try_complete_election(turn, false);
        }
        TransportChange::Failed { fatal: true } => {
            turn.state.connections.remove(&connection);
            if turn.variant == Variant::EndsCallOnAnyFatalCandidate {
                leave(turn, EndReason::ConnectFailed);
                return;
            }
            // Retrying this candidate cannot help; the others still may.
            let candidate = known.candidate();
            if !turn.state.ruled_out.contains(&candidate) {
                turn.state.ruled_out.push(candidate);
            }
            if live_candidates(&turn.state).is_empty() {
                leave(turn, EndReason::ConnectFailed);
                return;
            }
            connection_gone(turn, connection);
        }
        TransportChange::TokenExpired => {
            turn.state.connections.remove(&connection);
            if turn.variant != Variant::KeepsRefusedToken {
                drop_token(turn);
            }
            connection_gone(turn, connection);
        }
        TransportChange::Closed | TransportChange::Failed { fatal: false } => {
            turn.state.connections.remove(&connection);
            connection_gone(turn, connection);
        }
    }
}

/// `connection` is no longer there (already removed).
fn connection_gone(turn: &mut Turn, connection: ConnectionId) {
    if turn.state.elected == Some(connection) {
        lose_elected(turn);
    } else {
        try_complete_election(turn, false);
    }
}

pub(super) fn on_rtt_sample(turn: &mut Turn, connection: ConnectionId, rtt_ms: u32) {
    let Some(entry) = turn.state.connections.get_mut(&connection) else {
        return;
    };
    if entry.phase == ConnectionPhase::Connecting {
        return;
    }
    entry.rtt.record(rtt_ms);
    let average = entry.rtt.average_ms;
    let samples = entry.rtt.samples;
    if turn.state.elected == Some(connection) {
        arm_watchdog(turn);
        watch_elected_rtt(turn, average);
    } else if turn.variant == Variant::ElectsBeforeDeadline
        && samples >= turn.state.config.reelection.min_samples
    {
        // Buggy: decides as soon as one candidate has its samples.
        try_complete_election(turn, true);
    }
}

/// Re-election: the elected connection's window average stayed degraded
/// for `consecutive_samples` samples in a row (the browser checks once a
/// second, which is the post-election probe rate).
fn watch_elected_rtt(turn: &mut Turn, average_ms: u32) {
    if turn.state.phase != CallPhase::Connected || turn.state.attempt != Attempt::Idle {
        return;
    }
    let policy = turn.state.config.reelection;
    let Some(baseline) = turn.state.baseline_rtt_ms else {
        turn.state.baseline_rtt_ms = Some(average_ms);
        return;
    };
    let threshold = (u64::from(baseline) * u64::from(policy.multiplier_percent) / 100)
        .max(u64::from(policy.floor_ms));
    if u64::from(average_ms) <= threshold {
        turn.state.degraded_samples = 0;
        return;
    }
    turn.state.degraded_samples = turn.state.degraded_samples.saturating_add(1);
    if turn.state.degraded_samples < policy.consecutive_samples {
        return;
    }
    turn.state.degraded_samples = 0;
    if turn.state.live_relay_count() <= 1 {
        // Every candidate left is this relay: adapt instead of reconnecting to it.
        turn.state.baseline_rtt_ms = Some(average_ms);
        return;
    }
    start_attempt(turn);
}

/// Decides the election when it is due. One live candidate (configured
/// alone, or the last not ruled out): elected when it opens, as nothing is
/// compared. Several: only at the deadline, like the
/// browser, after at most `max_election_extensions` extensions while no
/// candidate has `min_samples` samples. Every candidate gone fails the
/// attempt at once.
fn try_complete_election(turn: &mut Turn, deadline: bool) {
    if turn.state.attempt != Attempt::Electing {
        return;
    }
    let elected = turn.state.elected;
    let candidates: Vec<(ConnectionId, Connection)> = turn
        .state
        .connections
        .iter()
        .filter(|(id, _)| Some(**id) != elected)
        .map(|(id, connection)| (*id, *connection))
        .collect();
    if candidates.is_empty() {
        attempt_failed(turn);
        return;
    }
    let probing = || {
        candidates
            .iter()
            .filter(|(_, connection)| connection.phase == ConnectionPhase::Probing)
    };
    if turn.state.live_candidates().count() == 1 {
        if let Some((winner, _)) = probing().next() {
            elect(turn, *winner);
            return;
        }
    }
    if !deadline {
        return;
    }
    let min_samples = turn.state.config.reelection.min_samples;
    let enough = probing().any(|(_, connection)| connection.rtt.samples >= min_samples);
    let policy = turn.state.config.reelection;
    if !enough && turn.state.election_extensions < policy.max_election_extensions {
        turn.state.election_extensions += 1;
        let extension = turn.state.config.durations.election_extension_ms;
        turn.arm(TimerId::Election, extension);
        return;
    }
    let silent_may_win = turn.variant == Variant::ElectsSilentCandidate;
    let best = probing()
        .filter_map(|(id, connection)| {
            let rank = connection
                .election_rank(min_samples)
                .or_else(|| silent_may_win.then_some((2, 0, 0)))?;
            Some((rank, *id))
        })
        .min()
        .map(|(_, id)| id);
    match best {
        Some(winner) => elect(turn, winner),
        None => attempt_failed(turn),
    }
}

pub(super) fn on_election_deadline(turn: &mut Turn) {
    try_complete_election(turn, true);
}

/// The elected connection answered: the relay is alive for another
/// `relay_silence_ms`. Armed only after an echo, so a path that drops
/// datagrams (no echo ever) is not reconnected in a loop.
fn arm_watchdog(turn: &mut Turn) {
    let silence = turn.state.config.durations.relay_silence_ms;
    turn.arm(TimerId::RelayWatchdog, silence);
}

/// No echo for `relay_silence_ms`: the relay keeps the connection open but
/// is gone. Handled exactly as losing the connection; `lose_elected` closes
/// it with the rest.
pub(super) fn on_relay_silent(turn: &mut Turn) {
    if turn.state.elected.is_some() {
        lose_elected(turn);
    }
}

fn elect(turn: &mut Turn, winner: ConnectionId) {
    turn.cancel(TimerId::Election);
    // From here the winner is elected. Closing every other connection closes
    // the losers and, on a re-election, the old connection that carried the
    // call until this step.
    turn.state.elected = Some(winner);
    close_candidates(turn);
    let reconnected = turn.state.phase == CallPhase::Reconnecting;
    let Some(connection) = turn.state.connections.get_mut(&winner) else {
        return;
    };
    connection.phase = ConnectionPhase::Open;
    connection.activated = true;
    let session = connection.session;
    let rtt = connection.rtt;
    turn.send(winner, Outbound::Connection, Delivery::Reliable);
    let flags = turn.state.local.flags();
    turn.send(
        winner,
        Outbound::Heartbeat {
            audio: flags.audio,
            video: flags.video,
        },
        Delivery::Reliable,
    );
    turn.state.heartbeat_sent = Some(flags);
    turn.emit(Effect::RouteMedia {
        connection: Some(winner),
    });
    turn.emit(Effect::AcceptMedia {
        connection: Some(winner),
    });
    if turn.state.local.camera.capture == Capture::On {
        // Viewers on the new path recover without asking.
        turn.emit(Effect::ForceKeyframe);
    }
    if rtt.samples > 0 {
        arm_watchdog(turn);
    } else {
        turn.cancel(TimerId::RelayWatchdog);
    }
    set_session(turn, session);
    turn.state.baseline_rtt_ms = (rtt.samples > 0).then_some(rtt.average_ms);
    turn.state.degraded_samples = 0;
    turn.state.attempt = Attempt::Idle;
    turn.state.backoff_attempt = 0;
    turn.state.unreachable_attempts = 0;
    turn.state.phase = CallPhase::Connected;
    let heartbeat = turn.state.config.durations.heartbeat_ms;
    turn.arm(TimerId::Heartbeat, heartbeat);
    if !turn.state.timers.is_armed(TimerId::Liveness) {
        let window = turn.state.config.durations.liveness_window_ms;
        turn.arm(TimerId::Liveness, window);
    }
    if reconnected {
        // A waiting-room push may have been lost with the link.
        super::hosting::list_now(turn);
        // Audio and frames buffered before the loss are stale.
        let peers: Vec<SessionId> = turn.state.roster.keys().copied().collect();
        for session in peers {
            if turn.state.voiced(session) {
                turn.emit(Effect::FlushVoice { session });
            }
            for stream in STREAMS {
                let Some(peer) = turn.state.roster.get_mut(&session) else {
                    continue;
                };
                let video = peer.stream_mut(stream);
                if video.slot.is_running() {
                    video.slot = VideoSlot::Wanted;
                    video.backoff = 0;
                    turn.emit(Effect::FlushVideoDecoder { session, stream });
                }
            }
        }
    }
}

/// Our session is the elected connection's. A roster entry under it was us.
fn set_session(turn: &mut Turn, session: Option<SessionId>) {
    turn.state.session = session;
    if let Some(session) = session {
        super::roster::forget_peer(turn, session);
    }
}

fn lose_elected(turn: &mut Turn) {
    turn.state.elected = None;
    turn.state.session = None;
    turn.emit(Effect::RouteMedia { connection: None });
    turn.emit(Effect::AcceptMedia { connection: None });
    turn.cancel(TimerId::RelayWatchdog);
    if turn.variant != Variant::KeepsHeartbeatOnLinkLoss {
        turn.cancel(TimerId::Heartbeat);
    }
    turn.cancel(TimerId::Election);
    close_candidates(turn);
    turn.state.phase = CallPhase::Reconnecting;
    turn.state.backoff_attempt = 1;
    wait_before_next_attempt(turn, BACKOFF_FIRST_MS);
    turn.notice(Notice::ConnectionLost);
}

pub(super) fn on_session_assigned(turn: &mut Turn, connection: ConnectionId, session: SessionId) {
    let elected = turn.state.elected == Some(connection);
    let Some(entry) = turn.state.connections.get_mut(&connection) else {
        return;
    };
    if !entry.awaiting_session || session.0 == 0 {
        return;
    }
    entry.awaiting_session = false;
    entry.session = Some(session);
    remember_own_session(turn, session);
    if elected {
        set_session(turn, Some(session));
    }
}

/// Every session the relay assigns us, elected or not, is ours for the
/// rest of the call: a sibling candidate's session may be announced to us,
/// and an old one's media may still be in flight after a handover. Neither
/// may become a peer, or we would play our own voice back.
fn remember_own_session(turn: &mut Turn, session: SessionId) {
    let cap = usize::from(turn.state.config.limits.max_own_sessions).max(1);
    let own = &mut turn.state.own_sessions;
    if !own.contains(&session) {
        if own.len() >= cap {
            own.remove(0);
        }
        own.push(session);
    }
    super::roster::forget_peer(turn, session);
}

/// Control packets count from the elected connection, or during an
/// election from any open candidate.
pub(super) fn accepts_control_from(state: &ClientState, connection: ConnectionId) -> bool {
    state.accepts_control_from(connection)
}

pub(super) fn on_rtt_probe(turn: &mut Turn) {
    let targets: Vec<ConnectionId> = turn
        .state
        .connections
        .iter()
        .filter(|(_, connection)| connection.phase != ConnectionPhase::Connecting)
        .map(|(id, _)| *id)
        .collect();
    for connection in targets {
        turn.send(connection, Outbound::RttProbe, Delivery::Datagram);
    }
    settle_probe_timer(turn);
}

/// Level rule, run at the end of every step: the RTT probe timer is armed
/// exactly when some connection is past its handshake.
pub(super) fn settle_probe_timer(turn: &mut Turn) {
    let probing = turn
        .state
        .connections
        .values()
        .any(|connection| connection.phase == ConnectionPhase::Probing);
    let any_open = turn
        .state
        .connections
        .values()
        .any(|connection| connection.phase != ConnectionPhase::Connecting);
    let armed = turn.state.timers.is_armed(TimerId::RttProbe);
    if any_open && !armed {
        let durations = turn.state.config.durations;
        let period = if probing {
            durations.election_probe_ms
        } else {
            durations.connected_probe_ms
        };
        turn.arm(TimerId::RttProbe, period);
    } else if !any_open && armed {
        turn.cancel(TimerId::RttProbe);
    }
}

// ---------------------------------------------------------------------------
// Leave

/// Ends the call from any phase: capture off, decoders and voices gone,
/// connections closed, every timer cancelled, meeting-api told when we had
/// a seat. Ended at once when there is nobody to tell, else after
/// meeting-api answers or the leave timeout.
/// The relay ended the meeting or refused our session, in its own words.
pub(super) fn ended_by_relay(turn: &mut Turn, reason: EndReason, message: &str) {
    if turn.state.phase.is_finishing() {
        return;
    }
    turn.state.end_message = (!message.is_empty()).then(|| message.to_string());
    leave(turn, reason);
}

pub(super) fn leave(turn: &mut Turn, reason: EndReason) {
    let phase = turn.state.phase;
    if phase.is_finishing() {
        return;
    }
    let tell_meeting_api = match reason {
        EndReason::Left => phase != CallPhase::Idle,
        _ => turn.state.own_user.is_some(),
    };
    teardown(turn);
    if tell_meeting_api {
        turn.emit(Effect::MeetingApi(ApiCall::Leave));
        turn.state.phase = CallPhase::Leaving { reason };
        let timeout = turn.state.config.durations.leave_timeout_ms;
        turn.arm(TimerId::LeaveTimeout, timeout);
    } else {
        turn.state.phase = CallPhase::Ended {
            reason,
            error: reason.is_error(),
        };
    }
}

fn teardown(turn: &mut Turn) {
    let local = &mut turn.state.local;
    for device in [&mut local.microphone, &mut local.camera] {
        device.wanted = false;
        device.fallback = None;
    }
    if turn.state.local.microphone.capture != Capture::Off {
        turn.state.local.microphone.capture = Capture::Off;
        turn.emit(Effect::StopMicrophone);
    }
    if turn.state.local.camera.capture != Capture::Off {
        turn.state.local.camera.capture = Capture::Off;
        turn.emit(Effect::StopCamera);
    }
    let sessions: Vec<SessionId> = turn.state.roster.keys().copied().collect();
    for session in sessions {
        super::roster::forget_peer(turn, session);
    }
    turn.state.visible.clear();
    turn.state.stage = None;
    turn.state.own_sessions.clear();
    if turn.state.elected.take().is_some() {
        turn.emit(Effect::RouteMedia { connection: None });
        turn.emit(Effect::AcceptMedia { connection: None });
    }
    let connections: Vec<ConnectionId> = turn.state.connections.keys().copied().collect();
    for connection in connections {
        close_connection(turn, connection);
    }
    let timers: Vec<TimerId> = turn.state.timers.armed.keys().copied().collect();
    for timer in timers {
        turn.cancel(timer);
    }
    turn.state.session = None;
    turn.state.attempt = Attempt::Idle;
    turn.state.held_token = None;
    turn.state.join_call_in_flight = false;
    turn.state.participant_list_in_flight = false;
    turn.state.local.keyframe_cooldown = false;
    super::hosting::clear(turn);
}

pub(super) fn on_left(turn: &mut Turn) {
    let CallPhase::Leaving { reason } = turn.state.phase else {
        return;
    };
    turn.cancel(TimerId::LeaveTimeout);
    turn.state.phase = CallPhase::Ended {
        reason,
        error: reason.is_error(),
    };
}

#[cfg(test)]
mod tests {
    //! The browser's connection behaviour, one case at a time.

    use crate::model::{
        step, ApiAnswer, ApiCall, Attempt, CallPhase, Candidate, ClientState, Config, ConnectionId,
        Effect, EndReason, Event, HostFacts, JoinAnswer, RelayIndex, TimerId, TokenOutcome,
        TransportChange, TransportKind, UiCommand, UserId, Variant,
    };

    fn wt(relay: u8) -> Candidate {
        Candidate {
            relay: RelayIndex(relay),
            transport: TransportKind::WebTransport,
        }
    }

    fn ws(relay: u8) -> Candidate {
        Candidate {
            relay: RelayIndex(relay),
            transport: TransportKind::WebSocket,
        }
    }

    fn config(candidates: Vec<Candidate>) -> Config {
        Config {
            microphone_available: false,
            camera_available: false,
            ..Config::with_candidates(candidates)
        }
    }

    struct Call {
        variant: Variant,
        state: ClientState,
        effects: Vec<Effect>,
    }

    impl Call {
        /// Joined and admitted: the first token is asked for.
        fn admitted(config: Config) -> Self {
            Self::admitted_as(Variant::Fixed, config)
        }

        fn admitted_as(variant: Variant, config: Config) -> Self {
            let mut call = Call {
                variant,
                state: ClientState::new(config),
                effects: Vec::new(),
            };
            call.on(Event::Ui(UiCommand::Join));
            call.on(Event::MeetingApi(ApiAnswer::Join(JoinAnswer::Admitted {
                user_id: UserId::new("me@x"),
                host: HostFacts::default(),
            })));
            call
        }

        fn on(&mut self, event: Event) -> &[Effect] {
            let next = step(self.variant, &self.state, &event);
            self.state = next.state;
            self.effects = next.effects;
            &self.effects
        }

        fn token(&mut self, request: u32, outcome: TokenOutcome) {
            self.on(Event::MeetingApi(ApiAnswer::Token { request, outcome }));
        }

        fn transport(&mut self, connection: u32, change: TransportChange) {
            self.on(Event::Transport {
                connection: ConnectionId(connection),
                change,
            });
        }

        fn rtt(&mut self, connection: u32, rtt_ms: u32) {
            self.on(Event::RttSample {
                connection: ConnectionId(connection),
                rtt_ms,
            });
        }

        fn fire(&mut self, timer: TimerId) {
            let generation = *self
                .state
                .timers
                .armed
                .get(&timer)
                .unwrap_or_else(|| panic!("{timer:?} is not armed: {:?}", self.state));
            self.on(Event::TimerFired { timer, generation });
        }

        fn armed(&self, timer: TimerId) -> Option<u32> {
            self.effects.iter().find_map(|effect| match effect {
                Effect::ArmTimer {
                    timer: armed,
                    duration_ms,
                    ..
                } if *armed == timer => Some(*duration_ms),
                _ => None,
            })
        }

        /// Connections opened by the last step: (id, candidate, token request).
        fn opened(&self) -> Vec<(u32, Candidate, u32)> {
            self.effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::OpenConnection {
                        connection,
                        relay,
                        transport,
                        token_request,
                    } => Some((
                        connection.0,
                        Candidate {
                            relay: *relay,
                            transport: *transport,
                        },
                        *token_request,
                    )),
                    _ => None,
                })
                .collect()
        }

        fn fetches(&self) -> Vec<u32> {
            self.effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::MeetingApi(ApiCall::FetchToken { request }) => Some(*request),
                    _ => None,
                })
                .collect()
        }

        fn elected(&self) -> Option<u32> {
            self.state.elected.map(|id| id.0)
        }

        fn ended_with(&self) -> Option<EndReason> {
            match self.state.phase {
                CallPhase::Leaving { reason } | CallPhase::Ended { reason, .. } => Some(reason),
                _ => None,
            }
        }
    }

    const NOT_FATAL: TransportChange = TransportChange::Failed { fatal: false };
    const FATAL: TransportChange = TransportChange::Failed { fatal: true };

    /// A two-relay call elected on #0 at 20 ms, re-election after one
    /// degraded check so a test needs few samples.
    fn connected_on_two_relays() -> Call {
        let mut config = config(vec![wt(0), wt(1)]);
        config.reelection.consecutive_samples = 1;
        let mut call = Call::admitted(config);
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, TransportChange::Opened);
        call.transport(1, TransportChange::Opened);
        for _ in 0..2 {
            call.rtt(0, 20);
            call.rtt(1, 90);
        }
        call.fire(TimerId::Election);
        assert_eq!(call.elected(), Some(0));
        call
    }

    /// A 2 s election that decides only at its deadline, even
    /// when every candidate already has its samples.
    #[test]
    fn an_election_decides_at_its_two_second_deadline() {
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        assert_eq!(call.armed(TimerId::Election), Some(2_000));
        call.transport(0, TransportChange::Opened);
        call.transport(1, TransportChange::Opened);
        for _ in 0..3 {
            call.rtt(0, 40);
            call.rtt(1, 10);
        }
        assert_eq!(call.elected(), None, "the browser waits for the deadline");
        call.fire(TimerId::Election);
        assert_eq!(call.elected(), Some(0), "WebTransport first in its tier");
        assert_eq!(call.state.connections.len(), 1, "the loser is closed");
    }

    /// No candidate with two samples at the deadline: one more second,
    /// twice, then the best there is.
    #[test]
    fn a_thin_election_is_extended_twice_by_a_second() {
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, TransportChange::Opened);
        call.rtt(0, 300);
        call.fire(TimerId::Election);
        assert_eq!(call.elected(), None);
        assert_eq!(call.armed(TimerId::Election), Some(1_000));
        call.fire(TimerId::Election);
        assert_eq!(call.armed(TimerId::Election), Some(1_000));
        call.fire(TimerId::Election);
        assert_eq!(call.elected(), Some(0), "one sample is enough at the end");
        // Two samples by the deadline: no extension.
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(1, TransportChange::Opened);
        call.rtt(1, 50);
        call.rtt(1, 50);
        call.fire(TimerId::Election);
        assert_eq!(call.elected(), Some(1));
    }

    /// A candidate without a sample never wins; none with a sample
    /// anywhere is a failed election.
    #[test]
    fn a_candidate_without_a_sample_never_wins() {
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, TransportChange::Opened);
        call.transport(1, TransportChange::Opened);
        call.rtt(1, 250);
        for _ in 0..3 {
            call.fire(TimerId::Election);
        }
        assert_eq!(
            call.elected(),
            Some(1),
            "WebSocket with a sample beats a silent WebTransport"
        );

        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, TransportChange::Opened);
        call.transport(1, TransportChange::Opened);
        for _ in 0..3 {
            call.fire(TimerId::Election);
        }
        assert_eq!(call.elected(), None);
        assert!(call.state.connections.is_empty(), "{:?}", call.state);
        assert_eq!(call.state.attempt, Attempt::Backoff);
        assert_eq!(call.state.phase, CallPhase::Connecting);
    }

    /// One candidate: elected when it opens, without samples.
    #[test]
    fn a_single_candidate_is_elected_when_it_opens() {
        let mut call = Call::admitted(config(vec![wt(0)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, TransportChange::Opened);
        assert_eq!(call.elected(), Some(0));
        assert_eq!(call.state.phase, CallPhase::Connected);
    }

    /// Re-election judges the ten-sample average, not one sample.
    #[test]
    fn re_election_judges_the_window_average() {
        let mut call = connected_on_two_relays();
        for _ in 0..8 {
            call.rtt(0, 20);
        }
        call.rtt(0, 200);
        assert!(
            call.opened().is_empty() && call.fetches().is_empty(),
            "one spike (average 38 ms) is not a degraded link"
        );
        call.rtt(0, 200);
        assert!(call.opened().is_empty(), "average 56 ms is under 60");
        call.rtt(0, 200);
        assert_eq!(call.opened().len(), 2, "average 74 ms is over 3 x 20");
        assert_eq!(call.state.attempt, Attempt::Electing);
        assert_eq!(call.elected(), Some(0), "the old connection carries on");
    }

    /// One relay over two transports is one relay: degradation adapts
    /// the baseline instead of reconnecting to it.
    #[test]
    fn one_relay_over_two_transports_adapts_instead_of_re_electing() {
        let mut config = config(vec![wt(0), ws(0)]);
        config.reelection.consecutive_samples = 1;
        let mut call = Call::admitted(config);
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, TransportChange::Opened);
        call.rtt(0, 20);
        call.rtt(0, 20);
        call.fire(TimerId::Election);
        assert_eq!(call.elected(), Some(0));
        for _ in 0..10 {
            call.rtt(0, 400);
            assert!(call.opened().is_empty() && call.fetches().is_empty());
        }
        assert_eq!(call.state.attempt, Attempt::Idle);
        assert!(call.state.baseline_rtt_ms.is_some_and(|ms| ms > 60));
    }

    /// A fatal failure drops only that candidate, for the rest of the
    /// call; the call fails only when every candidate has.
    #[test]
    fn a_fatal_candidate_is_dropped_and_the_call_goes_on() {
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, FATAL);
        assert_eq!(call.ended_with(), None, "{:?}", call.state);
        call.transport(1, TransportChange::Opened);
        assert_eq!(call.elected(), Some(1), "the survivor is alone");
        call.transport(1, TransportChange::Closed);
        call.fire(TimerId::Backoff);
        let opened = call.opened();
        assert_eq!(opened.len(), 1, "the fatal one is not tried again");
        assert_eq!(opened[0].1, ws(1));
        call.transport(opened[0].0, FATAL);
        assert_eq!(call.ended_with(), Some(EndReason::ConnectFailed));
    }

    /// The buggy variant ends the call on the first fatal candidate.
    #[test]
    fn the_buggy_variant_ends_on_any_fatal_candidate() {
        let mut call = Call::admitted_as(
            Variant::EndsCallOnAnyFatalCandidate,
            config(vec![wt(0), ws(1)]),
        );
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, FATAL);
        assert_eq!(call.ended_with(), Some(EndReason::ConnectFailed));
    }

    /// The token is reused while its window is open; a relay's 401 or
    /// the end of the window makes the next attempt fetch a new one.
    #[test]
    fn a_held_token_is_reused_until_refused_or_old() {
        let mut call = Call::admitted(config(vec![wt(0)]));
        assert_eq!(call.fetches(), [1]);
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        assert_eq!(call.armed(TimerId::TokenReuse), Some(240_000));
        call.transport(0, TransportChange::Opened);
        call.transport(0, TransportChange::Closed);
        assert_eq!(call.state.phase, CallPhase::Reconnecting);
        call.fire(TimerId::Backoff);
        assert!(call.fetches().is_empty(), "no meeting-api call");
        assert_eq!(call.opened(), [(1, wt(0), 1)], "the same token");
        call.transport(1, TransportChange::TokenExpired);
        assert_eq!(call.state.held_token, None);
        assert!(call.effects.contains(&Effect::DrawBackoff));
        assert_eq!(
            call.armed(TimerId::Backoff),
            None,
            "the delay waits for the draw"
        );
        call.on(Event::BackoffDrawn { permille: 0 });
        call.fire(TimerId::Backoff);
        assert_eq!(call.fetches(), [2], "a refused token is not reused");
        call.token(2, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(2, TransportChange::Opened);
        call.fire(TimerId::TokenReuse);
        assert_eq!(call.state.held_token, None);
        call.transport(2, TransportChange::Closed);
        call.fire(TimerId::Backoff);
        assert_eq!(call.fetches(), [3], "an old token is not reused");
    }

    /// A token that arrives after its attempt moved on is still held.
    #[test]
    fn a_late_token_is_kept_for_the_next_attempt() {
        let mut call = connected_on_two_relays();
        // A re-election wants a token while the held one is gone.
        call.fire(TimerId::TokenReuse);
        call.rtt(0, 200);
        assert_eq!(call.fetches(), [2], "average 80 ms is over 3 x 20");
        call.transport(0, TransportChange::Closed);
        assert_eq!(call.state.phase, CallPhase::Reconnecting);
        call.token(2, TokenOutcome::Ok { lifetime_ms: None });
        assert_eq!(call.state.held_token, Some(2));
        call.fire(TimerId::Backoff);
        assert!(call.fetches().is_empty());
        assert!(call.opened().iter().all(|(_, _, token)| *token == 2));
    }

    /// The buggy variant keeps the refused token.
    #[test]
    fn the_buggy_variant_keeps_a_refused_token() {
        let mut call = Call::admitted_as(Variant::KeepsRefusedToken, config(vec![wt(0)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, TransportChange::TokenExpired);
        assert_eq!(call.state.held_token, Some(1));
    }

    /// Ten attempts in a row that elected nothing end the call; only an
    /// election starts the count again.
    #[test]
    fn ten_unreachable_attempts_end_the_call() {
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        let mut attempts = 0;
        let mut first = 0;
        loop {
            attempts += 1;
            call.transport(first, NOT_FATAL);
            call.transport(first + 1, NOT_FATAL);
            if call.ended_with().is_some() {
                break;
            }
            if call.state.attempt == Attempt::AwaitingDraw {
                call.on(Event::BackoffDrawn { permille: 500 });
            }
            call.fire(TimerId::Backoff);
            first = call.opened()[0].0;
            assert!(attempts < 20, "never gave up");
        }
        assert_eq!(attempts, 10);
        assert_eq!(call.ended_with(), Some(EndReason::RelayUnreachable));
        assert!(EndReason::RelayUnreachable.is_error());

        // Nine unreachable, then one that elected and lost its link: the
        // count restarts.
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        let mut first = 0;
        for attempt in 1..=12 {
            if attempt == 9 {
                call.transport(first, TransportChange::Opened);
                call.rtt(first, 30);
                call.transport(first + 1, NOT_FATAL);
                call.fire(TimerId::Election);
                call.fire(TimerId::Election);
                call.fire(TimerId::Election);
                assert_eq!(call.elected(), Some(first));
                call.transport(first, TransportChange::Closed);
            } else {
                call.transport(first, NOT_FATAL);
                call.transport(first + 1, NOT_FATAL);
            }
            assert_eq!(call.ended_with(), None, "attempt {attempt}");
            if call.state.attempt == Attempt::AwaitingDraw {
                call.on(Event::BackoffDrawn { permille: 500 });
            }
            call.fire(TimerId::Backoff);
            first = call.opened()[0].0;
        }
    }

    /// Candidates that open but never answer a probe are no better
    /// than candidates that never open: ten such attempts end the call.
    #[test]
    fn attempts_that_open_but_never_answer_still_give_up() {
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        let mut first = 0;
        let mut attempts = 0;
        loop {
            attempts += 1;
            call.transport(first, TransportChange::Opened);
            call.transport(first + 1, TransportChange::Opened);
            while call.state.attempt == Attempt::Electing {
                call.fire(TimerId::Election);
            }
            if call.ended_with().is_some() {
                break;
            }
            if call.state.attempt == Attempt::AwaitingDraw {
                call.on(Event::BackoffDrawn { permille: 500 });
            }
            call.fire(TimerId::Backoff);
            first = call.opened()[0].0;
            assert!(attempts < 20, "never gave up");
        }
        assert_eq!(attempts, 10);
        assert_eq!(call.ended_with(), Some(EndReason::RelayUnreachable));
    }

    /// The last candidate not ruled out is alone: elected when it
    /// opens, without waiting for samples it may never get.
    #[test]
    fn a_lone_survivor_is_elected_when_it_opens() {
        let mut call = Call::admitted(config(vec![wt(0), ws(1)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, FATAL);
        call.transport(1, TransportChange::Opened);
        assert_eq!(call.elected(), Some(1));
        assert_eq!(call.state.phase, CallPhase::Connected);
    }

    /// A token that lives 60 s (the dev stack) is reused for 48 s, not
    /// the 240 s a 300 s token gets; an unreadable one gets the 240 s.
    #[test]
    fn a_short_lived_token_is_reused_only_within_its_life() {
        let mut call = Call::admitted(config(vec![wt(0)]));
        call.token(
            1,
            TokenOutcome::Ok {
                lifetime_ms: Some(60_000),
            },
        );
        assert_eq!(call.armed(TimerId::TokenReuse), Some(48_000));
        let mut call = Call::admitted(config(vec![wt(0)]));
        call.token(
            1,
            TokenOutcome::Ok {
                lifetime_ms: Some(300_000),
            },
        );
        assert_eq!(call.armed(TimerId::TokenReuse), Some(240_000));
        let mut call = Call::admitted(config(vec![wt(0)]));
        call.token(
            1,
            TokenOutcome::Ok {
                lifetime_ms: Some(3_600_000),
            },
        );
        assert_eq!(
            call.armed(TimerId::TokenReuse),
            Some(240_000),
            "never past the configured longest"
        );
    }

    /// The buggy variant reuses a 60 s token for 240 s.
    #[test]
    fn the_buggy_variant_ignores_the_token_lifetime() {
        let mut call = Call::admitted_as(Variant::IgnoresTokenLifetime, config(vec![wt(0)]));
        call.token(
            1,
            TokenOutcome::Ok {
                lifetime_ms: Some(60_000),
            },
        );
        assert_eq!(call.armed(TimerId::TokenReuse), Some(240_000));
    }

    /// The model owns the reconnect schedule; the jitter is a draw the
    /// driver answers.
    #[test]
    fn reconnect_delays_follow_the_browser_with_a_drawn_jitter() {
        let mut call = Call::admitted(config(vec![wt(0)]));
        call.token(1, TokenOutcome::Ok { lifetime_ms: None });
        call.transport(0, TransportChange::Opened);
        call.transport(0, TransportChange::Closed);
        assert_eq!(call.armed(TimerId::Backoff), Some(500), "first: no jitter");
        call.fire(TimerId::Backoff);
        call.transport(1, NOT_FATAL);
        assert!(call.effects.contains(&Effect::DrawBackoff));
        assert!(!call.state.timers.is_armed(TimerId::Backoff));
        call.on(Event::BackoffDrawn { permille: 999 });
        assert_eq!(call.armed(TimerId::Backoff), Some(1_499));
        call.fire(TimerId::Backoff);
        call.transport(2, NOT_FATAL);
        call.on(Event::BackoffDrawn { permille: 0 });
        assert_eq!(call.armed(TimerId::Backoff), Some(2_000), "capped");
        // A draw nobody asked for changes nothing.
        let before = call.state.clone();
        call.on(Event::BackoffDrawn { permille: 3 });
        assert_eq!(call.state, before);
    }
}
