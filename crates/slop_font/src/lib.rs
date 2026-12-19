//! TrueType and OpenType font parsing, written from scratch.
//!
//! Reads the tables needed to draw text: `cmap` (characters to glyphs),
//! `glyf`/`loca` (TrueType outlines, including composite glyphs) or `CFF `
//! (PostScript outlines), `hmtx`/`hhea` (advances and line metrics) and
//! `head`. `CFF2` outlines are read too. [`Font::shape`] turns text into positioned glyphs using `GSUB`
//! (ligatures), `GPOS` (kerning, mark placement) and `kern`. Glyphs are
//! rasterised with an anti-aliasing coverage accumulator in [`raster`].
//!
//! Fonts may be plain sfnt files, collections (`.ttc`), or the web
//! containers WOFF and WOFF2. Variable fonts are drawn at their default
//! instance unless [`Font::set_variations`] picks another (`gvar` and
//! `CFF2` outlines, `HVAR` advances).
//!
//! Colour glyphs (`COLR` versions 0 and 1 with `CPAL`, and the PNG bitmaps of
//! `CBDT` and `sbix`) come from [`Font::rasterize_color`].
//!
//! Not supported: hinting, monochrome bitmap strikes, bidi and complex-script
//! shaping.

mod arabic;
mod cff;
mod color;
mod compose;
mod names;
pub mod raster;
mod shape;
mod var;
mod woff;

pub use color::ColorGlyph;
pub use names::{FaceInfo, cmap_coverage, scan_faces};
pub use raster::GlyphBitmap;
pub use shape::{FeatureSetting, ShapedGlyph, is_default_ignorable};
pub use var::{VarMetrics, VariationAxis};

use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

/// One piece of a glyph outline, in font units with y pointing up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Segment {
    Line(Point, Point),
    Quad(Point, Point, Point),
    /// A cubic Bézier (CFF outlines): start, two control points, end.
    Cubic(Point, Point, Point, Point),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontError {
    Truncated,
    MissingTable(&'static str),
    Unsupported(&'static str),
    /// The file contradicts itself (bad offsets, sizes or compressed data).
    Malformed(&'static str),
}

impl std::fmt::Display for FontError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FontError::Truncated => f.write_str("font file is truncated"),
            FontError::MissingTable(t) => write!(f, "font has no '{t}' table"),
            FontError::Unsupported(what) => write!(f, "unsupported font: {what}"),
            FontError::Malformed(what) => write!(f, "malformed font: {what}"),
        }
    }
}

impl std::error::Error for FontError {}

/// Vertical metrics scaled to a pixel size. `descent` is positive (below baseline).
#[derive(Debug, Clone, Copy)]
pub struct VMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
}

/// Vertical metrics for CSS Inline 3 `text-box-edge` / `text-box-trim`, in pixels.
/// Over-edges are distances above the alphabetic baseline; under-edges are distances
/// below the alphabetic baseline (positive downward).
#[derive(Debug, Clone, Copy)]
pub struct TextBoxMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub cap: f32,
    pub x_height: f32,
    pub ideo_over: f32,
    pub ideo_under: f32,
    pub ideo_ink_over: f32,
    pub ideo_ink_under: f32,
}

#[derive(Clone, Copy)]
enum CmapKind {
    Format4(usize),
    Format6(usize),
    Format12(usize),
    /// Many-to-one ranges ("last resort" fonts).
    Format13(usize),
}

#[derive(Clone)]
enum Outlines {
    Glyf { glyf: (usize, usize), loca: (usize, usize), long_loca: bool },
    Cff(cff::Cff),
    /// Bitmap or colour-only fonts: glyphs have advances but draw nothing.
    None,
}

#[derive(Clone)]
pub struct Font {
    data: std::sync::Arc<Vec<u8>>,
    outlines: std::sync::Arc<Outlines>,
    hmtx: (usize, usize),
    cmap: Option<CmapKind>,
    /// A Windows "symbol" encoding, which keeps its glyphs at U+F000..U+F0FF.
    symbol_cmap: bool,
    /// The format 14 `cmap` subtable: glyphs for variation sequences.
    variation_cmap: Option<usize>,
    layout: std::sync::Arc<shape::Layout>,
    /// Offset of the table directory, to find the rarely needed tables.
    directory: usize,
    units_per_em: u16,
    ascender: i16,
    descender: i16,
    line_gap: i16,
    num_glyphs: u16,
    num_hmetrics: u16,
    /// Variation tables (`fvar`, `avar`, `gvar`, `HVAR`, `VVAR`, `MVAR`), when present.
    fvar: Option<usize>,
    is_variable: bool,
    avar: Option<usize>,
    gvar: Option<usize>,
    hvar: Option<usize>,
    vvar: Option<usize>,
    mvar: Option<usize>,
    /// Whether the line metrics are OS/2's typographic ones (hhea's are zero).
    metrics_from_os2: bool,
    /// OS/2's x height (version 2 on), in font units; 0 when not given.
    x_height: i16,
    /// OS/2's cap height (version 2 on), in font units; 0 when not given.
    cap_height: i16,
    /// Normalised variation coordinates, one per `fvar` axis; empty at the
    /// default instance.
    coords: Vec<f32>,
    /// Lock-free per-glyph advance cache (f32 bits, NaN = uncomputed) when
    /// `coords` is non-empty, avoiding repeated `HVAR`/`gvar` decoding.
    var_advances: std::sync::Arc<Vec<std::sync::atomic::AtomicU32>>,
    /// Precomputed ASCII (`0x00..=0x7F`), Latin-1 Supplement (`0xA0..=0xFF`),
    /// and common BMP punctuation (`–—‘’‚“”„•…′″‹›€™−`) glyph IDs and
    /// default-instance advances (in font units).
    ascii_glyphs: [u16; 128],
    ascii_advances: [u16; 128],
    latin1_hi_glyphs: [u16; 96],
    latin1_hi_advances: [u16; 96],
    common_punct_glyphs: [u16; shape::COMMON_PUNCT.len()],
    common_punct_advances: [u16; shape::COMMON_PUNCT.len()],
    /// Bitmasks over ASCII bytes `0x21..=0x7E` whose glyph can trigger default
    /// active GSUB / GPOS lookups.
    ascii_gsub_mask: u128,
    ascii_gpos_mask: u128,
    /// Bitmasks over Latin-1 Supplement `0xA0..=0xFF` (bit `cp - 0xA0`, excluding
    /// `0xAD` soft hyphen) whose glyph can trigger default active GSUB / GPOS lookups.
    latin1_hi_gsub_mask: u128,
    latin1_hi_gpos_mask: u128,
    /// Bitmasks over `shape::COMMON_PUNCT` whose glyph can trigger default
    /// active GSUB / GPOS lookups.
    common_punct_gsub_mask: u32,
    common_punct_gpos_mask: u32,
    /// Subset of `ascii_gpos_mask` that requires full GPOS evaluation (e.g.
    /// mark attachment, contextual GPOS, ignored ASCII glyphs, or two-glyph
    /// `PairPos` with non-zero second value record). Bytes NOT in this mask
    /// can be positioned via the lazily built `ascii_kern` table.
    ascii_complex_gpos_mask: u128,
    ascii_kern: std::sync::Arc<std::sync::OnceLock<Option<shape::AsciiKern>>>,
    color: color::ColorTables,
}

fn rd_u16(d: &[u8], o: usize) -> Option<u16> {
    d.get(o..o.checked_add(2)?).map(|b| u16::from_be_bytes([b[0], b[1]]))
}
fn rd_i16(d: &[u8], o: usize) -> Option<i16> {
    rd_u16(d, o).map(|v| v as i16)
}
fn rd_u32(d: &[u8], o: usize) -> Option<u32> {
    d.get(o..o.checked_add(4)?).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Find a table in the directory at `directory`: (offset, length), bounds-checked.
fn find_table(data: &[u8], directory: usize, tag: &[u8; 4]) -> Option<(usize, usize)> {
    let count = rd_u16(data, directory + 4)? as usize;
    for i in 0..count {
        let rec = directory + 12 + 16 * i;
        if data.get(rec..rec + 4)? == tag {
            let off = rd_u32(data, rec + 8)? as usize;
            let len = rd_u32(data, rec + 12)? as usize;
            return (off.checked_add(len)? <= data.len()).then_some((off, len));
        }
    }
    None
}

impl Font {
    /// Load a font: TrueType or OpenType (`glyf` or `CFF ` outlines), also
    /// when wrapped as WOFF or WOFF2.
    pub fn from_bytes(data: Vec<u8>) -> Result<Font, FontError> {
        Self::from_collection(data, 0)
    }

    /// Load font number `index` from a collection (`.ttc`), or the font itself.
    pub fn from_collection(data: Vec<u8>, index: u32) -> Result<Font, FontError> {
        use FontError::*;
        let data = match woff::decode(&data)? {
            Some(sfnt) => sfnt,
            None => data,
        };
        let tag = rd_u32(&data, 0).ok_or(Truncated)?;
        let offset = if tag == u32::from_be_bytes(*b"ttcf") {
            let count = rd_u32(&data, 8).ok_or(Truncated)?;
            if index >= count {
                return Err(Unsupported("font index out of range"));
            }
            rd_u32(&data, 12 + 4 * index as usize).ok_or(Truncated)? as usize
        } else {
            0
        };

        let version = rd_u32(&data, offset).ok_or(Truncated)?;
        if ![0x0001_0000, u32::from_be_bytes(*b"true"), u32::from_be_bytes(*b"OTTO")].contains(&version) {
            return Err(Unsupported("not a TrueType or OpenType font"));
        }
        rd_u16(&data, offset.checked_add(4).ok_or(Truncated)?).ok_or(Truncated)?;
        let find = |name: &'static str| -> Result<(usize, usize), FontError> {
            let tag: &[u8; 4] = name.as_bytes().try_into().map_err(|_| MissingTable(name))?;
            find_table(&data, offset, tag).ok_or(MissingTable(name))
        };

        let head = find("head")?;
        let hhea = find("hhea")?;
        let maxp = find("maxp")?;
        let hmtx = find("hmtx")?;
        let cmap = find("cmap")?;

        let units_per_em = rd_u16(&data, head.0 + 18).ok_or(Truncated)?;
        if units_per_em == 0 {
            return Err(Unsupported("unitsPerEm is zero"));
        }
        let outlines = if let (Ok(glyf), Ok(loca)) = (find("glyf"), find("loca")) {
            let long_loca = rd_i16(&data, head.0 + 50).ok_or(Truncated)? != 0;
            Outlines::Glyf { glyf, loca, long_loca }
        } else if let Ok(table) = find("CFF ") {
            Outlines::Cff(cff::Cff::parse(&data, table.0, table.1).ok_or(Malformed("bad CFF table"))?)
        } else if let Ok(table) = find("CFF2") {
            Outlines::Cff(cff::Cff::parse_cff2(&data, table.0, table.1).ok_or(Malformed("bad CFF2 table"))?)
        } else if ["CBDT", "sbix", "COLR", "SVG ", "EBDT"].iter().any(|t| find(t).is_ok()) {
            Outlines::None
        } else {
            return Err(MissingTable("glyf"));
        };
        let mut ascender = rd_i16(&data, hhea.0 + 4).ok_or(Truncated)?;
        let mut descender = rd_i16(&data, hhea.0 + 6).ok_or(Truncated)?;
        let mut line_gap = rd_i16(&data, hhea.0 + 8).ok_or(Truncated)?;
        let metrics_from_os2 = ascender == 0 && descender == 0;
        if metrics_from_os2 {
            // Some fonts only fill in the OS/2 "typographic" metrics.
            if let Ok(os2) = find("OS/2") {
                ascender = rd_i16(&data, os2.0 + 68).unwrap_or(0);
                descender = rd_i16(&data, os2.0 + 70).unwrap_or(0);
                line_gap = rd_i16(&data, os2.0 + 72).unwrap_or(0);
            }
        }
        let (x_height, cap_height) = match find("OS/2") {
            Ok(os2) if rd_u16(&data, os2.0).unwrap_or(0) >= 2 => {
                let xh = if os2.1 >= 88 { rd_i16(&data, os2.0 + 86).unwrap_or(0).max(0) } else { 0 };
                let ch = if os2.1 >= 90 { rd_i16(&data, os2.0 + 88).unwrap_or(0).max(0) } else { 0 };
                (xh, ch)
            }
            _ => (0, 0),
        };
        let num_hmetrics = rd_u16(&data, hhea.0 + 34).ok_or(Truncated)?.min((hmtx.1 / 4).min(0xFFFF) as u16);
        let num_glyphs = rd_u16(&data, maxp.0 + 4).ok_or(Truncated)?;
        let variation_cmap = pick_variation_cmap(&data, cmap.0);
        let (cmap, symbol_cmap) = match pick_cmap(&data, cmap.0) {
            Some(kind) => (Some(kind), false),
            None => (pick_symbol_cmap(&data, cmap.0), true),
        };
        let table = |name: &'static str| find(name).ok().map(|t| t.0);
        let layout = shape::Layout::load(&data, table("GSUB"), table("GPOS"), table("GDEF"), table("kern"));
        let (fvar, avar, gvar, hvar) = (table("fvar"), table("avar"), table("gvar"), table("HVAR"));
        let is_variable = fvar.is_some_and(|t| !var::axes(&data, t).is_empty());
        let vvar = table("VVAR");
        let mvar = table("MVAR");
        let color = color::ColorTables::new(table);

        let mut font = Font {
            data: std::sync::Arc::new(data),
            outlines: std::sync::Arc::new(outlines),
            hmtx,
            cmap,
            symbol_cmap,
            variation_cmap,
            layout: std::sync::Arc::new(layout),
            directory: offset,
            units_per_em,
            ascender,
            descender,
            line_gap,
            num_glyphs,
            num_hmetrics,
            fvar,
            is_variable,
            avar,
            gvar,
            hvar,
            vvar,
            mvar,
            metrics_from_os2,
            x_height,
            cap_height,
            coords: Vec::new(),
            var_advances: std::sync::Arc::new(Vec::new()),
            ascii_glyphs: [0; 128],
            ascii_advances: [0; 128],
            latin1_hi_glyphs: [0; 96],
            latin1_hi_advances: [0; 96],
            common_punct_glyphs: [0; shape::COMMON_PUNCT.len()],
            common_punct_advances: [0; shape::COMMON_PUNCT.len()],
            ascii_gsub_mask: u128::MAX,
            ascii_gpos_mask: u128::MAX,
            latin1_hi_gsub_mask: u128::MAX,
            latin1_hi_gpos_mask: u128::MAX,
            common_punct_gsub_mask: u32::MAX,
            common_punct_gpos_mask: u32::MAX,
            ascii_complex_gpos_mask: u128::MAX,
            ascii_kern: std::sync::Arc::new(std::sync::OnceLock::new()),
            color,
        };
        for b in 0u8..128 {
            let g = font.glyph_index_uncached(b as char);
            font.ascii_glyphs[b as usize] = g;
            font.ascii_advances[b as usize] = font.advance_width(g);
        }
        for cp in 0xA0u8..=0xFF {
            let idx = (cp - 0xA0) as usize;
            let g = font.glyph_index_uncached(cp as char);
            font.latin1_hi_glyphs[idx] = g;
            font.latin1_hi_advances[idx] = font.advance_width(g);
        }
        for (idx, &ch) in shape::COMMON_PUNCT.iter().enumerate() {
            let g = font.glyph_index_uncached(ch);
            font.common_punct_glyphs[idx] = g;
            font.common_punct_advances[idx] = font.advance_width(g);
        }
        let (gsub_mask, gpos_mask, complex_gpos_mask, l1_gsub_mask, l1_gpos_mask, cp_gsub_mask, cp_gpos_mask) =
            font.layout.latin1_masks(&font.data, &font.ascii_glyphs, &font.latin1_hi_glyphs, &font.common_punct_glyphs);
        font.ascii_gsub_mask = gsub_mask;
        font.ascii_gpos_mask = gpos_mask;
        font.ascii_complex_gpos_mask = complex_gpos_mask;
        font.latin1_hi_gsub_mask = l1_gsub_mask;
        font.latin1_hi_gpos_mask = l1_gpos_mask;
        font.common_punct_gsub_mask = cp_gsub_mask;
        font.common_punct_gpos_mask = cp_gpos_mask;
        Ok(font)
    }

    fn table(&self, tag: &[u8; 4]) -> Option<&[u8]> {
        let (off, len) = find_table(&self.data, self.directory, tag)?;
        self.data.get(off..off + len)
    }

    /// The family name from the `name` table, preferring the typographic
    /// family that groups all weights.
    pub fn family_name(&self) -> Option<String> {
        let names = names::Names::parse(self.table(b"name")?);
        names.typographic_family.or(names.family)
    }

    fn style(&self) -> names::Style {
        names::Style::parse(self.table(b"OS/2"), self.table(b"head"), self.table(b"post"))
    }

    /// The weight class: 400 is regular, 700 bold. For a variable font,
    /// the current position on its `wght` axis.
    pub fn weight(&self) -> u16 {
        let axes = self.variation_axes();
        if let Some(i) = axes.iter().position(|a| &a.tag == b"wght")
            && let Some(&n) = self.coords.get(i)
        {
            let a = axes[i];
            let w = if n < 0.0 { a.default + n * (a.default - a.min) } else { a.default + n * (a.max - a.default) };
            return w.round().clamp(1.0, 1000.0) as u16;
        }
        self.style().weight
    }

    /// The axes of a variable font (`fvar`), empty for other fonts.
    pub fn variation_axes(&self) -> Vec<VariationAxis> {
        self.fvar.map(|t| var::axes(&self.data, t)).unwrap_or_default()
    }

    pub fn is_variable(&self) -> bool {
        self.is_variable
    }

    /// Returns `true` iff applying `settings` produces at least one non-zero
    /// normalized variation coordinate (without cloning the `Font` or allocating
    /// per-glyph advance caches).
    pub fn has_non_default_variations(&self, settings: &[([u8; 4], f32)]) -> bool {
        if !self.is_variable || settings.is_empty() {
            return false;
        }
        let axes = self.variation_axes();
        if axes.is_empty() {
            return false;
        }
        let mut coords: Vec<f32> = axes
            .iter()
            .enumerate()
            .map(|(i, axis)| {
                let value = settings.iter().rev().find(|(tag, _)| *tag == axis.tag).map_or(axis.default, |s| s.1);
                var::normalize(&self.data, axis, value, self.avar, i)
            })
            .collect();
        if let Some(avar) = self.avar {
            var::avar_v2_apply(&self.data, avar, &mut coords);
        }
        coords.iter().any(|&c| c != 0.0)
    }

    /// Select an instance of a variable font by axis values in user units,
    /// such as `(*b"wght", 700.0)`. Axes not named keep their default;
    /// unknown axes are ignored. Outlines (`gvar`, `CFF2`) and advances
    /// (`HVAR`, or `gvar` phantom points) follow.
    pub fn set_variations(&mut self, settings: &[([u8; 4], f32)]) {
        let axes = self.variation_axes();
        let mut coords: Vec<f32> = axes
            .iter()
            .enumerate()
            .map(|(i, axis)| {
                let value = settings.iter().rev().find(|(tag, _)| *tag == axis.tag).map_or(axis.default, |s| s.1);
                var::normalize(&self.data, axis, value, self.avar, i)
            })
            .collect();
        if let Some(avar) = self.avar {
            var::avar_v2_apply(&self.data, avar, &mut coords);
        }
        self.coords = if coords.iter().all(|&c| c == 0.0) { Vec::new() } else { coords };
        self.var_advances = if self.coords.is_empty() {
            std::sync::Arc::new(Vec::new())
        } else {
            let nan_bits = f32::NAN.to_bits();
            std::sync::Arc::new((0..self.num_glyphs as usize).map(|_| std::sync::atomic::AtomicU32::new(nan_bits)).collect())
        };
    }

    /// A copy of this font at another variation instance (see
    /// [`set_variations`](Self::set_variations)).
    pub fn instance(&self, settings: &[([u8; 4], f32)]) -> Font {
        let mut font = self.clone();
        font.set_variations(settings);
        font
    }

    /// Whether the font is variable along the axis `tag` (such as `wght`).
    pub fn has_axis(&self, tag: &[u8; 4]) -> bool {
        self.variation_axes().iter().any(|a| &a.tag == tag)
    }

    /// The normalised variation coordinates (empty at the default instance).
    pub fn variation_coords(&self) -> &[f32] {
        &self.coords
    }

    pub fn is_italic(&self) -> bool {
        self.style().italic
    }

    pub fn is_monospace(&self) -> bool {
        self.style().monospace
    }

    /// Whether the font maps `c` to a real glyph.
    pub fn has_glyph(&self, c: char) -> bool {
        self.glyph_index(c) != 0
    }

    pub fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    pub fn num_glyphs(&self) -> u16 {
        self.num_glyphs
    }

    /// The height of lowercase letters at `px_size`, if the font says.
    pub fn x_height(&self, px_size: f32) -> Option<f32> {
        (self.x_height > 0).then(|| (self.x_height as f32 + self.mvar_delta(b"xhgt")) * px_size / self.units_per_em as f32)
    }

    /// The height of uppercase letters at `px_size`, if the font says.
    pub fn cap_height(&self, px_size: f32) -> Option<f32> {
        (self.cap_height > 0).then(|| (self.cap_height as f32 + self.mvar_delta(b"cpht")) * px_size / self.units_per_em as f32)
    }

    fn mvar_delta(&self, tag: &[u8; 4]) -> f32 {
        match self.mvar.filter(|_| !self.coords.is_empty()) {
            Some(mvar) => var::mvar_delta(&self.data, mvar, tag, &self.coords).unwrap_or(0.0),
            None => 0.0,
        }
    }

    /// The `MVAR` metric delta (in font units) for `tag` at the font's current
    /// variation coordinates, or `None` if `MVAR` or `tag` is absent.
    pub fn var_metric_delta(&self, tag: &[u8; 4]) -> Option<f32> {
        var::mvar_delta(&self.data, self.mvar?, tag, &self.coords)
    }

    /// Font-wide metrics in font units evaluated at normalised variation
    /// coordinates `coords`, with `MVAR` deltas applied when present.
    pub fn metrics_at_coords(&self, coords: &[f32]) -> VarMetrics {
        let delta = |tag: &[u8; 4]| -> f32 {
            match self.mvar.filter(|_| !coords.is_empty()) {
                Some(mvar) => var::mvar_delta(&self.data, mvar, tag, coords).unwrap_or(0.0),
                None => 0.0,
            }
        };
        let (asc_tag, dsc_tag, lgp_tag): (&[u8; 4], &[u8; 4], &[u8; 4]) =
            if self.metrics_from_os2 { (b"tasc", b"tdsc", b"tlgp") } else { (b"hasc", b"hdsc", b"hlgp") };
        let (underline_offset, underline_size) = match self.table(b"post") {
            Some(post) => match (rd_i16(post, 8), rd_i16(post, 10)) {
                (Some(pos), Some(thick)) => {
                    let off = if pos == 0 && thick == 0 { None } else { Some(pos as f32 + delta(b"undo")) };
                    let sz = thick as f32 + delta(b"unds");
                    (off, (sz > 0.0).then_some(sz))
                }
                _ => (None, None),
            },
            None => (None, None),
        };
        let (strikeout_offset, strikeout_size) = match self.table(b"OS/2") {
            Some(os2) => match (rd_i16(os2, 26), rd_i16(os2, 28)) {
                (Some(size), Some(pos)) => {
                    let off = if pos == 0 && size == 0 { None } else { Some(pos as f32 + delta(b"stro")) };
                    let sz = size as f32 + delta(b"strs");
                    (off, (sz > 0.0).then_some(sz))
                }
                _ => (None, None),
            },
            None => (None, None),
        };
        VarMetrics {
            ascender: self.ascender as f32 + delta(asc_tag),
            descender: self.descender as f32 + delta(dsc_tag),
            line_gap: self.line_gap as f32 + delta(lgp_tag),
            x_height: (self.x_height > 0).then(|| self.x_height as f32 + delta(b"xhgt")),
            cap_height: (self.cap_height > 0).then(|| self.cap_height as f32 + delta(b"cpht")),
            underline_offset,
            underline_size,
            strikeout_offset,
            strikeout_size,
        }
    }

    /// Vertical advance height delta (in font units) for `glyph` from `VVAR` at
    /// the current variation instance.
    pub fn vvar_advance_height_delta(&self, glyph: u16) -> Option<f32> {
        let vvar = self.vvar?;
        if self.coords.is_empty() {
            return Some(0.0);
        }
        var::vvar_advance_height(&self.data, vvar, glyph, &self.coords)
    }

    /// Top side bearing delta (in font units) for `glyph` from `VVAR` at the
    /// current variation instance.
    pub fn vvar_tsb_delta(&self, glyph: u16) -> Option<f32> {
        let vvar = self.vvar?;
        if self.coords.is_empty() {
            return Some(0.0);
        }
        var::vvar_tsb(&self.data, vvar, glyph, &self.coords)
    }

    /// Bottom side bearing delta (in font units) for `glyph` from `VVAR` at the
    /// current variation instance.
    pub fn vvar_bsb_delta(&self, glyph: u16) -> Option<f32> {
        let vvar = self.vvar?;
        if self.coords.is_empty() {
            return Some(0.0);
        }
        var::vvar_bsb(&self.data, vvar, glyph, &self.coords)
    }

    /// Vertical origin Y-coordinate delta (in font units) for `glyph` from
    /// `VVAR` at the current variation instance.
    pub fn vvar_vorg_delta(&self, glyph: u16) -> Option<f32> {
        let vvar = self.vvar?;
        if self.coords.is_empty() {
            return Some(0.0);
        }
        var::vvar_vorg(&self.data, vvar, glyph, &self.coords)
    }

    /// Suggested distance of the top of the underline from the baseline at
    /// `px_size` (OpenType `post.underlinePosition`, y-up: negative is below
    /// baseline), scaled to pixels.
    pub fn underline_position(&self, px_size: f32) -> Option<f32> {
        let post = self.table(b"post")?;
        let pos = rd_i16(post, 8)?;
        let thick = rd_i16(post, 10)?;
        if pos == 0 && thick == 0 {
            return None;
        }
        let s = px_size / self.units_per_em as f32;
        Some((pos as f32 + self.mvar_delta(b"undo")) * s)
    }

    /// Suggested underline stroke thickness at `px_size` (OpenType
    /// `post.underlineThickness`), scaled to pixels.
    pub fn underline_thickness(&self, px_size: f32) -> Option<f32> {
        let post = self.table(b"post")?;
        let thick = rd_i16(post, 10)? as f32 + self.mvar_delta(b"unds");
        (thick > 0.0).then(|| thick * px_size / self.units_per_em as f32)
    }

    /// Suggested distance of the top of the strikeout stroke from the baseline
    /// at `px_size` (OpenType `OS/2.yStrikeoutPosition`, y-up: positive is
    /// above baseline), scaled to pixels.
    pub fn strikeout_position(&self, px_size: f32) -> Option<f32> {
        let os2 = self.table(b"OS/2")?;
        let size = rd_i16(os2, 26)?;
        let pos = rd_i16(os2, 28)?;
        if pos == 0 && size == 0 {
            return None;
        }
        let s = px_size / self.units_per_em as f32;
        Some((pos as f32 + self.mvar_delta(b"stro")) * s)
    }

    /// Suggested strikeout stroke thickness at `px_size` (OpenType
    /// `OS/2.yStrikeoutSize`), scaled to pixels.
    pub fn strikeout_size(&self, px_size: f32) -> Option<f32> {
        let os2 = self.table(b"OS/2")?;
        let size = rd_i16(os2, 26)? as f32 + self.mvar_delta(b"strs");
        (size > 0.0).then(|| size * px_size / self.units_per_em as f32)
    }

    /// OpenType `BASE` table horizontal baseline coordinates in font units:
    /// `(hang, ideo, idtp, icft, icfb)`.
    fn base_horiz_coords(&self) -> (Option<i16>, Option<i16>, Option<i16>, Option<i16>, Option<i16>) {
        let (mut hang, mut ideo, mut idtp, mut icft, mut icfb) = (None, None, None, None, None);
        if let Some((boff, blen)) = find_table(&self.data, self.directory, b"BASE") {
            let b = &self.data[boff..boff + blen];
            if let Some(h_off) = rd_u16(b, 4).filter(|&o| o != 0).map(|o| o as usize) {
                if let (Some(bt_off), Some(bs_off)) = (rd_u16(b, h_off), rd_u16(b, h_off + 2)) {
                    let bt = h_off + bt_off as usize;
                    let bs = h_off + bs_off as usize;
                    let tag_cnt = rd_u16(b, bt).unwrap_or(0) as usize;
                    let script_cnt = rd_u16(b, bs).unwrap_or(0) as usize;
                    let mut chosen_bv: Option<usize> = None;
                    for i in 0..script_cnt {
                        let rec = bs + 2 + i * 6;
                        let Some(stag) = b.get(rec..rec + 4) else { break };
                        let Some(soff) = rd_u16(b, rec + 4).map(|o| o as usize) else { break };
                        let script = bs + soff;
                        let bv_off = rd_u16(b, script).unwrap_or(0) as usize;
                        if bv_off != 0 {
                            let bv = script + bv_off;
                            if stag == b"DFLT" || stag == b"latn" {
                                chosen_bv = Some(bv);
                                if stag == b"DFLT" {
                                    break;
                                }
                            } else if chosen_bv.is_none() {
                                chosen_bv = Some(bv);
                            }
                        }
                    }
                    if let Some(bv) = chosen_bv {
                        let coord_cnt = rd_u16(b, bv + 2).unwrap_or(0) as usize;
                        for j in 0..coord_cnt.min(tag_cnt) {
                            let Some(tag) = b.get(bt + 2 + j * 4..bt + 6 + j * 4) else { break };
                            let Some(coff) = rd_u16(b, bv + 4 + j * 2).map(|o| o as usize) else { break };
                            let Some(coord) = rd_i16(b, bv + coff + 2) else { continue };
                            match tag {
                                b"hang" => hang = Some(coord),
                                b"ideo" => ideo = Some(coord),
                                b"idtp" => idtp = Some(coord),
                                b"icft" => icft = Some(coord),
                                b"icfb" => icfb = Some(coord),
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        (hang, ideo, idtp, icft, icfb)
    }

    /// Vertical metrics for CSS Inline 3 `text-box-edge` / `text-box-trim` at `px_size`.
    pub fn text_box_metrics(&self, px_size: f32) -> TextBoxMetrics {
        let s = px_size / self.units_per_em.max(1) as f32;
        let vm = self.v_metrics(px_size);
        let ascent = vm.ascent;
        let descent = vm.descent.abs();
        let cap = self.cap_height(px_size).unwrap_or(ascent);
        let x_height = self.x_height(px_size).unwrap_or(0.5 * px_size);
        let (_hang, ideo, idtp, icft, icfb) = self.base_horiz_coords();
        let ideo_over = idtp.map(|c| c as f32 * s).unwrap_or(ascent);
        let ideo_under = ideo.map(|c| -(c as f32) * s).unwrap_or(descent);
        let ideo_ink_over = icft.map(|c| c as f32 * s).unwrap_or(ideo_over);
        let ideo_ink_under = icfb.map(|c| -(c as f32) * s).unwrap_or(ideo_under);
        TextBoxMetrics { ascent, descent, cap, x_height, ideo_over, ideo_under, ideo_ink_over, ideo_ink_under }
    }

    pub fn v_metrics(&self, px_size: f32) -> VMetrics {
        let s = px_size / self.units_per_em as f32;
        // Variable fonts adjust these through MVAR, under the tags of the
        // table they came from.
        let tags: [&[u8; 4]; 3] = if self.metrics_from_os2 { [b"tasc", b"tdsc", b"tlgp"] } else { [b"hasc", b"hdsc", b"hlgp"] };
        let delta = |tag: &[u8; 4]| match self.mvar.filter(|_| !self.coords.is_empty()) {
            Some(mvar) => var::mvar_delta(&self.data, mvar, tag, &self.coords).unwrap_or(0.0),
            None => 0.0,
        };
        VMetrics {
            ascent: (self.ascender as f32 + delta(tags[0])) * s,
            descent: -(self.descender as f32 + delta(tags[1])) * s,
            line_gap: (self.line_gap as f32 + delta(tags[2])) * s,
        }
    }

    /// Canvas 2D baseline metrics at `px_size`: `(em_ascent, em_descent, hanging, ideographic)`.
    /// Uses `OS/2` typographic ascender/descender (when `USE_TYPO_METRICS` is set or they sum
    /// to `units_per_em`) and OpenType `BASE` table `hang`/`ideo` coordinates when present.
    pub fn canvas_baselines(&self, px_size: f32) -> (f32, f32, Option<f32>, Option<f32>) {
        let s = px_size / self.units_per_em.max(1) as f32;
        let vm = self.v_metrics(px_size);
        let (mut ascent, mut descent) = (vm.ascent, vm.descent.abs());
        if let Some((off, len)) = find_table(&self.data, self.directory, b"OS/2") {
            if len >= 72 {
                let fs_sel = rd_u16(&self.data, off + 62).unwrap_or(0);
                let t_asc = rd_i16(&self.data, off + 68).unwrap_or(0);
                let t_desc = rd_i16(&self.data, off + 70).unwrap_or(0);
                let use_typo = (fs_sel & 0x80) != 0
                    || (t_asc as i32 - t_desc as i32 == self.units_per_em as i32)
                    || (t_asc > 0 && t_desc <= 0 && t_asc < self.ascender);
                if use_typo && (t_asc != 0 || t_desc != 0) {
                    ascent = t_asc as f32 * s;
                    descent = -(t_desc as f32) * s;
                }
            }
        }
        let (hang, ideo, _, _, _) = self.base_horiz_coords();
        (ascent, descent, hang.map(|c| c as f32 * s), ideo.map(|c| c as f32 * s))
    }

    /// The glyph for a character, or 0 (`.notdef`) if the font lacks it.
    pub fn glyph_index(&self, c: char) -> u16 {
        let cp = c as u32;
        if cp < 128 {
            return self.ascii_glyphs[cp as usize];
        }
        if (0xA0..=0xFF).contains(&cp) {
            return self.latin1_hi_glyphs[(cp - 0xA0) as usize];
        }
        if let Some(idx) = shape::common_punct_index(cp) {
            return self.common_punct_glyphs[idx];
        }
        self.glyph_index_uncached(c)
    }

    fn glyph_index_uncached(&self, c: char) -> u16 {
        let cp = c as u32;
        let glyph = self.cmap_lookup(cp);
        let glyph = if glyph == 0 && self.symbol_cmap && cp < 0x100 { self.cmap_lookup(0xF000 + cp) } else { glyph };
        if glyph < self.num_glyphs { glyph } else { 0 }
    }

    /// The glyph for the variation sequence `c` + `selector` (U+FE00..U+FE0F,
    /// U+E0100..U+E01EF), from a format 14 `cmap` subtable. `None` when the
    /// font does not list the sequence; the glyph `c` maps to on its own
    /// when the sequence is a "default" one.
    pub fn glyph_index_variant(&self, c: char, selector: char) -> Option<u16> {
        let glyph = match cmap14_lookup(&self.data, self.variation_cmap?, c as u32, selector as u32)? {
            Variant::Default => self.glyph_index(c),
            Variant::Glyph(glyph) => glyph,
        };
        (glyph != 0 && glyph < self.num_glyphs).then_some(glyph)
    }

    fn cmap_lookup(&self, cp: u32) -> u16 {
        let d = &self.data;
        match self.cmap {
            Some(CmapKind::Format4(t)) => cmap4_lookup(d, t, cp).unwrap_or(0),
            Some(CmapKind::Format6(t)) => cmap6_lookup(d, t, cp).unwrap_or(0),
            Some(CmapKind::Format12(t)) => cmap12_lookup(d, t, cp, false).unwrap_or(0),
            Some(CmapKind::Format13(t)) => cmap12_lookup(d, t, cp, true).unwrap_or(0),
            None => 0,
        }
    }

    /// Horizontal advance in font units.
    pub fn advance_width(&self, glyph: u16) -> u16 {
        self.advance_units(glyph).round().clamp(0.0, u16::MAX as f32) as u16
    }

    /// Horizontal advance in font units, at the current variation instance.
    fn advance_units(&self, glyph: u16) -> f32 {
        if self.num_hmetrics == 0 {
            return 0.0;
        }
        let i = glyph.min(self.num_hmetrics - 1) as usize;
        let base = rd_u16(&self.data, self.hmtx.0 + 4 * i).unwrap_or(0) as f32;
        if self.coords.is_empty() {
            return base;
        }
        if let Some(slot) = self.var_advances.get(glyph as usize) {
            let cached = f32::from_bits(slot.load(std::sync::atomic::Ordering::Relaxed));
            if !cached.is_nan() {
                return cached;
            }
            let delta = match self.hvar {
                Some(hvar) => var::hvar_advance(&self.data, hvar, glyph, &self.coords),
                None => self.phantom_advance_delta(glyph),
            };
            let val = (base + delta.unwrap_or(0.0)).max(0.0);
            slot.store(val.to_bits(), std::sync::atomic::Ordering::Relaxed);
            return val;
        }
        let delta = match self.hvar {
            Some(hvar) => var::hvar_advance(&self.data, hvar, glyph, &self.coords),
            None => self.phantom_advance_delta(glyph),
        };
        (base + delta.unwrap_or(0.0)).max(0.0)
    }

    /// Horizontal advance scaled to `px_size`.
    pub fn advance(&self, glyph: u16, px_size: f32) -> f32 {
        self.advance_units(glyph) * px_size / self.units_per_em as f32
    }

    /// Without `HVAR`, advances vary with `gvar`'s second phantom point.
    fn phantom_advance_delta(&self, glyph: u16) -> Option<f32> {
        let gvar = self.gvar?;
        let points = match self.glyph_data(glyph) {
            None => 0,
            Some(g) => match rd_i16(g, 0)? {
                0 => 0,
                n if n > 0 => rd_u16(g, 10 + 2 * (n as usize - 1))? as usize + 1,
                _ => composite_components(g)?,
            },
        };
        let original = vec![(0.0, 0.0); points + 4];
        let deltas = var::glyph_deltas(&self.data, gvar, glyph, &self.coords, &original, &[])?;
        Some(deltas[points + 1].0 - deltas[points].0)
    }

    /// The glyph outline in font units. Empty for blank glyphs like space.
    pub fn outline(&self, glyph: u16) -> Vec<Segment> {
        let mut out = Vec::new();
        match self.outlines.as_ref() {
            Outlines::Glyf { .. } => self.append_outline(glyph, &Transform::IDENTITY, 0, &mut 0, &mut out),
            Outlines::Cff(cff) if glyph < self.num_glyphs => cff.outline(&self.data, glyph, &self.coords, &mut out),
            _ => {}
        }
        out
    }

    /// Rasterise a glyph at `px_size`, shifted right by `x_shift` pixels (for
    /// sub-pixel positioning, 0.0..1.0).
    pub fn rasterize(&self, glyph: u16, px_size: f32, x_shift: f32) -> GlyphBitmap {
        let scale = px_size / self.units_per_em as f32;
        let mut outline = self.outline(glyph);
        if px_size <= 64.0 {
            snap_vertical(&mut outline, scale);
        }
        raster::rasterize(&outline, scale, x_shift)
    }

    fn glyph_data(&self, glyph: u16) -> Option<&[u8]> {
        let Outlines::Glyf { glyf, loca, long_loca } = *self.outlines else { return None };
        if glyph >= self.num_glyphs {
            return None;
        }
        let i = glyph as usize;
        let size = if long_loca { 4 } else { 2 };
        if (i + 2) * size > loca.1 {
            return None;
        }
        let (start, end) = if long_loca {
            (rd_u32(&self.data, loca.0 + 4 * i)? as usize, rd_u32(&self.data, loca.0 + 4 * i + 4)? as usize)
        } else {
            (rd_u16(&self.data, loca.0 + 2 * i)? as usize * 2, rd_u16(&self.data, loca.0 + 2 * i + 2)? as usize * 2)
        };
        if end <= start || end > glyf.1 {
            return None;
        }
        self.data.get(glyf.0 + start..glyf.0 + end)
    }

    fn append_outline(&self, glyph: u16, t: &Transform, depth: u32, work: &mut u32, out: &mut Vec<Segment>) {
        // Bound the nesting, the output and the number of glyphs visited:
        // a composite that uses itself many times adds nothing to `out`
        // and would otherwise branch 1024 ways eight levels deep.
        *work += 1;
        if depth > 8 || out.len() > 100_000 || *work > 10_000 {
            return;
        }
        let Some(g) = self.glyph_data(glyph) else { return };
        let Some(contours) = rd_i16(g, 0) else { return };
        let gvar = self.gvar.filter(|_| !self.coords.is_empty());
        if contours >= 0 {
            let Some(mut simple) = parse_simple_glyph(g, contours as usize) else { return };
            if let Some(gvar) = gvar {
                let mut original = simple.points.clone();
                original.extend([(0.0, 0.0); 4]);
                if let Some(deltas) = var::glyph_deltas(&self.data, gvar, glyph, &self.coords, &original, &simple.ends) {
                    for (p, d) in simple.points.iter_mut().zip(deltas) {
                        p.0 += d.0;
                        p.1 += d.1;
                    }
                }
            }
            simple.emit(t, out);
        } else {
            let deltas = gvar.and_then(|gvar| {
                let original = vec![(0.0, 0.0); composite_components(g)? + 4];
                var::glyph_deltas(&self.data, gvar, glyph, &self.coords, &original, &[])
            });
            self.composite_glyph(g, t, depth, work, deltas.as_deref(), out);
        }
    }

    fn composite_glyph(
        &self,
        g: &[u8],
        t: &Transform,
        depth: u32,
        work: &mut u32,
        deltas: Option<&[(f32, f32)]>,
        out: &mut Vec<Segment>,
    ) -> Option<()> {
        const ARGS_ARE_WORDS: u16 = 0x0001;
        const ARGS_ARE_XY: u16 = 0x0002;
        const HAVE_SCALE: u16 = 0x0008;
        const MORE_COMPONENTS: u16 = 0x0020;
        const HAVE_XY_SCALE: u16 = 0x0040;
        const HAVE_2X2: u16 = 0x0080;
        const SCALED_OFFSET: u16 = 0x0800;
        let f2dot14 = |v: i16| v as f32 / 16384.0;

        let mut p = 10;
        for component in 0..1024 {
            let flags = rd_u16(g, p)?;
            let child = rd_u16(g, p + 2)?;
            p += 4;
            let (arg1, arg2) = if flags & ARGS_ARE_WORDS != 0 {
                p += 4;
                (rd_i16(g, p - 4)? as f32, rd_i16(g, p - 2)? as f32)
            } else {
                p += 2;
                (*g.get(p - 2)? as i8 as f32, *g.get(p - 1)? as i8 as f32)
            };
            // Point-matching placement (args are point numbers) is not supported.
            let (dx, dy) = if flags & ARGS_ARE_XY != 0 { (arg1, arg2) } else { (0.0, 0.0) };
            // Variations move components by their offsets.
            let (dx, dy) = match deltas.and_then(|d| d.get(component)) {
                Some(d) if flags & ARGS_ARE_XY != 0 => (dx + d.0, dy + d.1),
                _ => (dx, dy),
            };
            let (mut a, mut b, mut c, mut d) = (1.0, 0.0, 0.0, 1.0);
            if flags & HAVE_SCALE != 0 {
                a = f2dot14(rd_i16(g, p)?);
                d = a;
                p += 2;
            } else if flags & HAVE_XY_SCALE != 0 {
                a = f2dot14(rd_i16(g, p)?);
                d = f2dot14(rd_i16(g, p + 2)?);
                p += 4;
            } else if flags & HAVE_2X2 != 0 {
                a = f2dot14(rd_i16(g, p)?);
                b = f2dot14(rd_i16(g, p + 2)?);
                c = f2dot14(rd_i16(g, p + 4)?);
                d = f2dot14(rd_i16(g, p + 6)?);
                p += 8;
            }
            // Offsets are in the parent's coordinates unless the font asks for them to be scaled too.
            let (dx, dy) = if flags & SCALED_OFFSET != 0 { (a * dx + c * dy, b * dx + d * dy) } else { (dx, dy) };
            let local = Transform { a, b, c, d, e: dx, f: dy };
            self.append_outline(child, &t.then(&local), depth + 1, work, out);
            if flags & MORE_COMPONENTS == 0 {
                return Some(());
            }
        }
        Some(())
    }
}

/// Affine transform: x' = a*x + c*y + e, y' = b*x + d*y + f.
#[derive(Clone, Copy)]
pub(crate) struct Transform {
    pub(crate) a: f32,
    pub(crate) b: f32,
    pub(crate) c: f32,
    pub(crate) d: f32,
    pub(crate) e: f32,
    pub(crate) f: f32,
}

impl Transform {
    pub(crate) const IDENTITY: Transform = Transform { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: 0.0 };

    pub(crate) fn apply(&self, x: f32, y: f32) -> Point {
        Point { x: self.a * x + self.c * y + self.e, y: self.b * x + self.d * y + self.f }
    }

    /// `self ∘ inner`: apply `inner` first, then `self`.
    pub(crate) fn then(&self, inner: &Transform) -> Transform {
        Transform {
            a: self.a * inner.a + self.c * inner.b,
            b: self.b * inner.a + self.d * inner.b,
            c: self.a * inner.c + self.c * inner.d,
            d: self.b * inner.c + self.d * inner.d,
            e: self.a * inner.e + self.c * inner.f + self.e,
            f: self.b * inner.e + self.d * inner.f + self.f,
        }
    }

    /// Inverse affine transform, or `None` if singular.
    pub(crate) fn invert(&self) -> Option<Transform> {
        let det = self.a * self.d - self.b * self.c;
        if det.abs() < 1e-12 || !det.is_finite() {
            return None;
        }
        let inv = 1.0 / det;
        Some(Transform {
            a: self.d * inv,
            b: -self.b * inv,
            c: -self.c * inv,
            d: self.a * inv,
            e: (self.c * self.f - self.d * self.e) * inv,
            f: (self.b * self.e - self.a * self.f) * inv,
        })
    }
}

/// The number of components of a composite glyph.
fn composite_components(g: &[u8]) -> Option<usize> {
    let mut p = 10;
    for count in 1..=1024 {
        let flags = rd_u16(g, p)?;
        p += 4 + if flags & 0x0001 != 0 { 4 } else { 2 };
        p += if flags & 0x0008 != 0 {
            2
        } else if flags & 0x0040 != 0 {
            4
        } else if flags & 0x0080 != 0 {
            8
        } else {
            0
        };
        if flags & 0x0020 == 0 {
            return Some(count);
        }
    }
    None
}

/// The points of a simple glyph, in font units.
struct SimpleGlyph {
    points: Vec<(f32, f32)>,
    on_curve: Vec<bool>,
    /// The last point of each contour.
    ends: Vec<usize>,
}

impl SimpleGlyph {
    fn emit(&self, t: &Transform, out: &mut Vec<Segment>) {
        let mut start = 0;
        for &end in &self.ends {
            if end < start || end >= self.points.len() {
                break;
            }
            let points: Vec<(Point, bool)> =
                (start..=end).map(|i| (t.apply(self.points[i].0, self.points[i].1), self.on_curve[i])).collect();
            contour_to_segments(&points, out);
            start = end + 1;
        }
    }
}

fn parse_simple_glyph(g: &[u8], contours: usize) -> Option<SimpleGlyph> {
    const ON_CURVE: u8 = 0x01;
    const X_SHORT: u8 = 0x02;
    const Y_SHORT: u8 = 0x04;
    const REPEAT: u8 = 0x08;
    const X_SAME_OR_POSITIVE: u8 = 0x10;
    const Y_SAME_OR_POSITIVE: u8 = 0x20;

    let mut p = 10;
    let mut ends = Vec::with_capacity(contours);
    for _ in 0..contours {
        ends.push(rd_u16(g, p)? as usize);
        p += 2;
    }
    let num_points = ends.last().map_or(0, |&e| e + 1);
    let instructions = rd_u16(g, p)? as usize;
    p += 2 + instructions;

    let mut flags = Vec::with_capacity(num_points);
    while flags.len() < num_points {
        let f = *g.get(p)?;
        p += 1;
        flags.push(f);
        if f & REPEAT != 0 {
            let count = *g.get(p)?;
            p += 1;
            for _ in 0..count {
                flags.push(f);
            }
        }
    }
    flags.truncate(num_points);

    let mut read_coords = |short: u8, same_or_positive: u8| -> Option<Vec<i32>> {
        let mut coords = Vec::with_capacity(num_points);
        let mut v = 0i32;
        for &f in &flags {
            if f & short != 0 {
                let delta = *g.get(p)? as i32;
                p += 1;
                v += if f & same_or_positive != 0 { delta } else { -delta };
            } else if f & same_or_positive == 0 {
                v += rd_i16(g, p)? as i32;
                p += 2;
            }
            coords.push(v);
        }
        Some(coords)
    };
    let xs = read_coords(X_SHORT, X_SAME_OR_POSITIVE)?;
    let ys = read_coords(Y_SHORT, Y_SAME_OR_POSITIVE)?;
    Some(SimpleGlyph {
        points: xs.iter().zip(&ys).map(|(&x, &y)| (x as f32, y as f32)).collect(),
        on_curve: flags.iter().map(|f| f & ON_CURVE != 0).collect(),
        ends,
    })
}

fn midpoint(a: Point, b: Point) -> Point {
    Point { x: (a.x + b.x) * 0.5, y: (a.y + b.y) * 0.5 }
}

/// Turn TrueType's on/off-curve points into lines and quadratic curves.
/// Two off-curve points in a row imply an on-curve point between them.
fn contour_to_segments(points: &[(Point, bool)], out: &mut Vec<Segment>) {
    let n = points.len();
    if n < 2 {
        return;
    }
    let (start, order): (Point, Vec<usize>) = match points.iter().position(|p| p.1) {
        Some(first_on) => (points[first_on].0, (1..n).map(|k| (first_on + k) % n).collect()),
        None => (midpoint(points[0].0, points[1].0), (1..=n).map(|k| k % n).collect()),
    };

    let mut current = start;
    let mut control: Option<Point> = None;
    for i in order {
        let (pt, on_curve) = points[i];
        match (on_curve, control) {
            (true, Some(c)) => {
                out.push(Segment::Quad(current, c, pt));
                current = pt;
                control = None;
            }
            (true, None) => {
                out.push(Segment::Line(current, pt));
                current = pt;
            }
            (false, Some(c)) => {
                let mid = midpoint(c, pt);
                out.push(Segment::Quad(current, c, mid));
                current = mid;
                control = Some(pt);
            }
            (false, None) => control = Some(pt),
        }
    }
    match control {
        Some(c) => out.push(Segment::Quad(current, c, start)),
        None if current != start => out.push(Segment::Line(current, start)),
        None => {}
    }
}

fn pick_cmap(d: &[u8], cmap: usize) -> Option<CmapKind> {
    let count = rd_u16(d, cmap + 2)? as usize;
    let mut best: Option<(u8, CmapKind)> = None;
    for i in 0..count {
        let rec = cmap + 4 + 8 * i;
        let platform = rd_u16(d, rec)?;
        let encoding = rd_u16(d, rec + 2)?;
        let table = cmap + rd_u32(d, rec + 4)? as usize;
        let Some(format) = rd_u16(d, table) else { continue };
        let unicode = platform == 0 || (platform == 3 && (encoding == 1 || encoding == 10));
        if !unicode {
            continue;
        }
        // Format 14 (variation sequences) is read separately.
        let candidate = match format {
            12 => (4, CmapKind::Format12(table)),
            13 => (3, CmapKind::Format13(table)),
            4 => (2, CmapKind::Format4(table)),
            6 => (1, CmapKind::Format6(table)),
            _ => continue,
        };
        if best.as_ref().is_none_or(|(score, _)| candidate.0 > *score) {
            best = Some(candidate);
        }
    }
    best.map(|(_, kind)| kind)
}

/// The Unicode variation sequences subtable (platform 0, encoding 5).
fn pick_variation_cmap(d: &[u8], cmap: usize) -> Option<usize> {
    let count = rd_u16(d, cmap + 2)? as usize;
    (0..count).find_map(|i| {
        let rec = cmap + 4 + 8 * i;
        let table = cmap + rd_u32(d, rec + 4)? as usize;
        (rd_u16(d, rec)? == 0 && rd_u16(d, rec + 2)? == 5 && rd_u16(d, table)? == 14).then_some(table)
    })
}

enum Variant {
    /// The sequence draws as the base character's usual glyph.
    Default,
    Glyph(u16),
}

pub(crate) fn rd_u24(d: &[u8], o: usize) -> Option<u32> {
    d.get(o..o.checked_add(3)?).map(|b| u32::from_be_bytes([0, b[0], b[1], b[2]]))
}

/// Binary search `count` records of `size` bytes from `start`; `order`
/// compares a record with the key.
fn search_records(count: usize, size: usize, start: usize, order: impl Fn(usize) -> Option<Ordering>) -> Option<usize> {
    let (mut lo, mut hi) = (0, count);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let rec = start + size * mid;
        match order(rec)? {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Some(rec),
        }
    }
    None
}

/// Look `cp` + `selector` up in the format 14 subtable at `t`.
fn cmap14_lookup(d: &[u8], t: usize, cp: u32, selector: u32) -> Option<Variant> {
    let records = rd_u32(d, t + 6)? as usize;
    let rec = search_records(records, 11, t + 10, |rec| Some(rd_u24(d, rec)?.cmp(&selector)))?;
    let default_uvs = rd_u32(d, rec + 3)? as usize;
    let non_default_uvs = rd_u32(d, rec + 7)? as usize;
    if non_default_uvs != 0 {
        let at = t + non_default_uvs;
        let count = rd_u32(d, at)? as usize;
        if let Some(mapping) = search_records(count, 5, at + 4, |m| Some(rd_u24(d, m)?.cmp(&cp))) {
            return Some(Variant::Glyph(rd_u16(d, mapping + 3)?));
        }
    }
    if default_uvs != 0 {
        let at = t + default_uvs;
        let count = rd_u32(d, at)? as usize;
        let range = |r: usize| -> Option<Ordering> {
            let start = rd_u24(d, r)?;
            let end = start + *d.get(r + 3)? as u32;
            Some(if end < cp {
                Ordering::Less
            } else if start > cp {
                Ordering::Greater
            } else {
                Ordering::Equal
            })
        };
        if search_records(count, 4, at + 4, range).is_some() {
            return Some(Variant::Default);
        }
    }
    None
}

/// The Windows symbol-encoded subtable, for fonts without a Unicode one.
fn pick_symbol_cmap(d: &[u8], cmap: usize) -> Option<CmapKind> {
    let count = rd_u16(d, cmap + 2)? as usize;
    for i in 0..count {
        let rec = cmap + 4 + 8 * i;
        if rd_u16(d, rec)? == 3 && rd_u16(d, rec + 2)? == 0 {
            let table = cmap + rd_u32(d, rec + 4)? as usize;
            if rd_u16(d, table) == Some(4) {
                return Some(CmapKind::Format4(table));
            }
        }
    }
    None
}

fn cmap6_lookup(d: &[u8], t: usize, cp: u32) -> Option<u16> {
    let first = rd_u16(d, t + 6)? as u32;
    let count = rd_u16(d, t + 8)? as u32;
    let i = cp.checked_sub(first).filter(|&i| i < count)?;
    rd_u16(d, t + 10 + 2 * i as usize)
}

fn cmap4_lookup(d: &[u8], t: usize, cp: u32) -> Option<u16> {
    if cp > 0xFFFF {
        return Some(0);
    }
    let cp = cp as u16;
    let seg_count = rd_u16(d, t + 6)? as usize / 2;
    let ends = t + 14;
    let starts = ends + 2 * seg_count + 2;
    let deltas = starts + 2 * seg_count;
    let range_offsets = deltas + 2 * seg_count;

    // Binary search for the first segment whose end code is >= cp.
    let (mut lo, mut hi) = (0, seg_count);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if rd_u16(d, ends + 2 * mid)? < cp {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= seg_count {
        return Some(0);
    }
    let start = rd_u16(d, starts + 2 * lo)?;
    if cp < start {
        return Some(0);
    }
    let delta = rd_u16(d, deltas + 2 * lo)?;
    let range_offset = rd_u16(d, range_offsets + 2 * lo)? as usize;
    if range_offset == 0 {
        return Some(cp.wrapping_add(delta));
    }
    let addr = range_offsets + 2 * lo + range_offset + 2 * (cp - start) as usize;
    let glyph = rd_u16(d, addr)?;
    Some(if glyph == 0 { 0 } else { glyph.wrapping_add(delta) })
}

/// Formats 12 and 13 (`constant`: every code point of a group maps to the same glyph).
fn cmap12_lookup(d: &[u8], t: usize, cp: u32, constant: bool) -> Option<u16> {
    let groups = rd_u32(d, t + 12)? as usize;
    let (mut lo, mut hi) = (0, groups);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let g = t + 16 + 12 * mid;
        let start = rd_u32(d, g)?;
        let end = rd_u32(d, g + 4)?;
        if cp < start {
            hi = mid;
        } else if cp > end {
            lo = mid + 1;
        } else {
            let glyph = rd_u32(d, g + 8)?.wrapping_add(if constant { 0 } else { cp - start });
            return Some(u16::try_from(glyph).unwrap_or(0));
        }
    }
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implied_on_curve_points() {
        let p = |x: f32, y: f32| Point { x, y };
        // A square of off-curve points makes four quads through the edge midpoints.
        let pts = [(p(0., 0.), false), (p(10., 0.), false), (p(10., 10.), false), (p(0., 10.), false)];
        let mut out = Vec::new();
        contour_to_segments(&pts, &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], Segment::Quad(p(5., 0.), p(10., 0.), p(10., 5.)));
        assert_eq!(out[3], Segment::Quad(p(0., 5.), p(0., 0.), p(5., 0.)));
    }

    #[test]
    fn cmap_format_14_variation_sequences() {
        let mut t = vec![0, 14, 0, 0, 0, 49, 0, 0, 0, 2];
        // U+FE00: default sequences only; U+FE0F: one non-default mapping.
        t.extend([0x00, 0xFE, 0x00, 0, 0, 0, 32, 0, 0, 0, 0]);
        t.extend([0x00, 0xFE, 0x0F, 0, 0, 0, 0, 0, 0, 0, 40]);
        // Default UVS: U+2600..=U+2602.
        t.extend([0, 0, 0, 1, 0x00, 0x26, 0x00, 2]);
        // Non-default UVS: U+263A -> glyph 77.
        t.extend([0, 0, 0, 1, 0x00, 0x26, 0x3A, 0, 77]);
        let lookup = |cp: u32, vs: u32| match cmap14_lookup(&t, 0, cp, vs) {
            Some(Variant::Default) => Some(0),
            Some(Variant::Glyph(g)) => Some(g),
            None => None,
        };
        assert_eq!(lookup(0x2601, 0xFE00), Some(0));
        assert_eq!(lookup(0x2603, 0xFE00), None);
        assert_eq!(lookup(0x263A, 0xFE0F), Some(77));
        assert_eq!(lookup(0x263A, 0xFE0E), None);
        assert_eq!(lookup(0x2601, 0xFE0F), None);
        assert!(cmap14_lookup(&t[..20], 0, 0x263A, 0xFE0F).is_none());
    }

    #[test]
    fn system_font_if_present() {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let Ok(data) = std::fs::read(format!("{windir}\\Fonts\\arial.ttf")) else { return };
        let font = Font::from_bytes(data).unwrap();
        let a = font.glyph_index('a');
        assert_ne!(a, 0);
        assert_ne!(font.glyph_index('å'), 0);
        assert!(!font.outline(a).is_empty());
        let bmp = font.rasterize(a, 32.0, 0.0);
        assert!(bmp.coverage.iter().any(|&c| c == 255));
    }

    #[test]
    fn measure_ascii_width_matches_shape_on_system_font() {
        let candidates = [
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSerif-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "C:\\Windows\\Fonts\\arial.ttf",
        ];
        let words = [
            "#1234",
            "@567m",
            "User",
            "AVToWaTaYoVA",
            "office",
            "workflow",
            "multi-line",
            "tag-9",
            "overflow-y:auto",
            "computeFrame_12(viewport,",
            "1.25,",
            "\"SlopBrowse\"",
            "W.T.F.",
            "LT-42",
        ];
        let mut tested = 0;
        for path in candidates {
            let Ok(data) = std::fs::read(path) else { continue };
            let font = Font::from_bytes(data).unwrap();
            for &word in &words {
                for &px in &[12.0f32, 13.0, 16.0] {
                    let shaped_w: f32 = font.shape(word, px).iter().map(|g| g.x_advance).sum();
                    let fast_w = font.measure_ascii_width(word, px).expect("printable ASCII word should take fast path");
                    assert_eq!(
                        fast_w.to_bits(),
                        shaped_w.to_bits(),
                        "font={path} word={word:?} px={px}: fast={fast_w} shaped={shaped_w}"
                    );
                }
            }
            assert!(font.measure_ascii_width("a b", 13.0).is_none());
            assert!(font.measure_ascii_width("åäö", 13.0).is_none());
            for &word in &[
                "Långt",
                "nyhetsflöde",
                "öar",
                "textmängd",
                "Väntar",
                "åäöÅÄÖ",
                "café",
                "naïve",
                "über",
                "·",
                "«bonjour»",
                "“hello”",
                "—",
                "–",
                "word—word",
                "10–20",
                "wait…",
                "€99™",
                "−42",
                "•",
                "\u{00A0}",
                "fi-ö",
                "AVÅ",
            ] {
                for &px in &[12.0f32, 13.0, 18.0] {
                    let shaped_w: f32 = font.shape(word, px).iter().map(|g| g.x_advance).sum();
                    if let Some(fast_w) = font.measure_simple_width(word, px) {
                        assert_eq!(
                            fast_w.to_bits(),
                            shaped_w.to_bits(),
                            "measure_simple_width mismatch: font={path} word={word:?} px={px}: fast={fast_w} shaped={shaped_w}"
                        );
                    }
                }
            }
            assert!(font.measure_simple_width("a b", 13.0).is_none());
            assert!(font.measure_simple_width("e\u{0301}", 13.0).is_none());
            assert!(font.measure_simple_width("a\u{00AD}b", 13.0).is_none());
            tested += 1;
        }
        let _ = tested;
    }
}

/// Light vertical hinting: stretch the outline a little so the glyph's
/// bottom and top fall on whole pixels, as hinted rasterizers do, so
/// horizontal edges are sharp (and a box glyph like Ahem's covers exactly
/// the pixels a box of its size does). Extents are taken from on-curve
/// points, where fonts put their extremes.
fn snap_vertical(segments: &mut [Segment], scale: f32) {
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for seg in segments.iter() {
        let (a, b) = match seg {
            Segment::Line(a, b) | Segment::Quad(a, _, b) | Segment::Cubic(a, _, _, b) => (a, b),
        };
        for p in [a, b] {
            lo = lo.min(p.y * scale);
            hi = hi.max(p.y * scale);
        }
    }
    if !(hi > lo) || !lo.is_finite() || !hi.is_finite() {
        return;
    }
    let (nlo, mut nhi) = (lo.round(), hi.round());
    if nhi <= nlo {
        nhi = nlo + 1.0;
    }
    if nlo == lo && nhi == hi {
        return;
    }
    let k = (nhi - nlo) / (hi - lo);
    let map = |p: &mut Point| p.y = (nlo + (p.y * scale - lo) * k) / scale;
    for seg in segments.iter_mut() {
        match seg {
            Segment::Line(a, b) => [a, b].into_iter().for_each(map),
            Segment::Quad(a, c, b) => [a, c, b].into_iter().for_each(map),
            Segment::Cubic(a, c1, c2, b) => [a, c1, c2, b].into_iter().for_each(map),
        }
    }
}
