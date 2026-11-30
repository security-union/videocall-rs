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

//! The redundant-audio ("opus-red") payload on the videocall wire.
//!
//! Layout: `[u32 LE primary_len][primary][u32 LE redundant_seq][redundant]`.
//! The redundant frame is the sender's previous packet; a receiver injects it
//! only when that sequence number never arrived on its own.

/// Largest primary frame accepted. An Opus frame never comes close; anything
/// larger is a corrupt or hostile packet.
pub const MAX_RED_PRIMARY_LEN: usize = 10_000;

/// A split RED payload, borrowing from the packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedAudio<'a> {
    /// The packet's own Opus frame.
    pub primary: &'a [u8],
    /// Sequence number of the redundant frame (low 32 bits of the wire's).
    pub redundant_seq: u32,
    /// The previous Opus frame, possibly empty.
    pub redundant: &'a [u8],
}

/// Splits a RED payload. `None` if it is truncated or its primary length is
/// implausible; the caller then treats the whole payload as plain Opus.
pub fn unpack_red(data: &[u8]) -> Option<RedAudio<'_>> {
    let len_bytes: [u8; 4] = data.get(..4)?.try_into().ok()?;
    let primary_len = u32::from_le_bytes(len_bytes) as usize;
    if primary_len > MAX_RED_PRIMARY_LEN {
        return None;
    }
    let seq_offset = 4 + primary_len;
    let seq_bytes: [u8; 4] = data.get(seq_offset..seq_offset + 4)?.try_into().ok()?;
    Some(RedAudio {
        primary: &data[4..seq_offset],
        redundant_seq: u32::from_le_bytes(seq_bytes),
        redundant: &data[seq_offset + 4..],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(primary: &[u8], seq: u32, redundant: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&(primary.len() as u32).to_le_bytes());
        data.extend_from_slice(primary);
        data.extend_from_slice(&seq.to_le_bytes());
        data.extend_from_slice(redundant);
        data
    }

    #[test]
    fn unpacks_valid_data() {
        let data = pack(b"primary_frame", 42, b"redundant_frame");
        let red = unpack_red(&data).expect("valid");
        assert_eq!(red.primary, b"primary_frame");
        assert_eq!(red.redundant_seq, 42);
        assert_eq!(red.redundant, b"redundant_frame");
    }

    #[test]
    fn rejects_empty_and_short_input() {
        assert!(unpack_red(&[]).is_none());
        assert!(unpack_red(&[0, 0, 0]).is_none());
        assert!(unpack_red(&[0; 7]).is_none());
    }

    #[test]
    fn eight_zero_bytes_are_two_empty_frames() {
        let red = unpack_red(&[0; 8]).expect("valid");
        assert!(red.primary.is_empty());
        assert_eq!(red.redundant_seq, 0);
        assert!(red.redundant.is_empty());
    }

    #[test]
    fn rejects_primary_len_over_the_sanity_limit() {
        let mut data = ((MAX_RED_PRIMARY_LEN + 1) as u32).to_le_bytes().to_vec();
        data.extend_from_slice(&[0; 8]);
        assert!(unpack_red(&data).is_none());
    }

    #[test]
    fn accepts_primary_len_at_the_sanity_limit() {
        let data = pack(&vec![7; MAX_RED_PRIMARY_LEN], 1, b"r");
        let red = unpack_red(&data).expect("at the limit");
        assert_eq!(red.primary.len(), MAX_RED_PRIMARY_LEN);
    }

    #[test]
    fn rejects_primary_len_past_the_end() {
        let mut data = 100u32.to_le_bytes().to_vec();
        data.extend_from_slice(&[0; 20]);
        assert!(unpack_red(&data).is_none());
    }

    #[test]
    fn rejects_missing_redundant_seq() {
        let mut data = 3u32.to_le_bytes().to_vec();
        data.extend_from_slice(b"abc");
        data.extend_from_slice(&[1, 2]);
        assert!(unpack_red(&data).is_none());
    }

    #[test]
    fn redundant_frame_may_be_empty() {
        let data = pack(b"abc", 9, b"");
        let red = unpack_red(&data).expect("valid");
        assert_eq!(red.primary, b"abc");
        assert!(red.redundant.is_empty());
    }

    #[test]
    fn preserves_binary_data_and_max_sequence() {
        let primary: Vec<u8> = (0..=255).collect();
        let data = pack(&primary, u32::MAX, &[0xAA]);
        let red = unpack_red(&data).expect("valid");
        assert_eq!(red.primary, primary.as_slice());
        assert_eq!(red.redundant_seq, u32::MAX);
        assert_eq!(red.redundant, &[0xAA]);
    }
}
