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

//! Tile, partition and block decoding: ports of `decode_partition`,
//! `decode_block` and friends (`vp9/decoder/vp9_decodeframe.c`), the mode
//! info reader (`vp9/decoder/vp9_decodemv.c`) and the context helpers of
//! `vp9/common/vp9_pred_common.{c,h}`.

use super::header::{Segmentation, SEG_LVL_ALT_LF, SEG_LVL_REF_FRAME, SEG_LVL_SKIP};
use super::inter::{build_inter_predictor, clamp_c, McBlock, McScratch, RefPlane, Scale};
use super::intra::{predict, IntraEdge};
use super::itx;
use super::loopfilter::{build_mask, LfInfo, LfMask, MaskBlock};
use super::probs::{Counts, FrameContext};
use super::reader::BoolDecoder;
use super::tables::*;
use super::tokens::{decode_coefs, scan_order, CoefInput, DEFAULT_SCANS};
use crate::vp9::common::frame_buffer::FrameBuffer;
use crate::vp9::common::generated as g;

/// A motion vector in 1/8 pel.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Mv {
    pub row: i16,
    pub col: i16,
}

/// `MODE_INFO`.
#[derive(Clone, Copy, Default)]
pub struct ModeInfo {
    pub sb_type: u8,
    pub mode: u8,
    pub uv_mode: u8,
    pub ref_frame: [i8; 2],
    pub mv: [Mv; 2],
    pub bmi_mv: [[Mv; 2]; 4],
    pub bmi_mode: [u8; 4],
    pub interp_filter: u8,
    pub tx_size: u8,
    pub skip: bool,
    pub segment_id: u8,
    pub seg_id_predicted: bool,
}

impl ModeInfo {
    #[inline]
    fn is_inter(&self) -> bool {
        self.ref_frame[0] > INTRA_FRAME
    }
    #[inline]
    fn has_second_ref(&self) -> bool {
        self.ref_frame[1] > INTRA_FRAME
    }
    /// `get_y_mode`.
    #[inline]
    fn y_mode(&self, block: usize) -> u8 {
        if (self.sb_type as usize) < BLOCK_8X8 {
            self.bmi_mode[block]
        } else {
            self.mode
        }
    }
}

/// `MV_REF`: what later frames read from this frame's motion field.
#[derive(Clone, Copy, Default)]
pub struct MvRef {
    pub ref_frame: [i8; 2],
    pub mv: [Mv; 2],
}

/// Frame-constant values the block decoder needs.
pub struct Params {
    pub mi_rows: u32,
    pub mi_cols: u32,
    pub intra_only: bool,
    pub allow_hp: bool,
    pub interp_filter: u8,
    pub tx_mode: u8,
    pub reference_mode: u8,
    pub comp_fixed_ref: i8,
    pub comp_var_ref: [i8; 2],
    pub sign_bias: [bool; 4],
    pub seg: Segmentation,
    pub lossless: bool,
    /// `[seg][plane>0][dc/ac]`.
    pub dequant: [[[i16; 2]; 2]; 8],
    pub use_prev_frame_mvs: bool,
    pub filter_level: u8,
    pub scales: [Scale; 3],
    /// Luma width/height aligned to 8 (`y_width`).
    pub aligned_w: i32,
    pub aligned_h: i32,
}

/// Buffers that persist across frames (reallocated on size change).
pub struct Work {
    pub grid: Vec<ModeInfo>,
    pub mvs: [Vec<MvRef>; 2],
    /// Index into `mvs` of the current frame's motion field.
    pub mvs_cur: usize,
    pub above_nz: [Vec<u8>; 3],
    pub above_part: Vec<u8>,
    pub lfms: Vec<LfMask>,
    pub scratch: McScratch,
    pub dqcoeff: Vec<i32>,
    pub token_cache: Box<[u8; 1024]>,
}

impl Default for Work {
    fn default() -> Self {
        Self {
            grid: Vec::new(),
            mvs: [Vec::new(), Vec::new()],
            mvs_cur: 0,
            above_nz: [Vec::new(), Vec::new(), Vec::new()],
            above_part: Vec::new(),
            lfms: Vec::new(),
            scratch: McScratch::default(),
            dqcoeff: vec![0; 32 * 32],
            token_cache: Box::new([0u8; 1024]),
        }
    }
}

/// Segmentation maps (`current_frame_seg_map` / `last_frame_seg_map`).
pub struct SegMaps<'a> {
    pub cur: &'a mut [u8],
    pub last: &'a [u8],
}

/// Block-level feature counters, so tests can show which coding tools a
/// stream exercised.
#[derive(Clone, Copy, Default, Debug)]
pub struct BlockStats {
    /// Compound (two-reference) inter blocks.
    pub compound: u64,
    /// Inter predictions from a reference of a different size.
    pub scaled: u64,
    /// Inter blocks smaller than 8x8.
    pub sub8x8_inter: u64,
    /// Intra blocks in inter frames.
    pub intra_in_inter: u64,
    /// Inter blocks per interpolation filter (regular, smooth, sharp, bilinear).
    pub filters: [u64; 4],
    /// Blocks coded with 32x32 transforms.
    pub tx32: u64,
    /// Blocks with a segment id other than 0.
    pub nonzero_segment: u64,
    /// Blocks smaller than 8x8, intra or inter.
    pub sub8x8: u64,
    /// 64x64 blocks (a superblock coded unsplit).
    pub block64: u64,
    /// Blocks in a segment with the skip feature (`SEG_LVL_SKIP`).
    pub seg_skip: u64,
    /// Inter-frame blocks whose reference the segment fixes
    /// (`SEG_LVL_REF_FRAME`).
    pub seg_ref_frame: u64,
    /// Blocks in a segment with its own loop-filter level (`SEG_LVL_ALT_LF`).
    pub seg_alt_lf: u64,
}

impl BlockStats {
    /// Adds `o` into `self`.
    pub fn add(&mut self, o: &BlockStats) {
        self.compound += o.compound;
        self.scaled += o.scaled;
        self.sub8x8_inter += o.sub8x8_inter;
        self.intra_in_inter += o.intra_in_inter;
        for i in 0..4 {
            self.filters[i] += o.filters[i];
        }
        self.tx32 += o.tx32;
        self.nonzero_segment += o.nonzero_segment;
        self.sub8x8 += o.sub8x8;
        self.block64 += o.block64;
        self.seg_skip += o.seg_skip;
        self.seg_ref_frame += o.seg_ref_frame;
        self.seg_alt_lf += o.seg_alt_lf;
    }
}

/// Everything one tile's decode touches.
pub struct TileDec<'a> {
    pub p: &'a Params,
    pub fc: &'a FrameContext,
    pub lf: &'a LfInfo,
    pub w: &'a mut Work,
    pub seg_maps: SegMaps<'a>,
    pub fb: &'a mut FrameBuffer,
    pub refs: [Option<&'a FrameBuffer>; 3],
    pub counts: Option<&'a mut Counts>,
    pub r: BoolDecoder<'a>,
    pub mi_col_start: u32,
    pub mi_col_end: u32,
    pub left_nz: [[u8; 16]; 3],
    pub left_part: [u8; 8],
    pub corrupted: bool,
    pub stats: BlockStats,
    /// Set when a block uses an invalid-scale reference or a forbidden
    /// segment feature; turns into a frame error.
    pub error: Option<super::DecodeError>,
}

/// Per-block geometry (`MACROBLOCKD` subset).
struct Blk {
    mi_row: u32,
    mi_col: u32,
    /// Block size in 8x8 units (`bw`, `bh` of `decode_block`).
    bw: u32,
    bh: u32,
    /// log2 of the block width in 4x4 units (`bwl`).
    bwl: u32,
    x_mis: u32,
    y_mis: u32,
    mb_to_left: i32,
    mb_to_right: i32,
    mb_to_top: i32,
    mb_to_bottom: i32,
    above: Option<ModeInfo>,
    left: Option<ModeInfo>,
    bmode_wl: u32,
    bmode_hl: u32,
}

impl TileDec<'_> {
    #[inline]
    fn grid_at(&self, row: u32, col: u32) -> &ModeInfo {
        &self.w.grid[(row * self.p.mi_cols + col) as usize]
    }

    /// `decode_partition`.
    pub fn decode_partition(&mut self, mi_row: u32, mi_col: u32, bsize: usize, n4x4_l2: u32) {
        if self.corrupted || self.error.is_some() {
            return;
        }
        let p = self.p;
        if mi_row >= p.mi_rows || mi_col >= p.mi_cols {
            return;
        }
        let n8x8_l2 = n4x4_l2 - 1;
        let num_8x8_wh = 1u32 << n8x8_l2;
        let hbs = num_8x8_wh >> 1;
        let has_rows = (mi_row + hbs) < p.mi_rows;
        let has_cols = (mi_col + hbs) < p.mi_cols;

        // read_partition
        let above = (self.w.above_part[mi_col as usize] >> n8x8_l2) & 1;
        let left = (self.left_part[(mi_row & 7) as usize] >> n8x8_l2) & 1;
        let ctx = (left * 2 + above) as usize + n8x8_l2 as usize * 4;
        let probs = if p.intra_only {
            &g::KF_PARTITION_PROBS[ctx]
        } else {
            &self.fc.partition[ctx]
        };
        let partition = if has_rows && has_cols {
            self.r.read_tree(&PARTITION_TREE, probs)
        } else if !has_rows && has_cols {
            if self.r.read_bool(probs[1]) {
                PARTITION_SPLIT
            } else {
                PARTITION_HORZ
            }
        } else if has_rows && !has_cols {
            if self.r.read_bool(probs[2]) {
                PARTITION_SPLIT
            } else {
                PARTITION_VERT
            }
        } else {
            PARTITION_SPLIT
        };
        if let Some(c) = self.counts.as_deref_mut() {
            c.partition[ctx][partition] += 1;
        }
        let subsize = SUBSIZE[partition][bsize];
        if subsize == BLOCK_INVALID {
            self.corrupted = true;
            return;
        }
        if hbs == 0 {
            let wl = 1 >> ((partition & PARTITION_VERT) != 0) as u32;
            let hl = 1 >> ((partition & PARTITION_HORZ) != 0) as u32;
            self.decode_block(mi_row, mi_col, subsize, 1, 1, wl, hl);
        } else {
            match partition {
                PARTITION_NONE => {
                    self.decode_block(mi_row, mi_col, subsize, n4x4_l2, n4x4_l2, 1, 1)
                }
                PARTITION_HORZ => {
                    self.decode_block(mi_row, mi_col, subsize, n4x4_l2, n8x8_l2, 1, 1);
                    if has_rows {
                        self.decode_block(mi_row + hbs, mi_col, subsize, n4x4_l2, n8x8_l2, 1, 1);
                    }
                }
                PARTITION_VERT => {
                    self.decode_block(mi_row, mi_col, subsize, n8x8_l2, n4x4_l2, 1, 1);
                    if has_cols {
                        self.decode_block(mi_row, mi_col + hbs, subsize, n8x8_l2, n4x4_l2, 1, 1);
                    }
                }
                _ => {
                    self.decode_partition(mi_row, mi_col, subsize, n8x8_l2);
                    self.decode_partition(mi_row, mi_col + hbs, subsize, n8x8_l2);
                    self.decode_partition(mi_row + hbs, mi_col, subsize, n8x8_l2);
                    self.decode_partition(mi_row + hbs, mi_col + hbs, subsize, n8x8_l2);
                }
            }
        }
        if bsize >= BLOCK_8X8 && (bsize == BLOCK_8X8 || partition != PARTITION_SPLIT) {
            let (a, l) = PARTITION_CONTEXT[subsize];
            let n = num_8x8_wh as usize;
            let c0 = mi_col as usize;
            let end = (c0 + n).min(self.w.above_part.len());
            self.w.above_part[c0..end].fill(a);
            let r0 = (mi_row & 7) as usize;
            let rend = (r0 + n).min(8);
            self.left_part[r0..rend].fill(l);
        }
    }

    /// `decode_block`.
    #[allow(clippy::too_many_arguments)]
    fn decode_block(
        &mut self,
        mi_row: u32,
        mi_col: u32,
        bsize: usize,
        bwl: u32,
        bhl: u32,
        bmode_wl: u32,
        bmode_hl: u32,
    ) {
        if self.corrupted || self.error.is_some() {
            return;
        }
        let p = self.p;
        let less8x8 = bsize < BLOCK_8X8;
        let bw = 1u32 << (bwl - 1);
        let bh = 1u32 << (bhl - 1);
        let x_mis = bw.min(p.mi_cols - mi_col);
        let y_mis = bh.min(p.mi_rows - mi_row);
        let b = Blk {
            mi_row,
            mi_col,
            bw,
            bh,
            bwl,
            x_mis,
            y_mis,
            mb_to_top: -((mi_row * 8 * 8) as i32),
            mb_to_bottom: (p.mi_rows as i32 - bh as i32 - mi_row as i32) * 8 * 8,
            mb_to_left: -((mi_col * 8 * 8) as i32),
            mb_to_right: (p.mi_cols as i32 - bw as i32 - mi_col as i32) * 8 * 8,
            above: if mi_row != 0 {
                Some(*self.grid_at(mi_row - 1, mi_col))
            } else {
                None
            },
            left: if mi_col > self.mi_col_start {
                Some(*self.grid_at(mi_row, mi_col - 1))
            } else {
                None
            },
            bmode_wl,
            bmode_hl,
        };
        if bsize >= BLOCK_8X8 && SS_SIZE_420[bsize] == BLOCK_INVALID {
            self.corrupted = true;
            return;
        }
        let mut mi = ModeInfo {
            sb_type: bsize as u8,
            ..Default::default()
        };
        if p.intra_only {
            self.read_intra_frame_mode_info(&b, &mut mi);
        } else {
            self.read_inter_frame_mode_info(&b, &mut mi);
            if self.corrupted || self.error.is_some() {
                return;
            }
            let mvr = MvRef {
                ref_frame: mi.ref_frame,
                mv: mi.mv,
            };
            let cols = p.mi_cols as usize;
            let cur = &mut self.w.mvs[self.w.mvs_cur];
            for y in 0..y_mis as usize {
                let base = (mi_row as usize + y) * cols + mi_col as usize;
                cur[base..base + x_mis as usize].fill(mvr);
            }
        }

        if mi.skip {
            self.reset_skip_context(&b);
        }
        let st = &mut self.stats;
        st.tx32 += (mi.tx_size == 3) as u64;
        st.nonzero_segment += (mi.segment_id != 0) as u64;
        st.sub8x8 += less8x8 as u64;
        st.block64 += (bsize == BLOCK_64X64) as u64;
        if p.seg.enabled {
            let seg = mi.segment_id as usize;
            st.seg_skip += p.seg.active(seg, SEG_LVL_SKIP) as u64;
            st.seg_ref_frame += (!p.intra_only && p.seg.active(seg, SEG_LVL_REF_FRAME)) as u64;
            st.seg_alt_lf += p.seg.active(seg, SEG_LVL_ALT_LF) as u64;
        }
        if mi.is_inter() {
            st.compound += mi.has_second_ref() as u64;
            st.sub8x8_inter += less8x8 as u64;
            st.filters[(mi.interp_filter & 3) as usize] += 1;
        } else if !p.intra_only {
            st.intra_in_inter += 1;
        }

        if !mi.is_inter() {
            for plane in 0..3 {
                let ss = (plane > 0) as u32;
                let tx_size = if plane > 0 {
                    uv_tx_size(&mi)
                } else {
                    mi.tx_size as usize
                };
                let n4_w = (bw << 1) >> ss;
                let n4_h = (bh << 1) >> ss;
                let step = 1u32 << tx_size;
                let (mbw, mbh, max_w, max_h) = max_blocks(&b, n4_w, n4_h, ss);
                let mut row = 0;
                while row < mbh {
                    let mut col = 0;
                    while col < mbw {
                        self.predict_and_reconstruct_intra(
                            &b, &mi, plane, row, col, tx_size, max_w, max_h,
                        );
                        col += step;
                    }
                    row += step;
                }
            }
        } else {
            self.build_inter_predictors_sb(&b, &mi);
            if self.error.is_some() {
                return;
            }
            if !mi.skip {
                let mut eobtotal = 0usize;
                for plane in 0..3 {
                    let ss = (plane > 0) as u32;
                    let tx_size = if plane > 0 {
                        uv_tx_size(&mi)
                    } else {
                        mi.tx_size as usize
                    };
                    let n4_w = (bw << 1) >> ss;
                    let n4_h = (bh << 1) >> ss;
                    let step = 1u32 << tx_size;
                    let (mbw, mbh, max_w, max_h) = max_blocks(&b, n4_w, n4_h, ss);
                    let mut row = 0;
                    while row < mbh {
                        let mut col = 0;
                        while col < mbw {
                            eobtotal += self
                                .reconstruct_inter(&b, &mi, plane, row, col, tx_size, max_w, max_h);
                            col += step;
                        }
                        row += step;
                    }
                }
                if !less8x8 && eobtotal == 0 {
                    mi.skip = true;
                }
            }
        }

        self.corrupted |= self.r.has_error();

        // Publish the block's mode info to every mi position it covers.
        let cols = p.mi_cols as usize;
        for y in 0..y_mis as usize {
            let base = (mi_row as usize + y) * cols + mi_col as usize;
            self.w.grid[base..base + x_mis as usize].fill(mi);
        }

        if p.filter_level != 0 {
            let sb_cols = p.mi_cols.div_ceil(8) as usize;
            let idx = (mi_row as usize >> 3) * sb_cols + (mi_col as usize >> 3);
            let level = self.lf.level(mi.segment_id, mi.ref_frame[0], mi.mode);
            let mb = MaskBlock {
                sb_type: bsize,
                tx_size: mi.tx_size as usize,
                skip_inter: mi.skip && mi.is_inter(),
                level,
            };
            if let Some(lfm) = self.w.lfms.get_mut(idx) {
                build_mask(lfm, &mb, mi_row, mi_col, bw as usize, bh as usize);
            }
        }
    }

    fn reset_skip_context(&mut self, b: &Blk) {
        for plane in 0..3 {
            let ss = (plane > 0) as u32;
            let n4_w = ((b.bw << 1) >> ss) as usize;
            let n4_h = ((b.bh << 1) >> ss) as usize;
            let a0 = ((b.mi_col * 2) >> ss) as usize;
            let above = &mut self.w.above_nz[plane];
            let end = (a0 + n4_w).min(above.len());
            above[a0..end].fill(0);
            let l0 = (((b.mi_row * 2) & 15) >> ss) as usize;
            let lend = (l0 + n4_h).min(16);
            self.left_nz[plane][l0..lend].fill(0);
        }
    }

    // --- mode info ---------------------------------------------------------

    fn read_skip(&mut self, b: &Blk, segment_id: u8) -> bool {
        if self.p.seg.active(segment_id as usize, SEG_LVL_SKIP) {
            return true;
        }
        let ctx =
            b.above.is_some_and(|m| m.skip) as usize + b.left.is_some_and(|m| m.skip) as usize;
        let skip = self.r.read_bool(self.fc.skip[ctx]);
        if let Some(c) = self.counts.as_deref_mut() {
            c.skip[ctx][skip as usize] += 1;
        }
        skip
    }

    fn read_tx_size(&mut self, b: &Blk, bsize: usize, allow_select: bool) -> u8 {
        let max_tx = MAX_TXSIZE[bsize];
        let tx_mode = self.p.tx_mode;
        if allow_select && tx_mode == TX_MODE_SELECT && bsize >= BLOCK_8X8 {
            // get_tx_size_context
            let mut above_ctx = match b.above {
                Some(m) if !m.skip => m.tx_size,
                _ => max_tx,
            };
            let mut left_ctx = match b.left {
                Some(m) if !m.skip => m.tx_size,
                _ => max_tx,
            };
            if b.left.is_none() {
                left_ctx = above_ctx;
            }
            if b.above.is_none() {
                above_ctx = left_ctx;
            }
            let ctx = ((above_ctx + left_ctx) > max_tx) as usize;
            let fc = self.fc;
            let probs: &[u8] = match max_tx {
                1 => &fc.tx8[ctx],
                2 => &fc.tx16[ctx],
                _ => &fc.tx32[ctx],
            };
            let mut tx = self.r.read_bool(probs[0]) as u8;
            if tx != 0 && max_tx >= 2 {
                tx += self.r.read_bool(probs[1]) as u8;
                if tx != 1 && max_tx >= 3 {
                    tx += self.r.read_bool(probs[2]) as u8;
                }
            }
            if let Some(c) = self.counts.as_deref_mut() {
                match max_tx {
                    1 => c.tx8[ctx][tx as usize] += 1,
                    2 => c.tx16[ctx][tx as usize] += 1,
                    _ => c.tx32[ctx][tx as usize] += 1,
                }
            }
            tx
        } else {
            max_tx.min(TX_MODE_TO_BIGGEST_TX_SIZE[tx_mode as usize])
        }
    }

    fn seg_offset(&self, b: &Blk) -> usize {
        (b.mi_row * self.p.mi_cols + b.mi_col) as usize
    }

    fn set_segment_id(&mut self, b: &Blk, id: u8) {
        let cols = self.p.mi_cols as usize;
        let off = self.seg_offset(b);
        for y in 0..b.y_mis as usize {
            let s = off + y * cols;
            self.seg_maps.cur[s..s + b.x_mis as usize].fill(id);
        }
    }

    fn copy_segment_id(&mut self, b: &Blk) {
        let cols = self.p.mi_cols as usize;
        let off = self.seg_offset(b);
        for y in 0..b.y_mis as usize {
            let s = off + y * cols;
            let n = b.x_mis as usize;
            self.seg_maps.cur[s..s + n].copy_from_slice(&self.seg_maps.last[s..s + n]);
        }
    }

    fn read_intra_frame_mode_info(&mut self, b: &Blk, mi: &mut ModeInfo) {
        let bsize = mi.sb_type as usize;
        // read_intra_segment_id
        mi.segment_id = if !self.p.seg.enabled {
            0
        } else if !self.p.seg.update_map {
            self.copy_segment_id(b);
            0
        } else {
            let id = self.r.read_tree(&SEGMENT_TREE, &self.p.seg.tree_probs) as u8;
            self.set_segment_id(b, id);
            id
        };
        mi.skip = self.read_skip(b, mi.segment_id);
        mi.tx_size = self.read_tx_size(b, bsize, true);
        mi.ref_frame = [INTRA_FRAME, NO_REF];
        let read = |s: &mut Self, mi: &ModeInfo, block: usize| -> u8 {
            let a = above_block_mode(mi, b.above.as_ref(), block);
            let l = left_block_mode(mi, b.left.as_ref(), block);
            s.r.read_tree(
                &INTRA_MODE_TREE,
                &g::KF_Y_MODE_PROBS[a as usize][l as usize],
            ) as u8
        };
        match bsize {
            BLOCK_4X4 => {
                for i in 0..4 {
                    let m = read(self, mi, i);
                    mi.bmi_mode[i] = m;
                }
                mi.mode = mi.bmi_mode[3];
            }
            BLOCK_4X8 => {
                let m0 = read(self, mi, 0);
                mi.bmi_mode[0] = m0;
                mi.bmi_mode[2] = m0;
                let m1 = read(self, mi, 1);
                mi.bmi_mode[1] = m1;
                mi.bmi_mode[3] = m1;
                mi.mode = m1;
            }
            BLOCK_8X4 => {
                let m0 = read(self, mi, 0);
                mi.bmi_mode[0] = m0;
                mi.bmi_mode[1] = m0;
                let m2 = read(self, mi, 2);
                mi.bmi_mode[2] = m2;
                mi.bmi_mode[3] = m2;
                mi.mode = m2;
            }
            _ => {
                mi.mode = read(self, mi, 0);
            }
        }
        mi.uv_mode = self
            .r
            .read_tree(&INTRA_MODE_TREE, &g::KF_UV_MODE_PROBS[mi.mode as usize])
            as u8;
    }

    fn read_intra_mode_y(&mut self, size_group: usize) -> u8 {
        let m = self
            .r
            .read_tree(&INTRA_MODE_TREE, &self.fc.y_mode[size_group]);
        if let Some(c) = self.counts.as_deref_mut() {
            c.y_mode[size_group][m] += 1;
        }
        m as u8
    }

    fn read_inter_frame_mode_info(&mut self, b: &Blk, mi: &mut ModeInfo) {
        let bsize = mi.sb_type as usize;
        // read_inter_segment_id
        let seg = &self.p.seg;
        mi.segment_id = if !seg.enabled {
            0
        } else {
            let cols = self.p.mi_cols as usize;
            let off = self.seg_offset(b);
            let mut pred = u8::MAX;
            for y in 0..b.y_mis as usize {
                for x in 0..b.x_mis as usize {
                    pred = pred.min(self.seg_maps.last[off + y * cols + x]);
                }
            }
            let pred = pred & 7;
            if !seg.update_map {
                self.copy_segment_id(b);
                pred
            } else {
                let id = if seg.temporal_update {
                    let ctx = b.above.is_some_and(|m| m.seg_id_predicted) as usize
                        + b.left.is_some_and(|m| m.seg_id_predicted) as usize;
                    mi.seg_id_predicted = self.r.read_bool(seg.pred_probs[ctx]);
                    if mi.seg_id_predicted {
                        pred
                    } else {
                        self.r.read_tree(&SEGMENT_TREE, &seg.tree_probs) as u8
                    }
                } else {
                    self.r.read_tree(&SEGMENT_TREE, &seg.tree_probs) as u8
                };
                self.set_segment_id(b, id);
                id
            }
        };
        mi.skip = self.read_skip(b, mi.segment_id);
        // read_is_inter_block
        let inter = if self.p.seg.active(mi.segment_id as usize, SEG_LVL_REF_FRAME) {
            self.p.seg.data(mi.segment_id as usize, SEG_LVL_REF_FRAME) != INTRA_FRAME as i32
        } else {
            let ctx = intra_inter_context(b);
            let v = self.r.read_bool(self.fc.intra_inter[ctx]);
            if let Some(c) = self.counts.as_deref_mut() {
                c.intra_inter[ctx][v as usize] += 1;
            }
            v
        };
        mi.tx_size = self.read_tx_size(b, bsize, !mi.skip || !inter);
        if inter {
            self.read_inter_block_mode_info(b, mi);
        } else {
            // read_intra_block_mode_info
            match bsize {
                BLOCK_4X4 => {
                    for i in 0..4 {
                        mi.bmi_mode[i] = self.read_intra_mode_y(0);
                    }
                    mi.mode = mi.bmi_mode[3];
                }
                BLOCK_4X8 => {
                    let m0 = self.read_intra_mode_y(0);
                    mi.bmi_mode[0] = m0;
                    mi.bmi_mode[2] = m0;
                    let m1 = self.read_intra_mode_y(0);
                    mi.bmi_mode[1] = m1;
                    mi.bmi_mode[3] = m1;
                    mi.mode = m1;
                }
                BLOCK_8X4 => {
                    let m0 = self.read_intra_mode_y(0);
                    mi.bmi_mode[0] = m0;
                    mi.bmi_mode[1] = m0;
                    let m2 = self.read_intra_mode_y(0);
                    mi.bmi_mode[2] = m2;
                    mi.bmi_mode[3] = m2;
                    mi.mode = m2;
                }
                _ => mi.mode = self.read_intra_mode_y(SIZE_GROUP[bsize] as usize),
            }
            let uv = self
                .r
                .read_tree(&INTRA_MODE_TREE, &self.fc.uv_mode[mi.mode as usize]);
            if let Some(c) = self.counts.as_deref_mut() {
                c.uv_mode[mi.mode as usize][uv] += 1;
            }
            mi.uv_mode = uv as u8;
            mi.interp_filter = SWITCHABLE_FILTERS;
            mi.ref_frame = [INTRA_FRAME, NO_REF];
        }
    }

    fn read_ref_frames(&mut self, b: &Blk, segment_id: u8) -> [i8; 2] {
        let p = self.p;
        if p.seg.active(segment_id as usize, SEG_LVL_REF_FRAME) {
            return [
                p.seg.data(segment_id as usize, SEG_LVL_REF_FRAME) as i8,
                NO_REF,
            ];
        }
        let mode = if p.reference_mode == REFERENCE_MODE_SELECT {
            let ctx = reference_mode_context(p, b);
            let m = self.r.read_bool(self.fc.comp_inter[ctx]);
            if let Some(c) = self.counts.as_deref_mut() {
                c.comp_inter[ctx][m as usize] += 1;
            }
            if m {
                COMPOUND_REFERENCE
            } else {
                SINGLE_REFERENCE
            }
        } else {
            p.reference_mode
        };
        if mode == COMPOUND_REFERENCE {
            let idx = p.sign_bias[p.comp_fixed_ref as usize] as usize;
            let ctx = comp_ref_context(p, b);
            let bit = self.r.read_bool(self.fc.comp_ref[ctx]);
            if let Some(c) = self.counts.as_deref_mut() {
                c.comp_ref[ctx][bit as usize] += 1;
            }
            let mut rf = [0i8; 2];
            rf[idx] = p.comp_fixed_ref;
            rf[1 - idx] = p.comp_var_ref[bit as usize];
            rf
        } else {
            let ctx0 = single_ref_p1_context(b);
            let bit0 = self.r.read_bool(self.fc.single_ref[ctx0][0]);
            if let Some(c) = self.counts.as_deref_mut() {
                c.single_ref[ctx0][0][bit0 as usize] += 1;
            }
            if bit0 {
                let ctx1 = single_ref_p2_context(b);
                let bit1 = self.r.read_bool(self.fc.single_ref[ctx1][1]);
                if let Some(c) = self.counts.as_deref_mut() {
                    c.single_ref[ctx1][1][bit1 as usize] += 1;
                }
                [if bit1 { ALTREF_FRAME } else { GOLDEN_FRAME }, NO_REF]
            } else {
                [LAST_FRAME, NO_REF]
            }
        }
    }

    fn read_inter_mode(&mut self, ctx: usize) -> u8 {
        let m = self.r.read_tree(&INTER_MODE_TREE, &self.fc.inter_mode[ctx]);
        if let Some(c) = self.counts.as_deref_mut() {
            c.inter_mode[ctx][m] += 1;
        }
        NEARESTMV + m as u8
    }

    fn read_mv_component(&mut self, comp: usize, usehp: bool) -> i32 {
        let mc = &self.fc.mv.comps[comp];
        let sign = self.r.read_bool(mc.sign);
        let class = self.r.read_tree(&MV_CLASS_TREE, &mc.classes);
        let class0 = class == 0;
        let (d, mut mag) = if class0 {
            (self.r.read_bool(mc.class0[0]) as i32, 0i32)
        } else {
            let n = class; // mv_class + CLASS0_BITS - 1
            let mut d = 0i32;
            for i in 0..n {
                d |= (self.r.read_bool(mc.bits[i]) as i32) << i;
            }
            (d, 2 << (class + 2))
        };
        let fr = if class0 {
            self.r.read_tree(&MV_FP_TREE, &mc.class0_fp[d as usize & 1])
        } else {
            self.r.read_tree(&MV_FP_TREE, &mc.fp)
        } as i32;
        let hp = if usehp {
            self.r.read_bool(if class0 { mc.class0_hp } else { mc.hp }) as i32
        } else {
            1
        };
        mag += ((d << 3) | (fr << 1) | hp) + 1;
        if sign {
            -mag
        } else {
            mag
        }
    }

    /// `read_mv`; returns the new MV (i16 wrap like libvpx's `short` add).
    fn read_mv(&mut self, refmv: Mv) -> Mv {
        let joint = self.r.read_tree(&MV_JOINT_TREE, &self.fc.mv.joints);
        let use_hp = self.p.allow_hp && use_mv_hp(refmv);
        let mut diff = (0i32, 0i32);
        if joint == 2 || joint == 3 {
            diff.0 = self.read_mv_component(0, use_hp);
        }
        if joint == 1 || joint == 3 {
            diff.1 = self.read_mv_component(1, use_hp);
        }
        if let Some(c) = self.counts.as_deref_mut() {
            c.inc_mv(diff.0, diff.1);
        }
        Mv {
            row: (refmv.row as i32 + diff.0) as i16,
            col: (refmv.col as i32 + diff.1) as i16,
        }
    }

    /// `assign_mv`: false when a new MV is out of range.
    fn assign_mv(
        &mut self,
        mode: u8,
        out: &mut [Mv; 2],
        ref_mv: &[Mv; 2],
        near_nearest: &[Mv; 2],
        compound: bool,
    ) -> bool {
        match mode {
            NEWMV => {
                let mut ok = true;
                for i in 0..1 + compound as usize {
                    out[i] = self.read_mv(ref_mv[i]);
                    ok = ok && is_mv_valid(out[i]);
                }
                ok
            }
            NEARMV | NEARESTMV => {
                *out = *near_nearest;
                true
            }
            ZEROMV => {
                *out = [Mv::default(); 2];
                true
            }
            _ => false,
        }
    }

    fn read_inter_block_mode_info(&mut self, b: &Blk, mi: &mut ModeInfo) {
        let p = self.p;
        let bsize = mi.sb_type as usize;
        let mut best_ref_mvs = [Mv::default(); 2];
        mi.ref_frame = self.read_ref_frames(b, mi.segment_id);
        let compound = mi.has_second_ref();
        let search = &MV_REF_BLOCKS[bsize];
        // get_mode_context
        let mut counter = 0usize;
        for &(r, c) in &search[..2] {
            if let Some(cand) = self.candidate(b, r, c) {
                counter += MODE_2_COUNTER[cand.mode as usize & 15] as usize;
            }
        }
        let inter_mode_ctx = (COUNTER_TO_CONTEXT[counter.min(18)] as usize).min(6);
        if p.seg.active(mi.segment_id as usize, SEG_LVL_SKIP) {
            mi.mode = ZEROMV;
            if bsize < BLOCK_8X8 {
                self.error = Some(super::DecodeError::Corrupt(
                    "invalid usage of segment feature on small blocks",
                ));
                return;
            }
        } else if bsize >= BLOCK_8X8 {
            mi.mode = self.read_inter_mode(inter_mode_ctx);
        }
        mi.interp_filter = if p.interp_filter == SWITCHABLE {
            let ctx = switchable_interp_context(b);
            let f = self
                .r
                .read_tree(&SWITCHABLE_INTERP_TREE, &self.fc.switchable_interp[ctx]);
            if let Some(c) = self.counts.as_deref_mut() {
                c.switchable_interp[ctx][f] += 1;
            }
            f as u8
        } else {
            p.interp_filter
        };
        if bsize < BLOCK_8X8 {
            let n4w = 1usize << b.bmode_wl;
            let n4h = 1usize << b.bmode_hl;
            let mut got_new = false;
            let mut best_sub8x8 = [Mv::default(); 2];
            best_sub8x8[1] = Mv {
                row: i16::MIN,
                col: i16::MIN,
            };
            let mut b_mode = ZEROMV;
            let mut idy = 0;
            while idy < 2 {
                let mut idx = 0;
                while idx < 2 {
                    let j = idy * 2 + idx;
                    b_mode = self.read_inter_mode(inter_mode_ctx);
                    if b_mode == NEARESTMV || b_mode == NEARMV {
                        for (rf, best) in best_sub8x8
                            .iter_mut()
                            .enumerate()
                            .take(1 + compound as usize)
                        {
                            *best = self.append_sub8x8_mvs(b, mi, b_mode, j, rf);
                        }
                    } else if b_mode == NEWMV && !got_new {
                        for (rf, best) in best_ref_mvs
                            .iter_mut()
                            .enumerate()
                            .take(1 + compound as usize)
                        {
                            let (list, _) =
                                self.find_mv_refs(b, NEWMV, mi.ref_frame[rf], search, -1, mi);
                            *best = lower_mv_precision(list[0], p.allow_hp);
                            got_new = true;
                        }
                    }
                    let mut out = mi.bmi_mv[j];
                    if !self.assign_mv(b_mode, &mut out, &best_ref_mvs, &best_sub8x8, compound) {
                        self.corrupted = true;
                        return;
                    }
                    mi.bmi_mv[j] = out;
                    if n4h == 2 {
                        mi.bmi_mv[j + 2] = mi.bmi_mv[j];
                        mi.bmi_mode[j + 2] = b_mode;
                    }
                    if n4w == 2 {
                        mi.bmi_mv[j + 1] = mi.bmi_mv[j];
                        mi.bmi_mode[j + 1] = b_mode;
                    }
                    mi.bmi_mode[j] = b_mode;
                    idx += n4w;
                }
                idy += n4h;
            }
            mi.mode = b_mode;
            mi.mv = mi.bmi_mv[3];
        } else {
            if mi.mode != ZEROMV {
                for (rf, best) in best_ref_mvs
                    .iter_mut()
                    .enumerate()
                    .take(1 + compound as usize)
                {
                    let (list, count) =
                        self.find_mv_refs(b, mi.mode, mi.ref_frame[rf], search, -1, mi);
                    *best = lower_mv_precision(list[count - 1], p.allow_hp);
                }
            }
            let mut out = mi.mv;
            let refs = best_ref_mvs;
            if !self.assign_mv(mi.mode, &mut out, &refs, &refs, compound) {
                self.corrupted = true;
            }
            mi.mv = out;
        }
    }

    /// The candidate at (`r`, `c`) mi relative to the block, if inside the
    /// tile (`is_inside`).
    #[inline]
    fn candidate(&self, b: &Blk, r: i8, c: i8) -> Option<&ModeInfo> {
        let row = b.mi_row as i32 + r as i32;
        let col = b.mi_col as i32 + c as i32;
        if row < 0
            || col < self.mi_col_start as i32
            || row >= self.p.mi_rows as i32
            || col >= self.mi_col_end as i32
        {
            None
        } else {
            Some(self.grid_at(row as u32, col as u32))
        }
    }

    /// `dec_find_mv_refs`; `cur` is the block being decoded (its `bmi` for
    /// sub-8x8 candidates is not used: candidates are always neighbours).
    fn find_mv_refs(
        &self,
        b: &Blk,
        mode: u8,
        ref_frame: i8,
        search: &[(i8, i8); 8],
        block: i32,
        _cur: &ModeInfo,
    ) -> ([Mv; 2], usize) {
        let p = self.p;
        let sign_bias = &p.sign_bias;
        let mut list = [Mv::default(); 2];
        let mut count = 0usize;
        let early_break = mode != NEARMV;
        let mut different_ref_found = false;
        let prev = if p.use_prev_frame_mvs {
            let other = &self.w.mvs[1 - self.w.mvs_cur];
            other
                .get((b.mi_row * p.mi_cols + b.mi_col) as usize)
                .copied()
        } else {
            None
        };

        // ADD_MV_REF_LIST_EB; returns true when the search is done.
        let add = |mv: Mv, list: &mut [Mv; 2], count: &mut usize| -> bool {
            if *count > 0 {
                if mv != list[0] {
                    list[*count] = mv;
                    *count += 1;
                    return true;
                }
                false
            } else {
                list[0] = mv;
                *count = 1;
                early_break
            }
        };
        let scale_mv = |m: &ModeInfo, which: usize| -> Mv {
            let mut mv = m.mv[which];
            if sign_bias[m.ref_frame[which].clamp(0, 3) as usize]
                != sign_bias[ref_frame.clamp(0, 3) as usize]
            {
                mv.row = mv.row.wrapping_neg();
                mv.col = mv.col.wrapping_neg();
            }
            mv
        };

        let done = 'search: {
            let mut i = 0;
            if block >= 0 {
                while i < 2 {
                    let (r, c) = search[i];
                    if let Some(cand) = self.candidate(b, r, c) {
                        different_ref_found = true;
                        let sub = |which: usize| -> Mv {
                            if (cand.sb_type as usize) < BLOCK_8X8 {
                                cand.bmi_mv
                                    [IDX_N_COLUMN_TO_SUBBLOCK[block as usize][(c == 0) as usize]]
                                    [which]
                            } else {
                                cand.mv[which]
                            }
                        };
                        if cand.ref_frame[0] == ref_frame {
                            if add(sub(0), &mut list, &mut count) {
                                break 'search true;
                            }
                        } else if cand.ref_frame[1] == ref_frame
                            && add(sub(1), &mut list, &mut count)
                        {
                            break 'search true;
                        }
                    }
                    i += 1;
                }
            }
            while i < 8 {
                let (r, c) = search[i];
                if let Some(cand) = self.candidate(b, r, c) {
                    different_ref_found = true;
                    if cand.ref_frame[0] == ref_frame {
                        if add(cand.mv[0], &mut list, &mut count) {
                            break 'search true;
                        }
                    } else if cand.ref_frame[1] == ref_frame
                        && add(cand.mv[1], &mut list, &mut count)
                    {
                        break 'search true;
                    }
                }
                i += 1;
            }
            if let Some(pm) = prev {
                if pm.ref_frame[0] == ref_frame {
                    if add(pm.mv[0], &mut list, &mut count) {
                        break 'search true;
                    }
                } else if pm.ref_frame[1] == ref_frame && add(pm.mv[1], &mut list, &mut count) {
                    break 'search true;
                }
            }
            if different_ref_found {
                for &(r, c) in search.iter() {
                    if let Some(cand) = self.candidate(b, r, c) {
                        if cand.is_inter() {
                            if cand.ref_frame[0] != ref_frame
                                && add(scale_mv(cand, 0), &mut list, &mut count)
                            {
                                break 'search true;
                            }
                            if cand.has_second_ref()
                                && cand.ref_frame[1] != ref_frame
                                && cand.mv[1] != cand.mv[0]
                                && add(scale_mv(cand, 1), &mut list, &mut count)
                            {
                                break 'search true;
                            }
                        }
                    }
                }
            }
            if let Some(pm) = prev {
                if pm.ref_frame[0] != ref_frame && pm.ref_frame[0] > INTRA_FRAME {
                    let mut mv = pm.mv[0];
                    if sign_bias[pm.ref_frame[0].clamp(0, 3) as usize]
                        != sign_bias[ref_frame.clamp(0, 3) as usize]
                    {
                        mv.row = mv.row.wrapping_neg();
                        mv.col = mv.col.wrapping_neg();
                    }
                    if add(mv, &mut list, &mut count) {
                        break 'search true;
                    }
                }
                if pm.ref_frame[1] > INTRA_FRAME
                    && pm.ref_frame[1] != ref_frame
                    && pm.mv[1] != pm.mv[0]
                {
                    let mut mv = pm.mv[1];
                    if sign_bias[pm.ref_frame[1].clamp(0, 3) as usize]
                        != sign_bias[ref_frame.clamp(0, 3) as usize]
                    {
                        mv.row = mv.row.wrapping_neg();
                        mv.col = mv.col.wrapping_neg();
                    }
                    if add(mv, &mut list, &mut count) {
                        break 'search true;
                    }
                }
            }
            false
        };
        if !done {
            count = if mode == NEARMV { 2 } else { 1 };
        }
        // clamp_mv_ref
        const MV_BORDER: i32 = 16 << 3;
        for mv in list.iter_mut().take(count) {
            let col = clamp_c(
                mv.col as i32,
                b.mb_to_left - MV_BORDER,
                b.mb_to_right + MV_BORDER,
            );
            let row = clamp_c(
                mv.row as i32,
                b.mb_to_top - MV_BORDER,
                b.mb_to_bottom + MV_BORDER,
            );
            mv.col = col as i16;
            mv.row = row as i16;
        }
        (list, count)
    }

    /// `append_sub8x8_mvs_for_idx`.
    fn append_sub8x8_mvs(&self, b: &Blk, mi: &ModeInfo, b_mode: u8, block: usize, rf: usize) -> Mv {
        let search = &MV_REF_BLOCKS[mi.sb_type as usize];
        let rframe = mi.ref_frame[rf];
        let bmi = &mi.bmi_mv;
        match block {
            0 => {
                let (list, count) = self.find_mv_refs(b, b_mode, rframe, search, 0, mi);
                list[count - 1]
            }
            1 | 2 => {
                if b_mode == NEARESTMV {
                    bmi[0][rf]
                } else {
                    let (list, _) = self.find_mv_refs(b, b_mode, rframe, search, block as i32, mi);
                    for cand in list {
                        if bmi[0][rf] != cand {
                            return cand;
                        }
                    }
                    Mv::default()
                }
            }
            _ => {
                if b_mode == NEARESTMV {
                    bmi[2][rf]
                } else {
                    if bmi[2][rf] != bmi[1][rf] {
                        return bmi[1][rf];
                    }
                    if bmi[2][rf] != bmi[0][rf] {
                        return bmi[0][rf];
                    }
                    let (list, _) = self.find_mv_refs(b, b_mode, rframe, search, block as i32, mi);
                    for cand in list {
                        if bmi[2][rf] != cand {
                            return cand;
                        }
                    }
                    Mv::default()
                }
            }
        }
    }

    // --- reconstruction ----------------------------------------------------

    fn plane_geom(&mut self, plane: usize) -> (&mut [u8], usize, usize) {
        match plane {
            0 => self.fb.y_mut(),
            1 => self.fb.u_mut(),
            _ => self.fb.v_mut(),
        }
    }

    /// `vp9_decode_block_tokens`: returns the eob and leaves the coefficients
    /// in `self.w.dqcoeff`.
    #[allow(clippy::too_many_arguments)]
    fn decode_tokens(
        &mut self,
        b: &Blk,
        mi: &ModeInfo,
        plane: usize,
        row: u32,
        col: u32,
        tx_size: usize,
        scan: &'static super::tokens::ScanOrder,
        max_w: u32,
        max_h: u32,
    ) -> usize {
        let ss = (plane > 0) as u32;
        let a0 = ((b.mi_col * 2) >> ss) as usize + col as usize;
        let l0 = (((b.mi_row * 2) & 15) >> ss) as usize + row as usize;
        let txw = 1usize << tx_size;
        let above = &self.w.above_nz[plane];
        let ctx_a = (a0..a0 + txw).any(|i| above.get(i).is_some_and(|&v| v != 0));
        let ctx_l = (l0..l0 + txw).any(|i| self.left_nz[plane].get(i).is_some_and(|&v| v != 0));
        let ctx = ctx_a as usize + ctx_l as usize;
        let seg = (mi.segment_id & 7) as usize;
        let dq = self.p.dequant[seg][(plane > 0) as usize];
        let inp = CoefInput {
            tx_size,
            plane_type: (plane > 0) as usize,
            is_inter: mi.is_inter() as usize,
            dq,
            ctx,
            scan,
        };
        let eob = decode_coefs(
            &mut self.r,
            self.fc,
            self.counts.as_deref_mut(),
            &inp,
            &mut self.w.dqcoeff,
            &mut self.w.token_cache,
        );
        let nz = (eob > 0) as u8;
        // Entries past the frame edge are cleared (the ctx_shift of libvpx).
        let wa = if max_w != 0 && txw as u32 + col > max_w {
            (max_w - col) as usize
        } else {
            txw
        };
        let hl = if max_h != 0 && txw as u32 + row > max_h {
            (max_h - row) as usize
        } else {
            txw
        };
        let above = &mut self.w.above_nz[plane];
        for i in 0..txw {
            if let Some(v) = above.get_mut(a0 + i) {
                *v = if i < wa { nz } else { 0 };
            }
        }
        for i in 0..txw {
            if let Some(v) = self.left_nz[plane].get_mut(l0 + i) {
                *v = if i < hl { nz } else { 0 };
            }
        }
        eob
    }

    fn inverse_transform(
        &mut self,
        plane: usize,
        off: usize,
        tx_size: usize,
        tx_type: usize,
        eob: usize,
        scan: &[i16],
    ) {
        let lossless = self.p.lossless;
        let coeffs = std::mem::take(&mut self.w.dqcoeff);
        {
            let (data, _, stride) = self.plane_geom(plane);
            if lossless {
                itx::iwht4x4_add(&coeffs, data, off, stride, eob);
            } else {
                itx::inverse_transform_add(tx_size, tx_type, &coeffs, eob, data, off, stride);
            }
        }
        self.w.dqcoeff = coeffs;
        for &s in &scan[..eob.min(scan.len())] {
            self.w.dqcoeff[s as usize] = 0;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn predict_and_reconstruct_intra(
        &mut self,
        b: &Blk,
        mi: &ModeInfo,
        plane: usize,
        row: u32,
        col: u32,
        tx_size: usize,
        max_w: u32,
        max_h: u32,
    ) {
        let ss = (plane > 0) as u32;
        let mut mode = if plane == 0 { mi.mode } else { mi.uv_mode };
        if (mi.sb_type as usize) < BLOCK_8X8 && plane == 0 {
            mode = mi.bmi_mode[((row << 1) + col) as usize & 3];
        }
        let mode = mode.min(TM_PRED);
        let n4_wl = b.bwl - ss;
        let txw = 1u32 << tx_size;
        let edge = IntraEdge {
            x0: (-b.mb_to_left >> (3 + ss)) + 4 * col as i32,
            y0: (-b.mb_to_top >> (3 + ss)) + 4 * row as i32,
            frame_width: self.p.aligned_w >> ss,
            frame_height: self.p.aligned_h >> ss,
            mb_to_right_edge_neg: b.mb_to_right < 0,
            mb_to_bottom_edge_neg: b.mb_to_bottom < 0,
            have_top: row > 0 || b.above.is_some(),
            have_left: col > 0 || b.left.is_some(),
            have_right: (col + txw) < (1 << n4_wl),
        };
        let px = ((b.mi_col * 8) >> ss) as usize + 4 * col as usize;
        let py = ((b.mi_row * 8) >> ss) as usize + 4 * row as usize;
        let off = {
            let (data, origin, stride) = self.plane_geom(plane);
            let off = origin + py * stride + px;
            predict(data, off, stride, mode, tx_size, &edge);
            off
        };
        if !mi.skip {
            let (tx_type, scan) = if plane > 0 || self.p.lossless {
                (itx::DCT_DCT, &DEFAULT_SCANS[tx_size])
            } else {
                let t = INTRA_MODE_TO_TX_TYPE[mode as usize];
                (t as usize, scan_order(tx_size, t))
            };
            let eob = self.decode_tokens(b, mi, plane, row, col, tx_size, scan, max_w, max_h);
            if eob > 0 {
                self.inverse_transform(plane, off, tx_size, tx_type, eob, scan.scan);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reconstruct_inter(
        &mut self,
        b: &Blk,
        mi: &ModeInfo,
        plane: usize,
        row: u32,
        col: u32,
        tx_size: usize,
        max_w: u32,
        max_h: u32,
    ) -> usize {
        let ss = (plane > 0) as u32;
        let scan = &DEFAULT_SCANS[tx_size];
        let eob = self.decode_tokens(b, mi, plane, row, col, tx_size, scan, max_w, max_h);
        if eob > 0 {
            let px = ((b.mi_col * 8) >> ss) as usize + 4 * col as usize;
            let py = ((b.mi_row * 8) >> ss) as usize + 4 * row as usize;
            let (_, origin, stride) = self.plane_geom(plane);
            let off = origin + py * stride + px;
            self.inverse_transform(plane, off, tx_size, itx::DCT_DCT, eob, scan.scan);
        }
        eob
    }

    /// `dec_build_inter_predictors_sb`.
    fn build_inter_predictors_sb(&mut self, b: &Blk, mi: &ModeInfo) {
        let compound = mi.has_second_ref();
        let mi_x = (b.mi_col * 8) as i32;
        let mi_y = (b.mi_row * 8) as i32;
        let filter = mi.interp_filter;
        for rf in 0..1 + compound as usize {
            let frame = (mi.ref_frame[rf] - LAST_FRAME).clamp(0, 2) as usize;
            let sf = self.p.scales[frame];
            self.stats.scaled += sf.is_scaled() as u64;
            if !sf.is_valid() {
                self.error = Some(super::DecodeError::Corrupt(
                    "reference frame has invalid dimensions",
                ));
                return;
            }
            let Some(rfb) = self.refs[frame] else {
                self.error = Some(super::DecodeError::Corrupt("reference slot is empty"));
                return;
            };
            for plane in 0..3 {
                let ss = (plane > 0) as u32;
                let (rdata, rorigin, rstride) = match plane {
                    0 => {
                        let (d, o, s, _, _) = rfb.y();
                        (d, o, s)
                    }
                    1 => {
                        let (d, o, s, _, _) = rfb.u();
                        (d, o, s)
                    }
                    _ => {
                        let (d, o, s, _, _) = rfb.v();
                        (d, o, s)
                    }
                };
                let (cw, ch) = if plane == 0 {
                    (rfb.crop_width as i32, rfb.crop_height as i32)
                } else {
                    (
                        rfb.crop_width.div_ceil(2) as i32,
                        rfb.crop_height.div_ceil(2) as i32,
                    )
                };
                let rp = RefPlane {
                    data: rdata,
                    origin: rorigin,
                    stride: rstride,
                    crop_w: cw,
                    crop_h: ch,
                };
                let n4_w = ((b.bw << 1) >> ss) as i32;
                let n4_h = ((b.bh << 1) >> ss) as i32;
                let (bw4, bh4) = (4 * n4_w, 4 * n4_h);
                let px = ((b.mi_col * 8) >> ss) as usize;
                let py = ((b.mi_row * 8) >> ss) as usize;
                let fb: &mut FrameBuffer = self.fb;
                let (ddata, dorigin, dstride) = match plane {
                    0 => fb.y_mut(),
                    1 => fb.u_mut(),
                    _ => fb.v_mut(),
                };
                let doff = dorigin + py * dstride + px;
                let mk = |x: i32, y: i32, w: usize, h: usize| McBlock {
                    ss_x: ss,
                    ss_y: ss,
                    bw: bw4,
                    bh: bh4,
                    x,
                    y,
                    w,
                    h,
                    mi_x,
                    mi_y,
                    mb_to_left_edge: b.mb_to_left,
                    mb_to_right_edge: b.mb_to_right,
                    mb_to_top_edge: b.mb_to_top,
                    mb_to_bottom_edge: b.mb_to_bottom,
                };
                if (mi.sb_type as usize) < BLOCK_8X8 {
                    let mut i = 0usize;
                    for y in 0..n4_h {
                        for x in 0..n4_w {
                            let mv = if plane == 0 {
                                mi.bmi_mv[i][rf]
                            } else {
                                // mi_mv_pred_q4
                                let sr: i32 = (0..4).map(|k| mi.bmi_mv[k][rf].row as i32).sum();
                                let sc: i32 = (0..4).map(|k| mi.bmi_mv[k][rf].col as i32).sum();
                                Mv {
                                    row: round_q4(sr) as i16,
                                    col: round_q4(sc) as i16,
                                }
                            };
                            i += 1;
                            build_inter_predictor(
                                ddata,
                                doff,
                                dstride,
                                &rp,
                                &mk(4 * x, 4 * y, 4, 4),
                                mv.row as i32,
                                mv.col as i32,
                                filter,
                                &sf,
                                rf == 1,
                                &mut self.w.scratch,
                            );
                        }
                    }
                } else {
                    let mv = mi.mv[rf];
                    build_inter_predictor(
                        ddata,
                        doff,
                        dstride,
                        &rp,
                        &mk(0, 0, bw4 as usize, bh4 as usize),
                        mv.row as i32,
                        mv.col as i32,
                        filter,
                        &sf,
                        rf == 1,
                        &mut self.w.scratch,
                    );
                }
            }
        }
    }
}

/// `round_mv_comp_q4`.
fn round_q4(v: i32) -> i32 {
    (if v < 0 { v - 2 } else { v + 2 }) / 4
}

fn uv_tx_size(mi: &ModeInfo) -> usize {
    if (mi.sb_type as usize) < BLOCK_8X8 {
        0
    } else {
        UV_TXSIZE_420[mi.sb_type as usize][mi.tx_size as usize & 3] as usize
    }
}

/// (`max_blocks_wide` loop bound, `max_blocks_high` bound, `xd->max_blocks_wide`,
/// `xd->max_blocks_high`).
fn max_blocks(b: &Blk, n4_w: u32, n4_h: u32, ss: u32) -> (u32, u32, u32, u32) {
    let mbw = if b.mb_to_right >= 0 {
        n4_w as i32
    } else {
        n4_w as i32 + (b.mb_to_right >> (5 + ss))
    };
    let mbh = if b.mb_to_bottom >= 0 {
        n4_h as i32
    } else {
        n4_h as i32 + (b.mb_to_bottom >> (5 + ss))
    };
    let mbw = mbw.max(0) as u32;
    let mbh = mbh.max(0) as u32;
    (
        mbw,
        mbh,
        if b.mb_to_right >= 0 { 0 } else { mbw },
        if b.mb_to_bottom >= 0 { 0 } else { mbh },
    )
}

/// `use_mv_hp`.
fn use_mv_hp(mv: Mv) -> bool {
    ((mv.row as i32).abs() >> 3) < 8 && ((mv.col as i32).abs() >> 3) < 8
}

/// `lower_mv_precision`.
fn lower_mv_precision(mut mv: Mv, allow_hp: bool) -> Mv {
    if !(allow_hp && use_mv_hp(mv)) {
        if mv.row & 1 != 0 {
            mv.row += if mv.row > 0 { -1 } else { 1 };
        }
        if mv.col & 1 != 0 {
            mv.col += if mv.col > 0 { -1 } else { 1 };
        }
    }
    mv
}

/// `is_mv_valid`.
fn is_mv_valid(mv: Mv) -> bool {
    const MV_UPP: i32 = (1 << 14) - 1;
    const MV_LOW: i32 = -(1 << 14);
    let (r, c) = (mv.row as i32, mv.col as i32);
    r > MV_LOW && r < MV_UPP && c > MV_LOW && c < MV_UPP
}

fn above_block_mode(cur: &ModeInfo, above: Option<&ModeInfo>, b: usize) -> u8 {
    if b == 0 || b == 1 {
        match above {
            Some(a) if !a.is_inter() => a.y_mode(b + 2),
            _ => DC_PRED,
        }
    } else {
        cur.bmi_mode[b - 2]
    }
}

fn left_block_mode(cur: &ModeInfo, left: Option<&ModeInfo>, b: usize) -> u8 {
    if b == 0 || b == 2 {
        match left {
            Some(l) if !l.is_inter() => l.y_mode(b + 1),
            _ => DC_PRED,
        }
    } else {
        cur.bmi_mode[b - 1]
    }
}

fn intra_inter_context(b: &Blk) -> usize {
    match (b.above.as_ref(), b.left.as_ref()) {
        (Some(a), Some(l)) => {
            let ai = !a.is_inter();
            let li = !l.is_inter();
            if ai && li {
                3
            } else {
                (ai || li) as usize
            }
        }
        (Some(e), None) | (None, Some(e)) => 2 * (!e.is_inter()) as usize,
        (None, None) => 0,
    }
}

fn switchable_interp_context(b: &Blk) -> usize {
    let left = b.left.map_or(SWITCHABLE_FILTERS, |m| m.interp_filter);
    let above = b.above.map_or(SWITCHABLE_FILTERS, |m| m.interp_filter);
    let c = if left == above {
        left
    } else if left == SWITCHABLE_FILTERS {
        above
    } else if above == SWITCHABLE_FILTERS {
        left
    } else {
        SWITCHABLE_FILTERS
    };
    (c as usize).min(3)
}

fn reference_mode_context(p: &Params, b: &Blk) -> usize {
    let fixed = p.comp_fixed_ref;
    match (b.above.as_ref(), b.left.as_ref()) {
        (Some(a), Some(l)) => {
            if !a.has_second_ref() && !l.has_second_ref() {
                ((a.ref_frame[0] == fixed) ^ (l.ref_frame[0] == fixed)) as usize
            } else if !a.has_second_ref() {
                2 + (a.ref_frame[0] == fixed || !a.is_inter()) as usize
            } else if !l.has_second_ref() {
                2 + (l.ref_frame[0] == fixed || !l.is_inter()) as usize
            } else {
                4
            }
        }
        (Some(e), None) | (None, Some(e)) => {
            if !e.has_second_ref() {
                (e.ref_frame[0] == fixed) as usize
            } else {
                3
            }
        }
        (None, None) => 1,
    }
}

fn comp_ref_context(p: &Params, b: &Blk) -> usize {
    let fix_ref_idx = p.sign_bias[p.comp_fixed_ref.clamp(0, 3) as usize] as usize;
    let var_ref_idx = 1 - fix_ref_idx;
    let var1 = p.comp_var_ref[1];
    let var0 = p.comp_var_ref[0];
    match (b.above.as_ref(), b.left.as_ref()) {
        (Some(a), Some(l)) => {
            let ai = !a.is_inter();
            let li = !l.is_inter();
            if ai && li {
                2
            } else if ai || li {
                let e = if ai { l } else { a };
                if !e.has_second_ref() {
                    1 + 2 * (e.ref_frame[0] != var1) as usize
                } else {
                    1 + 2 * (e.ref_frame[var_ref_idx] != var1) as usize
                }
            } else {
                let l_sg = !l.has_second_ref();
                let a_sg = !a.has_second_ref();
                let vrfa = if a_sg {
                    a.ref_frame[0]
                } else {
                    a.ref_frame[var_ref_idx]
                };
                let vrfl = if l_sg {
                    l.ref_frame[0]
                } else {
                    l.ref_frame[var_ref_idx]
                };
                if vrfa == vrfl && var1 == vrfa {
                    0
                } else if l_sg && a_sg {
                    if (vrfa == p.comp_fixed_ref && vrfl == var0)
                        || (vrfl == p.comp_fixed_ref && vrfa == var0)
                    {
                        4
                    } else if vrfa == vrfl {
                        3
                    } else {
                        1
                    }
                } else if l_sg || a_sg {
                    let vrfc = if l_sg { vrfa } else { vrfl };
                    let rfs = if a_sg { vrfa } else { vrfl };
                    if vrfc == var1 && rfs != var1 {
                        1
                    } else if rfs == var1 && vrfc != var1 {
                        2
                    } else {
                        4
                    }
                } else if vrfa == vrfl {
                    4
                } else {
                    2
                }
            }
        }
        (Some(e), None) | (None, Some(e)) => {
            if !e.is_inter() {
                2
            } else if e.has_second_ref() {
                4 * (e.ref_frame[var_ref_idx] != var1) as usize
            } else {
                3 * (e.ref_frame[0] != var1) as usize
            }
        }
        (None, None) => 2,
    }
}

fn single_ref_p1_context(b: &Blk) -> usize {
    match (b.above.as_ref(), b.left.as_ref()) {
        (Some(a), Some(l)) => {
            let ai = !a.is_inter();
            let li = !l.is_inter();
            if ai && li {
                2
            } else if ai || li {
                let e = if ai { l } else { a };
                if !e.has_second_ref() {
                    4 * (e.ref_frame[0] == LAST_FRAME) as usize
                } else {
                    1 + (e.ref_frame[0] == LAST_FRAME || e.ref_frame[1] == LAST_FRAME) as usize
                }
            } else {
                let ahs = a.has_second_ref();
                let lhs = l.has_second_ref();
                let (a0, a1, l0, l1) = (
                    a.ref_frame[0],
                    a.ref_frame[1],
                    l.ref_frame[0],
                    l.ref_frame[1],
                );
                if ahs && lhs {
                    1 + (a0 == LAST_FRAME
                        || a1 == LAST_FRAME
                        || l0 == LAST_FRAME
                        || l1 == LAST_FRAME) as usize
                } else if ahs || lhs {
                    let rfs = if !ahs { a0 } else { l0 };
                    let crf1 = if ahs { a0 } else { l0 };
                    let crf2 = if ahs { a1 } else { l1 };
                    if rfs == LAST_FRAME {
                        3 + (crf1 == LAST_FRAME || crf2 == LAST_FRAME) as usize
                    } else {
                        (crf1 == LAST_FRAME || crf2 == LAST_FRAME) as usize
                    }
                } else {
                    2 * (a0 == LAST_FRAME) as usize + 2 * (l0 == LAST_FRAME) as usize
                }
            }
        }
        (Some(e), None) | (None, Some(e)) => {
            if !e.is_inter() {
                2
            } else if !e.has_second_ref() {
                4 * (e.ref_frame[0] == LAST_FRAME) as usize
            } else {
                1 + (e.ref_frame[0] == LAST_FRAME || e.ref_frame[1] == LAST_FRAME) as usize
            }
        }
        (None, None) => 2,
    }
}

fn single_ref_p2_context(b: &Blk) -> usize {
    match (b.above.as_ref(), b.left.as_ref()) {
        (Some(a), Some(l)) => {
            let ai = !a.is_inter();
            let li = !l.is_inter();
            if ai && li {
                2
            } else if ai || li {
                let e = if ai { l } else { a };
                if !e.has_second_ref() {
                    if e.ref_frame[0] == LAST_FRAME {
                        3
                    } else {
                        4 * (e.ref_frame[0] == GOLDEN_FRAME) as usize
                    }
                } else {
                    1 + 2
                        * (e.ref_frame[0] == GOLDEN_FRAME || e.ref_frame[1] == GOLDEN_FRAME)
                            as usize
                }
            } else {
                let ahs = a.has_second_ref();
                let lhs = l.has_second_ref();
                let (a0, a1, l0, l1) = (
                    a.ref_frame[0],
                    a.ref_frame[1],
                    l.ref_frame[0],
                    l.ref_frame[1],
                );
                if ahs && lhs {
                    if a0 == l0 && a1 == l1 {
                        3 * (a0 == GOLDEN_FRAME
                            || a1 == GOLDEN_FRAME
                            || l0 == GOLDEN_FRAME
                            || l1 == GOLDEN_FRAME) as usize
                    } else {
                        2
                    }
                } else if ahs || lhs {
                    let rfs = if !ahs { a0 } else { l0 };
                    let crf1 = if ahs { a0 } else { l0 };
                    let crf2 = if ahs { a1 } else { l1 };
                    if rfs == GOLDEN_FRAME {
                        3 + (crf1 == GOLDEN_FRAME || crf2 == GOLDEN_FRAME) as usize
                    } else if rfs == ALTREF_FRAME {
                        (crf1 == GOLDEN_FRAME || crf2 == GOLDEN_FRAME) as usize
                    } else {
                        1 + 2 * (crf1 == GOLDEN_FRAME || crf2 == GOLDEN_FRAME) as usize
                    }
                } else if a0 == LAST_FRAME && l0 == LAST_FRAME {
                    3
                } else if a0 == LAST_FRAME || l0 == LAST_FRAME {
                    let edge0 = if a0 == LAST_FRAME { l0 } else { a0 };
                    4 * (edge0 == GOLDEN_FRAME) as usize
                } else {
                    2 * (a0 == GOLDEN_FRAME) as usize + 2 * (l0 == GOLDEN_FRAME) as usize
                }
            }
        }
        (Some(e), None) | (None, Some(e)) => {
            if !e.is_inter() || (e.ref_frame[0] == LAST_FRAME && !e.has_second_ref()) {
                2
            } else if !e.has_second_ref() {
                4 * (e.ref_frame[0] == GOLDEN_FRAME) as usize
            } else {
                3 * (e.ref_frame[0] == GOLDEN_FRAME || e.ref_frame[1] == GOLDEN_FRAME) as usize
            }
        }
        (None, None) => 2,
    }
}
