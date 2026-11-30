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

//! Video receive: one decode actor (a thread) per peer stream the client
//! core decodes. A peer's camera and its screen share are two streams with
//! two actors, keyed by [`Stream`]; the code is the same, so is the codec
//! (the browser sends both as VP9 through one decoder type).
//!
//! Each actor owns a jitter buffer and a decoder backend, and has one
//! [`Mailbox`] with two queues: frames, bounded at [`FRAME_QUEUE`] and
//! [`MAILBOX_BYTES`] with the oldest dropped first (the fast path), and
//! control (flush, tile size), unbounded and never dropped, taken before
//! any frame. A stream holds at most [`MAILBOX_BYTES`] plus
//! [`JITTER_BYTES`] of encoded video whatever a peer sends; shedding asks
//! for a keyframe. An actor with nothing buffered sleeps on the mailbox
//! instead of waking every [`POLL`]. Stopping is a flag set under the slot's lock
//! (see [`publish`]), so a stopped actor never paints. It reports to the
//! driver's queue as `Input::Decoder`, tagged with its generation; an actor
//! that dies unasked reports `Undecodable`.
//! Decoded frames
//! are box-filtered down to the tile and swapped into the peer's
//! [`FrameSlot`], so the TUI only ever clones an `Arc`. Which peers are
//! decoded, and when to ask for a keyframe, is the core's call: this starts
//! and stops threads when told and reports what they find.
//!
//! Which decoder handles which codec is decided in one place,
//! [`super::video_backend`]. A stream no compiled-in backend can handle marks
//! the decoder undecodable (reported to the core) instead of looping on
//! errors.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use videocall_codecs::decoder::{Decodable, VideoCodec};
use videocall_codecs::frame::{FrameBuffer, FrameCodec, FrameType, VideoFrame};
use videocall_codecs::jitter_buffer::JitterBuffer;
use videocall_types::protos::media_packet::{MediaPacket, VideoCodec as WireCodec};

use videocall_core::model::{DecoderReport, SessionId, StreamKind};

use crate::driver::{EventSender, Input};

use super::state::{FrameSlot, TileFrame};
use super::video_backend::{backend_for, preference, BackendError, VideoBackend, I420};

/// A decoder still waiting for a keyframe is reported at most this often.
/// The core rate-limits the requests themselves (2 s per peer).
pub const NEED_KEYFRAME_REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Tile size until the screen says otherwise.
const DEFAULT_TILE: (u16, u16) = (64, 36);
/// A new decoder's first keyframe report waits this long for a frame, so
/// the codec is known first: a VP8 stream is never asked for a keyframe.
pub const FIRST_ASK_GRACE: Duration = Duration::from_millis(300);
/// A frame further than this behind the newest one received (both on the
/// receive clock) is late: the thread is decoding slower than the stream
/// arrives, so the backlog goes (see [`Mailbox::skip_to_keyframe`]).
pub const MAX_LAG_MS: u128 = 300;
/// A stream that breaks again this soon after a keyframe decoded, or whose
/// keyframes do not decode, is failing (`DecoderReport::Failing`): the
/// core backs its keyframe requests off instead of asking every 2 s.
const FAILING_WINDOW: Duration = Duration::from_secs(3);
/// Encoded frames queued for one decode thread. A backlog past this means
/// the thread is behind; dropping makes a gap the jitter buffer recovers
/// from at the next keyframe.
const FRAME_QUEUE: usize = 64;
/// How often a decode thread polls its jitter buffer while it holds frames
/// (or a picture the screen has not drawn yet). With neither it sleeps
/// until mail comes.
const POLL: Duration = Duration::from_millis(10);
/// Encoded bytes one stream's mailbox holds; past this the oldest frames
/// go. With [`JITTER_BYTES`] it bounds a stream at 24 MiB.
pub const MAILBOX_BYTES: usize = 8 * 1024 * 1024;
/// Encoded bytes one stream's jitter buffer holds (oldest dropped first).
pub const JITTER_BYTES: usize = 16 * 1024 * 1024;
/// The largest encoded frame decoded: a packet the transport accepts,
/// which is far above any real keyframe (a 4K VP9 keyframe is about 1 MB).
pub const MAX_FRAME_BYTES: usize = crate::session::MAX_INBOUND_PACKET;

/// What a decode thread takes from its [`Mailbox`].
#[derive(Debug)]
enum Mail {
    Control(DecoderMsg),
    Frame(Encoded),
    /// The wait ran out with nothing new.
    Timeout,
    /// The driver dropped its handle: end.
    Closed,
}

#[derive(Debug, Default)]
struct MailboxState {
    frames: VecDeque<Encoded>,
    /// Encoded bytes in `frames`.
    bytes: usize,
    control: VecDeque<DecoderMsg>,
    /// Frames were dropped for room since the thread last asked.
    shed: bool,
    closed: bool,
    /// The arrival time of the newest frame queued.
    newest_arrival: Option<u128>,
}

/// One decode thread's mail: frames and control behind one lock and one
/// condition variable, so control wakes a sleeping thread and the sender
/// can drop the oldest frames (a channel only lets it drop the newest).
#[derive(Debug, Default)]
struct Mailbox {
    state: Mutex<MailboxState>,
    ready: Condvar,
}

impl Mailbox {
    fn lock(&self) -> MutexGuard<'_, MailboxState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues a frame, dropping the oldest while over [`FRAME_QUEUE`] or
    /// [`MAILBOX_BYTES`]. Returns whether any was dropped.
    fn push_frame(&self, encoded: Encoded) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let len = encoded.frame.data.len();
        let mut shed = false;
        while state.frames.len() >= FRAME_QUEUE || state.bytes + len > MAILBOX_BYTES {
            let Some(oldest) = state.frames.pop_front() else {
                break;
            };
            state.bytes = state.bytes.saturating_sub(oldest.frame.data.len());
            shed = true;
        }
        state.shed |= shed;
        state.bytes += len;
        state.newest_arrival = Some(state.newest_arrival.unwrap_or(0).max(encoded.arrival));
        state.frames.push_back(encoded);
        drop(state);
        self.ready.notify_one();
        shed
    }

    fn push_control(&self, msg: DecoderMsg) {
        self.lock().control.push_back(msg);
        self.ready.notify_one();
    }

    fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_one();
    }

    /// A frame that arrived at `arrival` is more than [`MAX_LAG_MS`] behind
    /// the newest frame queued.
    fn lags(&self, arrival: u128) -> bool {
        self.lock()
            .newest_arrival
            .is_some_and(|newest| newest.saturating_sub(arrival) > MAX_LAG_MS)
    }

    /// Drops the queued frames before the newest keyframe, and returns
    /// whether there is one to resume at. Without one, the whole backlog
    /// goes: it cannot decode without what came before it.
    fn skip_to_keyframe(&self) -> bool {
        let mut state = self.lock();
        let keep = state
            .frames
            .iter()
            .rposition(|encoded| encoded.frame.frame_type == FrameType::KeyFrame)
            .unwrap_or(state.frames.len());
        for dropped in state.frames.drain(..keep).collect::<Vec<_>>() {
            state.bytes = state.bytes.saturating_sub(dropped.frame.data.len());
        }
        !state.frames.is_empty()
    }

    /// Whether frames were dropped for room since the last call.
    fn take_shed(&self) -> bool {
        std::mem::take(&mut self.lock().shed)
    }

    /// The next control message, else the next frame; waits up to `wait`
    /// for one (`None`: until mail comes).
    fn next(&self, wait: Option<Duration>) -> Mail {
        let deadline = wait.map(|wait| Instant::now() + wait);
        let mut state = self.lock();
        loop {
            if let Some(msg) = state.control.pop_front() {
                return Mail::Control(msg);
            }
            if state.closed {
                return Mail::Closed;
            }
            if let Some(encoded) = state.frames.pop_front() {
                state.bytes = state.bytes.saturating_sub(encoded.frame.data.len());
                return Mail::Frame(encoded);
            }
            state = match deadline {
                None => self
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Mail::Timeout;
                    }
                    self.ready
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

/// The largest `(w, h)` with the source's aspect ratio that fits the tile.
pub fn fit_inside(src_w: u32, src_h: u32, tile_w: u16, tile_h: u16) -> (u16, u16) {
    if src_w == 0 || src_h == 0 || tile_w == 0 || tile_h == 0 {
        return (0, 0);
    }
    let (tw, th) = (u64::from(tile_w), u64::from(tile_h));
    let (sw, sh) = (u64::from(src_w), u64::from(src_h));
    // Width-limited unless that makes it too tall.
    let (w, h) = if tw * sh <= th * sw {
        (tw, (tw * sh / sw).max(1))
    } else {
        ((th * sw / sh).max(1), th)
    };
    (w.min(tw) as u16, h.min(th) as u16)
}

/// Source bounds `[start, end)` for each of `dst` outputs over `src` inputs.
fn spans(src: usize, dst: usize) -> Vec<(usize, usize)> {
    (0..dst)
        .map(|i| {
            let start = i * src / dst;
            let end = ((i + 1) * src / dst).max(start + 1).min(src);
            (start.min(src - 1), end)
        })
        .collect()
}

/// Box-filters an I420 picture to `dst_w x dst_h` and converts to RGB24
/// (BT.601 limited range, what browsers' VP9 encoders produce). Returns
/// `None` if `i420` is shorter than its dimensions say.
pub fn downscale_i420_to_rgb(
    i420: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u16,
    dst_h: u16,
) -> Option<Vec<u8>> {
    let (sw, sh) = (src_w as usize, src_h as usize);
    let (dw, dh) = (usize::from(dst_w), usize::from(dst_h));
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return None;
    }
    let (cw, ch) = (sw.div_ceil(2), sh.div_ceil(2));
    let y_len = sw * sh;
    let c_len = cw * ch;
    if i420.len() < y_len + 2 * c_len {
        return None;
    }
    let (y_plane, rest) = i420.split_at(y_len);
    let (u_plane, v_plane) = rest.split_at(c_len);
    let cols = spans(sw, dw);
    let rows = spans(sh, dh);
    let ccols = spans(cw, dw);
    let crows = spans(ch, dh);
    let average =
        |plane: &[u8], stride: usize, (x0, x1): (usize, usize), (y0, y1): (usize, usize)| {
            let mut sum = 0u32;
            for row in y0..y1 {
                let line = &plane[row * stride..row * stride + stride];
                sum += line[x0..x1].iter().map(|&v| u32::from(v)).sum::<u32>();
            }
            let count = ((x1 - x0) * (y1 - y0)) as u32;
            (sum / count.max(1)) as i32
        };
    let mut rgb = Vec::with_capacity(dw * dh * 3);
    for dy in 0..dh {
        for dx in 0..dw {
            let y = average(y_plane, sw, cols[dx], rows[dy]);
            let u = average(u_plane, cw, ccols[dx], crows[dy]);
            let v = average(v_plane, cw, ccols[dx], crows[dy]);
            let (c, d, e) = (y - 16, u - 128, v - 128);
            let clamp = |x: i32| ((x + 128) >> 8).clamp(0, 255) as u8;
            rgb.push(clamp(298 * c + 409 * e));
            rgb.push(clamp(298 * c - 100 * d - 208 * e));
            rgb.push(clamp(298 * c + 516 * d));
        }
    }
    Some(rgb)
}

/// Where the jitter buffer puts the frames it releases: a channel the
/// decode thread drains right after, on the same thread. A message, not a
/// callback; the codecs crate's `Decodable` trait still asks every sink for
/// a constructor that takes a decoded-frame callback, which this one never
/// gets or keeps.
#[derive(Clone)]
struct QueueSink(std::sync::mpsc::Sender<FrameBuffer>);

impl Decodable for QueueSink {
    type Frame = ();

    fn new(_codec: VideoCodec, _on_decoded_frame: Box<dyn Fn(()) + Send + Sync>) -> Self {
        Self(std::sync::mpsc::channel().0)
    }

    fn decode(&self, frame: FrameBuffer) {
        // Only fails once the decode thread is gone.
        let _ = self.0.send(frame);
    }
}

/// The wire's video frame, or `None` if it is unusable. Takes the packet
/// so the payload moves instead of being copied.
pub fn video_frame(media: MediaPacket) -> Option<VideoFrame> {
    let meta = media.video_metadata.as_ref()?;
    let frame_type = match media.frame_type.as_str() {
        "key" => FrameType::KeyFrame,
        "delta" => FrameType::DeltaFrame,
        _ => return None,
    };
    let codec = match meta.codec.enum_value() {
        Ok(WireCodec::VP9_PROFILE0_LEVEL10_8BIT) => FrameCodec::Vp9Profile0Level10Bit8,
        Ok(WireCodec::VP8) => FrameCodec::Vp8,
        _ => FrameCodec::Unspecified,
    };
    if media.data.is_empty() {
        return None;
    }
    Some(VideoFrame {
        sequence_number: meta.sequence,
        frame_type,
        codec,
        data: media.data,
        timestamp: media.timestamp,
    })
}

/// A decode thread's control mailbox: never dropped, unbounded (the core
/// sends a handful per peer per reconnect or resize), drained before every
/// frame.
#[derive(Debug)]
enum DecoderMsg {
    /// Drop what is buffered; frames sent before this flush (an older
    /// `epoch`) are dropped when they arrive.
    Flush { epoch: u64 },
    /// The tile's pixel size.
    Tile(u16, u16),
}

/// One encoded frame on a decode thread's media mailbox, with the flush
/// epoch it was sent in and its arrival time.
#[derive(Debug)]
struct Encoded {
    frame: VideoFrame,
    epoch: u64,
    arrival: u128,
}

/// One video stream of one peer: what a decode actor is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Stream {
    /// Whose.
    pub session: SessionId,
    /// Camera or screen share.
    pub kind: StreamKind,
}

impl Stream {
    /// `session`'s `kind` stream.
    pub fn new(session: SessionId, kind: StreamKind) -> Self {
        Self { session, kind }
    }

    /// `session`'s camera.
    pub fn camera(session: u64) -> Self {
        Self::new(SessionId(session), StreamKind::Camera)
    }

    /// `session`'s screen share.
    pub fn screen(session: u64) -> Self {
        Self::new(SessionId(session), StreamKind::Screen)
    }
}

/// `session 7 screen`, for the logs.
impl std::fmt::Display for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            StreamKind::Camera => "camera",
            StreamKind::Screen => "screen",
        };
        write!(f, "session {} {kind}", self.session.0)
    }
}

/// Where a decode thread reports: the driver's queue, tagged with this
/// decoder's stream and generation so a stopped decoder's late word is
/// dropped there.
#[derive(Clone)]
struct Reporter {
    events: EventSender,
    stream: Stream,
    generation: u64,
}

impl Reporter {
    fn input(&self, report: DecoderReport) -> Input {
        Input::Decoder {
            session: self.stream.session,
            stream: self.stream.kind,
            generation: self.generation,
            report,
        }
    }

    /// For reports that must arrive (first frame, undecodable). Waits for
    /// room; only ever called on a decode thread.
    fn send(&self, report: DecoderReport) {
        self.events.blocking_input(self.input(report));
    }

    /// For a keyframe need, which repeats: false if the queue is full.
    fn try_send(&self, report: DecoderReport) -> bool {
        self.events.try_input(self.input(report))
    }
}

/// On the decode thread's stack: a thread that ends without being stopped
/// (it panicked) reports its stream undecodable, so a dead decoder is an
/// event, never a silent black tile.
struct ExitGuard {
    reporter: Reporter,
    stop: Arc<AtomicBool>,
    reported: bool,
}

impl Drop for ExitGuard {
    fn drop(&mut self) {
        if !self.reported && !self.stop.load(Ordering::SeqCst) {
            warn!("decoder for {:?} ended unasked", self.reporter.stream);
            self.reporter.send(DecoderReport::Undecodable);
        }
    }
}

/// The driver's handle on one decode thread.
struct Worker {
    mailbox: Arc<Mailbox>,
    /// The last flush's epoch.
    epoch: u64,
    stop: Arc<AtomicBool>,
    generation: u64,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes a sleeping thread, which ends; detach instead of blocking
        // the pipeline on a decode in progress.
        self.mailbox.close();
        drop(self.thread.take());
    }
}

fn mono_ms() -> u128 {
    crate::session::mono_ms() as u128
}

/// Puts `tile` in `slot` unless the decoder was stopped. The stop flag is
/// read under the slot's lock, and [`VideoDecoders::stop`] sets it under the
/// same lock before clearing the slot: a stopped thread can never paint
/// after the stop, not even into the slot a restarted decoder for the same
/// session reuses. Returns whether it wrote.
fn publish(slot: &FrameSlot, stop: &AtomicBool, tile: Arc<TileFrame>) -> bool {
    let Ok(mut current) = slot.0.lock() else {
        return false;
    };
    if stop.load(Ordering::SeqCst) {
        return false;
    }
    *current = Some(tile);
    true
}

/// What became of a decoded picture.
#[derive(Debug, PartialEq, Eq)]
enum Shown {
    /// Converted and in the slot.
    Published,
    /// The slot's frame is not drawn yet: kept as the newest, converted
    /// once the screen catches up.
    Held,
    /// The decoder was stopped; the thread must end.
    Stopped,
}

/// Between the decoder and the slot. Decoding never waits for the screen
/// (the reference chain needs every frame), but the downscale and colour
/// conversion only run for a picture the screen will draw: while the slot
/// holds one it has not drawn, the newest picture waits here, and
/// [`Presenter::idle`] puts it in the slot once the screen drew, so the last
/// picture is not stranded when the stream goes quiet.
#[derive(Default)]
struct Presenter {
    /// Pictures decoded; the `seq` each one carries.
    decoded: u64,
    pending: Option<(I420, u64)>,
    /// Downscale-and-convert passes run (for tests).
    conversions: u64,
    /// The buffer of a picture done with (converted or replaced), for the
    /// decoder to reuse ([`VideoBackend::recycle`]).
    freed: Option<Vec<u8>>,
}

impl Presenter {
    /// A picture was decoded. `force` puts it in the slot regardless (the
    /// first after a restart, which the core is told about).
    fn show(
        &mut self,
        picture: I420,
        force: bool,
        slot: &FrameSlot,
        stop: &AtomicBool,
        tile: (u16, u16),
    ) -> Shown {
        self.decoded += 1;
        if !force && slot.awaiting_draw() {
            if let Some((replaced, _)) = self.pending.replace((picture, self.decoded)) {
                self.freed = Some(replaced.data);
            }
            return Shown::Held;
        }
        self.pending = None;
        let shown = self.publish(&picture, self.decoded, slot, stop, tile);
        self.freed = Some(picture.data);
        shown
    }

    /// The buffer of the last picture done with, if any.
    fn take_freed(&mut self) -> Option<Vec<u8>> {
        self.freed.take()
    }

    /// Nothing new decoded: the held picture goes in once the screen drew.
    fn idle(&mut self, slot: &FrameSlot, stop: &AtomicBool, tile: (u16, u16)) -> Shown {
        if self.pending.is_none() || slot.awaiting_draw() {
            return Shown::Held;
        }
        let Some((picture, seq)) = self.pending.take() else {
            return Shown::Held;
        };
        let shown = self.publish(&picture, seq, slot, stop, tile);
        self.freed = Some(picture.data);
        shown
    }

    /// Drops the held picture (a flush or a broken chain).
    fn forget(&mut self) {
        self.pending = None;
    }

    fn publish(
        &mut self,
        picture: &I420,
        seq: u64,
        slot: &FrameSlot,
        stop: &AtomicBool,
        (tile_w, tile_h): (u16, u16),
    ) -> Shown {
        let (w, h) = fit_inside(picture.width, picture.height, tile_w, tile_h);
        self.conversions += 1;
        let Some(rgb) = downscale_i420_to_rgb(&picture.data, picture.width, picture.height, w, h)
        else {
            return Shown::Published;
        };
        let tile = Arc::new(TileFrame {
            w,
            h,
            rgb: rgb.into_boxed_slice(),
            seq,
            decoded_at: Instant::now(),
        });
        if publish(slot, stop, tile) {
            Shown::Published
        } else {
            Shown::Stopped
        }
    }
}

/// The decoded pixels per second one stream may cost: its kind's largest
/// picture ([`super::video_backend::limits_for`]) at the frame rate a real
/// sender uses for it (1080p60 for a camera, 4K30 for a screen), plus half
/// again for hidden frames and bursts.
pub fn pixel_rate(kind: StreamKind) -> u64 {
    use super::video_backend::{CAMERA_LIMIT, SCREEN_LIMIT};
    let ((w, h), fps) = match kind {
        StreamKind::Camera => (CAMERA_LIMIT, 60),
        StreamKind::Screen => (SCREEN_LIMIT, 30),
    };
    u64::from(w) * u64::from(h) * fps * 3 / 2
}

/// A token bucket of decoded pixels: refills at `rate` per second, holds
/// at most one second's worth, and goes into debt by what a decode cost
/// (known only after it). A stream in debt decodes nothing more until the
/// rate has paid it back, so a sender asking for more work than any real
/// stream (superframes of large hidden frames) cannot take over a core.
#[derive(Debug)]
struct PixelBudget {
    rate: f64,
    tokens: f64,
    last: Instant,
}

impl PixelBudget {
    fn new(rate: u64, now: Instant) -> Self {
        Self {
            rate: rate as f64,
            tokens: rate as f64,
            last: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.rate);
        self.last = now;
    }

    /// Not in debt.
    fn allows(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.tokens >= 0.0
    }

    /// A decode cost `pixels`.
    fn charge(&mut self, pixels: u64, now: Instant) {
        self.refill(now);
        self.tokens -= pixels as f64;
    }
}

/// What one decode thread starts with.
struct DecodeThread {
    mailbox: Arc<Mailbox>,
    stop: Arc<AtomicBool>,
    slot: Arc<FrameSlot>,
    tile: (u16, u16),
    reporter: Reporter,
}

/// The decode actor for one peer: owns the jitter buffer, the backend and
/// the edge state the core hears about.
///
/// When it gives up for good: only for a codec with no decoder here (VP8,
/// reported as such, or an unknown codec), or a profile the decoder does
/// not support. Everything else is recoverable at a later keyframe: a
/// corrupt frame, a frame over the stream's limits, a decoder panic (the
/// decoder is rebuilt), falling behind. Those that keep happening are
/// reported as `Failing`, and the core backs its keyframe requests off.
fn decode_thread(thread: DecodeThread) {
    let DecodeThread {
        mailbox,
        stop,
        slot,
        mut tile,
        reporter,
    } = thread;
    let mut guard = ExitGuard {
        reporter: reporter.clone(),
        stop: stop.clone(),
        reported: false,
    };
    let stream = reporter.stream;
    let (sink_tx, released) = std::sync::mpsc::channel();
    let mut jitter: JitterBuffer<()> = JitterBuffer::new(Box::new(QueueSink(sink_tx)));
    jitter.set_max_buffered_bytes(Some(JITTER_BYTES));
    let mut backend: Option<(FrameCodec, Box<dyn VideoBackend>)> = None;
    let started = Instant::now();
    let mut budget = PixelBudget::new(pixel_rate(stream.kind), started);
    let mut ever_decoded = false;
    // A frame arrived since the start: the first keyframe report need not
    // wait out the grace any more.
    let mut seen_frame = false;
    // When the last keyframe decoded, for "broke again soon after".
    let mut last_keyframe: Option<Instant> = None;
    // The next keyframe report is `Failing`, not `NeedKeyframe`.
    let mut failing = false;
    // A picture went into the slot since the last restart.
    let mut live = false;
    let mut undecodable = false;
    let mut epoch = 0u64;
    // A new decoder needs a keyframe before anything else.
    let mut want_keyframe = true;
    let mut last_need: Option<Instant> = None;
    // A NeedKeyframe went out since the last FirstFrame: the next picture
    // is announced again, so the core never keeps a decoding stream as
    // waiting.
    let mut need_reported = false;
    let mut presenter = Presenter::default();
    let stopped = || stop.load(Ordering::Relaxed);
    let give_up = |guard: &mut ExitGuard, jitter: &mut JitterBuffer<()>, report| {
        guard.reported = true;
        reporter.send(report);
        jitter.flush();
    };
    while !stopped() {
        let waiting = (want_keyframe || jitter.is_waiting_for_keyframe()) && !undecodable;
        let next_report = waiting.then(|| {
            let interval = last_need.map_or(started, |last| last + NEED_KEYFRAME_REPORT_INTERVAL);
            if seen_frame {
                interval
            } else {
                interval.max(started + FIRST_ASK_GRACE)
            }
        });
        let wait = mail_wait(
            jitter.buffered_frames_len() > 0 || presenter.pending.is_some(),
            next_report,
        );
        // Control first (the mailbox's order), so a flush never waits
        // behind frames.
        match mailbox.next(wait) {
            Mail::Control(DecoderMsg::Flush { epoch: next }) => {
                epoch = next;
                live = false;
                presenter.forget();
                jitter.flush();
                while released.try_recv().is_ok() {}
                want_keyframe = !undecodable;
            }
            Mail::Control(DecoderMsg::Tile(w, h)) => tile = (w, h),
            Mail::Frame(encoded) => {
                if undecodable || encoded.epoch < epoch {
                    continue;
                }
                let codec = encoded.frame.codec;
                if preference(codec).is_empty() {
                    // Decided on the first frame, before any keyframe ask.
                    let report = if codec == FrameCodec::Vp8 {
                        info!("{stream}: VP8 video, no decoder here; not shown");
                        DecoderReport::Vp8
                    } else {
                        info!("{stream}: no decoder for {codec:?}");
                        DecoderReport::Undecodable
                    };
                    undecodable = true;
                    give_up(&mut guard, &mut jitter, report);
                    continue;
                }
                seen_frame = true;
                jitter.insert_frame(encoded.frame, encoded.arrival);
            }
            Mail::Timeout => {
                if presenter.idle(&slot, &stop, tile) == Shown::Stopped {
                    return;
                }
                if let (Some(buffer), Some((_, decoder))) =
                    (presenter.take_freed(), backend.as_mut())
                {
                    decoder.recycle(buffer);
                }
                jitter.find_and_move_continuous_frames(mono_ms())
            }
            Mail::Closed => return,
        }
        // Frames shed for room, here or in the mailbox, leave a hole only
        // a keyframe closes.
        if jitter.take_keyframe_needed() | mailbox.take_shed() {
            want_keyframe = true;
        }
        while let Ok(buffer) = released.try_recv() {
            // Too slow (the frame is far behind the newest received), or
            // over the stream's pixel budget: drop the backlog up to a
            // keyframe already queued, else ask for one, backing off.
            let now = Instant::now();
            // Net of the playout delay the jitter buffer chose itself.
            let delay = jitter.get_target_playout_delay_ms().max(0.0) as u128;
            let lagging = mailbox.lags(buffer.arrival_time_ms + delay);
            if lagging || !budget.allows(now) {
                slot.mark_overloaded();
                jitter.flush();
                presenter.forget();
                live = false;
                while released.try_recv().is_ok() {}
                if mailbox.skip_to_keyframe() {
                    debug!("{stream}: behind; resuming at a queued keyframe");
                } else {
                    debug!("{stream}: behind with no keyframe queued; asking for one");
                    want_keyframe = true;
                    failing = true;
                }
                break;
            }
            let codec = buffer.frame.codec;
            if backend.as_ref().map(|(c, _)| *c) != Some(codec) {
                backend = backend_for(codec, stream.kind).map(|b| (codec, b));
            }
            let Some((_, decoder)) = backend.as_mut() else {
                info!("{stream}: no decoder for {codec:?}");
                undecodable = true;
                give_up(&mut guard, &mut jitter, DecoderReport::Undecodable);
                break;
            };
            let key = buffer.is_keyframe();
            let pixels_before = decoder.decoded_pixels();
            // Hostile input must not take the thread down with a panic.
            let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                decoder.decode(&buffer.frame.data, &stopped)
            }))
            .unwrap_or(Err(BackendError::Panicked));
            let cost = decoder.decoded_pixels().saturating_sub(pixels_before);
            budget.charge(cost, Instant::now());
            match decoded {
                Ok(Some(picture)) => {
                    slot.count_decoded();
                    if !ever_decoded {
                        info!(
                            "{stream}: first picture decoded ({}x{}, {})",
                            picture.width,
                            picture.height,
                            decoder.name()
                        );
                    }
                    ever_decoded = true;
                    if key {
                        last_keyframe = Some(Instant::now());
                    }
                    // A picture is the answer to any keyframe need still
                    // latched: reporting it after this would park the core
                    // at "waiting" while pictures flow.
                    want_keyframe = false;
                    failing = false;
                    let announce = !live || need_reported;
                    live = true;
                    if presenter.show(picture, announce, &slot, &stop, tile) == Shown::Stopped {
                        return;
                    }
                    if let Some(buffer) = presenter.take_freed() {
                        decoder.recycle(buffer);
                    }
                    // Reported only once the picture is in the slot.
                    if announce {
                        need_reported = false;
                        reporter.send(DecoderReport::FirstFrame);
                    }
                }
                Ok(None) => {
                    if key {
                        last_keyframe = Some(Instant::now());
                    }
                }
                Err(BackendError::Interrupted) => return,
                Err(BackendError::Unsupported(what)) => {
                    info!("{stream}: undecodable video ({what})");
                    undecodable = true;
                    give_up(&mut guard, &mut jitter, DecoderReport::Undecodable);
                    break;
                }
                Err(error) => {
                    let soon = last_keyframe.is_some_and(|at| at.elapsed() < FAILING_WINDOW);
                    match &error {
                        BackendError::TooLarge => {
                            info!("{stream}: frame over the {:?} limit; waiting for a smaller keyframe", stream.kind);
                        }
                        other => debug!("{stream}: video decode failed: {other:?}"),
                    }
                    // Over the limits, a failing keyframe or a break right
                    // after one: the stream is failing. Any other break is
                    // an ordinary gap.
                    failing |= key
                        || soon
                        || matches!(error, BackendError::TooLarge | BackendError::Panicked);
                    // The reference chain is broken: wait for a fresh
                    // keyframe, on a fresh decoder (which frees the old
                    // one's frames, and is sound again after a panic).
                    jitter.flush();
                    presenter.forget();
                    backend = None;
                    live = false;
                    want_keyframe = true;
                    break;
                }
            }
        }
        // Whatever a broken chain left behind is from before the flush.
        if !live {
            while released.try_recv().is_ok() {}
        }
        if undecodable {
            continue;
        }
        want_keyframe |= jitter.is_waiting_for_keyframe();
        let now = Instant::now();
        let due = next_report.is_none_or(|at| now >= at)
            && (seen_frame || now >= started + FIRST_ASK_GRACE);
        let report = if failing {
            DecoderReport::Failing
        } else {
            DecoderReport::NeedKeyframe
        };
        if want_keyframe && due && reporter.try_send(report) {
            want_keyframe = false;
            failing = false;
            need_reported = true;
            last_need = Some(now);
        }
    }
}

/// How long a decode thread may sleep on its mailbox: [`POLL`] while it
/// holds frames or an undrawn picture (`busy`), until `next_report` while
/// it waits for a keyframe, else until mail comes.
fn mail_wait(busy: bool, next_report: Option<Instant>) -> Option<Duration> {
    if busy {
        return Some(POLL);
    }
    next_report.map(|at| at.saturating_duration_since(Instant::now()).max(POLL))
}

/// One decode actor the core started.
struct Running {
    worker: Worker,
    slot: Arc<FrameSlot>,
    /// The tile size last sent to it, if any.
    tile: Option<(u16, u16)>,
}

/// The registry of decode actors, on the driver's task. Which streams get
/// one is the client core's call; this starts, stops and flushes them and
/// hands each its frames. Each actor reports on the driver's queue as an
/// [`Input::Decoder`] tagged with its stream and generation. A hidden
/// stream has no actor, so it costs nothing per frame: its packets are
/// dropped at the lookup in [`Self::on_video`].
pub struct VideoDecoders {
    running: HashMap<Stream, Running>,
    /// Tile pixel sizes by stream, from the screen.
    tiles: HashMap<Stream, (u16, u16)>,
    events: EventSender,
    generations: u64,
}

impl VideoDecoders {
    /// No decoders yet; they will report on `events`.
    pub fn new(events: EventSender) -> Self {
        Self {
            running: HashMap::new(),
            tiles: HashMap::new(),
            events,
            generations: 0,
        }
    }

    /// Starts decoding `stream` into `slot`. A running decoder is kept.
    pub fn start(&mut self, stream: Stream, slot: Arc<FrameSlot>) {
        self.start_with(stream, slot, |name, run| {
            std::thread::Builder::new().name(name).spawn(run)
        });
    }

    /// [`Self::start`] with the thread spawner given. A decoder whose thread
    /// could not be spawned is still entered, and reports `Undecodable` at
    /// once: the decoder set the driver checks stays the one the core chose.
    fn start_with(
        &mut self,
        stream: Stream,
        slot: Arc<FrameSlot>,
        spawn: impl FnOnce(
            String,
            Box<dyn FnOnce() + Send>,
        ) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) {
        if self.running.contains_key(&stream) {
            return;
        }
        let session_id = stream.session.0;
        self.generations += 1;
        let generation = self.generations;
        let tile = self.tiles.get(&stream).copied().unwrap_or(DEFAULT_TILE);
        let mailbox = Arc::new(Mailbox::default());
        let stop = Arc::new(AtomicBool::new(false));
        let reporter = Reporter {
            events: self.events.clone(),
            stream,
            generation,
        };
        let thread = {
            let start = DecodeThread {
                mailbox: mailbox.clone(),
                stop: stop.clone(),
                slot: slot.clone(),
                tile,
                reporter: reporter.clone(),
            };
            let kind = match stream.kind {
                StreamKind::Camera => "cam",
                StreamKind::Screen => "screen",
            };
            spawn(
                format!("decode-{session_id}-{kind}"),
                Box::new(move || decode_thread(start)),
            )
        };
        info!("{stream}: decoder started (tile {}x{})", tile.0, tile.1);
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(e) => {
                warn!("couldn't start a decode thread for {stream:?}: {e}");
                let undecodable = reporter.input(DecoderReport::Undecodable);
                if !self.events.try_input(undecodable.clone()) {
                    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                        let events = self.events.clone();
                        runtime.spawn(async move { events.input(undecodable).await });
                    }
                }
                None
            }
        };
        self.running.insert(
            stream,
            Running {
                worker: Worker {
                    mailbox,
                    epoch: 0,
                    stop,
                    generation,
                    thread,
                },
                slot,
                tile: Some(tile),
            },
        );
    }

    /// Stops decoding `stream` and clears its picture: a frozen last
    /// frame would read as live video when the tile comes back.
    pub fn stop(&mut self, stream: Stream) {
        if let Some(running) = self.running.remove(&stream) {
            info!(
                "{stream}: decoder stopped ({} pictures decoded into its tile)",
                running.slot.decoded()
            );
            // Under the slot's lock, so the thread cannot write after this
            // (see `publish`).
            if let Ok(mut current) = running.slot.0.lock() {
                running.worker.stop.store(true, Ordering::SeqCst);
                *current = None;
            }
        }
    }

    /// Stops every decoder (the end of the call). Never waits on a thread.
    pub fn stop_all(&mut self) {
        let streams: Vec<Stream> = self.running.keys().copied().collect();
        for stream in streams {
            self.stop(stream);
        }
    }

    /// Drops what the decoder buffered (after a reconnect); it restarts
    /// from the next keyframe and reports its first frame again.
    pub fn flush(&mut self, stream: Stream) {
        if let Some(running) = self.running.get_mut(&stream) {
            let worker = &mut running.worker;
            worker.epoch += 1;
            worker.mailbox.push_control(DecoderMsg::Flush {
                epoch: worker.epoch,
            });
        }
    }

    /// The tiles on screen showing `kind` and their pixel sizes. The other
    /// kind's sizes are kept. Only decoders whose size changed are told.
    pub fn set_tiles(&mut self, kind: StreamKind, tiles: &[(SessionId, u16, u16)]) {
        self.tiles.retain(|stream, _| stream.kind != kind);
        for (session, w, h) in tiles {
            self.tiles.insert(Stream::new(*session, kind), (*w, *h));
        }
        for (stream, running) in &mut self.running {
            if stream.kind != kind {
                continue;
            }
            if let Some(size) = self.tiles.get(stream) {
                if running.tile != Some(*size) {
                    running.tile = Some(*size);
                    running
                        .worker
                        .mailbox
                        .push_control(DecoderMsg::Tile(size.0, size.1));
                }
            }
        }
    }

    /// An inbound VIDEO or SCREEN packet for `stream`. Ignored unless that
    /// stream is being decoded; dropped if its decoder is behind.
    pub fn on_video(&mut self, stream: Stream, media: MediaPacket) {
        let Some(running) = self.running.get(&stream) else {
            return;
        };
        let Some(frame) = video_frame(media) else {
            return;
        };
        if frame.data.len() > MAX_FRAME_BYTES {
            // The thread asks for a keyframe once it sees the hole.
            debug!(
                "{stream}: a {} byte frame is over the cap; dropped",
                frame.data.len()
            );
            return;
        }
        let encoded = Encoded {
            frame,
            epoch: running.worker.epoch,
            arrival: mono_ms(),
        };
        if running.worker.mailbox.push_frame(encoded) {
            debug!("decoder for {stream:?} is behind; dropped its oldest frames")
        }
    }

    /// `generation` is `stream`'s running decoder.
    pub fn is_current(&self, stream: Stream, generation: u64) -> bool {
        self.running
            .get(&stream)
            .is_some_and(|running| running.worker.generation == generation)
    }

    /// Streams being decoded.
    pub fn streams(&self) -> impl Iterator<Item = Stream> + '_ {
        self.running.keys().copied()
    }

    /// Number of decode threads running.
    pub fn decoding(&self) -> usize {
        self.running.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use videocall_types::protos::media_packet::VideoMetadata;

    fn tile(seq: u64) -> Arc<TileFrame> {
        Arc::new(TileFrame {
            w: 1,
            h: 1,
            rgb: vec![0; 3].into_boxed_slice(),
            seq,
            decoded_at: Instant::now(),
        })
    }

    /// A stopped decode thread holding a finished picture cannot paint the
    /// slot, which a restarted decoder for the same session now owns.
    /// Decoders with a queue their reports land on.
    fn decoders() -> (VideoDecoders, Probe) {
        let (events, rx) = crate::driver::queue();
        (
            VideoDecoders::new(events),
            Probe {
                rx,
                log: Vec::new(),
            },
        )
    }

    fn encoded(seq: u64, len: usize) -> Encoded {
        Encoded {
            frame: VideoFrame {
                sequence_number: seq,
                frame_type: FrameType::DeltaFrame,
                codec: FrameCodec::Vp9Profile0Level10Bit8,
                data: vec![0; len],
                timestamp: 0.0,
            },
            epoch: 0,
            arrival: 0,
        }
    }

    /// A peer that floods a stream is held to the mailbox's bytes: the
    /// oldest frames go, and the thread is told to ask for a keyframe.
    #[test]
    fn a_flooded_mailbox_drops_the_oldest_within_its_bytes() {
        let mailbox = Mailbox::default();
        let big = MAILBOX_BYTES / 4 + 1;
        for seq in 1..=3 {
            assert!(!mailbox.push_frame(encoded(seq, big)));
        }
        assert!(!mailbox.take_shed());
        assert!(
            mailbox.push_frame(encoded(4, big)),
            "the fourth does not fit"
        );
        assert!(mailbox.lock().bytes <= MAILBOX_BYTES);
        assert!(mailbox.take_shed());
        assert!(!mailbox.take_shed(), "said once");
        match mailbox.next(Some(Duration::ZERO)) {
            Mail::Frame(first) => assert_eq!(first.frame.sequence_number, 2, "1 went"),
            other => panic!("{other:?}"),
        }
        // Small frames are bounded by count as well.
        let mailbox = Mailbox::default();
        for seq in 0..(FRAME_QUEUE as u64 + 5) {
            mailbox.push_frame(encoded(seq, 1));
        }
        assert_eq!(mailbox.lock().frames.len(), FRAME_QUEUE);
    }

    /// A thread with nothing to do sleeps on the mailbox, and control
    /// (or the driver letting go) wakes it at once, frames or not.
    #[test]
    fn a_sleeping_decode_thread_wakes_on_control_and_close() {
        let mailbox = Arc::new(Mailbox::default());
        mailbox.push_frame(encoded(1, 10));
        mailbox.push_control(DecoderMsg::Tile(4, 4));
        assert!(
            matches!(mailbox.next(None), Mail::Control(_)),
            "control first"
        );
        assert!(matches!(mailbox.next(None), Mail::Frame(_)));
        assert!(matches!(
            mailbox.next(Some(Duration::from_millis(5))),
            Mail::Timeout
        ));
        let sleeper = {
            let mailbox = mailbox.clone();
            std::thread::spawn(move || mailbox.next(None))
        };
        std::thread::sleep(Duration::from_millis(20));
        mailbox.push_control(DecoderMsg::Flush { epoch: 1 });
        assert!(matches!(
            sleeper.join().expect("joined"),
            Mail::Control(DecoderMsg::Flush { epoch: 1 })
        ));
        let sleeper = {
            let mailbox = mailbox.clone();
            std::thread::spawn(move || mailbox.next(None))
        };
        std::thread::sleep(Duration::from_millis(20));
        mailbox.close();
        assert!(matches!(sleeper.join().expect("joined"), Mail::Closed));
    }

    #[test]
    fn an_idle_decode_thread_sleeps_until_mail() {
        assert_eq!(mail_wait(false, None), None);
        assert_eq!(mail_wait(true, None), Some(POLL));
        assert_eq!(mail_wait(false, Some(Instant::now())), Some(POLL));
        let later = Some(Instant::now() + NEED_KEYFRAME_REPORT_INTERVAL);
        let wait = mail_wait(false, later).expect("a wait");
        assert!(wait > Duration::from_millis(900), "{wait:?}");
    }

    #[test]
    fn a_stopped_decoder_never_paints_the_slot() {
        let (mut engine, _probe) = decoders();
        let slot = Arc::new(FrameSlot::default());
        // Its thread does nothing: the test plays the thread's part.
        engine.start_with(Stream::camera(5), slot.clone(), |_, _| {
            Ok(std::thread::spawn(|| {}))
        });
        let stop = engine.running[&Stream::camera(5)].worker.stop.clone();
        assert!(publish(&slot, &stop, tile(1)), "running: it paints");
        engine.stop(Stream::camera(5));
        assert!(slot.0.lock().unwrap().is_none(), "cleared on stop");
        // The old thread finishes its decode after the stop.
        assert!(!publish(&slot, &stop, tile(2)));
        // A new decoder for the same session reuses the slot.
        engine.start_with(Stream::camera(5), slot.clone(), |_, _| {
            Ok(std::thread::spawn(|| {}))
        });
        assert!(!publish(&slot, &stop, tile(3)), "still the old flag");
        assert!(slot.0.lock().unwrap().is_none());
        let fresh = engine.running[&Stream::camera(5)].worker.stop.clone();
        assert!(publish(&slot, &fresh, tile(4)));
        assert_eq!(slot.0.lock().unwrap().as_ref().map(|t| t.seq), Some(4));
    }

    fn grey(y: u8) -> I420 {
        I420 {
            width: 4,
            height: 4,
            data: solid_i420(4, 4, y, 128, 128),
        }
    }

    /// The screen draws whatever the slot holds now.
    fn draw(slot: &FrameSlot) -> Option<u64> {
        let seq = slot.0.lock().unwrap().as_ref().map(|t| t.seq)?;
        slot.mark_drawn(seq);
        Some(seq)
    }

    fn luma(slot: &FrameSlot) -> u8 {
        slot.0.lock().unwrap().as_ref().expect("a frame").rgb[0]
    }

    /// Decode outruns the screen: only pictures the screen will draw are
    /// converted, and the slot's frame is never replaced unseen.
    #[test]
    fn pictures_the_screen_will_not_draw_are_not_converted() {
        let (slot, stop, tile) = (FrameSlot::default(), AtomicBool::new(false), (4u16, 4u16));
        let mut presenter = Presenter::default();
        assert_eq!(
            presenter.show(grey(50), false, &slot, &stop, tile),
            Shown::Published
        );
        for y in [60, 70, 80, 90] {
            assert_eq!(
                presenter.show(grey(y), false, &slot, &stop, tile),
                Shown::Held
            );
        }
        assert_eq!(
            presenter.conversions, 1,
            "four pictures skipped the convert"
        );
        assert_eq!(draw(&slot), Some(1));
        // The next picture after a draw goes straight in.
        assert_eq!(
            presenter.show(grey(100), false, &slot, &stop, tile),
            Shown::Published
        );
        assert_eq!(presenter.conversions, 2);
        assert_eq!(draw(&slot), Some(6), "seq counts every decoded picture");
        // The first picture after a restart is never held.
        presenter.show(grey(110), false, &slot, &stop, tile);
        assert_eq!(
            presenter.show(grey(120), true, &slot, &stop, tile),
            Shown::Published
        );
    }

    /// Decode goes quiet with a picture held: once the screen drew the old
    /// one, the newest is converted and put in, not stranded.
    #[test]
    fn the_newest_picture_is_not_stranded_when_decode_goes_quiet() {
        let (slot, stop, tile) = (FrameSlot::default(), AtomicBool::new(false), (4u16, 4u16));
        let mut presenter = Presenter::default();
        presenter.show(grey(50), false, &slot, &stop, tile);
        presenter.show(grey(60), false, &slot, &stop, tile);
        presenter.show(grey(235), false, &slot, &stop, tile);
        let old = luma(&slot);
        // Quiet, but the screen has not drawn yet: still held.
        assert_eq!(presenter.idle(&slot, &stop, tile), Shown::Held);
        draw(&slot);
        assert_eq!(presenter.idle(&slot, &stop, tile), Shown::Published);
        assert_eq!(draw(&slot), Some(3));
        assert!(luma(&slot) > old, "the newest picture, not the middle one");
        // Nothing more to do, and no extra conversions.
        assert_eq!(presenter.idle(&slot, &stop, tile), Shown::Held);
        assert_eq!(presenter.conversions, 2);
        // A stopped decoder holding a picture ends instead of painting.
        presenter.show(grey(90), false, &slot, &stop, tile);
        assert_eq!(
            presenter.show(grey(95), false, &slot, &stop, tile),
            Shown::Held
        );
        stop.store(true, Ordering::SeqCst);
        draw(&slot);
        assert_eq!(presenter.idle(&slot, &stop, tile), Shown::Stopped);
    }

    /// No thread: the decoder still counts as started, and reports
    /// `Undecodable` once (never a keyframe need).
    #[test]
    fn a_decoder_whose_thread_did_not_spawn_is_undecodable() {
        let (mut engine, mut probe) = decoders();
        engine.start_with(Stream::camera(9), Arc::new(FrameSlot::default()), |_, _| {
            Err(std::io::Error::other("no threads left"))
        });
        assert_eq!(
            engine.streams().collect::<Vec<_>>(),
            vec![Stream::camera(9)]
        );
        assert_eq!(
            probe.rx.try_recv().ok(),
            Some(Input::Decoder {
                session: SessionId(9),
                stream: StreamKind::Camera,
                generation: 1,
                report: DecoderReport::Undecodable
            })
        );
        assert!(probe.rx.try_recv().is_err(), "reported once");
        engine.on_video(Stream::camera(9), MediaPacket::default());
        engine.stop(Stream::camera(9));
        assert_eq!(engine.decoding(), 0);
    }

    #[test]
    fn fit_inside_keeps_aspect() {
        assert_eq!(fit_inside(1280, 720, 160, 160), (160, 90));
        assert_eq!(fit_inside(1280, 720, 100, 40), (71, 40));
        assert_eq!(fit_inside(640, 480, 64, 48), (64, 48));
        assert_eq!(fit_inside(0, 480, 64, 48), (0, 0));
        assert_eq!(fit_inside(4, 4000, 64, 48), (1, 48));
    }

    fn solid_i420(w: usize, h: usize, y: u8, u: u8, v: u8) -> Vec<u8> {
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut out = vec![y; w * h];
        out.extend(std::iter::repeat_n(u, cw * ch));
        out.extend(std::iter::repeat_n(v, cw * ch));
        out
    }

    #[test]
    fn downscale_solid_colors() {
        // Limited-range white, black and BT.601 red.
        let white =
            downscale_i420_to_rgb(&solid_i420(64, 36, 235, 128, 128), 64, 36, 16, 9).unwrap();
        assert_eq!(white.len(), 16 * 9 * 3);
        assert!(white.iter().all(|&c| c == 255));
        let black =
            downscale_i420_to_rgb(&solid_i420(64, 36, 16, 128, 128), 64, 36, 16, 9).unwrap();
        assert!(black.iter().all(|&c| c == 0));
        let red = downscale_i420_to_rgb(&solid_i420(64, 36, 81, 90, 240), 64, 36, 3, 2).unwrap();
        for px in red.chunks(3) {
            assert!(px[0] > 240 && px[1] < 10 && px[2] < 10, "{px:?}");
        }
    }

    #[test]
    fn downscale_averages_boxes_and_handles_odd_sizes() {
        // Left half black, right half white, odd width.
        let (w, h) = (7usize, 3usize);
        let mut i420 = solid_i420(w, h, 16, 128, 128);
        for row in 0..h {
            for col in 4..w {
                i420[row * w + col] = 235;
            }
        }
        let rgb = downscale_i420_to_rgb(&i420, w as u32, h as u32, 2, 1).unwrap();
        assert!(rgb[0] < 128 && rgb[3] > 128, "{rgb:?}");
        // Upscaling falls back to nearest and stays in bounds.
        let up = downscale_i420_to_rgb(&i420, w as u32, h as u32, 20, 9).unwrap();
        assert_eq!(up.len(), 20 * 9 * 3);
        // Truncated input is refused, not read past.
        assert!(downscale_i420_to_rgb(&i420[..10], w as u32, h as u32, 2, 1).is_none());
    }

    #[test]
    fn wire_frames_parse_or_drop() {
        let media = MediaPacket {
            data: vec![1, 2, 3],
            frame_type: "key".into(),
            video_metadata: Some(VideoMetadata {
                sequence: 5,
                codec: WireCodec::VP9_PROFILE0_LEVEL10_8BIT.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        let frame = video_frame(media.clone()).unwrap();
        assert_eq!(frame.sequence_number, 5);
        assert_eq!(frame.frame_type, FrameType::KeyFrame);
        assert_eq!(frame.codec, FrameCodec::Vp9Profile0Level10Bit8);
        let mut bad = media.clone();
        bad.frame_type = "weird".into();
        assert!(video_frame(bad).is_none());
        let mut empty = media;
        empty.data.clear();
        assert!(video_frame(empty).is_none());
    }

    /// Collects the decoders' reports from the driver's queue.
    struct Probe {
        rx: tokio::sync::mpsc::Receiver<Input>,
        log: Vec<(u64, DecoderReport)>,
    }

    impl Probe {
        fn poll(&mut self) {
            while let Ok(input) = self.rx.try_recv() {
                if let Input::Decoder {
                    session, report, ..
                } = input
                {
                    self.log.push((session.0, report));
                }
            }
        }

        /// Waits (up to 3 s) until `session_id` reported `report`, and
        /// forgets that session's reports up to it.
        fn wait(&mut self, session_id: u64, report: DecoderReport) -> bool {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                self.poll();
                if let Some(at) = self.log.iter().position(|r| *r == (session_id, report)) {
                    let mut index = 0;
                    self.log.retain(|(id, _)| {
                        let keep = *id != session_id || index > at;
                        index += 1;
                        keep
                    });
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn keyframe(seq: u64, codec: WireCodec, data: Vec<u8>) -> MediaPacket {
        MediaPacket {
            data,
            frame_type: "key".into(),
            video_metadata: Some(VideoMetadata {
                sequence: seq,
                codec: codec.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn start_stop_and_flush_follow_the_core() {
        let (mut engine, mut probe) = decoders();
        let slot = Arc::new(FrameSlot::default());
        engine.start(Stream::camera(1), slot.clone());
        engine.start(Stream::camera(2), Arc::new(FrameSlot::default()));
        engine.start(Stream::camera(1), slot.clone());
        assert_eq!(engine.decoding(), 2, "starting twice keeps one decoder");
        // A new decoder asks for a keyframe at once, then at most once a second.
        assert!(probe.wait(1, DecoderReport::NeedKeyframe));
        assert!(probe.wait(2, DecoderReport::NeedKeyframe));
        let asked = Instant::now();
        engine.flush(Stream::camera(1));
        std::thread::sleep(Duration::from_millis(300));
        probe.poll();
        if asked.elapsed() < NEED_KEYFRAME_REPORT_INTERVAL {
            assert!(probe.log.is_empty(), "rate limited: {:?}", probe.log);
        }
        // Both still wait for a keyframe (nothing arrived), so both repeat.
        assert!(probe.wait(1, DecoderReport::NeedKeyframe));
        assert!(probe.wait(2, DecoderReport::NeedKeyframe));
        *slot.0.lock().unwrap() = Some(Arc::new(TileFrame {
            w: 1,
            h: 1,
            rgb: vec![0; 3].into_boxed_slice(),
            seq: 1,
            decoded_at: Instant::now(),
        }));
        engine.stop(Stream::camera(1));
        assert!(slot.0.lock().unwrap().is_none(), "a stopped tile is blank");
        engine.on_video(
            Stream::camera(1),
            keyframe(1, WireCodec::VP9_PROFILE0_LEVEL10_8BIT, vec![1]),
        );
        assert_eq!(
            engine.streams().collect::<Vec<_>>(),
            vec![Stream::camera(2)]
        );
        engine.stop(Stream::camera(2));
        assert_eq!(engine.decoding(), 0);
    }

    /// A restarted decoder has a new generation: the old one's reports are
    /// recognisably stale.
    #[test]
    fn a_restarted_decoder_has_a_new_generation() {
        let (mut engine, _probe) = decoders();
        let idle = |_: String, _: Box<dyn FnOnce() + Send>| Ok(std::thread::spawn(|| {}));
        engine.start_with(Stream::camera(5), Arc::new(FrameSlot::default()), idle);
        assert!(engine.is_current(Stream::camera(5), 1));
        engine.stop(Stream::camera(5));
        assert!(!engine.is_current(Stream::camera(5), 1), "stopped");
        engine.start_with(Stream::camera(5), Arc::new(FrameSlot::default()), idle);
        assert!(!engine.is_current(Stream::camera(5), 1), "replaced");
        assert!(engine.is_current(Stream::camera(5), 2));
    }

    /// A decode thread that dies unasked reports its stream undecodable; one
    /// that was stopped says nothing.
    #[test]
    fn a_decoder_that_dies_reports_undecodable() {
        let (events, mut rx) = crate::driver::queue();
        let reporter = Reporter {
            events,
            stream: Stream::camera(4),
            generation: 3,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let crashed = {
            let (reporter, stop) = (reporter.clone(), stop.clone());
            std::thread::spawn(move || {
                let _guard = ExitGuard {
                    reporter,
                    stop,
                    reported: false,
                };
                panic!("a decoder bug");
            })
        };
        assert!(crashed.join().is_err());
        assert_eq!(
            rx.try_recv().ok(),
            Some(Input::Decoder {
                session: SessionId(4),
                stream: StreamKind::Camera,
                generation: 3,
                report: DecoderReport::Undecodable
            })
        );
        stop.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            let _guard = ExitGuard {
                reporter,
                stop,
                reported: false,
            };
        })
        .join()
        .expect("clean exit");
        assert!(rx.try_recv().is_err(), "a stopped decoder is quiet");
    }

    /// The decoder is behind and its frame queue is full of garbage when a
    /// flush comes: the flush still arrives (control is its own mailbox,
    /// never dropped), and the frames queued before it are dropped instead
    /// of decoded (they would have made the stream undecodable).
    #[test]
    fn a_flush_survives_a_full_frame_queue_and_drops_what_came_before() {
        use crate::video_encoder::VideoEncoderBuilder;
        let (mut engine, mut probe) = decoders();
        type Parked = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;
        let parked = Parked::default();
        {
            let parked = parked.clone();
            engine.start_with(
                Stream::camera(1),
                Arc::new(FrameSlot::default()),
                move |_, run| {
                    *parked.lock().unwrap() = Some(run);
                    Ok(std::thread::spawn(|| {}))
                },
            );
        }
        for seq in 1..=(FRAME_QUEUE as u64 + 8) {
            engine.on_video(
                Stream::camera(1),
                keyframe(seq, WireCodec::VP9_PROFILE0_LEVEL10_8BIT, vec![0xff; 32]),
            );
        }
        engine.flush(Stream::camera(1));
        // The decoder catches up.
        let run = parked.lock().unwrap().take().expect("the decode thread");
        std::thread::spawn(run);
        let (w, h) = (64u32, 48u32);
        let mut encoder = VideoEncoderBuilder::new(30, 8)
            .set_resolution(w, h)
            .build()
            .unwrap();
        let picture = solid_i420(w as usize, h as usize, 128, 128, 128);
        let frame = encoder
            .encode(0, &picture)
            .unwrap()
            .next()
            .expect("a frame");
        assert!(frame.key);
        engine.on_video(
            Stream::camera(1),
            keyframe(
                1_000,
                WireCodec::VP9_PROFILE0_LEVEL10_8BIT,
                frame.data.to_vec(),
            ),
        );
        assert!(probe.wait(1, DecoderReport::FirstFrame));
        assert!(
            !probe.log.contains(&(1, DecoderReport::Undecodable)),
            "{:?}",
            probe.log
        );
        engine.stop(Stream::camera(1));
    }

    /// VP8 has no decoder here. The stream is named once, and no
    /// keyframe is ever asked for it (the first ask waits for a frame, or
    /// [`FIRST_ASK_GRACE`], so the codec is known by then).
    #[test]
    fn a_vp8_stream_is_named_once_and_never_asked_for_keyframes() {
        let (mut engine, mut probe) = decoders();
        engine.start(Stream::camera(1), Arc::new(FrameSlot::default()));
        // The first frame comes a while after the start, as on a real link.
        std::thread::sleep(Duration::from_millis(100));
        for seq in 1..=5u64 {
            engine.on_video(
                Stream::camera(1),
                keyframe(seq * 10, WireCodec::VP8, vec![0x10, 0x02, 0x00]),
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(FIRST_ASK_GRACE + Duration::from_millis(200));
        probe.poll();
        // Exactly one report, and no keyframe need before it.
        assert_eq!(probe.log, [(1, DecoderReport::Vp8)]);
    }

    fn crafted_key(seq: u64, w: u32, h: u32) -> MediaPacket {
        use videocall_codecs::testing::craft::{keyframe as craft, zero_tile_len};
        keyframe(
            seq,
            WireCodec::VP9_PROFILE0_LEVEL10_8BIT,
            craft(w, h, zero_tile_len(w, h)),
        )
    }

    /// Garbage VP9 keyframes are a failing stream, asked again with
    /// back-off, never given up on.
    #[test]
    fn garbage_vp9_keyframes_back_off_instead_of_giving_up() {
        let (mut engine, mut probe) = decoders();
        engine.start(Stream::camera(2), Arc::new(FrameSlot::default()));
        for seq in 1..=4u64 {
            engine.on_video(
                Stream::camera(2),
                keyframe(
                    seq * 10,
                    WireCodec::VP9_PROFILE0_LEVEL10_8BIT,
                    vec![0xff; 32],
                ),
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(probe.wait(2, DecoderReport::Failing));
        // A good keyframe still decodes.
        engine.on_video(Stream::camera(2), crafted_key(100, 64, 48));
        assert!(probe.wait(2, DecoderReport::FirstFrame));
        assert!(!probe.log.contains(&(2, DecoderReport::Undecodable)));
    }

    /// A camera frame over the camera limit is refused (no decoder
    /// memory for it) and a later keyframe within the limit recovers.
    #[test]
    fn a_frame_over_the_limit_recovers_at_a_later_keyframe() {
        let (mut engine, mut probe) = decoders();
        let slot = Arc::new(FrameSlot::default());
        engine.start(Stream::camera(3), slot.clone());
        engine.on_video(Stream::camera(3), crafted_key(10, 2560, 1440));
        assert!(probe.wait(3, DecoderReport::Failing));
        engine.on_video(Stream::camera(3), crafted_key(20, 64, 48));
        assert!(probe.wait(3, DecoderReport::FirstFrame));
        assert!(slot.0.lock().unwrap().is_some());
        assert!(!probe.log.contains(&(3, DecoderReport::Undecodable)));
    }

    /// A stream that breaks right after its keyframe decoded is
    /// failing, not an ordinary gap, so the core backs its asks off.
    #[test]
    fn a_stream_that_breaks_right_after_a_keyframe_is_failing() {
        let (mut engine, mut probe) = decoders();
        engine.start(Stream::camera(4), Arc::new(FrameSlot::default()));
        engine.on_video(Stream::camera(4), crafted_key(10, 64, 48));
        assert!(probe.wait(4, DecoderReport::FirstFrame));
        let mut broken = keyframe(11, WireCodec::VP9_PROFILE0_LEVEL10_8BIT, vec![0xff; 32]);
        broken.frame_type = "delta".into();
        engine.on_video(Stream::camera(4), broken);
        assert!(probe.wait(4, DecoderReport::Failing));
    }

    /// Behind the newest frame received by more than [`MAX_LAG_MS`],
    /// the backlog goes up to its newest keyframe, if it holds one.
    #[test]
    fn a_lagging_mailbox_skips_to_its_newest_keyframe() {
        let mailbox = Mailbox::default();
        let frame = |seq: u64, key: bool, arrival: u128| {
            let mut encoded = encoded(seq, 10);
            encoded.arrival = arrival;
            encoded.frame.frame_type = if key {
                FrameType::KeyFrame
            } else {
                FrameType::DeltaFrame
            };
            encoded
        };
        for (seq, key, at) in [
            (1, false, 0),
            (2, true, 100),
            (3, false, 200),
            (4, true, 600),
            (5, false, 700),
        ] {
            mailbox.push_frame(frame(seq, key, at));
        }
        assert_eq!(mailbox.lock().newest_arrival, Some(700));
        assert!(mailbox.lags(300));
        assert!(!mailbox.lags(500));
        assert!(mailbox.skip_to_keyframe());
        let Mail::Frame(next) = mailbox.next(Some(Duration::ZERO)) else {
            panic!("a frame");
        };
        assert_eq!(next.frame.sequence_number, 4);
        assert_eq!(mailbox.lock().bytes, 10, "frame 5 is left");
        // No keyframe left: the backlog is dropped, nothing to resume at.
        assert!(!mailbox.skip_to_keyframe());
        assert!(mailbox.lock().frames.is_empty());
        assert_eq!(mailbox.lock().bytes, 0);
    }

    /// The pixel budget allows a burst of a second's worth, then
    /// refuses until the rate has paid the debt back.
    #[test]
    fn the_pixel_budget_refuses_past_its_rate() {
        let start = Instant::now();
        let mut budget = PixelBudget::new(1_000, start);
        assert!(budget.allows(start));
        budget.charge(1_500, start);
        assert!(!budget.allows(start));
        assert!(!budget.allows(start + Duration::from_millis(400)));
        assert!(budget.allows(start + Duration::from_millis(600)));
        // Saving up is capped at one second's worth.
        let later = start + Duration::from_secs(60);
        assert!(budget.allows(later));
        budget.charge(1_001, later);
        assert!(!budget.allows(later));
        assert_eq!(pixel_rate(StreamKind::Camera), 1920 * 1088 * 60 * 3 / 2);
        assert_eq!(pixel_rate(StreamKind::Screen), 3840 * 2160 * 30 * 3 / 2);
    }

    #[test]
    fn our_own_encoder_decodes_into_the_slot() {
        use crate::video_encoder::VideoEncoderBuilder;
        let (w, h) = (64u32, 48u32);
        let mut encoder = VideoEncoderBuilder::new(30, 8)
            .set_resolution(w, h)
            .build()
            .unwrap();
        let picture = solid_i420(w as usize, h as usize, 128, 128, 128);
        let frames: Vec<(Vec<u8>, bool)> = (0..3)
            .flat_map(|pts| {
                encoder
                    .encode(pts, &picture)
                    .unwrap()
                    .map(|f| (f.data.to_vec(), f.key))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(frames[0].1, "first frame is a keyframe");
        let slot = Arc::new(FrameSlot::default());
        let (mut engine, mut probe) = decoders();
        engine.set_tiles(StreamKind::Camera, &[(SessionId(1), 32, 32)]);
        engine.start(Stream::camera(1), slot.clone());
        for (seq, (data, key)) in frames.into_iter().enumerate() {
            let mut media = keyframe(seq as u64 + 1, WireCodec::VP9_PROFILE0_LEVEL10_8BIT, data);
            if !key {
                media.frame_type = "delta".into();
            }
            engine.on_video(Stream::camera(1), media);
        }
        assert!(probe.wait(1, DecoderReport::FirstFrame));
        let tile = slot.0.lock().unwrap().clone().expect("a frame");
        assert_eq!((tile.w, tile.h), (32, 24));
        assert_eq!(tile.rgb.len(), 32 * 24 * 3);
    }

    /// Real VP9 bitstreams through the engine into a slot: a recorded libvpx
    /// stream and the pure-Rust encoder.
    mod vp9_streams {
        use super::*;
        use videocall_codecs::encoder::{Encodable, EncoderConfig};
        use videocall_codecs::testing::{fixtures, i420::gradient};
        use videocall_codecs::vp9::Vp9Encoder;

        fn packet(seq: u64, codec: WireCodec, data: Vec<u8>, key: bool) -> MediaPacket {
            let mut media = keyframe(seq, codec, data);
            if !key {
                media.frame_type = "delta".into();
            }
            media
        }

        fn wait_for_size(slot: &FrameSlot, w: u16, h: u16) -> bool {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Some(tile) = slot.0.lock().unwrap().clone() {
                    if (tile.w, tile.h) == (w, h) {
                        return true;
                    }
                    // Play the screen: draw what is there.
                    slot.mark_drawn(tile.seq);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        }

        /// libvpx's 128x72 to 64x36 switch with no keyframe
        /// (`fixtures::vp9_tier_switch`), decoded through scaled references.
        #[test]
        fn vp9_tier_switch_without_keyframe_reaches_the_slot() {
            let slot = Arc::new(FrameSlot::default());
            let (mut engine, mut probe) = decoders();
            // A wide tile: the picture height decides the fit.
            engine.set_tiles(StreamKind::Camera, &[(SessionId(1), 200, 36)]);
            engine.start(Stream::camera(1), slot.clone());
            for (i, data) in fixtures::vp9_tier_switch().into_iter().enumerate() {
                let key = fixtures::vp9_is_keyframe(&data);
                assert!(i < 4 || !key, "the switch must be a delta frame");
                engine.on_video(
                    Stream::camera(1),
                    packet(
                        i as u64 + 1,
                        WireCodec::VP9_PROFILE0_LEVEL10_8BIT,
                        data,
                        key,
                    ),
                );
                if i == 3 {
                    assert!(wait_for_size(&slot, 64, 36), "first tier decoded");
                }
            }
            // 128x72 and 64x36 both fit a 200x36 tile at 64x36; prove the
            // second tier decoded by its sequence advancing past the first.
            assert!(probe.wait(1, DecoderReport::FirstFrame));
            let deadline = Instant::now() + Duration::from_secs(3);
            while slot.0.lock().unwrap().as_ref().map_or(0, |t| t.seq) < 8
                && Instant::now() < deadline
            {
                draw(&slot);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(slot.0.lock().unwrap().as_ref().map(|t| t.seq), Some(8));
        }

        /// A decoder started mid-stream waits on deltas past one report
        /// interval, so its keyframe need is latched when the keyframe
        /// comes. Once a picture decodes it never says it needs one again,
        /// and its last word is that it decodes.
        #[test]
        fn a_decoder_that_decodes_never_reports_a_stale_keyframe_need() {
            let mut encoder = Vp9Encoder::new(EncoderConfig {
                width: 64,
                height: 36,
                framerate: 15,
                bitrate_kbps: 200,
                // Keyframes only when the test asks for one.
                keyframe_interval: u32::MAX,
                min_quantizer: 20,
                max_quantizer: 50,
                cpu_used: 7,
            })
            .unwrap();
            let slot = Arc::new(FrameSlot::default());
            let (mut engine, mut probe) = decoders();
            engine.start(Stream::screen(1), slot.clone());
            let mut seq = 0;
            let mut send = |engine: &mut VideoDecoders, key: bool, skip: bool| {
                if key {
                    encoder.force_keyframe();
                }
                let picture = gradient(64, 36, seq as u32);
                if let Some(p) = encoder.encode(seq as i64, &picture).unwrap() {
                    if !skip {
                        engine.on_video(
                            Stream::screen(1),
                            packet(
                                seq,
                                WireCodec::VP9_PROFILE0_LEVEL10_8BIT,
                                p.data,
                                p.is_keyframe,
                            ),
                        );
                    }
                }
                seq += 1;
            };
            // The keyframe went by before this decoder started.
            send(&mut engine, true, true);
            let waiting = Instant::now();
            while waiting.elapsed() < NEED_KEYFRAME_REPORT_INTERVAL + Duration::from_millis(400) {
                send(&mut engine, false, false);
                std::thread::sleep(Duration::from_millis(66));
            }
            send(&mut engine, true, false);
            let decoding = Instant::now();
            while decoding.elapsed() < NEED_KEYFRAME_REPORT_INTERVAL * 2 {
                send(&mut engine, false, false);
                draw(&slot);
                std::thread::sleep(Duration::from_millis(66));
            }
            probe.poll();
            let first = probe
                .log
                .iter()
                .position(|r| *r == (1, DecoderReport::FirstFrame))
                .expect("it decoded");
            assert!(
                !probe.log[first..].contains(&(1, DecoderReport::NeedKeyframe)),
                "{:?}",
                probe.log
            );
        }
    }
}
