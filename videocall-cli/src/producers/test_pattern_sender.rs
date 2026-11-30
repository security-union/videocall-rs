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

//! `stream --debug-send-test-pattern`: colour bars with a white bar sweeping
//! across, drawn in code at the configured size, so the pattern works from
//! any working directory and opens no camera.

use crate::producers::camera::since_the_epoch;
use crate::producers::producer::Producer;
use anyhow::Result;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{debug, error};
use videocall_nokhwa::utils::FrameFormat;

use tokio::sync::mpsc::{self, Sender};

use super::camera::CameraConfig;
use super::camera::CameraPacket;
use super::encoder_thread::{encoder_thread, signal_stop, EncoderControl};
use super::{FaultSender, PanicGuard};
pub struct TestPatternSender {
    user_id: String,
    cam_rx: Option<mpsc::Receiver<Option<CameraPacket>>>,
    cam_tx: mpsc::Sender<Option<CameraPacket>>,
    wt_tx: Sender<super::EncodedVideo>,
    quit: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
    config: CameraConfig,
    control: Arc<EncoderControl>,
    faults: Option<FaultSender>,
}

impl TestPatternSender {
    /// Reports a crashed pattern or encoder thread on `faults`.
    pub fn with_faults(mut self, faults: FaultSender) -> Self {
        self.faults = Some(faults);
        self
    }

    /// Shares `control` with the encoder (keyframe requests, rate control).
    pub fn with_control(mut self, control: Arc<EncoderControl>) -> Self {
        self.control = control;
        self
    }

    pub fn from_config(
        config: CameraConfig,
        user_id: String,
        wt_tx: Sender<super::EncodedVideo>,
    ) -> Self {
        let (cam_tx, cam_rx) = mpsc::channel(4);
        let control = Arc::new(EncoderControl::standalone(&config));
        Self {
            user_id,
            cam_rx: Some(cam_rx),
            cam_tx,
            quit: Arc::new(AtomicBool::new(false)),
            handles: vec![],
            control,
            config,
            wt_tx,
            faults: None,
        }
    }

    fn camera_thread(&self) -> Result<JoinHandle<()>> {
        let quit = self.quit.clone();
        let faults = self.faults.clone();
        let cam_tx = self.cam_tx.clone();
        let (width, height) = (self.config.width, self.config.height);
        let interval = Duration::from_millis(1000 / u64::from(self.config.framerate.max(1)));
        Ok(std::thread::spawn(move || {
            let _guard = PanicGuard::new(faults, "test pattern");
            debug!("test pattern: {width}x{height}");
            let mut frame = 0u64;
            while !quit.load(std::sync::atomic::Ordering::Relaxed) {
                // The encoder reads I420 whatever the format says.
                if let Err(e) = cam_tx.try_send(Some(CameraPacket::new(
                    pattern_frame(width, height, frame),
                    FrameFormat::NV12,
                    since_the_epoch().as_millis(),
                ))) {
                    error!("Error sending image: {}", e);
                }
                frame = frame.wrapping_add(1);
                std::thread::sleep(interval);
            }
        }))
    }
}

impl Producer for TestPatternSender {
    fn start(&mut self) -> anyhow::Result<()> {
        self.handles.push(self.camera_thread()?);
        let encoder = encoder_thread(
            self.cam_rx
                .take()
                .ok_or_else(|| anyhow::anyhow!("test pattern already started"))?,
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

    fn stop(&mut self) -> anyhow::Result<()> {
        signal_stop(&self.quit, &self.cam_tx);
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                error!("a test pattern thread panicked");
            }
        }
        Ok(())
    }
}

/// The eight bars of the classic pattern (white, yellow, cyan, green,
/// magenta, red, blue, black at 75 %) as BT.601 limited-range Y, U, V.
const BARS: [(u8, u8, u8); 8] = [
    (180, 128, 128),
    (162, 44, 142),
    (131, 156, 44),
    (112, 72, 58),
    (84, 184, 198),
    (65, 100, 212),
    (35, 212, 114),
    (16, 128, 128),
];

/// Frame `frame` of the pattern as tight I420 (chroma rounded up): the
/// bars, and a white bar one sixteenth of the width that crosses the
/// picture every two seconds at 30 fps, so a viewer can see it move.
pub fn pattern_frame(width: u32, height: u32, frame: u64) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut i420 = vec![0u8; w * h + 2 * cw * ch];
    if w == 0 || h == 0 {
        return i420;
    }
    let sweep = (w / 16).max(1);
    let at = (frame as usize * w / 60) % w;
    let bar = |x: usize| BARS[(x * BARS.len() / w).min(BARS.len() - 1)];
    let lit = |x: usize| (x + w - at) % w < sweep;
    let (y_plane, chroma) = i420.split_at_mut(w * h);
    let (u_plane, v_plane) = chroma.split_at_mut(cw * ch);
    for row in y_plane.chunks_exact_mut(w) {
        for (x, luma) in row.iter_mut().enumerate() {
            *luma = if lit(x) { 235 } else { bar(x).0 };
        }
    }
    for (u_row, v_row) in u_plane
        .chunks_exact_mut(cw)
        .zip(v_plane.chunks_exact_mut(cw))
    {
        for (cx, (u, v)) in u_row.iter_mut().zip(v_row.iter_mut()).enumerate() {
            let x = (cx * 2).min(w - 1);
            (*u, *v) = if lit(x) {
                (128, 128)
            } else {
                let (_, bar_u, bar_v) = bar(x);
                (bar_u, bar_v)
            };
        }
    }
    i420
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_args::IndexKind;

    fn config(width: u32, height: u32) -> CameraConfig {
        CameraConfig {
            width,
            height,
            framerate: 30,
            video_device_index: IndexKind::Index(0),
            frame_format: FrameFormat::NV12,
            bitrate_kbps: 200,
            cpu_used: 8,
        }
    }

    /// Tight I420 at any even size, and a picture that moves.
    #[test]
    fn the_pattern_is_i420_and_moves() {
        for (w, h) in [(64, 36), (640, 360), (1280, 720)] {
            let first = pattern_frame(w, h, 0);
            assert_eq!(first.len(), (w * h * 3 / 2) as usize, "{w}x{h}");
            assert_ne!(first, pattern_frame(w, h, 10), "{w}x{h} moves");
        }
    }

    /// Starts, sends encoded video and stops, with no file anywhere.
    #[test]
    fn the_sender_streams_without_any_file() {
        let (wt_tx, mut wt_rx) = mpsc::channel(16);
        let mut sender = TestPatternSender::from_config(config(64, 36), "me@x".into(), wt_tx);
        sender.start().expect("starts");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let packet = loop {
            if let Ok(packet) = wt_rx.try_recv() {
                break Some(packet);
            }
            if std::time::Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        sender.stop().expect("stops");
        assert!(packet.is_some_and(|frame| !frame.bytes.is_empty()));
    }
}
