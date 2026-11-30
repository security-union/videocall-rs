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

//! The self view: our own camera, as the encoder sees it, on a tile.
//!
//! The encoder thread offers each I420 frame before it encodes it. The
//! preview takes one every [`PREVIEW_INTERVAL_MS`] while the screen shows the
//! tile, shrinks it to the tile's size (not mirrored, like the browser's
//! self view: we see what the others see), then drops it into a
//! [`FrameSlot`] that holds only the latest frame. Nothing waits: no queue,
//! no lock held across the conversion, a frame the screen has not drawn yet
//! is never replaced. Hidden, or with the camera off, an offered frame costs
//! two atomic loads.
//!
//! Ten frames a second is enough to check framing and lighting, and keeps
//! the conversion (a tile is about 40x22 pixels) off the encoder's budget:
//! the camera runs at up to 30 fps and the encoder needs that time.
//!
//! Each camera start has a generation (the capture actor's). Only the
//! encoder of the current start may write, so a stopping camera's last
//! frame never shows up on the next one's tile.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::call::state::{FrameSlot, TileFrame};
use crate::call::video::{downscale_i420_to_rgb, fit_inside};

/// The least time between two preview frames: 10 fps.
pub const PREVIEW_INTERVAL_MS: u64 = 100;

/// The self view's state, shared by the screen, the capture actor and the
/// encoder thread.
pub struct SelfPreview {
    /// The screen shows the tile.
    shown: AtomicBool,
    /// The tile's video size in pixels, `w << 16 | h`; 0 before the first
    /// draw.
    tile: AtomicU32,
    /// The camera start that may write (0: none).
    generation: AtomicU64,
    /// When the last frame was taken, in ms since `epoch`.
    last_ms: AtomicU64,
    seq: AtomicU64,
    epoch: Instant,
    slot: Arc<FrameSlot>,
}

impl std::fmt::Debug for SelfPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelfPreview")
            .field("shown", &self.shown.load(Ordering::Relaxed))
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for SelfPreview {
    fn default() -> Self {
        Self {
            shown: AtomicBool::new(false),
            tile: AtomicU32::new(0),
            generation: AtomicU64::new(0),
            last_ms: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            epoch: Instant::now(),
            slot: Arc::new(FrameSlot::default()),
        }
    }
}

impl SelfPreview {
    /// The slot the screen draws from.
    pub fn slot(&self) -> &Arc<FrameSlot> {
        &self.slot
    }

    /// The screen shows the tile at `w` x `h` pixels, or hides it.
    pub fn set_shown(&self, shown: bool, w: u16, h: u16) {
        self.shown.store(shown, Ordering::Relaxed);
        if shown {
            self.tile
                .store(u32::from(w) << 16 | u32::from(h), Ordering::Relaxed);
        }
    }

    /// Camera start `generation` is opening: only its encoder writes from
    /// now on, onto an empty slot.
    pub fn begin(&self, generation: u64) {
        self.generation.store(generation, Ordering::Relaxed);
        self.last_ms.store(0, Ordering::Relaxed);
        self.clear();
    }

    /// The camera stopped or failed: nobody writes, the slot is empty.
    pub fn end(&self) {
        self.generation.store(0, Ordering::Relaxed);
        self.clear();
    }

    fn clear(&self) {
        let mut frame = match self.slot.0.lock() {
            Ok(frame) => frame,
            Err(poisoned) => poisoned.into_inner(),
        };
        *frame = None;
    }

    /// The encoder of camera start `generation` offers an I420 frame. Takes
    /// it only when shown, current, due, and the last one was drawn.
    pub fn offer(&self, generation: u64, i420: &[u8], width: u32, height: u32) {
        if !self.shown.load(Ordering::Relaxed)
            || generation == 0
            || self.generation.load(Ordering::Relaxed) != generation
        {
            return;
        }
        let now_ms = (self.epoch.elapsed().as_millis() as u64).max(1);
        let last = self.last_ms.load(Ordering::Relaxed);
        if last != 0 && now_ms.saturating_sub(last) < PREVIEW_INTERVAL_MS {
            return;
        }
        if self.slot.awaiting_draw() {
            return;
        }
        let tile = self.tile.load(Ordering::Relaxed);
        let (tile_w, tile_h) = ((tile >> 16) as u16, (tile & 0xffff) as u16);
        let (w, h) = fit_inside(width, height, tile_w, tile_h);
        let Some(rgb) = downscale_i420_to_rgb(i420, width, height, w, h) else {
            return;
        };
        self.last_ms.store(now_ms, Ordering::Relaxed);
        let frame = Arc::new(TileFrame {
            w,
            h,
            rgb: rgb.into_boxed_slice(),
            seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            decoded_at: Instant::now(),
        });
        let mut slot = match self.slot.0.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        // A stop between the check and here wins: its slot stays empty.
        if self.generation.load(Ordering::Relaxed) == generation {
            *slot = Some(frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4x2 I420 frame whose left half is black and right half white.
    fn half_white() -> Vec<u8> {
        let mut frame = vec![0u8; 4 * 2 + 2 * 2];
        for row in 0..2 {
            frame[row * 4 + 2] = 235;
            frame[row * 4 + 3] = 235;
        }
        frame[8..].fill(128);
        frame
    }

    fn frame(preview: &SelfPreview) -> Option<Arc<TileFrame>> {
        preview.slot().0.lock().ok().and_then(|f| f.clone())
    }

    /// The tile is not mirrored, as the browser's self view is not: what the
    /// camera has on its right stays on the right, as the others see it.
    #[test]
    fn the_self_view_is_not_mirrored() {
        let preview = SelfPreview::default();
        preview.set_shown(true, 4, 2);
        preview.begin(1);
        preview.offer(1, &half_white(), 4, 2);
        let frame = frame(&preview).expect("a frame");
        assert_eq!((frame.w, frame.h), (4, 2));
        assert!(frame.rgb[0] < 50, "left stays black: {:?}", frame.rgb);
        assert!(frame.rgb[3 * 3] > 200, "right stays white");
    }

    /// Hidden, from an old start, or before the last one was drawn: no
    /// work, nothing written.
    #[test]
    fn it_takes_frames_only_when_shown_current_and_drawn() {
        let preview = SelfPreview::default();
        preview.begin(2);
        preview.offer(2, &half_white(), 4, 2);
        assert!(frame(&preview).is_none(), "hidden");
        preview.set_shown(true, 4, 2);
        preview.offer(1, &half_white(), 4, 2);
        assert!(frame(&preview).is_none(), "an older camera start");
        preview.offer(2, &half_white(), 4, 2);
        let first = frame(&preview).expect("a frame").seq;
        // Due again (0: never taken), but the screen has not drawn it.
        preview.last_ms.store(0, Ordering::Relaxed);
        preview.offer(2, &half_white(), 4, 2);
        assert_eq!(frame(&preview).map(|f| f.seq), Some(first));
        preview.slot().mark_drawn(first);
        preview.last_ms.store(0, Ordering::Relaxed);
        preview.offer(2, &half_white(), 4, 2);
        assert_eq!(frame(&preview).map(|f| f.seq), Some(first + 1));
        preview.end();
        assert!(frame(&preview).is_none(), "camera off: empty");
        preview.offer(2, &half_white(), 4, 2);
        assert!(
            frame(&preview).is_none(),
            "the stopped start no longer writes"
        );
    }

    /// At most one frame per interval.
    #[test]
    fn it_is_rate_limited() {
        let preview = SelfPreview::default();
        preview.set_shown(true, 4, 2);
        preview.begin(1);
        preview.offer(1, &half_white(), 4, 2);
        let first = frame(&preview).expect("a frame").seq;
        preview.slot().mark_drawn(first);
        preview.offer(1, &half_white(), 4, 2);
        assert_eq!(frame(&preview).map(|f| f.seq), Some(first), "too soon");
    }
}
