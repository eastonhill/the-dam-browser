//! Incremental (streaming) DEFLATE, zlib, and gzip compression and decompression.
//!
//! [`CompressStream`] and [`DecompressStream`] process arbitrary chunk sizes
//! (down to 1 byte at a time) without buffering the entire stream or restarting
//! from byte 0 on each chunk.

use crate::compress::{
    clen_extra_bits, config, distance_code, fixed_lengths, huffman_lengths, length_code, rle_lengths, BitWriter,
    Config, Matcher, BLOCK_TOKENS, CLEN_ORDER as COMP_CLEN_ORDER, HASH_BITS, MAX_MATCH, MIN_MATCH, NONE, WINDOW,
};
use crate::inflate::{
    Huffman, CLEN_ORDER, DIST_BASE, DIST_BITS, DIST_EXTRA, LEN_BASE, LEN_EXTRA, LIT_BITS, MAX_CODE_LEN,
};
use crate::{adler32_update, crc32, crc32_update, InflateError, DEFAULT_LEVEL, MAX_OUTPUT};

/// Container format for streaming compression and decompression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// RFC 1952 gzip container.
    Gzip,
    /// RFC 1950 zlib container (Web Streams `"deflate"`).
    Zlib,
    /// RFC 1951 raw DEFLATE stream (Web Streams `"deflate-raw"`).
    DeflateRaw,
}

/// Outcome of a streaming decompression step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecompressStatus {
    /// Decoded cleanly (either still expecting more data or cleanly finished).
    Ok,
    /// The compressed stream finished cleanly, but trailing non-stream bytes
    /// were encountered after the end of the stream. Any decoded bytes produced
    /// before the trailing data are still returned so callers can emit them
    /// before reporting the error.
    TrailingGarbage,
}

// ===========================================================================
// Incremental compressor
// ===========================================================================

#[derive(Clone, Copy)]
struct Token {
    len: u16,
    dist: u16,
}

/// Stateful incremental compressor for gzip, zlib, and raw DEFLATE.
pub struct CompressStream {
    format: Format,
    level: u8,
    cfg: Config,
    header_written: bool,
    finished: bool,
    checksum: u32,
    total_in: u32,
    window: Vec<u8>,
    pos: usize,
    block_start: usize,
    covered: usize,
    pending: bool,
    prev_len: usize,
    prev_dist: usize,
    w: BitWriter,
    tokens: Vec<Token>,
    matcher: Matcher,
}

impl CompressStream {
    /// Create a new streaming compressor at [`DEFAULT_LEVEL`].
    pub fn new(format: Format) -> Self {
        Self::with_level(format, DEFAULT_LEVEL)
    }

    /// Create a new streaming compressor at the given level (0-9).
    pub fn with_level(format: Format, level: u8) -> Self {
        let checksum = match format {
            Format::Zlib => 1,
            Format::Gzip | Format::DeflateRaw => 0,
        };
        Self {
            format,
            level,
            cfg: config(level),
            header_written: false,
            finished: false,
            checksum,
            total_in: 0,
            window: Vec::with_capacity(WINDOW * 2),
            pos: 0,
            block_start: 0,
            covered: 0,
            pending: false,
            prev_len: 0,
            prev_dist: 0,
            w: BitWriter { out: Vec::new(), buf: 0, nbits: 0 },
            tokens: Vec::with_capacity(1024),
            matcher: Matcher { head: vec![NONE; 1 << HASH_BITS], prev: vec![NONE; WINDOW] },
        }
    }

    fn write_header(&mut self) {
        if self.header_written {
            return;
        }
        self.header_written = true;
        match self.format {
            Format::Zlib => {
                let flg = match self.level {
                    0 | 1 => 0x01,
                    2..=5 => 0x5e,
                    6 => 0x9c,
                    _ => 0xda,
                };
                self.w.out.extend_from_slice(&[0x78, flg]);
            }
            Format::Gzip => {
                let xfl = match self.level {
                    0 | 1 => 4,
                    9.. => 2,
                    _ => 0,
                };
                self.w.out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 255]);
            }
            Format::DeflateRaw => {}
        }
    }

    /// Feed uncompressed bytes and return any compressed output produced so far.
    pub fn push(&mut self, data: &[u8]) -> Vec<u8> {
        if self.finished || data.is_empty() {
            return Vec::new();
        }
        self.write_header();
        match self.format {
            Format::Zlib => self.checksum = adler32_update(self.checksum, data),
            Format::Gzip => {
                self.checksum = crc32_update(self.checksum, data);
                self.total_in = self.total_in.wrapping_add(data.len() as u32);
            }
            Format::DeflateRaw => {}
        }
        if self.level == 0 {
            for chunk in data.chunks(0xffff) {
                self.w.put(0, 3);
                self.w.align();
                let len = chunk.len() as u16;
                self.w.out.extend_from_slice(&len.to_le_bytes());
                self.w.out.extend_from_slice(&(!len).to_le_bytes());
                self.w.out.extend_from_slice(chunk);
            }
            return std::mem::take(&mut self.w.out);
        }
        for chunk in data.chunks(65536) {
            self.window.extend_from_slice(chunk);
            self.process(false);
        }
        std::mem::take(&mut self.w.out)
    }

    /// Finish the stream, flushing any buffered bytes, the final DEFLATE block,
    /// and the container trailer.
    pub fn finish(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.write_header();
        if self.level == 0 {
            self.w.put(1, 3);
            self.w.align();
            self.w.out.extend_from_slice(&[0, 0, 0xff, 0xff]);
        } else {
            self.process(true);
            if self.pending {
                let b = self.window[self.pos - 1];
                self.emit_literal(b);
                self.pending = false;
            }
            self.flush_block(true);
            self.w.align();
        }
        match self.format {
            Format::Zlib => self.w.out.extend_from_slice(&self.checksum.to_be_bytes()),
            Format::Gzip => {
                self.w.out.extend_from_slice(&self.checksum.to_le_bytes());
                self.w.out.extend_from_slice(&self.total_in.to_le_bytes());
            }
            Format::DeflateRaw => {}
        }
        std::mem::take(&mut self.w.out)
    }

    fn process(&mut self, flush_all: bool) {
        if !self.cfg.lazy {
            while if flush_all { self.pos < self.window.len() } else { self.pos + MAX_MATCH <= self.window.len() } {
                let n = self.window.len();
                let (len, dist) = if self.pos + MIN_MATCH <= n {
                    let cand = self.matcher.insert(&self.window, self.pos);
                    self.matcher.find(&self.window, self.pos, cand, 0, &self.cfg)
                } else {
                    (0, 0)
                };
                if len >= MIN_MATCH {
                    self.emit_pair(len, dist);
                    let n = self.window.len();
                    let end = self.pos + len;
                    for j in self.pos + 1..end.min(n.saturating_sub(MIN_MATCH - 1)) {
                        self.matcher.insert(&self.window, j);
                    }
                    self.pos = end;
                } else {
                    let b = self.window[self.pos];
                    self.emit_literal(b);
                    self.pos += 1;
                }
            }
            return;
        }

        while if flush_all { self.pos < self.window.len() } else { self.pos + MAX_MATCH <= self.window.len() } {
            let n = self.window.len();
            let (cur_len, cur_dist) = if self.pos + MIN_MATCH <= n {
                let cand = self.matcher.insert(&self.window, self.pos);
                if self.prev_len < self.cfg.max_lazy || !self.pending {
                    self.matcher.find(&self.window, self.pos, cand, self.prev_len, &self.cfg)
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            };
            if self.pending && self.prev_len >= MIN_MATCH && cur_len <= self.prev_len {
                let prev_len = self.prev_len;
                let prev_dist = self.prev_dist;
                self.emit_pair(prev_len, prev_dist);
                let n = self.window.len();
                let end = self.pos - 1 + prev_len;
                for j in self.pos + 1..end.min(n.saturating_sub(MIN_MATCH - 1)) {
                    self.matcher.insert(&self.window, j);
                }
                self.pos = end;
                self.pending = false;
                self.prev_len = 0;
                continue;
            }
            if self.pending {
                let b = self.window[self.pos - 1];
                self.emit_literal(b);
            }
            self.pending = true;
            self.prev_len = cur_len;
            self.prev_dist = cur_dist;
            self.pos += 1;
        }
    }

    #[inline]
    fn emit_literal(&mut self, b: u8) {
        self.tokens.push(Token { len: u16::from(b), dist: 0 });
        self.covered += 1;
        if self.tokens.len() >= BLOCK_TOKENS || self.covered >= 65536 {
            self.flush_block(false);
        }
    }

    #[inline]
    fn emit_pair(&mut self, len: usize, dist: usize) {
        self.tokens.push(Token { len: len as u16, dist: dist as u16 });
        self.covered += len;
        if self.tokens.len() >= BLOCK_TOKENS || self.covered >= 65536 {
            self.flush_block(false);
        }
    }

    fn flush_block(&mut self, last: bool) {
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

        let lit_lens = huffman_lengths(&lit_freq, 15);
        let mut dist_lens = huffman_lengths(&dist_freq, 15);
        if dist_lens.iter().all(|&l| l == 0) {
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
        let hclen = 4.max(COMP_CLEN_ORDER.iter().rposition(|&i| clen_lens[i] != 0).map_or(0, |p| p + 1));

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
        let raw_len = self.covered - self.block_start;
        let stored_bits = (raw_len as u64 + 5 * raw_len.div_ceil(0xffff).max(1) as u64) * 8 + 7;

        let final_bit = u32::from(last);
        if stored_bits < dynamic_bits.min(fixed_bits) {
            self.write_stored(last);
        } else if fixed_bits <= dynamic_bits {
            self.w.put(final_bit | 1 << 1, 3);
            self.write_tokens(&fixed_lit, &fixed_dist);
        } else {
            self.w.put(final_bit | 2 << 1, 3);
            self.w.put((hlit - 257) as u32, 5);
            self.w.put((hdist - 1) as u32, 5);
            self.w.put((hclen - 4) as u32, 4);
            for &i in &COMP_CLEN_ORDER[..hclen] {
                self.w.put(u32::from(clen_lens[i]), 3);
            }
            let clen_codes = crate::compress::canonical_codes(&clen_lens);
            for &(s, extra) in &rle {
                self.w.put(clen_codes[s as usize], u32::from(clen_lens[s as usize]));
                self.w.put(u32::from(extra), clen_extra_bits(s));
            }
            self.write_tokens(&lit_lens, &dist_lens);
        }
        self.tokens.clear();
        self.block_start = self.covered;
        if !last {
            self.maybe_slide();
        }
    }

    fn write_tokens(&mut self, lit_lens: &[u8], dist_lens: &[u8]) {
        let lit_codes = crate::compress::canonical_codes(lit_lens);
        let dist_codes = crate::compress::canonical_codes(dist_lens);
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

    fn write_stored(&mut self, last: bool) {
        let raw = &self.window[self.block_start..self.covered];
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

    /// Slide the LZ77 window by a multiple of `WINDOW` so `prev[i & WMASK]`
    /// indices remain aligned without rebuilding the ring buffer.
    fn maybe_slide(&mut self) {
        let safe = self.pos.min(self.block_start);
        if safe < 2 * WINDOW {
            return;
        }
        let slide = ((safe - WINDOW) / WINDOW) * WINDOW;
        if slide == 0 {
            return;
        }
        self.window.drain(..slide);
        self.pos -= slide;
        self.block_start -= slide;
        self.covered -= slide;
        let s32 = slide as u32;
        for h in &mut self.matcher.head {
            if *h != NONE {
                *h = if *h >= s32 { *h - s32 } else { NONE };
            }
        }
        for p in &mut self.matcher.prev {
            if *p != NONE {
                *p = if *p >= s32 { *p - s32 } else { NONE };
            }
        }
    }
}

// ===========================================================================
// Incremental decompressor
// ===========================================================================

enum State {
    ZlibHeader,
    GzipHeader,
    BlockHeader,
    StoredHeader,
    StoredData { rem: usize },
    DynamicHeader,
    DynamicClen { hlit: usize, hdist: usize, hclen: usize, idx: usize, clen_lengths: [u8; 19] },
    DynamicLengths { hlit: usize, hdist: usize, clen: Huffman, lengths: [u8; 286 + 30], idx: usize },
    DecodeLitLen,
    DecodeDist { match_len: usize },
    EndOfBlock,
    ZlibTrailer,
    GzipTrailer,
    GzipAfterMember,
    Done,
    Failed,
}

/// Stateful incremental decompressor for gzip, zlib, and raw DEFLATE.
pub struct DecompressStream {
    format: Format,
    state: State,
    in_buf: Vec<u8>,
    in_pos: usize,
    bit_buf: u64,
    nbits: u32,
    bfinal: bool,
    fixed_built: bool,
    lit: Huffman,
    dist: Huffman,
    /// Up to 32 KiB of sliding history followed by newly decoded bytes starting at `emitted`.
    window: Vec<u8>,
    emitted: usize,
    total_out: usize,
    checksum: u32,
    member_size: u32,
}

impl DecompressStream {
    /// Create a new streaming decompressor for `format`.
    pub fn new(format: Format) -> Self {
        let (state, checksum) = match format {
            Format::Zlib => (State::ZlibHeader, 1),
            Format::Gzip => (State::GzipHeader, 0),
            Format::DeflateRaw => (State::BlockHeader, 0),
        };
        Self {
            format,
            state,
            in_buf: Vec::new(),
            in_pos: 0,
            bit_buf: 0,
            nbits: 0,
            bfinal: false,
            fixed_built: false,
            lit: Huffman::new(LIT_BITS),
            dist: Huffman::new(DIST_BITS),
            window: Vec::with_capacity(WINDOW),
            emitted: 0,
            total_out: 0,
            checksum,
            member_size: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        while self.nbits <= 56 && self.in_pos < self.in_buf.len() {
            self.bit_buf |= u64::from(self.in_buf[self.in_pos]) << self.nbits;
            self.in_pos += 1;
            self.nbits += 8;
        }
    }

    #[inline(always)]
    fn consume_bits(&mut self, n: u32) {
        self.bit_buf >>= n;
        self.nbits -= n;
    }

    /// Return whole unread bytes from `bit_buf` back to `in_buf[in_pos..]` and
    /// drop the remaining partial-byte padding bits.
    fn align(&mut self) {
        self.in_pos -= (self.nbits / 8) as usize;
        self.bit_buf = 0;
        self.nbits = 0;
    }

    /// Compact consumed prefix of `in_buf` while keeping unread whole bytes
    /// currently buffered in `bit_buf` so `align()` can always rewind `in_pos`.
    fn compact_input(&mut self) {
        let keep_from = self.in_pos - (self.nbits / 8) as usize;
        if keep_from >= 4096 || (self.in_pos == self.in_buf.len() && self.nbits == 0 && keep_from > 0) {
            self.in_buf.drain(..keep_from);
            self.in_pos -= keep_from;
        }
    }

    /// Drain newly decoded bytes from `window[emitted..]` into `out`, updating
    /// the running checksum and sliding `window` to retain at most 32 KiB.
    fn flush_window(&mut self, out: &mut Vec<u8>) {
        if self.emitted < self.window.len() {
            let fresh = &self.window[self.emitted..];
            match self.format {
                Format::Zlib => self.checksum = adler32_update(self.checksum, fresh),
                Format::Gzip => {
                    self.checksum = crc32_update(self.checksum, fresh);
                    self.member_size = self.member_size.wrapping_add(fresh.len() as u32);
                }
                Format::DeflateRaw => {}
            }
            out.extend_from_slice(fresh);
            if self.window.len() > WINDOW {
                let drop = self.window.len() - WINDOW;
                self.window.drain(..drop);
            }
            self.emitted = self.window.len();
        }
    }

    /// Push compressed bytes and return any newly decompressed output.
    pub fn push(&mut self, data: &[u8]) -> Result<(Vec<u8>, DecompressStatus), InflateError> {
        if matches!(self.state, State::Failed) {
            return Err(InflateError::InvalidSymbol);
        }
        if !data.is_empty() {
            self.in_buf.extend_from_slice(data);
        }
        let mut out = Vec::new();
        match self.step(&mut out) {
            Ok(status) => {
                self.flush_window(&mut out);
                self.compact_input();
                Ok((out, status))
            }
            Err(e) => {
                self.state = State::Failed;
                Err(e)
            }
        }
    }

    /// Signal end-of-input and verify that the stream completed cleanly.
    pub fn finish(&mut self) -> Result<(Vec<u8>, DecompressStatus), InflateError> {
        if matches!(self.state, State::Failed) {
            return Err(InflateError::InvalidSymbol);
        }
        let mut out = Vec::new();
        let status = match self.step(&mut out) {
            Ok(s) => s,
            Err(e) => {
                self.state = State::Failed;
                return Err(e);
            }
        };
        self.flush_window(&mut out);
        if status == DecompressStatus::TrailingGarbage {
            self.state = State::Failed;
            return Ok((out, DecompressStatus::TrailingGarbage));
        }
        match self.state {
            State::Done | State::GzipAfterMember => {
                if self.in_pos < self.in_buf.len() {
                    self.state = State::Failed;
                    Ok((out, DecompressStatus::TrailingGarbage))
                } else {
                    self.state = State::Done;
                    Ok((out, DecompressStatus::Ok))
                }
            }
            _ => {
                self.state = State::Failed;
                Err(InflateError::Truncated)
            }
        }
    }

    fn step(&mut self, out: &mut Vec<u8>) -> Result<DecompressStatus, InflateError> {
        loop {
            match &mut self.state {
                State::ZlibHeader => {
                    let avail = &self.in_buf[self.in_pos..];
                    if avail.is_empty() {
                        return Ok(DecompressStatus::Ok);
                    }
                    let cmf = avail[0];
                    if cmf & 0x0f != 8 || cmf >> 4 > 7 {
                        return Err(InflateError::BadHeader("not a zlib stream"));
                    }
                    if avail.len() < 2 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let flg = avail[1];
                    if !(u16::from(cmf) << 8 | u16::from(flg)).is_multiple_of(31) {
                        return Err(InflateError::BadHeader("zlib header check failed"));
                    }
                    if flg & 0x20 != 0 {
                        return Err(InflateError::BadHeader("zlib preset dictionary"));
                    }
                    self.in_pos += 2;
                    self.state = State::BlockHeader;
                }
                State::GzipHeader => {
                    let avail = &self.in_buf[self.in_pos..];
                    if avail.is_empty() {
                        return Ok(DecompressStatus::Ok);
                    }
                    if avail[0] != 0x1f {
                        return Err(InflateError::BadHeader("not a gzip file"));
                    }
                    if avail.len() < 2 {
                        return Ok(DecompressStatus::Ok);
                    }
                    if avail[1] != 0x8b {
                        return Err(InflateError::BadHeader("not a gzip file"));
                    }
                    if avail.len() < 3 {
                        return Ok(DecompressStatus::Ok);
                    }
                    if avail[2] != 8 {
                        return Err(InflateError::BadHeader("unknown gzip compression method"));
                    }
                    if avail.len() < 4 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let flags = avail[3];
                    if flags & 0xe0 != 0 {
                        return Err(InflateError::BadHeader("reserved gzip flags set"));
                    }
                    if avail.len() < 10 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let mut pos = 10;
                    if flags & 0x04 != 0 {
                        let Some(len_bytes) = avail.get(pos..pos + 2) else {
                            return Ok(DecompressStatus::Ok);
                        };
                        let xlen = usize::from(u16::from_le_bytes([len_bytes[0], len_bytes[1]]));
                        pos += 2 + xlen;
                        if avail.len() < pos {
                            return Ok(DecompressStatus::Ok);
                        }
                    }
                    for flag in [0x08, 0x10] {
                        if flags & flag != 0 {
                            let Some(s) = avail.get(pos..) else {
                                return Ok(DecompressStatus::Ok);
                            };
                            let Some(nul) = s.iter().position(|&b| b == 0) else {
                                return Ok(DecompressStatus::Ok);
                            };
                            pos += nul + 1;
                        }
                    }
                    if flags & 0x02 != 0 {
                        let Some(stored) = avail.get(pos..pos + 2) else {
                            return Ok(DecompressStatus::Ok);
                        };
                        if u16::from_le_bytes([stored[0], stored[1]]) != crc32(&avail[..pos]) as u16 {
                            return Err(InflateError::BadHeader("gzip header CRC mismatch"));
                        }
                        pos += 2;
                    }
                    self.in_pos += pos;
                    self.checksum = 0;
                    self.member_size = 0;
                    self.window.clear();
                    self.emitted = 0;
                    self.state = State::BlockHeader;
                }
                State::BlockHeader => {
                    self.refill();
                    if self.nbits < 3 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let header = (self.bit_buf & 7) as u32;
                    self.consume_bits(3);
                    self.bfinal = (header & 1) != 0;
                    match header >> 1 {
                        0 => {
                            self.align();
                            self.state = State::StoredHeader;
                        }
                        1 => {
                            if !self.fixed_built {
                                let mut lengths = [8u8; 288];
                                lengths[144..256].fill(9);
                                lengths[256..280].fill(7);
                                self.lit.build(&lengths)?;
                                self.dist.build(&[5u8; 30])?;
                                self.fixed_built = true;
                            }
                            self.state = State::DecodeLitLen;
                        }
                        2 => {
                            self.fixed_built = false;
                            self.state = State::DynamicHeader;
                        }
                        _ => return Err(InflateError::InvalidBlockType),
                    }
                }
                State::StoredHeader => {
                    let avail = &self.in_buf[self.in_pos..];
                    if avail.len() < 4 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let len = u16::from_le_bytes([avail[0], avail[1]]);
                    let nlen = u16::from_le_bytes([avail[2], avail[3]]);
                    if len != !nlen {
                        return Err(InflateError::InvalidStoredLength);
                    }
                    self.in_pos += 4;
                    let rem = usize::from(len);
                    self.state = if rem == 0 { State::EndOfBlock } else { State::StoredData { rem } };
                }
                State::StoredData { rem } => {
                    let avail = self.in_buf.len() - self.in_pos;
                    if avail == 0 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let room = MAX_OUTPUT.saturating_sub(self.total_out);
                    let take = (*rem).min(avail);
                    if take > room {
                        return Err(InflateError::TooLarge);
                    }
                    self.window.extend_from_slice(&self.in_buf[self.in_pos..self.in_pos + take]);
                    self.in_pos += take;
                    self.total_out += take;
                    *rem -= take;
                    let done = *rem == 0;
                    if self.window.len() - self.emitted >= 65536 {
                        self.flush_window(out);
                    }
                    if done {
                        self.state = State::EndOfBlock;
                    } else {
                        return Ok(DecompressStatus::Ok);
                    }
                }
                State::DynamicHeader => {
                    self.refill();
                    if self.nbits < 14 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let hlit = (self.bit_buf & 0x1f) as usize + 257;
                    self.consume_bits(5);
                    let hdist = (self.bit_buf & 0x1f) as usize + 1;
                    self.consume_bits(5);
                    let hclen = (self.bit_buf & 0x0f) as usize + 4;
                    self.consume_bits(4);
                    if hlit > 286 || hdist > 30 {
                        return Err(InflateError::InvalidCodeLengths);
                    }
                    self.state = State::DynamicClen { hlit, hdist, hclen, idx: 0, clen_lengths: [0; 19] };
                }
                State::DynamicClen { hlit, hdist, hclen, idx, clen_lengths } => {
                    let (hlit, hdist, hclen) = (*hlit, *hdist, *hclen);
                    while *idx < hclen {
                        while self.nbits <= 56 && self.in_pos < self.in_buf.len() {
                            self.bit_buf |= u64::from(self.in_buf[self.in_pos]) << self.nbits;
                            self.in_pos += 1;
                            self.nbits += 8;
                        }
                        if self.nbits < 3 {
                            return Ok(DecompressStatus::Ok);
                        }
                        clen_lengths[CLEN_ORDER[*idx]] = (self.bit_buf & 7) as u8;
                        self.bit_buf >>= 3;
                        self.nbits -= 3;
                        *idx += 1;
                    }
                    let mut clen = Huffman::new(7);
                    clen.build(clen_lengths)?;
                    self.state = State::DynamicLengths { hlit, hdist, clen, lengths: [0; 286 + 30], idx: 0 };
                }
                State::DynamicLengths { hlit, hdist, clen, lengths, idx } => {
                    let (hlit, hdist) = (*hlit, *hdist);
                    let total = hlit + hdist;
                    while *idx < total {
                        while self.nbits <= 56 && self.in_pos < self.in_buf.len() {
                            self.bit_buf |= u64::from(self.in_buf[self.in_pos]) << self.nbits;
                            self.in_pos += 1;
                            self.nbits += 8;
                        }
                        let (sym, len) = clen.lookup(self.bit_buf);
                        if len == 0 {
                            if self.nbits < 7 {
                                return Ok(DecompressStatus::Ok);
                            }
                            return Err(InflateError::InvalidSymbol);
                        }
                        let extra_bits: u32 = match sym {
                            0..=15 => 0,
                            16 => 2,
                            17 => 3,
                            _ => 7,
                        };
                        if self.nbits < len + extra_bits {
                            return Ok(DecompressStatus::Ok);
                        }
                        self.bit_buf >>= len;
                        self.nbits -= len;
                        let extra = if extra_bits > 0 {
                            let v = (self.bit_buf & ((1u64 << extra_bits) - 1)) as usize;
                            self.bit_buf >>= extra_bits;
                            self.nbits -= extra_bits;
                            v
                        } else {
                            0
                        };
                        let (value, repeat) = match sym {
                            0..=15 => (sym as u8, 1),
                            16 => {
                                if *idx == 0 {
                                    return Err(InflateError::InvalidCodeLengths);
                                }
                                (lengths[*idx - 1], 3 + extra)
                            }
                            17 => (0, 3 + extra),
                            _ => (0, 11 + extra),
                        };
                        if *idx + repeat > total {
                            return Err(InflateError::InvalidCodeLengths);
                        }
                        lengths[*idx..*idx + repeat].fill(value);
                        *idx += repeat;
                    }
                    if lengths[256] == 0 {
                        return Err(InflateError::InvalidCodeLengths);
                    }
                    self.lit.build(&lengths[..hlit])?;
                    self.dist.build(&lengths[hlit..total])?;
                    self.state = State::DecodeLitLen;
                }
                State::DecodeLitLen => {
                    loop {
                        self.refill();
                        let (sym, len) = self.lit.lookup(self.bit_buf);
                        if len == 0 {
                            if self.nbits < MAX_CODE_LEN as u32 {
                                return Ok(DecompressStatus::Ok);
                            }
                            return Err(InflateError::InvalidSymbol);
                        }
                        if len > self.nbits {
                            return Ok(DecompressStatus::Ok);
                        }
                        if sym < 256 {
                            if self.total_out >= MAX_OUTPUT {
                                return Err(InflateError::TooLarge);
                            }
                            self.consume_bits(len);
                            self.window.push(sym as u8);
                            self.total_out += 1;
                            if self.window.len() - self.emitted >= 65536 {
                                self.flush_window(out);
                            }
                            continue;
                        }
                        if sym == 256 {
                            self.consume_bits(len);
                            self.state = State::EndOfBlock;
                            break;
                        }
                        let li = (sym - 257) as usize;
                        if li >= LEN_BASE.len() {
                            return Err(InflateError::InvalidSymbol);
                        }
                        let extra_bits = u32::from(LEN_EXTRA[li]);
                        if self.nbits < len + extra_bits {
                            return Ok(DecompressStatus::Ok);
                        }
                        self.consume_bits(len);
                        let extra = if extra_bits > 0 {
                            let v = (self.bit_buf & ((1u64 << extra_bits) - 1)) as usize;
                            self.consume_bits(extra_bits);
                            v
                        } else {
                            0
                        };
                        let match_len = usize::from(LEN_BASE[li]) + extra;
                        self.state = State::DecodeDist { match_len };
                        break;
                    }
                }
                State::DecodeDist { match_len } => {
                    let match_len = *match_len;
                    self.refill();
                    let (di, len) = self.dist.lookup(self.bit_buf);
                    if len == 0 {
                        if self.nbits < MAX_CODE_LEN as u32 {
                            return Ok(DecompressStatus::Ok);
                        }
                        return Err(InflateError::InvalidSymbol);
                    }
                    if len > self.nbits {
                        return Ok(DecompressStatus::Ok);
                    }
                    let di = di as usize;
                    if di >= DIST_BASE.len() {
                        return Err(InflateError::InvalidSymbol);
                    }
                    let extra_bits = u32::from(DIST_EXTRA[di]);
                    if self.nbits < len + extra_bits {
                        return Ok(DecompressStatus::Ok);
                    }
                    self.consume_bits(len);
                    let extra = if extra_bits > 0 {
                        let v = (self.bit_buf & ((1u64 << extra_bits) - 1)) as usize;
                        self.consume_bits(extra_bits);
                        v
                    } else {
                        0
                    };
                    let distance = usize::from(DIST_BASE[di]) + extra;
                    if distance > self.window.len() {
                        return Err(InflateError::InvalidDistance);
                    }
                    if self.total_out + match_len > MAX_OUTPUT {
                        return Err(InflateError::TooLarge);
                    }
                    let pos = self.window.len();
                    let src = pos - distance;
                    self.window.resize(pos + match_len, 0);
                    if distance >= match_len {
                        self.window.copy_within(src..src + match_len, pos);
                    } else if distance == 1 {
                        let b = self.window[src];
                        self.window[pos..pos + match_len].fill(b);
                    } else {
                        let mut done = 0;
                        while done < match_len {
                            let n = (match_len - done).min(pos + done - src);
                            self.window.copy_within(src..src + n, pos + done);
                            done += n;
                        }
                    }
                    self.total_out += match_len;
                    if self.window.len() - self.emitted >= 65536 {
                        self.flush_window(out);
                    }
                    self.state = State::DecodeLitLen;
                }
                State::EndOfBlock => {
                    if !self.bfinal {
                        self.state = State::BlockHeader;
                    } else {
                        self.align();
                        self.state = match self.format {
                            Format::DeflateRaw => State::Done,
                            Format::Zlib => State::ZlibTrailer,
                            Format::Gzip => State::GzipTrailer,
                        };
                    }
                }
                State::ZlibTrailer => {
                    self.flush_window(out);
                    let avail = &self.in_buf[self.in_pos..];
                    if avail.len() < 4 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let expected = u32::from_be_bytes([avail[0], avail[1], avail[2], avail[3]]);
                    if expected != self.checksum {
                        return Err(InflateError::ChecksumMismatch);
                    }
                    self.in_pos += 4;
                    self.state = State::Done;
                }
                State::GzipTrailer => {
                    self.flush_window(out);
                    let avail = &self.in_buf[self.in_pos..];
                    if avail.len() < 8 {
                        return Ok(DecompressStatus::Ok);
                    }
                    let crc = u32::from_le_bytes([avail[0], avail[1], avail[2], avail[3]]);
                    let size = u32::from_le_bytes([avail[4], avail[5], avail[6], avail[7]]);
                    if crc != self.checksum || size != self.member_size {
                        return Err(InflateError::ChecksumMismatch);
                    }
                    self.in_pos += 8;
                    self.state = State::GzipAfterMember;
                }
                State::GzipAfterMember => {
                    let avail = &self.in_buf[self.in_pos..];
                    if avail.is_empty() {
                        return Ok(DecompressStatus::Ok);
                    }
                    if avail[0] != 0x1f {
                        return Ok(DecompressStatus::TrailingGarbage);
                    }
                    if avail.len() < 2 {
                        return Ok(DecompressStatus::Ok);
                    }
                    if avail[1] == 0x8b {
                        self.state = State::GzipHeader;
                    } else {
                        return Ok(DecompressStatus::TrailingGarbage);
                    }
                }
                State::Done => {
                    if self.in_pos < self.in_buf.len() {
                        return Ok(DecompressStatus::TrailingGarbage);
                    }
                    return Ok(DecompressStatus::Ok);
                }
                State::Failed => return Err(InflateError::InvalidSymbol),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{deflate_compress, gunzip, gzip_compress, inflate, zlib_compress, zlib_decompress};

    fn round_trip_chunked(format: Format, input: &[u8], comp_chunk: usize, decomp_chunk: usize) -> Vec<u8> {
        let mut comp = CompressStream::new(format);
        let mut compressed = Vec::new();
        for c in input.chunks(comp_chunk) {
            compressed.extend_from_slice(&comp.push(c));
        }
        compressed.extend_from_slice(&comp.finish());

        // Verify one-shot decoder also agrees.
        let oneshot = match format {
            Format::Gzip => gunzip(&compressed).unwrap(),
            Format::Zlib => zlib_decompress(&compressed).unwrap(),
            Format::DeflateRaw => inflate(&compressed).unwrap(),
        };
        assert_eq!(oneshot, input);

        // Now stream-decompress in `decomp_chunk` pieces.
        let mut decomp = DecompressStream::new(format);
        let mut out = Vec::new();
        for c in compressed.chunks(decomp_chunk) {
            let (piece, status) = decomp.push(c).unwrap();
            assert_eq!(status, DecompressStatus::Ok);
            out.extend_from_slice(&piece);
        }
        let (tail, status) = decomp.finish().unwrap();
        assert_eq!(status, DecompressStatus::Ok);
        out.extend_from_slice(&tail);
        out
    }

    #[test]
    fn streaming_round_trip_all_formats_and_chunk_sizes() {
        let mut large_text = Vec::new();
        for i in 0..4000 {
            large_text.extend_from_slice(format!("line {i}: the quick brown fox jumps over the lazy dog\n").as_bytes());
        }
        // Pseudo-random incompressible data (> 64 KiB to exercise stored blocks and sliding window).
        let mut random = Vec::with_capacity(100_000);
        let mut s = 0x1234_5678u32;
        for _ in 0..100_000 {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            random.push((s >> 24) as u8);
        }

        for format in [Format::Gzip, Format::Zlib, Format::DeflateRaw] {
            assert_eq!(round_trip_chunked(format, b"", 1, 1), b"");
            assert_eq!(round_trip_chunked(format, b"hello", 1, 1), b"hello");
            assert_eq!(round_trip_chunked(format, &large_text, 4096, 7), large_text);
            assert_eq!(round_trip_chunked(format, &random, 13_000, 11), random);
        }
    }

    #[test]
    fn incremental_output_emits_before_finish() {
        let payload = b"0123456789abcdef".repeat(12_000); // ~192 KiB
        for format in [Format::Gzip, Format::Zlib, Format::DeflateRaw] {
            let mut comp = CompressStream::new(format);
            let mut emitted_before_finish = 0usize;
            let mut compressed = Vec::new();
            for chunk in payload.chunks(16_384) {
                let piece = comp.push(chunk);
                emitted_before_finish += piece.len();
                compressed.extend_from_slice(&piece);
            }
            assert!(emitted_before_finish > 0, "compressor should emit incrementally for {format:?}");
            compressed.extend_from_slice(&comp.finish());

            let mut decomp = DecompressStream::new(format);
            let mut decoded_before_finish = 0usize;
            let mut out = Vec::new();
            for chunk in compressed.chunks(64) {
                let (piece, status) = decomp.push(chunk).unwrap();
                assert_eq!(status, DecompressStatus::Ok);
                decoded_before_finish += piece.len();
                out.extend_from_slice(&piece);
            }
            assert!(decoded_before_finish > 0, "decompressor should emit incrementally for {format:?}");
            let (tail, status) = decomp.finish().unwrap();
            assert_eq!(status, DecompressStatus::Ok);
            out.extend_from_slice(&tail);
            assert_eq!(out, payload);
        }
    }

    #[test]
    fn trailing_garbage_reports_output_then_trailing() {
        let payload = b"expected output";
        for format in [Format::Gzip, Format::Zlib, Format::DeflateRaw] {
            let mut compressed = match format {
                Format::Gzip => gzip_compress(payload, DEFAULT_LEVEL),
                Format::Zlib => zlib_compress(payload),
                Format::DeflateRaw => deflate_compress(payload),
            };
            compressed.push(0);

            // Single chunk with trailing byte: returns decoded bytes + TrailingGarbage.
            let mut d = DecompressStream::new(format);
            let (out, status) = d.push(&compressed).unwrap();
            assert_eq!(out, payload);
            assert_eq!(status, DecompressStatus::TrailingGarbage);

            // Split: valid stream first, trailing byte in next chunk.
            let mut d2 = DecompressStream::new(format);
            let (out1, st1) = d2.push(&compressed[..compressed.len() - 1]).unwrap();
            assert_eq!(out1, payload);
            assert_eq!(st1, DecompressStatus::Ok);
            let (out2, st2) = d2.push(&[0]).unwrap();
            assert!(out2.is_empty());
            assert_eq!(st2, DecompressStatus::TrailingGarbage);
        }
    }

    #[test]
    fn truncated_input_errors_on_finish() {
        let payload = b"expected output";
        for format in [Format::Gzip, Format::Zlib, Format::DeflateRaw] {
            let compressed = match format {
                Format::Gzip => gzip_compress(payload, DEFAULT_LEVEL),
                Format::Zlib => zlib_compress(payload),
                Format::DeflateRaw => deflate_compress(payload),
            };
            for cut in 0..compressed.len() {
                let mut d = DecompressStream::new(format);
                let _ = d.push(&compressed[..cut]);
                let err = d.finish();
                assert!(err.is_err(), "expected error for {format:?} truncated at {cut}/{}", compressed.len());
            }
        }
    }

    #[test]
    fn multi_member_gzip_split_byte_by_byte() {
        let mut combined = gzip_compress(b"first member ", DEFAULT_LEVEL);
        combined.extend_from_slice(&gzip_compress(b"second member", DEFAULT_LEVEL));
        let mut d = DecompressStream::new(Format::Gzip);
        let mut out = Vec::new();
        for b in combined.chunks(1) {
            let (piece, status) = d.push(b).unwrap();
            assert_eq!(status, DecompressStatus::Ok);
            out.extend_from_slice(&piece);
        }
        let (tail, status) = d.finish().unwrap();
        assert_eq!(status, DecompressStatus::Ok);
        out.extend_from_slice(&tail);
        assert_eq!(out, b"first member second member");
    }
}
