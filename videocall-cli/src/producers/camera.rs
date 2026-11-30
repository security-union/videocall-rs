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

use crate::cli_args::IndexKind;
use crate::video_encoder::Frame;
use anyhow::Result;
use protobuf::Message;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::{self, Sender};
use tracing::{debug, error, info};
use videocall_nokhwa::pixel_format::I420Format;
use videocall_nokhwa::utils::RequestedFormat;
use videocall_nokhwa::utils::RequestedFormatType;
use videocall_nokhwa::{
    utils::{ApiBackend, CameraFormat, CameraIndex, FrameFormat},
    Camera,
};

use videocall_types::protos::media_packet::media_packet::MediaType;
use videocall_types::protos::media_packet::{MediaPacket, VideoCodec, VideoMetadata};
use videocall_types::protos::packet_wrapper::{packet_wrapper::PacketType, PacketWrapper};

use super::encoder_thread::{encoder_thread, signal_stop, EncoderControl};
use super::producer::Producer;
use super::{FaultSender, PanicGuard};

pub struct CameraPacket {
    pub data: Vec<u8>,
    pub _format: FrameFormat,
    pub age: u128,
}

impl CameraPacket {
    pub fn new(data: Vec<u8>, format: FrameFormat, age: u128) -> CameraPacket {
        CameraPacket {
            data,
            _format: format,
            age,
        }
    }
}

/// The packet for one encoded camera chunk, numbered `sequence` (assigned at
/// the hand-off, so the viewers' rate control sees a gap only for a chunk
/// lost after it was handed off).
pub fn transform_video_chunk(frame: &Frame, sequence: u64, user_id: &str) -> PacketWrapper {
    let frame_type = if frame.key {
        "key".to_string()
    } else {
        "delta".to_string()
    };
    let user_id_bytes = user_id.as_bytes();
    let media_packet: MediaPacket = MediaPacket {
        data: frame.data.to_vec(),
        frame_type,
        user_id: user_id_bytes.to_vec(),
        media_type: MediaType::VIDEO.into(),
        timestamp: since_the_epoch().as_micros() as f64,
        video_metadata: Some(VideoMetadata {
            sequence,
            codec: VideoCodec::VP9_PROFILE0_LEVEL10_8BIT.into(),
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    let data = media_packet.write_to_bytes().unwrap_or_default();
    PacketWrapper {
        data,
        user_id: user_id_bytes.to_vec(),
        packet_type: PacketType::MEDIA.into(),
        ..Default::default()
    }
}

pub static THRESHOLD_MILLIS: u128 = 1000;

pub fn since_the_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
pub struct CameraConfig {
    pub width: u32,
    pub height: u32,
    pub framerate: u32,
    pub video_device_index: IndexKind,
    pub frame_format: FrameFormat,
    pub bitrate_kbps: u32,
    pub cpu_used: u8,
}

/// What to try when the camera refuses the requested format.
pub const CAMERA_HINT: &str = "Run `videocall-cli info --list-formats <camera-index>` to see the \
     resolutions, frame formats, and frame rates this camera supports.";

/// How long `start` waits for the camera to open and stream.
const CAMERA_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Raw frames queued between the camera and the encoder. A few frames
/// absorb encoder jitter; more would only add latency (and at 720p each
/// one is 1.4 MB).
const FRAME_QUEUE: usize = 4;

/// Camera capture plus VP9 encoding on two threads. One daemon runs once:
/// after [`Producer::stop`], build a new one to start the camera again.
pub struct CameraDaemon {
    config: CameraConfig,
    user_id: String,
    cam_rx: Option<mpsc::Receiver<Option<CameraPacket>>>,
    cam_tx: mpsc::Sender<Option<CameraPacket>>,
    wt_tx: Sender<super::EncodedVideo>,
    quit: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
    control: Arc<EncoderControl>,
    faults: Option<FaultSender>,
}

impl Producer for CameraDaemon {
    fn start(&mut self) -> Result<()> {
        let Some(cam_rx) = self.cam_rx.take() else {
            anyhow::bail!("camera daemon already started; create a new one to restart");
        };
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let camera = self.camera_thread(ready_tx)?;
        // Returns once the camera streams, or with why it could not.
        match ready_rx.recv_timeout(CAMERA_OPEN_TIMEOUT) {
            Ok(Ok(())) => self.handles.push(camera),
            Ok(Err(reason)) => {
                let _ = camera.join();
                anyhow::bail!(reason);
            }
            // The thread ended without answering (it panicked).
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = camera.join();
                anyhow::bail!("the camera thread stopped while opening");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                signal_stop(&self.quit, &self.cam_tx);
                self.handles.push(camera);
                anyhow::bail!("the camera did not open within {CAMERA_OPEN_TIMEOUT:?}");
            }
        }
        let encoder = encoder_thread(
            cam_rx,
            self.wt_tx.clone(),
            self.quit.clone(),
            self.config.clone(),
            self.user_id.clone(),
            self.control.clone(),
            self.faults.clone(),
        );
        self.handles.push(encoder);
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        signal_stop(&self.quit, &self.cam_tx);
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                error!("a camera thread panicked");
            }
        }
        Ok(())
    }
}

impl Drop for CameraDaemon {
    fn drop(&mut self) {
        // Threads that are still running wind down on their own.
        signal_stop(&self.quit, &self.cam_tx);
    }
}

impl CameraDaemon {
    pub fn from_config(
        config: CameraConfig,
        user_id: String,
        wt_tx: Sender<super::EncodedVideo>,
    ) -> CameraDaemon {
        let (cam_tx, cam_rx) = mpsc::channel(FRAME_QUEUE);
        let control = Arc::new(EncoderControl::standalone(&config));
        CameraDaemon {
            config,
            user_id,
            cam_rx: Some(cam_rx),
            cam_tx,
            quit: Arc::new(AtomicBool::new(false)),
            handles: vec![],
            wt_tx,
            control,
            faults: None,
        }
    }

    /// Shares `control` with the encoder (keyframe requests, rate control).
    pub fn with_control(mut self, control: Arc<EncoderControl>) -> Self {
        self.control = control;
        self
    }

    /// Reports a camera that fails while streaming, or a crashed capture or
    /// encoder thread, on `faults`. Without it such a failure is only
    /// logged (and the stream stops).
    pub fn with_faults(mut self, faults: FaultSender) -> Self {
        self.faults = Some(faults);
        self
    }

    /// The capture thread. It answers on `ready` once the stream is open
    /// (or with why it is not); failures after that go to `faults`.
    fn camera_thread(&self, ready: SyncSender<Result<(), String>>) -> Result<JoinHandle<()>> {
        let devices = videocall_nokhwa::query(ApiBackend::Auto)?;
        for (i, camera_info) in devices.iter().enumerate() {
            info!("AVAILABLE CAMERA DEVICE INDEX {}: {:?}", i, camera_info);
        }
        let cam_tx = self.cam_tx.clone();
        let width = self.config.width;
        let height = self.config.height;
        let framerate = self.config.framerate.max(1);
        let frame_format = self.config.frame_format;
        let video_device_index = match &self.config.video_device_index {
            IndexKind::String(s) => CameraIndex::String(s.clone()),
            IndexKind::Index(i) => CameraIndex::Index(*i),
        };
        let quit = self.quit.clone();
        let faults = self.faults.clone();
        let guard_faults = faults.clone();
        let ready_ok = ready.clone();
        // Before the stream is open: `start` answers with why.
        let fail_open = move |context: &str, error: &dyn std::fmt::Display| {
            error!("{context}: {error}");
            let _ = ready.send(Err(format!("{context}: {error}")));
        };
        // After: the capture actor hears of it.
        let fail = move |context: &str, error: &dyn std::fmt::Display| {
            error!("{context}: {error}");
            if let Some(faults) = &faults {
                faults.report(format!("{context}: {error}"));
            }
        };
        Ok(std::thread::spawn(move || {
            let _guard = PanicGuard::new(guard_faults, "camera");
            debug!("Camera opened... waiting for frames");
            let mut camera = match Camera::new(
                video_device_index,
                RequestedFormat::new::<I420Format>(RequestedFormatType::Exact(
                    CameraFormat::new_from(width, height, frame_format, framerate),
                )),
            ) {
                Ok(camera) => camera,
                Err(e) => return fail_open("Failed to open camera", &e),
            };
            let actual_resolution = camera.resolution();
            if let Err(e) = camera.open_stream() {
                return fail_open("Failed to start camera stream", &e);
            }
            info!("Requested format: {frame_format:?}");
            info!("Actual stream format: {:?}", camera.frame_format());

            // Allocate buffer for raw data based on actual format
            let Some(size) =
                buffer_size_i420(actual_resolution.width(), actual_resolution.height())
            else {
                return fail_open("Camera resolution is too large", &"size overflow");
            };
            let mut i420_image_buffer = vec![0u8; size as usize];
            let _ = ready_ok.send(Ok(()));

            let frame_time = Duration::from_millis(1000u64 / framerate as u64);
            let mut last_frame_time = Instant::now();
            // A single decode failure can be a transient/malformed frame and
            // shouldn't kill the call; a sustained run means the stream is
            // unusable (e.g. a format/size mismatch), so bail out cleanly.
            let mut consecutive_failures = 0u32;
            const MAX_CONSECUTIVE_FAILURES: u32 = 30;
            loop {
                if quit.load(std::sync::atomic::Ordering::Relaxed) {
                    info!("Quit signal received, exiting frame loop.");
                    return;
                }
                // Pace to the requested frame rate. Sleeping (not spinning)
                // keeps this thread off the CPU between frames.
                let elapsed = last_frame_time.elapsed();
                if elapsed < frame_time {
                    std::thread::sleep(frame_time - elapsed);
                }
                last_frame_time = Instant::now();
                let decoded = camera.frame().map_err(|e| e.to_string()).and_then(|frame| {
                    frame
                        .decode_image_to_buffer::<I420Format>(&mut i420_image_buffer)
                        .map_err(|e| e.to_string())
                });
                if let Err(e) = decoded {
                    consecutive_failures += 1;
                    error!(
                        "Failed to read camera frame (failure {consecutive_failures}/{MAX_CONSECUTIVE_FAILURES}): {e}"
                    );
                    if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        return fail("Camera frame capture failed repeatedly", &e);
                    }
                    continue;
                }
                consecutive_failures = 0;
                // Check if we should quit
                if quit.load(std::sync::atomic::Ordering::Relaxed) {
                    info!("Quit signal received, exiting frame loop.");
                    return;
                }

                // A full queue means the encoder is behind: drop this frame.
                if cam_tx
                    .try_send(Some(CameraPacket::new(
                        i420_image_buffer.clone(),
                        frame_format,
                        since_the_epoch().as_millis(),
                    )))
                    .is_err()
                {
                    debug!("encoder busy, dropping a camera frame");
                }
            }
        }))
    }
}

/// Bytes in a tightly packed I420 frame, or `None` if it would overflow.
pub fn buffer_size_i420(width: u32, height: u32) -> Option<u32> {
    width
        .checked_mul(height)
        .and_then(|y_size| y_size.checked_add(y_size / 2)) // Total size = Y + U + V
}
