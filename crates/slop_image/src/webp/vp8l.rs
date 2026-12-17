//! VP8L, the lossless bitstream (RFC 9649). Section numbers below are the
//! RFC's.

use crate::ImageError;

/// Reads bits least significant first (section 3.1, `ReadBits`). Past the
/// end it yields zeros; [`BitReader::overrun`] tells whether that happened.
struct BitReader<'a> {
    data: &'a [u8],
    /// Next byte to load into `buf`.
    pos: usize,
    buf: u64,
    /// Valid bits in `buf`. Bits above them may hold the next bytes already;
    /// loading those again ORs in the same values.
    count: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, buf: 0, count: 0 }
    }

    #[inline]
    fn refill(&mut self) {
        if self.count > 56 {
            return;
        }
        if let Some(bytes) = self.data.get(self.pos..self.pos + 8) {
            self.buf |= u64::from_le_bytes(bytes.try_into().unwrap()) << self.count;
            let n = (63 - self.count) / 8;
            self.pos += n as usize;
            self.count += n * 8;
        } else {
            while self.count <= 56 {
                self.buf |= u64::from(self.data.get(self.pos).copied().unwrap_or(0)) << self.count;
                self.pos += 1;
                self.count += 8;
            }
        }
    }

    /// Up to 32 bits.
    #[inline]
    fn read(&mut self, n: u32) -> u32 {
        self.refill();
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.consume(n);
        v
    }

    #[inline]
    fn consume(&mut self, n: u32) {
        self.buf >>= n;
        self.count -= n;
    }

    /// More bits were read than the data has.
    fn overrun(&self) -> bool {
        self.pos * 8 - self.count as usize > self.data.len() * 8
    }
}

const ROOT_BITS: u32 = 8;
const MAX_LENGTH: usize = 15;
/// Limit on the summed size of all lookup tables of one image (entries).
const MAX_TABLE_ENTRIES: usize = 1 << 23;

/// A canonical prefix code (section 3.7.2). Codes up to `root` bits long
/// are found with one lookup in `table`; longer ones are walked bit by bit
/// with the per-length counts, which is rare.
#[derive(Clone)]
struct PrefixCode {
    /// Lookup table bits; zero for a code with a single symbol, which takes
    /// no bits at all.
    root: u32,
    /// Where the lookup table starts in [`Tables::table`]; for a
    /// single-symbol code, the symbol.
    table_start: u32,
    sym_start: u32,
    counts: [u16; MAX_LENGTH + 1],
}

/// Storage shared by all prefix codes of an image. Table entries are
/// `length << 16 | symbol`, length 0 meaning "longer than the root".
#[derive(Default)]
struct Tables {
    table: Vec<u32>,
    symbols: Vec<u16>,
}

impl Tables {
    fn build(&mut self, lengths: &[u8]) -> Result<PrefixCode, ImageError> {
        let mut counts = [0u16; MAX_LENGTH + 1];
        for &len in lengths {
            counts[usize::from(len)] += 1;
        }
        counts[0] = 0;
        let used: u32 = counts.iter().map(|&c| u32::from(c)).sum();
        if used == 0 {
            return Err(ImageError::Invalid("WebP prefix code without symbols"));
        }
        if used == 1 {
            let symbol = lengths.iter().position(|&l| l != 0).unwrap_or(0);
            return Ok(PrefixCode { root: 0, table_start: symbol as u32, sym_start: 0, counts });
        }
        // Only complete codes are valid (section 3.7.2.1.2).
        let mut left = 1i32;
        for &count in &counts[1..] {
            left = 2 * left - i32::from(count);
            if left < 0 {
                return Err(ImageError::Invalid("WebP prefix code is over-subscribed"));
            }
        }
        if left != 0 {
            return Err(ImageError::Invalid("WebP prefix code is incomplete"));
        }
        let max_len = counts.iter().rposition(|&c| c != 0).unwrap_or(1) as u32;
        let root = max_len.min(ROOT_BITS);
        let size = 1usize << root;
        if self.table.len() + size > MAX_TABLE_ENTRIES {
            return Err(ImageError::Invalid("WebP prefix codes too large"));
        }
        let table_start = self.table.len();
        let sym_start = self.symbols.len();
        self.table.resize(table_start + size, 0);
        self.symbols.resize(sym_start + used as usize, 0);

        // Symbols sorted by code length, then value: canonical order.
        let mut offsets = [0usize; MAX_LENGTH + 2];
        for len in 1..=MAX_LENGTH {
            offsets[len + 1] = offsets[len] + usize::from(counts[len]);
        }
        let mut next_code = [0u32; MAX_LENGTH + 1];
        let mut code = 0u32;
        for len in 1..=MAX_LENGTH {
            next_code[len] = code;
            code = (code + u32::from(counts[len])) << 1;
        }
        for (symbol, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let len = usize::from(len);
            self.symbols[sym_start + offsets[len]] = symbol as u16;
            offsets[len] += 1;
            let code = next_code[len];
            next_code[len] += 1;
            if len as u32 <= root {
                // Codes are stored most significant bit first.
                let reversed = (code.reverse_bits() >> (32 - len)) as usize;
                let entry = (len as u32) << 16 | symbol as u32;
                for slot in self.table[table_start..table_start + size].iter_mut().skip(reversed).step_by(1 << len) {
                    *slot = entry;
                }
            }
        }
        Ok(PrefixCode { root, table_start: table_start as u32, sym_start: sym_start as u32, counts })
    }

    #[inline]
    fn read(&self, code: &PrefixCode, br: &mut BitReader) -> u32 {
        if code.root == 0 {
            return code.table_start;
        }
        br.refill();
        let bits = br.buf as u32;
        let entry = self.table[code.table_start as usize + (bits & ((1 << code.root) - 1)) as usize];
        let len = entry >> 16;
        if len != 0 {
            br.consume(len);
            return entry & 0xffff;
        }
        self.read_slow(code, br, bits)
    }

    /// Walk the code one bit at a time (as in zlib's `puff`).
    #[cold]
    fn read_slow(&self, code: &PrefixCode, br: &mut BitReader, bits: u32) -> u32 {
        let (mut value, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..=MAX_LENGTH {
            value |= ((bits >> (len - 1)) & 1) as i32;
            let count = i32::from(code.counts[len]);
            if value - first < count {
                br.consume(len as u32);
                return u32::from(self.symbols[(code.sym_start as i32 + index + value - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            value <<= 1;
        }
        // Unreachable for complete codes.
        br.consume(MAX_LENGTH as u32);
        0
    }
}

/// The order code length code lengths are stored in (section 3.7.2.1.2).
const CODE_LENGTH_ORDER: [usize; 19] = [17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// Read one prefix code over `alphabet` symbols (section 3.7.2.1).
fn read_code(br: &mut BitReader, tables: &mut Tables, alphabet: usize) -> Result<PrefixCode, ImageError> {
    let mut lengths = vec![0u8; alphabet];
    if br.read(1) == 1 {
        // Simple code: one or two symbols of length 1.
        let two = br.read(1) == 1;
        let first_bits = if br.read(1) == 1 { 8 } else { 1 };
        let first = br.read(first_bits) as usize;
        *lengths.get_mut(first).ok_or(ImageError::Invalid("WebP prefix code symbol"))? = 1;
        if two {
            let second = br.read(8) as usize;
            *lengths.get_mut(second).ok_or(ImageError::Invalid("WebP prefix code symbol"))? = 1;
        }
    } else {
        // Normal code: code lengths themselves prefix-coded.
        let mut cl_lengths = [0u8; 19];
        let n = 4 + br.read(4) as usize;
        for &i in &CODE_LENGTH_ORDER[..n] {
            cl_lengths[i] = br.read(3) as u8;
        }
        let mut scratch = Tables::default();
        let cl_code = scratch.build(&cl_lengths)?;
        let mut max_symbol = alphabet;
        if br.read(1) == 1 {
            let bits = 2 + 2 * br.read(3);
            max_symbol = 2 + br.read(bits) as usize;
            if max_symbol > alphabet {
                return Err(ImageError::Invalid("WebP code length count"));
            }
        }
        let mut symbol = 0;
        let mut previous = 8u8;
        while symbol < alphabet && max_symbol > 0 {
            max_symbol -= 1;
            if br.overrun() {
                return Err(ImageError::Truncated);
            }
            let len = scratch.read(&cl_code, br) as u8;
            if len < 16 {
                lengths[symbol] = len;
                symbol += 1;
                if len != 0 {
                    previous = len;
                }
                continue;
            }
            let (extra, base, value) = match len {
                16 => (2, 3, previous),
                17 => (3, 3, 0),
                _ => (7, 11, 0),
            };
            let repeat = base + br.read(extra) as usize;
            if symbol + repeat > alphabet {
                return Err(ImageError::Invalid("WebP code lengths overflow"));
            }
            lengths[symbol..symbol + repeat].fill(value);
            symbol += repeat;
        }
    }
    if br.overrun() {
        return Err(ImageError::Truncated);
    }
    tables.build(&lengths)
}

const GREEN: usize = 0;
const RED: usize = 1;
const BLUE: usize = 2;
const ALPHA: usize = 3;
const DIST: usize = 4;

type Group = [PrefixCode; 5];

/// Distance codes 1..=120 name a nearby (dx, dy) (section 5.2.2).
const DISTANCE_MAP: [(i8, i8); 120] = [
    (0, 1),
    (1, 0),
    (1, 1),
    (-1, 1),
    (0, 2),
    (2, 0),
    (1, 2),
    (-1, 2),
    (2, 1),
    (-2, 1),
    (2, 2),
    (-2, 2),
    (0, 3),
    (3, 0),
    (1, 3),
    (-1, 3),
    (3, 1),
    (-3, 1),
    (2, 3),
    (-2, 3),
    (3, 2),
    (-3, 2),
    (0, 4),
    (4, 0),
    (1, 4),
    (-1, 4),
    (4, 1),
    (-4, 1),
    (3, 3),
    (-3, 3),
    (2, 4),
    (-2, 4),
    (4, 2),
    (-4, 2),
    (0, 5),
    (3, 4),
    (-3, 4),
    (4, 3),
    (-4, 3),
    (5, 0),
    (1, 5),
    (-1, 5),
    (5, 1),
    (-5, 1),
    (2, 5),
    (-2, 5),
    (5, 2),
    (-5, 2),
    (4, 4),
    (-4, 4),
    (3, 5),
    (-3, 5),
    (5, 3),
    (-5, 3),
    (0, 6),
    (6, 0),
    (1, 6),
    (-1, 6),
    (6, 1),
    (-6, 1),
    (2, 6),
    (-2, 6),
    (6, 2),
    (-6, 2),
    (4, 5),
    (-4, 5),
    (5, 4),
    (-5, 4),
    (3, 6),
    (-3, 6),
    (6, 3),
    (-6, 3),
    (0, 7),
    (7, 0),
    (1, 7),
    (-1, 7),
    (5, 5),
    (-5, 5),
    (7, 1),
    (-7, 1),
    (4, 6),
    (-4, 6),
    (6, 4),
    (-6, 4),
    (2, 7),
    (-2, 7),
    (7, 2),
    (-7, 2),
    (3, 7),
    (-3, 7),
    (7, 3),
    (-7, 3),
    (5, 6),
    (-5, 6),
    (6, 5),
    (-6, 5),
    (8, 0),
    (4, 7),
    (-4, 7),
    (7, 4),
    (-7, 4),
    (8, 1),
    (8, 2),
    (6, 6),
    (-6, 6),
    (8, 3),
    (5, 7),
    (-5, 7),
    (7, 5),
    (-7, 5),
    (8, 4),
    (6, 7),
    (-6, 7),
    (7, 6),
    (-7, 6),
    (8, 5),
    (7, 7),
    (-7, 7),
    (8, 6),
    (8, 7),
];

/// LZ77 length and distance prefix codes (section 5.2.2).
#[inline]
fn prefix_value(symbol: u32, br: &mut BitReader) -> usize {
    if symbol < 4 {
        return symbol as usize + 1;
    }
    let extra = (symbol - 2) >> 1;
    let offset = (2 + (symbol & 1)) << extra;
    (offset + br.read(extra) + 1) as usize
}

fn div_round_up(n: usize, bits: u32) -> usize {
    (n + (1 << bits) - 1) >> bits
}

/// An entropy-coded image (section 5): optional colour cache, optional meta
/// prefix codes (only for the main image), then LZ77-coded pixels. With
/// `partial`, running out of data leaves the rest of the pixels zero instead
/// of failing.
fn decode_entropy_image(
    br: &mut BitReader,
    width: usize,
    height: usize,
    is_main: bool,
    partial: bool,
) -> Result<Vec<u32>, ImageError> {
    // Section 3.7.2.1, colour cache.
    let cache_bits = if br.read(1) == 1 {
        let bits = br.read(4);
        if !(1..=11).contains(&bits) {
            return Err(ImageError::Invalid("WebP colour cache size"));
        }
        bits
    } else {
        0
    };
    // Section 3.7.2.2, meta prefix codes.
    let mut meta: Option<(u32, usize, Vec<u32>)> = None;
    let mut groups_count = 1;
    if is_main && br.read(1) == 1 {
        let bits = br.read(3) + 2;
        let meta_w = div_round_up(width, bits);
        let entropy = decode_entropy_image(br, meta_w, div_round_up(height, bits), false, false)?;
        groups_count = entropy.iter().map(|&p| (p >> 8) as usize & 0xffff).max().unwrap_or(0) + 1;
        meta = Some((bits, meta_w, entropy));
    }
    let mut tables = Tables::default();
    let mut groups: Vec<Group> = Vec::with_capacity(groups_count.min(4096));
    let cache_size = if cache_bits > 0 { 1usize << cache_bits } else { 0 };
    for _ in 0..groups_count {
        let green = read_code(br, &mut tables, 256 + 24 + cache_size)?;
        let red = read_code(br, &mut tables, 256)?;
        let blue = read_code(br, &mut tables, 256)?;
        let alpha = read_code(br, &mut tables, 256)?;
        let dist = read_code(br, &mut tables, 40)?;
        groups.push([green, red, blue, alpha, dist]);
    }

    let total = width * height;
    let mut out = vec![0u32; total];
    let mut cache = vec![0u32; cache_size];
    let cache_shift = 32 - cache_bits;
    let (mut x, mut y, mut pos) = (0usize, 0usize, 0usize);
    // Pixels before this one are in the colour cache.
    let mut cached = 0;
    while pos < total {
        let group = match &meta {
            Some((bits, meta_w, entropy)) => {
                let index = entropy[(y >> bits) * meta_w + (x >> bits)];
                &groups[(index >> 8) as usize & 0xffff]
            }
            None => &groups[0],
        };
        let start = pos;
        let green = tables.read(&group[GREEN], br);
        if green < 256 {
            let red = tables.read(&group[RED], br);
            let blue = tables.read(&group[BLUE], br);
            let alpha = tables.read(&group[ALPHA], br);
            out[pos] = alpha << 24 | red << 16 | green << 8 | blue;
            pos += 1;
        } else if green < 256 + 24 {
            let length = prefix_value(green - 256, br);
            let dist_symbol = tables.read(&group[DIST], br);
            let code = prefix_value(dist_symbol, br);
            let dist = if code > 120 {
                code - 120
            } else {
                let (dx, dy) = DISTANCE_MAP[code - 1];
                (i64::from(dx) + i64::from(dy) * width as i64).max(1) as usize
            };
            if dist > pos || length > total - pos {
                if partial && br.overrun() {
                    break;
                }
                return Err(ImageError::Invalid("WebP backward reference out of range"));
            }
            for i in pos..pos + length {
                out[i] = out[i - dist];
            }
            pos += length;
        } else {
            // Section 5.2.3: colour cache hit.
            while cached < pos {
                let argb = out[cached];
                cache[(0x1e35a7bdu32.wrapping_mul(argb) >> cache_shift) as usize] = argb;
                cached += 1;
            }
            out[pos] = cache[(green - 280) as usize];
            pos += 1;
        }
        if br.overrun() {
            if partial {
                out[start..pos].fill(0);
                return Ok(out);
            }
            return Err(ImageError::Truncated);
        }
        x += pos - start;
        while x >= width {
            x -= width;
            y += 1;
        }
        if cache_size > 0 {
            while cached < pos {
                let argb = out[cached];
                cache[(0x1e35a7bdu32.wrapping_mul(argb) >> cache_shift) as usize] = argb;
                cached += 1;
            }
        }
    }
    Ok(out)
}

/// Section 4.
enum Transform {
    Predictor {
        bits: u32,
        data: Vec<u32>,
    },
    Color {
        bits: u32,
        data: Vec<u32>,
    },
    SubtractGreen,
    /// `table` is padded to 256 entries with transparent black.
    ColorIndexing {
        bits: u32,
        table: Vec<u32>,
    },
}

/// A complete image stream with transforms (section 7, `image-stream`),
/// returned as ARGB.
fn decode_image_stream(br: &mut BitReader, width: usize, height: usize) -> Result<Vec<u32>, ImageError> {
    let mut transforms: Vec<(Transform, usize)> = Vec::new();
    let mut seen = 0u8;
    let mut coded_width = width;
    while br.read(1) == 1 {
        let kind = br.read(2);
        if seen & 1 << kind != 0 {
            return Err(ImageError::Invalid("WebP transform repeated"));
        }
        seen |= 1 << kind;
        let transform = match kind {
            0 | 1 => {
                let bits = br.read(3) + 2;
                let data = decode_entropy_image(
                    br,
                    div_round_up(coded_width, bits),
                    div_round_up(height, bits),
                    false,
                    false,
                )?;
                if kind == 0 { Transform::Predictor { bits, data } } else { Transform::Color { bits, data } }
            }
            2 => Transform::SubtractGreen,
            _ => {
                let size = br.read(8) as usize + 1;
                let mut table = decode_entropy_image(br, size, 1, false, false)?;
                // Stored as differences from the previous entry.
                for i in 1..size {
                    table[i] = add_pixels(table[i], table[i - 1]);
                }
                table.resize(256, 0);
                let bits = match size {
                    0..=2 => 3,
                    3..=4 => 2,
                    5..=16 => 1,
                    _ => 0,
                };
                Transform::ColorIndexing { bits, table }
            }
        };
        transforms.push((transform, coded_width));
        if let Some((Transform::ColorIndexing { bits, .. }, _)) = transforms.last() {
            coded_width = div_round_up(coded_width, *bits);
        }
        if br.overrun() {
            return Err(ImageError::Truncated);
        }
    }
    let mut pixels = decode_entropy_image(br, coded_width, height, true, true)?;
    for (transform, width) in transforms.iter().rev() {
        let width = *width;
        match transform {
            Transform::Predictor { bits, data } => inverse_predictor(&mut pixels, width, height, *bits, data),
            Transform::Color { bits, data } => inverse_color(&mut pixels, width, *bits, data),
            Transform::SubtractGreen => {
                for p in &mut pixels {
                    let green = (*p >> 8) & 0xff;
                    *p = (*p & 0xff00ff00) | (((*p & 0x00ff00ff) + (green << 16 | green)) & 0x00ff00ff);
                }
            }
            Transform::ColorIndexing { bits, table } => pixels = inverse_indexing(&pixels, width, height, *bits, table),
        }
    }
    Ok(pixels)
}

/// Per-channel sum, modulo 256.
#[inline]
fn add_pixels(a: u32, b: u32) -> u32 {
    (((a & 0xff00ff00).wrapping_add(b & 0xff00ff00)) & 0xff00ff00)
        | (((a & 0x00ff00ff) + (b & 0x00ff00ff)) & 0x00ff00ff)
}

#[inline]
fn average2(a: u32, b: u32) -> u32 {
    (((a ^ b) & 0xfefefefe) >> 1) + (a & b)
}

#[inline]
fn channels(p: u32) -> [i32; 4] {
    [(p >> 24) as i32, (p >> 16 & 0xff) as i32, (p >> 8 & 0xff) as i32, (p & 0xff) as i32]
}

#[inline]
fn pack(c: [i32; 4]) -> u32 {
    (c[0] as u32) << 24 | (c[1] as u32) << 16 | (c[2] as u32) << 8 | c[3] as u32
}

/// Section 4.1, predictor 11.
fn select(left: u32, top: u32, top_left: u32) -> u32 {
    let (l, t, tl) = (channels(left), channels(top), channels(top_left));
    let mut to_left = 0;
    let mut to_top = 0;
    for i in 0..4 {
        to_left += (t[i] - tl[i]).abs();
        to_top += (l[i] - tl[i]).abs();
    }
    if to_left < to_top { left } else { top }
}

fn clamp_add_subtract_full(a: u32, b: u32, c: u32) -> u32 {
    let (a, b, c) = (channels(a), channels(b), channels(c));
    pack(std::array::from_fn(|i| (a[i] + b[i] - c[i]).clamp(0, 255)))
}

fn clamp_add_subtract_half(a: u32, b: u32) -> u32 {
    let (a, b) = (channels(a), channels(b));
    pack(std::array::from_fn(|i| (a[i] + (a[i] - b[i]) / 2).clamp(0, 255)))
}

/// Section 4.1.
fn inverse_predictor(px: &mut [u32], width: usize, height: usize, bits: u32, modes: &[u32]) {
    if px.len() < width * height || width == 0 {
        return;
    }
    px[0] = add_pixels(px[0], 0xff000000);
    for x in 1..width {
        px[x] = add_pixels(px[x], px[x - 1]);
    }
    let tiles_w = div_round_up(width, bits);
    for y in 1..height {
        let row = y * width;
        px[row] = add_pixels(px[row], px[row - width]);
        let tile_row = &modes[(y >> bits) * tiles_w..];
        for x in 1..width {
            let i = row + x;
            let (l, t) = (px[i - 1], px[i - width]);
            // For the last column, "top right" is the row's first pixel.
            let tr = || px[i - width + 1];
            let tl = || px[i - width - 1];
            let prediction = match (tile_row[x >> bits] >> 8) & 0xf {
                0 => 0xff000000,
                1 => l,
                2 => t,
                3 => tr(),
                4 => tl(),
                5 => average2(average2(l, tr()), t),
                6 => average2(l, tl()),
                7 => average2(l, t),
                8 => average2(tl(), t),
                9 => average2(t, tr()),
                10 => average2(average2(l, tl()), average2(t, tr())),
                11 => select(l, t, tl()),
                12 => clamp_add_subtract_full(l, t, tl()),
                13 => clamp_add_subtract_half(average2(l, t), tl()),
                // 14 and 15 are not used by encoders; libwebp treats them as 0.
                _ => 0xff000000,
            };
            px[i] = add_pixels(px[i], prediction);
        }
    }
}

/// Section 4.2.
fn inverse_color(px: &mut [u32], width: usize, bits: u32, data: &[u32]) {
    let delta = |t: u32, c: u32| ((i32::from(t as u8 as i8) * i32::from(c as u8 as i8)) >> 5) as u32;
    let tiles_w = div_round_up(width, bits);
    for (y, row) in px.chunks_exact_mut(width).enumerate() {
        let tile_row = &data[(y >> bits) * tiles_w..];
        for (x, p) in row.iter_mut().enumerate() {
            let m = tile_row[x >> bits];
            let (green_to_red, green_to_blue, red_to_blue) = (m & 0xff, (m >> 8) & 0xff, (m >> 16) & 0xff);
            let argb = *p;
            let green = (argb >> 8) & 0xff;
            let red = ((argb >> 16).wrapping_add(delta(green_to_red, green))) & 0xff;
            let blue = argb.wrapping_add(delta(green_to_blue, green)).wrapping_add(delta(red_to_blue, red)) & 0xff;
            *p = (argb & 0xff00ff00) | red << 16 | blue;
        }
    }
}

/// Section 4.4: palette lookup, unpacking 2, 4 or 8 pixels per byte.
fn inverse_indexing(px: &[u32], width: usize, height: usize, bits: u32, table: &[u32]) -> Vec<u32> {
    let packed_w = div_round_up(width, bits);
    let mut out = vec![0u32; width * height];
    let per_pixel = 8 >> bits;
    let mask = (1u32 << per_pixel) - 1;
    for (y, row) in out.chunks_exact_mut(width).enumerate() {
        let packed = &px[y * packed_w..(y + 1) * packed_w];
        for (x, p) in row.iter_mut().enumerate() {
            let shift = per_pixel * (x as u32 & ((1 << bits) - 1));
            let index = (packed[x >> bits] >> 8 >> shift) & mask;
            *p = table[index as usize];
        }
    }
    out
}

/// A `VP8L` chunk (section 3): signature, size, then the image stream. ARGB.
pub(super) fn decode(data: &[u8]) -> Result<(u32, u32, Vec<u32>), ImageError> {
    if data.len() < 5 {
        return Err(ImageError::Truncated);
    }
    if data[0] != 0x2f {
        return Err(ImageError::Invalid("VP8L signature"));
    }
    let mut br = BitReader::new(&data[1..]);
    let width = br.read(14) + 1;
    let height = br.read(14) + 1;
    let _alpha_is_used = br.read(1);
    if br.read(3) != 0 {
        return Err(ImageError::Unsupported("VP8L version"));
    }
    crate::check_size(width, height)?;
    let pixels = decode_image_stream(&mut br, width as usize, height as usize)?;
    Ok((width, height, pixels))
}

/// The alpha plane of an `ALPH` chunk with compression method 1: an image
/// stream without header whose green channel is the alpha.
pub(super) fn decode_alpha(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>, ImageError> {
    let mut br = BitReader::new(data);
    let pixels = decode_image_stream(&mut br, width, height)?;
    Ok(pixels.iter().map(|p| (p >> 8) as u8).collect())
}
