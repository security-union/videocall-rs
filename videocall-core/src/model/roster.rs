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

//! Who else is in the call, and who they are.
//!
//! Peers are keyed by relay session, as in the browser: only sessions of
//! ours (`ClientState::own_sessions`) are left out, so our own user on
//! another device is a peer.
//!
//! A peer appears on the relay's PARTICIPANT_JOINED (verified) or on its own
//! traffic (unverified), and goes on PARTICIPANT_LEFT or after three empty
//! liveness windows. Identity binds only from the relay's PARTICIPANT_JOINED
//! and names from meeting-api; what a peer writes about itself never counts.
//!
//! A peer that sends a payload-encryption key packet is unreadable
//! ([`Peer::unreadable`]): it keeps its place, loses its voice and decoders,
//! and its unreadable media keeps it alive. A peer that turns encryption
//! off mid-call stays marked until it leaves (not a supported case): its
//! readable heartbeats then keep it alive and set its flags, but it gets no
//! voice or decoder until it rejoins.

use super::effect::{ApiCall, Effect, Notice};
use super::event::{MediaKind, ParticipantEntry};
use super::state::{Identity, KeyframeAsk, Peer, PeerMedia, SessionId, TimerId, UserId, STREAMS};
use super::{Turn, Variant};

/// A session of ours: never a peer, whoever the relay says it is.
fn is_ours(turn: &Turn, session: SessionId) -> bool {
    if turn.variant == Variant::ForgetsOwnSessions {
        return turn.state.session == Some(session);
    }
    turn.state.is_own_session(session)
}

/// Adds an unverified peer for `session`, sending `media` as far as we
/// know, unless the roster is full. Its voice starts muted unless its mic is
/// known to be on. True if it is there now.
fn ensure_peer(turn: &mut Turn, session: SessionId, media: PeerMedia) -> bool {
    if turn.state.roster.contains_key(&session) {
        return true;
    }
    if turn.state.roster.len() >= usize::from(turn.state.config.limits.max_peers) {
        return false;
    }
    turn.state
        .roster
        .insert(session, Peer::new(Identity::Unverified, media));
    turn.emit(Effect::AddVoice {
        session,
        muted: !media.audio,
    });
    true
}

/// Removes a peer and everything we run for it: both decoders, the voice,
/// both keyframe cooldowns, its place on screen and on stage.
pub(super) fn forget_peer(turn: &mut Turn, session: SessionId) {
    let Some(peer) = turn.state.roster.remove(&session) else {
        return;
    };
    for stream in STREAMS {
        if peer.stream(stream).slot.is_running() {
            turn.emit(Effect::StopVideoDecoder { session, stream });
        }
    }
    if !peer.unreadable {
        turn.emit(Effect::RemoveVoice { session });
    }
    for stream in STREAMS {
        turn.cancel(TimerId::KeyframeRequest(session, stream));
    }
    turn.state.visible.retain(|shown| *shown != session);
    if turn.state.stage == Some(session) {
        turn.state.stage = None;
    }
}

pub(super) fn on_participant_joined(
    turn: &mut Turn,
    session: SessionId,
    user_id: &UserId,
    display_name: Option<&str>,
) {
    // Only our own sessions are left out. Our user on another device (a
    // browser tab, a phone) is a peer like any other, as in the browser.
    if session.0 == 0 || is_ours(turn, session) {
        return;
    }
    if turn.variant == Variant::HidesOwnUserDevices && turn.state.own_user.as_ref() == Some(user_id)
    {
        return;
    }
    if !ensure_peer(turn, session, PeerMedia::default()) {
        return;
    }
    let Some(peer) = turn.state.roster.get_mut(&session) else {
        return;
    };
    let kept_name = match &peer.identity {
        Identity::Verified {
            user_id: known,
            display_name,
        } if known == user_id => display_name.clone(),
        _ => None,
    };
    let display_name = display_name.map(str::to_string).or(kept_name);
    let nameless = display_name.is_none();
    peer.identity = Identity::Verified {
        user_id: user_id.clone(),
        display_name,
    };
    peer.seen_this_window = true;
    if nameless && !turn.state.participant_list_in_flight {
        turn.state.participant_list_in_flight = true;
        turn.emit(Effect::MeetingApi(ApiCall::ListParticipants));
    }
}

pub(super) fn on_participant_left(turn: &mut Turn, session: SessionId) {
    forget_peer(turn, session);
}

pub(super) fn on_heartbeat(turn: &mut Turn, session: SessionId, media: PeerMedia, speaking: bool) {
    if !turn.state.phase.is_in_call()
        || is_ours(turn, session)
        || !ensure_peer(turn, session, media)
    {
        return;
    }
    let Some(peer) = turn.state.roster.get_mut(&session) else {
        return;
    };
    let audio_changed = peer.media.audio != media.audio;
    peer.media = media;
    peer.speaking = speaking;
    peer.seen_this_window = true;
    peer.heard_heartbeat = true;
    if audio_changed && !peer.unreadable {
        turn.emit(Effect::MuteVoice {
            session,
            muted: !media.audio,
        });
    }
}

/// The media a peer is seen sending, as flags.
fn seen_media(kind: MediaKind) -> PeerMedia {
    PeerMedia {
        audio: kind == MediaKind::Audio,
        video: kind == MediaKind::Video,
        screen: kind == MediaKind::Screen,
    }
}

/// Media of `kind` arrived from `session`. Until its first heartbeat that
/// kind counts as on (as the browser does); after, its heartbeats decide.
pub(super) fn on_media_seen(turn: &mut Turn, session: SessionId, kind: MediaKind) {
    if !turn.state.phase.is_in_call()
        || is_ours(turn, session)
        || !ensure_peer(turn, session, seen_media(kind))
    {
        return;
    }
    let Some(peer) = turn.state.roster.get_mut(&session) else {
        return;
    };
    peer.seen_this_window = true;
    if peer.heard_heartbeat {
        return;
    }
    let unmuted = kind == MediaKind::Audio && !peer.media.audio && !peer.unreadable;
    match kind {
        MediaKind::Audio => peer.media.audio = true,
        MediaKind::Video => peer.media.video = true,
        MediaKind::Screen => peer.media.screen = true,
    }
    if unmuted {
        turn.emit(Effect::MuteVoice {
            session,
            muted: false,
        });
    }
}

/// A key-exchange packet from `session`: it uses payload encryption we
/// cannot read. Marks it (adding it, unverified and without a voice, if it
/// is new), removes its voice, and drops its keyframe requests; the
/// decoders go at the end of the step ([`super::video::reconcile`]). The
/// first such peer in a call gets a notice. Nothing is sent back.
pub(super) fn on_key_exchange(turn: &mut Turn, session: SessionId) {
    if !turn.state.phase.is_in_call() || is_ours(turn, session) {
        return;
    }
    let had_voice = match turn.state.roster.get(&session) {
        Some(peer) if peer.unreadable => {
            // Both key packets of one exchange, or a repeat: already known.
            if let Some(peer) = turn.state.roster.get_mut(&session) {
                peer.seen_this_window = true;
            }
            return;
        }
        Some(_) => true,
        None => {
            if turn.state.roster.len() >= usize::from(turn.state.config.limits.max_peers) {
                return;
            }
            turn.state.roster.insert(
                session,
                Peer::new(Identity::Unverified, PeerMedia::default()),
            );
            false
        }
    };
    let Some(peer) = turn.state.roster.get_mut(&session) else {
        return;
    };
    peer.unreadable = true;
    peer.seen_this_window = true;
    for stream in STREAMS {
        peer.stream_mut(stream).keyframe_ask = KeyframeAsk::Idle;
    }
    if had_voice {
        turn.emit(Effect::RemoveVoice { session });
    }
    for stream in STREAMS {
        turn.cancel(TimerId::KeyframeRequest(session, stream));
    }
    if !turn.state.unreadable_noticed {
        turn.state.unreadable_noticed = true;
        turn.notice(Notice::PeerUnreadable(session));
    }
}

/// Media that does not parse arrived from `session`: it is heard from if
/// it is a peer we know is unreadable, and nothing otherwise.
pub(super) fn on_unreadable_media_seen(turn: &mut Turn, session: SessionId) {
    if !turn.state.phase.is_in_call() || is_ours(turn, session) {
        return;
    }
    if let Some(peer) = turn.state.roster.get_mut(&session) {
        if peer.unreadable {
            peer.seen_this_window = true;
        }
    }
}

/// Names from meeting-api, for peers the relay already bound to a user id.
pub(super) fn on_participants(turn: &mut Turn, entries: &[ParticipantEntry]) {
    if !turn.state.participant_list_in_flight {
        return;
    }
    turn.state.participant_list_in_flight = false;
    for peer in turn.state.roster.values_mut() {
        if let Identity::Verified {
            user_id,
            display_name: display_name @ None,
        } = &mut peer.identity
        {
            if let Some(entry) = entries.iter().find(|entry| entry.user_id == *user_id) {
                *display_name = Some(entry.display_name.clone());
            }
        }
    }
}

/// End of a liveness window: count the silent, drop the long silent.
pub(super) fn on_liveness(turn: &mut Turn) {
    if !matches!(
        turn.state.phase,
        super::CallPhase::Connected | super::CallPhase::Reconnecting
    ) {
        return;
    }
    let mut gone = Vec::new();
    for (session, peer) in turn.state.roster.iter_mut() {
        if peer.seen_this_window {
            peer.missed_windows = 0;
        } else {
            peer.missed_windows = peer.missed_windows.saturating_add(1);
        }
        peer.seen_this_window = false;
        if peer.missed_windows >= 3 {
            gone.push(*session);
        }
    }
    for session in gone {
        forget_peer(turn, session);
    }
    let window = turn.state.config.durations.liveness_window_ms;
    turn.arm(TimerId::Liveness, window);
}

#[cfg(test)]
mod tests {
    use crate::check::environment::environment;
    use crate::check::{advance, configurations, initial_world};
    use crate::model::{
        CallClient, ClientState, ConnectionId, Effect, Event, MediaKind, Origin, RelayMessage,
        SessionId, StreamKind, UiCommand, UserId,
    };
    // `connected()` comes from roster_lifecycle, whose roster has one seat.
    use correcto_core::Model;

    const OUR_SESSION: SessionId = SessionId(100);
    /// The same account in a browser tab: another session of our user.
    const OUR_BROWSER_TAB: SessionId = SessionId(30);

    fn me() -> UserId {
        UserId::new(configurations::ME)
    }

    /// Connected on #0 as session 100, admitted as `ME`.
    fn connected() -> ClientState {
        let world = initial_world::<CallClient>(&configurations::roster_lifecycle());
        let state = world.machines.values().next().expect("the client").clone();
        assert_eq!(state.session, Some(OUR_SESSION));
        assert_eq!(state.own_user.as_ref(), Some(&me()));
        state
    }

    fn relay(origin: Origin, message: RelayMessage) -> Event {
        Event::Relay {
            connection: ConnectionId(0),
            origin,
            message,
        }
    }

    fn joined(session: SessionId, user_id: UserId) -> Event {
        relay(
            Origin::FromRelay,
            RelayMessage::ParticipantJoined {
                session,
                user_id,
                display_name: Some("Me (browser)".into()),
            },
        )
    }

    fn heartbeat(session: SessionId, video: bool) -> Event {
        relay(
            Origin::FromParticipant(session),
            RelayMessage::Heartbeat {
                claimed_user: me(),
                audio: true,
                video,
                screen: false,
                speaking: false,
            },
        )
    }

    fn apply(state: ClientState, event: &Event) -> (ClientState, Vec<Effect>) {
        let step = CallClient::step(&state, event);
        (step.state, step.effects)
    }

    #[test]
    fn our_user_in_another_session_is_an_ordinary_peer() {
        // What the browser does: peers are keyed by session, and only our
        // own session is left out. Our account in a browser tab is a peer.
        let (state, effects) = apply(connected(), &joined(OUR_BROWSER_TAB, me()));
        let peer = state
            .peer(OUR_BROWSER_TAB)
            .expect("our browser tab is a peer");
        assert_eq!(peer.verified_user(), Some(&me()));
        assert!(effects.contains(&Effect::AddVoice {
            session: OUR_BROWSER_TAB,
            muted: true,
        }));
        assert!(!state.is_own_session(OUR_BROWSER_TAB));

        let (state, effects) = apply(state, &heartbeat(OUR_BROWSER_TAB, true));
        assert!(effects.contains(&Effect::MuteVoice {
            session: OUR_BROWSER_TAB,
            muted: false,
        }));
        let peer = state.peer(OUR_BROWSER_TAB).expect("still a peer");
        assert!(peer.media.audio && peer.media.video && peer.heard_heartbeat);

        let show = Event::Ui(UiCommand::SetVisible(vec![OUR_BROWSER_TAB]));
        let (state, effects) = apply(state, &show);
        assert!(effects.contains(&Effect::StartVideoDecoder {
            session: OUR_BROWSER_TAB,
            stream: StreamKind::Camera,
        }));
        assert_eq!(state.roster.len(), 1, "counted in the call");
    }

    #[test]
    fn our_user_in_another_session_is_a_peer_from_its_traffic_alone() {
        let (state, effects) = apply(connected(), &heartbeat(OUR_BROWSER_TAB, false));
        assert!(state.peer(OUR_BROWSER_TAB).is_some());
        assert!(effects.contains(&Effect::AddVoice {
            session: OUR_BROWSER_TAB,
            muted: false,
        }));
        assert!(state
            .peer(OUR_BROWSER_TAB)
            .is_some_and(|peer| peer.media.audio));
        let seen = Event::MediaSeen {
            session: OUR_BROWSER_TAB,
            kind: MediaKind::Audio,
        };
        let (state, effects) = apply(connected(), &seen);
        assert!(state.peer(OUR_BROWSER_TAB).is_some());
        assert!(effects.contains(&Effect::AddVoice {
            session: OUR_BROWSER_TAB,
            muted: false,
        }));
    }

    #[test]
    fn our_own_session_is_never_a_peer() {
        let state = connected();
        for event in [
            joined(OUR_SESSION, me()),
            heartbeat(OUR_SESSION, true),
            Event::MediaSeen {
                session: OUR_SESSION,
                kind: MediaKind::Audio,
            },
        ] {
            let (after, effects) = apply(state.clone(), &event);
            assert!(after.roster.is_empty(), "{event:?}");
            assert!(effects.is_empty(), "{event:?}: {effects:?}");
        }
        assert!(state.is_own_session(OUR_SESSION));
    }

    const ALICE: SessionId = SessionId(21);

    fn key_exchange(session: SessionId) -> Event {
        relay(
            Origin::FromParticipant(session),
            RelayMessage::PayloadKeyExchange,
        )
    }

    fn liveness(state: &ClientState) -> Event {
        Event::TimerFired {
            timer: crate::model::TimerId::Liveness,
            generation: *state
                .timers
                .armed
                .get(&crate::model::TimerId::Liveness)
                .expect("liveness armed"),
        }
    }

    /// Alice announced, on camera with her mic on, shown and decoding.
    fn alice_decoding() -> ClientState {
        let alice = UserId::new("alice@example.com");
        let (state, _) = apply(connected(), &joined(ALICE, alice.clone()));
        let (state, _) = apply(
            state,
            &relay(
                Origin::FromParticipant(ALICE),
                RelayMessage::Heartbeat {
                    claimed_user: alice,
                    audio: true,
                    video: true,
                    screen: false,
                    speaking: false,
                },
            ),
        );
        let (state, _) = apply(state, &Event::Ui(UiCommand::SetVisible(vec![ALICE])));
        assert_eq!(state.running_decoders(), 1);
        assert!(state.voiced(ALICE));
        state
    }

    #[test]
    fn a_key_exchange_marks_the_peer_unreadable_and_stops_its_media() {
        let (state, effects) = apply(alice_decoding(), &key_exchange(ALICE));
        let peer = state.peer(ALICE).expect("still a peer");
        assert!(peer.unreadable);
        assert!(!state.voiced(ALICE));
        assert!(effects.contains(&Effect::RemoveVoice { session: ALICE }));
        assert!(effects.contains(&Effect::StopVideoDecoder {
            session: ALICE,
            stream: StreamKind::Camera,
        }));
        assert_eq!(state.running_decoders(), 0);
        assert!(effects.contains(&Effect::Ui(crate::model::UiDelta::Notice(
            crate::model::Notice::PeerUnreadable(ALICE)
        ))));
        // A second key packet (an AES_KEY after the RSA_PUB_KEY) changes
        // nothing and says nothing again.
        let (again, effects) = apply(state.clone(), &key_exchange(ALICE));
        assert_eq!(again.peer(ALICE), state.peer(ALICE));
        assert!(effects.is_empty(), "{effects:?}");
        // A readable heartbeat it may still send does not bring a voice back.
        let (state, effects) = apply(again, &heartbeat(ALICE, true));
        assert!(!effects.iter().any(|effect| matches!(
            effect,
            Effect::AddVoice { .. } | Effect::MuteVoice { .. } | Effect::StartVideoDecoder { .. }
        )));
        assert!(state.peer(ALICE).is_some_and(|peer| peer.unreadable));
    }

    #[test]
    fn a_key_exchange_from_a_new_session_adds_it_without_a_voice() {
        let (state, effects) = apply(connected(), &key_exchange(ALICE));
        let peer = state.peer(ALICE).expect("a peer");
        assert!(peer.unreadable && peer.identity == crate::model::Identity::Unverified);
        assert!(!effects
            .iter()
            .any(|effect| matches!(effect, Effect::AddVoice { .. })));
        // Never from our own session.
        let (state, effects) = apply(connected(), &key_exchange(OUR_SESSION));
        assert!(state.roster.is_empty() && effects.is_empty());
    }

    #[test]
    fn unreadable_media_keeps_an_unreadable_peer_alive_and_silence_still_removes_it() {
        let (mut state, _) = apply(alice_decoding(), &key_exchange(ALICE));
        // Encrypted media every window: never stale, never removed.
        for _ in 0..5 {
            let seen = Event::UnreadableMediaSeen { session: ALICE };
            state = apply(state, &seen).0;
            state = apply(state.clone(), &liveness(&state)).0;
            let peer = state.peer(ALICE).expect("kept");
            assert_eq!(peer.missed_windows, 0);
        }
        // Then it goes silent: removed after three windows, as anyone.
        for _ in 0..3 {
            state = apply(state.clone(), &liveness(&state)).0;
        }
        assert!(state.peer(ALICE).is_none());
    }

    #[test]
    fn unreadable_media_alone_never_marks_or_adds_a_peer() {
        // Garbage from a session is no evidence of encryption.
        let seen = Event::UnreadableMediaSeen { session: ALICE };
        let (state, effects) = apply(connected(), &seen);
        assert!(state.roster.is_empty() && effects.is_empty());
        let (state, effects) = apply(alice_decoding(), &seen);
        assert!(state.peer(ALICE).is_some_and(|peer| !peer.unreadable));
        assert!(effects.is_empty(), "{effects:?}");
    }

    #[test]
    fn the_mark_clears_only_when_the_peer_leaves() {
        let (state, _) = apply(alice_decoding(), &key_exchange(ALICE));
        let left = relay(
            Origin::FromRelay,
            RelayMessage::ParticipantLeft { session: ALICE },
        );
        let (state, effects) = apply(state, &left);
        assert!(state.peer(ALICE).is_none());
        assert!(
            !effects.contains(&Effect::RemoveVoice { session: ALICE }),
            "it had no voice"
        );
        let (state, effects) = apply(state, &joined(ALICE, UserId::new("alice@example.com")));
        assert!(state.peer(ALICE).is_some_and(|peer| !peer.unreadable));
        assert!(effects.contains(&Effect::AddVoice {
            session: ALICE,
            muted: true,
        }));
    }

    #[test]
    fn a_session_we_hold_on_another_connection_is_never_a_peer() {
        // Two candidate connections, each with its own relay session: the
        // relay lists the sibling to whichever joined later, and after a
        // re-election our old session's in-flight media still arrives.
        // Both are us; playing them would echo our own voice back.
        let scenario = configurations::two_relay_election();
        let environment = environment::<CallClient>(scenario.cast.clone());
        let mut world = initial_world::<CallClient>(&scenario);
        for label in [
            "meeting-api FetchToken { request: 1 } answers Token { request: 1, outcome: Ok {",
            "connection #0 opens",
            "connection #1 opens",
            "relay assigns session 100 on #0",
            "relay assigns session 101 on #1",
            "rtt on #0 = 20 ms",
            "rtt on #1 = 200 ms",
            // Several candidates: decided at the deadline, like the browser.
            "timer Election",
        ] {
            world = advance(&environment, &world, label);
        }
        let state = world.machines.values().next().expect("the client").clone();
        assert_eq!(state.session, Some(OUR_SESSION), "#0 elected");
        let sibling = SessionId(101);
        assert!(state.is_own_session(sibling));
        for event in [
            joined(sibling, me()),
            heartbeat(sibling, true),
            Event::MediaSeen {
                session: sibling,
                kind: MediaKind::Audio,
            },
        ] {
            let (after, effects) = apply(state.clone(), &event);
            assert!(after.roster.is_empty(), "{event:?}");
            assert!(effects.is_empty(), "{event:?}: {effects:?}");
        }
        assert!(!state.is_own_session(OUR_BROWSER_TAB));
    }
}
