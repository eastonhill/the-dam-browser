//! The bit reader and the field encodings of the headers (ISO/IEC 18181-1
//! clause A / B: `u(n)`, `U32`, `U64`, `F16`, `Bool`, `Enum`).

use super::Result;
use crate::ImageError;

/// Reads bits least significant first. Past the end it yields zeros;
/// [`BitReader::overrun`] tells whether that happened.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    /// Next byte to load into `buf` (may run past the end: zeros).
    pos: usize,
    buf: u64,
    /// Valid bits in `buf`.
    count: u32,
}

/// One of the four choices of a `U32` field.
#[derive(Clone, Copy)]
pub(crate) enum D {
    Val(u32),
    Bits(u32),
    BitsOffset(u32, u32),
}

pub(crate) use D::{Bits, BitsOffset, Val};

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, buf: 0, count: 0 }
    }

    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        if self.count > 56 {
            return;
        }
        if let Some(bytes) = self.data.get(self.pos..self.pos + 8) {
            self.buf |= u64::from_le_bytes(bytes.try_into().unwrap()) << self.count;
            let n = (63 - self.count) / 8;
            self.pos += n as usize;
            self.count += n * 8;
        } else {
            while self.count <= 56 {
                self.buf |= u64::from(self.data.get(self.pos).copied().unwrap_or(0)) << self.count;
                self.pos += 1;
                self.count += 8;
            }
        }
    }

    /// Up to 32 bits.
    #[inline(always)]
    pub(crate) fn read(&mut self, n: u32) -> u32 {
        debug_assert!(n <= 32);
        self.refill();
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.count -= n;
        v
    }

    /// The next `n` (up to 32) bits without consuming them. Call
    /// [`BitReader::refill`] first.
    #[inline(always)]
    pub(crate) fn peek(&self, n: u32) -> u32 {
        (self.buf & ((1u64 << n) - 1)) as u32
    }

    /// Drop `n` bits that were peeked (at most what the last refill gave).
    #[inline(always)]
    pub(crate) fn consume(&mut self, n: u32) {
        self.buf >>= n;
        self.count -= n;
    }

    pub(crate) fn bit(&mut self) -> bool {
        self.read(1) == 1
    }

    /// Bits consumed so far.
    pub(crate) fn position(&self) -> usize {
        self.pos * 8 - self.count as usize
    }

    /// Bits still unread in the input (0 if overrun).
    pub(crate) fn remaining_bits(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.position())
    }

    /// Whole or partial bytes still unread in the input (0 if overrun).
    pub(crate) fn remaining_bytes(&self) -> usize {
        self.remaining_bits().div_ceil(8)
    }

    /// More bits were read than the data has.
    pub(crate) fn overrun(&self) -> bool {
        self.position() > self.data.len() * 8
    }

    /// An error if more bits were read than there are.
    pub(crate) fn check(&self) -> Result<()> {
        if self.overrun() { Err(ImageError::Truncated) } else { Ok(()) }
    }

    pub(crate) fn zero_pad_to_byte(&mut self) {
        let skip = (8 - self.position() % 8) % 8;
        self.read(skip as u32);
    }

    /// Skip `n` bits (any number).
    pub(crate) fn skip(&mut self, mut n: u64) {
        while n > 0 {
            let k = n.min(32) as u32;
            self.read(k);
            n -= u64::from(k);
            if self.overrun() {
                return;
            }
        }
    }

    pub(crate) fn u32(&mut self, d: [D; 4]) -> u32 {
        match d[self.read(2) as usize] {
            Val(v) => v,
            Bits(n) => self.read(n),
            BitsOffset(n, off) => self.read(n).wrapping_add(off),
        }
    }

    pub(crate) fn u64(&mut self) -> u64 {
        match self.read(2) {
            0 => 0,
            1 => 1 + u64::from(self.read(4)),
            2 => 17 + u64::from(self.read(8)),
            _ => {
                let mut value = u64::from(self.read(12));
                let mut shift = 12;
                while self.bit() {
                    if shift == 60 {
                        value |= u64::from(self.read(4)) << shift;
                        break;
                    }
                    value |= u64::from(self.read(8)) << shift;
                    shift += 8;
                }
                value
            }
        }
    }

    /// A binary16 float. Infinities and NaN are invalid.
    pub(crate) fn f16(&mut self) -> Result<f32> {
        let bits = self.read(16);
        let sign = if bits >> 15 == 1 { -1.0 } else { 1.0 };
        let exp = (bits >> 10) & 31;
        let mant = bits & 1023;
        if exp == 31 {
            return Err(ImageError::Invalid("JPEG XL: F16 is not finite"));
        }
        let v = if exp == 0 {
            mant as f32 / (1u32 << 24) as f32
        } else {
            (1.0 + mant as f32 / 1024.0) * f32::powi(2.0, exp as i32 - 15)
        };
        Ok(sign * v)
    }

    /// `Enum`: a `U32` that must be below 64.
    pub(crate) fn enumeration(&mut self) -> Result<u32> {
        let v = self.u32([Val(0), Val(1), BitsOffset(4, 2), BitsOffset(6, 18)]);
        if v >= 64 { Err(ImageError::Invalid("JPEG XL: enum out of range")) } else { Ok(v) }
    }

    /// The `extensions` field that ends many bundles: a mask, then the
    /// length of each extension, whose bits are skipped.
    pub(crate) fn extensions(&mut self) -> Result<()> {
        let mask = self.u64();
        let mut total = 0u64;
        for i in 0..64 {
            if mask >> i & 1 == 1 {
                total = total.saturating_add(self.u64());
            }
        }
        if total > (self.data.len() as u64) * 8 {
            return Err(ImageError::Truncated);
        }
        self.skip(total);
        self.check()
    }
}

/// `UnpackSigned`: 0, -1, 1, -2, 2, ... from 0, 1, 2, 3, 4, ...
#[inline(always)]
pub(crate) fn unpack_signed(v: u32) -> i32 {
    ((v >> 1) as i32) ^ -((v & 1) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed() {
        assert_eq!((0..6).map(unpack_signed).collect::<Vec<_>>(), [0, -1, 1, -2, 2, -3]);
        assert_eq!(unpack_signed(u32::MAX), i32::MIN);
    }

    #[test]
    fn fields() {
        let data = [0b1011_0110u8, 0xff, 0x00, 0x3c];
        let mut br = BitReader::new(&data);
        assert_eq!(br.read(3), 0b110);
        assert_eq!(br.read(5), 0b10110);
        assert_eq!(br.read(8), 0xff);
        assert!(!br.overrun());
        br.read(32);
        assert!(br.overrun());
        let half = [0x00u8, 0x3c];
        assert_eq!(BitReader::new(&half).f16().unwrap(), 1.0);
    }
}
