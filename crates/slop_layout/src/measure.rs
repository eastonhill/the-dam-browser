//! Memoised text measurement for one layout pass.
//!
//! Line breaking measures every word, sizes every line from its fonts'
//! vertical metrics, and intrinsic sizing (tables, flex, floats) does it all
//! again. The font library caches shaped runs, but each lookup still resolves
//! the font-family list, hashes the face key and the text with SipHash and
//! clones the run. Words repeat a lot in real text, so the answers are kept
//! here, keyed by face and size, with a fast hasher.

use slop_font::{FeatureSetting, TextBoxMetrics, VMetrics};
use slop_gfx::{FontKey, FontLibrary};
use slop_style::values::FastMap;
use slop_style::ComputedStyle;
use std::sync::Arc;

const MAX_CACHED_WORDS: usize = 8192;

struct FontSizeBucket {
    font: FontKey,
    size_bits: u32,
    face_ptr: usize,
    is_variable: bool,
    verified_epoch: u32,
    space_advance: f32,
    ascii_advances: [f32; 128],
    v_metrics: Option<VMetrics>,
    text_box_metrics: Option<TextBoxMetrics>,
    words: FastMap<Box<str>, f32>,
}

struct StyledFontSpec {
    style_ptr: usize,
    font: FontKey,
    use_plain: bool,
    emoji_mode: &'static str,
    sig: u64,
    features: Vec<FeatureSetting>,
    variations: Vec<([u8; 4], f32)>,
}

#[derive(Default)]
pub(crate) struct TextCache {
    /// Address of the `FontLibrary` this cache last served.
    fonts_ptr: usize,
    /// Monotonic layout pass counter, used to re-validate face pointers once per pass.
    epoch: u32,
    /// Total words stored across all buckets (bounded by `MAX_CACHED_WORDS`).
    total_words: usize,
    /// `font-family` list (by address) and boldness/italics to face. Cleared each pass
    /// so newly loaded `@font-face` rules always resolve fresh.
    keys: Vec<((usize, bool, bool), Arc<[String]>, FontKey)>,
    /// Per-(FontKey, size_bits) buckets; typically 1-6 entries per page.
    buckets: Vec<FontSizeBucket>,
    /// Index of most recently accessed bucket for O(1) hot-path hits.
    last_bucket: usize,
    /// Single-character advances (other than `' '`), by face, size and character.
    advances: FastMap<(FontKey, u32, char), f32>,
    /// Cached variable-font instances keyed by (FontKey, variation axes bits),
    /// avoiding repeated `Font::instance()` + `set_variations()` per word.
    var_instances: Vec<(FontKey, Vec<([u8; 4], u32)>, slop_font::Font)>,
    /// Per-pass cache of resolved `(style_ptr, font)` feature/variation specs so
    /// repeated words sharing a `ComputedStyle` skip `collect_font_features` /
    /// `collect_font_variations` allocations.
    styled_specs: Vec<StyledFontSpec>,
    /// Per-pass memoised widths for `measure_with_style` (variable fonts and/or
    /// OpenType feature settings like `tabular-nums`), keyed by a 64-bit
    /// `(font, size_bits, rtl, features, variations)` signature and `&str`.
    styled_words: FastMap<u64, FastMap<Box<str>, f32>>,
    styled_words_count: usize,
}

#[inline]
fn styled_measure_sig(
    font: FontKey,
    size_bits: u32,
    rtl: bool,
    features: &[FeatureSetting],
    variations: &[([u8; 4], f32)],
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x100_0000_01b3);
    };
    mix(&mut h, font.family as u64);
    mix(&mut h, ((font.bold as u64) << 1) | (font.italic as u64));
    mix(&mut h, size_bits as u64);
    mix(&mut h, rtl as u64);
    mix(&mut h, features.len() as u64);
    for f in features {
        mix(&mut h, u32::from_le_bytes(f.tag) as u64);
        mix(&mut h, f.value as u64);
    }
    mix(&mut h, variations.len() as u64);
    for &(tag, val) in variations {
        mix(&mut h, u32::from_le_bytes(tag) as u64);
        mix(&mut h, val.to_bits() as u64);
    }
    h
}

thread_local! {
    static TEXT_CACHE_POOL: std::cell::RefCell<Option<TextCache>> = const { std::cell::RefCell::new(None) };
}

impl TextCache {
    /// Borrow a reusable `TextCache` for a layout pass against `fonts`.
    pub(crate) fn take_for(fonts: &FontLibrary) -> Self {
        let mut cache = TEXT_CACHE_POOL.with(|c| c.borrow_mut().take()).unwrap_or_default();
        let ptr = fonts as *const FontLibrary as usize;
        cache.keys.clear();
        cache.var_instances.clear();
        cache.styled_specs.clear();
        cache.styled_words.clear();
        cache.styled_words_count = 0;
        if cache.fonts_ptr != ptr || cache.total_words > MAX_CACHED_WORDS {
            cache.fonts_ptr = ptr;
            cache.buckets.clear();
            cache.advances.clear();
            cache.total_words = 0;
            cache.last_bucket = 0;
        }
        cache.epoch = cache.epoch.wrapping_add(1);
        if cache.epoch == 0 {
            for b in &mut cache.buckets {
                b.verified_epoch = 0;
            }
            cache.epoch = 1;
        }
        cache
    }

    /// Return this cache to the thread-local pool for reuse by the next layout pass.
    pub(crate) fn release(mut self) {
        self.keys.clear();
        TEXT_CACHE_POOL.with(|c| *c.borrow_mut() = Some(self));
    }

    #[inline]
    pub(crate) fn key(&mut self, fonts: &mut FontLibrary, family: &Arc<[String]>, bold: bool, italic: bool) -> FontKey {
        let id = (Arc::as_ptr(family) as *const String as usize, bold, italic);
        for &(k, _, fk) in &self.keys {
            if k == id {
                return fk;
            }
        }
        let key = fonts.key(family, bold, italic);
        self.keys.push((id, family.clone(), key));
        key
    }

    #[inline]
    fn bucket_index(&mut self, fonts: &mut FontLibrary, font: FontKey, size: f32) -> usize {
        let size_bits = size.to_bits();
        if let Some(b) = self.buckets.get(self.last_bucket) {
            if b.font == font && b.size_bits == size_bits && b.verified_epoch == self.epoch {
                return self.last_bucket;
            }
        }
        if let Some(idx) = self.buckets.iter().position(|b| b.font == font && b.size_bits == size_bits) {
            if self.buckets[idx].verified_epoch != self.epoch {
                let tr = fonts.get(font);
                let face_ptr = tr.font() as *const slop_font::Font as usize;
                let is_variable = tr.font().is_variable();
                let space_adv = tr.advance(' ', size);
                let b = &mut self.buckets[idx];
                if b.face_ptr != face_ptr || b.space_advance != space_adv {
                    self.total_words = self.total_words.saturating_sub(b.words.len());
                    b.words.clear();
                    b.v_metrics = None;
                    b.text_box_metrics = None;
                    b.face_ptr = face_ptr;
                    b.is_variable = is_variable;
                    b.space_advance = space_adv;
                    b.ascii_advances = [-1.0; 128];
                    b.ascii_advances[b' ' as usize] = space_adv;
                    self.advances.clear();
                }
                b.verified_epoch = self.epoch;
            }
            self.last_bucket = idx;
            return idx;
        }
        let tr = fonts.get(font);
        let face_ptr = tr.font() as *const slop_font::Font as usize;
        let is_variable = tr.font().is_variable();
        let space_advance = tr.advance(' ', size);
        let mut ascii_advances = [-1.0f32; 128];
        ascii_advances[b' ' as usize] = space_advance;
        let idx = self.buckets.len();
        self.buckets.push(FontSizeBucket {
            font,
            size_bits,
            face_ptr,
            is_variable,
            verified_epoch: self.epoch,
            space_advance,
            ascii_advances,
            v_metrics: None,
            text_box_metrics: None,
            words: FastMap::default(),
        });
        self.last_bucket = idx;
        idx
    }

    /// The width `text` is drawn with (as [`slop_gfx::TextRenderer::measure`]).
    #[inline]
    pub(crate) fn measure(&mut self, fonts: &mut FontLibrary, font: FontKey, text: &str, size: f32) -> f32 {
        let idx = self.bucket_index(fonts, font, size);
        let words = &mut self.buckets[idx].words;
        if let Some(&w) = words.get(text) {
            return w;
        }
        let w = fonts.get(font).measure(text, size);
        if self.total_words < MAX_CACHED_WORDS {
            words.insert(text.into(), w);
            self.total_words += 1;
        }
        w
    }

    /// One character's advance (as [`slop_gfx::TextRenderer::advance`]).
    #[inline]
    pub(crate) fn advance(&mut self, fonts: &mut FontLibrary, font: FontKey, c: char, size: f32) -> f32 {
        let idx = self.bucket_index(fonts, font, size);
        let code = c as u32;
        if code < 128 {
            let slot = self.buckets[idx].ascii_advances[code as usize];
            if slot >= 0.0 {
                return slot;
            }
            let adv = fonts.get(font).advance(c, size);
            self.buckets[idx].ascii_advances[code as usize] = adv;
            return adv;
        }
        *self.advances.entry((font, size.to_bits(), c)).or_insert_with(|| fonts.get(font).advance(c, size))
    }

    #[inline]
    pub(crate) fn v_metrics(&mut self, fonts: &mut FontLibrary, font: FontKey, size: f32) -> VMetrics {
        let idx = self.bucket_index(fonts, font, size);
        if let Some(m) = self.buckets[idx].v_metrics {
            return m;
        }
        let m = fonts.get(font).font().v_metrics(size);
        self.buckets[idx].v_metrics = Some(m);
        m
    }

    #[inline]
    pub(crate) fn text_box_metrics(&mut self, fonts: &mut FontLibrary, font: FontKey, size: f32) -> TextBoxMetrics {
        let idx = self.bucket_index(fonts, font, size);
        if let Some(m) = self.buckets[idx].text_box_metrics {
            return m;
        }
        let m = fonts.get(font).font().text_box_metrics(size);
        self.buckets[idx].text_box_metrics = Some(m);
        m
    }

    /// Measure `text` honouring CSS Fonts 3/4 OpenType features (`font-feature-settings`,
    /// `font-variant-*`, `font-kerning`) and variable font axes (`font-variation-settings`,
    /// `font-optical-sizing`, `font-weight`, `font-stretch`, `font-style`).
    fn var_instance(&mut self, fonts: &mut FontLibrary, font: FontKey, variations: &[([u8; 4], f32)]) -> &slop_font::Font {
        let key: Vec<([u8; 4], u32)> = variations.iter().map(|&(t, v)| (t, v.to_bits())).collect();
        if let Some(pos) = self.var_instances.iter().position(|(fk, k, _)| *fk == font && *k == key) {
            return &self.var_instances[pos].2;
        }
        let inst = fonts.get(font).font().instance(variations);
        if self.var_instances.len() >= 64 {
            self.var_instances.clear();
        }
        self.var_instances.push((font, key, inst));
        &self.var_instances.last().unwrap().2
    }

    fn styled_spec_idx(&mut self, fonts: &mut FontLibrary, font: FontKey, style: &ComputedStyle) -> usize {
        let style_ptr = style as *const ComputedStyle as usize;
        if let Some(pos) = self.styled_specs.iter().position(|s| s.style_ptr == style_ptr && s.font == font) {
            return pos;
        }
        let has_extra = style.extra_computed.is_some() || style.resolved_font_alternates.is_some();
        let is_var = fonts.get(font).font().is_variable();
        let emoji_mode = match style.extra_computed_value("font-variant-emoji").unwrap_or("normal") {
            "text" => "text",
            "emoji" => "emoji",
            "unicode" => "unicode",
            _ => "normal",
        };
        let features = if has_extra { collect_font_features(style) } else { Vec::new() };
        let variations = if is_var {
            let font_ref = fonts.get(font).font();
            let mut vars = collect_font_variations(style);
            vars.retain(|(tag, _)| font_ref.has_axis(tag));
            if !vars.is_empty() && !font_ref.has_non_default_variations(&vars) {
                vars.clear();
            }
            vars
        } else {
            Vec::new()
        };
        let use_plain = features.is_empty() && variations.is_empty() && emoji_mode == "normal";
        let rtl = style.direction.is_rtl();
        let sig = if use_plain {
            0
        } else {
            styled_measure_sig(font, style.font_size.to_bits(), rtl, &features, &variations)
        };
        if self.styled_specs.len() >= 128 {
            self.styled_specs.clear();
        }
        self.styled_specs.push(StyledFontSpec { style_ptr, font, use_plain, emoji_mode, sig, features, variations });
        self.styled_specs.len() - 1
    }

    #[inline]
    pub(crate) fn is_plain_style(&mut self, fonts: &mut FontLibrary, font: FontKey, style: &ComputedStyle) -> bool {
        if style.extra_computed.is_none() && style.resolved_font_alternates.is_none() {
            let b = self.bucket_index(fonts, font, style.font_size);
            if !self.buckets[b].is_variable {
                return true;
            }
        }
        let idx = self.styled_spec_idx(fonts, font, style);
        self.styled_specs[idx].use_plain
    }

    #[inline]
    pub(crate) fn measure_with_style(&mut self, fonts: &mut FontLibrary, font: FontKey, text: &str, style: &ComputedStyle) -> f32 {
        if style.extra_computed.is_none() && style.resolved_font_alternates.is_none() {
            let b = self.bucket_index(fonts, font, style.font_size);
            if !self.buckets[b].is_variable {
                return self.measure(fonts, font, text, style.font_size);
            }
        }
        let idx = self.styled_spec_idx(fonts, font, style);
        let spec = &self.styled_specs[idx];
        if spec.use_plain {
            return self.measure(fonts, font, text, style.font_size);
        }
        let emoji_mode = spec.emoji_mode;
        let sig = spec.sig;
        let has_features = !spec.features.is_empty();
        let has_variations = !spec.variations.is_empty();
        let text_cow = apply_font_variant_emoji(text, emoji_mode);
        let text = text_cow.as_ref();
        if !has_features && !has_variations {
            return self.measure(fonts, font, text, style.font_size);
        }
        if let Some(bucket) = self.styled_words.get(&sig)
            && let Some(&w) = bucket.get(text)
        {
            return w;
        }
        let rtl = style.direction.is_rtl();
        let features = self.styled_specs[idx].features.clone();
        let shaped = if has_variations {
            let variations = self.styled_specs[idx].variations.clone();
            let inst = self.var_instance(fonts, font, &variations);
            inst.shape_with_features(text, style.font_size, rtl, &features)
        } else {
            fonts.get(font).font().shape_with_features(text, style.font_size, rtl, &features)
        };
        let w: f32 = shaped.iter().map(|g| g.x_advance).sum();
        if self.styled_words_count < MAX_CACHED_WORDS {
            self.styled_words.entry(sig).or_default().insert(text.into(), w);
            self.styled_words_count += 1;
        }
        w
    }

    /// Vertical metrics with `MVAR` variation deltas applied for variable fonts.
    #[inline]
    pub(crate) fn v_metrics_with_style(&mut self, fonts: &mut FontLibrary, font: FontKey, style: &ComputedStyle) -> VMetrics {
        let b = self.bucket_index(fonts, font, style.font_size);
        if !self.buckets[b].is_variable {
            return self.v_metrics(fonts, font, style.font_size);
        }
        let idx = self.styled_spec_idx(fonts, font, style);
        if !self.styled_specs[idx].variations.is_empty() {
            let variations = self.styled_specs[idx].variations.clone();
            return self.var_instance(fonts, font, &variations).v_metrics(style.font_size);
        }
        self.v_metrics(fonts, font, style.font_size)
    }

    /// Text-box metrics with `MVAR` variation deltas applied for variable fonts.
    #[inline]
    pub(crate) fn text_box_metrics_with_style(&mut self, fonts: &mut FontLibrary, font: FontKey, style: &ComputedStyle) -> TextBoxMetrics {
        let b = self.bucket_index(fonts, font, style.font_size);
        if !self.buckets[b].is_variable {
            return self.text_box_metrics(fonts, font, style.font_size);
        }
        let idx = self.styled_spec_idx(fonts, font, style);
        if !self.styled_specs[idx].variations.is_empty() {
            let variations = self.styled_specs[idx].variations.clone();
            return self.var_instance(fonts, font, &variations).text_box_metrics(style.font_size);
        }
        self.text_box_metrics(fonts, font, style.font_size)
    }
}

/// Apply CSS Fonts 4 §6.10 `font-variant-emoji` variation selector preference
/// (`text` -> U+FE0E, `emoji` -> U+FE0F, `unicode` -> Unicode default) to
/// emoji-capable codepoints not already followed by an explicit VS15/VS16.
pub(crate) fn apply_font_variant_emoji<'a>(text: &'a str, mode: &str) -> std::borrow::Cow<'a, str> {
    if mode == "normal" || text.is_ascii() {
        return std::borrow::Cow::Borrowed(text);
    }
    let is_emoji_default = |c: char| -> bool {
        matches!(
            c as u32,
            0x231A..=0x231B | 0x23E9..=0x23EC | 0x23F0 | 0x23F3
                | 0x25FD..=0x25FE | 0x2614..=0x2615 | 0x2648..=0x2653
                | 0x267F | 0x2693 | 0x26A1 | 0x26AA..=0x26AB | 0x26BD..=0x26BE
                | 0x26C4..=0x26C5 | 0x26CE | 0x26D4 | 0x26EA | 0x26F2..=0x26F3
                | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A..=0x270B | 0x2728
                | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797
                | 0x27B0 | 0x27BF | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55
                | 0x1F004 | 0x1F0CF | 0x1F18E | 0x1F191..=0x1F19A
                | 0x1F1E6..=0x1F1FF | 0x1F201 | 0x1F21A | 0x1F22F
                | 0x1F232..=0x1F236 | 0x1F238..=0x1F23A | 0x1F250..=0x1F251
                | 0x1F300..=0x1F320 | 0x1F32D..=0x1F335 | 0x1F337..=0x1F37C
                | 0x1F37E..=0x1F393 | 0x1F3A0..=0x1F3CA | 0x1F3CF..=0x1F3D3
                | 0x1F3E0..=0x1F3F0 | 0x1F3F4 | 0x1F3F8..=0x1F43E | 0x1F440
                | 0x1F442..=0x1F4FC | 0x1F4FF..=0x1F53D | 0x1F54B..=0x1F54E
                | 0x1F550..=0x1F567 | 0x1F57A | 0x1F595..=0x1F596 | 0x1F5A4
                | 0x1F5FB..=0x1F64F | 0x1F680..=0x1F6C5 | 0x1F6CC
                | 0x1F6D0..=0x1F6D2 | 0x1F6D5..=0x1F6D7 | 0x1F6DC..=0x1F6DF
                | 0x1F6EB..=0x1F6EC | 0x1F6F4..=0x1F6FC | 0x1F7E0..=0x1F7EB
                | 0x1F7F0 | 0x1F90C..=0x1F93A | 0x1F93C..=0x1F945
                | 0x1F947..=0x1F9FF | 0x1FA70..=0x1FAFF
        )
    };
    let is_text_default_emoji = |c: char| -> bool {
        matches!(
            c as u32,
            0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122 | 0x2139
                | 0x2194..=0x2199 | 0x21A9..=0x21AA | 0x2328 | 0x23CF
                | 0x23ED..=0x23EF | 0x23F1..=0x23F2 | 0x23F8..=0x23FA
                | 0x24C2 | 0x25AA..=0x25AB | 0x25B6 | 0x25C0
                | 0x25FB..=0x25FC | 0x2600..=0x2604 | 0x260E | 0x2611
                | 0x2618 | 0x261D | 0x2620 | 0x2622..=0x2623 | 0x2626
                | 0x262A | 0x262E..=0x262F | 0x2638..=0x263A | 0x2640
                | 0x2642 | 0x265F..=0x2660 | 0x2663 | 0x2665..=0x2666
                | 0x2668 | 0x267B | 0x267E | 0x2692 | 0x2694..=0x2697
                | 0x2699 | 0x269B..=0x269C | 0x26A0 | 0x26A7 | 0x26B0..=0x26B1
                | 0x26C8 | 0x26CF | 0x26D1 | 0x26D3 | 0x26E9 | 0x26F0..=0x26F1
                | 0x26F4 | 0x26F7..=0x26F9 | 0x2702 | 0x2708..=0x2709
                | 0x270C..=0x270D | 0x270F | 0x2712 | 0x2714 | 0x2716
                | 0x271D | 0x2721 | 0x2733..=0x2734 | 0x2744 | 0x2747
                | 0x2763..=0x2764 | 0x27A1 | 0x2934..=0x2935 | 0x2B05..=0x2B07
                | 0x3030 | 0x303D | 0x3297 | 0x3299
        )
    };
    let mut chars = text.chars().peekable();
    let mut out: Option<String> = None;
    let mut byte_pos = 0usize;
    while let Some(c) = chars.next() {
        let next_is_vs = matches!(chars.peek(), Some('\u{FE0E}' | '\u{FE0F}'));
        let vs = if next_is_vs {
            None
        } else {
            let emoji_def = is_emoji_default(c);
            let text_def = !emoji_def && is_text_default_emoji(c);
            if emoji_def || text_def {
                match mode {
                    "text" => Some('\u{FE0E}'),
                    "emoji" => Some('\u{FE0F}'),
                    "unicode" => Some(if emoji_def { '\u{FE0F}' } else { '\u{FE0E}' }),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(sel) = vs {
            let buf = out.get_or_insert_with(|| {
                let mut s = String::with_capacity(text.len() + 8);
                s.push_str(&text[..byte_pos]);
                s
            });
            buf.push(c);
            buf.push(sel);
        } else if let Some(buf) = out.as_mut() {
            buf.push(c);
        }
        byte_pos += c.len_utf8();
    }
    match out {
        Some(s) => std::borrow::Cow::Owned(s),
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// Convert CSS Fonts 3/4 feature properties on `style` into OpenType
/// [`FeatureSetting`] overrides in CSS Fonts 4 §7.2 precedence order
/// (`font-feature-settings` last, overriding higher-level `font-variant-*` and `font-kerning`).
pub(crate) fn collect_font_features(style: &ComputedStyle) -> Vec<FeatureSetting> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<FeatureSetting>, tag: &[u8; 4], value: u32| {
        out.push(FeatureSetting { tag: *tag, value });
    };
    if let Some(kern) = style.extra_computed_value("font-kerning") {
        match kern {
            "none" => push(&mut out, b"kern", 0),
            "normal" => push(&mut out, b"kern", 1),
            _ => {}
        }
    }
    if let Some(lig) = style.extra_computed_value("font-variant-ligatures") {
        if lig == "none" {
            for t in [b"liga", b"clig", b"dlig", b"hlig", b"calt"] {
                push(&mut out, t, 0);
            }
        } else if lig != "normal" {
            for w in lig.split_ascii_whitespace() {
                match w {
                    "common-ligatures" => { push(&mut out, b"liga", 1); push(&mut out, b"clig", 1); }
                    "no-common-ligatures" => { push(&mut out, b"liga", 0); push(&mut out, b"clig", 0); }
                    "discretionary-ligatures" => push(&mut out, b"dlig", 1),
                    "no-discretionary-ligatures" => push(&mut out, b"dlig", 0),
                    "historical-ligatures" => push(&mut out, b"hlig", 1),
                    "no-historical-ligatures" => push(&mut out, b"hlig", 0),
                    "contextual" => push(&mut out, b"calt", 1),
                    "no-contextual" => push(&mut out, b"calt", 0),
                    _ => {}
                }
            }
        }
    }
    if let Some(pos) = style.extra_computed_value("font-variant-position") {
        match pos {
            "sub" => push(&mut out, b"subs", 1),
            "super" => push(&mut out, b"sups", 1),
            _ => {}
        }
    }
    if let Some(caps) = style.extra_computed_value("font-variant-caps") {
        match caps {
            "small-caps" => push(&mut out, b"smcp", 1),
            "all-small-caps" => { push(&mut out, b"c2sc", 1); push(&mut out, b"smcp", 1); }
            "petite-caps" => push(&mut out, b"pcap", 1),
            "all-petite-caps" => { push(&mut out, b"c2pc", 1); push(&mut out, b"pcap", 1); }
            "unicase" => push(&mut out, b"unic", 1),
            "titling-caps" => push(&mut out, b"titl", 1),
            _ => {}
        }
    }
    if let Some(num) = style.extra_computed_value("font-variant-numeric") {
        if num != "normal" {
            for w in num.split_ascii_whitespace() {
                match w {
                    "lining-nums" => push(&mut out, b"lnum", 1),
                    "oldstyle-nums" => push(&mut out, b"onum", 1),
                    "proportional-nums" => push(&mut out, b"pnum", 1),
                    "tabular-nums" => push(&mut out, b"tnum", 1),
                    "diagonal-fractions" => push(&mut out, b"frac", 1),
                    "stacked-fractions" => push(&mut out, b"afrc", 1),
                    "ordinal" => push(&mut out, b"ordn", 1),
                    "slashed-zero" => push(&mut out, b"zero", 1),
                    _ => {}
                }
            }
        }
    }
    if let Some(ea) = style.extra_computed_value("font-variant-east-asian") {
        if ea != "normal" {
            for w in ea.split_ascii_whitespace() {
                match w {
                    "jis78" => push(&mut out, b"jp78", 1),
                    "jis83" => push(&mut out, b"jp83", 1),
                    "jis90" => push(&mut out, b"jp90", 1),
                    "jis04" => push(&mut out, b"jp04", 1),
                    "simplified" => push(&mut out, b"smpl", 1),
                    "traditional" => push(&mut out, b"trad", 1),
                    "full-width" => push(&mut out, b"fwid", 1),
                    "proportional-width" => push(&mut out, b"pwid", 1),
                    "ruby" => push(&mut out, b"ruby", 1),
                    _ => {}
                }
            }
        }
    }
    if let Some(alt) = style.extra_computed_value("font-variant-alternates") {
        if alt.split_ascii_whitespace().any(|w| w == "historical-forms") {
            push(&mut out, b"hist", 1);
        }
    }
    if let Some(resolved) = &style.resolved_font_alternates {
        for &(tag, value) in resolved.iter() {
            out.push(FeatureSetting { tag, value });
        }
    }
    if let Some(ffs) = style.extra_computed_value("font-feature-settings") {
        if ffs != "normal" {
            for entry in ffs.split(',') {
                let entry = entry.trim();
                let mut it = entry.split_ascii_whitespace();
                let Some(raw_tag) = it.next() else { continue };
                let tag_str = raw_tag.trim_matches(|c| c == '"' || c == '\'');
                let bytes = tag_str.as_bytes();
                if bytes.len() != 4 {
                    continue;
                }
                let tag: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
                let val = match it.next() {
                    None | Some("on") => 1,
                    Some("off") => 0,
                    Some(n) => n.parse::<u32>().unwrap_or(1),
                };
                out.push(FeatureSetting { tag, value: val });
            }
        }
    }
    out
}

/// Convert CSS Fonts 4 variation properties (`font-weight`, `font-stretch`,
/// `font-style`, `font-optical-sizing`, `font-variation-settings`) into
/// OpenType variation axis settings in CSS Fonts 4 §11 precedence order.
pub(crate) fn collect_font_variations(style: &ComputedStyle) -> Vec<([u8; 4], f32)> {
    let mut out = Vec::new();
    let w = style
        .extra_computed_value("font-weight")
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(style.font_weight as f32);
    if (w - 400.0).abs() > 1e-3 {
        out.push((*b"wght", w));
    }
    if let Some(st) = style.extra_computed_value("font-stretch") {
        if let Some(pct) = st.strip_suffix('%').and_then(|n| n.parse::<f32>().ok()) {
            if (pct - 100.0).abs() > 1e-3 {
                out.push((*b"wdth", pct));
            }
        }
    }
    let fstyle = style.extra_computed_value("font-style").unwrap_or(if style.italic { "italic" } else { "normal" });
    if fstyle == "italic" {
        out.push((*b"ital", 1.0));
    } else if let Some(rest) = fstyle.strip_prefix("oblique ") {
        if let Some(deg) = rest.strip_suffix("deg").and_then(|n| n.parse::<f32>().ok()) {
            if deg != 0.0 {
                out.push((*b"slnt", -deg));
            }
        }
    } else if fstyle == "oblique" {
        out.push((*b"slnt", -14.0));
    }
    let opsz_auto = style.extra_computed_value("font-optical-sizing").unwrap_or("auto") != "none";
    if opsz_auto && style.font_size > 0.0 {
        out.push((*b"opsz", style.font_size));
    }
    if let Some(fvs) = style.extra_computed_value("font-variation-settings") {
        if fvs != "normal" {
            for entry in fvs.split(',') {
                let entry = entry.trim();
                let mut it = entry.split_ascii_whitespace();
                let (Some(raw_tag), Some(raw_val)) = (it.next(), it.next()) else { continue };
                let tag_str = raw_tag.trim_matches(|c| c == '"' || c == '\'');
                let bytes = tag_str.as_bytes();
                if bytes.len() != 4 {
                    continue;
                }
                if let Ok(val) = raw_val.parse::<f32>() {
                    if val.is_finite() {
                        out.push(([bytes[0], bytes[1], bytes[2], bytes[3]], val));
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_answers_match_the_font_library() {
        let mut fonts = FontLibrary::new();
        let mut cache = TextCache::default();
        let family: Arc<[String]> = Arc::from(vec!["sans-serif".to_string()]);
        let same_names: Arc<[String]> = Arc::from(vec!["sans-serif".to_string()]);
        let key = cache.key(&mut fonts, &family, false, false);
        assert_eq!(key, fonts.key(&family, false, false));
        assert_eq!(cache.key(&mut fonts, &family, false, false), key);
        assert_eq!(cache.key(&mut fonts, &same_names, false, false), key);
        assert_eq!(cache.key(&mut fonts, &family, true, false), fonts.key(&family, true, false));
        for size in [12.0, 16.0, 16.5] {
            for word in ["hello", "Wave", "office", "", "hello"] {
                let direct = fonts.get(key).measure(word, size);
                assert_eq!(cache.measure(&mut fonts, key, word, size), direct);
                assert_eq!(cache.measure(&mut fonts, key, word, size), direct);
            }
            assert_eq!(cache.advance(&mut fonts, key, ' ', size), fonts.get(key).advance(' ', size));
            let m = cache.v_metrics(&mut fonts, key, size);
            let direct = fonts.get(key).font().v_metrics(size);
            assert_eq!((m.ascent, m.descent), (direct.ascent, direct.descent));
        }
        // Widths are kept per size: a word at another size is measured again.
        let small = cache.measure(&mut fonts, key, "hello", 8.0);
        assert!(small < cache.measure(&mut fonts, key, "hello", 32.0));
    }
}
