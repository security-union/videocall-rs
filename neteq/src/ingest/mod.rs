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

//! Glue between the videocall-rs wire format and NetEq's RTP-shaped input.
//!
//! The videocall wire carries Opus packets with a 64-bit sequence number and
//! the sender's wall clock, not RTP headers. Clients (the browser worker,
//! native clients) rebuild NetEq's sequence numbers and timestamps with
//! [`RtpTimestampMapper`] and split redundant audio with [`unpack_red`].
//! Pure std: builds for `wasm32-unknown-unknown` and native alike.

pub mod red;
pub mod rtp_timestamp;

pub use red::{unpack_red, RedAudio, MAX_RED_PRIMARY_LEN};
pub use rtp_timestamp::{opus_packet_samples_48k, RtpMapping, RtpTimestampMapper};
