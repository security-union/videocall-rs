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

//! The audio output actor: one NetEq per peer, mixed in the output device's
//! callback.
//!
//! The actor is the realtime callback, which owns the [`Mixer`] outright: no
//! lock is ever taken on the realtime thread. It has two mailboxes, both
//! drained with `try_recv` at the top of every 10 ms period:
//!
//! - control ([`AudioMsg`]: add, remove, flush a peer), unbounded and
//!   drained first, so a stalled callback can drop packets but never a peer.
//!   Only the core's effects write to it and the core caps the roster.
//! - media ([`AudioInsert`]), bounded at [`MEDIA_QUEUE`]; a full queue drops
//!   the insert (counted). The pipeline turns each AUDIO packet into these
//!   RTP-timed inserts ([`AudioIngest`]) before they get here.
//!
//! NetEqs and payloads the callback is done with go back over a third queue
//! and are freed off the realtime thread, by the `audio-out` thread that
//! owns the cpal stream. [`AudioHandle`] is the cheap, cloneable way in; the
//! thread stops when the last handle is dropped. If the output device goes
//! away the actor says so with an [`Input::Notice`] on the driver's queue.
//! The user can move playback to another device mid-call; see
//! [`AudioHandle`].
//!
//! One honest cost: NetEq's own `insert_packet` allocates, and it runs in
//! the callback. That is a short heap operation, not a lock or a syscall,
//! and it keeps NetEq single-threaded as it was designed.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SizedSample, StreamConfig};
use neteq::api::{Clock, SystemClock};
use neteq::ingest::{unpack_red, RtpMapping, RtpTimestampMapper};
use neteq::{AudioFrame, Config, NetEq, RtpHeader, RtpPacketInfo, SdpAudioFormat};
use tracing::{debug, info, warn};
use videocall_types::protos::media_packet::MediaPacket;

use crate::driver::{EventSender, Input};

/// The `AudioMetadata.audio_format` value that marks a RED payload, the
/// same string the browser client sends and checks.
const RED_AUDIO_FORMAT: &str = "opus-red";

/// NetEq's output rate (Opus is always 48 kHz on the RTP clock).
pub const NETEQ_RATE: u32 = 48_000;
/// One NetEq `get_audio`: 10 ms at 48 kHz, mono.
const FRAME: usize = 480;
const OPUS_PAYLOAD_TYPE: u8 = 111;
const SSRC: u32 = 0x1234_5678;
/// Inserts queued for the callback. At 50 packets/s per peer, 1024 covers
/// several seconds of a large call if the device stalls. Peer commands
/// have their own queue (see [`MixerSender`]).
pub const MEDIA_QUEUE: usize = 1024;
/// Sequences remembered per peer to spot what RED already delivered.
const RED_HISTORY: usize = 64;
/// Largest audio payload we decode. An Opus packet tops out near 1275
/// bytes per frame; RED carries two. Anything bigger is not real audio.
pub const MAX_AUDIO_PAYLOAD: usize = 4096;

/// The callback's control mailbox: never dropped.
pub enum AudioMsg {
    AddPeer {
        session_id: u64,
        neteq: Box<NetEq>,
        level: Arc<AtomicU32>,
    },
    RemovePeer(u64),
    Flush(u64),
}

/// The callback's media mailbox: one NetEq insert, dropped when full.
pub struct AudioInsert {
    pub session_id: u64,
    pub mapping: RtpMapping,
    pub payload: Vec<u8>,
    pub receive_time_us: i64,
}

/// What the callback hands back to be freed elsewhere.
pub enum Retired {
    NetEq(Box<NetEq>),
    Payload(Vec<u8>),
}

/// A NetEq set up for one mono Opus stream.
pub fn new_neteq() -> anyhow::Result<Box<NetEq>> {
    let config = Config {
        sample_rate_hz: NETEQ_RATE as i32,
        enable_muted_state: true,
        ..Config::default()
    };
    let mut neteq = NetEq::builder(config).build();
    if !neteq.register_payload_type(
        i32::from(OPUS_PAYLOAD_TYPE),
        &SdpAudioFormat::new("opus", NETEQ_RATE as i32, 2),
    ) {
        anyhow::bail!("NetEq rejected the Opus payload type");
    }
    neteq.create_decoder(i32::from(OPUS_PAYLOAD_TYPE));
    Ok(Box::new(neteq))
}

/// Turns one peer's AUDIO packets into NetEq inserts. Lives on the pipeline
/// side, so the callback only ever sees ready-made RTP headers.
#[derive(Default)]
pub struct AudioIngest {
    mapper: RtpTimestampMapper,
    seen: VecDeque<u64>,
}

impl AudioIngest {
    pub fn new() -> Self {
        Self::default()
    }

    fn remember(&mut self, seq: u64) {
        if self.seen.len() >= RED_HISTORY {
            self.seen.pop_front();
        }
        self.seen.push_back(seq);
    }

    /// The inserts for one packet: the primary frame, plus a RED-recovered
    /// frame if it carries one we never got. Malformed input yields nothing.
    pub fn ingest(&mut self, media: &MediaPacket) -> Vec<(RtpMapping, Vec<u8>)> {
        if media.data.len() > MAX_AUDIO_PAYLOAD {
            debug!("dropping a {}-byte audio packet", media.data.len());
            return Vec::new();
        }
        let Some(meta) = media.audio_metadata.as_ref() else {
            return Vec::new();
        };
        let seq = meta.sequence;
        let duplicate = self.seen.contains(&seq);
        self.remember(seq);
        if duplicate {
            return Vec::new();
        }
        let red = (meta.audio_format == RED_AUDIO_FORMAT)
            .then(|| unpack_red(&media.data))
            .flatten();
        let mut out = Vec::with_capacity(2);
        match red {
            Some(red) => {
                let Some(primary) = self.mapper.map(seq, media.timestamp, red.primary) else {
                    return out;
                };
                let lost = u64::from(red.redundant_seq);
                if !red.redundant.is_empty() && !self.seen.contains(&lost) {
                    if let Some(recovered) = self.mapper.map_red_recovered(seq, red.redundant_seq) {
                        self.remember(lost);
                        out.push((recovered, red.redundant.to_vec()));
                    }
                }
                out.push((primary, red.primary.to_vec()));
            }
            None if meta.audio_format == RED_AUDIO_FORMAT => {
                debug!("dropping a malformed RED audio packet (seq {seq})");
            }
            None => {
                if let Some(mapping) = self.mapper.map(seq, media.timestamp, &media.data) {
                    out.push((mapping, media.data.clone()));
                }
            }
        }
        out
    }
}

/// Microseconds on NetEq's clock, for `RtpPacketInfo`'s receive time.
pub fn receive_time_us() -> i64 {
    SystemClock.current_time_us()
}

/// Changes a mono stream's rate by linear interpolation. Good enough for
/// speech; only used when a device cannot run at 48 kHz: playback turns
/// the 48 kHz mix into the device's rate ([`Resampler::new`], pulled), and
/// capture turns the device's rate into Opus's 48 kHz
/// ([`Resampler::between`], pushed).
#[derive(Debug, Clone)]
pub struct Resampler {
    step: f64,
    frac: f64,
    prev: f32,
    next: f32,
    /// Input samples seen, up to the two interpolation needs.
    filled: u8,
}

impl Resampler {
    /// From the 48 kHz mix to `device_rate`.
    pub fn new(device_rate: u32) -> Self {
        Self::between(NETEQ_RATE, device_rate)
    }

    /// From `from_rate` to `to_rate`.
    pub fn between(from_rate: u32, to_rate: u32) -> Self {
        Self {
            step: f64::from(from_rate.max(1)) / f64::from(to_rate.max(1)),
            frac: 0.0,
            prev: 0.0,
            next: 0.0,
            filled: 0,
        }
    }

    /// The next output sample, pulling input samples from `source`.
    pub fn next(&mut self, mut source: impl FnMut() -> f32) -> f32 {
        if self.filled < 2 {
            self.prev = source();
            self.next = source();
            self.filled = 2;
        }
        while self.frac >= 1.0 {
            self.prev = self.next;
            self.next = source();
            self.frac -= 1.0;
        }
        self.emit()
    }

    /// Feeds `input` and appends every output sample it completes to
    /// `out`: the same samples [`Resampler::next`] would give, for a
    /// source that pushes (a capture callback).
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        for &sample in input {
            match self.filled {
                0 => {
                    self.prev = sample;
                    self.filled = 1;
                    continue;
                }
                1 => {
                    self.next = sample;
                    self.filled = 2;
                }
                // The loop below stopped at `frac >= 1`: this is the
                // sample it was waiting for.
                _ => {
                    self.prev = self.next;
                    self.next = sample;
                    self.frac -= 1.0;
                }
            }
            while self.frac < 1.0 {
                out.push(self.emit());
            }
        }
    }

    fn emit(&mut self) -> f32 {
        let out = self.prev + (self.next - self.prev) * self.frac as f32;
        self.frac += self.step;
        out
    }
}

struct PeerVoice {
    session_id: u64,
    neteq: Box<NetEq>,
    level: Arc<AtomicU32>,
    smoothed: f32,
}

/// The pipeline's side of the callback's two mailboxes. Cheap to clone.
#[derive(Clone)]
pub struct MixerSender {
    /// AddPeer, RemovePeer, Flush: never dropped. Unbounded, and bounded in
    /// practice by roster changes (the core caps the roster).
    control: Sender<AudioMsg>,
    /// Inserts: dropped when the callback is behind.
    media: SyncSender<AudioInsert>,
    dropped: Arc<AtomicU64>,
    /// The output device is gone: nothing drains either queue any more, so
    /// nothing is queued (else roster churn would grow `control` with
    /// fresh NetEqs for good).
    dead: Arc<AtomicBool>,
}

impl MixerSender {
    /// Queues a peer command; never dropped while the device plays.
    pub fn control(&self, msg: AudioMsg) {
        if self.is_dead() {
            return;
        }
        // Only fails once the callback is gone, and then nothing plays.
        let _ = self.control.send(msg);
    }

    /// The device went away: later sends are dropped at once.
    pub fn mark_dead(&self) {
        self.dead.store(true, Ordering::Relaxed);
    }

    /// See [`MixerSender::mark_dead`].
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }

    /// Queues an insert unless the callback is behind (then it is counted
    /// and dropped). Never waits.
    pub fn insert(&self, insert: AudioInsert) {
        if self.is_dead() {
            return;
        }
        if self.media.try_send(insert).is_err() {
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() {
                warn!("audio insert queue full: {dropped} dropped so far");
            }
        }
    }

    /// Inserts dropped so far.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// A connected sender and mixer for a device at `device_rate` playing up to
/// `max_voices` peers, plus the queue of what the mixer retires.
pub fn mixer_channel(
    device_rate: u32,
    max_voices: usize,
) -> (MixerSender, Mixer, Receiver<Retired>) {
    let (control, control_rx) = channel();
    let (media, media_rx) = sync_channel(MEDIA_QUEUE);
    let (retired_tx, retired_rx) = sync_channel::<Retired>(MEDIA_QUEUE);
    let sender = MixerSender {
        control,
        media,
        dropped: Arc::new(AtomicU64::new(0)),
        dead: Arc::new(AtomicBool::new(false)),
    };
    let mixer = Mixer::new(control_rx, media_rx, retired_tx, device_rate, max_voices);
    (sender, mixer, retired_rx)
}

/// The callback's state. Everything here is touched only by the callback.
pub struct Mixer {
    control: Receiver<AudioMsg>,
    media: Receiver<AudioInsert>,
    retired: SyncSender<Retired>,
    voices: Vec<PeerVoice>,
    frame: AudioFrame,
    mix: [f32; FRAME],
    pos: usize,
    resampler: Option<Resampler>,
}

impl Mixer {
    /// A mixer reading peer commands from `control` and inserts from
    /// `media`. Room for `max_voices` peers is reserved here, off the
    /// realtime thread, so the callback never grows it: size it to the
    /// roster limit.
    pub fn new(
        control: Receiver<AudioMsg>,
        media: Receiver<AudioInsert>,
        retired: SyncSender<Retired>,
        device_rate: u32,
        max_voices: usize,
    ) -> Self {
        Self {
            control,
            media,
            retired,
            voices: Vec::with_capacity(max_voices),
            frame: AudioFrame::new(),
            mix: [0.0; FRAME],
            pos: FRAME,
            resampler: (device_rate != NETEQ_RATE).then(|| Resampler::new(device_rate)),
        }
    }

    fn retire(&self, item: Retired) {
        // If the reaper is behind, freeing here is the lesser evil.
        if let Err(TrySendError::Full(item) | TrySendError::Disconnected(item)) =
            self.retired.try_send(item)
        {
            drop(item);
        }
    }

    fn apply_commands(&mut self) {
        // Peer commands first: an insert for a peer added in the same
        // period then finds its voice.
        while let Ok(msg) = self.control.try_recv() {
            self.apply(msg);
        }
        while let Ok(insert) = self.media.try_recv() {
            self.insert(insert);
        }
    }

    fn insert(&mut self, insert: AudioInsert) {
        let AudioInsert {
            session_id,
            mapping,
            payload,
            receive_time_us,
        } = insert;
        if let Some(voice) = self.voices.iter_mut().find(|v| v.session_id == session_id) {
            let header = RtpHeader {
                marker_bit: false,
                payload_type: OPUS_PAYLOAD_TYPE,
                sequence_number: mapping.sequence_number,
                timestamp: mapping.timestamp,
                ssrc: SSRC,
            };
            let info = RtpPacketInfo::new(&header, Some(receive_time_us));
            let _ = voice.neteq.insert_packet(&header, &payload, info);
        }
        self.retire(Retired::Payload(payload));
    }

    fn apply(&mut self, msg: AudioMsg) {
        match msg {
            AudioMsg::AddPeer {
                session_id,
                neteq,
                level,
            } => {
                if self.voices.iter().any(|v| v.session_id == session_id) {
                    self.retire(Retired::NetEq(neteq));
                } else if self.voices.len() < self.voices.capacity() {
                    self.voices.push(PeerVoice {
                        session_id,
                        neteq,
                        level,
                        smoothed: 0.0,
                    });
                } else {
                    // Never grow on the realtime thread.
                    self.retire(Retired::NetEq(neteq));
                }
            }
            AudioMsg::RemovePeer(session_id) => {
                if let Some(index) = self.voices.iter().position(|v| v.session_id == session_id) {
                    let voice = self.voices.swap_remove(index);
                    voice.level.store(0, Ordering::Relaxed);
                    self.retire(Retired::NetEq(voice.neteq));
                }
            }
            AudioMsg::Flush(session_id) => {
                if let Some(voice) = self.voices.iter_mut().find(|v| v.session_id == session_id) {
                    voice.neteq.flush_buffers();
                }
            }
        }
    }

    /// Mixes the next 10 ms from every peer.
    fn refill(&mut self) {
        self.apply_commands();
        self.mix.fill(0.0);
        for voice in &mut self.voices {
            let mut energy = 0.0f32;
            if let Ok(status) = voice.neteq.get_audio(&mut self.frame, None) {
                if !status.muted {
                    for (out, &sample) in self.mix.iter_mut().zip(self.frame.data()) {
                        let s = f32::from(sample) / 32768.0;
                        *out += s;
                        energy += s * s;
                    }
                }
            }
            let rms = (energy / FRAME as f32).sqrt();
            // Fast attack, slow release, so the meter reads like speech.
            let alpha = if rms > voice.smoothed { 0.5 } else { 0.1 };
            voice.smoothed += (rms - voice.smoothed) * alpha;
            voice
                .level
                .store(voice.smoothed.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        }
        for sample in &mut self.mix {
            *sample = sample.clamp(-1.0, 1.0);
        }
        self.pos = 0;
    }

    fn next_48k(&mut self) -> f32 {
        if self.pos >= FRAME {
            self.refill();
        }
        let sample = self.mix[self.pos];
        self.pos += 1;
        sample
    }

    fn next_sample(&mut self) -> f32 {
        match self.resampler.take() {
            Some(mut resampler) => {
                let sample = resampler.next(|| self.next_48k());
                self.resampler = Some(resampler);
                sample
            }
            None => self.next_48k(),
        }
    }

    /// After a panic: every voice gets a fresh NetEq (we cannot tell which one
    /// broke). This allocates on the realtime thread, once, on a path that
    /// should never run.
    pub fn reset(&mut self) {
        let mut voices = std::mem::take(&mut self.voices);
        voices.retain_mut(|voice| match new_neteq() {
            Ok(neteq) => {
                let old = std::mem::replace(&mut voice.neteq, neteq);
                self.retire(Retired::NetEq(old));
                voice.smoothed = 0.0;
                true
            }
            Err(_) => false,
        });
        self.voices = voices;
        self.mix.fill(0.0);
        self.pos = FRAME;
    }

    /// Fills an interleaved device buffer with the same mono mix on every
    /// channel.
    pub fn fill<T: SizedSample + cpal::FromSample<f32>>(&mut self, out: &mut [T], channels: usize) {
        for frame in out.chunks_mut(channels.max(1)) {
            let value = T::from_sample(self.next_sample());
            frame.fill(value);
        }
    }
}

/// The pipeline's handle on the audio output actor. Cheap to clone; every
/// method only sends. The `audio-out` thread stops when the last clone is
/// dropped (and that drop joins it: drop it off the async runtime).
///
/// A speaker switch ([`AudioHandle::switch_output`]) opens the new device on
/// the `audio-out` thread while the old one keeps playing. Once it plays,
/// every peer gets a fresh voice on the new mixer, the handle points at the
/// new mailboxes, and the old stream (with its mixer and queues) is dropped.
/// If it fails, nothing changes. A dead device (see [`MixerSender`]) is
/// revived the same way: the new mailboxes are not dead.
#[derive(Clone)]
pub struct AudioHandle {
    shared: Arc<Shared>,
    _owner: Arc<AudioThread>,
}

/// What the pipeline and the `audio-out` thread share.
struct Shared {
    /// The current mixer's mailboxes. Read on every insert (an uncontended
    /// read lock off the realtime thread); written once per switch.
    commands: RwLock<MixerSender>,
    /// The peers playing, with their level meters: what a new mixer must
    /// play. Held while a peer is added or removed and while a switch moves
    /// the peers, so no peer is lost between the two mixers.
    peers: Mutex<BTreeMap<u64, Arc<AtomicU32>>>,
    max_voices: usize,
    events: Option<EventSender>,
}

impl Shared {
    fn commands(&self) -> MixerSender {
        match self.commands.read() {
            Ok(commands) => commands.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn peers(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Arc<AtomicU32>>> {
        match self.peers.lock() {
            Ok(peers) => peers,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// The `audio-out` thread's mailbox.
enum OutMsg {
    /// Play through this device from now on; answer `switch`.
    Switch {
        switch: u32,
        device: String,
    },
    Stop,
}

/// Stops and joins the `audio-out` thread when dropped.
struct AudioThread {
    mailbox: Sender<OutMsg>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn pick_device(host: &cpal::Host, name: Option<&str>) -> anyhow::Result<cpal::Device> {
    match name {
        None => host
            .default_output_device()
            .ok_or_else(|| anyhow::anyhow!("no default audio output device")),
        Some(name) => host
            .output_devices()?
            .find(|d| d.name().map(|n| n == name).unwrap_or(false))
            .ok_or_else(|| anyhow::anyhow!("audio output device '{name}' not found")),
    }
}

/// 48 kHz if the device can do it (no resampling), else its default.
fn pick_config(device: &cpal::Device) -> anyhow::Result<(StreamConfig, SampleFormat)> {
    let rate = cpal::SampleRate(NETEQ_RATE);
    if let Ok(configs) = device.supported_output_configs() {
        let mut candidates: Vec<_> = configs
            .filter(|c| c.min_sample_rate() <= rate && rate <= c.max_sample_rate())
            .filter(|c| {
                matches!(
                    c.sample_format(),
                    SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16
                )
            })
            .collect();
        candidates.sort_by_key(|c| (c.sample_format() != SampleFormat::F32, c.channels()));
        if let Some(config) = candidates.into_iter().next() {
            let format = config.sample_format();
            return Ok((config.with_sample_rate(rate).config(), format));
        }
    }
    let default = device.default_output_config()?;
    Ok((default.config(), default.sample_format()))
}

/// An output stream error. A lost device marks the handle dead (the
/// callback no longer drains its queues) and is reported once, to the
/// core (`Event::SpeakerLost`, after the failure text for the notice).
fn on_stream_error(
    device_gone: bool,
    text: &str,
    commands: &MixerSender,
    events: Option<&EventSender>,
) {
    warn!("audio output error: {text}");
    if !device_gone || commands.dead.swap(true, Ordering::Relaxed) {
        return;
    }
    if let Some(events) = events {
        events.blocking_input(Input::Failure(format!("audio playback stopped: {text}")));
        events.blocking_send(videocall_core::model::Event::SpeakerLost);
    }
}

fn build_stream<T: SizedSample + cpal::FromSample<f32>>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut mixer: Mixer,
    commands: MixerSender,
    events: Option<EventSender>,
) -> anyhow::Result<cpal::Stream> {
    let channels = usize::from(config.channels);
    let stream = device.build_output_stream(
        config,
        move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
            // A panic must not cross into the audio driver (that aborts the
            // process). Hostile Opus reaching a decoder is the realistic
            // cause; fresh NetEqs recover.
            let filled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                mixer.fill(out, channels)
            }));
            if filled.is_err() {
                out.fill(T::EQUILIBRIUM);
                mixer.reset();
            }
        },
        move |e| {
            // The device went away: playback is over, and the screen says so.
            let gone = matches!(e, cpal::StreamError::DeviceNotAvailable);
            on_stream_error(gone, &e.to_string(), &commands, events.as_ref());
        },
        None,
    )?;
    Ok(stream)
}

/// One open output: the stream (which owns the mixer) and its mailboxes.
struct Output {
    stream: cpal::Stream,
    commands: MixerSender,
    retired: Receiver<Retired>,
}

/// Opens `name` (or the default) and starts it playing an empty mixer.
fn open_output(
    name: Option<&str>,
    max_voices: usize,
    events: Option<&EventSender>,
) -> anyhow::Result<Output> {
    let host = cpal::default_host();
    let device = pick_device(&host, name)?;
    let (config, format) = pick_config(&device)?;
    info!(
        "audio output: {} at {} Hz, {} channels, {format:?}",
        device.name().unwrap_or_default(),
        config.sample_rate.0,
        config.channels
    );
    let (commands, mixer, retired) = mixer_channel(config.sample_rate.0, max_voices);
    let events = events.cloned();
    let stream = match format {
        SampleFormat::F32 => {
            build_stream::<f32>(&device, &config, mixer, commands.clone(), events)?
        }
        SampleFormat::I16 => {
            build_stream::<i16>(&device, &config, mixer, commands.clone(), events)?
        }
        SampleFormat::U16 => {
            build_stream::<u16>(&device, &config, mixer, commands.clone(), events)?
        }
        other => anyhow::bail!("unsupported output sample format {other:?}"),
    };
    stream.play()?;
    Ok(Output {
        stream,
        commands,
        retired,
    })
}

/// Gives every peer in `shared` a fresh voice on `commands`, then makes it
/// the current mailbox. The peer lock is held throughout, so an add or
/// remove lands either before (and is moved) or after (on the new mixer).
fn move_peers(shared: &Shared, commands: &MixerSender) {
    let peers = shared.peers();
    for (&session_id, level) in peers.iter() {
        match new_neteq() {
            Ok(neteq) => commands.control(AudioMsg::AddPeer {
                session_id,
                neteq,
                level: level.clone(),
            }),
            Err(e) => warn!("couldn't create a NetEq for session {session_id}: {e:#}"),
        }
    }
    match shared.commands.write() {
        Ok(mut current) => *current = commands.clone(),
        Err(poisoned) => *poisoned.into_inner() = commands.clone(),
    }
    drop(peers);
}

/// The `audio-out` thread: owns the stream, frees what the callback
/// retires, and performs switches.
fn run_output(mut output: Option<Output>, shared: Arc<Shared>, mailbox: Receiver<OutMsg>) {
    loop {
        match mailbox.recv_timeout(Duration::from_millis(100)) {
            Ok(OutMsg::Stop) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(OutMsg::Switch { switch, device }) => {
                // The old stream plays on its own thread meanwhile.
                let ok = match open_output(Some(&device), shared.max_voices, shared.events.as_ref())
                {
                    Ok(new) => {
                        move_peers(&shared, &new.commands);
                        if let Some(old) = output.replace(new) {
                            drop(old.stream);
                            while old.retired.try_recv().is_ok() {}
                        }
                        true
                    }
                    Err(e) => {
                        warn!("couldn't switch audio output to {device:?}: {e:#}");
                        if let Some(events) = &shared.events {
                            events.blocking_input(Input::Failure(format!("speaker: {e:#}")));
                        }
                        false
                    }
                };
                if let Some(events) = &shared.events {
                    events.blocking_send(videocall_core::model::Event::Speaker { switch, ok });
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if output.as_ref().is_some_and(|o| o.commands.is_dead()) {
            // The device is gone: drop the stream, and with it the mixer
            // and whatever its queues still hold. A switch revives it.
            output = None;
        }
        if let Some(output) = &output {
            while output.retired.try_recv().is_ok() {}
        }
    }
    drop(output);
}

impl AudioHandle {
    /// Opens the output device and starts playing up to `max_voices` peers
    /// (the roster limit). `device` is a name from
    /// `info --list-audio-devices`, or `None` for the system default. If the
    /// device later goes away, `events` hears an [`Input::Notice`]; speaker
    /// switches are answered there too.
    pub fn start(
        device: Option<String>,
        max_voices: usize,
        events: Option<EventSender>,
    ) -> anyhow::Result<Self> {
        let (mailbox, mailbox_rx) = channel::<OutMsg>();
        let (ready_tx, ready_rx) = sync_channel::<anyhow::Result<Arc<Shared>>>(1);
        // cpal streams are not Send on every platform: the stream lives and
        // dies on this thread, which also frees what the callback retires.
        let thread = std::thread::Builder::new()
            .name("audio-out".into())
            .spawn(move || {
                let output = match open_output(device.as_deref(), max_voices, events.as_ref()) {
                    Ok(output) => output,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let shared = Arc::new(Shared {
                    commands: RwLock::new(output.commands.clone()),
                    peers: Mutex::new(BTreeMap::new()),
                    max_voices,
                    events,
                });
                let _ = ready_tx.send(Ok(shared.clone()));
                run_output(Some(output), shared, mailbox_rx);
            })?;
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(shared)) => Ok(Self {
                shared,
                _owner: Arc::new(AudioThread {
                    mailbox,
                    thread: Some(thread),
                }),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => anyhow::bail!("the audio output device did not open within 10 s"),
        }
    }

    /// Plays through `device` from now on. Answered on the events queue
    /// with `Event::Speaker { switch, ok }`; the old device plays until then.
    pub fn switch_output(&self, switch: u32, device: &str) {
        let msg = OutMsg::Switch {
            switch,
            device: device.to_string(),
        };
        if self._owner.mailbox.send(msg).is_err() {
            if let Some(events) = &self.shared.events {
                events.try_send(videocall_core::model::Event::Speaker { switch, ok: false });
            }
        }
    }

    /// Starts playing a peer. Its level meter is `level`.
    pub fn add_peer(&self, session_id: u64, level: Arc<AtomicU32>) {
        let mut peers = self.shared.peers();
        peers.insert(session_id, level.clone());
        let commands = self.shared.commands();
        if commands.is_dead() {
            // Nothing plays any more; don't build a NetEq to throw away. A
            // switch to another device plays it from the list.
            return;
        }
        match new_neteq() {
            Ok(neteq) => commands.control(AudioMsg::AddPeer {
                session_id,
                neteq,
                level,
            }),
            Err(e) => warn!("couldn't create a NetEq for session {session_id}: {e:#}"),
        }
        drop(peers);
    }

    pub fn remove_peer(&self, session_id: u64) {
        let mut peers = self.shared.peers();
        peers.remove(&session_id);
        self.shared
            .commands()
            .control(AudioMsg::RemovePeer(session_id));
        drop(peers);
    }

    /// Drops buffered audio (after a reconnect).
    pub fn flush(&self, session_id: u64) {
        self.shared.commands().control(AudioMsg::Flush(session_id));
    }

    /// An insert on the media fast path; dropped if the callback is behind.
    pub fn insert(
        &self,
        session_id: u64,
        mapping: RtpMapping,
        payload: Vec<u8>,
        receive_time_us: i64,
    ) {
        let insert = AudioInsert {
            session_id,
            mapping,
            payload,
            receive_time_us,
        };
        match self.shared.commands.read() {
            Ok(commands) => commands.insert(insert),
            Err(poisoned) => poisoned.into_inner().insert(insert),
        }
    }
}

impl Drop for AudioThread {
    fn drop(&mut self) {
        let _ = self.mailbox.send(OutMsg::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use videocall_types::protos::media_packet::AudioMetadata;

    fn audio(seq: u64, data: Vec<u8>, red: bool) -> MediaPacket {
        MediaPacket {
            data,
            timestamp: 1_000.0 + seq as f64 * 20.0,
            audio_metadata: Some(AudioMetadata {
                sequence: seq,
                audio_format: if red {
                    RED_AUDIO_FORMAT.into()
                } else {
                    "opus".into()
                },
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    }

    /// A 20 ms SILK mono Opus TOC byte plus filler.
    fn opus() -> Vec<u8> {
        vec![0x08, 1, 2, 3]
    }

    fn red(primary: &[u8], redundant_seq: u32, redundant: &[u8]) -> Vec<u8> {
        let mut out = (primary.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(primary);
        out.extend_from_slice(&redundant_seq.to_le_bytes());
        out.extend_from_slice(redundant);
        out
    }

    #[test]
    fn oversized_audio_is_dropped() {
        let mut ingest = AudioIngest::new();
        let mut big = opus();
        big.resize(MAX_AUDIO_PAYLOAD + 1, 0);
        assert!(ingest.ingest(&audio(1, big.clone(), false)).is_empty());
        assert!(ingest
            .ingest(&audio(2, red(&big, 1, &opus()), true))
            .is_empty());
        // It does not poison the sequence: the next good packet plays.
        assert_eq!(ingest.ingest(&audio(3, opus(), false)).len(), 1);
    }

    #[test]
    fn plain_packets_map_in_order_and_duplicates_drop() {
        let mut ingest = AudioIngest::new();
        let a = ingest.ingest(&audio(1, opus(), false));
        let b = ingest.ingest(&audio(2, opus(), false));
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(
            b[0].0.sequence_number,
            a[0].0.sequence_number.wrapping_add(1)
        );
        assert_eq!(b[0].0.timestamp, a[0].0.timestamp.wrapping_add(960));
        assert!(ingest.ingest(&audio(2, opus(), false)).is_empty());
    }

    #[test]
    fn red_recovers_a_lost_frame_once() {
        let mut ingest = AudioIngest::new();
        ingest.ingest(&audio(1, red(&opus(), 0, &[]), true));
        // Packet 2 is lost; packet 3 carries it as redundancy.
        let out = ingest.ingest(&audio(3, red(&opus(), 2, &opus()), true));
        assert_eq!(out.len(), 2, "recovered + primary");
        assert!(out[0].0.sequence_number < out[1].0.sequence_number);
        // Packet 4 carries 3, which we have: no duplicate insert.
        let out = ingest.ingest(&audio(4, red(&opus(), 3, &opus()), true));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn malformed_audio_yields_nothing() {
        let mut ingest = AudioIngest::new();
        assert!(ingest
            .ingest(&audio(1, vec![0xff, 0xff, 0xff, 0x7f, 1], true))
            .is_empty());
        assert!(ingest.ingest(&MediaPacket::default()).is_empty());
    }

    #[test]
    fn resampler_keeps_rate_and_shape() {
        // 48 kHz -> 44.1 kHz: 4410 outputs pull about 4800 inputs.
        let mut resampler = Resampler::new(44_100);
        let mut pulled = 0usize;
        let mut outputs = Vec::new();
        for _ in 0..4410 {
            outputs.push(resampler.next(|| {
                pulled += 1;
                (pulled as f32 / 4800.0).min(1.0)
            }));
        }
        assert!((4798..=4803).contains(&pulled), "pulled {pulled}");
        // A ramp stays a monotonic ramp.
        assert!(outputs.windows(2).all(|w| w[1] >= w[0]));
    }

    /// Pushing gives the samples pulling does, in any block sizes.
    #[test]
    fn a_pushed_resampler_matches_the_pulled_one() {
        let input: Vec<f32> = (0..4410).map(|n| (n as f32 * 0.013).sin()).collect();
        let mut pushed = Vec::new();
        let mut resampler = Resampler::between(44_100, 48_000);
        for block in input.chunks(97) {
            resampler.push(block, &mut pushed);
        }
        assert!((4797..=4800).contains(&pushed.len()), "{}", pushed.len());
        let mut source = input.iter().copied();
        let mut pulled = Resampler::between(44_100, 48_000);
        for (index, sample) in pushed.iter().enumerate() {
            let expected = pulled.next(|| source.next().unwrap_or(0.0));
            assert!((expected - sample).abs() < 1e-6, "sample {index}");
        }
    }

    fn add(sender: &MixerSender, session_id: u64) {
        sender.control(AudioMsg::AddPeer {
            session_id,
            neteq: new_neteq().unwrap(),
            level: Arc::new(AtomicU32::new(0)),
        });
    }

    fn insert(sender: &MixerSender, session_id: u64) {
        let (mapping, payload) = AudioIngest::new()
            .ingest(&audio(1, opus(), false))
            .remove(0);
        sender.insert(AudioInsert {
            session_id,
            mapping,
            payload,
            receive_time_us: 0,
        });
    }

    /// After the device goes away nothing drains the queues, so nothing
    /// more is queued, and the core hears of it once however often cpal
    /// repeats the error.
    #[test]
    fn a_lost_device_stops_queueing_and_says_so_once() {
        let (sender, mixer, _retired) = mixer_channel(NETEQ_RATE, 8);
        add(&sender, 1);
        let (events, mut rx) = crate::driver::queue();
        on_stream_error(false, "underrun", &sender, Some(&events));
        assert!(!sender.is_dead(), "an underrun is not a lost device");
        for _ in 0..3 {
            on_stream_error(true, "device gone", &sender, Some(&events));
        }
        assert!(sender.is_dead());
        assert!(matches!(rx.try_recv(), Ok(Input::Failure(text)) if text.contains("device gone")));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Event(videocall_core::model::Event::SpeakerLost))
        ));
        assert!(rx.try_recv().is_err(), "said once");
        for session_id in 2..100 {
            add(&sender, session_id);
            insert(&sender, session_id);
        }
        let queued = mixer.control.try_iter().count();
        assert_eq!(queued, 1, "only what came before the loss");
        assert_eq!(mixer.media.try_iter().count(), 0);
    }

    /// The roster allows 255 peers: every one of them gets a voice, and
    /// the room for them was reserved before the callback ran.
    #[test]
    fn every_roster_peer_gets_a_voice() {
        let (sender, mut mixer, _retired) = mixer_channel(NETEQ_RATE, 255);
        for session_id in 0..255 {
            add(&sender, session_id);
        }
        let mut out = vec![0.0f32; 960];
        mixer.fill(&mut out, 1);
        assert_eq!(mixer.voices.len(), 255);
        assert_eq!(mixer.voices.capacity(), 255, "never grown");
    }

    /// A stalled callback: the insert queue fills and overflows. The peer
    /// commands queued behind it still all arrive.
    #[test]
    fn peer_commands_survive_a_full_insert_queue() {
        let (sender, mut mixer, _retired) = mixer_channel(NETEQ_RATE, 16);
        add(&sender, 1);
        for _ in 0..MEDIA_QUEUE * 2 {
            insert(&sender, 1);
        }
        add(&sender, 2);
        sender.control(AudioMsg::RemovePeer(1));
        sender.control(AudioMsg::Flush(2));
        assert!(sender.dropped() >= MEDIA_QUEUE as u64);
        let mut out = vec![0.0f32; 960];
        mixer.fill(&mut out, 1);
        let sessions: Vec<u64> = mixer.voices.iter().map(|v| v.session_id).collect();
        assert_eq!(sessions, vec![2], "1 removed, 2 added");
    }

    #[test]
    fn mixer_plays_silence_and_tracks_peers_without_a_device() {
        let (sender, mut mixer, retired_rx) = mixer_channel(NETEQ_RATE, 16);
        let level = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        sender.control(AudioMsg::AddPeer {
            session_id: 9,
            neteq: new_neteq().unwrap(),
            level: level.clone(),
        });
        let mut out = vec![1.0f32; 2 * 960];
        mixer.fill(&mut out, 2);
        assert!(out.iter().all(|s| *s == 0.0));
        assert_eq!(mixer.voices.len(), 1);
        assert!(f32::from_bits(level.load(Ordering::Relaxed)) < 1.0);
        sender.control(AudioMsg::RemovePeer(9));
        mixer.fill(&mut out, 2);
        assert!(mixer.voices.is_empty());
        assert!(matches!(retired_rx.try_recv(), Ok(Retired::NetEq(_))));
    }

    /// A switch moves every peer to the new mixer and points the handle at
    /// it; a dead device's mailboxes are left behind, so playback revives.
    #[test]
    fn a_switch_moves_every_peer_to_the_new_mixer() {
        let (old, _old_mixer, _old_retired) = mixer_channel(NETEQ_RATE, 4);
        old.mark_dead();
        let shared = Shared {
            commands: RwLock::new(old),
            peers: Mutex::new(BTreeMap::new()),
            max_voices: 4,
            events: None,
        };
        for session in [7, 9] {
            shared.peers().insert(session, Arc::new(AtomicU32::new(0)));
        }
        let (new, mut mixer, _retired) = mixer_channel(NETEQ_RATE, 4);
        move_peers(&shared, &new);
        assert!(!shared.commands().is_dead(), "the new device plays");
        insert(&shared.commands(), 9);
        mixer.apply_commands();
        let mut sessions: Vec<u64> = mixer.voices.iter().map(|v| v.session_id).collect();
        sessions.sort_unstable();
        assert_eq!(sessions, vec![7, 9]);
        assert!(
            mixer.media.try_recv().is_err(),
            "the insert reached the new mixer"
        );
    }
}
