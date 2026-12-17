//! CCITT fax coding: ITU-T T.4 (Group 3: Modified Huffman one-dimensional
//! and Modified READ two-dimensional lines) and T.6 (Group 4: MMR), as TIFF
//! 6.0 sections 10 and 11 use them for compressions 2, 3 and 4.
//!
//! Lines are decoded into rows of packed bits, most significant first, with
//! 1 for black runs: what the image's photometric interpretation means by
//! that is up to the caller (fax is usually WhiteIsZero).

use std::sync::OnceLock;

/// Which of the TIFF fax compressions.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// Compression 2: one-dimensional lines without EOL codes, each
    /// starting on a byte boundary.
    Rle,
    /// Compression 3 (T.4) with the T4Options bits: two-dimensional coding
    /// allowed (bit 0) and EOLs padded to end on a byte boundary (bit 2).
    Group3 { two_d: bool },
    /// Compression 4 (T.6): two-dimensional lines, no EOLs.
    Group4,
}

/// Run-length codes of T.4 tables 2 and 3: (code, length, run).
type Codes = &'static [(u16, u8, u16)];

#[rustfmt::skip]
const WHITE: Codes = &[
    (0b00110101, 8, 0), (0b000111, 6, 1), (0b0111, 4, 2), (0b1000, 4, 3), (0b1011, 4, 4), (0b1100, 4, 5),
    (0b1110, 4, 6), (0b1111, 4, 7), (0b10011, 5, 8), (0b10100, 5, 9), (0b00111, 5, 10), (0b01000, 5, 11),
    (0b001000, 6, 12), (0b000011, 6, 13), (0b110100, 6, 14), (0b110101, 6, 15), (0b101010, 6, 16),
    (0b101011, 6, 17), (0b0100111, 7, 18), (0b0001100, 7, 19), (0b0001000, 7, 20), (0b0010111, 7, 21),
    (0b0000011, 7, 22), (0b0000100, 7, 23), (0b0101000, 7, 24), (0b0101011, 7, 25), (0b0010011, 7, 26),
    (0b0100100, 7, 27), (0b0011000, 7, 28), (0b00000010, 8, 29), (0b00000011, 8, 30), (0b00011010, 8, 31),
    (0b00011011, 8, 32), (0b00010010, 8, 33), (0b00010011, 8, 34), (0b00010100, 8, 35), (0b00010101, 8, 36),
    (0b00010110, 8, 37), (0b00010111, 8, 38), (0b00101000, 8, 39), (0b00101001, 8, 40), (0b00101010, 8, 41),
    (0b00101011, 8, 42), (0b00101100, 8, 43), (0b00101101, 8, 44), (0b00000100, 8, 45), (0b00000101, 8, 46),
    (0b00001010, 8, 47), (0b00001011, 8, 48), (0b01010010, 8, 49), (0b01010011, 8, 50), (0b01010100, 8, 51),
    (0b01010101, 8, 52), (0b00100100, 8, 53), (0b00100101, 8, 54), (0b01011000, 8, 55), (0b01011001, 8, 56),
    (0b01011010, 8, 57), (0b01011011, 8, 58), (0b01001010, 8, 59), (0b01001011, 8, 60), (0b00110010, 8, 61),
    (0b00110011, 8, 62), (0b00110100, 8, 63),
    // Make-up codes.
    (0b11011, 5, 64), (0b10010, 5, 128), (0b010111, 6, 192), (0b0110111, 7, 256), (0b00110110, 8, 320),
    (0b00110111, 8, 384), (0b01100100, 8, 448), (0b01100101, 8, 512), (0b01101000, 8, 576),
    (0b01100111, 8, 640), (0b011001100, 9, 704), (0b011001101, 9, 768), (0b011010010, 9, 832),
    (0b011010011, 9, 896), (0b011010100, 9, 960), (0b011010101, 9, 1024), (0b011010110, 9, 1088),
    (0b011010111, 9, 1152), (0b011011000, 9, 1216), (0b011011001, 9, 1280), (0b011011010, 9, 1344),
    (0b011011011, 9, 1408), (0b010011000, 9, 1472), (0b010011001, 9, 1536), (0b010011010, 9, 1600),
    (0b011000, 6, 1664), (0b010011011, 9, 1728),
];

#[rustfmt::skip]
const BLACK: Codes = &[
    (0b0000110111, 10, 0), (0b010, 3, 1), (0b11, 2, 2), (0b10, 2, 3), (0b011, 3, 4), (0b0011, 4, 5),
    (0b0010, 4, 6), (0b00011, 5, 7), (0b000101, 6, 8), (0b000100, 6, 9), (0b0000100, 7, 10),
    (0b0000101, 7, 11), (0b0000111, 7, 12), (0b00000100, 8, 13), (0b00000111, 8, 14), (0b000011000, 9, 15),
    (0b0000010111, 10, 16), (0b0000011000, 10, 17), (0b0000001000, 10, 18), (0b00001100111, 11, 19),
    (0b00001101000, 11, 20), (0b00001101100, 11, 21), (0b00000110111, 11, 22), (0b00000101000, 11, 23),
    (0b00000010111, 11, 24), (0b00000011000, 11, 25), (0b000011001010, 12, 26), (0b000011001011, 12, 27),
    (0b000011001100, 12, 28), (0b000011001101, 12, 29), (0b000001101000, 12, 30), (0b000001101001, 12, 31),
    (0b000001101010, 12, 32), (0b000001101011, 12, 33), (0b000011010010, 12, 34), (0b000011010011, 12, 35),
    (0b000011010100, 12, 36), (0b000011010101, 12, 37), (0b000011010110, 12, 38), (0b000011010111, 12, 39),
    (0b000001101100, 12, 40), (0b000001101101, 12, 41), (0b000011011010, 12, 42), (0b000011011011, 12, 43),
    (0b000001010100, 12, 44), (0b000001010101, 12, 45), (0b000001010110, 12, 46), (0b000001010111, 12, 47),
    (0b000001100100, 12, 48), (0b000001100101, 12, 49), (0b000001010010, 12, 50), (0b000001010011, 12, 51),
    (0b000000100100, 12, 52), (0b000000110111, 12, 53), (0b000000111000, 12, 54), (0b000000100111, 12, 55),
    (0b000000101000, 12, 56), (0b000001011000, 12, 57), (0b000001011001, 12, 58), (0b000000101011, 12, 59),
    (0b000000101100, 12, 60), (0b000001011010, 12, 61), (0b000001100110, 12, 62), (0b000001100111, 12, 63),
    // Make-up codes.
    (0b0000001111, 10, 64), (0b000011001000, 12, 128), (0b000011001001, 12, 192), (0b000001011011, 12, 256),
    (0b000000110011, 12, 320), (0b000000110100, 12, 384), (0b000000110101, 12, 448),
    (0b0000001101100, 13, 512), (0b0000001101101, 13, 576), (0b0000001001010, 13, 640),
    (0b0000001001011, 13, 704), (0b0000001001100, 13, 768), (0b0000001001101, 13, 832),
    (0b0000001110010, 13, 896), (0b0000001110011, 13, 960), (0b0000001110100, 13, 1024),
    (0b0000001110101, 13, 1088), (0b0000001110110, 13, 1152), (0b0000001110111, 13, 1216),
    (0b0000001010010, 13, 1280), (0b0000001010011, 13, 1344), (0b0000001010100, 13, 1408),
    (0b0000001010101, 13, 1472), (0b0000001011010, 13, 1536), (0b0000001011011, 13, 1600),
    (0b0000001100100, 13, 1664), (0b0000001100101, 13, 1728),
];

/// T.4 table 3 (continued): make-up codes shared by both colours.
#[rustfmt::skip]
const EXTENDED: Codes = &[
    (0b00000001000, 11, 1792), (0b00000001100, 11, 1856), (0b00000001101, 11, 1920),
    (0b000000010010, 12, 1984), (0b000000010011, 12, 2048), (0b000000010100, 12, 2112),
    (0b000000010101, 12, 2176), (0b000000010110, 12, 2240), (0b000000010111, 12, 2304),
    (0b000000011100, 12, 2368), (0b000000011101, 12, 2432), (0b000000011110, 12, 2496),
    (0b000000011111, 12, 2560),
];

/// Longest run-length code.
const PEEK: u32 = 13;

/// Lookup of the next 13 bits: `length << 12 | run`, 0 where no code starts.
struct Table([u16; 1 << PEEK]);

impl Table {
    fn new(codes: Codes) -> Table {
        let mut t = [0u16; 1 << PEEK];
        for &(code, len, run) in codes.iter().chain(EXTENDED) {
            let shift = PEEK - u32::from(len);
            let start = usize::from(code) << shift;
            for e in &mut t[start..start + (1 << shift)] {
                *e = u16::from(len) << 12 | run;
            }
        }
        Table(t)
    }
}

fn tables() -> &'static [Table; 2] {
    static TABLES: OnceLock<[Table; 2]> = OnceLock::new();
    TABLES.get_or_init(|| [Table::new(WHITE), Table::new(BLACK)])
}

/// Most significant bit first, with zeros past the end.
struct Bits<'a> {
    data: &'a [u8],
    /// Position in bits.
    pos: usize,
}

impl Bits<'_> {
    fn peek(&self, n: u32) -> u32 {
        let (byte, bit) = (self.pos / 8, self.pos % 8);
        let mut v = 0u32;
        for i in 0..4 {
            v = v << 8 | u32::from(self.data.get(byte + i).copied().unwrap_or(0));
        }
        (v << bit) >> (32 - n)
    }

    fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }

    fn take(&mut self, n: u32) -> u32 {
        let v = self.peek(n);
        self.skip(n);
        v
    }

    fn at_end(&self) -> bool {
        self.pos >= self.data.len() * 8
    }

    fn align(&mut self) {
        self.pos = self.pos.div_ceil(8) * 8;
    }

    /// Step over an EOL (eleven or more zeros, then a one; fill bits make
    /// the zeros longer). False if the next bits are not one.
    fn eol(&mut self) -> bool {
        let start = self.pos;
        let mut zeros = 0;
        while !self.at_end() && self.peek(1) == 0 {
            self.skip(1);
            zeros += 1;
        }
        if zeros >= 11 && self.peek(1) == 1 && !self.at_end() {
            self.skip(1);
            return true;
        }
        self.pos = start;
        false
    }

    /// Search forward for the next EOL, after damage.
    fn next_eol(&mut self) -> bool {
        while !self.at_end() {
            if self.peek(12) == 1 {
                self.skip(12);
                return true;
            }
            self.skip(1);
        }
        false
    }
}

/// Damaged data.
struct Corrupt;

/// A run of one colour (0 white, 1 black): make-up codes then a terminating code.
fn run(bits: &mut Bits, colour: usize) -> Result<usize, Corrupt> {
    let table = &tables()[colour];
    let mut total = 0usize;
    loop {
        if bits.at_end() {
            return Err(Corrupt);
        }
        let e = table.0[bits.peek(PEEK) as usize];
        if e == 0 {
            return Err(Corrupt);
        }
        bits.skip(u32::from(e >> 12));
        let n = usize::from(e & 0xfff);
        total += n;
        if n < 64 {
            return Ok(total);
        }
    }
}

/// Changing elements of a line: the positions where the colour changes,
/// starting from white, so even entries start black runs.
type Changes = Vec<usize>;

/// One line coded in one dimension (T.4 4.1): alternating white and black runs.
fn line_1d(bits: &mut Bits, width: usize, out: &mut Changes) -> Result<(), Corrupt> {
    out.clear();
    let (mut a0, mut colour) = (0usize, 0usize);
    while a0 < width {
        a0 = (a0 + run(bits, colour)?).min(width);
        out.push(a0);
        colour ^= 1;
    }
    Ok(())
}

/// One line coded in two dimensions (T.4 4.2, T.6 2.2) against the
/// reference line `refs`.
fn line_2d(bits: &mut Bits, width: usize, refs: &[usize], out: &mut Changes) -> Result<(), Corrupt> {
    out.clear();
    // a0 starts on an imaginary white element just before the line.
    let mut a0: Option<usize> = None;
    let mut colour = 0usize;
    // Where to start looking for b1 in `refs`.
    let mut i = 0usize;
    while a0.is_none_or(|a| a < width) {
        // b1: the first changing element on the reference line right of a0
        // and of the opposite colour to a0's; b2 the next one.
        let start = a0.map_or(0, |a| a + 1);
        while i > 0 && refs[i - 1] >= start {
            i -= 1;
        }
        while i < refs.len() && (refs[i] < start || i % 2 != colour) {
            i += 1;
        }
        let b1 = refs.get(i).copied().unwrap_or(width);
        let b2 = refs.get(i + 1).copied().unwrap_or(width);
        if bits.at_end() {
            return Err(Corrupt);
        }
        let code = bits.peek(7);
        let from = a0.unwrap_or(0);
        if code >> 6 == 1 {
            // V0
            bits.skip(1);
            out.push(b1);
            a0 = Some(b1);
            colour ^= 1;
        } else if code >> 4 == 0b001 {
            // Horizontal: two runs, a0a1 and a1a2.
            bits.skip(3);
            let a1 = (from + run(bits, colour)?).min(width);
            let a2 = (a1 + run(bits, colour ^ 1)?).min(width);
            out.push(a1);
            out.push(a2);
            a0 = Some(a2);
        } else if code >> 3 == 0b0001 {
            // Pass: a0 moves under b2, the colour stays.
            bits.skip(4);
            a0 = Some(b2);
        } else {
            let (len, delta): (u32, isize) = match code {
                _ if code >> 4 == 0b011 => (3, 1),
                _ if code >> 4 == 0b010 => (3, -1),
                _ if code >> 1 == 0b000011 => (6, 2),
                _ if code >> 1 == 0b000010 => (6, -2),
                0b0000011 => (7, 3),
                0b0000010 => (7, -3),
                // Extensions (uncompressed mode) and anything else.
                _ => return Err(Corrupt),
            };
            bits.skip(len);
            let a1 = b1 as isize + delta;
            if a1 < from as isize || a1 > width as isize {
                return Err(Corrupt);
            }
            let a1 = a1 as usize;
            out.push(a1);
            a0 = Some(a1);
            colour ^= 1;
        }
        // Changes must not go backwards.
        if out.len() >= 2 && out[out.len() - 1] < out[out.len() - 2] {
            return Err(Corrupt);
        }
    }
    Ok(())
}

/// Paint a line's changing elements into a row of packed bits.
fn paint(changes: &[usize], width: usize, row: &mut [u8]) {
    row.fill(0);
    let mut x = 0;
    for (i, &c) in changes.iter().enumerate() {
        let c = c.min(width);
        if i % 2 == 1 {
            for p in x..c {
                row[p / 8] |= 0x80 >> (p % 8);
            }
        }
        x = c;
    }
}

/// Decode up to `rows` lines of `width` pixels. Lines that could not be
/// decoded stay white; returns the packed rows and how many were decoded
/// before the data ran out.
pub(super) fn decode(data: &[u8], mode: Mode, width: usize, rows: usize) -> (Vec<u8>, usize) {
    let stride = width.div_ceil(8);
    let mut out = vec![0u8; stride * rows];
    let mut bits = Bits { data, pos: 0 };
    let mut refs: Changes = vec![width];
    let mut cur: Changes = Vec::with_capacity(width + 2);
    let mut done = 0;
    for y in 0..rows {
        if bits.at_end() {
            break;
        }
        let ok = match mode {
            Mode::Rle => {
                let r = line_1d(&mut bits, width, &mut cur);
                bits.align();
                r
            }
            Mode::Group4 => line_2d(&mut bits, width, &refs, &mut cur),
            Mode::Group3 { two_d } => {
                bits.eol();
                if !two_d || bits.take(1) == 1 {
                    line_1d(&mut bits, width, &mut cur)
                } else {
                    line_2d(&mut bits, width, &refs, &mut cur)
                }
            }
        };
        match ok {
            Ok(()) => {
                paint(&cur, width, &mut out[y * stride..][..stride]);
                std::mem::swap(&mut refs, &mut cur);
            }
            Err(Corrupt) => {
                // Group 3 lines start with an EOL to resynchronise on; the
                // others have nothing to go on.
                if !matches!(mode, Mode::Group3 { .. }) || !bits.next_eol() {
                    break;
                }
                // Back to just before that EOL, for the next line to read.
                bits.pos -= 12;
                refs = vec![width];
            }
        }
        done = y + 1;
    }
    (out, done)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code tables are prefix-free: no code is the start of another.
    #[test]
    fn codes_are_prefix_free() {
        for codes in [WHITE, BLACK] {
            let all: Vec<_> = codes.iter().chain(EXTENDED).collect();
            for (i, a) in all.iter().enumerate() {
                for (j, b) in all.iter().enumerate() {
                    if i != j && a.1 <= b.1 {
                        assert_ne!(u32::from(b.0) >> (b.1 - a.1), u32::from(a.0), "{a:?} {b:?}");
                    }
                }
            }
            assert_eq!(codes.len(), 64 + 27);
        }
    }
}
