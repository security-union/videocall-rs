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

//! One render's read of the screen's slots. Built at the top of each draw
//! (and key press) from [`CallScreen`]: each tile reads its own peer's
//! slots, the header reads `connection` and `link`, the footer `local`,
//! `devices` and `notices`, the grid and sidebar `roster`. It is not
//! published or kept: the next draw reads the slots again.
//!
//! Slot times are monotonic milliseconds; this is where they become
//! `Instant`s for the screen's own clocks.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use videocall_core::view::{
    Choices, Devices, HostView, Local, PeerIdentity, PeerStats, PeerView, Phase, Slot, StreamState,
};

use super::label::{self, Label};
use crate::call::screen::CallScreen;
use crate::call::state::{FrameSlot, PeerStatus};
use crate::devices::DeviceLists;
use crate::producers::preview::SelfPreview;
use crate::session;

/// One tile's read of its peer's slots.
#[derive(Clone)]
pub struct Tile {
    pub session_id: u64,
    /// Who the screen says this is: sanitized name and marker, told apart
    /// from lookalikes ([`label_tiles`]). Shared, so a [`LabelCache`] hit
    /// costs a reference count per peer.
    pub label: Arc<Label>,
    pub view: PeerView,
    pub is_speaking: bool,
    pub stats: PeerStats,
    /// f32 bits, read live.
    pub level: Arc<AtomicU32>,
    /// The camera's decoded frames.
    pub video: Arc<FrameSlot>,
    /// The screen share's decoded frames.
    pub screen: Arc<FrameSlot>,
}

impl Tile {
    pub fn audio_enabled(&self) -> bool {
        self.view.audio
    }

    pub fn video_enabled(&self) -> bool {
        self.view.camera != StreamState::Off
    }

    /// It says it is sharing its screen.
    pub fn sharing(&self) -> bool {
        self.view.screen.is_on()
    }

    pub fn status(&self) -> PeerStatus {
        PeerStatus::of(&self.view)
    }

    pub fn verified(&self) -> bool {
        matches!(self.view.identity, PeerIdentity::Verified { .. })
    }

    /// The relay-verified user id, if any.
    pub fn user_id(&self) -> Option<&str> {
        match &self.view.identity {
            PeerIdentity::Verified { user_id } => Some(user_id),
            PeerIdentity::Unverified => None,
        }
    }
}

/// Sets each tile's [`Label`]: see [`label::label_peers`] for the rules.
/// Decided by verified user id only, never by name; an unverified peer is
/// never "us" and never shows a claimed name. Linear in the roster.
///
/// `my_name` is our own display name. The slots do not carry it (the `me`
/// slot holds our user id only), so the scene passes `None`; our other
/// devices' names are in the roster and grouped like anyone's.
pub fn label_tiles(tiles: &mut [Tile], me: Option<&str>, my_name: Option<&str>) {
    let names: Vec<String> = tiles.iter().map(super::app::peer_name).collect();
    let peers: Vec<label::PeerName<'_>> = tiles
        .iter()
        .zip(&names)
        .map(|(tile, name)| label::PeerName {
            user_id: tile.user_id(),
            name,
        })
        .collect();
    let labels = label::label_peers(&peers, me, my_name);
    for (tile, label) in tiles.iter_mut().zip(labels) {
        tile.label = Arc::new(label);
    }
}

/// What a tile's label depends on: its session, verified user id and
/// display name.
struct LabelInput {
    session_id: u64,
    user_id: Option<Arc<str>>,
    display_name: Arc<str>,
}

impl LabelInput {
    fn of(tile: &Tile) -> Self {
        LabelInput {
            session_id: tile.session_id,
            user_id: match &tile.view.identity {
                PeerIdentity::Verified { user_id } => Some(user_id.clone()),
                PeerIdentity::Unverified => None,
            },
            display_name: tile.view.display_name.clone(),
        }
    }

    /// Same inputs as `tile`. The slots hand out the same `Arc`s until a
    /// value changes, so the pointer check answers almost every time.
    fn matches(&self, tile: &Tile) -> bool {
        let user_id = match (&self.user_id, &tile.view.identity) {
            (None, PeerIdentity::Unverified) => true,
            (Some(a), PeerIdentity::Verified { user_id: b }) => same(a, b),
            _ => false,
        };
        self.session_id == tile.session_id
            && user_id
            && same(&self.display_name, &tile.view.display_name)
    }
}

fn same(a: &Arc<str>, b: &Arc<str>) -> bool {
    Arc::ptr_eq(a, b) || a == b
}

/// The last roster's labels, kept by whoever owns the [`Scene`] so a
/// screen wake that changed no name, user id, session or `me` does not
/// label every peer again (about 2 µs a peer). [`label_tiles`] stays the
/// pure rule; this only decides whether to run it.
#[derive(Default)]
pub struct LabelCache {
    me: Option<Arc<str>>,
    inputs: Vec<LabelInput>,
    labels: Vec<Arc<Label>>,
    /// Times the labels were computed, for tests.
    runs: u64,
}

impl LabelCache {
    /// Labels `tiles`, reusing the last labels when the ordered inputs and
    /// `me` are what they were. O(n) to check.
    pub fn label(&mut self, tiles: &mut [Tile], me: Option<&Arc<str>>) {
        let me_same = match (&self.me, me) {
            (None, None) => true,
            (Some(a), Some(b)) => same(a, b),
            _ => false,
        };
        let hit = me_same
            && self.inputs.len() == tiles.len()
            && self
                .inputs
                .iter()
                .zip(tiles.iter())
                .all(|(i, t)| i.matches(t));
        if hit {
            for (tile, label) in tiles.iter_mut().zip(&self.labels) {
                tile.label = label.clone();
            }
            return;
        }
        label_tiles(tiles, me.map(|m| &**m), None);
        self.runs += 1;
        self.me = me.cloned();
        self.inputs = tiles.iter().map(LabelInput::of).collect();
        self.labels = tiles.iter().map(|t| t.label.clone()).collect();
    }
}

/// What one draw shows.
#[derive(Clone)]
pub struct Scene {
    pub meeting_id: Arc<str>,
    /// Our user id (the `me` slot).
    pub me: Option<Arc<str>>,
    pub conn: Phase,
    pub connected_at: Option<Instant>,
    /// Whole milliseconds, as the header prints it.
    pub rtt_ms: Option<u32>,
    /// The elected relay and transport (the `i` overlay shows it).
    pub route: Option<videocall_core::view::Route>,
    pub local: Local,
    pub devices: Devices,
    /// Our microphone's level, read live.
    pub mic_level: f32,
    /// The newest notice and when it came.
    pub notice: Option<(Instant, Arc<str>)>,
    pub peers: Vec<Tile>,
    /// Our camera as the encoder sees it, or `None` for a screen with no
    /// camera behind it (tests).
    pub self_view: Option<Arc<SelfPreview>>,
    /// The device in use per kind: the one picked, else the one configured
    /// at launch (`None`: the OS default).
    pub choices: Choices,
    /// What the device picker lists.
    pub device_lists: DeviceLists,
    /// Host-ness and the waiting room (the `hosting` slot).
    pub hosting: HostView,
    /// The meeting's invite link, when the app origin is known.
    pub invite_url: Option<Arc<str>>,
}

/// Marks the tiles whose relay-verified user id is the host's. Never by
/// name; an unverified tile is never host. Only host tiles get a new
/// label, so a cached roster stays shared.
pub fn mark_host(tiles: &mut [Tile], hosting: &HostView) {
    if hosting.host_user.is_none() {
        return;
    }
    for tile in tiles.iter_mut() {
        if hosting.hosts(&tile.view.identity) && !tile.label.host {
            let mut label = (*tile.label).clone();
            label.host = true;
            tile.label = Arc::new(label);
        }
    }
}

/// `at_ms` on the slots' clock as an `Instant`, given that `now` is
/// `now_ms` on it.
fn instant_at(at_ms: u64, now: Instant, now_ms: u64) -> Instant {
    now.checked_sub(Duration::from_millis(now_ms.saturating_sub(at_ms)))
        .unwrap_or(now)
}

impl Scene {
    /// Reads every slot once. Labels come through `labels`, which keeps
    /// the last ones while their inputs stay the same.
    pub fn read(screen: &CallScreen, now: Instant, labels: &mut LabelCache) -> Self {
        let slots = &screen.slots;
        let now_ms = session::mono_ms_at(now);
        let connection = slots.connection.get();
        let directory = slots.peers.get();
        let me = slots.me.get().user_id;
        let mut peers: Vec<Tile> = slots
            .roster
            .get()
            .iter()
            .filter_map(|session| {
                let peer = directory.0.get(session)?;
                let meters = peer.meters.get();
                Some(Tile {
                    session_id: session.0,
                    label: Arc::default(),
                    view: peer.view.get(),
                    is_speaking: peer.speaking.get(),
                    stats: peer.stats.get(),
                    level: meters.level,
                    video: meters.video,
                    screen: meters.screen,
                })
            })
            .collect();
        labels.label(&mut peers, me.as_ref());
        let hosting = slots.hosting.get();
        mark_host(&mut peers, &hosting);
        let link = slots.link.get();
        Self {
            meeting_id: screen.meeting_id.clone(),
            me,
            conn: connection.phase,
            connected_at: connection
                .connected_at_ms
                .map(|at| instant_at(at, now, now_ms)),
            rtt_ms: link.rtt_ms,
            route: link.route,
            local: slots.local.get(),
            devices: slots.devices.get(),
            mic_level: screen.mic_level(),
            notice: slots
                .notices
                .get()
                .latest()
                .map(|n| (instant_at(n.at_ms, now, now_ms), n.text.clone())),
            peers,
            self_view: Some(screen.preview.clone()),
            choices: current_choices(&slots.choices.get(), &screen.launch_choices),
            device_lists: screen.device_lists.get(),
            hosting,
            invite_url: screen.invite_url.clone(),
        }
    }
}

/// The picked device per kind, else the one configured at launch.
pub fn current_choices(picked: &Choices, launch: &Choices) -> Choices {
    Choices {
        microphone: picked.microphone.clone().or(launch.microphone.clone()),
        camera: picked.camera.clone().or(launch.camera.clone()),
        speaker: picked.speaker.clone().or(launch.speaker.clone()),
    }
}

/// A level atomic's value.
pub fn level(bits: &AtomicU32) -> f32 {
    f32::from_bits(bits.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::screen::PeerMeters;
    use crate::call::tui::label::Marker;
    use videocall_core::model::SessionId;
    use videocall_core::view::{Connection, Link, Notices};

    fn tile(session: u64, identity: PeerIdentity, name: &str) -> Tile {
        Tile {
            session_id: session,
            label: Arc::default(),
            view: PeerView {
                identity,
                display_name: Arc::from(name),
                audio: true,
                camera: StreamState::Off,
                screen: StreamState::Off,
                stale: false,
                unreadable: false,
            },
            is_speaking: false,
            stats: PeerStats::default(),
            level: Arc::default(),
            video: Arc::default(),
            screen: Arc::default(),
        }
    }

    fn verified(user: &str) -> PeerIdentity {
        PeerIdentity::Verified {
            user_id: Arc::from(user),
        }
    }

    fn shown(tiles: &[Tile]) -> Vec<String> {
        tiles.iter().map(|t| t.label.to_string()).collect()
    }

    /// Our own other session is marked by its verified user id; someone
    /// else with our name is not; the markers are structured, not text.
    #[test]
    fn the_host_is_known_by_user_id_never_by_name() {
        let mut tiles = vec![
            tile(1, verified("host@x"), "Erin"),
            tile(2, verified("eve@x"), "host@x"),
            tile(3, PeerIdentity::Unverified, "Erin"),
            tile(4, verified("me@x"), "Me"),
        ];
        label_tiles(&mut tiles, Some("me@x"), None);
        let hosting = HostView {
            host_user: Some(Arc::from("host@x")),
            ..HostView::default()
        };
        mark_host(&mut tiles, &hosting);
        assert_eq!(
            shown(&tiles),
            [
                "Erin [host]",
                "host@x",
                "[Unverified participant]",
                "Me [you, other device]"
            ]
        );
        let hosting = HostView {
            host_user: Some(Arc::from("me@x")),
            ..HostView::default()
        };
        mark_host(&mut tiles, &hosting);
        assert_eq!(shown(&tiles)[3], "Me [you, other device, host]");
    }

    #[test]
    fn our_other_device_is_known_by_user_id_never_by_name() {
        let mut tiles = vec![
            tile(1, verified("me@x"), "Dario"),
            tile(2, verified("eve@x"), "Dario"),
            tile(3, PeerIdentity::Unverified, "Dario"),
        ];
        label_tiles(&mut tiles, Some("me@x"), None);
        assert_eq!(
            shown(&tiles),
            [
                "Dario [you, other device]",
                "Dario [eve@x]",
                "[Unverified participant]"
            ]
        );
        assert_eq!(tiles[0].label.name, "Dario");
        assert_eq!(tiles[0].label.marker, Some(Marker::OwnOtherDevice));
        assert_eq!(tiles[2].label.name, "", "an unverified peer is never us");
        let mut tiles = vec![tile(3, PeerIdentity::Unverified, "x")];
        label_tiles(&mut tiles, Some("me@x"), None);
        assert_eq!(tiles[0].label.marker, Some(Marker::Unverified));
    }

    /// A verified name typed to look like a marker is a name,
    /// and gets the peer's real user id.
    #[test]
    fn a_name_typed_like_a_marker_is_not_a_marker() {
        let mut tiles = vec![
            tile(1, verified("eve@x"), "Dario (you, other device)"),
            tile(2, verified("mal@x"), "Alice [alice@corp.com]"),
            tile(3, verified("you@x"), "You"),
            tile(4, verified("un@x"), crate::call::view::UNVERIFIED_NAME),
        ];
        label_tiles(&mut tiles, Some("me@x"), None);
        assert_eq!(
            shown(&tiles),
            [
                "Dario (you, other device) [eve@x]",
                "Alice (alice@corp.com) [mal@x]",
                "You [you@x]",
                "Unverified participant [un@x]",
            ]
        );
    }

    /// Verified peers with lookalike names get a user id each;
    /// a unique name stays bare; the id is sanitized.
    #[test]
    fn same_named_peers_get_a_user_id_each() {
        let mut tiles = vec![
            tile(1, verified("ana@x"), "Ana"),
            tile(2, verified("\u{1b}[2Jana@y"), "\u{410}na"),
            tile(3, verified("ana@z"), "ana"),
            tile(4, verified("bo@x"), "Bo"),
        ];
        label_tiles(&mut tiles, None, None);
        assert_eq!(
            shown(&tiles),
            ["Ana [ana@x]", "\u{410}na [ana@y]", "ana [ana@z]", "Bo"]
        );
        // The same user on two devices is one person: no marker.
        let mut tiles = vec![
            tile(1, verified("ana@x"), "Ana"),
            tile(2, verified("ana@x"), "Ana"),
        ];
        label_tiles(&mut tiles, None, None);
        assert_eq!(shown(&tiles), ["Ana", "Ana"]);
    }

    /// `n` peers, half sharing one lookalike name.
    fn big_roster(n: u64) -> Vec<Tile> {
        (0..n)
            .map(|i| {
                let name = if i % 2 == 0 {
                    "Sam".to_owned()
                } else {
                    format!("Peer {i}")
                };
                tile(i, verified(&format!("user-{i}@example.com")), &name)
            })
            .collect()
    }

    /// A large roster labels in linear time (no pairwise compare). Timed
    /// as a ratio, not against a wall clock: four times the peers must
    /// cost well under the sixteen times a pairwise compare would. Best
    /// of three runs each, so a busy machine does not decide it.
    #[test]
    fn a_large_roster_labels_in_linear_time() {
        let best = |n: u64| {
            (0..3)
                .map(|_| {
                    let mut tiles = big_roster(n);
                    let start = Instant::now();
                    label_tiles(&mut tiles, None, None);
                    let took = start.elapsed();
                    assert!(matches!(tiles[0].label.marker, Some(Marker::UserId(_))));
                    assert!(tiles[1].label.marker.is_none());
                    took
                })
                .min()
                .expect("three runs")
        };
        let (small, large) = (best(2_000), best(8_000));
        let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-6);
        assert!(
            ratio < 10.0,
            "2k: {small:?}, 8k: {large:?}, ratio {ratio:.1}"
        );
    }

    fn read_peers(screen: &CallScreen, cache: &mut LabelCache) -> Vec<Arc<Label>> {
        Scene::read(screen, Instant::now(), cache)
            .peers
            .into_iter()
            .map(|t| t.label)
            .collect()
    }

    fn view(identity: PeerIdentity, name: &str) -> PeerView {
        PeerView {
            identity,
            display_name: Arc::from(name),
            audio: true,
            camera: StreamState::Off,
            screen: StreamState::Off,
            stale: false,
            unreadable: false,
        }
    }

    fn put(screen: &CallScreen, session: u64, view: PeerView) {
        screen.put_peer(
            SessionId(session),
            view,
            false,
            PeerStats::default(),
            PeerMeters::default(),
        );
    }

    /// A wake that changed no label input reuses the labels;
    /// a name change, a join, a leave and a new `me` each relabel.
    #[test]
    fn labels_are_reused_until_an_input_changes() {
        let screen = CallScreen::new("m", Devices::default());
        put(&screen, 1, view(verified("ana@x"), "Ana"));
        put(&screen, 2, view(verified("bo@x"), "Bo"));
        let mut cache = LabelCache::default();
        let first = read_peers(&screen, &mut cache);
        assert_eq!(cache.runs, 1);

        // Unchanged: the very same labels, not recomputed.
        let again = read_peers(&screen, &mut cache);
        assert_eq!(cache.runs, 1);
        assert!(first.iter().zip(&again).all(|(a, b)| Arc::ptr_eq(a, b)));
        // A stats-only change is not a label input.
        screen.put_peer(
            SessionId(2),
            view(verified("bo@x"), "Bo"),
            true,
            PeerStats::default(),
            PeerMeters::default(),
        );
        read_peers(&screen, &mut cache);
        assert_eq!(cache.runs, 1, "same values in new Arcs still hit");

        // A name change relabels: Bo now looks like Ana.
        put(&screen, 2, view(verified("bo@x"), "\u{410}na"));
        let renamed = read_peers(&screen, &mut cache);
        assert_eq!(cache.runs, 2);
        assert_eq!(renamed[0].to_string(), "Ana [ana@x]");

        // A join relabels.
        put(&screen, 3, view(verified("cy@x"), "Cy"));
        assert_eq!(read_peers(&screen, &mut cache).len(), 3);
        assert_eq!(cache.runs, 3);

        // A leave relabels: Ana is unique again.
        screen.remove_peer(SessionId(2));
        let left = read_peers(&screen, &mut cache);
        assert_eq!(cache.runs, 4);
        assert_eq!(left[0].to_string(), "Ana");

        // A new `me` relabels: Ana is now our other device.
        screen.slots.me.set(videocall_core::view::Me {
            user_id: Some(Arc::from("ana@x")),
        });
        let mine = read_peers(&screen, &mut cache);
        assert_eq!(cache.runs, 5);
        assert_eq!(mine[0].to_string(), "Ana [you, other device]");
    }

    #[test]
    fn a_scene_reads_each_slot_and_puts_times_on_the_screens_clock() {
        let screen = CallScreen::new("m", Devices::default());
        let now = Instant::now() + Duration::from_secs(10);
        let now_ms = session::mono_ms_at(now);
        screen.slots.connection.set(Connection {
            phase: Phase::Connected,
            connected_at_ms: Some(now_ms - 4_000),
        });
        screen.slots.link.set(Link::of(Some(48.4)));
        screen
            .slots
            .notices
            .set(Notices::default().with(Arc::from("hi"), now_ms - 1_000));
        let view = PeerView {
            identity: PeerIdentity::Unverified,
            display_name: Arc::from(""),
            audio: true,
            camera: StreamState::Live,
            screen: StreamState::Off,
            stale: false,
            unreadable: false,
        };
        screen.put_peer(
            SessionId(5),
            view,
            true,
            PeerStats::default(),
            PeerMeters::default(),
        );
        let scene = Scene::read(&screen, now, &mut LabelCache::default());
        assert_eq!(scene.rtt_ms, Some(48));
        assert_eq!(scene.connected_at, Some(now - Duration::from_secs(4)));
        assert_eq!(
            scene.notice.as_ref().map(|n| n.0),
            Some(now - Duration::from_secs(1))
        );
        assert_eq!(scene.peers.len(), 1);
        assert!(scene.peers[0].is_speaking && !scene.peers[0].verified());
        screen.remove_peer(SessionId(5));
        assert!(Scene::read(&screen, now, &mut LabelCache::default())
            .peers
            .is_empty());
    }
}
