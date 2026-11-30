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

//! The client's rules, as sentences and as checker properties.
//!
//! World rules are judged against the environment's ground truth
//! ([`Arena`]): what the relay really assigned and announced, what is really
//! open, armed, running and capturing. Transition rules are judged on one
//! step. The sentence is the property's name, so a violation reads as the
//! rule it broke.

use crate::check::environment::{
    client_id, Arena, Breach, Cast, GhostDevice, HOST_ENDED_TEXT, SESSION_REJECTED_TEXT,
};
use crate::model::{
    ApiAnswer, ApiCall, Attempt, CallPhase, Capture, CaptureDevice, ClientState, ConnectionPhase,
    Device, Effect, EndReason, Event, HostAction, HostOutcome, Identity, KeyframeAsk, MediaFlags,
    MediaKind, Origin, Outbound, RelayMessage, SessionId, StreamKind, TimerId, TransportChange,
    UiCommand, VideoSlot, WaitingAnswer,
};
use correcto_core::{Model, Transition, TransitionInvariant, World, WorldInvariant};
use std::collections::BTreeSet;

/// Rule 1a.
pub const SESSION_FROM_RELAY: &str = "1. our session id is only ever one the relay assigned to us";
/// Rule 1b.
pub const MEETING_END_FROM_RELAY: &str =
    "1. the call ends for MEETING_ENDED only when the relay itself sent one";
/// Rule 1c.
pub const PARTICIPANT_PACKETS_HARMLESS: &str = "1. a packet from a participant never ends the call, never changes or removes anyone's identity, never changes our session id";
/// Rule 2.
pub const IDENTITY_FROM_RELAY: &str =
    "2. a peer's user id and display name come only from the relay or meeting-api";
/// Rule 3.
pub const SEND_ONLY_WHEN_OPEN: &str = "3. nothing is sent on a connection that is not open, and no media or heartbeat before the session is activated on it";
/// Rule 4. The browser reuses its room token across attempts; so does the
/// model, while the token's reuse window is open and no relay refused it.
pub const FRESH_TOKENS: &str = "4. every connection presents a room token meeting-api granted that no relay refused and whose reuse window is open, a token is fetched only when no usable one is held, and no token is held for reuse longer than it lives";
/// Rule 5a.
pub const LEAVE_IS_IMMEDIATE: &str =
    "5. leave from any phase but ended moves to leaving or ended in the same step";
/// Rule 5b.
pub const LEAVING_ONLY_ENDS: &str = "5. leaving only ever moves on to ended";
/// Rule 5c.
pub const LEAVE_REACHES_ENDED: &str =
    "5. when nothing more can happen after the user left, the call has ended";
/// Rule 5d.
pub const ENDED_IS_CLEAN: &str = "5. in ended there is no open or probing connection, armed timer, running decoder, audio voice or live capture";
/// Rule 5e.
pub const ENDED_IS_SILENT: &str = "5. in ended no event changes anything or emits an effect";
/// Rule 6a.
pub const CONNECTED_MEANS_ELECTED: &str =
    "6. connected means an elected connection that is open and activated";
/// Rule 6b.
pub const LOSS_RECONNECTS: &str = "6. losing the elected connection leads to reconnecting or ended";
/// Rule 7.
pub const DECODER_BUDGET: &str = "7. running decoders, cameras and shares together, never exceed the limit, and none runs for a stream that is hidden, off or of a removed peer";
/// Rule 8.
pub const HEARTBEAT_MATCHES: &str =
    "8. when nothing more can happen, the last heartbeat sent matches the actual mic and camera";
/// Rule 16.
pub const HEARTBEAT_IMMEDIATE: &str =
    "16. a mic or camera change is announced in the same step: while activated, the last heartbeat always matches the actual mic and camera";
/// Rule 9a.
pub const ONE_ELECTED: &str = "9. at most one connection is activated, and media goes only to it";
/// Rule 9b.
pub const HANDOVER: &str =
    "9. during re-election the old connection stays elected until the new one is";
/// Rule 10a.
pub const TIMERS_HAVE_OWNERS: &str = "10. every armed timer has an owner state that expects it";
/// Rule 10b.
pub const TIMER_BOOK_TRUE: &str = "10. the model's timer book is exactly the armed timers";
/// Rule 10c.
pub const STALE_TIMERS_NO_OP: &str = "10. a stale timer firing is a no-op";
/// Rule 11.
pub const ROSTER_BOUNDED: &str = "11. the roster never exceeds its cap, every peer whose media we can read has one voice and a removed peer has no decoder, voice or pending keyframe request";
/// Rule 12a.
pub const OWN_SESSIONS_NEVER_PEERS: &str =
    "12. a session the relay assigned to us is never a peer, a voice or a decoder, and only those count as ours";
/// Rule 12b.
pub const PEERS_BY_SESSION: &str =
    "12. a session the relay announces that is not ours joins the roster when there is room, whatever its user id";
/// Rule 13.
pub const KEYFRAME_REQUESTS_OUT: &str =
    "13. keyframe requests go only to peers the relay bound to that user id, never to a session of ours, at most one per cooldown";
/// Rule 14.
pub const KEYFRAME_REQUESTS_IN: &str =
    "14. our camera is forced to a keyframe only by a request naming our user id";
/// Rule 17.
pub const ELECTION_PICKS_BEST: &str =
    "17. an election elects the best-ranked open candidate: enough RTT samples first, then WebTransport, then the lowest RTT";
/// Rule 38.
pub const SILENT_NEVER_WINS: &str =
    "38. with more than one live candidate, a connection without an RTT sample is never elected";
/// Rule 39.
pub const ELECTION_AT_DEADLINE: &str =
    "39. with more than one live candidate, an election is decided only when its deadline passes";
/// Rule 40.
pub const FATAL_CONTAINED: &str =
    "40. a candidate is given up only after it really failed fatally, and the call ends for that only when every candidate has";
/// Rule 41.
pub const LOSERS_CLOSED: &str =
    "41. outside an election no connection but the elected one is open: every loser is closed when the winner is picked";

/// Rule 18.
pub const LIVENESS_WINDOWS: &str =
    "18. at the end of a liveness window a peer heard from has missed none, a silent one has missed one more, and one silent for three windows is removed";

/// Rule 19a.
pub const WATCHDOG_ARMED: &str =
    "19. the dead-relay watchdog is armed exactly while an activated elected connection has answered an RTT probe";
/// Rule 19b.
pub const WATCHDOG_FED: &str =
    "19. every RTT echo on the elected connection restarts the dead-relay watchdog";
/// Rule 19c.
pub const SILENT_RELAY_IS_LOSS: &str =
    "19. the watchdog firing closes the elected connection and reconnects, exactly as losing it";
/// Rule 20.
pub const KEYFRAME_ON_ACTIVATION: &str =
    "20. activating a connection while our camera is live forces a keyframe in the same step";
/// Rule 21.
pub const RECONNECT_FLUSHES: &str =
    "21. when media resumes after a reconnect, every voice and every running decoder, camera or share, is flushed";
/// Rule 22.
pub const DECODERS_IN_SCREEN_ORDER: &str =
    "22. the screen is a list of known peers without duplicates and a stage of a known peer or none, and the running decoders are exactly the first N streams shown that are on (the share on stage first, then cameras in screen order), skipping undecodable streams";
/// Rule 23.
pub const ENDINGS_EXPLAINED: &str =
    "23. a relay ending carries the relay's text; a session rejection ends as an error, the meeting ending does not";
/// Rule 24.
pub const CAPTURE_AFTER_IDENTITY: &str =
    "24. no capture starts before meeting-api gave us our user id";
/// Rule 24b.
pub const CAPTURE_WISH_KEPT: &str =
    "24. at admission every available device the user or the configuration wants starts";
/// Rule 25.
pub const MEDIA_FROM_ELECTED: &str =
    "25. inbound media is accepted only from the activated elected connection, and from none while reconnecting";
/// Rule 26.
pub const VOICE_MUTE_KNOWN: &str =
    "26. every voice is muted exactly when the peer's mic is known to be off, from the moment it is added";
/// Rule 28.
pub const CAPTURE_MATCHES_DEVICE: &str =
    "28. a device that is capturing is one the core has as starting or on, under that same start id";
/// Rule 31.
pub const CAPTURE_SETTLES_ON_SELECTED: &str =
    "31. once a device's reports are all in, the core has it on exactly when it really captures under the core's current start id, on the device the user picked";
/// Rule 32.
pub const CAPTURE_ONLY_WHEN_WANTED: &str =
    "32. a microphone or camera the user has off is neither opening nor capturing";
/// Rule 27.
pub const MEDIA_FLAGS_FROM_EVIDENCE: &str =
    "27. a peer's media flags are what its last heartbeat said, or before any heartbeat what it was seen sending";
/// Rule 29.
pub const SCREEN_ONLY_WHILE_SHARED: &str =
    "29. a screen share is decoded, waited on or paused only for the peer on stage while it shares: never after it stopped sharing, left or went off stage";
/// Rule 30.
pub const KEYFRAME_REQUEST_NAMES_STREAM: &str =
    "30. a keyframe request names the stream whose decoder is waiting for one: the share's for a share, the camera's for a camera";
/// Rule 42.
pub const SLOT_FOLLOWS_DECODER: &str =
    "42. a running decoder's slot is waiting for a keyframe exactly when the decoder's last report since it started or was flushed was a gap: a decoder that decodes again shows as decoding";
/// Rule 33.
pub const HOST_CALLS_ONLY_AS_HOST: &str =
    "33. no host call (waiting list, admit, reject, admit all, end for all, waiting-room toggle) is made unless the model believes we host and we are in the call";
/// Rule 34.
pub const HOST_ACTIONS_ONCE: &str =
    "34. a host action is never sent again while the same one is in flight, and at most one waiting list is asked for at a time";
/// Rule 35.
pub const WAITERS_LEAVE_ON_EVIDENCE: &str =
    "35. a waiting person leaves the list only when meeting-api confirms an action on them, or a newer list no longer has them, or host-ness or the call is over";
/// Rule 36.
pub const END_FOR_ALL_ENDS: &str =
    "36. the call ends as ended-for-all exactly when meeting-api confirmed ending the meeting, and that end is not an error";
/// Rule 37.
pub const HOSTING_BOUNDED: &str =
    "37. the waiting list is bounded and free of duplicates, and without host-ness it is empty with nothing in flight";
/// Rule 43. The safety half of "an unreachable relay ends the
/// call": no attempt past the limit is ever made; the configuration
/// `opens_but_never_answers` checks the other half (it then ends).
pub const GIVES_UP_WHEN_UNREACHABLE: &str =
    "43. at most the limit of connection attempts in a row that elect nothing are made: an attempt whose candidates open but never answer counts like one where nothing opens";
/// Rule 44.
pub const FAILED_SWITCH_FALLS_BACK: &str =
    "44. when a newly picked microphone or camera fails to open, capture goes back at once to the device that was working before the pick";
/// Rule 46.
pub const KEYFRAME_REQUESTS_BACK_OFF: &str =
    "46. a stream whose decoder keeps failing is asked for keyframes less and less often: each failure in a row doubles the cooldown, up to its cap";

/// Rule 45. The browser's optional payload encryption: this client
/// cannot read it and does not take part in the key exchange.
pub const UNREADABLE_PEER_GETS_NO_DECODER: &str = "45. a peer whose payload encryption we cannot read has no decoder, no voice and no keyframe request; it is marked only by its own key packet and stays marked until it goes, and its unreadable media counts as hearing from it";

/// Whether the client, in this state, expects `timer` to be armed. Judged
/// from the state the timer serves, never from the timer book itself.
pub fn expects_timer(client: &ClientState, timer: TimerId) -> bool {
    match timer {
        TimerId::JoinPoll => {
            matches!(
                client.phase,
                CallPhase::Joining | CallPhase::WaitingForMeeting | CallPhase::WaitingForHost
            ) && !client.join_call_in_flight
        }
        TimerId::Backoff => client.attempt == Attempt::Backoff && client.phase.is_in_call(),
        TimerId::Election => client.attempt == Attempt::Electing,
        TimerId::RttProbe => client
            .connections
            .values()
            .any(|connection| connection.phase != ConnectionPhase::Connecting),
        TimerId::Heartbeat => {
            client.phase == CallPhase::Connected && client.has_activated_elected()
        }
        TimerId::Liveness => matches!(client.phase, CallPhase::Connected | CallPhase::Reconnecting),
        TimerId::KeyframeRequest(session, stream) => {
            client.roster.get(&session).is_some_and(|peer| {
                matches!(
                    peer.stream(stream).keyframe_ask,
                    KeyframeAsk::Cooling { .. }
                )
            })
        }
        TimerId::KeyframeCooldown => client.local.keyframe_cooldown,
        TimerId::LeaveTimeout => matches!(client.phase, CallPhase::Leaving { .. }),
        TimerId::RelayWatchdog => watchdog_due(client),
        TimerId::WaitingPoll => client.lists_waiting_room() && !client.hosting.list_in_flight,
        TimerId::TokenReuse => client.held_token.is_some() && client.phase.is_in_call(),
    }
}

/// The watchdog's owner state: an activated elected connection that has
/// answered at least one RTT probe.
fn watchdog_due(client: &ClientState) -> bool {
    client.has_activated_elected()
        && client
            .elected_connection()
            .is_some_and(|(_, connection)| connection.rtt.samples > 0)
}

fn client<M: Model<State = ClientState>>(world: &World<M, Arena>) -> Option<&ClientState> {
    world.machines.get(&client_id())
}

fn holds<M: Model<State = ClientState>>(
    world: &World<M, Arena>,
    rule: impl Fn(&ClientState, &Arena) -> bool,
) -> bool {
    client(world).is_none_or(|state| rule(state, &world.env))
}

/// Every world rule, judged against `cast`'s ground truth.
pub fn world_invariants<M>(cast: &Cast) -> Vec<WorldInvariant<M, Arena>>
where
    M: Model<State = ClientState, Event = Event, Effect = Effect>,
{
    let identity_cast = cast.clone();
    vec![
        WorldInvariant::always(
            UNREADABLE_PEER_GETS_NO_DECODER,
            |world: &World<M, Arena>| {
                holds(world, |state, arena| {
                    state
                        .roster
                        .iter()
                        .filter(|(_, peer)| peer.unreadable)
                        .all(|(session, _)| {
                            !arena.voices.contains_key(session)
                                && arena.decoders.iter().all(|(decoded, _)| decoded != session)
                        })
                })
            },
        ),
        WorldInvariant::always(OWN_SESSIONS_NEVER_PEERS, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let ours = &arena.assigned_sessions;
                state
                    .own_sessions
                    .iter()
                    .all(|session| ours.contains(session))
                    && state.roster.keys().all(|session| !ours.contains(session))
                    && arena.voices.keys().all(|session| !ours.contains(session))
                    && arena
                        .decoders
                        .iter()
                        .all(|(session, _)| !ours.contains(session))
            })
        }),
        WorldInvariant::always(CAPTURE_MATCHES_DEVICE, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                capture_agrees(&state.local.microphone, &arena.microphone)
                    && capture_agrees(&state.local.camera, &arena.camera)
            })
        }),
        WorldInvariant::always(CAPTURE_SETTLES_ON_SELECTED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                state.phase.is_finishing()
                    || settled_on_selected(&state.local.microphone, &arena.microphone)
                        && settled_on_selected(&state.local.camera, &arena.camera)
            })
        }),
        WorldInvariant::always(CAPTURE_ONLY_WHEN_WANTED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                state.phase.is_finishing()
                    || (state.local.microphone.wanted || arena.microphone.is_off())
                        && (state.local.camera.wanted || arena.camera.is_off())
            })
        }),
        WorldInvariant::always(SESSION_FROM_RELAY, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                state
                    .session
                    .is_none_or(|session| arena.assigned_sessions.contains(&session))
                    && state.connections.values().all(|connection| {
                        connection
                            .session
                            .is_none_or(|session| arena.assigned_sessions.contains(&session))
                    })
            })
        }),
        WorldInvariant::always(MEETING_END_FROM_RELAY, |world: &World<M, Arena>| {
            holds(world, |state, arena| match end_reason(state) {
                Some(EndReason::MeetingEnded) => arena.meeting_ended_by_relay,
                Some(EndReason::SessionRejected) => arena.session_rejected_by_relay,
                _ => true,
            })
        }),
        WorldInvariant::always(IDENTITY_FROM_RELAY, move |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                state
                    .roster
                    .iter()
                    .all(|(session, peer)| match &peer.identity {
                        Identity::Unverified => true,
                        Identity::Verified {
                            user_id,
                            display_name,
                        } => {
                            let Some(actor) = identity_cast.actor(*session) else {
                                return false;
                            };
                            let announced = arena
                                .actors
                                .get(session)
                                .is_some_and(|ghost| ghost.ever_announced);
                            let name_ok = display_name.is_none()
                                || *display_name == actor.relay_name
                                || *display_name == actor.api_name;
                            announced && actor.user == *user_id && name_ok
                        }
                    })
            })
        }),
        WorldInvariant::always(SEND_ONLY_WHEN_OPEN, |world: &World<M, Arena>| {
            !world.env.breaches.contains(&Breach::SentOnClosedConnection)
                && !world.env.breaches.contains(&Breach::MediaBeforeActivation)
        }),
        WorldInvariant::always(FRESH_TOKENS, |world: &World<M, Arena>| {
            !world.env.breaches.contains(&Breach::StaleToken)
                && !world.env.breaches.contains(&Breach::NeedlessTokenFetch)
                && !world.env.breaches.contains(&Breach::TokenFetchedMidAttempt)
                && !world.env.breaches.contains(&Breach::ConnectionIdReused)
                && !world.env.breaches.contains(&Breach::TokenOutlivesExpiry)
        }),
        WorldInvariant::always(GIVES_UP_WHEN_UNREACHABLE, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                arena.attempts_without_election <= state.config.limits.max_unreachable_attempts
            })
        }),
        WorldInvariant::always(FAILED_SWITCH_FALLS_BACK, |world: &World<M, Arena>| {
            world.env.microphone.owed.is_none() && world.env.camera.owed.is_none()
        }),
        WorldInvariant::always(FATAL_CONTAINED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let ruled_out_for_cause = state
                    .ruled_out
                    .iter()
                    .all(|candidate| arena.fatal_candidates.contains(candidate));
                let ended_for_cause = end_reason(state) != Some(EndReason::ConnectFailed)
                    || state
                        .config
                        .candidates
                        .iter()
                        .all(|candidate| arena.fatal_candidates.contains(candidate));
                ruled_out_for_cause && ended_for_cause
            })
        }),
        WorldInvariant::always(LOSERS_CLOSED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                state.attempt == Attempt::Electing
                    || arena.links.keys().all(|id| Some(*id) == state.elected)
            })
        }),
        WorldInvariant::always(ENDED_IS_CLEAN, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                !matches!(state.phase, CallPhase::Ended { .. })
                    || (arena.links.is_empty()
                        && arena.timers.armed.is_empty()
                        && arena.decoders.is_empty()
                        && arena.voices.is_empty()
                        && arena.microphone.is_off()
                        && arena.camera.is_off()
                        && arena.media_route.is_none()
                        && arena.media_accept.is_none()
                        && state.connections.is_empty()
                        && state.roster.is_empty())
            })
        }),
        WorldInvariant::quiescent(LEAVE_REACHES_ENDED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                !arena.leave_requested || matches!(state.phase, CallPhase::Ended { .. })
            })
        }),
        WorldInvariant::always(CONNECTED_MEANS_ELECTED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                state.phase != CallPhase::Connected
                    || (state.has_activated_elected()
                        && state.elected.is_some_and(|elected| {
                            arena
                                .links
                                .get(&elected)
                                .is_some_and(|link| link.open && link.activated)
                        }))
            })
        }),
        WorldInvariant::always(SCREEN_ONLY_WHILE_SHARED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let decoders_shared = arena
                    .decoders
                    .iter()
                    .filter(|(_, stream)| *stream == StreamKind::Screen)
                    .all(|(session, _)| {
                        state.stage == Some(*session)
                            && state
                                .roster
                                .get(session)
                                .is_some_and(|peer| peer.media.screen)
                    });
                let slots_shared = state.roster.iter().all(|(session, peer)| {
                    peer.screen.slot == VideoSlot::None
                        || (peer.media.screen && state.stage == Some(*session))
                });
                let stage_known = state
                    .stage
                    .is_none_or(|session| state.roster.contains_key(&session));
                decoders_shared && slots_shared && stage_known
            })
        }),
        WorldInvariant::always(DECODER_BUDGET, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let limit = usize::from(state.config.limits.max_decoders);
                let model_running: BTreeSet<_> = state.running_streams().collect();
                !arena.breaches.contains(&Breach::DecoderBudgetExceeded)
                    && arena.decoders.len() <= limit
                    && model_running == arena.decoders
                    && arena.decoders.iter().all(|(session, stream)| {
                        state.shows(*session, *stream)
                            && state
                                .roster
                                .get(session)
                                .is_some_and(|peer| peer.media.sends(*stream))
                    })
            })
        }),
        WorldInvariant::quiescent(HEARTBEAT_MATCHES, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let Some(elected) = state.elected.filter(|_| state.has_activated_elected()) else {
                    return true;
                };
                let actual = MediaFlags {
                    audio: arena.microphone.told_on.is_some(),
                    video: arena.camera.told_on.is_some(),
                };
                arena.last_heartbeat == Some((elected, actual))
            })
        }),
        WorldInvariant::always(HEARTBEAT_IMMEDIATE, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let Some(elected) = state.elected.filter(|_| state.has_activated_elected()) else {
                    return true;
                };
                let actual = MediaFlags {
                    audio: arena.microphone.told_on.is_some(),
                    video: arena.camera.told_on.is_some(),
                };
                arena.last_heartbeat == Some((elected, actual))
            })
        }),
        WorldInvariant::always(ONE_ELECTED, |world: &World<M, Arena>| {
            let activated: Vec<_> = world
                .env
                .links
                .iter()
                .filter(|(_, link)| link.activated)
                .map(|(id, _)| *id)
                .collect();
            activated.len() <= 1
                && world
                    .env
                    .media_route
                    .is_none_or(|route| activated.contains(&route))
        }),
        WorldInvariant::always(TIMERS_HAVE_OWNERS, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                arena
                    .timers
                    .armed
                    .iter()
                    .all(|timer| expects_timer(state, timer.id))
            })
        }),
        WorldInvariant::always(TIMER_BOOK_TRUE, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let armed: BTreeSet<(TimerId, u32)> = arena
                    .timers
                    .armed
                    .iter()
                    .map(|timer| (timer.id, timer.generation))
                    .collect();
                let book: BTreeSet<(TimerId, u32)> = state
                    .timers
                    .armed
                    .iter()
                    .map(|(timer, generation)| (*timer, *generation))
                    .collect();
                armed == book
            })
        }),
        WorldInvariant::always(ROSTER_BOUNDED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let peers: BTreeSet<_> = state.roster.keys().copied().collect();
                let voiced: BTreeSet<_> = peers
                    .iter()
                    .copied()
                    .filter(|session| state.voiced(*session))
                    .collect();
                let voices: BTreeSet<_> = arena.voices.keys().copied().collect();
                state.roster.len() <= usize::from(state.config.limits.max_peers)
                    && voices == voiced
                    && arena
                        .decoders
                        .iter()
                        .all(|(session, _)| peers.contains(session))
            })
        }),
        WorldInvariant::always(WATCHDOG_ARMED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                let armed = arena
                    .timers
                    .armed
                    .iter()
                    .any(|timer| timer.id == TimerId::RelayWatchdog);
                armed == watchdog_due(state)
            })
        }),
        WorldInvariant::always(DECODERS_IN_SCREEN_ORDER, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                // Built from the stage and the screen list directly, not
                // from `decoder_choice`, so a bug there is not its own proof.
                let mut expected = BTreeSet::new();
                let shown_streams = state
                    .stage
                    .map(|session| (session, StreamKind::Screen))
                    .into_iter()
                    .chain(
                        state
                            .visible
                            .iter()
                            .map(|session| (*session, StreamKind::Camera)),
                    );
                for (session, stream) in shown_streams {
                    if expected.len() == usize::from(state.config.limits.max_decoders) {
                        break;
                    }
                    let decodable = state.roster.get(&session).is_some_and(|peer| {
                        !peer.unreadable
                            && peer.media.sends(stream)
                            && !peer.stream(stream).slot.is_undecodable()
                    });
                    if decodable {
                        expected.insert((session, stream));
                    }
                }
                let shown: BTreeSet<_> = state.visible.iter().copied().collect();
                let screen_is_a_list = shown.len() == state.visible.len()
                    && shown
                        .iter()
                        .all(|session| state.roster.contains_key(session))
                    && state
                        .stage
                        .is_none_or(|session| state.roster.contains_key(&session));
                screen_is_a_list && arena.decoders == expected
            })
        }),
        WorldInvariant::always(ENDINGS_EXPLAINED, |world: &World<M, Arena>| {
            holds(world, |state, _| {
                let text = state.end_message.as_deref();
                let error = match state.phase {
                    CallPhase::Ended { error, .. } => Some(error),
                    _ => None,
                };
                match end_reason(state) {
                    Some(EndReason::SessionRejected) => {
                        text == Some(SESSION_REJECTED_TEXT) && error != Some(false)
                    }
                    Some(EndReason::MeetingEnded) => {
                        text == Some(HOST_ENDED_TEXT) && error != Some(true)
                    }
                    _ => text.is_none(),
                }
            })
        }),
        WorldInvariant::always(MEDIA_FROM_ELECTED, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                arena.media_accept == state.media_source()
                    && arena.media_accept.is_none_or(|accepted| {
                        arena
                            .links
                            .get(&accepted)
                            .is_some_and(|link| link.open && link.activated)
                    })
            })
        }),
        WorldInvariant::always(VOICE_MUTE_KNOWN, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                arena.voices.iter().all(|(session, muted)| {
                    state
                        .roster
                        .get(session)
                        .is_some_and(|peer| peer.media.audio != *muted)
                })
            })
        }),
        WorldInvariant::always(KEYFRAME_REQUESTS_OUT, |world: &World<M, Arena>| {
            !world
                .env
                .breaches
                .contains(&Breach::KeyframeRequestToUnverified)
                && !world.env.breaches.contains(&Breach::KeyframeRequestTooSoon)
        }),
        WorldInvariant::always(KEYFRAME_REQUESTS_BACK_OFF, |world: &World<M, Arena>| {
            !world.env.breaches.contains(&Breach::KeyframeBackoffIgnored)
        }),
        WorldInvariant::always(KEYFRAME_REQUEST_NAMES_STREAM, |world: &World<M, Arena>| {
            !world
                .env
                .breaches
                .contains(&Breach::KeyframeRequestForIdleStream)
        }),
        WorldInvariant::always(HOST_ACTIONS_ONCE, |world: &World<M, Arena>| {
            !world.env.breaches.contains(&Breach::HostActionRepeated)
                && !world.env.breaches.contains(&Breach::ListWaitingTwice)
        }),
        WorldInvariant::always(END_FOR_ALL_ENDS, |world: &World<M, Arena>| {
            holds(world, |state, arena| match state.phase {
                CallPhase::Leaving {
                    reason: EndReason::EndedForAll,
                } => arena.ended_for_all,
                CallPhase::Ended {
                    reason: EndReason::EndedForAll,
                    error,
                } => arena.ended_for_all && !error,
                _ => true,
            })
        }),
        WorldInvariant::always(HOSTING_BOUNDED, |world: &World<M, Arena>| {
            holds(world, |state, _| {
                let hosting = &state.hosting;
                let bounded = hosting.waiting.len() <= usize::from(state.config.limits.max_waiting);
                let unique = hosting.waiting.iter().enumerate().all(|(index, entry)| {
                    hosting.waiting[..index]
                        .iter()
                        .all(|earlier| earlier.user_id != entry.user_id)
                });
                let idle =
                    hosting.waiting.is_empty() && !hosting.list_in_flight && !hosting.any_pending();
                let idle_unless_host = hosting.is_host() && !state.phase.is_finishing() || idle;
                bounded && unique && idle_unless_host
            })
        }),
        WorldInvariant::always(SLOT_FOLLOWS_DECODER, |world: &World<M, Arena>| {
            holds(world, |state, arena| {
                arena.decoders.iter().all(|key @ (session, stream)| {
                    let waiting = state.roster.get(session).is_some_and(|peer| {
                        peer.stream(*stream).slot == crate::model::VideoSlot::WaitingKeyframe
                    });
                    waiting == arena.waiting_keyframe.contains(key)
                })
            })
        }),
    ]
}

fn is_finishing(phase: CallPhase) -> bool {
    phase.is_finishing()
}

/// The connection this step elected, if it elected a new one.
fn newly_elected<M: Model<State = ClientState>>(
    step: &Transition<M>,
) -> Option<crate::model::ConnectionId> {
    step.after
        .elected
        .filter(|winner| step.before.elected != Some(*winner))
}

fn end_reason(state: &ClientState) -> Option<EndReason> {
    match state.phase {
        CallPhase::Leaving { reason } | CallPhase::Ended { reason, .. } => Some(reason),
        _ => None,
    }
}

/// The core's device and the real one agree: capture never runs behind
/// an "off" (a stop for it is performed as it is emitted, so none is in
/// flight here).
fn capture_agrees(core: &Device, ghost: &GhostDevice) -> bool {
    ghost.capturing.is_none_or(|start| {
        matches!(core.capture, Capture::Starting | Capture::On) && core.start == start
    })
}

/// With no report on its way, "on" in the core is the truth: the device
/// captures under the core's start id, and it is the picked one.
fn settled_on_selected(core: &Device, ghost: &GhostDevice) -> bool {
    if !ghost.reports.is_empty() {
        return true;
    }
    let on = core.capture == Capture::On;
    let captures = ghost.capturing == Some(core.start);
    on == captures && (!on || ghost.device == core.selected)
}

/// A start for `device` among `effects`.
fn starts(effects: &[Effect], device: CaptureDevice) -> bool {
    effects.iter().any(|effect| match device {
        CaptureDevice::Microphone => matches!(effect, Effect::StartMicrophone { .. }),
        CaptureDevice::Camera => matches!(effect, Effect::StartCamera { .. }),
    })
}

fn activates_a_connection(effects: &[Effect]) -> bool {
    effects.iter().any(|effect| {
        matches!(
            effect,
            Effect::Send {
                packet: Outbound::Connection,
                ..
            }
        )
    })
}

fn flag(media: crate::model::PeerMedia, kind: MediaKind) -> bool {
    match kind {
        MediaKind::Audio => media.audio,
        MediaKind::Video => media.video,
        MediaKind::Screen => media.screen,
    }
}

/// Rule 45's one-step half: no keyframe request to an unreadable peer, the
/// mark set only by that peer's own key packet (and by every one that
/// counts), kept while the peer stays, and its unreadable media heard.
fn unreadable_rule_holds<M: Model<State = ClientState, Event = Event, Effect = Effect>>(
    step: &Transition<M>,
) -> bool {
    let (before, after) = (&step.before, &step.after);
    let unreadable = |state: &ClientState, session: &SessionId| {
        state.peer(*session).is_some_and(|peer| peer.unreadable)
    };
    let no_requests = step.effects.iter().all(|effect| match effect {
        Effect::Send {
            packet: Outbound::KeyframeRequest { session, .. },
            ..
        } => !unreadable(before, session) && !unreadable(after, session),
        _ => true,
    });
    let key_from = match &step.event {
        Event::Relay {
            connection,
            origin: Origin::FromParticipant(sender),
            message: RelayMessage::PayloadKeyExchange,
        } => Some((*connection, *sender)),
        _ => None,
    };
    let marked_by_own_key = after
        .roster
        .keys()
        .filter(|session| unreadable(after, session) && !unreadable(before, session))
        .all(|session| key_from.is_some_and(|(_, sender)| sender == *session));
    let kept = before
        .roster
        .keys()
        .filter(|session| unreadable(before, session) && after.roster.contains_key(session))
        .all(|session| unreadable(after, session));
    let key_counts = key_from.is_none_or(|(connection, sender)| {
        let room = before.roster.contains_key(&sender)
            || before.roster.len() < usize::from(before.config.limits.max_peers);
        let counts = before.phase.is_in_call()
            && before.accepts_control_from(connection)
            && !before.is_own_session(sender)
            && room;
        !counts || unreadable(after, &sender)
    });
    let heard = match &step.event {
        Event::UnreadableMediaSeen { session } if before.phase.is_in_call() => {
            !unreadable(before, session)
                || after
                    .peer(*session)
                    .is_none_or(|peer| peer.seen_this_window)
        }
        _ => true,
    };
    no_requests && marked_by_own_key && kept && key_counts && heard
}

/// Every one-step rule.
pub fn transition_invariants<M>() -> Vec<TransitionInvariant<M>>
where
    M: Model<State = ClientState, Event = Event, Effect = Effect>,
{
    vec![
        TransitionInvariant::new(UNREADABLE_PEER_GETS_NO_DECODER, |step: &Transition<M>| {
            unreadable_rule_holds(step)
        }),
        TransitionInvariant::new(HOST_CALLS_ONLY_AS_HOST, |step: &Transition<M>| {
            let host_call = step.effects.iter().any(|effect| {
                matches!(
                    effect,
                    Effect::MeetingApi(ApiCall::ListWaiting | ApiCall::Host(_))
                )
            });
            !host_call || step.after.hosting.is_host() && step.after.phase.is_in_call()
        }),
        TransitionInvariant::new(WAITERS_LEAVE_ON_EVIDENCE, |step: &Transition<M>| {
            let (before, after) = (&step.before, &step.after);
            if !after.hosting.is_host() || is_finishing(after.phase) {
                return true;
            }
            let gone = before.hosting.waiting.iter().filter(|entry| {
                !after
                    .hosting
                    .waiting
                    .iter()
                    .any(|kept| kept.user_id == entry.user_id)
            });
            let confirmed = |user: &crate::model::UserId| match &step.event {
                Event::MeetingApi(ApiAnswer::Waiting(WaitingAnswer::Listed {
                    waiting, ..
                })) => !waiting.iter().any(|listed| listed.user_id == *user),
                Event::MeetingApi(ApiAnswer::Host { action, outcome }) => {
                    matches!(outcome, HostOutcome::Done | HostOutcome::Gone)
                        && match action {
                            HostAction::Admit { user: about }
                            | HostAction::Reject { user: about } => about == user,
                            HostAction::AdmitAll | HostAction::SetWaitingRoom(false) => true,
                            HostAction::EndMeeting | HostAction::SetWaitingRoom(true) => false,
                        }
                }
                _ => false,
            };
            gone.into_iter().all(|entry| confirmed(&entry.user_id))
        }),
        TransitionInvariant::new(PEERS_BY_SESSION, |step: &Transition<M>| {
            let Event::Relay {
                connection,
                origin: Origin::FromRelay,
                message: RelayMessage::ParticipantJoined { session, .. },
            } = &step.event
            else {
                return true;
            };
            let before = &step.before;
            let room = before.roster.contains_key(session)
                || before.roster.len() < usize::from(before.config.limits.max_peers);
            let counts = before.phase.is_in_call()
                && before.accepts_control_from(*connection)
                && session.0 != 0
                && !before.is_own_session(*session)
                && room;
            !counts || step.after.roster.contains_key(session)
        }),
        TransitionInvariant::new(PARTICIPANT_PACKETS_HARMLESS, |step: &Transition<M>| {
            let Event::Relay {
                origin: Origin::FromParticipant(_),
                message,
                ..
            } = &step.event
            else {
                return true;
            };
            if matches!(message, RelayMessage::SessionAssigned { .. }) {
                // Indistinguishable by origin; rule 1a judges it by ground truth.
                return true;
            }
            let (before, after) = (&step.before, &step.after);
            let identities_kept = before.roster.iter().all(|(session, peer)| {
                after
                    .roster
                    .get(session)
                    .is_some_and(|kept| kept.identity == peer.identity)
            });
            let newcomers_unverified = after
                .roster
                .iter()
                .filter(|(session, _)| !before.roster.contains_key(session))
                .all(|(_, peer)| peer.identity == Identity::Unverified);
            is_finishing(before.phase) == is_finishing(after.phase)
                && before.session == after.session
                && before.own_sessions == after.own_sessions
                && identities_kept
                && newcomers_unverified
        }),
        TransitionInvariant::new(LEAVE_IS_IMMEDIATE, |step: &Transition<M>| {
            step.event != Event::Ui(UiCommand::Leave)
                || matches!(step.before.phase, CallPhase::Ended { .. })
                || is_finishing(step.after.phase)
        }),
        TransitionInvariant::new(LEAVING_ONLY_ENDS, |step: &Transition<M>| {
            !matches!(step.before.phase, CallPhase::Leaving { .. })
                || is_finishing(step.after.phase)
        }),
        TransitionInvariant::new(ENDED_IS_SILENT, |step: &Transition<M>| {
            !matches!(step.before.phase, CallPhase::Ended { .. }) || step.is_no_op()
        }),
        TransitionInvariant::new(LOSS_RECONNECTS, |step: &Transition<M>| {
            let Event::Transport { connection, change } = &step.event else {
                return true;
            };
            let lost = step.before.elected == Some(*connection)
                && matches!(
                    change,
                    TransportChange::Closed | TransportChange::Failed { .. }
                );
            !lost
                || matches!(
                    step.after.phase,
                    CallPhase::Reconnecting | CallPhase::Leaving { .. } | CallPhase::Ended { .. }
                )
        }),
        TransitionInvariant::new(HANDOVER, |step: &Transition<M>| {
            let Some(old) = step.before.elected else {
                return true;
            };
            if step.after.elected == Some(old) {
                return true;
            }
            if matches!(
                step.after.phase,
                CallPhase::Reconnecting | CallPhase::Leaving { .. } | CallPhase::Ended { .. }
            ) {
                return step.after.elected.is_none();
            }
            let Some(new) = step.after.elected else {
                return false;
            };
            let activated_new = step.effects.iter().any(|effect| {
                *effect
                    == Effect::Send {
                        connection: new,
                        packet: Outbound::Connection,
                        delivery: crate::model::Delivery::Reliable,
                    }
            });
            let closed_old = step
                .effects
                .contains(&Effect::CloseConnection { connection: old });
            activated_new && closed_old
        }),
        TransitionInvariant::new(SILENT_NEVER_WINS, |step: &Transition<M>| {
            let Some(winner) = newly_elected(step) else {
                return true;
            };
            // Live after the step: a candidate ruled out by this very step
            // leaves the survivor alone.
            step.after.live_candidates().count() <= 1
                || step
                    .after
                    .connections
                    .get(&winner)
                    .is_some_and(|connection| connection.rtt.samples > 0)
        }),
        TransitionInvariant::new(ELECTION_AT_DEADLINE, |step: &Transition<M>| {
            if newly_elected(step).is_none() || step.after.live_candidates().count() <= 1 {
                return true;
            }
            matches!(
                &step.event,
                Event::TimerFired {
                    timer: TimerId::Election,
                    generation,
                } if step.before.timers.is_live(TimerId::Election, *generation)
            )
        }),
        TransitionInvariant::new(ELECTION_PICKS_BEST, |step: &Transition<M>| {
            let Some(winner) = newly_elected(step) else {
                return true;
            };
            // The candidates as this step's event left them.
            let mut candidates = step.before.connections.clone();
            match &step.event {
                Event::RttSample { connection, rtt_ms } => {
                    if let Some(entry) = candidates.get_mut(connection) {
                        entry.rtt.record(*rtt_ms);
                    }
                }
                Event::Transport {
                    connection,
                    change: TransportChange::Opened,
                } => {
                    if let Some(entry) = candidates.get_mut(connection) {
                        entry.phase = ConnectionPhase::Probing;
                    }
                }
                _ => {}
            }
            let min_samples = step.before.config.reelection.min_samples;
            let Some(chosen) = candidates.get(&winner) else {
                return false;
            };
            // A lone candidate wins on open, unranked; a silent winner
            // among several is rule 38's.
            let Some(best) = chosen.election_rank(min_samples) else {
                return true;
            };
            candidates
                .iter()
                .filter(|(id, connection)| {
                    Some(**id) != step.before.elected
                        && **id != winner
                        && connection.phase == ConnectionPhase::Probing
                })
                .all(|(_, other)| {
                    other
                        .election_rank(min_samples)
                        .is_none_or(|rank| best <= rank)
                })
        }),
        TransitionInvariant::new(LIVENESS_WINDOWS, |step: &Transition<M>| {
            let Event::TimerFired {
                timer: TimerId::Liveness,
                generation,
            } = &step.event
            else {
                return true;
            };
            if !step.before.timers.is_live(TimerId::Liveness, *generation) {
                return true;
            }
            step.before.roster.iter().all(|(session, peer)| {
                let missed = if peer.seen_this_window {
                    0
                } else {
                    peer.missed_windows.saturating_add(1)
                };
                match step.after.roster.get(session) {
                    None => missed >= 3,
                    Some(after) => missed < 3 && after.missed_windows == missed,
                }
            })
        }),
        TransitionInvariant::new(STALE_TIMERS_NO_OP, |step: &Transition<M>| {
            let Event::TimerFired { timer, generation } = &step.event else {
                return true;
            };
            step.before.timers.is_live(*timer, *generation) || step.is_no_op()
        }),
        TransitionInvariant::new(KEYFRAME_REQUESTS_IN, |step: &Transition<M>| {
            if !step.effects.contains(&Effect::ForceKeyframe) {
                return true;
            }
            activates_a_connection(&step.effects)
                || matches!(
                    &step.event,
                    Event::Relay {
                        message: RelayMessage::KeyframeRequest {
                            target_user,
                            stream: StreamKind::Camera,
                        },
                        ..
                    } if step.before.own_user.as_ref() == Some(target_user)
                )
        }),
        TransitionInvariant::new(WATCHDOG_FED, |step: &Transition<M>| {
            let Event::RttSample { connection, .. } = &step.event else {
                return true;
            };
            let on_elected = step.before.elected == Some(*connection)
                && step.after.elected == Some(*connection)
                && step.before.has_activated_elected();
            !on_elected
                || step.effects.iter().any(|effect| {
                    matches!(
                        effect,
                        Effect::ArmTimer {
                            timer: TimerId::RelayWatchdog,
                            ..
                        }
                    )
                })
        }),
        TransitionInvariant::new(SILENT_RELAY_IS_LOSS, |step: &Transition<M>| {
            let Event::TimerFired {
                timer: TimerId::RelayWatchdog,
                generation,
            } = &step.event
            else {
                return true;
            };
            if !step
                .before
                .timers
                .is_live(TimerId::RelayWatchdog, *generation)
            {
                return true;
            }
            let Some(elected) = step.before.elected else {
                return false;
            };
            step.effects.contains(&Effect::CloseConnection {
                connection: elected,
            }) && step.after.phase == CallPhase::Reconnecting
                && step.after.elected.is_none()
        }),
        TransitionInvariant::new(KEYFRAME_ON_ACTIVATION, |step: &Transition<M>| {
            !activates_a_connection(&step.effects)
                || step.after.local.camera.capture != Capture::On
                || step.effects.contains(&Effect::ForceKeyframe)
        }),
        TransitionInvariant::new(RECONNECT_FLUSHES, |step: &Transition<M>| {
            if step.before.phase != CallPhase::Reconnecting
                || step.after.phase != CallPhase::Connected
            {
                return true;
            }
            step.after
                .roster
                .keys()
                .filter(|session| step.after.voiced(**session))
                .all(|session| {
                    step.effects
                        .contains(&Effect::FlushVoice { session: *session })
                })
                && step
                    .before
                    .running_streams()
                    .filter(|(session, stream)| {
                        step.after
                            .roster
                            .get(session)
                            .is_some_and(|after| after.stream(*stream).slot.is_running())
                    })
                    .all(|(session, stream)| {
                        step.effects
                            .contains(&Effect::FlushVideoDecoder { session, stream })
                    })
        }),
        TransitionInvariant::new(CAPTURE_AFTER_IDENTITY, |step: &Transition<M>| {
            let starts = step.effects.iter().any(|effect| {
                matches!(
                    effect,
                    Effect::StartMicrophone { .. } | Effect::StartCamera { .. }
                )
            });
            !starts || step.after.own_user.is_some()
        }),
        TransitionInvariant::new(CAPTURE_WISH_KEPT, |step: &Transition<M>| {
            if step.before.own_user.is_some() || step.after.own_user.is_none() {
                return true;
            }
            let config = &step.before.config;
            let local = &step.before.local;
            // Available: configured at launch, or picked while waiting.
            let wants = [
                (
                    local.microphone.available
                        && (local.microphone.wanted || config.start_with_microphone),
                    CaptureDevice::Microphone,
                ),
                (
                    local.camera.available && (local.camera.wanted || config.start_with_camera),
                    CaptureDevice::Camera,
                ),
            ];
            wants
                .iter()
                .all(|(wanted, device)| starts(&step.effects, *device) == *wanted)
        }),
        TransitionInvariant::new(MEDIA_FLAGS_FROM_EVIDENCE, |step: &Transition<M>| {
            let (before, after) = (&step.before, &step.after);
            let about: Option<SessionId> = match &step.event {
                Event::MediaSeen { session, .. } => Some(*session),
                Event::Relay {
                    origin: Origin::FromParticipant(sender),
                    message: RelayMessage::Heartbeat { .. },
                    ..
                } => Some(*sender),
                _ => None,
            };
            // Peers this step is not about keep their flags; new ones start
            // without a heartbeat.
            let others_kept = after.roster.iter().all(|(session, peer)| {
                if Some(*session) == about {
                    return true;
                }
                match before.roster.get(session) {
                    Some(old) => {
                        old.media == peer.media && old.heard_heartbeat == peer.heard_heartbeat
                    }
                    None => !peer.heard_heartbeat && peer.media == Default::default(),
                }
            });
            let Some(session) = about else {
                return others_kept;
            };
            let Some(peer) = after.roster.get(&session) else {
                return others_kept;
            };
            let old = before.roster.get(&session);
            let this_one = match &step.event {
                Event::MediaSeen { kind, .. } => match old {
                    Some(old) if old.heard_heartbeat => peer.media == old.media,
                    _ => {
                        flag(peer.media, *kind)
                            && old.is_none_or(|old| {
                                [MediaKind::Audio, MediaKind::Video, MediaKind::Screen]
                                    .into_iter()
                                    .filter(|other| other != kind)
                                    .all(|other| flag(old.media, other) == flag(peer.media, other))
                            })
                    }
                },
                Event::Relay {
                    message:
                        RelayMessage::Heartbeat {
                            audio,
                            video,
                            screen,
                            ..
                        },
                    ..
                } => {
                    peer.heard_heartbeat
                        && peer.media.audio == *audio
                        && peer.media.video == *video
                        && peer.media.screen == *screen
                }
                _ => true,
            };
            others_kept && this_one
        }),
    ]
}
