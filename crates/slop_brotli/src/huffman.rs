//! The bit reader and canonical prefix codes.

use crate::BrotliError::{self, *};

/// Reads bits least-significant first.
pub struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u64,
    count: u32,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Bits { data, pos: 0, acc: 0, count: 0 }
    }

    /// Top the accumulator up to at least 56 bits (or to the end of the
    /// input). Away from the end, one 8-byte load does it; bits above `count`
    /// then already hold the following input, which later loads OR in again.
    #[inline(always)]
    fn fill(&mut self) {
        if self.count > 56 {
            return;
        }
        if let Some(chunk) = self.data.get(self.pos..self.pos + 8) {
            let word = u64::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7]]);
            self.acc |= word << self.count;
            let bytes = (63 - self.count) >> 3;
            self.pos += bytes as usize;
            self.count += bytes * 8;
        } else {
            while self.count <= 56 && self.pos < self.data.len() {
                self.acc |= (self.data[self.pos] as u64) << self.count;
                self.pos += 1;
                self.count += 8;
            }
        }
    }

    /// The next `n` (at most 32) bits without consuming them; zeros past the end.
    #[inline(always)]
    pub fn peek(&mut self, n: u32) -> u32 {
        self.fill();
        (self.acc & ((1u64 << n) - 1)) as u32
    }

    #[inline(always)]
    pub fn consume(&mut self, n: u32) -> Result<(), BrotliError> {
        if n > self.count {
            return Err(Truncated);
        }
        self.acc >>= n;
        self.count -= n;
        Ok(())
    }

    #[inline]
    pub fn read(&mut self, n: u32) -> Result<u32, BrotliError> {
        let v = self.peek(n);
        self.consume(n)?;
        Ok(v)
    }

    /// Skip to the next byte boundary; the skipped bits must be zero.
    pub fn align(&mut self) -> Result<(), BrotliError> {
        let pad = self.count % 8;
        if self.read(pad)? != 0 {
            return Err(Invalid("non-zero padding bits"));
        }
        Ok(())
    }

    /// Byte offset of the next unread byte. Only meaningful when aligned.
    pub(crate) fn byte_pos(&self) -> usize {
        self.pos - (self.count / 8) as usize
    }

    fn seek(&mut self, pos: usize) {
        self.pos = pos;
        self.acc = 0;
        self.count = 0;
    }

    pub fn skip_bytes(&mut self, n: usize) -> Result<(), BrotliError> {
        let start = self.byte_pos();
        let end = start.checked_add(n).filter(|&e| e <= self.data.len()).ok_or(Truncated)?;
        self.seek(end);
        Ok(())
    }

    pub fn copy_bytes(&mut self, n: usize, out: &mut Vec<u8>) -> Result<(), BrotliError> {
        let start = self.byte_pos();
        let end = start.checked_add(n).filter(|&e| e <= self.data.len()).ok_or(Truncated)?;
        out.extend_from_slice(&self.data[start..end]);
        self.seek(end);
        Ok(())
    }
}

const MAX_LEN: usize = 15;
/// Bits resolved by the first table lookup; longer codes use a sub-table.
const PRIMARY: u32 = 8;
/// Table entry flag: the entry links to a sub-table (see `Huffman::table`).
const SUB: u32 = 0x80;

/// A canonical prefix code as a two-level lookup table.
pub struct Huffman {
    /// Entries are `value << 8 | flag | n`. For a symbol, `value` is the
    /// symbol and `n` its code length. With `SUB` set, `value` is the offset
    /// of a sub-table indexed by the next `n` bits after the first `PRIMARY`.
    table: Vec<u32>,
    /// A code with a single used symbol takes zero bits.
    single: Option<u16>,
}

impl Huffman {
    /// Build from code lengths (0 = unused). The code must be complete,
    /// unless exactly one symbol is used.
    pub fn from_lengths(lengths: &[u8]) -> Result<Huffman, BrotliError> {
        let mut counts = [0u32; MAX_LEN + 1];
        for &l in lengths {
            if l as usize > MAX_LEN {
                return Err(Invalid("code length too long"));
            }
            counts[l as usize] += 1;
        }
        counts[0] = 0;
        let used: u32 = counts.iter().sum();
        if used == 0 {
            return Err(Invalid("prefix code without symbols"));
        }
        if used == 1 {
            let sym = lengths.iter().position(|&l| l != 0).unwrap_or(0) as u16;
            return Ok(Huffman { table: Vec::new(), single: Some(sym) });
        }
        let space: u32 = (1..=MAX_LEN).map(|len| counts[len] << (MAX_LEN - len)).sum();
        if space != 1 << MAX_LEN {
            return Err(Invalid("incomplete prefix code"));
        }
        // First canonical code of each length.
        let mut next = [0u32; MAX_LEN + 1];
        let mut code = 0u32;
        for len in 1..=MAX_LEN {
            code = (code + counts[len - 1]) << 1;
            next[len] = code;
        }
        let reverse = |code: u32, len: u32| code.reverse_bits() >> (32 - len);
        let mask = (1u32 << PRIMARY) - 1;
        let mut table = vec![0u32; 1 << PRIMARY];
        // Size each sub-table by the longest code sharing its primary prefix.
        let mut codes = next;
        for &l in lengths {
            let l = u32::from(l);
            if l > PRIMARY {
                let rev = reverse(codes[l as usize], l);
                codes[l as usize] += 1;
                let slot = &mut table[(rev & mask) as usize];
                *slot = (*slot).max(l - PRIMARY);
            }
        }
        for i in 0..1usize << PRIMARY {
            let sub_bits = table[i];
            if sub_bits != 0 {
                let offset = table.len() as u32;
                table.resize(table.len() + (1 << sub_bits), 0);
                table[i] = offset << 8 | SUB | sub_bits;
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
            if l <= PRIMARY {
                let mut i = rev as usize;
                while i < 1 << PRIMARY {
                    table[i] = entry;
                    i += 1 << l;
                }
            } else {
                let link = table[(rev & mask) as usize];
                let (offset, sub_bits) = ((link >> 8) as usize, link & 0x7f);
                let mut i = (rev >> PRIMARY) as usize;
                while i < 1 << sub_bits {
                    table[offset + i] = entry;
                    i += 1 << (l - PRIMARY);
                }
            }
        }
        Ok(Huffman { table, single: None })
    }

    #[inline]
    pub fn decode(&self, br: &mut Bits) -> Result<u16, BrotliError> {
        if let Some(sym) = self.single {
            return Ok(sym);
        }
        let bits = br.peek(MAX_LEN as u32);
        let mut e = self.table[(bits & ((1 << PRIMARY) - 1)) as usize];
        if e & SUB != 0 {
            let idx = (bits >> PRIMARY) & ((1 << (e & 0x7f)) - 1);
            e = self.table[(e >> 8) as usize + idx as usize];
        }
        br.consume(e & 0x7f)?;
        Ok((e >> 8) as u16)
    }

    /// Read a prefix code description (RFC 7932 sections 3.4 and 3.5).
    pub fn read(br: &mut Bits, alphabet: u32) -> Result<Huffman, BrotliError> {
        let mut lengths = vec![0u8; alphabet as usize];
        let skip = br.read(2)?;
        if skip == 1 {
            let count = br.read(2)? as usize + 1;
            let bits = 32 - (alphabet.max(1) - 1).leading_zeros();
            let mut symbols = [0u32; 4];
            for i in 0..count {
                let s = br.read(bits)?;
                if s >= alphabet || symbols[..i].contains(&s) {
                    return Err(Invalid("bad symbol in simple prefix code"));
                }
                symbols[i] = s;
            }
            let lens: &[u8] = match count {
                1 => &[1],
                2 => &[1, 1],
                3 => &[1, 2, 2],
                _ if br.read(1)? == 1 => &[1, 2, 3, 3],
                _ => &[2, 2, 2, 2],
            };
            for (s, l) in symbols.iter().zip(lens) {
                lengths[*s as usize] = *l;
            }
            return Huffman::from_lengths(&lengths);
        }

        // The code lengths are themselves coded with a prefix code whose
        // lengths come first, in this order, with a fixed code.
        const ORDER: [usize; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        const FIXED_LEN: [u32; 16] = [2, 2, 2, 3, 2, 2, 2, 4, 2, 2, 2, 3, 2, 2, 2, 4];
        const FIXED_VALUE: [u8; 16] = [0, 4, 3, 2, 0, 4, 3, 1, 0, 4, 3, 2, 0, 4, 3, 5];
        let mut length_lengths = [0u8; 18];
        let mut space = 32i32;
        let mut used = 0;
        for &slot in &ORDER[skip as usize..] {
            let ix = br.peek(4) as usize;
            br.consume(FIXED_LEN[ix])?;
            let v = FIXED_VALUE[ix];
            length_lengths[slot] = v;
            if v != 0 {
                space -= 32 >> v;
                used += 1;
                if space <= 0 {
                    break;
                }
            }
        }
        if used != 1 && space != 0 {
            return Err(Invalid("bad code length code"));
        }
        let length_code = Huffman::from_lengths(&length_lengths)?;

        let mut symbol = 0usize;
        let mut space = 32768i32;
        let mut previous = 8u8;
        let mut repeat = 0usize;
        let mut repeat_len = 0u8;
        while symbol < lengths.len() && space > 0 {
            let code = length_code.decode(br)? as u8;
            if code < 16 {
                repeat = 0;
                lengths[symbol] = code;
                symbol += 1;
                if code != 0 {
                    previous = code;
                    space -= 32768 >> code;
                }
                continue;
            }
            let extra = if code == 16 { 2 } else { 3 };
            let new_len = if code == 16 { previous } else { 0 };
            if repeat_len != new_len {
                repeat = 0;
                repeat_len = new_len;
            }
            let old = repeat;
            if repeat > 0 {
                repeat = (repeat - 2) << extra;
            }
            repeat += br.read(extra)? as usize + 3;
            let delta = repeat - old;
            if delta > lengths.len() - symbol {
                return Err(Invalid("code length repeat past the alphabet"));
            }
            lengths[symbol..symbol + delta].fill(repeat_len);
            symbol += delta;
            if repeat_len != 0 {
                space -= (delta as i32) << (15 - repeat_len);
            }
        }
        if space != 0 {
            return Err(Invalid("code lengths do not form a complete code"));
        }
        Huffman::from_lengths(&lengths)
    }
}
