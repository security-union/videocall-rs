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

//! Decode speed of the pure-Rust VP9 decoder against single-threaded C
//! libvpx on the same realtime streams. Run in release:
//! `cargo test --release -p videocall-codecs --features libvpx,test-utils --test decode_perf -- --ignored --nocapture`

use std::time::Instant;

use videocall_codecs::testing::oracle::OracleDecoder;
use videocall_codecs::testing::vpx_encode::{VpxSettings, VpxTestEncoder};
use videocall_codecs::vp9::dec::Vp9Decoder;

fn pan(w: u32, h: u32, t: u32) -> Vec<u8> {
    let (yw, yh) = (w as usize, h as usize);
    let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
    let mut v = Vec::with_capacity(yw * yh + 2 * cw * ch);
    let (fx, fy) = (t as f32 * 1.37, t as f32 * 0.61);
    for y in 0..yh {
        for x in 0..yw {
            let (xf, yf) = (x as f32 + fx, y as f32 + fy);
            let val = 128.0
                + 60.0 * (xf * 0.07).sin() * (yf * 0.05).cos()
                + 30.0 * ((xf + yf) * 0.21).sin();
            v.push(val.clamp(0.0, 255.0) as u8);
        }
    }
    for p in 0..2 {
        for y in 0..ch {
            for x in 0..cw {
                let val = 128.0
                    + 40.0
                        * ((x as f32 + fx / 2.0) * 0.09 + p as f32).sin()
                        * ((y as f32 + fy / 2.0) * 0.08).cos();
                v.push(val.clamp(0.0, 255.0) as u8);
            }
        }
    }
    v
}

#[test]
#[ignore = "timing; run in release with --ignored"]
fn decode_speed_vs_libvpx() {
    println!("| size | kbps | frames | libvpx ms/frame | pure-Rust ms/frame | ratio |");
    println!("|---|---|---|---|---|---|");
    for (w, h, kbps) in [(640, 360, 800), (1280, 720, 2000), (1920, 1080, 4000)] {
        let mut enc = VpxTestEncoder::with_settings(
            w,
            h,
            &VpxSettings {
                bitrate_kbps: kbps,
                ..Default::default()
            },
        )
        .expect("encoder");
        let mut pkts = Vec::new();
        for t in 0..150 {
            pkts.extend(enc.encode(&pan(w, h, t), t == 0).expect("encode"));
        }
        if let Some(loops) = std::env::var("VP9_PERF_PROFILE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            // Pure-Rust only, for attaching a sampling profiler.
            if w != 1280 {
                continue;
            }
            for _ in 0..loops {
                let mut ours = Vp9Decoder::new();
                for p in &pkts {
                    std::hint::black_box(ours.decode(&p.data).expect("pure-Rust"));
                }
            }
            return;
        }
        let mut best = (f64::MAX, f64::MAX);
        for _ in 0..3 {
            let mut oracle = OracleDecoder::new().expect("oracle");
            let t0 = Instant::now();
            for p in &pkts {
                std::hint::black_box(oracle.decode(&p.data).expect("libvpx"));
            }
            let c = t0.elapsed().as_secs_f64();
            let mut ours = Vp9Decoder::new();
            let t0 = Instant::now();
            for p in &pkts {
                let f = ours.decode(&p.data).expect("pure-Rust").expect("shown");
                std::hint::black_box(f.export_i420());
            }
            let r = t0.elapsed().as_secs_f64();
            best = (best.0.min(c), best.1.min(r));
        }
        let n = pkts.len() as f64;
        println!(
            "| {w}x{h} | {kbps} | {} | {:.2} | {:.2} | {:.2}x |",
            pkts.len(),
            best.0 * 1000.0 / n,
            best.1 * 1000.0 / n,
            best.1 / best.0
        );
    }
}
