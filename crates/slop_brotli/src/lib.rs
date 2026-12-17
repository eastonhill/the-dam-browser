//! Brotli decompression (RFC 7932), written from scratch.
//!
//! Used for WOFF2 fonts and `Content-Encoding: br`. The decoder never
//! panics on malformed input and never produces more than a caller-chosen
//! number of bytes.

pub mod compress;
mod huffman;
mod transforms;

pub use compress::{compress, CompressStream};
use huffman::{Bits, Huffman};

/// The static dictionary of RFC 7932 Appendix A (122,784 bytes, CRC-32 0x5136cb04).
static DICTIONARY: &[u8; 122_784] = include_bytes!("dictionary.bin");

/// log2 of the number of dictionary words of each length.
const NDBITS: [u32; 25] = [0, 0, 0, 0, 10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5];

/// Output limit of [`decompress`].
pub const DEFAULT_LIMIT: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrotliError {
    /// The input ended in the middle of the stream.
    Truncated,
    /// The stream breaks the format.
    Invalid(&'static str),
    /// The output would be larger than the limit.
    TooLarge,
}

impl std::fmt::Display for BrotliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BrotliError::Truncated => f.write_str("brotli stream is truncated"),
            BrotliError::Invalid(what) => write!(f, "invalid brotli stream: {what}"),
            BrotliError::TooLarge => f.write_str("brotli output exceeds the size limit"),
        }
    }
}

impl std::error::Error for BrotliError {}

use BrotliError::*;

/// Decompress a whole Brotli stream (at most [`DEFAULT_LIMIT`] bytes of output).
pub fn decompress(data: &[u8]) -> Result<Vec<u8>, BrotliError> {
    decompress_limited(data, DEFAULT_LIMIT)
}

/// Decompress a whole Brotli stream (at most [`DEFAULT_LIMIT`] bytes of output),
/// returning both the decoded bytes and exact input bytes consumed (with
/// zero-padding validation per RFC 7932 §9.1).
pub fn decompress_exact(data: &[u8]) -> Result<(Vec<u8>, usize), BrotliError> {
    decompress_limited_exact(data, DEFAULT_LIMIT)
}

/// Decompress a whole Brotli stream, failing with [`BrotliError::TooLarge`]
/// if it would produce more than `max_output` bytes.
pub fn decompress_limited(data: &[u8], max_output: usize) -> Result<Vec<u8>, BrotliError> {
    decompress_limited_exact(data, max_output).map(|(out, _)| out)
}

/// Decompress a whole Brotli stream with an output limit, returning both the
/// decoded bytes and exact input bytes consumed.
pub fn decompress_limited_exact(data: &[u8], max_output: usize) -> Result<(Vec<u8>, usize), BrotliError> {
    let mut br = Bits::new(data);
    let mut out: Vec<u8> = Vec::new();

    let (wbits, large_window) = read_window_bits(&mut br)?;
    let window = (1usize << wbits) - 16;
    // Last, second-to-last, third-to-last and fourth-to-last distance.
    let mut ring = [4u64, 11, 15, 16];

    loop {
        let is_last = br.read(1)? == 1;
        if is_last && br.read(1)? == 1 {
            break;
        }
        let nibbles = br.read(2)?;
        if nibbles == 3 {
            // A metadata block: skipped.
            if br.read(1)? != 0 {
                return Err(Invalid("reserved bit set"));
            }
            let skip_bytes = br.read(2)?;
            let mut skip = 0usize;
            if skip_bytes > 0 {
                let v = br.read(8 * skip_bytes)?;
                if skip_bytes > 1 && v >> (8 * (skip_bytes - 1)) == 0 {
                    return Err(Invalid("non-minimal metadata length"));
                }
                skip = v as usize + 1;
            }
            br.align()?;
            br.skip_bytes(skip)?;
            if is_last {
                break;
            }
            continue;
        }
        let nibbles = nibbles + 4;
        let mut mlen = 0usize;
        for i in 0..nibbles {
            let nibble = br.read(4)?;
            if i + 1 == nibbles && nibbles > 4 && nibble == 0 {
                return Err(Invalid("non-minimal meta-block length"));
            }
            mlen |= (nibble as usize) << (4 * i);
        }
        mlen += 1;
        if mlen > max_output.saturating_sub(out.len()) {
            return Err(TooLarge);
        }
        // Bounded, so a tiny hostile header cannot reserve much.
        out.reserve(mlen.min(4 << 20));
        if !is_last && br.read(1)? == 1 {
            br.align()?;
            br.copy_bytes(mlen, &mut out)?;
            continue;
        }
        compressed_meta_block(&mut br, &mut out, mlen, window, &mut ring, large_window)?;
        if is_last {
            break;
        }
    }
    br.align()?;
    Ok((out, br.byte_pos()))
}

fn read_window_bits(br: &mut Bits) -> Result<(u32, bool), BrotliError> {
    if br.read(1)? == 0 {
        return Ok((16, false));
    }
    let n = br.read(3)?;
    if n != 0 {
        return Ok((17 + n, false));
    }
    match br.read(3)? {
        0 => Ok((17, false)),
        1 => {
            // Large window Brotli (draft-vandevenne-large-window-brotli):
            // 1 reserved bit (0) + 6-bit wbits in 10..=30.
            if br.read(1)? != 0 {
                return Err(Invalid("invalid large window header"));
            }
            let wbits = br.read(6)?;
            if !(10..=30).contains(&wbits) {
                return Err(Invalid("large window bits out of range"));
            }
            Ok((wbits, true))
        }
        n => Ok((8 + n, false)),
    }
}

/// The variable-length code for 1..=256 used for NBLTYPES and NTREES.
fn read_count_256(br: &mut Bits) -> Result<u32, BrotliError> {
    if br.read(1)? == 0 {
        return Ok(1);
    }
    let n = br.read(3)?;
    Ok((1 << n) + 1 + br.read(n)?)
}

const BLOCK_COUNT_BASE: [u32; 26] = [
    1, 5, 9, 13, 17, 25, 33, 41, 49, 65, 81, 97, 113, 145, 177, 209, 241, 305, 369, 497, 753, 1265, 2289, 4337, 8433,
    16625,
];
const BLOCK_COUNT_EXTRA: [u32; 26] =
    [2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 7, 8, 9, 10, 11, 12, 13, 24];

const INSERT_BASE: [u32; 24] =
    [0, 1, 2, 3, 4, 5, 6, 8, 10, 14, 18, 26, 34, 50, 66, 98, 130, 194, 322, 578, 1090, 2114, 6210, 22594];
const INSERT_EXTRA: [u32; 24] = [0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 12, 14, 24];
const COPY_BASE: [u32; 24] =
    [2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 14, 18, 22, 30, 38, 54, 70, 102, 134, 198, 326, 582, 1094, 2118];
const COPY_EXTRA: [u32; 24] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 24];
/// For each 64-symbol cell of the insert-and-copy alphabet: the first insert
/// length code and the first copy length code.
const COMMAND_CELLS: [(usize, usize); 11] =
    [(0, 0), (0, 8), (0, 0), (0, 8), (8, 0), (8, 8), (0, 16), (16, 0), (8, 16), (16, 8), (16, 16)];

/// One of the three block categories (literals, commands, distances).
struct Blocks {
    types: u32,
    type_code: Option<Huffman>,
    count_code: Option<Huffman>,
    remaining: u32,
    current: u32,
    previous: u32,
}

impl Blocks {
    fn read(br: &mut Bits) -> Result<Blocks, BrotliError> {
        let types = read_count_256(br)?;
        let mut b =
            Blocks { types, type_code: None, count_code: None, remaining: u32::MAX, current: 0, previous: 1 };
        if types >= 2 {
            b.type_code = Some(Huffman::read(br, types + 2)?);
            let count_code = Huffman::read(br, 26)?;
            b.remaining = read_block_count(&count_code, br)?;
            b.count_code = Some(count_code);
        }
        Ok(b)
    }

    /// Account for one element, switching to the next block when the current one is used up.
    fn step(&mut self, br: &mut Bits) -> Result<(), BrotliError> {
        self.available(br)?;
        self.remaining -= 1;
        Ok(())
    }

    /// How many elements are left in the current block (at least 1),
    /// switching to the next block first if the current one is used up.
    fn available(&mut self, br: &mut Bits) -> Result<u32, BrotliError> {
        if self.remaining == 0 {
            let (Some(type_code), Some(count_code)) = (&self.type_code, &self.count_code) else {
                self.remaining = u32::MAX;
                return Ok(self.remaining);
            };
            let next = match type_code.decode(br)? as u32 {
                0 => self.previous,
                1 => (self.current + 1) % self.types,
                s => s - 2,
            };
            if next >= self.types {
                return Err(Invalid("block type out of range"));
            }
            self.previous = self.current;
            self.current = next;
            self.remaining = read_block_count(count_code, br)?;
        }
        Ok(self.remaining)
    }
}

fn read_block_count(code: &Huffman, br: &mut Bits) -> Result<u32, BrotliError> {
    let sym = code.decode(br)? as usize;
    if sym >= 26 {
        return Err(Invalid("block count code out of range"));
    }
    Ok(BLOCK_COUNT_BASE[sym] + br.read(BLOCK_COUNT_EXTRA[sym])?)
}

fn read_context_map(br: &mut Bits, size: usize, trees: u32) -> Result<Vec<u8>, BrotliError> {
    if trees < 2 {
        return Ok(vec![0; size]);
    }
    let rle_max = if br.read(1)? == 1 { br.read(4)? + 1 } else { 0 };
    let code = Huffman::read(br, trees + rle_max)?;
    let mut map = Vec::with_capacity(size);
    while map.len() < size {
        let sym = code.decode(br)? as u32;
        if sym == 0 {
            map.push(0);
        } else if sym <= rle_max {
            let run = (1usize << sym) + br.read(sym)? as usize;
            if run > size - map.len() {
                return Err(Invalid("context map run too long"));
            }
            map.resize(map.len() + run, 0);
        } else {
            map.push((sym - rle_max) as u8);
        }
    }
    if br.read(1)? == 1 {
        // Inverse move-to-front.
        let mut mtf: [u8; 256] = std::array::from_fn(|i| i as u8);
        for v in &mut map {
            let i = *v as usize;
            let value = mtf[i];
            mtf.copy_within(0..i, 1);
            mtf[0] = value;
            *v = value;
        }
    }
    if map.iter().any(|&v| v as u32 >= trees) {
        return Err(Invalid("context map entry out of range"));
    }
    Ok(map)
}

fn compressed_meta_block(
    br: &mut Bits,
    out: &mut Vec<u8>,
    mlen: usize,
    window: usize,
    ring: &mut [u64; 4],
    large_window: bool,
) -> Result<(), BrotliError> {
    let mut literal_blocks = Blocks::read(br)?;
    let mut command_blocks = Blocks::read(br)?;
    let mut distance_blocks = Blocks::read(br)?;

    let postfix = br.read(2)?;
    let direct = br.read(4)? << postfix;
    let mut context_modes = Vec::with_capacity(literal_blocks.types as usize);
    for _ in 0..literal_blocks.types {
        context_modes.push(br.read(2)? as u8);
    }
    let literal_trees = read_count_256(br)?;
    let literal_map = read_context_map(br, 64 * literal_blocks.types as usize, literal_trees)?;
    let distance_trees = read_count_256(br)?;
    let distance_map = read_context_map(br, 4 * distance_blocks.types as usize, distance_trees)?;

    let read_codes = |br: &mut Bits, count: u32, alphabet: u32| -> Result<Vec<Huffman>, BrotliError> {
        (0..count).map(|_| Huffman::read(br, alphabet)).collect()
    };
    let literal_codes = read_codes(br, literal_trees, 256)?;
    let command_codes = read_codes(br, command_blocks.types, 704)?;
    let dist_extra_syms = if large_window { 62 } else { 48 };
    let distance_codes = read_codes(br, distance_trees, 16 + direct + (dist_extra_syms << postfix))?;

    let end = out.len() + mlen;
    while out.len() < end {
        command_blocks.step(br)?;
        let sym = command_codes[command_blocks.current as usize].decode(br)? as usize;
        let Some(&(insert_cell, copy_cell)) = COMMAND_CELLS.get(sym >> 6) else {
            return Err(Invalid("command code out of range"));
        };
        let insert_code = insert_cell + ((sym >> 3) & 7);
        let copy_code = copy_cell + (sym & 7);
        let insert = (INSERT_BASE[insert_code] + br.read(INSERT_EXTRA[insert_code])?) as usize;
        let copy = (COPY_BASE[copy_code] + br.read(COPY_EXTRA[copy_code])?) as usize;

        if insert > end - out.len() {
            return Err(Invalid("literals run past the meta-block"));
        }
        out.reserve(insert);
        let mut left = insert;
        while left > 0 {
            // A run of literals inside one literal block: the block type,
            // context mode and context map row stay fixed.
            let run = (literal_blocks.available(br)? as usize).min(left);
            literal_blocks.remaining -= run as u32;
            left -= run;
            let block = literal_blocks.current as usize;
            let map = &literal_map[block * 64..block * 64 + 64];
            match context_modes[block] {
                0 => literal_run::<0>(br, out, run, map, &literal_codes)?,
                1 => literal_run::<1>(br, out, run, map, &literal_codes)?,
                2 => literal_run::<2>(br, out, run, map, &literal_codes)?,
                _ => literal_run::<3>(br, out, run, map, &literal_codes)?,
            }
        }
        if out.len() == end {
            break;
        }

        let max_distance = out.len().min(window) as u64;
        let distance;
        let mut remember = false;
        if sym < 128 {
            distance = ring[0];
        } else {
            distance_blocks.step(br)?;
            let context = match copy {
                2 => 0,
                3 => 1,
                4 => 2,
                _ => 3,
            };
            let tree = distance_map[distance_blocks.current as usize * 4 + context] as usize;
            let code = distance_codes[tree].decode(br)? as u32;
            distance = read_distance(br, code, postfix, direct, ring, large_window)?;
            remember = code != 0;
        }

        if distance > max_distance {
            // A reference into the static dictionary.
            if !(4..=24).contains(&copy) {
                return Err(Invalid("dictionary word length out of range"));
            }
            let bits = NDBITS[copy];
            let word_id = distance - max_distance - 1;
            let index = (word_id & ((1 << bits) - 1)) as usize;
            let transform = (word_id >> bits) as usize;
            let offset: usize = (4..copy).map(|len| len << NDBITS[len]).sum::<usize>() + index * copy;
            let word = &DICTIONARY[offset..offset + copy];
            if !transforms::apply(transform, word, out) {
                return Err(Invalid("dictionary transform out of range"));
            }
            if out.len() > end {
                return Err(Invalid("dictionary word runs past the meta-block"));
            }
        } else {
            if remember {
                *ring = [distance, ring[0], ring[1], ring[2]];
            }
            if copy > end - out.len() {
                return Err(Invalid("copy runs past the meta-block"));
            }
            let distance = distance as usize;
            if distance >= copy {
                let start = out.len() - distance;
                out.extend_from_within(start..start + copy);
            } else {
                // Overlapping: the pattern repeats with period `distance`,
                // so each copy can be twice as long as the previous one.
                let start = out.len() - distance;
                let mut done = 0;
                while done < copy {
                    let n = (copy - done).min(distance + done);
                    out.extend_from_within(start..start + n);
                    done += n;
                }
            }
        }
    }
    Ok(())
}

/// Decode `run` literals with context mode `MODE` (section 7.1), each
/// choosing its prefix code through the context map row `map`.
#[inline(always)]
fn literal_run<const MODE: u8>(
    br: &mut Bits,
    out: &mut Vec<u8>,
    run: usize,
    map: &[u8],
    codes: &[Huffman],
) -> Result<(), BrotliError> {
    let n = out.len();
    let mut p1 = if n >= 1 { out[n - 1] as usize } else { 0 };
    let mut p2 = if n >= 2 { out[n - 2] as usize } else { 0 };
    for _ in 0..run {
        let context = match MODE {
            0 => p1 & 0x3f,
            1 => p1 >> 2,
            2 => (LUT0[p1] | LUT1[p2]) as usize,
            _ => ((lut2(p1) << 3) | lut2(p2)) as usize,
        };
        let byte = codes[map[context & 63] as usize].decode(br)? as u8;
        out.push(byte);
        p2 = p1;
        p1 = byte as usize;
    }
    Ok(())
}

fn read_distance(
    br: &mut Bits,
    code: u32,
    postfix: u32,
    direct: u32,
    ring: &[u64; 4],
    large_window: bool,
) -> Result<u64, BrotliError> {
    if code < 16 {
        let (base, delta): (u64, i64) = match code {
            0 => (ring[0], 0),
            1 => (ring[1], 0),
            2 => (ring[2], 0),
            3 => (ring[3], 0),
            4 => (ring[0], -1),
            5 => (ring[0], 1),
            6 => (ring[0], -2),
            7 => (ring[0], 2),
            8 => (ring[0], -3),
            9 => (ring[0], 3),
            10 => (ring[1], -1),
            11 => (ring[1], 1),
            12 => (ring[1], -2),
            13 => (ring[1], 2),
            14 => (ring[1], -3),
            _ => (ring[1], 3),
        };
        let distance = base as i64 + delta;
        if distance <= 0 {
            return Err(Invalid("distance is not positive"));
        }
        return Ok(distance as u64);
    }
    if code < 16 + direct {
        return Ok((code - 15) as u64);
    }
    let code = code - direct - 16;
    let bits = 1 + (code >> (postfix + 1));
    let max_bits = if large_window { 31 } else { 24 };
    if bits > max_bits {
        return Err(Invalid("distance code out of range"));
    }
    let hcode = (code >> postfix) as u64;
    let lcode = (code & ((1 << postfix) - 1)) as u64;
    let offset = ((2 + (hcode & 1)) << bits) - 4;
    let extra = br.read(bits)? as u64;
    Ok(((offset + extra) << postfix) + lcode + direct as u64 + 1)
}

fn lut2(b: usize) -> u8 {
    match b {
        0 => 0,
        1..=15 => 1,
        16..=63 => 2,
        64..=127 => 3,
        128..=191 => 4,
        192..=239 => 5,
        240..=254 => 6,
        _ => 7,
    }
}

/// Context lookup for the last byte in UTF-8 mode (RFC 7932 section 7.1).
static LUT0: [u8; 256] = {
    const ASCII: [u8; 128] = [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 12, 16, 12,
        12, 20, 12, 16, 24, 28, 12, 12, 32, 12, 36, 12, 44, 44, 44, 44, 44, 44, 44, 44, 44, 44, 32, 32, 24, 40, 28,
        12, 12, 48, 52, 52, 52, 48, 52, 52, 52, 48, 52, 52, 52, 52, 52, 48, 52, 52, 52, 52, 52, 48, 52, 52, 52, 52,
        52, 24, 12, 28, 12, 12, 12, 56, 60, 60, 60, 56, 60, 60, 60, 56, 60, 60, 60, 60, 60, 56, 60, 60, 60, 60, 60,
        56, 60, 60, 60, 60, 60, 24, 12, 28, 12, 0,
    ];
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = if i < 128 {
            ASCII[i]
        } else if i < 192 {
            (i & 1) as u8
        } else {
            2 + (i & 1) as u8
        };
        i += 1;
    }
    t
};

/// Context lookup for the second-to-last byte in UTF-8 mode.
static LUT1: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let c = i as u8;
        t[i] = if i >= 224 {
            2
        } else if i >= 127 || i < 0x21 {
            0
        } else if c.is_ascii_digit() || c.is_ascii_uppercase() {
            2
        } else if c.is_ascii_lowercase() {
            3
        } else {
            1
        };
        i += 1;
    }
    t
};

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    #[test]
    fn tables_match_the_rfc() {
        assert_eq!(crc32(DICTIONARY), 0x5136_cb04);
        assert_eq!(crc32(&LUT0), 0x8e91_efb7);
        assert_eq!(crc32(&LUT1), 0xd01a_32f4);
        let lut2: Vec<u8> = (0..256).map(lut2).collect();
        assert_eq!(crc32(&lut2), 0x0dd7_a0d6);
        let mut blob = Vec::new();
        for (prefix, op, suffix) in transforms::TRANSFORMS {
            blob.extend_from_slice(prefix);
            blob.extend_from_slice(&[0, *op]);
            blob.extend_from_slice(suffix);
            blob.push(0);
        }
        assert_eq!(blob.len(), 648);
        assert_eq!(crc32(&blob), 0x3d96_5f81);
    }

    #[test]
    fn empty_streams() {
        assert_eq!(decompress(&[0x06]).unwrap(), b"");
        assert_eq!(decompress(&[0x3b]).unwrap(), b"");
        assert_eq!(decompress(&[]), Err(Truncated));
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for _ in 0..3000 {
            let len = (next() % 64) as usize;
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let _ = decompress_limited(&data, 1 << 20);
        }
    }

    #[test]
    fn compress_round_trip() {
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"a".to_vec(),
            b"ab".to_vec(),
            b"abc".to_vec(),
            b"abcd".to_vec(),
            b"Hello, Brotli world! Hello, Brotli world! Hello, Brotli world!".to_vec(),
            vec![0x42u8; 4096],
            // All 256 byte values repeated
            (0u8..=255).cycle().take(2048).collect(),
            // Pseudo-random incompressible data (exercises uncompressed fallback)
            {
                let mut s = 0xdead_beefu32;
                (0..1024)
                    .map(|_| {
                        s ^= s << 13;
                        s ^= s >> 17;
                        s ^= s << 5;
                        s as u8
                    })
                    .collect()
            },
            // Multi-block (> 65520 bytes) JSON-like data
            (0..5000).map(|i| format!("{i},")).collect::<String>().into_bytes(),
        ];

        for input in &cases {
            let compressed = compress(input);
            let (decoded, consumed) = decompress_exact(&compressed).expect("valid brotli");
            assert_eq!(consumed, compressed.len());
            assert_eq!(&decoded, input);
        }

        // Verify compressible input actually shrinks
        let json: Vec<u8> = (0..10_000).map(|i| format!("{i},")).collect::<String>().into_bytes();
        let compressed = compress(&json);
        assert!(compressed.len() < json.len(), "expected {} < {}", compressed.len(), json.len());
        assert_eq!(decompress(&compressed).unwrap(), json);

        // Verify streaming push in small chunks
        let mut cs = CompressStream::new();
        let mut streamed = Vec::new();
        for chunk in json.chunks(137) {
            streamed.extend_from_slice(&cs.push(chunk));
        }
        streamed.extend_from_slice(&cs.finish());
        assert_eq!(decompress(&streamed).unwrap(), json);
    }

    #[test]
    fn large_window_decompress() {
        // From WPT compression/decompression-brotli-large-window.tentative.any.js
        let chunk = [17u8, 25, 20, 0, 2, 72, 101, 108, 108, 111, 32, 87, 111, 114, 108, 100, 3];
        let (decoded, consumed) = decompress_exact(&chunk).expect("large window brotli");
        assert_eq!(consumed, chunk.len());
        assert_eq!(decoded, b"Hello World");
    }
}
