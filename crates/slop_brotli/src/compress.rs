//! RFC 7932 Brotli encoder.
//!
//! Produces valid Brotli streams using single-tree compressed meta-blocks with
//! LZ77 back-references and canonical Huffman coding, falling back to
//! uncompressed meta-blocks when a block does not compress.

use crate::{COMMAND_CELLS, COPY_BASE, COPY_EXTRA, INSERT_BASE, INSERT_EXTRA};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// Window bits = 16 -> window size = 65536 - 16 = 65520 bytes.
/// Encoded as a single `0` bit in the stream header (RFC 7932 §9.1).
const MAX_BLOCK_SIZE: usize = 65520;

/// Minimum LZ77 match length.
const MIN_MATCH: usize = 4;

/// Hash table size for 4-byte LZ77 matching (power of two).
const HASH_BITS: usize = 14;
const HASH_SIZE: usize = 1 << HASH_BITS;

/// Writes bits least-significant first.
struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    count: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self { out: Vec::new(), acc: 0, count: 0 }
    }

    #[inline]
    fn write(&mut self, value: u32, bits: u32) {
        debug_assert!(bits <= 32);
        if bits == 0 {
            return;
        }
        self.acc |= (u64::from(value) & ((1u64 << bits) - 1)) << self.count;
        self.count += bits;
        while self.count >= 8 {
            self.out.push((self.acc & 0xff) as u8);
            self.acc >>= 8;
            self.count -= 8;
        }
    }

    /// Zero-pad to the next byte boundary.
    fn align(&mut self) {
        if self.count > 0 {
            self.out.push((self.acc & 0xff) as u8);
            self.acc = 0;
            self.count = 0;
        }
    }

    /// Write raw bytes (caller must call `align()` first).
    fn write_bytes(&mut self, bytes: &[u8]) {
        debug_assert_eq!(self.count, 0);
        self.out.extend_from_slice(bytes);
    }

    /// Drain all completed bytes produced so far.
    fn take_bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// Finish the stream (align to byte boundary) and return remaining bytes.
    fn finish(&mut self) -> Vec<u8> {
        self.align();
        std::mem::take(&mut self.out)
    }
}

/// Depth-limited canonical Huffman code lengths for `freqs` (at most `max_len` bits).
fn build_code_lengths(freqs: &[u32], max_len: u8) -> Vec<u8> {
    let n = freqs.len();
    let mut lengths = vec![0u8; n];
    let used: Vec<(u32, usize)> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &f)| f > 0)
        .map(|(i, &f)| (f, i))
        .collect();
    if used.is_empty() {
        lengths[0] = 1;
        return lengths;
    }
    if used.len() == 1 {
        lengths[used[0].1] = 1;
        return lengths;
    }

    // Build a standard Huffman tree using a min-heap.
    // Nodes 0..n are leaves; nodes >= n are internal nodes.
    let mut parent = vec![0usize; n + used.len()];
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> =
        used.iter().map(|&(f, i)| Reverse((u64::from(f), i))).collect();
    let mut next_node = n;
    while heap.len() > 1 {
        let Reverse((f1, n1)) = heap.pop().unwrap();
        let Reverse((f2, n2)) = heap.pop().unwrap();
        parent[n1] = next_node;
        parent[n2] = next_node;
        heap.push(Reverse((f1 + f2, next_node)));
        next_node += 1;
    }
    let root = heap.pop().unwrap().0 .1;

    let mut overflow = false;
    for &(_, sym) in &used {
        let mut depth = 0u32;
        let mut cur = sym;
        while cur != root {
            cur = parent[cur];
            depth += 1;
        }
        if depth > u32::from(max_len) {
            lengths[sym] = max_len;
            overflow = true;
        } else {
            lengths[sym] = depth as u8;
        }
    }

    if overflow {
        // Restore Kraft equality: sum(1 << (max_len - l)) == 1 << max_len.
        let target: i64 = 1i64 << max_len;
        let mut kraft: i64 = lengths
            .iter()
            .filter(|&&l| l > 0)
            .map(|&l| 1i64 << (max_len - l))
            .sum();

        // Sort used symbols by ascending frequency so infrequent symbols take longer codes.
        let mut by_freq = used.clone();
        by_freq.sort_unstable();

        // If oversubscribed (kraft > target), lengthen the longest-coded (< max_len)
        // infrequent symbol so delta is minimal and never overshoots target.
        while kraft > target {
            let best = by_freq
                .iter()
                .filter(|&&(_, sym)| lengths[sym] > 0 && lengths[sym] < max_len)
                .max_by_key(|&&(f, sym)| (lengths[sym], Reverse(f)))
                .map(|&(_, sym)| sym);
            let Some(sym) = best else { break };
            let l = lengths[sym];
            lengths[sym] = l + 1;
            kraft -= 1i64 << (max_len - l - 1);
        }
        // If undersubscribed (kraft < target), shorten the most frequent symbols that fit.
        while kraft < target {
            let mut changed = false;
            for &(_, sym) in by_freq.iter().rev() {
                let l = lengths[sym];
                if l > 1 {
                    let delta = 1i64 << (max_len - l);
                    if kraft + delta <= target {
                        lengths[sym] = l - 1;
                        kraft += delta;
                        changed = true;
                        if kraft == target {
                            break;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    lengths
}

/// Build bit-reversed canonical codes `(code, len)` from `lengths`.
fn build_canonical_codes(lengths: &[u8]) -> Vec<(u32, u32)> {
    const MAX_LEN: usize = 15;
    let mut counts = [0u32; MAX_LEN + 1];
    let mut used = 0u32;
    for &l in lengths {
        if l > 0 {
            counts[l as usize] += 1;
            used += 1;
        }
    }
    let mut out = vec![(0u32, 0u32); lengths.len()];
    if used <= 1 {
        // Single-symbol code uses 0 bits per symbol in Brotli.
        return out;
    }
    let mut next = [0u32; MAX_LEN + 1];
    let mut code = 0u32;
    for len in 1..=MAX_LEN {
        code = (code + counts[len - 1]) << 1;
        next[len] = code;
    }
    for (sym, &l) in lengths.iter().enumerate() {
        if l == 0 {
            continue;
        }
        let c = next[l as usize];
        next[l as usize] += 1;
        let rev = c.reverse_bits() >> (32 - u32::from(l));
        out[sym] = (rev, u32::from(l));
    }
    out
}

/// Write a prefix code description (RFC 7932 §3.4 / §3.5) and return the exact
/// canonical encoding table matching what the decoder will reconstruct.
fn write_huffman(bw: &mut BitWriter, lengths: &[u8], alphabet: u32) -> Vec<(u32, u32)> {
    let mut used: Vec<(usize, u8)> = lengths
        .iter()
        .enumerate()
        .filter(|&(_, &l)| l > 0)
        .map(|(s, &l)| (s, l))
        .collect();

    if used.len() <= 4 {
        // Simple prefix code (RFC 7932 §3.4): skip = 1.
        bw.write(1, 2);
        let count = used.len();
        bw.write((count - 1) as u32, 2);
        let bits = 32 - (alphabet.max(1) - 1).leading_zeros();

        let mut actual_lengths = vec![0u8; alphabet as usize];
        match count {
            1 => {
                bw.write(used[0].0 as u32, bits);
                actual_lengths[used[0].0] = 1;
            }
            2 => {
                used.sort_unstable_by_key(|&(s, _)| s);
                bw.write(used[0].0 as u32, bits);
                bw.write(used[1].0 as u32, bits);
                actual_lengths[used[0].0] = 1;
                actual_lengths[used[1].0] = 1;
            }
            3 => {
                // Sort by (len, sym) so the length-1 symbol comes first.
                used.sort_unstable_by_key(|&(s, l)| (l, s));
                for &(s, _) in &used {
                    bw.write(s as u32, bits);
                }
                actual_lengths[used[0].0] = 1;
                actual_lengths[used[1].0] = 2;
                actual_lengths[used[2].0] = 2;
            }
            4 => {
                used.sort_unstable_by_key(|&(s, l)| (l, s));
                let is_1233 = used[0].1 == 1 && used[1].1 == 2 && used[2].1 == 3 && used[3].1 == 3;
                for &(s, _) in &used {
                    bw.write(s as u32, bits);
                }
                if is_1233 {
                    bw.write(1, 1);
                    actual_lengths[used[0].0] = 1;
                    actual_lengths[used[1].0] = 2;
                    actual_lengths[used[2].0] = 3;
                    actual_lengths[used[3].0] = 3;
                } else {
                    bw.write(0, 1);
                    for &(s, _) in &used {
                        actual_lengths[s] = 2;
                    }
                }
            }
            _ => unreachable!(),
        }
        return build_canonical_codes(&actual_lengths);
    }

    // Complex prefix code (RFC 7932 §3.5): skip = 0.
    // Trim trailing zeros since the decoder stops as soon as Kraft space hits 0.
    let last_nonzero = lengths.iter().rposition(|&l| l > 0).unwrap_or(0);
    let trimmed = &lengths[..=last_nonzero];

    // Encode lengths using symbols 0..=15 plus symbol 17 for zero-runs of 3..=10
    // (never emitting two consecutive 17s so repeat state never chains).
    let mut rle: Vec<(u8, u8)> = Vec::with_capacity(trimmed.len());
    let mut i = 0;
    while i < trimmed.len() {
        if trimmed[i] == 0 {
            let start = i;
            while i < trimmed.len() && trimmed[i] == 0 {
                i += 1;
            }
            let mut rem = i - start;
            while rem >= 3 {
                let run = rem.min(10);
                rle.push((17, (run - 3) as u8));
                rem -= run;
                if rem > 0 {
                    // Emit a literal 0 to reset decoder repeat state before any next 17.
                    rle.push((0, 0));
                    rem -= 1;
                }
            }
            while rem > 0 {
                rle.push((0, 0));
                rem -= 1;
            }
        } else {
            rle.push((trimmed[i], 0));
            i += 1;
        }
    }

    let mut ll_freqs = [0u32; 18];
    for &(sym, _) in &rle {
        ll_freqs[sym as usize] += 1;
    }
    let ll_lengths = build_code_lengths(&ll_freqs, 5);
    let ll_codes = build_canonical_codes(&ll_lengths);

    // Fixed code table for code-length code lengths (0..=5), inverse of huffman.rs FIXED_LEN/FIXED_VALUE.
    const FIXED_ENC: [(u32, u32); 6] = [
        (0b00, 2),   // 0
        (0b0111, 4), // 1
        (0b011, 3),  // 2
        (0b10, 2),   // 3
        (0b01, 2),   // 4
        (0b1111, 4), // 5
    ];
    const ORDER: [usize; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];

    bw.write(0, 2); // skip = 0
    let mut space = 32i32;
    for &slot in &ORDER {
        let v = ll_lengths[slot];
        let (bits_val, bits_len) = FIXED_ENC[v as usize];
        bw.write(bits_val, bits_len);
        if v != 0 {
            space -= 32 >> v;
            if space <= 0 {
                break;
            }
        }
    }

    for &(sym, extra) in &rle {
        let (code, len) = ll_codes[sym as usize];
        bw.write(code, len);
        if sym == 17 {
            bw.write(u32::from(extra), 3);
        }
    }

    build_canonical_codes(lengths)
}

#[derive(Clone, Copy)]
struct Command {
    insert_start: usize,
    insert_len: usize,
    /// `0` means trailing literals only (no copy).
    copy_len: usize,
    distance: usize,
}

fn find_insert_code(len: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = INSERT_BASE.len();
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if (INSERT_BASE[mid] as usize) <= len {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

fn find_copy_code(len: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = COPY_BASE.len();
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if (COPY_BASE[mid] as usize) <= len {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Encode `(insert_code, copy_code)` into a command symbol `>= 128` (explicit distance).
fn command_symbol(ic: usize, cc: usize) -> usize {
    let ic_cell = (ic / 8) * 8;
    let cc_cell = (cc / 8) * 8;
    let cell = COMMAND_CELLS
        .iter()
        .enumerate()
        .skip(2)
        .find(|&(_, &(i, c))| i == ic_cell && c == cc_cell)
        .map(|(idx, _)| idx)
        .unwrap();
    (cell << 6) | ((ic - ic_cell) << 3) | (cc - cc_cell)
}

/// Encode an explicit distance (`>= 1`) with `postfix = 0, direct = 0`.
/// Returns `(code, extra_val, extra_bits)`.
fn encode_distance(dist: usize) -> (usize, u32, u32) {
    let d = (dist + 3) as u32;
    let bits = (31 - d.leading_zeros()) - 1;
    let hbit = (d >> bits) & 1;
    let c = ((bits - 1) << 1) | hbit;
    let code = (c + 16) as usize;
    let offset = ((2 + hbit) << bits) - 4;
    let extra = (dist as u32) - 1 - offset;
    (code, extra, bits)
}

#[inline]
fn hash4(data: &[u8], pos: usize) -> usize {
    let v = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    ((v.wrapping_mul(0x1e35a7bd)) >> (32 - HASH_BITS)) as usize
}

/// Tokenize a single block (`<= MAX_BLOCK_SIZE`) into LZ77 insert+copy commands.
fn tokenize_block(block: &[u8]) -> Vec<Command> {
    let len = block.len();
    let mut cmds = Vec::new();
    let mut table = vec![u32::MAX; HASH_SIZE];
    let mut pos = 0usize;
    let mut lit_start = 0usize;

    while pos + MIN_MATCH <= len {
        let h = hash4(block, pos);
        let prev = table[h];
        table[h] = pos as u32;

        if prev != u32::MAX {
            let p = prev as usize;
            let dist = pos - p;
            if dist <= MAX_BLOCK_SIZE && block[p..p + 4] == block[pos..pos + 4] {
                let mut mlen = 4;
                let max_m = len - pos;
                while mlen < max_m && block[p + mlen] == block[pos + mlen] {
                    mlen += 1;
                }
                cmds.push(Command {
                    insert_start: lit_start,
                    insert_len: pos - lit_start,
                    copy_len: mlen,
                    distance: dist,
                });
                // Insert intermediate positions into hash table for better chaining.
                let end = (pos + mlen).min(len.saturating_sub(MIN_MATCH));
                let mut q = pos + 1;
                while q < end {
                    table[hash4(block, q)] = q as u32;
                    q += 2;
                }
                pos += mlen;
                lit_start = pos;
                continue;
            }
        }
        pos += 1;
    }

    if lit_start < len {
        cmds.push(Command {
            insert_start: lit_start,
            insert_len: len - lit_start,
            copy_len: 0,
            distance: 0,
        });
    }
    cmds
}

fn write_mlen_header(bw: &mut BitWriter, is_last: bool, mlen: usize) {
    debug_assert!((1..=16_777_216).contains(&mlen));
    bw.write(u32::from(is_last), 1);
    if is_last {
        bw.write(0, 1); // ISLASTEMPTY = 0
    }
    let m = (mlen - 1) as u32;
    let nibbles: u32 = if m < (1 << 16) {
        4
    } else if m < (1 << 20) {
        5
    } else {
        6
    };
    bw.write(nibbles - 4, 2);
    for i in 0..nibbles {
        bw.write((m >> (4 * i)) & 0xf, 4);
    }
}

/// Try to encode `block` as a compressed meta-block into a temporary `BitWriter`
/// starting at `bit_offset` (0..8) so we can measure exact output size.
fn encode_compressed_block(block: &[u8], is_last: bool) -> (Vec<u8>, u64, u32) {
    let cmds = tokenize_block(block);

    let mut lit_freqs = [0u32; 256];
    let mut cmd_freqs = [0u32; 704];
    let mut dist_freqs = [0u32; 64];

    for cmd in &cmds {
        for &b in &block[cmd.insert_start..cmd.insert_start + cmd.insert_len] {
            lit_freqs[b as usize] += 1;
        }
        let ic = find_insert_code(cmd.insert_len);
        let cc = if cmd.copy_len > 0 { find_copy_code(cmd.copy_len) } else { 0 };
        cmd_freqs[command_symbol(ic, cc)] += 1;
        if cmd.copy_len > 0 {
            let (dcode, _, _) = encode_distance(cmd.distance);
            dist_freqs[dcode] += 1;
        }
    }

    let lit_lengths = build_code_lengths(&lit_freqs, 15);
    let cmd_lengths = build_code_lengths(&cmd_freqs, 15);
    let dist_lengths = build_code_lengths(&dist_freqs, 15);

    let mut bw = BitWriter::new();
    write_mlen_header(&mut bw, is_last, block.len());
    if !is_last {
        bw.write(0, 1); // ISUNCOMPRESSED = 0
    }
    // NBLTYPESL = 1, NBLTYPESI = 1, NBLTYPESD = 1
    bw.write(0, 1);
    bw.write(0, 1);
    bw.write(0, 1);
    // NPOSTFIX = 0 (2 bits), NDIRECT = 0 (4 bits)
    bw.write(0, 2);
    bw.write(0, 4);
    // Context mode for literal block 0 = LSB6 (2 bits)
    bw.write(0, 2);
    // NTREESL = 1, NTREESD = 1
    bw.write(0, 1);
    bw.write(0, 1);

    let lit_codes = write_huffman(&mut bw, &lit_lengths, 256);
    let cmd_codes = write_huffman(&mut bw, &cmd_lengths, 704);
    let dist_codes = write_huffman(&mut bw, &dist_lengths, 64);

    for cmd in &cmds {
        let ic = find_insert_code(cmd.insert_len);
        let cc = if cmd.copy_len > 0 { find_copy_code(cmd.copy_len) } else { 0 };
        let sym = command_symbol(ic, cc);
        let (c_code, c_len) = cmd_codes[sym];
        bw.write(c_code, c_len);
        let i_extra = INSERT_EXTRA[ic];
        if i_extra > 0 {
            bw.write((cmd.insert_len as u32) - INSERT_BASE[ic], i_extra);
        }
        let cp_extra = COPY_EXTRA[cc];
        if cp_extra > 0 {
            let clen = if cmd.copy_len > 0 { cmd.copy_len as u32 } else { COPY_BASE[cc] };
            bw.write(clen - COPY_BASE[cc], cp_extra);
        }
        for &b in &block[cmd.insert_start..cmd.insert_start + cmd.insert_len] {
            let (l_code, l_len) = lit_codes[b as usize];
            bw.write(l_code, l_len);
        }
        if cmd.copy_len > 0 {
            let (dcode, d_extra, d_bits) = encode_distance(cmd.distance);
            let (dc_code, dc_len) = dist_codes[dcode];
            bw.write(dc_code, dc_len);
            bw.write(d_extra, d_bits);
        }
    }

    (bw.out, bw.acc, bw.count)
}

fn write_uncompressed_block(bw: &mut BitWriter, block: &[u8]) {
    write_mlen_header(bw, false, block.len());
    bw.write(1, 1); // ISUNCOMPRESSED = 1
    bw.align();
    bw.write_bytes(block);
}

fn append_bit_buffer(bw: &mut BitWriter, bytes: &[u8], tail_acc: u64, tail_bits: u32) {
    if bw.count == 0 {
        bw.out.extend_from_slice(bytes);
        bw.acc = tail_acc;
        bw.count = tail_bits;
    } else {
        for &b in bytes {
            bw.write(u32::from(b), 8);
        }
        if tail_bits > 0 {
            bw.write(tail_acc as u32, tail_bits);
        }
    }
}

/// Incremental RFC 7932 Brotli compressor for `CompressionStream("brotli")`.
pub struct CompressStream {
    bw: BitWriter,
    pending: Vec<u8>,
    finished: bool,
}

impl CompressStream {
    pub fn new() -> Self {
        let mut bw = BitWriter::new();
        // Stream header: WBITS = 16 (single 0 bit).
        bw.write(0, 1);
        Self { bw, pending: Vec::new(), finished: false }
    }

    /// Push input bytes and return any newly completed output bytes.
    pub fn push(&mut self, data: &[u8]) -> Vec<u8> {
        if self.finished || data.is_empty() {
            return Vec::new();
        }
        self.pending.extend_from_slice(data);
        while self.pending.len() >= MAX_BLOCK_SIZE {
            let block: Vec<u8> = self.pending.drain(..MAX_BLOCK_SIZE).collect();
            self.emit_block(&block, false);
        }
        self.bw.take_bytes()
    }

    /// Finalize the Brotli stream and return all remaining output bytes.
    pub fn finish(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let mut wrote_last = false;
        if !self.pending.is_empty() {
            let block = std::mem::take(&mut self.pending);
            wrote_last = self.emit_block(&block, true);
        }
        if !wrote_last {
            // ISLAST = 1, ISLASTEMPTY = 1
            self.bw.write(0b11, 2);
        }
        self.bw.finish()
    }

    /// Emit one block (<= MAX_BLOCK_SIZE). Returns `true` if `ISLAST = 1` was written.
    fn emit_block(&mut self, block: &[u8], is_last: bool) -> bool {
        let (bytes, acc, bits) = encode_compressed_block(block, is_last);
        let compressed_bytes = bytes.len() + usize::from(bits > 0);
        if compressed_bytes < block.len() + 4 {
            append_bit_buffer(&mut self.bw, &bytes, acc, bits);
            is_last
        } else {
            write_uncompressed_block(&mut self.bw, block);
            false
        }
    }
}

impl Default for CompressStream {
    fn default() -> Self {
        Self::new()
    }
}

/// Compress a whole byte slice into an RFC 7932 Brotli stream.
pub fn compress(data: &[u8]) -> Vec<u8> {
    let mut s = CompressStream::new();
    let mut out = s.push(data);
    out.extend_from_slice(&s.finish());
    out
}
