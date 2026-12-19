//! Painting: the page's display list, the toolbar and the link status bar.
#![allow(dead_code)]

use slop_gfx::{Canvas, Color, FontKey, FontLibrary, rgb};
use slop_html::NodeId;
use slop_image::Image;
use slop_layout::{DisplayItem, LayoutResult};
use slop_style::Gradient;
use slop_svg::Svg;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

/// The tab strip's height.
pub const TAB_HEIGHT: f32 = 30.0;
/// Everything above the page: the tab strip and the toolbar.
pub const TOOLBAR_HEIGHT: f32 = TAB_HEIGHT + 44.0;
const TAB_W: f32 = 220.0;
const NEW_TAB_W: f32 = 32.0;
const TAB_STRIP_BG: Color = rgb(222, 225, 230);

const TEXT: Color = rgb(32, 33, 36);
const MUTED: Color = rgb(95, 99, 104);
const TOOLBAR_BG: Color = rgb(241, 243, 244);
const TOOLBAR_LINE: Color = rgb(218, 220, 224);
const FIELD_BG: Color = rgb(255, 255, 255);
const FIELD_BORDER: Color = rgb(200, 200, 200);
const FIELD_FOCUS: Color = rgb(26, 115, 232);
const SELECTION: Color = rgb(204, 224, 255);

pub fn ui_font(fonts: &mut FontLibrary) -> FontKey {
    fonts.key(&["segoe ui".to_string(), "inter".to_string(), "sans-serif".to_string()], false, false)
}

pub fn ui_font_bold(fonts: &mut FontLibrary) -> FontKey {
    fonts.key(&["segoe ui".to_string(), "inter".to_string(), "sans-serif".to_string()], true, false)
}

pub fn mono_font(fonts: &mut FontLibrary) -> FontKey {
    fonts.key(
        &["jetbrains mono".to_string(), "cascadia mono".to_string(), "consolas".to_string(), "dejavu sans mono".to_string(), "monospace".to_string()],
        false,
        false,
    )
}

/// Decoded multi-frame raster animation (animated WebP, GIF, APNG, JPEG XL).
#[derive(Clone)]
pub struct AnimatedPicture {
    pub frames: Arc<Vec<(Arc<Image>, u32)>>,
    /// 0 = loop forever.
    pub loop_count: u32,
    pub index: usize,
    pub loops_done: u32,
    pub frame_started: std::time::Instant,
}

impl AnimatedPicture {
    pub fn restarted(&self) -> AnimatedPicture {
        AnimatedPicture {
            frames: Arc::clone(&self.frames),
            loop_count: self.loop_count,
            index: 0,
            loops_done: 0,
            frame_started: std::time::Instant::now(),
        }
    }

    pub fn next_frame_in(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        if self.frames.len() <= 1 {
            return None;
        }
        if self.loop_count > 0 && self.loops_done >= self.loop_count {
            return None;
        }
        let delay = std::time::Duration::from_millis(u64::from(self.frames[self.index].1.max(16)));
        Some(delay.saturating_sub(now.saturating_duration_since(self.frame_started)))
    }

    pub fn advance(&mut self, now: std::time::Instant) -> Option<Arc<Image>> {
        if self.frames.len() <= 1 {
            return None;
        }
        if self.loop_count > 0 && self.loops_done >= self.loop_count {
            return None;
        }
        let delay = std::time::Duration::from_millis(u64::from(self.frames[self.index].1.max(16)));
        let elapsed = now.saturating_duration_since(self.frame_started);
        if elapsed < delay {
            return None;
        }
        let next = self.index + 1;
        if next >= self.frames.len() {
            self.loops_done = self.loops_done.saturating_add(1);
            if self.loop_count > 0 && self.loops_done >= self.loop_count {
                self.index = self.frames.len() - 1;
                return None;
            }
            self.index = 0;
        } else {
            self.index = next;
        }
        // Keep steady cadence for short jitter; reset to `now` if stalled longer.
        self.frame_started = if elapsed < delay * 2 {
            self.frame_started + delay
        } else {
            now
        };
        Some(Arc::clone(&self.frames[self.index].0))
    }
}

fn may_be_animated_raster(data: &[u8]) -> bool {
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return true;
    }
    // WebP VP8X header: byte 20 bit 0x02 is the animation flag.
    if data.len() >= 21
        && &data[0..4] == b"RIFF"
        && &data[8..12] == b"WEBP"
        && &data[12..16] == b"VP8X"
        && (data[20] & 0x02) != 0
    {
        return true;
    }
    // APNG: `acTL` chunk appears before the first `IDAT`.
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut pos = 8usize;
        while pos + 8 <= data.len() {
            let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
            let kind = &data[pos + 4..pos + 8];
            if kind == b"acTL" {
                return true;
            }
            if kind == b"IDAT" || kind == b"IEND" {
                break;
            }
            let Some(next) = pos.checked_add(12).and_then(|p| p.checked_add(len)) else {
                break;
            };
            pos = next;
        }
        return false;
    }
    matches!(slop_image::sniff(data), Some(slop_image::Format::JpegXl))
}

/// A decoded image. SVG files keep their vector form too, and are
/// re-rendered at the size they are drawn instead of being scaled.
/// Video frames on the GPU path carry raw planar YUV 4:2:0 (`yuv`) with an
/// empty `image.rgba` to avoid CPU colour conversion; CPU paint paths convert
/// lazily on demand.
#[derive(Clone)]
pub struct Picture {
    /// At the natural size (width/height are always valid; `rgba` may be empty
    /// when `yuv`, `nv12`, or `external` is present on the GPU path).
    /// Shared behind `Arc` so multiple `<img>` nodes with the same URL and
    /// `canvas_images` reuse one decoded pixel buffer instead of cloning RGBA.
    pub image: Arc<Image>,
    pub vector: Option<Arc<Svg>>,
    pub yuv: Option<Arc<crate::media::Yuv420Frame>>,
    pub nv12: Option<Arc<crate::media::Nv12Frame>>,
    /// Zero-copy shared GPU texture (WebGL / GPU 2D `<canvas>`).
    pub external: Option<slop_gpu::ExternalTexture>,
    pub animation: Option<AnimatedPicture>,
    /// Exif orientation (`1..=8`) that was applied during decode (default `1`).
    /// Used to undo orientation when CSS `image-orientation: none` is set.
    pub orientation: u8,
}

impl Picture {
    /// The natural size layout uses for a background or mask image; negative
    /// for an SVG with no size of its own (see `slop_layout::Resources`).
    pub fn background_size(&self) -> (f32, f32) {
        let (w, h) = (self.image.width as f32, self.image.height as f32);
        if let Some(v) = self.vector.as_ref().filter(|v| !v.has_natural_size()) {
            if v.has_intrinsic_ratio() { (-w.max(1.0), -h.max(1.0)) } else { (0.0, 0.0) }
        } else {
            (w, h)
        }
    }

    /// Three-part intrinsic sizing information for CSS backgrounds and masks
    /// (CSS Backgrounds 3 §3.9, CSS Images 3 §5.3).
    pub fn background_intrinsic_size(&self) -> slop_layout::IntrinsicSize {
        if let Some(svg) = &self.vector {
            let (width, height, ratio) = svg.intrinsic_size();
            slop_layout::IntrinsicSize { width, height, ratio }
        } else {
            slop_layout::IntrinsicSize::fixed(self.image.width as f32, self.image.height as f32)
        }
    }

    pub fn from_image(image: Image) -> Picture {
        Picture { image: Arc::new(image), vector: None, yuv: None, nv12: None, external: None, animation: None, orientation: 1 }
    }

    pub fn from_arc(image: Arc<Image>) -> Picture {
        Picture { image, vector: None, yuv: None, nv12: None, external: None, animation: None, orientation: 1 }
    }

    pub fn from_yuv(yuv: Arc<crate::media::Yuv420Frame>) -> Picture {
        Picture {
            image: Arc::new(Image { width: yuv.width, height: yuv.height, rgba: Vec::new() }),
            vector: None,
            yuv: Some(yuv),
            nv12: None,
            external: None,
            animation: None,
            orientation: 1,
        }
    }

    pub fn from_nv12(nv12: Arc<crate::media::Nv12Frame>) -> Picture {
        Picture {
            image: Arc::new(Image { width: nv12.width, height: nv12.height, rgba: Vec::new() }),
            vector: None,
            yuv: None,
            nv12: Some(nv12),
            external: None,
            animation: None,
            orientation: 1,
        }
    }

    pub fn from_external(ext: slop_gpu::ExternalTexture) -> Picture {
        Picture {
            image: Arc::new(Image { width: ext.width, height: ext.height, rgba: Vec::new() }),
            vector: None,
            yuv: None,
            nv12: None,
            external: Some(ext),
            animation: None,
            orientation: 1,
        }
    }

    /// Decode a raster image (including multi-frame animated WebP/GIF/APNG/JXL),
    /// or an SVG file rendered at its natural size.
    pub fn decode(data: &[u8]) -> Option<Picture> {
        let orientation = slop_image::sniff_orientation(data);
        if may_be_animated_raster(data)
            && let Ok(anim) = slop_image::decode_animation(data)
        {
            if anim.is_animated() {
                let frames: Vec<(Arc<Image>, u32)> = anim
                    .frames
                    .into_iter()
                    .map(|f| (Arc::new(f.image), f.delay_ms.max(16)))
                    .collect();
                let first = Arc::clone(&frames[0].0);
                return Some(Picture {
                    image: first,
                    vector: None,
                    yuv: None,
                    nv12: None,
                    external: None,
                    animation: Some(AnimatedPicture {
                        frames: Arc::new(frames),
                        loop_count: anim.loop_count,
                        index: 0,
                        loops_done: 0,
                        frame_started: std::time::Instant::now(),
                    }),
                    orientation,
                });
            }
            if let Some(first) = anim.frames.into_iter().next() {
                let mut pic = Picture::from_image(first.image);
                pic.orientation = orientation;
                return Some(pic);
            }
        }
        if let Ok(image) = slop_image::decode(data) {
            let mut pic = Picture::from_image(image);
            pic.orientation = orientation;
            return Some(pic);
        }
        if !slop_svg::sniff(data) {
            return None;
        }
        let svg = Svg::from_bytes(data)?;
        if svg.has_zero_dimension() {
            return Some(Picture {
                image: Arc::new(Image { width: 0, height: 0, rgba: Vec::new() }),
                vector: Some(Arc::new(svg)),
                yuv: None,
                nv12: None,
                external: None,
                animation: None,
                orientation: 1,
            });
        }
        let (w, h) = svg.natural_size();
        let size = |v: f32| v.round().clamp(1.0, 4096.0) as u32;
        Some(Picture {
            image: Arc::new(svg.render(size(w), size(h))),
            vector: Some(Arc::new(svg)),
            yuv: None,
            nv12: None,
            external: None,
            animation: None,
            orientation: 1,
        })
    }
}

/// Persistent or per-call cache for inline `<svg>` CSS rules derived from the
/// page's stylesheets. Borrowing the `OnceCell` stored on `Page` avoids
/// rebuilding `slop_svg::PageRules` from large stylesheets on every paint frame.
pub enum SvgRulesCache<'a> {
    Owned(std::cell::OnceCell<slop_svg::PageRules>),
    Borrowed(&'a std::cell::OnceCell<slop_svg::PageRules>),
}

impl Default for SvgRulesCache<'_> {
    fn default() -> Self {
        SvgRulesCache::Owned(std::cell::OnceCell::new())
    }
}

impl SvgRulesCache<'_> {
    #[inline]
    pub fn get_or_init(&self, f: impl FnOnce() -> slop_svg::PageRules) -> &slop_svg::PageRules {
        match self {
            SvgRulesCache::Owned(c) => c.get_or_init(f),
            SvgRulesCache::Borrowed(c) => c.get_or_init(f),
        }
    }
}

/// The decoded images a page shows.
#[derive(Default)]
pub struct PageImages<'a> {
    /// Temporary paint substitution. Intrinsic sizes and the page's actual
    /// image (including canvas readback) remain those of the original node.
    pub preview: Option<(NodeId, &'a Picture)>,
    pub nodes: Option<&'a HashMap<NodeId, Picture>>,
    pub urls: Option<&'a HashMap<String, Picture>>,
    /// The document, for inline `<svg>`, and the page's style sheets.
    pub dom: Option<&'a slop_html::Document>,
    /// Monotonic DOM version for caching inline `<svg>` content fingerprints
    /// across pure scroll/repaint frames (`0` disables fingerprint caching).
    pub dom_version: u64,
    pub sheets: Vec<&'a slop_css::Stylesheet>,
    /// The SVG rules of `sheets`, gathered at the first inline `<svg>` drawn.
    pub svg_rules: SvgRulesCache<'a>,
    /// The page's computed styles, for `var()` in inline SVG.
    pub styles: Option<&'a slop_style::StyleMap>,
    /// Live inner-container scroll offsets for zero-relayout `PushScroll` painting.
    pub element_scroll: Option<&'a HashMap<NodeId, slop_layout::ScrollOffset>>,
}

/// A gradient compared by value (with fast `Arc::ptr_eq` short-circuit) so
/// restyles that recreate identical `Arc<Gradient>` objects still hit the
/// rasterized gradient cache instead of re-rendering full-screen gradients.
#[derive(Clone)]
struct ByAddress(Arc<Gradient>, u32);

impl ByAddress {
    fn new(g: &Arc<Gradient>, scale: f32) -> Self {
        let s = if scale == 0.0 { 0 } else { scale.to_bits() };
        ByAddress(g.clone(), s)
    }
}

impl PartialEq for ByAddress {
    fn eq(&self, other: &Self) -> bool {
        self.1 == other.1 && (Arc::ptr_eq(&self.0, &other.0) || *self.0 == *other.0)
    }
}

impl Eq for ByAddress {}

impl std::hash::Hash for ByAddress {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        #[inline]
        fn fbits(v: f32) -> u32 {
            if v == 0.0 { 0 } else { v.to_bits() }
        }
        #[inline]
        fn hash_len<H: std::hash::Hasher>(l: &slop_style::Length, state: &mut H) {
            fbits(l.resolve(0.0)).hash(state);
            fbits(l.resolve(100.0)).hash(state);
        }
        #[inline]
        fn hash_stops<H: std::hash::Hasher>(stops: &[slop_style::ColorStop], state: &mut H) {
            stops.len().hash(state);
            for s in stops {
                (s.color.r, s.color.g, s.color.b, s.color.a).hash(state);
                match &s.rich {
                    Some(r) => {
                        1u8.hash(state);
                        r.space.hash(state);
                        for v in r.c {
                            v.to_bits().hash(state);
                        }
                        r.alpha.to_bits().hash(state);
                    }
                    None => 0u8.hash(state),
                }
                match &s.position {
                    Some(l) => {
                        1u8.hash(state);
                        hash_len(l, state);
                    }
                    None => 0u8.hash(state),
                }
                match &s.hint {
                    Some(l) => {
                        1u8.hash(state);
                        hash_len(l, state);
                    }
                    None => 0u8.hash(state),
                }
            }
        }
        self.1.hash(state);
        match &*self.0 {
            Gradient::Linear { angle, stops, repeating, interp } => {
                0u8.hash(state);
                repeating.hash(state);
                interp.hash(state);
                match angle {
                    slop_style::GradientAngle::Deg(d) => {
                        0u8.hash(state);
                        fbits(*d).hash(state);
                    }
                    slop_style::GradientAngle::Corner(x, y) => {
                        1u8.hash(state);
                        fbits(*x).hash(state);
                        fbits(*y).hash(state);
                    }
                }
                hash_stops(stops, state);
            }
            Gradient::Radial { circle, size, center, stops, repeating, interp } => {
                1u8.hash(state);
                circle.hash(state);
                repeating.hash(state);
                interp.hash(state);
                match size {
                    slop_style::RadialSize::ClosestSide => 0u8.hash(state),
                    slop_style::RadialSize::FarthestSide => 1u8.hash(state),
                    slop_style::RadialSize::ClosestCorner => 2u8.hash(state),
                    slop_style::RadialSize::FarthestCorner => 3u8.hash(state),
                    slop_style::RadialSize::Explicit(a, b) => {
                        4u8.hash(state);
                        hash_len(a, state);
                        hash_len(b, state);
                    }
                }
                hash_len(&center[0], state);
                hash_len(&center[1], state);
                hash_stops(stops, state);
            }
            Gradient::Conic { from_deg, center, stops, repeating, interp } => {
                2u8.hash(state);
                repeating.hash(state);
                interp.hash(state);
                fbits(*from_deg).hash(state);
                hash_len(&center[0], state);
                hash_len(&center[1], state);
                hash_stops(stops, state);
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Source {
    Node(NodeId),
    Url(Rc<str>),
    Gradient(ByAddress),
    /// Clipped sub-region `(full_w, full_h, ox, oy)` of a large CSS gradient.
    GradientRegion(ByAddress, u32, u32, i32, i32),
    /// An inline `<svg>` with its current colour and content fingerprint.
    Inline(NodeId, u32, u64),
}

/// What an inline `<svg>`'s picture depends on: its content
/// ([`inline_svg_fingerprint`]) and which sprite sheets its external
/// `<use>` elements have got. An icon drawn before its sheet came (an
/// out-of-process renderer paints while images still load) is then drawn
/// again once the sheet is here, instead of staying empty in the cache.
pub(crate) fn inline_svg_key(images: &PageImages, dom: &slop_html::Document, node: NodeId) -> u64 {
    let mut fp = inline_svg_fingerprint(dom, node);
    for n in dom.descendants(node) {
        if let Some(document) = crate::external_use(dom, n) {
            let sheet = images.nodes.and_then(|nodes| {
                nodes.iter().find_map(|(&m, p)| (crate::external_use(dom, m) == Some(document)).then_some(p.vector.as_ref()).flatten())
            });
            let sheet = sheet.map_or(0, |v| Arc::as_ptr(v) as usize as u64);
            fp = (fp ^ sheet).wrapping_mul(0x1000_0000_01b3);
        }
    }
    fp
}

/// Content fingerprint of an inline `<svg>` subtree (including local `#id`
/// `<use>` targets), so mutating an `<svg>` via JS invalidates CPU/GPU caches.
pub(crate) fn inline_svg_fingerprint(dom: &slop_html::Document, root: NodeId) -> u64 {
    fn feed(h: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x1000_0000_01b3);
        }
        *h ^= 0xff;
        *h = h.wrapping_mul(0x1000_0000_01b3);
    }
    fn walk(dom: &slop_html::Document, id: NodeId, h: &mut u64, use_depth: u8) {
        let Some(n) = dom.nodes.get(id) else { return };
        match &n.data {
            slop_html::NodeData::Element(e) => {
                feed(h, b"E");
                feed(h, e.name.as_bytes());
                for a in &e.attrs {
                    feed(h, a.name.as_bytes());
                    feed(h, a.value.as_bytes());
                }
                if e.name == "use" && use_depth < 2 {
                    if let Some(frag) = e.attr("href").or_else(|| e.attr("xlink:href")).and_then(|s| s.trim().strip_prefix('#')) {
                        if !frag.is_empty() {
                            if let Some(target) = dom.nodes.iter().enumerate().find_map(|(i, nd)| match &nd.data {
                                slop_html::NodeData::Element(te) if te.attr("id") == Some(frag) => Some(i),
                                _ => None,
                            }) {
                                feed(h, b"U");
                                walk(dom, target, h, use_depth + 1);
                            }
                        }
                    }
                }
                for &child in &n.children {
                    walk(dom, child, h, use_depth);
                }
                feed(h, b"/E");
            }
            slop_html::NodeData::Text(t) => {
                feed(h, b"T");
                feed(h, t.as_bytes());
            }
            _ => {}
        }
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (root as u64);
    walk(dom, root, &mut h, 0);
    h
}

/// Byte budgets for [`ScaledImages`] LRU caches (per tab/renderer).
const MAX_SCALED_BYTES: usize = 32 * 1024 * 1024;
const MAX_ROUNDED_BYTES: usize = 16 * 1024 * 1024;
const MAX_MASK_BYTES: usize = 8 * 1024 * 1024;
const MAX_LAYER_CACHE_BYTES: usize = 24 * 1024 * 1024;
const MAX_POLY_CACHE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LayerCacheKey {
    items_ptr: usize,
    items_len: usize,
    w: usize,
    h: usize,
    scale_bits: u32,
}

#[derive(Clone)]
struct CachedLayer {
    pixels: Arc<Vec<u32>>,
    /// Tight non-`VIDEO_HOLE` pixel bounds `(x0, y0, x1, y1)` within `w × h`.
    tight: Option<(usize, usize, usize, usize)>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PolyMaskKey {
    w: usize,
    h: usize,
    even_odd: bool,
    pts: Vec<[u32; 2]>,
}

#[derive(Default)]
struct FilterScratch {
    a: Vec<u16>,
    b: Vec<u16>,
    small: Vec<u16>,
    sums: Vec<u32>,
    xs: Vec<(usize, usize, u32)>,
}

#[derive(Default)]
struct BackdropScratch {
    small: Vec<u32>,
    tmp: Vec<u32>,
    sums: Vec<[u32; 3]>,
    src_x: Vec<usize>,
    src_y: Vec<usize>,
    xs: Vec<(usize, usize, u32)>,
}

/// Images scaled (and gradients rendered) at the sizes they are drawn at, so
/// repaints (scrolling) are cheap. Bounded by actual RGBA/coverage byte
/// budgets with LRU eviction instead of unbounded entry counts.
#[derive(Default)]
pub struct ScaledImages {
    cache: HashMap<(Source, u32, u32), (u64, Image)>,
    cache_bytes: usize,
    /// Cropped and rounded images: by image, full size, crop rectangle and radii.
    rounded: HashMap<(Source, u32, u32, [i32; 4], [i32; 4]), (u64, Image)>,
    rounded_bytes: usize,
    /// Coverage masks: rounded boxes, borders and shadows, by their device geometry.
    masks: HashMap<MaskKey, (u64, Mask)>,
    masks_bytes: usize,
    /// Per-(dom_ptr, dom_version) cache of `inline_svg_key(node)` fingerprints so
    /// pure scroll frames avoid walking & hashing every visible inline `<svg>`.
    inline_svg_fp: (usize, u64, HashMap<NodeId, u64>),
    /// Monotonic access tick for LRU eviction.
    tick: u64,
    /// Where each node's picture (a video's frame, an image) showed in the
    /// last whole paint: the device rectangle around its visible part, so a
    /// new video frame can repaint just that.
    placed: HashMap<NodeId, Clip>,
    /// Painting into a transform's scratch layers, whose coordinates are
    /// not the window's: `placed` is not recorded there.
    in_layer: u32,
    /// Videos whose pictures someone else draws (the browser, on the GPU):
    /// where they show, the painter leaves a hole of [`VIDEO_HOLE`] pixels
    /// instead, and records it in `holes`.
    pub punch: std::collections::HashSet<NodeId>,
    /// The holes left in the last paint: node, the device rectangle of the
    /// hole (clipped), and where the whole picture lies (x, y, w, h).
    pub holes: Vec<(NodeId, Clip, [f32; 4])>,
    /// Backdrop-filter rectangles that overlapped a video hole during the last
    /// paint (only these need software video fallback so the blur can read the
    /// video pixels).
    pub backdrop_over_holes: Vec<Clip>,
    /// Reusable scratch pixel buffers for `paint_transformed` layers so frames
    /// with many filtered/opacity/clipped cards avoid per-card heap allocations.
    scratch_layers: Vec<Vec<u32>>,
    /// Reusable scratch buffers for `apply_canvas_filter_chain` drop-shadow blur.
    filter_scratch: FilterScratch,
    /// Reusable scratch buffers for `blur_backdrop` so frosted-glass frames allocate nothing.
    backdrop_scratch: BackdropScratch,
    /// `LayoutResult::revision` for which `layer_cache` entries are valid.
    layer_cache_rev: u64,
    /// Cached premultiplied RGBA bitmaps (and tight non-empty bounds) of static
    /// filtered/clipped/opacity `paint_transformed` and `prepare_plane_3d` layers
    /// so scroll and opacity animation frames skip re-rendering unchanged cards.
    layer_cache: HashMap<LayerCacheKey, (u64, CachedLayer)>,
    layer_cache_bytes: usize,
    /// Cached `clip-path: polygon(...)` 8-bit coverage masks so repeated badges/cards
    /// with identical polygons rasterize `slop_svg::path::Mask` once.
    poly_cache: HashMap<PolyMaskKey, (u64, Arc<Vec<u8>>)>,
    poly_cache_bytes: usize,
    /// Cached spatial chunk index and scroll-blit metadata for `page.items`.
    display_index_seen_rev: u64,
    display_index_rev: u64,
    display_index_ptr: usize,
    display_index_len: usize,
    display_index: Option<Arc<DisplayIndex>>,
}

const DISPLAY_CHUNK_MIN_ITEMS: usize = 64;
const DISPLAY_INDEX_MIN_ITEMS: usize = 128;

#[derive(Clone, Copy, Debug)]
struct DisplayChunk {
    start: usize,
    end: usize,
    min_y: f32,
    max_y: f32,
}

#[derive(Clone, Debug)]
struct StickyBlitInfo {
    box_rect: [f32; 4],
    cb_rect: [f32; 4],
    top: Option<f32>,
    bottom: Option<f32>,
    left: Option<f32>,
    right: Option<f32>,
    rtl: bool,
    /// Conservative union of all items inside `PushSticky..PopSticky` at `dy == 0`,
    /// in document CSS coordinates `[x0, y0, x1, y1]`.
    paint_bounds: [f32; 4],
    /// Whether this sticky block contains a `DisplayItem::Backdrop`.
    has_backdrop: bool,
}

struct DisplayIndex {
    chunks: Vec<DisplayChunk>,
    /// Keyed by `PushScroll` absolute index in `page.items`: `(pop_scroll_idx, sub_chunks)`.
    scroll_chunks: HashMap<usize, (usize, Vec<DisplayChunk>)>,
    /// Conservative viewport CSS bounding boxes `[x0, y0, x1, y1]` of all `PushFixed` blocks.
    fixed_rects: Vec<[f32; 4]>,
    /// Conservative viewport CSS bounding boxes `[x0, y0, x1, y1]` of `PushFixed` blocks that contain a `Backdrop`.
    fixed_backdrops: Vec<[f32; 4]>,
    stickies: Vec<StickyBlitInfo>,
    /// Document CSS bounding boxes `[x0, y0, x1, y1]` of non-fixed, non-sticky `Backdrop` items.
    scrolled_backdrops: Vec<[f32; 4]>,
    /// True when a `Backdrop` exists inside a scroll container or an unbounds-able
    /// fixed/sticky/transformed subtree so partial-damage paints must fall back to full paint.
    has_unbounded_backdrop: bool,
    can_scroll_blit: bool,
}

#[inline]
fn union_css_bounds(acc: &mut Option<[f32; 4]>, b: [f32; 4]) {
    if b[2] <= b[0] || b[3] <= b[1] {
        return;
    }
    match acc {
        None => *acc = Some(b),
        Some(a) => {
            a[0] = a[0].min(b[0]);
            a[1] = a[1].min(b[1]);
            a[2] = a[2].max(b[2]);
            a[3] = a[3].max(b[3]);
        }
    }
}

fn leaf_item_css_bounds(item: &DisplayItem) -> Option<[f32; 4]> {
    match item {
        DisplayItem::Rect { x, y, w, h, alpha, .. } | DisplayItem::RoundRect { x, y, w, h, alpha, .. } => {
            if *alpha == 0 || *w <= 0.0 || *h <= 0.0 {
                None
            } else {
                Some([*x - 1.0, *y - 1.0, *x + *w + 1.0, *y + *h + 1.0])
            }
        }
        DisplayItem::Backdrop { x, y, w, h, .. }
        | DisplayItem::Image { x, y, w, h, .. }
        | DisplayItem::Svg { x, y, w, h, .. }
        | DisplayItem::Picture { x, y, w, h, .. }
        | DisplayItem::Gradient { x, y, w, h, .. }
        | DisplayItem::Border { x, y, w, h, .. }
        | DisplayItem::GapRule { x, y, w, h, .. } => {
            if *w <= 0.0 || *h <= 0.0 {
                None
            } else {
                Some([*x - 1.0, *y - 1.0, *x + *w + 1.0, *y + *h + 1.0])
            }
        }
        DisplayItem::Shadow { x, y, w, h, dx, dy, blur, spread, inset, .. } => {
            if *w <= 0.0 || *h <= 0.0 {
                None
            } else if *inset {
                Some([*x - 1.0, *y - 1.0, *x + *w + 1.0, *y + *h + 1.0])
            } else {
                let r = (*blur * 1.5).ceil() + spread.abs() + dx.abs().max(dy.abs()) + 3.0;
                Some([*x - r, *y - r, *x + *w + r, *y + *h + r])
            }
        }
        DisplayItem::BorderImage(bi) => {
            let [ax, ay, aw, ah] = bi.area();
            if aw <= 0.0 || ah <= 0.0 {
                None
            } else {
                Some([ax - 1.0, ay - 1.0, ax + aw + 1.0, ay + ah + 1.0])
            }
        }
        DisplayItem::Text { x, baseline, text, size, .. } => {
            if text.is_empty() || *size <= 0.0 {
                None
            } else {
                let est_w = (text.chars().count() as f32).max(1.0) * size * 1.25 + size * 2.0;
                Some([*x - size * 0.5, *baseline - *size * 1.35 - 2.0, *x + est_w, *baseline + *size * 0.45 + 2.0])
            }
        }
        DisplayItem::Backgrounds { paint, .. } => {
            if paint[2] <= 0.0 || paint[3] <= 0.0 {
                None
            } else {
                Some([paint[0] - 1.0, paint[1] - 1.0, paint[0] + paint[2] + 1.0, paint[1] + paint[3] + 1.0])
            }
        }
        _ => None,
    }
}

fn find_matching_pop(items: &[DisplayItem], start: usize, end_limit: usize, kind: u8) -> usize {
    let mut depth = 1usize;
    let mut i = start;
    while i < end_limit {
        match (&items[i], kind) {
            (DisplayItem::PushTransform(_), 0) => depth += 1,
            (DisplayItem::PopTransform, 0) => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            (DisplayItem::PushFixed, 1) => depth += 1,
            (DisplayItem::PopFixed, 1) => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            (DisplayItem::PushSticky { .. }, 2) => depth += 1,
            (DisplayItem::PopSticky, 2) => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            (DisplayItem::PushScroll { .. }, 3) => depth += 1,
            (DisplayItem::PopScroll, 3) => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            (DisplayItem::PushClip { .. }, 4) => depth += 1,
            (DisplayItem::PopClip, 4) => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    end_limit
}

fn transform_subtree_css_bounds(items: &[DisplayItem], inner_start: usize, inner_end: usize, t: &slop_layout::Transform) -> Option<[f32; 4]> {
    if t.matrix3d.is_some() || t.preserve_3d || t.backface_hidden || t.node.is_some() || t.mask.is_some() {
        return None;
    }
    let inner = &items[inner_start..inner_end];
    if inner.iter().any(|it| matches!(it, DisplayItem::PushFixed | DisplayItem::PushSticky { .. } | DisplayItem::PushScroll { .. })) {
        return None;
    }
    let [bx, by, bw, bh] = effective_transform_bounds(inner, t.bounds);
    let pad = 2.0 + t.filter.as_deref().map_or(0.0, |ops| filter_pad_css(ops, t.bounds[2], t.bounds[3]));
    let (x0, y0, x1, y1) = (bx - pad, by - pad, bx + bw + pad, by + bh + pad);
    let [m_a, m_b, m_c, m_d] = t.matrix;
    let (ox, oy) = (t.origin[0], t.origin[1]);
    let (tx, ty) = (t.translate[0], t.translate[1]);
    let map = |x: f32, y: f32| (ox + tx + m_a * (x - ox) + m_c * (y - oy), oy + ty + m_b * (x - ox) + m_d * (y - oy));
    let corners = [map(x0, y0), map(x1, y0), map(x0, y1), map(x1, y1)];
    let mut min_x = corners.iter().map(|c| c.0).fold(f32::INFINITY, f32::min) - 2.0;
    let mut min_y = corners.iter().map(|c| c.1).fold(f32::INFINITY, f32::min) - 2.0;
    let mut max_x = corners.iter().map(|c| c.0).fold(f32::NEG_INFINITY, f32::max) + 2.0;
    let mut max_y = corners.iter().map(|c| c.1).fold(f32::NEG_INFINITY, f32::max) + 2.0;
    if (bw + 2.0 * pad) * (bh + 2.0 * pad) > 2_000_000.0 {
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    }
    Some([min_x, min_y, max_x, max_y])
}

fn slice_css_bounds(items: &[DisplayItem], start: usize, end: usize) -> Option<Option<[f32; 4]>> {
    let mut acc: Option<[f32; 4]> = None;
    let mut i = start;
    while i < end {
        match &items[i] {
            DisplayItem::PushFixed | DisplayItem::PushSticky { .. } | DisplayItem::PushScroll { .. } => {
                return None;
            }
            DisplayItem::PushTransform(t) => {
                let pop = find_matching_pop(items, i + 1, end, 0);
                let b = transform_subtree_css_bounds(items, i + 1, pop, t)?;
                union_css_bounds(&mut acc, b);
                i = (pop + 1).min(end);
            }
            item => {
                if let Some(b) = leaf_item_css_bounds(item) {
                    union_css_bounds(&mut acc, b);
                }
                i += 1;
            }
        }
    }
    Some(acc)
}

#[allow(clippy::too_many_arguments)]
fn scan_clipped_subtree(
    items: &[DisplayItem],
    start: usize,
    end: usize,
    collect_meta: bool,
    scroll_chunks: &mut HashMap<usize, (usize, Vec<DisplayChunk>)>,
    fixed_rects: &mut Vec<[f32; 4]>,
    fixed_backdrops: &mut Vec<[f32; 4]>,
    stickies: &mut Vec<StickyBlitInfo>,
    scrolled_backdrops: &mut Vec<[f32; 4]>,
    has_unbounded_backdrop: &mut bool,
    can_scroll_blit: &mut bool,
) -> (bool, f32, f32) {
    let mut always_visit = false;
    let mut extra_min_y = f32::INFINITY;
    let mut extra_max_y = f32::NEG_INFINITY;
    let mut i = start;
    while i < end {
        match &items[i] {
            DisplayItem::PushFixed => {
                let pop = find_matching_pop(items, i + 1, end, 1);
                always_visit = true;
                if collect_meta {
                    let has_backdrop = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }));
                    match slice_css_bounds(items, i + 1, pop) {
                        Some(Some(b)) => {
                            fixed_rects.push(b);
                            if has_backdrop {
                                fixed_backdrops.push(b);
                            }
                        }
                        Some(None) => {}
                        None => {
                            *can_scroll_blit = false;
                            if has_backdrop {
                                *has_unbounded_backdrop = true;
                            }
                        }
                    }
                }
                i = (pop + 1).min(end);
            }
            DisplayItem::PushSticky { box_rect, cb_rect, top, bottom, left, right, rtl } => {
                let pop = find_matching_pop(items, i + 1, end, 2);
                if collect_meta {
                    let has_backdrop = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }));
                    match slice_css_bounds(items, i + 1, pop) {
                        Some(mut b_opt) => {
                            union_css_bounds(&mut b_opt, [box_rect[0], box_rect[1], box_rect[0] + box_rect[2], box_rect[1] + box_rect[3]]);
                            if let Some(b) = b_opt {
                                stickies.push(StickyBlitInfo {
                                    box_rect: *box_rect,
                                    cb_rect: *cb_rect,
                                    top: *top,
                                    bottom: *bottom,
                                    left: *left,
                                    right: *right,
                                    rtl: *rtl,
                                    paint_bounds: b,
                                    has_backdrop,
                                });
                                let min_pos = cb_rect[1].min(box_rect[1]);
                                let max_pos = (cb_rect[1] + cb_rect[3] - box_rect[3]).max(box_rect[1]);
                                extra_min_y = extra_min_y.min(b[1] + (min_pos - box_rect[1]) - 2.0);
                                extra_max_y = extra_max_y.max(b[3] + (max_pos - box_rect[1]) + 2.0);
                            }
                        }
                        None => {
                            *can_scroll_blit = false;
                            if has_backdrop {
                                *has_unbounded_backdrop = true;
                            }
                            always_visit = true;
                        }
                    }
                } else {
                    always_visit = true;
                }
                i = (pop + 1).min(end);
            }
            DisplayItem::PushScroll { .. } => {
                let pop = find_matching_pop(items, i + 1, end, 3);
                always_visit = true;
                if collect_meta {
                    let has_backdrop = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }));
                    if has_backdrop {
                        *has_unbounded_backdrop = true;
                    }
                    if has_backdrop || items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::PushFixed | DisplayItem::PushSticky { .. })) {
                        *can_scroll_blit = false;
                    }
                    if pop.saturating_sub(i + 1) >= DISPLAY_INDEX_MIN_ITEMS {
                        let sub = build_chunks_range(
                            items,
                            i + 1,
                            pop,
                            false,
                            scroll_chunks,
                            fixed_rects,
                            fixed_backdrops,
                            stickies,
                            scrolled_backdrops,
                            has_unbounded_backdrop,
                            can_scroll_blit,
                        );
                        scroll_chunks.insert(i, (pop, sub));
                    }
                }
                i = (pop + 1).min(end);
            }
            DisplayItem::PushTransform(t) => {
                let pop = find_matching_pop(items, i + 1, end, 0);
                let has_special = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::PushFixed | DisplayItem::PushSticky { .. } | DisplayItem::PushScroll { .. }));
                let has_backdrop = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }));
                if has_special {
                    *can_scroll_blit = false;
                    if has_backdrop && collect_meta {
                        *has_unbounded_backdrop = true;
                    }
                    always_visit = true;
                } else if has_backdrop && collect_meta {
                    match transform_subtree_css_bounds(items, i + 1, pop, t) {
                        Some(b) => scrolled_backdrops.push(b),
                        None => {
                            *can_scroll_blit = false;
                            *has_unbounded_backdrop = true;
                        }
                    }
                }
                i = (pop + 1).min(end);
            }
            DisplayItem::Backdrop { x, y, w, h, .. } => {
                if collect_meta && *w > 0.0 && *h > 0.0 {
                    scrolled_backdrops.push([*x - 1.0, *y - 1.0, *x + *w + 1.0, *y + *h + 1.0]);
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    (always_visit, extra_min_y, extra_max_y)
}

#[allow(clippy::too_many_arguments)]
fn build_chunks_range(
    items: &[DisplayItem],
    range_start: usize,
    range_end: usize,
    collect_meta: bool,
    scroll_chunks: &mut HashMap<usize, (usize, Vec<DisplayChunk>)>,
    fixed_rects: &mut Vec<[f32; 4]>,
    fixed_backdrops: &mut Vec<[f32; 4]>,
    stickies: &mut Vec<StickyBlitInfo>,
    scrolled_backdrops: &mut Vec<[f32; 4]>,
    has_unbounded_backdrop: &mut bool,
    can_scroll_blit: &mut bool,
) -> Vec<DisplayChunk> {
    let mut chunks = Vec::with_capacity((range_end.saturating_sub(range_start)) / DISPLAY_CHUNK_MIN_ITEMS + 1);
    let mut chunk_start = range_start;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut i = range_start;
    while i < range_end {
        match &items[i] {
            DisplayItem::PushFixed => {
                let pop = find_matching_pop(items, i + 1, range_end, 1);
                min_y = f32::NEG_INFINITY;
                max_y = f32::INFINITY;
                if collect_meta {
                    let has_backdrop = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }));
                    match slice_css_bounds(items, i + 1, pop) {
                        Some(Some(b)) => {
                            fixed_rects.push(b);
                            if has_backdrop {
                                fixed_backdrops.push(b);
                            }
                        }
                        Some(None) => {}
                        None => {
                            *can_scroll_blit = false;
                            if has_backdrop {
                                *has_unbounded_backdrop = true;
                            }
                        }
                    }
                }
                i = (pop + 1).min(range_end);
            }
            DisplayItem::PushSticky { box_rect, cb_rect, top, bottom, left, right, rtl } => {
                let pop = find_matching_pop(items, i + 1, range_end, 2);
                if collect_meta {
                    let has_backdrop = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }));
                    match slice_css_bounds(items, i + 1, pop) {
                        Some(mut b_opt) => {
                            union_css_bounds(&mut b_opt, [box_rect[0], box_rect[1], box_rect[0] + box_rect[2], box_rect[1] + box_rect[3]]);
                            if let Some(b) = b_opt {
                                stickies.push(StickyBlitInfo {
                                    box_rect: *box_rect,
                                    cb_rect: *cb_rect,
                                    top: *top,
                                    bottom: *bottom,
                                    left: *left,
                                    right: *right,
                                    rtl: *rtl,
                                    paint_bounds: b,
                                    has_backdrop,
                                });
                                let min_pos = cb_rect[1].min(box_rect[1]);
                                let max_pos = (cb_rect[1] + cb_rect[3] - box_rect[3]).max(box_rect[1]);
                                min_y = min_y.min(b[1] + (min_pos - box_rect[1]) - 2.0);
                                max_y = max_y.max(b[3] + (max_pos - box_rect[1]) + 2.0);
                            }
                        }
                        None => {
                            *can_scroll_blit = false;
                            if has_backdrop {
                                *has_unbounded_backdrop = true;
                            }
                            min_y = f32::NEG_INFINITY;
                            max_y = f32::INFINITY;
                        }
                    }
                } else {
                    min_y = f32::NEG_INFINITY;
                    max_y = f32::INFINITY;
                }
                i = (pop + 1).min(range_end);
            }
            DisplayItem::PushScroll { .. } => {
                let pop = find_matching_pop(items, i + 1, range_end, 3);
                min_y = f32::NEG_INFINITY;
                max_y = f32::INFINITY;
                if collect_meta {
                    let has_backdrop = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }));
                    if has_backdrop {
                        *has_unbounded_backdrop = true;
                    }
                    if has_backdrop || items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::PushFixed | DisplayItem::PushSticky { .. })) {
                        *can_scroll_blit = false;
                    }
                    if pop.saturating_sub(i + 1) >= DISPLAY_INDEX_MIN_ITEMS {
                        let sub = build_chunks_range(
                            items,
                            i + 1,
                            pop,
                            false,
                            scroll_chunks,
                            fixed_rects,
                            fixed_backdrops,
                            stickies,
                            scrolled_backdrops,
                            has_unbounded_backdrop,
                            can_scroll_blit,
                        );
                        scroll_chunks.insert(i, (pop, sub));
                    }
                }
                i = (pop + 1).min(range_end);
            }
            DisplayItem::PushTransform(t) => {
                let pop = find_matching_pop(items, i + 1, range_end, 0);
                let has_special = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::PushFixed | DisplayItem::PushSticky { .. } | DisplayItem::PushScroll { .. }));
                let has_backdrop = items[i + 1..pop].iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }));
                if has_special {
                    if collect_meta {
                        *can_scroll_blit = false;
                        if has_backdrop {
                            *has_unbounded_backdrop = true;
                        }
                    }
                    min_y = f32::NEG_INFINITY;
                    max_y = f32::INFINITY;
                } else {
                    match transform_subtree_css_bounds(items, i + 1, pop, t) {
                        Some(b) => {
                            if has_backdrop && collect_meta {
                                scrolled_backdrops.push(b);
                            }
                            min_y = min_y.min(b[1]);
                            max_y = max_y.max(b[3]);
                        }
                        None => {
                            if has_backdrop && collect_meta {
                                *can_scroll_blit = false;
                                *has_unbounded_backdrop = true;
                            }
                            min_y = f32::NEG_INFINITY;
                            max_y = f32::INFINITY;
                        }
                    }
                }
                i = (pop + 1).min(range_end);
            }
            DisplayItem::PushClip { y, h, .. } => {
                let pop = find_matching_pop(items, i + 1, range_end, 4);
                let (always_visit, extra_min_y, extra_max_y) = scan_clipped_subtree(
                    items,
                    i + 1,
                    pop,
                    collect_meta,
                    scroll_chunks,
                    fixed_rects,
                    fixed_backdrops,
                    stickies,
                    scrolled_backdrops,
                    has_unbounded_backdrop,
                    can_scroll_blit,
                );
                if always_visit {
                    min_y = f32::NEG_INFINITY;
                    max_y = f32::INFINITY;
                } else {
                    min_y = min_y.min(*y - 2.0).min(extra_min_y);
                    max_y = max_y.max(*y + *h + 2.0).max(extra_max_y);
                }
                i = (pop + 1).min(range_end);
            }
            DisplayItem::Backdrop { x, y, w, h, .. } => {
                if collect_meta && *w > 0.0 && *h > 0.0 {
                    scrolled_backdrops.push([*x - 1.0, *y - 1.0, *x + *w + 1.0, *y + *h + 1.0]);
                }
                min_y = min_y.min(*y - 1.0);
                max_y = max_y.max(*y + *h + 1.0);
                i += 1;
            }
            item => {
                if let Some(b) = leaf_item_css_bounds(item) {
                    min_y = min_y.min(b[1]);
                    max_y = max_y.max(b[3]);
                }
                i += 1;
            }
        }
        if i - chunk_start >= DISPLAY_CHUNK_MIN_ITEMS || i >= range_end {
            chunks.push(DisplayChunk { start: chunk_start, end: i, min_y, max_y });
            chunk_start = i;
            min_y = f32::INFINITY;
            max_y = f32::NEG_INFINITY;
        }
    }
    chunks
}

fn build_display_index(items: &[DisplayItem]) -> DisplayIndex {
    let mut scroll_chunks = HashMap::new();
    let mut fixed_rects = Vec::new();
    let mut fixed_backdrops = Vec::new();
    let mut stickies = Vec::new();
    let mut scrolled_backdrops = Vec::new();
    let mut has_unbounded_backdrop = false;
    let mut can_scroll_blit = true;
    let chunks = build_chunks_range(
        items,
        0,
        items.len(),
        true,
        &mut scroll_chunks,
        &mut fixed_rects,
        &mut fixed_backdrops,
        &mut stickies,
        &mut scrolled_backdrops,
        &mut has_unbounded_backdrop,
        &mut can_scroll_blit,
    );
    DisplayIndex {
        chunks,
        scroll_chunks,
        fixed_rects,
        fixed_backdrops,
        stickies,
        scrolled_backdrops,
        has_unbounded_backdrop,
        can_scroll_blit,
    }
}

/// Expand a partial-paint device-pixel damage rectangle to cover any
/// overlapping `backdrop-filter` elements in full, so `blur_backdrop` never
/// samples previously composited glass pixels across a partial clip boundary.
/// Returns `None` if an unbounded backdrop requires a full-viewport paint.
pub fn expand_partial_damage_for_backdrops(
    page: &LayoutResult,
    scaled: &mut ScaledImages,
    rect: (i32, i32, i32, i32),
    scroll_y: f32,
    scale: f32,
    vp_w_px: i32,
    vp_h_px: i32,
) -> Option<(i32, i32, i32, i32)> {
    if vp_w_px <= 0 || vp_h_px <= 0 {
        return Some(rect);
    }
    if page.items.len() < DISPLAY_INDEX_MIN_ITEMS
        && !scaled.has_display_index_for(page)
        && !page.items.iter().any(|it| matches!(it, DisplayItem::Backdrop { .. }))
    {
        return Some(rect);
    }
    let idx = scaled.get_or_build_display_index(page);
    if idx.has_unbounded_backdrop {
        return None;
    }
    let has_sticky_bd = idx.stickies.iter().any(|s| s.has_backdrop);
    if idx.scrolled_backdrops.is_empty() && idx.fixed_backdrops.is_empty() && !has_sticky_bd {
        return Some(rect);
    }
    let clip_vp = |x0: i32, y0: i32, x1: i32, y1: i32| -> Option<(i32, i32, i32, i32)> {
        let cx0 = x0.max(0);
        let cy0 = y0.max(0);
        let cx1 = x1.min(vp_w_px);
        let cy1 = y1.min(vp_h_px);
        (cx1 > cx0 && cy1 > cy0).then_some((cx0, cy0, cx1 - cx0, cy1 - cy0))
    };
    let mut cur = clip_vp(rect.0, rect.1, rect.0 + rect.2, rect.1 + rect.3)?;
    let vp_w_css = vp_w_px as f32 / scale;
    let vp_h_css = vp_h_px as f32 / scale;
    let mut expanded = true;
    while expanded {
        expanded = false;
        let mut try_expand = |nr: (i32, i32, i32, i32)| {
            let (cx, cy, cw, ch) = cur;
            let overlaps = cx < nr.0 + nr.2 && nr.0 < cx + cw && cy < nr.1 + nr.3 && nr.1 < cy + ch;
            if !overlaps {
                return;
            }
            let ux0 = cx.min(nr.0);
            let uy0 = cy.min(nr.1);
            let ux1 = (cx + cw).max(nr.0 + nr.2);
            let uy1 = (cy + ch).max(nr.1 + nr.3);
            let next = (ux0, uy0, ux1 - ux0, uy1 - uy0);
            if next != cur {
                cur = next;
                expanded = true;
            }
        };
        for &[bx0, by0, bx1, by1] in &idx.scrolled_backdrops {
            if let Some(nr) = clip_vp(
                (bx0 * scale).floor() as i32 - 2,
                ((by0 - scroll_y) * scale).floor() as i32 - 2,
                (bx1 * scale).ceil() as i32 + 2,
                ((by1 - scroll_y) * scale).ceil() as i32 + 2,
            ) {
                try_expand(nr);
            }
        }
        for &[fx0, fy0, fx1, fy1] in &idx.fixed_backdrops {
            if let Some(nr) = clip_vp(
                (fx0 * scale).floor() as i32 - 2,
                (fy0 * scale).floor() as i32 - 2,
                (fx1 * scale).ceil() as i32 + 2,
                (fy1 * scale).ceil() as i32 + 2,
            ) {
                try_expand(nr);
            }
        }
        if has_sticky_bd {
            for s in &idx.stickies {
                if !s.has_backdrop {
                    continue;
                }
                let (sdx, sdy) = slop_layout::sticky_offset(
                    s.box_rect, s.cb_rect, s.top, s.bottom, s.left, s.right, s.rtl,
                    0.0, scroll_y, vp_w_css, vp_h_css,
                );
                let [bx0, by0, bx1, by1] = s.paint_bounds;
                if let Some(nr) = clip_vp(
                    ((bx0 + sdx) * scale).floor() as i32 - 2,
                    ((by0 + sdy - scroll_y) * scale).floor() as i32 - 2,
                    ((bx1 + sdx) * scale).ceil() as i32 + 2,
                    ((by1 + sdy - scroll_y) * scale).ceil() as i32 + 2,
                ) {
                    try_expand(nr);
                }
            }
        }
    }
    Some(cur)
}

/// Whether any `position: sticky` subtree's painted bounds at `scroll_y`
/// overlap `rect` (in device pixels). Used to keep GPU video scroll-blit
/// conservative when a video is inside or overlapped by a sticky container.
pub fn has_sticky_overlapping(
    page: &LayoutResult,
    scaled: &mut ScaledImages,
    scroll_y: f32,
    scale: f32,
    vp_w_px: i32,
    vp_h_px: i32,
    rect: (i32, i32, i32, i32),
) -> bool {
    let idx = scaled.get_or_build_display_index(page);
    if idx.stickies.is_empty() {
        return false;
    }
    let vp_w_css = vp_w_px as f32 / scale;
    let vp_h_css = vp_h_px as f32 / scale;
    let (rx0, ry0, rx1, ry1) = (rect.0, rect.1, rect.0 + rect.2, rect.1 + rect.3);
    for s in &idx.stickies {
        let (sdx, sdy) = slop_layout::sticky_offset(
            s.box_rect, s.cb_rect, s.top, s.bottom, s.left, s.right, s.rtl,
            0.0, scroll_y, vp_w_css, vp_h_css,
        );
        let [bx0, by0, bx1, by1] = s.paint_bounds;
        let sx0 = ((bx0 + sdx) * scale).floor() as i32 - 2;
        let sy0 = ((by0 + sdy - scroll_y) * scale).floor() as i32 - 2;
        let sx1 = ((bx1 + sdx) * scale).ceil() as i32 + 2;
        let sy1 = ((by1 + sdy - scroll_y) * scale).ceil() as i32 + 2;
        if rx0.max(sx0) < rx1.min(sx1) && ry0.max(sy0) < ry1.min(sy1) {
            return true;
        }
    }
    false
}

/// Plan a viewport scroll-blit from `old_scroll_y` to `new_scroll_y` (whose
/// integer device pixel delta is `dy_px != 0`). Returns a list of pairwise-
/// disjoint device-pixel dirty rectangles to repaint after shifting the
/// preserved rows in `Canvas::pixels` by `-dy_px`, or `None` if a full-viewport
/// paint is required or cheaper.
#[allow(clippy::too_many_arguments)]
pub fn plan_scroll_blit(
    page: &LayoutResult,
    scaled: &mut ScaledImages,
    old_scroll_y: f32,
    new_scroll_y: f32,
    dy_px: i32,
    scale: f32,
    vp_w_px: i32,
    vp_h_px: i32,
    extra_dirty: &[(i32, i32, i32, i32)],
) -> Option<Vec<(i32, i32, i32, i32)>> {
    if dy_px == 0 || dy_px.abs() >= vp_h_px || vp_w_px <= 0 || vp_h_px <= 0 {
        return None;
    }
    let idx = scaled.get_or_build_display_index(page);
    if !idx.can_scroll_blit {
        return None;
    }
    let clip_vp = |x0: i32, y0: i32, x1: i32, y1: i32| -> Option<(i32, i32, i32, i32)> {
        let cx0 = x0.max(0);
        let cy0 = y0.max(0);
        let cx1 = x1.min(vp_w_px);
        let cy1 = y1.min(vp_h_px);
        (cx1 > cx0 && cy1 > cy0).then_some((cx0, cy0, cx1 - cx0, cy1 - cy0))
    };

    let mut dirty: Vec<(i32, i32, i32, i32)> = Vec::with_capacity(8 + extra_dirty.len());
    // 1. Newly exposed strip at bottom (scrolling down) or top (scrolling up).
    if dy_px > 0 {
        dirty.push((0, vp_h_px - dy_px, vp_w_px, dy_px));
    } else {
        dirty.push((0, 0, vp_w_px, -dy_px));
    }

    // 2. Any extra dirty rectangles (e.g. an inner `ElementScroll` on the same frame).
    for &(ex, ey, ew, eh) in extra_dirty {
        if let Some(r) = clip_vp(ex, ey, ex + ew, ey + eh) {
            dirty.push(r);
        }
    }

    // 3. `position: fixed` overlays: repaint both where their shifted ghost landed
    //    and where they sit now.
    for &[fx0, fy0, fx1, fy1] in &idx.fixed_rects {
        let rx0 = (fx0 * scale).floor() as i32 - 2;
        let ry0 = (fy0 * scale).floor() as i32 - 2;
        let rx1 = (fx1 * scale).ceil() as i32 + 2;
        let ry1 = (fy1 * scale).ceil() as i32 + 2;
        if let Some(r) = clip_vp(rx0, ry0, rx1, ry1) {
            dirty.push(r);
        }
        if let Some(r) = clip_vp(rx0, ry0 - dy_px, rx1, ry1 - dy_px) {
            dirty.push(r);
        }
    }

    // 4. `position: sticky` elements whose sticky offset changed during this scroll step.
    let vp_w_css = vp_w_px as f32 / scale;
    let vp_h_css = vp_h_px as f32 / scale;
    for s in &idx.stickies {
        let (_, old_sdy) = slop_layout::sticky_offset(
            s.box_rect, s.cb_rect, s.top, s.bottom, s.left, s.right, s.rtl,
            0.0, old_scroll_y, vp_w_css, vp_h_css,
        );
        let (_, new_sdy) = slop_layout::sticky_offset(
            s.box_rect, s.cb_rect, s.top, s.bottom, s.left, s.right, s.rtl,
            0.0, new_scroll_y, vp_w_css, vp_h_css,
        );
        if (new_sdy - old_sdy).abs() > 1e-4 {
            let [bx0, by0, bx1, by1] = s.paint_bounds;
            let rx0 = (bx0 * scale).floor() as i32 - 2;
            let rx1 = (bx1 * scale).ceil() as i32 + 2;
            let old_y0 = ((by0 + old_sdy - old_scroll_y) * scale).floor() as i32 - 2;
            let old_y1 = ((by1 + old_sdy - old_scroll_y) * scale).ceil() as i32 + 2;
            if let Some(r) = clip_vp(rx0, old_y0 - dy_px, rx1, old_y1 - dy_px) {
                dirty.push(r);
            }
            let new_y0 = ((by0 + new_sdy - new_scroll_y) * scale).floor() as i32 - 2;
            let new_y1 = ((by1 + new_sdy - new_scroll_y) * scale).ceil() as i32 + 2;
            if let Some(r) = clip_vp(rx0, new_y0, rx1, new_y1) {
                dirty.push(r);
            }
        }
    }

    // 5. `backdrop-filter` elements (scrolled, fixed, or sticky) that straddled
    //    the viewport edge before scroll or overlap any dirty rectangle must be
    //    repainted whole so their blur edge clamping stays bit-exact.
    let has_sticky_bd = idx.stickies.iter().any(|s| s.has_backdrop);
    if !idx.scrolled_backdrops.is_empty() || !idx.fixed_backdrops.is_empty() || has_sticky_bd {
        let mut added = true;
        while added {
            added = false;
            for &[bx0, by0, bx1, by1] in &idx.scrolled_backdrops {
                let rx0 = (bx0 * scale).floor() as i32 - 2;
                let rx1 = (bx1 * scale).ceil() as i32 + 2;
                let ny0 = ((by0 - new_scroll_y) * scale).floor() as i32 - 2;
                let ny1 = ((by1 - new_scroll_y) * scale).ceil() as i32 + 2;
                let Some(nr) = clip_vp(rx0, ny0, rx1, ny1) else { continue };
                let oy0 = ((by0 - old_scroll_y) * scale).floor() as i32;
                let oy1 = ((by1 - old_scroll_y) * scale).floor() as i32;
                let already_covered = dirty.iter().any(|&(dx, dy, dw, dh)| {
                    dx <= nr.0 && dy <= nr.1 && dx + dw >= nr.0 + nr.2 && dy + dh >= nr.1 + nr.3
                });
                if already_covered {
                    continue;
                }
                let straddled = oy0 < 0 || oy1 > vp_h_px;
                let overlaps = dirty.iter().any(|&(dx, dy, dw, dh)| {
                    dx < nr.0 + nr.2 && nr.0 < dx + dw && dy < nr.1 + nr.3 && nr.1 < dy + dh
                });
                if straddled || overlaps {
                    dirty.push(nr);
                    added = true;
                }
            }
            for &[fx0, fy0, fx1, fy1] in &idx.fixed_backdrops {
                let Some(nr) = clip_vp(
                    (fx0 * scale).floor() as i32 - 2,
                    (fy0 * scale).floor() as i32 - 2,
                    (fx1 * scale).ceil() as i32 + 2,
                    (fy1 * scale).ceil() as i32 + 2,
                ) else { continue };
                let already_covered = dirty.iter().any(|&(dx, dy, dw, dh)| {
                    dx <= nr.0 && dy <= nr.1 && dx + dw >= nr.0 + nr.2 && dy + dh >= nr.1 + nr.3
                });
                if already_covered {
                    continue;
                }
                let overlaps = dirty.iter().any(|&(dx, dy, dw, dh)| {
                    dx < nr.0 + nr.2 && nr.0 < dx + dw && dy < nr.1 + nr.3 && nr.1 < dy + dh
                });
                if overlaps {
                    dirty.push(nr);
                    added = true;
                }
            }
            if has_sticky_bd {
                for s in &idx.stickies {
                    if !s.has_backdrop {
                        continue;
                    }
                    let (sdx, sdy) = slop_layout::sticky_offset(
                        s.box_rect, s.cb_rect, s.top, s.bottom, s.left, s.right, s.rtl,
                        0.0, new_scroll_y, vp_w_css, vp_h_css,
                    );
                    let [bx0, by0, bx1, by1] = s.paint_bounds;
                    let Some(nr) = clip_vp(
                        ((bx0 + sdx) * scale).floor() as i32 - 2,
                        ((by0 + sdy - new_scroll_y) * scale).floor() as i32 - 2,
                        ((bx1 + sdx) * scale).ceil() as i32 + 2,
                        ((by1 + sdy - new_scroll_y) * scale).ceil() as i32 + 2,
                    ) else { continue };
                    let already_covered = dirty.iter().any(|&(dx, dy, dw, dh)| {
                        dx <= nr.0 && dy <= nr.1 && dx + dw >= nr.0 + nr.2 && dy + dh >= nr.1 + nr.3
                    });
                    if already_covered {
                        continue;
                    }
                    let overlaps = dirty.iter().any(|&(dx, dy, dw, dh)| {
                        dx < nr.0 + nr.2 && nr.0 < dx + dw && dy < nr.1 + nr.3 && nr.1 < dy + dh
                    });
                    if overlaps {
                        dirty.push(nr);
                        added = true;
                    }
                }
            }
        }
    }

    // 6. Coalesce overlapping (and near-adjacent low-waste) rectangles until all
    //    remaining rectangles are pairwise disjoint.
    const MERGE_WASTE_PX: i64 = 16_384;
    loop {
        let mut merged = false;
        'outer: for i in 0..dirty.len() {
            for j in (i + 1)..dirty.len() {
                let (ax, ay, aw, ah) = dirty[i];
                let (bx, by, bw, bh) = dirty[j];
                let ux0 = ax.min(bx);
                let uy0 = ay.min(by);
                let ux1 = (ax + aw).max(bx + bw);
                let uy1 = (ay + ah).max(by + bh);
                let uw = ux1 - ux0;
                let uh = uy1 - uy0;
                let overlaps = ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah;
                let union_area = uw as i64 * uh as i64;
                let sum_area = aw as i64 * ah as i64 + bw as i64 * bh as i64;
                if overlaps || union_area <= sum_area + MERGE_WASTE_PX {
                    dirty[i] = (ux0, uy0, uw, uh);
                    dirty.swap_remove(j);
                    merged = true;
                    break 'outer;
                }
            }
        }
        if !merged {
            break;
        }
    }

    // 7. Only scroll-blit if total repainted pixels < 75% of the viewport.
    let total_dirty: i64 = dirty.iter().map(|&(_, _, w, h)| w as i64 * h as i64).sum();
    let vp_area = vp_w_px as i64 * vp_h_px as i64;
    if total_dirty * 4 >= vp_area * 3 {
        return None;
    }
    Some(dirty)
}

#[inline(always)]
const fn div255_u32(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

#[inline]
fn recycle_scratch_layer(pool: &mut Vec<Vec<u32>>, pixels: Vec<u32>) {
    if pool.len() < 4 && pixels.capacity() <= 1_048_576 {
        pool.push(pixels);
    }
}

/// The pixel a video hole is filled with: black, with the top byte (which
/// the canvas otherwise leaves 0) set. Every canvas write that is not a
/// plain copy rebuilds the pixel from its colour channels, so anything
/// painted over a hole clears the top byte, and [`hole_is_intact`] notices.
pub const VIDEO_HOLE: u32 = 0xff00_0000;

/// Whether nothing painted over `rect` of `canvas` since it was filled with
/// [`VIDEO_HOLE`], but in its corners: a rounded clip around the video
/// (YouTube's player has one) paints the page back there. The browser draws
/// the video under the page and shows it only where the hole is left, so
/// such corners come out right; anything painted elsewhere over the video
/// (controls, captions, a gradient) may be translucent, and needs the video
/// painted under it here.
pub fn hole_is_intact(canvas: &Canvas, rect: Clip) -> bool {
    let (x0, y0) = (rect.0.max(0) as usize, rect.1.max(0) as usize);
    let x1 = ((rect.0 + rect.2).max(0) as usize).min(canvas.width);
    let y1 = ((rect.1 + rect.3).max(0) as usize).min(canvas.height);
    if x0 >= x1 || y0 >= y1 {
        return false;
    }
    let corner = 32.min((x1 - x0) / 4).min((y1 - y0) / 4);
    (y0..y1).all(|y| {
        let row = &canvas.pixels[y * canvas.width + x0..y * canvas.width + x1];
        if y < y0 + corner || y >= y1 - corner {
            row[corner..row.len() - corner].iter().all(|&p| p == VIDEO_HOLE)
        } else {
            row.iter().all(|&p| p == VIDEO_HOLE)
        }
    })
}

/// A coverage mask placed relative to the item's device position.
pub struct Mask {
    dx: i32,
    dy: i32,
    w: usize,
    h: usize,
    coverage: Vec<u8>,
    /// Empty interior rectangle `(x0, y0, x1, y1)` in mask coordinates that
    /// holds only zeroes (the opaque box inside an outer shadow), skipped
    /// when blending.
    skip: Option<(usize, usize, usize, usize)>,
}

fn coverage_to_u8(data: Vec<f32>) -> Vec<u8> {
    data.into_iter().map(|c| (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8).collect()
}

/// Crop a `cw x ch` top-left corner from a `sw x sh` mask and mirror it for
/// quadrant `q` (0: TL, 1: TR, 2: BR, 3: BL).
fn corner_crop(data: &[f32], sw: usize, cw: usize, ch: usize, q: u8) -> Vec<u8> {
    let mut out = vec![0u8; cw * ch];
    let flip_x = matches!(q, 1 | 2);
    let flip_y = matches!(q, 2 | 3);
    for y in 0..ch {
        let sy = if flip_y { ch - 1 - y } else { y };
        for x in 0..cw {
            let sx = if flip_x { cw - 1 - x } else { x };
            out[y * cw + x] = (data[sy * sw + sx].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        }
    }
    out
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum MaskKey {
    /// w, h, radii.
    Round(i32, i32, [i32; 4]),
    /// Single quarter-circle corner of radius `r`, quadrant 0..4 (TL, TR, BR, BL).
    Corner(i32, u8),
    /// w, h, radii, border widths.
    Ring(i32, i32, [i32; 4], [i32; 4]),
    /// Single rounded-border corner: radius, horizontal border width, vertical
    /// border width, quadrant 0..4 (TL, TR, BR, BL).
    RingCorner(i32, i32, i32, u8),
    /// w, h, radii, dx, dy, blur, spread (all device pixels).
    Shadow(i32, i32, [i32; 4], i32, i32, i32, i32),
    InsetShadow(i32, i32, [i32; 4], i32, i32, i32, i32),
    /// w, h, border widths, side (0 top, 1 right, 2 bottom, 3 left).
    Side(i32, i32, [i32; 4], usize),
}

/// One side of a square border as the trapezoid CSS gives it: neighbouring
/// sides meet on the diagonal from the outer to the inner corner, which is
/// what turns `border-top: 5px solid; border-left/right: 5px solid
/// transparent` on an empty box into a triangle.
fn border_side(w: f32, h: f32, [t, r, b, l]: [f32; 4], side: usize) -> Mask {
    use slop_svg::path::{FillRule, Mask as Coverage, pt};
    // The inner corners; never crossed, whatever the rounding did.
    let (ix0, iy0) = (l.min(w), t.min(h));
    let (ix1, iy1) = ((w - r).max(ix0), (h - b).max(iy0));
    let (points, [bx, by, bw, bh]) = match side {
        0 => ([pt(0.0, 0.0), pt(w, 0.0), pt(ix1, iy0), pt(ix0, iy0)], [0.0, 0.0, w, t]),
        1 => ([pt(w, 0.0), pt(w, h), pt(ix1, iy1), pt(ix1, iy0)], [w - r, 0.0, r, h]),
        2 => ([pt(w, h), pt(0.0, h), pt(ix0, iy1), pt(ix1, iy1)], [0.0, h - b, w, b]),
        _ => ([pt(0.0, h), pt(0.0, 0.0), pt(ix0, iy0), pt(ix0, iy1)], [0.0, 0.0, l, h]),
    };
    let (bx, by) = (bx.max(0.0).floor(), by.max(0.0).floor());
    let (mw, mh) = ((bw.ceil() as usize + 1).min(w.ceil() as usize).max(1), (bh.ceil() as usize + 1).min(h.ceil() as usize).max(1));
    let mut mask = Coverage::new(mw, mh);
    mask.polygon(&points.map(|p| pt(p.x - bx, p.y - by)));
    Mask { dx: bx as i32, dy: by as i32, w: mw, h: mh, coverage: coverage_to_u8(mask.finish(FillRule::NonZero).data), skip: None }
}

/// Three box blurs approximate a Gaussian with standard deviation `sigma`.
fn blur(data: &mut [f32], w: usize, h: usize, sigma: f32) {
    if sigma < 0.3 || w == 0 || h == 0 {
        return;
    }
    let r = ((sigma * sigma * 4.0 + 1.0).sqrt() * 0.5).round().max(1.0) as usize;
    let mut tmp = vec![0.0f32; data.len()];
    let mut sums = vec![0.0f32; w];
    for _ in 0..3 {
        // Horizontal, then row-major vertical running sum over 2r + 1 pixels.
        let norm = 1.0 / (2 * r + 1) as f32;
        for y in 0..h {
            let row = &data[y * w..(y + 1) * w];
            let drow = &mut tmp[y * w..(y + 1) * w];
            let mut sum = 0.0;
            for &v in &row[..=r.min(w - 1)] {
                sum += v;
            }
            for x in 0..w {
                drow[x] = sum * norm;
                if x + r + 1 < w {
                    sum += row[x + r + 1];
                }
                if x >= r {
                    sum -= row[x - r];
                }
            }
        }
        sums.fill(0.0);
        for k in 0..=r.min(h - 1) {
            let rk = &tmp[k * w..(k + 1) * w];
            for (s, &v) in sums.iter_mut().zip(rk.iter()) {
                *s += v;
            }
        }
        for y in 0..h {
            let drow = &mut data[y * w..(y + 1) * w];
            for (d, &s) in drow.iter_mut().zip(sums.iter()) {
                *d = s * norm;
            }
            if y + r + 1 < h {
                let arow = &tmp[(y + r + 1) * w..(y + r + 2) * w];
                for (s, &v) in sums.iter_mut().zip(arow.iter()) {
                    *s += v;
                }
            }
            if y >= r {
                let srow = &tmp[(y - r) * w..(y - r + 1) * w];
                for (s, &v) in sums.iter_mut().zip(srow.iter()) {
                    *s -= v;
                }
            }
        }
    }
}

impl MaskKey {
    fn build(&self) -> Mask {
        let f = |v: [i32; 4]| v.map(|r| r as f32);
        match *self {
            MaskKey::Round(w, h, radii) => {
                let (w, h) = (w.max(1) as usize, h.max(1) as usize);
                Mask { dx: 0, dy: 0, w, h, coverage: coverage_to_u8(slop_svg::round_rect_coverage(w, h, [0.0, 0.0, w as f32, h as f32], f(radii))), skip: None }
            }
            MaskKey::Corner(r, q) => {
                let r = r.max(1) as usize;
                let s = r * 2;
                let full = slop_svg::round_rect_coverage(s, s, [0.0, 0.0, s as f32, s as f32], [r as f32; 4]);
                Mask { dx: 0, dy: 0, w: r, h: r, coverage: corner_crop(&full, s, r, r, q), skip: None }
            }
            MaskKey::Ring(w, h, radii, widths) => {
                let (uw, uh) = (w.max(1) as usize, h.max(1) as usize);
                let [t, r, b, l] = f(widths);
                let inner = [l, t, (w as f32 - l - r).max(0.0), (h as f32 - t - b).max(0.0)];
                let inner_radii = [(radii[0] as f32 - t.max(l)).max(0.0), (radii[1] as f32 - t.max(r)).max(0.0), (radii[2] as f32 - b.max(r)).max(0.0), (radii[3] as f32 - b.max(l)).max(0.0)];
                Mask { dx: 0, dy: 0, w: uw, h: uh, coverage: coverage_to_u8(slop_svg::round_ring_coverage(uw, uh, [0.0, 0.0, w as f32, h as f32], f(radii), inner, inner_radii)), skip: None }
            }
            MaskKey::RingCorner(rad, bw_x, bw_y, q) => {
                let (cw, ch) = (rad.max(bw_x).max(1) as usize, rad.max(bw_y).max(1) as usize);
                let (sw, sh) = (cw * 2 + 2, ch * 2 + 2);
                let (rad_f, bx, by) = (rad.max(0) as f32, bw_x.max(0) as f32, bw_y.max(0) as f32);
                let inner = [bx, by, (sw as f32 - 2.0 * bx).max(0.0), (sh as f32 - 2.0 * by).max(0.0)];
                let ir = (rad_f - bx.max(by)).max(0.0);
                let full = slop_svg::round_ring_coverage(sw, sh, [0.0, 0.0, sw as f32, sh as f32], [rad_f; 4], inner, [ir; 4]);
                Mask { dx: 0, dy: 0, w: cw, h: ch, coverage: corner_crop(&full, sw, cw, ch, q), skip: None }
            }
            MaskKey::Side(w, h, widths, side) => border_side(w as f32, h as f32, f(widths), side),
            MaskKey::Shadow(w, h, radii, dx, dy, blur_px, spread) => {
                let sigma = blur_px as f32 / 2.0;
                let margin = (sigma * 3.0).ceil() as i32 + 1;
                // The grid covers the box and the shadow around it.
                let left = (dx - spread - margin).min(0);
                let top = (dy - spread - margin).min(0);
                let right = (w + dx + spread + margin).max(w);
                let bottom = (h + dy + spread + margin).max(h);
                let (gw, gh) = ((right - left).max(1) as usize, (bottom - top).max(1) as usize);
                if gw * gh > 16_000_000 {
                    return Mask { dx: 0, dy: 0, w: 0, h: 0, coverage: Vec::new(), skip: None };
                }
                // The box's corners grown by the spread; a corner smaller than
                // the spread grows by `spread * (1 + (r/spread - 1)^3)` (CSS Backgrounds 3 §7.1.1).
                let r = f(radii);
                let grow = |r: f32| {
                    if r <= 0.0 {
                        0.0
                    } else if spread > 0 {
                        let s = spread as f32;
                        if r >= s { r + s } else { r + s * (1.0 + (r / s - 1.0).powi(3)) }
                    } else {
                        (r + spread as f32).max(0.0)
                    }
                };
                let shadow = [(dx - spread - left) as f32, (dy - spread - top) as f32, (w + 2 * spread).max(0) as f32, (h + 2 * spread).max(0) as f32];
                let mut coverage = slop_svg::round_rect_coverage(gw, gh, shadow, r.map(grow));
                blur(&mut coverage, gw, gh, sigma);
                // An outer shadow never shows inside the box itself.
                let inside = slop_svg::round_rect_coverage(gw, gh, [(-left) as f32, (-top) as f32, w as f32, h as f32], f(radii));
                // Only where the box covers whole pixels: under its
                // antialiased edge the shadow stays, so the edge blends
                // with the shadow and not with what is behind it.
                for (c, i) in coverage.iter_mut().zip(inside) {
                    if i >= 0.999 {
                        *c = 0.0;
                    }
                }
                // Interior strictly inside the rounded box is guaranteed 0.
                let fr = slop_svg::fit_radii(w as f32, h as f32, r);
                let ix0 = (-left + fr[0].max(fr[3]).ceil() as i32 + 1).max(0) as usize;
                let ix1 = (-left + w - fr[1].max(fr[2]).ceil() as i32 - 1).max(0) as usize;
                let iy0 = (-top + fr[0].max(fr[1]).ceil() as i32 + 1).max(0) as usize;
                let iy1 = (-top + h - fr[3].max(fr[2]).ceil() as i32 - 1).max(0) as usize;
                let skip = (ix0 < ix1 && iy0 < iy1).then_some((ix0, iy0, ix1.min(gw), iy1.min(gh)));
                Mask { dx: left, dy: top, w: gw, h: gh, coverage: coverage_to_u8(coverage), skip }
            }
            MaskKey::InsetShadow(w, h, radii, dx, dy, blur_px, spread) => {
                if w <= 0 || h <= 0 {
                    return Mask { dx: 0, dy: 0, w: 0, h: 0, coverage: Vec::new(), skip: None };
                }
                let sigma = blur_px as f32 / 2.0;
                let margin = if sigma > 0.0 { (sigma * 3.0).ceil() as i32 + 1 } else { 0 };
                let (gw, gh) = ((w + 2 * margin).max(1) as usize, (h + 2 * margin).max(1) as usize);
                if gw * gh > 16_000_000 {
                    return Mask { dx: 0, dy: 0, w: 0, h: 0, coverage: Vec::new(), skip: None };
                }
                let r = f(radii);
                // Inner cutout radii adjusted by spread (CSS Backgrounds 3 §7.1.1).
                let shrink = |r: f32| {
                    if spread >= 0 {
                        (r - spread as f32).max(0.0)
                    } else {
                        let eff = (-spread) as f32;
                        if r <= 0.0 {
                            0.0
                        } else if r >= eff {
                            r + eff
                        } else {
                            r + eff * (1.0 + (r / eff - 1.0).powi(3))
                        }
                    }
                };
                let cx = (dx + spread + margin) as f32;
                let cy = (dy + spread + margin) as f32;
                let cw = (w - 2 * spread) as f32;
                let ch = (h - 2 * spread) as f32;
                let mut cutout = if cw > 0.0 && ch > 0.0 {
                    let mut c = slop_svg::round_rect_coverage(gw, gh, [cx, cy, cw, ch], r.map(shrink));
                    if sigma > 0.0 {
                        blur(&mut c, gw, gh, sigma);
                    }
                    c
                } else {
                    vec![0.0f32; gw * gh]
                };
                let (uw, uh, um) = (w as usize, h as usize, margin as usize);
                let inside = slop_svg::round_rect_coverage(uw, uh, [0.0, 0.0, w as f32, h as f32], r);
                let mut cov = vec![0.0f32; uw * uh];
                for py in 0..uh {
                    let src_row = (py + um) * gw + um;
                    let dst_row = py * uw;
                    for px in 0..uw {
                        cov[dst_row + px] = ((1.0 - cutout[src_row + px]) * inside[dst_row + px]).clamp(0.0, 1.0);
                    }
                }
                let _ = &mut cutout;
                // Pixels strictly inside the unblurred cutout interior are guaranteed 0.
                let skip = if cw > 0.0 && ch > 0.0 {
                    let sr = slop_svg::fit_radii(cw, ch, r.map(shrink));
                    let blur_reach = if sigma >= 0.3 {
                        3 * ((sigma * sigma * 4.0 + 1.0).sqrt() * 0.5).round().max(1.0) as i32
                    } else {
                        0
                    };
                    let m = margin.max(blur_reach) + 1;
                    let sx0 = (dx + spread + m + sr[0].max(sr[3]).ceil() as i32).max(0) as usize;
                    let sx1 = (w + dx - spread - m - sr[1].max(sr[2]).ceil() as i32).max(0) as usize;
                    let sy0 = (dy + spread + m + sr[0].max(sr[1]).ceil() as i32).max(0) as usize;
                    let sy1 = (h + dy - spread - m - sr[3].max(sr[2]).ceil() as i32).max(0) as usize;
                    (sx0 < sx1 && sy0 < sy1 && sx1 <= uw && sy1 <= uh).then_some((sx0, sy0, sx1, sy1))
                } else {
                    None
                };
                Mask { dx: 0, dy: 0, w: uw, h: uh, coverage: coverage_to_u8(cov), skip }
            }
        }
    }
}

impl ScaledImages {
    pub fn clear(&mut self) {
        self.cache.clear();
        self.cache_bytes = 0;
        self.rounded.clear();
        self.rounded_bytes = 0;
        self.masks.clear();
        self.masks_bytes = 0;
        self.inline_svg_fp.0 = 0;
        self.inline_svg_fp.1 = 0;
        self.inline_svg_fp.2.clear();
        self.layer_cache.clear();
        self.layer_cache_bytes = 0;
        self.layer_cache_rev = 0;
        self.poly_cache.clear();
        self.poly_cache_bytes = 0;
        self.display_index = None;
        self.display_index_seen_rev = 0;
        self.display_index_rev = 0;
        self.display_index_ptr = 0;
        self.display_index_len = 0;
        self.placed.clear();
    }

    /// Clear cached image placement rectangles (e.g. after a viewport scroll-blit
    /// so partial image animation updates fall back cleanly to `layout.boxes`).
    pub fn clear_placed(&mut self) {
        self.placed.clear();
    }

    /// Carry an existing `DisplayIndex` across an in-place leaf patch that did
    /// not alter item count, order, or vertical/fixed/sticky bounding geometry
    /// (without preserving `layer_cache_rev`, which still invalidates safely).
    pub fn preserve_display_index_rev(&mut self, old_rev: u64, new_rev: u64, len: usize, ptr: usize) {
        if self.display_index_seen_rev == old_rev {
            self.display_index_seen_rev = new_rev;
        }
        if self.display_index_rev == old_rev && self.display_index_len == len && self.display_index_ptr == ptr {
            self.display_index_rev = new_rev;
        }
    }

    #[inline]
    fn has_display_index_for(&self, page: &LayoutResult) -> bool {
        self.display_index.is_some()
            && self.display_index_rev == page.revision
            && self.display_index_ptr == page.items.as_ptr() as usize
            && self.display_index_len == page.items.len()
    }

    fn get_or_build_display_index(&mut self, page: &LayoutResult) -> Arc<DisplayIndex> {
        let ptr = page.items.as_ptr() as usize;
        let len = page.items.len();
        if self.display_index_rev == page.revision
            && self.display_index_ptr == ptr
            && self.display_index_len == len
            && let Some(idx) = &self.display_index
        {
            return Arc::clone(idx);
        }
        let built = Arc::new(build_display_index(&page.items));
        self.display_index_rev = page.revision;
        self.display_index_ptr = ptr;
        self.display_index_len = len;
        self.display_index = Some(Arc::clone(&built));
        built
    }

    /// Total cached RGBA + coverage bytes held by this painter cache.
    pub fn total_bytes(&self) -> usize {
        self.cache_bytes + self.rounded_bytes + self.masks_bytes + self.layer_cache_bytes + self.poly_cache_bytes
    }

    fn sync_layout_revision(&mut self, rev: u64) {
        if self.layer_cache_rev != rev {
            if !self.layer_cache.is_empty() {
                self.layer_cache.clear();
                self.layer_cache_bytes = 0;
            }
            self.layer_cache_rev = rev;
        }
    }

    fn evict_layer_cache(&mut self, incoming: usize) {
        while (self.layer_cache_bytes + incoming > MAX_LAYER_CACHE_BYTES || self.layer_cache.len() >= 512) && !self.layer_cache.is_empty() {
            let Some(oldest) = self.layer_cache.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| *k) else { break };
            if let Some((_, entry)) = self.layer_cache.remove(&oldest) {
                self.layer_cache_bytes = self.layer_cache_bytes.saturating_sub(entry.pixels.len() * 4);
            }
        }
    }

    fn evict_poly_cache(&mut self, incoming: usize) {
        while (self.poly_cache_bytes + incoming > MAX_POLY_CACHE_BYTES || self.poly_cache.len() >= 64) && !self.poly_cache.is_empty() {
            let Some(oldest) = self.poly_cache.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else { break };
            if let Some((_, buf)) = self.poly_cache.remove(&oldest) {
                self.poly_cache_bytes = self.poly_cache_bytes.saturating_sub(buf.len());
            }
        }
    }

    fn clip_polygon_u8(&mut self, w: usize, h: usize, even_odd: bool, pts: &[[f32; 2]], ox: f32, oy: f32, scale: f32) -> Arc<Vec<u8>> {
        let mut norm_pts: Vec<[u32; 2]> = Vec::with_capacity(pts.len());
        for &[px, py] in pts {
            if px.is_finite() && py.is_finite() {
                let sx = (px + ox) * scale;
                let sy = (py + oy) * scale;
                let bx = if sx == 0.0 { 0 } else { sx.to_bits() };
                let by = if sy == 0.0 { 0 } else { sy.to_bits() };
                norm_pts.push([bx, by]);
            }
        }
        let cacheable = w * h <= 512 * 512 && norm_pts.len() <= 32;
        if cacheable {
            let key = PolyMaskKey { w, h, even_odd, pts: norm_pts.clone() };
            if self.poly_cache.contains_key(&key) {
                let tick = self.next_tick();
                if let Some((t_slot, mask)) = self.poly_cache.get_mut(&key) {
                    *t_slot = tick;
                    return Arc::clone(mask);
                }
            }
            let mut mask = slop_svg::path::Mask::new(w, h);
            let svg_pts: Vec<slop_svg::path::Point> = norm_pts
                .iter()
                .map(|&[bx, by]| slop_svg::path::pt(f32::from_bits(bx), f32::from_bits(by)))
                .collect();
            if svg_pts.len() >= 3 {
                mask.polygon(&svg_pts);
            }
            let data = mask.finish(if even_odd { slop_svg::path::FillRule::EvenOdd } else { slop_svg::path::FillRule::NonZero }).data;
            let bytes_u8: Vec<u8> = data.into_iter().map(|c| (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8).collect();
            let len = bytes_u8.len();
            self.evict_poly_cache(len);
            let tick = self.next_tick();
            let arc = Arc::new(bytes_u8);
            if let Some((_, old)) = self.poly_cache.insert(key, (tick, Arc::clone(&arc))) {
                self.poly_cache_bytes = self.poly_cache_bytes.saturating_sub(old.len());
            }
            self.poly_cache_bytes += len;
            arc
        } else {
            let mut mask = slop_svg::path::Mask::new(w, h);
            let svg_pts: Vec<slop_svg::path::Point> = norm_pts
                .iter()
                .map(|&[bx, by]| slop_svg::path::pt(f32::from_bits(bx), f32::from_bits(by)))
                .collect();
            if svg_pts.len() >= 3 {
                mask.polygon(&svg_pts);
            }
            let data = mask.finish(if even_odd { slop_svg::path::FillRule::EvenOdd } else { slop_svg::path::FillRule::NonZero }).data;
            Arc::new(data.into_iter().map(|c| (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8).collect())
        }
    }

    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn evict_cache(&mut self, incoming: usize) {
        while (self.cache_bytes + incoming > MAX_SCALED_BYTES || self.cache.len() >= 512) && !self.cache.is_empty() {
            let Some(oldest) = self.cache.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else { break };
            if let Some((_, img)) = self.cache.remove(&oldest) {
                self.cache_bytes = self.cache_bytes.saturating_sub(img.rgba.len());
            }
        }
    }

    fn evict_rounded(&mut self, incoming: usize) {
        while (self.rounded_bytes + incoming > MAX_ROUNDED_BYTES || self.rounded.len() >= 256) && !self.rounded.is_empty() {
            let Some(oldest) = self.rounded.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else { break };
            if let Some((_, img)) = self.rounded.remove(&oldest) {
                self.rounded_bytes = self.rounded_bytes.saturating_sub(img.rgba.len());
            }
        }
    }

    fn evict_masks(&mut self, incoming: usize) {
        while (self.masks_bytes + incoming > MAX_MASK_BYTES || self.masks.len() >= 1024) && !self.masks.is_empty() {
            let Some(oldest) = self.masks.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else { break };
            if let Some((_, m)) = self.masks.remove(&oldest) {
                self.masks_bytes = self.masks_bytes.saturating_sub(m.coverage.len());
            }
        }
    }

    fn insert_cache(&mut self, key: (Source, u32, u32), img: Image) -> &Image {
        let bytes = img.rgba.len();
        self.evict_cache(bytes);
        let tick = self.next_tick();
        if let Some((_, old)) = self.cache.insert(key.clone(), (tick, img)) {
            self.cache_bytes = self.cache_bytes.saturating_sub(old.rgba.len());
        }
        self.cache_bytes += bytes;
        &self.cache[&key].1
    }

    /// Where node `node`'s picture showed in the last whole paint (device
    /// pixels, x, y, w, h), if it showed.
    pub fn placed(&self, node: NodeId) -> Option<(i32, i32, i32, i32)> {
        self.placed.get(&node).copied()
    }

    /// `node`'s picture shows in `rect` (a device rectangle) too.
    fn place(&mut self, node: NodeId, rect: Clip) {
        if self.in_layer > 0 || rect.2 <= 0 || rect.3 <= 0 {
            return;
        }
        let union = match self.placed.get(&node) {
            Some(&(x, y, w, h)) => {
                let (x0, y0) = (x.min(rect.0), y.min(rect.1));
                (x0, y0, (x + w).max(rect.0 + rect.2) - x0, (y + h).max(rect.1 + rect.3) - y0)
            }
            None => rect,
        };
        self.placed.insert(node, union);
    }

    /// Drop the scaled pixel buffers of one node's picture while keeping its
    /// last placed device rectangle for partial-damage animation ticks.
    pub fn forget_node_pixels(&mut self, node: NodeId) {
        self.cache.retain(|k, (_, img)| {
            if k.0 == Source::Node(node) {
                self.cache_bytes = self.cache_bytes.saturating_sub(img.rgba.len());
                false
            } else {
                true
            }
        });
        self.rounded.retain(|k, (_, img)| {
            if k.0 == Source::Node(node) {
                self.rounded_bytes = self.rounded_bytes.saturating_sub(img.rgba.len());
                false
            } else {
                true
            }
        });
    }

    /// Drop the scaled copies of one node's picture (a video moved to its
    /// next frame, or a node was removed from the DOM), keeping everything else.
    pub fn forget_node(&mut self, node: NodeId) {
        self.forget_node_pixels(node);
        self.placed.remove(&node);
        self.inline_svg_fp.2.clear();
    }

    fn mask(&mut self, key: MaskKey) -> &Mask {
        if self.masks.contains_key(&key) {
            let tick = self.next_tick();
            if let Some((t, _)) = self.masks.get_mut(&key) {
                *t = tick;
            }
            return &self.masks[&key].1;
        }
        let built = key.build();
        let bytes = built.coverage.len();
        self.evict_masks(bytes);
        let tick = self.next_tick();
        if let Some((_, old)) = self.masks.insert(key.clone(), (tick, built)) {
            self.masks_bytes = self.masks_bytes.saturating_sub(old.coverage.len());
        }
        self.masks_bytes += bytes;
        &self.masks[&key].1
    }

    /// Part of a picture drawn at `full` size: the `crop` rectangle (x, y, w, h
    /// within it), with its corners rounded by `radii`. All in device pixels.
    fn cropped(&mut self, p: &Picture, source: Source, full: (u32, u32), crop: [i32; 4], radii: [i32; 4], scale: f32) -> &Image {
        let key = (source.clone(), full.0, full.1, crop, radii);
        if self.rounded.contains_key(&key) {
            let tick = self.next_tick();
            if let Some((t, _)) = self.rounded.get_mut(&key) {
                *t = tick;
            }
            return &self.rounded[&key].1;
        }
        let out = {
            let whole = self.picture(p, source, full.0, full.1, scale);
            let [cx, cy, cw, ch] = crop.map(|v| v.max(0) as usize);
            let (cw, ch) = (cw.min(whole.width as usize - cx.min(whole.width as usize)), ch.min(whole.height as usize - cy.min(whole.height as usize)));
            let mut out = Image { width: cw as u32, height: ch as u32, rgba: vec![0; cw * ch * 4] };
            for row in 0..ch {
                let src = ((cy + row) * whole.width as usize + cx) * 4;
                out.rgba[row * cw * 4..(row + 1) * cw * 4].copy_from_slice(&whole.rgba[src..src + cw * 4]);
            }
            out
        };
        let mut out = out;
        let (cw, ch) = (out.width as usize, out.height as usize);
        if radii != [0; 4] {
            let fitted = slop_svg::fit_radii(cw as f32, ch as f32, radii.map(|r| r.max(0) as f32));
            let corners = [
                (fitted[0].ceil() as usize, 0usize, 0usize, 0u8),
                (fitted[1].ceil() as usize, 1usize, 0usize, 1u8),
                (fitted[2].ceil() as usize, 1usize, 1usize, 2u8),
                (fitted[3].ceil() as usize, 0usize, 1usize, 3u8),
            ];
            for (r_px, right, bottom, q) in corners {
                if r_px == 0 || r_px > cw || r_px > ch {
                    continue;
                }
                let m = self.mask(MaskKey::Corner(r_px as i32, q));
                let ox = if right == 0 { 0 } else { cw - m.w };
                let oy = if bottom == 0 { 0 } else { ch - m.h };
                for y in 0..m.h {
                    let dst_row = (oy + y) * cw;
                    let src_row = y * m.w;
                    for x in 0..m.w {
                        let cov = u16::from(m.coverage[src_row + x]);
                        if cov < 255 {
                            let idx = (dst_row + ox + x) * 4 + 3;
                            out.rgba[idx] = ((u16::from(out.rgba[idx]) * cov + 127) / 255) as u8;
                        }
                    }
                }
            }
        }
        let bytes = out.rgba.len();
        self.evict_rounded(bytes);
        let tick = self.next_tick();
        if let Some((_, old)) = self.rounded.insert(key.clone(), (tick, out)) {
            self.rounded_bytes = self.rounded_bytes.saturating_sub(old.rgba.len());
        }
        self.rounded_bytes += bytes;
        &self.rounded[&key].1
    }

    fn scaled<'a>(&'a mut self, original: &'a Image, source: Source, w: u32, h: u32) -> &'a Image {
        if original.width == w && original.height == h {
            return original;
        }
        let key = (source, w, h);
        if self.cache.contains_key(&key) {
            let tick = self.next_tick();
            if let Some((t, _)) = self.cache.get_mut(&key) {
                *t = tick;
            }
            return &self.cache[&key].1;
        }
        let img = original.resize(w, h);
        self.insert_cache(key, img)
    }

    /// A picture at the drawn size: scaled, or rendered if it is a vector image.
    fn picture<'a>(&'a mut self, p: &'a Picture, source: Source, w: u32, h: u32, scale: f32) -> &'a Image {
        if let Some(svg) = &p.vector {
            let key = (source, w, h);
            if self.cache.contains_key(&key) {
                let tick = self.next_tick();
                if let Some((t, _)) = self.cache.get_mut(&key) {
                    *t = tick;
                }
                return &self.cache[&key].1;
            }
            let img = svg.render_scaled(w, h, scale);
            return self.insert_cache(key, img);
        }
        if p.image.rgba.is_empty() {
            if let Some(yuv) = &p.yuv {
                let key = (source, w, h);
                if self.cache.contains_key(&key) {
                    let tick = self.next_tick();
                    if let Some((t, _)) = self.cache.get_mut(&key) {
                        *t = tick;
                    }
                    return &self.cache[&key].1;
                }
                let img = yuv.to_image_scaled(w, h);
                return self.insert_cache(key, img);
            }
            if let Some(nv12) = &p.nv12 {
                let key = (source, w, h);
                if self.cache.contains_key(&key) {
                    let tick = self.next_tick();
                    if let Some((t, _)) = self.cache.get_mut(&key) {
                        *t = tick;
                    }
                    return &self.cache[&key].1;
                }
                let img = nv12.to_image_scaled(w, h);
                return self.insert_cache(key, img);
            }
        }
        self.scaled(&p.image, source, w, h)
    }

    fn inline_svg(&mut self, images: &PageImages, node: NodeId, color: u32, w: u32, h: u32, scale: f32) -> Option<&Image> {
        let dom = images.dom?;
        // Sprite sheets are fetched for the `<use>` elements that name them.
        let nodes = images.nodes;
        let external = move |document: &str| {
            nodes?.iter().find_map(|(&n, p)| (crate::external_use(dom, n) == Some(document)).then_some(p.vector.as_deref()).flatten())
        };
        let fp = if images.dom_version != 0 {
            let dom_ptr = dom as *const slop_html::Document as usize;
            if self.inline_svg_fp.0 != dom_ptr || self.inline_svg_fp.1 != images.dom_version {
                self.inline_svg_fp.0 = dom_ptr;
                self.inline_svg_fp.1 = images.dom_version;
                self.inline_svg_fp.2.clear();
            }
            *self.inline_svg_fp.2.entry(node).or_insert_with(|| inline_svg_key(images, dom, node))
        } else {
            inline_svg_key(images, dom, node)
        };
        let key = (Source::Inline(node, color, fp), w, h);
        if self.cache.contains_key(&key) {
            let tick = self.next_tick();
            if let Some((t, _)) = self.cache.get_mut(&key) {
                *t = tick;
            }
            return Some(&self.cache[&key].1);
        }
        let styles = images.styles;
        let lookup = move |node: NodeId, name: &str| styles?.get(node)?.as_ref()?.custom_property(name).map(<[_]>::to_vec);
        let options = slop_svg::Options {
            color: slop_style::Color::rgb((color >> 16) as u8, (color >> 8) as u8, color as u8),
            page: Some(images.svg_rules.get_or_init(|| slop_svg::PageRules::new(&images.sheets))),
            vars: Some(&lookup),
            external: Some(&external),
            scale,
        };
        let img = slop_svg::render(dom, node, w, h, &options);
        Some(self.insert_cache(key, img))
    }

    fn inline_svg_mask(&mut self, images: &PageImages, url: &Rc<str>, w: u32, h: u32) -> Option<&Image> {
        let key = (Source::Url(url.clone()), w, h);
        if self.cache.contains_key(&key) {
            let tick = self.next_tick();
            if let Some((t, _)) = self.cache.get_mut(&key) {
                *t = tick;
            }
            return Some(&self.cache[&key].1);
        }
        let img = crate::mask_coverage::render_inline_svg_mask(url, w, h, images)?;
        Some(self.insert_cache(key, img))
    }

    fn gradient(&mut self, g: &Arc<Gradient>, w: u32, h: u32, scale: f32) -> &Image {
        let key = (Source::Gradient(ByAddress::new(g, scale)), w, h);
        if self.cache.contains_key(&key) {
            let tick = self.next_tick();
            if let Some((t, _)) = self.cache.get_mut(&key) {
                *t = tick;
            }
            return &self.cache[&key].1;
        }
        let img = crate::gradient::render(g, w, h, scale);
        self.insert_cache(key, img)
    }

    #[allow(clippy::too_many_arguments)]
    fn gradient_region(&mut self, g: &Arc<Gradient>, full_w: u32, full_h: u32, ox: i32, oy: i32, rw: u32, rh: u32, scale: f32) -> &Image {
        let key = (Source::GradientRegion(ByAddress::new(g, scale), full_w, full_h, ox, oy), rw, rh);
        if self.cache.contains_key(&key) {
            let tick = self.next_tick();
            if let Some((t, _)) = self.cache.get_mut(&key) {
                *t = tick;
            }
            return &self.cache[&key].1;
        }
        let img = crate::gradient::render_region(g, full_w, full_h, ox, oy, rw, rh, scale);
        self.insert_cache(key, img)
    }
}

type Clip = (i32, i32, i32, i32);

fn intersect(a: Clip, b: Clip) -> Clip {
    let (x0, y0) = (a.0.max(b.0), a.1.max(b.1));
    let (x1, y1) = ((a.0 + a.2).min(b.0 + b.2), (a.1 + a.3).min(b.1 + b.3));
    (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
}

/// Paint the page below the toolbar. `scroll_y` is in CSS pixels.
pub fn paint_page(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    page: &LayoutResult,
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_y: f32,
    scale: f32,
) {
    paint_viewport(canvas, fonts, page, images, scaled, scroll_y, scale, (TOOLBAR_HEIGHT * scale) as i32);
}

/// Paint the page into the canvas starting at device pixel `(left, top)`:
/// when `left == 0` this delegates directly to [`paint_viewport`] with zero
/// overhead; when `left > 0` (e.g. a docked vertical tab sidebar), the page is
/// rendered into a tight `(width - left) × (height - top)` sub-canvas and
/// blitted at `(left, top)` so every CSS transform, clip, SVG, and mask aligns
/// identically to an unshifted viewport.
#[allow(clippy::too_many_arguments)]
pub fn paint_viewport_at(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    page: &LayoutResult,
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_y: f32,
    scale: f32,
    left: i32,
    top: i32,
) {
    if left <= 0 {
        paint_viewport(canvas, fonts, page, images, scaled, scroll_y, scale, top);
        return;
    }
    let left_u = (left as usize).min(canvas.width);
    let top_u = (top.max(0) as usize).min(canvas.height);
    let sub_w = canvas.width.saturating_sub(left_u);
    let sub_h = canvas.height.saturating_sub(top_u);
    if sub_w == 0 || sub_h == 0 {
        return;
    }
    let mut sub = Canvas::new(sub_w, sub_h);
    paint_viewport(&mut sub, fonts, page, images, scaled, scroll_y, scale, 0);
    for r in scaled.placed.values_mut() {
        r.0 += left;
        r.1 += top.max(0);
    }
    for y in 0..sub_h {
        let src = &sub.pixels[y * sub_w..(y + 1) * sub_w];
        let dst = &mut canvas.pixels[(top_u + y) * canvas.width + left_u..(top_u + y) * canvas.width + left_u + sub_w];
        dst.copy_from_slice(src);
    }
}

/// Paint the page into the canvas from device row `top` down: the whole
/// canvas with `top` 0 (no browser chrome, as `--wpt` compares pages).
#[allow(clippy::too_many_arguments)]
pub fn paint_viewport(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    page: &LayoutResult,
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_y: f32,
    scale: f32,
    top: i32,
) {
    // Nothing may paint over the toolbar.
    let content: Clip = (0, top, canvas.width as i32, canvas.height as i32 - top);
    scaled.sync_layout_revision(page.revision);
    scaled.backdrop_over_holes.clear();
    if canvas.limit() == (0, 0, canvas.width as i32, canvas.height as i32) {
        // A whole paint: record where pictures show afresh.
        scaled.placed.clear();
    }
    canvas.set_clip(Some(content));
    canvas.fill_rect(0, top, content.2, content.3, slop_layout::rgb(page.background));
    // Build `DisplayIndex` lazily on the second paint of a layout revision (or
    // immediately for very large display lists / scroll-blit) so single-paint
    // relayout-heavy pages (e.g. spreadsheets) pay zero index build overhead.
    let use_index = page.items.len() >= DISPLAY_INDEX_MIN_ITEMS
        && (scaled.has_display_index_for(page)
            || (page.revision != 0 && scaled.display_index_seen_rev == page.revision)
            || page.items.len() >= 10_000);
    scaled.display_index_seen_rev = page.revision;
    if use_index {
        let idx = scaled.get_or_build_display_index(page);
        paint_items_indexed(canvas, fonts, &page.items, &idx, images, scaled, scroll_y, scale, content);
    } else {
        paint_items(canvas, fonts, &page.items, images, scaled, scroll_y, scale, content);
    }
    canvas.set_clip(None);
}

#[allow(clippy::too_many_arguments)]
fn paint_items_indexed(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    items: &[DisplayItem],
    index: &DisplayIndex,
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_y: f32,
    scale: f32,
    content: Clip,
) {
    let top = content.1 as f32;
    let (_, limit_y, _, limit_h) = canvas.limit();
    let cull_top = top.max(limit_y as f32);
    let bottom = (limit_y + limit_h) as f32;
    let mut clips: Vec<Clip> = Vec::new();
    for chunk in &index.chunks {
        if chunk.min_y.is_finite() && chunk.max_y.is_finite() {
            let dev_y0 = top + (chunk.min_y - scroll_y) * scale;
            let dev_y1 = top + (chunk.max_y - scroll_y) * scale;
            if dev_y1 < cull_top || dev_y0 > bottom {
                continue;
            }
        }
        paint_list_indexed(
            canvas,
            fonts,
            &items[chunk.start..chunk.end],
            items,
            chunk.start,
            Some(index),
            images,
            scaled,
            0.0,
            scroll_y,
            scale,
            content,
            &mut clips,
        );
    }
    canvas.set_clip(Some(content));
}

#[allow(clippy::too_many_arguments)]
fn paint_items(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    items: &[DisplayItem],
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_y: f32,
    scale: f32,
    content: Clip,
) {
    let mut clips: Vec<Clip> = Vec::new();
    paint_list(canvas, fonts, items, images, scaled, 0.0, scroll_y, scale, content, &mut clips);
    canvas.set_clip(Some(content));
}

#[allow(clippy::too_many_arguments)]
fn paint_list(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    items: &[DisplayItem],
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_x_init: f32,
    scroll_y: f32,
    scale: f32,
    content: Clip,
    clips: &mut Vec<Clip>,
) {
    paint_list_indexed(canvas, fonts, items, items, 0, None, images, scaled, scroll_x_init, scroll_y, scale, content, clips);
}

#[allow(clippy::too_many_arguments)]
fn paint_list_indexed(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    items: &[DisplayItem],
    full_items: &[DisplayItem],
    base_idx: usize,
    index: Option<&DisplayIndex>,
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_x_init: f32,
    scroll_y: f32,
    scale: f32,
    content: Clip,
    clips: &mut Vec<Clip>,
) {
    let top = content.1 as f32;
    // Items wholly outside the part being painted (both X and Y) are skipped.
    let limit_rect = canvas.limit();
    let (limit_x, limit_y, limit_w, limit_h) = limit_rect;
    let cull_left = limit_x as f32;
    let cull_right = (limit_x + limit_w) as f32;
    let cull_top = top.max(limit_y as f32);
    let bottom = (limit_y + limit_h) as f32;
    let active_limit = intersect(content, limit_rect);
    // Sticky boxes and inner scroll containers shift the painted coordinate origin.
    let scroll_x = std::cell::Cell::new(scroll_x_init);
    let scroll = std::cell::Cell::new(scroll_y);
    let mut sticky: Vec<f32> = Vec::new();
    let mut scroll_stack: Vec<(f32, f32)> = Vec::new();
    let mut rounded_clips: Vec<Option<RoundedClipBackup>> = Vec::new();
    let to_x = |x: f32| (x - scroll_x.get()) * scale;
    let to_y = |y: f32| top + (y - scroll.get()) * scale;
    // A rectangle snapped to device pixels, at least one pixel thick.
    let rect = |canvas: &mut Canvas, x: f32, y: f32, w: f32, h: f32, color: Color, alpha: u8| {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let (x0, y0) = (to_x(x).round(), to_y(y).round());
        let x1 = to_x(x + w).round().max(x0 + 1.0);
        let y1 = to_y(y + h).round().max(y0 + 1.0);
        canvas.blend_rect(x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32, color, alpha);
    };

    let mut next = 0;
    while next < items.len() {
        let cur_idx = next;
        let item = &items[next];
        next += 1;
        match item {
            DisplayItem::PushTransform(t) => {
                // Everything up to the matching PopTransform goes through it.
                let mut depth = 1;
                let mut end = next;
                while end < items.len() {
                    match items[end] {
                        DisplayItem::PushTransform(_) => depth += 1,
                        DisplayItem::PopTransform => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                let inner = &items[next..end.min(items.len())];
                next = end + 1;
                let clip = clips.last().copied().unwrap_or(content);
                paint_transformed(canvas, fonts, inner, t, images, scaled, scroll_x.get(), scroll.get(), scale, top, clip);
                canvas.set_clip(Some(clip));
            }
            DisplayItem::PopTransform => {}
            DisplayItem::Rect { x, y, w, h, color, alpha, .. } => {
                if *alpha == 0 {
                    continue;
                }
                if to_y(*y + *h) < cull_top || to_y(*y) > bottom || to_x(*x + *w) < cull_left || to_x(*x) > cull_right {
                    continue;
                }
                rect(canvas, *x, *y, *w, *h, *color, *alpha);
            }
            DisplayItem::Backdrop { x, y, w, h, blur, filter, radii } => {
                if to_y(*y + *h) < cull_top || to_y(*y) > bottom || to_x(*x + *w) < cull_left || to_x(*x) > cull_right {
                    continue;
                }
                // The part of the canvas under the box (within what may be
                // painted now), with a margin to blur from, blurred in place.
                let (cx, cy, cw, ch) = canvas.clip();
                let (x0, y0) = ((to_x(*x).round() as i32).max(cx), (to_y(*y).round() as i32).max(cy));
                let (x1, y1) = ((to_x(*x + *w).round() as i32).min(cx + cw), (to_y(*y + *h).round() as i32).min(cy + ch));
                if x0 >= x1 || y0 >= y1 {
                    continue;
                }
                if !scaled.holes.is_empty() {
                    let mut hit_hole = false;
                    let w_px = canvas.width;
                    'scan_hole: for py in y0..y1 {
                        let row = &canvas.pixels[py as usize * w_px + x0 as usize..py as usize * w_px + x1 as usize];
                        if row.iter().any(|&p| (p >> 24) != 0) {
                            hit_hole = true;
                            break 'scan_hole;
                        }
                    }
                    if hit_hole {
                        scaled.backdrop_over_holes.push((x0, y0, x1 - x0, y1 - y0));
                    }
                }
                // With rounded corners, what lies outside the corner arcs is
                // put back afterwards (the filtered backdrop is clipped to the
                // border box with its radii, Filter Effects 2, 3).
                // The backdrop is the border box's part of what is painted:
                // the blur reads nothing outside it, nor outside the canvas.
                let area = (
                    (to_x(*x).round() as i32).max(0),
                    (to_y(*y).round() as i32).max(0),
                    (to_x(*x + *w).round() as i32).min(canvas.width as i32),
                    (to_y(*y + *h).round() as i32).min((canvas.pixels.len() / canvas.width.max(1)) as i32),
                );
                let corners = BackdropCorners::save(canvas, [to_x(*x), to_y(*y), to_x(*x + *w), to_y(*y + *h)], radii.map(|r| r * scale), (x0, y0, x1, y1));
                // Inside a layer drawn apart (a backdrop root: filter,
                // clip-path, mask, blend mode), the backdrop is that layer's
                // own pixels, transparent where it has nothing (Filter
                // Effects 2, 3.1). Its coverage (the top byte, 255 - alpha)
                // is filtered too. On the page itself everything is opaque.
                let in_layer = scaled.in_layer > 0;
                // Inspect alpha coverage inside `area` when painting inside a
                // scratch layer: if every pixel is `VIDEO_HOLE` (empty), the
                // backdrop filter is a no-op; if every pixel is fully opaque
                // (`top == 0`), we can use the fast opaque u32 pipeline directly.
                let (all_transparent, has_alpha_in_area) = if in_layer && area.0 < area.2 && area.1 < area.3 {
                    let mut all_hole = true;
                    let mut any_alpha = false;
                    for py in area.1..area.3 {
                        let row = &canvas.pixels[py as usize * canvas.width + area.0 as usize..py as usize * canvas.width + area.2 as usize];
                        for &p in row {
                            if p != VIDEO_HOLE {
                                all_hole = false;
                            }
                            if (p >> 24) != 0 {
                                any_alpha = true;
                            }
                        }
                        if !all_hole && any_alpha {
                            break;
                        }
                    }
                    (all_hole, any_alpha)
                } else {
                    (false, false)
                };
                if all_transparent {
                    continue;
                }
                let ops_slice = filter.as_deref().filter(|o| !o.is_empty());
                let pure_blur_sigma = match ops_slice {
                    None => Some(blur.clamp(0.0, 64.0) * scale),
                    Some([slop_style::FilterOp::Blur(b)]) => Some(b.clamp(0.0, 64.0) * scale),
                    _ => None,
                };
                if let Some(sigma) = pure_blur_sigma {
                    if sigma > 0.01 {
                        if has_alpha_in_area {
                            blur_backdrop_alpha(canvas, area, x0, y0, x1, y1, sigma);
                            let tops: Vec<u32> = (y0..y1)
                                .flat_map(|py| (x0..x1).map(move |px| (py, px)))
                                .map(|(py, px)| canvas.pixels[py as usize * canvas.width + px as usize] & 0xff00_0000)
                                .collect();
                            blur_backdrop_with_scratch(canvas, area, x0, y0, x1, y1, sigma, None, &mut scaled.backdrop_scratch);
                            let mut it = tops.into_iter();
                            for py in y0..y1 {
                                for px in x0..x1 {
                                    let i = py as usize * canvas.width + px as usize;
                                    let top = it.next().unwrap_or(0);
                                    let a = 255 - (top >> 24);
                                    let p = canvas.pixels[i];
                                    let c = |s: u32| ((p >> s) & 0xff).min(a);
                                    canvas.pixels[i] = top | (c(16) << 16) | (c(8) << 8) | c(0);
                                }
                            }
                        } else {
                            blur_backdrop_with_scratch(canvas, area, x0, y0, x1, y1, sigma, None, &mut scaled.backdrop_scratch);
                        }
                    }
                } else if let Some(ops) = ops_slice {
                    // Fast zero-allocation u32 pipeline for opaque backdrops whose
                    // filter chain consists solely of `blur()` and alpha-preserving
                    // color-matrix ops (`saturate`, `brightness`, `contrast`,
                    // `grayscale`, `sepia`, `hue-rotate`, `invert`), e.g. frosted
                    // glass headers (`backdrop-filter: blur(12px) saturate(1.4)`).
                    if !has_alpha_in_area && can_fast_u32_backdrop(ops) {
                        let mut idx = 0;
                        while idx < ops.len() {
                            let op = &ops[idx];
                            let blur_follows = ops[idx + 1..].iter().any(|o| matches!(o, slop_style::FilterOp::Blur(b) if *b > 0.0));
                            let (rx0, ry0, rx1, ry1) = if blur_follows { area } else { (x0, y0, x1, y1) };
                            match op {
                                slop_style::FilterOp::Blur(b) => {
                                    let sigma = b.clamp(0.0, 64.0) * scale;
                                    // Fuse an immediately following fixed-point color matrix
                                    // (such as `blur(12px) saturate(1.4)`) directly into the
                                    // upsample/writeback pass so canvas pixels are written once.
                                    let fused = if !blur_follows && idx + 1 < ops.len() {
                                        ops[idx + 1].color_matrix().and_then(|(mat, _)| {
                                            if mat == slop_style::FilterOp::IDENTITY_MATRIX {
                                                None
                                            } else {
                                                FixedColorMatrix::from_mat(&mat)
                                            }
                                        })
                                    } else {
                                        None
                                    };
                                    if sigma > 0.01 {
                                        blur_backdrop_with_scratch(
                                            canvas,
                                            area,
                                            rx0,
                                            ry0,
                                            rx1,
                                            ry1,
                                            sigma,
                                            fused,
                                            &mut scaled.backdrop_scratch,
                                        );
                                        if fused.is_some() {
                                            idx += 2;
                                            continue;
                                        }
                                    }
                                }
                                _ => {
                                    if let Some((mat, _)) = op.color_matrix() {
                                        if mat != slop_style::FilterOp::IDENTITY_MATRIX {
                                            apply_color_matrix_u32(canvas, rx0, ry0, rx1, ry1, &mat);
                                        }
                                    }
                                }
                            }
                            idx += 1;
                        }
                    } else {
                        let bw = (x1 - x0) as usize;
                        let bh = (y1 - y0) as usize;
                        let w_px = canvas.width;
                        let mut buf = Vec::with_capacity(bw * bh);
                        for py in y0..y1 {
                            let row = py as usize * w_px;
                            for px in x0..x1 {
                                let p = canvas.pixels[row + px as usize];
                                if in_layer {
                                    let a = (255 - (p >> 24)) as f32 / 255.0;
                                    buf.push([
                                        ((p >> 16) & 0xff) as f32 / 255.0,
                                        ((p >> 8) & 0xff) as f32 / 255.0,
                                        (p & 0xff) as f32 / 255.0,
                                        a,
                                    ]);
                                } else {
                                    buf.push([
                                        ((p >> 16) & 0xff) as f32 / 255.0,
                                        ((p >> 8) & 0xff) as f32 / 255.0,
                                        (p & 0xff) as f32 / 255.0,
                                        1.0,
                                    ]);
                                }
                            }
                        }
                        apply_filter_chain(&mut buf, bw, bh, ops, scale, [0.0, 0.0, bw as f32, bh as f32], true);
                        for py in y0..y1 {
                            let row = py as usize * w_px;
                            let by_i = (py - y0) as usize * bw;
                            for px in x0..x1 {
                                let s = buf[by_i + (px - x0) as usize];
                                let a = s[3].clamp(0.0, 1.0);
                                if in_layer {
                                    let a_u8 = (a * 255.0).round().clamp(0.0, 255.0) as u32;
                                    let top = (255 - a_u8) << 24;
                                    let r = (s[0].clamp(0.0, 1.0) * 255.0).round().min(a_u8 as f32) as u32;
                                    let g = (s[1].clamp(0.0, 1.0) * 255.0).round().min(a_u8 as f32) as u32;
                                    let b = (s[2].clamp(0.0, 1.0) * 255.0).round().min(a_u8 as f32) as u32;
                                    canvas.pixels[row + px as usize] = top | (r << 16) | (g << 8) | b;
                                } else {
                                    // Blend filtered result over existing opaque backdrop using its alpha
                                    // (e.g. backdrop-filter: opacity(0.5) blends 50% filtered + 50% original).
                                    let orig = canvas.pixels[row + px as usize];
                                    let inv = 1.0 - a;
                                    let blend = |sc: f32, dc: u32| ((sc.clamp(0.0, 1.0) * 255.0 + dc as f32 * inv).round().clamp(0.0, 255.0)) as u32;
                                    canvas.pixels[row + px as usize] = (blend(s[0], (orig >> 16) & 0xff) << 16)
                                        | (blend(s[1], (orig >> 8) & 0xff) << 8)
                                        | blend(s[2], orig & 0xff);
                                }
                            }
                        }
                    }
                }
                if let Some(c) = corners {
                    c.restore(canvas);
                }
            }
            DisplayItem::RoundRect { x, y, w, h, radii, corner_shape, color, alpha, .. } => {
                if *alpha == 0 {
                    continue;
                }
                if to_y(*y + *h) < cull_top || to_y(*y) > bottom || to_x(*x + *w) < cull_left || to_x(*x) > cull_right {
                    continue;
                }
                let (x0, y0) = (to_x(*x).round() as i32, to_y(*y).round() as i32);
                let (dw, dh) = (to_x(*x + *w).round() as i32 - x0, to_y(y + h).round() as i32 - y0);
                if dw <= 0 || dh <= 0 || dw > 16384 || dh > 16384 {
                    continue;
                }
                if !crate::mask_coverage::is_default_round(*corner_shape) {
                    let cov = crate::mask_coverage::superellipse_rect_coverage(
                        dw as usize,
                        dh as usize,
                        radii.map(|r| (r * scale).max(0.0)),
                        *corner_shape,
                    );
                    canvas.blend_coverage_u8(&cov, dw as usize, dh as usize, x0, y0, *color, *alpha, None);
                } else {
                    let r = radii.map(|r| (r * scale).round().max(0.0) as i32);
                    paint_round_rect(canvas, scaled, x0, y0, dw, dh, r, *color, *alpha);
                }
            }
            DisplayItem::Shadow { x, y, w, h, dx, dy, blur: b, spread, radii, corner_shape, color, alpha, inset } => {
                if *inset {
                    if to_y(*y + *h) < cull_top || to_y(*y) > bottom || to_x(*x + *w) < cull_left || to_x(*x) > cull_right {
                        continue;
                    }
                    let (x0, y0) = (to_x(*x).round() as i32, to_y(*y).round() as i32);
                    let (dw, dh) = (to_x(*x + *w).round() as i32 - x0, to_y(y + h).round() as i32 - y0);
                    if dw <= 0 || dh <= 0 || dw > 8192 || dh > 8192 {
                        continue;
                    }
                    if !crate::mask_coverage::is_default_round(*corner_shape) {
                        let cov = superellipse_inset_shadow_coverage(
                            dw as usize,
                            dh as usize,
                            radii.map(|r| (r * scale).max(0.0)),
                            *corner_shape,
                            *dx * scale,
                            *dy * scale,
                            *b * scale,
                            *spread * scale,
                        );
                        canvas.blend_coverage_u8(&cov, dw as usize, dh as usize, x0, y0, *color, *alpha, None);
                    } else {
                        let px = |v: f32| (v * scale).round() as i32;
                        let m = scaled.mask(MaskKey::InsetShadow(dw, dh, radii.map(px), px(*dx), px(*dy), px(*b), px(*spread)));
                        canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0, y0, *color, *alpha, m.skip);
                    }
                } else {
                    let reach = b + spread.abs() + dx.abs().max(dy.abs());
                    if to_y(*y + *h + reach) < cull_top || to_y(*y - reach) > bottom || to_x(*x + *w + reach) < cull_left || to_x(*x - reach) > cull_right {
                        continue;
                    }
                    let (x0, y0) = (to_x(*x).round() as i32, to_y(*y).round() as i32);
                    let (dw, dh) = (to_x(*x + *w).round() as i32 - x0, to_y(y + h).round() as i32 - y0);
                    if dw <= 0 || dh <= 0 || dw > 8192 || dh > 8192 {
                        continue;
                    }
                    if !crate::mask_coverage::is_default_round(*corner_shape) {
                        let (ox, oy, sw, sh, cov) = superellipse_outer_shadow_coverage(
                            dw as usize,
                            dh as usize,
                            radii.map(|r| (r * scale).max(0.0)),
                            *corner_shape,
                            *dx * scale,
                            *dy * scale,
                            *b * scale,
                            *spread * scale,
                        );
                        if sw > 0 && sh > 0 {
                            canvas.blend_coverage_u8(&cov, sw, sh, x0 + ox, y0 + oy, *color, *alpha, None);
                        }
                    } else {
                        let px = |v: f32| (v * scale).round() as i32;
                        let m = scaled.mask(MaskKey::Shadow(dw, dh, radii.map(px), px(*dx), px(*dy), px(*b), px(*spread)));
                        canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + m.dx, y0 + m.dy, *color, *alpha, m.skip);
                    }
                }
            }
            DisplayItem::Border { x, y, w, h, widths, colors, radii, corner_shape, .. } if *radii != [0.0; 4] => {
                if colors.iter().all(|c| c.1 == 0) {
                    continue;
                }
                if to_y(*y + *h) < cull_top || to_y(*y) > bottom || to_x(*x + *w) < cull_left || to_x(*x) > cull_right {
                    continue;
                }
                let (x0, y0) = (to_x(*x).round() as i32, to_y(*y).round() as i32);
                let (dw, dh) = (to_x(*x + *w).round() as i32 - x0, to_y(y + h).round() as i32 - y0);
                if dw <= 0 || dh <= 0 || dw > 16384 || dh > 16384 {
                    continue;
                }
                let px = |v: f32| (v * scale).round().max(if v > 0.0 { 1.0 } else { 0.0 }) as i32;
                let r = radii.map(|r| (r * scale).round().max(0.0) as i32);
                let bw = widths.map(px);
                let first_vis = (0..4).find(|&i| bw[i] > 0 && colors[i].1 > 0);
                let Some(first_i) = first_vis else { continue };
                let same_color = (0..4).all(|i| bw[i] == 0 || colors[i] == colors[first_i]);
                if !crate::mask_coverage::is_default_round(*corner_shape) {
                    let rf = radii.map(|v| (v * scale).max(0.0));
                    let bwf = bw.map(|v| v as f32);
                    if same_color {
                        let (color, alpha) = colors[first_i];
                        let cov = crate::mask_coverage::superellipse_border_coverage(
                            dw as usize,
                            dh as usize,
                            rf,
                            bwf,
                            *corner_shape,
                        );
                        canvas.blend_coverage_u8(&cov, dw as usize, dh as usize, x0, y0, color, alpha, None);
                    } else {
                        let rgba = crate::mask_coverage::superellipse_border_rgba(
                            dw as usize,
                            dh as usize,
                            rf,
                            bwf,
                            *colors,
                            *corner_shape,
                        );
                        canvas.draw_rgba(&rgba, dw as usize, dh as usize, x0, y0, 255);
                    }
                } else if same_color {
                    let (color, alpha) = colors[first_i];
                    paint_round_border(canvas, scaled, x0, y0, dw, dh, r, bw, color, alpha);
                } else {
                    paint_round_border_colors(canvas, scaled, x0, y0, dw, dh, r, bw, *colors);
                }
            }
            DisplayItem::Border { x, y, w, h, widths, colors, .. } => {
                if colors.iter().all(|c| c.1 == 0) {
                    continue;
                }
                if to_y(*y + *h) < cull_top || to_y(*y) > bottom || to_x(*x + *w) < cull_left || to_x(*x) > cull_right {
                    continue;
                }
                let [t, r, b, l] = *widths;
                // Sides of different colours meet on diagonals (CSS triangles).
                let shown: Vec<usize> = (0..4).filter(|&i| widths[i] > 0.0).collect();
                if shown.iter().any(|&i| colors[i] != colors[shown[0]]) {
                    let (x0, y0) = (to_x(*x).round() as i32, to_y(*y).round() as i32);
                    let (dw, dh) = (to_x(*x + *w).round() as i32 - x0, to_y(y + h).round() as i32 - y0);
                    if dw <= 0 || dh <= 0 || dw > 16384 || dh > 16384 {
                        continue;
                    }
                    let px = widths.map(|v| (v * scale).round() as i32);
                    for &side in shown.iter().filter(|&&i| colors[i].1 > 0) {
                        let m = scaled.mask(MaskKey::Side(dw, dh, px, side));
                        canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + m.dx, y0 + m.dy, colors[side].0, colors[side].1, None);
                    }
                    continue;
                }
                let inner = (h - t - b).max(0.0);
                rect(canvas, *x, *y, *w, t.min(*h), colors[0].0, colors[0].1);
                rect(canvas, *x, y + h - b, *w, b.min(*h), colors[2].0, colors[2].1);
                rect(canvas, *x, y + t, l.min(*w), inner, colors[3].0, colors[3].1);
                rect(canvas, x + w - r, y + t, r.min(*w), inner, colors[1].0, colors[1].1);
            }
            DisplayItem::GapRule { x, y, w, h, vertical, style, color, alpha } => {
                if *alpha == 0 || *w <= 0.0 || *h <= 0.0 {
                    continue;
                }
                if to_y(*y + *h) < cull_top || to_y(*y) > bottom || to_x(*x + *w) < cull_left || to_x(*x) > cull_right {
                    continue;
                }
                for (rx, ry, rw, rh, rc, ra, is_dot) in gap_rule_primitives(*x, *y, *w, *h, *vertical, *style, *color, *alpha) {
                    if is_dot {
                        let rad = (rw.min(rh) * 0.5 * scale).max(0.5);
                        let x0 = to_x(rx).round() as i32;
                        let y0 = to_y(ry).round() as i32;
                        let dw = to_x(rx + rw).round() as i32 - x0;
                        let dh = to_y(ry + rh).round() as i32 - y0;
                        if dw > 0 && dh > 0 && dw <= 16384 && dh <= 16384 {
                            let m = scaled.mask(MaskKey::Round(dw, dh, [rad.round() as i32; 4]));
                            canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + m.dx, y0 + m.dy, rc, ra, None);
                        }
                    } else {
                        rect(canvas, rx, ry, rw, rh, rc, ra);
                    }
                }
            }
            DisplayItem::BorderImage(bi) => {
                let [ax, ay, aw, ah] = bi.area();
                if bi.alpha == 0 || aw <= 0.0 || ah <= 0.0 {
                    continue;
                }
                if to_y(ay + ah) < cull_top || to_y(ay) > bottom || to_x(ax + aw) < cull_left || to_x(ax) > cull_right {
                    continue;
                }
                let x0 = to_x(ax).round() as i32;
                let y0 = to_y(ay).round() as i32;
                let dw = to_x(ax + aw).round() as i32 - x0;
                let dh = to_y(ay + ah).round() as i32 - y0;
                if dw <= 0 || dh <= 0 {
                    continue;
                }
                let vis = intersect((x0, y0, dw, dh), canvas.clip());
                if vis.2 <= 0 || vis.3 <= 0 {
                    continue;
                }
                let sub = [vis.0 - x0, vis.1 - y0, vis.0 - x0 + vis.2, vis.1 - y0 + vis.3];
                if let Some(img) = render_border_image(bi, images, scale, dw as u32, dh as u32, Some(sub)) {
                    canvas.draw_rgba(&img.rgba, img.width as usize, img.height as usize, vis.0, vis.1, bi.alpha);
                }
            }
            DisplayItem::Text { x, baseline, text, font, size, color, alpha } => {
                let b = to_y(*baseline);
                let px = size * scale;
                if b + px * 0.3 < cull_top || b - px * 1.2 > bottom || to_x(*x) > cull_right {
                    continue;
                }
                fonts.get(*font).draw_display(canvas, text, to_x(*x), b, px, *color, *alpha);
            }
            DisplayItem::Image { x, y, w, h, alpha, .. }
            | DisplayItem::Svg { x, y, w, h, alpha, .. }
            | DisplayItem::Picture { x, y, w, h, alpha, .. }
            | DisplayItem::Gradient { x, y, w, h, alpha, .. } => {
                let (x0, y0) = (to_x(*x).round(), to_y(*y).round());
                let (dw, dh) = (to_x(*x + *w).round() - x0, to_y(y + h).round() - y0);
                if y0 + dh < cull_top || y0 > bottom || x0 + dw < cull_left || x0 > cull_right || dw < 1.0 || dh < 1.0 {
                    continue;
                }
                // Large CSS gradients (e.g. tall page/stage backgrounds): rasterize
                // only the visible clipped slice instead of allocating and shading
                // tens of megabytes of offscreen pixels that thrash the image cache.
                if let DisplayItem::Gradient { gradient, .. } = item {
                    let vis = intersect((x0 as i32, y0 as i32, dw.min(1_000_000.0) as i32, dh.min(1_000_000.0) as i32), canvas.clip());
                    if vis.2 <= 0 || vis.3 <= 0 {
                        continue;
                    }
                    let full_area = (dw as u64).saturating_mul(dh as u64);
                    let vis_area = (vis.2 as u64).saturating_mul(vis.3 as u64);
                    let want_region = dw > 16384.0
                        || dh > 16384.0
                        || (full_area > 1_048_576
                            && vis_area.saturating_mul(4) < full_area.saturating_mul(3)
                            && !scaled.cache.contains_key(&(
                                Source::Gradient(ByAddress::new(gradient, scale)),
                                dw as u32,
                                dh as u32,
                            )));
                    if want_region {
                        let full_w = dw.clamp(1.0, u32::MAX as f32) as u32;
                        let full_h = dh.clamp(1.0, u32::MAX as f32) as u32;
                        let ox = vis.0 - x0 as i32;
                        let oy = vis.1 - y0 as i32;
                        let img = scaled.gradient_region(gradient, full_w, full_h, ox, oy, vis.2 as u32, vis.3 as u32, scale);
                        canvas.draw_rgba(&img.rgba, img.width as usize, img.height as usize, vis.0, vis.1, *alpha);
                        continue;
                    }
                }
                if dw > 16384.0 || dh > 16384.0 {
                    if let DisplayItem::Picture { url, .. } = item
                        && let Some(pic) = images.urls.and_then(|m| m.get(&**url))
                    {
                        let (cx, cy, cw, ch) = canvas.clip();
                        let vx0 = x0.max(cx as f32).floor();
                        let vy0 = y0.max(cy as f32).floor();
                        let vx1 = (x0 + dw).min((cx + cw) as f32).ceil();
                        let vy1 = (y0 + dh).min((cy + ch) as f32).ceil();
                        let (vw, vh) = ((vx1 - vx0) as i32, (vy1 - vy0) as i32);
                        if vw > 0 && vh > 0 && vw <= 16384 && vh <= 16384 {
                            if let Some(svg) = pic.vector.as_ref() {
                                let img = svg.render_region(dw, dh, vx0 - x0, vy0 - y0, vw as u32, vh as u32, scale);
                                canvas.draw_rgba(&img.rgba, img.width as usize, img.height as usize, vx0 as i32, vy0 as i32, *alpha);
                            } else if pic.image.width > 0 && pic.image.height > 0 && !pic.image.rgba.is_empty() {
                                let (sw, sh) = (pic.image.width as usize, pic.image.height as usize);
                                let mut buf = vec![0u8; vw as usize * vh as usize * 4];
                                for row in 0..vh as usize {
                                    let sy = (((vy0 - y0 + row as f32 + 0.5) * sh as f32 / dh) as usize).min(sh - 1);
                                    for col in 0..vw as usize {
                                        let sx = (((vx0 - x0 + col as f32 + 0.5) * sw as f32 / dw) as usize).min(sw - 1);
                                        let si = (sy * sw + sx) * 4;
                                        let di = (row * vw as usize + col) * 4;
                                        buf[di..di + 4].copy_from_slice(&pic.image.rgba[si..si + 4]);
                                    }
                                }
                                canvas.draw_rgba(&buf, vw as usize, vh as usize, vx0 as i32, vy0 as i32, *alpha);
                            }
                        }
                    }
                    continue;
                }
                let (w, h) = (dw as u32, dh as u32);
                // A video drawn by the browser: leave a hole where it shows.
                if let DisplayItem::Image { node, radii, full, alpha, .. } = item
                    && scaled.in_layer == 0
                    && *alpha == 255
                    && radii.iter().all(|&r| r == 0.0)
                    && scaled.punch.contains(node)
                {
                    let visible = intersect((x0 as i32, y0 as i32, w as i32, h as i32), canvas.clip());
                    if visible.2 > 0 && visible.3 > 0 {
                        canvas.fill_rect(visible.0, visible.1, visible.2, visible.3, VIDEO_HOLE);
                        let (fx, fy) = (to_x(full[0]), to_y(full[1]));
                        scaled.holes.push((*node, visible, [fx, fy, full[2] * scale, full[3] * scale]));
                    }
                    scaled.place(*node, visible);
                    continue;
                }
                // Direct zero-allocation YUV420 / NV12 -> Canvas fast path for
                // software-painted video frames (skips per-frame RGBA heap
                // allocation, `ScaledImages` thumbnail cache churn, and the
                // extra `draw_rgba` memory pass; rounded corners only save and
                // mask the four tiny r×r corner patches).
                if let DisplayItem::Image { node, radii, full, alpha, .. } = item
                    && images.preview.is_none_or(|(id, _)| id != *node)
                    && let Some(p) = images.nodes.and_then(|m| m.get(node))
                    && p.vector.is_none()
                    && p.image.rgba.is_empty()
                    && (p.yuv.is_some() || p.nv12.is_some())
                {
                    let (fx, fy) = (to_x(full[0]).round(), to_y(full[1]).round());
                    let (fw, fh) = (to_x(full[0] + full[2]).round() - fx, to_y(full[1] + full[3]).round() - fy);
                    let whole = (fw.clamp(1.0, 16384.0) as u32, fh.clamp(1.0, 16384.0) as u32);
                    let crop = [(x0 - fx) as i32, (y0 - fy) as i32, w as i32, h as i32];
                    let radii_px = radii.map(|r| (r * scale).round() as i32);
                    let crop_in_bounds = crop[0] >= 0
                        && crop[1] >= 0
                        && crop[0].saturating_add(crop[2]) <= whole.0 as i32
                        && crop[1].saturating_add(crop[3]) <= whole.1 as i32;
                    if crop_in_bounds && (*alpha == 255 || radii_px == [0; 4]) {
                        let mut saved_corners: Vec<(usize, u8, i32, i32, (i32, i32, i32, i32), Vec<u32>)> = Vec::new();
                        if radii_px != [0; 4] {
                            let (cw, ch) = (w as usize, h as usize);
                            let fitted = slop_svg::fit_radii(cw as f32, ch as f32, radii_px.map(|r| r.max(0) as f32));
                            let corners = [
                                (fitted[0].ceil() as usize, 0usize, 0usize, 0u8),
                                (fitted[1].ceil() as usize, 1usize, 0usize, 1u8),
                                (fitted[2].ceil() as usize, 1usize, 1usize, 2u8),
                                (fitted[3].ceil() as usize, 0usize, 1usize, 3u8),
                            ];
                            let cclip = canvas.clip();
                            for (r_px, right, bottom, q) in corners {
                                if r_px == 0 || r_px > cw || r_px > ch {
                                    continue;
                                }
                                let (mw, mh) = {
                                    let m = scaled.mask(MaskKey::Corner(r_px as i32, q));
                                    (m.w, m.h)
                                };
                                let ox = x0 as i32 + if right == 0 { 0 } else { (cw - mw) as i32 };
                                let oy = y0 as i32 + if bottom == 0 { 0 } else { (ch - mh) as i32 };
                                let vis = intersect((ox, oy, mw as i32, mh as i32), cclip);
                                if vis.2 <= 0 || vis.3 <= 0 {
                                    continue;
                                }
                                let mut bg = Vec::with_capacity((vis.2 as usize) * (vis.3 as usize));
                                for py in vis.1..vis.1 + vis.3 {
                                    let row = py as usize * canvas.width;
                                    bg.extend_from_slice(&canvas.pixels[row + vis.0 as usize..row + (vis.0 + vis.2) as usize]);
                                }
                                saved_corners.push((r_px, q, ox, oy, vis, bg));
                            }
                        }
                        if let Some(yuv) = &p.yuv {
                            canvas.draw_yuv420_scaled(
                                &yuv.y,
                                yuv.y_stride,
                                &yuv.u,
                                &yuv.v,
                                yuv.uv_stride,
                                yuv.width as usize,
                                yuv.height as usize,
                                fx as i32,
                                fy as i32,
                                whole.0 as usize,
                                whole.1 as usize,
                                x0 as i32,
                                y0 as i32,
                                w as usize,
                                h as usize,
                                *alpha,
                            );
                        } else if let Some(nv12) = &p.nv12 {
                            canvas.draw_nv12_scaled(
                                &nv12.y,
                                nv12.y_stride,
                                &nv12.uv,
                                nv12.uv_stride,
                                nv12.width as usize,
                                nv12.height as usize,
                                fx as i32,
                                fy as i32,
                                whole.0 as usize,
                                whole.1 as usize,
                                x0 as i32,
                                y0 as i32,
                                w as usize,
                                h as usize,
                                *alpha,
                            );
                        }
                        for (r_px, q, ox, oy, vis, bg) in saved_corners {
                            let m = scaled.mask(MaskKey::Corner(r_px as i32, q));
                            let (vw, vh) = (vis.2 as usize, vis.3 as usize);
                            for dy in 0..vh {
                                let py = vis.1 + dy as i32;
                                let my = (py - oy) as usize;
                                let dst_row = py as usize * canvas.width + vis.0 as usize;
                                let m_row = my * m.w + (vis.0 - ox) as usize;
                                let bg_row = dy * vw;
                                for dx in 0..vw {
                                    let cov = m.coverage[m_row + dx];
                                    if cov < 255 {
                                        let vid_px = canvas.pixels[dst_row + dx];
                                        canvas.pixels[dst_row + dx] = slop_gfx::blend_over_rgb(bg[bg_row + dx], vid_px, cov);
                                    }
                                }
                            }
                        }
                        let visible = intersect((x0 as i32, y0 as i32, w as i32, h as i32), canvas.clip());
                        scaled.place(*node, visible);
                        continue;
                    }
                }
                let mut owned_override: Option<Image> = None;
                let image = match item {
                    DisplayItem::Image { node, radii, full, .. } => images.nodes.and_then(|m| m.get(node)).map(|p| {
                        if let Some((id, preview)) = images.preview && id == *node {
                            let radii = radii.map(|r| (r * scale).round() as i32);
                            return scaled.cropped(preview, Source::Node(*node), (w, h), [0, 0, w as i32, h as i32], radii, scale);
                        }
                        let (fx, fy) = (to_x(full[0]).round(), to_y(full[1]).round());
                        let (fw, fh) = (to_x(full[0] + full[2]).round() - fx, to_y(full[1] + full[3]).round() - fy);
                        let whole = (fw.clamp(1.0, 16384.0) as u32, fh.clamp(1.0, 16384.0) as u32);
                        let crop = [(x0 - fx) as i32, (y0 - fy) as i32, w as i32, h as i32];
                        let radii = radii.map(|r| (r * scale).round() as i32);
                        let node_style = images.styles.and_then(|st| st.get(*node)).and_then(|s| s.as_ref());
                        let do_unorient = p.orientation > 1
                            && p.vector.is_none()
                            && !p.image.rgba.is_empty()
                            && node_style.is_some_and(|s| s.image_orientation == slop_style::ImageOrientation::None);
                        let do_nearest = p.vector.is_none()
                            && !p.image.rgba.is_empty()
                            && (whole.0 > p.image.width || whole.1 > p.image.height)
                            && node_style.is_some_and(|s| matches!(s.image_rendering, slop_style::ImageRendering::Pixelated));
                        if (do_unorient || do_nearest) && radii == [0; 4] {
                            let base_owned;
                            let base: &Image = if do_unorient {
                                base_owned = slop_image::unorient(&p.image, p.orientation);
                                &base_owned
                            } else {
                                &p.image
                            };
                            let filter = if do_nearest { slop_image::ResizeFilter::Nearest } else { slop_image::ResizeFilter::Auto };
                            let resized = base.resize_with(whole.0, whole.1, filter);
                            let final_img = if crop == [0, 0, whole.0 as i32, whole.1 as i32] {
                                resized
                            } else {
                                let mut out = Image { width: w, height: h, rgba: vec![0; (w as usize) * (h as usize) * 4] };
                                for dy in 0..h as i32 {
                                    let sy = crop[1] + dy;
                                    if sy < 0 || sy >= resized.height as i32 {
                                        continue;
                                    }
                                    for dx in 0..w as i32 {
                                        let sx = crop[0] + dx;
                                        if sx < 0 || sx >= resized.width as i32 {
                                            continue;
                                        }
                                        let si = ((sy as usize) * (resized.width as usize) + (sx as usize)) * 4;
                                        let di = ((dy as usize) * (w as usize) + (dx as usize)) * 4;
                                        out.rgba[di..di + 4].copy_from_slice(&resized.rgba[si..si + 4]);
                                    }
                                }
                                out
                            };
                            owned_override = Some(final_img);
                            return owned_override.as_ref().unwrap();
                        }
                        if crop == [0, 0, whole.0 as i32, whole.1 as i32] && radii == [0; 4] {
                            scaled.picture(p, Source::Node(*node), w, h, scale)
                        } else {
                            scaled.cropped(p, Source::Node(*node), whole, crop, radii, scale)
                        }
                    }),
                    DisplayItem::Picture { url, .. } => images.urls.and_then(|m| m.get(&**url)).map(|p| scaled.picture(p, Source::Url(url.clone()), w, h, scale)),
                    DisplayItem::Svg { node, color, .. } => scaled.inline_svg(images, *node, *color, w, h, scale),
                    DisplayItem::Gradient { gradient, .. } => Some(scaled.gradient(gradient, w, h, scale)),
                    _ => None,
                };
                if let Some(image) = &image
                    && let DisplayItem::Image { node, .. } = item
                    && std::env::var_os("SLOP_DEBUG_IMAGES").is_some()
                {
                    let opaque = image.rgba.chunks(4).filter(|p| p[3] > 0).count();
                    eprintln!("paint: image node {node} {}x{} at {x0},{y0} clip {:?}, {opaque} visible pixels", image.width, image.height, canvas.clip());
                }
                if let Some(image) = image {
                    canvas.draw_rgba(&image.rgba, image.width as usize, image.height as usize, x0 as i32, y0 as i32, *alpha);
                } else if let DisplayItem::Image { node, .. } = item
                    && std::env::var_os("SLOP_DEBUG_IMAGES").is_some()
                {
                    eprintln!("paint: no picture for image node {node} ({} pictures known)", images.nodes.map_or(0, |m| m.len()));
                }
                if let DisplayItem::Image { node, .. } = item {
                    let visible = intersect((x0 as i32, y0 as i32, w as i32, h as i32), canvas.clip());
                    scaled.place(*node, visible);
                }
            }
            DisplayItem::Backgrounds { paint, items, mask, .. } => {
                if to_y(paint[1] + paint[3]) < cull_top || to_y(paint[1]) > bottom || to_x(paint[0] + paint[2]) < cull_left || to_x(paint[0]) > cull_right {
                    continue;
                }
                match mask {
                    None => paint_list(canvas, fonts, items, images, scaled, scroll_x.get(), scroll.get(), scale, content, clips),
                    Some(m) => paint_masked(canvas, items, m, *paint, images, scaled, scroll_x.get(), scroll.get(), scale, top),
                }
            }
            DisplayItem::PushClip { x, y, w, h, radii, corner_shape, .. } => {
                let (x0, y0) = (to_x(*x).round(), to_y(*y).round());
                let (x1, y1) = (to_x(*x + *w).round(), to_y(y + h).round());
                let rect_clip = (x0.clamp(-1e6, 1e6) as i32, y0.clamp(-1e6, 1e6) as i32, (x1 - x0).clamp(0.0, 2e6) as i32, (y1 - y0).clamp(0.0, 2e6) as i32);
                let clip = intersect(clips.last().copied().unwrap_or(content), rect_clip);
                let vis_clip = intersect(clip, active_limit);
                if vis_clip.2 <= 0 || vis_clip.3 <= 0 {
                    // Nothing inside this offscreen/empty clip can paint into the
                    // viewport except `PushFixed` descendants (which escape clips).
                    let mut depth = 1usize;
                    while next < items.len() && depth > 0 {
                        match &items[next] {
                            DisplayItem::PushClip { .. } => {
                                depth += 1;
                                next += 1;
                            }
                            DisplayItem::PopClip => {
                                depth -= 1;
                                next += 1;
                            }
                            DisplayItem::PushFixed => {
                                next += 1;
                                let mut fdepth = 1usize;
                                let start = next;
                                while next < items.len() {
                                    match items[next] {
                                        DisplayItem::PushFixed => fdepth += 1,
                                        DisplayItem::PopFixed => {
                                            fdepth -= 1;
                                            if fdepth == 0 {
                                                break;
                                            }
                                        }
                                        _ => {}
                                    }
                                    next += 1;
                                }
                                let inner = &items[start..next.min(items.len())];
                                if next < items.len() {
                                    next += 1;
                                }
                                paint_list(canvas, fonts, inner, images, scaled, 0.0, 0.0, scale, content, &mut Vec::new());
                                canvas.set_clip(Some(clips.last().copied().unwrap_or(content)));
                            }
                            _ => {
                                next += 1;
                            }
                        }
                    }
                    continue;
                }
                let backup = RoundedClipBackup::capture(canvas, rect_clip, clip, *radii, *corner_shape, scale);
                rounded_clips.push(backup);
                clips.push(clip);
                canvas.set_clip(Some(clip));
            }
            DisplayItem::PopClip => {
                if let Some(Some(backup)) = rounded_clips.pop() {
                    backup.apply(canvas);
                }
                clips.pop();
                canvas.set_clip(Some(clips.last().copied().unwrap_or(content)));
            }
            DisplayItem::PushSticky { box_rect, cb_rect, top: st_top, bottom: st_bottom, left, right, rtl } => {
                let acc_dy = scroll_y - scroll.get();
                let mut br = *box_rect;
                let mut cr = *cb_rect;
                br[1] += acc_dy;
                cr[1] += acc_dy;
                let vp_w = content.2 as f32 / scale;
                let vp_h = content.3 as f32 / scale;
                let (_, dy) = slop_layout::sticky_offset(br, cr, *st_top, *st_bottom, *left, *right, *rtl, 0.0, scroll_y, vp_w, vp_h);
                sticky.push(dy);
                scroll.set(scroll.get() - dy);
            }
            DisplayItem::PopSticky => {
                if let Some(dy) = sticky.pop() {
                    scroll.set(scroll.get() + dy);
                }
            }
            DisplayItem::PushFixed => {
                // Fixed content stays put while the page scrolls: everything
                // up to the matching PopFixed is painted unscrolled, and
                // outside the clips of the page around it.
                let mut depth = 1;
                let mut end = next;
                while end < items.len() {
                    match items[end] {
                        DisplayItem::PushFixed => depth += 1,
                        DisplayItem::PopFixed => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                let inner = &items[next..end.min(items.len())];
                next = end + 1;
                paint_list(canvas, fonts, inner, images, scaled, 0.0, 0.0, scale, content, &mut Vec::new());
                canvas.set_clip(Some(clips.last().copied().unwrap_or(content)));
            }
            DisplayItem::PushScroll { node, baked, multiplier, .. } => {
                let (dx, dy) = if multiplier.x != 0.0 || multiplier.y != 0.0 {
                    if let Some(live) = images.element_scroll.and_then(|m| m.get(node)) {
                        ((live.x - baked.x) * multiplier.x, (live.y - baked.y) * multiplier.y)
                    } else {
                        (0.0, 0.0)
                    }
                } else {
                    (0.0, 0.0)
                };
                if let Some(idx) = index
                    && let Some((pop_idx, sub_chunks)) = idx.scroll_chunks.get(&(base_idx + cur_idx))
                {
                    let inner_sx = scroll_x.get() - dx;
                    let inner_sy = scroll.get() - dy;
                    let eff_clip = intersect(clips.last().copied().unwrap_or(content), active_limit);
                    let sc_top = (eff_clip.1 as f32).max(cull_top);
                    let sc_bot = ((eff_clip.1 + eff_clip.3) as f32).min(bottom);
                    for sc in sub_chunks {
                        if sc.min_y.is_finite() && sc.max_y.is_finite() {
                            let dev_y0 = top + (sc.min_y - inner_sy) * scale;
                            let dev_y1 = top + (sc.max_y - inner_sy) * scale;
                            if dev_y1 < sc_top || dev_y0 > sc_bot {
                                continue;
                            }
                        }
                        paint_list_indexed(
                            canvas,
                            fonts,
                            &full_items[sc.start..sc.end],
                            full_items,
                            sc.start,
                            Some(idx),
                            images,
                            scaled,
                            inner_sx,
                            inner_sy,
                            scale,
                            content,
                            clips,
                        );
                    }
                    next = (*pop_idx + 1).saturating_sub(base_idx);
                    continue;
                }
                scroll_stack.push((dx, dy));
                if dx != 0.0 {
                    scroll_x.set(scroll_x.get() - dx);
                }
                if dy != 0.0 {
                    scroll.set(scroll.get() - dy);
                }
            }
            DisplayItem::PopScroll => {
                if let Some((dx, dy)) = scroll_stack.pop() {
                    if dx != 0.0 {
                        scroll_x.set(scroll_x.get() + dx);
                    }
                    if dy != 0.0 {
                        scroll.set(scroll.get() + dy);
                    }
                }
            }
            DisplayItem::PopFixed | DisplayItem::FixedSlot(_) => {}
            DisplayItem::PushLayer { .. } | DisplayItem::LayerContent | DisplayItem::PopLayer => {}
        }
    }
    while let Some(opt) = rounded_clips.pop() {
        if let Some(backup) = opt {
            backup.apply(canvas);
        }
    }
}

/// Saves only the 4 corner backdrop patches of a rounded `PushClip` so CPU
/// clipping rounds corners (and elliptical `clip-path: circle()/ellipse()`)
/// accurately without allocating an offscreen canvas for the entire box.
struct RoundedClipBackup {
    rect: [f32; 4],
    ellipse: bool,
    radii: [f32; 4],
    corner_shape: [f32; 4],
    patches: Vec<(i32, i32, i32, i32, Vec<u32>)>,
}

impl RoundedClipBackup {
    fn capture(canvas: &Canvas, rect_clip: Clip, active_clip: Clip, radii: [f32; 4], corner_shape: [f32; 4], scale: f32) -> Option<Self> {
        let ellipse = radii[0] < 0.0;
        if !ellipse && !radii.iter().any(|&r| r > 0.0) {
            return None;
        }
        let (rx, ry, rw, rh) = rect_clip;
        if rw <= 0 || rh <= 0 || active_clip.2 <= 0 || active_clip.3 <= 0 {
            return None;
        }
        let bounds = intersect(active_clip, canvas.limit());
        if bounds.2 <= 0 || bounds.3 <= 0 {
            return None;
        }
        let fitted = if ellipse {
            [rw as f32 * 0.5; 4]
        } else {
            slop_svg::fit_radii(rw as f32, rh as f32, radii.map(|r| (r * scale).max(0.0)))
        };
        let mut patches = Vec::new();
        let save_region = |patches: &mut Vec<(i32, i32, i32, i32, Vec<u32>)>, reg: Clip| {
            let r = intersect(bounds, reg);
            if r.2 <= 0 || r.3 <= 0 {
                return;
            }
            let (x0, y0, w, h) = r;
            let mut buf = Vec::with_capacity((w * h) as usize);
            for y in y0..y0 + h {
                let row = y as usize * canvas.width;
                buf.extend_from_slice(&canvas.pixels[row + x0 as usize..row + (x0 + w) as usize]);
            }
            patches.push((x0, y0, w, h, buf));
        };
        if ellipse {
            save_region(&mut patches, rect_clip);
        } else {
            let corners = [
                (fitted[0].ceil() as i32, 0, 0), // top-left
                (fitted[1].ceil() as i32, 1, 0), // top-right
                (fitted[2].ceil() as i32, 1, 1), // bottom-right
                (fitted[3].ceil() as i32, 0, 1), // bottom-left
            ];
            for (r_px, right, bottom) in corners {
                if r_px <= 0 {
                    continue;
                }
                let cx = if right == 0 { rx } else { rx + rw - r_px };
                let cy = if bottom == 0 { ry } else { ry + rh - r_px };
                save_region(&mut patches, (cx, cy, r_px, r_px));
            }
        }
        if patches.is_empty() {
            return None;
        }
        Some(RoundedClipBackup {
            rect: [rx as f32, ry as f32, rw as f32, rh as f32],
            ellipse,
            radii: fitted,
            corner_shape,
            patches,
        })
    }

    fn coverage(&self, px: f32, py: f32) -> f32 {
        let [rx, ry, rw, rh] = self.rect;
        if self.ellipse {
            let (a, b) = (rw * 0.5, rh * 0.5);
            if a <= 0.0 || b <= 0.0 {
                return 0.0;
            }
            let nx = (px - (rx + a)) / a;
            let ny = (py - (ry + b)) / b;
            let len = (nx * nx + ny * ny).sqrt();
            if len <= 1e-6 {
                return 1.0;
            }
            let grad = ((nx / a).powi(2) + (ny / b).powi(2)).sqrt();
            let dist = if grad > 0.0 { (len - 1.0) / grad } else { 0.0 };
            return (0.5 - dist).clamp(0.0, 1.0);
        }
        if !crate::mask_coverage::is_default_round(self.corner_shape) {
            const SUB: [f32; 4] = [-0.375, -0.125, 0.125, 0.375];
            let mut hits = 0u32;
            for &sy in &SUB {
                for &sx in &SUB {
                    if crate::mask_coverage::superellipse_rect_inside(
                        px + sx - rx,
                        py + sy - ry,
                        rw,
                        rh,
                        self.radii,
                        self.corner_shape,
                    ) {
                        hits += 1;
                    }
                }
            }
            return hits as f32 / 16.0;
        }
        let [tl, tr, br, bl] = self.radii;
        let (dx, dy, r) = if px < rx + tl && py < ry + tl {
            (rx + tl - px, ry + tl - py, tl)
        } else if px > rx + rw - tr && py < ry + tr {
            (px - (rx + rw - tr), ry + tr - py, tr)
        } else if px > rx + rw - br && py > ry + rh - br {
            (px - (rx + rw - br), py - (ry + rh - br), br)
        } else if px < rx + bl && py > ry + rh - bl {
            (rx + bl - px, py - (ry + rh - bl), bl)
        } else {
            return 1.0;
        };
        let dist = (dx * dx + dy * dy).sqrt() - r;
        (0.5 - dist).clamp(0.0, 1.0)
    }

    fn apply(self, canvas: &mut Canvas) {
        for (x0, y0, w, h, saved) in &self.patches {
            let (x0, y0, w, h) = (*x0, *y0, *w, *h);
            for dy in 0..h {
                let py = (y0 + dy) as f32 + 0.5;
                let row = (y0 + dy) as usize * canvas.width;
                let srow = (dy * w) as usize;
                for dx in 0..w {
                    let cov = self.coverage((x0 + dx) as f32 + 0.5, py);
                    if cov >= 1.0 {
                        continue;
                    }
                    let dst_idx = row + (x0 + dx) as usize;
                    let bg = saved[srow + dx as usize];
                    // Nothing was painted here inside the clip: leave the
                    // pixel as it is (a video hole stays one).
                    if canvas.pixels[dst_idx] == bg {
                        continue;
                    }
                    if cov <= 0.0 {
                        canvas.pixels[dst_idx] = bg;
                    } else {
                        let fg = canvas.pixels[dst_idx];
                        let a = (cov * 255.0 + 0.5) as u32;
                        let inv = 255 - a;
                        let out_inv = (((fg >> 24) & 0xff) * a + ((bg >> 24) & 0xff) * inv + 127) / 255;
                        let r = (((fg >> 16) & 0xff) * a + ((bg >> 16) & 0xff) * inv + 127) / 255;
                        let g = (((fg >> 8) & 0xff) * a + ((bg >> 8) & 0xff) * inv + 127) / 255;
                        let b = ((fg & 0xff) * a + (bg & 0xff) * inv + 127) / 255;
                        canvas.pixels[dst_idx] = (out_inv << 24) | (r << 16) | (g << 8) | b;
                    }
                }
            }
        }
    }
}

/// The device rectangle (x, y, w, h) of a tile, and the image drawn there.
fn tile_image<'a>(item: &DisplayItem, images: &PageImages<'a>, scaled: &'a mut ScaledImages, to_device: impl Fn(f32, f32) -> (f32, f32), scale: f32) -> Option<(i32, i32, &'a Image, u8)> {
    let (x, y, w, h, alpha) = match item {
        DisplayItem::Picture { x, y, w, h, alpha, .. } | DisplayItem::Gradient { x, y, w, h, alpha, .. } => (*x, *y, *w, *h, *alpha),
        _ => return None,
    };
    let (x0, y0) = to_device(x, y);
    let (x1, y1) = to_device(x + w, y + h);
    let (x0, y0, dw, dh) = (x0.round(), y0.round(), x1.round() - x0.round(), y1.round() - y0.round());
    if dw < 1.0 || dh < 1.0 || dw > 16384.0 || dh > 16384.0 {
        return None;
    }
    let (w, h) = (dw as u32, dh as u32);
    let image = match item {
        DisplayItem::Picture { url, .. } => {
            if url.starts_with("__slop_svg_mask__:") {
                scaled.inline_svg_mask(images, url, w, h)
            } else {
                images.urls.and_then(|m| m.get(&**url)).map(|p| scaled.picture(p, Source::Url(url.clone()), w, h, scale))
            }
        }
        DisplayItem::Gradient { gradient, .. } => Some(scaled.gradient(gradient, w, h, scale)),
        _ => None,
    }?;
    Some((x0 as i32, y0 as i32, image, alpha))
}

enum TileSource {
    Url(Rc<str>, u32, u32),
    Gradient(ByAddress, u32, u32),
}

/// Prepare a tile's image in `scaled` and return its device origin, lookup
/// key and alpha so multiple tiles can be borrowed from `scaled` at once.
fn prepare_tile(item: &DisplayItem, images: &PageImages, scaled: &mut ScaledImages, to_device: impl Fn(f32, f32) -> (f32, f32), scale: f32) -> Option<(i32, i32, TileSource, u8)> {
    let (x, y, w, h, alpha) = match item {
        DisplayItem::Picture { x, y, w, h, alpha, .. } | DisplayItem::Gradient { x, y, w, h, alpha, .. } => (*x, *y, *w, *h, *alpha),
        _ => return None,
    };
    let (x0, y0) = to_device(x, y);
    let (x1, y1) = to_device(x + w, y + h);
    let (x0, y0, dw, dh) = (x0.round(), y0.round(), x1.round() - x0.round(), y1.round() - y0.round());
    if dw < 1.0 || dh < 1.0 || dw > 16384.0 || dh > 16384.0 {
        return None;
    }
    let (w, h) = (dw as u32, dh as u32);
    let src = match item {
        DisplayItem::Picture { url, .. } => {
            let p = images.urls.and_then(|m| m.get(&**url))?;
            let _ = scaled.picture(p, Source::Url(url.clone()), w, h, scale);
            TileSource::Url(url.clone(), w, h)
        }
        DisplayItem::Gradient { gradient, .. } => {
            let _ = scaled.gradient(gradient, w, h, scale);
            TileSource::Gradient(ByAddress::new(gradient, scale), w, h)
        }
        _ => return None,
    };
    Some((x0 as i32, y0 as i32, src, alpha))
}

fn lookup_tile<'a>(src: &TileSource, images: &'a PageImages<'a>, scaled: &'a ScaledImages) -> Option<&'a Image> {
    match src {
        TileSource::Url(url, w, h) => {
            let p = images.urls.and_then(|m| m.get(&**url))?;
            if p.vector.is_none() && p.image.width == *w && p.image.height == *h {
                Some(&p.image)
            } else {
                scaled.cache.get(&(Source::Url(url.clone()), *w, *h)).map(|(_, img)| img)
            }
        }
        TileSource::Gradient(g, w, h) => scaled.cache.get(&(Source::Gradient(g.clone()), *w, *h)).map(|(_, img)| img),
    }
}

/// A masked box's background: its colour, then its background tiles, each
/// drawn only where the mask tiles are opaque (their alphas add up like
/// `mask-composite: add`). `paint` is the border box, in CSS pixels.
#[allow(clippy::too_many_arguments)]
fn paint_masked(canvas: &mut Canvas, items: &[DisplayItem], m: &slop_layout::MaskFill, paint: [f32; 4], images: &PageImages, scaled: &mut ScaledImages, scroll_x: f32, scroll_y: f32, scale: f32, top: f32) {
    let to_device = |x: f32, y: f32| ((x - scroll_x) * scale, top + (y - scroll_y) * scale);
    // The part of the border box that can show: inside it and the clip.
    let (px0, py0) = to_device(paint[0], paint[1]);
    let (px1, py1) = to_device(paint[0] + paint[2], paint[1] + paint[3]);
    let prev_clip = canvas.clip();
    let (cx, cy, cw, ch) = prev_clip;
    let x0 = (px0.round() as i32).max(cx);
    let y0 = (py0.round() as i32).max(cy);
    let x1 = (px1.round() as i32).min(cx + cw);
    let y1 = (py1.round() as i32).min(cy + ch);
    if x0 >= x1 || y0 >= y1 || (x1 - x0) as i64 * (y1 - y0) as i64 > 4_000_000 {
        return;
    }
    canvas.set_clip(Some((x0, y0, x1 - x0, y1 - y0)));
    // Single-tile mask fast path (e.g. `mask-image: radial-gradient(...)` or a
    // single SVG icon): read the mask image's alpha directly without allocating
    // a full-box coverage buffer or per-tile scratch buffers.
    let mut mask_tiles = m.items.iter().filter(|i| matches!(i, DisplayItem::Picture { .. } | DisplayItem::Gradient { .. }));
    let first_mask = mask_tiles.next();
    if let Some(mask_item) = first_mask
        && mask_tiles.next().is_none()
        && m.is_simple()
    {
        if let Some((mx, my, mask_src, _)) = prepare_tile(mask_item, images, scaled, to_device, scale) {
            // Pre-warm all visible background tiles once (most tiled backgrounds
            // reuse one cached image across hundreds of tiles).
            let mut prepared_bg: Vec<(i32, i32, TileSource, u8)> = Vec::new();
            let mut last_grad: Option<(usize, u32, u32, TileSource)> = None;
            for item in items {
                // Fast check for repeated gradient tiles sharing the same Arc.
                if let DisplayItem::Gradient { x, y, w, h, gradient, alpha } = item {
                    let (tx0, ty0) = to_device(*x, *y);
                    let (tx1, ty1) = to_device(*x + *w, *y + *h);
                    let (tx0, ty0, dw, dh) = (tx0.round(), ty0.round(), tx1.round() - tx0.round(), ty1.round() - ty0.round());
                    if tx0 + dw <= x0 as f32 || tx0 >= x1 as f32 || ty0 + dh <= y0 as f32 || ty0 >= y1 as f32 || dw < 1.0 || dh < 1.0 || dw > 16384.0 || dh > 16384.0 {
                        continue;
                    }
                    let (tw, th) = (dw as u32, dh as u32);
                    let ptr = Arc::as_ptr(gradient) as usize;
                    let src = match &last_grad {
                        Some((p, lw, lh, s)) if *p == ptr && *lw == tw && *lh == th => match s {
                            TileSource::Gradient(g, w, h) => TileSource::Gradient(g.clone(), *w, *h),
                            _ => unreachable!(),
                        },
                        _ => {
                            let _ = scaled.gradient(gradient, tw, th, scale);
                            let s = TileSource::Gradient(ByAddress::new(gradient, scale), tw, th);
                            last_grad = Some((ptr, tw, th, match &s {
                                TileSource::Gradient(g, w, h) => TileSource::Gradient(g.clone(), *w, *h),
                                _ => unreachable!(),
                            }));
                            s
                        }
                    };
                    prepared_bg.push((tx0 as i32, ty0 as i32, src, *alpha));
                } else if let Some(t) = prepare_tile(item, images, scaled, to_device, scale) {
                    prepared_bg.push(t);
                }
            }
            if let Some(mask_img) = lookup_tile(&mask_src, images, scaled) {
                let (mw, mh) = (mask_img.width as usize, mask_img.height as usize);
                if m.alpha > 0 {
                    canvas.blend_rgba_alpha(&mask_img.rgba, mw, mh, mx, my, m.color, m.alpha);
                }
                for (tx, ty, ref bg_src, alpha) in prepared_bg {
                    if let Some(bg_img) = lookup_tile(bg_src, images, scaled) {
                        canvas.draw_rgba_masked_by_rgba(&bg_img.rgba, bg_img.width as usize, bg_img.height as usize, tx, ty, alpha, &mask_img.rgba, mw, mh, mx, my);
                    }
                }
            }
        }
        canvas.set_clip(Some(prev_clip));
        return;
    }
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let coverage = crate::mask_coverage::coverage(m, (x0, y0, w, h), to_device, |item, draw| {
        if let Some((tx, ty, image, _)) = tile_image(item, images, scaled, to_device, scale) {
            draw(crate::mask_coverage::Tile { x: tx, y: ty, rgba: &image.rgba, w: image.width as usize, h: image.height as usize });
        }
    });
    canvas.blend_coverage_u8(&coverage, w, h, x0, y0, m.color, m.alpha, None);
    // Background images on top of the colour, through the same mask.
    for item in items {
        let Some((tx, ty, image, alpha)) = tile_image(item, images, scaled, to_device, scale) else { continue };
        canvas.draw_rgba_masked(&image.rgba, image.width as usize, image.height as usize, tx, ty, alpha, &coverage, w, h, x0, y0);
    }
    canvas.set_clip(Some(prev_clip));
}

/// Scale corner radii proportionally per CSS Backgrounds 3 §5.5 so no two
/// adjacent radii exceed their box side (and `i32::MAX` radii like Tailwind's
/// `calc(infinity * 1px)` never overflow `i32` or allocate gigantic masks).
fn normalize_radii(dw: i32, dh: i32, radii: [i32; 4]) -> [i32; 4] {
    if dw <= 0 || dh <= 0 {
        return [0; 4];
    }
    let r = radii.map(|v| v.max(0) as f64);
    let (w, h) = (dw as f64, dh as f64);
    let mut f = 1.0f64;
    for (sum, side) in [(r[0] + r[1], w), (r[3] + r[2], w), (r[0] + r[3], h), (r[1] + r[2], h)] {
        if sum > side && sum > 0.0 {
            f = f.min(side / sum);
        }
    }
    let limit = dw.min(dh) as f64;
    let mut out = r.map(|v| (v * f).floor().clamp(0.0, limit) as i32);
    if out[0] + out[1] > dw {
        out[1] = (dw - out[0]).max(0);
    }
    if out[3] + out[2] > dw {
        out[2] = (dw - out[3]).max(0);
    }
    if out[0] + out[3] > dh {
        out[3] = (dh - out[0]).max(0);
    }
    if out[1] + out[2] > dh {
        out[2] = (dh - out[1]).max(0);
    }
    out
}

/// Render a CSS `border-image` (CSS Backgrounds and Borders 3 §6) into an RGBA
/// buffer for either the whole `(dw, dh)` border-image area or a sub-rectangle
/// `sub = Some([vx0, vy0, vx1, vy1])` in area-local device pixels.
pub(crate) fn render_border_image(
    bi: &slop_layout::BorderImageItem,
    images: &PageImages<'_>,
    scale: f32,
    dw: u32,
    dh: u32,
    sub: Option<[i32; 4]>,
) -> Option<Image> {
    use slop_style::{BgImage, BorderImageRepeat, BorderImageWidth};

    let [_, _, aw, ah] = bi.area();
    if aw <= 0.0 || ah <= 0.0 || dw == 0 || dh == 0 {
        return None;
    }
    let [vx0, vy0, vx1, vy1] = sub.unwrap_or([0, 0, dw as i32, dh as i32]);
    let out_w = (vx1 - vx0).max(0) as u32;
    let out_h = (vy1 - vy0).max(0) as u32;
    if out_w == 0 || out_h == 0 || out_w > 8192 || out_h > 8192 {
        return None;
    }

    // 1. Obtain source pixels and logical coordinate space `(sw, sh)`.
    let owned_img: Image;
    let resolved_src: &BgImage = match &bi.style.source {
        BgImage::Fallback(list) => list
            .iter()
            .find(|entry| match entry {
                BgImage::Url(u) => images.urls.is_some_and(|m| m.contains_key(u.as_str())),
                BgImage::Gradient(_) => true,
                _ => false,
            })
            .unwrap_or(&BgImage::None),
        other => other,
    };
    let (src_img, sw, sh): (&Image, f32, f32) = match resolved_src {
        BgImage::None | BgImage::Fallback(_) => return None,
        BgImage::Url(u) => {
            let pic = images.urls.and_then(|m| m.get(u.as_str()))?;
            if let Some(svg) = &pic.vector {
                let (iw, ih, ir) = svg.intrinsic_size();
                let (cw, ch) = match (iw, ih, ir) {
                    (Some(w), Some(h), _) => (w, h),
                    (Some(w), None, Some(r)) => (w, w / r),
                    (None, Some(h), Some(r)) => (h * r, h),
                    (Some(w), None, None) => (w, ah),
                    (None, Some(h), None) => (aw, h),
                    (None, None, Some(r)) => if aw / ah > r { (ah * r, ah) } else { (aw, aw / r) },
                    (None, None, None) => (aw, ah),
                };
                let rw = (cw * scale).round().clamp(1.0, 4096.0) as u32;
                let rh = (ch * scale).round().clamp(1.0, 4096.0) as u32;
                owned_img = svg.render_scaled(rw, rh, scale);
                (&owned_img, cw, ch)
            } else {
                (&pic.image, pic.image.width as f32, pic.image.height as f32)
            }
        }
        BgImage::Gradient(g) => {
            let rw = (aw * scale).round().clamp(1.0, 4096.0) as u32;
            let rh = (ah * scale).round().clamp(1.0, 4096.0) as u32;
            owned_img = crate::gradient::render(g, rw, rh, scale);
            (&owned_img, aw, ah)
        }
    };
    if src_img.width == 0 || src_img.height == 0 || sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    let src_sx = src_img.width as f32 / sw;
    let src_sy = src_img.height as f32 / sh;

    // 2. Resolve border-image-slice offsets (top, right, bottom, left) in source space.
    let st = bi.style.slice[0].resolve(sh).min(sh);
    let sr = bi.style.slice[1].resolve(sw).min(sw);
    let sb = bi.style.slice[2].resolve(sh).min(sh);
    let sl = bi.style.slice[3].resolve(sw).min(sw);

    // 3. Resolve border-image-width (top, right, bottom, left) in CSS px (§6.3).
    let slices = [st, sr, sb, sl];
    let mut w_side = [0.0f32; 4];
    for i in 0..4 {
        let area_dim = if i == 0 || i == 2 { ah } else { aw };
        w_side[i] = match &bi.style.width[i] {
            BorderImageWidth::Length(l) => l.resolve(area_dim).max(0.0),
            BorderImageWidth::Number(n) => (n * bi.border_widths[i]).max(0.0),
            BorderImageWidth::Auto => {
                if slices[i] > 0.0 { slices[i] } else { bi.border_widths[i] }
            }
        };
    }
    let mut f = 1.0f32;
    if w_side[3] + w_side[1] > aw && (w_side[3] + w_side[1]) > 0.0 {
        f = f.min(aw / (w_side[3] + w_side[1]));
    }
    if w_side[0] + w_side[2] > ah && (w_side[0] + w_side[2]) > 0.0 {
        f = f.min(ah / (w_side[0] + w_side[2]));
    }
    if f < 1.0 {
        for v in &mut w_side {
            *v *= f;
        }
    }
    let [wt, wr, wb, wl] = w_side;

    let mut out = vec![0u8; out_w as usize * out_h as usize * 4];
    let dst_sx = dw as f32 / aw;
    let dst_sy = dh as f32 / ah;

    // Crop source slice to an exact sub-image and resize with `slop_image::Image::resize`
    // (matches `background-image` downscaling/upscaling cleanly with zero slice bleeding).
    let crop_slice = |src_rect: [f32; 4]| -> Option<Image> {
        let sx0 = (src_rect[0] * src_sx).floor().clamp(0.0, src_img.width as f32) as u32;
        let sy0 = (src_rect[1] * src_sy).floor().clamp(0.0, src_img.height as f32) as u32;
        let sx1 = (src_rect[2] * src_sx).ceil().clamp(sx0 as f32, src_img.width as f32) as u32;
        let sy1 = (src_rect[3] * src_sy).ceil().clamp(sy0 as f32, src_img.height as f32) as u32;
        let cw = sx1.saturating_sub(sx0);
        let ch = sy1.saturating_sub(sy0);
        if cw == 0 || ch == 0 {
            return None;
        }
        let mut rgba = vec![0u8; cw as usize * ch as usize * 4];
        let src_stride = src_img.width as usize * 4;
        let dst_stride = cw as usize * 4;
        for row in 0..ch as usize {
            let s0 = (sy0 as usize + row) * src_stride + sx0 as usize * 4;
            let d0 = row * dst_stride;
            rgba[d0..d0 + dst_stride].copy_from_slice(&src_img.rgba[s0..s0 + dst_stride]);
        }
        Some(Image { width: cw, height: ch, rgba })
    };

    let mut blit_img = |tile: &Image, dst_x: f32, dst_y: f32, clip_rect: [f32; 4]| {
        let dx0 = (dst_x * dst_sx).round() as i32;
        let dy0 = (dst_y * dst_sy).round() as i32;
        let tw = tile.width as i32;
        let th = tile.height as i32;
        let cx0 = (clip_rect[0] * dst_sx).round() as i32;
        let cy0 = (clip_rect[1] * dst_sy).round() as i32;
        let cx1 = ((clip_rect[0] + clip_rect[2]) * dst_sx).round() as i32;
        let cy1 = ((clip_rect[1] + clip_rect[3]) * dst_sy).round() as i32;

        let px0 = dx0.max(cx0).max(vx0);
        let py0 = dy0.max(cy0).max(vy0);
        let px1 = (dx0 + tw).min(cx1).min(vx1);
        let py1 = (dy0 + th).min(cy1).min(vy1);
        if px0 >= px1 || py0 >= py1 {
            return;
        }
        for py in py0..py1 {
            let sy = (py - dy0) as usize;
            let s_row = sy * tile.width as usize;
            let d_row = (py - vy0) as usize * out_w as usize;
            for px in px0..px1 {
                let si = (s_row + (px - dx0) as usize) * 4;
                let sa = tile.rgba[si + 3];
                if sa == 0 {
                    continue;
                }
                let di = (d_row + (px - vx0) as usize) * 4;
                if sa == 255 || out[di + 3] == 0 {
                    out[di..di + 4].copy_from_slice(&tile.rgba[si..si + 4]);
                } else {
                    let saf = sa as f32 / 255.0;
                    let daf = out[di + 3] as f32 / 255.0;
                    let oa = saf + daf * (1.0 - saf);
                    if oa > 1e-6 {
                        for k in 0..3 {
                            let sp = tile.rgba[si + k] as f32 * saf;
                            let dp = out[di + k] as f32 * daf;
                            out[di + k] = ((sp + dp * (1.0 - saf)) / oa).round().clamp(0.0, 255.0) as u8;
                        }
                        out[di + 3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
    };

    let mut blit = |src_rect: [f32; 4], dst_rect: [f32; 4], clip_rect: [f32; 4]| {
        let Some(cropped) = crop_slice(src_rect) else { return };
        let dx0 = (dst_rect[0] * dst_sx).round() as i32;
        let dy0 = (dst_rect[1] * dst_sy).round() as i32;
        let tw = (((dst_rect[0] + dst_rect[2]) * dst_sx).round() as i32 - dx0).max(0) as u32;
        let th = (((dst_rect[1] + dst_rect[3]) * dst_sy).round() as i32 - dy0).max(0) as u32;
        if tw == 0 || th == 0 || tw > 8192 || th > 8192 {
            return;
        }
        let tile = if cropped.width == tw && cropped.height == th { cropped } else { cropped.resize(tw, th) };
        blit_img(&tile, dst_rect[0], dst_rect[1], clip_rect);
    };

    // 1D tiling per CSS Backgrounds 3 §6.5.
    let tiles_1d = |mode: BorderImageRepeat, start: f32, area_len: f32, tile_len: f32| -> Vec<(f32, f32)> {
        if area_len <= 0.0 || tile_len <= 1e-4 {
            return Vec::new();
        }
        match mode {
            BorderImageRepeat::Stretch => vec![(start, area_len)],
            BorderImageRepeat::Round => {
                let n = (area_len / tile_len).round().max(1.0);
                let w = area_len / n;
                let count = (n as usize).min(2000);
                (0..count).map(|i| (start + i as f32 * w, w)).collect()
            }
            BorderImageRepeat::Space => {
                let n = (area_len / tile_len).floor();
                if n < 1.0 {
                    return Vec::new();
                }
                let gap = (area_len - n * tile_len) / (n + 1.0);
                let count = (n as usize).min(2000);
                (0..count).map(|i| (start + gap * (i + 1) as f32 + i as f32 * tile_len, tile_len)).collect()
            }
            BorderImageRepeat::Repeat => {
                let center = start + (area_len - tile_len) * 0.5;
                let k_min = ((start - center) / tile_len).floor() as i32;
                let k_max = ((start + area_len - center) / tile_len).ceil() as i32;
                let mut res = Vec::new();
                for k in k_min..=k_max {
                    let pos = center + k as f32 * tile_len;
                    if pos + tile_len > start && pos < start + area_len {
                        res.push((pos, tile_len));
                        if res.len() >= 2000 {
                            break;
                        }
                    }
                }
                res
            }
        }
    };

    let mid_sx0 = sl;
    let mid_sx1 = sw - sr;
    let mid_sy0 = st;
    let mid_sy1 = sh - sb;
    let mid_sw = (mid_sx1 - mid_sx0).max(0.0);
    let mid_sh = (mid_sy1 - mid_sy0).max(0.0);

    let mid_dx = wl;
    let mid_dy = wt;
    let mid_dw = (aw - wl - wr).max(0.0);
    let mid_dh = (ah - wt - wb).max(0.0);

    let [rep_x, rep_y] = bi.style.repeat;

    // Middle (`fill`) first so borders sit on top if slices overlap.
    if bi.style.fill && mid_sw > 0.0 && mid_sh > 0.0 && mid_dw > 0.0 && mid_dh > 0.0 {
        let sx_mid = if st > 0.0 && wt > 0.0 {
            wt / st
        } else if sb > 0.0 && wb > 0.0 {
            wb / sb
        } else {
            1.0
        };
        let sy_mid = if sl > 0.0 && wl > 0.0 {
            wl / sl
        } else if sr > 0.0 && wr > 0.0 {
            wr / sr
        } else {
            1.0
        };
        let xs = tiles_1d(rep_x, mid_dx, mid_dw, mid_sw * sx_mid);
        let ys = tiles_1d(rep_y, mid_dy, mid_dh, mid_sh * sy_mid);
        let clip = [mid_dx, mid_dy, mid_dw, mid_dh];
        let src = [mid_sx0, mid_sy0, mid_sx1, mid_sy1];
        for &(ty, th) in &ys {
            for &(tx, tw) in &xs {
                blit(src, [tx, ty, tw, th], clip);
            }
        }
    }

    // Top edge
    if mid_sw > 0.0 && st > 0.0 && wt > 0.0 && mid_dw > 0.0 {
        let clip = [mid_dx, 0.0, mid_dw, wt];
        let src = [mid_sx0, 0.0, mid_sx1, st];
        for (tx, tw) in tiles_1d(rep_x, mid_dx, mid_dw, mid_sw * (wt / st)) {
            blit(src, [tx, 0.0, tw, wt], clip);
        }
    }
    // Bottom edge
    if mid_sw > 0.0 && sb > 0.0 && wb > 0.0 && mid_dw > 0.0 {
        let clip = [mid_dx, ah - wb, mid_dw, wb];
        let src = [mid_sx0, sh - sb, mid_sx1, sh];
        for (tx, tw) in tiles_1d(rep_x, mid_dx, mid_dw, mid_sw * (wb / sb)) {
            blit(src, [tx, ah - wb, tw, wb], clip);
        }
    }
    // Left edge
    if mid_sh > 0.0 && sl > 0.0 && wl > 0.0 && mid_dh > 0.0 {
        let clip = [0.0, mid_dy, wl, mid_dh];
        let src = [0.0, mid_sy0, sl, mid_sy1];
        for (ty, th) in tiles_1d(rep_y, mid_dy, mid_dh, mid_sh * (wl / sl)) {
            blit(src, [0.0, ty, wl, th], clip);
        }
    }
    // Right edge
    if mid_sh > 0.0 && sr > 0.0 && wr > 0.0 && mid_dh > 0.0 {
        let clip = [aw - wr, mid_dy, wr, mid_dh];
        let src = [sw - sr, mid_sy0, sw, mid_sy1];
        for (ty, th) in tiles_1d(rep_y, mid_dy, mid_dh, mid_sh * (wr / sr)) {
            blit(src, [aw - wr, ty, wr, th], clip);
        }
    }

    // 4 Corners
    if sl > 0.0 && st > 0.0 && wl > 0.0 && wt > 0.0 {
        blit([0.0, 0.0, sl, st], [0.0, 0.0, wl, wt], [0.0, 0.0, wl, wt]);
    }
    if sr > 0.0 && st > 0.0 && wr > 0.0 && wt > 0.0 {
        blit([sw - sr, 0.0, sw, st], [aw - wr, 0.0, wr, wt], [aw - wr, 0.0, wr, wt]);
    }
    if sr > 0.0 && sb > 0.0 && wr > 0.0 && wb > 0.0 {
        blit([sw - sr, sh - sb, sw, sh], [aw - wr, ah - wb, wr, wb], [aw - wr, ah - wb, wr, wb]);
    }
    if sl > 0.0 && sb > 0.0 && wl > 0.0 && wb > 0.0 {
        blit([0.0, sh - sb, sl, sh], [0.0, ah - wb, wl, wb], [0.0, ah - wb, wl, wb]);
    }

    Some(Image { width: out_w, height: out_h, rgba: out })
}

/// Paint a rounded rectangle: for large boxes whose corners do not overlap,
/// fill the solid interior with `blend_rect` and mask only the four `r x r`
/// corners so we never allocate or scan a full-box mask.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_round_rect(canvas: &mut Canvas, scaled: &mut ScaledImages, x0: i32, y0: i32, dw: i32, dh: i32, radii: [i32; 4], color: Color, alpha: u8) {
    if alpha == 0 || dw <= 0 || dh <= 0 {
        return;
    }
    let radii = normalize_radii(dw, dh, radii);
    let [tl, tr, br, bl] = radii;
    if tl == 0 && tr == 0 && br == 0 && bl == 0 {
        canvas.blend_rect(x0, y0, dw, dh, color, alpha);
        return;
    }
    if (dw as i64) * (dh as i64) > 4096
        && (tl as i64) + (tr as i64) <= dw as i64
        && (bl as i64) + (br as i64) <= dw as i64
        && (tl as i64) + (bl as i64) <= dh as i64
        && (tr as i64) + (br as i64) <= dh as i64
    {
        let top_h = tl.max(tr);
        let bot_h = bl.max(br);
        // Middle solid band (disjoint from top and bottom strips).
        if dh > top_h + bot_h {
            canvas.blend_rect(x0, y0 + top_h, dw, dh - top_h - bot_h, color, alpha);
        }
        // Top strip: TL corner, fill below it if shorter, middle span, TR corner, fill below it.
        if top_h > 0 {
            if tl > 0 {
                let m = scaled.mask(MaskKey::Corner(tl, 0));
                canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0, y0, color, alpha, None);
                if tl < top_h {
                    canvas.blend_rect(x0, y0 + tl, tl, top_h - tl, color, alpha);
                }
            }
            if dw > tl + tr {
                canvas.blend_rect(x0 + tl, y0, dw - tl - tr, top_h, color, alpha);
            }
            if tr > 0 {
                let m = scaled.mask(MaskKey::Corner(tr, 1));
                canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + dw - tr, y0, color, alpha, None);
                if tr < top_h {
                    canvas.blend_rect(x0 + dw - tr, y0 + tr, tr, top_h - tr, color, alpha);
                }
            }
        }
        // Bottom strip: BL corner, fill above it if shorter, middle span, BR corner, fill above it.
        if bot_h > 0 {
            let by = y0 + dh - bot_h;
            if bl > 0 {
                if bl < bot_h {
                    canvas.blend_rect(x0, by, bl, bot_h - bl, color, alpha);
                }
                let m = scaled.mask(MaskKey::Corner(bl, 3));
                canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0, y0 + dh - bl, color, alpha, None);
            }
            if dw > bl + br {
                canvas.blend_rect(x0 + bl, by, dw - bl - br, bot_h, color, alpha);
            }
            if br > 0 {
                if br < bot_h {
                    canvas.blend_rect(x0 + dw - br, by, br, bot_h - br, color, alpha);
                }
                let m = scaled.mask(MaskKey::Corner(br, 2));
                canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + dw - br, y0 + dh - br, color, alpha, None);
            }
        }
        return;
    }
    let m = scaled.mask(MaskKey::Round(dw, dh, radii));
    canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + m.dx, y0 + m.dy, color, alpha, m.skip);
}

/// Paint a rounded border: for large boxes whose four corner patches do not
/// overlap, draw the four straight edges with `blend_rect` and mask only the
/// four small corner patches (never scanning the empty interior).
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_round_border(canvas: &mut Canvas, scaled: &mut ScaledImages, x0: i32, y0: i32, dw: i32, dh: i32, radii: [i32; 4], widths: [i32; 4], color: Color, alpha: u8) {
    if alpha == 0 || dw <= 0 || dh <= 0 {
        return;
    }
    let radii = normalize_radii(dw, dh, radii);
    let widths = widths.map(|w| w.clamp(0, dw.max(dh)));
    let [tl, tr, br, bl] = radii;
    let [t, r, b, l] = widths;
    let (tl_w, tl_h) = (tl.max(l), tl.max(t));
    let (tr_w, tr_h) = (tr.max(r), tr.max(t));
    let (br_w, br_h) = (br.max(r), br.max(b));
    let (bl_w, bl_h) = (bl.max(l), bl.max(b));
    if (dw as i64) * (dh as i64) > 4096
        && (tl_w as i64) + (tr_w as i64) <= dw as i64
        && (bl_w as i64) + (br_w as i64) <= dw as i64
        && (tl_h as i64) + (bl_h as i64) <= dh as i64
        && (tr_h as i64) + (br_h as i64) <= dh as i64
    {
        // Four straight border edges, disjoint from the four corner patches.
        if t > 0 && dw > tl_w + tr_w {
            canvas.blend_rect(x0 + tl_w, y0, dw - tl_w - tr_w, t, color, alpha);
        }
        if b > 0 && dw > bl_w + br_w {
            canvas.blend_rect(x0 + bl_w, y0 + dh - b, dw - bl_w - br_w, b, color, alpha);
        }
        if l > 0 && dh > tl_h + bl_h {
            canvas.blend_rect(x0, y0 + tl_h, l, dh - tl_h - bl_h, color, alpha);
        }
        if r > 0 && dh > tr_h + br_h {
            canvas.blend_rect(x0 + dw - r, y0 + tr_h, r, dh - tr_h - br_h, color, alpha);
        }
        // Four small corner patches.
        if tl_w > 0 && tl_h > 0 && (l > 0 || t > 0) {
            let m = scaled.mask(MaskKey::RingCorner(tl, l, t, 0));
            canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0, y0, color, alpha, None);
        }
        if tr_w > 0 && tr_h > 0 && (r > 0 || t > 0) {
            let m = scaled.mask(MaskKey::RingCorner(tr, r, t, 1));
            canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + dw - tr_w, y0, color, alpha, None);
        }
        if br_w > 0 && br_h > 0 && (r > 0 || b > 0) {
            let m = scaled.mask(MaskKey::RingCorner(br, r, b, 2));
            canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + dw - br_w, y0 + dh - br_h, color, alpha, None);
        }
        if bl_w > 0 && bl_h > 0 && (l > 0 || b > 0) {
            let m = scaled.mask(MaskKey::RingCorner(bl, l, b, 3));
            canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0, y0 + dh - bl_h, color, alpha, None);
        }
        return;
    }
    let m = scaled.mask(MaskKey::Ring(dw, dh, radii, widths));
    canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + m.dx, y0 + m.dy, color, alpha, m.skip);
}

/// Paint a rounded border whose visible sides have different colours/alphas
/// (e.g. a coloured accent `border-left` on a rounded card). Each corner is
/// split along the CSS Backgrounds 3 miter diagonal from outer to inner corner.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_round_border_colors(
    canvas: &mut Canvas,
    scaled: &mut ScaledImages,
    x0: i32,
    y0: i32,
    dw: i32,
    dh: i32,
    radii: [i32; 4],
    widths: [i32; 4],
    colors: [(Color, u8); 4],
) {
    if dw <= 0 || dh <= 0 {
        return;
    }
    let radii = normalize_radii(dw, dh, radii);
    let widths = widths.map(|w| w.clamp(0, dw.max(dh)));
    let [tl, tr, br, bl] = radii;
    let [t, r, b, l] = widths;
    let (tl_w, tl_h) = (tl.max(l), tl.max(t));
    let (tr_w, tr_h) = (tr.max(r), tr.max(t));
    let (br_w, br_h) = (br.max(r), br.max(b));
    let (bl_w, bl_h) = (bl.max(l), bl.max(b));
    if (dw as i64) * (dh as i64) > 4096
        && (tl_w as i64) + (tr_w as i64) <= dw as i64
        && (bl_w as i64) + (br_w as i64) <= dw as i64
        && (tl_h as i64) + (bl_h as i64) <= dh as i64
        && (tr_h as i64) + (br_h as i64) <= dh as i64
    {
        if t > 0 && colors[0].1 > 0 && dw > tl_w + tr_w {
            canvas.blend_rect(x0 + tl_w, y0, dw - tl_w - tr_w, t, colors[0].0, colors[0].1);
        }
        if b > 0 && colors[2].1 > 0 && dw > bl_w + br_w {
            canvas.blend_rect(x0 + bl_w, y0 + dh - b, dw - bl_w - br_w, b, colors[2].0, colors[2].1);
        }
        if l > 0 && colors[3].1 > 0 && dh > tl_h + bl_h {
            canvas.blend_rect(x0, y0 + tl_h, l, dh - tl_h - bl_h, colors[3].0, colors[3].1);
        }
        if r > 0 && colors[1].1 > 0 && dh > tr_h + br_h {
            canvas.blend_rect(x0 + dw - r, y0 + tr_h, r, dh - tr_h - br_h, colors[1].0, colors[1].1);
        }
        let corners = [
            (0u8, tl, l, t, tl_w, tl_h, x0, y0, colors[3], colors[0]),
            (1u8, tr, r, t, tr_w, tr_h, x0 + dw - tr_w, y0, colors[1], colors[0]),
            (2u8, br, r, b, br_w, br_h, x0 + dw - br_w, y0 + dh - br_h, colors[1], colors[2]),
            (3u8, bl, l, b, bl_w, bl_h, x0, y0 + dh - bl_h, colors[3], colors[2]),
        ];
        for (q, rad, bx, by, cw, ch, cx, cy, col_x, col_y) in corners {
            if cw <= 0 || ch <= 0 || (bx == 0 && by == 0) {
                continue;
            }
            let m = scaled.mask(MaskKey::RingCorner(rad, bx, by, q));
            if bx == 0 || (by > 0 && col_x == col_y) {
                if col_y.1 > 0 {
                    canvas.blend_coverage_u8(&m.coverage, m.w, m.h, cx, cy, col_y.0, col_y.1, None);
                }
            } else if by == 0 {
                if col_x.1 > 0 {
                    canvas.blend_coverage_u8(&m.coverage, m.w, m.h, cx, cy, col_x.0, col_x.1, None);
                }
            } else {
                // Split corner pixels along the diagonal from outer corner through (bx, by).
                let flip_x = matches!(q, 1 | 2);
                let flip_y = matches!(q, 2 | 3);
                let mut cov_x = vec![0u8; m.w * m.h];
                let mut cov_y = vec![0u8; m.w * m.h];
                let (bxf, byf) = (bx as f32, by as f32);
                for py in 0..m.h {
                    let ly = if flip_y { (m.h - 1 - py) as f32 + 0.5 } else { py as f32 + 0.5 };
                    for px in 0..m.w {
                        let c = m.coverage[py * m.w + px];
                        if c == 0 {
                            continue;
                        }
                        let lx = if flip_x { (m.w - 1 - px) as f32 + 0.5 } else { px as f32 + 0.5 };
                        if ly * bxf <= lx * byf {
                            cov_y[py * m.w + px] = c;
                        } else {
                            cov_x[py * m.w + px] = c;
                        }
                    }
                }
                if col_y.1 > 0 {
                    canvas.blend_coverage_u8(&cov_y, m.w, m.h, cx, cy, col_y.0, col_y.1, None);
                }
                if col_x.1 > 0 {
                    canvas.blend_coverage_u8(&cov_x, m.w, m.h, cx, cy, col_x.0, col_x.1, None);
                }
            }
        }
        return;
    }
    // Small box or overlapping corners: split the full ring mask by side miter.
    let m = scaled.mask(MaskKey::Ring(dw, dh, radii, widths));
    let mut per_side: [Vec<u8>; 4] = std::array::from_fn(|i| {
        if widths[i] > 0 && colors[i].1 > 0 { vec![0u8; m.w * m.h] } else { Vec::new() }
    });
    let (wf, hf) = (dw as f32, dh as f32);
    let [tf, rf, bf, lf] = widths.map(|v| v as f32);
    for py in 0..m.h {
        let y = py as f32 + 0.5;
        for px in 0..m.w {
            let c = m.coverage[py * m.w + px];
            if c == 0 {
                continue;
            }
            let x = px as f32 + 0.5;
            let mut best_side = 0usize;
            let mut best_d = f32::INFINITY;
            let dists = [
                if tf > 0.0 { y / tf } else { f32::INFINITY },
                if rf > 0.0 { (wf - x) / rf } else { f32::INFINITY },
                if bf > 0.0 { (hf - y) / bf } else { f32::INFINITY },
                if lf > 0.0 { x / lf } else { f32::INFINITY },
            ];
            for (s, &d) in dists.iter().enumerate() {
                if d < best_d {
                    best_d = d;
                    best_side = s;
                }
            }
            if !per_side[best_side].is_empty() {
                per_side[best_side][py * m.w + px] = c;
            }
        }
    }
    for (s, cov) in per_side.iter().enumerate() {
        if !cov.is_empty() {
            canvas.blend_coverage_u8(cov, m.w, m.h, x0 + m.dx, y0 + m.dy, colors[s].0, colors[s].1, m.skip);
        }
    }
}

/// Rasterize an outer `box-shadow` for a superellipse-shaped box.
/// Returns `(offset_x, offset_y, width, height, coverage_u8)` relative to the box's top-left.
#[allow(clippy::too_many_arguments)]
pub(crate) fn superellipse_outer_shadow_coverage(
    dw: usize,
    dh: usize,
    radii: [f32; 4],
    corner_shape: [f32; 4],
    dx: f32,
    dy: f32,
    blur_px: f32,
    spread: f32,
) -> (i32, i32, usize, usize, Vec<u8>) {
    let sw_f = (dw as f32 + 2.0 * spread).max(0.0);
    let sh_f = (dh as f32 + 2.0 * spread).max(0.0);
    if sw_f <= 0.0 || sh_f <= 0.0 {
        return (0, 0, 0, 0, Vec::new());
    }
    let sigma = (blur_px * 0.5).max(0.0);
    let pad = (sigma * 3.0).ceil() as i32;
    let sw = sw_f.round() as usize;
    let sh = sh_f.round() as usize;
    let mw = sw + 2 * pad as usize;
    let mh = sh + 2 * pad as usize;
    if mw == 0 || mh == 0 || mw > 8192 || mh > 8192 {
        return (0, 0, 0, 0, Vec::new());
    }
    let sr = radii.map(|r| if r > 0.0 { (r + spread).max(0.0) } else { 0.0 });
    let shape_cov = crate::mask_coverage::superellipse_rect_coverage(sw, sh, sr, corner_shape);
    let mut data = vec![0.0f32; mw * mh];
    for y in 0..sh {
        let dst_row = (y + pad as usize) * mw + pad as usize;
        let src_row = y * sw;
        for x in 0..sw {
            data[dst_row + x] = shape_cov[src_row + x] as f32 / 255.0;
        }
    }
    if sigma >= 0.3 {
        blur(&mut data, mw, mh, sigma);
    }
    let ox = (dx - spread).round() as i32 - pad;
    let oy = (dy - spread).round() as i32 - pad;
    // Cut out the box's own border-box interior (CSS Backgrounds 3 §7.1).
    let box_cov = crate::mask_coverage::superellipse_rect_coverage(dw, dh, radii, corner_shape);
    for by in 0..dh {
        let my = by as i32 - oy;
        if my < 0 || my >= mh as i32 {
            continue;
        }
        let mrow = my as usize * mw;
        let brow = by * dw;
        for bx in 0..dw {
            let mx = bx as i32 - ox;
            if mx < 0 || mx >= mw as i32 {
                continue;
            }
            let cut = box_cov[brow + bx] as f32 / 255.0;
            data[mrow + mx as usize] *= 1.0 - cut;
        }
    }
    let out = data.into_iter().map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8).collect();
    (ox, oy, mw, mh, out)
}

/// Rasterize an inset `box-shadow` for a superellipse-shaped padding box (`dw × dh`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn superellipse_inset_shadow_coverage(
    dw: usize,
    dh: usize,
    radii: [f32; 4],
    corner_shape: [f32; 4],
    dx: f32,
    dy: f32,
    blur_px: f32,
    spread: f32,
) -> Vec<u8> {
    if dw == 0 || dh == 0 {
        return Vec::new();
    }
    let sigma = (blur_px * 0.5).max(0.0);
    let pad = (sigma * 3.0).ceil() as i32;
    let mw = dw + 2 * pad as usize;
    let mh = dh + 2 * pad as usize;
    let mut data = vec![1.0f32; mw * mh];
    let hw_f = (dw as f32 - 2.0 * spread).max(0.0);
    let hh_f = (dh as f32 - 2.0 * spread).max(0.0);
    if hw_f > 0.0 && hh_f > 0.0 {
        let hw = hw_f.round() as usize;
        let hh = hh_f.round() as usize;
        let hr = radii.map(|r| (r - spread).max(0.0));
        let hole = crate::mask_coverage::superellipse_rect_coverage(hw, hh, hr, corner_shape);
        let hx0 = (dx + spread).round() as i32 + pad;
        let hy0 = (dy + spread).round() as i32 + pad;
        for hy in 0..hh {
            let my = hy0 + hy as i32;
            if my < 0 || my >= mh as i32 {
                continue;
            }
            let mrow = my as usize * mw;
            let hrow = hy * hw;
            for hx in 0..hw {
                let mx = hx0 + hx as i32;
                if mx < 0 || mx >= mw as i32 {
                    continue;
                }
                data[mrow + mx as usize] = 1.0 - (hole[hrow + hx] as f32 / 255.0);
            }
        }
    }
    if sigma >= 0.3 {
        blur(&mut data, mw, mh, sigma);
    }
    let clip = crate::mask_coverage::superellipse_rect_coverage(dw, dh, radii, corner_shape);
    let mut out = vec![0u8; dw * dh];
    for y in 0..dh {
        let mrow = (y + pad as usize) * mw + pad as usize;
        let crow = y * dw;
        for x in 0..dw {
            let v = data[mrow + x] * (clip[crow + x] as f32 / 255.0);
            out[crow + x] = (v * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Paint a cached soft outer drop shadow for a rounded box (used by chrome popups and cards).
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_shadow(canvas: &mut Canvas, scaled: &mut ScaledImages, x0: i32, y0: i32, dw: i32, dh: i32, radii: [i32; 4], dx: i32, dy: i32, blur_px: i32, spread: i32, color: Color, alpha: u8) {
    if dw <= 0 || dh <= 0 || alpha == 0 {
        return;
    }
    let radii = normalize_radii(dw, dh, radii);
    let m = scaled.mask(MaskKey::Shadow(dw, dh, radii, dx, dy, blur_px, spread));
    canvas.blend_coverage_u8(&m.coverage, m.w, m.h, x0 + m.dx, y0 + m.dy, color, alpha, m.skip);
}

/// Rasterize an inset `box-shadow` into a straight RGBA buffer of size `dw × dh`
/// for GPU texture upload.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rasterize_inset_shadow_rgba(dw: i32, dh: i32, radii: [i32; 4], dx: i32, dy: i32, blur_px: i32, spread: i32, color: u32) -> Option<Vec<u8>> {
    if dw <= 0 || dh <= 0 || dw > 4096 || dh > 4096 {
        return None;
    }
    let m = MaskKey::InsetShadow(dw, dh, radii, dx, dy, blur_px, spread).build();
    if m.w == 0 || m.h == 0 || m.coverage.len() != m.w * m.h {
        return None;
    }
    let (r, g, b) = (((color >> 16) & 0xff) as u8, ((color >> 8) & 0xff) as u8, (color & 0xff) as u8);
    let mut rgba = Vec::with_capacity(m.coverage.len() * 4);
    for a in m.coverage {
        rgba.extend_from_slice(&[r, g, b, a]);
    }
    Some(rgba)
}

/// Blur the canvas pixels under `(x0..x1, y0..y1)` with a Gaussian of
/// deviation `sigma`. Large blurs (`sigma >= 4`) downsample by 2x or 4x first
/// (Gaussian blur is band-limited), blur the small buffer, and bilinearly
/// upsample back into the target rectangle.
/// The pixels of a `backdrop-filter` box's rounded corners that lie (partly)
/// outside the corner arcs, kept to be put back after the backdrop is
/// filtered: (index, original pixel, coverage of the box).
struct BackdropCorners(Vec<(usize, u32, f32)>);

impl BackdropCorners {
    /// `rect` is the box in device pixels (x0, y0, x1, y1), `radii` its
    /// device corner radii (top-left, top-right, bottom-right, bottom-left),
    /// `area` what is filtered.
    fn save(canvas: &Canvas, rect: [f32; 4], radii: [f32; 4], area: (i32, i32, i32, i32)) -> Option<Self> {
        if radii.iter().all(|&r| r <= 0.0) {
            return None;
        }
        let [rx0, ry0, rx1, ry1] = rect;
        let limit = ((rx1 - rx0) * 0.5).min((ry1 - ry0) * 0.5).max(0.0);
        let mut out = Vec::new();
        for (k, &r) in radii.iter().enumerate() {
            let r = r.min(limit);
            if r <= 0.0 {
                continue;
            }
            // The corner circle's centre, and the square the arc is in.
            let (cx, cy) = match k {
                0 => (rx0 + r, ry0 + r),
                1 => (rx1 - r, ry0 + r),
                2 => (rx1 - r, ry1 - r),
                _ => (rx0 + r, ry1 - r),
            };
            let (sx0, sx1) = if k == 0 || k == 3 { (rx0, cx) } else { (cx, rx1) };
            let (sy0, sy1) = if k < 2 { (ry0, cy) } else { (cy, ry1) };
            let (px0, px1) = ((sx0.floor() as i32).max(area.0), (sx1.ceil() as i32).min(area.2));
            let (py0, py1) = ((sy0.floor() as i32).max(area.1), (sy1.ceil() as i32).min(area.3));
            for py in py0..py1 {
                for px in px0..px1 {
                    let (fx, fy) = (px as f32 + 0.5, py as f32 + 0.5);
                    let outside_x = if k == 0 || k == 3 { fx < cx } else { fx > cx };
                    let outside_y = if k < 2 { fy < cy } else { fy > cy };
                    if !(outside_x && outside_y) {
                        continue;
                    }
                    let c = (0.5 - ((fx - cx).hypot(fy - cy) - r)).clamp(0.0, 1.0);
                    if c < 1.0 {
                        let i = py as usize * canvas.width + px as usize;
                        out.push((i, canvas.pixels[i], c));
                    }
                }
            }
        }
        Some(BackdropCorners(out))
    }

    fn restore(self, canvas: &mut Canvas) {
        for (i, old, c) in self.0 {
            let new = canvas.pixels[i];
            let mix = |s: u32| (((new >> s) & 0xff) as f32 * c + ((old >> s) & 0xff) as f32 * (1.0 - c)).round() as u32;
            canvas.pixels[i] = (old & 0xff00_0000) | (mix(16) << 16) | (mix(8) << 8) | mix(0);
        }
    }
}

/// The pixels of `area` (x0, y0, x1, y1) on the canvas with `margin`
/// mirrored pixels on every side: the edge mode of `backdrop-filter`
/// (Filter Effects 2, 3: nothing from outside the backdrop comes in).
/// Returns the buffer and its width and height; its origin is
/// (x0 - margin, y0 - margin).
fn mirrored_area(canvas: &Canvas, (x0, y0, x1, y1): (i32, i32, i32, i32), margin: i32) -> (Vec<u32>, usize, usize) {
    let (n, m) = ((x1 - x0).max(0), (y1 - y0).max(0));
    if n == 0 || m == 0 {
        return (Vec::new(), 0, 0);
    }
    let reflect = |i: i32, n: i32| -> i32 {
        let period = 2 * n;
        let k = i.rem_euclid(period);
        if k < n { k } else { period - 1 - k }
    };
    let (mw, mh) = ((n + 2 * margin) as usize, (m + 2 * margin) as usize);
    let cols: Vec<usize> = (0..mw as i32).map(|c| (x0 + reflect(c - margin, n)) as usize).collect();
    let mut out = vec![0u32; mw * mh];
    for row in 0..mh {
        let sy = (y0 + reflect(row as i32 - margin, m)) as usize * canvas.width;
        let dst = &mut out[row * mw..(row + 1) * mw];
        for (d, &c) in dst.iter_mut().zip(&cols) {
            *d = canvas.pixels[sy + c];
        }
    }
    (out, mw, mh)
}

/// Returns `true` iff every op in `ops` is either `Blur` or an alpha-preserving
/// color-matrix filter op (`saturate`, `brightness`, `contrast`, `grayscale`,
/// `sepia`, `hue-rotate`, `invert`), eligible for the in-place u32 backdrop path.
fn can_fast_u32_backdrop(ops: &[slop_style::FilterOp]) -> bool {
    ops.iter().all(|op| {
        matches!(op, slop_style::FilterOp::Blur(_))
            || op.color_matrix().is_some_and(|(_, op_alpha)| (op_alpha - 1.0).abs() < 1e-6)
    })
}

/// Apply a CSS 3×4 color matrix in-place on opaque `0x00RRGGBB` canvas pixels
/// in `(x0..x1, y0..y1)` without allocating an intermediate `f32` buffer.
fn apply_color_matrix_u32(canvas: &mut Canvas, x0: i32, y0: i32, x1: i32, y1: i32, mat: &[f32; 12]) {
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let w_px = canvas.width;
    if mat.iter().all(|v| v.is_finite() && v.abs() <= 64.0) {
        let m0 = (mat[0] * 4096.0).round() as i32;
        let m1 = (mat[1] * 4096.0).round() as i32;
        let m2 = (mat[2] * 4096.0).round() as i32;
        let b0 = (mat[3] * (255.0 * 4096.0)).round() as i32 + 2048;
        let m4 = (mat[4] * 4096.0).round() as i32;
        let m5 = (mat[5] * 4096.0).round() as i32;
        let m6 = (mat[6] * 4096.0).round() as i32;
        let b1 = (mat[7] * (255.0 * 4096.0)).round() as i32 + 2048;
        let m8 = (mat[8] * 4096.0).round() as i32;
        let m9 = (mat[9] * 4096.0).round() as i32;
        let m10 = (mat[10] * 4096.0).round() as i32;
        let b2 = (mat[11] * (255.0 * 4096.0)).round() as i32 + 2048;
        for py in y0..y1 {
            let row = &mut canvas.pixels[py as usize * w_px + x0 as usize..py as usize * w_px + x1 as usize];
            for px in row.iter_mut() {
                let p = *px;
                let r = ((p >> 16) & 0xff) as i32;
                let g = ((p >> 8) & 0xff) as i32;
                let b = (p & 0xff) as i32;
                let nr = ((m0 * r + m1 * g + m2 * b + b0) >> 12).clamp(0, 255) as u32;
                let ng = ((m4 * r + m5 * g + m6 * b + b1) >> 12).clamp(0, 255) as u32;
                let nb = ((m8 * r + m9 * g + m10 * b + b2) >> 12).clamp(0, 255) as u32;
                *px = (nr << 16) | (ng << 8) | nb;
            }
        }
    } else {
        for py in y0..y1 {
            let row = &mut canvas.pixels[py as usize * w_px + x0 as usize..py as usize * w_px + x1 as usize];
            for px in row.iter_mut() {
                let p = *px;
                let r = ((p >> 16) & 0xff) as f32 / 255.0;
                let g = ((p >> 8) & 0xff) as f32 / 255.0;
                let b = (p & 0xff) as f32 / 255.0;
                let nr = ((mat[0] * r + mat[1] * g + mat[2] * b + mat[3]).clamp(0.0, 1.0) * 255.0).round() as u32;
                let ng = ((mat[4] * r + mat[5] * g + mat[6] * b + mat[7]).clamp(0.0, 1.0) * 255.0).round() as u32;
                let nb = ((mat[8] * r + mat[9] * g + mat[10] * b + mat[11]).clamp(0.0, 1.0) * 255.0).round() as u32;
                *px = (nr << 16) | (ng << 8) | nb;
            }
        }
    }
}

/// Blur the coverage (the top byte, 255 - alpha) of the backdrop `area`,
/// writing (x0, y0)..(x1, y1) inside it, as `blur_backdrop` blurs the colour.
fn blur_backdrop_alpha(canvas: &mut Canvas, area: (i32, i32, i32, i32), x0: i32, y0: i32, x1: i32, y1: i32, sigma: f32) {
    let margin = (sigma * 3.0).ceil() as i32;
    let (src, mw, mh) = mirrored_area(canvas, area, margin);
    if mw == 0 || x0 >= x1 || y0 >= y1 {
        return;
    }
    let mut part: Vec<u32> = src.iter().map(|&p| (255 - (p >> 24)) << 16).collect();
    blur_pixels(&mut part, mw, mh, sigma);
    let (ox, oy) = (area.0 - margin, area.1 - margin);
    for py in y0..y1 {
        for px in x0..x1 {
            let a = (part[(py - oy) as usize * mw + (px - ox) as usize] >> 16) & 0xff;
            let i = py as usize * canvas.width + px as usize;
            canvas.pixels[i] = (canvas.pixels[i] & 0x00ff_ffff) | ((255 - a) << 24);
        }
    }
}

#[derive(Clone, Copy)]
struct FixedColorMatrix {
    m0: i32,
    m1: i32,
    m2: i32,
    b0: i32,
    m4: i32,
    m5: i32,
    m6: i32,
    b1: i32,
    m8: i32,
    m9: i32,
    m10: i32,
    b2: i32,
}

impl FixedColorMatrix {
    fn from_mat(mat: &[f32; 12]) -> Option<Self> {
        if !mat.iter().all(|v| v.is_finite() && v.abs() <= 64.0) {
            return None;
        }
        Some(Self {
            m0: (mat[0] * 4096.0).round() as i32,
            m1: (mat[1] * 4096.0).round() as i32,
            m2: (mat[2] * 4096.0).round() as i32,
            b0: (mat[3] * (255.0 * 4096.0)).round() as i32 + 2048,
            m4: (mat[4] * 4096.0).round() as i32,
            m5: (mat[5] * 4096.0).round() as i32,
            m6: (mat[6] * 4096.0).round() as i32,
            b1: (mat[7] * (255.0 * 4096.0)).round() as i32 + 2048,
            m8: (mat[8] * 4096.0).round() as i32,
            m9: (mat[9] * 4096.0).round() as i32,
            m10: (mat[10] * 4096.0).round() as i32,
            b2: (mat[11] * (255.0 * 4096.0)).round() as i32 + 2048,
        })
    }

    #[inline(always)]
    fn apply_rgb(&self, r: u32, g: u32, b: u32) -> u32 {
        let (r, g, b) = (r as i32, g as i32, b as i32);
        let nr = ((self.m0 * r + self.m1 * g + self.m2 * b + self.b0) >> 12).clamp(0, 255) as u32;
        let ng = ((self.m4 * r + self.m5 * g + self.m6 * b + self.b1) >> 12).clamp(0, 255) as u32;
        let nb = ((self.m8 * r + self.m9 * g + self.m10 * b + self.b2) >> 12).clamp(0, 255) as u32;
        (nr << 16) | (ng << 8) | nb
    }
}

#[cfg(test)]
fn blur_backdrop(canvas: &mut Canvas, area: (i32, i32, i32, i32), x0: i32, y0: i32, x1: i32, y1: i32, sigma: f32) {
    let mut scratch = BackdropScratch::default();
    blur_backdrop_with_scratch(canvas, area, x0, y0, x1, y1, sigma, None, &mut scratch);
}

/// Blur the backdrop `area` (x0, y0, x1, y1 on the canvas, its edges
/// mirrored) with a Gaussian of deviation `sigma`, and write the part
/// (x0, y0)..(x1, y1) of it back. Directly downsamples from `canvas.pixels`
/// into reusable scratch buffers with zero per-frame heap allocations, and
/// optionally fuses a trailing `FixedColorMatrix` directly into writeback.
#[allow(clippy::too_many_arguments)]
fn blur_backdrop_with_scratch(
    canvas: &mut Canvas,
    area: (i32, i32, i32, i32),
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    sigma: f32,
    fused_mat: Option<FixedColorMatrix>,
    scratch: &mut BackdropScratch,
) {
    if sigma <= 0.0 || x0 >= x1 || y0 >= y1 {
        return;
    }
    let (ax0, ay0, ax1, ay1) = area;
    let (aw, ah) = ((ax1 - ax0).max(0), (ay1 - ay0).max(0));
    if aw == 0 || ah == 0 {
        return;
    }
    let margin = (sigma * 3.0).ceil() as i32;
    let (full_mw, full_mh) = ((aw + 2 * margin) as usize, (ah + 2 * margin) as usize);
    let step: usize = if sigma >= 10.0 && full_mw >= 16 && full_mh >= 16 {
        4
    } else if sigma >= 4.0 && full_mw >= 8 && full_mh >= 8 {
        2
    } else {
        1
    };
    let step_i = step as i32;
    let full_mx0 = ax0 - margin;
    let full_my0 = ay0 - margin;
    let full_mx1 = ax1 + margin;
    let full_my1 = ay1 + margin;
    // Clip blur work to the active clip `(x0..x1, y0..y1)` expanded by exact
    // 3-pass box-blur support while keeping `(mx0, my0)` aligned to the full
    // area's `step` grid so partial-clip and full-area paints agree bit-for-bit.
    let roi_pad = margin + 2 * step_i;
    let start_sx = ((x0 - roi_pad) - full_mx0).max(0) / step_i;
    let start_sy = ((y0 - roi_pad) - full_my0).max(0) / step_i;
    let mx0 = (full_mx0 + start_sx * step_i).min(full_mx1);
    let my0 = (full_my0 + start_sy * step_i).min(full_my1);
    let mx1 = (x1 + roi_pad).min(full_mx1).max((mx0 + step_i).min(full_mx1));
    let my1 = (y1 + roi_pad).min(full_my1).max((my0 + step_i).min(full_my1));
    let mw = (mx1 - mx0).max(0) as usize;
    let mh = (my1 - my0).max(0) as usize;
    if mw == 0 || mh == 0 {
        return;
    }
    #[inline(always)]
    fn reflect(i: i32, n: i32) -> i32 {
        let period = 2 * n;
        let k = i.rem_euclid(period);
        if k < n { k } else { period - 1 - k }
    }
    let cw = canvas.width;
    scratch.src_x.clear();
    scratch.src_x.extend((0..mw as i32).map(|c| (ax0 + reflect(mx0 + c - ax0, aw)) as usize));
    scratch.src_y.clear();
    scratch.src_y.extend((0..mh as i32).map(|r| (ay0 + reflect(my0 + r - ay0, ah)) as usize * cw));

    if step == 1 {
        scratch.small.clear();
        scratch.small.resize(mw * mh, 0);
        for row in 0..mh {
            let sy = scratch.src_y[row];
            let dst = &mut scratch.small[row * mw..(row + 1) * mw];
            let srow = &canvas.pixels[sy..sy + cw];
            for (d, &c) in dst.iter_mut().zip(scratch.src_x.iter()) {
                *d = srow[c];
            }
        }
        blur_pixels_with_scratch(&mut scratch.small, mw, mh, sigma, &mut scratch.tmp, &mut scratch.sums);
        let n = (x1 - x0) as usize;
        let x_off = (x0 - mx0) as usize;
        if let Some(fm) = fused_mat {
            for py in y0..y1 {
                let from = (py - my0) as usize * mw + x_off;
                let to = py as usize * cw + x0 as usize;
                for (&p, out) in scratch.small[from..from + n].iter().zip(&mut canvas.pixels[to..to + n]) {
                    *out = fm.apply_rgb((p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
                }
            }
        } else {
            for py in y0..y1 {
                let from = (py - my0) as usize * mw + x_off;
                let to = py as usize * cw + x0 as usize;
                canvas.pixels[to..to + n].copy_from_slice(&scratch.small[from..from + n]);
            }
        }
        return;
    }

    // Direct box-downsample from `canvas.pixels` into `(sw, sh)` without
    // allocating or copying a full-resolution `mirrored_area` buffer.
    let (sw, sh) = (mw.div_ceil(step), mh.div_ceil(step));
    scratch.small.clear();
    scratch.small.resize(sw * sh, 0);
    let pixels = &canvas.pixels;
    if step == 2 {
        for sy in 0..sh {
            let by0 = sy * 2;
            let by1 = (by0 + 2).min(mh);
            let doc_y0 = my0 + by0 as i32;
            let row_interior = by1 == by0 + 2 && doc_y0 >= ay0 && doc_y0 + 2 <= ay1;
            let drow = &mut scratch.small[sy * sw..(sy + 1) * sw];
            if row_interior {
                let r0 = &pixels[doc_y0 as usize * cw..(doc_y0 as usize + 1) * cw];
                let r1 = &pixels[(doc_y0 as usize + 1) * cw..(doc_y0 as usize + 2) * cw];
                for sx in 0..sw {
                    let bx0 = sx * 2;
                    let bx1 = (bx0 + 2).min(mw);
                    let doc_x0 = mx0 + bx0 as i32;
                    if bx1 == bx0 + 2 && doc_x0 >= ax0 && doc_x0 + 2 <= ax1 {
                        let cx = doc_x0 as usize;
                        let (p0, p1, p2, p3) = (r0[cx], r0[cx + 1], r1[cx], r1[cx + 1]);
                        let sr = (((p0 >> 16) & 0xff) + ((p1 >> 16) & 0xff) + ((p2 >> 16) & 0xff) + ((p3 >> 16) & 0xff)) >> 2;
                        let sg = (((p0 >> 8) & 0xff) + ((p1 >> 8) & 0xff) + ((p2 >> 8) & 0xff) + ((p3 >> 8) & 0xff)) >> 2;
                        let sb = ((p0 & 0xff) + (p1 & 0xff) + (p2 & 0xff) + (p3 & 0xff)) >> 2;
                        drow[sx] = (sr << 16) | (sg << 8) | sb;
                    } else if bx1 == bx0 + 2 {
                        let (c0, c1) = (scratch.src_x[bx0], scratch.src_x[bx0 + 1]);
                        let (p0, p1, p2, p3) = (r0[c0], r0[c1], r1[c0], r1[c1]);
                        let sr = (((p0 >> 16) & 0xff) + ((p1 >> 16) & 0xff) + ((p2 >> 16) & 0xff) + ((p3 >> 16) & 0xff)) >> 2;
                        let sg = (((p0 >> 8) & 0xff) + ((p1 >> 8) & 0xff) + ((p2 >> 8) & 0xff) + ((p3 >> 8) & 0xff)) >> 2;
                        let sb = ((p0 & 0xff) + (p1 & 0xff) + (p2 & 0xff) + (p3 & 0xff)) >> 2;
                        drow[sx] = (sr << 16) | (sg << 8) | sb;
                    } else {
                        let c0 = scratch.src_x[bx0];
                        let (p0, p2) = (r0[c0], r1[c0]);
                        let sr = (((p0 >> 16) & 0xff) + ((p2 >> 16) & 0xff)) >> 1;
                        let sg = (((p0 >> 8) & 0xff) + ((p2 >> 8) & 0xff)) >> 1;
                        let sb = ((p0 & 0xff) + (p2 & 0xff)) >> 1;
                        drow[sx] = (sr << 16) | (sg << 8) | sb;
                    }
                }
            } else {
                let bh = by1 - by0;
                for sx in 0..sw {
                    let bx0 = sx * 2;
                    let bx1 = (bx0 + 2).min(mw);
                    let mut sum = [0u32; 3];
                    for y in by0..by1 {
                        let row_off = scratch.src_y[y];
                        for &c in &scratch.src_x[bx0..bx1] {
                            let p = pixels[row_off + c];
                            sum[0] += (p >> 16) & 0xff;
                            sum[1] += (p >> 8) & 0xff;
                            sum[2] += p & 0xff;
                        }
                    }
                    let cnt = (bh * (bx1 - bx0)) as u32;
                    drow[sx] = ((sum[0] / cnt) << 16) | ((sum[1] / cnt) << 8) | (sum[2] / cnt);
                }
            }
        }
    } else {
        // step == 4
        for sy in 0..sh {
            let by0 = sy * 4;
            let by1 = (by0 + 4).min(mh);
            let doc_y0 = my0 + by0 as i32;
            let row_interior = by1 == by0 + 4 && doc_y0 >= ay0 && doc_y0 + 4 <= ay1;
            let drow = &mut scratch.small[sy * sw..(sy + 1) * sw];
            if row_interior {
                let r0 = &pixels[doc_y0 as usize * cw..(doc_y0 as usize + 1) * cw];
                let r1 = &pixels[(doc_y0 as usize + 1) * cw..(doc_y0 as usize + 2) * cw];
                let r2 = &pixels[(doc_y0 as usize + 2) * cw..(doc_y0 as usize + 3) * cw];
                let r3 = &pixels[(doc_y0 as usize + 3) * cw..(doc_y0 as usize + 4) * cw];
                for sx in 0..sw {
                    let bx0 = sx * 4;
                    let bx1 = (bx0 + 4).min(mw);
                    let doc_x0 = mx0 + bx0 as i32;
                    if bx1 == bx0 + 4 && doc_x0 >= ax0 && doc_x0 + 4 <= ax1 {
                        let cx = doc_x0 as usize;
                        let mut sr = 0u32;
                        let mut sg = 0u32;
                        let mut sb = 0u32;
                        for row in [r0, r1, r2, r3] {
                            let s = &row[cx..cx + 4];
                            sr += ((s[0] >> 16) & 0xff) + ((s[1] >> 16) & 0xff) + ((s[2] >> 16) & 0xff) + ((s[3] >> 16) & 0xff);
                            sg += ((s[0] >> 8) & 0xff) + ((s[1] >> 8) & 0xff) + ((s[2] >> 8) & 0xff) + ((s[3] >> 8) & 0xff);
                            sb += (s[0] & 0xff) + (s[1] & 0xff) + (s[2] & 0xff) + (s[3] & 0xff);
                        }
                        drow[sx] = ((sr >> 4) << 16) | ((sg >> 4) << 8) | (sb >> 4);
                    } else {
                        let mut sum = [0u32; 3];
                        for row in [r0, r1, r2, r3] {
                            for &c in &scratch.src_x[bx0..bx1] {
                                let p = row[c];
                                sum[0] += (p >> 16) & 0xff;
                                sum[1] += (p >> 8) & 0xff;
                                sum[2] += p & 0xff;
                            }
                        }
                        let cnt = (4 * (bx1 - bx0)) as u32;
                        drow[sx] = ((sum[0] / cnt) << 16) | ((sum[1] / cnt) << 8) | (sum[2] / cnt);
                    }
                }
            } else {
                let bh = by1 - by0;
                for sx in 0..sw {
                    let bx0 = sx * 4;
                    let bx1 = (bx0 + 4).min(mw);
                    let mut sum = [0u32; 3];
                    for y in by0..by1 {
                        let row_off = scratch.src_y[y];
                        for &c in &scratch.src_x[bx0..bx1] {
                            let p = pixels[row_off + c];
                            sum[0] += (p >> 16) & 0xff;
                            sum[1] += (p >> 8) & 0xff;
                            sum[2] += p & 0xff;
                        }
                    }
                    let cnt = (bh * (bx1 - bx0)) as u32;
                    drow[sx] = ((sum[0] / cnt) << 16) | ((sum[1] / cnt) << 8) | (sum[2] / cnt);
                }
            }
        }
    }

    blur_pixels_with_scratch(&mut scratch.small, sw, sh, sigma / step as f32, &mut scratch.tmp, &mut scratch.sums);

    // Bilinearly upsample `(x0..x1, y0..y1)` back into `canvas.pixels`.
    let inv_step = 1.0 / step as f32;
    let max_u = (sw - 1) as f32;
    let max_v = (sh - 1) as f32;
    scratch.xs.clear();
    scratch.xs.extend((x0..x1).map(|px| {
        let u = (((px - mx0) as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_u);
        let u0 = u.floor() as usize;
        let u1 = (u0 + 1).min(sw - 1);
        let wu = ((u - u0 as f32) * 256.0 + 0.5) as u32;
        (u0, u1, wu)
    }));
    if let Some(fm) = fused_mat {
        for py in y0..y1 {
            let v = (((py - my0) as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_v);
            let v0 = v.floor() as usize;
            let v1 = (v0 + 1).min(sh - 1);
            let wv = ((v - v0 as f32) * 256.0 + 0.5) as u32;
            let iv = 256 - wv;
            let r0 = &scratch.small[v0 * sw..(v0 + 1) * sw];
            let r1 = &scratch.small[v1 * sw..(v1 + 1) * sw];
            let dst = &mut canvas.pixels[py as usize * cw + x0 as usize..py as usize * cw + x1 as usize];
            for (&(u0, u1, wu), out) in scratch.xs.iter().zip(dst.iter_mut()) {
                let iu = 256 - wu;
                let (p00, p10, p01, p11) = (r0[u0], r0[u1], r1[u0], r1[u1]);
                let (w00, w10, w01, w11) = (iu * iv, wu * iv, iu * wv, wu * wv);
                let cr = (((p00 >> 16) & 0xff) * w00 + ((p10 >> 16) & 0xff) * w10 + ((p01 >> 16) & 0xff) * w01 + ((p11 >> 16) & 0xff) * w11 + 32768) >> 16;
                let cg = (((p00 >> 8) & 0xff) * w00 + ((p10 >> 8) & 0xff) * w10 + ((p01 >> 8) & 0xff) * w01 + ((p11 >> 8) & 0xff) * w11 + 32768) >> 16;
                let cb = ((p00 & 0xff) * w00 + (p10 & 0xff) * w10 + (p01 & 0xff) * w01 + (p11 & 0xff) * w11 + 32768) >> 16;
                *out = fm.apply_rgb(cr, cg, cb);
            }
        }
    } else {
        for py in y0..y1 {
            let v = (((py - my0) as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_v);
            let v0 = v.floor() as usize;
            let v1 = (v0 + 1).min(sh - 1);
            let wv = ((v - v0 as f32) * 256.0 + 0.5) as u32;
            let iv = 256 - wv;
            let r0 = &scratch.small[v0 * sw..(v0 + 1) * sw];
            let r1 = &scratch.small[v1 * sw..(v1 + 1) * sw];
            let dst = &mut canvas.pixels[py as usize * cw + x0 as usize..py as usize * cw + x1 as usize];
            for (&(u0, u1, wu), out) in scratch.xs.iter().zip(dst.iter_mut()) {
                let iu = 256 - wu;
                let (p00, p10, p01, p11) = (r0[u0], r0[u1], r1[u0], r1[u1]);
                let (w00, w10, w01, w11) = (iu * iv, wu * iv, iu * wv, wu * wv);
                let cr = (((p00 >> 16) & 0xff) * w00 + ((p10 >> 16) & 0xff) * w10 + ((p01 >> 16) & 0xff) * w01 + ((p11 >> 16) & 0xff) * w11 + 32768) >> 16;
                let cg = (((p00 >> 8) & 0xff) * w00 + ((p10 >> 8) & 0xff) * w10 + ((p01 >> 8) & 0xff) * w01 + ((p11 >> 8) & 0xff) * w11 + 32768) >> 16;
                let cb = ((p00 & 0xff) * w00 + (p10 & 0xff) * w10 + (p01 & 0xff) * w01 + (p11 & 0xff) * w11 + 32768) >> 16;
                *out = (cr << 16) | (cg << 8) | cb;
            }
        }
    }
}

/// Blur 0xRRGGBB pixels with a Gaussian of deviation `sigma`, as three
/// box blurs each way (which come close to one, at a cost that does not
/// grow with the blur). Both passes scan memory row-by-row for cache locality.
fn blur_pixels(pixels: &mut [u32], w: usize, h: usize, sigma: f32) {
    let mut tmp = Vec::new();
    let mut sums = Vec::new();
    blur_pixels_with_scratch(pixels, w, h, sigma, &mut tmp, &mut sums);
}

fn blur_pixels_with_scratch(pixels: &mut [u32], w: usize, h: usize, sigma: f32, tmp: &mut Vec<u32>, sums: &mut Vec<[u32; 3]>) {
    if w == 0 || h == 0 || sigma <= 0.0 {
        return;
    }
    // The box width whose three passes have this deviation.
    let ideal = (12.0 * sigma * sigma / 3.0 + 1.0).sqrt();
    let radius = (((ideal - 1.0) / 2.0).round() as usize).max(1);
    let rx = radius.min(w.saturating_sub(1));
    let ry = radius.min(h.saturating_sub(1));
    if rx == 0 && ry == 0 {
        return;
    }
    let inv_x = ((1u64 << 32) / (2 * rx + 1) as u64) + 1;
    let inv_y = ((1u64 << 32) / (2 * ry + 1) as u64) + 1;
    tmp.clear();
    tmp.resize(w * h, 0);
    sums.clear();
    sums.resize(w, [0; 3]);
    let x_mid_start = rx.min(w);
    let x_mid_end = w.saturating_sub(rx + 1).max(x_mid_start);
    for _ in 0..3 {
        // Horizontal pass: pixels -> tmp (or copy when rx == 0).
        if rx > 0 {
            for y in 0..h {
                let srow = &pixels[y * w..(y + 1) * w];
                let drow = &mut tmp[y * w..(y + 1) * w];
                let p0 = srow[0];
                let repeat = (rx + 1) as u32;
                let mut sum = [((p0 >> 16) & 0xff) * repeat, ((p0 >> 8) & 0xff) * repeat, (p0 & 0xff) * repeat];
                for &p in &srow[1..=rx] {
                    sum[0] += (p >> 16) & 0xff;
                    sum[1] += (p >> 8) & 0xff;
                    sum[2] += p & 0xff;
                }
                for x in 0..x_mid_start {
                    let r = ((sum[0] as u64 * inv_x) >> 32) as u32;
                    let g = ((sum[1] as u64 * inv_x) >> 32) as u32;
                    let b = ((sum[2] as u64 * inv_x) >> 32) as u32;
                    drow[x] = (r << 16) | (g << 8) | b;
                    let add = srow[(x + rx + 1).min(w - 1)];
                    sum[0] = sum[0] + ((add >> 16) & 0xff) - ((p0 >> 16) & 0xff);
                    sum[1] = sum[1] + ((add >> 8) & 0xff) - ((p0 >> 8) & 0xff);
                    sum[2] = sum[2] + (add & 0xff) - (p0 & 0xff);
                }
                for x in x_mid_start..x_mid_end {
                    let r = ((sum[0] as u64 * inv_x) >> 32) as u32;
                    let g = ((sum[1] as u64 * inv_x) >> 32) as u32;
                    let b = ((sum[2] as u64 * inv_x) >> 32) as u32;
                    drow[x] = (r << 16) | (g << 8) | b;
                    let add = srow[x + rx + 1];
                    let drop = srow[x - rx];
                    sum[0] = sum[0] + ((add >> 16) & 0xff) - ((drop >> 16) & 0xff);
                    sum[1] = sum[1] + ((add >> 8) & 0xff) - ((drop >> 8) & 0xff);
                    sum[2] = sum[2] + (add & 0xff) - (drop & 0xff);
                }
                for x in x_mid_end..w {
                    let r = ((sum[0] as u64 * inv_x) >> 32) as u32;
                    let g = ((sum[1] as u64 * inv_x) >> 32) as u32;
                    let b = ((sum[2] as u64 * inv_x) >> 32) as u32;
                    drow[x] = (r << 16) | (g << 8) | b;
                    let add = srow[(x + rx + 1).min(w - 1)];
                    let drop = srow[x.saturating_sub(rx)];
                    sum[0] = sum[0] + ((add >> 16) & 0xff) - ((drop >> 16) & 0xff);
                    sum[1] = sum[1] + ((add >> 8) & 0xff) - ((drop >> 8) & 0xff);
                    sum[2] = sum[2] + (add & 0xff) - (drop & 0xff);
                }
            }
        } else {
            tmp.copy_from_slice(pixels);
        }
        // Vertical pass: tmp -> pixels, sweeping row-by-row with a running
        // sum per column so every read and write is contiguous.
        if ry > 0 {
            let repeat = (ry + 1) as u32;
            let row0 = &tmp[..w];
            for (s, &p) in sums.iter_mut().zip(row0.iter()) {
                *s = [((p >> 16) & 0xff) * repeat, ((p >> 8) & 0xff) * repeat, (p & 0xff) * repeat];
            }
            for y in 1..=ry {
                let srow = &tmp[y * w..(y + 1) * w];
                for (s, &p) in sums.iter_mut().zip(srow.iter()) {
                    s[0] += (p >> 16) & 0xff;
                    s[1] += (p >> 8) & 0xff;
                    s[2] += p & 0xff;
                }
            }
            for y in 0..h {
                let add_row = &tmp[(y + ry + 1).min(h - 1) * w..((y + ry + 1).min(h - 1) + 1) * w];
                let drop_row = &tmp[y.saturating_sub(ry) * w..(y.saturating_sub(ry) + 1) * w];
                let drow = &mut pixels[y * w..(y + 1) * w];
                for x in 0..w {
                    let s = &mut sums[x];
                    let r = ((s[0] as u64 * inv_y) >> 32) as u32;
                    let g = ((s[1] as u64 * inv_y) >> 32) as u32;
                    let b = ((s[2] as u64 * inv_y) >> 32) as u32;
                    drow[x] = (r << 16) | (g << 8) | b;
                    let add = add_row[x];
                    let drop = drop_row[x];
                    s[0] = s[0] + ((add >> 16) & 0xff) - ((drop >> 16) & 0xff);
                    s[1] = s[1] + ((add >> 8) & 0xff) - ((drop >> 8) & 0xff);
                    s[2] = s[2] + (add & 0xff) - (drop & 0xff);
                }
            }
        } else {
            pixels.copy_from_slice(&tmp);
        }
    }
}

/// True when `items` contains at least one item that can draw pixels.
/// An empty transform/filter wrapper (e.g. only `PushClip`/`PopClip`) draws
/// nothing and needs neither scratch canvases nor a blur/resampling pass.
fn has_drawable_items(items: &[DisplayItem]) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            DisplayItem::Rect { .. }
                | DisplayItem::Backdrop { .. }
                | DisplayItem::RoundRect { .. }
                | DisplayItem::Shadow { .. }
                | DisplayItem::Border { .. }
                | DisplayItem::BorderImage(_)
                | DisplayItem::GapRule { .. }
                | DisplayItem::Text { .. }
                | DisplayItem::Image { .. }
                | DisplayItem::Svg { .. }
                | DisplayItem::Picture { .. }
                | DisplayItem::Gradient { .. }
                | DisplayItem::Backgrounds { .. }
        )
    })
}

/// Decompose a `DisplayItem::GapRule` into painted sub-rectangles `(x, y, w, h, rgb, alpha, is_dot)`.
/// Shared by both the CPU (`view.rs`) and GPU (`gpu_view.rs`) painters.
pub(crate) fn gap_rule_primitives(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    vertical: bool,
    style: slop_style::gaps::RuleStyle,
    color: u32,
    alpha: u8,
) -> Vec<(f32, f32, f32, f32, u32, u8, bool)> {
    use slop_style::gaps::RuleStyle;
    if alpha == 0 || w <= 0.0 || h <= 0.0 || !style.is_visible() {
        return Vec::new();
    }
    let scale_rgb = |c: u32, k: f32| -> u32 {
        let r = (((c >> 16) & 0xff) as f32 * k).clamp(0.0, 255.0).round() as u32;
        let g = (((c >> 8) & 0xff) as f32 * k).clamp(0.0, 255.0).round() as u32;
        let b = ((c & 0xff) as f32 * k).clamp(0.0, 255.0).round() as u32;
        (r << 16) | (g << 8) | b
    };
    let darken = |c: u32| scale_rgb(c, 0.55);
    let lighten = |c: u32| {
        let ch = |shift: u32| {
            let v = ((c >> shift) & 0xff) as f32;
            (v + (255.0 - v) * 0.45).clamp(0.0, 255.0).round() as u32
        };
        (ch(16) << 16) | (ch(8) << 8) | ch(0)
    };
    let (thick, len) = if vertical { (w, h) } else { (h, w) };
    let mut out = Vec::new();
    match style {
        RuleStyle::None | RuleStyle::Hidden => {}
        RuleStyle::Solid => out.push((x, y, w, h, color, alpha, false)),
        RuleStyle::Inset => out.push((x, y, w, h, darken(color), alpha, false)),
        RuleStyle::Outset => out.push((x, y, w, h, lighten(color), alpha, false)),
        RuleStyle::Double => {
            if thick < 3.0 {
                out.push((x, y, w, h, color, alpha, false));
            } else {
                let s = (thick / 3.0).floor().max(1.0);
                if vertical {
                    out.push((x, y, s, h, color, alpha, false));
                    out.push((x + w - s, y, s, h, color, alpha, false));
                } else {
                    out.push((x, y, w, s, color, alpha, false));
                    out.push((x, y + h - s, w, s, color, alpha, false));
                }
            }
        }
        RuleStyle::Groove | RuleStyle::Ridge => {
            let (c1, c2) = if style == RuleStyle::Groove {
                (darken(color), lighten(color))
            } else {
                (lighten(color), darken(color))
            };
            let half = thick * 0.5;
            if vertical {
                out.push((x, y, half, h, c1, alpha, false));
                out.push((x + half, y, w - half, h, c2, alpha, false));
            } else {
                out.push((x, y, w, half, c1, alpha, false));
                out.push((x, y + half, w, h - half, c2, alpha, false));
            }
        }
        RuleStyle::Dashed => {
            let dash = (thick * 3.0).max(1.0);
            let step = dash + (thick * 2.0).max(1.0);
            let mut pos = 0.0;
            let mut guard = 0usize;
            while pos < len && guard < 4096 {
                let d = dash.min(len - pos);
                if vertical {
                    out.push((x, y + pos, w, d, color, alpha, false));
                } else {
                    out.push((x + pos, y, d, h, color, alpha, false));
                }
                pos += step;
                guard += 1;
            }
        }
        RuleStyle::Dotted => {
            let dot = thick.max(1.0);
            let step = dot * 2.0;
            let mut pos = 0.0;
            let mut guard = 0usize;
            while pos + dot * 0.25 < len && guard < 4096 {
                let d = dot.min(len - pos);
                if vertical {
                    out.push((x, y + pos, w, d, color, alpha, true));
                } else {
                    out.push((x + pos, y, d, h, color, alpha, true));
                }
                pos += step;
                guard += 1;
            }
        }
    }
    out
}

/// Downsample-blur-upsample for large sigmas (Gaussian blurs are band-limited,
/// so 2x/4x downsampling matches full-resolution closely at a fraction of the cost).
fn blur_pixels_fast(pixels: &mut [u32], w: usize, h: usize, sigma: f32) {
    let step: usize = if sigma >= 8.0 && w >= 128 && h >= 128 {
        4
    } else if sigma >= 4.0 && w >= 64 && h >= 64 {
        2
    } else {
        blur_pixels(pixels, w, h, sigma);
        return;
    };
    let sw = w.div_ceil(step);
    let sh = h.div_ceil(step);
    let mut small = vec![0u32; sw * sh];
    for sy in 0..sh {
        let py0 = sy * step;
        let py1 = (py0 + step).min(h);
        for sx in 0..sw {
            let px0 = sx * step;
            let px1 = (px0 + step).min(w);
            let mut sum = [0u32; 3];
            let mut n = 0u32;
            for py in py0..py1 {
                let row = &pixels[py * w + px0..py * w + px1];
                for &p in row {
                    sum[0] += (p >> 16) & 0xff;
                    sum[1] += (p >> 8) & 0xff;
                    sum[2] += p & 0xff;
                    n += 1;
                }
            }
            let half = n / 2;
            small[sy * sw + sx] = (((sum[0] + half) / n) << 16) | (((sum[1] + half) / n) << 8) | ((sum[2] + half) / n);
        }
    }
    blur_pixels(&mut small, sw, sh, sigma / step as f32);
    let inv_step = 1.0 / step as f32;
    let max_u = (sw - 1) as f32;
    let max_v = (sh - 1) as f32;
    let xs: Vec<(usize, usize, u32)> = (0..w)
        .map(|px| {
            let u = ((px as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_u);
            let u0 = u.floor() as usize;
            let u1 = (u0 + 1).min(sw - 1);
            let wu = ((u - u0 as f32) * 256.0 + 0.5) as u32;
            (u0, u1, wu)
        })
        .collect();
    for py in 0..h {
        let v = ((py as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_v);
        let v0 = v.floor() as usize;
        let v1 = (v0 + 1).min(sh - 1);
        let wv = ((v - v0 as f32) * 256.0 + 0.5) as u32;
        let iv = 256 - wv;
        let r0 = &small[v0 * sw..(v0 + 1) * sw];
        let r1 = &small[v1 * sw..(v1 + 1) * sw];
        let dst = &mut pixels[py * w..(py + 1) * w];
        for (&(u0, u1, wu), out) in xs.iter().zip(dst.iter_mut()) {
            let iu = 256 - wu;
            let (p00, p10, p01, p11) = (r0[u0], r0[u1], r1[u0], r1[u1]);
            let (w00, w10, w01, w11) = (iu * iv, wu * iv, iu * wv, wu * wv);
            let cr = (((p00 >> 16) & 0xff) * w00 + ((p10 >> 16) & 0xff) * w10 + ((p01 >> 16) & 0xff) * w01 + ((p11 >> 16) & 0xff) * w11 + 32768) >> 16;
            let cg = (((p00 >> 8) & 0xff) * w00 + ((p10 >> 8) & 0xff) * w10 + ((p01 >> 8) & 0xff) * w01 + ((p11 >> 8) & 0xff) * w11 + 32768) >> 16;
            let cb = ((p00 & 0xff) * w00 + (p10 & 0xff) * w10 + (p01 & 0xff) * w01 + (p11 & 0xff) * w11 + 32768) >> 16;
            *out = (cr << 16) | (cg << 8) | cb;
        }
    }
}

/// Paint `items` through a 2D transform: draw them unmoved on two scratch
/// canvases, one white and one black (their difference gives coverage),
/// then map every covered pixel of the target through the inverse matrix.
fn transform_doc_matrix(t: &slop_layout::Transform) -> [f32; 16] {
    let [ox, oy] = t.origin;
    let local = t.matrix3d.unwrap_or_else(|| {
        let [a, b, c, d] = t.matrix;
        [
            a, b, 0.0, 0.0,
            c, d, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            t.translate[0], t.translate[1], 0.0, 1.0,
        ]
    });
    let t_pos = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, ox, oy, 0.0, 1.0];
    let t_neg = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -ox, -oy, 0.0, 1.0];
    let mut m_doc = slop_style::mul4(slop_style::mul4(t_pos, local), t_neg);
    if let Some((d, [pox, poy])) = t.parent_persp {
        let p_pos = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, pox, poy, 0.0, 1.0];
        let persp = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, -1.0 / d, 0.0, 0.0, 0.0, 1.0];
        let p_neg = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -pox, -poy, 0.0, 1.0];
        m_doc = slop_style::mul4(slop_style::mul4(slop_style::mul4(p_pos, persp), p_neg), m_doc);
    }
    m_doc
}

fn mul4_vec(m: &[f32; 16], v: [f32; 4]) -> [f32; 4] {
    [
        m[0] * v[0] + m[4] * v[1] + m[8] * v[2] + m[12] * v[3],
        m[1] * v[0] + m[5] * v[1] + m[9] * v[2] + m[13] * v[3],
        m[2] * v[0] + m[6] * v[1] + m[10] * v[2] + m[14] * v[3],
        m[3] * v[0] + m[7] * v[1] + m[11] * v[2] + m[15] * v[3],
    ]
}

fn det3(h: &[f32; 9]) -> f32 {
    // Column-major 3x3: col0=[0,1,2], col1=[3,4,5], col2=[6,7,8]
    h[0] * (h[4] * h[8] - h[7] * h[5])
        - h[3] * (h[1] * h[8] - h[7] * h[2])
        + h[6] * (h[1] * h[5] - h[4] * h[2])
}

fn inv3(h: &[f32; 9]) -> Option<[f32; 9]> {
    let d = det3(h);
    if d.abs() < 1e-9 || !d.is_finite() {
        return None;
    }
    let inv = 1.0 / d;
    Some([
        (h[4] * h[8] - h[7] * h[5]) * inv,
        (h[7] * h[2] - h[1] * h[8]) * inv,
        (h[1] * h[5] - h[4] * h[2]) * inv,
        (h[6] * h[5] - h[3] * h[8]) * inv,
        (h[0] * h[8] - h[6] * h[2]) * inv,
        (h[3] * h[2] - h[0] * h[5]) * inv,
        (h[3] * h[7] - h[6] * h[4]) * inv,
        (h[6] * h[1] - h[0] * h[7]) * inv,
        (h[0] * h[4] - h[3] * h[1]) * inv,
    ])
}

fn det4(m: &[f32; 16]) -> f32 {
    let minor = |c0: usize, c1: usize, c2: usize, r0: usize, r1: usize, r2: usize| -> f32 {
        let a = m[c0 * 4 + r0];
        let b = m[c1 * 4 + r0];
        let c = m[c2 * 4 + r0];
        let d = m[c0 * 4 + r1];
        let e = m[c1 * 4 + r1];
        let f = m[c2 * 4 + r1];
        let g = m[c0 * 4 + r2];
        let h = m[c1 * 4 + r2];
        let i = m[c2 * 4 + r2];
        a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g)
    };
    m[0] * minor(1, 2, 3, 1, 2, 3)
        - m[4] * minor(0, 2, 3, 1, 2, 3)
        + m[8] * minor(0, 1, 3, 1, 2, 3)
        - m[12] * minor(0, 1, 2, 1, 2, 3)
}

/// Clip a homogeneous polygon `[(X, Y, W)]` against the half-space `W >= eps`
/// (Sutherland-Hodgman) so perspective corners behind the camera don't explode bounds.
fn clip_poly_near(poly: &[[f32; 3]], eps: f32) -> Vec<[f32; 3]> {
    let mut out = Vec::new();
    let n = poly.len();
    if n == 0 {
        return out;
    }
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let da = a[2] - eps;
        let db = b[2] - eps;
        if da >= 0.0 {
            out.push(a);
            if db < 0.0 {
                let t = da / (da - db);
                out.push([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1]), eps]);
            }
        } else if db >= 0.0 {
            let t = da / (da - db);
            out.push([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1]), eps]);
        }
    }
    out
}

/// Union `base` bounds with drawable items in `items` (respecting `PushClip`),
/// so 0-height containers or overflowing children inside a transformed box are not clipped away.
fn effective_transform_bounds(items: &[DisplayItem], base: [f32; 4]) -> [f32; 4] {
    let (mut x0, mut y0, mut x1, mut y1) = (base[0], base[1], base[0] + base[2], base[1] + base[3]);
    let mut clip_stack: Vec<[f32; 4]> = Vec::new();
    let mut add = |rx: f32, ry: f32, rw: f32, rh: f32, clips: &[[f32; 4]]| {
        if rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let (mut ax0, mut ay0, mut ax1, mut ay1) = (rx, ry, rx + rw, ry + rh);
        for c in clips {
            ax0 = ax0.max(c[0]);
            ay0 = ay0.max(c[1]);
            ax1 = ax1.min(c[0] + c[2]);
            ay1 = ay1.min(c[1] + c[3]);
        }
        if ax1 > ax0 && ay1 > ay0 {
            if x1 <= x0 || y1 <= y0 {
                x0 = ax0;
                y0 = ay0;
                x1 = ax1;
                y1 = ay1;
            } else {
                x0 = x0.min(ax0);
                y0 = y0.min(ay0);
                x1 = x1.max(ax1);
                y1 = y1.max(ay1);
            }
        }
    };
    let mut idx = 0;
    while idx < items.len() {
        let item = &items[idx];
        match item {
            DisplayItem::PushClip { x, y, w, h, .. } => clip_stack.push([*x, *y, *w, *h]),
            DisplayItem::PopClip => {
                clip_stack.pop();
            }
            DisplayItem::Rect { x, y, w, h, .. }
            | DisplayItem::RoundRect { x, y, w, h, .. }
            | DisplayItem::Border { x, y, w, h, .. }
            | DisplayItem::GapRule { x, y, w, h, .. }
            | DisplayItem::Image { x, y, w, h, .. }
            | DisplayItem::Svg { x, y, w, h, .. }
            | DisplayItem::Picture { x, y, w, h, .. }
            | DisplayItem::Gradient { x, y, w, h, .. } => add(*x, *y, *w, *h, &clip_stack),
            DisplayItem::Backgrounds { paint, .. } => add(paint[0], paint[1], paint[2], paint[3], &clip_stack),
            DisplayItem::BorderImage(bi) => {
                let a = bi.area();
                add(a[0], a[1], a[2], a[3], &clip_stack);
            }
            DisplayItem::Shadow { x, y, w, h, dx, dy, blur, spread, inset, .. } => {
                if *inset {
                    add(*x, *y, *w, *h, &clip_stack);
                } else {
                    // Matches `MaskKey::Shadow`: `sigma = blur / 2.0`, `margin = ceil(3 * sigma) + 1`.
                    let reach = spread.max(0.0) + (blur.clamp(0.0, 64.0) * 1.5).ceil() + 1.0;
                    add(*x + *dx - reach, *y + *dy - reach, *w + 2.0 * reach, *h + 2.0 * reach, &clip_stack);
                }
            }
            DisplayItem::Text { x, baseline, size, text, .. } => {
                add(*x, *baseline - *size * 1.1, (text.len() as f32) * *size * 0.8 + *size, *size * 1.5, &clip_stack);
            }
            DisplayItem::PushTransform(sub) => {
                let start = idx + 1;
                let mut depth = 1;
                let mut end = start;
                while end < items.len() {
                    match items[end] {
                        DisplayItem::PushTransform(_) => depth += 1,
                        DisplayItem::PopTransform => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                let sub_inner = &items[start..end.min(items.len())];
                let [sbx, sby, sbw, sbh] = effective_transform_bounds(sub_inner, sub.bounds);
                let m = transform_doc_matrix(sub);
                let corners = [[sbx, sby], [sbx + sbw, sby], [sbx, sby + sbh], [sbx + sbw, sby + sbh]];
                let mut mx0 = f32::INFINITY;
                let mut my0 = f32::INFINITY;
                let mut mx1 = f32::NEG_INFINITY;
                let mut my1 = f32::NEG_INFINITY;
                for [cx, cy] in corners {
                    let v = mul4_vec(&m, [cx, cy, 0.0, 1.0]);
                    if v[3] > 1e-3 {
                        let px = v[0] / v[3];
                        let py = v[1] / v[3];
                        mx0 = mx0.min(px);
                        my0 = my0.min(py);
                        mx1 = mx1.max(px);
                        my1 = my1.max(py);
                    }
                }
                if mx1 > mx0 && my1 > my0 && (mx1 - mx0) < 4096.0 && (my1 - my0) < 4096.0 {
                    add(mx0, my0, mx1 - mx0, my1 - my0, &clip_stack);
                }
                idx = end + 1;
                continue;
            }
            _ => {}
        }
        idx += 1;
    }
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

/// CSS Transforms 2 §6.1: grouping properties force `transform-style: preserve-3d`
/// to flatten to `flat`.
#[inline]
fn is_grouping_flattened(t: &slop_layout::Transform) -> bool {
    t.opacity.is_some_and(|o| o < 1.0)
        || t.filter.as_deref().is_some_and(|f| !f.is_empty())
        || t.blur > 0.0
        || t.shadow.is_some()
        || t.blend_mode != slop_style::BlendMode::Normal
        || t.clip_polygon.is_some()
        || t.mask.is_some()
}

struct Plane3d<'a> {
    items: std::borrow::Cow<'a, [DisplayItem]>,
    bounds: [f32; 4],
    m_doc: [f32; 16],
    template: &'a slop_layout::Transform,
    order: usize,
}

fn collect_3d_planes<'a>(items: &'a [DisplayItem], parent_m_doc: [f32; 16], own_t: &'a slop_layout::Transform, planes: &mut Vec<Plane3d<'a>>) {
    let mut own_items = Vec::new();
    let mut clip_depth = 0usize;
    let mut i = 0;
    while i < items.len() {
        match &items[i] {
            DisplayItem::PushClip { .. } => {
                clip_depth += 1;
                own_items.push(items[i].clone());
                i += 1;
            }
            DisplayItem::PopClip => {
                clip_depth = clip_depth.saturating_sub(1);
                own_items.push(items[i].clone());
                i += 1;
            }
            DisplayItem::PushTransform(child_t) if clip_depth == 0 => {
                if !own_items.is_empty() {
                    if has_drawable_items(&own_items) {
                        let bounds = effective_transform_bounds(&own_items, own_t.bounds);
                        let order = planes.len();
                        planes.push(Plane3d { items: std::borrow::Cow::Owned(std::mem::take(&mut own_items)), bounds, m_doc: parent_m_doc, template: own_t, order });
                    } else {
                        own_items.clear();
                    }
                }
                let start = i + 1;
                let mut depth = 1;
                let mut end = start;
                while end < items.len() {
                    match items[end] {
                        DisplayItem::PushTransform(_) => depth += 1,
                        DisplayItem::PopTransform => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                let child_inner = &items[start..end.min(items.len())];
                let child_m_doc = slop_style::mul4(parent_m_doc, transform_doc_matrix(child_t));
                if child_t.preserve_3d && !is_grouping_flattened(child_t) {
                    collect_3d_planes(child_inner, child_m_doc, child_t, planes);
                } else if has_drawable_items(child_inner) {
                    let bounds = effective_transform_bounds(child_inner, child_t.bounds);
                    let order = planes.len();
                    planes.push(Plane3d { items: std::borrow::Cow::Borrowed(child_inner), bounds, m_doc: child_m_doc, template: child_t, order });
                }
                i = end + 1;
            }
            _ => {
                own_items.push(items[i].clone());
                i += 1;
            }
        }
    }
    if !own_items.is_empty() && has_drawable_items(&own_items) {
        let bounds = effective_transform_bounds(&own_items, own_t.bounds);
        let order = planes.len();
        planes.push(Plane3d { items: std::borrow::Cow::Owned(own_items), bounds, m_doc: parent_m_doc, template: own_t, order });
    }
}

enum PlanePixels {
    Owned(Vec<u32>),
    Cached(Arc<Vec<u32>>),
}

impl PlanePixels {
    #[inline]
    fn as_slice(&self) -> &[u32] {
        match self {
            PlanePixels::Owned(v) => v,
            PlanePixels::Cached(v) => v,
        }
    }

    #[inline]
    fn recycle(self, pool: &mut Vec<Vec<u32>>) {
        if let PlanePixels::Owned(v) = self {
            recycle_scratch_layer(pool, v);
        }
    }
}

#[inline(always)]
fn composite_pixel_u8(dst: &mut u32, sr: u32, sg: u32, sb: u32, sa: u32, mode: slop_style::BlendMode) {
    if mode == slop_style::BlendMode::Normal {
        let s_inv = 255 - sa;
        if s_inv == 0 {
            *dst = (sr << 16) | (sg << 8) | sb;
        } else {
            let d = *dst;
            let d_inv = d >> 24;
            let out_inv = if d_inv == 0 { 0 } else { div255_u32(d_inv * s_inv) };
            let rb_p = (d & 0x00ff_00ff) * s_inv + 0x0080_0080;
            let rb_d = ((rb_p + ((rb_p >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff;
            let r = (sr + (rb_d >> 16)).min(255);
            let g = (sg + div255_u32(((d >> 8) & 0xff) * s_inv)).min(255);
            let b = (sb + (rb_d & 0xff)).min(255);
            *dst = (out_inv << 24) | (r << 16) | (g << 8) | b;
        }
    } else {
        composite_pixel(dst, sr as f32, sg as f32, sb as f32, sa as f32 / 255.0, mode);
    }
}

struct PreparedPlane3d {
    pixels: PlanePixels,
    w: usize,
    h: usize,
    sx0: f32,
    sy0: f32,
    tight_min_u: f32,
    tight_min_v: f32,
    tight_max_u: f32,
    tight_max_v: f32,
    h_inv: [f32; 9],
    m_doc: [f32; 16],
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    blend_mode: slop_style::BlendMode,
    axis_aligned: bool,
    w_fwd_always_pos: bool,
    op_u8: u32,
    order: usize,
}

impl PreparedPlane3d {
    #[inline(always)]
    fn sample_premul_u8(&self, u_raw: f32, v_raw: f32) -> Option<[u32; 4]> {
        let pixels = self.pixels.as_slice();
        let w_i = self.w as i32;
        let h_i = self.h as i32;
        let [r, g, b, a] = if self.axis_aligned {
            let ix = u_raw.floor() as i32;
            let iy = v_raw.floor() as i32;
            if ix < 0 || iy < 0 || ix >= w_i || iy >= h_i {
                return None;
            }
            let p = pixels[iy as usize * self.w + ix as usize];
            if p == VIDEO_HOLE {
                return None;
            }
            let a = 255 - (p >> 24);
            if a == 0 {
                return None;
            }
            [(p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff, a]
        } else {
            let u = u_raw - 0.5;
            let v = v_raw - 0.5;
            let u0f = u.floor();
            let v0f = v.floor();
            let u0 = u0f as i32;
            let v0 = v0f as i32;
            let fu = ((u - u0f) * 256.0 + 0.5) as u32;
            let fv = ((v - v0f) * 256.0 + 0.5) as u32;
            let iu = 256 - fu;
            let iv = 256 - fv;
            let (p00, p10, p01, p11) = if u0 >= 0 && v0 >= 0 && u0 + 1 < w_i && v0 + 1 < h_i {
                let r0 = v0 as usize * self.w + u0 as usize;
                let r1 = r0 + self.w;
                (pixels[r0], pixels[r0 + 1], pixels[r1], pixels[r1 + 1])
            } else {
                let get = |x: i32, y: i32| -> u32 {
                    if x < 0 || y < 0 || x >= w_i || y >= h_i {
                        VIDEO_HOLE
                    } else {
                        pixels[y as usize * self.w + x as usize]
                    }
                };
                (get(u0, v0), get(u0 + 1, v0), get(u0, v0 + 1), get(u0 + 1, v0 + 1))
            };
            if p00 == VIDEO_HOLE && p10 == VIDEO_HOLE && p01 == VIDEO_HOLE && p11 == VIDEO_HOLE {
                return None;
            }
            let w00 = iu * iv;
            let w10 = fu * iv;
            let w01 = iu * fv;
            let w11 = fu * fv;
            // Fast path when all 4 bilinear neighbors are fully opaque (top byte == 0):
            // skips all VIDEO_HOLE checks and alpha interpolation (sa == 255).
            if ((p00 | p10 | p01 | p11) >> 24) == 0 {
                let r = (((p00 >> 16) & 0xff) * w00 + ((p10 >> 16) & 0xff) * w10 + ((p01 >> 16) & 0xff) * w01 + ((p11 >> 16) & 0xff) * w11 + 32768) >> 16;
                let g = (((p00 >> 8) & 0xff) * w00 + ((p10 >> 8) & 0xff) * w10 + ((p01 >> 8) & 0xff) * w01 + ((p11 >> 8) & 0xff) * w11 + 32768) >> 16;
                let b = ((p00 & 0xff) * w00 + (p10 & 0xff) * w10 + (p01 & 0xff) * w01 + (p11 & 0xff) * w11 + 32768) >> 16;
                [r, g, b, 255]
            } else {
                let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
                if p00 != VIDEO_HOLE && w00 != 0 {
                    r += ((p00 >> 16) & 0xff) * w00;
                    g += ((p00 >> 8) & 0xff) * w00;
                    b += (p00 & 0xff) * w00;
                    a += (255 - (p00 >> 24)) * w00;
                }
                if p10 != VIDEO_HOLE && w10 != 0 {
                    r += ((p10 >> 16) & 0xff) * w10;
                    g += ((p10 >> 8) & 0xff) * w10;
                    b += (p10 & 0xff) * w10;
                    a += (255 - (p10 >> 24)) * w10;
                }
                if p01 != VIDEO_HOLE && w01 != 0 {
                    r += ((p01 >> 16) & 0xff) * w01;
                    g += ((p01 >> 8) & 0xff) * w01;
                    b += (p01 & 0xff) * w01;
                    a += (255 - (p01 >> 24)) * w01;
                }
                if p11 != VIDEO_HOLE && w11 != 0 {
                    r += ((p11 >> 16) & 0xff) * w11;
                    g += ((p11 >> 8) & 0xff) * w11;
                    b += (p11 & 0xff) * w11;
                    a += (255 - (p11 >> 24)) * w11;
                }
                let sa = (a + 32768) >> 16;
                if sa == 0 {
                    return None;
                }
                [((r + 32768) >> 16).min(sa), ((g + 32768) >> 16).min(sa), ((b + 32768) >> 16).min(sa), sa]
            }
        };
        if self.op_u8 < 255 {
            let sa = div255_u32(a * self.op_u8);
            if sa == 0 {
                return None;
            }
            Some([
                div255_u32(r * self.op_u8).min(sa),
                div255_u32(g * self.op_u8).min(sa),
                div255_u32(b * self.op_u8).min(sa),
                sa,
            ])
        } else {
            Some([r, g, b, a])
        }
    }

    #[inline(always)]
    fn sample_incremental_u8(&self, ux: f32, uy: f32, uw: f32, scale: f32) -> Option<(f32, [u32; 4])> {
        if uw.abs() < 1e-7 {
            return None;
        }
        let inv_uw = 1.0 / uw;
        let (src_x, src_y) = (ux * inv_uw, uy * inv_uw);
        let (u_raw, v_raw) = ((src_x - self.sx0) * scale, (src_y - self.sy0) * scale);
        if u_raw < self.tight_min_u || v_raw < self.tight_min_v || u_raw > self.tight_max_u || v_raw > self.tight_max_v {
            return None;
        }
        let w_fwd = self.m_doc[3] * src_x + self.m_doc[7] * src_y + self.m_doc[15];
        if w_fwd <= 1e-4 {
            return None;
        }
        let rgba = self.sample_premul_u8(u_raw, v_raw)?;
        let z_fwd = self.m_doc[2] * src_x + self.m_doc[6] * src_y + self.m_doc[14];
        Some((z_fwd / w_fwd, rgba))
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn composite_span(&self, canvas: &mut Canvas, py: i32, sx: i32, ex: i32, scroll_x: f32, scroll_y: f32, scale: f32, top: f32) {
        let inv_scale = 1.0 / scale;
        let dx0 = scroll_x + (sx as f32 + 0.5) * inv_scale;
        let dy_doc = scroll_y + (py as f32 + 0.5 - top) * inv_scale;
        let dux = self.h_inv[0] * inv_scale;
        let duy = self.h_inv[1] * inv_scale;
        let duw = self.h_inv[2] * inv_scale;
        let mut ux = self.h_inv[0] * dx0 + self.h_inv[3] * dy_doc + self.h_inv[6];
        let mut uy = self.h_inv[1] * dx0 + self.h_inv[4] * dy_doc + self.h_inv[7];
        let mut uw = self.h_inv[2] * dx0 + self.h_inv[5] * dy_doc + self.h_inv[8];
        let min_u = self.tight_min_u;
        let min_v = self.tight_min_v;
        let max_u = self.tight_max_u;
        let max_v = self.tight_max_v;
        let w_fwd_ok = self.w_fwd_always_pos;
        let mode = self.blend_mode;
        let dst_row = &mut canvas.pixels[py as usize * canvas.width + sx as usize..py as usize * canvas.width + ex as usize];
        for dst in dst_row.iter_mut() {
            if uw.abs() >= 1e-7 {
                let inv_uw = 1.0 / uw;
                let src_x = ux * inv_uw;
                let src_y = uy * inv_uw;
                let u_raw = (src_x - self.sx0) * scale;
                let v_raw = (src_y - self.sy0) * scale;
                if u_raw >= min_u && v_raw >= min_v && u_raw <= max_u && v_raw <= max_v {
                    if w_fwd_ok || (self.m_doc[3] * src_x + self.m_doc[7] * src_y + self.m_doc[15]) > 1e-4 {
                        if let Some([sr, sg, sb, sa]) = self.sample_premul_u8(u_raw, v_raw) {
                            composite_pixel_u8(dst, sr, sg, sb, sa, mode);
                        }
                    }
                }
            }
            ux += dux;
            uy += duy;
            uw += duw;
        }
    }

    fn composite_into(&self, canvas: &mut Canvas, scroll_x: f32, scroll_y: f32, scale: f32, top: f32) {
        for py in self.y0..self.y1 {
            self.composite_span(canvas, py, self.x0, self.x1, scroll_x, scroll_y, scale, top);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn project_plane_bounds_clipped(
    m_doc: &[f32; 16],
    rx0: f32,
    ry0: f32,
    rx1: f32,
    ry1: f32,
    scroll_x: f32,
    scroll_y: f32,
    scale: f32,
    top: f32,
    cx0: i32,
    cy0: i32,
    cx1: i32,
    cy1: i32,
) -> Option<(i32, i32, i32, i32, bool)> {
    let corners = [[rx0, ry0], [rx1, ry0], [rx1, ry1], [rx0, ry1]];
    let mut w_all_pos = true;
    let raw_poly = corners.map(|[x, y]| {
        let v = mul4_vec(m_doc, [x, y, 0.0, 1.0]);
        if v[3] <= 1e-4 {
            w_all_pos = false;
        }
        [v[0], v[1], v[3]]
    });
    let clipped = clip_poly_near(&raw_poly, 1e-3);
    if clipped.is_empty() {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for [vx, vy, vw] in &clipped {
        let dx = (vx / vw - scroll_x) * scale;
        let dy = top + (vy / vw - scroll_y) * scale;
        min_x = min_x.min(dx);
        max_x = max_x.max(dx);
        min_y = min_y.min(dy);
        max_y = max_y.max(dy);
    }
    let x0 = (min_x.floor() as i32).max(cx0);
    let x1 = (max_x.ceil() as i32).min(cx1);
    let y0 = (min_y.floor() as i32).max(cy0);
    let y1 = (max_y.ceil() as i32).min(cy1);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    Some((x0, y0, x1, y1, w_all_pos))
}

#[allow(clippy::too_many_arguments)]
fn prepare_plane_3d(
    canvas: &Canvas,
    fonts: &mut FontLibrary,
    items: &[DisplayItem],
    allow_cache: bool,
    bounds: [f32; 4],
    m_doc: [f32; 16],
    t: &slop_layout::Transform,
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_x: f32,
    scroll_y: f32,
    scale: f32,
    top: f32,
    clip: Clip,
    order: usize,
) -> Option<PreparedPlane3d> {
    if !has_drawable_items(items) {
        return None;
    }
    let group_opacity = t.opacity.unwrap_or(1.0).clamp(0.0, 1.0);
    if group_opacity <= 0.001 {
        return None;
    }
    // Planar 3×3 homography H (rows 0, 1, 3 and cols 0, 1, 3 of m_doc).
    let h_mat = [
        m_doc[0], m_doc[1], m_doc[3],
        m_doc[4], m_doc[5], m_doc[7],
        m_doc[12], m_doc[13], m_doc[15],
    ];
    let det_h = det3(&h_mat);
    if det_h.abs() < 1e-9 || !det_h.is_finite() {
        return None;
    }
    if t.backface_hidden {
        let det_m = det4(&m_doc);
        let back_facing = if det_m.abs() > 1e-9 {
            det_h / det_m <= 0.0
        } else {
            (m_doc[0] * m_doc[5] - m_doc[1] * m_doc[4]) <= 0.0
        };
        if back_facing {
            return None;
        }
    }
    let h_inv = inv3(&h_mat)?;
    let pad = 2.0 + t.filter.as_deref().map_or(0.0, |ops| filter_pad_css(ops, bounds[2], bounds[3]));
    let [bx_raw, by_raw, bw, bh] = bounds;
    let device_x = (bx_raw - scroll_x) * scale;
    let device_y = top + (by_raw - scroll_y) * scale;
    let (snap_x, snap_y) = ((device_x.round() - device_x) / scale, (device_y.round() - device_y) / scale);
    let (bx, by) = (bx_raw + snap_x, by_raw + snap_y);
    let (w, h) = (((bw + 2.0 * pad) * scale).ceil().max(0.0) as usize, ((bh + 2.0 * pad) * scale).ceil().max(0.0) as usize);
    if w == 0 || h == 0 || w * h > 4_000_000 {
        return None;
    }
    // Project the 4 corners of the padded source rect through m_doc, clipping at W >= 1e-3.
    let (sx0, sy0, sx1, sy1) = (bx_raw - pad, by_raw - pad, bx_raw + bw + pad, by_raw + bh + pad);
    let (cx0, cy0, cw, ch) = intersect(canvas.clip(), canvas.limit());
    let (cx0, cy0, cx1, cy1) = (clip.0.max(cx0), clip.1.max(cy0), (clip.0 + clip.2).min(cx0 + cw), (clip.1 + clip.3).min(cy0 + ch));
    if cx0 >= cx1 || cy0 >= cy1 {
        return None;
    }
    let (x0, y0, x1, y1, _) = project_plane_bounds_clipped(&m_doc, sx0, sy0, sx1, sy1, scroll_x, scroll_y, scale, top, cx0, cy0, cx1, cy1)?;

    let has_blur = t.filter.as_deref().is_some_and(|ops| ops.iter().any(|op| matches!(op, slop_style::FilterOp::Blur(b) if *b > 0.0)));
    let has_svg_filter = t.filter.as_deref().is_some_and(|ops| ops.iter().any(|o| matches!(o, slop_style::FilterOp::SvgFilter { .. })));
    let op_u8 = (group_opacity * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
    let axis_aligned = !has_blur
        && m_doc[3].abs() < 1e-6
        && m_doc[7].abs() < 1e-6
        && m_doc[1].abs() < 1e-6
        && m_doc[4].abs() < 1e-6;
    let finalize_plane = |pixels: PlanePixels, tight: Option<(usize, usize, usize, usize)>, final_op: u32, pool: &mut Vec<Vec<u32>>| -> Option<PreparedPlane3d> {
        let Some((tx0, ty0, tx1, ty1)) = tight else {
            pixels.recycle(pool);
            return None;
        };
        let pad_u = if axis_aligned { 0.0f32 } else { 1.0f32 };
        let tight_min_u = (tx0 as f32 - pad_u).max(-0.5);
        let tight_min_v = (ty0 as f32 - pad_u).max(-0.5);
        let tight_max_u = (tx1 as f32 + pad_u).min(w as f32 + 0.5);
        let tight_max_v = (ty1 as f32 + pad_u).min(h as f32 + 0.5);
        let inv_scale = 1.0 / scale;
        let rx0 = sx0 + tight_min_u * inv_scale;
        let ry0 = sy0 + tight_min_v * inv_scale;
        let rx1 = sx0 + tight_max_u * inv_scale;
        let ry1 = sy0 + tight_max_v * inv_scale;
        let Some((px0, py0, px1, py1, w_fwd_always_pos)) =
            project_plane_bounds_clipped(&m_doc, rx0, ry0, rx1, ry1, scroll_x, scroll_y, scale, top, cx0, cy0, cx1, cy1)
        else {
            pixels.recycle(pool);
            return None;
        };
        Some(PreparedPlane3d {
            pixels,
            w,
            h,
            sx0,
            sy0,
            tight_min_u,
            tight_min_v,
            tight_max_u,
            tight_max_v,
            h_inv,
            m_doc,
            x0: px0,
            y0: py0,
            x1: px1,
            y1: py1,
            blend_mode: t.blend_mode,
            axis_aligned,
            w_fwd_always_pos,
            op_u8: final_op,
            order,
        })
    };
    let cache_key = if allow_cache
        && scaled.in_layer == 0
        && scaled.layer_cache_rev != 0
        && t.mask.is_none()
        && !has_svg_filter
        && w * h <= 512 * 512
        && is_static_layer_items(items)
    {
        Some(LayerCacheKey {
            items_ptr: items.as_ptr() as usize,
            items_len: items.len(),
            w,
            h,
            scale_bits: scale.to_bits(),
        })
    } else {
        None
    };
    if let Some(key) = cache_key
        && scaled.layer_cache.contains_key(&key)
    {
        let tick = scaled.next_tick();
        if let Some((t_slot, entry)) = scaled.layer_cache.get_mut(&key) {
            *t_slot = tick;
            let pixels = PlanePixels::Cached(Arc::clone(&entry.pixels));
            let tight = entry.tight;
            return finalize_plane(pixels, tight, op_u8, &mut scaled.scratch_layers);
        }
    }

    let can_paint_in_place = !items.iter().any(|i| matches!(i, DisplayItem::PushSticky { .. } | DisplayItem::PushFixed));
    let shifted: Vec<DisplayItem>;
    let paint_items: &[DisplayItem];
    let (layer_sx, layer_sy): (f32, f32);
    if can_paint_in_place {
        shifted = Vec::new();
        paint_items = items;
        layer_sx = bx - pad - snap_x;
        layer_sy = by - pad - snap_y;
    } else {
        shifted = items
            .iter()
            .map(|i| {
                let mut i = i.clone();
                i.translate(snap_x - (bx - pad), snap_y);
                i
            })
            .collect();
        paint_items = &shifted;
        layer_sx = 0.0;
        layer_sy = by - pad;
    }
    let mut scratch = scaled.scratch_layers.pop().unwrap_or_default();
    scratch.clear();
    scratch.resize(w * h, VIDEO_HOLE);
    let mut layer = Canvas::from_pixels(w, h, scratch);
    scaled.in_layer += 1;
    let whole = (0, 0, w as i32, h as i32);
    paint_list(&mut layer, fonts, paint_items, images, scaled, layer_sx, layer_sy, scale, whole, &mut vec![whole]);
    scaled.in_layer -= 1;
    if layer.pixels.iter().all(|&p| p == VIDEO_HOLE) {
        recycle_scratch_layer(&mut scaled.scratch_layers, layer.pixels);
        for item in items {
            if let DisplayItem::Image { node, .. } = item {
                scaled.place(*node, (x0, y0, x1 - x0, y1 - y0));
            }
        }
        return None;
    }
    if let Some(ops) = t.filter.as_deref().filter(|o| !o.is_empty()) {
        apply_canvas_filter_chain_with_scratch(&mut layer, ops, scale, [pad * scale, pad * scale, bw * scale, bh * scale], &mut scaled.filter_scratch);
    }
    for item in items {
        if let DisplayItem::Image { node, .. } = item {
            scaled.place(*node, (x0, y0, x1 - x0, y1 - y0));
        }
    }
    let clip_cov = t.clip_polygon.as_deref().map(|(even_odd, pts)| {
        let ox = t.bounds[0] - bx + pad;
        let oy = t.bounds[1] - by + pad;
        scaled.clip_polygon_u8(w, h, *even_odd, pts, ox, oy, scale)
    });
    let mask_cov = t.mask.as_ref().map(|m| {
        let (msx, msy) = (bx_raw - pad, by_raw - pad);
        let to_scratch = move |x: f32, y: f32| ((x - msx) * scale, (y - msy) * scale);
        crate::mask_coverage::coverage(&m.0, (0, 0, w, h), to_scratch, |item, draw| {
            if let Some((tx, ty, image, _)) = tile_image(item, images, scaled, to_scratch, scale) {
                draw(crate::mask_coverage::Tile { x: tx, y: ty, rgba: &image.rgba, w: image.width as usize, h: image.height as usize });
            }
        })
    });
    let bake_op = if cache_key.is_some() { 255 } else { op_u8 };
    if clip_cov.is_some() || mask_cov.is_some() || bake_op < 255 {
        let clip_slice = clip_cov.as_deref().map(|v| v.as_slice());
        let mask_slice = mask_cov.as_deref();
        for (i, p_ref) in layer.pixels.iter_mut().enumerate() {
            let p = *p_ref;
            if p == VIDEO_HOLE {
                continue;
            }
            let mut cov = bake_op;
            if let Some(cs) = clip_slice {
                let c = cs[i] as u32;
                if c == 0 {
                    *p_ref = VIDEO_HOLE;
                    continue;
                }
                if c < 255 {
                    cov = div255_u32(cov * c);
                }
            }
            if let Some(ms) = mask_slice {
                let m = ms[i] as u32;
                if m == 0 {
                    *p_ref = VIDEO_HOLE;
                    continue;
                }
                if m < 255 {
                    cov = div255_u32(cov * m);
                }
            }
            if cov == 0 {
                *p_ref = VIDEO_HOLE;
                continue;
            }
            if cov < 255 {
                let sa = div255_u32((255 - (p >> 24)) * cov);
                if sa == 0 {
                    *p_ref = VIDEO_HOLE;
                } else {
                    let sr = div255_u32(((p >> 16) & 0xff) * cov).min(sa);
                    let sg = div255_u32(((p >> 8) & 0xff) * cov).min(sa);
                    let sb = div255_u32((p & 0xff) * cov).min(sa);
                    *p_ref = ((255 - sa) << 24) | (sr << 16) | (sg << 8) | sb;
                }
            }
        }
    }
    let tight = tight_non_hole_bounds(&layer.pixels, w, h);
    let (pixels, final_op) = if let Some(key) = cache_key {
        let bytes = layer.pixels.len() * 4;
        scaled.evict_layer_cache(bytes);
        let tick = scaled.next_tick();
        let arc = Arc::new(layer.pixels);
        let entry = CachedLayer { pixels: Arc::clone(&arc), tight };
        if let Some((_, old)) = scaled.layer_cache.insert(key, (tick, entry)) {
            scaled.layer_cache_bytes = scaled.layer_cache_bytes.saturating_sub(old.pixels.len() * 4);
        }
        scaled.layer_cache_bytes += bytes;
        (PlanePixels::Cached(arc), op_u8)
    } else {
        (PlanePixels::Owned(layer.pixels), 255)
    };
    finalize_plane(pixels, tight, final_op, &mut scaled.scratch_layers)
}

#[allow(clippy::too_many_arguments)]
fn paint_plane_3d(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    items: &[DisplayItem],
    bounds: [f32; 4],
    m_doc: [f32; 16],
    t: &slop_layout::Transform,
    images: &PageImages,
    scaled: &mut ScaledImages,
    scroll_x: f32,
    scroll_y: f32,
    scale: f32,
    top: f32,
    clip: Clip,
) {
    if let Some(plane) = prepare_plane_3d(canvas, fonts, items, true, bounds, m_doc, t, images, scaled, scroll_x, scroll_y, scale, top, clip, 0) {
        plane.composite_into(canvas, scroll_x, scroll_y, scale, top);
        plane.pixels.recycle(&mut scaled.scratch_layers);
    }
}

fn has_blended_descendant(items: &[DisplayItem]) -> bool {
    items.iter().any(|item| match item {
        DisplayItem::PushTransform(t) => t.blend_mode != slop_style::BlendMode::Normal,
        DisplayItem::Backgrounds { items, .. } => has_blended_descendant(items),
        _ => false,
    })
}

/// W3C Compositing & Blending Level 1 §10.1 separable & §10.2 non-separable
/// blend function `B(Cb, Cs)` for unpremultiplied sRGB triples in `0.0..=1.0`.
fn blend_rgb(cb: [f32; 3], cs: [f32; 3], mode: slop_style::BlendMode) -> [f32; 3] {
    use slop_style::BlendMode;
    let sep = |f: fn(f32, f32) -> f32| [f(cb[0], cs[0]), f(cb[1], cs[1]), f(cb[2], cs[2])];
    let lum = |c: [f32; 3]| 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
    let sat = |c: [f32; 3]| c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2]);
    let clip_color = |mut c: [f32; 3]| -> [f32; 3] {
        let l = lum(c);
        let n = c[0].min(c[1]).min(c[2]);
        let x = c[0].max(c[1]).max(c[2]);
        if n < 0.0 {
            let denom = l - n;
            if denom > 1e-6 {
                for ch in &mut c {
                    *ch = l + ((*ch - l) * l) / denom;
                }
            }
        }
        if x > 1.0 {
            let denom = x - l;
            if denom > 1e-6 {
                for ch in &mut c {
                    *ch = l + ((*ch - l) * (1.0 - l)) / denom;
                }
            }
        }
        [c[0].clamp(0.0, 1.0), c[1].clamp(0.0, 1.0), c[2].clamp(0.0, 1.0)]
    };
    let set_lum = |c: [f32; 3], l: f32| -> [f32; 3] {
        let d = l - lum(c);
        clip_color([c[0] + d, c[1] + d, c[2] + d])
    };
    let set_sat = |c: [f32; 3], s: f32| -> [f32; 3] {
        let mut idx = [0usize, 1, 2];
        idx.sort_by(|&a, &b| c[a].total_cmp(&c[b]));
        let (min_i, mid_i, max_i) = (idx[0], idx[1], idx[2]);
        let mut out = [0.0f32; 3];
        if c[max_i] > c[min_i] {
            out[mid_i] = ((c[mid_i] - c[min_i]) * s) / (c[max_i] - c[min_i]);
            out[max_i] = s;
        }
        out
    };
    match mode {
        BlendMode::Normal | BlendMode::PlusLighter => cs,
        BlendMode::Multiply => sep(|b, s| b * s),
        BlendMode::Screen => sep(|b, s| b + s - b * s),
        BlendMode::Overlay => sep(|b, s| if b <= 0.5 { 2.0 * b * s } else { 1.0 - 2.0 * (1.0 - b) * (1.0 - s) }),
        BlendMode::Darken => sep(|b, s| b.min(s)),
        BlendMode::Lighten => sep(|b, s| b.max(s)),
        BlendMode::ColorDodge => sep(|b, s| {
            if b <= 0.0 {
                0.0
            } else if s >= 1.0 {
                1.0
            } else {
                (b / (1.0 - s)).min(1.0)
            }
        }),
        BlendMode::ColorBurn => sep(|b, s| {
            if b >= 1.0 {
                1.0
            } else if s <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - b) / s).min(1.0)
            }
        }),
        BlendMode::HardLight => sep(|b, s| {
            if s <= 0.5 {
                b * (2.0 * s)
            } else {
                let s2 = 2.0 * s - 1.0;
                b + s2 - b * s2
            }
        }),
        BlendMode::SoftLight => sep(|b, s| {
            if s <= 0.5 {
                b - (1.0 - 2.0 * s) * b * (1.0 - b)
            } else {
                let d = if b <= 0.25 { ((16.0 * b - 12.0) * b + 4.0) * b } else { b.sqrt() };
                b + (2.0 * s - 1.0) * (d - b)
            }
        }),
        BlendMode::Difference => sep(|b, s| (b - s).abs()),
        BlendMode::Exclusion => sep(|b, s| b + s - 2.0 * b * s),
        BlendMode::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        BlendMode::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        BlendMode::Color => set_lum(cs, lum(cb)),
        BlendMode::Luminosity => set_lum(cb, lum(cs)),
    }
}

/// Composite a premultiplied source pixel (`sr, sg, sb` in `0..=255`, `sa` in `0..=1`)
/// onto a `VIDEO_HOLE`-encoded destination pixel (`top byte = 255 - alpha`, premul RGB)
/// using exact W3C Compositing & Blending 1/2 source-over or `plus-lighter` compositing.
#[inline]
fn composite_pixel(dst: &mut u32, sr: f32, sg: f32, sb: f32, sa: f32, mode: slop_style::BlendMode) {
    let d = *dst;
    let da_inv = d >> 24;
    if mode == slop_style::BlendMode::Normal {
        let out_inv = if da_inv == 0 { 0 } else { (da_inv as f32 * (1.0 - sa)).round().clamp(0.0, 255.0) as u32 };
        let mix = |s: f32, dc: u32| (s + dc as f32 * (1.0 - sa)).round().clamp(0.0, 255.0) as u32;
        *dst = (out_inv << 24) | (mix(sr, (d >> 16) & 0xff) << 16) | (mix(sg, (d >> 8) & 0xff) << 8) | mix(sb, d & 0xff);
        return;
    }
    let ab = (255 - da_inv) as f32 / 255.0;
    let cs_p = [sr / 255.0, sg / 255.0, sb / 255.0];
    let cb_p = [
        ((d >> 16) & 0xff) as f32 / 255.0,
        ((d >> 8) & 0xff) as f32 / 255.0,
        (d & 0xff) as f32 / 255.0,
    ];
    if mode == slop_style::BlendMode::PlusLighter {
        let ao = (sa + ab).min(1.0);
        let out_a = (ao * 255.0).round().clamp(0.0, 255.0) as u32;
        if out_a == 0 {
            *dst = VIDEO_HOLE;
            return;
        }
        let out_inv = 255 - out_a;
        let r = ((cs_p[0] + cb_p[0]).min(1.0) * 255.0).round().clamp(0.0, out_a as f32) as u32;
        let g = ((cs_p[1] + cb_p[1]).min(1.0) * 255.0).round().clamp(0.0, out_a as f32) as u32;
        let b = ((cs_p[2] + cb_p[2]).min(1.0) * 255.0).round().clamp(0.0, out_a as f32) as u32;
        *dst = (out_inv << 24) | (r << 16) | (g << 8) | b;
        return;
    }
    let ao = sa + ab * (1.0 - sa);
    let out_a = (ao * 255.0).round().clamp(0.0, 255.0) as u32;
    if out_a == 0 {
        *dst = VIDEO_HOLE;
        return;
    }
    let cs = if sa > 1e-6 {
        [(cs_p[0] / sa).clamp(0.0, 1.0), (cs_p[1] / sa).clamp(0.0, 1.0), (cs_p[2] / sa).clamp(0.0, 1.0)]
    } else {
        [0.0; 3]
    };
    let cb = if ab > 1e-6 {
        [(cb_p[0] / ab).clamp(0.0, 1.0), (cb_p[1] / ab).clamp(0.0, 1.0), (cb_p[2] / ab).clamp(0.0, 1.0)]
    } else {
        [0.0; 3]
    };
    let blended = blend_rgb(cb, cs, mode);
    let sa_ab = sa * ab;
    let one_m_ab = 1.0 - ab;
    let one_m_sa = 1.0 - sa;
    let out_inv = 255 - out_a;
    let ch = |k: usize| -> u32 {
        let c = one_m_ab * cs_p[k] + one_m_sa * cb_p[k] + sa_ab * blended[k];
        (c * 255.0).round().clamp(0.0, out_a as f32) as u32
    };
    *dst = (out_inv << 24) | (ch(0) << 16) | (ch(1) << 8) | ch(2);
}

#[allow(clippy::too_many_arguments)]
/// Returns `true` iff every item inside a transformed/filtered layer is
/// purely static for the lifetime of the current `LayoutResult::revision`
/// (no images, SVGs, backdrops, scroll/sticky/fixed dependencies, or masks).
fn is_static_layer_items(items: &[DisplayItem]) -> bool {
    for item in items {
        match item {
            DisplayItem::Rect { .. }
            | DisplayItem::Backdrop { .. }
            | DisplayItem::RoundRect { .. }
            | DisplayItem::Shadow { .. }
            | DisplayItem::Border { .. }
            | DisplayItem::GapRule { .. }
            | DisplayItem::Text { .. }
            | DisplayItem::Gradient { .. }
            | DisplayItem::PushClip { .. }
            | DisplayItem::PopClip
            | DisplayItem::PopTransform
            | DisplayItem::LayerContent
            | DisplayItem::PopLayer => {}
            DisplayItem::PushTransform(tr) => {
                if tr.node.is_some()
                    || tr.mask.is_some()
                    || tr.filter.as_deref().is_some_and(|ops| ops.iter().any(|o| matches!(o, slop_style::FilterOp::SvgFilter { .. })))
                {
                    return false;
                }
            }
            DisplayItem::PushLayer { transform, .. } => {
                if let Some(tr) = transform {
                    if tr.node.is_some()
                        || tr.mask.is_some()
                        || tr.filter.as_deref().is_some_and(|ops| ops.iter().any(|o| matches!(o, slop_style::FilterOp::SvgFilter { .. })))
                    {
                        return false;
                    }
                }
            }
            DisplayItem::Backgrounds { items: inner, mask, .. } => {
                if mask.is_some() || !is_static_layer_items(inner) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Find the tight bounding box `(x0, y0, x1, y1)` of non-`VIDEO_HOLE` pixels in
/// a `w × h` layer buffer using 4-pixel chunks.
#[inline]
fn tight_non_hole_bounds(pixels: &[u32], w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
    let mut ax0 = w;
    let mut ay0 = h;
    let mut ax1 = 0usize;
    let mut ay1 = 0usize;
    for py in 0..h {
        let row = &pixels[py * w..(py + 1) * w];
        let mut i = 0;
        let mut first = None;
        while i + 4 <= w {
            if row[i] != VIDEO_HOLE || row[i + 1] != VIDEO_HOLE || row[i + 2] != VIDEO_HOLE || row[i + 3] != VIDEO_HOLE {
                for k in 0..4 {
                    if row[i + k] != VIDEO_HOLE {
                        first = Some(i + k);
                        break;
                    }
                }
                break;
            }
            i += 4;
        }
        if first.is_none() {
            while i < w {
                if row[i] != VIDEO_HOLE {
                    first = Some(i);
                    break;
                }
                i += 1;
            }
        }
        let Some(f) = first else { continue };
        let mut last = f + 1;
        let mut j = w;
        while j >= f + 4 {
            let b = j - 4;
            if row[b] != VIDEO_HOLE || row[b + 1] != VIDEO_HOLE || row[b + 2] != VIDEO_HOLE || row[b + 3] != VIDEO_HOLE {
                for k in (0..4).rev() {
                    if row[b + k] != VIDEO_HOLE {
                        last = b + k + 1;
                        break;
                    }
                }
                break;
            }
            j = b;
        }
        if last == f + 1 && j > f + 1 {
            for idx in (f + 1..j).rev() {
                if row[idx] != VIDEO_HOLE {
                    last = idx + 1;
                    break;
                }
            }
        }
        ay0 = ay0.min(py);
        ay1 = py + 1;
        ax0 = ax0.min(f);
        ax1 = ax1.max(last);
    }
    (ax0 < ax1 && ay0 < ay1).then_some((ax0, ay0, ax1, ay1))
}

#[inline(always)]
fn src_over_premul_pixel(p: u32, d: u32) -> u32 {
    let s_inv = p >> 24;
    if s_inv == 0 {
        return p;
    }
    let d_inv = d >> 24;
    let out_inv = if d_inv == 0 { 0 } else { div255_u32(d_inv * s_inv) };
    let rb_p = (d & 0x00ff_00ff) * s_inv + 0x0080_0080;
    let rb_d = ((rb_p + ((rb_p >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff;
    let r = (((p >> 16) & 0xff) + (rb_d >> 16)).min(255);
    let g = (((p >> 8) & 0xff) + div255_u32(((d >> 8) & 0xff) * s_inv)).min(255);
    let b = ((p & 0xff) + (rb_d & 0xff)).min(255);
    (out_inv << 24) | (r << 16) | (g << 8) | b
}

/// Blit a premultiplied `VIDEO_HOLE`-transparent layer directly onto `canvas`
/// with integer SrcOver compositing (no extra opacity/mask modulation).
#[inline]
fn blit_premul_identity(canvas: &mut Canvas, pixels: &[u32], w: usize, bx0: i32, bx1: i32, by0: i32, by1: i32, du: i32, dv: i32) {
    let cw_px = canvas.width;
    let u0 = (bx0 + du) as usize;
    let u1 = (bx1 + du) as usize;
    let span = u1 - u0;
    for py in by0..by1 {
        let v = (py + dv) as usize;
        let src_row = &pixels[v * w + u0..v * w + u1];
        let dst_row = &mut canvas.pixels[py as usize * cw_px + bx0 as usize..py as usize * cw_px + bx1 as usize];
        let mut i = 0;
        while i + 4 <= span {
            let p0 = src_row[i];
            let p1 = src_row[i + 1];
            let p2 = src_row[i + 2];
            let p3 = src_row[i + 3];
            if p0 == VIDEO_HOLE && p1 == VIDEO_HOLE && p2 == VIDEO_HOLE && p3 == VIDEO_HOLE {
                i += 4;
                continue;
            }
            if ((p0 | p1 | p2 | p3) >> 24) == 0 {
                dst_row[i] = p0;
                dst_row[i + 1] = p1;
                dst_row[i + 2] = p2;
                dst_row[i + 3] = p3;
                i += 4;
                continue;
            }
            for k in 0..4 {
                let p = src_row[i + k];
                if p != VIDEO_HOLE {
                    dst_row[i + k] = src_over_premul_pixel(p, dst_row[i + k]);
                }
            }
            i += 4;
        }
        while i < span {
            let p = src_row[i];
            if p != VIDEO_HOLE {
                dst_row[i] = src_over_premul_pixel(p, dst_row[i]);
            }
            i += 1;
        }
    }
}

/// Blit a premultiplied `VIDEO_HOLE`-transparent layer onto `canvas` modulated
/// by an 8-bit group opacity `op_u8` (`1..=254`), preserving cached pre-opacity
/// pixels across opacity animations.
#[inline]
#[allow(clippy::too_many_arguments)]
fn blit_premul_identity_alpha(canvas: &mut Canvas, pixels: &[u32], w: usize, bx0: i32, bx1: i32, by0: i32, by1: i32, du: i32, dv: i32, op_u8: u32) {
    let cw_px = canvas.width;
    let u0 = (bx0 + du) as usize;
    let u1 = (bx1 + du) as usize;
    let span = u1 - u0;
    for py in by0..by1 {
        let v = (py + dv) as usize;
        let src_row = &pixels[v * w + u0..v * w + u1];
        let dst_row = &mut canvas.pixels[py as usize * cw_px + bx0 as usize..py as usize * cw_px + bx1 as usize];
        let mut i = 0;
        while i + 4 <= span {
            let p0 = src_row[i];
            let p1 = src_row[i + 1];
            let p2 = src_row[i + 2];
            let p3 = src_row[i + 3];
            if p0 == VIDEO_HOLE && p1 == VIDEO_HOLE && p2 == VIDEO_HOLE && p3 == VIDEO_HOLE {
                i += 4;
                continue;
            }
            for k in 0..4 {
                let p = src_row[i + k];
                if p != VIDEO_HOLE {
                    let sa = div255_u32((255 - (p >> 24)) * op_u8);
                    if sa != 0 {
                        let s_inv = 255 - sa;
                        let sr = div255_u32(((p >> 16) & 0xff) * op_u8);
                        let sg = div255_u32(((p >> 8) & 0xff) * op_u8);
                        let sb = div255_u32((p & 0xff) * op_u8);
                        let mp = (s_inv << 24) | (sr << 16) | (sg << 8) | sb;
                        dst_row[i + k] = src_over_premul_pixel(mp, dst_row[i + k]);
                    }
                }
            }
            i += 4;
        }
        while i < span {
            let p = src_row[i];
            if p != VIDEO_HOLE {
                let sa = div255_u32((255 - (p >> 24)) * op_u8);
                if sa != 0 {
                    let s_inv = 255 - sa;
                    let sr = div255_u32(((p >> 16) & 0xff) * op_u8);
                    let sg = div255_u32(((p >> 8) & 0xff) * op_u8);
                    let sb = div255_u32((p & 0xff) * op_u8);
                    let mp = (s_inv << 24) | (sr << 16) | (sg << 8) | sb;
                    dst_row[i] = src_over_premul_pixel(mp, dst_row[i]);
                }
            }
            i += 1;
        }
    }
}

fn paint_transformed(canvas: &mut Canvas, fonts: &mut FontLibrary, items: &[DisplayItem], t: &slop_layout::Transform, images: &PageImages, scaled: &mut ScaledImages, scroll_x: f32, scroll_y: f32, scale: f32, top: f32, clip: Clip) {
    if !has_drawable_items(items) {
        return;
    }
    if t.preserve_3d && !is_grouping_flattened(t) {
        let root_m_doc = transform_doc_matrix(t);
        let mut planes = Vec::new();
        collect_3d_planes(items, root_m_doc, t, &mut planes);
        let mut prepared = Vec::with_capacity(planes.len());
        for plane in &planes {
            if let Some(p) = prepare_plane_3d(
                canvas,
                fonts,
                &plane.items,
                matches!(plane.items, std::borrow::Cow::Borrowed(_)),
                plane.bounds,
                plane.m_doc,
                plane.template,
                images,
                scaled,
                scroll_x,
                scroll_y,
                scale,
                top,
                clip,
                plane.order,
            ) {
                prepared.push(p);
            }
        }
        if prepared.is_empty() {
            return;
        }
        if prepared.len() == 1 {
            let plane = prepared.pop().unwrap();
            plane.composite_into(canvas, scroll_x, scroll_y, scale, top);
            plane.pixels.recycle(&mut scaled.scratch_layers);
            return;
        }
        // Partition planes whose screen-space bounding boxes do not overlap any
        // other plane in this 3D rendering context: disjoint planes need no
        // per-pixel Z-sorting and composite directly via `composite_into`.
        let mut overlaps = vec![false; prepared.len()];
        let mut any_overlap = false;
        for i in 0..prepared.len() {
            for j in (i + 1)..prepared.len() {
                if prepared[i].x0 < prepared[j].x1
                    && prepared[j].x0 < prepared[i].x1
                    && prepared[i].y0 < prepared[j].y1
                    && prepared[j].y0 < prepared[i].y1
                {
                    overlaps[i] = true;
                    overlaps[j] = true;
                    any_overlap = true;
                }
            }
        }
        for (i, p) in prepared.iter().enumerate() {
            if !overlaps[i] {
                p.composite_into(canvas, scroll_x, scroll_y, scale, top);
            }
        }
        if !any_overlap {
            for p in prepared {
                p.pixels.recycle(&mut scaled.scratch_layers);
            }
            return;
        }
        // Scanline span-partitioned Z-sorted compositing across overlapping planes
        // in this 3D rendering context: single-plane x-spans run the fast direct
        // `composite_span` path (no Z-sort, no `frags`), while multi-plane overlap
        // spans step incremental `(ux, uy, uw)` in integer `u32` and sort covering
        // fragments back-to-front (smaller Z first; tie-break by paint order).
        let mut uy0 = i32::MAX;
        let mut uy1 = i32::MIN;
        for (i, p) in prepared.iter().enumerate() {
            if overlaps[i] {
                uy0 = uy0.min(p.y0);
                uy1 = uy1.max(p.y1);
            }
        }
        let inv_scale = 1.0 / scale;
        let mut active: Vec<usize> = Vec::with_capacity(prepared.len());
        let mut xs: Vec<i32> = Vec::with_capacity(prepared.len() * 2);
        let mut span_planes: Vec<usize> = Vec::with_capacity(prepared.len());
        let mut walkers: Vec<(usize, f32, f32, f32, f32, f32, f32)> = Vec::with_capacity(prepared.len());
        let mut frags: Vec<(f32, usize, [u32; 4], slop_style::BlendMode)> = Vec::with_capacity(prepared.len());
        for py in uy0..uy1 {
            active.clear();
            xs.clear();
            for (idx, p) in prepared.iter().enumerate() {
                if overlaps[idx] && py >= p.y0 && py < p.y1 {
                    active.push(idx);
                    xs.push(p.x0);
                    xs.push(p.x1);
                }
            }
            if active.is_empty() {
                continue;
            }
            xs.sort_unstable();
            xs.dedup();
            let dy_doc = scroll_y + (py as f32 + 0.5 - top) * inv_scale;
            let row_off = py as usize * canvas.width;
            for seg in xs.windows(2) {
                let (seg_x0, seg_x1) = (seg[0], seg[1]);
                if seg_x0 >= seg_x1 {
                    continue;
                }
                span_planes.clear();
                for &idx in &active {
                    let p = &prepared[idx];
                    if p.x0 <= seg_x0 && p.x1 >= seg_x1 {
                        span_planes.push(idx);
                    }
                }
                match span_planes.len() {
                    0 => continue,
                    1 => {
                        prepared[span_planes[0]].composite_span(canvas, py, seg_x0, seg_x1, scroll_x, scroll_y, scale, top);
                    }
                    _ => {
                        let dx0 = scroll_x + (seg_x0 as f32 + 0.5) * inv_scale;
                        walkers.clear();
                        for &idx in &span_planes {
                            let p = &prepared[idx];
                            let ux = p.h_inv[0] * dx0 + p.h_inv[3] * dy_doc + p.h_inv[6];
                            let uy = p.h_inv[1] * dx0 + p.h_inv[4] * dy_doc + p.h_inv[7];
                            let uw = p.h_inv[2] * dx0 + p.h_inv[5] * dy_doc + p.h_inv[8];
                            walkers.push((idx, ux, uy, uw, p.h_inv[0] * inv_scale, p.h_inv[1] * inv_scale, p.h_inv[2] * inv_scale));
                        }
                        for px in seg_x0..seg_x1 {
                            frags.clear();
                            for wlk in walkers.iter_mut() {
                                let p = &prepared[wlk.0];
                                if let Some((z, rgba)) = p.sample_incremental_u8(wlk.1, wlk.2, wlk.3, scale) {
                                    frags.push((z, p.order, rgba, p.blend_mode));
                                }
                                wlk.1 += wlk.4;
                                wlk.2 += wlk.5;
                                wlk.3 += wlk.6;
                            }
                            if frags.is_empty() {
                                continue;
                            }
                            if frags.len() == 2 {
                                let (za, oa) = (frags[0].0, frags[0].1);
                                let (zb, ob) = (frags[1].0, frags[1].1);
                                let swap = if (za - zb).abs() > 1e-3 { za > zb } else { oa > ob };
                                if swap {
                                    frags.swap(0, 1);
                                }
                            } else if frags.len() > 2 {
                                frags.sort_by(|a, b| {
                                    if (a.0 - b.0).abs() > 1e-3 {
                                        a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)
                                    } else {
                                        a.1.cmp(&b.1)
                                    }
                                });
                            }
                            let dst = &mut canvas.pixels[row_off + px as usize];
                            for &(_, _, rgba, blend) in &frags {
                                composite_pixel_u8(dst, rgba[0], rgba[1], rgba[2], rgba[3], blend);
                            }
                        }
                    }
                }
            }
        }
        for p in prepared {
            p.pixels.recycle(&mut scaled.scratch_layers);
        }
        return;
    }
    if t.matrix3d.is_some() || t.backface_hidden {
        let m_doc = transform_doc_matrix(t);
        let bounds = effective_transform_bounds(items, t.bounds);
        paint_plane_3d(canvas, fonts, items, bounds, m_doc, t, images, scaled, scroll_x, scroll_y, scale, top, clip);
        return;
    }
    let group_opacity = t.opacity.unwrap_or(1.0).clamp(0.0, 1.0);
    if group_opacity <= 0.001 {
        return;
    }
    let own_bounds = t.bounds;
    let [m_a, m_b, m_c, m_d] = t.matrix;
    let det = m_a * m_d - m_b * m_c;
    let has_filter_ops = t.filter.as_deref().is_some_and(|o| !o.is_empty());
    let has_blur = t.filter.as_deref().is_some_and(|ops| ops.iter().any(|op| matches!(op, slop_style::FilterOp::Blur(b) if *b > 0.0)));
    let pad = 2.0 + t.filter.as_deref().map_or(0.0, |ops| filter_pad_css(ops, t.bounds[2], t.bounds[3]));
    // The box is laid out at whole device pixels first, as untransformed
    // boxes are, and transformed from there: its content and origin move
    // together, so a half turn of a box at y = 10.4 stays sharp.
    let [bx, by, bw, bh] = effective_transform_bounds(items, t.bounds);
    let device_x = (bx - scroll_x) * scale;
    let device_y = top + (by - scroll_y) * scale;
    let (snap_x, snap_y) = ((device_x.round() - device_x) / scale, (device_y.round() - device_y) / scale);
    let (bx, by) = (bx + snap_x, by + snap_y);
    let (origin_x, origin_y) = (t.origin[0] + snap_x, t.origin[1] + snap_y);
    let (w, h) = (((bw + 2.0 * pad) * scale).ceil().max(0.0) as usize, ((bh + 2.0 * pad) * scale).ceil().max(0.0) as usize);
    if det.abs() < 1e-6 {
        return; // flattened to nothing (scale(0))
    }
    // Pure 2D translation without opacity/filter/shadow/clip-path: paint
    // directly onto `canvas` with zero scratch buffer allocation or resampling.
    let pure_translate = !has_filter_ops
        && group_opacity >= 0.999
        && t.blend_mode == slop_style::BlendMode::Normal
        && t.clip_polygon.is_none()
        && t.mask.is_none()
        && (m_a - 1.0).abs() < 1e-6
        && m_b.abs() < 1e-6
        && m_c.abs() < 1e-6
        && (m_d - 1.0).abs() < 1e-6
        && !has_blended_descendant(items)
        && !items.iter().any(|i| matches!(i, DisplayItem::PushFixed));
    if !pure_translate && (w == 0 || h == 0 || w * h > 4_000_000) {
        let mut clips = vec![clip];
        return paint_list(canvas, fonts, items, images, scaled, scroll_x, scroll_y, scale, clip, &mut clips);
    }
    // Where the box's corners land on the target, to bound the work.
    let to_device = |x: f32, y: f32| ((x - scroll_x) * scale, top + (y - scroll_y) * scale);
    let (ox, oy) = to_device(origin_x, origin_y);
    let (sx0, sy0) = to_device(bx - pad, by - pad);
    let (tx_dev, ty_dev) = (t.translate[0] * scale, t.translate[1] * scale);
    let map = |x: f32, y: f32| (ox + tx_dev + m_a * (x - ox) + m_c * (y - oy), oy + ty_dev + m_b * (x - ox) + m_d * (y - oy));
    let corners = [map(sx0, sy0), map(sx0 + w as f32, sy0), map(sx0, sy0 + h as f32), map(sx0 + w as f32, sy0 + h as f32)];
    let (cx0, cy0, cw, ch) = intersect(canvas.clip(), canvas.limit());
    let (cx0, cy0, cx1, cy1) = (clip.0.max(cx0), clip.1.max(cy0), (clip.0 + clip.2).min(cx0 + cw), (clip.1 + clip.3).min(cy0 + ch));
    if cx0 >= cx1 || cy0 >= cy1 {
        return;
    }
    let x0 = (corners.iter().map(|c| c.0).fold(f32::INFINITY, f32::min).floor() as i32).max(cx0);
    let x1 = (corners.iter().map(|c| c.0).fold(f32::NEG_INFINITY, f32::max).ceil() as i32).min(cx1);
    let y0 = (corners.iter().map(|c| c.1).fold(f32::INFINITY, f32::min).floor() as i32).max(cy0);
    let y1 = (corners.iter().map(|c| c.1).fold(f32::NEG_INFINITY, f32::max).ceil() as i32).min(cy1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    if pure_translate {
        let content_rect = (0, top as i32, canvas.width as i32, canvas.height as i32 - top as i32);
        let mut clips = vec![(cx0, cy0, cx1 - cx0, cy1 - cy0)];
        canvas.set_clip(Some((cx0, cy0, cx1 - cx0, cy1 - cy0)));
        if !items.iter().any(|i| matches!(i, DisplayItem::PushSticky { .. })) {
            paint_list(canvas, fonts, items, images, scaled, scroll_x - t.translate[0], scroll_y - t.translate[1], scale, content_rect, &mut clips);
        } else {
            let shifted: Vec<DisplayItem> = items
                .iter()
                .map(|i| {
                    let mut i = i.clone();
                    i.translate(t.translate[0], t.translate[1]);
                    i
                })
                .collect();
            paint_list(canvas, fonts, &shifted, images, scaled, scroll_x, scroll_y, scale, content_rect, &mut clips);
        }
        return;
    }

    let own_backdrop_idx = own_backdrop_index(items, own_bounds);
    let identity_blit = !has_blur
        && (m_a - 1.0).abs() < 1e-6
        && m_b.abs() < 1e-6
        && m_c.abs() < 1e-6
        && (m_d - 1.0).abs() < 1e-6
        && t.blend_mode == slop_style::BlendMode::Normal;
    let has_svg_filter = t.filter.as_deref().is_some_and(|ops| ops.iter().any(|o| matches!(o, slop_style::FilterOp::SvgFilter { .. })));
    let cache_key = if identity_blit
        && scaled.in_layer == 0
        && scaled.layer_cache_rev != 0
        && own_backdrop_idx.is_none()
        && t.mask.is_none()
        && !has_svg_filter
        && w * h <= 512 * 512
        && (has_filter_ops || t.clip_polygon.is_some() || group_opacity < 0.999)
        && is_static_layer_items(items)
    {
        Some(LayerCacheKey {
            items_ptr: items.as_ptr() as usize,
            items_len: items.len(),
            w,
            h,
            scale_bits: scale.to_bits(),
        })
    } else {
        None
    };
    let dynamic_opacity = t.node.is_some();
    if let Some(key) = cache_key {
        if scaled.layer_cache.contains_key(&key) {
            let tick = scaled.next_tick();
            if let Some((t_slot, entry)) = scaled.layer_cache.get_mut(&key) {
                *t_slot = tick;
                let Some((tx0, ty0, tx1, ty1)) = entry.tight else {
                    return;
                };
                let du = (0.5 - (sx0 + tx_dev)).floor() as i32;
                let dv = (0.5 - (sy0 + ty_dev)).floor() as i32;
                let bx0 = x0.max(tx0 as i32 - du);
                let bx1 = x1.min(tx1 as i32 - du);
                let by0 = y0.max(ty0 as i32 - dv);
                let by1 = y1.min(ty1 as i32 - dv);
                if bx0 < bx1 && by0 < by1 {
                    let op_u8 = (group_opacity * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
                    if dynamic_opacity && op_u8 < 255 {
                        blit_premul_identity_alpha(canvas, &entry.pixels, w, bx0, bx1, by0, by1, du, dv, op_u8);
                    } else {
                        blit_premul_identity(canvas, &entry.pixels, w, bx0, bx1, by0, by1, du, dv);
                    }
                }
            }
            return;
        }
    }
    let can_paint_in_place = own_backdrop_idx.is_none()
        && !items.iter().any(|i| matches!(i, DisplayItem::PushSticky { .. } | DisplayItem::PushFixed));
    let shifted: Vec<DisplayItem>;
    let paint_items: &[DisplayItem];
    let (layer_sx, layer_sy): (f32, f32);
    let own_backdrop;
    if can_paint_in_place {
        shifted = Vec::new();
        paint_items = items;
        layer_sx = bx - pad - snap_x;
        layer_sy = by - pad - snap_y;
        own_backdrop = None;
    } else {
        shifted = items
            .iter()
            .map(|i| {
                let mut i = i.clone();
                i.translate(snap_x - (bx - pad), snap_y);
                i
            })
            .collect();
        paint_items = &shifted;
        layer_sx = 0.0;
        layer_sy = by - pad;
        // A single scratch canvas initialized to `VIDEO_HOLE` (`0xFF00_0000`: alpha=0,
        // premul RGB=0) tracks exact premultiplied RGB and `inv_alpha` in one pass.
        // The box's own `backdrop-filter` reads what is painted behind the layer
        // (the layer is a backdrop root only for its descendants, Filter
        // Effects 2, 3.1): that part of the target is copied into the scratch
        // canvas first, and the backdrop is filtered there, under the box's
        // content, then masked and faded with the rest of the layer.
        own_backdrop = own_backdrop_idx.and_then(|i| match &shifted[i] {
            DisplayItem::Backdrop { x, y, w, h, .. } => Some([*x, *y, *w, *h]),
            _ => None,
        }).map(|[x, y, bw_, bh_]| {
            let (u0, v0) = ((x * scale).round().max(0.0) as usize, ((y - (by - pad)) * scale).round().max(0.0) as usize);
            let (u1, v1) = ((((x + bw_) * scale).round().max(0.0) as usize).min(w), ((((y + bh_) - (by - pad)) * scale).round().max(0.0) as usize).min(h));
            let mut seed = Vec::with_capacity(u1.saturating_sub(u0) * v1.saturating_sub(v0));
            let canvas_h = (canvas.pixels.len() / canvas.width.max(1)) as i32;
            for v in v0..v1 {
                for u in u0..u1 {
                    let (dx, dy) = map(sx0 + u as f32 + 0.5, sy0 + v as f32 + 0.5);
                    let (dx, dy) = (dx.floor() as i32, dy.floor() as i32);
                    if dx >= 0 && dy >= 0 && dx < canvas.width as i32 && dy < canvas_h {
                        seed.push((v * w + u, canvas.pixels[dy as usize * canvas.width + dx as usize]));
                    }
                }
            }
            seed
        });
    }
    scaled.in_layer += 1;
    let whole = (0, 0, w as i32, h as i32);
    let mut scratch = scaled.scratch_layers.pop().unwrap_or_default();
    scratch.clear();
    scratch.resize(w * h, VIDEO_HOLE);
    let mut layer = Canvas::from_pixels(w, h, scratch);
    for &(i, p) in own_backdrop.iter().flatten() {
        layer.pixels[i] = p;
    }
    paint_list(&mut layer, fonts, paint_items, images, scaled, layer_sx, layer_sy, scale, whole, &mut vec![whole]);
    scaled.in_layer -= 1;
    // If nothing actually painted into the scratch layer, skip filter and resampling.
    if layer.pixels.iter().all(|&p| p == VIDEO_HOLE) {
        recycle_scratch_layer(&mut scaled.scratch_layers, layer.pixels);
        for item in items {
            if let DisplayItem::Image { node, .. } = item {
                scaled.place(*node, (x0, y0, x1 - x0, y1 - y0));
            }
        }
        return;
    }
    if let Some(ops) = t.filter.as_deref().filter(|o| !o.is_empty()) {
        apply_canvas_filter_chain_with_scratch(&mut layer, ops, scale, [pad * scale, pad * scale, bw * scale, bh * scale], &mut scaled.filter_scratch);
    }
    // Pictures inside show somewhere in the transformed box.
    for item in items {
        if let DisplayItem::Image { node, .. } = item {
            scaled.place(*node, (x0, y0, x1 - x0, y1 - y0));
        }
    }
    // clip-path: polygon(): its coverage in scratch pixels (the same mask
    // the GPU path uploads), applied after filters and shadows (CSS Masking
    // 1, 3: filter, clipping, masking, opacity).
    let clip_cov = t.clip_polygon.as_deref().map(|(even_odd, pts)| {
        scaled.clip_polygon_u8(w, h, *even_odd, pts, pad, pad, scale)
    });
    // mask-image (and the other mask-* properties): the coverage of the
    // mask layers in scratch pixels, applied with the clip (CSS Masking 1,
    // 7). The tiles are in page coordinates; the scratch canvas starts at
    // (bx - pad, by - pad) of the snapped box.
    let mask_cov = t.mask.as_ref().map(|m| {
        let (sx, sy) = (bx - pad - snap_x, by - pad - snap_y);
        let to_scratch = move |x: f32, y: f32| ((x - sx) * scale, (y - sy) * scale);
        crate::mask_coverage::coverage(&m.0, (0, 0, w, h), to_scratch, |item, draw| {
            if let Some((tx, ty, image, _)) = tile_image(item, images, scaled, to_scratch, scale) {
                draw(crate::mask_coverage::Tile { x: tx, y: ty, rgba: &image.rgba, w: image.width as usize, h: image.height as usize });
            }
        })
    });
    if identity_blit {
        // For identity 2D matrix, `floor(px + 0.5 - (sx0 + tx_dev)) == px + du`
        // for every integer `px`: direct integer premultiplied SrcOver blit.
        let du = (0.5 - (sx0 + tx_dev)).floor() as i32;
        let dv = (0.5 - (sy0 + ty_dev)).floor() as i32;
        let bx0 = x0.max(-du);
        let bx1 = x1.min(w as i32 - du);
        let by0 = y0.max(-dv);
        let by1 = y1.min(h as i32 - dv);
        let op_u8 = (group_opacity * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        if let Some(key) = cache_key {
            // Bake clip-path (and static group opacity for non-animated layers)
            // into `layer.pixels`. For compositor-animated layers (`t.node.is_some()`),
            // keep pixels pre-opacity so animated opacity frames reuse the cache.
            let bake_op = if dynamic_opacity { 255 } else { op_u8 };
            if clip_cov.is_some() || bake_op < 255 {
                let clip_slice = clip_cov.as_deref().map(|v| v.as_slice());
                for (i, p_ref) in layer.pixels.iter_mut().enumerate() {
                    let p = *p_ref;
                    if p == VIDEO_HOLE {
                        continue;
                    }
                    let mut cov_u8 = bake_op;
                    if let Some(cs) = clip_slice {
                        let c = cs[i] as u32;
                        if c == 0 {
                            *p_ref = VIDEO_HOLE;
                            continue;
                        }
                        if c < 255 {
                            cov_u8 = div255_u32(cov_u8 * c);
                        }
                    }
                    if cov_u8 == 0 {
                        *p_ref = VIDEO_HOLE;
                        continue;
                    }
                    if cov_u8 < 255 {
                        let sa = div255_u32((255 - (p >> 24)) * cov_u8);
                        if sa == 0 {
                            *p_ref = VIDEO_HOLE;
                        } else {
                            let s_inv = 255 - sa;
                            let sr = div255_u32(((p >> 16) & 0xff) * cov_u8);
                            let sg = div255_u32(((p >> 8) & 0xff) * cov_u8);
                            let sb = div255_u32((p & 0xff) * cov_u8);
                            *p_ref = (s_inv << 24) | (sr << 16) | (sg << 8) | sb;
                        }
                    }
                }
            }
            let tight = tight_non_hole_bounds(&layer.pixels, w, h);
            if let Some((tx0, ty0, tx1, ty1)) = tight {
                let tbx0 = bx0.max(tx0 as i32 - du);
                let tbx1 = bx1.min(tx1 as i32 - du);
                let tby0 = by0.max(ty0 as i32 - dv);
                let tby1 = by1.min(ty1 as i32 - dv);
                if tbx0 < tbx1 && tby0 < tby1 {
                    if dynamic_opacity && op_u8 < 255 {
                        blit_premul_identity_alpha(canvas, &layer.pixels, w, tbx0, tbx1, tby0, tby1, du, dv, op_u8);
                    } else {
                        blit_premul_identity(canvas, &layer.pixels, w, tbx0, tbx1, tby0, tby1, du, dv);
                    }
                }
            }
            let bytes = layer.pixels.len() * 4;
            scaled.evict_layer_cache(bytes);
            let tick = scaled.next_tick();
            let entry = CachedLayer { pixels: Arc::new(layer.pixels), tight };
            if let Some((_, old)) = scaled.layer_cache.insert(key, (tick, entry)) {
                scaled.layer_cache_bytes = scaled.layer_cache_bytes.saturating_sub(old.pixels.len() * 4);
            }
            scaled.layer_cache_bytes += bytes;
            return;
        }
        if bx0 < bx1 && by0 < by1 {
            let cw_px = canvas.width;
            if clip_cov.is_none() && mask_cov.is_none() && group_opacity >= 0.999 {
                blit_premul_identity(canvas, &layer.pixels, w, bx0, bx1, by0, by1, du, dv);
            } else if clip_cov.is_none() && mask_cov.is_none() {
                if op_u8 > 0 {
                    for py in by0..by1 {
                        let v = (py + dv) as usize;
                        let src_row = &layer.pixels[v * w + (bx0 + du) as usize..v * w + (bx1 + du) as usize];
                        let dst_row = &mut canvas.pixels[py as usize * cw_px + bx0 as usize..py as usize * cw_px + bx1 as usize];
                        for (&p, dst) in src_row.iter().zip(dst_row.iter_mut()) {
                            if p == VIDEO_HOLE {
                                continue;
                            }
                            let sa = div255_u32((255 - (p >> 24)) * op_u8);
                            if sa == 0 {
                                continue;
                            }
                            let s_inv = 255 - sa;
                            let sr = div255_u32(((p >> 16) & 0xff) * op_u8);
                            let sg = div255_u32(((p >> 8) & 0xff) * op_u8);
                            let sb = div255_u32((p & 0xff) * op_u8);
                            let d = *dst;
                            let d_inv = d >> 24;
                            let out_inv = if d_inv == 0 { 0 } else { div255_u32(d_inv * s_inv) };
                            let r = (sr + div255_u32(((d >> 16) & 0xff) * s_inv)).min(255);
                            let g = (sg + div255_u32(((d >> 8) & 0xff) * s_inv)).min(255);
                            let b = (sb + div255_u32((d & 0xff) * s_inv)).min(255);
                            *dst = (out_inv << 24) | (r << 16) | (g << 8) | b;
                        }
                    }
                }
            } else if op_u8 > 0 {
                let u_start = (bx0 + du) as usize;
                let u_end = (bx1 + du) as usize;
                for py in by0..by1 {
                    let v = (py + dv) as usize;
                    let row_off = v * w;
                    let src_row = &layer.pixels[row_off + u_start..row_off + u_end];
                    let dst_row = &mut canvas.pixels[py as usize * cw_px + bx0 as usize..py as usize * cw_px + bx1 as usize];
                    let clip_row = clip_cov.as_deref().map(|c| &c[row_off + u_start..row_off + u_end]);
                    let mask_row = mask_cov.as_deref().map(|m| &m[row_off + u_start..row_off + u_end]);
                    for (i, (&p, dst)) in src_row.iter().zip(dst_row.iter_mut()).enumerate() {
                        if p == VIDEO_HOLE {
                            continue;
                        }
                        let mut cov_u8 = op_u8;
                        if let Some(cr) = clip_row {
                            let c = cr[i] as u32;
                            if c == 0 {
                                continue;
                            }
                            if c < 255 {
                                cov_u8 = div255_u32(cov_u8 * c);
                            }
                        }
                        if let Some(mr) = mask_row {
                            let m = mr[i] as u32;
                            if m == 0 {
                                continue;
                            }
                            if m < 255 {
                                cov_u8 = div255_u32(cov_u8 * m);
                            }
                        }
                        if cov_u8 == 0 {
                            continue;
                        }
                        let sa = if cov_u8 == 255 { 255 - (p >> 24) } else { div255_u32((255 - (p >> 24)) * cov_u8) };
                        if sa == 0 {
                            continue;
                        }
                        let s_inv = 255 - sa;
                        if s_inv == 0 {
                            *dst = p;
                            continue;
                        }
                        let (sr, sg, sb) = if cov_u8 == 255 {
                            ((p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff)
                        } else {
                            (
                                div255_u32(((p >> 16) & 0xff) * cov_u8),
                                div255_u32(((p >> 8) & 0xff) * cov_u8),
                                div255_u32((p & 0xff) * cov_u8),
                            )
                        };
                        let d = *dst;
                        let d_inv = d >> 24;
                        let out_inv = if d_inv == 0 { 0 } else { div255_u32(d_inv * s_inv) };
                        let r = (sr + div255_u32(((d >> 16) & 0xff) * s_inv)).min(255);
                        let g = (sg + div255_u32(((d >> 8) & 0xff) * s_inv)).min(255);
                        let b = (sb + div255_u32((d & 0xff) * s_inv)).min(255);
                        *dst = (out_inv << 24) | (r << 16) | (g << 8) | b;
                    }
                }
            }
        }
        recycle_scratch_layer(&mut scaled.scratch_layers, layer.pixels);
        return;
    }
    let channel = |p: u32, s: u32| ((p >> s) & 0xff) as f32;
    // Premultiplied colour and coverage at a scratch pixel.
    let sample = |x: i32, y: i32| -> [f32; 4] {
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
            return [0.0; 4];
        }
        let p = layer.pixels[y as usize * w + x as usize];
        if p == VIDEO_HOLE {
            return [0.0; 4];
        }
        let alpha = (255 - (p >> 24)) as f32;
        [channel(p, 16), channel(p, 8), channel(p, 0), alpha]
    };
    let (ia, ib, ic, id) = (m_d / det, -m_b / det, -m_c / det, m_a / det);
    let axis_aligned = !has_blur && m_b.abs() < 1e-6 && m_c.abs() < 1e-6;
    for py in y0..y1 {
        for px in x0..x1 {
            // The scratch position this target pixel's centre comes from.
            let (dx, dy) = (px as f32 + 0.5 - ox - tx_dev, py as f32 + 0.5 - oy - ty_dev);
            let (u_raw, v_raw) = (ox + ia * dx + ic * dy - sx0, oy + ib * dx + id * dy - sy0);
            let (u, v) = (u_raw - 0.5, v_raw - 0.5);
            let mut acc = if axis_aligned {
                sample(u_raw.floor() as i32, v_raw.floor() as i32)
            } else {
                let (u0, v0) = (u.floor(), v.floor());
                let (fu, fv) = (u - u0, v - v0);
                let (u0, v0) = (u0 as i32, v0 as i32);
                let mut acc = [0.0f32; 4];
                for (sx, sy, wgt) in [(u0, v0, (1.0 - fu) * (1.0 - fv)), (u0 + 1, v0, fu * (1.0 - fv)), (u0, v0 + 1, (1.0 - fu) * fv), (u0 + 1, v0 + 1, fu * fv)] {
                    if wgt > 0.0 {
                        let s = sample(sx, sy);
                        for k in 0..4 {
                            acc[k] += s[k] * wgt;
                        }
                    }
                }
                acc
            };
            let mut a = acc[3] / 255.0;
            let mut cover = match &clip_cov {
                Some(cov) => {
                    let (cu, cv) = (u.round() as i32, v.round() as i32);
                    if cu < 0 || cv < 0 || cu >= w as i32 || cv >= h as i32 { 0.0 } else { cov[cv as usize * w + cu as usize] as f32 / 255.0 }
                }
                None => 1.0,
            };
            if let Some(cov) = &mask_cov {
                let (cu, cv) = (u_raw.floor() as i32, v_raw.floor() as i32);
                cover *= if cu < 0 || cv < 0 || cu >= w as i32 || cv >= h as i32 { 0.0 } else { cov[cv as usize * w + cu as usize] as f32 / 255.0 };
            }
            if cover <= 0.0 {
                continue;
            }
            if cover < 1.0 {
                for c in &mut acc {
                    *c *= cover;
                }
                a *= cover;
            }
            if a <= 0.002 {
                continue;
            }
            if group_opacity < 1.0 {
                acc[0] *= group_opacity;
                acc[1] *= group_opacity;
                acc[2] *= group_opacity;
                a *= group_opacity;
            }
            let dst = &mut canvas.pixels[py as usize * canvas.width + px as usize];
            composite_pixel(dst, acc[0], acc[1], acc[2], a, t.blend_mode);
        }
    }
    recycle_scratch_layer(&mut scaled.scratch_layers, layer.pixels);
}

/// Where a layer's own `backdrop-filter` is in its items: a `Backdrop`
/// item on the layer's border box `bounds`, before anything else the layer
/// paints (its box's shadows aside).
fn own_backdrop_index(items: &[DisplayItem], bounds: [f32; 4]) -> Option<usize> {
    for (i, item) in items.iter().enumerate() {
        match item {
            DisplayItem::Backdrop { x, y, w, .. } => {
                let same = (x - bounds[0]).abs() < 0.5 && (y - bounds[1]).abs() < 0.5 && (w - bounds[2]).abs() < 0.5;
                return same.then_some(i);
            }
            DisplayItem::Shadow { .. } | DisplayItem::PushClip { .. } | DisplayItem::PopClip | DisplayItem::LayerContent => {}
            _ => return None,
        }
    }
    None
}

/// CSS-pixel padding needed around a `(bw, bh)` box to contain the spread of
/// all operations in an ordered filter chain.
pub(crate) fn filter_pad_css(ops: &[slop_style::FilterOp], bw: f32, bh: f32) -> f32 {
    let mut pad = 0.0f32;
    for op in ops {
        match *op {
            slop_style::FilterOp::Blur(b) => pad += (b.clamp(0.0, 64.0) * 3.0).ceil(),
            slop_style::FilterOp::DropShadow { x, y, blur, .. } => {
                // CSS drop-shadow uses stdDeviation = blur / 2, so 3 * sigma = 1.5 * blur.
                pad += (x.abs().max(y.abs()) + (blur.clamp(0.0, 64.0) * 1.5).ceil() + 2.0).ceil();
            }
            slop_style::FilterOp::SvgFilter { .. } => {
                pad = pad.max((bw.max(bh) * 0.25 + 16.0).ceil());
            }
            _ => {}
        }
    }
    pad.min(128.0)
}

/// Apply an ordered CSS filter chain in place on a `VIDEO_HOLE`-encoded `Canvas`
/// (top byte = `255 - alpha`, RGB = premultiplied 8-bit).
#[cfg(test)]
fn apply_canvas_filter_chain(layer: &mut Canvas, ops: &[slop_style::FilterOp], scale: f32, elem_box_px: [f32; 4]) {
    let mut scratch = FilterScratch::default();
    apply_canvas_filter_chain_with_scratch(layer, ops, scale, elem_box_px, &mut scratch);
}

fn blur_alpha_u16_box(buf: &mut [u16], tmp: &mut Vec<u16>, sums: &mut Vec<u32>, w: usize, h: usize, sigma: f32) {
    if w == 0 || h == 0 || sigma <= 0.01 {
        return;
    }
    let ideal = (12.0 * sigma * sigma / 3.0 + 1.0).sqrt();
    let r = (((ideal - 1.0) / 2.0).round() as usize).clamp(1, 96);
    let n = (2 * r + 1) as u64;
    let recip = ((1u64 << 24) + (n >> 1)) / n;
    tmp.clear();
    tmp.resize(w * h, 0);
    sums.clear();
    sums.resize(w, 0);
    let x_mid_start = r.min(w);
    let x_mid_end = w.saturating_sub(r + 1).max(x_mid_start);
    for _ in 0..3 {
        for y in 0..h {
            let srow = &buf[y * w..(y + 1) * w];
            let drow = &mut tmp[y * w..(y + 1) * w];
            let mut sum = 0u32;
            let init_end = (r + 1).min(w);
            for &v in &srow[..init_end] {
                sum += v as u32;
            }
            for x in 0..x_mid_start {
                drow[x] = (((sum as u64) * recip + (1 << 23)) >> 24) as u16;
                let add_x = x + r + 1;
                if add_x < w {
                    sum += srow[add_x] as u32;
                }
            }
            for x in x_mid_start..x_mid_end {
                drow[x] = (((sum as u64) * recip + (1 << 23)) >> 24) as u16;
                sum = sum + srow[x + r + 1] as u32 - srow[x - r] as u32;
            }
            for x in x_mid_end..w {
                drow[x] = (((sum as u64) * recip + (1 << 23)) >> 24) as u16;
                let add_x = x + r + 1;
                if add_x < w {
                    sum += srow[add_x] as u32;
                }
                if x >= r {
                    sum -= srow[x - r] as u32;
                }
            }
        }
        sums.fill(0);
        let init_end = (r + 1).min(h);
        for k in 0..init_end {
            let rk = &tmp[k * w..(k + 1) * w];
            for (s, &v) in sums.iter_mut().zip(rk.iter()) {
                *s += v as u32;
            }
        }
        for y in 0..h {
            let drow = &mut buf[y * w..(y + 1) * w];
            for (d, &s) in drow.iter_mut().zip(sums.iter()) {
                *d = (((s as u64) * recip + (1 << 23)) >> 24) as u16;
            }
            let add_y = y + r + 1;
            if add_y < h {
                let arow = &tmp[add_y * w..(add_y + 1) * w];
                for (s, &v) in sums.iter_mut().zip(arow.iter()) {
                    *s += v as u32;
                }
            }
            if y >= r {
                let srow = &tmp[(y - r) * w..(y - r + 1) * w];
                for (s, &v) in sums.iter_mut().zip(srow.iter()) {
                    *s -= v as u32;
                }
            }
        }
    }
}

fn blur_alpha_u16(scratch: &mut FilterScratch, w: usize, h: usize, sigma: f32) {
    if w == 0 || h == 0 || sigma <= 0.01 {
        return;
    }
    if sigma >= 1.5 {
        let step: usize = if sigma >= 10.0 && w >= 64 && h >= 64 {
            4
        } else if sigma >= 4.0 && w >= 32 && h >= 32 {
            2
        } else {
            1
        };
        if step == 1 {
            blur_alpha_u16_box(&mut scratch.a, &mut scratch.b, &mut scratch.sums, w, h, sigma);
            return;
        }
        let sw = w.div_ceil(step);
        let sh = h.div_ceil(step);
        scratch.small.clear();
        scratch.small.resize(sw * sh, 0);
        if step == 2 {
            for sy in 0..sh {
                let py0 = sy * 2;
                let py1 = (py0 + 2).min(h);
                let r0 = &scratch.a[py0 * w..(py0 + 1) * w];
                let drow = &mut scratch.small[sy * sw..(sy + 1) * sw];
                if py1 == py0 + 2 {
                    let r1 = &scratch.a[(py0 + 1) * w..(py0 + 2) * w];
                    let full_sx = w / 2;
                    for sx in 0..full_sx {
                        let px = sx * 2;
                        drow[sx] = ((r0[px] as u32 + r0[px + 1] as u32 + r1[px] as u32 + r1[px + 1] as u32 + 2) >> 2) as u16;
                    }
                    if full_sx < sw {
                        let px = full_sx * 2;
                        drow[full_sx] = ((r0[px] as u32 + r1[px] as u32 + 1) >> 1) as u16;
                    }
                } else {
                    let full_sx = w / 2;
                    for sx in 0..full_sx {
                        let px = sx * 2;
                        drow[sx] = ((r0[px] as u32 + r0[px + 1] as u32 + 1) >> 1) as u16;
                    }
                    if full_sx < sw {
                        drow[full_sx] = r0[full_sx * 2];
                    }
                }
            }
        } else {
            let full_sx = w / 4;
            for sy in 0..sh {
                let py0 = sy * 4;
                let py1 = (py0 + 4).min(h);
                let drow = &mut scratch.small[sy * sw..(sy + 1) * sw];
                if py1 == py0 + 4 {
                    let r0 = &scratch.a[py0 * w..(py0 + 1) * w];
                    let r1 = &scratch.a[(py0 + 1) * w..(py0 + 2) * w];
                    let r2 = &scratch.a[(py0 + 2) * w..(py0 + 3) * w];
                    let r3 = &scratch.a[(py0 + 3) * w..(py0 + 4) * w];
                    for sx in 0..full_sx {
                        let px = sx * 4;
                        let sum = r0[px] as u32 + r0[px + 1] as u32 + r0[px + 2] as u32 + r0[px + 3] as u32
                            + r1[px] as u32 + r1[px + 1] as u32 + r1[px + 2] as u32 + r1[px + 3] as u32
                            + r2[px] as u32 + r2[px + 1] as u32 + r2[px + 2] as u32 + r2[px + 3] as u32
                            + r3[px] as u32 + r3[px + 1] as u32 + r3[px + 2] as u32 + r3[px + 3] as u32;
                        drow[sx] = ((sum + 8) >> 4) as u16;
                    }
                    if full_sx < sw {
                        let px0 = full_sx * 4;
                        let mut sum = 0u32;
                        for row in [r0, r1, r2, r3] {
                            for &v in &row[px0..w] {
                                sum += v as u32;
                            }
                        }
                        let cnt = (4 * (w - px0)) as u32;
                        drow[full_sx] = ((sum + (cnt >> 1)) / cnt) as u16;
                    }
                } else {
                    let bh = py1 - py0;
                    for sx in 0..sw {
                        let px0 = sx * 4;
                        let px1 = (px0 + 4).min(w);
                        let mut sum = 0u32;
                        for py in py0..py1 {
                            for &v in &scratch.a[py * w + px0..py * w + px1] {
                                sum += v as u32;
                            }
                        }
                        let cnt = (bh * (px1 - px0)) as u32;
                        drow[sx] = ((sum + (cnt >> 1)) / cnt) as u16;
                    }
                }
            }
        }
        blur_alpha_u16_box(&mut scratch.small, &mut scratch.b, &mut scratch.sums, sw, sh, sigma / step as f32);
        let inv_step = 1.0 / step as f32;
        let max_u = (sw - 1) as f32;
        let max_v = (sh - 1) as f32;
        scratch.xs.clear();
        scratch.xs.extend((0..w).map(|px| {
            let u = ((px as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_u);
            let u0 = u.floor() as usize;
            let u1 = (u0 + 1).min(sw - 1);
            (u0, u1, ((u - u0 as f32) * 256.0 + 0.5) as u32)
        }));
        for py in 0..h {
            let v = ((py as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_v);
            let v0 = v.floor() as usize;
            let v1 = (v0 + 1).min(sh - 1);
            let wv = ((v - v0 as f32) * 256.0 + 0.5) as u32;
            let iv = 256 - wv;
            let r0 = &scratch.small[v0 * sw..(v0 + 1) * sw];
            let r1 = &scratch.small[v1 * sw..(v1 + 1) * sw];
            let dst = &mut scratch.a[py * w..(py + 1) * w];
            for (&(u0, u1, wu), out) in scratch.xs.iter().zip(dst.iter_mut()) {
                let iu = 256 - wu;
                let top = r0[u0] as u32 * iu + r0[u1] as u32 * wu;
                let bot = r1[u0] as u32 * iu + r1[u1] as u32 * wu;
                *out = ((top * iv + bot * wv + 32768) >> 16) as u16;
            }
        }
        return;
    }
    let k = gaussian_kernel_1d(sigma);
    let r = (k.len() / 2) as i32;
    let kw: Vec<u32> = k.iter().map(|&wt| (wt * 65536.0 + 0.5) as u32).collect();
    scratch.b.clear();
    scratch.b.resize(w * h, 0);
    for y in 0..h {
        let srow = &scratch.a[y * w..(y + 1) * w];
        let drow = &mut scratch.b[y * w..(y + 1) * w];
        for x in 0..w {
            let mut acc = 0u32;
            for (ki, &wt) in kw.iter().enumerate() {
                let sx = x as i32 + ki as i32 - r;
                if sx >= 0 && sx < w as i32 {
                    acc += srow[sx as usize] as u32 * wt;
                }
            }
            drow[x] = ((acc + 32768) >> 16) as u16;
        }
    }
    for y in 0..h {
        let drow = &mut scratch.a[y * w..(y + 1) * w];
        scratch.sums.clear();
        scratch.sums.resize(w, 0);
        for (ki, &wt) in kw.iter().enumerate() {
            let sy = y as i32 + ki as i32 - r;
            if sy >= 0 && sy < h as i32 {
                let srow = &scratch.b[sy as usize * w..(sy as usize + 1) * w];
                for (acc, &v) in scratch.sums.iter_mut().zip(srow.iter()) {
                    *acc += v as u32 * wt;
                }
            }
        }
        for (d, &acc) in drow.iter_mut().zip(scratch.sums.iter()) {
            *d = ((acc + 32768) >> 16) as u16;
        }
    }
}

fn apply_canvas_filter_chain_with_scratch(
    layer: &mut Canvas,
    ops: &[slop_style::FilterOp],
    scale: f32,
    elem_box_px: [f32; 4],
    scratch: &mut FilterScratch,
) {
    let w = layer.width;
    let h = layer.pixels.len() / w.max(1);
    if w == 0 || h == 0 || ops.is_empty() {
        return;
    }
    // Fast path for pure `drop-shadow(...)` filter chains: work directly on
    // tight non-VIDEO_HOLE ROI using reusable 15-bit fixed-point `u16` alpha
    // buffers, integer box blur, and LUT-accelerated dst-over compositing.
    if ops.iter().all(|op| matches!(op, slop_style::FilterOp::DropShadow { .. })) {
        for op in ops {
            let slop_style::FilterOp::DropShadow { x, y, blur, color } = *op else { continue };
            if color.a == 0 {
                continue;
            }
            // Locate tight non-VIDEO_HOLE bounding box in `layer.pixels`.
            let Some((ax0, ay0, ax1, ay1)) = tight_non_hole_bounds(&layer.pixels, w, h) else {
                continue;
            };
            let sigma = blur.clamp(0.0, 64.0) * 0.5 * scale;
            let blur_pad = if sigma > 0.01 { (sigma * 3.0).ceil() as usize + 2 } else { 0 };
            let rx0 = ax0.saturating_sub(blur_pad);
            let ry0 = ay0.saturating_sub(blur_pad);
            let rx1 = (ax1 + blur_pad).min(w);
            let ry1 = (ay1 + blur_pad).min(h);
            let rw = rx1 - rx0;
            let rh = ry1 - ry0;
            scratch.a.clear();
            scratch.a.resize(rw * rh, 0);
            for py in ay0..ay1 {
                let srow = &layer.pixels[py * w + ax0..py * w + ax1];
                let drow = &mut scratch.a[(py - ry0) * rw + (ax0 - rx0)..(py - ry0) * rw + (ax1 - rx0)];
                for (&p, dst) in srow.iter().zip(drow.iter_mut()) {
                    if p != VIDEO_HOLE {
                        *dst = ((255 - (p >> 24)) as u16) << 7;
                    }
                }
            }
            if sigma > 0.01 {
                blur_alpha_u16(scratch, rw, rh, sigma);
            }
            let dx = (x * scale).round() as i32;
            let dy = (y * scale).round() as i32;
            let scol_a = color.a as u32;
            let (sr_u, sg_u, sb_u) = (color.r as u32, color.g as u32, color.b as u32);
            // Precompute exact destination pixels for `VIDEO_HOLE`, plus alpha-scale
            // and premultiplied shadow RGB LUTs so semi-transparent pixels (e.g.
            // overlapping `box-shadow` halos) avoid per-channel `div255_u32` calls.
            let mut hole_lut = [VIDEO_HOLE; 256];
            let mut alpha_scale_lut = [0u8; 256];
            let mut premul_rgb_lut = [0u32; 256];
            for eff_u8 in 1..256u32 {
                let out_r = div255_u32(sr_u * eff_u8).min(eff_u8);
                let out_g = div255_u32(sg_u * eff_u8).min(eff_u8);
                let out_b = div255_u32(sb_u * eff_u8).min(eff_u8);
                premul_rgb_lut[eff_u8 as usize] = (out_r << 16) | (out_g << 8) | out_b;
            }
            for a_u8 in 1..256u32 {
                let eff_u8 = div255_u32(a_u8 * scol_a);
                alpha_scale_lut[a_u8 as usize] = eff_u8 as u8;
                if eff_u8 > 0 {
                    hole_lut[a_u8 as usize] = ((255 - eff_u8) << 24) | premul_rgb_lut[eff_u8 as usize];
                }
            }
            #[inline(always)]
            fn blend_dst_over_semitransparent(p: u32, da_inv: u32, a_u8: usize, alpha_scale_lut: &[u8; 256], premul_rgb_lut: &[u32; 256]) -> u32 {
                let sa_col = alpha_scale_lut[a_u8] as u32;
                let eff_u8 = div255_u32(sa_col * da_inv);
                if eff_u8 == 0 {
                    return p;
                }
                let fg_a = 255 - da_inv;
                let out_a = (fg_a + eff_u8).min(255);
                let sh_rgb = premul_rgb_lut[eff_u8 as usize];
                if (p & 0x00ff_ffff) == 0 {
                    return ((255 - out_a) << 24) | sh_rgb;
                }
                let out_r = (((p >> 16) & 0xff) + ((sh_rgb >> 16) & 0xff)).min(out_a);
                let out_g = (((p >> 8) & 0xff) + ((sh_rgb >> 8) & 0xff)).min(out_a);
                let out_b = ((p & 0xff) + (sh_rgb & 0xff)).min(out_a);
                ((255 - out_a) << 24) | (out_r << 16) | (out_g << 8) | out_b
            }
            let dst_y0 = (ry0 as i32 + dy).clamp(0, h as i32) as usize;
            let dst_y1 = (ry1 as i32 + dy).clamp(0, h as i32) as usize;
            let dst_x0 = (rx0 as i32 + dx).clamp(0, w as i32) as usize;
            let dst_x1 = (rx1 as i32 + dx).clamp(0, w as i32) as usize;
            if dst_y0 >= dst_y1 || dst_x0 >= dst_x1 {
                continue;
            }
            let sx_start = (dst_x0 as i32 - dx - rx0 as i32) as usize;
            let span = dst_x1 - dst_x0;
            for py in dst_y0..dst_y1 {
                let sy = (py as i32 - dy - ry0 as i32) as usize;
                let srow = &scratch.a[sy * rw + sx_start..sy * rw + sx_start + span];
                let drow = &mut layer.pixels[py * w + dst_x0..py * w + dst_x1];
                let mut i = 0;
                while i + 4 <= span {
                    let p0 = drow[i];
                    let p1 = drow[i + 1];
                    let p2 = drow[i + 2];
                    let p3 = drow[i + 3];
                    // Fully opaque card interior: drop-shadow sits behind it, so skip all 4.
                    if ((p0 | p1 | p2 | p3) >> 24) == 0 {
                        i += 4;
                        continue;
                    }
                    let v0 = srow[i];
                    let v1 = srow[i + 1];
                    let v2 = srow[i + 2];
                    let v3 = srow[i + 3];
                    if v0 < 64 && v1 < 64 && v2 < 64 && v3 < 64 {
                        i += 4;
                        continue;
                    }
                    if p0 == VIDEO_HOLE && p1 == VIDEO_HOLE && p2 == VIDEO_HOLE && p3 == VIDEO_HOLE {
                        if v0 >= 64 {
                            drow[i] = hole_lut[((v0 as u32 + 64) >> 7).min(255) as usize];
                        }
                        if v1 >= 64 {
                            drow[i + 1] = hole_lut[((v1 as u32 + 64) >> 7).min(255) as usize];
                        }
                        if v2 >= 64 {
                            drow[i + 2] = hole_lut[((v2 as u32 + 64) >> 7).min(255) as usize];
                        }
                        if v3 >= 64 {
                            drow[i + 3] = hole_lut[((v3 as u32 + 64) >> 7).min(255) as usize];
                        }
                        i += 4;
                        continue;
                    }
                    for k in 0..4 {
                        let v_src = srow[i + k];
                        if v_src < 64 {
                            continue;
                        }
                        let p = drow[i + k];
                        let da_inv = p >> 24;
                        if da_inv == 0 {
                            continue;
                        }
                        let a_u8 = ((v_src as u32 + 64) >> 7).min(255) as usize;
                        if p == VIDEO_HOLE {
                            drow[i + k] = hole_lut[a_u8];
                        } else {
                            drow[i + k] = blend_dst_over_semitransparent(p, da_inv, a_u8, &alpha_scale_lut, &premul_rgb_lut);
                        }
                    }
                    i += 4;
                }
                while i < span {
                    let v_src = srow[i];
                    if v_src >= 64 {
                        let p = drow[i];
                        let da_inv = p >> 24;
                        if da_inv != 0 {
                            let a_u8 = ((v_src as u32 + 64) >> 7).min(255) as usize;
                            if p == VIDEO_HOLE {
                                drow[i] = hole_lut[a_u8];
                            } else {
                                drow[i] = blend_dst_over_semitransparent(p, da_inv, a_u8, &alpha_scale_lut, &premul_rgb_lut);
                            }
                        }
                    }
                    i += 1;
                }
            }
        }
        return;
    }
    let mut buf: Vec<[f32; 4]> = layer
        .pixels
        .iter()
        .map(|&p| {
            if p == VIDEO_HOLE {
                [0.0; 4]
            } else {
                let a = (255 - (p >> 24)) as f32 / 255.0;
                [
                    ((p >> 16) & 0xff) as f32 / 255.0,
                    ((p >> 8) & 0xff) as f32 / 255.0,
                    (p & 0xff) as f32 / 255.0,
                    a,
                ]
            }
        })
        .collect();
    apply_filter_chain(&mut buf, w, h, ops, scale, elem_box_px, false);
    for (dst, s) in layer.pixels.iter_mut().zip(buf.iter()) {
        let a = s[3].clamp(0.0, 1.0);
        let a_u8 = (a * 255.0).round().clamp(0.0, 255.0) as u32;
        if a_u8 == 0 {
            *dst = VIDEO_HOLE;
        } else {
            let top = (255 - a_u8) << 24;
            let r = (s[0].clamp(0.0, 1.0) * 255.0).round().min(a_u8 as f32) as u32;
            let g = (s[1].clamp(0.0, 1.0) * 255.0).round().min(a_u8 as f32) as u32;
            let b = (s[2].clamp(0.0, 1.0) * 255.0).round().min(a_u8 as f32) as u32;
            *dst = top | (r << 16) | (g << 8) | b;
        }
    }
}

/// Execute an ordered list of [`slop_style::FilterOp`]s on a premultiplied RGBA
/// `0.0..=1.0` buffer of dimensions `w x h`.
pub(crate) fn apply_filter_chain(
    buf: &mut Vec<[f32; 4]>,
    w: usize,
    h: usize,
    ops: &[slop_style::FilterOp],
    scale: f32,
    elem_box_px: [f32; 4],
    edge_clamp: bool,
) {
    if w == 0 || h == 0 || buf.len() != w * h {
        return;
    }
    for op in ops {
        if let Some((mat, op_alpha)) = op.color_matrix() {
            let is_identity = mat == slop_style::FilterOp::IDENTITY_MATRIX;
            if is_identity && (op_alpha - 1.0).abs() < 1e-6 {
                continue;
            }
            for px in buf.iter_mut() {
                let pa = px[3];
                if pa <= 1e-6 {
                    *px = [0.0; 4];
                    continue;
                }
                let na = (pa * op_alpha).clamp(0.0, 1.0);
                if is_identity {
                    px[0] *= op_alpha;
                    px[1] *= op_alpha;
                    px[2] *= op_alpha;
                    px[3] = na;
                } else {
                    let r = (px[0] / pa).clamp(0.0, 1.0);
                    let g = (px[1] / pa).clamp(0.0, 1.0);
                    let b = (px[2] / pa).clamp(0.0, 1.0);
                    let nr = (mat[0] * r + mat[1] * g + mat[2] * b + mat[3]).clamp(0.0, 1.0);
                    let ng = (mat[4] * r + mat[5] * g + mat[6] * b + mat[7]).clamp(0.0, 1.0);
                    let nb = (mat[8] * r + mat[9] * g + mat[10] * b + mat[11]).clamp(0.0, 1.0);
                    *px = [nr * na, ng * na, nb * na, na];
                }
            }
        } else {
            match op {
                slop_style::FilterOp::Blur(b) => {
                    let sigma = b.clamp(0.0, 64.0) * scale;
                    if sigma > 0.01 {
                        blur_rgba_f32(buf, w, h, sigma, edge_clamp);
                    }
                }
                slop_style::FilterOp::DropShadow { x, y, blur, color } => {
                    if color.a == 0 {
                        continue;
                    }
                    let mut sa: Vec<f32> = buf.iter().map(|p| p[3]).collect();
                    // CSS drop-shadow blur radius corresponds to stdDeviation = blur / 2.
                    let sigma = blur.clamp(0.0, 64.0) * 0.5 * scale;
                    if sigma > 0.01 {
                        blur_alpha_f32(&mut sa, w, h, sigma);
                    }
                    let dx = (x * scale).round() as i32;
                    let dy = (y * scale).round() as i32;
                    let (sr, sg, sb, scol_a) = (
                        color.r as f32 / 255.0,
                        color.g as f32 / 255.0,
                        color.b as f32 / 255.0,
                        color.a as f32 / 255.0,
                    );
                    for py in 0..h {
                        let sy = py as i32 - dy;
                        for px in 0..w {
                            let sx = px as i32 - dx;
                            if sx < 0 || sy < 0 || sx >= w as i32 || sy >= h as i32 {
                                continue;
                            }
                            let sha = sa[sy as usize * w + sx as usize] * scol_a;
                            if sha <= 1e-5 {
                                continue;
                            }
                            let s = &mut buf[py * w + px];
                            let inv = 1.0 - s[3].clamp(0.0, 1.0);
                            s[0] = (s[0] + sr * sha * inv).clamp(0.0, 1.0);
                            s[1] = (s[1] + sg * sha * inv).clamp(0.0, 1.0);
                            s[2] = (s[2] + sb * sha * inv).clamp(0.0, 1.0);
                            s[3] = (s[3] + sha * inv).clamp(0.0, 1.0);
                        }
                    }
                }
                slop_style::FilterOp::SvgFilter { id, xml } => {
                    apply_svg_filter_f32(buf, w, h, id, xml, scale, elem_box_px);
                }
                _ => {}
            }
        }
    }
}

fn gaussian_kernel_1d(sigma: f32) -> Vec<f32> {
    let radius = (sigma * 3.0).ceil().clamp(1.0, 96.0) as usize;
    let mut k = Vec::with_capacity(radius * 2 + 1);
    let denom = 2.0 * sigma * sigma;
    let mut sum = 0.0f32;
    for i in -(radius as i32)..=(radius as i32) {
        let v = (-((i * i) as f32) / denom).exp();
        k.push(v);
        sum += v;
    }
    let inv = 1.0 / sum.max(1e-6);
    for v in &mut k {
        *v *= inv;
    }
    k
}

fn blur_rgba_f32_box(buf: &mut [[f32; 4]], w: usize, h: usize, sigma: f32, edge_clamp: bool) {
    if w == 0 || h == 0 || sigma <= 0.01 {
        return;
    }
    let ideal = (12.0 * sigma * sigma / 3.0 + 1.0).sqrt();
    let r = (((ideal - 1.0) / 2.0).round() as usize).clamp(1, 128);
    let inv = 1.0 / (2 * r + 1) as f32;
    let mut tmp = vec![[0.0f32; 4]; w * h];
    let mut sums = vec![[0.0f32; 4]; w];
    for _ in 0..3 {
        // Horizontal pass (row-major).
        for y in 0..h {
            let srow = &buf[y * w..(y + 1) * w];
            let drow = &mut tmp[y * w..(y + 1) * w];
            let mut sum = [0.0f32; 4];
            if edge_clamp {
                let p0 = srow[0];
                let rep = (r + 1) as f32;
                for c in 0..4 {
                    sum[c] = p0[c] * rep;
                }
                for k in 1..=r {
                    let p = srow[k.min(w - 1)];
                    for c in 0..4 {
                        sum[c] += p[c];
                    }
                }
                for x in 0..w {
                    drow[x] = [sum[0] * inv, sum[1] * inv, sum[2] * inv, sum[3] * inv];
                    let add = srow[(x + r + 1).min(w - 1)];
                    let sub = srow[x.saturating_sub(r)];
                    for c in 0..4 {
                        sum[c] += add[c] - sub[c];
                    }
                }
            } else {
                let init_end = (r + 1).min(w);
                for &p in &srow[..init_end] {
                    for c in 0..4 {
                        sum[c] += p[c];
                    }
                }
                for x in 0..w {
                    drow[x] = [sum[0] * inv, sum[1] * inv, sum[2] * inv, sum[3] * inv];
                    let add_x = x + r + 1;
                    if add_x < w {
                        let p = srow[add_x];
                        for c in 0..4 {
                            sum[c] += p[c];
                        }
                    }
                    if x >= r {
                        let p = srow[x - r];
                        for c in 0..4 {
                            sum[c] -= p[c];
                        }
                    }
                }
            }
        }
        // Vertical pass (row-major with per-column running sums for L1 locality).
        if edge_clamp {
            let rep = (r + 1) as f32;
            let row0 = &tmp[..w];
            for x in 0..w {
                let p0 = row0[x];
                sums[x] = [p0[0] * rep, p0[1] * rep, p0[2] * rep, p0[3] * rep];
            }
            for k in 1..=r {
                let rk = &tmp[k.min(h - 1) * w..(k.min(h - 1) + 1) * w];
                for (s, &p) in sums.iter_mut().zip(rk.iter()) {
                    for c in 0..4 {
                        s[c] += p[c];
                    }
                }
            }
            for y in 0..h {
                let drow = &mut buf[y * w..(y + 1) * w];
                for (d, s) in drow.iter_mut().zip(sums.iter()) {
                    *d = [s[0] * inv, s[1] * inv, s[2] * inv, s[3] * inv];
                }
                let add_y = (y + r + 1).min(h - 1);
                let sub_y = y.saturating_sub(r);
                if add_y != sub_y {
                    let arow = &tmp[add_y * w..(add_y + 1) * w];
                    let srow = &tmp[sub_y * w..(sub_y + 1) * w];
                    for ((s, &a), &sub) in sums.iter_mut().zip(arow.iter()).zip(srow.iter()) {
                        for c in 0..4 {
                            s[c] += a[c] - sub[c];
                        }
                    }
                }
            }
        } else {
            sums.fill([0.0; 4]);
            let init_end = (r + 1).min(h);
            for k in 0..init_end {
                let rk = &tmp[k * w..(k + 1) * w];
                for (s, &p) in sums.iter_mut().zip(rk.iter()) {
                    for c in 0..4 {
                        s[c] += p[c];
                    }
                }
            }
            for y in 0..h {
                let drow = &mut buf[y * w..(y + 1) * w];
                for (d, s) in drow.iter_mut().zip(sums.iter()) {
                    *d = [s[0] * inv, s[1] * inv, s[2] * inv, s[3] * inv];
                }
                let add_y = y + r + 1;
                if add_y < h {
                    let arow = &tmp[add_y * w..(add_y + 1) * w];
                    for (s, &a) in sums.iter_mut().zip(arow.iter()) {
                        for c in 0..4 {
                            s[c] += a[c];
                        }
                    }
                }
                if y >= r {
                    let srow = &tmp[(y - r) * w..(y - r + 1) * w];
                    for (s, &sub) in sums.iter_mut().zip(srow.iter()) {
                        for c in 0..4 {
                            s[c] -= sub[c];
                        }
                    }
                }
            }
        }
    }
}

fn blur_rgba_f32(buf: &mut Vec<[f32; 4]>, w: usize, h: usize, sigma: f32, edge_clamp: bool) {
    if w == 0 || h == 0 || sigma <= 0.01 {
        return;
    }
    // O(1)-per-pixel 3-pass box blur (W3C Filter Effects §9.15) with 2x/4x
    // box-downsampling for large sigmas (Gaussian blurs are band-limited).
    if sigma >= 1.5 {
        let step: usize = if sigma >= 10.0 && w >= 16 && h >= 16 {
            4
        } else if sigma >= 4.0 && w >= 8 && h >= 8 {
            2
        } else {
            1
        };
        if step == 1 {
            blur_rgba_f32_box(buf, w, h, sigma, edge_clamp);
            return;
        }
        let sw = w.div_ceil(step);
        let sh = h.div_ceil(step);
        let mut small = vec![[0.0f32; 4]; sw * sh];
        for sy in 0..sh {
            let py0 = sy * step;
            let py1 = (py0 + step).min(h);
            let bh = py1 - py0;
            for sx in 0..sw {
                let px0 = sx * step;
                let px1 = (px0 + step).min(w);
                let inv_cnt = 1.0 / (bh * (px1 - px0)) as f32;
                let mut sum = [0.0f32; 4];
                for py in py0..py1 {
                    for &p in &buf[py * w + px0..py * w + px1] {
                        for c in 0..4 {
                            sum[c] += p[c];
                        }
                    }
                }
                small[sy * sw + sx] = [sum[0] * inv_cnt, sum[1] * inv_cnt, sum[2] * inv_cnt, sum[3] * inv_cnt];
            }
        }
        blur_rgba_f32_box(&mut small, sw, sh, sigma / step as f32, edge_clamp);
        let inv_step = 1.0 / step as f32;
        let max_u = (sw - 1) as f32;
        let max_v = (sh - 1) as f32;
        let xs: Vec<(usize, usize, f32)> = (0..w)
            .map(|px| {
                let u = ((px as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_u);
                let u0 = u.floor() as usize;
                let u1 = (u0 + 1).min(sw - 1);
                (u0, u1, u - u0 as f32)
            })
            .collect();
        for py in 0..h {
            let v = ((py as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_v);
            let v0 = v.floor() as usize;
            let v1 = (v0 + 1).min(sh - 1);
            let wv = v - v0 as f32;
            let iv = 1.0 - wv;
            let r0 = &small[v0 * sw..(v0 + 1) * sw];
            let r1 = &small[v1 * sw..(v1 + 1) * sw];
            let dst = &mut buf[py * w..(py + 1) * w];
            for (&(u0, u1, wu), out) in xs.iter().zip(dst.iter_mut()) {
                let iu = 1.0 - wu;
                let (w00, w10, w01, w11) = (iu * iv, wu * iv, iu * wv, wu * wv);
                let (p00, p10, p01, p11) = (r0[u0], r0[u1], r1[u0], r1[u1]);
                *out = [
                    p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11,
                    p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11,
                    p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11,
                    p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11,
                ];
            }
        }
        return;
    }
    let k = gaussian_kernel_1d(sigma);
    let r = (k.len() / 2) as i32;
    let mut tmp = vec![[0.0f32; 4]; w * h];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = [0.0f32; 4];
            for (ki, &wt) in k.iter().enumerate() {
                let sx = x as i32 + ki as i32 - r;
                let idx = if edge_clamp {
                    sx.clamp(0, w as i32 - 1) as usize
                } else if sx < 0 || sx >= w as i32 {
                    continue;
                } else {
                    sx as usize
                };
                let p = buf[row + idx];
                acc[0] += p[0] * wt;
                acc[1] += p[1] * wt;
                acc[2] += p[2] * wt;
                acc[3] += p[3] * wt;
            }
            tmp[row + x] = acc;
        }
    }
    // Row-major vertical pass for cache locality.
    for y in 0..h {
        let dst_row = &mut buf[y * w..(y + 1) * w];
        dst_row.fill([0.0; 4]);
        for (ki, &wt) in k.iter().enumerate() {
            let sy = y as i32 + ki as i32 - r;
            let idx = if edge_clamp {
                sy.clamp(0, h as i32 - 1) as usize
            } else if sy < 0 || sy >= h as i32 {
                continue;
            } else {
                sy as usize
            };
            let src_row = &tmp[idx * w..(idx + 1) * w];
            for (d, &p) in dst_row.iter_mut().zip(src_row.iter()) {
                d[0] += p[0] * wt;
                d[1] += p[1] * wt;
                d[2] += p[2] * wt;
                d[3] += p[3] * wt;
            }
        }
    }
}

fn blur_alpha_f32_box(buf: &mut [f32], w: usize, h: usize, sigma: f32) {
    if w == 0 || h == 0 || sigma <= 0.01 {
        return;
    }
    let ideal = (12.0 * sigma * sigma / 3.0 + 1.0).sqrt();
    let r = (((ideal - 1.0) / 2.0).round() as usize).clamp(1, 96);
    let inv = 1.0 / (2 * r + 1) as f32;
    let mut tmp = vec![0.0f32; w * h];
    let mut sums = vec![0.0f32; w];
    for _ in 0..3 {
        // Horizontal pass (zero-padded outside bounds, row-major).
        for y in 0..h {
            let srow = &buf[y * w..(y + 1) * w];
            let drow = &mut tmp[y * w..(y + 1) * w];
            let mut sum = 0.0f32;
            let init_end = (r + 1).min(w);
            for &v in &srow[..init_end] {
                sum += v;
            }
            for x in 0..w {
                drow[x] = sum * inv;
                let add_x = x + r + 1;
                if add_x < w {
                    sum += srow[add_x];
                }
                if x >= r {
                    sum -= srow[x - r];
                }
            }
        }
        // Vertical pass (zero-padded outside bounds, row-major for L1 locality).
        sums.fill(0.0);
        let init_end = (r + 1).min(h);
        for k in 0..init_end {
            let rk = &tmp[k * w..(k + 1) * w];
            for (s, &v) in sums.iter_mut().zip(rk.iter()) {
                *s += v;
            }
        }
        for y in 0..h {
            let drow = &mut buf[y * w..(y + 1) * w];
            for (d, &s) in drow.iter_mut().zip(sums.iter()) {
                *d = s * inv;
            }
            let add_y = y + r + 1;
            if add_y < h {
                let arow = &tmp[add_y * w..(add_y + 1) * w];
                for (s, &v) in sums.iter_mut().zip(arow.iter()) {
                    *s += v;
                }
            }
            if y >= r {
                let srow = &tmp[(y - r) * w..(y - r + 1) * w];
                for (s, &v) in sums.iter_mut().zip(srow.iter()) {
                    *s -= v;
                }
            }
        }
    }
}

fn blur_alpha_f32(buf: &mut Vec<f32>, w: usize, h: usize, sigma: f32) {
    if w == 0 || h == 0 || sigma <= 0.01 {
        return;
    }
    // O(1)-per-pixel 3-pass row-major box blur (W3C Filter Effects §9.15) with
    // 2x/4x box-downsampling for larger sigmas.
    if sigma >= 1.5 {
        let step: usize = if sigma >= 10.0 && w >= 64 && h >= 64 {
            4
        } else if sigma >= 4.0 && w >= 32 && h >= 32 {
            2
        } else {
            1
        };
        if step == 1 {
            blur_alpha_f32_box(buf, w, h, sigma);
            return;
        }
        let sw = w.div_ceil(step);
        let sh = h.div_ceil(step);
        let mut small = vec![0.0f32; sw * sh];
        for sy in 0..sh {
            let py0 = sy * step;
            let py1 = (py0 + step).min(h);
            let bh = py1 - py0;
            for sx in 0..sw {
                let px0 = sx * step;
                let px1 = (px0 + step).min(w);
                let mut sum = 0.0f32;
                for py in py0..py1 {
                    for &v in &buf[py * w + px0..py * w + px1] {
                        sum += v;
                    }
                }
                small[sy * sw + sx] = sum / (bh * (px1 - px0)) as f32;
            }
        }
        blur_alpha_f32_box(&mut small, sw, sh, sigma / step as f32);
        let inv_step = 1.0 / step as f32;
        let max_u = (sw - 1) as f32;
        let max_v = (sh - 1) as f32;
        let xs: Vec<(usize, usize, f32)> = (0..w)
            .map(|px| {
                let u = ((px as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_u);
                let u0 = u.floor() as usize;
                let u1 = (u0 + 1).min(sw - 1);
                (u0, u1, u - u0 as f32)
            })
            .collect();
        for py in 0..h {
            let v = ((py as f32 + 0.5) * inv_step - 0.5).clamp(0.0, max_v);
            let v0 = v.floor() as usize;
            let v1 = (v0 + 1).min(sh - 1);
            let wv = v - v0 as f32;
            let iv = 1.0 - wv;
            let r0 = &small[v0 * sw..(v0 + 1) * sw];
            let r1 = &small[v1 * sw..(v1 + 1) * sw];
            let dst = &mut buf[py * w..(py + 1) * w];
            for (&(u0, u1, wu), out) in xs.iter().zip(dst.iter_mut()) {
                let iu = 1.0 - wu;
                *out = r0[u0] * (iu * iv) + r0[u1] * (wu * iv) + r1[u0] * (iu * wv) + r1[u1] * (wu * wv);
            }
        }
        return;
    }
    let k = gaussian_kernel_1d(sigma);
    let r = (k.len() / 2) as i32;
    let mut tmp = vec![0.0f32; w * h];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = 0.0f32;
            for (ki, &wt) in k.iter().enumerate() {
                let sx = x as i32 + ki as i32 - r;
                if sx >= 0 && sx < w as i32 {
                    acc += buf[row + sx as usize] * wt;
                }
            }
            tmp[row + x] = acc;
        }
    }
    for y in 0..h {
        let dst_row = &mut buf[y * w..(y + 1) * w];
        dst_row.fill(0.0);
        for (ki, &wt) in k.iter().enumerate() {
            let sy = y as i32 + ki as i32 - r;
            if sy >= 0 && sy < h as i32 {
                let src_row = &tmp[sy as usize * w..(sy as usize + 1) * w];
                for (d, &v) in dst_row.iter_mut().zip(src_row.iter()) {
                    *d += v * wt;
                }
            }
        }
    }
}

fn encode_rgba_bmp_base64(rgba: &[u8], w: usize, h: usize) -> String {
    let pixel_bytes = w * h * 4;
    let file_size = (70 + pixel_bytes) as u32;
    let mut bmp = Vec::with_capacity(70 + pixel_bytes);
    // BITMAPFILEHEADER (14 bytes)
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&70u32.to_le_bytes());
    // BITMAPV3INFOHEADER (56 bytes, top-down 32-bit BI_BITFIELDS RGBA)
    bmp.extend_from_slice(&56u32.to_le_bytes());
    bmp.extend_from_slice(&(w as i32).to_le_bytes());
    bmp.extend_from_slice(&(-(h as i32)).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&32u16.to_le_bytes());
    bmp.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
    bmp.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    bmp.extend_from_slice(&[0u8; 16]);
    bmp.extend_from_slice(&0x0000_00ffu32.to_le_bytes()); // R
    bmp.extend_from_slice(&0x0000_ff00u32.to_le_bytes()); // G
    bmp.extend_from_slice(&0x00ff_0000u32.to_le_bytes()); // B
    bmp.extend_from_slice(&0xff00_0000u32.to_le_bytes()); // A
    bmp.extend_from_slice(rgba);

    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bmp.len().div_ceil(3) * 4);
    for chunk in bmp.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[((n >> 18) & 63) as usize] as char);
        out.push(B64[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { B64[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// Evaluate an inline SVG `<filter id="...">` on a premultiplied RGBA buffer
/// by delegating to `slop_svg::Svg` (which executes all 15+ SVG filter primitives).
fn apply_svg_filter_f32(
    buf: &mut Vec<[f32; 4]>,
    w: usize,
    h: usize,
    id: &str,
    xml: &str,
    scale: f32,
    elem_box_px: [f32; 4],
) {
    let inv_scale = if scale > 1e-4 { 1.0 / scale } else { 1.0 };
    let ex0 = (elem_box_px[0].floor() as i32).clamp(0, w as i32) as usize;
    let ey0 = (elem_box_px[1].floor() as i32).clamp(0, h as i32) as usize;
    let ex1 = ((elem_box_px[0] + elem_box_px[2]).ceil() as i32).clamp(ex0 as i32, w as i32) as usize;
    let ey1 = ((elem_box_px[1] + elem_box_px[3]).ceil() as i32).clamp(ey0 as i32, h as i32) as usize;
    let outside_empty = (0..h).all(|y| {
        if y >= ey0 && y < ey1 {
            (0..ex0).all(|x| buf[y * w + x][3] <= 1e-4) && (ex1..w).all(|x| buf[y * w + x][3] <= 1e-4)
        } else {
            (0..w).all(|x| buf[y * w + x][3] <= 1e-4)
        }
    });
    let (cx0, cy0, cw, ch) = if outside_empty && ex1 > ex0 && ey1 > ey0 {
        (ex0, ey0, ex1 - ex0, ey1 - ey0)
    } else {
        (0, 0, w, h)
    };
    let mut rgba = Vec::with_capacity(cw * ch * 4);
    for y in cy0..cy0 + ch {
        let row = y * w;
        for x in cx0..cx0 + cw {
            let p = buf[row + x];
            let a = p[3].clamp(0.0, 1.0);
            if a <= 1e-5 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                rgba.push(((p[0] / a).clamp(0.0, 1.0) * 255.0).round() as u8);
                rgba.push(((p[1] / a).clamp(0.0, 1.0) * 255.0).round() as u8);
                rgba.push(((p[2] / a).clamp(0.0, 1.0) * 255.0).round() as u8);
                rgba.push((a * 255.0).round() as u8);
            }
        }
    }
    let b64 = encode_rgba_bmp_base64(&rgba, cw, ch);
    let svg_src = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {} {}\"><defs>{xml}</defs><image x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" preserveAspectRatio=\"none\" href=\"data:image/bmp;base64,{b64}\" filter=\"url(#{id})\"/></svg>",
        w as f32 * inv_scale,
        h as f32 * inv_scale,
        cx0 as f32 * inv_scale,
        cy0 as f32 * inv_scale,
        cw as f32 * inv_scale,
        ch as f32 * inv_scale,
    );
    let Some(svg) = slop_svg::Svg::parse(&svg_src) else { return };
    let img = svg.render(w as u32, h as u32);
    if img.width as usize != w || img.height as usize != h || img.rgba.len() != w * h * 4 {
        return;
    }
    for (dst, px) in buf.iter_mut().zip(img.rgba.chunks_exact(4)) {
        let a = px[3] as f32 / 255.0;
        *dst = [
            (px[0] as f32 / 255.0) * a,
            (px[1] as f32 / 255.0) * a,
            (px[2] as f32 / 255.0) * a,
            a,
        ];
    }
}

/// Where the vertical scrollbar's thumb is, in window pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scrollbar {
    /// Top of the track (below the toolbar) and its length.
    pub track_top: f32,
    pub track_len: f32,
    pub thumb_y: f32,
    pub thumb_h: f32,
}

impl Scrollbar {
    /// The thumb of a page `page_height` tall scrolled to `scroll_y` (both in
    /// unscaled page pixels times zoom), in a window `width` by `height`;
    /// None when the page fits.
    pub fn new(height: f32, page_height: f32, scroll_y: f32, scale: f32) -> Option<Scrollbar> {
        Self::new_from(height, page_height, scroll_y, scale, TOOLBAR_HEIGHT)
    }

    pub fn new_from(height: f32, page_height: f32, scroll_y: f32, scale: f32, top_css: f32) -> Option<Scrollbar> {
        let track_top = top_css * scale;
        let track_len = height - track_top;
        let total = page_height * scale;
        if total <= track_len || track_len <= 0.0 {
            return None;
        }
        let thumb_h = (track_len * track_len / total).max(24.0 * scale).min(track_len);
        let max_scroll = total - track_len;
        let thumb_y = track_top + (track_len - thumb_h) * (scroll_y * scale / max_scroll).clamp(0.0, 1.0);
        Some(Scrollbar { track_top, track_len, thumb_y, thumb_h })
    }

    /// Where the thumb's top may go: the fraction of the way down that a
    /// thumb top at `y` stands for.
    pub fn fraction_at(&self, thumb_top: f32) -> f32 {
        let room = self.track_len - self.thumb_h;
        if room <= 0.0 { 0.0 } else { ((thumb_top - self.track_top) / room).clamp(0.0, 1.0) }
    }

    /// Whether the window x is over the scrollbar (a wider strip than drawn,
    /// so it is easy to hit).
    pub fn hit_x(x: f32, width: f32, scale: f32) -> bool {
        x >= width - 14.0 * scale
    }
}

/// The scrollbar's thumb; wider and darker while `active` (hovered or dragged).
pub fn paint_scrollbar(canvas: &mut Canvas, page_height: f32, scroll_y: f32, scale: f32, active: bool) {
    let Some(bar) = Scrollbar::new(canvas.height as f32, page_height, scroll_y, scale) else { return };
    let (w, alpha) = if active { (10.0, 200) } else { (6.0, 140) };
    let x = canvas.width as i32 - ((w + 4.0) * scale) as i32;
    canvas.blend_rect(x, bar.thumb_y as i32, (w * scale) as i32, bar.thumb_h as i32, rgb(120, 120, 120), alpha);
}

/// The console panel (F12): the page's script output, newest at the bottom.
pub fn paint_console(canvas: &mut Canvas, fonts: &mut FontLibrary, lines: &[String], input: &str, scale: f32) {
    let s = scale;
    let size = 12.0 * s;
    let line_h = 16.0 * s;
    let top_limit = TOOLBAR_HEIGHT * s;
    let h = ((canvas.height as f32 - top_limit) * 0.35).max(line_h * 3.0);
    let y0 = canvas.height as f32 - h;
    canvas.set_clip(None);
    canvas.fill_rect(0, y0 as i32, canvas.width as i32, h as i32, rgb(30, 31, 34));
    canvas.fill_rect(0, y0 as i32, canvas.width as i32, (1.0 * s).max(1.0) as i32, rgb(90, 92, 98));
    let key = ui_font(fonts);
    let font = fonts.get(key);
    font.draw(canvas, "Konsol (F12)", 8.0 * s, y0 + 14.0 * s, size, rgb(150, 152, 160));
    let max_w = canvas.width as f32 - 16.0 * s;
    // The last row is the input line.
    let rows = ((h - 24.0 * s) / line_h).floor().max(1.0) as usize - 1;
    let shown = &lines[lines.len().saturating_sub(rows)..];
    for (i, line) in shown.iter().enumerate() {
        let color = if line.starts_with('✖') { rgb(242, 139, 130) } else { rgb(220, 221, 226) };
        let text: String = line.chars().map(|c| if c == '\n' { ' ' } else { c }).take(400).collect();
        let baseline = y0 + 24.0 * s + line_h * (i as f32 + 0.75);
        font.draw_clipped(canvas, &text, 8.0 * s, baseline, size, color, max_w);
    }
    if lines.is_empty() {
        font.draw(canvas, "Inga meddelanden", 8.0 * s, y0 + 24.0 * s + line_h * 0.75, size, rgb(120, 122, 130));
    }
    let input_top = canvas.height as f32 - line_h - 6.0 * s;
    canvas.fill_rect(0, input_top as i32, canvas.width as i32, (line_h + 6.0 * s) as i32, rgb(42, 43, 47));
    let prompt = format!("› {input}▏");
    font.draw_clipped(canvas, &prompt, 8.0 * s, input_top + line_h * 0.85, size, rgb(138, 180, 248), max_w);
}

/// One bar of the load timing chart: what it was, when it started and
/// how long it took, in milliseconds from the start of the load.
pub struct TimingRow {
    pub label: String,
    pub start: f32,
    pub ms: f32,
    pub color: Color,
}

/// The load timing chart (F9): a panel in the top-right corner, one bar
/// per step of the load, laid out on a common time axis (a waterfall).
pub fn paint_timings(canvas: &mut Canvas, fonts: &mut FontLibrary, title: &str, rows: &[TimingRow], scale: f32) {
    let s = scale;
    let size = 12.0 * s;
    let row_h = 18.0 * s;
    let pad = 10.0 * s;
    let label_w = 170.0 * s;
    let value_w = 64.0 * s;
    let w = (canvas.width as f32 - 16.0 * s).min(520.0 * s);
    let bar_w = (w - label_w - value_w - pad * 2.0).max(20.0 * s);
    let h = pad * 2.0 + 20.0 * s + row_h * rows.len().max(1) as f32 + 6.0 * s;
    let x0 = canvas.width as f32 - w - 8.0 * s;
    let y0 = TOOLBAR_HEIGHT * s + 8.0 * s;
    canvas.set_clip(None);
    canvas.fill_rect(x0 as i32, y0 as i32, w as i32, h as i32, rgb(30, 31, 34));
    canvas.stroke_rect(x0 as i32, y0 as i32, w as i32, h as i32, rgb(90, 92, 98));
    let key = ui_font(fonts);
    let font = fonts.get(key);
    font.draw_clipped(canvas, title, x0 + pad, y0 + pad + 11.0 * s, size, rgb(220, 221, 226), x0 + w - pad);
    let top = y0 + pad + 20.0 * s;
    if rows.is_empty() {
        font.draw(canvas, "Inga mätvärden än", x0 + pad, top + row_h * 0.75, size, rgb(120, 122, 130));
        return;
    }
    let end = rows.iter().map(|r| r.start + r.ms).fold(1.0f32, f32::max);
    let bars_x = x0 + pad + label_w;
    // Faint lines at every quarter of the time axis.
    for i in 1..4 {
        let x = bars_x + bar_w * i as f32 / 4.0;
        canvas.fill_rect(x as i32, top as i32, (1.0 * s).max(1.0) as i32, (row_h * rows.len() as f32) as i32, rgb(52, 54, 58));
    }
    for (i, row) in rows.iter().enumerate() {
        let y = top + row_h * i as f32;
        font.draw_clipped(canvas, &row.label, x0 + pad, y + row_h * 0.72, size, rgb(200, 202, 208), x0 + pad + label_w - 6.0 * s);
        let bx = bars_x + bar_w * (row.start / end);
        let bw = (bar_w * (row.ms / end)).max(2.0 * s);
        canvas.fill_rect(bx as i32, (y + 3.0 * s) as i32, bw.ceil() as i32, (row_h - 6.0 * s) as i32, row.color);
        let value = if row.ms >= 10_000.0 { format!("{:.1} s", row.ms / 1000.0) } else { format!("{} ms", row.ms.round()) };
        let vw = font.measure(&value, size);
        font.draw(canvas, &value, x0 + w - pad - vw, y + row_h * 0.72, size, rgb(150, 152, 160));
    }
}

/// The URL of a hovered link, in the bottom-left corner.
pub fn paint_status(canvas: &mut Canvas, fonts: &mut FontLibrary, text: &str, scale: f32) {
    let s = scale;
    let size = 12.0 * s;
    let key = ui_font(fonts);
    let font = fonts.get(key);
    let max_w = canvas.width as f32 * 0.6;
    let w = font.measure(text, size).min(max_w) + 16.0 * s;
    let h = 22.0 * s;
    let y = canvas.height as f32 - h;
    canvas.fill_rect(0, y as i32, w as i32, h as i32, TOOLBAR_BG);
    canvas.stroke_rect(-1, y as i32, w as i32 + 1, h as i32 + 1, TOOLBAR_LINE);
    font.draw_clipped(canvas, text, 8.0 * s, y + 15.0 * s, size, MUTED, max_w + 8.0 * s);
}

/// The buttons left of the address field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Button {
    #[default]
    Back,
    Forward,
    Reload,
}

const BUTTONS: [Button; 3] = [Button::Back, Button::Forward, Button::Reload];
const BUTTON_W: f32 = 34.0;

/// What a click in the tab strip hits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TabHit {
    Select(usize),
    Close(usize),
    New,
}

/// Tabs shrink to share the strip down to this width (CSS px); past it the
/// strip shows as many as fit, scrolled to keep the shown tab in view,
/// instead of squeezing every tab down to nothing.
const TAB_MIN_W: f32 = 110.0;

/// The strip's layout for `count` tabs in a window `width` wide (CSS px):
/// the first tab drawn, how many are drawn, and their width.
pub fn tab_layout(count: usize, active: usize, width: f32) -> (usize, usize, f32) {
    let room = (width - NEW_TAB_W - 8.0).max(TAB_MIN_W);
    let tw = (room / count.max(1) as f32).clamp(TAB_MIN_W.min(room), TAB_W);
    let fit = ((room / tw).floor() as usize).max(1).min(count);
    // Keep the shown tab in view, as near the middle as the ends allow.
    let first = active.saturating_sub(fit / 2).min(count - fit);
    (first, fit, tw)
}

/// The tab strip target at window coordinates (device pixels).
pub fn tab_at(x: f32, count: usize, active: usize, window_width: f32, scale: f32) -> Option<TabHit> {
    let (x, w) = (x / scale, window_width / scale);
    let (first, shown, tw) = tab_layout(count, active, w);
    let i = (x / tw).floor();
    if i >= 0.0 && (i as usize) < shown {
        let i = i as usize;
        let into = x - i as f32 * tw;
        return Some(if into > tw - 24.0 { TabHit::Close(first + i) } else { TabHit::Select(first + i) });
    }
    let after = x - shown as f32 * tw;
    (after >= 0.0 && after < NEW_TAB_W).then_some(TabHit::New)
}

/// The toolbar button at window x (device pixels), if any.
pub fn button_at(x: f32, scale: f32) -> Option<Button> {
    let i = ((x / scale - 6.0) / BUTTON_W).floor();
    (i >= 0.0 && (i as usize) < BUTTONS.len()).then(|| BUTTONS[i as usize])
}

pub struct ToolbarState<'a> {
    /// Tab titles, and which tab is shown.
    pub tabs: &'a [String],
    pub active: usize,
    /// Whether Back and Forward have somewhere to go.
    pub can_back: bool,
    pub can_forward: bool,
    /// The page's address, and the field's contents while it is being edited.
    pub address: &'a str,
    pub edit: Option<&'a crate::lineedit::LineEdit>,
    /// Whether the page is bookmarked (the star in the field); None for
    /// pages that cannot be (new tab, errors).
    pub bookmarked: Option<bool>,
    pub loading: bool,
    /// Shown when it is not 100 %.
    pub zoom: f32,
    /// Find in page: the query, the current match (1-based, 0 for none) and the count.
    pub find: Option<(&'a str, usize, usize)>,
    /// How far the page has loaded (0 to 1), while it is loading.
    pub progress: Option<f32>,
    /// A short line about the load beside the address field, and whether
    /// its last part is a count of errors (drawn in red).
    pub info: &'a str,
    pub info_alert: bool,
    /// The browser menu (the button at the right end) is open.
    pub menu_open: bool,
}

/// The menu button at the toolbar's right end (CSS px wide).
const MENU_W: f32 = 40.0;

/// Whether window x is on the menu button (in the toolbar row below the tabs).
pub fn menu_button_contains(x: f32, window_width: f32, scale: f32) -> bool {
    x >= window_width - MENU_W * scale
}

/// The "report a bug" button left of the menu button (CSS px wide).
const BUG_W: f32 = 54.0;

/// Whether window x is on the bug report button (in the toolbar row below the tabs).
pub fn bug_button_contains(x: f32, window_width: f32, scale: f32) -> bool {
    x >= window_width - (MENU_W + BUG_W) * scale && x < window_width - MENU_W * scale
}

/// Selected text: a translucent blue.
pub fn paint_selection(canvas: &mut Canvas, rects: &[(f32, f32, f32, f32)], scroll_y: f32, scale: f32, page_scale: f32) {
    paint_selection_at(canvas, rects, scroll_y, scale, page_scale, TOOLBAR_HEIGHT);
}

pub fn paint_selection_at(canvas: &mut Canvas, rects: &[(f32, f32, f32, f32)], scroll_y: f32, scale: f32, page_scale: f32, top_css: f32) {
    paint_selection_at_origin(canvas, rects, scroll_y, scale, page_scale, 0.0, top_css);
}

pub fn paint_selection_at_origin(canvas: &mut Canvas, rects: &[(f32, f32, f32, f32)], scroll_y: f32, scale: f32, page_scale: f32, left_px: f32, top_css: f32) {
    let top = top_css * scale;
    let lx = left_px.round().max(0.0) as i32;
    canvas.set_clip(Some((lx, top as i32, (canvas.width as i32 - lx).max(0), canvas.height as i32 - top as i32)));
    for &(x, y, w, h) in rects {
        let (dx, dy) = (left_px + x * page_scale, top + (y - scroll_y) * page_scale);
        canvas.blend_rect(dx as i32, dy as i32, (w * page_scale).ceil() as i32, (h * page_scale).ceil() as i32, rgb(51, 144, 255), 90);
    }
    canvas.set_clip(None);
}

/// The caret of an editing host: `rect` in page CSS pixels, at least one
/// device pixel wide.
pub fn paint_caret_at(canvas: &mut Canvas, rect: [f32; 4], color: (u32, u8), scroll_y: f32, scale: f32, page_scale: f32, top_css: f32) {
    paint_caret_at_origin(canvas, rect, color, scroll_y, scale, page_scale, 0.0, top_css);
}

#[allow(clippy::too_many_arguments)]
pub fn paint_caret_at_origin(canvas: &mut Canvas, rect: [f32; 4], color: (u32, u8), scroll_y: f32, scale: f32, page_scale: f32, left_px: f32, top_css: f32) {
    let top = top_css * scale;
    let [x, y, w, h] = rect;
    let (dx, dy) = ((left_px + x * page_scale).round(), top + (y - scroll_y) * page_scale);
    if dy + h * page_scale < top || dy > canvas.height as f32 {
        return;
    }
    let lx = left_px.round().max(0.0) as i32;
    canvas.set_clip(Some((lx, top as i32, (canvas.width as i32 - lx).max(0), canvas.height as i32 - top as i32)));
    let (c, a) = color;
    canvas.blend_rect(dx as i32, dy.round() as i32, ((w * page_scale).round() as i32).max(1), (h * page_scale).round() as i32, rgb((c >> 16) as u8, (c >> 8) as u8, c as u8), a);
    canvas.set_clip(None);
}

/// Find-in-page matches: yellow, the current one orange.
pub fn paint_highlights(canvas: &mut Canvas, matches: &[(f32, f32, f32, f32)], current: usize, scroll_y: f32, scale: f32, page_scale: f32) {
    paint_highlights_at(canvas, matches, current, scroll_y, scale, page_scale, TOOLBAR_HEIGHT);
}

pub fn paint_highlights_at(canvas: &mut Canvas, matches: &[(f32, f32, f32, f32)], current: usize, scroll_y: f32, scale: f32, page_scale: f32, top_css: f32) {
    paint_highlights_at_origin(canvas, matches, current, scroll_y, scale, page_scale, 0.0, top_css);
}

#[allow(clippy::too_many_arguments)]
pub fn paint_highlights_at_origin(canvas: &mut Canvas, matches: &[(f32, f32, f32, f32)], current: usize, scroll_y: f32, scale: f32, page_scale: f32, left_px: f32, top_css: f32) {
    let top = top_css * scale;
    let lx = left_px.round().max(0.0) as i32;
    canvas.set_clip(Some((lx, top as i32, (canvas.width as i32 - lx).max(0), canvas.height as i32 - top as i32)));
    for (i, &(x, y, w, h)) in matches.iter().enumerate() {
        let (dx, dy) = (left_px + x * page_scale, top + (y - scroll_y) * page_scale);
        if dy + h * page_scale < top || dy > canvas.height as f32 {
            continue;
        }
        let color = if i == current { rgb(255, 150, 50) } else { rgb(255, 235, 59) };
        canvas.blend_rect(dx as i32, dy as i32, (w * page_scale).ceil() as i32, (h * page_scale).ceil() as i32, color, 110);
    }
    canvas.set_clip(None);
}

fn paint_tabs(canvas: &mut Canvas, fonts: &mut FontLibrary, state: &ToolbarState, scale: f32) {
    let s = scale;
    let strip_h = (TAB_HEIGHT * s) as i32;
    canvas.fill_rect(0, 0, canvas.width as i32, strip_h, TAB_STRIP_BG);
    let (first, shown, tw) = tab_layout(state.tabs.len(), state.active, canvas.width as f32 / s);
    let key = ui_font(fonts);
    let size = 12.5 * s;
    for (i, title) in state.tabs.iter().enumerate().skip(first).take(shown) {
        let x = (i - first) as f32 * tw * s;
        let w = tw * s;
        if i == state.active {
            canvas.fill_rect(x as i32, (3.0 * s) as i32, w as i32, strip_h - (3.0 * s) as i32, TOOLBAR_BG);
        } else if i + 1 != state.active && i + 1 < state.tabs.len() {
            canvas.fill_rect((x + w - 1.0) as i32, (9.0 * s) as i32, s.max(1.0) as i32, (12.0 * s) as i32, TOOLBAR_LINE);
        }
        let font = fonts.get(key);
        let baseline = strip_h as f32 / 2.0 + size * 0.35 + 1.5 * s;
        font.draw_clipped(canvas, title, x + 10.0 * s, baseline, size, if i == state.active { TEXT } else { MUTED }, x + w - 28.0 * s);
        font.draw(canvas, "×", x + w - 20.0 * s, baseline + 1.0 * s, 15.0 * s, MUTED);
    }
    let plus_x = shown as f32 * tw * s;
    // Tabs out of view on either side: a small count at that end.
    let hidden = |n: usize| format!("+{n}");
    let font = fonts.get(key);
    if first > 0 {
        canvas.fill_rect(0, 0, (3.0 * s) as i32, strip_h, FIELD_FOCUS);
        font.draw(canvas, &hidden(first), 2.0 * s, 9.0 * s, 9.0 * s, FIELD_FOCUS);
    }
    let after = state.tabs.len() - first - shown;
    if after > 0 {
        canvas.fill_rect((plus_x - 3.0 * s) as i32, 0, (3.0 * s) as i32, strip_h, FIELD_FOCUS);
        let label = hidden(after);
        let w = font.measure(&label, 9.0 * s);
        font.draw(canvas, &label, plus_x - 4.0 * s - w, 9.0 * s, 9.0 * s, FIELD_FOCUS);
    }
    font.draw(canvas, "+", plus_x + 10.0 * s, strip_h as f32 / 2.0 + 6.0 * s, 18.0 * s, TEXT);
}

/// The address bar text's font size (CSS px).
const ADDRESS_SIZE: f32 = 14.0;

/// Where the address field's text was drawn, to place the caret at a click.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AddressGeometry {
    /// Window x of the text's first character (left of the field when it has scrolled).
    pub origin: f32,
    /// Font size in device pixels.
    pub size: f32,
    /// The field's left and right edges.
    pub field: (f32, f32),
    /// The bookmark star's left and right edges (empty when not shown).
    pub star: (f32, f32),
    /// The edges of the line about the load right of the field (requests,
    /// errors), empty when not shown: a click lists the errors.
    pub info: (f32, f32),
}

impl AddressGeometry {
    pub fn contains(&self, x: f32) -> bool {
        x >= self.field.0 && x < self.field.1 && !self.star_contains(x)
    }

    pub fn info_contains(&self, x: f32) -> bool {
        x >= self.info.0 && x < self.info.1
    }

    pub fn star_contains(&self, x: f32) -> bool {
        x >= self.star.0 && x < self.star.1
    }
}

/// A URL split around its host: "https://", "example.com", "/path".
pub fn split_host(url: &str) -> (&str, &str, &str) {
    let Some(start) = url.find("://").map(|i| i + 3) else { return ("", "", url) };
    let rest = &url[start..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    // Leave out user info and the port.
    let authority = &rest[..end];
    let host_start = authority.rfind('@').map_or(0, |i| i + 1);
    let host_end = if authority[host_start..].starts_with('[') {
        authority[host_start..].find(']').map_or(end, |i| host_start + i + 1)
    } else {
        authority[host_start..].find(':').map_or(end, |i| host_start + i)
    };
    (&url[..start + host_start], &url[start + host_start..start + host_end], &url[start + host_end..])
}

/// The context menu: a box of rows at `origin`, the hovered one highlighted.
pub fn paint_menu(canvas: &mut Canvas, fonts: &mut FontLibrary, labels: &[String], origin: (f32, f32), hovered: Option<usize>, scale: f32) {
    let s = scale;
    let (x, y) = (origin.0 as i32, origin.1 as i32);
    let row_h = crate::menu::ROW_H * s;
    let (w, h) = ((crate::menu::WIDTH * s) as i32, (labels.len() as f32 * row_h + 8.0 * s) as i32);
    canvas.set_clip(None);
    // A soft edge below and right, then the box.
    canvas.blend_rect(x + 2, y + 2, w, h, rgb(0, 0, 0), 40);
    canvas.fill_rect(x, y, w, h, FIELD_BG);
    canvas.stroke_rect(x, y, w, h, FIELD_BORDER);
    let key = ui_font(fonts);
    let font = fonts.get(key);
    let size = 13.0 * s;
    for (i, label) in labels.iter().enumerate() {
        let top = origin.1 + 4.0 * s + i as f32 * row_h;
        if Some(i) == hovered {
            canvas.fill_rect(x + 1, top as i32, w - 2, row_h as i32, SELECTION);
        }
        // "Label\tShortcut": the shortcut right-aligned and grey.
        let (label, keys) = label.split_once('\t').unwrap_or((label, ""));
        let baseline = top + row_h / 2.0 + size * 0.35;
        let keys_w = font.measure(keys, size);
        let right = origin.0 + w as f32 - 12.0 * s;
        font.draw_clipped(canvas, label, origin.0 + 12.0 * s, baseline, size, TEXT, right - keys_w - 8.0 * s);
        font.draw(canvas, keys, right - keys_w, baseline, size, MUTED);
    }
}

/// What a button on the download bar does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarAction {
    Open,
    ShowInFolder,
    All,
    Close,
}

impl BarAction {
    fn label(self) -> &'static str {
        match self {
            BarAction::Open => "Öppna",
            BarAction::ShowInFolder => "Visa i mapp",
            BarAction::All => "Alla hämtningar",
            BarAction::Close => "✕",
        }
    }
}

/// Where the download bar and its buttons were drawn (window px).
#[derive(Default)]
pub struct BarGeometry {
    pub top: Option<f32>,
    pub buttons: Vec<(f32, f32, BarAction)>,
}

impl BarGeometry {
    /// Whether the point is on the bar, and the button there if any.
    pub fn hit(&self, x: f32, y: f32) -> Option<Option<BarAction>> {
        let top = self.top?;
        (y >= top).then(|| self.buttons.iter().find(|(x0, x1, _)| x >= *x0 && x < *x1).map(|b| b.2))
    }
}

pub const BAR_H: f32 = 40.0;

/// The bar at the bottom of the window that tells about the last download.
pub fn paint_download_bar(canvas: &mut Canvas, fonts: &mut FontLibrary, title: &str, detail: &str, failed: bool, actions: &[BarAction], scale: f32, geometry: &mut BarGeometry) {
    let s = scale;
    let h = BAR_H * s;
    let top = canvas.height as f32 - h;
    canvas.set_clip(None);
    canvas.fill_rect(0, top as i32, canvas.width as i32, h as i32 + 1, TOOLBAR_BG);
    canvas.fill_rect(0, top as i32, canvas.width as i32, s.max(1.0) as i32, TOOLBAR_LINE);
    let key = ui_font(fonts);
    let font = fonts.get(key);
    let size = 13.0 * s;
    let base = top + h / 2.0 + size * 0.35;
    // The buttons from the right edge.
    let mut right = canvas.width as f32 - 8.0 * s;
    geometry.buttons.clear();
    for &a in actions.iter().rev() {
        let w = font.measure(a.label(), size) + 24.0 * s;
        let x = right - w;
        let (bx, by, bw, bh) = (x as i32, (top + 7.0 * s) as i32, w as i32, (h - 14.0 * s) as i32);
        if a != BarAction::Close {
            canvas.fill_rect(bx, by, bw, bh, FIELD_BG);
            canvas.stroke_rect(bx, by, bw, bh, FIELD_BORDER);
        }
        font.draw_clipped(canvas, a.label(), x + 12.0 * s, base, size, if a == BarAction::Close { MUTED } else { FIELD_FOCUS }, right);
        geometry.buttons.push((x, right, a));
        right = x - 6.0 * s;
    }
    let icon = if failed { "⚠" } else { "⬇" };
    font.draw_clipped(canvas, icon, 14.0 * s, base, size, if failed { rgb(197, 34, 31) } else { FIELD_FOCUS }, 34.0 * s);
    let title_w = font.measure(title, size).min((right - 40.0 * s) * 0.6);
    font.draw_clipped(canvas, title, 36.0 * s, base, size, TEXT, 36.0 * s + title_w);
    font.draw_clipped(canvas, detail, 36.0 * s + title_w + 12.0 * s, base, size, if failed { rgb(197, 34, 31) } else { MUTED }, right - 8.0 * s);
    geometry.top = Some(top);
}

/// A row of the suggestion list under the address field.
pub struct SuggestionRow<'a> {
    pub title: &'a str,
    pub url: &'a str,
    /// Already open in a tab.
    pub tab: bool,
}

const SUGGESTION_H: f32 = 30.0;

/// The suggestion row at window y (device pixels), if the list (of
/// `count` rows, under the field) is there.
pub fn suggestion_at(x: f32, y: f32, count: usize, field: (f32, f32), scale: f32) -> Option<usize> {
    let top = TOOLBAR_HEIGHT * scale;
    if x < field.0 || x >= field.1 || y < top {
        return None;
    }
    let i = ((y - top) / (SUGGESTION_H * scale)) as usize;
    (i < count).then_some(i)
}

/// The suggestion list: a box under the address field, over the page.
pub fn paint_suggestions(canvas: &mut Canvas, fonts: &mut FontLibrary, rows: &[SuggestionRow], selected: Option<usize>, hovered: Option<usize>, field: (f32, f32), scale: f32) {
    if rows.is_empty() {
        return;
    }
    let s = scale;
    let (x, w) = (field.0 as i32, (field.1 - field.0) as i32);
    let top = (TOOLBAR_HEIGHT * s) as i32;
    let row_h = SUGGESTION_H * s;
    let h = (rows.len() as f32 * row_h) as i32;
    canvas.fill_rect(x, top, w, h, FIELD_BG);
    canvas.stroke_rect(x, top - 1, w, h + 1, FIELD_BORDER);
    let key = ui_font(fonts);
    let font = fonts.get(key);
    let size = 13.0 * s;
    for (i, row) in rows.iter().enumerate() {
        let y = top as f32 + i as f32 * row_h;
        if Some(i) == selected {
            canvas.fill_rect(x + 1, y as i32, w - 2, row_h as i32, SELECTION);
        } else if Some(i) == hovered {
            canvas.fill_rect(x + 1, y as i32, w - 2, row_h as i32, TOOLBAR_BG);
        }
        let baseline = y + row_h / 2.0 + size * 0.35;
        let max_x = (x + w) as f32 - 10.0 * s;
        let mut tx = x as f32 + 10.0 * s;
        if row.tab {
            let label = "Byt till flik ·";
            font.draw(canvas, label, tx, baseline, size, FIELD_FOCUS);
            tx += font.measure(label, size) + 6.0 * s;
        }
        let title = if row.title.is_empty() { row.url } else { row.title };
        font.draw_clipped(canvas, title, tx, baseline, size, TEXT, max_x);
        let tx = tx + (font.measure(title, size) + 12.0 * s).min((max_x - tx) * 0.6);
        if !row.title.is_empty() && tx < max_x {
            font.draw_clipped(canvas, crate::profile::typed_form(row.url), tx, baseline, size, rgb(26, 115, 232), max_x);
        }
    }
}

/// The character boundary in `text` (drawn from x 0 at `size`) nearest to `x`.
pub fn offset_at(fonts: &mut FontLibrary, text: &str, x: f32, size: f32) -> usize {
    let key = ui_font(fonts);
    let font = fonts.get(key);
    let mut pen = 0.0;
    for (i, c) in text.char_indices() {
        let w = font.advance(c, size);
        if x < pen + w / 2.0 {
            return i;
        }
        pen += w;
    }
    text.len()
}

pub fn paint_toolbar(canvas: &mut Canvas, fonts: &mut FontLibrary, state: &ToolbarState, scale: f32, geometry: &mut AddressGeometry) {
    let s = scale;
    paint_tabs(canvas, fonts, state, scale);
    let top = (TAB_HEIGHT * s) as i32;
    let height = ((TOOLBAR_HEIGHT - TAB_HEIGHT) * s) as i32;
    let width = canvas.width as i32;
    canvas.fill_rect(0, top, width, height, TOOLBAR_BG);
    canvas.fill_rect(0, top + height - 1, width, 1, TOOLBAR_LINE);

    // Back, forward and reload (stop while loading), greyed out when they do nothing.
    let size_b = 18.0 * s;
    let ui = ui_font(fonts);
    for (i, b) in BUTTONS.iter().enumerate() {
        let (glyph, enabled) = match b {
            Button::Back => ("←", state.can_back),
            Button::Forward => ("→", state.can_forward),
            Button::Reload => (if state.loading { "✕" } else { "↻" }, true),
        };
        let font = fonts.get(ui);
        let w = font.measure(glyph, size_b);
        let bx = (6.0 + i as f32 * BUTTON_W) * s;
        let baseline = top as f32 + (height as f32 + size_b * 0.7) / 2.0;
        font.draw(canvas, glyph, bx + (BUTTON_W * s - w) / 2.0, baseline, size_b, if enabled { TEXT } else { TOOLBAR_LINE });
    }
    let field_x = ((6.0 + BUTTONS.len() as f32 * BUTTON_W + 6.0) * s) as i32;
    let field_y = top + (7.0 * s) as i32;
    // Room on the right for the find field and the zoom level.
    let find_w = if state.find.is_some() { (260.0 * s) as i32 } else { 0 };
    let zoom_w = if (state.zoom - 1.0).abs() > 0.001 { (56.0 * s) as i32 } else { 0 };
    let info_size = 12.0 * s;
    let info_w = if state.info.is_empty() { 0 } else {
        let font = fonts.get(ui);
        ((font.measure(state.info, info_size) + 20.0 * s) as i32).min(width / 3)
    };
    let menu_w = (MENU_W * s) as i32;
    let bug_w = (BUG_W * s) as i32;
    let field_w = width - field_x - (12.0 * s) as i32 - find_w - zoom_w - info_w - menu_w - bug_w;
    let field_h = height - (14.0 * s) as i32;
    canvas.fill_rect(field_x, field_y, field_w, field_h, FIELD_BG);
    canvas.stroke_rect(field_x, field_y, field_w, field_h, if state.edit.is_some() { FIELD_FOCUS } else { FIELD_BORDER });

    let size = ADDRESS_SIZE * s;
    let mut text_x = field_x as f32 + 10.0 * s;
    // The bookmark star at the field's right end, outside the text's room.
    let star_w = if state.bookmarked.is_some() { 28.0 * s } else { 0.0 };
    let max_x = (field_x + field_w) as f32 - 10.0 * s - star_w;
    let key = ui_font(fonts);
    let font = fonts.get(key);
    let metrics = font.font().v_metrics(size);
    let baseline = field_y as f32 + (field_h as f32 + metrics.ascent - metrics.descent) / 2.0;
    let (line_top, line_h) = ((baseline - metrics.ascent) as i32, (metrics.ascent + metrics.descent) as i32);

    match state.edit {
        Some(edit) => {
            // The text slides left so the caret stays in the field.
            let text = edit.text();
            let caret_px = font.measure(&text[..edit.caret()], size);
            let scroll = (caret_px - (max_x - text_x) + 2.0 * s).max(0.0);
            let origin = text_x - scroll;
            canvas.set_clip(Some((field_x + 1, field_y, field_w - 2, field_h)));
            if let Some((a, b)) = edit.selection() {
                let (xa, xb) = (origin + font.measure(&text[..a], size), origin + font.measure(&text[..b], size));
                canvas.fill_rect(xa as i32, line_top, (xb - xa).ceil() as i32, line_h, SELECTION);
            }
            font.draw(canvas, text, origin, baseline, size, TEXT);
            canvas.fill_rect((origin + caret_px) as i32, line_top, (1.0 * s).max(1.0) as i32, line_h, TEXT);
            canvas.set_clip(None);
            *geometry = AddressGeometry { origin, size, field: (field_x as f32, (field_x + field_w) as f32), star: (0.0, 0.0), info: (0.0, 0.0) };
        }
        None => {
            // Plain http is marked as not secure (the normal case, https, is
            // not marked); this computer itself (localhost) is trusted.
            let host = split_host(state.address).1;
            if state.address.starts_with("http://") && !matches!(host, "localhost" | "127.0.0.1" | "[::1]") && !host.ends_with(".localhost") {
                let label = "Inte säker";
                let lw = font.measure(label, 12.0 * s);
                font.draw(canvas, label, text_x, baseline - 1.0 * s, 12.0 * s, rgb(197, 34, 31));
                canvas.fill_rect((text_x + lw + 6.0 * s) as i32, line_top, (1.0 * s).max(1.0) as i32, line_h, TOOLBAR_LINE);
                text_x += lw + 12.0 * s;
            }
            // The whole URL, with its host (who you are talking to) darker than the rest.
            let (before, host, after) = split_host(state.address);
            let dim = if state.loading { MUTED } else { rgb(110, 113, 118) };
            let mut x = text_x;
            for (part, color) in [(before, dim), (host, if state.loading { MUTED } else { TEXT }), (after, dim)] {
                if x >= max_x {
                    break;
                }
                font.draw_clipped(canvas, part, x, baseline, size, color, max_x);
                x += font.measure(part, size);
            }
            *geometry = AddressGeometry { origin: text_x, size, field: (field_x as f32, (field_x + field_w) as f32), star: (0.0, 0.0), info: (0.0, 0.0) };
        }
    }
    if let Some(marked) = state.bookmarked {
        let x1 = (field_x + field_w) as f32 - 2.0 * s;
        let x0 = x1 - star_w;
        let font = fonts.get(key);
        let (glyph, color) = if marked { ("★", FIELD_FOCUS) } else { ("☆", MUTED) };
        let gw = font.measure(glyph, 16.0 * s);
        font.draw(canvas, glyph, x0 + (star_w - gw) / 2.0, baseline + 1.0 * s, 16.0 * s, color);
        geometry.star = (x0, x1);
    }
    let mut right = field_x + field_w;
    if info_w > 0 {
        // With errors, their count (the last part) is red.
        let (plain, alert) = match state.info.rsplit_once(" · ") {
            Some((rest, last)) if state.info_alert => (format!("{rest} · "), last),
            _ if state.info_alert => (String::new(), state.info),
            _ => (state.info.to_string(), ""),
        };
        let font = fonts.get(key);
        let (x, limit) = (right as f32 + 12.0 * s, (right + info_w) as f32 - 4.0 * s);
        font.draw_clipped(canvas, &plain, x, baseline - 1.0 * s, info_size, MUTED, limit);
        let x = x + font.measure(&plain, info_size);
        font.draw_clipped(canvas, alert, x, baseline - 1.0 * s, info_size, rgb(197, 34, 31), limit);
        geometry.info = (right as f32, (right + info_w) as f32);
        right += info_w;
    }
    let font = fonts.get(key);
    if zoom_w > 0 {
        let label = format!("{:.0} %", state.zoom * 100.0);
        let w = font.measure(&label, size);
        font.draw(canvas, &label, right as f32 + (zoom_w as f32 - w) / 2.0, baseline, size, MUTED);
        right += zoom_w;
    }
    if let Some((query, current, count)) = state.find {
        let (fx, fw) = (right + (8.0 * s) as i32, find_w - (8.0 * s) as i32);
        canvas.fill_rect(fx, field_y, fw, field_h, FIELD_BG);
        canvas.stroke_rect(fx, field_y, fw, field_h, FIELD_FOCUS);
        let counter = if query.is_empty() { String::new() } else { format!("{current}/{count}") };
        let counter_w = font.measure(&counter, size);
        let text_x = fx as f32 + 8.0 * s;
        let max_x = (fx + fw) as f32 - counter_w - 16.0 * s;
        let shown = if query.is_empty() { "Sök på sidan" } else { query };
        font.draw_clipped(canvas, shown, text_x, baseline, size, if query.is_empty() { MUTED } else { TEXT }, max_x);
        let caret_x = (text_x + font.measure(query, size).min(max_x - text_x) + 1.0) as i32;
        canvas.fill_rect(caret_x, (baseline - metrics.ascent) as i32, (1.0 * s).max(1.0) as i32, (metrics.ascent + metrics.descent) as i32, TEXT);
        font.draw(canvas, &counter, (fx + fw) as f32 - counter_w - 8.0 * s, baseline, size, if count == 0 && !query.is_empty() { rgb(197, 34, 31) } else { MUTED });
    }
    // The bug report button: a bordered label, so it reads as a button.
    let (bx, bw) = (width - menu_w - bug_w + (4.0 * s) as i32, bug_w - (6.0 * s) as i32);
    canvas.stroke_rect(bx, field_y, bw, field_h, FIELD_BORDER);
    let label_size = 12.0 * s;
    let label_w = font.measure("Bugg", label_size);
    font.draw(canvas, "Bugg", bx as f32 + (bw as f32 - label_w) / 2.0, baseline - 1.0 * s, label_size, rgb(197, 34, 31));
    // The menu button: three dots, on a grey square while the menu is open.
    let (mx, my) = (width - menu_w, field_y);
    if state.menu_open {
        canvas.fill_rect(mx + (4.0 * s) as i32, my, menu_w - (8.0 * s) as i32, field_h, TOOLBAR_LINE);
    }
    let dot = (3.0 * s).max(2.0) as i32;
    let cx = mx + menu_w / 2 - dot / 2;
    let cy = my + field_h / 2 - dot / 2;
    for dy in [-1, 0, 1] {
        canvas.fill_rect(cx, cy + dy * (6.0 * s) as i32, dot, dot, TEXT);
    }
    // The progress bar: a thin line along the toolbar's bottom edge.
    if let Some(done) = state.progress {
        let bar_h = (2.0 * s).max(2.0) as i32;
        let w = (width as f32 * done.clamp(0.02, 1.0)) as i32;
        canvas.fill_rect(0, top + height - bar_h, w, bar_h, rgb(26, 115, 232));
    }
}

#[cfg(test)]
mod scrollbar_tests {
    /// A blur spreads a bright square out, keeps it brightest in the
    /// middle and (away from the edges) keeps the light it had.
    #[test]
    fn blur_spreads_pixels_evenly() {
        let (w, h) = (64usize, 64usize);
        let mut pixels = vec![0u32; w * h];
        for y in 28..36 {
            for x in 28..36 {
                pixels[y * w + x] = 0xff0000;
            }
        }
        blur_pixels(&mut pixels, w, h, 3.0);
        let red = |x: usize, y: usize| (pixels[y * w + x] >> 16) & 0xff;
        assert!(red(32, 32) > red(26, 32) && red(26, 32) > red(20, 32), "{} {} {}", red(32, 32), red(26, 32), red(20, 32));
        assert_eq!(red(2, 2), 0);
        assert_eq!(pixels[32 * w + 32] & 0xffff, 0);
        let total: u32 = pixels.iter().map(|p| (p >> 16) & 0xff).sum();
        assert!((total as i64 - 64 * 255).abs() < 64 * 255 / 5, "{total}");
    }

    use super::*;

    #[test]
    fn border_sides_meet_on_diagonals() {
        // `width: 0; border-top: 5px solid; border-left/right: 5px solid
        // transparent`: the top side is a downward triangle, not a bar.
        let m = border_side(10.0, 5.0, [5.0, 5.0, 0.0, 5.0], 0);
        let at = |x: usize, y: usize| m.coverage[(y - m.dy as usize) * m.w + x - m.dx as usize] as f32 / 255.0;
        assert!(at(5, 0) > 0.99 && at(0, 0) > 0.4, "the top row is full");
        assert!(at(0, 4) < 0.01 && at(9, 4) < 0.01, "the bottom row's ends are empty");
        assert!(at(4, 4) > 0.4 && at(5, 4) > 0.4, "the tip is in the middle");
        // A side's mask covers only its strip.
        let right = border_side(40.0, 30.0, [2.0, 3.0, 2.0, 1.0], 1);
        assert_eq!((right.dx, right.dy, right.h), (37, 0, 30));
        assert!(right.w <= 4);
    }

    #[test]
    fn rounded_border_keeps_per_side_colors() {
        // Large box (9-patch path): grey top/right/bottom + bright blue 4px left border with right radii.
        let mut canvas = Canvas::new(160, 100);
        let mut scaled = ScaledImages::default();
        let grey = (0x404040u32, 255u8);
        let blue = (0x0000ffu32, 255u8);
        paint_round_border_colors(&mut canvas, &mut scaled, 10, 10, 140, 80, [0, 10, 10, 0], [1, 1, 1, 4], [grey, grey, grey, blue]);
        // Left edge midpoint must be blue, not grey.
        assert_eq!(canvas.pixels[50 * 160 + 11] & 0xffffff, 0x0000ff);
        // Top edge midpoint must be grey.
        assert_eq!(canvas.pixels[10 * 160 + 80] & 0xffffff, 0x404040);
        // Small box (fallback ring path): red top, green right, blue bottom, yellow left.
        let mut small = Canvas::new(40, 40);
        paint_round_border_colors(
            &mut small,
            &mut scaled,
            4,
            4,
            32,
            32,
            [6, 6, 6, 6],
            [4, 4, 4, 4],
            [(0xff0000, 255), (0x00ff00, 255), (0x0000ff, 255), (0xffff00, 255)],
        );
        assert_eq!(small.pixels[5 * 40 + 20] & 0xffffff, 0xff0000);
        assert_eq!(small.pixels[20 * 40 + 34] & 0xffffff, 0x00ff00);
        assert_eq!(small.pixels[34 * 40 + 20] & 0xffffff, 0x0000ff);
        assert_eq!(small.pixels[20 * 40 + 5] & 0xffffff, 0xffff00);
    }

    #[test]
    fn scrollbar_thumb_follows_scroll_and_back() {
        let (height, page, scale) = (800.0 + TOOLBAR_HEIGHT, 4000.0, 1.0);
        assert!(Scrollbar::new(height, 700.0, 0.0, scale).is_none(), "a page that fits has no scrollbar");
        let top = Scrollbar::new(height, page, 0.0, scale).unwrap();
        assert_eq!(top.thumb_y, TOOLBAR_HEIGHT);
        assert!((top.thumb_h - 160.0).abs() < 0.01, "thumb is viewport/page of the track: {}", top.thumb_h);
        let max = page - 800.0;
        let mid = Scrollbar::new(height, page, max / 2.0, scale).unwrap();
        assert!((mid.thumb_y - (TOOLBAR_HEIGHT + 320.0)).abs() < 0.01, "{}", mid.thumb_y);
        // Dragging the thumb's top to a place gives back the scroll it shows.
        assert!((mid.fraction_at(mid.thumb_y) - 0.5).abs() < 1e-4);
        assert_eq!(mid.fraction_at(-50.0), 0.0);
        assert_eq!(mid.fraction_at(10_000.0), 1.0);
        // HiDPI: everything scales together.
        let hi = Scrollbar::new(height * 2.0, page, max / 2.0, 2.0).unwrap();
        assert!((hi.thumb_y - mid.thumb_y * 2.0).abs() < 0.01);
        assert!(Scrollbar::hit_x(995.0, 1000.0, 1.0) && !Scrollbar::hit_x(980.0, 1000.0, 1.0));
    }

    #[test]
    fn tabs_keep_a_minimum_width_and_the_shown_one_in_view() {
        // Few tabs: all shown at full width.
        assert_eq!(tab_layout(3, 0, 1100.0), (0, 3, TAB_W));
        // Many: they shrink to the minimum, then the strip scrolls.
        let (first, shown, tw) = tab_layout(40, 0, 1100.0);
        assert_eq!((first, tw), (0, TAB_MIN_W));
        assert!(shown >= 8 && shown < 40);
        let (first, shown, _) = tab_layout(40, 20, 1100.0);
        assert!(first <= 20 && 20 < first + shown);
        let (first, shown, _) = tab_layout(40, 39, 1100.0);
        assert_eq!(first + shown, 40, "the last tab is at the end, not past it");
        // Hits map back to the real tab index.
        let hit = tab_at(5.0, 40, 39, 1100.0, 1.0);
        assert_eq!(hit, Some(TabHit::Select(first)));
        // A window narrower than one tab still shows one.
        assert_eq!(tab_layout(5, 2, 60.0).1, 1);
    }

    #[test]
    fn the_host_is_split_out_of_a_url() {
        assert_eq!(split_host("https://sv.wikipedia.org/wiki/Rust"), ("https://", "sv.wikipedia.org", "/wiki/Rust"));
        assert_eq!(split_host("http://user:pw@localhost:8000/x?y"), ("http://user:pw@", "localhost", ":8000/x?y"));
        assert_eq!(split_host("http://[::1]:80/"), ("http://", "[::1]", ":80/"));
        assert_eq!(split_host("https://example.com"), ("https://", "example.com", ""));
        assert_eq!(split_host("about:blank"), ("", "", "about:blank"));
    }

    #[test]
    fn a_click_lands_between_the_nearest_characters() {
        let mut fonts = FontLibrary::new();
        let size = 14.0;
        let key = ui_font(&mut fonts);
        let w = fonts.get(key).measure("ab", size);
        assert_eq!(offset_at(&mut fonts, "abc", -5.0, size), 0);
        assert_eq!(offset_at(&mut fonts, "abc", w - 0.5, size), 2);
        assert_eq!(offset_at(&mut fonts, "abc", w + 0.5, size), 2);
        assert_eq!(offset_at(&mut fonts, "abc", 1000.0, size), 3);
        assert_eq!(offset_at(&mut fonts, "åb", 1000.0, size), "åb".len());
    }

    #[test]
    fn nine_patch_round_rect_and_border_match_full_masks() {
        let mut scaled = ScaledImages::default();
        // Large enough (> 4096 px) to take the 9-patch fast path, with
        // asymmetric radii and translucent alpha (checks zero double-blending).
        let (w, h) = (120, 80);
        let radii = [16, 8, 20, 12];
        for alpha in [255u8, 128] {
            let mut fast = Canvas::new(140, 100);
            let mut full = Canvas::new(140, 100);
            fast.clear(0xf0f4f8);
            full.clear(0xf0f4f8);
            paint_round_rect(&mut fast, &mut scaled, 10, 10, w, h, radii, rgb(20, 90, 200), alpha);
            let m = MaskKey::Round(w, h, radii).build();
            full.blend_coverage_u8(&m.coverage, m.w, m.h, 10, 10, rgb(20, 90, 200), alpha, None);
            let max_diff = fast
                .pixels
                .iter()
                .zip(&full.pixels)
                .map(|(&a, &b)| [16, 8, 0].into_iter().map(|s| (((a >> s) & 0xff) as i32 - ((b >> s) & 0xff) as i32).abs()).max().unwrap())
                .max()
                .unwrap();
            assert!(max_diff <= 2, "round rect alpha={alpha} max_diff={max_diff}");
        }
        // Rounded border with different border widths per side.
        let widths = [2, 3, 2, 1];
        let mut fast = Canvas::new(140, 100);
        let mut full = Canvas::new(140, 100);
        fast.clear(0xffffff);
        full.clear(0xffffff);
        paint_round_border(&mut fast, &mut scaled, 10, 10, w, h, radii, widths, rgb(40, 40, 40), 180);
        let m = MaskKey::Ring(w, h, radii, widths).build();
        full.blend_coverage_u8(&m.coverage, m.w, m.h, 10, 10, rgb(40, 40, 40), 180, None);
        let max_diff = fast
            .pixels
            .iter()
            .zip(&full.pixels)
            .map(|(&a, &b)| [16, 8, 0].into_iter().map(|s| (((a >> s) & 0xff) as i32 - ((b >> s) & 0xff) as i32).abs()).max().unwrap())
            .max()
            .unwrap();
        assert!(max_diff <= 2, "round border max_diff={max_diff}");
    }

    #[test]
    fn huge_border_radii_do_not_overflow_or_panic() {
        let mut canvas = Canvas::new(220, 120);
        let mut scaled = ScaledImages::default();
        let huge = [i32::MAX, i32::MAX, i32::MAX, i32::MAX];
        assert_eq!(normalize_radii(200, 60, huge), [30, 30, 30, 30]);
        assert_eq!(normalize_radii(200, 60, [1_500_000_000, 1_500_000_000, 0, 0]), [60, 60, 0, 0]);
        paint_round_rect(&mut canvas, &mut scaled, 10, 10, 200, 60, huge, rgb(20, 90, 200), 255);
        paint_round_border(&mut canvas, &mut scaled, 10, 10, 200, 60, huge, [2, 2, 2, 2], rgb(0, 0, 0), 255);
        paint_round_border_colors(&mut canvas, &mut scaled, 10, 10, 200, 60, huge, [2, 3, 2, 3], [(rgb(255, 0, 0), 255); 4]);
        paint_shadow(&mut canvas, &mut scaled, 10, 10, 200, 60, huge, 0, 4, 8, 0, rgb(0, 0, 0), 80);
        // Center of the pill should be painted.
        assert_eq!(canvas.pixels[40 * 220 + 110], rgb(20, 90, 200));
    }

    #[test]
    fn downsampled_backdrop_blur_spreads_light_within_box() {
        for sigma in [2.0f32, 6.0, 20.0] {
            let mut canvas = Canvas::new(160, 120);
            canvas.clear(0x101010);
            canvas.fill_rect(60, 40, 40, 40, 0xffffff);
            blur_backdrop(&mut canvas, (40, 20, 120, 100), 40, 20, 120, 100, sigma);
            // Outside the backdrop box the canvas is untouched.
            assert_eq!(canvas.pixels[10 * 160 + 10], 0x101010);
            // Centre is brighter than just outside the white square, which in
            // turn got light from the blur.
            let r = |x: usize, y: usize| (canvas.pixels[y * 160 + x] >> 16) & 0xff;
            assert!(r(80, 60) > r(58, 60), "sigma={sigma}: center={} edge={}", r(80, 60), r(58, 60));
            assert!(r(58, 60) > 0x10, "sigma={sigma}: light spread to (58,60)={}", r(58, 60));
        }
    }

    #[test]
    fn inline_svg_fingerprint_changes_when_svg_mutates() {
        let mut dom = slop_html::parse("<svg id=icon viewBox='0 0 24 24'></svg>");
        let svg = dom.descendants(slop_html::Document::ROOT).find(|&n| dom.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        let before = inline_svg_fingerprint(&dom, svg);
        let path = dom.create_element("path");
        dom.set_attribute(path, "d", "M0 0h24v24H0z");
        dom.insert_before(svg, path, None);
        let after = inline_svg_fingerprint(&dom, svg);
        assert_ne!(before, after);
    }

    /// clip-path: polygon() on the software path, as the GPU path draws it:
    /// a triangle of the box shows, the rest of the box does not.
    #[test]
    fn polygon_clip_path_cuts_the_layer_on_cpu() {
        let mut canvas = Canvas::new(100, 100);
        let mut fonts = FontLibrary::new();
        let mut scaled = ScaledImages::default();
        let t = slop_layout::Transform {
            node: None,
            owner: None,
            bounds: [0.0, 0.0, 100.0, 100.0],
            origin: [50.0, 50.0],
            matrix: [1.0, 0.0, 0.0, 1.0],
            matrix3d: None,
            translate: [0.0, 0.0],
            opacity: None,
            filter: None,
            blur: 0.0,
            shadow: None,
            blend_mode: slop_style::BlendMode::Normal,
            clip_polygon: Some(std::rc::Rc::new((false, vec![[0.0, 0.0], [100.0, 0.0], [0.0, 100.0]]))),
            mask: None,
            preserve_3d: false,
            backface_hidden: false,
            parent_persp: None,
        };
        let items = vec![
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 100.0, h: 100.0, color: 0xffffff, alpha: 255, node: None },
            DisplayItem::PushTransform(Box::new(t)),
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 100.0, h: 100.0, color: 0x00ff00, alpha: 255, node: None },
            DisplayItem::PopTransform,
        ];
        paint_items(&mut canvas, &mut fonts, &items, &PageImages::default(), &mut scaled, 0.0, 1.0, (0, 0, 100, 100));
        assert_eq!(canvas.pixels[20 * 100 + 20] & 0xffffff, 0x00ff00, "inside the triangle");
        assert_eq!(canvas.pixels[80 * 100 + 80] & 0xffffff, 0xffffff, "outside it");
    }

    #[test]
    fn inset_shadow_skip_rect_is_strictly_zero_coverage() {
        for (blur_px, spread, dx, dy) in [(0, 0, 0, 1), (8, 2, 2, 4), (16, 0, -3, 2)] {
            let m = MaskKey::InsetShadow(240, 110, [14, 14, 14, 14], dx, dy, blur_px, spread).build();
            let (sx0, sy0, sx1, sy1) = m.skip.expect("expected non-empty interior skip rect");
            for py in sy0..sy1 {
                for px in sx0..sx1 {
                    assert_eq!(
                        m.coverage[py * m.w + px],
                        0,
                        "non-zero inset coverage inside skip rect at ({px},{py}) for blur={blur_px}"
                    );
                }
            }
        }
    }

    #[test]
    fn rounded_push_clip_rounds_corner_pixels_on_cpu() {
        let mut canvas = Canvas::new(100, 100);
        let mut fonts = FontLibrary::new();
        let mut scaled = ScaledImages::default();
        let items = vec![
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 100.0, h: 100.0, color: 0xffffff, alpha: 255, node: None },
            DisplayItem::PushClip { x: 10.0, y: 10.0, w: 60.0, h: 60.0, radii: [20.0; 4], corner_shape: [1.0; 4], positioned: false },
            DisplayItem::Rect { x: 10.0, y: 10.0, w: 60.0, h: 60.0, color: 0xff0000, alpha: 255, node: None },
            DisplayItem::PopClip,
        ];
        paint_items(&mut canvas, &mut fonts, &items, &PageImages::default(), &mut scaled, 0.0, 1.0, (0, 0, 100, 100));
        // Inside centre is red; outer corner (10,10) is clipped back to white!
        assert_eq!(canvas.pixels[40 * 100 + 40] & 0xffffff, 0xff0000);
        assert_eq!(canvas.pixels[10 * 100 + 10] & 0xffffff, 0xffffff);
    }

    #[test]
    fn mix_blend_mode_and_isolation_on_cpu() {
        let mk_t = |mode: slop_style::BlendMode| slop_layout::Transform {
            node: None,
            owner: None,
            bounds: [0.0, 0.0, 50.0, 50.0],
            origin: [25.0, 25.0],
            matrix: [1.0, 0.0, 0.0, 1.0],
            matrix3d: None,
            translate: [0.0, 0.0],
            opacity: None,
            filter: None,
            blur: 0.0,
            shadow: None,
            blend_mode: mode,
            clip_polygon: None,
            mask: None,
            preserve_3d: false,
            backface_hidden: false,
            parent_persp: None,
        };
        let run = |items: Vec<DisplayItem>| -> u32 {
            let mut canvas = Canvas::new(50, 50);
            let mut fonts = FontLibrary::new();
            let mut scaled = ScaledImages::default();
            paint_items(&mut canvas, &mut fonts, &items, &PageImages::default(), &mut scaled, 0.0, 1.0, (0, 0, 50, 50));
            canvas.pixels[25 * 50 + 25] & 0xffffff
        };
        // Multiply: red (0xff0000) * lime (0x00ff00) = black (0x000000).
        let mul = run(vec![
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0xff0000, alpha: 255, node: None },
            DisplayItem::PushTransform(Box::new(mk_t(slop_style::BlendMode::Multiply))),
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0x00ff00, alpha: 255, node: None },
            DisplayItem::PopTransform,
        ]);
        assert_eq!(mul, 0x000000);
        // Screen: red + lime = yellow (0xffff00).
        let scr = run(vec![
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0xff0000, alpha: 255, node: None },
            DisplayItem::PushTransform(Box::new(mk_t(slop_style::BlendMode::Screen))),
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0x00ff00, alpha: 255, node: None },
            DisplayItem::PopTransform,
        ]);
        assert_eq!(scr, 0xffff00);
        // Difference: white - red = cyan (0x00ffff).
        let diff = run(vec![
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0xffffff, alpha: 255, node: None },
            DisplayItem::PushTransform(Box::new(mk_t(slop_style::BlendMode::Difference))),
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0xff0000, alpha: 255, node: None },
            DisplayItem::PopTransform,
        ]);
        assert_eq!(diff, 0x00ffff);
        // PlusLighter: 0x400000 + 0x400000 = 0x800000.
        let plus = run(vec![
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0x400000, alpha: 255, node: None },
            DisplayItem::PushTransform(Box::new(mk_t(slop_style::BlendMode::PlusLighter))),
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0x400000, alpha: 255, node: None },
            DisplayItem::PopTransform,
        ]);
        assert_eq!(plus, 0x800000);
        // Isolation: an isolated group prevents inner multiply from blending with the red backdrop behind it.
        let iso = run(vec![
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0xff0000, alpha: 255, node: None },
            DisplayItem::PushTransform(Box::new(mk_t(slop_style::BlendMode::Normal))),
            DisplayItem::PushTransform(Box::new(mk_t(slop_style::BlendMode::Multiply))),
            DisplayItem::Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0, color: 0x00ff00, alpha: 255, node: None },
            DisplayItem::PopTransform,
            DisplayItem::PopTransform,
        ]);
        assert_eq!(iso, 0x00ff00);
    }
}

#[cfg(test)]
mod video_hole_tests {
    use super::*;

    fn video(node: NodeId) -> DisplayItem {
        DisplayItem::Image { x: 10.0, y: 10.0, w: 200.0, h: 100.0, node, alpha: 255, radii: [0.0; 4], full: [10.0, 10.0, 200.0, 100.0] }
    }

    /// Paint `items` on a white 300×200 canvas with node 7 drawn by the
    /// browser; returns the canvas and the holes left.
    fn paint(items: Vec<DisplayItem>) -> (Canvas, Vec<(NodeId, Clip, [f32; 4])>) {
        let mut canvas = Canvas::new(300, 200);
        canvas.clear(0xffffff);
        let mut fonts = FontLibrary::new();
        let mut scaled = ScaledImages::default();
        scaled.punch.insert(7);
        let content = (0, 0, 300, 200);
        canvas.set_clip(Some(content));
        paint_items(&mut canvas, &mut fonts, &items, &PageImages::default(), &mut scaled, 0.0, 1.0, content);
        (canvas, std::mem::take(&mut scaled.holes))
    }

    #[test]
    fn a_video_drawn_by_the_browser_leaves_a_hole() {
        let (canvas, holes) = paint(vec![video(7)]);
        assert_eq!(holes.len(), 1);
        assert_eq!(holes[0].1, (10, 10, 200, 100));
        assert!(hole_is_intact(&canvas, holes[0].1));
        // Outside it the page is as painted.
        assert_eq!(canvas.pixels[5 * 300 + 5], 0xffffff);
    }

    #[test]
    fn anything_painted_over_the_hole_shows() {
        // A translucent bar over the video, as player controls are.
        let bar = DisplayItem::Rect { x: 20.0, y: 80.0, w: 100.0, h: 10.0, color: 0x000000, alpha: 80, node: None };
        let (canvas, holes) = paint(vec![video(7), bar]);
        assert!(!hole_is_intact(&canvas, holes[0].1));
    }

    #[test]
    fn an_empty_rounded_clip_leaves_the_hole_alone() {
        // A rounded box over the video with nothing visible in it (YouTube's
        // hidden play button): restoring its corners must not touch the hole.
        let items = vec![
            video(7),
            DisplayItem::PushClip { x: 30.0, y: 30.0, w: 40.0, h: 40.0, radii: [12.0; 4], corner_shape: [1.0; 4], positioned: true },
            DisplayItem::PopClip,
        ];
        let (canvas, holes) = paint(items);
        assert!(hole_is_intact(&canvas, holes[0].1));
    }

    #[test]
    fn a_rounded_corner_around_the_video_is_allowed() {
        let mut canvas = Canvas::new(300, 200);
        canvas.fill_rect(10, 10, 200, 100, VIDEO_HOLE);
        // The page painted back in the top-left corner, as a rounded clip does.
        canvas.fill_rect(10, 10, 6, 6, 0xffffff);
        assert!(hole_is_intact(&canvas, (10, 10, 200, 100)));
        // But not in the middle of an edge.
        canvas.fill_rect(100, 10, 6, 6, 0xffffff);
        assert!(!hole_is_intact(&canvas, (10, 10, 200, 100)));
    }

    #[test]
    fn a_translucent_video_is_painted_here() {
        let mut v = video(7);
        if let DisplayItem::Image { alpha, .. } = &mut v {
            *alpha = 128;
        }
        let (_, holes) = paint(vec![v]);
        assert!(holes.is_empty());
    }

    #[test]
    fn translucent_overlay_preserves_premultiplied_alpha_over_hole() {
        // Translucent caption bar (rgba(0,0,0,191)) then semi-transparent white
        // overlay (rgba(255,255,255,128)) over VIDEO_HOLE must carry exact
        // premultiplied RGB and inv_alpha in the top byte.
        let bar = DisplayItem::Rect { x: 20.0, y: 20.0, w: 60.0, h: 20.0, color: 0x000000, alpha: 191, node: None };
        let hi = DisplayItem::Rect { x: 30.0, y: 25.0, w: 20.0, h: 10.0, color: 0xffffff, alpha: 128, node: None };
        let (canvas, holes) = paint(vec![video(7), bar, hi]);
        assert_eq!(holes.len(), 1);
        // Untouched hole pixel: inv_alpha = 255, rgb = 0.
        assert_eq!(canvas.pixels[15 * 300 + 15], VIDEO_HOLE);
        // Dark translucent bar: inv_alpha = 255 - 191 = 64, rgb = 0.
        let p_bar = canvas.pixels[22 * 300 + 22];
        assert_eq!(p_bar >> 24, 64);
        assert_eq!(p_bar & 0x00ff_ffff, 0);
        // White 50% over dark 75% bar: inv_alpha = round(64 * 127 / 255) = 32, premul rgb = 128.
        let p_hi = canvas.pixels[28 * 300 + 35];
        assert_eq!(p_hi >> 24, 32);
        assert_eq!((p_hi >> 16) & 0xff, 128);
        assert_eq!((p_hi >> 8) & 0xff, 128);
        assert_eq!(p_hi & 0xff, 128);
    }

    #[test]
    fn animated_picture_decodes_and_advances_frames() {
        // Minimal 1x1 2-frame looping GIF89a (frame 0 red, 50 ms; frame 1 blue, 50 ms).
        let gif: &[u8] = &[
            b'G', b'I', b'F', b'8', b'9', b'a',
            1, 0, 1, 0, 0x80, 0, 0, // 1x1, 2-color GCT
            255, 0, 0, 0, 0, 255,   // palette: [red, blue]
            0x21, 0xff, 0x0b, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0',
            3, 1, 0, 0, 0,          // loop forever (0)
            0x21, 0xf9, 4, 0, 5, 0, 0, 0, // GCE: 50 ms delay
            0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 0x01, 0, // frame 0: color 0 (red)
            0x21, 0xf9, 4, 0, 5, 0, 0, 0, // GCE: 50 ms delay
            0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4c, 0x01, 0, // frame 1: color 1 (blue)
            0x3b,
        ];
        let mut pic = Picture::decode(gif).expect("decode 2-frame GIF");
        assert_eq!(&pic.image.rgba[..4], &[255, 0, 0, 255]);
        let anim = pic.animation.as_mut().expect("animation present");
        assert_eq!(anim.frames.len(), 2);
        let t0 = anim.frame_started;
        assert!(anim.advance(t0 + std::time::Duration::from_millis(10)).is_none());
        let f1 = anim.advance(t0 + std::time::Duration::from_millis(60)).expect("frame 1 due");
        assert_eq!(&f1.rgba[..4], &[0, 0, 255, 255]);
        let f0 = anim.advance(t0 + std::time::Duration::from_millis(120)).expect("loops back to frame 0");
        assert_eq!(&f0.rgba[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn preserve_3d_intersecting_planes_z_sort_per_pixel() {
        // Two 100x100 planes centered at (150, 100):
        // - Red plane rotated +45deg around Y: left half (x < 150) has z < 0, right half (x > 150) has z > 0.
        // - Green plane rotated -45deg around Y: left half (x < 150) has z > 0, right half (x > 150) has z < 0.
        // Per-pixel Z sorting must show green on the left half and red on the right half.
        let (s, c) = (std::f32::consts::FRAC_PI_4.sin(), std::f32::consts::FRAC_PI_4.cos());
        let rot_y = |sin: f32, cos: f32| -> [f32; 16] {
            [
                cos, 0.0, -sin, 0.0,
                0.0, 1.0, 0.0, 0.0,
                sin, 0.0, cos, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ]
        };
        let mk_tf = |m3d: [f32; 16], preserve_3d: bool| slop_layout::Transform {
            node: None,
            owner: None,
            bounds: [100.0, 50.0, 100.0, 100.0],
            origin: [150.0, 100.0],
            matrix: [1.0, 0.0, 0.0, 1.0],
            matrix3d: Some(m3d),
            translate: [0.0, 0.0],
            opacity: None,
            filter: None,
            blur: 0.0,
            shadow: None,
            blend_mode: slop_style::BlendMode::Normal,
            clip_polygon: None,
            mask: None,
            preserve_3d,
            backface_hidden: false,
            parent_persp: None,
        };
        let items = vec![
            DisplayItem::PushTransform(Box::new(mk_tf(slop_style::IDENTITY_4X4, true))),
            DisplayItem::PushTransform(Box::new(mk_tf(rot_y(s, c), false))),
            DisplayItem::Rect { x: 100.0, y: 50.0, w: 100.0, h: 100.0, color: 0xff0000, alpha: 255, node: None },
            DisplayItem::PopTransform,
            DisplayItem::PushTransform(Box::new(mk_tf(rot_y(-s, c), false))),
            DisplayItem::Rect { x: 100.0, y: 50.0, w: 100.0, h: 100.0, color: 0x00ff00, alpha: 255, node: None },
            DisplayItem::PopTransform,
            DisplayItem::PopTransform,
        ];
        let (canvas, _) = paint(items);
        // Right side (x = 175, y = 100): red plane (+45deg around Y -> x'=x*c, z'=-x*s? Wait:
        // in CSS rotateY(+45deg), (x, 0, 0) -> (x*c, 0, -x*s): for x < 0, z > 0 (red in front on left);
        // for x > 0, z < 0 (green in front on right).
        let left_px = canvas.pixels[100 * 300 + 130];
        let right_px = canvas.pixels[100 * 300 + 170];
        assert_eq!(left_px & 0x00ff_ffff, 0xff0000, "left half should be red (z > 0), got {left_px:#010x}");
        assert_eq!(right_px & 0x00ff_ffff, 0x00ff00, "right half should be green (z > 0), got {right_px:#010x}");
    }

    #[test]
    fn fast_backdrop_and_blur_rgba_f32_preserve_constant_and_spread() {
        // Constant buffer with edge_clamp=true must stay invariant across all sigma tiers.
        for sigma in [1.0f32, 2.5, 6.0, 12.0] {
            let (w, h) = (64, 48);
            let mut buf = vec![[0.25, 0.5, 0.75, 1.0]; w * h];
            blur_rgba_f32(&mut buf, w, h, sigma, true);
            for &[r, g, b, a] in &buf {
                assert!((r - 0.25).abs() < 1e-4 && (g - 0.5).abs() < 1e-4 && (b - 0.75).abs() < 1e-4 && (a - 1.0).abs() < 1e-4);
            }
            // Bright square in dark field must spread light smoothly.
            let mut img = vec![[0.1, 0.1, 0.1, 1.0]; w * h];
            for y in 16..32 {
                for x in 24..40 {
                    img[y * w + x] = [1.0, 1.0, 1.0, 1.0];
                }
            }
            blur_rgba_f32(&mut img, w, h, sigma, false);
            assert!(img[24 * w + 32][0] > img[24 * w + 22][0], "sigma={sigma}");
            assert!(img[24 * w + 22][0] > 0.12, "sigma={sigma} light spread={}", img[24 * w + 22][0]);
        }
    }

    #[test]
    fn fast_drop_shadow_matches_reference_filter_chain() {
        let (w, h) = (120, 80);
        let mut fast = Canvas::new(w, h);
        fast.clear(VIDEO_HOLE);
        fast.fill_rect(30, 20, 60, 40, rgb(30, 60, 120));
        // Semi-transparent strip to verify translucent foreground + shadow dst-over.
        fast.blend_rect(25, 25, 10, 30, rgb(200, 50, 50), 128);

        let ops = [slop_style::FilterOp::DropShadow {
            x: 4.0,
            y: 6.0,
            blur: 8.0,
            color: slop_style::Color { r: 56, g: 189, b: 248, a: 160 },
        }];
        let mut reference: Vec<[f32; 4]> = fast
            .pixels
            .iter()
            .map(|&p| {
                if p == VIDEO_HOLE {
                    [0.0; 4]
                } else {
                    [
                        ((p >> 16) & 0xff) as f32 / 255.0,
                        ((p >> 8) & 0xff) as f32 / 255.0,
                        (p & 0xff) as f32 / 255.0,
                        (255 - (p >> 24)) as f32 / 255.0,
                    ]
                }
            })
            .collect();
        apply_filter_chain(&mut reference, w, h, &ops, 1.0, [0.0, 0.0, w as f32, h as f32], false);
        apply_canvas_filter_chain(&mut fast, &ops, 1.0, [0.0, 0.0, w as f32, h as f32]);

        let mut max_diff = 0i32;
        for (&p, s) in fast.pixels.iter().zip(reference.iter()) {
            let ref_a = (s[3].clamp(0.0, 1.0) * 255.0).round() as i32;
            let ref_r = (s[0].clamp(0.0, 1.0) * 255.0).round().min(ref_a as f32) as i32;
            let ref_g = (s[1].clamp(0.0, 1.0) * 255.0).round().min(ref_a as f32) as i32;
            let ref_b = (s[2].clamp(0.0, 1.0) * 255.0).round().min(ref_a as f32) as i32;
            let got_a = (255 - (p >> 24)) as i32;
            let got_r = ((p >> 16) & 0xff) as i32;
            let got_g = ((p >> 8) & 0xff) as i32;
            let got_b = (p & 0xff) as i32;
            max_diff = max_diff
                .max((got_a - ref_a).abs())
                .max((got_r - ref_r).abs())
                .max((got_g - ref_g).abs())
                .max((got_b - ref_b).abs());
        }
        assert!(max_diff <= 2, "drop-shadow fast path diverged by {max_diff} LSB");
        // Verify shadow actually appeared below the opaque rect.
        let shadow_px = fast.pixels[65 * w + 60];
        assert_ne!(shadow_px, VIDEO_HOLE, "expected drop-shadow pixels below box");
        assert!(255 - (shadow_px >> 24) > 20);
    }

    #[test]
    fn empty_offscreen_clip_skips_content_but_preserves_nested_fixed() {
        let items = vec![
            // Completely offscreen clip (y = 1000..1100 in 300x200 viewport).
            DisplayItem::PushClip { x: 0.0, y: 1000.0, w: 200.0, h: 100.0, radii: [0.0; 4], corner_shape: [1.0; 4], positioned: false },
            DisplayItem::Rect { x: 10.0, y: 10.0, w: 50.0, h: 50.0, color: 0xff0000, alpha: 255, node: None },
            DisplayItem::PushFixed,
            DisplayItem::Rect { x: 20.0, y: 20.0, w: 30.0, h: 30.0, color: 0x00ff00, alpha: 255, node: None },
            DisplayItem::PopFixed,
            DisplayItem::PopClip,
        ];
        let (canvas, _) = paint(items);
        // Red rect was clipped out; green fixed rect escaped clip and painted.
        assert_eq!(canvas.pixels[12 * 300 + 12], 0xffffff);
        assert_eq!(canvas.pixels[30 * 300 + 30], 0x00ff00);
    }

    #[test]
    fn identity_transform_layer_blit_handles_opacity_and_filter() {
        let mk = |opacity: Option<f32>, filter: Option<std::sync::Arc<[slop_style::FilterOp]>>| slop_layout::Transform {
            node: None,
            owner: None,
            bounds: [20.0, 20.0, 60.0, 40.0],
            origin: [50.0, 40.0],
            matrix: [1.0, 0.0, 0.0, 1.0],
            matrix3d: None,
            translate: [10.0, 5.0],
            opacity,
            filter,
            blur: 0.0,
            shadow: None,
            blend_mode: slop_style::BlendMode::Normal,
            clip_polygon: None,
            mask: None,
            preserve_3d: false,
            backface_hidden: false,
            parent_persp: None,
        };
        let items = vec![
            DisplayItem::PushTransform(Box::new(mk(Some(0.5), None))),
            DisplayItem::Rect { x: 20.0, y: 20.0, w: 60.0, h: 40.0, color: 0x0000ff, alpha: 255, node: None },
            DisplayItem::PopTransform,
        ];
        let (canvas, _) = paint(items);
        // Translated to (30, 25)..(90, 65) at 50% opacity over white (0xffffff) -> ~0x8080ff.
        let p = canvas.pixels[40 * 300 + 50];
        let (r, g, b) = ((p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
        assert!((r as i32 - 127).abs() <= 2 && (g as i32 - 127).abs() <= 2 && b >= 253, "got rgb=({r},{g},{b})");
        // Untouched outside translated rect.
        assert_eq!(canvas.pixels[22 * 300 + 22], 0xffffff);
    }

    #[test]
    fn horizontal_push_scroll_and_pure_translate_shift_x_and_y() {
        let mut live = HashMap::new();
        live.insert(7, slop_layout::ScrollOffset::new(40.0, 15.0));
        let items = vec![
            DisplayItem::PushClip { x: 10.0, y: 10.0, w: 120.0, h: 80.0, radii: [0.0; 4], corner_shape: [1.0; 4], positioned: false },
            DisplayItem::PushScroll {
                node: 7,
                baked: slop_layout::ScrollOffset::default(),
                multiplier: slop_layout::ScrollOffset::new(-1.0, -1.0),
                positioned: false,
            },
            DisplayItem::Rect { x: 60.0, y: 30.0, w: 30.0, h: 20.0, color: 0xff0000, alpha: 255, node: None },
            DisplayItem::PopScroll,
            DisplayItem::PopClip,
            // Pure 2D translate layer painted via direct zero-clone scroll_x/scroll_y offset.
            DisplayItem::PushTransform(Box::new(slop_layout::Transform {
                node: None,
                owner: Some(9),
                bounds: [150.0, 20.0, 30.0, 20.0],
                origin: [165.0, 30.0],
                matrix: [1.0, 0.0, 0.0, 1.0],
                matrix3d: None,
                translate: [12.0, 18.0],
                opacity: None,
                filter: None,
                blur: 0.0,
                shadow: None,
                blend_mode: slop_style::BlendMode::Normal,
                clip_polygon: None,
                mask: None,
                preserve_3d: false,
                backface_hidden: false,
                parent_persp: None,
            })),
            DisplayItem::Rect { x: 150.0, y: 20.0, w: 30.0, h: 20.0, color: 0x00aa00, alpha: 255, node: None },
            DisplayItem::PopTransform,
        ];
        let mut canvas = Canvas::new(300, 200);
        canvas.clear(0xffffff);
        let mut fonts = FontLibrary::new();
        let mut scaled = ScaledImages::default();
        let content = (0, 0, 300, 200);
        canvas.set_clip(Some(content));
        let images = PageImages { element_scroll: Some(&live), ..PageImages::default() };
        paint_items(&mut canvas, &mut fonts, &items, &images, &mut scaled, 0.0, 1.0, content);
        // Scrolled red rect moved from (60, 30)..(90, 50) by (-40, -15) -> (20, 15)..(50, 35).
        assert_eq!(canvas.pixels[25 * 300 + 35], 0xff0000);
        assert_eq!(canvas.pixels[40 * 300 + 75], 0xffffff);
        // Pure-translated green rect moved from (150, 20)..(180, 40) by (+12, +18) -> (162, 38)..(192, 58).
        assert_eq!(canvas.pixels[48 * 300 + 175], 0x00aa00);
        assert_eq!(canvas.pixels[25 * 300 + 155], 0xffffff);
    }

    #[test]
    fn static_filtered_layer_cache_matches_uncached_across_scroll() {
        let html = r#"<!doctype html><style>
            body { margin: 0; background: #0d1117; }
            .card {
                width: 140px; height: 80px; margin: 20px; border-radius: 12px;
                background: linear-gradient(135deg, #1e293b, #0f172a);
                box-shadow: 0 6px 16px rgba(0,0,0,0.6), inset 0 1px 0 rgba(255,255,255,0.15);
                filter: drop-shadow(0 4px 8px rgba(56,189,248,0.35));
                overflow: hidden;
            }
            .badge {
                width: 30px; height: 30px; margin: 8px;
                background: #38bdf8;
                clip-path: polygon(50% 0%, 100% 50%, 50% 100%, 0% 50%);
                opacity: 0.85;
            }
        </style><div class="card"><div class="badge"></div></div>"#;
        let dom = slop_html::parse(html);
        let author: Vec<slop_style::AuthorSheet> = dom
            .descendants(slop_html::Document::ROOT)
            .filter(|&n| dom.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| slop_style::AuthorSheet {
                sheet: std::sync::Arc::new(slop_css::parse_stylesheet(&dom.text_content(n))),
                media: None,
                scope: None,
                owner_parent: None,
            })
            .collect();
        let styles = slop_style::style_document(&dom, &author, &slop_css::MediaEnv { width: 300.0, height: 200.0, device_pixel_ratio: 1.0 });
        let mut fonts = FontLibrary::new();
        let mut layout = slop_layout::layout(&dom, &styles, &mut fonts, 300.0);
        let images = PageImages::default();

        // Paint at scroll_y = 0 (populates cache) and scroll_y = 15 (cache hit).
        let mut cached_scaled = ScaledImages::default();
        let mut c0 = Canvas::new(300, 200);
        paint_viewport(&mut c0, &mut fonts, &layout, &images, &mut cached_scaled, 0.0, 1.0, 0);
        assert!(!cached_scaled.layer_cache.is_empty(), "expected filtered card layer to be cached");

        let mut c_hit = Canvas::new(300, 200);
        paint_viewport(&mut c_hit, &mut fonts, &layout, &images, &mut cached_scaled, 15.0, 1.0, 0);

        // Fresh uncached ScaledImages at scroll_y = 15 must be bit-for-bit identical.
        let mut c_ref = Canvas::new(300, 200);
        let mut fresh_scaled = ScaledImages::default();
        paint_viewport(&mut c_ref, &mut fonts, &layout, &images, &mut fresh_scaled, 15.0, 1.0, 0);
        assert_eq!(c_hit.pixels, c_ref.pixels, "cached filtered layer must match uncached paint bit-for-bit");

        // Bumping layout.revision must invalidate the layer cache cleanly.
        layout.revision = layout.revision.wrapping_add(1);
        let mut c_after = Canvas::new(300, 200);
        paint_viewport(&mut c_after, &mut fonts, &layout, &images, &mut cached_scaled, 15.0, 1.0, 0);
        assert_eq!(c_after.pixels, c_ref.pixels);
    }

    #[test]
    fn fast_u32_backdrop_color_matrix_matches_f32_filter_chain() {
        let ops = [
            slop_style::FilterOp::Saturate(1.4),
            slop_style::FilterOp::Brightness(0.92),
            slop_style::FilterOp::Contrast(1.15),
            slop_style::FilterOp::HueRotate(25.0),
        ];
        assert!(can_fast_u32_backdrop(&ops));
        assert!(!can_fast_u32_backdrop(&[slop_style::FilterOp::Opacity(0.5)]));
        let (w, h) = (32usize, 16usize);
        let mut fast = Canvas::new(w, h);
        let mut ref_buf = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 8) & 0xff) as u32;
                let g = ((y * 16) & 0xff) as u32;
                let b = (((x + y) * 7) & 0xff) as u32;
                fast.pixels[y * w + x] = (r << 16) | (g << 8) | b;
                ref_buf.push([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]);
            }
        }
        for op in &ops {
            let (mat, _) = op.color_matrix().unwrap();
            apply_color_matrix_u32(&mut fast, 0, 0, w as i32, h as i32, &mat);
        }
        apply_filter_chain(&mut ref_buf, w, h, &ops, 1.0, [0.0, 0.0, w as f32, h as f32], true);
        for i in 0..w * h {
            let p = fast.pixels[i];
            let fr = ((p >> 16) & 0xff) as i32;
            let fg = ((p >> 8) & 0xff) as i32;
            let fb = (p & 0xff) as i32;
            let rr = (ref_buf[i][0].clamp(0.0, 1.0) * 255.0).round() as i32;
            let rg = (ref_buf[i][1].clamp(0.0, 1.0) * 255.0).round() as i32;
            let rb = (ref_buf[i][2].clamp(0.0, 1.0) * 255.0).round() as i32;
            assert!(
                (fr - rr).abs() <= 2 && (fg - rg).abs() <= 2 && (fb - rb).abs() <= 2,
                "pixel {i}: fast=({fr},{fg},{fb}) ref=({rr},{rg},{rb})"
            );
        }
    }

    #[test]
    fn inset_shadow_skip_matches_full_blend() {
        let mut scaled = ScaledImages::default();
        for &(w, h, radii, dx, dy, blur, spread) in &[
            (120, 60, [14, 14, 14, 14], 0, 1, 0, 0),
            (120, 60, [10, 10, 10, 10], 2, 3, 6, 1),
            (100, 50, [0, 0, 0, 0], 0, 0, 8, 2),
        ] {
            let m = scaled.mask(MaskKey::InsetShadow(w, h, radii, dx, dy, blur, spread));
            assert!(m.skip.is_some(), "expected non-empty skip rect for inset shadow {w}x{h} blur={blur}");
            let mut with_skip = Canvas::new(140, 80);
            let mut without_skip = Canvas::new(140, 80);
            with_skip.pixels.fill(0x001e_293b);
            without_skip.pixels.fill(0x001e_293b);
            with_skip.blend_coverage_u8(&m.coverage, m.w, m.h, 10, 10, 0x00ff_ffff, 31, m.skip);
            without_skip.blend_coverage_u8(&m.coverage, m.w, m.h, 10, 10, 0x00ff_ffff, 31, None);
            assert_eq!(with_skip.pixels, without_skip.pixels, "inset shadow skip must match full blend bit-for-bit");
        }
    }

    #[test]
    fn display_index_and_scroll_blit_match_full_paint_bit_exact() {
        let mut body = String::from(
            r#"<!doctype html><style>
            body { margin: 0; background: #0d1117; color: #e6edf3; font-family: sans-serif; }
            .topbar { position: sticky; top: 0; height: 36px; background: #161b22; border-bottom: 1px solid #30363d; padding: 6px 12px; z-index: 20; }
            .glass { position: fixed; top: 36px; left: 0; right: 0; height: 34px; background: rgba(15,23,42,0.55); backdrop-filter: blur(8px) saturate(1.4); z-index: 15; padding: 6px 12px; }
            .badge { position: fixed; bottom: 8px; right: 10px; background: #1f6feb; padding: 4px 8px; border-radius: 6px; z-index: 30; }
            .sec-hdr { position: sticky; top: 70px; height: 24px; background: #21262d; padding: 2px 10px; z-index: 5; }
            .card {
                margin: 10px 14px; padding: 10px; border-radius: 10px;
                background: linear-gradient(135deg, #1e293b, #0f172a);
                box-shadow: 0 4px 12px rgba(0,0,0,0.55), inset 0 1px 0 rgba(255,255,255,0.12);
                filter: drop-shadow(0 3px 6px rgba(56,189,248,0.28));
                overflow: hidden;
            }
            .frost-card {
                margin: 10px 14px; height: 50px; border-radius: 8px;
                background: rgba(56,189,248,0.2); backdrop-filter: blur(6px);
            }
            .inner-scroller { height: 110px; overflow-y: auto; margin: 10px 14px; border: 1px solid #30363d; }
            .inner-row { height: 22px; padding: 2px 6px; border-bottom: 1px solid #21262d; }
            </style><div class="topbar">Sticky Topbar</div><div class="glass">Frosted Glass Fixed</div>"#,
        );
        body.push_str("<div class=\"inner-scroller\">");
        for i in 0..80 {
            body.push_str(&format!("<div class=\"inner-row\">Inner message #{i}</div>"));
        }
        body.push_str("</div>");
        for s in 0..4 {
            body.push_str(&format!("<section><div class=\"sec-hdr\">Section #{s}</div>"));
            for i in 0..12 {
                if s == 1 && i == 2 {
                    body.push_str("<div class=\"frost-card\">Scrolled backdrop</div>");
                } else {
                    body.push_str(&format!("<div class=\"card\">Card {s}-{i}: shadow + filter + clip</div>"));
                }
            }
            body.push_str("</section>");
        }
        body.push_str("<div class=\"badge\">Fixed Pill</div>");

        let dom = slop_html::parse(&body);
        let author: Vec<slop_style::AuthorSheet> = dom
            .descendants(slop_html::Document::ROOT)
            .filter(|&n| dom.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| slop_style::AuthorSheet {
                sheet: std::sync::Arc::new(slop_css::parse_stylesheet(&dom.text_content(n))),
                media: None,
                scope: None,
                owner_parent: None,
            })
            .collect();
        let (vw, vh) = (360usize, 320usize);
        let styles = slop_style::style_document(&dom, &author, &slop_css::MediaEnv { width: vw as f32, height: vh as f32, device_pixel_ratio: 1.0 });
        let mut fonts = FontLibrary::new();
        let layout = slop_layout::layout(&dom, &styles, &mut fonts, vw as f32);
        assert!(layout.items.len() >= DISPLAY_INDEX_MIN_ITEMS, "test page must exercise DisplayIndex");
        let images = PageImages::default();

        // 1. Verify indexed paint matches unindexed paint bit-for-bit across scroll positions.
        let mut indexed_scaled = ScaledImages::default();
        let mut unindexed_scaled = ScaledImages::default();
        for &sy in &[0.0f32, 60.0, 180.0, 420.0, 750.0] {
            let mut c_idx = Canvas::new(vw, vh);
            paint_viewport(&mut c_idx, &mut fonts, &layout, &images, &mut indexed_scaled, sy, 1.0, 0);

            let mut c_ref = Canvas::new(vw, vh);
            let content = (0, 0, vw as i32, vh as i32);
            c_ref.set_clip(Some(content));
            c_ref.fill_rect(0, 0, vw as i32, vh as i32, slop_layout::rgb(layout.background));
            paint_items(&mut c_ref, &mut fonts, &layout.items, &images, &mut unindexed_scaled, sy, 1.0, content);
            c_ref.set_clip(None);
            assert_eq!(c_idx.pixels, c_ref.pixels, "DisplayIndex paint diverged from unindexed at scroll_y={sy}");
        }
        assert!(indexed_scaled.has_display_index_for(&layout), "expected DisplayIndex to be built and exercised");

        // 2. Verify multi-step viewport scroll-blit (down & up) matches fresh full paint bit-for-bit.
        let mut blit_scaled = ScaledImages::default();
        let mut c_blit = Canvas::new(vw, vh);
        let mut cur_y = 0i32;
        paint_viewport(&mut c_blit, &mut fonts, &layout, &images, &mut blit_scaled, 0.0, 1.0, 0);
        for &next_y in &[48i32, 120, 210, 310, 220, 140, 260, 180, 90, 0] {
            let dy_px = next_y - cur_y;
            let dirty = plan_scroll_blit(
                &layout,
                &mut blit_scaled,
                cur_y as f32,
                next_y as f32,
                dy_px,
                1.0,
                vw as i32,
                vh as i32,
                &[],
            )
            .expect("expected scroll-blit plan to activate for moderate scroll delta");
            if dy_px > 0 {
                let s = dy_px as usize;
                c_blit.pixels.copy_within(s * vw..vh * vw, 0);
            } else {
                let s = (-dy_px) as usize;
                c_blit.pixels.copy_within(0..(vh - s) * vw, s * vw);
            }
            blit_scaled.clear_placed();
            for r in dirty {
                c_blit.set_limit(Some(r));
                paint_viewport(&mut c_blit, &mut fonts, &layout, &images, &mut blit_scaled, next_y as f32, 1.0, 0);
            }
            c_blit.set_limit(None);
            cur_y = next_y;

            let mut c_full = Canvas::new(vw, vh);
            let mut ref_scaled = ScaledImages::default();
            paint_viewport(&mut c_full, &mut fonts, &layout, &images, &mut ref_scaled, next_y as f32, 1.0, 0);
            assert_eq!(c_blit.pixels, c_full.pixels, "scroll-blit diverged from full paint at scroll_y={next_y} (dy={dy_px})");
        }
    }

    #[test]
    fn plane_3d_layer_cache_matches_uncached_across_opacity_and_scroll() {
        let html = r#"<!doctype html><style>
            body { margin: 0; background: #0b1020; }
            .stage { perspective: 900px; padding: 12px; }
            .grid { transform-style: preserve-3d; display: flex; gap: 12px; }
            .card {
                width: 120px; height: 80px; border-radius: 10px;
                background: rgba(20, 32, 54, 0.72);
                border: 1px solid rgba(255,255,255,0.2);
                backdrop-filter: blur(6px);
                filter: drop-shadow(0 4px 8px rgba(0,0,0,0.45));
                clip-path: polygon(6% 0%, 100% 0%, 94% 100%, 0% 100%);
                transform: rotate3d(1, 1, 0, 12deg) translateZ(8px);
                opacity: 0.85;
            }
        </style><div class="stage"><div class="grid"><div class="card">Card A</div><div class="card">Card B</div></div></div>"#;
        let dom = slop_html::parse(html);
        let author: Vec<slop_style::AuthorSheet> = dom
            .descendants(slop_html::Document::ROOT)
            .filter(|&n| dom.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| slop_style::AuthorSheet {
                sheet: std::sync::Arc::new(slop_css::parse_stylesheet(&dom.text_content(n))),
                media: None,
                scope: None,
                owner_parent: None,
            })
            .collect();
        let (vw, vh) = (320usize, 180usize);
        let styles = slop_style::style_document(&dom, &author, &slop_css::MediaEnv { width: vw as f32, height: vh as f32, device_pixel_ratio: 1.0 });
        let mut fonts = FontLibrary::new();
        let mut layout = slop_layout::layout(&dom, &styles, &mut fonts, vw as f32);
        let images = PageImages::default();

        // Populate 3D layer cache on frame 1.
        let mut cached = ScaledImages::default();
        let mut c0 = Canvas::new(vw, vh);
        paint_viewport(&mut c0, &mut fonts, &layout, &images, &mut cached, 0.0, 1.0, 0);
        assert!(cached.layer_cache.len() >= 2, "expected both 3D cards to populate layer_cache, got {}", cached.layer_cache.len());

        // 1. At opacity = 1.0, cached 3D layer must be bit-for-bit identical across scroll.
        for item in &mut layout.items {
            if let DisplayItem::PushTransform(t) = item {
                if t.matrix3d.is_some() && !t.preserve_3d {
                    t.opacity = Some(1.0);
                }
            }
        }
        let mut c_hit_opaque = Canvas::new(vw, vh);
        paint_viewport(&mut c_hit_opaque, &mut fonts, &layout, &images, &mut cached, 10.0, 1.0, 0);
        let saved_rev = layout.revision;
        layout.revision = 0;
        let mut fresh_opaque = ScaledImages::default();
        let mut c_ref_opaque = Canvas::new(vw, vh);
        paint_viewport(&mut c_ref_opaque, &mut fonts, &layout, &images, &mut fresh_opaque, 10.0, 1.0, 0);
        assert!(fresh_opaque.layer_cache.is_empty());
        assert_eq!(c_hit_opaque.pixels, c_ref_opaque.pixels, "3D cached layer at opacity=1 must be bit-exact");

        // 2. Mutate opacity to 0.6 in place (like compositor animation) without bumping layout.revision.
        layout.revision = saved_rev;
        for item in &mut layout.items {
            if let DisplayItem::PushTransform(t) = item {
                if t.matrix3d.is_some() && !t.preserve_3d {
                    t.opacity = Some(0.6);
                }
            }
        }
        let mut c_hit = Canvas::new(vw, vh);
        paint_viewport(&mut c_hit, &mut fonts, &layout, &images, &mut cached, 10.0, 1.0, 0);

        // Fresh uncached render (layout.revision == 0 disables layer_cache).
        layout.revision = 0;
        let mut fresh = ScaledImages::default();
        let mut c_ref = Canvas::new(vw, vh);
        paint_viewport(&mut c_ref, &mut fonts, &layout, &images, &mut fresh, 10.0, 1.0, 0);
        assert!(fresh.layer_cache.is_empty());

        for (idx, (&a, &b)) in c_hit.pixels.iter().zip(c_ref.pixels.iter()).enumerate() {
            let dr = (((a >> 16) & 0xff) as i32 - ((b >> 16) & 0xff) as i32).abs();
            let dg = (((a >> 8) & 0xff) as i32 - ((b >> 8) & 0xff) as i32).abs();
            let db = ((a & 0xff) as i32 - (b & 0xff) as i32).abs();
            assert!(dr <= 2 && dg <= 2 && db <= 2, "3D cached layer pixel {idx} diverged: hit={a:#010x} ref={b:#010x}");
        }
    }

    #[test]
    fn backdrop_blur_roi_and_fused_color_matrix_match_full_area_bit_exact() {
        let (w, h) = (320usize, 120usize);
        let mut base = Canvas::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 7 + y * 3) & 0xff) as u32;
                let g = ((x * 5 ^ y * 11) & 0xff) as u32;
                let b = ((x * 13 + y * 17) & 0xff) as u32;
                base.pixels[y * w + x] = (r << 16) | (g << 8) | b;
            }
        }
        let area = (10, 12, 300, 100);
        let sub = (95, 28, 225, 84);
        let (sat_mat, _) = slop_style::FilterOp::Saturate(1.4).color_matrix().unwrap();
        let fused = FixedColorMatrix::from_mat(&sat_mat).unwrap();
        let mut scratch = BackdropScratch::default();

        for sigma in [2.0f32, 6.0, 12.0] {
            // Reference: full-area blur then separate apply_color_matrix_u32.
            let mut ref_c = Canvas::from_pixels(w, h, base.pixels.clone());
            blur_backdrop_with_scratch(&mut ref_c, area, area.0, area.1, area.2, area.3, sigma, None, &mut scratch);
            apply_color_matrix_u32(&mut ref_c, area.0, area.1, area.2, area.3, &sat_mat);

            // Fused full-area blur + color matrix must be bit-exact.
            let mut fused_full = Canvas::from_pixels(w, h, base.pixels.clone());
            blur_backdrop_with_scratch(&mut fused_full, area, area.0, area.1, area.2, area.3, sigma, Some(fused), &mut scratch);
            assert_eq!(fused_full.pixels, ref_c.pixels, "fused full-area mismatch at sigma={sigma}");

            // ROI-clipped sub-rect blur + fused color matrix must match full-area bit-exact on `sub`.
            let mut roi_c = Canvas::from_pixels(w, h, base.pixels.clone());
            blur_backdrop_with_scratch(&mut roi_c, area, sub.0, sub.1, sub.2, sub.3, sigma, Some(fused), &mut scratch);
            for py in sub.1..sub.3 {
                for px in sub.0..sub.2 {
                    let i = py as usize * w + px as usize;
                    assert_eq!(
                        roi_c.pixels[i], ref_c.pixels[i],
                        "ROI mismatch at sigma={sigma} ({px},{py}): roi={:#010x} ref={:#010x}",
                        roi_c.pixels[i], ref_c.pixels[i]
                    );
                }
            }
        }
    }

    #[test]
    fn polygon_clip_cache_reuses_identical_badges() {
        let mut scaled = ScaledImages::default();
        let pts = [[18.0, 0.0], [36.0, 18.0], [18.0, 36.0], [0.0, 18.0]];
        let m1 = scaled.clip_polygon_u8(40, 40, false, &pts, 2.0, 2.0, 1.0);
        let m2 = scaled.clip_polygon_u8(40, 40, false, &pts, 2.0, 2.0, 1.0);
        assert!(Arc::ptr_eq(&m1, &m2), "identical polygon masks should share cached Arc");
        assert_eq!(scaled.poly_cache.len(), 1);
    }

    #[test]
    fn partial_damage_overlapping_sticky_backdrop_matches_full_paint_bit_exact() {
        let html = r#"<!doctype html><style>
            body { margin: 0; background: #0b1018; }
            .bar { position: sticky; top: 0; height: 48px; background: rgba(20, 40, 80, 0.75); backdrop-filter: blur(8px); }
            .hero { margin-top: 10px; height: 220px; background: #e06010; }
            .tail { height: 900px; }
        </style><div class="bar">nav</div><div class="hero"></div><div class="tail"></div>"#;
        let doc = slop_html::parse(html);
        let author: Vec<slop_style::AuthorSheet> = doc
            .descendants(slop_html::Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| slop_style::AuthorSheet {
                sheet: std::sync::Arc::new(slop_css::parse_stylesheet(&doc.text_content(n))),
                media: None,
                scope: None,
                owner_parent: None,
            })
            .collect();
        let styles = slop_style::style_document(&doc, &author, &slop_css::MediaEnv { width: 320.0, height: 240.0, device_pixel_ratio: 1.0 });
        let mut fonts = FontLibrary::new();
        let layout = slop_layout::layout(&doc, &styles, &mut fonts, 320.0);
        let images = PageImages::default();
        let mut scaled = ScaledImages::default();

        // First paint full frame.
        let mut partial = Canvas::new(320, 240);
        paint_viewport(&mut partial, &mut fonts, &layout, &images, &mut scaled, 0.0, 1.0, 0);

        // Now partially repaint a damage box starting inside the sticky backdrop bar (y=36..120).
        let raw_dmg = (0, 36, 320, 84);
        let expanded = expand_partial_damage_for_backdrops(&layout, &mut scaled, raw_dmg, 0.0, 1.0, 320, 240)
            .expect("sticky backdrop damage should expand cleanly");
        assert!(expanded.1 == 0 && expanded.1 + expanded.3 >= 48, "expected expanded damage to cover full sticky bar, got {expanded:?}");
        partial.set_limit(Some(expanded));
        paint_viewport(&mut partial, &mut fonts, &layout, &images, &mut scaled, 0.0, 1.0, 0);
        partial.set_limit(None);

        // Compare against a clean full-viewport paint.
        let mut full = Canvas::new(320, 240);
        paint_viewport(&mut full, &mut fonts, &layout, &images, &mut ScaledImages::default(), 0.0, 1.0, 0);
        assert_eq!(partial.pixels, full.pixels, "partial repaint overlapping sticky backdrop diverged from full paint");
    }
}
