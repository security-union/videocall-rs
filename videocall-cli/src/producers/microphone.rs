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

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use protobuf::Message;
use ropus::{Application, Channels, Encoder};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tracing::{debug, error, info};
use videocall_types::protos::media_packet::media_packet::MediaType;
use videocall_types::protos::media_packet::{AudioMetadata, MediaPacket};
use videocall_types::protos::packet_wrapper::packet_wrapper::PacketType;
use videocall_types::protos::packet_wrapper::PacketWrapper;

use super::{FaultSender, PanicGuard};

/// How long `start` waits for the input stream to open and play.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum encoded Opus packet size in bytes for a 20 ms mono VoIP frame.
/// 4000 is the conventional Opus max-packet upper bound and leaves headroom.
const MAX_OPUS_PACKET: usize = 4000;

/// Opus encode rate: the wire format and every receiver's NetEq assume it,
/// as the browser's microphone does.
const OPUS_RATE: u32 = 48_000;

/// Samples in one 20 ms frame at [`OPUS_RATE`].
const OPUS_FRAME: usize = (OPUS_RATE / 50) as usize;

/// Capture blocks at the device's rate in, 20 ms mono frames at 48 kHz
/// out: down-mixed, resampled when the device runs at another rate
/// (44.1 kHz USB headsets, 96 kHz interfaces), cut into frames.
struct MicFramer {
    channels: usize,
    resampler: Option<crate::call::audio::Resampler>,
    /// Mono samples at the device's rate, before resampling.
    mono: Vec<f32>,
    /// 48 kHz samples not yet framed.
    pending: Vec<f32>,
}

impl MicFramer {
    fn new(device_rate: u32, channels: usize) -> Self {
        Self {
            channels: channels.max(1),
            resampler: (device_rate != OPUS_RATE)
                .then(|| crate::call::audio::Resampler::between(device_rate, OPUS_RATE)),
            mono: Vec::new(),
            pending: Vec::with_capacity(OPUS_FRAME * 2),
        }
    }

    /// Feeds one interleaved block and calls `frame` with each finished
    /// 20 ms frame, in order.
    fn push(&mut self, data: impl IntoIterator<Item = f32>, mut frame: impl FnMut(&[f32])) {
        let channels = self.channels;
        let scale = 1.0 / channels as f32;
        let target = if self.resampler.is_some() {
            &mut self.mono
        } else {
            &mut self.pending
        };
        let mut sum = 0.0;
        for (index, sample) in data.into_iter().enumerate() {
            sum += sample;
            if index % channels == channels - 1 {
                target.push(sum * scale);
                sum = 0.0;
            }
        }
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.push(&self.mono, &mut self.pending);
            self.mono.clear();
        }
        let mut start = 0;
        while self.pending.len() - start >= OPUS_FRAME {
            frame(&self.pending[start..start + OPUS_FRAME]);
            start += OPUS_FRAME;
        }
        self.pending.drain(..start);
    }
}

/// Microphone capture and Opus encoding on one thread. One daemon runs once:
/// after [`MicrophoneDaemon::stop`], build a new one to start again.
pub struct MicrophoneDaemon {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<anyhow::Result<()>>>,
    level: Arc<AtomicU32>,
    faults: Option<FaultSender>,
}

impl Default for MicrophoneDaemon {
    fn default() -> Self {
        Self::new()
    }
}

impl MicrophoneDaemon {
    pub fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            handles: vec![],
            level: Arc::new(AtomicU32::new(0)),
            faults: None,
        }
    }

    /// Reports a stream that dies while running (device unplugged) or a
    /// crashed capture thread on `faults`, once. Without it a dead stream
    /// is only logged.
    pub fn with_faults(mut self, faults: FaultSender) -> Self {
        self.faults = Some(faults);
        self
    }

    /// Writes the input level into `level` instead of a meter of its own.
    pub fn with_level(mut self, level: Arc<AtomicU32>) -> Self {
        self.level = level;
        self
    }

    /// Input level (f32 bits, RMS, 0.0..=1.0), updated per 20 ms frame.
    pub fn level(&self) -> Arc<AtomicU32> {
        self.level.clone()
    }

    /// Opens `device` and starts sending. Returns once the input stream is
    /// playing, or with the error that kept it from opening.
    pub fn start(
        &mut self,
        wt_tx: Sender<Vec<u8>>,
        device: String,
        email: String,
    ) -> anyhow::Result<()> {
        if !self.handles.is_empty() || self.stop.load(std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("microphone daemon already used; create a new one to restart");
        }
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let handle = start_microphone(
            device.clone(),
            wt_tx.clone(),
            email,
            self.stop.clone(),
            self.level.clone(),
            ready_tx,
            self.faults.clone(),
        )?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(()) => {
                self.handles.push(handle);
                Ok(())
            }
            // The thread ended before the stream played: its error says why.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => match handle.join() {
                Ok(Err(e)) => Err(e),
                Ok(Ok(())) => anyhow::bail!("the microphone stopped while opening"),
                Err(_) => anyhow::bail!("the microphone thread panicked while opening"),
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.stop.store(true, Ordering::Relaxed);
                self.handles.push(handle);
                anyhow::bail!("the microphone did not open within {OPEN_TIMEOUT:?}")
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for handle in self.handles.drain(..) {
            if let Err(e) = handle.join() {
                error!("microphone thread panicked: {:?}", e);
            }
        }
    }
}

fn start_microphone(
    device: String,
    wt_tx: Sender<Vec<u8>>,
    email: String,
    stop: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
    ready: std::sync::mpsc::SyncSender<()>,
    faults: Option<FaultSender>,
) -> anyhow::Result<JoinHandle<anyhow::Result<()>>> {
    let host = cpal::default_host();

    // Set up the input device and stream with the default input config.
    let device = if device == "default" {
        host.default_input_device()
    } else {
        host.input_devices()?
            .find(|x| x.name().map(|y| y == device).unwrap_or(false))
    }
    .ok_or_else(|| anyhow::anyhow!("input device '{device}' not found"))?;

    info!("Input device: {}", device.name()?);

    // Adapt to whatever the device actually supports instead of forcing a fixed
    // config: webcam mics are commonly 48 kHz stereo f32, not the mono i16 we
    // used to hard-code (which they reject with "configuration not supported").
    let supported = device
        .default_input_config()
        .map_err(|e| anyhow::anyhow!("no default input config for device: {e}"))?;
    let in_rate = supported.sample_rate().0;
    let in_channels = supported.channels() as usize;
    let in_format = supported.sample_format();
    let stream_config: cpal::StreamConfig = supported.config();

    if in_channels == 0 {
        anyhow::bail!("device reports 0 input channels");
    }
    // Opus at 48 kHz whatever the device runs at: a device at another rate
    // is resampled (see `MicFramer`).
    if !(8_000..=384_000).contains(&in_rate) {
        anyhow::bail!("device sample rate {in_rate} Hz is out of range");
    }
    let mut encoder = Encoder::builder(OPUS_RATE, Channels::Mono, Application::Voip).build()?;
    info!(
        "Opus encoder created (ropus pure-Rust, 48 kHz mono, VoIP); \
         capturing {in_channels} ch {in_format:?} at {in_rate} Hz{}, down-mixing to mono",
        if in_rate == OPUS_RATE {
            ""
        } else {
            ", resampling"
        }
    );

    // A device that goes away ends the stream for good: report it once.
    // Backend-specific errors (an ALSA xrun, say) do not stop the stream
    // and are only logged.
    let reported = Arc::new(AtomicBool::new(false));
    let guard_faults = faults.clone();
    let err_fn = move |err: cpal::StreamError| {
        error!("an error occurred on stream: {err}");
        if matches!(err, cpal::StreamError::DeviceNotAvailable)
            && !reported.swap(true, Ordering::Relaxed)
        {
            if let Some(faults) = &faults {
                faults.report(format!("input stream ended: {err}"));
            }
        }
    };

    Ok(std::thread::spawn(move || {
        let _guard = PanicGuard::new(guard_faults, "microphone");
        // Framing state persisted across callbacks; a packet is emitted
        // each time a full 20 ms frame has accumulated. Capturing it in the
        // (FnMut) data callback keeps framing stateful across invocations.
        let mut framer = MicFramer::new(in_rate, in_channels);
        let mut frames: u64 = 0;
        let mut dropped: u64 = 0;
        let callback_level = level.clone();

        // One data callback per supported sample format: down-mix interleaved
        // input to mono, then encode full frames as the accumulator fills.
        macro_rules! data_callback {
            ($sample:ty, $to_f32:expr) => {
                move |data: &[$sample], _: &_| {
                    let mut out = [0u8; MAX_OPUS_PACKET];
                    framer.push(data.iter().copied().map($to_f32), |frame| {
                        let rms =
                            (frame.iter().map(|s| s * s).sum::<f32>() / OPUS_FRAME as f32).sqrt();
                        callback_level.store(rms.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
                        match encoder.encode_float(frame, &mut out) {
                            Ok(n) => {
                                if send_audio_packet(&out[..n], &wt_tx, &email, frames).is_err() {
                                    // Queue full or session gone: drop, count.
                                    dropped += 1;
                                    if dropped.is_power_of_two() {
                                        debug!(
                                            "audio queue full: {dropped} packets dropped so far"
                                        );
                                    }
                                }
                            }
                            Err(e) => error!("Opus encode failed: {e}"),
                        }
                        frames += 1;
                        if frames % 50 == 0 {
                            info!(
                                "Streaming audio: {frames} frames encoded (~{}s)",
                                frames / 50
                            );
                        }
                    });
                }
            };
        }

        let build_result = match in_format {
            cpal::SampleFormat::F32 => {
                device.build_input_stream(&stream_config, data_callback!(f32, |s| s), err_fn, None)
            }
            cpal::SampleFormat::I16 => device.build_input_stream(
                &stream_config,
                data_callback!(i16, |s: i16| s as f32 / 32768.0),
                err_fn,
                None,
            ),
            other => {
                let e = anyhow::anyhow!("unsupported sample format '{other}'");
                error!("Microphone: {e:#}");
                return Err(e);
            }
        };

        // Surface build failures instead of swallowing them — the thread's
        // error was previously only observable on join(), which never runs for
        // the lifetime of the stream.
        let stream = match build_result {
            Ok(s) => s,
            Err(e) => {
                error!("Microphone: failed to open input stream: {e}");
                return Err(e.into());
            }
        };
        info!("Begin streaming audio...");
        if let Err(e) = stream.play() {
            error!("Microphone: failed to start input stream: {e}");
            return Err(e.into());
        }
        // Playing: `start` may return.
        let _ = ready.send(());

        loop {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        level.store(0, Ordering::Relaxed);
        Ok(())
    }))
}

/// Wrap an encoded Opus frame in a media packet and queue it for transport.
fn send_audio_packet(
    opus: &[u8],
    wt_tx: &Sender<Vec<u8>>,
    email: &str,
    sequence: u64,
) -> anyhow::Result<()> {
    let packet = transform_audio_chunk(opus.to_vec(), email.to_string(), sequence)?;
    let bytes = packet.write_to_bytes()?;
    wt_tx.try_send(bytes)?;
    Ok(())
}

fn transform_audio_chunk(
    data: Vec<u8>,
    email: String,
    sequence: u64,
) -> anyhow::Result<PacketWrapper> {
    let user_id_bytes = email.as_bytes();
    Ok(PacketWrapper {
        packet_type: PacketType::MEDIA.into(),
        user_id: user_id_bytes.to_vec(),
        data: MediaPacket {
            media_type: MediaType::AUDIO.into(),
            data,
            user_id: user_id_bytes.to_vec(),
            frame_type: String::from("key"),
            // Milliseconds — the NetEq decoder treats `timestamp` as ms (it
            // subtracts an Opus frame duration in ms during RED recovery).
            timestamp: get_millis_now(),
            duration: 0.0,
            // Audio packets MUST carry `audio_metadata` (not `video_metadata`):
            // the receiver skips any audio packet without it. The empty
            // `audio_format` marks this as plain Opus (non-RED). The monotonic
            // `sequence` is required for the jitter buffer to order/dedupe
            // frames — previously hard-coded to 0, which collapsed all packets.
            audio_metadata: Some(AudioMetadata {
                sequence,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
        .write_to_bytes()?,
        ..Default::default()
    })
}

fn get_millis_now() -> f64 {
    let now = std::time::SystemTime::now();
    let duration = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    duration.as_millis() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(rate: u32, channels: usize, seconds: f32, block: usize) -> Vec<Vec<f32>> {
        let samples = (rate as f32 * seconds) as usize;
        let tone: Vec<f32> = (0..samples)
            .flat_map(|n| {
                let value = (2.0 * std::f32::consts::PI * 440.0 * n as f32 / rate as f32).sin();
                std::iter::repeat_n(value * 0.5, channels)
            })
            .collect();
        let mut framer = MicFramer::new(rate, channels);
        let mut frames = Vec::new();
        for chunk in tone.chunks(block * channels) {
            framer.push(chunk.iter().copied(), |frame| frames.push(frame.to_vec()));
        }
        frames
    }

    /// A 44.1 kHz stereo device gives 48 kHz 20 ms frames, fifty a
    /// second, at the same pitch (440 Hz: 8.8 cycles a frame).
    #[test]
    fn a_44k_device_is_resampled_to_48k_frames() {
        let frames = framed(44_100, 2, 1.0, 441);
        assert!((49..=50).contains(&frames.len()), "{}", frames.len());
        assert!(frames.iter().all(|frame| frame.len() == OPUS_FRAME));
        let crossings = frames[10]
            .windows(2)
            .filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0))
            .count();
        assert!((16..=19).contains(&crossings), "{crossings}");
    }

    /// A 48 kHz device is framed with no resampling.
    #[test]
    fn a_48k_device_is_framed_untouched() {
        let frames = framed(48_000, 1, 0.1, 128);
        assert_eq!(frames.len(), 5);
        assert!(MicFramer::new(48_000, 1).resampler.is_none());
        let first = (2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin() * 0.5;
        assert!((frames[0][1] - first).abs() < 1e-6);
    }
}
