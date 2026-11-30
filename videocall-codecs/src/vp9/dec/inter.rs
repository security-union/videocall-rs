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

//! Motion-compensated prediction: `dec_build_inter_predictors` and
//! `build_mc_border` from libvpx `vp9/decoder/vp9_decodeframe.c`, the scale
//! factors of `vp9/common/vp9_scale.c`, and the convolutions of
//! `vpx_dsp/vpx_convolve.c`.

use super::tables::FILTER_KERNELS;

/// `REF_SCALE_SHIFT`.
const REF_SCALE_SHIFT: u32 = 14;
const REF_NO_SCALE: i32 = 1 << REF_SCALE_SHIFT;

/// `struct scale_factors` for one reference.
#[derive(Clone, Copy, Debug)]
pub struct Scale {
    /// `None` when the reference has invalid dimensions (`REF_INVALID_SCALE`).
    fp: Option<(i32, i32)>,
    pub x_step_q4: i32,
    pub y_step_q4: i32,
}

impl Scale {
    /// `vp9_setup_scale_factors_for_frame`.
    pub fn new(other_w: u32, other_h: u32, this_w: u32, this_h: u32) -> Self {
        if !super::header::valid_ref_frame_size(other_w, other_h, this_w, this_h) {
            return Self {
                fp: None,
                x_step_q4: 16,
                y_step_q4: 16,
            };
        }
        let xfp = ((other_w as i64) << REF_SCALE_SHIFT) / this_w as i64;
        let yfp = ((other_h as i64) << REF_SCALE_SHIFT) / this_h as i64;
        let mut s = Self {
            fp: Some((xfp as i32, yfp as i32)),
            x_step_q4: 16,
            y_step_q4: 16,
        };
        s.x_step_q4 = s.sx(16);
        s.y_step_q4 = s.sy(16);
        s
    }

    /// `vp9_is_valid_scale`.
    pub fn is_valid(&self) -> bool {
        self.fp.is_some()
    }

    /// `vp9_is_scaled`.
    pub fn is_scaled(&self) -> bool {
        matches!(self.fp, Some((x, y)) if x != REF_NO_SCALE || y != REF_NO_SCALE)
    }

    #[inline]
    fn sx(&self, v: i32) -> i32 {
        let fp = self.fp.map_or(REF_NO_SCALE, |f| f.0);
        ((v as i64 * fp as i64) >> REF_SCALE_SHIFT) as i32
    }

    #[inline]
    fn sy(&self, v: i32) -> i32 {
        let fp = self.fp.map_or(REF_NO_SCALE, |f| f.1);
        ((v as i64 * fp as i64) >> REF_SCALE_SHIFT) as i32
    }
}

/// libvpx `clamp()`: `v < lo ? lo : (v > hi ? hi : v)`, total even when
/// `lo > hi`.
#[inline]
pub fn clamp_c(v: i32, lo: i32, hi: i32) -> i32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// A read-only reference plane.
pub struct RefPlane<'a> {
    pub data: &'a [u8],
    pub origin: usize,
    pub stride: usize,
    pub crop_w: i32,
    pub crop_h: i32,
}

/// Block geometry for one prediction call.
pub struct McBlock {
    /// Plane subsampling (0 or 1).
    pub ss_x: u32,
    pub ss_y: u32,
    /// Full block size in plane pixels (`bw`, `bh` in libvpx).
    pub bw: i32,
    pub bh: i32,
    /// Offset of this sub-block inside the block.
    pub x: i32,
    pub y: i32,
    pub w: usize,
    pub h: usize,
    /// Luma pixel position of the block (`mi_x`, `mi_y`).
    pub mi_x: i32,
    pub mi_y: i32,
    /// `xd->mb_to_*_edge` (1/8 pel).
    pub mb_to_left_edge: i32,
    pub mb_to_right_edge: i32,
    pub mb_to_top_edge: i32,
    pub mb_to_bottom_edge: i32,
}

/// Scratch space for border emulation and the 2-D intermediate.
pub struct McScratch {
    border: Vec<u8>,
    temp: Vec<u8>,
}

impl Default for McScratch {
    fn default() -> Self {
        Self {
            border: vec![0; 160 * 160],
            temp: vec![0; 64 * 136],
        }
    }
}

/// `dec_build_inter_predictors`: predicts `blk` from `rf` into
/// `dst[dst_off..]`. `avg` selects the compound (second reference) variant.
#[allow(clippy::too_many_arguments)]
pub fn build_inter_predictor(
    dst: &mut [u8],
    dst_off: usize,
    dst_stride: usize,
    rf: &RefPlane,
    blk: &McBlock,
    mv_row: i32,
    mv_col: i32,
    filter: u8,
    sf: &Scale,
    avg: bool,
    scratch: &mut McScratch,
) {
    let kernel = &FILTER_KERNELS[(filter as usize).min(3)];
    let dst_off = dst_off + blk.y as usize * dst_stride + blk.x as usize;
    let scaled = sf.is_scaled();
    let (mut x0, mut y0, mut x0_16, mut y0_16, smv_row, smv_col, xs, ys);
    if scaled {
        // clamp_mv_to_umv_border_sb
        let spel_left = (4 + blk.bw) << 4;
        let spel_right = spel_left - 16;
        let spel_top = (4 + blk.bh) << 4;
        let spel_bottom = spel_top - 16;
        let mut r = (mv_row * (1 << (1 - blk.ss_y))) as i16 as i32;
        let mut c = (mv_col * (1 << (1 - blk.ss_x))) as i16 as i32;
        let cl = blk.mb_to_left_edge * (1 << (1 - blk.ss_x)) - spel_left;
        let cr = blk.mb_to_right_edge * (1 << (1 - blk.ss_x)) + spel_right;
        let ct = blk.mb_to_top_edge * (1 << (1 - blk.ss_y)) - spel_top;
        let cb = blk.mb_to_bottom_edge * (1 << (1 - blk.ss_y)) + spel_bottom;
        c = clamp_c(c, cl, cr);
        r = clamp_c(r, ct, cb);
        let x_start = -blk.mb_to_left_edge >> (3 + blk.ss_x);
        let y_start = -blk.mb_to_top_edge >> (3 + blk.ss_y);
        x0_16 = sf.sx((x_start + blk.x) << 4);
        y0_16 = sf.sy((y_start + blk.y) << 4);
        x0 = sf.sx(x_start + blk.x);
        y0 = sf.sy(y_start + blk.y);
        // vp9_scale_mv
        let x_off_q4 = sf.sx((blk.mi_x + blk.x) << 4) & 15;
        let y_off_q4 = sf.sy((blk.mi_y + blk.y) << 4) & 15;
        smv_row = sf.sy(r) + y_off_q4;
        smv_col = sf.sx(c) + x_off_q4;
        xs = sf.x_step_q4;
        ys = sf.y_step_q4;
    } else {
        x0 = (-blk.mb_to_left_edge >> (3 + blk.ss_x)) + blk.x;
        y0 = (-blk.mb_to_top_edge >> (3 + blk.ss_y)) + blk.y;
        x0_16 = x0 << 4;
        y0_16 = y0 << 4;
        smv_row = mv_row * (1 << (1 - blk.ss_y));
        smv_col = mv_col * (1 << (1 - blk.ss_x));
        xs = 16;
        ys = 16;
    }
    let subpel_x = smv_col & 15;
    let subpel_y = smv_row & 15;
    x0 += smv_col >> 4;
    y0 += smv_row >> 4;
    x0_16 += smv_col;
    y0_16 += smv_row;

    let (w, h) = (blk.w as i32, blk.h as i32);
    let fw = rf.crop_w;
    let fh = rf.crop_h;
    // The reference box the filter reads, as libvpx computes it.
    let mut bx0 = x0;
    let mut by0 = y0;
    let mut bx1 = ((x0_16 + (w - 1) * xs) >> 4) + 1;
    let mut by1 = ((y0_16 + (h - 1) * ys) >> 4) + 1;
    let x_pad = subpel_x != 0 || sf.x_step_q4 != 16;
    let y_pad = subpel_y != 0 || sf.y_step_q4 != 16;
    if x_pad {
        bx0 -= 3;
        bx1 += 4;
    }
    if y_pad {
        by0 -= 3;
        by1 += 4;
    }
    // libvpx reads the frame buffer directly when the box is inside the
    // frame (or when there is no motion on an 8-aligned frame, where any
    // sample outside the crop lands outside the visible picture). We
    // emulate whenever the box leaves the crop; inside the crop the result is
    // identical and outside it is never displayed or referenced.
    let inside = bx0 >= 0 && bx1 < fw && by0 >= 0 && by1 < fh;
    let pred = Pred {
        kernel,
        subpel_x,
        subpel_y,
        xs,
        ys,
        w: blk.w,
        h: blk.h,
        avg,
        scaled_xy: (sf.x_step_q4 != 16, sf.y_step_q4 != 16),
    };
    let McScratch { border, temp } = scratch;
    if inside {
        let src = rf.origin as isize + y0 as isize * rf.stride as isize + x0 as isize;
        pred.run(
            rf.data,
            src as usize,
            rf.stride,
            dst,
            dst_off,
            dst_stride,
            temp,
        );
    } else {
        let b_w = (bx1 - bx0 + 1).clamp(1, 160) as usize;
        let b_h = (by1 - by0 + 1).clamp(1, 160) as usize;
        build_mc_border(rf, border, b_w, bx0, by0, b_w, b_h);
        let off = if y_pad { 3 * b_w } else { 0 } + if x_pad { 3 } else { 0 };
        pred.run(border, off, b_w, dst, dst_off, dst_stride, temp);
    }
}

/// `build_mc_border`: copies a `b_w` x `b_h` box at (`x`, `y`) of the
/// reference into `dst`, replicating the crop edges.
fn build_mc_border(
    rf: &RefPlane,
    dst: &mut [u8],
    dst_stride: usize,
    x: i32,
    y: i32,
    b_w: usize,
    b_h: usize,
) {
    let w = rf.crop_w;
    let h = rf.crop_h;
    for row in 0..b_h {
        let yy = (y + row as i32).clamp(0, h - 1);
        let src_row = rf.origin + yy as usize * rf.stride;
        let d = &mut dst[row * dst_stride..row * dst_stride + b_w];
        let b_w_i = b_w as i32;
        let left = (-x).clamp(0, b_w_i);
        let right = (x + b_w_i - w).clamp(0, b_w_i);
        let copy = (b_w_i - left - right).max(0);
        let (left, copy) = (left as usize, copy as usize);
        if left > 0 {
            d[..left].fill(rf.data[src_row]);
        }
        if copy > 0 {
            let s = src_row + (x + left as i32) as usize;
            d[left..left + copy].copy_from_slice(&rf.data[s..s + copy]);
        }
        if left + copy < b_w {
            d[left + copy..].fill(rf.data[src_row + (w - 1) as usize]);
        }
    }
}

struct Pred<'k> {
    kernel: &'k [[i16; 8]; 16],
    subpel_x: i32,
    subpel_y: i32,
    xs: i32,
    ys: i32,
    w: usize,
    h: usize,
    avg: bool,
    scaled_xy: (bool, bool),
}

#[inline(always)]
fn clip_round(sum: i32) -> u8 {
    ((sum + 64) >> 7).clamp(0, 255) as u8
}

#[inline(always)]
fn store(d: &mut u8, v: u8, avg: bool) {
    *d = if avg {
        ((*d as u16 + v as u16 + 1) >> 1) as u8
    } else {
        v
    };
}

impl Pred<'_> {
    /// `sf->predict[subpel_x != 0][subpel_y != 0][avg]`.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        src: &[u8],
        s_off: usize,
        s_stride: usize,
        dst: &mut [u8],
        d_off: usize,
        d_stride: usize,
        temp: &mut [u8],
    ) {
        let sx = self.subpel_x != 0;
        let sy = self.subpel_y != 0;
        enum K {
            Copy,
            Horiz,
            Vert,
            TwoD,
        }
        let k = match self.scaled_xy {
            (false, false) => match (sx, sy) {
                (false, false) => K::Copy,
                (true, false) => K::Horiz,
                (false, true) => K::Vert,
                (true, true) => K::TwoD,
            },
            (false, true) => match (sx, sy) {
                (false, _) => K::Vert,
                (true, _) => K::TwoD,
            },
            (true, false) => match (sx, sy) {
                (_, false) => K::Horiz,
                (_, true) => K::TwoD,
            },
            (true, true) => K::TwoD,
        };
        match k {
            K::Copy => {
                for r in 0..self.h {
                    let s = &src[s_off + r * s_stride..s_off + r * s_stride + self.w];
                    let d = &mut dst[d_off + r * d_stride..d_off + r * d_stride + self.w];
                    if self.avg {
                        for (dd, &ss) in d.iter_mut().zip(s) {
                            store(dd, ss, true);
                        }
                    } else {
                        d.copy_from_slice(s);
                    }
                }
            }
            K::Horiz => self.horiz(src, s_off, s_stride, dst, d_off, d_stride, self.h, self.avg),
            K::Vert => self.vert(src, s_off, s_stride, dst, d_off, d_stride, self.avg),
            K::TwoD => {
                // vpx_convolve8_c: horizontal into a 64-wide temp, then vertical.
                let ih = ((((self.h as i32 - 1) * self.ys + self.subpel_y) >> 4) + 8) as usize;
                let ih = ih.min(136);
                let start = s_off - 3 * s_stride;
                self.horiz(src, start, s_stride, temp, 0, 64, ih, false);
                // Vertical pass reads from temp row 3.
                self.vert_from(temp, 3 * 64, 64, dst, d_off, d_stride, self.avg);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn horiz(
        &self,
        src: &[u8],
        s_off: usize,
        s_stride: usize,
        dst: &mut [u8],
        d_off: usize,
        d_stride: usize,
        h: usize,
        avg: bool,
    ) {
        let base = s_off - 3;
        let w = self.w;
        if self.xs == 16 {
            // convolve_horiz with a fixed phase, specialised by width so the
            // loops have constant bounds.
            let fk = &self.kernel[(self.subpel_x & 15) as usize];
            let rows = (base, s_stride, d_off, d_stride, h);
            match w {
                4 => horiz_w::<4>(src, dst, rows, fk, avg),
                8 => horiz_w::<8>(src, dst, rows, fk, avg),
                16 => horiz_w::<16>(src, dst, rows, fk, avg),
                32 => horiz_w::<32>(src, dst, rows, fk, avg),
                64 => horiz_w::<64>(src, dst, rows, fk, avg),
                // Prediction blocks are 4, 8, 16, 32 or 64 wide.
                _ => {}
            }
        } else {
            for r in 0..h {
                let row = base + r * s_stride;
                let drow = d_off + r * d_stride;
                let mut x_q4 = self.subpel_x;
                for x in 0..w {
                    let p = row + (x_q4 >> 4) as usize;
                    let f = &self.kernel[(x_q4 & 15) as usize];
                    let s = &src[p..p + 8];
                    let mut sum = 0i32;
                    for k in 0..8 {
                        sum += s[k] as i32 * f[k] as i32;
                    }
                    store(&mut dst[drow + x], clip_round(sum), avg);
                    x_q4 += self.xs;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn vert(
        &self,
        src: &[u8],
        s_off: usize,
        s_stride: usize,
        dst: &mut [u8],
        d_off: usize,
        d_stride: usize,
        avg: bool,
    ) {
        self.vert_from(src, s_off, s_stride, dst, d_off, d_stride, avg)
    }

    /// `convolve_vert` starting at `s_off` (the row the block starts at).
    #[allow(clippy::too_many_arguments)]
    fn vert_from(
        &self,
        src: &[u8],
        s_off: usize,
        s_stride: usize,
        dst: &mut [u8],
        d_off: usize,
        d_stride: usize,
        avg: bool,
    ) {
        let base = s_off - 3 * s_stride;
        let rows = (base, s_stride, d_off, d_stride, self.h);
        let phase = (self.subpel_y, self.ys);
        match self.w {
            4 => vert_w::<4>(src, dst, rows, self.kernel, phase, avg),
            8 => vert_w::<8>(src, dst, rows, self.kernel, phase, avg),
            16 => vert_w::<16>(src, dst, rows, self.kernel, phase, avg),
            32 => vert_w::<32>(src, dst, rows, self.kernel, phase, avg),
            64 => vert_w::<64>(src, dst, rows, self.kernel, phase, avg),
            // Prediction blocks are 4, 8, 16, 32 or 64 wide.
            _ => {}
        }
    }
}

/// `(source offset, source stride, destination offset, destination stride,
/// rows)` of one convolution pass.
type Rows = (usize, usize, usize, usize, usize);

/// `convolve_horiz` (unscaled) for blocks `W` pixels wide.
#[inline(always)]
fn horiz_w<const W: usize>(src: &[u8], dst: &mut [u8], rows: Rows, f: &[i16; 8], avg: bool) {
    let (base, s_stride, d_off, d_stride, h) = rows;
    for r in 0..h {
        let acc = filter_row::<W>(src, base + r * s_stride, 1, f);
        let drow = d_off + r * d_stride;
        write_row(&mut dst[drow..drow + W], &acc, avg);
    }
}

/// `convolve_vert` for blocks `W` pixels wide; `phase` is (y0_q4, y_step_q4).
#[inline(always)]
fn vert_w<const W: usize>(
    src: &[u8],
    dst: &mut [u8],
    rows: Rows,
    kernel: &[[i16; 8]; 16],
    phase: (i32, i32),
    avg: bool,
) {
    let (base, s_stride, d_off, d_stride, h) = rows;
    let (mut y_q4, ys) = phase;
    for r in 0..h {
        let f = &kernel[(y_q4 & 15) as usize];
        let srow = base + (y_q4 >> 4) as usize * s_stride;
        let acc = filter_row::<W>(src, srow, s_stride, f);
        let drow = d_off + r * d_stride;
        write_row(&mut dst[drow..drow + W], &acc, avg);
        y_q4 += ys;
    }
}

/// One output row of an 8-tap filter: tap `k` of output `x` is
/// `src[first + k * step + x]`. Returns the sums plus the rounding offset.
#[inline(always)]
fn filter_row<const W: usize>(src: &[u8], first: usize, step: usize, f: &[i16; 8]) -> [i32; W] {
    let mut acc = [0i32; W];
    let tap0 = &src[first..first + W];
    let f0 = f[0] as i32;
    for x in 0..W {
        acc[x] = 64 + tap0[x] as i32 * f0;
    }
    for (k, &fk) in f.iter().enumerate().skip(1) {
        let o = first + k * step;
        let tap = &src[o..o + W];
        let fk = fk as i32;
        for x in 0..W {
            acc[x] += tap[x] as i32 * fk;
        }
    }
    acc
}

/// Rounds 7-bit filter sums (already offset by 64) to pixels, averaging
/// with `dst` for the second prediction of a compound block.
#[inline(always)]
fn write_row(dst: &mut [u8], acc: &[i32], avg: bool) {
    if avg {
        for (d, &a) in dst.iter_mut().zip(acc) {
            let v = (a >> 7).clamp(0, 255) as u16;
            *d = ((*d as u16 + v + 1) >> 1) as u8;
        }
    } else {
        for (d, &a) in dst.iter_mut().zip(acc) {
            *d = (a >> 7).clamp(0, 255) as u8;
        }
    }
}
