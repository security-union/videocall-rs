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

//! Video decoder backends, and the one table that picks between them.
//!
//! One backend exists: the pure-Rust VP9 decoder from `videocall-codecs`, a
//! port of libvpx's VP9 Profile 0 decoder that matches it byte for byte (its
//! `oracle_vp9_decode` tests). No C codec is linked. VP8 has no backend, so a
//! VP8 stream gets its own "VP8 video, can't show" tile. Each stream kind
//! has its own size and memory limits ([`limits_for`]). Adding a backend is a
//! [`BackendKind`] variant, its arm in `build`, and its place in
//! [`preference`].

use videocall_codecs::frame::FrameCodec;
use videocall_codecs::vp9::dec::{DecodeError, DecoderLimits, Vp9Decoder};
use videocall_core::model::StreamKind;

/// The largest camera picture decoded, by area: 1080p in either
/// orientation (1920x1088 is 1080p rounded up to whole macroblocks, as
/// encoders code it). Browsers send at most 720p camera video; the CLI's
/// `stream --resolution` can ask for more, and a camera over 1080p is
/// refused here (its tile says so) rather than decoded.
pub const CAMERA_LIMIT: (u32, u32) = (1920, 1088);
/// The largest screen-share picture decoded, by area: 4K UHD, either
/// orientation. Browsers send shares at most 1080p today; this leaves room
/// for a 2560x1600 or an ultrawide 3440x1440 screen.
pub const SCREEN_LIMIT: (u32, u32) = (3840, 2160);

/// The decoder limits for one stream kind: at most the kind's picture area,
/// and frame memory for ten frames of that size (eight references, the
/// frame being decoded, one spare), so a stream of odd shapes cannot pin
/// more. That is 39.5 MB for a camera and 141 MB for a screen.
pub fn limits_for(kind: StreamKind) -> DecoderLimits {
    let (w, h) = match kind {
        StreamKind::Camera => CAMERA_LIMIT,
        StreamKind::Screen => SCREEN_LIMIT,
    };
    DecoderLimits::for_frame(w, h)
}

/// A decoded picture: tightly packed I420 (chroma rounded up).
pub struct I420 {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Why a backend could not decode a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    /// Valid stream we cannot decode (a feature or codec we lack). Retrying
    /// will not help.
    Unsupported(String),
    /// A damaged or out-of-order frame. A keyframe recovers.
    Corrupt(String),
    /// The frame is over the stream's size or memory limit
    /// ([`limits_for`]). A later keyframe within the limit recovers.
    TooLarge,
    /// The stop check said stop between two frames of one packet.
    Interrupted,
    /// The decoder panicked (caught). A fresh decoder at a later keyframe
    /// recovers.
    Panicked,
}

/// A video decoder. Created on, and used only by, its decode thread.
pub trait VideoBackend {
    /// Decodes one packet. `Ok(None)` is a packet with nothing to show.
    /// `stop` is asked between the frames of a multi-frame packet.
    fn decode(
        &mut self,
        data: &[u8],
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<I420>, BackendError>;
    /// Pixels decoded so far, hidden frames included (what a decode costs).
    fn decoded_pixels(&self) -> u64;
    /// For logs.
    fn name(&self) -> &'static str;
    /// A picture's buffer the caller is done with, for the next picture
    /// to reuse. Backends that cannot reuse one drop it.
    fn recycle(&mut self, _buffer: Vec<u8>) {}
}

/// The backends this binary was built with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    PureVp9,
}

/// Backends to try for `codec`, best first. Empty means the codec has no
/// decoder in this build.
pub fn preference(codec: FrameCodec) -> &'static [BackendKind] {
    match codec {
        FrameCodec::Vp9Profile0Level10Bit8 => &[BackendKind::PureVp9],
        FrameCodec::Vp8 | FrameCodec::Unspecified => &[],
    }
}

fn build(
    kind: BackendKind,
    codec: FrameCodec,
    stream: StreamKind,
) -> Option<Box<dyn VideoBackend>> {
    match kind {
        BackendKind::PureVp9 => (codec == FrameCodec::Vp9Profile0Level10Bit8)
            .then(|| Box::new(PureVp9::with_limits(limits_for(stream))) as _),
    }
}

/// The first backend in [`preference`] that starts for `codec`, if any,
/// with the limits of the `stream` kind it decodes.
pub fn backend_for(codec: FrameCodec, stream: StreamKind) -> Option<Box<dyn VideoBackend>> {
    preference(codec)
        .iter()
        .find_map(|&kind| build(kind, codec, stream))
}

/// Buffers [`PureVp9`] keeps for reuse. A picture is in the slot while the
/// next one decodes, so two cover the steady state.
const SPARE_BUFFERS: usize = 2;

/// The pure-Rust VP9 decoder from `videocall-codecs`.
#[derive(Default)]
pub struct PureVp9 {
    decoder: Vp9Decoder,
    /// Recycled picture buffers, refilled by [`VideoBackend::recycle`].
    spare: Vec<Vec<u8>>,
}

impl PureVp9 {
    /// A decoder that refuses frames over `limits`.
    pub fn with_limits(limits: DecoderLimits) -> Self {
        Self {
            decoder: Vp9Decoder::with_limits(limits),
            spare: Vec::new(),
        }
    }
}

impl VideoBackend for PureVp9 {
    fn decode(
        &mut self,
        data: &[u8],
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<I420>, BackendError> {
        match self.decoder.decode_until(data, stop) {
            Ok(Some(frame)) => {
                let mut out = self.spare.pop().unwrap_or_default();
                frame.export_i420_into(&mut out);
                Ok(Some(I420 {
                    width: frame.crop_width,
                    height: frame.crop_height,
                    data: out,
                }))
            }
            Ok(None) => Ok(None),
            Err(DecodeError::Unsupported(what)) => Err(BackendError::Unsupported(what.into())),
            Err(DecodeError::TooLarge) => Err(BackendError::TooLarge),
            Err(DecodeError::Interrupted) => Err(BackendError::Interrupted),
            Err(e) => Err(BackendError::Corrupt(e.to_string())),
        }
    }

    fn decoded_pixels(&self) -> u64 {
        self.decoder.stats().pixels
    }

    fn name(&self) -> &'static str {
        "pure-rust-vp9"
    }

    fn recycle(&mut self, buffer: Vec<u8>) {
        if self.spare.len() < SPARE_BUFFERS {
            self.spare.push(buffer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use videocall_codecs::testing::fixtures;

    #[test]
    fn table_lists_only_compiled_backends() {
        assert_eq!(
            preference(FrameCodec::Vp9Profile0Level10Bit8),
            &[BackendKind::PureVp9]
        );
        assert!(preference(FrameCodec::Unspecified).is_empty());
        assert!(backend_for(FrameCodec::Unspecified, StreamKind::Camera).is_none());
        // VP8 has no decoder: the tile says it can't decode.
        assert!(preference(FrameCodec::Vp8).is_empty());
        assert!(backend_for(FrameCodec::Vp8, StreamKind::Camera).is_none());
        assert_eq!(
            backend_for(FrameCodec::Vp9Profile0Level10Bit8, StreamKind::Screen).map(|b| b.name()),
            Some("pure-rust-vp9")
        );
    }

    /// A recycled buffer carries the next picture: same allocation, new
    /// pixels, through a resolution change.
    #[test]
    fn recycled_buffers_are_reused() {
        let mut backend = PureVp9::default();
        let mut previous: Option<*const u8> = None;
        for (i, packet) in fixtures::vp9_tier_switch().iter().enumerate() {
            let picture = backend
                .decode(packet, &|| false)
                .expect("decode")
                .expect("shown");
            let (w, h) = fixtures::vp9_tier_switch_size(i);
            assert_eq!((picture.width, picture.height), (w, h));
            let chroma = (w.div_ceil(2) * h.div_ceil(2)) as usize;
            assert_eq!(picture.data.len(), (w * h) as usize + 2 * chroma);
            if let Some(ptr) = previous {
                assert_eq!(picture.data.as_ptr(), ptr, "frame {i} reused the buffer");
            }
            previous = Some(picture.data.as_ptr());
            backend.recycle(picture.data);
        }
    }

    use videocall_codecs::testing::craft::{keyframe, superframe, zero_tile_len};

    fn key(w: u32, h: u32) -> Vec<u8> {
        keyframe(w, h, zero_tile_len(w, h))
    }

    fn vp9(kind: StreamKind) -> Box<dyn VideoBackend> {
        backend_for(FrameCodec::Vp9Profile0Level10Bit8, kind).expect("vp9")
    }

    /// The camera takes up to 1920x1088 worth of pixels in either
    /// orientation, the screen up to 3840x2160; past that a frame is
    /// refused before the decoder allocates, as a recoverable error.
    #[test]
    fn limits_follow_the_stream_kind() {
        let mut camera = vp9(StreamKind::Camera);
        for (w, h) in [(1920, 1080), (1080, 1920), (1920, 1088)] {
            assert!(
                camera.decode(&key(w, h), &|| false).unwrap().is_some(),
                "{w}x{h}"
            );
        }
        for (w, h) in [(1920, 1090), (2560, 1440)] {
            assert_eq!(
                camera.decode(&key(w, h), &|| false).err(),
                Some(BackendError::TooLarge),
                "{w}x{h}"
            );
        }
        // The decoder recovers at a keyframe within the limit.
        assert!(camera.decode(&key(640, 360), &|| false).unwrap().is_some());
        let mut screen = vp9(StreamKind::Screen);
        for (w, h) in [(3840, 2160), (2160, 3840), (2560, 1600)] {
            assert!(
                screen.decode(&key(w, h), &|| false).unwrap().is_some(),
                "{w}x{h}"
            );
        }
        assert_eq!(
            screen.decode(&key(3840, 2176), &|| false).err(),
            Some(BackendError::TooLarge)
        );
    }

    /// A stop request ends a multi-frame packet between frames.
    #[test]
    fn a_stop_request_interrupts_a_packet() {
        let packet = superframe(&[key(64, 64), key(64, 64)]);
        assert_eq!(
            vp9(StreamKind::Camera).decode(&packet, &|| true).err(),
            Some(BackendError::Interrupted)
        );
        let mut backend = vp9(StreamKind::Camera);
        assert!(backend.decode(&packet, &|| false).unwrap().is_some());
        assert_eq!(backend.decoded_pixels(), 2 * 64 * 64);
    }

    #[test]
    fn spare_buffers_are_bounded() {
        let mut backend = PureVp9::default();
        for _ in 0..10 {
            backend.recycle(vec![0; 16]);
        }
        assert_eq!(backend.spare.len(), SPARE_BUFFERS);
    }
}
