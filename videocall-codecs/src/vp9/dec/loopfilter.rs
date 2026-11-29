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

//! The loop filter: the bit-mask path of libvpx `vp9/common/vp9_loopfilter.c`
//! (`vp9_build_mask`, `vp9_adjust_mask`, `vp9_filter_block_plane_ss00/ss11`,
//! `filter_selectively_*`) and the kernels of `vpx_dsp/loopfilter.c`.

use super::header::{LoopFilterParams, Segmentation, SEG_LVL_ALT_LF};
use super::tables::UV_TXSIZE_420;

const LEFT_64X64_TXFORM_MASK: [u64; 4] = [
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0x5555_5555_5555_5555,
    0x1111_1111_1111_1111,
];
const ABOVE_64X64_TXFORM_MASK: [u64; 4] = [
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0x00ff_00ff_00ff_00ff,
    0x0000_00ff_0000_00ff,
];
const LEFT_PREDICTION_MASK: [u64; 13] = [
    0x1,
    0x1,
    0x1,
    0x1,
    0x101,
    0x1,
    0x101,
    0x0101_0101,
    0x101,
    0x0101_0101,
    0x0101_0101_0101_0101,
    0x0101_0101,
    0x0101_0101_0101_0101,
];
const ABOVE_PREDICTION_MASK: [u64; 13] = [
    0x1, 0x1, 0x1, 0x1, 0x1, 0x3, 0x3, 0x3, 0xf, 0xf, 0xf, 0xff, 0xff,
];
const SIZE_MASK: [u64; 13] = [
    0x1,
    0x1,
    0x1,
    0x1,
    0x101,
    0x3,
    0x303,
    0x0303_0303,
    0x0f0f,
    0x0f0f_0f0f,
    0x0f0f_0f0f_0f0f_0f0f,
    0xffff_ffff,
    0xffff_ffff_ffff_ffff,
];
const LEFT_BORDER: u64 = 0x1111_1111_1111_1111;
const ABOVE_BORDER: u64 = 0x0000_00ff_0000_00ff;
const LEFT_64X64_TXFORM_MASK_UV: [u16; 4] = [0xffff, 0xffff, 0x5555, 0x1111];
const ABOVE_64X64_TXFORM_MASK_UV: [u16; 4] = [0xffff, 0xffff, 0x0f0f, 0x000f];
const LEFT_PREDICTION_MASK_UV: [u16; 13] = [
    0x1, 0x1, 0x1, 0x1, 0x1, 0x1, 0x1, 0x11, 0x1, 0x11, 0x1111, 0x11, 0x1111,
];
const ABOVE_PREDICTION_MASK_UV: [u16; 13] = [
    0x1, 0x1, 0x1, 0x1, 0x1, 0x1, 0x1, 0x1, 0x3, 0x3, 0x3, 0xf, 0xf,
];
const SIZE_MASK_UV: [u16; 13] = [
    0x1, 0x1, 0x1, 0x1, 0x1, 0x1, 0x1, 0x11, 0x3, 0x33, 0x3333, 0xff, 0xffff,
];
const LEFT_BORDER_UV: u16 = 0x1111;
const ABOVE_BORDER_UV: u16 = 0x000f;

/// `LOOP_FILTER_MASK` for one superblock.
#[derive(Clone, Copy)]
pub struct LfMask {
    left_y: [u64; 4],
    above_y: [u64; 4],
    int_4x4_y: u64,
    left_uv: [u16; 4],
    above_uv: [u16; 4],
    int_4x4_uv: u16,
    lfl_y: [u8; 64],
}

impl Default for LfMask {
    fn default() -> Self {
        Self {
            left_y: [0; 4],
            above_y: [0; 4],
            int_4x4_y: 0,
            left_uv: [0; 4],
            above_uv: [0; 4],
            int_4x4_uv: 0,
            lfl_y: [0; 64],
        }
    }
}

/// `loop_filter_thresh` for one level.
#[derive(Clone, Copy, Default)]
struct Thresh {
    mblim: u8,
    lim: u8,
    hev_thr: u8,
}

/// Frame-level loop-filter tables (`loop_filter_info_n`).
pub struct LfInfo {
    lfthr: [Thresh; 64],
    /// `lvl[seg][ref][mode]`.
    lvl: [[[u8; 2]; 4]; 8],
}

impl LfInfo {
    /// `update_sharpness` + `vp9_loop_filter_frame_init`.
    pub fn new(lf: &LoopFilterParams, seg: &Segmentation) -> Self {
        let mut lfthr = [Thresh::default(); 64];
        let s = lf.sharpness as i32;
        for (lvl, t) in lfthr.iter_mut().enumerate() {
            let lvl = lvl as i32;
            let mut lim = lvl >> ((s > 0) as i32 + (s > 4) as i32);
            if s > 0 && lim > 9 - s {
                lim = 9 - s;
            }
            if lim < 1 {
                lim = 1;
            }
            t.lim = lim as u8;
            t.mblim = (2 * (lvl + 2) + lim) as u8;
            t.hev_thr = (lvl >> 4) as u8;
        }
        let default = lf.filter_level as i32;
        let scale = 1 << (default >> 5);
        let mut lvl = [[[0u8; 2]; 4]; 8];
        for (seg_id, l) in lvl.iter_mut().enumerate() {
            let mut lvl_seg = default;
            if seg.active(seg_id, SEG_LVL_ALT_LF) {
                let data = seg.data(seg_id, SEG_LVL_ALT_LF);
                lvl_seg = (if seg.abs_delta { data } else { default + data }).clamp(0, 63);
            }
            if !lf.mode_ref_delta_enabled {
                *l = [[lvl_seg as u8; 2]; 4];
            } else {
                let intra = lvl_seg + lf.ref_deltas[0] as i32 * scale;
                l[0][0] = intra.clamp(0, 63) as u8;
                for (rf, row) in l.iter_mut().enumerate().skip(1) {
                    for (mode, out) in row.iter_mut().enumerate() {
                        let v = lvl_seg
                            + lf.ref_deltas[rf] as i32 * scale
                            + lf.mode_deltas[mode] as i32 * scale;
                        *out = v.clamp(0, 63) as u8;
                    }
                }
            }
        }
        Self { lfthr, lvl }
    }

    /// `get_filter_level`.
    pub fn level(&self, segment_id: u8, ref0: i8, mode: u8) -> u8 {
        let mode_lf = matches!(mode, 10 | 11 | 13) as usize;
        self.lvl[(segment_id & 7) as usize][ref0.clamp(0, 3) as usize][mode_lf]
    }
}

const FIRST_BLOCK_IN_16X16: [[bool; 8]; 8] = {
    let mut t = [[false; 8]; 8];
    let mut r = 0;
    while r < 8 {
        let mut c = 0;
        while c < 8 {
            t[r][c] = r % 2 == 0 && c % 2 == 0;
            c += 1;
        }
        r += 1;
    }
    t
};

/// What `vp9_build_mask` needs from a block's mode info.
pub struct MaskBlock {
    pub sb_type: usize,
    pub tx_size: usize,
    pub skip_inter: bool,
    pub level: u8,
}

/// `vp9_build_mask`.
pub fn build_mask(lfm: &mut LfMask, b: &MaskBlock, mi_row: u32, mi_col: u32, bw: usize, bh: usize) {
    if b.level == 0 {
        return;
    }
    let bs = b.sb_type;
    let tx_y = b.tx_size;
    let tx_uv = UV_TXSIZE_420[bs][tx_y] as usize;
    let row_in_sb = (mi_row & 7) as usize;
    let col_in_sb = (mi_col & 7) as usize;
    let shift_y = col_in_sb + (row_in_sb << 3);
    let shift_uv = (col_in_sb >> 1) + ((row_in_sb >> 1) << 2);
    let build_uv = FIRST_BLOCK_IN_16X16[row_in_sb][col_in_sb];
    let mut index = shift_y;
    for _ in 0..bh {
        let end = (index + bw).min(64);
        if index < 64 {
            lfm.lfl_y[index..end].fill(b.level);
        }
        index += 8;
    }
    lfm.above_y[tx_y] |= ABOVE_PREDICTION_MASK[bs] << shift_y;
    lfm.left_y[tx_y] |= LEFT_PREDICTION_MASK[bs] << shift_y;
    if build_uv {
        lfm.above_uv[tx_uv] |= ABOVE_PREDICTION_MASK_UV[bs] << shift_uv;
        lfm.left_uv[tx_uv] |= LEFT_PREDICTION_MASK_UV[bs] << shift_uv;
    }
    if b.skip_inter {
        return;
    }
    lfm.above_y[tx_y] |= (SIZE_MASK[bs] & ABOVE_64X64_TXFORM_MASK[tx_y]) << shift_y;
    lfm.left_y[tx_y] |= (SIZE_MASK[bs] & LEFT_64X64_TXFORM_MASK[tx_y]) << shift_y;
    if build_uv {
        lfm.above_uv[tx_uv] |= (SIZE_MASK_UV[bs] & ABOVE_64X64_TXFORM_MASK_UV[tx_uv]) << shift_uv;
        lfm.left_uv[tx_uv] |= (SIZE_MASK_UV[bs] & LEFT_64X64_TXFORM_MASK_UV[tx_uv]) << shift_uv;
    }
    if tx_y == 0 {
        lfm.int_4x4_y |= SIZE_MASK[bs] << shift_y;
    }
    if build_uv && tx_uv == 0 {
        lfm.int_4x4_uv |= SIZE_MASK_UV[bs] << shift_uv;
    }
}

/// `vp9_adjust_mask`.
fn adjust_mask(lfm: &mut LfMask, mi_row: u32, mi_col: u32, mi_rows: u32, mi_cols: u32) {
    lfm.left_y[2] |= lfm.left_y[3];
    lfm.above_y[2] |= lfm.above_y[3];
    lfm.left_uv[2] |= lfm.left_uv[3];
    lfm.above_uv[2] |= lfm.above_uv[3];
    lfm.left_y[1] |= lfm.left_y[0] & LEFT_BORDER;
    lfm.left_y[0] &= !LEFT_BORDER;
    lfm.above_y[1] |= lfm.above_y[0] & ABOVE_BORDER;
    lfm.above_y[0] &= !ABOVE_BORDER;
    lfm.left_uv[1] |= lfm.left_uv[0] & LEFT_BORDER_UV;
    lfm.left_uv[0] &= !LEFT_BORDER_UV;
    lfm.above_uv[1] |= lfm.above_uv[0] & ABOVE_BORDER_UV;
    lfm.above_uv[0] &= !ABOVE_BORDER_UV;

    if mi_row + 8 > mi_rows {
        let rows = (mi_rows - mi_row) as u64;
        let mask_y = (1u64 << (rows << 3)) - 1;
        let mask_uv = ((1u32 << (((rows + 1) >> 1) << 2)) - 1) as u16;
        for i in 0..3 {
            lfm.left_y[i] &= mask_y;
            lfm.above_y[i] &= mask_y;
            lfm.left_uv[i] &= mask_uv;
            lfm.above_uv[i] &= mask_uv;
        }
        lfm.int_4x4_y &= mask_y;
        lfm.int_4x4_uv &= mask_uv;
        if rows == 1 {
            lfm.above_uv[1] |= lfm.above_uv[2];
            lfm.above_uv[2] = 0;
        }
        if rows == 5 {
            lfm.above_uv[1] |= lfm.above_uv[2] & 0xff00;
            lfm.above_uv[2] &= !(lfm.above_uv[2] & 0xff00);
        }
    }
    if mi_col + 8 > mi_cols {
        let columns = (mi_cols - mi_col) as u64;
        let mask_y = ((1u64 << columns) - 1) * 0x0101_0101_0101_0101;
        let mask_uv = (((1u32 << ((columns + 1) >> 1)) - 1) * 0x1111) as u16;
        let mask_uv_int = (((1u32 << (columns >> 1)) - 1) * 0x1111) as u16;
        for i in 0..3 {
            lfm.left_y[i] &= mask_y;
            lfm.above_y[i] &= mask_y;
            lfm.left_uv[i] &= mask_uv;
            lfm.above_uv[i] &= mask_uv;
        }
        lfm.int_4x4_y &= mask_y;
        lfm.int_4x4_uv &= mask_uv_int;
        if columns == 1 {
            lfm.left_uv[1] |= lfm.left_uv[2];
            lfm.left_uv[2] = 0;
        }
        if columns == 5 {
            lfm.left_uv[1] |= lfm.left_uv[2] & 0xcccc;
            lfm.left_uv[2] &= !(lfm.left_uv[2] & 0xcccc);
        }
    }
    if mi_col == 0 {
        for i in 0..3 {
            lfm.left_y[i] &= 0xfefe_fefe_fefe_fefe;
            lfm.left_uv[i] &= 0xeeee;
        }
    }
}

// --- kernels ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    F4,
    F8,
    F16,
}

/// Lanes processed together: eight positions along an edge, one per lane,
/// the way the libvpx SIMD kernels work. Values fit in `i16`.
const LANES: usize = 8;
type Lanes = [i16; LANES];

#[inline(always)]
fn sclamp16(v: i16) -> i16 {
    v.clamp(-128, 127)
}

/// Lane-wise `|a - b| <= limit` as an all-ones / all-zeros mask.
#[inline(always)]
fn le_mask(a: &Lanes, b: &Lanes, limit: i16) -> Lanes {
    std::array::from_fn(|i| -(((a[i] - b[i]).abs() <= limit) as i16))
}

#[inline(always)]
fn and(a: Lanes, b: Lanes) -> Lanes {
    std::array::from_fn(|i| a[i] & b[i])
}

/// `(m & a) | (!m & b)`.
#[inline(always)]
fn select(m: &Lanes, a: &Lanes, b: &Lanes) -> Lanes {
    std::array::from_fn(|i| (m[i] & a[i]) | (!m[i] & b[i]))
}

#[inline(always)]
fn none(m: &Lanes) -> bool {
    m.iter().fold(0, |acc, &v| acc | v) == 0
}

/// `filter_mask`, `flat_mask4`, `flat_mask5`, `hev_mask` and the
/// `filter4` / `filter8` / `filter16` kernels of `vpx_dsp/loopfilter.c`,
/// applied lane-wise and branch-free so the compiler can vectorise them.
/// `r[0..16]` are p7..p0, q0..q7; only `r[4..12]` are read for [`Kind::F4`]
/// and [`Kind::F8`].
#[inline(always)]
fn filter_lanes<const K: u8>(r: &mut [Lanes; 16], t: Thresh) {
    let (lim, blim, thr) = (t.lim as i16, t.mblim as i16, t.hev_thr as i16);
    let o = *r;
    let (p3, p2, p1, p0) = (&o[4], &o[5], &o[6], &o[7]);
    let (q0, q1, q2, q3) = (&o[8], &o[9], &o[10], &o[11]);
    let edge: Lanes = std::array::from_fn(|i| {
        -(((p0[i] - q0[i]).abs() * 2 + ((p1[i] - q1[i]).abs() >> 1) <= blim) as i16)
    });
    let mask = and(
        and(
            and(le_mask(p3, p2, lim), le_mask(p2, p1, lim)),
            and(le_mask(p1, p0, lim), le_mask(q1, q0, lim)),
        ),
        and(and(le_mask(q2, q1, lim), le_mask(q3, q2, lim)), edge),
    );
    if none(&mask) {
        return;
    }
    // filter4; lanes outside the mask come out unchanged.
    let hev: Lanes = std::array::from_fn(|i| {
        -((((p1[i] - p0[i]).abs() > thr) | ((q1[i] - q0[i]).abs() > thr)) as i16)
    });
    let mut f4 = [[0i16; LANES]; 4]; // p1, p0, q0, q1
    for i in 0..LANES {
        let (ps1, ps0, qs0, qs1) = (p1[i] - 128, p0[i] - 128, q0[i] - 128, q1[i] - 128);
        let mut filter = sclamp16(ps1 - qs1) & hev[i];
        filter = sclamp16(filter + 3 * (qs0 - ps0)) & mask[i];
        let filter1 = sclamp16(filter + 4) >> 3;
        let filter2 = sclamp16(filter + 3) >> 3;
        let f = ((filter1 + 1) >> 1) & !hev[i];
        f4[0][i] = sclamp16(ps1 + f) + 128;
        f4[1][i] = sclamp16(ps0 + filter2) + 128;
        f4[2][i] = sclamp16(qs0 - filter1) + 128;
        f4[3][i] = sclamp16(qs1 - f) + 128;
    }
    let flat = if K == 4 {
        [0; LANES]
    } else {
        and(
            and(
                and(le_mask(p1, p0, 1), le_mask(q1, q0, 1)),
                and(le_mask(p2, p0, 1), le_mask(q2, q0, 1)),
            ),
            and(and(le_mask(p3, p0, 1), le_mask(q3, q0, 1)), mask),
        )
    };
    if none(&flat) {
        r[6..10].copy_from_slice(&f4);
        return;
    }
    let mut f8 = [[0i16; LANES]; 6]; // p2 .. q2
    for i in 0..LANES {
        let (p3, p2, p1, p0) = (p3[i], p2[i], p1[i], p0[i]);
        let (q0, q1, q2, q3) = (q0[i], q1[i], q2[i], q3[i]);
        f8[0][i] = (p3 + p3 + p3 + 2 * p2 + p1 + p0 + q0 + 4) >> 3;
        f8[1][i] = (p3 + p3 + p2 + 2 * p1 + p0 + q0 + q1 + 4) >> 3;
        f8[2][i] = (p3 + p2 + p1 + 2 * p0 + q0 + q1 + q2 + 4) >> 3;
        f8[3][i] = (p2 + p1 + p0 + 2 * q0 + q1 + q2 + q3 + 4) >> 3;
        f8[4][i] = (p1 + p0 + q0 + 2 * q1 + q2 + q3 + q3 + 4) >> 3;
        f8[5][i] = (p0 + q0 + q1 + 2 * q2 + q3 + q3 + q3 + 4) >> 3;
    }
    // Rows 5..11 after filter8-or-filter4.
    let mut mid = [o[5], f4[0], f4[1], f4[2], f4[3], o[10]];
    for (m, f) in mid.iter_mut().zip(&f8) {
        *m = select(&flat, f, m);
    }
    let flat2 = if K == 16 {
        and(
            and(
                and(le_mask(&o[3], p0, 1), le_mask(&o[2], p0, 1)),
                and(le_mask(&o[1], p0, 1), le_mask(&o[0], p0, 1)),
            ),
            and(
                and(
                    and(le_mask(&o[12], q0, 1), le_mask(&o[13], q0, 1)),
                    and(le_mask(&o[14], q0, 1), le_mask(&o[15], q0, 1)),
                ),
                flat,
            ),
        )
    } else {
        [0; LANES]
    };
    r[5..11].copy_from_slice(&mid);
    if none(&flat2) {
        return;
    }
    // filter16: a 15-tap box with edge replication, as a running sum.
    let at = |j: i32| &o[j.clamp(0, 15) as usize];
    let mut sum: Lanes = std::array::from_fn(|i| (-6..=8).map(|j| at(j)[i]).sum::<i16>() + o[1][i]);
    let mut f16 = [[0i16; LANES]; 16];
    f16[1] = std::array::from_fn(|i| (sum[i] + 8) >> 4);
    for k in 2..15i32 {
        let (add, sub, cur, prev) = (at(k + 7), at(k - 8), &o[k as usize], &o[k as usize - 1]);
        for i in 0..LANES {
            sum[i] += add[i] - sub[i] + cur[i] - prev[i];
        }
        f16[k as usize] = std::array::from_fn(|i| (sum[i] + 8) >> 4);
    }
    for k in 1..15 {
        r[k] = select(&flat2, &f16[k], &r[k]);
    }
}

/// Filters `count` (a multiple of 8) positions along an edge. `step`
/// crosses the edge, `along` moves along it.
#[inline(always)]
fn filter_edge(
    buf: &mut [u8],
    pos: usize,
    step: usize,
    along: usize,
    count: usize,
    kind: Kind,
    t: Thresh,
) {
    match kind {
        Kind::F4 => filter_edge_k::<4, 4>(buf, pos, step, along, count, t),
        Kind::F8 => filter_edge_k::<4, 8>(buf, pos, step, along, count, t),
        Kind::F16 => filter_edge_k::<8, 16>(buf, pos, step, along, count, t),
    }
}

/// [`filter_edge`] for filter `K` (4, 8 or 16 wide), which reads `REACH`
/// samples on each side.
fn filter_edge_k<const REACH: usize, const K: u8>(
    buf: &mut [u8],
    pos: usize,
    step: usize,
    along: usize,
    count: usize,
    t: Thresh,
) {
    let lo = 8 - REACH;
    let mut group = 0;
    while group < count {
        let first = pos + group * along;
        let mut r = [[0i16; LANES]; 16];
        if step == 1 {
            // A vertical edge: each lane is a row; transpose in and out.
            let mut rows = [[0u8; 16]; LANES];
            for (lane, row) in rows.iter_mut().enumerate() {
                let at = first + lane * along - REACH;
                row[..2 * REACH].copy_from_slice(&buf[at..at + 2 * REACH]);
            }
            for k in 0..2 * REACH {
                for lane in 0..LANES {
                    r[lo + k][lane] = rows[lane][k] as i16;
                }
            }
            filter_lanes::<K>(&mut r, t);
            for k in 0..2 * REACH {
                for lane in 0..LANES {
                    rows[lane][k] = r[lo + k][lane] as u8;
                }
            }
            for (lane, row) in rows.iter().enumerate() {
                let at = first + lane * along - REACH;
                buf[at..at + 2 * REACH].copy_from_slice(&row[..2 * REACH]);
            }
        } else {
            // A horizontal edge: each tap is a run of 8 pixels in one row.
            for k in 0..2 * REACH {
                let at = first + k * step - REACH * step;
                let src = &buf[at..at + LANES];
                for lane in 0..LANES {
                    r[lo + k][lane] = src[lane] as i16;
                }
            }
            filter_lanes::<K>(&mut r, t);
            for k in 0..2 * REACH {
                let at = first + k * step - REACH * step;
                let dst = &mut buf[at..at + LANES];
                for lane in 0..LANES {
                    dst[lane] = r[lo + k][lane] as u8;
                }
            }
        }
        group += LANES;
    }
}

/// One plane's buffer view for filtering.
pub struct LfPlane<'a> {
    pub data: &'a mut [u8],
    pub origin: usize,
    pub stride: usize,
}

impl LfInfo {
    #[inline]
    fn t(&self, lvl: u8) -> Thresh {
        self.lfthr[(lvl & 63) as usize]
    }

    /// `filter_selectively_vert_row2` for one 8-pixel column step: filters
    /// the two rows `s` and `s + 8*pitch`.
    #[allow(clippy::too_many_arguments)]
    fn vert_row2(
        &self,
        buf: &mut [u8],
        s: usize,
        pitch: usize,
        ss: bool,
        masks: [u32; 4],
        lfl: &[u8],
        lfl_base: usize,
    ) {
        let [mut m16, mut m8, mut m4, mut m4i] = masks;
        let cutoff = if ss { 0xff } else { 0xffff };
        let fwd = if ss { 4 } else { 8 };
        let dual_one = 1u32 | (1 << fwd);
        let mut mask = (m16 | m8 | m4 | m4i) & cutoff;
        let mut ss0 = s;
        let mut li = lfl_base;
        while mask != 0 {
            if mask & dual_one != 0 {
                let t0 = self.t(lfl[li]);
                let t1 = self.t(lfl[li + fwd]);
                let ss1 = ss0 + 8 * pitch;
                let rows = [ss0, ss1];
                let ts = [t0, t1];
                if m16 & dual_one != 0 {
                    if m16 & dual_one == dual_one {
                        // vpx_lpf_vertical_16_dual: the first block's
                        // thresholds for both halves.
                        filter_edge(buf, ss0, 1, pitch, 16, Kind::F16, t0);
                    } else {
                        let i = (m16 & 1 == 0) as usize;
                        filter_edge(buf, rows[i], 1, pitch, 8, Kind::F16, ts[i]);
                    }
                }
                for (m, kind, off) in [
                    (m8, Kind::F8, 0usize),
                    (m4, Kind::F4, 0),
                    (m4i, Kind::F4, 4),
                ] {
                    if m & dual_one != 0 {
                        if m & dual_one == dual_one {
                            filter_edge(buf, ss0 + off, 1, pitch, 8, kind, t0);
                            filter_edge(buf, ss1 + off, 1, pitch, 8, kind, t1);
                        } else {
                            let i = (m & 1 == 0) as usize;
                            filter_edge(buf, rows[i] + off, 1, pitch, 8, kind, ts[i]);
                        }
                    }
                }
            }
            ss0 += 8;
            li += 1;
            m16 >>= 1;
            m8 >>= 1;
            m4 >>= 1;
            m4i >>= 1;
            mask = (mask & !dual_one) >> 1;
        }
    }

    /// `filter_selectively_horiz`.
    #[allow(clippy::too_many_arguments)]
    fn horiz(
        &self,
        buf: &mut [u8],
        mut s: usize,
        pitch: usize,
        masks: [u32; 4],
        lfl: &[u8],
        mut li: usize,
    ) {
        let [mut m16, mut m8, mut m4, mut m4i] = masks;
        let mut mask = m16 | m8 | m4 | m4i;
        while mask != 0 {
            let mut count = 1;
            if mask & 1 != 0 {
                let t = self.t(lfl[li]);
                if m16 & 1 != 0 {
                    if m16 & 3 == 3 {
                        filter_edge(buf, s, pitch, 1, 16, Kind::F16, t);
                        count = 2;
                    } else {
                        filter_edge(buf, s, pitch, 1, 8, Kind::F16, t);
                    }
                } else if m8 & 1 != 0 || m4 & 1 != 0 {
                    let kind = if m8 & 1 != 0 { Kind::F8 } else { Kind::F4 };
                    let m = if m8 & 1 != 0 { m8 } else { m4 };
                    if m & 3 == 3 {
                        let tn = self.t(lfl[li + 1]);
                        filter_edge(buf, s, pitch, 1, 8, kind, t);
                        filter_edge(buf, s + 8, pitch, 1, 8, kind, tn);
                        if m4i & 1 != 0 {
                            filter_edge(buf, s + 4 * pitch, pitch, 1, 8, Kind::F4, t);
                        }
                        if m4i & 2 != 0 && (m4i & 1 == 0 || m4i & 3 == 3) {
                            filter_edge(buf, s + 8 + 4 * pitch, pitch, 1, 8, Kind::F4, tn);
                        }
                        count = 2;
                    } else {
                        filter_edge(buf, s, pitch, 1, 8, kind, t);
                        if m4i & 1 != 0 {
                            filter_edge(buf, s + 4 * pitch, pitch, 1, 8, Kind::F4, t);
                        }
                    }
                } else {
                    filter_edge(buf, s + 4 * pitch, pitch, 1, 8, Kind::F4, t);
                }
            }
            s += 8 * count;
            li += count;
            m16 >>= count;
            m8 >>= count;
            m4 >>= count;
            m4i >>= count;
            mask >>= count;
        }
    }
}

/// Filters the whole frame (`loop_filter_rows` with the 4:2:0 path). `lfms`
/// holds one mask per superblock, row-major with `sb_cols` per row; it is
/// adjusted in place.
pub fn filter_frame(
    info: &LfInfo,
    planes: [LfPlane; 3],
    lfms: &mut [LfMask],
    mi_rows: u32,
    mi_cols: u32,
) {
    let [y, u, v] = planes;
    let sb_cols = mi_cols.div_ceil(8) as usize;
    let mut sb_row = 0usize;
    let mut mi_row = 0u32;
    let mut y = y;
    let mut u = u;
    let mut v = v;
    while mi_row < mi_rows {
        let mut mi_col = 0u32;
        let mut sb_col = 0usize;
        while mi_col < mi_cols {
            let lfm = &mut lfms[sb_row * sb_cols + sb_col];
            adjust_mask(lfm, mi_row, mi_col, mi_rows, mi_cols);
            let yo = y.origin + (mi_row as usize * 8) * y.stride + mi_col as usize * 8;
            filter_ss00(info, y.data, yo, y.stride, mi_row, mi_rows, lfm);
            let uo = u.origin + (mi_row as usize * 4) * u.stride + mi_col as usize * 4;
            filter_ss11(info, u.data, uo, u.stride, mi_row, mi_rows, lfm);
            let vo = v.origin + (mi_row as usize * 4) * v.stride + mi_col as usize * 4;
            filter_ss11(info, v.data, vo, v.stride, mi_row, mi_rows, lfm);
            mi_col += 8;
            sb_col += 1;
        }
        mi_row += 8;
        sb_row += 1;
    }
    let _ = (&mut y, &mut u, &mut v);
}

fn filter_ss00(
    info: &LfInfo,
    buf: &mut [u8],
    base: usize,
    stride: usize,
    mi_row: u32,
    mi_rows: u32,
    lfm: &LfMask,
) {
    let mut m16 = lfm.left_y[2];
    let mut m8 = lfm.left_y[1];
    let mut m4 = lfm.left_y[0];
    let mut m4i = lfm.int_4x4_y;
    let mut s = base;
    let mut r = 0u32;
    while r < 8 && mi_row + r < mi_rows {
        info.vert_row2(
            buf,
            s,
            stride,
            false,
            [m16 as u32, m8 as u32, m4 as u32, m4i as u32],
            &lfm.lfl_y,
            (r as usize) << 3,
        );
        s += 16 * stride;
        m16 >>= 16;
        m8 >>= 16;
        m4 >>= 16;
        m4i >>= 16;
        r += 2;
    }
    let mut m16 = lfm.above_y[2];
    let mut m8 = lfm.above_y[1];
    let mut m4 = lfm.above_y[0];
    let mut m4i = lfm.int_4x4_y;
    let mut s = base;
    let mut r = 0u32;
    while r < 8 && mi_row + r < mi_rows {
        let (a, b, c) = if mi_row + r == 0 {
            (0, 0, 0)
        } else {
            ((m16 & 0xff) as u32, (m8 & 0xff) as u32, (m4 & 0xff) as u32)
        };
        info.horiz(
            buf,
            s,
            stride,
            [a, b, c, (m4i & 0xff) as u32],
            &lfm.lfl_y,
            (r as usize) << 3,
        );
        s += 8 * stride;
        m16 >>= 8;
        m8 >>= 8;
        m4 >>= 8;
        m4i >>= 8;
        r += 1;
    }
}

fn filter_ss11(
    info: &LfInfo,
    buf: &mut [u8],
    base: usize,
    stride: usize,
    mi_row: u32,
    mi_rows: u32,
    lfm: &LfMask,
) {
    let mut lfl_uv = [0u8; 16];
    let mut m16 = lfm.left_uv[2];
    let mut m8 = lfm.left_uv[1];
    let mut m4 = lfm.left_uv[0];
    let mut m4i = lfm.int_4x4_uv;
    let mut s = base;
    let mut r = 0usize;
    while r < 8 && mi_row + (r as u32) < mi_rows {
        for c in 0..4 {
            lfl_uv[(r << 1) + c] = lfm.lfl_y[(r << 3) + (c << 1)];
            lfl_uv[((r + 2) << 1) + c] = lfm.lfl_y[((r + 2) << 3) + (c << 1)];
        }
        info.vert_row2(
            buf,
            s,
            stride,
            true,
            [m16 as u32, m8 as u32, m4 as u32, m4i as u32],
            &lfl_uv,
            r << 1,
        );
        s += 16 * stride;
        m16 >>= 8;
        m8 >>= 8;
        m4 >>= 8;
        m4i >>= 8;
        r += 4;
    }
    let mut m16 = lfm.above_uv[2];
    let mut m8 = lfm.above_uv[1];
    let mut m4 = lfm.above_uv[0];
    let mut m4i = lfm.int_4x4_uv;
    let mut s = base;
    let mut r = 0u32;
    while r < 8 && mi_row + r < mi_rows {
        let skip_border_4x4_r = mi_row + r == mi_rows - 1;
        let m4i_r = if skip_border_4x4_r {
            0
        } else {
            (m4i & 0xf) as u32
        };
        let (a, b, c) = if mi_row + r == 0 {
            (0, 0, 0)
        } else {
            ((m16 & 0xf) as u32, (m8 & 0xf) as u32, (m4 & 0xf) as u32)
        };
        info.horiz(buf, s, stride, [a, b, c, m4i_r], &lfl_uv, (r as usize) << 1);
        s += 8 * stride;
        m16 >>= 4;
        m8 >>= 4;
        m4 >>= 4;
        m4i >>= 4;
        r += 2;
    }
}
