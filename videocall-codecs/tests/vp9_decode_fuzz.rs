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

//! Mutation fuzzing of the pure-Rust VP9 decoder: valid streams with flipped
//! bits, truncated packets, overwritten byte runs and plain garbage must
//! never panic (tests run in debug, so overflow checks and debug assertions
//! are live). After a bad packet the decoder must also keep working: the rest
//! of the stream is fed to it and the next keyframe has to decode.
//!
//! A structure-aware generator (`testing::craft::StreamGen`) reaches deeper:
//! valid headers with random fields. A resource oracle bounds the time and
//! memory one decode call may take under the terminal client's limits.

use std::time::{Duration, Instant};

use videocall_codecs::encoder::{Encodable, EncoderConfig};
use videocall_codecs::testing::craft::{keyframe, zero_tile_len, StreamGen};
use videocall_codecs::testing::i420::moving_box;
use videocall_codecs::vp9::dec::{DecodeStats, DecoderLimits, Vp9Decoder, MAX_FRAMES_PER_PACKET};
use videocall_codecs::vp9::Vp9Encoder;

/// xorshift64*, deterministic across runs.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// A pure-Rust-encoded stream: keyframe, inter frames, a second keyframe.
fn pure_rust_stream(w: u32, h: u32, frames: u32) -> Vec<Vec<u8>> {
    let mut enc = Vp9Encoder::new(EncoderConfig {
        width: w,
        height: h,
        framerate: 30,
        bitrate_kbps: 400,
        keyframe_interval: frames / 2,
        min_quantizer: 20,
        max_quantizer: 50,
        cpu_used: 7,
    })
    .expect("encoder");
    (0..frames)
        .filter_map(|t| enc.encode(t as i64, &moving_box(w, h, t)).expect("encode"))
        .map(|f| f.data)
        .collect()
}

fn mutate(rng: &mut Rng, pkt: &[u8]) -> Vec<u8> {
    let mut p = pkt.to_vec();
    match rng.below(6) {
        0 => {
            // A few bit flips anywhere.
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(p.len());
                p[i] ^= 1 << rng.below(8);
            }
        }
        1 => {
            // One bit flip in the headers.
            let i = rng.below(p.len().min(24));
            p[i] ^= 1 << rng.below(8);
        }
        2 => p.truncate(rng.below(p.len())),
        3 => {
            // Overwrite a run with one value.
            let start = rng.below(p.len());
            let len = 1 + rng.below(64);
            let v = rng.next() as u8;
            for b in p.iter_mut().skip(start).take(len) {
                *b = v;
            }
        }
        4 => {
            // Random bytes after a valid first byte.
            let n = 1 + rng.below(256);
            p = std::iter::once(pkt[0])
                .chain((0..n).map(|_| rng.next() as u8))
                .collect();
        }
        _ => {
            // Append a fake superframe index.
            let frames = 1 + rng.below(8) as u8;
            let marker = 0xc0 | (rng.below(4) as u8) << 3 | (frames - 1);
            p.push(marker);
            for _ in 0..rng.below(16) {
                p.push(rng.next() as u8);
            }
            p.push(marker);
        }
    }
    p
}

/// Feeds `stream` with one packet mutated, then the rest; returns how many
/// frames the decoder showed.
fn run_mutated(stream: &[Vec<u8>], victim: usize, rng: &mut Rng) -> usize {
    let mut dec = Vp9Decoder::new();
    let mut shown = 0;
    for (i, pkt) in stream.iter().enumerate() {
        let data = if i == victim {
            mutate(rng, pkt)
        } else {
            pkt.clone()
        };
        if let Ok(Some(f)) = dec.decode(&data) {
            // Touch the pixels so a bad buffer would be noticed.
            let i420 = f.export_i420();
            assert_eq!(
                i420.len(),
                (f.crop_width * f.crop_height
                    + 2 * f.crop_width.div_ceil(2) * f.crop_height.div_ceil(2))
                    as usize
            );
            shown += 1;
        }
    }
    shown
}

/// `$VP9_FUZZ_SCALE` multiplies the iteration counts for longer local runs.
fn scaled(iterations: usize) -> usize {
    let scale = std::env::var("VP9_FUZZ_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    iterations * scale
}

fn fuzz_stream(stream: &[Vec<u8>], iterations: usize, seed: u64) {
    let mut rng = Rng(seed);
    for _ in 0..scaled(iterations) {
        let victim = rng.below(stream.len());
        run_mutated(stream, victim, &mut rng);
    }
}

#[test]
fn mutated_pure_rust_streams_never_panic() {
    for (w, h, seed) in [(64, 64, 1u64), (66, 66, 2), (176, 144, 3)] {
        let stream = pure_rust_stream(w, h, 12);
        fuzz_stream(&stream, 300, seed);
    }
}

#[test]
fn garbage_never_panics() {
    let mut rng = Rng(99);
    let mut dec = Vp9Decoder::new();
    for _ in 0..scaled(5000) {
        let n = rng.below(64);
        let mut data: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        if let Some(b) = data.first_mut() {
            // Half the time, a plausible keyframe start.
            if rng.below(2) == 0 {
                *b = 0x82;
            }
        }
        let _ = dec.decode(&data);
    }
}

#[test]
fn every_truncation_of_a_keyframe_is_handled() {
    let stream = pure_rust_stream(96, 64, 2);
    let key = &stream[0];
    for len in 0..key.len() {
        let mut dec = Vp9Decoder::new();
        let _ = dec.decode(&key[..len]);
        // The full keyframe must still decode after the failure.
        assert!(dec
            .decode(key)
            .expect("keyframe after truncation")
            .is_some());
    }
}

#[test]
fn decoder_recovers_at_the_next_keyframe() {
    let stream = pure_rust_stream(64, 64, 12);
    let second_key = stream.len() / 2;
    let mut dec = Vp9Decoder::new();
    for (i, pkt) in stream.iter().enumerate() {
        if i == 2 {
            // A corrupt inter frame: the stream is broken until the next keyframe.
            let _ = dec.decode(&pkt[..pkt.len() / 2]);
            continue;
        }
        let r = dec.decode(pkt);
        if i >= second_key || i < 2 {
            assert!(r.expect("decode").is_some(), "frame {i} not shown");
        }
    }
}

/// Mutations of libvpx-encoded streams, which use far more of the syntax
/// than the pure-Rust encoder (compound, switchable filters, segmentation,
/// tiles, superframes).
#[cfg(feature = "libvpx")]
#[test]
fn mutated_libvpx_streams_never_panic() {
    use videocall_codecs::testing::vpx_encode::{VpxSettings, VpxTestEncoder};
    let mut streams = Vec::new();
    for (w, h, s) in [
        (160, 96, VpxSettings::default()),
        (
            200,
            120,
            VpxSettings {
                cpu_used: 2,
                good_quality: true,
                aq_mode: 1,
                ..Default::default()
            },
        ),
        (
            320,
            180,
            VpxSettings {
                tile_columns_log2: 1,
                tile_rows_log2: 1,
                error_resilient: true,
                ..Default::default()
            },
        ),
    ] {
        let pics: Vec<Vec<u8>> = (0..16).map(|t| moving_box(w, h, t)).collect();
        let pkts = if s.good_quality {
            VpxTestEncoder::encode_two_pass(w, h, &s, &pics).expect("two-pass")
        } else {
            let mut enc = VpxTestEncoder::with_settings(w, h, &s).expect("encoder");
            let mut out = Vec::new();
            for (t, p) in pics.iter().enumerate() {
                out.extend(enc.encode(p, t == 8).expect("encode"));
            }
            out
        };
        streams.push(pkts.into_iter().map(|p| p.data).collect::<Vec<_>>());
    }
    let mut svc = VpxTestEncoder::with_svc(320, 180, &VpxSettings::default()).expect("svc");
    let mut svc_pkts = Vec::new();
    for t in 0..12 {
        if t == 6 {
            svc.request_intra_only().expect("intra-only");
        }
        svc_pkts.extend(
            svc.encode(&moving_box(320, 180, t), t == 0)
                .expect("svc encode"),
        );
    }
    streams.push(svc_pkts.into_iter().map(|p| p.data).collect());
    for (i, s) in streams.iter().enumerate() {
        fuzz_stream(s, 120, 1000 + i as u64);
    }
}

// --- structure-aware fuzzing ----------------------------------------------------

/// How long the structured fuzz runs (`$VP9_FUZZ_SCALE` multiplies it).
const STRUCTURED_BUDGET: Duration = Duration::from_secs(3);

/// Runs one generated stream through `dec`; returns (shown, failed) counts.
/// A panic names the seed and packet, to replay with `StreamGen::new(seed)`.
fn structured_stream(seed: u64, dec: &mut Vp9Decoder) -> (u32, u32) {
    let mut gen = StreamGen::new(seed);
    let packets = 2 + gen.rng.below(14);
    let (mut shown, mut failed) = (0, 0);
    let mut after_failure = true;
    for i in 0..packets {
        let kind = gen.next_kind(after_failure);
        let packet = gen.packet(kind);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dec.decode(&packet).map(|frame| {
                frame.map(|f| {
                    let len = f.export_i420().len();
                    let (w, h) = (f.crop_width as usize, f.crop_height as usize);
                    assert_eq!(len, w * h + 2 * w.div_ceil(2) * h.div_ceil(2));
                })
            })
        }));
        match result {
            Ok(Ok(Some(()))) => shown += 1,
            Ok(Ok(None)) => {}
            Ok(Err(_)) => {
                failed += 1;
                gen.rollback();
            }
            Err(panic) => {
                eprintln!(
                    "panic: seed {seed}, packet {i} ({kind:?}, {} bytes)",
                    packet.len()
                );
                std::panic::resume_unwind(panic);
            }
        }
        after_failure = matches!(result, Ok(Err(_)));
    }
    (shown, failed)
}

/// Valid uncompressed headers with random fields and random compressed
/// data, over keyframes, intra-only, inter and show-existing frames and
/// superframes, sizes 1 to 600 (often at the edge of the reference scaling
/// window), with and without the terminal client's limits. Never panics,
/// and gets far enough into the syntax to decode pictures and use scaled
/// references.
#[test]
fn structured_streams_never_panic() {
    let budget = STRUCTURED_BUDGET * scaled(1) as u32;
    let started = Instant::now();
    let (mut streams, mut shown, mut failed) = (0u64, 0u32, 0u32);
    let mut stats = DecodeStats::default();
    while started.elapsed() < budget {
        let mut dec = if streams % 2 == 0 {
            Vp9Decoder::new()
        } else {
            Vp9Decoder::with_limits(DecoderLimits::for_frame(320, 240))
        };
        let (s, f) = structured_stream(streams.wrapping_mul(1_000_003) + 7, &mut dec);
        shown += s;
        failed += f;
        let st = dec.stats();
        stats.frames += st.frames;
        stats.intra_only += st.intra_only;
        stats.show_existing += st.show_existing;
        stats.resized_inter += st.resized_inter;
        stats.blocks.add(&st.blocks);
        streams += 1;
    }
    eprintln!(
        "structured fuzz: {streams} streams, {shown} shown, {failed} failed packets, {stats:?}"
    );
    assert!(streams >= 50, "only {streams} streams in {budget:?}");
    assert!(shown > 0 && failed > 0, "shown {shown}, failed {failed}");
    assert!(stats.intra_only > 0 && stats.show_existing > 0, "{stats:?}");
}

// --- resource oracle ------------------------------------------------------------

/// Decode time one call may take per KB of packet, under the CLI's limits,
/// with a floor for tiny packets. Generous: the point is a bound that holds
/// for hostile input, where it was 1.2 s/MB of all-zero tiles at 8192x8192
/// (a 281 KB keyframe for 334 ms).
fn time_bound(bytes: usize) -> Duration {
    let (per_kb, floor) = if cfg!(debug_assertions) {
        (Duration::from_millis(60), Duration::from_millis(400))
    } else {
        (Duration::from_millis(4), Duration::from_millis(40))
    };
    floor + per_kb * bytes.div_ceil(1024) as u32
}

/// The smallest all-zero keyframe of `w` x `h` that decodes: the most
/// pixels per byte a sender can ask for.
fn cheapest_keyframe(w: u32, h: u32) -> Vec<u8> {
    let decodes = |len: usize| Vp9Decoder::new().decode(&keyframe(w, h, len)).is_ok();
    let (mut lo, mut hi) = (1usize, zero_tile_len(w, h));
    assert!(decodes(hi));
    while lo < hi {
        let mid = (lo + hi) / 2;
        if decodes(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    keyframe(w, h, lo)
}

/// One decode call under the terminal client's camera and screen limits
/// stays within [`time_bound`] for its size, and the decoder's frame memory
/// within the limit, for the cheapest frames at the largest allowed size,
/// eight of them in one index-less packet, an oversize frame, and
/// structured random streams.
#[test]
fn one_decode_call_is_bounded_under_the_cli_limits() {
    for (w, h) in [(1920u32, 1088u32), (3840, 2160)] {
        let limits = DecoderLimits::for_frame(w, h);
        let key = cheapest_keyframe(w, h);
        let mut packets = vec![
            key.clone(),
            key.repeat(MAX_FRAMES_PER_PACKET),
            key.repeat(64),
            keyframe(8192, 8192, 300_000),
        ];
        let mut gen = StreamGen::new(u64::from(w));
        packets.extend((0..40).map(|i| {
            let kind = gen.next_kind(i % 8 == 0);
            gen.packet(kind)
        }));
        let mut dec = Vp9Decoder::with_limits(limits);
        let mut worst = (Duration::ZERO, 0usize);
        for packet in &packets {
            let started = Instant::now();
            let _ = dec.decode(packet);
            let took = started.elapsed();
            assert!(
                took <= time_bound(packet.len()),
                "{w}x{h}: {} bytes took {took:?}",
                packet.len()
            );
            assert!(dec.held_bytes() <= limits.max_held_bytes);
            if took > worst.0 {
                worst = (took, packet.len());
            }
        }
        eprintln!(
            "{w}x{h} limits: cheapest keyframe {} bytes, worst call {:?} for {} bytes, held at most {} bytes",
            key.len(),
            worst.0,
            worst.1,
            limits.max_held_bytes
        );
    }
}
