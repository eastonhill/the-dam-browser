//! Entropy decoding (ISO/IEC 18181-1 annex C): sets of distributions that
//! are prefix codes (as in Brotli, RFC 7932 section 3.4/3.5) or ANS
//! tables, clustered through a context map, with hybrid integer tokens and
//! optional LZ77 back references.

use super::Result;
use super::bits::{BitReader, BitsOffset, Val};
use crate::ImageError;

fn invalid(what: &'static str) -> ImageError {
    ImageError::Invalid(what)
}

/// `HybridUintConfig`: how a token becomes an integer with extra bits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HybridUint {
    split_exponent: u32,
    split: u32,
    msb_in_token: u32,
    lsb_in_token: u32,
}

fn ceil_log2(x: u32) -> u32 {
    if x <= 1 { 0 } else { 32 - (x - 1).leading_zeros() }
}

impl HybridUint {
    fn read(br: &mut BitReader, log_alpha_size: u32) -> Result<HybridUint> {
        let split_exponent = br.read(ceil_log2(log_alpha_size + 1));
        if split_exponent > log_alpha_size {
            return Err(invalid("JPEG XL: bad hybrid uint split"));
        }
        let (mut msb, mut lsb) = (0, 0);
        if split_exponent != log_alpha_size {
            msb = br.read(ceil_log2(split_exponent + 1));
            if msb > split_exponent {
                return Err(invalid("JPEG XL: bad hybrid uint msb"));
            }
            lsb = br.read(ceil_log2(split_exponent - msb + 1));
            if msb + lsb > split_exponent {
                return Err(invalid("JPEG XL: bad hybrid uint lsb"));
            }
        }
        Ok(HybridUint { split_exponent, split: 1 << split_exponent, msb_in_token: msb, lsb_in_token: lsb })
    }

    #[inline(always)]
    fn value(&self, token: u32, br: &mut BitReader) -> u32 {
        if token < self.split {
            return token;
        }
        let ml = self.msb_in_token + self.lsb_in_token;
        let nbits = self.split_exponent - ml + ((token - self.split) >> ml);
        if nbits > 31 {
            // Malformed: more than 32 bits of value. Read them away.
            br.read(nbits.min(32));
            return u32::MAX;
        }
        let low = token & ((1 << self.lsb_in_token) - 1);
        let t = token >> self.lsb_in_token;
        let high = (t & ((1 << self.msb_in_token) - 1)) | (1 << self.msb_in_token);
        let v = (u64::from(high) << nbits | u64::from(br.read(nbits))) << self.lsb_in_token | u64::from(low);
        v.min(u64::from(u32::MAX)) as u32
    }
}

/// A canonical prefix code: one table lookup for codes up to `ROOT_BITS`,
/// bit by bit beyond.
#[derive(Clone)]
struct Prefix {
    /// (symbol, length) for every `ROOT_BITS`-bit prefix; length 0 when the
    /// code is longer.
    table: Vec<(u16, u8)>,
    /// Single-symbol code: that symbol, no bits.
    single: Option<u16>,
    counts: [u16; 16],
    /// Symbols ordered by (length, value).
    sorted: Vec<u16>,
}

const ROOT_BITS: u32 = 10;

impl Prefix {
    fn single(symbol: u16) -> Prefix {
        Prefix { table: Vec::new(), single: Some(symbol), counts: [0; 16], sorted: Vec::new() }
    }

    /// From code lengths (0 = unused). Incomplete or over-subscribed codes
    /// are refused.
    fn from_lengths(lengths: &[u8]) -> Result<Prefix> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[l as usize] += 1;
        }
        counts[0] = 0;
        let used: usize = counts.iter().map(|&c| c as usize).sum();
        if used == 0 {
            return Err(invalid("JPEG XL: empty prefix code"));
        }
        if used == 1 {
            let sym = lengths.iter().position(|&l| l != 0).unwrap_or(0);
            return Ok(Prefix::single(sym as u16));
        }
        let mut space: i64 = 1 << 15;
        for (l, &c) in counts.iter().enumerate().skip(1) {
            space -= i64::from(c) << (15 - l);
        }
        if space != 0 {
            return Err(invalid("JPEG XL: prefix code is not complete"));
        }
        // Canonical codes: first code of each length.
        let mut next = [0u32; 17];
        let mut code = 0u32;
        for l in 1..16 {
            code = (code + u32::from(counts[l - 1])) << 1;
            next[l] = code;
        }
        let mut offsets = [0usize; 17];
        for l in 1..16 {
            offsets[l + 1] = offsets[l] + counts[l] as usize;
        }
        let mut sorted = vec![0u16; used];
        let mut table = vec![(0u16, 0u8); 1 << ROOT_BITS];
        for (sym, &l) in lengths.iter().enumerate() {
            if l == 0 {
                continue;
            }
            let l = l as usize;
            sorted[offsets[l]] = sym as u16;
            offsets[l] += 1;
            let c = next[l];
            next[l] += 1;
            if l as u32 <= ROOT_BITS {
                // Codes are read most significant bit first.
                let rev = c.reverse_bits() >> (32 - l);
                let step = 1 << l;
                let mut i = rev as usize;
                while i < table.len() {
                    table[i] = (sym as u16, l as u8);
                    i += step;
                }
            }
        }
        Ok(Prefix { table, single: None, counts, sorted })
    }

    #[inline(always)]
    fn decode(&self, br: &mut BitReader) -> u32 {
        if let Some(s) = self.single {
            return u32::from(s);
        }
        br.refill();
        let (sym, len) = self.table[br.peek(ROOT_BITS) as usize];
        if len != 0 {
            br.consume(u32::from(len));
            return u32::from(sym);
        }
        self.decode_slow(br)
    }

    #[cold]
    fn decode_slow(&self, br: &mut BitReader) -> u32 {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for l in 1..16 {
            code |= br.read(1) as i32;
            let count = i32::from(self.counts[l]);
            if code - count < first {
                return u32::from(self.sorted[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        0
    }

    /// RFC 7932 section 3.4 (simple) and 3.5 (complex) prefix codes.
    fn read(br: &mut BitReader, alphabet_size: usize) -> Result<Prefix> {
        let hskip = br.read(2);
        if hskip == 1 {
            let alphabet_bits = ceil_log2(alphabet_size as u32);
            let nsym = br.read(2) as usize + 1;
            let mut syms = [0u16; 4];
            for s in syms.iter_mut().take(nsym) {
                let v = br.read(alphabet_bits) as usize;
                if v >= alphabet_size {
                    return Err(invalid("JPEG XL: prefix symbol out of range"));
                }
                *s = v as u16;
            }
            let mut lengths = vec![0u8; alphabet_size];
            match nsym {
                1 => return Ok(Prefix::single(syms[0])),
                2 => {
                    lengths[syms[0] as usize] = 1;
                    lengths[syms[1] as usize] = 1;
                }
                3 => {
                    lengths[syms[0] as usize] = 1;
                    lengths[syms[1] as usize] = 2;
                    lengths[syms[2] as usize] = 2;
                }
                _ => {
                    if br.bit() {
                        lengths[syms[0] as usize] = 1;
                        lengths[syms[1] as usize] = 2;
                        lengths[syms[2] as usize] = 3;
                        lengths[syms[3] as usize] = 3;
                    } else {
                        for s in syms {
                            lengths[s as usize] = 2;
                        }
                    }
                }
            }
            // Repeated symbols make the code invalid.
            let mut seen = syms[..nsym].to_vec();
            seen.sort_unstable();
            seen.dedup();
            if seen.len() != nsym {
                return Err(invalid("JPEG XL: repeated prefix symbol"));
            }
            return Prefix::from_lengths(&lengths);
        }
        // Complex code: first the code lengths of the code length alphabet.
        const ORDER: [usize; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        const VLC_LEN: [u8; 16] = [2, 2, 2, 3, 2, 2, 2, 4, 2, 2, 2, 3, 2, 2, 2, 4];
        const VLC_VAL: [u8; 16] = [0, 4, 3, 2, 0, 4, 3, 1, 0, 4, 3, 2, 0, 4, 3, 5];
        let mut cl_lengths = [0u8; 18];
        let mut space = 32i32;
        let mut num_codes = 0;
        for &o in &ORDER[hskip as usize..] {
            br.refill();
            let p = br.peek(4) as usize;
            br.consume(u32::from(VLC_LEN[p]));
            let v = VLC_VAL[p];
            cl_lengths[o] = v;
            if v != 0 {
                space -= 32 >> v;
                num_codes += 1;
                if space <= 0 {
                    break;
                }
            }
        }
        if !(num_codes == 1 || space == 0) {
            return Err(invalid("JPEG XL: bad code length code"));
        }
        let cl = Prefix::from_lengths(&cl_lengths)?;
        let mut lengths = vec![0u8; alphabet_size];
        let mut sym = 0usize;
        let mut prev_len = 8u8;
        let mut repeat = 0usize;
        let mut repeat_len = 0u8;
        let mut space = 1i32 << 15;
        while sym < alphabet_size && space > 0 {
            if br.overrun() {
                return Err(ImageError::Truncated);
            }
            let code_len = cl.decode(br) as u8;
            if code_len < 16 {
                repeat = 0;
                lengths[sym] = code_len;
                sym += 1;
                if code_len != 0 {
                    prev_len = code_len;
                    space -= 32768 >> code_len;
                }
            } else {
                let extra_bits = if code_len == 16 { 2 } else { 3 };
                let new_len = if code_len == 16 { prev_len } else { 0 };
                if repeat_len != new_len {
                    repeat = 0;
                    repeat_len = new_len;
                }
                let old_repeat = repeat;
                if repeat > 0 {
                    repeat = (repeat - 2) << extra_bits;
                }
                repeat += br.read(extra_bits) as usize + 3;
                let delta = repeat - old_repeat;
                if sym + delta > alphabet_size {
                    return Err(invalid("JPEG XL: prefix code length repeat too long"));
                }
                for l in &mut lengths[sym..sym + delta] {
                    *l = repeat_len;
                }
                sym += delta;
                if repeat_len != 0 {
                    space -= (delta as i32) * (32768 >> repeat_len);
                }
            }
        }
        if space != 0 {
            return Err(invalid("JPEG XL: prefix code is not complete"));
        }
        Prefix::from_lengths(&lengths)
    }
}

/// One alias table bucket (C.2.? "alias mapping").
#[derive(Clone, Copy, Default)]
struct Bucket {
    cutoff: u16,
    /// Symbol for positions at or past the cutoff.
    right: u16,
    /// Added to the position for those.
    offset: i32,
    freq_left: u16,
    freq_right: u16,
}

#[derive(Clone)]
struct Ans {
    buckets: Vec<Bucket>,
    log_bucket: u32,
}

const ANS_LOG_TAB: u32 = 12;
const ANS_TAB: u32 = 1 << ANS_LOG_TAB;

fn read_u8(br: &mut BitReader) -> u32 {
    if br.bit() {
        let n = br.read(3);
        (1 << n) + br.read(n)
    } else {
        0
    }
}

impl Ans {
    /// Read one distribution of the given alphabet bits.
    fn read(br: &mut BitReader, log_alpha_size: u32) -> Result<Ans> {
        let table_size = 1usize << log_alpha_size;
        let mut d = vec![0u32; table_size];
        if br.bit() {
            if br.bit() {
                let v1 = read_u8(br) as usize;
                let v2 = read_u8(br) as usize;
                if v1 >= table_size || v2 >= table_size || v1 == v2 {
                    return Err(invalid("JPEG XL: bad simple ANS distribution"));
                }
                d[v1] = br.read(ANS_LOG_TAB);
                d[v2] = ANS_TAB - d[v1];
            } else {
                let x = read_u8(br) as usize;
                if x >= table_size {
                    return Err(invalid("JPEG XL: bad simple ANS distribution"));
                }
                d[x] = ANS_TAB;
            }
        } else if br.bit() {
            let size = read_u8(br) as usize + 1;
            if size > table_size {
                return Err(invalid("JPEG XL: flat ANS distribution too large"));
            }
            for (i, v) in d.iter_mut().take(size).enumerate() {
                *v = ANS_TAB / size as u32 + u32::from(i < (ANS_TAB as usize % size));
            }
        } else {
            let mut len = 0;
            while len < 3 {
                if !br.bit() {
                    break;
                }
                len += 1;
            }
            let shift = (br.read(len) | (1 << len)) - 1;
            if shift > 13 {
                return Err(invalid("JPEG XL: bad ANS shift"));
            }
            let alphabet_size = read_u8(br) as usize + 3;
            if alphabet_size > table_size {
                return Err(invalid("JPEG XL: ANS alphabet too large"));
            }
            // Log counts through a fixed prefix code (7 bits at most).
            const LOGCOUNT: [(u8, u8); 14] =
                [(5, 17), (4, 11), (4, 15), (4, 3), (4, 9), (4, 7), (3, 4), (3, 2), (3, 5), (3, 6), (3, 0), (6, 33), (7, 1), (7, 65)];
            let mut lut = [(0u8, 0u8); 128];
            for (value, &(len, code)) in LOGCOUNT.iter().enumerate() {
                let mut i = code as usize;
                while i < 128 {
                    lut[i] = (len, value as u8);
                    i += 1 << len;
                }
            }
            let mut logcounts = vec![0u8; alphabet_size];
            let mut same = vec![0usize; alphabet_size];
            let mut omit_log = -1i32;
            let mut omit_pos = -1i32;
            let mut i = 0;
            while i < alphabet_size {
                br.refill();
                let (l, v) = lut[br.peek(7) as usize];
                br.consume(u32::from(l));
                logcounts[i] = v;
                if v == 13 {
                    let rle = read_u8(br) as usize;
                    same[i] = rle + 5;
                    i += rle + 4;
                    continue;
                }
                if i32::from(v) > omit_log {
                    omit_log = i32::from(v);
                    omit_pos = i as i32;
                }
                i += 1;
            }
            if i > alphabet_size {
                return Err(invalid("JPEG XL: ANS run past the alphabet"));
            }
            if omit_pos < 0 {
                return Err(invalid("JPEG XL: ANS distribution without counts"));
            }
            let omit_pos = omit_pos as usize;
            if omit_pos + 1 < alphabet_size && logcounts[omit_pos + 1] == 13 {
                return Err(invalid("JPEG XL: bad ANS run"));
            }
            let mut total = 0u32;
            let mut numsame = 0usize;
            let mut prev = 0u32;
            for i in 0..alphabet_size {
                if same[i] != 0 {
                    numsame = same[i] - 1;
                    prev = if i > 0 { d[i - 1] } else { 0 };
                }
                if numsame > 0 {
                    d[i] = prev;
                    numsame -= 1;
                } else {
                    let code = u32::from(logcounts[i]);
                    if i == omit_pos || code == 0 {
                        continue;
                    } else if code == 1 {
                        d[i] = 1;
                    } else {
                        let bitcount = (shift as i32 - ((ANS_LOG_TAB as i32 - code as i32 + 1) >> 1)).clamp(0, code as i32 - 1) as u32;
                        d[i] = (1 << (code - 1)) + (br.read(bitcount) << (code - 1 - bitcount));
                    }
                }
                total += d[i];
            }
            if total >= ANS_TAB {
                return Err(invalid("JPEG XL: ANS counts too large"));
            }
            d[omit_pos] = ANS_TAB - total;
        }
        Ok(Ans::alias_table(&d, log_alpha_size))
    }

    fn alias_table(d: &[u32], log_alpha_size: u32) -> Ans {
        let table_size = 1usize << log_alpha_size;
        let log_bucket = ANS_LOG_TAB - log_alpha_size;
        let bucket_size = 1i32 << log_bucket;
        if let Some(s) = d.iter().position(|&v| v == ANS_TAB) {
            // One symbol: decoding it leaves the state as it is.
            let buckets = (0..table_size)
                .map(|i| Bucket {
                    cutoff: 0,
                    right: s as u16,
                    offset: (i << log_bucket) as i32,
                    freq_left: 0,
                    freq_right: ANS_TAB as u16,
                })
                .collect();
            return Ans { buckets, log_bucket };
        }
        let mut cutoffs: Vec<i32> = (0..table_size).map(|i| d.get(i).map_or(0, |&v| v as i32)).collect();
        let mut symbols = vec![0usize; table_size];
        let mut offsets = vec![0i32; table_size];
        let mut underfull = Vec::new();
        let mut overfull = Vec::new();
        for (i, &c) in cutoffs.iter().enumerate() {
            if c > bucket_size {
                overfull.push(i);
            } else if c < bucket_size {
                underfull.push(i);
            }
        }
        while let Some(o) = overfull.pop() {
            let Some(u) = underfull.pop() else { break };
            let by = bucket_size - cutoffs[u];
            cutoffs[o] -= by;
            symbols[u] = o;
            offsets[u] = cutoffs[o];
            if cutoffs[o] < bucket_size {
                underfull.push(o);
            } else if cutoffs[o] > bucket_size {
                overfull.push(o);
            }
        }
        let freq = |s: usize| d.get(s).copied().unwrap_or(0) as u16;
        let buckets = (0..table_size)
            .map(|i| {
                if cutoffs[i] == bucket_size {
                    Bucket { cutoff: bucket_size as u16, right: i as u16, offset: 0, freq_left: freq(i), freq_right: freq(i) }
                } else {
                    Bucket {
                        cutoff: cutoffs[i] as u16,
                        right: symbols[i] as u16,
                        offset: offsets[i] - cutoffs[i],
                        freq_left: freq(i),
                        freq_right: freq(symbols[i]),
                    }
                }
            })
            .collect();
        Ans { buckets, log_bucket }
    }
}

#[derive(Clone)]
enum Coding {
    Prefix(Vec<Prefix>),
    Ans(Vec<Ans>),
}

#[derive(Clone, Copy)]
struct Lz77 {
    min_symbol: u32,
    min_length: u32,
    length: HybridUint,
}

/// A set of clustered distributions with their hybrid-uint configurations.
#[derive(Clone)]
pub(crate) struct Histograms {
    lz77: Option<Lz77>,
    context_map: Vec<u8>,
    configs: Vec<HybridUint>,
    coding: Coding,
}

/// Distances 1..=120 of LZ77 back references name a nearby (dx, dy) pixel.
const SPECIAL_DISTANCES: [(i8, i8); 120] = [
    (0, 1), (1, 0), (1, 1), (-1, 1), (0, 2), (2, 0), (1, 2), (-1, 2), (2, 1), (-2, 1), (2, 2), (-2, 2),
    (0, 3), (3, 0), (1, 3), (-1, 3), (3, 1), (-3, 1), (2, 3), (-2, 3), (3, 2), (-3, 2), (0, 4), (4, 0),
    (1, 4), (-1, 4), (4, 1), (-4, 1), (3, 3), (-3, 3), (2, 4), (-2, 4), (4, 2), (-4, 2), (0, 5), (3, 4),
    (-3, 4), (4, 3), (-4, 3), (5, 0), (1, 5), (-1, 5), (5, 1), (-5, 1), (2, 5), (-2, 5), (5, 2), (-5, 2),
    (4, 4), (-4, 4), (3, 5), (-3, 5), (5, 3), (-5, 3), (0, 6), (6, 0), (1, 6), (-1, 6), (6, 1), (-6, 1),
    (2, 6), (-2, 6), (6, 2), (-6, 2), (4, 5), (-4, 5), (5, 4), (-5, 4), (3, 6), (-3, 6), (6, 3), (-6, 3),
    (0, 7), (7, 0), (1, 7), (-1, 7), (5, 5), (-5, 5), (7, 1), (-7, 1), (4, 6), (-4, 6), (6, 4), (-6, 4),
    (2, 7), (-2, 7), (7, 2), (-7, 2), (3, 7), (-3, 7), (7, 3), (-7, 3), (5, 6), (-5, 6), (6, 5), (-6, 5),
    (8, 0), (4, 7), (-4, 7), (7, 4), (-7, 4), (8, 1), (8, 2), (6, 6), (-6, 6), (8, 3), (5, 7), (-5, 7),
    (7, 5), (-7, 5), (8, 4), (6, 7), (-6, 7), (7, 6), (-7, 6), (8, 5), (7, 7), (-7, 7), (8, 6), (8, 7),
];

/// Read a context map of `size` entries; returns the map and the number of
/// clusters.
pub(crate) fn read_context_map(br: &mut BitReader, size: usize) -> Result<(Vec<u8>, usize)> {
    let mut map = vec![0u8; size];
    if br.bit() {
        let bits = br.read(2);
        for m in map.iter_mut() {
            *m = br.read(bits) as u8;
        }
    } else {
        let use_mtf = br.bit();
        let h = Histograms::read(br, 1)?;
        let mut dec = h.decoder(br)?;
        for m in map.iter_mut() {
            let v = dec.read(br, 0);
            if v > 255 {
                return Err(invalid("JPEG XL: context map entry too large"));
            }
            *m = v as u8;
        }
        dec.check_final()?;
        if use_mtf {
            let mut mtf: [u8; 256] = std::array::from_fn(|i| i as u8);
            for m in map.iter_mut() {
                let index = *m as usize;
                let value = mtf[index];
                mtf.copy_within(0..index, 1);
                mtf[0] = value;
                *m = value;
            }
        }
    }
    br.check()?;
    let clusters = map.iter().map(|&m| m as usize + 1).max().unwrap_or(1);
    Ok((map, clusters))
}

impl Histograms {
    /// Read the distributions for `num_contexts` contexts.
    pub(crate) fn read(br: &mut BitReader, num_contexts: usize) -> Result<Histograms> {
        let mut num_contexts = num_contexts;
        let lz77 = if br.bit() {
            let min_symbol = br.u32([Val(224), Val(512), Val(4096), BitsOffset(15, 8)]);
            let min_length = br.u32([Val(3), Val(4), BitsOffset(2, 5), BitsOffset(8, 9)]);
            let length = HybridUint::read(br, 8)?;
            num_contexts += 1;
            Some(Lz77 { min_symbol, min_length, length })
        } else {
            None
        };
        let (context_map, clusters) =
            if num_contexts > 1 { read_context_map(br, num_contexts)? } else { (vec![0u8; num_contexts], 1) };
        let use_prefix = br.bit();
        let log_alpha_size = if use_prefix { 15 } else { 5 + br.read(2) };
        let configs = (0..clusters).map(|_| HybridUint::read(br, log_alpha_size)).collect::<Result<Vec<_>>>()?;
        let coding = if use_prefix {
            let mut sizes = Vec::with_capacity(clusters);
            for _ in 0..clusters {
                let size = if br.bit() {
                    let n = br.read(4);
                    1 + (1 << n) + br.read(n)
                } else {
                    1
                };
                if size > 1 << 15 {
                    return Err(invalid("JPEG XL: prefix alphabet too large"));
                }
                sizes.push(size as usize);
            }
            let mut codes = Vec::with_capacity(clusters);
            for size in sizes {
                codes.push(if size <= 1 { Prefix::single(0) } else { Prefix::read(br, size)? });
                br.check()?;
            }
            Coding::Prefix(codes)
        } else {
            let mut tables = Vec::with_capacity(clusters);
            for _ in 0..clusters {
                tables.push(Ans::read(br, log_alpha_size)?);
                br.check()?;
            }
            Coding::Ans(tables)
        };
        br.check()?;
        if std::env::var_os("SLOP_DEBUG_JXL").is_some() {
            eprintln!(
                "histograms: {} contexts, {} clusters, lz77 {:?}, prefix {}, configs {:?}",
                context_map.len(),
                configs.len(),
                lz77.map(|l| (l.min_symbol, l.min_length, l.length.split_exponent, l.length.msb_in_token, l.length.lsb_in_token)),
                matches!(coding, Coding::Prefix(_)),
                configs.iter().map(|c| (c.split_exponent, c.msb_in_token, c.lsb_in_token)).collect::<Vec<_>>()
            );
        }
        Ok(Histograms { lz77, context_map, configs, coding })
    }

    /// Start decoding symbols (reads the initial ANS state).
    pub(crate) fn decoder(&self, br: &mut BitReader) -> Result<Decoder<'_>> {
        let state = match self.coding {
            Coding::Ans(_) => br.read(32),
            Coding::Prefix(_) => 0,
        };
        br.check()?;
        Ok(Decoder {
            h: self,
            state,
            window: Vec::new(),
            num_to_copy: 0,
            copy_pos: 0,
            num_decoded: 0,
            dist_multiplier: 0,
        })
    }

    /// Whether every context maps to one single-symbol distribution with no
    /// extra bits (then every value is the same and no bits are read).
    pub(crate) fn single_value(&self, ctx: usize) -> Option<u32> {
        if self.lz77.is_some() {
            return None;
        }
        let cluster = self.context_map[ctx] as usize;
        let token = match &self.coding {
            Coding::Prefix(codes) => u32::from(codes[cluster].single?),
            Coding::Ans(tables) => {
                let t = &tables[cluster];
                let b = t.buckets[0];
                // A single symbol owns all of the table.
                if b.freq_left as u32 == ANS_TAB {
                    0
                } else if b.freq_right as u32 == ANS_TAB && b.cutoff == 0 {
                    u32::from(b.right)
                } else {
                    return None;
                }
            }
        };
        let c = &self.configs[cluster];
        if token < c.split { Some(token) } else { None }
    }
}

const WINDOW: usize = 1 << 20;

/// Decodes symbols with a set of distributions.
pub(crate) struct Decoder<'h> {
    h: &'h Histograms,
    state: u32,
    window: Vec<u32>,
    num_to_copy: u32,
    copy_pos: usize,
    num_decoded: usize,
    dist_multiplier: u32,
}

impl Decoder<'_> {
    pub(crate) fn set_dist_multiplier(&mut self, m: u32) {
        self.dist_multiplier = m;
    }

    #[inline(always)]
    fn symbol(&mut self, br: &mut BitReader, cluster: usize) -> u32 {
        match &self.h.coding {
            Coding::Prefix(codes) => codes[cluster].decode(br),
            Coding::Ans(tables) => {
                let t = &tables[cluster];
                let res = self.state & (ANS_TAB - 1);
                let b = t.buckets[(res >> t.log_bucket) as usize];
                let pos = res & ((1 << t.log_bucket) - 1);
                let (sym, offset, freq) = if pos >= u32::from(b.cutoff) {
                    (u32::from(b.right), (b.offset + pos as i32) as u32, u32::from(b.freq_right))
                } else {
                    (res >> t.log_bucket, pos, u32::from(b.freq_left))
                };
                self.state = freq.wrapping_mul(self.state >> ANS_LOG_TAB).wrapping_add(offset);
                if self.state < 1 << 16 {
                    self.state = (self.state << 16) | br.read(16);
                }
                sym
            }
        }
    }

    /// Decode one integer in context `ctx`.
    #[inline(always)]
    pub(crate) fn read(&mut self, br: &mut BitReader, ctx: usize) -> u32 {
        if self.h.lz77.is_none() {
            let cluster = self.h.context_map[ctx] as usize;
            let token = self.symbol(br, cluster);
            return self.h.configs[cluster].value(token, br);
        }
        self.read_lz77(br, ctx)
    }

    fn read_lz77(&mut self, br: &mut BitReader, ctx: usize) -> u32 {
        let lz = self.h.lz77.unwrap();
        if self.num_to_copy == 0 {
            let cluster = self.h.context_map[ctx] as usize;
            let token = self.symbol(br, cluster);
            if token < lz.min_symbol {
                let v = self.h.configs[cluster].value(token, br);
                self.push(v);
                return v;
            }
            let len = lz.length.value(token - lz.min_symbol, br).saturating_add(lz.min_length);
            let dctx = *self.h.context_map.last().unwrap() as usize;
            let dtoken = self.symbol(br, dctx);
            let mut distance = self.h.configs[dctx].value(dtoken, br) as usize;
            if self.dist_multiplier == 0 {
                distance += 1;
            } else if distance >= 120 {
                distance -= 119;
            } else {
                let (dx, dy) = SPECIAL_DISTANCES[distance];
                distance = (i64::from(dx) + i64::from(self.dist_multiplier) * i64::from(dy)).max(1) as usize;
            }
            distance = distance.min(self.num_decoded).min(WINDOW);
            if distance == 0 {
                // A copy before anything was decoded: zeros.
                self.num_to_copy = len;
                self.copy_pos = usize::MAX;
            } else {
                self.num_to_copy = len;
                self.copy_pos = self.num_decoded - distance;
            }
            if self.num_to_copy == 0 {
                return self.read_lz77(br, ctx);
            }
        }
        self.num_to_copy -= 1;
        let v = if self.copy_pos == usize::MAX {
            0
        } else {
            let v = self.window[self.copy_pos % WINDOW];
            self.copy_pos += 1;
            v
        };
        self.push(v);
        v
    }

    #[inline]
    fn push(&mut self, v: u32) {
        if self.window.len() < WINDOW {
            self.window.push(v);
        } else {
            self.window[self.num_decoded % WINDOW] = v;
        }
        self.num_decoded += 1;
    }

    /// The ANS state must end where the encoder started.
    pub(crate) fn check_final(&self) -> Result<()> {
        match self.h.coding {
            Coding::Ans(_) if self.state != 0x130000 => {
                if std::env::var_os("SLOP_DEBUG_JXL").is_some() {
                    eprintln!("ANS final state {:x}
{}", self.state, std::backtrace::Backtrace::force_capture());
                }
                Err(invalid("JPEG XL: ANS stream does not end cleanly"))
            }
            _ => Ok(()),
        }
    }
}
