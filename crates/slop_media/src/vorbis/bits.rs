//! Vorbis bit unpacking (Vorbis I specification, section 2.1).
//!
//! Vorbis packs values least significant bit first: the first bit read from
//! a packet is bit 0 of its first byte, and an n-bit integer is assembled
//! from its low bit upwards. Reading beyond the end of a packet is the
//! "end-of-packet" condition (section 2.1.4), which the decoder handles in
//! context-specific ways, so it is reported as [`VorbisError::EndOfPacket`].

use super::VorbisError;

/// Reads bit fields from one packet.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    /// Position in bits from the start of `data`.
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    /// Bits not yet read.
    pub(crate) fn bits_left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    /// Read an unsigned integer of `n` bits (0 to 32).
    ///
    /// On end-of-packet the reader is left at the end, so every later read
    /// fails too, as section 2.1.4 requires.
    pub(crate) fn read(&mut self, n: u32) -> Result<u32, VorbisError> {
        debug_assert!(n <= 32);
        if n == 0 {
            return Ok(0);
        }
        if n as usize > self.bits_left() {
            self.pos = self.data.len() * 8;
            return Err(VorbisError::EndOfPacket);
        }
        let v = self.peek(n);
        self.pos += n as usize;
        Ok(v)
    }

    /// Read a single bit as a flag.
    pub(crate) fn read_flag(&mut self) -> Result<bool, VorbisError> {
        Ok(self.read(1)? == 1)
    }

    /// The next `n` bits (0 to 32) without consuming them; bits past the end
    /// of the packet read as zero.
    pub(crate) fn peek(&self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let byte = self.pos / 8;
        let shift = self.pos % 8;
        // Up to 7 + 32 bits are needed: five bytes.
        let mut acc: u64 = 0;
        for i in 0..5 {
            if let Some(&b) = self.data.get(byte + i) {
                acc |= (b as u64) << (8 * i);
            }
        }
        ((acc >> shift) & ((1u64 << n) - 1)) as u32
    }

    /// Skip `n` bits that were already examined with [`BitReader::peek`].
    pub(crate) fn consume(&mut self, n: u32) -> Result<(), VorbisError> {
        if n as usize > self.bits_left() {
            self.pos = self.data.len() * 8;
            return Err(VorbisError::EndOfPacket);
        }
        self.pos += n as usize;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_example() {
        // Section 2.1.6: the 4-bit value 12 (1100b), then 3-bit -1 (111b),
        // then 7-bit 17 (0010001b), then 13-bit 6969 (1101100111001b) pack
        // into the bytes below.
        let data = [0b1111_1100, 0b0100_1000, 0b1100_1110, 0b0000_0110];
        let mut r = BitReader::new(&data);
        assert_eq!(r.read(4).unwrap(), 12);
        assert_eq!(r.read(3).unwrap(), 7);
        assert_eq!(r.read(7).unwrap(), 17);
        assert_eq!(r.read(13).unwrap(), 6969);
        assert_eq!(r.bits_left(), 5);
        assert_eq!(r.read(6), Err(VorbisError::EndOfPacket));
        assert_eq!(r.read(1), Err(VorbisError::EndOfPacket));
    }

    #[test]
    fn wide_reads() {
        let data = [0xff, 0x00, 0xaa, 0x55, 0x12, 0x34];
        let mut r = BitReader::new(&data);
        assert_eq!(r.read(3).unwrap(), 7);
        // Bits 3..35 of the little-endian value 0x34_12_55_aa_00_ff.
        assert_eq!(r.read(32).unwrap(), 0x4ab5_401f);
        // Bits 35..48: 0x3412 >> 3, with zeros past the end.
        assert_eq!(r.peek(13), 0x0682);
    }
}
