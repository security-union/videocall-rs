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
// Portions derived from libvpx, Copyright (c) The WebM Project authors. See LICENSE-libvpx.

//! Pure-Rust VP9 Profile 0 (8-bit 4:2:0) decoder.
//!
//! A port of the libvpx 1.15 decoder (`vp9/decoder/*`, the decoder-side parts
//! of `vp9/common/*` and the C kernels of `vpx_dsp/*`), verified byte-for-byte
//! against C libvpx by the oracle tests in `tests/oracle_vp9_decode.rs`.
//! It handles the whole Profile 0 syntax: superframes, show-existing frames,
//! intra-only frames, all block sizes, intra modes and transforms, lossless,
//! segmentation, tiles, backward adaptation, compound and switchable-filter
//! inter prediction, scaled references and the loop filter.
//!
//! The input is untrusted network data: every path either reconstructs
//! in-bounds pixels or returns a [`DecodeError`]. Like libvpx, a frame that
//! fails puts the decoder in a "resync" state where only a keyframe or an
//! intra-only frame is accepted next.

#![deny(unsafe_code)]

mod decode;
mod header;
mod inter;
mod intra;
mod itx;
mod loopfilter;
mod probs;
mod reader;
mod tables;
mod tokens;

#[cfg(all(test, feature = "test-utils"))]
mod tests;

use std::rc::Rc;

/// The decoded picture type ([`Vp9Decoder::decode`] returns them).
pub use crate::vp9::common::frame_buffer::FrameBuffer;
use crate::vp9::common::quant::{ac_quant, dc_quant};
use decode::{Params, SegMaps, TileDec, Work};
use header::{LoopFilterParams, Segmentation};
use inter::Scale;
use loopfilter::{filter_frame, LfInfo, LfMask, LfPlane};
use probs::{
    adapt_coef_probs, adapt_mode_probs, adapt_mv_probs, read_compressed_header,
    CompressedHeaderInput, Counts, FrameContext,
};
use reader::BoolDecoder;
use tables::{
    ALTREF_FRAME, BLOCK_64X64, GOLDEN_FRAME, LAST_FRAME, SINGLE_REFERENCE, SWITCHABLE,
    TX_MODE_SELECT,
};

/// Why a frame could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The bitstream ended before a required field/payload.
    Truncated,
    /// A syntactically valid stream using a feature this decoder does not
    /// handle (a profile other than 0).
    Unsupported(&'static str),
    /// The bitstream violates the VP9 syntax or references missing state. The
    /// decoder now waits for a keyframe or intra-only frame.
    Corrupt(&'static str),
    /// The frame is over a limit: a side over [`MAX_DIM`], an area over
    /// [`DecoderLimits::max_frame_pixels`], or a new buffer that would take
    /// the decoder's frame memory over [`DecoderLimits::max_held_bytes`].
    /// Refused before anything is allocated for it, so an untrusted ~20-byte
    /// header cannot request a multi-gigabyte buffer or overflow the 32-bit
    /// plane stride arithmetic on wasm32. Like [`DecodeError::Corrupt`], the
    /// decoder then waits for a keyframe or intra-only frame, which may be
    /// within the limits again.
    TooLarge,
    /// The packet decoded fine but carries no frame to display (a hidden
    /// frame such as an alt-ref, or output held back while resyncing).
    /// Returned only by [`Vp9Decoder::decode_frame`]; [`Vp9Decoder::decode`]
    /// reports this as `Ok(None)`.
    NotShown,
    /// A packet without a superframe index holds more than
    /// [`MAX_FRAMES_PER_PACKET`] frames. The first eight were decoded; the
    /// rest were not, so the decoder waits for a keyframe or intra-only frame.
    TooManyFrames,
    /// [`Vp9Decoder::decode_until`] was told to stop between two frames of
    /// one packet. The decoder waits for a keyframe or intra-only frame.
    Interrupted,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Truncated => write!(f, "truncated VP9 bitstream"),
            DecodeError::Unsupported(what) => write!(f, "unsupported VP9 feature: {what}"),
            DecodeError::Corrupt(what) => write!(f, "corrupt VP9 bitstream: {what}"),
            DecodeError::TooLarge => {
                write!(f, "VP9 frame is over the decoder's size or memory limit")
            }
            DecodeError::NotShown => write!(f, "VP9 packet has no frame to show"),
            DecodeError::TooManyFrames => write!(
                f,
                "VP9 packet holds more than {MAX_FRAMES_PER_PACKET} frames without an index"
            ),
            DecodeError::Interrupted => write!(f, "VP9 decode stopped between frames"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Maximum decodable frame width/height in pixels. Comfortably covers 4K/UHD and
/// any realistic call resolution; bounds every dimension-derived allocation.
pub const MAX_DIM: u32 = 8192;

/// Most frames one packet may hold. A superframe index can only describe
/// eight; a packet without one is a concatenation libvpx decodes without
/// any limit (`decoder_decode` in `vp9_dx_iface.c`), which lets a 4 MB
/// packet carry hundreds of frames. Eight matches what an index allows.
pub const MAX_FRAMES_PER_PACKET: usize = 8;

/// Most entries in the reuse pool (it tracks the buffers it handed out,
/// referenced or not).
const POOL_CAP: usize = 12;

/// Free buffers the pool keeps for reuse, all of the current frame size.
/// A frame takes one while it decodes and a refresh gives one back, so two
/// cover the steady state; more would only pin memory.
const POOL_SPARE: usize = 2;

/// Distinct frame buffers a decoder can legitimately need at once: eight
/// reference slots holding different frames, the frame being decoded, and
/// one spare. [`DecoderLimits::for_frame`] budgets this many full-size
/// frames.
pub const HELD_FRAMES: usize = 10;

/// What a [`Vp9Decoder`] may allocate for one stream. Checked before any
/// allocation; a frame over either limit is [`DecodeError::TooLarge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderLimits {
    /// Largest frame area (width x height) in pixels. A pixel count rather
    /// than per-side caps, so portrait and landscape frames of one
    /// resolution class are treated alike.
    pub max_frame_pixels: u64,
    /// Most bytes of frame memory (reference slots, the frame being
    /// decoded and the reuse pool, see [`Vp9Decoder::held_bytes`]) the
    /// decoder keeps at once.
    pub max_held_bytes: usize,
}

impl Default for DecoderLimits {
    /// Only [`MAX_DIM`] per side and no memory cap: what [`Vp9Decoder::new`]
    /// accepts.
    fn default() -> Self {
        Self {
            max_frame_pixels: u64::from(MAX_DIM) * u64::from(MAX_DIM),
            max_held_bytes: usize::MAX,
        }
    }
}

impl DecoderLimits {
    /// Frames up to `width x height` pixels (in either orientation), and
    /// [`HELD_FRAMES`] of them in memory.
    pub fn for_frame(width: u32, height: u32) -> Self {
        Self {
            max_frame_pixels: u64::from(width) * u64::from(height),
            max_held_bytes: HELD_FRAMES * FrameBuffer::bytes_for(width, height),
        }
    }
}

/// The persistent decoder state the frame header reads and writes
/// (`VP9_COMMON` + the parts of `VP9Decoder` it needs).
pub(crate) struct State {
    last_frame_key: bool,
    last_intra_only: bool,
    key_frame: bool,
    intra_only: bool,
    show_frame: bool,
    show_existing: bool,
    error_resilient: bool,
    need_resync: bool,
    refs: [Option<Rc<FrameBuffer>>; 8],
    sign_bias: [bool; 4],
    width: u32,
    height: u32,
    mi_cols: u32,
    mi_rows: u32,
    seg_maps: [Vec<u8>; 2],
    seg_cur: usize,
    allow_hp: bool,
    interp_filter: u8,
    lf: LoopFilterParams,
    base_qindex: i32,
    y_dc_delta_q: i32,
    uv_dc_delta_q: i32,
    uv_ac_delta_q: i32,
    lossless: bool,
    seg: Segmentation,
    log2_tile_cols: u32,
    log2_tile_rows: u32,
    reset_frame_context: u8,
    refresh_frame_context: bool,
    frame_parallel: bool,
    frame_context_idx: usize,
    fc: FrameContext,
    frame_contexts: [FrameContext; 4],
    last_show_frame: bool,
    last_width: u32,
    last_height: u32,
    /// [`DecoderLimits::max_frame_pixels`], checked at every frame size.
    max_frame_pixels: u64,
}

impl State {
    fn new() -> Self {
        Self {
            // libvpx zero-initialises VP9_COMMON, and KEY_FRAME is 0.
            last_frame_key: true,
            last_intra_only: false,
            key_frame: true,
            intra_only: false,
            show_frame: false,
            show_existing: false,
            error_resilient: false,
            need_resync: true,
            refs: Default::default(),
            sign_bias: [false; 4],
            width: 0,
            height: 0,
            mi_cols: 0,
            mi_rows: 0,
            seg_maps: [Vec::new(), Vec::new()],
            seg_cur: 0,
            allow_hp: false,
            interp_filter: 0,
            lf: LoopFilterParams::default(),
            base_qindex: 0,
            y_dc_delta_q: 0,
            uv_dc_delta_q: 0,
            uv_ac_delta_q: 0,
            lossless: false,
            seg: Segmentation::default(),
            log2_tile_cols: 0,
            log2_tile_rows: 0,
            reset_frame_context: 0,
            refresh_frame_context: false,
            frame_parallel: false,
            frame_context_idx: 0,
            fc: FrameContext::uninitialized(),
            frame_contexts: [
                FrameContext::uninitialized(),
                FrameContext::uninitialized(),
                FrameContext::uninitialized(),
                FrameContext::uninitialized(),
            ],
            last_show_frame: false,
            last_width: 0,
            last_height: 0,
            max_frame_pixels: DecoderLimits::default().max_frame_pixels,
        }
    }
}

/// A stateful VP9 decoder.
///
/// Feed it the packets of one stream in order with [`Vp9Decoder::decode`].
/// It keeps the eight reference slots, the four saved probability contexts
/// and the previous frame's motion field and segment map across calls, the
/// way libvpx does.
pub struct Vp9Decoder {
    st: State,
    work: Work,
    /// (mi_rows, mi_cols) the work buffers are sized for.
    work_dims: (u32, u32),
    pool: Vec<Rc<FrameBuffer>>,
    counts: Box<Counts>,
    /// `vpx_codec_alg_priv_t::si.h != 0`: a keyframe or intra-only frame has
    /// been seen by the stream-info peek.
    started: bool,
    /// `vpx_codec_alg_priv_t::need_resync`: output is held back until a
    /// keyframe or intra-only frame decodes after an error.
    ctx_need_resync: bool,
    stats: DecodeStats,
    limits: DecoderLimits,
}

/// Counters of the coding tools seen by a [`Vp9Decoder`].
#[derive(Clone, Copy, Default, Debug)]
pub struct DecodeStats {
    /// Frames decoded successfully (show-existing headers included).
    pub frames: u64,
    pub keyframes: u64,
    pub intra_only: u64,
    pub show_existing: u64,
    /// Decoded frames with `show_frame = 0`.
    pub hidden: u64,
    pub error_resilient: u64,
    /// Frames without backward adaptation (error-resilient or frame-parallel).
    pub no_adaptation: u64,
    pub segmentation: u64,
    pub lossless: u64,
    pub switchable_filter: u64,
    pub tx_select: u64,
    /// Frames allowing compound prediction.
    pub compound_frames: u64,
    pub max_log2_tile_cols: u32,
    pub max_log2_tile_rows: u32,
    /// Pixels (width x height) of every frame decoded, show-existing
    /// headers excluded: the work done, for decode budgets.
    pub pixels: u64,
    /// Inter frames whose size differs from the previous frame.
    pub resized_inter: u64,
    pub prev_frame_mvs: u64,
    pub loop_filtered: u64,
    /// Loop-filtered frames with a sharpness above 0.
    pub sharpened: u64,
    /// Frames whose segment data is absolute (`abs_delta`), not deltas.
    pub seg_abs_delta: u64,
    /// Block-level counters.
    pub blocks: decode::BlockStats,
}

impl Default for Vp9Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// One decoded frame inside a packet.
struct Decoded {
    /// Offset just past the frame's data.
    end: usize,
    /// The frame and whether it is shown.
    frame: Rc<FrameBuffer>,
    show: bool,
}

impl Vp9Decoder {
    /// A decoder with no reference history. The first frame must be a keyframe
    /// (or an intra-only frame). Accepts any frame up to [`MAX_DIM`] per
    /// side ([`DecoderLimits::default`]).
    pub fn new() -> Self {
        Self::with_limits(DecoderLimits::default())
    }

    /// [`Vp9Decoder::new`] refusing frames over `limits` with
    /// [`DecodeError::TooLarge`], before anything is allocated for them.
    pub fn with_limits(limits: DecoderLimits) -> Self {
        let mut st = State::new();
        st.max_frame_pixels = limits.max_frame_pixels;
        Self {
            st,
            work: Work::default(),
            work_dims: (0, 0),
            pool: Vec::new(),
            counts: Box::default(),
            started: false,
            ctx_need_resync: true,
            stats: DecodeStats::default(),
            limits,
        }
    }

    /// The limits this decoder enforces.
    pub fn limits(&self) -> DecoderLimits {
        self.limits
    }

    /// Decode one packet (a frame or a superframe) and return the frame to
    /// show, if any. This is `vpx_codec_decode` followed by
    /// `vpx_codec_get_frame`.
    ///
    /// On error the decoder waits for a keyframe or intra-only frame, as
    /// libvpx does. The returned frame stays valid; the decoder never writes
    /// into a buffer the caller still holds.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Rc<FrameBuffer>>, DecodeError> {
        self.decode_until(data, &|| false)
    }

    /// [`Vp9Decoder::decode`] that asks `stop` before every frame after the
    /// first of a multi-frame packet, and returns
    /// [`DecodeError::Interrupted`] when it says to stop. A decode thread
    /// passes its stop flag, so a hostile packet of many frames cannot keep
    /// it past a stop request for more than one frame.
    pub fn decode_until(
        &mut self,
        data: &[u8],
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Rc<FrameBuffer>>, DecodeError> {
        if data.is_empty() {
            return Err(DecodeError::Truncated);
        }
        let mut last: Option<(Rc<FrameBuffer>, bool)> = None;
        match parse_superframe_index(data)? {
            Some((sizes, count)) => {
                let mut start = 0usize;
                for (i, &size) in sizes[..count].iter().enumerate() {
                    if size > data.len() - start {
                        return Err(DecodeError::Corrupt("invalid frame size in index"));
                    }
                    if i > 0 && stop() {
                        return Err(self.abandon(DecodeError::Interrupted));
                    }
                    let d = self.decode_one(&data[start..start + size])?;
                    last = Some((d.frame, d.show));
                    start += size;
                }
            }
            None => {
                let mut start = 0usize;
                let mut frames = 0usize;
                while start < data.len() {
                    if frames == MAX_FRAMES_PER_PACKET {
                        return Err(self.abandon(DecodeError::TooManyFrames));
                    }
                    if frames > 0 && stop() {
                        return Err(self.abandon(DecodeError::Interrupted));
                    }
                    let d = self.decode_one(&data[start..])?;
                    frames += 1;
                    last = Some((d.frame, d.show));
                    start += d.end.max(1);
                    // Account for suboptimal termination by the encoder.
                    while start < data.len() && data[start] == 0 {
                        start += 1;
                    }
                }
            }
        }
        Ok(match last {
            Some((frame, true)) if !self.ctx_need_resync => Some(frame),
            _ => None,
        })
    }

    /// Frames of this packet were left undecoded: the reference chain is
    /// broken, so wait for a keyframe or intra-only frame, as after an error.
    fn abandon(&mut self, error: DecodeError) -> DecodeError {
        self.st.need_resync = true;
        self.ctx_need_resync = true;
        error
    }

    /// Decode one packet and return the frame it shows.
    ///
    /// Like [`Vp9Decoder::decode`], but a packet with nothing to show is
    /// reported as [`DecodeError::NotShown`]. An inter frame decoded before any
    /// keyframe is rejected with [`DecodeError::Corrupt`].
    pub fn decode_frame(&mut self, data: &[u8]) -> Result<Rc<FrameBuffer>, DecodeError> {
        self.decode(data)?.ok_or(DecodeError::NotShown)
    }

    /// `decode_one` of `vp9_dx_iface.c`.
    fn decode_one(&mut self, data: &[u8]) -> Result<Decoded, DecodeError> {
        if !self.started {
            if !peek_is_intra(data)? {
                return Err(DecodeError::Corrupt(
                    "a keyframe is required to start decoding",
                ));
            }
            self.started = true;
        }
        match self.receive(data) {
            Ok(d) => {
                let st = &self.st;
                if self.ctx_need_resync && !st.need_resync && (st.intra_only || st.key_frame) {
                    self.ctx_need_resync = false;
                }
                Ok(d)
            }
            Err(e) => {
                self.st.need_resync = true;
                self.ctx_need_resync = true;
                Err(e)
            }
        }
    }

    /// A frame buffer of the right size nobody else holds, or a new one if
    /// the decoder's frame memory stays within
    /// [`DecoderLimits::max_held_bytes`].
    fn take_buffer(&mut self, w: u32, h: u32) -> Result<FrameBuffer, DecodeError> {
        // Only buffers of the current size are ever reused: drop the rest,
        // so a stream that keeps changing size cannot fill the pool with
        // buffers nothing will take.
        self.pool
            .retain(|f| f.crop_width == w && f.crop_height == h);
        if let Some(i) = self.pool.iter().position(|f| Rc::strong_count(f) == 1) {
            if let Ok(fb) = Rc::try_unwrap(self.pool.swap_remove(i)) {
                return Ok(fb);
            }
        }
        let need = FrameBuffer::bytes_for(w, h);
        if self.held_bytes().saturating_add(need) > self.limits.max_held_bytes {
            return Err(DecodeError::TooLarge);
        }
        Ok(FrameBuffer::new(w, h))
    }

    /// Keeps `frame` for reuse once nobody else holds it: at most
    /// [`POOL_SPARE`] free buffers and [`POOL_CAP`] entries.
    fn give_back(&mut self, frame: &Rc<FrameBuffer>) {
        self.pool.push(Rc::clone(frame));
        let mut spare = 0;
        self.pool.retain(|f| {
            if Rc::strong_count(f) > 1 {
                return true;
            }
            spare += 1;
            spare <= POOL_SPARE
        });
        while self.pool.len() > POOL_CAP {
            // Every entry is referenced elsewhere: forgetting one frees nothing.
            self.pool.remove(0);
        }
    }

    /// What the frames decoded so far used, for tests and diagnostics.
    pub fn stats(&self) -> &DecodeStats {
        &self.stats
    }

    /// Bytes of frame memory this decoder keeps alive: every distinct
    /// buffer in its reference slots or its reuse pool, counted once.
    /// Buffers a caller still holds are counted while the decoder holds
    /// them too.
    pub fn held_bytes(&self) -> usize {
        let mut seen: Vec<*const FrameBuffer> = Vec::new();
        let mut total = 0;
        for frame in self.st.refs.iter().flatten().chain(self.pool.iter()) {
            let ptr = Rc::as_ptr(frame);
            if !seen.contains(&ptr) {
                seen.push(ptr);
                total += frame.allocated_bytes();
            }
        }
        total
    }

    /// `vp9_receive_compressed_data` + `vp9_decode_frame` + `swap_frame_buffers`.
    fn receive(&mut self, data: &[u8]) -> Result<Decoded, DecodeError> {
        let hdr = self.st.read_uncompressed_header(data)?;
        if let Some(slot) = hdr.show_existing {
            let frame = self.st.refs[slot]
                .clone()
                .ok_or(DecodeError::Corrupt("show_existing_frame of an empty slot"))?;
            self.st.last_width = self.st.width;
            self.st.last_height = self.st.height;
            self.stats.frames += 1;
            self.stats.show_existing += 1;
            return Ok(Decoded {
                end: 1,
                frame,
                show: true,
            });
        }
        let first = &data[hdr.uncompressed_size.min(data.len())..];
        if hdr.header_size > first.len() {
            return Err(DecodeError::Corrupt(
                "truncated packet or corrupt header length",
            ));
        }

        let st = &mut self.st;
        let use_prev_frame_mvs = !st.error_resilient
            && st.width == st.last_width
            && st.height == st.last_height
            && !st.last_intra_only
            && st.last_show_frame
            && !st.last_frame_key;

        st.fc = st.frame_contexts[st.frame_context_idx].clone();
        if !st.fc.initialized {
            return Err(DecodeError::Corrupt("uninitialized entropy context"));
        }
        let intra_only = st.key_frame || st.intra_only;
        let compound_allowed = !intra_only
            && (st.sign_bias[2] != st.sign_bias[1] || st.sign_bias[3] != st.sign_bias[1]);
        let ch = {
            let mut r = BoolDecoder::new(&first[..hdr.header_size])?;
            let inp = CompressedHeaderInput {
                lossless: st.lossless,
                intra_only,
                interp_switchable: st.interp_filter == SWITCHABLE,
                compound_allowed,
                allow_hp: st.allow_hp,
            };
            let ch = read_compressed_header(&mut r, &mut st.fc, &inp);
            if r.has_error() {
                return Err(DecodeError::Corrupt("frame data header is corrupted"));
            }
            ch
        };
        let tile_data = &first[hdr.header_size..];

        // vp9_setup_compound_reference_mode
        let sb = st.sign_bias;
        let (comp_fixed_ref, comp_var_ref) = if sb[LAST_FRAME as usize] == sb[GOLDEN_FRAME as usize]
        {
            (ALTREF_FRAME, [LAST_FRAME, GOLDEN_FRAME])
        } else if sb[LAST_FRAME as usize] == sb[ALTREF_FRAME as usize] {
            (GOLDEN_FRAME, [LAST_FRAME, ALTREF_FRAME])
        } else {
            (LAST_FRAME, [GOLDEN_FRAME, ALTREF_FRAME])
        };

        // References and their scale factors.
        let mut ref_rcs: [Option<Rc<FrameBuffer>>; 3] = Default::default();
        let mut scales = [Scale::new(1, 1, 1, 1); 3];
        if !intra_only {
            for i in 0..3 {
                let rf = st.refs[hdr.ref_slots[i]]
                    .clone()
                    .ok_or(DecodeError::Corrupt("reference slot is empty"))?;
                scales[i] = Scale::new(rf.crop_width, rf.crop_height, st.width, st.height);
                ref_rcs[i] = Some(rf);
            }
        }

        // setup_segmentation_dequant
        let mut dequant = [[[0i16; 2]; 2]; 8];
        for (i, dq) in dequant.iter_mut().enumerate() {
            let q = st.seg.qindex(i, st.base_qindex);
            dq[0] = [dc_quant(q, st.y_dc_delta_q), ac_quant(q, 0)];
            dq[1] = [dc_quant(q, st.uv_dc_delta_q), ac_quant(q, st.uv_ac_delta_q)];
        }

        let (mi_rows, mi_cols) = (st.mi_rows, st.mi_cols);
        let params = Params {
            mi_rows,
            mi_cols,
            intra_only,
            allow_hp: st.allow_hp,
            interp_filter: st.interp_filter,
            tx_mode: ch.tx_mode,
            reference_mode: ch.reference_mode,
            comp_fixed_ref,
            comp_var_ref,
            sign_bias: st.sign_bias,
            seg: st.seg.clone(),
            lossless: st.lossless,
            dequant,
            use_prev_frame_mvs,
            filter_level: st.lf.filter_level,
            scales,
            aligned_w: (st.width.div_ceil(8) * 8) as i32,
            aligned_h: (st.height.div_ceil(8) * 8) as i32,
        };
        let lf_info = LfInfo::new(&st.lf, &st.seg);
        let (width, height) = (st.width, st.height);
        let adapt = !st.error_resilient && !st.frame_parallel;

        // The frame's buffer first: its memory check comes before any
        // allocation for this frame.
        let mut fb = self.take_buffer(width, height)?;

        // Per-frame buffers.
        if self.work_dims != (mi_rows, mi_cols) {
            let n = (mi_rows * mi_cols) as usize;
            self.work.grid = vec![Default::default(); n];
            self.work.mvs = [vec![Default::default(); n], vec![Default::default(); n]];
            self.work_dims = (mi_rows, mi_cols);
        }
        let aligned_cols = (mi_cols.div_ceil(8) * 8) as usize;
        let sb_cols = mi_cols.div_ceil(8) as usize;
        let sb_rows = mi_rows.div_ceil(8) as usize;
        {
            let w = &mut self.work;
            w.above_nz[0].clear();
            w.above_nz[0].resize(2 * aligned_cols, 0);
            for p in 1..3 {
                w.above_nz[p].clear();
                w.above_nz[p].resize(aligned_cols, 0);
            }
            w.above_part.clear();
            w.above_part.resize(aligned_cols, 0);
            w.lfms.clear();
            if params.filter_level != 0 {
                w.lfms.resize(sb_rows * sb_cols, LfMask::default());
            }
        }
        *self.counts = Counts::default();

        // get_tile_buffers + setup_token_decoder for every tile up front.
        let (l2c, l2r) = (self.st.log2_tile_cols, self.st.log2_tile_rows);
        let tile_cols = 1usize << l2c;
        let tile_rows = 1usize << l2r;
        let mut readers: Vec<(BoolDecoder, usize)> = Vec::with_capacity(tile_cols * tile_rows);
        {
            let mut pos = 0usize;
            for r in 0..tile_rows {
                for c in 0..tile_cols {
                    let last = r == tile_rows - 1 && c == tile_cols - 1;
                    let size = if last {
                        tile_data.len() - pos
                    } else {
                        if tile_data.len() - pos < 4 {
                            return Err(DecodeError::Corrupt(
                                "truncated packet or corrupt tile length",
                            ));
                        }
                        let s = u32::from_be_bytes([
                            tile_data[pos],
                            tile_data[pos + 1],
                            tile_data[pos + 2],
                            tile_data[pos + 3],
                        ]) as usize;
                        pos += 4;
                        if s > tile_data.len() - pos {
                            return Err(DecodeError::Corrupt(
                                "truncated packet or corrupt tile size",
                            ));
                        }
                        s
                    };
                    if size == 0 {
                        return Err(DecodeError::Corrupt(
                            "truncated packet or corrupt tile length",
                        ));
                    }
                    readers.push((BoolDecoder::new(&tile_data[pos..pos + size])?, pos));
                    pos += size;
                }
            }
        }

        let st = &mut self.st;
        let seg_n = (mi_rows * mi_cols) as usize;
        let (m0, m1) = st.seg_maps.split_at_mut(1);
        let (cur_map, last_map) = if st.seg_cur == 0 {
            (&mut m0[0], &m1[0])
        } else {
            (&mut m1[0], &m0[0])
        };
        let refs = [
            ref_rcs[0].as_deref(),
            ref_rcs[1].as_deref(),
            ref_rcs[2].as_deref(),
        ];
        let mut end = 0usize;
        let mut block_stats = decode::BlockStats::default();
        let mut failure: Option<DecodeError> = None;
        let mut readers = readers.into_iter();
        'tiles: for tr in 0..tile_rows {
            let row_start = tile_offset(tr as u32, mi_rows, l2r);
            let row_end = tile_offset(tr as u32 + 1, mi_rows, l2r);
            for tc in 0..tile_cols {
                let Some((r, tile_pos)) = readers.next() else {
                    failure = Some(DecodeError::Corrupt("missing tile"));
                    break 'tiles;
                };
                let col_start = tile_offset(tc as u32, mi_cols, l2c);
                let col_end = tile_offset(tc as u32 + 1, mi_cols, l2c);
                let mut td = TileDec {
                    p: &params,
                    fc: &st.fc,
                    lf: &lf_info,
                    w: &mut self.work,
                    seg_maps: SegMaps {
                        cur: &mut cur_map[..seg_n],
                        last: &last_map[..seg_n],
                    },
                    fb: &mut fb,
                    refs,
                    counts: if adapt { Some(&mut self.counts) } else { None },
                    r,
                    mi_col_start: col_start,
                    mi_col_end: col_end,
                    left_nz: [[0; 16]; 3],
                    left_part: [0; 8],
                    corrupted: false,
                    stats: Default::default(),
                    error: None,
                };
                let mut mi_row = row_start;
                while mi_row < row_end {
                    td.left_nz = [[0; 16]; 3];
                    td.left_part = [0; 8];
                    let mut mi_col = col_start;
                    while mi_col < col_end {
                        td.decode_partition(mi_row, mi_col, BLOCK_64X64, 4);
                        mi_col += 8;
                    }
                    if let Some(e) = td.error.take() {
                        failure = Some(e);
                        break 'tiles;
                    }
                    if td.corrupted {
                        failure = Some(DecodeError::Corrupt("failed to decode tile data"));
                        break 'tiles;
                    }
                    mi_row += 8;
                }
                end = tile_pos + td.r.find_end();
                block_stats.add(&td.stats);
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }

        if params.filter_level != 0 {
            let [(y, yo, ys), (u, uo, us), (v, vo, vs)] = fb.planes_mut();
            let planes = [
                LfPlane {
                    data: y,
                    origin: yo,
                    stride: ys,
                },
                LfPlane {
                    data: u,
                    origin: uo,
                    stride: us,
                },
                LfPlane {
                    data: v,
                    origin: vo,
                    stride: vs,
                },
            ];
            filter_frame(&lf_info, planes, &mut self.work.lfms, mi_rows, mi_cols);
        }

        let st = &mut self.st;
        if adapt {
            let pre = st.frame_contexts[st.frame_context_idx].clone();
            adapt_coef_probs(
                &mut st.fc,
                &pre,
                &self.counts,
                intra_only,
                st.last_frame_key,
            );
            if !intra_only {
                adapt_mode_probs(
                    &mut st.fc,
                    &pre,
                    &self.counts,
                    st.interp_filter == SWITCHABLE,
                    ch.tx_mode == TX_MODE_SELECT,
                );
                adapt_mv_probs(&mut st.fc, &pre, &self.counts, st.allow_hp);
            }
        }
        if st.refresh_frame_context {
            st.frame_contexts[st.frame_context_idx] = st.fc.clone();
        }

        // swap_frame_buffers and the bookkeeping after it.
        let frame = Rc::new(fb);
        for (i, slot) in st.refs.iter_mut().enumerate() {
            if hdr.refresh_frame_flags & (1 << i) != 0 {
                *slot = Some(Rc::clone(&frame));
            }
        }
        st.last_show_frame = st.show_frame;
        if !intra_only {
            self.work.mvs_cur = 1 - self.work.mvs_cur;
        }
        if st.seg.enabled {
            st.seg_cur = 1 - st.seg_cur;
        }
        st.last_width = st.width;
        st.last_height = st.height;
        let show = st.show_frame;

        let fs = &mut self.stats;
        fs.frames += 1;
        fs.keyframes += st.key_frame as u64;
        fs.intra_only += (!st.key_frame && st.intra_only) as u64;
        fs.hidden += (!show) as u64;
        fs.error_resilient += st.error_resilient as u64;
        fs.no_adaptation += (!adapt) as u64;
        fs.segmentation += st.seg.enabled as u64;
        fs.lossless += st.lossless as u64;
        fs.switchable_filter += (!intra_only && st.interp_filter == SWITCHABLE) as u64;
        fs.tx_select += (ch.tx_mode == TX_MODE_SELECT) as u64;
        fs.compound_frames += (ch.reference_mode != SINGLE_REFERENCE) as u64;
        fs.max_log2_tile_cols = fs.max_log2_tile_cols.max(l2c);
        fs.max_log2_tile_rows = fs.max_log2_tile_rows.max(l2r);
        fs.resized_inter += (!intra_only && params.scales.iter().any(|sc| sc.is_scaled())) as u64;
        fs.prev_frame_mvs += use_prev_frame_mvs as u64;
        fs.loop_filtered += (params.filter_level != 0) as u64;
        fs.pixels += u64::from(width) * u64::from(height);
        fs.sharpened += (params.filter_level != 0 && st.lf.sharpness != 0) as u64;
        fs.seg_abs_delta += (st.seg.enabled && st.seg.abs_delta) as u64;
        fs.blocks.add(&block_stats);
        self.give_back(&frame);
        Ok(Decoded {
            end: (data.len() - tile_data.len()) + end,
            frame,
            show,
        })
    }
}

/// `get_tile_offset`.
fn tile_offset(idx: u32, mis: u32, log2: u32) -> u32 {
    let sb = mis.div_ceil(8);
    let off = ((idx * sb) >> log2) << 3;
    off.min(mis)
}

/// `vp9_parse_superframe_index`: the frame sizes, if the packet ends with a
/// superframe index.
fn parse_superframe_index(data: &[u8]) -> Result<Option<([usize; 8], usize)>, DecodeError> {
    let Some(&marker) = data.last() else {
        return Ok(None);
    };
    if marker & 0xe0 != 0xc0 {
        return Ok(None);
    }
    let frames = (marker & 7) as usize + 1;
    let mag = ((marker >> 3) & 3) as usize + 1;
    let index_sz = 2 + mag * frames;
    if data.len() < index_sz {
        return Err(DecodeError::Corrupt("superframe index is truncated"));
    }
    let base = data.len() - index_sz;
    if data[base] != marker {
        return Err(DecodeError::Corrupt("superframe index markers differ"));
    }
    let mut sizes = [0usize; 8];
    let mut x = base + 1;
    for s in sizes.iter_mut().take(frames) {
        let mut v = 0usize;
        for j in 0..mag {
            v |= (data[x] as usize) << (j * 8);
            x += 1;
        }
        *s = v;
    }
    Ok(Some((sizes, frames)))
}

/// `decoder_peek_si_internal`: whether the frame is a keyframe or an
/// intra-only frame (what a fresh decoder needs to start).
fn peek_is_intra(data: &[u8]) -> Result<bool, DecodeError> {
    let mut rb = reader::BitReader::new(data);
    if data.is_empty() {
        return Err(DecodeError::Truncated);
    }
    if rb.literal(2)? != 2 {
        return Err(DecodeError::Corrupt("invalid frame marker"));
    }
    let mut profile = rb.bit()? | (rb.bit()? << 1);
    if profile > 2 {
        profile += rb.bit()?;
    }
    if profile != 0 {
        return Err(DecodeError::Unsupported("VP9 profile other than 0"));
    }
    if rb.bit()? != 0 {
        // show_existing_frame: there is nothing to show yet.
        return Ok(false);
    }
    if data.len() < 10 {
        return Err(DecodeError::Truncated);
    }
    let is_kf = rb.bit()? == 0;
    let show_frame = rb.bit()? != 0;
    let error_resilient = rb.bit()? != 0;
    if is_kf {
        if rb.literal(24)? != 0x49_83_42 {
            return Err(DecodeError::Corrupt("invalid frame sync code"));
        }
        if rb.literal(3)? == 7 {
            return Err(DecodeError::Unsupported("4:4:4 (sRGB) in profile 0"));
        }
        return Ok(true);
    }
    let intra_only = if show_frame { false } else { rb.bit()? != 0 };
    if !error_resilient {
        rb.literal(2)?;
    }
    if intra_only && rb.literal(24)? != 0x49_83_42 {
        return Err(DecodeError::Corrupt("invalid frame sync code"));
    }
    Ok(intra_only)
}

/// Decode a single standalone VP9 keyframe (or an intra-only frame).
///
/// A convenience wrapper over [`Vp9Decoder`]; inter frames need the stateful
/// decoder so it can reach the reference history.
pub fn decode_keyframe(bytes: &[u8]) -> Result<FrameBuffer, DecodeError> {
    let frame = {
        let mut dec = Vp9Decoder::new();
        dec.decode(bytes)?.ok_or(DecodeError::NotShown)?
    };
    Rc::try_unwrap(frame).map_err(|_| DecodeError::Corrupt("decoded frame is still shared"))
}
