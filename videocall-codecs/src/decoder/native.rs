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

//! The native threaded decoder: the pure-Rust VP9 decoder
//! ([`crate::vp9::dec::Vp9Decoder`]) on its own thread, reporting pictures
//! through a callback (the [`Decodable`] shape the jitter buffer drives).
//! No C codec is linked for decoding. VP8 has no decoder here: its frames
//! are dropped, with one warning.

use super::{Decodable, DecodedFrame, VideoCodec};
use crate::frame::FrameBuffer;
use crate::vp9::dec::Vp9Decoder;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

/// A message sent to the native decoder thread.
enum DecoderMessage {
    /// A frame to be decoded.
    Frame(FrameBuffer),
    /// A signal to shut down the thread.
    Shutdown,
}

/// What runs on the decoder thread.
enum ThreadDecoder {
    Vp9(Box<Vp9Decoder>),
    /// Accepts frames and produces nothing (simulations, codecs without a
    /// decoder).
    Mock,
}

impl ThreadDecoder {
    fn for_codec(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::Vp9Profile0Level10Bit8 => ThreadDecoder::Vp9(Box::default()),
            VideoCodec::Mock => ThreadDecoder::Mock,
            VideoCodec::Vp8 | VideoCodec::Unspecified => {
                log::warn!("[NativeDecoder] no decoder for {codec:?}; dropping frames");
                ThreadDecoder::Mock
            }
        }
    }

    fn decode(&mut self, frame_buffer: &FrameBuffer) -> Option<DecodedFrame> {
        let ThreadDecoder::Vp9(decoder) = self else {
            log::debug!("[MOCK_DECODER] frame {}", frame_buffer.sequence_number());
            return None;
        };
        match decoder.decode(&frame_buffer.frame.data) {
            Ok(Some(picture)) => Some(DecodedFrame {
                sequence_number: frame_buffer.sequence_number(),
                width: picture.crop_width,
                height: picture.crop_height,
                data: picture.export_i420(),
            }),
            Ok(None) => None,
            Err(e) => {
                log::debug!(
                    "[NativeDecoder] frame {}: {e}",
                    frame_buffer.sequence_number()
                );
                None
            }
        }
    }
}

pub struct NativeDecoder {
    thread_handle: Option<JoinHandle<()>>,
    sender: Sender<DecoderMessage>,
}

impl Decodable for NativeDecoder {
    /// The decoded frame type for native decoding.
    type Frame = DecodedFrame;

    fn new(codec: VideoCodec, on_decoded_frame: Box<dyn Fn(Self::Frame) + Send + Sync>) -> Self {
        let (sender, receiver) = mpsc::channel();
        let thread_handle = Some(thread::spawn(move || {
            // Created here: the decoder's reference frames are `Rc`s and
            // never leave this thread.
            let mut decoder = ThreadDecoder::for_codec(codec);
            while let Ok(message) = receiver.recv() {
                match message {
                    DecoderMessage::Frame(frame_buffer) => {
                        if let Some(frame) = decoder.decode(&frame_buffer) {
                            on_decoded_frame(frame);
                        }
                    }
                    DecoderMessage::Shutdown => break,
                }
            }
        }));
        NativeDecoder {
            thread_handle,
            sender,
        }
    }

    fn decode(&self, frame: FrameBuffer) {
        if self.sender.send(DecoderMessage::Frame(frame)).is_err() {
            log::debug!("[NativeDecoder] decoder thread is gone; dropping a frame");
        }
    }
}

impl Drop for NativeDecoder {
    fn drop(&mut self) {
        let _ = self.sender.send(DecoderMessage::Shutdown);
        if let Some(handle) = self.thread_handle.take() {
            if handle.join().is_err() {
                log::error!("[NativeDecoder] decoder thread panicked");
            }
        }
    }
}

#[cfg(all(test, feature = "test-utils"))]
mod tests {
    use super::*;
    use crate::encoder::{Encodable, EncoderConfig};
    use crate::frame::{FrameCodec, FrameType, VideoFrame};
    use crate::testing::i420::moving_box;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn decode_through_native(codec: VideoCodec, width: u32, height: u32) -> Vec<DecodedFrame> {
        let mut encoder = crate::vp9::Vp9Encoder::new(EncoderConfig {
            width,
            height,
            framerate: 30,
            bitrate_kbps: 300,
            keyframe_interval: 100,
            min_quantizer: 20,
            max_quantizer: 50,
            cpu_used: 7,
        })
        .unwrap();
        let out: Arc<Mutex<Vec<DecodedFrame>>> = Arc::default();
        let sink = out.clone();
        let decoder = NativeDecoder::new(codec, Box::new(move |f| sink.lock().unwrap().push(f)));
        for seq in 0..3u64 {
            let picture = moving_box(width, height, seq as u32);
            let packet = encoder
                .encode(seq as i64, &picture)
                .unwrap()
                .expect("a frame");
            decoder.decode(FrameBuffer::new(
                VideoFrame {
                    sequence_number: seq,
                    frame_type: if packet.is_keyframe {
                        FrameType::KeyFrame
                    } else {
                        FrameType::DeltaFrame
                    },
                    codec: FrameCodec::Vp9Profile0Level10Bit8,
                    data: packet.data,
                    timestamp: 0.0,
                },
                0,
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while out.lock().unwrap().len() < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(decoder);
        let frames = out.lock().unwrap().clone();
        frames
    }

    fn expected_len(w: usize, h: usize) -> usize {
        w * h + 2 * w.div_ceil(2) * h.div_ceil(2)
    }

    #[test]
    fn vp9_frames_report_their_size() {
        let frames = decode_through_native(VideoCodec::Vp9Profile0Level10Bit8, 64, 48);
        assert_eq!(frames.len(), 3);
        assert_eq!((frames[0].width, frames[0].height), (64, 48));
        assert_eq!(frames[0].data.len(), expected_len(64, 48));
    }

    #[test]
    fn vp8_has_no_decoder_and_drops_frames() {
        assert!(decode_through_native(VideoCodec::Vp8, 64, 48).is_empty());
    }
}
