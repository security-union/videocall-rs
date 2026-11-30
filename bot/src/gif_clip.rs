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

//! An animated GIF decoded once into I420 frames, fitted to the bot's video
//! size, and played back against the encoder's frame clock.

use crate::video_producer::rgb_to_i420;
use anyhow::{anyhow, bail, Context};
use image::codecs::gif::GifDecoder;
use image::imageops::{self, FilterType};
use image::{AnimationDecoder, ImageDecoder, Limits, RgbImage, RgbaImage};
use std::io::Cursor;
use std::path::Path;

/// Upper bound on the decoded I420 bytes of one clip.
pub const MAX_CLIP_BYTES: usize = 256 * 1024 * 1024;

/// Frame time used when a GIF frame has no delay or a zero delay.
const DEFAULT_FRAME_DELAY_MS: u64 = 100;

/// The first bytes of a Git LFS pointer file.
const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/";

/// A decoded GIF: complete I420 frames and the time at which each one ends.
pub struct GifClip {
    frames: Vec<Vec<u8>>,
    /// `frame_ends_ms[i]` is the end of frame `i`, counted from the clip start.
    frame_ends_ms: Vec<u64>,
}

impl GifClip {
    /// Reads and decodes the GIF at `path`, fitting every frame into
    /// `width` x `height`.
    pub fn load(path: &Path, width: u32, height: u32) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => anyhow!("video file {} not found", path.display()),
            _ => anyhow!("cannot read video file {}: {e}", path.display()),
        })?;
        if bytes.starts_with(LFS_POINTER_PREFIX) {
            bail!(
                "video file {} is a Git LFS pointer, not a GIF: run git lfs pull",
                path.display()
            );
        }
        Self::decode(&bytes, width, height, MAX_CLIP_BYTES)
            .with_context(|| format!("cannot load video file {}", path.display()))
    }

    /// Decodes GIF `bytes` into I420 frames of `width` x `height`, refusing
    /// clips whose frames add up to more than `max_bytes`.
    fn decode(bytes: &[u8], width: u32, height: u32, max_bytes: usize) -> anyhow::Result<Self> {
        let mut decoder = GifDecoder::new(Cursor::new(bytes)).context("not a readable GIF")?;
        // GifDecoder::new starts with no limits; the defaults cap the canvas
        // allocation before any frame is decoded.
        decoder
            .set_limits(Limits::default())
            .context("GIF exceeds the decoder limits")?;

        let frame_bytes = width as usize * height as usize * 3 / 2;
        let mut frames = Vec::new();
        let mut frame_ends_ms = Vec::new();
        let mut elapsed_ms = 0u64;

        // The decoder composites each GIF frame onto the canvas left by the
        // previous one (honouring disposal), so every item is a full image.
        for frame in decoder.into_frames() {
            let frame = frame.context("cannot decode GIF frame")?;
            if (frames.len() + 1) * frame_bytes > max_bytes {
                bail!(
                    "GIF decodes to more than {} MB of video at {width}x{height}",
                    max_bytes / (1024 * 1024)
                );
            }
            let (numer, denom) = frame.delay().numer_denom_ms();
            elapsed_ms += delay_ms(numer, denom);
            frame_ends_ms.push(elapsed_ms);
            frames.push(rgb_to_i420(&letterbox(&frame.into_buffer(), width, height)));
        }

        if frames.is_empty() {
            bail!("GIF has no frames");
        }
        Ok(Self {
            frames,
            frame_ends_ms,
        })
    }

    /// Number of frames in the clip.
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// One loop of the clip, in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        self.frame_ends_ms.last().copied().unwrap_or(0)
    }

    /// The I420 frame on screen at encoder tick `tick` of a `fps` clock.
    pub fn frame_at_tick(&self, tick: u64, fps: u32) -> &[u8] {
        &self.frames[frame_index_at_tick(&self.frame_ends_ms, tick, fps)]
    }
}

/// A GIF frame delay in milliseconds, with 100 ms for a missing or zero delay.
fn delay_ms(numer: u32, denom: u32) -> u64 {
    match u64::from(numer).checked_div(u64::from(denom)) {
        Some(ms) if ms > 0 => ms,
        _ => DEFAULT_FRAME_DELAY_MS,
    }
}

/// The index of the frame whose time slot contains encoder tick `tick` on a
/// `fps` clock, looping the clip. Tick `t` sits at `t * 1000 / fps` ms; the
/// comparison is done multiplied through by `fps` so it stays exact.
fn frame_index_at_tick(frame_ends_ms: &[u64], tick: u64, fps: u32) -> usize {
    let fps = u64::from(fps.max(1));
    let total = frame_ends_ms.last().copied().unwrap_or(0);
    if total == 0 {
        return 0;
    }
    let position = tick.wrapping_mul(1000) % (total * fps);
    frame_ends_ms
        .partition_point(|end| end * fps <= position)
        .min(frame_ends_ms.len() - 1)
}

/// Where a `src_w` x `src_h` image lands inside `dst_w` x `dst_h` when scaled
/// as large as it fits without changing its aspect ratio, centred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FitRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

fn fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> FitRect {
    let (sw, sh, dw, dh) = (
        u64::from(src_w.max(1)),
        u64::from(src_h.max(1)),
        u64::from(dst_w),
        u64::from(dst_h),
    );
    // Rounded division: (a + b / 2) / b.
    let (width, height) = if sw * dh >= sh * dw {
        (dw, ((sh * dw + sw / 2) / sw).clamp(1, dh))
    } else {
        (((sw * dh + sh / 2) / sh).clamp(1, dw), dh)
    };
    FitRect {
        x: ((dw - width) / 2) as u32,
        y: ((dh - height) / 2) as u32,
        width: width as u32,
        height: height as u32,
    }
}

/// Scales `frame` with nearest neighbour into a black `width` x `height`
/// canvas, keeping its aspect ratio. Transparent pixels become black.
fn letterbox(frame: &RgbaImage, width: u32, height: u32) -> RgbImage {
    let rect = fit_rect(frame.width(), frame.height(), width, height);
    let rgb = RgbImage::from_fn(frame.width(), frame.height(), |x, y| {
        let [r, g, b, a] = frame.get_pixel(x, y).0;
        let over_black = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
        image::Rgb([over_black(r), over_black(g), over_black(b)])
    });
    let scaled = imageops::resize(&rgb, rect.width, rect.height, FilterType::Nearest);
    let mut canvas = RgbImage::new(width, height);
    imageops::replace(&mut canvas, &scaled, i64::from(rect.x), i64::from(rect.y));
    canvas
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::GifEncoder;
    use image::{Delay, Frame, Rgba};

    #[test]
    fn two_frames_of_500ms_hold_15_ticks_each_at_30fps() {
        let ends = [500, 1000];
        let picked: Vec<usize> = (0..60)
            .map(|tick| frame_index_at_tick(&ends, tick, 30))
            .collect();
        let expected: Vec<usize> = [0, 1, 0, 1]
            .iter()
            .flat_map(|&i| std::iter::repeat_n(i, 15))
            .collect();
        assert_eq!(picked, expected);
    }

    #[test]
    fn uneven_delays_follow_wall_time() {
        // 100 ms, 250 ms, 50 ms at 10 fps: ticks are 100 ms apart.
        let ends = [100, 350, 400];
        let picked: Vec<usize> = (0..8)
            .map(|tick| frame_index_at_tick(&ends, tick, 10))
            .collect();
        // Frame 2 (350..400 ms) falls between ticks and is never shown; the
        // clip loops at 400 ms.
        assert_eq!(picked, [0, 1, 1, 1, 0, 1, 1, 1]);
    }

    #[test]
    fn frames_shorter_than_a_tick_are_skipped_not_slowed() {
        // Ten 10 ms frames at 30 fps: the clip still loops every 100 ms.
        let ends: Vec<u64> = (1..=10).map(|i| i * 10).collect();
        assert_eq!(frame_index_at_tick(&ends, 0, 30), 0);
        assert_eq!(frame_index_at_tick(&ends, 1, 30), 3); // 33.3 ms
        assert_eq!(frame_index_at_tick(&ends, 3, 30), 0); // 100 ms, looped
    }

    #[test]
    fn zero_or_missing_delay_uses_100ms() {
        assert_eq!(delay_ms(0, 1), 100);
        assert_eq!(delay_ms(5, 0), 100);
        assert_eq!(delay_ms(70, 1), 70);
        assert_eq!(delay_ms(250, 2), 125);
    }

    #[test]
    fn fit_rect_keeps_aspect_ratio() {
        let rect = |x, y, width, height| FitRect {
            x,
            y,
            width,
            height,
        };
        assert_eq!(fit_rect(64, 36, 1280, 720), rect(0, 0, 1280, 720));
        // 4:3 is pillarboxed.
        assert_eq!(fit_rect(640, 480, 1280, 720), rect(160, 0, 960, 720));
        // Portrait is pillarboxed hard.
        assert_eq!(fit_rect(100, 400, 1280, 720), rect(550, 0, 180, 720));
        // Very wide is letterboxed.
        assert_eq!(fit_rect(400, 100, 1280, 720), rect(0, 200, 1280, 320));
        // A sliver never collapses to zero.
        assert_eq!(fit_rect(10_000, 1, 1280, 720).height, 1);
    }

    #[test]
    fn letterbox_scales_with_nearest_neighbour_on_black() {
        // 2x2: red, green / blue, half-transparent white.
        let src = RgbaImage::from_fn(2, 2, |x, y| match (x, y) {
            (0, 0) => Rgba([255, 0, 0, 255]),
            (1, 0) => Rgba([0, 255, 0, 255]),
            (0, 1) => Rgba([0, 0, 255, 255]),
            _ => Rgba([255, 255, 255, 128]),
        });
        // Square into 8x4: a 4x4 picture with 2 black columns on each side.
        let out = letterbox(&src, 8, 4);
        assert_eq!(out.dimensions(), (8, 4));
        for y in 0..4 {
            for x in [0, 1, 6, 7] {
                assert_eq!(out.get_pixel(x, y).0, [0, 0, 0], "bar at {},{}", x, y);
            }
        }
        assert_eq!(out.get_pixel(2, 0).0, [255, 0, 0]);
        assert_eq!(out.get_pixel(3, 1).0, [255, 0, 0]);
        assert_eq!(out.get_pixel(4, 0).0, [0, 255, 0]);
        assert_eq!(out.get_pixel(2, 3).0, [0, 0, 255]);
        assert_eq!(out.get_pixel(5, 3).0, [128, 128, 128]);
    }

    fn frame(width: u32, height: u32, color: [u8; 4], delay_ms: u32) -> Frame {
        Frame::from_parts(
            RgbaImage::from_pixel(width, height, Rgba(color)),
            0,
            0,
            Delay::from_numer_denom_ms(delay_ms, 1),
        )
    }

    fn encode_gif(frames: Vec<Frame>) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            encoder.encode_frames(frames).expect("encode gif");
        }
        bytes
    }

    /// The Y value `rgb_to_i420` gives a solid colour.
    fn luma(r: f32, g: f32, b: f32) -> u8 {
        (0.257 * r + 0.504 * g + 0.098 * b + 16.0).round() as u8
    }

    #[test]
    fn decodes_every_frame_with_delays_and_full_canvas() {
        // A 4x2 white frame, then a 2x2 frame that covers only the left half,
        // then a frame with no delay.
        let gif = encode_gif(vec![
            frame(4, 2, [255, 255, 255, 255], 500),
            frame(2, 2, [255, 255, 255, 255], 250),
            frame(4, 2, [255, 255, 255, 255], 0),
        ]);
        let clip = GifClip::decode(&gif, 8, 4, MAX_CLIP_BYTES).expect("decode");
        assert_eq!(clip.frame_count(), 3);
        assert_eq!(clip.frame_ends_ms, [500, 750, 850]);
        assert_eq!(clip.duration_ms(), 850);

        let white = luma(255.0, 255.0, 255.0);
        let black = luma(0.0, 0.0, 0.0);
        let y_plane = |i: usize| clip.frames[i][..8 * 4].to_vec();
        assert!(clip.frames.iter().all(|f| f.len() == 8 * 4 * 3 / 2));
        assert!(y_plane(0).iter().all(|&y| y == white));
        // The partial frame is a full canvas: its uncovered right half is
        // cleared (the encoder writes background disposal) and shows black.
        for row in y_plane(1).chunks(8) {
            assert_eq!(
                row,
                [white, white, white, white, black, black, black, black]
            );
        }

        // 30 fps: 500 ms is 15 ticks of frame 0, then frame 1 until 750 ms.
        assert_eq!(clip.frame_at_tick(14, 30), clip.frames[0].as_slice());
        assert_eq!(clip.frame_at_tick(15, 30), clip.frames[1].as_slice());
    }

    #[test]
    fn refuses_clips_over_the_byte_limit() {
        let gif = encode_gif(vec![
            frame(2, 2, [0, 0, 0, 255], 100),
            frame(2, 2, [255, 0, 0, 255], 100),
        ]);
        let one_frame = 8 * 4 * 3 / 2;
        assert!(GifClip::decode(&gif, 8, 4, 2 * one_frame).is_ok());
        let err = GifClip::decode(&gif, 8, 4, 2 * one_frame - 1)
            .err()
            .expect("over the limit");
        assert!(err.to_string().contains("more than"), "{}", err);
    }

    #[test]
    fn load_reports_missing_files_and_lfs_pointers() {
        let dir = std::env::temp_dir().join(format!("bot-gif-clip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let missing = dir.join("missing.gif");
        let err = GifClip::load(&missing, 8, 4).err().expect("missing");
        assert!(err.to_string().contains("not found"), "{}", err);

        let pointer = dir.join("pointer.gif");
        std::fs::write(
            &pointer,
            "version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 1\n",
        )
        .expect("write pointer");
        let err = GifClip::load(&pointer, 8, 4).err().expect("pointer");
        assert!(err.to_string().contains("run git lfs pull"), "{}", err);

        let real = dir.join("real.gif");
        std::fs::write(&real, encode_gif(vec![frame(2, 2, [0, 0, 255, 255], 100)]))
            .expect("write gif");
        assert_eq!(GifClip::load(&real, 8, 4).expect("load").frame_count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_bytes_that_are_not_a_gif() {
        assert!(GifClip::decode(b"not a gif", 8, 4, MAX_CLIP_BYTES).is_err());
    }
}
