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

//! What the call pipeline and the screen share besides the slots
//! ([`super::screen`]): the frame slots decode actors paint into, the
//! measured stats, the tile status the screen derives, and the commands it
//! sends (`tokio::sync::mpsc`, bound 16).
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use videocall_core::model::{DeviceKind, HostAction};
use videocall_core::view::{PeerView, StreamState};

/// What the driver measures of a peer's stream (the slots keep it at the
/// precision shown).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PeerStats {
    pub fps: f32,
    pub kbps: f32,
    /// 0.0..=100.0, from sequence gaps over the last few seconds.
    pub loss_pct: f32,
}

/// What a tile says about a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerStatus {
    Live,
    /// Video is on but nothing decodable has arrived yet.
    WaitingKeyframe,
    /// We receive packets but cannot decode this peer's video.
    Undecodable,
    /// Its video is VP8, which this client cannot show.
    Vp8,
    /// Waiting for a keyframe after the stream failed again and again.
    Retrying,
    /// No packets for a while; about to be removed.
    Stale,
    /// On screen, but not decoded: more visible tiles than
    /// `--max-decoded-peers`. The client core hands the decoders to the
    /// first tiles in `SetVisible` order.
    Paused,
}

/// RGB24, already scaled to the tile's pixel size (cols x rows*2).
pub struct TileFrame {
    pub w: u16,
    pub h: u16,
    pub rgb: Box<[u8]>,
    /// Increments per decoded frame; the TUI redraws a tile only when it changes.
    pub seq: u64,
    pub decoded_at: Instant,
}

/// Lock is held only to clone or swap the Arc. The second field is the
/// `seq` of the frame the screen last drew, so a decoder can skip
/// converting pictures nobody will see (see [`FrameSlot::awaiting_draw`]).
/// The third counts pictures its decoders decoded, for the logs.
#[derive(Default)]
pub struct FrameSlot(
    pub Mutex<Option<Arc<TileFrame>>>,
    AtomicU64,
    AtomicU64,
    /// When its decoder last fell behind and dropped frames
    /// (`session::mono_ms`, 0 for never).
    AtomicU64,
);

/// How long a tile says "too slow to decode" after its decoder dropped
/// frames to catch up.
pub const OVERLOAD_SHOWN_MS: u64 = 3_000;

impl FrameSlot {
    /// A decoder writing here decoded one more picture.
    pub fn count_decoded(&self) {
        self.2.fetch_add(1, Ordering::Relaxed);
    }

    /// Its decoder fell behind (or over its pixel budget) and dropped
    /// frames.
    pub fn mark_overloaded(&self) {
        self.3
            .store((crate::session::mono_ms() as u64).max(1), Ordering::Relaxed);
    }

    /// Its decoder dropped frames to catch up in the last
    /// [`OVERLOAD_SHOWN_MS`].
    pub fn overloaded(&self) -> bool {
        let at = self.3.load(Ordering::Relaxed);
        at != 0 && (crate::session::mono_ms() as u64).saturating_sub(at) < OVERLOAD_SHOWN_MS
    }

    /// Pictures decoded into this slot so far.
    pub fn decoded(&self) -> u64 {
        self.2.load(Ordering::Relaxed)
    }

    /// The screen drew the frame numbered `seq`.
    pub fn mark_drawn(&self, seq: u64) {
        self.1.store(seq, Ordering::Relaxed);
    }

    /// The slot holds a frame the screen has not drawn yet: converting
    /// another one now would be overwritten unseen.
    pub fn awaiting_draw(&self) -> bool {
        let current = match self.0.lock() {
            Ok(frame) => frame.as_ref().map(|f| f.seq),
            Err(poisoned) => poisoned.into_inner().as_ref().map(|f| f.seq),
        };
        current.is_some_and(|seq| seq != self.1.load(Ordering::Relaxed))
    }
}

impl PeerStatus {
    /// A tile's status from the peer's `view` slot.
    pub fn of(view: &PeerView) -> Self {
        if view.stale {
            return PeerStatus::Stale;
        }
        match view.camera {
            StreamState::Off | StreamState::Live => PeerStatus::Live,
            StreamState::WaitingKeyframe => PeerStatus::WaitingKeyframe,
            StreamState::Undecodable => PeerStatus::Undecodable,
            StreamState::Vp8 => PeerStatus::Vp8,
            StreamState::Retrying => PeerStatus::Retrying,
            StreamState::Paused => PeerStatus::Paused,
        }
    }
}

/// The screen's commands: intents, not toggles. Setting what is already
/// set does nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum UiCommand {
    SetMic(bool),
    SetCam(bool),
    /// The set of camera tiles on screen right now and their pixel size
    /// (w, h). Peers not listed are hidden: the pipeline stops decoding
    /// their camera.
    SetVisible(Vec<(u64, u16, u16)>),
    /// The peer whose shared screen is on stage and the stage's pixel
    /// size, or none. Only that share is decoded.
    SetStage(Option<(u64, u16, u16)>),
    /// List the devices again (the picker opened): into the screen's
    /// `device_lists` slot.
    RefreshDevices,
    /// Use this device from now on (an id from the lists).
    SelectDevice(DeviceKind, String),
    /// A host control: admit, reject, admit all, end for all, or the
    /// waiting-room toggle. The core sends it only while we host.
    Host(HostAction),
    Leave,
}
