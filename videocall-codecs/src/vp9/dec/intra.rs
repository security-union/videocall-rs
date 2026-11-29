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

//! Intra prediction: `build_intra_predictors` from libvpx
//! `vp9/common/vp9_reconintra.c` and the predictors of
//! `vpx_dsp/intrapred.c` (including the dedicated 4x4 directional ones).

use super::tables::*;

const NEED_LEFT: u8 = 1;
const NEED_ABOVE: u8 = 2;
const NEED_ABOVERIGHT: u8 = 4;

const EXTEND_MODES: [u8; 10] = [
    NEED_ABOVE | NEED_LEFT, // DC
    NEED_ABOVE,             // V
    NEED_LEFT,              // H
    NEED_ABOVERIGHT,        // D45
    NEED_LEFT | NEED_ABOVE, // D135
    NEED_LEFT | NEED_ABOVE, // D117
    NEED_LEFT | NEED_ABOVE, // D153
    NEED_LEFT,              // D207
    NEED_ABOVERIGHT,        // D63
    NEED_LEFT | NEED_ABOVE, // TM
];

/// Geometry of one intra transform block.
pub struct IntraEdge {
    /// Block position within the plane (pixels).
    pub x0: i32,
    pub y0: i32,
    /// Plane "frame" size used for edge clamping: the 8-aligned dimensions.
    pub frame_width: i32,
    pub frame_height: i32,
    pub mb_to_right_edge_neg: bool,
    pub mb_to_bottom_edge_neg: bool,
    pub have_top: bool,
    pub have_left: bool,
    pub have_right: bool,
}

#[inline(always)]
fn avg2(a: u8, b: u8) -> u8 {
    ((a as u16 + b as u16 + 1) >> 1) as u8
}
#[inline(always)]
fn avg3(a: u8, b: u8, c: u8) -> u8 {
    ((a as u16 + 2 * b as u16 + c as u16 + 2) >> 2) as u8
}

/// Predicts one `4 << tx_size` square block at `buf[off..]` (stride `stride`),
/// reading neighbours from the same buffer, exactly like libvpx.
pub fn predict(buf: &mut [u8], off: usize, stride: usize, mode: u8, tx_size: usize, e: &IntraEdge) {
    let bs = 4usize << tx_size;
    let mut left = [0u8; 32];
    // above[0] is the top-left pixel (libvpx above_row[-1]).
    let mut above = [0u8; 65];
    let em = EXTEND_MODES[mode as usize];

    if em & NEED_LEFT != 0 {
        if e.have_left {
            let n = if e.mb_to_bottom_edge_neg && e.y0 + bs as i32 > e.frame_height {
                (e.frame_height - e.y0).max(1) as usize
            } else {
                bs
            };
            for (i, l) in left.iter_mut().enumerate().take(bs) {
                let r = i.min(n - 1);
                *l = buf[off + r * stride - 1];
            }
        } else {
            left[..bs].fill(129);
        }
    }

    let need_ar = em & NEED_ABOVERIGHT != 0;
    if em & (NEED_ABOVE | NEED_ABOVERIGHT) != 0 {
        let len = if need_ar { 2 * bs } else { bs };
        if e.have_top {
            let ar = off - stride;
            let row = &mut above[1..1 + len];
            if e.mb_to_right_edge_neg {
                let fw = e.frame_width;
                let x0 = e.x0;
                if !need_ar {
                    if x0 + bs as i32 <= fw {
                        row.copy_from_slice(&buf[ar..ar + bs]);
                    } else if x0 <= fw {
                        let r = (fw - x0).max(1) as usize;
                        row[..r].copy_from_slice(&buf[ar..ar + r]);
                        let v = row[r - 1];
                        row[r..].fill(v);
                    }
                } else if x0 + 2 * bs as i32 <= fw {
                    if e.have_right && bs == 4 {
                        row.copy_from_slice(&buf[ar..ar + 2 * bs]);
                    } else {
                        row[..bs].copy_from_slice(&buf[ar..ar + bs]);
                        let v = row[bs - 1];
                        row[bs..].fill(v);
                    }
                } else if x0 + bs as i32 <= fw {
                    let r = (fw - x0) as usize;
                    if e.have_right && bs == 4 {
                        row[..r].copy_from_slice(&buf[ar..ar + r]);
                        let v = row[r - 1];
                        row[r..].fill(v);
                    } else {
                        row[..bs].copy_from_slice(&buf[ar..ar + bs]);
                        let v = row[bs - 1];
                        row[bs..].fill(v);
                    }
                } else if x0 <= fw {
                    let r = (fw - x0).max(1) as usize;
                    row[..r].copy_from_slice(&buf[ar..ar + r]);
                    let v = row[r - 1];
                    row[r..].fill(v);
                }
            } else if need_ar && !(bs == 4 && e.have_right) {
                row[..bs].copy_from_slice(&buf[ar..ar + bs]);
                let v = row[bs - 1];
                row[bs..].fill(v);
            } else {
                row.copy_from_slice(&buf[ar..ar + len]);
            }
            above[0] = if e.have_left { buf[ar - 1] } else { 129 };
        } else {
            above[..1 + len].fill(127);
        }
    }

    let a = &above;
    let l = &left;
    let px = |r: usize, c: usize| off + r * stride + c;
    match mode {
        DC_PRED => {
            let v = match (e.have_left, e.have_top) {
                (false, false) => 128u32,
                (false, true) => {
                    let s: u32 = a[1..1 + bs].iter().map(|&x| x as u32).sum();
                    (s + (bs as u32 >> 1)) / bs as u32
                }
                (true, false) => {
                    let s: u32 = l[..bs].iter().map(|&x| x as u32).sum();
                    (s + (bs as u32 >> 1)) / bs as u32
                }
                (true, true) => {
                    let s: u32 = a[1..1 + bs].iter().chain(&l[..bs]).map(|&x| x as u32).sum();
                    (s + bs as u32) / (2 * bs as u32)
                }
            } as u8;
            for r in 0..bs {
                buf[px(r, 0)..px(r, bs)].fill(v);
            }
        }
        V_PRED => {
            for r in 0..bs {
                buf[px(r, 0)..px(r, bs)].copy_from_slice(&a[1..1 + bs]);
            }
        }
        H_PRED => {
            for r in 0..bs {
                buf[px(r, 0)..px(r, bs)].fill(l[r]);
            }
        }
        TM_PRED => {
            let tl = a[0] as i32;
            for r in 0..bs {
                let lr = l[r] as i32 - tl;
                let row = &mut buf[px(r, 0)..px(r, bs)];
                for (c, d) in row.iter_mut().enumerate() {
                    *d = (lr + a[1 + c] as i32).clamp(0, 255) as u8;
                }
            }
        }
        _ if bs == 4 => predict_4x4(buf, off, stride, mode, a, l),
        D207_PRED => {
            let mut d = [[0u8; 32]; 32];
            for r in 0..bs - 1 {
                d[r][0] = avg2(l[r], l[r + 1]);
            }
            d[bs - 1][0] = l[bs - 1];
            for r in 0..bs - 2 {
                d[r][1] = avg3(l[r], l[r + 1], l[r + 2]);
            }
            d[bs - 2][1] = avg3(l[bs - 2], l[bs - 1], l[bs - 1]);
            d[bs - 1][1] = l[bs - 1];
            for c in 0..bs - 2 {
                d[bs - 1][2 + c] = l[bs - 1];
            }
            for r in (0..bs - 1).rev() {
                for c in 0..bs - 2 {
                    d[r][2 + c] = d[r + 1][c];
                }
            }
            for r in 0..bs {
                buf[px(r, 0)..px(r, bs)].copy_from_slice(&d[r][..bs]);
            }
        }
        D63_PRED => {
            let mut d = [[0u8; 32]; 32];
            for c in 0..bs {
                d[0][c] = avg2(a[1 + c], a[2 + c]);
                d[1][c] = avg3(a[1 + c], a[2 + c], a[3 + c]);
            }
            let mut size = bs - 2;
            let mut r = 2;
            while r < bs {
                for c in 0..bs {
                    d[r][c] = if c < size { d[0][(r >> 1) + c] } else { a[bs] };
                    d[r + 1][c] = if c < size { d[1][(r >> 1) + c] } else { a[bs] };
                }
                r += 2;
                size -= 1;
            }
            for r in 0..bs {
                buf[px(r, 0)..px(r, bs)].copy_from_slice(&d[r][..bs]);
            }
        }
        D45_PRED => {
            let above_right = a[bs];
            let mut row0 = [0u8; 32];
            for x in 0..bs - 1 {
                row0[x] = avg3(a[1 + x], a[2 + x], a[3 + x]);
            }
            row0[bs - 1] = above_right;
            buf[px(0, 0)..px(0, bs)].copy_from_slice(&row0[..bs]);
            for x in 1..bs {
                let size = bs - 1 - x;
                let row = &mut buf[px(x, 0)..px(x, bs)];
                row[..size].copy_from_slice(&row0[x..x + size]);
                row[size..].fill(above_right);
            }
        }
        D117_PRED => {
            let mut d = [[0u8; 32]; 32];
            for c in 0..bs {
                d[0][c] = avg2(a[c], a[1 + c]);
            }
            d[1][0] = avg3(l[0], a[0], a[1]);
            for c in 1..bs {
                d[1][c] = avg3(a[c - 1], a[c], a[1 + c]);
            }
            d[2][0] = avg3(a[0], l[0], l[1]);
            for r in 3..bs {
                d[r][0] = avg3(l[r - 3], l[r - 2], l[r - 1]);
            }
            for r in 2..bs {
                for c in 1..bs {
                    d[r][c] = d[r - 2][c - 1];
                }
            }
            for r in 0..bs {
                buf[px(r, 0)..px(r, bs)].copy_from_slice(&d[r][..bs]);
            }
        }
        D135_PRED => {
            let mut border = [0u8; 64];
            for i in 0..bs - 2 {
                border[i] = avg3(l[bs - 3 - i], l[bs - 2 - i], l[bs - 1 - i]);
            }
            border[bs - 2] = avg3(a[0], l[0], l[1]);
            border[bs - 1] = avg3(l[0], a[0], a[1]);
            border[bs] = avg3(a[0], a[1], a[2]);
            for i in 0..bs - 2 {
                border[bs + 1 + i] = avg3(a[1 + i], a[2 + i], a[3 + i]);
            }
            for i in 0..bs {
                buf[px(i, 0)..px(i, bs)].copy_from_slice(&border[bs - 1 - i..2 * bs - 1 - i]);
            }
        }
        D153_PRED => {
            let mut d = [[0u8; 32]; 32];
            d[0][0] = avg2(a[0], l[0]);
            for r in 1..bs {
                d[r][0] = avg2(l[r - 1], l[r]);
            }
            d[0][1] = avg3(l[0], a[0], a[1]);
            d[1][1] = avg3(a[0], l[0], l[1]);
            for r in 2..bs {
                d[r][1] = avg3(l[r - 2], l[r - 1], l[r]);
            }
            for c in 0..bs - 2 {
                d[0][2 + c] = avg3(a[c], a[1 + c], a[2 + c]);
            }
            for r in 1..bs {
                for c in 0..bs - 2 {
                    d[r][2 + c] = d[r - 1][c];
                }
            }
            for r in 0..bs {
                buf[px(r, 0)..px(r, bs)].copy_from_slice(&d[r][..bs]);
            }
        }
        _ => {}
    }
}

/// The dedicated 4x4 directional predictors (`vpx_d*_predictor_4x4_c`).
fn predict_4x4(buf: &mut [u8], off: usize, stride: usize, mode: u8, a: &[u8; 65], l: &[u8; 32]) {
    let mut d = [[0u8; 4]; 4]; // d[y][x] == DST(x, y)
    let x_ = a[0];
    let (aa, b, c, dd, e, f, g, h) = (a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8]);
    let (i, j, k, ll) = (l[0], l[1], l[2], l[3]);
    match mode {
        D207_PRED => {
            d[0][0] = avg2(i, j);
            d[0][2] = avg2(j, k);
            d[1][0] = d[0][2];
            d[1][2] = avg2(k, ll);
            d[2][0] = d[1][2];
            d[0][1] = avg3(i, j, k);
            d[0][3] = avg3(j, k, ll);
            d[1][1] = d[0][3];
            d[1][3] = avg3(k, ll, ll);
            d[2][1] = d[1][3];
            d[2][3] = ll;
            d[2][2] = ll;
            d[3] = [ll; 4];
        }
        D63_PRED => {
            d[0][0] = avg2(aa, b);
            d[0][1] = avg2(b, c);
            d[2][0] = d[0][1];
            d[0][2] = avg2(c, dd);
            d[2][1] = d[0][2];
            d[0][3] = avg2(dd, e);
            d[2][2] = d[0][3];
            d[2][3] = avg2(e, f);
            d[1][0] = avg3(aa, b, c);
            d[1][1] = avg3(b, c, dd);
            d[3][0] = d[1][1];
            d[1][2] = avg3(c, dd, e);
            d[3][1] = d[1][2];
            d[1][3] = avg3(dd, e, f);
            d[3][2] = d[1][3];
            d[3][3] = avg3(e, f, g);
        }
        D45_PRED => {
            let v = [
                avg3(aa, b, c),
                avg3(b, c, dd),
                avg3(c, dd, e),
                avg3(dd, e, f),
                avg3(e, f, g),
                avg3(f, g, h),
                h,
            ];
            for (y, row) in d.iter_mut().enumerate() {
                for (x, p) in row.iter_mut().enumerate() {
                    *p = v[x + y];
                }
            }
        }
        D117_PRED => {
            d[0][0] = avg2(x_, aa);
            d[2][1] = d[0][0];
            d[0][1] = avg2(aa, b);
            d[2][2] = d[0][1];
            d[0][2] = avg2(b, c);
            d[2][3] = d[0][2];
            d[0][3] = avg2(c, dd);
            d[3][0] = avg3(k, j, i);
            d[2][0] = avg3(j, i, x_);
            d[1][0] = avg3(i, x_, aa);
            d[3][1] = d[1][0];
            d[1][1] = avg3(x_, aa, b);
            d[3][2] = d[1][1];
            d[1][2] = avg3(aa, b, c);
            d[3][3] = d[1][2];
            d[1][3] = avg3(b, c, dd);
        }
        D135_PRED => {
            // DST(x, y) depends on x - y.
            let v = [
                avg3(j, k, ll),  // x - y = -3
                avg3(i, j, k),   // -2
                avg3(x_, i, j),  // -1
                avg3(aa, x_, i), // 0
                avg3(b, aa, x_), // 1
                avg3(c, b, aa),  // 2
                avg3(dd, c, b),  // 3
            ];
            for (y, row) in d.iter_mut().enumerate() {
                for (x, p) in row.iter_mut().enumerate() {
                    *p = v[3 + x - y];
                }
            }
        }
        D153_PRED => {
            d[0][0] = avg2(i, x_);
            d[1][2] = d[0][0];
            d[1][0] = avg2(j, i);
            d[2][2] = d[1][0];
            d[2][0] = avg2(k, j);
            d[3][2] = d[2][0];
            d[3][0] = avg2(ll, k);
            d[0][3] = avg3(aa, b, c);
            d[0][2] = avg3(x_, aa, b);
            d[0][1] = avg3(i, x_, aa);
            d[1][3] = d[0][1];
            d[1][1] = avg3(j, i, x_);
            d[2][3] = d[1][1];
            d[2][1] = avg3(k, j, i);
            d[3][3] = d[2][1];
            d[3][1] = avg3(ll, k, j);
        }
        _ => {}
    }
    for (y, row) in d.iter().enumerate() {
        buf[off + y * stride..off + y * stride + 4].copy_from_slice(row);
    }
}
