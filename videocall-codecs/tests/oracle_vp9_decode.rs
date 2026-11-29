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

//! The decoder oracle: encode with C libvpx, decode every packet with both
//! C libvpx and the pure-Rust decoder, and require byte-identical I420 for
//! every shown frame. Each case runs 60+ frames.

use videocall_codecs::testing::i420::{moving_box, noise};
use videocall_codecs::testing::oracle::OracleDecoder;
use videocall_codecs::testing::vpx_encode::{RoiSettings, VpxSettings, VpxTestEncoder};
use videocall_codecs::vp9::dec::{DecodeStats, Vp9Decoder};

/// Generated picture content.
#[derive(Clone, Copy, Debug)]
enum Content {
    /// A box sliding over a gradient.
    Motion,
    /// Full-frame noise that changes every frame.
    Noise,
    /// One flat colour that changes slowly.
    Flat,
    /// Black glyph-like strokes on white that scroll, like a shared document.
    Text,
    /// Motion with a camera pan, so most blocks need sub-pel vectors.
    Pan,
}

fn picture(content: Content, w: u32, h: u32, t: u32) -> Vec<u8> {
    let (yw, yh) = (w as usize, h as usize);
    let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
    match content {
        Content::Motion => moving_box(w, h, t),
        Content::Noise => noise(w, h, t, 7),
        Content::Flat => {
            let mut v = vec![(60 + t) as u8; yw * yh];
            v.extend(std::iter::repeat_n(100u8, cw * ch));
            v.extend(std::iter::repeat_n((140 + t / 2) as u8, cw * ch));
            v
        }
        Content::Text => {
            let mut v = vec![235u8; yw * yh];
            let scroll = (t * 3) as usize;
            for y in 0..yh {
                let line = (y + scroll) / 14;
                let in_line = (y + scroll) % 14;
                if in_line >= 10 {
                    continue;
                }
                for x in 0..yw {
                    let glyph = (x / 7).wrapping_mul(2654435761).wrapping_add(line * 40503) % 97;
                    let col = x % 7;
                    let stroke = match glyph % 5 {
                        0 => col == 1 || in_line == 0,
                        1 => col == 3,
                        2 => in_line == 4 || col == 1,
                        3 => col == 1 || col == 5 || in_line == 9,
                        _ => false,
                    };
                    if stroke && col < 6 && (x / 7) % 11 != 10 {
                        v[y * yw + x] = 20;
                    }
                }
            }
            v.extend(std::iter::repeat_n(128u8, 2 * cw * ch));
            v
        }
        Content::Pan => {
            let mut v = Vec::with_capacity(yw * yh + 2 * cw * ch);
            let fx = t as f32 * 1.37;
            let fy = t as f32 * 0.61;
            for y in 0..yh {
                for x in 0..yw {
                    let xf = x as f32 + fx;
                    let yf = y as f32 + fy;
                    let val = 128.0
                        + 60.0 * (xf * 0.07).sin() * (yf * 0.05).cos()
                        + 30.0 * ((xf + yf) * 0.21).sin();
                    v.push(val.clamp(0.0, 255.0) as u8);
                }
            }
            for plane in 0..2 {
                for y in 0..ch {
                    for x in 0..cw {
                        let val = 128.0
                            + 40.0
                                * ((x as f32 + fx / 2.0) * 0.09 + plane as f32).sin()
                                * ((y as f32 + fy / 2.0) * 0.08).cos();
                        v.push(val.clamp(0.0, 255.0) as u8);
                    }
                }
            }
            v
        }
    }
}

/// One oracle configuration.
#[derive(Clone)]
struct Case {
    w: u32,
    h: u32,
    s: VpxSettings,
    frames: u32,
    content: Content,
    /// Force a keyframe every N frames (1 = keyframe-only stream).
    key_every: Option<u32>,
    /// Change the coded size at a frame, without a keyframe.
    resize: Vec<(u32, u32, u32)>,
    /// Two-layer spatial SVC instead of a single-layer stream.
    svc: bool,
    /// Frames whose superframe starts with an intra-only base layer (SVC).
    intra_only_at: Vec<u32>,
    /// After every N frames, also send a one-byte show-existing-frame packet.
    show_existing_every: Option<u32>,
    /// Two-pass good-quality encode (alt-refs, overlays, compound).
    two_pass: bool,
    /// Set `abs_delta` in every frame that sends segment data (see
    /// [`rewrite`]).
    flip_abs_delta: bool,
    /// Send this many consecutive frames as one packet with no superframe
    /// index (any index stripped): the concatenation libvpx decodes in a
    /// loop. 0 or 1 sends packets as encoded.
    concat: usize,
    /// Rewrite every frame's loop-filter sharpness to this (0 to 7).
    sharpness: Option<u8>,
}

impl Case {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            s: VpxSettings::default(),
            frames: 60,
            content: Content::Motion,
            key_every: None,
            resize: Vec::new(),
            svc: false,
            intra_only_at: Vec::new(),
            show_existing_every: None,
            two_pass: false,
            flip_abs_delta: false,
            concat: 0,
            sharpness: None,
        }
    }
}

/// `data` without its superframe index, if it has one.
fn strip_superframe_index(data: &[u8]) -> &[u8] {
    let Some(&marker) = data.last() else {
        return data;
    };
    if marker & 0xe0 != 0xc0 {
        return data;
    }
    let frames = usize::from(marker & 7) + 1;
    let mag = usize::from((marker >> 3) & 3) + 1;
    let index = 2 + mag * frames;
    if data.len() >= index && data[data.len() - index] == marker {
        &data[..data.len() - index]
    } else {
        data
    }
}

/// MSB-first bit reader over an uncompressed header.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: usize) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            let byte = self.data[self.pos / 8];
            v = (v << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        v
    }
    fn maybe(&mut self, n: usize) {
        if self.read(1) == 1 {
            self.read(n);
        }
    }
}

/// Where two fixed-width fields sit in a profile 0 frame's uncompressed
/// header (`read_uncompressed_header`), as bit offsets.
#[derive(Default)]
struct HeaderFields {
    /// The 3-bit loop-filter sharpness.
    sharpness: Option<usize>,
    /// `abs_delta`, when the frame sends segment data.
    abs_delta: Option<usize>,
}

fn header_fields(frame: &[u8]) -> HeaderFields {
    let mut fields = HeaderFields::default();
    let mut b = Bits {
        data: frame,
        pos: 0,
    };
    b.read(2 + 2);
    if b.read(1) == 1 {
        return fields; // show-existing
    }
    let key = b.read(1) == 0;
    let show = b.read(1) == 1;
    let error_resilient = b.read(1) == 1;
    if key {
        b.read(24);
        if b.read(3) != 7 {
            b.read(1);
        }
        b.read(32);
        b.maybe(32);
    } else {
        let intra_only = !show && b.read(1) == 1;
        if !error_resilient {
            b.read(2);
        }
        if intra_only {
            b.read(24 + 8 + 32);
            b.maybe(32);
        } else {
            b.read(8 + 3 * 4);
            let mut found = false;
            for _ in 0..3 {
                if b.read(1) == 1 {
                    found = true;
                    break;
                }
            }
            if !found {
                b.read(32);
            }
            b.maybe(32);
            b.read(1);
            if b.read(1) == 0 {
                b.read(2);
            }
        }
    }
    if !error_resilient {
        b.read(2);
    }
    b.read(2 + 6);
    fields.sharpness = Some(b.pos);
    b.read(3);
    if b.read(1) == 1 && b.read(1) == 1 {
        for _ in 0..6 {
            b.maybe(7);
        }
    }
    b.read(8);
    for _ in 0..3 {
        b.maybe(5);
    }
    if b.read(1) == 0 {
        return fields;
    }
    if b.read(1) == 1 {
        for _ in 0..7 {
            b.maybe(8);
        }
        if b.read(1) == 1 {
            for _ in 0..3 {
                b.maybe(8);
            }
        }
    }
    fields.abs_delta = (b.read(1) == 1).then_some(b.pos);
    fields
}

/// Writes `value` into `width` bits at bit offset `at`.
fn put_bits(data: &mut [u8], at: usize, width: usize, value: u32) {
    for i in 0..width {
        let bit = at + i;
        let mask = 0x80 >> (bit % 8);
        if (value >> (width - 1 - i)) & 1 == 1 {
            data[bit / 8] |= mask;
        } else {
            data[bit / 8] &= !mask;
        }
    }
}

/// The case's header rewrites on one single-frame packet: libvpx's encoder
/// never writes `abs_delta` = 1 (it always sends deltas) nor a sharpness
/// above 0 (`vp9_picklpf.c` zeroes it), so both are set in its output, which
/// stays valid VP9 that both decoders then read.
fn rewrite(packet: &[u8], case: &Case) -> Vec<u8> {
    let mut out = packet.to_vec();
    let fields = header_fields(packet);
    if let (true, Some(bit)) = (case.flip_abs_delta, fields.abs_delta) {
        put_bits(&mut out, bit, 1, 1);
    }
    if let (Some(sharpness), Some(bit)) = (case.sharpness, fields.sharpness) {
        put_bits(&mut out, bit, 3, u32::from(sharpness));
    }
    out
}

/// Runs a case and returns what the pure-Rust decoder saw.
fn run(name: &str, case: &Case) -> DecodeStats {
    let mut enc = if case.svc {
        VpxTestEncoder::with_svc(case.w, case.h, &case.s).expect("svc encoder")
    } else {
        VpxTestEncoder::with_settings(case.w, case.h, &case.s).expect("encoder")
    };
    let mut oracle = OracleDecoder::new().expect("oracle");
    let mut ours = Vp9Decoder::new();
    let (mut w, mut h) = (case.w, case.h);
    let mut compared = 0usize;
    let mut packets = 0usize;
    let mut check = |data: &[u8], packets: &mut usize, compared: &mut usize| {
        *packets += 1;
        let want = oracle.decode(data).expect("libvpx decode");
        let got = match ours.decode(data) {
            Ok(f) => f,
            Err(e) => panic!(
                "{name}: packet {packets} ({} bytes): pure-Rust decode failed: {e}",
                data.len()
            ),
        };
        assert!(
            want.len() <= 1,
            "{name}: libvpx emitted {} frames",
            want.len()
        );
        match (want.first(), got) {
            (None, None) => {}
            (Some(w), Some(g)) => {
                assert_eq!(
                    (g.crop_width, g.crop_height),
                    (w.width, w.height),
                    "{name}: packet {packets}: size differs"
                );
                let gi = g.export_i420();
                if gi != w.i420 {
                    let first = gi
                        .iter()
                        .zip(&w.i420)
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    let ysz = (w.width * w.height) as usize;
                    let (plane, off, pw) = if first < ysz {
                        ("Y", first, w.width as usize)
                    } else {
                        let cs = (w.width.div_ceil(2) * w.height.div_ceil(2)) as usize;
                        let o = first - ysz;
                        if o < cs {
                            ("U", o, w.width.div_ceil(2) as usize)
                        } else {
                            ("V", o - cs, w.width.div_ceil(2) as usize)
                        }
                    };
                    let diffs = gi.iter().zip(&w.i420).filter(|(a, b)| a != b).count();
                    panic!(
                        "{name}: packet {packets} ({}x{}, {} bytes): first mismatch {plane} x={} y={} (got {} want {}), {diffs} bytes differ",
                        w.width,
                        w.height,
                        data.len(),
                        off % pw,
                        off / pw,
                        gi[first],
                        w.i420[first]
                    );
                }
                *compared += 1;
            }
            (Some(_), None) => {
                panic!("{name}: packet {packets}: libvpx showed a frame, pure-Rust did not")
            }
            (None, Some(_)) => {
                panic!("{name}: packet {packets}: pure-Rust showed a frame, libvpx did not")
            }
        }
    };
    // Packets go through here: the case's rewrites, then (for `concat`)
    // grouping into index-less multi-frame packets.
    let mut pending: Vec<u8> = Vec::new();
    let mut grouped = 0usize;
    let mut send = |data: &[u8], packets: &mut usize, compared: &mut usize, flush: bool| {
        if data.is_empty() && case.concat <= 1 {
            return;
        }
        let data = if data.is_empty() {
            Vec::new()
        } else {
            rewrite(data, case)
        };
        if case.concat <= 1 {
            check(&data, packets, compared);
            return;
        }
        if !data.is_empty() {
            pending.extend_from_slice(strip_superframe_index(&data));
            grouped += 1;
        }
        if (grouped == case.concat || flush) && !pending.is_empty() {
            check(&std::mem::take(&mut pending), packets, compared);
            grouped = 0;
        }
    };
    let inject = |t: u32,
                  packets: &mut usize,
                  compared: &mut usize,
                  check: &mut dyn FnMut(&[u8], &mut usize, &mut usize)| {
        if let Some(n) = case.show_existing_every {
            if *packets > 0 && t % n == n - 1 {
                // frame_marker 2, profile 0, show_existing_frame 1, slot.
                let slot = ((t / n) % 8) as u8;
                check(&[0x88 | slot], packets, compared);
            }
        }
    };
    if case.two_pass {
        let pics: Vec<Vec<u8>> = (0..case.frames)
            .map(|t| picture(case.content, w, h, t))
            .collect();
        let pkts = VpxTestEncoder::encode_two_pass(w, h, &case.s, &pics).expect("two-pass encode");
        for (i, pkt) in pkts.iter().enumerate() {
            send(&pkt.data, &mut packets, &mut compared, false);
            inject(i as u32, &mut packets, &mut compared, &mut |d, p, c| {
                send(d, p, c, false)
            });
        }
    }
    for t in 0..case.frames {
        if case.two_pass {
            break;
        }
        if let Some(&(_, nw, nh)) = case.resize.iter().find(|r| r.0 == t) {
            enc.resize(nw, nh).expect("resize");
            (w, h) = (nw, nh);
        }
        let key = t == 0 || case.key_every.is_some_and(|k| t % k == 0);
        if case.intra_only_at.contains(&t) {
            enc.request_intra_only().expect("intra-only request");
        }
        let pic = picture(case.content, w, h, t);
        for pkt in enc.encode(&pic, key).expect("encode") {
            send(&pkt.data, &mut packets, &mut compared, false);
        }
        inject(t, &mut packets, &mut compared, &mut |d, p, c| {
            send(d, p, c, false)
        });
    }
    for pkt in enc.flush().expect("flush") {
        send(&pkt.data, &mut packets, &mut compared, false);
    }
    send(&[], &mut packets, &mut compared, true);
    let stats = *ours.stats();
    eprintln!("{name}: {packets} packets, {compared} shown frames bit-exact; {stats:?}");
    let wanted = if case.concat > 1 {
        60 / case.concat
    } else {
        60
    };
    assert!(
        compared >= wanted,
        "{name}: only {compared} frames compared"
    );
    stats
}

fn rt(cpu: i32) -> VpxSettings {
    VpxSettings {
        cpu_used: cpu,
        ..Default::default()
    }
}

// --- keyframe-only streams --------------------------------------------------

#[test]
fn keyframes_only_sizes() {
    for (w, h) in [
        (320, 180),
        (640, 360),
        (636, 476),
        (328, 248),
        (66, 66),
        (8, 8),
    ] {
        for content in [Content::Motion, Content::Noise, Content::Text] {
            let mut c = Case::new(w, h);
            c.key_every = Some(1);
            c.content = content;
            let st = run(&format!("key-only {w}x{h} {content:?}"), &c);
            assert_eq!(st.keyframes, st.frames);
        }
    }
}

#[test]
fn keyframes_only_720p_1080p() {
    for (w, h) in [(1280, 720), (1920, 1080)] {
        let mut c = Case::new(w, h);
        c.key_every = Some(1);
        c.s.bitrate_kbps = 2500;
        let st = run(&format!("key-only {w}x{h}"), &c);
        assert_eq!(st.keyframes, st.frames);
    }
}

// --- realtime inter streams -----------------------------------------------------

#[test]
fn realtime_cpu_used_5_to_9() {
    for cpu in 5..=9 {
        for content in [Content::Motion, Content::Pan] {
            let mut c = Case::new(640, 360);
            c.s = rt(cpu);
            c.content = content;
            let st = run(&format!("rt cpu{cpu} 640x360 {content:?}"), &c);
            assert!(st.keyframes < st.frames && st.loop_filtered > 0);
        }
    }
}

#[test]
fn realtime_sizes() {
    for (w, h, kbps) in [
        (320, 180, 300),
        (1280, 720, 1500),
        (1920, 1080, 2500),
        (636, 476, 600),
        (328, 248, 300),
        (66, 66, 100),
        (8, 8, 50),
    ] {
        let mut c = Case::new(w, h);
        c.s.bitrate_kbps = kbps;
        c.content = Content::Pan;
        run(&format!("rt {w}x{h}"), &c);
    }
}

#[test]
fn good_quality_cpu2_compound() {
    for (w, h) in [(640, 360), (328, 248), (1280, 720)] {
        let mut c = Case::new(w, h);
        c.two_pass = true;
        c.s = VpxSettings {
            cpu_used: 2,
            good_quality: true,
            aq_mode: 0,
            bitrate_kbps: 800,
            ..Default::default()
        };
        c.content = Content::Pan;
        c.frames = 70;
        let st = run(&format!("good cpu2 {w}x{h}"), &c);
        assert!(st.hidden > 0, "no hidden alt-ref frames");
        assert!(st.blocks.compound > 0, "no compound blocks");
        assert!(st.switchable_filter > 0 && st.tx_select > 0);
    }
}

#[test]
fn tiles() {
    for (cols, rows) in [(1, 0), (2, 0), (0, 1), (2, 2), (1, 1)] {
        let mut c = Case::new(1280, 720);
        c.s.tile_columns_log2 = cols;
        c.s.tile_rows_log2 = rows;
        c.s.bitrate_kbps = 1500;
        c.content = Content::Pan;
        let st = run(&format!("tiles log2 cols {cols} rows {rows}"), &c);
        assert_eq!(
            (st.max_log2_tile_cols, st.max_log2_tile_rows),
            (cols as u32, rows as u32)
        );
    }
}

#[test]
fn error_resilient_and_frame_parallel() {
    for (er, fp) in [(true, false), (false, true), (true, true), (false, false)] {
        let mut c = Case::new(640, 360);
        c.s.error_resilient = er;
        c.s.frame_parallel = fp;
        c.content = Content::Pan;
        let st = run(&format!("error_resilient {er} frame_parallel {fp}"), &c);
        assert_eq!(st.error_resilient > 0, er);
        assert_eq!(st.no_adaptation == st.frames, er || fp);
        if !er {
            assert!(st.prev_frame_mvs > 0, "previous-frame MVs never used");
        }
    }
}

#[test]
fn screen_content() {
    let mut c = Case::new(1280, 720);
    c.s.screen_content = true;
    c.s.bitrate_kbps = 800;
    c.content = Content::Text;
    run("screen content text", &c);
}

#[test]
fn aq_modes_segmentation() {
    for aq in [1, 2, 3] {
        let mut c = Case::new(640, 360);
        c.s.aq_mode = aq;
        c.content = Content::Pan;
        let st = run(&format!("aq-mode {aq}"), &c);
        assert!(st.segmentation > 0, "aq-mode {aq}: no segmentation");
        if aq == 3 {
            assert!(st.blocks.nonzero_segment > 0, "aq-mode {aq}: no segments");
        }
    }
    let mut c = Case::new(640, 360);
    c.s = VpxSettings {
        cpu_used: 2,
        good_quality: true,
        aq_mode: 1,
        ..Default::default()
    };
    c.frames = 70;
    c.two_pass = true;
    c.content = Content::Pan;
    let st = run("good two-pass aq-mode 1", &c);
    assert!(st.segmentation > 0 && st.blocks.nonzero_segment > 0);
}

#[test]
fn lossless() {
    for content in [Content::Motion, Content::Text] {
        let mut c = Case::new(320, 180);
        c.s.lossless = true;
        c.s.aq_mode = 0;
        c.s.bitrate_kbps = 20000;
        c.content = content;
        let st = run(&format!("lossless {content:?}"), &c);
        assert_eq!(st.lossless, st.frames);
    }
}

#[test]
fn forced_keyframes() {
    let mut c = Case::new(640, 360);
    c.key_every = Some(17);
    c.frames = 80;
    c.content = Content::Pan;
    let st = run("keyframe every 17", &c);
    assert_eq!(st.keyframes, 5);
}

#[test]
fn dynamic_resize() {
    let mut c = Case::new(640, 360);
    c.frames = 90;
    c.content = Content::Pan;
    c.resize = vec![
        (20, 320, 180),
        (40, 480, 270),
        (60, 640, 360),
        (75, 636, 476),
    ];
    let st = run(
        "resize 640x360 -> 320x180 -> 480x270 -> 640x360 -> 636x476",
        &c,
    );
    assert!(st.keyframes < 5, "every resize needed a keyframe");
    assert!(
        st.resized_inter > 0 && st.blocks.scaled > 0,
        "no scaled references used"
    );
}

#[test]
fn content_kinds() {
    for content in [
        Content::Motion,
        Content::Noise,
        Content::Flat,
        Content::Text,
        Content::Pan,
    ] {
        let mut c = Case::new(640, 360);
        c.content = content;
        run(&format!("content {content:?}"), &c);
    }
}

#[test]
fn spatial_svc_scaled_reference_and_intra_only() {
    for (w, h) in [(640, 360), (1280, 720), (636, 476)] {
        let mut c = Case::new(w, h);
        c.svc = true;
        c.s.bitrate_kbps = 1200;
        c.content = Content::Pan;
        c.intra_only_at = vec![25, 50];
        let st = run(&format!("svc 2 layers {w}x{h}"), &c);
        assert!(
            st.blocks.scaled > 0,
            "inter-layer prediction did not use scaled references"
        );
        assert!(st.intra_only > 0, "no intra-only frames");
    }
}

#[test]
fn show_existing_frames() {
    let mut c = Case::new(640, 360);
    c.content = Content::Pan;
    c.show_existing_every = Some(5);
    let st = run("show-existing every 5 frames", &c);
    assert!(st.show_existing >= 12);
    let mut c = Case::new(640, 360);
    c.s = VpxSettings {
        cpu_used: 2,
        good_quality: true,
        aq_mode: 0,
        ..Default::default()
    };
    c.frames = 70;
    c.two_pass = true;
    c.content = Content::Pan;
    c.show_existing_every = Some(7);
    run("good two-pass cpu2 + show-existing", &c);
}

// --- syntax the encoder only reaches with its less common controls ----------------

/// A region-of-interest map: segment 1 skips, segment 2 is fixed to intra
/// with its own loop-filter level, segment 3 is fixed to the last frame with
/// a lower q and a negative loop-filter delta.
fn roi() -> RoiSettings {
    RoiSettings {
        segments: 4,
        delta_q: [0, 0, 0, -12, 0, 0, 0, 0],
        delta_lf: [0, 0, 10, -8, 0, 0, 0, 0],
        skip: [0, 1, 0, 0, 0, 0, 0, 0],
        ref_frame: [-1, -1, 0, 1, -1, -1, -1, -1],
    }
}

fn roi_case(w: u32, h: u32) -> Case {
    let mut c = Case::new(w, h);
    c.s = VpxSettings {
        aq_mode: 0,
        roi: Some(roi()),
        ..rt(7)
    };
    c.content = Content::Pan;
    c
}

#[test]
fn roi_segment_skip_ref_frame_and_loop_filter_levels() {
    for (w, h) in [(640, 360), (328, 248)] {
        let st = run(&format!("roi {w}x{h}"), &roi_case(w, h));
        let b = st.blocks;
        assert!(st.segmentation > 0 && b.nonzero_segment > 0, "{st:?}");
        assert!(b.seg_skip > 0, "SEG_LVL_SKIP never decoded: {b:?}");
        assert!(
            b.seg_ref_frame > 0,
            "SEG_LVL_REF_FRAME never decoded: {b:?}"
        );
        assert!(
            b.seg_alt_lf > 0,
            "segment loop-filter levels never decoded: {b:?}"
        );
        assert_eq!(st.seg_abs_delta, 0, "libvpx writes deltas");
    }
}

#[test]
fn roi_with_absolute_segment_data() {
    let mut c = roi_case(640, 360);
    c.flip_abs_delta = true;
    let st = run("roi 640x360 abs_delta", &c);
    assert!(st.seg_abs_delta > 0, "abs_delta never set: {st:?}");
    assert!(st.blocks.seg_alt_lf > 0 && st.blocks.seg_skip > 0);
}

#[test]
fn loop_filter_sharpness() {
    for sharpness in [1u8, 4, 7] {
        let mut c = Case::new(640, 360);
        c.sharpness = Some(sharpness);
        c.content = Content::Pan;
        let st = run(&format!("sharpness {sharpness}"), &c);
        assert!(st.sharpened > 0, "sharpness {sharpness} never filtered");
    }
}

#[test]
fn odd_frame_sizes() {
    for (w, h) in [(641, 359), (359, 641), (1, 1), (2, 2), (17, 33)] {
        for content in [Content::Pan, Content::Noise] {
            let mut c = Case::new(w, h);
            c.content = content;
            c.s.bitrate_kbps = 300;
            let st = run(&format!("odd {w}x{h} {content:?}"), &c);
            assert!(st.keyframes < st.frames);
        }
    }
}

/// Up to eight frames per packet with no superframe index: realtime frames
/// glued together, and good-quality superframes (hidden alt-ref plus a
/// shown frame) with their index stripped.
#[test]
fn multi_frame_packets_without_an_index() {
    for n in [2, 3, 8] {
        let mut c = Case::new(320, 180);
        c.content = Content::Pan;
        c.frames = 64;
        c.concat = n;
        run(&format!("{n} realtime frames per index-less packet"), &c);
    }
    let mut c = Case::new(320, 180);
    c.two_pass = true;
    c.s = VpxSettings {
        cpu_used: 2,
        good_quality: true,
        aq_mode: 0,
        ..Default::default()
    };
    c.frames = 70;
    c.content = Content::Pan;
    c.concat = 1;
    let st = run("good two-pass, superframes", &c);
    assert!(st.hidden > 0);
    c.concat = 2;
    let st = run("good two-pass, two packets per index-less packet", &c);
    assert!(st.hidden > 0, "no hidden frames inside the packets");
}

/// The block shapes the decoder's docs claim, seen in the cases that make
/// them: 64x64 blocks and 32x32 transforms in flat realtime content, and
/// blocks smaller than 8x8 (intra in noise keyframes, inter in good quality).
#[test]
fn block_size_and_transform_coverage() {
    let mut c = Case::new(1280, 720);
    c.content = Content::Flat;
    c.s.bitrate_kbps = 1500;
    let st = run("flat 720p realtime", &c);
    assert!(st.blocks.block64 > 0, "no 64x64 blocks: {:?}", st.blocks);
    assert!(st.blocks.tx32 > 0, "no 32x32 transforms: {:?}", st.blocks);

    let mut c = Case::new(320, 180);
    c.content = Content::Noise;
    c.key_every = Some(1);
    c.s.bitrate_kbps = 3000;
    let st = run("noise keyframes", &c);
    assert!(st.blocks.sub8x8 > 0, "no blocks under 8x8: {:?}", st.blocks);

    let mut c = Case::new(640, 360);
    c.two_pass = true;
    c.s = VpxSettings {
        cpu_used: 2,
        good_quality: true,
        aq_mode: 0,
        bitrate_kbps: 800,
        ..Default::default()
    };
    c.content = Content::Pan;
    c.frames = 70;
    let st = run("good cpu2 640x360 shapes", &c);
    let b = st.blocks;
    assert!(b.sub8x8_inter > 0, "no inter blocks under 8x8: {b:?}");
    assert!(b.tx32 > 0 && b.block64 > 0, "{b:?}");
}

// --- recorded streams -----------------------------------------------------------

/// The frames of an IVF file.
fn ivf_frames(bytes: &[u8]) -> Vec<&[u8]> {
    videocall_codecs::testing::ivf::read_frames(bytes).expect("a complete IVF file")
}

/// Decodes every frame of an IVF stream with both decoders; returns the
/// number of shown frames compared.
fn compare_ivf(name: &str, bytes: &[u8]) -> usize {
    let mut oracle = OracleDecoder::new().expect("oracle");
    let mut ours = Vp9Decoder::new();
    let mut compared = 0;
    for (i, frame) in ivf_frames(bytes).into_iter().enumerate() {
        let want = oracle.decode(frame).expect("libvpx decode");
        let got = ours
            .decode(frame)
            .unwrap_or_else(|e| panic!("{name}: frame {i}: pure-Rust decode failed: {e}"));
        match (want.first(), got) {
            (None, None) => {}
            (Some(w), Some(g)) => {
                assert!(
                    g.export_i420() == w.i420,
                    "{name}: frame {i} differs from libvpx"
                );
                compared += 1;
            }
            _ => panic!("{name}: frame {i}: shown-frame mismatch"),
        }
    }
    eprintln!(
        "{name}: {compared} shown frames bit-exact; {:?}",
        ours.stats()
    );
    compared
}

#[test]
fn repo_fixture_e2e_ivf() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../e2e/fixtures/pure_rust_vp9.ivf"
    );
    let bytes = std::fs::read(path).expect("read e2e fixture");
    assert_eq!(compare_ivf("e2e/fixtures/pure_rust_vp9.ivf", &bytes), 90);
}

/// The recorded streams in `testing::fixtures`, which tests without libvpx
/// decode, are bit-exact with libvpx and have the shape their docs promise.
#[test]
fn checked_in_fixtures_match_libvpx() {
    use videocall_codecs::testing::fixtures;
    let packets = fixtures::vp9_tier_switch();
    assert_eq!(packets.len(), 8);
    assert!(fixtures::vp9_is_keyframe(&packets[0]));
    assert!(
        !fixtures::vp9_is_keyframe(&packets[4]),
        "the resize is a delta frame"
    );
    assert_eq!(
        compare_ivf("vp9_tier_switch.ivf", fixtures::VP9_TIER_SWITCH_IVF),
        8
    );
}

/// Re-records the `testing::fixtures` streams with the linked libvpx:
/// `cargo test -p videocall-codecs --features libvpx,test-utils
/// --test oracle_vp9_decode -- --ignored write_fixtures`.
#[test]
#[ignore = "re-records checked-in fixtures"]
fn write_fixtures() {
    use videocall_codecs::testing::fixtures::vp9_tier_switch_size;
    use videocall_codecs::testing::ivf::IvfWriter;
    use videocall_codecs::testing::vpx_encode::{gradient_i420, VpxCodec};
    let mut encoder = VpxTestEncoder::new(VpxCodec::Vp9, 128, 72).expect("encoder");
    let mut out = IvfWriter::new(Vec::new(), 128, 72, 30).expect("ivf");
    for i in 0..8usize {
        let (w, h) = vp9_tier_switch_size(i);
        if i == 4 {
            encoder.resize(w, h).expect("resize");
        }
        for p in encoder
            .encode(&gradient_i420(w, h, i as u8), i == 0)
            .expect("encode")
        {
            out.write_frame(&p.data, i as u64).expect("write");
        }
    }
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/testing/fixtures/vp9_tier_switch.ivf"
    );
    std::fs::write(path, out.into_inner().expect("flush")).expect("write fixture");
}

/// Every `.ivf` in `$VP9_ORACLE_IVF_DIR` (for streams kept outside the repo,
/// such as the VP9 tracks of the website clips):
/// `VP9_ORACLE_IVF_DIR=... cargo test ... -- --ignored ivf_dir_from_env`.
#[test]
#[ignore = "needs $VP9_ORACLE_IVF_DIR"]
fn ivf_dir_from_env() {
    let dir = std::env::var_os("VP9_ORACLE_IVF_DIR").expect("set $VP9_ORACLE_IVF_DIR");
    let mut total = 0;
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read dir")
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.path());
    for e in entries {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "ivf") {
            let bytes = std::fs::read(&p).expect("read ivf");
            total += compare_ivf(&p.display().to_string(), &bytes);
        }
    }
    eprintln!("ivf dir: {total} shown frames bit-exact");
}
