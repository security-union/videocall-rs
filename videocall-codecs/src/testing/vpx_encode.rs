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

//! A small raw libvpx VP8/VP9 encoder for tests: produces real bitstreams,
//! including VP9's resolution change without a keyframe (what browsers do
//! when they switch quality tiers), so decoders can be tested against them.

use std::ffi::c_int;
use std::mem::MaybeUninit;

use anyhow::{anyhow, bail, Result};
use vpx_sys::*;

/// Which libvpx encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpxCodec {
    Vp8,
    Vp9,
}

/// One encoded frame.
#[derive(Debug, Clone)]
pub struct VpxPacket {
    pub data: Vec<u8>,
    pub key: bool,
}

/// Encoder settings for [`VpxTestEncoder::with_settings`]. The defaults are
/// what Chrome's WebRTC VP9 encoder uses for a single-layer camera stream:
/// realtime deadline, CBR, no lag, cyclic-refresh AQ.
#[derive(Debug, Clone)]
pub struct VpxSettings {
    /// `VP8E_SET_CPUUSED`.
    pub cpu_used: i32,
    /// Good-quality deadline with a 25-frame lag and alt-ref frames instead of
    /// realtime. Produces hidden frames, superframes and compound prediction.
    pub good_quality: bool,
    /// `VP9E_SET_TILE_COLUMNS` (log2).
    pub tile_columns_log2: i32,
    /// `VP9E_SET_TILE_ROWS` (log2).
    pub tile_rows_log2: i32,
    /// `g_error_resilient`.
    pub error_resilient: bool,
    /// `VP9E_SET_FRAME_PARALLEL_DECODING`.
    pub frame_parallel: bool,
    /// `VP9E_SET_TUNE_CONTENT` = screen.
    pub screen_content: bool,
    /// `VP9E_SET_AQ_MODE` (0 off, 1 variance, 2 complexity, 3 cyclic refresh).
    pub aq_mode: i32,
    /// `VP9E_SET_LOSSLESS`.
    pub lossless: bool,
    /// `rc_target_bitrate` in kbit/s.
    pub bitrate_kbps: u32,
    /// `VP9E_SET_ROI_MAP`: per-segment features over a fixed map. libvpx
    /// applies it only in realtime mode at `cpu_used` 5 or more, and AQ
    /// must be off so it does not replace the segmentation.
    pub roi: Option<RoiSettings>,
}

/// A region-of-interest map for [`VpxSettings::roi`]: segment `i` of eight
/// gets `delta_q[i]`, `delta_lf[i]`, `skip[i]` and `ref_frame[i]` (`-1` for
/// none, 0 intra, 1 last, 2 golden, 3 alt-ref). The map assigns segment
/// `(mi_row / 4 * 3 + mi_col / 4) % segments` to each 8x8 block.
#[derive(Debug, Clone)]
pub struct RoiSettings {
    pub segments: u8,
    pub delta_q: [i32; 8],
    pub delta_lf: [i32; 8],
    pub skip: [i32; 8],
    pub ref_frame: [i32; 8],
}

impl Default for VpxSettings {
    fn default() -> Self {
        Self {
            cpu_used: 7,
            good_quality: false,
            tile_columns_log2: 0,
            tile_rows_log2: 0,
            error_resilient: false,
            frame_parallel: false,
            screen_content: false,
            aq_mode: 3,
            lossless: false,
            bitrate_kbps: 500,
            roi: None,
        }
    }
}

/// A libvpx encoder. Single-threaded, test use only.
pub struct VpxTestEncoder {
    ctx: vpx_codec_ctx_t,
    cfg: vpx_codec_enc_cfg_t,
    width: u32,
    height: u32,
    pts: i64,
    deadline: u64,
}

fn iface(codec: VpxCodec) -> *const vpx_codec_iface_t {
    // SAFETY: plain getters for static interface tables.
    unsafe {
        match codec {
            VpxCodec::Vp8 => vpx_codec_vp8_cx(),
            VpxCodec::Vp9 => vpx_codec_vp9_cx(),
        }
    }
}

impl VpxTestEncoder {
    pub fn new(codec: VpxCodec, width: u32, height: u32) -> Result<Self> {
        // SAFETY: zeroed POD structs filled in by libvpx before use.
        unsafe {
            let mut cfg: vpx_codec_enc_cfg_t = MaybeUninit::zeroed().assume_init();
            if vpx_codec_enc_config_default(iface(codec), &mut cfg, 0) != VPX_CODEC_OK {
                bail!("no default config");
            }
            cfg.g_w = width;
            cfg.g_h = height;
            cfg.g_timebase.num = 1;
            cfg.g_timebase.den = 30;
            cfg.rc_target_bitrate = 300;
            cfg.g_lag_in_frames = 0;
            cfg.kf_mode = vpx_kf_mode::VPX_KF_DISABLED;
            let mut ctx: vpx_codec_ctx_t = MaybeUninit::zeroed().assume_init();
            if vpx_codec_enc_init_ver(
                &mut ctx,
                iface(codec),
                &cfg,
                0,
                VPX_ENCODER_ABI_VERSION as i32,
            ) != VPX_CODEC_OK
            {
                bail!("encoder init failed");
            }
            vpx_codec_control_(&mut ctx, vp8e_enc_control_id::VP8E_SET_CPUUSED as c_int, 8);
            Ok(Self {
                ctx,
                cfg,
                width,
                height,
                pts: 0,
                deadline: VPX_DL_REALTIME as u64,
            })
        }
    }

    /// A VP9 encoder with explicit [`VpxSettings`].
    pub fn with_settings(width: u32, height: u32, s: &VpxSettings) -> Result<Self> {
        Self::with_pass(width, height, s, vpx_enc_pass::VPX_RC_ONE_PASS, &mut [])
    }

    /// Two-pass good-quality encoding, the way `vpxenc --good --passes=2`
    /// works: hidden alt-ref frames, golden overlays and compound prediction.
    pub fn encode_two_pass(
        width: u32,
        height: u32,
        s: &VpxSettings,
        pictures: &[Vec<u8>],
    ) -> Result<Vec<VpxPacket>> {
        let s = VpxSettings {
            good_quality: true,
            ..s.clone()
        };
        let mut stats = Vec::new();
        {
            let mut enc =
                Self::with_pass(width, height, &s, vpx_enc_pass::VPX_RC_FIRST_PASS, &mut [])?;
            for p in pictures {
                enc.encode_raw(p, false, &mut stats)?;
            }
            enc.flush_raw(&mut stats)?;
        }
        let mut enc = Self::with_pass(
            width,
            height,
            &s,
            vpx_enc_pass::VPX_RC_LAST_PASS,
            &mut stats,
        )?;
        let mut out = Vec::new();
        for p in pictures {
            out.extend(enc.encode(p, false)?);
        }
        out.extend(enc.flush()?);
        Ok(out)
    }

    fn with_pass(
        width: u32,
        height: u32,
        s: &VpxSettings,
        pass: vpx_enc_pass,
        stats: &mut [u8],
    ) -> Result<Self> {
        let codec = VpxCodec::Vp9;
        // SAFETY: zeroed POD structs filled in by libvpx before use; every
        // control takes an int by value.
        unsafe {
            let mut cfg: vpx_codec_enc_cfg_t = MaybeUninit::zeroed().assume_init();
            if vpx_codec_enc_config_default(iface(codec), &mut cfg, 0) != VPX_CODEC_OK {
                bail!("no default config");
            }
            cfg.g_w = width;
            cfg.g_h = height;
            cfg.g_timebase.num = 1;
            cfg.g_timebase.den = 30;
            cfg.g_threads = 1;
            cfg.rc_target_bitrate = s.bitrate_kbps;
            cfg.kf_mode = vpx_kf_mode::VPX_KF_DISABLED;
            cfg.g_error_resilient = if s.error_resilient { 1 } else { 0 };
            cfg.g_pass = pass;
            if !stats.is_empty() {
                cfg.rc_twopass_stats_in.buf = stats.as_mut_ptr() as *mut _;
                cfg.rc_twopass_stats_in.sz = stats.len();
            }
            if s.good_quality {
                cfg.g_lag_in_frames = 25;
                cfg.rc_end_usage = vpx_rc_mode::VPX_VBR;
            } else {
                cfg.g_lag_in_frames = 0;
                cfg.rc_end_usage = vpx_rc_mode::VPX_CBR;
                cfg.rc_min_quantizer = 2;
                cfg.rc_max_quantizer = 56;
                cfg.rc_undershoot_pct = 50;
                cfg.rc_overshoot_pct = 50;
                cfg.rc_buf_initial_sz = 500;
                cfg.rc_buf_optimal_sz = 600;
                cfg.rc_buf_sz = 1000;
            }
            let mut ctx: vpx_codec_ctx_t = MaybeUninit::zeroed().assume_init();
            if vpx_codec_enc_init_ver(
                &mut ctx,
                iface(codec),
                &cfg,
                0,
                VPX_ENCODER_ABI_VERSION as i32,
            ) != VPX_CODEC_OK
            {
                bail!("encoder init failed");
            }
            let mut ctl = |id: c_int, v: c_int| -> Result<()> {
                if vpx_codec_control_(&mut ctx, id, v) != VPX_CODEC_OK {
                    bail!("control {id} = {v} failed");
                }
                Ok(())
            };
            ctl(vp8e_enc_control_id::VP8E_SET_CPUUSED as c_int, s.cpu_used)?;
            ctl(
                vp8e_enc_control_id::VP9E_SET_TILE_COLUMNS as c_int,
                s.tile_columns_log2,
            )?;
            ctl(
                vp8e_enc_control_id::VP9E_SET_TILE_ROWS as c_int,
                s.tile_rows_log2,
            )?;
            ctl(
                vp8e_enc_control_id::VP9E_SET_FRAME_PARALLEL_DECODING as c_int,
                s.frame_parallel as c_int,
            )?;
            ctl(vp8e_enc_control_id::VP9E_SET_AQ_MODE as c_int, s.aq_mode)?;
            ctl(
                vp8e_enc_control_id::VP9E_SET_LOSSLESS as c_int,
                s.lossless as c_int,
            )?;
            ctl(
                vp8e_enc_control_id::VP9E_SET_TUNE_CONTENT as c_int,
                s.screen_content as c_int,
            )?;
            if s.good_quality {
                ctl(vp8e_enc_control_id::VP8E_SET_ENABLEAUTOALTREF as c_int, 1)?;
            }
            if let Some(roi) = &s.roi {
                let (cols, rows) = (width.div_ceil(8), height.div_ceil(8));
                let mut map: Vec<u8> = (0..rows)
                    .flat_map(|r| {
                        (0..cols).map(move |c| {
                            ((r / 4 * 3 + c / 4) % u32::from(roi.segments.max(1))) as u8
                        })
                    })
                    .collect();
                let mut m: vpx_roi_map_t = MaybeUninit::zeroed().assume_init();
                m.enabled = 1;
                m.roi_map = map.as_mut_ptr();
                m.rows = rows;
                m.cols = cols;
                m.delta_q = roi.delta_q;
                m.delta_lf = roi.delta_lf;
                m.skip = roi.skip;
                m.ref_frame = roi.ref_frame;
                // libvpx copies the map and the arrays.
                if vpx_codec_control_(
                    &mut ctx,
                    vp8e_enc_control_id::VP9E_SET_ROI_MAP as c_int,
                    &mut m as *mut vpx_roi_map_t,
                ) != VPX_CODEC_OK
                {
                    bail!("VP9E_SET_ROI_MAP failed");
                }
            }
            Ok(Self {
                ctx,
                cfg,
                width,
                height,
                pts: 0,
                deadline: if s.good_quality {
                    VPX_DL_GOOD_QUALITY as u64
                } else {
                    VPX_DL_REALTIME as u64
                },
            })
        }
    }

    /// A two-spatial-layer VP9 SVC encoder (half and full resolution, one
    /// temporal layer, inter-layer prediction on), set up the way WebRTC sets
    /// up libvpx for VP9 SVC. Each packet is a superframe whose top layer is
    /// predicted from the scaled-up base layer.
    pub fn with_svc(width: u32, height: u32, s: &VpxSettings) -> Result<Self> {
        let codec = VpxCodec::Vp9;
        // SAFETY: zeroed POD structs filled in by libvpx before use; the SVC
        // parameter struct outlives the control call that copies it.
        unsafe {
            let mut cfg: vpx_codec_enc_cfg_t = MaybeUninit::zeroed().assume_init();
            if vpx_codec_enc_config_default(iface(codec), &mut cfg, 0) != VPX_CODEC_OK {
                bail!("no default config");
            }
            cfg.g_w = width;
            cfg.g_h = height;
            cfg.g_timebase.num = 1;
            cfg.g_timebase.den = 30;
            cfg.g_threads = 1;
            cfg.g_lag_in_frames = 0;
            cfg.kf_mode = vpx_kf_mode::VPX_KF_DISABLED;
            cfg.rc_end_usage = vpx_rc_mode::VPX_CBR;
            cfg.rc_target_bitrate = s.bitrate_kbps;
            cfg.rc_min_quantizer = 2;
            cfg.rc_max_quantizer = 56;
            cfg.rc_buf_initial_sz = 500;
            cfg.rc_buf_optimal_sz = 600;
            cfg.rc_buf_sz = 1000;
            cfg.g_error_resilient = if s.error_resilient { 1 } else { 0 };
            cfg.ss_number_layers = 2;
            cfg.ts_number_layers = 1;
            cfg.ts_rate_decimator[0] = 1;
            cfg.ts_periodicity = 1;
            cfg.ts_layer_id[0] = 0;
            cfg.layer_target_bitrate[0] = s.bitrate_kbps / 3;
            cfg.layer_target_bitrate[1] = s.bitrate_kbps;
            cfg.ts_target_bitrate[0] = s.bitrate_kbps;
            let mut ctx: vpx_codec_ctx_t = MaybeUninit::zeroed().assume_init();
            if vpx_codec_enc_init_ver(
                &mut ctx,
                iface(codec),
                &cfg,
                0,
                VPX_ENCODER_ABI_VERSION as i32,
            ) != VPX_CODEC_OK
            {
                bail!("svc encoder init failed");
            }
            let mut params: vpx_svc_extra_cfg_t = MaybeUninit::zeroed().assume_init();
            for sl in 0..2 {
                params.max_quantizers[sl] = 56;
                params.min_quantizers[sl] = 2;
                params.scaling_factor_num[sl] = 1;
                params.scaling_factor_den[sl] = if sl == 0 { 2 } else { 1 };
                params.speed_per_layer[sl] = s.cpu_used;
            }
            if vpx_codec_control_(
                &mut ctx,
                vp8e_enc_control_id::VP9E_SET_SVC as c_int,
                1 as c_int,
            ) != VPX_CODEC_OK
            {
                bail!("VP9E_SET_SVC failed");
            }
            if vpx_codec_control_(
                &mut ctx,
                vp8e_enc_control_id::VP9E_SET_SVC_PARAMETERS as c_int,
                &mut params as *mut vpx_svc_extra_cfg_t,
            ) != VPX_CODEC_OK
            {
                bail!("VP9E_SET_SVC_PARAMETERS failed");
            }
            vpx_codec_control_(
                &mut ctx,
                vp8e_enc_control_id::VP8E_SET_CPUUSED as c_int,
                s.cpu_used,
            );
            vpx_codec_control_(
                &mut ctx,
                vp8e_enc_control_id::VP9E_SET_AQ_MODE as c_int,
                s.aq_mode,
            );
            vpx_codec_control_(
                &mut ctx,
                vp8e_enc_control_id::VP9E_SET_SVC_INTER_LAYER_PRED as c_int,
                0 as c_int,
            );
            Ok(Self {
                ctx,
                cfg,
                width,
                height,
                pts: 0,
                deadline: VPX_DL_REALTIME as u64,
            })
        }
    }

    /// Asks an SVC encoder to resync its upper layer, coding the base layer
    /// of the next superframe as an intra-only frame (what WebRTC does when
    /// a receiver needs a spatial layer back).
    pub fn request_intra_only(&mut self) -> Result<()> {
        // SAFETY: the struct outlives the call, which copies it.
        unsafe {
            let mut sync: vpx_svc_spatial_layer_sync_t = MaybeUninit::zeroed().assume_init();
            sync.base_layer_intra_only = 1;
            sync.spatial_layer_sync[1] = 1;
            if vpx_codec_control_(
                &mut self.ctx,
                vp8e_enc_control_id::VP9E_SET_SVC_SPATIAL_LAYER_SYNC as c_int,
                &mut sync as *mut vpx_svc_spatial_layer_sync_t,
            ) != VPX_CODEC_OK
            {
                bail!("VP9E_SET_SVC_SPATIAL_LAYER_SYNC failed");
            }
        }
        Ok(())
    }

    /// First-pass encode: appends the stats packets to `stats`.
    fn encode_raw(&mut self, i420: &[u8], force_key: bool, stats: &mut Vec<u8>) -> Result<()> {
        let _ = self.encode_inner(Some(i420), force_key, Some(stats))?;
        Ok(())
    }

    fn flush_raw(&mut self, stats: &mut Vec<u8>) -> Result<()> {
        loop {
            let before = stats.len();
            self.encode_inner(None, false, Some(stats))?;
            if stats.len() == before {
                return Ok(());
            }
        }
    }

    /// Drains the encoder's lag buffer (good-quality mode) at end of stream.
    pub fn flush(&mut self) -> Result<Vec<VpxPacket>> {
        let mut out = Vec::new();
        loop {
            let got = self.encode_inner(None, false, None)?;
            if got.is_empty() {
                return Ok(out);
            }
            out.extend(got);
        }
    }

    fn drain(&mut self, mut stats: Option<&mut Vec<u8>>) -> Vec<VpxPacket> {
        let mut out = Vec::new();
        // SAFETY: packets returned by libvpx are valid until the next call.
        unsafe {
            let mut iter: vpx_codec_iter_t = std::ptr::null();
            loop {
                let pkt = vpx_codec_get_cx_data(&mut self.ctx, &mut iter);
                if pkt.is_null() {
                    break;
                }
                match (*pkt).kind {
                    vpx_codec_cx_pkt_kind::VPX_CODEC_CX_FRAME_PKT => {
                        let f = &(*pkt).data.frame;
                        out.push(VpxPacket {
                            data: std::slice::from_raw_parts(f.buf as *const u8, f.sz).to_vec(),
                            key: (f.flags & VPX_FRAME_IS_KEY) != 0,
                        });
                    }
                    vpx_codec_cx_pkt_kind::VPX_CODEC_STATS_PKT => {
                        if let Some(st) = stats.as_deref_mut() {
                            let b = &(*pkt).data.twopass_stats;
                            st.extend_from_slice(std::slice::from_raw_parts(
                                b.buf as *const u8,
                                b.sz,
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }
    /// Changes the coded size. VP9 continues without a keyframe (reference
    /// scaling); VP8 starts a new keyframe.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.cfg.g_w = width;
        self.cfg.g_h = height;
        // SAFETY: ctx is initialised; cfg outlives the call.
        let ret = unsafe { vpx_codec_enc_config_set(&mut self.ctx, &self.cfg) };
        if ret != VPX_CODEC_OK {
            bail!("resize to {width}x{height} failed: {ret:?}");
        }
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Encodes one tightly packed I420 picture of the current size.
    pub fn encode(&mut self, i420: &[u8], force_key: bool) -> Result<Vec<VpxPacket>> {
        self.encode_inner(Some(i420), force_key, None)
    }

    /// One `vpx_codec_encode` call (a null image flushes), then drains the
    /// frame packets; first-pass stats packets go to `stats`.
    fn encode_inner(
        &mut self,
        i420: Option<&[u8]>,
        force_key: bool,
        stats: Option<&mut Vec<u8>>,
    ) -> Result<Vec<VpxPacket>> {
        let (w, h) = (self.width as usize, self.height as usize);
        let need = w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
        if i420.is_some_and(|p| p.len() < need) {
            bail!("picture is too small, need {need} bytes");
        }
        let flags = if force_key {
            VPX_EFLAG_FORCE_KF as i64
        } else {
            0
        };
        // SAFETY: the wrapped image borrows `i420`, which outlives the encode
        // call; libvpx copies what it keeps.
        unsafe {
            let mut image: vpx_image_t = MaybeUninit::zeroed().assume_init();
            let img_ptr = match i420 {
                Some(p) => {
                    vpx_img_wrap(
                        &mut image,
                        vpx_img_fmt::VPX_IMG_FMT_I420,
                        self.width,
                        self.height,
                        1,
                        p.as_ptr() as *mut u8,
                    );
                    &image as *const vpx_image_t
                }
                None => std::ptr::null(),
            };
            let ret = vpx_codec_encode(
                &mut self.ctx,
                img_ptr,
                self.pts,
                1,
                flags,
                self.deadline as _,
            );
            if i420.is_some() {
                self.pts += 1;
            }
            if ret != VPX_CODEC_OK {
                return Err(anyhow!("encode failed: {ret:?}"));
            }
        }
        Ok(self.drain(stats))
    }
}

impl Drop for VpxTestEncoder {
    fn drop(&mut self) {
        // SAFETY: initialised in `new`, destroyed once.
        unsafe {
            vpx_codec_destroy(&mut self.ctx);
        }
    }
}

/// A gradient test picture (so decoded output is not trivially flat).
pub fn gradient_i420(width: u32, height: u32, shift: u8) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut out = Vec::with_capacity(w * h + 2 * cw * ch);
    for y in 0..h {
        for x in 0..w {
            out.push(((x + y) as u8).wrapping_add(shift));
        }
    }
    out.extend(std::iter::repeat_n(110u8, cw * ch));
    out.extend(std::iter::repeat_n(150u8, cw * ch));
    out
}
