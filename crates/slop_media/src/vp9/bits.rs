//! Bit-level readers: the plain MSB-first reader used for the uncompressed
//! header, and the boolean (arithmetic) decoder used for everything else
//! (VP9 specification sections 4 and 9.2).

use super::Error;

/// Reads fixed-width unsigned fields most significant bit first, as used by
/// the uncompressed header (`f(n)` in the specification).
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    /// Position in bits from the start of `data`.
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    /// Reads one bit (`f(1)`).
    pub(crate) fn bit(&mut self) -> Result<bool, Error> {
        let byte = *self.data.get(self.pos >> 3).ok_or(Error::Truncated)?;
        let bit = (byte >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Ok(bit == 1)
    }

    /// Reads an `n`-bit unsigned value (`f(n)`), `n <= 32`.
    pub(crate) fn f(&mut self, n: u32) -> Result<u32, Error> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.bit()?);
        }
        Ok(v)
    }

    /// Reads an `n`-bit magnitude followed by a sign bit (`su(n)`).
    pub(crate) fn su(&mut self, n: u32) -> Result<i32, Error> {
        let value = self.f(n)? as i32;
        Ok(if self.bit()? { -value } else { value })
    }

    /// Skips to the next byte boundary (`trailing_bits`) and returns the
    /// number of whole bytes consumed so far.
    pub(crate) fn byte_align(&mut self) -> usize {
        self.pos = (self.pos + 7) & !7;
        self.pos >> 3
    }
}

/// The boolean decoder of section 9.2.
///
/// This is the same arithmetic decoder as the specification's `read_bool`,
/// written with a 64-bit window instead of refilling one bit at a time: the
/// top 8 bits of `value` play the role of the specification's `BoolValue`.
/// Bytes past the end of the buffer read as zero, which is what the
/// specification's padding rule produces for a well-formed stream.
pub(crate) struct BoolDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    /// Undecoded bits, left aligned at bit 63.
    value: u64,
    /// Number of meaningful bits in `value` (zero bits past the end of the
    /// data count as meaningful).
    bits: i32,
    /// Current range, always in 128..=255 between calls.
    range: u32,
    /// How many zero bytes were invented past the end of `data`.
    padding_bytes: usize,
}

impl<'a> BoolDecoder<'a> {
    /// `init_bool(sz)`: starts decoding `data` and checks the marker bit.
    pub(crate) fn new(data: &'a [u8]) -> Result<Self, Error> {
        if data.is_empty() {
            return Err(Error::Invalid("empty arithmetic-coded partition"));
        }
        let mut d = BoolDecoder { data, pos: 0, value: 0, bits: 0, range: 255, padding_bytes: 0 };
        d.fill();
        if d.read_bool(128) {
            return Err(Error::Invalid("arithmetic decoder marker bit set"));
        }
        Ok(d)
    }

    fn fill(&mut self) {
        while self.bits <= 56 {
            if let Some(&b) = self.data.get(self.pos) {
                self.value |= u64::from(b) << (56 - self.bits);
                self.pos += 1;
            } else {
                self.padding_bytes += 1;
            }
            self.bits += 8;
        }
    }

    /// `read_bool(p)`: decodes one bool whose probability of being 0 is
    /// `p / 256`.
    #[inline]
    pub(crate) fn read_bool(&mut self, p: u8) -> bool {
        if self.bits < 16 {
            self.fill();
        }
        let split = 1 + (((self.range - 1) * u32::from(p)) >> 8);
        let big_split = u64::from(split) << 56;
        let bit = if self.value >= big_split {
            self.range -= split;
            self.value -= big_split;
            true
        } else {
            self.range = split;
            false
        };
        // Renormalise so that range is back in 128..=255.
        let shift = self.range.leading_zeros() - 24;
        self.range <<= shift;
        self.value <<= shift;
        self.bits -= shift as i32;
        bit
    }

    /// `L(n)`: an `n`-bit literal coded with probability 128 per bit.
    pub(crate) fn read_literal(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.read_bool(128));
        }
        v
    }

    /// Decodes a symbol with a libvpx-style tree (section 9.3, `T` elements). Leaves
    /// are stored as `-symbol`, inner nodes as the index of their left child;
    /// node `i` uses probability `probs[i >> 1]`.
    pub(crate) fn read_tree(&mut self, tree: &[i8], probs: &[u8]) -> u8 {
        let mut i = 0usize;
        loop {
            let p = probs.get(i >> 1).copied().unwrap_or(128);
            let next = tree[i + usize::from(self.read_bool(p))];
            if next <= 0 {
                return (-next) as u8;
            }
            i = next as usize;
        }
    }

    /// True when decoding has run clearly past the end of the data, which
    /// only happens for a corrupt or truncated partition. A few bytes of
    /// look-ahead are always allowed because of the 64-bit window.
    pub(crate) fn overran(&self) -> bool {
        let consumed_bits = (self.pos + self.padding_bytes) * 8 - self.bits.max(0) as usize;
        consumed_bits > self.data.len() * 8 + 64
    }
}

#[cfg(test)]
pub(crate) mod test_writer {
    //! Encoders used only by tests to build bitstreams in code.

    /// MSB-first bit writer, the inverse of [`super::BitReader`].
    #[derive(Default)]
    pub(crate) struct BitWriter {
        pub(crate) bytes: Vec<u8>,
        nbits: usize,
    }

    impl BitWriter {
        pub(crate) fn put(&mut self, value: u32, n: u32) {
            for i in (0..n).rev() {
                if self.nbits.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                if (value >> i) & 1 == 1 {
                    let last = self.bytes.len() - 1;
                    self.bytes[last] |= 0x80 >> (self.nbits % 8);
                }
                self.nbits += 1;
            }
        }
        pub(crate) fn put_bool(&mut self, b: bool) {
            self.put(u32::from(b), 1);
        }
    }

    /// Boolean encoder (the inverse of [`super::BoolDecoder`]), following
    /// the carry-propagating design of the reference encoder.
    pub(crate) struct BoolEncoder {
        pub(crate) bytes: Vec<u8>,
        low: u64,
        range: u32,
        count: i32,
    }

    impl BoolEncoder {
        pub(crate) fn new() -> Self {
            let mut e = BoolEncoder { bytes: Vec::new(), low: 0, range: 255, count: -24 };
            e.write_bool(false, 128); // marker bit
            e
        }

        pub(crate) fn write_bool(&mut self, bit: bool, p: u8) {
            let split = 1 + (((self.range - 1) * u32::from(p)) >> 8);
            let mut range = split;
            if bit {
                self.low += u64::from(split);
                range = self.range - split;
            }
            let mut shift = range.leading_zeros() as i32 - 24;
            range <<= shift;
            self.count += shift;
            if self.count >= 0 {
                let offset = shift - self.count;
                if (self.low << (offset - 1)) & 0x8000_0000 != 0 {
                    // Propagate the carry into bytes already written.
                    let mut x = self.bytes.len();
                    while x > 0 && self.bytes[x - 1] == 0xff {
                        self.bytes[x - 1] = 0;
                        x -= 1;
                    }
                    if x > 0 {
                        self.bytes[x - 1] += 1;
                    }
                }
                self.bytes.push(((self.low >> (24 - offset)) & 0xff) as u8);
                self.low = (self.low << offset) & 0xff_ffff;
                shift = self.count;
                self.count -= 8;
            }
            self.low = (self.low << shift) & 0xffff_ffff;
            self.range = range;
        }

        pub(crate) fn write_literal(&mut self, v: u32, n: u32) {
            for i in (0..n).rev() {
                self.write_bool((v >> i) & 1 == 1, 128);
            }
        }

        /// Writes `symbol` with the same tree layout as
        /// [`super::BoolDecoder::read_tree`].
        pub(crate) fn write_tree(&mut self, tree: &[i8], probs: &[u8], symbol: u8) {
            // Find the path from the root to the leaf by searching the tree.
            fn path(tree: &[i8], node: usize, symbol: u8, out: &mut Vec<(usize, bool)>) -> bool {
                for b in 0..2 {
                    let next = tree[node + b];
                    out.push((node, b == 1));
                    if next <= 0 {
                        if (-next) as u8 == symbol {
                            return true;
                        }
                    } else if path(tree, next as usize, symbol, out) {
                        return true;
                    }
                    out.pop();
                }
                false
            }
            let mut steps = Vec::new();
            assert!(path(tree, 0, symbol, &mut steps), "symbol not in tree");
            for (node, bit) in steps {
                self.write_bool(bit, probs[node >> 1]);
            }
        }

        pub(crate) fn finish(mut self) -> Vec<u8> {
            for _ in 0..32 {
                self.write_bool(false, 128);
            }
            self.bytes
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_writer::{BitWriter, BoolEncoder};
    use super::*;

    #[test]
    fn bit_reader_reads_fields_and_signed_values() {
        let mut w = BitWriter::default();
        w.put(2, 2);
        w.put(0x1234, 16);
        w.put(5, 4);
        w.put_bool(true); // sign
        let mut r = BitReader::new(&w.bytes);
        assert_eq!(r.f(2).unwrap(), 2);
        assert_eq!(r.f(16).unwrap(), 0x1234);
        assert_eq!(r.su(4).unwrap(), -5);
        assert_eq!(r.byte_align(), 3);
        assert_eq!(r.bit(), Err(Error::Truncated));
    }

    #[test]
    fn bool_coder_round_trips_mixed_probabilities() {
        // A deterministic pseudo-random sequence of (bit, probability).
        let mut seed = 0x1234_5678u32;
        let mut symbols = Vec::new();
        for _ in 0..5000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let p = ((seed >> 8) % 255 + 1) as u8;
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            // Make the bit follow the probability roughly, like real data.
            let bit = ((seed >> 16) & 0xff) as u8 >= p;
            symbols.push((bit, p));
        }
        let mut e = BoolEncoder::new();
        for &(b, p) in &symbols {
            e.write_bool(b, p);
        }
        e.write_literal(0x2a5, 10);
        let bytes = e.finish();
        let mut d = BoolDecoder::new(&bytes).unwrap();
        for (i, &(b, p)) in symbols.iter().enumerate() {
            assert_eq!(d.read_bool(p), b, "symbol {i}");
        }
        assert_eq!(d.read_literal(10), 0x2a5);
        assert!(!d.overran());
    }

    #[test]
    fn bool_decoder_rejects_marker_and_empty_input() {
        assert!(BoolDecoder::new(&[]).is_err());
        // 0xff as first byte means the marker bit decodes as 1.
        assert!(BoolDecoder::new(&[0xff, 0xff]).is_err());
    }

    #[test]
    fn tree_coding_round_trips() {
        // The intra mode tree from the decoder.
        let tree = super::super::tables::INTRA_MODE_TREE;
        let probs = [100u8, 50, 200, 30, 90, 160, 120, 10, 240];
        let mut e = BoolEncoder::new();
        for m in 0..10 {
            e.write_tree(&tree, &probs, m);
        }
        let bytes = e.finish();
        let mut d = BoolDecoder::new(&bytes).unwrap();
        for m in 0..10 {
            assert_eq!(d.read_tree(&tree, &probs), m);
        }
    }
}
