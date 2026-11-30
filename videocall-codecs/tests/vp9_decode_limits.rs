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

//! The decoder's memory and work limits against hand-built hostile streams
//! (`testing::craft`): frame memory a stream can pin, frames one packet can
//! carry, and a stop request between frames.

use std::cell::Cell;

use videocall_codecs::testing::craft::{inter_frame, keyframe, superframe, zero_tile_len};
use videocall_codecs::vp9::dec::{
    DecodeError, DecoderLimits, FrameBuffer, Vp9Decoder, HELD_FRAMES, MAX_FRAMES_PER_PACKET,
};

/// The terminal client's camera limit.
const CAMERA: (u32, u32) = (1920, 1088);

fn key(w: u32, h: u32) -> Vec<u8> {
    keyframe(w, h, zero_tile_len(w, h))
}

fn inter(w: u32, h: u32, refresh: u8) -> Vec<u8> {
    inter_frame(w, h, refresh, zero_tile_len(w, h))
}

#[test]
fn crafted_frames_decode() {
    let mut dec = Vp9Decoder::new();
    let shown = dec.decode(&key(64, 48)).expect("keyframe").expect("shown");
    assert_eq!((shown.crop_width, shown.crop_height), (64, 48));
    drop(shown);
    let shown = dec
        .decode(&inter(56, 48, 0x01))
        .expect("inter")
        .expect("shown");
    assert_eq!((shown.crop_width, shown.crop_height), (56, 48));
}

/// Keyframes that each change the size by a little must not leave every
/// old buffer in the reuse pool (12 of them would be 1.5 GB at 8192 wide).
/// Only the current size may stay, at most two spares.
#[test]
fn keyframes_of_changing_size_do_not_pin_memory() {
    let mut dec = Vp9Decoder::new();
    let frame = FrameBuffer::bytes_for(CAMERA.0, CAMERA.1);
    let mut peak = 0;
    for i in 0..16 {
        let h = CAMERA.1 - 8 * i;
        assert!(dec.decode(&key(CAMERA.0, h)).expect("keyframe").is_some());
        peak = peak.max(dec.held_bytes());
    }
    // The keyframe in all eight slots, plus at most two spares.
    assert!(peak <= 3 * frame, "held {peak} bytes, frame is {frame}");
}

/// One keyframe, then eight inter frames of
/// different sizes, each refreshing another slot. Legal VP9 (every slot may
/// hold its own frame), so it must decode, and held memory stays under
/// the limit's ceiling.
#[test]
fn inter_frames_filling_every_slot_stay_under_the_ceiling() {
    let limits = DecoderLimits::for_frame(CAMERA.0, CAMERA.1);
    assert_eq!(
        limits.max_held_bytes,
        HELD_FRAMES * FrameBuffer::bytes_for(CAMERA.0, CAMERA.1)
    );
    let mut dec = Vp9Decoder::with_limits(limits);
    assert!(dec.decode(&key(CAMERA.0, CAMERA.1)).unwrap().is_some());
    for i in 0..8u32 {
        let shown = dec
            .decode(&inter(CAMERA.0 - 8 * (i + 1), CAMERA.1, 1 << i))
            .unwrap_or_else(|e| panic!("inter frame {i}: {e}"));
        assert!(shown.is_some());
        assert!(dec.held_bytes() <= limits.max_held_bytes);
    }
}

/// A tighter memory limit refuses the buffer that would cross it,
/// before allocating, and the decoder recovers at a keyframe that fits.
#[test]
fn a_frame_over_the_memory_limit_is_refused_and_a_later_keyframe_recovers() {
    let (w, h) = (320, 192);
    let limits = DecoderLimits {
        max_frame_pixels: u64::from(w * h),
        max_held_bytes: 4 * FrameBuffer::bytes_for(w, h),
    };
    let mut dec = Vp9Decoder::with_limits(limits);
    assert!(dec.decode(&key(w, h)).unwrap().is_some());
    let mut refused = None;
    for i in 0..8u32 {
        match dec.decode(&inter(w - 8 * (i + 1), h, 1 << i)) {
            Ok(_) => assert!(dec.held_bytes() <= limits.max_held_bytes),
            Err(e) => {
                refused = Some((i, e));
                break;
            }
        }
    }
    let (at, error) = refused.expect("the limit was reached");
    assert_eq!(error, DecodeError::TooLarge);
    assert!(at >= 2, "refused at frame {at}: too early");
    assert!(dec.held_bytes() <= limits.max_held_bytes);
    // Needs a keyframe now, and one within the limits decodes.
    assert!(dec.decode(&inter(w, h, 1)).is_err());
    assert!(dec.decode(&key(w, h)).unwrap().is_some());
}

/// The pixel limit is an area, so a portrait frame of the same class
/// decodes and one pixel row over is refused, with nothing allocated.
#[test]
fn the_pixel_limit_is_an_area_checked_before_allocation() {
    let limits = DecoderLimits::for_frame(CAMERA.0, CAMERA.1);
    let mut dec = Vp9Decoder::with_limits(limits);
    for (w, h) in [(8192, 8192), (1920, 1089), (4096, 1088)] {
        assert_eq!(
            dec.decode(&key(w, h)).err(),
            Some(DecodeError::TooLarge),
            "{w}x{h}"
        );
        assert_eq!(dec.held_bytes(), 0, "{w}x{h}: nothing allocated");
    }
    for (w, h) in [(1088, 1920), (1920, 1080), (CAMERA.0, CAMERA.1)] {
        assert!(dec.decode(&key(w, h)).unwrap().is_some(), "{w}x{h}");
    }
    // An inter frame over the limit is refused at its header too.
    assert_eq!(
        dec.decode(&inter(1928, 1088, 1)).err(),
        Some(DecodeError::TooLarge)
    );
}

/// The default limits accept any frame up to `MAX_DIM` per side.
#[test]
fn default_limits_keep_todays_behaviour() {
    assert_eq!(Vp9Decoder::new().limits(), DecoderLimits::default());
    let mut dec = Vp9Decoder::new();
    assert!(dec.decode(&key(4000, 2200)).unwrap().is_some());
    assert_eq!(dec.decode(&key(8193, 8)).err(), Some(DecodeError::TooLarge));
}

/// A packet with no superframe index may carry eight frames, the
/// most an index can describe. A ninth is refused with a typed error
/// instead of decoded (456 of them took 4.7 s in one call).
#[test]
fn a_packet_without_an_index_decodes_at_most_eight_frames() {
    let one = key(64, 64);
    let mut dec = Vp9Decoder::new();
    let eight = one.repeat(MAX_FRAMES_PER_PACKET);
    assert!(dec.decode(&eight).expect("eight frames").is_some());
    assert_eq!(dec.stats().frames, 8);
    let nine = one.repeat(MAX_FRAMES_PER_PACKET + 1);
    assert_eq!(dec.decode(&nine).err(), Some(DecodeError::TooManyFrames));
    assert_eq!(dec.stats().frames, 16, "the ninth was not decoded");
    // The stream needs a keyframe now; the next one decodes.
    assert!(dec.decode(&inter(64, 64, 1)).is_err());
    assert!(dec.decode(&one).unwrap().is_some());
}

/// A stop request is seen between the frames of one packet, with or
/// without an index.
#[test]
fn a_stop_request_is_seen_between_frames() {
    let frames = vec![key(64, 64), inter(64, 64, 1), inter(64, 64, 1)];
    for packet in [superframe(&frames), frames.concat()] {
        let mut dec = Vp9Decoder::new();
        let asked = Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            true
        };
        assert_eq!(
            dec.decode_until(&packet, &stop).err(),
            Some(DecodeError::Interrupted)
        );
        assert_eq!(asked.get(), 1, "asked before the second frame");
        assert_eq!(dec.stats().frames, 1);
        // Not stopping decodes all three.
        let mut dec = Vp9Decoder::new();
        assert!(dec.decode_until(&packet, &|| false).unwrap().is_some());
        assert_eq!(dec.stats().frames, 3);
    }
}

/// `stats().pixels` counts the area of every decoded frame.
#[test]
fn decoded_pixels_are_counted() {
    let mut dec = Vp9Decoder::new();
    dec.decode(&key(64, 48)).unwrap();
    dec.decode(&inter(32, 48, 1)).unwrap();
    assert_eq!(dec.stats().pixels, 64 * 48 + 32 * 48);
}
