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

//! What the driver measures for the screen and the core never needs: the
//! RTT on the elected connection, per-peer, per-stream packet stats, level
//! meters and frame slots. Measurements only; nothing here feeds a
//! decision.
//!
//! Every stream of a peer (camera, screen share, microphone) is measured
//! on its own: its own bytes, its own frames and its own sequence numbers,
//! as the browser keeps one tracker per peer and media type
//! (`videocall-client` `diagnostics_manager.rs`). A tile's numbers are its
//! camera's; a share or a microphone never shows up in them.

use std::collections::HashMap;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::Duration;

// tokio's clock: the plain monotonic clock in the call, the paused one in
// the driver's tests (the rate-control report tests need stats windows).
use tokio::time::Instant;
use tracing::debug;

use videocall_core::classify::MediaKind;
use videocall_core::model::{SessionId, StreamKind};
use videocall_types::protos::media_packet::MediaPacket;

use crate::call::state::{FrameSlot, PeerStats};

/// Stats are computed over windows this long.
pub const STATS_WINDOW: Duration = Duration::from_secs(2);
/// The per-stream counter line goes to the debug log this often.
pub const COUNTER_LOG_EVERY: Duration = Duration::from_secs(5);

/// A jump forward past this many sequence numbers is a sender restart, not
/// a loss (RFC 3550 A.1, `MAX_DROPOUT`).
const MAX_DROPOUT: u64 = 3000;
/// A packet this far behind the highest seen is late; further back, the
/// sender restarted (RFC 3550 A.1, `MAX_MISORDER`).
const MAX_MISORDER: u64 = 100;

/// Loss over a stream's sequence numbers, the way RFC 3550 A.3 counts it:
/// expected and received are kept for the whole stream, and each window's
/// loss is the difference since the window before. A packet that arrives
/// after its window closed is counted when it arrives, so being late is
/// never loss.
#[derive(Debug, Default, Clone)]
struct SeqLoss {
    /// The first and highest sequence since the stream (re)started.
    range: Option<(u64, u64)>,
    received: u64,
    expected_prior: u64,
    received_prior: u64,
}

impl SeqLoss {
    fn record(&mut self, seq: u64) {
        match self.range {
            Some((base, highest)) if seq > highest && seq - highest <= MAX_DROPOUT => {
                self.range = Some((base, seq));
            }
            Some((base, highest))
                if seq <= highest && highest - seq <= MAX_MISORDER && seq >= base => {}
            // Late, and older than the first one seen (the stream's first
            // packets reordered): the stream started earlier than we
            // thought, not again.
            Some((base, highest)) if seq < base && highest - seq <= MAX_MISORDER => {
                self.range = Some((seq, highest));
            }
            _ => {
                // First packet, or the sender restarted its numbering.
                *self = SeqLoss {
                    range: Some((seq, seq)),
                    ..SeqLoss::default()
                };
            }
        }
        self.received += 1;
    }

    /// This window's loss, 0.0..=100.0, and the start of the next window.
    fn close_window(&mut self) -> f32 {
        let Some((base, highest)) = self.range else {
            return 0.0;
        };
        let expected = highest - base + 1;
        let expected_interval = expected.saturating_sub(self.expected_prior);
        let received_interval = self.received.saturating_sub(self.received_prior);
        self.expected_prior = expected;
        self.received_prior = self.received;
        if expected_interval == 0 {
            return 0.0;
        }
        let lost = expected_interval.saturating_sub(received_interval);
        (100.0 * lost as f32 / expected_interval as f32).clamp(0.0, 100.0)
    }
}

/// One stream's numbers: this window's, and counts since it started.
#[derive(Debug, Default, Clone)]
struct StreamMeasure {
    bytes: u64,
    packets: u64,
    loss: SeqLoss,
    /// The last finished window.
    stats: PeerStats,
    /// A window with packets of this stream has finished.
    measured: bool,
    /// Since the peer appeared, for the debug log.
    total_packets: u64,
    total_keyframes: u64,
    keyframe_requests: u64,
}

impl StreamMeasure {
    fn record(&mut self, seq: Option<u64>, bytes: usize, keyframe: bool) {
        self.bytes += bytes as u64;
        self.packets += 1;
        self.total_packets += 1;
        self.total_keyframes += u64::from(keyframe);
        if let Some(seq) = seq {
            self.loss.record(seq);
        }
    }

    fn close_window(&mut self, secs: f32) {
        let had_packets = self.packets > 0;
        self.stats = PeerStats {
            fps: self.packets as f32 / secs,
            kbps: self.bytes as f32 * 8.0 / 1000.0 / secs,
            loss_pct: self.loss.close_window(),
        };
        self.measured |= had_packets;
        self.bytes = 0;
        self.packets = 0;
    }
}

/// One peer's meters.
pub struct PeerMeasure {
    /// f32 bits, written by the audio thread.
    pub level: Arc<AtomicU32>,
    /// The camera's pictures, written by its decode thread.
    pub video: Arc<FrameSlot>,
    /// The screen share's pictures, written by its decode thread.
    pub screen: Arc<FrameSlot>,
    /// The camera's last finished stats window: what the tile shows.
    pub stats: PeerStats,
    /// At least one stats window has finished.
    measured: bool,
    started: Instant,
    camera: StreamMeasure,
    share: StreamMeasure,
    audio: StreamMeasure,
}

impl PeerMeasure {
    fn new(now: Instant) -> Self {
        Self {
            level: Arc::new(AtomicU32::new(0)),
            video: Arc::new(FrameSlot::default()),
            screen: Arc::new(FrameSlot::default()),
            stats: PeerStats::default(),
            measured: false,
            started: now,
            camera: StreamMeasure::default(),
            share: StreamMeasure::default(),
            audio: StreamMeasure::default(),
        }
    }

    /// The frame slot `stream`'s decoder paints.
    pub fn slot(&self, stream: StreamKind) -> &Arc<FrameSlot> {
        match stream {
            StreamKind::Camera => &self.video,
            StreamKind::Screen => &self.screen,
        }
    }

    fn video_stream(&self, stream: StreamKind) -> &StreamMeasure {
        match stream {
            StreamKind::Camera => &self.camera,
            StreamKind::Screen => &self.share,
        }
    }

    fn video_stream_mut(&mut self, stream: StreamKind) -> &mut StreamMeasure {
        match stream {
            StreamKind::Camera => &mut self.camera,
            StreamKind::Screen => &mut self.share,
        }
    }
}

/// Everything the driver measures.
#[derive(Default)]
pub struct Measurements {
    /// Smoothed round trip on the elected connection.
    pub rtt_ms: Option<f32>,
    /// The microphone's input level, 0.0..=1.0.
    pub mic_level: f32,
    /// The last fatal error's text, for the exit line.
    pub failure: Option<String>,
    /// Per peer, created with the peer's voice and dropped with it, so it
    /// is bounded by the core's roster.
    peers: HashMap<SessionId, PeerMeasure>,
    /// When the counter line last went to the debug log.
    counters_logged: Option<Instant>,
}

impl Measurements {
    /// A sample on the elected connection. RFC 6298 smoothing (alpha 1/8),
    /// so one late echo does not jump the display.
    pub fn rtt_sample(&mut self, rtt_ms: u32) {
        let sample = rtt_ms as f32;
        self.rtt_ms = Some(self.rtt_ms.map_or(sample, |s| s + (sample - s) / 8.0));
    }

    /// The elected connection changed.
    pub fn rtt_reset(&mut self) {
        self.rtt_ms = None;
    }

    /// A peer's meters, created on first use.
    pub fn peer(&mut self, session: SessionId) -> &PeerMeasure {
        self.peers
            .entry(session)
            .or_insert_with(|| PeerMeasure::new(Instant::now()))
    }

    /// A peer's meters, if it has any.
    pub fn get(&self, session: SessionId) -> Option<&PeerMeasure> {
        self.peers.get(&session)
    }

    /// A peer's camera stats once a window has finished; `None` while the
    /// first one is still open (nothing measured yet).
    pub fn measured(&self, session: SessionId) -> Option<PeerStats> {
        self.peers
            .get(&session)
            .filter(|peer| peer.measured)
            .map(|peer| peer.stats)
    }

    /// A peer's screen-share stats once a window with share packets has
    /// finished; `None` before that.
    pub fn measured_share(&self, session: SessionId) -> Option<PeerStats> {
        self.peers
            .get(&session)
            .map(|peer| &peer.share)
            .filter(|share| share.measured)
            .map(|share| share.stats)
    }

    /// Sets a peer's last stats window, as if it had been measured.
    #[cfg(test)]
    pub fn set_stats(&mut self, session: SessionId, stats: PeerStats) {
        if let Some(peer) = self.peers.get_mut(&session) {
            peer.stats = stats;
            peer.measured = true;
        }
    }

    /// The peer is gone.
    pub fn forget(&mut self, session: SessionId) {
        self.peers.remove(&session);
    }

    /// Counts one media packet for a peer we have meters for, on its own
    /// stream.
    pub fn record_media(&mut self, session: SessionId, kind: MediaKind, media: &MediaPacket) {
        let Some(peer) = self.peers.get_mut(&session) else {
            return;
        };
        let bytes = media.data.len();
        let video_seq = media.video_metadata.as_ref().map(|meta| meta.sequence);
        let keyframe = media.frame_type == "key";
        match kind {
            MediaKind::Audio => {
                let seq = media.audio_metadata.as_ref().map(|meta| meta.sequence);
                peer.audio.record(seq, bytes, false);
            }
            MediaKind::Video => peer.camera.record(video_seq, bytes, keyframe),
            MediaKind::Screen => peer.share.record(video_seq, bytes, keyframe),
        }
    }

    /// We asked `session` for a keyframe of `stream`.
    pub fn count_keyframe_request(&mut self, session: SessionId, stream: StreamKind) {
        if let Some(peer) = self.peers.get_mut(&session) {
            peer.video_stream_mut(stream).keyframe_requests += 1;
        }
    }

    /// Closes stats windows older than [`STATS_WINDOW`], and every
    /// [`COUNTER_LOG_EVERY`] writes one debug line per peer stream.
    pub fn roll_stats(&mut self) {
        let now = Instant::now();
        self.roll_stats_at(now);
        if self
            .counters_logged
            .is_none_or(|last| now.saturating_duration_since(last) >= COUNTER_LOG_EVERY)
        {
            self.counters_logged = Some(now);
            for line in self.counter_lines() {
                debug!("{line}");
            }
        }
    }

    /// Per peer and video stream that has sent anything: packets received,
    /// keyframes among them, pictures decoded and keyframe requests sent.
    pub fn counter_lines(&self) -> Vec<String> {
        let mut sessions: Vec<&SessionId> = self.peers.keys().collect();
        sessions.sort();
        let mut lines = Vec::new();
        for session in sessions {
            let peer = &self.peers[session];
            for (stream, name) in [
                (StreamKind::Camera, "camera"),
                (StreamKind::Screen, "screen"),
            ] {
                let counts = peer.video_stream(stream);
                if counts.total_packets == 0 && counts.keyframe_requests == 0 {
                    continue;
                }
                lines.push(format!(
                    "session {} {name}: {} packets, {} keyframes, {} decoded, {} keyframe requests",
                    session.0,
                    counts.total_packets,
                    counts.total_keyframes,
                    peer.slot(stream).decoded(),
                    counts.keyframe_requests
                ));
            }
        }
        lines
    }

    fn roll_stats_at(&mut self, now: Instant) {
        for peer in self.peers.values_mut() {
            if now.saturating_duration_since(peer.started) < STATS_WINDOW {
                continue;
            }
            let secs = now.duration_since(peer.started).as_secs_f32().max(0.001);
            for stream in [&mut peer.camera, &mut peer.share, &mut peer.audio] {
                stream.close_window(secs);
            }
            peer.stats = peer.camera.stats;
            peer.measured = true;
            peer.started = now;
        }
    }
}

#[cfg(test)]
mod tests {
    /// The stream's first packets arrive out of order: the one before
    /// the first seen extends the stream instead of restarting it, so no
    /// window shows loss and nothing is counted twice.
    #[test]
    fn a_packet_reordered_below_the_first_is_not_a_restart() {
        let mut loss = super::SeqLoss::default();
        for seq in [5, 6, 7, 4] {
            loss.record(seq);
        }
        assert_eq!(loss.range, Some((4, 7)));
        assert_eq!(loss.received, 4);
        assert_eq!(loss.close_window(), 0.0);
        loss.record(9);
        assert_eq!(loss.close_window(), 50.0, "8 lost of 8 and 9");
        // Far behind is still a restart.
        loss.record(9 + 2 * super::MAX_DROPOUT);
        loss.record(2);
        assert_eq!(loss.range, Some((2, 2)));
    }

    use super::*;
    use videocall_types::protos::media_packet::{AudioMetadata, VideoMetadata};

    fn video(seq: u64, bytes: usize) -> MediaPacket {
        MediaPacket {
            data: vec![0; bytes],
            video_metadata: Some(VideoMetadata {
                sequence: seq,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn stats_from_one_window() {
        let mut measure = Measurements::default();
        let session = SessionId(5);
        let start = measure.peer(session).started;
        // 10 of 20 video frames over 2 s, 250 bytes each.
        for seq in (0..20).step_by(2) {
            measure.record_media(session, MediaKind::Video, &video(seq, 250));
        }
        let audio = MediaPacket {
            data: vec![0; 0],
            audio_metadata: Some(AudioMetadata {
                sequence: 1,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        measure.record_media(session, MediaKind::Audio, &audio);
        measure.roll_stats_at(start + STATS_WINDOW);
        let stats = measure.get(session).expect("peer").stats;
        assert!((stats.fps - 5.0).abs() < 0.01, "{stats:?}");
        assert!((stats.kbps - 10.0).abs() < 0.01, "{stats:?}");
        // The camera alone: 10 received of 19 expected; audio is not in it.
        assert!((stats.loss_pct - 900.0 / 19.0).abs() < 0.01, "{stats:?}");
    }

    fn screen(seq: u64, bytes: usize) -> MediaPacket {
        MediaPacket {
            frame_type: "delta".into(),
            ..video(seq, bytes)
        }
    }

    fn audio(seq: u64, bytes: usize) -> MediaPacket {
        MediaPacket {
            data: vec![0; bytes],
            audio_metadata: Some(AudioMetadata {
                sequence: seq,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    }

    /// A peer's camera stats are its camera's
    /// alone, whatever its share and microphone send, and a camera
    /// packet that arrives just after a window closed is late, not lost.
    #[test]
    fn camera_stats_are_the_cameras_alone_and_late_is_not_lost() {
        let mut measure = Measurements::default();
        let session = SessionId(5);
        let start = measure.peer(session).started;
        // Window 1: camera 0..=29 but 29 is late, a busy share, audio.
        for seq in 0..29 {
            measure.record_media(session, MediaKind::Video, &video(seq, 500));
        }
        for seq in 1000..1030 {
            measure.record_media(session, MediaKind::Screen, &screen(seq, 20_000));
        }
        for seq in 0..100 {
            measure.record_media(session, MediaKind::Audio, &audio(seq, 100));
        }
        measure.roll_stats_at(start + STATS_WINDOW);
        // Window 2: the late camera packet, then 30..=59.
        for seq in std::iter::once(29).chain(30..60) {
            measure.record_media(session, MediaKind::Video, &video(seq, 500));
        }
        for seq in 2000..2030 {
            measure.record_media(session, MediaKind::Screen, &screen(seq, 20_000));
        }
        measure.roll_stats_at(start + STATS_WINDOW * 2);
        let stats = measure.get(session).expect("peer").stats;
        // 31 packets of 500 bytes in 2 s.
        assert!((stats.kbps - 62.0).abs() < 0.01, "{stats:?}");
        assert!((stats.fps - 15.5).abs() < 0.01, "{stats:?}");
        assert_eq!(stats.loss_pct, 0.0, "{stats:?}");
    }

    #[test]
    fn unknown_peers_are_not_measured_and_forget_frees() {
        let mut measure = Measurements::default();
        measure.record_media(SessionId(9), MediaKind::Video, &video(1, 10));
        assert!(measure.get(SessionId(9)).is_none());
        measure.peer(SessionId(9));
        measure.forget(SessionId(9));
        assert!(measure.get(SessionId(9)).is_none());
    }

    #[test]
    fn rtt_is_smoothed_and_reset() {
        let mut measure = Measurements::default();
        measure.rtt_sample(200);
        measure.rtt_sample(280);
        assert_eq!(measure.rtt_ms, Some(210.0));
        measure.rtt_reset();
        assert_eq!(measure.rtt_ms, None);
    }
}
