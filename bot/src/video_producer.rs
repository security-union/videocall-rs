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

use crate::gif_clip::GifClip;
use crate::send_drops::DropLog;
use crate::video_encoder::VideoEncoderBuilder;
use image::imageops::FilterType;
use image::{ImageBuffer, ImageReader, Rgb};
use protobuf::Message;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::Sender;
use tracing::{debug, error, info, trace, warn};
use videocall_types::protos::media_packet::media_packet::MediaType;
use videocall_types::protos::media_packet::{MediaPacket, VideoCodec, VideoMetadata};
use videocall_types::protos::packet_wrapper::packet_wrapper::PacketType;
use videocall_types::protos::packet_wrapper::PacketWrapper;

/// Width of every bot's video.
pub const VIDEO_WIDTH: u32 = 1280;
/// Height of every bot's video.
pub const VIDEO_HEIGHT: u32 = 720;

/// Where a bot's frames come from.
pub enum VideoSource {
    /// `output_120.jpg` to `output_124.jpg` in this directory, one per tick.
    JpegSequence(String),
    /// A decoded GIF, played at its own frame delays.
    Clip(Arc<GifClip>),
}

/// Encoder settings for one bot.
#[derive(Clone, Copy, Debug)]
pub struct VideoSettings {
    pub fps: u32,
    pub bitrate_kbps: u32,
}

/// The frames the encode loop reads from.
enum Frames {
    Cycle(Vec<Vec<u8>>),
    Clip(Arc<GifClip>),
}

impl Frames {
    fn at_tick(&self, tick: u64, fps: u32) -> &[u8] {
        match self {
            Frames::Cycle(frames) => &frames[(tick % frames.len() as u64) as usize],
            Frames::Clip(clip) => clip.frame_at_tick(tick, fps),
        }
    }
}

pub struct VideoProducer {
    #[allow(dead_code)]
    user_id: String,
    quit: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl VideoProducer {
    /// Starts a thread that encodes `source` at `settings` and queues the
    /// packets on `packet_sender`.
    pub fn new(
        user_id: String,
        source: VideoSource,
        settings: VideoSettings,
        packet_sender: Sender<Vec<u8>>,
    ) -> anyhow::Result<Self> {
        let quit = Arc::new(AtomicBool::new(false));
        let quit_clone = quit.clone();
        let user_id_clone = user_id.clone();

        let handle = thread::spawn(move || {
            if let Err(e) =
                Self::video_loop(user_id_clone, source, settings, packet_sender, quit_clone)
            {
                error!("Video producer error: {}", e);
            }
        });

        Ok(VideoProducer {
            user_id,
            quit,
            handle: Some(handle),
        })
    }

    fn load_jpeg_sequence(image_dir: &str) -> anyhow::Result<Vec<Vec<u8>>> {
        let mut frames = Vec::new();
        for i in 120..125 {
            let path = format!("{image_dir}/output_{i}.jpg");
            match std::fs::read(&path) {
                Ok(img_data) => {
                    let img = ImageReader::new(std::io::Cursor::new(img_data))
                        .with_guessed_format()?
                        .decode()?;

                    // Resize and convert to I420 format
                    let img = img.resize_exact(VIDEO_WIDTH, VIDEO_HEIGHT, FilterType::Nearest);
                    let img = img.to_rgb8();
                    frames.push(rgb_to_i420(&img));
                    debug!("Loaded frame: {}", path);
                }
                Err(e) => {
                    warn!("Failed to load frame {}: {}", path, e);
                }
            }
        }

        if frames.is_empty() {
            return Err(anyhow::anyhow!("No frames loaded from {image_dir}"));
        }
        Ok(frames)
    }

    fn video_loop(
        user_id: String,
        source: VideoSource,
        settings: VideoSettings,
        packet_sender: Sender<Vec<u8>>,
        quit: Arc<AtomicBool>,
    ) -> anyhow::Result<()> {
        let width = VIDEO_WIDTH;
        let height = VIDEO_HEIGHT;
        let framerate = settings.fps;
        let packet_interval = Duration::from_secs(1) / framerate;

        info!(
            "Video producer started for {} ({}x{} @ {}fps, {} kbps)",
            user_id, width, height, framerate, settings.bitrate_kbps
        );

        let frames = match source {
            VideoSource::JpegSequence(image_dir) => {
                Frames::Cycle(Self::load_jpeg_sequence(&image_dir)?)
            }
            VideoSource::Clip(clip) => Frames::Clip(clip),
        };

        let mut video_encoder = VideoEncoderBuilder::new(framerate, 5) // cpu_used=5
            .set_resolution(width, height)
            .build()?;
        video_encoder.update_bitrate_kbps(settings.bitrate_kbps)?;

        let mut drops = DropLog::new("video", &user_id);
        let mut sequence = 0u64;
        let mut next_tick = Instant::now();

        loop {
            if quit.load(Ordering::Relaxed) {
                info!("Video producer stopping for {}", user_id);
                break;
            }

            let frame_data = frames.at_tick(sequence, framerate);

            // Encode to VP9 (exactly same as videocall-cli)
            let frames_result = video_encoder.encode(sequence as i64, frame_data)?;

            // Send each encoded frame (exactly same as videocall-cli)
            for frame in frames_result {
                let media_packet = MediaPacket {
                    media_type: MediaType::VIDEO.into(),
                    data: frame.data.to_vec(),
                    user_id: user_id.clone().into_bytes(),
                    frame_type: if frame.key { "key" } else { "delta" }.to_string(),
                    timestamp: get_timestamp_ms(),
                    duration: (1000.0 / framerate as f64),
                    video_metadata: Some(VideoMetadata {
                        sequence,
                        codec: VideoCodec::VP9_PROFILE0_LEVEL10_8BIT.into(),
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                };

                // Wrap in packet wrapper
                let packet_wrapper = PacketWrapper {
                    packet_type: PacketType::MEDIA.into(),
                    user_id: user_id.clone().into_bytes(),
                    data: media_packet.write_to_bytes()?,
                    ..Default::default()
                };

                // Send packet
                let packet_data = packet_wrapper.write_to_bytes()?;
                if let Err(e) = packet_sender.try_send(packet_data) {
                    drops.record(&e);
                } else {
                    trace!(
                        "Sent VP9 frame {} ({} bytes, {}) for {}",
                        sequence,
                        frame.data.len(),
                        if frame.key { "key" } else { "delta" },
                        user_id
                    );
                }
            }

            sequence += 1;

            // Sleep to the next tick of the fixed frame clock. When encoding
            // falls behind, the clock restarts from now instead of bursting.
            next_tick += packet_interval;
            let now = Instant::now();
            if next_tick > now {
                thread::sleep(next_tick - now);
            } else {
                next_tick = now;
            }
        }

        Ok(())
    }

    pub fn stop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for VideoProducer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Converts an RGB image to I420 (same as videocall-cli).
pub(crate) fn rgb_to_i420(image: &ImageBuffer<Rgb<u8>, Vec<u8>>) -> Vec<u8> {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let mut i420_data = vec![0u8; width * height * 3 / 2];

    let rgb = image.as_raw();
    let (y_plane, uv_planes) = i420_data.split_at_mut(width * height);
    let (u_plane, v_plane) = uv_planes.split_at_mut(width * height / 4);

    for y in 0..height {
        for x in 0..width {
            let rgb_index = (y * width + x) * 3;
            let r = rgb[rgb_index] as f32;
            let g = rgb[rgb_index + 1] as f32;
            let b = rgb[rgb_index + 2] as f32;

            // Calculate Y, U, V components
            let y_value = (0.257 * r + 0.504 * g + 0.098 * b + 16.0).round() as u8;
            let u_value = (-0.148 * r - 0.291 * g + 0.439 * b + 128.0).round() as u8;
            let v_value = (0.439 * r - 0.368 * g - 0.071 * b + 128.0).round() as u8;

            y_plane[y * width + x] = y_value;

            if y % 2 == 0 && x % 2 == 0 {
                let uv_index = (y / 2) * (width / 2) + (x / 2);
                u_plane[uv_index] = u_value;
                v_plane[uv_index] = v_value;
            }
        }
    }

    i420_data
}

fn get_timestamp_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64
}
