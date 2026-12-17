//! The DEFLATE decoder (RFC 1951).

use crate::InflateError;

/// Bits resolved by the first table lookup. Longer codes go through a
/// second-level table.
pub(crate) const LIT_BITS: u32 = 10;
pub(crate) const DIST_BITS: u32 = 8;
pub(crate) const MAX_CODE_LEN: usize = 15;

/// Table entry: `value << 8 | flag | n`. For a symbol, `n` is the code
/// length and `value` the symbol. With `SUB` set, `value` is the offset of a
/// second-level table indexed by the next `n` bits. Zero means "no such code".
const SUB: u32 = 0x80;

/// RFC 1951 section 3.2.5: base match length and extra bits for symbols 257..=285.
pub(crate) const LEN_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
pub(crate) const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
pub(crate) const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
pub(crate) const DIST_EXTRA: [u8; 30] =
    [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
/// The order in which code length code lengths are stored (section 3.2.7).
pub(crate) const CLEN_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// LSB-first bit reader with a 64-bit buffer.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    nbits: u32,
}

impl Bits<'_> {
    /// Top the buffer up to at least 56 bits, or to the end of the input.
    #[inline(always)]
    fn refill(&mut self) {
        if let Some(chunk) = self.data.get(self.pos..self.pos + 8) {
            let word =
                u64::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7]]);
            self.buf |= word << self.nbits;
            self.pos += ((63 - self.nbits) >> 3) as usize;
            self.nbits |= 56;
        } else {
            while self.nbits <= 56 && self.pos < self.data.len() {
                self.buf |= u64::from(self.data[self.pos]) << self.nbits;
                self.pos += 1;
                self.nbits += 8;
            }
        }
    }

    #[inline(always)]
    fn consume(&mut self, n: u32) -> Result<(), InflateError> {
        if n > self.nbits {
            return Err(InflateError::Truncated);
        }
        self.buf >>= n;
        self.nbits -= n;
        Ok(())
    }

    /// Read `n` (at most 32) bits. The caller has refilled recently enough.
    #[inline(always)]
    fn take(&mut self, n: u32) -> Result<u32, InflateError> {
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.consume(n)?;
        Ok(v)
    }

    /// Refill, then read `n` bits.
    fn bits(&mut self, n: u32) -> Result<u32, InflateError> {
        self.refill();
        self.take(n)
    }

    /// Give whole unread bytes back to the input and drop the partial one.
    fn align(&mut self) {
        self.pos -= (self.nbits / 8) as usize;
        self.buf = 0;
        self.nbits = 0;
    }
}

/// A canonical Huffman code as a two-level lookup table.
pub(crate) struct Huffman {
    table: Vec<u32>,
    primary: u32,
}

impl Huffman {
    pub(crate) fn new(primary: u32) -> Self {
        Huffman { table: Vec::new(), primary }
    }

    /// Build the decoding table for the code with the given code lengths
    /// (RFC 1951 section 3.2.2). Incomplete codes are accepted (a distance
    /// code with one symbol is legal); over-subscribed ones are not.
    pub(crate) fn build(&mut self, lengths: &[u8]) -> Result<(), InflateError> {
        let primary = self.primary;
        let mut count = [0u32; MAX_CODE_LEN + 1];
        for &l in lengths {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let mut next = [0u32; MAX_CODE_LEN + 2];
        let mut code = 0u32;
        for len in 1..=MAX_CODE_LEN {
            code = (code + count[len - 1]) << 1;
            if code + count[len] > 1 << len {
                return Err(InflateError::InvalidCodeLengths);
            }
            next[len] = code;
        }

        self.table.clear();
        self.table.resize(1 << primary, 0);
        // First the long codes: find how many bits each second-level table needs.
        if (primary as usize) < MAX_CODE_LEN && count[primary as usize + 1..].iter().any(|&c| c != 0) {
            let mut codes = next;
            for &l in lengths {
                let l = u32::from(l);
                if l > primary {
                    let rev = reverse(codes[l as usize], l);
                    codes[l as usize] += 1;
                    let slot = &mut self.table[(rev & ((1 << primary) - 1)) as usize];
                    *slot = (*slot).max(l - primary);
                }
            }
            for i in 0..1usize << primary {
                let sub_bits = self.table[i];
                if sub_bits != 0 {
                    let offset = self.table.len() as u32;
                    self.table.resize(self.table.len() + (1 << sub_bits), 0);
                    self.table[i] = offset << 8 | SUB | sub_bits;
                }
            }
        }
        for (sym, &l) in lengths.iter().enumerate() {
            let l = u32::from(l);
            if l == 0 {
                continue;
            }
            let rev = reverse(next[l as usize], l);
            next[l as usize] += 1;
            let entry = (sym as u32) << 8 | l;
            if l <= primary {
                let mut i = rev as usize;
                while i < 1 << primary {
                    self.table[i] = entry;
                    i += 1 << l;
                }
            } else {
                let link = self.table[(rev & ((1 << primary) - 1)) as usize];
                let (offset, sub_bits) = ((link >> 8) as usize, link & 0x7f);
                let mut i = (rev >> primary) as usize;
                while i < 1 << sub_bits {
                    self.table[offset + i] = entry;
                    i += 1 << (l - primary);
                }
            }
        }
        Ok(())
    }

    /// Decode one symbol from bits already in the buffer. Returns
    /// `(symbol, code length)`; the caller consumes the bits.
    #[inline(always)]
    pub(crate) fn lookup(&self, buf: u64) -> (u32, u32) {
        let mut e = self.table[(buf & ((1 << self.primary) - 1)) as usize];
        if e & SUB != 0 {
            let idx = (buf >> self.primary) & ((1 << (e & 0x7f)) - 1);
            e = self.table[(e >> 8) as usize + idx as usize];
        }
        (e >> 8, e & 0x7f)
    }

    fn decode(&self, br: &mut Bits) -> Result<u32, InflateError> {
        let (sym, len) = self.lookup(br.buf);
        if len == 0 {
            // Either garbage or zero padding past the end of the input.
            return Err(if br.nbits < MAX_CODE_LEN as u32 {
                InflateError::Truncated
            } else {
                InflateError::InvalidSymbol
            });
        }
        br.consume(len)?;
        Ok(sym)
    }
}

fn reverse(code: u32, len: u32) -> u32 {
    code.reverse_bits() >> (32 - len)
}

/// Inflate `data`, appending to `out`, and return how many input bytes the
/// stream occupied. Matches may not reach back past where `out` stood on
/// entry. Fails with `TooLarge` once `out` would grow beyond `limit` bytes;
/// on any error `out` keeps what was decoded so far.
pub(crate) fn inflate_into(data: &[u8], out: &mut Vec<u8>, limit: usize) -> Result<usize, InflateError> {
    let base = out.len();
    let mut br = Bits { data, pos: 0, buf: 0, nbits: 0 };
    let mut lit = Huffman::new(LIT_BITS);
    let mut dist = Huffman::new(DIST_BITS);
    let mut fixed = false;
    loop {
        let header = br.bits(3)?;
        match header >> 1 {
            0 => stored(&mut br, out, limit)?,
            1 => {
                if !fixed {
                    // Section 3.2.6.
                    let mut lengths = [8u8; 288];
                    lengths[144..256].fill(9);
                    lengths[256..280].fill(7);
                    lit.build(&lengths)?;
                    dist.build(&[5u8; 30])?;
                    fixed = true;
                }
                compressed(&mut br, out, base, limit, &lit, &dist)?;
            }
            2 => {
                fixed = false;
                dynamic_tables(&mut br, &mut lit, &mut dist)?;
                compressed(&mut br, out, base, limit, &lit, &dist)?;
            }
            _ => return Err(InflateError::InvalidBlockType),
        }
        if header & 1 != 0 {
            br.align();
            return Ok(br.pos);
        }
    }
}

/// Section 3.2.4: a block of uncompressed bytes.
fn stored(br: &mut Bits, out: &mut Vec<u8>, limit: usize) -> Result<(), InflateError> {
    br.align();
    let head = br.data.get(br.pos..br.pos + 4).ok_or(InflateError::Truncated)?;
    let len = u16::from_le_bytes([head[0], head[1]]);
    if len != !u16::from_le_bytes([head[2], head[3]]) {
        return Err(InflateError::InvalidStoredLength);
    }
    br.pos += 4;
    let len = usize::from(len);
    let avail = &br.data[br.pos..];
    let room = limit.saturating_sub(out.len());
    let n = len.min(avail.len()).min(room);
    out.extend_from_slice(&avail[..n]);
    br.pos += n;
    if n < len {
        return Err(if room < len.min(avail.len()) { InflateError::TooLarge } else { InflateError::Truncated });
    }
    Ok(())
}

/// Section 3.2.7: read the two Huffman codes of a dynamic block.
fn dynamic_tables(br: &mut Bits, lit: &mut Huffman, dist: &mut Huffman) -> Result<(), InflateError> {
    br.refill();
    let hlit = br.take(5)? as usize + 257;
    let hdist = br.take(5)? as usize + 1;
    let hclen = br.take(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(InflateError::InvalidCodeLengths);
    }
    let mut clen_lengths = [0u8; 19];
    for &i in &CLEN_ORDER[..hclen] {
        clen_lengths[i] = br.bits(3)? as u8;
    }
    let mut clen = Huffman::new(7);
    clen.build(&clen_lengths)?;

    let mut lengths = [0u8; 286 + 30];
    let total = hlit + hdist;
    let mut i = 0;
    while i < total {
        br.refill();
        let sym = clen.decode(br)?;
        let (value, repeat) = match sym {
            0..=15 => (sym as u8, 1),
            16 => {
                if i == 0 {
                    return Err(InflateError::InvalidCodeLengths);
                }
                (lengths[i - 1], 3 + br.take(2)? as usize)
            }
            17 => (0, 3 + br.take(3)? as usize),
            _ => (0, 11 + br.take(7)? as usize),
        };
        if i + repeat > total {
            return Err(InflateError::InvalidCodeLengths);
        }
        lengths[i..i + repeat].fill(value);
        i += repeat;
    }
    if lengths[256] == 0 {
        // No end-of-block code: the block could never finish.
        return Err(InflateError::InvalidCodeLengths);
    }
    lit.build(&lengths[..hlit])?;
    dist.build(&lengths[hlit..total])
}

/// Section 3.2.3: decode literals and matches until the end-of-block symbol.
///
/// The output is written by index into zero-filled spare room past the
/// logical end (`pos`), which avoids a capacity check per byte and lets
/// matches use `copy_within`; `out` is cut back to `pos` on every exit.
fn compressed(
    br: &mut Bits,
    out: &mut Vec<u8>,
    base: usize,
    limit: usize,
    lit: &Huffman,
    dist: &Huffman,
) -> Result<(), InflateError> {
    let (pos, result) = compressed_into(br, out, out.len(), base, limit, lit, dist);
    out.truncate(pos);
    result
}

/// Room kept past `pos`: two literals and a maximal match fit with slack.
const MARGIN: usize = 2 * 258;

/// Grow the zero-filled area so that `MARGIN` bytes (or everything up to
/// `limit`) are writable past `pos`. Grows geometrically.
#[cold]
fn grow(out: &mut Vec<u8>, pos: usize, limit: usize) {
    let want = out.len().saturating_mul(2).max(pos + (64 << 10)).min(limit.max(out.len()));
    let want = want.max((pos + MARGIN).min(limit));
    if want > out.len() {
        out.resize(want, 0);
    }
}

fn compressed_into(
    br: &mut Bits,
    out: &mut Vec<u8>,
    mut pos: usize,
    base: usize,
    limit: usize,
    lit: &Huffman,
    dist: &Huffman,
) -> (usize, Result<(), InflateError>) {
    // `pos` stays a local (in a register) and goes back with the result.
    macro_rules! fail {
        ($e:expr) => {
            return (pos, Err($e))
        };
    }
    macro_rules! tri {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(e) => fail!(e),
            }
        };
    }
    loop {
        if pos + MARGIN > out.len() && out.len() < limit {
            grow(out, pos, limit);
        }
        // One refill gives 56 bits, enough for a whole literal/length +
        // distance pair (15 + 5 + 15 + 13 = 48), unless the input is ending,
        // in which case `consume` reports the truncation.
        br.refill();
        let (mut sym, len) = lit.lookup(br.buf);
        if len == 0 {
            fail!(if br.nbits < MAX_CODE_LEN as u32 {
                InflateError::Truncated
            } else {
                InflateError::InvalidSymbol
            });
        }
        tri!(br.consume(len));
        if sym < 256 {
            // Literals come in runs; decode a second one from the bits we
            // already have before going round the loop again.
            if pos >= limit {
                fail!(InflateError::TooLarge);
            }
            out[pos] = sym as u8;
            pos += 1;
            let (sym2, len2) = lit.lookup(br.buf);
            if len2 == 0 || len2 > br.nbits {
                continue;
            }
            tri!(br.consume(len2));
            sym = sym2;
            if sym < 256 {
                if pos >= limit {
                    fail!(InflateError::TooLarge);
                }
                out[pos] = sym as u8;
                pos += 1;
                continue;
            }
        }
        if sym == 256 {
            return (pos, Ok(()));
        }
        let li = (sym - 257) as usize;
        if li >= LEN_BASE.len() {
            fail!(InflateError::InvalidSymbol);
        }
        let length = usize::from(LEN_BASE[li]) + tri!(br.take(u32::from(LEN_EXTRA[li]))) as usize;

        if br.nbits < 28 {
            br.refill();
        }
        let di = tri!(dist.decode(br)) as usize;
        if di >= DIST_BASE.len() {
            fail!(InflateError::InvalidSymbol);
        }
        let distance = usize::from(DIST_BASE[di]) + tri!(br.take(u32::from(DIST_EXTRA[di]))) as usize;

        if distance > pos - base {
            fail!(InflateError::InvalidDistance);
        }
        // At the limit, keep the part of the match that fits.
        let room = limit.saturating_sub(pos);
        let over = length > room;
        let length = length.min(room);
        let src = pos - distance;
        if distance >= length {
            out.copy_within(src..src + length, pos);
        } else if distance == 1 {
            // A run of one byte.
            let b = out[src];
            out[pos..pos + length].fill(b);
        } else {
            // The match overlaps its own output: the pattern repeats with
            // period `distance`, so each copy can be twice the last.
            let mut done = 0;
            while done < length {
                let n = (length - done).min(pos + done - src);
                out.copy_within(src..src + n, pos + done);
                done += n;
            }
        }
        pos += length;
        if over {
            fail!(InflateError::TooLarge);
        }
    }
}
