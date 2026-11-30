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

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::JoinHandle,
    time::Instant,
};

use crate::{
    producers::camera::{since_the_epoch, transform_video_chunk, CameraPacket, THRESHOLD_MILLIS},
    producers::camera_rate::CameraRate,
    video_encoder::VideoEncoderBuilder,
};
use protobuf::Message;
use tokio::sync::mpsc::{Receiver, Sender};
use tracing::{debug, error, info};
use videocall_rate_control::client::camera::{
    bitrate_change_applies, CameraOutput, FramePlan, HandOff,
};

use super::camera::CameraConfig;
use super::preview::SelfPreview;
use super::{EncodedVideo, FaultSender, PanicGuard};

/// Knobs the call pipeline turns on a running encoder without locking it.
#[derive(Debug)]
pub struct EncoderControl {
    /// Set to make the next frame a keyframe (a peer asked for one, or we
    /// just reconnected). Cleared by the encoder thread.
    pub force_keyframe: AtomicBool,
    /// The camera's rate control, shared with the driver, which feeds it.
    pub rate: Arc<CameraRate>,
    /// The self view the encoder offers frames to. Hidden unless a screen
    /// shows it, so `stream` never pays for it.
    pub preview: Arc<SelfPreview>,
}

impl EncoderControl {
    /// A control around `rate`.
    pub fn new(rate: Arc<CameraRate>) -> Self {
        Self {
            force_keyframe: AtomicBool::new(false),
            rate,
            preview: Arc::new(SelfPreview::default()),
        }
    }

    /// A control with a rate controller of its own, capped at `config`'s
    /// bitrate: for a pipeline nobody feeds reports to (the offline test).
    pub fn standalone(config: &CameraConfig) -> Self {
        Self::new(Arc::new(CameraRate::new(
            config.bitrate_kbps,
            config.framerate,
        )))
    }
}

/// What the encoder was last set to from a plan.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Applied {
    /// The plan's bitrate, bps.
    pub bitrate_bps: u32,
    /// The plan's frame rate.
    pub fps: f64,
}

/// The bitrate to hand the encoder for `plan`, kbps.
///
/// The native encoder's frame rate is fixed at the capture rate
/// (`camera_fps`), and its rate control spends `bitrate / framerate` per
/// frame. The browser sets the encoder's frame rate to the tier's; here the
/// tier's frame rate is honoured by the gate (it encodes only the tier's
/// share of frames), so the bitrate is scaled by `camera_fps / tier fps` to
/// keep the plan's bits per second. Frames skipped to drain a backlog are
/// not compensated, as in the browser: that is what makes the drain.
pub fn encoder_kbps(plan: &FramePlan, camera_fps: f64) -> u32 {
    let scale = if plan.fps > 0.0 && plan.fps < camera_fps {
        camera_fps / plan.fps
    } else {
        1.0
    };
    ((f64::from(plan.bitrate_bps) * scale / 1000.0).round() as u32).max(1)
}

/// Whether `plan` asks for a new encoder setting, the browser's rule: a
/// frame-rate change always, a bitrate change when it is a probe step or a
/// drain ([`bitrate_change_applies`]), never RTT jitter. Resolution is not
/// compared: the native camera keeps its `--resolution`.
pub fn reconfigure(applied: Option<Applied>, plan: &FramePlan) -> bool {
    let Some(applied) = applied else {
        return true;
    };
    applied.fps != plan.fps
        || bitrate_change_applies(
            applied.bitrate_bps,
            plan.bitrate_bps,
            plan.probe_fraction,
            plan.draining,
        )
}

/// Tells a capture pipeline to stop: sets `quit` and wakes the encoder
/// thread with an end-of-stream marker, so it exits even while a frame
/// sender is still alive. If the queue is full the encoder is busy draining
/// it and sees `quit` on the next frame.
pub fn signal_stop(quit: &AtomicBool, cam_tx: &Sender<Option<CameraPacket>>) {
    quit.store(true, Ordering::Relaxed);
    let _ = cam_tx.try_send(None);
}

/// Encodes camera frames from `cam_rx` and queues packets on `wt_tx` until
/// `quit`, an end-of-stream `None`, or every frame sender is gone.
///
/// Every captured frame goes through the camera's rate control first, as in
/// the browser's encode loop: a frame the plan skips is not encoded and
/// takes no sequence number; the plan's bitrate (and tier frame rate, see
/// [`encoder_kbps`]) reaches the encoder; chunks are numbered at the
/// hand-off ([`CameraOutput`]) and each one handed off counts as sent for
/// the quiet-viewer rule.
pub fn encoder_thread(
    mut cam_rx: Receiver<Option<CameraPacket>>,
    wt_tx: Sender<EncodedVideo>,
    quit: Arc<AtomicBool>,
    camera_config: CameraConfig,
    user_id: String,
    control: Arc<EncoderControl>,
    faults: Option<FaultSender>,
) -> JoinHandle<()> {
    let width = camera_config.width;
    let height = camera_config.height;
    std::thread::spawn(move || {
        let _guard = PanicGuard::new(faults.clone(), "video encoder");
        // An encoder that cannot run is a dead capture: say so.
        let died = |reason: String| {
            error!("{reason}");
            if let Some(faults) = &faults {
                faults.report(reason);
            }
        };
        let mut video_encoder =
            match VideoEncoderBuilder::new(camera_config.framerate, camera_config.cpu_used)
                .set_resolution(width, height)
                .build()
            {
                Ok(encoder) => encoder,
                Err(e) => {
                    died(format!("Couldn't create the video encoder: {e:#}"));
                    return;
                }
            };
        if let Err(e) = video_encoder.update_bitrate_kbps(camera_config.bitrate_kbps) {
            error!("Couldn't set the video bitrate: {e:#}");
        }
        let camera_fps = f64::from(camera_config.framerate.max(1));
        let rate = control.rate.clone();
        let mut applied: Option<Applied> = None;
        // Numbered at the hand-off: a refused chunk gives its number back
        // and the stream restarts at a keyframe (see `CameraOutput`).
        let mut output = CameraOutput::default();
        let mut pts = 0;
        let mut dropped: u64 = 0;
        // the video encoder only supports I420 format, so whatever the camera gives us, we need to convert it
        while let Some(Some(packet)) = cam_rx.blocking_recv() {
            if quit.load(Ordering::Relaxed) {
                return;
            }
            let CameraPacket {
                data,
                _format: _,
                age,
            } = packet;

            // If age older than threshold, throw it away.
            let image_age = since_the_epoch().as_millis().saturating_sub(age);
            if image_age > THRESHOLD_MILLIS {
                debug!("throwing away old image with age {} ms", image_age);
                continue;
            }
            // The self view sees every frame the camera gives, before the
            // rate control drops any: it is about framing, not bitrate.
            if let Some(generation) = faults.as_ref().map(FaultSender::generation) {
                control.preview.offer(generation, &data, width, height);
            }
            // The plan for this frame, on its capture time (wall ms).
            let now_ms = rate.now_ms();
            let Some(plan) = rate
                .lock()
                .map(|mut camera| camera.on_camera_frame(now_ms, age as f64))
            else {
                died("camera rate control poisoned; encoder stops".into());
                return;
            };
            if !plan.encode {
                continue;
            }
            if reconfigure(applied, &plan) {
                let kbps = encoder_kbps(&plan, camera_fps);
                match video_encoder.update_bitrate_kbps(kbps) {
                    Ok(()) => {
                        if applied.is_none_or(|a| a.fps != plan.fps) {
                            info!(
                                "camera rate control: {} fps, {kbps} kbps to the encoder",
                                plan.fps
                            );
                        } else {
                            debug!("camera rate control: {kbps} kbps to the encoder");
                        }
                        applied = Some(Applied {
                            bitrate_bps: plan.bitrate_bps,
                            fps: plan.fps,
                        });
                        if let Some(mut camera) = rate.lock() {
                            camera.on_encoder_configured(now_ms);
                        }
                    }
                    Err(e) => error!("Couldn't change the video bitrate: {e:#}"),
                }
            }
            if control.force_keyframe.swap(false, Ordering::Relaxed) {
                video_encoder.force_keyframe();
            }
            let encoding_time = Instant::now();
            let frames = match video_encoder.encode(pts, data.as_slice()) {
                Ok(frames) => frames,
                Err(e) => {
                    error!("Error encoding frame: {:?}", e);
                    continue;
                }
            };
            pts += 1;
            debug!("encoding took {:?}", encoding_time.elapsed());
            for frame in frames {
                let sent_ms = rate.now_ms();
                let (outcome, request_keyframe) = output.hand_off(frame.key, sent_ms, |seq| {
                    let packet_wrapper = transform_video_chunk(&frame, seq, &user_id);
                    let Ok(packet_bytes) = packet_wrapper.write_to_bytes() else {
                        return false;
                    };
                    debug!(
                        "Queueing VIDEO packet: {} bytes, frame_type: {}, sequence: {seq}",
                        packet_bytes.len(),
                        if frame.key { "key" } else { "delta" },
                    );
                    wt_tx
                        .try_send(EncodedVideo {
                            bytes: packet_bytes,
                            key: frame.key,
                        })
                        .is_ok()
                });
                match outcome {
                    // Drives the quiet-viewer signal; skipped and held
                    // frames are not sent, so they do not count.
                    HandOff::Sent => {
                        if let Some(mut camera) = rate.lock() {
                            camera.on_frame_sent(sent_ms);
                        }
                    }
                    HandOff::Refused | HandOff::Held => {
                        // Full while the link is slow or reconnecting:
                        // expected, so count instead of logging every frame.
                        dropped += 1;
                        if dropped.is_power_of_two() {
                            debug!("video queue full: {dropped} frames not sent so far");
                        }
                    }
                }
                if request_keyframe {
                    control.force_keyframe.store(true, Ordering::Relaxed);
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_args::IndexKind;
    use std::time::Duration;
    use videocall_nokhwa::utils::FrameFormat;

    fn config() -> CameraConfig {
        CameraConfig {
            width: 64,
            height: 64,
            framerate: 30,
            video_device_index: IndexKind::Index(0),
            frame_format: FrameFormat::NV12,
            bitrate_kbps: 100,
            cpu_used: 8,
        }
    }

    /// Joins `handle` on a helper thread; true if it finished within `limit`.
    fn joins_within(handle: JoinHandle<()>, limit: Duration) -> bool {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = handle.join();
            let _ = done_tx.send(());
        });
        done_rx.recv_timeout(limit).is_ok()
    }

    fn plan(bitrate_bps: u32, fps: f64, draining: bool) -> FramePlan {
        FramePlan {
            encode: true,
            width: 640,
            height: 360,
            fps,
            bitrate_bps,
            draining,
            probe_fraction: 0.06,
        }
    }

    /// The 15 fps tier on a 30 fps camera: the encoder sees half the frames
    /// at its fixed 30 fps, so it is asked for twice the bits per second to
    /// deliver the plan's rate. A drain is not compensated.
    #[test]
    fn the_tier_frame_rate_scales_the_encoder_bitrate_and_a_drain_does_not() {
        assert_eq!(encoder_kbps(&plan(300_000, 30.0, false), 30.0), 300);
        assert_eq!(encoder_kbps(&plan(280_000, 15.0, false), 30.0), 560);
        assert_eq!(encoder_kbps(&plan(270_000, 15.0, true), 15.0), 270);
        assert_eq!(encoder_kbps(&plan(360_000, 30.0, true), 30.0), 360);
    }

    /// The browser's reconfigure rule minus the resolution: first plan,
    /// frame-rate changes and probe steps apply; jitter does not.
    #[test]
    fn reconfigure_follows_the_browsers_rule() {
        let applied = Some(Applied {
            bitrate_bps: 600_000,
            fps: 30.0,
        });
        assert!(reconfigure(None, &plan(600_000, 30.0, false)));
        assert!(!reconfigure(applied, &plan(600_000, 30.0, false)));
        assert!(!reconfigure(applied, &plan(601_000, 30.0, false)), "jitter");
        assert!(
            reconfigure(applied, &plan(640_000, 30.0, false)),
            "a probe step"
        );
        assert!(reconfigure(applied, &plan(599_000, 30.0, true)), "a drain");
        assert!(
            reconfigure(applied, &plan(600_000, 15.0, false)),
            "a tier rate"
        );
    }

    /// `CameraDaemon::stop` sets `quit` and joins the encoder thread while the
    /// daemon still holds a frame sender and the camera thread has stopped
    /// sending. The encoder must still exit.
    #[test]
    fn encoder_exits_on_stop_while_a_sender_is_alive() {
        let (cam_tx, cam_rx) = tokio::sync::mpsc::channel(100);
        let (wt_tx, _wt_rx) = tokio::sync::mpsc::channel(10);
        let quit = Arc::new(AtomicBool::new(false));
        let control = Arc::new(EncoderControl::standalone(&config()));
        let handle = encoder_thread(
            cam_rx,
            wt_tx,
            quit.clone(),
            config(),
            "me".into(),
            control,
            None,
        );
        signal_stop(&quit, &cam_tx);
        assert!(
            joins_within(handle, Duration::from_secs(3)),
            "encoder thread did not exit after stop"
        );
        drop(cam_tx);
    }
}
