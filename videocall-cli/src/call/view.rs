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

//! The terminal's view of a call: the core's state and UI deltas, plus the
//! driver's measurements, written into the screen's slots
//! ([`CallScreen`]). Presentation only; every decision was made before this
//! sees it. Every write goes through `Slot::set`, which drops a write that
//! changes nothing, so a heartbeat that changes nothing visible wakes
//! nobody.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use tracing::info;
use videocall_core::model::{
    CallPhase, Capture, ClientState, EndReason, Notice, SessionId, UiDelta,
};
use videocall_core::view::{
    Choices, Connection, DeviceState, Devices, HostView, Link, Local, Me, PeerIdentity, PeerStats,
    PeerView, Phase, Slot,
};

use super::screen::{CallScreen, PeerMeters};
use super::tui::{label, text};
use crate::driver::{Measurements, Observer};
use crate::session;

/// Footer notices fade after this many milliseconds.
pub const NOTICE_TTL_MS: u64 = 5_000;
/// Shown for a session the relay has not announced: its `user_id` is
/// whatever the sender typed, so no name is looked up for it.
pub const UNVERIFIED_NAME: &str = "Unverified participant";
/// Driver ticks between stats writes: about once a second.
const STATS_EVERY: u32 = 10;

/// Writes a call into a [`CallScreen`]'s slots.
pub struct View {
    screen: CallScreen,
    /// Peers in the order the core added them; never reordered.
    order: Vec<SessionId>,
    /// The devices as configured, and which failed last time.
    mic_failed: bool,
    cam_failed: bool,
    ticks: u32,
    /// The `--url` list, to name the elected relay's host.
    relays: Option<crate::relays::Relays>,
}

impl View {
    /// A view writing into `screen`.
    pub fn new(screen: CallScreen) -> Self {
        Self {
            screen,
            order: Vec::new(),
            mic_failed: false,
            cam_failed: false,
            ticks: 0,
            relays: None,
        }
    }

    /// Names the elected relay from `relays` in the `link` slot.
    pub fn with_relays(mut self, relays: crate::relays::Relays) -> Self {
        self.relays = Some(relays);
        self
    }

    /// The elected connection's transport and relay host, once activated.
    fn route(&self, state: &ClientState) -> Option<videocall_core::view::Route> {
        let (_, connection) = state.elected_connection()?;
        if !connection.activated {
            return None;
        }
        let candidate = videocall_core::model::Candidate {
            relay: connection.relay,
            transport: connection.transport,
        };
        let host = self
            .relays
            .as_ref()
            .and_then(|relays| relays.host(candidate))
            .unwrap_or_else(|| format!("relay {}", connection.relay.0));
        Some(videocall_core::view::Route {
            transport: connection.transport,
            host: host.into(),
        })
    }

    /// A footer line (sanitized: some of it comes from the network).
    pub fn notice(&mut self, message: &str) {
        let message = text::sanitize(message, text::MAX_NOTICE_GRAPHEMES);
        info!("notice: {message}");
        let notices = &self.screen.slots.notices;
        notices.set(notices.get().with(Arc::from(message), now_ms()));
    }

    /// Writes the slots from `state`. Per-peer slots are refreshed for
    /// every peer when `changed` is `None` (the tick), else only for the
    /// sessions a step changed: a step in a large call touches one or two
    /// peers, and the core already compared every peer to find them.
    fn publish(
        &mut self,
        state: &ClientState,
        measure: &Measurements,
        stats: bool,
        changed: Option<&[SessionId]>,
    ) {
        let slots = &self.screen.slots;
        let meeting_id = self.screen.meeting_id.clone();
        slots.me.set(Me::of(state));
        let mut connection = slots.connection.get();
        if let Some(phase) = phase(state, &meeting_id, measure.failure.as_deref()) {
            if phase == Phase::Connected && connection.connected_at_ms.is_none() {
                connection.connected_at_ms = Some(now_ms());
            }
            connection.phase = phase;
        }
        let ended = matches!(connection.phase, Phase::Ended { .. });
        slots.connection.set(Connection { ..connection });
        let link = if ended {
            Link::default()
        } else {
            Link::on(measure.rtt_ms, self.route(state))
        };
        slots.link.set(link);
        let local = Local::of(state);
        slots.local.set(local);
        let (mic, cam) = (&state.local.microphone, &state.local.camera);
        self.mic_failed &= mic.capture != Capture::On;
        self.cam_failed &= cam.capture != Capture::On;
        let device = |available: bool, failed: bool| match (available, failed) {
            (false, _) => DeviceState::Unavailable,
            (true, true) => DeviceState::Failed,
            (true, false) => DeviceState::Available,
        };
        slots.devices.set(Devices {
            mic: device(mic.available, self.mic_failed),
            cam: device(cam.available, self.cam_failed),
        });
        slots.choices.set(Choices::of(state));
        let level = if local.mic_on { measure.mic_level } else { 0.0 };
        self.screen
            .mic_level
            .store(level.to_bits(), Ordering::Relaxed);
        let order: &[SessionId] = if ended { &[] } else { &self.order };
        let meters = |session: SessionId| meters(measure, session);
        slots.set_roster(&self.screen.backend, order, state, meters);
        let peers = slots.peers.get();
        let refresh: Box<dyn Iterator<Item = (&SessionId, &_)>> = match changed {
            None => Box::new(peers.0.iter()),
            Some(sessions) => Box::new(
                sessions
                    .iter()
                    .filter_map(|session| peers.0.get_key_value(session)),
            ),
        };
        for (session, peer_slots) in refresh {
            let Some(peer) = state.peer(*session) else {
                continue;
            };
            peer_slots.view.set(PeerView::of(peer));
            peer_slots.speaking.set(peer.speaking);
            peer_slots.meters.set(meters(*session));
            if stats {
                let measured = measure
                    .get(*session)
                    .map(|peer| peer.stats)
                    .unwrap_or_default();
                peer_slots.stats.set(PeerStats::of(
                    measured.fps,
                    measured.kbps,
                    measured.loss_pct,
                ));
            }
        }
    }
}

fn meters(measure: &Measurements, session: SessionId) -> PeerMeters {
    match measure.get(session) {
        Some(peer) => PeerMeters {
            level: peer.level.clone(),
            video: peer.video.clone(),
            screen: peer.screen.clone(),
        },
        None => PeerMeters::default(),
    }
}

/// The clock the slots' times are on.
fn now_ms() -> u64 {
    session::mono_ms() as u64
}

/// The pipeline is over when its view goes, also on a panic or an abort:
/// the screen stops waiting.
impl Drop for View {
    fn drop(&mut self) {
        self.screen.close();
    }
}

impl Observer for View {
    fn on_step(&mut self, state: &ClientState, deltas: &[UiDelta], measure: &Measurements) {
        for delta in deltas {
            match delta {
                UiDelta::PeerAdded(session) => {
                    if !self.order.contains(session) {
                        self.order.push(*session);
                    }
                }
                UiDelta::PeerRemoved(session) => self.order.retain(|s| s != session),
                UiDelta::Notice(notice) => {
                    match notice {
                        Notice::MicrophoneFailed => self.mic_failed = true,
                        Notice::CameraFailed => self.cam_failed = true,
                        _ => {}
                    }
                    let message = match notice {
                        Notice::PeerUnreadable(session) => unreadable_notice(state, *session),
                        Notice::PeerVp8(session) => vp8_text(&peer_notice_name(state, *session)),
                        _ => notice_text(*notice, measure.failure.as_deref()),
                    };
                    self.notice(&message);
                }
                UiDelta::Phase | UiDelta::Local | UiDelta::PeerChanged(_) => {}
                UiDelta::Hosting => {}
            }
        }
        // Only when it changed: the list is up to `max_waiting` entries,
        // not rebuilt on every tick.
        if deltas
            .iter()
            .any(|delta| matches!(delta, UiDelta::Hosting | UiDelta::Phase))
        {
            self.screen.slots.hosting.set(HostView::of(state));
        }
        // All of one step's roster changes land as one roster write, and
        // only the peers it changed are refreshed.
        let changed: Vec<SessionId> = deltas
            .iter()
            .filter_map(|delta| match delta {
                UiDelta::PeerAdded(session) | UiDelta::PeerChanged(session) => Some(*session),
                _ => None,
            })
            .collect();
        self.publish(state, measure, false, Some(&changed));
    }

    fn on_tick(&mut self, state: &ClientState, measure: &Measurements) {
        self.ticks = self.ticks.wrapping_add(1);
        let stats = self.ticks.is_multiple_of(STATS_EVERY);
        self.publish(state, measure, stats, None);
    }

    fn on_notice(&mut self, text: &str) {
        self.notice(text);
    }
}

/// The screen's phase, or `None` to keep showing the last one (while
/// leaving: the screen waits for `Ended`).
pub fn phase(state: &ClientState, meeting_id: &str, failure: Option<&str>) -> Option<Phase> {
    Some(match state.phase {
        CallPhase::Idle | CallPhase::Joining => Phase::Joining,
        CallPhase::WaitingForMeeting => Phase::WaitingForMeeting,
        CallPhase::WaitingForHost => Phase::WaitingForHost,
        CallPhase::Connecting => Phase::Connecting {
            attempt: state.backoff_attempt + 1,
        },
        CallPhase::Connected => Phase::Connected,
        CallPhase::Reconnecting => Phase::Reconnecting {
            attempt: state.backoff_attempt.max(1),
        },
        CallPhase::Leaving { .. } => return None,
        CallPhase::Ended { reason, error } => Phase::Ended {
            reason: Arc::from(end_text(reason, state.end_message(), meeting_id, failure)),
            error,
        },
    })
}

/// The exit line for `reason`. `relay` is the relay's own text for a
/// meeting that ended or a session it rejected (`ClientState::end_message`);
/// `failure` is the last transport or API error the driver saw. Both are
/// network text, sanitized here.
pub fn end_text(
    reason: EndReason,
    relay: Option<&str>,
    meeting_id: &str,
    failure: Option<&str>,
) -> String {
    let relay = relay.map(str::trim).filter(|text| !text.is_empty());
    let detail = |lead: &str| match failure {
        Some(failure) => format!("{lead}: {failure}"),
        None => lead.to_string(),
    };
    let message = match reason {
        EndReason::Left => "You left the meeting".to_string(),
        EndReason::MeetingEnded => relay.unwrap_or("The host ended the meeting").to_string(),
        EndReason::SessionRejected => match relay {
            Some(text) => format!("The relay rejected this session: {text}"),
            None => "The relay rejected this session".to_string(),
        },
        EndReason::Rejected => {
            format!("The host declined your request to join meeting '{meeting_id}'")
        }
        EndReason::MeetingNotFound => format!(
            "meeting '{meeting_id}' doesn't exist or you are not in it. Create it with \
             `videocall-cli meeting create --meeting-id {meeting_id}`, or in a browser."
        ),
        EndReason::MeetingNotActive => format!("meeting '{meeting_id}' has ended"),
        EndReason::JoinFailed => detail(&format!("Couldn't join meeting '{meeting_id}'")),
        EndReason::TokenRefused => detail("Couldn't get a room token"),
        EndReason::ConnectFailed => detail("Couldn't connect to the relay"),
        EndReason::RelayUnreachable => detail(
            "Gave up: no relay answered over WebTransport or WebSocket, attempt after attempt",
        ),
        EndReason::EndedForAll => "You ended the meeting for everyone".to_string(),
    };
    text::sanitize(&message, text::MAX_NOTICE_GRAPHEMES)
}

/// The footer line for a notice from the core.
pub fn notice_text(notice: Notice, failure: Option<&str>) -> String {
    let with = |lead: &str| match failure {
        Some(failure) => format!("{lead} ({failure})"),
        None => lead.to_string(),
    };
    match notice {
        Notice::MicrophoneUnavailable => "No microphone configured (--audio-device)".into(),
        Notice::CameraUnavailable => "No camera found (pick one with d)".into(),
        Notice::MicrophoneFailed => with("Microphone stopped"),
        Notice::CameraFailed => with("Camera stopped"),
        Notice::SpeakerFailed => with("Kept the current speaker"),
        Notice::SpeakerLost => with("The speaker is gone; pick another with d"),
        Notice::MicrophoneSwitchFailed => {
            with("That microphone didn't open; back on the one before")
        }
        Notice::CameraSwitchFailed => with("That camera didn't open; back on the one before"),
        Notice::ConnectionLost => "Connection lost; reconnecting".into(),
        Notice::AttemptFailed => "Reconnect attempt failed; retrying".into(),
        Notice::ReelectionAbandoned => "Kept the current relay connection".into(),
        Notice::NotHost => "Only the host can do that".into(),
        Notice::HostLost => "You are no longer the host; host controls are off".into(),
        Notice::HostControlsUnavailable => {
            "This server doesn't allow host controls from the terminal; use a browser".into()
        }
        Notice::OwnerOnly => "Only the meeting's owner can do that".into(),
        Notice::HostActionFailed => "That didn't go through (network); try again".into(),
        Notice::NoLongerWaiting => "They are no longer waiting".into(),
        Notice::WaitingListFailed => "Couldn't load the waiting room; retrying".into(),
        Notice::PeerUnreadable(_) => unreadable_text("Someone"),
        Notice::PeerVp8(_) => vp8_text("Someone"),
    }
}

fn unreadable_text(name: &str) -> String {
    format!("{name} has payload encryption on; this client can't read it")
}

fn vp8_text(name: &str) -> String {
    format!("{name} sends VP8 video; this client can't show it")
}

/// The notice for the first peer in a call whose payload encryption we
/// cannot read, by the name its tile shows: a verified peer's name
/// (network text: sanitized, and bracket-free so it cannot pass for a
/// marker), else the unverified placeholder.
pub fn unreadable_notice(state: &ClientState, session: SessionId) -> String {
    unreadable_text(&peer_notice_name(state, session))
}

/// A peer's name for a notice, by the same rule as [`unreadable_notice`].
fn peer_notice_name(state: &ClientState, session: SessionId) -> String {
    state
        .peer(session)
        .map(PeerView::of)
        .filter(|view| matches!(view.identity, PeerIdentity::Verified { .. }))
        .map(|view| {
            label::bracket_free(&text::sanitize(
                &view.display_name,
                text::MAX_NAME_GRAPHEMES,
            ))
        })
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| UNVERIFIED_NAME.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use videocall_core::model::{Config, Identity, Peer, PeerMedia, UserId};
    use videocall_core::view::{PeerIdentity, StreamState};

    #[test]
    fn end_texts_are_clean_and_say_what_happened() {
        assert_eq!(
            end_text(EndReason::Left, None, "m", None),
            "You left the meeting"
        );
        assert!(
            end_text(EndReason::MeetingNotFound, None, "standup", None).contains("meeting create")
        );
        let hostile = format!(
            "\u{1b}]0;owned\u{7}\u{1b}[2Jbad\r\nnews{}",
            "!".repeat(5000)
        );
        let line = end_text(EndReason::TokenRefused, None, "m", Some(&hostile));
        assert!(line.starts_with("Couldn't get a room token: "), "{line:?}");
        assert!(!line.chars().any(char::is_control));
        assert!(line.chars().count() <= text::MAX_NOTICE_GRAPHEMES);
    }

    #[test]
    fn the_unreadable_notice_names_the_peer_as_its_tile_does() {
        let mut state = ClientState::new(Config::single_relay());
        let mut peer = Peer::new(
            Identity::Verified {
                user_id: UserId::new("bob@x"),
                display_name: Some("Bob [host]\u{1b}[2J".into()),
            },
            PeerMedia::default(),
        );
        peer.unreadable = true;
        state.roster.insert(SessionId(9), peer.clone());
        let line = unreadable_notice(&state, SessionId(9));
        assert!(
            line.ends_with(" has payload encryption on; this client can't read it"),
            "{line:?}"
        );
        assert!(line.starts_with("Bob "), "{line:?}");
        assert!(!line.contains('[') && !line.contains(']'), "{line:?}");
        assert!(!line.chars().any(char::is_control));
        peer.identity = Identity::Unverified;
        state.roster.insert(SessionId(9), peer);
        assert_eq!(
            unreadable_notice(&state, SessionId(9)),
            format!("{UNVERIFIED_NAME} has payload encryption on; this client can't read it")
        );
        assert!(unreadable_notice(&state, SessionId(7)).starts_with(UNVERIFIED_NAME));
    }

    #[test]
    fn phases_map_to_the_screens_phases() {
        let mut state = ClientState::new(Config::single_relay());
        assert_eq!(phase(&state, "m", None), Some(Phase::Joining));
        state.phase = CallPhase::Reconnecting;
        state.backoff_attempt = 3;
        assert_eq!(
            phase(&state, "m", None),
            Some(Phase::Reconnecting { attempt: 3 })
        );
        state.phase = CallPhase::Leaving {
            reason: EndReason::Left,
        };
        assert_eq!(phase(&state, "m", None), None, "keeps the last state");
        state.phase = CallPhase::Ended {
            reason: EndReason::MeetingEnded,
            error: false,
        };
        assert_eq!(
            phase(&state, "m", None),
            Some(Phase::Ended {
                reason: Arc::from("The host ended the meeting"),
                error: false
            })
        );
    }

    /// A screen and a view with two peers on the roster.
    fn two_peers() -> (CallScreen, View, ClientState, Measurements) {
        let screen = CallScreen::new("m", Devices::default());
        let mut view = View::new(screen.clone());
        let mut state = ClientState::new(Config::single_relay());
        state.phase = CallPhase::Connected;
        for (session, user) in [(1, "ana@x"), (2, "bo@x")] {
            let peer = Peer::new(
                Identity::Verified {
                    user_id: UserId::new(user),
                    display_name: None,
                },
                PeerMedia {
                    audio: true,
                    video: false,
                    screen: false,
                },
            );
            state.roster.insert(SessionId(session), peer);
        }
        let mut measure = Measurements::default();
        measure.peer(SessionId(1));
        measure.peer(SessionId(2));
        view.on_step(
            &state,
            &[
                UiDelta::PeerAdded(SessionId(1)),
                UiDelta::PeerAdded(SessionId(2)),
            ],
            &measure,
        );
        (screen, view, state, measure)
    }

    /// Reports whether its slot notified since it last asked.
    type Probe = Box<dyn FnMut() -> bool>;

    /// Watches every slot of a screen for notifications.
    struct Seen {
        receivers: Vec<(&'static str, Probe)>,
    }

    impl Seen {
        fn changed(&mut self) -> Vec<&'static str> {
            self.receivers
                .iter_mut()
                .filter_map(|(name, changed)| changed().then_some(*name))
                .collect()
        }
    }

    fn watch_all(screen: &CallScreen) -> Seen {
        fn probe<T: Clone + PartialEq + 'static>(
            slot: &crate::call::screen::WatchSlot<T>,
        ) -> Probe {
            // A notification, not a value compare: a write of the same
            // value that still notified would show here.
            let mut rx = slot.subscribe();
            Box::new(move || {
                let changed = rx.has_changed().unwrap_or(false);
                rx.borrow_and_update();
                changed
            })
        }
        let slots = &screen.slots;
        let mut receivers: Vec<(&'static str, Probe)> = vec![
            ("me", probe(&slots.me)),
            ("connection", probe(&slots.connection)),
            ("link", probe(&slots.link)),
            ("local", probe(&slots.local)),
            ("devices", probe(&slots.devices)),
            ("roster", probe(&slots.roster)),
            ("peers", probe(&slots.peers)),
            ("notices", probe(&slots.notices)),
        ];
        for (session, name) in [
            (1, ["1.view", "1.speaking", "1.stats"]),
            (2, ["2.view", "2.speaking", "2.stats"]),
        ] {
            let peer = slots.peer(SessionId(session)).expect("on the roster");
            receivers.push((name[0], probe(&peer.view)));
            receivers.push((name[1], probe(&peer.speaking)));
            receivers.push((name[2], probe(&peer.stats)));
        }
        Seen { receivers }
    }

    /// A heartbeat that changes nothing visible (the peer is still on, not
    /// speaking, same media) writes no slot at all, and so wakes nobody.
    #[tokio::test]
    async fn a_heartbeat_that_changes_nothing_notifies_nobody() {
        let (screen, mut view, state, measure) = two_peers();
        // Drain the wakeup the setup caused.
        let _ = tokio::time::timeout(std::time::Duration::from_millis(10), screen.changed()).await;
        let mut seen = watch_all(&screen);
        // What a heartbeat step hands the view: the peer "changed".
        view.on_step(&state, &[UiDelta::PeerChanged(SessionId(1))], &measure);
        view.on_tick(&state, &measure);
        assert!(seen.changed().is_empty(), "{:?}", seen.changed());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), screen.changed())
                .await
                .is_err(),
            "no wakeup"
        );
        // A heartbeat that does change something shows on that peer only.
        let mut state = state;
        state.roster.get_mut(&SessionId(1)).expect("ana").speaking = true;
        view.on_step(&state, &[UiDelta::PeerChanged(SessionId(1))], &measure);
        assert_eq!(seen.changed(), vec!["1.speaking"]);
    }

    /// A step refreshes only the peers its deltas name; the tick
    /// still refreshes everyone, so nothing is missed for long.
    #[test]
    fn a_step_refreshes_only_the_peers_it_changed() {
        let (_screen, mut view, state, measure) = two_peers();
        let mut seen = watch_all(&view.screen);
        let mut state = state;
        state.roster.get_mut(&SessionId(2)).expect("bo").speaking = true;
        view.on_step(&state, &[UiDelta::PeerChanged(SessionId(1))], &measure);
        assert!(seen.changed().is_empty(), "peer 2 was not in the step");
        view.on_tick(&state, &measure);
        assert_eq!(seen.changed(), vec!["2.speaking"]);
    }

    /// A stats tick for peer 1 writes peer 1's stats and nothing else: not
    /// peer 2's view, not the roster.
    #[test]
    fn a_stats_tick_on_one_peer_notifies_only_that_peers_stats() {
        let (screen, mut view, state, mut measure) = two_peers();
        let mut seen = watch_all(&screen);
        for _ in 0..STATS_EVERY {
            view.on_tick(&state, &measure);
        }
        assert!(seen.changed().is_empty(), "nothing measured yet");
        let mut stats = measure.get(SessionId(1)).expect("ana").stats;
        stats.fps = 24.0;
        stats.kbps = 600.0;
        measure.set_stats(SessionId(1), stats);
        for _ in 0..STATS_EVERY {
            view.on_tick(&state, &measure);
        }
        assert_eq!(seen.changed(), vec!["1.stats"]);
    }

    /// One step that adds a whole reconnection wave writes the roster once.
    #[test]
    fn a_wave_of_joins_is_one_roster_write() {
        let screen = CallScreen::new("m", Devices::default());
        let mut view = View::new(screen.clone());
        let mut state = ClientState::new(Config::single_relay());
        state.phase = CallPhase::Connected;
        let mut deltas = Vec::new();
        let measure = Measurements::default();
        for session in 1..=50 {
            state.roster.insert(
                SessionId(session),
                Peer::new(Identity::Unverified, PeerMedia::default()),
            );
            deltas.push(UiDelta::PeerAdded(SessionId(session)));
        }
        let mut roster = screen.slots.roster.subscribe();
        roster.borrow_and_update();
        view.on_step(&state, &deltas, &measure);
        assert!(roster.has_changed().expect("open"));
        assert_eq!(roster.borrow_and_update().len(), 50);
        view.on_tick(&state, &measure);
        assert!(!roster.has_changed().expect("open"), "no second write");
        let peer = screen.slots.peer(SessionId(7)).expect("a peer").view.get();
        assert_eq!(peer.identity, PeerIdentity::Unverified);
        assert_eq!(peer.camera, StreamState::Off);
        assert_eq!(&*peer.display_name, "", "a claimed id is not shown");
    }
}
