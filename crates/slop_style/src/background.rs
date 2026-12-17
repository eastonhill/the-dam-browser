//! Background layers: `background-image` (URLs and gradients),
//! `background-position`, `background-size` and `background-repeat`
//! (CSS Backgrounds 3, CSS Images 3).

use crate::values::{Color, ColorValue, Ctx, Length, Lin, is_color, non_ws, parse_length};
use crate::Size;
use slop_css::{ComponentValue as CV, Token};

/// Where a linear gradient points.
#[derive(Clone, Debug, PartialEq)]
pub enum GradientAngle {
    /// CSS degrees: 0 points up, 90 to the right.
    Deg(f32),
    /// `to <corner>`: x and y signs (1 right/down, -1 left/up). The angle
    /// depends on the box's aspect ratio.
    Corner(f32, f32),
}

/// A colour stop; positions are lengths with percentages of the gradient line.
#[derive(Clone, Debug, PartialEq)]
pub struct ColorStop {
    pub color: Color,
    /// Full CSS Color 4 representation (space, unclamped channels, missing `none` flags).
    pub rich: Option<crate::color::Rich>,
    pub position: Option<Length>,
    /// Optional color interpolation hint between the previous stop and this stop
    /// (CSS Images 4 §3.4.3).
    pub hint: Option<Length>,
}

/// How big a radial gradient's ending shape is.
#[derive(Clone, Debug, PartialEq)]
pub enum RadialSize {
    ClosestSide,
    FarthestSide,
    ClosestCorner,
    FarthestCorner,
    /// Radii; a circle uses the first.
    Explicit(Length, Length),
}

/// CSS Color 4 / CSS Images 4 `<color-interpolation-method>` for gradients.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ColorInterpolation {
    pub space: crate::color::Space,
    pub hue: crate::color::HueMethod,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Gradient {
    Linear { angle: GradientAngle, stops: Vec<ColorStop>, repeating: bool, interp: Option<ColorInterpolation> },
    Radial { circle: bool, size: RadialSize, center: [Length; 2], stops: Vec<ColorStop>, repeating: bool, interp: Option<ColorInterpolation> },
    /// `conic-gradient()` / `repeating-conic-gradient()`: `from_deg` is CSS
    /// degrees (0 = top, clockwise); stop positions are percentages of 360deg.
    Conic { from_deg: f32, center: [Length; 2], stops: Vec<ColorStop>, repeating: bool, interp: Option<ColorInterpolation> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum BgImage {
    None,
    /// As written: absolute if the style sheet's loader resolved it.
    Url(String),
    Gradient(std::sync::Arc<Gradient>),
    /// `image(<src>#, <color>?)`: try each entry in order, using the first URL
    /// that loaded or the final solid-color fallback (CSS Images 4 §2.3).
    Fallback(std::sync::Arc<[BgImage]>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum BgSize {
    Auto,
    Cover,
    Contain,
    /// Width and height; either may be `auto`.
    Explicit(Size, Size),
}

impl BgSize {
    pub fn scale_px(&self, factor: f32) -> Self {
        match self {
            BgSize::Explicit(w, h) => BgSize::Explicit(w.scale_px(factor), h.scale_px(factor)),
            other => other.clone(),
        }
    }
}

pub fn parse_size(v: &[CV], ctx: &Ctx) -> BgSize {
    size(v, ctx)
}

#[derive(Clone, Debug, PartialEq)]
pub struct BgLayer {
    pub image: BgImage,
    /// Intrinsic resolution scale in `dppx` from `image-set()` (default `1.0`).
    /// Intrinsic pixel dimensions are divided by this factor (CSS Images 4 §2.2).
    pub resolution: f32,
    pub size: BgSize,
    /// x and y; percentages are of (positioning area - image size).
    pub position: [Length; 2],
    /// Repeat in x, in y.
    pub repeat: (bool, bool),
    /// How repeated tiles fill the area in x and in y: `repeat`, `space`
    /// (whole tiles spread out) or `round` (tiles scaled to fit whole).
    pub fill: (Fill, Fill),
    /// `background-attachment: fixed`: placed against the viewport.
    pub fixed: bool,
    /// `background-attachment: local`: scrolls with a scroll container's contents.
    pub local: bool,
    /// `background-origin`/`background-clip` and `mask-origin`/`mask-clip`:
    /// see [`BOX_BORDER`]..[`BOX_BORDER_AREA`].
    pub origin: u8,
    pub clip: u8,
    /// Mask layers only: `mask-composite` (0 add, 1 subtract, 2 intersect,
    /// 3 exclude), how this layer combines with the layers below it.
    pub composite: u8,
    /// `background-blend-mode`: how this background layer blends with layers below it.
    pub blend_mode: crate::BlendMode,
    /// Mask layers only: `mask-mode` (0 match-source, 1 alpha, 2 luminance).
    pub mode: u8,
}

pub const BOX_BORDER: u8 = 0;
pub const BOX_PADDING: u8 = 1;
pub const BOX_CONTENT: u8 = 2;
pub const BOX_MARGIN: u8 = 3;
pub const BOX_FILL: u8 = 4;
pub const BOX_STROKE: u8 = 5;
pub const BOX_VIEW: u8 = 6;
pub const BOX_NO_CLIP: u8 = 7;
pub const BOX_TEXT: u8 = 8;
pub const BOX_BORDER_AREA: u8 = 9;

/// Canonical CSS keyword name for a `mask-origin`/`mask-clip` box value.
pub fn mask_box_name(v: u8) -> &'static str {
    match v {
        BOX_BORDER => "border-box",
        BOX_PADDING => "padding-box",
        BOX_CONTENT => "content-box",
        BOX_MARGIN => "margin-box",
        BOX_FILL => "fill-box",
        BOX_STROKE => "stroke-box",
        BOX_VIEW => "view-box",
        BOX_NO_CLIP => "no-clip",
        _ => "border-box",
    }
}

/// `border-box`, `padding-box` or `content-box` as 0, 1 or 2.
pub fn box_of(v: &[CV]) -> Option<u8> {
    match non_ws(v).first().and_then(|x| ident(x)).map(|w| w.to_ascii_lowercase()).as_deref() {
        Some("border-box") => Some(0),
        Some("padding-box") => Some(1),
        Some("content-box") => Some(2),
        _ => None,
    }
}

/// `background-clip` box keyword: `border-box`, `padding-box`, `content-box`,
/// `text`, or `border-area` (CSS Backgrounds 3 §3.7, CSS Backgrounds 4).
pub fn bg_clip_box_of(v: &[CV]) -> Option<u8> {
    box_of(v).or_else(|| match non_ws(v).first().and_then(|x| ident(x)).map(|w| w.to_ascii_lowercase()).as_deref() {
        Some("text") => Some(BOX_TEXT),
        Some("border-area") => Some(BOX_BORDER_AREA),
        _ => None,
    })
}

/// True when the bottom-most `background-attachment` layer (the one matching
/// `background-color`) is `local` (CSS Backgrounds 3 §3.5).
pub fn bg_attachment_is_local(v: &[CV], layer_count: usize) -> bool {
    let items: Vec<&[CV]> = v.split(|x| *x == CV::Token(Token::Comma)).collect();
    if items.is_empty() {
        return false;
    }
    let idx = (layer_count.max(1) - 1) % items.len();
    non_ws(items[idx])
        .first()
        .and_then(|x| ident(x))
        .is_some_and(|w| w == "local")
}

const REPEATS: &[&str] = &["repeat", "repeat-x", "repeat-y", "no-repeat", "space", "round"];
const BOXES: &[&str] = &["border-box", "padding-box", "content-box", "text", "border-area"];
const ATTACHMENTS: &[&str] = &["scroll", "fixed", "local"];
const POSITIONS: &[&str] = &["left", "right", "top", "bottom", "center"];

fn ident(v: &CV) -> Option<String> {
    v.ident().map(str::to_ascii_lowercase)
}

pub(crate) fn is_image_token(v: &CV) -> bool {
    is_image(v)
}

fn is_image(v: &CV) -> bool {
    match v {
        CV::Token(Token::Url(_)) => true,
        CV::Function { name, values } => {
            let low = name.to_ascii_lowercase();
            if low == "light-dark" {
                let parts = layers(values);
                return parts.len() == 2
                    && non_ws(parts[0]).first().is_some_and(|x| is_image(x) || ident(x).as_deref() == Some("none"))
                    && non_ws(parts[1]).first().is_some_and(|x| is_image(x) || ident(x).as_deref() == Some("none"));
            }
            low == "url"
                || low == "src"
                || low.ends_with("gradient")
                || low == "image-set"
                || low == "-webkit-image-set"
                || low == "image"
                || low == "cross-fade"
        }
        _ => false,
    }
}

fn is_position_part(v: &CV) -> bool {
    match v {
        CV::Token(Token::Ident(w)) => POSITIONS.contains(&w.to_ascii_lowercase().as_str()),
        CV::Token(Token::Dimension(..) | Token::Percentage(_)) => true,
        CV::Token(Token::Number(n, _)) => *n == 0.0,
        CV::Function { name, .. } => matches!(name.as_str(), "calc" | "min" | "max" | "clamp"),
        _ => false,
    }
}

fn layers(values: &[CV]) -> Vec<&[CV]> {
    values.split(|v| *v == CV::Token(Token::Comma)).collect()
}

fn join(lists: &[Vec<CV>]) -> Vec<CV> {
    let mut out = Vec::new();
    for (i, l) in lists.iter().enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
        }
        for (j, v) in l.iter().enumerate() {
            if j > 0 {
                out.push(CV::Token(Token::Whitespace));
            }
            out.push(v.clone());
        }
    }
    out
}

/// Split the `background` shorthand into its longhands' values: image,
/// position, size and repeat lists (comma-separated, one entry per layer),
/// the colour, and attachment, origin and clip lists.
pub fn expand_shorthand(value: &[CV]) -> [Vec<CV>; 8] {
    let ident_value = |s: &str| vec![CV::Token(Token::Ident(s.into()))];
    let mut attachments = Vec::new();
    let mut origins = Vec::new();
    let mut clips = Vec::new();
    let mut images = Vec::new();
    let mut positions = Vec::new();
    let mut sizes = Vec::new();
    let mut repeats = Vec::new();
    let mut color = ident_value("transparent");
    for layer in layers(value) {
        let items = non_ws(layer);
        let mut image = ident_value("none");
        let mut position: Vec<CV> = Vec::new();
        let mut size: Vec<CV> = Vec::new();
        let mut repeat: Vec<CV> = Vec::new();
        let mut boxes: Vec<CV> = Vec::new();
        let mut attachment = ident_value("scroll");
        let mut i = 0;
        while i < items.len() {
            let v = items[i];
            let kw = ident(v);
            if is_image(v) || kw.as_deref() == Some("none") {
                image = vec![v.clone()];
            } else if kw.as_deref().is_some_and(|k| REPEATS.contains(&k)) {
                repeat.push(v.clone());
            } else if kw.as_deref().is_some_and(|k| BOXES.contains(&k)) {
                boxes.push(v.clone());
            } else if kw.as_deref().is_some_and(|k| ATTACHMENTS.contains(&k)) {
                attachment = vec![v.clone()];
            } else if is_position_part(v) {
                position.push(v.clone());
            } else if *v == CV::Token(Token::Delim('/')) {
                // The size follows the position: one or two values.
                while let Some(next) = items.get(i + 1) {
                    let k = ident(next);
                    let sizing = matches!(k.as_deref(), Some("cover" | "contain" | "auto")) || (k.is_none() && is_position_part(next));
                    if !sizing || size.len() == 2 || matches!(size.first().and_then(ident).as_deref(), Some("cover" | "contain")) {
                        break;
                    }
                    size.push((*next).clone());
                    i += 1;
                }
            } else if is_color(std::slice::from_ref(v)) {
                color = vec![v.clone()];
            }
            i += 1;
        }
        images.push(image);
        positions.push(if position.is_empty() { vec![CV::Token(Token::Percentage(0.0)), CV::Token(Token::Percentage(0.0))] } else { position });
        sizes.push(if size.is_empty() { ident_value("auto") } else { size });
        repeats.push(if repeat.is_empty() { ident_value("repeat") } else { repeat });
        attachments.push(attachment);
        // One visual-box sets both origin and clip; two set origin then clip.
        // `border-area` without a visual-box sets origin to `border-box`;
        // `text` alone leaves origin at `padding-box`; `border-area` + `text`
        // in either order sets clip to `border-area text` (CSS Backgrounds 4).
        let is_visual = |v: &CV| matches!(ident(v).as_deref(), Some("border-box" | "padding-box" | "content-box"));
        let has_ba = boxes.iter().any(|v| ident(v).as_deref() == Some("border-area"));
        let has_text = boxes.iter().any(|v| ident(v).as_deref() == Some("text"));
        if has_ba && has_text {
            let vis = boxes.iter().find(|v| is_visual(v));
            origins.push(vis.map(|v| vec![v.clone()]).unwrap_or_else(|| ident_value("border-box")));
            clips.push(vec![CV::Token(Token::Ident("border-area".into())), CV::Token(Token::Ident("text".into()))]);
        } else {
            let clip_only = |v: &CV| matches!(ident(v).as_deref(), Some("text" | "border-area"));
            match boxes.as_slice() {
                [] => {
                    origins.push(ident_value("padding-box"));
                    clips.push(ident_value("border-box"));
                }
                [b] if ident(b).as_deref() == Some("border-area") => {
                    origins.push(ident_value("border-box"));
                    clips.push(vec![b.clone()]);
                }
                [b] if clip_only(b) => {
                    origins.push(ident_value("padding-box"));
                    clips.push(vec![b.clone()]);
                }
                [b] => {
                    origins.push(vec![b.clone()]);
                    clips.push(vec![b.clone()]);
                }
                [a, b, ..] if clip_only(a) => {
                    origins.push(vec![b.clone()]);
                    clips.push(vec![a.clone()]);
                }
                [a, b, ..] => {
                    origins.push(vec![a.clone()]);
                    clips.push(vec![b.clone()]);
                }
            }
        }
    }
    [join(&images), join(&positions), join(&sizes), join(&repeats), color, join(&attachments), join(&origins), join(&clips)]
}

/// Expand the `mask` shorthand into its eight layer longhands:
/// `[image, position, size, repeat, origin, clip, composite, mode]` (CSS Masking 1 §7.10).
pub fn expand_mask_shorthand(value: &[CV]) -> [Vec<CV>; 8] {
    const MASK_BOXES: [&str; 8] = ["border-box", "padding-box", "content-box", "margin-box", "fill-box", "stroke-box", "view-box", "no-clip"];
    const COMPOSITES: [&str; 4] = ["add", "subtract", "intersect", "exclude"];
    const MODES: [&str; 3] = ["alpha", "luminance", "match-source"];
    let ident_value = |s: &str| vec![CV::Token(Token::Ident(s.into()))];
    let mut images = Vec::new();
    let mut positions = Vec::new();
    let mut sizes = Vec::new();
    let mut repeats = Vec::new();
    let mut origins = Vec::new();
    let mut clips = Vec::new();
    let mut composites = Vec::new();
    let mut modes = Vec::new();
    for layer in layers(value) {
        let items = non_ws(layer);
        let mut image = ident_value("none");
        let mut position: Vec<CV> = Vec::new();
        let mut size: Vec<CV> = Vec::new();
        let mut repeat: Vec<CV> = Vec::new();
        let mut boxes: Vec<CV> = Vec::new();
        let mut composite = ident_value("add");
        let mut mode = ident_value("match-source");
        let mut i = 0;
        while i < items.len() {
            let v = items[i];
            let kw = ident(v);
            if is_image(v) || kw.as_deref() == Some("none") {
                image = vec![v.clone()];
            } else if kw.as_deref().is_some_and(|k| REPEATS.contains(&k)) {
                repeat.push(v.clone());
            } else if kw.as_deref().is_some_and(|k| MASK_BOXES.contains(&k)) {
                boxes.push(v.clone());
            } else if kw.as_deref().is_some_and(|k| COMPOSITES.contains(&k)) {
                composite = vec![v.clone()];
            } else if kw.as_deref().is_some_and(|k| MODES.contains(&k)) {
                mode = vec![v.clone()];
            } else if is_position_part(v) {
                position.push(v.clone());
            } else if *v == CV::Token(Token::Delim('/')) {
                while let Some(next) = items.get(i + 1) {
                    let k = ident(next);
                    let sizing = matches!(k.as_deref(), Some("cover" | "contain" | "auto")) || (k.is_none() && is_position_part(next));
                    if !sizing || size.len() == 2 || matches!(size.first().and_then(ident).as_deref(), Some("cover" | "contain")) {
                        break;
                    }
                    size.push((*next).clone());
                    i += 1;
                }
            }
            i += 1;
        }
        images.push(image);
        positions.push(if position.is_empty() { vec![CV::Token(Token::Percentage(0.0)), CV::Token(Token::Percentage(0.0))] } else { position });
        sizes.push(if size.is_empty() { ident_value("auto") } else { size });
        repeats.push(if repeat.is_empty() { ident_value("repeat") } else { repeat });
        match boxes.as_slice() {
            [] => {
                origins.push(ident_value("border-box"));
                clips.push(ident_value("border-box"));
            }
            [b] if ident(b).as_deref() == Some("no-clip") => {
                origins.push(ident_value("border-box"));
                clips.push(vec![b.clone()]);
            }
            [b] => {
                origins.push(vec![b.clone()]);
                clips.push(vec![b.clone()]);
            }
            [a, b, ..] if ident(a).as_deref() == Some("no-clip") => {
                origins.push(vec![b.clone()]);
                clips.push(vec![a.clone()]);
            }
            [a, b, ..] => {
                origins.push(vec![a.clone()]);
                clips.push(vec![b.clone()]);
            }
        }
        composites.push(composite);
        modes.push(mode);
    }
    [join(&images), join(&positions), join(&sizes), join(&repeats), join(&origins), join(&clips), join(&composites), join(&modes)]
}

fn url_of(v: &CV) -> Option<String> {
    match v {
        CV::Token(Token::Url(u)) => Some(u.clone()),
        CV::Function { name, values } if name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src") => {
            values.iter().find_map(|x| match x {
                CV::Token(Token::Str(s)) => Some(s.clone()),
                _ => None,
            })
        }
        _ => None,
    }
}

/// Supported image MIME types for `image-set()` `type()` filtering (CSS Images 4 §2.2).
pub(crate) fn is_supported_image_type(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or("").trim();
    matches!(
        base.to_ascii_lowercase().as_str(),
        "image/png"
            | "image/jpeg"
            | "image/jpg"
            | "image/gif"
            | "image/webp"
            | "image/svg+xml"
            | "image/bmp"
            | "image/x-icon"
            | "image/vnd.microsoft.icon"
            | "image/avif"
    )
}

fn contains_image_set(v: &CV) -> bool {
    match v {
        CV::Function { name, values } => {
            name.eq_ignore_ascii_case("image-set")
                || name.eq_ignore_ascii_case("-webkit-image-set")
                || values.iter().any(contains_image_set)
        }
        CV::Block { values, .. } => values.iter().any(contains_image_set),
        _ => false,
    }
}

fn parse_resolution_dppx(v: &CV, ctx: &Ctx) -> Option<f32> {
    match v {
        CV::Token(Token::Dimension(n, u)) => {
            if *n < 0.0 || !n.is_finite() {
                return None;
            }
            match u.to_ascii_lowercase().as_str() {
                "x" | "dppx" => Some(*n),
                "dpi" => Some(*n / 96.0),
                "dpcm" => Some(*n * (2.54 / 96.0)),
                _ => None,
            }
        }
        CV::Function { .. } => match crate::values::fold_constant_ctx(v, ctx) {
            Some((r, "dppx")) if r.is_finite() => Some(r.max(0.0)),
            _ => None,
        },
        _ => None,
    }
}

/// Parse `image-set()` / `-webkit-image-set()` (CSS Images 4 §2.2) and select
/// the best supported candidate for 1dppx DPR.
/// Returns `None` if syntactically invalid, `Some((BgImage::None, 1.0))` if valid
/// but all candidates are unsupported or have non-positive resolution.
fn parse_image_set(values: &[CV], ctx: &Ctx, current: Color, dark: bool) -> Option<(BgImage, f32)> {
    let options = layers(values);
    if options.is_empty() {
        return None;
    }
    let mut candidates: Vec<(BgImage, f32)> = Vec::new();
    for opt in options {
        let items = non_ws(opt);
        let first = *items.first()?;
        if contains_image_set(first) {
            return None;
        }
        let img = match first {
            CV::Token(Token::Str(s)) => {
                if s.trim().is_empty() {
                    BgImage::None
                } else {
                    BgImage::Url(s.clone())
                }
            }
            other => {
                if let Some(u) = url_of(other) {
                    if u.trim().is_empty() {
                        BgImage::None
                    } else {
                        BgImage::Url(u)
                    }
                } else if let CV::Function { name, values: gvals } = other {
                    let low = name.to_ascii_lowercase();
                    if low == "image" {
                        parse_image_fn(gvals, ctx, current, dark)?
                    } else {
                        match gradient(&low, gvals, ctx, current, dark) {
                            Some(g) => BgImage::Gradient(std::sync::Arc::new(g)),
                            None => return None,
                        }
                    }
                } else {
                    return None;
                }
            }
        };
        let mut res: Option<f32> = None;
        let mut has_type = false;
        let mut supported = true;
        for &item in &items[1..] {
            if let CV::Function { name, values: tvals } = item {
                if name.eq_ignore_ascii_case("type") {
                    if has_type {
                        return None;
                    }
                    let t_items = non_ws(tvals);
                    let [CV::Token(Token::Str(mime))] = t_items.as_slice() else {
                        return None;
                    };
                    has_type = true;
                    if !is_supported_image_type(mime) {
                        supported = false;
                    }
                    continue;
                }
            }
            if res.is_some() {
                return None;
            }
            let r = parse_resolution_dppx(item, ctx)?;
            res = Some(r);
        }
        let dppx = res.unwrap_or(1.0);
        if supported && dppx > 0.0 && dppx.is_finite() {
            candidates.push((img, dppx));
        }
    }
    if candidates.is_empty() {
        return Some((BgImage::None, 1.0));
    }
    // Select best candidate for DPR = 1.0: smallest resolution >= 1.0,
    // or if all < 1.0, the largest resolution. First wins on tie.
    const DPR: f32 = 1.0;
    let mut best_ge: Option<usize> = None;
    let mut best_lt: Option<usize> = None;
    for (i, &(_, r)) in candidates.iter().enumerate() {
        if r >= DPR {
            if best_ge.is_none_or(|b| r < candidates[b].1) {
                best_ge = Some(i);
            }
        } else if best_lt.is_none_or(|b| r > candidates[b].1) {
            best_lt = Some(i);
        }
    }
    let idx = best_ge.or(best_lt).unwrap_or(0);
    Some(candidates.swap_remove(idx))
}

fn parse_stop_color(v: &CV, ctx: &Ctx, current: Color, dark: bool) -> Option<(Color, crate::color::Rich)> {
    let cctx = crate::color::ColorCtx { ctx, current: crate::color::Rich::from_color(current), dark, accent: None };
    if let Some(rich) = crate::color::parse_rich_ctx(v, &cctx) {
        return Some((rich.to_color(), rich));
    }
    match crate::values::parse_color_scheme(std::slice::from_ref(v), dark)? {
        ColorValue::Color(c) => Some((c, crate::color::Rich::from_color(c))),
        ColorValue::CurrentColor => Some((current, crate::color::Rich::from_color(current))),
    }
}

/// Convert angle dimensions inside a math expression to equivalent percentages
/// of a full turn (`360deg = 100%`) so `parse_length` can evaluate mixed
/// `<angle-percentage>` `calc()` / `min()` / `max()` / `clamp()` expressions.
fn angles_to_percent_cv(cv: &CV) -> CV {
    match cv {
        CV::Token(Token::Dimension(n, u)) => {
            let deg = match u.to_ascii_lowercase().as_str() {
                "deg" => Some(*n),
                "rad" => Some(n.to_degrees()),
                "grad" => Some(*n * 0.9),
                "turn" => Some(*n * 360.0),
                _ => None,
            };
            if let Some(d) = deg {
                CV::Token(Token::Percentage(d / 3.6))
            } else {
                cv.clone()
            }
        }
        CV::Function { name, values } => CV::Function {
            name: name.clone(),
            values: values.iter().map(angles_to_percent_cv).collect(),
        },
        CV::Block { open, values } => CV::Block {
            open: *open,
            values: values.iter().map(angles_to_percent_cv).collect(),
        },
        _ => cv.clone(),
    }
}

/// Parse a conic-gradient `<angle-percentage>` stop or hint position into a
/// percentage `Length` (`100% = 360deg`).
fn parse_angle_percentage(cv: &CV, ctx: &Ctx) -> Option<Length> {
    if let Some(a) = angle(cv) {
        return Some(Length::percent(a / 3.6));
    }
    match cv {
        CV::Token(Token::Percentage(p)) => Some(Length::percent(*p)),
        CV::Token(Token::Number(n, _)) if *n == 0.0 => Some(Length::percent(0.0)),
        CV::Function { name, .. } => {
            let low = name.to_ascii_lowercase();
            if matches!(low.as_str(), "calc" | "min" | "max" | "clamp" | "abs" | "sign" | "round" | "mod" | "rem") {
                let converted = angles_to_percent_cv(cv);
                return parse_length(std::slice::from_ref(&converted), ctx);
            }
            None
        }
        _ => None,
    }
}

fn stops(args: &[&[CV]], ctx: &Ctx, current: Color, dark: bool) -> Option<Vec<ColorStop>> {
    let mut out: Vec<ColorStop> = Vec::new();
    let mut pending_hint: Option<Length> = None;
    for arg in args {
        let items = non_ws(arg);
        if items.is_empty() {
            return None;
        }
        let Some((color_at, (color, rich))) = items.iter().enumerate().find_map(|(i, v)| {
            parse_stop_color(*v, ctx, current, dark).map(|c| (i, c))
        }) else {
            // Color interpolation hint: single `<length-percentage>` between two stops.
            if out.is_empty() || pending_hint.is_some() || items.len() != 1 {
                return None;
            }
            pending_hint = Some(parse_length(std::slice::from_ref(items[0]), ctx)?);
            continue;
        };
        let mut positions: Vec<Length> = Vec::new();
        for (i, v) in items.iter().enumerate() {
            if i == color_at {
                continue;
            }
            positions.push(parse_length(std::slice::from_ref(*v), ctx)?);
        }
        if positions.len() > 2 {
            return None;
        }
        let hint = pending_hint.take();
        match positions.as_slice() {
            [] => out.push(ColorStop { color, rich: Some(rich), position: None, hint }),
            [p] => out.push(ColorStop { color, rich: Some(rich), position: Some(p.clone()), hint }),
            [a, b] => {
                out.push(ColorStop { color, rich: Some(rich), position: Some(a.clone()), hint });
                out.push(ColorStop { color, rich: Some(rich), position: Some(b.clone()), hint: None });
            }
            _ => unreachable!(),
        }
    }
    if pending_hint.is_some() {
        return None;
    }
    match out.len() {
        0 => None,
        1 => Some(vec![out[0].clone(), ColorStop { hint: None, ..out[0].clone() }]),
        _ => Some(out),
    }
}

/// Extract `in <color-space> [<hue-interpolation-method> hue]` from either
/// the start or the end of a gradient's first argument. Returns `None` if an
/// `in` clause is present but malformed.
fn extract_interpolation<'a>(first: &[&'a CV]) -> Option<(Option<ColorInterpolation>, Vec<&'a CV>)> {
    let Some(at) = first.iter().position(|v| ident(v).as_deref() == Some("in")) else {
        return Some((None, first.to_vec()));
    };
    let space_name = first.get(at + 1).and_then(|v| ident(v))?;
    let space = crate::color::Space::from_name(&space_name)?;
    let (hue, end) = if space.hue_index().is_some()
        && first.get(at + 3).and_then(|v| ident(v)).as_deref() == Some("hue")
    {
        let m_name = first.get(at + 2).and_then(|v| ident(v))?;
        let hue = crate::color::HueMethod::from_name(&m_name)?;
        (hue, at + 4)
    } else {
        (crate::color::HueMethod::Shorter, at + 2)
    };
    // Must sit at either the beginning or the end of the prelude (never splitting it).
    if at != 0 && end != first.len() {
        return None;
    }
    let mut rest = Vec::with_capacity(first.len() - (end - at));
    rest.extend_from_slice(&first[..at]);
    rest.extend_from_slice(&first[end..]);
    // Reject duplicate `in` clauses.
    if rest.iter().any(|v| ident(v).as_deref() == Some("in")) {
        return None;
    }
    Some((Some(ColorInterpolation { space, hue }), rest))
}

/// Whether any stop in `rest` uses a non-legacy CSS Color 4 color function
/// (`color()`, `lab()`, `lch()`, `oklab()`, `oklch()`, `color-mix()`,
/// `contrast-color()`, relative color `rgb(from ...)`, or `none` channel).
fn has_non_legacy_stop(rest: &[&[CV]]) -> bool {
    fn cv_non_legacy(cv: &CV) -> bool {
        match cv {
            CV::Function { name, values } => {
                let n = name.to_ascii_lowercase();
                if matches!(n.as_str(), "color" | "lab" | "lch" | "oklab" | "oklch" | "color-mix" | "contrast-color" | "alpha") {
                    return true;
                }
                if matches!(n.as_str(), "rgb" | "rgba" | "hsl" | "hsla" | "hwb") {
                    let items = non_ws(values);
                    if items.first().and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("from")) {
                        return true;
                    }
                    if items.iter().any(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("none"))) {
                        return true;
                    }
                }
                values.iter().any(cv_non_legacy)
            }
            _ => false,
        }
    }
    rest.iter().any(|part| part.iter().any(cv_non_legacy))
}

fn default_interp(explicit: Option<ColorInterpolation>, rest: &[&[CV]]) -> Option<ColorInterpolation> {
    match explicit {
        Some(ci) if ci.space == crate::color::Space::Srgb => None,
        Some(ci) => Some(ci),
        None if has_non_legacy_stop(rest) => Some(ColorInterpolation {
            space: crate::color::Space::Oklab,
            hue: crate::color::HueMethod::Shorter,
        }),
        None => None,
    }
}

fn angle(v: &CV) -> Option<f32> {
    crate::values::parse_angle(v)
}

/// `background-position`-style values to x and y.
pub fn parse_position(items: &[&CV], ctx: &Ctx) -> Option<[Length; 2]> {
    enum Part {
        Kw(String),
        Len(Length),
    }
    let parts: Option<Vec<Part>> = items
        .iter()
        .map(|v| match ident(v) {
            Some(k) if POSITIONS.contains(&k.as_str()) => Some(Part::Kw(k)),
            Some(_) => None,
            None => parse_length(std::slice::from_ref(*v), ctx).map(Part::Len),
        })
        .collect();
    let parts = parts?;
    let pct = |p: f32| Length::Lin(Lin { px: 0.0, pct: p, has_pct: true });
    let kw = |k: &str| match k {
        "left" | "top" => pct(0.0),
        "right" | "bottom" => pct(100.0),
        _ => pct(50.0),
    };
    // An offset from the far edge: `right 10px` is 100% - 10px.
    let from = |k: &str, l: &Length| match (k, l) {
        ("right" | "bottom", Length::Lin(lin)) => Length::Lin(Lin { px: -lin.px, pct: 100.0 - lin.pct, has_pct: true }),
        (_, l) => l.clone(),
    };
    let vertical = |k: &str| matches!(k, "top" | "bottom");
    let horizontal = |k: &str| matches!(k, "left" | "right");
    Some(match parts.as_slice() {
        [Part::Kw(k)] if vertical(k) => [pct(50.0), kw(k)],
        [Part::Kw(k)] => [kw(k), pct(50.0)],
        [Part::Len(l)] => [l.clone(), pct(50.0)],
        [Part::Kw(a), Part::Kw(b)] if vertical(a) || horizontal(b) => [kw(b), kw(a)],
        [Part::Kw(a), Part::Kw(b)] => [kw(a), kw(b)],
        [Part::Kw(a), Part::Len(l)] if !vertical(a) => [kw(a), l.clone()],
        [Part::Len(l), Part::Kw(b)] if !horizontal(b) => [l.clone(), kw(b)],
        [Part::Len(a), Part::Len(b)] => [a.clone(), b.clone()],
        // Three or four values: keywords each followed by an optional offset.
        _ => {
            // `center` takes the axis the other keyword leaves: `right
            // 12px center` is x = 100% - 12px, y = 50%.
            let (mut x, mut y) = (pct(50.0), pct(50.0));
            let mut x_set = false;
            let mut i = 0;
            while i < parts.len() {
                let Part::Kw(k) = &parts[i] else { return None };
                let value = match parts.get(i + 1) {
                    Some(Part::Len(l)) => {
                        i += 1;
                        from(k, l)
                    }
                    _ => kw(k),
                };
                if vertical(k) || (k == "center" && x_set) {
                    y = value;
                } else {
                    x = value;
                    x_set = true;
                }
                i += 1;
            }
            [x, y]
        }
    })
}

fn gradient(name: &str, args: &[CV], ctx: &Ctx, current: Color, dark: bool) -> Option<Gradient> {
    let repeating = name.starts_with("repeating-");
    let kind = name.trim_start_matches("repeating-").trim_start_matches("-webkit-").trim_start_matches("-moz-");
    let parts = layers(args);
    let first = non_ws(parts.first()?);
    let (explicit_interp, spec) = extract_interpolation(&first)?;
    match kind {
        "linear-gradient" => {
            let (angle_value, rest) = if spec.is_empty() && explicit_interp.is_some() {
                (GradientAngle::Deg(180.0), &parts[1..])
            } else if let Some(a) = spec.first().and_then(|v| angle(v)).filter(|_| spec.len() == 1) {
                (GradientAngle::Deg(a), &parts[1..])
            } else if spec.first().and_then(|v| ident(v)).as_deref() == Some("to") {
                let words: Vec<String> = spec[1..].iter().filter_map(|v| ident(v)).collect();
                let x = if words.iter().any(|w| w == "left") { -1.0 } else if words.iter().any(|w| w == "right") { 1.0 } else { 0.0 };
                let y = if words.iter().any(|w| w == "top") { -1.0 } else if words.iter().any(|w| w == "bottom") { 1.0 } else { 0.0 };
                let a = match (x as i32, y as i32) {
                    (0, -1) => GradientAngle::Deg(0.0),
                    (1, 0) => GradientAngle::Deg(90.0),
                    (0, 1) => GradientAngle::Deg(180.0),
                    (-1, 0) => GradientAngle::Deg(270.0),
                    (0, 0) => return None,
                    _ => GradientAngle::Corner(x, y),
                };
                (a, &parts[1..])
            } else if name.starts_with("-webkit-") && spec.len() == 1 && spec[0].ident().is_some() {
                // The old prefixed syntax names where the gradient starts.
                let a = match ident(spec[0]).as_deref() {
                    Some("top") => 180.0,
                    Some("left") => 90.0,
                    Some("bottom") => 0.0,
                    Some("right") => 270.0,
                    _ => return None,
                };
                (GradientAngle::Deg(a), &parts[1..])
            } else if explicit_interp.is_some() {
                return None;
            } else {
                (GradientAngle::Deg(180.0), &parts[..])
            };
            let interp = default_interp(explicit_interp, rest);
            Some(Gradient::Linear { angle: angle_value, stops: stops(rest, ctx, current, dark)?, repeating, interp })
        }
        "radial-gradient" => {
            let shape_words = explicit_interp.is_some() || (!spec.is_empty() && spec.iter().all(|v| !is_color(std::slice::from_ref(*v))));
            let (mut circle, mut size, mut center) = (false, RadialSize::FarthestCorner, [Length::percent(50.0), Length::percent(50.0)]);
            let rest = if shape_words {
                if !spec.is_empty() {
                    let at = spec.iter().position(|v| ident(v).as_deref() == Some("at"));
                    let (shape, position) = match at {
                        Some(i) => (&spec[..i], &spec[i + 1..]),
                        None => (&spec[..], &[][..]),
                    };
                    let mut lengths = Vec::new();
                    for v in shape {
                        match ident(v).as_deref() {
                            Some("circle") => circle = true,
                            Some("ellipse") => {}
                            Some("closest-side") => size = RadialSize::ClosestSide,
                            Some("farthest-side") => size = RadialSize::FarthestSide,
                            Some("closest-corner") => size = RadialSize::ClosestCorner,
                            Some("farthest-corner") => size = RadialSize::FarthestCorner,
                            _ => lengths.push(parse_length(std::slice::from_ref(*v), ctx)?),
                        }
                    }
                    match lengths.as_slice() {
                        [r] => {
                            circle = true;
                            size = RadialSize::Explicit(r.clone(), r.clone());
                        }
                        [a, b] => size = RadialSize::Explicit(a.clone(), b.clone()),
                        _ => {}
                    }
                    if !position.is_empty() {
                        center = parse_position(position, ctx)?;
                    }
                }
                &parts[1..]
            } else {
                &parts[..]
            };
            let interp = default_interp(explicit_interp, rest);
            Some(Gradient::Radial { circle, size, center, stops: stops(rest, ctx, current, dark)?, repeating, interp })
        }
        "conic-gradient" => {
            let mut from_deg = 0.0f32;
            let mut center = [Length::percent(50.0), Length::percent(50.0)];
            let has_prelude = explicit_interp.is_some() || spec.iter().any(|v| matches!(ident(v).as_deref(), Some("from" | "at")));
            let rest = if has_prelude {
                if !spec.is_empty() {
                    let at = spec.iter().position(|v| ident(v).as_deref() == Some("at"));
                    let (before_at, after_at) = match at {
                        Some(i) => (&spec[..i], &spec[i + 1..]),
                        None => (&spec[..], &[][..]),
                    };
                    if let Some(fi) = before_at.iter().position(|v| ident(v).as_deref() == Some("from")) {
                        if let Some(av) = before_at.get(fi + 1) {
                            if let Some(a) = angle(av) {
                                from_deg = a;
                            }
                        }
                    }
                    if !after_at.is_empty() {
                        if let Some(c) = parse_position(after_at, ctx) {
                            center = c;
                        }
                    }
                }
                &parts[1..]
            } else {
                &parts[..]
            };
            let mut conic_stops = Vec::new();
            let mut pending_hint: Option<Length> = None;
            for part in rest {
                let items = non_ws(part);
                if items.is_empty() {
                    return None;
                }
                let Some((color_at, (color, rich))) = items.iter().enumerate().find_map(|(i, v)| {
                    parse_stop_color(*v, ctx, current, dark).map(|c| (i, c))
                }) else {
                    if conic_stops.is_empty() || pending_hint.is_some() || items.len() != 1 {
                        return None;
                    }
                    pending_hint = Some(parse_angle_percentage(items[0], ctx)?);
                    continue;
                };
                let mut positions: Vec<Length> = Vec::new();
                for (i, v) in items.iter().enumerate() {
                    if i == color_at {
                        continue;
                    }
                    positions.push(parse_angle_percentage(*v, ctx)?);
                }
                if positions.len() > 2 {
                    return None;
                }
                let hint = pending_hint.take();
                match positions.as_slice() {
                    [] => conic_stops.push(ColorStop { color, rich: Some(rich), position: None, hint }),
                    [p] => conic_stops.push(ColorStop { color, rich: Some(rich), position: Some(p.clone()), hint }),
                    [a, b] => {
                        conic_stops.push(ColorStop { color, rich: Some(rich), position: Some(a.clone()), hint });
                        conic_stops.push(ColorStop { color, rich: Some(rich), position: Some(b.clone()), hint: None });
                    }
                    _ => unreachable!(),
                }
            }
            if pending_hint.is_some() || conic_stops.is_empty() {
                return None;
            }
            if conic_stops.len() == 1 {
                conic_stops.push(ColorStop { hint: None, ..conic_stops[0].clone() });
            }
            let interp = default_interp(explicit_interp, rest);
            Some(Gradient::Conic { from_deg, center, stops: conic_stops, repeating, interp })
        }
        _ => None,
    }
}

fn solid_color_bg(color: Color, rich: crate::color::Rich) -> BgImage {
    let stop = ColorStop { color, rich: Some(rich), position: None, hint: None };
    BgImage::Gradient(std::sync::Arc::new(Gradient::Linear {
        angle: GradientAngle::Deg(180.0),
        stops: vec![stop.clone(), stop],
        repeating: false,
        interp: None,
    }))
}

/// Parse `image( [ <image-tags>? [ <image-src> , ]* [ <image-src> | <color> ] ] )` (CSS Images 4 §2.3).
fn parse_image_fn(values: &[CV], ctx: &Ctx, current: Color, dark: bool) -> Option<BgImage> {
    let parts = layers(values);
    if parts.is_empty() {
        return None;
    }
    let mut entries: Vec<BgImage> = Vec::with_capacity(parts.len());
    let last_idx = parts.len() - 1;
    for (idx, part) in parts.iter().enumerate() {
        let mut items = non_ws(part);
        if items.is_empty() {
            return None;
        }
        // Optional `<image-tags>` (`ltr` | `rtl` | `bidi`) on first item.
        if idx == 0 && items.len() > 1 && items[0].ident().is_some_and(|w| matches!(w.to_ascii_lowercase().as_str(), "ltr" | "rtl" | "bidi")) {
            items.remove(0);
        }
        if items.len() != 1 {
            return None;
        }
        let item = items[0];
        if let CV::Token(Token::Str(s)) = item {
            if !s.trim().is_empty() {
                entries.push(BgImage::Url(s.clone()));
            }
        } else if let Some(u) = url_of(item) {
            if !u.trim().is_empty() {
                entries.push(BgImage::Url(u));
            }
        } else if idx == last_idx {
            let (color, rich) = parse_stop_color(item, ctx, current, dark)?;
            entries.push(solid_color_bg(color, rich));
        } else {
            return None;
        }
    }
    match entries.len() {
        0 => Some(BgImage::None),
        1 => Some(entries.pop().unwrap()),
        _ => Some(BgImage::Fallback(std::sync::Arc::from(entries))),
    }
}

pub(crate) fn parse_image(v: &[CV], ctx: &Ctx) -> BgImage {
    image_with_resolution_ctx(v, ctx, Color::BLACK, false).0
}

#[cfg(test)]
fn image_with_resolution(v: &[CV], ctx: &Ctx) -> (BgImage, f32) {
    image_with_resolution_ctx(v, ctx, Color::BLACK, false)
}

fn image_with_resolution_ctx(v: &[CV], ctx: &Ctx, current: Color, dark: bool) -> (BgImage, f32) {
    let items = non_ws(v);
    let Some(&first) = items.first() else { return (BgImage::None, 1.0) };
    if let CV::Function { name, values } = first {
        let low = name.to_ascii_lowercase();
        if low == "light-dark" {
            let parts = layers(values);
            if parts.len() == 2 {
                let chosen = if dark { parts[1] } else { parts[0] };
                return image_with_resolution_ctx(chosen, ctx, current, dark);
            }
            return (BgImage::None, 1.0);
        }
        if low == "image-set" || low == "-webkit-image-set" {
            return parse_image_set(values, ctx, current, dark).unwrap_or((BgImage::None, 1.0));
        }
        if low == "image" {
            return (parse_image_fn(values, ctx, current, dark).unwrap_or(BgImage::None), 1.0);
        }
    }
    if let Some(url) = url_of(first) {
        return if url.trim().is_empty() { (BgImage::None, 1.0) } else { (BgImage::Url(url), 1.0) };
    }
    match first {
        CV::Function { name, values } => match gradient(&name.to_ascii_lowercase(), values, ctx, current, dark) {
            Some(g) => (BgImage::Gradient(std::sync::Arc::new(g)), 1.0),
            None => (BgImage::None, 1.0),
        },
        _ => (BgImage::None, 1.0),
    }
}

fn size(v: &[CV], ctx: &Ctx) -> BgSize {
    let items = non_ws(v);
    let one = |v: &CV| match ident(v).as_deref() {
        Some("auto") => Some(Size::Auto),
        _ => parse_length(std::slice::from_ref(v), ctx).map(Size::Len),
    };
    match items.as_slice() {
        [v] if ident(v).as_deref() == Some("cover") => BgSize::Cover,
        [v] if ident(v).as_deref() == Some("contain") => BgSize::Contain,
        [v] => match one(v) {
            Some(Size::Auto) | None => BgSize::Auto,
            Some(w) => BgSize::Explicit(w, Size::Auto),
        },
        [a, b] => match (one(a), one(b)) {
            (Some(Size::Auto), Some(Size::Auto)) => BgSize::Auto,
            (Some(w), Some(h)) => BgSize::Explicit(w, h),
            _ => BgSize::Auto,
        },
        _ => BgSize::Auto,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Fill {
    #[default]
    Repeat,
    Space,
    Round,
}

fn fill(v: &[CV]) -> (Fill, Fill) {
    let words: Vec<String> = non_ws(v).iter().filter_map(|x| ident(x)).map(|w| w.to_ascii_lowercase()).collect();
    let one = |w: &str| match w {
        "space" => Fill::Space,
        "round" => Fill::Round,
        _ => Fill::Repeat,
    };
    match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [w] => (one(w), one(w)),
        [a, b] => (one(a), one(b)),
        _ => (Fill::Repeat, Fill::Repeat),
    }
}

fn repeat(v: &[CV]) -> (bool, bool) {
    let words: Vec<String> = non_ws(v).iter().filter_map(|x| ident(x)).collect();
    let one = |w: &str| !matches!(w, "no-repeat");
    match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["repeat-x"] => (true, false),
        ["repeat-y"] => (false, true),
        [w] => (one(w), one(w)),
        [a, b] => (one(a), one(b)),
        _ => (true, true),
    }
}

/// Combine the background longhands into layers, first (topmost) first. Lists
/// shorter than the image list repeat.
#[allow(clippy::too_many_arguments)]
pub fn compute_layers(images: Option<&[CV]>, positions: Option<&[CV]>, sizes: Option<&[CV]>, repeats: Option<&[CV]>, attachments: Option<&[CV]>, boxes: [Option<&[CV]>; 2], blend_modes: Option<&[CV]>, ctx: &Ctx) -> Vec<BgLayer> {
    layers_with(images, positions, sizes, repeats, attachments, boxes, [None, None], blend_modes, 1, ctx, Color::BLACK, false)
}

/// Like [`compute_layers`], resolving `currentcolor` and `light-dark()` against
/// the element's computed `color` and color-scheme.
#[allow(clippy::too_many_arguments)]
pub fn compute_layers_with_color(images: Option<&[CV]>, positions: Option<&[CV]>, sizes: Option<&[CV]>, repeats: Option<&[CV]>, attachments: Option<&[CV]>, boxes: [Option<&[CV]>; 2], blend_modes: Option<&[CV]>, ctx: &Ctx, current: Color, dark: bool) -> Vec<BgLayer> {
    layers_with(images, positions, sizes, repeats, attachments, boxes, [None, None], blend_modes, 1, ctx, current, dark)
}

/// The mask layers (CSS Masking 1, 7): as backgrounds, with `mask-composite`
/// and `mask-mode`, and `mask-origin` defaulting to the border box.
#[allow(clippy::too_many_arguments)]
pub fn compute_mask_layers(images: Option<&[CV]>, positions: Option<&[CV]>, sizes: Option<&[CV]>, repeats: Option<&[CV]>, boxes: [Option<&[CV]>; 2], modes: [Option<&[CV]>; 2], ctx: &Ctx) -> Vec<BgLayer> {
    layers_with(images, positions, sizes, repeats, None, boxes, modes, None, 0, ctx, Color::BLACK, false)
}

#[allow(clippy::too_many_arguments)]
pub fn compute_mask_layers_with_color(images: Option<&[CV]>, positions: Option<&[CV]>, sizes: Option<&[CV]>, repeats: Option<&[CV]>, boxes: [Option<&[CV]>; 2], modes: [Option<&[CV]>; 2], ctx: &Ctx, current: Color, dark: bool) -> Vec<BgLayer> {
    layers_with(images, positions, sizes, repeats, None, boxes, modes, None, 0, ctx, current, dark)
}

/// A `<geometry-box>` of `mask-origin` (CSS Masking 1 §7.4).
fn mask_origin_box_of(v: &[CV]) -> Option<u8> {
    box_of(v).or_else(|| match non_ws(v).first().and_then(|x| ident(x)).map(|w| w.to_ascii_lowercase()).as_deref() {
        Some("margin-box") => Some(BOX_MARGIN),
        Some("fill-box") => Some(BOX_FILL),
        Some("stroke-box") => Some(BOX_STROKE),
        Some("view-box") => Some(BOX_VIEW),
        _ => None,
    })
}

/// A `<geometry-box> | no-clip` of `mask-clip` (CSS Masking 1 §7.5).
fn mask_clip_box_of(v: &[CV]) -> Option<u8> {
    mask_origin_box_of(v).or_else(|| match non_ws(v).first().and_then(|x| ident(x)).map(|w| w.to_ascii_lowercase()).as_deref() {
        Some("no-clip") => Some(BOX_NO_CLIP),
        _ => None,
    })
}

#[allow(clippy::too_many_arguments)]
fn layers_with(images: Option<&[CV]>, positions: Option<&[CV]>, sizes: Option<&[CV]>, repeats: Option<&[CV]>, attachments: Option<&[CV]>, boxes: [Option<&[CV]>; 2], modes: [Option<&[CV]>; 2], blend_modes: Option<&[CV]>, origin_default: u8, ctx: &Ctx, current: Color, dark: bool) -> Vec<BgLayer> {
    let Some(images) = images else { return Vec::new() };
    let images: Vec<(BgImage, f32)> = layers(images).into_iter().map(|l| image_with_resolution_ctx(l, ctx, current, dark)).collect();
    if images.iter().all(|(i, _)| *i == BgImage::None) {
        return Vec::new();
    }
    fn list(v: Option<&[CV]>) -> Vec<&[CV]> {
        v.map(layers).unwrap_or_default()
    }
    fn pick<'a>(l: &[&'a [CV]], i: usize) -> Option<&'a [CV]> {
        if l.is_empty() { None } else { Some(l[i % l.len()]) }
    }
    let (positions, sizes, repeats, attachments) = (list(positions), list(sizes), list(repeats), list(attachments));
    let (origins, clips) = (list(boxes[0]), list(boxes[1]));
    let (composites, mask_modes) = (list(modes[0]), list(modes[1]));
    let blend_list = list(blend_modes);
    let word = |v: &[CV]| non_ws(v).first().and_then(|w| ident(w)).map(|w| w.to_ascii_lowercase());
    let origin_box_of = if origin_default == 0 { mask_origin_box_of } else { box_of };
    let clip_box_of = if origin_default == 0 { mask_clip_box_of } else { bg_clip_box_of };
    images
        .into_iter()
        .enumerate()
        .filter(|(_, (image, _))| *image != BgImage::None)
        .map(|(i, (image, resolution))| BgLayer {
            image,
            resolution,
            size: pick(&sizes, i).map_or(BgSize::Auto, |v| size(v, ctx)),
            position: pick(&positions, i).and_then(|v| parse_position(&non_ws(v), ctx)).unwrap_or([Length::ZERO, Length::ZERO]),
            repeat: pick(&repeats, i).map_or((true, true), repeat),
            fill: pick(&repeats, i).map_or((Fill::Repeat, Fill::Repeat), fill),
            origin: pick(&origins, i).and_then(origin_box_of).unwrap_or(origin_default),
            clip: pick(&clips, i).and_then(clip_box_of).unwrap_or(0),
            composite: match pick(&composites, i).and_then(word).as_deref() {
                Some("subtract") => 1,
                Some("intersect") => 2,
                Some("exclude") => 3,
                _ => 0,
            },
            blend_mode: pick(&blend_list, i).and_then(word).and_then(|w| crate::BlendMode::from_keyword(&w)).unwrap_or(crate::BlendMode::Normal),
            mode: match pick(&mask_modes, i).and_then(word).as_deref() {
                Some("alpha") => 1,
                Some("luminance") => 2,
                _ => 0,
            },
            fixed: pick(&attachments, i).is_some_and(|v| non_ws(v).first().and_then(|w| w.ident()).is_some_and(|w| w.eq_ignore_ascii_case("fixed"))),
            local: pick(&attachments, i).is_some_and(|v| non_ws(v).first().and_then(|w| w.ident()).is_some_and(|w| w.eq_ignore_ascii_case("local"))),
        })
        .take(16)
        .collect()
}

/// Every URL in a background-image value (for loaders that want to prefetch).
pub fn urls(layers: &[BgLayer]) -> impl Iterator<Item = &str> {
    layers.iter().flat_map(|l| {
        let slice: &[BgImage] = match &l.image {
            BgImage::Fallback(list) => list,
            other => std::slice::from_ref(other),
        };
        slice.iter().filter_map(|img| match img {
            BgImage::Url(u) => Some(u.as_str()),
            _ => None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTX: Ctx = Ctx { font_size: 16.0, root_font_size: 16.0, viewport_width: 1000.0, viewport_height: 800.0, container_width: 1000.0, container_height: 800.0, line_height: 0.0, ch: 0.0, ex: 0.0, zoom: 1.0 };

    fn vals(s: &str) -> Vec<CV> {
        slop_css::parse_declarations(&format!("x: {s}")).remove(0).value
    }

    fn layers_of(shorthand: &str) -> (Vec<BgLayer>, Vec<CV>) {
        let [i, p, s, r, c, a, o, k] = expand_shorthand(&vals(shorthand));
        (compute_layers(Some(&i), Some(&p), Some(&s), Some(&r), Some(&a), [Some(&o), Some(&k)], None, &CTX), c)
    }

    #[test]
    fn shorthand_layers() {
        let (l, color) = layers_of("url(a.png) no-repeat right 10px top / cover, linear-gradient(red, blue) #fff");
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].image, BgImage::Url("a.png".into()));
        assert_eq!(l[0].repeat, (false, false));
        assert_eq!((l[0].origin, l[0].clip), (1, 0));
        assert_eq!(l[0].size, BgSize::Cover);
        assert_eq!(l[0].position[0].resolve(100.0), 90.0);
        assert_eq!(l[0].position[1].resolve(100.0), 0.0);
        assert!(matches!(&l[1].image, BgImage::Gradient(g) if matches!(**g, Gradient::Linear { angle: GradientAngle::Deg(a), .. } if a == 180.0)));
        assert_eq!(color, vals("#fff"));
        assert!(layers_of("none").0.is_empty());
        assert!(layers_of("#ccc").0.is_empty());
    }

    #[test]
    fn positions_and_sizes() {
        let p = |s: &str| parse_position(&non_ws(&vals(s)), &CTX).map(|[x, y]| (x.resolve(100.0), y.resolve(100.0)));
        assert_eq!(p("center"), Some((50.0, 50.0)));
        assert_eq!(p("top"), Some((50.0, 0.0)));
        assert_eq!(p("bottom right"), Some((100.0, 100.0)));
        assert_eq!(p("10px 25%"), Some((10.0, 25.0)));
        assert_eq!(p("right 5px bottom 10%"), Some((95.0, 90.0)));
        assert_eq!(size(&vals("50% auto"), &CTX), BgSize::Explicit(Size::Len(Length::percent(50.0)), Size::Auto));
        assert_eq!(repeat(&vals("repeat-x")), (true, false));
    }

    #[test]
    fn gradients() {
        let g = |s: &str| match parse_image(&vals(s), &CTX) {
            BgImage::Gradient(g) => (*g).clone(),
            other => panic!("{s}: {other:?}"),
        };
        assert!(matches!(g("linear-gradient(to top right, red 10%, blue)"), Gradient::Linear { angle: GradientAngle::Corner(x, y), ref stops, .. } if x == 1.0 && y == -1.0 && stops.len() == 2));
        assert!(matches!(g("linear-gradient(45deg, red, green 30% 60%, blue)"), Gradient::Linear { ref stops, .. } if stops.len() == 4));
        assert!(matches!(g("radial-gradient(circle at top left, #fff, #000)"), Gradient::Radial { circle: true, ref center, .. } if center[0].resolve(10.0) == 0.0));
        assert!(matches!(g("repeating-linear-gradient(90deg, red 0 10px, blue 10px 20px)"), Gradient::Linear { repeating: true, .. }));
        assert!(matches!(g("conic-gradient(red, blue)"), Gradient::Conic { from_deg, ref stops, repeating: false, .. } if from_deg == 0.0 && stops.len() == 2));
    }

    #[test]
    fn shorthand_boxes_set_origin_and_clip() {
        let (l, _) = layers_of("url(a.png) content-box");
        assert_eq!((l[0].origin, l[0].clip), (2, 2));
        let (l, _) = layers_of("url(a.png) border-box padding-box fixed");
        assert_eq!((l[0].origin, l[0].clip), (0, 1));
        assert!(l[0].fixed);
    }

    #[test]
    fn image_set_selection_and_filtering() {
        // Smallest >= 1x wins; unordered resolutions
        let (img, res) = image_with_resolution(&vals("image-set(url(red.png) 2x, url(green.png) 1x)"), &CTX);
        assert_eq!(img, BgImage::Url("green.png".into()));
        assert_eq!(res, 1.0);
        // First wins on tie
        let (img, _) = image_with_resolution(&vals("image-set(url(a.png) 1x, url(b.png) 1x)"), &CTX);
        assert_eq!(img, BgImage::Url("a.png".into()));
        // Skip unsupported MIME type; type() before resolution
        let (img, res) = image_with_resolution(&vals("image-set(url(bad.png) 1x type('image/unsupported'), url(ok.png) type('image/png') 2x)"), &CTX);
        assert_eq!(img, BgImage::Url("ok.png".into()));
        assert_eq!(res, 2.0);
        // All unsupported -> BgImage::None
        let (img, _) = image_with_resolution(&vals("image-set(url(bad.png) 1x type('image/unsupported'))"), &CTX);
        assert_eq!(img, BgImage::None);
        // Zero / clamped negative resolution -> BgImage::None
        let (img, _) = image_with_resolution(&vals("image-set(url(red.png) 0x)"), &CTX);
        assert_eq!(img, BgImage::None);
        let (img, _) = image_with_resolution(&vals("image-set(url(red.png) calc(-1 * 1x))"), &CTX);
        assert_eq!(img, BgImage::None);
        // Sub-1x resolution preserved
        let (img, res) = image_with_resolution(&vals("-webkit-image-set('green.png' 0.5x)"), &CTX);
        assert_eq!(img, BgImage::Url("green.png".into()));
        assert_eq!(res, 0.5);
        // Gradient inside image-set()
        let (img, res) = image_with_resolution(&vals("image-set(linear-gradient(green, lightgreen) 1x)"), &CTX);
        assert!(matches!(img, BgImage::Gradient(_)));
        assert_eq!(res, 1.0);
        // Nested image-set rejected
        let (img, _) = image_with_resolution(&vals("image-set(image-set(url(a.png)) 2x)"), &CTX);
        assert_eq!(img, BgImage::None);
    }

    #[test]
    fn css_images_currentcolor_hints_image_fn_and_conic_calc() {
        let green = Color::rgb(0, 128, 0);
        // currentcolor resolved against element color
        let (img, _) = image_with_resolution_ctx(&vals("linear-gradient(currentcolor, blue)"), &CTX, green, false);
        assert!(matches!(img, BgImage::Gradient(ref g) if matches!(&**g, Gradient::Linear { stops, .. } if stops[0].color == green)));
        // color interpolation hint attached to next stop
        let (img, _) = image_with_resolution_ctx(&vals("linear-gradient(red, 25%, blue)"), &CTX, green, false);
        assert!(matches!(img, BgImage::Gradient(ref g) if matches!(&**g, Gradient::Linear { stops, .. } if stops.len() == 2 && stops[1].hint.as_ref().is_some_and(|h| (h.resolve(100.0) - 25.0).abs() < 0.01))));
        // image(<color>) and image("url", fallback)
        let (img, _) = image_with_resolution_ctx(&vals("image(currentcolor)"), &CTX, green, false);
        assert!(matches!(img, BgImage::Gradient(ref g) if matches!(&**g, Gradient::Linear { stops, .. } if stops[0].color == green)));
        let (img, _) = image_with_resolution_ctx(&vals("image('missing.png', green)"), &CTX, Color::BLACK, false);
        assert!(matches!(img, BgImage::Fallback(ref list) if list.len() == 2));
        // light-dark(<image>, <image>)
        let (img_l, _) = image_with_resolution_ctx(&vals("light-dark(url(a.png), url(b.png))"), &CTX, Color::BLACK, false);
        let (img_d, _) = image_with_resolution_ctx(&vals("light-dark(url(a.png), url(b.png))"), &CTX, Color::BLACK, true);
        assert_eq!(img_l, BgImage::Url("a.png".into()));
        assert_eq!(img_d, BgImage::Url("b.png".into()));
        // conic-gradient with calc(<angle> + <percentage>)
        let (img, _) = image_with_resolution_ctx(&vals("conic-gradient(red calc(90deg + 50%), blue)"), &CTX, Color::BLACK, false);
        assert!(matches!(img, BgImage::Gradient(ref g) if matches!(&**g, Gradient::Conic { stops, .. } if stops[0].position.as_ref().is_some_and(|p| (p.resolve(360.0) - 270.0).abs() < 0.1))));
        // relative color defaults to oklab
        let (img, _) = image_with_resolution_ctx(&vals("linear-gradient(rgb(255, 0, 0), rgb(from rgb(0, 255, 0) r g b))"), &CTX, Color::BLACK, false);
        assert!(matches!(img, BgImage::Gradient(ref g) if matches!(&**g, Gradient::Linear { interp: Some(ci), .. } if ci.space == crate::color::Space::Oklab)));
    }
}
