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

//! The fixed client against every configuration, the buggy variants against
//! the configurations that must catch them, and witnesses showing each
//! configuration reaches what its rules are about. Run with
//! `cargo test -p videocall-core -- --nocapture` to see the reports.

use videocall_core::check::environment::Arena;
use videocall_core::check::{configurations, explore, explore_with, summary, witness, Scenario};
use videocall_core::model::{
    Attempt, BuggyAsksCameraForScreenKeyframes, BuggyCountsOpenedAsReached,
    BuggyDecodesUnreadablePeers, BuggyDropsWaiterOnClick, BuggyElectsBeforeDeadline,
    BuggyElectsSilentCandidate, BuggyEndsCallOnAnyFatalCandidate, BuggyEndsForAllOnFailure,
    BuggyForgetsOwnSessions, BuggyForgetsToStopCapture, BuggyHeartbeatAfterLinkLoss,
    BuggyHidesOwnUserDevices, BuggyIgnoresCaptureStartIds, BuggyIgnoresHostRole,
    BuggyIgnoresKeyframeBackoff, BuggyIgnoresTokenLifetime, BuggyIssuesHostActionTwice,
    BuggyKeepsLosersOpen, BuggyKeepsRefusedToken, BuggyKeepsScreenDecoder,
    BuggyKeepsStartIdAcrossSwitch, BuggyKeepsWaitingListAfterHostLost,
    BuggyNoFallbackOnFailedSwitch, BuggyParticipantMeetingEnded, BuggyStaleTimers,
    BuggyStaysWaitingAfterPicture, BuggySwitchesOnlyTheLabel, CallClient, CallPhase, Capture,
    ClientState, DeviceId, EndReason, HostRole, Identity, KeyframeAsk, RelayIndex, SessionId,
    StreamKind, TimerId, TransportKind, UserId, VideoSlot,
};
use videocall_core::rules;

fn proves(scenario: Scenario) {
    let started = std::time::Instant::now();
    let report = explore::<CallClient>(&scenario);
    println!(
        "{} ({:.1} s)",
        summary(scenario.name, &report),
        started.elapsed().as_secs_f64()
    );
    assert!(report.passed(), "{report}");
    assert!(report.exhaustive(), "{}", summary(scenario.name, &report));
}

/// The configuration reaches `situation`; prints how far away it is.
fn reaches(
    scenario: &Scenario,
    what: &str,
    situation: impl Fn(&ClientState, &Arena) -> bool + 'static,
) {
    match witness::<CallClient>(scenario, situation) {
        Some(trace) => println!(
            "{}: reaches \"{what}\" in {} steps",
            scenario.name,
            trace.steps.len()
        ),
        None => panic!("{}: never reaches \"{what}\"", scenario.name),
    }
}

fn ended_with(state: &ClientState, wanted: EndReason) -> bool {
    matches!(state.phase, CallPhase::Ended { reason, .. } | CallPhase::Leaving { reason } if reason == wanted)
}

#[test]
fn join_and_admission_is_verified() {
    let scenario = configurations::join_and_admission();
    proves(scenario.clone());
    reaches(&scenario, "admitted after waiting", |state, arena| {
        state.phase == CallPhase::Connecting && arena.budgets.waits == 0
    });
    reaches(&scenario, "rejected", |state, _| {
        ended_with(state, EndReason::Rejected)
    });
    reaches(&scenario, "left while waiting", |state, arena| {
        matches!(state.phase, CallPhase::Leaving { .. }) && arena.budgets.waits < 2
    });
    reaches(
        &scenario,
        "the camera turned on while waiting starts on admission",
        |state, arena| {
            state.phase == CallPhase::Connecting
                && arena.budgets.waits < 2
                && arena.camera.opening.is_some()
        },
    );
}

#[test]
fn single_relay_connect_is_verified() {
    let scenario = configurations::single_relay_connect();
    proves(scenario.clone());
    reaches(
        &scenario,
        "reconnected after losing the link",
        |state, arena| state.phase == CallPhase::Connected && arena.elected_links_lost == 1,
    );
    reaches(&scenario, "a refused token ends the call", |state, _| {
        ended_with(state, EndReason::TokenRefused)
    });
    reaches(&scenario, "a cancelled timer fired late", |_, arena| {
        arena.budgets.late_fires == 0
    });
    reaches(
        &scenario,
        "a closed connection reported late",
        |_, arena| arena.budgets.late_transport == 0,
    );
}

#[test]
fn two_relay_election_is_verified() {
    let scenario = configurations::two_relay_election();
    proves(scenario.clone());
    reaches(
        &scenario,
        "WebTransport elected over WebSocket",
        |state, _| {
            !state.has_candidates()
                && state.elected_connection().is_some_and(|(_, connection)| {
                    connection.transport == TransportKind::WebTransport
                })
        },
    );
    reaches(&scenario, "WebSocket elected", |state, _| {
        state
            .elected_connection()
            .is_some_and(|(_, connection)| connection.transport == TransportKind::WebSocket)
    });
    reaches(
        &scenario,
        "a deadline extended for lack of samples",
        |state, _| state.election_extensions == 1 && state.attempt == Attempt::Electing,
    );
    reaches(
        &scenario,
        "an election with no sample anywhere failed",
        |state, arena| {
            state.phase == CallPhase::Connecting
                && state.attempt == Attempt::Backoff
                && arena.budgets.rtt_samples == 3
        },
    );
}

#[test]
fn two_relay_election_retried_is_verified() {
    let scenario = configurations::two_relay_election_retry();
    proves(scenario.clone());
    reaches(
        &scenario,
        "elected on the attempt after an election with no sample failed",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.budgets.backoff_fires == 0
                && arena.budgets.link_drops == 1
                && !state.has_candidates()
        },
    );
    reaches(
        &scenario,
        "elected on the attempt after a candidate was lost",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.budgets.backoff_fires == 0
                && arena.budgets.link_drops == 0
        },
    );
}

/// Trace length of the shortest counterexample, printed for the report.
fn caught<M: correcto_core::Model>(
    name: &str,
    report: &correcto_core::Report<M, Arena>,
    rule: &str,
) {
    println!("{}", summary(name, report));
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rule);
    println!("{name}: caught in {} steps", violation.trace.steps.len());
}

/// The checker catches a candidate with no sample winning an election.
#[test]
fn buggy_client_elects_a_candidate_without_a_sample() {
    let scenario = configurations::two_relay_election();
    let report = explore::<BuggyElectsSilentCandidate>(&scenario);
    caught(
        "buggy: elects a silent candidate",
        &report,
        rules::SILENT_NEVER_WINS,
    );
}

#[test]
fn two_relays_over_two_transports_are_verified() {
    let scenario = configurations::two_relays_two_transports();
    proves(scenario.clone());
    reaches(&scenario, "four candidates open at once", |state, arena| {
        state.attempt == Attempt::Electing
            && arena.links.values().filter(|link| link.open).count() == 4
    });
    reaches(
        &scenario,
        "the second relay's WebTransport elected, every loser closed",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.links.len() == 1
                && state.elected_connection().is_some_and(|(_, connection)| {
                    connection.relay == RelayIndex(1)
                        && connection.transport == TransportKind::WebTransport
                })
        },
    );
}

#[test]
fn udp_blocked_falls_back_to_websocket() {
    let scenario = configurations::udp_blocked();
    proves(scenario.clone());
    reaches(
        &scenario,
        "WebSocket carries the call, the WebTransport attempt closed",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.links.len() == 1
                && state
                    .elected_connection()
                    .is_some_and(|(_, connection)| connection.transport == TransportKind::WebSocket)
        },
    );
    reaches(
        &scenario,
        "reconnected over WebSocket after a drop",
        |state, arena| state.phase == CallPhase::Connected && arena.elected_links_lost == 1,
    );
}

#[test]
fn a_fatal_candidate_is_contained() {
    let scenario = configurations::fatal_candidate();
    proves(scenario.clone());
    reaches(
        &scenario,
        "one candidate dead, the other carries the call",
        |state, arena| state.phase == CallPhase::Connected && arena.fatal_candidates.len() == 1,
    );
    reaches(
        &scenario,
        "the dead candidate not tried again after a reconnect",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.elected_links_lost == 1
                && state.ruled_out.len() == 1
        },
    );
    reaches(&scenario, "both dead: the call ends", |state, _| {
        ended_with(state, EndReason::ConnectFailed)
    });
}

#[test]
fn buggy_client_ends_the_call_on_one_fatal_candidate() {
    let scenario = configurations::fatal_candidate();
    let report = explore::<BuggyEndsCallOnAnyFatalCandidate>(&scenario);
    caught(
        "buggy: one fatal candidate ends the call",
        &report,
        rules::FATAL_CONTAINED,
    );
}

#[test]
fn token_reuse_and_expiry_are_verified() {
    let scenario = configurations::token_reuse_and_expiry();
    proves(scenario.clone());
    reaches(
        &scenario,
        "reconnected with the held token, no meeting-api call",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.elected_links_lost == 1
                && arena.tokens.len() == 1
        },
    );
    reaches(
        &scenario,
        "a 401 made the next attempt fetch, and it connected",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.budgets.token_expiries == 0
                && arena.tokens.len() == 2
        },
    );
    reaches(
        &scenario,
        "the reuse window ended, the reconnect fetched",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.budgets.token_window_ends == 0
                && arena.elected_links_lost >= 1
                && arena.tokens.len() == 2
        },
    );
}

#[test]
fn buggy_client_reuses_a_refused_token() {
    let scenario = configurations::token_reuse_and_expiry();
    let report = explore::<BuggyKeepsRefusedToken>(&scenario);
    caught(
        "buggy: reuses a refused token",
        &report,
        rules::FRESH_TOKENS,
    );
}

#[test]
fn an_unreachable_relay_gives_up() {
    let scenario = configurations::unreachable_relay();
    proves(scenario.clone());
    reaches(
        &scenario,
        "three unreachable attempts end the call",
        |state, _| ended_with(state, EndReason::RelayUnreachable),
    );
    reaches(
        &scenario,
        "a drawn delay at the top of its range",
        |state, _| state.attempt == Attempt::Backoff && state.backoff_delay_ms == 1_499,
    );
}

#[test]
fn two_relay_reelection_is_verified() {
    let scenario = configurations::two_relay_reelection();
    proves(scenario.clone());
    reaches(&scenario, "a re-election in progress", |state, _| {
        state.phase == CallPhase::Connected && state.attempt == Attempt::Electing
    });
    reaches(&scenario, "a re-election handed over", |state, arena| {
        state.phase == CallPhase::Connected && arena.handovers == 1
    });
    reaches(
        &scenario,
        "degraded on one relay, re-elected to the other, no new token",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.handovers == 1
                && arena.tokens.len() == 1
                && state
                    .elected_connection()
                    .is_some_and(|(_, connection)| connection.relay == RelayIndex(1))
        },
    );
    reaches(
        &scenario,
        "the old connection lost mid re-election",
        |state, arena| state.phase == CallPhase::Reconnecting && arena.lost_mid_reelection == 1,
    );
    reaches(
        &scenario,
        "a sibling or old session of ours came back at us after a handover",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.handovers == 1
                && arena.budgets.own_session_echoes == 0
                && state.own_sessions.len() >= 2
        },
    );
}

#[test]
fn roster_lifecycle_is_verified() {
    let scenario = configurations::roster_lifecycle();
    proves(scenario.clone());
    let phone = SessionId(30);
    reaches(
        &scenario,
        "our user on the phone is a peer with a voice",
        move |state, arena| {
            state
                .peer(phone)
                .is_some_and(|peer| peer.verified_user() == Some(&UserId::new(configurations::ME)))
                && arena.voices.contains_key(&phone)
        },
    );
    reaches(
        &scenario,
        "our own session announced back to us and ignored",
        |state, arena| {
            arena.budgets.own_session_echoes == 0
                && state.phase == CallPhase::Connected
                && state.roster.is_empty()
        },
    );
    reaches(&scenario, "a stale peer", |state, _| {
        state.roster.values().any(|peer| peer.is_stale())
    });
    reaches(&scenario, "a silent peer removed", |state, arena| {
        state.roster.is_empty()
            && arena.budgets.liveness_fires == 0
            && arena.actors.values().any(|ghost| ghost.announced)
    });
    reaches(&scenario, "a name from meeting-api", |state, _| {
        state.roster.values().any(|peer| {
            matches!(&peer.identity, Identity::Verified { display_name: Some(name), .. } if name == "Bob B.")
        })
    });
    reaches(
        &scenario,
        "a full roster with a peer left out",
        |state, arena| {
            state.roster.len() == 1
                && [SessionId(21), SessionId(22)].iter().all(|session| {
                    arena
                        .actors
                        .get(session)
                        .is_some_and(|ghost| ghost.announced)
                })
        },
    );
}

#[test]
fn forgery_is_verified() {
    let scenario = configurations::forgery();
    proves(scenario.clone());
    reaches(&scenario, "two forgeries delivered", |state, arena| {
        state.phase == CallPhase::Connected && arena.budgets.forgeries == 0
    });
}

#[test]
fn video_slots_are_verified() {
    let scenario = configurations::video_slots();
    proves(scenario.clone());
    reaches(&scenario, "a peer paused over budget", |state, _| {
        state
            .roster
            .values()
            .any(|peer| peer.camera.slot == VideoSlot::PausedOverBudget)
    });
    reaches(&scenario, "a keyframe request cooling down", |state, _| {
        state
            .roster
            .values()
            .any(|peer| peer.camera.keyframe_ask == KeyframeAsk::Cooling { again: true })
    });
    reaches(&scenario, "an undecodable stream", |state, _| {
        state
            .roster
            .values()
            .any(|peer| peer.camera.slot == VideoSlot::Undecodable)
    });
    reaches(&scenario, "a VP8 stream, stopped", |state, arena| {
        state.vp8_noticed
            && arena.decoders.len() == 1
            && state
                .roster
                .values()
                .any(|peer| peer.camera.slot == VideoSlot::Vp8)
    });
    reaches(
        &scenario,
        "a failing stream asked again after a longer cooldown",
        |state, arena| {
            arena.keyframe_asks_backed_off > 0
                && state.roster.values().any(|peer| peer.camera.backoff > 0)
        },
    );
    reaches(
        &scenario,
        "screen order decides the decoder",
        |state, arena| {
            state.visible == [SessionId(22), SessionId(21)]
                && arena.decoders == [(SessionId(22), StreamKind::Camera)].into_iter().collect()
        },
    );
    reaches(
        &scenario,
        "a freed decoder handed to the paused peer",
        |state, arena| {
            arena.decoders.len() == 1
                && state.roster.len() == 1
                && state
                    .roster
                    .values()
                    .all(|peer| peer.camera.slot.is_running())
        },
    );
}

#[test]
fn local_media_and_heartbeat_are_verified() {
    let scenario = configurations::local_media_and_heartbeat();
    proves(scenario.clone());
    reaches(
        &scenario,
        "a heartbeat with the microphone on",
        |_, arena| arena.last_heartbeat.is_some_and(|(_, flags)| flags.audio),
    );
    reaches(&scenario, "a capture failure", |_, arena| {
        arena.budgets.capture_failures == 0
    });
    reaches(
        &scenario,
        "reconnected with the camera on",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.elected_links_lost == 1
                && arena.camera.told_on.is_some()
        },
    );
}

#[test]
fn camera_keyframe_requests_are_verified() {
    let scenario = configurations::camera_keyframe_requests();
    proves(scenario.clone());
    reaches(&scenario, "a forced keyframe cooling down", |state, _| {
        state.local.keyframe_cooldown
    });
    reaches(&scenario, "the camera off during a cooldown", |state, _| {
        state.local.keyframe_cooldown && state.local.camera.capture == Capture::Off
    });
}

#[test]
fn capture_reports_racing_the_user_are_verified() {
    let scenario = configurations::capture_reports_race_the_user();
    proves(scenario.clone());
    reaches(
        &scenario,
        "a failure about an older start reaching a newer one",
        |state, arena| {
            state.local.microphone.start == 2
                && arena.microphone.opening == Some(2)
                && arena
                    .microphone
                    .reports
                    .first()
                    .is_some_and(|(start, _)| *start == 1)
        },
    );
}

#[test]
fn device_switches_racing_capture_reports_are_verified() {
    use videocall_core::check::environment::{SWITCH_BACK, SWITCH_TO};
    let scenario = configurations::device_switches_race_capture_reports();
    proves(scenario.clone());
    reaches(
        &scenario,
        "a late report from the old microphone after a switch",
        |state, arena| {
            state.local.microphone.start == 2
                && arena.microphone.device == Some(DeviceId::new(SWITCH_TO))
                && arena
                    .microphone
                    .reports
                    .first()
                    .is_some_and(|(start, _)| *start == 1)
        },
    );
    reaches(
        &scenario,
        "the microphone live on the picked device",
        |state, _| {
            state.local.microphone.capture == Capture::On
                && state.local.microphone.selected == Some(DeviceId::new(SWITCH_TO))
        },
    );
    reaches(
        &scenario,
        "switched back while the first switch was still opening",
        |state, arena| {
            state.local.microphone.selected == Some(DeviceId::new(SWITCH_BACK))
                && arena.microphone.opening.is_some()
                && state.local.microphone.start >= 3
        },
    );
    reaches(
        &scenario,
        "a camera picked mid-call, none configured at launch, captures",
        |state, _| state.local.camera.capture == Capture::On && !state.config.camera_available,
    );
    reaches(
        &scenario,
        "the picked microphone failed to open: off and still picked",
        |state, arena| {
            state.local.microphone.capture == Capture::Off
                && state.local.microphone.selected.is_some()
                && arena.budgets.capture_failures == 0
                && arena.microphone.reports.is_empty()
        },
    );
}

#[test]
fn buggy_client_keeps_the_start_id_across_a_device_switch() {
    let scenario = configurations::device_switches_race_capture_reports();
    let report = explore::<BuggyKeepsStartIdAcrossSwitch>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: keeps the start id across a switch", &report)
    );
    // The shortest trace: the old microphone stops on its own, the user
    // picks another, and the old one's late `Stopped` reads as the new
    // device failing: the core goes back to the launch device while the
    // new one, under the same start id, is what opens.
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::CAPTURE_SETTLES_ON_SELECTED);
    println!("caught in {} steps", violation.trace.steps.len());
}

#[test]
fn dead_relay_watchdog_is_verified() {
    let scenario = configurations::dead_relay_watchdog();
    proves(scenario.clone());
    reaches(&scenario, "the watchdog armed by an echo", |state, _| {
        state.timers.is_armed(TimerId::RelayWatchdog)
    });
    reaches(
        &scenario,
        "a silent relay detected and the call reconnected",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.elected_links_lost == 0
                && state.elected.is_some_and(|id| id.0 >= 1)
        },
    );
}

#[test]
fn relay_endings_are_verified() {
    let scenario = configurations::relay_endings();
    proves(scenario.clone());
    reaches(
        &scenario,
        "a rejected session ends as an error",
        |state, _| {
            matches!(
                state.phase,
                CallPhase::Ended {
                    reason: EndReason::SessionRejected,
                    error: true
                }
            ) && state.end_message().is_some()
        },
    );
    reaches(
        &scenario,
        "the host ending the meeting, in its words",
        |state, _| {
            matches!(
                state.phase,
                CallPhase::Ended {
                    reason: EndReason::MeetingEnded,
                    error: false
                }
            ) && state.end_message().is_some()
        },
    );
}

#[test]
fn media_before_heartbeat_is_verified() {
    let scenario = configurations::media_before_heartbeat();
    proves(scenario.clone());
    let alice = SessionId(21);
    reaches(
        &scenario,
        "video decoded before the first heartbeat",
        move |state, arena| {
            arena.decoders.contains(&(alice, StreamKind::Camera))
                && state.peer(alice).is_some_and(|peer| !peer.heard_heartbeat)
        },
    );
    reaches(
        &scenario,
        "audio unmuted before the first heartbeat",
        move |state, arena| {
            arena.voices.get(&alice) == Some(&false)
                && state.peer(alice).is_some_and(|peer| !peer.heard_heartbeat)
        },
    );
    reaches(
        &scenario,
        "a heartbeat overriding what was seen",
        move |state, arena| {
            state
                .peer(alice)
                .is_some_and(|peer| peer.heard_heartbeat && !peer.media.video)
                && arena.budgets.media_seen == 0
        },
    );
}

#[test]
fn reconnect_with_peers_is_verified() {
    let scenario = configurations::reconnect_with_peers();
    proves(scenario.clone());
    reaches(
        &scenario,
        "reconnected with voices and a decoder",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.elected_links_lost == 1
                && arena.voices.len() == 2
                && arena.decoders.len() == 1
        },
    );
}

const ALICE: SessionId = SessionId(21);
const BOB: SessionId = SessionId(22);

fn screen(session: SessionId) -> (SessionId, StreamKind) {
    (session, StreamKind::Screen)
}

#[test]
fn screen_share_is_verified() {
    let scenario = configurations::screen_share();
    proves(scenario.clone());
    reaches(
        &scenario,
        "a share on stage decoding, a camera paused for it",
        |state, arena| {
            arena.decoders.contains(&screen(ALICE))
                && state
                    .roster
                    .values()
                    .any(|peer| peer.camera.slot == VideoSlot::PausedOverBudget)
        },
    );
    reaches(&scenario, "a share live on stage", |state, _| {
        state
            .peer(ALICE)
            .is_some_and(|peer| peer.screen.slot == VideoSlot::Decoding)
    });
    reaches(
        &scenario,
        "a keyframe request for the share cooling down",
        |state, _| {
            state.roster.values().any(|peer| {
                matches!(peer.screen.keyframe_ask, KeyframeAsk::Cooling { .. })
                    && peer.camera.keyframe_ask == KeyframeAsk::Idle
            })
        },
    );
    reaches(
        &scenario,
        "the share stopped while on stage: its decoder freed for the camera",
        |state, arena| {
            state.stage == Some(ALICE)
                && state.peer(ALICE).is_some_and(|peer| !peer.media.screen)
                && arena.budgets.share_flips == 0
                && arena.decoders.len() == 2
                && !arena.decoders.contains(&screen(ALICE))
        },
    );
    reaches(&scenario, "the sharer left mid-share", |state, arena| {
        state.peer(ALICE).is_none()
            && state.stage.is_none()
            && arena.budgets.relay_lefts == 0
            && arena.budgets.share_flips == 1
            && arena.budgets.stage_changes == 1
    });
    reaches(
        &scenario,
        "a peer on stage that does not share decodes nothing",
        |state, arena| {
            state.stage == Some(BOB)
                && arena
                    .decoders
                    .iter()
                    .all(|(_, stream)| *stream == StreamKind::Camera)
        },
    );
    reaches(&scenario, "an undecodable share", |state, _| {
        state
            .roster
            .values()
            .any(|peer| peer.screen.slot == VideoSlot::Undecodable)
    });
}

#[test]
fn screen_share_across_a_reconnect_is_verified() {
    let scenario = configurations::screen_share_reconnect();
    proves(scenario.clone());
    reaches(
        &scenario,
        "reconnected with the share decoding again",
        |state, arena| {
            state.phase == CallPhase::Connected
                && arena.elected_links_lost == 1
                && arena.decoders.contains(&screen(ALICE))
        },
    );
    reaches(
        &scenario,
        "the share stopped while reconnecting",
        |state, arena| {
            state.phase == CallPhase::Reconnecting
                && arena.budgets.share_flips == 0
                && !arena.decoders.contains(&screen(ALICE))
        },
    );
}

#[test]
fn buggy_client_keeps_decoding_a_share_that_ended() {
    let scenario = configurations::screen_share();
    let report = explore::<BuggyKeepsScreenDecoder>(&scenario);
    println!(
        "{}\n{report}",
        summary(
            "buggy: keeps the screen decoder after the share ends",
            &report
        )
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::SCREEN_ONLY_WHILE_SHARED);
    println!("caught in {} steps", violation.trace.steps.len());
}

#[test]
fn buggy_client_asks_for_a_camera_keyframe_when_the_share_needs_one() {
    let scenario = configurations::screen_share();
    let report = explore::<BuggyAsksCameraForScreenKeyframes>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: names the camera in every keyframe request", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::KEYFRAME_REQUEST_NAMES_STREAM);
    println!("caught in {} steps", violation.trace.steps.len());
}

/// A slot left waiting for a keyframe while pictures decode keeps the
/// share off stage; the rule that the slot follows the decoder catches it.
#[test]
fn buggy_client_stays_waiting_for_a_keyframe_while_pictures_decode() {
    let scenario = configurations::screen_share();
    let report = explore::<BuggyStaysWaitingAfterPicture>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: stays waiting after the decoder decodes", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::SLOT_FOLLOWS_DECODER);
    println!("caught in {} steps", violation.trace.steps.len());
}

/// A stream whose keyframes keep failing (over the size limit, a decoder
/// panic, broken again right after a keyframe) is asked less and less
/// often; the bug asks every two seconds forever.
#[test]
fn buggy_client_asks_a_failing_stream_for_keyframes_at_full_rate() {
    let scenario = configurations::video_slots();
    let report = explore::<BuggyIgnoresKeyframeBackoff>(&scenario);
    caught(
        "buggy: ignores the keyframe back-off",
        &report,
        rules::KEYFRAME_REQUESTS_BACK_OFF,
    );
    println!("{report}");
}

#[test]
fn buggy_client_honours_a_forged_meeting_ended() {
    let scenario = configurations::forgery();
    let report = explore::<BuggyParticipantMeetingEnded>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: participant MEETING_ENDED", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::PARTICIPANT_PACKETS_HARMLESS);
}

#[test]
fn buggy_client_keeps_its_heartbeat_after_link_loss() {
    let scenario = configurations::single_relay_connect();
    let report = explore::<BuggyHeartbeatAfterLinkLoss>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: heartbeat after link loss", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::TIMERS_HAVE_OWNERS);
}

#[test]
fn buggy_client_takes_an_old_starts_report_for_the_new_one() {
    // A late failure of the start before the user's off-and-on turned the
    // new start off in the core while the device kept capturing.
    let scenario = configurations::capture_reports_race_the_user();
    let report = explore::<BuggyIgnoresCaptureStartIds>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: ignores capture start ids", &report)
    );
    // Rule 32 sees it one step before rule 28 does: the new start is still
    // opening when the core turns it off.
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::CAPTURE_ONLY_WHEN_WANTED);
}

#[test]
fn buggy_client_acts_on_stale_timers() {
    let scenario = configurations::single_relay_connect();
    let report = explore::<BuggyStaleTimers>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: ignores timer generations", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::STALE_TIMERS_NO_OP);
}

#[test]
fn buggy_client_hides_our_user_on_another_device() {
    // The bug: the same account in a browser tab never shows up.
    let scenario = configurations::roster_lifecycle();
    let report = explore::<BuggyHidesOwnUserDevices>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: hides our user on another device", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::PEERS_BY_SESSION);
}

#[test]
fn buggy_client_plays_a_session_of_ours_back_to_us() {
    let scenario = configurations::two_relay_reelection();
    let report = explore::<BuggyForgetsOwnSessions>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: forgets the sessions it held", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::OWN_SESSIONS_NEVER_PEERS);
}

#[test]
fn host_waiting_room_is_verified() {
    let scenario = configurations::host_waiting_room();
    proves(scenario.clone());
    reaches(&scenario, "Dave admitted, confirmed", |state, arena| {
        state.hosting.is_host()
            && !arena
                .waiting_room
                .iter()
                .any(|entry| entry.user_id == UserId::new("dave@example.com"))
            && state.hosting.waiting.len() == 1
    });
    reaches(&scenario, "a list in flight beside an admit", |state, _| {
        state.hosting.list_in_flight && !state.hosting.pending.is_empty()
    });
    reaches(
        &scenario,
        "an action in flight across a reconnect",
        |state, _| state.phase == CallPhase::Reconnecting && state.hosting.any_pending(),
    );
    reaches(&scenario, "host-ness lost mid-call", |state, _| {
        state.phase == CallPhase::Connected
            && state.hosting.role == HostRole::Guest
            && state.hosting.waiting.is_empty()
    });
    reaches(
        &scenario,
        "controls refused by an older server",
        |state, _| {
            state.phase == CallPhase::Connected
                && state.hosting.role == HostRole::ControlsUnavailable
        },
    );
    reaches(&scenario, "the waiting room turned off", |state, _| {
        state.hosting.waiting_room == Some(false) && state.hosting.waiting.is_empty()
    });
    reaches(&scenario, "ended for all", |state, _| {
        ended_with(state, EndReason::EndedForAll)
    });
}

#[test]
fn host_keys_as_a_guest_are_verified() {
    let scenario = configurations::host_keys_as_guest();
    proves(scenario.clone());
}

#[test]
fn buggy_client_sends_a_host_action_twice() {
    let scenario = configurations::host_waiting_room();
    let report = explore::<BuggyIssuesHostActionTwice>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: sends a host action twice", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::HOST_ACTIONS_ONCE);
    println!("caught in {} steps", violation.trace.steps.len());
}

#[test]
fn buggy_client_drops_a_waiting_person_before_the_server_confirms() {
    let scenario = configurations::host_waiting_room();
    let report = explore::<BuggyDropsWaiterOnClick>(&scenario);
    println!(
        "{}\n{report}",
        summary("buggy: drops a waiting person on click", &report)
    );
    let violation = report.violation.as_ref().expect("the checker catches it");
    assert_eq!(violation.invariant, rules::WAITERS_LEAVE_ON_EVIDENCE);
    println!("caught in {} steps", violation.trace.steps.len());
}

/// "Nothing more can happen, so the call has ended as unreachable": true
/// in `opens_but_never_answers`, whose only moves are its attempts.
fn ends_unreachable<M: correcto_core::Model<State = ClientState>>(
) -> correcto_core::WorldInvariant<M, Arena> {
    correcto_core::WorldInvariant::quiescent(
        "an attempt loop that never elects ends as unreachable",
        |world: &correcto_core::World<M, Arena>| {
            world
                .machines
                .values()
                .all(|state| ended_with(state, EndReason::RelayUnreachable))
        },
    )
}

/// Candidates that open but never answer: the call gives up after
/// the limit (rule 43), and every world that cannot move on has ended.
#[test]
fn candidates_that_open_but_never_answer_give_up() {
    let scenario = configurations::opens_but_never_answers();
    let started = std::time::Instant::now();
    let report = explore_with::<CallClient>(&scenario, vec![ends_unreachable()]);
    println!(
        "{} ({:.1} s)",
        summary(scenario.name, &report),
        started.elapsed().as_secs_f64()
    );
    assert!(report.passed(), "{report}");
    assert!(report.exhaustive());
    reaches(
        &scenario,
        "two attempts opened, nothing elected, the call ended",
        |state, arena| {
            ended_with(state, EndReason::RelayUnreachable) && arena.attempts_without_election == 2
        },
    );
}

/// The buggy count: an attempt that opened starts it again.
#[test]
fn buggy_client_retries_a_relay_that_opens_but_never_answers_forever() {
    let scenario = configurations::opens_but_never_answers();
    let report = explore::<BuggyCountsOpenedAsReached>(&scenario);
    caught(
        "buggy: an open candidate resets the unreachable count",
        &report,
        rules::GIVES_UP_WHEN_UNREACHABLE,
    );
}

/// A 60 s token held for the 240 s window.
#[test]
fn buggy_client_reuses_a_token_past_its_expiry() {
    let scenario = configurations::single_relay_connect();
    let report = explore::<BuggyIgnoresTokenLifetime>(&scenario);
    caught(
        "buggy: ignores the token's lifetime",
        &report,
        rules::FRESH_TOKENS,
    );
}

/// A failed pick leaves the user muted.
#[test]
fn buggy_client_does_not_fall_back_after_a_failed_switch() {
    let scenario = configurations::device_switches_race_capture_reports();
    let report = explore::<BuggyNoFallbackOnFailedSwitch>(&scenario);
    caught(
        "buggy: no fallback after a failed switch",
        &report,
        rules::FAILED_SWITCH_FALLS_BACK,
    );
}

#[test]
fn a_failed_switch_falls_back_to_the_working_device() {
    let scenario = configurations::device_switches_race_capture_reports();
    reaches(
        &scenario,
        "the picked microphone failed, the working one is back on",
        |state, arena| {
            state.local.microphone.capture == Capture::On
                && state.local.microphone.selected.is_none()
                && arena.budgets.capture_failures == 0
                && arena.microphone.device.is_none()
                && state.local.microphone.start >= 3
                && !arena
                    .microphone
                    .reports
                    .iter()
                    .any(|(start, _)| *start == state.local.microphone.start)
        },
    );
}

/// Rule 28.
#[test]
fn buggy_client_forgets_to_stop_a_device_turned_off() {
    let scenario = configurations::capture_reports_race_the_user();
    let report = explore::<BuggyForgetsToStopCapture>(&scenario);
    caught(
        "buggy: off without a stop",
        &report,
        rules::CAPTURE_MATCHES_DEVICE,
    );
}

/// Rule 31.
#[test]
fn buggy_client_switches_only_the_label() {
    let scenario = configurations::device_switches_race_capture_reports();
    let report = explore::<BuggySwitchesOnlyTheLabel>(&scenario);
    caught(
        "buggy: a switch that changes only the label",
        &report,
        rules::CAPTURE_SETTLES_ON_SELECTED,
    );
}

/// Rule 33.
#[test]
fn buggy_client_makes_host_calls_as_a_guest() {
    let scenario = configurations::host_keys_as_guest();
    let report = explore::<BuggyIgnoresHostRole>(&scenario);
    caught(
        "buggy: host keys work for a guest",
        &report,
        rules::HOST_CALLS_ONLY_AS_HOST,
    );
}

/// Rule 36.
#[test]
fn buggy_client_ends_for_all_when_the_call_failed() {
    let scenario = configurations::host_waiting_room();
    let report = explore::<BuggyEndsForAllOnFailure>(&scenario);
    caught(
        "buggy: a failed end-for-all taken for done",
        &report,
        rules::END_FOR_ALL_ENDS,
    );
}

/// Rule 37.
#[test]
fn buggy_client_keeps_the_waiting_list_after_losing_host() {
    let scenario = configurations::host_waiting_room();
    let report = explore::<BuggyKeepsWaitingListAfterHostLost>(&scenario);
    caught(
        "buggy: the waiting list outlives host-ness",
        &report,
        rules::HOSTING_BOUNDED,
    );
}

/// Rule 39.
#[test]
fn buggy_client_elects_before_the_deadline() {
    let scenario = configurations::two_relay_election();
    let report = explore::<BuggyElectsBeforeDeadline>(&scenario);
    caught(
        "buggy: elects before the deadline",
        &report,
        rules::ELECTION_AT_DEADLINE,
    );
}

/// Rule 41.
#[test]
fn buggy_client_leaves_the_losers_open() {
    let scenario = configurations::two_relay_election();
    let report = explore::<BuggyKeepsLosersOpen>(&scenario);
    caught("buggy: losers left open", &report, rules::LOSERS_CLOSED);
}

/// The browser's payload encryption, switched on: the peer keeps its place
/// while its unreadable media arrives, and its decoder goes to the next tile.
#[test]
fn payload_encryption_we_cannot_read_is_verified() {
    let scenario = configurations::payload_encryption();
    proves(scenario.clone());
    let alice = SessionId(21);
    let bob = SessionId(22);
    reaches(
        &scenario,
        "Alice marked, her decoder handed to Bob's camera",
        move |state, arena| {
            state.peer(alice).is_some_and(|peer| peer.unreadable)
                && arena.decoders.contains(&(bob, StreamKind::Camera))
                && !arena.voices.contains_key(&alice)
        },
    );
    reaches(
        &scenario,
        "Alice kept through three windows by her unreadable media",
        move |state, arena| {
            arena.budgets.liveness_fires == 0
                && state
                    .peer(alice)
                    .is_some_and(|peer| peer.unreadable && peer.missed_windows < 3)
        },
    );
    reaches(
        &scenario,
        "the marked peer left and came back readable",
        move |state, arena| {
            arena.budgets.relay_lefts == 0
                && arena.budgets.relay_joins == 0
                && arena.budgets.key_exchanges == 1
                && [alice, bob]
                    .iter()
                    .all(|session| state.voiced(*session) && arena.voices.contains_key(session))
        },
    );
}

#[test]
fn payload_encryption_with_a_heartbeat_is_verified() {
    let scenario = configurations::payload_encryption_heartbeat();
    proves(scenario.clone());
    let alice = SessionId(21);
    let bob = SessionId(22);
    reaches(
        &scenario,
        "Bob's camera off while Alice is marked: the decoder stays free",
        move |state, arena| {
            state.peer(alice).is_some_and(|peer| peer.unreadable)
                && state.peer(bob).is_some_and(|peer| !peer.media.video)
                && arena.decoders.is_empty()
        },
    );
    reaches(
        &scenario,
        "a readable heartbeat from Alice turned her camera off: she stays marked",
        move |state, arena| {
            arena.budgets.heartbeats == 0
                && state
                    .peer(alice)
                    .is_some_and(|peer| peer.unreadable && !peer.media.video)
        },
    );
}

#[test]
fn buggy_client_decodes_a_peer_it_cannot_read() {
    let scenario = configurations::payload_encryption();
    let report = explore::<BuggyDecodesUnreadablePeers>(&scenario);
    caught(
        "buggy: decodes an unreadable peer",
        &report,
        rules::UNREADABLE_PEER_GETS_NO_DECODER,
    );
}
