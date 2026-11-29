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

//! Host controls: who hosts, the waiting room list, and the host's actions.
//!
//! Host-ness comes only from meeting-api (the join or admission answer) and
//! is lost only when meeting-api says so. The waiting room is listed from
//! meeting-api while we host: at once on the relay's WAITING_ROOM_UPDATED
//! push, and on a safety-net poll that backs off on failures. At most one
//! list is in flight; a push meanwhile asks for exactly one more.
//!
//! An action is sent at most once per person (or once for admit-all, end
//! and the toggle) until it answers. A person leaves the list only when the
//! server confirms or the next list no longer has them.

use super::effect::{ApiCall, Effect, HostAction, Notice};
use super::event::{HostFacts, HostOutcome, Refusal, WaitingAnswer, WaitingEntry};
use super::state::{ClientState, EndReason, HostRole, PendingAction, TimerId};
use super::{session, Turn, Variant};

/// See [`ClientState::lists_waiting_room`].
fn polls(state: &ClientState) -> bool {
    state.lists_waiting_room()
}

/// What meeting-api said about the host when it let us in.
pub(super) fn admitted(turn: &mut Turn, facts: &HostFacts) {
    let hosting = &mut turn.state.hosting;
    hosting.host_user = facts.host_user.clone();
    hosting.waiting_room = facts.waiting_room;
    if facts.is_host {
        hosting.role = HostRole::Host;
        list_now(turn);
    }
}

/// Ask for the list now, or once more after the one in flight.
pub(super) fn list_now(turn: &mut Turn) {
    if !polls(&turn.state) {
        return;
    }
    if turn.state.hosting.list_in_flight {
        turn.state.hosting.list_again = true;
        return;
    }
    turn.cancel(TimerId::WaitingPoll);
    turn.state.hosting.list_in_flight = true;
    turn.emit(Effect::MeetingApi(ApiCall::ListWaiting));
}

/// Arm the safety-net poll: the base period, doubled per failure in a row,
/// capped.
fn schedule(turn: &mut Turn) {
    if !polls(&turn.state) || turn.state.hosting.list_in_flight {
        turn.cancel(TimerId::WaitingPoll);
        return;
    }
    let durations = turn.state.config.durations;
    let doublings = u32::from(turn.state.hosting.poll_failures.min(8));
    let delay = durations
        .waiting_poll_ms
        .saturating_mul(1 << doublings)
        .min(durations.waiting_poll_max_ms.max(durations.waiting_poll_ms));
    turn.arm(TimerId::WaitingPoll, delay);
}

/// The poll timer fired.
pub(super) fn on_waiting_poll(turn: &mut Turn) {
    list_now(turn);
}

/// The relay says the waiting room changed. Someone entering it means it
/// is on, whatever we last heard.
pub(super) fn on_pushed(turn: &mut Turn) {
    if !turn.state.hosting.is_host() || !turn.state.phase.is_in_call() {
        return;
    }
    if turn.state.hosting.toggle_pending.is_none() {
        turn.state.hosting.waiting_room = Some(true);
    }
    list_now(turn);
}

/// meeting-api answered `ListWaiting`.
pub(super) fn on_waiting(turn: &mut Turn, answer: &WaitingAnswer) {
    if !turn.state.hosting.list_in_flight {
        return;
    }
    turn.state.hosting.list_in_flight = false;
    match answer {
        WaitingAnswer::Listed { waiting, total } => {
            let cap = usize::from(turn.state.config.limits.max_waiting);
            let hosting = &mut turn.state.hosting;
            hosting.poll_failures = 0;
            if hosting.waiting_room == Some(false) {
                // Turned off since: the server admitted everyone.
                hosting.clear_waiting();
                hosting.waiting_total = 0;
            } else {
                let mut kept: Vec<WaitingEntry> = Vec::with_capacity(waiting.len().min(cap));
                for entry in waiting {
                    if kept.len() >= cap {
                        break;
                    }
                    if !kept.iter().any(|seen| seen.user_id == entry.user_id) {
                        kept.push(entry.clone());
                    }
                }
                hosting.waiting_total = (*total).max(kept.len() as u32);
                hosting.waiting = kept.into();
            }
        }
        WaitingAnswer::Refused(refusal) => {
            refused(turn, *refusal);
            return;
        }
        WaitingAnswer::Transient => {
            let hosting = &mut turn.state.hosting;
            hosting.poll_failures = hosting.poll_failures.saturating_add(1);
            if hosting.poll_failures == 1 {
                turn.notice(Notice::WaitingListFailed);
            }
        }
    }
    if std::mem::take(&mut turn.state.hosting.list_again) {
        list_now(turn);
    } else {
        schedule(turn);
    }
}

/// The user asked for a host action.
pub(super) fn on_command(turn: &mut Turn, action: &HostAction) {
    let role = if turn.variant == Variant::IgnoresHostRole {
        // Buggy: every key press counts as the host's.
        HostRole::Host
    } else {
        turn.state.hosting.role
    };
    match role {
        HostRole::Host => {}
        HostRole::ControlsUnavailable => {
            turn.notice(Notice::HostControlsUnavailable);
            return;
        }
        HostRole::Guest => {
            turn.notice(Notice::NotHost);
            return;
        }
    }
    if !turn.state.phase.is_in_call() {
        return;
    }
    let repeats = turn.variant == Variant::IssuesHostActionTwice;
    let hosting = &mut turn.state.hosting;
    match action {
        HostAction::Admit { user } | HostAction::Reject { user } => {
            if !hosting.waiting.iter().any(|entry| entry.user_id == *user) {
                turn.notice(Notice::NoLongerWaiting);
                return;
            }
            if hosting.pending.contains_key(user) && !repeats {
                return;
            }
            let kind = match action {
                HostAction::Admit { .. } => PendingAction::Admit,
                _ => PendingAction::Reject,
            };
            hosting.pending.insert(user.clone(), kind);
            if turn.variant == Variant::DropsWaiterOnClick {
                hosting.remove_waiter(user);
            }
        }
        HostAction::AdmitAll => {
            if hosting.waiting.is_empty() || (hosting.admit_all_pending && !repeats) {
                return;
            }
            hosting.admit_all_pending = true;
        }
        HostAction::EndMeeting => {
            if hosting.end_pending && !repeats {
                return;
            }
            hosting.end_pending = true;
        }
        HostAction::SetWaitingRoom(on) => {
            if (hosting.toggle_pending.is_some() && !repeats) || hosting.waiting_room == Some(*on) {
                return;
            }
            hosting.toggle_pending = Some(*on);
        }
    }
    turn.emit(Effect::MeetingApi(ApiCall::Host(action.clone())));
}

/// Takes the action's pending mark; false when it was not pending (an
/// answer after host-ness was lost, or after leaving).
fn take_pending(state: &mut ClientState, action: &HostAction) -> bool {
    let hosting = &mut state.hosting;
    let mut take_person = |user, kind| {
        let pending = hosting.pending.get(user) == Some(&kind);
        if pending {
            hosting.pending.remove(user);
        }
        pending
    };
    match action {
        HostAction::Admit { user } => take_person(user, PendingAction::Admit),
        HostAction::Reject { user } => take_person(user, PendingAction::Reject),
        HostAction::AdmitAll => std::mem::take(&mut hosting.admit_all_pending),
        HostAction::EndMeeting => std::mem::take(&mut hosting.end_pending),
        HostAction::SetWaitingRoom(on) => {
            let pending = hosting.toggle_pending == Some(*on);
            if pending {
                hosting.toggle_pending = None;
            }
            pending
        }
    }
}

/// meeting-api answered a host action.
pub(super) fn on_answer(turn: &mut Turn, action: &HostAction, outcome: &HostOutcome) {
    if !take_pending(&mut turn.state, action) {
        return;
    }
    match outcome {
        HostOutcome::Done | HostOutcome::Gone => {
            let hosting = &mut turn.state.hosting;
            match action {
                HostAction::Admit { user } | HostAction::Reject { user } => {
                    if hosting.remove_waiter(user) {
                        hosting.waiting_total = hosting.waiting_total.saturating_sub(1);
                    }
                    if *outcome == HostOutcome::Gone {
                        turn.notice(Notice::NoLongerWaiting);
                    }
                }
                HostAction::AdmitAll => {
                    hosting.clear_waiting();
                    hosting.waiting_total = 0;
                }
                HostAction::EndMeeting => session::leave(turn, EndReason::EndedForAll),
                HostAction::SetWaitingRoom(on) => {
                    if *outcome == HostOutcome::Done {
                        hosting.waiting_room = Some(*on);
                        if *on {
                            list_now(turn);
                        } else {
                            // Off admits everyone waiting.
                            hosting.clear_waiting();
                            hosting.waiting_total = 0;
                            schedule(turn);
                        }
                    }
                }
            }
        }
        HostOutcome::Refused(refusal) => refused(turn, *refusal),
        HostOutcome::Transient
            if *action == HostAction::EndMeeting
                && turn.variant == Variant::EndsForAllOnFailure =>
        {
            // Buggy: a failure read as done.
            session::leave(turn, EndReason::EndedForAll)
        }
        HostOutcome::Transient => turn.notice(Notice::HostActionFailed),
    }
}

fn refused(turn: &mut Turn, refusal: Refusal) {
    match refusal {
        Refusal::NotHost => lose(turn, HostRole::Guest, Notice::HostLost),
        Refusal::Unsupported => lose(
            turn,
            HostRole::ControlsUnavailable,
            Notice::HostControlsUnavailable,
        ),
        Refusal::NotOwner => {
            turn.notice(Notice::OwnerOnly);
            schedule(turn);
        }
    }
}

/// Host controls off: nothing listed, nothing pending, nothing polled.
fn lose(turn: &mut Turn, role: HostRole, notice: Notice) {
    turn.state.hosting.role = role;
    let kept = std::mem::take(&mut turn.state.hosting.waiting);
    clear(turn);
    if turn.variant == Variant::KeepsWaitingListAfterHostLost {
        // Buggy: the list outlives host-ness.
        turn.state.hosting.waiting = kept;
    }
    turn.notice(notice);
}

/// Forget the list and everything in flight; stop polling. On leaving and
/// on losing host-ness. Answers still on their way are then ignored.
pub(super) fn clear(turn: &mut Turn) {
    let hosting = &mut turn.state.hosting;
    hosting.clear_waiting();
    hosting.waiting_total = 0;
    hosting.list_in_flight = false;
    hosting.list_again = false;
    hosting.poll_failures = 0;
    hosting.pending.clear();
    hosting.admit_all_pending = false;
    hosting.end_pending = false;
    hosting.toggle_pending = None;
    turn.cancel(TimerId::WaitingPoll);
}

#[cfg(test)]
mod tests {
    use crate::model::{
        step, ApiAnswer, ApiCall, CallPhase, ClientState, Config, Effect, EndReason, Event,
        HostAction, HostFacts, HostOutcome, HostRole, JoinAnswer, Notice, Origin, Refusal,
        RelayMessage, TimerId, UiCommand, UiDelta, UserId, Variant, WaitingAnswer, WaitingEntry,
    };

    fn run(state: &ClientState, event: Event) -> (ClientState, Vec<Effect>) {
        let next = step(Variant::Fixed, state, &event);
        (next.state, next.effects)
    }

    fn admitted(is_host: bool) -> (ClientState, Vec<Effect>) {
        let mut state = ClientState::new(Config::single_relay());
        state.phase = CallPhase::Joining;
        state.join_call_in_flight = true;
        run(
            &state,
            Event::MeetingApi(ApiAnswer::Join(JoinAnswer::Admitted {
                user_id: UserId::new("me@x"),
                host: HostFacts {
                    is_host,
                    host_user: Some(UserId::new("host@x")),
                    waiting_room: Some(true),
                },
            })),
        )
    }

    fn people(count: usize) -> Vec<WaitingEntry> {
        (0..count)
            .map(|index| WaitingEntry {
                user_id: UserId(format!("u{index}@x")),
                display_name: format!("Person {index}"),
            })
            .collect()
    }

    fn listed(state: &ClientState, waiting: Vec<WaitingEntry>) -> (ClientState, Vec<Effect>) {
        let total = waiting.len() as u32;
        run(
            state,
            Event::MeetingApi(ApiAnswer::Waiting(WaitingAnswer::Listed { waiting, total })),
        )
    }

    fn lists(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|effect| **effect == Effect::MeetingApi(ApiCall::ListWaiting))
            .count()
    }

    fn poll_delay(effects: &[Effect]) -> Option<u32> {
        effects.iter().find_map(|effect| match effect {
            Effect::ArmTimer {
                timer: TimerId::WaitingPoll,
                duration_ms,
                ..
            } => Some(*duration_ms),
            _ => None,
        })
    }

    #[test]
    fn a_host_lists_the_waiting_room_at_admission_and_a_guest_never_does() {
        let (host, effects) = admitted(true);
        assert_eq!(host.hosting.role, HostRole::Host);
        assert_eq!(lists(&effects), 1);
        let (guest, effects) = admitted(false);
        assert_eq!(guest.hosting.role, HostRole::Guest);
        assert_eq!(guest.hosting.host_user, Some(UserId::new("host@x")));
        assert_eq!(lists(&effects), 0);
        let (guest, effects) = run(&guest, Event::Ui(UiCommand::Host(HostAction::AdmitAll)));
        assert_eq!(
            effects,
            [Effect::Ui(UiDelta::Notice(Notice::NotHost))],
            "a guest's host key only says so"
        );
        assert!(guest.hosting.waiting.is_empty());
    }

    /// 50 waiting and a list that does not depend on how many are in the
    /// call: the list is capped, the total kept, pushes coalesce.
    #[test]
    fn the_list_is_bounded_and_pushes_coalesce() {
        let (host, _) = admitted(true);
        let push = || Event::Relay {
            connection: crate::model::ConnectionId(0),
            origin: Origin::FromRelay,
            message: RelayMessage::WaitingRoomUpdated,
        };
        // Pushes come on the elected connection.
        let mut state = host;
        state.connections.insert(
            crate::model::ConnectionId(0),
            crate::model::Connection {
                relay: crate::model::RelayIndex(0),
                transport: crate::model::TransportKind::WebTransport,
                phase: crate::model::ConnectionPhase::Open,
                activated: true,
                awaiting_session: false,
                session: None,
                rtt: Default::default(),
            },
        );
        state.elected = Some(crate::model::ConnectionId(0));
        // Pushes while the first list is in flight ask for one more, once.
        for _ in 0..5 {
            let (next, effects) = run(&state, push());
            assert_eq!(lists(&effects), 0);
            state = next;
        }
        let (state, effects) = listed(&state, people(300));
        assert_eq!(lists(&effects), 1, "one more list for all five pushes");
        assert_eq!(
            state.hosting.waiting.len(),
            usize::from(state.config.limits.max_waiting)
        );
        assert_eq!(state.hosting.waiting_total, 300);
        let (state, effects) = listed(&state, people(50));
        assert_eq!(lists(&effects), 0);
        assert_eq!(state.hosting.waiting.len(), 50);
        assert_eq!(poll_delay(&effects), Some(10_000));
        // A step that leaves the list alone shares it, not copies it.
        let (next, _) = run(&state, push());
        assert!(std::sync::Arc::ptr_eq(
            &next.hosting.waiting,
            &state.hosting.waiting
        ));
    }

    #[test]
    fn list_failures_back_off_to_a_cap_with_one_notice() {
        let (mut state, _) = admitted(true);
        let mut delays = Vec::new();
        let mut notices = 0;
        for _ in 0..5 {
            let (next, effects) = run(
                &state,
                Event::MeetingApi(ApiAnswer::Waiting(WaitingAnswer::Transient)),
            );
            notices += effects
                .iter()
                .filter(|e| **e == Effect::Ui(UiDelta::Notice(Notice::WaitingListFailed)))
                .count();
            delays.push(poll_delay(&effects).expect("polls again"));
            // The poll fires: list again.
            let generation = next.timers.armed[&TimerId::WaitingPoll];
            let (next, effects) = run(
                &next,
                Event::TimerFired {
                    timer: TimerId::WaitingPoll,
                    generation,
                },
            );
            assert_eq!(lists(&effects), 1);
            state = next;
        }
        assert_eq!(delays, [20_000, 40_000, 60_000, 60_000, 60_000]);
        assert_eq!(notices, 1);
        let (_, effects) = listed(&state, people(1));
        assert_eq!(poll_delay(&effects), Some(10_000), "success resets");
    }

    /// An older server refuses the device: one notice, then nothing polled
    /// or sent, and the keys say so.
    #[test]
    fn an_older_server_turns_host_controls_off_without_a_loop() {
        let (state, _) = admitted(true);
        let (state, effects) = run(
            &state,
            Event::MeetingApi(ApiAnswer::Waiting(WaitingAnswer::Refused(
                Refusal::Unsupported,
            ))),
        );
        assert_eq!(state.hosting.role, HostRole::ControlsUnavailable);
        assert!(effects.contains(&Effect::Ui(UiDelta::Notice(
            Notice::HostControlsUnavailable
        ))));
        assert_eq!(poll_delay(&effects), None);
        assert!(!state.timers.is_armed(TimerId::WaitingPoll));
        let (_, effects) = run(&state, Event::Ui(UiCommand::Host(HostAction::EndMeeting)));
        assert_eq!(
            effects,
            [Effect::Ui(UiDelta::Notice(Notice::HostControlsUnavailable))]
        );
    }

    #[test]
    fn an_action_is_pending_once_and_confirmed_by_the_server() {
        let (state, _) = admitted(true);
        let (state, _) = listed(&state, people(2));
        let dave = UserId::new("u0@x");
        let admit = HostAction::Admit { user: dave.clone() };
        let (state, effects) = run(&state, Event::Ui(UiCommand::Host(admit.clone())));
        assert!(effects.contains(&Effect::MeetingApi(ApiCall::Host(admit.clone()))));
        assert_eq!(
            state.hosting.waiting.len(),
            2,
            "still listed until confirmed"
        );
        let (state, effects) = run(&state, Event::Ui(UiCommand::Host(admit.clone())));
        assert!(effects.is_empty(), "a second press sends nothing");
        let reject = HostAction::Reject { user: dave.clone() };
        let (state, effects) = run(&state, Event::Ui(UiCommand::Host(reject)));
        assert!(effects.is_empty(), "one action per person at a time");
        let (state, _) = run(
            &state,
            Event::MeetingApi(ApiAnswer::Host {
                action: admit,
                outcome: HostOutcome::Done,
            }),
        );
        assert_eq!(state.hosting.waiting.len(), 1);
        assert!(state.hosting.pending.is_empty());
    }

    #[test]
    fn ending_for_all_ends_the_call_cleanly_once_confirmed() {
        let (state, _) = admitted(true);
        let (state, effects) = run(&state, Event::Ui(UiCommand::Host(HostAction::EndMeeting)));
        assert!(effects.contains(&Effect::MeetingApi(ApiCall::Host(HostAction::EndMeeting))));
        assert!(
            state.phase.is_in_call(),
            "nothing ends before the server says so"
        );
        let (state, _) = run(
            &state,
            Event::MeetingApi(ApiAnswer::Host {
                action: HostAction::EndMeeting,
                outcome: HostOutcome::Transient,
            }),
        );
        assert!(state.phase.is_in_call());
        let (state, _) = run(&state, Event::Ui(UiCommand::Host(HostAction::EndMeeting)));
        let (state, _) = run(
            &state,
            Event::MeetingApi(ApiAnswer::Host {
                action: HostAction::EndMeeting,
                outcome: HostOutcome::Done,
            }),
        );
        assert_eq!(
            state.phase,
            CallPhase::Leaving {
                reason: EndReason::EndedForAll
            }
        );
        assert!(!EndReason::EndedForAll.is_error());
    }

    #[test]
    fn turning_the_waiting_room_off_stops_polling_and_clears_the_list() {
        let (state, _) = admitted(true);
        let (state, _) = listed(&state, people(3));
        let toggle = HostAction::SetWaitingRoom(false);
        let (state, _) = run(&state, Event::Ui(UiCommand::Host(toggle.clone())));
        let (state, effects) = run(
            &state,
            Event::MeetingApi(ApiAnswer::Host {
                action: toggle,
                outcome: HostOutcome::Done,
            }),
        );
        assert_eq!(state.hosting.waiting_room, Some(false));
        assert!(state.hosting.waiting.is_empty());
        assert!(!state.timers.is_armed(TimerId::WaitingPoll));
        assert!(effects.contains(&Effect::CancelTimer {
            timer: TimerId::WaitingPoll
        }));
    }
}
