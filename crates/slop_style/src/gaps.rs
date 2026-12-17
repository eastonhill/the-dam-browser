//! CSS Gap Decorations Level 1 (`column-rule-*`, `row-rule-*`, `rule-*`).
//!
//! Covers parsing, validation, canonical specified serialization, shorthand
//! expansion, computed-value resolution, `getComputedStyle` serialization, and
//! gap-index value assignment (`repeat(auto, ...)` / `repeat(N, ...)` / lists).

use slop_css::{ComponentValue as CV, Token};
use std::sync::Arc;

use crate::values::{Color, ColorValue, Ctx, FastMap, Length, non_ws, parse_color_scheme, parse_length, parse_number};
use crate::{ComputedStyle, Global, global};

/// All 19 CSS Gap Decorations 1 longhand property names.
pub const LONGHANDS: &[&str] = &[
    "column-rule-width",
    "column-rule-style",
    "column-rule-color",
    "row-rule-width",
    "row-rule-style",
    "row-rule-color",
    "column-rule-break",
    "row-rule-break",
    "column-rule-visibility-items",
    "row-rule-visibility-items",
    "rule-overlap",
    "column-rule-inset-cap-start",
    "column-rule-inset-cap-end",
    "column-rule-inset-junction-start",
    "column-rule-inset-junction-end",
    "row-rule-inset-cap-start",
    "row-rule-inset-cap-end",
    "row-rule-inset-junction-start",
    "row-rule-inset-junction-end",
];

/// Returns `true` if `name` is any CSS Gap Decorations 1 longhand or shorthand.
pub fn is_gap_property(name: &str) -> bool {
    matches!(
        name,
        "column-rule"
            | "column-rule-width"
            | "column-rule-style"
            | "column-rule-color"
            | "row-rule"
            | "row-rule-width"
            | "row-rule-style"
            | "row-rule-color"
            | "rule"
            | "rule-width"
            | "rule-style"
            | "rule-color"
            | "column-rule-break"
            | "row-rule-break"
            | "rule-break"
            | "column-rule-visibility-items"
            | "row-rule-visibility-items"
            | "rule-visibility-items"
            | "rule-overlap"
            | "column-rule-inset"
            | "column-rule-inset-cap"
            | "column-rule-inset-cap-start"
            | "column-rule-inset-cap-end"
            | "column-rule-inset-junction"
            | "column-rule-inset-junction-start"
            | "column-rule-inset-junction-end"
            | "column-rule-inset-start"
            | "column-rule-inset-end"
            | "row-rule-inset"
            | "row-rule-inset-cap"
            | "row-rule-inset-cap-start"
            | "row-rule-inset-cap-end"
            | "row-rule-inset-junction"
            | "row-rule-inset-junction-start"
            | "row-rule-inset-junction-end"
            | "row-rule-inset-start"
            | "row-rule-inset-end"
            | "rule-inset"
            | "rule-inset-cap"
            | "rule-inset-junction"
            | "rule-inset-start"
            | "rule-inset-end"
    )
}

/// `<line-style>` for gap decorations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RuleStyle {
    #[default]
    None,
    Hidden,
    Dotted,
    Dashed,
    Solid,
    Double,
    Groove,
    Ridge,
    Inset,
    Outset,
}

impl RuleStyle {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "hidden" => Some(Self::Hidden),
            "dotted" => Some(Self::Dotted),
            "dashed" => Some(Self::Dashed),
            "solid" => Some(Self::Solid),
            "double" => Some(Self::Double),
            "groove" => Some(Self::Groove),
            "ridge" => Some(Self::Ridge),
            "inset" => Some(Self::Inset),
            "outset" => Some(Self::Outset),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Hidden => "hidden",
            Self::Dotted => "dotted",
            Self::Dashed => "dashed",
            Self::Solid => "solid",
            Self::Double => "double",
            Self::Groove => "groove",
            Self::Ridge => "ridge",
            Self::Inset => "inset",
            Self::Outset => "outset",
        }
    }

    pub fn is_visible(self) -> bool {
        !matches!(self, Self::None | Self::Hidden)
    }
}

/// `column-rule-break` / `row-rule-break`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RuleBreak {
    None,
    #[default]
    Normal,
    Intersection,
}

impl RuleBreak {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "normal" => Some(Self::Normal),
            "intersection" => Some(Self::Intersection),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Normal => "normal",
            Self::Intersection => "intersection",
        }
    }
}

/// `column-rule-visibility-items` / `row-rule-visibility-items`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RuleVisibilityItems {
    All,
    Around,
    Between,
    #[default]
    Normal,
}

impl RuleVisibilityItems {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "around" => Some(Self::Around),
            "between" => Some(Self::Between),
            "normal" => Some(Self::Normal),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Around => "around",
            Self::Between => "between",
            Self::Normal => "normal",
        }
    }
}

/// `rule-overlap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RuleOverlap {
    #[default]
    RowOverColumn,
    ColumnOverRow,
}

impl RuleOverlap {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "row-over-column" => Some(Self::RowOverColumn),
            "column-over-row" => Some(Self::ColumnOverRow),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RowOverColumn => "row-over-column",
            Self::ColumnOverRow => "column-over-row",
        }
    }
}

/// Computed value of `*-rule-inset-{cap,junction}-{start,end}`.
#[derive(Clone, Debug, PartialEq)]
pub enum RuleInset {
    Length(Length),
    OverlapJoin,
}

impl Default for RuleInset {
    fn default() -> Self {
        Self::Length(Length::px(0.0))
    }
}

impl RuleInset {
    pub fn scale_px(&self, k: f32) -> Self {
        match self {
            Self::Length(l) => Self::Length(l.scale_px(k)),
            Self::OverlapJoin => Self::OverlapJoin,
        }
    }

    /// Resolve to a pixel offset against the cross-gap width `basis`, or `None`
    /// for `overlap-join`.
    pub fn resolve(&self, basis: f32) -> Option<f32> {
        match self {
            Self::Length(l) => Some(l.resolve(basis)),
            Self::OverlapJoin => None,
        }
    }

    pub fn to_css(&self, inv_zoom: f32) -> String {
        match self {
            Self::Length(l) => crate::cssom::length_scaled(l, inv_zoom),
            Self::OverlapJoin => "overlap-join".to_string(),
        }
    }
}

/// A computed color in a gap-rule color list.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct RuleColor {
    /// `None` means `currentcolor` (resolved dynamically against `ComputedStyle::color`).
    pub color: Option<Color>,
    /// Pre-formatted computed CSS string when serialized in a modern color space
    /// (e.g. `color(srgb 0.5 0 0.5)` from `color-mix()` or relative color).
    pub computed_css: Option<String>,
}

impl RuleColor {
    pub fn resolve(&self, current: Color) -> Color {
        self.color.unwrap_or(current)
    }

    pub fn to_css(&self, current: Color) -> String {
        if let Some(ref css) = self.computed_css {
            return css.clone();
        }
        crate::cssom::color(self.color.unwrap_or(current))
    }
}

/// One entry in a `<line-*-list>` or `<auto-line-*-list>`.
#[derive(Clone, Debug, PartialEq)]
pub enum RuleListEntry<T> {
    Single(T),
    Repeat(u32, Vec<T>),
    AutoRepeat(Vec<T>),
}

/// A list of rule widths, styles, or colors, possibly containing `repeat(...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct RuleList<T>(pub Vec<RuleListEntry<T>>);

impl<T: Clone> RuleList<T> {
    pub fn single(v: T) -> Self {
        Self(vec![RuleListEntry::Single(v)])
    }

    /// First concrete value in the list (for legacy single-value `column-rule-*` fields).
    pub fn first_value(&self) -> Option<&T> {
        for e in &self.0 {
            match e {
                RuleListEntry::Single(v) => return Some(v),
                RuleListEntry::Repeat(_, vs) | RuleListEntry::AutoRepeat(vs) => {
                    if let Some(v) = vs.first() {
                        return Some(v);
                    }
                }
            }
        }
        None
    }

    /// Resolve the value for each of `gap_count` gaps (CSS Gap Decorations 1 §3.2).
    pub fn resolve_for_count(&self, gap_count: usize) -> Vec<T> {
        if gap_count == 0 || self.0.is_empty() {
            return Vec::new();
        }
        let mut leading: Vec<T> = Vec::new();
        let mut auto_rep: Option<&[T]> = None;
        let mut trailing: Vec<T> = Vec::new();

        for entry in &self.0 {
            match entry {
                RuleListEntry::Single(v) => {
                    if auto_rep.is_none() {
                        leading.push(v.clone());
                    } else {
                        trailing.push(v.clone());
                    }
                }
                RuleListEntry::Repeat(count, vs) => {
                    let target = if auto_rep.is_none() { &mut leading } else { &mut trailing };
                    let cap = (*count as usize).min(gap_count.saturating_add(1));
                    for _ in 0..cap {
                        for v in vs {
                            target.push(v.clone());
                            if target.len() >= gap_count {
                                break;
                            }
                        }
                        if target.len() >= gap_count {
                            break;
                        }
                    }
                }
                RuleListEntry::AutoRepeat(vs) => {
                    auto_rep = Some(vs.as_slice());
                }
            }
        }

        let mut out = Vec::with_capacity(gap_count);
        if let Some(auto_vs) = auto_rep {
            if auto_vs.is_empty() {
                return out;
            }
            let l_take = leading.len().min(gap_count);
            out.extend_from_slice(&leading[..l_take]);
            let rem = gap_count - l_take;
            if rem > 0 {
                if rem <= trailing.len() {
                    out.extend_from_slice(&trailing[..rem]);
                } else {
                    let auto_slots = rem - trailing.len();
                    for i in 0..auto_slots {
                        out.push(auto_vs[i % auto_vs.len()].clone());
                    }
                    out.extend_from_slice(&trailing);
                }
            }
        } else if !leading.is_empty() {
            for i in 0..gap_count {
                out.push(leading[i % leading.len()].clone());
            }
        }
        out
    }

    pub fn serialize(&self, mut fmt: impl FnMut(&T) -> String) -> String {
        let mut parts = Vec::with_capacity(self.0.len());
        for entry in &self.0 {
            match entry {
                RuleListEntry::Single(v) => parts.push(fmt(v)),
                RuleListEntry::Repeat(n, vs) => {
                    let inner: Vec<String> = vs.iter().map(&mut fmt).collect();
                    parts.push(format!("repeat({n}, {})", inner.join(", ")));
                }
                RuleListEntry::AutoRepeat(vs) => {
                    let inner: Vec<String> = vs.iter().map(&mut fmt).collect();
                    parts.push(format!("repeat(auto, {})", inner.join(", ")));
                }
            }
        }
        parts.join(", ")
    }
}

/// Computed CSS Gap Decorations 1 properties stored on `ComputedStyle`.
#[derive(Clone, Debug, PartialEq)]
pub struct GapDecorations {
    pub column_rule_width: RuleList<f32>,
    pub column_rule_style: RuleList<RuleStyle>,
    pub column_rule_color: RuleList<RuleColor>,
    pub row_rule_width: RuleList<f32>,
    pub row_rule_style: RuleList<RuleStyle>,
    pub row_rule_color: RuleList<RuleColor>,
    pub column_rule_break: RuleBreak,
    pub row_rule_break: RuleBreak,
    pub column_rule_visibility_items: RuleVisibilityItems,
    pub row_rule_visibility_items: RuleVisibilityItems,
    pub rule_overlap: RuleOverlap,
    pub column_rule_inset_cap_start: RuleInset,
    pub column_rule_inset_cap_end: RuleInset,
    pub column_rule_inset_junction_start: RuleInset,
    pub column_rule_inset_junction_end: RuleInset,
    pub row_rule_inset_cap_start: RuleInset,
    pub row_rule_inset_cap_end: RuleInset,
    pub row_rule_inset_junction_start: RuleInset,
    pub row_rule_inset_junction_end: RuleInset,
}

impl Default for GapDecorations {
    fn default() -> Self {
        Self {
            column_rule_width: RuleList::single(3.0),
            column_rule_style: RuleList::single(RuleStyle::None),
            column_rule_color: RuleList::single(RuleColor::default()),
            row_rule_width: RuleList::single(3.0),
            row_rule_style: RuleList::single(RuleStyle::None),
            row_rule_color: RuleList::single(RuleColor::default()),
            column_rule_break: RuleBreak::Normal,
            row_rule_break: RuleBreak::Normal,
            column_rule_visibility_items: RuleVisibilityItems::Normal,
            row_rule_visibility_items: RuleVisibilityItems::Normal,
            rule_overlap: RuleOverlap::RowOverColumn,
            column_rule_inset_cap_start: RuleInset::default(),
            column_rule_inset_cap_end: RuleInset::default(),
            column_rule_inset_junction_start: RuleInset::default(),
            column_rule_inset_junction_end: RuleInset::default(),
            row_rule_inset_cap_start: RuleInset::default(),
            row_rule_inset_cap_end: RuleInset::default(),
            row_rule_inset_junction_start: RuleInset::default(),
            row_rule_inset_junction_end: RuleInset::default(),
        }
    }
}

impl GapDecorations {
    /// Returns `true` if any column-rule style is visible (`!= none && != hidden`).
    pub fn has_visible_column_rule(&self) -> bool {
        self.column_rule_style.0.iter().any(|e| match e {
            RuleListEntry::Single(st) => st.is_visible(),
            RuleListEntry::Repeat(_, vs) | RuleListEntry::AutoRepeat(vs) => vs.iter().any(|st| st.is_visible()),
        })
    }

    /// Returns `true` if any row-rule style is visible (`!= none && != hidden`).
    pub fn has_visible_row_rule(&self) -> bool {
        self.row_rule_style.0.iter().any(|e| match e {
            RuleListEntry::Single(st) => st.is_visible(),
            RuleListEntry::Repeat(_, vs) | RuleListEntry::AutoRepeat(vs) => vs.iter().any(|st| st.is_visible()),
        })
    }
}

// ---------------------------------------------------------------------------
// Parsing helpers
// ---------------------------------------------------------------------------

/// Split a token slice on top-level commas, trimming whitespace.
/// Returns `None` if empty or if any comma-separated item is empty.
fn split_commas<'a>(tokens: &'a [CV]) -> Option<Vec<Vec<&'a CV>>> {
    let mut parts = Vec::new();
    let mut cur = Vec::new();
    for v in tokens {
        match v {
            CV::Token(Token::Whitespace) => {}
            CV::Token(Token::Comma) => {
                if cur.is_empty() {
                    return None;
                }
                parts.push(std::mem::take(&mut cur));
            }
            _ => cur.push(v),
        }
    }
    if cur.is_empty() {
        return None;
    }
    parts.push(cur);
    Some(parts)
}

#[derive(Clone, Debug)]
enum RepeatCount<'a> {
    Auto,
    Fixed(u32, &'a CV),
}

fn parse_repeat_count<'a>(part: &[&'a CV], ctx: Option<&Ctx>) -> Option<RepeatCount<'a>> {
    if part.len() != 1 {
        return None;
    }
    let v = part[0];
    if let CV::Token(Token::Ident(s)) = v {
        if s.eq_ignore_ascii_case("auto") {
            return Some(RepeatCount::Auto);
        }
        return None;
    }
    if let CV::Token(Token::Number(n, true)) = v {
        if *n >= 1.0 && n.is_finite() {
            return Some(RepeatCount::Fixed(*n as u32, v));
        }
        return None;
    }
    if let CV::Function { name, .. } = v {
        if crate::syntax::is_math_name(name) {
            let one = std::slice::from_ref(v);
            let eval_ctx = ctx.unwrap_or(&crate::values::NO_CTX);
            if let Some(n) = parse_number(one, eval_ctx) {
                let r = n.round();
                if r >= 1.0 && r.is_finite() {
                    return Some(RepeatCount::Fixed(r as u32, v));
                }
                return None;
            }
            // If calc() couldn't be folded without ctx, validate as integer grammar.
            if ctx.is_none() && crate::syntax::matches_type("integer", &[v.clone()]) {
                return Some(RepeatCount::Fixed(1, v));
            }
        }
    }
    None
}

fn is_valid_line_width(v: &CV) -> bool {
    match v {
        CV::Token(Token::Ident(s)) => {
            matches!(s.to_ascii_lowercase().as_str(), "thin" | "medium" | "thick")
        }
        CV::Token(Token::Dimension(n, u)) => *n >= 0.0 && is_length_unit(u),
        CV::Token(Token::Number(n, _)) => *n == 0.0,
        CV::Function { name, .. } if crate::syntax::is_math_name(name) => {
            let one = std::slice::from_ref(v);
            // Must be a <length> (not percentage, not bare number).
            if let Some(l) = parse_length(one, &crate::values::NO_CTX) {
                !l.has_percentage()
            } else {
                crate::syntax::matches_type("length", &[v.clone()])
            }
        }
        _ => false,
    }
}

fn is_length_unit(u: &str) -> bool {
    matches!(
        u.to_ascii_lowercase().as_str(),
        "px" | "cm" | "mm" | "q" | "in" | "pc" | "pt"
            | "em" | "rem" | "ex" | "rex" | "cap" | "rcap" | "ch" | "rch" | "ic" | "ric" | "lh" | "rlh"
            | "vw" | "vh" | "vi" | "vb" | "vmin" | "vmax"
            | "svw" | "svh" | "svi" | "svb" | "svmin" | "svmax"
            | "lvw" | "lvh" | "lvi" | "lvb" | "lvmin" | "lvmax"
            | "dvw" | "dvh" | "dvi" | "dvb" | "dvmin" | "dvmax"
            | "cqw" | "cqh" | "cqi" | "cqb" | "cqmin" | "cqmax"
    )
}

fn is_valid_line_style(v: &CV) -> bool {
    matches!(v, CV::Token(Token::Ident(s)) if RuleStyle::parse(s).is_some())
}

fn is_valid_line_color(v: &CV) -> bool {
    if let CV::Token(Token::Ident(s)) = v {
        if s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("none") {
            return false;
        }
    }
    crate::syntax::matches_type("color", &[v.clone()])
}

fn is_valid_inset_val(v: &CV) -> bool {
    match v {
        CV::Token(Token::Ident(s)) => s.eq_ignore_ascii_case("overlap-join"),
        CV::Token(Token::Dimension(_, u)) => is_length_unit(u),
        CV::Token(Token::Percentage(_)) => true,
        CV::Token(Token::Number(n, _)) => *n == 0.0,
        CV::Function { name, .. } if crate::syntax::is_math_name(name) => {
            parse_length(std::slice::from_ref(v), &crate::values::NO_CTX).is_some()
                || crate::syntax::matches_type("length-percentage", &[v.clone()])
        }
        _ => false,
    }
}

/// Parsed single `<gap-rule>` item (specified tokens).
struct ParsedGapRule<'a> {
    width: Option<&'a CV>,
    style: Option<&'a CV>,
    color: Option<&'a CV>,
}

fn parse_gap_rule_item<'a>(toks: &[&'a CV]) -> Option<ParsedGapRule<'a>> {
    if toks.is_empty() || toks.len() > 3 {
        return None;
    }
    let mut width = None;
    let mut style = None;
    let mut color = None;
    for &v in toks {
        if is_valid_line_style(v) {
            if style.is_some() {
                return None;
            }
            style = Some(v);
        } else if is_valid_line_width(v) {
            if width.is_some() {
                return None;
            }
            width = Some(v);
        } else if is_valid_line_color(v) {
            if color.is_some() {
                return None;
            }
            color = Some(v);
        } else {
            return None;
        }
    }
    Some(ParsedGapRule { width, style, color })
}

#[derive(Clone)]
enum ParsedListItem<'a, T> {
    Single(T),
    Repeat(u32, &'a CV, Vec<T>),
    AutoRepeat(Vec<T>),
}

fn parse_list<'a, T>(
    tokens: &'a [CV],
    ctx: Option<&Ctx>,
    mut parse_one: impl FnMut(&[&'a CV]) -> Option<T>,
) -> Option<Vec<ParsedListItem<'a, T>>> {
    let parts = split_commas(tokens)?;
    let mut out = Vec::with_capacity(parts.len());
    let mut seen_auto = false;
    for part in parts {
        if part.len() == 1 {
            if let CV::Function { name, values } = part[0] {
                if name.eq_ignore_ascii_case("repeat") {
                    let inner = split_commas(values)?;
                    if inner.len() < 2 {
                        return None;
                    }
                    let count = parse_repeat_count(&inner[0], ctx)?;
                    let mut items = Vec::with_capacity(inner.len() - 1);
                    for item_part in &inner[1..] {
                        items.push(parse_one(item_part)?);
                    }
                    match count {
                        RepeatCount::Auto => {
                            if seen_auto {
                                return None;
                            }
                            seen_auto = true;
                            out.push(ParsedListItem::AutoRepeat(items));
                        }
                        RepeatCount::Fixed(n, raw_n) => {
                            out.push(ParsedListItem::Repeat(n, raw_n, items));
                        }
                    }
                    continue;
                }
            }
        }
        out.push(ParsedListItem::Single(parse_one(&part)?));
    }
    Some(out)
}

fn parse_inset_shorthand<'a>(tokens: &'a [CV]) -> Option<[&'a CV; 4]> {
    let toks = non_ws(tokens);
    if toks.is_empty() {
        return None;
    }
    let mut slash_pos = None;
    for (i, v) in toks.iter().enumerate() {
        if **v == CV::Token(Token::Delim('/')) {
            if slash_pos.is_some() {
                return None;
            }
            slash_pos = Some(i);
        }
    }
    match slash_pos {
        None => match toks.as_slice() {
            [a] if is_valid_inset_val(a) => Some([a, a, a, a]),
            [a, b] if is_valid_inset_val(a) && is_valid_inset_val(b) => Some([a, b, a, b]),
            _ => None,
        },
        Some(pos) => {
            let lhs = &toks[..pos];
            let rhs = &toks[pos + 1..];
            let (cs, ce) = match lhs {
                [a] if is_valid_inset_val(a) => (*a, *a),
                [a, b] if is_valid_inset_val(a) && is_valid_inset_val(b) => (*a, *b),
                _ => return None,
            };
            let (js, je) = match rhs {
                [a] if is_valid_inset_val(a) => (*a, *a),
                [a, b] if is_valid_inset_val(a) && is_valid_inset_val(b) => (*a, *b),
                _ => return None,
            };
            Some([cs, ce, js, je])
        }
    }
}

fn parse_inset_pair<'a>(tokens: &'a [CV]) -> Option<[&'a CV; 2]> {
    let toks = non_ws(tokens);
    match toks.as_slice() {
        [a] if is_valid_inset_val(a) => Some([a, a]),
        [a, b] if is_valid_inset_val(a) && is_valid_inset_val(b) => Some([a, b]),
        _ => None,
    }
}

fn parse_inset_single<'a>(tokens: &'a [CV]) -> Option<&'a CV> {
    let toks = non_ws(tokens);
    match toks.as_slice() {
        [a] if is_valid_inset_val(a) => Some(a),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Specified-value validation & canonical serialization
// ---------------------------------------------------------------------------

fn is_wide_kw(tokens: &[CV]) -> Option<String> {
    let toks = non_ws(tokens);
    if let [CV::Token(Token::Ident(s))] = toks.as_slice() {
        if crate::syntax::is_wide_keyword(s) {
            return Some(s.to_ascii_lowercase());
        }
    }
    None
}

fn ser_line_width_specified(v: &CV) -> String {
    if let CV::Token(Token::Ident(s)) = v {
        return s.to_ascii_lowercase();
    }
    crate::syntax::serialize(v, true)
}

fn ser_line_style_specified(v: &CV) -> String {
    if let CV::Token(Token::Ident(s)) = v {
        return s.to_ascii_lowercase();
    }
    crate::syntax::serialize(v, false)
}

fn ser_line_color_specified(v: &CV) -> String {
    if let CV::Token(Token::Ident(s)) = v {
        return s.to_ascii_lowercase();
    }
    crate::syntax::serialize(v, false)
}

fn ser_inset_specified(v: &CV) -> String {
    if let CV::Token(Token::Ident(s)) = v {
        return s.to_ascii_lowercase();
    }
    crate::syntax::serialize(v, true)
}

fn ser_repeat_count_specified(n: u32, raw_n: &CV) -> String {
    if matches!(raw_n, CV::Token(Token::Number(_, true))) {
        return n.to_string();
    }
    crate::syntax::serialize(raw_n, false)
}

fn ser_gap_rule_specified(r: &ParsedGapRule<'_>) -> String {
    let mut parts = Vec::with_capacity(3);
    if let Some(w) = r.width {
        let s = ser_line_width_specified(w);
        if s != "medium" {
            parts.push(s);
        }
    }
    if let Some(st) = r.style {
        let s = ser_line_style_specified(st);
        if s != "none" {
            parts.push(s);
        }
    }
    if let Some(c) = r.color {
        let s = ser_line_color_specified(c);
        if s != "currentcolor" {
            parts.push(s);
        }
    }
    if parts.is_empty() {
        "medium".to_string()
    } else {
        parts.join(" ")
    }
}

fn ser_parsed_list<T>(items: &[ParsedListItem<'_, T>], mut fmt: impl FnMut(&T) -> String) -> String {
    let mut parts = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ParsedListItem::Single(v) => parts.push(fmt(v)),
            ParsedListItem::Repeat(n, raw_n, vs) => {
                let inner: Vec<String> = vs.iter().map(&mut fmt).collect();
                parts.push(format!("repeat({}, {})", ser_repeat_count_specified(*n, raw_n), inner.join(", ")));
            }
            ParsedListItem::AutoRepeat(vs) => {
                let inner: Vec<String> = vs.iter().map(&mut fmt).collect();
                parts.push(format!("repeat(auto, {})", inner.join(", ")));
            }
        }
    }
    parts.join(", ")
}

/// Validate a CSS Gap Decorations 1 property value.
/// Returns `None` if `property` is not a gap decorations property.
pub fn valid(property: &str, value: &[CV]) -> Option<bool> {
    if !is_gap_property(property) {
        return None;
    }
    Some(canonical(property, value)?.is_some())
}

/// Canonical specified-value serialization for CSS Gap Decorations 1 properties.
/// Returns `None` if `property` is not a gap decorations property,
/// `Some(None)` if invalid, or `Some(Some(serialized))` if valid.
pub fn canonical(property: &str, value: &[CV]) -> Option<Option<String>> {
    if !is_gap_property(property) {
        return None;
    }
    if let Some(kw) = is_wide_kw(value) {
        return Some(Some(kw));
    }
    let res = match property {
        "column-rule-width" | "row-rule-width" | "rule-width" => {
            let list = parse_list(value, None, |part| {
                if part.len() == 1 && is_valid_line_width(part[0]) { Some(part[0]) } else { None }
            });
            list.map(|l| ser_parsed_list(&l, |v| ser_line_width_specified(v)))
        }
        "column-rule-style" | "row-rule-style" | "rule-style" => {
            let list = parse_list(value, None, |part| {
                if part.len() == 1 && is_valid_line_style(part[0]) { Some(part[0]) } else { None }
            });
            list.map(|l| ser_parsed_list(&l, |v| ser_line_style_specified(v)))
        }
        "column-rule-color" | "row-rule-color" | "rule-color" => {
            let list = parse_list(value, None, |part| {
                if part.len() == 1 && is_valid_line_color(part[0]) { Some(part[0]) } else { None }
            });
            list.map(|l| ser_parsed_list(&l, |v| ser_line_color_specified(v)))
        }
        "column-rule" | "row-rule" | "rule" => {
            let list = parse_list(value, None, parse_gap_rule_item);
            list.map(|l| ser_parsed_list(&l, ser_gap_rule_specified))
        }
        "column-rule-break" | "row-rule-break" | "rule-break" => {
            let toks = non_ws(value);
            match toks.as_slice() {
                [CV::Token(Token::Ident(s))] => RuleBreak::parse(s).map(|b| b.as_str().to_string()),
                _ => None,
            }
        }
        "column-rule-visibility-items" | "row-rule-visibility-items" | "rule-visibility-items" => {
            let toks = non_ws(value);
            match toks.as_slice() {
                [CV::Token(Token::Ident(s))] => RuleVisibilityItems::parse(s).map(|v| v.as_str().to_string()),
                _ => None,
            }
        }
        "rule-overlap" => {
            let toks = non_ws(value);
            match toks.as_slice() {
                [CV::Token(Token::Ident(s))] => RuleOverlap::parse(s).map(|o| o.as_str().to_string()),
                _ => None,
            }
        }
        "column-rule-inset-cap-start"
        | "column-rule-inset-cap-end"
        | "column-rule-inset-junction-start"
        | "column-rule-inset-junction-end"
        | "row-rule-inset-cap-start"
        | "row-rule-inset-cap-end"
        | "row-rule-inset-junction-start"
        | "row-rule-inset-junction-end"
        | "column-rule-inset-start"
        | "column-rule-inset-end"
        | "row-rule-inset-start"
        | "row-rule-inset-end"
        | "rule-inset-start"
        | "rule-inset-end" => parse_inset_single(value).map(ser_inset_specified),
        "column-rule-inset-cap"
        | "row-rule-inset-cap"
        | "rule-inset-cap"
        | "column-rule-inset-junction"
        | "row-rule-inset-junction"
        | "rule-inset-junction" => parse_inset_pair(value).map(|[a, b]| {
            let sa = ser_inset_specified(a);
            let sb = ser_inset_specified(b);
            if sa == sb { sa } else { format!("{sa} {sb}") }
        }),
        "column-rule-inset" | "row-rule-inset" | "rule-inset" => parse_inset_shorthand(value).map(|[cs, ce, js, je]| {
            let scs = ser_inset_specified(cs);
            let sce = ser_inset_specified(ce);
            let sjs = ser_inset_specified(js);
            let sje = ser_inset_specified(je);
            if scs == sce && sce == sjs && sjs == sje {
                scs
            } else {
                format!("{scs} {sce} / {sjs} {sje}")
            }
        }),
        _ => None,
    };
    Some(res)
}

// ---------------------------------------------------------------------------
// Shorthand expansion
// ---------------------------------------------------------------------------

fn build_component_list(items: &[ParsedListItem<'_, CV>]) -> Vec<CV> {
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        match item {
            ParsedListItem::Single(v) => out.push(v.clone()),
            ParsedListItem::Repeat(_, raw_n, vs) => {
                let mut args = vec![(*raw_n).clone()];
                for v in vs {
                    args.push(CV::Token(Token::Comma));
                    args.push(CV::Token(Token::Whitespace));
                    args.push(v.clone());
                }
                out.push(CV::Function { name: "repeat".into(), values: args });
            }
            ParsedListItem::AutoRepeat(vs) => {
                let mut args = vec![CV::Token(Token::Ident("auto".into()))];
                for v in vs {
                    args.push(CV::Token(Token::Comma));
                    args.push(CV::Token(Token::Whitespace));
                    args.push(v.clone());
                }
                out.push(CV::Function { name: "repeat".into(), values: args });
            }
        }
    }
    out
}

fn expand_rule_shorthand(value: &[CV]) -> Option<(Vec<CV>, Vec<CV>, Vec<CV>)> {
    let parsed = parse_list(value, None, parse_gap_rule_item)?;
    let def_w = CV::Token(Token::Ident("medium".into()));
    let def_s = CV::Token(Token::Ident("none".into()));
    let def_c = CV::Token(Token::Ident("currentcolor".into()));

    let mut widths = Vec::with_capacity(parsed.len());
    let mut styles = Vec::with_capacity(parsed.len());
    let mut colors = Vec::with_capacity(parsed.len());

    for item in parsed {
        match item {
            ParsedListItem::Single(r) => {
                widths.push(ParsedListItem::Single(r.width.cloned().unwrap_or_else(|| def_w.clone())));
                styles.push(ParsedListItem::Single(r.style.cloned().unwrap_or_else(|| def_s.clone())));
                colors.push(ParsedListItem::Single(r.color.cloned().unwrap_or_else(|| def_c.clone())));
            }
            ParsedListItem::Repeat(n, raw_n, rs) => {
                widths.push(ParsedListItem::Repeat(n, raw_n, rs.iter().map(|r| r.width.cloned().unwrap_or_else(|| def_w.clone())).collect()));
                styles.push(ParsedListItem::Repeat(n, raw_n, rs.iter().map(|r| r.style.cloned().unwrap_or_else(|| def_s.clone())).collect()));
                colors.push(ParsedListItem::Repeat(n, raw_n, rs.iter().map(|r| r.color.cloned().unwrap_or_else(|| def_c.clone())).collect()));
            }
            ParsedListItem::AutoRepeat(rs) => {
                widths.push(ParsedListItem::AutoRepeat(rs.iter().map(|r| r.width.cloned().unwrap_or_else(|| def_w.clone())).collect()));
                styles.push(ParsedListItem::AutoRepeat(rs.iter().map(|r| r.style.cloned().unwrap_or_else(|| def_s.clone())).collect()));
                colors.push(ParsedListItem::AutoRepeat(rs.iter().map(|r| r.color.cloned().unwrap_or_else(|| def_c.clone())).collect()));
            }
        }
    }
    Some((
        build_component_list(&widths),
        build_component_list(&styles),
        build_component_list(&colors),
    ))
}

/// Expand CSS Gap Decorations 1 shorthands. Returns `true` if `name` was handled.
pub fn expand(name: &str, value: &[CV], out: &mut Vec<(&'static str, Vec<CV>)>) -> bool {
    let is_global = is_wide_kw(value).is_some();
    match name {
        "column-rule" => {
            if is_global {
                for l in ["column-rule-width", "column-rule-style", "column-rule-color"] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some((w, s, c)) = expand_rule_shorthand(value) {
                out.push(("column-rule-width", w));
                out.push(("column-rule-style", s));
                out.push(("column-rule-color", c));
            }
            true
        }
        "row-rule" => {
            if is_global {
                for l in ["row-rule-width", "row-rule-style", "row-rule-color"] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some((w, s, c)) = expand_rule_shorthand(value) {
                out.push(("row-rule-width", w));
                out.push(("row-rule-style", s));
                out.push(("row-rule-color", c));
            }
            true
        }
        "rule" => {
            if is_global {
                for l in [
                    "column-rule-width", "column-rule-style", "column-rule-color",
                    "row-rule-width", "row-rule-style", "row-rule-color",
                ] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some((w, s, c)) = expand_rule_shorthand(value) {
                out.push(("column-rule-width", w.clone()));
                out.push(("column-rule-style", s.clone()));
                out.push(("column-rule-color", c.clone()));
                out.push(("row-rule-width", w));
                out.push(("row-rule-style", s));
                out.push(("row-rule-color", c));
            }
            true
        }
        "rule-width" => {
            if is_global || valid("rule-width", value) == Some(true) {
                out.push(("column-rule-width", value.to_vec()));
                out.push(("row-rule-width", value.to_vec()));
            }
            true
        }
        "rule-style" => {
            if is_global || valid("rule-style", value) == Some(true) {
                out.push(("column-rule-style", value.to_vec()));
                out.push(("row-rule-style", value.to_vec()));
            }
            true
        }
        "rule-color" => {
            if is_global || valid("rule-color", value) == Some(true) {
                out.push(("column-rule-color", value.to_vec()));
                out.push(("row-rule-color", value.to_vec()));
            }
            true
        }
        "rule-break" => {
            if is_global || valid("rule-break", value) == Some(true) {
                out.push(("column-rule-break", value.to_vec()));
                out.push(("row-rule-break", value.to_vec()));
            }
            true
        }
        "rule-visibility-items" => {
            if is_global || valid("rule-visibility-items", value) == Some(true) {
                out.push(("column-rule-visibility-items", value.to_vec()));
                out.push(("row-rule-visibility-items", value.to_vec()));
            }
            true
        }
        "column-rule-inset-cap" => {
            if is_global {
                out.push(("column-rule-inset-cap-start", value.to_vec()));
                out.push(("column-rule-inset-cap-end", value.to_vec()));
            } else if let Some([a, b]) = parse_inset_pair(value) {
                out.push(("column-rule-inset-cap-start", vec![a.clone()]));
                out.push(("column-rule-inset-cap-end", vec![b.clone()]));
            }
            true
        }
        "row-rule-inset-cap" => {
            if is_global {
                out.push(("row-rule-inset-cap-start", value.to_vec()));
                out.push(("row-rule-inset-cap-end", value.to_vec()));
            } else if let Some([a, b]) = parse_inset_pair(value) {
                out.push(("row-rule-inset-cap-start", vec![a.clone()]));
                out.push(("row-rule-inset-cap-end", vec![b.clone()]));
            }
            true
        }
        "rule-inset-cap" => {
            if is_global {
                for l in [
                    "column-rule-inset-cap-start", "column-rule-inset-cap-end",
                    "row-rule-inset-cap-start", "row-rule-inset-cap-end",
                ] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some([a, b]) = parse_inset_pair(value) {
                out.push(("column-rule-inset-cap-start", vec![a.clone()]));
                out.push(("column-rule-inset-cap-end", vec![b.clone()]));
                out.push(("row-rule-inset-cap-start", vec![a.clone()]));
                out.push(("row-rule-inset-cap-end", vec![b.clone()]));
            }
            true
        }
        "column-rule-inset-junction" => {
            if is_global {
                out.push(("column-rule-inset-junction-start", value.to_vec()));
                out.push(("column-rule-inset-junction-end", value.to_vec()));
            } else if let Some([a, b]) = parse_inset_pair(value) {
                out.push(("column-rule-inset-junction-start", vec![a.clone()]));
                out.push(("column-rule-inset-junction-end", vec![b.clone()]));
            }
            true
        }
        "row-rule-inset-junction" => {
            if is_global {
                out.push(("row-rule-inset-junction-start", value.to_vec()));
                out.push(("row-rule-inset-junction-end", value.to_vec()));
            } else if let Some([a, b]) = parse_inset_pair(value) {
                out.push(("row-rule-inset-junction-start", vec![a.clone()]));
                out.push(("row-rule-inset-junction-end", vec![b.clone()]));
            }
            true
        }
        "rule-inset-junction" => {
            if is_global {
                for l in [
                    "column-rule-inset-junction-start", "column-rule-inset-junction-end",
                    "row-rule-inset-junction-start", "row-rule-inset-junction-end",
                ] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some([a, b]) = parse_inset_pair(value) {
                out.push(("column-rule-inset-junction-start", vec![a.clone()]));
                out.push(("column-rule-inset-junction-end", vec![b.clone()]));
                out.push(("row-rule-inset-junction-start", vec![a.clone()]));
                out.push(("row-rule-inset-junction-end", vec![b.clone()]));
            }
            true
        }
        "column-rule-inset-start" => {
            if is_global {
                out.push(("column-rule-inset-cap-start", value.to_vec()));
                out.push(("column-rule-inset-junction-start", value.to_vec()));
            } else if let Some(a) = parse_inset_single(value) {
                out.push(("column-rule-inset-cap-start", vec![a.clone()]));
                out.push(("column-rule-inset-junction-start", vec![a.clone()]));
            }
            true
        }
        "column-rule-inset-end" => {
            if is_global {
                out.push(("column-rule-inset-cap-end", value.to_vec()));
                out.push(("column-rule-inset-junction-end", value.to_vec()));
            } else if let Some(a) = parse_inset_single(value) {
                out.push(("column-rule-inset-cap-end", vec![a.clone()]));
                out.push(("column-rule-inset-junction-end", vec![a.clone()]));
            }
            true
        }
        "row-rule-inset-start" => {
            if is_global {
                out.push(("row-rule-inset-cap-start", value.to_vec()));
                out.push(("row-rule-inset-junction-start", value.to_vec()));
            } else if let Some(a) = parse_inset_single(value) {
                out.push(("row-rule-inset-cap-start", vec![a.clone()]));
                out.push(("row-rule-inset-junction-start", vec![a.clone()]));
            }
            true
        }
        "row-rule-inset-end" => {
            if is_global {
                out.push(("row-rule-inset-cap-end", value.to_vec()));
                out.push(("row-rule-inset-junction-end", value.to_vec()));
            } else if let Some(a) = parse_inset_single(value) {
                out.push(("row-rule-inset-cap-end", vec![a.clone()]));
                out.push(("row-rule-inset-junction-end", vec![a.clone()]));
            }
            true
        }
        "rule-inset-start" => {
            if is_global {
                for l in [
                    "column-rule-inset-cap-start", "column-rule-inset-junction-start",
                    "row-rule-inset-cap-start", "row-rule-inset-junction-start",
                ] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some(a) = parse_inset_single(value) {
                out.push(("column-rule-inset-cap-start", vec![a.clone()]));
                out.push(("column-rule-inset-junction-start", vec![a.clone()]));
                out.push(("row-rule-inset-cap-start", vec![a.clone()]));
                out.push(("row-rule-inset-junction-start", vec![a.clone()]));
            }
            true
        }
        "rule-inset-end" => {
            if is_global {
                for l in [
                    "column-rule-inset-cap-end", "column-rule-inset-junction-end",
                    "row-rule-inset-cap-end", "row-rule-inset-junction-end",
                ] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some(a) = parse_inset_single(value) {
                out.push(("column-rule-inset-cap-end", vec![a.clone()]));
                out.push(("column-rule-inset-junction-end", vec![a.clone()]));
                out.push(("row-rule-inset-cap-end", vec![a.clone()]));
                out.push(("row-rule-inset-junction-end", vec![a.clone()]));
            }
            true
        }
        "column-rule-inset" => {
            if is_global {
                for l in [
                    "column-rule-inset-cap-start", "column-rule-inset-cap-end",
                    "column-rule-inset-junction-start", "column-rule-inset-junction-end",
                ] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some([cs, ce, js, je]) = parse_inset_shorthand(value) {
                out.push(("column-rule-inset-cap-start", vec![cs.clone()]));
                out.push(("column-rule-inset-cap-end", vec![ce.clone()]));
                out.push(("column-rule-inset-junction-start", vec![js.clone()]));
                out.push(("column-rule-inset-junction-end", vec![je.clone()]));
            }
            true
        }
        "row-rule-inset" => {
            if is_global {
                for l in [
                    "row-rule-inset-cap-start", "row-rule-inset-cap-end",
                    "row-rule-inset-junction-start", "row-rule-inset-junction-end",
                ] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some([cs, ce, js, je]) = parse_inset_shorthand(value) {
                out.push(("row-rule-inset-cap-start", vec![cs.clone()]));
                out.push(("row-rule-inset-cap-end", vec![ce.clone()]));
                out.push(("row-rule-inset-junction-start", vec![js.clone()]));
                out.push(("row-rule-inset-junction-end", vec![je.clone()]));
            }
            true
        }
        "rule-inset" => {
            if is_global {
                for l in [
                    "column-rule-inset-cap-start", "column-rule-inset-cap-end",
                    "column-rule-inset-junction-start", "column-rule-inset-junction-end",
                    "row-rule-inset-cap-start", "row-rule-inset-cap-end",
                    "row-rule-inset-junction-start", "row-rule-inset-junction-end",
                ] {
                    out.push((l, value.to_vec()));
                }
            } else if let Some([cs, ce, js, je]) = parse_inset_shorthand(value) {
                out.push(("column-rule-inset-cap-start", vec![cs.clone()]));
                out.push(("column-rule-inset-cap-end", vec![ce.clone()]));
                out.push(("column-rule-inset-junction-start", vec![js.clone()]));
                out.push(("column-rule-inset-junction-end", vec![je.clone()]));
                out.push(("row-rule-inset-cap-start", vec![cs.clone()]));
                out.push(("row-rule-inset-cap-end", vec![ce.clone()]));
                out.push(("row-rule-inset-junction-start", vec![js.clone()]));
                out.push(("row-rule-inset-junction-end", vec![je.clone()]));
            }
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Computed-value resolution
// ---------------------------------------------------------------------------

fn resolve_line_width(v: &CV, ctx: &Ctx) -> Option<f32> {
    match v {
        CV::Token(Token::Ident(s)) => match s.to_ascii_lowercase().as_str() {
            "thin" => Some(1.0 * ctx.zoom),
            "medium" => Some(3.0 * ctx.zoom),
            "thick" => Some(5.0 * ctx.zoom),
            _ => None,
        },
        _ => {
            let l = parse_length(std::slice::from_ref(v), ctx)?;
            if l.has_percentage() {
                return None;
            }
            Some(l.resolve(0.0).max(0.0))
        }
    }
}

fn resolve_line_color(v: &CV, ctx: &Ctx, current: Color, dark: bool) -> Option<RuleColor> {
    if !is_valid_line_color(v) {
        return None;
    }
    if let CV::Token(Token::Ident(s)) = v {
        if s.eq_ignore_ascii_case("currentcolor") {
            return Some(RuleColor { color: None, computed_css: None });
        }
    }
    let one = std::slice::from_ref(v);
    let cctx = crate::color::ColorCtx { ctx, current: crate::color::Rich::from_color(current), dark, accent: None };
    if let Some(rich) = crate::color::parse_rich_ctx(v, &cctx) {
        let c = rich.to_color();
        let css = crate::syntax::computed_one_color(v, ctx, current, dark);
        let std_css = crate::cssom::color(c);
        let computed_css = if css != std_css { Some(css) } else { None };
        return Some(RuleColor { color: Some(c), computed_css });
    }
    match parse_color_scheme(one, dark)? {
        ColorValue::CurrentColor => Some(RuleColor { color: None, computed_css: None }),
        ColorValue::Color(c) => Some(RuleColor { color: Some(c), computed_css: None }),
    }
}

fn resolve_width_list(tokens: &[CV], ctx: &Ctx) -> Option<RuleList<f32>> {
    let parsed = parse_list(tokens, Some(ctx), |part| {
        if part.len() == 1 { resolve_line_width(part[0], ctx) } else { None }
    })?;
    Some(RuleList(
        parsed
            .into_iter()
            .map(|item| match item {
                ParsedListItem::Single(v) => RuleListEntry::Single(v),
                ParsedListItem::Repeat(n, _, vs) => RuleListEntry::Repeat(n, vs),
                ParsedListItem::AutoRepeat(vs) => RuleListEntry::AutoRepeat(vs),
            })
            .collect(),
    ))
}

fn resolve_style_list(tokens: &[CV], ctx: &Ctx) -> Option<RuleList<RuleStyle>> {
    let parsed = parse_list(tokens, Some(ctx), |part| {
        if let [CV::Token(Token::Ident(s))] = part { RuleStyle::parse(s) } else { None }
    })?;
    Some(RuleList(
        parsed
            .into_iter()
            .map(|item| match item {
                ParsedListItem::Single(v) => RuleListEntry::Single(v),
                ParsedListItem::Repeat(n, _, vs) => RuleListEntry::Repeat(n, vs),
                ParsedListItem::AutoRepeat(vs) => RuleListEntry::AutoRepeat(vs),
            })
            .collect(),
    ))
}

fn resolve_color_list(tokens: &[CV], ctx: &Ctx, current: Color, dark: bool) -> Option<RuleList<RuleColor>> {
    let parsed = parse_list(tokens, Some(ctx), |part| {
        if part.len() == 1 { resolve_line_color(part[0], ctx, current, dark) } else { None }
    })?;
    Some(RuleList(
        parsed
            .into_iter()
            .map(|item| match item {
                ParsedListItem::Single(v) => RuleListEntry::Single(v),
                ParsedListItem::Repeat(n, _, vs) => RuleListEntry::Repeat(n, vs),
                ParsedListItem::AutoRepeat(vs) => RuleListEntry::AutoRepeat(vs),
            })
            .collect(),
    ))
}

fn resolve_inset(tokens: &[CV], ctx: &Ctx) -> Option<RuleInset> {
    let v = parse_inset_single(tokens)?;
    if let CV::Token(Token::Ident(s)) = v {
        if s.eq_ignore_ascii_case("overlap-join") {
            return Some(RuleInset::OverlapJoin);
        }
        return None;
    }
    parse_length(std::slice::from_ref(v), ctx).map(RuleInset::Length)
}

fn scale_width_list(list: &RuleList<f32>, k: f32) -> RuleList<f32> {
    RuleList(
        list.0
            .iter()
            .map(|e| match e {
                RuleListEntry::Single(w) => RuleListEntry::Single(*w * k),
                RuleListEntry::Repeat(n, vs) => RuleListEntry::Repeat(*n, vs.iter().map(|w| *w * k).collect()),
                RuleListEntry::AutoRepeat(vs) => RuleListEntry::AutoRepeat(vs.iter().map(|w| *w * k).collect()),
            })
            .collect(),
    )
}

/// Compute CSS Gap Decorations 1 properties into `s.gaps` (and sync legacy
/// `s.column_rule_width` / `s.column_rule_style` / `s.column_rule_color`).
pub fn compute(
    spec: &FastMap<&str, &[CV]>,
    s: &mut ComputedStyle,
    parent: &ComputedStyle,
    ctx: &Ctx,
    own_zoom: f32,
    dark: bool,
) {
    let any_set = LONGHANDS.iter().any(|p| spec.contains_key(p));
    if !any_set {
        s.column_rule_width = 3.0 * ctx.zoom;
        s.column_rule_style = "none";
        s.column_rule_color = None;
        return;
    }

    let mut g = GapDecorations {
        column_rule_width: RuleList::single(3.0 * ctx.zoom),
        row_rule_width: RuleList::single(3.0 * ctx.zoom),
        ..GapDecorations::default()
    };
    let pg = parent.gaps.as_deref();

    // Widths
    if let Some(raw) = spec.get("column-rule-width") {
        g.column_rule_width = match global(raw) {
            Some(Global::Inherit) => pg
                .map(|p| scale_width_list(&p.column_rule_width, own_zoom))
                .unwrap_or_else(|| RuleList::single(parent.column_rule_width * own_zoom)),
            Some(Global::Initial | Global::Unset) => RuleList::single(3.0 * ctx.zoom),
            None => resolve_width_list(raw, ctx).unwrap_or_else(|| RuleList::single(3.0 * ctx.zoom)),
        };
    }
    if let Some(raw) = spec.get("row-rule-width") {
        g.row_rule_width = match global(raw) {
            Some(Global::Inherit) => pg
                .map(|p| scale_width_list(&p.row_rule_width, own_zoom))
                .unwrap_or_else(|| RuleList::single(3.0 * ctx.zoom)),
            Some(Global::Initial | Global::Unset) => RuleList::single(3.0 * ctx.zoom),
            None => resolve_width_list(raw, ctx).unwrap_or_else(|| RuleList::single(3.0 * ctx.zoom)),
        };
    }

    // Styles
    if let Some(raw) = spec.get("column-rule-style") {
        g.column_rule_style = match global(raw) {
            Some(Global::Inherit) => pg
                .map(|p| p.column_rule_style.clone())
                .unwrap_or_else(|| RuleList::single(RuleStyle::parse(parent.column_rule_style).unwrap_or(RuleStyle::None))),
            Some(Global::Initial | Global::Unset) => RuleList::single(RuleStyle::None),
            None => resolve_style_list(raw, ctx).unwrap_or_else(|| RuleList::single(RuleStyle::None)),
        };
    }
    if let Some(raw) = spec.get("row-rule-style") {
        g.row_rule_style = match global(raw) {
            Some(Global::Inherit) => pg
                .map(|p| p.row_rule_style.clone())
                .unwrap_or_else(|| RuleList::single(RuleStyle::None)),
            Some(Global::Initial | Global::Unset) => RuleList::single(RuleStyle::None),
            None => resolve_style_list(raw, ctx).unwrap_or_else(|| RuleList::single(RuleStyle::None)),
        };
    }

    // Colors
    if let Some(raw) = spec.get("column-rule-color") {
        g.column_rule_color = match global(raw) {
            Some(Global::Inherit) => pg
                .map(|p| p.column_rule_color.clone())
                .unwrap_or_else(|| RuleList::single(RuleColor { color: parent.column_rule_color, computed_css: None })),
            Some(Global::Initial | Global::Unset) => RuleList::single(RuleColor::default()),
            None => resolve_color_list(raw, ctx, s.color, dark).unwrap_or_else(|| RuleList::single(RuleColor::default())),
        };
    }
    if let Some(raw) = spec.get("row-rule-color") {
        g.row_rule_color = match global(raw) {
            Some(Global::Inherit) => pg
                .map(|p| p.row_rule_color.clone())
                .unwrap_or_else(|| RuleList::single(RuleColor::default())),
            Some(Global::Initial | Global::Unset) => RuleList::single(RuleColor::default()),
            None => resolve_color_list(raw, ctx, s.color, dark).unwrap_or_else(|| RuleList::single(RuleColor::default())),
        };
    }

    // Break
    if let Some(raw) = spec.get("column-rule-break") {
        g.column_rule_break = match global(raw) {
            Some(Global::Inherit) => pg.map_or(RuleBreak::Normal, |p| p.column_rule_break),
            Some(Global::Initial | Global::Unset) => RuleBreak::Normal,
            None => crate::values::keyword(raw).and_then(|k| RuleBreak::parse(&k)).unwrap_or(RuleBreak::Normal),
        };
    }
    if let Some(raw) = spec.get("row-rule-break") {
        g.row_rule_break = match global(raw) {
            Some(Global::Inherit) => pg.map_or(RuleBreak::Normal, |p| p.row_rule_break),
            Some(Global::Initial | Global::Unset) => RuleBreak::Normal,
            None => crate::values::keyword(raw).and_then(|k| RuleBreak::parse(&k)).unwrap_or(RuleBreak::Normal),
        };
    }

    // Visibility items
    if let Some(raw) = spec.get("column-rule-visibility-items") {
        g.column_rule_visibility_items = match global(raw) {
            Some(Global::Inherit) => pg.map_or(RuleVisibilityItems::Normal, |p| p.column_rule_visibility_items),
            Some(Global::Initial | Global::Unset) => RuleVisibilityItems::Normal,
            None => crate::values::keyword(raw).and_then(|k| RuleVisibilityItems::parse(&k)).unwrap_or(RuleVisibilityItems::Normal),
        };
    }
    if let Some(raw) = spec.get("row-rule-visibility-items") {
        g.row_rule_visibility_items = match global(raw) {
            Some(Global::Inherit) => pg.map_or(RuleVisibilityItems::Normal, |p| p.row_rule_visibility_items),
            Some(Global::Initial | Global::Unset) => RuleVisibilityItems::Normal,
            None => crate::values::keyword(raw).and_then(|k| RuleVisibilityItems::parse(&k)).unwrap_or(RuleVisibilityItems::Normal),
        };
    }

    // Overlap
    if let Some(raw) = spec.get("rule-overlap") {
        g.rule_overlap = match global(raw) {
            Some(Global::Inherit) => pg.map_or(RuleOverlap::RowOverColumn, |p| p.rule_overlap),
            Some(Global::Initial | Global::Unset) => RuleOverlap::RowOverColumn,
            None => crate::values::keyword(raw).and_then(|k| RuleOverlap::parse(&k)).unwrap_or(RuleOverlap::RowOverColumn),
        };
    }

    // Insets
    macro_rules! compute_inset {
        ($prop:literal, $field:ident) => {
            if let Some(raw) = spec.get($prop) {
                g.$field = match global(raw) {
                    Some(Global::Inherit) => pg.map_or_else(RuleInset::default, |p| p.$field.scale_px(own_zoom)),
                    Some(Global::Initial | Global::Unset) => RuleInset::default(),
                    None => resolve_inset(raw, ctx).unwrap_or_default(),
                };
            }
        };
    }
    compute_inset!("column-rule-inset-cap-start", column_rule_inset_cap_start);
    compute_inset!("column-rule-inset-cap-end", column_rule_inset_cap_end);
    compute_inset!("column-rule-inset-junction-start", column_rule_inset_junction_start);
    compute_inset!("column-rule-inset-junction-end", column_rule_inset_junction_end);
    compute_inset!("row-rule-inset-cap-start", row_rule_inset_cap_start);
    compute_inset!("row-rule-inset-cap-end", row_rule_inset_cap_end);
    compute_inset!("row-rule-inset-junction-start", row_rule_inset_junction_start);
    compute_inset!("row-rule-inset-junction-end", row_rule_inset_junction_end);

    // Sync legacy single-value `column-rule-*` fields on ComputedStyle.
    s.column_rule_width = g.column_rule_width.first_value().copied().unwrap_or(3.0 * ctx.zoom);
    s.column_rule_style = g.column_rule_style.first_value().copied().unwrap_or(RuleStyle::None).as_str();
    s.column_rule_color = g.column_rule_color.first_value().and_then(|c| c.color);
    s.gaps = Some(Arc::new(g));
}

// ---------------------------------------------------------------------------
// Computed-value CSSOM serialization (`getComputedStyle`)
// ---------------------------------------------------------------------------

fn ser_rule_shorthand_computed(
    widths: &RuleList<f32>,
    styles: &RuleList<RuleStyle>,
    colors: &RuleList<RuleColor>,
    current: Color,
    inv_zoom: f32,
) -> String {
    if widths.0.len() != styles.0.len() || widths.0.len() != colors.0.len() {
        return String::new();
    }
    let fmt_triple = |w: f32, st: RuleStyle, c: &RuleColor| -> String {
        if st == RuleStyle::None {
            format!("{} {}", crate::cssom::px(w * inv_zoom), c.to_css(current))
        } else {
            format!("{} {} {}", crate::cssom::px(w * inv_zoom), st.as_str(), c.to_css(current))
        }
    };
    let mut parts = Vec::with_capacity(widths.0.len());
    for ((we, se), ce) in widths.0.iter().zip(&styles.0).zip(&colors.0) {
        match (we, se, ce) {
            (RuleListEntry::Single(w), RuleListEntry::Single(st), RuleListEntry::Single(c)) => {
                parts.push(fmt_triple(*w, *st, c));
            }
            (RuleListEntry::Repeat(nw, ws), RuleListEntry::Repeat(ns, ss), RuleListEntry::Repeat(nc, cs))
                if nw == ns && nw == nc && ws.len() == ss.len() && ws.len() == cs.len() =>
            {
                let inner: Vec<String> = ws
                    .iter()
                    .zip(ss)
                    .zip(cs)
                    .map(|((w, st), c)| fmt_triple(*w, *st, c))
                    .collect();
                parts.push(format!("repeat({nw}, {})", inner.join(", ")));
            }
            (RuleListEntry::AutoRepeat(ws), RuleListEntry::AutoRepeat(ss), RuleListEntry::AutoRepeat(cs))
                if ws.len() == ss.len() && ws.len() == cs.len() =>
            {
                let inner: Vec<String> = ws
                    .iter()
                    .zip(ss)
                    .zip(cs)
                    .map(|((w, st), c)| fmt_triple(*w, *st, c))
                    .collect();
                parts.push(format!("repeat(auto, {})", inner.join(", ")));
            }
            _ => return String::new(),
        }
    }
    parts.join(", ")
}

fn ser_inset_4_computed(cs: &RuleInset, ce: &RuleInset, js: &RuleInset, je: &RuleInset, inv_zoom: f32) -> String {
    let scs = cs.to_css(inv_zoom);
    let sce = ce.to_css(inv_zoom);
    let sjs = js.to_css(inv_zoom);
    let sje = je.to_css(inv_zoom);
    if scs == sce && sce == sjs && sjs == sje {
        scs
    } else {
        format!("{scs} {sce} / {sjs} {sje}")
    }
}

fn ser_inset_2_computed(a: &RuleInset, b: &RuleInset, inv_zoom: f32) -> String {
    let sa = a.to_css(inv_zoom);
    let sb = b.to_css(inv_zoom);
    if sa == sb { sa } else { format!("{sa} {sb}") }
}

fn ser_inset_eq_computed(a: &RuleInset, b: &RuleInset, inv_zoom: f32) -> String {
    let sa = a.to_css(inv_zoom);
    let sb = b.to_css(inv_zoom);
    if sa == sb { sa } else { String::new() }
}

/// Serialize any CSS Gap Decorations 1 property from `ComputedStyle`.
/// Returns `None` if `property` is not a gap decorations property.
pub fn css_value(s: &ComputedStyle, property: &str) -> Option<String> {
    if !is_gap_property(property) {
        return None;
    }
    let inv_zoom = if s.zoom != 0.0 { 1.0 / s.zoom } else { 1.0 };
    let default_g;
    let g: &GapDecorations = match s.gaps.as_deref() {
        Some(g) => g,
        None => {
            default_g = GapDecorations {
                column_rule_width: RuleList::single(s.column_rule_width),
                column_rule_style: RuleList::single(RuleStyle::parse(s.column_rule_style).unwrap_or(RuleStyle::None)),
                column_rule_color: RuleList::single(RuleColor { color: s.column_rule_color, computed_css: None }),
                row_rule_width: RuleList::single(3.0 * s.zoom),
                ..GapDecorations::default()
            };
            &default_g
        }
    };

    let out = match property {
        "column-rule-width" => g.column_rule_width.serialize(|w| crate::cssom::px(*w * inv_zoom)),
        "row-rule-width" => g.row_rule_width.serialize(|w| crate::cssom::px(*w * inv_zoom)),
        "rule-width" => {
            let c = g.column_rule_width.serialize(|w| crate::cssom::px(*w * inv_zoom));
            let r = g.row_rule_width.serialize(|w| crate::cssom::px(*w * inv_zoom));
            if c == r { c } else { String::new() }
        }
        "column-rule-style" => g.column_rule_style.serialize(|st| st.as_str().to_string()),
        "row-rule-style" => g.row_rule_style.serialize(|st| st.as_str().to_string()),
        "rule-style" => {
            let c = g.column_rule_style.serialize(|st| st.as_str().to_string());
            let r = g.row_rule_style.serialize(|st| st.as_str().to_string());
            if c == r { c } else { String::new() }
        }
        "column-rule-color" => g.column_rule_color.serialize(|c| c.to_css(s.color)),
        "row-rule-color" => g.row_rule_color.serialize(|c| c.to_css(s.color)),
        "rule-color" => {
            let c = g.column_rule_color.serialize(|c| c.to_css(s.color));
            let r = g.row_rule_color.serialize(|c| c.to_css(s.color));
            if c == r { c } else { String::new() }
        }
        "column-rule" => ser_rule_shorthand_computed(
            &g.column_rule_width,
            &g.column_rule_style,
            &g.column_rule_color,
            s.color,
            inv_zoom,
        ),
        "row-rule" => ser_rule_shorthand_computed(
            &g.row_rule_width,
            &g.row_rule_style,
            &g.row_rule_color,
            s.color,
            inv_zoom,
        ),
        "rule" => {
            let c = ser_rule_shorthand_computed(
                &g.column_rule_width,
                &g.column_rule_style,
                &g.column_rule_color,
                s.color,
                inv_zoom,
            );
            let r = ser_rule_shorthand_computed(
                &g.row_rule_width,
                &g.row_rule_style,
                &g.row_rule_color,
                s.color,
                inv_zoom,
            );
            if !c.is_empty() && c == r { c } else { String::new() }
        }
        "column-rule-break" => g.column_rule_break.as_str().to_string(),
        "row-rule-break" => g.row_rule_break.as_str().to_string(),
        "rule-break" => {
            if g.column_rule_break == g.row_rule_break {
                g.column_rule_break.as_str().to_string()
            } else {
                String::new()
            }
        }
        "column-rule-visibility-items" => g.column_rule_visibility_items.as_str().to_string(),
        "row-rule-visibility-items" => g.row_rule_visibility_items.as_str().to_string(),
        "rule-visibility-items" => {
            if g.column_rule_visibility_items == g.row_rule_visibility_items {
                g.column_rule_visibility_items.as_str().to_string()
            } else {
                String::new()
            }
        }
        "rule-overlap" => g.rule_overlap.as_str().to_string(),
        "column-rule-inset-cap-start" => g.column_rule_inset_cap_start.to_css(inv_zoom),
        "column-rule-inset-cap-end" => g.column_rule_inset_cap_end.to_css(inv_zoom),
        "column-rule-inset-junction-start" => g.column_rule_inset_junction_start.to_css(inv_zoom),
        "column-rule-inset-junction-end" => g.column_rule_inset_junction_end.to_css(inv_zoom),
        "row-rule-inset-cap-start" => g.row_rule_inset_cap_start.to_css(inv_zoom),
        "row-rule-inset-cap-end" => g.row_rule_inset_cap_end.to_css(inv_zoom),
        "row-rule-inset-junction-start" => g.row_rule_inset_junction_start.to_css(inv_zoom),
        "row-rule-inset-junction-end" => g.row_rule_inset_junction_end.to_css(inv_zoom),
        "column-rule-inset-cap" => {
            ser_inset_2_computed(&g.column_rule_inset_cap_start, &g.column_rule_inset_cap_end, inv_zoom)
        }
        "row-rule-inset-cap" => {
            ser_inset_2_computed(&g.row_rule_inset_cap_start, &g.row_rule_inset_cap_end, inv_zoom)
        }
        "rule-inset-cap" => {
            let c = ser_inset_2_computed(&g.column_rule_inset_cap_start, &g.column_rule_inset_cap_end, inv_zoom);
            let r = ser_inset_2_computed(&g.row_rule_inset_cap_start, &g.row_rule_inset_cap_end, inv_zoom);
            if c == r { c } else { String::new() }
        }
        "column-rule-inset-junction" => {
            ser_inset_2_computed(&g.column_rule_inset_junction_start, &g.column_rule_inset_junction_end, inv_zoom)
        }
        "row-rule-inset-junction" => {
            ser_inset_2_computed(&g.row_rule_inset_junction_start, &g.row_rule_inset_junction_end, inv_zoom)
        }
        "rule-inset-junction" => {
            let c = ser_inset_2_computed(&g.column_rule_inset_junction_start, &g.column_rule_inset_junction_end, inv_zoom);
            let r = ser_inset_2_computed(&g.row_rule_inset_junction_start, &g.row_rule_inset_junction_end, inv_zoom);
            if c == r { c } else { String::new() }
        }
        "column-rule-inset-start" => {
            ser_inset_eq_computed(&g.column_rule_inset_cap_start, &g.column_rule_inset_junction_start, inv_zoom)
        }
        "column-rule-inset-end" => {
            ser_inset_eq_computed(&g.column_rule_inset_cap_end, &g.column_rule_inset_junction_end, inv_zoom)
        }
        "row-rule-inset-start" => {
            ser_inset_eq_computed(&g.row_rule_inset_cap_start, &g.row_rule_inset_junction_start, inv_zoom)
        }
        "row-rule-inset-end" => {
            ser_inset_eq_computed(&g.row_rule_inset_cap_end, &g.row_rule_inset_junction_end, inv_zoom)
        }
        "rule-inset-start" => {
            let c = ser_inset_eq_computed(&g.column_rule_inset_cap_start, &g.column_rule_inset_junction_start, inv_zoom);
            let r = ser_inset_eq_computed(&g.row_rule_inset_cap_start, &g.row_rule_inset_junction_start, inv_zoom);
            if !c.is_empty() && c == r { c } else { String::new() }
        }
        "rule-inset-end" => {
            let c = ser_inset_eq_computed(&g.column_rule_inset_cap_end, &g.column_rule_inset_junction_end, inv_zoom);
            let r = ser_inset_eq_computed(&g.row_rule_inset_cap_end, &g.row_rule_inset_junction_end, inv_zoom);
            if !c.is_empty() && c == r { c } else { String::new() }
        }
        "column-rule-inset" => ser_inset_4_computed(
            &g.column_rule_inset_cap_start,
            &g.column_rule_inset_cap_end,
            &g.column_rule_inset_junction_start,
            &g.column_rule_inset_junction_end,
            inv_zoom,
        ),
        "row-rule-inset" => ser_inset_4_computed(
            &g.row_rule_inset_cap_start,
            &g.row_rule_inset_cap_end,
            &g.row_rule_inset_junction_start,
            &g.row_rule_inset_junction_end,
            inv_zoom,
        ),
        "rule-inset" => {
            let c = ser_inset_4_computed(
                &g.column_rule_inset_cap_start,
                &g.column_rule_inset_cap_end,
                &g.column_rule_inset_junction_start,
                &g.column_rule_inset_junction_end,
                inv_zoom,
            );
            let r = ser_inset_4_computed(
                &g.row_rule_inset_cap_start,
                &g.row_rule_inset_cap_end,
                &g.row_rule_inset_junction_start,
                &g.row_rule_inset_junction_end,
                inv_zoom,
            );
            if c == r { c } else { String::new() }
        }
        _ => return None,
    };
    Some(out)
}

/// Direct computed-value serialization for `syntax::computed_with_scheme`.
pub fn computed(property: &str, value: &[CV], ctx: &Ctx, current: Color, dark: bool) -> Option<Option<String>> {
    if !is_gap_property(property) {
        return None;
    }
    if let Some(kw) = is_wide_kw(value) {
        return Some(Some(kw));
    }
    let inv_zoom = if ctx.zoom != 0.0 { 1.0 / ctx.zoom } else { 1.0 };
    let res = match property {
        "column-rule-width" | "row-rule-width" | "rule-width" => {
            resolve_width_list(value, ctx).map(|l| l.serialize(|w| crate::cssom::px(*w * inv_zoom)))
        }
        "column-rule-style" | "row-rule-style" | "rule-style" => {
            resolve_style_list(value, ctx).map(|l| l.serialize(|st| st.as_str().to_string()))
        }
        "column-rule-color" | "row-rule-color" | "rule-color" => {
            resolve_color_list(value, ctx, current, dark).map(|l| l.serialize(|c| c.to_css(current)))
        }
        "column-rule" | "row-rule" | "rule" => {
            let (w_toks, s_toks, c_toks) = match expand_rule_shorthand(value) {
                Some(x) => x,
                None => return Some(None),
            };
            let w = resolve_width_list(&w_toks, ctx);
            let st = resolve_style_list(&s_toks, ctx);
            let c = resolve_color_list(&c_toks, ctx, current, dark);
            match (w, st, c) {
                (Some(w), Some(st), Some(c)) => Some(ser_rule_shorthand_computed(&w, &st, &c, current, inv_zoom)),
                _ => None,
            }
        }
        "column-rule-break" | "row-rule-break" | "rule-break"
        | "column-rule-visibility-items" | "row-rule-visibility-items" | "rule-visibility-items"
        | "rule-overlap" => canonical(property, value)?,
        "column-rule-inset-cap-start"
        | "column-rule-inset-cap-end"
        | "column-rule-inset-junction-start"
        | "column-rule-inset-junction-end"
        | "row-rule-inset-cap-start"
        | "row-rule-inset-cap-end"
        | "row-rule-inset-junction-start"
        | "row-rule-inset-junction-end"
        | "column-rule-inset-start"
        | "column-rule-inset-end"
        | "row-rule-inset-start"
        | "row-rule-inset-end"
        | "rule-inset-start"
        | "rule-inset-end" => resolve_inset(value, ctx).map(|i| i.to_css(inv_zoom)),
        "column-rule-inset-cap"
        | "row-rule-inset-cap"
        | "rule-inset-cap"
        | "column-rule-inset-junction"
        | "row-rule-inset-junction"
        | "rule-inset-junction" => parse_inset_pair(value).and_then(|[a, b]| {
            let ra = resolve_inset(std::slice::from_ref(a), ctx)?;
            let rb = resolve_inset(std::slice::from_ref(b), ctx)?;
            Some(ser_inset_2_computed(&ra, &rb, inv_zoom))
        }),
        "column-rule-inset" | "row-rule-inset" | "rule-inset" => parse_inset_shorthand(value).and_then(|[cs, ce, js, je]| {
            let rcs = resolve_inset(std::slice::from_ref(cs), ctx)?;
            let rce = resolve_inset(std::slice::from_ref(ce), ctx)?;
            let rjs = resolve_inset(std::slice::from_ref(js), ctx)?;
            let rje = resolve_inset(std::slice::from_ref(je), ctx)?;
            Some(ser_inset_4_computed(&rcs, &rce, &rjs, &rje, inv_zoom))
        }),
        _ => None,
    };
    Some(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(prop: &str, val: &str) -> bool {
        let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
        decls.first().is_some_and(|d| valid(prop, &d.value) == Some(true))
    }

    fn canon(prop: &str, val: &str) -> Option<String> {
        let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
        decls.first().and_then(|d| canonical(prop, &d.value).flatten())
    }

    fn comp(prop: &str, val: &str) -> Option<String> {
        let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
        let ctx = Ctx { font_size: 40.0, root_font_size: 16.0, ..crate::values::NO_CTX };
        let lime = Color { r: 0, g: 255, b: 0, a: 255 };
        decls.first().and_then(|d| computed(prop, &d.value, &ctx, lime, false).flatten())
    }

    #[test]
    fn width_parsing_and_computed() {
        assert!(ok("column-rule-width", "10px"));
        assert!(ok("column-rule-width", "10px, 15px, 20px"));
        assert!(ok("row-rule-width", "repeat(4, thin)"));
        assert!(ok("rule-width", "repeat(auto, 10px, 20px), repeat(3, medium)"));
        assert!(!ok("column-rule-width", "auto"));
        assert!(!ok("column-rule-width", "thin medium thick"));
        assert!(!ok("column-rule-width", "repeat(0, 10px)"));
        assert!(!ok("column-rule-width", "repeat(-1, 10px)"));
        assert!(!ok("column-rule-width", "repeat(auto, 10px), repeat(auto, 20px)"));
        assert!(!ok("column-rule-width", "repeat(2, -20px)"));
        assert!(!ok("column-rule-width", "30%"));

        assert_eq!(comp("column-rule-width", "calc(10px + 0.5em)").as_deref(), Some("30px"));
        assert_eq!(comp("column-rule-width", "calc(10px - 0.5em)").as_deref(), Some("0px"));
        assert_eq!(comp("row-rule-width", "repeat(calc(5 + 3), 10px)").as_deref(), Some("repeat(8, 10px)"));
        assert_eq!(
            comp("rule-width", "repeat(auto, min(5px, 10px)), repeat(5, 10px), calc(10px + 0.5em)").as_deref(),
            Some("repeat(auto, 5px), repeat(5, 10px), 30px")
        );
    }

    #[test]
    fn style_and_color_parsing() {
        assert!(ok("column-rule-style", "dotted, dashed, solid"));
        assert!(ok("row-rule-style", "repeat(auto, dotted, solid, inset)"));
        assert!(!ok("rule-style", "dashed dotted solid"));
        assert!(!ok("rule-style", "auto"));

        assert!(ok("column-rule-color", "red, green, blue"));
        assert!(ok("row-rule-color", "repeat(auto, red, green), blue"));
        assert!(!ok("rule-color", "red blue green"));
        assert!(!ok("rule-color", "repeat(auto, red), repeat(auto, blue)"));

        assert_eq!(comp("column-rule-color", "currentcolor").as_deref(), Some("rgb(0, 255, 0)"));
        assert_eq!(comp("row-rule-color", "repeat(calc(5 + 3), red)").as_deref(), Some("repeat(8, rgb(255, 0, 0))"));
    }

    #[test]
    fn rule_shorthand_parsing_and_expansion() {
        assert_eq!(canon("column-rule", "solid 10px rgb(0, 0, 255)").as_deref(), Some("10px solid rgb(0, 0, 255)"));
        assert_eq!(canon("column-rule", "double").as_deref(), Some("double"));
        assert_eq!(canon("column-rule", "blue 6px").as_deref(), Some("6px blue"));
        assert_eq!(canon("column-rule", "currentcolor hidden medium").as_deref(), Some("hidden"));
        assert_eq!(canon("column-rule", "currentcolor none medium").as_deref(), Some("medium"));
        assert!(!ok("rule", "red 5px solid red"));
        assert!(!ok("rule", "repeat(auto, )"));
        assert!(!ok("rule", "repeat()"));

        assert_eq!(comp("rule", "dotted").as_deref(), Some("3px dotted rgb(0, 255, 0)"));
        assert_eq!(comp("column-rule", "10px").as_deref(), Some("10px rgb(0, 255, 0)"));
        assert_eq!(comp("column-rule", "0px none rgb(255, 0, 255)").as_deref(), Some("0px rgb(255, 0, 255)"));
        assert_eq!(
            comp("column-rule", "repeat(auto, 5px solid rgb(0, 0, 255))").as_deref(),
            Some("repeat(auto, 5px solid rgb(0, 0, 255))")
        );
    }

    #[test]
    fn inset_and_break_and_visibility_and_overlap() {
        assert_eq!(canon("rule-inset", "0").as_deref(), Some("0px"));
        assert_eq!(canon("rule-inset", "10px 20px").as_deref(), Some("10px 20px / 10px 20px"));
        assert_eq!(canon("rule-inset", "10px 20px / -5px").as_deref(), Some("10px 20px / -5px -5px"));
        assert_eq!(canon("rule-inset", "10px / 20px 30px").as_deref(), Some("10px 10px / 20px 30px"));
        assert_eq!(canon("rule-inset", "overlap-join").as_deref(), Some("overlap-join"));
        assert!(!ok("rule-inset", "auto"));
        assert!(!ok("rule-inset", "10px / 20px / 30px"));
        assert!(!ok("rule-inset", "/ 10px"));
        assert!(!ok("rule-inset", "overlap-join 10px 20px"));

        assert_eq!(comp("column-rule-inset", "5% 10% / 15%").as_deref(), Some("5% 10% / 15% 15%"));
        assert_eq!(comp("rule-inset-cap", "10px 10px").as_deref(), Some("10px"));
        assert_eq!(comp("rule-inset-cap", "-20px 10px").as_deref(), Some("-20px 10px"));

        assert!(ok("rule-break", "none"));
        assert!(ok("rule-break", "normal"));
        assert!(ok("rule-break", "intersection"));
        assert!(!ok("rule-break", "auto"));

        assert!(ok("rule-visibility-items", "all"));
        assert!(ok("rule-visibility-items", "around"));
        assert!(ok("rule-visibility-items", "between"));
        assert!(ok("rule-visibility-items", "normal"));
        assert!(!ok("rule-visibility-items", "none"));

        assert!(ok("rule-overlap", "row-over-column"));
        assert!(ok("rule-overlap", "column-over-row"));
        assert!(!ok("rule-overlap", "auto"));
    }

    #[test]
    fn rule_list_resolution_auto_repeat() {
        // 2px, repeat(auto, 5px, 2px), repeat(2, 10px) across 5 gaps
        let list = RuleList(vec![
            RuleListEntry::Single(2.0),
            RuleListEntry::AutoRepeat(vec![5.0, 2.0]),
            RuleListEntry::Repeat(2, vec![10.0]),
        ]);
        assert_eq!(list.resolve_for_count(5), vec![2.0, 5.0, 2.0, 10.0, 10.0]);
        assert_eq!(list.resolve_for_count(7), vec![2.0, 5.0, 2.0, 5.0, 2.0, 10.0, 10.0]);
        assert_eq!(list.resolve_for_count(2), vec![2.0, 10.0]);
    }
}
