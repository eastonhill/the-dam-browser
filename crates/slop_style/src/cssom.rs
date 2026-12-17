//! Computed values as CSS text, for `getComputedStyle` (CSSOM, section 9).

use crate::values::{Color, Length};
use crate::{Align, BoxDecorationBreak, ComputedStyle, ContentAlign, Justify, JustifyRef, LineHeight, Size, TextOrientation, VerticalAlign};

/// `InlineBlock` → `inline-block`, for keyword enums.
fn keyword(v: &impl std::fmt::Debug) -> String {
    let name = format!("{v:?}");
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn number(n: f32) -> String {
    let r = (n * 1000.0).round() / 1000.0;
    if r == r.trunc() { format!("{}", r as i64) } else { format!("{r}") }
}

pub(crate) fn px(n: f32) -> String {
    format!("{}px", number(n))
}

pub(crate) fn format_alpha(a: u8) -> String {
    for places in [2, 3] {
        let f = 10f64.powi(places);
        let v = (a as f64 / 255.0 * f).round() / f;
        if (v * 255.0).round() as u8 == a {
            return number(v as f32);
        }
    }
    number(a as f32 / 255.0)
}

pub(crate) fn color(c: Color) -> String {
    if c.a == 255 {
        format!("rgb({}, {}, {})", c.r, c.g, c.b)
    } else {
        format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, format_alpha(c.a))
    }
}

pub(crate) fn length_scaled(l: &Length, inv_zoom: f32) -> String {
    match l {
        Length::Lin(lin) if !lin.has_pct && lin.pct == 0.0 => px(lin.px * inv_zoom),
        Length::Lin(lin) if lin.px == 0.0 => format!("{}%", number(lin.pct)),
        Length::Lin(lin) if lin.px < 0.0 => format!("calc({}% - {})", number(lin.pct), px(-lin.px * inv_zoom)),
        Length::Lin(lin) => format!("calc({}% + {})", number(lin.pct), px(lin.px * inv_zoom)),
        // min()/max()/clamp() with percentages: resolved at layout time.
        _ => px(l.resolve(0.0) * inv_zoom),
    }
}

fn size_scaled(s: &Size, inv_zoom: f32) -> String {
    match s {
        Size::Auto => "auto".into(),
        Size::Len(l) => length_scaled(l, inv_zoom),
    }
}

const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];

/// CSSOM §2.1 identifier serialization: escape characters not valid unescaped in
/// a CSS identifier.
pub fn escape_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let code = c as u32;
        if code == 0 {
            out.push('\u{FFFD}');
        } else if (0x01..=0x1F).contains(&code)
            || code == 0x7F
            || (i == 0 && c.is_ascii_digit())
            || (i == 1 && chars[0] == '-' && c.is_ascii_digit())
        {
            out.push_str(&format!("\\{code:x} "));
        } else if i == 0 && c == '-' && chars.len() == 1 {
            out.push_str("\\-");
        } else if code >= 0x80 || c == '-' || c == '_' || c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            out.push('\\');
            out.push(c);
        }
    }
    out
}

/// CSS Syntax 3 §9: whether two adjacent component values require a `/**/`
/// comment between them so re-tokenizing produces the same token stream.
fn needs_comment_between(prev: &slop_css::ComponentValue, next: &slop_css::ComponentValue) -> bool {
    use slop_css::{ComponentValue as CV, Token};
    let next_is_ident_like = matches!(
        next,
        CV::Token(Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl) | CV::Function { .. }
    );
    let next_is_numeric = matches!(next, CV::Token(Token::Number(..) | Token::Percentage(_) | Token::Dimension(..)));
    match prev {
        CV::Token(Token::Ident(_)) => {
            next_is_ident_like
                || next_is_numeric
                || matches!(next, CV::Token(Token::Delim('-') | Token::Cdc | Token::LParen) | CV::Block { open: '(', .. })
        }
        CV::Token(Token::AtKeyword(_) | Token::Hash(..) | Token::Dimension(..)) => {
            next_is_ident_like || next_is_numeric || matches!(next, CV::Token(Token::Delim('-') | Token::Cdc))
        }
        CV::Token(Token::Delim('#' | '-')) => {
            next_is_ident_like || next_is_numeric || matches!(next, CV::Token(Token::Delim('-')))
        }
        CV::Token(Token::Number(..)) => {
            next_is_ident_like || next_is_numeric || matches!(next, CV::Token(Token::Delim('%')))
        }
        CV::Token(Token::Delim('@')) => {
            next_is_ident_like || matches!(next, CV::Token(Token::Delim('-')))
        }
        CV::Token(Token::Delim('.' | '+')) => next_is_numeric,
        CV::Token(Token::Delim('/')) => matches!(next, CV::Token(Token::Delim('*'))),
        _ => false,
    }
}

/// Serialize a custom property's component values per CSS Syntax 3 §9,
/// inserting `/**/` between consecutive tokens that would otherwise merge
/// when re-parsed.
pub fn serialize_custom_values(values: &[slop_css::ComponentValue]) -> String {
    use slop_css::{ComponentValue as CV, Token};
    let mut out = String::new();
    for (i, v) in values.iter().enumerate() {
        if i > 0 && needs_comment_between(&values[i - 1], v) {
            out.push_str("/**/");
        }
        match v {
            CV::Token(Token::Url(s)) => {
                out.push_str("url(");
                out.push_str(s);
                out.push(')');
            }
            CV::Function { name, values } => {
                out.push_str(&escape_ident(name));
                out.push('(');
                out.push_str(&serialize_custom_values(values));
                out.push(')');
            }
            CV::Block { open, values } => {
                let close = match open {
                    '(' => ')',
                    '[' => ']',
                    _ => '}',
                };
                out.push(*open);
                out.push_str(&serialize_custom_values(values));
                out.push(close);
            }
            other => out.push_str(&crate::syntax::serialize_custom(other)),
        }
    }
    out
}

/// The computed value of `property` (lower-case, hyphenated), or `None` for
/// a property we do not keep.
pub fn css_value(s: &ComputedStyle, property: &str) -> Option<String> {
    // A custom property computes to its tokens as written, with var()
    // substituted (CSS Variables 1 section 2).
    if property.starts_with("--") {
        return s.custom.get(property).map(|v| serialize_custom_values(v).trim().to_string());
    }
    let rtl = s.direction.is_rtl();
    let wm = s.writing_mode;
    // Map logical longhands to their physical counterpart for this element's
    // direction and writing-mode (CSS Logical Properties 1 §4).
    let property = crate::props::physical(property, rtl, wm).unwrap_or(property);
    let property = if property == "font-width" { "font-stretch" } else { property };
    // CSS Anchor Positioning: kept as computed text when the cascade set them.
    if crate::anchor::TEXT_PROPERTIES.contains(&property) {
        if let Some((_, t)) = s.anchor.as_ref().and_then(|a| a.texts.iter().find(|(n, _)| *n == property)) {
            return Some(t.to_string());
        }
    }
    // CSS Gap Decorations Level 1.
    if let Some(v) = crate::gaps::css_value(s, property) {
        return Some(v);
    }
    // CSS Borders Level 4: corner-shape.
    if let Some(v) = crate::corner_shape::css_value(s, property, rtl, wm) {
        return Some(v);
    }
    // CSS Animations 2: `animation-duration: auto` resolves to `0s` when `animation-timeline` is the single value `auto`.
    if property == "animation-duration" {
        let raw = s.extra_computed_value("animation-duration").unwrap_or("auto");
        let tl = s.extra_computed_value("animation-timeline").unwrap_or("auto");
        if tl == "auto" {
            let resolved = raw
                .split(',')
                .map(|part| {
                    let t = part.trim();
                    if t.eq_ignore_ascii_case("auto") { "0s" } else { t }
                })
                .collect::<Vec<_>>()
                .join(", ");
            return Some(resolved);
        }
        return Some(raw.to_string());
    }
    if property == "animation" {
        let split_csv = |val: &str| -> Vec<String> { val.split(',').map(|p| p.trim().to_string()).collect() };
        let names = split_csv(s.extra_computed_value("animation-name").unwrap_or("none"));
        let tl = s.extra_computed_value("animation-timeline").unwrap_or("auto");
        let durs: Vec<String> = split_csv(s.extra_computed_value("animation-duration").unwrap_or("auto"))
            .into_iter()
            .map(|d| if tl == "auto" && d.eq_ignore_ascii_case("auto") { "0s".into() } else { d })
            .collect();
        let eases = split_csv(s.extra_computed_value("animation-timing-function").unwrap_or("ease"));
        let delays = split_csv(s.extra_computed_value("animation-delay").unwrap_or("0s"));
        let iters = split_csv(s.extra_computed_value("animation-iteration-count").unwrap_or("1"));
        let dirs = split_csv(s.extra_computed_value("animation-direction").unwrap_or("normal"));
        let fills = split_csv(s.extra_computed_value("animation-fill-mode").unwrap_or("none"));
        let states = split_csv(s.extra_computed_value("animation-play-state").unwrap_or("running"));
        let mut layers = Vec::with_capacity(names.len());
        for (i, nm) in names.iter().enumerate() {
            let dur = &durs[i % durs.len()];
            let ease = &eases[i % eases.len()];
            let delay = &delays[i % delays.len()];
            let iter = &iters[i % iters.len()];
            let dir = &dirs[i % dirs.len()];
            let fill = &fills[i % fills.len()];
            let state = &states[i % states.len()];
            let mut out = Vec::new();
            let delay_nz = delay != "0s";
            let dur_nz = dur != "0s" && dur != "auto";
            if dur_nz || delay_nz {
                out.push(dur.clone());
            }
            if ease != "ease" {
                out.push(ease.clone());
            }
            if delay_nz {
                out.push(delay.clone());
            }
            if iter != "1" {
                out.push(iter.clone());
            }
            if dir != "normal" {
                out.push(dir.clone());
            }
            if fill != "none" {
                out.push(fill.clone());
            }
            if state != "running" {
                out.push(state.clone());
            }
            if nm != "none" {
                out.push(nm.clone());
            }
            if out.is_empty() {
                out.push("none".into());
            }
            layers.push(out.join(" "));
        }
        return Some(layers.join(", "));
    }
    if property == "animation-range" {
        let starts: Vec<&str> = s.extra_computed_value("animation-range-start").unwrap_or("normal").split(',').map(str::trim).collect();
        let ends: Vec<&str> = s.extra_computed_value("animation-range-end").unwrap_or("normal").split(',').map(str::trim).collect();
        let n = starts.len().max(ends.len());
        let mut layers = Vec::with_capacity(n);
        for i in 0..n {
            let st = starts[i % starts.len()];
            let en = ends[i % ends.len()];
            layers.push(crate::syntax::serialize_animation_range_pair(st, en));
        }
        return Some(layers.join(", "));
    }
    // Extra computed text values (clip-path, offset-*, font-size-adjust, scrollbar-*, attr()-substituted properties).
    if let Some((_, t)) = s.extra_computed.as_ref().and_then(|v| v.iter().find(|(n, _)| n == property)) {
        return Some(t.clone());
    }
    if matches!(property, "background-position-x" | "background-position-y") {
        if let Some(bp) = s.extra_computed_value("background-position") {
            let idx = if property == "background-position-y" { 1 } else { 0 };
            let out: Vec<&str> = bp
                .split(", ")
                .filter_map(|layer| {
                    let mut depth = 0usize;
                    let mut parts = Vec::new();
                    let mut start = 0usize;
                    for (i, b) in layer.bytes().enumerate() {
                        match b {
                            b'(' => depth += 1,
                            b')' => depth = depth.saturating_sub(1),
                            b' ' if depth == 0 => {
                                if i > start {
                                    parts.push(&layer[start..i]);
                                }
                                start = i + 1;
                            }
                            _ => {}
                        }
                    }
                    if start < layer.len() {
                        parts.push(&layer[start..]);
                    }
                    parts.get(idx).copied()
                })
                .collect();
            if !out.is_empty() {
                return Some(out.join(", "));
            }
        }
    }
    if property == "background-position" {
        let bx = s.extra_computed_value("background-position-x");
        let by = s.extra_computed_value("background-position-y");
        if bx.is_some() || by.is_some() {
            let xs: Vec<&str> = bx.map(|v| v.split(", ").collect()).unwrap_or_else(|| vec!["0%"]);
            let ys: Vec<&str> = by.map(|v| v.split(", ").collect()).unwrap_or_else(|| vec!["0%"]);
            let (mut a, mut b) = (xs.len().max(1), ys.len().max(1));
            while b != 0 {
                let r = a % b;
                a = b;
                b = r;
            }
            let len = (xs.len().max(1) / a).saturating_mul(ys.len().max(1)).min(64);
            let pairs: Vec<String> = (0..len)
                .map(|i| format!("{} {}", xs[i % xs.len()], ys[i % ys.len()]))
                .collect();
            return Some(pairs.join(", "));
        }
    }
    if !s.mask.is_empty() {
        match property {
            "mask-origin" => {
                return Some(s.mask.iter().map(|l| crate::background::mask_box_name(l.origin)).collect::<Vec<_>>().join(", "));
            }
            "mask-clip" => {
                return Some(s.mask.iter().map(|l| crate::background::mask_box_name(l.clip)).collect::<Vec<_>>().join(", "));
            }
            "mask-mode" => {
                return Some(
                    s.mask
                        .iter()
                        .map(|l| match l.mode {
                            1 => "alpha",
                            2 => "luminance",
                            _ => "match-source",
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            "mask-composite" => {
                return Some(
                    s.mask
                        .iter()
                        .map(|l| match l.composite {
                            1 => "subtract",
                            2 => "intersect",
                            3 => "exclude",
                            _ => "add",
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            _ => {}
        }
    }
    if let Some(&(_, init, _)) = crate::EXTRA_COMPUTED_PROPS.iter().find(|&&(n, _, _)| n == property) {
        return Some(init.to_string());
    }
    // Per CSS Viewport Level 1 §4.1, getComputedStyle returns unzoomed lengths
    // (the used lengths divided by `effective_zoom`).
    let inv = if s.effective_zoom > 0.0 { 1.0 / s.effective_zoom } else { 1.0 };
    let px = |n: f32| px(n * inv);
    let length = |l: &Length| length_scaled(l, inv);
    let size = |sz: &Size| size_scaled(sz, inv);
    let side = |prefix: &str, suffix: &str| -> Option<usize> {
        let rest = property.strip_prefix(prefix)?.strip_suffix(suffix)?;
        SIDES.iter().position(|&x| x == rest)
    };
    if property == "zoom" {
        return Some(number(s.zoom));
    }
    if property == "background-image" {
        if let Some(t) = &s.background_image_text {
            return Some(t.to_string());
        }
    }
    if matches!(property, "backdrop-filter" | "-webkit-backdrop-filter") {
        if let Some(t) = &s.backdrop_filter_text {
            return Some(t.to_string());
        }
    }
    if property == "filter" {
        if let Some(t) = &s.filter_text {
            return Some(t.to_string());
        }
    }
    if matches!(
        property,
        "transition" | "transition-property" | "transition-duration" | "transition-timing-function" | "transition-delay" | "transition-behavior"
    ) {
        let time_items = |v: &[slop_css::ComponentValue]| -> Vec<String> {
            v.split(|c| *c == slop_css::ComponentValue::Token(slop_css::Token::Comma))
                .map(|part| {
                    if let Some(ms) = crate::animation::parse_time(part) {
                        let secs = ms / 1000.0;
                        if secs == 0.0 {
                            "0s".to_string()
                        } else {
                            let r = (secs * 1e6).round() / 1e6;
                            if r == r.trunc() { format!("{}s", r as i64) } else { format!("{r}s") }
                        }
                    } else if let Some(c) = crate::syntax::computed_with_scheme(
                        "transition-duration",
                        part,
                        &crate::values::NO_CTX,
                        Color::BLACK,
                        None,
                        false,
                    ) {
                        c
                    } else {
                        part.iter().map(crate::syntax::serialize_raw).collect::<String>().trim().to_string()
                    }
                })
                .collect()
        };
        let raw_items = |v: &[slop_css::ComponentValue]| -> Vec<String> {
            v.split(|c| *c == slop_css::ComponentValue::Token(slop_css::Token::Comma))
                .map(|part| {
                    if let Some(e) = crate::animation::Easing::parse(part) {
                        return e.css_text();
                    }
                    part.iter().map(crate::syntax::serialize_raw).collect::<String>().trim().to_string()
                })
                .collect()
        };
        let prop_items = |v: &[slop_css::ComponentValue]| -> Vec<String> {
            v.split(|c| *c == slop_css::ComponentValue::Token(slop_css::Token::Comma))
                .map(|part| {
                    let t = part.iter().map(crate::syntax::serialize_raw).collect::<String>().trim().to_string();
                    let lower = t.to_ascii_lowercase();
                    if lower == "all" || lower == "none" || crate::syntax::is_known(&lower) { lower } else { t }
                })
                .collect()
        };
        let beh_items = |v: &[slop_css::ComponentValue]| -> Vec<String> {
            v.split(|c| *c == slop_css::ComponentValue::Token(slop_css::Token::Comma))
                .map(|part| part.iter().map(crate::syntax::serialize_raw).collect::<String>().trim().to_ascii_lowercase())
                .collect()
        };
        match property {
            "transition-property" => {
                if let Some(raw) = s.transition_raw.as_ref().filter(|r| !r[0].is_empty()) {
                    let text = prop_items(&raw[0]).join(", ");
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
                return Some("all".into());
            }
            "transition-duration" => {
                return Some(s.transition_raw.as_ref().filter(|r| !r[1].is_empty()).map_or_else(|| "0s".into(), |r| time_items(&r[1]).join(", ")));
            }
            "transition-timing-function" => {
                return Some(
                    s.transition_raw
                        .as_ref()
                        .filter(|r| !r[2].is_empty())
                        .map_or_else(|| "ease".into(), |r| raw_items(&r[2]).join(", ")),
                );
            }
            "transition-delay" => {
                return Some(s.transition_raw.as_ref().filter(|r| !r[3].is_empty()).map_or_else(|| "0s".into(), |r| time_items(&r[3]).join(", ")));
            }
            "transition-behavior" => {
                return Some(
                    s.transition_raw
                        .as_ref()
                        .filter(|r| !r[4].is_empty())
                        .map_or_else(|| "normal".into(), |r| beh_items(&r[4]).join(", ")),
                );
            }
            "transition" => {
                let Some(raw) = s.transition_raw.as_ref() else {
                    return Some("all".into());
                };
                let props = if raw[0].is_empty() { vec!["all".into()] } else { prop_items(&raw[0]) };
                let durs = if raw[1].is_empty() { vec!["0s".into()] } else { time_items(&raw[1]) };
                let eases = if raw[2].is_empty() { vec!["ease".into()] } else { raw_items(&raw[2]) };
                let delays = if raw[3].is_empty() { vec!["0s".into()] } else { time_items(&raw[3]) };
                let behs = if raw[4].is_empty() { vec!["normal".into()] } else { beh_items(&raw[4]) };
                let mut layers = Vec::with_capacity(props.len());
                for (i, p) in props.iter().enumerate() {
                    let dur = &durs[i % durs.len()];
                    let ease = &eases[i % eases.len()];
                    let delay = &delays[i % delays.len()];
                    let beh = &behs[i % behs.len()];
                    let mut out = Vec::new();
                    if p != "all" {
                        out.push(p.clone());
                    }
                    let delay_nz = delay != "0s";
                    let dur_nz = dur != "0s";
                    if dur_nz || delay_nz {
                        out.push(dur.clone());
                    }
                    if ease != "ease" {
                        out.push(ease.clone());
                    }
                    if delay_nz {
                        out.push(delay.clone());
                    }
                    if beh == "allow-discrete" {
                        out.push(beh.clone());
                    }
                    if out.is_empty() {
                        out.push("all".into());
                    }
                    layers.push(out.join(" "));
                }
                return Some(layers.join(", "));
            }
            _ => {}
        }
    }
    // Background layers, one value per layer (CSS Backgrounds 3): a
    // position as two offsets from the top left, `right 12px` as
    // `calc(100% - 12px)`. Without layers (no `background-image`) the
    // caller falls back to the initial value.
    if matches!(
        property,
        "background-position" | "background-position-x" | "background-position-y" | "background-repeat" | "background-size"
            | "mask-position" | "mask-repeat" | "mask-size"
    ) {
        let layers = if property.starts_with("mask-") { &s.mask } else { &s.background };
        if !layers.is_empty() {
            use crate::background::Fill;
            let layer = |l: &crate::BgLayer| -> String {
                match property {
                    "background-position" | "mask-position" => format!("{} {}", length(&l.position[0]), length(&l.position[1])),
                    "background-position-x" => length(&l.position[0]),
                    "background-position-y" => length(&l.position[1]),
                    "background-repeat" | "mask-repeat" => {
                        let word = |on: bool, fill: Fill| match (on, fill) {
                            (false, _) => "no-repeat",
                            (true, Fill::Repeat) => "repeat",
                            (true, Fill::Space) => "space",
                            (true, Fill::Round) => "round",
                        };
                        let (x, y) = (word(l.repeat.0, l.fill.0), word(l.repeat.1, l.fill.1));
                        match (x, y) {
                            _ if x == y => x.to_string(),
                            ("repeat", "no-repeat") => "repeat-x".into(),
                            ("no-repeat", "repeat") => "repeat-y".into(),
                            _ => format!("{x} {y}"),
                        }
                    }
                    _ => match &l.size {
                        crate::BgSize::Auto => "auto".into(),
                        crate::BgSize::Cover => "cover".into(),
                        crate::BgSize::Contain => "contain".into(),
                        crate::BgSize::Explicit(w, Size::Auto) => format!("{} auto", size(w)),
                        crate::BgSize::Explicit(w, h) => format!("{} {}", size(w), size(h)),
                    },
                }
            };
            return Some(layers.iter().map(layer).collect::<Vec<_>>().join(", "));
        }
    }
    if let Some(i) = side("margin-", "") {
        return Some(size(&s.margin[i]));
    }
    if let Some(i) = side("padding-", "") {
        return Some(length(&s.padding[i]));
    }
    if let Some(i) = side("border-", "-width") {
        return Some(px(s.border_width[i]));
    }
    if let Some(i) = side("border-", "-color") {
        return Some(color(s.border_color[i].unwrap_or(s.color)));
    }
    if let Some(i) = side("border-", "-style") {
        return Some(s.border_style[i].into());
    }
    // Four sides as one value, the way the shorthand is written: sides
    // that repeat are left out.
    let four = |v: [String; 4]| -> String {
        let [t, r, b, l] = v;
        if r == l {
            if t == b {
                if t == r { t } else { format!("{t} {r}") }
            } else {
                format!("{t} {r} {b}")
            }
        } else {
            format!("{t} {r} {b} {l}")
        }
    };
    let pair = |a: String, b: String| if a == b { a } else { format!("{a} {b}") };
    let inset_side = |i: usize| match i {
        0 => size(&s.top),
        1 => size(&s.right),
        2 => size(&s.bottom),
        _ => size(&s.left),
    };
    let border_side = |i: usize| format!("{} {} {}", px(s.border_width[i]), s.border_style[i], color(s.border_color[i].unwrap_or(s.color)));
    Some(match property {
        "margin" => four([0, 1, 2, 3].map(|i| size(&s.margin[i]))),
        "margin-block" | "margin-inline" => {
            let (a, b) = crate::props::logical_side_indices(if property == "margin-block" { "block" } else { "inline" }, rtl, wm).unwrap();
            pair(size(&s.margin[a]), size(&s.margin[b]))
        }
        "padding" => four([0, 1, 2, 3].map(|i| length(&s.padding[i]))),
        "padding-block" | "padding-inline" => {
            let (a, b) = crate::props::logical_side_indices(if property == "padding-block" { "block" } else { "inline" }, rtl, wm).unwrap();
            pair(length(&s.padding[a]), length(&s.padding[b]))
        }
        "border-width" => four([0, 1, 2, 3].map(|i| px(s.border_width[i]))),
        "border-block-width" | "border-inline-width" => {
            let (a, b) = crate::props::logical_side_indices(if property == "border-block-width" { "block" } else { "inline" }, rtl, wm).unwrap();
            pair(px(s.border_width[a]), px(s.border_width[b]))
        }
        "border-style" => four([0, 1, 2, 3].map(|i| s.border_style[i].into())),
        "border-block-style" | "border-inline-style" => {
            let (a, b) = crate::props::logical_side_indices(if property == "border-block-style" { "block" } else { "inline" }, rtl, wm).unwrap();
            pair(s.border_style[a].into(), s.border_style[b].into())
        }
        "border-spacing" => if (s.border_spacing - s.border_spacing_v).abs() < 1e-6 { px(s.border_spacing) } else { format!("{} {}", px(s.border_spacing), px(s.border_spacing_v)) },
        "border-color" => four([0, 1, 2, 3].map(|i| color(s.border_color[i].unwrap_or(s.color)))),
        "border-block-color" | "border-inline-color" => {
            let (a, b) = crate::props::logical_side_indices(if property == "border-block-color" { "block" } else { "inline" }, rtl, wm).unwrap();
            pair(color(s.border_color[a].unwrap_or(s.color)), color(s.border_color[b].unwrap_or(s.color)))
        }
        "border-top" => border_side(0),
        "border-right" => border_side(1),
        "border-bottom" => border_side(2),
        "border-left" => border_side(3),
        "border-block-start" | "border-block-end" | "border-inline-start" | "border-inline-end" => {
            let i = crate::props::logical_side_index(property.strip_prefix("border-").unwrap(), rtl, wm).unwrap();
            border_side(i)
        }
        "border-block" | "border-inline" => {
            let (a, b) = crate::props::logical_side_indices(if property == "border-block" { "block" } else { "inline" }, rtl, wm).unwrap();
            let sa = border_side(a);
            let sb = border_side(b);
            if sa == sb { sa } else { String::new() }
        }
        "border" => {
            let s0 = border_side(0);
            if (1..4).all(|i| border_side(i) == s0) { s0 } else { String::new() }
        }
        "inset" => four([size(&s.top), size(&s.right), size(&s.bottom), size(&s.left)]),
        "inset-block" | "inset-inline" => {
            let (a, b) = crate::props::logical_side_indices(if property == "inset-block" { "block" } else { "inline" }, rtl, wm).unwrap();
            pair(inset_side(a), inset_side(b))
        }
        // Corners in the shorthand's order: top left, top right, bottom right, bottom left.
        "border-radius" => {
            let h = [0, 1, 2, 3].map(|i| length(&s.border_radius[i]));
            let v = [0, 1, 2, 3].map(|i| length(&s.border_radius_v[i]));
            let hs = four(h.clone());
            if h == v { hs } else { format!("{hs} / {}", four(v)) }
        }
        "border-top-radius"
        | "border-right-radius"
        | "border-bottom-radius"
        | "border-left-radius"
        | "border-block-start-radius"
        | "border-block-end-radius"
        | "border-inline-start-radius"
        | "border-inline-end-radius" => {
            let corner_idx = |prop: &str| -> usize {
                match crate::props::physical(prop, rtl, wm).unwrap_or(prop) {
                    "border-top-left-radius" => 0,
                    "border-top-right-radius" => 1,
                    "border-bottom-right-radius" => 2,
                    _ => 3,
                }
            };
            let (p0, p1) = match property {
                "border-top-radius" => ("border-top-left-radius", "border-top-right-radius"),
                "border-right-radius" => ("border-top-right-radius", "border-bottom-right-radius"),
                "border-bottom-radius" => ("border-bottom-left-radius", "border-bottom-right-radius"),
                "border-left-radius" => ("border-top-left-radius", "border-bottom-left-radius"),
                "border-block-start-radius" => ("border-start-start-radius", "border-start-end-radius"),
                "border-block-end-radius" => ("border-end-start-radius", "border-end-end-radius"),
                "border-inline-start-radius" => ("border-start-start-radius", "border-end-start-radius"),
                _ => ("border-start-end-radius", "border-end-end-radius"),
            };
            let (i0, i1) = (corner_idx(p0), corner_idx(p1));
            let (h0, h1) = (length(&s.border_radius[i0]), length(&s.border_radius[i1]));
            let (v0, v1) = (length(&s.border_radius_v[i0]), length(&s.border_radius_v[i1]));
            let hs = pair(h0.clone(), h1.clone());
            if h0 == v0 && h1 == v1 { hs } else { format!("{hs} / {}", pair(v0, v1)) }
        }
        "border-top-left-radius" => pair(length(&s.border_radius[0]), length(&s.border_radius_v[0])),
        "border-top-right-radius" => pair(length(&s.border_radius[1]), length(&s.border_radius_v[1])),
        "border-bottom-right-radius" => pair(length(&s.border_radius[2]), length(&s.border_radius_v[2])),
        "border-bottom-left-radius" => pair(length(&s.border_radius[3]), length(&s.border_radius_v[3])),
        "outline" => {
            let col = if s.outline_color_auto && s.outline_style == "auto" {
                "auto".to_string()
            } else {
                color(s.outline_color.unwrap_or(s.color))
            };
            format!("{} {} {}", px(s.outline_width_raw), s.outline_style, col)
        }
        "outline-style" => s.outline_style.into(),
        "outline-width" => px(s.outline_width_raw),
        "outline-color" => if s.outline_color_auto && s.outline_style == "auto" {
            "auto".into()
        } else {
            color(s.outline_color.unwrap_or(s.color))
        },
        "accent-color" => s.accent.map_or_else(|| "auto".into(), color),
        "outline-offset" => if s.outline_offset_inset { "inset".into() } else { px(s.outline_offset_raw) },
        "resize" => s.resize.into(),
        "interactivity" => if s.interactivity_inert { "inert".into() } else { "auto".into() },
        "caret-color" => match (s.caret_color, s.caret_color_second) {
            (c1, Some(c2)) => format!("{} {}", color(c1.unwrap_or(s.color)), color(c2)),
            (c1, None) => color(c1.unwrap_or(s.color)),
        },
        "caret-shape" => s.caret_shape.into(),
        "caret-animation" => s.caret_animation.into(),
        "field-sizing" => if s.field_sizing_content { "content" } else { "fixed" }.into(),
        "appearance" | "-webkit-appearance" => s.appearance.as_str().into(),
        "display" => if s.display_run_in {
            match (s.display, s.grid_lanes) {
                (crate::Display::Block, _) => "run-in".into(),
                (crate::Display::FlowRoot, _) => "run-in flow-root".into(),
                (crate::Display::Table, _) => "run-in table".into(),
                (crate::Display::Flex, _) => "run-in flex".into(),
                (crate::Display::Grid, true) => "run-in grid-lanes".into(),
                (crate::Display::Grid, false) => "run-in grid".into(),
                (crate::Display::BlockRuby, _) => "run-in ruby".into(),
                (crate::Display::ListItem, _) => "run-in list-item".into(),
                (crate::Display::FlowRootListItem, _) => "run-in flow-root list-item".into(),
                _ => keyword(&s.display),
            }
        } else {
            match (s.display, s.grid_lanes, s.legacy_box, s.table_column, s.table_group_kind) {
                (crate::Display::Grid, true, _, _, _) => "grid-lanes".into(),
                (crate::Display::InlineGrid, true, _, _, _) => {
                    if s.grid_lanes_spaced { "inline grid-lanes".into() } else { "inline-grid-lanes".into() }
                }
                (crate::Display::Flex, _, true, _, _) => "-webkit-box".into(),
                (crate::Display::InlineFlex, _, true, _, _) => "-webkit-inline-box".into(),
                (crate::Display::Block, _, true, _, _) => "flow-root".into(),
                (crate::Display::None, _, _, 1, _) => "table-column".into(),
                (crate::Display::None, _, _, 2, _) => "table-column-group".into(),
                (crate::Display::TableRowGroup, _, _, _, 1) => "table-header-group".into(),
                (crate::Display::TableRowGroup, _, _, _, 2) => "table-footer-group".into(),
                (crate::Display::FlowRootListItem, _, _, _, _) => "flow-root list-item".into(),
                (crate::Display::InlineListItem, _, _, _, _) => "inline list-item".into(),
                (crate::Display::InlineFlowRootListItem, _, _, _, _) => "inline flow-root list-item".into(),
                (crate::Display::BlockRuby, _, _, _, _) => "block ruby".into(),
                _ => keyword(&s.display),
            }
        },
        "position" => keyword(&s.position),
        "float" | "css-float" => keyword(&s.float),
        "clear" => keyword(&s.clear),
        "visibility" => if s.collapsed { "collapse" } else if s.visible { "visible" } else { "hidden" }.into(),
        "list-style-position" => if s.list_inside { "inside" } else { "outside" }.into(),
        "list-style" => {
            let pos = if s.list_inside { "inside" } else { "outside" };
            let img = s.extra_computed_value("list-style-image").unwrap_or("none");
            let typ = match &s.list_style {
                crate::ListStyle::None => "none".into(),
                crate::ListStyle::Named(n) => n.to_string(),
                crate::ListStyle::Str(t) => format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\"")),
                crate::ListStyle::Symbols(cs) => cs.to_symbols_css(),
            };
            format!("{pos} {img} {typ}")
        }
        "border-image" => {
            let src = s.extra_computed_value("border-image-source").unwrap_or("none");
            let slice = s.extra_computed_value("border-image-slice").unwrap_or("100%");
            let width = s.extra_computed_value("border-image-width").unwrap_or("1");
            let outset = s.extra_computed_value("border-image-outset").unwrap_or("0");
            let repeat = s.extra_computed_value("border-image-repeat").unwrap_or("stretch");
            let mut parts = vec![src.to_string()];
            if slice != "100%" || width != "1" || outset != "0" {
                let mut sw = slice.to_string();
                if width != "1" || outset != "0" {
                    sw.push_str(" / ");
                    sw.push_str(width);
                    if outset != "0" {
                        sw.push_str(" / ");
                        sw.push_str(outset);
                    }
                }
                parts.push(sw);
            }
            if repeat != "stretch" {
                parts.push(repeat.to_string());
            }
            parts.join(" ")
        }
        "list-style-type" => match &s.list_style {
            crate::ListStyle::None => "none".into(),
            crate::ListStyle::Named(n) => n.to_string(),
            crate::ListStyle::Str(t) => format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\"")),
            crate::ListStyle::Symbols(cs) => cs.to_symbols_css(),
        },
        "opacity" => number(s.opacity),
        "mix-blend-mode" => s.mix_blend_mode.as_str().into(),
        "isolation" => if s.isolation_isolate { "isolate" } else { "auto" }.into(),
        "content-visibility" => if s.content_hidden { "hidden" } else if s.content_auto { "auto" } else { "visible" }.into(),
        "shape-margin" => length_scaled(&s.shape_margin, inv),
        "color" => s.color_rich.map(crate::color::to_css_computed).unwrap_or_else(|| color(s.color)),
        "background-color" => s.background_color_rich.map(crate::color::to_css_computed).unwrap_or_else(|| color(s.background_color)),
        "text-shadow" => {
            if s.text_shadow.is_empty() {
                "none".into()
            } else {
                s.text_shadow
                    .iter()
                    .map(|sh| format!("{} {} {} {}", color(sh.color), px(sh.x * inv), px(sh.y * inv), px(sh.blur * inv)))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "text-decoration-line" => {
            let words: Vec<&str> = [(16, "spelling-error"), (32, "grammar-error"), (1, "underline"), (2, "overline"), (4, "line-through"), (8, "blink")].iter().filter(|(bit, _)| s.decoration_line & bit != 0).map(|(_, w)| *w).collect();
            if words.is_empty() { "none".into() } else { words.join(" ") }
        }
        "text-decoration-style" => match s.own_decoration_style {
            1 => "dotted",
            2 => "dashed",
            3 => "double",
            4 => "wavy",
            _ => "solid",
        }.into(),
        "text-decoration-color" => color(s.own_decoration_color.unwrap_or(s.color)),
        "text-decoration-thickness" => match &s.own_decoration_thickness {
            crate::DecorationThickness::Auto => "auto".into(),
            crate::DecorationThickness::FromFont => "from-font".into(),
            crate::DecorationThickness::Len(l) => length_scaled(l, inv),
        },
        "text-decoration" => {
            let mut parts: Vec<String> = [(16, "spelling-error"), (32, "grammar-error"), (1, "underline"), (2, "overline"), (4, "line-through"), (8, "blink")]
                .iter()
                .filter(|(bit, _)| s.decoration_line & bit != 0)
                .map(|(_, w)| (*w).to_string())
                .collect();
            match &s.own_decoration_thickness {
                crate::DecorationThickness::Auto => {}
                crate::DecorationThickness::FromFont => parts.push("from-font".into()),
                crate::DecorationThickness::Len(l) => parts.push(length_scaled(l, inv)),
            }
            match s.own_decoration_style {
                1 => parts.push("dotted".into()),
                2 => parts.push("dashed".into()),
                3 => parts.push("double".into()),
                4 => parts.push("wavy".into()),
                _ => {}
            }
            if let Some(c) = s.own_decoration_color {
                parts.push(color(c));
            }
            if parts.is_empty() { "none".into() } else { parts.join(" ") }
        }
        "text-underline-offset" => match &s.underline_offset_spec {
            None => "auto".into(),
            Some(l) => length_scaled(l, inv),
        },
        "text-underline-position" => s.underline_position.to_css(),
        "text-decoration-skip-ink" => match s.decoration_skip_ink {
            crate::TextDecorationSkipInk::Auto => "auto",
            crate::TextDecorationSkipInk::None => "none",
            crate::TextDecorationSkipInk::All => "all",
        }.into(),
        "text-decoration-inset" => match &s.own_decoration_inset {
            None => "auto".into(),
            Some((a, b)) => {
                let sa = length_scaled(a, inv);
                let sb = length_scaled(b, inv);
                if sa == sb { sa } else { format!("{sa} {sb}") }
            }
        },
        "text-emphasis-style" => s.emphasis_style.to_css(),
        "text-emphasis-color" => color(s.emphasis_color.unwrap_or(s.color)),
        "text-emphasis-position" => s.emphasis_position.to_css().into(),
        "text-emphasis" => format!("{} {}", s.emphasis_style.to_css(), color(s.emphasis_color.unwrap_or(s.color))),
        "ruby-position" => match s.ruby_position {
            crate::RubyPosition::Alternate => "alternate",
            crate::RubyPosition::AlternateUnder => "alternate under",
            crate::RubyPosition::Over => "over",
            crate::RubyPosition::Under => "under",
            crate::RubyPosition::InterCharacter => "inter-character",
        }.into(),
        "ruby-align" => match s.ruby_align {
            crate::RubyAlign::Start => "start",
            crate::RubyAlign::Center => "center",
            crate::RubyAlign::SpaceBetween => "space-between",
            crate::RubyAlign::SpaceAround => "space-around",
        }.into(),
        "ruby-merge" => match s.ruby_merge {
            crate::RubyMerge::Separate => "separate",
            crate::RubyMerge::Merge => "merge",
            crate::RubyMerge::Auto => "auto",
        }.into(),
        "ruby-overhang" => match s.ruby_overhang {
            crate::RubyOverhang::Auto => "auto",
            crate::RubyOverhang::Spaces => "spaces",
        }.into(),
        "margin-trim" => {
            let bs = s.margin_trim & crate::MARGIN_TRIM_BLOCK_START != 0;
            let be = s.margin_trim & crate::MARGIN_TRIM_BLOCK_END != 0;
            match (bs, be) {
                (false, false) => "none",
                (true, true) => "block",
                (true, false) => "block-start",
                (false, true) => "block-end",
            }.into()
        }
        "line-height-step" => px(s.line_height_step * inv),
        "block-step-size" => match s.block_step_size {
            None => "none".into(),
            Some(v) => px(v * inv),
        },
        "block-step-insert" => match s.block_step_insert {
            crate::BlockStepInsert::MarginBox => "margin-box",
            crate::BlockStepInsert::PaddingBox => "padding-box",
            crate::BlockStepInsert::ContentBox => "content-box",
        }.into(),
        "block-step-align" => match s.block_step_align {
            crate::BlockStepAlign::Auto => "auto",
            crate::BlockStepAlign::Center => "center",
            crate::BlockStepAlign::Start => "start",
            crate::BlockStepAlign::End => "end",
        }.into(),
        "block-step-round" => match s.block_step_round {
            crate::BlockStepRound::Up => "up",
            crate::BlockStepRound::Down => "down",
            crate::BlockStepRound::Nearest => "nearest",
        }.into(),
        "block-step" => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(v) = s.block_step_size {
                parts.push(px(v * inv));
            }
            match s.block_step_insert {
                crate::BlockStepInsert::MarginBox => {}
                crate::BlockStepInsert::PaddingBox => parts.push("padding-box".into()),
                crate::BlockStepInsert::ContentBox => parts.push("content-box".into()),
            }
            match s.block_step_align {
                crate::BlockStepAlign::Auto => {}
                crate::BlockStepAlign::Center => parts.push("center".into()),
                crate::BlockStepAlign::Start => parts.push("start".into()),
                crate::BlockStepAlign::End => parts.push("end".into()),
            }
            match s.block_step_round {
                crate::BlockStepRound::Up => {}
                crate::BlockStepRound::Down => parts.push("down".into()),
                crate::BlockStepRound::Nearest => parts.push("nearest".into()),
            }
            if parts.is_empty() { "none".into() } else { parts.join(" ") }
        }
        "font-size" => px(s.font_size),
        "font-weight" => s.font_weight.to_string(),
        "font-style" => if s.italic { "italic" } else { "normal" }.into(),
        "font-family" => s.font_family.join(", "),
        "font-synthesis" => {
            let w = s.extra_computed_value("font-synthesis-weight").unwrap_or("auto");
            let st = s.extra_computed_value("font-synthesis-style").unwrap_or("auto");
            let sc = s.extra_computed_value("font-synthesis-small-caps").unwrap_or("auto");
            let pos = s.extra_computed_value("font-synthesis-position").unwrap_or("auto");
            let mut parts = Vec::new();
            if w == "auto" {
                parts.push("weight");
            }
            if st == "auto" {
                parts.push("style");
            } else if st == "oblique-only" {
                parts.push("oblique-only");
            }
            if sc == "auto" {
                parts.push("small-caps");
            }
            if pos == "auto" {
                parts.push("position");
            }
            if parts.is_empty() { "none".into() } else { parts.join(" ") }
        }
        "font-variant" => {
            let lig = s.extra_computed_value("font-variant-ligatures").unwrap_or("normal");
            let alt = s.extra_computed_value("font-variant-alternates").unwrap_or("normal");
            let caps = s.extra_computed_value("font-variant-caps").unwrap_or("normal");
            let num = s.extra_computed_value("font-variant-numeric").unwrap_or("normal");
            let ea = s.extra_computed_value("font-variant-east-asian").unwrap_or("normal");
            let pos = s.extra_computed_value("font-variant-position").unwrap_or("normal");
            let emoji = s.extra_computed_value("font-variant-emoji").unwrap_or("normal");
            let others = [alt, caps, num, ea, pos, emoji];
            if lig == "none" && others.iter().all(|&v| v == "normal") {
                "none".into()
            } else if lig == "none" {
                String::new()
            } else if lig == "normal" && others.iter().all(|&v| v == "normal") {
                "normal".into()
            } else {
                let mut parts = Vec::new();
                for v in [lig, alt, caps, num, ea, pos, emoji] {
                    if v != "normal" {
                        parts.push(v);
                    }
                }
                parts.join(" ")
            }
        }
        // The `font` shorthand from its longhands (CSS Fonts 4 §3.7).
        "font" => {
            let lig = s.extra_computed_value("font-variant-ligatures").unwrap_or("normal");
            let alt = s.extra_computed_value("font-variant-alternates").unwrap_or("normal");
            let caps = s.extra_computed_value("font-variant-caps").unwrap_or(if s.small_caps == 1 { "small-caps" } else { "normal" });
            let num = s.extra_computed_value("font-variant-numeric").unwrap_or("normal");
            let ea = s.extra_computed_value("font-variant-east-asian").unwrap_or("normal");
            let pos = s.extra_computed_value("font-variant-position").unwrap_or("normal");
            let emoji = s.extra_computed_value("font-variant-emoji").unwrap_or("normal");
            if [lig, alt, num, ea, pos, emoji].iter().any(|&v| v != "normal") || !matches!(caps, "normal" | "small-caps") {
                return Some(String::new());
            }
            if s.extra_computed_value("font-kerning").is_some_and(|v| v != "auto")
                || s.extra_computed_value("font-optical-sizing").is_some_and(|v| v != "auto")
                || s.extra_computed_value("font-size-adjust").is_some_and(|v| v != "none")
                || s.extra_computed_value("font-feature-settings").is_some_and(|v| v != "normal")
                || s.extra_computed_value("font-variation-settings").is_some_and(|v| v != "normal")
                || s.extra_computed_value("font-language-override").is_some_and(|v| v != "normal")
            {
                return Some(String::new());
            }
            let fstretch = s.extra_computed_value("font-stretch").unwrap_or("100%");
            let stretch_kw = match fstretch {
                "100%" | "normal" => Some(""),
                "50%" | "ultra-condensed" => Some("ultra-condensed"),
                "62.5%" | "extra-condensed" => Some("extra-condensed"),
                "75%" | "condensed" => Some("condensed"),
                "87.5%" | "semi-condensed" => Some("semi-condensed"),
                "112.5%" | "semi-expanded" => Some("semi-expanded"),
                "125%" | "expanded" => Some("expanded"),
                "150%" | "extra-expanded" => Some("extra-expanded"),
                "200%" | "ultra-expanded" => Some("ultra-expanded"),
                _ => None,
            };
            let Some(stretch_kw) = stretch_kw else {
                return Some(String::new());
            };
            let mut parts = Vec::new();
            let fstyle = s.extra_computed_value("font-style").unwrap_or(if s.italic { "italic" } else { "normal" });
            if fstyle != "normal" {
                parts.push(fstyle.to_string());
            }
            if caps == "small-caps" {
                parts.push("small-caps".into());
            }
            let fw = s.extra_computed_value("font-weight").map(str::to_string).unwrap_or_else(|| s.font_weight.to_string());
            if fw != "400" {
                parts.push(fw);
            }
            if !stretch_kw.is_empty() {
                parts.push(stretch_kw.into());
            }
            let size = px(s.font_size);
            parts.push(match s.line_height {
                LineHeight::Normal => size,
                LineHeight::Number(n) => format!("{size} / {}", px(n * s.font_size)),
                LineHeight::Px(p) => format!("{size} / {}", px(p)),
            });
            parts.push(s.font_family.join(", "));
            parts.join(" ")
        }
        "line-height" => match s.line_height {
            LineHeight::Normal => "normal".into(),
            LineHeight::Number(n) => px(n * s.font_size),
            LineHeight::Px(p) => px(p),
        },
        "text-align" => match keyword(&s.text_align).as_str() {
            "webkit-center" => "-webkit-center".into(),
            "justify" if s.justify_all => "justify-all".into(),
            other => other.into(),
        },
        "text-align-last" => match s.text_align_last {
            crate::TextAlignLast::Auto => "auto",
            crate::TextAlignLast::Start => "start",
            crate::TextAlignLast::End => "end",
            crate::TextAlignLast::Left => "left",
            crate::TextAlignLast::Right => "right",
            crate::TextAlignLast::Center => "center",
            crate::TextAlignLast::Justify => "justify",
        }
        .into(),
        "text-justify" => match s.text_justify {
            crate::TextJustify::Auto => "auto",
            crate::TextJustify::None => "none",
            crate::TextJustify::InterWord => "inter-word",
            crate::TextJustify::InterCharacter => "inter-character",
        }
        .into(),
        "hyphens" => match s.hyphens {
            crate::Hyphens::None => "none",
            crate::Hyphens::Manual => "manual",
            crate::Hyphens::Auto => "auto",
        }
        .into(),
        "text-transform" => {
            if s.text_transform_flags & 4 != 0 {
                "math-auto".into()
            } else {
                let mut parts: Vec<&str> = Vec::new();
                match s.text_transform {
                    crate::TextTransform::None => {}
                    crate::TextTransform::Uppercase => parts.push("uppercase"),
                    crate::TextTransform::Lowercase => parts.push("lowercase"),
                    crate::TextTransform::Capitalize => parts.push("capitalize"),
                }
                if s.text_transform_flags & 1 != 0 {
                    parts.push("full-width");
                }
                if s.text_transform_flags & 2 != 0 {
                    parts.push("full-size-kana");
                }
                if parts.is_empty() { "none".into() } else { parts.join(" ") }
            }
        }
        // The shorthand gives the keyword its longhands make, or nothing
        // when no keyword makes them (CSSOM 6.7.2, CSS Text 4 §3).
        "white-space" => s.white_space.keyword().unwrap_or("").into(),
        "white-space-collapse" => keyword(&s.white_space.collapse),
        "text-wrap-mode" => if s.white_space.nowrap { "nowrap" } else { "wrap" }.into(),
        "direction" => keyword(&s.direction),
        "writing-mode" => match s.writing_mode {
            1 => "vertical-rl",
            2 => "vertical-lr",
            3 => "sideways-lr",
            4 => "sideways-rl",
            _ => "horizontal-tb",
        }
        .into(),
        "text-orientation" => match s.text_orientation {
            TextOrientation::Mixed => "mixed",
            TextOrientation::Upright => "upright",
            TextOrientation::Sideways => "sideways",
        }
        .into(),
        "text-combine-upright" => if s.text_combine_upright { "all" } else { "none" }.into(),
        "unicode-bidi" => keyword(&s.unicode_bidi),
        "vertical-align" => match s.vertical_align {
            VerticalAlign::Raise(n) => px(n as f32),
            other => keyword(&other),
        },
        "text-indent" => {
            let mut out = length(&s.text_indent);
            if s.text_indent_hanging {
                out.push_str(" hanging");
            }
            if s.text_indent_each_line {
                out.push_str(" each-line");
            }
            out
        }
        "width" => match s.width_intrinsic {
            1 => "fit-content".into(),
            2 => "min-content".into(),
            3 => "max-content".into(),
            4 => s.width_fit_limit.as_ref().map_or("fit-content".into(), |l| format!("fit-content({})", length(l))),
            5 => "stretch".into(),
            _ => size(&s.width),
        },
        "height" => match s.height_intrinsic {
            1 => "fit-content".into(),
            2 => "min-content".into(),
            3 => "max-content".into(),
            4 => s.height_fit_limit.as_ref().map_or("fit-content".into(), |l| format!("fit-content({})", length(l))),
            5 => "stretch".into(),
            _ => size(&s.height),
        },
        "min-width" => match s.min_width_intrinsic {
            1 => "fit-content".into(),
            2 => "min-content".into(),
            3 => "max-content".into(),
            5 => "stretch".into(),
            _ if s.min_width_auto => "auto".into(),
            _ => length(&s.min_width),
        },
        "min-height" => match s.min_height_intrinsic {
            1 => "fit-content".into(),
            2 => "min-content".into(),
            3 => "max-content".into(),
            5 => "stretch".into(),
            _ if s.min_height_auto => "auto".into(),
            _ => length(&s.min_height),
        },
        "max-width" => match s.max_width_intrinsic {
            1 => "fit-content".into(),
            2 => "min-content".into(),
            3 => "max-content".into(),
            5 => "stretch".into(),
            _ => match &s.max_width {
                Size::Auto => "none".into(),
                other => size(other),
            },
        },
        "max-height" => match s.max_height_intrinsic {
            1 => "fit-content".into(),
            2 => "min-content".into(),
            3 => "max-content".into(),
            5 => "stretch".into(),
            _ => match &s.max_height {
                Size::Auto => "none".into(),
                other => size(other),
            },
        },
        "aspect-ratio" => {
            let fmt_ratio = |n: f32| -> String {
                if n == 0.0 {
                    return "0".into();
                }
                if n.is_finite() && n.abs() < 1e15 {
                    let short = format!("{n}");
                    if !short.contains(['e', 'E']) {
                        let frac_len = short.split_once('.').map_or(0, |(_, f)| f.len());
                        if frac_len <= 6 {
                            return short;
                        }
                    }
                }
                let r = (n as f64 * 1_000_000.0).round() / 1_000_000.0;
                if r == r.trunc() && r.abs() < 1e15 {
                    format!("{}", r as i64)
                } else {
                    format!("{r:.6}").trim_end_matches('0').trim_end_matches('.').to_string()
                }
            };
            match (s.aspect_auto, s.aspect_ratio_pair) {
                (_, None) => "auto".into(),
                (false, Some((w, h))) => format!("{} / {}", fmt_ratio(w), fmt_ratio(h)),
                (true, Some((w, h))) => format!("auto {} / {}", fmt_ratio(w), fmt_ratio(h)),
            }
        }
        "contain-intrinsic-width" => match (s.contain_intrinsic_auto[0], s.contain_intrinsic[0]) {
            (false, None) => "none".into(),
            (true, None) => "auto none".into(),
            (false, Some(v)) => px(v),
            (true, Some(v)) => format!("auto {}", px(v)),
        },
        "contain-intrinsic-height" => match (s.contain_intrinsic_auto[1], s.contain_intrinsic[1]) {
            (false, None) => "none".into(),
            (true, None) => "auto none".into(),
            (false, Some(v)) => px(v),
            (true, Some(v)) => format!("auto {}", px(v)),
        },
        "contain-intrinsic-inline-size" => {
            let i = if wm == 0 { 0 } else { 1 };
            match (s.contain_intrinsic_auto[i], s.contain_intrinsic[i]) {
                (false, None) => "none".into(),
                (true, None) => "auto none".into(),
                (false, Some(v)) => px(v),
                (true, Some(v)) => format!("auto {}", px(v)),
            }
        }
        "contain-intrinsic-block-size" => {
            let i = if wm == 0 { 1 } else { 0 };
            match (s.contain_intrinsic_auto[i], s.contain_intrinsic[i]) {
                (false, None) => "none".into(),
                (true, None) => "auto none".into(),
                (false, Some(v)) => px(v),
                (true, Some(v)) => format!("auto {}", px(v)),
            }
        }
        "contain-intrinsic-size" => {
            let fmt_axis = |i: usize| match (s.contain_intrinsic_auto[i], s.contain_intrinsic[i]) {
                (false, None) => "none".to_string(),
                (true, None) => "auto none".to_string(),
                (false, Some(v)) => px(v),
                (true, Some(v)) => format!("auto {}", px(v)),
            };
            let w = fmt_axis(0);
            let h = fmt_axis(1);
            if w == h { w } else { format!("{w} {h}") }
        }
        "top" => size(&s.top),
        "right" => size(&s.right),
        "bottom" => size(&s.bottom),
        "left" => size(&s.left),
        "z-index" => s.z_index.map_or("auto".into(), |z| z.to_string()),
        "box-sizing" => if s.border_box { "border-box" } else { "content-box" }.into(),
        "overflow-x" => match s.overflow_x { 1 => "hidden", 2 => "clip", 3 => "scroll", 4 => "auto", _ => "visible" }.into(),
        "overflow-y" => match s.overflow_y { 1 => "hidden", 2 => "clip", 3 => "scroll", 4 => "auto", _ => "visible" }.into(),
        "overflow-inline" => match if wm == 0 { s.overflow_x } else { s.overflow_y } { 1 => "hidden", 2 => "clip", 3 => "scroll", 4 => "auto", _ => "visible" }.into(),
        "overflow-block" => match if wm == 0 { s.overflow_y } else { s.overflow_x } { 1 => "hidden", 2 => "clip", 3 => "scroll", 4 => "auto", _ => "visible" }.into(),
        "overflow" => {
            let kw = |c: u8| match c { 1 => "hidden", 2 => "clip", 3 => "scroll", 4 => "auto", _ => "visible" };
            if s.overflow_x == s.overflow_y { kw(s.overflow_x).into() } else { format!("{} {}", kw(s.overflow_x), kw(s.overflow_y)) }
        }
        "max-lines" => match s.max_lines {
            crate::MaxLines::Auto => "auto".into(),
            crate::MaxLines::Lines(n) => n.to_string(),
            crate::MaxLines::LinesAuto(n) => format!("{n} auto"),
        },
        "block-ellipsis" => match &s.block_ellipsis {
            crate::BlockEllipsis::None => "no-ellipsis".into(),
            crate::BlockEllipsis::Auto => "ellipsis".into(),
            crate::BlockEllipsis::Custom(t) => format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\"")),
        },
        "continue" => match s.continue_mode {
            crate::ContinueMode::Normal => "normal".into(),
            crate::ContinueMode::Discard => "discard".into(),
            crate::ContinueMode::Collapse => "collapse".into(),
            crate::ContinueMode::WebkitLegacy => "-webkit-legacy".into(),
        },
        "line-clamp" => match (s.continue_mode, s.max_lines, &s.block_ellipsis) {
            (crate::ContinueMode::Normal, crate::MaxLines::Auto, crate::BlockEllipsis::None) => "none".into(),
            (crate::ContinueMode::Collapse | crate::ContinueMode::WebkitLegacy, ml, be) => {
                let legacy = s.continue_mode == crate::ContinueMode::WebkitLegacy;
                let mut parts: Vec<String> = Vec::new();
                match ml {
                    crate::MaxLines::Lines(n) => parts.push(n.to_string()),
                    crate::MaxLines::LinesAuto(n) => {
                        parts.push(n.to_string());
                        parts.push("auto".into());
                    }
                    crate::MaxLines::Auto => {
                        if !matches!(be, crate::BlockEllipsis::None) {
                            parts.push("auto".into());
                        }
                    }
                }
                match be {
                    crate::BlockEllipsis::None => parts.push("no-ellipsis".into()),
                    crate::BlockEllipsis::Auto => {}
                    crate::BlockEllipsis::Custom(t) => parts.push(format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\""))),
                }
                if legacy {
                    parts.push("-webkit-legacy".into());
                }
                parts.join(" ")
            }
            _ => String::new(),
        },
        "-webkit-line-clamp" => match (s.continue_mode, s.max_lines, &s.block_ellipsis) {
            (crate::ContinueMode::Normal, crate::MaxLines::Auto, crate::BlockEllipsis::None) => "none".into(),
            (crate::ContinueMode::WebkitLegacy, crate::MaxLines::Lines(n), crate::BlockEllipsis::Auto) => n.to_string(),
            _ => String::new(),
        },
        "flex-direction" => match (s.flex_column, s.flex_reverse) {
            (false, false) => "row",
            (false, true) => "row-reverse",
            (true, false) => "column",
            (true, true) => "column-reverse",
        }
        .into(),
        "flex-wrap" => if !s.flex_wrap {
            "nowrap"
        } else if s.flex_wrap_balance && s.flex_wrap_reverse {
            "wrap-reverse balance"
        } else if s.flex_wrap_balance {
            "balance"
        } else if s.flex_wrap_reverse {
            "wrap-reverse"
        } else {
            "wrap"
        }
        .into(),
        "flex-line-count" => s.flex_line_count.to_string(),
        "flex-grow" => number(s.flex_grow),
        "flex-shrink" => number(s.flex_shrink),
        "flex-basis" => match s.flex_basis_intrinsic {
            1 => "fit-content".into(),
            2 => "min-content".into(),
            3 => "max-content".into(),
            5 => "stretch".into(),
            _ if s.flex_basis_content => "content".into(),
            _ => size(&s.flex_basis),
        },
        "flex" => {
            let basis = match s.flex_basis_intrinsic {
                1 => "fit-content".into(),
                2 => "min-content".into(),
                3 => "max-content".into(),
                5 => "stretch".into(),
                _ if s.flex_basis_content => "content".into(),
                _ => size(&s.flex_basis),
            };
            format!("{} {} {}", number(s.flex_grow), number(s.flex_shrink), basis)
        }
        "align-content" => {
            if s.align_content_normal {
                "normal".into()
            } else if s.align_content_baseline == 1 {
                "baseline".into()
            } else if s.align_content_baseline == 2 {
                "last baseline".into()
            } else {
                let kw = match s.align_content {
                    ContentAlign::Stretch => "stretch",
                    ContentAlign::Start => if s.align_content_flex { "flow-start" } else { "start" },
                    ContentAlign::End => if s.align_content_flex { "flow-end" } else { "end" },
                    ContentAlign::Center => "center",
                    ContentAlign::SpaceBetween => "space-between",
                    ContentAlign::SpaceAround => "space-around",
                    ContentAlign::SpaceEvenly => "space-evenly",
                };
                let prefix = if s.align_content_safe { "safe " } else if s.align_content_unsafe { "unsafe " } else { "" };
                format!("{prefix}{kw}")
            }
        }
        "justify-content" => {
            if s.justify_content_normal {
                "normal".into()
            } else if s.justify_content_stretch {
                "stretch".into()
            } else {
                let kw = match (s.justify_content, s.justify_content_ref) {
                    (Justify::Start, JustifyRef::Flex) => "flow-start",
                    (Justify::Start, JustifyRef::Logical) => "start",
                    (Justify::Start, JustifyRef::Left) => "left",
                    (Justify::Start, JustifyRef::Right) => "right",
                    (Justify::End, JustifyRef::Flex) => "flow-end",
                    (Justify::End, JustifyRef::Logical) => "end",
                    (Justify::End, JustifyRef::Left) => "left",
                    (Justify::End, JustifyRef::Right) => "right",
                    (Justify::Center, _) => "center",
                    (Justify::SpaceBetween, _) => "space-between",
                    (Justify::SpaceAround, _) => "space-around",
                    (Justify::SpaceEvenly, _) => "space-evenly",
                };
                let prefix = if s.justify_content_safe { "safe " } else if s.justify_content_unsafe { "unsafe " } else { "" };
                format!("{prefix}{kw}")
            }
        }
        "align-items" => {
            let prefix = if s.align_items_safe { "safe " } else if s.align_items_unsafe { "unsafe " } else { "" };
            if s.align_items_normal {
                format!("{prefix}normal")
            } else {
                let kw = match s.align_items {
                    Align::Stretch => "stretch",
                    Align::Start => if s.align_items_flex { "flow-start" } else { "start" },
                    Align::End => if s.align_items_flex { "flow-end" } else { "end" },
                    Align::Center => "center",
                    Align::Baseline => "baseline",
                    Align::LastBaseline => "last baseline",
                    Align::Left => "left",
                    Align::Right => "right",
                    Align::SelfStart => "self-start",
                    Align::SelfEnd => "self-end",
                };
                format!("{prefix}{kw}")
            }
        }
        "align-self" => {
            if s.anchor.as_ref().is_some_and(|a| a.center[1]) {
                let prefix = if s.align_self_safe {
                    "safe "
                } else if s.align_self_unsafe || s.anchor.as_ref().is_some_and(|a| a.center_unsafe[1]) {
                    "unsafe "
                } else {
                    ""
                };
                format!("{prefix}anchor-center")
            } else {
                match s.align_self {
                    None => "auto".into(),
                    Some(a) => {
                        let prefix = if s.align_self_safe { "safe " } else if s.align_self_unsafe { "unsafe " } else { "" };
                        if s.align_self_normal {
                            format!("{prefix}normal")
                        } else {
                            let kw = match a {
                                Align::Stretch => "stretch",
                                Align::Start => if s.align_self_flex { "flow-start" } else { "start" },
                                Align::End => if s.align_self_flex { "flow-end" } else { "end" },
                                Align::Center => "center",
                                Align::Baseline => "baseline",
                                Align::LastBaseline => "last baseline",
                                Align::Left => "left",
                                Align::Right => "right",
                                Align::SelfStart => "self-start",
                                Align::SelfEnd => "self-end",
                            };
                            format!("{prefix}{kw}")
                        }
                    }
                }
            }
        }
        "justify-items" => match s.justify_items_legacy {
            1 => "legacy left".into(),
            2 => "legacy right".into(),
            3 => "legacy center".into(),
            _ => {
                let prefix = if s.justify_items_safe { "safe " } else if s.justify_items_unsafe { "unsafe " } else { "" };
                if s.justify_items_normal {
                    format!("{prefix}normal")
                } else if s.justify_items_baseline == 1 {
                    "baseline".into()
                } else if s.justify_items_baseline == 2 {
                    "last baseline".into()
                } else {
                    let kw = match s.justify_items {
                        Align::Start if s.justify_items_flex => "flow-start".into(),
                        Align::End if s.justify_items_flex => "flow-end".into(),
                        _ => keyword(&s.justify_items),
                    };
                    format!("{prefix}{kw}")
                }
            }
        },
        "justify-self" => {
            if s.anchor.as_ref().is_some_and(|a| a.center[0]) {
                let prefix = if s.justify_self_safe {
                    "safe "
                } else if s.justify_self_unsafe || s.anchor.as_ref().is_some_and(|a| a.center_unsafe[0]) {
                    "unsafe "
                } else {
                    ""
                };
                format!("{prefix}anchor-center")
            } else {
                match s.justify_self {
                    None => "auto".into(),
                    Some(a) => {
                        let prefix = if s.justify_self_safe { "safe " } else if s.justify_self_unsafe { "unsafe " } else { "" };
                        if s.justify_self_normal {
                            format!("{prefix}normal")
                        } else if s.justify_self_baseline == 1 {
                            "baseline".into()
                        } else if s.justify_self_baseline == 2 {
                            "last baseline".into()
                        } else {
                            let kw = match a {
                                Align::Start if s.justify_self_flex => "flow-start".into(),
                                Align::End if s.justify_self_flex => "flow-end".into(),
                                _ => keyword(&a),
                            };
                            format!("{prefix}{kw}")
                        }
                    }
                }
            }
        }
        "place-content" => {
            let a = css_value(s, "align-content")?;
            let j = css_value(s, "justify-content")?;
            if a == j { a } else { format!("{a} {j}") }
        }
        "place-items" => {
            let a = css_value(s, "align-items")?;
            let j = css_value(s, "justify-items")?;
            if a == j { a } else { format!("{a} {j}") }
        }
        "place-self" => {
            let a = css_value(s, "align-self")?;
            let j = css_value(s, "justify-self")?;
            if a == j { a } else { format!("{a} {j}") }
        }
        "fit-tolerance" => match &s.fit_tolerance {
            None => "normal".into(),
            Some(l) if l.resolve(0.0).is_infinite() => "infinite".into(),
            Some(l) => length(l),
        },
        "grid-template-columns" | "grid-template-rows" => {
            if !s.animated {
                return None;
            }
            let list = if property == "grid-template-columns" { &s.grid_template_columns } else { &s.grid_template_rows };
            let fmt_ts = |ts: &crate::TrackSize| -> String {
                match ts {
                    crate::TrackSize::Len(l) => length(l),
                    crate::TrackSize::Fr(f) => format!("{}fr", number(*f)),
                    crate::TrackSize::Auto => "auto".into(),
                    crate::TrackSize::MinContent => "min-content".into(),
                    crate::TrackSize::MaxContent => "max-content".into(),
                    crate::TrackSize::FitContent(l) => format!("fit-content({})", length(l)),
                }
            };
            let fmt_track = |t: &crate::Track| -> String {
                if t.min == t.max {
                    fmt_ts(&t.max)
                } else if t.min == crate::TrackSize::Auto && matches!(t.max, crate::TrackSize::Fr(_) | crate::TrackSize::FitContent(_)) {
                    fmt_ts(&t.max)
                } else {
                    format!("minmax({}, {})", fmt_ts(&t.min), fmt_ts(&t.max))
                }
            };
            let is_intrinsic_track = |t: &crate::Track| !matches!(t.min, crate::TrackSize::Len(_)) && !matches!(t.max, crate::TrackSize::Len(_));
            if list.is_empty() {
                "none".into()
            } else if list.subgrid {
                let mut parts = vec!["subgrid".to_string()];
                for i in 0..list.subgrid_lines {
                    let names: Vec<&str> = list.names.iter().filter(|(_, idx)| *idx == i).map(|(n, _)| n.as_str()).collect();
                    parts.push(format!("[{}]", names.join(" ")));
                }
                parts.join(" ")
            } else if !s.grid_lanes && list.auto_repeat.as_ref().is_some_and(|(_, ts, _)| ts.iter().any(is_intrinsic_track)) {
                "none".into()
            } else {
                let mut parts: Vec<String> = Vec::new();
                let total_slots = list.tracks.len() + list.auto_repeat.as_ref().map_or(0, |a| a.1.len());
                let emit_names = |parts: &mut Vec<String>, names: &[(String, usize)], idx: usize| {
                    let ns: Vec<&str> = names.iter().filter(|(_, i)| *i == idx).map(|(n, _)| n.as_str()).collect();
                    if !ns.is_empty() {
                        parts.push(format!("[{}]", ns.join(" ")));
                    }
                };
                if let Some((at, rep, fit)) = &list.auto_repeat {
                    for i in 0..*at {
                        emit_names(&mut parts, &list.names, i);
                        parts.push(fmt_track(&list.tracks[i]));
                    }
                    emit_names(&mut parts, &list.names, *at);
                    let mut inner: Vec<String> = Vec::new();
                    for (ri, rt) in rep.iter().enumerate() {
                        emit_names(&mut inner, &list.repeat_names, ri);
                        inner.push(fmt_track(rt));
                    }
                    emit_names(&mut inner, &list.repeat_names, rep.len());
                    let kw = if *fit { "auto-fit" } else { "auto-fill" };
                    parts.push(format!("repeat({kw}, {})", inner.join(" ")));
                    for i in *at..list.tracks.len() {
                        emit_names(&mut parts, &list.names, i + rep.len());
                        parts.push(fmt_track(&list.tracks[i]));
                    }
                    emit_names(&mut parts, &list.names, total_slots);
                } else {
                    for (i, tr) in list.tracks.iter().enumerate() {
                        emit_names(&mut parts, &list.names, i);
                        parts.push(fmt_track(tr));
                    }
                    emit_names(&mut parts, &list.names, list.tracks.len());
                }
                parts.join(" ")
            }
        }
        "grid-auto-columns" | "grid-auto-rows" => {
            let tracks = if property == "grid-auto-columns" { &s.grid_auto_columns } else { &s.grid_auto_rows };
            if tracks.is_empty() {
                "auto".into()
            } else {
                let fmt_ts = |ts: &crate::TrackSize| -> String {
                    match ts {
                        crate::TrackSize::Len(l) => length(l),
                        crate::TrackSize::Fr(f) => format!("{}fr", number(*f)),
                        crate::TrackSize::Auto => "auto".into(),
                        crate::TrackSize::MinContent => "min-content".into(),
                        crate::TrackSize::MaxContent => "max-content".into(),
                        crate::TrackSize::FitContent(l) => format!("fit-content({})", length(l)),
                    }
                };
                tracks
                    .iter()
                    .map(|t| {
                        if t.min == t.max {
                            fmt_ts(&t.max)
                        } else if t.min == crate::TrackSize::Auto && matches!(t.max, crate::TrackSize::Fr(_) | crate::TrackSize::FitContent(_)) {
                            fmt_ts(&t.max)
                        } else {
                            format!("minmax({}, {})", fmt_ts(&t.min), fmt_ts(&t.max))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        }
        "grid-auto-flow" => match (s.grid_flow_column, s.grid_flow_dense) {
            (false, false) => "row".into(),
            (false, true) => "dense".into(),
            (true, false) => "column".into(),
            (true, true) => "column dense".into(),
        },
        "grid-column-start" | "grid-column-end" | "grid-row-start" | "grid-row-end" => {
            let line = match property {
                "grid-column-start" => &s.grid_column[0],
                "grid-column-end" => &s.grid_column[1],
                "grid-row-start" => &s.grid_row[0],
                _ => &s.grid_row[1],
            };
            match line {
                crate::GridLine::Auto => "auto".into(),
                crate::GridLine::Line(n) => n.to_string(),
                crate::GridLine::Span(n) => format!("span {n}"),
                crate::GridLine::Named(name) => name.clone(),
                crate::GridLine::NamedNth(name, n) => format!("{n} {name}"),
                crate::GridLine::SpanNamed(name, 1) => format!("span {name}"),
                crate::GridLine::SpanNamed(name, n) => format!("span {n} {name}"),
            }
        }
        "grid-template-areas" => {
            if s.grid_template_areas.is_empty() {
                "none".into()
            } else {
                s.grid_template_areas
                    .iter()
                    .map(|row| {
                        let cells: Vec<&str> = row.iter().map(|c| if c.is_empty() { "." } else { c.as_str() }).collect();
                        format!("\"{}\"", cells.join(" "))
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        }
        "__animated" => if s.animated { "1" } else { "0" }.into(),
        "order" => s.order.to_string(),
        "row-gap" | "grid-row-gap" => if s.row_gap_normal { "normal".into() } else { length(&s.row_gap) },
        "column-gap" | "grid-column-gap" => if s.column_gap_normal { "normal".into() } else { length(&s.column_gap) },
        "gap" | "grid-gap" => {
            let r = if s.row_gap_normal { "normal".into() } else { length(&s.row_gap) };
            let c = if s.column_gap_normal { "normal".into() } else { length(&s.column_gap) };
            if r == c { r } else { format!("{r} {c}") }
        }
        "column-count" => s.column_count.map_or_else(|| "auto".into(), |n| n.to_string()),
        "column-width" => s.column_width.map_or_else(|| "auto".into(), px),
        "column-height" => s.column_height.map_or_else(|| "auto".into(), px),
        "column-wrap" => match s.column_wrap {
            1 => "nowrap",
            2 => "wrap",
            _ => "auto",
        }
        .into(),
        "columns" => {
            let base = match (s.column_width, s.column_count) {
                (None, None) => "auto".into(),
                (Some(w), None) => px(w),
                (None, Some(c)) => c.to_string(),
                (Some(w), Some(c)) => format!("{} {c}", px(w)),
            };
            match s.column_height {
                Some(h) => format!("{base} / {}", px(h)),
                None => base,
            }
        }
        "column-span" => if s.column_span {
            "all"
        } else if s.column_span_auto {
            "auto"
        } else {
            "none"
        }
        .into(),
        "column-fill" => match s.column_fill {
            1 => "auto",
            2 => "balance-all",
            _ => "balance",
        }
        .into(),
        "break-before" => break_keyword(s.break_before).into(),
        "break-after" => break_keyword(s.break_after).into(),
        "break-inside" => break_keyword(s.break_inside).into(),
        "page-break-before" => page_break_keyword(s.break_before).into(),
        "page-break-after" => page_break_keyword(s.break_after).into(),
        "page-break-inside" => if matches!(s.break_inside, 1 | 3) { "avoid" } else { "auto" }.into(),
        "orphans" => s.orphans.to_string(),
        "widows" => s.widows.to_string(),
        "box-decoration-break" => match s.box_decoration_break {
            BoxDecorationBreak::Slice => "slice",
            BoxDecorationBreak::Clone => "clone",
        }
        .into(),
        "letter-spacing" => match &s.letter_spacing_len {
            Some(l) if l.has_percentage() => length(l),
            _ => if s.letter_spacing == 0.0 { "normal".into() } else { px(s.letter_spacing) },
        },
        "word-spacing" => match &s.word_spacing_len {
            Some(l) if l.has_percentage() => length(l),
            _ => px(s.word_spacing),
        },
        "hanging-punctuation" => {
            if s.hanging_punctuation == 0 {
                "none".into()
            } else {
                let mut parts = Vec::new();
                if s.hanging_punctuation & 1 != 0 {
                    parts.push("first");
                }
                if s.hanging_punctuation & 4 != 0 {
                    parts.push("force-end");
                } else if s.hanging_punctuation & 8 != 0 {
                    parts.push("allow-end");
                }
                if s.hanging_punctuation & 2 != 0 {
                    parts.push("last");
                }
                parts.join(" ")
            }
        }
        "border-collapse" => if s.border_collapse { "collapse" } else { "separate" }.into(),
        "empty-cells" => if s.empty_cells_hide { "hide" } else { "show" }.into(),
        "table-layout" => if s.table_layout_fixed { "fixed" } else { "auto" }.into(),
        "caption-side" => if s.caption_bottom { "bottom" } else { "top" }.into(),
        "transform" => match s.resolve_transform_prop_4x4(0.0, 0.0) {
            Some(mut m) => {
                m[12] *= inv;
                m[13] *= inv;
                m[14] *= inv;
                m[3] /= inv;
                m[7] /= inv;
                m[11] /= inv;
                crate::serialize_transform_matrix(&m)
            }
            None => "none".into(),
        },
        "translate" => match &s.own_translate {
            Some(tr) => {
                let mut parts = vec![length(&tr[0]), length(&tr[1]), length(&tr[2])];
                if parts[2] == "0px" {
                    parts.pop();
                    if parts[1] == "0px" {
                        parts.pop();
                    }
                }
                parts.join(" ")
            }
            None => "none".into(),
        },
        "rotate" => match s.own_rotate_raw {
            Some(([x, y, z], deg, is_3d)) => {
                if !is_3d {
                    format!("{}deg", number(deg))
                } else if y == 0.0 && z == 0.0 && x != 0.0 {
                    format!("x {}deg", number(if x < 0.0 { -deg } else { deg }))
                } else if x == 0.0 && z == 0.0 && y != 0.0 {
                    format!("y {}deg", number(if y < 0.0 { -deg } else { deg }))
                } else if x == 0.0 && y == 0.0 && z != 0.0 {
                    format!("{}deg", number(if z < 0.0 { -deg } else { deg }))
                } else {
                    format!("{} {} {} {}deg", number(x), number(y), number(z), number(deg))
                }
            }
            None => match &s.own_rotate {
                Some(m) => crate::transform_interp::rotate_text(m),
                None => "none".into(),
            },
        },
        "scale" => match s.own_scale {
            Some([x, y, z]) => {
                let mut parts = vec![number(x), number(y), number(z)];
                if z == 1.0 {
                    parts.pop();
                    if x == y {
                        parts.pop();
                    }
                }
                parts.join(" ")
            }
            None => "none".into(),
        },
        "transform-box" => s.transform_box.as_str().into(),
        "transform-origin" => {
            if s.transform_origin_z.abs() < 1e-6 {
                format!("{} {}", length(&s.transform_origin[0]), length(&s.transform_origin[1]))
            } else {
                format!("{} {} {}", length(&s.transform_origin[0]), length(&s.transform_origin[1]), px(s.transform_origin_z))
            }
        }
        "transform-style" => if s.preserve_3d_computed { "preserve-3d" } else { "flat" }.into(),
        "backface-visibility" => if s.backface_hidden { "hidden" } else { "visible" }.into(),
        "perspective" => match s.perspective {
            Some(d) => px(d * inv),
            None => "none".into(),
        },
        "perspective-origin" => format!("{} {}", length(&s.perspective_origin[0]), length(&s.perspective_origin[1])),
        "object-fit" => match s.object_fit {
            crate::ObjectFit::Fill => "fill",
            crate::ObjectFit::Contain => "contain",
            crate::ObjectFit::Cover => "cover",
            crate::ObjectFit::None => "none",
            crate::ObjectFit::ScaleDown => "scale-down",
            crate::ObjectFit::CoverScaleDown => "cover scale-down",
        }
        .into(),
        "image-orientation" => match s.image_orientation {
            crate::ImageOrientation::FromImage => "from-image",
            crate::ImageOrientation::None => "none",
        }
        .into(),
        "image-rendering" => match s.image_rendering {
            crate::ImageRendering::Auto => "auto",
            crate::ImageRendering::Smooth => "smooth",
            crate::ImageRendering::HighQuality => "high-quality",
            crate::ImageRendering::CrispEdges => "crisp-edges",
            crate::ImageRendering::Pixelated => "pixelated",
        }
        .into(),
        "object-position" => format!("{} {}", length(&s.object_position[0]), length(&s.object_position[1])),
        "zoom" => number(s.zoom),
        "tab-size" => if s.tab_size.1 { px(s.tab_size.0) } else { number(s.tab_size.0) },
        "__effective-zoom" => format!("{}", s.effective_zoom),
        "color-scheme" => s.color_scheme.as_deref().unwrap_or("normal").into(),
        "will-change" => s.will_change.as_deref().unwrap_or("auto").into(),
        "pointer-events" => if s.pointer_events { "auto" } else { "none" }.into(),
        "user-select" | "-webkit-user-select" => s.user_select.as_str().into(),
        "cursor" => s.cursor_full.as_deref().unwrap_or(s.cursor).into(),
        "overscroll-behavior-x" => s.overscroll_x.into(),
        "overscroll-behavior-y" => s.overscroll_y.into(),
        "overscroll-behavior-inline" => (if wm == 0 { s.overscroll_x } else { s.overscroll_y }).into(),
        "overscroll-behavior-block" => (if wm == 0 { s.overscroll_y } else { s.overscroll_x }).into(),
        "overscroll-behavior" => if s.overscroll_x == s.overscroll_y { s.overscroll_x.into() } else { format!("{} {}", s.overscroll_x, s.overscroll_y) },
        "container-type" => {
            let mut parts: Vec<&'static str> = Vec::with_capacity(3);
            match s.container_type & 0x3 {
                1 => parts.push("inline-size"),
                2 => parts.push("size"),
                _ => {}
            }
            if (s.container_type & 0x4) != 0 {
                parts.push("scroll-state");
            }
            if (s.container_type & 0x8) != 0 {
                parts.push("anchored");
            }
            if parts.is_empty() { "normal".into() } else { parts.join(" ") }
        }
        "overflow-clip-margin" => {
            let (b, len) = s.overflow_clip_margin;
            let lstr = px(len);
            match b {
                1 if lstr == "0px" => "content-box".into(),
                1 => format!("content-box {lstr}"),
                2 if lstr == "0px" => "border-box".into(),
                2 => format!("border-box {lstr}"),
                _ => lstr,
            }
        }
        "text-overflow" => {
            let fmt_to = |v: &crate::TextOverflowValue| -> String {
                match v {
                    crate::TextOverflowValue::Clip => "clip".into(),
                    crate::TextOverflowValue::Ellipsis => "ellipsis".into(),
                    crate::TextOverflowValue::String(t) => format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\"")),
                }
            };
            if s.text_overflow_two_values {
                format!("{} {}", fmt_to(&s.text_overflow.0), fmt_to(&s.text_overflow.1))
            } else {
                fmt_to(&s.text_overflow.1)
            }
        }
        "scroll-marker-group" => match s.scroll_marker_group {
            crate::ScrollMarkerGroup::None => "none".into(),
            crate::ScrollMarkerGroup::BeforeLinks => "before links".into(),
            crate::ScrollMarkerGroup::BeforeTabs => "before tabs".into(),
            crate::ScrollMarkerGroup::AfterLinks => "after links".into(),
            crate::ScrollMarkerGroup::AfterTabs => "after tabs".into(),
        },
        "scroll-target-group" => if s.scroll_target_group_auto { "auto" } else { "none" }.into(),
        "object-view-box" => match &s.object_view_box {
            crate::ObjectViewBox::None => "none".into(),
            crate::ObjectViewBox::Inset([t, r, b, l]) => {
                // ObjectViewBox lengths are already unzoomed (natural image coordinates).
                let sides = [
                    length_scaled(t, 1.0),
                    length_scaled(r, 1.0),
                    length_scaled(b, 1.0),
                    length_scaled(l, 1.0),
                ];
                format!("inset({})", four(sides))
            }
        },
        "content" => s.content_value.as_deref().unwrap_or("normal").into(),
        "container-name" => if s.container_names.is_empty() {
            "none".into()
        } else {
            s.container_names.iter().map(|n| crate::syntax::css_escape_ident(n)).collect::<Vec<_>>().join(" ")
        },
        "view-transition-name" => match s.view_transition_name.as_deref() {
            None => "none".into(),
            Some(n @ ("auto" | "match-element")) => n.into(),
            Some(n) => crate::syntax::css_escape_ident(n),
        },
        "view-transition-class" => if s.view_transition_class.is_empty() {
            "none".into()
        } else {
            s.view_transition_class.iter().map(|n| crate::syntax::css_escape_ident(n)).collect::<Vec<_>>().join(" ")
        },
        "view-transition-group" => match s.view_transition_group.as_deref() {
            None => "normal".into(),
            Some(n @ ("contain" | "nearest")) => n.into(),
            Some(n) => crate::syntax::css_escape_ident(n),
        },
        "container" => {
            let name = if s.container_names.is_empty() {
                "none".to_string()
            } else {
                s.container_names.iter().map(|n| crate::syntax::css_escape_ident(n)).collect::<Vec<_>>().join(" ")
            };
            let mut ct_parts: Vec<&'static str> = Vec::with_capacity(3);
            match s.container_type & 0x3 {
                1 => ct_parts.push("inline-size"),
                2 => ct_parts.push("size"),
                _ => {}
            }
            if (s.container_type & 0x4) != 0 {
                ct_parts.push("scroll-state");
            }
            if (s.container_type & 0x8) != 0 {
                ct_parts.push("anchored");
            }
            if ct_parts.is_empty() {
                name
            } else {
                format!("{name} / {}", ct_parts.join(" "))
            }
        }
        "text-box-trim" => s.text_box_trim.as_str().into(),
        "text-box-edge" => s.text_box_edge.canonical_string(),
        "text-box" => {
            let t = s.text_box_trim.as_str();
            let e = s.text_box_edge.canonical_string();
            match (t, e.as_str()) {
                ("none", "auto") => "normal".into(),
                ("trim-both", "auto") => "trim-both".into(),
                ("trim-both", _) => e,
                (_, "auto") => t.into(),
                _ => format!("{t} {e}"),
            }
        }
        // CSS Scroll Snap 1 (§5.1, §6.1, §6.2, §4).
        "scroll-snap-type" => match s.snap.axes {
            0 => "none".into(),
            a => {
                let vertical = s.writing_mode != 0;
                let axis = if s.snap.pair {
                    "pair"
                } else {
                    match (a, s.snap.logical) {
                        (1 | 2, true) => if (a == 1) != vertical { "inline" } else { "block" },
                        (1, _) => "x",
                        (2, _) => "y",
                        _ => "both",
                    }
                };
                if s.snap.mandatory { format!("{axis} mandatory") } else { axis.into() }
            }
        },
        "scroll-snap-align" => {
            let w = |a: crate::SnapAlign| match a {
                crate::SnapAlign::None => "none",
                crate::SnapAlign::Start => "start",
                crate::SnapAlign::End => "end",
                crate::SnapAlign::Center => "center",
            };
            let [b, i] = s.snap.align;
            if b == i { w(b).into() } else { format!("{} {}", w(b), w(i)) }
        }
        "scroll-snap-stop" => if s.snap.always { "always" } else if s.snap.stop_before { "before" } else { "normal" }.into(),
        "scroll-initial-target" => if s.snap.initial_target { "nearest" } else { "none" }.into(),
        p if p.starts_with("scroll-margin") || p.starts_with("scroll-padding") => {
            let margin = p.starts_with("scroll-margin");
            // Lengths keep more digits than other values here (10.4375px).
            let fine = |n: f32| {
                let r = ((n * inv) as f64 * 1e5).round() / 1e5;
                if r == r.trunc() { format!("{}px", r as i64) } else { format!("{r}px") }
            };
            let one = |i: usize| -> String {
                if margin { return fine(s.snap.margin[i]); }
                match s.snap.padding[i].as_ref() {
                    None => "auto".into(),
                    // scroll-padding is non-negative: a calc() below 0 is
                    // clamped (CSS Values 4 §10.12).
                    Some(Length::Lin(lin)) if !lin.has_pct && lin.pct == 0.0 => fine(lin.px.max(0.0)),
                    Some(l) => length(l),
                }
            };
            let rest = p.trim_start_matches(if margin { "scroll-margin" } else { "scroll-padding" });
            // Physical sides of the logical ones (CSS Logical 1 §4).
            let (is, ie) = crate::props::logical_side_indices("inline", rtl, wm).unwrap();
            let (bs, be) = crate::props::logical_side_indices("block", rtl, wm).unwrap();
            let pair = |a: usize, b: usize| { let (x, y) = (one(a), one(b)); if x == y { x } else { format!("{x} {y}") } };
            match rest {
                "" => {
                    let v = [0, 1, 2, 3].map(one);
                    if v[1] == v[3] {
                        if v[0] == v[2] { if v[0] == v[1] { v[0].clone() } else { format!("{} {}", v[0], v[1]) } } else { format!("{} {} {}", v[0], v[1], v[2]) }
                    } else { v.join(" ") }
                }
                "-top" => one(0),
                "-right" => one(1),
                "-bottom" => one(2),
                "-left" => one(3),
                "-inline" => pair(is, ie),
                "-block" => pair(bs, be),
                "-inline-start" => one(is),
                "-inline-end" => one(ie),
                "-block-start" => one(bs),
                "-block-end" => one(be),
                _ => return None,
            }
        }
        p => return crate::svgprops::value(s, p),
    })
}

fn break_keyword(v: u8) -> &'static str {
    match v {
        1 => "avoid",
        2 => "avoid-column",
        3 => "avoid-page",
        4 => "avoid-region",
        5 => "column",
        6 => "page",
        7 => "always",
        8 => "left",
        9 => "right",
        10 => "recto",
        11 => "verso",
        12 => "all",
        13 => "region",
        _ => "auto",
    }
}

fn page_break_keyword(v: u8) -> &'static str {
    match v {
        1 | 3 => "avoid",
        6 | 7 => "always",
        8 => "left",
        9 => "right",
        _ => "auto",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_layers() {
        let html = "<style>#a { background: url(x.png) no-repeat right 12px center / 16px } #b { background-image: url(a.png), url(b.png); background-repeat: repeat-x, space round; background-position: 10px 20%, bottom }</style><div id=a></div><div id=b></div>";
        use slop_html::Document;
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = crate::MediaEnv { width: 1000.0, height: 800.0, device_pixel_ratio: 1.0 };
        let styles = crate::style_document(&doc, &sheets, &env);
        let get = |id: &str, p: &str| {
            let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
            css_value(styles[n].as_deref().unwrap(), p).unwrap()
        };
        assert_eq!(get("a", "background-position"), "calc(100% - 12px) 50%");
        assert_eq!(get("a", "background-repeat"), "no-repeat");
        assert_eq!(get("a", "background-size"), "16px auto");
        assert_eq!(get("b", "background-repeat"), "repeat-x, space round");
        assert_eq!(get("b", "background-position"), "10px 20%, 50% 100%");
        assert_eq!(get("b", "background-position-y"), "20%, 100%");
        // text-decoration-line is the element's own, not inherited.
        let html = "<style>#p { text-decoration: underline overline } #q { text-decoration-line: line-through }</style><div id=p><span id=c>c</span></div><div id=q></div>";
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let styles = crate::style_document(&doc, &sheets, &env);
        let line = |id: &str| {
            let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
            css_value(styles[n].as_deref().unwrap(), "text-decoration-line").unwrap()
        };
        assert_eq!((line("p").as_str(), line("c").as_str(), line("q").as_str()), ("underline overline", "none", "line-through"));
    }

    #[test]
    fn values() {
        let mut s = ComputedStyle::initial();
        s.display = crate::Display::InlineBlock;
        s.opacity = 0.5;
        s.margin[3] = Size::Len(Length::px(12.0));
        s.color = Color::rgb(1, 2, 3);
        assert_eq!(css_value(&s, "display").as_deref(), Some("inline-block"));
        assert_eq!(css_value(&s, "opacity").as_deref(), Some("0.5"));
        assert_eq!(css_value(&s, "margin-left").as_deref(), Some("12px"));
        assert_eq!(css_value(&s, "color").as_deref(), Some("rgb(1, 2, 3)"));
        assert_eq!(css_value(&s, "position").as_deref(), Some("static"));
        assert_eq!(css_value(&s, "mask"), None);
    }

    #[test]
    fn filter_and_backdrop_filter_from_stylesheet() {
        let html = "<style>
            #g { backdrop-filter: blur(10px) saturate(1.4); filter: blur(4px) contrast(1.2); }
            #c { backdrop-filter: inherit; filter: none; }
        </style><div id=g><span id=c></span></div>";
        use slop_html::Document;
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = crate::MediaEnv { width: 1000.0, height: 800.0, device_pixel_ratio: 1.0 };
        let styles = crate::style_document(&doc, &sheets, &env);
        let get = |id: &str, p: &str| {
            let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
            css_value(styles[n].as_deref().unwrap(), p)
        };
        assert_eq!(get("g", "backdrop-filter").as_deref(), Some("blur(10px) saturate(1.4)"));
        assert_eq!(get("g", "-webkit-backdrop-filter").as_deref(), Some("blur(10px) saturate(1.4)"));
        assert_eq!(get("g", "filter").as_deref(), Some("blur(4px) contrast(1.2)"));
        assert_eq!(get("c", "backdrop-filter").as_deref(), Some("blur(10px) saturate(1.4)"));
        assert_eq!(get("c", "filter").as_deref(), Some("none"));
    }

    #[test]
    fn filter_parsing_defaults_clamping_and_ordered_ops() {
        let html = "<style>
            #a { color: rgb(10, 20, 30); filter: blur() brightness() contrast() grayscale() hue-rotate() invert() opacity() saturate() sepia(); }
            #b { color: red; filter: hue-rotate(0.5turn) grayscale(200%) opacity(50%) drop-shadow(4px 8px); }
            #c { filter: blur(4px) contrast(1.5) drop-shadow(1px 2px 3px blue) drop-shadow(5px 6px green) hue-rotate(-90deg); }
            #bad1 { filter: blur(-1px); }
            #bad2 { filter: brightness(-0.5); }
            #bad3 { filter: hue-rotate(90); }
            #bad4 { filter: drop-shadow(1px 2px 3px 4px red); }
        </style><div id=a></div><div id=b></div><div id=c></div><div id=bad1></div><div id=bad2></div><div id=bad3></div><div id=bad4></div>";
        use slop_html::Document;
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = crate::MediaEnv { width: 1000.0, height: 800.0, device_pixel_ratio: 1.0 };
        let styles = crate::style_document(&doc, &sheets, &env);
        let style_of = |id: &str| {
            let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
            styles[n].as_deref().unwrap()
        };
        assert_eq!(
            css_value(style_of("a"), "filter").as_deref(),
            Some("blur(0px) brightness(1) contrast(1) grayscale(1) hue-rotate(0deg) invert(1) opacity(1) saturate(1) sepia(1)")
        );
        assert_eq!(
            css_value(style_of("b"), "filter").as_deref(),
            Some("hue-rotate(180deg) grayscale(1) opacity(0.5) drop-shadow(rgb(255, 0, 0) 4px 8px 0px)")
        );
        let ops = style_of("c").filter.as_deref().expect("ordered filter ops");
        assert_eq!(ops.len(), 5);
        assert_eq!(ops[0], crate::FilterOp::Blur(4.0));
        assert_eq!(ops[1], crate::FilterOp::Contrast(1.5));
        assert!(matches!(ops[2], crate::FilterOp::DropShadow { x: 1.0, y: 2.0, blur: 3.0, .. }));
        assert!(matches!(ops[3], crate::FilterOp::DropShadow { x: 5.0, y: 6.0, blur: 0.0, .. }));
        assert_eq!(ops[4], crate::FilterOp::HueRotate(-90.0));
        for bad in ["bad1", "bad2", "bad3", "bad4"] {
            assert!(css_value(style_of(bad), "filter").is_none_or(|v| v == "none"), "{bad} should be rejected");
            assert!(style_of(bad).filter.is_none(), "{bad} should have no filter ops");
        }
    }

    #[test]
    fn logical_properties_and_shorthands() {
        let html = "<style>
            #h {
                color: lime;
                margin-block: 10px 20px;
                margin-inline: 15px 15px;
                padding-block: 4px 8px;
                inset-inline: 5px auto;
                border-block: 2px solid currentcolor;
                border-inline-start: 3px dashed rgb(1, 2, 3);
                border-inline-end: 3px dashed rgb(1, 2, 3);
                border-start-start-radius: 6px;
                border-top-right-radius: 9px;
            }
            #v {
                writing-mode: vertical-rl;
                direction: rtl;
                margin-block-start: 1px;
                margin-block-end: 2px;
                margin-inline-start: 3px;
                margin-inline-end: 4px;
                border-start-start-radius: 7px;
            }
        </style><div id=h></div><div id=v></div>";
        use slop_html::Document;
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = crate::MediaEnv { width: 1000.0, height: 800.0, device_pixel_ratio: 1.0 };
        let styles = crate::style_document(&doc, &sheets, &env);
        let get = |id: &str, p: &str| {
            let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
            css_value(styles[n].as_deref().unwrap(), p)
        };
        assert_eq!(get("h", "margin-block-start").as_deref(), Some("10px"));
        assert_eq!(get("h", "margin-block-end").as_deref(), Some("20px"));
        assert_eq!(get("h", "margin-block").as_deref(), Some("10px 20px"));
        assert_eq!(get("h", "margin-inline").as_deref(), Some("15px"));
        assert_eq!(get("h", "padding-block").as_deref(), Some("4px 8px"));
        assert_eq!(get("h", "inset-inline").as_deref(), Some("5px auto"));
        assert_eq!(get("h", "border-block-color").as_deref(), Some("rgb(0, 255, 0)"));
        assert_eq!(get("h", "border-block-width").as_deref(), Some("2px"));
        assert_eq!(get("h", "border-block-style").as_deref(), Some("solid"));
        assert_eq!(get("h", "border-block").as_deref(), Some("2px solid rgb(0, 255, 0)"));
        assert_eq!(get("h", "border-block-start").as_deref(), Some("2px solid rgb(0, 255, 0)"));
        assert_eq!(get("h", "border-inline").as_deref(), Some("3px dashed rgb(1, 2, 3)"));
        assert_eq!(get("h", "border").as_deref(), Some(""));
        assert_eq!(get("h", "border-start-start-radius").as_deref(), Some("6px"));
        assert_eq!(get("h", "border-top-left-radius").as_deref(), Some("6px"));
        assert_eq!(get("h", "border-top-right-radius").as_deref(), Some("9px"));
        // vertical-rl + rtl: block-start=right, block-end=left, inline-start=bottom, inline-end=top
        assert_eq!(get("v", "margin-right").as_deref(), Some("1px"));
        assert_eq!(get("v", "margin-left").as_deref(), Some("2px"));
        assert_eq!(get("v", "margin-bottom").as_deref(), Some("3px"));
        assert_eq!(get("v", "margin-top").as_deref(), Some("4px"));
        assert_eq!(get("v", "margin-block").as_deref(), Some("1px 2px"));
        assert_eq!(get("v", "margin-inline").as_deref(), Some("3px 4px"));
        assert_eq!(get("v", "border-start-start-radius").as_deref(), Some("7px"));
        assert_eq!(get("v", "border-bottom-right-radius").as_deref(), Some("7px"));
        // Canonical serialization of logical border shorthands.
        let canon = |prop: &str, val: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
            crate::syntax::canonical(prop, &decls[0].value)
        };
        assert_eq!(canon("border-block-start", "green double thin").as_deref(), Some("thin double green"));
        assert_eq!(canon("border-block-color", "rgb(2, 3, 4) rgb(2, 3, 4)").as_deref(), Some("rgb(2, 3, 4)"));
        assert_eq!(canon("border-block-style", "hidden hidden").as_deref(), Some("hidden"));
        assert_eq!(canon("border-block-width", "10px 10px").as_deref(), Some("10px"));
    }

    #[test]
    fn consecutive_token_serialization_and_escape() {
        use slop_css::{ComponentValue as CV, Token};
        let pair = |a: CV, b: CV| serialize_custom_values(&[a, b]);
        assert_eq!(pair(CV::Token(Token::Ident("foo".into())), CV::Token(Token::Ident("bar".into()))), "foo/**/bar");
        assert_eq!(pair(CV::Token(Token::Ident("foo".into())), CV::Block { open: '(', values: vec![] }), "foo/**/()");
        assert_eq!(pair(CV::Token(Token::AtKeyword("foo".into())), CV::Token(Token::Number(123.0, true))), "@foo/**/123");
        assert_eq!(pair(CV::Token(Token::Hash("foo".into(), true)), CV::Token(Token::Cdc)), "#foo/**/-->");
        assert_eq!(pair(CV::Token(Token::Dimension(123.0, "foo".into())), CV::Token(Token::Ident("bar".into()))), "123foo/**/bar");
        assert_eq!(pair(CV::Token(Token::Number(123.0, true)), CV::Token(Token::Delim('%'))), "123/**/%");
        assert_eq!(pair(CV::Token(Token::Delim('.')), CV::Token(Token::Number(123.0, true))), "./**/123");
        assert_eq!(pair(CV::Token(Token::Delim('+')), CV::Token(Token::Dimension(123.0, "em".into()))), "+/**/123em");
        assert_eq!(pair(CV::Token(Token::Delim('/')), CV::Token(Token::Delim('*'))), "//**/*");
        assert_eq!(pair(CV::Token(Token::Delim('-')), CV::Token(Token::Delim('-'))), "-/**/-");
        assert_eq!(pair(CV::Token(Token::Delim('@')), CV::Token(Token::Ident("bar".into()))), "@/**/bar");
        // No comment needed when tokens cannot merge.
        assert_eq!(pair(CV::Token(Token::Str("a".into())), CV::Token(Token::Ident("b".into()))), "\"a\"b");
        // Identifier escaping (CSSOM §2.1).
        assert_eq!(escape_ident("abc{}oops"), "abc\\{\\}oops");
        assert_eq!(escape_ident("123"), "\\31 23");
        assert_eq!(escape_ident("-"), "\\-");
        assert_eq!(escape_ident("-0a"), "-\\30 a");
    }

    #[test]
    fn css_break_properties_parsing_inheritance_and_computed() {
        let html = "<style>
            #p { orphans: 4; widows: 3; box-decoration-break: clone; break-before: avoid-column; break-after: recto; break-inside: avoid-page; }
            #calc { orphans: calc(1 + 234); widows: calc(-5); }
            #bad { orphans: 0; widows: -1; box-decoration-break: auto; break-before: none; break-inside: region; }
            #frac { orphans: 1.5; widows: 2.0; }
        </style><div id=p><div id=c></div></div><div id=calc></div><div id=bad></div><div id=frac></div>";
        use slop_html::Document;
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = crate::MediaEnv { width: 1000.0, height: 800.0, device_pixel_ratio: 1.0 };
        let styles = crate::style_document(&doc, &sheets, &env);
        let get = |id: &str, p: &str| {
            let n = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id))).unwrap();
            css_value(styles[n].as_deref().unwrap(), p)
        };
        // Explicit values on #p
        assert_eq!(get("p", "orphans").as_deref(), Some("4"));
        assert_eq!(get("p", "widows").as_deref(), Some("3"));
        assert_eq!(get("p", "box-decoration-break").as_deref(), Some("clone"));
        assert_eq!(get("p", "break-before").as_deref(), Some("avoid-column"));
        assert_eq!(get("p", "break-after").as_deref(), Some("recto"));
        assert_eq!(get("p", "break-inside").as_deref(), Some("avoid-page"));
        // Inheritance on #c: orphans & widows inherit; box-decoration-break & break-* do not.
        assert_eq!(get("c", "orphans").as_deref(), Some("4"));
        assert_eq!(get("c", "widows").as_deref(), Some("3"));
        assert_eq!(get("c", "box-decoration-break").as_deref(), Some("slice"));
        assert_eq!(get("c", "break-before").as_deref(), Some("auto"));
        assert_eq!(get("c", "break-after").as_deref(), Some("auto"));
        assert_eq!(get("c", "break-inside").as_deref(), Some("auto"));
        // calc() evaluation and clamping to >= 1
        assert_eq!(get("calc", "orphans").as_deref(), Some("235"));
        assert_eq!(get("calc", "widows").as_deref(), Some("1"));
        // Invalid values rejected -> remain initial
        assert_eq!(get("bad", "orphans").as_deref(), Some("2"));
        assert_eq!(get("bad", "widows").as_deref(), Some("2"));
        assert_eq!(get("bad", "box-decoration-break").as_deref(), Some("slice"));
        assert_eq!(get("bad", "break-before").as_deref(), Some("auto"));
        assert_eq!(get("bad", "break-inside").as_deref(), Some("auto"));
        assert_eq!(get("frac", "orphans").as_deref(), Some("2"));
        assert_eq!(get("frac", "widows").as_deref(), Some("2"));
        // Syntax validator checks
        let valid = |prop: &str, val: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
            !decls.is_empty() && crate::syntax::valid(prop, &decls[0].value)
        };
        assert!(valid("orphans", "1"));
        assert!(valid("orphans", "234"));
        assert!(!valid("orphans", "0"));
        assert!(!valid("orphans", "-1"));
        assert!(!valid("orphans", "1.5"));
        assert!(!valid("orphans", "auto"));
        assert!(valid("widows", "1"));
        assert!(!valid("widows", "0"));
        assert!(!valid("widows", "-234"));
        assert!(valid("box-decoration-break", "slice"));
        assert!(valid("box-decoration-break", "clone"));
        assert!(!valid("box-decoration-break", "auto"));
        assert!(!valid("box-decoration-break", "slice clone"));
        assert!(valid("break-before", "avoid-column"));
        assert!(valid("break-before", "recto"));
        assert!(!valid("break-before", "none"));
        assert!(!valid("break-before", "avoid region"));
        assert!(valid("break-inside", "avoid-region"));
        assert!(!valid("break-inside", "region"));
    }

    #[test]
    fn view_transition_properties_and_pseudos() {
        let valid = |prop: &str, val: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
            !decls.is_empty() && crate::syntax::valid(prop, &decls[0].value)
        };
        assert!(valid("view-transition-name", "none"));
        assert!(valid("view-transition-name", "match-element"));
        assert!(valid("view-transition-name", "maTch-element"));
        assert!(valid("view-transition-name", "hero"));
        assert!(!valid("view-transition-name", "default"));
        assert!(!valid("view-transition-name", "foo bar"));
        assert!(valid("view-transition-class", "none"));
        assert!(valid("view-transition-class", "card featured"));
        assert!(!valid("view-transition-class", "card none"));
        assert!(!valid("view-transition-class", "default"));
        assert!(valid("view-transition-group", "normal"));
        assert!(valid("view-transition-group", "contain"));
        assert!(valid("view-transition-group", "nearest"));
        assert!(valid("view-transition-group", "none"));
        assert!(valid("view-transition-group", "my-group"));
        assert!(!valid("view-transition-group", "default"));
        assert!(!valid("view-transition-group", "foo none"));

        let html = "<style>#a { view-transition-name: maTch-element; view-transition-class: card Hero; view-transition-group: Contain; } :root.s::view-transition-group(foo) { animation-duration: 3s; animation-fill-mode: forwards; }</style><div id=a></div>";
        use slop_html::Document;
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = crate::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
        let styles = crate::style_document(&doc, &sheets, &env);
        let a = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("a"))).unwrap();
        let sa = styles[a].as_deref().unwrap();
        assert_eq!(css_value(sa, "view-transition-name").as_deref(), Some("match-element"));
        assert_eq!(css_value(sa, "view-transition-class").as_deref(), Some("card Hero"));
        assert_eq!(css_value(sa, "view-transition-group").as_deref(), Some("contain"));
        let root = doc.document_element().unwrap();
        let sr = styles[root].as_deref().unwrap();
        assert_eq!(css_value(sr, "view-transition-name").as_deref(), Some("root"));
    }

    #[test]
    fn overflow_4_and_5_parsing_and_computed_values() {
        let valid = |prop: &str, val: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
            !decls.is_empty() && crate::syntax::valid(prop, &decls[0].value)
        };
        // overflow-clip-margin allows negative lengths per WPT css-overflow/parsing/overflow-clip-margin.html
        assert!(valid("overflow-clip-margin", "-10px"));
        assert!(valid("overflow-clip-margin", "content-box -10px"));
        assert!(valid("overflow-clip-margin", "border-box 10px"));
        assert!(!valid("overflow-clip-margin", "margin-box"));
        // scroll-marker-group & scroll-target-group
        assert!(valid("scroll-marker-group", "none"));
        assert!(valid("scroll-marker-group", "before"));
        assert!(valid("scroll-marker-group", "after"));
        assert!(valid("scroll-marker-group", "before tabs"));
        assert!(valid("scroll-marker-group", "after links"));
        assert!(!valid("scroll-marker-group", "links after"));
        assert!(!valid("scroll-marker-group", "before, after"));
        assert!(valid("scroll-target-group", "none"));
        assert!(valid("scroll-target-group", "auto"));
        assert!(!valid("scroll-target-group", "before"));

        let html = "<style>
            #t1 { text-overflow: \"marker string\"; }
            #t2 { text-overflow: \"-\" ellipsis; }
            #o1 { overflow: clip hidden; }
            #o2 { overflow: clip visible; }
            #o3 { overflow: hidden visible; }
            #o4 { overflow-clip-margin: -10px content-box; }
            #s1 { overflow: auto; scroll-marker-group: before; scroll-target-group: auto; }
            #s2 { overflow: auto; scroll-marker-group: after tabs; }
            #s1::scroll-marker-group { display: flex; height: 20px; }
            #s1 div::scroll-marker { content: \"\"; width: 10px; height: 10px; }
            #s1 div::scroll-marker:target-current { color: rgb(0, 128, 0); }
        </style>
        <div id=t1></div><div id=t2></div>
        <div id=o1></div><div id=o2></div><div id=o3></div><div id=o4></div>
        <div id=s1><div id=m1></div><div id=m2></div></div>
        <div id=s2></div>";
        use slop_html::Document;
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = crate::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
        let styles = crate::style_document(&doc, &sheets, &env);
        let by_id = |id: &str| {
            doc.descendants(Document::ROOT)
                .find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id)))
                .unwrap()
        };
        assert_eq!(css_value(styles[by_id("t1")].as_deref().unwrap(), "text-overflow").as_deref(), Some("\"marker string\""));
        assert_eq!(css_value(styles[by_id("t2")].as_deref().unwrap(), "text-overflow").as_deref(), Some("\"-\" ellipsis"));
        assert_eq!(css_value(styles[by_id("o1")].as_deref().unwrap(), "overflow").as_deref(), Some("clip hidden"));
        assert_eq!(css_value(styles[by_id("o2")].as_deref().unwrap(), "overflow").as_deref(), Some("clip visible"));
        assert_eq!(css_value(styles[by_id("o3")].as_deref().unwrap(), "overflow").as_deref(), Some("hidden auto"));
        assert_eq!(css_value(styles[by_id("o4")].as_deref().unwrap(), "overflow-clip-margin").as_deref(), Some("content-box -10px"));
        assert_eq!(css_value(styles[by_id("s1")].as_deref().unwrap(), "scroll-marker-group").as_deref(), Some("before links"));
        assert_eq!(css_value(styles[by_id("s1")].as_deref().unwrap(), "scroll-target-group").as_deref(), Some("auto"));
        assert_eq!(css_value(styles[by_id("s2")].as_deref().unwrap(), "scroll-marker-group").as_deref(), Some("after tabs"));
        assert!(styles.scroll_marker_group.contains_key(&by_id("s1")));
        let m1 = styles.scroll_marker.get(&by_id("m1")).expect("m1 scroll-marker");
        let m2 = styles.scroll_marker.get(&by_id("m2")).expect("m2 scroll-marker");
        assert_eq!(m1.style.color, crate::Color::rgb(0, 128, 0));
        assert_ne!(m2.style.color, crate::Color::rgb(0, 128, 0));
    }

    #[test]
    fn sizing_aspect_ratio_and_contain_intrinsic_parsing_and_computed() {
        let valid = |prop: &str, val: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
            decls.first().is_some_and(|d| crate::syntax::valid(prop, &d.value))
        };
        let canon = |prop: &str, val: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("{prop}: {val}"));
            crate::syntax::canonical(prop, &decls.first()?.value)
        };
        assert_eq!(canon("aspect-ratio", "16").as_deref(), Some("16 / 1"));
        assert_eq!(canon("aspect-ratio", "16.3 / 9.4").as_deref(), Some("16.3 / 9.4"));
        assert_eq!(canon("aspect-ratio", "16 auto").as_deref(), Some("auto 16 / 1"));
        assert_eq!(canon("aspect-ratio", "0 / 0").as_deref(), Some("0 / 0"));

        assert!(valid("contain-intrinsic-block-size", "auto none"));
        assert!(valid("contain-intrinsic-height", "auto none"));
        assert!(!valid("contain-intrinsic-size", "-1px"));
        assert!(!valid("contain-intrinsic-width", "-1px"));
        assert!(!valid("contain-intrinsic-height", "-1px"));
        assert_eq!(canon("contain-intrinsic-size", "auto 1px auto 1px").as_deref(), Some("auto 1px"));
        assert_eq!(canon("contain-intrinsic-size", "5px 5px").as_deref(), Some("5px"));

        let html = "<style>
            #ar1 { aspect-ratio: 1; }
            #ar2 { aspect-ratio: 16.3 / 9.5; }
            #ar3 { aspect-ratio: 0 auto; }
            #c1 { contain-intrinsic-size: auto 1px auto 1px; }
            #c2 { contain-intrinsic-height: auto none; }
            #c3 { contain-intrinsic-size: 2px 3.3vh; }
        </style>
        <div id=ar1></div><div id=ar2></div><div id=ar3></div>
        <div id=c1></div><div id=c2></div><div id=c3></div>";
        use slop_html::Document;
        let doc = slop_html::parse(html);
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = crate::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
        let styles = crate::style_document(&doc, &sheets, &env);
        let by_id = |id: &str| {
            doc.descendants(Document::ROOT)
                .find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id)))
                .unwrap()
        };
        assert_eq!(css_value(styles[by_id("ar1")].as_deref().unwrap(), "aspect-ratio").as_deref(), Some("1 / 1"));
        assert_eq!(css_value(styles[by_id("ar2")].as_deref().unwrap(), "aspect-ratio").as_deref(), Some("16.3 / 9.5"));
        assert_eq!(css_value(styles[by_id("ar3")].as_deref().unwrap(), "aspect-ratio").as_deref(), Some("auto 0 / 1"));
        assert_eq!(css_value(styles[by_id("c1")].as_deref().unwrap(), "contain-intrinsic-size").as_deref(), Some("auto 1px"));
        assert_eq!(css_value(styles[by_id("c2")].as_deref().unwrap(), "contain-intrinsic-height").as_deref(), Some("auto none"));
        assert_eq!(css_value(styles[by_id("c3")].as_deref().unwrap(), "contain-intrinsic-size").as_deref(), Some("2px 19.8px"));
    }
}
