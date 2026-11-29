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
// Portions derived from libvpx, Copyright (c) The WebM Project authors. See LICENSE-libvpx.

//! Bit readers for the decoder.
//!
//! [`BoolDecoder`] is a port of libvpx `vpx_dsp/bitreader.{c,h}`: a 64-bit
//! window (`BD_VALUE`), the same refill rule, the same `LOTS_OF_BITS` marker
//! for reads past the end, and the same [`BoolDecoder::has_error`] and
//! [`BoolDecoder::find_end`] semantics. Keeping the state machine identical is
//! what makes truncated or padded tiles behave exactly like libvpx.
//!
//! [`BitReader`] is the plain MSB-first reader for the uncompressed header
//! (`vpx_dsp/bitreader_buffer.c`); reading past its end is an error.

use super::DecodeError;

const BD_VALUE_SIZE: i32 = 64;
const LOTS_OF_BITS: i32 = 0x4000_0000;

/// `vpx_norm`: leading zeros of an 8-bit range, the renormalisation shift.
const NORM: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 1usize;
    while i < 256 {
        let mut n = 0u8;
        let mut v = i;
        while v < 128 {
            v <<= 1;
            n += 1;
        }
        t[i] = n;
        i += 1;
    }
    t[0] = 0;
    t
};

/// Boolean (arithmetic) decoder, `vpx_reader`.
#[derive(Clone)]
pub struct BoolDecoder<'a> {
    buf: &'a [u8],
    pos: usize,
    value: u64,
    count: i32,
    range: u32,
}

impl<'a> BoolDecoder<'a> {
    /// `vpx_reader_init`: fails (like libvpx) when the marker bit is set.
    pub fn new(buf: &'a [u8]) -> Result<Self, DecodeError> {
        let mut r = Self {
            buf,
            pos: 0,
            value: 0,
            count: -8,
            range: 255,
        };
        r.fill();
        if r.read_bool(128) {
            return Err(DecodeError::Corrupt("bool decoder marker bit set"));
        }
        Ok(r)
    }

    /// `vpx_reader_fill`.
    #[inline(never)]
    fn fill(&mut self) {
        let bytes_left = self.buf.len() - self.pos;
        let bits_left = (bytes_left as u64) * 8;
        let mut shift = BD_VALUE_SIZE - 8 - (self.count + 8);
        let mut count = self.count;
        let mut value = self.value;
        if bits_left > BD_VALUE_SIZE as u64 {
            let bits = (shift & !7) + 8;
            let mut be = [0u8; 8];
            be.copy_from_slice(&self.buf[self.pos..self.pos + 8]);
            let big = u64::from_be_bytes(be);
            let nv = big >> (BD_VALUE_SIZE - bits);
            count += bits;
            self.pos += (bits >> 3) as usize;
            value |= nv << (shift & 7);
        } else {
            let bits_over = shift + 8 - bits_left as i32;
            let mut loop_end = 0;
            if bits_over >= 0 {
                count += LOTS_OF_BITS;
                loop_end = bits_over;
            }
            if bits_over < 0 || bits_left > 0 {
                while shift >= loop_end {
                    count += 8;
                    value |= (self.buf[self.pos] as u64) << shift;
                    self.pos += 1;
                    shift -= 8;
                }
            }
        }
        self.value = value;
        self.count = count;
    }

    /// `vpx_read`.
    #[inline(always)]
    pub fn read_bool(&mut self, prob: u8) -> bool {
        let split = (self.range * prob as u32 + (256 - prob as u32)) >> 8;
        if self.count < 0 {
            self.fill();
        }
        let bigsplit = (split as u64) << (BD_VALUE_SIZE - 8);
        let (bit, range) = if self.value >= bigsplit {
            self.value -= bigsplit;
            (true, self.range - split)
        } else {
            (false, split)
        };
        let shift = NORM[range as usize & 0xff] as u32;
        self.range = range << shift;
        self.value <<= shift;
        self.count -= shift as i32;
        bit
    }

    /// `vpx_read_bit`.
    #[inline(always)]
    pub fn read_bit(&mut self) -> u32 {
        self.read_bool(128) as u32
    }

    /// `vpx_read_literal`: `bits` MSB-first equiprobable bits.
    #[inline]
    pub fn read_literal(&mut self, bits: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..bits {
            v = (v << 1) | self.read_bit();
        }
        v
    }

    /// `vpx_read_tree`: walks a libvpx tree (`tree[i] <= 0` is leaf `-tree[i]`).
    #[inline]
    pub fn read_tree(&mut self, tree: &[i8], probs: &[u8]) -> usize {
        let mut i: i32 = 0;
        loop {
            let b = self.read_bool(probs[(i >> 1) as usize]) as i32;
            i = tree[(i + b) as usize] as i32;
            if i <= 0 {
                return (-i) as usize;
            }
        }
    }

    /// `vpx_reader_has_error`: true once reads ran well past the end.
    pub fn has_error(&self) -> bool {
        self.count > BD_VALUE_SIZE && self.count < LOTS_OF_BITS
    }

    /// `vpx_reader_find_end`: offset just after the last consumed byte.
    pub fn find_end(&self) -> usize {
        let mut count = self.count;
        let mut pos = self.pos;
        while count > 8 && count < BD_VALUE_SIZE {
            count -= 8;
            pos -= 1;
        }
        pos
    }
}

/// MSB-first raw bit reader for the uncompressed header.
pub struct BitReader<'a> {
    buf: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    /// A reader at the first bit of `buf`.
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, bit: 0 }
    }

    /// One bit; past the end is [`DecodeError::Truncated`].
    pub fn bit(&mut self) -> Result<u32, DecodeError> {
        let byte = self.bit >> 3;
        if byte >= self.buf.len() {
            return Err(DecodeError::Truncated);
        }
        let v = (self.buf[byte] >> (7 - (self.bit & 7))) & 1;
        self.bit += 1;
        Ok(v as u32)
    }

    /// `n` bits, MSB first.
    pub fn literal(&mut self, n: u32) -> Result<u32, DecodeError> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Ok(v)
    }

    /// `vpx_rb_read_signed_literal`: magnitude then sign.
    pub fn signed_literal(&mut self, n: u32) -> Result<i32, DecodeError> {
        let v = self.literal(n)? as i32;
        Ok(if self.bit()? != 0 { -v } else { v })
    }

    /// `vpx_rb_bytes_read`.
    pub fn bytes_read(&self) -> usize {
        self.bit.div_ceil(8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vp9::common::bool_coder::BoolWriter;

    /// Round trip against the encoder's writer, including literals and
    /// reads well past the end (which must not panic).
    #[test]
    fn round_trip_with_encoder_writer() {
        let mut w = BoolWriter::new();
        let probs: Vec<u8> = (0..5000u32).map(|i| (1 + (i * 37) % 255) as u8).collect();
        let bits: Vec<bool> = (0..5000u32)
            .map(|i| i.wrapping_mul(2654435761) >> 31 == 1)
            .collect();
        for (&b, &p) in bits.iter().zip(&probs) {
            w.write(b as u8, p);
        }
        let data = w.finalize();
        let mut r = BoolDecoder::new(&data).expect("init");
        for (i, (&b, &p)) in bits.iter().zip(&probs).enumerate() {
            assert_eq!(r.read_bool(p), b, "bit {i}");
        }
        assert!(!r.has_error());
        for _ in 0..10_000 {
            r.read_bool(1);
        }
        assert!(r.has_error());
    }

    #[test]
    fn empty_and_tiny_buffers_do_not_panic() {
        for len in 0..12 {
            let data = vec![0x5au8; len];
            if let Ok(mut r) = BoolDecoder::new(&data) {
                for _ in 0..200 {
                    r.read_bool(200);
                }
                let _ = r.find_end();
            }
        }
    }
}
