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

//! The uncompressed frame header: a port of `read_uncompressed_header` and
//! its helpers (`setup_frame_size{,_with_refs}`, `setup_loopfilter`,
//! `setup_quantization`, `setup_segmentation`, `setup_tile_info`) from
//! libvpx `vp9/decoder/vp9_decodeframe.c`, plus
//! `vp9_setup_past_independence` from `vp9_entropymode.c`.
//!
//! Like libvpx, parsing mutates the persistent decoder state as it goes, so a
//! frame that fails half-way leaves the same state behind as libvpx would.

use super::probs::FrameContext;
use super::reader::BitReader;
use super::tables::*;
use super::{DecodeError, State, MAX_DIM};

/// Segmentation feature indices (`SEG_LVL_*`).
pub const SEG_LVL_ALT_Q: usize = 0;
pub const SEG_LVL_ALT_LF: usize = 1;
pub const SEG_LVL_REF_FRAME: usize = 2;
pub const SEG_LVL_SKIP: usize = 3;

const SEG_FEATURE_DATA_MAX: [i32; 4] = [255, 63, 3, 0];
const SEG_FEATURE_SIGNED: [bool; 4] = [true, true, false, false];
const SEG_FEATURE_BITS: [u32; 4] = [8, 6, 2, 0];

/// `struct segmentation`.
#[derive(Clone, Default)]
pub struct Segmentation {
    pub enabled: bool,
    pub update_map: bool,
    pub update_data: bool,
    pub temporal_update: bool,
    pub abs_delta: bool,
    pub tree_probs: [u8; 7],
    pub pred_probs: [u8; 3],
    pub feature_mask: [u8; 8],
    pub feature_data: [[i16; 4]; 8],
}

impl Segmentation {
    /// `segfeature_active`.
    #[inline]
    pub fn active(&self, seg: usize, feature: usize) -> bool {
        self.enabled && self.feature_mask[seg] & (1 << feature) != 0
    }

    /// `get_segdata`.
    #[inline]
    pub fn data(&self, seg: usize, feature: usize) -> i32 {
        self.feature_data[seg][feature] as i32
    }

    fn clear_features(&mut self) {
        self.feature_mask = [0; 8];
        self.feature_data = [[0; 4]; 8];
    }

    /// `vp9_get_qindex`.
    pub fn qindex(&self, seg: usize, base: i32) -> i32 {
        if self.active(seg, SEG_LVL_ALT_Q) {
            let d = self.data(seg, SEG_LVL_ALT_Q);
            let q = if self.abs_delta { d } else { base + d };
            q.clamp(0, 255)
        } else {
            base
        }
    }
}

/// `struct loopfilter` (the persistent part).
#[derive(Clone, Default)]
pub struct LoopFilterParams {
    pub filter_level: u8,
    pub sharpness: u8,
    pub mode_ref_delta_enabled: bool,
    pub ref_deltas: [i8; 4],
    pub mode_deltas: [i8; 2],
}

impl LoopFilterParams {
    fn set_defaults(&mut self) {
        self.mode_ref_delta_enabled = true;
        self.ref_deltas = [1, 0, -1, -1];
        self.mode_deltas = [0, 0];
    }
}

/// Per-frame values the rest of the decode needs.
#[derive(Clone, Default)]
pub struct FrameHeader {
    /// `Some(slot)` for a show-existing-frame header.
    pub show_existing: Option<usize>,
    pub refresh_frame_flags: u8,
    /// Reference slot for LAST, GOLDEN, ALTREF.
    pub ref_slots: [usize; 3],
    pub header_size: usize,
    /// Bytes consumed by the uncompressed header.
    pub uncompressed_size: usize,
}

impl State {
    /// `vp9_setup_past_independence`.
    pub(super) fn setup_past_independence(&mut self) {
        self.seg.clear_features();
        self.seg.abs_delta = false;
        let n = (self.mi_rows * self.mi_cols) as usize;
        for m in self.seg_maps.iter_mut() {
            let n = n.min(m.len());
            m[..n].fill(0);
        }
        self.lf.set_defaults();
        self.fc = FrameContext::defaults();
        if self.key_frame || self.error_resilient || self.reset_frame_context == 3 {
            for c in self.frame_contexts.iter_mut() {
                *c = self.fc.clone();
            }
        } else if self.reset_frame_context == 2 {
            self.frame_contexts[self.frame_context_idx] = self.fc.clone();
        }
        self.sign_bias = [false; 4];
        self.frame_context_idx = 0;
    }

    fn read_frame_size(rb: &mut BitReader) -> Result<(u32, u32), DecodeError> {
        let w = rb.literal(16)? + 1;
        let h = rb.literal(16)? + 1;
        Ok((w, h))
    }

    fn read_render_size(rb: &mut BitReader) -> Result<(), DecodeError> {
        if rb.bit()? != 0 {
            Self::read_frame_size(rb)?;
        }
        Ok(())
    }

    /// A frame size within [`MAX_DIM`] per side and the decoder's pixel
    /// limit, checked before anything is sized from it.
    fn check_size(&self, width: u32, height: u32) -> Result<(), DecodeError> {
        let pixels = u64::from(width) * u64::from(height);
        if width > MAX_DIM || height > MAX_DIM || pixels > self.max_frame_pixels {
            return Err(DecodeError::TooLarge);
        }
        Ok(())
    }

    /// `resize_context_buffers`: geometry and segmentation maps.
    fn resize_context(&mut self, width: u32, height: u32) -> Result<(), DecodeError> {
        self.check_size(width, height)?;
        if self.width != width || self.height != height {
            self.mi_cols = width.div_ceil(8);
            self.mi_rows = height.div_ceil(8);
            let n = (self.mi_rows * self.mi_cols) as usize;
            if self.seg_maps[0].len() < n {
                self.seg_maps = [vec![0; n], vec![0; n]];
                self.seg_cur = 0;
            } else {
                // vp9_init_context_buffers zeroes the last-frame map.
                let last = 1 - self.seg_cur;
                self.seg_maps[last][..n].fill(0);
            }
            self.width = width;
            self.height = height;
        }
        Ok(())
    }

    /// `read_bitdepth_colorspace_sampling` for profile 0.
    fn read_color_config(rb: &mut BitReader) -> Result<(), DecodeError> {
        let color_space = rb.literal(3)?;
        if color_space == 7 {
            // VPX_CS_SRGB
            return Err(DecodeError::Unsupported("4:4:4 (sRGB) in profile 0"));
        }
        rb.bit()?; // color_range
        Ok(())
    }

    /// `read_uncompressed_header`.
    pub(super) fn read_uncompressed_header(
        &mut self,
        data: &[u8],
    ) -> Result<FrameHeader, DecodeError> {
        let mut rb = BitReader::new(data);
        let mut hdr = FrameHeader::default();
        self.last_frame_key = self.key_frame;
        self.last_intra_only = self.intra_only;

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
        self.show_existing = rb.bit()? != 0;
        if self.show_existing {
            let slot = rb.literal(3)? as usize;
            if self.refs[slot].is_none() {
                return Err(DecodeError::Corrupt("show_existing_frame of an empty slot"));
            }
            hdr.show_existing = Some(slot);
            hdr.refresh_frame_flags = 0;
            self.lf.filter_level = 0;
            self.show_frame = true;
            hdr.uncompressed_size = rb.bytes_read();
            return Ok(hdr);
        }

        self.key_frame = rb.bit()? == 0;
        self.show_frame = rb.bit()? != 0;
        self.error_resilient = rb.bit()? != 0;

        if self.key_frame {
            if rb.literal(24)? != 0x49_83_42 {
                return Err(DecodeError::Corrupt("invalid frame sync code"));
            }
            Self::read_color_config(&mut rb)?;
            hdr.refresh_frame_flags = 0xff;
            let (w, h) = Self::read_frame_size(&mut rb)?;
            self.resize_context(w, h)?;
            Self::read_render_size(&mut rb)?;
            if self.need_resync {
                self.refs = Default::default();
                self.need_resync = false;
            }
        } else {
            self.intra_only = if self.show_frame {
                false
            } else {
                rb.bit()? != 0
            };
            self.reset_frame_context = if self.error_resilient {
                0
            } else {
                rb.literal(2)? as u8
            };
            if self.intra_only {
                if rb.literal(24)? != 0x49_83_42 {
                    return Err(DecodeError::Corrupt("invalid frame sync code"));
                }
                hdr.refresh_frame_flags = rb.literal(8)? as u8;
                let (w, h) = Self::read_frame_size(&mut rb)?;
                self.resize_context(w, h)?;
                Self::read_render_size(&mut rb)?;
                if self.need_resync {
                    self.refs = Default::default();
                    self.need_resync = false;
                }
            } else if !self.need_resync {
                hdr.refresh_frame_flags = rb.literal(8)? as u8;
                for i in 0..3 {
                    hdr.ref_slots[i] = rb.literal(3)? as usize;
                    self.sign_bias[1 + i] = rb.bit()? != 0;
                }
                // setup_frame_size_with_refs
                let mut found = None;
                for i in 0..3 {
                    if rb.bit()? != 0 {
                        match &self.refs[hdr.ref_slots[i]] {
                            Some(f) => {
                                found = Some((f.crop_width, f.crop_height));
                                break;
                            }
                            None => {
                                return Err(DecodeError::Corrupt(
                                    "frame size from an empty reference",
                                ))
                            }
                        }
                    }
                }
                let (w, h) = match found {
                    Some(d) => d,
                    None => Self::read_frame_size(&mut rb)?,
                };
                self.check_size(w, h)?;
                let mut has_valid = false;
                for i in 0..3 {
                    if let Some(f) = &self.refs[hdr.ref_slots[i]] {
                        has_valid |= valid_ref_frame_size(f.crop_width, f.crop_height, w, h);
                    }
                }
                if !has_valid {
                    return Err(DecodeError::Corrupt("referenced frame has invalid size"));
                }
                for i in 0..3 {
                    if self.refs[hdr.ref_slots[i]].is_none() {
                        return Err(DecodeError::Corrupt("reference slot is empty"));
                    }
                }
                self.resize_context(w, h)?;
                Self::read_render_size(&mut rb)?;
                self.allow_hp = rb.bit()? != 0;
                self.interp_filter = if rb.bit()? != 0 {
                    SWITCHABLE
                } else {
                    LITERAL_TO_FILTER[rb.literal(2)? as usize]
                };
            }
        }

        if self.need_resync {
            return Err(DecodeError::Corrupt(
                "keyframe or intra-only frame required",
            ));
        }

        if !self.error_resilient {
            self.refresh_frame_context = rb.bit()? != 0;
            self.frame_parallel = rb.bit()? != 0;
        } else {
            self.refresh_frame_context = false;
            self.frame_parallel = true;
        }
        self.frame_context_idx = rb.literal(2)? as usize;

        if self.key_frame || self.intra_only || self.error_resilient {
            self.setup_past_independence();
        }

        // setup_loopfilter
        self.lf.filter_level = rb.literal(6)? as u8;
        self.lf.sharpness = rb.literal(3)? as u8;
        self.lf.mode_ref_delta_enabled = rb.bit()? != 0;
        if self.lf.mode_ref_delta_enabled && rb.bit()? != 0 {
            for i in 0..4 {
                if rb.bit()? != 0 {
                    self.lf.ref_deltas[i] = rb.signed_literal(6)? as i8;
                }
            }
            for i in 0..2 {
                if rb.bit()? != 0 {
                    self.lf.mode_deltas[i] = rb.signed_literal(6)? as i8;
                }
            }
        }

        // setup_quantization
        self.base_qindex = rb.literal(8)? as i32;
        let mut delta_q = || -> Result<i32, DecodeError> {
            Ok(if rb.bit()? != 0 {
                rb.signed_literal(4)?
            } else {
                0
            })
        };
        self.y_dc_delta_q = delta_q()?;
        self.uv_dc_delta_q = delta_q()?;
        self.uv_ac_delta_q = delta_q()?;
        self.lossless = self.base_qindex == 0
            && self.y_dc_delta_q == 0
            && self.uv_dc_delta_q == 0
            && self.uv_ac_delta_q == 0;

        // setup_segmentation
        let seg = &mut self.seg;
        seg.update_map = false;
        seg.update_data = false;
        seg.enabled = rb.bit()? != 0;
        if seg.enabled {
            seg.update_map = rb.bit()? != 0;
            if seg.update_map {
                for i in 0..7 {
                    seg.tree_probs[i] = if rb.bit()? != 0 {
                        rb.literal(8)? as u8
                    } else {
                        255
                    };
                }
                seg.temporal_update = rb.bit()? != 0;
                if seg.temporal_update {
                    for i in 0..3 {
                        seg.pred_probs[i] = if rb.bit()? != 0 {
                            rb.literal(8)? as u8
                        } else {
                            255
                        };
                    }
                } else {
                    seg.pred_probs = [255; 3];
                }
            }
            seg.update_data = rb.bit()? != 0;
            if seg.update_data {
                seg.abs_delta = rb.bit()? != 0;
                seg.clear_features();
                for i in 0..8 {
                    for j in 0..4 {
                        let mut data = 0i32;
                        if rb.bit()? != 0 {
                            seg.feature_mask[i] |= 1 << j;
                            data = (rb.literal(SEG_FEATURE_BITS[j])? as i32)
                                .min(SEG_FEATURE_DATA_MAX[j]);
                            if SEG_FEATURE_SIGNED[j] && rb.bit()? != 0 {
                                data = -data;
                            }
                        }
                        seg.feature_data[i][j] = data as i16;
                    }
                }
            }
        }

        // setup_tile_info
        let sb64_cols = self.mi_cols.div_ceil(8);
        let mut min_log2 = 0u32;
        while (64u32 << min_log2) < sb64_cols {
            min_log2 += 1;
        }
        let mut max_log2 = 1u32;
        while (sb64_cols >> max_log2) >= 4 {
            max_log2 += 1;
        }
        let max_log2 = max_log2 - 1;
        self.log2_tile_cols = min_log2;
        let mut max_ones = max_log2.saturating_sub(min_log2);
        while max_ones > 0 && rb.bit()? != 0 {
            self.log2_tile_cols += 1;
            max_ones -= 1;
        }
        if self.log2_tile_cols > 6 {
            return Err(DecodeError::Corrupt("invalid number of tile columns"));
        }
        self.log2_tile_rows = rb.bit()?;
        if self.log2_tile_rows != 0 {
            self.log2_tile_rows += rb.bit()?;
        }

        hdr.header_size = rb.literal(16)? as usize;
        if hdr.header_size == 0 {
            return Err(DecodeError::Corrupt("invalid compressed header size"));
        }
        hdr.uncompressed_size = rb.bytes_read();
        Ok(hdr)
    }
}

/// `valid_ref_frame_size`.
pub fn valid_ref_frame_size(ref_w: u32, ref_h: u32, w: u32, h: u32) -> bool {
    2 * w >= ref_w && 2 * h >= ref_h && w <= 16 * ref_w && h <= 16 * ref_h
}
