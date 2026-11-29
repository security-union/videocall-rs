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
//! The one keyframe requester the send path shares: the video forwarder
//! and every WebSocket writer ask through it when they drop video.
//!
//! It is paced exactly like the encoder's own hand-off, by the same
//! [`CameraOutput`]: at most one request per
//! [`KEYFRAME_REQUEST_SPACING_MS`](videocall_rate_control::client::camera::KEYFRAME_REQUEST_SPACING_MS).
//! A send path that keeps dropping (a WebSocket at its budget) would
//! otherwise turn every frame into a keyframe, which refills the very
//! buffer that dropped it. Requests the core makes (`ForceKeyframe` on an
//! election, a peer's request) do not pass through here.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use videocall_rate_control::client::camera::CameraOutput;

use crate::session::websocket::KeyframeRequest;

/// Asks the encoder for a keyframe at most once per spacing.
pub struct KeyframePacer {
    /// Used only for its request pacing: every request is a refused
    /// hand-off, so each one is subject to the same spacing.
    output: Mutex<CameraOutput>,
    epoch: Instant,
    ask: KeyframeRequest,
}

impl KeyframePacer {
    /// A pacer in front of `ask`, the encoder's bare "next frame is a
    /// keyframe".
    pub fn new(ask: KeyframeRequest) -> Self {
        Self {
            output: Mutex::new(CameraOutput::default()),
            epoch: Instant::now(),
            ask,
        }
    }

    /// Asks now, unless an ask went out less than a spacing ago. True if it
    /// asked.
    pub fn request(&self) -> bool {
        self.request_at(self.epoch.elapsed().as_secs_f64() * 1000.0)
    }

    /// [`Self::request`] at `now_ms` since the pacer was made.
    fn request_at(&self, now_ms: f64) -> bool {
        let Ok(mut output) = self.output.lock() else {
            return false;
        };
        let (_, ask) = output.hand_off(false, now_ms, |_| false);
        drop(output);
        if ask {
            (self.ask)();
        }
        ask
    }

    /// This pacer as the request the send path calls.
    pub fn into_request(self) -> KeyframeRequest {
        let pacer = Arc::new(self);
        Arc::new(move || {
            pacer.request();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::websocket::Outbox;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use videocall_rate_control::client::camera::KEYFRAME_REQUEST_SPACING_MS;

    fn counting() -> (KeyframePacer, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        let pacer = KeyframePacer::new(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        (pacer, asked)
    }

    /// The same spacing as the encoder's hand-off, not a second rule.
    #[test]
    fn asks_at_most_once_per_spacing() {
        let (pacer, asked) = counting();
        assert!(pacer.request_at(0.0));
        assert!(!pacer.request_at(KEYFRAME_REQUEST_SPACING_MS - 1.0));
        assert!(pacer.request_at(KEYFRAME_REQUEST_SPACING_MS));
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// A WebSocket at its budget: each frame or audio packet that does not
    /// fit drops video and asks for a keyframe, and a keyframe is ten
    /// deltas, so asking per drop feeds itself (25 keyframes in this run).
    /// Through the pacer the encoder hears one ask per spacing.
    #[test]
    fn a_websocket_at_its_budget_does_not_feed_back() {
        const SECONDS: usize = 10;
        // One tick per audio packet (20 ms); a frame every other tick.
        const TICKS: usize = SECONDS * 50;
        const DELTA: usize = 10_000;
        const KEY: usize = 100_000;
        const AUDIO: usize = 200;
        // The encoder's own keyframe interval, in frames.
        const GOP: usize = 150;
        let force = Arc::new(AtomicBool::new(false));
        let forced = force.clone();
        let pacer = KeyframePacer::new(Arc::new(move || forced.store(true, Ordering::SeqCst)));
        let mut outbox = Outbox::new(3 * KEY);
        // Bytes of the message being written; the link writes a little
        // less than the deltas and audio bring, so it sits at its budget.
        let mut writing: usize = 0;
        let mut keyframes = 0;
        let mut frame = 0;
        for tick in 0..TICKS {
            let now_ms = tick as f64 * 20.0;
            let mut need = outbox.push_audio(vec![0; AUDIO]).need_keyframe;
            if tick % 2 == 0 {
                let key = frame % GOP == 0 || force.swap(false, Ordering::SeqCst);
                keyframes += usize::from(key);
                let bytes = vec![0; if key { KEY } else { DELTA }];
                need |= outbox.push_video(bytes, key).need_keyframe;
                frame += 1;
            }
            if need {
                pacer.request_at(now_ms);
            }
            writing = writing.saturating_sub((DELTA / 2 + AUDIO) * 9 / 10);
            while writing == 0 {
                let Some((_, bytes)) = outbox.pop() else {
                    break;
                };
                writing = bytes.len();
            }
        }
        let paced = SECONDS * 1000 / KEYFRAME_REQUEST_SPACING_MS as usize + 1;
        assert!(
            keyframes <= paced + frame / GOP + 1,
            "{keyframes} keyframes in {frame} frames"
        );
    }
}
