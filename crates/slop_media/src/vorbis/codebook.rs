//! Vorbis codebooks (Vorbis I specification, section 3).
//!
//! A codebook has two parts:
//!
//! * a Huffman code over its entries, given only as a list of codeword
//!   lengths; the codewords themselves follow from a fixed assignment rule
//!   (section 3.2.1, "Huffman decision tree representation");
//! * optionally a vector quantisation (VQ) table that turns an entry number
//!   into a vector of `dimensions` floats (section 3.2.1, "VQ lookup table
//!   vector representation"), used by residue and floor 0.
//!
//! Floor 1 and residue classification use the entry number alone ("scalar
//! context"); residue and floor 0 vectors use the VQ table ("VQ context").

use super::VorbisError;
use super::bits::BitReader;

/// `ilog(x)`: the position of the highest set bit counting from one, i.e.
/// the number of bits needed to store `x`; zero for zero and negative values
/// (section 9.2.1).
pub(crate) fn ilog(x: i64) -> u32 {
    if x <= 0 {
        0
    } else {
        64 - (x as u64).leading_zeros()
    }
}

/// Decode the codebook float format (section 9.2.2): a 21-bit mantissa, a
/// 10-bit exponent biased by 788, and a sign bit.
pub(crate) fn float32_unpack(x: u32) -> f32 {
    let mantissa = (x & 0x1f_ffff) as f64;
    let sign = x & 0x8000_0000 != 0;
    let exponent = ((x & 0x7fe0_0000) >> 21) as i32;
    let m = if sign { -mantissa } else { mantissa };
    (m * 2f64.powi(exponent - 788)) as f32
}

/// `lookup1_values(entries, dimensions)`: the largest integer `r` with
/// `r^dimensions <= entries` (section 9.2.3). Lookup type 1 tables hold `r`
/// values per dimension and build every vector from them.
pub(crate) fn lookup1_values(entries: u32, dimensions: u32) -> u32 {
    if dimensions == 0 {
        return 0;
    }
    // A floating guess, then exact integer correction in both directions.
    let mut r = (entries as f64).powf(1.0 / dimensions as f64).floor() as u64;
    while pow_at_most(r + 1, dimensions, entries as u64) {
        r += 1;
    }
    while r > 0 && !pow_at_most(r, dimensions, entries as u64) {
        r -= 1;
    }
    r as u32
}

/// True when `base^exp <= limit`, without overflowing.
fn pow_at_most(base: u64, exp: u32, limit: u64) -> bool {
    let mut acc: u64 = 1;
    for _ in 0..exp {
        acc = match acc.checked_mul(base) {
            Some(v) if v <= limit => v,
            _ => return base <= 1 && acc <= limit,
        };
    }
    acc <= limit
}

/// Assign Huffman codewords from codeword lengths (section 3.2.1).
///
/// Entries are taken in order; each gets the lowest-valued codeword of its
/// length that is still free and is not a prefix of (or prefixed by) an
/// earlier codeword. Length 0 marks an unused entry. Codewords are returned
/// as integers whose most significant bit (bit `length - 1`) is the first
/// bit read from the stream.
///
/// The implementation keeps, for each length, the next free codeword
/// ("marker") and updates the markers of shorter and longer lengths as each
/// branch fills up: the same bookkeeping as the reference decoder. A length
/// list that over-fills the tree is an error, as is one that leaves it
/// incomplete, except for the special case of a single used entry.
pub(crate) fn assign_codewords(lengths: &[u8]) -> Result<Vec<u32>, VorbisError> {
    let mut marker = [0u64; 33];
    let mut codes = vec![0u32; lengths.len()];
    let used = lengths.iter().filter(|&&l| l > 0).count();
    for (i, &len) in lengths.iter().enumerate() {
        let len = len as usize;
        if len == 0 {
            continue;
        }
        if len > 32 {
            return Err(VorbisError::BadHeader("codeword longer than 32 bits"));
        }
        let mut entry = marker[len];
        if entry >> len != 0 {
            return Err(VorbisError::BadHeader("overspecified Huffman tree"));
        }
        codes[i] = entry as u32;
        // The branch just taken is full: move this length's marker on, and
        // shorter lengths' markers too while they pointed at the same node.
        for j in (1..=len).rev() {
            if marker[j] & 1 == 1 {
                if j == 1 {
                    marker[1] += 1;
                } else {
                    marker[j] = marker[j - 1] << 1;
                }
                break;
            }
            marker[j] += 1;
        }
        // Longer markers that hung below the taken node now hang below the
        // new free node.
        for j in len + 1..33 {
            if marker[j] >> 1 == entry {
                entry = marker[j];
                marker[j] = marker[j - 1] << 1;
            } else {
                break;
            }
        }
    }
    if used != 1 {
        for (j, &m) in marker.iter().enumerate().skip(1) {
            if m & (u64::MAX >> (64 - j)) != 0 {
                return Err(VorbisError::BadHeader("underspecified Huffman tree"));
            }
        }
    }
    Ok(codes)
}

/// Reverse the low `len` bits of `code`.
fn reverse_bits(code: u32, len: u32) -> u32 {
    if len == 0 {
        0
    } else {
        code.reverse_bits() >> (32 - len)
    }
}

/// Width of the direct lookup table used to decode short codewords in one
/// step.
const FAST_BITS: u32 = 10;

/// Upper bound on the number of floats the VQ tables of one setup header may
/// expand to, all codebooks together. Real encoders stay far below this; the
/// limit keeps a hostile header from demanding gigabytes, which it could do
/// with one cap per book since a setup holds up to 256 books.
const MAX_VQ_FLOATS: usize = 1 << 22;

/// Upper bound on the codebook entries of one setup header, all books
/// together. The "ordered" length encoding declares millions of entries in a
/// few bytes, and each entry costs about 30 bytes while the book is built;
/// real setups use a few thousand entries.
const MAX_SETUP_ENTRIES: usize = 1 << 20;

/// What is left of one setup header's allowance of codebook entries and VQ
/// floats, shared by all its codebooks.
pub(crate) struct SetupBudget {
    entries: usize,
    vq_floats: usize,
}

impl SetupBudget {
    pub(crate) fn new() -> SetupBudget {
        SetupBudget {
            entries: MAX_SETUP_ENTRIES,
            vq_floats: MAX_VQ_FLOATS,
        }
    }

    /// Take `n` from `left`, or fail without taking anything.
    fn take(left: &mut usize, n: usize, what: &'static str) -> Result<(), VorbisError> {
        *left = left.checked_sub(n).ok_or(VorbisError::BadHeader(what))?;
        Ok(())
    }
}

/// A decoded codebook, ready for use.
pub(crate) struct Codebook {
    /// Number of scalars in each VQ vector.
    pub(crate) dimensions: usize,
    /// Direct table indexed by the next `fast_bits` stream bits:
    /// `(entry << 8) | length`, or 0 when no codeword that short matches.
    fast: Vec<u32>,
    fast_bits: u32,
    /// Every codeword as `(length, codeword, entry)`, sorted, for codewords
    /// longer than `fast_bits`.
    slow: Vec<(u8, u32, u32)>,
    max_len: u8,
    /// Set when exactly one entry is used: it is decoded by consuming its
    /// length in bits whatever their value.
    single: Option<(u32, u8)>,
    /// The VQ vectors, `entries * dimensions` floats, if the book has a
    /// lookup table.
    values: Option<Vec<f32>>,
}

impl Codebook {
    /// Read a codebook from the setup header (section 3.2.1).
    ///
    /// `budget` is shared by every codebook of the setup header and bounds
    /// their total entries and VQ floats.
    pub(crate) fn read(r: &mut BitReader, budget: &mut SetupBudget) -> Result<Codebook, VorbisError> {
        if r.read(24)? != 0x56_4342 {
            return Err(VorbisError::BadHeader("codebook sync pattern missing"));
        }
        let dimensions = r.read(16)? as usize;
        let entries = r.read(24)? as usize;
        let ordered = r.read_flag()?;
        SetupBudget::take(&mut budget.entries, entries, "too many codebook entries")?;
        let mut lengths = Vec::new();
        if !ordered {
            // Every entry costs at least one bit (the sparse flag) here.
            if entries > r.bits_left() {
                return Err(VorbisError::EndOfPacket);
            }
            let sparse = r.read_flag()?;
            for _ in 0..entries {
                let used = if sparse { r.read_flag()? } else { true };
                lengths.push(if used { r.read(5)? as u8 + 1 } else { 0 });
            }
        } else {
            let mut current_length = r.read(5)? + 1;
            while lengths.len() < entries {
                if current_length > 32 {
                    return Err(VorbisError::BadHeader("ordered codebook length overflow"));
                }
                let number = r.read(ilog((entries - lengths.len()) as i64))? as usize;
                if lengths.len() + number > entries {
                    return Err(VorbisError::BadHeader("ordered codebook entry overflow"));
                }
                lengths.extend(std::iter::repeat_n(current_length as u8, number));
                current_length += 1;
            }
        }

        let lookup_type = r.read(4)?;
        let values = match lookup_type {
            0 => None,
            1 | 2 => {
                let minimum = float32_unpack(r.read(32)?);
                let delta = float32_unpack(r.read(32)?);
                let value_bits = r.read(4)? + 1;
                let sequence_p = r.read_flag()?;
                if dimensions == 0 {
                    return Err(VorbisError::BadHeader("VQ codebook with zero dimensions"));
                }
                let lookup_values = if lookup_type == 1 {
                    lookup1_values(entries as u32, dimensions as u32) as usize
                } else {
                    entries
                        .checked_mul(dimensions)
                        .ok_or(VorbisError::BadHeader("VQ table too large"))?
                };
                let total = entries
                    .checked_mul(dimensions)
                    .filter(|&t| t <= MAX_VQ_FLOATS && lookup_values <= MAX_VQ_FLOATS)
                    .ok_or(VorbisError::BadHeader("VQ table too large"))?;
                SetupBudget::take(&mut budget.vq_floats, total, "VQ tables too large")?;
                let mut multiplicands = Vec::new();
                for _ in 0..lookup_values {
                    multiplicands.push(r.read(value_bits)?);
                }
                Some(build_vq(
                    lookup_type,
                    entries,
                    dimensions,
                    &multiplicands,
                    minimum,
                    delta,
                    sequence_p,
                    total,
                ))
            }
            _ => return Err(VorbisError::BadHeader("reserved codebook lookup type")),
        };
        Codebook::from_lengths(&lengths, dimensions, values)
    }

    /// Build a codebook from codeword lengths and an optional VQ table.
    pub(crate) fn from_lengths(
        lengths: &[u8],
        dimensions: usize,
        values: Option<Vec<f32>>,
    ) -> Result<Codebook, VorbisError> {
        let codes = assign_codewords(lengths)?;
        let used: Vec<usize> = (0..lengths.len()).filter(|&i| lengths[i] > 0).collect();
        let max_len = lengths.iter().copied().max().unwrap_or(0);
        let single = if used.len() == 1 {
            Some((used[0] as u32, lengths[used[0]]))
        } else {
            None
        };
        let fast_bits = FAST_BITS.min(max_len as u32);
        let mut fast = vec![0u32; 1 << fast_bits];
        let mut slow = Vec::new();
        for &e in &used {
            let len = lengths[e] as u32;
            if len <= fast_bits {
                // Stream order is the codeword's most significant bit first,
                // and the reader returns the first stream bit as bit 0.
                let base = reverse_bits(codes[e], len);
                for fill in 0..(1u32 << (fast_bits - len)) {
                    fast[(base | (fill << len)) as usize] = ((e as u32) << 8) | len;
                }
            } else {
                slow.push((len as u8, codes[e], e as u32));
            }
        }
        slow.sort_unstable();
        Ok(Codebook {
            dimensions,
            fast,
            fast_bits,
            slow,
            max_len,
            single,
            values,
        })
    }

    /// Read one entry number (scalar context, section 3.3).
    pub(crate) fn decode_scalar(&self, r: &mut BitReader) -> Result<u32, VorbisError> {
        if let Some((entry, len)) = self.single {
            r.read(len as u32)?;
            return Ok(entry);
        }
        if self.fast_bits > 0 {
            let t = self.fast[r.peek(self.fast_bits) as usize];
            if t != 0 {
                r.consume(t & 0xff)?;
                return Ok(t >> 8);
            }
        }
        if self.slow.is_empty() {
            // Nothing longer exists: either the packet ended inside a short
            // codeword (the peek padded with zeros) or the bits match no code.
            if r.bits_left() < self.max_len as usize {
                return Err(VorbisError::EndOfPacket);
            }
            return Err(VorbisError::InvalidCodeword);
        }
        let mut code = 0u32;
        for len in 1..=self.max_len {
            code = (code << 1) | r.read(1)?;
            if (len as u32) <= self.fast_bits {
                continue;
            }
            if let Ok(i) = self
                .slow
                .binary_search_by(|&(l, c, _)| (l, c).cmp(&(len, code)))
            {
                return Ok(self.slow[i].2);
            }
        }
        Err(VorbisError::InvalidCodeword)
    }

    /// Read one entry and return its VQ vector (VQ context, section 3.3).
    pub(crate) fn decode_vector(&self, r: &mut BitReader) -> Result<&[f32], VorbisError> {
        let values = self
            .values
            .as_ref()
            .ok_or(VorbisError::BadPacket("codebook without VQ table used as VQ"))?;
        let e = self.decode_scalar(r)? as usize;
        let d = self.dimensions;
        Ok(&values[e * d..e * d + d])
    }

    /// True when the book has a VQ table.
    pub(crate) fn has_values(&self) -> bool {
        self.values.is_some()
    }
}

/// Expand a VQ lookup table into one vector per entry (section 3.2.1,
/// "VQ lookup table vector representation").
#[allow(clippy::too_many_arguments)]
fn build_vq(
    lookup_type: u32,
    entries: usize,
    dimensions: usize,
    multiplicands: &[u32],
    minimum: f32,
    delta: f32,
    sequence_p: bool,
    total: usize,
) -> Vec<f32> {
    let mut out = Vec::with_capacity(total);
    let lookup_values = multiplicands.len();
    for entry in 0..entries {
        let mut last = 0.0f32;
        if lookup_type == 1 {
            // Type 1: the entry number, written in base `lookup_values`,
            // picks one multiplicand per dimension.
            let mut index_divisor = 1usize;
            for _ in 0..dimensions {
                let offset = if lookup_values == 0 {
                    0
                } else {
                    (entry / index_divisor) % lookup_values
                };
                let m = multiplicands.get(offset).copied().unwrap_or(0);
                let v = m as f32 * delta + minimum + last;
                out.push(v);
                if sequence_p {
                    last = v;
                }
                index_divisor = index_divisor.saturating_mul(lookup_values.max(1));
            }
        } else {
            // Type 2: each entry has its own run of multiplicands.
            for i in 0..dimensions {
                let m = multiplicands[entry * dimensions + i];
                let v = m as f32 * delta + minimum + last;
                out.push(v);
                if sequence_p {
                    last = v;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vorbis::test_encoder::BitWriter;

    #[test]
    fn ilog_examples() {
        // Section 9.2.1 examples.
        assert_eq!(ilog(0), 0);
        assert_eq!(ilog(1), 1);
        assert_eq!(ilog(2), 2);
        assert_eq!(ilog(3), 2);
        assert_eq!(ilog(4), 3);
        assert_eq!(ilog(7), 3);
        assert_eq!(ilog(-1111), 0);
        assert_eq!(ilog(255), 8);
        assert_eq!(ilog(256), 9);
        assert_eq!(ilog(u32::MAX as i64), 32);
    }

    #[test]
    fn float32_unpack_examples() {
        // mantissa * 2^(exponent - 788)
        assert_eq!(float32_unpack((788 << 21) | 1), 1.0);
        assert_eq!(float32_unpack(0x8000_0000 | (789 << 21) | 1), -2.0);
        assert_eq!(float32_unpack((767 << 21) | (1 << 20)), 0.5);
        assert_eq!(float32_unpack((782 << 21) | 3), 3.0 / 64.0);
        assert_eq!(float32_unpack(0), 0.0);
        assert_eq!(float32_unpack(0x8000_0000 | (788 << 21) | 0x1f_ffff), -2_097_151.0);
    }

    #[test]
    fn lookup1_values_examples() {
        assert_eq!(lookup1_values(256, 1), 256);
        assert_eq!(lookup1_values(256, 2), 16);
        assert_eq!(lookup1_values(255, 2), 15);
        assert_eq!(lookup1_values(8, 3), 2);
        assert_eq!(lookup1_values(7, 3), 1);
        assert_eq!(lookup1_values(81, 4), 3);
        assert_eq!(lookup1_values(80, 4), 2);
        assert_eq!(lookup1_values(1, 16), 1);
        assert_eq!(lookup1_values(0xff_ffff, 1), 0xff_ffff);
    }

    #[test]
    fn codewords_from_spec_example() {
        // Section 3.2.1 example: lengths 2 4 4 4 4 2 3 3.
        let codes = assign_codewords(&[2, 4, 4, 4, 4, 2, 3, 3]).unwrap();
        assert_eq!(
            codes,
            vec![0b00, 0b0100, 0b0101, 0b0110, 0b0111, 0b10, 0b110, 0b111]
        );
    }

    #[test]
    fn codewords_sparse_and_errors() {
        let codes = assign_codewords(&[1, 0, 2, 0, 2]).unwrap();
        assert_eq!(codes[0], 0b0);
        assert_eq!(codes[2], 0b10);
        assert_eq!(codes[4], 0b11);
        assert!(assign_codewords(&[1, 1, 1]).is_err(), "overspecified");
        assert!(assign_codewords(&[1, 2]).is_err(), "underspecified");
        assert!(assign_codewords(&[0, 3, 0]).is_ok(), "single entry");
        assert!(assign_codewords(&[]).is_ok());
    }

    #[test]
    fn decode_entries() {
        let lengths = [2u8, 4, 4, 4, 4, 2, 3, 3];
        let codes = assign_codewords(&lengths).unwrap();
        let book = Codebook::from_lengths(&lengths, 1, None).unwrap();
        let seq = [5usize, 0, 7, 1, 4, 6, 2, 3, 3, 0];
        let mut w = BitWriter::new();
        for &e in &seq {
            w.write_code(codes[e], lengths[e] as u32);
        }
        let bytes = w.into_bytes();
        let mut r = BitReader::new(&bytes);
        for &e in &seq {
            assert_eq!(r.decode_entry(&book), e as u32);
        }
    }

    #[test]
    fn decode_long_codewords() {
        // A skewed tree with codewords up to 14 bits, beyond the fast table.
        let mut lengths: Vec<u8> = (1..=13).collect();
        lengths.push(13);
        let codes = assign_codewords(&lengths).unwrap();
        let book = Codebook::from_lengths(&lengths, 1, None).unwrap();
        let mut w = BitWriter::new();
        for e in (0..lengths.len()).rev() {
            w.write_code(codes[e], lengths[e] as u32);
        }
        let bytes = w.into_bytes();
        let mut r = BitReader::new(&bytes);
        for e in (0..lengths.len()).rev() {
            assert_eq!(r.decode_entry(&book), e as u32);
        }
        // Past the end: end-of-packet, not a bogus entry.
        assert!(matches!(
            book.decode_scalar(&mut r),
            Err(VorbisError::EndOfPacket)
        ));
    }

    #[test]
    fn single_entry_book() {
        let book = Codebook::from_lengths(&[0, 0, 1], 1, None).unwrap();
        let mut r = BitReader::new(&[0b10]);
        assert_eq!(book.decode_scalar(&mut r).unwrap(), 2);
        assert_eq!(book.decode_scalar(&mut r).unwrap(), 2);
    }

    #[test]
    fn read_codebook_with_lookup1_sequence() {
        // An ordered codebook of 9 entries, 2 dimensions, lookup type 1
        // (3 values per dimension) with sequence_p set. The ordered length
        // list gives a complete tree: seven codewords of length 3 and two of
        // length 4 (7/8 + 2/16 = 1).
        let mut w = BitWriter::new();
        w.write(0x56_4342, 24);
        w.write(2, 16); // dimensions
        w.write(9, 24); // entries
        w.write(1, 1); // ordered
        w.write(2, 5); // first length 3
        w.write(7, ilog(9)); // seven entries of length 3
        w.write(2, ilog(2)); // two entries of length 4
        w.write(1, 4); // lookup type 1
        w.write((788 << 21) | 1, 32); // minimum 1.0
        w.write((787 << 21) | 1, 32); // delta 0.5
        w.write(1, 4); // value bits 2
        w.write(1, 1); // sequence_p
        for m in [0, 1, 3] {
            w.write(m, 2);
        }
        let bytes = w.into_bytes();
        let mut r = BitReader::new(&bytes);
        let book = Codebook::read(&mut r, &mut SetupBudget::new()).unwrap();
        assert_eq!(book.dimensions, 2);
        let v = book.values.as_ref().unwrap();
        // Multiplicand values m*0.5 + 1: [1.0, 1.5, 2.5].
        // Entry 5 = (5 % 3, 5 / 3) = (2, 1) -> 2.5, then 1.5 + 2.5 (sequence).
        assert_eq!(&v[10..12], &[2.5, 4.0]);
        // Entry 3 = (0, 1) -> 1.0, then 1.5 + 1.0.
        assert_eq!(&v[6..8], &[1.0, 2.5]);
    }

    #[test]
    fn read_codebook_sparse_lookup2() {
        let mut w = BitWriter::new();
        w.write(0x56_4342, 24);
        w.write(2, 16); // dimensions
        w.write(4, 24); // entries
        w.write(0, 1); // not ordered
        w.write(1, 1); // sparse
        for len in [Some(1u32), None, Some(2), Some(2)] {
            match len {
                Some(l) => {
                    w.write(1, 1);
                    w.write(l - 1, 5);
                }
                None => w.write(0, 1),
            }
        }
        w.write(2, 4); // lookup type 2
        w.write(0x8000_0000 | (788 << 21) | 2, 32); // minimum -2.0
        w.write((788 << 21) | 1, 32); // delta 1.0
        w.write(2, 4); // value bits 3
        w.write(0, 1); // no sequence
        for m in [0, 1, 2, 3, 4, 5, 6, 7] {
            w.write(m, 3);
        }
        let bytes = w.into_bytes();
        let mut r = BitReader::new(&bytes);
        let book = Codebook::read(&mut r, &mut SetupBudget::new()).unwrap();
        let v = book.values.as_ref().unwrap();
        assert_eq!(v, &[-2.0, -1.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0]);
        // Codewords: entry 0 '0', entry 2 '10', entry 3 '11'.
        let mut w = BitWriter::new();
        w.write_code(0b11, 2);
        w.write_code(0b0, 1);
        let bytes = w.into_bytes();
        let mut r = BitReader::new(&bytes);
        assert_eq!(book.decode_vector(&mut r).unwrap(), &[4.0, 5.0]);
        assert_eq!(book.decode_vector(&mut r).unwrap(), &[-2.0, -1.0]);
    }

    #[test]
    fn bad_codebooks() {
        let mut w = BitWriter::new();
        w.write(0x12_3456, 24);
        let bytes = w.into_bytes();
        assert!(Codebook::read(&mut BitReader::new(&bytes), &mut SetupBudget::new()).is_err());
        // Truncated right after the header fields.
        let mut w = BitWriter::new();
        w.write(0x56_4342, 24);
        w.write(1, 16);
        w.write(1000, 24);
        let bytes = w.into_bytes();
        assert!(Codebook::read(&mut BitReader::new(&bytes), &mut SetupBudget::new()).is_err());
    }

    #[test]
    fn ordered_codebook_entries_are_bounded() {
        // A few header bytes declaring 2^24 - 1 entries: one of length 23,
        // then 2^24 - 2 of length 24, a complete tree. Without a cap this
        // builds hundreds of megabytes of tables per book.
        let entries = (1u32 << 24) - 1;
        let mut w = BitWriter::new();
        w.write(0x56_4342, 24);
        w.write(1, 16); // dimensions
        w.write(entries, 24);
        w.write(1, 1); // ordered
        w.write(22, 5); // first length 23
        w.write(1, ilog(entries as i64));
        w.write(entries - 1, ilog(entries as i64 - 1));
        w.write(0, 4); // no lookup
        let bytes = w.into_bytes();
        assert!(matches!(
            Codebook::read(&mut BitReader::new(&bytes), &mut SetupBudget::new()),
            Err(VorbisError::BadHeader(_))
        ));
        // An unordered book cannot declare more entries than bits remain.
        let mut w = BitWriter::new();
        w.write(0x56_4342, 24);
        w.write(1, 16);
        w.write(1000, 24);
        w.write(0, 1); // not ordered
        let bytes = w.into_bytes();
        let mut budget = SetupBudget::new();
        assert!(Codebook::read(&mut BitReader::new(&bytes), &mut budget).is_err());
    }

    #[test]
    fn vq_floats_are_budgeted_across_the_setup() {
        // Lookup type 1 with 65536 entries of 64 dimensions needs a single
        // multiplicand in the stream but expands to 2^22 floats: one such book
        // fits the setup's allowance, a second does not.
        let book = || {
            let mut w = BitWriter::new();
            w.write(0x56_4342, 24);
            w.write(64, 16); // dimensions
            w.write(65536, 24); // entries
            w.write(1, 1); // ordered
            w.write(15, 5); // length 16
            w.write(65536, ilog(65536)); // all entries
            w.write(1, 4); // lookup type 1
            w.write((788 << 21) | 1, 32); // minimum 1.0
            w.write((788 << 21) | 1, 32); // delta 1.0
            w.write(0, 4); // value bits 1
            w.write(0, 1); // no sequence
            w.write(1, 1); // the one multiplicand
            w.into_bytes()
        };
        let bytes = book();
        let mut budget = SetupBudget::new();
        let first = Codebook::read(&mut BitReader::new(&bytes), &mut budget).unwrap();
        assert_eq!(first.values.as_ref().unwrap().len(), MAX_VQ_FLOATS);
        drop(first);
        assert!(matches!(
            Codebook::read(&mut BitReader::new(&bytes), &mut budget),
            Err(VorbisError::BadHeader(_))
        ));
    }

    impl BitReader<'_> {
        fn decode_entry(&mut self, book: &Codebook) -> u32 {
            book.decode_scalar(self).unwrap()
        }
    }
}
