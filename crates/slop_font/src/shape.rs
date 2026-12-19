//! Text shaping: characters to positioned glyphs.
//!
//! Applies `GSUB` substitutions (single, multiple, alternate, ligature,
//! contextual and chained contextual lookups of the `ccmp`, `liga`, `rlig`,
//! `clig` and `calt` features), then positions glyphs with `GPOS` (single and
//! pair adjustment, mark-to-base, mark-to-ligature and mark-to-mark
//! attachment, contextual positioning) or the legacy `kern` table. Lookup
//! flags (ignoring bases, ligatures, marks, mark attachment classes and mark
//! filtering sets) are honoured.
//!
//! Arabic, Syriac and N'Ko text is joined cursively (see [`crate::arabic`]):
//! each letter gets its positional form, and the script's own features are
//! applied in the stages of the OpenType Arabic shaping model: `ccmp` and
//! `locl`, then `isol`, `fina`, `medi` and `init` (each only to the glyphs
//! in that form), then `rlig`, then `calt`, `liga`, `clig` and `mset`; and
//! `kern`, `mark` and `mkmk` from GPOS. A font without positional forms in
//! GSUB gets the Unicode presentation forms (U+FB50..U+FEFC) from its `cmap`.
//! Text is shaped in logical order; [`Font::shape_rtl`] returns a
//! right-to-left run's glyphs in display order. There is no Indic shaping.

use crate::arabic::{self, FINA, INIT, ISOL, MEDI};
use crate::compose::compose;
use crate::{Font, rd_i16, rd_u16, rd_u32};

/// One positioned glyph of a shaped run. Distances are in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShapedGlyph {
    pub glyph: u16,
    /// Byte offset in the text of the first character this glyph stands for.
    pub cluster: usize,
    /// How far the pen moves after this glyph.
    pub x_advance: f32,
    /// Where to draw the glyph relative to the pen (y up).
    pub x_offset: f32,
    pub y_offset: f32,
}

/// An OpenType feature tag and value for [`Font::shape_with_features`].
/// `value == 0` disables the feature; `value > 0` enables it (and for
/// alternate substitution lookups, selects the 1-based alternate index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureSetting {
    pub tag: [u8; 4],
    pub value: u32,
}

/// A lookup with extension subtables already resolved.
#[derive(Clone, Default)]
struct Lookup {
    kind: u16,
    flag: u16,
    /// Absolute positions of the subtables.
    subtables: Vec<usize>,
    /// The mark filtering set, when the flag asks for one.
    mark_set: u16,
}

const IGNORE_BASES: u16 = 0x0002;
const IGNORE_LIGATURES: u16 = 0x0004;
const IGNORE_MARKS: u16 = 0x0008;
const USE_MARK_FILTERING_SET: u16 = 0x0010;
const MAX_LOOKUPS: usize = 4096;
const MAX_GLYPHS: usize = 1 << 16;
/// How deeply contextual lookups may nest other lookups.
const MAX_NESTING: u32 = 6;
/// Most lookup indices read from the features of a table: real fonts list
/// a few thousand, hostile ones may give each of 65535 features 65535.
const MAX_LOOKUP_READS: usize = 1 << 20;
/// Most subtables kept for all lookups of a table together.
const MAX_SUBTABLES: usize = 1 << 16;
/// Nested lookup applications allowed per glyph of a run (and at least
/// `MIN_NESTED_OPS` in all): contextual lookups whose records call back
/// into themselves would otherwise multiply into 64^7 applications.
const NESTED_OPS_PER_GLYPH: usize = 64;
const MIN_NESTED_OPS: usize = 4096;

/// The budget of nested lookup applications for a run of `glyphs` glyphs.
fn nested_ops(glyphs: usize) -> usize {
    (glyphs * NESTED_OPS_PER_GLYPH).max(MIN_NESTED_OPS)
}

/// Whether a lookup application at `depth` may go ahead: top-level ones
/// always may, nested ones while `ops` lasts.
fn take_op(depth: u32, ops: &mut usize) -> bool {
    if depth == 0 {
        return true;
    }
    if *ops == 0 {
        return false;
    }
    *ops -= 1;
    true
}

/// The lookups of a `GSUB` or `GPOS` table: all of them, by lookup list
/// index (contextual lookups refer to others by index), and the ones the
/// shaper's features turn on, in lookup order.
#[derive(Clone, Default)]
struct LookupList {
    all: Vec<Lookup>,
    active: Vec<u16>,
}

impl LookupList {
    fn active(&self) -> impl Iterator<Item = &Lookup> {
        self.active.iter().filter_map(|&i| self.all.get(i as usize))
    }
}

/// The shaping tables of a font, located once at load time.
/// The lookups for one cursively joined script (`arab`, `syrc`, `nko `).
#[derive(Clone, Default)]
struct ScriptPlan {
    tag: [u8; 4],
    /// GSUB stages, applied one after another; in each, lookups by index
    /// with the positional form a glyph must have (0: any glyph).
    gsub: Vec<Vec<(u16, u8)>>,
    /// The active GPOS lookups.
    gpos: Vec<u16>,
    /// Whether GSUB has any positional form feature (`isol`, `fina`,
    /// `medi`, `init`); without them the presentation forms stand in.
    forms: bool,
}

/// The scripts given their own plan, and their GSUB stages.
const JOINING_SCRIPTS: [&[u8; 4]; 3] = [b"arab", b"syrc", b"nko "];
const DEFAULT_SCRIPTS: [&[u8; 4]; 10] = [b"latn", b"DFLT", b"cyrl", b"grek", b"hani", b"kana", b"hang", b"bopo", b"tibt", b"hebr"];
const DEFAULT_GSUB_FEATURES: [&[u8; 4]; 6] = [b"rvrn", b"ccmp", b"liga", b"rlig", b"clig", b"calt"];
const DEFAULT_GPOS_FEATURES: [&[u8; 4]; 4] = [b"kern", b"mark", b"mkmk", b"dist"];

#[derive(Clone, Default)]
pub(crate) struct Layout {
    gsub: LookupList,
    gpos: LookupList,
    /// Table offsets for on-demand feature selection in `shape_with_features`.
    gsub_table: Option<usize>,
    gpos_table: Option<usize>,
    /// Plans for the joining scripts the font has features for.
    scripts: Vec<ScriptPlan>,
    /// The legacy `kern` table, used when `GPOS` has no kerning.
    kern: Option<usize>,
    /// The glyph class definition of `GDEF` (1 base, 2 ligature, 3 mark).
    glyph_classes: Option<usize>,
    /// The mark attachment class definition of `GDEF`.
    mark_attach_classes: Option<usize>,
    /// The mark glyph sets of `GDEF` (version 1.2).
    mark_sets: Option<usize>,
    /// The item variation store of `GDEF` (version 1.3), for GPOS values
    /// of variable fonts.
    var_store: Option<usize>,
}

/// Lazily built single-glyph and pairwise ASCII (`0x21..=0x7E`) horizontal
/// advance deltas for default-instance GPOS `SinglePos` / `PairPos` and legacy
/// `kern` tables, enabling O(N) zero-allocation width measurement on
/// proportional Latin fonts.
pub(crate) struct AsciiKern {
    single: [i16; 94],
    pairs: Box<[i16; 94 * 94]>,
    /// Any ASCII byte that cannot use the table (e.g. a `PairPos` subtable
    /// had a non-zero second value record that skips the next pair, or delta
    /// overflowed `i16`).
    complex_mask: u128,
}

fn first_input_coverage(d: &[u8], kind: u16, chained: bool, t: usize) -> Option<usize> {
    if !matches!(kind, 5 | 6 | 7 | 8) {
        let cov_off = rd_u16(d, t + 2)? as usize;
        return Some(t + cov_off);
    }
    let format = rd_u16(d, t)?;
    match format {
        1 | 2 => Some(t + rd_u16(d, t + 2)? as usize),
        3 => {
            let input_at = if chained {
                let bc = rd_u16(d, t + 2)? as usize;
                t + 4 + 2 * bc
            } else {
                t + 2
            };
            let input_count = rd_u16(d, input_at)? as usize;
            if input_count == 0 {
                return None;
            }
            let first = if chained { input_at + 2 } else { input_at + 4 };
            Some(t + rd_u16(d, first)? as usize)
        }
        _ => None,
    }
}

impl Layout {
    pub(crate) fn load(
        d: &[u8],
        gsub: Option<usize>,
        gpos: Option<usize>,
        gdef: Option<usize>,
        kern: Option<usize>,
    ) -> Layout {
        let collect = |table: Option<usize>, tags: &[&[u8; 4]], extension: u16| -> LookupList {
            table.and_then(|t| collect_lookups(d, t, tags, extension)).unwrap_or_default()
        };
        let kern_lookups = gpos.and_then(|t| active_lookups(d, t, &DEFAULT_SCRIPTS, &[b"kern"])).unwrap_or_default();
        let gpos_table = gpos;
        let gpos = collect(gpos, &DEFAULT_GPOS_FEATURES, 9);
        let has_gpos_kerning = kern_lookups.iter().any(|&i| (i as usize) < gpos.all.len());
        let gdef_offset = |at: usize, wide: bool| -> Option<usize> {
            let t = gdef?;
            let offset = if wide { rd_u32(d, t + at)? as usize } else { rd_u16(d, t + at)? as usize };
            (offset != 0).then_some(t + offset)
        };
        let gdef_minor = gdef.and_then(|t| rd_u16(d, t + 2)).unwrap_or(0);
        let mut scripts = Vec::new();
        for tag in JOINING_SCRIPTS {
            let in_gsub = gsub.is_some_and(|t| has_script(d, t, tag));
            let in_gpos = gpos_table.is_some_and(|t| has_script(d, t, tag));
            if !in_gsub && !in_gpos {
                continue;
            }
            // A table without the script falls back to the default ones.
            let own = [tag];
            let gsub_scripts: &[&[u8; 4]] = if in_gsub { &own } else { &DEFAULT_SCRIPTS };
            let gpos_scripts: &[&[u8; 4]] = if in_gpos { &own } else { &DEFAULT_SCRIPTS };
            let lookups = |tags: &[&[u8; 4]]| -> Vec<u16> {
                gsub.and_then(|t| active_lookups(d, t, gsub_scripts, tags)).unwrap_or_default()
            };
            let global = |tags: &[&[u8; 4]]| -> Vec<(u16, u8)> { lookups(tags).into_iter().map(|i| (i, 0)).collect() };
            let form = |tag: &[u8; 4], mask: u8| -> Vec<(u16, u8)> { lookups(&[tag]).into_iter().map(|i| (i, mask)).collect() };
            let stages = vec![
                global(&[b"ccmp", b"locl"]),
                form(b"isol", ISOL),
                form(b"fina", FINA),
                form(b"medi", MEDI),
                form(b"init", INIT),
                global(&[b"rlig"]),
                global(&[b"calt", b"liga", b"clig", b"mset"]),
            ];
            let forms = stages[1..5].iter().any(|s| !s.is_empty());
            let gpos = gpos_table
                .and_then(|t| active_lookups(d, t, gpos_scripts, &DEFAULT_GPOS_FEATURES))
                .unwrap_or_default();
            scripts.push(ScriptPlan { tag: *tag, gsub: stages.into_iter().filter(|s| !s.is_empty()).collect(), gpos, forms });
        }
        Layout {
            gsub: collect(gsub, &DEFAULT_GSUB_FEATURES, 7),
            gpos,
            gsub_table: gsub,
            gpos_table,
            scripts,
            kern: if has_gpos_kerning { None } else { kern },
            glyph_classes: gdef_offset(4, false),
            mark_attach_classes: gdef_offset(10, false),
            mark_sets: if gdef_minor >= 2 { gdef_offset(12, false) } else { None },
            var_store: if gdef_minor >= 3 { gdef_offset(14, true) } else { None },
        }
    }

    pub(crate) fn has_kerning(&self) -> bool {
        self.kern.is_some() || self.gpos.active().any(|l| l.kind == 2)
    }

    pub(crate) fn has_substitutions(&self) -> bool {
        !self.gsub.active.is_empty()
    }
}

/// High-frequency BMP punctuation and symbol characters precomputed on `Font`
/// (glyph ID, advance width, GSUB/GPOS participation bitmasks) so real-world
/// prose containing dashes, smart quotes, bullets, ellipses, or currency/symbol
/// marks stays on the zero-allocation measurement fast path.
pub(crate) const COMMON_PUNCT: [char; 17] = [
    '\u{2013}', // – en-dash
    '\u{2014}', // — em-dash
    '\u{2018}', // ‘ left single quotation mark
    '\u{2019}', // ’ right single quotation mark
    '\u{201A}', // ‚ single low-9 quotation mark
    '\u{201C}', // “ left double quotation mark
    '\u{201D}', // ” right double quotation mark
    '\u{201E}', // „ double low-9 quotation mark
    '\u{2022}', // • bullet
    '\u{2026}', // … horizontal ellipsis
    '\u{2032}', // ′ prime
    '\u{2033}', // ″ double prime
    '\u{2039}', // ‹ single left-pointing angle quotation mark
    '\u{203A}', // › single right-pointing angle quotation mark
    '\u{20AC}', // € euro sign
    '\u{2122}', // ™ trade mark sign
    '\u{2212}', // − minus sign
];

#[inline(always)]
pub(crate) fn common_punct_index(cp: u32) -> Option<usize> {
    if !(0x2013..=0x2212).contains(&cp) {
        return None;
    }
    match cp {
        0x2013 => Some(0),
        0x2014 => Some(1),
        0x2018 => Some(2),
        0x2019 => Some(3),
        0x201A => Some(4),
        0x201C => Some(5),
        0x201D => Some(6),
        0x201E => Some(7),
        0x2022 => Some(8),
        0x2026 => Some(9),
        0x2032 => Some(10),
        0x2033 => Some(11),
        0x2039 => Some(12),
        0x203A => Some(13),
        0x20AC => Some(14),
        0x2122 => Some(15),
        0x2212 => Some(16),
        _ => None,
    }
}

impl Layout {
    /// Precompute bitmasks over printable ASCII bytes (`0x21..=0x7E`), Latin-1
    /// Supplement (`0xA0..=0xFF`, excluding `0xAD`), and `COMMON_PUNCT` whose
    /// glyph appears in the first-glyph coverage of any default active GSUB or
    /// GPOS lookup, plus `complex_gpos_mask` for ASCII bytes touched by
    /// non-`SinglePos`/non-`PairPos` GPOS lookups or ignored by any active GPOS lookup.
    pub(crate) fn latin1_masks(
        &self,
        d: &[u8],
        ascii_glyphs: &[u16; 128],
        latin1_hi_glyphs: &[u16; 96],
        common_punct_glyphs: &[u16; COMMON_PUNCT.len()],
    ) -> (u128, u128, u128, u128, u128, u32, u32) {
        let mut gsub_mask = 0u128;
        let mut l1_gsub_mask = 0u128;
        let mut cp_gsub_mask = 0u32;
        for lookup in self.gsub.active() {
            let chained = lookup.kind == 6;
            if !matches!(lookup.kind, 1..=6) {
                gsub_mask = u128::MAX;
                l1_gsub_mask = u128::MAX;
                cp_gsub_mask = u32::MAX;
                break;
            }
            for &t in &lookup.subtables {
                let Some(cov) = first_input_coverage(d, lookup.kind, chained, t) else {
                    if matches!(lookup.kind, 5 | 6) && rd_u16(d, t).is_none_or(|f| !matches!(f, 1..=3)) {
                        gsub_mask = u128::MAX;
                        l1_gsub_mask = u128::MAX;
                        cp_gsub_mask = u32::MAX;
                    }
                    continue;
                };
                for b in 0x20u8..=0x7E {
                    let g = ascii_glyphs[b as usize];
                    if g != 0 && (gsub_mask & (1u128 << b)) == 0 && coverage(d, cov, g).is_some() {
                        gsub_mask |= 1u128 << b;
                    }
                }
                for cp in 0xA0u8..=0xFF {
                    if cp == 0xAD {
                        continue;
                    }
                    let idx = (cp - 0xA0) as usize;
                    let g = latin1_hi_glyphs[idx];
                    if g != 0 && (l1_gsub_mask & (1u128 << idx)) == 0 && coverage(d, cov, g).is_some() {
                        l1_gsub_mask |= 1u128 << idx;
                    }
                }
                for (idx, &g) in common_punct_glyphs.iter().enumerate() {
                    if g != 0 && (cp_gsub_mask & (1u32 << idx)) == 0 && coverage(d, cov, g).is_some() {
                        cp_gsub_mask |= 1u32 << idx;
                    }
                }
            }
        }
        let mut gpos_mask = 0u128;
        let mut complex_gpos_mask = 0u128;
        let mut l1_gpos_mask = 0u128;
        let mut cp_gpos_mask = 0u32;
        for lookup in self.gpos.active() {
            let chained = lookup.kind == 8;
            let simple_kind = matches!(lookup.kind, 1 | 2);
            if !matches!(lookup.kind, 1 | 2 | 4 | 5 | 6 | 7 | 8) {
                gpos_mask = u128::MAX;
                complex_gpos_mask = u128::MAX;
                l1_gpos_mask = u128::MAX;
                cp_gpos_mask = u32::MAX;
                break;
            }
            // If a lookup's flag skips an ASCII printable glyph (e.g. a mark),
            // `self.next()` in PairPos would jump over it; exclude it from the
            // flat pairwise table.
            if lookup.flag != 0 {
                for b in 0x21u8..=0x7E {
                    let g = ascii_glyphs[b as usize];
                    if g != 0 && self.ignores(d, lookup, g) {
                        complex_gpos_mask |= 1u128 << b;
                    }
                }
            }
            for &t in &lookup.subtables {
                let Some(cov) = first_input_coverage(d, lookup.kind, chained, t) else {
                    if matches!(lookup.kind, 7 | 8) && rd_u16(d, t).is_none_or(|f| !matches!(f, 1..=3)) {
                        gpos_mask = u128::MAX;
                        complex_gpos_mask = u128::MAX;
                        l1_gpos_mask = u128::MAX;
                        cp_gpos_mask = u32::MAX;
                    }
                    continue;
                };
                for b in 0x20u8..=0x7E {
                    let g = ascii_glyphs[b as usize];
                    if g != 0 && coverage(d, cov, g).is_some() {
                        if b == b' ' {
                            // Spaces are shaped alone, so only non-PairPos lookups can affect them.
                            if lookup.kind != 2 {
                                complex_gpos_mask |= 1u128 << b;
                            }
                        } else {
                            gpos_mask |= 1u128 << b;
                            if !simple_kind {
                                complex_gpos_mask |= 1u128 << b;
                            }
                        }
                    }
                }
                for cp in 0xA0u8..=0xFF {
                    if cp == 0xAD {
                        continue;
                    }
                    let idx = (cp - 0xA0) as usize;
                    let g = latin1_hi_glyphs[idx];
                    if g != 0 && (l1_gpos_mask & (1u128 << idx)) == 0 && coverage(d, cov, g).is_some() {
                        l1_gpos_mask |= 1u128 << idx;
                    }
                }
                for (idx, &g) in common_punct_glyphs.iter().enumerate() {
                    if g != 0 && (cp_gpos_mask & (1u32 << idx)) == 0 && coverage(d, cov, g).is_some() {
                        cp_gpos_mask |= 1u32 << idx;
                    }
                }
            }
        }
        (gsub_mask, gpos_mask, complex_gpos_mask, l1_gsub_mask, l1_gpos_mask, cp_gsub_mask, cp_gpos_mask)
    }

    /// Build the default-instance ASCII `SinglePos` + `PairPos` + legacy `kern`
    /// horizontal advance delta table.
    pub(crate) fn build_ascii_kern(&self, d: &[u8], ascii_glyphs: &[u16; 128]) -> Option<AsciiKern> {
        let mut single = [0i32; 94];
        let mut pairs = vec![0i32; 94 * 94];
        let mut complex_mask = 0u128;
        let var = Var { store: self.var_store, coords: &[] };

        for lookup in self.gpos.active() {
            match lookup.kind {
                1 => {
                    for b in 0x21u8..=0x7E {
                        let g = ascii_glyphs[b as usize];
                        if g == 0 || self.ignores(d, lookup, g) {
                            continue;
                        }
                        let mut pos = Position::default();
                        if lookup.subtables.iter().any(|&t| single_adjust(d, var, t, g, &mut pos).is_some()) {
                            if pos.x_offset != 0 || pos.y_offset != 0 {
                                complex_mask |= 1u128 << b;
                            } else {
                                single[(b - 0x21) as usize] += pos.x_advance;
                            }
                        }
                    }
                }
                2 => {
                    for b1 in 0x21u8..=0x7E {
                        let g1 = ascii_glyphs[b1 as usize];
                        if g1 == 0 || self.ignores(d, lookup, g1) {
                            continue;
                        }
                        // Quick check: does any subtable of this lookup cover g1?
                        let any_cov = lookup.subtables.iter().any(|&t| {
                            rd_u16(d, t + 2).is_some_and(|off| coverage(d, t + off as usize, g1).is_some())
                        });
                        if !any_cov {
                            continue;
                        }
                        let row = (b1 - 0x21) as usize * 94;
                        for b2 in 0x21u8..=0x7E {
                            let g2 = ascii_glyphs[b2 as usize];
                            if g2 == 0 || self.ignores(d, lookup, g2) {
                                continue;
                            }
                            let glyphs = [
                                Glyph { glyph: g1, cluster: 0, mask: 0 },
                                Glyph { glyph: g2, cluster: 1, mask: 0 },
                            ];
                            let mut pos = [Position::default(); 2];
                            if let Some(both) = lookup
                                .subtables
                                .iter()
                                .find_map(|&t| pair_adjust(d, var, t, &glyphs, &mut pos, 0, 1))
                            {
                                if both || pos[0].x_offset != 0 || pos[0].y_offset != 0 {
                                    // Non-zero second ValueRecord steps by 2 in OpenType,
                                    // and non-zero x/y offsets need full positioning.
                                    complex_mask |= (1u128 << b1) | (1u128 << b2);
                                } else {
                                    pairs[row + (b2 - 0x21) as usize] += pos[0].x_advance;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(kern) = self.kern {
            for b1 in 0x21u8..=0x7E {
                let g1 = ascii_glyphs[b1 as usize];
                if g1 == 0 {
                    continue;
                }
                let row = (b1 - 0x21) as usize * 94;
                for b2 in 0x21u8..=0x7E {
                    let g2 = ascii_glyphs[b2 as usize];
                    if g2 == 0 {
                        continue;
                    }
                    if let Some(k) = legacy_kerning(d, kern, g1, g2) {
                        pairs[row + (b2 - 0x21) as usize] += k;
                    }
                }
            }
        }
        let mut single_i16 = [0i16; 94];
        for i in 0..94 {
            match i16::try_from(single[i]) {
                Ok(v) => single_i16[i] = v,
                Err(_) => complex_mask |= 1u128 << (i as u8 + 0x21),
            }
        }
        let mut pairs_i16 = Box::new([0i16; 94 * 94]);
        for i in 0..94 {
            for j in 0..94 {
                match i16::try_from(pairs[i * 94 + j]) {
                    Ok(v) => pairs_i16[i * 94 + j] = v,
                    Err(_) => complex_mask |= (1u128 << (i as u8 + 0x21)) | (1u128 << (j as u8 + 0x21)),
                }
            }
        }
        Some(AsciiKern { single: single_i16, pairs: pairs_i16, complex_mask })
    }

    fn plan(&self, tag: &[u8; 4]) -> Option<&ScriptPlan> {
        self.scripts.iter().find(|p| &p.tag == tag)
    }

    fn glyph_class(&self, d: &[u8], glyph: u16) -> u16 {
        self.glyph_classes.map_or(0, |t| class_of(d, t, glyph))
    }

    fn is_mark(&self, d: &[u8], glyph: u16) -> bool {
        self.glyph_class(d, glyph) == 3
    }

    /// Whether `lookup` skips over `glyph`, by its flag.
    fn ignores(&self, d: &[u8], lookup: &Lookup, glyph: u16) -> bool {
        let flag = lookup.flag;
        if flag & 0xFF1E == 0 {
            return false;
        }
        match self.glyph_class(d, glyph) {
            1 => flag & IGNORE_BASES != 0,
            2 => flag & IGNORE_LIGATURES != 0,
            3 => {
                if flag & IGNORE_MARKS != 0 {
                    return true;
                }
                if flag & USE_MARK_FILTERING_SET != 0 {
                    let set = self.mark_sets.and_then(|t| {
                        if rd_u16(d, t)? != 1 || lookup.mark_set >= rd_u16(d, t + 2)? {
                            return None;
                        }
                        Some(t + rd_u32(d, t + 4 + 4 * lookup.mark_set as usize)? as usize)
                    });
                    return set.is_none_or(|set| coverage(d, set, glyph).is_none());
                }
                let attach_type = flag >> 8;
                attach_type != 0 && self.mark_attach_classes.map(|t| class_of(d, t, glyph)) != Some(attach_type)
            }
            _ => false,
        }
    }

    /// The next glyph after `i` that `lookup` does not skip.
    fn next(&self, d: &[u8], lookup: &Lookup, glyphs: &[Glyph], i: usize) -> Option<usize> {
        (i + 1..glyphs.len()).find(|&k| !self.ignores(d, lookup, glyphs[k].glyph))
    }

    /// The nearest glyph before `i` that `lookup` does not skip.
    fn prev(&self, d: &[u8], lookup: &Lookup, glyphs: &[Glyph], i: usize) -> Option<usize> {
        (0..i).rev().find(|&k| !self.ignores(d, lookup, glyphs[k].glyph))
    }
}

/// The lookups of the features `tags` for the default language of the
/// Latin, Cyrillic, Greek and default scripts.
fn collect_lookups(d: &[u8], t: usize, tags: &[&[u8; 4]], extension: u16) -> Option<LookupList> {
    let active = active_lookups(d, t, &DEFAULT_SCRIPTS, tags)?;
    let lookup_list = t + rd_u16(d, t + 8)? as usize;
    let lookup_count = (rd_u16(d, lookup_list)? as usize).min(MAX_LOOKUPS);
    let mut all = Vec::with_capacity(lookup_count);
    let mut budget = MAX_SUBTABLES;
    for index in 0..lookup_count {
        all.push(parse_lookup(d, lookup_list, index, extension, &mut budget).unwrap_or_default());
    }
    Some(LookupList { all, active })
}

/// Whether the script list of the GSUB or GPOS table at `t` has `tag`.
fn has_script(d: &[u8], t: usize, tag: &[u8; 4]) -> bool {
    let Some(script_list) = rd_u16(d, t + 4).map(|o| t + o as usize) else { return false };
    let count = rd_u16(d, script_list).unwrap_or(0) as usize;
    (0..count).any(|i| d.get(script_list + 2 + 6 * i..script_list + 6 + 6 * i) == Some(&tag[..]))
}

/// The lookup indices, in order and without repeats, that the features
/// `tags` turn on in the default language of `scripts`. Scripts, features
/// and lookups are collected as sets, so a font that lists the same ones
/// over and over costs no more than one that lists them once.
fn active_lookups(d: &[u8], t: usize, scripts: &[&[u8; 4]], tags: &[&[u8; 4]]) -> Option<Vec<u16>> {
    let script_list = t + rd_u16(d, t + 4)? as usize;
    let feature_list = t + rd_u16(d, t + 6)? as usize;

    let feature_count = rd_u16(d, feature_list)? as usize;
    let mut wanted = vec![false; feature_count];
    let script_count = rd_u16(d, script_list)? as usize;
    // Script tags are unique; only the first record of each counts.
    let mut seen: Vec<&[u8]> = Vec::new();
    for i in 0..script_count {
        let rec = script_list + 2 + 6 * i;
        let tag = d.get(rec..rec + 4)?;
        if !scripts.iter().any(|s| tag == *s) || seen.contains(&tag) {
            continue;
        }
        seen.push(tag);
        let script = script_list + rd_u16(d, rec + 4)? as usize;
        let mut lang_sys = rd_u16(d, script)? as usize;
        if lang_sys == 0 {
            // No default language system: take the first one listed.
            if rd_u16(d, script + 2)? == 0 {
                continue;
            }
            lang_sys = rd_u16(d, script + 8)? as usize;
        }
        let lang_sys = script + lang_sys;
        // 0xFFFF (no required feature) is past any feature count.
        if let Some(w) = wanted.get_mut(rd_u16(d, lang_sys + 2)? as usize) {
            *w = true;
        }
        for j in 0..rd_u16(d, lang_sys + 4)? as usize {
            if let Some(w) = wanted.get_mut(rd_u16(d, lang_sys + 6 + 2 * j)? as usize) {
                *w = true;
            }
        }
    }
    if script_count == 0 {
        wanted.fill(true);
    }

    let mut on = vec![false; MAX_LOOKUPS];
    let mut reads = 0usize;
    for f in (0..feature_count).filter(|&f| wanted[f]) {
        let rec = feature_list + 2 + 6 * f;
        let tag = d.get(rec..rec + 4)?;
        if !tags.iter().any(|t| tag == *t) {
            continue;
        }
        let feature = feature_list + rd_u16(d, rec + 4)? as usize;
        let count = rd_u16(d, feature + 2)? as usize;
        reads += count;
        if reads > MAX_LOOKUP_READS {
            break;
        }
        for k in 0..count {
            if let Some(o) = on.get_mut(rd_u16(d, feature + 4 + 2 * k)? as usize) {
                *o = true;
            }
        }
    }
    Some((0..MAX_LOOKUPS).filter(|&i| on[i]).map(|i| i as u16).collect())
}

/// Check whether a GSUB or GPOS table at `t` has a non-zero `FeatureVariations` table (v1.1+).
fn feature_variations_offset(d: &[u8], t: usize) -> Option<usize> {
    let major = rd_u16(d, t)?;
    let minor = rd_u16(d, t + 2)?;
    if major == 1 && minor >= 1 {
        let off = rd_u32(d, t + 10)? as usize;
        if off != 0 {
            return Some(t + off);
        }
    }
    None
}

/// Evaluate OpenType `FeatureVariations` (GSUB/GPOS v1.1) at normalized
/// coordinates `coords`, returning the first matching `FeatureTableSubstitution`
/// table offset, if any.
fn active_feature_substitution(d: &[u8], t: usize, coords: &[f32]) -> Option<usize> {
    let fv = feature_variations_offset(d, t)?;
    if rd_u16(d, fv)? != 1 {
        return None;
    }
    let rec_count = rd_u32(d, fv + 4)? as usize;
    for i in 0..rec_count.min(4096) {
        let rec = fv + 8 + 8 * i;
        let cond_off = rd_u32(d, rec)? as usize;
        let subst_off = rd_u32(d, rec + 4)? as usize;
        let matched = if cond_off == 0 {
            true
        } else {
            condition_set_matches(d, fv + cond_off, coords).unwrap_or(false)
        };
        if matched {
            return (subst_off != 0).then_some(fv + subst_off);
        }
    }
    None
}

fn condition_set_matches(d: &[u8], cs: usize, coords: &[f32]) -> Option<bool> {
    let count = rd_u16(d, cs)? as usize;
    for i in 0..count {
        let cond = cs + rd_u32(d, cs + 2 + 4 * i)? as usize;
        if rd_u16(d, cond)? != 1 {
            return Some(false);
        }
        let axis_index = rd_u16(d, cond + 2)? as usize;
        let min_val = rd_i16(d, cond + 4)? as f32 / 16384.0;
        let max_val = rd_i16(d, cond + 6)? as f32 / 16384.0;
        let coord = coords.get(axis_index).copied().unwrap_or(0.0);
        if coord < min_val || coord > max_val {
            return Some(false);
        }
    }
    Some(true)
}

fn substituted_feature_table(d: &[u8], subst: usize, feature_index: u16) -> Option<usize> {
    if rd_u16(d, subst)? != 1 {
        return None;
    }
    let count = rd_u16(d, subst + 4)? as usize;
    for i in 0..count {
        let rec = subst + 6 + 6 * i;
        if rd_u16(d, rec)? == feature_index {
            let alt = rd_u32(d, rec + 2)? as usize;
            return (alt != 0).then_some(subst + alt);
        }
    }
    None
}

/// Like [`active_lookups`], returning `(lookup_index, feature_value)` pairs
/// for features with `value > 0` (preserving alternate selectors for LookupType 3),
/// honoring GSUB/GPOS v1.1 `FeatureVariations` at `coords`.
fn active_lookups_with_values(
    d: &[u8],
    t: usize,
    scripts: &[&[u8; 4]],
    features: &[([u8; 4], u32)],
    coords: &[f32],
) -> Option<Vec<(u16, u32)>> {
    let script_list = t + rd_u16(d, t + 4)? as usize;
    let feature_list = t + rd_u16(d, t + 6)? as usize;
    let feat_subst = if coords.is_empty() { None } else { active_feature_substitution(d, t, coords) };

    let feature_count = rd_u16(d, feature_list)? as usize;
    let mut wanted = vec![false; feature_count];
    let script_count = rd_u16(d, script_list)? as usize;
    let mut seen: Vec<&[u8]> = Vec::new();
    for i in 0..script_count {
        let rec = script_list + 2 + 6 * i;
        let tag = d.get(rec..rec + 4)?;
        if !scripts.iter().any(|s| tag == *s) || seen.contains(&tag) {
            continue;
        }
        seen.push(tag);
        let script = script_list + rd_u16(d, rec + 4)? as usize;
        let mut lang_sys = rd_u16(d, script)? as usize;
        if lang_sys == 0 {
            if rd_u16(d, script + 2)? == 0 {
                continue;
            }
            lang_sys = rd_u16(d, script + 8)? as usize;
        }
        let lang_sys = script + lang_sys;
        if let Some(w) = wanted.get_mut(rd_u16(d, lang_sys + 2)? as usize) {
            *w = true;
        }
        for j in 0..rd_u16(d, lang_sys + 4)? as usize {
            if let Some(w) = wanted.get_mut(rd_u16(d, lang_sys + 6 + 2 * j)? as usize) {
                *w = true;
            }
        }
    }
    if script_count == 0 {
        wanted.fill(true);
    }

    let mut on: Vec<Option<u32>> = vec![None; MAX_LOOKUPS];
    let mut reads = 0usize;
    for f in (0..feature_count).filter(|&f| wanted[f]) {
        let rec = feature_list + 2 + 6 * f;
        let tag = d.get(rec..rec + 4)?;
        let Some(&(_, val)) = features.iter().find(|(ft, v)| *v > 0 && &ft[..] == tag) else {
            continue;
        };
        let feature = feat_subst
            .and_then(|s| substituted_feature_table(d, s, f as u16))
            .unwrap_or_else(|| feature_list + rd_u16(d, rec + 4).unwrap_or(0) as usize);
        let count = rd_u16(d, feature + 2)? as usize;
        reads += count;
        if reads > MAX_LOOKUP_READS {
            break;
        }
        for k in 0..count {
            if let Some(slot) = on.get_mut(rd_u16(d, feature + 4 + 2 * k)? as usize) {
                *slot = Some(slot.map_or(val, |prev| if val > 1 { val } else { prev }));
            }
        }
    }
    Some(on.into_iter().enumerate().filter_map(|(i, v)| v.map(|val| (i as u16, val))).collect())
}

/// Merge default-on features with user [`FeatureSetting`] overrides.
/// Later entries in `overrides` take precedence; `value == 0` disables a feature.
fn resolve_features(defaults: &[&[u8; 4]], overrides: &[FeatureSetting]) -> Vec<([u8; 4], u32)> {
    let mut out: Vec<([u8; 4], u32)> = defaults.iter().map(|t| (**t, 1)).collect();
    for f in overrides {
        if let Some(existing) = out.iter_mut().find(|(tag, _)| *tag == f.tag) {
            existing.1 = f.value;
        } else {
            out.push((f.tag, f.value));
        }
    }
    out.retain(|&(_, v)| v > 0);
    out
}

/// Parse lookup `index`, keeping no more of its subtables than are left
/// in `budget` (shared by all lookups of a table, as their offsets may all
/// point at one lookup with 65535 subtables).
fn parse_lookup(d: &[u8], lookup_list: usize, index: usize, extension: u16, budget: &mut usize) -> Option<Lookup> {
    let lookup = lookup_list + rd_u16(d, lookup_list + 2 + 2 * index)? as usize;
    let mut kind = rd_u16(d, lookup)?;
    let flag = rd_u16(d, lookup + 2)?;
    let count = rd_u16(d, lookup + 4)? as usize;
    let kept = count.min(*budget);
    *budget -= kept;
    let mut subtables = Vec::with_capacity(kept);
    let is_extension = kind == extension;
    for s in 0..kept {
        let mut subtable = lookup + rd_u16(d, lookup + 6 + 2 * s)? as usize;
        if is_extension {
            if rd_u16(d, subtable)? != 1 {
                continue;
            }
            kind = rd_u16(d, subtable + 2)?;
            subtable += rd_u32(d, subtable + 4)? as usize;
        }
        subtables.push(subtable);
    }
    let mark_set = if flag & USE_MARK_FILTERING_SET != 0 { rd_u16(d, lookup + 6 + 2 * count).unwrap_or(0) } else { 0 };
    Some(Lookup { kind, flag, subtables, mark_set })
}

/// The coverage index of `glyph` in the Coverage table at `t`.
fn coverage(d: &[u8], t: usize, glyph: u16) -> Option<u16> {
    let count = rd_u16(d, t + 2)? as usize;
    let (mut lo, mut hi) = (0, count);
    match rd_u16(d, t)? {
        1 => {
            while lo < hi {
                let mid = (lo + hi) / 2;
                let g = rd_u16(d, t + 4 + 2 * mid)?;
                if g == glyph {
                    return Some(mid as u16);
                }
                if g < glyph {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            None
        }
        2 => {
            while lo < hi {
                let mid = (lo + hi) / 2;
                let rec = t + 4 + 6 * mid;
                let (start, end) = (rd_u16(d, rec)?, rd_u16(d, rec + 2)?);
                if glyph < start {
                    hi = mid;
                } else if glyph > end {
                    lo = mid + 1;
                } else {
                    return Some(rd_u16(d, rec + 4)?.wrapping_add(glyph - start));
                }
            }
            None
        }
        _ => None,
    }
}

/// The class of `glyph` in the ClassDef table at `t` (0 if unlisted).
fn class_of(d: &[u8], t: usize, glyph: u16) -> u16 {
    let lookup = || -> Option<u16> {
        match rd_u16(d, t)? {
            1 => {
                let start = rd_u16(d, t + 2)?;
                let count = rd_u16(d, t + 4)?;
                let i = glyph.checked_sub(start).filter(|&i| i < count)?;
                rd_u16(d, t + 6 + 2 * i as usize)
            }
            2 => {
                let (mut lo, mut hi) = (0, rd_u16(d, t + 2)? as usize);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let rec = t + 4 + 6 * mid;
                    if glyph < rd_u16(d, rec)? {
                        hi = mid;
                    } else if glyph > rd_u16(d, rec + 2)? {
                        lo = mid + 1;
                    } else {
                        return rd_u16(d, rec + 4);
                    }
                }
                None
            }
            _ => None,
        }
    };
    lookup().unwrap_or(0)
}

#[derive(Clone, Copy)]
struct Glyph {
    glyph: u16,
    cluster: usize,
    /// The positional form (an `arabic` mask bit), or 0.
    mask: u8,
}

/// Position in font units.
#[derive(Clone, Copy, Default)]
struct Position {
    x_advance: i32,
    x_offset: i32,
    y_offset: i32,
    /// Attached to the glyph at this index, at this offset from its origin.
    attached: Option<(usize, i32, i32)>,
}

/// How a contextual rule's sequence entries are compared with glyphs.
#[derive(Clone, Copy)]
enum Match {
    /// The entries are glyph ids.
    Glyph,
    /// The entries are classes of the ClassDef table at this position.
    Class(usize),
    /// The entries are offsets of Coverage tables, from this position.
    Coverage(usize),
}

impl Match {
    fn test(self, d: &[u8], value: u16, glyph: u16) -> bool {
        match self {
            Match::Glyph => value == glyph,
            Match::Class(t) => class_of(d, t, glyph) == value,
            Match::Coverage(base) => coverage(d, base + value as usize, glyph).is_some(),
        }
    }
}

/// One part (backtrack, input or lookahead) of a contextual rule: `count`
/// 16-bit entries at `at`.
#[derive(Clone, Copy)]
struct Sequence {
    at: usize,
    count: usize,
    how: Match,
}

const NO_SEQUENCE: Sequence = Sequence { at: 0, count: 0, how: Match::Glyph };

/// A matched contextual rule: where its input glyphs are, and its
/// sequence lookup records (`count` records at `records`).
struct ContextMatch {
    input: Vec<usize>,
    records: usize,
    count: usize,
}

impl Layout {
    /// Match backtrack, input (after the glyph at `i`, which the caller has
    /// matched) and lookahead sequences around `glyphs[i]`.
    #[allow(clippy::too_many_arguments)]
    fn match_rule(
        &self,
        d: &[u8],
        lookup: &Lookup,
        glyphs: &[Glyph],
        i: usize,
        backtrack: Sequence,
        input: Sequence,
        lookahead: Sequence,
    ) -> Option<Vec<usize>> {
        let mut positions = Vec::with_capacity(input.count + 1);
        positions.push(i);
        let mut k = i;
        for n in 0..input.count {
            k = self.next(d, lookup, glyphs, k)?;
            if !input.how.test(d, rd_u16(d, input.at + 2 * n)?, glyphs[k].glyph) {
                return None;
            }
            positions.push(k);
        }
        for n in 0..lookahead.count {
            k = self.next(d, lookup, glyphs, k)?;
            if !lookahead.how.test(d, rd_u16(d, lookahead.at + 2 * n)?, glyphs[k].glyph) {
                return None;
            }
        }
        let mut k = i;
        for n in 0..backtrack.count {
            k = self.prev(d, lookup, glyphs, k)?;
            if !backtrack.how.test(d, rd_u16(d, backtrack.at + 2 * n)?, glyphs[k].glyph) {
                return None;
            }
        }
        Some(positions)
    }

    /// Match a (chained) contextual subtable at `glyphs[i]`: GSUB lookup
    /// types 5 and 6, GPOS 7 and 8 share their layout.
    fn match_context(&self, d: &[u8], lookup: &Lookup, chained: bool, t: usize, glyphs: &[Glyph], i: usize) -> Option<ContextMatch> {
        let glyph = glyphs[i].glyph;
        let format = rd_u16(d, t)?;
        let u16_at = |p: usize| rd_u16(d, p).map(|v| v as usize);
        if format == 3 {
            // Coverage based: a single rule with a coverage per position.
            let (backtrack, input_at) = if chained {
                let n = u16_at(t + 2)?;
                (Sequence { at: t + 4, count: n, how: Match::Coverage(t) }, t + 4 + 2 * n)
            } else {
                (NO_SEQUENCE, t + 2)
            };
            let input_count = u16_at(input_at)?;
            if input_count == 0 {
                return None;
            }
            // Contextual format 3 keeps its lookup count before the coverages.
            let first = if chained { input_at + 2 } else { input_at + 4 };
            coverage(d, t + u16_at(first)?, glyph)?;
            let input = Sequence { at: first + 2, count: input_count - 1, how: Match::Coverage(t) };
            let after_input = first + 2 * input_count;
            let (lookahead, records_count_at) = if chained {
                let n = u16_at(after_input)?;
                (Sequence { at: after_input + 2, count: n, how: Match::Coverage(t) }, after_input + 2 + 2 * n)
            } else {
                (NO_SEQUENCE, input_at + 2)
            };
            let (count, records) =
                if chained { (u16_at(records_count_at)?, records_count_at + 2) } else { (u16_at(records_count_at)?, after_input) };
            let input = self.match_rule(d, lookup, glyphs, i, backtrack, input, lookahead)?;
            return Some(ContextMatch { input, records, count });
        }

        let index = coverage(d, t + u16_at(t + 2)?, glyph)? as usize;
        // Formats 1 (glyph sequences) and 2 (class sequences).
        let (how, set_list, classes) = match (format, chained) {
            (1, _) => ([Match::Glyph; 3], t + 4, None),
            (2, false) => {
                let input = t + u16_at(t + 4)?;
                ([Match::Glyph, Match::Class(input), Match::Glyph], t + 6, Some(input))
            }
            (2, true) => {
                let class_def = |at: usize| -> Option<Match> { Some(Match::Class(t + u16_at(at)?)) };
                let input = t + u16_at(t + 6)?;
                ([class_def(t + 4)?, Match::Class(input), class_def(t + 8)?], t + 10, Some(input))
            }
            _ => return None,
        };
        let set_index = match classes {
            Some(input) => class_of(d, input, glyph) as usize,
            None => index,
        };
        if set_index >= u16_at(set_list)? {
            return None;
        }
        let set_offset = u16_at(set_list + 2 + 2 * set_index)?;
        if set_offset == 0 {
            return None;
        }
        let set = t + set_offset;
        for r in 0..u16_at(set)? {
            let rule = set + u16_at(set + 2 + 2 * r)?;
            let (backtrack, input_at) = if chained {
                let n = u16_at(rule)?;
                (Sequence { at: rule + 2, count: n, how: how[0] }, rule + 2 + 2 * n)
            } else {
                (NO_SEQUENCE, rule)
            };
            let input_count = u16_at(input_at)?;
            if input_count == 0 {
                continue;
            }
            let (input, after_input, lookahead, count_at) = if chained {
                let input = Sequence { at: input_at + 2, count: input_count - 1, how: how[1] };
                let after = input_at + 2 + 2 * (input_count - 1);
                let n = u16_at(after)?;
                (input, after, Sequence { at: after + 2, count: n, how: how[2] }, after + 2 + 2 * n)
            } else {
                // Contextual rules: glyph count, lookup count, input, records.
                let input = Sequence { at: input_at + 4, count: input_count - 1, how: how[1] };
                (input, input_at + 4 + 2 * (input_count - 1), NO_SEQUENCE, input_at + 2)
            };
            let Some(input) = self.match_rule(d, lookup, glyphs, i, backtrack, input, lookahead) else { continue };
            let count = u16_at(count_at)?;
            let records = if chained { count_at + 2 } else { after_input };
            return Some(ContextMatch { input, records, count });
        }
        None
    }

    /// Apply the GSUB lookups of `plan`, or the default features.
    #[cfg(test)]
    fn substitute(&self, d: &[u8], glyphs: &mut Vec<Glyph>, plan: Option<&ScriptPlan>) {
        self.substitute_with_features(d, glyphs, plan, &[]);
    }

    /// Apply GSUB lookups with optional [`FeatureSetting`] overrides.
    #[cfg(test)]
    fn substitute_with_features(&self, d: &[u8], glyphs: &mut Vec<Glyph>, plan: Option<&ScriptPlan>, features: &[FeatureSetting]) {
        self.substitute_with_features_and_coords(d, &[], glyphs, plan, features);
    }

    /// Apply GSUB lookups with optional [`FeatureSetting`] overrides and
    /// variation `coords` (for GSUB v1.1 `FeatureVariations`).
    fn substitute_with_features_and_coords(
        &self,
        d: &[u8],
        coords: &[f32],
        glyphs: &mut Vec<Glyph>,
        plan: Option<&ScriptPlan>,
        features: &[FeatureSetting],
    ) {
        let mut ops = nested_ops(glyphs.len());
        let has_fv = !coords.is_empty() && self.gsub_table.is_some_and(|t| feature_variations_offset(d, t).is_some());
        if features.is_empty() && !has_fv {
            match plan {
                None => {
                    for lookup in self.gsub.active() {
                        self.substitute_all(d, lookup, 0, 1, glyphs, &mut ops);
                    }
                }
                Some(plan) => {
                    for stage in &plan.gsub {
                        for &(index, mask) in stage {
                            if let Some(lookup) = self.gsub.all.get(index as usize) {
                                self.substitute_all(d, lookup, mask, 1, glyphs, &mut ops);
                            }
                        }
                    }
                }
            }
            return;
        }
        let Some(gsub_t) = self.gsub_table else { return };
        match plan {
            None => {
                let effective = resolve_features(&DEFAULT_GSUB_FEATURES, features);
                let active = active_lookups_with_values(d, gsub_t, &DEFAULT_SCRIPTS, &effective, coords).unwrap_or_default();
                for (index, val) in active {
                    if let Some(lookup) = self.gsub.all.get(index as usize) {
                        self.substitute_all(d, lookup, 0, val, glyphs, &mut ops);
                    }
                }
            }
            Some(plan) => {
                let own = [&plan.tag];
                let scripts: &[&[u8; 4]] = if has_script(d, gsub_t, &plan.tag) { &own } else { &DEFAULT_SCRIPTS };
                let stage_val = |tag: &[u8; 4]| -> u32 {
                    features.iter().rev().find(|f| &f.tag == tag).map_or(1, |f| f.value)
                };
                let run_tags = |tags: &[&[u8; 4]], mask: u8, glyphs: &mut Vec<Glyph>, ops: &mut usize| {
                    let active_tags: Vec<([u8; 4], u32)> =
                        tags.iter().filter_map(|t| { let v = stage_val(t); (v > 0).then_some((**t, v)) }).collect();
                    if active_tags.is_empty() {
                        return;
                    }
                    let lookups = active_lookups_with_values(d, gsub_t, scripts, &active_tags, coords).unwrap_or_default();
                    for (index, val) in lookups {
                        if let Some(lookup) = self.gsub.all.get(index as usize) {
                            self.substitute_all(d, lookup, mask, val, glyphs, ops);
                        }
                    }
                };
                run_tags(&[b"rvrn", b"ccmp", b"locl"], 0, glyphs, &mut ops);
                run_tags(&[b"isol"], ISOL, glyphs, &mut ops);
                run_tags(&[b"fina"], FINA, glyphs, &mut ops);
                run_tags(&[b"medi"], MEDI, glyphs, &mut ops);
                run_tags(&[b"init"], INIT, glyphs, &mut ops);
                run_tags(&[b"rlig"], 0, glyphs, &mut ops);
                let handled: [&[u8; 4]; 12] =
                    [b"rvrn", b"ccmp", b"locl", b"isol", b"fina", b"medi", b"init", b"rlig", b"calt", b"liga", b"clig", b"mset"];
                let mut final_feats = resolve_features(&[b"calt", b"liga", b"clig", b"mset"], features);
                final_feats.retain(|(tag, _)| !handled[..8].iter().any(|h| *h == tag));
                let lookups = active_lookups_with_values(d, gsub_t, scripts, &final_feats, coords).unwrap_or_default();
                for (index, val) in lookups {
                    if let Some(lookup) = self.gsub.all.get(index as usize) {
                        self.substitute_all(d, lookup, 0, val, glyphs, &mut ops);
                    }
                }
            }
        }
    }

    /// Apply `lookup` along the run, at the glyphs carrying `mask` (all
    /// glyphs when it is 0).
    fn substitute_all(&self, d: &[u8], lookup: &Lookup, mask: u8, alt_value: u32, glyphs: &mut Vec<Glyph>, ops: &mut usize) {
        if lookup.kind == 8 {
            // GSUB LookupType 8 (Reverse Chaining Contextual Single Substitution)
            // is applied in reverse order from the end of the run to the start.
            for i in (0..glyphs.len()).rev() {
                if (mask != 0 && glyphs[i].mask & mask == 0) || self.ignores(d, lookup, glyphs[i].glyph) {
                    continue;
                }
                self.substitute_at(d, lookup, alt_value, glyphs, i, 0, ops);
            }
            return;
        }
        let mut i = 0;
        while i < glyphs.len() && glyphs.len() < MAX_GLYPHS {
            if (mask != 0 && glyphs[i].mask & mask == 0) || self.ignores(d, lookup, glyphs[i].glyph) {
                i += 1;
                continue;
            }
            i += self.substitute_at(d, lookup, alt_value, glyphs, i, 0, ops).unwrap_or(1).max(1);
        }
    }

    /// Apply the first subtable of `lookup` that matches at `glyphs[i]`.
    /// Returns how many glyphs to step over. Nested applications (`depth`
    /// above 0) each take one of the run's `ops`.
    #[allow(clippy::too_many_arguments)]
    fn substitute_at(
        &self,
        d: &[u8],
        lookup: &Lookup,
        alt_value: u32,
        glyphs: &mut Vec<Glyph>,
        i: usize,
        depth: u32,
        ops: &mut usize,
    ) -> Option<usize> {
        if i >= glyphs.len() || depth > MAX_NESTING || !take_op(depth, ops) {
            return None;
        }
        lookup.subtables.iter().find_map(|&t| match lookup.kind {
            5 | 6 => {
                let found = self.match_context(d, lookup, lookup.kind == 6, t, glyphs, i)?;
                let mut input = found.input;
                for r in 0..found.count.min(64) {
                    let record = found.records + 4 * r;
                    let (Some(seq), Some(index)) = (rd_u16(d, record), rd_u16(d, record + 2)) else { break };
                    let (Some(&at), Some(nested)) = (input.get(seq as usize), self.gsub.all.get(index as usize)) else {
                        continue;
                    };
                    let before = glyphs.len();
                    self.substitute_at(d, nested, alt_value, glyphs, at, depth + 1, ops);
                    // Keep the later input positions pointing at the same glyphs.
                    let delta = glyphs.len() as isize - before as isize;
                    if delta != 0 {
                        for p in input.iter_mut().filter(|p| **p > at) {
                            *p = (*p as isize + delta).max(at as isize + 1) as usize;
                        }
                    }
                }
                let last = input.last().copied().unwrap_or(i).min(glyphs.len().saturating_sub(1));
                Some((last + 1).saturating_sub(i).max(1))
            }
            8 => self.substitute_reverse_chain(d, lookup, t, glyphs, i),
            kind => self.substitute_simple(d, lookup, kind, alt_value, t, glyphs, i),
        })
    }

    /// GSUB LookupType 8 Format 1: Reverse Chaining Contextual Single Substitution.
    fn substitute_reverse_chain(&self, d: &[u8], lookup: &Lookup, t: usize, glyphs: &mut [Glyph], i: usize) -> Option<usize> {
        if rd_u16(d, t)? != 1 {
            return None;
        }
        let cov_off = rd_u16(d, t + 2)? as usize;
        let index = coverage(d, t + cov_off, glyphs[i].glyph)? as usize;
        let back_count = rd_u16(d, t + 4)? as usize;
        let back_at = t + 6;
        let look_count_at = back_at + 2 * back_count;
        let look_count = rd_u16(d, look_count_at)? as usize;
        let look_at = look_count_at + 2;
        let subst_count_at = look_at + 2 * look_count;
        let subst_count = rd_u16(d, subst_count_at)? as usize;
        if index >= subst_count {
            return None;
        }
        let backtrack = Sequence { at: back_at, count: back_count, how: Match::Coverage(t) };
        let lookahead = Sequence { at: look_at, count: look_count, how: Match::Coverage(t) };
        self.match_rule(d, lookup, glyphs, i, backtrack, NO_SEQUENCE, lookahead)?;
        glyphs[i].glyph = rd_u16(d, subst_count_at + 2 + 2 * index)?;
        Some(1)
    }

    /// GSUB lookup types 1 to 4.
    #[allow(clippy::too_many_arguments)]
    fn substitute_simple(
        &self,
        d: &[u8],
        lookup: &Lookup,
        kind: u16,
        alt_value: u32,
        t: usize,
        glyphs: &mut Vec<Glyph>,
        i: usize,
    ) -> Option<usize> {
        let glyph = glyphs[i].glyph;
        let format = rd_u16(d, t)?;
        let index = coverage(d, t + rd_u16(d, t + 2)? as usize, glyph)? as usize;
        match (kind, format) {
            (1, 1) => {
                glyphs[i].glyph = glyph.wrapping_add(rd_u16(d, t + 4)?);
                Some(1)
            }
            (1, 2) => {
                if index >= rd_u16(d, t + 4)? as usize {
                    return None;
                }
                glyphs[i].glyph = rd_u16(d, t + 6 + 2 * index)?;
                Some(1)
            }
            (2, 1) => {
                if index >= rd_u16(d, t + 4)? as usize || glyphs.len() >= MAX_GLYPHS {
                    return None;
                }
                let sequence = t + rd_u16(d, t + 6 + 2 * index)? as usize;
                let count = rd_u16(d, sequence)? as usize;
                if count == 0 || count > 32 {
                    return None;
                }
                let (cluster, mask) = (glyphs[i].cluster, glyphs[i].mask);
                let mut replacement = Vec::with_capacity(count);
                for k in 0..count {
                    replacement.push(Glyph { glyph: rd_u16(d, sequence + 2 + 2 * k)?, cluster, mask });
                }
                glyphs.splice(i..=i, replacement);
                Some(count)
            }
            (3, 1) => {
                // Alternates: 1-based selector from `alt_value` (1 -> first alternate).
                if index >= rd_u16(d, t + 4)? as usize {
                    return None;
                }
                let set = t + rd_u16(d, t + 6 + 2 * index)? as usize;
                let alt_count = rd_u16(d, set)? as usize;
                let alt_idx = alt_value.saturating_sub(1) as usize;
                if alt_count == 0 || alt_idx >= alt_count {
                    return None;
                }
                glyphs[i].glyph = rd_u16(d, set + 2 + 2 * alt_idx)?;
                Some(1)
            }
            (4, 1) => {
                if index >= rd_u16(d, t + 4)? as usize {
                    return None;
                }
                let set = t + rd_u16(d, t + 6 + 2 * index)? as usize;
                'ligatures: for k in 0..rd_u16(d, set)? as usize {
                    let ligature = set + rd_u16(d, set + 2 + 2 * k)? as usize;
                    let components = rd_u16(d, ligature + 2)? as usize;
                    if components == 0 || components > 32 {
                        continue;
                    }
                    // Components may have skipped glyphs (marks, usually) between them.
                    let mut positions = Vec::with_capacity(components - 1);
                    let mut at = i;
                    for c in 1..components {
                        match self.next(d, lookup, glyphs, at) {
                            Some(next) if rd_u16(d, ligature + 2 + 2 * c) == Some(glyphs[next].glyph) => {
                                positions.push(next);
                                at = next;
                            }
                            _ => continue 'ligatures,
                        }
                    }
                    glyphs[i].glyph = rd_u16(d, ligature)?;
                    for &p in positions.iter().rev() {
                        glyphs.remove(p);
                    }
                    return Some(1);
                }
                None
            }
            _ => None,
        }
    }

    /// Position `glyphs` at the variation coordinates `coords`, with the
    /// GPOS lookups of `plan` or the default features. With `rtl`, marks
    /// are placed for the run being drawn in reverse.
    #[cfg(test)]
    fn position(&self, d: &[u8], coords: &[f32], glyphs: &[Glyph], positions: &mut [Position], plan: Option<&ScriptPlan>, rtl: bool) {
        self.position_with_features(d, coords, glyphs, positions, plan, rtl, &[]);
    }

    #[allow(clippy::too_many_arguments)]
    fn position_with_features(
        &self,
        d: &[u8],
        coords: &[f32],
        glyphs: &[Glyph],
        positions: &mut [Position],
        plan: Option<&ScriptPlan>,
        rtl: bool,
        features: &[FeatureSetting],
    ) {
        let var = Var { store: self.var_store, coords };
        let mut ops = nested_ops(glyphs.len());
        let has_fv = !coords.is_empty() && self.gpos_table.is_some_and(|t| feature_variations_offset(d, t).is_some());
        if features.is_empty() && !has_fv {
            match plan {
                Some(plan) => {
                    for &idx in &plan.gpos {
                        let Some(lookup) = self.gpos.all.get(idx as usize) else { continue };
                        let mut i = 0;
                        while i < glyphs.len() {
                            if self.ignores(d, lookup, glyphs[i].glyph) {
                                i += 1;
                                continue;
                            }
                            i += self.position_at(d, var, lookup, glyphs, positions, i, 0, &mut ops).unwrap_or(1).max(1);
                        }
                    }
                }
                None => {
                    for lookup in self.gpos.active() {
                        let mut i = 0;
                        while i < glyphs.len() {
                            if self.ignores(d, lookup, glyphs[i].glyph) {
                                i += 1;
                                continue;
                            }
                            i += self.position_at(d, var, lookup, glyphs, positions, i, 0, &mut ops).unwrap_or(1).max(1);
                        }
                    }
                }
            }
        } else if let Some(gpos_t) = self.gpos_table {
            let own;
            let scripts: &[&[u8; 4]] = match plan {
                Some(p) if has_script(d, gpos_t, &p.tag) => {
                    own = [&p.tag];
                    &own
                }
                _ => &DEFAULT_SCRIPTS,
            };
            let effective = resolve_features(&DEFAULT_GPOS_FEATURES, features);
            for (idx, _) in active_lookups_with_values(d, gpos_t, scripts, &effective, coords).unwrap_or_default() {
                let Some(lookup) = self.gpos.all.get(idx as usize) else { continue };
                let mut i = 0;
                while i < glyphs.len() {
                    if self.ignores(d, lookup, glyphs[i].glyph) {
                        i += 1;
                        continue;
                    }
                    i += self.position_at(d, var, lookup, glyphs, positions, i, 0, &mut ops).unwrap_or(1).max(1);
                }
            }
        }
        let kern_disabled = features.iter().rev().find(|f| &f.tag == b"kern").is_some_and(|f| f.value == 0);
        if !kern_disabled
            && let Some(kern) = self.kern
        {
            for i in 0..glyphs.len().saturating_sub(1) {
                positions[i].x_advance += legacy_kerning(d, kern, glyphs[i].glyph, glyphs[i + 1].glyph).unwrap_or(0);
            }
        }
        // Resolve attachments now that all advances are final. Drawn left
        // to right, the pen at the mark is past the advances from the base
        // on; drawn reversed, it is short of the advances after the base.
        for i in 0..positions.len() {
            if let Some((base, dx, dy)) = positions[i].attached {
                positions[i].x_advance = 0;
                let x = if rtl {
                    let between: i32 = positions[base + 1..=i].iter().map(|p| p.x_advance).sum();
                    positions[base].x_offset + dx + between
                } else {
                    let between: i32 = positions[base..i].iter().map(|p| p.x_advance).sum();
                    positions[base].x_offset + dx - between
                };
                positions[i].x_offset = x;
                positions[i].y_offset = positions[base].y_offset + dy;
            }
        }
    }

    /// Apply the first subtable of `lookup` that matches at `glyphs[i]`.
    /// Returns how many glyphs to step over. Nested applications (`depth`
    /// above 0) each take one of the run's `ops`.
    #[allow(clippy::too_many_arguments)]
    fn position_at(
        &self,
        d: &[u8],
        var: Var,
        lookup: &Lookup,
        glyphs: &[Glyph],
        positions: &mut [Position],
        i: usize,
        depth: u32,
        ops: &mut usize,
    ) -> Option<usize> {
        if i >= glyphs.len() || depth > MAX_NESTING || !take_op(depth, ops) {
            return None;
        }
        lookup.subtables.iter().find_map(|&t| match lookup.kind {
            1 => single_adjust(d, var, t, glyphs[i].glyph, &mut positions[i]).map(|_| 1),
            2 => {
                let j = self.next(d, lookup, glyphs, i)?;
                let both = pair_adjust(d, var, t, glyphs, positions, i, j)?;
                Some(if both { j + 1 - i } else { j - i })
            }
            4..=6 => self.attach_mark(d, var, lookup, t, glyphs, positions, i).map(|_| 1),
            7 | 8 => {
                let found = self.match_context(d, lookup, lookup.kind == 8, t, glyphs, i)?;
                for r in 0..found.count.min(64) {
                    let record = found.records + 4 * r;
                    let (Some(seq), Some(index)) = (rd_u16(d, record), rd_u16(d, record + 2)) else { break };
                    if let (Some(&at), Some(nested)) = (found.input.get(seq as usize), self.gpos.all.get(index as usize)) {
                        self.position_at(d, var, nested, glyphs, positions, at, depth + 1, ops);
                    }
                }
                Some(found.input.last().map_or(1, |&last| last + 1 - i))
            }
            _ => None,
        })
    }

    /// GPOS lookup types 4 (mark to base), 5 (mark to ligature, attached to
    /// the ligature's last component) and 6 (mark to mark), which share a layout.
    #[allow(clippy::too_many_arguments)]
    fn attach_mark(
        &self,
        d: &[u8],
        var: Var,
        lookup: &Lookup,
        t: usize,
        glyphs: &[Glyph],
        positions: &mut [Position],
        i: usize,
    ) -> Option<()> {
        if rd_u16(d, t)? != 1 || i == 0 {
            return None;
        }
        let mark_coverage = t + rd_u16(d, t + 2)? as usize;
        let mark_index = coverage(d, mark_coverage, glyphs[i].glyph)? as usize;
        let base = if lookup.kind == 6 {
            let previous = self.prev(d, lookup, glyphs, i)?;
            if self.glyph_classes.is_some() && !self.is_mark(d, glyphs[previous].glyph) {
                return None;
            }
            previous
        } else {
            // The nearest preceding glyph that is not itself a mark.
            (i.saturating_sub(8)..i).rev().find(|&k| {
                let g = glyphs[k].glyph;
                match self.glyph_classes {
                    Some(classes) => class_of(d, classes, g) != 3,
                    None => coverage(d, mark_coverage, g).is_none(),
                }
            })?
        };
        let base_index = coverage(d, t + rd_u16(d, t + 4)? as usize, glyphs[base].glyph)? as usize;
        let class_count = rd_u16(d, t + 6)? as usize;
        let mark_array = t + rd_u16(d, t + 8)? as usize;
        let base_array = t + rd_u16(d, t + 10)? as usize;
        if mark_index >= rd_u16(d, mark_array)? as usize || base_index >= rd_u16(d, base_array)? as usize {
            return None;
        }
        let mark_record = mark_array + 2 + 4 * mark_index;
        let class = rd_u16(d, mark_record)? as usize;
        if class >= class_count {
            return None;
        }
        let anchor = |pos: usize| -> Option<(i32, i32)> {
            let (mut x, mut y) = (rd_i16(d, pos + 2)? as i32, rd_i16(d, pos + 4)? as i32);
            // Format 3 anchors may move with variations.
            if rd_u16(d, pos)? == 3 {
                let device = |at: usize| rd_u16(d, at).filter(|&o| o != 0).map_or(0, |o| var.delta(d, pos + o as usize));
                x += device(pos + 6);
                y += device(pos + 8);
            }
            Some((x, y))
        };
        let mark_anchor = anchor(mark_array + rd_u16(d, mark_record + 2)? as usize)?;
        let base_anchor = if lookup.kind == 5 {
            let attach = base_array + rd_u16(d, base_array + 2 + 2 * base_index)? as usize;
            let components = rd_u16(d, attach)? as usize;
            let component = components.checked_sub(1)?;
            let offset = rd_u16(d, attach + 2 + 2 * (component * class_count + class))? as usize;
            if offset == 0 {
                return None;
            }
            anchor(attach + offset)?
        } else {
            let offset = rd_u16(d, base_array + 2 + 2 * (base_index * class_count + class))? as usize;
            if offset == 0 {
                return None;
            }
            anchor(base_array + offset)?
        };
        positions[i].attached = Some((base, base_anchor.0 - mark_anchor.0, base_anchor.1 - mark_anchor.1));
        Some(())
    }
}

/// The variation context of GPOS values: `GDEF`'s item variation store
/// and the font's coordinates.
#[derive(Clone, Copy)]
struct Var<'a> {
    store: Option<usize>,
    coords: &'a [f32],
}

impl Var<'_> {
    /// The delta of the VariationIndex table at `table` (Device tables with
    /// hinting deltas count as zero).
    fn delta(&self, d: &[u8], table: usize) -> i32 {
        let Some(store) = self.store.filter(|_| !self.coords.is_empty()) else { return 0 };
        let delta = || -> Option<f32> {
            if rd_u16(d, table + 4)? != 0x8000 {
                return None;
            }
            crate::var::item_delta(d, store, rd_u16(d, table)?, rd_u16(d, table + 2)?, self.coords)
        };
        delta().map_or(0, |v| v.round() as i32)
    }
}

/// GPOS lookup type 1.
fn single_adjust(d: &[u8], var: Var, t: usize, glyph: u16, out: &mut Position) -> Option<()> {
    let index = coverage(d, t + rd_u16(d, t + 2)? as usize, glyph)? as usize;
    let format = rd_u16(d, t + 4)?;
    match rd_u16(d, t)? {
        1 => apply_value(d, var, t, t + 6, format, out),
        2 => {
            if index >= rd_u16(d, t + 6)? as usize {
                return None;
            }
            apply_value(d, var, t, t + 8 + index * value_size(format), format, out)
        }
        _ => None,
    }
}

fn value_size(format: u16) -> usize {
    2 * (format & 0xff).count_ones() as usize
}

/// Add the placement and advance of the ValueRecord at `pos` to `out`,
/// with their variation deltas (device offsets are from `base`).
fn apply_value(d: &[u8], var: Var, base: usize, pos: usize, format: u16, out: &mut Position) -> Option<()> {
    let mut p = pos;
    let mut field = |bit: u16| -> Option<Option<i16>> {
        if format & bit == 0 {
            return Some(None);
        }
        p += 2;
        Some(Some(rd_i16(d, p - 2)?))
    };
    let (x_placement, y_placement, x_advance) = (field(1)?, field(2)?, field(4)?);
    let _y_advance = field(8)?;
    let (x_placement_device, y_placement_device, x_advance_device) = (field(0x10)?, field(0x20)?, field(0x40)?);
    let device = |offset: Option<i16>| offset.filter(|&o| o != 0).map_or(0, |o| var.delta(d, base + o as u16 as usize));
    out.x_offset += x_placement.unwrap_or(0) as i32 + device(x_placement_device);
    out.y_offset += y_placement.unwrap_or(0) as i32 + device(y_placement_device);
    out.x_advance += x_advance.unwrap_or(0) as i32 + device(x_advance_device);
    Some(())
}

/// GPOS lookup type 2. `Some(true)` if the second glyph was adjusted too
/// (it then cannot start the next pair).
fn pair_adjust(
    d: &[u8],
    var: Var,
    t: usize,
    glyphs: &[Glyph],
    positions: &mut [Position],
    i: usize,
    j: usize,
) -> Option<bool> {
    let (first, second) = (glyphs[i].glyph, glyphs[j].glyph);
    let format = rd_u16(d, t)?;
    let index = coverage(d, t + rd_u16(d, t + 2)? as usize, first)? as usize;
    let (format1, format2) = (rd_u16(d, t + 4)?, rd_u16(d, t + 6)?);
    let (size1, size2) = (value_size(format1), value_size(format2));
    // Device offsets are from the PairSet in format 1, the subtable in format 2.
    let mut base = t;
    let record = match format {
        1 => {
            if index >= rd_u16(d, t + 8)? as usize {
                return None;
            }
            let set = t + rd_u16(d, t + 10 + 2 * index)? as usize;
            base = set;
            let record_size = 2 + size1 + size2;
            let (mut lo, mut hi) = (0, rd_u16(d, set)? as usize);
            let mut found = None;
            while lo < hi {
                let mid = (lo + hi) / 2;
                let rec = set + 2 + mid * record_size;
                let g = rd_u16(d, rec)?;
                if g == second {
                    found = Some(rec + 2);
                    break;
                }
                if g < second {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            found?
        }
        2 => {
            let class1 = class_of(d, t + rd_u16(d, t + 8)? as usize, first) as usize;
            let class2 = class_of(d, t + rd_u16(d, t + 10)? as usize, second) as usize;
            let (count1, count2) = (rd_u16(d, t + 12)? as usize, rd_u16(d, t + 14)? as usize);
            if class1 >= count1 || class2 >= count2 {
                return None;
            }
            t + 16 + (class1 * count2 + class2) * (size1 + size2)
        }
        _ => return None,
    };
    apply_value(d, var, base, record, format1, &mut positions[i])?;
    apply_value(d, var, base, record + size1, format2, &mut positions[j])?;
    Some(format2 != 0)
}

/// Kerning from the format 0 subtables of a version 0 `kern` table.
fn legacy_kerning(d: &[u8], t: usize, left: u16, right: u16) -> Option<i32> {
    if rd_u16(d, t)? != 0 {
        return None;
    }
    let key = (left as u32) << 16 | right as u32;
    let mut total = 0;
    let mut p = t + 4;
    for _ in 0..rd_u16(d, t + 2)?.min(32) {
        let length = rd_u16(d, p + 2)? as usize;
        let coverage = rd_u16(d, p + 4)?;
        let mut size = length;
        if coverage >> 8 == 0 {
            let pairs = rd_u16(d, p + 6)? as usize;
            // The 16-bit length overflows in fonts with many pairs.
            size = size.max(14 + 6 * pairs);
            // Horizontal kerning, not "minimum" values, not cross-stream.
            if coverage & 0x07 == 0x01 {
                let (mut lo, mut hi) = (0, pairs);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let rec = p + 14 + 6 * mid;
                    let k = rd_u32(d, rec)?;
                    if k == key {
                        let value = rd_i16(d, rec + 4)? as i32;
                        total = if coverage & 0x08 != 0 { value } else { total + value };
                        break;
                    }
                    if k < key {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
            }
        }
        if size == 0 {
            break;
        }
        p += size;
    }
    Some(total)
}

/// What a character contributes before the font is consulted.
enum Class {
    /// Invisible and without width: joiners, variation selectors, bidi controls.
    Ignored,
    /// Drawn as a space even when the font has no glyph for it.
    Space,
    Other,
}

fn classify(c: char) -> Class {
    match c as u32 {
        0x09 | 0x0A | 0x0D => Class::Space,
        0x00..=0x1F | 0x7F..=0x9F => Class::Ignored,
        0xAD | 0x034F | 0x061C | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0xFEFF => Class::Ignored,
        0xFE00..=0xFE0F | 0xE0000..=0xE0FFF => Class::Ignored,
        0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 => Class::Space,
        _ => Class::Other,
    }
}

/// Whether shaping gives this character no glyph at all (zero-width
/// controls, joiners and variation selectors).
pub fn is_default_ignorable(c: char) -> bool {
    matches!(classify(c), Class::Ignored)
}

/// Invisible characters that GSUB lookups may match: ZWNJ, ZWJ, and the
/// tag characters of emoji flag sequences.
fn takes_part_in_substitution(c: char) -> bool {
    matches!(c as u32, 0x200C | 0x200D | 0xE0020..=0xE007F)
}

fn is_variation_selector(c: char) -> bool {
    matches!(c as u32, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
}

fn is_combining_mark(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F)
}

impl Font {
    /// Shape `text` at `px_size`: map characters to glyphs (composing base
    /// letters with combining marks when the font has the precomposed
    /// letter), apply ligatures and other substitutions, then kerning and
    /// mark attachment. Glyphs come back in logical order.
    pub fn shape(&self, text: &str, px_size: f32) -> Vec<ShapedGlyph> {
        self.shape_with_features(text, px_size, false, &[])
    }

    /// Shape `text`, given in logical order, as a right-to-left run: the
    /// glyphs come back in display order (the reverse of logical order),
    /// with marks placed for that order. The advances add up to the same
    /// width as [`shape`](Self::shape) gives.
    pub fn shape_rtl(&self, text: &str, px_size: f32) -> Vec<ShapedGlyph> {
        self.shape_with_features(text, px_size, true, &[])
    }

    /// Shape `text` at `px_size` with explicit OpenType GSUB/GPOS feature
    /// settings (e.g. enabling `smcp`/`tnum`/`ss01`, disabling `liga`/`kern`,
    /// or selecting LookupType 3 alternates via `value > 0`).
    pub fn shape_with_features(
        &self,
        text: &str,
        px_size: f32,
        rtl: bool,
        features: &[FeatureSetting],
    ) -> Vec<ShapedGlyph> {
        self.shape_run(text, px_size, rtl, features)
    }

    fn shape_run(&self, text: &str, px_size: f32, rtl: bool, features: &[FeatureSetting]) -> Vec<ShapedGlyph> {
        let d = &self.data[..];
        let mut glyphs: Vec<Glyph> = Vec::with_capacity(text.len());
        // Cursive joining: the script of the first joining letter decides
        // the features, and every character gets its positional form.
        let script = text.chars().find_map(|c| arabic::script(c).filter(|_| arabic::joining(c) != arabic::Joining::U));
        let plan = script.and_then(|tag| self.layout.plan(tag));
        let forms = match script {
            Some(_) => arabic::forms(&text.chars().collect::<Vec<_>>()),
            None => Vec::new(),
        };
        // Without GSUB forms, the presentation forms in the cmap stand in.
        let presentation = script == Some(b"arab") && plan.is_none_or(|p| !p.forms);
        // A lam just pushed in presentation forms, for the lam-alef ligatures.
        let mut lam: Option<(usize, u8)> = None;
        // The character behind the last glyph, while it can still take a combining mark.
        let mut previous: Option<char> = None;
        // The character behind the last glyph, for variation selectors.
        let mut base: Option<char> = None;
        // Glyphs of invisible characters kept only for substitutions.
        let mut hidden: Vec<u16> = Vec::new();
        for (n, (cluster, c)) in text.char_indices().enumerate() {
            if glyphs.len() >= MAX_GLYPHS {
                break;
            }
            let form = forms.get(n).copied().unwrap_or(0);
            let class = classify(c);
            if matches!(class, Class::Ignored) {
                if is_variation_selector(c) {
                    if let (Some(b), Some(last)) = (base.take(), glyphs.last_mut())
                        && let Some(glyph) = self.glyph_index_variant(b, c)
                    {
                        last.glyph = glyph;
                    }
                } else if takes_part_in_substitution(c) {
                    // Joiners and tags are matched by ligatures (emoji ZWJ
                    // and flag tag sequences), then hidden.
                    let glyph = self.glyph_index(c);
                    if glyph != 0 {
                        glyphs.push(Glyph { glyph, cluster, mask: 0 });
                        lam = None;
                        if !hidden.contains(&glyph) {
                            hidden.push(glyph);
                        }
                        base = None;
                    }
                }
                continue;
            }
            if is_combining_mark(c) {
                if let Some(composed) = previous.and_then(|p| compose(p, c)) {
                    let glyph = self.glyph_index(composed);
                    if glyph != 0 {
                        if let Some(last) = glyphs.last_mut() {
                            last.glyph = glyph;
                            previous = Some(composed);
                            base = Some(composed);
                            continue;
                        }
                    }
                }
            }
            let mut glyph = self.glyph_index(c);
            if glyph == 0 && matches!(class, Class::Space) {
                glyph = self.glyph_index(' ');
            }
            previous = (!is_combining_mark(c)).then_some(c);
            base = Some(c);
            if presentation && form != 0 {
                if let Some((at, lam_form)) = lam.take()
                    && let Some(ligature) = arabic::lam_alef(c, lam_form).map(|l| self.glyph_index(l)).filter(|&g| g != 0)
                {
                    glyphs[at].glyph = ligature;
                    continue;
                }
                if let Some(g) = arabic::presentation(c, form).map(|p| self.glyph_index(p)).filter(|&g| g != 0) {
                    glyph = g;
                }
                if c == '\u{0644}' && matches!(form, INIT | MEDI) {
                    lam = Some((glyphs.len(), form));
                }
            } else {
                lam = None;
            }
            glyphs.push(Glyph { glyph, cluster, mask: form });
        }

        self.layout.substitute_with_features_and_coords(d, &self.coords, &mut glyphs, plan, features);
        if !hidden.is_empty() {
            glyphs.retain(|g| !hidden.contains(&g.glyph));
        }
        let mut positions: Vec<Position> = glyphs
            .iter()
            .map(|g| Position { x_advance: self.advance_width(g.glyph) as i32, ..Position::default() })
            .collect();
        self.layout.position_with_features(d, &self.coords, &glyphs, &mut positions, plan, rtl, features);

        let scale = px_size / self.units_per_em as f32;
        let mut out: Vec<ShapedGlyph> = glyphs
            .iter()
            .zip(&positions)
            .map(|(g, p)| ShapedGlyph {
                glyph: g.glyph,
                cluster: g.cluster,
                x_advance: p.x_advance as f32 * scale,
                x_offset: p.x_offset as f32 * scale,
                y_offset: p.y_offset as f32 * scale,
            })
            .collect();
        if rtl {
            out.reverse();
        }
        out
    }

    /// Whether the font kerns (through `GPOS` or a `kern` table).
    pub fn has_kerning(&self) -> bool {
        self.layout.has_kerning()
    }

    /// Whether the font has ligatures or other substitutions that [`shape`](Self::shape) applies.
    pub fn has_substitutions(&self) -> bool {
        self.layout.has_substitutions()
    }

    /// Fast width measurement for a single printable ASCII word (bytes `0x21..=0x7E`,
    /// no spaces, all glyphs present in the primary face, default variation instance).
    /// Returns `None` if fallback shaping is required; otherwise returns the exact
    /// same width as `self.shape(text, px_size).iter().map(|g| g.x_advance).sum()`.
    pub fn measure_ascii_width(&self, text: &str, px_size: f32) -> Option<f32> {
        if !self.coords.is_empty() {
            return None;
        }
        let bytes = text.as_bytes();
        if bytes.is_empty() {
            return Some(0.0);
        }
        if bytes.len() > MAX_GLYPHS {
            return None;
        }
        let mut word_mask = 0u128;
        for &b in bytes {
            if !(0x21..=0x7E).contains(&b) {
                return None;
            }
            if self.ascii_glyphs[b as usize] == 0 {
                return None;
            }
            word_mask |= 1u128 << b;
        }
        let scale = px_size / self.units_per_em as f32;
        let need_gsub = (word_mask & self.ascii_gsub_mask) != 0;
        let need_gpos = (word_mask & self.ascii_gpos_mask) != 0 || self.layout.kern.is_some();
        if !need_gsub && !need_gpos {
            let mut w = 0.0f32;
            for &b in bytes {
                w += self.ascii_advances[b as usize] as f32 * scale;
            }
            return Some(w);
        }
        if !need_gsub && (word_mask & self.ascii_complex_gpos_mask) == 0 {
            let kern = self
                .ascii_kern
                .get_or_init(|| self.layout.build_ascii_kern(&self.data, &self.ascii_glyphs))
                .as_ref();
            if let Some(kern) = kern
                && (word_mask & kern.complex_mask) == 0
            {
                let mut w = 0.0f32;
                let mut prev = (bytes[0] - 0x21) as usize;
                let mut adv = self.ascii_advances[bytes[0] as usize] as i32 + kern.single[prev] as i32;
                for &b in &bytes[1..] {
                    let cur = (b - 0x21) as usize;
                    adv += kern.pairs[prev * 94 + cur] as i32;
                    w += adv as f32 * scale;
                    adv = self.ascii_advances[b as usize] as i32 + kern.single[cur] as i32;
                    prev = cur;
                }
                w += adv as f32 * scale;
                return Some(w);
            }
        }
        let d = &self.data[..];
        if !need_gsub && bytes.len() <= 64 {
            let mut glyphs = [Glyph { glyph: 0, cluster: 0, mask: 0 }; 64];
            let mut positions = [Position::default(); 64];
            let n = bytes.len();
            for (i, &b) in bytes.iter().enumerate() {
                glyphs[i] = Glyph { glyph: self.ascii_glyphs[b as usize], cluster: i, mask: 0 };
                positions[i].x_advance = self.ascii_advances[b as usize] as i32;
            }
            self.layout.position_with_features(d, &self.coords, &glyphs[..n], &mut positions[..n], None, false, &[]);
            let mut w = 0.0f32;
            for p in &positions[..n] {
                w += p.x_advance as f32 * scale;
            }
            return Some(w);
        }
        let mut glyphs: Vec<Glyph> = bytes
            .iter()
            .enumerate()
            .map(|(i, &b)| Glyph { glyph: self.ascii_glyphs[b as usize], cluster: i, mask: 0 })
            .collect();
        if need_gsub {
            self.layout.substitute_with_features_and_coords(d, &self.coords, &mut glyphs, None, &[]);
        }
        let mut positions: Vec<Position> = glyphs
            .iter()
            .map(|g| Position { x_advance: self.advance_width(g.glyph) as i32, ..Position::default() })
            .collect();
        if need_gpos || need_gsub {
            self.layout.position_with_features(d, &self.coords, &glyphs, &mut positions, None, false, &[]);
        }
        let mut w = 0.0f32;
        for p in &positions {
            w += p.x_advance as f32 * scale;
        }
        Some(w)
    }

    /// Fast zero-allocation width measurement for printable ASCII and simple
    /// non-ASCII words (Latin-1 `åäöéü·`, Latin Extended, smart quotes, etc.)
    /// when all glyphs exist in the primary face at the default variation
    /// instance, with no spaces, combining marks, Arabic joining, or ignored
    /// characters. Returns `None` if full shaping or font fallback is needed.
    pub fn measure_simple_width(&self, text: &str, px_size: f32) -> Option<f32> {
        if text.is_ascii() {
            return self.measure_ascii_width(text, px_size);
        }
        if !self.coords.is_empty() {
            return None;
        }
        if text.is_empty() {
            return Some(0.0);
        }
        let mut glyphs = [Glyph { glyph: 0, cluster: 0, mask: 0 }; 64];
        let mut positions = [Position::default(); 64];
        let mut n = 0usize;
        let mut ascii_mask = 0u128;
        let mut l1_mask = 0u128;
        let mut cp_mask = 0u32;
        let mut has_non_latin1 = false;
        for (cluster, c) in text.char_indices() {
            if n >= 64 {
                return None;
            }
            let u = c as u32;
            let (g, adv) = if u < 128 {
                if !(0x21..=0x7E).contains(&u) {
                    return None;
                }
                let g = self.ascii_glyphs[u as usize];
                if g == 0 {
                    return None;
                }
                ascii_mask |= 1u128 << u;
                (g, self.ascii_advances[u as usize])
            } else if (0xA0..=0xFF).contains(&u) && u != 0xAD {
                let idx = (u - 0xA0) as usize;
                let g = self.latin1_hi_glyphs[idx];
                if g == 0 {
                    return None;
                }
                l1_mask |= 1u128 << idx;
                (g, self.latin1_hi_advances[idx])
            } else if let Some(idx) = common_punct_index(u) {
                let g = self.common_punct_glyphs[idx];
                if g == 0 {
                    return None;
                }
                cp_mask |= 1u32 << idx;
                (g, self.common_punct_advances[idx])
            } else {
                if matches!(classify(c), Class::Ignored | Class::Space)
                    || is_combining_mark(c)
                    || (u >= 0x0600 && arabic::script(c).is_some())
                {
                    return None;
                }
                let g = self.glyph_index_uncached(c);
                if g == 0 {
                    return None;
                }
                has_non_latin1 = true;
                (g, self.advance_width(g))
            };
            glyphs[n] = Glyph { glyph: g, cluster, mask: 0 };
            positions[n].x_advance = adv as i32;
            n += 1;
        }
        let need_gsub = (ascii_mask & self.ascii_gsub_mask) != 0
            || (l1_mask & self.latin1_hi_gsub_mask) != 0
            || (cp_mask & self.common_punct_gsub_mask) != 0
            || (has_non_latin1 && self.layout.has_substitutions());
        if need_gsub {
            return None;
        }
        let need_gpos = (ascii_mask & self.ascii_gpos_mask) != 0
            || (l1_mask & self.latin1_hi_gpos_mask) != 0
            || (cp_mask & self.common_punct_gpos_mask) != 0
            || self.layout.kern.is_some()
            || (has_non_latin1 && self.layout.has_kerning());
        let scale = px_size / self.units_per_em as f32;
        if need_gpos {
            self.layout.position_with_features(&self.data, &self.coords, &glyphs[..n], &mut positions[..n], None, false, &[]);
        }
        let mut w = 0.0f32;
        for p in &positions[..n] {
            w += p.x_advance as f32 * scale;
        }
        Some(w)
    }

    /// Zero-allocation glyph stream for simple runs (printable ASCII, spaces,
    /// Latin-1 Supplement excluding soft hyphen, and `COMMON_PUNCT`) at the
    /// default variation instance when every glyph exists in the primary face
    /// and no GSUB substitutions, complex GPOS offsets, or non-ASCII kerning
    /// apply. Matches `TextRenderer::shape`'s word-by-word (space-split)
    /// shaping bit-for-bit, with `x_offset == 0.0` and `y_offset == 0.0`.
    /// Calls `emit(glyph_id, x_advance)` in order; stops early if `emit`
    /// returns `false`. Returns `None` if full shaping / fallback is required.
    pub fn for_each_simple_glyph(
        &self,
        text: &str,
        px_size: f32,
        mut emit: impl FnMut(u16, f32) -> bool,
    ) -> Option<()> {
        if !self.coords.is_empty() {
            return None;
        }
        if text.is_empty() {
            return Some(());
        }
        let scale = px_size / self.units_per_em as f32;
        if text.is_ascii() {
            let bytes = text.as_bytes();
            if bytes.len() > MAX_GLYPHS {
                return None;
            }
            let mut mask = 0u128;
            for &b in bytes {
                if !(0x20..=0x7E).contains(&b) {
                    return None;
                }
                if self.ascii_glyphs[b as usize] == 0 {
                    return None;
                }
                mask |= 1u128 << b;
            }
            if (mask & self.ascii_gsub_mask) != 0 || (mask & self.ascii_complex_gpos_mask) != 0 {
                return None;
            }
            let non_space_mask = mask & !(1u128 << b' ');
            let need_gpos = (non_space_mask & self.ascii_gpos_mask) != 0 || self.layout.kern.is_some();
            if !need_gpos {
                for &b in bytes {
                    let g = self.ascii_glyphs[b as usize];
                    let adv = self.ascii_advances[b as usize] as f32 * scale;
                    if !emit(g, adv) {
                        break;
                    }
                }
                return Some(());
            }
            let kern = self
                .ascii_kern
                .get_or_init(|| self.layout.build_ascii_kern(&self.data, &self.ascii_glyphs))
                .as_ref()?;
            if (non_space_mask & kern.complex_mask) != 0 {
                return None;
            }
            for (i, &b) in bytes.iter().enumerate() {
                let g = self.ascii_glyphs[b as usize];
                let adv = if b == b' ' {
                    self.ascii_advances[b as usize] as f32 * scale
                } else {
                    let cur = (b - 0x21) as usize;
                    let mut a = self.ascii_advances[b as usize] as i32 + kern.single[cur] as i32;
                    if let Some(&nb) = bytes.get(i + 1)
                        && nb != b' '
                    {
                        a += kern.pairs[cur * 94 + (nb - 0x21) as usize] as i32;
                    }
                    a as f32 * scale
                };
                if !emit(g, adv) {
                    break;
                }
            }
            return Some(());
        }

        // Non-ASCII simple text (Latin-1 Supplement + COMMON_PUNCT + ASCII + spaces).
        // Validate every char first so we never partially emit on fallback.
        if text.len() > MAX_GLYPHS {
            return None;
        }
        let mut ascii_mask = 0u128;
        let mut l1_mask = 0u128;
        let mut cp_mask = 0u32;
        let mut prev_ascii: Option<u8> = None;
        let mut ascii_before_non_ascii_mask = 0u128;
        for c in text.chars() {
            let u = c as u32;
            if u < 128 {
                if !(0x20..=0x7E).contains(&u) || self.ascii_glyphs[u as usize] == 0 {
                    return None;
                }
                ascii_mask |= 1u128 << u;
                prev_ascii = if u == 0x20 { None } else { Some(u as u8) };
            } else {
                if let Some(pa) = prev_ascii {
                    ascii_before_non_ascii_mask |= 1u128 << pa;
                }
                prev_ascii = None;
                if (0xA0..=0xFF).contains(&u) && u != 0xAD {
                    let idx = (u - 0xA0) as usize;
                    if self.latin1_hi_glyphs[idx] == 0 {
                        return None;
                    }
                    l1_mask |= 1u128 << idx;
                } else if let Some(idx) = common_punct_index(u) {
                    if self.common_punct_glyphs[idx] == 0 {
                        return None;
                    }
                    cp_mask |= 1u32 << idx;
                } else {
                    return None;
                }
            }
        }
        if (ascii_mask & self.ascii_gsub_mask) != 0
            || (l1_mask & self.latin1_hi_gsub_mask) != 0
            || (cp_mask & self.common_punct_gsub_mask) != 0
            || (ascii_mask & self.ascii_complex_gpos_mask) != 0
            || (l1_mask & self.latin1_hi_gpos_mask) != 0
            || (cp_mask & self.common_punct_gpos_mask) != 0
            || self.layout.kern.is_some()
        {
            return None;
        }
        // If any ASCII char with active GPOS coverage immediately precedes a
        // non-ASCII char in the same word, fall back to full shaping so cross-
        // class kerning (e.g. `T` + `’` or `V` + `ä`) is exact.
        if (ascii_before_non_ascii_mask & self.ascii_gpos_mask) != 0 {
            return None;
        }
        let non_space_ascii = ascii_mask & !(1u128 << b' ');
        let kern = if (non_space_ascii & self.ascii_gpos_mask) != 0 {
            let k = self
                .ascii_kern
                .get_or_init(|| self.layout.build_ascii_kern(&self.data, &self.ascii_glyphs))
                .as_ref()?;
            if (non_space_ascii & k.complex_mask) != 0 {
                return None;
            }
            Some(k)
        } else {
            None
        };
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            let u = c as u32;
            let (g, adv) = if u < 128 {
                let b = u as u8;
                let g = self.ascii_glyphs[u as usize];
                let adv = if b == b' ' {
                    self.ascii_advances[u as usize] as f32 * scale
                } else if let Some(k) = kern {
                    let cur = (b - 0x21) as usize;
                    let mut a = self.ascii_advances[u as usize] as i32 + k.single[cur] as i32;
                    if let Some(&nc) = chars.peek() {
                        let nu = nc as u32;
                        if (0x21..=0x7E).contains(&nu) {
                            a += k.pairs[cur * 94 + (nu - 0x21) as usize] as i32;
                        }
                    }
                    a as f32 * scale
                } else {
                    self.ascii_advances[u as usize] as f32 * scale
                };
                (g, adv)
            } else if (0xA0..=0xFF).contains(&u) {
                let idx = (u - 0xA0) as usize;
                (self.latin1_hi_glyphs[idx], self.latin1_hi_advances[idx] as f32 * scale)
            } else {
                let idx = common_punct_index(u).unwrap();
                (self.common_punct_glyphs[idx], self.common_punct_advances[idx] as f32 * scale)
            };
            if !emit(g, adv) {
                break;
            }
        }
        Some(())
    }

    /// Whether the font's `GSUB` table provides an OpenType feature with `tag`
    /// (such as `b"smcp"`, `b"c2sc"`, `b"pcap"`, `b"c2pc"`, `b"unic"`).
    pub fn has_feature(&self, tag: &[u8; 4]) -> bool {
        self.layout.gsub_table.is_some_and(|t| {
            active_lookups(&self.data, t, &DEFAULT_SCRIPTS, &[tag])
                .is_some_and(|lookups| !lookups.is_empty())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_kern_table_format_0() {
        // Version 0, one horizontal format 0 subtable with two pairs.
        let mut t: Vec<u8> = vec![0, 0, 0, 1, 0, 0, 0, 26, 0, 1, 0, 2, 0, 12, 0, 1, 0, 0];
        for (left, right, value) in [(3u16, 5u16, -80i16), (4, 5, 25)] {
            t.extend_from_slice(&left.to_be_bytes());
            t.extend_from_slice(&right.to_be_bytes());
            t.extend_from_slice(&value.to_be_bytes());
        }
        assert_eq!(legacy_kerning(&t, 0, 3, 5), Some(-80));
        assert_eq!(legacy_kerning(&t, 0, 4, 5), Some(25));
        assert_eq!(legacy_kerning(&t, 0, 5, 3), Some(0));
        assert_eq!(legacy_kerning(&t[..20], 0, 4, 5), None);
    }

    #[test]
    fn coverage_and_class_tables() {
        // Coverage format 1: glyphs 4, 9; format 2: range 10..=12 starting at index 2.
        let list = [0, 1, 0, 2, 0, 4, 0, 9];
        assert_eq!((coverage(&list, 0, 9), coverage(&list, 0, 5)), (Some(1), None));
        let ranges = [0, 2, 0, 1, 0, 10, 0, 12, 0, 2];
        assert_eq!((coverage(&ranges, 0, 11), coverage(&ranges, 0, 13)), (Some(3), None));
        // ClassDef format 1: glyphs 7, 8 have classes 2, 3.
        let classes = [0, 1, 0, 7, 0, 2, 0, 2, 0, 3];
        assert_eq!((class_of(&classes, 0, 8), class_of(&classes, 0, 9)), (3, 0));
    }

    fn words(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// A GSUB/GPOS table whose default script turns on `feature`, made of
    /// the lookups `active` out of `lookups`.
    fn layout_table(feature: &[u8; 4], active: &[u16], lookups: &[Vec<u8>]) -> Vec<u8> {
        let mut t = words(&[1, 0, 10, 30, 0]);
        t.extend(words(&[1]));
        t.extend(b"DFLT");
        t.extend(words(&[8, 4, 0, 0, 0xFFFF, 1, 0]));
        assert_eq!(t.len(), 30);
        t.extend(words(&[1]));
        t.extend(feature);
        t.extend(words(&[8, 0, active.len() as u16]));
        t.extend(words(active));
        let lookup_list = t.len();
        t[8..10].copy_from_slice(&(lookup_list as u16).to_be_bytes());
        t.extend(words(&[lookups.len() as u16]));
        let mut offset = 2 + 2 * lookups.len();
        for lookup in lookups {
            t.extend(words(&[offset as u16]));
            offset += lookup.len();
        }
        for lookup in lookups {
            t.extend(lookup);
        }
        t
    }

    /// A lookup with one subtable.
    fn lookup(kind: u16, flag: u16, subtable: Vec<u8>) -> Vec<u8> {
        let mut l = words(&[kind, flag, 1, 8]);
        l.extend(subtable);
        l
    }

    fn glyphs(ids: &[u16]) -> Vec<Glyph> {
        ids.iter().enumerate().map(|(cluster, &glyph)| Glyph { glyph, cluster, mask: 0 }).collect()
    }

    fn ids(glyphs: &[Glyph]) -> Vec<u16> {
        glyphs.iter().map(|g| g.glyph).collect()
    }

    #[test]
    fn chained_context_substitution() {
        // Lookup 0 (calt): after glyph 1 and before glyph 3, apply lookup 1 to glyph 2.
        let chain = words(&[3, 1, 20, 1, 26, 1, 32, 1, 0, 1, 1, 1, 1, 1, 1, 2, 1, 1, 3]);
        // Lookup 1: single substitution, glyph 2 becomes 2 + 8.
        let single = words(&[1, 6, 8, 1, 1, 2]);
        let d = layout_table(b"calt", &[0], &[lookup(6, 0, chain), lookup(1, 0, single)]);
        let layout = Layout::load(&d, Some(0), None, None, None);
        let mut run = glyphs(&[1, 2, 3, 2, 3, 5, 2, 3]);
        layout.substitute(&d, &mut run, None);
        assert_eq!(ids(&run), [1, 10, 3, 2, 3, 5, 2, 3]);
    }

    #[test]
    fn context_substitution_by_class() {
        // Format 2: glyphs 4 and 5 are class 1; a class 1 glyph followed by
        // another class 1 glyph goes through lookup 1 at the second one.
        let mut context = words(&[2, 12, 18, 2, 0, 28]);
        context.extend(words(&[1, 1, 4])); // coverage at 12 (only glyph 4 starts rules)
        context.extend(words(&[1, 4, 2, 1, 1])); // ClassDef at 18: 4, 5 -> class 1
        context.extend(words(&[1, 4, 2, 1, 1, 1, 1])); // rule set at 28, rule at +4: [class 1], record (1, 1)
        let single = words(&[1, 6, 100, 1, 1, 5]);
        let d = layout_table(b"calt", &[0], &[lookup(5, 0, context), lookup(1, 0, single)]);
        let layout = Layout::load(&d, Some(0), None, None, None);
        let mut run = glyphs(&[4, 5, 5, 4, 4]);
        layout.substitute(&d, &mut run, None);
        assert_eq!(ids(&run), [4, 105, 5, 4, 4]);
    }

    #[test]
    fn ligature_skips_marks_when_the_lookup_says_so() {
        // Ligature "1 2" -> 9; glyph 7 is a mark in GDEF.
        let ligature = words(&[1, 8, 1, 14, 1, 1, 1, 1, 4, 9, 2, 2]);
        let gsub = layout_table(b"liga", &[0], &[lookup(4, IGNORE_MARKS, ligature)]);
        let gdef_at = gsub.len();
        let mut d = gsub.clone();
        d.extend(words(&[1, 0, 12, 0, 0, 0, 1, 7, 1, 3]));
        let layout = Layout::load(&d, Some(0), None, Some(gdef_at), None);
        let mut run = glyphs(&[1, 7, 2, 1, 2]);
        layout.substitute(&d, &mut run, None);
        assert_eq!(ids(&run), [9, 7, 9]);
        // Without GDEF the mark blocks the ligature.
        let layout = Layout::load(&gsub, Some(0), None, None, None);
        let mut run = glyphs(&[1, 7, 2]);
        layout.substitute(&gsub, &mut run, None);
        assert_eq!(ids(&run), [1, 7, 2]);
    }

    #[test]
    fn single_positioning() {
        // SinglePos format 1: glyph 3 gets -50 advance.
        let single = words(&[1, 8, 4, (-50i16) as u16, 1, 1, 3]);
        let d = layout_table(b"kern", &[0], &[lookup(1, 0, single)]);
        let layout = Layout::load(&d, None, Some(0), None, None);
        let run = glyphs(&[2, 3]);
        let mut positions = vec![Position { x_advance: 500, ..Position::default() }; 2];
        layout.position(&d, &[], &run, &mut positions, None, false);
        assert_eq!((positions[0].x_advance, positions[1].x_advance), (500, 450));
    }

    /// A chained context subtable (format 3) covering glyph 1 whose 64
    /// lookup records all apply lookup 0 to it again.
    fn self_calling_chain() -> Vec<u8> {
        let mut chain = words(&[3, 0, 1, 12 + 4 * 64, 0, 64]);
        chain.extend(words(&[0; 2 * 64]));
        chain.extend(words(&[1, 1, 1]));
        chain
    }

    #[test]
    fn self_calling_context_lookups_are_bounded() {
        // Without a budget this is 64^7 nested applications per glyph.
        let d = layout_table(b"calt", &[0], &[lookup(6, 0, self_calling_chain())]);
        let layout = Layout::load(&d, Some(0), None, None, None);
        let mut run = glyphs(&[1, 2, 1]);
        layout.substitute(&d, &mut run, None);
        assert_eq!(ids(&run), [1, 2, 1]);

        let d = layout_table(b"kern", &[0], &[lookup(8, 0, self_calling_chain())]);
        let layout = Layout::load(&d, None, Some(0), None, None);
        let run = glyphs(&[1, 2, 1]);
        let mut positions = vec![Position { x_advance: 500, ..Position::default() }; 3];
        layout.position(&d, &[], &run, &mut positions, None, false);
        assert_eq!(positions[1].x_advance, 500);
    }

    #[test]
    fn repeated_scripts_and_features_are_collected_once() {
        // 4096 DFLT script records share one LangSys that lists feature 0
        // 4096 times, and that feature lists lookup 0 4096 times: expanded
        // naively, 6.9e10 lookup indices.
        const N: u16 = 4096;
        let script_list = 10;
        let script = 2 + 6 * N as usize;
        let mut t = words(&[1, 0, script_list, 0, 0]);
        t.extend(words(&[N]));
        for _ in 0..N {
            t.extend(b"DFLT");
            t.extend(words(&[script as u16]));
        }
        t.extend(words(&[4, 0])); // script: default LangSys right after
        t.extend(words(&[0, 0xFFFF, N]));
        t.extend(words(&[0; N as usize]));
        let feature_list = t.len();
        t[6..8].copy_from_slice(&(feature_list as u16).to_be_bytes());
        t.extend(words(&[1]));
        t.extend(b"liga");
        t.extend(words(&[8, 0, N]));
        t.extend(words(&[0; N as usize]));
        let lookup_list = t.len();
        t[8..10].copy_from_slice(&(lookup_list as u16).to_be_bytes());
        t.extend(words(&[1, 4]));
        t.extend(lookup(1, 0, words(&[1, 6, 8, 1, 1, 2])));
        let layout = Layout::load(&t, Some(0), None, None, None);
        assert_eq!(layout.gsub.active, [0]);
        let mut run = glyphs(&[2, 3]);
        layout.substitute(&t, &mut run, None);
        assert_eq!(ids(&run), [10, 3]);
    }

    #[test]
    fn subtables_are_capped_across_lookups() {
        // 64 lookups all pointing at one lookup with 65535 subtables.
        let mut t = words(&[1, 0, 10, 12, 14, 0, 0, 64]);
        t.extend(words(&[2 + 2 * 64; 64]));
        t.extend(words(&[1, 0, 0xFFFF]));
        t.extend(words(&[0; 0xFFFF]));
        let list = collect_lookups(&t, 0, &[b"liga"], 7).unwrap();
        assert_eq!(list.all.len(), 64);
        // The first lookup keeps all its subtables, the total stays bounded.
        assert_eq!(list.all[0].subtables.len(), 0xFFFF);
        assert!(list.all.iter().map(|l| l.subtables.len()).sum::<usize>() <= MAX_SUBTABLES);
    }

    fn multi_feature_layout_table(features: &[(&[u8; 4], &[u16])], lookups: &[Vec<u8>]) -> Vec<u8> {
        let mut t = words(&[1, 0, 10, 0, 0]);
        // ScriptList at 10: 1 script DFLT -> Script at +8 -> default LangSys at +4.
        t.extend(words(&[1]));
        t.extend(b"DFLT");
        t.extend(words(&[8, 4, 0, 0, 0xFFFF, features.len() as u16]));
        for i in 0..features.len() {
            t.extend(words(&[i as u16]));
        }
        let feature_list = t.len();
        t[6..8].copy_from_slice(&(feature_list as u16).to_be_bytes());
        t.extend(words(&[features.len() as u16]));
        let mut f_off = 2 + 6 * features.len();
        for (tag, active) in features {
            t.extend(*tag);
            t.extend(words(&[f_off as u16]));
            f_off += 4 + 2 * active.len();
        }
        for (_, active) in features {
            t.extend(words(&[0, active.len() as u16]));
            t.extend(words(active));
        }
        let lookup_list = t.len();
        t[8..10].copy_from_slice(&(lookup_list as u16).to_be_bytes());
        t.extend(words(&[lookups.len() as u16]));
        let mut l_off = 2 + 2 * lookups.len();
        for l in lookups {
            t.extend(words(&[l_off as u16]));
            l_off += l.len();
        }
        for l in lookups {
            t.extend(l);
        }
        t
    }

    #[test]
    fn feature_tag_enable_disable_and_alternates() {
        // Lookup 0 (liga): 1 + 2 -> 9
        let lig = words(&[1, 8, 1, 14, 1, 1, 1, 1, 4, 9, 2, 2]);
        // Lookup 1 (smcp): single subst format 2, glyph 3 -> 30
        let smcp = words(&[2, 8, 1, 30, 1, 1, 3]);
        // Lookup 2 (tnum): single subst format 2, glyph 4 -> 40
        let tnum = words(&[2, 8, 1, 40, 1, 1, 4]);
        // Lookup 3 (salt): alternate subst format 1, glyph 5 -> [51, 52, 53]
        let salt = words(&[1, 8, 1, 14, 1, 1, 5, 3, 51, 52, 53]);

        let d = multi_feature_layout_table(
            &[(b"liga", &[0]), (b"smcp", &[1]), (b"tnum", &[2]), (b"salt", &[3])],
            &[lookup(4, 0, lig), lookup(1, 0, smcp), lookup(1, 0, tnum), lookup(3, 0, salt)],
        );
        let layout = Layout::load(&d, Some(0), None, None, None);

        // Default: liga on, smcp/tnum/salt off.
        let mut run = glyphs(&[1, 2, 3, 4, 5]);
        layout.substitute_with_features(&d, &mut run, None, &[]);
        assert_eq!(ids(&run), [9, 3, 4, 5]);

        // Disable liga, enable smcp & tnum, select 2nd alternate for salt.
        let feats = [
            FeatureSetting { tag: *b"liga", value: 0 },
            FeatureSetting { tag: *b"smcp", value: 1 },
            FeatureSetting { tag: *b"tnum", value: 1 },
            FeatureSetting { tag: *b"salt", value: 2 },
        ];
        let mut run = glyphs(&[1, 2, 3, 4, 5]);
        layout.substitute_with_features(&d, &mut run, None, &feats);
        assert_eq!(ids(&run), [1, 2, 30, 40, 52]);

        // Out-of-range alternate index leaves glyph unchanged.
        let mut run = glyphs(&[5]);
        layout.substitute_with_features(&d, &mut run, None, &[FeatureSetting { tag: *b"salt", value: 9 }]);
        assert_eq!(ids(&run), [5]);
    }

    #[test]
    fn gpos_feature_disable_kern() {
        let single = words(&[1, 8, 4, (-50i16) as u16, 1, 1, 3]);
        let d = layout_table(b"kern", &[0], &[lookup(1, 0, single)]);
        let layout = Layout::load(&d, None, Some(0), None, None);
        let run = glyphs(&[2, 3]);

        let mut pos_on = vec![Position { x_advance: 500, ..Position::default() }; 2];
        layout.position_with_features(&d, &[], &run, &mut pos_on, None, false, &[]);
        assert_eq!(pos_on[1].x_advance, 450);

        let mut pos_off = vec![Position { x_advance: 500, ..Position::default() }; 2];
        layout.position_with_features(&d, &[], &run, &mut pos_off, None, false, &[FeatureSetting { tag: *b"kern", value: 0 }]);
        assert_eq!(pos_off[1].x_advance, 500);
    }

    #[test]
    fn gsub_lookup_type_8_reverse_chaining() {
        // ReverseChainSingleSubstFormat1: glyph 1 -> 10 when followed by glyph 2 or 10.
        // Running in reverse cascades [1, 1, 2] -> [1, 10, 2] -> [10, 10, 2].
        let rev = words(&[
            1,  // substFormat
            14, // coverageOffset -> [1, 1, 1]
            0,  // backtrackGlyphCount
            1,  // lookaheadGlyphCount
            20, // lookaheadCoverageOffsets[0] -> [1, 2, 2, 10]
            1,  // glyphCount
            10, // substituteGlyphIDs[0]
            1, 1, 1, // input coverage at +14
            1, 2, 2, 10, // lookahead coverage at +20
        ]);
        let d = layout_table(b"calt", &[0], &[lookup(8, 0, rev)]);
        let layout = Layout::load(&d, Some(0), None, None, None);
        let mut run = glyphs(&[1, 1, 2, 1, 3]);
        layout.substitute(&d, &mut run, None);
        assert_eq!(ids(&run), [10, 10, 2, 1, 3]);
    }

    #[test]
    fn gsub_feature_variations_rvrn() {
        // Lookup 0: glyph 1 -> 10 (default rvrn is empty; FeatureVariations substitutes lookup 0 when axis0 >= 0.5).
        let single = words(&[2, 8, 1, 10, 1, 1, 1]);
        let lk = lookup(1, 0, single);
        // Build GSUB v1.1 header (14 bytes): major=1, minor=1, scriptList, featureList, lookupList, featureVariations.
        let mut d = Vec::new();
        // ScriptList at 14: 1 script DFLT -> default langSys with feature 0.
        let script_off = 14u16;
        let script_list = words(&[1, u16::from_be_bytes(*b"DF"), u16::from_be_bytes(*b"LT"), 8, 4, 0, 0, 0xFFFF, 1, 0]);
        let feature_off = script_off + script_list.len() as u16;
        // FeatureList: 1 feature "rvrn" with 0 default lookups.
        let feature_list = words(&[1, u16::from_be_bytes(*b"rv"), u16::from_be_bytes(*b"rn"), 8, 0, 0]);
        let lookup_off = feature_off + feature_list.len() as u16;
        let mut lookup_list = words(&[1, 4]);
        lookup_list.extend(&lk);
        let fv_off = lookup_off as u32 + lookup_list.len() as u32;
        // FeatureVariations: major=1, minor=0, recordCount=1, condSetOff=16, featSubstOff=32.
        let mut fv = Vec::new();
        fv.extend(words(&[1, 0]));
        fv.extend(1u32.to_be_bytes());
        fv.extend(16u32.to_be_bytes());
        fv.extend(32u32.to_be_bytes());
        // ConditionSet at +16: count=1, condOff[0]=6 (6 bytes) + ConditionFormat1 (10 bytes) = 16 bytes -> +32.
        fv.extend(words(&[1]));
        fv.extend(6u32.to_be_bytes());
        fv.extend(words(&[1, 0, 0x2000, 0x4000])); // format=1, axis=0, min=0.5, max=1.0
        fv.extend(words(&[0])); // 2-byte pad to +32
        assert_eq!(fv.len(), 32);
        // FeatureTableSubstitution at +32: major=1, minor=0, count=1, rec=(featureIndex=0, altOff=12) (12 bytes)
        // Alternate FeatureTable at +12: featureParams=0, lookupCount=1, lookup[0]=0.
        fv.extend(words(&[1, 0, 1, 0]));
        fv.extend(12u32.to_be_bytes());
        fv.extend(words(&[0, 1, 0]));

        d.extend(words(&[1, 1, script_off, feature_off, lookup_off]));
        d.extend(fv_off.to_be_bytes());
        d.extend(&script_list);
        d.extend(&feature_list);
        d.extend(&lookup_list);
        d.extend(&fv);

        let layout = Layout::load(&d, Some(0), None, None, None);
        // At default coords (0.0), rvrn has no lookups -> glyph 1 stays 1.
        let mut run = glyphs(&[1]);
        layout.substitute_with_features_and_coords(&d, &[0.0], &mut run, None, &[]);
        assert_eq!(ids(&run), [1]);
        // At coords 0.75 (in [0.5, 1.0]), FeatureVariations activates lookup 0 -> glyph 1 becomes 10!
        let mut run = glyphs(&[1]);
        layout.substitute_with_features_and_coords(&d, &[0.75], &mut run, None, &[]);
        assert_eq!(ids(&run), [10]);
    }
}
