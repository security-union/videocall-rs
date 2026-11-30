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

//! Render rate, capped separately from decode.
//!
//! 15 fps by default, 8 over SSH. Two things lower it. When one draw plus
//! flush takes longer than the frame budget (slow terminal) the rate halves
//! at once. When the bytes a frame writes times the rate exceed the byte
//! budget (generous locally, about 48 KB/s over SSH, where the link is what
//! runs out) the rate drops to what fits. Either way the floor is 2 fps, and
//! the rate climbs back one fps at a time after two seconds of comfortable
//! frames, never past what the bytes allow. When even the floor writes more
//! than the byte budget, the rate cannot help: the frame itself has to
//! cost less, so [`Pacing::take_cheaper`] tells the screen to drop from
//! truecolour to the 256-colour palette: a full 80x24 gradient tile goes
//! from 70 KB to 15 KB (measured in `video_tile`'s tests).

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_FPS: u32 = 15;
pub const SSH_FPS: u32 = 8;
const MIN_FPS: u32 = 2;
/// Terminal bytes per second on a local terminal: high enough that only
/// the draw time limits the rate.
pub const LOCAL_BYTES_PER_SEC: u64 = 8 * 1024 * 1024;
/// Terminal bytes per second over SSH: what a modest uplink carries next to
/// the call itself without queueing keystrokes behind frames.
pub const SSH_BYTES_PER_SEC: u64 = 48 * 1024;

/// A writer that counts the bytes it passes on: what the terminal is sent.
/// The count is shared ([`CountingWriter::counter`]) because the terminal
/// backend keeps its writer to itself.
pub struct CountingWriter<W> {
    inner: W,
    written: Arc<AtomicU64>,
}

impl<W> CountingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            written: Arc::default(),
        }
    }

    /// The running byte count, readable after the writer moved.
    pub fn counter(&self) -> Arc<AtomicU64> {
        self.written.clone()
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Clone, Debug)]
pub struct Pacing {
    max_fps: u32,
    fps: u32,
    good_frames: u32,
    last_draw: Option<Instant>,
    bytes_per_sec: u64,
    /// Bytes per frame, smoothed (a quarter of each new frame), so one full
    /// repaint does not decide the rate alone. `None` before a frame.
    frame_bytes: Option<u64>,
    /// Over the byte budget at the floor rate, not yet acted on.
    cheaper: bool,
    /// Already asked for cheaper frames once.
    asked_cheaper: bool,
}

impl Pacing {
    pub fn new(max_fps: u32, bytes_per_sec: u64) -> Self {
        let max_fps = max_fps.max(MIN_FPS);
        Pacing {
            max_fps,
            fps: max_fps,
            good_frames: 0,
            last_draw: None,
            bytes_per_sec,
            frame_bytes: None,
            cheaper: false,
            asked_cheaper: false,
        }
    }

    /// True once when the floor rate still writes more bytes than the
    /// budget: the screen should make each frame cheaper.
    pub fn take_cheaper(&mut self) -> bool {
        std::mem::take(&mut self.cheaper)
    }

    /// The cap for a session over SSH or not.
    pub fn for_session(ssh: bool) -> Self {
        if ssh {
            Self::new(SSH_FPS, SSH_BYTES_PER_SEC)
        } else {
            Self::new(DEFAULT_FPS, LOCAL_BYTES_PER_SEC)
        }
    }

    /// Pick the cap from the environment: SSH sessions get the lower one.
    pub fn from_env() -> Self {
        Self::for_session(std::env::var_os("SSH_CONNECTION").is_some())
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn period(&self) -> Duration {
        Duration::from_secs(1) / self.fps
    }

    /// The highest rate the byte budget allows at the current frame size.
    fn fps_that_fits(&self) -> u32 {
        match self.frame_bytes {
            Some(bytes) if bytes > 0 => {
                let fits = self.bytes_per_sec / bytes;
                u32::try_from(fits)
                    .unwrap_or(u32::MAX)
                    .clamp(MIN_FPS, self.max_fps)
            }
            _ => self.max_fps,
        }
    }

    /// True when a frame period has passed since the last draw. A 2 ms slack
    /// keeps timer jitter from skipping every other tick.
    pub fn may_draw(&self, now: Instant) -> bool {
        self.last_draw.is_none_or(|t| {
            now.saturating_duration_since(t) + Duration::from_millis(2) >= self.period()
        })
    }

    /// Record a finished draw that took `cost` and wrote `bytes` to the
    /// terminal. Returns true when the rate changed and the frame timer
    /// needs a new period.
    pub fn record(&mut self, started: Instant, cost: Duration, bytes: u64) -> bool {
        self.last_draw = Some(started);
        self.frame_bytes = Some(match self.frame_bytes {
            Some(average) => average - average / 4 + bytes / 4,
            None => bytes,
        });
        let fits = self.fps_that_fits();
        let floor_bytes = self.frame_bytes.unwrap_or(0) * u64::from(MIN_FPS);
        if fits == MIN_FPS && floor_bytes > self.bytes_per_sec && !self.asked_cheaper {
            self.asked_cheaper = true;
            self.cheaper = true;
        }
        if self.fps > fits {
            self.fps = fits;
            self.good_frames = 0;
            return true;
        }
        let budget = self.period();
        if cost > budget && self.fps > MIN_FPS {
            self.fps = (self.fps / 2).max(MIN_FPS);
            self.good_frames = 0;
            return true;
        }
        if cost < budget / 2 {
            self.good_frames += 1;
            if self.fps < fits && self.good_frames >= self.fps * 2 {
                self.fps += 1;
                self.good_frames = 0;
                return true;
            }
        } else {
            self.good_frames = 0;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_on_overrun_and_recovers_slowly() {
        let mut p = Pacing::new(15, LOCAL_BYTES_PER_SEC);
        let t = Instant::now();
        assert!(p.record(t, Duration::from_millis(100), 0));
        assert_eq!(p.fps(), 7);
        assert!(p.record(t, Duration::from_millis(200), 0));
        assert_eq!(p.fps(), 3);
        // 6 good frames at 3 fps = 2 s, then +1.
        for _ in 0..5 {
            assert!(!p.record(t, Duration::from_millis(1), 0));
        }
        assert!(p.record(t, Duration::from_millis(1), 0));
        assert_eq!(p.fps(), 4);
        // Never above the cap.
        for _ in 0..1000 {
            p.record(t, Duration::from_millis(1), 0);
        }
        assert_eq!(p.fps(), 15);
    }

    #[test]
    fn never_below_floor() {
        let mut p = Pacing::new(8, LOCAL_BYTES_PER_SEC);
        let t = Instant::now();
        for _ in 0..10 {
            p.record(t, Duration::from_secs(1), 0);
        }
        assert_eq!(p.fps(), MIN_FPS);
    }

    #[test]
    fn may_draw_waits_a_period() {
        let mut p = Pacing::new(10, LOCAL_BYTES_PER_SEC);
        let t = Instant::now();
        assert!(p.may_draw(t));
        p.record(t, Duration::from_millis(1), 0);
        assert!(!p.may_draw(t + Duration::from_millis(50)));
        assert!(p.may_draw(t + Duration::from_millis(100)));
    }

    const FAST: Duration = Duration::from_millis(1);

    #[test]
    fn over_ssh_the_rate_drops_to_what_the_bytes_allow() {
        let mut p = Pacing::for_session(true);
        let t = Instant::now();
        // 12 KB frames: 48 KB/s carries 4 of them a second.
        assert!(p.record(t, FAST, 12 * 1024));
        assert_eq!(p.fps(), 4);
        // However long it is comfortable, it does not climb past that.
        for _ in 0..200 {
            p.record(t, FAST, 12 * 1024);
        }
        assert_eq!(p.fps(), 4);
    }

    #[test]
    fn huge_frames_stop_at_the_floor() {
        let mut p = Pacing::for_session(true);
        let t = Instant::now();
        p.record(t, FAST, 1024 * 1024);
        assert_eq!(p.fps(), MIN_FPS);
    }

    /// Over budget even at the floor: the screen is asked once to
    /// make frames cheaper, instead of sitting at 2 fps over budget.
    #[test]
    fn over_budget_at_the_floor_asks_for_cheaper_frames() {
        let mut p = Pacing::for_session(true);
        let t = Instant::now();
        // 12 KB frames fit at 4 fps: no need.
        p.record(t, FAST, 12 * 1024);
        assert!(!p.take_cheaper());
        // 40 KB frames: 2 fps is 80 KB/s, over the 48 KB/s budget.
        let mut p = Pacing::for_session(true);
        p.record(t, FAST, 40 * 1024);
        assert_eq!(p.fps(), MIN_FPS);
        assert!(p.take_cheaper());
        assert!(!p.take_cheaper(), "once");
        p.record(t, FAST, 40 * 1024);
        assert!(!p.take_cheaper(), "asked once per session");
        // Locally the budget is never the limit.
        let mut p = Pacing::for_session(false);
        p.record(t, FAST, 40 * 1024);
        assert!(!p.take_cheaper());
    }

    #[test]
    fn locally_the_same_frames_keep_the_full_rate() {
        let mut p = Pacing::for_session(false);
        let t = Instant::now();
        for _ in 0..50 {
            assert!(!p.record(t, FAST, 12 * 1024));
        }
        assert_eq!(p.fps(), DEFAULT_FPS);
    }

    #[test]
    fn one_full_repaint_is_smoothed_and_small_frames_win_the_rate_back() {
        let mut p = Pacing::for_session(true);
        let t = Instant::now();
        // The first frame paints everything: the floor at first.
        p.record(t, FAST, 200 * 1024);
        assert_eq!(p.fps(), MIN_FPS);
        // Then small diffs: back up to the SSH cap, one step at a time.
        let mut steps = 0;
        for _ in 0..500 {
            steps += u32::from(p.record(t, FAST, 2 * 1024));
        }
        assert_eq!(p.fps(), SSH_FPS);
        assert_eq!(steps, SSH_FPS - MIN_FPS);
    }

    #[test]
    fn counting_writer_counts_what_it_passes_on() {
        let mut w = CountingWriter::new(Vec::new());
        let counter = w.counter();
        w.write_all(b"\x1b[2J").expect("write");
        w.write_all(b"hi").expect("write");
        assert_eq!(counter.load(Ordering::Relaxed), 6);
        assert_eq!(w.inner.len(), 6);
    }
}
