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

//! Video slots: which peer streams get a decoder, and keyframe requests
//! for them.
//!
//! A peer has two video streams, its camera and its screen share, with one
//! lifecycle ([`VideoSlot`]) and one keyframe cooldown each. The UI shows
//! camera tiles in screen order (`SetVisible`) and at most one share on
//! stage (`SetStage`). Decoders go to the first `max_decoders` shown
//! streams the peer sends, the share on stage first (see
//! [`ClientState::decoder_choice`]). A freed decoder goes to the next such
//! stream; reordering the screen moves decoders with it.

use super::effect::{Delivery, Effect, Notice, Outbound};
use super::event::{DecoderReport, StreamKind};
#[cfg(doc)]
use super::state::ClientState;
use super::state::{
    keyframe_cooldown_ms, KeyframeAsk, SessionId, TimerId, VideoSlot, KEYFRAME_BACKOFF_STEPS,
    STREAMS,
};
use super::{Turn, Variant};
use std::collections::BTreeSet;

pub(super) fn set_visible(turn: &mut Turn, sessions: &[SessionId]) {
    if turn.state.phase.is_finishing() {
        return;
    }
    // Only sessions we know, each once, first place wins; the UI learns
    // sessions from our deltas.
    let mut seen = BTreeSet::new();
    turn.state.visible = sessions
        .iter()
        .copied()
        .filter(|session| turn.state.roster.contains_key(session) && seen.insert(*session))
        .collect();
}

pub(super) fn set_stage(turn: &mut Turn, session: Option<SessionId>) {
    if turn.state.phase.is_finishing() {
        return;
    }
    turn.state.stage = session.filter(|session| turn.state.roster.contains_key(session));
}

/// Level rule, run at the end of every step: decoders follow what is shown,
/// what each peer sends and the budget. Stops come before starts, so the
/// budget holds at every effect.
pub(super) fn reconcile(turn: &mut Turn) {
    let chosen: BTreeSet<(SessionId, StreamKind)> =
        if turn.variant == Variant::DecodesUnreadablePeers {
            // The bug: the choice as if every peer were readable.
            let mut readable = turn.state.clone();
            for peer in readable.roster.values_mut() {
                peer.unreadable = false;
            }
            readable.decoder_choice().into_iter().collect()
        } else {
            turn.state.decoder_choice().into_iter().collect()
        };
    let sessions: Vec<SessionId> = turn.state.roster.keys().copied().collect();
    let mut starts = Vec::new();
    for session in &sessions {
        for stream in STREAMS {
            let shown = turn.state.shows(*session, stream);
            let variant = turn.variant;
            let Some(peer) = turn.state.roster.get_mut(session) else {
                continue;
            };
            // An unreadable peer's streams are as good as off here.
            let readable = !peer.unreadable || variant == Variant::DecodesUnreadablePeers;
            let sends = readable && peer.media.sends(stream);
            let slot = &mut peer.stream_mut(stream).slot;
            if variant == Variant::KeepsScreenDecoderAfterShareEnds
                && stream == StreamKind::Screen
                && shown
                && slot.is_running()
            {
                // The bug: only the stage is checked, not the share.
                continue;
            }
            let next = if !(shown && sends) {
                VideoSlot::None
            } else if slot.is_undecodable() {
                *slot
            } else if chosen.contains(&(*session, stream)) {
                if !slot.is_running() {
                    starts.push((*session, stream));
                }
                continue;
            } else {
                VideoSlot::PausedOverBudget
            };
            let was_running = slot.is_running();
            *slot = next;
            if was_running {
                turn.effects.push(Effect::StopVideoDecoder {
                    session: *session,
                    stream,
                });
            }
        }
    }
    for (session, stream) in starts {
        if let Some(peer) = turn.state.roster.get_mut(&session) {
            let video = peer.stream_mut(stream);
            video.slot = VideoSlot::Wanted;
            video.backoff = 0;
        }
        turn.emit(Effect::StartVideoDecoder { session, stream });
    }
}

pub(super) fn on_decoder(
    turn: &mut Turn,
    session: SessionId,
    stream: StreamKind,
    report: DecoderReport,
) {
    let Some(peer) = turn.state.roster.get_mut(&session) else {
        return;
    };
    let video = peer.stream_mut(stream);
    if !video.slot.is_running() {
        return;
    }
    match report {
        DecoderReport::FirstFrame => {
            if turn.variant == Variant::StaysWaitingAfterPicture
                && video.slot == VideoSlot::WaitingKeyframe
            {
                return;
            }
            video.slot = VideoSlot::Decoding;
            if video.keyframe_ask == (KeyframeAsk::Cooling { again: true }) {
                video.keyframe_ask = KeyframeAsk::Cooling { again: false };
            }
        }
        DecoderReport::NeedKeyframe | DecoderReport::Failing => {
            video.slot = VideoSlot::WaitingKeyframe;
            // A plain gap starts the back-off over; a failure in a row
            // doubles the cooldown of the next ask (see `ask_for_keyframe`).
            video.backoff = if report == DecoderReport::Failing {
                (video.backoff + 1).min(KEYFRAME_BACKOFF_STEPS)
            } else {
                0
            };
            if video.keyframe_ask == KeyframeAsk::Idle {
                ask_for_keyframe(turn, session, stream);
            } else {
                video.keyframe_ask = KeyframeAsk::Cooling { again: true };
            }
        }
        DecoderReport::Undecodable => {
            video.slot = VideoSlot::Undecodable;
            turn.emit(Effect::StopVideoDecoder { session, stream });
        }
        DecoderReport::Vp8 => {
            video.slot = VideoSlot::Vp8;
            turn.emit(Effect::StopVideoDecoder { session, stream });
            if !turn.state.vp8_noticed {
                turn.state.vp8_noticed = true;
                turn.notice(Notice::PeerVp8(session));
            }
        }
    }
}

/// Sends a KEYFRAME_REQUEST for one stream, but only to a peer the relay
/// bound to a user id (the packet names one) whose media we can read, only
/// on the activated elected connection, and at most once per cooldown per
/// stream.
fn ask_for_keyframe(turn: &mut Turn, session: SessionId, stream: StreamKind) {
    let ignores_mark = turn.variant == Variant::DecodesUnreadablePeers;
    let Some(target_user) = turn
        .state
        .roster
        .get(&session)
        .filter(|peer| ignores_mark || !peer.unreadable)
        .and_then(|peer| peer.verified_user().cloned())
    else {
        return;
    };
    if !turn.state.has_activated_elected() {
        return;
    }
    let Some(connection) = turn.state.elected else {
        return;
    };
    let named = if turn.variant == Variant::AsksCameraForEveryKeyframe {
        // The bug: the request always names the camera.
        StreamKind::Camera
    } else {
        stream
    };
    turn.send(
        connection,
        Outbound::KeyframeRequest {
            session,
            target_user,
            stream: named,
        },
        Delivery::Reliable,
    );
    let mut level = 0;
    if let Some(peer) = turn.state.roster.get_mut(&session) {
        let video = peer.stream_mut(stream);
        video.keyframe_ask = KeyframeAsk::Cooling { again: false };
        level = video.backoff;
    }
    if turn.variant == Variant::IgnoresKeyframeBackoff {
        // The bug: every ask cools down for the base time.
        level = 0;
    }
    let durations = &turn.state.config.durations;
    let cooldown = keyframe_cooldown_ms(
        durations.keyframe_request_ms,
        durations.keyframe_request_max_ms,
        level,
    );
    turn.arm(TimerId::KeyframeRequest(session, stream), cooldown);
}

pub(super) fn on_keyframe_request_timer(turn: &mut Turn, session: SessionId, stream: StreamKind) {
    let Some(peer) = turn.state.roster.get_mut(&session) else {
        return;
    };
    let video = peer.stream_mut(stream);
    let again = video.keyframe_ask == (KeyframeAsk::Cooling { again: true })
        && video.slot == VideoSlot::WaitingKeyframe;
    video.keyframe_ask = KeyframeAsk::Idle;
    if again {
        ask_for_keyframe(turn, session, stream);
    }
}

#[cfg(test)]
mod tests {
    use crate::check::{configurations, initial_world};
    use crate::model::{
        CallClient, ClientState, ConnectionId, DecoderReport, Delivery, Effect, Event, Origin,
        Outbound, RelayMessage, SessionId, StreamKind, TimerId, UiCommand, UserId, VideoSlot,
    };
    use correcto_core::Model;

    const ALICE: SessionId = SessionId(21);
    const BOB: SessionId = SessionId(22);

    /// Alice and Bob on camera and shown, two decoders, both cameras decoding.
    fn two_cameras() -> ClientState {
        let world = initial_world::<CallClient>(&configurations::screen_share());
        let state = world.machines.values().next().expect("the client").clone();
        assert_eq!(state.running_decoders(), 2);
        state
    }

    fn apply(state: ClientState, event: Event) -> (ClientState, Vec<Effect>) {
        let step = CallClient::step(&state, &event);
        (step.state, step.effects)
    }

    fn alice_shares(on: bool) -> Event {
        Event::Relay {
            connection: ConnectionId(0),
            origin: Origin::FromParticipant(ALICE),
            message: RelayMessage::Heartbeat {
                claimed_user: UserId::new("alice@example.com"),
                audio: false,
                video: true,
                screen: on,
                speaking: false,
            },
        }
    }

    fn decoder(session: SessionId, stream: StreamKind) -> (SessionId, StreamKind) {
        (session, stream)
    }

    #[test]
    fn a_share_on_stage_takes_a_decoder_first_and_asks_for_its_own_keyframe() {
        let (state, effects) = apply(two_cameras(), alice_shares(true));
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::StartVideoDecoder { .. })),
            "not on stage: nothing decoded yet"
        );
        let (state, effects) = apply(state, Event::Ui(UiCommand::SetStage(Some(ALICE))));
        // Stops before starts: the budget holds at every effect.
        let stop = Effect::StopVideoDecoder {
            session: BOB,
            stream: StreamKind::Camera,
        };
        let start = Effect::StartVideoDecoder {
            session: ALICE,
            stream: StreamKind::Screen,
        };
        let at = |wanted: &Effect| effects.iter().position(|effect| effect == wanted);
        assert!(
            at(&stop) < at(&start) && at(&start).is_some(),
            "{effects:?}"
        );
        assert_eq!(
            state.decoder_choice(),
            [
                decoder(ALICE, StreamKind::Screen),
                decoder(ALICE, StreamKind::Camera)
            ]
        );
        let bob = state.peer(BOB).expect("bob");
        assert_eq!(bob.camera.slot, VideoSlot::PausedOverBudget);

        let need = Event::Decoder {
            session: ALICE,
            stream: StreamKind::Screen,
            report: DecoderReport::NeedKeyframe,
        };
        let (state, effects) = apply(state, need.clone());
        assert!(effects.contains(&Effect::Send {
            connection: ConnectionId(0),
            packet: Outbound::KeyframeRequest {
                session: ALICE,
                target_user: UserId::new("alice@example.com"),
                stream: StreamKind::Screen,
            },
            delivery: Delivery::Reliable,
        }));
        assert!(state
            .timers
            .is_armed(TimerId::KeyframeRequest(ALICE, StreamKind::Screen)));
        // The camera's cooldown is its own: a camera request still goes out.
        let camera_need = Event::Decoder {
            session: ALICE,
            stream: StreamKind::Camera,
            report: DecoderReport::NeedKeyframe,
        };
        let (state, effects) = apply(state, camera_need);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Send {
                packet: Outbound::KeyframeRequest {
                    stream: StreamKind::Camera,
                    ..
                },
                ..
            }
        )));
        // A second screen need inside the cooldown waits for the timer.
        let (_, effects) = apply(state, need);
        assert!(!effects
            .iter()
            .any(|effect| matches!(effect, Effect::Send { .. })));
    }

    #[test]
    fn a_share_that_stops_frees_its_decoder_and_a_sharer_who_leaves_takes_the_stage_along() {
        let (state, _) = apply(two_cameras(), alice_shares(true));
        let (state, _) = apply(state, Event::Ui(UiCommand::SetStage(Some(ALICE))));
        let (stopped, effects) = apply(state.clone(), alice_shares(false));
        assert!(effects.contains(&Effect::StopVideoDecoder {
            session: ALICE,
            stream: StreamKind::Screen,
        }));
        assert!(effects.contains(&Effect::StartVideoDecoder {
            session: BOB,
            stream: StreamKind::Camera,
        }));
        assert_eq!(stopped.stage, Some(ALICE), "the stage is the UI's");
        let alice = stopped.peer(ALICE).expect("alice");
        assert_eq!(alice.screen.slot, VideoSlot::None);

        let left = Event::Relay {
            connection: ConnectionId(0),
            origin: Origin::FromRelay,
            message: RelayMessage::ParticipantLeft { session: ALICE },
        };
        let (state, effects) = apply(state, left);
        for stream in [StreamKind::Screen, StreamKind::Camera] {
            assert!(effects.contains(&Effect::StopVideoDecoder {
                session: ALICE,
                stream,
            }));
        }
        assert_eq!(state.stage, None);
        assert_eq!(
            state.decoder_choice(),
            [decoder(BOB, StreamKind::Camera)],
            "the freed decoder goes to Bob"
        );
    }

    #[test]
    fn the_stage_ignores_strangers() {
        let (state, _) = apply(
            two_cameras(),
            Event::Ui(UiCommand::SetStage(Some(SessionId(999)))),
        );
        assert_eq!(state.stage, None);
    }
}
