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
//! The call screen's slots, natively: [`videocall_core::view`]'s slots over
//! `tokio::sync::watch`, and the handle the TUI reads them through.
//!
//! [`WatchSlot::set`] uses `send_if_modified`, so an unchanged value is no
//! write and no wakeup. Every slot of one screen shares one [`Notify`]: any
//! change wakes the screen once, however many slots one step touched.
//! Levels and decoded frames are not slot values; each peer's
//! [`PeerMeters`] hands the screen the atomics and frame slot it reads live.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use tokio::sync::{watch, Notify};
use videocall_core::model::SessionId;
use videocall_core::view::{
    CallSlots, Choices, Devices, Local, PeerDirectory, PeerSlots, PeerStats, PeerView, Slot,
    SlotBackend,
};

use super::state::FrameSlot;
use crate::devices::DeviceLists;
use crate::producers::preview::SelfPreview;

/// Slots over `watch`, all ringing one [`Notify`].
#[derive(Clone, Default)]
pub struct WatchBackend {
    changed: Arc<Notify>,
}

/// One slot. Cheap to clone.
pub struct WatchSlot<T> {
    tx: Arc<watch::Sender<T>>,
    changed: Arc<Notify>,
}

impl<T> Clone for WatchSlot<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            changed: self.changed.clone(),
        }
    }
}

impl<T> WatchSlot<T> {
    /// A receiver of this slot alone, for a native consumer that wants to
    /// wait on one value.
    pub fn subscribe(&self) -> watch::Receiver<T> {
        self.tx.subscribe()
    }
}

impl<T: Clone + PartialEq + 'static> Slot<T> for WatchSlot<T> {
    fn set(&self, value: T) -> bool {
        let changed = self.tx.send_if_modified(|current| {
            if *current == value {
                return false;
            }
            *current = value;
            true
        });
        if changed {
            self.changed.notify_one();
        }
        changed
    }

    fn get(&self) -> T {
        self.tx.borrow().clone()
    }
}

impl SlotBackend for WatchBackend {
    type Slot<T: Clone + PartialEq + 'static> = WatchSlot<T>;

    fn slot<T: Clone + PartialEq + 'static>(&self, init: T) -> WatchSlot<T> {
        WatchSlot {
            tx: Arc::new(watch::channel(init).0),
            changed: self.changed.clone(),
        }
    }
}

/// What the screen reads live for one peer, compared by identity: a new
/// meter or frame slot is a change, a new level or frame is not.
#[derive(Clone, Default)]
pub struct PeerMeters {
    /// f32 bits, 0.0..=1.0, RMS of the decoded audio; written by playback.
    pub level: Arc<AtomicU32>,
    /// Written by the peer's camera decoder.
    pub video: Arc<FrameSlot>,
    /// Written by the peer's screen-share decoder.
    pub screen: Arc<FrameSlot>,
}

impl PartialEq for PeerMeters {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.level, &other.level)
            && Arc::ptr_eq(&self.video, &other.video)
            && Arc::ptr_eq(&self.screen, &other.screen)
    }
}

impl std::fmt::Debug for PeerMeters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PeerMeters")
    }
}

/// This screen's slots.
pub type Slots = CallSlots<WatchBackend, PeerMeters>;
/// One peer's slots.
pub type PeerSlotsNative = PeerSlots<WatchBackend, PeerMeters>;

/// The screen's side of a call: the slots, the bell they ring, and the
/// two things read live outside them. Cheap to clone.
#[derive(Clone)]
pub struct CallScreen {
    pub backend: WatchBackend,
    pub slots: Slots,
    pub meeting_id: Arc<str>,
    /// Our microphone's level (f32 bits), 0 while it is off.
    pub mic_level: Arc<AtomicU32>,
    /// The devices there are to pick from, listed off the screen's thread
    /// when the picker opens.
    pub device_lists: WatchSlot<DeviceLists>,
    /// Our camera as the encoder sees it, for the self view.
    pub preview: Arc<SelfPreview>,
    /// The devices configured at launch (`--audio-device`, `-v`,
    /// `--audio-output-device`), what is in use until the user picks.
    pub launch_choices: Choices,
    /// The meeting's invite link, when the app origin is known.
    pub invite_url: Option<Arc<str>>,
    /// The writer is gone: nothing will change any more.
    closed: Arc<AtomicBool>,
}

impl CallScreen {
    /// Slots for a call to `meeting_id` with `devices` as configured.
    pub fn new(meeting_id: &str, devices: Devices) -> Self {
        let backend = WatchBackend::default();
        let slots = CallSlots::new(&backend, devices);
        Self {
            device_lists: backend.slot(DeviceLists::default()),
            backend,
            slots,
            meeting_id: Arc::from(meeting_id),
            mic_level: Arc::default(),
            preview: Arc::default(),
            launch_choices: Choices::default(),
            invite_url: None,
            closed: Arc::default(),
        }
    }

    /// Nothing will write these slots again (the call pipeline ended,
    /// however it ended). Wakes the screen.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.backend.changed.notify_one();
    }

    /// See [`CallScreen::close`].
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Waits for any slot to change (a change since the last wait counts).
    pub async fn changed(&self) {
        self.backend.changed.notified().await;
    }

    /// Our microphone's level, 0.0..=1.0.
    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level.load(Ordering::Relaxed))
    }

    /// The local slot.
    pub fn local(&self) -> Local {
        self.slots.local.get()
    }

    /// Adds a peer with these values at the end of the roster, or replaces
    /// its values. For screens fed by something other than the core (the
    /// demo, tests).
    pub fn put_peer(
        &self,
        session: SessionId,
        view: PeerView,
        speaking: bool,
        stats: PeerStats,
        meters: PeerMeters,
    ) {
        if let Some(slots) = self.slots.peer(session) {
            slots.view.set(view);
            slots.speaking.set(speaking);
            slots.stats.set(stats);
            slots.meters.set(meters);
            return;
        }
        let mut directory = (*self.slots.peers.get().0).clone();
        directory.insert(
            session,
            PeerSlots {
                view: self.backend.slot(view),
                speaking: self.backend.slot(speaking),
                stats: self.backend.slot(stats),
                meters: self.backend.slot(meters),
            },
        );
        let mut order: Vec<SessionId> = self.slots.roster.get().to_vec();
        order.push(session);
        self.slots.peers.set(PeerDirectory(Arc::new(directory)));
        self.slots.roster.set(order.into());
    }

    /// Drops a peer (demo, tests).
    pub fn remove_peer(&self, session: SessionId) {
        let mut directory = (*self.slots.peers.get().0).clone();
        directory.remove(&session);
        let order: Vec<SessionId> = self
            .slots
            .roster
            .get()
            .iter()
            .copied()
            .filter(|s| *s != session)
            .collect();
        self.slots.peers.set(PeerDirectory(Arc::new(directory)));
        self.slots.roster.set(order.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_change_rings_once_and_no_change_does_not_ring() {
        let screen = CallScreen::new("m", Devices::default());
        let local = Local {
            mic_on: true,
            ..Local::default()
        };
        assert!(screen.slots.local.set(local));
        assert!(screen.slots.local.set(Local::default()));
        // Two changes, one wakeup waiting.
        tokio::time::timeout(std::time::Duration::from_millis(50), screen.changed())
            .await
            .expect("rang");
        assert!(!screen.slots.local.set(Local::default()), "same value");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), screen.changed())
                .await
                .is_err(),
            "nothing changed"
        );
    }
}
