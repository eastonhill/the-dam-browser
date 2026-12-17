//! CSS Backgrounds and Borders Module Level 3 §6: Border Images
//! (`border-image-source`, `border-image-slice`, `border-image-width`,
//! `border-image-outset`, `border-image-repeat`, and the `border-image`
//! shorthand).

use crate::background::{self, BgImage};
use crate::values::{Ctx, Length, non_ws, parse_length, parse_number};
use slop_css::{ComponentValue as CV, Token};

/// One side of `border-image-slice` (CSS Backgrounds 3 §6.2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BorderSlice {
    /// Image pixels (raster) or vector coordinates (SVG).
    Number(f32),
    /// Percentage of the image's height (top/bottom) or width (left/right).
    Percent(f32),
}

impl BorderSlice {
    pub fn resolve(self, dim: f32) -> f32 {
        match self {
            BorderSlice::Number(n) => n.max(0.0),
            BorderSlice::Percent(p) => (p.max(0.0) * dim / 100.0).max(0.0),
        }
    }
}

/// One side of `border-image-width` (CSS Backgrounds 3 §6.3).
#[derive(Clone, Debug, PartialEq)]
pub enum BorderImageWidth {
    /// `<length-percentage [0,∞]>`: px and/or `%` of border image area side.
    Length(Length),
    /// `<number [0,∞]>`: multiple of the computed `border-width` on that side.
    Number(f32),
    /// `auto`: intrinsic size of the corresponding slice (or computed border-width).
    Auto,
}

impl BorderImageWidth {
    pub fn scale_px(&self, factor: f32) -> Self {
        match self {
            BorderImageWidth::Length(l) => BorderImageWidth::Length(l.scale_px(factor)),
            other => other.clone(),
        }
    }
}

/// One side of `border-image-outset` (CSS Backgrounds 3 §6.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BorderImageOutset {
    /// Absolute length in CSS px.
    Px(f32),
    /// Multiple of the computed `border-width` on that side.
    Number(f32),
}

impl BorderImageOutset {
    pub fn resolve(self, border_width: f32) -> f32 {
        match self {
            BorderImageOutset::Px(px) => px.max(0.0),
            BorderImageOutset::Number(n) => (n * border_width).max(0.0),
        }
    }

    pub fn scale_px(self, factor: f32) -> Self {
        match self {
            BorderImageOutset::Px(px) => BorderImageOutset::Px(px * factor),
            other => other,
        }
    }
}

/// `border-image-repeat` mode per axis (CSS Backgrounds 3 §6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BorderImageRepeat {
    Stretch,
    Repeat,
    Round,
    Space,
}

/// Computed `border-image-*` properties of an element.
#[derive(Clone, Debug, PartialEq)]
pub struct BorderImage {
    pub source: BgImage,
    /// Top, right, bottom, left.
    pub slice: [BorderSlice; 4],
    pub fill: bool,
    /// Top, right, bottom, left.
    pub width: [BorderImageWidth; 4],
    /// Top, right, bottom, left.
    pub outset: [BorderImageOutset; 4],
    /// Horizontal (top/bottom edges & middle X), vertical (left/right edges & middle Y).
    pub repeat: [BorderImageRepeat; 2],
}

impl Default for BorderImage {
    fn default() -> Self {
        Self {
            source: BgImage::None,
            slice: [BorderSlice::Percent(100.0); 4],
            fill: false,
            width: [
                BorderImageWidth::Number(1.0),
                BorderImageWidth::Number(1.0),
                BorderImageWidth::Number(1.0),
                BorderImageWidth::Number(1.0),
            ],
            outset: [BorderImageOutset::Number(0.0); 4],
            repeat: [BorderImageRepeat::Stretch; 2],
        }
    }
}

impl BorderImage {
    /// The URL of `border-image-source`, if it is a `url(...)`.
    pub fn url(&self) -> Option<&str> {
        match &self.source {
            BgImage::Url(u) => Some(u.as_str()),
            _ => None,
        }
    }

    /// Outset distances (top, right, bottom, left) in CSS px given computed `border-width`.
    pub fn outset_px(&self, border_widths: [f32; 4]) -> [f32; 4] {
        [
            self.outset[0].resolve(border_widths[0]),
            self.outset[1].resolve(border_widths[1]),
            self.outset[2].resolve(border_widths[2]),
            self.outset[3].resolve(border_widths[3]),
        ]
    }
}

fn expand4<T: Clone>(vals: Vec<T>) -> Option<[T; 4]> {
    match vals.as_slice() {
        [a] => Some([a.clone(), a.clone(), a.clone(), a.clone()]),
        [v, h] => Some([v.clone(), h.clone(), v.clone(), h.clone()]),
        [t, h, b] => Some([t.clone(), h.clone(), b.clone(), h.clone()]),
        [t, r, b, l] => Some([t.clone(), r.clone(), b.clone(), l.clone()]),
        _ => None,
    }
}

fn is_repeat_kw(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "stretch" | "repeat" | "round" | "space")
}

/// Parse `border-image-source` (`none | <image>`).
pub fn parse_source(v: &[CV], ctx: &Ctx) -> Option<BgImage> {
    let items = non_ws(v);
    if items.len() != 1 {
        return None;
    }
    if items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        return Some(BgImage::None);
    }
    let img = background::parse_image(v, ctx);
    if img == BgImage::None {
        None
    } else {
        Some(img)
    }
}

/// Parse `border-image-slice` (`[ <number [0,∞]> | <percentage [0,∞]> ]{1,4} && fill?`).
pub fn parse_slice(v: &[CV], ctx: &Ctx) -> Option<([BorderSlice; 4], bool)> {
    let items = non_ws(v);
    if items.is_empty() || items.len() > 5 {
        return None;
    }
    let mut fill = false;
    let mut slices = Vec::with_capacity(4);
    for (idx, item) in items.iter().enumerate() {
        if item.ident().is_some_and(|w| w.eq_ignore_ascii_case("fill")) {
            // `fill` may appear before or after the 1..4 numbers, not in between.
            if fill || (idx > 0 && idx + 1 < items.len()) {
                return None;
            }
            fill = true;
            continue;
        }
        let s = match item {
            CV::Token(Token::Number(n, _)) if *n >= 0.0 => BorderSlice::Number(*n),
            CV::Token(Token::Percentage(p)) if *p >= 0.0 => BorderSlice::Percent(*p),
            CV::Function { .. } => {
                let one = std::slice::from_ref(*item);
                if let Some(len) = parse_length(one, ctx).filter(|l| l.has_percentage() && l.resolve(0.0).abs() < 1e-6) {
                    // Pure percentage math expression: `calc(20% + ...)`
                    let pct = (len.resolve(100.0)).max(0.0);
                    BorderSlice::Percent(pct)
                } else if let Some(n) = parse_number(one, ctx) {
                    BorderSlice::Number(n.max(0.0))
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        slices.push(s);
    }
    Some((expand4(slices)?, fill))
}

/// Parse `border-image-width` (`[ <length-percentage [0,∞]> | <number [0,∞]> | auto ]{1,4}`).
pub fn parse_width(v: &[CV], ctx: &Ctx) -> Option<[BorderImageWidth; 4]> {
    let items = non_ws(v);
    if items.is_empty() || items.len() > 4 {
        return None;
    }
    let mut out = Vec::with_capacity(4);
    for item in items {
        let w = if item.ident().is_some_and(|s| s.eq_ignore_ascii_case("auto")) {
            BorderImageWidth::Auto
        } else if let CV::Token(Token::Number(n, _)) = item {
            if *n < 0.0 {
                return None;
            }
            BorderImageWidth::Number(*n)
        } else {
            let one = std::slice::from_ref(item);
            match item {
                CV::Token(Token::Dimension(n, _)) | CV::Token(Token::Percentage(n)) if *n < 0.0 => return None,
                _ => {}
            }
            if let Some(l) = parse_length(one, ctx) {
                let clamped = if !l.has_percentage() && l.resolve(0.0) < 0.0 { Length::ZERO } else { l };
                BorderImageWidth::Length(clamped)
            } else if let Some(n) = parse_number(one, ctx) {
                BorderImageWidth::Number(n.max(0.0))
            } else {
                return None;
            }
        };
        out.push(w);
    }
    expand4(out)
}

/// Parse `border-image-outset` (`[ <length [0,∞]> | <number [0,∞]> ]{1,4}`).
pub fn parse_outset(v: &[CV], ctx: &Ctx) -> Option<[BorderImageOutset; 4]> {
    let items = non_ws(v);
    if items.is_empty() || items.len() > 4 {
        return None;
    }
    let mut out = Vec::with_capacity(4);
    for item in items {
        let o = if let CV::Token(Token::Number(n, _)) = item {
            if *n < 0.0 {
                return None;
            }
            BorderImageOutset::Number(*n)
        } else {
            let one = std::slice::from_ref(item);
            if let CV::Token(Token::Dimension(n, _)) = item {
                if *n < 0.0 {
                    return None;
                }
            }
            if let Some(l) = parse_length(one, ctx).filter(|l| !l.has_percentage()) {
                BorderImageOutset::Px(l.resolve(0.0).max(0.0))
            } else if let Some(n) = parse_number(one, ctx) {
                BorderImageOutset::Number(n.max(0.0))
            } else {
                return None;
            }
        };
        out.push(o);
    }
    expand4(out)
}

/// Parse `border-image-repeat` (`[ stretch | repeat | round | space ]{1,2}`).
pub fn parse_repeat(v: &[CV]) -> Option<[BorderImageRepeat; 2]> {
    let items = non_ws(v);
    if items.is_empty() || items.len() > 2 {
        return None;
    }
    let one = |cv: &CV| match cv.ident()?.to_ascii_lowercase().as_str() {
        "stretch" => Some(BorderImageRepeat::Stretch),
        "repeat" => Some(BorderImageRepeat::Repeat),
        "round" => Some(BorderImageRepeat::Round),
        "space" => Some(BorderImageRepeat::Space),
        _ => None,
    };
    let h = one(items[0])?;
    let vert = match items.get(1) {
        Some(v) => one(v)?,
        None => h,
    };
    Some([h, vert])
}

fn is_source_token(cv: &CV) -> bool {
    cv.ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) || background::is_image_token(cv)
}

fn is_slice_token(cv: &CV) -> bool {
    match cv {
        CV::Token(Token::Number(..) | Token::Percentage(..)) => true,
        CV::Token(Token::Ident(w)) => w.eq_ignore_ascii_case("fill"),
        CV::Function { name, .. } => matches!(name.to_ascii_lowercase().as_str(), "calc" | "min" | "max" | "clamp" | "round" | "mod" | "rem" | "abs" | "sign" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "atan2" | "pow" | "sqrt" | "hypot" | "log" | "exp"),
        _ => false,
    }
}

fn is_width_token(cv: &CV) -> bool {
    match cv {
        CV::Token(Token::Number(..) | Token::Percentage(..) | Token::Dimension(..)) => true,
        CV::Token(Token::Ident(w)) => w.eq_ignore_ascii_case("auto"),
        CV::Function { name, .. } => is_slice_token(cv) || name.eq_ignore_ascii_case("calc"),
        _ => false,
    }
}

fn is_outset_token(cv: &CV) -> bool {
    match cv {
        CV::Token(Token::Number(..) | Token::Dimension(..)) => true,
        CV::Function { .. } => is_slice_token(cv),
        _ => false,
    }
}

/// Expand the `border-image` shorthand into its 5 longhands:
/// `[source, slice, width, outset, repeat]`.
/// Returns `None` if `value` does not match the shorthand grammar.
pub fn expand_shorthand(value: &[CV]) -> Option<[Vec<CV>; 5]> {
    let items = non_ws(value);
    if items.is_empty() {
        return None;
    }
    let mut source: Option<Vec<CV>> = None;
    let mut slice: Option<Vec<CV>> = None;
    let mut width: Option<Vec<CV>> = None;
    let mut outset: Option<Vec<CV>> = None;
    let mut repeat: Option<Vec<CV>> = None;

    let mut i = 0;
    while i < items.len() {
        let cur = items[i];
        if is_source_token(cur) {
            if source.is_some() {
                return None;
            }
            source = Some(vec![cur.clone()]);
            i += 1;
        } else if cur.ident().is_some_and(is_repeat_kw) {
            if repeat.is_some() {
                return None;
            }
            let mut rep = vec![cur.clone()];
            i += 1;
            if i < items.len() && items[i].ident().is_some_and(is_repeat_kw) {
                rep.push(CV::Token(Token::Whitespace));
                rep.push(items[i].clone());
                i += 1;
            }
            repeat = Some(rep);
        } else if is_slice_token(cur) {
            if slice.is_some() {
                return None;
            }
            let mut sl = Vec::new();
            let mut count = 0;
            let mut saw_fill = false;
            while i < items.len() && is_slice_token(items[i]) {
                if items[i].ident().is_some_and(|w| w.eq_ignore_ascii_case("fill")) {
                    if saw_fill {
                        return None;
                    }
                    saw_fill = true;
                } else {
                    if count >= 4 {
                        return None;
                    }
                    count += 1;
                }
                if !sl.is_empty() {
                    sl.push(CV::Token(Token::Whitespace));
                }
                sl.push(items[i].clone());
                i += 1;
            }
            if count == 0 {
                return None;
            }
            slice = Some(sl);

            // Optional `/ <width>` and optional `/ <outset>` (including `/ / <outset>`).
            if i < items.len() && *items[i] == CV::Token(Token::Delim('/')) {
                i += 1;
                let mut w_tokens = Vec::new();
                let mut w_count = 0;
                while i < items.len() && is_width_token(items[i]) && w_count < 4 {
                    if !w_tokens.is_empty() {
                        w_tokens.push(CV::Token(Token::Whitespace));
                    }
                    w_tokens.push(items[i].clone());
                    w_count += 1;
                    i += 1;
                }
                if i < items.len() && *items[i] == CV::Token(Token::Delim('/')) {
                    // `/ <width>? / <outset>`
                    i += 1;
                    let mut o_tokens = Vec::new();
                    let mut o_count = 0;
                    while i < items.len() && is_outset_token(items[i]) && o_count < 4 {
                        if !o_tokens.is_empty() {
                            o_tokens.push(CV::Token(Token::Whitespace));
                        }
                        o_tokens.push(items[i].clone());
                        o_count += 1;
                        i += 1;
                    }
                    if o_count == 0 {
                        return None;
                    }
                    if !w_tokens.is_empty() {
                        width = Some(w_tokens);
                    }
                    outset = Some(o_tokens);
                } else {
                    if w_count == 0 {
                        return None;
                    }
                    width = Some(w_tokens);
                }
            }
        } else {
            return None;
        }
    }

    let initial = || vec![CV::Token(Token::Ident("initial".into()))];
    Some([
        source.unwrap_or_else(initial),
        slice.unwrap_or_else(initial),
        width.unwrap_or_else(initial),
        outset.unwrap_or_else(initial),
        repeat.unwrap_or_else(initial),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTX: Ctx = Ctx {
        font_size: 16.0,
        root_font_size: 16.0,
        viewport_width: 1000.0,
        viewport_height: 800.0,
        container_width: 100.0,
        container_height: 100.0,
        line_height: 16.0,
        ch: 8.0,
        ex: 8.0,
        zoom: 1.0,
    };

    fn vals(s: &str) -> Vec<CV> {
        slop_css::parse_declarations(&format!("x: {s}")).remove(0).value
    }

    #[test]
    fn shorthand_expansion_forms() {
        let [s, sl, w, o, r] = expand_shorthand(&vals("url(a.png) 10 20% fill / 1px 2 / 3px round space")).unwrap();
        assert_eq!(parse_source(&s, &CTX), Some(BgImage::Url("a.png".into())));
        assert_eq!(
            parse_slice(&sl, &CTX),
            Some(([BorderSlice::Number(10.0), BorderSlice::Percent(20.0), BorderSlice::Number(10.0), BorderSlice::Percent(20.0)], true))
        );
        assert_eq!(
            parse_width(&w, &CTX),
            Some([
                BorderImageWidth::Length(Length::px(1.0)),
                BorderImageWidth::Number(2.0),
                BorderImageWidth::Length(Length::px(1.0)),
                BorderImageWidth::Number(2.0),
            ])
        );
        assert_eq!(parse_outset(&o, &CTX), Some([BorderImageOutset::Px(3.0); 4]));
        assert_eq!(parse_repeat(&r), Some([BorderImageRepeat::Round, BorderImageRepeat::Space]));

        // Empty width between slashes: `1 / / 2px`
        let [_, sl2, w2, o2, _] = expand_shorthand(&vals("1 / / 2px")).unwrap();
        assert_eq!(parse_slice(&sl2, &CTX), Some(([BorderSlice::Number(1.0); 4], false)));
        assert_eq!(w2, vec![CV::Token(Token::Ident("initial".into()))]);
        assert_eq!(parse_outset(&o2, &CTX), Some([BorderImageOutset::Px(2.0); 4]));
    }

    #[test]
    fn rejects_negative_literals() {
        assert!(parse_slice(&vals("-1"), &CTX).is_none());
        assert!(parse_slice(&vals("1 -2% fill"), &CTX).is_none());
        assert!(parse_width(&vals("-1px"), &CTX).is_none());
        assert!(parse_outset(&vals("-1"), &CTX).is_none());
    }
}
