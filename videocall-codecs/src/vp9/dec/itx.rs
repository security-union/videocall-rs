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

//! VP9 inverse transforms for the decoder: DCT 4/8/16/32, ADST 4/8/16 and the
//! lossless Walsh-Hadamard, ported line for line from libvpx
//! `vpx_dsp/inv_txfm.c` and the `vp9/common/vp9_idct.c` dispatch.
//!
//! Coefficients are `i32` (libvpx `tran_low_t` in a high-bitdepth build, which
//! is how the oracle library is built). The DCT kernels keep libvpx's `int16_t`
//! intermediate arrays, so out-of-range (non-conformant) input truncates the
//! same way. All arithmetic is done in `i64` or with explicit truncating casts:
//! hostile coefficients can never overflow or panic, they only produce
//! garbage pixels, which is all a non-conformant stream is owed.

#![allow(clippy::too_many_lines)]

/// `TX_TYPE` from `vp9_enums.h`.
pub const DCT_DCT: usize = 0;
pub const ADST_DCT: usize = 1;
pub const DCT_ADST: usize = 2;

const C1: i64 = 16364;
const C2: i64 = 16305;
const C3: i64 = 16207;
const C4: i64 = 16069;
const C5: i64 = 15893;
const C6: i64 = 15679;
const C7: i64 = 15426;
const C8: i64 = 15137;
const C9: i64 = 14811;
const C10: i64 = 14449;
const C11: i64 = 14053;
const C12: i64 = 13623;
const C13: i64 = 13160;
const C14: i64 = 12665;
const C15: i64 = 12140;
const C16: i64 = 11585;
const C17: i64 = 11003;
const C18: i64 = 10394;
const C19: i64 = 9760;
const C20: i64 = 9102;
const C21: i64 = 8423;
const C22: i64 = 7723;
const C23: i64 = 7005;
const C24: i64 = 6270;
const C25: i64 = 5520;
const C26: i64 = 4756;
const C27: i64 = 3981;
const C28: i64 = 3196;
const C29: i64 = 2404;
const C30: i64 = 1606;
const C31: i64 = 804;

const SINPI_1_9: i64 = 5283;
const SINPI_2_9: i64 = 9929;
const SINPI_3_9: i64 = 13377;
const SINPI_4_9: i64 = 15212;

const UNIT_QUANT_SHIFT: i32 = 2;

/// `dct_const_round_shift`: `ROUND_POWER_OF_TWO(x, 14)`.
#[inline(always)]
fn rs(x: i64) -> i64 {
    (x + (1 << 13)) >> 14
}

/// `WRAPLOW`: the `(int32_t)` cast.
#[inline(always)]
fn wl(x: i64) -> i32 {
    x as i32
}

/// `WRAPLOW` stored into an `int16_t` step array.
#[inline(always)]
fn w16(x: i64) -> i16 {
    x as i32 as i16
}

/// `clip_pixel_add(dest, trans)`.
#[inline(always)]
fn clip_add(dest: u8, trans: i64) -> u8 {
    let t = wl(trans) as i64;
    (dest as i64 + t).clamp(0, 255) as u8
}

/// `ROUND_POWER_OF_TWO(v, n)` on an `int32` value.
#[inline(always)]
fn rpot(v: i32, n: u32) -> i64 {
    (v as i64 + (1i64 << (n - 1))) >> n
}

// --- 1-D kernels -------------------------------------------------------------

fn idct4(input: &[i32], output: &mut [i32]) {
    let i0 = input[0] as i16 as i64;
    let i1 = input[1] as i16 as i64;
    let i2 = input[2] as i16 as i64;
    let i3 = input[3] as i16 as i64;
    let s0 = w16(rs((i0 + i2) * C16)) as i64;
    let s1 = w16(rs((i0 - i2) * C16)) as i64;
    let s2 = w16(rs(i1 * C24 - i3 * C8)) as i64;
    let s3 = w16(rs(i1 * C8 + i3 * C24)) as i64;
    output[0] = wl(s0 + s3);
    output[1] = wl(s1 + s2);
    output[2] = wl(s1 - s2);
    output[3] = wl(s0 - s3);
}

fn iadst4(input: &[i32], output: &mut [i32]) {
    let x0 = input[0] as i64;
    let x1 = input[1] as i64;
    let x2 = input[2] as i64;
    let x3 = input[3] as i64;
    if x0 | x1 | x2 | x3 == 0 {
        output[..4].fill(0);
        return;
    }
    // libvpx computes these products in 32-bit `int`; conformant input keeps
    // them in range, so the 64-bit form is identical where it matters.
    let mut s0 = SINPI_1_9 * x0;
    let mut s1 = SINPI_2_9 * x0;
    let mut s2 = SINPI_3_9 * x1;
    let mut s3 = SINPI_4_9 * x2;
    let s4 = SINPI_1_9 * x2;
    let s5 = SINPI_2_9 * x3;
    let s6 = SINPI_4_9 * x3;
    let s7 = wl(x0 - x2 + x3) as i64;

    s0 = s0 + s3 + s5;
    s1 = s1 - s4 - s6;
    s3 = s2;
    s2 = SINPI_3_9 * s7;

    output[0] = wl(rs(s0 + s3));
    output[1] = wl(rs(s1 + s3));
    output[2] = wl(rs(s2));
    output[3] = wl(rs(s0 + s1 - s3));
}

fn idct8(input: &[i32], output: &mut [i32]) {
    let inp = |i: usize| input[i] as i16 as i64;
    let mut step1 = [0i16; 8];
    let mut step2 = [0i16; 8];
    step1[0] = input[0] as i16;
    step1[2] = input[4] as i16;
    step1[1] = input[2] as i16;
    step1[3] = input[6] as i16;
    step1[4] = w16(rs(inp(1) * C28 - inp(7) * C4));
    step1[7] = w16(rs(inp(1) * C4 + inp(7) * C28));
    step1[5] = w16(rs(inp(5) * C12 - inp(3) * C20));
    step1[6] = w16(rs(inp(5) * C20 + inp(3) * C12));

    let s1 = |i: usize, s: &[i16; 8]| s[i] as i64;
    step2[0] = w16(rs((s1(0, &step1) + s1(2, &step1)) * C16));
    step2[1] = w16(rs((s1(0, &step1) - s1(2, &step1)) * C16));
    step2[2] = w16(rs(s1(1, &step1) * C24 - s1(3, &step1) * C8));
    step2[3] = w16(rs(s1(1, &step1) * C8 + s1(3, &step1) * C24));
    step2[4] = w16(s1(4, &step1) + s1(5, &step1));
    step2[5] = w16(s1(4, &step1) - s1(5, &step1));
    step2[6] = w16(-s1(6, &step1) + s1(7, &step1));
    step2[7] = w16(s1(6, &step1) + s1(7, &step1));

    step1[0] = w16(s1(0, &step2) + s1(3, &step2));
    step1[1] = w16(s1(1, &step2) + s1(2, &step2));
    step1[2] = w16(s1(1, &step2) - s1(2, &step2));
    step1[3] = w16(s1(0, &step2) - s1(3, &step2));
    step1[4] = step2[4];
    step1[5] = w16(rs((s1(6, &step2) - s1(5, &step2)) * C16));
    step1[6] = w16(rs((s1(5, &step2) + s1(6, &step2)) * C16));
    step1[7] = step2[7];

    output[0] = wl(s1(0, &step1) + s1(7, &step1));
    output[1] = wl(s1(1, &step1) + s1(6, &step1));
    output[2] = wl(s1(2, &step1) + s1(5, &step1));
    output[3] = wl(s1(3, &step1) + s1(4, &step1));
    output[4] = wl(s1(3, &step1) - s1(4, &step1));
    output[5] = wl(s1(2, &step1) - s1(5, &step1));
    output[6] = wl(s1(1, &step1) - s1(6, &step1));
    output[7] = wl(s1(0, &step1) - s1(7, &step1));
}

fn iadst8(input: &[i32], output: &mut [i32]) {
    let mut x0 = input[7] as i64;
    let mut x1 = input[0] as i64;
    let mut x2 = input[5] as i64;
    let mut x3 = input[2] as i64;
    let mut x4 = input[3] as i64;
    let mut x5 = input[4] as i64;
    let mut x6 = input[1] as i64;
    let mut x7 = input[6] as i64;
    if x0 | x1 | x2 | x3 | x4 | x5 | x6 | x7 == 0 {
        output[..8].fill(0);
        return;
    }
    // `int s0..s7` in libvpx: each product sum is truncated to 32 bits.
    let t = |v: i64| v as i32 as i64;
    let mut s0 = t(C2 * x0 + C30 * x1);
    let mut s1 = t(C30 * x0 - C2 * x1);
    let mut s2 = t(C10 * x2 + C22 * x3);
    let mut s3 = t(C22 * x2 - C10 * x3);
    let mut s4 = t(C18 * x4 + C14 * x5);
    let mut s5 = t(C14 * x4 - C18 * x5);
    let mut s6 = t(C26 * x6 + C6 * x7);
    let mut s7 = t(C6 * x6 - C26 * x7);

    x0 = wl(rs(s0 + s4)) as i64;
    x1 = wl(rs(s1 + s5)) as i64;
    x2 = wl(rs(s2 + s6)) as i64;
    x3 = wl(rs(s3 + s7)) as i64;
    x4 = wl(rs(s0 - s4)) as i64;
    x5 = wl(rs(s1 - s5)) as i64;
    x6 = wl(rs(s2 - s6)) as i64;
    x7 = wl(rs(s3 - s7)) as i64;

    s0 = t(x0);
    s1 = t(x1);
    s2 = t(x2);
    s3 = t(x3);
    s4 = t(C8 * x4 + C24 * x5);
    s5 = t(C24 * x4 - C8 * x5);
    s6 = t(-C24 * x6 + C8 * x7);
    s7 = t(C8 * x6 + C24 * x7);

    x0 = wl(s0 + s2) as i64;
    x1 = wl(s1 + s3) as i64;
    x2 = wl(s0 - s2) as i64;
    x3 = wl(s1 - s3) as i64;
    x4 = wl(rs(s4 + s6)) as i64;
    x5 = wl(rs(s5 + s7)) as i64;
    x6 = wl(rs(s4 - s6)) as i64;
    x7 = wl(rs(s5 - s7)) as i64;

    s2 = t(C16 * (x2 + x3));
    s3 = t(C16 * (x2 - x3));
    s6 = t(C16 * (x6 + x7));
    s7 = t(C16 * (x6 - x7));

    x2 = wl(rs(s2)) as i64;
    x3 = wl(rs(s3)) as i64;
    x6 = wl(rs(s6)) as i64;
    x7 = wl(rs(s7)) as i64;

    output[0] = wl(x0);
    output[1] = wl(-x4);
    output[2] = wl(x6);
    output[3] = wl(-x2);
    output[4] = wl(x3);
    output[5] = wl(-x7);
    output[6] = wl(x5);
    output[7] = wl(-x1);
}

fn idct16(input: &[i32], output: &mut [i32]) {
    let mut step1 = [0i16; 16];
    let mut step2 = [0i16; 16];
    // stage 1
    const ORDER: [usize; 16] = [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15];
    for (i, &o) in ORDER.iter().enumerate() {
        step1[i] = input[o] as i16;
    }
    let a = |s: &[i16; 16], i: usize| s[i] as i64;

    // stage 2
    step2[..8].copy_from_slice(&step1[..8]);
    step2[8] = w16(rs(a(&step1, 8) * C30 - a(&step1, 15) * C2));
    step2[15] = w16(rs(a(&step1, 8) * C2 + a(&step1, 15) * C30));
    step2[9] = w16(rs(a(&step1, 9) * C14 - a(&step1, 14) * C18));
    step2[14] = w16(rs(a(&step1, 9) * C18 + a(&step1, 14) * C14));
    step2[10] = w16(rs(a(&step1, 10) * C22 - a(&step1, 13) * C10));
    step2[13] = w16(rs(a(&step1, 10) * C10 + a(&step1, 13) * C22));
    step2[11] = w16(rs(a(&step1, 11) * C6 - a(&step1, 12) * C26));
    step2[12] = w16(rs(a(&step1, 11) * C26 + a(&step1, 12) * C6));

    // stage 3
    step1[..4].copy_from_slice(&step2[..4]);
    step1[4] = w16(rs(a(&step2, 4) * C28 - a(&step2, 7) * C4));
    step1[7] = w16(rs(a(&step2, 4) * C4 + a(&step2, 7) * C28));
    step1[5] = w16(rs(a(&step2, 5) * C12 - a(&step2, 6) * C20));
    step1[6] = w16(rs(a(&step2, 5) * C20 + a(&step2, 6) * C12));
    step1[8] = w16(a(&step2, 8) + a(&step2, 9));
    step1[9] = w16(a(&step2, 8) - a(&step2, 9));
    step1[10] = w16(-a(&step2, 10) + a(&step2, 11));
    step1[11] = w16(a(&step2, 10) + a(&step2, 11));
    step1[12] = w16(a(&step2, 12) + a(&step2, 13));
    step1[13] = w16(a(&step2, 12) - a(&step2, 13));
    step1[14] = w16(-a(&step2, 14) + a(&step2, 15));
    step1[15] = w16(a(&step2, 14) + a(&step2, 15));

    // stage 4
    step2[0] = w16(rs((a(&step1, 0) + a(&step1, 1)) * C16));
    step2[1] = w16(rs((a(&step1, 0) - a(&step1, 1)) * C16));
    step2[2] = w16(rs(a(&step1, 2) * C24 - a(&step1, 3) * C8));
    step2[3] = w16(rs(a(&step1, 2) * C8 + a(&step1, 3) * C24));
    step2[4] = w16(a(&step1, 4) + a(&step1, 5));
    step2[5] = w16(a(&step1, 4) - a(&step1, 5));
    step2[6] = w16(-a(&step1, 6) + a(&step1, 7));
    step2[7] = w16(a(&step1, 6) + a(&step1, 7));
    step2[8] = step1[8];
    step2[15] = step1[15];
    step2[9] = w16(rs(-a(&step1, 9) * C8 + a(&step1, 14) * C24));
    step2[14] = w16(rs(a(&step1, 9) * C24 + a(&step1, 14) * C8));
    step2[10] = w16(rs(-a(&step1, 10) * C24 - a(&step1, 13) * C8));
    step2[13] = w16(rs(-a(&step1, 10) * C8 + a(&step1, 13) * C24));
    step2[11] = step1[11];
    step2[12] = step1[12];

    // stage 5
    step1[0] = w16(a(&step2, 0) + a(&step2, 3));
    step1[1] = w16(a(&step2, 1) + a(&step2, 2));
    step1[2] = w16(a(&step2, 1) - a(&step2, 2));
    step1[3] = w16(a(&step2, 0) - a(&step2, 3));
    step1[4] = step2[4];
    step1[5] = w16(rs((a(&step2, 6) - a(&step2, 5)) * C16));
    step1[6] = w16(rs((a(&step2, 5) + a(&step2, 6)) * C16));
    step1[7] = step2[7];
    step1[8] = w16(a(&step2, 8) + a(&step2, 11));
    step1[9] = w16(a(&step2, 9) + a(&step2, 10));
    step1[10] = w16(a(&step2, 9) - a(&step2, 10));
    step1[11] = w16(a(&step2, 8) - a(&step2, 11));
    step1[12] = w16(-a(&step2, 12) + a(&step2, 15));
    step1[13] = w16(-a(&step2, 13) + a(&step2, 14));
    step1[14] = w16(a(&step2, 13) + a(&step2, 14));
    step1[15] = w16(a(&step2, 12) + a(&step2, 15));

    // stage 6
    step2[0] = w16(a(&step1, 0) + a(&step1, 7));
    step2[1] = w16(a(&step1, 1) + a(&step1, 6));
    step2[2] = w16(a(&step1, 2) + a(&step1, 5));
    step2[3] = w16(a(&step1, 3) + a(&step1, 4));
    step2[4] = w16(a(&step1, 3) - a(&step1, 4));
    step2[5] = w16(a(&step1, 2) - a(&step1, 5));
    step2[6] = w16(a(&step1, 1) - a(&step1, 6));
    step2[7] = w16(a(&step1, 0) - a(&step1, 7));
    step2[8] = step1[8];
    step2[9] = step1[9];
    step2[10] = w16(rs((-a(&step1, 10) + a(&step1, 13)) * C16));
    step2[13] = w16(rs((a(&step1, 10) + a(&step1, 13)) * C16));
    step2[11] = w16(rs((-a(&step1, 11) + a(&step1, 12)) * C16));
    step2[12] = w16(rs((a(&step1, 11) + a(&step1, 12)) * C16));
    step2[14] = step1[14];
    step2[15] = step1[15];

    // stage 7
    for i in 0..8 {
        output[i] = wl(a(&step2, i) + a(&step2, 15 - i));
        output[15 - i] = wl(a(&step2, i) - a(&step2, 15 - i));
    }
}

fn iadst16(input: &[i32], output: &mut [i32]) {
    let mut x0 = input[15] as i64;
    let mut x1 = input[0] as i64;
    let mut x2 = input[13] as i64;
    let mut x3 = input[2] as i64;
    let mut x4 = input[11] as i64;
    let mut x5 = input[4] as i64;
    let mut x6 = input[9] as i64;
    let mut x7 = input[6] as i64;
    let mut x8 = input[7] as i64;
    let mut x9 = input[8] as i64;
    let mut x10 = input[5] as i64;
    let mut x11 = input[10] as i64;
    let mut x12 = input[3] as i64;
    let mut x13 = input[12] as i64;
    let mut x14 = input[1] as i64;
    let mut x15 = input[14] as i64;

    if x0 | x1 | x2 | x3 | x4 | x5 | x6 | x7 | x8 | x9 | x10 | x11 | x12 | x13 | x14 | x15 == 0 {
        output[..16].fill(0);
        return;
    }

    // stage 1
    let mut s0 = x0 * C1 + x1 * C31;
    let mut s1 = x0 * C31 - x1 * C1;
    let mut s2 = x2 * C5 + x3 * C27;
    let mut s3 = x2 * C27 - x3 * C5;
    let mut s4 = x4 * C9 + x5 * C23;
    let mut s5 = x4 * C23 - x5 * C9;
    let mut s6 = x6 * C13 + x7 * C19;
    let mut s7 = x6 * C19 - x7 * C13;
    let mut s8 = x8 * C17 + x9 * C15;
    let mut s9 = x8 * C15 - x9 * C17;
    let mut s10 = x10 * C21 + x11 * C11;
    let mut s11 = x10 * C11 - x11 * C21;
    let mut s12 = x12 * C25 + x13 * C7;
    let mut s13 = x12 * C7 - x13 * C25;
    let mut s14 = x14 * C29 + x15 * C3;
    let mut s15 = x14 * C3 - x15 * C29;

    let r = |v: i64| wl(rs(v)) as i64;
    let p = |v: i64| wl(v) as i64;

    x0 = r(s0 + s8);
    x1 = r(s1 + s9);
    x2 = r(s2 + s10);
    x3 = r(s3 + s11);
    x4 = r(s4 + s12);
    x5 = r(s5 + s13);
    x6 = r(s6 + s14);
    x7 = r(s7 + s15);
    x8 = r(s0 - s8);
    x9 = r(s1 - s9);
    x10 = r(s2 - s10);
    x11 = r(s3 - s11);
    x12 = r(s4 - s12);
    x13 = r(s5 - s13);
    x14 = r(s6 - s14);
    x15 = r(s7 - s15);

    // stage 2
    s0 = x0;
    s1 = x1;
    s2 = x2;
    s3 = x3;
    s4 = x4;
    s5 = x5;
    s6 = x6;
    s7 = x7;
    s8 = x8 * C4 + x9 * C28;
    s9 = x8 * C28 - x9 * C4;
    s10 = x10 * C20 + x11 * C12;
    s11 = x10 * C12 - x11 * C20;
    s12 = -x12 * C28 + x13 * C4;
    s13 = x12 * C4 + x13 * C28;
    s14 = -x14 * C12 + x15 * C20;
    s15 = x14 * C20 + x15 * C12;

    x0 = p(s0 + s4);
    x1 = p(s1 + s5);
    x2 = p(s2 + s6);
    x3 = p(s3 + s7);
    x4 = p(s0 - s4);
    x5 = p(s1 - s5);
    x6 = p(s2 - s6);
    x7 = p(s3 - s7);
    x8 = r(s8 + s12);
    x9 = r(s9 + s13);
    x10 = r(s10 + s14);
    x11 = r(s11 + s15);
    x12 = r(s8 - s12);
    x13 = r(s9 - s13);
    x14 = r(s10 - s14);
    x15 = r(s11 - s15);

    // stage 3
    s0 = x0;
    s1 = x1;
    s2 = x2;
    s3 = x3;
    s4 = x4 * C8 + x5 * C24;
    s5 = x4 * C24 - x5 * C8;
    s6 = -x6 * C24 + x7 * C8;
    s7 = x6 * C8 + x7 * C24;
    s8 = x8;
    s9 = x9;
    s10 = x10;
    s11 = x11;
    s12 = x12 * C8 + x13 * C24;
    s13 = x12 * C24 - x13 * C8;
    s14 = -x14 * C24 + x15 * C8;
    s15 = x14 * C8 + x15 * C24;

    x0 = p(s0 + s2);
    x1 = p(s1 + s3);
    x2 = p(s0 - s2);
    x3 = p(s1 - s3);
    x4 = r(s4 + s6);
    x5 = r(s5 + s7);
    x6 = r(s4 - s6);
    x7 = r(s5 - s7);
    x8 = p(s8 + s10);
    x9 = p(s9 + s11);
    x10 = p(s8 - s10);
    x11 = p(s9 - s11);
    x12 = r(s12 + s14);
    x13 = r(s13 + s15);
    x14 = r(s12 - s14);
    x15 = r(s13 - s15);

    // stage 4
    s2 = (-C16) * (x2 + x3);
    s3 = C16 * (x2 - x3);
    s6 = C16 * (x6 + x7);
    s7 = C16 * (-x6 + x7);
    s10 = C16 * (x10 + x11);
    s11 = C16 * (-x10 + x11);
    s14 = (-C16) * (x14 + x15);
    s15 = C16 * (x14 - x15);

    x2 = r(s2);
    x3 = r(s3);
    x6 = r(s6);
    x7 = r(s7);
    x10 = r(s10);
    x11 = r(s11);
    x14 = r(s14);
    x15 = r(s15);

    output[0] = wl(x0);
    output[1] = wl(-x8);
    output[2] = wl(x12);
    output[3] = wl(-x4);
    output[4] = wl(x6);
    output[5] = wl(x14);
    output[6] = wl(x10);
    output[7] = wl(x2);
    output[8] = wl(x3);
    output[9] = wl(x11);
    output[10] = wl(x15);
    output[11] = wl(x7);
    output[12] = wl(x5);
    output[13] = wl(-x13);
    output[14] = wl(x9);
    output[15] = wl(-x1);
}

fn idct32(input: &[i32], output: &mut [i32]) {
    let mut step1 = [0i16; 32];
    let mut step2 = [0i16; 32];
    let inp = |i: usize| input[i] as i16 as i64;
    let a = |s: &[i16; 32], i: usize| s[i] as i64;

    // stage 1
    const EVEN: [usize; 16] = [0, 16, 8, 24, 4, 20, 12, 28, 2, 18, 10, 26, 6, 22, 14, 30];
    for (i, &o) in EVEN.iter().enumerate() {
        step1[i] = input[o] as i16;
    }
    // (out_lo, out_hi, in_a, in_b, c_a, c_b): lo = a*ca - b*cb, hi = a*cb + b*ca.
    const ODD: [(usize, usize, usize, usize, i64, i64); 8] = [
        (16, 31, 1, 31, C31, C1),
        (17, 30, 17, 15, C15, C17),
        (18, 29, 9, 23, C23, C9),
        (19, 28, 25, 7, C7, C25),
        (20, 27, 5, 27, C27, C5),
        (21, 26, 21, 11, C11, C21),
        (22, 25, 13, 19, C19, C13),
        (23, 24, 29, 3, C3, C29),
    ];
    for &(lo, hi, ia, ib, ca, cb) in ODD.iter() {
        step1[lo] = w16(rs(inp(ia) * ca - inp(ib) * cb));
        step1[hi] = w16(rs(inp(ia) * cb + inp(ib) * ca));
    }

    // stage 2
    step2[..8].copy_from_slice(&step1[..8]);
    step2[8] = w16(rs(a(&step1, 8) * C30 - a(&step1, 15) * C2));
    step2[15] = w16(rs(a(&step1, 8) * C2 + a(&step1, 15) * C30));
    step2[9] = w16(rs(a(&step1, 9) * C14 - a(&step1, 14) * C18));
    step2[14] = w16(rs(a(&step1, 9) * C18 + a(&step1, 14) * C14));
    step2[10] = w16(rs(a(&step1, 10) * C22 - a(&step1, 13) * C10));
    step2[13] = w16(rs(a(&step1, 10) * C10 + a(&step1, 13) * C22));
    step2[11] = w16(rs(a(&step1, 11) * C6 - a(&step1, 12) * C26));
    step2[12] = w16(rs(a(&step1, 11) * C26 + a(&step1, 12) * C6));
    for k in 0..4 {
        let b = 16 + 4 * k;
        step2[b] = w16(a(&step1, b) + a(&step1, b + 1));
        step2[b + 1] = w16(a(&step1, b) - a(&step1, b + 1));
        step2[b + 2] = w16(-a(&step1, b + 2) + a(&step1, b + 3));
        step2[b + 3] = w16(a(&step1, b + 2) + a(&step1, b + 3));
    }

    // stage 3
    step1[..4].copy_from_slice(&step2[..4]);
    step1[4] = w16(rs(a(&step2, 4) * C28 - a(&step2, 7) * C4));
    step1[7] = w16(rs(a(&step2, 4) * C4 + a(&step2, 7) * C28));
    step1[5] = w16(rs(a(&step2, 5) * C12 - a(&step2, 6) * C20));
    step1[6] = w16(rs(a(&step2, 5) * C20 + a(&step2, 6) * C12));
    step1[8] = w16(a(&step2, 8) + a(&step2, 9));
    step1[9] = w16(a(&step2, 8) - a(&step2, 9));
    step1[10] = w16(-a(&step2, 10) + a(&step2, 11));
    step1[11] = w16(a(&step2, 10) + a(&step2, 11));
    step1[12] = w16(a(&step2, 12) + a(&step2, 13));
    step1[13] = w16(a(&step2, 12) - a(&step2, 13));
    step1[14] = w16(-a(&step2, 14) + a(&step2, 15));
    step1[15] = w16(a(&step2, 14) + a(&step2, 15));

    step1[16] = step2[16];
    step1[31] = step2[31];
    step1[17] = w16(rs(-a(&step2, 17) * C4 + a(&step2, 30) * C28));
    step1[30] = w16(rs(a(&step2, 17) * C28 + a(&step2, 30) * C4));
    step1[18] = w16(rs(-a(&step2, 18) * C28 - a(&step2, 29) * C4));
    step1[29] = w16(rs(-a(&step2, 18) * C4 + a(&step2, 29) * C28));
    step1[19] = step2[19];
    step1[20] = step2[20];
    step1[21] = w16(rs(-a(&step2, 21) * C20 + a(&step2, 26) * C12));
    step1[26] = w16(rs(a(&step2, 21) * C12 + a(&step2, 26) * C20));
    step1[22] = w16(rs(-a(&step2, 22) * C12 - a(&step2, 25) * C20));
    step1[25] = w16(rs(-a(&step2, 22) * C20 + a(&step2, 25) * C12));
    step1[23] = step2[23];
    step1[24] = step2[24];
    step1[27] = step2[27];
    step1[28] = step2[28];

    // stage 4
    step2[0] = w16(rs((a(&step1, 0) + a(&step1, 1)) * C16));
    step2[1] = w16(rs((a(&step1, 0) - a(&step1, 1)) * C16));
    step2[2] = w16(rs(a(&step1, 2) * C24 - a(&step1, 3) * C8));
    step2[3] = w16(rs(a(&step1, 2) * C8 + a(&step1, 3) * C24));
    step2[4] = w16(a(&step1, 4) + a(&step1, 5));
    step2[5] = w16(a(&step1, 4) - a(&step1, 5));
    step2[6] = w16(-a(&step1, 6) + a(&step1, 7));
    step2[7] = w16(a(&step1, 6) + a(&step1, 7));
    step2[8] = step1[8];
    step2[15] = step1[15];
    step2[9] = w16(rs(-a(&step1, 9) * C8 + a(&step1, 14) * C24));
    step2[14] = w16(rs(a(&step1, 9) * C24 + a(&step1, 14) * C8));
    step2[10] = w16(rs(-a(&step1, 10) * C24 - a(&step1, 13) * C8));
    step2[13] = w16(rs(-a(&step1, 10) * C8 + a(&step1, 13) * C24));
    step2[11] = step1[11];
    step2[12] = step1[12];

    step2[16] = w16(a(&step1, 16) + a(&step1, 19));
    step2[17] = w16(a(&step1, 17) + a(&step1, 18));
    step2[18] = w16(a(&step1, 17) - a(&step1, 18));
    step2[19] = w16(a(&step1, 16) - a(&step1, 19));
    step2[20] = w16(-a(&step1, 20) + a(&step1, 23));
    step2[21] = w16(-a(&step1, 21) + a(&step1, 22));
    step2[22] = w16(a(&step1, 21) + a(&step1, 22));
    step2[23] = w16(a(&step1, 20) + a(&step1, 23));
    step2[24] = w16(a(&step1, 24) + a(&step1, 27));
    step2[25] = w16(a(&step1, 25) + a(&step1, 26));
    step2[26] = w16(a(&step1, 25) - a(&step1, 26));
    step2[27] = w16(a(&step1, 24) - a(&step1, 27));
    step2[28] = w16(-a(&step1, 28) + a(&step1, 31));
    step2[29] = w16(-a(&step1, 29) + a(&step1, 30));
    step2[30] = w16(a(&step1, 29) + a(&step1, 30));
    step2[31] = w16(a(&step1, 28) + a(&step1, 31));

    // stage 5
    step1[0] = w16(a(&step2, 0) + a(&step2, 3));
    step1[1] = w16(a(&step2, 1) + a(&step2, 2));
    step1[2] = w16(a(&step2, 1) - a(&step2, 2));
    step1[3] = w16(a(&step2, 0) - a(&step2, 3));
    step1[4] = step2[4];
    step1[5] = w16(rs((a(&step2, 6) - a(&step2, 5)) * C16));
    step1[6] = w16(rs((a(&step2, 5) + a(&step2, 6)) * C16));
    step1[7] = step2[7];
    step1[8] = w16(a(&step2, 8) + a(&step2, 11));
    step1[9] = w16(a(&step2, 9) + a(&step2, 10));
    step1[10] = w16(a(&step2, 9) - a(&step2, 10));
    step1[11] = w16(a(&step2, 8) - a(&step2, 11));
    step1[12] = w16(-a(&step2, 12) + a(&step2, 15));
    step1[13] = w16(-a(&step2, 13) + a(&step2, 14));
    step1[14] = w16(a(&step2, 13) + a(&step2, 14));
    step1[15] = w16(a(&step2, 12) + a(&step2, 15));

    step1[16] = step2[16];
    step1[17] = step2[17];
    step1[18] = w16(rs(-a(&step2, 18) * C8 + a(&step2, 29) * C24));
    step1[29] = w16(rs(a(&step2, 18) * C24 + a(&step2, 29) * C8));
    step1[19] = w16(rs(-a(&step2, 19) * C8 + a(&step2, 28) * C24));
    step1[28] = w16(rs(a(&step2, 19) * C24 + a(&step2, 28) * C8));
    step1[20] = w16(rs(-a(&step2, 20) * C24 - a(&step2, 27) * C8));
    step1[27] = w16(rs(-a(&step2, 20) * C8 + a(&step2, 27) * C24));
    step1[21] = w16(rs(-a(&step2, 21) * C24 - a(&step2, 26) * C8));
    step1[26] = w16(rs(-a(&step2, 21) * C8 + a(&step2, 26) * C24));
    step1[22] = step2[22];
    step1[23] = step2[23];
    step1[24] = step2[24];
    step1[25] = step2[25];
    step1[30] = step2[30];
    step1[31] = step2[31];

    // stage 6
    step2[0] = w16(a(&step1, 0) + a(&step1, 7));
    step2[1] = w16(a(&step1, 1) + a(&step1, 6));
    step2[2] = w16(a(&step1, 2) + a(&step1, 5));
    step2[3] = w16(a(&step1, 3) + a(&step1, 4));
    step2[4] = w16(a(&step1, 3) - a(&step1, 4));
    step2[5] = w16(a(&step1, 2) - a(&step1, 5));
    step2[6] = w16(a(&step1, 1) - a(&step1, 6));
    step2[7] = w16(a(&step1, 0) - a(&step1, 7));
    step2[8] = step1[8];
    step2[9] = step1[9];
    step2[10] = w16(rs((-a(&step1, 10) + a(&step1, 13)) * C16));
    step2[13] = w16(rs((a(&step1, 10) + a(&step1, 13)) * C16));
    step2[11] = w16(rs((-a(&step1, 11) + a(&step1, 12)) * C16));
    step2[12] = w16(rs((a(&step1, 11) + a(&step1, 12)) * C16));
    step2[14] = step1[14];
    step2[15] = step1[15];

    step2[16] = w16(a(&step1, 16) + a(&step1, 23));
    step2[17] = w16(a(&step1, 17) + a(&step1, 22));
    step2[18] = w16(a(&step1, 18) + a(&step1, 21));
    step2[19] = w16(a(&step1, 19) + a(&step1, 20));
    step2[20] = w16(a(&step1, 19) - a(&step1, 20));
    step2[21] = w16(a(&step1, 18) - a(&step1, 21));
    step2[22] = w16(a(&step1, 17) - a(&step1, 22));
    step2[23] = w16(a(&step1, 16) - a(&step1, 23));
    step2[24] = w16(-a(&step1, 24) + a(&step1, 31));
    step2[25] = w16(-a(&step1, 25) + a(&step1, 30));
    step2[26] = w16(-a(&step1, 26) + a(&step1, 29));
    step2[27] = w16(-a(&step1, 27) + a(&step1, 28));
    step2[28] = w16(a(&step1, 27) + a(&step1, 28));
    step2[29] = w16(a(&step1, 26) + a(&step1, 29));
    step2[30] = w16(a(&step1, 25) + a(&step1, 30));
    step2[31] = w16(a(&step1, 24) + a(&step1, 31));

    // stage 7
    for i in 0..8 {
        step1[i] = w16(a(&step2, i) + a(&step2, 15 - i));
        step1[15 - i] = w16(a(&step2, i) - a(&step2, 15 - i));
    }
    step1[16] = step2[16];
    step1[17] = step2[17];
    step1[18] = step2[18];
    step1[19] = step2[19];
    for (lo, hi) in [(20usize, 27usize), (21, 26), (22, 25), (23, 24)] {
        step1[lo] = w16(rs((-a(&step2, lo) + a(&step2, hi)) * C16));
        step1[hi] = w16(rs((a(&step2, lo) + a(&step2, hi)) * C16));
    }
    step1[28] = step2[28];
    step1[29] = step2[29];
    step1[30] = step2[30];
    step1[31] = step2[31];

    // final stage
    for i in 0..16 {
        output[i] = wl(a(&step1, i) + a(&step1, 31 - i));
        output[31 - i] = wl(a(&step1, i) - a(&step1, 31 - i));
    }
}

// --- 2-D wrappers --------------------------------------------------------------

type Tx1d = fn(&[i32], &mut [i32]);

/// Generic `n`x`n` row/column inverse transform plus reconstruction add, the
/// shape every libvpx `*_add_c` wrapper shares. `rows_nonzero` limits the row
/// pass to the first rows (the libvpx partial `_12/_10/_38/_34/_135` variants,
/// whose skipped rows are all-zero and so produce zero output either way).
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn inv_2d<const N: usize, const NN: usize>(
    input: &[i32],
    dest: &mut [u8],
    off: usize,
    stride: usize,
    rows: Tx1d,
    cols: Tx1d,
    shift: u32,
    rows_nonzero: usize,
    skip_zero_rows: bool,
) {
    let mut out = [0i32; NN];
    for i in 0..rows_nonzero.min(N) {
        let row = &input[i * N..i * N + N];
        if skip_zero_rows && row.iter().all(|&v| v == 0) {
            continue;
        }
        rows(row, &mut out[i * N..i * N + N]);
    }
    let mut temp_in = [0i32; N];
    let mut temp_out = [0i32; N];
    for i in 0..N {
        for j in 0..N {
            temp_in[j] = out[j * N + i];
        }
        cols(&temp_in, &mut temp_out);
        for (j, &v) in temp_out.iter().enumerate() {
            let p = off + j * stride + i;
            dest[p] = clip_add(dest[p], rpot(v, shift));
        }
    }
}

/// DC-only inverse DCT (`vpx_idctNxN_1_add_c`), identical to the full
/// transform when only `input[0]` is non-zero.
fn idct_dc_add(n: usize, shift: u32, input0: i32, dest: &mut [u8], off: usize, stride: usize) {
    let out = wl(rs(input0 as i16 as i64 * C16));
    let out = wl(rs(out as i64 * C16));
    let a1 = rpot(out, shift);
    for j in 0..n {
        let row = &mut dest[off + j * stride..off + j * stride + n];
        for px in row.iter_mut() {
            *px = clip_add(*px, a1);
        }
    }
}

fn iwht4x4_16_add(input: &[i32], dest: &mut [u8], off: usize, stride: usize) {
    let mut output = [0i32; 16];
    for i in 0..4 {
        let ip = &input[i * 4..i * 4 + 4];
        let mut a1 = (ip[0] >> UNIT_QUANT_SHIFT) as i64;
        let mut c1 = (ip[1] >> UNIT_QUANT_SHIFT) as i64;
        let mut d1 = (ip[2] >> UNIT_QUANT_SHIFT) as i64;
        let mut b1 = (ip[3] >> UNIT_QUANT_SHIFT) as i64;
        a1 += c1;
        d1 -= b1;
        let e1 = (a1 - d1) >> 1;
        b1 = e1 - b1;
        c1 = e1 - c1;
        a1 -= b1;
        d1 += c1;
        output[i * 4] = wl(a1);
        output[i * 4 + 1] = wl(b1);
        output[i * 4 + 2] = wl(c1);
        output[i * 4 + 3] = wl(d1);
    }
    for i in 0..4 {
        let mut a1 = output[i] as i64;
        let mut c1 = output[4 + i] as i64;
        let mut d1 = output[8 + i] as i64;
        let mut b1 = output[12 + i] as i64;
        a1 += c1;
        d1 -= b1;
        let e1 = (a1 - d1) >> 1;
        b1 = e1 - b1;
        c1 = e1 - c1;
        a1 -= b1;
        d1 += c1;
        for (r, v) in [a1, b1, c1, d1].into_iter().enumerate() {
            let p = off + r * stride + i;
            dest[p] = clip_add(dest[p], wl(v) as i64);
        }
    }
}

fn iwht4x4_1_add(input: &[i32], dest: &mut [u8], off: usize, stride: usize) {
    let mut a1 = (input[0] >> UNIT_QUANT_SHIFT) as i64;
    let e1 = a1 >> 1;
    a1 -= e1;
    let tmp = [wl(a1), wl(e1), wl(e1), wl(e1)];
    for (i, &t) in tmp.iter().enumerate() {
        let e1 = (t >> 1) as i64;
        let a1 = t as i64 - e1;
        for (r, v) in [a1, e1, e1, e1].into_iter().enumerate() {
            let p = off + r * stride + i;
            dest[p] = clip_add(dest[p], v);
        }
    }
}

/// Lossless Walsh-Hadamard (`vp9_iwht4x4_add`).
pub fn iwht4x4_add(input: &[i32], dest: &mut [u8], off: usize, stride: usize, eob: usize) {
    if eob > 1 {
        iwht4x4_16_add(input, dest, off, stride);
    } else {
        iwht4x4_1_add(input, dest, off, stride);
    }
}

/// `tx_size` is 0..=3 (4x4..32x32). `tx_type` is ignored for 32x32 (always
/// DCT), matching `inverse_transform_block_{intra,inter}`.
///
/// `dest[off]` is the block's top-left pixel; the caller guarantees the whole
/// `n`x`n` block at `stride` lies inside `dest`.
pub fn inverse_transform_add(
    tx_size: usize,
    tx_type: usize,
    input: &[i32],
    eob: usize,
    dest: &mut [u8],
    off: usize,
    stride: usize,
) {
    match tx_size {
        0 => {
            if tx_type == DCT_DCT {
                if eob > 1 {
                    inv_2d::<4, 16>(input, dest, off, stride, idct4, idct4, 4, 4, false);
                } else {
                    idct_dc_add(4, 4, input[0], dest, off, stride);
                }
            } else {
                let (cols, rows): (Tx1d, Tx1d) = match tx_type {
                    ADST_DCT => (iadst4, idct4),
                    DCT_ADST => (idct4, iadst4),
                    _ => (iadst4, iadst4),
                };
                inv_2d::<4, 16>(input, dest, off, stride, rows, cols, 4, 4, false);
            }
        }
        1 => {
            if tx_type == DCT_DCT {
                if eob == 1 {
                    idct_dc_add(8, 5, input[0], dest, off, stride);
                } else {
                    let rows_nz = if eob <= 12 { 4 } else { 8 };
                    inv_2d::<8, 64>(input, dest, off, stride, idct8, idct8, 5, rows_nz, false);
                }
            } else {
                let (cols, rows): (Tx1d, Tx1d) = match tx_type {
                    ADST_DCT => (iadst8, idct8),
                    DCT_ADST => (idct8, iadst8),
                    _ => (iadst8, iadst8),
                };
                inv_2d::<8, 64>(input, dest, off, stride, rows, cols, 5, 8, false);
            }
        }
        2 => {
            if tx_type == DCT_DCT {
                if eob == 1 {
                    idct_dc_add(16, 6, input[0], dest, off, stride);
                } else {
                    let rows_nz = if eob <= 10 {
                        4
                    } else if eob <= 38 {
                        8
                    } else {
                        16
                    };
                    inv_2d::<16, 256>(input, dest, off, stride, idct16, idct16, 6, rows_nz, false);
                }
            } else {
                let (cols, rows): (Tx1d, Tx1d) = match tx_type {
                    ADST_DCT => (iadst16, idct16),
                    DCT_ADST => (idct16, iadst16),
                    _ => (iadst16, iadst16),
                };
                inv_2d::<16, 256>(input, dest, off, stride, rows, cols, 6, 16, false);
            }
        }
        _ => {
            if eob == 1 {
                idct_dc_add(32, 6, input[0], dest, off, stride);
            } else {
                let rows_nz = if eob <= 34 {
                    8
                } else if eob <= 135 {
                    16
                } else {
                    32
                };
                // The full 1024 variant skips rows whose int16-truncated OR is
                // zero; for such rows `idct32` would output zeros anyway.
                inv_2d::<32, 1024>(input, dest, off, stride, idct32, idct32, 6, rows_nz, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DC-only shortcut equals the full 2-D transform for every size.
    #[test]
    fn dc_shortcut_matches_full_transform() {
        for tx in 0..4usize {
            let n = 4usize << tx;
            for dc in [-1024i32, -37, -1, 1, 5, 64, 900, 4000] {
                let mut coeffs = vec![0i32; n * n];
                coeffs[0] = dc;
                let mut a = vec![100u8; n * n];
                let mut b = a.clone();
                inverse_transform_add(tx, DCT_DCT, &coeffs, 1, &mut a, 0, n);
                let shift = [4, 5, 6, 6][tx];
                let (rows, cols): (Tx1d, Tx1d) = match tx {
                    0 => (idct4, idct4),
                    1 => (idct8, idct8),
                    2 => (idct16, idct16),
                    _ => (idct32, idct32),
                };
                match tx {
                    0 => inv_2d::<4, 16>(&coeffs, &mut b, 0, n, rows, cols, shift, 4, false),
                    1 => inv_2d::<8, 64>(&coeffs, &mut b, 0, n, rows, cols, shift, 8, false),
                    2 => inv_2d::<16, 256>(&coeffs, &mut b, 0, n, rows, cols, shift, 16, false),
                    _ => inv_2d::<32, 1024>(&coeffs, &mut b, 0, n, rows, cols, shift, 32, false),
                }
                assert_eq!(a, b, "tx {tx} dc {dc}");
            }
        }
    }

    /// Hostile coefficient magnitudes must never panic (debug overflow checks).
    #[test]
    fn extreme_coefficients_do_not_panic() {
        for tx in 0..4usize {
            let n = 4usize << tx;
            for ty in 0..4usize {
                let coeffs: Vec<i32> = (0..n * n)
                    .map(|i| if i % 2 == 0 { i32::MAX } else { i32::MIN })
                    .collect();
                let mut d = vec![0u8; n * n];
                inverse_transform_add(tx, ty, &coeffs, n * n, &mut d, 0, n);
            }
        }
        let coeffs = vec![i32::MIN; 16];
        let mut d = vec![0u8; 16];
        iwht4x4_add(&coeffs, &mut d, 0, 4, 16);
        iwht4x4_add(&coeffs, &mut d, 0, 4, 1);
    }
}
