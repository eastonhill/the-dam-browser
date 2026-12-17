//! The DEFLATE compressor (RFC 1951).
//!
//! LZ77 with hash chains over a 32 KiB window, greedy parsing at levels 1-3
//! and lazy matching (zlib's `deflate_slow` strategy) at levels 4-9. Tokens
//! are collected into blocks of up to `BLOCK_TOKENS` symbols; each block is
//! written with whichever of dynamic Huffman (section 3.2.7), fixed Huffman
//! (3.2.6) or stored (3.2.4) coding is smallest. Dynamic codes are
//! length-limited Huffman codes (15 bits, 7 for the code-length code) and the
//! code lengths are run-length coded with symbols 16/17/18.

use crate::{adler32, crc32};

pub(crate) const WINDOW: usize = 32768;
pub(crate) const WMASK: usize = WINDOW - 1;
pub(crate) const HASH_BITS: u32 = 15;
pub(crate) const MIN_MATCH: usize = 3;
pub(crate) const MAX_MATCH: usize = 258;
/// Length-3 matches further back than this cost more than three literals.
const TOO_FAR: usize = 4096;
pub(crate) const NONE: u32 = u32::MAX;
/// Symbols per block before the block is closed and a new code is chosen.
pub(crate) const BLOCK_TOKENS: usize = 1 << 15;

/// The level used by [`deflate_compress`] and [`zlib_compress`].
pub const DEFAULT_LEVEL: u8 = 6;

/// Per-level matcher parameters, as in zlib's `configuration_table`.
#[derive(Clone, Copy)]
pub(crate) struct Config {
    /// Lazy levels: do not look for a better match once one this long is found.
    /// Greedy levels: ignored.
    pub(crate) max_lazy: usize,
    /// Quarter the chain search when the previous match is at least this long.
    pub(crate) good: usize,
    /// Stop searching once a match this long is found.
    pub(crate) nice: usize,
    pub(crate) max_chain: usize,
    pub(crate) lazy: bool,
}

pub(crate) fn config(level: u8) -> Config {
    let c = |max_lazy, good, nice, max_chain, lazy| Config { max_lazy, good, nice, max_chain, lazy };
    match level {
        0 | 1 => c(0, 4, 8, 4, false),
        2 => c(0, 4, 16, 8, false),
        3 => c(0, 4, 32, 32, false),
        4 => c(4, 4, 16, 16, true),
        5 => c(16, 8, 32, 32, true),
        6 => c(16, 8, 128, 128, true),
        7 => c(32, 8, 128, 256, true),
        8 => c(128, 32, 258, 1024, true),
        _ => c(258, 32, 258, 4096, true),
    }
}

// ---------------------------------------------------------------------------
// Bit output.

/// LSB-first bit writer.
pub(crate) struct BitWriter {
    pub(crate) out: Vec<u8>,
    pub(crate) buf: u64,
    pub(crate) nbits: u32,
}

impl BitWriter {
    #[inline]
    pub(crate) fn put(&mut self, value: u32, n: u32) {
        self.buf |= u64::from(value) << self.nbits;
        self.nbits += n;
        if self.nbits >= 32 {
            self.out.extend_from_slice(&(self.buf as u32).to_le_bytes());
            self.buf >>= 32;
            self.nbits -= 32;
        }
    }

    /// Pad with zero bits to a byte boundary.
    pub(crate) fn align(&mut self) {
        while self.nbits > 0 {
            self.out.push(self.buf as u8);
            self.buf >>= 8;
            self.nbits = self.nbits.saturating_sub(8);
        }
        self.buf = 0;
    }

    fn finish(mut self) -> Vec<u8> {
        self.align();
        self.out
    }
}

/// `(symbol, base length, extra bits)` for a match length 3..=258.
pub(crate) fn length_code(len: usize) -> (u32, usize, u32) {
    if len == 258 {
        return (285, 258, 0);
    }
    let l = len - 3;
    if l < 8 {
        return (257 + l as u32, len, 0);
    }
    // Each group of four codes shares an extra-bit count.
    let extra = usize::BITS - 1 - l.leading_zeros() - 2;
    let idx = (l >> extra) & 3;
    (261 + extra * 4 + idx as u32, 3 + ((4 + idx) << extra), extra)
}

/// `(symbol, base distance, extra bits)` for a distance 1..=32768.
pub(crate) fn distance_code(dist: usize) -> (u32, usize, u32) {
    let d = dist - 1;
    if d < 4 {
        return (d as u32, dist, 0);
    }
    let extra = usize::BITS - 1 - d.leading_zeros() - 1;
    let idx = (d >> extra) & 1;
    (2 + extra * 2 + idx as u32, 1 + ((2 + idx) << extra), extra)
}

// ---------------------------------------------------------------------------
// Huffman code construction.

/// Optimal code lengths for `freqs`, limited to `max_bits`. When the plain
/// Huffman tree is too deep the frequencies are halved (keeping every used
/// symbol at least 1) and the tree rebuilt, which converges quickly and keeps
/// the code complete. A single used symbol gets length 1.
pub(crate) fn huffman_lengths(freqs: &[u32], max_bits: u8) -> Vec<u8> {
    let mut f = freqs.to_vec();
    loop {
        let lens = build_lengths(&f);
        if lens.iter().all(|&l| l <= max_bits) {
            return lens;
        }
        for x in f.iter_mut().filter(|x| **x > 0) {
            *x = x.div_ceil(2);
        }
    }
}

fn build_lengths(freqs: &[u32]) -> Vec<u8> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let mut lens = vec![0u8; freqs.len()];
    let used: Vec<usize> = (0..freqs.len()).filter(|&i| freqs[i] > 0).collect();
    match used.len() {
        0 => return lens,
        1 => {
            lens[used[0]] = 1;
            return lens;
        }
        _ => {}
    }
    // Nodes 0..used.len() are leaves; parents are appended.
    let mut parent: Vec<usize> = vec![usize::MAX; used.len()];
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> =
        used.iter().enumerate().map(|(n, &s)| Reverse((u64::from(freqs[s]), n))).collect();
    while heap.len() > 1 {
        let Reverse((fa, a)) = heap.pop().unwrap();
        let Reverse((fb, b)) = heap.pop().unwrap();
        let node = parent.len();
        parent.push(usize::MAX);
        parent[a] = node;
        parent[b] = node;
        heap.push(Reverse((fa + fb, node)));
    }
    // Depths: parents always have higher indices, so walk from the root down.
    let mut depth = vec![0u8; parent.len()];
    for n in (0..parent.len()).rev() {
        if parent[n] != usize::MAX {
            depth[n] = depth[parent[n]].saturating_add(1);
        }
    }
    for (n, &s) in used.iter().enumerate() {
        lens[s] = depth[n];
    }
    lens
}

/// Canonical codes (section 3.2.2), returned bit-reversed for LSB-first output.
pub(crate) fn canonical_codes(lens: &[u8]) -> Vec<u32> {
    let mut count = [0u32; 16];
    for &l in lens {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut next = [0u32; 16];
    let mut code = 0;
    for bits in 1..16 {
        code = (code + count[bits - 1]) << 1;
        next[bits] = code;
    }
    lens.iter()
        .map(|&l| {
            if l == 0 {
                return 0;
            }
            let c = next[l as usize];
            next[l as usize] += 1;
            c.reverse_bits() >> (32 - u32::from(l))
        })
        .collect()
}

pub(crate) const CLEN_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// Run-length code the concatenated literal and distance code lengths as
/// `(symbol, extra value)` pairs (section 3.2.7).
pub(crate) fn rle_lengths(lens: &[u8]) -> Vec<(u8, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lens.len() {
        let v = lens[i];
        let mut run = lens[i..].iter().take_while(|&&x| x == v).count();
        i += run;
        if v == 0 {
            while run >= 11 {
                let r = run.min(138);
                out.push((18, (r - 11) as u8));
                run -= r;
            }
            if run >= 3 {
                out.push((17, (run - 3) as u8));
                run = 0;
            }
        } else {
            out.push((v, 0));
            run -= 1;
            while run >= 3 {
                let r = run.min(6);
                out.push((16, (r - 3) as u8));
                run -= r;
            }
        }
        out.extend(std::iter::repeat_n((v, 0), run));
    }
    out
}

pub(crate) fn clen_extra_bits(sym: u8) -> u32 {
    match sym {
        16 => 2,
        17 => 3,
        18 => 7,
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Blocks.

/// One LZ77 token: a literal (`dist == 0`, `len` is the byte) or a match.
#[derive(Clone, Copy)]
struct Token {
    len: u16,
    dist: u16,
}

struct Encoder<'a> {
    data: &'a [u8],
    w: BitWriter,
    tokens: Vec<Token>,
    /// Input range covered by `tokens`.
    block_start: usize,
    covered: usize,
}

pub(crate) fn fixed_lengths() -> (Vec<u8>, Vec<u8>) {
    let mut lit = vec![8u8; 288];
    lit[144..256].fill(9);
    lit[256..280].fill(7);
    (lit, vec![5u8; 30])
}

impl Encoder<'_> {
    #[inline]
    fn literal(&mut self, b: u8) {
        self.tokens.push(Token { len: u16::from(b), dist: 0 });
        self.covered += 1;
        if self.tokens.len() >= BLOCK_TOKENS {
            self.flush(false);
        }
    }

    #[inline]
    fn pair(&mut self, len: usize, dist: usize) {
        self.tokens.push(Token { len: len as u16, dist: dist as u16 });
        self.covered += len;
        if self.tokens.len() >= BLOCK_TOKENS {
            self.flush(false);
        }
    }

    /// Write the pending tokens as one block (or several stored blocks).
    fn flush(&mut self, last: bool) {
        let mut lit_freq = [0u32; 286];
        let mut dist_freq = [0u32; 30];
        let mut extra_bits = 0u64;
        for t in &self.tokens {
            if t.dist == 0 {
                lit_freq[t.len as usize] += 1;
            } else {
                let (ls, _, le) = length_code(t.len as usize);
                let (ds, _, de) = distance_code(t.dist as usize);
                lit_freq[ls as usize] += 1;
                dist_freq[ds as usize] += 1;
                extra_bits += u64::from(le + de);
            }
        }
        lit_freq[256] = 1;

        // Dynamic code and its header.
        let lit_lens = huffman_lengths(&lit_freq, 15);
        let mut dist_lens = huffman_lengths(&dist_freq, 15);
        if dist_lens.iter().all(|&l| l == 0) {
            // A block without matches still describes one distance code.
            dist_lens[0] = 1;
        }
        let hlit = 257.max(lit_lens.iter().rposition(|&l| l != 0).map_or(0, |p| p + 1));
        let hdist = 1.max(dist_lens.iter().rposition(|&l| l != 0).map_or(0, |p| p + 1));
        let mut all = lit_lens[..hlit].to_vec();
        all.extend_from_slice(&dist_lens[..hdist]);
        let rle = rle_lengths(&all);
        let mut clen_freq = [0u32; 19];
        for &(s, _) in &rle {
            clen_freq[s as usize] += 1;
        }
        let clen_lens = huffman_lengths(&clen_freq, 7);
        let hclen = 4.max(CLEN_ORDER.iter().rposition(|&i| clen_lens[i] != 0).map_or(0, |p| p + 1));

        let cost = |lit: &[u8], dist: &[u8]| -> u64 {
            let mut bits = extra_bits;
            for (f, &l) in lit_freq.iter().zip(lit) {
                bits += u64::from(*f) * u64::from(l);
            }
            for (f, &l) in dist_freq.iter().zip(dist) {
                bits += u64::from(*f) * u64::from(l);
            }
            bits
        };
        let header_bits: u64 = 14
            + 3 * hclen as u64
            + rle.iter().map(|&(s, _)| u64::from(clen_lens[s as usize]) + u64::from(clen_extra_bits(s))).sum::<u64>();
        let dynamic_bits = 3 + header_bits + cost(&lit_lens, &dist_lens);
        let (fixed_lit, fixed_dist) = fixed_lengths();
        let fixed_bits = 3 + cost(&fixed_lit, &fixed_dist);
        let raw = &self.data[self.block_start..self.covered];
        let stored_bits = (raw.len() as u64 + 5 * raw.len().div_ceil(0xffff).max(1) as u64) * 8 + 7;

        let final_bit = u32::from(last);
        if stored_bits < dynamic_bits.min(fixed_bits) {
            self.stored(last);
        } else if fixed_bits <= dynamic_bits {
            self.w.put(final_bit | 1 << 1, 3);
            self.write_tokens(&fixed_lit, &fixed_dist);
        } else {
            self.w.put(final_bit | 2 << 1, 3);
            self.w.put((hlit - 257) as u32, 5);
            self.w.put((hdist - 1) as u32, 5);
            self.w.put((hclen - 4) as u32, 4);
            for &i in &CLEN_ORDER[..hclen] {
                self.w.put(u32::from(clen_lens[i]), 3);
            }
            let clen_codes = canonical_codes(&clen_lens);
            for &(s, extra) in &rle {
                self.w.put(clen_codes[s as usize], u32::from(clen_lens[s as usize]));
                self.w.put(u32::from(extra), clen_extra_bits(s));
            }
            self.write_tokens(&lit_lens, &dist_lens);
        }
        self.tokens.clear();
        self.block_start = self.covered;
    }

    fn write_tokens(&mut self, lit_lens: &[u8], dist_lens: &[u8]) {
        let lit_codes = canonical_codes(lit_lens);
        let dist_codes = canonical_codes(dist_lens);
        let w = &mut self.w;
        for t in &self.tokens {
            if t.dist == 0 {
                let s = t.len as usize;
                w.put(lit_codes[s], u32::from(lit_lens[s]));
            } else {
                let (ls, lbase, le) = length_code(t.len as usize);
                w.put(lit_codes[ls as usize], u32::from(lit_lens[ls as usize]));
                w.put((t.len as usize - lbase) as u32, le);
                let (ds, dbase, de) = distance_code(t.dist as usize);
                w.put(dist_codes[ds as usize], u32::from(dist_lens[ds as usize]));
                w.put((t.dist as usize - dbase) as u32, de);
            }
        }
        w.put(lit_codes[256], u32::from(lit_lens[256]));
    }

    fn stored(&mut self, last: bool) {
        let raw = &self.data[self.block_start..self.covered];
        let mut chunks = raw.chunks(0xffff).peekable();
        if chunks.peek().is_none() {
            self.w.put(u32::from(last), 3);
            self.w.align();
            self.w.out.extend_from_slice(&[0, 0, 0xff, 0xff]);
            return;
        }
        while let Some(chunk) = chunks.next() {
            let is_last = last && chunks.peek().is_none();
            self.w.put(u32::from(is_last), 3);
            self.w.align();
            let len = chunk.len() as u16;
            self.w.out.extend_from_slice(&len.to_le_bytes());
            self.w.out.extend_from_slice(&(!len).to_le_bytes());
            self.w.out.extend_from_slice(chunk);
        }
    }
}

// ---------------------------------------------------------------------------
// LZ77.

#[inline]
fn hash(data: &[u8], i: usize) -> usize {
    let v = u32::from(data[i]) | u32::from(data[i + 1]) << 8 | u32::from(data[i + 2]) << 16;
    (v.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize
}

/// Length of the common prefix of `data[a..]` and `data[b..]`, at most `max`.
#[inline]
fn match_len(data: &[u8], a: usize, b: usize, max: usize) -> usize {
    let mut n = 0;
    while n + 8 <= max {
        let x = u64::from_le_bytes(data[a + n..a + n + 8].try_into().unwrap());
        let y = u64::from_le_bytes(data[b + n..b + n + 8].try_into().unwrap());
        let diff = x ^ y;
        if diff != 0 {
            return n + (diff.trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    while n < max && data[a + n] == data[b + n] {
        n += 1;
    }
    n
}

pub(crate) struct Matcher {
    pub(crate) head: Vec<u32>,
    pub(crate) prev: Vec<u32>,
}

impl Matcher {
    /// Insert position `i` and return the previous head of its chain.
    #[inline]
    pub(crate) fn insert(&mut self, data: &[u8], i: usize) -> u32 {
        let h = hash(data, i);
        let old = self.head[h];
        self.prev[i & WMASK] = old;
        self.head[h] = i as u32;
        old
    }

    /// Longest match for position `i` starting from chain entry `cand`,
    /// better than `prev_len`. Returns `(len, dist)`; `len < MIN_MATCH` means none.
    pub(crate) fn find(&self, data: &[u8], i: usize, mut cand: u32, prev_len: usize, cfg: &Config) -> (usize, usize) {
        let max = MAX_MATCH.min(data.len() - i);
        if max < MIN_MATCH {
            return (0, 0);
        }
        let mut chain = if prev_len >= cfg.good { cfg.max_chain >> 2 } else { cfg.max_chain };
        let mut best = prev_len.max(MIN_MATCH - 1);
        let mut best_dist = 0;
        let nice = cfg.nice.min(max);
        while cand != NONE && chain > 0 {
            let c = cand as usize;
            if c >= i || i - c > WINDOW {
                break;
            }
            if best < max && data[c + best] == data[i + best] && data[c] == data[i] {
                let len = match_len(data, c, i, max);
                if len > best {
                    best = len;
                    best_dist = i - c;
                    if len >= nice {
                        break;
                    }
                }
            }
            let next = self.prev[c & WMASK];
            if next != NONE && next as usize >= c {
                break;
            }
            cand = next;
            chain -= 1;
        }
        if best_dist == 0 || (best == MIN_MATCH && best_dist > TOO_FAR) {
            return (0, 0);
        }
        (best, best_dist)
    }
}

/// Compress to a raw DEFLATE stream at [`DEFAULT_LEVEL`].
pub fn deflate_compress(data: &[u8]) -> Vec<u8> {
    deflate_compress_level(data, DEFAULT_LEVEL)
}

/// Compress to a raw DEFLATE stream. `level` 0 stores the data uncompressed;
/// 1-3 use fast greedy matching; 4-9 use lazy matching with ever longer
/// searches (values above 9 act as 9).
pub fn deflate_compress_level(data: &[u8], level: u8) -> Vec<u8> {
    let mut enc = Encoder {
        data,
        w: BitWriter { out: Vec::with_capacity(data.len() / 2 + 64), buf: 0, nbits: 0 },
        tokens: Vec::with_capacity(BLOCK_TOKENS.min(data.len() + 1)),
        block_start: 0,
        covered: 0,
    };
    if level == 0 {
        enc.covered = data.len();
        enc.stored(true);
        return enc.w.finish();
    }
    let cfg = config(level);
    let mut m = Matcher { head: vec![NONE; 1 << HASH_BITS], prev: vec![NONE; WINDOW] };
    let n = data.len();
    let can_hash = |i: usize| i + MIN_MATCH <= n;

    if !cfg.lazy {
        let mut i = 0;
        while i < n {
            let (len, dist) = if can_hash(i) {
                let cand = m.insert(data, i);
                m.find(data, i, cand, 0, &cfg)
            } else {
                (0, 0)
            };
            if len >= MIN_MATCH {
                enc.pair(len, dist);
                for j in i + 1..(i + len).min(n.saturating_sub(MIN_MATCH - 1)) {
                    m.insert(data, j);
                }
                i += len;
            } else {
                enc.literal(data[i]);
                i += 1;
            }
        }
    } else {
        let mut i = 0;
        let (mut prev_len, mut prev_dist) = (0usize, 0usize);
        let mut pending = false;
        while i < n {
            let (cur_len, cur_dist) = if can_hash(i) {
                let cand = m.insert(data, i);
                if prev_len < cfg.max_lazy || !pending { m.find(data, i, cand, prev_len, &cfg) } else { (0, 0) }
            } else {
                (0, 0)
            };
            if pending && prev_len >= MIN_MATCH && cur_len <= prev_len {
                // The match found at i-1 is at least as good: take it.
                enc.pair(prev_len, prev_dist);
                let end = i - 1 + prev_len;
                for j in i + 1..end.min(n.saturating_sub(MIN_MATCH - 1)) {
                    m.insert(data, j);
                }
                i = end;
                pending = false;
                prev_len = 0;
                continue;
            }
            if pending {
                enc.literal(data[i - 1]);
            }
            pending = true;
            prev_len = cur_len;
            prev_dist = cur_dist;
            i += 1;
        }
        if pending {
            enc.literal(data[n - 1]);
        }
    }
    enc.flush(true);
    enc.w.finish()
}

/// Compress to a zlib stream (RFC 1950) at [`DEFAULT_LEVEL`].
pub fn zlib_compress(data: &[u8]) -> Vec<u8> {
    zlib_compress_level(data, DEFAULT_LEVEL)
}

/// Compress to a zlib stream (RFC 1950) at the given level (0-9).
pub fn zlib_compress_level(data: &[u8], level: u8) -> Vec<u8> {
    // FLEVEL in the header is informational; these byte pairs pass FCHECK.
    let flg = match level {
        0 | 1 => 0x01,
        2..=5 => 0x5e,
        6 => 0x9c,
        _ => 0xda,
    };
    let mut out = vec![0x78, flg];
    out.extend_from_slice(&deflate_compress_level(data, level));
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

/// Compress to a single-member gzip file (RFC 1952) with no name or mtime.
pub fn gzip_compress(data: &[u8], level: u8) -> Vec<u8> {
    let xfl = match level {
        0 | 1 => 4,
        9.. => 2,
        _ => 0,
    };
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 255];
    out.extend_from_slice(&deflate_compress_level(data, level));
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huffman_lengths_are_complete_and_limited() {
        // Fibonacci frequencies make a maximally deep tree.
        let mut f = vec![0u32; 30];
        let (mut a, mut b) = (1u32, 1u32);
        for x in f.iter_mut() {
            *x = a;
            (a, b) = (b, a.saturating_add(b));
        }
        let lens = huffman_lengths(&f, 15);
        assert!(lens.iter().all(|&l| (1..=15).contains(&l)));
        let kraft: f64 = lens.iter().map(|&l| 0.5f64.powi(i32::from(l))).sum();
        assert!((kraft - 1.0).abs() < 1e-9, "kraft sum {kraft}");
        assert_eq!(huffman_lengths(&[0, 5, 0], 15), vec![0, 1, 0]);
        assert_eq!(huffman_lengths(&[3, 3], 7), vec![1, 1]);
    }

    #[test]
    fn rle_round_trips() {
        let lens: Vec<u8> = [vec![0; 140], vec![8; 10], vec![0; 5], vec![7, 7], vec![0; 2], vec![5; 4]].concat();
        let mut out = Vec::new();
        for (s, e) in rle_lengths(&lens) {
            match s {
                0..=15 => out.push(s),
                16 => {
                    let v = *out.last().unwrap();
                    out.extend(std::iter::repeat_n(v, 3 + e as usize));
                }
                17 => out.extend(std::iter::repeat_n(0, 3 + e as usize)),
                _ => out.extend(std::iter::repeat_n(0, 11 + e as usize)),
            }
        }
        assert_eq!(out, lens);
    }

    #[test]
    fn length_and_distance_codes() {
        assert_eq!(length_code(3), (257, 3, 0));
        assert_eq!(length_code(11), (265, 11, 1));
        assert_eq!(length_code(257), (284, 227, 5));
        assert_eq!(length_code(258), (285, 258, 0));
        assert_eq!(distance_code(1), (0, 1, 0));
        assert_eq!(distance_code(5), (4, 5, 1));
        assert_eq!(distance_code(32768), (29, 24577, 13));
    }
}
