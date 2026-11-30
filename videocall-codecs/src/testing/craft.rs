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

//! Hand-built VP9 packets for decoder robustness tests: valid uncompressed
//! headers with chosen fields, followed by compressed headers and tile data
//! that are all zero (which decode: every bool reads its likelier branch) or
//! random. A hostile sender can produce exactly these, so the decoder's
//! memory and time limits are tested against them.
//!
//! [`StreamGen`] is the structure-aware fuzzer's generator: keyframes,
//! intra-only, inter and show-existing frames with random header fields,
//! sizes from 1 to 600 (often near the 2x-up / 16x-down reference scaling
//! window), optionally packed into superframes.

/// MSB-first bit writer for uncompressed headers.
#[derive(Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    /// Appends the low `count` bits of `value`, most significant first.
    pub fn put(&mut self, value: u32, count: u32) {
        for i in (0..count).rev() {
            if self.bits.is_multiple_of(8) {
                self.bytes.push(0);
            }
            let last = self.bytes.len() - 1;
            self.bytes[last] |= (((value >> i) & 1) as u8) << (7 - self.bits % 8);
            self.bits += 1;
        }
    }

    /// The bytes written so far (the last one zero-padded).
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// `(min, max)` log2 tile columns VP9 allows for a frame `width` wide.
pub fn tile_cols_log2_bounds(width: u32) -> (u32, u32) {
    let sb_cols = width.div_ceil(8).div_ceil(8);
    let mut min = 0;
    while (64u32 << min) < sb_cols {
        min += 1;
    }
    let mut max = 1;
    while (sb_cols >> max) >= 4 {
        max += 1;
    }
    (min, max - 1)
}

/// Writes the minimum tile columns (an increment bit only when more are
/// allowed) and one tile row; returns the tile count.
fn put_min_tiles(b: &mut BitWriter, width: u32) -> usize {
    let (min, max) = tile_cols_log2_bounds(width);
    if max > min {
        b.put(0, 1);
    }
    b.put(0, 1);
    1 << min
}

/// Zero tile bytes that are always enough for a `w` x `h` frame (all-zero
/// tile data codes every block as the cheapest choice, using about one
/// byte per 240 pixels).
pub fn zero_tile_len(w: u32, h: u32) -> usize {
    (w as usize * h as usize) / 64 + 1024
}

/// The loop filter, quantizer and segmentation fields shared by every
/// crafted frame: `filter_level`, sharpness 0, no deltas, q 60, no
/// segmentation.
fn put_lf_q_seg(b: &mut BitWriter, filter_level: u32) {
    b.put(filter_level, 6);
    b.put(0, 3);
    b.put(0, 1);
    b.put(60, 8);
    b.put(0, 3);
    b.put(0, 1);
}

/// Compressed header (zero bytes, 128 of them) plus `tiles` zero tiles of
/// `tile_len` bytes each, after the uncompressed header in `b`.
fn finish(mut b: BitWriter, tiles: usize, tile_len: usize) -> Vec<u8> {
    const HEADER: usize = 128;
    b.put(HEADER as u32, 16);
    let mut out = b.into_bytes();
    out.resize(out.len() + HEADER, 0);
    for t in 0..tiles {
        if t + 1 < tiles {
            out.extend_from_slice(&(tile_len as u32).to_be_bytes());
        }
        out.resize(out.len() + tile_len, 0);
    }
    out
}

/// A shown keyframe of `w` x `h` with all-zero compressed data.
/// `tile_len` zero bytes per tile; [`zero_tile_len`] always decodes.
pub fn keyframe(w: u32, h: u32, tile_len: usize) -> Vec<u8> {
    let mut b = BitWriter::default();
    b.put(2, 2); // frame marker
    b.put(0, 2); // profile 0
    b.put(0, 1); // not show-existing
    b.put(0, 1); // keyframe
    b.put(1, 1); // shown
    b.put(0, 1); // not error resilient
    b.put(0x49_83_42, 24);
    b.put(0, 3); // colour space
    b.put(0, 1); // studio range
    b.put(w - 1, 16);
    b.put(h - 1, 16);
    b.put(0, 1); // no render size
    b.put(1, 1); // refresh frame context
    b.put(0, 1); // not frame parallel
    b.put(0, 2); // frame context 0
    put_lf_q_seg(&mut b, 0);
    let tiles = put_min_tiles(&mut b, w);
    finish(b, tiles, tile_len)
}

/// A shown inter frame of `w` x `h` (an explicit size, so it may differ from
/// its references within VP9's scaling window), predicting from slots 0, 1
/// and 2 and refreshing the slots in `refresh`, all-zero compressed data.
pub fn inter_frame(w: u32, h: u32, refresh: u8, tile_len: usize) -> Vec<u8> {
    let mut b = BitWriter::default();
    b.put(2, 2);
    b.put(0, 2);
    b.put(0, 1);
    b.put(1, 1); // inter
    b.put(1, 1); // shown
    b.put(0, 1); // not error resilient
    b.put(0, 2); // reset frame context: no
    b.put(u32::from(refresh), 8);
    for slot in 0..3 {
        b.put(slot, 3);
        b.put(0, 1); // sign bias
    }
    b.put(0, 3); // size from no reference: explicit
    b.put(w - 1, 16);
    b.put(h - 1, 16);
    b.put(0, 1); // no render size
    b.put(0, 1); // no high-precision mvs
    b.put(0, 1); // not switchable
    b.put(0, 2); // eighttap
    b.put(1, 1); // refresh frame context
    b.put(0, 1); // not frame parallel
    b.put(0, 2);
    put_lf_q_seg(&mut b, 0);
    let tiles = put_min_tiles(&mut b, w);
    finish(b, tiles, tile_len)
}

/// Packs `frames` into one superframe with an index (4-byte sizes).
pub fn superframe(frames: &[Vec<u8>]) -> Vec<u8> {
    assert!(
        (1..=8).contains(&frames.len()),
        "a superframe holds 1 to 8 frames"
    );
    let marker = 0xc0 | (3 << 3) | (frames.len() as u8 - 1);
    let mut out: Vec<u8> = frames.concat();
    out.push(marker);
    for frame in frames {
        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
    }
    out.push(marker);
    out
}

/// xorshift64*, deterministic across runs and platforms.
#[derive(Clone)]
pub struct Rng(pub u64);

impl Rng {
    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform in `0..n` (`0` when `n` is 0).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    /// One random bit.
    pub fn bit(&mut self) -> u32 {
        (self.next_u64() >> 40) as u32 & 1
    }

    /// True `percent` percent of the time.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// What kind of frame [`StreamGen::frame`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Key,
    IntraOnly,
    Inter,
    ShowExisting,
}

/// The structure-aware generator: it remembers the size it gave each
/// reference slot, so inter frames usually reference real slots and pick
/// sizes in or just outside the scaling window.
pub struct StreamGen {
    /// The random source.
    pub rng: Rng,
    sizes: [Option<(u32, u32)>; 8],
    saved: [Option<(u32, u32)>; 8],
}

impl StreamGen {
    /// A generator seeded with `seed` (any value; 0 is remapped).
    pub fn new(seed: u64) -> Self {
        Self {
            rng: Rng(seed | 1),
            sizes: [None; 8],
            saved: [None; 8],
        }
    }

    /// Forget the slot sizes of the last frame (it failed to decode).
    pub fn rollback(&mut self) {
        self.sizes = self.saved;
    }

    fn dim(&mut self, base: Option<u32>) -> u32 {
        let r = &mut self.rng;
        match base {
            Some(b) if r.chance(80) => {
                if r.chance(10) {
                    // Just outside the 2x-up window.
                    (b / 2).saturating_sub(1).max(1)
                } else {
                    let lo = (b / 2).max(1);
                    let hi = (b * 16).clamp(lo, 600);
                    lo + r.below(u64::from(hi - lo + 1)) as u32
                }
            }
            _ => match r.below(6) {
                0 => 1 + r.below(8) as u32,
                1 => 1 + r.below(72) as u32,
                2 => 60 + r.below(10) as u32,
                3 => 1 + r.below(600) as u32,
                4 => 8 * (1 + r.below(40) as u32),
                _ => 64 * (1 + r.below(6) as u32) + r.below(3) as u32,
            },
        }
    }

    /// One frame of `kind` with random header fields and payload.
    pub fn frame(&mut self, kind: FrameKind) -> Vec<u8> {
        self.saved = self.sizes;
        let mut b = BitWriter::default();
        b.put(2, 2);
        b.put(0, 2);
        if kind == FrameKind::ShowExisting {
            b.put(1, 1);
            b.put(self.rng.below(8) as u32, 3);
            return b.into_bytes();
        }
        b.put(0, 1);
        let key = kind == FrameKind::Key;
        b.put(u32::from(!key), 1);
        let show = kind != FrameKind::IntraOnly && self.rng.chance(85);
        b.put(u32::from(show), 1);
        let error_resilient = self.rng.chance(20);
        b.put(u32::from(error_resilient), 1);
        let (w, h);
        let mut refresh = 0xffu32;
        if key {
            b.put(0x49_83_42, 24);
            b.put(self.rng.below(7) as u32, 3);
            b.put(self.rng.bit(), 1);
            w = self.dim(None);
            h = self.dim(None);
            b.put(w - 1, 16);
            b.put(h - 1, 16);
            let render = self.rng.bit();
            b.put(render, 1);
            if render == 1 {
                b.put(self.rng.below(1 << 32) as u32, 32);
            }
        } else {
            if !show {
                b.put(u32::from(kind == FrameKind::IntraOnly), 1);
            }
            if !error_resilient {
                b.put(self.rng.below(4) as u32, 2);
            }
            refresh = self.rng.below(256) as u32;
            if kind == FrameKind::IntraOnly {
                b.put(0x49_83_42, 24);
                b.put(refresh, 8);
                w = self.dim(None);
                h = self.dim(None);
                b.put(w - 1, 16);
                b.put(h - 1, 16);
                b.put(0, 1);
            } else {
                b.put(refresh, 8);
                let mut slots = [0usize; 3];
                for slot in slots.iter_mut() {
                    *slot = self.rng.below(8) as usize;
                    b.put(*slot as u32, 3);
                    b.put(self.rng.bit(), 1);
                }
                let mut found = None;
                for slot in slots {
                    if self.rng.chance(40) {
                        b.put(1, 1);
                        found = self.sizes[slot];
                        break;
                    }
                    b.put(0, 1);
                }
                match found {
                    Some(size) => (w, h) = size,
                    None => {
                        let base = self.sizes[slots[0]];
                        w = self.dim(base.map(|s| s.0));
                        h = self.dim(base.map(|s| s.1));
                        b.put(w - 1, 16);
                        b.put(h - 1, 16);
                    }
                }
                b.put(self.rng.bit(), 1); // render size
                b.put(self.rng.bit(), 1); // high-precision mvs
                let switchable = self.rng.bit();
                b.put(switchable, 1);
                if switchable == 0 {
                    b.put(self.rng.below(4) as u32, 2);
                }
            }
        }
        if !error_resilient {
            b.put(self.rng.bit(), 1);
            b.put(self.rng.bit(), 1);
        }
        b.put(self.rng.below(4) as u32, 2);
        self.loop_filter(&mut b);
        let lossless = self.rng.chance(10);
        b.put(
            if lossless {
                0
            } else {
                self.rng.below(256) as u32
            },
            8,
        );
        for _ in 0..3 {
            if lossless || self.rng.chance(60) {
                b.put(0, 1);
            } else {
                b.put(1, 1);
                b.put(self.rng.below(32) as u32, 5);
            }
        }
        self.segmentation(&mut b);
        let (min, max) = tile_cols_log2_bounds(w);
        let mut log2_cols = min;
        for _ in min..max {
            let more = self.rng.chance(50);
            b.put(u32::from(more), 1);
            if !more {
                break;
            }
            log2_cols += 1;
        }
        let log2_rows = self.rng.below(3) as u32;
        b.put(u32::from(log2_rows > 0), 1);
        if log2_rows > 0 {
            b.put(u32::from(log2_rows > 1), 1);
        }
        let header_len = 8 + self.rng.below(300) as usize;
        let sparse_header = self.rng.chance(50);
        b.put(header_len as u32, 16);
        let mut out = b.into_bytes();
        for i in 0..header_len {
            let v = self.rng.next_u64() as u8;
            // The bool decoder's marker bit must be 0.
            out.push(match (i, sparse_header) {
                (0, _) => v & 0x7f,
                (_, true) => v & 0x01,
                _ => v,
            });
        }
        let tiles = 1usize << (log2_cols + log2_rows);
        let blocks = u64::from(w.div_ceil(8)) * u64::from(h.div_ceil(8));
        for t in 0..tiles {
            let scale = 1 + self.rng.below(80);
            let len = 1 + self.rng.below(8 + blocks * scale) as usize;
            let mut data: Vec<u8> = (0..len).map(|_| self.rng.next_u64() as u8).collect();
            data[0] &= 0x7f;
            if self.rng.chance(30) {
                for x in data.iter_mut().skip(1) {
                    *x = if self.rng.chance(50) { 0 } else { *x & 0x0f };
                }
            }
            if t + 1 < tiles {
                out.extend_from_slice(&(len as u32).to_be_bytes());
            }
            out.extend_from_slice(&data);
        }
        // Never end in something that reads as a superframe marker.
        if let Some(last) = out.last_mut() {
            if *last & 0xe0 == 0xc0 {
                *last ^= 0x20;
            }
        }
        for (i, size) in self.sizes.iter_mut().enumerate() {
            if refresh & (1 << i) != 0 {
                *size = Some((w, h));
            }
        }
        out
    }

    fn loop_filter(&mut self, b: &mut BitWriter) {
        b.put(self.rng.below(64) as u32, 6);
        b.put(self.rng.below(8) as u32, 3);
        let deltas = self.rng.bit();
        b.put(deltas, 1);
        if deltas == 1 {
            let update = self.rng.bit();
            b.put(update, 1);
            if update == 1 {
                for _ in 0..6 {
                    let one = self.rng.bit();
                    b.put(one, 1);
                    if one == 1 {
                        b.put(self.rng.below(128) as u32, 7);
                    }
                }
            }
        }
    }

    fn segmentation(&mut self, b: &mut BitWriter) {
        let enabled = self.rng.chance(35);
        b.put(u32::from(enabled), 1);
        if !enabled {
            return;
        }
        let update_map = self.rng.bit();
        b.put(update_map, 1);
        if update_map == 1 {
            for _ in 0..7 {
                self.maybe_byte(b);
            }
            let temporal = self.rng.bit();
            b.put(temporal, 1);
            if temporal == 1 {
                for _ in 0..3 {
                    self.maybe_byte(b);
                }
            }
        }
        let update_data = self.rng.bit();
        b.put(update_data, 1);
        if update_data == 1 {
            b.put(self.rng.bit(), 1); // abs_delta
            for _ in 0..8 {
                for (feature, bits) in [8u32, 6, 2, 0].into_iter().enumerate() {
                    let on = self.rng.chance(30);
                    b.put(u32::from(on), 1);
                    if on {
                        b.put(self.rng.below(1 << bits) as u32, bits);
                        if feature < 2 {
                            b.put(self.rng.bit(), 1);
                        }
                    }
                }
            }
        }
    }

    fn maybe_byte(&mut self, b: &mut BitWriter) {
        let on = self.rng.bit();
        b.put(on, 1);
        if on == 1 {
            b.put(self.rng.below(256) as u32, 8);
        }
    }

    /// One packet: a frame of `kind`, sometimes with an inter frame after it
    /// in a two-frame superframe, usually with a one-frame index.
    pub fn packet(&mut self, kind: FrameKind) -> Vec<u8> {
        let first = self.frame(kind);
        if self.rng.chance(10) {
            let saved = self.saved;
            let second = self.frame(FrameKind::Inter);
            // A failed packet rolls back to before both frames.
            self.saved = saved;
            superframe(&[first, second])
        } else if self.rng.chance(90) && first.last().is_some_and(|l| *l & 0xe0 != 0xc0) {
            superframe(&[first])
        } else {
            first
        }
    }

    /// The next frame kind for a stream: a keyframe (or intra-only frame)
    /// after a failure, else mostly inter frames.
    pub fn next_kind(&mut self, after_failure: bool) -> FrameKind {
        if after_failure {
            if self.rng.chance(85) {
                FrameKind::Key
            } else {
                FrameKind::IntraOnly
            }
        } else {
            match self.rng.below(20) {
                0 => FrameKind::Key,
                1 | 2 => FrameKind::IntraOnly,
                3 => FrameKind::ShowExisting,
                _ => FrameKind::Inter,
            }
        }
    }
}
