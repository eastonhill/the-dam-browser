//! JPEG (ITU-T T.81) as wrapped by JFIF, Exif and Adobe: baseline, extended
//! sequential and progressive DCT with Huffman or arithmetic coding, 8 or 12
//! bits per sample; lossless (Huffman-coded, 2 to 16 bits per sample); and
//! the hierarchical mode of annex J (see `hierarchical.rs`). Samples of
//! more than 8 bits are rounded to 8.

mod arith;
mod hierarchical;
mod lossless;

use crate::colour::{icc_transform, join_jpeg_icc};
use crate::exif::{exif_orientation, orient};
use crate::{Image, ImageError, check_size, u16be};
use std::num::Wrapping;

/// Figure A.6: the order in which a block's coefficients are stored.
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21,
    28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54,
    47, 55, 62, 63,
];

/// Bits resolved by the first Huffman lookup.
const FAST_BITS: u32 = 9;

/// A Huffman table (annex C), decoded as in annex F.2.2.3 with a lookup
/// table in front for the short codes.
struct Huffman {
    /// `length << 8 | symbol` for every 9-bit prefix starting with a short code, else 0.
    fast: [u16; 1 << FAST_BITS],
    /// Largest code of each length, or -1.
    max_code: [i32; 17],
    /// `symbols` index of a code is `offset[length] + code`.
    offset: [i32; 17],
    symbols: Vec<u8>,
}

impl Huffman {
    fn new(counts: &[u8], symbols: &[u8]) -> Result<Huffman, ImageError> {
        let mut h =
            Huffman { fast: [0; 1 << FAST_BITS], max_code: [-1; 17], offset: [0; 17], symbols: symbols.to_vec() };
        let mut code = 0u32;
        let mut k = 0usize;
        for len in 1..=16u32 {
            let n = u32::from(counts[len as usize - 1]);
            if code + n > 1 << len {
                return Err(ImageError::Invalid("JPEG Huffman table"));
            }
            h.offset[len as usize] = k as i32 - code as i32;
            for _ in 0..n {
                if len <= FAST_BITS {
                    let first = (code << (FAST_BITS - len)) as usize;
                    h.fast[first..first + (1 << (FAST_BITS - len))].fill((len as u16) << 8 | u16::from(symbols[k]));
                }
                code += 1;
                k += 1;
            }
            if n > 0 {
                h.max_code[len as usize] = code as i32 - 1;
            }
            code <<= 1;
        }
        Ok(h)
    }
}

/// The entropy-coded data was damaged; the rest of the scan is given up.
struct Corrupt;

/// MSB-first bit reader over entropy-coded data. Undoes byte stuffing
/// (`FF 00` is a data byte `FF`, B.1.1.5) and stops at markers: from there on
/// it supplies zero bits, so a truncated scan decodes to something bounded.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bits: u64,
    count: u32,
    at_marker: bool,
    /// How many of the bits in `bits` (the last ones) are made-up zeros.
    padding: u64,
}

impl BitReader<'_> {
    fn refill(&mut self) {
        // Fast path: when the next eight bytes hold no `FF` (no stuffing, no
        // marker), take as many of them as fit in one go.
        if !self.at_marker
            && self.count < 56
            && let Some(chunk) = self.data.get(self.pos..self.pos + 8)
        {
            let v = u64::from_be_bytes(chunk.try_into().unwrap_or_default());
            let inverted = !v;
            let has_ff = inverted.wrapping_sub(0x0101_0101_0101_0101) & !inverted & 0x8080_8080_8080_8080 != 0;
            if !has_ff {
                let n = (63 - self.count) / 8;
                self.bits = self.bits << (8 * n) | v >> (64 - 8 * n);
                self.count += 8 * n;
                self.pos += n as usize;
                return;
            }
        }
        while self.count <= 56 {
            let mut byte = 0;
            if !self.at_marker {
                match (self.data.get(self.pos), self.data.get(self.pos + 1)) {
                    (Some(0xff), Some(0)) => {
                        byte = 0xff;
                        self.pos += 2;
                    }
                    (Some(0xff), _) | (None, _) => self.at_marker = true,
                    (Some(&b), _) => {
                        byte = b;
                        self.pos += 1;
                    }
                }
            }
            if self.at_marker {
                self.padding += 8;
            }
            self.bits = self.bits << 8 | u64::from(byte);
            self.count += 8;
        }
    }

    /// True once made-up bits have been consumed: the data has run out.
    fn exhausted(&self) -> bool {
        self.padding > u64::from(self.count)
    }

    /// Read `n` <= 16 bits.
    #[inline(always)]
    fn get(&mut self, n: u32) -> i32 {
        if n == 0 {
            return 0;
        }
        if self.count < n {
            self.refill();
        }
        self.count -= n;
        ((self.bits >> self.count) & ((1 << n) - 1)) as i32
    }

    /// Read an `n`-bit value in the sign-magnitude form of F.2.2.1 (EXTEND).
    #[inline(always)]
    fn receive_extend(&mut self, n: u32) -> i32 {
        let v = self.get(n);
        if n > 0 && v < 1 << (n - 1) { v - (1 << n) + 1 } else { v }
    }

    #[inline(always)]
    fn decode(&mut self, h: &Huffman) -> Result<u8, Corrupt> {
        if self.count < 16 {
            self.refill();
        }
        let peek = ((self.bits >> (self.count - 16)) & 0xffff) as u32;
        let e = h.fast[(peek >> (16 - FAST_BITS)) as usize];
        if e != 0 {
            self.count -= u32::from(e >> 8);
            return Ok(e as u8);
        }
        for len in FAST_BITS + 1..=16 {
            let code = (peek >> (16 - len)) as i32;
            if code <= h.max_code[len as usize] {
                self.count -= len;
                return h.symbols.get((h.offset[len as usize] + code) as usize).copied().ok_or(Corrupt);
            }
        }
        Err(Corrupt)
    }

    /// At a restart interval boundary: drop the bit buffer and step over the
    /// RSTn marker numbered `expected` (searching for it if the data in
    /// between was damaged). See [`find_restart`].
    fn restart(&mut self, expected: u8) -> Restart {
        self.bits = 0;
        self.count = 0;
        self.padding = 0;
        let (outcome, pos) = find_restart(self.data, self.pos, expected);
        self.pos = pos;
        // Lost data reads as zeros up to the marker that is still ahead.
        self.at_marker = outcome != Restart::Resync;
        outcome
    }

    /// Whether the reader has stopped at a restart marker (rather than at
    /// another marker or the end of the data).
    fn at_restart_marker(&self) -> bool {
        // Fill bytes may come first.
        let rest = self.data.get(self.pos..).unwrap_or_default();
        rest.first() == Some(&0xff) && rest.iter().find(|&&b| b != 0xff).is_some_and(|b| (0xd0..=0xd7).contains(b))
    }
}

/// What a restart interval boundary found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restart {
    /// The expected RSTn marker: carry on after it.
    Resync,
    /// A later RSTn: the data of this interval (or of several) was lost.
    /// The marker is left for a later boundary, and the interval in between
    /// is skipped.
    Lost,
    /// Some other marker or the end of the data: the scan is over.
    End,
}

/// Look for the RSTn marker numbered `expected` (0 to 7) at or after `pos`,
/// as libjpeg's `jpeg_resync_to_restart` does: a marker one or two numbers
/// ahead means data was lost (it is left where it is); one or two behind is
/// stale (skipped, and the search goes on); one further off is taken to be
/// the expected one. Fill bytes (`FF FF`) before a marker are allowed
/// (B.1.1.2). Returns the outcome and where reading resumes.
fn find_restart(data: &[u8], mut pos: usize, expected: u8) -> (Restart, usize) {
    loop {
        pos = next_marker(data, pos, false);
        match data.get(pos + 1) {
            Some(&m @ 0xd0..=0xd7) => match (m - 0xd0).wrapping_sub(expected) & 7 {
                1 | 2 => return (Restart::Lost, pos),
                6 | 7 => pos += 2,
                _ => return (Restart::Resync, pos + 2),
            },
            _ => return (Restart::End, pos),
        }
    }
}

/// Position of the next marker (the `FF` byte) at or after `pos`, skipping
/// stuffed bytes and, if `skip_restarts`, RSTn markers. The data length if
/// there is none.
fn next_marker(data: &[u8], mut pos: usize, skip_restarts: bool) -> usize {
    while pos + 1 < data.len() {
        if data[pos] == 0xff {
            match data[pos + 1] {
                0 | 0xff => {}
                0xd0..=0xd7 if skip_restarts => {}
                _ => return pos,
            }
        }
        pos += 1;
    }
    data.len()
}

#[derive(Default)]
struct Component {
    id: u8,
    /// Sampling factors (A.1.1).
    h: usize,
    v: usize,
    /// Quantisation table selector, and the table itself (in natural order)
    /// as it stood when the component was first scanned.
    tq: usize,
    quant: Option<[u16; 64]>,
    /// Size in blocks when part of an interleaved scan (whole MCUs)...
    blocks_w: usize,
    blocks_h: usize,
    /// ...and in a scan of its own (just enough to cover the image).
    own_w: usize,
    own_h: usize,
    /// Size in samples.
    width: usize,
    height: usize,
    /// Decoded samples, `blocks_w * 8` by `blocks_h * 8`.
    plane: Vec<u8>,
    /// Progressive only: the coefficients of all blocks, in natural order.
    coefs: Vec<i16>,
    /// Lossless only: the samples, `width` by `height`, and the point
    /// transform (how far they are to be shifted up).
    samples: Vec<u16>,
    point_transform: u32,
}

#[derive(Default)]
struct Decoder {
    width: usize,
    height: usize,
    progressive: bool,
    /// Arithmetic coding (SOF9, SOF10) instead of Huffman.
    arithmetic: bool,
    /// Lossless (SOF3, SOF7), with this many bits per sample.
    lossless: bool,
    precision: u32,
    /// DCT samples are reconstructed at full precision (rather than straight
    /// into 8-bit planes): for 12-bit samples and in hierarchical mode.
    wide: bool,
    /// A differential frame of the hierarchical mode (annex J).
    differential: bool,
    hierarchy: Option<hierarchical::Hierarchy>,
    conditioning: arith::Conditioning,
    components: Vec<Component>,
    h_max: usize,
    v_max: usize,
    quant: [Option<[u16; 64]>; 4],
    dc_tables: [Option<Huffman>; 4],
    ac_tables: [Option<Huffman>; 4],
    restart_interval: usize,
    /// From the Adobe APP14 segment: 0 = none, 1 = YCbCr, 2 = YCCK.
    adobe_transform: Option<u8>,
    jfif: bool,
    orientation: u8,
    scans: usize,
    /// APP2 `ICC_PROFILE` pieces: sequence number, count, data.
    icc: Vec<(u8, u8, Vec<u8>)>,
}

pub(crate) fn decode(data: &[u8]) -> Result<Image, ImageError> {
    parse(data)?.finish()
}

/// A JPEG's components at full size, before any colour conversion: for
/// TIFF, which says itself what colour space they are in.
pub(crate) struct Planes {
    pub width: usize,
    pub height: usize,
    pub planes: Vec<Vec<u8>>,
}

pub(crate) fn decode_planes(data: &[u8]) -> Result<Planes, ImageError> {
    let mut d = parse(data)?;
    let planes = d.planes()?;
    Ok(Planes { width: d.width, height: d.height, planes })
}

/// Read the segments and decode the scans of a JPEG stream.
fn parse(data: &[u8]) -> Result<Decoder, ImageError> {
    let mut d = Decoder::default();
    let mut pos = 2;
    // B.1.1.3: segments are a marker, a two-byte length (counting itself), data.
    loop {
        pos = next_marker(data, pos, true);
        let Some(&marker) = data.get(pos + 1) else { break };
        pos += 2;
        if marker == 0xd9 {
            break;
        }
        if marker == 0xd8 || marker == 0x01 {
            continue;
        }
        let Some(len) = u16be(data, pos).map(usize::from) else { break };
        let Some(seg) = data.get(pos + 2..pos + len) else {
            // A segment cut off by the end of the file. Show what was decoded.
            break;
        };
        pos += len;
        match marker {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9 | 0xca | 0xcd | 0xce => d.frame(marker, seg)?,
            0xcb | 0xcf => return Err(ImageError::Unsupported("arithmetic-coded lossless JPEG")),
            0xde => d.define_hierarchy(seg)?,
            0xdf => d.expand(seg)?,
            0xcc => d.arithmetic_conditioning(seg)?,
            0xc4 => d.huffman_tables(seg)?,
            0xdb => d.quant_tables(seg)?,
            0xdd => d.restart_interval = u16be(seg, 0).map_or(0, usize::from),
            0xda => pos = d.scan(seg, data, pos)?,
            0xe0 => d.jfif |= seg.starts_with(b"JFIF\0"),
            0xe1 if seg.starts_with(b"Exif\0\0") => d.orientation = exif_orientation(&seg[6..]).unwrap_or(1),
            0xee if seg.starts_with(b"Adobe") => d.adobe_transform = seg.get(11).copied(),
            0xe2 if seg.starts_with(b"ICC_PROFILE\0") && seg.len() >= 14 && d.icc.len() < 256 => {
                d.icc.push((seg[12], seg[13], seg[14..].to_vec()));
            }
            _ => {}
        }
    }
    if d.components.is_empty() {
        return Err(if pos >= data.len() {
            ImageError::Truncated
        } else {
            ImageError::Invalid("JPEG without a frame")
        });
    }
    if d.scans == 0 {
        return Err(ImageError::Truncated);
    }
    Ok(d)
}

impl Decoder {
    /// Frame header (B.2.2).
    fn frame(&mut self, marker: u8, seg: &[u8]) -> Result<(), ImageError> {
        let differential = matches!(marker, 0xc5..=0xc7 | 0xcd..=0xcf);
        if self.hierarchy.is_some() {
            // The frame before is complete: it becomes the reference.
            if !self.components.is_empty() {
                self.end_hierarchical_frame()?;
            }
            self.components.clear();
            self.start_hierarchical_frame();
        } else if differential {
            return Err(ImageError::Invalid("JPEG differential frame without DHP"));
        } else if !self.components.is_empty() {
            return Err(ImageError::Invalid("JPEG with several frames"));
        }
        if seg.len() < 6 {
            return Err(ImageError::Truncated);
        }
        self.differential = differential;
        self.lossless = matches!(marker, 0xc3 | 0xc7);
        self.precision = u32::from(seg[0]);
        let precision_ok =
            if self.lossless { (2..=16).contains(&self.precision) } else { matches!(self.precision, 8 | 12) };
        if !precision_ok {
            return Err(ImageError::Unsupported("JPEG sample precision"));
        }
        if let Some(h) = &self.hierarchy
            && h.precision != self.precision
        {
            return Err(ImageError::Invalid("JPEG hierarchical frames of different precisions"));
        }
        self.wide = self.precision != 8 || self.hierarchy.is_some();
        let (height, width) =
            (u32::from(u16::from_be_bytes([seg[1], seg[2]])), u32::from(u16::from_be_bytes([seg[3], seg[4]])));
        // A zero height means "defined later by a DNL marker", which nobody writes.
        check_size(width, height)?;
        (self.width, self.height) = (width as usize, height as usize);
        self.progressive = matches!(marker, 0xc2 | 0xc6 | 0xca | 0xce);
        self.arithmetic = marker >= 0xc8;
        let n = usize::from(seg[5]);
        if !matches!(n, 1 | 3 | 4) {
            return Err(ImageError::Unsupported("JPEG component count"));
        }
        let spec = seg.get(6..6 + n * 3).ok_or(ImageError::Truncated)?;
        for c in spec.as_chunks::<3>().0.iter() {
            let (h, v, tq) = (usize::from(c[1] >> 4), usize::from(c[1] & 15), usize::from(c[2]));
            if !(1..=4).contains(&h) || !(1..=4).contains(&v) || tq > 3 {
                return Err(ImageError::Invalid("JPEG frame component"));
            }
            self.components.push(Component { id: c[0], h, v, tq, ..Default::default() });
        }
        if n == 1 {
            // A lone component is never interleaved; its factors mean nothing.
            self.components[0].h = 1;
            self.components[0].v = 1;
        }
        if self.lossless && self.components.iter().any(|c| (c.h, c.v) != (1, 1)) {
            return Err(ImageError::Unsupported("subsampled lossless JPEG"));
        }
        self.h_max = self.components.iter().map(|c| c.h).max().unwrap_or(1);
        self.v_max = self.components.iter().map(|c| c.v).max().unwrap_or(1);
        let mcus_x = self.width.div_ceil(8 * self.h_max);
        let mcus_y = self.height.div_ceil(8 * self.v_max);
        for c in &mut self.components {
            c.blocks_w = mcus_x * c.h;
            c.blocks_h = mcus_y * c.v;
            c.width = (self.width * c.h).div_ceil(self.h_max);
            c.height = (self.height * c.v).div_ceil(self.v_max);
            c.own_w = c.width.div_ceil(8);
            c.own_h = c.height.div_ceil(8);
            // Mid-grey where nothing gets decoded.
            c.plane = vec![128; c.blocks_w * c.blocks_h * 64];
            // Arithmetic-coded scans are decoded to coefficients too, and
            // so are those reconstructed at full precision.
            if (self.progressive || self.arithmetic || self.wide) && !self.lossless {
                c.coefs = vec![0; c.blocks_w * c.blocks_h * 64];
            }
            if self.lossless {
                c.samples = vec![0; self.width * self.height];
            }
        }
        Ok(())
    }

    /// DQT (B.2.4.1): one or more tables of 8- or 16-bit values in zigzag order.
    fn quant_tables(&mut self, mut seg: &[u8]) -> Result<(), ImageError> {
        while let Some(&pt) = seg.first() {
            let (wide, id) = (pt >> 4 != 0, usize::from(pt & 15));
            let size = if wide { 128 } else { 64 };
            if id > 3 || seg.len() < 1 + size {
                return Err(ImageError::Invalid("JPEG quantisation table"));
            }
            let mut table = [0u16; 64];
            for (i, &natural) in ZIGZAG.iter().enumerate() {
                table[usize::from(natural)] =
                    if wide { u16::from_be_bytes([seg[1 + i * 2], seg[2 + i * 2]]) } else { u16::from(seg[1 + i]) };
            }
            self.quant[id] = Some(table);
            seg = &seg[1 + size..];
        }
        Ok(())
    }

    /// DAC (B.2.4.3): conditioning of the arithmetic coder's DC and AC statistics.
    fn arithmetic_conditioning(&mut self, seg: &[u8]) -> Result<(), ImageError> {
        for &[tc_tb, cs] in seg.as_chunks::<2>().0 {
            let (class, id) = (tc_tb >> 4, usize::from(tc_tb & 15));
            if id > 3 {
                return Err(ImageError::Invalid("JPEG arithmetic conditioning"));
            }
            match class {
                0 if cs & 15 <= cs >> 4 => {
                    self.conditioning.dc_l[id] = cs & 15;
                    self.conditioning.dc_u[id] = cs >> 4;
                }
                1 if (1..=63).contains(&cs) => self.conditioning.ac_k[id] = cs,
                _ => return Err(ImageError::Invalid("JPEG arithmetic conditioning")),
            }
        }
        Ok(())
    }

    /// DHT (B.2.4.2): tables as 16 counts of codes per length, then the symbols.
    fn huffman_tables(&mut self, mut seg: &[u8]) -> Result<(), ImageError> {
        while let Some(&tc_th) = seg.first() {
            let (class, id) = (tc_th >> 4, usize::from(tc_th & 15));
            let counts = seg.get(1..17).ok_or(ImageError::Invalid("JPEG Huffman table"))?;
            let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
            let symbols = seg.get(17..17 + total).ok_or(ImageError::Invalid("JPEG Huffman table"))?;
            if class > 1 || id > 3 {
                return Err(ImageError::Invalid("JPEG Huffman table"));
            }
            let table = Some(Huffman::new(counts, symbols)?);
            if class == 0 {
                self.dc_tables[id] = table
            } else {
                self.ac_tables[id] = table
            }
            seg = &seg[17 + total..];
        }
        Ok(())
    }

    /// Scan header (B.2.3) and the entropy-coded data after it, which starts
    /// at `pos`. Returns where the data ends. Damage inside the data ends
    /// the scan early but is not an error: later scans may still be fine.
    fn scan(&mut self, seg: &[u8], data: &[u8], pos: usize) -> Result<usize, ImageError> {
        if self.components.is_empty() {
            return Err(ImageError::Invalid("JPEG scan before frame"));
        }
        let n = usize::from(*seg.first().ok_or(ImageError::Truncated)?);
        if n == 0 || n > self.components.len() || seg.len() < 1 + n * 2 + 3 {
            return Err(ImageError::Invalid("JPEG scan header"));
        }
        // (component index, DC table, AC table)
        let mut parts = Vec::with_capacity(n);
        for spec in seg[1..1 + n * 2].as_chunks::<2>().0.iter() {
            let index = self
                .components
                .iter()
                .position(|c| c.id == spec[0])
                .ok_or(ImageError::Invalid("JPEG scan component"))?;
            let (td, ta) = (usize::from(spec[1] >> 4), usize::from(spec[1] & 15));
            if td > 3 || ta > 3 || parts.iter().any(|&(i, _, _)| i == index) {
                return Err(ImageError::Invalid("JPEG scan header"));
            }
            let c = &mut self.components[index];
            if c.quant.is_none() {
                c.quant = self.quant[c.tq];
            }
            parts.push((index, td, ta));
        }
        // Spectral selection and successive approximation (G.1.1.1); fixed for sequential.
        let (mut ss, mut se, mut ah, mut al) = (0usize, 63usize, 0u32, 0u32);
        if self.progressive {
            let p = &seg[1 + n * 2..];
            (ss, se, ah, al) = (usize::from(p[0]), usize::from(p[1]), u32::from(p[2] >> 4), u32::from(p[2] & 15));
            if ss > se || se > 63 || al > 13 || ah > 13 || (ss == 0 && se != 0) || (ss > 0 && n != 1) {
                return Err(ImageError::Invalid("JPEG progressive scan parameters"));
            }
        }
        if self.lossless {
            // H.2.2: the predictor in place of Ss, the point transform in Al.
            let p = &seg[1 + n * 2..];
            let (predictor, pt) = (usize::from(p[0]), u32::from(p[2] & 15));
            // Differential frames code the differences without prediction
            // (J.2.3.2): the predictor is zero.
            let predictor = if self.differential { 0 } else { predictor };
            if (!(1..=7).contains(&predictor) && !self.differential) || pt >= self.precision {
                return Err(ImageError::Invalid("JPEG lossless scan parameters"));
            }
            if parts.iter().any(|&(_, td, _)| self.dc_tables[td].is_none()) {
                return Err(ImageError::Invalid("JPEG scan uses an undefined Huffman table"));
            }
            for &(index, _, _) in &parts {
                self.components[index].point_transform = pt;
            }
            self.scans += 1;
            return Ok(self.lossless_scan(&parts, predictor, pt, data, pos));
        }
        let needs_dc = ss == 0 && ah == 0;
        let needs_ac = se > 0;
        for &(_, td, ta) in &parts {
            if self.arithmetic {
                break;
            }
            if (needs_dc && self.dc_tables[td].is_none()) || (needs_ac && self.ac_tables[ta].is_none()) {
                return Err(ImageError::Invalid("JPEG scan uses an undefined Huffman table"));
            }
        }
        self.scans += 1;
        if self.arithmetic {
            return Ok(self.arithmetic_scan(&parts, (ss, se, ah, al), data, pos));
        }

        // A.2: one component alone is scanned block by block; several are
        // interleaved, each MCU holding h x v blocks of every component.
        let single = n == 1;
        let first = &self.components[parts[0].0];
        let (mcus_x, mcus_y) =
            if single { (first.own_w, first.own_h) } else { (first.blocks_w / first.h, first.blocks_h / first.v) };
        let mut rd = BitReader { data, pos, bits: 0, count: 0, at_marker: false, padding: 0 };
        let mut pred = [0i32; 4];
        let mut eob_run = 0u32;
        let mut damaged = false;
        let mut block = [0i32; 64];
        let mut next_rst = 0u8;
        'scan: for mcu in 0..mcus_x * mcus_y {
            if self.restart_interval > 0 && mcu > 0 && mcu.is_multiple_of(self.restart_interval) {
                let outcome = rd.restart(next_rst);
                next_rst = (next_rst + 1) & 7;
                if outcome == Restart::End {
                    break;
                }
                pred = [0; 4];
                eob_run = 0;
                damaged = outcome == Restart::Lost;
            }
            if damaged {
                continue;
            }
            // Stop when the data runs out, rather than decode zeros for the
            // rest of a possibly huge image: what is missing stays grey.
            // An interval cut short by its restart marker only loses the rest
            // of that interval.
            if rd.exhausted() {
                if self.restart_interval > 0 && rd.at_restart_marker() {
                    damaged = true;
                    continue;
                }
                break;
            }
            let (mx, my) = (mcu % mcus_x, mcu / mcus_x);
            for (slot, &(index, td, ta)) in parts.iter().enumerate() {
                let c = &mut self.components[index];
                let (bh, bv) = if single { (1, 1) } else { (c.h, c.v) };
                for sub in 0..bh * bv {
                    let (bx, by) = (mx * bh + sub % bh, my * bv + sub / bh);
                    let dc = self.dc_tables[td].as_ref();
                    let ac = self.ac_tables[ta].as_ref();
                    let result = if self.progressive {
                        let coefs = &mut c.coefs[(by * c.blocks_w + bx) * 64..][..64];
                        match (ss == 0, ah == 0) {
                            (true, true) => {
                                if self.differential {
                                    pred[slot] = 0;
                                }
                                dc.map_or(Err(Corrupt), |dc| dc_first(&mut rd, dc, &mut pred[slot], al, coefs))
                            }
                            (true, false) => {
                                if rd.get(1) != 0 {
                                    coefs[0] |= 1 << al;
                                }
                                Ok(())
                            }
                            (false, true) => {
                                ac.map_or(Err(Corrupt), |ac| ac_first(&mut rd, ac, &mut eob_run, ss, se, al, coefs))
                            }
                            (false, false) => {
                                ac.map_or(Err(Corrupt), |ac| ac_refine(&mut rd, ac, &mut eob_run, ss, se, al, coefs))
                            }
                        }
                    } else if self.wide {
                        // Kept as quantised coefficients, dequantised later.
                        if self.differential {
                            pred[slot] = 0;
                        }
                        match (dc, ac) {
                            (Some(dc), Some(ac)) => {
                                let r = sequential_block(&mut rd, dc, ac, &mut pred[slot], &UNIT_QUANT, &mut block);
                                let coefs = &mut c.coefs[(by * c.blocks_w + bx) * 64..][..64];
                                for (q, &b) in coefs.iter_mut().zip(&block) {
                                    *q = b as i16;
                                }
                                r
                            }
                            _ => Err(Corrupt),
                        }
                    } else {
                        let quant = c.quant.as_ref();
                        match (dc, ac, quant) {
                            (Some(dc), Some(ac), Some(quant)) => {
                                let r = sequential_block(&mut rd, dc, ac, &mut pred[slot], quant, &mut block);
                                if r.is_ok() {
                                    idct(&block, &mut c.plane[by * 8 * c.blocks_w * 8 + bx * 8..], c.blocks_w * 8);
                                }
                                r
                            }
                            _ => Err(Corrupt),
                        }
                    };
                    if result.is_err() {
                        // Without restart markers there is no way to find our
                        // feet again; with them, skip to the next one.
                        if self.restart_interval == 0 {
                            break 'scan;
                        }
                        damaged = true;
                        continue 'scan;
                    }
                }
            }
        }
        Ok(next_marker(data, rd.pos, true))
    }

    /// The entropy-coded data of an arithmetic-coded scan, as in [`Self::scan`].
    fn arithmetic_scan(
        &mut self,
        parts: &[(usize, usize, usize)],
        (ss, se, ah, al): (usize, usize, u32, u32),
        data: &[u8],
        pos: usize,
    ) -> usize {
        let single = parts.len() == 1;
        let first = &self.components[parts[0].0];
        let (mcus_x, mcus_y) =
            if single { (first.own_w, first.own_h) } else { (first.blocks_w / first.h, first.blocks_h / first.v) };
        let mut d = arith::Decoder::new(data, pos);
        let mut model = arith::Model::new();
        let cond = self.conditioning;
        let mut damaged = false;
        let mut next_rst = 0u8;
        'scan: for mcu in 0..mcus_x * mcus_y {
            if self.restart_interval > 0 && mcu > 0 && mcu.is_multiple_of(self.restart_interval) {
                let outcome = d.restart(next_rst);
                next_rst = (next_rst + 1) & 7;
                if outcome == Restart::End {
                    break;
                }
                model = arith::Model::new();
                damaged = outcome == Restart::Lost;
            }
            if damaged {
                continue;
            }
            let (mx, my) = (mcu % mcus_x, mcu / mcus_x);
            for (slot, &(index, td, ta)) in parts.iter().enumerate() {
                let c = &mut self.components[index];
                let (bh, bv) = if single { (1, 1) } else { (c.h, c.v) };
                for sub in 0..bh * bv {
                    let (bx, by) = (mx * bh + sub % bh, my * bv + sub / bh);
                    let coefs = &mut c.coefs[(by * c.blocks_w + bx) * 64..][..64];
                    if self.differential {
                        // DC coded directly, without prediction (J.2.3.1).
                        model.forget_dc(slot);
                    }
                    let result = if !self.progressive {
                        model.dc(&mut d, slot, td, &cond).and_then(|dc| {
                            coefs[0] = dc as i16;
                            model.ac_first(&mut d, ta, cond.ac_k[ta], (1, 63, 0), coefs)
                        })
                    } else {
                        match (ss == 0, ah == 0) {
                            (true, true) => model.dc(&mut d, slot, td, &cond).map(|dc| {
                                coefs[0] = dc.wrapping_shl(al) as i16;
                            }),
                            (true, false) => {
                                model.dc_refine(&mut d, al, coefs);
                                Ok(())
                            }
                            (false, true) => model.ac_first(&mut d, ta, cond.ac_k[ta], (ss, se, al), coefs),
                            (false, false) => model.ac_refine(&mut d, ta, (ss, se, al), coefs),
                        }
                    };
                    if result.is_err() {
                        // As libjpeg: nothing more until the next restart marker.
                        if self.restart_interval == 0 {
                            break 'scan;
                        }
                        damaged = true;
                        continue 'scan;
                    }
                }
            }
        }
        next_marker(data, d.pos, true)
    }

    /// After the last scan: the components' samples, as 8-bit planes at
    /// full size.
    fn planes(&mut self) -> Result<Vec<Vec<u8>>, ImageError> {
        if self.hierarchy.is_some() {
            self.end_hierarchical_frame()?;
            self.hierarchical_output()?;
        } else if self.wide {
            for i in 0..self.components.len() {
                let samples = self.reconstruct(&self.components[i])?;
                let c = &mut self.components[i];
                let stride = c.blocks_w * 8;
                for (y, row) in samples.chunks_exact(c.width.max(1)).enumerate() {
                    for (x, &v) in row.iter().enumerate() {
                        c.plane[y * stride + x] = to_8_bits(v, self.precision, self.lossless);
                    }
                }
                c.coefs = Vec::new();
                c.samples = Vec::new();
            }
        } else {
            self.idct_planes()?;
        }
        let (w, h) = (self.width, self.height);
        let mut planes = Vec::with_capacity(self.components.len());
        for c in &mut self.components {
            planes.push(upsample(c, self.h_max, self.v_max, w, h));
            c.plane = Vec::new();
        }
        Ok(planes)
    }

    /// 8-bit samples: inverse-transform progressive (and arithmetic-coded)
    /// coefficients; scale lossless samples.
    fn idct_planes(&mut self) -> Result<(), ImageError> {
        let mut block = [0i32; 64];
        for c in &mut self.components {
            if self.lossless {
                let stride = c.blocks_w * 8;
                for (y, row) in c.samples.chunks_exact(self.width).enumerate() {
                    for (x, &v) in row.iter().enumerate() {
                        let v = (u32::from(v) << c.point_transform) as u16;
                        c.plane[y * stride + x] = lossless::to_8_bits(v, self.precision);
                    }
                }
                c.samples = Vec::new();
                continue;
            }
            let Some(quant) = c.quant.or(self.quant[c.tq]) else {
                return Err(ImageError::Invalid("JPEG quantisation table missing"));
            };
            if c.coefs.is_empty() {
                continue;
            }
            let stride = c.blocks_w * 8;
            for (i, coefs) in c.coefs.as_chunks::<64>().0.iter().enumerate() {
                for k in 0..64 {
                    block[k] = i32::from(coefs[k]) * i32::from(quant[k]);
                }
                let (bx, by) = (i % c.blocks_w, i / c.blocks_w);
                idct(&block, &mut c.plane[by * 8 * stride + bx * 8..], stride);
            }
            c.coefs = Vec::new();
        }
        Ok(())
    }

    /// After the last scan: the planes, converted to RGB, with the Exif
    /// orientation applied.
    fn finish(mut self) -> Result<Image, ImageError> {
        let planes = self.planes()?;
        let (w, h) = (self.width, self.height);
        let mut image = Image::blank(w as u32, h as u32)?;
        let pixels = image.rgba.as_chunks_mut::<4>().0.iter_mut();
        // Which colour space? Adobe's marker says; otherwise three components
        // are YCbCr unless their ids spell "RGB" (as libjpeg assumes).
        let ids: Vec<u8> = self.components.iter().map(|c| c.id).collect();
        match planes.as_slice() {
            [y] => {
                for (px, &y) in pixels.zip(y) {
                    px.copy_from_slice(&[y, y, y, 255]);
                }
            }
            [a, b, c] => {
                let rgb = match self.adobe_transform {
                    Some(0) => true,
                    Some(_) => false,
                    None => !self.jfif && ids == *b"RGB",
                };
                let planes = a.iter().zip(b.iter()).zip(c.iter());
                if rgb {
                    for (px, ((&r, &g), &b)) in pixels.zip(planes) {
                        *px = [r, g, b, 255];
                    }
                } else {
                    let t = YCBCR_TABLES.get_or_init(YcbcrTables::new);
                    for (px, ((&y, &cb), &cr)) in pixels.zip(planes) {
                        let [r, g, b] = t.rgb(y, cb, cr);
                        *px = [r, g, b, 255];
                    }
                }
            }
            [a, b, c, k] => {
                // Adobe stores CMYK inverted, so that 255 is no ink, and
                // YCCK as that with the CMY part transformed like RGB.
                let ycck = self.adobe_transform == Some(2);
                let pieces: Vec<_> = self.icc.iter().map(|(seq, n, data)| (*seq, *n, &data[..])).collect();
                let profile = join_jpeg_icc(&pieces).and_then(|icc| crate::colour::cmyk_icc_transform(&icc));
                for (i, px) in pixels.enumerate() {
                    let cmy = if ycck { ycbcr(a[i], b[i], c[i]).map(|v| 255 - v) } else { [a[i], b[i], c[i]] };
                    let [r, g, b] = crate::colour::adobe_cmyk(profile.as_ref(), [cmy[0], cmy[1], cmy[2], k[i]]);
                    px.copy_from_slice(&[r, g, b, 255]);
                }
            }
            _ => return Err(ImageError::Unsupported("JPEG component count")),
        }
        // A grey or RGB profile (a CMYK one was applied above).
        if planes.len() != 4 {
            let pieces: Vec<_> = self.icc.iter().map(|(seq, n, data)| (*seq, *n, &data[..])).collect();
            if let Some(t) = join_jpeg_icc(&pieces).and_then(|icc| icc_transform(&icc)) {
                t.apply(&mut image.rgba);
            }
        }
        Ok(orient(image, self.orientation))
    }
}

/// A quantisation table of ones: coefficients come out as coded.
const UNIT_QUANT: [u16; 64] = [1; 64];

/// A sample of `precision` bits, scaled to 8: rounded for DCT samples,
/// the low bits dropped for lossless ones (as before).
fn to_8_bits(v: i32, precision: u32, lossless: bool) -> u8 {
    let max = (1i64 << precision) - 1;
    let v = i64::from(v).clamp(0, max);
    if precision == 8 {
        v as u8
    } else if lossless {
        lossless::to_8_bits(v as u16, precision)
    } else {
        ((v * 255 + max / 2) / max) as u8
    }
}

/// F.2.2: one block of a sequential scan, dequantised into natural order.
fn sequential_block(
    rd: &mut BitReader,
    dc: &Huffman,
    ac: &Huffman,
    pred: &mut i32,
    quant: &[u16; 64],
    block: &mut [i32; 64],
) -> Result<(), Corrupt> {
    *block = [0; 64];
    let t = u32::from(rd.decode(dc)?);
    if t > 16 {
        return Err(Corrupt);
    }
    *pred = pred.wrapping_add(rd.receive_extend(t));
    block[0] = pred.wrapping_mul(i32::from(quant[0]));
    let mut k = 1;
    while k < 64 {
        // High nibble: run of zeros; low nibble: size of the next coefficient.
        let rs = rd.decode(ac)?;
        let (r, s) = (usize::from(rs >> 4), u32::from(rs & 15));
        if s == 0 {
            if r != 15 {
                break; // end of block
            }
            k += 16;
            continue;
        }
        k += r;
        if k > 63 {
            return Err(Corrupt);
        }
        let natural = usize::from(ZIGZAG[k]);
        block[natural] = rd.receive_extend(s).wrapping_mul(i32::from(quant[natural]));
        k += 1;
    }
    Ok(())
}

/// G.1.2.1: first DC scan of a progressive image.
fn dc_first(rd: &mut BitReader, dc: &Huffman, pred: &mut i32, al: u32, coefs: &mut [i16]) -> Result<(), Corrupt> {
    let t = u32::from(rd.decode(dc)?);
    if t > 16 {
        return Err(Corrupt);
    }
    *pred = pred.wrapping_add(rd.receive_extend(t));
    coefs[0] = pred.wrapping_shl(al) as i16;
    Ok(())
}

/// G.1.2.2: first scan of a band of AC coefficients. `eob_run` counts
/// further blocks whose band is entirely zero.
fn ac_first(
    rd: &mut BitReader,
    ac: &Huffman,
    eob_run: &mut u32,
    ss: usize,
    se: usize,
    al: u32,
    coefs: &mut [i16],
) -> Result<(), Corrupt> {
    if *eob_run > 0 {
        *eob_run -= 1;
        return Ok(());
    }
    let mut k = ss;
    while k <= se {
        let rs = rd.decode(ac)?;
        let (r, s) = (u32::from(rs >> 4), u32::from(rs & 15));
        if s == 0 {
            if r < 15 {
                *eob_run = (1 << r) - 1 + rd.get(r) as u32;
                break;
            }
            k += 16;
            continue;
        }
        k += r as usize;
        if k > se {
            return Err(Corrupt);
        }
        coefs[usize::from(ZIGZAG[k])] = (rd.receive_extend(s) << al) as i16;
        k += 1;
    }
    Ok(())
}

/// G.1.2.3: a refinement scan adds one bit of precision to a band. Newly
/// non-zero coefficients are coded as in the first scan (with magnitude one);
/// in between, every already non-zero coefficient gets a correction bit.
fn ac_refine(
    rd: &mut BitReader,
    ac: &Huffman,
    eob_run: &mut u32,
    ss: usize,
    se: usize,
    al: u32,
    coefs: &mut [i16],
) -> Result<(), Corrupt> {
    let bit = 1i16 << al;
    let refine = |rd: &mut BitReader, c: &mut i16| {
        if rd.get(1) != 0 && *c & bit == 0 {
            *c = if *c >= 0 { c.wrapping_add(bit) } else { c.wrapping_sub(bit) };
        }
    };
    let mut k = ss;
    if *eob_run == 0 {
        while k <= se {
            let rs = rd.decode(ac)?;
            let (mut r, s) = (u32::from(rs >> 4), rs & 15);
            let mut value = 0;
            if s != 0 {
                value = if rd.get(1) != 0 { bit } else { -bit };
            } else if r != 15 {
                *eob_run = (1 << r) + rd.get(r) as u32;
                break;
            }
            // Skip `r` zero coefficients, refining the non-zero ones passed.
            while k <= se {
                let c = &mut coefs[usize::from(ZIGZAG[k])];
                if *c != 0 {
                    refine(rd, c);
                } else if r == 0 {
                    break;
                } else {
                    r -= 1;
                }
                k += 1;
            }
            if value != 0 && k <= se {
                coefs[usize::from(ZIGZAG[k])] = value;
            }
            k += 1;
        }
    }
    if *eob_run > 0 {
        // The rest of the band has no new coefficients, only corrections.
        while k <= se {
            let c = &mut coefs[usize::from(ZIGZAG[k])];
            if *c != 0 {
                refine(rd, c);
            }
            k += 1;
        }
        *eob_run -= 1;
    }
    Ok(())
}

type W = Wrapping<i32>;

/// One-dimensional inverse DCT on eight values, scaled up by 2^13: the
/// Loeffler-Ligtenberg-Moschytz factorisation in integers, as in libjpeg's
/// accurate "islow" transform. Wrapping arithmetic so that absurd
/// coefficients in a hostile file cannot overflow.
#[inline(always)]
fn idct_1d(v: [W; 8]) -> [W; 8] {
    const fn fix(x: f64) -> W {
        Wrapping((x * 8192.0 + 0.5) as i32)
    }
    // Even part.
    let z1 = (v[2] + v[6]) * fix(0.541196100);
    let t2 = z1 - v[6] * fix(1.847759065);
    let t3 = z1 + v[2] * fix(0.765366865);
    let t0 = (v[0] + v[4]) << 13;
    let t1 = (v[0] - v[4]) << 13;
    let (e0, e3, e1, e2) = (t0 + t3, t0 - t3, t1 + t2, t1 - t2);
    // Odd part.
    let (z1, z2, z3, z4) = (v[7] + v[1], v[5] + v[3], v[7] + v[3], v[5] + v[1]);
    let z5 = (z3 + z4) * fix(1.175875602);
    let z1 = z1 * -fix(0.899976223);
    let z2 = z2 * -fix(2.562915447);
    let z3 = z3 * -fix(1.961570560) + z5;
    let z4 = z4 * -fix(0.390180644) + z5;
    let o0 = v[7] * fix(0.298631336) + z1 + z3;
    let o1 = v[5] * fix(2.053119869) + z2 + z4;
    let o2 = v[3] * fix(3.072711026) + z2 + z3;
    let o3 = v[1] * fix(1.501321110) + z1 + z4;
    [e0 + o3, e1 + o2, e2 + o1, e3 + o0, e3 - o0, e2 - o1, e1 - o2, e0 - o3]
}

/// Inverse DCT of a dequantised block (A.3.3), level-shifted and clamped
/// into an 8x8 square of `out`, whose rows are `stride` apart.
fn idct(block: &[i32; 64], out: &mut [u8], stride: usize) {
    if block[1..].iter().all(|&c| c == 0) {
        let v = ((Wrapping(block[0]) + Wrapping(4)) >> 3).0.saturating_add(128).clamp(0, 255) as u8;
        for row in out.chunks_mut(stride).take(8) {
            row[..8].fill(v);
        }
        return;
    }
    // Columns first, keeping two extra bits of precision for the row pass.
    let mut ws = [Wrapping(0i32); 64];
    for x in 0..8 {
        let col: [W; 8] = std::array::from_fn(|y| Wrapping(block[y * 8 + x]));
        if col[1..].iter().all(|c| c.0 == 0) {
            for y in 0..8 {
                ws[y * 8 + x] = col[0] << 2;
            }
            continue;
        }
        let res = idct_1d(col);
        for y in 0..8 {
            ws[y * 8 + x] = (res[y] + Wrapping(1 << 10)) >> 11;
        }
    }
    for (y, row) in out.chunks_mut(stride).take(8).enumerate() {
        let res = idct_1d(std::array::from_fn(|x| ws[y * 8 + x]));
        for x in 0..8 {
            // 13 bits of the constants, 2 of the first pass, 3 of the 1/8 scale.
            row[x] = (((res[x] + Wrapping(1 << 17)) >> 18).0.saturating_add(128)).clamp(0, 255) as u8;
        }
    }
}

/// Bring a component to full size. Factors of two get libjpeg's "fancy"
/// triangle filter (each output sample is 3/4 the nearer and 1/4 the farther
/// input sample); other ratios replicate samples.
fn upsample(c: &Component, h_max: usize, v_max: usize, width: usize, height: usize) -> Vec<u8> {
    let stride = c.blocks_w * 8;
    let (cw, ch) = (c.width.max(1), c.height.max(1));
    let mut out = vec![0u8; width * height];
    if c.h == h_max && c.v == v_max {
        for (dst, src) in out.chunks_exact_mut(width).zip(c.plane.chunks_exact(stride)) {
            dst.copy_from_slice(&src[..width]);
        }
        return out;
    }
    let smooth_h = h_max == c.h * 2;
    let smooth_v = v_max == c.v * 2;
    // One input row stretched vertically, at four times scale when filtered.
    let mut line = vec![0u16; cw];
    for (y, dst) in out.chunks_exact_mut(width).enumerate() {
        if smooth_v {
            let near = (y / 2).min(ch - 1);
            let far = if y % 2 == 0 { near.saturating_sub(1) } else { (near + 1).min(ch - 1) };
            let (near, far) = (&c.plane[near * stride..][..cw], &c.plane[far * stride..][..cw]);
            for ((l, &n), &f) in line.iter_mut().zip(near).zip(far) {
                *l = 3 * u16::from(n) + u16::from(f);
            }
        } else {
            let row = &c.plane[(y * c.v / v_max).min(ch - 1) * stride..];
            for (x, l) in line.iter_mut().enumerate() {
                *l = u16::from(row[x]);
            }
        }
        // The rounding constants alternate so that the error does not drift.
        match (smooth_h, smooth_v) {
            (true, _) => {
                let (shift, round) = if smooth_v { (4, [8, 7]) } else { (2, [1, 2]) };
                // Output pixels 2i and 2i + 1 both have input sample i as
                // the nearer one, and i - 1 and i + 1 as the farther.
                for (i, pair) in dst.chunks_mut(2).enumerate() {
                    let near = i.min(cw - 1);
                    let centre = 3 * line[near];
                    pair[0] = ((centre + line[near.saturating_sub(1)] + round[0]) >> shift) as u8;
                    if let Some(odd) = pair.get_mut(1) {
                        *odd = ((centre + line[(near + 1).min(cw - 1)] + round[1]) >> shift) as u8;
                    }
                }
            }
            (false, true) => {
                let round = [1, 2][y % 2];
                for (x, d) in dst.iter_mut().enumerate() {
                    *d = ((line[(x * c.h / h_max).min(cw - 1)] + round) >> 2) as u8;
                }
            }
            (false, false) => {
                for (x, d) in dst.iter_mut().enumerate() {
                    *d = line[(x * c.h / h_max).min(cw - 1)] as u8;
                }
            }
        }
    }
    out
}

/// [`ycbcr`] by table lookup, as libjpeg's `jdcolor.c` does: the chroma
/// terms per sample value, in the same 16-bit fixed point (so the results
/// are identical).
struct YcbcrTables {
    cr_r: [i32; 256],
    cb_b: [i32; 256],
    /// Unshifted, with the rounding constant in `cr_g`.
    cb_g: [i32; 256],
    cr_g: [i32; 256],
}

static YCBCR_TABLES: std::sync::OnceLock<YcbcrTables> = std::sync::OnceLock::new();

impl YcbcrTables {
    fn new() -> YcbcrTables {
        let mut t = YcbcrTables { cr_r: [0; 256], cb_b: [0; 256], cb_g: [0; 256], cr_g: [0; 256] };
        for i in 0..256 {
            let c = i as i32 - 128;
            t.cr_r[i] = (91881 * c + 32768) >> 16;
            t.cb_b[i] = (116130 * c + 32768) >> 16;
            t.cb_g[i] = -22554 * c;
            t.cr_g[i] = -46802 * c + 32768;
        }
        t
    }

    #[inline(always)]
    fn rgb(&self, y: u8, cb: u8, cr: u8) -> [u8; 3] {
        let (y, cb, cr) = (i32::from(y), usize::from(cb), usize::from(cr));
        let r = y + self.cr_r[cr];
        let g = y + ((self.cb_g[cb] + self.cr_g[cr]) >> 16);
        let b = y + self.cb_b[cb];
        [r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8]
    }
}

/// JFIF's YCbCr (full-range BT.601) to RGB, in 16-bit fixed point.
#[inline(always)]
fn ycbcr(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let (y, cb, cr) = (i32::from(y), i32::from(cb) - 128, i32::from(cr) - 128);
    let r = y + ((91881 * cr + 32768) >> 16);
    let g = y + ((-22554 * cb - 46802 * cr + 32768) >> 16);
    let b = y + ((116130 * cb + 32768) >> 16);
    [r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ycbcr_tables_match_the_formula() {
        let t = YcbcrTables::new();
        for y in (0..=255).step_by(15) {
            for cb in 0..=255 {
                for cr in (0..=255).step_by(3) {
                    assert_eq!(t.rgb(y, cb, cr), ycbcr(y, cb, cr));
                }
            }
        }
    }

    /// The bit reader's eight-bytes-at-a-time path and its byte-by-byte
    /// path (taken near `FF`) must agree, wherever the stuffed bytes and
    /// the final marker fall.
    #[test]
    fn bit_reader_unstuffs_at_every_offset() {
        let mut seed = 12345u32;
        for stuffed_at in 0..40 {
            let mut data = Vec::new();
            let mut want_bits = Vec::new();
            for i in 0..48 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let byte = if i == stuffed_at || i == stuffed_at + 9 { 0xff } else { (seed >> 16) as u8 & 0xfe };
                data.push(byte);
                if byte == 0xff {
                    data.push(0);
                }
                want_bits.extend((0..8).rev().map(|b| u32::from(byte >> b & 1)));
            }
            data.extend_from_slice(&[0xff, 0xd9]);
            let mut rd = BitReader { data: &data, pos: 0, bits: 0, count: 0, at_marker: false, padding: 0 };
            let mut got = Vec::new();
            let mut sizes = [1u32, 7, 3, 16, 5, 2, 11].iter().cycle();
            while got.len() < want_bits.len() {
                let n = *sizes.next().unwrap();
                let v = rd.get(n);
                got.extend((0..n).rev().map(|b| (v as u32) >> b & 1));
            }
            assert_eq!(got[..want_bits.len()], want_bits[..], "stuffed at {stuffed_at}");
            // Past the data: zeros, and the reader knows it.
            for _ in 0..8 {
                assert_eq!(rd.get(16), 0);
            }
            assert!(rd.exhausted());
            assert_eq!(rd.pos, data.len() - 2);
        }
    }
}
