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

//! Coefficient token decoding: a port of `decode_coefs` and
//! `vp9_decode_block_tokens` from libvpx `vp9/decoder/vp9_detokenize.c`.

use super::probs::{Counts, FrameContext};
use super::reader::BoolDecoder;
use crate::vp9::common::generated as g;

/// A scan order: coefficient positions and their two context neighbours.
pub struct ScanOrder {
    pub scan: &'static [i16],
    pub neighbors: &'static [i16],
}

/// `vp9_default_scan_orders[tx_size]`.
pub static DEFAULT_SCANS: [ScanOrder; 4] = [
    ScanOrder {
        scan: &g::SCAN_DEFAULT_4X4,
        neighbors: &g::NEIGHBORS_DEFAULT_4X4,
    },
    ScanOrder {
        scan: &g::SCAN_DEFAULT_8X8,
        neighbors: &g::NEIGHBORS_DEFAULT_8X8,
    },
    ScanOrder {
        scan: &g::SCAN_DEFAULT_16X16,
        neighbors: &g::NEIGHBORS_DEFAULT_16X16,
    },
    ScanOrder {
        scan: &g::SCAN_DEFAULT_32X32,
        neighbors: &g::NEIGHBORS_DEFAULT_32X32,
    },
];

/// `vp9_scan_orders[tx_size][tx_type]` (DCT_DCT, ADST_DCT, DCT_ADST, ADST_ADST).
pub fn scan_order(tx_size: usize, tx_type: u8) -> &'static ScanOrder {
    static ROW: [ScanOrder; 3] = [
        ScanOrder {
            scan: &g::SCAN_ROW_4X4,
            neighbors: &g::NEIGHBORS_ROW_4X4,
        },
        ScanOrder {
            scan: &g::SCAN_ROW_8X8,
            neighbors: &g::NEIGHBORS_ROW_8X8,
        },
        ScanOrder {
            scan: &g::SCAN_ROW_16X16,
            neighbors: &g::NEIGHBORS_ROW_16X16,
        },
    ];
    static COL: [ScanOrder; 3] = [
        ScanOrder {
            scan: &g::SCAN_COL_4X4,
            neighbors: &g::NEIGHBORS_COL_4X4,
        },
        ScanOrder {
            scan: &g::SCAN_COL_8X8,
            neighbors: &g::NEIGHBORS_COL_8X8,
        },
        ScanOrder {
            scan: &g::SCAN_COL_16X16,
            neighbors: &g::NEIGHBORS_COL_16X16,
        },
    ];
    if tx_size == 3 {
        return &DEFAULT_SCANS[3];
    }
    match tx_type {
        1 => &ROW[tx_size],
        2 => &COL[tx_size],
        _ => &DEFAULT_SCANS[tx_size],
    }
}

const CAT_MIN: [i32; 6] = [5, 7, 11, 19, 35, 67];

#[inline(always)]
fn read_coeff(r: &mut BoolDecoder, probs: &[u8]) -> i32 {
    let mut v = 0i32;
    for &p in probs {
        v = (v << 1) | r.read_bool(p) as i32;
    }
    v
}

/// Per-call inputs of [`decode_coefs`].
pub struct CoefInput<'a> {
    pub tx_size: usize,
    pub plane_type: usize,
    pub is_inter: usize,
    pub dq: [i16; 2],
    pub ctx: usize,
    pub scan: &'a ScanOrder,
}

/// `decode_coefs`: writes dequantised coefficients into `dqcoeff` (raster
/// order) and returns the end-of-block position. `token_cache` must hold at
/// least 1024 entries; it needs no initialisation.
pub fn decode_coefs(
    r: &mut BoolDecoder,
    fc: &FrameContext,
    counts: Option<&mut Counts>,
    inp: &CoefInput,
    dqcoeff: &mut [i32],
    token_cache: &mut [u8; 1024],
) -> usize {
    let tx = inp.tx_size;
    let max_eob = 16usize << (tx << 1);
    let probs = &fc.coef[tx][inp.plane_type][inp.is_inter];
    let band_translate: &[u8] = if tx == 0 {
        &g::COEFBAND_TRANS_4X4
    } else {
        &g::COEFBAND_TRANS_8X8PLUS
    };
    let dq_shift = (tx == 3) as u32;
    let scan = inp.scan.scan;
    let nb = inp.scan.neighbors;
    let mut dqv = inp.dq[0] as i64;
    let mut ctx = inp.ctx;
    let mut c = 0usize;
    let mut cnt = counts;
    let ctx_coef = |band: usize, ctx: usize| probs[band][ctx];
    while c < max_eob {
        let mut band = band_translate[c] as usize;
        let mut prob = ctx_coef(band, ctx);
        if let Some(cn) = cnt.as_deref_mut() {
            cn.eob_branch[tx][inp.plane_type][inp.is_inter][band][ctx] += 1;
        }
        if !r.read_bool(prob[0]) {
            if let Some(cn) = cnt.as_deref_mut() {
                cn.coef[tx][inp.plane_type][inp.is_inter][band][ctx][3] += 1;
            }
            break;
        }
        while !r.read_bool(prob[1]) {
            if let Some(cn) = cnt.as_deref_mut() {
                cn.coef[tx][inp.plane_type][inp.is_inter][band][ctx][0] += 1;
            }
            dqv = inp.dq[1] as i64;
            token_cache[scan[c] as usize] = 0;
            c += 1;
            if c >= max_eob {
                return c;
            }
            ctx = coef_context(nb, token_cache, c);
            band = band_translate[c] as usize;
            prob = ctx_coef(band, ctx);
        }
        let v: i64;
        if r.read_bool(prob[2]) {
            let p = &g::PARETO8_FULL[(prob[2] as usize).saturating_sub(1)];
            if let Some(cn) = cnt.as_deref_mut() {
                cn.coef[tx][inp.plane_type][inp.is_inter][band][ctx][2] += 1;
            }
            if r.read_bool(p[0]) {
                let val: i32;
                if r.read_bool(p[3]) {
                    token_cache[scan[c] as usize] = 5;
                    if r.read_bool(p[5]) {
                        if r.read_bool(p[7]) {
                            val = CAT_MIN[5] + read_coeff(r, &g::CAT6_PROB);
                        } else {
                            val = CAT_MIN[4] + read_coeff(r, &g::CAT5_PROB);
                        }
                    } else if r.read_bool(p[6]) {
                        val = CAT_MIN[3] + read_coeff(r, &g::CAT4_PROB);
                    } else {
                        val = CAT_MIN[2] + read_coeff(r, &g::CAT3_PROB);
                    }
                } else {
                    token_cache[scan[c] as usize] = 4;
                    if r.read_bool(p[4]) {
                        val = CAT_MIN[1] + read_coeff(r, &g::CAT2_PROB);
                    } else {
                        val = CAT_MIN[0] + read_coeff(r, &g::CAT1_PROB);
                    }
                }
                v = (val as i64 * dqv) >> dq_shift;
            } else if r.read_bool(p[1]) {
                token_cache[scan[c] as usize] = 3;
                v = ((3 + r.read_bool(p[2]) as i64) * dqv) >> dq_shift;
            } else {
                token_cache[scan[c] as usize] = 2;
                v = (2 * dqv) >> dq_shift;
            }
        } else {
            if let Some(cn) = cnt.as_deref_mut() {
                cn.coef[tx][inp.plane_type][inp.is_inter][band][ctx][1] += 1;
            }
            token_cache[scan[c] as usize] = 1;
            v = dqv >> dq_shift;
        }
        let v = v as i32;
        dqcoeff[scan[c] as usize] = if r.read_bool(128) {
            v.wrapping_neg()
        } else {
            v
        };
        c += 1;
        if c < max_eob {
            ctx = coef_context(nb, token_cache, c);
        }
        dqv = inp.dq[1] as i64;
    }
    c
}

/// `get_coef_context`.
#[inline(always)]
fn coef_context(nb: &[i16], token_cache: &[u8; 1024], c: usize) -> usize {
    let a = token_cache[nb[2 * c] as usize] as usize;
    let b = token_cache[nb[2 * c + 1] as usize] as usize;
    (1 + a + b) >> 1
}
