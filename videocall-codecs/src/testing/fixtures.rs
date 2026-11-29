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

//! Recorded libvpx VP9 streams for tests that must not link libvpx.
//!
//! Each stream shows syntax the pure-Rust encoder never emits. The
//! `oracle_vp9_decode` test checks every fixture against libvpx and can
//! re-record them (`write_fixtures`, ignored).

/// `fixtures/vp9_tier_switch.ivf`: 8 frames from the libvpx realtime VP9
/// encoder (`VpxTestEncoder::new(Vp9, 128, 72)`, `gradient_i420(w, h, i)`
/// pictures): a keyframe and three deltas at 128x72, then the encoder is
/// resized and four deltas follow at 64x36. Frame 4 changes the size without
/// a keyframe, predicting from the 128x72 references through scaled motion
/// compensation.
pub const VP9_TIER_SWITCH_IVF: &[u8] = include_bytes!("fixtures/vp9_tier_switch.ivf");

/// The size of each frame of [`VP9_TIER_SWITCH_IVF`].
pub fn vp9_tier_switch_size(frame: usize) -> (u32, u32) {
    if frame < 4 {
        (128, 72)
    } else {
        (64, 36)
    }
}

/// The packets of [`VP9_TIER_SWITCH_IVF`].
pub fn vp9_tier_switch() -> Vec<Vec<u8>> {
    super::ivf::read_frames(VP9_TIER_SWITCH_IVF)
        .expect("the checked-in fixture is a valid IVF file")
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect()
}

/// Whether a VP9 packet starts with a keyframe: `frame_type` is bit 2 of the
/// first header byte (frame_marker, profile_low_bit, profile_high_bit,
/// show_existing_frame, frame_type, ...) for profiles 0 to 2, and 0 means
/// KEY_FRAME. A show-existing packet is never a keyframe.
pub fn vp9_is_keyframe(packet: &[u8]) -> bool {
    packet
        .first()
        .is_some_and(|&b| b >> 6 == 0b10 && b & 0x08 == 0 && b & 0x04 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_switch_has_one_keyframe_then_a_resize() {
        let packets = vp9_tier_switch();
        assert_eq!(packets.len(), 8);
        assert!(vp9_is_keyframe(&packets[0]));
        assert!(packets[1..].iter().all(|p| !vp9_is_keyframe(p)));
    }

    #[test]
    fn tier_switch_decodes_at_both_sizes() {
        let mut decoder = crate::vp9::dec::Vp9Decoder::new();
        for (i, packet) in vp9_tier_switch().iter().enumerate() {
            let frame = decoder.decode_frame(packet).expect("decode");
            assert_eq!(
                (frame.crop_width, frame.crop_height),
                vp9_tier_switch_size(i)
            );
        }
    }
}
