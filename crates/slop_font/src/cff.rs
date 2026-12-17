//! CFF (PostScript) outlines: the `CFF ` and `CFF2` tables of OpenType
//! fonts and their Type 2 charstrings, including CFF2's variation operators
//! (`blend`, `vsindex`). Hints are parsed and ignored.

use crate::{Point, Segment, rd_u16, rd_u32, var};

/// An INDEX: `count` variable-sized objects. Offsets are absolute positions
/// in the font data.
#[derive(Clone, Copy, Default)]
struct Index {
    count: usize,
    off_size: usize,
    /// Position of the offset array.
    offsets: usize,
    /// Position that object offsets are relative to.
    base: usize,
}

impl Index {
    /// Parse the INDEX at `pos`, returning it and the position after it.
    fn parse(d: &[u8], pos: usize) -> Option<(Index, usize)> {
        Self::parse_sized(d, pos, false)
    }

    /// CFF2 INDEXes have a 32-bit count.
    fn parse_sized(d: &[u8], pos: usize, wide: bool) -> Option<(Index, usize)> {
        let (count, pos) = if wide { (rd_u32(d, pos)? as usize, pos + 4) } else { (rd_u16(d, pos)? as usize, pos + 2) };
        if count == 0 {
            return Some((Index::default(), pos));
        }
        if count > 1 << 20 {
            return None;
        }
        let off_size = *d.get(pos)? as usize;
        if !(1..=4).contains(&off_size) {
            return None;
        }
        let offsets = pos + 1;
        let base = offsets + (count + 1) * off_size - 1;
        let index = Index { count, off_size, offsets, base };
        let end = base.checked_add(index.offset(d, count)?)?;
        if end > d.len() {
            return None;
        }
        Some((index, end))
    }

    fn offset(&self, d: &[u8], i: usize) -> Option<usize> {
        let p = self.offsets + i * self.off_size;
        let bytes = d.get(p..p + self.off_size)?;
        Some(bytes.iter().fold(0usize, |v, &b| (v << 8) | b as usize))
    }

    fn get<'a>(&self, d: &'a [u8], i: usize) -> Option<&'a [u8]> {
        if i >= self.count {
            return None;
        }
        let start = self.base.checked_add(self.offset(d, i)?)?;
        let end = self.base.checked_add(self.offset(d, i + 1)?)?;
        d.get(start..end)
    }

    /// The number added to subroutine numbers in charstrings.
    fn bias(&self) -> i32 {
        match self.count {
            0..1240 => 107,
            1240..33900 => 1131,
            _ => 32768,
        }
    }
}

/// Parse a DICT into (operator, operands) pairs. Two-byte operators `12 x`
/// are reported as `1200 + x`.
fn parse_dict(d: &[u8]) -> Vec<(u16, Vec<f64>)> {
    let mut entries = Vec::new();
    let mut operands = Vec::new();
    let mut i = 0;
    while i < d.len() {
        let b = d[i];
        i += 1;
        match b {
            // 22 to 27 are only operators in CFF2 (vsindex, blend, vstore).
            0..=27 => {
                let mut op = b as u16;
                if b == 12 {
                    op = 1200 + d.get(i).copied().unwrap_or(0) as u16;
                    i += 1;
                }
                entries.push((op, std::mem::take(&mut operands)));
            }
            28 => {
                operands.push(d.get(i..i + 2).map_or(0, |b| i16::from_be_bytes([b[0], b[1]])) as f64);
                i += 2;
            }
            29 => {
                operands.push(d.get(i..i + 4).map_or(0, |b| i32::from_be_bytes([b[0], b[1], b[2], b[3]])) as f64);
                i += 4;
            }
            30 => {
                // A real number in packed decimal; only the FontMatrix uses these.
                let mut text = String::new();
                'real: while i < d.len() {
                    let byte = d[i];
                    i += 1;
                    for nibble in [byte >> 4, byte & 15] {
                        match nibble {
                            0..=9 => text.push((b'0' + nibble) as char),
                            10 => text.push('.'),
                            11 => text.push('e'),
                            12 => text.push_str("e-"),
                            14 => text.push('-'),
                            15 => break 'real,
                            _ => {}
                        }
                    }
                }
                operands.push(text.parse().unwrap_or(0.0));
            }
            32..=246 => operands.push(b as f64 - 139.0),
            247..=250 => {
                operands.push((b as f64 - 247.0) * 256.0 + d.get(i).copied().unwrap_or(0) as f64 + 108.0);
                i += 1;
            }
            251..=254 => {
                operands.push(-(b as f64 - 251.0) * 256.0 - d.get(i).copied().unwrap_or(0) as f64 - 108.0);
                i += 1;
            }
            _ => {}
        }
        if operands.len() > 64 {
            operands.clear();
        }
    }
    entries
}

fn dict_get(dict: &[(u16, Vec<f64>)], op: u16) -> Option<&[f64]> {
    dict.iter().find(|(o, _)| *o == op).map(|(_, v)| v.as_slice())
}

#[derive(Clone)]
pub(crate) struct Cff {
    charstrings: Index,
    global_subrs: Index,
    /// Local subroutines of each font dict (one for non-CID fonts).
    local_subrs: Vec<Index>,
    /// Position of the FDSelect table of CID-keyed fonts.
    fd_select: Option<usize>,
    /// CFF2: the item variation store, and each font dict's default `vsindex`.
    vstore: Option<usize>,
    vsindex: Vec<u16>,
}

impl Cff {
    /// Parse the `CFF ` table at `d[start..start + len]`.
    pub(crate) fn parse(d: &[u8], start: usize, len: usize) -> Option<Cff> {
        let d = d.get(..start.checked_add(len)?)?;
        if *d.get(start)? != 1 {
            return None; // CFF2 and anything else
        }
        let header_size = *d.get(start + 2)? as usize;
        let (_names, pos) = Index::parse(d, start + header_size)?;
        let (top_dicts, pos) = Index::parse(d, pos)?;
        let (_strings, pos) = Index::parse(d, pos)?;
        let (global_subrs, _) = Index::parse(d, pos)?;
        let top = parse_dict(top_dicts.get(d, 0)?);
        if dict_get(&top, 1206).and_then(|v| v.first()).is_some_and(|&t| t != 2.0) {
            return None; // Type 1 charstrings
        }
        let at = |v: f64| -> Option<usize> { start.checked_add(v as usize) };
        let (charstrings, _) = Index::parse(d, at(*dict_get(&top, 17)?.first()?)?)?;

        // The local subroutines hang off a Private DICT: `[size, offset]`.
        let local_subrs_of = |private: Option<&[f64]>| -> Index {
            let parse = || -> Option<Index> {
                let &[size, offset] = private? else { return None };
                let private_start = at(offset)?;
                let dict = parse_dict(d.get(private_start..private_start.checked_add(size as usize)?)?);
                let subrs = *dict_get(&dict, 19)?.first()?;
                Some(Index::parse(d, private_start.checked_add(subrs as usize)?)?.0)
            };
            parse().unwrap_or_default()
        };

        let mut local_subrs = Vec::new();
        let mut fd_select = None;
        if let Some(fd_array) = dict_get(&top, 1236).and_then(|v| v.first()) {
            let (fonts, _) = Index::parse(d, at(*fd_array)?)?;
            for i in 0..fonts.count.min(256) {
                let dict = parse_dict(fonts.get(d, i)?);
                local_subrs.push(local_subrs_of(dict_get(&dict, 18)));
            }
            fd_select = Some(at(*dict_get(&top, 1237)?.first()?)?);
        } else {
            local_subrs.push(local_subrs_of(dict_get(&top, 18)));
        }
        Some(Cff { charstrings, global_subrs, local_subrs, fd_select, vstore: None, vsindex: Vec::new() })
    }

    /// Parse the `CFF2` table at `d[start..start + len]`.
    pub(crate) fn parse_cff2(d: &[u8], start: usize, len: usize) -> Option<Cff> {
        let d = d.get(..start.checked_add(len)?)?;
        if *d.get(start)? != 2 {
            return None;
        }
        let header_size = *d.get(start + 2)? as usize;
        let top_size = rd_u16(d, start + 3)? as usize;
        let top_start = start + header_size;
        let top = parse_dict(d.get(top_start..top_start + top_size)?);
        let (global_subrs, _) = Index::parse_sized(d, top_start + top_size, true)?;
        let at = |v: f64| -> Option<usize> { (v >= 0.0).then(|| start.checked_add(v as usize))? };
        let (charstrings, _) = Index::parse_sized(d, at(*dict_get(&top, 17)?.first()?)?, true)?;
        // The store is preceded by its 16-bit length.
        let vstore = match dict_get(&top, 24).and_then(|v| v.first()) {
            Some(&offset) => Some(at(offset)? + 2),
            None => None,
        };

        let mut local_subrs = Vec::new();
        let mut vsindex = Vec::new();
        let (fonts, _) = Index::parse_sized(d, at(*dict_get(&top, 1236)?.first()?)?, true)?;
        for i in 0..fonts.count.min(256) {
            let dict = parse_dict(fonts.get(d, i)?);
            let mut subrs = Index::default();
            let mut index = 0;
            if let Some(&[size, offset]) = dict_get(&dict, 18) {
                let private_start = at(offset)?;
                let private = parse_dict(d.get(private_start..private_start.checked_add(size as usize)?)?);
                if let Some(&offset) = dict_get(&private, 19).and_then(|v| v.first()) {
                    subrs = Index::parse_sized(d, private_start.checked_add(offset as usize)?, true).map_or_else(Index::default, |i| i.0);
                }
                index = dict_get(&private, 22).and_then(|v| v.first()).map_or(0, |&v| v as u16);
            }
            local_subrs.push(subrs);
            vsindex.push(index);
        }
        let fd_select = match dict_get(&top, 1237).and_then(|v| v.first()) {
            Some(&offset) if fonts.count > 1 => Some(at(offset)?),
            _ => None,
        };
        Some(Cff { charstrings, global_subrs, local_subrs, fd_select, vstore, vsindex })
    }

    fn font_dict(&self, d: &[u8], glyph: u16) -> Option<usize> {
        let Some(t) = self.fd_select else { return Some(0) };
        match *d.get(t)? {
            0 => Some(*d.get(t + 1 + glyph as usize)? as usize),
            3 => {
                let ranges = rd_u16(d, t + 1)? as usize;
                // Ranges are (first glyph, fd); find the last one starting at or before `glyph`.
                let (mut lo, mut hi) = (0, ranges);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if rd_u16(d, t + 3 + 3 * mid)? <= glyph {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                Some(*d.get(t + 3 + 3 * lo.checked_sub(1)? + 2)? as usize)
            }
            4 => {
                // CFF2: 32-bit ranges of (first glyph, 16-bit fd).
                let ranges = rd_u32(d, t + 1)? as usize;
                let (mut lo, mut hi) = (0, ranges);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if rd_u32(d, t + 5 + 6 * mid)? <= glyph as u32 {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                Some(rd_u16(d, t + 5 + 6 * lo.checked_sub(1)? + 4)? as usize)
            }
            _ => None,
        }
    }

    /// Append the outline of `glyph` (font units, y up) at the normalised
    /// variation coordinates `coords` to `out`.
    pub(crate) fn outline(&self, d: &[u8], glyph: u16, coords: &[f32], out: &mut Vec<Segment>) {
        let Some(charstring) = self.charstrings.get(d, glyph as usize) else { return };
        let fd = self.font_dict(d, glyph);
        let local = fd.and_then(|fd| self.local_subrs.get(fd)).copied().unwrap_or_default();
        let vsindex = fd.and_then(|fd| self.vsindex.get(fd)).copied().unwrap_or(0);
        let first = out.len();
        let mut interp = Interpreter {
            d,
            global: self.global_subrs,
            local,
            vstore: self.vstore,
            coords,
            scalars: None,
            vsindex,
            stack: Vec::with_capacity(48),
            x: 0.0,
            y: 0.0,
            start: None,
            stems: 0,
            steps: 0,
            out,
        };
        if interp.run(charstring, 0).is_none() {
            // A broken charstring: draw nothing rather than garbage.
            interp.out.truncate(first);
            return;
        }
        interp.close();
    }
}

struct Interpreter<'a> {
    d: &'a [u8],
    global: Index,
    local: Index,
    /// CFF2 variations: the store, the coordinates, and the region scalars
    /// of the current ItemVariationData (`vsindex`), worked out on first use.
    vstore: Option<usize>,
    coords: &'a [f32],
    scalars: Option<Vec<f32>>,
    vsindex: u16,
    stack: Vec<f32>,
    x: f32,
    y: f32,
    /// Where the open contour started.
    start: Option<Point>,
    stems: usize,
    steps: u32,
    out: &'a mut Vec<Segment>,
}

/// CFF2 allows 513 operands (blends take many).
const MAX_STACK: usize = 513;
const MAX_STEPS: u32 = 200_000;
const MAX_SEGMENTS: usize = 50_000;

impl Interpreter<'_> {
    fn here(&self) -> Point {
        Point { x: self.x, y: self.y }
    }

    fn close(&mut self) {
        if let Some(start) = self.start.take() {
            let here = self.here();
            if here != start {
                self.out.push(Segment::Line(here, start));
            }
        }
    }

    fn move_to(&mut self, dx: f32, dy: f32) {
        self.close();
        self.x += dx;
        self.y += dy;
        self.start = Some(self.here());
    }

    fn line_to(&mut self, dx: f32, dy: f32) {
        let from = self.here();
        if self.start.is_none() {
            self.start = Some(from);
        }
        self.x += dx;
        self.y += dy;
        self.out.push(Segment::Line(from, self.here()));
    }

    /// A cubic Bézier given as three relative steps.
    fn curve_to(&mut self, d1: (f32, f32), d2: (f32, f32), d3: (f32, f32)) {
        let from = self.here();
        if self.start.is_none() {
            self.start = Some(from);
        }
        let c1 = Point { x: from.x + d1.0, y: from.y + d1.1 };
        let c2 = Point { x: c1.x + d2.0, y: c1.y + d2.1 };
        self.x = c2.x + d3.0;
        self.y = c2.y + d3.1;
        self.out.push(Segment::Cubic(from, c1, c2, self.here()));
    }

    fn push(&mut self, v: f32) {
        if self.stack.len() < MAX_STACK {
            self.stack.push(v);
        }
    }

    /// Run a charstring. `Some(true)` once `endchar` is reached, `None` on errors.
    fn run(&mut self, cs: &[u8], depth: u32) -> Option<bool> {
        if depth > 10 {
            return None;
        }
        let mut i = 0;
        while i < cs.len() {
            self.steps += 1;
            if self.steps > MAX_STEPS || self.out.len() > MAX_SEGMENTS {
                return None;
            }
            let b = cs[i];
            i += 1;
            match b {
                28 => {
                    let v = cs.get(i..i + 2)?;
                    self.push(i16::from_be_bytes([v[0], v[1]]) as f32);
                    i += 2;
                }
                32..=246 => self.push(b as f32 - 139.0),
                247..=250 => {
                    self.push((b as f32 - 247.0) * 256.0 + *cs.get(i)? as f32 + 108.0);
                    i += 1;
                }
                251..=254 => {
                    self.push(-(b as f32 - 251.0) * 256.0 - *cs.get(i)? as f32 - 108.0);
                    i += 1;
                }
                255 => {
                    let v = cs.get(i..i + 4)?;
                    self.push(i32::from_be_bytes([v[0], v[1], v[2], v[3]]) as f32 / 65536.0);
                    i += 4;
                }
                // Stem hints: only their number matters, for the mask sizes.
                1 | 3 | 18 | 23 => {
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                }
                19 | 20 => {
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                    i += self.stems.div_ceil(8);
                }
                // The first of these may carry the glyph width as an extra
                // leading argument, so arguments are taken from the top.
                21 => {
                    let n = self.stack.len();
                    if n >= 2 {
                        self.move_to(self.stack[n - 2], self.stack[n - 1]);
                    }
                    self.stack.clear();
                }
                22 => {
                    if let Some(&dx) = self.stack.last() {
                        self.move_to(dx, 0.0);
                    }
                    self.stack.clear();
                }
                4 => {
                    if let Some(&dy) = self.stack.last() {
                        self.move_to(0.0, dy);
                    }
                    self.stack.clear();
                }
                5 => {
                    let s = std::mem::take(&mut self.stack);
                    for p in s.chunks_exact(2) {
                        self.line_to(p[0], p[1]);
                    }
                }
                6 | 7 => {
                    let s = std::mem::take(&mut self.stack);
                    let mut horizontal = b == 6;
                    for &v in &s {
                        if horizontal {
                            self.line_to(v, 0.0);
                        } else {
                            self.line_to(0.0, v);
                        }
                        horizontal = !horizontal;
                    }
                }
                8 => {
                    let s = std::mem::take(&mut self.stack);
                    for c in s.chunks_exact(6) {
                        self.curve_to((c[0], c[1]), (c[2], c[3]), (c[4], c[5]));
                    }
                }
                24 => {
                    let s = std::mem::take(&mut self.stack);
                    let curves = s.len().saturating_sub(2) / 6;
                    for c in s.chunks_exact(6).take(curves) {
                        self.curve_to((c[0], c[1]), (c[2], c[3]), (c[4], c[5]));
                    }
                    if let Some(l) = s.get(curves * 6..curves * 6 + 2) {
                        self.line_to(l[0], l[1]);
                    }
                }
                25 => {
                    let s = std::mem::take(&mut self.stack);
                    let lines = s.len().saturating_sub(6) / 2;
                    for l in s.chunks_exact(2).take(lines) {
                        self.line_to(l[0], l[1]);
                    }
                    if let Some(c) = s.get(lines * 2..lines * 2 + 6) {
                        self.curve_to((c[0], c[1]), (c[2], c[3]), (c[4], c[5]));
                    }
                }
                26 | 27 => {
                    // vvcurveto / hhcurveto: curves that start and end vertical / horizontal.
                    let s = std::mem::take(&mut self.stack);
                    let (mut first, rest) = if s.len() % 4 == 1 { (s[0], &s[1..]) } else { (0.0, &s[..]) };
                    for c in rest.chunks_exact(4) {
                        if b == 26 {
                            self.curve_to((first, c[0]), (c[1], c[2]), (0.0, c[3]));
                        } else {
                            self.curve_to((c[0], first), (c[1], c[2]), (c[3], 0.0));
                        }
                        first = 0.0;
                    }
                }
                30 | 31 => {
                    // vhcurveto / hvcurveto: alternating tangent directions.
                    let s = std::mem::take(&mut self.stack);
                    let mut horizontal = b == 31;
                    let mut k = 0;
                    while k + 4 <= s.len() {
                        let last = if s.len() - k == 5 { s[k + 4] } else { 0.0 };
                        if horizontal {
                            self.curve_to((s[k], 0.0), (s[k + 1], s[k + 2]), (last, s[k + 3]));
                        } else {
                            self.curve_to((0.0, s[k]), (s[k + 1], s[k + 2]), (s[k + 3], last));
                        }
                        horizontal = !horizontal;
                        k += 4;
                    }
                }
                10 | 29 => {
                    let index = if b == 10 { self.local } else { self.global };
                    let number = self.stack.pop()? as i32 + index.bias();
                    let subr = index.get(self.d, usize::try_from(number).ok()?)?;
                    if self.run(subr, depth + 1)? {
                        return Some(true);
                    }
                }
                11 => return Some(false),
                14 => return Some(true),
                // vsindex (CFF2): which ItemVariationData blends use.
                15 => {
                    self.vsindex = self.stack.pop()? as u16;
                    self.scalars = None;
                    self.stack.clear();
                }
                16 => self.blend()?,
                12 => {
                    let op = *cs.get(i)?;
                    i += 1;
                    self.escape(op);
                }
                _ => self.stack.clear(),
            }
        }
        Some(false)
    }

    /// The CFF2 `blend` operator: n default values, each followed (as a
    /// group) by one delta per region, become n blended values.
    fn blend(&mut self) -> Option<()> {
        let n = self.stack.pop()? as usize;
        if self.scalars.is_none() {
            let scalars = self.vstore.and_then(|store| {
                let d = self.d;
                let regions = store + rd_u32(d, store + 2)? as usize;
                if self.vsindex >= rd_u16(d, store + 6)? {
                    return None;
                }
                let data = store + rd_u32(d, store + 8 + 4 * self.vsindex as usize)? as usize;
                var::region_scalars(d, regions, data, self.coords)
            });
            self.scalars = Some(scalars.unwrap_or_default());
        }
        let scalars = self.scalars.as_deref()?;
        let k = scalars.len();
        // n comes from the charstring (up to 2^64 through `mul`): the
        // product must not wrap round to something that fits the stack.
        let base = self.stack.len().checked_sub(n.checked_mul(k + 1)?)?;
        for i in 0..n {
            let deltas = &self.stack[base + n + i * k..base + n + (i + 1) * k];
            let delta: f32 = deltas.iter().zip(scalars).map(|(d, s)| d * s).sum();
            self.stack[base + i] += delta;
        }
        self.stack.truncate(base + n);
        Some(())
    }

    fn escape(&mut self, op: u8) {
        let s = &mut self.stack;
        let n = s.len();
        match op {
            // The flex operators: two curves, the "flex depth" is ignored.
            34 if n >= 7 => {
                let a = std::mem::take(s);
                self.curve_to((a[0], 0.0), (a[1], a[2]), (a[3], 0.0));
                self.curve_to((a[4], 0.0), (a[5], -a[2]), (a[6], 0.0));
            }
            35 if n >= 12 => {
                let a = std::mem::take(s);
                self.curve_to((a[0], a[1]), (a[2], a[3]), (a[4], a[5]));
                self.curve_to((a[6], a[7]), (a[8], a[9]), (a[10], a[11]));
            }
            36 if n >= 9 => {
                let a = std::mem::take(s);
                self.curve_to((a[0], a[1]), (a[2], a[3]), (a[4], 0.0));
                self.curve_to((a[5], 0.0), (a[6], a[7]), (a[8], -(a[1] + a[3] + a[7])));
            }
            37 if n >= 11 => {
                let a = std::mem::take(s);
                let dx = a[0] + a[2] + a[4] + a[6] + a[8];
                let dy = a[1] + a[3] + a[5] + a[7] + a[9];
                let last = if dx.abs() > dy.abs() { (a[10], -dy) } else { (-dx, a[10]) };
                self.curve_to((a[0], a[1]), (a[2], a[3]), (a[4], a[5]));
                self.curve_to((a[6], a[7]), (a[8], a[9]), last);
            }
            // Arithmetic, rarely used.
            9 if n >= 1 => s[n - 1] = s[n - 1].abs(),
            14 if n >= 1 => s[n - 1] = -s[n - 1],
            26 if n >= 1 => s[n - 1] = s[n - 1].max(0.0).sqrt(),
            18 if n >= 1 => {
                s.pop();
            }
            27 if n >= 1 => {
                let top = s[n - 1];
                self.push(top);
            }
            28 if n >= 2 => s.swap(n - 1, n - 2),
            10 | 11 | 12 | 24 if n >= 2 => {
                let (a, b) = (s[n - 2], s[n - 1]);
                s.pop();
                s[n - 2] = match op {
                    10 => a + b,
                    11 => a - b,
                    12 if b != 0.0 => a / b,
                    12 => 0.0,
                    _ => a * b,
                };
            }
            23 => self.push(0.5),
            _ => s.clear(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `blend` on `stack` with one variation region of scalar 0.5.
    fn blend(stack: &[f32]) -> Option<Vec<f32>> {
        let mut out = Vec::new();
        let mut interp = Interpreter {
            d: &[],
            global: Index::default(),
            local: Index::default(),
            vstore: None,
            coords: &[],
            scalars: Some(vec![0.5]),
            vsindex: 0,
            stack: stack.to_vec(),
            x: 0.0,
            y: 0.0,
            start: None,
            stems: 0,
            steps: 0,
            out: &mut out,
        };
        interp.blend()?;
        Some(interp.stack)
    }

    #[test]
    fn blend_counts_cannot_wrap() {
        // Two values with one delta each: 10 + 4 * 0.5, 20 - 8 * 0.5.
        assert_eq!(blend(&[7.0, 10.0, 20.0, 4.0, -8.0, 2.0]), Some(vec![7.0, 12.0, 16.0]));
        assert_eq!(blend(&[10.0, 4.0, 2.0]), None);
        // 2^63 values times 2 numbers each wraps to 0 in usize arithmetic.
        assert_eq!(blend(&[1.0, 9.223372e18]), None);
    }
}
