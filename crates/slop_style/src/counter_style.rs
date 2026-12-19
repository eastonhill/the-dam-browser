//! CSS Counter Styles Level 3 (`@counter-style`, `symbols()`, and predefined
//! counter styles).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use slop_css::parser::{ComponentValue as CV, Declaration};
use slop_css::tokenizer::Token;

use crate::values;

/// Built-in counter style names that are matched ASCII case-insensitively
/// (CSS Counter Styles 3 §3.1, §6, §7).
pub fn is_predefined_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "decimal"
            | "decimal-leading-zero"
            | "arabic-indic"
            | "armenian"
            | "upper-armenian"
            | "lower-armenian"
            | "bengali"
            | "cambodian"
            | "khmer"
            | "cjk-decimal"
            | "devanagari"
            | "georgian"
            | "gujarati"
            | "gurmukhi"
            | "hebrew"
            | "kannada"
            | "lao"
            | "malayalam"
            | "mongolian"
            | "myanmar"
            | "oriya"
            | "persian"
            | "lower-roman"
            | "upper-roman"
            | "tamil"
            | "telugu"
            | "thai"
            | "tibetan"
            | "lower-alpha"
            | "lower-latin"
            | "upper-alpha"
            | "upper-latin"
            | "lower-greek"
            | "hiragana"
            | "hiragana-iroha"
            | "katakana"
            | "katakana-iroha"
            | "cjk-earthly-branch"
            | "cjk-heavenly-stem"
            | "disc"
            | "circle"
            | "square"
            | "disclosure-open"
            | "disclosure-closed"
            | "japanese-informal"
            | "japanese-formal"
            | "korean-hangul-formal"
            | "korean-hanja-informal"
            | "korean-hanja-formal"
            | "simp-chinese-informal"
            | "simp-chinese-formal"
            | "trad-chinese-informal"
            | "trad-chinese-formal"
            | "cjk-ideographic"
            | "ethiopic-numeric"
    )
}

/// Built-in names that `@counter-style` is forbidden from overriding (§3.1).
pub fn is_non_overridable(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "decimal" | "disc" | "square" | "circle" | "disclosure-open" | "disclosure-closed"
    )
}

/// Whether `name` is a valid `<counter-style-name>` (a `<custom-ident>` that is
/// not ASCII case-insensitively `none`, CSS-wide keywords, or `default`).
pub fn is_valid_counter_style_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "none" | "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
        )
}

/// Whether `name` is valid as the prelude of an `@counter-style` rule (or
/// `CSSCounterStyleRule.name` setter).
pub fn is_valid_rule_name(name: &str) -> bool {
    is_valid_counter_style_name(name) && !is_non_overridable(name)
}

/// Normalize a `<counter-style-name>`: ASCII-lowercase if it matches a
/// predefined counter style name, otherwise preserve exact case.
pub fn canonical_name(name: &str) -> String {
    if is_predefined_name(name) {
        name.to_ascii_lowercase()
    } else {
        name.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CjkKind {
    JapaneseInformal,
    JapaneseFormal,
    KoreanHangulFormal,
    KoreanHanjaInformal,
    KoreanHanjaFormal,
    SimpChineseInformal,
    SimpChineseFormal,
    TradChineseInformal,
    TradChineseFormal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CounterSystem {
    Cyclic,
    Fixed(i32),
    Symbolic,
    Alphabetic,
    Numeric,
    Additive,
    Extends(String),
    CjkLonghand(CjkKind),
    EthiopicNumeric,
    DisclosureClosed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CounterRange {
    Auto,
    Ranges(Vec<(Option<i32>, Option<i32>)>),
}

impl CounterRange {
    fn contains(&self, value: i32, system: &CounterSystem) -> bool {
        match self {
            CounterRange::Auto => match system {
                CounterSystem::Alphabetic | CounterSystem::Symbolic => value >= 1,
                CounterSystem::Additive => value >= 0,
                CounterSystem::EthiopicNumeric => value >= 1,
                _ => true,
            },
            CounterRange::Ranges(ranges) => ranges.iter().any(|&(lo, hi)| {
                lo.is_none_or(|l| value >= l) && hi.is_none_or(|h| value <= h)
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterStyle {
    pub system: CounterSystem,
    pub negative: Option<(String, String)>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub range: Option<CounterRange>,
    pub pad: Option<(usize, String)>,
    pub fallback: Option<String>,
    pub symbols: Vec<String>,
    pub additive_symbols: Vec<(i32, String)>,
    pub speak_as: Option<String>,
}

impl CounterStyle {
    fn simple(system: CounterSystem, symbols: &[&str], suffix: &str) -> Self {
        Self {
            system,
            negative: None,
            prefix: None,
            suffix: Some(suffix.to_string()),
            range: None,
            pad: None,
            fallback: None,
            symbols: symbols.iter().map(|s| (*s).to_string()).collect(),
            additive_symbols: Vec::new(),
            speak_as: None,
        }
    }

    fn numeric_from_base(zero: char, suffix: &str) -> Self {
        let base = zero as u32;
        let symbols = (0..10).map(|d| char::from_u32(base + d).unwrap().to_string()).collect();
        Self {
            system: CounterSystem::Numeric,
            negative: None,
            prefix: None,
            suffix: Some(suffix.to_string()),
            range: None,
            pad: None,
            fallback: None,
            symbols,
            additive_symbols: Vec::new(),
            speak_as: None,
        }
    }

    fn additive(pairs: &[(i32, &str)], range: (i32, i32), suffix: &str) -> Self {
        Self {
            system: CounterSystem::Additive,
            negative: None,
            prefix: None,
            suffix: Some(suffix.to_string()),
            range: Some(CounterRange::Ranges(vec![(Some(range.0), Some(range.1))])),
            pad: None,
            fallback: None,
            symbols: Vec::new(),
            additive_symbols: pairs.iter().map(|&(w, s)| (w, s.to_string())).collect(),
            speak_as: None,
        }
    }

    fn cjk(kind: CjkKind, negative: &str, suffix: &str, fallback: &str) -> Self {
        Self {
            system: CounterSystem::CjkLonghand(kind),
            negative: Some((negative.to_string(), String::new())),
            prefix: None,
            suffix: Some(suffix.to_string()),
            // Full extended range (±(10^16 - 1), which encompasses all i32 values).
            range: Some(CounterRange::Auto),
            pad: None,
            fallback: Some(fallback.to_string()),
            symbols: Vec::new(),
            additive_symbols: Vec::new(),
            speak_as: None,
        }
    }

    /// Format a counter representation (without prefix/suffix) for an anonymous
    /// `symbols()` counter style (which cannot reference custom names except
    /// fallback `decimal`).
    pub fn format_standalone(&self, value: i32, rtl: bool) -> String {
        let reg = CounterStyleRegistry::default();
        let mut visited = HashSet::new();
        reg.format_resolved(self, value, rtl, &mut visited)
    }

    /// Format a full list marker (`prefix + representation + suffix`) for an
    /// anonymous `symbols()` counter style.
    pub fn format_marker_standalone(&self, value: i32, rtl: bool) -> String {
        let reg = CounterStyleRegistry::default();
        let mut visited = HashSet::new();
        let rep = reg.format_resolved(self, value, rtl, &mut visited);
        let prefix = self.prefix.as_deref().unwrap_or("");
        let suffix = self.suffix.as_deref().unwrap_or(" ");
        format!("{prefix}{rep}{suffix}")
    }

    /// Serialize an anonymous `symbols()` function for `getComputedStyle`.
    pub fn to_symbols_css(&self) -> String {
        let mut out = String::from("symbols(");
        match self.system {
            CounterSystem::Symbolic => {}
            CounterSystem::Cyclic => out.push_str("cyclic "),
            CounterSystem::Numeric => out.push_str("numeric "),
            CounterSystem::Alphabetic => out.push_str("alphabetic "),
            CounterSystem::Fixed(_) => out.push_str("fixed "),
            _ => {}
        }
        for (i, sym) in self.symbols.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(&quote_str(sym));
        }
        out.push(')');
        out
    }
}

/// All `@counter-style` definitions in scope for a document or shadow tree,
/// layered over the W3C predefined counter styles.
#[derive(Debug, Clone, Default)]
pub struct CounterStyleRegistry {
    custom: HashMap<String, CounterStyle>,
    parent: Option<Arc<CounterStyleRegistry>>,
}

impl CounterStyleRegistry {
    pub fn with_parent(parent: Arc<CounterStyleRegistry>) -> Self {
        Self { custom: HashMap::new(), parent: Some(parent) }
    }

    pub fn insert_rule(&mut self, name: &str, declarations: &[Declaration]) {
        if !is_valid_rule_name(name) {
            return;
        }
        if let Some(style) = parse_counter_style_declarations(declarations) {
            self.custom.insert(canonical_name(name), style);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.custom.is_empty() && self.parent.as_ref().is_none_or(|p| p.is_empty())
    }

    /// True if a custom `@counter-style` rule with this name is defined in this
    /// registry or an enclosing scope.
    pub fn has_custom(&self, name: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        let canon = canonical_name(name);
        self.custom.contains_key(&canon) || self.parent.as_deref().is_some_and(|p| p.has_custom(name))
    }

    fn lookup_raw_with_scope<'a>(&'a self, canonical: &str) -> Option<(CounterStyle, &'a CounterStyleRegistry)> {
        if let Some(cs) = self.custom.get(canonical) {
            return Some((cs.clone(), self));
        }
        if let Some(parent) = &self.parent {
            if let Some(found) = parent.lookup_raw_with_scope(canonical) {
                return Some(found);
            }
        }
        predefined(canonical).map(|cs| (cs, self))
    }

    /// Resolve a counter style by name, expanding any `system: extends <name>`
    /// chain (with cycle detection treating only participating rules as
    /// extending `decimal` per CSS Counter Styles 3 §3.1.7). Returns the
    /// resolved style paired with the defining scope registry for fallback lookup.
    fn resolve_with_scope<'a>(&'a self, name: &str) -> (CounterStyle, &'a CounterStyleRegistry) {
        let canon = canonical_name(name);
        let mut stack = Vec::new();
        self.resolve_inner(&canon, &mut stack)
            .map(|(cs, scope, _)| (cs, scope))
            .unwrap_or_else(|| (predefined("decimal").unwrap(), self))
    }

    fn resolve_inner<'a>(&'a self, canon: &str, stack: &mut Vec<String>) -> Option<(CounterStyle, &'a CounterStyleRegistry, Option<usize>)> {
        if let Some(cycle_start) = stack.iter().position(|s| s == canon) {
            return Some((predefined("decimal").unwrap(), self, Some(cycle_start)));
        }
        let (raw, def_scope) = self.lookup_raw_with_scope(canon)?;
        let my_idx = stack.len();
        stack.push(canon.to_string());
        let (res_style, res_scope, out_cycle) = match &raw.system {
            CounterSystem::Extends(base_name) => {
                let base_canon = canonical_name(base_name);
                let (resolved_base, cycle) = match def_scope.resolve_inner(&base_canon, stack) {
                    Some((base, _, cycle)) => (base, cycle),
                    None => (predefined("decimal").unwrap(), None),
                };
                let (base, prop_cycle) = match cycle {
                    Some(start) if my_idx >= start => {
                        // This rule participates in an `extends` cycle: treat it as
                        // extending `decimal` directly (CSS Counter Styles 3 §3.1.7).
                        let next_cycle = if my_idx > start { Some(start) } else { None };
                        (predefined("decimal").unwrap(), next_cycle)
                    }
                    other => (resolved_base, other),
                };
                (
                    CounterStyle {
                        system: base.system,
                        negative: raw.negative.or(base.negative),
                        prefix: raw.prefix.or(base.prefix),
                        suffix: raw.suffix.or(base.suffix),
                        range: raw.range.or(base.range),
                        pad: raw.pad.or(base.pad),
                        fallback: raw.fallback.or(base.fallback),
                        symbols: base.symbols,
                        additive_symbols: base.additive_symbols,
                        speak_as: raw.speak_as.or(base.speak_as),
                    },
                    def_scope,
                    prop_cycle,
                )
            }
            _ => (raw, def_scope, None),
        };
        stack.pop();
        Some((res_style, res_scope, out_cycle))
    }

    /// Format a counter value (`counter(name, style)` — no prefix/suffix).
    pub fn format_counter(&self, value: i32, name: &str, rtl: bool) -> String {
        if name.eq_ignore_ascii_case("none") {
            return String::new();
        }
        let canon = canonical_name(name);
        let (style, scope) = self.resolve_with_scope(&canon);
        let mut visited = HashSet::new();
        visited.insert(canon);
        scope.format_resolved(&style, value, rtl, &mut visited)
    }

    /// Format a list item marker (`prefix + representation + suffix`).
    pub fn format_marker(&self, value: i32, name: &str, rtl: bool) -> Option<String> {
        if name.eq_ignore_ascii_case("none") {
            return None;
        }
        let canon = canonical_name(name);
        let (style, scope) = self.resolve_with_scope(&canon);
        let mut visited = HashSet::new();
        visited.insert(canon);
        let rep = scope.format_resolved(&style, value, rtl, &mut visited);
        let prefix = style.prefix.as_deref().unwrap_or("");
        let suffix = style.suffix.as_deref().unwrap_or(". ");
        Some(format!("{prefix}{rep}{suffix}"))
    }

    fn format_resolved(&self, style: &CounterStyle, value: i32, rtl: bool, visited: &mut HashSet<String>) -> String {
        let range = style.range.as_ref().unwrap_or(&CounterRange::Auto);
        if range.contains(value, &style.system) {
            if let Some(rep) = generate_representation(style, value, rtl) {
                return rep;
            }
        }
        // Fallback chain with cycle detection (CSS Counter Styles 3 §3.7).
        let fb_name = style.fallback.as_deref().unwrap_or("decimal");
        let fb_canon = canonical_name(fb_name);
        if !visited.insert(fb_canon.clone()) {
            let dec = predefined("decimal").unwrap();
            return generate_representation(&dec, value, rtl).unwrap_or_else(|| value.to_string());
        }
        let (fb_style, fb_scope) = self.resolve_with_scope(&fb_canon);
        fb_scope.format_resolved(&fb_style, value, rtl, visited)
    }
}

/// CSS Counter Styles 3 §2: generate a counter representation (including `pad`
/// and `negative`, excluding `prefix` and `suffix`). Returns `None` when the
/// counter style cannot represent `value` and must fall back.
fn generate_representation(style: &CounterStyle, value: i32, rtl: bool) -> Option<String> {
    let uses_negative = matches!(
        style.system,
        CounterSystem::Symbolic
            | CounterSystem::Alphabetic
            | CounterSystem::Numeric
            | CounterSystem::Additive
            | CounterSystem::CjkLonghand(_)
    );
    let is_neg = value < 0 && uses_negative;
    let abs_val: u64 = if is_neg { (value as i64).unsigned_abs() } else { value as u64 };

    let initial = match &style.system {
        CounterSystem::DisclosureClosed => {
            if rtl { "\u{25C2}".to_string() } else { "\u{25B8}".to_string() }
        }
        CounterSystem::Cyclic => {
            let n = style.symbols.len();
            if n == 0 {
                return None;
            }
            let idx = (value as i64 - 1).rem_euclid(n as i64) as usize;
            style.symbols[idx].clone()
        }
        CounterSystem::Fixed(first) => {
            let offset = (value as i64) - (*first as i64);
            if offset < 0 || offset as usize >= style.symbols.len() {
                return None;
            }
            style.symbols[offset as usize].clone()
        }
        CounterSystem::Symbolic => {
            let n = style.symbols.len() as u64;
            if n == 0 || value == 0 {
                return None;
            }
            let v = abs_val;
            let idx = ((v - 1) % n) as usize;
            let count = ((v - 1) / n + 1) as usize;
            // Guard against pathological allocations for huge values.
            if count > 4096 {
                return None;
            }
            style.symbols[idx].repeat(count)
        }
        CounterSystem::Alphabetic => {
            let n = style.symbols.len() as u64;
            if n < 2 || value == 0 {
                return None;
            }
            let mut v = abs_val;
            let mut parts: Vec<&str> = Vec::new();
            while v > 0 {
                v -= 1;
                parts.push(&style.symbols[(v % n) as usize]);
                v /= n;
            }
            parts.into_iter().rev().collect::<String>()
        }
        CounterSystem::Numeric => {
            let n = style.symbols.len() as u64;
            if n < 2 {
                return None;
            }
            if abs_val == 0 {
                style.symbols[0].clone()
            } else {
                let mut v = abs_val;
                let mut parts: Vec<&str> = Vec::new();
                while v > 0 {
                    parts.push(&style.symbols[(v % n) as usize]);
                    v /= n;
                }
                parts.into_iter().rev().collect::<String>()
            }
        }
        CounterSystem::Additive => {
            if style.additive_symbols.is_empty() {
                return None;
            }
            if abs_val == 0 {
                style
                    .additive_symbols
                    .iter()
                    .find(|(w, _)| *w == 0)
                    .map(|(_, s)| s.clone())?
            } else {
                let mut rem = abs_val;
                let mut out = String::new();
                for (weight, sym) in &style.additive_symbols {
                    let w = *weight as u64;
                    if w == 0 || w > rem {
                        continue;
                    }
                    let reps = rem / w;
                    if reps > 4096 {
                        return None;
                    }
                    for _ in 0..reps {
                        out.push_str(sym);
                    }
                    rem %= w;
                    if rem == 0 {
                        break;
                    }
                }
                if rem != 0 {
                    return None;
                }
                out
            }
        }
        CounterSystem::CjkLonghand(kind) => format_cjk_longhand(*kind, abs_val)?,
        CounterSystem::EthiopicNumeric => {
            if value < 1 {
                return None;
            }
            format_ethiopic_numeric(value as u64)
        }
        CounterSystem::Extends(_) => return None,
    };

    // Apply `pad` and `negative` per CSS Counter Styles 3 §2 ("Generate a
    // counter representation").
    let (neg_pre, neg_suf) = match &style.negative {
        Some((p, s)) => (p.as_str(), s.as_str()),
        None => ("-", ""),
    };
    let mut padded = initial;
    if let Some((min_len, pad_sym)) = &style.pad {
        let neg_len = if is_neg { grapheme_len(neg_pre) + grapheme_len(neg_suf) } else { 0 };
        let cur_len = grapheme_len(&padded) + neg_len;
        if *min_len > cur_len {
            let diff = (*min_len - cur_len).min(1024);
            let mut s = String::with_capacity(pad_sym.len() * diff + padded.len());
            for _ in 0..diff {
                s.push_str(pad_sym);
            }
            s.push_str(&padded);
            padded = s;
        }
    }
    if is_neg {
        Some(format!("{neg_pre}{padded}{neg_suf}"))
    } else {
        Some(padded)
    }
}

/// CSS Counter Styles 3 §7.1: Longhand East Asian Counter Styles.
fn format_cjk_longhand(kind: CjkKind, val: u64) -> Option<String> {
    if val > 9_999_999_999_999_999 {
        return None;
    }
    let (digits, markers, group_markers, informal_jp_kr, is_chinese, is_korean) = match kind {
        CjkKind::JapaneseInformal => (
            ["〇", "一", "二", "三", "四", "五", "六", "七", "八", "九"],
            ["", "十", "百", "千"],
            ["", "万", "億", "兆"],
            true,
            false,
            false,
        ),
        CjkKind::JapaneseFormal => (
            ["零", "壱", "弐", "参", "四", "伍", "六", "七", "八", "九"],
            ["", "拾", "百", "阡"],
            ["", "萬", "億", "兆"],
            false,
            false,
            false,
        ),
        CjkKind::KoreanHangulFormal => (
            ["영", "일", "이", "삼", "사", "오", "육", "칠", "팔", "구"],
            ["", "십", "백", "천"],
            ["", "만 ", "억 ", "조 "],
            false,
            false,
            true,
        ),
        CjkKind::KoreanHanjaInformal => (
            ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"],
            ["", "十", "百", "千"],
            ["", "萬 ", "億 ", "兆 "],
            true,
            false,
            true,
        ),
        CjkKind::KoreanHanjaFormal => (
            ["零", "壹", "貳", "參", "四", "五", "六", "七", "八", "九"],
            ["", "拾", "百", "仟"],
            ["", "萬 ", "億 ", "兆 "],
            false,
            false,
            true,
        ),
        CjkKind::SimpChineseInformal => (
            ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"],
            ["", "十", "百", "千"],
            ["", "万", "亿", "万亿"],
            false,
            true,
            false,
        ),
        CjkKind::SimpChineseFormal => (
            ["零", "壹", "贰", "叁", "肆", "伍", "陆", "柒", "捌", "玖"],
            ["", "拾", "佰", "仟"],
            ["", "万", "亿", "万亿"],
            false,
            true,
            false,
        ),
        CjkKind::TradChineseInformal => (
            ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"],
            ["", "十", "百", "千"],
            ["", "萬", "億", "兆"],
            false,
            true,
            false,
        ),
        CjkKind::TradChineseFormal => (
            ["零", "壹", "貳", "參", "肆", "伍", "陸", "柒", "捌", "玖"],
            ["", "拾", "佰", "仟"],
            ["", "萬", "億", "兆"],
            false,
            true,
            false,
        ),
    };

    // Step 1: zero is just digit 0.
    if val == 0 {
        return Some(digits[0].to_string());
    }

    // Step 2: split decimal digits into groups of 4 from least significant.
    let mut groups: [u16; 4] = [0; 4];
    let mut tmp = val;
    let mut num_groups = 0usize;
    while tmp > 0 && num_groups < 4 {
        groups[num_groups] = (tmp % 10_000) as u16;
        tmp /= 10_000;
        num_groups += 1;
    }

    let is_chinese_informal = matches!(kind, CjkKind::SimpChineseInformal | CjkKind::TradChineseInformal);

    // Step 3–7: format each group and combine with Chinese zero rules or JP/KR rules.
    let mut result = String::new();
    let mut prev_nonzero = false;
    let mut need_chinese_zero = false;

    for g_idx in (0..num_groups).rev() {
        let g = groups[g_idx];
        if g == 0 {
            if is_chinese && prev_nonzero {
                need_chinese_zero = true;
            }
            continue;
        }
        let d = [
            (g / 1000) as usize,
            ((g / 100) % 10) as usize,
            ((g / 10) % 10) as usize,
            (g % 10) as usize,
        ];

        // Korean formal/informal: if a group > 0 is preceded by another group,
        // the earlier group's marker already includes a trailing space (e.g. "만 "),
        // which is trimmed if this is the final non-zero group!
        if is_chinese && prev_nonzero && (need_chinese_zero || d[0] == 0) {
            result.push_str(digits[0]);
            need_chinese_zero = false;
        }

        // Special Korean informal rule: for group value 1 in the ten-thousands
        // group (g_idx == 1) when val < 100_000 (or for `japanese-informal`? No:
        // CSS Counter Styles 3 §7.1: for korean-hanja-informal, if value of the
        // ten-thousands group is 1 and there are no higher groups, drop the "一"
        // before "萬"; for japanese-informal, NEVER drop "一" before "万" except
        // within a group for 十/百/千!).
        let drop_korean_ten_thousand_one =
            kind == CjkKind::KoreanHanjaInformal && g_idx == 1 && g == 1 && num_groups == 2;
        if drop_korean_ten_thousand_one {
            result.push_str(group_markers[g_idx]);
            prev_nonzero = true;
            continue;
        }

        let mut in_group_zero = false;
        let mut emitted_in_group = false;
        for pos in 0..4 {
            let dig = d[pos];
            let marker_idx = 3 - pos; // 3=1000, 2=100, 1=10, 0=1
            if dig == 0 {
                if is_chinese && emitted_in_group {
                    in_group_zero = true;
                }
                continue;
            }
            if is_chinese && in_group_zero {
                result.push_str(digits[0]);
                in_group_zero = false;
            }
            // Digit-1 dropping rules (CSS Counter Styles 3 §7.1 step 5):
            // - Japanese informal & Korean hanja informal: drop digit 1 before
            //   10/100/1000 markers (marker_idx >= 1), EXCEPT for 1000 in a group
            //   with g_idx > 0? Spec: "For the japanese-informal and
            //   korean-hanja-informal styles, if the value of a digit is 1 and it
            //   has a second, third, or fourth digit marker, drop the digit."
            // - Chinese informal: drop digit 1 ONLY before the 10-marker when it
            //   is the very first digit of the entire number (val in 10..=19, or
            //   in a group with no higher digit in that group AND no higher group).
            let drop_one = if dig == 1 && marker_idx >= 1 {
                if informal_jp_kr {
                    true
                } else if is_chinese_informal && marker_idx == 1 && !emitted_in_group {
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !drop_one {
                result.push_str(digits[dig]);
            }
            result.push_str(markers[marker_idx]);
            emitted_in_group = true;
        }
        result.push_str(group_markers[g_idx]);
        prev_nonzero = true;
    }

    // Trim any trailing space from Korean group markers (e.g. 10000 -> "일만", not "일만 ").
    if is_korean && result.ends_with(' ') {
        result.pop();
    }
    Some(result)
}

/// CSS Counter Styles 3 §7.2: `ethiopic-numeric`.
fn format_ethiopic_numeric(val: u64) -> String {
    const ONES: [&str; 10] = ["", "፩", "፪", "፫", "፬", "፭", "፮", "፯", "፰", "፱"];
    const TENS: [&str; 10] = ["", "፲", "፳", "፴", "፵", "፶", "፷", "፸", "፹", "፺"];
    if val == 1 {
        return "፩".to_string();
    }
    // Split into 2-digit base-100 groups from least significant (index 0).
    let mut groups: Vec<u8> = Vec::new();
    let mut v = val;
    while v > 0 {
        groups.push((v % 100) as u8);
        v /= 100;
    }
    let last_idx = groups.len() - 1;
    let mut out = String::new();
    for i in (0..groups.len()).rev() {
        let g = groups[i];
        let odd = i % 2 == 1;
        // Step 4: drop digits when g == 0, or when g == 1 and (odd or i == last_idx).
        let emit_digits = !(g == 0 || (g == 1 && (odd || i == last_idx)));
        if emit_digits {
            let t = (g / 10) as usize;
            let o = (g % 10) as usize;
            out.push_str(TENS[t]);
            out.push_str(ONES[o]);
        }
        // Step 5: separators — odd groups with g != 0 get ፻ (100); even groups > 0 get ፼ (10000).
        if odd {
            if g != 0 {
                out.push('፻');
            }
        } else if i > 0 {
            out.push('፼');
        }
    }
    out
}

/// Look up a W3C CSS Counter Styles 3 predefined counter style by lowercase name.
pub fn predefined(name: &str) -> Option<CounterStyle> {
    Some(match name {
        // §6.1 Simple Numeric
        "decimal" => CounterStyle::numeric_from_base('0', ". "),
        "decimal-leading-zero" => {
            let mut cs = CounterStyle::numeric_from_base('0', ". ");
            cs.pad = Some((2, "0".to_string()));
            cs
        }
        "arabic-indic" => CounterStyle::numeric_from_base('\u{0660}', ". "),
        "bengali" => CounterStyle::numeric_from_base('\u{09E6}', ". "),
        "cambodian" | "khmer" => CounterStyle::numeric_from_base('\u{17E0}', ". "),
        "cjk-decimal" => {
            let mut cs = CounterStyle::simple(
                CounterSystem::Numeric,
                &["〇", "一", "二", "三", "四", "五", "六", "七", "八", "九"],
                "\u{3001}",
            );
            cs.range = Some(CounterRange::Ranges(vec![(Some(0), None)]));
            cs
        }
        "devanagari" => CounterStyle::numeric_from_base('\u{0966}', ". "),
        "gujarati" => CounterStyle::numeric_from_base('\u{0AE6}', ". "),
        "gurmukhi" => CounterStyle::numeric_from_base('\u{0A66}', ". "),
        "kannada" => CounterStyle::numeric_from_base('\u{0CE6}', ". "),
        "lao" => CounterStyle::numeric_from_base('\u{0ED0}', ". "),
        "malayalam" => CounterStyle::numeric_from_base('\u{0D66}', ". "),
        "mongolian" => CounterStyle::numeric_from_base('\u{1810}', ". "),
        "myanmar" => CounterStyle::numeric_from_base('\u{1040}', ". "),
        "oriya" => CounterStyle::numeric_from_base('\u{0B66}', ". "),
        "persian" => CounterStyle::numeric_from_base('\u{06F0}', ". "),
        "tamil" => CounterStyle::numeric_from_base('\u{0BE6}', ". "),
        "telugu" => CounterStyle::numeric_from_base('\u{0C66}', ". "),
        "thai" => CounterStyle::numeric_from_base('\u{0E50}', ". "),
        "tibetan" => CounterStyle::numeric_from_base('\u{0F20}', ". "),

        // §6.1 Simple Alphabetic
        "lower-alpha" | "lower-latin" => CounterStyle::simple(
            CounterSystem::Alphabetic,
            &[
                "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m",
                "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
            ],
            ". ",
        ),
        "upper-alpha" | "upper-latin" => CounterStyle::simple(
            CounterSystem::Alphabetic,
            &[
                "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M",
                "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
            ],
            ". ",
        ),
        "lower-greek" => CounterStyle::simple(
            CounterSystem::Alphabetic,
            &[
                "α", "β", "γ", "δ", "ε", "ζ", "η", "θ", "ι", "κ", "λ", "μ",
                "ν", "ξ", "ο", "π", "ρ", "σ", "τ", "υ", "φ", "χ", "ψ", "ω",
            ],
            ". ",
        ),
        "cjk-earthly-branch" => CounterStyle::simple(
            CounterSystem::Fixed(1),
            &["子", "丑", "寅", "卯", "辰", "巳", "午", "未", "申", "酉", "戌", "亥"],
            "\u{3001}",
        ),
        "cjk-heavenly-stem" => CounterStyle::simple(
            CounterSystem::Fixed(1),
            &["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛", "壬", "癸"],
            "\u{3001}",
        ),
        "hiragana" => CounterStyle::simple(
            CounterSystem::Alphabetic,
            &[
                "あ", "い", "う", "え", "お", "か", "き", "く", "け", "こ", "さ", "し", "す", "せ", "そ",
                "た", "ち", "つ", "て", "と", "な", "に", "ぬ", "ね", "の", "は", "ひ", "ふ", "へ", "ほ",
                "ま", "み", "む", "め", "も", "や", "ゆ", "よ", "ら", "り", "る", "れ", "ろ", "わ", "ゐ",
                "ゑ", "を", "ん",
            ],
            "\u{3001}",
        ),
        "katakana" => CounterStyle::simple(
            CounterSystem::Alphabetic,
            &[
                "ア", "イ", "ウ", "エ", "オ", "カ", "キ", "ク", "ケ", "コ", "サ", "シ", "ス", "セ", "ソ",
                "タ", "チ", "ツ", "テ", "ト", "ナ", "ニ", "ヌ", "ネ", "ノ", "ハ", "ヒ", "フ", "ヘ", "ホ",
                "マ", "ミ", "ム", "メ", "モ", "ヤ", "ユ", "ヨ", "ラ", "リ", "ル", "レ", "ロ", "ワ", "ヰ",
                "ヱ", "ヲ", "ン",
            ],
            "\u{3001}",
        ),
        "hiragana-iroha" => CounterStyle::simple(
            CounterSystem::Alphabetic,
            &[
                "い", "ろ", "は", "に", "ほ", "へ", "と", "ち", "り", "ぬ", "る", "を", "わ", "か", "よ",
                "た", "れ", "そ", "つ", "ね", "な", "ら", "む", "う", "ゐ", "の", "お", "く", "や", "ま",
                "け", "ふ", "こ", "え", "て", "あ", "さ", "き", "ゆ", "め", "み", "し", "ゑ", "ひ", "も",
                "せ", "す",
            ],
            "\u{3001}",
        ),
        "katakana-iroha" => CounterStyle::simple(
            CounterSystem::Alphabetic,
            &[
                "イ", "ロ", "ハ", "ニ", "ホ", "ヘ", "ト", "チ", "リ", "ヌ", "ル", "ヲ", "ワ", "カ", "ヨ",
                "タ", "レ", "ソ", "ツ", "ネ", "ナ", "ラ", "ム", "ウ", "ヰ", "ノ", "オ", "ク", "ヤ", "マ",
                "ケ", "フ", "コ", "エ", "テ", "ア", "サ", "キ", "ユ", "メ", "ミ", "シ", "ヱ", "ヒ", "モ",
                "セ", "ス",
            ],
            "\u{3001}",
        ),

        // §6.1 Simple Additive
        "lower-roman" => CounterStyle::additive(
            &[
                (1000, "m"), (900, "cm"), (500, "d"), (400, "cd"), (100, "c"), (90, "xc"),
                (50, "l"), (40, "xl"), (10, "x"), (9, "ix"), (5, "v"), (4, "iv"), (1, "i"),
            ],
            (1, 3999),
            ". ",
        ),
        "upper-roman" => CounterStyle::additive(
            &[
                (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"),
                (50, "L"), (40, "XL"), (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
            ],
            (1, 3999),
            ". ",
        ),
        "armenian" | "upper-armenian" => CounterStyle::additive(
            &[
                (9000, "Ք"), (8000, "Փ"), (7000, "Ւ"), (6000, "Ց"), (5000, "Ր"),
                (4000, "Տ"), (3000, "Վ"), (2000, "Ս"), (1000, "Ռ"),
                (900, "Ջ"), (800, "Պ"), (700, "Չ"), (600, "Ո"), (500, "Շ"),
                (400, "Ն"), (300, "Յ"), (200, "Մ"), (100, "Ճ"),
                (90, "Ղ"), (80, "Ձ"), (70, "Հ"), (60, "Կ"), (50, "Ծ"),
                (40, "Խ"), (30, "Լ"), (20, "Ի"), (10, "Ժ"),
                (9, "Թ"), (8, "Ը"), (7, "Է"), (6, "Զ"), (5, "Ե"),
                (4, "Դ"), (3, "Գ"), (2, "Բ"), (1, "Ա"),
            ],
            (1, 9999),
            ". ",
        ),
        "lower-armenian" => CounterStyle::additive(
            &[
                (9000, "ք"), (8000, "փ"), (7000, "ւ"), (6000, "ց"), (5000, "ր"),
                (4000, "տ"), (3000, "վ"), (2000, "ս"), (1000, "ռ"),
                (900, "ջ"), (800, "պ"), (700, "չ"), (600, "ո"), (500, "շ"),
                (400, "ն"), (300, "յ"), (200, "մ"), (100, "ճ"),
                (90, "ղ"), (80, "ձ"), (70, "հ"), (60, "կ"), (50, "ծ"),
                (40, "խ"), (30, "լ"), (20, "ի"), (10, "ժ"),
                (9, "թ"), (8, "ը"), (7, "է"), (6, "զ"), (5, "ե"),
                (4, "դ"), (3, "գ"), (2, "բ"), (1, "ա"),
            ],
            (1, 9999),
            ". ",
        ),
        "georgian" => CounterStyle::additive(
            &[
                (10000, "ჵ"), (9000, "ჰ"), (8000, "ჯ"), (7000, "ჴ"), (6000, "ხ"),
                (5000, "ჭ"), (4000, "წ"), (3000, "ძ"), (2000, "ც"), (1000, "ჩ"),
                (900, "შ"), (800, "ყ"), (700, "ღ"), (600, "ქ"), (500, "ფ"),
                (400, "უ"), (300, "ტ"), (200, "ს"), (100, "რ"),
                (90, "ჟ"), (80, "პ"), (70, "ო"), (60, "ჲ"), (50, "ნ"),
                (40, "მ"), (30, "ლ"), (20, "კ"), (10, "ი"),
                (9, "თ"), (8, "ჱ"), (7, "ზ"), (6, "ვ"), (5, "ე"),
                (4, "დ"), (3, "გ"), (2, "ბ"), (1, "ა"),
            ],
            (1, 19999),
            ". ",
        ),
        "hebrew" => CounterStyle::additive(
            &[
                (10000, "י\u{05F3}"), (9000, "ט\u{05F3}"), (8000, "ח\u{05F3}"),
                (7000, "ז\u{05F3}"), (6000, "ו\u{05F3}"), (5000, "ה\u{05F3}"),
                (4000, "ד\u{05F3}"), (3000, "ג\u{05F3}"), (2000, "ב\u{05F3}"),
                (1000, "א\u{05F3}"),
                (400, "ת"), (300, "ש"), (200, "ר"), (100, "ק"),
                (90, "צ"), (80, "פ"), (70, "ע"), (60, "ס"), (50, "נ"),
                (40, "מ"), (30, "ל"), (20, "כ"), (19, "יט"), (18, "יח"),
                (17, "יז"), (16, "טז"), (15, "טו"), (10, "י"),
                (9, "ט"), (8, "ח"), (7, "ז"), (6, "ו"), (5, "ה"),
                (4, "ד"), (3, "ג"), (2, "ב"), (1, "א"),
            ],
            (1, 10999),
            ". ",
        ),

        // §6.2 Symbolic/Cyclic
        "disc" => CounterStyle::simple(CounterSystem::Cyclic, &["\u{2022}"], " "),
        "circle" => CounterStyle::simple(CounterSystem::Cyclic, &["\u{25E6}"], " "),
        "square" => CounterStyle::simple(CounterSystem::Cyclic, &["\u{25AA}"], " "),
        "disclosure-open" => CounterStyle::simple(CounterSystem::Cyclic, &["\u{25BE}"], " "),
        "disclosure-closed" => CounterStyle {
            system: CounterSystem::DisclosureClosed,
            negative: None,
            prefix: None,
            suffix: Some(" ".to_string()),
            range: None,
            pad: None,
            fallback: None,
            symbols: Vec::new(),
            additive_symbols: Vec::new(),
            speak_as: None,
        },

        // §7.1 Complex CJK Longhand
        "japanese-informal" => CounterStyle::cjk(CjkKind::JapaneseInformal, "マイナス", "\u{3001}", "cjk-decimal"),
        "japanese-formal" => CounterStyle::cjk(CjkKind::JapaneseFormal, "マイナス", "\u{3001}", "cjk-decimal"),
        "korean-hangul-formal" => CounterStyle::cjk(CjkKind::KoreanHangulFormal, "마이너스 ", ", ", "decimal"),
        "korean-hanja-informal" => CounterStyle::cjk(CjkKind::KoreanHanjaInformal, "마이너스 ", ", ", "decimal"),
        "korean-hanja-formal" => CounterStyle::cjk(CjkKind::KoreanHanjaFormal, "마이너스 ", ", ", "decimal"),
        "simp-chinese-informal" => CounterStyle::cjk(CjkKind::SimpChineseInformal, "负", "\u{3001}", "cjk-decimal"),
        "simp-chinese-formal" => CounterStyle::cjk(CjkKind::SimpChineseFormal, "负", "\u{3001}", "cjk-decimal"),
        "trad-chinese-informal" | "cjk-ideographic" => CounterStyle::cjk(CjkKind::TradChineseInformal, "負", "\u{3001}", "cjk-decimal"),
        "trad-chinese-formal" => CounterStyle::cjk(CjkKind::TradChineseFormal, "負", "\u{3001}", "cjk-decimal"),

        // §7.2 Ethiopic Numeric
        "ethiopic-numeric" => CounterStyle {
            system: CounterSystem::EthiopicNumeric,
            negative: None,
            prefix: None,
            suffix: Some("/ ".to_string()),
            range: Some(CounterRange::Ranges(vec![(Some(1), None)])),
            pad: None,
            fallback: Some("decimal".to_string()),
            symbols: Vec::new(),
            additive_symbols: Vec::new(),
            speak_as: None,
        },

        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Parsing `@counter-style` descriptors and `symbols()` function
// ---------------------------------------------------------------------------

fn parse_int_cv(cv: &CV) -> Option<i32> {
    match cv {
        CV::Token(Token::Number(value, true)) => Some(value.round() as i32),
        CV::Function { .. } => {
            let v = values::parse_number(std::slice::from_ref(cv), &values::NO_CTX)?;
            if !v.is_finite() {
                return None;
            }
            // CSS Values 4 §3.1: half-integers round towards +∞.
            let rounded = (v as f64 + 0.5).floor();
            Some(rounded.clamp(i32::MIN as f64, i32::MAX as f64) as i32)
        }
        _ => None,
    }
}

fn parse_symbol_cv(cv: &CV) -> Option<String> {
    match cv {
        CV::Token(Token::Str(s)) => Some(s.clone()),
        CV::Token(Token::Ident(id)) => {
            // CSS Counter Styles 3 §3: `<symbol> = <string> | <image> | <custom-ident>`.
            if matches!(
                id.to_ascii_lowercase().as_str(),
                "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
            ) {
                None
            } else {
                Some(id.clone())
            }
        }
        CV::Token(Token::Url(_)) => Some(String::new()),
        CV::Function { name, .. }
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "url" | "src" | "linear-gradient" | "repeating-linear-gradient"
                    | "radial-gradient" | "repeating-radial-gradient"
                    | "conic-gradient" | "repeating-conic-gradient" | "image-set" | "cross-fade"
            ) =>
        {
            Some(String::new())
        }
        _ => None,
    }
}

fn parse_system(vals: &[&CV]) -> Option<CounterSystem> {
    match vals {
        [CV::Token(Token::Ident(kw))] => match kw.to_ascii_lowercase().as_str() {
            "cyclic" => Some(CounterSystem::Cyclic),
            "fixed" => Some(CounterSystem::Fixed(1)),
            "symbolic" => Some(CounterSystem::Symbolic),
            "alphabetic" => Some(CounterSystem::Alphabetic),
            "numeric" => Some(CounterSystem::Numeric),
            "additive" => Some(CounterSystem::Additive),
            _ => None,
        },
        [CV::Token(Token::Ident(kw)), arg] => match kw.to_ascii_lowercase().as_str() {
            "fixed" => parse_int_cv(arg).map(CounterSystem::Fixed),
            "extends" => arg
                .ident()
                .filter(|n| is_valid_counter_style_name(n))
                .map(|n| CounterSystem::Extends(canonical_name(n))),
            _ => None,
        },
        _ => None,
    }
}

fn parse_negative(vals: &[&CV]) -> Option<(String, String)> {
    match vals {
        [a] => Some((parse_symbol_cv(a)?, String::new())),
        [a, b] => Some((parse_symbol_cv(a)?, parse_symbol_cv(b)?)),
        _ => None,
    }
}

fn parse_single_symbol(vals: &[&CV]) -> Option<String> {
    match vals {
        [a] => parse_symbol_cv(a),
        _ => None,
    }
}

fn parse_range(vals: &[&CV]) -> Option<CounterRange> {
    if vals.is_empty() {
        return None;
    }
    if let [CV::Token(Token::Ident(kw))] = vals {
        if kw.eq_ignore_ascii_case("auto") {
            return Some(CounterRange::Auto);
        }
    }
    let mut ranges = Vec::new();
    for group in vals.split(|v| matches!(v, CV::Token(Token::Comma))) {
        if group.len() != 2 {
            return None;
        }
        let bound = |cv: &CV| -> Option<Option<i32>> {
            if let CV::Token(Token::Ident(kw)) = cv {
                if kw.eq_ignore_ascii_case("infinite") {
                    return Some(None);
                }
            }
            parse_int_cv(cv).map(Some)
        };
        let lo = bound(group[0])?;
        let hi = bound(group[1])?;
        if let (Some(l), Some(h)) = (lo, hi) {
            if l > h {
                return None;
            }
        }
        ranges.push((lo, hi));
    }
    if ranges.is_empty() { None } else { Some(CounterRange::Ranges(ranges)) }
}

fn parse_pad(vals: &[&CV]) -> Option<(usize, String)> {
    if vals.len() != 2 {
        return None;
    }
    if let (Some(n), Some(sym)) = (parse_int_cv(vals[0]), parse_symbol_cv(vals[1])) {
        if n >= 0 {
            return Some((n as usize, sym));
        }
    }
    if let (Some(sym), Some(n)) = (parse_symbol_cv(vals[0]), parse_int_cv(vals[1])) {
        if n >= 0 {
            return Some((n as usize, sym));
        }
    }
    None
}

fn parse_fallback(vals: &[&CV]) -> Option<String> {
    match vals {
        [v] => v.ident().filter(|n| is_valid_counter_style_name(n)).map(canonical_name),
        _ => None,
    }
}

fn parse_symbols_list(vals: &[&CV]) -> Option<Vec<String>> {
    if vals.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(vals.len());
    for v in vals {
        out.push(parse_symbol_cv(v)?);
    }
    Some(out)
}

fn parse_additive_symbols(vals: &[&CV]) -> Option<Vec<(i32, String)>> {
    if vals.is_empty() {
        return None;
    }
    let mut out: Vec<(i32, String)> = Vec::new();
    for group in vals.split(|v| matches!(v, CV::Token(Token::Comma))) {
        if group.len() != 2 {
            return None;
        }
        let pair = if let (Some(w), Some(s)) = (parse_int_cv(group[0]), parse_symbol_cv(group[1])) {
            (w, s)
        } else if let (Some(s), Some(w)) = (parse_symbol_cv(group[0]), parse_int_cv(group[1])) {
            (w, s)
        } else {
            return None;
        };
        if pair.0 < 0 {
            return None;
        }
        // Strictly descending order required by CSS Counter Styles 3 §3.1.6.
        if let Some(&(prev_w, _)) = out.last() {
            if pair.0 >= prev_w {
                return None;
            }
        }
        out.push(pair);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn parse_speak_as(vals: &[&CV]) -> Option<String> {
    match vals {
        [CV::Token(Token::Ident(id))] => {
            let low = id.to_ascii_lowercase();
            if matches!(low.as_str(), "auto" | "bullets" | "numbers" | "words" | "spell-out") {
                Some(low)
            } else if is_valid_counter_style_name(id) {
                Some(canonical_name(id))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Parse `@counter-style` block declarations into a validated `CounterStyle`.
/// Returns `None` if the rule is invalid per CSS Counter Styles 3 §3.
pub fn parse_counter_style_declarations(declarations: &[Declaration]) -> Option<CounterStyle> {
    let mut system: Option<CounterSystem> = None;
    let mut negative: Option<(String, String)> = None;
    let mut prefix: Option<String> = None;
    let mut suffix: Option<String> = None;
    let mut range: Option<CounterRange> = None;
    let mut pad: Option<(usize, String)> = None;
    let mut fallback: Option<String> = None;
    let mut symbols: Option<Vec<String>> = None;
    let mut additive_symbols: Option<Vec<(i32, String)>> = None;
    let mut speak_as: Option<String> = None;

    for d in declarations {
        if d.important {
            continue;
        }
        let vals = values::non_ws(&d.value);
        match d.name.as_str() {
            "system" => {
                if let Some(v) = parse_system(&vals) {
                    system = Some(v);
                }
            }
            "negative" => {
                if let Some(v) = parse_negative(&vals) {
                    negative = Some(v);
                }
            }
            "prefix" => {
                if let Some(v) = parse_single_symbol(&vals) {
                    prefix = Some(v);
                }
            }
            "suffix" => {
                if let Some(v) = parse_single_symbol(&vals) {
                    suffix = Some(v);
                }
            }
            "range" => {
                if let Some(v) = parse_range(&vals) {
                    range = Some(v);
                }
            }
            "pad" => {
                if let Some(v) = parse_pad(&vals) {
                    pad = Some(v);
                }
            }
            "fallback" => {
                if let Some(v) = parse_fallback(&vals) {
                    fallback = Some(v);
                }
            }
            "symbols" => {
                if let Some(v) = parse_symbols_list(&vals) {
                    symbols = Some(v);
                }
            }
            "additive-symbols" => {
                if let Some(v) = parse_additive_symbols(&vals) {
                    additive_symbols = Some(v);
                }
            }
            "speak-as" => {
                if let Some(v) = parse_speak_as(&vals) {
                    speak_as = Some(v);
                }
            }
            _ => {}
        }
    }

    let system = system.unwrap_or(CounterSystem::Symbolic);
    // Validate required descriptors per system (CSS Counter Styles 3 §3.1).
    match &system {
        CounterSystem::Cyclic | CounterSystem::Fixed(_) | CounterSystem::Symbolic => {
            if symbols.as_ref().is_none_or(|s| s.is_empty()) {
                return None;
            }
        }
        CounterSystem::Alphabetic | CounterSystem::Numeric => {
            if symbols.as_ref().is_none_or(|s| s.len() < 2) {
                return None;
            }
        }
        CounterSystem::Additive => {
            if additive_symbols.as_ref().is_none_or(|s| s.is_empty()) {
                return None;
            }
        }
        CounterSystem::Extends(_) => {
            if symbols.is_some() || additive_symbols.is_some() {
                return None;
            }
        }
        _ => {}
    }

    Some(CounterStyle {
        system,
        negative,
        prefix,
        suffix,
        range,
        pad,
        fallback,
        symbols: symbols.unwrap_or_default(),
        additive_symbols: additive_symbols.unwrap_or_default(),
        speak_as,
    })
}

/// Parse an anonymous `symbols(<symbols-type>? <symbol>+)` function (CSS Counter
/// Styles 3 §5).
pub fn parse_symbols_fn(cv: &CV) -> Option<CounterStyle> {
    let CV::Function { name, values: args } = cv else { return None };
    if !name.eq_ignore_ascii_case("symbols") {
        return None;
    }
    let vals = values::non_ws(args);
    if vals.is_empty() {
        return None;
    }
    let (system, rest) = match vals[0] {
        CV::Token(Token::Ident(kw)) => match kw.to_ascii_lowercase().as_str() {
            "cyclic" => (CounterSystem::Cyclic, &vals[1..]),
            "numeric" => (CounterSystem::Numeric, &vals[1..]),
            "alphabetic" => (CounterSystem::Alphabetic, &vals[1..]),
            "symbolic" => (CounterSystem::Symbolic, &vals[1..]),
            "fixed" => (CounterSystem::Fixed(1), &vals[1..]),
            _ => return None,
        },
        _ => (CounterSystem::Symbolic, &vals[..]),
    };
    let mut symbols = Vec::with_capacity(rest.len());
    for v in rest {
        // In `symbols()`, only `<string> | <image>` are allowed (NOT `<custom-ident>`!).
        match v {
            CV::Token(Token::Str(s)) => symbols.push(s.clone()),
            _ => return None,
        }
    }
    let min_syms = match system {
        CounterSystem::Numeric | CounterSystem::Alphabetic => 2,
        _ => 1,
    };
    if symbols.len() < min_syms {
        return None;
    }
    Some(CounterStyle {
        system,
        negative: None,
        prefix: Some(String::new()),
        suffix: Some(" ".to_string()),
        range: Some(CounterRange::Auto),
        pad: None,
        fallback: Some("decimal".to_string()),
        symbols,
        additive_symbols: Vec::new(),
        speak_as: None,
    })
}

// ---------------------------------------------------------------------------
// CSSOM validation helpers (CSS Counter Styles 3 §8)
// ---------------------------------------------------------------------------

fn grapheme_len(s: &str) -> usize {
    s.chars()
        .filter(|&c| {
            let u = c as u32;
            !matches!(
                u,
                0x0300..=0x036F
                    | 0x1AB0..=0x1AFF
                    | 0x1DC0..=0x1DFF
                    | 0x20D0..=0x20FF
                    | 0xFE00..=0xFE0F
                    | 0xFE20..=0xFE2F
            )
        })
        .count()
}

fn serialize_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, ch) in s.chars().enumerate() {
        let ok = if i == 0 {
            ch.is_ascii_alphabetic() || ch == '_' || ch == '-' || !ch.is_ascii()
        } else {
            ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || !ch.is_ascii()
        };
        if ok {
            out.push(ch);
        } else {
            out.push('\\');
            out.push(ch);
        }
    }
    out
}

fn serialize_symbol_cv(cv: &CV) -> Option<String> {
    match cv {
        CV::Token(Token::Str(s)) => Some(quote_str(s)),
        CV::Token(Token::Ident(id)) => {
            if matches!(
                id.to_ascii_lowercase().as_str(),
                "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
            ) {
                None
            } else {
                Some(serialize_ident(id))
            }
        }
        CV::Token(Token::Url(u)) => Some(format!("url({})", quote_str(u))),
        CV::Function { name, values: args }
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "url" | "src" | "linear-gradient" | "repeating-linear-gradient"
                    | "radial-gradient" | "repeating-radial-gradient"
                    | "conic-gradient" | "repeating-conic-gradient" | "image-set" | "cross-fade"
            ) =>
        {
            if name.eq_ignore_ascii_case("url") {
                if let [CV::Token(Token::Str(u))] = values::non_ws(args).as_slice() {
                    return Some(format!("url({})", quote_str(u)));
                }
            }
            Some(crate::syntax::serialize(cv, false))
        }
        _ => None,
    }
}

/// Validate a CSSOM `CSSCounterStyleRule` descriptor or `name` setter.
/// Returns `Some(canonical_value)` if valid, or `None` if the setter must be
/// ignored per CSS Counter Styles 3 §8.
pub fn validate_cssom_setter(descriptor: &str, value: &str, current_system: &str) -> Option<String> {
    let cvs = slop_css::parser::parse_component_values(value);
    let vals = values::non_ws(&cvs);
    if descriptor == "name" {
        return match vals.as_slice() {
            [CV::Token(Token::Ident(id))] if is_valid_rule_name(id) => Some(serialize_ident(&canonical_name(id))),
            _ => None,
        };
    }
    match descriptor {
        "system" => {
            let new_sys = parse_system(&vals)?;
            // CSS Counter Styles 3 §8: changing `system` is only allowed if it
            // stays within the same algorithm family.
            let cur_cvs = slop_css::parser::parse_component_values(if current_system.is_empty() { "symbolic" } else { current_system });
            let cur_vals = values::non_ws(&cur_cvs);
            let cur_sys = parse_system(&cur_vals).unwrap_or(CounterSystem::Symbolic);
            let compatible = matches!(
                (&cur_sys, &new_sys),
                (CounterSystem::Fixed(_), CounterSystem::Fixed(_))
                    | (CounterSystem::Extends(_), CounterSystem::Extends(_))
                    | (CounterSystem::Cyclic, CounterSystem::Cyclic)
                    | (CounterSystem::Symbolic, CounterSystem::Symbolic)
                    | (CounterSystem::Alphabetic, CounterSystem::Alphabetic)
                    | (CounterSystem::Numeric, CounterSystem::Numeric)
                    | (CounterSystem::Additive, CounterSystem::Additive)
            );
            if !compatible {
                return None;
            }
            Some(serialize_system(&new_sys))
        }
        "negative" => match vals.as_slice() {
            [a] => serialize_symbol_cv(a),
            [a, b] => Some(format!("{} {}", serialize_symbol_cv(a)?, serialize_symbol_cv(b)?)),
            _ => None,
        },
        "prefix" => match vals.as_slice() {
            [a] => serialize_symbol_cv(a),
            _ => None,
        },
        "suffix" => match vals.as_slice() {
            [a] => serialize_symbol_cv(a),
            _ => None,
        },
        "range" => {
            let r = parse_range(&vals)?;
            Some(serialize_range(&r))
        }
        "pad" => {
            if vals.len() != 2 {
                return None;
            }
            if let (Some(n), Some(sym)) = (parse_int_cv(vals[0]), serialize_symbol_cv(vals[1])) {
                if n >= 0 {
                    return Some(format!("{n} {sym}"));
                }
            }
            if let (Some(sym), Some(n)) = (serialize_symbol_cv(vals[0]), parse_int_cv(vals[1])) {
                if n >= 0 {
                    return Some(format!("{n} {sym}"));
                }
            }
            None
        }
        "fallback" => parse_fallback(&vals).map(|n| serialize_ident(&n)),
        "symbols" => {
            if vals.is_empty() {
                return None;
            }
            let mut syms = Vec::with_capacity(vals.len());
            for v in &vals {
                syms.push(serialize_symbol_cv(v)?);
            }
            let cur_cvs = slop_css::parser::parse_component_values(if current_system.is_empty() { "symbolic" } else { current_system });
            let cur_sys = parse_system(&values::non_ws(&cur_cvs)).unwrap_or(CounterSystem::Symbolic);
            if matches!(cur_sys, CounterSystem::Extends(_)) {
                return None;
            }
            if matches!(cur_sys, CounterSystem::Alphabetic | CounterSystem::Numeric) && syms.len() < 2 {
                return None;
            }
            Some(syms.join(" "))
        }
        "additive-symbols" => {
            let cur_cvs = slop_css::parser::parse_component_values(if current_system.is_empty() { "symbolic" } else { current_system });
            let cur_sys = parse_system(&values::non_ws(&cur_cvs)).unwrap_or(CounterSystem::Symbolic);
            if matches!(cur_sys, CounterSystem::Extends(_)) {
                return None;
            }
            if vals.is_empty() {
                return None;
            }
            let mut out: Vec<(i32, String)> = Vec::new();
            for group in vals.split(|v| matches!(v, CV::Token(Token::Comma))) {
                if group.len() != 2 {
                    return None;
                }
                let pair = if let (Some(w), Some(s)) = (parse_int_cv(group[0]), serialize_symbol_cv(group[1])) {
                    (w, s)
                } else if let (Some(s), Some(w)) = (serialize_symbol_cv(group[0]), parse_int_cv(group[1])) {
                    (w, s)
                } else {
                    return None;
                };
                if pair.0 < 0 || out.last().is_some_and(|&(prev, _)| pair.0 >= prev) {
                    return None;
                }
                out.push(pair);
            }
            Some(out.iter().map(|(w, s)| format!("{w} {s}")).collect::<Vec<_>>().join(", "))
        }
        "speak-as" => parse_speak_as(&vals).map(|n| serialize_ident(&n)),
        _ => None,
    }
}

fn quote_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\a "),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn serialize_system(sys: &CounterSystem) -> String {
    match sys {
        CounterSystem::Cyclic => "cyclic".into(),
        CounterSystem::Fixed(1) => "fixed".into(),
        CounterSystem::Fixed(n) => format!("fixed {n}"),
        CounterSystem::Symbolic => "symbolic".into(),
        CounterSystem::Alphabetic => "alphabetic".into(),
        CounterSystem::Numeric => "numeric".into(),
        CounterSystem::Additive => "additive".into(),
        CounterSystem::Extends(name) => format!("extends {}", serialize_ident(name)),
        _ => "symbolic".into(),
    }
}

fn serialize_range(range: &CounterRange) -> String {
    match range {
        CounterRange::Auto => "auto".into(),
        CounterRange::Ranges(list) => list
            .iter()
            .map(|(lo, hi)| {
                let l = lo.map_or_else(|| "infinite".to_string(), |v| v.to_string());
                let h = hi.map_or_else(|| "infinite".to_string(), |v| v.to_string());
                format!("{l} {h}")
            })
            .collect::<Vec<_>>()
            .join(", "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predefined_counter_styles() {
        let reg = CounterStyleRegistry::default();
        assert_eq!(reg.format_counter(1, "hebrew", false), "א");
        assert_eq!(reg.format_counter(15, "hebrew", false), "טו");
        assert_eq!(reg.format_counter(16, "hebrew", false), "טז");
        assert_eq!(reg.format_counter(10999, "hebrew", false), "י׳תתקצט");
        assert_eq!(reg.format_counter(11000, "hebrew", false), "11000");

        assert_eq!(reg.format_counter(-11, "japanese-informal", false), "マイナス十一");
        assert_eq!(reg.format_counter(0, "japanese-informal", false), "〇");
        assert_eq!(reg.format_counter(10, "japanese-informal", false), "十");
        assert_eq!(reg.format_counter(9999, "japanese-informal", false), "九千九百九十九");
        assert_eq!(reg.format_counter(10000, "korean-hangul-formal", false), "일만");
        assert_eq!(reg.format_counter(12345, "korean-hangul-formal", false), "일만 이천삼백사십오");
        assert_eq!(reg.format_counter(-11, "korean-hangul-formal", false), "마이너스 일십일");

        assert_eq!(reg.format_counter(1, "ethiopic-numeric", false), "፩");
        assert_eq!(reg.format_counter(100, "ethiopic-numeric", false), "፻");
        assert_eq!(reg.format_counter(1000, "ethiopic-numeric", false), "፲፻");
        assert_eq!(reg.format_counter(10000, "ethiopic-numeric", false), "፼");
        assert_eq!(reg.format_counter(10001, "ethiopic-numeric", false), "፼፩");

        assert_eq!(reg.format_marker(1, "cjk-decimal", false).as_deref(), Some("一、"));
        assert_eq!(reg.format_marker(1, "korean-hangul-formal", false).as_deref(), Some("일, "));
        assert_eq!(reg.format_marker(1, "ethiopic-numeric", false).as_deref(), Some("፩/ "));
        assert_eq!(reg.format_marker(1, "disclosure-closed", false).as_deref(), Some("▸ "));
        assert_eq!(reg.format_marker(1, "disclosure-closed", true).as_deref(), Some("◂ "));
    }

    #[test]
    fn custom_at_counter_style_and_extends() {
        let mut reg = CounterStyleRegistry::default();
        let d1 = slop_css::parser::parse_declarations("system: extends upper-roman; prefix: \"Chapter \"; range: 1 5;");
        reg.insert_rule("a", &d1);
        let d2 = slop_css::parser::parse_declarations("system: extends a; prefix: \"Section \"; range: 1 6;");
        reg.insert_rule("b", &d2);
        assert_eq!(reg.format_marker(-2, "a", false).as_deref(), Some("Chapter -2. "));
        assert_eq!(reg.format_marker(4, "a", false).as_deref(), Some("Chapter IV. "));
        assert_eq!(reg.format_marker(6, "a", false).as_deref(), Some("Chapter 6. "));
        assert_eq!(reg.format_marker(6, "b", false).as_deref(), Some("Section VI. "));
    }

    #[test]
    fn extends_cycle_additive_pad_and_image_symbol() {
        // CSS Counter Styles 3 §3.1.7: all rules in an `extends` cycle extend `decimal`,
        // while a non-cycle rule extending into the cycle still inherits from the entry rule.
        let mut reg = CounterStyleRegistry::default();
        reg.insert_rule("a", &slop_css::parser::parse_declarations("system: extends b; prefix: a;"));
        reg.insert_rule("b", &slop_css::parser::parse_declarations("system: extends c; suffix: b;"));
        reg.insert_rule("c", &slop_css::parser::parse_declarations("system: extends b; pad: 2 c;"));
        assert_eq!(reg.format_marker(1, "a", false).as_deref(), Some("a1b"));
        assert_eq!(reg.format_marker(2, "b", false).as_deref(), Some("2b"));
        assert_eq!(reg.format_marker(3, "c", false).as_deref(), Some("c3. "));

        // Additive system with 0 weight still applies `pad`.
        reg.insert_rule(
            "addpad",
            &slop_css::parser::parse_declarations("system: additive; additive-symbols: 1 \"I\", 0 \"Z\"; pad: 3 \"0\"; suffix: \"\";"),
        );
        assert_eq!(reg.format_marker(0, "addpad", false).as_deref(), Some("00Z"));

        // `@counter-style` accepts `<image>` (`url(...)`) as a `<symbol>`.
        reg.insert_rule(
            "withimg",
            &slop_css::parser::parse_declarations("system: cyclic; symbols: url(\"a.png\") \"X\"; suffix: \"\";"),
        );
        assert_eq!(reg.format_marker(2, "withimg", false).as_deref(), Some("X"));
    }
}
