//! SVG rendering for SlopBrowse: basic shapes and paths, fills and strokes
//! (joins, caps, fill rules), transforms, nested viewports with `viewBox`
//! and `preserveAspectRatio` (clipping their overflow), `<use>` and
//! `<symbol>`, group opacity, linear and radial gradients (spread methods,
//! focal points), patterns, dashes, markers, `paint-order`, non-scaling
//! strokes, clip paths, masks, filters (all Filter Effects 1 primitives but
//! feImage, and the CSS filter functions), text (`<tspan>`, `<textPath>`),
//! `<image>` from `data:` URLs, CSS transforms with
//! `transform-origin`/`transform-box`, presentation attributes, `style`
//! attributes and `<style>` sheets (plus the embedding page's rules),
//! conditional processing (`<switch>`, `systemLanguage`), link regions of
//! `<a>`, and the end state of finished CSS/SMIL animations.
//!
//! Not supported: external `<image>` and `<use>` references, feImage,
//! vertical text, running animations.
//!
//! Conditional processing is evaluated against a fixed English user
//! language. Rendering is bounded by a work budget, so hostile documents
//! (reference fan-out, huge overdraw) finish in bounded time.
//!
//! SVG documents are parsed with the HTML parser, whose foreign-content
//! rules build the same tree an XML parser would for well-formed files.

mod animate;
mod filter;
mod geom;
mod raster;
mod text;

pub use geom::Transform;

/// The geometry, rasterizer and system-font text outlines behind SVG
/// painting, for other 2D renderers (the HTML `<canvas>` element).
pub mod path {
    pub use crate::geom::{Cap, Join, Point, Polyline, Seg, StrokeStyle, Transform, dash, flatten, parse_path, pt, stroke};
    pub use crate::raster::{Coverage, FillRule, Mask};
    pub use crate::text::{font_metrics, font_metrics_font, text_advance, text_advance_font, text_outline, text_outline_font, text_outline_font_spaced, text_outline_spaced};
    pub use slop_font::Font as VectorFont;
}
use geom::{Cap, Join, Point, Polyline, Seg, StrokeStyle, pt};
use raster::{FillRule, Mask};
use slop_css::{ComponentValue as CV, Declaration, Rule, Selector, Stylesheet, Token};
use slop_html::{Document, Namespace, NodeId};
use slop_image::Image;
use slop_style::Color;
use slop_style::values::{ColorValue, parse_color};
use std::collections::HashMap;

/// Clamp corner radii (top-left, top-right, bottom-right, bottom-left) so
/// adjacent corners never overlap (CSS Backgrounds 3, 5.5).
pub fn fit_radii(w: f32, h: f32, radii: [f32; 4]) -> [f32; 4] {
    let r = radii.map(|r| r.max(0.0));
    let mut f: f32 = 1.0;
    for (sum, side) in [(r[0] + r[1], w), (r[1] + r[2], h), (r[2] + r[3], w), (r[3] + r[0], h)] {
        if sum > side && sum > 0.0 {
            f = f.min(side / sum);
        }
    }
    r.map(|v| v * f.max(0.0))
}

fn round_rect_points(rect: [f32; 4], radii: [f32; 4]) -> Vec<Point> {
    let [x, y, w, h] = rect;
    let [tl, tr, br, bl] = fit_radii(w, h, radii);
    let mut segs = vec![Seg::Move(pt(x + tl, y)), Seg::Line(pt(x + w - tr, y))];
    if tr > 0.0 {
        geom::arc(&mut segs, pt(x + w - tr, y), tr, tr, 0.0, false, true, pt(x + w, y + tr));
    }
    segs.push(Seg::Line(pt(x + w, y + h - br)));
    if br > 0.0 {
        geom::arc(&mut segs, pt(x + w, y + h - br), br, br, 0.0, false, true, pt(x + w - br, y + h));
    }
    segs.push(Seg::Line(pt(x + bl, y + h)));
    if bl > 0.0 {
        geom::arc(&mut segs, pt(x + bl, y + h), bl, bl, 0.0, false, true, pt(x, y + h - bl));
    }
    segs.push(Seg::Line(pt(x, y + tl)));
    if tl > 0.0 {
        geom::arc(&mut segs, pt(x, y + tl), tl, tl, 0.0, false, true, pt(x + tl, y));
    }
    segs.push(Seg::Close);
    geom::flatten(&segs, 0.1).into_iter().next().map(|l| l.points).unwrap_or_default()
}

/// Coverage (0..=1 per pixel) of a rounded rectangle in a `width` x
/// `height` grid. `rect` is x, y, w, h in pixels.
pub fn round_rect_coverage(width: usize, height: usize, rect: [f32; 4], radii: [f32; 4]) -> Vec<f32> {
    let mut mask = Mask::new(width, height);
    mask.polygon(&round_rect_points(rect, radii));
    mask.finish(FillRule::NonZero).data
}

/// Coverage of the ring between two rounded rectangles (a rounded border).
pub fn round_ring_coverage(width: usize, height: usize, outer: [f32; 4], outer_radii: [f32; 4], inner: [f32; 4], inner_radii: [f32; 4]) -> Vec<f32> {
    let mut mask = Mask::new(width, height);
    mask.polygon(&round_rect_points(outer, outer_radii));
    if inner[2] > 0.0 && inner[3] > 0.0 {
        mask.polygon(&round_rect_points(inner, inner_radii));
    }
    mask.finish(FillRule::EvenOdd).data
}

/// The outline of a `<polyline>` or `<polygon>` from its `points` (empty
/// without any).
fn poly_segs(points: &str, closed: bool) -> Vec<Seg> {
    let v = geom::numbers(points);
    let mut segs: Vec<Seg> = v.chunks_exact(2).enumerate().map(|(i, c)| if i == 0 { Seg::Move(pt(c[0], c[1])) } else { Seg::Line(pt(c[0], c[1])) }).collect();
    if closed && !segs.is_empty() {
        segs.push(Seg::Close);
    }
    segs
}

/// Largest image we render, in pixels.
const MAX_PIXELS: usize = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
/// Work allowed for one render, in units of one element visit or
/// `PIXELS_PER_UNIT` pixels filled or composited. This bounds "billion
/// laughs" documents (`<use>` fan-out) and huge overdraw; whatever is left
/// when it runs out is not drawn. It is about ten seconds of work.
const WORK_BUDGET: u64 = 4_000_000;
const PIXELS_PER_UNIT: u64 = 1024;
/// The cost of visiting one element (styling it, building its geometry).
const ELEMENT_COST: u64 = 4;
/// Curve points made (flattened, stroked, transformed) per unit of work.
const POINTS_PER_UNIT: u64 = 16;
/// Bytes of path data parsed per unit of work.
const BYTES_PER_UNIT: u64 = 64;
/// The cost of shaping and outlining one character of text.
const GLYPH_COST: u64 = 1;
/// Layers alive at once (each nested group, clip, mask, filter and clipped
/// viewport holds one), and the pixels they may hold together: past these
/// a layered element is not drawn rather than committing gigabytes.
const MAX_LAYERS: usize = 32;
const MAX_LAYER_PIXELS: usize = 2 * MAX_PIXELS;
/// An empty dirty rectangle.
const CLEAN: [usize; 4] = [usize::MAX, usize::MAX, 0, 0];

/// A standalone SVG document (an `.svg` file).
/// Unit of a W3C Media Fragments 1.0 spatial `xywh=` fragment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpatialUnit {
    Pixel,
    Percent,
}

/// Parsed W3C Media Fragments 1.0 spatial clipping rectangle (`#xywh=...`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpatialFragment {
    pub unit: SpatialUnit,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Parsed SVG 2 §16.3.2 `#svgView(...)` specification.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewSpec {
    pub view_box: Option<[f32; 4]>,
    pub preserve_aspect_ratio: Option<String>,
    pub transform: Option<Transform>,
}

/// Parsed SVG URL fragment identifier (SVG 2 §16.3.2 + Media Fragments 1.0).
#[derive(Clone, Debug, PartialEq)]
pub enum SvgFragment {
    Spatial(SpatialFragment),
    View(ViewSpec),
    TargetId(String),
}

/// Validate a `preserveAspectRatio` value (SVG 2 §7.8).
/// Returns `(align, slice)` if valid, or `None` if malformed.
fn parse_preserve_aspect_ratio(raw: &str) -> Option<(&str, bool)> {
    let mut words = raw.split_ascii_whitespace();
    let mut first = words.next()?;
    if first == "defer" {
        first = words.next()?;
    }
    let valid_align = matches!(
        first,
        "none"
            | "xMinYMin"
            | "xMidYMin"
            | "xMaxYMin"
            | "xMinYMid"
            | "xMidYMid"
            | "xMaxYMid"
            | "xMinYMax"
            | "xMidYMax"
            | "xMaxYMax"
    );
    if !valid_align {
        return None;
    }
    let slice = match words.next() {
        None => false,
        Some("meet") => false,
        Some("slice") => true,
        Some(_) => return None,
    };
    if words.next().is_some() {
        return None;
    }
    Some((first, slice))
}

fn parse_uint_strict(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn parse_xywh_value(val: &str) -> Option<SpatialFragment> {
    let (unit, rest) = if let Some(r) = val.strip_prefix("pixel:") {
        (SpatialUnit::Pixel, r)
    } else if let Some(r) = val.strip_prefix("percent:") {
        (SpatialUnit::Percent, r)
    } else if val.contains(':') {
        // Unknown unit prefix (e.g. `px:`, `em:`) is invalid per Media Fragments 1.0.
        return None;
    } else {
        (SpatialUnit::Pixel, val)
    };
    let mut parts = rest.split(',');
    let x = parse_uint_strict(parts.next()?)?;
    let y = parse_uint_strict(parts.next()?)?;
    let w = parse_uint_strict(parts.next()?)?;
    let h = parse_uint_strict(parts.next()?)?;
    if parts.next().is_some() || w == 0 || h == 0 {
        return None;
    }
    if unit == SpatialUnit::Percent && (x.saturating_add(w) > 100 || y.saturating_add(h) > 100) {
        return None;
    }
    Some(SpatialFragment { unit, x, y, w, h })
}

fn parse_svg_view_spec(inner: &str) -> Option<ViewSpec> {
    let mut spec = ViewSpec { view_box: None, preserve_aspect_ratio: None, transform: None };
    let bytes = inner.as_bytes();
    let mut i = 0;
    let mut any = false;
    while i < bytes.len() {
        // Split on `;` at parenthesis depth 0.
        let start = i;
        let mut depth = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => {
                    if depth == 0 {
                        return None;
                    }
                    depth -= 1;
                }
                b';' if depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        if depth != 0 {
            return None;
        }
        let param = inner[start..i].trim();
        if i < bytes.len() && bytes[i] == b';' {
            i += 1;
        }
        if param.is_empty() {
            return None;
        }
        let open = param.find('(')?;
        if !param.ends_with(')') {
            return None;
        }
        let name = &param[..open];
        let arg = &param[open + 1..param.len() - 1];
        any = true;
        match name {
            "viewBox" => {
                let n = geom::numbers(arg);
                if n.len() != 4 || n[2] < 0.0 || n[3] < 0.0 {
                    return None;
                }
                spec.view_box = Some([n[0], n[1], n[2], n[3]]);
            }
            "preserveAspectRatio" => {
                let normalized = arg.replace(',', " ");
                if parse_preserve_aspect_ratio(&normalized).is_none() {
                    return None;
                }
                spec.preserve_aspect_ratio = Some(normalized);
            }
            "transform" => {
                let t = geom::parse_transform_opt(arg)?;
                spec.transform = Some(t);
            }
            "zoomAndPan" => {
                if !matches!(arg.trim(), "magnify" | "disable") {
                    return None;
                }
            }
            "viewTarget" => {
                // Legacy SVG 1.1 parameter; syntactically accepted.
            }
            _ => return None,
        }
    }
    any.then_some(spec)
}

/// Parse an SVG URL fragment (`#xywh=...`, `#svgView(...)`, or `#bareId`) per
/// SVG 2 §16.3.2 and W3C Media Fragments 1.0.
pub fn parse_fragment(raw: &str) -> Option<SvgFragment> {
    let frag = raw.strip_prefix('#').unwrap_or(raw);
    if frag.is_empty() {
        return None;
    }
    if let Some(rest) = frag.strip_prefix("svgView(") {
        // Find matching closing `)` for `svgView(`.
        let mut depth = 1usize;
        let mut close = None;
        for (idx, b) in rest.bytes().enumerate() {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let close = close?;
        let inner = &rest[..close];
        let trailing = &rest[close + 1..];
        // Per SVG 2 §16.3.2, `svgView(...)` may ONLY be followed by a time segment
        // (`&t=...`), never by a space segment (`&xywh=...`) or arbitrary junk.
        if !trailing.is_empty() {
            let after_amp = trailing.strip_prefix('&')?;
            if after_amp.is_empty() || !after_amp.split('&').all(|p| p.starts_with("t=")) {
                return None;
            }
        }
        return parse_svg_view_spec(inner).map(SvgFragment::View);
    }
    if frag.contains('=') {
        // W3C Media Fragments 1.0 name-value pairs separated by `&`; last valid `xywh=` wins.
        let mut spatial: Option<SpatialFragment> = None;
        for pair in frag.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "xywh" {
                    if let Some(sf) = parse_xywh_value(v) {
                        spatial = Some(sf);
                    }
                }
            }
        }
        return spatial.map(SvgFragment::Spatial);
    }
    // Bare element/view ID (percent-decoded if needed).
    let decoded = String::from_utf8(percent_decode(frag)).unwrap_or_else(|_| frag.to_string());
    Some(SvgFragment::TargetId(decoded))
}

#[derive(Clone)]
pub struct Svg {
    doc: Document,
    root: NodeId,
    fragment: Option<SvgFragment>,
}

/// Does this look like an SVG file?
pub fn sniff(data: &[u8]) -> bool {
    let head = &data[..data.len().min(4096)];
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    text.contains("<svg")
}

impl Svg {
    pub fn parse(text: &str) -> Option<Svg> {
        let doc = slop_html::parse(text);
        let root = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.namespace == Namespace::Svg && e.name == "svg"))?;
        Some(Svg { doc, root, fragment: None })
    }

    pub fn parse_with_fragment(text: &str, fragment: Option<&str>) -> Option<Svg> {
        let mut svg = Svg::parse(text)?;
        if let Some(f) = fragment {
            svg.fragment = parse_fragment(f);
        }
        Some(svg)
    }

    pub fn from_bytes(data: &[u8]) -> Option<Svg> {
        Svg::parse(&String::from_utf8_lossy(data))
    }

    pub fn from_bytes_with_fragment(data: &[u8], fragment: Option<&str>) -> Option<Svg> {
        Svg::parse_with_fragment(&String::from_utf8_lossy(data), fragment)
    }

    /// Return a copy of this SVG with the given URL fragment applied.
    pub fn with_fragment(mut self, fragment: &str) -> Self {
        self.fragment = parse_fragment(fragment);
        self
    }

    /// The parsed URL fragment, if any.
    pub fn fragment(&self) -> Option<&SvgFragment> {
        self.fragment.as_ref()
    }

    /// The size the file asks to be shown at, in CSS px.
    pub fn natural_size(&self) -> (f32, f32) {
        if let Some((_, _, _, Some(sz))) = resolve_fragment_view(&self.doc, self.root, self.fragment.as_ref()) {
            return sz;
        }
        natural_size(&self.doc, self.root).unwrap_or((300.0, 150.0))
    }

    /// Three-part intrinsic sizing information `(width, height, ratio)` per
    /// SVG 2 §7.1 and CSS Images 3 §5.3, without fabricating 300x150 fallbacks.
    pub fn intrinsic_size(&self) -> (Option<f32>, Option<f32>, Option<f32>) {
        if let Some((_, _, _, Some((w, h)))) = resolve_fragment_view(&self.doc, self.root, self.fragment.as_ref()) {
            let ratio = (w / h).is_finite().then_some(w / h).filter(|&r| r > 0.0);
            return (Some(w), Some(h), ratio);
        }
        intrinsic_size(&self.doc, self.root)
    }

    /// True if the root `<svg>` explicitly specifies a zero `width` or `height`
    /// (SVG 2 §5.1.2: a value of zero disables rendering).
    pub fn has_zero_dimension(&self) -> bool {
        let is_zero = |name: &str| {
            attr(&self.doc, self.root, name)
                .filter(|v| !v.contains('%'))
                .and_then(|v| length(v, 0.0))
                .is_some_and(|v| v == 0.0)
        };
        is_zero("width") || is_zero("height")
    }

    /// Whether the file gives a size of its own (`width`, `height`, or one
    /// of them with a `viewBox` ratio); without one, a background, mask, or
    /// `<img>` SVG fills its positioning/containing area (CSS Images 3, 5.3).
    pub fn has_natural_size(&self) -> bool {
        if let Some((_, _, _, Some(_))) = resolve_fragment_view(&self.doc, self.root, self.fragment.as_ref()) {
            return true;
        }
        has_explicit_size(&self.doc, self.root)
    }

    /// Whether the file has any intrinsic dimensions or `viewBox` aspect ratio.
    pub fn has_intrinsic_ratio(&self) -> bool {
        if let Some((_, _, _, Some(_))) = resolve_fragment_view(&self.doc, self.root, self.fragment.as_ref()) {
            return true;
        }
        natural_size(&self.doc, self.root).is_some()
    }

    /// Render at `width` x `height` pixels.
    pub fn render(&self, width: u32, height: u32) -> Image {
        render_inner_with_fragment(&self.doc, self.root, width, height, &Options::default(), WORK_BUDGET, self.fragment.as_ref()).0
    }

    /// Render at `width` x `height` pixels with SMIL animations evaluated at `time` seconds.
    pub fn render_at(&self, width: u32, height: u32, time: f32) -> Image {
        let prev = SVG_TIMES.with(|m| m.borrow_mut().insert(self.root, time));
        let img = self.render(width, height);
        SVG_TIMES.with(|m| match prev {
            Some(old) => {
                m.borrow_mut().insert(self.root, old);
            }
            None => {
                m.borrow_mut().remove(&self.root);
            }
        });
        img
    }

    /// Render at `width` x `height` device pixels at display scale `scale`,
    /// so an SVG without a `viewBox` uses `(width / scale, height / scale)` as
    /// its CSS viewport (SVG 2 §7.1, CSS Images 3 §5.3).
    pub fn render_scaled(&self, width: u32, height: u32, scale: f32) -> Image {
        render_inner_with_fragment(&self.doc, self.root, width, height, &Options { scale, ..Options::default() }, WORK_BUDGET, self.fragment.as_ref()).0
    }

    /// Render the `width` x `height` sub-rectangle at device offset `(ox, oy)`
    /// of an SVG sized to `(full_w, full_h)` device pixels. Used when a tiled
    /// or `cover`-sized vector background is too large to allocate in full.
    pub fn render_region(&self, full_w: f32, full_h: f32, ox: f32, oy: f32, width: u32, height: u32, scale: f32) -> Image {
        render_inner_region(&self.doc, self.root, full_w, full_h, ox, oy, width, height, &Options { scale, ..Options::default() }, WORK_BUDGET, self.fragment.as_ref()).0
    }

    /// Render with at most `budget` work; also the work left over.
    #[cfg(test)]
    fn render_within(&self, width: u32, height: u32, budget: u64) -> (Image, u64) {
        let (image, _, left) = render_inner_with_fragment(&self.doc, self.root, width, height, &Options::default(), budget, self.fragment.as_ref());
        (image, left)
    }

    /// Render as an embedded `<image>` SVG (SVG 2 §12.3: the `<image>` element's
    /// `preserveAspectRatio` positions the viewport, so the referenced SVG root's
    /// own `preserveAspectRatio` is overridden to `none`).
    fn render_embedded_within(&self, width: u32, height: u32, budget: u64) -> (Image, u64) {
        let (image, _, left) = render_inner_region_ex(
            &self.doc,
            self.root,
            width.max(1) as f32,
            height.max(1) as f32,
            0.0,
            0.0,
            width,
            height,
            &Options::default(),
            budget,
            self.fragment.as_ref(),
            true,
        );
        (image, left)
    }

    /// Render, also returning the links (`<a href>`) and where they drew.
    pub fn render_with_links(&self, width: u32, height: u32) -> (Image, Vec<Link>) {
        let (image, links, _) = render_inner_with_fragment(&self.doc, self.root, width, height, &Options::default(), WORK_BUDGET, self.fragment.as_ref());
        (image, links)
    }
}

/// What the embedding page provides.
pub struct Options<'a> {
    /// The value of `currentColor`.
    pub color: Color,
    /// The rules of the page's style sheets (inline SVG is styled by them too).
    pub page: Option<&'a PageRules>,
    /// Custom properties for `var()`: the value of `--name` on a node.
    pub vars: Option<&'a dyn Fn(NodeId, &str) -> Option<Vec<CV>>>,
    /// Other SVG documents, for `<use href="icons.svg#play">`: the loaded
    /// document for the part of an `href` before the `#`.
    pub external: Option<&'a dyn Fn(&str) -> Option<&'a Svg>>,
    /// Image pixels per CSS pixel, for an inline <svg> drawn into its CSS
    /// box: without a viewBox one user unit is one CSS pixel, whatever the
    /// width and height attributes say. 0: not known (an image file), the
    /// natural size is the user space.
    pub scale: f32,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options { color: Color::BLACK, page: None, vars: None, external: None, scale: 0.0 }
    }
}

/// The style rules that set SVG properties, gathered from a page's sheets
/// once for all its inline `<svg>`s: big sites have thousands (any rule
/// setting `color` or `display` counts), and gathering and testing them all
/// for every 16-pixel icon took far longer than drawing it.
#[derive(Default)]
pub struct PageRules {
    /// By specificity, in source order where equal.
    rules: Vec<(Selector, Vec<Declaration>)>,
    keyframes: animate::Keyframes,
    /// Rules by the id (`#`), class (`.`) or tag their subject requires,
    /// lower-cased; `universal` require none of these.
    by_key: HashMap<String, Vec<usize>>,
    universal: Vec<usize>,
}

impl PageRules {
    pub fn new(sheets: &[&Stylesheet]) -> PageRules {
        fn walk(rules: &[Rule], out: &mut Vec<(Selector, Vec<Declaration>)>, keyframes: &mut animate::Keyframes) {
            for r in rules {
                match r {
                    Rule::Style(s) => {
                        let decls: Vec<Declaration> = s.declarations.iter().filter(|d| PROPERTIES.contains(&d.name.as_str())).cloned().collect();
                        if !decls.is_empty() {
                            // Pseudo-elements never match an element.
                            for sel in s.selectors.iter().filter(|sel| !sel.subject().pseudo_element) {
                                out.push((sel.clone(), decls.clone()));
                            }
                        }
                    }
                    // Only the media rules that hold for a screen apply.
                    Rule::Media { query, rules } => {
                        if slop_css::media::evaluate(query, &slop_css::MediaEnv { width: 1100.0, height: 756.0, device_pixel_ratio: 1.0 }) {
                            walk(rules, out, keyframes);
                        }
                    }
                    Rule::Group(rules) | Rule::Layer { rules: Some(rules), .. } => walk(rules, out, keyframes),
                    Rule::Keyframes { name, frames } => animate::add_keyframes(keyframes, name, frames),
                    _ => {}
                }
            }
        }
        let mut page = PageRules::default();
        for sheet in sheets {
            walk(&sheet.rules, &mut page.rules, &mut page.keyframes);
        }
        page.rules.sort_by_key(|r| r.0.specificity);
        for (i, (sel, _)) in page.rules.iter().enumerate() {
            let subject = sel.subject();
            let key = if let Some(id) = subject.ids.first() {
                format!("#{id}")
            } else if let Some(class) = subject.classes.first() {
                format!(".{class}")
            } else if let Some(tag) = subject.tag.as_ref().filter(|t| t.as_str() != "*") {
                tag.clone()
            } else {
                page.universal.push(i);
                continue;
            };
            page.by_key.entry(key.to_ascii_lowercase()).or_default().push(i);
        }
        page
    }

    /// Look up a `by_key` entry using a stack-allocated ASCII-lowercased key
    /// (`prefix` is `Some(b'#')`, `Some(b'.')`, or `None`).
    #[inline]
    fn get_by_key(&self, prefix: Option<u8>, raw: &str) -> Option<&[usize]> {
        if self.by_key.is_empty() {
            return None;
        }
        let extra = usize::from(prefix.is_some());
        if raw.len() + extra <= 64 {
            let mut buf = [0u8; 64];
            if let Some(p) = prefix {
                buf[0] = p;
            }
            for (dst, &b) in buf[extra..extra + raw.len()].iter_mut().zip(raw.as_bytes()) {
                *dst = b.to_ascii_lowercase();
            }
            // SAFETY: ASCII lowercase preserves UTF-8 validity.
            let key = unsafe { std::str::from_utf8_unchecked(&buf[..extra + raw.len()]) };
            self.by_key.get(key).map(Vec::as_slice)
        } else {
            let mut key = String::with_capacity(raw.len() + extra);
            if let Some(p) = prefix {
                key.push(p as char);
            }
            for c in raw.chars() {
                key.push(c.to_ascii_lowercase());
            }
            self.by_key.get(&key).map(Vec::as_slice)
        }
    }

    /// The rules that may match `node`, in cascade order, into `out`.
    fn candidates(&self, doc: &Document, node: NodeId, out: &mut Vec<usize>) {
        out.clear();
        let Some(e) = doc.element(node) else { return };
        if !self.universal.is_empty() {
            out.extend_from_slice(&self.universal);
        }
        if !self.by_key.is_empty() {
            if let Some(id) = e.attr("id") {
                if let Some(v) = self.get_by_key(Some(b'#'), id) {
                    out.extend_from_slice(v);
                }
            }
            if let Some(classes) = e.attr("class") {
                for class in classes.split_ascii_whitespace() {
                    if let Some(v) = self.get_by_key(Some(b'.'), class) {
                        out.extend_from_slice(v);
                    }
                }
            }
            if let Some(v) = self.get_by_key(None, &e.name) {
                out.extend_from_slice(v);
            }
        }
        if out.len() > 1 {
            out.sort_unstable();
            out.dedup();
        }
    }

    /// The rules matching `node` with their specificity, in cascade order.
    fn matching<'r>(&'r self, doc: &Document, node: NodeId, out: &mut Vec<((u32, u32, u32), &'r [Declaration])>) {
        if self.rules.is_empty() {
            return;
        }
        let Some(e) = doc.element(node) else { return };
        // Ultra-fast skip when no universal rules exist and no id/class/tag key matches.
        if self.universal.is_empty() {
            let mut any = self.get_by_key(None, &e.name).is_some();
            if !any {
                if let Some(id) = e.attr("id") {
                    any = self.get_by_key(Some(b'#'), id).is_some();
                }
            }
            if !any {
                if let Some(classes) = e.attr("class") {
                    for class in classes.split_ascii_whitespace() {
                        if self.get_by_key(Some(b'.'), class).is_some() {
                            any = true;
                            break;
                        }
                    }
                }
            }
            if !any {
                return;
            }
        }
        let mut candidates = Vec::new();
        self.candidates(doc, node, &mut candidates);
        for i in candidates {
            let (sel, decls) = &self.rules[i];
            if slop_css::matches(sel, doc, node) {
                out.push((sel.specificity, decls));
            }
        }
    }
}

/// Replace `var(--name, fallback)` in a property value.
fn substitute(value: &str, node: NodeId, vars: &dyn Fn(NodeId, &str) -> Option<Vec<CV>>, depth: usize) -> String {
    let Some(start) = value.find("var(") else { return value.to_string() };
    if depth > 8 {
        return value.to_string();
    }
    // The matching parenthesis.
    let mut level = 0;
    let mut end = None;
    for (i, c) in value[start + 3..].char_indices() {
        match c {
            '(' => level += 1,
            ')' => {
                level -= 1;
                if level == 0 {
                    end = Some(start + 3 + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(end) = end else { return value.to_string() };
    let inner = &value[start + 4..end];
    let (name, fallback) = match inner.find(',') {
        Some(c) => (inner[..c].trim(), Some(inner[c + 1..].trim())),
        None => (inner.trim(), None),
    };
    let replacement = vars(node, name).map(|v| value_text(&v)).or_else(|| fallback.map(str::to_string)).unwrap_or_default();
    let replaced = format!("{}{}{}", &value[..start], replacement.trim(), &value[end + 1..]);
    substitute(&replaced, node, vars, depth + 1)
}

fn attr<'d>(doc: &'d Document, node: NodeId, name: &str) -> Option<&'d str> {
    doc.element(node)?.attr(name)
}

fn number(s: &str) -> Option<f32> {
    geom::numbers(s).first().copied()
}

/// Percent-decode a URL `#fragment` identifier (UTF-8).
pub(crate) fn decode_fragment(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Evaluate a CSS `calc(...)` expression (or bare length) into user units.
pub(crate) fn length_with_font(s: &str, reference: f32, font_size: f32) -> Option<f32> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s.as_bytes().get(..5).is_some_and(|p| p.eq_ignore_ascii_case(b"calc(")) && s.ends_with(')') {
        let mut parser = CalcParser::new(&s[5..s.len() - 1], reference, font_size);
        let val = parser.parse_add()?;
        parser.skip_ws();
        return (parser.pos == parser.src.len() && val.is_finite()).then_some(val);
    }
    let n = number(s)?;
    let unit = geom::unit_of(s).trim().to_ascii_lowercase();
    Some(match unit.as_str() {
        "" | "px" => n,
        "%" => n / 100.0 * reference,
        "pt" => n * 4.0 / 3.0,
        "pc" => n * 16.0,
        "em" => n * font_size,
        "rem" => n * 16.0,
        "ex" => n * font_size * 0.5,
        "in" => n * 96.0,
        "cm" => n * 96.0 / 2.54,
        "mm" => n * 96.0 / 25.4,
        "vw" | "vi" => {
            let (vw, _) = SVG_VIEWPORT.with(|v| v.get());
            n / 100.0 * vw
        }
        "vh" | "vb" => {
            let (_, vh) = SVG_VIEWPORT.with(|v| v.get());
            n / 100.0 * vh
        }
        "vmin" => {
            let (vw, vh) = SVG_VIEWPORT.with(|v| v.get());
            n / 100.0 * vw.min(vh)
        }
        "vmax" => {
            let (vw, vh) = SVG_VIEWPORT.with(|v| v.get());
            n / 100.0 * vw.max(vh)
        }
        _ => n,
    })
}

struct CalcParser<'a> {
    src: &'a [u8],
    pos: usize,
    reference: f32,
    font_size: f32,
}

impl<'a> CalcParser<'a> {
    fn new(s: &'a str, reference: f32, font_size: f32) -> Self {
        Self { src: s.as_bytes(), pos: 0, reference, font_size }
    }
    fn skip_ws(&mut self) {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }
    fn parse_add(&mut self) -> Option<f32> {
        let mut lhs = self.parse_mul()?;
        loop {
            self.skip_ws();
            if self.pos >= self.src.len() {
                break;
            }
            let op = self.src[self.pos];
            if op == b'+' || op == b'-' {
                self.pos += 1;
                let rhs = self.parse_mul()?;
                lhs = if op == b'+' { lhs + rhs } else { lhs - rhs };
            } else {
                break;
            }
        }
        Some(lhs)
    }
    fn parse_mul(&mut self) -> Option<f32> {
        let mut lhs = self.parse_atom()?;
        loop {
            self.skip_ws();
            if self.pos >= self.src.len() {
                break;
            }
            let op = self.src[self.pos];
            if op == b'*' || op == b'/' {
                self.pos += 1;
                let rhs = self.parse_atom()?;
                if op == b'*' {
                    lhs *= rhs;
                } else {
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs /= rhs;
                }
            } else {
                break;
            }
        }
        Some(lhs)
    }
    fn parse_atom(&mut self) -> Option<f32> {
        self.skip_ws();
        if self.pos >= self.src.len() {
            return None;
        }
        let rest = std::str::from_utf8(&self.src[self.pos..]).ok()?;
        if rest.as_bytes().get(..5).is_some_and(|p| p.eq_ignore_ascii_case(b"calc(")) {
            self.pos += 5;
            let v = self.parse_add()?;
            self.skip_ws();
            if self.src.get(self.pos) != Some(&b')') {
                return None;
            }
            self.pos += 1;
            return Some(v);
        }
        if self.src[self.pos] == b'(' {
            self.pos += 1;
            let v = self.parse_add()?;
            self.skip_ws();
            if self.src.get(self.pos) != Some(&b')') {
                return None;
            }
            self.pos += 1;
            return Some(v);
        }
        let start = self.pos;
        if matches!(self.src[self.pos], b'+' | b'-') {
            self.pos += 1;
        }
        let mut digits = false;
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() {
            self.pos += 1;
            digits = true;
        }
        if self.pos < self.src.len() && self.src[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() {
                self.pos += 1;
                digits = true;
            }
        }
        if !digits {
            return None;
        }
        if self.pos < self.src.len() && matches!(self.src[self.pos], b'e' | b'E') {
            let save = self.pos;
            self.pos += 1;
            if self.pos < self.src.len() && matches!(self.src[self.pos], b'+' | b'-') {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_start {
                self.pos = save;
            }
        }
        let num_end = self.pos;
        let val: f32 = std::str::from_utf8(&self.src[start..num_end]).ok()?.parse().ok()?;
        let unit_start = self.pos;
        if self.pos < self.src.len() && self.src[self.pos] == b'%' {
            self.pos += 1;
        } else {
            while self.pos < self.src.len() && self.src[self.pos].is_ascii_alphabetic() {
                self.pos += 1;
            }
        }
        let unit = std::str::from_utf8(&self.src[unit_start..self.pos]).ok()?.to_ascii_lowercase();
        Some(match unit.as_str() {
            "" | "px" => val,
            "%" => val / 100.0 * self.reference,
            "pt" => val * 4.0 / 3.0,
            "pc" => val * 16.0,
            "em" => val * self.font_size,
            "rem" => val * 16.0,
            "ex" => val * self.font_size * 0.5,
            "in" => val * 96.0,
            "cm" => val * 96.0 / 2.54,
            "mm" => val * 96.0 / 25.4,
            "vw" | "vi" => {
                let (vw, _) = SVG_VIEWPORT.with(|v| v.get());
                val / 100.0 * vw
            }
            "vh" | "vb" => {
                let (_, vh) = SVG_VIEWPORT.with(|v| v.get());
                val / 100.0 * vh
            }
            "vmin" => {
                let (vw, vh) = SVG_VIEWPORT.with(|v| v.get());
                val / 100.0 * vw.min(vh)
            }
            "vmax" => {
                let (vw, vh) = SVG_VIEWPORT.with(|v| v.get());
                val / 100.0 * vw.max(vh)
            }
            _ => return None,
        })
    }
}

/// A length attribute in user units; percentages of `reference`.
fn length(s: &str, reference: f32) -> Option<f32> {
    length_with_font(s, reference, 16.0)
}

fn view_box(doc: &Document, node: NodeId) -> Option<[f32; 4]> {
    let v = geom::numbers(attr(doc, node, "viewBox")?);
    (v.len() == 4 && v[2] > 0.0 && v[3] > 0.0).then(|| [v[0], v[1], v[2], v[3]])
}

/// Whether an `<svg>` element gives a non-percentage `width` or `height`
/// attribute of its own (a `viewBox`-only SVG has only a natural aspect ratio,
/// no natural width or height: SVG 2 §4.2, CSS Images 3 §5.3).
pub fn has_explicit_size(doc: &Document, svg: NodeId) -> bool {
    let fixed = |name: &str| attr(doc, svg, name).filter(|v| !v.contains('%')).and_then(|v| length(v, 0.0)).filter(|v| *v > 0.0);
    fixed("width").is_some() || fixed("height").is_some()
}

/// Three-part intrinsic sizing information `(width, height, ratio)` for an
/// `<svg>` element (SVG 2 §7.1, CSS Images 3 §5.3):
/// - `width` / `height`: `Some(v)` only for non-percentage, finite, positive lengths.
/// - `ratio`: `width / height` if both are present, else `viewBox.w / viewBox.h` if
///   a positive `viewBox` is present, else `None`.
/// Never fabricates 300x150 fallback dimensions.
pub fn intrinsic_size(doc: &Document, svg: NodeId) -> (Option<f32>, Option<f32>, Option<f32>) {
    let fixed = |name: &str| {
        attr(doc, svg, name)
            .filter(|v| !v.contains('%'))
            .and_then(|v| length(v, 0.0))
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    let width = fixed("width");
    let height = fixed("height");
    let ratio = match (width, height) {
        (Some(w), Some(h)) => {
            let r = w / h;
            (r.is_finite() && r > 0.0).then_some(r)
        }
        _ => view_box(doc, svg).and_then(|v| {
            let r = v[2] / v[3];
            (r.is_finite() && r > 0.0).then_some(r)
        }),
    };
    (width, height, ratio)
}

/// The size an `<svg>` element asks for: `width`/`height`, else the
/// `viewBox`, keeping its aspect ratio when only one is given.
pub fn natural_size(doc: &Document, svg: NodeId) -> Option<(f32, f32)> {
    let fixed = |name: &str| attr(doc, svg, name).filter(|v| !v.contains('%')).and_then(|v| length(v, 0.0)).filter(|v| *v > 0.0);
    let vb = view_box(doc, svg);
    let ratio = vb.map(|v| v[2] / v[3]);
    match (fixed("width"), fixed("height"), ratio) {
        (Some(w), Some(h), _) => Some((w, h)),
        (Some(w), None, Some(r)) => Some((w, w / r)),
        (None, Some(h), Some(r)) => Some((h * r, h)),
        (Some(w), None, None) => Some((w, 150.0)),
        (None, Some(h), None) => Some((300.0, h)),
        (None, None, _) => vb.map(|v| (v[2], v[3])),
    }
}

/// `preserveAspectRatio` for a viewport of `w` x `h` (SVG 2 §7.8).
fn fit(view: [f32; 4], w: f32, h: f32, par: Option<&str>) -> Transform {
    let (align, slice) = par.and_then(parse_preserve_aspect_ratio).unwrap_or(("xMidYMid", false));
    let (mut sx, mut sy) = (w / view[2], h / view[3]);
    let (mut tx, mut ty) = (0.0, 0.0);
    if align != "none" {
        let s = if slice { sx.max(sy) } else { sx.min(sy) };
        (sx, sy) = (s, s);
        let (free_x, free_y) = (w - view[2] * s, h - view[3] * s);
        tx = if align.contains("xMid") { free_x / 2.0 } else if align.contains("xMax") { free_x } else { 0.0 };
        ty = if align.contains("YMid") { free_y / 2.0 } else if align.contains("YMax") { free_y } else { 0.0 };
    }
    Transform::translate(tx, ty).then(Transform::scale(sx, sy)).then(Transform::translate(-view[0], -view[1]))
}

/// Resolve a parsed URL fragment against `svg` in `doc`.
/// Returns `(override_view_box, override_par, extra_transform, override_natural_size)`.
fn resolve_fragment_view(
    doc: &Document,
    svg: NodeId,
    fragment: Option<&SvgFragment>,
) -> Option<(Option<[f32; 4]>, Option<String>, Option<Transform>, Option<(f32, f32)>)> {
    let fragment = fragment?;
    match fragment {
        SvgFragment::Spatial(sf) => {
            let (iw, ih, _) = intrinsic_size(doc, svg);
            let vb = view_box(doc, svg);
            // Reference dimensions for clamping & percent conversion:
            // explicit width/height, else viewBox dimensions (Media Fragments 1.0 + SVG 2 §16.3.2).
            let (ref_w, ref_h) = match (iw, ih, vb) {
                (Some(w), Some(h), _) => (w, h),
                (Some(w), None, Some(v)) => (w, w * v[3] / v[2]),
                (None, Some(h), Some(v)) => (h * v[2] / v[3], h),
                (None, None, Some(v)) => (v[2], v[3]),
                _ => return None,
            };
            if !(ref_w > 0.0 && ref_h > 0.0) {
                return None;
            }
            let (fx, fy, mut fw, mut fh) = match sf.unit {
                SpatialUnit::Pixel => (sf.x as f32, sf.y as f32, sf.w as f32, sf.h as f32),
                SpatialUnit::Percent => (
                    sf.x as f32 / 100.0 * ref_w,
                    sf.y as f32 / 100.0 * ref_h,
                    sf.w as f32 / 100.0 * ref_w,
                    sf.h as f32 / 100.0 * ref_h,
                ),
            };
            // Out-of-bounds origin selects nothing -> ignore fragment (Media Fragments 1.0 §5.2.2).
            if fx >= ref_w || fy >= ref_h {
                return None;
            }
            // Clamp region extending past image bounds.
            fw = fw.min(ref_w - fx);
            fh = fh.min(ref_h - fy);
            if !(fw > 0.0 && fh > 0.0) {
                return None;
            }
            // Map viewport-space [fx, fy, fw, fh] into user-space viewBox if the SVG has one.
            let out_vb = if let Some(v) = vb {
                let sx = v[2] / ref_w;
                let sy = v[3] / ref_h;
                [v[0] + fx * sx, v[1] + fy * sy, fw * sx, fh * sy]
            } else {
                [fx, fy, fw, fh]
            };
            // A space segment overrides only the viewBox (root's preserveAspectRatio still applies).
            Some((Some(out_vb), None, None, Some((fw, fh))))
        }
        SvgFragment::View(vs) => Some((vs.view_box, vs.preserve_aspect_ratio.clone(), vs.transform, None)),
        SvgFragment::TargetId(id) => {
            // Look up `<view id="...">` in the document (SVG 2 §16.3.2).
            let view_el = doc.descendants(svg).find(|&n| {
                doc.element(n).is_some_and(|e| e.namespace == Namespace::Svg && e.name == "view")
                    && attr(doc, n, "id") == Some(id.as_str())
            })?;
            let vb = view_box(doc, view_el);
            let par = attr(doc, view_el, "preserveAspectRatio").map(str::to_string);
            Some((vb, par, None, None))
        }
    }
}

thread_local! {
    static SVG_TIMES: std::cell::RefCell<HashMap<NodeId, f32>> = std::cell::RefCell::new(HashMap::new());
    static SVG_VIEWPORT: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((0.0, 0.0)) };
    static SVG_BASE_LAYER: std::cell::RefCell<Option<Vec<[f32; 4]>>> = const { std::cell::RefCell::new(None) };
}

struct ViewportGuard((f32, f32));

impl Drop for ViewportGuard {
    fn drop(&mut self) {
        SVG_VIEWPORT.with(|v| v.set(self.0));
    }
}

/// Set the SMIL document time (seconds) for an inline `<svg>` node so subsequent
/// rasterizations render the exact animation frame at `time`.
pub fn set_svg_time(svg: NodeId, time: f32) {
    SVG_TIMES.with(|m| {
        m.borrow_mut().insert(svg, time.max(0.0));
    });
}

/// Clear all recorded SMIL document times on the current thread.
pub fn clear_svg_times() {
    SVG_TIMES.with(|m| m.borrow_mut().clear());
}

fn svg_time(svg: NodeId) -> Option<f32> {
    SVG_TIMES.with(|m| m.borrow().get(&svg).copied())
}

/// Render the `<svg>` element `svg` of `doc` (inline in a page, or a file)
/// into a `width` x `height` image.
pub fn render<'a>(doc: &'a Document, svg: NodeId, width: u32, height: u32, options: &Options<'a>) -> Image {
    render_with_links(doc, svg, width, height, options).0
}

/// Render the `<svg>` element `svg` of `doc` with an optional SVG URL fragment
/// (`#xywh=...`, `#svgView(...)`, or `#viewId`) applied.
pub fn render_with_fragment<'a>(doc: &'a Document, svg: NodeId, width: u32, height: u32, options: &Options<'a>, fragment: Option<&str>) -> Image {
    let parsed = fragment.and_then(parse_fragment);
    render_inner_with_fragment(doc, svg, width, height, options, WORK_BUDGET, parsed.as_ref()).0
}

/// Render the `<svg>` element `svg` of `doc` with SMIL animations evaluated at
/// exact document time `time` seconds.
pub fn render_at<'a>(doc: &'a Document, svg: NodeId, width: u32, height: u32, options: &Options<'a>, time: f32) -> Image {
    let prev = SVG_TIMES.with(|m| m.borrow_mut().insert(svg, time.max(0.0)));
    let img = render_with_links(doc, svg, width, height, options).0;
    SVG_TIMES.with(|m| match prev {
        Some(t) => { m.borrow_mut().insert(svg, t); }
        None => { m.borrow_mut().remove(&svg); }
    });
    img
}

/// A hyperlink (`<a href>`, SVG 2, 5.4) in a rendered image: the area its
/// contents drew, in image pixels (x0 y0 x1 y1), for hit testing.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    /// The `<a>` element.
    pub node: NodeId,
    /// `href` (or `xlink:href`), as written.
    pub href: String,
    /// `target` (or `xlink:show="new"` as `_blank`).
    pub target: Option<String>,
    pub rect: [f32; 4],
}

/// Like `render`, also returning the links that drew something, innermost
/// last (so the last link containing a point is the one hit).
pub fn render_with_links<'a>(doc: &'a Document, svg: NodeId, width: u32, height: u32, options: &Options<'a>) -> (Image, Vec<Link>) {
    let (image, links, _) = render_inner(doc, svg, width, height, options, WORK_BUDGET);
    (image, links)
}

/// `render_with_links` with `budget` work at most; also the work left.
fn render_inner<'a>(doc: &'a Document, svg: NodeId, width: u32, height: u32, options: &Options<'a>, budget: u64) -> (Image, Vec<Link>, u64) {
    render_inner_with_fragment(doc, svg, width, height, options, budget, None)
}

fn render_inner_with_fragment<'a>(
    doc: &'a Document,
    svg: NodeId,
    width: u32,
    height: u32,
    options: &Options<'a>,
    budget: u64,
    fragment: Option<&SvgFragment>,
) -> (Image, Vec<Link>, u64) {
    render_inner_region(doc, svg, width.max(1) as f32, height.max(1) as f32, 0.0, 0.0, width, height, options, budget, fragment)
}

fn render_inner_region<'a>(
    doc: &'a Document,
    svg: NodeId,
    full_w: f32,
    full_h: f32,
    ox: f32,
    oy: f32,
    width: u32,
    height: u32,
    options: &Options<'a>,
    budget: u64,
    fragment: Option<&SvgFragment>,
) -> (Image, Vec<Link>, u64) {
    render_inner_region_ex(doc, svg, full_w, full_h, ox, oy, width, height, options, budget, fragment, false)
}

fn render_inner_region_ex<'a>(
    doc: &'a Document,
    svg: NodeId,
    full_w: f32,
    full_h: f32,
    ox: f32,
    oy: f32,
    width: u32,
    height: u32,
    options: &Options<'a>,
    budget: u64,
    fragment: Option<&SvgFragment>,
    force_par_none: bool,
) -> (Image, Vec<Link>, u64) {
    let (w, h) = (width.max(1) as usize, height.max(1) as usize);
    if w * h > MAX_PIXELS {
        return (Image { width: 1, height: 1, rgba: vec![0; 4] }, Vec::new(), budget);
    }
    let frag_view = resolve_fragment_view(doc, svg, fragment);
    let frag_vb = frag_view.as_ref().and_then(|v| v.0);
    let frag_par = frag_view.as_ref().and_then(|v| v.1.as_deref());
    let frag_tf = frag_view.as_ref().and_then(|v| v.2);
    // SVG 2 §7.7 / §5.1.2: a zero width or height on `viewBox` or root `<svg>`
    // disables rendering of the element.
    let zero_view_box = match frag_vb {
        Some(v) => v[2] == 0.0 || v[3] == 0.0,
        None => attr(doc, svg, "viewBox").is_some_and(|v| {
            let n = geom::numbers(v);
            n.len() == 4 && n[2] >= 0.0 && n[3] >= 0.0 && (n[2] == 0.0 || n[3] == 0.0)
        }),
    };
    let zero_dim = ["width", "height"].into_iter().any(|name| {
        attr(doc, svg, name)
            .filter(|v| !v.contains('%'))
            .and_then(|v| length(v, 0.0))
            .is_some_and(|v| v == 0.0)
    });
    if zero_view_box || zero_dim {
        return (Image { width: w as u32, height: h as u32, rgba: vec![0; w * h * 4] }, Vec::new(), budget);
    }
    let natural = if options.scale > 0.0 {
        (full_w / options.scale, full_h / options.scale)
    } else if let (Some(iw), Some(ih), _) = intrinsic_size(doc, svg) {
        (iw, ih)
    } else {
        (full_w, full_h)
    };
    let settled_vb = animate::settled_view_box(doc, svg);
    let view = frag_vb
        .or(settled_vb)
        .or_else(|| view_box(doc, svg))
        .unwrap_or([0.0, 0.0, natural.0.max(1e-3), natural.1.max(1e-3)]);
    let _vp_guard = ViewportGuard(SVG_VIEWPORT.with(|v| v.replace((view[2], view[3]))));
    let par = if force_par_none {
        Some("none")
    } else {
        frag_par.or_else(|| attr(doc, svg, "preserveAspectRatio"))
    };
    let mut ctm = Transform::translate(-ox, -oy).then(fit(view, full_w.max(1e-3), full_h.max(1e-3), par));
    if let Some(tf) = frag_tf {
        ctm = ctm.then(tf);
    }
    let mut r = Renderer::new(doc, svg, options, w, h);
    r.budget.set(budget);
    // An inline <svg> inherits fill, stroke, fonts and visibility from the
    // HTML around it (`button { fill: white }`); `color` is the page's own.
    let mut base = Style { color: options.color, ..Style::default() };
    let mut ancestors: Vec<NodeId> = std::iter::successors(doc.parent(svg), |&n| doc.parent(n)).filter(|&n| doc.element(n).is_some_and(|e| e.namespace == Namespace::Html)).collect();
    ancestors.reverse();
    for a in ancestors {
        let mut spec = r.specified(a);
        spec.retain(|p, _| INHERITED.contains(p));
        if !spec.is_empty() {
            base = r.compute(&spec, &base);
        }
    }
    base.color = options.color;
    r.viewports.push((view[2], view[3]));
    // The root's own presentation attributes apply to everything inside.
    let spec = r.specified(svg);
    let style = r.compute(&spec, &base);
    // An SVG document's root paints its CSS background over the canvas
    // (`<svg style="background: green">` drawn as an image).
    // (A file parsed as HTML puts it in implied <html> and <body>.)
    let standalone = std::iter::successors(doc.parent(svg), |&p| doc.parent(p)).all(|p| doc.element(p).is_none_or(|e| e.is_html("html") || e.is_html("body")));
    if standalone {
        let declared = attr(doc, svg, "style").map(slop_css::parse_declarations).unwrap_or_default();
        let color = declared.iter().rev().find_map(|d| match d.name.as_str() {
            "background-color" | "background" => values_color(&d.value),
            _ => None,
        });
        if let Some(c) = color.filter(|c| c.a > 0) {
            let a = c.a as f32 / 255.0;
            let px = [c.r as f32 / 255.0 * a, c.g as f32 / 255.0 * a, c.b as f32 / 255.0 * a, a];
            if let Some(layer) = r.layers.first_mut() {
                layer.fill(px);
            }
            if let Some(d) = r.dirty.first_mut() {
                *d = [0, 0, w, h];
            }
        }
    }
    // The root's own `transform` is the CSS box's: the page applies it.
    r.children(svg, &style, ctm, 0);
    let links = r
        .anchors
        .iter()
        .filter(|(_, rect)| rect[0] < rect[2] && rect[1] < rect[3])
        .filter_map(|&(node, rect)| {
            let href = attr(doc, node, "href").or(attr(doc, node, "xlink:href"))?.trim().to_string();
            let target = attr(doc, node, "target").map(str::to_string).or_else(|| (attr(doc, node, "xlink:show") == Some("new")).then(|| "_blank".to_string()));
            Some(Link { node, href, target, rect: rect.map(|v| v as f32) })
        })
        .collect();
    let left = r.budget.get();
    (r.finish(), links, left)
}

// ----- Styles --------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Fallback {
    None,
    Transparent,
    CurrentColor,
    Color(Color),
}

#[derive(Clone, Debug, PartialEq)]
enum Paint {
    None,
    Color(Color),
    CurrentColor,
    ContextFill,
    ContextStroke,
    /// A paint server by id, with an optional fallback.
    Url(std::rc::Rc<str>, Fallback),
}

/// Compact map of specified SVG presentation/CSS properties for one element.
/// Avoids SipHash `HashMap` allocation and `String` clones for borrowed
/// presentation attributes (the common case for shapes).
#[derive(Default)]
pub(crate) struct Spec<'a> {
    entries: Vec<(&'static str, std::borrow::Cow<'a, str>)>,
}

impl<'a> Spec<'a> {
    #[inline]
    fn with_capacity(cap: usize) -> Self {
        Spec { entries: Vec::with_capacity(cap) }
    }

    #[inline]
    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.entries.iter().find(|&&(k, _)| k == key).map(|(_, v)| v.as_ref())
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn retain(&mut self, mut f: impl FnMut(&&'static str, &mut std::borrow::Cow<'a, str>) -> bool) {
        self.entries.retain_mut(|(k, v)| f(&*k, v));
    }

    #[inline]
    fn contains_key(&self, key: &str) -> bool {
        self.entries.iter().any(|&(k, _)| k == key)
    }

    #[inline]
    pub(crate) fn has_animation(&self) -> bool {
        self.entries.iter().any(|&(k, _)| k.starts_with("animation"))
    }

    #[inline]
    fn insert_if_absent(&mut self, key: &'static str, val: std::borrow::Cow<'a, str>) {
        if !self.contains_key(key) {
            self.entries.push((key, val));
        }
    }

    #[inline]
    fn insert(&mut self, key: &'static str, val: std::borrow::Cow<'a, str>) {
        if let Some((_, slot)) = self.entries.iter_mut().find(|(k, _)| *k == key) {
            *slot = val;
        } else {
            self.entries.push((key, val));
        }
    }

    #[inline]
    fn values_mut(&mut self) -> impl Iterator<Item = &mut std::borrow::Cow<'a, str>> {
        self.entries.iter_mut().map(|(_, v)| v)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PaintOpacity {
    Value(f32),
    ContextFill,
    ContextStroke,
}

#[derive(Clone, Debug)]
struct PaintContext {
    fill: Paint,
    fill_opacity: f32,
    fill_ctm: Transform,
    fill_bbox: [f32; 4],
    stroke: Paint,
    stroke_opacity: f32,
    stroke_ctm: Transform,
    stroke_bbox: [f32; 4],
}

#[derive(Clone, Debug)]
struct Style {
    fill: Paint,
    fill_opacity: PaintOpacity,
    fill_rule: FillRule,
    clip_rule: FillRule,
    stroke: Paint,
    stroke_opacity: PaintOpacity,
    stroke_width: f32,
    join: Join,
    cap: Cap,
    miter_limit: f32,
    /// Dash lengths in user units (empty: solid).
    dashes: Vec<f32>,
    dash_offset: f32,
    color: Color,
    visible: bool,
    /// Marker ids for the start, middle and end vertices.
    markers: [Option<String>; 3],
    font: text::FontStyle,
    /// The order of fill (0), stroke (1) and markers (2).
    paint_order: [u8; 3],
    /// `vector-effect: non-scaling-stroke` (not inherited).
    non_scaling_stroke: bool,
    /// `color-interpolation: linearRGB` (inherited).
    color_interpolation_linear: bool,
}

impl Default for Style {
    fn default() -> Self {
        Style {
            fill: Paint::Color(Color::BLACK),
            fill_opacity: PaintOpacity::Value(1.0),
            fill_rule: FillRule::NonZero,
            clip_rule: FillRule::NonZero,
            stroke: Paint::None,
            stroke_opacity: PaintOpacity::Value(1.0),
            stroke_width: 1.0,
            join: Join::Miter,
            cap: Cap::Butt,
            miter_limit: 4.0,
            dashes: Vec::new(),
            dash_offset: 0.0,
            color: Color::BLACK,
            visible: true,
            markers: [None, None, None],
            font: text::FontStyle::default(),
            paint_order: [0, 1, 2],
            non_scaling_stroke: false,
            color_interpolation_linear: false,
        }
    }
}

/// The inherited properties among [`PROPERTIES`]: what an inline SVG takes
/// from the HTML elements around it.
const INHERITED: &[&str] = &[
    "fill", "fill-opacity", "fill-rule", "stroke", "stroke-width", "stroke-opacity", "stroke-linejoin", "stroke-linecap", "stroke-miterlimit",
    "stroke-dasharray", "stroke-dashoffset", "clip-rule", "marker", "marker-start", "marker-mid", "marker-end", "font", "font-size", "font-family",
    "font-weight", "text-anchor", "dominant-baseline", "letter-spacing", "word-spacing", "paint-order", "visibility", "color", "color-interpolation", "color-interpolation-filters",
    "white-space", "direction", "unicode-bidi", "writing-mode", "text-orientation", "text-transform",
];

const PROPERTIES: &[&str] = &[
    "fill", "fill-opacity", "fill-rule", "stroke", "stroke-width", "stroke-opacity", "stroke-linejoin", "stroke-linecap",
    "stroke-miterlimit", "stroke-dasharray", "stroke-dashoffset", "opacity", "clip-path", "clip-rule", "mask", "mask-type", "marker", "marker-start", "marker-mid", "marker-end", "font", "font-size", "font-family", "font-weight", "text-anchor",
    "dominant-baseline", "alignment-baseline", "baseline-shift", "letter-spacing", "word-spacing", "text-decoration", "text-decoration-line",
    "white-space", "direction", "unicode-bidi", "writing-mode", "text-orientation", "text-transform",
    "paint-order", "vector-effect", "display", "visibility", "color", "stop-color", "stop-opacity", "transform", "transform-origin", "transform-box", "translate", "rotate", "scale", "overflow", "filter", "flood-color", "flood-opacity", "lighting-color", "color-interpolation", "color-interpolation-filters",
    "animation", "animation-name", "animation-fill-mode", "animation-iteration-count", "animation-direction",
    "x", "y", "width", "height", "cx", "cy", "r", "rx", "ry", "d", "path-length",
];

fn property_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "fill" => "fill",
        "fill-opacity" => "fill-opacity",
        "fill-rule" => "fill-rule",
        "stroke" => "stroke",
        "stroke-width" => "stroke-width",
        "stroke-opacity" => "stroke-opacity",
        "stroke-linejoin" => "stroke-linejoin",
        "stroke-linecap" => "stroke-linecap",
        "stroke-miterlimit" => "stroke-miterlimit",
        "stroke-dasharray" => "stroke-dasharray",
        "stroke-dashoffset" => "stroke-dashoffset",
        "opacity" => "opacity",
        "clip-path" => "clip-path",
        "clip-rule" => "clip-rule",
        "mask" => "mask",
        "mask-type" => "mask-type",
        "marker" => "marker",
        "marker-start" => "marker-start",
        "marker-mid" => "marker-mid",
        "marker-end" => "marker-end",
        "font" => "font",
        "font-size" => "font-size",
        "font-family" => "font-family",
        "font-weight" => "font-weight",
        "text-anchor" => "text-anchor",
        "dominant-baseline" => "dominant-baseline",
        "alignment-baseline" => "alignment-baseline",
        "baseline-shift" => "baseline-shift",
        "letter-spacing" => "letter-spacing",
        "word-spacing" => "word-spacing",
        "text-decoration" => "text-decoration",
        "text-decoration-line" => "text-decoration-line",
        "white-space" => "white-space",
        "direction" => "direction",
        "unicode-bidi" => "unicode-bidi",
        "writing-mode" => "writing-mode",
        "text-orientation" => "text-orientation",
        "text-transform" => "text-transform",
        "paint-order" => "paint-order",
        "vector-effect" => "vector-effect",
        "display" => "display",
        "visibility" => "visibility",
        "color" => "color",
        "stop-color" => "stop-color",
        "stop-opacity" => "stop-opacity",
        "transform" => "transform",
        "transform-origin" => "transform-origin",
        "transform-box" => "transform-box",
        "translate" => "translate",
        "rotate" => "rotate",
        "scale" => "scale",
        "overflow" => "overflow",
        "filter" => "filter",
        "flood-color" => "flood-color",
        "flood-opacity" => "flood-opacity",
        "lighting-color" => "lighting-color",
        "color-interpolation" => "color-interpolation",
        "color-interpolation-filters" => "color-interpolation-filters",
        "animation" => "animation",
        "animation-name" => "animation-name",
        "animation-fill-mode" => "animation-fill-mode",
        "animation-iteration-count" => "animation-iteration-count",
        "animation-direction" => "animation-direction",
        "x" => "x",
        "y" => "y",
        "width" => "width",
        "height" => "height",
        "cx" => "cx",
        "cy" => "cy",
        "r" => "r",
        "rx" => "rx",
        "ry" => "ry",
        "d" => "d",
        "path-length" => "path-length",
        _ => return None,
    })
}

fn value_text(v: &[CV]) -> String {
    let mut s = String::new();
    for c in v {
        match c {
            CV::Token(Token::Ident(i)) => s.push_str(i),
            CV::Token(Token::Number(n, _)) => s.push_str(&n.to_string()),
            CV::Token(Token::Dimension(n, u)) => s.push_str(&format!("{n}{u}")),
            CV::Token(Token::Percentage(p)) => s.push_str(&format!("{p}%")),
            CV::Token(Token::Hash(h, _)) => s.push_str(&format!("#{h}")),
            CV::Token(Token::Str(t)) => s.push_str(t),
            CV::Token(Token::Url(u)) => s.push_str(&format!("url({u})")),
            CV::Token(Token::Whitespace) => s.push(' '),
            CV::Token(Token::Comma) => s.push(','),
            CV::Token(Token::Delim(d)) => s.push(*d),
            CV::Function { name, values } => s.push_str(&format!("{name}({})", value_text(values))),
            CV::Block { values, .. } => s.push_str(&value_text(values)),
            _ => {}
        }
    }
    s
}

/// The colour in a `background` or `background-color` value, if one.
fn values_color(value: &[CV]) -> Option<Color> {
    slop_style::values::non_ws(value).into_iter().find_map(|v| match parse_color(std::slice::from_ref(v))? {
        ColorValue::Color(c) => Some(c),
        ColorValue::CurrentColor => None,
    })
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn color_of(v: &str, current: Color) -> Option<Color> {
    let t = v.trim();
    if let Some(hex) = t.strip_prefix('#') {
        let b = hex.as_bytes();
        let pair = |i: usize| Some((hex_digit(b[i])? << 4) | hex_digit(b[i + 1])?);
        let dup = |i: usize| {
            let d = hex_digit(b[i])?;
            Some((d << 4) | d)
        };
        match b.len() {
            3 => return Some(Color::rgb(dup(0)?, dup(1)?, dup(2)?)),
            4 => return Some(Color { r: dup(0)?, g: dup(1)?, b: dup(2)?, a: dup(3)? }),
            6 => return Some(Color::rgb(pair(0)?, pair(2)?, pair(4)?)),
            8 => return Some(Color { r: pair(0)?, g: pair(2)?, b: pair(4)?, a: pair(6)? }),
            _ => {}
        }
    }
    if let Some(rest) = t.strip_prefix("hsl(").or_else(|| t.strip_prefix("HSL(")).and_then(|s| s.strip_suffix(')')) {
        let mut parts = rest.split(',');
        if let (Some(hs), Some(ss), Some(ls), None) = (parts.next(), parts.next(), parts.next(), parts.next()) {
            let ss = ss.trim().strip_suffix('%');
            let ls = ls.trim().strip_suffix('%');
            if let (Some(h), Some(s), Some(l)) = (hs.trim().parse::<f32>().ok(), ss.and_then(|v| v.trim().parse::<f32>().ok()), ls.and_then(|v| v.trim().parse::<f32>().ok())) {
                if h.is_finite() && s.is_finite() && l.is_finite() {
                    let h = h.rem_euclid(360.0);
                    let s = (s / 100.0).clamp(0.0, 1.0);
                    let l = (l / 100.0).clamp(0.0, 1.0);
                    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
                    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
                    let m = l - c * 0.5;
                    let (r, g, b) = match (h / 60.0) as u32 {
                        0 => (c, x, 0.0),
                        1 => (x, c, 0.0),
                        2 => (0.0, c, x),
                        3 => (0.0, x, c),
                        4 => (x, 0.0, c),
                        _ => (c, 0.0, x),
                    };
                    let u = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
                    return Some(Color::rgb(u(r), u(g), u(b)));
                }
            }
        }
    }
    if let Some(rest) = t.strip_prefix("hsla(").or_else(|| t.strip_prefix("HSLA(")).and_then(|s| s.strip_suffix(')')) {
        let mut parts = rest.split(',');
        if let (Some(hs), Some(ss), Some(ls), Some(as_), None) = (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) {
            let ss = ss.trim().strip_suffix('%');
            let ls = ls.trim().strip_suffix('%');
            let parse_a = |s: &str| -> Option<u8> {
                let s = s.trim();
                let a = if let Some(p) = s.strip_suffix('%') {
                    p.trim().parse::<f32>().ok()? / 100.0
                } else {
                    s.parse::<f32>().ok()?
                };
                a.is_finite().then(|| (a.clamp(0.0, 1.0) * 255.0).round() as u8)
            };
            if let (Some(h), Some(s), Some(l), Some(a)) = (
                hs.trim().parse::<f32>().ok(),
                ss.and_then(|v| v.trim().parse::<f32>().ok()),
                ls.and_then(|v| v.trim().parse::<f32>().ok()),
                parse_a(as_),
            ) {
                if h.is_finite() && s.is_finite() && l.is_finite() {
                    let h = h.rem_euclid(360.0);
                    let s = (s / 100.0).clamp(0.0, 1.0);
                    let l = (l / 100.0).clamp(0.0, 1.0);
                    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
                    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
                    let m = l - c * 0.5;
                    let (r, g, b) = match (h / 60.0) as u32 {
                        0 => (c, x, 0.0),
                        1 => (x, c, 0.0),
                        2 => (0.0, c, x),
                        3 => (0.0, x, c),
                        4 => (x, 0.0, c),
                        _ => (c, 0.0, x),
                    };
                    let u = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
                    return Some(Color { r: u(r), g: u(g), b: u(b), a });
                }
            }
        }
    }
    if let Some(rest) = t.strip_prefix("rgb(").or_else(|| t.strip_prefix("RGB(")).and_then(|s| s.strip_suffix(')')) {
        let mut parts = rest.split(',');
        if let (Some(rs), Some(gs), Some(bs), None) = (parts.next(), parts.next(), parts.next(), parts.next()) {
            let parse_chan = |s: &str| -> Option<u8> {
                let s = s.trim();
                if let Some(p) = s.strip_suffix('%') {
                    let v = p.trim().parse::<f32>().ok()?;
                    v.is_finite().then(|| (v * 2.55).round().clamp(0.0, 255.0) as u8)
                } else {
                    let v = s.parse::<f32>().ok()?;
                    v.is_finite().then(|| v.round().clamp(0.0, 255.0) as u8)
                }
            };
            if let (Some(r), Some(g), Some(b)) = (parse_chan(rs), parse_chan(gs), parse_chan(bs)) {
                return Some(Color::rgb(r, g, b));
            }
        }
    }
    if let Some(rest) = t.strip_prefix("rgba(").or_else(|| t.strip_prefix("RGBA(")).and_then(|s| s.strip_suffix(')')) {
        let mut parts = rest.split(',');
        if let (Some(rs), Some(gs), Some(bs), Some(as_), None) = (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) {
            let parse_chan = |s: &str| -> Option<u8> {
                let s = s.trim();
                if let Some(p) = s.strip_suffix('%') {
                    let v = p.trim().parse::<f32>().ok()?;
                    v.is_finite().then(|| (v * 2.55).round().clamp(0.0, 255.0) as u8)
                } else {
                    let v = s.parse::<f32>().ok()?;
                    v.is_finite().then(|| v.round().clamp(0.0, 255.0) as u8)
                }
            };
            let parse_a = |s: &str| -> Option<u8> {
                let s = s.trim();
                let a = if let Some(p) = s.strip_suffix('%') {
                    p.trim().parse::<f32>().ok()? / 100.0
                } else {
                    s.parse::<f32>().ok()?
                };
                a.is_finite().then(|| (a.clamp(0.0, 1.0) * 255.0).round() as u8)
            };
            if let (Some(r), Some(g), Some(b), Some(a)) = (parse_chan(rs), parse_chan(gs), parse_chan(bs), parse_a(as_)) {
                return Some(Color { r, g, b, a });
            }
        }
    }
    if t.eq_ignore_ascii_case("black") {
        return Some(Color::BLACK);
    }
    if t.eq_ignore_ascii_case("white") {
        return Some(Color::rgb(255, 255, 255));
    }
    if t.eq_ignore_ascii_case("transparent") {
        return Some(Color { r: 0, g: 0, b: 0, a: 0 });
    }
    if t.eq_ignore_ascii_case("currentcolor") {
        return Some(current);
    }
    let decl = slop_css::parse_declarations(&format!("x: {v}")).pop()?;
    match parse_color(&decl.value)? {
        ColorValue::Color(c) => Some(c),
        ColorValue::CurrentColor => Some(current),
    }
}

fn paint(v: &str) -> Option<Paint> {
    let v = v.trim();
    if v.eq_ignore_ascii_case("none") || v.eq_ignore_ascii_case("transparent") {
        return Some(Paint::None);
    }
    if v.eq_ignore_ascii_case("currentcolor") {
        return Some(Paint::CurrentColor);
    }
    if v.eq_ignore_ascii_case("context-fill") {
        return Some(Paint::ContextFill);
    }
    if v.eq_ignore_ascii_case("context-stroke") {
        return Some(Paint::ContextStroke);
    }
    if v.len() >= 4 && v.as_bytes()[..4].eq_ignore_ascii_case(b"url(") {
        let close = v.find(')')?;
        let id = v[4..close].trim().trim_matches(|c| c == '"' || c == '\'');
        let id = decode_fragment(id.rsplit('#').next().unwrap_or(id));
        let rest = v[close + 1..].trim();
        let fallback = if rest.is_empty() {
            Fallback::None
        } else if rest.eq_ignore_ascii_case("none") || rest.eq_ignore_ascii_case("transparent") {
            Fallback::Transparent
        } else if rest.eq_ignore_ascii_case("currentcolor") {
            Fallback::CurrentColor
        } else {
            color_of(rest, Color::BLACK).map(Fallback::Color)?
        };
        return Some(Paint::Url(std::rc::Rc::from(id), fallback));
    }
    color_of(v, Color::BLACK).map(Paint::Color)
}

fn paint_opacity(v: &str) -> Option<PaintOpacity> {
    let v = v.trim();
    if v.eq_ignore_ascii_case("context-fill-opacity") {
        return Some(PaintOpacity::ContextFill);
    }
    if v.eq_ignore_ascii_case("context-stroke-opacity") {
        return Some(PaintOpacity::ContextStroke);
    }
    opacity(v).map(PaintOpacity::Value)
}

fn geom_length_in(spec: &Spec<'_>, name: &str, reference: f32, font_size: f32) -> Option<f32> {
    let v = spec.get(name)?.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("auto") {
        return None;
    }
    length_with_font(v, reference, font_size)
}

fn non_neg_length_in(spec: &Spec<'_>, name: &str, reference: f32, font_size: f32) -> Option<f32> {
    geom_length_in(spec, name, reference, font_size).filter(|&v| v >= 0.0 && v.is_finite())
}

fn geom_length(spec: &Spec<'_>, name: &str, reference: f32) -> Option<f32> {
    geom_length_in(spec, name, reference, 16.0)
}

fn non_neg_length(spec: &Spec<'_>, name: &str, reference: f32) -> Option<f32> {
    non_neg_length_in(spec, name, reference, 16.0)
}

fn path_data(v: &str) -> Option<&str> {
    let v = v.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("none") {
        return None;
    }
    if v.as_bytes().get(..5).is_some_and(|p| p.eq_ignore_ascii_case(b"path(")) {
        let inner = v[5..].strip_suffix(')')?.trim();
        let inner = inner.trim_matches(|c| c == '"' || c == '\'');
        return (!inner.is_empty()).then_some(inner);
    }
    Some(v)
}

/// Decode a `data:` URL: its media type and bytes (base64 or percent-encoded).
fn data_url(url: &str) -> Option<(String, Vec<u8>)> {
    let url = url.trim();
    if !url.get(..5)?.eq_ignore_ascii_case("data:") {
        return None;
    }
    let (header, payload) = url[5..].split_once(',')?;
    let base64 = header.to_ascii_lowercase().ends_with(";base64");
    let mime = header.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let bytes = percent_decode(payload);
    let data = if base64 { base64_decode(&bytes)? } else { bytes };
    Some((mime, data))
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// Forgiving base64 (whitespace skipped, padding optional).
fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in input {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            c if c.is_ascii_whitespace() => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The id in `url(#id)` (quoted or not, with or without a file part).
fn url_id(v: &str) -> Option<String> {
    let v = v.trim();
    if !v.get(..4)?.eq_ignore_ascii_case("url(") {
        return None;
    }
    let close = v.find(')')?;
    let inner = v[4..close].trim().trim_matches(|c| c == '"' || c == '\'');
    let id = inner.rsplit_once('#')?.1;
    (!id.is_empty()).then(|| decode_fragment(id))
}

/// The languages the user prefers, for `systemLanguage`.
const USER_LANGUAGES: &[&str] = &["en-US", "en"];

/// Conditional processing attributes (SVG 2, 5.8): `systemLanguage` holds
/// when a user language equals one of the listed tags or is a prefix of
/// one followed by `-`; `requiredExtensions` names extensions we do not
/// implement (and an empty list is false); `requiredFeatures` is obsolete
/// and, as in browsers, true, except for the `#Extensibility` feature
/// (`<foreignObject>`), which we cannot render: tools such as draw.io put
/// HTML labels behind it with an SVG `<text>` fallback next to it.
fn conditions_hold(doc: &Document, node: NodeId) -> bool {
    let Some(e) = doc.element(node) else { return true };
    if let Some(langs) = e.attr("systemLanguage") {
        let ok = langs.split(',').map(str::trim).filter(|l| !l.is_empty()).any(|tag| {
            USER_LANGUAGES.iter().any(|user| {
                tag.eq_ignore_ascii_case(user) || (tag.len() > user.len() && tag.is_char_boundary(user.len()) && tag[..user.len()].eq_ignore_ascii_case(user) && tag.as_bytes()[user.len()] == b'-')
            })
        });
        if !ok {
            return false;
        }
    }
    if e.attr("requiredFeatures").is_some_and(|f| f.contains("#Extensibility")) {
        return false;
    }
    e.attr("requiredExtensions").is_none()
}

/// The child a `<switch>` renders: the first element whose conditions hold.
/// Descriptive elements, SMIL animations and `<foreignObject>` (which we
/// cannot render, so its fallback is used) are skipped.
fn switch_choice(doc: &Document, node: NodeId) -> Option<NodeId> {
    doc.children(node).iter().copied().find(|&c| {
        doc.element(c).is_some_and(|e| {
            !matches!(e.name.as_str(), "animate" | "animateMotion" | "animateTransform" | "set" | "desc" | "title" | "metadata" | "script" | "style" | "foreignObject") && conditions_hold(doc, c)
        })
    })
}

fn opacity(v: &str) -> Option<f32> {
    let n = number(v)?;
    Some(if v.trim_end().ends_with('%') { n / 100.0 } else { n }.clamp(0.0, 1.0))
}

// ----- Rendering -----------------------------------------------------------------------------

enum PolyList<'p> {
    Polylines(&'p [Polyline]),
    Flat(&'p [Point], &'p [usize]),
}

#[derive(Clone)]
struct Gradient {
    linear: bool,
    /// x1 y1 x2 y2, or cx cy r fx fy fr.
    coords: [f32; 6],
    bbox_units: bool,
    transform: Transform,
    /// Offset and premultiplied colour (in linearRGB if `linear_rgb`, else sRGB).
    stops: Vec<(f32, [f32; 4])>,
    spread: Spread,
    linear_rgb: bool,
}

/// A rendered pattern tile, repeated over the plane.
struct Tile {
    pixels: Vec<[f32; 4]>,
    width: usize,
    height: usize,
    /// Device pixels to tile pixels (before wrapping).
    to_tile: Transform,
}

impl Tile {
    /// Bilinear sample at a device point, wrapping around the tile.
    fn sample(&self, p: Point) -> [f32; 4] {
        let q = self.to_tile.apply(p);
        let (w, h) = (self.width as f32, self.height as f32);
        let (u, v) = ((q.x - 0.5).rem_euclid(w), (q.y - 0.5).rem_euclid(h));
        let (x0, y0) = (u.floor() as usize % self.width, v.floor() as usize % self.height);
        let (x1, y1) = ((x0 + 1) % self.width, (y0 + 1) % self.height);
        let (fx, fy) = (u - u.floor(), v - v.floor());
        let at = |x: usize, y: usize| self.pixels[y * self.width + x];
        let (a, b, c, d) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
        [0, 1, 2, 3].map(|k| (a[k] * (1.0 - fx) + b[k] * fx) * (1.0 - fy) + (c[k] * (1.0 - fx) + d[k] * fx) * fy)
    }
}

/// `spreadMethod`: what lies beyond the ends of a gradient.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Spread {
    Pad,
    Reflect,
    Repeat,
}

struct Renderer<'a> {
    doc: &'a Document,
    vars: Option<&'a dyn Fn(NodeId, &str) -> Option<Vec<CV>>>,
    /// The page's rules (none for an SVG file), then the image's own
    /// `<style>` sheets', which win at equal specificity. While drawing
    /// from another file (`foreign`), `page` is none and `own` is that
    /// file's.
    page: Option<&'a PageRules>,
    own: PageRules,
    external: Option<&'a dyn Fn(&str) -> Option<&'a Svg>>,
    /// Drawing a `<use>` copy from another document: its nodes are not the
    /// page's, so the page's custom properties are not looked up on them.
    foreign: bool,
    /// The per-document state (ids, rules, caches) of the other files drawn
    /// from, kept while not in use so each is prepared once per render.
    others: HashMap<*const Svg, Renderer<'a>>,
    ids: std::cell::RefCell<HashMap<&'a str, NodeId>>,
    ids_populated: std::cell::Cell<bool>,
    /// Premultiplied RGBA layers; the first is the output.
    layers: Vec<Vec<[f32; 4]>>,
    /// For each layer, the pixels drawn so far (x0 y0 x1 y1): compositing a
    /// layer only visits these.
    dirty: Vec<[usize; 4]>,
    /// `<a>` elements met so far and the pixels their contents drew.
    anchors: Vec<(NodeId, [usize; 4])>,
    /// Indices into `anchors` of the ones being drawn.
    open_anchors: Vec<usize>,
    /// Drawing something that is not itself shown (mask contents, pattern tiles).
    offscreen: usize,
    /// Finished layers, cleared, to reuse (allocating and zeroing a whole
    /// canvas per group would dominate small drawings).
    spare: Vec<Vec<[f32; 4]>>,
    width: usize,
    height: usize,
    /// Sizes of the enclosing viewports, for percentage lengths.
    viewports: Vec<(f32, f32)>,
    /// Drawing the contents of a `<clipPath>`: shapes are solid, unstroked.
    clip_mode: bool,
    /// Clip paths, masks, patterns and `<use>` targets being drawn (to
    /// break reference cycles).
    active: Vec<NodeId>,
    /// The `<use>` elements whose copies are being drawn: a copy inherits
    /// from its `<use>`, not from where the original sits (SVG 2, 5.6.2),
    /// so custom properties for `var()` come from there.
    hosts: Vec<NodeId>,
    /// Context paint stack for `context-fill` / `context-stroke` in `<marker>` and `<use>`.
    paint_contexts: Vec<PaintContext>,
    /// Remaining work (see `WORK_BUDGET`).
    budget: std::cell::Cell<u64>,
    /// `@keyframes` rules, for animations' end states.
    keyframes: std::borrow::Cow<'a, animate::Keyframes>,
    /// Values SMIL animations leave on elements (presentation properties).
    smil: HashMap<NodeId, Vec<(&'static str, String)>>,
    /// Animated non-CSS attributes (points, x1/y1/x2/y2, viewBox, etc.) when time-sampled.
    smil_attrs: HashMap<NodeId, HashMap<String, String>>,
    /// `<image>` contents decoded once per element (`None`: unusable).
    decoded: HashMap<NodeId, Option<std::rc::Rc<Decoded>>>,
    /// SVG images rendered at a pixel size, per element.
    rendered: HashMap<(NodeId, u32, u32), std::rc::Rc<Image>>,
    /// Parsed `d` / `points` per element, so a path drawn through many
    /// `<use>`s is parsed (and paid for) once.
    paths: std::cell::RefCell<HashMap<NodeId, std::rc::Rc<Vec<Seg>>>>,
    /// Resolved gradients cached per `(node, currentColor, viewport)` for
    /// gradients that don't depend on `<use>` host custom properties.
    gradients: std::cell::RefCell<HashMap<(NodeId, [u8; 4], u32, u32), GradientResult>>,
    /// Reusable rasterization mask for `fill()`, avoiding per-shape allocation
    /// and scanning only active row spans.
    mask: Mask,
    /// Reusable pixel buffer for `apply_filter`, avoiding repeated multi-MB
    /// allocations across filtered elements.
    pub(crate) spare_filter: std::cell::RefCell<Option<Vec<[f32; 4]>>>,
    /// Nesting depth of the element being drawn, carried into pattern tiles.
    depth: usize,
    /// Most layers alive at once, and most filter results kept at once.
    peak_layers: usize,
    peak_results: std::cell::Cell<usize>,
}

/// The contents of an `<image>`.
enum Decoded {
    Vector(Svg),
    Raster(std::rc::Rc<Image>),
}

impl<'a> Renderer<'a> {
    fn new(doc: &'a Document, svg: NodeId, options: &Options<'a>, width: usize, height: usize) -> Renderer<'a> {
        let mut own_sheets: Vec<Stylesheet> = Vec::new();
        let mut has_smil = false;
        for n in doc.descendants(svg) {
            let Some(e) = doc.element(n) else { continue };
            match e.name.as_str() {
                "style" => own_sheets.push(slop_css::parse_stylesheet(&doc.text_content(n))),
                "set" | "animate" | "animateColor" | "animateTransform" | "animateMotion" => has_smil = true,
                _ => {}
            }
        }
        let own = if own_sheets.is_empty() {
            PageRules::default()
        } else {
            PageRules::new(&own_sheets.iter().collect::<Vec<_>>())
        };
        let keyframes = match options.page {
            Some(page) if own.keyframes.is_empty() => std::borrow::Cow::Borrowed(&page.keyframes),
            Some(page) => std::borrow::Cow::Owned(page.keyframes.clone().into_iter().chain(own.keyframes.clone()).collect()),
            None => std::borrow::Cow::Owned(own.keyframes.clone()),
        };
        let (ids, ids_populated, smil, smil_attrs) = if has_smil {
            let mut ids: HashMap<&'a str, NodeId> = HashMap::new();
            for n in doc.descendants(Document::ROOT) {
                if let Some(id) = attr(doc, n, "id") {
                    ids.entry(id).or_insert(n);
                }
            }
            let (smil, smil_attrs) = animate::smil_values_at(doc, svg, &ids, svg_time(svg));
            (ids, true, smil, smil_attrs)
        } else {
            (HashMap::new(), false, HashMap::new(), HashMap::new())
        };
        let n_px = width * height;
        let base_layer = SVG_BASE_LAYER.with(|slot| {
            let mut buf = slot.borrow_mut().take().unwrap_or_default();
            if buf.len() < n_px {
                buf.resize(n_px, [0.0; 4]);
            } else {
                buf.truncate(n_px);
            }
            buf
        });
        Renderer {
            doc,
            vars: options.vars,
            page: options.page,
            own,
            external: options.external,
            foreign: false,
            others: HashMap::new(),
            ids: std::cell::RefCell::new(ids),
            ids_populated: std::cell::Cell::new(ids_populated),
            layers: vec![base_layer],
            dirty: vec![CLEAN],
            spare: Vec::new(),
            anchors: Vec::new(),
            open_anchors: Vec::new(),
            offscreen: 0,
            width,
            height,
            viewports: Vec::new(),
            clip_mode: false,
            active: Vec::new(),
            hosts: Vec::new(),
            paint_contexts: Vec::new(),
            budget: std::cell::Cell::new(WORK_BUDGET),
            keyframes,
            smil,
            smil_attrs,
            decoded: HashMap::new(),
            rendered: HashMap::new(),
            paths: Default::default(),
            gradients: Default::default(),
            mask: Mask::new(0, 0),
            spare_filter: Default::default(),
            depth: 0,
            peak_layers: 1,
            peak_results: Default::default(),
        }
    }

    /// Look up an element by `#id`, lazily indexing `doc` on first lookup.
    pub(crate) fn id_node(&self, id: &str) -> Option<NodeId> {
        if !self.ids_populated.get() {
            let mut ids = self.ids.borrow_mut();
            for n in self.doc.descendants(Document::ROOT) {
                if let Some(id_val) = attr(self.doc, n, "id") {
                    ids.entry(id_val).or_insert(n);
                }
            }
            self.ids_populated.set(true);
        }
        self.ids.borrow().get(id).copied()
    }

    fn finish(mut self) -> Image {
        let mut layer = self.layers.swap_remove(0);
        let dirty = self.dirty.first().copied().unwrap_or(CLEAN);
        let w = self.width;
        let h = self.height;
        let mut rgba = vec![0u8; w * h * 4];
        if dirty[0] < dirty[2] && dirty[1] < dirty[3] {
            let x0 = dirty[0].min(w);
            let x1 = dirty[2].min(w);
            let y0 = dirty[1].min(h);
            let y1 = dirty[3].min(h);
            for y in y0..y1 {
                let row = y * w;
                for x in x0..x1 {
                    let idx = row + x;
                    let [r, g, b, a] = layer[idx];
                    if a > 0.0 {
                        let inv_a = 255.0 / a;
                        let off = idx * 4;
                        rgba[off] = (r * inv_a + 0.5).clamp(0.0, 255.0) as u8;
                        rgba[off + 1] = (g * inv_a + 0.5).clamp(0.0, 255.0) as u8;
                        rgba[off + 2] = (b * inv_a + 0.5).clamp(0.0, 255.0) as u8;
                        rgba[off + 3] = (a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                        layer[idx] = [0.0; 4];
                    }
                }
            }
        }
        if layer.capacity() <= 2048 * 2048 {
            SVG_BASE_LAYER.with(|slot| {
                let mut guard = slot.borrow_mut();
                if guard.as_ref().is_none_or(|old| old.capacity() < layer.capacity()) {
                    *guard = Some(layer);
                }
            });
        }
        Image { width: w as u32, height: h as u32, rgba }
    }

    /// The values specified for an element: presentation attributes, then
    /// matching style rules, then the `style` attribute.
    fn specified(&self, node: NodeId) -> Spec<'a> {
        let Some(e) = self.doc.element(node) else { return Spec::default() };
        let mut out = Spec::with_capacity(e.attrs.len());
        for a in &e.attrs {
            // `marker` is a CSS shorthand only, never an SVG presentation attribute (SVG 2 §13.7).
            if a.name == "marker" {
                continue;
            }
            if let Some(p) = property_name(&a.name) {
                out.insert_if_absent(p, std::borrow::Cow::Borrowed(a.value.as_str()));
            }
        }
        let mut important: Vec<(&'static str, String)> = Vec::new();
        // Page rules first: a stable sort by specificity then puts the
        // image's own after them where equal.
        let has_rules = self.page.is_some_and(|p| !p.rules.is_empty()) || !self.own.rules.is_empty();
        if has_rules {
            let mut matched = Vec::new();
            if let Some(page) = self.page {
                page.matching(self.doc, node, &mut matched);
            }
            self.own.matching(self.doc, node, &mut matched);
            if !matched.is_empty() {
                if matched.len() > 1 {
                    matched.sort_by_key(|m| m.0);
                }
                for (_, decls) in matched {
                    for d in decls {
                        if let Some(p) = property_name(&d.name) {
                            if d.important {
                                important.push((p, value_text(&d.value)));
                            } else {
                                out.insert(p, std::borrow::Cow::Owned(value_text(&d.value)));
                            }
                        }
                    }
                }
            }
        }
        if let Some(style) = e.attr("style") {
            for d in slop_css::parse_declarations(style) {
                if let Some(p) = property_name(&d.name) {
                    out.insert(p, std::borrow::Cow::Owned(value_text(&d.value)));
                }
            }
        }
        // Finished animations override normal declarations (CSS Cascade 5, 6.2).
        if !self.keyframes.is_empty() && (out.contains_key("animation") || out.contains_key("animation-name")) {
            for (p, v) in animate::css_end_values(&out, &self.keyframes) {
                out.insert(p, std::borrow::Cow::Owned(v));
            }
        }
        if !self.smil.is_empty() {
            if let Some(values) = self.smil.get(&node) {
                for (p, v) in values {
                    out.insert(p, std::borrow::Cow::Owned(v.clone()));
                }
            }
        }
        for (p, v) in important {
            out.insert(p, std::borrow::Cow::Owned(v));
        }
        if let Some(vars) = self.vars {
            // In a `<use>` copy, the `<use>` first (it inherits the page's
            // values), then the original (its own declarations).
            let lookup = |n: NodeId, name: &str| self.hosts.last().and_then(|&h| vars(h, name)).or_else(|| if self.foreign { None } else { vars(n, name) });
            for v in out.values_mut() {
                if v.contains("var(") {
                    *v = std::borrow::Cow::Owned(substitute(v, node, &lookup, 0));
                }
            }
        }
        out
    }

    /// Spend `units` of work; false once the budget is gone.
    fn spend(&self, units: u64) -> bool {
        let left = self.budget.get();
        if left < units {
            self.budget.set(0);
            return false;
        }
        self.budget.set(left - units);
        true
    }

    /// Spend the work for `pixels` pixels.
    fn spend_pixels(&self, pixels: usize) -> bool {
        self.spend(pixels as u64 / PIXELS_PER_UNIT)
    }

    /// Flatten `segs`, paying for the points made; `None` once the budget
    /// is gone (a huge path stops early instead of filling memory).
    fn flatten(&self, segs: &[Seg], tolerance: f32) -> Option<Vec<Polyline>> {
        let limit = usize::try_from(self.budget.get().saturating_mul(POINTS_PER_UNIT)).unwrap_or(usize::MAX);
        let Some(lines) = geom::flatten_within(segs, tolerance, limit) else {
            self.budget.set(0);
            return None;
        };
        let points: usize = lines.iter().map(|l| l.points.len()).sum();
        self.spend(points as u64 / POINTS_PER_UNIT).then_some(lines)
    }

    /// Start a fresh transparent layer of the current size. False (and no
    /// layer) when too many are alive or a new one cannot be paid for.
    fn push_layer(&mut self) -> bool {
        let size = self.width * self.height;
        let live: usize = self.layers.iter().map(Vec::len).sum();
        if self.layers.len() >= MAX_LAYERS || live + size > MAX_LAYER_PIXELS {
            return false;
        }
        let layer = match self.spare.iter().position(|l| l.len() == size) {
            Some(i) => self.spare.swap_remove(i),
            None if self.spend_pixels(size) => vec![[0.0; 4]; size],
            None => return false,
        };
        self.layers.push(layer);
        self.dirty.push(CLEAN);
        self.peak_layers = self.peak_layers.max(self.layers.len());
        true
    }

    /// Clear the drawn part of a finished layer and keep it for reuse.
    fn recycle(&mut self, mut layer: Vec<[f32; 4]>, dirty: [usize; 4]) {
        if layer.len() != self.width * self.height || self.spare.len() >= 4 {
            return;
        }
        for y in dirty[1]..dirty[3].min(self.height) {
            layer[y * self.width + dirty[0]..y * self.width + dirty[2]].fill([0.0; 4]);
        }
        self.spare.push(layer);
    }

    fn pop_layer(&mut self) -> (Vec<[f32; 4]>, [usize; 4]) {
        let dirty = self.dirty.pop().unwrap_or(CLEAN);
        let layer = self.layers.pop().unwrap_or_default();
        (layer, dirty)
    }

    /// The whole pixels (x0 y0 x1 y1) of the canvas that `points` touch, if any.
    fn device_bounds<'p>(&self, points: impl IntoIterator<Item = &'p Point>) -> Option<[usize; 4]> {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for p in points {
            (x0, y0, x1, y1) = (x0.min(p.x), y0.min(p.y), x1.max(p.x), y1.max(p.y));
        }
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
            return None;
        }
        let left = (x0.floor().max(0.0) as usize).min(self.width);
        let top = (y0.floor().max(0.0) as usize).min(self.height);
        let right = (x1.ceil().max(0.0) as usize).min(self.width);
        let bottom = (y1.ceil().max(0.0) as usize).min(self.height);
        (right > left && bottom > top).then_some([left, top, right, bottom])
    }

    /// Note that pixels in `rect` (x0 y0 x1 y1) of the top layer changed.
    fn mark(&mut self, rect: [usize; 4]) {
        if rect[0] >= rect[2] || rect[1] >= rect[3] {
            return;
        }
        if let Some(d) = self.dirty.last_mut() {
            *d = [d[0].min(rect[0]), d[1].min(rect[1]), d[2].max(rect[2]), d[3].max(rect[3])];
        }
        if !self.clip_mode && self.offscreen == 0 {
            for &i in &self.open_anchors {
                let d = &mut self.anchors[i].1;
                *d = [d[0].min(rect[0]), d[1].min(rect[1]), d[2].max(rect[2]), d[3].max(rect[3])];
            }
        }
    }

    /// Is `ancestor` the node itself or one of its ancestors?
    fn is_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut n = Some(node);
        while let Some(c) = n {
            if c == ancestor {
                return true;
            }
            n = self.doc.parent(c);
        }
        false
    }

    fn reference(&self) -> f32 {
        let (w, h) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        ((w * w + h * h) / 2.0).sqrt()
    }

    fn compute(&self, spec: &Spec<'_>, parent: &Style) -> Style {
        let mut s = parent.clone();
        s.non_scaling_stroke = false;
        let mut has_font = false;
        let mut has_marker = false;
        for &(prop, ref raw) in &spec.entries {
            let v = raw.trim();
            if v.is_empty() || v.eq_ignore_ascii_case("inherit") {
                continue;
            }
            match prop {
                "color" => {
                    if let Some(c) = color_of(v, parent.color) {
                        s.color = c;
                    }
                }
                "fill" => {
                    if let Some(p) = paint(v) {
                        s.fill = p;
                    }
                }
                "stroke" => {
                    if let Some(p) = paint(v) {
                        s.stroke = p;
                    }
                }
                "fill-opacity" => {
                    if let Some(o) = paint_opacity(v) {
                        s.fill_opacity = o;
                    }
                }
                "stroke-opacity" => {
                    if let Some(o) = paint_opacity(v) {
                        s.stroke_opacity = o;
                    }
                }
                "stroke-width" => {
                    if let Some(w) = length(v, self.reference()) {
                        s.stroke_width = w.max(0.0);
                    }
                }
                "stroke-miterlimit" => {
                    if let Some(m) = number(v) {
                        s.miter_limit = m.max(1.0);
                    }
                }
                "stroke-dasharray" => {
                    let r = self.reference();
                    if v.eq_ignore_ascii_case("none") {
                        s.dashes.clear();
                    } else {
                        let parts: Vec<Option<f32>> = v.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|p| !p.is_empty()).map(|p| length(p, r)).collect();
                        // An invalid or negative entry makes the whole list invalid (solid).
                        s.dashes = if parts.iter().all(|p| p.is_some_and(|v| v >= 0.0)) { parts.into_iter().flatten().collect() } else { Vec::new() };
                    }
                }
                "stroke-dashoffset" => {
                    if let Some(o) = length(v, self.reference()) {
                        s.dash_offset = o;
                    }
                }
                "fill-rule" => match v {
                    "evenodd" => s.fill_rule = FillRule::EvenOdd,
                    "nonzero" => s.fill_rule = FillRule::NonZero,
                    _ => {}
                },
                "marker" | "marker-start" | "marker-mid" | "marker-end" => has_marker = true,
                "font" | "font-size" | "font-weight" | "font-family" | "text-anchor" | "dominant-baseline" | "alignment-baseline" | "baseline-shift" => has_font = true,
                "paint-order" => {
                    // The named parts first, then the rest in the usual order.
                    let mut order: Vec<u8> = v
                        .split_ascii_whitespace()
                        .filter_map(|w| match w {
                            "fill" => Some(0),
                            "stroke" => Some(1),
                            "markers" => Some(2),
                            _ => None,
                        })
                        .collect();
                    order.dedup();
                    for k in 0..3 {
                        if !order.contains(&k) {
                            order.push(k);
                        }
                    }
                    if order.len() == 3 {
                        s.paint_order = [order[0], order[1], order[2]];
                    }
                }
                "vector-effect" => s.non_scaling_stroke = v == "non-scaling-stroke",
                "clip-rule" => match v {
                    "evenodd" => s.clip_rule = FillRule::EvenOdd,
                    "nonzero" => s.clip_rule = FillRule::NonZero,
                    _ => {}
                },
                "stroke-linejoin" => match v {
                    "round" => s.join = Join::Round,
                    "bevel" => s.join = Join::Bevel,
                    "miter" | "miter-clip" | "arcs" => s.join = Join::Miter,
                    _ => {}
                },
                "stroke-linecap" => match v {
                    "round" => s.cap = Cap::Round,
                    "square" => s.cap = Cap::Square,
                    "butt" => s.cap = Cap::Butt,
                    _ => {}
                },
                "visibility" => match v {
                    "hidden" | "collapse" => s.visible = false,
                    "visible" => s.visible = true,
                    _ => {}
                },
                "color-interpolation" => {
                    if v.eq_ignore_ascii_case("linearrgb") {
                        s.color_interpolation_linear = true;
                    } else if v.eq_ignore_ascii_case("srgb") || v.eq_ignore_ascii_case("auto") {
                        s.color_interpolation_linear = false;
                    }
                }
                _ => {}
            }
        }
        if has_marker {
            let get = |p: &str| spec.get(p).map(str::trim).filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("inherit"));
            // `marker` sets all three; the longhands override it.
            if let Some(v) = get("marker") {
                s.markers = [0, 1, 2].map(|_| url_id(v));
            }
            for (i, name) in ["marker-start", "marker-mid", "marker-end"].into_iter().enumerate() {
                if let Some(v) = get(name) {
                    s.markers[i] = url_id(v);
                }
            }
        }
        if has_font {
            let get = |p: &str| spec.get(p).map(str::trim).filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("inherit"));
            text::compute_font(&mut s.font, &get, parent.font.size);
        }
        s
    }

    fn children(&mut self, node: NodeId, style: &Style, ctm: Transform, depth: usize) {
        let doc = self.doc;
        for &child in doc.children(node) {
            self.element(child, style, ctm, depth + 1);
        }
    }

    fn element(&mut self, node: NodeId, parent: &Style, ctm: Transform, depth: usize) {
        if depth > MAX_DEPTH || !self.spend(ELEMENT_COST) {
            return;
        }
        // Pattern tiles drawn for this element nest below it.
        let outer = std::mem::replace(&mut self.depth, depth);
        self.element_at(node, parent, ctm, depth);
        self.depth = outer;
    }

    fn element_at(&mut self, node: NodeId, parent: &Style, ctm: Transform, depth: usize) {
        let Some(e) = self.doc.element(node) else { return };
        let name: &str = e.name.as_str();
        if !conditions_hold(self.doc, node) {
            return;
        }
        if matches!(
            name,
            "defs" | "symbol" | "linearGradient" | "radialGradient" | "clipPath" | "mask" | "pattern" | "marker" | "style" | "title" | "desc" | "metadata" | "script" | "filter" | "foreignObject"
        ) {
            return;
        }
        let spec = self.specified(node);
        if spec.get("display").is_some_and(|d| d.trim() == "none") {
            return;
        }
        let mut style = self.compute(&spec, parent);
        let mut ctm = ctm;
        if spec.contains_key("transform") || spec.contains_key("translate") || spec.contains_key("rotate") || spec.contains_key("scale") {
            ctm = ctm.then(self.element_transform(node, &spec));
        }
        // Group opacity does not apply inside a clip path: only geometry does.
        let mut group_opacity = if self.clip_mode { 1.0 } else { spec.get("opacity").and_then(opacity).unwrap_or(1.0) };
        if group_opacity <= 0.0 {
            return;
        }
        let reference = |p: &str| spec.get(p).and_then(url_id).and_then(|id| self.id_node(&id));
        let clip = reference("clip-path").filter(|&n| self.doc.element(n).is_some_and(|e| e.name == "clipPath"));
        // clip-path: <basic-shape> || <geometry-box> (CSS Masking 1, 8.1).
        let shape_clip = spec
            .get("clip-path")
            .filter(|v| clip.is_none() && v.contains(['(', '-']) && !v.trim_start().to_ascii_lowercase().starts_with("url("))
            .and_then(|v| slop_css::parse_declarations(&format!("clip-path: {v}")).into_iter().next())
            .and_then(|d| match slop_style::clip_path_of(&d.value) {
                (Some(shape), b) => Some((shape, b)),
                _ => None,
            });
        let mask = if self.clip_mode { None } else { reference("mask").filter(|&n| self.doc.element(n).is_some_and(|e| e.name == "mask")) };
        let filter = if self.clip_mode { None } else { spec.get("filter").and_then(|v| self.filter_of(v, style.color)) };
        // A leaf shape with at most one paint pass (fill OR stroke, no markers,
        // clip, mask, or filter) can fold `opacity` directly into its paint
        // opacity without allocating an offscreen layer.
        if group_opacity < 1.0
            && clip.is_none()
            && shape_clip.is_none()
            && mask.is_none()
            && filter.is_none()
            && matches!(name, "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon")
        {
            let markable = matches!(name, "path" | "line" | "polyline" | "polygon");
            if !markable || !style.markers.iter().any(Option::is_some) {
                let has_fill = style.fill != Paint::None && self.resolve_opacity(style.fill_opacity) > 0.0;
                let has_stroke = style.stroke != Paint::None && style.stroke_width > 0.0 && self.resolve_opacity(style.stroke_opacity) > 0.0;
                if !(has_fill && has_stroke) {
                    if has_fill {
                        style.fill_opacity = PaintOpacity::Value(self.resolve_opacity(style.fill_opacity) * group_opacity);
                    }
                    if has_stroke {
                        style.stroke_opacity = PaintOpacity::Value(self.resolve_opacity(style.stroke_opacity) * group_opacity);
                    }
                    group_opacity = 1.0;
                }
            }
        }
        let layered = group_opacity < 1.0 || clip.is_some() || shape_clip.is_some() || mask.is_some() || filter.is_some();
        if layered && !(self.spend(1 + (self.width * self.height) as u64 / (64 * PIXELS_PER_UNIT)) && self.push_layer()) {
            return;
        }
        match name {
            "g" => self.children(node, &style, ctm, depth),
            "a" => {
                self.anchors.push((node, CLEAN));
                self.open_anchors.push(self.anchors.len() - 1);
                self.children(node, &style, ctm, depth);
                self.open_anchors.pop();
            }
            // Only the first child whose conditions hold (SVG 2, 5.8.1).
            "switch" => {
                if let Some(chosen) = switch_choice(self.doc, node) {
                    self.element(chosen, &style, ctm, depth + 1);
                }
            }
            "svg" => {
                let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
                let x = geom_length_in(&spec, "x", rw, style.font.size).unwrap_or(0.0);
                let y = geom_length_in(&spec, "y", rh, style.font.size).unwrap_or(0.0);
                let w = non_neg_length_in(&spec, "width", rw, style.font.size).unwrap_or(rw);
                let h = non_neg_length_in(&spec, "height", rh, style.font.size).unwrap_or(rh);
                let zero_vb = attr(self.doc, node, "viewBox").is_some_and(|v| {
                    let n = geom::numbers(v);
                    n.len() == 4 && n[2] >= 0.0 && n[3] >= 0.0 && (n[2] == 0.0 || n[3] == 0.0)
                });
                if w > 0.0 && h > 0.0 && !zero_vb {
                    let view = view_box(self.doc, node).unwrap_or([0.0, 0.0, w.max(1e-3), h.max(1e-3)]);
                    let inner = ctm.then(Transform::translate(x, y)).then(fit(view, w, h, attr(self.doc, node, "preserveAspectRatio")));
                    let overflow = spec.get("overflow").map(str::to_string);
                    self.viewport(overflow.as_deref(), ctm, [x, y, w, h], |r| {
                        r.viewports.push((view[2], view[3]));
                        r.children(node, &style, inner, depth);
                        r.viewports.pop();
                    });
                }
            }
            "use" => self.use_element(node, &spec, &style, ctm, depth),
            "text" => self.text(node, &style, ctm, depth),
            "image" => {
                if style.visible && !self.clip_mode {
                    self.image(node, &spec, ctm);
                }
            }
            _ => {
                if style.visible {
                    if let Some(segs) = self.shape_with_spec(node, name, &spec, style.font.size) {
                        let path_length = spec
                            .get("path-length")
                            .and_then(|v| {
                                let v = v.trim();
                                (!v.eq_ignore_ascii_case("none")).then(|| number(v)).flatten()
                            })
                            .or_else(|| attr(self.doc, node, "pathLength").and_then(number))
                            .filter(|&l| l >= 0.0 && l.is_finite());
                        let markable = matches!(name, "path" | "line" | "polyline" | "polygon");
                        self.draw(&segs, &style, ctm, path_length, markable.then_some(depth));
                    }
                }
            }
        }
        if layered {
            let needs_bbox = matches!(&filter, Some(filter::Filter::Element(n)) if attr(self.doc, *n, "filterUnits") != Some("userSpaceOnUse") || attr(self.doc, *n, "primitiveUnits") == Some("objectBoundingBox"))
                || clip.is_some_and(|c| self.clip_needs_bbox(c, 0))
                || matches!(&shape_clip, Some((_, b)) if *b != slop_style::ClipBox::View)
                || mask.is_some_and(|m| attr(self.doc, m, "maskUnits") != Some("userSpaceOnUse") || attr(self.doc, m, "maskContentUnits") == Some("objectBoundingBox"));
            let bbox = if needs_bbox { self.bbox(node, parent) } else { None };
            // Filter first, then clip, mask and opacity (Filter Effects 1, 4).
            if let Some(f) = &filter {
                let (mut layer, dirty) = self.pop_layer();
                let drawn = self.apply_filter(f, &mut layer, dirty, ctm, bbox, style.color);
                if drawn[0] < drawn[2] {
                    self.spend_pixels((drawn[2] - drawn[0]) * (drawn[3] - drawn[1]));
                }
                self.layers.push(layer);
                self.dirty.push(drawn);
            }
            let mut factor: Option<Vec<f32>> = None;
            // Fast path: a single `<clipPath>` without a nested clip-path,
            // basic-shape clip, or `<mask>` can read alpha directly from the
            // clip layer without allocating a full-canvas `Vec<f32>`.
            let mut clip_layer_pair: Option<(Vec<[f32; 4]>, [usize; 4])> = None;
            if let Some(c) = clip {
                if shape_clip.is_none() && mask.is_none() {
                    match self.clip_layer_direct(c, ctm, bbox, depth) {
                        Some(pair) => clip_layer_pair = Some(pair),
                        None => factor = Some(self.clip_coverage(c, ctm, bbox, depth)),
                    }
                } else {
                    factor = Some(self.clip_coverage(c, ctm, bbox, depth));
                }
            }
            if let Some((shape, b)) = &shape_clip {
                factor = Some(self.shape_coverage(shape, *b, ctm, bbox, &style));
            }
            if let Some(m) = mask {
                let cover = self.mask_coverage(m, ctm, bbox, depth);
                factor = Some(match factor {
                    Some(f) => f.iter().zip(&cover).map(|(a, b)| a * b).collect(),
                    None => cover,
                });
            }
            let (mut layer, rect) = self.pop_layer();
            if rect[0] < rect[2] && rect[1] < rect[3] {
                self.spend_pixels((rect[2] - rect[0]) * (rect[3] - rect[1]));
                let width = self.width;
                let dst_clean = self.dirty.last().copied() == Some(CLEAN);
                let dst = self.layers.last_mut().unwrap();
                if dst_clean {
                    // Destination is completely transparent: apply opacity/clip
                    // in-place on `layer` and swap into `dst`, avoiding both
                    // blending and zeroing `layer` in `recycle`.
                    for y in rect[1]..rect[3] {
                        for i in y * width + rect[0]..y * width + rect[2] {
                            let s = layer[i];
                            if s[3] > 0.0 {
                                let k = group_opacity
                                    * if let Some((cl, _)) = &clip_layer_pair {
                                        cl[i][3]
                                    } else {
                                        factor.as_ref().map_or(1.0, |f| f[i])
                                    };
                                if k <= 0.0 {
                                    layer[i] = [0.0; 4];
                                } else if k < 1.0 {
                                    layer[i] = s.map(|v| v * k);
                                }
                            }
                        }
                    }
                    std::mem::swap(&mut layer, dst);
                    self.mark(rect);
                    self.recycle(layer, CLEAN);
                } else {
                    for y in rect[1]..rect[3] {
                        for i in y * width + rect[0]..y * width + rect[2] {
                            let s = layer[i];
                            if s[3] > 0.0 {
                                let k = group_opacity
                                    * if let Some((cl, _)) = &clip_layer_pair {
                                        cl[i][3]
                                    } else {
                                        factor.as_ref().map_or(1.0, |f| f[i])
                                    };
                                if k <= 0.0 {
                                    continue;
                                }
                                let s = if k < 1.0 { s.map(|v| v * k) } else { s };
                                let d = &mut dst[i];
                                let inv_a = 1.0 - s[3];
                                d[0] = s[0] + d[0] * inv_a;
                                d[1] = s[1] + d[1] * inv_a;
                                d[2] = s[2] + d[2] * inv_a;
                                d[3] = s[3] + d[3] * inv_a;
                            }
                        }
                    }
                    self.mark(rect);
                    self.recycle(layer, rect);
                }
            } else {
                self.recycle(layer, rect);
            }
            if let Some((cl, cl_drawn)) = clip_layer_pair {
                self.recycle(cl, cl_drawn);
            }
        }
    }

    /// The decoded contents of an `<image>`'s `data:` or external SVG URL,
    /// parsed once and charged to the budget by size.
    fn decode_image(&mut self, node: NodeId) -> Option<std::rc::Rc<Decoded>> {
        if let Some(d) = self.decoded.get(&node) {
            return d.clone();
        }
        let href = attr(self.doc, node, "href").or(attr(self.doc, node, "xlink:href")).unwrap_or("").trim();
        let (base_href, frag) = match href.split_once('#') {
            Some((b, f)) => (b, Some(f)),
            None => (href, None),
        };
        let decoded = if let Some((mime, data)) = data_url(base_href).filter(|(_, data)| self.spend(data.len() as u64 / 64)) {
            if mime.contains("svg") || sniff(&data) {
                Svg::from_bytes_with_fragment(&data, frag).map(Decoded::Vector)
            } else {
                let image = slop_image::decode(&data).ok()?;
                self.spend_pixels(image.width as usize * image.height as usize).then(|| Decoded::Raster(std::rc::Rc::new(image)))
            }
        } else if !base_href.is_empty() {
            self.external.and_then(|f| f(base_href)).map(|ext| {
                let mut cloned = ext.clone();
                if let Some(f) = frag {
                    cloned = cloned.with_fragment(f);
                }
                Decoded::Vector(cloned)
            })
        } else {
            None
        };
        let decoded = decoded.map(std::rc::Rc::new);
        self.decoded.insert(node, decoded.clone());
        decoded
    }

    /// An `<image>` whose `href` is a `data:` URL (raster or SVG), fitted
    /// into its viewport with `preserveAspectRatio` (SVG 2, 12.3).
    fn image(&mut self, node: NodeId, spec: &Spec<'_>, ctm: Transform) {
        let Some(decoded) = self.decode_image(node) else { return };
        let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        let (x, y) = (geom_length(spec, "x", rw).unwrap_or(0.0), geom_length(spec, "y", rh).unwrap_or(0.0));
        let (mut natural, has_ratio) = match &*decoded {
            Decoded::Vector(svg) => {
                if svg.has_zero_dimension() {
                    return;
                }
                let (iw, ih, ir) = svg.intrinsic_size();
                match (iw, ih, ir) {
                    (Some(nw), Some(nh), _) => ((nw, nh), true),
                    (Some(nw), None, Some(r)) => ((nw, nw / r), true),
                    (None, Some(nh), Some(r)) => ((nh * r, nh), true),
                    (None, None, Some(_)) => (svg.natural_size(), true),
                    _ => ((0.0, 0.0), false),
                }
            }
            Decoded::Raster(img) => ((img.width as f32, img.height as f32), true),
        };
        // Auto sizes follow the image, keeping its ratio when one side is given.
        let (w, h) = if has_ratio {
            let ratio = natural.0 / natural.1.max(1e-6);
            match (non_neg_length(spec, "width", rw), non_neg_length(spec, "height", rh)) {
                (Some(w), Some(h)) => (w, h),
                (Some(w), None) => (w, w / ratio),
                (None, Some(h)) => (h * ratio, h),
                (None, None) => natural,
            }
        } else {
            let sz = match (non_neg_length(spec, "width", rw), non_neg_length(spec, "height", rh)) {
                (Some(w), Some(h)) => (w, h),
                (Some(w), None) => (w, 150.0),
                (None, Some(h)) => (300.0, h),
                (None, None) => (300.0, 150.0),
            };
            natural = sz;
            sz
        };
        if !(w > 0.0 && h > 0.0) || natural.0 <= 0.0 || natural.1 <= 0.0 {
            return;
        }
        let image_to_user = Transform::translate(x, y).then(fit([0.0, 0.0, natural.0, natural.1], w, h, attr(self.doc, node, "preserveAspectRatio")));
        let to_device = ctm.then(image_to_user);
        let image = match &*decoded {
            Decoded::Vector(svg) => {
                // Render at the device size it will cover (per-axis scale for crisp non-uniform preserveAspectRatio="none").
                let [a, b, c, d, ..] = to_device.0;
                let sx = a.hypot(b).max(1e-6);
                let sy = c.hypot(d).max(1e-6);
                let (mut fw, mut fh) = ((natural.0 * sx).clamp(1.0, 4096.0), (natural.1 * sy).clamp(1.0, 4096.0));
                // At most 4M pixels (an image can be far larger than what shows).
                let k = (4.0e6 / (fw * fh)).sqrt();
                if k < 1.0 {
                    (fw, fh) = (fw * k, fh * k);
                }
                let (pw, ph) = (fw.ceil().max(1.0) as u32, fh.ceil().max(1.0) as u32);
                // Drawn once per size, out of this render's own budget.
                match self.rendered.get(&(node, pw, ph)) {
                    Some(image) => image.clone(),
                    None => {
                        let (image, left) = svg.render_embedded_within(pw, ph, self.budget.get());
                        self.budget.set(left);
                        let image = std::rc::Rc::new(image);
                        self.rendered.insert((node, pw, ph), image.clone());
                        image
                    }
                }
            }
            Decoded::Raster(img) => img.clone(),
        };
        if image.width == 0 || image.height == 0 {
            return;
        }
        // Device pixels to image pixels.
        let pixel_scale = Transform::scale(natural.0 / image.width as f32, natural.1 / image.height as f32);
        let Some(to_image) = to_device.then(pixel_scale).invert() else { return };
        // Coverage of the viewport (the image is clipped to it with `slice`).
        let corners = [pt(x, y), pt(x + w, y), pt(x + w, y + h), pt(x, y + h)].map(|p| ctm.apply(p));
        let Some([left, top, right, bottom]) = self.device_bounds(&corners) else { return };
        let (mw, mh) = (right - left, bottom - top);
        if !self.spend_pixels(mw * mh) {
            return;
        }
        let mut area = Mask::new(mw, mh);
        area.polygon(&corners.map(|p| p - pt(left as f32, top as f32)));
        let area = area.finish(FillRule::NonZero).data;
        let (iw, ih) = (image.width as i64, image.height as i64);
        let texel = |x: i64, y: i64| -> [f32; 4] {
            let i = ((y.clamp(0, ih - 1) * iw + x.clamp(0, iw - 1)) * 4) as usize;
            let a = image.rgba[i + 3] as f32 / 255.0;
            [image.rgba[i] as f32 / 255.0 * a, image.rgba[i + 1] as f32 / 255.0 * a, image.rgba[i + 2] as f32 / 255.0 * a, a]
        };
        let width = self.width;
        self.mark([left, top, right, bottom]);
        let layer = self.layers.last_mut().unwrap();
        for (j, cover) in area.iter().enumerate() {
            if *cover <= 0.0 {
                continue;
            }
            let (px, py) = (left + j % mw, top + j / mw);
            let i = py * width + px;
            let q = to_image.apply(pt(px as f32 + 0.5, py as f32 + 0.5));
            if q.x < 0.0 || q.y < 0.0 || q.x >= iw as f32 || q.y >= ih as f32 {
                continue;
            }
            // Bilinear, clamped at the edges.
            let (u, v) = (q.x - 0.5, q.y - 0.5);
            let (x0, y0) = (u.floor() as i64, v.floor() as i64);
            let (fx, fy) = (u - u.floor(), v - v.floor());
            let (a, b, c, d) = (texel(x0, y0), texel(x0 + 1, y0), texel(x0, y0 + 1), texel(x0 + 1, y0 + 1));
            let s = [0, 1, 2, 3].map(|k| ((a[k] * (1.0 - fx) + b[k] * fx) * (1.0 - fy) + (c[k] * (1.0 - fx) + d[k] * fx) * fy) * cover);
            let dst = &mut layer[i];
            *dst = [0, 1, 2, 3].map(|k| s[k] + dst[k] * (1.0 - s[3]));
        }
    }

    /// Compute the inherited style for an element by walking its DOM ancestors
    /// from root down to `node` (used for `<marker>`, which inherits from its
    /// own ancestors rather than the referencing element: SVG 2 §13.7.1).
    fn ancestor_style(&self, node: NodeId) -> Style {
        let mut chain = Vec::new();
        let mut cur = Some(node);
        while let Some(n) = cur {
            if self.doc.element(n).is_some() {
                chain.push(n);
            }
            cur = self.doc.parent(n);
        }
        chain.reverse();
        let mut style = Style::default();
        for n in chain {
            let spec = self.specified(n);
            style = self.compute(&spec, &style);
        }
        style
    }

    /// Build a `PaintContext` for `context-fill` / `context-stroke` inside a
    /// `<marker>` or `<use>` shadow tree (SVG 2 §13.2). Preserves `CurrentColor`
    /// so it resolves against the referencing element's `color`, and preserves
    /// the context element's CTM and bounding box for paint servers.
    fn make_paint_context(&self, style: &Style, ctm: Transform, bbox: [f32; 4]) -> PaintContext {
        let resolve_ctx = |paint: &Paint| -> (Paint, Transform, [f32; 4]) {
            match paint {
                Paint::ContextFill => self.paint_contexts.last().map_or((Paint::None, ctm, bbox), |c| (c.fill.clone(), c.fill_ctm, c.fill_bbox)),
                Paint::ContextStroke => self.paint_contexts.last().map_or((Paint::None, ctm, bbox), |c| (c.stroke.clone(), c.stroke_ctm, c.stroke_bbox)),
                other => (other.clone(), ctm, bbox),
            }
        };
        let (fill, fill_ctm, fill_bbox) = resolve_ctx(&style.fill);
        let (stroke, stroke_ctm, stroke_bbox) = resolve_ctx(&style.stroke);
        PaintContext {
            fill,
            fill_opacity: self.resolve_opacity(style.fill_opacity),
            fill_ctm,
            fill_bbox,
            stroke,
            stroke_opacity: self.resolve_opacity(style.stroke_opacity),
            stroke_ctm,
            stroke_bbox,
        }
    }

    /// Draw the markers of a path at its vertices (SVG 2, 13.7 "Markers").
    fn markers(&mut self, segs: &[Seg], style: &Style, ctm: Transform, bbox: [f32; 4], depth: usize) {
        let vertices = vertices(segs);
        let n = vertices.len();
        for (i, v) in vertices.iter().enumerate() {
            let which = if i == 0 { 0 } else if i == n - 1 { 2 } else { 1 };
            let Some(id) = &style.markers[which] else { continue };
            let Some(marker) = self.id_node(id) else { continue };
            if self.doc.element(marker).is_none_or(|e| e.name != "marker") || self.active.contains(&marker) || self.active.len() > 16 {
                continue;
            }
            let orient = attr(self.doc, marker, "orient").unwrap_or("0").trim();
            let angle = match orient {
                "auto" => v.angle,
                "auto-start-reverse" if i == 0 => v.angle + 180.0,
                "auto-start-reverse" => v.angle,
                o => {
                    let n = number(o).unwrap_or(0.0);
                    match o.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')).trim() {
                        "rad" => n.to_degrees(),
                        "grad" => n * 0.9,
                        "turn" => n * 360.0,
                        _ => n,
                    }
                }
            };
            let dim = |name: &str| attr(self.doc, marker, name).and_then(|v| length(v, 100.0)).unwrap_or(3.0);
            let (mw, mh) = (dim("markerWidth"), dim("markerHeight"));
            if mw <= 0.0 || mh <= 0.0 {
                continue;
            }
            let view = view_box(self.doc, marker);
            let content = match view {
                Some(view) => fit(view, mw, mh, attr(self.doc, marker, "preserveAspectRatio")),
                None => Transform::IDENTITY,
            };
            let reference = |name: &str| attr(self.doc, marker, name).and_then(|v| match v.trim() {
                "left" | "top" => Some(0.0),
                "center" => None,
                _ => number(v),
            });
            let anchor = content.apply(pt(reference("refX").unwrap_or(0.0), reference("refY").unwrap_or(0.0)));
            let stroke_units = attr(self.doc, marker, "markerUnits") != Some("userSpaceOnUse");
            let units = if stroke_units { style.stroke_width } else { 1.0 };
            let (sin, cos) = angle.to_radians().sin_cos();
            // When `markerUnits="strokeWidth"` combines with `vector-effect="non-scaling-stroke"`,
            // the marker's size is scaled by the non-scaling stroke width in device space rather
            // than multiplied by the element's CTM scale (SVG 2 §13.7.1).
            let frame = if stroke_units && style.non_scaling_stroke {
                let p_dev = ctm.apply(v.point);
                let dx = ctm.0[0] * cos + ctm.0[2] * sin;
                let dy = ctm.0[1] * cos + ctm.0[3] * sin;
                let len = dx.hypot(dy);
                let (cd, sd) = if len > 1e-6 { (dx / len, dy / len) } else { (cos, sin) };
                Transform::translate(p_dev.x, p_dev.y)
                    .then(Transform([cd, sd, -sd, cd, 0.0, 0.0]))
                    .then(Transform::scale(units, units))
                    .then(Transform::translate(-anchor.x, -anchor.y))
            } else {
                ctm.then(Transform::translate(v.point.x, v.point.y))
                    .then(Transform([cos, sin, -sin, cos, 0.0, 0.0]))
                    .then(Transform::scale(units, units))
                    .then(Transform::translate(-anchor.x, -anchor.y))
            };
            let t = frame.then(content);
            let spec = self.specified(marker);
            let marker_style = self.ancestor_style(marker);
            let ctx = self.make_paint_context(style, ctm, bbox);
            self.active.push(marker);
            self.paint_contexts.push(ctx);
            let overflow = spec.get("overflow").map(str::to_string);
            self.viewport(overflow.as_deref(), frame, [0.0, 0.0, mw, mh], |r| {
                r.viewports.push(view.map(|v| (v[2], v[3])).unwrap_or((mw, mh)));
                r.children(marker, &marker_style, t, depth + 8);
                r.viewports.pop();
            });
            self.paint_contexts.pop();
            self.active.pop();
        }
    }

    /// Draw `contents` clipped to a viewport `rect` (x y w h in the system
    /// `frame`) unless `overflow` is `visible` or `auto` (the UA style sheet
    /// hides overflow of inner `svg`, `symbol`, `marker` and `pattern`).
    fn viewport(&mut self, overflow: Option<&str>, frame: Transform, rect: [f32; 4], contents: impl FnOnce(&mut Self)) {
        if overflow.is_some_and(|o| matches!(o.trim(), "visible" | "auto")) {
            contents(self);
            return;
        }
        let [x, y, w, h] = rect;
        let corners = [pt(x, y), pt(x + w, y), pt(x + w, y + h), pt(x, y + h)].map(|p| frame.apply(p));
        // Only the viewport's device bounds can show through.
        let Some([left, top, right, bottom]) = self.device_bounds(&corners) else { return };
        // An axis-aligned viewport that covers the whole canvas clips nothing.
        let aligned = frame.0[1] == 0.0 && frame.0[2] == 0.0;
        let covers = |lo: f32, hi: f32, size: usize| {
            let (a, b) = (lo.min(hi), lo.max(hi));
            a <= 0.0 && b >= size as f32
        };
        if aligned && covers(corners[0].x, corners[2].x, self.width) && covers(corners[0].y, corners[2].y, self.height) {
            contents(self);
            return;
        }
        if !self.push_layer() {
            return;
        }
        contents(self);
        let (layer, drawn) = self.pop_layer();
        let (left, top, right, bottom) = (left.max(drawn[0]), top.max(drawn[1]), right.min(drawn[2]), bottom.min(drawn[3]));
        if right <= left || bottom <= top {
            self.recycle(layer, drawn);
            return;
        }
        let (mw, mh) = (right - left, bottom - top);
        self.spend_pixels(mw * mh);
        let width = self.width;
        self.mark([left, top, right, bottom]);
        if aligned {
            let vx0 = corners[0].x.min(corners[2].x);
            let vx1 = corners[0].x.max(corners[2].x);
            let vy0 = corners[0].y.min(corners[2].y);
            let vy1 = corners[0].y.max(corners[2].y);
            let dst = self.layers.last_mut().unwrap();
            for y in top..bottom {
                let ky = ((y as f32 + 1.0).min(vy1) - (y as f32).max(vy0)).clamp(0.0, 1.0);
                if ky <= 0.0 {
                    continue;
                }
                let row = y * width;
                for x in left..right {
                    let i = row + x;
                    let s = layer[i];
                    if s[3] > 0.0 {
                        let kx = ((x as f32 + 1.0).min(vx1) - (x as f32).max(vx0)).clamp(0.0, 1.0);
                        let a = kx * ky;
                        if a > 0.0 {
                            let s = if a < 1.0 { s.map(|v| v * a) } else { s };
                            let d = &mut dst[i];
                            let inv_a = 1.0 - s[3];
                            d[0] = s[0] + d[0] * inv_a;
                            d[1] = s[1] + d[1] * inv_a;
                            d[2] = s[2] + d[2] * inv_a;
                            d[3] = s[3] + d[3] * inv_a;
                        }
                    }
                }
            }
        } else {
            let mut area = Mask::new(mw, mh);
            area.polygon(&corners.map(|p| p - pt(left as f32, top as f32)));
            let area = area.finish(FillRule::NonZero).data;
            let dst = self.layers.last_mut().unwrap();
            for my in 0..mh {
                for mx in 0..mw {
                    let a = area[my * mw + mx];
                    let i = (top + my) * width + left + mx;
                    let s = layer[i];
                    if s[3] > 0.0 && a > 0.0 {
                        let s = s.map(|v| v * a);
                        let d = &mut dst[i];
                        *d = [0, 1, 2, 3].map(|k| s[k] + d[k] * (1.0 - s[3]));
                    }
                }
            }
        }
        self.recycle(layer, drawn);
    }

    /// An element's combined CSS/SVG transforms (`translate`, `rotate`, `scale`,
    /// `transform`) about its `transform-origin`, with percentages of its
    /// `transform-box` (CSS Transforms 1 & 2).
    fn element_transform(&self, node: NodeId, spec: &Spec<'_>) -> Transform {
        let value = spec.get("transform").unwrap_or("");
        let tr = spec.get("translate").map(str::trim).filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"));
        let rot = spec.get("rotate").map(str::trim).filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"));
        let sc = spec.get("scale").map(str::trim).filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"));
        let origin = spec.get("transform-origin").map(str::trim).filter(|v| !v.is_empty());
        let fill_box = spec.get("transform-box").is_some_and(|v| matches!(v.trim(), "fill-box" | "stroke-box" | "content-box" | "border-box" | "padding-box"));
        let has_pct = value.contains('%') || tr.is_some_and(|v| v.contains('%'));
        let mut boxed = [0.0, 0.0, 0.0, 0.0];
        let needs_box = fill_box && (origin.is_some() || has_pct);
        if needs_box {
            if let Some(b) = self.bbox(node, &Style::default()) {
                boxed = [b[0], b[1], b[2] - b[0], b[3] - b[1]];
            }
        } else if origin.is_some() || has_pct {
            let (w, h) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
            boxed = [0.0, 0.0, w, h];
        }
        // CSS Transforms 2 §4.1 order: translate * rotate * scale * transform.
        let mut t = Transform::IDENTITY;
        if let Some(tr_val) = tr {
            let parts: Vec<&str> = tr_val.split_ascii_whitespace().collect();
            if let Some(tx) = parts.first().and_then(|s| length(s, boxed[2])) {
                let ty = parts.get(1).and_then(|s| length(s, boxed[3])).unwrap_or(0.0);
                t = t.then(Transform::translate(tx, ty));
            }
        }
        if let Some(rot_val) = rot {
            let parts: Vec<&str> = rot_val.split_ascii_whitespace().collect();
            // 2D syntax: `<angle>` or `z <angle>`.
            let angle_str = match parts.as_slice() {
                [a] => Some(*a),
                [ax, a] if ax.eq_ignore_ascii_case("z") => Some(*a),
                _ => None,
            };
            if let Some(a_str) = angle_str {
                let a_low = a_str.to_ascii_lowercase();
                let rad = if let Some(n) = a_low.strip_suffix("deg").and_then(number) {
                    Some(n.to_radians())
                } else if let Some(n) = a_low.strip_suffix("rad").and_then(number) {
                    Some(n)
                } else if let Some(n) = a_low.strip_suffix("grad").and_then(number) {
                    Some(n * std::f32::consts::PI / 200.0)
                } else if let Some(n) = a_low.strip_suffix("turn").and_then(number) {
                    Some(n * std::f32::consts::TAU)
                } else {
                    None
                };
                if let Some(r) = rad {
                    let (s, c) = r.sin_cos();
                    t = t.then(Transform([c, s, -s, c, 0.0, 0.0]));
                }
            }
        }
        if let Some(sc_val) = sc {
            let parse_sc = |s: &str| -> Option<f32> {
                if let Some(p) = s.strip_suffix('%') {
                    number(p).map(|v| v / 100.0)
                } else {
                    number(s)
                }
            };
            let parts: Vec<&str> = sc_val.split_ascii_whitespace().collect();
            if let Some(sx) = parts.first().and_then(|s| parse_sc(s)) {
                let sy = parts.get(1).and_then(|s| parse_sc(s)).unwrap_or(sx);
                t = t.then(Transform::scale(sx, sy));
            }
        }
        if !value.is_empty() {
            t = t.then(geom::parse_transform_in(value, [boxed[2], boxed[3]]));
        }
        let Some(origin) = origin else { return t };
        // Keywords, lengths or percentages, x first unless keywords say
        // otherwise, and an optional z length. An invalid value is ignored.
        let words: Vec<&str> = origin.split_ascii_whitespace().collect();
        let (horizontal, vertical) = (|w: &str| matches!(w, "left" | "right"), |w: &str| matches!(w, "top" | "bottom"));
        let keyword = |w: &str| matches!(w, "left" | "right" | "top" | "bottom" | "center");
        let along = |w: &str, size: f32| -> Option<f32> {
            match w {
                "center" => Some(size / 2.0),
                "left" | "top" => Some(0.0),
                "right" | "bottom" => Some(size),
                _ => length(w, size),
            }
        };
        let valid_length = |w: &str| !keyword(w) && length(w, 1.0).is_some();
        let pair = match words.as_slice() {
            [a] if vertical(a) => Some(("center", *a)),
            [a] if keyword(a) || valid_length(a) => Some((*a, "center")),
            [a, b, ..] if (horizontal(a) || *a == "center" || valid_length(a)) && (vertical(b) || *b == "center" || valid_length(b)) => Some((*a, *b)),
            [a, b, ..] if (vertical(a) || *a == "center") && (horizontal(b) || *b == "center") => Some((*b, *a)),
            _ => None,
        };
        let z_ok = match words.get(2) {
            None => true,
            Some(z) => words.len() == 3 && valid_length(z) && !z.ends_with('%'),
        };
        let Some((wx, wy)) = pair.filter(|_| z_ok) else { return t };
        let (x, y) = (along(wx, boxed[2]), along(wy, boxed[3]));
        let (ox, oy) = (boxed[0] + x.unwrap_or(0.0), boxed[1] + y.unwrap_or(0.0));
        Transform::translate(ox, oy).then(t).then(Transform::translate(-ox, -oy))
    }

    /// The bounding box of an element's geometry in its own user space
    /// (after its `transform`), without strokes: x0 y0 x1 y1.
    /// `parent` is the style the element inherits from (text needs fonts).
    fn bbox(&self, node: NodeId, parent: &Style) -> Option<[f32; 4]> {
        let mut acc = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
        self.bbox_into(node, parent, Transform::IDENTITY, &mut acc, 0);
        acc[0].is_finite().then_some(acc)
    }

    fn bbox_into(&self, node: NodeId, parent: &Style, t: Transform, acc: &mut [f32; 4], depth: usize) {
        if depth > MAX_DEPTH || !self.spend(1) {
            return;
        }
        let Some(e) = self.doc.element(node) else { return };
        if !conditions_hold(self.doc, node) {
            return;
        }
        let mut add = |p: Point| {
            let q = t.apply(p);
            *acc = [acc[0].min(q.x), acc[1].min(q.y), acc[2].max(q.x), acc[3].max(q.y)];
        };
        // Only containers and text need the computed style.
        let style = if matches!(e.name.as_str(), "switch" | "g" | "a" | "svg" | "symbol" | "use" | "text") { self.compute(&self.specified(node), parent) } else { parent.clone() };
        let style = &style;
        let child_t = |c: NodeId| {
            let spec = self.specified(c);
            spec.get("transform").map(|v| t.then(geom::parse_transform(v))).unwrap_or(t)
        };
        match e.name.as_str() {
            "switch" => {
                if let Some(c) = switch_choice(self.doc, node) {
                    self.bbox_into(c, style, child_t(c), acc, depth + 1);
                }
            }
            "g" | "a" | "svg" | "symbol" => {
                for &c in self.doc.children(node) {
                    if self.doc.element(c).is_some_and(|e| !matches!(e.name.as_str(), "defs" | "clipPath" | "mask" | "pattern" | "marker" | "linearGradient" | "radialGradient" | "symbol" | "style")) {
                        self.bbox_into(c, style, child_t(c), acc, depth + 1);
                    }
                }
            }
            "use" => {
                let href = attr(self.doc, node, "href").or(attr(self.doc, node, "xlink:href")).unwrap_or("");
                if let Some(target) = href.strip_prefix('#').and_then(|id| self.id_node(id)).filter(|&t| !self.is_ancestor(t, node)) {
                    let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
                    let spec = self.specified(node);
                    let t = t.then(Transform::translate(geom_length(&spec, "x", rw).unwrap_or(0.0), geom_length(&spec, "y", rh).unwrap_or(0.0)));
                    self.bbox_into(target, style, if self.doc.element(target).is_some_and(|e| e.name == "symbol") { t } else { child_t(target) }, acc, depth + 8);
                }
            }
            "text" => {
                for (segs, _) in self.text_runs(node, style, depth) {
                    for p in self.flatten(&segs, 0.5).unwrap_or_default().iter().flat_map(|l| &l.points) {
                        add(*p);
                    }
                }
            }
            "image" => {
                // Its viewport, where width and height are given.
                let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
                let spec = self.specified(node);
                let (x, y) = (geom_length(&spec, "x", rw).unwrap_or(0.0), geom_length(&spec, "y", rh).unwrap_or(0.0));
                if let (Some(w), Some(h)) = (non_neg_length(&spec, "width", rw), non_neg_length(&spec, "height", rh)) {
                    if w > 0.0 && h > 0.0 {
                        for p in [pt(x, y), pt(x + w, y), pt(x, y + h), pt(x + w, y + h)] {
                            add(p);
                        }
                    }
                }
            }
            name => {
                if let Some(segs) = self.shape(node, name) {
                    for p in self.flatten(&segs, 0.1).unwrap_or_default().iter().flat_map(|l| &l.points) {
                        add(*p);
                    }
                }
            }
        }
    }

    fn clip_needs_bbox(&self, clip: NodeId, depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        if attr(self.doc, clip, "clipPathUnits") == Some("objectBoundingBox") {
            return true;
        }
        let spec = self.specified(clip);
        let own = spec.get("clip-path").and_then(url_id).and_then(|id| self.id_node(&id));
        own.is_some_and(|n| self.doc.element(n).is_some_and(|e| e.name == "clipPath") && self.clip_needs_bbox(n, depth + 1))
    }

    /// Render a single `<clipPath>` (with no nested `clip-path`) directly into
    /// a layer so the caller can read `layer[i][3]` without allocating a
    /// full-canvas `Vec<f32>`.
    fn clip_layer_direct(&mut self, clip: NodeId, ctm: Transform, bbox: Option<[f32; 4]>, depth: usize) -> Option<(Vec<[f32; 4]>, [usize; 4])> {
        let size = self.width * self.height;
        if self.active.contains(&clip) || self.active.len() > 16 {
            return None;
        }
        let spec = self.specified(clip);
        let own = spec.get("clip-path").and_then(url_id).and_then(|id| self.id_node(&id));
        if own.is_some_and(|n| self.doc.element(n).is_some_and(|e| e.name == "clipPath")) {
            return None;
        }
        let mut t = ctm;
        if let Some(v) = spec.get("transform") {
            t = t.then(geom::parse_transform(v));
        }
        if attr(self.doc, clip, "clipPathUnits") == Some("objectBoundingBox") {
            let b = bbox?;
            t = t.then(Transform::translate(b[0], b[1])).then(Transform::scale(b[2] - b[0], b[3] - b[1]));
        }
        if !self.spend_pixels(size) || !self.push_layer() {
            return None;
        }
        self.active.push(clip);
        let was = std::mem::replace(&mut self.clip_mode, true);
        let style = self.compute(&spec, &Style::default());
        self.children(clip, &style, t, depth + 8);
        let pair = self.pop_layer();
        self.clip_mode = was;
        self.active.pop();
        Some(pair)
    }

    /// Per-pixel coverage of a `<clipPath>` applied to an element drawn with
    /// `ctm` whose bounding box is `bbox` (CSS Masking 1, 6.2).
    fn clip_coverage(&mut self, clip: NodeId, ctm: Transform, bbox: Option<[f32; 4]>, depth: usize) -> Vec<f32> {
        let size = self.width * self.height;
        if self.active.contains(&clip) || self.active.len() > 16 {
            return vec![1.0; size];
        }
        let spec = self.specified(clip);
        let mut t = ctm;
        if let Some(v) = spec.get("transform") {
            t = t.then(geom::parse_transform(v));
        }
        if attr(self.doc, clip, "clipPathUnits") == Some("objectBoundingBox") {
            // An element with no geometry is clipped away entirely.
            let Some(b) = bbox else { return vec![0.0; size] };
            t = t.then(Transform::translate(b[0], b[1])).then(Transform::scale(b[2] - b[0], b[3] - b[1]));
        }
        // A whole-canvas pass and layer: paid for, and clipped away when not.
        if !self.spend_pixels(size) || !self.push_layer() {
            return vec![0.0; size];
        }
        self.active.push(clip);
        let was = std::mem::replace(&mut self.clip_mode, true);
        let style = self.compute(&spec, &Style::default());
        self.children(clip, &style, t, depth + 8);
        let (layer, drawn) = self.pop_layer();
        self.clip_mode = was;
        let mut cover = vec![0.0f32; size];
        for y in drawn[1]..drawn[3].min(self.height) {
            for i in y * self.width + drawn[0]..y * self.width + drawn[2] {
                cover[i] = layer[i][3];
            }
        }
        self.recycle(layer, drawn);
        // The clip path's own clip-path intersects with it.
        let own = spec.get("clip-path").and_then(url_id).and_then(|id| self.id_node(&id));
        if let Some(own) = own.filter(|&n| self.doc.element(n).is_some_and(|e| e.name == "clipPath")) {
            let outer = self.clip_coverage(own, ctm, bbox, depth + 1);
            cover.iter_mut().zip(outer).for_each(|(a, b)| *a *= b);
        }
        self.active.pop();
        cover
    }

    /// Per-pixel coverage of a basic shape in `clip-path` on an SVG
    /// element: the shape in its reference box, the object bounding box
    /// (`fill-box`), that plus the stroke (`stroke-box`, also for the CSS
    /// box names) or the nearest viewport (`view-box`) (CSS Masking 1, 8.1).
    fn shape_coverage(&mut self, shape: &slop_style::ClipShape, b: slop_style::ClipBox, ctm: Transform, bbox: Option<[f32; 4]>, style: &Style) -> Vec<f32> {
        use slop_style::ClipBox;
        let size = self.width * self.height;
        let rect = match b {
            ClipBox::View => {
                let (vw, vh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
                [0.0, 0.0, vw, vh]
            }
            _ => {
                let Some([x0, y0, x1, y1]) = bbox else { return vec![0.0; size] };
                let half = if matches!(b, ClipBox::Content | ClipBox::Padding | ClipBox::Fill) || self.resolve_paint_with_space(&style.stroke, style, ctm, [x0, y0, x1, y1]).0 == Paint::None { 0.0 } else { style.stroke_width * 0.5 };
                [x0 - half, y0 - half, x1 - x0 + 2.0 * half, y1 - y0 + 2.0 * half]
            }
        };
        if !self.spend_pixels(size) {
            return vec![0.0; size];
        }
        let mut area = Mask::new(self.width, self.height);
        let mut even_odd = false;
        if let Some(([cx, cy], [rx, ry])) = shape.ellipse_in(rect) {
            // Curves as the SVG shapes draw them, so that a `circle()` and a
            // `<circle>` in a `<clipPath>` cover the same pixels.
            if rx <= 0.0 || ry <= 0.0 {
                return vec![0.0; size];
            }
            let mut segs = vec![Seg::Move(pt(cx + rx, cy))];
            geom::arc(&mut segs, pt(cx + rx, cy), rx, ry, 0.0, false, true, pt(cx - rx, cy));
            geom::arc(&mut segs, pt(cx - rx, cy), rx, ry, 0.0, false, true, pt(cx + rx, cy));
            segs.push(Seg::Close);
            for line in self.flatten(&segs, 0.2 / ctm.scale_factor()).unwrap_or_default() {
                area.polygon(&line.points.iter().map(|&p| ctm.apply(p)).collect::<Vec<_>>());
            }
        } else {
            let (eo, pts) = shape.outline(rect);
            if pts.len() < 3 {
                return vec![0.0; size];
            }
            even_odd = eo;
            area.polygon(&pts.iter().map(|&[x, y]| ctm.apply(pt(x, y))).collect::<Vec<_>>());
        }
        area.finish(if even_odd { FillRule::EvenOdd } else { FillRule::NonZero }).data
    }

    /// Per-pixel values of a `<mask>`: luminance (or alpha, for
    /// `mask-type: alpha`) inside the mask's region (CSS Masking 1, 7).
    fn mask_coverage(&mut self, mask: NodeId, ctm: Transform, bbox: Option<[f32; 4]>, depth: usize) -> Vec<f32> {
        let size = self.width * self.height;
        if self.active.contains(&mask) || self.active.len() > 16 {
            return vec![1.0; size];
        }
        let user_units = attr(self.doc, mask, "maskUnits") == Some("userSpaceOnUse");
        let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        let b = bbox.unwrap_or([0.0; 4]);
        let (bw, bh) = (b[2] - b[0], b[3] - b[1]);
        let region = |name: &str, default: f32, horizontal: bool| -> f32 {
            let v = attr(self.doc, mask, name);
            if user_units {
                let r = if horizontal { rw } else { rh };
                v.and_then(|v| length(v, r)).unwrap_or(default * r)
            } else {
                let f = v.and_then(|v| number(v).map(|n| if v.trim_end().ends_with('%') { n / 100.0 } else { n })).unwrap_or(default);
                if horizontal { f * bw } else { f * bh }
            }
        };
        let (mut x, mut y) = (region("x", -0.1, true), region("y", -0.1, false));
        let (w, h) = (region("width", 1.2, true), region("height", 1.2, false));
        if !user_units {
            if bbox.is_none() {
                return vec![0.0; size];
            }
            x += b[0];
            y += b[1];
        }
        if w <= 0.0 || h <= 0.0 {
            return vec![0.0; size];
        }
        let mut content = ctm;
        if attr(self.doc, mask, "maskContentUnits") == Some("objectBoundingBox") {
            if bbox.is_none() {
                return vec![0.0; size];
            }
            content = content.then(Transform::translate(b[0], b[1])).then(Transform::scale(bw, bh));
        }
        // A whole-canvas pass and layer: paid for, and masked away when not.
        if !self.spend_pixels(size) || !self.push_layer() {
            return vec![0.0; size];
        }
        self.active.push(mask);
        self.offscreen += 1;
        let spec = self.specified(mask);
        let style = self.compute(&spec, &Style::default());
        self.children(mask, &style, content, depth + 8);
        let (layer, drawn) = self.pop_layer();
        self.offscreen -= 1;
        self.active.pop();
        let alpha = spec.get("mask-type").is_some_and(|v| v.trim() == "alpha");
        // Limit to the mask region (and to what the mask's contents drew).
        let corners = [pt(x, y), pt(x + w, y), pt(x + w, y + h), pt(x, y + h)].map(|p| ctm.apply(p));
        let mut cover = vec![0.0f32; size];
        if let Some([left, top, right, bottom]) = self.device_bounds(&corners) {
            let (left, top, right, bottom) = (left.max(drawn[0]), top.max(drawn[1]), right.min(drawn[2]), bottom.min(drawn[3]));
            if left < right && top < bottom {
                let mw = right - left;
                let mut area = Mask::new(mw, bottom - top);
                area.polygon(&corners.map(|p| p - pt(left as f32, top as f32)));
                let area = area.finish(FillRule::NonZero).data;
                for y in top..bottom {
                    for x in left..right {
                        let p = layer[y * self.width + x];
                        // Premultiplied channels give luminance times alpha directly.
                        let v = if alpha { p[3] } else { 0.2125 * p[0] + 0.7154 * p[1] + 0.0721 * p[2] };
                        cover[y * self.width + x] = v.clamp(0.0, 1.0) * area[(y - top) * mw + x - left];
                    }
                }
            }
        }
        self.recycle(layer, drawn);
        cover
    }

    fn use_element(&mut self, node: NodeId, spec: &Spec<'_>, style: &Style, ctm: Transform, depth: usize) {
        let href = attr(self.doc, node, "href").or(attr(self.doc, node, "xlink:href")).unwrap_or("").trim();
        // The `<use>`'s own box, read while its document is the current one.
        let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        let place = [geom_length(spec, "x", rw).unwrap_or(0.0), geom_length(spec, "y", rh).unwrap_or(0.0)];
        let size = (non_neg_length(spec, "width", rw), non_neg_length(spec, "height", rh));
        let use_ctm = ctm.then(Transform::translate(place[0], place[1]));
        let (document, id) = href.split_once('#').unwrap_or((href, ""));
        if !document.is_empty() {
            // An element of another file, as an icon sprite sheet: drawn
            // with that file's own ids and style sheets.
            if self.foreign {
                return;
            }
            let Some(svg) = self.external.and_then(|f| f(document)) else { return };
            let Some(target) = svg.doc.descendants(Document::ROOT).find(|&n| attr(&svg.doc, n, "id") == Some(id)) else { return };
            let ctx = self.make_paint_context(style, use_ctm, [0.0; 4]);
            self.hosts.push(node);
            self.paint_contexts.push(ctx);
            self.in_document(svg, |r| r.use_target(place, size, target, style, ctm, depth));
            self.paint_contexts.pop();
            self.hosts.pop();
            return;
        }
        let Some(target) = self.id_node(id) else { return };
        // A reference to itself, an ancestor or a target already being drawn
        // through another `<use>` is a cycle: an error, so nothing is drawn
        // (SVG 2, 5.6.3).
        if self.is_ancestor(target, node) || self.active.contains(&target) {
            return;
        }
        let use_bbox = if matches!(style.fill, Paint::Url(..)) || matches!(style.stroke, Paint::Url(..)) {
            self.bbox(target, style).unwrap_or([0.0; 4])
        } else {
            [0.0; 4]
        };
        let ctx = self.make_paint_context(style, use_ctm, use_bbox);
        self.active.push(target);
        if !self.foreign {
            self.hosts.push(node);
        }
        self.paint_contexts.push(ctx);
        self.use_target(place, size, target, style, ctm, depth);
        self.paint_contexts.pop();
        if !self.foreign {
            self.hosts.pop();
        }
        self.active.pop();
    }

    /// Draw with `svg`'s document as the current one: its elements, ids,
    /// rules and caches (node ids of different documents are unrelated).
    /// The page's rules do not reach into another file; its own `<style>`
    /// sheets do. That state is built on first use and kept for the render.
    fn in_document(&mut self, svg: &'a Svg, f: impl FnOnce(&mut Self)) {
        let key = svg as *const Svg;
        let mut other = self.others.remove(&key).unwrap_or_else(|| {
            let mut other = Renderer::new(&svg.doc, svg.root, &Options::default(), 1, 1);
            other.foreign = true;
            other
        });
        let swap = |r: &mut Self, o: &mut Self| {
            std::mem::swap(&mut r.doc, &mut o.doc);
            std::mem::swap(&mut r.ids, &mut o.ids);
            std::mem::swap(&mut r.ids_populated, &mut o.ids_populated);
            std::mem::swap(&mut r.page, &mut o.page);
            std::mem::swap(&mut r.own, &mut o.own);
            std::mem::swap(&mut r.smil, &mut o.smil);
            std::mem::swap(&mut r.smil_attrs, &mut o.smil_attrs);
            std::mem::swap(&mut r.decoded, &mut o.decoded);
            std::mem::swap(&mut r.rendered, &mut o.rendered);
            std::mem::swap(&mut r.paths, &mut o.paths);
            std::mem::swap(&mut r.gradients, &mut o.gradients);
            std::mem::swap(&mut r.active, &mut o.active);
            std::mem::swap(&mut r.foreign, &mut o.foreign);
        };
        swap(self, &mut other);
        f(self);
        swap(self, &mut other);
        self.others.insert(key, other);
    }

    /// Draw `target` for a `<use>` at `place`, sized `size` if it said so.
    fn use_target(&mut self, place: [f32; 2], size: (Option<f32>, Option<f32>), target: NodeId, style: &Style, ctm: Transform, depth: usize) {
        let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        let ctm = ctm.then(Transform::translate(place[0], place[1]));
        let is_symbol = self.doc.element(target).is_some_and(|e| e.name == "symbol" || e.name == "svg");
        if is_symbol {
            // A symbol/svg is a viewport sized by the <use> (100% by default).
            let spec = self.specified(target);
            if spec.get("display").is_some_and(|d| d.trim() == "none") {
                return;
            }
            let inner_style = self.compute(&spec, style);
            let w = size.0.or_else(|| non_neg_length_in(&spec, "width", rw, inner_style.font.size)).unwrap_or(rw);
            let h = size.1.or_else(|| non_neg_length_in(&spec, "height", rh, inner_style.font.size)).unwrap_or(rh);
            let zero_vb = attr(self.doc, target, "viewBox").is_some_and(|v| {
                let n = geom::numbers(v);
                n.len() == 4 && n[2] >= 0.0 && n[3] >= 0.0 && (n[2] == 0.0 || n[3] == 0.0)
            });
            if w <= 0.0 || h <= 0.0 || zero_vb {
                return;
            }
            let mut ctm = ctm;
            if spec.contains_key("transform") || spec.contains_key("translate") || spec.contains_key("rotate") || spec.contains_key("scale") {
                ctm = ctm.then(self.element_transform(target, &spec));
            }
            let sx = geom_length_in(&spec, "x", rw, inner_style.font.size).unwrap_or(0.0);
            let sy = geom_length_in(&spec, "y", rh, inner_style.font.size).unwrap_or(0.0);
            let view = view_box(self.doc, target).unwrap_or([0.0, 0.0, w.max(1e-3), h.max(1e-3)]);
            let inner = ctm.then(Transform::translate(sx, sy)).then(fit(view, w, h, attr(self.doc, target, "preserveAspectRatio")));
            let overflow = spec.get("overflow").map(str::to_string);
            self.viewport(overflow.as_deref(), ctm, [sx, sy, w, h], |r| {
                r.viewports.push((view[2], view[3]));
                r.children(target, &inner_style, inner, depth + 8);
                r.viewports.pop();
            });
        } else {
            self.element(target, style, ctm, depth + 8);
        }
    }

    /// The outline of a basic shape or path, in user units.
    fn shape(&self, node: NodeId, name: &str) -> Option<std::rc::Rc<Vec<Seg>>> {
        let spec = self.specified(node);
        let style = self.compute(&spec, &Style::default());
        self.shape_with_spec(node, name, &spec, style.font.size)
    }

    /// The outline of a basic shape or path, using already-resolved CSS/presentation `spec`.
    fn shape_with_spec(&self, node: NodeId, name: &str, spec: &Spec<'_>, font_size: f32) -> Option<std::rc::Rc<Vec<Seg>>> {
        if matches!(name, "path" | "polyline" | "polygon") {
            // Parsed once per render, paid for by size.
            if let Some(segs) = self.paths.borrow().get(&node) {
                return Some(segs.clone());
            }
            let source = if name == "path" {
                spec.get("d").and_then(|v| path_data(v))?
            } else {
                self.smil_attrs.get(&node).and_then(|m| m.get("points")).map(String::as_str).or_else(|| attr(self.doc, node, "points"))?
            };
            if !self.spend(1 + source.len() as u64 / BYTES_PER_UNIT) {
                return None;
            }
            let segs = std::rc::Rc::new(if name == "path" { geom::parse_path(source) } else { poly_segs(source, name == "polygon") });
            self.paths.borrow_mut().insert(node, segs.clone());
            return Some(segs);
        }
        let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        let diag = self.reference();
        let num = |n: &str, r: f32| {
            self.smil_attrs.get(&node).and_then(|m| m.get(n)).map(String::as_str).or_else(|| attr(self.doc, node, n)).and_then(|v| length_with_font(v, r, font_size))
        };
        let mut segs = Vec::new();
        match name {
            "rect" => {
                let (x, y) = (geom_length_in(spec, "x", rw, font_size).unwrap_or(0.0), geom_length_in(spec, "y", rh, font_size).unwrap_or(0.0));
                let (w, h) = (non_neg_length_in(spec, "width", rw, font_size)?, non_neg_length_in(spec, "height", rh, font_size)?);
                if w <= 0.0 || h <= 0.0 {
                    return None;
                }
                let (mut rx, mut ry) = (non_neg_length_in(spec, "rx", rw, font_size), non_neg_length_in(spec, "ry", rh, font_size));
                if rx.is_none() {
                    rx = ry;
                }
                if ry.is_none() {
                    ry = rx;
                }
                let (rx, ry) = (rx.unwrap_or(0.0).clamp(0.0, w / 2.0), ry.unwrap_or(0.0).clamp(0.0, h / 2.0));
                if rx > 0.0 && ry > 0.0 {
                    segs.push(Seg::Move(pt(x + rx, y)));
                    segs.push(Seg::Line(pt(x + w - rx, y)));
                    geom::arc(&mut segs, pt(x + w - rx, y), rx, ry, 0.0, false, true, pt(x + w, y + ry));
                    segs.push(Seg::Line(pt(x + w, y + h - ry)));
                    geom::arc(&mut segs, pt(x + w, y + h - ry), rx, ry, 0.0, false, true, pt(x + w - rx, y + h));
                    segs.push(Seg::Line(pt(x + rx, y + h)));
                    geom::arc(&mut segs, pt(x + rx, y + h), rx, ry, 0.0, false, true, pt(x, y + h - ry));
                    segs.push(Seg::Line(pt(x, y + ry)));
                    geom::arc(&mut segs, pt(x, y + ry), rx, ry, 0.0, false, true, pt(x + rx, y));
                } else {
                    segs.extend([Seg::Move(pt(x, y)), Seg::Line(pt(x + w, y)), Seg::Line(pt(x + w, y + h)), Seg::Line(pt(x, y + h))]);
                }
                segs.push(Seg::Close);
            }
            "circle" | "ellipse" => {
                let (cx, cy) = (geom_length_in(spec, "cx", rw, font_size).unwrap_or(0.0), geom_length_in(spec, "cy", rh, font_size).unwrap_or(0.0));
                let (rx, ry) = if name == "circle" {
                    let r = non_neg_length_in(spec, "r", diag, font_size)?;
                    (r, r)
                } else {
                    let rx = non_neg_length_in(spec, "rx", rw, font_size);
                    let ry = non_neg_length_in(spec, "ry", rh, font_size);
                    (rx.or(ry)?, ry.or(rx)?)
                };
                if rx <= 0.0 || ry <= 0.0 {
                    return None;
                }
                segs.push(Seg::Move(pt(cx + rx, cy)));
                geom::arc(&mut segs, pt(cx + rx, cy), rx, ry, 0.0, false, true, pt(cx - rx, cy));
                geom::arc(&mut segs, pt(cx - rx, cy), rx, ry, 0.0, false, true, pt(cx + rx, cy));
                segs.push(Seg::Close);
            }
            "line" => {
                let p = |a: &str, b: &str| pt(num(a, rw).unwrap_or(0.0), num(b, rh).unwrap_or(0.0));
                segs.push(Seg::Move(p("x1", "y1")));
                segs.push(Seg::Line(p("x2", "y2")));
            }
            _ => return None,
        }
        Some(std::rc::Rc::new(segs))
    }

    /// Fill, stroke and (with `markers` set to the depth) mark a shape, in
    /// `paint-order`.
    fn draw(&mut self, segs: &[Seg], style: &Style, ctm: Transform, path_length: Option<f32>, markers: Option<usize>) {
        let scale = ctm.scale_factor();
        let tolerance = 0.2 / scale;
        let Some(lines) = self.flatten(segs, tolerance) else { return };
        if lines.is_empty() {
            return;
        }
        // The bounding box in user units, for objectBoundingBox gradients.
        let mut bbox = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
        for p in lines.iter().flat_map(|l| &l.points) {
            bbox = [bbox[0].min(p.x), bbox[1].min(p.y), bbox[2].max(p.x), bbox[3].max(p.y)];
        }
        if self.clip_mode {
            // Clip paths take the raw geometry, filled with clip-rule.
            self.fill(PolyList::Polylines(&lines), style.clip_rule, &Paint::Color(Color::rgb(255, 255, 255)), 1.0, style, ctm, ctm, bbox);
            return;
        }
        for part in style.paint_order {
            match part {
                0 => self.fill_shape(&lines, style, ctm, bbox),
                1 => self.stroke_shape(&lines, style, ctm, bbox, path_length),
                _ => {
                    if let Some(depth) = markers.filter(|_| style.markers.iter().any(Option::is_some)) {
                        self.markers(segs, style, ctm, bbox, depth);
                    }
                }
            }
        }
    }

    fn resolve_paint_with_space(&self, paint: &Paint, style: &Style, ctm: Transform, bbox: [f32; 4]) -> (Paint, Transform, [f32; 4]) {
        let resolve_color = |p: &Paint| -> Paint {
            match p {
                Paint::CurrentColor => Paint::Color(style.color),
                Paint::Url(id, Fallback::CurrentColor) => Paint::Url(id.clone(), Fallback::Color(style.color)),
                other => other.clone(),
            }
        };
        match paint {
            Paint::ContextFill => match self.paint_contexts.last() {
                Some(c) => (resolve_color(&c.fill), c.fill_ctm, c.fill_bbox),
                None => (Paint::None, ctm, bbox),
            },
            Paint::ContextStroke => match self.paint_contexts.last() {
                Some(c) => (resolve_color(&c.stroke), c.stroke_ctm, c.stroke_bbox),
                None => (Paint::None, ctm, bbox),
            },
            other => (resolve_color(other), ctm, bbox),
        }
    }

    fn resolve_opacity(&self, op: PaintOpacity) -> f32 {
        match op {
            PaintOpacity::Value(v) => v,
            PaintOpacity::ContextFill => self.paint_contexts.last().map_or(1.0, |c| c.fill_opacity),
            PaintOpacity::ContextStroke => self.paint_contexts.last().map_or(1.0, |c| c.stroke_opacity),
        }
    }

    fn fill_shape(&mut self, lines: &[Polyline], style: &Style, ctm: Transform, bbox: [f32; 4]) {
        let (paint, paint_ctm, paint_bbox) = self.resolve_paint_with_space(&style.fill, style, ctm, bbox);
        let alpha = self.resolve_opacity(style.fill_opacity);
        if paint != Paint::None && alpha > 0.0 {
            self.fill(PolyList::Polylines(lines), style.fill_rule, &paint, alpha, style, ctm, paint_ctm, paint_bbox);
        }
    }

    fn stroke_shape(&mut self, lines: &[Polyline], style: &Style, ctm: Transform, bbox: [f32; 4], path_length: Option<f32>) {
        let (paint, paint_ctm, paint_bbox) = self.resolve_paint_with_space(&style.stroke, style, ctm, bbox);
        let alpha = self.resolve_opacity(style.stroke_opacity);
        if paint == Paint::None || alpha <= 0.0 || style.stroke_width <= 0.0 {
            return;
        }
        // A non-scaling stroke is laid out in device space, then mapped back.
        let back = if style.non_scaling_stroke { ctm.invert() } else { None };
        let device: Vec<Polyline>;
        let (lines, tolerance) = match back {
            Some(_) => {
                device = lines.iter().map(|l| Polyline { points: l.points.iter().map(|&p| ctm.apply(p)).collect(), closed: l.closed }).collect();
                (&device[..], 0.2)
            }
            None => (lines, 0.2 / ctm.scale_factor()),
        };
        let st = StrokeStyle { width: style.stroke_width, join: style.join, cap: style.cap, miter_limit: style.miter_limit };
        let mut pts = Vec::new();
        let mut ends = Vec::new();
        if style.dashes.is_empty() || path_length == Some(0.0) {
            geom::stroke_into(lines, &st, tolerance, &mut pts, &mut ends);
        } else {
            // `pathLength` rescales dash lengths to the author's idea of the length.
            let k = path_length.filter(|l| *l > 0.0).map(|l| geom::length(lines) / l).unwrap_or(1.0);
            let dashes: Vec<f32> = style.dashes.iter().map(|d| d * k).collect();
            let dashed = geom::dash(lines, &dashes, style.dash_offset * k);
            geom::stroke_into(&dashed, &st, tolerance, &mut pts, &mut ends);
        }
        if let Some(back) = back {
            for p in &mut pts {
                *p = back.apply(*p);
            }
        }
        self.fill(PolyList::Flat(&pts, &ends), FillRule::NonZero, &paint, alpha, style, ctm, paint_ctm, paint_bbox);
    }

    #[allow(clippy::too_many_arguments)]
    fn fill(&mut self, polys: PolyList<'_>, rule: FillRule, paint: &Paint, alpha: f32, style: &Style, ctm: Transform, paint_ctm: Transform, paint_bbox: [f32; 4]) {
        if matches!(paint, Paint::None | Paint::ContextFill | Paint::ContextStroke) {
            return;
        }
        // Copying, transforming and rasterizing the outline, point by point.
        let total_pts: usize = match polys {
            PolyList::Polylines(ls) => ls.iter().map(|l| l.points.len()).sum(),
            PolyList::Flat(pts, _) => pts.len(),
        };
        if !self.spend(total_pts as u64 / POINTS_PER_UNIT) {
            return;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        let mut accum = |p: Point| {
            let q = ctm.apply(p);
            x0 = x0.min(q.x);
            y0 = y0.min(q.y);
            x1 = x1.max(q.x);
            y1 = y1.max(q.y);
        };
        match polys {
            PolyList::Polylines(ls) => {
                for l in ls {
                    for &p in &l.points {
                        accum(p);
                    }
                }
            }
            PolyList::Flat(pts, _) => {
                for &p in pts {
                    accum(p);
                }
            }
        }
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
            return;
        }
        let left = (x0.floor().max(0.0) as usize).min(self.width);
        let top = (y0.floor().max(0.0) as usize).min(self.height);
        let right = (x1.ceil().max(0.0) as usize).min(self.width);
        let bottom = (y1.ceil().max(0.0) as usize).min(self.height);
        if right <= left || bottom <= top {
            return;
        }
        let (mw, mh) = (right - left, bottom - top);
        if !self.spend_pixels(mw * mh) {
            return;
        }
        let solid = |c: Color| {
            let a = c.a as f32 / 255.0 * alpha;
            [c.r as f32 / 255.0 * a, c.g as f32 / 255.0 * a, c.b as f32 / 255.0 * a, a]
        };
        enum Source {
            Solid([f32; 4]),
            Gradient(std::rc::Rc<Gradient>, Transform),
            Pattern(Tile),
        }
        let fallback_source = |fallback: &Fallback| -> Option<Source> {
            match fallback {
                Fallback::None | Fallback::Transparent => None,
                Fallback::CurrentColor => Some(Source::Solid(solid(style.color))),
                Fallback::Color(c) => Some(Source::Solid(solid(*c))),
            }
        };
        // Resolve the paint source BEFORE using `self.mask`, since `self.pattern()`
        // recursively renders into `self` and reuses `self.mask`.
        let source = match paint {
            Paint::None | Paint::ContextFill | Paint::ContextStroke => return,
            Paint::Color(c) => Source::Solid(solid(*c)),
            Paint::CurrentColor => Source::Solid(solid(style.color)),
            Paint::Url(id, fallback) if self.id_node(id).is_some_and(|n| self.doc.element(n).is_some_and(|e| e.name == "pattern")) => {
                match self.pattern(id, paint_ctm, paint_bbox) {
                    Some(tile) => Source::Pattern(tile),
                    // An empty, non-invertible or invalid pattern falls back to the fallback paint.
                    None => match fallback_source(fallback) {
                        Some(src) => src,
                        None => return,
                    },
                }
            }
            Paint::Url(id, fallback) => match self.gradient(id, style.color) {
                GradientResult::Ok(g) => {
                    // Device pixel to gradient space.
                    let Some(inv) = paint_ctm.invert() else { return };
                    let Some(inv_gt) = g.transform.invert() else { return };
                    let units = if g.bbox_units {
                        let (w, h) = ((paint_bbox[2] - paint_bbox[0]).max(1e-6), (paint_bbox[3] - paint_bbox[1]).max(1e-6));
                        Transform::scale(1.0 / w, 1.0 / h).then(Transform::translate(-paint_bbox[0], -paint_bbox[1]))
                    } else {
                        Transform::IDENTITY
                    };
                    let to_gradient = inv_gt.then(units).then(inv);
                    Source::Gradient(g, to_gradient)
                }
                GradientResult::EmptyStops => return,
                GradientResult::Invalid => match fallback_source(fallback) {
                    Some(src) => src,
                    None => return,
                },
            },
        };
        self.mask.reset(mw, mh);
        let offset = pt(left as f32, top as f32);
        match polys {
            PolyList::Polylines(ls) => {
                for l in ls {
                    self.mask.polygon_transformed(&l.points, ctm, offset);
                }
            }
            PolyList::Flat(pts, ends) => {
                let mut start = 0;
                for &end in ends {
                    self.mask.polygon_transformed(&pts[start..end], ctm, offset);
                    start = end;
                }
            }
        }
        self.mark([left, top, right, bottom]);
        let width = self.width;
        let layer = self.layers.last_mut().unwrap();
        match (&source, rule) {
            (&Source::Solid(c), FillRule::NonZero) => {
                for my in 0..mh {
                    if let Some((x0, x1)) = self.mask.row_span(my) {
                        let acc = self.mask.row_acc(my);
                        let row_off = (top + my) * width + left;
                        let mut sum = 0.0f32;
                        for mx in x0..x1 {
                            sum += acc[mx];
                            let cov = sum.abs().min(1.0);
                            if cov <= 0.0 {
                                continue;
                            }
                            let s0 = c[0] * cov;
                            let s1 = c[1] * cov;
                            let s2 = c[2] * cov;
                            let s3 = c[3] * cov;
                            let d = &mut layer[row_off + mx];
                            let inv_a = 1.0 - s3;
                            d[0] = s0 + d[0] * inv_a;
                            d[1] = s1 + d[1] * inv_a;
                            d[2] = s2 + d[2] * inv_a;
                            d[3] = s3 + d[3] * inv_a;
                        }
                        self.mask.clear_row(my);
                    }
                }
            }
            (Source::Gradient(g, to), FillRule::NonZero)
                if g.linear && !g.linear_rgb && g.spread == Spread::Pad && g.stops.len() == 2 =>
            {
                let a_pt = pt(g.coords[0], g.coords[1]);
                let d_pt = pt(g.coords[2], g.coords[3]) - a_pt;
                let l2 = d_pt.dot(d_pt);
                let (s0, s1) = (g.stops[0].0, g.stops[1].0);
                let c0 = g.stops[0].1.map(|v| v * alpha);
                let c1 = g.stops[1].1.map(|v| v * alpha);
                let dc = [c1[0] - c0[0], c1[1] - c0[1], c1[2] - c0[2], c1[3] - c0[3]];
                let inv_span = if s1 - s0 > 1e-6 { 1.0 / (s1 - s0) } else { 0.0 };
                let dp_dx = pt(to.0[0], to.0[1]);
                let dt_dx = if l2 < 1e-12 { 0.0 } else { dp_dx.dot(d_pt) / l2 };
                for my in 0..mh {
                    if let Some((x0, x1)) = self.mask.row_span(my) {
                        let acc = self.mask.row_acc(my);
                        let py = top + my;
                        let row_off = py * width + left;
                        let mut t = if l2 < 1e-12 {
                            1.0
                        } else {
                            let p0 = to.apply(pt((left + x0) as f32 + 0.5, py as f32 + 0.5));
                            (p0 - a_pt).dot(d_pt) / l2
                        };
                        let mut sum = 0.0f32;
                        for mx in x0..x1 {
                            sum += acc[mx];
                            let cov = sum.abs().min(1.0);
                            if cov > 0.0 {
                                let src = if t.is_nan() || t <= s0 {
                                    c0
                                } else if t >= s1 || inv_span == 0.0 {
                                    c1
                                } else {
                                    let f = (t - s0) * inv_span;
                                    [c0[0] + dc[0] * f, c0[1] + dc[1] * f, c0[2] + dc[2] * f, c0[3] + dc[3] * f]
                                };
                                let s0c = src[0] * cov;
                                let s1c = src[1] * cov;
                                let s2c = src[2] * cov;
                                let s3c = src[3] * cov;
                                let d = &mut layer[row_off + mx];
                                let inv_a = 1.0 - s3c;
                                d[0] = s0c + d[0] * inv_a;
                                d[1] = s1c + d[1] * inv_a;
                                d[2] = s2c + d[2] * inv_a;
                                d[3] = s3c + d[3] * inv_a;
                            }
                            t += dt_dx;
                        }
                        self.mask.clear_row(my);
                    }
                }
            }
            _ => {
                for my in 0..mh {
                    if let Some((x0, x1)) = self.mask.row_span(my) {
                        let acc = self.mask.row_acc(my);
                        let py = top + my;
                        let row_off = py * width + left;
                        let mut sum = 0.0f32;
                        for mx in x0..x1 {
                            sum += acc[mx];
                            let w = sum.abs();
                            let cov = match rule {
                                FillRule::NonZero => w.min(1.0),
                                FillRule::EvenOdd => {
                                    if w <= 1.0 {
                                        w
                                    } else if w <= 2.0 {
                                        2.0 - w
                                    } else {
                                        let r = w - 2.0 * (w * 0.5).floor();
                                        if r > 1.0 { 2.0 - r } else { r }
                                    }
                                }
                            };
                            if cov <= 0.0 {
                                continue;
                            }
                            let src = match &source {
                                Source::Solid(c) => *c,
                                Source::Gradient(g, to) => {
                                    let px = left + mx;
                                    let p = to.apply(pt(px as f32 + 0.5, py as f32 + 0.5));
                                    sample(g, p).map(|v| v * alpha)
                                }
                                Source::Pattern(tile) => {
                                    let px = left + mx;
                                    tile.sample(pt(px as f32 + 0.5, py as f32 + 0.5)).map(|v| v * alpha)
                                }
                            };
                            let s = src.map(|v| v * cov);
                            let d = &mut layer[row_off + mx];
                            let inv_a = 1.0 - s[3];
                            d[0] = s[0] + d[0] * inv_a;
                            d[1] = s[1] + d[1] * inv_a;
                            d[2] = s[2] + d[2] * inv_a;
                            d[3] = s[3] + d[3] * inv_a;
                        }
                        self.mask.clear_row(my);
                    }
                }
            }
        }
    }

    /// Whether `node` lies inside a `<text>`/`<tspan>`/`<textPath>` context
    /// where paint servers are not part of the rendering tree.
    fn in_text_context(&self, node: NodeId) -> bool {
        let mut cur = self.doc.parent(node);
        while let Some(n) = cur {
            if self.doc.element(n).is_some_and(|e| matches!(e.name.as_str(), "text" | "tspan" | "textPath")) {
                return true;
            }
            cur = self.doc.parent(n);
        }
        false
    }

    /// Render one tile of a `<pattern>` for an element drawn with `ctm`
    /// whose bounding box is `bbox` (SVG 2, 14.3 "Patterns"). Attributes and
    /// contents come through `href` like gradients'.
    fn pattern(&mut self, id: &str, ctm: Transform, bbox: [f32; 4]) -> Option<Tile> {
        let mut chain = Vec::new();
        let mut node = self.id_node(id)?;
        if self.in_text_context(node) {
            return None;
        }
        loop {
            chain.push(node);
            let href = attr(self.doc, node, "href").or(attr(self.doc, node, "xlink:href"));
            match href.and_then(|h| h.trim().strip_prefix('#')).and_then(|h| self.id_node(&decode_fragment(h))) {
                Some(next) if chain.len() < 32 && !chain.contains(&next) && !self.in_text_context(next) && self.doc.element(next).is_some_and(|e| e.name == "pattern") => node = next,
                _ => break,
            }
        }
        if self.active.contains(&chain[0]) || self.active.len() > 16 {
            return None;
        }
        let get = |name: &str| chain.iter().find_map(|&n| attr(self.doc, n, name));
        let (bx, by, bw, bh) = (bbox[0], bbox[1], bbox[2] - bbox[0], bbox[3] - bbox[1]);
        let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        let bbox_units = get("patternUnits") != Some("userSpaceOnUse");
        let region = |name: &str, horizontal: bool| -> f32 {
            let v = get(name);
            if bbox_units {
                let f = v.and_then(|v| length(v, 1.0)).unwrap_or(0.0);
                if horizontal { bx + f * bw } else { by + f * bh }
            } else {
                v.and_then(|v| length(v, if horizontal { rw } else { rh })).unwrap_or(0.0)
            }
        };
        let (x, y) = (region("x", true), region("y", false));
        let (mut w, mut h) = (region("width", true), region("height", false));
        if bbox_units {
            (w, h) = (w - bx, h - by);
        }
        if !(w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite()) {
            return None;
        }
        let pattern_transform = chain
            .iter()
            .find_map(|&n| {
                self.specified(n)
                    .get("transform")
                    .and_then(|v| geom::parse_transform_opt(v))
                    .or_else(|| attr(self.doc, n, "patternTransform").and_then(geom::parse_transform_opt))
            })
            .unwrap_or(Transform::IDENTITY);
        let m = ctm.then(pattern_transform);
        let to_pattern = m.invert()?;
        // Tile resolution: the device scale, whole pixels so tiles meet seamlessly.
        // Each axis at its own scale, so a stretched tile keeps sharp edges.
        let [a, b, c, d, ..] = m.0;
        let (scale_x, scale_y) = (a.hypot(b).max(1e-6), c.hypot(d).max(1e-6));
        let tw = ((w * scale_x).ceil() as usize).clamp(1, 2048);
        let th = ((h * scale_y).ceil() as usize).clamp(1, 2048);
        let (sx, sy) = (tw as f32 / w, th as f32 / h);
        // Contents, relative to the tile's top-left corner.
        let content = if let Some(view) = get("viewBox").map(geom::numbers).filter(|v| v.len() == 4 && v[2] > 0.0 && v[3] > 0.0) {
            fit([view[0], view[1], view[2], view[3]], w, h, get("preserveAspectRatio"))
        } else if get("patternContentUnits") == Some("objectBoundingBox") {
            Transform::scale(bw, bh)
        } else {
            Transform::translate(-x, -y)
        };
        let holder = chain.iter().copied().find(|&n| self.doc.children(n).iter().any(|&c| self.doc.element(c).is_some()))?;
        let spec = self.specified(chain[0]);
        let style = self.compute(&spec, &Style::default());
        // Draw into an offscreen layer of the tile's size.
        let saved = (self.width, self.height, self.clip_mode);
        (self.width, self.height, self.clip_mode) = (tw, th, false);
        if !self.push_layer() {
            (self.width, self.height, self.clip_mode) = saved;
            return None;
        }
        self.offscreen += 1;
        self.active.push(chain[0]);
        self.viewports.push((w, h));
        // The tile's contents nest below the element being painted, so
        // patterns painting patterns cannot restart the depth limit.
        let depth = self.depth + 8;
        self.children(holder, &style, Transform::scale(sx, sy).then(content), depth);
        self.viewports.pop();
        self.active.pop();
        let (pixels, _) = self.pop_layer();
        self.offscreen -= 1;
        (self.width, self.height, self.clip_mode) = saved;
        let to_tile = Transform::scale(sx, sy).then(Transform::translate(-x, -y)).then(to_pattern);
        Some(Tile { pixels, width: tw, height: th, to_tile })
    }

    /// Whether a gradient's `color-interpolation` resolves to `linearRGB`
    /// (inherited from its DOM ancestors, defaulting to `sRGB`).
    fn gradient_linear_rgb(&self, node: NodeId) -> bool {
        let mut cur = Some(node);
        while let Some(n) = cur {
            let spec = self.specified(n);
            if let Some(v) = spec.get("color-interpolation").map(|s| s.trim()) {
                if !v.is_empty() && !v.eq_ignore_ascii_case("inherit") {
                    return v.eq_ignore_ascii_case("linearrgb");
                }
            }
            cur = self.doc.parent(n);
        }
        false
    }

    /// A `<linearGradient>` or `<radialGradient>`, following `href` for
    /// attributes and stops it does not have itself.
    fn gradient(&self, id: &str, current: Color) -> GradientResult {
        let Some(start_node) = self.id_node(id) else { return GradientResult::Invalid };
        let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        let cache_key = (start_node, [current.r, current.g, current.b, current.a], rw.to_bits(), rh.to_bits());
        if let Some(cached) = self.gradients.borrow().get(&cache_key) {
            return cached.clone();
        }
        let mut chain = Vec::new();
        let mut node = start_node;
        let is_gradient = |n: NodeId| self.doc.element(n).is_some_and(|e| matches!(e.name.as_str(), "linearGradient" | "radialGradient"));
        if !is_gradient(node) || self.in_text_context(node) {
            return GradientResult::Invalid;
        }
        loop {
            chain.push(node);
            let href = attr(self.doc, node, "href").or(attr(self.doc, node, "xlink:href"));
            match href.and_then(|h| h.trim().strip_prefix('#')).and_then(|h| self.id_node(&decode_fragment(h))) {
                Some(next) if chain.len() < 32 && !chain.contains(&next) && !self.in_text_context(next) && is_gradient(next) => node = next,
                _ => break,
            }
        }
        let first = chain[0];
        let Some(kind) = self.doc.element(first).map(|e| e.name.clone()) else { return GradientResult::Invalid };
        let linear = kind == "linearGradient";
        let bbox_units = chain
            .iter()
            .find_map(|&n| {
                attr(self.doc, n, "gradientUnits").and_then(|v| match v.trim() {
                    "userSpaceOnUse" => Some(false),
                    "objectBoundingBox" => Some(true),
                    _ => None,
                })
            })
            .unwrap_or(true);
        let len_filtered = |name: &str, default: f32, reference: f32, non_neg: bool| {
            chain
                .iter()
                .copied()
                .filter(|&n| self.doc.element(n).is_some_and(|e| e.name == kind))
                .find_map(|n| {
                    let v = attr(self.doc, n, name)?.trim();
                    if v.is_empty() {
                        return None;
                    }
                    let val = if bbox_units { length(v, 1.0)? } else { length(v, reference)? };
                    if non_neg && val < 0.0 { None } else { Some(val) }
                })
                .unwrap_or(default)
        };
        let len = |name: &str, default: f32, reference: f32| len_filtered(name, default, reference, false);
        let coords = if linear {
            [len("x1", 0.0, rw), len("y1", 0.0, rh), len("x2", if bbox_units { 1.0 } else { rw }, rw), len("y2", 0.0, rh), 0.0, 0.0]
        } else {
            let half = if bbox_units { 0.5 } else { 0.5 * rw };
            let (cx, cy) = (len("cx", half, rw), len("cy", if bbox_units { 0.5 } else { 0.5 * rh }, rh));
            let r = len_filtered("r", if bbox_units { 0.5 } else { self.reference() / 2.0 }, self.reference(), true);
            // The focal point defaults to the centre; negative fr is invalid and ignored.
            let fr = len_filtered("fr", 0.0, self.reference(), true);
            [cx, cy, r, len("fx", cx, rw), len("fy", cy, rh), fr]
        };
        let transform = chain
            .iter()
            .find_map(|&n| {
                self.specified(n)
                    .get("transform")
                    .and_then(|v| geom::parse_transform_opt(v))
                    .or_else(|| attr(self.doc, n, "gradientTransform").and_then(geom::parse_transform_opt))
            })
            .unwrap_or(Transform::IDENTITY);
        if transform.invert().is_none() {
            return GradientResult::Invalid;
        }
        let spread = chain
            .iter()
            .find_map(|&n| {
                attr(self.doc, n, "spreadMethod").and_then(|v| match v.trim() {
                    "reflect" => Some(Spread::Reflect),
                    "repeat" => Some(Spread::Repeat),
                    "pad" => Some(Spread::Pad),
                    _ => None,
                })
            })
            .unwrap_or(Spread::Pad);
        let linear_rgb = self.gradient_linear_rgb(first);
        // Stops come from the first gradient in the chain that has any.
        let Some(holder) = chain.iter().copied().find(|&n| self.doc.children(n).iter().any(|&c| self.doc.element(c).is_some_and(|e| e.name == "stop"))) else {
            return GradientResult::EmptyStops;
        };
        let grad_color = self.specified(holder).get("color").and_then(|v| color_of(v, current)).unwrap_or(current);
        let mut stops = Vec::new();
        let mut last = 0.0f32;
        for &c in self.doc.children(holder) {
            if self.doc.element(c).is_none_or(|e| e.name != "stop") {
                continue;
            }
            let spec = self.specified(c);
            let stop_cur = spec.get("color").and_then(|v| color_of(v, grad_color)).unwrap_or(grad_color);
            let offset = attr(self.doc, c, "offset").and_then(opacity).unwrap_or(0.0).max(last);
            last = offset;
            let color = spec.get("stop-color").and_then(|v| color_of(v, stop_cur)).unwrap_or(Color::BLACK);
            let a = color.a as f32 / 255.0 * spec.get("stop-opacity").and_then(|v| opacity(v)).unwrap_or(1.0);
            let (r, g, b) = (color.r as f32 / 255.0, color.g as f32 / 255.0, color.b as f32 / 255.0);
            let (r, g, b) = if linear_rgb { (filter::to_linear(r), filter::to_linear(g), filter::to_linear(b)) } else { (r, g, b) };
            stops.push((offset, [r * a, g * a, b * a, a]));
        }
        if stops.is_empty() {
            return GradientResult::EmptyStops;
        }
        let result = GradientResult::Ok(std::rc::Rc::new(Gradient { linear, coords, bbox_units, transform, stops, spread, linear_rgb }));
        // Cache gradients that don't reference CSS custom properties (which
        // could vary per `<use>` host).
        let has_var = self.vars.is_some()
            && chain.iter().copied().chain(self.doc.children(holder).iter().copied()).any(|n| {
                self.doc.element(n).is_some_and(|e| e.attrs.iter().any(|a| a.value.contains("var(")))
            });
        if !has_var {
            self.gradients.borrow_mut().insert(cache_key, result.clone());
        }
        result
    }
}

#[derive(Clone)]
enum GradientResult {
    Ok(std::rc::Rc<Gradient>),
    EmptyStops,
    Invalid,
}

/// A gradient's premultiplied colour at a point in gradient space.
fn sample(g: &Gradient, p: Point) -> [f32; 4] {
    let mut t = if g.linear {
        let (a, b) = (pt(g.coords[0], g.coords[1]), pt(g.coords[2], g.coords[3]));
        let d = b - a;
        let l2 = d.dot(d);
        if l2 < 1e-12 { 1.0 } else { (p - a).dot(d) / l2 }
    } else {
        match radial_t(g.coords, p) {
            Some(t) => t,
            None => return [0.0; 4],
        }
    };
    match g.spread {
        Spread::Pad => {}
        Spread::Repeat => t = t.rem_euclid(1.0),
        Spread::Reflect => {
            t = t.rem_euclid(2.0);
            if t > 1.0 {
                t = 2.0 - t;
            }
        }
    }
    let stops = &g.stops;
    // Huge coordinates can make `t` NaN: that is the first stop's colour,
    // and a single stop has nothing to blend with.
    let c = if t.is_nan() || stops.len() < 2 || t <= stops[0].0 {
        stops[0].1
    } else if t >= stops[stops.len() - 1].0 {
        stops[stops.len() - 1].1
    } else {
        let i = stops.windows(2).position(|w| t >= w[0].0 && t <= w[1].0).unwrap_or(0);
        let (a, b) = (stops[i], stops[i + 1]);
        let f = if b.0 - a.0 > 1e-6 { (t - a.0) / (b.0 - a.0) } else { 1.0 };
        [0, 1, 2, 3].map(|k| a.1[k] + (b.1[k] - a.1[k]) * f)
    };
    if g.linear_rgb {
        let a = c[3];
        if a > 0.0 {
            [
                filter::to_srgb((c[0] / a).clamp(0.0, 1.0)) * a,
                filter::to_srgb((c[1] / a).clamp(0.0, 1.0)) * a,
                filter::to_srgb((c[2] / a).clamp(0.0, 1.0)) * a,
                a,
            ]
        } else {
            [0.0; 4]
        }
    } else {
        c
    }
}

/// Where `p` falls in a two-point conical gradient: the largest `t` for
/// which `p` lies on the circle interpolated between the focal circle (at
/// t = 0) and the end circle (t = 1), keeping a non-negative radius
/// (SVG 2, 14.2.3; Canvas `createRadialGradient`).
fn radial_t(c: [f32; 6], p: Point) -> Option<f32> {
    let [cx, cy, r, fx, fy, fr] = c;
    let (center, focus) = (pt(cx, cy), pt(fx, fy));
    // SVG 2 §14.2.3: zero end radius or fully overlapping start/end circles
    // paint as a solid fill of the last stop colour.
    if r <= 0.0 || ((center - focus).len() < 1e-6 && (r - fr).abs() < 1e-6) {
        return Some(1.0);
    }
    if (center - focus).len() < 1e-6 && fr <= 0.0 {
        return Some((p - center).len() / r);
    }
    let cd = center - focus;
    let pd = p - focus;
    let dr = r - fr;
    let a = cd.dot(cd) - dr * dr;
    let b = pd.dot(cd) + fr * dr;
    let c0 = pd.dot(pd) - fr * fr;
    let ok = |t: f32| fr + dr * t >= 0.0;
    if a.abs() < 1e-6 {
        if b.abs() < 1e-9 {
            return None;
        }
        let t = c0 / (2.0 * b);
        return ok(t).then_some(t);
    }
    let disc = b * b - a * c0;
    if disc < 0.0 {
        return None;
    }
    let s = disc.sqrt();
    let (t1, t2) = ((b + s) / a, (b - s) / a);
    let (hi, lo) = if t1 > t2 { (t1, t2) } else { (t2, t1) };
    if ok(hi) {
        Some(hi)
    } else if ok(lo) {
        Some(lo)
    } else {
        None
    }
}

/// A path vertex for markers: where it is and which way the path runs
/// there, in degrees.
struct Vertex {
    point: Point,
    angle: f32,
}

/// Propagate non-zero incoming/outgoing directions across zero-length segments
/// within a single subpath (SVG 2, 13.7.2).
fn resolve_subpath_zeros(sub: &mut [(Point, Option<Point>, Option<Point>)]) {
    if sub.len() < 2 {
        return;
    }
    let mut last_in: Option<Point> = None;
    for v in sub.iter_mut() {
        if v.1.is_some() {
            last_in = v.1;
        } else if last_in.is_some() {
            v.1 = last_in;
        }
    }
    let mut next_out: Option<Point> = None;
    for v in sub.iter_mut().rev() {
        if v.2.is_some() {
            next_out = v.2;
        } else if next_out.is_some() {
            v.2 = next_out;
        }
    }
}

/// The vertices of a path with their marker orientation: the bisector of
/// the incoming and outgoing directions (SVG 2, 13.7.2 "path direction").
fn vertices(segs: &[Seg]) -> Vec<Vertex> {
    // Each vertex with the directions in and out of it.
    let mut list: Vec<(Point, Option<Point>, Option<Point>)> = Vec::new();
    let (mut cur, mut start, mut start_index) = (pt(0.0, 0.0), pt(0.0, 0.0), 0);
    let mut closed = false;
    let mut in_arc = false;
    let nonzero = |ds: &[Point]| ds.iter().copied().find(|d| d.len() > 1e-6);
    for seg in segs {
        if let Seg::ArcSub(c1, c2, p) = *seg {
            if list.is_empty() || closed {
                list.push((start, None, None));
                start_index = list.len() - 1;
                closed = false;
            }
            if !in_arc {
                let d_in = nonzero(&[c1 - cur, c2 - cur, p - cur]);
                if let Some(last) = list.last_mut() {
                    last.2 = d_in;
                }
                in_arc = true;
            }
            cur = p;
            continue;
        }
        let (end, d_in, d_out) = match *seg {
            Seg::Move(p) => {
                in_arc = false;
                if !closed && start_index < list.len() {
                    resolve_subpath_zeros(&mut list[start_index..]);
                }
                list.push((p, None, None));
                (cur, start, start_index, closed) = (p, p, list.len() - 1, false);
                continue;
            }
            Seg::Close => {
                in_arc = false;
                if list.is_empty() || closed {
                    // Consecutive `Z` commands form implicit zero-length subpaths at `start`.
                    list.push((start, None, None));
                    start_index = list.len() - 1;
                }
                let d = nonzero(&[start - cur]);
                if let Some(d) = d {
                    if let Some(last) = list.last_mut() {
                        last.2 = Some(d);
                    }
                }
                list.push((start, d, None));
                resolve_subpath_zeros(&mut list[start_index..]);
                // The closing vertex joins the subpath's end and start.
                let first_out = list.get(start_index).and_then(|v| v.2);
                let last_in = list.last().and_then(|v| v.1);
                if let Some(last) = list.last_mut() {
                    last.2 = first_out;
                }
                if let Some(first) = list.get_mut(start_index) {
                    first.1 = last_in;
                }
                resolve_subpath_zeros(&mut list[start_index..]);
                cur = start;
                closed = true;
                continue;
            }
            Seg::Line(p) => {
                let d = nonzero(&[p - cur]);
                (p, d, d)
            }
            Seg::Quad(c, p) => (p, nonzero(&[c - cur, p - cur]), nonzero(&[p - c, p - cur])),
            Seg::Cubic(c1, c2, p) => (p, nonzero(&[c1 - cur, c2 - cur, p - cur]), nonzero(&[p - c2, p - c1, p - cur])),
            Seg::ArcSub(..) => unreachable!(),
        };
        if list.is_empty() || closed {
            // Drawing after a close (or with no moveto) starts at the subpath start.
            list.push((start, None, None));
            start_index = list.len() - 1;
            closed = false;
        }
        if !in_arc {
            if let Some(last) = list.last_mut() {
                last.2 = d_in;
            }
        }
        in_arc = false;
        list.push((end, d_out, None));
        cur = end;
    }
    if !closed && start_index < list.len() {
        resolve_subpath_zeros(&mut list[start_index..]);
    }
    let angle = |d: Point| d.y.atan2(d.x).to_degrees();
    list.into_iter()
        .map(|(point, d_in, d_out)| {
            let angle = match (d_in, d_out) {
                (Some(a), Some(b)) => {
                    let ua = a * (1.0 / a.len());
                    let ub = b * (1.0 / b.len());
                    let sum = ua + ub;
                    if sum.len() > 1e-6 {
                        angle(sum)
                    } else {
                        // SVG 2 §13.7.3: exact 180-degree reversal bisector is incoming angle - 90°.
                        angle(a) - 90.0
                    }
                }
                (Some(a), None) | (None, Some(a)) => angle(a),
                (None, None) => 0.0,
            };
            Vertex { point, angle }
        })
        .collect()
}

/// Unused outside tests, but handy: polylines of a path.
#[allow(dead_code)]
fn outline(d: &str) -> Vec<Polyline> {
    geom::flatten(&geom::parse_path(d), 0.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(img: &Image, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * img.width + x) * 4) as usize;
        [img.rgba[i], img.rgba[i + 1], img.rgba[i + 2], img.rgba[i + 3]]
    }

    #[test]
    fn shapes_fills_and_strokes() {
        let svg = Svg::parse(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50" viewBox="0 0 200 100">
                 <style>.blue { fill: #00f }</style>
                 <rect x="0" y="0" width="100" height="100" fill="red"/>
                 <circle class="blue" cx="150" cy="50" r="40"/>
                 <path d="M100 90 H200" stroke="lime" stroke-width="20"/>
               </svg>"##,
        )
        .unwrap();
        assert_eq!(svg.natural_size(), (100.0, 50.0));
        let img = svg.render(100, 50);
        assert_eq!(pixel(&img, 25, 20), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 75, 20), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 75, 47), [0, 255, 0, 255]);
        assert_eq!(pixel(&img, 55, 2)[3], 0, "outside the circle");
    }

    #[test]
    fn use_symbols_transforms_gradients_and_opacity() {
        let svg = Svg::parse(
            r##"<svg viewBox="0 0 10 10" width="10" height="10">
                 <defs>
                   <symbol id="sq" viewBox="0 0 1 1"><rect width="1" height="1"/></symbol>
                   <linearGradient id="g"><stop offset="0" stop-color="#000"/><stop offset="1" stop-color="#fff"/></linearGradient>
                 </defs>
                 <use href="#sq" x="0" y="0" width="5" height="5" fill="#0f0"/>
                 <rect transform="translate(5 0)" width="5" height="5" fill="url(#g)"/>
                 <g opacity="0.5"><rect y="5" width="10" height="5" fill="#00f"/></g>
               </svg>"##,
        )
        .unwrap();
        let img = svg.render(10, 10);
        assert_eq!(pixel(&img, 2, 2), [0, 255, 0, 255]);
        let (left, right) = (pixel(&img, 5, 2), pixel(&img, 9, 2));
        assert!(left[0] < 40 && right[0] > 200, "{left:?} {right:?}");
        assert_eq!(pixel(&img, 5, 7), [0, 0, 255, 128]);
    }

    fn render_str(s: &str, w: u32, h: u32) -> Image {
        Svg::parse(s).unwrap().render(w, h)
    }

    #[test]
    fn nested_svg_images_share_the_budget() {
        // An image that uses up a whole budget (`<use>` fan-out), drawn 30
        // times: once out of the outer render's budget, not 30 fresh ones.
        let mut inner = String::from("<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' width='10' height='10'><defs><rect id='l0' width='1' height='1'/>");
        for i in 1..8 {
            inner.push_str(&format!("<g id='l{i}'>"));
            for _ in 0..10 {
                inner.push_str(&format!("<use href='#l{}'/>", i - 1));
            }
            inner.push_str("</g>");
        }
        inner.push_str("</defs><use href='#l7'/></svg>");
        let url = format!("data:image/svg+xml;base64,{}", base64(inner.as_bytes()));
        let mut outer = format!("<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100'><defs><image id='i' href='{url}' width='10' height='10'/></defs>");
        for k in 0..30 {
            outer.push_str(&format!("<use href='#i' x='{}' y='{}'/>", k % 10 * 10, k / 10 * 10));
        }
        outer.push_str("</svg>");
        let svg = Svg::parse(&outer).unwrap();
        let (_, left) = svg.render_within(100, 100, WORK_BUDGET);
        assert_eq!(left, 0, "the nested renders spend the outer budget");
        let (_, left) = svg.render_within(100, 100, 1000);
        assert_eq!(left, 0, "and stop when it is gone");
    }

    #[test]
    fn hostile_gradients_and_em_sizes() {
        // One stop and coordinates that make the gradient position NaN.
        let img = render_str(r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><linearGradient id="g" x1="3e38" x2="-3e38" gradientUnits="userSpaceOnUse"><stop stop-color="red"/></linearGradient><rect width="4" height="4" fill="url(#g)"/></svg>"##, 4, 4);
        assert_eq!(img.width, 4);
        // `1em` is 16 px, not 1.
        let svg = Svg::parse(r##"<svg xmlns="http://www.w3.org/2000/svg" width="1em" height="2em"/>"##).unwrap();
        assert_eq!(svg.natural_size(), (16.0, 32.0));
    }

    #[test]
    fn inline_svg_inherits_from_html() {
        let doc = slop_html::parse(r##"<style>button { fill: #00ff00; opacity: 0 }</style><button><svg width="2" height="2"><rect width="2" height="2"/></svg></button>"##);
        let svg = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        let sheet = slop_css::parse_stylesheet("button { fill: #00ff00; opacity: 0 }");
        let sheets = [&sheet];
        let img = render(&doc, svg, 2, 2, &Options { page: Some(&PageRules::new(&sheets)), ..Options::default() });
        // Green, and the button's opacity (not inherited) does not apply.
        assert_eq!(&img.rgba[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn page_rules_are_indexed_by_subject() {
        // A big site's sheets: each element is only tested against the
        // rules its id, classes and tag could match, plus universal ones.
        let mut css: String = (0..1000).map(|i| format!(".other{i} {{ fill: red }}\n")).collect();
        css.push_str("svg .Icon { fill: #00ff00 } [data-x] { stroke: blue } #icon::before { fill: red } circle { fill: red }");
        let sheet = slop_css::parse_stylesheet(&css);
        let page = PageRules::new(&[&sheet]);
        // The pseudo-element rule can never match an element: dropped.
        assert_eq!(page.rules.len(), 1003);
        let doc = slop_html::parse(r##"<svg width="2" height="2"><rect id="icon" class="Icon big" width="2" height="2"/></svg>"##);
        let rect = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "rect")).unwrap();
        let mut candidates = Vec::new();
        page.candidates(&doc, rect, &mut candidates);
        assert_eq!(candidates.len(), 2, "`svg .Icon` and `[data-x]`");
        let svg = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        let img = render(&doc, svg, 2, 2, &Options { page: Some(&page), ..Options::default() });
        assert_eq!(&img.rgba[..4], &[0, 255, 0, 255]);
        // At equal specificity the image's own sheet wins over the page's.
        let doc = slop_html::parse(r##"<svg width="2" height="2"><style>rect { fill: blue }</style><rect width="2" height="2"/></svg>"##);
        let svg = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        let sheet = slop_css::parse_stylesheet("rect { fill: red } svg rect { stroke: none }");
        let img = render(&doc, svg, 2, 2, &Options { page: Some(&PageRules::new(&[&sheet])), ..Options::default() });
        assert_eq!(&img.rgba[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn dashed_strokes() {
        let img = render_str(
            r##"<svg width="20" height="10"><style>line { stroke-dasharray: 4 4 }</style>
                 <line x1="0" y1="2" x2="20" y2="2" stroke="red" stroke-width="2"/>
                 <path d="M0 7H20" stroke="blue" stroke-width="2" pathLength="10" stroke-dasharray="1" stroke-dashoffset="1"/>
               </svg>"##,
            20,
            10,
        );
        assert_eq!(pixel(&img, 2, 2), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 6, 2)[3], 0, "gap");
        assert_eq!(pixel(&img, 10, 2), [255, 0, 0, 255]);
        // pathLength 10 makes each unit 2px; the offset of 1 starts in the gap.
        assert_eq!(pixel(&img, 1, 7)[3], 0);
        assert_eq!(pixel(&img, 3, 7), [0, 0, 255, 255]);
    }

    #[test]
    fn gradient_spread_and_focal_point() {
        // Black to white over the first quarter, then reflected / repeated / padded.
        let img = render_str(
            r##"<svg width="40" height="3">
                 <linearGradient id="g" gradientUnits="userSpaceOnUse" x2="10" spreadMethod="reflect">
                   <stop offset="0" stop-color="#000"/><stop offset="1" stop-color="#fff"/>
                 </linearGradient>
                 <linearGradient id="rep" href="#g" spreadMethod="repeat"/>
                 <linearGradient id="pad" href="#g" spreadMethod="pad"/>
                 <rect width="40" height="1" fill="url(#g)"/>
                 <rect y="1" width="40" height="1" fill="url(#rep)"/>
                 <rect y="2" width="40" height="1" fill="url(#pad)"/>
               </svg>"##,
            40,
            3,
        );
        let red = |x, y| pixel(&img, x, y)[0];
        assert!(red(9, 0) > 230 && red(10, 0) > 230 && red(19, 0) < 25, "reflect");
        assert!(red(9, 1) > 230 && red(10, 1) < 25, "repeat");
        assert!(red(30, 2) == 255, "pad");
        // A focal point at the left edge: the left side is the first stop
        // right up to the edge, the right side spreads out.
        let img = render_str(
            r##"<svg width="20" height="20">
                 <radialGradient id="r" fx="0.1" fy="0.5"><stop offset="0" stop-color="#000"/><stop offset="1" stop-color="#fff"/></radialGradient>
                 <rect width="20" height="20" fill="url(#r)"/>
               </svg>"##,
            20,
            20,
        );
        let (left, right) = (pixel(&img, 2, 10)[0], pixel(&img, 17, 10)[0]);
        assert!(left < 60 && right > 180, "{left} {right}");
        assert!(radial_t([10.0, 10.0, 10.0, 10.0, 10.0, 0.0], pt(15.0, 10.0)).is_some_and(|t| (t - 0.5).abs() < 1e-5));
        let t = radial_t([10.0, 10.0, 10.0, 5.0, 10.0, 0.0], pt(20.0, 10.0)).unwrap();
        assert!((t - 1.0).abs() < 1e-4, "{t}");
    }

    #[test]
    fn clip_paths_and_masks() {
        let img = render_str(
            r##"<svg width="40" height="20">
                 <defs>
                   <clipPath id="left"><rect width="5" height="20"/></clipPath>
                   <clipPath id="half" clipPathUnits="objectBoundingBox"><rect width="0.5" height="1" fill="none" opacity="0"/></clipPath>
                   <mask id="m"><rect width="40" height="20" fill="white"/><rect x="30" width="5" height="20" fill="black"/></mask>
                   <mask id="a" maskContentUnits="objectBoundingBox" style="mask-type: alpha"><rect width="1" height="1" fill="red" fill-opacity="0.5"/></mask>
                 </defs>
                 <rect width="10" height="10" fill="red" clip-path="url(#left)"/>
                 <g clip-path="url('#half')"><rect x="10" width="10" height="10" fill="lime"/></g>
                 <rect x="20" width="20" height="10" fill="blue" mask="url(#m)"/>
                 <rect y="10" width="10" height="10" fill="black" style="mask: url(#a)"/>
               </svg>"##,
            40,
            20,
        );
        assert_eq!(pixel(&img, 2, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 7, 5)[3], 0, "clipped by a user-space clip");
        assert_eq!(pixel(&img, 12, 5), [0, 255, 0, 255]);
        assert_eq!(pixel(&img, 17, 5)[3], 0, "clipped by a bounding-box clip, fill and opacity ignored");
        assert_eq!(pixel(&img, 25, 5), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 32, 5)[3], 0, "masked by black");
        assert_eq!(pixel(&img, 37, 5), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 5, 15)[3], 128, "alpha mask");
    }

    #[test]
    fn patterns() {
        let img = render_str(
            r##"<svg width="40" height="20">
                 <pattern id="p" width="10" height="10" patternUnits="userSpaceOnUse">
                   <rect width="5" height="10" fill="red"/>
                 </pattern>
                 <pattern id="q" href="#p" x="2" patternTransform="translate(0 10)"/>
                 <pattern id="b" width="0.5" height="1" patternContentUnits="objectBoundingBox" viewBox="0 0 2 2">
                   <rect width="1" height="2" fill="blue"/>
                 </pattern>
                 <rect width="20" height="10" fill="url(#p)"/>
                 <rect y="10" width="20" height="10" fill="url(#q) red"/>
                 <rect x="20" width="20" height="20" fill="url(#b)"/>
               </svg>"##,
            40,
            20,
        );
        assert_eq!(pixel(&img, 2, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 7, 5)[3], 0);
        assert_eq!(pixel(&img, 12, 5), [255, 0, 0, 255], "the tile repeats");
        // Shifted 2px right by x; the transform is in pattern space.
        assert_eq!(pixel(&img, 1, 15)[3], 0);
        assert_eq!(pixel(&img, 4, 15), [255, 0, 0, 255]);
        // Bounding-box tiles 10px wide, a viewBox mapping the left half of each.
        assert_eq!(pixel(&img, 22, 10), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 27, 10)[3], 0);
        assert_eq!(pixel(&img, 32, 10), [0, 0, 255, 255]);
    }

    #[test]
    fn markers() {
        // A downward line with a 4x4 square marker (2 units, stroke width 2)
        // at its end, centred by refX/refY; a dot at each mid vertex.
        let img = render_str(
            r##"<svg width="30" height="30">
                 <marker id="sq" viewBox="0 0 10 10" refX="5" refY="5" markerWidth="2" markerHeight="2" orient="auto">
                   <rect width="10" height="5" fill="red"/>
                 </marker>
                 <marker id="dot" markerUnits="userSpaceOnUse" markerWidth="4" markerHeight="4" refX="2" refY="2">
                   <circle cx="2" cy="2" r="2" fill="blue"/>
                 </marker>
                 <line x1="5" y1="2" x2="5" y2="20" stroke="none" stroke-width="2" marker-end="url(#sq)"/>
                 <polyline points="15 5 25 5 25 25" fill="none" style="marker-mid: url(#dot)"/>
               </svg>"##,
            30,
            30,
        );
        // Rotated 90 degrees: the red (top) half of the marker is on the +x side.
        assert_eq!(pixel(&img, 6, 20), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 3, 20)[3], 0);
        assert_eq!(pixel(&img, 5, 4)[3], 0, "no start marker");
        assert_eq!(pixel(&img, 25, 5), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 15, 7)[3], 0, "no marker at the start");
        let v = vertices(&geom::parse_path("M0 0 L10 0 L10 10 Z"));
        assert_eq!(v.len(), 4);
        assert!((v[1].angle - 45.0).abs() < 1e-3, "{}", v[1].angle);
        assert!((v[3].angle - v[0].angle).abs() < 1e-3);
    }

    /// Columns that have any opaque-ish pixel in rows `y0..y1`.
    fn inked(img: &Image, y0: u32, y1: u32) -> Vec<u32> {
        (0..img.width).filter(|&x| (y0..y1).any(|y| pixel(img, x, y)[3] > 100)).collect()
    }

    #[test]
    fn text_tspans_anchor_and_text_path() {
        if !text::has_fonts() {
            return;
        }
        let img = render_str(
            r##"<svg width="200" height="100" font-family="sans-serif">
                 <text x="10" y="30" font-size="20" fill="red">Hi
                   <tspan fill="blue">there</tspan></text>
                 <text x="100" y="60" style="font: bold 20px sans-serif" text-anchor="middle">MMM</text>
                 <path id="p" d="M10 90 H190" fill="none"/>
                 <text font-size="10"><textPath href="#p" startOffset="50%" text-anchor="end">abc</textPath></text>
               </svg>"##,
            200,
            100,
        );
        // Red "Hi", then a collapsed space and blue "there" on the same baseline.
        let row: Vec<[u8; 4]> = (0..200).flat_map(|x| (12..30).map(move |y| (x, y))).map(|(x, y)| pixel(&img, x, y)).collect();
        assert!(row.iter().any(|p| p[0] > 200 && p[2] < 50 && p[3] == 255), "red text");
        assert!(row.iter().any(|p| p[2] > 200 && p[0] < 50 && p[3] == 255), "blue text");
        let first = inked(&img, 12, 30)[0];
        assert!((10..13).contains(&first), "starts at x {first}");
        // Centred on 100.
        let cols = inked(&img, 40, 62);
        let (l, r) = (cols[0], *cols.last().unwrap());
        assert!(((l + r) as i32 / 2 - 100).abs() <= 2, "{l}..{r}");
        // Ends at the middle of the path.
        let cols = inked(&img, 78, 92);
        let r = *cols.last().unwrap();
        assert!((96..=100).contains(&r), "{cols:?}");
    }

    #[test]
    fn paint_order_and_non_scaling_stroke() {
        let img = render_str(
            r##"<svg width="40" height="20" viewBox="0 0 4 2">
                 <rect x="0.5" y="0.5" width="1" height="1" fill="red" stroke="blue" stroke-width="0.4" paint-order="stroke"/>
                 <path d="M2.5 1H3.5" stroke="lime" stroke-width="2" vector-effect="non-scaling-stroke"/>
               </svg>"##,
            40,
            20,
        );
        // The fill covers the inner half of the stroke.
        assert_eq!(pixel(&img, 6, 10), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 3, 10), [0, 0, 255, 255]);
        // 2 device pixels wide despite the 10x scale.
        assert_eq!(pixel(&img, 30, 9), [0, 255, 0, 255]);
        assert_eq!(pixel(&img, 30, 10), [0, 255, 0, 255]);
        assert_eq!(pixel(&img, 30, 12)[3], 0);
        assert_eq!(pixel(&img, 30, 7)[3], 0);
    }

    #[test]
    fn css_transforms_with_origin_and_box() {
        let img = render_str(
            r##"<svg width="40" height="40">
                 <style>
                   .spin { transform: rotate(90deg); transform-origin: center; transform-box: fill-box }
                   .half { transform: translateX(-50%) }
                 </style>
                 <rect class="spin" x="10" y="0" width="20" height="10" fill="red"/>
                 <rect x="40" y="30" width="10" height="10" fill="blue" style="transform: translateX(-50%)"/>
                 <rect x="0" y="30" width="10" height="10" fill="lime" transform="scale(2)" transform-origin="0 40"/>
               </svg>"##,
            40,
            40,
        );
        // Turned about its own centre (20, 5): now x 15..25, y -5..15.
        assert_eq!(pixel(&img, 20, 12), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 12, 5)[3], 0);
        // -50% of the 40px viewport.
        assert_eq!(pixel(&img, 25, 35), [0, 0, 255, 255]);
        // Scaled about the bottom-left corner: 0..20 by 20..40.
        assert_eq!(pixel(&img, 15, 25), [0, 255, 0, 255]);
    }

    #[test]
    fn viewports_clip_their_overflow() {
        let img = render_str(
            r##"<svg width="40" height="20">
                 <symbol id="s" viewBox="0 0 10 10"><circle cx="5" cy="5" r="8" fill="red"/></symbol>
                 <use href="#s" width="10" height="10" y="5"/>
                 <svg x="20" y="5" width="10" height="10" style="overflow: visible"><rect x="-5" width="20" height="10" fill="blue"/></svg>
               </svg>"##,
            40,
            20,
        );
        assert_eq!(pixel(&img, 5, 10), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 5, 2)[3], 0, "clipped to the symbol's viewport");
        assert_eq!(pixel(&img, 11, 10)[3], 0);
        assert_eq!(pixel(&img, 17, 10), [0, 0, 255, 255], "overflow: visible");
        assert_eq!(pixel(&img, 33, 10), [0, 0, 255, 255]);
    }

    #[test]
    fn text_and_images_have_bounding_boxes() {
        // Filters and masks in objectBoundingBox units need the box; text
        // and images used to have none and vanished.
        let mut canvas = slop_gfx::Canvas::new(1, 1);
        canvas.pixels = vec![slop_gfx::rgb(0, 0, 255)];
        let png = base64(&canvas.to_png());
        let img = render_str(
            &format!(r##"<svg width="60" height="30">
                 <filter id="f"><feMerge><feMergeNode in="SourceGraphic"/></feMerge></filter>
                 <mask id="m" maskContentUnits="objectBoundingBox"><rect width="1" height="1" fill="white"/></mask>
                 <text x="2" y="24" font-size="24" fill="#f00" filter="url(#f)">HH</text>
                 <image x="40" y="5" width="10" height="10" href="data:image/png;base64,{png}" preserveAspectRatio="none" mask="url(#m)"/>
               </svg>"##),
            60,
            30,
        );
        assert_eq!(pixel(&img, 45, 10), [0, 0, 255, 255], "masked image");
        if text::has_fonts() {
            let red = (0..30).flat_map(|y| (0..38).map(move |x| (x, y))).filter(|&(x, y)| pixel(&img, x, y)[0] > 200).count();
            assert!(red > 20, "filtered text drew {red} pixels");
        }
    }

    #[test]
    fn source_graphic_keeps_its_colours() {
        // The classic shadow merges SourceGraphic back in; in linearRGB it
        // must come back unchanged, not brightened.
        let img = render_str(
            r##"<svg width="20" height="20">
                 <filter id="f"><feMerge><feMergeNode in="SourceGraphic"/></feMerge></filter>
                 <rect width="20" height="20" fill="#808080" filter="url(#f)"/>
               </svg>"##,
            20,
            20,
        );
        let [r, g, b, a] = pixel(&img, 10, 10);
        assert!((r as i32 - 128).abs() <= 1 && r == g && g == b && a == 255, "{r} {g} {b} {a}");
    }

    #[test]
    fn filters() {
        let img = render_str(
            r##"<svg width="60" height="30">
                 <filter id="shadow" x="-50%" y="-50%" width="200%" height="200%">
                   <feOffset in="SourceAlpha" dx="4" dy="4" result="o"/>
                   <feFlood flood-color="blue"/>
                   <feComposite in2="o" operator="in"/>
                   <feMerge><feMergeNode/><feMergeNode in="SourceGraphic"/></feMerge>
                 </filter>
                 <filter id="blur"><feGaussianBlur stdDeviation="2"/></filter>
                 <filter id="gray"><feColorMatrix type="saturate" values="0"/></filter>
                 <rect x="2" y="2" width="10" height="10" fill="red" filter="url(#shadow)"/>
                 <rect x="20" y="5" width="10" height="10" fill="lime" filter="url(#blur)"/>
                 <rect x="40" y="5" width="5" height="5" fill="red" style="filter: grayscale(100%)"/>
                 <rect x="50" y="5" width="5" height="5" fill="red" filter="url(#gray)"/>
                 <rect x="40" y="20" width="5" height="5" fill="red" style="filter: drop-shadow(3px 0 0 blue)"/>
                 <rect x="50" y="20" width="5" height="5" fill="red" filter="url(#missing)"/>
               </svg>"##,
            60,
            30,
        );
        assert_eq!(pixel(&img, 5, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 14, 14), [0, 0, 255, 255], "shadow");
        assert_eq!(pixel(&img, 1, 14)[3], 0);
        // Blurred edges: soft inside and outside the rectangle.
        let (inside, edge, outside) = (pixel(&img, 25, 10), pixel(&img, 20, 10), pixel(&img, 19, 10));
        assert!(inside[3] > 240 && edge[3] > 80 && edge[3] < 180 && outside[3] > 10 && outside[3] < 100, "{inside:?} {edge:?} {outside:?}");
        let g = pixel(&img, 42, 7);
        assert!(g[0] == g[1] && g[1] == g[2] && g[0] > 30 && g[0] < 80, "{g:?}");
        // Filter primitives work in linearRGB by default: a mid grey, not CSS grayscale()'s.
        assert_eq!(pixel(&img, 52, 7), [127, 127, 127, 255]);
        assert_eq!(pixel(&img, 46, 22), [0, 0, 255, 255], "css drop shadow");
        assert_eq!(pixel(&img, 52, 22)[3], 0, "a missing filter hides the element");
    }

    fn base64(data: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        for c in data.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for k in 0..4 {
                s.push(if k <= c.len() { A[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' });
            }
        }
        s
    }

    #[test]
    fn data_url_images() {
        // A 2x1 PNG: red then blue.
        let mut canvas = slop_gfx::Canvas::new(2, 1);
        canvas.pixels = vec![slop_gfx::rgb(255, 0, 0), slop_gfx::rgb(0, 0, 255)];
        let png = base64(&canvas.to_png());
        assert_eq!(base64_decode(base64(b"hello!?").as_bytes()).unwrap(), b"hello!?");
        let img = render_str(
            &format!(
                r##"<svg width="40" height="40">
                     <image href="data:image/png;base64,{png}" width="20" height="20" preserveAspectRatio="none"/>
                     <image xlink:href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='2' height='1'%3E%3Crect width='2' height='1' fill='lime'/%3E%3C/svg%3E" x="20" y="20" width="20" height="20"/>
                   </svg>"##
            ),
            40,
            40,
        );
        assert_eq!(pixel(&img, 2, 10), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 17, 10), [0, 0, 255, 255]);
        // An SVG 2:1 image met into a square: centred vertically.
        assert_eq!(pixel(&img, 30, 22)[3], 0);
        assert_eq!(pixel(&img, 30, 30), [0, 255, 0, 255]);
    }

    #[test]
    fn inline_svg_in_html_with_current_color() {
        let doc = slop_html::parse("<p><svg width=20 height=20><path d='M0 0h20v20H0z' fill='currentColor'/></svg>");
        let svg = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        assert_eq!(natural_size(&doc, svg), Some((20.0, 20.0)));
        let img = render(&doc, svg, 40, 40, &Options { color: Color::rgb(1, 2, 3), page: None, vars: None, external: None, scale: 0.0 });
        assert_eq!(pixel(&img, 39, 39), [1, 2, 3, 255]);
        // var() through the embedding page's custom properties.
        let sheet = slop_css::parse_stylesheet("path { fill: var(--brand, red) }");
        let lookup = |_: NodeId, name: &str| (name == "--brand").then(|| slop_css::parse_declarations("x: #0000ff").remove(0).value);
        let img = render(&doc, svg, 40, 40, &Options { color: Color::BLACK, page: Some(&PageRules::new(&[&sheet])), vars: Some(&lookup), external: None, scale: 0.0 });
        assert_eq!(pixel(&img, 20, 20), [0, 0, 255, 255]);
        assert!(sniff(b"<?xml version='1.0'?>\n<svg xmlns='http://www.w3.org/2000/svg'/>"));
        // Attributes on the root are inherited.
        let doc = slop_html::parse("<svg width=10 height=10 fill=none stroke=red stroke-width=2><circle cx=5 cy=5 r=4/></svg>");
        let svg = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        let img = render(&doc, svg, 10, 10, &Options::default());
        assert_eq!(pixel(&img, 5, 5)[3], 0, "not filled");
        assert_eq!(pixel(&img, 5, 1), [255, 0, 0, 255], "stroked");
    }

    #[test]
    fn use_copies_take_custom_properties_from_the_use() {
        // An icon sprite outside the button; the button sets the colour.
        let doc = slop_html::parse(
            "<svg width=0 height=0><symbol id=i viewBox='0 0 10 10'><path class=p d='M0 0h10v10H0z'/></symbol></svg>\
             <b id=btn><svg width=10 height=10><use href='#i'/></svg></b>",
        );
        let svgs: Vec<_> = doc.descendants(Document::ROOT).filter(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).collect();
        let btn = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("btn"))).unwrap();
        let sheet = slop_css::parse_stylesheet(".p { fill: var(--bg) }");
        // As the page's cascade would have it: `--bg` only inside the button.
        let in_button = |mut n: NodeId| loop {
            if n == btn {
                return true;
            }
            match doc.parent(n) {
                Some(p) => n = p,
                None => return false,
            }
        };
        let lookup = |n: NodeId, name: &str| (name == "--bg" && in_button(n)).then(|| slop_css::parse_declarations("x: #00ff00").remove(0).value);
        let img = render(&doc, svgs[1], 10, 10, &Options { color: Color::BLACK, page: Some(&PageRules::new(&[&sheet])), vars: Some(&lookup), external: None, scale: 0.0 });
        assert_eq!(pixel(&img, 5, 5), [0, 255, 0, 255]);
    }

    #[test]
    fn use_draws_from_another_file() {
        // An icon sprite sheet with its own sheet and ids; `currentColor`
        // comes from the page.
        let sprite = Svg::parse(
            "<svg xmlns='http://www.w3.org/2000/svg'><style>.half { fill: currentColor }</style>\
             <symbol id=play viewBox='0 0 10 10'><path class=half d='M0 0h5v10H0z'/></symbol></svg>",
        )
        .unwrap();
        let doc = slop_html::parse("<svg width=10 height=10><use href='/icons.svg#play'/><use href='/other.svg#play'/></svg>");
        let svg = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        let files = |document: &str| (document == "/icons.svg").then_some(&sprite);
        let img = render(&doc, svg, 10, 10, &Options { color: Color::rgb(0, 0, 255), external: Some(&files), ..Options::default() });
        assert_eq!(pixel(&img, 2, 5), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 7, 5)[3], 0);
        // Not loaded: nothing drawn.
        assert_eq!(pixel(&render(&doc, svg, 10, 10, &Options::default()), 2, 5)[3], 0);
    }

    #[test]
    fn switch_and_conditional_attributes() {
        let img = render_str(
            r##"<svg width="40" height="10">
                 <switch>
                   <rect width="10" height="10" fill="red" systemLanguage="de, fr"/>
                   <rect width="10" height="10" fill="red" requiredExtensions="http://example.org/ext"/>
                   <rect width="10" height="10" fill="lime" systemLanguage="fr,en-GB"/>
                   <rect width="10" height="10" fill="blue"/>
                 </switch>
                 <switch>
                   <g requiredFeatures="http://www.w3.org/TR/SVG11/feature#Extensibility"><foreignObject/></g>
                   <foreignObject width="10" height="10"/>
                   <g systemLanguage="sv"><rect x="10" width="10" height="10" fill="red"/></g>
                   <rect x="10" width="10" height="10" fill="blue" requiredFeatures="http://www.w3.org/TR/SVG11/feature#Shape"/>
                 </switch>
                 <rect x="20" width="10" height="10" fill="red" systemLanguage="ja"/>
                 <rect x="30" width="10" height="10" fill="lime" systemLanguage="EN"/>
               </svg>"##,
            40,
            10,
        );
        assert_eq!(pixel(&img, 5, 5), [0, 255, 0, 255], "first child whose language matches");
        assert_eq!(pixel(&img, 15, 5), [0, 0, 255, 255], "foreignObject falls back to the next child");
        assert_eq!(pixel(&img, 25, 5)[3], 0, "conditions outside a switch hide elements too");
        assert_eq!(pixel(&img, 35, 5), [0, 255, 0, 255]);
    }

    #[test]
    fn use_cycles_and_fan_out_are_bounded() {
        let img = render_str(
            r##"<svg width="30" height="10">
                 <g id="self"><rect width="10" height="10" fill="lime"/><use href="#self" x="5"/></g>
                 <g id="a"><use href="#b"/></g>
                 <g id="b"><rect x="20" width="5" height="10" fill="lime"/><use href="#a" x="5"/></g>
               </svg>"##,
            30,
            10,
        );
        assert_eq!(pixel(&img, 5, 5), [0, 255, 0, 255]);
        assert_eq!(pixel(&img, 12, 5)[3], 0, "a <use> of its own ancestor draws nothing");
        assert_eq!(pixel(&img, 22, 5), [0, 255, 0, 255]);
        // Ten levels of tenfold fan-out: 10^10 shapes if drawn naively.
        let mut doc = String::from(r#"<svg width="20" height="20"><defs><rect id="l0" width="1" height="1" opacity="0.5"/>"#);
        for level in 1..=10 {
            doc.push_str(&format!(r#"<g id="l{level}">"#));
            for _ in 0..10 {
                doc.push_str(&format!(r##"<use href="#l{}"/>"##, level - 1));
            }
            doc.push_str("</g>");
        }
        doc.push_str(r##"</defs><use href="#l10" opacity="0.9"/><rect x="10" width="10" height="10" fill="blue"/></svg>"##);
        let start = std::time::Instant::now();
        let img = render_str(&doc, 20, 20);
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "{:?}", start.elapsed());
        assert_eq!(img.width, 20);
    }

    #[test]
    fn more_filter_primitives() {
        let img = render_str(
            r##"<svg width="100" height="40">
                 <defs>
                   <filter id="ct" filterUnits="userSpaceOnUse" x="0" y="0" width="10" height="10">
                     <feComponentTransfer>
                       <feFuncR type="linear" slope="0" intercept="0"/>
                       <feFuncB type="table" tableValues="1 1"/>
                       <feFuncA type="discrete" tableValues="0.5"/>
                     </feComponentTransfer>
                   </filter>
                   <filter id="dilate" filterUnits="userSpaceOnUse" x="10" y="0" width="10" height="20"><feMorphology operator="dilate" radius="2"/></filter>
                   <filter id="erode" filterUnits="userSpaceOnUse" x="10" y="20" width="10" height="20"><feMorphology radius="2.4"/></filter>
                   <filter id="shift" filterUnits="userSpaceOnUse" x="20" y="0" width="20" height="10">
                     <feConvolveMatrix kernelMatrix="0 0 0 0 0 1 0 0 0" edgeMode="none"/>
                   </filter>
                   <filter id="noise" filterUnits="userSpaceOnUse" x="40" y="0" width="20" height="20">
                     <feTurbulence type="fractalNoise" baseFrequency="0.3" numOctaves="3" seed="7" stitchTiles="stitch"/>
                   </filter>
                   <filter id="displace" filterUnits="userSpaceOnUse" x="20" y="20" width="20" height="20" color-interpolation-filters="sRGB">
                     <feFlood flood-color="rgb(255,128,128)" result="map"/>
                     <feDisplacementMap in="SourceGraphic" in2="map" scale="8" xChannelSelector="R" yChannelSelector="G"/>
                   </filter>
                   <filter id="tile" filterUnits="userSpaceOnUse" x="60" y="0" width="20" height="20">
                     <feFlood flood-color="blue" x="60" y="0" width="3" height="20"/>
                     <feOffset dx="0"/>
                     <feTile/>
                   </filter>
                   <filter id="sub" filterUnits="userSpaceOnUse" x="60" y="20" width="20" height="20">
                     <feFlood flood-color="blue" x="60" y="20" width="3" height="20"/>
                   </filter>
                   <filter id="light" filterUnits="userSpaceOnUse" x="80" y="0" width="10" height="20">
                     <feDiffuseLighting lighting-color="lime"><feDistantLight elevation="90"/></feDiffuseLighting>
                   </filter>
                   <filter id="spec" filterUnits="userSpaceOnUse" x="90" y="0" width="10" height="20">
                     <feSpecularLighting lighting-color="red" specularExponent="2"><feDistantLight elevation="90"/></feSpecularLighting>
                   </filter>
                   <filter id="point" filterUnits="userSpaceOnUse" x="80" y="20" width="20" height="20">
                     <feDiffuseLighting><fePointLight x="82" y="22" z="3"/></feDiffuseLighting>
                   </filter>
                 </defs>
                 <rect width="10" height="10" fill="red" filter="url(#ct)"/>
                 <rect x="13" y="3" width="4" height="4" fill="black" filter="url(#dilate)"/>
                 <rect x="13" y="23" width="4" height="4" fill="black" filter="url(#erode)"/>
                 <rect x="25" y="2" width="4" height="4" fill="black" filter="url(#shift)"/>
                 <rect x="40" width="20" height="20" filter="url(#noise)"/>
                 <rect x="28" y="22" width="4" height="4" fill="lime" filter="url(#displace)"/>
                 <rect x="60" width="20" height="20" filter="url(#tile)"/>
                 <rect x="60" y="20" width="20" height="20" filter="url(#sub)"/>
                 <rect x="80" width="10" height="20" filter="url(#light)"/>
                 <rect x="90" width="10" height="20" filter="url(#spec)"/>
                 <rect x="80" y="20" width="20" height="20" filter="url(#point)"/>
               </svg>"##,
            100,
            40,
        );
        let p = pixel(&img, 5, 5);
        assert!(p[0] == 0 && p[2] == 255 && (p[3] as i32 - 128).abs() <= 1, "component transfer {p:?}");
        assert_eq!(pixel(&img, 11, 5), [0, 0, 0, 255], "dilated by two pixels");
        assert_eq!(pixel(&img, 10, 5)[3], 0);
        assert_eq!(pixel(&img, 15, 25)[3], 0, "eroded away");
        assert_eq!(pixel(&img, 25, 3)[3], 0, "convolution shifted the square right");
        assert_eq!(pixel(&img, 29, 3), [0, 0, 0, 255]);
        let noise: Vec<[u8; 4]> = (0..20).map(|i| pixel(&img, 40 + i, 10)).collect();
        assert!(noise.iter().all(|p| p[3] > 0) && noise.windows(2).any(|w| w[0] != w[1]), "{noise:?}");
        assert_eq!(pixel(&img, 25, 23), [0, 255, 0, 255], "displaced four pixels left");
        assert_eq!(pixel(&img, 30, 23)[3], 0);
        assert_eq!(pixel(&img, 61, 5), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 64, 5)[3], 255, "tiled flood");
        assert_eq!(pixel(&img, 61, 25), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 64, 25)[3], 0, "outside the flood's subregion");
        assert_eq!(pixel(&img, 85, 10), [0, 255, 0, 255], "light from straight above");
        assert_eq!(pixel(&img, 95, 10), [255, 0, 0, 255]);
        let (near, far) = (pixel(&img, 82, 22), pixel(&img, 98, 38));
        assert!(near[0] > 200 && far[0] < near[0] / 2 && far[3] == 255, "{near:?} {far:?}");
    }

    #[test]
    fn animations_show_their_end_state() {
        let img = render_str(
            r##"<svg width="80" height="10">
                 <style>
                   @keyframes fade { from { opacity: 0 } to { opacity: 1 } }
                   @keyframes spin { to { transform: rotate(360deg) } }
                   @keyframes draw { 0% { stroke-dashoffset: 20 } 100% { stroke-dashoffset: 0 } }
                   @keyframes paint { 0% { fill: lime } 100% { fill: red } }
                   .in { opacity: 0; animation: fade 1s ease-out 0.5s forwards }
                   .spin { animation: spin 2s linear infinite; transform-origin: center; transform-box: fill-box }
                   .draw { stroke-dasharray: 20; stroke-dashoffset: 20; animation: draw 2s both }
                   .back { fill: red; animation: paint 1s 2 alternate forwards }
                   .gone { fill: lime; animation: paint 1s }
                 </style>
                 <rect class="in" width="10" height="10" fill="lime"/>
                 <rect class="spin" x="10" width="5" height="10" fill="lime"/>
                 <path class="draw" d="M20 5h10" stroke="lime" stroke-width="10"/>
                 <rect class="back" x="30" width="10" height="10"/>
                 <rect class="gone" x="40" width="10" height="10"/>
                 <rect x="50" width="10" height="10" fill="red"><set attributeName="fill" to="lime"/></rect>
                 <rect x="60" width="10" height="10" fill="red"><animate attributeName="fill" values="red;blue;lime" dur="1s" fill="freeze"/><set attributeName="opacity" to="0" begin="click"/></rect>
                 <rect width="10" height="10" fill="lime"><animateTransform attributeName="transform" type="translate" to="70 0" dur="1s" fill="freeze"/></rect>
               </svg>"##,
            80,
            10,
        );
        assert_eq!(pixel(&img, 5, 5), [0, 255, 0, 255], "faded in and kept");
        assert_eq!(pixel(&img, 12, 1), [0, 255, 0, 255], "infinite animations are ignored");
        assert_eq!(pixel(&img, 16, 1)[3], 0);
        assert_eq!(pixel(&img, 28, 5), [0, 255, 0, 255], "the stroke is fully drawn");
        assert_eq!(pixel(&img, 35, 5), [0, 255, 0, 255], "alternate: the second run ends at the start");
        assert_eq!(pixel(&img, 45, 5), [0, 255, 0, 255], "no fill mode: the element's own style");
        assert_eq!(pixel(&img, 55, 5), [0, 255, 0, 255], "<set> without a duration holds");
        assert_eq!(pixel(&img, 65, 5), [0, 255, 0, 255], "frozen at the last value; click-started animations never run");
        assert_eq!(pixel(&img, 75, 5), [0, 255, 0, 255], "frozen animateTransform");
    }

    #[test]
    fn many_layers_on_a_large_canvas() {
        // Each translucent element is drawn through its own layer; reused
        // layers must come back clean, and the work budget must not cut a
        // big but ordinary drawing short.
        let mut doc = String::from(r#"<svg width="1000" height="1000">"#);
        for i in 0..400 {
            doc.push_str(&format!(r#"<g opacity="0.5"><rect x="{}" y="{}" width="20" height="20" fill="blue"/></g>"#, (i % 20) * 50, (i / 20) * 50));
        }
        doc.push_str("</svg>");
        let img = render_str(&doc, 1000, 1000);
        assert_eq!(pixel(&img, 960, 960), [0, 0, 255, 128], "the last group is drawn");
        assert_eq!(pixel(&img, 10, 10), [0, 0, 255, 128]);
        assert_eq!(pixel(&img, 30, 10)[3], 0, "nothing leaks between reused layers");
    }

    #[test]
    fn links_report_what_they_drew() {
        let doc = slop_html::parse(
            r##"<svg width="100" height="50" viewBox="0 0 50 25">
                 <a href="#one"><rect x="5" y="5" width="10" height="10"/></a>
                 <g transform="translate(20 0)"><a xlink:href="https://example.org/" target="_top"><circle cx="10" cy="10" r="5" mask="url(#m)"/></a></g>
                 <mask id="m"><rect width="50" height="25" fill="white"/></mask>
                 <a href="#nothing"><rect width="0" height="5"/></a>
               </svg>"##,
        );
        let svg = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        let (_, links) = render_with_links(&doc, svg, 100, 50, &Options::default());
        assert_eq!(links.len(), 2, "{links:?}");
        assert_eq!((links[0].href.as_str(), links[0].rect), ("#one", [10.0, 10.0, 30.0, 30.0]));
        assert_eq!(links[1].href, "https://example.org/");
        assert_eq!(links[1].target.as_deref(), Some("_top"));
        assert_eq!(links[1].rect, [50.0, 10.0, 70.0, 30.0], "the mask's own contents do not count");
    }

    /// Render `s` at `w` x `h` with `budget`: the work spent, the most layers
    /// alive at once and the most filter results kept at once.
    fn probe(s: &str, w: usize, h: usize, budget: u64) -> (u64, usize, usize) {
        let svg = Svg::parse(s).unwrap();
        let mut r = Renderer::new(&svg.doc, svg.root, &Options::default(), w, h);
        r.budget.set(budget);
        r.viewports.push((w as f32, h as f32));
        r.children(svg.root, &Style::default(), Transform::IDENTITY, 0);
        (budget - r.budget.get(), r.peak_layers, r.peak_results.get())
    }

    #[test]
    fn filter_primitives_pay_for_their_work() {
        // 20 convolutions of 81 taps over 200x200 pixels: about 65 000
        // units, not one charge for the drawn area.
        let mut doc = String::from(r#"<svg width="200" height="200"><filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="200" height="200">"#);
        let kernel = "1 ".repeat(81);
        for _ in 0..20 {
            doc.push_str(&format!(r#"<feConvolveMatrix order="9" kernelMatrix="{kernel}"/>"#));
        }
        doc.push_str(r#"</filter><rect width="200" height="200" filter="url(#f)"/></svg>"#);
        let (spent, _, _) = probe(&doc, 200, 200, WORK_BUDGET);
        assert!(spent > 50_000, "spent {spent}");
        // And they stop when the budget is gone.
        let (spent, _, _) = probe(&doc, 200, 200, 10_000);
        assert_eq!(spent, 10_000);

        // Forty named results read at the end: only so many kept at once.
        let mut doc = String::from(r#"<svg width="50" height="50"><filter id="f">"#);
        for i in 0..40 {
            doc.push_str(&format!(r#"<feFlood flood-color="red" result="r{i}"/>"#));
        }
        doc.push_str("<feMerge>");
        for i in 0..40 {
            doc.push_str(&format!(r#"<feMergeNode in="r{i}"/>"#));
        }
        doc.push_str(r#"</feMerge></filter><rect width="50" height="50" filter="url(#f)"/></svg>"#);
        let (_, _, kept) = probe(&doc, 50, 50, WORK_BUDGET);
        assert!(kept <= 16, "kept {kept}");
        // Results are dropped after their last reader, and still read right.
        let img = render_str(
            r#"<svg width="10" height="10"><filter id="f" x="0" y="0" width="1" height="1">
                 <feFlood flood-color="lime" result="a"/><feFlood flood-color="red" result="b"/>
                 <feComposite in="a" in2="a" operator="over"/><feFlood flood-color="blue" result="c"/>
                 <feMerge><feMergeNode in="b"/><feMergeNode in="a"/></feMerge>
               </filter><rect width="10" height="10" filter="url(#f)"/></svg>"#,
            10,
            10,
        );
        assert_eq!(pixel(&img, 5, 5), [0, 255, 0, 255]);
        let (_, _, kept) = probe(r#"<svg width="10" height="10"><filter id="f"><feFlood result="a"/><feOffset in="a" result="b"/><feOffset in="b" result="c"/><feOffset in="c"/></filter><rect width="10" height="10" filter="url(#f)"/></svg>"#, 10, 10, WORK_BUDGET);
        assert_eq!(kept, 1, "each result lives until its one reader");
    }

    #[test]
    fn paths_and_text_pay_for_their_points() {
        // A long off-canvas path drawn through 50 <use>s: parsed once, and
        // its points paid for every time.
        let mut d = String::from("M10000 0");
        for i in 0..20_000 {
            d.push_str(&format!(" L{} {}", 10_000 + i % 100, i % 7));
        }
        let mut doc = format!(r#"<svg width="100" height="100"><defs><path id="p" d="{d}"/></defs>"#);
        for _ in 0..50 {
            doc.push_str(r##"<use href="#p"/>"##);
        }
        doc.push_str("</svg>");
        let svg = Svg::parse(&doc).unwrap();
        let mut r = Renderer::new(&svg.doc, svg.root, &Options::default(), 100, 100);
        r.viewports.push((100.0, 100.0));
        r.children(svg.root, &Style::default(), Transform::IDENTITY, 0);
        let spent = WORK_BUDGET - r.budget.get();
        assert!(spent > 50 * 20_000 / POINTS_PER_UNIT, "spent {spent}");
        assert_eq!(r.paths.borrow().len(), 1, "parsed once");
        // A small budget stops it.
        let (spent, _, _) = probe(&doc, 100, 100, 5_000);
        assert_eq!(spent, 5_000);
        // Curves are flattened only as far as the budget goes.
        let curves = format!(r#"<svg width="100" height="100"><path d="M0 0{}"/></svg>"#, " c0 5000 5000 5000 5000 0".repeat(1000));
        let (spent, _, _) = probe(&curves, 100, 100, 1_000);
        assert_eq!(spent, 1_000);
        // Ordinary paths still draw.
        let img = render_str(r#"<svg width="10" height="10"><path d="M0 0H10V10H0Z" fill="red"/><polygon points="0,0 5,0 5,5 0,5" fill="lime"/></svg>"#, 10, 10);
        assert_eq!(pixel(&img, 7, 7), [255, 0, 0, 255]);
        assert_eq!(pixel(&img, 2, 2), [0, 255, 0, 255]);
        // Text pays per character, drawn or not.
        let text = format!(r#"<svg width="100" height="100"><text x="5000" y="20">{}</text></svg>"#, "ab ".repeat(5_000));
        let (spent, _, _) = probe(&text, 100, 100, WORK_BUDGET);
        assert!(spent >= 15_000 * GLYPH_COST - 1, "spent {spent}");
    }

    #[test]
    fn nested_layers_are_capped_and_paid_for() {
        let nested = |n: usize| format!(r#"<svg width="100" height="100">{}<rect width="10" height="10" fill="blue"/>{}</svg>"#, r#"<g opacity="0.99">"#.repeat(n), "</g>".repeat(n));
        let (_, layers, _) = probe(&nested(60), 100, 100, WORK_BUDGET);
        assert!(layers <= MAX_LAYERS, "{layers} layers alive");
        assert!(render_str(&nested(8), 100, 100).rgba[3] > 200, "a few nested groups still draw");
        // On a big canvas, fewer fit.
        let (_, layers, _) = probe(&nested(6), 4096, 2048, WORK_BUDGET);
        assert!(layers * 4096 * 2048 <= MAX_LAYER_PIXELS, "{layers} layers alive");
        // Every clipped element pays for its whole-canvas coverage pass.
        let mut doc = String::from(r#"<svg width="1000" height="1000"><clipPath id="c"><rect width="5" height="5"/></clipPath>"#);
        for _ in 0..100 {
            doc.push_str(r#"<rect width="5" height="5" clip-path="url(#c)"/>"#);
        }
        doc.push_str("</svg>");
        let (spent, _, _) = probe(&doc, 1000, 1000, WORK_BUDGET);
        assert!(spent >= 100 * 1_000_000 / PIXELS_PER_UNIT, "spent {spent}");
    }

    #[test]
    fn pattern_contents_nest_below_the_element() {
        let doc = |n: usize| {
            format!(
                r##"<svg width="10" height="10"><pattern id="p" patternUnits="userSpaceOnUse" width="10" height="10">{}<rect width="10" height="10" fill="red"/>{}</pattern><rect width="10" height="10" fill="url(#p)"/></svg>"##,
                "<g>".repeat(n),
                "</g>".repeat(n)
            )
        };
        assert_eq!(pixel(&render_str(&doc(20), 10, 10), 5, 5), [255, 0, 0, 255], "shallow tiles draw");
        assert_eq!(pixel(&render_str(&doc(60), 10, 10), 5, 5)[3], 0, "the depth limit counts from the painted element");
    }

    #[test]
    fn context_fill_and_stroke_in_markers_and_use() {
        let img = render_str(
            r##"<svg width="40" height="20">
                 <defs>
                   <marker id="m" markerUnits="userSpaceOnUse" markerWidth="10" markerHeight="10" refX="5" refY="5">
                     <rect width="5" height="10" fill="context-fill" fill-opacity="context-fill-opacity"/>
                     <rect x="5" width="5" height="10" fill="context-stroke"/>
                   </marker>
                   <rect id="r" width="10" height="10" fill="context-fill" stroke="context-stroke" stroke-width="2"/>
                 </defs>
                 <path d="M5 10 L15 10" fill="lime" stroke="blue" stroke-width="2" marker-end="url(#m)"/>
                 <use href="#r" x="25" y="5" fill="red" stroke="lime"/>
               </svg>"##,
            40,
            20,
        );
        // Marker at (15, 10), spanning x 10..20, y 5..15: left half lime (context-fill), right half blue (context-stroke).
        assert_eq!(pixel(&img, 12, 10), [0, 255, 0, 255], "marker context-fill");
        assert_eq!(pixel(&img, 17, 10), [0, 0, 255, 255], "marker context-stroke");
        // <use> at (25, 5): interior red (context-fill), border lime (context-stroke).
        assert_eq!(pixel(&img, 30, 10), [255, 0, 0, 255], "use context-fill");
        assert_eq!(pixel(&img, 25, 10), [0, 255, 0, 255], "use context-stroke");
    }

    #[test]
    fn paint_server_fallback_resolution() {
        let img = render_str(
            r##"<svg width="30" height="10">
                 <g fill="url(#missing) currentColor" color="red">
                   <rect width="10" height="10" color="lime"/>
                 </g>
                 <rect x="10" width="10" height="10" fill="url(#missing) none"/>
                 <rect x="20" width="10" height="10" fill="url(#missing)"/>
               </svg>"##,
            30,
            10,
        );
        assert_eq!(pixel(&img, 5, 5), [0, 255, 0, 255], "url(#missing) currentColor uses element's computed color");
        assert_eq!(pixel(&img, 15, 5)[3], 0, "url(#missing) none paints nothing");
        assert_eq!(pixel(&img, 25, 5)[3], 0, "url(#missing) without fallback paints nothing");
    }

    #[test]
    fn gradient_linear_rgb_and_template_inheritance() {
        let img = render_str(
            r##"<svg width="30" height="20">
                 <defs>
                   <linearGradient id="srgb">
                     <stop offset="0" stop-color="#000"/>
                     <stop offset="1" stop-color="#fff"/>
                   </linearGradient>
                   <linearGradient id="lrgb" href="#srgb" color-interpolation="linearRGB"/>
                   <linearGradient id="base" gradientTransform="rotate(90 0.5 0.5)">
                     <stop offset="0" stop-color="lime"/>
                     <stop offset="1" stop-color="blue"/>
                   </linearGradient>
                   <linearGradient id="empty_tr" href="#base" gradientTransform=""/>
                   <linearGradient id="bad_tr" href="#base" gradientTransform="bogus"/>
                   <linearGradient id="cyc1" href="#cyc2"/>
                   <linearGradient id="cyc2" href="#cyc1"/>
                 </defs>
                 <rect width="10" height="10" fill="url(#srgb)"/>
                 <rect x="10" width="10" height="10" fill="url(#lrgb)"/>
                 <rect y="10" width="10" height="10" fill="url(#empty_tr)"/>
                 <rect x="10" y="10" width="10" height="10" fill="url(#bad_tr)"/>
                 <rect x="20" y="10" width="10" height="10" fill="url(#cyc1)"/>
               </svg>"##,
            30,
            20,
        );
        // Midpoint of black-to-white in linearRGB (~188) is significantly brighter than in sRGB (~128).
        let mid_srgb = pixel(&img, 5, 5)[0];
        let mid_lrgb = pixel(&img, 15, 5)[0];
        assert!(mid_lrgb > mid_srgb + 35, "linearRGB midpoint {mid_lrgb} should be brighter than sRGB {mid_srgb}");
        // Empty and invalid gradientTransform inherit rotate(90 0.5 0.5) from #base (lime at top, blue at bottom).
        assert!(pixel(&img, 5, 11)[1] > 200 && pixel(&img, 5, 18)[2] > 200, "empty gradientTransform inherits template");
        assert!(pixel(&img, 15, 11)[1] > 200 && pixel(&img, 15, 18)[2] > 200, "invalid gradientTransform inherits template");
        // Cyclic gradient without stops paints nothing.
        assert_eq!(pixel(&img, 25, 15)[3], 0, "cyclic gradient without stops");
    }

    #[test]
    fn css_geometry_presentation_properties() {
        let img = render_str(
            r##"<svg width="40" height="20">
                 <style>
                   #c { cx: 5px; cy: 5px; r: 4px; fill: red; }
                   #p { d: path("M 10 0 H 20 V 10 H 10 Z"); fill: lime; }
                   #e1 { cx: 25px; cy: 5px; rx: 4px; ry: auto; fill: blue; }
                   #e2 { cx: 35px; cy: 5px; rx: auto; ry: auto; fill: red; }
                   #r1 { x: 0px; y: 10px; width: 10px; height: 10px; fill: blue; }
                 </style>
                 <circle id="c"/>
                 <path id="p"/>
                 <ellipse id="e1"/>
                 <ellipse id="e2"/>
                 <rect id="r1"/>
               </svg>"##,
            40,
            20,
        );
        assert_eq!(pixel(&img, 5, 5), [255, 0, 0, 255], "CSS cx/cy/r on circle");
        assert_eq!(pixel(&img, 15, 5), [0, 255, 0, 255], "CSS d: path(...) on path");
        assert_eq!(pixel(&img, 25, 5), [0, 0, 255, 255], "ellipse ry: auto takes rx");
        assert_eq!(pixel(&img, 35, 5)[3], 0, "ellipse rx: auto ry: auto disables rendering");
        assert_eq!(pixel(&img, 5, 15), [0, 0, 255, 255], "CSS x/y/width/height on rect");
    }

    #[test]
    fn marker_orient_closepath_and_zeros() {
        // Closepath orientation before Z (WPT marker-orient-auto-closepath).
        let v = vertices(&geom::parse_path("M 150 150 L 50 150 L 50 50 Z"));
        assert_eq!(v.len(), 4);
        assert!((v[2].angle - (-22.5)).abs() < 1e-2, "mid vertex before Z: {}", v[2].angle);
        // Zero-length middle segment preserves corner bisector.
        let vz = vertices(&geom::parse_path("M 0 0 L 10 0 L 10 0 L 10 10"));
        assert_eq!(vz.len(), 4);
        assert!((vz[1].angle - 45.0).abs() < 1e-2, "{}", vz[1].angle);
        assert!((vz[2].angle - 45.0).abs() < 1e-2, "{}", vz[2].angle);
        // Implicit zero-length subpaths from consecutive Zs produce mid vertices.
        let vi = vertices(&geom::parse_path("M -200 0 Z Z Z"));
        assert!(vi.len() >= 4, "implicit Z subpaths produce mid vertices: {}", vi.len());
    }

    #[test]
    fn text_length_and_rotate() {
        if !text::has_fonts() {
            return;
        }
        let img = render_str(
            r##"<svg width="200" height="80" font-family="sans-serif">
                 <text x="10" y="25" font-size="20" textLength="160" lengthAdjust="spacingAndGlyphs" fill="red">ABCD</text>
                 <text x="10" y="55" font-size="20" rotate="0 90" fill="blue">II</text>
               </svg>"##,
            200,
            80,
        );
        let cols = inked(&img, 5, 30);
        assert!(!cols.is_empty());
        let span = *cols.last().unwrap() - cols[0];
        assert!(span > 130, "textLength=160 stretched text to {span}px ({}..{})", cols[0], cols.last().unwrap());
        let blue_cols = inked(&img, 35, 75);
        assert!(!blue_cols.is_empty(), "rotated text drew pixels");
    }

    #[test]
    fn text_path_inline_side_right_and_path_length() {
        if !text::has_fonts() {
            return;
        }
        // Inline `path` with `side="right"` starts from the right end of the line (x=190 -> left).
        let img = render_str(
            r##"<svg width="200" height="80" font-family="sans-serif">
                 <text font-size="16" fill="red">
                   <textPath path="M 10 40 L 190 40" side="right">AB</textPath>
                 </text>
               </svg>"##,
            200,
            80,
        );
        let cols = inked(&img, 10, 70);
        assert!(!cols.is_empty(), "inline textPath with side=right should render");
        assert!(cols[0] > 100, "side=right text should start on right half, got x={}", cols[0]);

        // Invalid `path` falls back to `href`, and `pathLength` scales non-percentage `startOffset`.
        let img2 = render_str(
            r##"<svg width="200" height="60" font-family="sans-serif">
                 <defs><path id="ln" d="M 10 35 L 190 35" pathLength="2"/></defs>
                 <text font-size="16" fill="blue">
                   <textPath href="#ln" path="Invalid" startOffset="1">X</textPath>
                 </text>
               </svg>"##,
            200,
            60,
        );
        let cols2 = inked(&img2, 5, 55);
        assert!(!cols2.is_empty(), "invalid path attr should fall back to href");
        assert!(cols2[0] >= 90, "startOffset=1 with pathLength=2 should start near midpoint, got x={}", cols2[0]);

        // `pathLength="0"` scales positive non-percentage startOffset to infinity (nothing rendered).
        let img3 = render_str(
            r##"<svg width="200" height="60" font-family="sans-serif">
                 <defs><path id="z" d="M 10 35 L 190 35" pathLength="0"/></defs>
                 <text font-size="16" fill="green">
                   <textPath href="#z" startOffset="1">X</textPath>
                 </text>
               </svg>"##,
            200,
            60,
        );
        assert!(inked(&img3, 0, 60).is_empty(), "pathLength=0 with positive startOffset should render nothing");
    }

    #[test]
    fn gradient_obb_units_percent_fragment_and_overlapping_radial() {
        let img = render_str(
            r##"<svg width="40" height="20">
                 <defs>
                   <linearGradient id="foo" gradientUnits="objectBoundingBox" x1="0" y1="0" x2="1in" y2="0">
                     <stop offset="0" stop-color="blue"/>
                     <stop offset="1" stop-color="lime"/>
                   </linearGradient>
                   <radialGradient id="ov" r="100" fr="100">
                     <stop offset="0" stop-color="green"/>
                     <stop offset="1" stop-color="green"/>
                   </radialGradient>
                 </defs>
                 <rect x="0" y="0" width="20" height="20" fill="url(#%66%6f%6f)"/>
                 <rect x="20" y="0" width="20" height="20" fill="url(#ov)"/>
               </svg>"##,
            40,
            20,
        );
        // x2="1in" in objectBoundingBox is 96 (not 1), so across [0, 1] t is near 0 (mostly blue).
        let p_grad = pixel(&img, 10, 10);
        assert!(p_grad[2] > 230 && p_grad[1] < 30, "1in in objectBoundingBox should be 96, got {p_grad:?}");
        // Fully overlapping radial gradient (r == fr) renders solid green.
        let p_rad = pixel(&img, 30, 10);
        assert!(p_rad[1] > 100 && p_rad[0] == 0 && p_rad[2] == 0, "overlapping radial gradient should paint green, got {p_rad:?}");
    }

    #[test]
    fn geometry_calc_and_negative_rx_ry() {
        let img = render_str(
            r##"<svg width="200" height="100">
                 <style>
                   #calc-rect { font-size: 40px; fill: blue; }
                 </style>
                 <rect id="calc-rect" x="calc(80px + 10% - 2em)" y="10" width="calc(4 * 5%)" height="40"/>
                 <rect x="100" y="10" width="40" height="40" rx="-10" ry="15" fill="green"/>
                 <ellipse cx="170" cy="30" rx="15" ry="-15" fill="red"/>
                 <circle cx="170" cy="80" r="-10" fill="red"/>
               </svg>"##,
            200,
            100,
        );
        // x = 80 + 20 - 80 = 20, width = 20% of 200 = 40 -> covers x in [20, 60].
        assert_eq!(pixel(&img, 30, 30), [0, 0, 255, 255], "calc() rect should cover x=30");
        assert_eq!(pixel(&img, 10, 30)[3], 0, "calc() rect should not cover x=10");
        // Negative rx mirrors ry=15, so corner at (100, 10) is rounded (empty) and center is green.
        assert_eq!(pixel(&img, 101, 11)[3], 0, "rounded corner from mirrored rx");
        assert_eq!(pixel(&img, 120, 30)[1], 128, "center of green rect");
        // Ellipse with negative ry mirrors rx=15 -> circle of radius 15 centered at (170, 30).
        assert_eq!(pixel(&img, 170, 30), [255, 0, 0, 255], "ellipse negative ry mirrors rx");
        // Circle with negative r is not rendered.
        assert_eq!(pixel(&img, 170, 80)[3], 0, "negative r circle not rendered");
    }

    #[test]
    fn text_white_space_preserve_and_rtl() {
        if !text::has_fonts() {
            return;
        }
        let normal = render_str(
            r##"<svg width="200" height="40" font-family="sans-serif">
                 <text x="10" y="25" font-size="16" fill="black">A     B</text>
               </svg>"##,
            200,
            40,
        );
        let preserved = render_str(
            r##"<svg width="200" height="40" font-family="sans-serif">
                 <text x="10" y="25" font-size="16" xml:space="preserve" fill="black">A     B</text>
               </svg>"##,
            200,
            40,
        );
        let c_norm = inked(&normal, 0, 40);
        let c_pres = inked(&preserved, 0, 40);
        assert!(!c_norm.is_empty() && !c_pres.is_empty());
        assert!(*c_pres.last().unwrap() > *c_norm.last().unwrap(), "xml:space=preserve should keep multiple spaces");

        let rtl = render_str(
            r##"<svg width="200" height="40" font-family="sans-serif">
                 <text x="100" y="25" font-size="16" direction="rtl" fill="black">ABC</text>
               </svg>"##,
            200,
            40,
        );
        let c_rtl = inked(&rtl, 0, 40);
        assert!(!c_rtl.is_empty() && *c_rtl.last().unwrap() <= 105, "direction=rtl with start anchor aligns to left of x=100");
    }

    #[test]
    fn media_fragment_parsing_and_rendering() {
        // Pixel implicit & explicit
        assert_eq!(
            parse_fragment("#xywh=10,20,30,40"),
            Some(SvgFragment::Spatial(SpatialFragment { unit: SpatialUnit::Pixel, x: 10, y: 20, w: 30, h: 40 }))
        );
        assert_eq!(
            parse_fragment("xywh=pixel:10,20,30,40"),
            Some(SvgFragment::Spatial(SpatialFragment { unit: SpatialUnit::Pixel, x: 10, y: 20, w: 30, h: 40 }))
        );
        // Percent
        assert_eq!(
            parse_fragment("#xywh=percent:50,50,50,50"),
            Some(SvgFragment::Spatial(SpatialFragment { unit: SpatialUnit::Percent, x: 50, y: 50, w: 50, h: 50 }))
        );
        // Last valid xywh wins; time segment ignored
        assert_eq!(
            parse_fragment("#t=5&xywh=0,0,10,10&xywh=100,100,50,50"),
            Some(SvgFragment::Spatial(SpatialFragment { unit: SpatialUnit::Pixel, x: 100, y: 100, w: 50, h: 50 }))
        );
        // Invalid cases rejected
        assert_eq!(parse_fragment("#xywh=0,0,0,10"), None);
        assert_eq!(parse_fragment("#xywh=0,0,10,0"), None);
        assert_eq!(parse_fragment("#xywh=0,0,-10,10"), None);
        assert_eq!(parse_fragment("#xywh=0.5,0,10,10"), None);
        assert_eq!(parse_fragment("#xywh=px:0,0,10,10"), None);
        assert_eq!(parse_fragment("#xywh=0,0,10"), None);
        assert_eq!(parse_fragment("#xywh=percent:60,60,50,50"), None);
        // svgView + xywh combination rejected per SVG 2 §16.3.2
        assert_eq!(parse_fragment("#svgView(viewBox(0,0,100,100))&xywh=100,0,100,100"), None);
        // svgView with viewBox + preserveAspectRatio + transform
        let v = parse_fragment("#svgView(viewBox(10,20,30,40);preserveAspectRatio(none);transform(translate(5,6));zoomAndPan(disable))");
        assert!(matches!(v, Some(SvgFragment::View(ViewSpec { view_box: Some([10.0, 20.0, 30.0, 40.0]), preserve_aspect_ratio: Some(_), transform: Some(_) }))));

        // Rendering with #xywh= and #<view>
        let doc = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
            <view id="v2" viewBox="100 100 100 100"/>
            <rect x="0" y="0" width="200" height="200" fill="red"/>
            <rect x="100" y="100" width="100" height="100" fill="lime"/>
        </svg>"##;
        let svg_px = Svg::parse_with_fragment(doc, Some("#xywh=100,100,100,100")).unwrap();
        assert_eq!(svg_px.natural_size(), (100.0, 100.0));
        let img = svg_px.render(20, 20);
        assert_eq!(pixel(&img, 10, 10), [0, 255, 0, 255]);

        let svg_pct = Svg::parse_with_fragment(doc, Some("#xywh=percent:50,50,50,50")).unwrap();
        let img_pct = svg_pct.render(20, 20);
        assert_eq!(pixel(&img_pct, 10, 10), [0, 255, 0, 255]);

        // Out-of-bounds origin is ignored -> renders full doc (top-left is red)
        let svg_oob = Svg::parse_with_fragment(doc, Some("#xywh=200,0,10,10")).unwrap();
        let img_oob = svg_oob.render(20, 20);
        assert_eq!(pixel(&img_oob, 2, 2), [255, 0, 0, 255]);

        // <view id="v2"> selects bottom-right green quadrant
        let svg_view = Svg::parse_with_fragment(doc, Some("#v2")).unwrap();
        let img_view = svg_view.render(20, 20);
        assert_eq!(pixel(&img_view, 10, 10), [0, 255, 0, 255]);
    }

    #[test]
    fn filter_href_ignored_and_individual_transforms() {
        // Filter Effects 1: empty <filter href="#blur"> has no primitives -> renders nothing
        let img = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
                <filter id="b"><feGaussianBlur stdDeviation="1"/></filter>
                <filter id="h" href="#b"/>
                <rect width="40" height="40" fill="lime"/>
                <rect width="40" height="40" fill="red" filter="url(#h)"/>
            </svg>"##,
            40,
            40,
        );
        assert_eq!(pixel(&img, 20, 20), [0, 255, 0, 255]);

        // CSS individual transform properties: translate + scale
        let img2 = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
                <rect width="40" height="40" fill="red"/>
                <g style="translate: 10px 10px; scale: 2">
                    <rect width="10" height="10" fill="lime"/>
                </g>
            </svg>"##,
            40,
            40,
        );
        assert_eq!(pixel(&img2, 5, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(&img2, 20, 20), [0, 255, 0, 255]);
    }

    #[test]
    fn sprint45_markers_context_pservers_and_bearing() {
        // 1. 180-degree reversal bisector: M50,0 v50 z -> incoming -90°, outgoing +90° -> bisector -180° (180°).
        let v_rev = vertices(&geom::parse_path("M 50 0 v 50 z"));
        assert!((v_rev[0].angle.rem_euclid(360.0) - 180.0).abs() < 1e-2, "180-deg turn bisector: {}", v_rev[0].angle);

        // 2. Elliptical arc subdivided into cubics produces only start and end vertices (no bogus mid-markers).
        let v_arc = vertices(&geom::parse_path("M 0 0 a 100 100 0 1 1 100 100"));
        assert_eq!(v_arc.len(), 2, "arc has only start and end vertices");

        // 3. Path bearing commands (B / b) and trailing decimal error handling.
        let b_segs = geom::parse_path("M 20 150 B -90 h 120 B 0 h 140");
        assert!(matches!(b_segs.get(1), Some(Seg::Line(p)) if (p.x - 20.0).abs() < 1e-2 && (p.y - 30.0).abs() < 1e-2), "{b_segs:?}");
        assert!(matches!(b_segs.get(2), Some(Seg::Line(p)) if (p.x - 160.0).abs() < 1e-2 && (p.y - 30.0).abs() < 1e-2), "{b_segs:?}");
        let err_segs = geom::parse_path("M 10 10 L 50 50 L 23. 100");
        assert_eq!(err_segs.len(), 2, "trailing decimal stops parsing before invalid command");

        // 4. `markerUnits="strokeWidth"` + `vector-effect="non-scaling-stroke"` scales marker by device stroke-width.
        let img_m = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
                <marker id="m" orient="0" refY="5" markerUnits="strokeWidth" markerWidth="10" markerHeight="10">
                    <rect width="10" height="10" fill="lime"/>
                </marker>
                <line x2="10" y1="5" y2="5" vector-effect="non-scaling-stroke"
                      stroke="red" stroke-width="10" marker-start="url(#m)" transform="scale(10)"/>
            </svg>"##,
            100,
            100,
        );
        assert_eq!(pixel(&img_m, 50, 50), [0, 255, 0, 255], "non-scaling-stroke marker covers 100x100");

        // 5. `context-fill` with `currentcolor` resolves against referencing element's `color`.
        let img_ctx = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
                <defs>
                    <g id="g" color="lime">
                        <rect width="40" height="40" fill="context-fill"/>
                    </g>
                </defs>
                <g color="red">
                    <use href="#g" fill="currentcolor"/>
                </g>
            </svg>"##,
            40,
            40,
        );
        assert_eq!(pixel(&img_ctx, 20, 20), [0, 255, 0, 255], "context-fill currentcolor uses referencing element color");

        // 6. Non-invertible gradientTransform & patternTransform fall back to fallback color.
        let img_ps = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
                <linearGradient id="g0" gradientTransform="scale(0)">
                    <stop offset="0" stop-color="red"/>
                </linearGradient>
                <pattern id="p0" width="10" height="10" patternTransform="scale(0)">
                    <rect width="10" height="10" fill="red"/>
                </pattern>
                <rect width="20" height="40" fill="url(#g0) lime"/>
                <rect x="20" width="20" height="40" fill="url(#p0) lime"/>
            </svg>"##,
            40,
            40,
        );
        assert_eq!(pixel(&img_ps, 10, 20), [0, 255, 0, 255], "non-invertible gradient falls back");
        assert_eq!(pixel(&img_ps, 30, 20), [0, 255, 0, 255], "non-invertible pattern falls back");

        // 7. `marker` shorthand attribute is ignored as a presentation attribute.
        let img_sh = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
                <marker id="r" markerWidth="40" markerHeight="40" markerUnits="userSpaceOnUse">
                    <rect width="40" height="40" fill="red"/>
                </marker>
                <rect width="40" height="40" fill="lime"/>
                <g marker="url(#r)"><line x1="0" y1="20" x2="40" y2="20" stroke="lime"/></g>
            </svg>"##,
            40,
            40,
        );
        assert_eq!(pixel(&img_sh, 20, 10), [0, 255, 0, 255], "marker shorthand attribute ignored");
    }

    #[test]
    fn embedded_svg_image_par_viewport_units_and_animated_viewbox() {
        // 1. <image> ignores referenced SVG root's preserveAspectRatio (stretches 200x100 viewBox into 100x100 square).
        let img_par = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="220" height="120">
                <rect x="60" y="10" width="100" height="100" fill="red"/>
                <image x="10" y="10" width="200" height="100"
                       href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='100' height='100' viewBox='0 0 200 100'><rect width='200' height='100' fill='rgb(0,128,0)'/></svg>"/>
            </svg>"##,
            220,
            120,
        );
        // Top of the centered 100x100 square (y=15) must be green, not red letterbox.
        assert_eq!(pixel(&img_par, 110, 15), [0, 128, 0, 255], "root viewBox stretches into image square");
        assert_eq!(pixel(&img_par, 110, 105), [0, 128, 0, 255], "bottom of image square is green");

        // 2. <image> embedding SVG with no width/height/viewBox and viewport units (50vw x 50vh in 200x200).
        let img_vp = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
                <image width="200" height="200"
                       href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><rect width='50vw' height='50vh' fill='rgb(0,128,0)'/></svg>"/>
            </svg>"##,
            200,
            200,
        );
        assert_eq!(pixel(&img_vp, 50, 50), [0, 128, 0, 255], "50vw x 50vh covers top-left 100x100");
        assert_eq!(pixel(&img_vp, 150, 150)[3], 0, "outside 50vw x 50vh is transparent");

        // 3. <image preserveAspectRatio="none"> follows animated viewBox in referenced SVG.
        let img_anim = render_str(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="220" height="120">
                <rect x="10" y="10" width="200" height="100" fill="red"/>
                <image x="10" y="10" width="200" height="100" preserveAspectRatio="none"
                       href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'><set attributeName='viewBox' to='50 0 50 100' begin='0.2s' fill='freeze'/><rect width='50' height='100' fill='red'/><rect x='50' width='50' height='100' fill='rgb(0,128,0)'/></svg>"/>
            </svg>"##,
            220,
            120,
        );
        assert_eq!(pixel(&img_anim, 30, 60), [0, 128, 0, 255], "animated viewBox stretches green half over left");
        assert_eq!(pixel(&img_anim, 180, 60), [0, 128, 0, 255], "animated viewBox stretches green half over right");
    }

    #[test]
    fn multibyte_utf8_prefix_checks_do_not_panic() {
        // Byte offset 5 lands inside the 3-byte U+FFFD char (bytes 3..6).
        let bad = "abc\u{FFFD})";
        assert_eq!(length_with_font(bad, 100.0, 16.0), None);
        assert_eq!(length_with_font(&format!("calc({bad})"), 100.0, 16.0), None);
        assert_eq!(path_data(bad), Some(bad));

        // End-to-end SVG render with non-ASCII gradient stop offset and path d.
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
                <defs><linearGradient id="g"><stop offset="{bad}" stop-color="red"/></linearGradient></defs>
                <rect width="32" height="32" fill="url(#g)"/>
                <path d="{bad}" fill="blue"/>
            </svg>"#
        );
        let parsed = Svg::parse(&svg).expect("svg parses");
        let img = parsed.render(32, 32);
        assert_eq!((img.width, img.height), (32, 32));
    }

    #[test]
    fn hsla_fast_path_and_linear_gradient_scanline_match_reference() {
        for raw in [
            "hsla(0, 100%, 50%, 0.5)",
            "hsla(120, 82%, 58%, 0.55)",
            "hsla(240, 90%, 72%, 80%)",
            "HSLA(359.5, 50%, 40%, 1)",
            "hsla(-60, 100%, 50%, 0.25)",
        ] {
            let fast = color_of(raw, Color::BLACK).expect("fast hsla");
            let decl = slop_css::parse_declarations(&format!("x: {raw}")).pop().unwrap();
            let slow = match parse_color(&decl.value).unwrap() {
                ColorValue::Color(c) => c,
                ColorValue::CurrentColor => Color::BLACK,
            };
            assert_eq!(fast, slow, "mismatch for {raw}");
        }

        // Compare 2-stop NonZero linear gradient fast scanline against EvenOdd general path.
        let svg_nz = r##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="40">
            <defs>
                <linearGradient id="g" x1="0%" y1="0%" x2="100%" y2="100%">
                    <stop offset="10%" stop-color="#4f9cff"/>
                    <stop offset="90%" stop-color="#ff5c93"/>
                </linearGradient>
            </defs>
            <circle cx="40" cy="20" r="18" fill="url(#g)" fill-opacity="0.65"/>
        </svg>"##;
        let svg_eo = svg_nz.replace(r#"fill-opacity="0.65""#, r#"fill-opacity="0.65" fill-rule="evenodd""#);
        let a = render_str(svg_nz, 80, 40);
        let b = render_str(&svg_eo, 80, 40);
        let max_diff = a.rgba.iter().zip(&b.rgba).map(|(&x, &y)| x.abs_diff(y)).max().unwrap_or(0);
        assert!(max_diff <= 1, "linear gradient fast scanline diverged from general path: max_diff={max_diff}");
    }
}
