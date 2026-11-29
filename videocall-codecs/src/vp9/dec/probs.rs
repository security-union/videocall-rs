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

//! Entropy contexts, symbol counts, the compressed header and backward
//! adaptation. Ports of libvpx `vp9_entropy.c`, `vp9_entropymode.c`,
//! `vp9_entropymv.c`, `vpx_dsp/prob.{c,h}`, `vp9_dsubexp.c` and
//! `read_compressed_header` in `vp9_decodeframe.c`.

use super::reader::BoolDecoder;
use super::tables::*;
use crate::vp9::common::generated as g;

/// Coefficient probabilities `[tx][plane][ref][band][ctx][node]`.
pub type CoefProbs = [[[[[[u8; 3]; 6]; 6]; 2]; 2]; 4];

/// One motion vector component's probabilities (`nmv_component`).
#[derive(Clone, Copy)]
pub struct MvComponentProbs {
    pub sign: u8,
    pub classes: [u8; 10],
    pub class0: [u8; 1],
    pub bits: [u8; 10],
    pub class0_fp: [[u8; 3]; 2],
    pub fp: [u8; 3],
    pub class0_hp: u8,
    pub hp: u8,
}

/// `nmv_context`.
#[derive(Clone, Copy)]
pub struct MvProbs {
    pub joints: [u8; 3],
    pub comps: [MvComponentProbs; 2],
}

/// `FRAME_CONTEXT`.
#[derive(Clone)]
pub struct FrameContext {
    pub y_mode: [[u8; 9]; 4],
    pub uv_mode: [[u8; 9]; 10],
    pub partition: [[u8; 3]; 16],
    pub coef: CoefProbs,
    pub switchable_interp: [[u8; 2]; 4],
    pub inter_mode: [[u8; 3]; 7],
    pub intra_inter: [u8; 4],
    pub comp_inter: [u8; 5],
    pub single_ref: [[u8; 2]; 5],
    pub comp_ref: [u8; 5],
    pub tx8: [[u8; 1]; 2],
    pub tx16: [[u8; 2]; 2],
    pub tx32: [[u8; 3]; 2],
    pub skip: [u8; 3],
    pub mv: MvProbs,
    pub initialized: bool,
}

impl FrameContext {
    /// The default context (`vp9_default_coef_probs` + `init_mode_probs` +
    /// `vp9_init_mv_probs`), marked initialised.
    pub fn defaults() -> Self {
        let comp = |i: usize| MvComponentProbs {
            sign: g::NMV_SIGN_PROBS[i],
            classes: g::NMV_CLASS_PROBS[i],
            class0: g::NMV_CLASS0_PROBS[i],
            bits: g::NMV_BITS_PROBS[i],
            class0_fp: g::NMV_CLASS0_FP_PROBS[i],
            fp: g::NMV_FP_PROBS[i],
            class0_hp: g::NMV_CLASS0_HP_PROBS[i],
            hp: g::NMV_HP_PROBS[i],
        };
        Self {
            y_mode: g::DEFAULT_IF_Y_PROBS,
            uv_mode: g::DEFAULT_IF_UV_PROBS,
            partition: g::DEFAULT_PARTITION_PROBS,
            coef: [
                g::DEFAULT_COEF_PROBS_4X4,
                g::DEFAULT_COEF_PROBS_8X8,
                g::DEFAULT_COEF_PROBS_16X16,
                g::DEFAULT_COEF_PROBS_32X32,
            ],
            switchable_interp: g::DEFAULT_SWITCHABLE_INTERP_PROBS,
            inter_mode: g::DEFAULT_INTER_MODE_PROBS,
            intra_inter: g::DEFAULT_INTRA_INTER_PROBS,
            comp_inter: g::DEFAULT_COMP_INTER_PROBS,
            single_ref: g::DEFAULT_SINGLE_REF_PROBS,
            comp_ref: g::DEFAULT_COMP_REF_PROBS,
            tx8: g::DEFAULT_TX_PROBS_8X8,
            tx16: g::DEFAULT_TX_PROBS_16X16,
            tx32: g::DEFAULT_TX_PROBS_32X32,
            skip: g::DEFAULT_SKIP_PROBS,
            mv: MvProbs {
                joints: g::NMV_JOINT_PROBS,
                comps: [comp(0), comp(1)],
            },
            initialized: true,
        }
    }

    /// An uninitialised context (decoder start-up state); its values are never
    /// used because decoding with it is an error.
    pub fn uninitialized() -> Self {
        let mut c = Self::defaults();
        c.initialized = false;
        c
    }
}

/// One MV component's counts (`nmv_component_counts`).
#[derive(Clone, Copy, Default)]
pub struct MvComponentCounts {
    pub sign: [u32; 2],
    pub classes: [u32; 11],
    pub class0: [u32; 2],
    pub bits: [[u32; 2]; 10],
    pub class0_fp: [[u32; 4]; 2],
    pub fp: [u32; 4],
    pub class0_hp: [u32; 2],
    pub hp: [u32; 2],
}

/// Coefficient token counts for one transform size:
/// `[plane type][ref][band][context][token class]`.
pub type CoefCounts = [[[[[u32; 4]; 6]; 6]; 2]; 2];

/// `FRAME_COUNTS`.
#[derive(Clone, Default)]
pub struct Counts {
    pub y_mode: [[u32; 10]; 4],
    pub uv_mode: [[u32; 10]; 10],
    pub partition: [[u32; 4]; 16],
    pub coef: [CoefCounts; 4],
    pub eob_branch: [[[[[u32; 6]; 6]; 2]; 2]; 4],
    pub switchable_interp: [[u32; 3]; 4],
    pub inter_mode: [[u32; 4]; 7],
    pub intra_inter: [[u32; 2]; 4],
    pub comp_inter: [[u32; 2]; 5],
    pub single_ref: [[[u32; 2]; 2]; 5],
    pub comp_ref: [[u32; 2]; 5],
    pub tx8: [[u32; 2]; 2],
    pub tx16: [[u32; 3]; 2],
    pub tx32: [[u32; 4]; 2],
    pub skip: [[u32; 2]; 3],
    pub mv_joints: [u32; 4],
    pub mv_comps: [MvComponentCounts; 2],
}

/// `vp9_get_mv_joint`.
pub fn mv_joint(row: i32, col: i32) -> usize {
    match (row == 0, col == 0) {
        (true, true) => 0,
        (true, false) => 1,
        (false, true) => 2,
        (false, false) => 3,
    }
}

/// `vp9_get_mv_class`: (class, offset).
pub fn mv_class(z: i32) -> (usize, i32) {
    let c = if z >= 2 * 4096 {
        10
    } else {
        let v = (z >> 3) as u32;
        // log_in_base_2[v] == floor(log2(v)) for v >= 1, 0 for v == 0.
        if v == 0 {
            0
        } else {
            (31 - v.leading_zeros()) as usize
        }
    };
    let base = if c > 0 { 2i32 << (c + 2) } else { 0 };
    (c, z - base)
}

fn inc_mv_component(v: i32, c: &mut MvComponentCounts) {
    let s = (v < 0) as usize;
    c.sign[s] += 1;
    let z = v.unsigned_abs() as i32 - 1;
    let (cls, o) = mv_class(z);
    c.classes[cls] += 1;
    let d = (o >> 3) as usize;
    let f = ((o >> 1) & 3) as usize;
    let e = (o & 1) as usize;
    if cls == 0 {
        c.class0[d & 1] += 1;
        c.class0_fp[d & 1][f] += 1;
        c.class0_hp[e] += 1;
    } else {
        let b = cls; // cls + CLASS0_BITS - 1
        for i in 0..b.min(10) {
            c.bits[i][(d >> i) & 1] += 1;
        }
        c.fp[f] += 1;
        c.hp[e] += 1;
    }
}

impl Counts {
    /// `vp9_inc_mv` (`vp9_entropymv.c`): counts a coded MV difference. Only
    /// the components the joint says are non-zero are counted.
    pub fn inc_mv(&mut self, row: i32, col: i32) {
        let j = mv_joint(row, col);
        self.mv_joints[j] += 1;
        // mv_joint_vertical: MV_JOINT_HZVNZ or MV_JOINT_HNZVNZ.
        if j == 2 || j == 3 {
            inc_mv_component(row, &mut self.mv_comps[0]);
        }
        // mv_joint_horizontal: MV_JOINT_HNZVZ or MV_JOINT_HNZVNZ.
        if j == 1 || j == 3 {
            inc_mv_component(col, &mut self.mv_comps[1]);
        }
    }
}

// --- vpx_dsp/prob.h -----------------------------------------------------------

const COUNT_TO_UPDATE_FACTOR: [u32; 21] = [
    0, 6, 12, 19, 25, 32, 38, 44, 51, 57, 64, 70, 76, 83, 89, 96, 102, 108, 115, 121, 128,
];

#[inline]
fn get_prob(num: u32, den: u32) -> u8 {
    let p = ((num as u64 * 256 + (den as u64 >> 1)) / den as u64) as i64;
    p.clamp(1, 255) as u8
}

#[inline]
fn get_binary_prob(n0: u32, n1: u32) -> u8 {
    let den = n0.wrapping_add(n1);
    if den == 0 {
        128
    } else {
        get_prob(n0, den)
    }
}

#[inline]
fn weighted_prob(p1: u8, p2: u8, factor: u32) -> u8 {
    ((p1 as u32 * (256 - factor) + p2 as u32 * factor + 128) >> 8) as u8
}

#[inline]
fn merge_probs(pre: u8, ct: [u32; 2], count_sat: u32, max_update_factor: u32) -> u8 {
    let prob = get_binary_prob(ct[0], ct[1]);
    let count = ct[0].wrapping_add(ct[1]).min(count_sat);
    let factor = max_update_factor * count / count_sat;
    weighted_prob(pre, prob, factor)
}

/// `mode_mv_merge_probs`.
#[inline]
fn mode_mv_merge(pre: u8, ct: [u32; 2]) -> u8 {
    let den = ct[0].wrapping_add(ct[1]);
    if den == 0 {
        pre
    } else {
        let factor = COUNT_TO_UPDATE_FACTOR[den.min(20) as usize];
        weighted_prob(pre, get_binary_prob(ct[0], ct[1]), factor)
    }
}

/// `vpx_tree_merge_probs`.
fn tree_merge(tree: &[i8], pre: &[u8], counts: &[u32], out: &mut [u8]) {
    fn walk(i: usize, tree: &[i8], pre: &[u8], counts: &[u32], out: &mut [u8]) -> u32 {
        let l = tree[i];
        let left = if l <= 0 {
            counts[(-l) as usize]
        } else {
            walk(l as usize, tree, pre, counts, out)
        };
        let r = tree[i + 1];
        let right = if r <= 0 {
            counts[(-r) as usize]
        } else {
            walk(r as usize, tree, pre, counts, out)
        };
        out[i >> 1] = mode_mv_merge(pre[i >> 1], [left, right]);
        left.wrapping_add(right)
    }
    walk(0, tree, pre, counts, out);
}

/// `vp9_adapt_coef_probs`.
pub fn adapt_coef_probs(
    fc: &mut FrameContext,
    pre: &FrameContext,
    c: &Counts,
    intra_only: bool,
    last_was_key: bool,
) {
    let update_factor = if intra_only {
        112
    } else if last_was_key {
        128
    } else {
        112
    };
    let count_sat = 24;
    for t in 0..4 {
        for i in 0..2 {
            for j in 0..2 {
                for k in 0..6 {
                    let nctx = if k == 0 { 3 } else { 6 };
                    for l in 0..nctx {
                        let cc = &c.coef[t][i][j][k][l];
                        let (n0, n1, n2, neob) = (cc[0], cc[1], cc[2], cc[3]);
                        let eob = c.eob_branch[t][i][j][k][l];
                        let branch = [
                            [neob, eob.wrapping_sub(neob)],
                            [n0, n1.wrapping_add(n2)],
                            [n1, n2],
                        ];
                        for (m, &counts) in branch.iter().enumerate() {
                            fc.coef[t][i][j][k][l][m] = merge_probs(
                                pre.coef[t][i][j][k][l][m],
                                counts,
                                count_sat,
                                update_factor,
                            );
                        }
                    }
                }
            }
        }
    }
}

/// `vp9_adapt_mode_probs`.
pub fn adapt_mode_probs(
    fc: &mut FrameContext,
    pre: &FrameContext,
    c: &Counts,
    interp_switchable: bool,
    tx_select: bool,
) {
    for i in 0..4 {
        fc.intra_inter[i] = mode_mv_merge(pre.intra_inter[i], c.intra_inter[i]);
    }
    for i in 0..5 {
        fc.comp_inter[i] = mode_mv_merge(pre.comp_inter[i], c.comp_inter[i]);
    }
    for i in 0..5 {
        fc.comp_ref[i] = mode_mv_merge(pre.comp_ref[i], c.comp_ref[i]);
    }
    for i in 0..5 {
        for j in 0..2 {
            fc.single_ref[i][j] = mode_mv_merge(pre.single_ref[i][j], c.single_ref[i][j]);
        }
    }
    for i in 0..7 {
        tree_merge(
            &INTER_MODE_TREE,
            &pre.inter_mode[i],
            &c.inter_mode[i],
            &mut fc.inter_mode[i],
        );
    }
    for i in 0..4 {
        tree_merge(
            &INTRA_MODE_TREE,
            &pre.y_mode[i],
            &c.y_mode[i],
            &mut fc.y_mode[i],
        );
    }
    for i in 0..10 {
        tree_merge(
            &INTRA_MODE_TREE,
            &pre.uv_mode[i],
            &c.uv_mode[i],
            &mut fc.uv_mode[i],
        );
    }
    for i in 0..16 {
        tree_merge(
            &PARTITION_TREE,
            &pre.partition[i],
            &c.partition[i],
            &mut fc.partition[i],
        );
    }
    if interp_switchable {
        for i in 0..4 {
            tree_merge(
                &SWITCHABLE_INTERP_TREE,
                &pre.switchable_interp[i],
                &c.switchable_interp[i],
                &mut fc.switchable_interp[i],
            );
        }
    }
    if tx_select {
        for i in 0..2 {
            let t8 = &c.tx8[i];
            fc.tx8[i][0] = mode_mv_merge(pre.tx8[i][0], [t8[0], t8[1]]);
            let t16 = &c.tx16[i];
            let b16 = [[t16[0], t16[1].wrapping_add(t16[2])], [t16[1], t16[2]]];
            for (j, &counts) in b16.iter().enumerate() {
                fc.tx16[i][j] = mode_mv_merge(pre.tx16[i][j], counts);
            }
            let t32 = &c.tx32[i];
            let b32 = [
                [t32[0], t32[1].wrapping_add(t32[2]).wrapping_add(t32[3])],
                [t32[1], t32[2].wrapping_add(t32[3])],
                [t32[2], t32[3]],
            ];
            for (j, &counts) in b32.iter().enumerate() {
                fc.tx32[i][j] = mode_mv_merge(pre.tx32[i][j], counts);
            }
        }
    }
    for i in 0..3 {
        fc.skip[i] = mode_mv_merge(pre.skip[i], c.skip[i]);
    }
}

/// `vp9_adapt_mv_probs`.
pub fn adapt_mv_probs(fc: &mut FrameContext, pre: &FrameContext, c: &Counts, allow_hp: bool) {
    tree_merge(
        &MV_JOINT_TREE,
        &pre.mv.joints,
        &c.mv_joints,
        &mut fc.mv.joints,
    );
    for i in 0..2 {
        let comp = &mut fc.mv.comps[i];
        let p = &pre.mv.comps[i];
        let cc = &c.mv_comps[i];
        comp.sign = mode_mv_merge(p.sign, cc.sign);
        tree_merge(&MV_CLASS_TREE, &p.classes, &cc.classes, &mut comp.classes);
        tree_merge(&MV_CLASS0_TREE, &p.class0, &cc.class0, &mut comp.class0);
        for j in 0..10 {
            comp.bits[j] = mode_mv_merge(p.bits[j], cc.bits[j]);
        }
        for j in 0..2 {
            tree_merge(
                &MV_FP_TREE,
                &p.class0_fp[j],
                &cc.class0_fp[j],
                &mut comp.class0_fp[j],
            );
        }
        tree_merge(&MV_FP_TREE, &p.fp, &cc.fp, &mut comp.fp);
        if allow_hp {
            comp.class0_hp = mode_mv_merge(p.class0_hp, cc.class0_hp);
            comp.hp = mode_mv_merge(p.hp, cc.hp);
        }
    }
}

// --- vp9_dsubexp.c -------------------------------------------------------------

const INV_MAP_TABLE: [u8; 255] = [
    7, 20, 33, 46, 59, 72, 85, 98, 111, 124, 137, 150, 163, 176, 189, 202, 215, 228, 241, 254, 1,
    2, 3, 4, 5, 6, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 21, 22, 23, 24, 25, 26, 27, 28,
    29, 30, 31, 32, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 47, 48, 49, 50, 51, 52, 53, 54,
    55, 56, 57, 58, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 73, 74, 75, 76, 77, 78, 79, 80,
    81, 82, 83, 84, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 99, 100, 101, 102, 103, 104,
    105, 106, 107, 108, 109, 110, 112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 125,
    126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 138, 139, 140, 141, 142, 143, 144, 145,
    146, 147, 148, 149, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162, 164, 165, 166,
    167, 168, 169, 170, 171, 172, 173, 174, 175, 177, 178, 179, 180, 181, 182, 183, 184, 185, 186,
    187, 188, 190, 191, 192, 193, 194, 195, 196, 197, 198, 199, 200, 201, 203, 204, 205, 206, 207,
    208, 209, 210, 211, 212, 213, 214, 216, 217, 218, 219, 220, 221, 222, 223, 224, 225, 226, 227,
    229, 230, 231, 232, 233, 234, 235, 236, 237, 238, 239, 240, 242, 243, 244, 245, 246, 247, 248,
    249, 250, 251, 252, 253, 253,
];

fn inv_recenter_nonneg(v: i32, m: i32) -> i32 {
    if v > 2 * m {
        v
    } else if v & 1 != 0 {
        m - ((v + 1) >> 1)
    } else {
        m + (v >> 1)
    }
}

fn decode_uniform(r: &mut BoolDecoder) -> i32 {
    let l = 8;
    let m = (1 << l) - 191;
    let v = r.read_literal(l - 1) as i32;
    if v < m {
        v
    } else {
        (v << 1) - m + r.read_bit() as i32
    }
}

fn inv_remap_prob(v: i32, m: i32) -> u8 {
    // decode_term_subexp yields at most 64 + 254 - 64 = 254 here, but a hostile
    // stream can reach 254 + 1; libvpx asserts, we clamp into the table.
    let v = INV_MAP_TABLE[(v as usize).min(INV_MAP_TABLE.len() - 1)] as i32;
    let m = m - 1;
    let r = if (m << 1) <= 255 {
        1 + inv_recenter_nonneg(v, m)
    } else {
        255 - inv_recenter_nonneg(v, 255 - 1 - m)
    };
    r as u8
}

fn decode_term_subexp(r: &mut BoolDecoder) -> i32 {
    if r.read_bit() == 0 {
        return r.read_literal(4) as i32;
    }
    if r.read_bit() == 0 {
        return r.read_literal(4) as i32 + 16;
    }
    if r.read_bit() == 0 {
        return r.read_literal(5) as i32 + 32;
    }
    decode_uniform(r) + 64
}

/// `vp9_diff_update_prob`.
#[inline]
pub fn diff_update_prob(r: &mut BoolDecoder, p: &mut u8) {
    if r.read_bool(252) {
        let delp = decode_term_subexp(r);
        *p = inv_remap_prob(delp, *p as i32);
    }
}

fn update_mv_probs(r: &mut BoolDecoder, p: &mut [u8]) {
    for x in p.iter_mut() {
        if r.read_bool(252) {
            *x = ((r.read_literal(7) << 1) | 1) as u8;
        }
    }
}

/// Frame-level settings the compressed header depends on and produces.
pub struct CompressedHeader {
    pub tx_mode: u8,
    pub reference_mode: u8,
}

/// Everything `read_compressed_header` needs from the uncompressed header.
pub struct CompressedHeaderInput {
    pub lossless: bool,
    pub intra_only: bool,
    pub interp_switchable: bool,
    pub compound_allowed: bool,
    pub allow_hp: bool,
}

/// `read_compressed_header`. Returns the header and whether the reader hit an
/// error (`vpx_reader_has_error`).
pub fn read_compressed_header(
    r: &mut BoolDecoder,
    fc: &mut FrameContext,
    inp: &CompressedHeaderInput,
) -> CompressedHeader {
    let tx_mode = if inp.lossless {
        ONLY_4X4
    } else {
        let mut m = r.read_literal(2) as u8;
        if m == ALLOW_32X32 {
            m += r.read_bit() as u8;
        }
        m
    };
    if tx_mode == TX_MODE_SELECT {
        for i in 0..2 {
            diff_update_prob(r, &mut fc.tx8[i][0]);
        }
        for i in 0..2 {
            for j in 0..2 {
                diff_update_prob(r, &mut fc.tx16[i][j]);
            }
        }
        for i in 0..2 {
            for j in 0..3 {
                diff_update_prob(r, &mut fc.tx32[i][j]);
            }
        }
    }
    let max_tx = TX_MODE_TO_BIGGEST_TX_SIZE[tx_mode as usize] as usize;
    for t in 0..=max_tx {
        if r.read_bit() != 0 {
            for i in 0..2 {
                for j in 0..2 {
                    for k in 0..6 {
                        let nctx = if k == 0 { 3 } else { 6 };
                        for l in 0..nctx {
                            for m in 0..3 {
                                diff_update_prob(r, &mut fc.coef[t][i][j][k][l][m]);
                            }
                        }
                    }
                }
            }
        }
    }
    for k in 0..3 {
        diff_update_prob(r, &mut fc.skip[k]);
    }
    let mut reference_mode = SINGLE_REFERENCE;
    if !inp.intra_only {
        for i in 0..7 {
            for j in 0..3 {
                diff_update_prob(r, &mut fc.inter_mode[i][j]);
            }
        }
        if inp.interp_switchable {
            for j in 0..4 {
                for i in 0..2 {
                    diff_update_prob(r, &mut fc.switchable_interp[j][i]);
                }
            }
        }
        for i in 0..4 {
            diff_update_prob(r, &mut fc.intra_inter[i]);
        }
        reference_mode = if inp.compound_allowed {
            if r.read_bit() != 0 {
                if r.read_bit() != 0 {
                    REFERENCE_MODE_SELECT
                } else {
                    COMPOUND_REFERENCE
                }
            } else {
                SINGLE_REFERENCE
            }
        } else {
            SINGLE_REFERENCE
        };
        if reference_mode == REFERENCE_MODE_SELECT {
            for i in 0..5 {
                diff_update_prob(r, &mut fc.comp_inter[i]);
            }
        }
        if reference_mode != COMPOUND_REFERENCE {
            for i in 0..5 {
                diff_update_prob(r, &mut fc.single_ref[i][0]);
                diff_update_prob(r, &mut fc.single_ref[i][1]);
            }
        }
        if reference_mode != SINGLE_REFERENCE {
            for i in 0..5 {
                diff_update_prob(r, &mut fc.comp_ref[i]);
            }
        }
        for j in 0..4 {
            for i in 0..9 {
                diff_update_prob(r, &mut fc.y_mode[j][i]);
            }
        }
        for j in 0..16 {
            for i in 0..3 {
                diff_update_prob(r, &mut fc.partition[j][i]);
            }
        }
        let mv = &mut fc.mv;
        update_mv_probs(r, &mut mv.joints);
        for i in 0..2 {
            let c = &mut mv.comps[i];
            update_mv_probs(r, std::slice::from_mut(&mut c.sign));
            update_mv_probs(r, &mut c.classes);
            update_mv_probs(r, &mut c.class0);
            update_mv_probs(r, &mut c.bits);
        }
        for i in 0..2 {
            let c = &mut mv.comps[i];
            for j in 0..2 {
                update_mv_probs(r, &mut c.class0_fp[j]);
            }
            update_mv_probs(r, &mut c.fp);
        }
        if inp.allow_hp {
            for i in 0..2 {
                let c = &mut mv.comps[i];
                update_mv_probs(r, std::slice::from_mut(&mut c.class0_hp));
                update_mv_probs(r, std::slice::from_mut(&mut c.hp));
            }
        }
    }
    CompressedHeader {
        tx_mode,
        reference_mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mv_class_matches_log_table() {
        // Spot checks against libvpx log_in_base_2 semantics.
        assert_eq!(mv_class(0).0, 0);
        assert_eq!(mv_class(15).0, 0);
        assert_eq!(mv_class(16).0, 1);
        assert_eq!(mv_class(31).0, 1);
        assert_eq!(mv_class(32).0, 2);
        assert_eq!(mv_class(8191).0, 9);
        assert_eq!(mv_class(8192).0, 10);
        assert_eq!(mv_class(16).1, 0);
    }

    #[test]
    fn prob_helpers_match_libvpx() {
        assert_eq!(get_prob(0, 10), 1);
        assert_eq!(get_prob(10, 10), 255);
        assert_eq!(get_binary_prob(0, 0), 128);
        assert_eq!(mode_mv_merge(100, [0, 0]), 100);
        assert_eq!(inv_remap_prob(0, 128), 124);
    }
}
