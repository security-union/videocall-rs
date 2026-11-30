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

//! The camera's rate control: the browser's [`CameraRateController`]
//! (`videocall-rate-control`'s `client` glue), shared between the driver,
//! which feeds it the viewers' reports and the relay's CONGESTION, and the
//! encoder thread, which asks it for a plan on every captured frame.
//!
//! One lives for the whole call, across camera restarts, like the
//! browser's. It is a `Mutex` because the two sides run on different
//! threads; each call holds it for a few microseconds.

use std::sync::{Mutex, MutexGuard};

use tokio::time::Instant;
use videocall_rate_control::client::camera::CameraRateController;

/// The shared controller and the one monotonic clock its times are on.
#[derive(Debug)]
pub struct CameraRate {
    epoch: Instant,
    controller: Mutex<CameraRateController>,
}

impl CameraRate {
    /// A controller capped at `max_kbps` (the `--bitrate-kbps` flag) for a
    /// camera capturing at `camera_fps`, as the browser builds it.
    pub fn new(max_kbps: u32, camera_fps: u32) -> Self {
        Self {
            epoch: Instant::now(),
            controller: Mutex::new(CameraRateController::new(
                f64::from(max_kbps) * 1000.0,
                f64::from(camera_fps.max(1)),
            )),
        }
    }

    /// Milliseconds on the controller's clock. `tokio::time::Instant`, so a
    /// test with paused time controls it; off a runtime it is the plain
    /// monotonic clock.
    pub fn now_ms(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1000.0
    }

    /// The controller, or `None` if a thread panicked while holding it
    /// (then rate control stops and the encoder keeps its last settings).
    pub fn lock(&self) -> Option<MutexGuard<'_, CameraRateController>> {
        self.controller.lock().ok()
    }
}
