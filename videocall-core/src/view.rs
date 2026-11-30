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
//! What a screen shows of a call, as small change-notifying values
//! ("slots"), and the traits a platform implements to hold them.
//!
//! No tokio, no UI framework and no `Send`/`Sync` bounds here: a Dioxus
//! `Signal` is `!Send`, a native backend over `tokio::sync::watch` adds its
//! own bounds. Times are monotonic milliseconds (`u64`) the driver supplies;
//! no `std::time::Instant` (it panics on `wasm32-unknown-unknown`).
//!
//! One rule for every backend: [`Slot::set`] writes and notifies only if the
//! value changed. Dedupe lives there and nowhere else, so a heartbeat that
//! changes nothing visible notifies nobody.
//!
//! The slots, in [`CallSlots`]:
//!
//! - `me` ([`Me`]): who we are, as meeting-api told us (user id only).
//! - `connection` ([`Connection`]): phase, when we first connected, how it
//!   ended.
//! - `link` ([`Link`]): the round trip, at the precision a header prints,
//!   and which relay and transport carry the call.
//! - `local` ([`Local`]): our microphone and camera, on or starting.
//! - `devices` ([`Devices`]): whether each device is there, or failed.
//! - `choices` ([`Choices`]): which microphone, camera and speaker the user
//!   picked.
//! - `roster`: session ids in join order, written once per step.
//! - `notices` ([`Notices`]): a short log, not a latest value.
//! - `hosting` ([`HostView`]): whether we host, who does, and the waiting
//!   room with each person's action in flight.
//! - per peer ([`PeerSlots`], made on add, dropped on remove): `view`
//!   ([`PeerView`]), `speaking`, `stats` ([`PeerStats`]), and `meters`, the
//!   platform's handles on what is read live (levels, decoded frames).
//!
//! Levels and video frames are never slot values: they change at media
//! rate and are read directly (atomics and frame buffers natively).
//!
//! A new field is a new slot beside these, not a change to them. A peer's
//! screen share is a second [`StreamState`] in its `view`, beside the
//! camera's.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::model::{
    Capture, ClientState, HostRole, Identity, Peer, PendingAction, SessionId, StreamKind,
    TransportKind, VideoSlot,
};

/// One observable value.
pub trait Slot<T: Clone + PartialEq + 'static>: Clone + 'static {
    /// Writes and notifies only if the value changed; returns whether it did.
    fn set(&self, value: T) -> bool;
    /// The value now.
    fn get(&self) -> T;
}

/// Makes slots. One per screen.
pub trait SlotBackend: 'static {
    /// This backend's slot.
    type Slot<T: Clone + PartialEq + 'static>: Slot<T>;
    /// A new slot holding `init`.
    fn slot<T: Clone + PartialEq + 'static>(&self, init: T) -> Self::Slot<T>;
}

/// Where the call is, as a screen names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Talking to meeting-api (token, join).
    Joining,
    /// The meeting exists but the host has not started it.
    WaitingForMeeting,
    /// In the waiting room.
    WaitingForHost,
    /// Opening the relay connection; `attempt` counts from 1.
    Connecting {
        /// Counts from 1.
        attempt: u32,
    },
    /// In the call.
    Connected,
    /// Lost the connection, trying again.
    Reconnecting {
        /// Counts from 1.
        attempt: u32,
    },
    /// Over. `reason` is the exit line, `error` whether it is a failure.
    Ended {
        /// The exit line, sanitized.
        reason: Arc<str>,
        /// It ended in a failure.
        error: bool,
    },
}

/// The `me` slot: our own identity, from meeting-api's admission. Used to
/// tell our own other devices apart from someone who merely has our name:
/// only a relay-verified user id equal to this one is "us".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Me {
    /// Our user id, once admitted.
    pub user_id: Option<Arc<str>>,
}

impl Me {
    /// From the core's state.
    pub fn of(state: &ClientState) -> Self {
        Self {
            user_id: state
                .own_user
                .as_ref()
                .map(|user| Arc::from(user.0.as_str())),
        }
    }
}

/// The `connection` slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    /// Where the call is.
    pub phase: Phase,
    /// When we first reached [`Phase::Connected`] (monotonic ms).
    pub connected_at_ms: Option<u64>,
}

/// The `link` slot: the round trip in whole milliseconds, capped at
/// 99 999 (what a header prints), or none; and the elected connection's
/// route, or none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Link {
    /// Whole milliseconds.
    pub rtt_ms: Option<u32>,
    /// Where the call goes, while a connection is elected.
    pub route: Option<Route>,
}

/// The elected connection: its transport and the relay's host as the
/// platform names it (the core knows relays only by index).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// WebTransport or WebSocket.
    pub transport: TransportKind,
    /// The relay's host (and port, if not the scheme's).
    pub host: Arc<str>,
}

impl Link {
    /// A measured round trip at the precision it is shown, no route.
    pub fn of(rtt_ms: Option<f32>) -> Self {
        let rtt_ms = rtt_ms
            .filter(|rtt| rtt.is_finite() && *rtt >= 0.0)
            .map(|rtt| rtt.min(99_999.0).round() as u32);
        Self {
            rtt_ms,
            route: None,
        }
    }

    /// [`Link::of`] over `route`.
    pub fn on(rtt_ms: Option<f32>, route: Option<Route>) -> Self {
        Self {
            route,
            ..Self::of(rtt_ms)
        }
    }
}

impl Route {
    /// "WT" or "WS", as a header prints it.
    pub fn transport_label(&self) -> &'static str {
        match self.transport {
            TransportKind::WebTransport => "WT",
            TransportKind::WebSocket => "WS",
        }
    }
}

/// The `local` slot: our devices as the user sees them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Local {
    /// The microphone captures.
    pub mic_on: bool,
    /// The camera captures.
    pub cam_on: bool,
    /// Asked for and starting.
    pub mic_pending: bool,
    /// The camera was asked for and is starting.
    pub cam_pending: bool,
}

impl Local {
    /// From the core's state.
    pub fn of(state: &ClientState) -> Self {
        let (mic, cam) = (&state.local.microphone, &state.local.camera);
        Self {
            mic_on: mic.capture == Capture::On,
            cam_on: cam.capture == Capture::On,
            // Asked for and not on yet: starting, or a wish kept until
            // admission. So "on or pending" is exactly what the core wants.
            mic_pending: mic.wanted && mic.capture != Capture::On,
            cam_pending: cam.wanted && cam.capture != Capture::On,
        }
    }

    /// The microphone is on or on its way: the value a toggle key negates.
    pub fn mic_wanted(&self) -> bool {
        self.mic_on || self.mic_pending
    }

    /// The camera is on or on its way.
    pub fn cam_wanted(&self) -> bool {
        self.cam_on || self.cam_pending
    }
}

/// One capture device as configured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeviceState {
    /// None configured.
    #[default]
    Unavailable,
    /// Configured and usable.
    Available,
    /// It failed the last time it ran.
    Failed,
}

impl DeviceState {
    /// Something to turn on (a failed device can be tried again).
    pub fn usable(self) -> bool {
        self != DeviceState::Unavailable
    }
}

/// The `devices` slot. Changes rarely.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Devices {
    /// The microphone.
    pub mic: DeviceState,
    /// The camera.
    pub cam: DeviceState,
}

/// The `choices` slot: the device ids the user picked, as the driver
/// listed them; `None` is the one configured at launch. Device names come
/// from the OS: a screen sanitizes them before drawing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choices {
    /// The microphone.
    pub microphone: Option<Arc<str>>,
    /// The camera.
    pub camera: Option<Arc<str>>,
    /// The speaker.
    pub speaker: Option<Arc<str>>,
}

impl Choices {
    /// From the core's state.
    pub fn of(state: &ClientState) -> Self {
        let id =
            |id: &Option<crate::model::DeviceId>| id.as_ref().map(|id| Arc::from(id.0.as_str()));
        Self {
            microphone: id(&state.local.microphone.selected),
            camera: id(&state.local.camera.selected),
            speaker: id(&state.local.speaker.selected),
        }
    }
}

/// Who a peer is, as far as the relay vouches.
///
/// Trust rule: a role or host flag may only ever come from meeting-api,
/// matched against a [`PeerIdentity::Verified`] user id the relay bound to
/// the session. An unverified peer is never host. Nothing in a heartbeat or
/// a display name may set a role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerIdentity {
    /// Seen only through its own packets; its user id is whatever it
    /// claims, so none is shown.
    Unverified,
    /// Announced by the relay.
    Verified {
        /// The id the relay announced.
        user_id: Arc<str>,
    },
}

/// One media stream from a peer, as the tile shows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamState {
    /// Not sending.
    #[default]
    Off,
    /// Sending, nothing decodable yet.
    WaitingKeyframe,
    /// Decoded and on screen.
    Live,
    /// Received but not decodable here.
    Undecodable,
    /// VP8 video, which this client cannot show.
    Vp8,
    /// Waiting for a keyframe after the stream failed again and again: the
    /// keyframe requests are backing off.
    Retrying,
    /// On screen but not decoded: more visible tiles than the decoder
    /// budget (the CLI's `--max-decoded-peers`).
    Paused,
}

/// A peer's `view` slot. See [`PeerIdentity`] for the trust rule. The
/// display name is untrusted network text: a screen sanitizes it before
/// drawing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerView {
    /// Who it is.
    pub identity: PeerIdentity,
    /// The relay's or meeting-api's name, else the user id; empty for an
    /// unverified peer (a screen picks a placeholder).
    pub display_name: Arc<str>,
    /// Its microphone is on.
    pub audio: bool,
    /// Its camera stream.
    pub camera: StreamState,
    /// Its screen share: [`StreamState::Off`] while it is not sharing. A
    /// share that is on but not on stage reads as waiting for a keyframe,
    /// as a hidden camera does; a screen asks for the stage when it is on.
    pub screen: StreamState,
    /// Nothing from it for two liveness windows; about to go.
    pub stale: bool,
    /// It has payload encryption on, which this client cannot read: none
    /// of its media plays or shows, so both streams read as off, and its
    /// mic flag is only what it last said readably. A screen says so on
    /// its tile instead of any stream state.
    pub unreadable: bool,
}

impl StreamState {
    /// One of a peer's streams as a tile shows it.
    pub fn of(peer: &Peer, stream: StreamKind) -> Self {
        if !peer.media.sends(stream) {
            return StreamState::Off;
        }
        match peer.stream(stream).slot {
            VideoSlot::Decoding => StreamState::Live,
            VideoSlot::WaitingKeyframe if peer.stream(stream).backoff > 0 => StreamState::Retrying,
            VideoSlot::None | VideoSlot::Wanted | VideoSlot::WaitingKeyframe => {
                StreamState::WaitingKeyframe
            }
            VideoSlot::Undecodable => StreamState::Undecodable,
            VideoSlot::Vp8 => StreamState::Vp8,
            VideoSlot::PausedOverBudget => StreamState::Paused,
        }
    }

    /// The stream is being sent.
    pub fn is_on(self) -> bool {
        self != StreamState::Off
    }
}

impl PeerView {
    /// From the core's peer.
    pub fn of(peer: &Peer) -> Self {
        let (identity, display_name) = match &peer.identity {
            Identity::Verified {
                user_id,
                display_name,
            } => (
                PeerIdentity::Verified {
                    user_id: Arc::from(user_id.0.as_str()),
                },
                Arc::from(display_name.as_deref().unwrap_or(user_id.0.as_str())),
            ),
            // A claimed id is not shown anywhere.
            Identity::Unverified => (PeerIdentity::Unverified, Arc::from("")),
        };
        let stream = |stream| {
            if peer.unreadable {
                StreamState::Off
            } else {
                StreamState::of(peer, stream)
            }
        };
        Self {
            identity,
            display_name,
            audio: peer.media.audio,
            camera: stream(StreamKind::Camera),
            screen: stream(StreamKind::Screen),
            stale: peer.is_stale(),
            unreadable: peer.unreadable,
        }
    }
}

/// A peer's `stats` slot, at the precision shown: whole fps (to 999), whole
/// kbps (to 999 999), loss in tenths of a percent (to 1000).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerStats {
    /// Frames per second.
    pub fps: u16,
    /// Kilobits per second.
    pub kbps: u32,
    /// Loss, tenths of a percent.
    pub loss_permille: u16,
}

impl PeerStats {
    /// Measured values at the precision shown.
    pub fn of(fps: f32, kbps: f32, loss_pct: f32) -> Self {
        let clean = |v: f32| if v.is_finite() { v.max(0.0) } else { 0.0 };
        Self {
            fps: clean(fps).min(999.0).round() as u16,
            kbps: clean(kbps).min(999_999.0).round() as u32,
            loss_permille: (clean(loss_pct).min(100.0) * 10.0).round() as u16,
        }
    }
}

/// One entry of the `notices` log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeEntry {
    /// Increases by one per notice, for the whole call.
    pub id: u64,
    /// When (monotonic ms).
    pub at_ms: u64,
    /// The line to show; already sanitized.
    pub text: Arc<str>,
}

/// The `notices` slot: the last [`Notices::KEEP`] notices, oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notices {
    /// Oldest first.
    pub entries: Arc<[NoticeEntry]>,
}

impl Notices {
    /// Entries kept.
    pub const KEEP: usize = 8;

    /// This log with `text` added at `at_ms`.
    pub fn with(&self, text: Arc<str>, at_ms: u64) -> Self {
        let id = self.entries.last().map_or(0, |last| last.id + 1);
        let skip = (self.entries.len() + 1).saturating_sub(Self::KEEP);
        let entries: Vec<NoticeEntry> = self
            .entries
            .iter()
            .skip(skip)
            .cloned()
            .chain([NoticeEntry { id, at_ms, text }])
            .collect();
        Self {
            entries: entries.into(),
        }
    }

    /// The newest entry.
    pub fn latest(&self) -> Option<&NoticeEntry> {
        self.entries.last()
    }
}

/// One person in the waiting room, as the host panel lists them. The name
/// is untrusted network text: a screen sanitizes it before drawing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiter {
    /// Their user id.
    pub user_id: Arc<str>,
    /// Their name as meeting-api lists it (the user id when it has none).
    pub display_name: Arc<str>,
    /// Admit or reject in flight for them.
    pub pending: Option<PendingAction>,
}

/// The `hosting` slot: host-ness and the waiting room, from meeting-api
/// only. `host_user` is the host's user id; a screen marks a peer as host
/// only when its relay-verified user id equals it (see [`PeerIdentity`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostView {
    /// The meeting host's user id, when meeting-api said.
    pub host_user: Option<Arc<str>>,
    /// Whether we may use host controls.
    pub role: HostRole,
    /// The waiting room setting, if known.
    pub waiting_room: Option<bool>,
    /// Who waits, in meeting-api's order (bounded by the core).
    pub waiting: Arc<[Waiter]>,
    /// How many wait in all; may exceed `waiting.len()`.
    pub total: u32,
    /// Admit-all in flight.
    pub admit_all_pending: bool,
    /// End-for-all in flight.
    pub end_pending: bool,
    /// A waiting-room toggle in flight, to this setting.
    pub toggle_pending: Option<bool>,
}

impl HostView {
    /// From the core's state.
    pub fn of(state: &ClientState) -> Self {
        let hosting = state.hosting();
        Self {
            host_user: hosting
                .host_user
                .as_ref()
                .map(|user| Arc::from(user.0.as_str())),
            role: hosting.role,
            waiting_room: hosting.waiting_room,
            waiting: hosting
                .waiting
                .iter()
                .map(|entry| Waiter {
                    user_id: Arc::from(entry.user_id.0.as_str()),
                    display_name: Arc::from(entry.display_name.as_str()),
                    pending: hosting.pending.get(&entry.user_id).copied(),
                })
                .collect(),
            total: hosting.waiting_total,
            admit_all_pending: hosting.admit_all_pending,
            end_pending: hosting.end_pending,
            toggle_pending: hosting.toggle_pending,
        }
    }

    /// We may use host controls now.
    pub fn is_host(&self) -> bool {
        self.role == HostRole::Host
    }

    /// The peer with this relay-verified identity hosts the meeting.
    pub fn hosts(&self, identity: &PeerIdentity) -> bool {
        match (identity, &self.host_user) {
            (PeerIdentity::Verified { user_id }, Some(host)) => user_id == host,
            _ => false,
        }
    }
}

/// One peer's slots. `M` is the platform's handles on what is read live;
/// natively a level meter and a frame buffer, compared by identity.
pub struct PeerSlots<B: SlotBackend, M: Clone + PartialEq + 'static> {
    /// Identity, name, media, stream state.
    pub view: B::Slot<PeerView>,
    /// Speaking, per its heartbeat.
    pub speaking: B::Slot<bool>,
    /// Receive stats, about once a second.
    pub stats: B::Slot<PeerStats>,
    /// Handles on what is read live.
    pub meters: B::Slot<M>,
}

impl<B: SlotBackend, M: Clone + PartialEq + 'static> Clone for PeerSlots<B, M> {
    fn clone(&self) -> Self {
        Self {
            view: self.view.clone(),
            speaking: self.speaking.clone(),
            stats: self.stats.clone(),
            meters: self.meters.clone(),
        }
    }
}

/// The peers' slots by session. Equal only to itself (by identity): a new
/// map is a membership change, and nothing else is.
pub struct PeerDirectory<B: SlotBackend, M: Clone + PartialEq + 'static>(
    pub Arc<BTreeMap<SessionId, PeerSlots<B, M>>>,
);

impl<B: SlotBackend, M: Clone + PartialEq + 'static> Clone for PeerDirectory<B, M> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<B: SlotBackend, M: Clone + PartialEq + 'static> PartialEq for PeerDirectory<B, M> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<B: SlotBackend, M: Clone + PartialEq + 'static> Default for PeerDirectory<B, M> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

/// Every slot of one call screen.
pub struct CallSlots<B: SlotBackend, M: Clone + PartialEq + 'static> {
    /// Who we are.
    pub me: B::Slot<Me>,
    /// Phase and times.
    pub connection: B::Slot<Connection>,
    /// The round trip.
    pub link: B::Slot<Link>,
    /// Our devices, on or starting.
    pub local: B::Slot<Local>,
    /// Our devices, there or failed.
    pub devices: B::Slot<Devices>,
    /// The devices the user picked.
    pub choices: B::Slot<Choices>,
    /// Session ids in join order, never reordered; not us.
    pub roster: B::Slot<Arc<[SessionId]>>,
    /// Each roster peer's slots, written with the roster.
    pub peers: B::Slot<PeerDirectory<B, M>>,
    /// The notice log.
    pub notices: B::Slot<Notices>,
    /// Host-ness and the waiting room.
    pub hosting: B::Slot<HostView>,
}

impl<B: SlotBackend, M: Clone + PartialEq + 'static> Clone for CallSlots<B, M> {
    fn clone(&self) -> Self {
        Self {
            me: self.me.clone(),
            connection: self.connection.clone(),
            link: self.link.clone(),
            local: self.local.clone(),
            devices: self.devices.clone(),
            choices: self.choices.clone(),
            roster: self.roster.clone(),
            peers: self.peers.clone(),
            notices: self.notices.clone(),
            hosting: self.hosting.clone(),
        }
    }
}

impl<B: SlotBackend, M: Clone + PartialEq + 'static> CallSlots<B, M> {
    /// Slots for a call that has not started, with `devices` as configured.
    pub fn new(backend: &B, devices: Devices) -> Self {
        Self {
            me: backend.slot(Me::default()),
            connection: backend.slot(Connection {
                phase: Phase::Joining,
                connected_at_ms: None,
            }),
            link: backend.slot(Link::default()),
            local: backend.slot(Local::default()),
            devices: backend.slot(devices),
            choices: backend.slot(Choices::default()),
            roster: backend.slot(Arc::from(Vec::new())),
            peers: backend.slot(PeerDirectory::default()),
            notices: backend.slot(Notices::default()),
            hosting: backend.slot(HostView::default()),
        }
    }

    /// One peer's slots, if it is on the roster.
    pub fn peer(&self, session: SessionId) -> Option<PeerSlots<B, M>> {
        self.peers.get().0.get(&session).cloned()
    }

    /// Makes the roster `order`: slots for new peers (from `peer` and
    /// `meters`), dropped for gone ones, the roster and directory written
    /// once each, and only if membership changed.
    pub fn set_roster(
        &self,
        backend: &B,
        order: &[SessionId],
        state: &ClientState,
        mut meters: impl FnMut(SessionId) -> M,
    ) -> bool {
        if *self.roster.get() == *order {
            return false;
        }
        let old = self.peers.get();
        let mut next = BTreeMap::new();
        for session in order {
            let slots = match old.0.get(session) {
                Some(slots) => slots.clone(),
                None => {
                    let Some(peer) = state.peer(*session) else {
                        continue;
                    };
                    PeerSlots {
                        view: backend.slot(PeerView::of(peer)),
                        speaking: backend.slot(peer.speaking),
                        stats: backend.slot(PeerStats::default()),
                        meters: backend.slot(meters(*session)),
                    }
                }
            };
            next.insert(*session, slots);
        }
        let order: Vec<SessionId> = order
            .iter()
            .copied()
            .filter(|session| next.contains_key(session))
            .collect();
        self.peers.set(PeerDirectory(Arc::new(next)));
        self.roster.set(order.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    /// A backend that counts notifications, single-threaded like a UI.
    #[derive(Default, Clone)]
    struct Counting(Rc<Cell<usize>>);

    #[derive(Clone)]
    struct CountingSlot<T> {
        value: Rc<RefCell<T>>,
        writes: Rc<Cell<usize>>,
        all: Rc<Cell<usize>>,
    }

    impl<T: Clone + PartialEq + 'static> Slot<T> for CountingSlot<T> {
        fn set(&self, value: T) -> bool {
            if *self.value.borrow() == value {
                return false;
            }
            *self.value.borrow_mut() = value;
            self.writes.set(self.writes.get() + 1);
            self.all.set(self.all.get() + 1);
            true
        }

        fn get(&self) -> T {
            self.value.borrow().clone()
        }
    }

    impl SlotBackend for Counting {
        type Slot<T: Clone + PartialEq + 'static> = CountingSlot<T>;
        fn slot<T: Clone + PartialEq + 'static>(&self, init: T) -> CountingSlot<T> {
            CountingSlot {
                value: Rc::new(RefCell::new(init)),
                writes: Rc::default(),
                all: self.0.clone(),
            }
        }
    }

    #[test]
    fn a_slot_notifies_only_on_change() {
        let backend = Counting::default();
        let slot = backend.slot(Link::default());
        assert!(!slot.set(Link::of(None)));
        assert!(slot.set(Link::of(Some(48.2))));
        assert!(!slot.set(Link::of(Some(47.9))), "48 ms either way");
        assert_eq!(slot.writes.get(), 1);
    }

    #[test]
    fn notices_keep_the_last_few_in_order() {
        let mut log = Notices::default();
        for i in 0..20u64 {
            log = log.with(Arc::from(format!("n{i}")), i * 10);
        }
        assert_eq!(log.entries.len(), Notices::KEEP);
        assert_eq!(log.entries[0].id, 12);
        assert_eq!(log.latest().map(|n| n.id), Some(19));
        assert_eq!(log.latest().map(|n| n.at_ms), Some(190));
    }

    #[test]
    fn stats_are_kept_at_the_precision_shown() {
        assert_eq!(
            PeerStats::of(24.2, 600.4, 0.04),
            PeerStats::of(23.8, 599.6, 0.0)
        );
        assert_ne!(
            PeerStats::of(24.2, 600.0, 0.0),
            PeerStats::of(30.0, 600.0, 0.0)
        );
        assert_eq!(
            PeerStats::of(f32::NAN, -3.0, 500.0),
            PeerStats {
                fps: 0,
                kbps: 0,
                loss_permille: 1000
            }
        );
    }

    /// The host badge follows the relay-verified user id, never a name, and
    /// an unverified peer is never host.
    #[test]
    fn only_a_verified_user_id_hosts() {
        let host = HostView {
            host_user: Some(Arc::from("ana@x")),
            ..HostView::default()
        };
        assert!(host.hosts(&PeerIdentity::Verified {
            user_id: Arc::from("ana@x")
        }));
        assert!(!host.hosts(&PeerIdentity::Verified {
            user_id: Arc::from("ana@y")
        }));
        assert!(!host.hosts(&PeerIdentity::Unverified));
        assert!(!HostView::default().hosts(&PeerIdentity::Verified {
            user_id: Arc::from("ana@x")
        }));
    }

    #[test]
    fn an_unreadable_peer_shows_no_stream_state() {
        use crate::model::PeerMedia;
        let mut peer = Peer::new(
            Identity::Unverified,
            PeerMedia {
                audio: true,
                video: true,
                screen: true,
            },
        );
        assert_eq!(PeerView::of(&peer).camera, StreamState::WaitingKeyframe);
        peer.unreadable = true;
        let view = PeerView::of(&peer);
        assert!(view.unreadable);
        assert_eq!(
            (view.camera, view.screen),
            (StreamState::Off, StreamState::Off)
        );
    }

    #[test]
    fn the_same_roster_is_no_write() {
        use crate::model::{Config, PeerMedia};
        let backend = Counting::default();
        let slots: CallSlots<Counting, ()> = CallSlots::new(&backend, Devices::default());
        let mut state = ClientState::new(Config::single_relay());
        state.roster.insert(
            SessionId(1),
            Peer::new(Identity::Unverified, PeerMedia::default()),
        );
        let order = [SessionId(1)];
        assert!(slots.set_roster(&backend, &order, &state, |_| ()));
        let writes = backend.0.get();
        assert!(!slots.set_roster(&backend, &order, &state, |_| ()));
        assert_eq!(backend.0.get(), writes);
        assert!(slots.peer(SessionId(1)).is_some());
        assert!(slots.set_roster(&backend, &[], &state, |_| ()));
        assert!(slots.peer(SessionId(1)).is_none(), "dropped on remove");
    }
}
