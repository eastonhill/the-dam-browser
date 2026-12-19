//! SlopBrowse: a web browser written from scratch, for fun.
//!
//! Usage:
//!   slopbrowse [url]            open a window (no url: restore the last session;
//!                               --fresh starts with a new tab instead)
//!   slopbrowse --dump <url>     print the page's text to the terminal
//!   slopbrowse --source <url>   print the page's HTML as fetched
//!   slopbrowse --screenshot <url> <out.png> [width] [height] [scroll-y]
//!                               (--no-chrome omits the toolbar; --gpu uses GPU)
//!   slopbrowse --wpt <wpt-root> <path>... [--jobs N] [--json out.json] [--filter s]
//!   slopbrowse --play-tone <hz> <seconds>   play a sine on the audio device (manual check)

mod a11y;
mod adblock;
#[cfg(windows)]
mod alloc;
mod audio;
mod bangs;
mod bfcache;
mod bugreport;
mod canvas;
mod canvas_gpu;
mod cdp;
mod chrome;
mod containers;
mod crypto;
mod csp;
mod downloads;
mod drafts;
mod dialog;
mod debug_server;
mod devtools;
mod devtools_inspect;
mod devtools_net;
mod diag;
mod encoding;
mod forms;
mod frames;
mod gpu_view;
mod gradient;
mod hibernation;
mod hints;
mod https_only;
#[cfg(windows)]
mod icu_tz;
mod icons;
mod idb_store;
mod intl_data;
mod caret;
mod lineedit;
mod mask_coverage;
mod menu;
mod media;
mod modules;
mod media_process;
mod multiprocess;
mod security_ui;
mod pages;
mod page_index;
mod passwords;
mod pdf;
mod peek;
mod pip;
mod power;
mod reader;
mod textfrag;
mod usercss;
mod profile;
mod mse;
mod script;
mod smooth_scroll;
mod snap;
mod speculate;
mod split;
mod settings;
mod stream;
mod sysdec;
mod tab_duplicates;
mod tab_mru;
mod theme;
mod timestretch;
#[cfg(windows)]
mod uia_win;
mod update;
mod view;
mod webaudio;
mod webaudio_js;
mod webauthn;
mod webvtt;
mod websocket;
mod worker;
mod wpt;
mod youtube;

/// Small blocks from per-thread free lists (see `alloc`).
#[cfg(windows)]
#[global_allocator]
static ALLOCATOR: alloc::Alloc = alloc::Alloc;

use slop_css::MediaEnv;
use slop_gfx::{Canvas, FontLibrary};
use slop_layout::{LayoutResult, ScrollOffset};
use view::Picture;
use slop_layout::Viewport;
use slop_net::{CacheMode, Client, RequestOptions};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use slop_style::AuthorSheet;
use slop_url::Url;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowId};

const HOME: &str = "https://example.com";
const MAX_STYLESHEETS: usize = 128;
/// `@import` chains deeper than this are cut off.
const MAX_IMPORT_DEPTH: usize = 4;
const MAX_IMAGES: usize = 1000;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_WEB_FONTS: usize = 16;
const MAX_BACKGROUNDS: usize = 200;
/// Parallel connections for a page's images and fonts.
pub(crate) const FETCH_THREADS: usize = 8;
/// Most scripts of a page's markup that are run: a guard against endless
/// markup, set well above what sites split their bundles into (Twitch's
/// page has 118 script elements).
const MAX_SCRIPTS: usize = 1000;
use script::MAX_SCRIPT_BYTES;
/// Off-screen, a page whose DOM has not changed for this long is done.
const QUIET_TIME: Duration = Duration::from_secs(2);
/// How long a freshly loaded page gets to finish its start-up timers.
const SETTLE_TIME: Duration = Duration::from_millis(300);
/// In the window, the page shows after at most this much settling: what
/// its timers change after that reaches the window as updates.
const WINDOW_SETTLE: Duration = Duration::from_millis(250);
/// With `Wait::Until`, a page with no timers left for this long is done.
const IDLE_TIME: Duration = Duration::from_millis(300);

/// A downloaded `@font-face` font, not yet parsed.
#[derive(Clone)]
pub struct WebFont {
    pub family: String,
    pub bold: bool,
    pub italic: bool,
    pub data: Vec<u8>,
}

/// A loaded page: its DOM and style sheets. Styling and layout happen on the
/// UI thread because they depend on the window size.
pub struct Page {
    pub url: Url,
    /// What relative links resolve against (`<base href>` or the URL).
    pub base: Url,
    pub dom: slop_html::Document,
    pub sheets: Vec<AuthorSheet>,
    pub title: Option<String>,
    /// Decoded images by `<img>` node.
    pub images: HashMap<slop_html::NodeId, Picture>,
    /// Decoded background images, by URL as written in the computed style.
    pub backgrounds: HashMap<String, Picture>,
    pub web_fonts: Vec<WebFont>,
    /// CSS animations and transitions, on a clock that starts when the page
    /// is shown in the window. `None` (off-screen renders) shows them finished.
    pub timeline: std::cell::RefCell<Option<(Instant, slop_style::Animations)>>,
    /// DOM mutation version from the page's script host (0 when static).
    pub dom_version: u64,
    /// Active custom highlights registered in `CSS.highlights` (CSS Highlight API 1).
    pub custom_highlights: Vec<slop_style::CustomHighlight>,
    /// Cached inline-SVG CSS rules for `self.sheets`; cleared whenever `self.sheets` changes.
    pub svg_rules: std::cell::OnceCell<slop_svg::PageRules>,
    /// Cached result of `slop_style::uses_container_units(&self.sheets)`.
    pub uses_cq_sheets: std::cell::Cell<Option<bool>>,
}

impl Page {
    /// Clear sheet-derived caches after replacing `self.sheets`.
    pub(crate) fn invalidate_sheet_caches(&mut self) {
        self.svg_rules = std::cell::OnceCell::new();
        self.uses_cq_sheets.set(None);
    }
    /// Approximate decoded memory footprint of this page (for bfcache budgeting).
    fn approx_bytes(&self) -> usize {
        let mut seen = std::collections::HashSet::new();
        let img_bytes: usize = self
            .images
            .values()
            .filter(|pic| seen.insert(Arc::as_ptr(&pic.image) as usize))
            .map(|pic| pic.image.rgba.len())
            .sum();
        let bg_bytes: usize = self
            .backgrounds
            .values()
            .filter(|pic| seen.insert(Arc::as_ptr(&pic.image) as usize))
            .map(|pic| pic.image.rgba.len())
            .sum();
        let font_bytes: usize = self.web_fonts.iter().map(|f| f.data.len()).sum();
        img_bytes + bg_bytes + font_bytes + self.dom.nodes.len() * 256
    }

    /// A page made from an HTML string (loading and error screens).
    fn from_html(url: Url, html: &str) -> Page {
        let dom = slop_html::parse(html);
        let sheets = inline_sheets(&dom);
        Page { base: url.clone(), url, title: dom.title(), dom, sheets, images: HashMap::new(), backgrounds: HashMap::new(), web_fonts: Vec::new(), timeline: Default::default(), dom_version: 0, custom_highlights: Vec::new(), svg_rules: std::cell::OnceCell::new(), uses_cq_sheets: std::cell::Cell::new(None) }
    }

    /// Style the page with its prepared sheets, at the timeline's current
    /// moment if it has one.
    fn style(&self, styler: &slop_style::Styler, containers: &HashMap<slop_html::NodeId, (f32, f32)>) -> slop_style::StyleMap {
        let mut styles = match self.timeline.borrow_mut().as_mut() {
            Some((clock, animations)) => {
                animations.now = clock.elapsed().as_secs_f64() * 1000.0;
                styler.style(&self.dom, containers, Some(animations))
            }
            None => styler.style(&self.dom, containers, None),
        };
        if !self.custom_highlights.is_empty() {
            let root_font = self.dom.document_element().and_then(|re| styles.get(re)?.as_ref()).map_or(16.0, |s| s.font_size / s.effective_zoom.max(1e-6));
            styler.apply_highlights(&self.dom, &mut styles, &self.custom_highlights, root_font);
        }
        styles
    }

    fn style_prepared(&self, prepared: &slop_style::PreparedSheets, containers: &HashMap<slop_html::NodeId, (f32, f32)>) -> slop_style::StyleMap {
        let mut styles = match self.timeline.borrow_mut().as_mut() {
            Some((clock, animations)) => {
                animations.now = clock.elapsed().as_secs_f64() * 1000.0;
                prepared.style(&self.dom, containers, Some(animations))
            }
            None => prepared.style(&self.dom, containers, None),
        };
        if !self.custom_highlights.is_empty() {
            let root_font = self.dom.document_element().and_then(|re| styles.get(re)?.as_ref()).map_or(16.0, |s| s.font_size / s.effective_zoom.max(1e-6));
            prepared.apply_highlights(&self.dom, &mut styles, &self.custom_highlights, root_font);
        }
        styles
    }

    /// Whether `cq*` units appear in `style` attributes, which sheets do not
    /// show (`<span style="--size: 15cqw">` styled by `font-size: var(--size)`).
    fn style_attributes_use_container_units(&self) -> bool {
        self.dom.composed_descendants(slop_html::Document::ROOT).any(|n| self.dom.attribute(n, "style").is_some_and(slop_style::style_attribute_uses_container_units))
    }

    /// Whether animations or transitions are moving: paint again soon.
    fn animating(&self) -> bool {
        self.timeline.borrow().as_ref().is_some_and(|(_, a)| a.is_active())
    }

    /// Sample compositor-only (`transform` / `opacity`) animations and
    /// transitions at the current timeline clock without restyling or layout.
    /// Returns `None` if any non-compositor property is animating or if an
    /// animation/transition just ended (caller does a normal relayout).
    fn sample_compositor_animations(&self) -> Option<Vec<(slop_html::NodeId, slop_style::CompositorValues)>> {
        let mut timeline = self.timeline.borrow_mut();
        let (origin, animations) = timeline.as_mut()?;
        let now = origin.elapsed().as_secs_f64() * 1000.0;
        animations.sample_compositor(now)
    }

    /// Whether something that moves is in view: the element of a running
    /// animation or transition (or, without a box of its own, the nearest
    /// ancestor with one) meets the viewport `top..bottom` of `layout`.
    fn animating_in_view(&self, layout: &LayoutResult, top: f32, bottom: f32) -> bool {
        let timeline = self.timeline.borrow();
        let Some((_, animations)) = timeline.as_ref().filter(|(_, a)| a.is_active()) else { return false };
        let mut rects: HashMap<slop_html::NodeId, Vec<(f32, f32)>> = HashMap::new();
        for b in &layout.boxes {
            rects.entry(b.node).or_default().push((b.y, b.y + b.h));
        }
        // Fixed content is in viewport coordinates.
        for b in &layout.fixed_boxes {
            rects.entry(b.node).or_default().push((top + b.y, top + b.y + b.h));
        }
        animations.moving_nodes().any(|node| {
            let mut n = Some(node);
            while let Some(id) = n {
                if let Some(spans) = rects.get(&id) {
                    return spans.iter().any(|&(y0, y1)| y1 >= top && y0 <= bottom);
                }
                n = self.dom.parent(id);
            }
            // Nothing of it was laid out: drawn nowhere.
            false
        })
    }

    fn render(&self, fonts: &mut FontLibrary, width: f32, height: f32, scale: f32, focus: Option<slop_html::NodeId>) -> LayoutResult {
        self.render_scrolled(fonts, width, height, scale, focus, &HashMap::new())
    }

    /// `render`, with the elements that scroll their own overflow scrolled this far down.
    fn render_scrolled(&self, fonts: &mut FontLibrary, width: f32, height: f32, scale: f32, focus: Option<slop_html::NodeId>, scroll: &HashMap<slop_html::NodeId, ScrollOffset>) -> LayoutResult {
        self.render_with(fonts, width, height, scale, focus, scroll, None, None)
    }

    /// `render_scrolled`, with the styles of the last layout when nothing
    /// that styles depend on has changed since (the text typed into a
    /// field, a text-only DOM edit, how far an element is scrolled): only the
    /// layout is redone.
    #[allow(clippy::too_many_arguments)]
    fn render_with(
        &self,
        fonts: &mut FontLibrary,
        width: f32,
        height: f32,
        scale: f32,
        focus: Option<slop_html::NodeId>,
        scroll: &HashMap<slop_html::NodeId, ScrollOffset>,
        kept: Option<slop_style::StyleMap>,
        prepared: Option<&slop_style::PreparedSheets>,
    ) -> LayoutResult {
        self.render_with_containers(fonts, width, height, scale, focus, scroll, kept, prepared, None)
    }

    /// Like [`Self::render_with`], seeding query-container sizes from `cached_containers`
    /// (and writing back the converged sizes) so full layouts on `@container` pages
    /// converge in 1 pass instead of 2+.
    #[allow(clippy::too_many_arguments)]
    fn render_with_containers(
        &self,
        fonts: &mut FontLibrary,
        width: f32,
        height: f32,
        scale: f32,
        focus: Option<slop_html::NodeId>,
        scroll: &HashMap<slop_html::NodeId, ScrollOffset>,
        kept: Option<slop_style::StyleMap>,
        prepared: Option<&slop_style::PreparedSheets>,
        cached_containers: Option<&mut HashMap<slop_html::NodeId, (f32, f32)>>,
    ) -> LayoutResult {
        let env = MediaEnv { width, height, device_pixel_ratio: scale };
        let timing = std::env::var_os("SLOP_TIMING").is_some();
        let mut containers: HashMap<slop_html::NodeId, (f32, f32)> = cached_containers.as_deref().cloned().unwrap_or_default();
        let mut owned_styler;
        let mut styles = if let Some(mut kept_styles) = kept {
            owned_styler = None;
            kept_styles.extend_len(self.dom.nodes.len());
            kept_styles
        } else {
            let started = Instant::now();
            // Prepared once: pages with query containers are styled twice, and the
            // window caches `PreparedSheets` across redraws.
            let s = if let Some(p) = prepared {
                owned_styler = None;
                slop_layout::with_font_units(fonts, || self.style_prepared(p, &containers))
            } else {
                owned_styler = Some(slop_style::Styler::new(&self.dom, &self.sheets, &env));
                slop_layout::with_font_units(fonts, || self.style(owned_styler.as_ref().unwrap(), &containers))
            };
            if timing {
                eprintln!("style: {:.1} ms", started.elapsed().as_secs_f64() * 1000.0);
            }
            s
        };
        let started = Instant::now();
        let resources = slop_layout::Resources {
            images: self.images.iter().map(|(&n, p)| (n, p.background_size())).collect(),
            backgrounds: self.backgrounds.iter().map(|(u, p)| (u.clone(), p.background_intrinsic_size())).collect(),
            focus,
            scroll: scroll.clone(),
        };
        let mut layout = slop_layout::layout_with(&self.dom, &styles, fonts, Viewport { width, height }, &resources);
        // Query containers: `@container` rules and `cq*` units need their
        // laid-out sizes. Iterate up to 4 passes so nested containers converge,
        // incrementally restyling only the containers whose size actually changed.
        let sheets_use_cq = || {
            self.uses_cq_sheets.get().unwrap_or_else(|| {
                let v = slop_style::uses_container_units(&self.sheets);
                self.uses_cq_sheets.set(Some(v));
                v
            })
        };
        if styles.iter().flatten().any(|s| s.container) && (sheets_use_cq() || self.style_attributes_use_container_units()) {
            for _ in 0..4 {
                let mut next = HashMap::new();
                for b in layout.boxes.iter().chain(&layout.fixed_boxes) {
                    let Some(s) = styles.get(b.node).and_then(Option::as_ref).filter(|s| s.container) else { continue };
                    let stype = s.container_type & 0x3;
                    if stype == 0 {
                        continue;
                    }
                    let vertical = s.writing_mode != 0;
                    let cw = if stype >= 2 || !vertical {
                        let hb = s.border_width[1] + s.border_width[3] + s.padding[1].resolve(b.w) + s.padding[3].resolve(b.w);
                        (b.w - hb).max(0.0)
                    } else {
                        0.0
                    };
                    let ch = if stype >= 2 || vertical {
                        let vb = s.border_width[0] + s.border_width[2] + s.padding[0].resolve(b.w) + s.padding[2].resolve(b.w);
                        (b.h - vb).max(0.0)
                    } else {
                        0.0
                    };
                    next.entry(b.node).or_insert((cw, ch));
                }
                if next == containers {
                    break;
                }
                let mut changed: Vec<slop_html::NodeId> = Vec::new();
                for (&n, &sz) in &next {
                    if containers.get(&n) != Some(&sz) {
                        changed.push(n);
                    }
                }
                for &n in containers.keys() {
                    if !next.contains_key(&n) && n < self.dom.nodes.len() {
                        changed.push(n);
                    }
                }
                containers = next;
                let mut need_relayout = true;
                if let Some(p) = prepared {
                    let inc = slop_layout::with_font_units(fonts, || {
                        p.restyle_subtrees_checked_with_containers(&self.dom, &mut styles, &changed, &containers)
                    });
                    match inc {
                        Some(layout_changed) => need_relayout = layout_changed,
                        None => {
                            styles = slop_layout::with_font_units(fonts, || self.style_prepared(p, &containers));
                        }
                    }
                } else {
                    let styler = owned_styler.get_or_insert_with(|| slop_style::Styler::new(&self.dom, &self.sheets, &env));
                    styles = slop_layout::with_font_units(fonts, || self.style(styler, &containers));
                }
                if std::env::var_os("SLOP_DEBUG_RESTYLE").is_some() {
                    let first_tag = changed.first().and_then(|&n| self.dom.element(n)).map(|e| e.name.as_str()).unwrap_or("");
                    let first_sz = changed.first().and_then(|n| containers.get(n)).copied();
                    eprintln!("[restyle] renderer cq pass: changed={} first=<{first_tag}> sz={first_sz:?} need_relayout={need_relayout}", changed.len());
                }
                if !need_relayout {
                    break;
                }
                layout = slop_layout::layout_with(&self.dom, &styles, fonts, Viewport { width, height }, &resources);
            }
            if let Some(out) = cached_containers {
                *out = containers;
            }
        } else if let Some(out) = cached_containers {
            out.clear();
        }
        if timing {
            eprintln!("layout (and any second pass): {:.1} ms", started.elapsed().as_secs_f64() * 1000.0);
        }
        layout.styles = Some(styles);
        layout
    }

    /// Apply initial `#fragment` scrolling (honoring `scroll-margin`,
    /// `scroll-padding`, and `scroll-snap-align`) and initial scroll-snap
    /// positions (`CSS Scroll Snap 1 §6.1`) after a first layout pass.
    /// Returns `true` if any scroll offset changed and layout should re-run.
    pub(crate) fn apply_initial_scroll(
        &self,
        layout: &LayoutResult,
        url: Option<&Url>,
        vw: f32,
        vh: f32,
        scroll: &mut HashMap<slop_html::NodeId, ScrollOffset>,
        scroll_y: &mut f32,
    ) -> bool {
        let Some(styles) = layout.styles.as_ref() else { return false };
        let style = |n: slop_html::NodeId| styles.get(n).and_then(Option::as_ref).cloned();
        let boxes = script::element_boxes(layout, *scroll_y);
        let sx = layout.scroll_x;
        let rect = |n: slop_html::NodeId| {
            if let Some(b) = layout.boxes.iter().find(|b| b.node == n && !b.fragment && b.transform.is_some()) {
                let [x, y, w, h] = b.transformed_border_box();
                return Some([x + sx, y, w, h]);
            }
            boxes.get(&n).copied()
        };
        let overflow = overflow_extents(layout);
        let mut changed = false;

        if let Some(frag) = url.and_then(|u| u.fragment()).filter(|f| !f.is_empty()) {
            let decoded = String::from_utf8_lossy(&slop_url::percent_decode(frag)).into_owned();
            let target = self.dom.descendants(slop_html::Document::ROOT).find(|&n| {
                self.dom.element(n).is_some_and(|e| {
                    e.attr("id") == Some(decoded.as_str())
                        || (e.is_html("a") && e.attr("name") == Some(decoded.as_str()))
                })
            });
            if let Some(tid) = target {
                if let (Some([tx, ty, tw, th]), Some(ts)) = (rect(tid), style(tid)) {
                    let m = ts.snap.margin;
                    let (mut mx, mut my) = (tx - m[3], ty - m[0]);
                    let (mw, mh) = ((tw + m[1] + m[3]).max(0.0), (th + m[0] + m[2]).max(0.0));
                    let root = self.dom.document_element();
                    let mut cur = self.dom.flat_parent(tid);
                    while let Some(anc) = cur {
                        if Some(anc) != root {
                            if let (Some(as_), Some([bx, by, bw, bh])) = (style(anc), rect(anc)) {
                                let max_x = layout.scrollers.get(&anc).map_or(0.0, |s| s.x).max(if as_.overflow_scroll_container { overflow.get(&anc).map_or(0.0, |s| s.x) } else { 0.0 });
                                let max_y = layout.scrollers.get(&anc).map_or(0.0, |s| s.y).max(if as_.overflow_scroll_container { overflow.get(&anc).map_or(0.0, |s| s.y) } else { 0.0 });
                                if max_x > 0.0 || max_y > 0.0 {
                                    let b = as_.border_width;
                                    let (px, py) = (bx + b[3], by + b[0]);
                                    let (pw, ph) = ((bw - b[1] - b[3]).max(0.0), (bh - b[0] - b[2]).max(0.0));
                                    let pad: [f32; 4] = std::array::from_fn(|i| {
                                        let basis = if i % 2 == 0 { ph } else { pw };
                                        as_.snap.padding[i].as_ref().map_or(0.0, |l| l.resolve(basis)).max(0.0)
                                    });
                                    let align = ts.snap.align_xy_for(as_.writing_mode, as_.direction.is_rtl());
                                    let cur_off = scroll.get(&anc).copied().unwrap_or_default();
                                    let rel_x = mx - px + cur_off.x;
                                    let rel_y = my - py + cur_off.y;
                                    let sp_w = (pw - pad[3] - pad[1]).max(0.0);
                                    let sp_h = (ph - pad[0] - pad[2]).max(0.0);
                                    let nx = if max_x > 0.0 {
                                        match align[0] {
                                            slop_style::SnapAlign::Start => rel_x - pad[3],
                                            slop_style::SnapAlign::End => rel_x + mw - pad[3] - sp_w,
                                            slop_style::SnapAlign::Center => rel_x + mw / 2.0 - pad[3] - sp_w / 2.0,
                                            slop_style::SnapAlign::None => cur_off.x,
                                        }
                                        .clamp(0.0, max_x)
                                    } else {
                                        0.0
                                    };
                                    let ny = if max_y > 0.0 {
                                        match align[1] {
                                            slop_style::SnapAlign::Start | slop_style::SnapAlign::None => rel_y - pad[0],
                                            slop_style::SnapAlign::End => rel_y + mh - pad[0] - sp_h,
                                            slop_style::SnapAlign::Center => rel_y + mh / 2.0 - pad[0] - sp_h / 2.0,
                                        }
                                        .clamp(0.0, max_y)
                                    } else {
                                        0.0
                                    };
                                    let to = if as_.snap.axes != 0 {
                                        if let Some(sc) = snap::SnapContainer::collect(&self.dom, &style, &rect, &layout.scrollers, Some(anc), [px, py, pw, ph], [cur_off.x, cur_off.y], [max_x, max_y]) {
                                            let p = sc.snap([cur_off.x, cur_off.y], [nx, ny], snap::Intent::End);
                                            ScrollOffset::new(p[0], p[1])
                                        } else {
                                            ScrollOffset::new(nx, ny)
                                        }
                                    } else {
                                        ScrollOffset::new(nx, ny)
                                    };
                                    if (to.x - cur_off.x).abs() > 0.5 || (to.y - cur_off.y).abs() > 0.5 {
                                        scroll.insert(anc, to);
                                        mx -= to.x - cur_off.x;
                                        my -= to.y - cur_off.y;
                                        changed = true;
                                    }
                                }
                            }
                        }
                        cur = self.dom.flat_parent(anc);
                    }
                    if let Some(rs) = root.and_then(&style) {
                        let max_x = (layout.width - vw).max(0.0);
                        let max_y = (layout.height - vh).max(0.0);
                        let pad: [f32; 4] = std::array::from_fn(|i| {
                            let basis = if i % 2 == 0 { vh } else { vw };
                            rs.snap.padding[i].as_ref().map_or(0.0, |l| l.resolve(basis)).max(0.0)
                        });
                        let align = ts.snap.align_xy_for(rs.writing_mode, rs.direction.is_rtl());
                        let sp_w = (vw - pad[3] - pad[1]).max(0.0);
                        let sp_h = (vh - pad[0] - pad[2]).max(0.0);
                        let cur_x = scroll.get(&slop_html::Document::ROOT).map_or(0.0, |s| s.x);
                        let cur_y = *scroll_y;
                        let nx = if max_x > 0.0 {
                            match align[0] {
                                slop_style::SnapAlign::Start => mx - pad[3],
                                slop_style::SnapAlign::End => mx + mw - pad[3] - sp_w,
                                slop_style::SnapAlign::Center => mx + mw / 2.0 - pad[3] - sp_w / 2.0,
                                slop_style::SnapAlign::None => if mx < cur_x + pad[3] || mx + mw > cur_x + pad[3] + sp_w { mx - pad[3] } else { cur_x },
                            }
                            .clamp(0.0, max_x)
                        } else {
                            0.0
                        };
                        let ny = if max_y > 0.0 {
                            match align[1] {
                                slop_style::SnapAlign::Start | slop_style::SnapAlign::None => my - pad[0],
                                slop_style::SnapAlign::End => my + mh - pad[0] - sp_h,
                                slop_style::SnapAlign::Center => my + mh / 2.0 - pad[0] - sp_h / 2.0,
                            }
                            .clamp(0.0, max_y)
                        } else {
                            0.0
                        };
                        let [fx, fy] = if rs.snap.axes != 0 {
                            if let Some(sc) = snap::SnapContainer::collect(&self.dom, &style, &rect, &layout.scrollers, None, [cur_x, cur_y, vw, vh], [cur_x, cur_y], [max_x, max_y]) {
                                sc.snap([cur_x, cur_y], [nx, ny], snap::Intent::End)
                            } else {
                                [nx, ny]
                            }
                        } else {
                            [nx, ny]
                        };
                        if (fx - cur_x).abs() > 0.5 || (fy - cur_y).abs() > 0.5 {
                            scroll.entry(slop_html::Document::ROOT).or_default().x = fx;
                            *scroll_y = fy;
                            changed = true;
                        }
                    }
                }
            }
        }

        let doc_el = self.dom.document_element();
        if let Some(root) = doc_el {
            if style(root).is_some_and(|s| s.snap.axes != 0) {
                let cur_x = scroll.get(&slop_html::Document::ROOT).map_or(0.0, |s| s.x);
                let cur_y = *scroll_y;
                if cur_x.abs() < 0.5 && cur_y.abs() < 0.5 {
                    let max_x = (layout.width - vw).max(0.0);
                    let max_y = (layout.height - vh).max(0.0);
                    if let Some(sc) = snap::SnapContainer::collect(&self.dom, &style, &rect, &layout.scrollers, None, [cur_x, cur_y, vw, vh], [cur_x, cur_y], [max_x, max_y]) {
                        let to = sc.snap([cur_x, cur_y], [cur_x, cur_y], snap::Intent::End);
                        if (to[0] - cur_x).abs() > 0.5 || (to[1] - cur_y).abs() > 0.5 {
                            scroll.entry(slop_html::Document::ROOT).or_default().x = to[0];
                            *scroll_y = to[1];
                            changed = true;
                        }
                    }
                }
            }
        }
        for (id, st) in styles.iter().enumerate() {
            if Some(id) == doc_el {
                continue;
            }
            let Some(own) = st.as_ref() else { continue };
            if own.snap.axes == 0 || !own.overflow_scroll_container {
                continue;
            }
            if scroll.get(&id).is_some_and(|s| s.x.abs() > 0.5 || s.y.abs() > 0.5) {
                continue;
            }
            let Some([bx, by, bw, bh]) = rect(id) else { continue };
            let b = own.border_width;
            let max_x = layout.scrollers.get(&id).map_or(0.0, |s| s.x).max(overflow.get(&id).map_or(0.0, |s| s.x));
            let max_y = layout.scrollers.get(&id).map_or(0.0, |s| s.y).max(overflow.get(&id).map_or(0.0, |s| s.y));
            let port = [bx + b[3], by + b[0], (bw - b[1] - b[3]).max(0.0), (bh - b[0] - b[2]).max(0.0)];
            if let Some(sc) = snap::SnapContainer::collect(&self.dom, &style, &rect, &layout.scrollers, Some(id), port, [0.0, 0.0], [max_x, max_y]) {
                let to = sc.snap([0.0, 0.0], [0.0, 0.0], snap::Intent::End);
                if to[0].abs() > 0.5 || to[1].abs() > 0.5 {
                    scroll.insert(id, ScrollOffset::new(to[0], to[1]));
                    changed = true;
                }
            }
        }
        changed
    }

    fn pictures(&self) -> view::PageImages<'_> {
        // Inline SVG is styled by the page's sheets: those for the screen.
        let env = MediaEnv { width: 1100.0, height: 756.0, device_pixel_ratio: 1.0 };
        let sheets = self.sheets.iter().filter(|s| s.media.as_deref().is_none_or(|m| slop_css::media::evaluate_text(m, &env))).map(|s| s.sheet.as_ref()).collect();
        view::PageImages { preview: None, nodes: Some(&self.images), urls: Some(&self.backgrounds), dom: Some(&self.dom), dom_version: self.dom_version, sheets, svg_rules: view::SvgRulesCache::Borrowed(&self.svg_rules), styles: None, element_scroll: None }
    }

    fn link_target(&self, node: slop_html::NodeId) -> Option<Result<Url, String>> {
        if node >= self.dom.nodes.len() {
            return None;
        }
        let href = self.dom.element(node)?.attr("href")?.trim();
        if href.to_ascii_lowercase().starts_with("javascript:") {
            return None;
        }
        Some(encoding::join(&self.base, href, encoding::of_document(&self.dom)).map_err(|e| format!("{e}: {href}")))
    }
}

/// What is shown for an XML document that is not well-formed: the error,
/// where it is, and the line it is on.
fn xml_error_page(url: &Url, source: &str, error: &slop_html::XmlError) -> String {
    let line = source.lines().nth(error.line.saturating_sub(1)).unwrap_or("");
    let marker = format!("{}^", "-".repeat(error.column.saturating_sub(1)));
    format!(
        "<!doctype html><title>XML-tolkningsfel</title><body style=\"font-family:sans-serif;margin:2em\"><h1 style=\"font-size:1.3em;color:#b00\">XML-tolkningsfel: {}</h1>\
         <p>Plats: {} rad {}, kolumn {}</p><pre style=\"background:#f4f4f4;padding:1em;overflow:auto\">{}\n{}</pre>",
        escape(&error.message),
        escape(&url.to_string()),
        error.line,
        error.column,
        escape(line),
        marker
    )
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn message_page(url: Url, title: &str, body: &str, _color: &str) -> Page {
    pages::message_page(url, title, body, &theme::Theme::for_mode(settings::Settings::load().theme))
}

/// Where the tab at `i` ends up when the tab at `from` moves to `to`.
fn moved_index(i: usize, from: usize, to: usize) -> usize {
    if i == from {
        to
    } else if from < i && to >= i {
        i - 1
    } else if from > i && to <= i {
        i + 1
    } else {
        i
    }
}

/// The page shown when a load fails. A certificate the browser cannot
/// trust gets its own page whose one big way out is back to safety
/// (research: "opinionated" warnings are heeded far more often); every
/// other failure offers to try again.
fn error_page(url: Url, error: &str, previous: Option<&Url>) -> Page {
    pages::error_page(url, error, previous, &theme::Theme::for_mode(settings::Settings::load().theme))
}

/// Normalize an explicit release version or tag (trimming whitespace and a
/// single leading `v`/`V`), falling back to the `Cargo.toml` package version.
fn resolve_build_version<'a>(release_version: Option<&'a str>, release_tag: Option<&'a str>, pkg_version: &'a str) -> &'a str {
    let clean = |raw: &'a str| -> Option<&'a str> {
        let trimmed = raw.trim();
        let stripped = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed).trim();
        (!stripped.is_empty()).then_some(stripped)
    };
    release_version.and_then(clean).or_else(|| release_tag.and_then(clean)).unwrap_or(pkg_version)
}

/// Format the browser version/build banner shown in the window titlebar, on
/// `about:newtab`, and by `--version`.
fn format_build_info(version: &str, count: &str, commit: &str, dirty: bool, time: &str) -> String {
    let mut out = format!("The Dam Browser {version} (SlopBrowse)");
    if !commit.is_empty() {
        let dirty_mark = if dirty { "+" } else { "" };
        if count.is_empty() {
            out.push_str(&format!(" · ({commit}{dirty_mark})"));
        } else {
            out.push_str(&format!(" · commit {count} ({commit}{dirty_mark})"));
        }
    }
    if !time.is_empty() {
        out.push_str(&format!(" · byggd {time}"));
    }
    out
}

/// Format the native window titlebar string for `page_title` and `build`.
fn format_window_title(page_title: &str, build: &str) -> String {
    let trimmed = page_title.trim();
    if trimmed.is_empty() {
        build.to_string()
    } else {
        format!("{trimmed} — {build}")
    }
}

/// What this binary was built from, for telling releases and development
/// builds apart: the version (`SLOP_RELEASE_VERSION` if set, else
/// `Cargo.toml`), the commit (its number in the history and hash, with a `+`
/// if there were uncommitted changes) and when it was built. From `build.rs`.
fn build_info() -> String {
    let version = resolve_build_version(option_env!("SLOP_BUILD_VERSION"), None, env!("CARGO_PKG_VERSION"));
    format_build_info(
        version,
        env!("SLOP_BUILD_COUNT"),
        env!("SLOP_BUILD_COMMIT"),
        !env!("SLOP_BUILD_DIRTY").is_empty(),
        env!("SLOP_BUILD_TIME"),
    )
}

/// The new tab page's address. The address field shows it empty.
const NEW_TAB: &str = pages::NEW_TAB;

/// What the address field shows for `url`: nothing for the new tab page.
fn shown_address(url: &Url) -> String {
    if url.to_string() == NEW_TAB {
        String::new()
    } else {
        security_ui::safe_display_url(url)
    }
}

/// The new tab page: the most visited sites and bookmarks, zero bloat.
#[allow(dead_code)]
fn new_tab_page(visits: &profile::History, bookmarks: &profile::Bookmarks) -> Page {
    pages::new_tab_page(visits, bookmarks, &theme::Theme::for_mode(settings::Settings::load().theme), &build_info(), None)
}

/// The history page (Ctrl+H): the last pages visited, newest first.
#[allow(dead_code)]
fn history_page(visits: &profile::History) -> Page {
    pages::history_page(visits, &page_index::PageIndex::default(), "", &theme::Theme::for_mode(settings::Settings::load().theme))
}

const DOWNLOADS: &str = pages::DOWNLOADS;

/// What the download bar says about `d`, and its buttons.
fn download_bar_contents(d: &downloads::Download) -> (String, bool, Vec<view::BarAction>) {
    use view::BarAction as A;
    match &d.state {
        downloads::State::Running => ("hämtas …".into(), false, vec![A::All, A::Close]),
        downloads::State::Done { bytes } if downloads::is_executable(&d.name) => (format!("{}, sparad. Program öppnas inte härifrån.", downloads::format_size(*bytes)), false, vec![A::ShowInFolder, A::All, A::Close]),
        downloads::State::Done { bytes } => (format!("{}, sparad", downloads::format_size(*bytes)), false, vec![A::Open, A::ShowInFolder, A::All, A::Close]),
        downloads::State::Failed(why) => (format!("kunde inte hämtas: {why}"), true, vec![A::All, A::Close]),
    }
}

const BOOKMARKS: &str = pages::BOOKMARKS;
const SEARCH: &str = pages::SEARCH;
const PASSWORDS: &str = pages::PASSWORDS;
const SETTINGS: &str = pages::SETTINGS;
const HTTPS_ONLY: &str = pages::HTTPS_ONLY;

/// The downloads list (Ctrl+J), newest first.
#[allow(dead_code)]
fn downloads_page(list: &downloads::Downloads) -> Page {
    pages::downloads_page(list, &theme::Theme::for_mode(settings::Settings::load().theme))
}

/// The settings page: a form sent back to itself.
#[allow(dead_code)]
fn settings_page(s: &settings::Settings) -> Page {
    pages::settings_page(s, None, &theme::Theme::for_mode(s.theme))
}

/// Find the page's favicon URL from `<link rel="icon">`, falling back to `/favicon.ico`.
fn favicon_url(dom: &slop_html::Document, base: &Url) -> Option<Url> {
    if !matches!(base.scheme(), "http" | "https") {
        return None;
    }
    for n in dom.descendants(slop_html::Document::ROOT) {
        let Some(e) = dom.element(n) else { continue };
        if !e.is_html("link") {
            continue;
        }
        let rel = e.attr("rel").unwrap_or("").to_ascii_lowercase();
        let is_icon = rel.split_ascii_whitespace().any(|t| t == "icon" || t == "shortcut");
        if is_icon && let Some(href) = e.attr("href").filter(|h| !h.trim().is_empty()) {
            if let Ok(u) = base.join(href.trim()) {
                return Some(u);
            }
        }
    }
    base.join("/favicon.ico").ok()
}

/// An action waiting for explicit user confirmation in a browser-owned modal
/// security dialog (e.g., saving or opening an executable download).
pub(crate) enum PendingSecurityAction {
    SaveExecutable {
        navigation: u64,
        id: u64,
        url: Url,
        referrer: Option<String>,
        name: String,
        body: Vec<u8>,
    },
    OpenExecutable {
        path: PathBuf,
    },
    SubmitInsecureForm {
        page_url: Url,
        url: Url,
        post: Option<(String, Vec<u8>)>,
    },
    SavePassword {
        origin: String,
        username: String,
        password: String,
    },
}

enum UserEvent {
    /// `live` says whether a script thread keeps running for the page.
    /// `phases`: how long each step of the load took (for the timing chart).
    Loaded { navigation: u64, result: Result<Page, String>, live: bool, phases: Vec<(&'static str, Duration)> },
    /// Scripts changed the document: a new snapshot of it, with any new images.
    /// `sheets`: the page's style sheets, when scripts changed them.
    /// `typed`: the number of the last `PageEvent::Input` the scripts had
    /// seen when this snapshot was made.
    Updated { navigation: u64, dom: slop_html::Document, dom_version: u64, title: Option<String>, images: HashMap<slop_html::NodeId, Picture>, sheets: Option<Vec<AuthorSheet>>, typed: u64, style_dirty: script::StyleDirty },
    /// A background Peek link preview fetch completed.
    PeekLoaded { url: Url, result: Result<(String, Vec<String>), String> },
    /// A script, a link or a form wants to go to another page.
    Navigate { navigation: u64, url: Url, post: Option<(String, Vec<u8>)> },
    /// Open `url` in a new tab (`target="_blank"`, Ctrl+click, `window.open`).
    OpenTab { navigation: u64, url: Url, activate: bool },
    /// A click on a `<select>` wants a dropdown menu opened for `node`.
    OpenSelect { navigation: u64, node: slop_html::NodeId },
    /// A click on an `<input type="file">` wants the native file picker opened.
    OpenFilePicker { navigation: u64, node: slop_html::NodeId, multiple: bool },
    /// The native file picker returned chosen files for `node`.
    FilesPicked { navigation: u64, node: slop_html::NodeId, files: Vec<forms::SelectedFile> },
    /// The document's selection changed: its text and the box around it
    /// (page CSS pixels; none when it is empty or collapsed).
    PageSelection { navigation: u64, text: String, rect: Option<[f32; 4]>, edit: caret::EditPaint },
    /// A script called `alert()`, `confirm()`, or `prompt()`.
    ShowDialog { navigation: u64, request: dialog::DialogRequest },
    /// Whether this tab's media is currently producing audio.
    AudioState { navigation: u64, audible: bool },
    /// Scripts requested entering (`Some(node)`) or exiting (`None`) fullscreen.
    Fullscreen { navigation: u64, node: Option<slop_html::NodeId> },
    /// A script scrolled the page.
    ScrollTo { navigation: u64, y: f32 },
    /// A script scrolled an element that scrolls its own overflow.
    ElementScroll { navigation: u64, node: slop_html::NodeId, to: ScrollOffset },
    /// The page's scripts changed its session history (pushState, ...).
    PageHistory { navigation: u64, change: script::HistoryChange },
    /// A click on the page's script thread landed in a text field.
    Focus { navigation: u64, node: slop_html::NodeId },
    /// A login form was submitted on an in-process page.
    CredentialsSubmitted { navigation: u64, origin: String, username: String, password: String },
    /// New console output from the page's scripts.
    Console { navigation: u64, lines: Vec<String> },
    /// Async out-of-process DevTools inspection payload.
    DevToolsPayload { kind: String, body: Vec<u8> },
    /// In-process page script thread attached its DebuggerHub.
    DebuggerAttached { navigation: u64, hub: Arc<devtools_inspect::DebuggerHub> },
    /// Videos moved on: their current frames, by `<video>` node.
    Frames { navigation: u64, frames: Vec<(slop_html::NodeId, Picture)> },
    /// Video presenters left new frames in `slot`.
    VideoFrames { navigation: u64, slot: Arc<VideoSlot> },
    /// Images fetched in the background are ready in `loader`.
    Images { navigation: u64, loader: Arc<LoaderShared> },
    /// Loading reached a stage (for the progress bar): its name and how far along.
    Progress { navigation: u64, stage: &'static str, done: f32 },
    /// The page as the server sent it, to show until it has loaded.
    Preview { navigation: u64, page: Page },
    /// A download ended. `navigation` is the tab's load that turned out to
    /// be a file (0 for one started from the context menu); `id` the entry
    /// in the downloads list (0 when it has none yet).
    Downloaded { navigation: u64, id: u64, url: Url, name: String, result: Result<(PathBuf, u64), String> },
    /// An executable download finished fetching and awaits explicit user confirmation before saving.
    ConfirmExecutableDownload { navigation: u64, id: u64, url: Url, referrer: Option<String>, name: String, body: Vec<u8> },
    /// A tab's favicon was fetched and decoded in the background.
    Favicon { navigation: u64, host: String, image: slop_image::Image },
    /// An event from an out-of-process renderer (`--multiprocess` / `SLOP_MULTIPROC=1`).
    Remote { navigation: u64, event: multiprocess::HostEvent },
    /// A question from the debug server (`--debug-port`), answered at once.
    Debug(debug_server::Request),
    /// A request from the Chrome DevTools Protocol server (`--remote-debugging-port`).
    Cdp(cdp::CdpRequest),
    /// An action requested by an assistive technology (e.g. Windows UI Automation).
    #[cfg_attr(not(windows), allow(dead_code))]
    A11yAction { node_id: u64, action: a11y::A11yAction },
    /// Background release check found a newer version on GitHub Releases.
    UpdateAvailable(update::ReleaseInfo),
    /// Native file chooser returned a `bookmarks.html` path to import.
    BookmarksImportFile(Result<Option<PathBuf>, String>),
}

/// Reports how far a load has come: a stage's name and a fraction.
type ProgressFn = Arc<dyn Fn(&'static str, f32) + Send + Sync>;
/// Takes a first look at a page that is still loading.
/// With it, the pictures to fetch for it now (by node, as `images_to_fetch`
/// lists them), and the request options to fetch them with.
type PreviewFn = Arc<dyn Fn(Page, Vec<(slop_html::NodeId, Url)>, &RequestOptions) + Send + Sync>;

/// What the toolbar shows about the shown page's load (per tab).
#[derive(Default)]
struct LoadInfo {
    started: Option<Instant>,
    /// From the start until the page was shown.
    shown_after: Option<Duration>,
    /// The network client's counters when the load started.
    stats_start: slop_net::Stats,
    stage: &'static str,
    done: f32,
    /// Pictures arrived and asked for, after the page was shown.
    images: (usize, usize),
    /// The steps of the load on the loader thread, and how long each took.
    phases: Vec<(&'static str, Duration)>,
    /// The first layout and paint of the loaded page.
    layout: Option<Duration>,
    paint: Option<Duration>,
    /// From the start until the last picture asked for had arrived.
    images_done: Option<Duration>,
    /// Web fonts registered with the window's fonts, and when the last
    /// one fetched after the page was shown had arrived.
    fonts: usize,
    fonts_done: Option<Duration>,
}

/// Where a page's video presenters leave their frames for the window, off
/// the script thread: the newest frame per `<video>` node, and one wake-up
/// ([`UserEvent::VideoFrames`]) until the window takes them. A window
/// slower than the videos skips frames here instead of queueing them.
struct VideoSlot {
    navigation: u64,
    inner: Mutex<SlotInner>,
}

struct SlotInner {
    frames: HashMap<slop_html::NodeId, Option<media::VideoPicture>>,
    /// A wake-up is on its way to the window.
    sent: bool,
    proxy: EventLoopProxy<UserEvent>,
}

impl VideoSlot {
    fn new(proxy: EventLoopProxy<UserEvent>, navigation: u64) -> Arc<VideoSlot> {
        Arc::new(VideoSlot { navigation, inner: Mutex::new(SlotInner { frames: HashMap::new(), sent: false, proxy }) })
    }

    /// A presenter's new frame for `node` (on its thread).
    fn put(self: &Arc<Self>, node: slop_html::NodeId, frame: Option<media::VideoPicture>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.frames.insert(node, frame);
        if !inner.sent {
            inner.sent = inner.proxy.send_event(UserEvent::VideoFrames { navigation: self.navigation, slot: self.clone() }).is_ok();
        }
    }

    /// The frames left since last taken (on the window's thread).
    fn take(&self) -> Vec<(slop_html::NodeId, Option<media::VideoPicture>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sent = false;
        inner.frames.drain().collect()
    }
}

/// Scripts run unless `--no-js` is given or `SLOP_NO_JS` is set.
fn scripts_enabled(args: &[String]) -> bool {
    !args.iter().any(|a| a == "--no-js") && std::env::var_os("SLOP_NO_JS").is_none()
}

/// Offscreen GPU screenshot rendering is enabled via `--gpu` or `SLOP_GPU_SCREENSHOT=1`.
fn gpu_screenshot_enabled(args: &[String]) -> bool {
    args.iter().any(|a| a == "--gpu")
        || std::env::var_os("SLOP_GPU_SCREENSHOT").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Viewport-only screenshot rendering (no toolbar/tab strip) via `--no-chrome` or `SLOP_NO_CHROME=1`.
fn no_chrome_enabled(args: &[String]) -> bool {
    args.iter().any(|a| a == "--no-chrome")
        || std::env::var_os("SLOP_NO_CHROME").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Remove global boolean flags from the CLI argument list before subcommand dispatch.
fn strip_global_flags(args: Vec<String>) -> Vec<String> {
    args.into_iter().filter(|a| a != "--no-js" && a != "--fresh" && a != "--gpu" && a != "--no-chrome").collect()
}

/// The stack of threads that run page scripts: the JS parser and compiler
/// recurse once per nesting level, and real scripts (Google's search
/// challenge) nest a thousand levels deep. Only touched pages are committed.
const SCRIPT_STACK: usize = 256 << 20;

/// A thread with a stack deep enough for page scripts.
fn spawn_script_thread<F: FnOnce() + Send + 'static>(f: F) {
    std::thread::Builder::new().stack_size(SCRIPT_STACK).spawn(f).expect("could not start a script thread");
}

fn main() {
    let all: Vec<String> = std::env::args().skip(1).collect();
    forms::install_pattern_matcher();
    slop_style::syntax::install();
    // Every thread that runs page scripts has SCRIPT_STACK.
    slop_js::parser::set_max_nesting(1500);
    slop_js::set_max_native_depth(1500);
    diag::install_panic_hook(match all.first().map(String::as_str) {
        Some(multiprocess::RENDERER_FLAG) => "renderer",
        Some(media_process::MEDIA_FLAG) => "media",
        _ => "browser",
    });
    if all.first().map(String::as_str) == Some(multiprocess::RENDERER_FLAG) {
        multiprocess::run_renderer_cli(&all);
    }
    if all.first().map(String::as_str) == Some(media_process::MEDIA_FLAG) {
        media_process::run_media_process_cli(&all);
    }
    #[cfg(windows)]
    multiprocess::disable_windows_power_throttling();
    #[cfg(windows)]
    let _timer_guard = multiprocess::WinTimerResolutionGuard::enable_1ms();
    let scripts = scripts_enabled(&all);
    slop_css::media::set_scripting(scripts);
    slop_css::media::set_prefers_reduced_motion(theme::system_prefers_reduced_motion());
    let gpu = gpu_screenshot_enabled(&all);
    let no_chrome = no_chrome_enabled(&all);
    let multiprocess = multiprocess::is_multiprocess_enabled(&all);
    let (debug_port, all) = debug_server::take_port_flag(all);
    let (debug_control, all) = debug_server::take_control_flag(all);
    let (cdp_port, all) = cdp::take_port_flag(all);
    let args = multiprocess::strip_multiprocess_flag(strip_global_flags(all));
    // The command-line modes load pages on this thread: give them the deep stack.
    let run_cli = |f: Box<dyn FnOnce() -> i32 + Send>| -> ! {
        let code = std::thread::Builder::new()
            .stack_size(SCRIPT_STACK)
            .spawn(move || {
                let code = f();
                canvas_gpu::shutdown_thread();
                code
            })
            .expect("could not start")
            .join()
            .unwrap_or(101);
        std::process::exit(code)
    };
    let a = args.clone();
    match args.first().map(String::as_str) {
        Some("--dump") => run_cli(Box::new(move || dump(a.get(1).map_or(HOME, String::as_str), scripts))),
        Some("--help" | "-h") => {
            println!(
                "{}\n\n\
Usage:\n\
  slopbrowse [options] [url]\n\
  slopbrowse --dump <url>                              Print laid-out page text\n\
  slopbrowse --dom <url>                               Print DOM after scripts\n\
  slopbrowse --source <url>                            Print raw fetched HTML\n\
  slopbrowse --screenshot <url> <out.png> [w] [h] [y]  Render to PNG\n\
  slopbrowse --watch <url> [seconds]                   Watch media state headlessly\n\
  slopbrowse --watch-mp <url> [seconds]                Same with out-of-process renderer\n\
  slopbrowse --wpt <wpt-root> <paths>... [opts]        Run web-platform-tests\n\
  slopbrowse --wpt-serve <wpt-root> [port]             Serve a WPT checkout\n\
  slopbrowse --version                                 Print version and commit\n\
  slopbrowse --help                                    Show this message\n\n\
Options:\n\
  --no-js                  Disable page scripts\n\
  --single-process         Run pages in-process instead of sandboxed renderers\n\
  --gpu / --no-chrome      Flags for --screenshot\n\
  --debug-port [N]         Start loopback debug HTTP server (default port 9333)\n\
  --debug-control          Enable POST control endpoints on the debug server\n\
  --remote-debugging-port [N]  Start Chrome DevTools Protocol server (default port 9222)\n\
  --fresh                  Start with a new tab instead of restoring the session",
                build_info()
            );
            std::process::exit(0)
        }
        Some("--version") => {
            println!("{}", build_info());
            std::process::exit(0)
        }
        Some("--source") => std::process::exit(source(args.get(1).map_or(HOME, String::as_str))),
        Some("--dom") => run_cli(Box::new(move || dom(a.get(1).map_or(HOME, String::as_str), scripts))),
        Some("--screenshot") => run_cli(Box::new(move || screenshot(&a[1..], scripts, gpu, no_chrome, multiprocess))),
        Some("--pdf") => run_cli(Box::new(move || save_pdf_cli(&a[1..], scripts))),
        Some("--watch") => run_cli(Box::new(move || watch(&a[1..]))),
        Some("--watch-mp") => run_cli(Box::new(move || {
            let Some(target) = a.get(1) else {
                eprintln!("usage: slopbrowse --watch-mp <url> [seconds]");
                return 2;
            };
            let secs: u64 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(12);
            let client = cli_client();
            match parse_user_url(target).and_then(|u| multiprocess::watch_out_of_process(client, &u, secs, 1100, 726)) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("slopbrowse: {e}");
                    1
                }
            }
        })),
        Some("--wpt" | "--wpt-run" | "--wpt-serve") => run_cli(Box::new(move || wpt::main(&a))),
        Some("--play-tone") => std::process::exit(audio::play_tone_cli(&args[1..])),
        _ => {}
    }
    let start = args.first().cloned();
    diag::init();
    let event_loop = EventLoop::<UserEvent>::with_user_event().build().expect("could not create event loop");
    if let Some(port) = debug_port {
        match debug_server::start(port, debug_control, event_loop.create_proxy()) {
            Ok(info) => diag::log("browser", &format!("debug server on http://127.0.0.1:{} (key in {}){}", info.port, info.key_file.display(), if debug_control { ", control on" } else { "" })),
            Err(e) => {
                diag::log("browser", &format!("debug server could not start on port {port}: {e}"));
                eprintln!("slopbrowse: debug server could not start on port {port}: {e}");
            }
        }
    }
    if let Some(port) = cdp_port {
        match cdp::start(port, event_loop.create_proxy()) {
            Ok(info) => diag::log("browser", &format!("CDP server on http://127.0.0.1:{} ({})", info.port, info.port_file.display())),
            Err(e) => {
                diag::log("browser", &format!("CDP server could not start on port {port}: {e}"));
                eprintln!("slopbrowse: CDP server could not start on port {port}: {e}");
            }
        }
    }
    let mut app = App::new(event_loop.create_proxy(), start, scripts, multiprocess);
    event_loop.run_app(&mut app).expect("event loop failed");
}

/// Print a page's HTML (or any resource) as fetched, decoded to text.
fn source(target: &str) -> i32 {
    match parse_user_url(target).and_then(|url| Client::new().get(&url).map_err(|e| e.to_string())) {
        Ok(r) => {
            print!("{}", encoding::decode(&r.body, r.content_type()));
            0
        }
        Err(e) => {
            eprintln!("slopbrowse: {e}");
            1
        }
    }
}

/// The network client of the command-line modes. `SLOP_COOKIE` seeds it with
/// cookies, as `url cookie` pairs separated by `|` (e.g. a consent cookie),
/// to look at pages that are behind one.
fn cli_client() -> Arc<Client> {
    // `SLOP_ADBLOCK=1` turns the content blocker on, with its lists read
    // (and fetched into the profile, if missing) before the page loads.
    adblock::start(std::env::var_os("SLOP_ADBLOCK").is_some_and(|v| v != "0"), true);
    let mut client = Client::new().with_gate(adblock::gate());
    if std::env::var_os("SLOP_PROFILE").is_some_and(|v| !v.is_empty()) {
        if let Some(dir) = profile::directory() {
            client = client
                .with_alt_svc_file(dir.join("altsvc.tsv"))
                .with_disk_cache(dir.join("http-cache"), slop_net::DEFAULT_DISK_CACHE_SIZE);
        }
    }
    // SLOP_DEBUG_SABR: watch the requests as a bug report does, for
    // `bugreport::sabr_report` (YouTube's stream protection status).
    if std::env::var_os("SLOP_DEBUG_SABR").is_some() {
        client = client.with_observer(bugreport::observer());
    }
    for pair in std::env::var("SLOP_COOKIE").unwrap_or_default().split('|') {
        if let Some((url, cookie)) = pair.trim().split_once(' ') {
            if let Ok(url) = Url::parse(url) {
                client.set_cookie(&url, cookie.trim());
            }
        }
    }
    Arc::new(client)
}

/// Load a page, and follow the navigations its scripts start while loading
/// (a few hops), as the window does: challenge pages that reload themselves.
fn load_following(client: &Arc<Client>, url: &Url, how: LoadOptions) -> Result<Loaded, String> {
    let mut loaded = load(client, url, how.clone())?;
    for _ in 0..5 {
        let Some(host) = loaded.host.as_mut() else { break };
        let Some(next) = host.take_navigation() else { break };
        let post = host.take_navigation_post();
        loaded = load(client, &next, LoadOptions { post, ..how.clone() })?;
    }
    Ok(loaded)
}

/// Print the document as markup after its scripts have run.
fn dom(target: &str, scripts: bool) -> i32 {
    let how = LoadOptions { reload: false, scripts, viewport: (1300.0, 900.0), post: None, wait: offscreen_wait(), frames: true, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
    match parse_user_url(target).and_then(|url| load_following(&cli_client(), &url, how)) {
        Ok(p) => {
            // Shadow trees too (as declarative templates): web-component
            // sites keep most of their markup there.
            let dom = &p.page.dom;
            let roots: Vec<_> = dom.composed_descendants(slop_html::Document::ROOT).filter(|&n| dom.is_shadow_root(n)).collect();
            let options = slop_html::SerializeOptions { serializable_shadow_roots: true, shadow_roots: &roots };
            println!("{}", dom.get_html(slop_html::Document::ROOT, &options));
            0
        }
        Err(e) => {
            eprintln!("slopbrowse: {e}");
            1
        }
    }
}

fn cli_builtin_page(
    target: &str,
    settings: &settings::Settings,
    theme: &theme::Theme,
    fake_update: Option<&update::ReleaseInfo>,
) -> Option<Page> {
    let (base, query_str) = target.split_once('?').unwrap_or((target, ""));
    let param = |name: &str| {
        settings::form_pairs(query_str)
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    };
    match base {
        NEW_TAB => Some(pages::new_tab_page(&profile::History::load(), &profile::Bookmarks::load(), theme, &build_info(), fake_update)),
        BOOKMARKS => {
            let q = param("tag")
                .map(|t| if t.trim().is_empty() { String::new() } else { format!("#{}", t.trim().trim_start_matches('#')) })
                .or_else(|| param("q"))
                .unwrap_or_default();
            Some(pages::bookmarks_page(&profile::Bookmarks::load(), &page_index::PageIndex::load(), &q, None, theme))
        }
        "about:history" => {
            let q = param("q").unwrap_or_default();
            Some(pages::history_page(&profile::History::load(), &page_index::PageIndex::load(), &q, theme))
        }
        SEARCH => {
            let q = param("q").unwrap_or_default();
            Some(pages::search_page(
                &page_index::PageIndex::load(),
                &profile::Bookmarks::load(),
                &profile::History::load(),
                &q,
                settings.fulltext_index,
                theme,
            ))
        }
        DOWNLOADS => Some(pages::downloads_page(&downloads::Downloads::load(), theme)),
        PASSWORDS => Some(pages::passwords_page(&passwords::PasswordStore::load(), settings.password_manager, "", None, None, theme)),
        SETTINGS => Some(pages::settings_page(settings, None, theme)),
        HTTPS_ONLY => Some(pages::https_only_status_page(settings.https_only, theme)),
        _ => None,
    }
}

fn env_text_zoom() -> Option<f32> {
    std::env::var("SLOP_TEXT_ZOOM")
        .ok()
        .and_then(|v| {
            let trimmed = v.trim();
            let pct = trimmed.ends_with('%');
            trimmed.trim_end_matches('%').parse::<f32>().ok().map(|n| if pct { n / 100.0 } else { n })
        })
        .filter(|z| z.is_finite() && *z > 0.0)
        .map(|z| z.clamp(0.3, 5.0))
}

fn dump(target: &str, scripts: bool) -> i32 {
    let settings = settings::Settings::load();
    let theme = theme::Theme::for_mode(settings.theme);
    let env_tz = env_text_zoom();
    if let Some(tz) = env_tz {
        script::set_text_zoom(tz);
    }
    let fake_update = update::fake_release_from_env();
    let page = match cli_builtin_page(target, &settings, &theme, fake_update.as_ref()) {
        Some(page) => page,
        None => {
            let how = LoadOptions { reload: false, scripts, viewport: (1000.0, 800.0), post: None, wait: offscreen_wait(), frames: true, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
            match parse_user_url(target).and_then(|url| load_following(&cli_client(), &url, how)) {
                Ok(p) => p.page,
                Err(e) => {
                    eprintln!("slopbrowse: {e}");
                    return 1;
                }
            }
        }
    };
    let mut fonts = FontLibrary::new();
    register_fonts(&mut fonts, &page);
    let layout = slop_style::with_text_zoom(env_tz.unwrap_or(1.0), || page.render(&mut fonts, 1000.0, 800.0, 1.0, None));
    println!("URL:   {}", page.url);
    if let Some(t) = &page.title {
        println!("Title: {t}");
    }
    println!("\n{}", layout.text());
    0
}

fn save_pdf_cli(args: &[String], scripts: bool) -> i32 {
    let (Some(target), Some(out)) = (args.first(), args.get(1)) else {
        eprintln!("usage: slopbrowse --pdf <url> <out.pdf>");
        return 2;
    };
    let how = LoadOptions { reload: false, scripts, viewport: (pdf::PRINT_WIDTH_CSS, pdf::PRINT_PAGE_HEIGHT_CSS), post: None, wait: offscreen_wait(), frames: true, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
    let page = match parse_user_url(target).and_then(|url| load_following(&cli_client(), &url, how)) {
        Ok(p) => p.page,
        Err(e) => {
            eprintln!("slopbrowse: {e}");
            return 1;
        }
    };
    let mut fonts = FontLibrary::new();
    register_fonts(&mut fonts, &page);
    let bytes = pdf::render_page_to_pdf(&page, &mut fonts);
    if let Err(e) = std::fs::write(out, &bytes) {
        eprintln!("slopbrowse: {e}");
        return 1;
    }
    println!("Wrote {} bytes to {out}", bytes.len());
    0
}

/// What `--watch` saw of one video's frames in the current second.
#[derive(Default)]
struct WatchFrames {
    /// Frames handed to the sink.
    delivered: u32,
    /// Frames whose pixels differ from the frame before.
    changed: u32,
    /// Mean luma (0..255) of the last frame.
    luma: f32,
    last_hash: u64,
}

/// `--watch <url> [seconds]`: load a page and keep it running without a
/// window (and without sound) as the window would, printing once a second
/// how its videos play: media time, buffered end, frames delivered, frames
/// whose pixels changed, brightness, and the longest script turn. Ends with
/// a verdict. For measuring playback (freezes, black video) unattended.
fn watch(args: &[String]) -> i32 {
    let Some(target) = args.first() else {
        eprintln!("usage: slopbrowse --watch <url> [seconds]");
        return 2;
    };
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    media::SILENT.store(true, std::sync::atomic::Ordering::Relaxed);
    let t0 = Instant::now();
    let client = cli_client();
    let how = LoadOptions { reload: false, scripts: true, viewport: (1280.0, 720.0), post: None, wait: Wait::None, frames: false, window: std::env::var_os("SLOP_WINDOW_LOAD").is_some(), progress: None, preview: None, video_threads: true, initiator: None, frame: false, hard: false };
    let mut loaded = match parse_user_url(target).and_then(|url| load_following(&client, &url, how)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("slopbrowse: {e}");
            return 1;
        }
    };
    println!("[watch] loaded in {:.1} s", t0.elapsed().as_secs_f64());
    let Some(mut host) = loaded.host.take() else {
        println!("[watch] no scripts: nothing to watch");
        return 1;
    };
    // Frames: count them, and hash their pixels to see whether they change.
    let frames: Arc<Mutex<HashMap<slop_html::NodeId, WatchFrames>>> = Arc::default();
    {
        let frames = frames.clone();
        host.set_frame_sink(Arc::new(move |node, frame: Option<media::VideoPicture>| {
            let Some(frame) = frame else { return };
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            let (mut sum, mut n) = (0u64, 0u64);
            match &frame {
                media::VideoPicture::Yuv420(yuv) => {
                    yuv.y.iter().step_by(7).for_each(|b| b.hash(&mut h));
                    yuv.u.iter().step_by(7).for_each(|b| b.hash(&mut h));
                    yuv.v.iter().step_by(7).for_each(|b| b.hash(&mut h));
                    for &luma in yuv.y.iter().step_by(13) {
                        sum += u64::from(luma);
                        n += 1;
                    }
                }
                media::VideoPicture::Nv12(nv12) => {
                    nv12.y.iter().step_by(7).for_each(|b| b.hash(&mut h));
                    nv12.uv.iter().step_by(7).for_each(|b| b.hash(&mut h));
                    for &luma in nv12.y.iter().step_by(13) {
                        sum += u64::from(luma);
                        n += 1;
                    }
                }
                media::VideoPicture::Rgba(image) => {
                    // Every 7th byte is plenty to tell frames apart.
                    image.rgba.iter().step_by(7).for_each(|b| b.hash(&mut h));
                    for px in image.rgba.chunks_exact(4).step_by(13) {
                        sum += (u64::from(px[0]) * 299 + u64::from(px[1]) * 587 + u64::from(px[2]) * 114) / 1000;
                        n += 1;
                    }
                }
            }
            let hash = h.finish();
            let mut all = frames.lock().unwrap();
            let f = all.entry(node).or_default();
            f.delivered += 1;
            if hash != f.last_hash {
                f.changed += 1;
                f.last_hash = hash;
            }
            f.luma = if n > 0 { sum as f32 / n as f32 } else { 0.0 };
        }));
    }
    // Layout runs on its own thread, as in the window, and tells the
    // scripts where things are (IntersectionObserver and friends).
    let (layout_tx, layout_rx) = mpsc::channel::<(u64, slop_html::Document, Option<Vec<AuthorSheet>>)>();
    let (geometry_tx, geometry_rx) = mpsc::channel::<(u64, HashMap<slop_html::NodeId, [f32; 4]>)>();
    let mut page = std::mem::replace(&mut loaded.page, Page::from_html(Url::parse("about:blank").unwrap(), ""));
    std::thread::spawn(move || {
        let mut fonts = FontLibrary::new();
        register_fonts(&mut fonts, &page);
        while let Ok(mut next) = layout_rx.recv() {
            // Only the newest snapshot matters.
            while let Ok(newer) = layout_rx.try_recv() {
                next = newer;
            }
            page.dom_version = next.0;
            page.dom = next.1;
            if let Some(sheets) = next.2 {
                page.sheets = sheets;
                page.invalidate_sheet_caches();
            }
            let layout = page.render(&mut fonts, 1280.0, 720.0, 1.0, None);
            if geometry_tx.send((page.dom_version, script::element_boxes(&layout, 0.0))).is_err() {
                return;
            }
        }
    });
    let base = loaded.page.base.clone();
    let known_first = Some(Sheets { key: std::mem::take(&mut loaded.sheet_key), counts: Vec::new(), sheets: Vec::new(), urls: std::mem::take(&mut loaded.sheet_urls), files: loaded.sheet_files.clone(), new: false });
    // Shared with the scripts' host, which collects the sheets again itself when a
    // script has changed them and then asks for a computed style.
    let known_sheets = Rc::new(RefCell::new(known_first));
    host.set_sheet_refresher(Some(sheet_refresher(client.clone(), base.clone(), loaded.options.clone(), known_sheets.clone())));
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut next_report = start + Duration::from_secs(1);
    let mut longest_turn = 0.0f64;
    let mut script_ms = 0.0f64;
    let mut last_layout = Instant::now() - Duration::from_secs(1);
    let mut dirty = true; // the first layout says where things are (iframes start then)
    // SLOP_PROFILE_JS: the profile of each slow turn (and post-load summary).
    let profiling = std::env::var_os("SLOP_PROFILE_JS").is_some();
    let profile_all = std::env::var("SLOP_PROFILE_JS").ok().as_deref() == Some("all");
    if profile_all {
        host.restart_profile();
    }
    // SLOP_WATCH_EVAL: a script expression whose value is printed every 5 s
    // (e.g. the player's own state or error text).
    let probe = std::env::var("SLOP_WATCH_EVAL").ok();
    host.enable_frames();
    let mut frame_click: Option<(f64, f32, f32)> = std::env::var("SLOP_WATCH_FRAME_CLICK").ok().and_then(|v| {
        let mut parts = v.split(',').map(|p| p.trim().parse::<f32>().ok());
        Some((f64::from(parts.next()??), parts.next()??, parts.next()??))
    });
    let mut report_count = 0u32;
    // Verdict counters, over seconds after the first frame.
    let (mut seconds_seen, mut frozen_seconds, mut black_seconds, mut stopped_seconds) = (0u32, 0u32, 0u32, 0u32);
    let mut last_time: HashMap<slop_html::NodeId, f64> = HashMap::new();
    let mut started = std::collections::HashSet::new();
    println!("[watch]    t  node   media  buffered  ready paused  frames changed  luma  turn-max  scripts");
    while Instant::now() < end {
        while let Ok((ver, boxes)) = geometry_rx.try_recv() {
            host.set_geometry_versioned(ver, boxes);
        }
        let now = Instant::now();
        let due = host.next_timer().unwrap_or(now + Duration::from_millis(50)).min(next_report).min(now + Duration::from_millis(50));
        if due > now {
            std::thread::sleep(due - now);
        }
        let turn = Instant::now();
        if profiling && !profile_all {
            host.restart_profile();
        }
        let gc_before = host.gc_stats();
        let ran = host.run_timers();
        let ms = turn.elapsed().as_secs_f64() * 1000.0;
        if ms > 300.0 {
            let gc = host.gc_stats();
            println!("[watch] slow turn: {ms:.0} ms, {ran} timers, {} collections, heap {} cells", gc.0 - gc_before.0, gc.1);
            if profiling && !profile_all {
                println!("{}", host.profile_top(20));
            }
        }
        longest_turn = longest_turn.max(ms);
        script_ms += ms;
        if host.take_navigation().is_some() {
            println!("[watch] the page navigated away");
            break;
        }
        dirty |= host.take_dirty();
        // The window lays out at most this often while scripts keep changing things.
        if dirty && last_layout.elapsed() > Duration::from_millis(100) {
            let dom_version = host.dom_version();
            let dom = host.dom().clone();
            let fresh = style_sheets(&client, &dom, &base, &loaded.options, known_sheets.borrow_mut().take());
            let sheets = fresh.new.then(|| fresh.sheets.clone());
            if let Some(sheets) = &sheets {
                host.set_sheets(sheets.clone());
            }
            *known_sheets.borrow_mut() = Some(fresh);
            let _ = layout_tx.send((dom_version, dom, sheets));
            last_layout = Instant::now();
            dirty = false;
        }
        if Instant::now() >= next_report {
            next_report += Duration::from_secs(1);
            let t = start.elapsed().as_secs_f64();
            // The media first: a presenter thread holds its player while it
            // hands a frame to the sink, which takes `frames`.
            let reports = host.media_report();
            let mut all = frames.lock().unwrap();
            if reports.is_empty() {
                println!("[watch] {t:5.1}  (no media elements)  turn-max {longest_turn:.0} ms  scripts {script_ms:.0} ms");
            }
            for r in reports {
                let f = all.entry(r.node).or_default();
                println!(
                    "[watch] {t:5.1} {:5} {:7.2} {:9.2} {:6} {:6} {:7} {:7} {:5.0} {:6.0} ms {:6.0} ms{}",
                    r.node, r.time, r.buffered_end, r.ready_state, r.paused, f.delivered, f.changed, f.luma, longest_turn, script_ms,
                    if r.error != 0 { format!("  error {}", r.error) } else { format!("  (total {}, dropped {})", r.frames, r.dropped) }
                );
                // Each element counts from its own first frame (a page's
                // idle players are not frozen pictures).
                if f.delivered > 0 {
                    started.insert(r.node);
                }
                if started.contains(&r.node) && !r.paused {
                    seconds_seen += 1;
                    if f.changed == 0 {
                        frozen_seconds += 1;
                    }
                    if f.delivered > 0 && f.luma < 8.0 {
                        black_seconds += 1;
                    }
                    if last_time.get(&r.node).is_some_and(|&p| (r.time - p).abs() < 0.05) {
                        stopped_seconds += 1;
                    }
                }
                last_time.insert(r.node, r.time);
                f.delivered = 0;
                f.changed = 0;
            }
            // Not held while a script runs: a script asking a player about
            // its frames waits for the presenter, which waits for this.
            drop(all);
            longest_turn = 0.0;
            script_ms = 0.0;
            report_count += 1;
            if let Some(code) = probe.as_deref().filter(|_| report_count % 5 == 0) {
                host.take_console();
                host.eval_console(code);
                for line in host.take_console() {
                    println!("[watch] eval: {line}");
                }
            }
            // Live frames: how many pictures came, and what is in them (a
            // sum of their pixels, to see them change). SLOP_WATCH_FRAME_CLICK
            // "seconds,x,y" clicks in the first frame at that time.
            let pictures = host.take_frame_pictures();
            if let Some((node, image)) = pictures.last() {
                let sum: u64 = image.rgba.iter().step_by(97).map(|b| u64::from(*b)).sum();
                println!("[watch] frame {node}: {} pictures, {}x{}, sum {sum}", pictures.len(), image.width, image.height);
            }
            if let Some((at, x, y)) = frame_click.filter(|c| f64::from(report_count) >= c.0)
                && let Some(frame) = host.frame_nodes().first().copied()
            {
                frame_click = None;
                println!("[watch] click in frame {frame} at {x},{y} (after {at} s)");
                host.frame_input(frame, frames::ToFrame::Click { x, y });
            }
        }
    }
    if profile_all {
        println!("[watch] post-load JS profile (top 30):\n{}", host.profile_top(30));
    }
    if std::env::var_os("SLOP_DEBUG_SABR").is_some() {
        print!("{}", bugreport::sabr_report());
    }
    let final_times: Vec<String> = host.media_report().iter().map(|r| format!("{:.1} s", r.time)).collect();
    println!(
        "[watch] verdict: {seconds_seen} s playing, {frozen_seconds} s frozen picture, {black_seconds} s black, {stopped_seconds} s media clock stopped; media time {}",
        if final_times.is_empty() { "-".to_string() } else { final_times.join(", ") }
    );
    0
}

/// Uncaught script errors among console lines.
fn script_errors(console: &[String]) -> u64 {
    console.iter().filter(|l| l.starts_with('✖')).count() as u64
}

/// The toolbar's line about a load that has finished (see
/// `App::toolbar_info`), with the progress bar while pictures still come.
/// The rows of the load timing chart (F9) for a load, on one time axis
/// from its start, and the chart's title.
fn timing_rows(info: &LoadInfo) -> (String, Vec<view::TimingRow>) {
    let ms = |d: Duration| d.as_secs_f32() * 1000.0;
    let mut rows = Vec::new();
    let mut at = 0.0;
    let colors = [slop_gfx::rgb(138, 180, 248), slop_gfx::rgb(129, 201, 149), slop_gfx::rgb(253, 214, 99), slop_gfx::rgb(242, 139, 130), slop_gfx::rgb(197, 138, 249), slop_gfx::rgb(120, 217, 236), slop_gfx::rgb(252, 173, 112)];
    for (i, (label, took)) in info.phases.iter().enumerate() {
        rows.push(view::TimingRow { label: label.to_string(), start: at, ms: ms(*took), color: colors[i % colors.len()] });
        at += ms(*took);
    }
    let Some(shown) = info.shown_after.map(ms) else {
        return ("Laddtider – sidan laddas…".into(), rows);
    };
    // What is left until the window had the page: the hand-over from the
    // loader thread (and a busy window).
    if shown - at >= 1.0 {
        rows.push(view::TimingRow { label: "Till fönstret".into(), start: at, ms: shown - at, color: slop_gfx::rgb(154, 160, 166) });
    }
    let mut end = shown;
    if let Some(layout) = info.layout.map(ms) {
        rows.push(view::TimingRow { label: "Stil och layout".into(), start: end, ms: layout, color: slop_gfx::rgb(197, 138, 249) });
        end += layout;
    }
    if let Some(paint) = info.paint.map(ms) {
        rows.push(view::TimingRow { label: "Målning".into(), start: end, ms: paint, color: slop_gfx::rgb(120, 217, 236) });
        end += paint;
    }
    if let (Some(done), true) = (info.fonts_done.map(ms), info.fonts > 0) {
        rows.push(view::TimingRow { label: format!("Typsnitt {} (efter visning)", info.fonts), start: shown, ms: (done - shown).max(0.0), color: slop_gfx::rgb(129, 201, 149) });
    }
    let (arrived, asked) = info.images;
    if asked > 0 {
        let until = info.images_done.map(ms).or(info.started.map(|t| ms(t.elapsed()))).unwrap_or(shown);
        let label = format!("Bilder {arrived}/{asked}");
        rows.push(view::TimingRow { label, start: shown, ms: (until - shown).max(0.0), color: slop_gfx::rgb(252, 173, 112) });
    }
    (format!("Laddtider – visad efter {} ms, klar efter {} ms (F9)", shown.round(), end.round()), rows)
}

fn load_summary(shown_after: Option<Duration>, stats: slop_net::Stats, script_errors: u64, (arrived, asked): (usize, usize)) -> (Option<f32>, String, bool) {
    let errors = stats.failed + script_errors;
    let mut parts = Vec::new();
    let progress = (arrived < asked).then(|| 0.85 + 0.15 * arrived as f32 / asked as f32);
    if progress.is_some() {
        parts.push(format!("bilder {arrived}/{asked}"));
    }
    if let Some(t) = shown_after {
        parts.push(format!("{:.1} s", t.as_secs_f64()).replace('.', ","));
    }
    if stats.requests > 0 {
        parts.push(format!("{} förfr.", stats.requests));
        let kb = stats.bytes as f64 / 1024.0;
        parts.push(if kb < 1000.0 { format!("{kb:.0} kB") } else { format!("{:.1} MB", kb / 1024.0).replace('.', ",") });
        if stats.cached > 0 {
            parts.push(format!("{} % cache", stats.cached * 100 / stats.requests));
        }
    }
    if stats.blocked > 0 {
        parts.push(format!("{} blockerade", stats.blocked));
    }
    if errors > 0 {
        parts.push(format!("{errors} fel"));
    }
    (progress, parts.join(" · "), errors > 0)
}

/// Render a page off-screen, exactly as the window would, and save it as PNG.
fn screenshot(args: &[String], scripts: bool, gpu: bool, no_chrome: bool, multiprocess: bool) -> i32 {
    let (Some(target), Some(out)) = (args.first(), args.get(1)) else {
        eprintln!("usage: slopbrowse [--no-chrome] [--gpu] [--multiprocess] --screenshot <url> <out.png> [width] [height] [scroll-y]");
        return 2;
    };
    let width: u32 = args.get(2).and_then(|w| w.parse().ok()).unwrap_or(1100);
    let height: u32 = args.get(3).and_then(|h| h.parse().ok()).unwrap_or(800);
    let scroll_y: f32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    if multiprocess
        && !gpu
        && scroll_y == 0.0
        && let Ok(url) = parse_user_url(target)
        && matches!(url.scheme(), "http" | "https")
    {
        let client = cli_client();
        return match multiprocess::render_url_out_of_process(client, &url, width, height, scripts) {
            Ok((pid, canvas)) => match std::fs::write(out, canvas.to_png()) {
                Ok(()) => {
                    eprintln!("slopbrowse: rendered out-of-process (renderer PID {pid}) -> {out}");
                    0
                }
                Err(e) => {
                    eprintln!("slopbrowse: {out}: {e}");
                    1
                }
            },
            Err(e) => {
                eprintln!("slopbrowse: {e}");
                1
            }
        };
    }
    let settings = settings::Settings::load();
    let env_vertical = std::env::var("SLOP_VERTICAL_TABS").ok();
    let (vertical_tabs, vertical_tabs_mode, sidebar_revealed) = match env_vertical.as_deref() {
        Some("off" | "0" | "false") => (false, settings.vertical_tabs_mode, false),
        Some("autohide-hidden") => (true, settings::VerticalTabsMode::AutoHide, false),
        Some(v) => {
            let mode = settings::VerticalTabsMode::from_key(v).unwrap_or(settings::VerticalTabsMode::Expanded);
            (true, mode, true)
        }
        None => (settings.vertical_tabs, settings.vertical_tabs_mode, settings.vertical_tabs_mode != settings::VerticalTabsMode::AutoHide),
    };
    let theme_mode = match std::env::var("SLOP_THEME").ok().as_deref() {
        Some(k) => settings::ThemeMode::from_key(k).unwrap_or(settings.theme),
        None => settings.theme,
    };
    let theme = theme::Theme::for_mode(theme_mode);
    slop_css::media::set_prefers_dark(theme.is_dark);
    let mut metrics = theme::Metrics::for_density(settings.density);
    if vertical_tabs {
        metrics.tab_height = 0.0;
        metrics.total_height = metrics.bar_height;
    }
    let toolbar_h: f32 = if no_chrome { 0.0 } else { metrics.total_height };
    let left_w: f32 = if no_chrome || !vertical_tabs || vertical_tabs_mode == settings::VerticalTabsMode::AutoHide {
        0.0
    } else {
        chrome::vertical_sidebar_panel_width_css(true, vertical_tabs_mode, sidebar_revealed, metrics, width as f32)
    };
    let viewport_w: f32 = (width as f32 - left_w).max(1.0);
    let viewport_h: f32 = (height as f32 - toolbar_h).max(1.0);
    let started = Instant::now();
    // SLOP_WINDOW_LOAD=1: load as the window does (pictures, backgrounds, web fonts and
    // iframes left for later, timers cut short), to time when it shows the page.
    let window = std::env::var_os("SLOP_WINDOW_LOAD").is_some();
    let wait = if window { Wait::None } else { offscreen_wait() };
    let how = LoadOptions { reload: false, scripts, viewport: (viewport_w, viewport_h), post: None, wait, frames: true, window, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
    let client = cli_client();
    let mut console = Vec::new();
    let env_text_zoom = env_text_zoom();
    if let Some(tz) = env_text_zoom {
        script::set_text_zoom(tz);
    }
    let fake_update = update::fake_release_from_env();
    // The browser's own pages, made from the profile as the window makes them.
    let builtin = cli_builtin_page(target.as_str(), &settings, &theme, fake_update.as_ref());
    let page = match builtin {
        Some(page) => page,
        None => match parse_user_url(target).and_then(|url| load_following(&client, &url, how)) {
            Ok(mut p) => {
                if let Some(host) = &mut p.host {
                    console = host.take_console();
                }
                p.page
            }
            Err(e) => error_page(parse_user_url(target).unwrap_or_else(|_| Url::parse("about:error").unwrap()), &e, None),
        },
    };
    let loaded = started.elapsed();
    let (_, info, info_alert) = load_summary(Some(loaded), client.stats(), script_errors(&console), (0, 0));
    let mut fonts = FontLibrary::new();
    register_fonts(&mut fonts, &page);
    let t = Instant::now();
    let tz = env_text_zoom.unwrap_or(1.0);
    let layout = slop_style::with_text_zoom(tz, || page.render(&mut fonts, viewport_w, viewport_h, 1.0, None));
    let rendered = t.elapsed();
    // SLOP_BENCH=n: style and lay out n more times, for profiling and timing.
    if let Some(n) = std::env::var("SLOP_BENCH").ok().and_then(|v| v.parse::<u32>().ok()).filter(|&n| n > 0) {
        let t = Instant::now();
        for _ in 0..n {
            std::hint::black_box(slop_style::with_text_zoom(tz, || page.render(&mut fonts, viewport_w, viewport_h, 1.0, None)));
        }
        eprintln!("bench: {:.1} ms per style + layout ({n} runs)", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
    }
    if std::env::var_os("SLOP_DEBUG_ITEMS").is_some() {
        for item in &layout.items {
            let line = match item {
                slop_layout::DisplayItem::Text { x, baseline, text, size, color, alpha, .. } => format!("text {x:.0},{baseline:.0} {size}px #{color:06x}/{alpha} {:?}", text.chars().take(40).collect::<String>()),
                slop_layout::DisplayItem::Backgrounds { paint, items, .. } => format!("backgrounds {paint:?} {} tiles", items.len().saturating_sub(2)),
                other => format!("{other:?}").chars().take(140).collect(),
            };
            eprintln!("{line}");
        }
    }
    let mut canvas = Canvas::new(width as usize, height as usize);
    let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
    let scroll_y = scroll_y.clamp(0.0, (layout.height - viewport_h).max(0.0));
    let t = Instant::now();
    view::paint_viewport_at(&mut canvas, &mut fonts, &layout, &pictures, &mut view::ScaledImages::default(), scroll_y, 1.0, left_w.round() as i32, toolbar_h.round() as i32);
    let cpu_paint = t.elapsed();
    if std::env::var_os("SLOP_TIMING").is_some() {
        eprintln!("paint: {:.1} ms", cpu_paint.as_secs_f64() * 1000.0);
    }
    if gpu {
        let top_px = if no_chrome { 0 } else { toolbar_h.round() as i32 };
        let tg = Instant::now();
        match gpu_view::GpuState::new_headless(width, height) {
            Ok(mut gpu) => {
                gpu.viewport_left_px = left_w.round() as i32;
                let stats = gpu.render_browser_frame(
                    width,
                    height,
                    &mut fonts,
                    Some(&layout),
                    Some(&pictures),
                    scroll_y,
                    1.0,
                    1.0,
                    top_px,
                    None,
                    &[],
                    None,
                    None,
                    None,
                    false,
                );
                match stats {
                    Ok(stats) => {
                        let mut gpu_canvas = Canvas::new(width as usize, height as usize);
                        let _ = gpu.readback_to_canvas(&mut gpu_canvas);
                        let psnr = gpu_view::psnr_canvas_from_row(&canvas, &gpu_canvas, top_px as usize);
                        eprintln!(
                            "gpu paint (cold+init): {:.1} ms (cpu {:.1} ms), {} passes, {} draw calls, {} instances, PSNR vs CPU: {:.2} dB",
                            tg.elapsed().as_secs_f64() * 1000.0,
                            cpu_paint.as_secs_f64() * 1000.0,
                            stats.passes,
                            stats.draw_calls,
                            stats.instances,
                            psnr
                        );
                        // Optional warm scroll benchmark: SLOP_BENCH=n measures warm cached-scene scroll frames!
                        if let Some(n) = std::env::var("SLOP_BENCH").ok().and_then(|v| v.parse::<u32>().ok()).filter(|&n| n > 0) {
                            let tw = Instant::now();
                            for i in 0..n {
                                let sy = (scroll_y + (i as f32 * 17.0)).min((layout.height - viewport_h).max(0.0));
                                let _ = gpu.render_browser_frame(width, height, &mut fonts, Some(&layout), Some(&pictures), sy, 1.0, 1.0, top_px, None, &[], None, None, None, false);
                            }
                            eprintln!("gpu warm scroll: {:.3} ms/frame ({n} frames)", tw.elapsed().as_secs_f64() * 1000.0 / n as f64);
                        }
                        canvas = gpu_canvas;
                    }
                    Err(e) => eprintln!("slopbrowse: GPU screenshot failed ({e}), keeping CPU output"),
                }
            }
            Err(e) => eprintln!("slopbrowse: GPU init failed ({e}), keeping CPU output"),
        }
    }
    if !no_chrome {
        let address = shown_address(&page.url);
        let title = page.title.clone().unwrap_or_else(|| page.url.to_string());
        let about_icon = (page.url.scheme() == "about").then(icons::app_icon_image).flatten();
        let tabs = [chrome::TabView { title: &title, pinned: false, loading: false, audible: false, muted: false, duplicate: tab_duplicates::DuplicateKind::None, favicon: about_icon.as_ref() }];
        let mut cache = chrome::ChromeCache::default();
        let mut geo = chrome::ChromeGeometry::default();
        let stats = client.stats();
        let errors = stats.failed + script_errors(&console);
        let state = chrome::ChromeState {
            tabs: &tabs,
            active: 0,
            dragging_tab: None,
            spinner_frame: 0,
            can_back: false,
            can_forward: false,
            address: &address,
            edit: None,
            bookmarked: page.url.scheme().starts_with("http").then_some(false),
            loading: false,
            zoom: env_text_zoom.unwrap_or(1.0),
            zoom_text_only: env_text_zoom.is_some() || settings.zoom_text_only,
            progress: None,
            info: &info,
            info_alert,
            error_count: errors,
            show_load_stats: settings.show_load_stats,
            adblock_enabled: settings.adblock,
            adblock_paused: page.url.host().is_some_and(|h| settings.is_adblock_paused(h)),
            adblock_blocked: stats.blocked,
            is_web_page: matches!(page.url.scheme(), "http" | "https"),
            menu_open: std::env::var_os("SLOP_SHOW_MENU").is_some(),
            preview_close_duplicates: false,
            update_available: fake_update.is_some(),
            site_popover_open: false,
            hover: chrome::ChromeHover::None,
            pressed: None,
            theme,
            metrics,
            gpu_loading_overlay: false,
            vertical_tabs,
            vertical_tabs_mode,
            sidebar_revealed,
            vertical_tab_scroll: 0.0,
        };
        chrome::paint_toolbar(&mut canvas, &mut fonts, &mut cache, &state, 1.0, &mut geo);
        if vertical_tabs {
            let top_px = metrics.total_height.round();
            let panel_h = (height as f32 - top_px).max(0.0);
            chrome::paint_vertical_tabs_at(&mut canvas, &mut fonts, &mut cache, &state, 1.0, top_px, top_px, panel_h, width as f32, &mut geo);
        }
        // SLOP_SHOW_MENU=1: with the browser menu open.
        if std::env::var_os("SLOP_SHOW_MENU").is_some() {
            let menu_zoom_pct = (env_text_zoom.unwrap_or(1.0) * 100.0).round() as u32;
            let menu_text_only = env_text_zoom.is_some() || settings.zoom_text_only;
            let commands = menu::app_commands(Some(false), menu_zoom_pct, menu_text_only, theme_mode, settings.density, vertical_tabs, settings.password_manager, fake_update.as_ref());
            let m = menu::Menu::new(commands, (width as f32 - 4.0, metrics.total_height - 2.0), (width as f32, height as f32), 1.0);
            chrome::paint_menu(&mut canvas, &mut fonts, &mut cache, &m, Some(3), (0.0, 0.0), &theme, 1.0);
        }
        // SLOP_SHOW_DOWNLOAD=1: with the bar for the newest download, as the window shows it.
        if std::env::var_os("SLOP_SHOW_DOWNLOAD").is_some() {
            if let Some(d) = downloads::Downloads::load().all().last() {
                let (detail, failed, actions) = download_bar_contents(d);
                chrome::paint_download_bar(&mut canvas, &mut fonts, &mut cache, &d.name, &detail, failed, &actions, chrome::ChromeHover::None, &theme, 1.0, &mut Default::default());
            }
        }
    }
    eprintln!(
        "loaded in {:.0} ms ({} nodes, {} style sheets, {} images, {} web fonts), styled + laid out in {:.0} ms, {} display items",
        loaded.as_secs_f64() * 1000.0,
        page.dom.nodes.len(),
        page.sheets.len(),
        page.images.len(),
        page.web_fonts.len(),
        rendered.as_secs_f64() * 1000.0,
        layout.items.len()
    );
    match std::fs::write(out, canvas.to_png()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("slopbrowse: {out}: {e}");
            1
        }
    }
}

/// Accept "example.com" as well as full URLs, like an address bar does.
fn parse_user_url(input: &str) -> Result<Url, String> {
    parse_user_input(input, settings::Search::DuckDuckGo)
}

/// The address typed, a `!bang` search shortcut, or a search for the words with `search`.
fn parse_user_input(input: &str, search: settings::Search) -> Result<Url, String> {
    let s = input.trim();
    let has_scheme = bangs::has_explicit_scheme(s);
    if !has_scheme
        && let Some(m) = bangs::parse_bang(s)
    {
        return Url::parse(&m.expand_url()).map_err(|e| format!("{e}: {s}"));
    }
    // `example.com`, `localhost:8000`, `192.168.0.1` are addresses; words are a search.
    let looks_like_host = !s.contains(char::is_whitespace) && (s.contains('.') || s.contains(':') || s.starts_with("localhost"));
    if !has_scheme && !looks_like_host && !s.is_empty() {
        return Url::parse(&format!("{}{}", search.url(), query_encode(s))).map_err(|e| format!("{e}: {s}"));
    }
    // This computer and addresses on the local network seldom have
    // certificates: they get plain http, everything else https.
    let host = s.split(['/', '?', '#']).next().unwrap_or(s);
    let host = if host.starts_with('[') { host.split(']').next().unwrap_or(host) } else { host.rsplit_once(':').map_or(host, |(h, _)| h) };
    let local = host == "localhost" || host.ends_with(".localhost") || host.starts_with('[') || (!host.is_empty() && host.split('.').count() == 4 && host.split('.').all(|p| p.parse::<u8>().is_ok()));
    let full = match (has_scheme, local) {
        (true, _) => s.to_string(),
        (false, true) => format!("http://{s}"),
        (false, false) => format!("https://{s}"),
    };
    Url::parse(&full).map_err(|e| format!("{e}: {s}"))
}

/// Encode text for a query string value (application/x-www-form-urlencoded).
fn query_encode(s: &str) -> String {
    bangs::query_encode(s)
}

/// The shadow root `node` sits in, if any.
fn shadow_scope(dom: &slop_html::Document, node: slop_html::NodeId) -> Option<slop_html::NodeId> {
    let mut at = dom.parent(node);
    while let Some(n) = at {
        if dom.is_shadow_root(n) {
            return Some(n);
        }
        at = dom.parent(n);
    }
    None
}

/// A `<style>` element: HTML's, or SVG's, which styles the whole
/// document too (an icon sprite's `.st0 { fill: ... }` rules apply to the
/// `<use>` copies elsewhere on the page). One with a `type` other than
/// CSS is no style sheet (HTML 4.2.6, SVG 2 §6.4).
fn is_style_element(e: &slop_html::ElementData) -> bool {
    e.name == "style"
        && matches!(e.namespace, slop_html::Namespace::Html | slop_html::Namespace::Svg)
        && e.attr("type").is_none_or(|t| {
            let t = t.trim();
            t.is_empty() || t.eq_ignore_ascii_case("text/css")
        })
}

/// `<style>` elements in document order.
fn inline_sheets(dom: &slop_html::Document) -> Vec<AuthorSheet> {
    dom.composed_descendants(slop_html::Document::ROOT)
        .filter_map(|n| {
            let e = dom.element(n)?;
            (is_style_element(e) && !dom.disabled_sheets.contains(&n)).then(|| AuthorSheet {
                sheet: Arc::new(slop_css::parse_stylesheet(&dom.text_content(n))),
                media: e.attr("media").map(str::to_string),
                scope: shadow_scope(dom, n),
                owner_parent: if e.attr("data-adopted").is_some() && shadow_scope(dom, n).is_none() { None } else { dom.parent(n) },
            })
        })
        .collect()
}

/// Make a page's downloaded `@font-face` fonts available to layout.
fn register_fonts(fonts: &mut FontLibrary, page: &Page) {
    register_web_fonts(fonts, &page.web_fonts);
}

fn register_web_fonts(fonts: &mut FontLibrary, web_fonts: &[WebFont]) {
    for font in web_fonts {
        // A font we cannot parse simply falls back to the next family.
        if let Err(e) = fonts.add_web_font(&font.family, font.bold, font.italic, font.data.clone()) {
            if std::env::var_os("SLOP_DEBUG_FONTS").is_some() {
                eprintln!("web font {:?} ({} bytes): {e}", font.family, font.data.len());
            }
        } else if std::env::var_os("SLOP_DEBUG_FONTS").is_some() {
            eprintln!("web font {:?} bold={} italic={} loaded", font.family, font.bold, font.italic);
        }
    }
}

/// Paint a fullscreen `<video>` frame aspect-fit centered over a solid black background.
fn paint_fullscreen_video(canvas: &mut Canvas, img: &slop_image::Image) {
    canvas.fill_rect(0, 0, canvas.width as i32, canvas.height as i32, 0x000000);
    if img.width == 0 || img.height == 0 || canvas.width == 0 || canvas.height == 0 {
        return;
    }
    let cw = canvas.width as f32;
    let ch = canvas.height as f32;
    let scale = (cw / img.width as f32).min(ch / img.height as f32);
    let tw = ((img.width as f32 * scale).round() as u32).max(1);
    let th = ((img.height as f32 * scale).round() as u32).max(1);
    let scaled = if tw == img.width && th == img.height { img.clone() } else { img.resize(tw, th) };
    let dx = (canvas.width as i32 - tw as i32) / 2;
    let dy = (canvas.height as i32 - th as i32) / 2;
    canvas.draw_rgba(&scaled.rgba, scaled.width as usize, scaled.height as usize, dx, dy, 255);
}

/// Extract a readable message from a caught panic payload.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "okänt internt fel".to_string()
    }
}

/// Run `job` over `inputs` on a few threads, keeping the results in order.
/// Panics inside individual items are caught and replaced with `R::default()`,
/// preserving exact 1-to-1 index alignment with `inputs`.
pub(crate) fn parallel<T: Sync, R: Send + Default>(inputs: &[T], job: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if inputs.is_empty() {
        return Vec::new();
    }
    if inputs.len() == 1 {
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&inputs[0]))).unwrap_or_default();
        return vec![out];
    }
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..FETCH_THREADS.min(inputs.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(input) = inputs.get(i) else { break done };
                        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(input))).unwrap_or_default();
                        done.push((i, out));
                    }
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });
    results.sort_by_key(|r| r.0);
    results.into_iter().map(|r| r.1).collect()
}

/// Make every `url()` in a style sheet absolute, so values can be used
/// without knowing which sheet they came from.
fn absolutize(sheet: &mut slop_css::Stylesheet, base: &Url) {
    use slop_css::{ComponentValue as CV, Rule, Token};
    fn values(list: &mut [CV], base: &Url, in_url: bool) {
        for v in list {
            match v {
                CV::Token(Token::Url(u)) => {
                    if let Ok(abs) = base.join(u.trim()) {
                        *u = abs.to_string();
                    }
                }
                CV::Token(Token::Str(u)) if in_url => {
                    if let Ok(abs) = base.join(u.trim()) {
                        *u = abs.to_string();
                    }
                }
                CV::Function { name, values: inner } => {
                    let url_like = name == "url" || name.ends_with("image-set");
                    values(inner, base, url_like);
                }
                CV::Block { values: inner, .. } => values(inner, base, false),
                _ => {}
            }
        }
    }
    fn rules(list: &mut [Rule], base: &Url) {
        for r in list {
            match r {
                Rule::Style(s) => s.declarations.iter_mut().for_each(|d| values(&mut d.value, base, false)),
                Rule::FontFace(d) => d.iter_mut().for_each(|d| values(&mut d.value, base, false)),
                Rule::Keyframes { frames, .. } => frames.iter_mut().flat_map(|f| f.1.iter_mut()).for_each(|d| values(&mut d.value, base, false)),
                Rule::Media { rules: inner, .. } | Rule::Group(inner) | Rule::Layer { rules: Some(inner), .. } | Rule::Container { rules: inner, .. } => rules(inner, base),
                Rule::Import { .. } | Rule::Property { .. } | Rule::PositionTry { .. } | Rule::CounterStyle { .. } | Rule::FontPaletteValues { .. } | Rule::Layer { rules: None, .. } => {}
            }
        }
    }
    rules(&mut sheet.rules, base);
}

/// The background images the styled document uses, fetched and decoded.
fn fetch_backgrounds(client: &Client, dom: &slop_html::Document, sheets: &[AuthorSheet], doc_url: &Url, base: &Url, options: &RequestOptions, viewport: (f32, f32), csp: &csp::Csp) -> HashMap<String, Picture> {
    if base.host().is_some_and(adblock::is_images_disabled) {
        return HashMap::new();
    }
    let env = MediaEnv { width: viewport.0, height: viewport.1, device_pixel_ratio: 1.0 };
    let styles = slop_style::Styler::new(dom, sheets, &env).style(dom, &HashMap::new(), None);
    let mut wanted: Vec<String> = Vec::new();
    // Images in generated content (`content: url(icon.png)`) are drawn by URL too.
    for p in styles.before.values().chain(styles.after.values()) {
        if let Some(url) = p.image.as_deref().filter(|_| p.style.display != slop_style::Display::None) {
            if wanted.len() < MAX_BACKGROUNDS && !wanted.iter().any(|w| w == url) {
                wanted.push(url.to_string());
            }
        }
    }
    let pseudo = styles.before.values().chain(styles.after.values()).map(|p| &p.style);
    for style in styles.iter().flatten().chain(pseudo) {
        if style.display == slop_style::Display::None {
            continue;
        }
        // Mask and border images load like background images: all are drawn by URL.
        for url in slop_style::background::urls(&style.background)
            .chain(slop_style::background::urls(&style.mask))
            .chain(style.border_image.as_deref().and_then(|bi| bi.url()))
        {
            if wanted.len() < MAX_BACKGROUNDS && !wanted.iter().any(|w| w == url) {
                wanted.push(url.to_string());
            }
        }
    }
    let decoded = parallel(&wanted, |raw| {
        // Sheet URLs are absolute already; `style` attributes are relative to the document.
        let u = csp.upgrade_url(&base.join(raw.trim()).ok()?);
        if !csp.allows_image(doc_url, &u) {
            return None;
        }
        if u.scheme() == "data" || matches!(u.scheme(), "http" | "https" | "file") {
            let r = client.get_with(&u, &options.clone().with_destination(slop_net::Destination::Image)).ok().filter(|r| r.is_success() && r.body.len() <= MAX_IMAGE_BYTES)?;
            Picture::decode(&r.body)
        } else {
            None
        }
    });
    wanted.into_iter().zip(decoded).filter_map(|(u, i)| Some((u, i?))).collect()
}

/// Fetch any background / mask / generated-content images in `styles` that
/// have not been requested yet (`seen`), for live iframes whose scripts add
/// classes or inline styles after the initial load.
fn fetch_new_backgrounds(
    client: &Client,
    styles: &slop_style::StyleMap,
    doc_url: &Url,
    base: &Url,
    options: &RequestOptions,
    seen: &mut std::collections::HashSet<String>,
    csp: &csp::Csp,
) -> HashMap<String, Picture> {
    if base.host().is_some_and(adblock::is_images_disabled) {
        return HashMap::new();
    }
    let mut wanted: Vec<String> = Vec::new();
    let mut consider = |url: &str| {
        if seen.len() + wanted.len() < MAX_BACKGROUNDS && !seen.contains(url) && !wanted.iter().any(|w| w == url) {
            wanted.push(url.to_string());
        }
    };
    for p in styles.before.values().chain(styles.after.values()) {
        if let Some(url) = p.image.as_deref().filter(|_| p.style.display != slop_style::Display::None) {
            consider(url);
        }
    }
    let pseudo = styles.before.values().chain(styles.after.values()).map(|p| &p.style);
    for style in styles.iter().flatten().chain(pseudo) {
        if style.display == slop_style::Display::None {
            continue;
        }
        for url in slop_style::background::urls(&style.background)
            .chain(slop_style::background::urls(&style.mask))
            .chain(style.border_image.as_deref().and_then(|bi| bi.url()))
        {
            consider(url);
        }
    }
    if wanted.is_empty() {
        return HashMap::new();
    }
    for u in &wanted {
        seen.insert(u.clone());
    }
    let decoded = parallel(&wanted, |raw| {
        let u = csp.upgrade_url(&base.join(raw.trim()).ok()?);
        if !csp.allows_image(doc_url, &u) {
            return None;
        }
        if u.scheme() == "data" || matches!(u.scheme(), "http" | "https" | "file") {
            let r = client.get_with(&u, &options.clone().with_destination(slop_net::Destination::Image)).ok().filter(|r| r.is_success() && r.body.len() <= MAX_IMAGE_BYTES)?;
            Picture::decode(&r.body)
        } else {
            None
        }
    });
    wanted.into_iter().zip(decoded).filter_map(|(u, i)| Some((u, i?))).collect()
}

/// A fetched style sheet (its `url()`s made absolute) and the URL it came from.
type FetchedSheet = Option<(Arc<slop_css::Stylesheet>, Url)>;

/// Style sheet files by URL, each fetched and parsed once however many
/// sheets link or `@import` it, and shared between the threads fetching a
/// document's sheets. A file is filled in on its own: its imports are
/// looked up after it is in, so no thread waits for one file while
/// holding another (sheets importing each other cannot deadlock).
#[derive(Clone, Default)]
struct SheetFiles(Arc<Mutex<HashMap<String, Arc<std::sync::OnceLock<FetchedSheet>>>>>);

impl SheetFiles {
    fn get(&self, client: &Client, url: &Url, options: &RequestOptions, quirks: bool) -> FetchedSheet {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner()).entry(url.to_string()).or_default().clone();
        slot.get_or_init(|| {
            let response = client.get_with(url, &options.clone().with_destination(slop_net::Destination::Style)).ok().filter(|r| r.is_success())?;
            // HTML 4.6.6.11: in standards mode, stylesheets served with a non-CSS
            // MIME type (e.g. text/html error or decoy pages) must be ignored.
            if !quirks
                && let Some(ct) = response.content_type()
            {
                let mime = ct.split(';').next().unwrap_or("").trim();
                if !mime.is_empty() && !mime.eq_ignore_ascii_case("text/css") && !mime.eq_ignore_ascii_case("application/octet-stream") {
                    return None;
                }
            }
            let css = slop_net::encoding::decode_css(&response.body, response.content_type(), None);
            let mut sheet = slop_css::parse_stylesheet(&css);
            absolutize(&mut sheet, &response.url);
            Some((Arc::new(sheet), response.url))
        })
        .clone()
    }
}

/// A style sheet and everything it `@import`s (imports first, as they
/// cascade). `chain` holds the sheets importing this one: a sheet that
/// imports one of them (a cycle) has that import left out.
fn fetch_sheet(client: &Client, files: &SheetFiles, url: &Url, options: &RequestOptions, env: &MediaEnv, quirks: bool, depth: usize, chain: &mut Vec<Url>, out: &mut Vec<(Arc<slop_css::Stylesheet>, Url)>) {
    let Some((sheet, final_url)) = files.get(client, url, options, quirks) else { return };
    let len = chain.len();
    chain.push(url.clone());
    if final_url != *url {
        chain.push(final_url.clone());
    }
    import_into(client, files, &sheet, &final_url, options, env, quirks, depth, chain, out);
    chain.truncate(len);
    out.push((sheet, final_url));
}

fn import_into(client: &Client, files: &SheetFiles, sheet: &slop_css::Stylesheet, base: &Url, options: &RequestOptions, env: &MediaEnv, quirks: bool, depth: usize, chain: &mut Vec<Url>, out: &mut Vec<(Arc<slop_css::Stylesheet>, Url)>) {
    if depth >= MAX_IMPORT_DEPTH {
        return;
    }
    let Some(last_import) = sheet.rules.iter().rposition(|r| matches!(r, slop_css::parser::Rule::Import { .. })) else {
        return;
    };
    for rule in &sheet.rules[..=last_import] {
        match rule {
            slop_css::parser::Rule::Layer { names, rules: None } => {
                // Preserve `@layer` statements that precede `@import` so layer order
                // is established before imported layered stylesheets are flattened.
                if out.len() < MAX_STYLESHEETS {
                    out.push((
                        Arc::new(slop_css::Stylesheet {
                            rules: vec![slop_css::parser::Rule::Layer { names: names.clone(), rules: None }],
                        }),
                        base.clone(),
                    ));
                }
            }
            slop_css::parser::Rule::Import { url: raw_url, layer, supports, media } => {
                let applies = supports.unwrap_or(true) && (media.is_empty() || slop_css::media::evaluate(media, env));
                if !applies {
                    // CSS Cascade 5 §3: a named layer on a conditional `@import` is still
                    // registered in the layer order even when media/supports do not match.
                    if let Some(Some(name)) = layer {
                        if out.len() < MAX_STYLESHEETS {
                            out.push((
                                Arc::new(slop_css::Stylesheet {
                                    rules: vec![slop_css::parser::Rule::Layer { names: vec![name.clone()], rules: None }],
                                }),
                                base.clone(),
                            ));
                        }
                    }
                    continue;
                }
                let Ok(url) = base.join(raw_url.trim()) else {
                    continue;
                };
                if out.len() >= MAX_STYLESHEETS || chain.contains(&url) {
                    continue;
                }
                if let Some(layer_name) = layer {
                    let mut sub_out = Vec::new();
                    fetch_sheet(client, files, &url, options, env, quirks, depth + 1, chain, &mut sub_out);
                    let mut combined = Vec::new();
                    let final_url = sub_out.last().map(|(_, u)| u.clone()).unwrap_or_else(|| url.clone());
                    for (sub_sheet, _) in sub_out {
                        combined.extend(sub_sheet.rules.iter().cloned());
                    }
                    let wrapped = if combined.is_empty() {
                        match layer_name {
                            Some(name) => slop_css::parser::Rule::Layer { names: vec![name.clone()], rules: None },
                            None => continue,
                        }
                    } else {
                        slop_css::parser::Rule::Layer {
                            names: layer_name.iter().cloned().collect(),
                            rules: Some(combined),
                        }
                    };
                    out.push((Arc::new(slop_css::Stylesheet { rules: vec![wrapped] }), final_url));
                } else {
                    fetch_sheet(client, files, &url, options, env, quirks, depth + 1, chain, out);
                }
            }
            _ => {}
        }
    }
}

/// WHATWG HTML §4.8.4.3.5 "parse a srcset attribute".
/// Returns `(url, width_descriptor, density_descriptor)` for each valid candidate.
fn parse_srcset_candidates(srcset: &str) -> Vec<(&str, Option<u32>, Option<f64>)> {
    let is_ascii_ws = |b: u8| matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' ');
    let bytes = srcset.as_bytes();
    let len = bytes.len();
    let mut pos = 0;
    let mut out = Vec::new();
    while pos < len {
        while pos < len && (is_ascii_ws(bytes[pos]) || bytes[pos] == b',') {
            pos += 1;
        }
        if pos >= len {
            break;
        }
        let url_start = pos;
        while pos < len && !is_ascii_ws(bytes[pos]) {
            pos += 1;
        }
        let mut url = &srcset[url_start..pos];
        let mut descriptors: Vec<String> = Vec::new();
        if url.ends_with(',') {
            url = url.trim_end_matches(',');
            if url.is_empty() {
                continue;
            }
        } else {
            while pos < len && is_ascii_ws(bytes[pos]) {
                pos += 1;
            }
            let mut state = 0u8; // 0 = in descriptor, 1 = in parens, 2 = after descriptor
            let mut cur = String::new();
            while pos < len {
                let b = bytes[pos];
                match state {
                    0 => {
                        if is_ascii_ws(b) {
                            if !cur.is_empty() {
                                descriptors.push(std::mem::take(&mut cur));
                                state = 2;
                            }
                            pos += 1;
                        } else if b == b',' {
                            pos += 1;
                            if !cur.is_empty() {
                                descriptors.push(std::mem::take(&mut cur));
                            }
                            break;
                        } else if b == b'(' {
                            cur.push('(');
                            state = 1;
                            pos += 1;
                        } else {
                            let ch = srcset[pos..].chars().next().unwrap();
                            cur.push(ch);
                            pos += ch.len_utf8();
                        }
                    }
                    1 => {
                        if b == b')' {
                            cur.push(')');
                            state = 0;
                            pos += 1;
                        } else {
                            let ch = srcset[pos..].chars().next().unwrap();
                            cur.push(ch);
                            pos += ch.len_utf8();
                        }
                    }
                    _ => {
                        if is_ascii_ws(b) {
                            pos += 1;
                        } else {
                            state = 0;
                        }
                    }
                }
            }
            if !cur.is_empty() {
                descriptors.push(cur);
            }
        }
        if url.is_empty() {
            continue;
        }
        let mut width: Option<u32> = None;
        let mut density: Option<f64> = None;
        let mut future_h: Option<u32> = None;
        let mut error = false;
        for tok in &descriptors {
            if tok.len() < 2 {
                error = true;
                break;
            }
            let (rest, last) = (&tok[..tok.len() - 1], tok.as_bytes()[tok.len() - 1]);
            match last {
                b'w' if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) => {
                    if let Ok(v) = rest.parse::<u32>() {
                        if v == 0 || width.is_some() || density.is_some() {
                            error = true;
                        } else {
                            width = Some(v);
                        }
                    } else {
                        error = true;
                    }
                }
                b'x' if is_valid_html_float(rest) => {
                    if let Ok(v) = rest.parse::<f64>() {
                        if v < 0.0 || width.is_some() || density.is_some() || future_h.is_some() {
                            error = true;
                        } else {
                            density = Some(v);
                        }
                    } else {
                        error = true;
                    }
                }
                b'h' if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) => {
                    if let Ok(v) = rest.parse::<u32>() {
                        if v == 0 || future_h.is_some() || density.is_some() {
                            error = true;
                        } else {
                            future_h = Some(v);
                        }
                    } else {
                        error = true;
                    }
                }
                _ => error = true,
            }
            if error {
                break;
            }
        }
        if future_h.is_some() && width.is_none() {
            error = true;
        }
        if !error {
            out.push((url, width, density));
        }
    }
    out
}

fn is_valid_html_float(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && b[i] == b'-' {
        i += 1;
    }
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let has_int = i > int_start;
    let mut has_frac = false;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        has_frac = i > frac_start;
        if !has_frac {
            return false;
        }
    }
    if !has_int && !has_frac {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == b.len()
}

/// Evaluate a `<source-size-value>` CSS length to CSS px (WHATWG §4.8.4.3.6).
fn eval_source_size_length(tok: &str, env: &MediaEnv) -> Option<f32> {
    let s = tok.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<f32>() {
        return (n == 0.0).then_some(0.0);
    }
    let unit_start = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let num: f32 = s[..unit_start].parse().ok()?;
    if num < 0.0 || !num.is_finite() {
        return None;
    }
    let unit = s[unit_start..].to_ascii_lowercase();
    let px = match unit.as_str() {
        "px" => num,
        "cm" => num * 96.0 / 2.54,
        "mm" => num * 96.0 / 25.4,
        "q" => num * 96.0 / 101.6,
        "in" => num * 96.0,
        "pc" => num * 16.0,
        "pt" => num * 96.0 / 72.0,
        "em" | "rem" => num * 16.0,
        "ex" | "ch" => num * 8.0,
        "vw" | "vi" | "svw" | "lvw" | "dvw" => num * env.width / 100.0,
        "vh" | "vb" | "svh" | "lvh" | "dvh" => num * env.height / 100.0,
        "vmin" | "svmin" | "lvmin" | "dvmin" => num * env.width.min(env.height) / 100.0,
        "vmax" | "svmax" | "lvmax" | "dvmax" => num * env.width.max(env.height) / 100.0,
        _ => return None,
    };
    px.is_finite().then_some(px)
}

/// Parse a `sizes` attribute (WHATWG §4.8.4.3.6) into CSS px for `env`.
fn parse_sizes_px(sizes: &str, env: &MediaEnv) -> f32 {
    for raw_item in sizes.split(',') {
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        if let Some(px) = eval_source_size_length(item, env) {
            return px;
        }
        if let Some(split_at) = item.rfind(|c: char| c.is_ascii_whitespace()) {
            let cond = item[..split_at].trim();
            let val = item[split_at..].trim();
            if let Some(px) = eval_source_size_length(val, env) {
                if !cond.is_empty() && slop_css::media::evaluate_text(cond, env) {
                    return px;
                }
            }
        }
    }
    env.width
}

/// The best candidate in a `srcset` given an optional `sizes` attribute and `MediaEnv`.
fn pick_srcset_with_sizes<'a>(srcset: &'a str, sizes: Option<&str>, env: &MediaEnv) -> Option<&'a str> {
    let raw = parse_srcset_candidates(srcset);
    if raw.is_empty() {
        return None;
    }
    let has_w = raw.iter().any(|c| c.1.is_some());
    let source_size = if has_w {
        sizes.map(|s| parse_sizes_px(s, env)).unwrap_or(800.0) as f64
    } else {
        1.0
    };
    let mut candidates: Vec<(&'a str, f64)> = Vec::with_capacity(raw.len());
    for (url, w, x) in raw {
        let density = match (w, x) {
            (Some(w), _) => if source_size > 0.0 { f64::from(w) / source_size } else { f64::INFINITY },
            (None, Some(x)) => x,
            (None, None) => 1.0,
        };
        if !candidates.iter().any(|c| c.1 == density) {
            candidates.push((url, density));
        }
    }
    let dpr = f64::from(env.device_pixel_ratio.max(0.01));
    candidates
        .iter()
        .filter(|c| c.1 >= dpr)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .or_else(|| candidates.iter().max_by(|a, b| a.1.total_cmp(&b.1)))
        .map(|c| c.0)
}

/// The best candidate in a `srcset` for a window about 1100 CSS px wide:
/// the smallest width descriptor of at least 800w (else the largest), or 1x.
fn pick_srcset(srcset: &str) -> Option<&str> {
    let env = MediaEnv { width: 1100.0, height: 756.0, device_pixel_ratio: 1.0 };
    pick_srcset_with_sizes(srcset, None, &env)
}

/// The URL an `<img>` should load (HTML 4.8.4.3 "Images processing model"):
/// a matching `<source>` of its `<picture>`, its `srcset`, its
/// `src`, or a lazy loader's `data-src` when `src` is only a placeholder.
fn image_source(dom: &slop_html::Document, node: slop_html::NodeId) -> Option<String> {
    let e = dom.element(node)?;
    if let Some(document) = external_use(dom, node) {
        return Some(document.to_string());
    }
    if e.is_html("video") {
        return e.attr("poster").map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
    }
    // <embed src> and <object data> showing an image (an SVG file, say).
    if e.is_html("embed") || e.is_html("object") {
        return e.attr(if e.is_html("embed") { "src" } else { "data" }).map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
    }
    let env = MediaEnv { width: 1100.0, height: 756.0, device_pixel_ratio: 1.0 };
    // Lazy loaders park a tiny image in src/srcset and the real one in data-*.
    let placeholder = |s: &str| s.is_empty() || s.starts_with("data:image/gif") || s.starts_with("data:image/svg+xml") && s.len() < 300;
    let pick = |a: Option<&str>, b: Option<&str>, sizes: Option<&str>| -> Option<String> {
        [a, b]
            .into_iter()
            .flatten()
            .filter_map(|s| pick_srcset_with_sizes(s, sizes, &env))
            .find(|u| !placeholder(u))
            .map(str::to_string)
    };
    if let Some(picture) = dom.parent(node).filter(|&p| dom.element(p).is_some_and(|p| p.is_html("picture"))) {
        for &s in dom.children(picture) {
            if s == node {
                break;
            }
            let Some(source) = dom.element(s).filter(|s| s.is_html("source")) else { continue };
            let media_ok = source.attr("media").is_none_or(|m| m.trim().is_empty() || slop_css::media::evaluate_text(m, &env));
            let raw_type = source.attr("type").unwrap_or("").trim();
            let essence = raw_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            let type_ok = raw_type.is_empty()
                || matches!(
                    essence.as_str(),
                    "image/jpeg"
                        | "image/png"
                        | "image/gif"
                        | "image/svg+xml"
                        | "image/bmp"
                        | "image/x-icon"
                        | "image/vnd.microsoft.icon"
                        | "image/webp"
                        | "image/avif"
                        | "image/apng"
                        | "image/heic"
                        | "image/heif"
                        | "image/jxl"
                        | "image/tiff"
                );
            let sizes = source.attr("sizes").or_else(|| e.attr("sizes"));
            if let (true, true, Some(url)) = (media_ok, type_ok, pick(source.attr("srcset"), source.attr("data-srcset"), sizes)) {
                return Some(url);
            }
        }
    }
    let src = e.attr("src").map(str::trim).filter(|s| !placeholder(s));
    pick(e.attr("srcset"), e.attr("data-srcset"), e.attr("sizes"))
        .or(src.map(str::to_string))
        .or_else(|| e.attr("data-src").or(e.attr("data-lazy-src")).or(e.attr("data-original")).map(|s| s.trim().to_string()))
        .or_else(|| e.attr("src").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
}

/// Scripts we can run: classic scripts in JavaScript (not modules, JSON or templates).
fn is_classic_script(e: &slop_html::ElementData) -> bool {
    let kind = e.attr("type").unwrap_or("").trim().to_ascii_lowercase();
    let language = e.attr("language").unwrap_or("").trim().to_ascii_lowercase();
    let javascript = |k: &str| k.is_empty() || k.ends_with("javascript") || k.ends_with("ecmascript") || k.starts_with("javascript1.") || k == "jscript" || k == "livescript";
    javascript(&kind) && (e.attr("type").is_some() || javascript(&language))
}

/// A `<script>`'s `type`, lower-cased.
fn script_type(e: &slop_html::ElementData) -> String {
    e.attr("type").unwrap_or("").trim().to_ascii_lowercase()
}

/// Module scripts: `<script type="module">`.
fn is_module_script(e: &slop_html::ElementData) -> bool {
    script_type(e) == "module"
}

/// A script of the page, as it will run.
#[derive(Debug)]
enum Source {
    Inline(String),
    External(Url),
    InlineModule(String),
    ExternalModule(Url),
}

/// What `collect_scripts` finds in a document.
struct PageScripts {
    /// In the order they run, with whether each is deferred.
    scripts: Vec<(slop_html::NodeId, Source, bool)>,
    import_map: modules::ImportMap,
    /// `<link rel=modulepreload>` URLs.
    preloads: Vec<Url>,
}

/// The page's scripts in the order they run: classic scripts in document
/// order, then the deferred ones (`defer`/`async` classic scripts, and
/// module scripts, which are deferred by default) in document order. With
/// `modules` off, module scripts and import maps are left out.
fn collect_scripts(dom: &slop_html::Document, base: &Url, modules: bool) -> PageScripts {
    collect_scripts_with_csp(dom, base, base, modules, &csp::Csp::default())
}

fn collect_scripts_with_csp(dom: &slop_html::Document, doc_url: &Url, base: &Url, modules: bool, csp: &csp::Csp) -> PageScripts {
    let mut scripts: Vec<(slop_html::NodeId, Source, bool)> = Vec::new();
    let mut import_map = None;
    let mut preloads = Vec::new();
    for n in dom.descendants(slop_html::Document::ROOT) {
        let Some(e) = dom.element(n) else { continue };
        if e.is_html("link") && e.attr("rel").is_some_and(|r| r.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case("modulepreload"))) {
            if let Some(u) = e.attr("href").and_then(|h| base.join(h.trim()).ok()).map(|u| csp.upgrade_url(&u)) {
                if csp.allows_script_url(doc_url, &u, e.attr("nonce")) {
                    preloads.push(u);
                }
            }
            continue;
        }
        // Astro islands import their component and renderer when they hydrate,
        // one island after another; fetching them up front lets them come in parallel.
        if modules && e.name.eq_ignore_ascii_case("astro-island") {
            for attr in ["component-url", "renderer-url"] {
                if let Some(u) = e.attr(attr).and_then(|h| base.join(h.trim()).ok()).map(|u| csp.upgrade_url(&u)) {
                    if csp.allows_script_url(doc_url, &u, e.attr("nonce")) && !preloads.contains(&u) {
                        preloads.push(u);
                    }
                }
            }
            continue;
        }
        // SVG has a <script> of its own, with the same meaning.
        let svg_script = e.namespace == slop_html::Namespace::Svg && e.name == "script";
        if !(e.is_html("script") || svg_script) || scripts.len() >= MAX_SCRIPTS {
            continue;
        }
        // An SVG script names its file with `href` (`xlink:href` in SVG 1.1).
        let src = if svg_script { e.attr("href").or_else(|| e.attr("xlink:href")) } else { e.attr("src") }.map(|s| base.join(s.trim()));
        // `nomodule` scripts are the fallback of browsers without modules
        // (Vite's legacy polyfills and bundles): skipped while modules run.
        if modules && e.attr("nomodule").is_some() {
            continue;
        }
        let nonce = e.attr("nonce");
        if is_classic_script(e) {
            match src {
                // Deferred and async scripts run after the document is parsed.
                Some(Ok(u)) => {
                    let u = csp.upgrade_url(&u);
                    if csp.allows_script_url(doc_url, &u, nonce) {
                        scripts.push((n, Source::External(u), e.attr("defer").is_some() || e.attr("async").is_some()));
                    }
                }
                Some(Err(_)) => {}
                None => {
                    let text = dom.text_content(n);
                    if csp.allows_inline_script(nonce, &text) {
                        scripts.push((n, Source::Inline(text), false));
                    }
                }
            }
        } else if modules && is_module_script(e) {
            match src {
                Some(Ok(u)) => {
                    let u = csp.upgrade_url(&u);
                    if csp.allows_script_url(doc_url, &u, nonce) {
                        scripts.push((n, Source::ExternalModule(u), true));
                    }
                }
                Some(Err(_)) => {}
                None => {
                    let text = dom.text_content(n);
                    if csp.allows_inline_script(nonce, &text) {
                        scripts.push((n, Source::InlineModule(text), true));
                    }
                }
            }
        } else if modules && script_type(e) == "importmap" && import_map.is_none() {
            import_map = Some(modules::ImportMap::parse(&dom.text_content(n), base));
        }
    }
    scripts.sort_by_key(|s| s.2);
    PageScripts { scripts, import_map: import_map.unwrap_or_default(), preloads }
}

fn in_head(dom: &slop_html::Document, mut id: slop_html::NodeId) -> bool {
    while let Some(p) = dom.parent(id) {
        if dom.element(p).is_some_and(|e| e.is_html("head")) {
            return true;
        }
        id = p;
    }
    false
}

/// Run the page's scripts against its DOM. Returns the host that keeps
/// running them, and whether the page had module scripts and all of them failed.
/// When `on_preview` is given, it runs after any leading synchronous inline
/// `<head>` scripts (which set `client-js`, theme classes, and layout prefs
/// before first paint in browsers) and before external or body scripts.
#[allow(clippy::too_many_arguments)]
fn run_scripts(client: &Arc<Client>, dom: slop_html::Document, url: &Url, base: &Url, options: &RequestOptions, viewport: (f32, f32), sheets: Vec<AuthorSheet>, modules: bool, settle_cap: Duration, video_threads: bool, refresher: Option<script::SheetRefresher>, csp: &csp::Csp, mut on_preview: Option<&mut dyn FnMut(&slop_html::Document)>, prefetched_fonts: Option<&FontPrefetch>) -> (script::ScriptHost, bool) {
    let PageScripts { scripts, import_map, preloads } = collect_scripts_with_csp(&dom, url, base, modules, csp);
    let head_inline = if on_preview.is_some() {
        scripts
            .iter()
            .take_while(|(node, source, deferred)| !*deferred && matches!(source, Source::Inline(_)) && in_head(&dom, *node))
            .count()
    } else {
        0
    };
    let timing = std::env::var_os("SLOP_TIMING").is_some();
    // SLOP_PROFILE_NATIVE: sample the engine's own (Rust) functions while the page's scripts run.
    let native_profile = slop_js::sampler::Sampler::from_env();

    // If there are leading synchronous inline `<head>` scripts and a preview
    // is wanted, run just those first (no network wait) so the preview has
    // `client-js` / dark-mode / preference classes already applied.
    let mut dom = Some(dom);
    let mut refresher = refresher;
    let mut host_early = None;
    let mut navigated_early = false;
    if head_inline > 0 {
        let mut h = script::ScriptHost::new(dom.take().unwrap(), url, base, client.clone(), viewport);
        h.set_csp(csp.clone());
        h.set_referrer(options.initiator.as_ref());
        if video_threads {
            h.set_frame_sink(Arc::new(|_, _| {}));
        }
        h.set_sheets(sheets.clone());
        h.set_sheet_refresher(refresher.take());
        // Install a module fetcher before leading `<head>` scripts run so
        // dynamic `import()` (e.g. `data:text/javascript,...` feature probes)
        // succeeds before the full prefetch cache is installed below.
        h.set_module_fetcher(modules::ModuleFetcher::new(client.clone(), options.clone(), import_map.clone()));
        for (node, source, _) in &scripts[..head_inline] {
            if let Source::Inline(text) = source {
                h.run_script(text, &base.to_string(), Some(*node));
                if h.take_navigation_pending() {
                    navigated_early = true;
                    break;
                }
            }
        }
        if !navigated_early {
            if let Some(cb) = on_preview.as_mut() {
                cb(&h.dom());
            }
        }
        host_early = Some(h);
    } else if let Some(cb) = on_preview.as_mut() {
        cb(dom.as_ref().unwrap());
    }

    if navigated_early {
        let mut host = host_early.unwrap();
        host.finish_loading();
        host.loaded();
        return (host, false);
    }

    let remaining = &scripts[head_inline..];
    let sources = parallel(remaining, |(_, source, _)| match source {
        // Named by the base URL: it is what `import()` in them resolves against.
        Source::Inline(text) => Some((text.clone(), base.to_string())),
        Source::External(u) => {
            let r = client.get_with(u, options).ok().filter(|r| r.is_success() && r.body.len() <= MAX_SCRIPT_BYTES)?;
            Some((encoding::decode(&r.body, Some("text/javascript; charset=utf-8")), r.url.to_string()))
        }
        Source::InlineModule(_) | Source::ExternalModule(_) => None,
    });
    // Fetch the module graphs, and modules that classic scripts import(), up front.
    let mut fetcher = modules::ModuleFetcher::new(client.clone(), options.clone(), import_map);
    let mut roots = preloads;
    let mut inline: Vec<(String, Url, bool)> = Vec::new();
    for ((_, source, _), fetched) in remaining.iter().zip(&sources) {
        match (source, fetched) {
            (Source::ExternalModule(u), _) => roots.push(u.clone()),
            (Source::InlineModule(text), _) => inline.push((text.clone(), base.clone(), true)),
            (_, Some((text, name))) if text.contains("import(") => inline.push((text.clone(), Url::parse(name).unwrap_or_else(|_| base.clone()), false)),
            _ => {}
        }
    }
    let t0 = std::time::Instant::now();
    fetcher.prefetch(roots, &inline);
    if timing {
        eprintln!("[timing] modules prefetched in {} ms", t0.elapsed().as_millis());
    }

    // The page's web fonts, for what scripts measure (Ahem in tests, the
    // site's own fonts elsewhere): reuse the early font prefetch started
    // right after stylesheets loaded so we never fetch them twice.
    let fonts = match prefetched_fonts {
        Some(pf) => pf.wait(),
        None => fetch_web_fonts(client, &sheets, &vec![base.clone(); sheets.len()], url, options, csp),
    };
    let mut host = match host_early {
        Some(mut h) => {
            h.add_web_fonts(&fonts);
            h
        }
        None => {
            let mut h = script::ScriptHost::new(dom.take().unwrap(), url, base, client.clone(), viewport);
            h.set_csp(csp.clone());
            h.add_web_fonts(&fonts);
            h.set_referrer(options.initiator.as_ref());
            if video_threads {
                h.set_frame_sink(Arc::new(|_, _| {}));
            }
            h.set_sheets(sheets);
            h.set_sheet_refresher(refresher.take());
            h
        }
    };
    if timing {
        eprintln!("[timing] script host ready after {} ms", t0.elapsed().as_millis());
    }
    host.set_module_fetcher(fetcher);
    let (mut module_scripts, mut modules_ok) = (0, 0);
    for ((node, source, _), fetched) in remaining.iter().zip(sources) {
        match source {
            Source::InlineModule(text) => {
                module_scripts += 1;
                modules_ok += host.run_module_script(Some(text), &base.to_string()) as usize;
            }
            Source::ExternalModule(u) => {
                module_scripts += 1;
                let ok = host.run_module_script(None, &u.to_string());
                modules_ok += ok as usize;
                host.dispatch(Some(*node), if ok { "load" } else { "error" }, false, false);
            }
            Source::Inline(_) | Source::External(_) => {
                if let Some((text, name)) = fetched {
                    let start = std::time::Instant::now();
                    host.run_script(&text, &name, Some(*node));
                    if std::env::var_os("SLOP_DEBUG_SCRIPTS").is_some() {
                        eprintln!("[script] {} KB in {:?}: {}", text.len() / 1024, start.elapsed(), name.chars().take(120).collect::<String>());
                    }
                    // A script from a file has loaded once it has run (HTML
                    // 4.12.1.3: "fire an event named load at the element").
                    if matches!(source, Source::External(_)) {
                        host.dispatch(Some(*node), "load", false, false);
                    }
                } else {
                    if std::env::var_os("SLOP_DEBUG_SCRIPTS").is_some() {
                        eprintln!("[script] not fetched: {source:?}");
                    }
                    // One that could not be fetched is an error at the element.
                    if matches!(source, Source::External(_)) {
                        host.dispatch(Some(*node), "error", false, false);
                    }
                }
            }
        }
        if host.take_navigation_pending() {
            break;
        }
    }
    let ran = std::time::Instant::now();
    if timing {
        eprintln!("[timing] scripts ran in {} ms, {} ms of it waiting for the network", t0.elapsed().as_millis(), host.network_wait().as_millis());
    }
    host.finish_loading();
    if timing {
        eprintln!("[timing] DOMContentLoaded and load in {} ms", ran.elapsed().as_millis());
    }
    host.enable_load_animations();
    host.settle_within(SETTLE_TIME, settle_cap);
    host.loaded();
    if timing {
        eprintln!("[timing] settled after {} ms, {} ms waiting for the network in all", ran.elapsed().as_millis(), host.network_wait().as_millis());
    }
    if std::env::var_os("SLOP_PROFILE_JS").is_some() {
        eprintln!("{}", host.profile_report());
    }
    if let Some(p) = native_profile {
        eprintln!("{}", p.report(60));
    }
    if std::env::var_os("SLOP_DEBUG_JIT_BAILS").is_some() {
        eprintln!("{}", slop_js::jit_bail_report());
    }
    (host, module_scripts > 0 && modules_ok == 0)
}

/// What a document needs besides its markup.
struct Resources {
    sheets: Vec<AuthorSheet>,
    /// What the sheets were made from, to notice when scripts change them.
    sheet_key: Vec<String>,
    sheet_counts: Vec<usize>,
    sheet_urls: Vec<Url>,
    sheet_files: SheetFiles,
    images: HashMap<slop_html::NodeId, Picture>,
    backgrounds: HashMap<String, Picture>,
    web_fonts: Vec<WebFont>,
}

/// The elements of `dom` that show a picture: `<img>`, and `<video>` with a
/// poster frame, in tree order. Shadow trees are included (the composed
/// tree, DOM section 4.2.2): web components such as a site header often
/// render their logo `<img>` inside a shadow root, and it is laid out and
/// painted like any other, so it must be fetched too.
fn image_elements(dom: &slop_html::Document) -> impl Iterator<Item = slop_html::NodeId> + '_ {
    dom.composed_descendants(slop_html::Document::ROOT).filter(|&n| {
        let Some(e) = dom.element(n) else { return false };
        match e.namespace {
            slop_html::Namespace::Html => {
                e.name == "img"
                    || (e.name == "video" && e.attr("poster").is_some())
                    || (e.name == "embed" && e.attr("src").is_some())
                    || (e.name == "object" && e.attr("data").is_some())
            }
            slop_html::Namespace::Svg => {
                e.name == "use"
                    && e.attr("href")
                        .or(e.attr("xlink:href"))
                        .map(str::trim)
                        .and_then(|h| h.split_once('#').map_or(Some(h), |(d, _)| Some(d)))
                        .is_some_and(|d| !d.is_empty())
            }
            _ => false,
        }
    })
}

/// The file an SVG `<use>` draws from, when it is another one: the part of
/// `<use href="/icons.svg#play">` before the `#`. Sites keep their icons in
/// such sprite sheets; they are fetched like images.
pub(crate) fn external_use(dom: &slop_html::Document, node: slop_html::NodeId) -> Option<&str> {
    let e = dom.element(node).filter(|e| e.namespace == slop_html::Namespace::Svg && e.name == "use")?;
    let href = e.attr("href").or(e.attr("xlink:href"))?.trim();
    Some(href.split_once('#').map_or(href, |(document, _)| document)).filter(|d| !d.is_empty())
}

/// The images of `dom` that are not in `have` yet (by node and source URL).
fn fetch_images(client: &Client, dom: &slop_html::Document, doc_url: &Url, base: &Url, options: &RequestOptions, have: &mut HashMap<slop_html::NodeId, Url>, csp: &csp::Csp) -> HashMap<slop_html::NodeId, Picture> {
    let image_nodes = images_to_fetch_with_csp(dom, doc_url, base, have, csp);
    // Each distinct URL is fetched and decoded once (also remembering whether an
    // `<object>` node requested it so 2xx HTML/XML subdocuments do not trigger fallback).
    let mut urls: Vec<(Url, bool)> = Vec::new();
    for &(node, ref u) in &image_nodes {
        let is_obj = dom.element(node).is_some_and(|e| e.is_html("object"));
        if let Some(entry) = urls.iter_mut().find(|(x, _)| x == u) {
            entry.1 |= is_obj;
        } else {
            urls.push((u.clone(), is_obj));
        }
    }
    let decoded = parallel(&urls, |(u, is_obj)| fetch_picture_for(client, u, options, *is_obj));
    let mut images = HashMap::new();
    for (node, u) in image_nodes {
        let index = urls.iter().position(|(x, _)| *x == u).unwrap();
        if let Some(image) = &decoded[index] {
            images.insert(node, image.clone());
        }
    }
    images
}

/// Fetch and decode one image (or a transparent placeholder for a 2xx subdocument in `<object>`).
/// Process-local table of image URLs currently being fetched & decoded by
/// `canvas_js::loadImage`, so `spawn_image_waves` (`fetch_picture`) joins the
/// in-flight decode instead of issuing a duplicate HTTP request and second
/// JXL/AVIF/HEIC/TIFF decode for dynamically appended `<img>` elements.
struct InflightSlot {
    state: std::sync::Mutex<Option<Option<Picture>>>,
    cv: std::sync::Condvar,
}

static INFLIGHT_PICTURES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<InflightSlot>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

pub(crate) struct InflightPictureGuard {
    key: String,
    slot: Arc<InflightSlot>,
    finished: bool,
}

impl InflightPictureGuard {
    pub(crate) fn finish(mut self, pic: Option<Picture>) {
        self.complete(pic);
        self.finished = true;
    }

    fn complete(&self, pic: Option<Picture>) {
        if let Ok(mut map) = INFLIGHT_PICTURES.lock() {
            if map.get(&self.key).is_some_and(|s| Arc::ptr_eq(s, &self.slot)) {
                map.remove(&self.key);
            }
        }
        if let Ok(mut st) = self.slot.state.lock() {
            *st = Some(pic);
        }
        self.slot.cv.notify_all();
    }
}

impl Drop for InflightPictureGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.complete(None);
        }
    }
}

pub(crate) fn begin_inflight_picture(key: &str) -> InflightPictureGuard {
    let slot = Arc::new(InflightSlot { state: std::sync::Mutex::new(None), cv: std::sync::Condvar::new() });
    if let Ok(mut map) = INFLIGHT_PICTURES.lock() {
        map.insert(key.to_owned(), Arc::clone(&slot));
    }
    InflightPictureGuard { key: key.to_owned(), slot, finished: false }
}

fn wait_inflight_picture(key: &str) -> Option<Option<Picture>> {
    let slot = INFLIGHT_PICTURES.lock().ok()?.get(key).cloned()?;
    let mut guard = slot.state.lock().ok()?;
    while guard.is_none() {
        guard = slot.cv.wait(guard).ok()?;
    }
    guard.clone()
}

fn fetch_picture(client: &Client, u: &Url, options: &RequestOptions) -> Option<Picture> {
    fetch_picture_for(client, u, options, false)
}

fn fetch_picture_for(client: &Client, u: &Url, options: &RequestOptions, allow_object_doc: bool) -> Option<Picture> {
    if matches!(options.cache, slop_net::CacheMode::Default) && !allow_object_doc
        && let Some(pic) = wait_inflight_picture(&u.to_string())
    {
        return pic;
    }
    let started = std::time::Instant::now();
    let r = client.get_with(u, &options.clone().with_destination(slop_net::Destination::Image));
    if std::env::var_os("SLOP_DEBUG_IMAGES").is_some() {
        match &r {
            Ok(r) => eprintln!("image {u}: {} {} bytes in {:?}", r.status, r.body.len(), started.elapsed()),
            Err(e) => eprintln!("image {u}: {e}"),
        }
    }
    let r = r.ok().filter(|r| r.is_success() && r.body.len() <= MAX_IMAGE_BYTES)?;
    if let Some(pic) = Picture::decode(&r.body) {
        return Some(pic);
    }
    if allow_object_doc {
        let mime = r.content_type().unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        if matches!(mime.as_str(), "text/html" | "application/xhtml+xml" | "text/plain" | "text/xml" | "application/xml") {
            return Some(Picture::from_image(slop_image::Image { width: 1, height: 1, rgba: vec![0, 0, 0, 0] }));
        }
    }
    None
}

/// Fetches a page's images off the script thread and hands them to the
/// window as they arrive, so the page shows before its pictures and
/// scripts do not wait for them. Workers start on demand (at most
/// `FETCH_THREADS`) and end when the queue is empty; images the window
/// has not taken yet wait in `ready`, behind one wake-up.
struct ImageLoader {
    shared: Arc<LoaderShared>,
}

struct LoaderShared {
    client: Arc<Client>,
    options: RequestOptions,
    proxy: EventLoopProxy<UserEvent>,
    navigation: u64,
    state: Mutex<LoaderState>,
}

#[derive(Default)]
struct LoaderState {
    /// URLs not started yet, in the order asked for.
    queue: std::collections::VecDeque<Url>,
    /// The nodes that wait for each URL being fetched or queued.
    waiting: HashMap<String, Vec<slop_html::NodeId>>,
    workers: usize,
    ready: Vec<(slop_html::NodeId, Picture)>,
    /// Background images that arrived, by URL.
    backgrounds: Vec<(String, Picture)>,
    /// Web fonts that arrived, and whether all of them have.
    fonts: Vec<WebFont>,
    fonts_done: bool,
    /// A wake-up is on its way to the window.
    sent: bool,
    /// Sources asked for and finished (with or without a picture).
    asked: usize,
    finished: usize,
}

impl ImageLoader {
    fn new(client: Arc<Client>, options: RequestOptions, proxy: EventLoopProxy<UserEvent>, navigation: u64) -> ImageLoader {
        ImageLoader { shared: Arc::new(LoaderShared { client, options, proxy, navigation, state: Mutex::default() }) }
    }

    /// Fetch these images (node, source) in the background.
    fn request(&self, images: Vec<(slop_html::NodeId, Url)>) {
        let mut state = self.shared.lock();
        for (node, url) in images {
            match state.waiting.get_mut(&url.to_string()) {
                Some(nodes) => nodes.push(node),
                None => {
                    state.waiting.insert(url.to_string(), vec![node]);
                    state.queue.push_back(url);
                    state.asked += 1;
                }
            }
        }
        let wanted = FETCH_THREADS.min(state.queue.len());
        while state.workers < wanted {
            state.workers += 1;
            let shared = self.shared.clone();
            std::thread::spawn(move || shared.work());
        }
    }

    /// Extract raw `url(...)` values from inline `style` attributes that have not
    /// been requested yet, and fetch them asynchronously as background/mask images.
    fn request_inline_backgrounds(
        &self,
        dom: &slop_html::Document,
        doc_url: &Url,
        base: &Url,
        seen: &mut std::collections::HashSet<String>,
        csp: &csp::Csp,
    ) {
        if base.host().is_some_and(adblock::is_images_disabled) {
            return;
        }
        let mut wanted: Vec<String> = Vec::new();
        for node in dom.descendants(slop_html::Document::ROOT) {
            let Some(style) = dom.element(node).and_then(|e| e.attr("style")) else { continue };
            if !style.contains("url(") && !style.contains("URL(") {
                continue;
            }
            let bytes = style.as_bytes();
            let mut i = 0;
            while i + 4 < bytes.len() {
                if bytes[i..i + 4].eq_ignore_ascii_case(b"url(") {
                    let start = i + 4;
                    let mut j = start;
                    while j < bytes.len() && bytes[j] != b')' {
                        j += 1;
                    }
                    let raw = style[start..j].trim().trim_matches(|c| c == '"' || c == '\'').trim();
                    if !raw.is_empty() && seen.len() + wanted.len() < MAX_BACKGROUNDS && seen.insert(raw.to_string()) {
                        wanted.push(raw.to_string());
                    }
                    i = j.saturating_add(1);
                } else {
                    i += 1;
                }
            }
        }
        if wanted.is_empty() {
            return;
        }
        let shared = self.shared.clone();
        let doc_url = doc_url.clone();
        let base = base.clone();
        let csp = csp.clone();
        std::thread::spawn(move || {
            let decoded = parallel(&wanted, |raw| {
                let u = csp.upgrade_url(&base.join(raw.trim()).ok()?);
                if !csp.allows_image(&doc_url, &u) {
                    return None;
                }
                if u.scheme() == "data" || matches!(u.scheme(), "http" | "https" | "file") {
                    let r = shared.client.get_with(&u, &shared.options.clone().with_destination(slop_net::Destination::Image)).ok().filter(|r| r.is_success() && r.body.len() <= MAX_IMAGE_BYTES)?;
                    Picture::decode(&r.body)
                } else {
                    None
                }
            });
            let backgrounds: HashMap<String, Picture> = wanted.into_iter().zip(decoded).filter_map(|(u, i)| Some((u, i?))).collect();
            if !backgrounds.is_empty() {
                let mut state = shared.lock();
                state.backgrounds.extend(backgrounds);
                shared.wake(&mut state);
            }
        });
    }

    /// Fetch the background images of a page the window shows, and load and
    /// draw its iframes, on threads of their own, and hand them over like
    /// pictures: the page does not wait for them (large photos behind
    /// banners; ads, each running its own scripts for seconds).
    /// The page's web fonts too: its text shows in a fallback font until
    /// they arrive (as with `font-display: swap`).
    fn later(&self, page: Page, sheet_urls: Vec<Url>, already_fonts: Vec<(String, bool, bool)>, scripts: bool, viewport: (f32, f32), live: bool, csp: csp::Csp) {
        let dom = &page.dom;
        // A page whose scripts run has live frames (frames.rs); another gets pictures of them.
        let frames = !live && dom.descendants(slop_html::Document::ROOT).any(|n| dom.element(n).is_some_and(|e| e.is_html("iframe")));
        let need_fonts = has_missing_web_fonts(&page.sheets, &sheet_urls, &already_fonts);
        let page = Arc::new((page.dom, page.sheets, page.url, page.base, csp));
        if need_fonts {
            let (shared, parts) = (self.shared.clone(), page.clone());
            std::thread::spawn(move || {
                let fonts = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fetch_missing_web_fonts(&shared.client, &parts.1, &sheet_urls, &parts.2, &shared.options, &parts.4, &already_fonts)
                }))
                .unwrap_or_default();
                let mut state = shared.lock();
                state.fonts.extend(fonts);
                state.fonts_done = true;
                shared.wake(&mut state);
            });
        } else {
            let mut state = self.shared.lock();
            state.fonts_done = true;
            self.shared.wake(&mut state);
        }
        let (shared, parts) = (self.shared.clone(), page.clone());
        std::thread::spawn(move || {
            let backgrounds = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let (dom, sheets, url, base, csp) = &*parts;
                fetch_backgrounds(&shared.client, dom, sheets, url, base, &shared.options, viewport, csp)
            }))
            .unwrap_or_default();
            if !backgrounds.is_empty() {
                let mut state = shared.lock();
                state.backgrounds.extend(backgrounds);
                shared.wake(&mut state);
            }
        });
        if frames {
            let shared = self.shared.clone();
            spawn_script_thread(move || {
                let frames = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let (dom, sheets, url, base, csp) = &*page;
                    load_frames(&shared.client, url, dom, base, sheets, scripts, viewport, csp)
                }))
                .unwrap_or_default();
                if !frames.is_empty() {
                    let mut state = shared.lock();
                    state.ready.extend(frames);
                    shared.wake(&mut state);
                }
            });
        }
    }

    /// The images and background images that arrived since last taken (on
    /// the window's thread), and how many sources have finished of how many
    /// asked for.
    fn take(shared: &LoaderShared) -> Taken {
        let mut state = shared.lock();
        state.sent = false;
        Taken {
            images: std::mem::take(&mut state.ready),
            backgrounds: std::mem::take(&mut state.backgrounds),
            fonts: std::mem::take(&mut state.fonts),
            fonts_done: state.fonts_done,
            counts: (state.finished, state.asked),
        }
    }
}

/// What `ImageLoader::take` hands the window.
struct Taken {
    images: Vec<(slop_html::NodeId, Picture)>,
    backgrounds: Vec<(String, Picture)>,
    fonts: Vec<WebFont>,
    /// All the page's web fonts have arrived (or failed).
    fonts_done: bool,
    /// Picture sources finished, and asked for.
    counts: (usize, usize),
}

impl LoaderShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, LoaderState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn work(self: Arc<Self>) {
        struct WorkerGuard(Arc<LoaderShared>);
        impl Drop for WorkerGuard {
            fn drop(&mut self) {
                let mut state = self.0.lock();
                state.workers = state.workers.saturating_sub(1);
            }
        }
        let _guard = WorkerGuard(self.clone());
        loop {
            let url = {
                let mut state = self.lock();
                match state.queue.pop_front() {
                    Some(url) => url,
                    None => return,
                }
            };
            let picture = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fetch_picture(&self.client, &url, &self.options)
            }))
            .ok()
            .flatten();
            let mut state = self.lock();
            let nodes = state.waiting.remove(&url.to_string()).unwrap_or_default();
            state.finished += 1;
            for node in nodes {
                if let Some(picture) = &picture {
                    state.ready.push((node, picture.clone()));
                }
            }
            self.wake(&mut state);
        }
    }

    /// Tell the window there are pictures to take, unless it has been told.
    fn wake(self: &Arc<Self>, state: &mut LoaderState) {
        if !state.sent {
            state.sent = self.proxy.send_event(UserEvent::Images { navigation: self.navigation, loader: self.clone() }).is_ok();
            if !state.sent {
                // The window is gone: nothing more to do.
                state.queue.clear();
            }
        }
    }
}

/// The images of `dom` whose node shows a source not asked for yet, which
/// are then marked as asked for in `have`.
fn images_to_fetch(dom: &slop_html::Document, base: &Url, have: &mut HashMap<slop_html::NodeId, Url>) -> Vec<(slop_html::NodeId, Url)> {
    images_to_fetch_with_csp(dom, base, base, have, &csp::Csp::default())
}

/// Whether `node` is connected to `Document::ROOT` (not detached or inside a
/// detached subtree after `innerHTML = ''` / `removeChild`).
pub(crate) fn is_node_connected(dom: &slop_html::Document, mut node: slop_html::NodeId) -> bool {
    let mut depth = 0usize;
    while let Some(p) = dom.parent(node) {
        if p == slop_html::Document::ROOT {
            return true;
        }
        node = p;
        depth += 1;
        if depth > 4096 {
            return false;
        }
    }
    false
}

/// Drop `page.images` (and corresponding `ScaledImages` entries) for nodes
/// that were detached from the DOM, so long-lived SPAs and infinite-scroll
/// feeds do not leak decoded RGBA bitmaps forever.
pub(crate) fn prune_detached_images(page: &mut Page, scaled: &mut view::ScaledImages) {
    if page.images.is_empty() {
        return;
    }
    page.images.retain(|&node, _| {
        let keep = node < page.dom.nodes.len() && is_node_connected(&page.dom, node);
        if !keep {
            scaled.forget_node(node);
        }
        keep
    });
}

fn is_in_hidden_subtree(dom: &slop_html::Document, node: slop_html::NodeId) -> bool {
    std::iter::successors(Some(node), |&n| dom.parent(n))
        .any(|n| dom.element(n).is_some_and(|e| e.attr("hidden").is_some()))
}

/// Fast check that a plain `<img>` already recorded in `have` still resolves to
/// the exact same URL, avoiding `is_in_hidden_subtree`, `String` allocation,
/// `base.join` URL parsing, and CSP checks on every scroll/lazy-reveal tick.
fn raw_img_matches_existing(dom: &slop_html::Document, node: slop_html::NodeId, base: &Url, existing: &Url) -> bool {
    let Some(e) = dom.element(node) else { return false };
    if !e.is_html("img") || e.attr("srcset").is_some() || e.attr("data-srcset").is_some() {
        return false;
    }
    if dom.parent(node).is_some_and(|p| dom.element(p).is_some_and(|pe| pe.is_html("picture"))) {
        return false;
    }
    let placeholder = |s: &str| s.is_empty() || s.starts_with("data:image/gif") || (s.starts_with("data:image/svg+xml") && s.len() < 300);
    let raw = e
        .attr("src")
        .map(str::trim)
        .filter(|s| !placeholder(s))
        .or_else(|| e.attr("data-src").or(e.attr("data-lazy-src")).or(e.attr("data-original")).map(str::trim))
        .or_else(|| e.attr("src").map(str::trim).filter(|s| !s.is_empty()));
    let Some(raw) = raw else { return false };
    if raw.starts_with('/')
        && !raw.starts_with("//")
        && !raw.contains("/.")
        && !raw.contains('?')
        && !raw.contains('#')
        && !raw.bytes().any(|b| b <= b' ' || b >= 0x7f || b == b'\\')
    {
        return existing.query().is_none()
            && existing.fragment().is_none()
            && existing.host() == base.host()
            && existing.port() == base.port()
            && existing.path() == raw;
    }
    false
}

fn images_to_fetch_with_csp(dom: &slop_html::Document, doc_url: &Url, base: &Url, have: &mut HashMap<slop_html::NodeId, Url>, csp: &csp::Csp) -> Vec<(slop_html::NodeId, Url)> {
    if base.host().is_some_and(adblock::is_images_disabled) {
        return Vec::new();
    }
    // Evict detached nodes and `hidden` SPA subtrees (e.g. cached previous
    // YouTube routes like `<ytd-browse hidden>`) when approaching `MAX_IMAGES`
    // so long-lived SPAs never exhaust the cap or pay parent walks on every tick.
    if have.len() >= MAX_IMAGES / 2 {
        have.retain(|&n, _| n < dom.nodes.len() && is_node_connected(dom, n) && !is_in_hidden_subtree(dom, n));
    }
    let mut image_nodes: Vec<(slop_html::NodeId, Url)> = Vec::new();
    for n in image_elements(dom) {
        if have.len() + image_nodes.len() >= MAX_IMAGES {
            break;
        }
        if let Some(existing) = have.get(&n) {
            if raw_img_matches_existing(dom, n, base, existing) {
                continue;
            }
        }
        if is_in_hidden_subtree(dom, n) {
            continue;
        }
        if let Some(src) = image_source(dom, n)
            .and_then(|s| base.join(&s).ok())
            .map(|u| csp.upgrade_url(&u))
            .filter(|u| csp.allows_image(doc_url, u))
        {
            // A sprite sheet is fetched for the first `<use>` naming it; the
            // others find it there.
            let sprite_known = || external_use(dom, n).is_some() && (have.values().any(|u| *u == src) || image_nodes.iter().any(|(_, u)| *u == src));
            if have.get(&n) != Some(&src) && !sprite_known() {
                image_nodes.push((n, src));
            }
        }
    }
    if std::env::var_os("SLOP_DEBUG_IMAGES").is_some() {
        let imgs = dom.composed_descendants(slop_html::Document::ROOT).filter(|&n| dom.element(n).is_some_and(|e| e.is_html("img"))).count();
        eprintln!("images: {imgs} <img> elements, {} to fetch", image_nodes.len());
        for (n, u) in image_nodes.iter().take(6) {
            eprintln!("  node {n}: {u}");
        }
    }
    for (node, u) in &image_nodes {
        have.insert(*node, u.clone());
    }
    image_nodes
}

/// Fetch a document's style sheets, images and web fonts.
/// A document's style sheets, and the URL each resolves against. `key` names
/// where they came from, so a second look at the same document can reuse them.
struct Sheets {
    key: Vec<String>,
    /// How many sheets each source in `key` became (it and its imports).
    counts: Vec<usize>,
    sheets: Vec<AuthorSheet>,
    urls: Vec<Url>,
    /// The files fetched for them, linked or imported, so that a file
    /// imported again (by another sheet, or one scripts add) is not
    /// fetched again.
    files: SheetFiles,
    /// Made afresh, not the known ones handed back.
    new: bool,
}

/// Fetch and parse a document's style sheets, unless `known` already has
/// the same ones. Of those it has, the ones still there are reused.
/// The sheets a script host asks for when a script has changed the page's
/// `<style>` and `<link>` elements and then reads computed styles: the
/// document's sheets collected again (what is known is kept in `known`,
/// shared with whoever else collects them), or `None` when they are the same.
fn sheet_refresher(client: Arc<Client>, base: Url, options: RequestOptions, known: Rc<RefCell<Option<Sheets>>>) -> script::SheetRefresher {
    sheet_refresher_with_csp(client, base.clone(), base, options, known, csp::Csp::default())
}

/// Sentinel key appended by `sheet_refresher_with_csp` when it updates
/// `known` mid-turn for the script host's own `getComputedStyle`/layout reads.
/// Keeps the next UI/renderer `style_sheets_with_csp` call from mistaking
/// those already-parsed sheets for "already delivered" while reusing every
/// parsed sheet in `groups` (zero re-parsing).
const UNDELIVERED_KEY: &str = "\0undelivered";

fn sheet_refresher_with_csp(client: Arc<Client>, doc_url: Url, base: Url, options: RequestOptions, known: Rc<RefCell<Option<Sheets>>>, csp: csp::Csp) -> script::SheetRefresher {
    Box::new(move |dom| {
        let mut before = known.borrow_mut().take();
        let mut was_undelivered = false;
        if let Some(b) = &mut before
            && b.key.last().is_some_and(|k| k == UNDELIVERED_KEY)
        {
            b.key.pop();
            b.counts.pop();
            was_undelivered = true;
        }
        let mut fresh = style_sheets_with_csp(&client, dom, &doc_url, &base, &options, before, &csp);
        let sheets = fresh.new.then(|| fresh.sheets.clone());
        if fresh.new || was_undelivered {
            fresh.key.push(UNDELIVERED_KEY.to_string());
            fresh.counts.push(0);
        }
        *known.borrow_mut() = Some(fresh);
        sheets
    })
}

fn style_sheets(client: &Client, dom: &slop_html::Document, base: &Url, options: &RequestOptions, known: Option<Sheets>) -> Sheets {
    style_sheets_with_csp(client, dom, base, base, options, known, &csp::Csp::default())
}

fn style_sheets_with_csp(client: &Client, dom: &slop_html::Document, doc_url: &Url, base: &Url, options: &RequestOptions, known: Option<Sheets>, csp: &csp::Csp) -> Sheets {
    // Media queries in @import are judged against a typical window.
    let env = MediaEnv { width: 1100.0, height: 756.0, device_pixel_ratio: 1.0 };

    // Style sheets in document order: <style> inline, <link rel=stylesheet> fetched.
    enum Source {
        Inline(String, Option<String>),
        External(Url, Option<String>, Option<slop_net::ReferrerPolicy>),
    }
    let mut sources = Vec::new();
    // The shadow tree each source styles, and (for `<style>`) its parent node
    // for implicit `@scope` rules, by the source's index.
    let mut scopes: Vec<(Option<slop_html::NodeId>, Option<slop_html::NodeId>)> = Vec::new();
    for n in dom.composed_descendants(slop_html::Document::ROOT) {
        let Some(e) = dom.element(n) else { continue };
        let is_style = e.name == "style";
        let is_link = !is_style && e.name == "link";
        if !is_style && !is_link {
            continue;
        }
        if !dom.disabled_sheets.is_empty() && dom.disabled_sheets.contains(&n) {
            continue;
        }
        if is_style && is_style_element(e) {
            let scope = shadow_scope(dom, n);
            let nonce = e.attr("nonce");
            let text = dom.text_content(n);
            if csp.allows_inline_style(nonce, Some(&text)) {
                let owner_parent = if e.attr("data-adopted").is_some() && scope.is_none() { None } else { dom.parent(n) };
                scopes.push((scope, owner_parent));
                sources.push(Source::Inline(text, e.attr("media").map(str::to_string)));
            }
        } else if is_link && e.is_html("link") {
            let rel = e.attr("rel").unwrap_or("").to_ascii_lowercase();
            let rels: Vec<&str> = rel.split_ascii_whitespace().collect();
            if rels.contains(&"stylesheet") && !rels.contains(&"alternate") {
                let scope = shadow_scope(dom, n);
                let nonce = e.attr("nonce");
                let href = e
                    .attr("href")
                    .and_then(|h| base.join(h.trim()).ok())
                    .map(|u| csp.upgrade_url(&u))
                    .filter(|u| csp.allows_style_url(doc_url, u, nonce));
                // The same sheet linked twice in one tree applies once.
                let seen = |u: &Url| sources.iter().zip(&scopes).any(|(s, (sc, _))| matches!(s, Source::External(x, _, _) if x == u) && *sc == scope);
                if let Some(href) = href.filter(|u| !seen(u)) {
                    let link_rp = if rels.contains(&"noreferrer") {
                        Some(slop_net::ReferrerPolicy::NoReferrer)
                    } else {
                        e.attr("referrerpolicy").and_then(slop_net::ReferrerPolicy::parse_token)
                    };
                    scopes.push((scope, None));
                    sources.push(Source::External(href, e.attr("media").map(str::to_string), link_rp));
                }
            }
        }
    }
    // The content blocker's sheet comes last: it hides what the filter
    // lists name, for the classes and ids the document has now.
    let hiding = adblock::hiding_css(dom, base);
    if !hiding.is_empty() {
        scopes.push((None, None));
        sources.push(Source::Inline(hiding, None));
    }
    if doc_url.origin() == youtube::ORIGIN {
        scopes.push((None, None));
        sources.push(Source::Inline(youtube::FEEDBACK.into(), None));
    }
    if let Some(host) = base.host() {
        let custom = usercss::css_for_host(host);
        if !custom.is_empty() {
            scopes.push((None, None));
            sources.push(Source::Inline(custom, None));
        }
    }
    // Only fetched sheets are limited: <style> elements cost nothing to get
    // (CSS-in-JS pages have hundreds).
    let mut fetched_count = 0;
    let keep: Vec<bool> = sources
        .iter()
        .map(|s| match s {
            Source::External(..) => {
                fetched_count += 1;
                fetched_count <= MAX_STYLESHEETS
            }
            Source::Inline(..) => true,
        })
        .collect();
    let mut k = keep.iter();
    sources.retain(|_| *k.next().unwrap());
    let mut k = keep.iter();
    scopes.retain(|_| *k.next().unwrap());
    scopes.resize(sources.len(), (None, None));
    // Each key starts with what the source is made from (its origin), up
    // to a \u{1}; the media and the shadow tree it applies to follow.
    // Inline CSS is fingerprinted with a 128-bit hash + length instead of
    // storing the full raw CSS text per shadow root in `Sheets.key`.
    let inline_fingerprint = |css: &str| -> (u64, u64) {
        let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
        let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
        for &b in css.as_bytes() {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
            h2 = h2.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(b).wrapping_add(1);
        }
        (h1, h2)
    };
    let key: Vec<String> = sources
        .iter()
        .zip(&scopes)
        .map(|(s, scope)| match s {
            Source::Inline(css, media) => {
                let (h1, h2) = inline_fingerprint(css);
                format!("i{}:{h1:016x}{h2:016x}\u{1}{media:?}:{scope:?}", css.len())
            }
            Source::External(u, media, _) => format!("e{u}\u{1}{media:?}:{scope:?}"),
        })
        .collect();
    let origin = |key: &str| key.rsplit_once('\u{1}').map_or(key, |(origin, _)| origin).to_string();
    // What each origin became, from the known sheets: a file linked again
    // (or from another shadow tree) is not fetched and parsed again.
    let mut groups: HashMap<String, Vec<(Arc<slop_css::Stylesheet>, Url)>> = HashMap::new();
    let mut files = SheetFiles::default();
    match known {
        Some(known) if known.key == key => return Sheets { new: false, ..known },
        Some(Sheets { key: old, counts, sheets, urls, files: known_files, .. }) => {
            files = known_files;
            if counts.iter().sum::<usize>() == sheets.len() {
                let mut made = sheets.into_iter().map(|s| s.sheet).zip(urls);
                for (k, n) in old.iter().zip(counts) {
                    let group: Vec<_> = made.by_ref().take(n).collect();
                    groups.entry(origin(k)).or_insert(group);
                }
            }
        }
        None => {}
    }

    // Each origin becomes one or more sheets (its imports come first),
    // fetched once however many sources it has. They block the first
    // paint, so they go ahead of the scripts and fonts being preloaded from
    // the same hosts.
    let mut todo: Vec<(String, &Source)> = Vec::new();
    for (k, source) in key.iter().zip(&sources) {
        let o = origin(k);
        if !groups.contains_key(&o) && !todo.iter().any(|(t, _)| *t == o) {
            todo.push((o, source));
        }
    }
    let options = &options.clone().with_priority(slop_net::Priority::High);
    let fetched = parallel(&todo, |(_, source)| {
        let mut out = Vec::new();
        match source {
            Source::Inline(css, _) => {
                let mut sheet = slop_css::parse_stylesheet(css);
                import_into(client, &files, &sheet, base, options, &env, dom.quirks_mode, 0, &mut Vec::new(), &mut out);
                absolutize(&mut sheet, base);
                out.push((Arc::new(sheet), base.clone()));
            }
            Source::External(href, _, link_rp) => {
                if let Some(rp) = link_rp {
                    let mut opts = options.clone();
                    opts.referrer_policy = *rp;
                    fetch_sheet(client, &files, href, &opts, &env, dom.quirks_mode, 0, &mut Vec::new(), &mut out);
                } else {
                    fetch_sheet(client, &files, href, options, &env, dom.quirks_mode, 0, &mut Vec::new(), &mut out);
                }
            }
        }
        out
    });
    groups.extend(todo.into_iter().map(|(o, _)| o).zip(fetched));
    let (mut sheets, mut sheet_urls, mut counts) = (Vec::new(), Vec::new(), Vec::new());
    for ((k, source), (scope, owner_parent)) in key.iter().zip(&sources).zip(scopes) {
        let media = match source {
            Source::Inline(_, media) | Source::External(_, media, _) => media,
        };
        let group = groups.get(&origin(k)).map_or(&[][..], Vec::as_slice);
        counts.push(group.len());
        for (sheet, sheet_url) in group {
            sheets.push(AuthorSheet { sheet: sheet.clone(), media: media.clone(), scope, owner_parent });
            sheet_urls.push(sheet_url.clone());
        }
    }
    Sheets { key, counts, sheets, urls: sheet_urls, files, new: true }
}

/// The style sheets, images, web fonts and (with `backgrounds`) background
/// images of a document. Those that have no `have` entry yet are the
/// images fetched.
/// With `wait_for_all` off (the window), background images and any remaining
/// web fonts are left to `ImageLoader::later` / renderer background threads;
/// web fonts already fetched during the load (`initial_web_fonts`) are kept
/// on the page immediately.
#[allow(clippy::too_many_arguments)]
fn resources(client: &Client, dom: &slop_html::Document, doc_url: &Url, base: &Url, options: &RequestOptions, have: &mut HashMap<slop_html::NodeId, Url>, known: Option<Sheets>, wait_for_all: bool, viewport: (f32, f32), csp: &csp::Csp, mut initial_web_fonts: Vec<WebFont>) -> Resources {
    let Sheets { sheets, urls: sheet_urls, key: sheet_key, counts: sheet_counts, files: sheet_files, .. } = style_sheets_with_csp(client, dom, doc_url, base, options, known, csp);
    let t0 = std::time::Instant::now();
    let timing = |what: &str| {
        if std::env::var_os("SLOP_TIMING").is_some() {
            eprintln!("[timing]   {:>6} ms  {what}", t0.elapsed().as_millis());
        }
    };
    timing("sheets ready");

    // Images, fonts and backgrounds do not wait for each other: fetch them
    // side by side.
    let (images, web_fonts, backgrounds) = std::thread::scope(|scope| {
        let images = scope.spawn(|| {
            let images = fetch_images(client, dom, doc_url, base, options, have, csp);
            timing("images");
            images
        });
        let fonts = scope.spawn(|| {
            if !wait_for_all {
                return initial_web_fonts;
            }
            let already: Vec<(String, bool, bool)> = initial_web_fonts.iter().map(|f| (f.family.clone(), f.bold, f.italic)).collect();
            let extra = fetch_missing_web_fonts(client, &sheets, &sheet_urls, doc_url, options, csp, &already);
            initial_web_fonts.extend(extra);
            timing("web fonts");
            initial_web_fonts
        });
        let backgrounds = match wait_for_all {
            true => fetch_backgrounds(client, dom, &sheets, doc_url, base, options, viewport, csp),
            false => HashMap::new(),
        };
        timing("backgrounds");
        (images.join().unwrap_or_default(), fonts.join().unwrap_or_default(), backgrounds)
    });
    Resources { sheets, images, backgrounds, web_fonts, sheet_key, sheet_counts, sheet_urls, sheet_files }
}

/// Fetch the web fonts for a pre-computed list of `(FontFace, Vec<Url>)`.
fn fetch_web_fonts_for_faces(client: &Client, faces: &[(slop_style::FontFace, Vec<Url>)], doc_url: &Url, options: &RequestOptions, csp: &csp::Csp) -> Vec<WebFont> {
    if faces.is_empty() {
        return Vec::new();
    }
    parallel(faces, |(face, sources)| {
        sources.iter().find_map(|u| {
            let u = csp.upgrade_url(u);
            if !csp.allows_font(doc_url, &u) {
                return None;
            }
            let r = client.get_with(&u, &options.clone().with_destination(slop_net::Destination::Font)).ok().filter(|r| r.is_success())?;
            Some(WebFont { family: face.family.clone(), bold: face.bold, italic: face.italic, data: r.body })
        })
    })
    .into_iter()
    .flatten()
    .collect()
}

/// Fetch the web fonts the sheets declare (those `web_font_faces` picks).
fn fetch_web_fonts(client: &Client, sheets: &[AuthorSheet], sheet_urls: &[Url], doc_url: &Url, options: &RequestOptions, csp: &csp::Csp) -> Vec<WebFont> {
    let faces = web_font_faces(sheets, sheet_urls);
    fetch_web_fonts_for_faces(client, &faces, doc_url, options, csp)
}

/// Whether `sheets` declare any `@font-face` not already present in `already`.
fn has_missing_web_fonts(sheets: &[AuthorSheet], sheet_urls: &[Url], already: &[(String, bool, bool)]) -> bool {
    web_font_faces(sheets, sheet_urls)
        .iter()
        .any(|(face, sources)| !sources.is_empty() && !already.iter().any(|(fam, b, i)| fam == &face.family && *b == face.bold && *i == face.italic))
}

/// Fetch only the `@font-face` fonts from `sheets` not already present in `already`.
fn fetch_missing_web_fonts(client: &Client, sheets: &[AuthorSheet], sheet_urls: &[Url], doc_url: &Url, options: &RequestOptions, csp: &csp::Csp, already: &[(String, bool, bool)]) -> Vec<WebFont> {
    let faces: Vec<_> = web_font_faces(sheets, sheet_urls)
        .into_iter()
        .filter(|(face, _)| !already.iter().any(|(fam, b, i)| fam == &face.family && *b == face.bold && *i == face.italic))
        .collect();
    fetch_web_fonts_for_faces(client, &faces, doc_url, options, csp)
}

/// In-flight background fetch of a page's initial `@font-face` web fonts.
/// Started as soon as the initial stylesheets are parsed so cached fonts
/// (typically <2 ms from disk cache) are ready for the very first preview
/// paint and reused by `run_scripts` and the final `Loaded` page without
/// duplicate requests or FOUT.
struct FontPrefetch {
    state: Arc<(std::sync::Mutex<Option<Vec<WebFont>>>, std::sync::Condvar)>,
}

impl FontPrefetch {
    fn start(client: &Arc<Client>, sheets: &[AuthorSheet], sheet_urls: &[Url], doc_url: &Url, options: &RequestOptions, csp: &csp::Csp) -> Self {
        let faces = web_font_faces(sheets, sheet_urls);
        if faces.is_empty() {
            return Self { state: Arc::new((std::sync::Mutex::new(Some(Vec::new())), std::sync::Condvar::new())) };
        }
        let state = Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
        let bg = Arc::clone(&state);
        let client = Arc::clone(client);
        let doc_url = doc_url.clone();
        let options = options.clone();
        let csp = csp.clone();
        std::thread::spawn(move || {
            let fonts = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fetch_web_fonts_for_faces(&client, &faces, &doc_url, &options, &csp)
            }))
            .unwrap_or_default();
            let (lock, cvar) = &*bg;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(fonts);
            cvar.notify_all();
        });
        Self { state }
    }

    /// Wait up to `timeout` for the prefetched fonts; returns `Some` when
    /// ready (e.g. HTTP cache hits), or `None` if still downloading over
    /// the network so first paint is never stalled on slow font servers.
    fn wait_timeout(&self, timeout: Duration) -> Option<Vec<WebFont>> {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let deadline = Instant::now() + timeout;
            while guard.is_none() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, res) = cvar.wait_timeout(guard, remaining).unwrap_or_else(|e| e.into_inner());
                guard = g;
                if res.timed_out() {
                    break;
                }
            }
        }
        guard.clone()
    }

    /// Wait until all initial web fonts have finished fetching.
    fn wait(&self) -> Vec<WebFont> {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.clone().unwrap_or_default()
    }
}

/// The web fonts to fetch, each with its sources in a format we can read,
/// in order. Subsets without Latin letters (`unicode-range`) are left to the
/// system fonts, and of several weights the ones nearest regular and bold win.
fn web_font_faces(sheets: &[AuthorSheet], sheet_urls: &[Url]) -> Vec<(slop_style::FontFace, Vec<Url>)> {
    // Media queries in @font-face are judged against a typical window.
    let env = MediaEnv { width: 1100.0, height: 756.0, device_pixel_ratio: 1.0 };
    let mut faces: Vec<slop_style::FontFace> = Vec::new();
    for face in slop_style::font_faces(sheets, &env).into_iter().filter(|f| f.covers_latin) {
        let target = if face.bold { 700 } else { 400 };
        match faces.iter_mut().find(|f| f.family == face.family && f.bold == face.bold && f.italic == face.italic) {
            Some(existing) => {
                if face.weight.abs_diff(target) < existing.weight.abs_diff(target) {
                    *existing = face;
                }
            }
            None => faces.push(face),
        }
    }
    // Families the style rules name come first, so that faces declared and
    // never used (whole icon sets in every weight) do not use up the limit.
    let used = slop_style::used_font_families(sheets);
    faces.sort_by_key(|f| !used.contains(&f.family));
    faces.truncate(MAX_WEB_FONTS);
    // Without a format() hint, the file name tells EOT and SVG fonts apart.
    let readable = |s: &slop_style::FontSource| match s.format.as_deref() {
        Some(f) => matches!(f, "woff2" | "woff" | "truetype" | "opentype" | "ttf" | "otf"),
        None => {
            let path = s.url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
            !path.ends_with(".eot") && !path.ends_with(".svg")
        }
    };
    faces
        .into_iter()
        .map(|face| {
            let sources = face.sources.iter().filter(|s| readable(s)).filter_map(|s| sheet_urls.get(face.sheet)?.join(s.url.trim()).ok()).collect();
            (face, sources)
        })
        .collect()
}

/// Start fetching, in the background, the style sheets a page links to,
/// then the scripts it will run and the roots of its module graphs (as the
/// module loader asks for them, with redirects handed back). A browser's
/// preload scanner: without it each stage of the load waits for the
/// slowest file of the stage before. The sheets go first and more urgently
/// (as `style_sheets` asks for them): the first paint waits for them.
fn preload_subresources(client: &Arc<Client>, dom: &slop_html::Document, base: &Url, options: &RequestOptions) {
    let urgent = options.clone().with_priority(slop_net::Priority::High);
    let sheets = dom.descendants(slop_html::Document::ROOT).filter_map(|n| {
        let e = dom.element(n).filter(|e| e.is_html("link"))?;
        let rel = e.attr("rel")?.to_ascii_lowercase();
        let rels: Vec<&str> = rel.split_ascii_whitespace().collect();
        if !(rels.contains(&"stylesheet") && !rels.contains(&"alternate")) {
            return None;
        }
        let u = base.join(e.attr("href")?.trim()).ok()?;
        let rp = if rels.contains(&"noreferrer") {
            Some(slop_net::ReferrerPolicy::NoReferrer)
        } else {
            e.attr("referrerpolicy").and_then(slop_net::ReferrerPolicy::parse_token)
        };
        Some((u, rp))
    });
    for (u, rp) in sheets.take(MAX_STYLESHEETS) {
        if let Some(rp) = rp {
            let mut opts = urgent.clone();
            opts.referrer_policy = rp;
            client.preload(&u, &opts);
        } else {
            client.preload(&u, &urgent);
        }
    }
    let PageScripts { scripts, preloads, .. } = collect_scripts(dom, base, true);
    let module = options.clone().with_redirect(slop_net::RedirectMode::Manual);
    for (_, source, _) in &scripts {
        match source {
            Source::External(u) => client.preload(u, options),
            Source::ExternalModule(u) => client.preload(u, &module),
            Source::Inline(_) | Source::InlineModule(_) => {}
        }
    }
    for u in &preloads {
        client.preload(u, &module);
    }
}

/// A loaded page, and the script host that keeps it alive if it has scripts.
struct Loaded {
    page: Page,
    host: Option<script::ScriptHost>,
    /// The image source each `<img>` was loaded from, to notice new ones.
    image_sources: HashMap<slop_html::NodeId, Url>,
    options: RequestOptions,
    /// What the page's style sheets were made from (see `Sheets`).
    sheet_key: Vec<String>,
    sheet_counts: Vec<usize>,
    sheet_urls: Vec<Url>,
    sheet_files: SheetFiles,
    /// With `LoadOptions::window`: the images still to fetch.
    pending_images: Vec<(slop_html::NodeId, Url)>,
    /// A file to save instead of a page to show: its name and contents.
    download: Option<(String, Vec<u8>)>,
    /// How long each step of the load took, for the timing chart (F9).
    phases: Vec<(&'static str, Duration)>,
    /// The document's Content-Security-Policy (headers + `<meta>`).
    csp: csp::Csp,
    /// The page's scripts emptied it, so it is shown as the server sent it,
    /// without them (`host` is `None`).
    scripts_emptied: bool,
}

/// How a page is to be loaded.
#[derive(Clone)]
struct LoadOptions {
    /// Send this content type and body with `POST` instead of a `GET`.
    post: Option<(String, Vec<u8>)>,
    /// Bypass the HTTP cache (F5).
    reload: bool,
    /// Run the page's scripts.
    scripts: bool,
    /// The window's content area in CSS pixels, for scripts that ask.
    viewport: (f32, f32),
    /// What to do with the page's timers after it has loaded, before the
    /// document is snapshotted.
    wait: Wait,
    /// Load and draw the page's iframes (not for the documents inside them).
    frames: bool,
    /// Loading for the window, which updates the page as it changes: leave
    /// `<img>` pictures out and list them in `Loaded::pending_images` (to
    /// fetch in the background), leave background images and iframes to
    /// the window (even with `frames`: see `ImageLoader::later`), and show
    /// the page after at most
    /// `WINDOW_SETTLE` of timers instead of waiting for them to settle.
    window: bool,
    /// Told as each stage of the load is reached.
    progress: Option<ProgressFn>,
    /// Given the page as the server sent it, styled but without pictures,
    /// fonts or scripts, as soon as its style sheets are in: something to
    /// show while the scripts run, which takes seconds on most sites.
    preview: Option<PreviewFn>,
    /// Present videos on their own threads from the moment scripts start
    /// (frames are thrown away until the page is served and its real sink
    /// set): a video that starts while the page loads keeps to its clock.
    video_threads: bool,
    /// The page that started this navigation (a link, a form, a script), or
    /// for an iframe the page it is in: `SameSite` cookies are judged
    /// against its site. `None`: the user did (the address bar, history).
    initiator: Option<Url>,
    /// The document of an iframe, not a top-level page.
    frame: bool,
    /// With `reload`: fetch everything again (Ctrl+F5), not only the page.
    hard: bool,
}

/// Most iframes a page loads and draws.
const MAX_FRAMES: usize = 4;
/// How long an iframe's scripts may run while it loads.
const FRAME_SCRIPT_TIME: Duration = Duration::from_secs(2);

/// The documents of a page's iframes, each loaded and drawn at the size its
/// iframe has, as the pictures of the iframe nodes (not interactive yet).
#[allow(clippy::too_many_arguments)]
fn load_frames(client: &Arc<Client>, top: &Url, dom: &slop_html::Document, base: &Url, sheets: &[AuthorSheet], scripts: bool, viewport: (f32, f32), csp: &csp::Csp) -> HashMap<slop_html::NodeId, Picture> {
    let iframes: Vec<slop_html::NodeId> = dom.descendants(slop_html::Document::ROOT).filter(|&n| dom.element(n).is_some_and(|e| e.is_html("iframe"))).collect();
    if iframes.is_empty() {
        return HashMap::new();
    }
    let env = MediaEnv { width: viewport.0, height: viewport.1, device_pixel_ratio: 1.0 };
    let styles = slop_style::Styler::new(dom, sheets, &env).style(dom, &HashMap::new(), None);
    let mut jobs: Vec<(slop_html::NodeId, Url, usize, usize)> = Vec::new();
    for n in iframes {
        let (Some(e), Some(Some(style))) = (dom.element(n), styles.get(n)) else { continue };
        if style.display == slop_style::Display::None || !style.visible {
            continue;
        }
        let attr = |name: &str| e.attr(name).and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok());
        let w = style.width.resolve(viewport.0).or(attr("width")).unwrap_or(300.0);
        let h = style.height.resolve(viewport.1).or(attr("height")).unwrap_or(150.0);
        // Tracking pixels and collapsed ad slots are not worth a load.
        if !(40.0..=4000.0).contains(&w) || !(40.0..=4000.0).contains(&h) {
            continue;
        }
        let url = if let Some(srcdoc) = e.attr("srcdoc") {
            frames::srcdoc_url(srcdoc)
        } else {
            e.attr("src")
                .and_then(|s| base.join(s.trim()).ok())
                .map(|u| csp.upgrade_url(&u))
                .filter(|u| matches!(u.scheme(), "http" | "https") && csp.allows_frame(top, u))
        };
        let Some(url) = url else { continue };
        jobs.push((n, url, w.round() as usize, h.round() as usize));
        if jobs.len() >= MAX_FRAMES {
            break;
        }
    }
    let draw = |url: &Url, w: usize, h: usize| -> Option<Picture> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            script::set_thread_load_limit(FRAME_SCRIPT_TIME);
            let how = LoadOptions { reload: false, scripts, viewport: (w as f32, h as f32), post: None, wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: Some(top.clone()), frame: true, hard: false };
            let page = load(client, url, how).ok()?.page;
            let mut fonts = FontLibrary::new();
            register_fonts(&mut fonts, &page);
            let mut scroll = HashMap::new();
            let mut scroll_y = 0.0f32;
            let mut layout = page.render_scrolled(&mut fonts, w as f32, h as f32, 1.0, None, &scroll);
            if page.apply_initial_scroll(&layout, Some(url), w as f32, h as f32, &mut scroll, &mut scroll_y) {
                scroll.entry(slop_html::Document::ROOT).or_default().y = scroll_y;
                layout = page.render_scrolled(&mut fonts, w as f32, h as f32, 1.0, None, &scroll);
            }
            // paint_page draws below the toolbar's place: paint taller, keep the page part.
            let top = view::TOOLBAR_HEIGHT.round() as usize;
            let mut canvas = Canvas::new(w, h + top);
            let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
            view::paint_page(&mut canvas, &mut fonts, &layout, &pictures, &mut view::ScaledImages::default(), scroll_y, 1.0);
            let rgba = canvas.pixels[top * w..].iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255]).collect();
            Some(Picture::from_image(slop_image::Image { width: w as u32, height: h as u32, rgba }))
        }))
        .ok()
        .flatten()
    };
    // Each on a thread of its own with the deep stack page scripts need.
    let drawn: Vec<Option<Picture>> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|(_, url, w, h)| std::thread::Builder::new().stack_size(frames::FRAME_STACK).spawn_scoped(scope, || draw(url, *w, *h)))
            .collect();
        handles.into_iter().map(|h| h.ok().and_then(|h| h.join().ok()).flatten()).collect()
    });
    jobs.iter().zip(drawn).filter_map(|((n, ..), p)| p.map(|p| (*n, p))).collect()
}

/// Whether `url` is a large MP4 file on a server that answers range
/// requests, which a media element plays as it downloads: the answer to a
/// request for its first bytes, and whether it is a video (not sound
/// only). Asked only of addresses that look like MP4 files, so other
/// navigations are not slowed by a request more.
fn streamable_media(client: &Client, url: &Url, options: &RequestOptions) -> Option<(slop_net::Response, bool)> {
    let path = url.path().to_ascii_lowercase();
    let extension = path.rsplit('/').next()?.rsplit_once('.')?.1.to_string();
    if !matches!(extension.as_str(), "mp4" | "m4v" | "m4a" | "mov") {
        return None;
    }
    let request = slop_net::Request::get(url).with_header("Range", "bytes=0-15").with_options(options.clone());
    let response = client.request(&request).ok()?;
    let total = response.headers.get("content-range").and_then(|v| v.rsplit('/').next()).and_then(|t| t.trim().parse::<u64>().ok())?;
    let mime = response.content_type().unwrap_or("").to_ascii_lowercase();
    let attachment = response.headers.get("content-disposition").is_some_and(|d| d.trim().to_ascii_lowercase().starts_with("attachment"));
    let playable = response.status == 206 && total > (4 << 20) && response.body.get(4..8) == Some(b"ftyp") && !attachment && (mime.starts_with("video/") || mime.starts_with("audio/"));
    playable.then(|| (response, !mime.starts_with("audio/") && extension != "m4a"))
}

/// The page shown for a sound or video file opened on its own: the file's
/// name as the title and a player with controls that starts by itself,
/// centred on black for a video.
fn media_document(url: &Url, video: bool) -> String {
    let name = String::from_utf8_lossy(&slop_url::percent_decode(url.path().rsplit('/').next().unwrap_or(""))).into_owned();
    let (src, title) = (escape(&url.to_string()).replace('"', "&quot;"), escape(&name));
    if video {
        format!("<!doctype html><title>{title}</title><body style=\"margin:0;height:100vh;background:#0e0e0e;display:flex;align-items:center;justify-content:center\"><video controls autoplay src=\"{src}\" style=\"max-width:100%;max-height:100vh\"></video>")
    } else {
        format!("<!doctype html><title>{title}</title><body style=\"margin:0;height:100vh;display:flex;align-items:center;justify-content:center\"><audio controls autoplay src=\"{src}\"></audio>")
    }
}

/// How long a load keeps running the page's timers after the `load` event.
#[derive(Clone)]
enum Wait {
    /// Not at all: the window keeps running them.
    None,
    /// Off-screen renders (`--screenshot`, `--dom`, `--dump`): keep running
    /// the page's timers as the window would, until the page is quiet or
    /// this much time has passed.
    Quiet(Duration),
    /// Until the check says the page is done, nothing can run any more, or
    /// this much time has passed (`--wpt`). The page is shown as its
    /// scripts left it, however empty.
    Until(Duration, Arc<dyn Fn(&mut script::ScriptHost) -> bool + Send + Sync>),
}

/// How long off-screen renders let a page keep building itself after it
/// has loaded, at most: `SLOP_WAIT_MS`, or 30 s. Apps such as YouTube
/// build themselves for many seconds in this interpreter.
fn offscreen_wait() -> Wait {
    Wait::Quiet(std::env::var("SLOP_WAIT_MS").ok().and_then(|v| v.parse().ok()).map_or(Duration::from_secs(30), Duration::from_millis))
}

/// Fetch a page with its style sheets, images and web fonts, and run its scripts.
fn load(client: &Arc<Client>, url: &Url, how: LoadOptions) -> Result<Loaded, String> {
    let t0 = std::time::Instant::now();
    let stage = |name: &'static str, done: f32| {
        if let Some(report) = &how.progress {
            report(name, done);
        }
    };
    let timing = |what: &str| {
        if std::env::var_os("SLOP_TIMING").is_some() {
            eprintln!("[timing] {:>6} ms  {what}", t0.elapsed().as_millis());
        }
    };
    // The steps of the load and how long each took, for the timing chart.
    let phases = std::cell::RefCell::new((t0, Vec::<(&'static str, Duration)>::new()));
    let phase = |name: &'static str| {
        let mut p = phases.borrow_mut();
        let now = std::time::Instant::now();
        let took = now - p.0;
        p.0 = now;
        p.1.push((name, took));
    };
    // A reload (F5) asks the server about the page itself, with its
    // validators; its style sheets, scripts and pictures come from the
    // cache while fresh. A hard reload (Ctrl+F5) fetches everything again.
    let mut options = RequestOptions::default().navigation_from(how.initiator.as_ref());
    // The document a navigation comes from is its referrer (the page a link
    // was on, or the one an iframe is in): embeds check who shows them.
    options.referrer = how.initiator.clone();
    options.cache = match (how.reload, how.hard) {
        (true, true) => CacheMode::Reload,
        (true, false) => CacheMode::Revalidate,
        _ => CacheMode::Default,
    };
    // An iframe's document is a subresource of the page it is in.
    options.navigation = !how.frame;
    if how.frame {
        options.destination = slop_net::Destination::Frame;
    }
    // A large MP4 opened on its own is not fetched here: its player page
    // plays it as it downloads (`stream.rs`).
    let streamed = if how.post.is_none() && how.scripts && !how.frame { streamable_media(client, url, &options) } else { None };
    let (mut response, streamed_page) = match (streamed, &how.post) {
        (Some((response, video)), _) => {
            let page = media_document(&response.url, video);
            (response, Some(page))
        }
        (None, Some((kind, body))) => (client.request(&slop_net::Request::post(url, kind, body.clone()).with_options(options.clone())).map_err(|e| e.to_string())?, None),
        (None, None) => (client.get_with(url, &options).map_err(|e| e.to_string())?, None),
    };
    if streamed_page.is_none() {
        adblock::filter_response(&response.url, &mut response.body);
    }
    phase("Dokument (nätverk)");
    let content_type = response.content_type().unwrap_or("text/html").to_ascii_lowercase();
    let mime = content_type.split(';').next().unwrap_or("").trim().to_string();
    // The network never sees the fragment, but the document's URL keeps
    // it: `location.hash` of a page opened at `a.html#x` is `#x`.
    let url = response.url.with_fragment_of(url);
    // Enforce X-Frame-Options and CSP `frame-ancestors` for nested iframes.
    if how.frame {
        if let Some(ancestor) = &how.initiator {
            if !csp::Csp::allows_framing(&response.headers, &url, ancestor) {
                return Err("Inbäddning blockerad av webbplatsens säkerhetspolicy (X-Frame-Options / CSP)".into());
            }
        }
    }
    let plain = |page: Page| Loaded { page, host: None, image_sources: HashMap::new(), options: RequestOptions::default(), sheet_key: Vec::new(), sheet_counts: Vec::new(), sheet_urls: Vec::new(), sheet_files: SheetFiles::default(), pending_images: Vec::new(), download: None, phases: phases.borrow().1.clone(), csp: csp::Csp::default(), scripts_emptied: false };

    // Files the browser does not show (and those the server says to save)
    // are downloads: the window saves them, other uses see a note.
    let disposition = response.headers.get("content-disposition");
    let undecodable_image = mime.starts_with("image/") && mime != "image/svg+xml" && Picture::decode(&response.body).is_none();
    // A sound or video file we can play, on its own: a bare page with a
    // player for it (HTML 7.5.5 "media documents"), which takes the file
    // from the cache. With scripts off nothing plays, so it is a download.
    let attachment = disposition.is_some_and(|d| d.trim().to_ascii_lowercase().starts_with("attachment"));
    let media_document = streamed_page.or_else(|| {
        (response.is_success() && !attachment && !how.frame && how.scripts && (mime.starts_with("video/") || mime.starts_with("audio/") || mime == "application/ogg"))
            .then(|| media::demux(&response.body).ok())
            .flatten()
            .map(|m| media_document(&url, m.video.is_some()))
    });
    if media_document.is_none() && response.is_success() && (downloads::should_download(&mime, disposition) || undecodable_image) {
        let name = downloads::file_name(disposition, &url, &mime);
        let note = format!("{mime}, {}", downloads::format_size(response.body.len() as u64));
        let mut loaded = plain(message_page(url, &name, &note, "#5f6368"));
        loaded.download = Some((name, response.body));
        return Ok(loaded);
    }
    // XML: XHTML and SVG documents are pages; other XML (a feed, data) is
    // shown as its source, as text is.
    let xml = media_document.is_none() && (matches!(mime.as_str(), "application/xhtml+xml" | "image/svg+xml" | "application/xml" | "text/xml") || mime.ends_with("+xml"));
    let xml_page = xml && {
        let text = encoding::decode(&response.body, Some(&content_type));
        match slop_html::parse_xml(&text) {
            Ok(doc) => doc.document_element().and_then(|e| doc.element(e)).is_some_and(|e| matches!(e.namespace, slop_html::Namespace::Html | slop_html::Namespace::Svg)),
            // A broken XHTML or SVG document is an error page; broken data is shown as text.
            Err(_) => matches!(mime.as_str(), "application/xhtml+xml" | "image/svg+xml"),
        }
    };
    if xml && !xml_page {
        let text = encoding::decode(&response.body, Some(&content_type));
        return Ok(plain(Page::from_html(url, &format!("<pre>{}</pre>", escape(&text)))));
    }
    if !(mime == "text/html" || xml_page || mime.is_empty() || media_document.is_some()) {
        if mime.starts_with("text/") || mime.ends_with("json") || mime.ends_with("javascript") {
            let text = encoding::decode(&response.body, Some(&content_type));
            return Ok(plain(Page::from_html(url, &format!("<pre>{}</pre>", escape(&text)))));
        }
        if let Some(image) = Picture::decode(&response.body) {
            // An image on its own: show it in a bare page.
            let mut page = Page::from_html(url, "<!doctype html><body style='margin:0'><img>");
            if let Some(img) = page.dom.find_element("img") {
                page.images.insert(img, image);
            }
            return Ok(plain(page));
        }
        let note = format!("{mime}, {} byte – kan inte visas än", response.body.len());
        return Ok(plain(message_page(url, "Kan inte visa filen", &note, "#5f6368")));
    }

    timing("document fetched");
    stage("Hämtar stilmallar", 0.2);
    let (html, doc_encoding) = match media_document {
        Some(html) => (html, slop_net::encoding::Encoding::Utf8),
        None => encoding::decode_document(&response.body, Some(&content_type)),
    };
    // With scripting on, <noscript> content is text, as scripts expect.
    // A document served as XHTML is XML: parsed by the XML parser, whose
    // rules (case, namespaces, CDATA) differ; one that is not well-formed is
    // an error page, as browsers show.
    let parse = |scripting: bool| -> slop_html::Document {
        let mut doc = if xml {
            match slop_html::parse_xml(&html) {
                Ok(mut doc) => {
                    doc.content_type = Some(mime.clone());
                    doc
                }
                Err(error) => slop_html::parse(&xml_error_page(&url, &html, &error)),
            }
        } else {
            slop_html::parse_with(&html, &slop_html::ParseOptions { scripting, ..Default::default() })
        };
        doc.encoding = encoding::for_dom(doc_encoding);
        doc
    };
    let dom = parse(how.scripts);
    let mut csp = csp::Csp::from_headers(&response.headers);
    csp.add_meta_policies(&dom);
    let base = dom
        .find_element("base")
        .and_then(|b| dom.element(b)?.attr("href").map(str::to_string))
        .and_then(|href| url.join(&href).ok())
        .unwrap_or_else(|| url.clone());
    phase("HTML-tolkning");
    let mut options = options.with_referrer(&url);
    options.referrer_policy = csp.referrer_policy();
    options.cache = if how.reload && how.hard { CacheMode::Reload } else { CacheMode::Default };
    if how.frame {
        // An iframe's subresources are judged by the site of the page it is in.
        options.initiator = how.initiator.clone();
    }
    let mut image_sources = HashMap::new();

    let has_scripts = how.scripts && dom.descendants(slop_html::Document::ROOT).any(|n| dom.element(n).is_some_and(|e| (e.is_html("script") && (is_classic_script(e) || is_module_script(e))) || (e.namespace == slop_html::Namespace::Svg && e.name == "script" && is_classic_script(e))));
    // Media elements play on the script thread (media.rs), so a page with
    // a <video> gets one even without scripts of its own.
    let has_media = how.scripts && dom.descendants(slop_html::Document::ROOT).any(|n| dom.element(n).is_some_and(|e| e.is_html("video") || e.is_html("audio")));
    // Iframes too: their frames are tended by the page's script host.
    let has_frames = how.scripts && how.window && dom.descendants(slop_html::Document::ROOT).any(|n| dom.element(n).is_some_and(|e| e.is_html("iframe")));
    let has_scripts = has_scripts || has_media || has_frames;
    let settle_cap = if how.window { WINDOW_SETTLE } else { Duration::MAX };
    // Scripts may ask for computed styles: the sheets come first.
    let mut scripts_emptied = false;
    let (dom, mut host, known, initial_web_fonts) = if has_scripts {
        preload_subresources(client, &dom, &base, &options);
        let known = style_sheets_with_csp(client, &dom, &url, &base, &options, None, &csp);
        timing("style sheets");
        phase("Stilmallar");
        let font_prefetch = FontPrefetch::start(client, &known.sheets, &known.urls, &url, &options, &csp);
        // The scripts' host collects the sheets again itself when a script
        // changes them and asks for a computed style: it shares what is known.
        let first_sheets = known.sheets.clone();
        let known = Rc::new(RefCell::new(Some(known)));
        let refresher = || sheet_refresher_with_csp(client.clone(), url.clone(), base.clone(), options.clone(), known.clone(), csp.clone());
        stage("Kör skript", 0.35);
        // A page whose scripts fail half-way can be left emptier than the
        // server sent it (a framework that throws away markup it cannot
        // hydrate): then the server's version is the better one to show.
        let before = visible_text(&dom);
        let original = before > 400;
        // A page with something to read is worth showing as it came (after any
        // leading inline `<head>` scripts that flip `no-js` -> `js` / theme
        // classes before first paint). An empty shell that scripts build is not.
        let mut preview_cb = |preview_dom: &slop_html::Document| {
            if let (true, Some(preview)) = (original, &how.preview) {
                timing("preview sent");
                let pictures = images_to_fetch_with_csp(preview_dom, &url, &base, &mut image_sources, &csp);
                let preview_fonts = font_prefetch.wait_timeout(Duration::from_millis(50)).unwrap_or_default();
                preview(Page { url: url.clone(), base: base.clone(), title: preview_dom.title(), dom: preview_dom.clone(), sheets: first_sheets.clone(), images: HashMap::new(), backgrounds: HashMap::new(), web_fonts: preview_fonts, timeline: Default::default(), dom_version: 0, custom_highlights: Vec::new(), svg_rules: std::cell::OnceCell::new(), uses_cq_sheets: std::cell::Cell::new(None) }, pictures, &options);
            }
        };
        let on_preview: Option<&mut dyn FnMut(&slop_html::Document)> = if original && how.preview.is_some() { Some(&mut preview_cb) } else { None };
        let (mut host, modules_failed) = run_scripts(client, dom, &url, &base, &options, how.viewport, first_sheets.clone(), true, settle_cap, how.video_threads, Some(refresher()), &csp, on_preview, Some(&font_prefetch));
        timing("scripts run");
        phase("Skript");
        stage("Kör skript", 0.65);
        if modules_failed {
            // A page built by module scripts that all failed is better shown
            // through its <noscript> fallback: parse it again with scripting
            // off, and run only its classic scripts.
            let dom = parse(false);
            host = run_scripts(client, dom, &url, &base, &options, how.viewport, first_sheets.clone(), false, settle_cap, how.video_threads, Some(refresher()), &csp, None, Some(&font_prefetch)).0;
        }
        match &how.wait {
            Wait::None => {}
            Wait::Quiet(cap) => {
                host.run_until_quiet(*cap, QUIET_TIME);
                // SLOP_LOAD_EVAL: a script run once the page is quiet (a click,
                // say), to render or dump what it leads to.
                if let Ok(code) = std::env::var("SLOP_LOAD_EVAL") {
                    host.eval_console(&code);
                    host.run_until_quiet(*cap, QUIET_TIME);
                }
            }
            Wait::Until(cap, done) => {
                host.run_until(*cap, IDLE_TIME, &mut |h| done(h));
            }
        }
        if !matches!(how.wait, Wait::None) {
            phase("Väntan på sidan");
        }
        timing("waited for the page to settle (off-screen renders only)");
        stage("Hämtar typsnitt och bilder", 0.75);
        let after = host.dom().clone();
        host.take_dirty();
        // From here the sheets are collected by the caller again (the
        // window gives the host a new way to ask when the page is live).
        host.set_sheet_refresher(None);
        let known = known.borrow_mut().take();
        let prefetched_fonts = font_prefetch.wait();
        match original && !matches!(how.wait, Wait::Until(..)) {
            true if visible_text(&after) * 5 < before => {
                if std::env::var_os("SLOP_DEBUG_JS").is_some() {
                    eprintln!("[js] scripts emptied the page; showing it as the server sent it");
                }
                // Without its scripts, the page's <noscript> content applies.
                let dom = parse(false);
                let known = style_sheets_with_csp(client, &dom, &url, &base, &options, known, &csp);
                // A new tree: what the preview asked for was for other nodes.
                image_sources.clear();
                scripts_emptied = true;
                (dom, None, Some(known), prefetched_fonts)
            }
            _ => (after, Some(host), known, prefetched_fonts),
        }
    } else {
        (dom, None, None, Vec::new())
    };

    // The sheets (and those scripts added) first, on a bar of their own.
    let known = style_sheets_with_csp(client, &dom, &url, &base, &options, known, &csp);
    phase(if has_scripts { "Stilmallar från skript" } else { "Stilmallar" });
    let initial_web_fonts = if !has_scripts && how.window {
        // Static page: grab cached web fonts before first paint (50 ms cap so
        // slow uncached fonts still fall back to background `FontsReady`).
        FontPrefetch::start(client, &known.sheets, &known.urls, &url, &options, &csp)
            .wait_timeout(Duration::from_millis(50))
            .unwrap_or_default()
    } else {
        initial_web_fonts
    };
    let pending_images = if how.window { images_to_fetch_with_csp(&dom, &url, &base, &mut image_sources, &csp) } else { Vec::new() };
    let Resources { sheets, mut images, backgrounds, web_fonts, sheet_key, sheet_counts, sheet_urls, sheet_files } = resources(client, &dom, &url, &base, &options, &mut image_sources, Some(known), !how.window, how.viewport, &csp, initial_web_fonts);
    timing("images, fonts, backgrounds");
    if !how.window {
        phase("Bilder, typsnitt, bakgrunder");
    }
    // The window draws iframes after the page is shown (`ImageLoader::later`):
    // loading them with their scripts takes seconds, mostly for ads.
    if how.frames && !how.window {
        images.extend(load_frames(client, &url, &dom, &base, &sheets, how.scripts, how.viewport, &csp));
        timing("iframes");
        phase("Iframes");
    }
    if let Some(host) = &host {
        images.extend(canvas_pictures(host));
        images.extend(video_pictures(host));
        // For getComputedStyle: the sheets of the page as its scripts left it.
        host.set_sheets(sheets.clone());
    }
    let dom_version = host.as_ref().map_or(0, script::ScriptHost::dom_version);
    let custom_highlights = host.as_mut().map_or_else(Vec::new, script::ScriptHost::custom_highlights);
    let page = Page { url, base, title: dom.title(), dom, sheets, images, backgrounds, web_fonts, timeline: Default::default(), dom_version, custom_highlights, svg_rules: std::cell::OnceCell::new(), uses_cq_sheets: std::cell::Cell::new(None) };
    let phases = phases.into_inner().1;
    Ok(Loaded { page, host, image_sources, options, sheet_key, sheet_counts, sheet_urls, sheet_files, pending_images, download: None, phases, csp, scripts_emptied })
}

/// The bitmaps (or zero-copy GPU external textures) of the canvases scripts
/// drew on since last asked, as the images of their `<canvas>` nodes.
fn canvas_pictures(host: &script::ScriptHost) -> HashMap<slop_html::NodeId, Picture> {
    host.take_canvas_pictures().into_iter().collect()
}

/// The frames videos show now, where they changed since last asked, as
/// the pictures of their `<video>` nodes (replacing the poster).
fn video_pictures(host: &script::ScriptHost) -> Vec<(slop_html::NodeId, Picture)> {
    host.take_video_frames().into_iter().map(|(node, image)| (node, Picture::from_image(image))).collect()
}

/// How many non-space characters of text a document shows, roughly: its
/// body without scripts, styles and templates.
fn visible_text(dom: &slop_html::Document) -> usize {
    let Some(body) = dom.find_element("body") else { return 0 };
    let mut count = 0;
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        if let Some(e) = dom.element(n) {
            if matches!(e.name.as_str(), "script" | "style" | "template" | "noscript") {
                continue;
            }
        } else if let slop_html::NodeData::Text(text) = &dom.nodes[n].data {
            count += text.chars().filter(|c| !c.is_whitespace()).count();
        }
        stack.extend(dom.children(n).iter().copied());
    }
    count
}

/// What the window tells a page's script thread.
enum PageEvent {
    /// The user clicked this node (the innermost element under the pointer).
    Click(slop_html::NodeId, script::UiInit),
    /// Another user input event (mouse, pointer, wheel, keyboard) for the
    /// page's scripts: its type and target (none: the focused element).
    Ui(Option<slop_html::NodeId>, &'static str, script::UiInit),
    /// The user typed into a text field: its new value.
    /// Numbered, so the window can tell which snapshots are from before it.
    Input(slop_html::NodeId, String, u64),
    /// Enter in a text field: submit its form.
    Submit(slop_html::NodeId),
    Resized(f32, f32),
    /// The window laid the page out: DOM version, node count, element boxes,
    /// hit-test snapshot, and measured query-container sizes.
    Geometry(u64, usize, HashMap<slop_html::NodeId, [f32; 4]>, slop_layout::HitLayout, HashMap<slop_html::NodeId, (f32, f32)>),
    /// A paint-only DOM update preserved exact layout geometry at `(dom_version, node_count)`.
    GeometryVersion(u64, usize),
    /// The page scrolled to this position.
    Scrolled(f32),
    /// A line typed into the console, to run in the page.
    Eval(String),
    /// Input for the live frame of this iframe.
    Frame(slop_html::NodeId, frames::ToFrame),
    /// The window's layout: the elements that scroll their own overflow,
    /// and how far each can go.
    /// How far each scroll container can go, how far each element's
    /// content overflows it (right, down), and the page's width and height.
    Scrollers(HashMap<slop_html::NodeId, ScrollOffset>, HashMap<slop_html::NodeId, ScrollOffset>, ScrollOffset),
    /// The user scrolled this element to this offset.
    ElementScrolled(slop_html::NodeId, ScrollOffset),
    /// CSS animations started or ended, transitions ended.
    Animations(Vec<slop_style::TimelineEvent>),
    /// Back (-1) or Forward (1) within the page's own history entries.
    Traverse(i32),
    /// User chose an `<option>` from a `<select>` dropdown popup.
    SelectOption(slop_html::NodeId, usize),
    /// User picked file(s) from the native file chooser for `<input type="file">`.
    FilesSelected(slop_html::NodeId, Vec<forms::SelectedFile>),
    /// Browser-level tab mute toggled by the user.
    SetMuted(bool),
    /// The browser left fullscreen (e.g. Esc or F11).
    FullscreenExited,
    /// Fill saved login credentials into the active document's login form.
    AutofillCredentials { username: String, password: String, overwrite: bool },
    /// The user selected this text in the window, dragging from the first
    /// point towards the second (viewport CSS pixels).
    UserSelect(String, (f32, f32), (f32, f32)),
    /// DevTools: bind selected DOM node to `window.$0`.
    DevToolsDollarZero(slop_html::NodeId),
    /// DevTools: live inline style edit.
    DevToolsStyle(slop_html::NodeId, String),
    /// DevTools: live attribute edit.
    DevToolsAttr(slop_html::NodeId, String, String),
    /// DevTools: remove a node.
    DevToolsRemove(slop_html::NodeId),
    /// DevTools: sync breakpoints / debugger enabled state into runtime.
    DevToolsDebugSync,
    /// DevTools: start (`true`) or stop (`false`) the JS sampling profiler.
    DevToolsProfiler(bool),
}

impl PageEvent {
    fn is_scroll_input(&self) -> bool {
        matches!(self, Self::Scrolled(_) | Self::ElementScrolled(..) | Self::Ui(_, "wheel", _))
    }
}

/// Keep a loaded page's scripts running: timers, and events from the window.
/// Returns when the window drops its sender (the user went elsewhere).
fn serve(mut loaded: Loaded, events: mpsc::Receiver<PageEvent>, proxy: &EventLoopProxy<UserEvent>, navigation: u64, image_loader: &ImageLoader) {
    let client = &*image_loader.shared.client;
    let Some(mut host) = loaded.host.take() else { return };
    {
        let hub = host.debugger_hub();
        let wake_proxy = proxy.clone();
        hub.set_on_change(Arc::new(move || {
            let _ = wake_proxy.send_event(UserEvent::DevToolsPayload { kind: "dt_dbg_wake".into(), body: Vec::new() });
        }));
        host.sync_debugger();
        let _ = proxy.send_event(UserEvent::DebuggerAttached { navigation, hub });
    }
    // Video frames go to the window from presenter threads, so they keep
    // coming while scripts run.
    let slot = VideoSlot::new(proxy.clone(), navigation);
    host.set_frame_sink(Arc::new(move |node, image| slot.put(node, image)));
    let doc_url = loaded.page.url.clone();
    let base = loaded.page.base.clone();
    let csp = loaded.csp.clone();
    let known_first = Some(Sheets { key: std::mem::take(&mut loaded.sheet_key), counts: std::mem::take(&mut loaded.sheet_counts), sheets: loaded.page.sheets.clone(), urls: std::mem::take(&mut loaded.sheet_urls), files: loaded.sheet_files.clone(), new: false });
    // Shared with the scripts' host, which collects the sheets again itself when a
    // script has changed them and then asks for a computed style.
    let known_sheets = Rc::new(RefCell::new(known_first));
    host.set_sheet_refresher(Some(sheet_refresher_with_csp(image_loader.shared.client.clone(), doc_url.clone(), base.clone(), loaded.options.clone(), known_sheets.clone(), csp.clone())));
    // Modal alert/confirm/prompt dialogs run in the window UI and unblock when dismissed.
    {
        let dlg_proxy = proxy.clone();
        let dlg_origin = base.host().unwrap_or("").to_string();
        host.set_dialog_handler(Some(Box::new(move |kind, message, can_suppress| {
            let (tx, rx) = mpsc::channel();
            let req = dialog::DialogRequest { origin: dlg_origin.clone(), kind: kind.clone(), message, can_suppress, reply: tx };
            if dlg_proxy.send_event(UserEvent::ShowDialog { navigation, request: req }).is_err() {
                let fallback = match kind {
                    dialog::DialogKind::Alert => dialog::DialogReply::AlertDone,
                    dialog::DialogKind::Confirm => dialog::DialogReply::Confirm(false),
                    dialog::DialogKind::Prompt { .. } => dialog::DialogReply::Prompt(None),
                };
                return (fallback, false);
            }
            rx.recv().unwrap_or_else(|_| {
                let fallback = match kind {
                    dialog::DialogKind::Alert => dialog::DialogReply::AlertDone,
                    dialog::DialogKind::Confirm => dialog::DialogReply::Confirm(false),
                    dialog::DialogKind::Prompt { .. } => dialog::DialogReply::Prompt(None),
                };
                (fallback, false)
            })
        })));
    }
    if let Some(url) = host.take_navigation() {
        let _ = proxy.send_event(UserEvent::Navigate { navigation, url, post: host.take_navigation_post() });
        return;
    }
    // pushState while the page loaded.
    for change in host.take_history_changes() {
        let _ = proxy.send_event(UserEvent::PageHistory { navigation, change });
    }
    // SLOP_DEBUG_LOOP: report slow turns of this loop, and every 20 s the
    // JS profile (with SLOP_PROFILE_JS).
    let debug_loop = std::env::var_os("SLOP_DEBUG_LOOP").is_some();
    let mut last_report = Instant::now();
    // The page's iframes are live: their frames are started and followed here.
    host.enable_frames();
    let mut scrolled_to = 0.0f32;
    // The version of the document's selection the window was last told of.
    let mut selection_seen = -1.0f64;
    // SLOP_WATCH_EVAL: a script expression whose value is printed every 5 s,
    // as with `--watch`, to look at a page as the window has it.
    let probe = std::env::var("SLOP_WATCH_EVAL").ok();
    let mut last_probe = Instant::now();
    // The last typed input the scripts have been told about.
    let mut typed = 0u64;
    let mut queued: std::collections::VecDeque<PageEvent> = std::collections::VecDeque::new();
    let mut last_snapshot: Option<Instant> = None;
    let mut last_audible = false;
    let mut pending_snapshot = false;
    let mut pending_style_dirty = script::StyleDirty::Clean;
    let mut pending_resources_dirty = 0u8;
    let mut pending_canvases: HashMap<slop_html::NodeId, Picture> = HashMap::new();
    let mut seen_inline_backgrounds: std::collections::HashSet<String> = loaded.page.backgrounds.keys().cloned().collect();
    loop {
        if let Some(code) = probe.as_deref().filter(|_| last_probe.elapsed() > Duration::from_secs(5)) {
            last_probe = Instant::now();
            let lines = host.take_console();
            if !lines.is_empty() {
                let _ = proxy.send_event(UserEvent::Console { navigation, lines });
            }
            host.eval_console(code);
            for line in host.take_console() {
                eprintln!("[window] eval: {line}");
            }
        }
        if debug_loop && std::env::var_os("SLOP_PROFILE_JS").is_some() && last_report.elapsed() > Duration::from_secs(20) {
            eprintln!("[loop] profile so far:
{}", host.profile_report());
            last_report = Instant::now();
        }
        // What the scripts printed reaches the window's console.
        let lines = host.take_console();
        if !lines.is_empty() {
            let _ = proxy.send_event(UserEvent::Console { navigation, lines });
        }
        let wait = host.next_timer().map_or(Duration::from_secs(3600), |due| due.saturating_duration_since(Instant::now()));
        let wait = if pending_snapshot {
            let flush_in = last_snapshot.map_or(Duration::ZERO, |p| Duration::from_millis(30).saturating_sub(p.elapsed()));
            wait.min(flush_in)
        } else {
            wait
        };
        let wait = if probe.is_some() { wait.min(Duration::from_secs(1)) } else { wait };
        let mut event = match queued.pop_front() {
            Some(e) => Ok(e),
            None => events.recv_timeout(wait),
        };
        // Drain any burst of queued events and coalesce consecutive scroll,
        // geometry, and pointermove/mousemove updates (including alternating
        // pointermove+mousemove pairs) so rapid mouse motion over a busy page
        // never builds a backlog that delays clicks on video controls.
        if let Ok(ref mut cur) = event {
            while let Ok(next) = events.try_recv() {
                queued.push_back(next);
            }
            let is_move = |e: &PageEvent| matches!(e, PageEvent::Ui(_, "pointermove" | "mousemove", _));
            // Coalesce consecutive move events at the head of the queue.
            if is_move(cur) {
                let mut last_pm: Option<PageEvent> = if matches!(cur, PageEvent::Ui(_, "pointermove", _)) { Some(std::mem::replace(cur, PageEvent::Scrolled(0.0))) } else { None };
                let mut last_mm: Option<PageEvent> = if matches!(cur, PageEvent::Ui(_, "mousemove", _)) { Some(std::mem::replace(cur, PageEvent::Scrolled(0.0))) } else { None };
                while queued.front().is_some_and(is_move) {
                    let ev = queued.pop_front().unwrap();
                    if matches!(ev, PageEvent::Ui(_, "pointermove", _)) {
                        last_pm = Some(ev);
                    } else {
                        last_mm = Some(ev);
                    }
                }
                match (last_pm, last_mm) {
                    (Some(pm), Some(mm)) => {
                        *cur = pm;
                        queued.push_front(mm);
                    }
                    (Some(e), None) | (None, Some(e)) => *cur = e,
                    (None, None) => {}
                }
            } else {
                while let Some(next) = queued.pop_front() {
                    match (&mut *cur, next) {
                        (PageEvent::Scrolled(y), PageEvent::Scrolled(ny)) => *y = ny,
                        (PageEvent::Geometry(v, n, b, h, c), PageEvent::Geometry(nv, nn, nb, nh, nc)) => {
                            *v = nv;
                            *n = nn;
                            *b = nb;
                            *h = nh;
                            *c = nc;
                        }
                        (PageEvent::GeometryVersion(v, n), PageEvent::GeometryVersion(nv, nn)) => {
                            *v = nv;
                            *n = nn;
                        }
                        (PageEvent::Scrollers(e, o, h), PageEvent::Scrollers(ne, no, nh)) => {
                            *e = ne;
                            *o = no;
                            *h = nh;
                        }
                        (_, other) => {
                            queued.push_front(other);
                            break;
                        }
                    }
                }
            }
        }
        let turn = Instant::now();
        let what = match &event {
            Ok(PageEvent::Click(..)) => "click",
            Ok(PageEvent::Ui(_, kind, _)) => kind,
            Ok(PageEvent::Input(..)) => "input",
            Ok(PageEvent::Submit(_)) => "submit",
            Ok(PageEvent::Resized(..)) => "resize",
            Ok(PageEvent::Geometry(..)) | Ok(PageEvent::GeometryVersion(..)) => "geometry",
            Ok(PageEvent::Scrolled(_)) => "scroll",
            Ok(PageEvent::Eval(_)) => "eval",
            Ok(PageEvent::Frame(..)) => "frame",
            Ok(PageEvent::Scrollers(..)) => "geometry",
            Ok(PageEvent::ElementScrolled(..)) => "scroll",
            Ok(PageEvent::Animations(..)) => "animation",
            Ok(PageEvent::Traverse(_)) => "popstate",
            Ok(PageEvent::SelectOption(..)) => "select",
            Ok(PageEvent::FilesSelected(..)) => "files",
            Ok(PageEvent::SetMuted(..)) => "mute",
            Ok(PageEvent::FullscreenExited) => "fullscreen",
            Ok(PageEvent::AutofillCredentials { .. }) => "autofill",
            Ok(PageEvent::UserSelect(..)) => "select",
            Ok(PageEvent::DevToolsDollarZero(..))
            | Ok(PageEvent::DevToolsStyle(..))
            | Ok(PageEvent::DevToolsAttr(..))
            | Ok(PageEvent::DevToolsRemove(..))
            | Ok(PageEvent::DevToolsDebugSync)
            | Ok(PageEvent::DevToolsProfiler(..)) => "devtools",
            Err(_) => "timers",
        };
        let mut creds_emitted = false;
        match event {
            Ok(PageEvent::Ui(node, kind, init)) => {
                host.dispatch_ui(node, kind, &init);
            }
            Ok(PageEvent::Click(node, init)) => {
                if host.dispatch_ui(Some(node), "click", &init) {
                    // Default actions: form controls, then links.
                    match host.with_dom_mut(|dom| forms::click(dom, node)) {
                        forms::Action::Focus(control) => {
                            let _ = proxy.send_event(UserEvent::Focus { navigation, node: control });
                        }
                        forms::Action::Changed(control) => {
                            // A <label> forwards the click to its control.
                            if !std::iter::successors(Some(node), |&n| host.dom().parent(n)).any(|n| n == control) {
                                host.dispatch(Some(control), "click", true, false);
                            }
                            host.dispatch(Some(control), "input", true, false);
                            host.dispatch(Some(control), "change", true, false);
                        }
                        forms::Action::Select(control) => {
                            let _ = proxy.send_event(UserEvent::OpenSelect { navigation, node: control });
                        }
                        forms::Action::FilePicker(control) => {
                            let multiple = host.dom().attribute(control, "multiple").is_some();
                            let _ = proxy.send_event(UserEvent::OpenFilePicker { navigation, node: control, multiple });
                        }
                        // Validation, `submit` and `formdata` events; the request
                        // becomes the host's navigation, sent below.
                        forms::Action::Submit { form, submitter } => {
                            if let Some(origin) = passwords::canonical_origin(&doc_url)
                                && let Some(creds) = forms::extract_login_credentials(&host.dom(), Some(form))
                            {
                                creds_emitted = true;
                                let _ = proxy.send_event(UserEvent::CredentialsSubmitted {
                                    navigation,
                                    origin,
                                    username: creds.username,
                                    password: creds.password,
                                });
                            }
                            host.submit_form(form, submitter);
                        }
                        forms::Action::None if host.media_click(node) => {}
                        forms::Action::None => {
                            let link = {
                                let dom = host.dom();
                                std::iter::successors(Some(node), |&n| dom.parent(n))
                                    .find(|&n| dom.element(n).is_some_and(|e| e.is_html("a") && e.attr("href").is_some()))
                                    .and_then(|anchor| {
                                        let href = dom.attribute(anchor, "href")?.trim().to_string();
                                        let blank = dom.attribute(anchor, "target").is_some_and(|t| t.eq_ignore_ascii_case("_blank"));
                                        Some((href, blank))
                                    })
                                    .filter(|(href, _)| !href.to_ascii_lowercase().starts_with("javascript:"))
                                    .and_then(|(href, blank)| base.join(&href).ok().map(|u| (u, blank)))
                            };
                            if let Some((url, blank)) = link {
                                let ctrl = init.modifiers & 1 != 0;
                                if ctrl || blank {
                                    let _ = proxy.send_event(UserEvent::OpenTab { navigation, url, activate: !ctrl });
                                } else {
                                    let _ = proxy.send_event(UserEvent::Navigate { navigation, url, post: None });
                                }
                            }
                        }
                    }
                }
            }
            Ok(PageEvent::Input(node, value, number)) => {
                typed = number;
                host.with_dom_mut(|dom| forms::set_value(dom, node, &value));
                // The window already shows what was typed; clear the dirty flag
                // from set_value, but keep any DOM mutations made by the input listener!
                host.take_dirty();
                host.dispatch(Some(node), "input", true, false);
            }
            Ok(PageEvent::SelectOption(node, index)) => {
                if host.with_dom_mut(|dom| forms::set_select_option(dom, node, index)) {
                    host.dispatch(Some(node), "input", true, false);
                    host.dispatch(Some(node), "change", true, false);
                }
            }
            Ok(PageEvent::FilesSelected(node, files)) => {
                let fakepath = files.first().map(|f| format!("C:\\fakepath\\{}", f.name)).unwrap_or_default();
                forms::set_files(node, files);
                host.with_dom_mut(|dom| dom.set_attribute(node, "value", &fakepath));
                host.dispatch(Some(node), "input", true, false);
                host.dispatch(Some(node), "change", true, false);
            }
            Ok(PageEvent::SetMuted(muted)) => {
                host.set_tab_muted(muted);
            }
            Ok(PageEvent::FullscreenExited) => {
                host.exit_fullscreen_from_window();
            }
            Ok(PageEvent::AutofillCredentials { username, password, overwrite }) => {
                let filled = host.with_dom_mut(|dom| forms::fill_login_form(dom, &username, &password, overwrite));
                for node in filled {
                    host.dispatch(Some(node), "input", true, false);
                    host.dispatch(Some(node), "change", true, false);
                }
            }
            Ok(PageEvent::Submit(node)) => {
                // Implicit submission clicks the default button, which listeners can cancel.
                let form = forms::form_of(&host.dom(), node);
                if let Some(origin) = passwords::canonical_origin(&doc_url)
                    && let Some(creds) = forms::extract_login_credentials(&host.dom(), form)
                {
                    creds_emitted = true;
                    let _ = proxy.send_event(UserEvent::CredentialsSubmitted {
                        navigation,
                        origin,
                        username: creds.username,
                        password: creds.password,
                    });
                }
                let how = form.and_then(|form| forms::implicit_submission(&host.dom(), form).map(|button| (form, button)));
                match how {
                    Some((form, Some(button))) => {
                        if host.dispatch(Some(button), "click", true, true) {
                            host.submit_form(form, Some(button));
                        }
                    }
                    Some((form, None)) => host.submit_form(form, None),
                    None => {}
                }
            }
            Ok(PageEvent::Geometry(ver, nodes, boxes, hit, containers)) => {
                host.set_geometry_versioned_with_containers(ver, nodes, boxes, Some(hit), Some(containers));
            }
            Ok(PageEvent::GeometryVersion(ver, nodes)) => host.advance_geometry_version(ver, nodes),
            Ok(PageEvent::Scrolled(y)) => {
                scrolled_to = y;
                host.scrolled(y)
            }
            Ok(PageEvent::Eval(code)) => host.eval_console(&code),
            Ok(PageEvent::DevToolsDollarZero(node)) => host.set_dollar_zero(node),
            Ok(PageEvent::DevToolsStyle(node, css)) => host.devtools_set_style(node, &css),
            Ok(PageEvent::DevToolsAttr(node, name, val)) => host.devtools_set_attr(node, &name, &val),
            Ok(PageEvent::DevToolsRemove(node)) => host.devtools_remove_node(node),
            Ok(PageEvent::DevToolsDebugSync) => host.sync_debugger(),
            Ok(PageEvent::DevToolsProfiler(start)) => {
                if start {
                    host.start_js_profiler();
                } else {
                    let _ = host.stop_js_profiler();
                }
            }
            Ok(PageEvent::UserSelect(text, from, to)) => host.user_select(&text, from, to),
            Ok(PageEvent::Frame(node, input)) => host.frame_input(node, input),
            Ok(PageEvent::Scrollers(extents, overflow, size)) => {
                host.set_scroll_extents(extents);
                host.set_overflow_extents(overflow);
                host.set_page_size(size);
            }
            Ok(PageEvent::ElementScrolled(node, to)) => host.element_scrolled(node, to),
            Ok(PageEvent::Animations(events)) => host.animation_events(&events),
            Ok(PageEvent::Traverse(delta)) => host.traverse_history(delta),
            Ok(PageEvent::Resized(width, height)) => {
                host.set_viewport(width, height);
                host.dispatch(None, "resize", false, false);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                host.run_window_timers(&mut || {
                    queued.extend(events.try_iter());
                    queued.iter().any(PageEvent::is_scroll_input)
                });
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if let Some(url) = host.take_navigation() {
            if !creds_emitted
                && let Some(origin) = passwords::canonical_origin(&doc_url)
                && let Some(creds) = forms::extract_login_credentials(&host.dom(), None)
            {
                let _ = proxy.send_event(UserEvent::CredentialsSubmitted {
                    navigation,
                    origin,
                    username: creds.username,
                    password: creds.password,
                });
            }
            let _ = proxy.send_event(UserEvent::Navigate { navigation, url, post: host.take_navigation_post() });
        }
        for url in host.take_open_tabs() {
            let _ = proxy.send_event(UserEvent::OpenTab { navigation, url, activate: true });
        }
        if let Some(node) = host.take_fullscreen_change() {
            let _ = proxy.send_event(UserEvent::Fullscreen { navigation, node });
        }
        let audible = host.has_audible_media();
        if audible != last_audible {
            last_audible = audible;
            let _ = proxy.send_event(UserEvent::AudioState { navigation, audible });
        }
        if let Some(y) = host.take_scroll_request() {
            let _ = proxy.send_event(UserEvent::ScrollTo { navigation, y });
        }
        for change in host.take_history_changes() {
            let _ = proxy.send_event(UserEvent::PageHistory { navigation, change });
        }
        if let Some(node) = host.take_focus() {
            let _ = proxy.send_event(UserEvent::Focus { navigation, node });
        }
        // The document's selection, for the window to draw and copy.
        if let Some(sel) = host.selection_state(selection_seen) {
            selection_seen = sel.version;
            let edit = sel.paint();
            let _ = proxy.send_event(UserEvent::PageSelection { navigation, text: sel.text, rect: sel.rect, edit });
        }
        // Frames: started when their iframes have a place on the page,
        // their pictures shown like video frames, and what they ask of the
        // page done (going somewhere, scrolling on when they cannot).
        host.tend_frames();
        if let Some(url) = host.take_top_navigation() {
            let _ = proxy.send_event(UserEvent::Navigate { navigation, url, post: None });
        }
        for (node, to) in host.take_element_scrolls() {
            let _ = proxy.send_event(UserEvent::ElementScroll { navigation, node, to });
        }
        let passed = host.take_frame_unscrolled();
        if passed != 0.0 {
            let _ = proxy.send_event(UserEvent::ScrollTo { navigation, y: (scrolled_to + passed).max(0.0) });
        }
        let mut frames = video_pictures(&host);
        frames.extend(host.take_frame_pictures().into_iter().map(|(node, image)| (node, Picture::from_image(image))));
        if !frames.is_empty() && proxy.send_event(UserEvent::Frames { navigation, frames }).is_err() {
            return;
        }
        let scripts_ms = turn.elapsed().as_secs_f64() * 1000.0;
        let canvases = canvas_pictures(&host);
        let dom_dirty = host.take_dirty();
        if dom_dirty {
            pending_snapshot = true;
            pending_style_dirty.merge(host.take_ui_style_dirty());
            pending_resources_dirty |= host.take_ui_resources_dirty_mask();
            pending_canvases.extend(canvases);
        } else if !canvases.is_empty() {
            // Canvas-only animation frame (WebGL / 2D canvas): bypass full DOM
            // snapshot & relayout and deliver straight via `UserEvent::Frames`
            // for zero-copy / in-place GPU compositing!
            let frames: Vec<(slop_html::NodeId, Picture)> = canvases.into_iter().collect();
            if proxy.send_event(UserEvent::Frames { navigation, frames }).is_err() {
                return;
            }
        }
        // Coalesce rapid DOM snapshots (hydration chunks, animation loops)
        // without ever blocking the script thread with sleep: keep running
        // immediately-due timers and flush at most once every 30 ms, or right
        // away once no timer is due within 5 ms.
        let due_soon = host.next_timer().is_some_and(|due| due.saturating_duration_since(Instant::now()) < Duration::from_millis(5));
        let ready_to_send = pending_snapshot && queued.is_empty() && (last_snapshot.is_none_or(|p| p.elapsed() >= Duration::from_millis(30)) || !due_soon);
        if ready_to_send {
            pending_snapshot = false;
            let style_dirty = std::mem::take(&mut pending_style_dirty);
            let resources_dirty = std::mem::replace(&mut pending_resources_dirty, 0);
            last_snapshot = Some(Instant::now());
            let snap = Instant::now();
            let dom_version = host.dom_version();
            let dom = host.dom().clone();
            let mut images = std::mem::take(&mut pending_canvases);
            let sheets_undelivered = known_sheets.borrow().as_ref().is_some_and(|s| s.key.last().is_some_and(|k| k == UNDELIVERED_KEY));
            if resources_dirty & script::UI_RES_IMAGES != 0 {
                // Reuse images already decoded by `canvas_js::loadImage`; fetch the rest in the background.
                let mut to_fetch = Vec::new();
                for (node, img_url) in images_to_fetch_with_csp(&dom, &doc_url, &base, &mut loaded.image_sources, &csp) {
                    if let Some(pic) = host.cached_picture(&img_url.to_string()) {
                        images.insert(node, pic);
                    } else {
                        to_fetch.push((node, img_url));
                    }
                }
                if !to_fetch.is_empty() {
                    let (_, vh) = host.viewport();
                    let rect_of = |n: slop_html::NodeId| {
                        std::iter::successors(Some(n), |&cur| dom.parent(cur))
                            .take(5)
                            .take_while(|&cur| !dom.element(cur).is_some_and(|e| e.is_html("body") || e.is_html("html")))
                            .find_map(|cur| host.node_rect(cur).filter(|r| r[2] > 0.0 || r[3] > 0.0))
                    };
                    multiprocess::prioritize_images_for_viewport(&mut to_fetch, rect_of, scrolled_to, vh);
                    image_loader.request(to_fetch);
                }
            }
            if resources_dirty & script::UI_RES_BG != 0 {
                image_loader.request_inline_backgrounds(&dom, &doc_url, &base, &mut seen_inline_backgrounds, &csp);
            }
            let sheets = if (resources_dirty & script::UI_RES_SHEETS != 0) || sheets_undelivered {
                // Scripts add and change <style> and <link> elements as they go.
                let fresh = style_sheets_with_csp(client, &dom, &doc_url, &base, &loaded.options, known_sheets.borrow_mut().take(), &csp);
                let sheets = fresh.new.then(|| fresh.sheets.clone());
                if let Some(sheets) = &sheets {
                    host.set_sheets(sheets.clone());
                }
                *known_sheets.borrow_mut() = Some(fresh);
                sheets
            } else {
                None
            };
            if debug_loop {
                eprintln!("[loop] {what}: scripts {scripts_ms:.0} ms, snapshot {:.0} ms ({} nodes, style_dirty={style_dirty:?})", snap.elapsed().as_secs_f64() * 1000.0, dom.nodes.len());
            }
            if proxy.send_event(UserEvent::Updated { navigation, title: dom.title(), dom, dom_version, images, sheets, typed, style_dirty }).is_err() {
                return;
            }
        } else if debug_loop && scripts_ms > 50.0 {
            eprintln!("[loop] {what}: scripts {scripts_ms:.0} ms");
        }
    }
}

enum Presenter {
    Gpu(gpu_view::GpuState),
    Software {
        surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
        _context: softbuffer::Context<Rc<Window>>,
    },
}

struct Surface {
    /// Declared first so `GpuState` (`eglDestroySurface`/`eglDestroyContext`)
    /// and `softbuffer::Surface` always drop BEFORE `window` destroys the
    /// native X11/Wayland/Win32 window handle.
    presenter: Presenter,
    window: Rc<Window>,
}

/// Whether the cached layout needs to be recomputed on the next redraw.
/// Keeping the previous `layout` alive until `redraw()` replaces it prevents
/// scroll clamping, scrollbar dragging and hit-testing from losing page height
/// when dynamic DOM/image/animation updates arrive between redraws.
#[derive(Clone, PartialEq, Eq, Default)]
enum LayoutDirty {
    #[default]
    Clean,
    /// Relayout keeping the previous layout's styles (text/scroll-only change).
    KeepStyles,
    /// Incrementally restyle only the mutated subtrees, then relayout.
    Subtrees(Vec<slop_html::NodeId>),
    /// Full restyle and relayout needed.
    Full,
}

/// A tab that is not shown: the per-page fields of [`App`], swapped out.
#[derive(Default)]
struct Tab {
    fonts: FontLibrary,
    page: Option<Page>,
    loading: bool,
    current: Option<Url>,
    history: Vec<Url>,
    forward: Vec<Url>,
    zoom: f32,
    pending_fragment: Option<String>,
    find: Option<(String, usize)>,
    navigation: u64,
    page_events: Option<mpsc::Sender<PageEvent>>,
    live: bool,
    scaled: view::ScaledImages,
    layout: Option<((u32, u32), LayoutResult)>,
    layout_dirty: LayoutDirty,
    scroll_y: f32,
    address: String,
    editing: bool,
    edit: lineedit::LineEdit,
    hovered: Option<slop_html::NodeId>,
    focus: Option<slop_html::NodeId>,
    console: Vec<String>,
    load_info: LoadInfo,
    scroll_memory: HashMap<String, f32>,
    /// How many of the Back (and Forward) entries are the shown page's own
    /// (pushState, fragments): going there is the page's business (popstate).
    page_back: usize,
    page_forward: usize,
    pending_scroll: Option<f32>,
    /// The navigation of the page whose link opened this tab (not swapped:
    /// it stays with the tab's entry).
    opener: Option<u64>,
    /// The tab's `sessionStorage` (see `script::new_storage_session`).
    session: u64,
    /// Pinned tab (shown compactly on the left of the tab strip).
    pinned: bool,
    /// Tab is actively playing audio / muted by the user.
    audible: bool,
    muted: bool,
    /// Decoded favicon for this tab, if fetched.
    favicon: Option<slop_image::Image>,
    /// Saved scroll offset before clicking the active tab to jump to top.
    prev_scroll_y: Option<f32>,
    /// DOM nodes removed via Element Zapper on the current navigation.
    zapped_nodes: Vec<slop_html::NodeId>,
    /// Original URL while viewing this tab in distraction-free Reader Mode.
    reader_origin: Option<Url>,
    /// Bounded Back/Forward Cache for instant history restoration.
    bfcache: bfcache::BfCache<Page>,
    /// True when this background tab has been unloaded to save RAM.
    hibernated: bool,
    /// Saved title while hibernated.
    hibernated_title: Option<String>,
    /// Last time this tab was active (for automatic hibernation).
    last_active: Option<Instant>,
    /// Isolated workspace / container context (separate cookie jar).
    container: containers::ContainerId,
    /// Out-of-process renderer handle when `--multiprocess` is active for this tab.
    remote: Option<Arc<multiprocess::RendererHost>>,
    /// Atomic navigation id shared with `remote`'s broker thread.
    remote_nav: Arc<std::sync::atomic::AtomicU64>,
    remote_title: Option<String>,
    remote_hover_url: Option<String>,
    remote_doc_height: f32,
    remote_bg: [u8; 3],
    /// Out-of-process find-in-page `(active_index_0based, total_matches)`.
    remote_find: (usize, usize),
    /// Latest accessibility snapshot received from the out-of-process renderer.
    remote_a11y: Option<a11y::A11yDocumentSnapshot>,
    /// Browser-verified exact origin of the committed document (`scheme://host[:port]`).
    committed_origin: Option<String>,
    /// Pre-allocated cross-tab window ID when opened via `window.open` without `noopener`.
    pending_window_id: Option<u64>,
    /// Opener's cross-tab window ID to install as `window.opener` once the popup loads.
    pending_opener_id: Option<u64>,
    /// Recent automatic download timestamps for per-tab drive-by rate limiting.
    download_timestamps: Vec<Instant>,
    /// Per-tab HTTPS-Only mode state (pending upgrade, active interstitial, one-time bypass).
    https_only: https_only::TabState,
}

/// A closed tab, for Ctrl+Shift+T and the command palette.
struct ClosedTab {
    index: usize,
    title: String,
    history: Vec<Url>,
    current: Url,
    forward: Vec<Url>,
}

/// How many closed tabs Ctrl+Shift+T can bring back.
const MAX_CLOSED_TABS: usize = 25;

impl Tab {
    fn title_with(&self, page: Option<&Page>) -> String {
        if let Some(t) = self.remote_title.as_deref().filter(|t| !t.trim().is_empty()) {
            return t.to_string();
        }
        match (page, &self.current) {
            (Some(p), _) if p.title.as_deref().is_some_and(|t| !t.trim().is_empty()) => p.title.clone().unwrap_or_default(),
            (_, Some(u)) => u.to_string(),
            _ => "Ny flik".into(),
        }
    }

    fn new() -> Tab {
        Tab { zoom: 1.0, session: script::new_storage_session(), ..Tab::default() }
    }

    fn title(&self) -> String {
        self.title_with(self.page.as_ref())
    }
}

struct App {
    /// Every tab; the shown one's entry is a placeholder while its state
    /// lives in the fields below.
    tabs: Vec<Tab>,
    active: usize,
    /// Most-recently-used tab order & active `Ctrl+Tab` MRU cycling state.
    tab_mru: tab_mru::TabMru,
    /// Closed tabs, the most recent last.
    closed: Vec<ClosedTab>,
    /// Navigation ids are unique across tabs, so results find their tab.
    next_navigation: u64,
    /// The page's console output (this tab's), and whether F12 shows it.
    console: Vec<String>,
    /// How the shown page's load went (this tab's), for the toolbar.
    load_info: LoadInfo,
    show_console: bool,
    /// Full Chrome-style docked DevTools panel (`F12`, `Ctrl+Shift+I`, Inspect).
    devtools: devtools::DevToolsState,
    /// Active in-process page's JS debugger hub (if any).
    debugger_hub: Option<Arc<devtools_inspect::DebuggerHub>>,
    /// The load timing chart (F9) is shown.
    show_timings: bool,
    /// The console's input line, and what was run before (for ↑ and ↓).
    console_input: String,
    console_history: Vec<String>,
    console_recall: usize,
    /// Handling an event for a tab that is not shown: leave the window alone.
    background: bool,
    proxy: EventLoopProxy<UserEvent>,
    client: Arc<Client>,
    fonts: FontLibrary,
    canvas: Canvas,
    surface: Option<Surface>,
    start_url: Option<String>,

    page: Option<Page>,
    loading: bool,
    current: Option<Url>,
    history: Vec<Url>,
    /// Pages Back went away from, most recent last.
    forward: Vec<Url>,
    /// Where each page in the Back and Forward lists was scrolled to when
    /// it was left (CSS px), and where the one being loaded should go.
    scroll_memory: HashMap<String, f32>,
    /// How many of the Back (and Forward) entries are the shown page's own
    /// (pushState, fragments): going there is the page's business (popstate).
    page_back: usize,
    page_forward: usize,
    pending_scroll: Option<f32>,
    /// Page zoom (Ctrl + / -), on top of the window's scale factor.
    zoom: f32,
    /// A `#fragment` to scroll to once the page is laid out.
    pending_fragment: Option<String>,
    /// Find in page (Ctrl+F): the query and which match is current.
    find: Option<(String, usize)>,
    navigation: u64,
    /// Run page scripts.
    scripts: bool,
    /// To the thread running the current page's scripts, if it has any.
    page_events: Option<mpsc::Sender<PageEvent>>,
    /// The page's script thread is running and wants to hear about clicks.
    live: bool,
    /// The page's scripts emptied it, so it is shown without them
    /// (out-of-process pages; see `Loaded::scripts_emptied`).
    scripts_emptied: bool,
    /// The viewport the current page was loaded for (CSS px): what its
    /// scripts take the window's size to be until they hear otherwise.
    load_viewport: (f32, f32),
    /// How far the page's elements that scroll their own overflow
    /// (`overflow: auto`) are scrolled down, by the mouse wheel over them.
    element_scroll: HashMap<slop_html::NodeId, ScrollOffset>,
    /// What the user last typed into a text field of a page with scripts,
    /// and its number, until a snapshot shows the scripts have seen it.
    typed: Option<(slop_html::NodeId, String, u64)>,
    typed_count: u64,
    /// The live iframe that has the keyboard (the last click was in it).
    frame_focus: Option<slop_html::NodeId>,
    /// The styles of the layout just dropped, for the next one, when only
    /// something styles do not depend on changed (see `relayout_keeping_styles`).
    kept_styles: Option<((u32, u32), slop_style::StyleMap)>,
    /// Prepared style sheets cached across redraws for `(navigation, sheets_version)`.
    prepared_sheets: Option<(u64, u64, slop_style::PreparedSheets)>,
    sheets_version: u64,
    scaled: view::ScaledImages,
    /// Layout cached for a viewport size (CSS px).
    layout: Option<((u32, u32), LayoutResult)>,
    layout_dirty: LayoutDirty,
    /// In CSS pixels.
    scroll_y: f32,

    address: String,
    editing: bool,
    /// The address field's text, caret and selection while `editing`.
    edit: lineedit::LineEdit,
    modifiers: ModifiersState,
    cursor: (f32, f32),
    hovered: Option<slop_html::NodeId>,
    /// The element the pointer is over, for mouseover/mouseout (with the
    /// navigation it belongs to), and when the last mousemove went out.
    pointer_over: Option<(u64, slop_html::NodeId)>,
    last_move: Option<Instant>,
    /// Whether the remote renderer last received an in-page pointer position
    /// (so early returns in `CursorMoved` can never swallow the hover-clear).
    remote_hovered: bool,
    /// The page the next navigation comes from (see `navigate_from_page`).
    from_page: Option<Url>,
    /// The next reload is a hard one (Ctrl+F5).
    hard_reload: bool,
    /// The shown tab's `sessionStorage`.
    session: u64,
    /// The text field on the page that has the keyboard.
    focus: Option<slop_html::NodeId>,
    /// Caret and selection state for the focused page text field (`focus`).
    field_edit: lineedit::LineEdit,
    /// Where the left button went down on the page (page coordinates).
    press: Option<(f32, f32)>,
    /// Whether dragging from `press` should start a text selection (false on
    /// `user-select: none` elements, video players, buttons, and sliders).
    press_selectable: bool,
    /// Dragging the scrollbar thumb: where in the thumb it was grabbed (window px).
    scrollbar_grab: Option<f32>,
    /// Where the address field's text was last drawn, and whether the left
    /// button is down in it (dragging selects).
    address_geometry: view::AddressGeometry,
    address_drag: bool,
    /// Tab strip press/drag state (tracks reordering and click-active-tab scroll-to-top).
    tab_click: smooth_scroll::TabBarClick,
    /// Vertical tab list scroll offset in CSS pixels.
    vertical_tab_scroll: f32,
    /// Whether the vertical tab sidebar is currently hover/toggle-revealed in `AutoHide` mode.
    sidebar_autohide_open: bool,
    /// Whether the `AutoHide` overlay was explicitly toggled open by clicking the toolbar button
    /// (stays open until toggled again or the user clicks the page).
    sidebar_autohide_locked: bool,
    /// The context menu, while it is open, and the row under the mouse.
    menu: Option<menu::Menu>,
    menu_hover: Option<usize>,
    /// Pages visited (in the profile), and what they suggest for the
    /// address being typed, with the one picked by ↑ and ↓.
    visits: profile::History,
    bookmarks: profile::Bookmarks,
    /// Local full-text index of visited pages (`page-index.tsv`).
    page_index: page_index::PageIndex,
    suggestions: Vec<profile::Suggestion>,
    suggestion: Option<usize>,
    suggestion_hover: Option<usize>,
    /// Restore and save the open tabs (not when started with a URL).
    keep_session: bool,
    settings: settings::Settings,
    downloads: downloads::Downloads,
    /// The download the bar at the bottom tells about.
    download_bar: Option<u64>,
    #[allow(dead_code)]
    bar_geometry: view::BarGeometry,
    /// Text selection: from where the drag started to where it is now.
    selection: Option<((f32, f32), (f32, f32))>,
    /// The document's own selection (made by its scripts, or the user's as
    /// the page saw it): navigation, text and the box around it in page CSS
    /// pixels. Drawn when the window has no `selection` of its own.
    page_selection: Option<(u64, String, [f32; 4])>,
    /// The caret and selection boxes an in-process page's editing draws,
    /// with its navigation.
    page_edit: (u64, caret::EditPaint),
    /// An editing host of the page has the focus: keys are the page's.
    page_editing: bool,
    /// When the caret last moved (it blinks from then on), and the blink
    /// phase last drawn.
    caret_since: Instant,
    caret_phase: u128,
    /// Presses in a row at one place (2: double click), and the last one.
    clicks: (u8, Option<(Instant, (f32, f32))>),
    /// True when GPU inner-scroller offsets moved ahead of `layout.boxes`
    /// (zero-relayout wheel scroll); synced lazily on the next click.
    element_scroll_hit_dirty: bool,
    /// When the shown page's running animations want their next frame.
    next_frame: Option<Instant>,
    /// How long the last animation frame took to style, lay out and paint.
    frame_cost: Duration,
    /// Something other than video frames changed: paint everything.
    full_redraw: Cell<bool>,
    /// Videos with new frames since the last paint.
    video_damage: Vec<slop_html::NodeId>,
    /// What the canvas holds a whole paint of (see [`App::paint_key`]).
    painted: Option<PaintKey>,
    /// The bug report dialog, while it is open (`bugreport.rs`).
    bug: Option<bugreport::Dialog>,
    js_dialog: Option<dialog::ModalDialog>,
    /// Browser-owned security confirmation dialog (executable save/open).
    security_dialog: Option<(dialog::ModalDialog, mpsc::Receiver<(dialog::DialogReply, bool)>, PendingSecurityAction)>,
    /// Pinned state, audio state, and favicon of the currently active tab (swapped with `Tab`).
    pinned: bool,
    audible: bool,
    muted: bool,
    /// Browser/element fullscreen state (F11 or `element.requestFullscreen()`).
    fullscreen: bool,
    fullscreen_node: Option<slop_html::NodeId>,
    /// The remote player entering or leaving fullscreen. Scope the
    /// temporary projection to this renderer and navigation.
    remote_player: Option<(u32, u64, u64)>,
    fullscreen_change: Option<Instant>,
    fullscreen_fit: Option<gpu_view::ViewportFit>,
    last_player_frame: Option<PlayerFrame>,
    fullscreen_sync: Option<Instant>,
    favicon: Option<slop_image::Image>,
    /// Cached chrome icons, rounded masks and scaled favicons.
    chrome_cache: chrome::ChromeCache,
    /// Hit-test geometry from the latest chrome paint.
    chrome_geo: chrome::ChromeGeometry,
    /// Currently hovered chrome element and when hovering started (for tooltip).
    chrome_hover: chrome::ChromeHover,
    chrome_pressed: Option<chrome::ChromeHover>,
    hover_since: Option<Instant>,
    /// Transient bottom-center confirmation toast `(message, expires_at)`.
    toast: Option<(String, Instant)>,
    /// Whether the site info / adblock popover is open.
    site_popover: bool,
    /// Console panel height (CSS px), scroll offset from bottom, and resize drag.
    console_height: f32,
    console_scroll: usize,
    console_resizing: bool,
    /// Origin-keyed favicon cache so switching tabs or revisiting hosts is instant.
    favicon_cache: HashMap<String, slop_image::Image>,
    /// One-shot confirmation banner for `about:settings`.
    settings_notice: Option<String>,
    /// Newer release found passively on GitHub Releases (`update.rs`).
    available_update: Option<update::ReleaseInfo>,
    /// Encrypted local password store (`passwords.tsv`).
    passwords: passwords::PasswordStore,
    /// Rotation index when manually cycling saved logins with `Ctrl+Shift+L`.
    password_fill_index: usize,
    /// Filter query, revealed entry index, and one-shot notice for `about:passwords`.
    passwords_query: String,
    passwords_reveal: Option<usize>,
    passwords_notice: Option<String>,
    /// Reference instant for tab loading spinner rotation.
    spinner_origin: Instant,
    /// Filter query for `about:history`.
    history_query: String,
    /// Query for `about:search`.
    search_query: String,
    /// Filter query and one-shot notice for `about:bookmarks`.
    bookmarks_query: String,
    bookmarks_notice: Option<String>,
    /// Saved scroll offset before clicking the active tab to jump to top (swapped with `Tab`).
    prev_scroll_y: Option<f32>,
    /// DOM nodes removed via Element Zapper on the current navigation (swapped with `Tab`).
    zapped_nodes: Vec<slop_html::NodeId>,
    /// Original URL while viewing the active tab in distraction-free Reader Mode (swapped with `Tab`).
    reader_origin: Option<Url>,
    /// Skip auto-reader once after the user explicitly exits Reader Mode.
    suppress_auto_reader: bool,
    /// Bounded Back/Forward Cache for instant history restoration (swapped with `Tab`).
    bfcache: bfcache::BfCache<Page>,
    /// Last time automatic background-tab hibernation ran.
    last_hibernation_check: Instant,
    /// Isolated workspace / container context for the active tab (swapped with `Tab`).
    container: containers::ContainerId,
    /// Pool of isolated HTTP clients / cookie jars, one per container.
    containers: containers::ContainerPool,
    /// Interactive DOM Element Zapper mode.
    zapper_mode: bool,
    /// Keyboard Link Hints overlay (`Alt+F`).
    hints: Option<hints::HintState>,
    /// Link Preview (Peek / Glance) overlay (`Shift+Click` on a link).
    peek: Option<peek::PeekState>,
    peek_geo: Option<peek::PeekGeometry>,
    /// Side-by-side Split View (`Ctrl+Alt+S`).
    split: Option<split::SplitView>,
    split_geo: Option<split::SplitGeometry>,
    /// Floating Picture-in-Picture mini-player (`Alt+P`).
    pip: Option<pip::PipState>,
    pip_geo: Option<pip::PipGeometry>,
    /// Compositor-paced smooth scroll interpolator (60/120 Hz).
    smooth_scroll: smooth_scroll::SmoothScroll,
    #[cfg(target_os = "linux")]
    wheel_buttons: smooth_scroll::X11WheelButtons,
    /// Searchable command & tab palette (`Ctrl+K` / `Ctrl+Shift+A`).
    palette: Option<power::PaletteState>,
    /// Whether web tabs (`http:` / `https:`) run in isolated renderer child processes.
    multiprocess: bool,
    /// Out-of-process renderer state for the active tab (swapped with `Tab`).
    remote: Option<Arc<multiprocess::RendererHost>>,
    remote_nav: Arc<std::sync::atomic::AtomicU64>,
    remote_title: Option<String>,
    remote_hover_url: Option<String>,
    remote_doc_height: f32,
    remote_bg: [u8; 3],
    /// Out-of-process find-in-page `(active_index_0based, total_matches)`.
    remote_find: (usize, usize),
    /// Latest accessibility snapshot received from the out-of-process renderer (swapped with `Tab`).
    remote_a11y: Option<a11y::A11yDocumentSnapshot>,
    /// Browser-verified exact origin of the committed document (swapped with `Tab`).
    committed_origin: Option<String>,
    /// Per-tab HTTPS-Only mode state (swapped with `Tab`).
    https_only: https_only::TabState,
    /// Pre-allocated cross-tab window ID (swapped with `Tab`).
    pending_window_id: Option<u64>,
    /// Opener cross-tab window ID to install as `window.opener` (swapped with `Tab`).
    pending_opener_id: Option<u64>,
    /// Shared cross-tab broker for `BroadcastChannel` and `window.open`/`postMessage`.
    cross_tab: Arc<multiprocess::CrossTabBroker>,
    /// Recent automatic download timestamps for per-tab drive-by rate limiting (swapped with `Tab`).
    download_timestamps: Vec<Instant>,
    /// Native Windows UI Automation accessibility bridge attached to this window's HWND.
    #[cfg(windows)]
    uia: Option<uia_win::UiaBridge>,
}

/// What a whole paint of the window depends on besides the page and its
/// state: when it is unchanged and only videos moved on, repainting the
/// videos' rectangles is enough.
#[derive(PartialEq)]
struct PaintKey {
    size: (u32, u32),
    scale: u32,
    zoom: u32,
    text_only_zoom: bool,
    left_px: i32,
    scroll_y: u32,
    navigation: u64,
    tab: usize,
}

/// Placement of a single fully visible GPU video in an uploaded page.
/// A script may still size it for the old monitor when the first smaller
/// page surface arrives. Keep the existing composition until the size
/// catches up, while the video texture continues receiving new pictures.
#[derive(Clone, Copy)]
struct PlayerFrame {
    generation: u64,
    width: u32,
    height: u32,
    rect: [f32; 4],
    uv: [f32; 4],
}

impl PlayerFrame {
    fn clipped(rect: [f32; 4], uv: [f32; 4], width: u32, height: u32) -> bool {
        let [x, y, w, h] = rect;
        x < -1.0 || y < -1.0 || x + w > width as f32 + 1.0 || y + h > height as f32 + 1.0
            || uv[2] - uv[0] < 0.99 || uv[3] - uv[1] < 0.99
    }
}

/// Time between frames while CSS animations or transitions run (~30 fps:
/// each frame restyles and lays out the whole page).
const ANIMATION_FRAME: Duration = Duration::from_millis(33);

/// Whether two URLs share the exact same `(scheme, host, port_or_default)` tuple
/// (HTML `history.pushState` / `replaceState` same-origin invariant).
fn same_origin_tuple(a: &Url, b: &Url) -> bool {
    if !a.scheme().eq_ignore_ascii_case(b.scheme()) {
        return false;
    }
    let (Some(ha), Some(hb)) = (a.host(), b.host()) else {
        return false;
    };
    ha.eq_ignore_ascii_case(hb) && a.port_or_default() == b.port_or_default()
}

/// Canonical exact origin (`scheme://host[:port]`) for `http:` / `https:` URLs.
fn exact_origin_for(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let origin = url.origin();
    if origin.is_empty() || origin == "null" {
        None
    } else {
        Some(origin)
    }
}

/// Validate a renderer-reported `HostEvent::UrlChanged` (`pushState`/`replaceState`/hash):
/// must be `http`/`https`, strictly same-origin with the tab's browser-verified
/// `committed` URL, and allowed by the active renderer's `site_lock`.
fn validate_url_changed(
    committed: Option<&Url>,
    site_lock: Option<&multiprocess::SiteKey>,
    new_url: &str,
) -> Result<Url, &'static str> {
    let parsed = Url::parse(new_url).map_err(|_| "unparseable UrlChanged URL")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("UrlChanged disallowed scheme");
    }
    let cur = committed.ok_or("UrlChanged with no committed URL")?;
    if !same_origin_tuple(cur, &parsed) {
        return Err("UrlChanged cross-origin spoof rejected");
    }
    if !multiprocess::site_lock_allows_url(site_lock, &parsed) {
        return Err("UrlChanged violates renderer site_lock");
    }
    Ok(parsed)
}

/// Validate a renderer-reported `HostEvent::LoadFinished { final_url }` against
/// the active renderer's `site_lock`.
fn validate_load_finished_url(
    site_lock: Option<&multiprocess::SiteKey>,
    final_url: &str,
) -> Result<Url, &'static str> {
    let parsed = Url::parse(final_url).map_err(|_| "unparseable LoadFinished URL")?;
    if site_lock.is_some() && !matches!(parsed.scheme(), "http" | "https") {
        return Err("LoadFinished disallowed scheme for site-locked renderer");
    }
    if !multiprocess::site_lock_allows_url(site_lock, &parsed) {
        return Err("LoadFinished final_url violates renderer site_lock");
    }
    Ok(parsed)
}

/// Verify whether a renderer-reported credential submission or login-form notice
/// for `reported_origin` matches the browser-verified `committed_origin`,
/// `current` URL, and `site_lock`.
fn can_accept_submitted_credentials(
    committed_origin: Option<&str>,
    current: Option<&Url>,
    site_lock: Option<&multiprocess::SiteKey>,
    reported_origin: &str,
) -> bool {
    let Some(cur_origin) = current.and_then(passwords::canonical_origin) else {
        return false;
    };
    if cur_origin != reported_origin {
        return false;
    }
    if committed_origin != Some(reported_origin) {
        return false;
    }
    multiprocess::site_lock_allows_origin(site_lock, reported_origin)
}

/// Verify whether submitted credentials may trigger a built-in save prompt.
/// Refused whenever the built-in password manager is disabled or the origin
/// does not match `committed_origin`, `current`, and `site_lock`.
fn can_prompt_save_password(
    password_manager_enabled: bool,
    committed_origin: Option<&str>,
    current: Option<&Url>,
    site_lock: Option<&multiprocess::SiteKey>,
    reported_origin: &str,
) -> bool {
    password_manager_enabled
        && can_accept_submitted_credentials(committed_origin, current, site_lock, reported_origin)
}

/// Verify whether plaintext credentials for `requested_origin` may be sent to
/// the active tab/renderer. Requires the built-in password manager to be enabled,
/// explicit user gesture (`user_initiated`), AND exact match against
/// `committed_origin`, `current`, and `site_lock`.
fn can_autofill_origin(
    password_manager_enabled: bool,
    committed_origin: Option<&str>,
    current: Option<&Url>,
    site_lock: Option<&multiprocess::SiteKey>,
    requested_origin: &str,
    user_initiated: bool,
) -> bool {
    if !password_manager_enabled || !user_initiated {
        return false;
    }
    can_accept_submitted_credentials(committed_origin, current, site_lock, requested_origin)
}

/// Whether an automatic login-form detection should display the passive
/// "saved login available" toast hint.
fn should_show_autofill_hint(
    password_manager_enabled: bool,
    committed_origin: Option<&str>,
    current: Option<&Url>,
    site_lock: Option<&multiprocess::SiteKey>,
    origin: &str,
    user_initiated: bool,
    has_saved_for_origin: bool,
) -> bool {
    password_manager_enabled
        && !user_initiated
        && has_saved_for_origin
        && can_accept_submitted_credentials(committed_origin, current, site_lock, origin)
}

/// Whether a web page (in-process OR out-of-process) is permitted by scheme
/// isolation (`csp::may_request_url`) to navigate or open a new tab to `target`.
fn page_may_open_url(
    current: Option<&Url>,
    site_lock: Option<&multiprocess::SiteKey>,
    target: &Url,
) -> bool {
    if let Some(cur) = current {
        return csp::may_request_url(cur, target);
    }
    if let Some(lock) = site_lock
        && let Ok(u) = Url::parse(&lock.origin_string())
    {
        return csp::may_request_url(&u, target);
    }
    true
}

/// Per-tab sliding-window rate limiter for automatic non-executable downloads
/// (max 5 downloads per 10 seconds).
fn allow_auto_download(timestamps: &mut Vec<Instant>, now: Instant) -> bool {
    const WINDOW: Duration = Duration::from_secs(10);
    const MAX_PER_WINDOW: usize = 5;
    timestamps.retain(|t| now.saturating_duration_since(*t) < WINDOW);
    if timestamps.len() >= MAX_PER_WINDOW {
        return false;
    }
    timestamps.push(now);
    true
}

/// Choose the browser-verified `HostUrl` for Windows Mark of the Web (`Zone.Identifier`):
/// trusts `reported` only if it matches the renderer's `site_lock`; otherwise
/// overrides with the tab's verified `current` URL (or `site_lock` origin).
fn verified_download_motw_url(
    reported: &Url,
    current: Option<&Url>,
    site_lock: Option<&multiprocess::SiteKey>,
) -> String {
    if matches!(reported.scheme(), "http" | "https")
        && multiprocess::site_lock_allows_url(site_lock, reported)
    {
        return reported.to_string();
    }
    if let Some(cur) = current
        && matches!(cur.scheme(), "http" | "https")
    {
        return cur.to_string();
    }
    site_lock
        .map(multiprocess::SiteKey::origin_string)
        .unwrap_or_else(|| "about:internet".to_string())
}

impl App {
    fn new(proxy: EventLoopProxy<UserEvent>, start_url: Option<String>, scripts: bool, multiprocess: bool) -> Self {
        let settings = settings::Settings::load();
        adblock::set_paused_hosts(&settings.adblock_paused);
        adblock::set_images_disabled_hosts(&settings.images_disabled);
        adblock::start(settings.adblock, false);
        usercss::load();
        drafts::load();
        media::set_autoplay_policy(settings.autoplay);
        usercss::set_hide_cookie_banners(settings.hide_cookie_banners);
        usercss::set_smart_dark_mode(settings.smart_dark_mode);
        slop_css::media::set_prefers_dark(theme::Theme::for_mode(settings.theme).is_dark);
        let mut client = Client::new()
            .with_gate(adblock::gate())
            .with_interceptor(devtools_net::net_interceptor())
            .with_observer(bugreport::observer());
        client.set_send_gpc(settings.send_gpc);
        if let Some(dir) = profile::directory() {
            client = client
                .with_cookie_file(dir.join("cookies.tsv"))
                .with_hsts_file(dir.join("hsts.tsv"))
                .with_alt_svc_file(dir.join("altsvc.tsv"))
                .with_disk_cache(dir.join("http-cache"), slop_net::DEFAULT_DISK_CACHE_SIZE);
            script::enable_storage_persistence(dir);
        }
        let client = Arc::new(client);
        let containers = containers::ContainerPool::new(Arc::clone(&client), settings.send_gpc);
        let smooth_scroll_enabled = settings.smooth_scroll;
        let update_proxy = proxy.clone();
        update::check_in_background(settings.check_updates, move |info| {
            let _ = update_proxy.send_event(UserEvent::UpdateAvailable(info));
        });
        let initial_zoom = settings.zoom as f32 / 100.0;
        script::set_text_zoom(if settings.zoom_text_only { initial_zoom } else { 1.0 });
        App {
            tabs: vec![Tab::new()],
            active: 0,
            tab_mru: tab_mru::TabMru::new(1, 0),
            closed: Vec::new(),
            next_navigation: 0,
            background: false,
            proxy,
            client,
            fonts: FontLibrary::new(),
            canvas: Canvas::new(1, 1),
            surface: None,
            start_url,
            page: None,
            loading: false,
            current: None,
            history: Vec::new(),
            forward: Vec::new(),
            scroll_memory: HashMap::new(),
            page_back: 0,
            page_forward: 0,
            pending_scroll: None,
            zoom: settings.zoom as f32 / 100.0,
            pending_fragment: None,
            find: None,
            navigation: 0,
            scripts,
            page_events: None,
            live: false,
            scripts_emptied: false,
            load_viewport: (0.0, 0.0),
            element_scroll: HashMap::new(),
            typed: None,
            typed_count: 0,
            frame_focus: None,
            kept_styles: None,
            prepared_sheets: None,
            sheets_version: 0,
            scaled: view::ScaledImages::default(),
            layout: None,
            layout_dirty: LayoutDirty::Clean,
            scroll_y: 0.0,
            address: String::new(),
            editing: false,
            edit: lineedit::LineEdit::default(),
            modifiers: ModifiersState::empty(),
            cursor: (0.0, 0.0),
            hovered: None,
            pointer_over: None,
            last_move: None,
            remote_hovered: false,
            from_page: None,
            hard_reload: false,
            session: script::new_storage_session(),
            focus: None,
            field_edit: lineedit::LineEdit::default(),
            console: Vec::new(),
            load_info: LoadInfo::default(),
            show_console: false,
            devtools: devtools::DevToolsState::default(),
            debugger_hub: None,
            show_timings: false,
            console_input: String::new(),
            console_history: Vec::new(),
            console_recall: 0,
            press: None,
            press_selectable: true,
            scrollbar_grab: None,
            address_geometry: view::AddressGeometry::default(),
            address_drag: false,
            tab_click: smooth_scroll::TabBarClick::default(),
            vertical_tab_scroll: 0.0,
            sidebar_autohide_open: false,
            sidebar_autohide_locked: false,
            menu: None,
            menu_hover: None,
            visits: profile::History::load(),
            bookmarks: profile::Bookmarks::load(),
            page_index: page_index::PageIndex::load(),
            suggestions: Vec::new(),
            suggestion: None,
            suggestion_hover: None,
            keep_session: false,
            downloads: downloads::Downloads::load(),
            download_bar: None,
            bar_geometry: view::BarGeometry::default(),
            settings,
            selection: None,
            page_selection: None,
            page_edit: (0, caret::EditPaint::default()),
            page_editing: false,
            caret_since: Instant::now(),
            caret_phase: 0,
            clicks: (0, None),
            element_scroll_hit_dirty: false,
            next_frame: None,
            frame_cost: Duration::ZERO,
            full_redraw: Cell::new(true),
            video_damage: Vec::new(),
            painted: None,
            bug: None,
            js_dialog: None,
            security_dialog: None,
            pinned: false,
            audible: false,
            muted: false,
            fullscreen: false,
            fullscreen_node: None,
            remote_player: None,
            fullscreen_change: None,
            fullscreen_fit: None,
            last_player_frame: None,
            fullscreen_sync: None,
            favicon: None,
            chrome_cache: chrome::ChromeCache::default(),
            chrome_geo: chrome::ChromeGeometry::default(),
            chrome_hover: chrome::ChromeHover::None,
            chrome_pressed: None,
            hover_since: None,
            toast: None,
            site_popover: false,
            console_height: 250.0,
            console_scroll: 0,
            console_resizing: false,
            favicon_cache: HashMap::new(),
            settings_notice: None,
            available_update: None,
            passwords: passwords::PasswordStore::load(),
            password_fill_index: 0,
            passwords_query: String::new(),
            passwords_reveal: None,
            passwords_notice: None,
            spinner_origin: Instant::now(),
            history_query: String::new(),
            search_query: String::new(),
            bookmarks_query: String::new(),
            bookmarks_notice: None,
            prev_scroll_y: None,
            zapped_nodes: Vec::new(),
            reader_origin: None,
            suppress_auto_reader: false,
            bfcache: bfcache::BfCache::default(),
            last_hibernation_check: Instant::now(),
            container: containers::ContainerId::Default,
            containers,
            zapper_mode: false,
            hints: None,
            peek: None,
            peek_geo: None,
            split: None,
            split_geo: None,
            pip: None,
            pip_geo: None,
            smooth_scroll: smooth_scroll::SmoothScroll::new(smooth_scroll_enabled).with_reduced_motion(theme::system_prefers_reduced_motion()),
            #[cfg(target_os = "linux")]
            wheel_buttons: Default::default(),
            palette: None,
            multiprocess,
            remote: None,
            remote_nav: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            remote_title: None,
            remote_hover_url: None,
            remote_doc_height: 0.0,
            remote_bg: [255, 255, 255],
            remote_find: (0, 0),
            remote_a11y: None,
            committed_origin: None,
            https_only: https_only::TabState::default(),
            pending_window_id: None,
            pending_opener_id: None,
            cross_tab: multiprocess::CrossTabBroker::new(),
            download_timestamps: Vec::new(),
            #[cfg(windows)]
            uia: None,
        }
    }

    fn theme(&self) -> theme::Theme {
        theme::Theme::for_mode(self.settings.theme)
    }

    fn metrics(&self) -> theme::Metrics {
        let mut m = theme::Metrics::for_density(self.settings.density);
        if self.fullscreen {
            m.tab_height = 0.0;
            m.bar_height = 0.0;
            m.total_height = 0.0;
        } else if self.settings.vertical_tabs {
            m.tab_height = 0.0;
            m.total_height = m.bar_height;
        }
        m
    }

    fn toolbar_height(&self) -> f32 {
        self.metrics().total_height
    }

    fn tab_height(&self) -> f32 {
        self.metrics().tab_height
    }

    fn window_size_px(&self) -> (f32, f32) {
        self.surface
            .as_ref()
            .map(|surf| {
                let sz = surf.window.inner_size();
                (sz.width.max(1) as f32, sz.height.max(1) as f32)
            })
            .unwrap_or((self.canvas.width.max(1) as f32, self.canvas.height.max(1) as f32))
    }

    /// True when the vertical tab sidebar is currently visible on screen.
    fn sidebar_is_revealed(&self) -> bool {
        if self.fullscreen || !self.settings.vertical_tabs {
            return false;
        }
        match self.settings.vertical_tabs_mode {
            settings::VerticalTabsMode::Expanded | settings::VerticalTabsMode::Collapsed => true,
            settings::VerticalTabsMode::AutoHide => self.sidebar_autohide_open || self.sidebar_autohide_locked,
        }
    }

    /// Width in CSS px reserved on the left by a docked vertical tab sidebar
    /// (`0.0` for horizontal tabs, fullscreen, or `AutoHide`).
    fn sidebar_docked_width_css(&self) -> f32 {
        if self.fullscreen || !self.settings.vertical_tabs || self.settings.vertical_tabs_mode == settings::VerticalTabsMode::AutoHide {
            return 0.0;
        }
        let s = self.scale().max(0.1);
        let (win_w, _) = self.window_size_px();
        chrome::vertical_sidebar_panel_width_css(true, self.settings.vertical_tabs_mode, true, self.metrics(), win_w / s)
    }

    /// Width in device px reserved on the left by a docked vertical tab sidebar.
    fn sidebar_docked_width_px(&self) -> f32 {
        (self.sidebar_docked_width_css() * self.scale()).round()
    }

    /// True when window pixel `(x, y)` lies over browser chrome (top toolbar or
    /// visible vertical tab sidebar).
    fn point_in_chrome(&self, x: f32, y: f32) -> bool {
        y < self.toolbar_height() * self.scale()
            || self.chrome_geo.sidebar_rect.is_some_and(|r| r.contains(x, y))
    }

    /// Keep the active regular tab visible inside the vertical sidebar scroll viewport.
    fn ensure_active_vertical_tab_visible(&mut self) {
        if !self.settings.vertical_tabs || self.pinned {
            return;
        }
        let Some(list_rect) = self.chrome_geo.sidebar_tab_list_rect else { return };
        let s = self.scale().max(0.1);
        let list_h = list_rect.h / s;
        if list_h <= 1.0 {
            return;
        }
        let row_h = self.metrics().sidebar_row_h;
        let step = row_h + 3.0;
        let regular_pos = (0..self.tabs.len())
            .filter(|&i| !self.tab_pinned(i))
            .position(|i| i == self.active);
        let Some(pos) = regular_pos else { return };
        let item_top = 2.0 + pos as f32 * step;
        let item_bot = item_top + row_h;
        if item_top < self.vertical_tab_scroll {
            self.vertical_tab_scroll = item_top.max(0.0);
        } else if item_bot > self.vertical_tab_scroll + list_h {
            self.vertical_tab_scroll = (item_bot - list_h).max(0.0);
        }
    }

    /// Propagate a vertical-tabs enable/mode change to viewport size, layout,
    /// GPU scene, and remote renderers.
    fn apply_vertical_tabs_change(&mut self) {
        self.sidebar_autohide_open = false;
        self.sidebar_autohide_locked = false;
        self.chrome_hover = chrome::ChromeHover::None;
        if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
            gpu.invalidate_scene();
        }
        self.sync_remote_viewport();
        let (w, h) = self.remote_viewport_px();
        let scale = self.scale();
        let text_only_zoom = self.settings.zoom_text_only;
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if i == self.active {
                continue;
            }
            t.layout = None;
            t.layout_dirty = LayoutDirty::Full;
            if let Some(remote) = &t.remote {
                let _ = remote.send(&slop_ipc::BrowserToRenderer::Resize {
                    width_px: w,
                    height_px: h,
                    scale,
                    zoom: t.zoom,
                    text_only_zoom,
                });
            }
        }
        self.ensure_active_vertical_tab_visible();
        self.sync_devtools_viewport();
        self.request_redraw();
    }

    fn toggle_vertical_tabs(&mut self) {
        self.settings.vertical_tabs = !self.settings.vertical_tabs;
        self.settings.save();
        self.apply_vertical_tabs_change();
        self.show_toast(if self.settings.vertical_tabs {
            "Vertikala flikar på (Ctrl+Skift+S)"
        } else {
            "Horisontella flikar"
        });
    }

    fn toggle_vertical_tabs_collapse(&mut self) {
        if !self.settings.vertical_tabs {
            self.settings.vertical_tabs = true;
            self.settings.vertical_tabs_mode = settings::VerticalTabsMode::Collapsed;
        } else {
            self.settings.vertical_tabs_mode = match self.settings.vertical_tabs_mode {
                settings::VerticalTabsMode::Collapsed => settings::VerticalTabsMode::Expanded,
                settings::VerticalTabsMode::Expanded | settings::VerticalTabsMode::AutoHide => settings::VerticalTabsMode::Collapsed,
            };
        }
        self.settings.save();
        self.apply_vertical_tabs_change();
        self.show_toast(match self.settings.vertical_tabs_mode {
            settings::VerticalTabsMode::Collapsed => "Sidopanel ihopfälld (bara ikoner)",
            _ => "Sidopanel utfälld",
        });
    }

    fn toggle_vertical_tabs_autohide(&mut self) {
        if !self.settings.vertical_tabs {
            self.settings.vertical_tabs = true;
            self.settings.vertical_tabs_mode = settings::VerticalTabsMode::AutoHide;
        } else {
            self.settings.vertical_tabs_mode = match self.settings.vertical_tabs_mode {
                settings::VerticalTabsMode::AutoHide => settings::VerticalTabsMode::Expanded,
                _ => settings::VerticalTabsMode::AutoHide,
            };
        }
        self.settings.save();
        self.apply_vertical_tabs_change();
        self.show_toast(match self.settings.vertical_tabs_mode {
            settings::VerticalTabsMode::AutoHide => "Vertikal flikrad: dölj automatiskt (hovra vänsterkant)",
            _ => "Vertikal flikrad fäst",
        });
    }

    fn any_tab_loading(&self) -> bool {
        self.loading || self.tabs.iter().enumerate().any(|(i, t)| i != self.active && t.loading)
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(2)));
        self.request_redraw();
    }

    fn apply_theme_and_density(&mut self) {
        let dark = self.theme().is_dark;
        slop_css::media::set_prefers_dark(dark);
        adblock::set_paused_hosts(&self.settings.adblock_paused);
        self.prepared_sheets = None;
        self.kept_styles = None;
        self.layout_dirty = LayoutDirty::Full;
        for t in &mut self.tabs {
            t.layout_dirty = LayoutDirty::Full;
        }
        if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
            gpu.invalidate_scene();
        }
        // Refresh internal about: pages immediately so their theme updates live.
        if let Some(url) = self.current.clone().filter(|u| u.scheme() == "about") {
            let y = self.scroll_y;
            if let Some(page) = self.internal_page(&url) {
                self.show(page);
                self.scroll_y = y;
            }
        }
        self.request_redraw();
    }

    fn scale(&self) -> f32 {
        self.surface.as_ref().map_or(1.0, |s| s.window.scale_factor() as f32)
    }

    /// Full-page visual zoom factor (`1.0` when text-only zoom is active).
    fn visual_zoom(&self) -> f32 {
        if self.settings.zoom_text_only { 1.0 } else { self.zoom }
    }

    /// Text-only zoom factor (`1.0` when full-page zoom is active).
    fn text_zoom(&self) -> f32 {
        if self.settings.zoom_text_only { self.zoom } else { 1.0 }
    }

    /// Device pixels per CSS pixel on the page: the window's scale times the full-page zoom.
    fn page_scale(&self) -> f32 {
        self.scale() * self.visual_zoom()
    }

    fn set_zoom(&mut self, zoom: f32) {
        let zoom = (zoom * 10.0).round() / 10.0;
        self.zoom = zoom.clamp(0.3, 5.0);
        script::set_device_pixel_ratio(self.page_scale());
        script::set_text_zoom(self.text_zoom());
        self.sync_remote_viewport();
        self.relayout();
    }

    /// Propagate a change to `settings.zoom_text_only` (or default zoom) to the
    /// active tab, background tabs, script runtime, and remote renderers.
    fn apply_zoom_mode_change(&mut self) {
        script::set_device_pixel_ratio(self.page_scale());
        script::set_text_zoom(self.text_zoom());
        self.sync_remote_viewport();
        let (w, h) = self.remote_viewport_px();
        let scale = self.scale();
        let text_only_zoom = self.settings.zoom_text_only;
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if i == self.active {
                continue;
            }
            t.layout = None;
            t.layout_dirty = LayoutDirty::Full;
            if let Some(remote) = &t.remote {
                let _ = remote.send(&slop_ipc::BrowserToRenderer::Resize {
                    width_px: w,
                    height_px: h,
                    scale,
                    zoom: t.zoom,
                    text_only_zoom,
                });
            }
        }
        self.relayout();
    }

    /// Scroll so the element a `#fragment` names is at the top (HTML 7.4.6.3
    /// "Scrolling to a fragment"). Returns false if it is not laid out yet.
    fn scroll_to_fragment(&mut self, fragment: &str) -> bool {
        if let Some(tf) = textfrag::parse_text_fragment(fragment) {
            if let Some(page) = &mut self.page {
                if textfrag::reveal_hidden_matches(&mut page.dom, &tf.text_start) {
                    self.layout_dirty = LayoutDirty::Full;
                    self.kept_styles = None;
                }
            }
            self.find = Some((tf.text_start, 0));
            self.show_find_match();
            return true;
        }
        let (Some(page), Some((_, layout))) = (&self.page, &self.layout) else { return false };
        let id = String::from_utf8_lossy(&slop_url::percent_decode(fragment)).into_owned();
        if id.is_empty() || id.eq_ignore_ascii_case("top") {
            self.scroll_y = 0.0;
            self.request_redraw();
            return true;
        }
        let dom = &page.dom;
        let target = dom
            .descendants(slop_html::Document::ROOT)
            .find(|&n| dom.attribute(n, "id") == Some(id.as_str()))
            .or_else(|| dom.descendants(slop_html::Document::ROOT).find(|&n| dom.element(n).is_some_and(|e| e.is_html("a")) && dom.attribute(n, "name") == Some(id.as_str())));
        let Some(target) = target else { return true };
        // The element's own box, a descendant's, or else the nearest ancestor's.
        let boxed = |n: slop_html::NodeId| layout.boxes.iter().find(|b| b.node == n).map(|b| b.y);
        let y = dom
            .descendants(target)
            .find_map(boxed)
            .or_else(|| std::iter::successors(Some(target), |&n| dom.parent(n)).find_map(boxed))
            .or_else(|| layout.links.iter().find(|l| dom.descendants(target).any(|d| d == l.node)).map(|l| l.y));
        if let Some(y) = y {
            self.scroll_y = y.clamp(0.0, self.max_scroll());
            self.update_hover();
            self.request_redraw();
        }
        true
    }

    /// Matches of the find query among the laid-out text: rectangles in page
    /// coordinates.
    fn find_matches(&mut self) -> Vec<(f32, f32, f32, f32)> {
        let Some((query, _)) = &self.find else { return Vec::new() };
        let Some((_, layout)) = &self.layout else { return Vec::new() };
        let needle: Vec<char> = query.to_lowercase().chars().collect();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for item in layout.page_items() {
            let slop_layout::DisplayItem::Text { x, baseline, text, font, size, .. } = item else { continue };
            let lower: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
            // Lower-casing can change lengths; only map positions when it did not.
            if lower.len() != text.chars().count() || lower.len() < needle.len() {
                continue;
            }
            let chars: Vec<char> = text.chars().collect();
            let renderer = self.fonts.get(*font);
            let m = renderer.font().v_metrics(*size);
            let mut i = 0;
            while i + needle.len() <= lower.len() {
                if lower[i..i + needle.len()] == needle[..] {
                    let before: String = chars[..i].iter().collect();
                    let hit: String = chars[i..i + needle.len()].iter().collect();
                    let start = x + renderer.measure(&before, *size);
                    out.push((start, baseline - m.ascent, renderer.measure(&hit, *size), m.ascent + m.descent));
                    i += needle.len();
                } else {
                    i += 1;
                }
            }
        }
        out
    }

    /// Bring the current find match into view.
    fn show_find_match(&mut self) {
        if self.remote.is_some() {
            self.sync_remote_find();
            self.request_redraw();
            return;
        }
        if let (Some((query, _)), Some(page)) = (&self.find, &mut self.page) {
            if textfrag::reveal_hidden_matches(&mut page.dom, query) {
                self.layout_dirty = LayoutDirty::Full;
                self.kept_styles = None;
            }
        }
        let matches = self.find_matches();
        let Some((_, index)) = &mut self.find else { return };
        if matches.is_empty() {
            return;
        }
        *index %= matches.len();
        let (_, y, _, h) = matches[*index];
        let (_, vh) = self.viewport_css();
        if y < self.scroll_y || y + h > self.scroll_y + vh {
            self.scroll_y = (y - vh / 3.0).clamp(0.0, self.max_scroll());
        }
        self.request_redraw();
    }

    fn sync_remote_find(&mut self) {
        if let Some(remote) = &self.remote {
            let (query, index) = self.find.as_ref().map_or((String::new(), 0), |(q, i)| (q.clone(), *i));
            if query.is_empty() {
                self.remote_find = (0, 0);
            }
            let _ = remote.send(&slop_ipc::BrowserToRenderer::Find { query, index: index as u32 });
        }
    }

    /// The next find match (`back`: the previous one); opens the find
    /// field if it is closed.
    fn find_next(&mut self, back: bool) {
        if self.find.is_none() {
            self.focus = None;
            self.editing = false;
            self.find = Some((String::new(), 0));
            return self.request_redraw();
        }
        let n = if self.remote.is_some() {
            self.remote_find.1.max(1)
        } else {
            self.find_matches().len().max(1)
        };
        if let Some((_, index)) = &mut self.find {
            *index = if back { (*index + n - 1) % n } else { (*index + 1) % n };
        }
        self.show_find_match();
    }

    fn on_find_key(&mut self, event: &KeyEvent) -> bool {
        let shift = self.modifiers.shift_key();
        let Some((query, index)) = &mut self.find else { return false };
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.find = None;
                self.remote_find = (0, 0);
                self.sync_remote_find();
            }
            Key::Named(NamedKey::Enter) => return { self.find_next(shift); true },
            Key::Named(NamedKey::Backspace) => {
                query.pop();
                *index = 0;
                self.show_find_match();
            }
            _ => match &event.text {
                Some(text) if !self.modifiers.control_key() && text.chars().all(|c| !c.is_control()) && !text.is_empty() => {
                    query.push_str(text);
                    *index = 0;
                    self.show_find_match();
                }
                _ => return false,
            },
        }
        self.request_redraw();
        true
    }

    /// The page's editing as the window draws it now: the caret while it is
    /// in its shown phase, and an out-of-process page's selection boxes.
    fn edit_overlay(&mut self) -> gpu_view::EditOverlay {
        // (A renderer's frame shows the page at the renderer's scroll, which
        // may be behind or ahead of the window's: the boxes go with the frame.)
        let edit = match &self.remote {
            Some(remote) => remote.surface.lock().ok().map(|s| {
                let (nav, mut e) = s.edit.clone();
                let dy = self.scroll_y - s.scroll_y;
                if let Some(c) = &mut e.caret {
                    c[1] += dy;
                }
                for r in &mut e.rects {
                    r[1] += dy;
                }
                (nav, e)
            }),
            None => Some(self.page_edit.clone()),
        };
        let Some((_, edit)) = edit.filter(|(nav, _)| *nav == self.navigation) else { return gpu_view::EditOverlay::default() };
        let since = self.caret_since.elapsed();
        self.caret_phase = since.as_millis() / caret::BLINK.as_millis();
        let caret = edit.caret.filter(|_| edit.editing && self.selection.is_none() && caret::caret_shown(since)).map(|c| (c, edit.color));
        let selection = if self.remote.is_some() { edit.rects.iter().map(|r| (r[0], r[1], r[2], r[3])).collect() } else { Vec::new() };
        gpu_view::EditOverlay { caret, selection }
    }

    fn request_redraw(&self) {
        self.full_redraw.set(true);
        if let Some(s) = &self.surface {
            s.window.request_redraw();
        }
    }

    /// New pictures for videos. When nothing else changed, the next paint
    /// repaints only where they show.
    /// Deliver decoded video frames from `VideoSlot`. On the GPU path, raw
    /// YUV 4:2:0 planes are uploaded directly to 3 in-place `R8` GPU textures
    /// (bypassing CPU YUV→RGBA conversion and keeping `CachedPageScene` warm).
    fn show_video_frames(&mut self, frames: Vec<(slop_html::NodeId, Option<media::VideoPicture>)>) {
        let Some(page) = &mut self.page else { return };
        if frames.is_empty() {
            return;
        }
        let is_gpu = matches!(&self.surface, Some(Surface { presenter: Presenter::Gpu(_), .. }));
        for (node, frame) in frames {
            let Some(frame) = frame else {
                page.images.remove(&node);
                self.scaled.forget_node(node);
                if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                    gpu.forget_node(node);
                }
                self.layout_dirty = LayoutDirty::Full;
                self.kept_styles = None;
                self.full_redraw.set(true);
                continue;
            };
            let size = frame.size();
            if page.images.get(&node).is_none_or(|p| (p.image.width, p.image.height) != size) {
                self.layout_dirty = LayoutDirty::Full;
                self.kept_styles = None;
                self.full_redraw.set(true);
            }
            self.scaled.forget_node(node);
            match frame {
                media::VideoPicture::Yuv420(yuv) if is_gpu => {
                    if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                        let _ = gpu.upload_video_yuv420(node, yuv.width, yuv.height, &yuv.y, yuv.y_stride, &yuv.u, &yuv.v, yuv.uv_stride);
                    }
                    page.images.insert(node, Picture::from_yuv(yuv));
                }
                media::VideoPicture::Nv12(nv12) if is_gpu => {
                    if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                        let _ = gpu.upload_video_nv12(node, nv12.width, nv12.height, &nv12.y, nv12.y_stride, &nv12.uv, nv12.uv_stride);
                    }
                    page.images.insert(node, Picture::from_nv12(nv12));
                }
                other => {
                    if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                        gpu.forget_node(node);
                    }
                    page.images.insert(node, Picture::from_image(other.to_image()));
                }
            }
            if !self.background {
                self.video_damage.push(node);
                if self.fullscreen && self.fullscreen_node.is_some() {
                    self.full_redraw.set(true);
                }
            }
        }
        if !self.background
            && let Some(s) = &self.surface
        {
            s.window.request_redraw();
        }
    }

    fn show_frames(&mut self, frames: Vec<(slop_html::NodeId, Picture)>) {
        let Some(page) = &mut self.page else { return };
        if frames.is_empty() {
            return;
        }
        for (node, picture) in frames {
            let size = (picture.image.width, picture.image.height);
            // A new size (the first frame after the poster) changes the layout.
            if page.images.get(&node).is_none_or(|p| (p.image.width, p.image.height) != size) {
                self.layout_dirty = LayoutDirty::Full;
                self.kept_styles = None;
                self.full_redraw.set(true);
            }
            self.scaled.forget_node(node);
            if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                let updated_in_place = if let Some(ext) = picture.external.clone() {
                    gpu.set_node_external_texture(node, ext).unwrap_or(false)
                } else {
                    picture.vector.is_none()
                        && !picture.image.rgba.is_empty()
                        && gpu.update_node_rgba(node, picture.image.width, picture.image.height, &picture.image.rgba).unwrap_or(false)
                };
                if !updated_in_place && picture.external.is_none() {
                    gpu.forget_node(node);
                }
            }
            page.images.insert(node, picture);
            if !self.background {
                self.video_damage.push(node);
                if self.fullscreen && self.fullscreen_node.is_some() {
                    self.full_redraw.set(true);
                }
            }
        }
        if !self.background
            && let Some(s) = &self.surface
        {
            s.window.request_redraw();
        }
    }

    /// Exchange the shown tab's state with `tabs[i]`.
    fn swap_tab(&mut self, i: usize) {
        let mut t = std::mem::take(&mut self.tabs[i]);
        macro_rules! swap {
            ($($f:ident),*) => { $(std::mem::swap(&mut self.$f, &mut t.$f);)* };
        }
        swap!(fonts, page, loading, current, history, forward, scroll_memory, page_back, page_forward, pending_scroll, zoom, pending_fragment, find, navigation, page_events, live, scaled, layout, layout_dirty, scroll_y, address, editing, edit, hovered, focus, console, load_info, session, pinned, audible, muted, favicon, prev_scroll_y, zapped_nodes, reader_origin, bfcache, container, remote, remote_nav, remote_title, remote_hover_url, remote_doc_height, remote_bg, remote_find, remote_a11y, committed_origin, pending_window_id, pending_opener_id, download_timestamps, https_only);
        self.tabs[i] = t;
    }

    /// This tab's title, with the shown tab's state still in `self`.
    fn tab_title(&self, i: usize) -> String {
        if i != self.active {
            // A restored or hibernated tab not loaded yet: the title its page had.
            let t = &self.tabs[i];
            if t.hibernated {
                let base = t.hibernated_title.clone()
                    .or_else(|| t.current.as_ref().and_then(|u| self.visits.title(&u.to_string()).map(str::to_string)))
                    .unwrap_or_else(|| t.title());
                return format!("💤 {base}");
            }
            if let (None, None, Some(url)) = (&t.page, &t.remote_title, &t.current) {
                if let Some(title) = self.visits.title(&url.to_string()) {
                    return title.to_string();
                }
            }
            return self.tabs[i].title();
        }
        let base = Tab { page: None, current: self.current.clone(), remote_title: self.remote_title.clone(), ..Tab::default() }.title_with(self.page.as_ref());
        format!("{}{base}", self.container.badge())
    }

    fn switch_to(&mut self, i: usize) {
        self.switch_to_inner(i, true);
    }

    fn switch_tab_for_key(&mut self, key: tab_mru::TabSwitchKey) {
        if let Some((next, commit)) = self.tab_mru.next_tab_for_key(key, self.settings.ctrl_tab_mru, self.tabs.len(), self.active) {
            self.switch_to_inner(next, commit);
        }
    }

    fn switch_to_inner(&mut self, i: usize, commit_mru: bool) {
        if i >= self.tabs.len() {
            return;
        }
        if i == self.active {
            if commit_mru {
                self.tab_mru.activate(i, self.tabs.len());
            }
            return;
        }
        if self.fullscreen {
            self.set_fullscreen(false, None);
        }
        self.swap_tab(self.active);
        if let Some(prev) = self.tabs.get_mut(self.active) {
            prev.last_active = Some(Instant::now());
        }
        self.active = i;
        if commit_mru {
            self.tab_mru.activate(i, self.tabs.len());
        }
        if let Some(next) = self.tabs.get_mut(i) {
            next.hibernated = false;
            next.hibernated_title = None;
            next.last_active = Some(Instant::now());
        }
        self.swap_tab(i);
        script::set_device_pixel_ratio(self.page_scale());
        script::set_text_zoom(self.text_zoom());
        self.sync_remote_viewport();
        self.smooth_scroll.cancel();
        self.tab_click.cancel();
        // Opportunistically hibernate long-idle background tabs.
        let _ = self.hibernate_inactive_tabs(hibernation::DEFAULT_IDLE_TIMEOUT, false);
        self.selection = None;
        self.press = None;
        self.element_scroll.clear();
        self.typed = None;
        self.frame_focus = None;
        self.js_dialog = None;
        if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
            gpu.invalidate_scene();
        }
        // A restored tab loads its page the first time it is shown.
        if let (None, None, false, Some(url)) = (&self.page, &self.remote, self.loading, self.current.clone()) {
            self.navigate(url, false);
        }
        self.sync_devtools_viewport();
        self.ensure_active_vertical_tab_visible();
        if self.devtools.open {
            self.devtools.on_navigation();
            self.devtools_refresh_all();
        }
        self.save_session();
        let title = self.tab_title(i);
        self.set_title(&title);
        self.update_hover();
        self.request_redraw();
    }

    /// Open a tab, showing it now or loading it in the background.
    /// A new empty tab (Ctrl+T) goes last; one opened from a link goes right
    /// after the tabs already opened from this one, next to it.
    fn open_tab(&mut self, url: Option<Url>, show: bool) {
        let i = match url {
            None => self.tabs.len(),
            Some(_) => {
                let mut at = self.active + 1;
                while at < self.tabs.len() && self.tabs[at].opener == Some(self.navigation) {
                    at += 1;
                }
                at
            }
        };
        let mut tab = Tab::new();
        tab.zoom = self.settings.zoom as f32 / 100.0;
        tab.opener = url.is_some().then_some(self.navigation);
        self.tabs.insert(i, tab);
        self.tab_mru.on_insert(i, self.tabs.len());
        if show {
            self.switch_to(i);
            match url {
                Some(u) => self.navigate(u, false),
                None => self.show_new_tab(),
            }
        } else if let Some(u) = url {
            self.in_tab(i, |app| app.navigate(u, false));
        }
        self.request_redraw();
    }

    /// Write the open tabs to the profile, to restore at the next start.
    /// A window opened with a URL on the command line is a one-off: it
    /// neither restores nor saves the session.
    fn save_session(&self) {
        // In a background tab's event the tabs are swapped around: its
        // caller saves once they are back in place.
        if !self.keep_session || self.background {
            return;
        }
        let tabs = (0..self.tabs.len())
            .filter_map(|i| {
                let (history, current, forward, pinned, ho) = if i == self.active {
                    (&self.history, &self.current, &self.forward, self.pinned, &self.https_only)
                } else {
                    (&self.tabs[i].history, &self.tabs[i].current, &self.tabs[i].forward, self.tabs[i].pinned, &self.tabs[i].https_only)
                };
                let list = |l: &[Url]| l.iter().map(Url::to_string).collect();
                let saved_current = match current.as_ref() {
                    Some(u) if u.without_fragment().to_string() == HTTPS_ONLY => {
                        ho.active_interstitial().map(|p| p.http_url.to_string()).unwrap_or_else(|| u.to_string())
                    }
                    Some(u) => u.to_string(),
                    None => return None,
                };
                Some(profile::SavedTab { back: list(history), current: saved_current, forward: list(forward), pinned })
            })
            .collect();
        profile::Session { tabs, active: self.active }.save();
    }

    /// Open the tabs saved last time, without loading them: each loads
    /// when it is first shown. Returns false if there was nothing to restore.
    fn restore_session(&mut self) -> bool {
        let Some(session) = profile::Session::load() else { return false };
        let urls = |l: &[String]| l.iter().filter_map(|u| Url::parse(u).ok()).collect::<Vec<_>>();
        self.tabs.clear();
        for saved in &session.tabs {
            let Ok(current) = Url::parse(&saved.current) else { continue };
            let mut tab = Tab::new();
            tab.address = shown_address(&current);
            if current.scheme() == "about" {
                tab.favicon = icons::app_icon_image();
            }
            tab.current = Some(current);
            tab.history = urls(&saved.back);
            tab.forward = urls(&saved.forward);
            tab.pinned = saved.pinned;
            self.tabs.push(tab);
        }
        if self.tabs.is_empty() {
            self.tabs.push(Tab::new());
            self.tab_mru.reset(1, 0);
            return false;
        }
        // Tab 0's (empty) state is in `self`: swap it in, then show the saved active one.
        self.active = 0;
        self.swap_tab(0);
        let active = session.active.min(self.tabs.len() - 1);
        self.tab_mru.reset(self.tabs.len(), active);
        if active == 0 {
            if let Some(url) = self.current.clone() {
                self.navigate(url, false);
            }
        } else {
            self.switch_to(active);
        }
        true
    }

    /// The new tab page, with the keyboard in the address field.
    fn show_new_tab(&mut self) {
        self.navigate(Url::parse(NEW_TAB).unwrap(), false);
        self.begin_editing();
    }

    /// The shown page's address if it can be bookmarked (a web page).
    fn bookmarkable(&self) -> Option<String> {
        let url = self.current.as_ref()?.to_string();
        (url.starts_with("http://") || url.starts_with("https://")).then_some(url)
    }

    /// Ctrl+D or the star: bookmark the page, or remove its bookmark.
    fn toggle_bookmark(&mut self) {
        let Some(url) = self.bookmarkable() else { return };
        let title = self
            .page
            .as_ref()
            .and_then(|p| p.title.clone())
            .or_else(|| self.remote_title.clone())
            .unwrap_or_default();
        let added = self.bookmarks.toggle(&url, &title);
        self.show_toast(if added { "Bokmärke sparat" } else { "Bokmärke borttaget" });
    }

    /// Export all bookmarks as a Netscape HTML file (`bookmarks.html`) in the downloads folder.
    fn export_bookmarks_html(&mut self) {
        let html = self.bookmarks.export_netscape_html();
        let bytes = html.as_bytes();
        let dir = self.settings.downloads();
        let name = "bookmarks.html".to_string();
        let url = Url::parse(BOOKMARKS).unwrap();
        let result = downloads::save_with_source(&dir, &name, bytes, Some(BOOKMARKS), None)
            .map(|p| (p, bytes.len() as u64))
            .map_err(|e| e.to_string());
        match result {
            Ok((saved_path, size)) => {
                let count = self.bookmarks.all().len();
                let saved_name = saved_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("bookmarks.html")
                    .to_string();
                self.bookmarks_notice = Some(format!(
                    "Exporterade {count} bokmärken till {}.",
                    saved_path.display()
                ));
                self.downloaded(0, 0, url, saved_name.clone(), Ok((saved_path, size)));
                self.show_toast(format!("Bokmärken exporterade: {saved_name}"));
            }
            Err(e) => {
                self.bookmarks_notice = Some(format!("Kunde inte exportera bokmärken: {e}"));
                self.show_toast("Export misslyckades");
            }
        }
    }

    /// Finish importing bookmarks from the file chosen in the native dialog.
    fn handle_bookmarks_import_file(&mut self, picked: Result<Option<PathBuf>, String>) {
        match picked {
            Ok(Some(path)) => match self.bookmarks.import_netscape_file(&path) {
                Ok(summary) => {
                    let msg = match (summary.added, summary.skipped) {
                        (a, 0) if a > 0 => format!("Importerade {a} bokmärken."),
                        (a, s) if a > 0 => format!("Importerade {a} bokmärken ({s} fanns redan)."),
                        (0, s) if s > 0 => format!("Inga nya bokmärken — alla {s} fanns redan."),
                        _ => "Hittade inga webbokmärken (http/https) i filen.".into(),
                    };
                    self.bookmarks_notice = Some(msg.clone());
                    self.show_toast(msg);
                }
                Err(e) => {
                    self.bookmarks_notice = Some(format!("Kunde inte läsa filen: {e}"));
                    self.show_toast("Import misslyckades");
                }
            },
            Ok(None) => return,
            Err(msg) => {
                self.bookmarks_notice = Some(msg);
            }
        }
        if let Some(cur) = self.current.clone().filter(|u| matches!(u.to_string().as_str(), BOOKMARKS | NEW_TAB)) {
            let y = self.scroll_y;
            if let Some(page) = self.internal_page(&cur) {
                self.show(page);
                self.scroll_y = y;
            }
        }
        self.request_redraw();
    }

    /// Ctrl+P: export the current page as an A4 PDF in the downloads folder.
    fn save_page_as_pdf(&mut self) {
        let title = self
            .page
            .as_ref()
            .and_then(|p| p.title.clone())
            .or_else(|| self.remote_title.clone());
        let url = self
            .current
            .clone()
            .unwrap_or_else(|| Url::parse("about:blank").unwrap());
        let name = pdf::pdf_filename(title.as_deref(), Some(&url));
        let dir = self.settings.downloads();
        if let Some(remote) = &self.remote {
            let proxy = self.proxy.clone();
            let url_clone = url.clone();
            let name_clone = name.clone();
            let id = debug_server::register_inspect_with(Box::new(move |ct, body| {
                let result = if ct == "application/pdf" && body.starts_with(b"%PDF-") {
                    downloads::save_with_source(&dir, &name_clone, &body, Some(&url_clone.to_string()), None)
                        .map(|p| (p, body.len() as u64))
                        .map_err(|e| e.to_string())
                } else {
                    Err(String::from_utf8_lossy(&body).trim().to_string())
                };
                let _ = proxy.send_event(UserEvent::Downloaded {
                    navigation: 0,
                    id: 0,
                    url: url_clone,
                    name: name_clone,
                    result,
                });
            }));
            if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "pdf".into() }).is_ok() {
                self.show_toast("Sparar PDF…");
            } else {
                debug_server::complete_inspect(id, "text/plain".into(), b"renderer disconnected".to_vec());
            }
            return;
        }
        let Some(page) = &self.page else { return };
        let bytes = pdf::render_page_to_pdf(page, &mut self.fonts);
        let result = downloads::save_with_source(&dir, &name, &bytes, Some(&url.to_string()), None)
            .map(|p| (p, bytes.len() as u64))
            .map_err(|e| e.to_string());
        let ok = result.is_ok();
        self.downloaded(0, 0, url, name.clone(), result);
        if ok {
            self.show_toast(format!("PDF sparad: {name}"));
        }
    }

    /// The image under the mouse pointer, by its address.
    fn image_under_cursor(&self) -> Option<Url> {
        let page = self.page.as_ref()?;
        let node = self.element_under_cursor()?;
        page.dom.element(node).filter(|e| e.is_html("img"))?;
        page.base.join(&image_source(&page.dom, node)?).ok()
    }

    fn tab_pinned(&self, i: usize) -> bool {
        if i == self.active { self.pinned } else { self.tabs.get(i).is_some_and(|t| t.pinned) }
    }

    fn toggle_pin_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        if i == self.active {
            self.pinned = !self.pinned;
        } else {
            self.tabs[i].pinned = !self.tabs[i].pinned;
        }
        let now_pinned = self.tab_pinned(i);
        self.save_session();
        self.show_toast(if now_pinned { "Flik fäst" } else { "Flik lossad" });
    }

    fn tab_url(&self, i: usize) -> Option<Url> {
        if i == self.active { self.current.clone() } else { self.tabs.get(i).and_then(|t| t.current.clone()) }
    }

    fn tab_muted(&self, i: usize) -> bool {
        if i == self.active { self.muted } else { self.tabs.get(i).is_some_and(|t| t.muted) }
    }

    fn tab_container(&self, i: usize) -> containers::ContainerId {
        if i == self.active { self.container } else { self.tabs.get(i).map_or(containers::ContainerId::Default, |t| t.container) }
    }

    pub(crate) fn duplicate_analysis(&self) -> tab_duplicates::DuplicateAnalysis {
        let urls: Vec<Option<String>> = (0..self.tabs.len()).map(|i| self.tab_url(i).map(|u| u.to_string())).collect();
        let slots: Vec<tab_duplicates::TabSlot<'_>> = (0..self.tabs.len())
            .map(|i| tab_duplicates::TabSlot {
                url: urls[i].as_deref(),
                pinned: self.tab_pinned(i),
                container: self.tab_container(i),
            })
            .collect();
        tab_duplicates::analyze(&slots, self.active)
    }

    fn previewing_close_duplicates(&self) -> bool {
        if let Some(m) = &self.menu {
            if let Some(row) = self.menu_hover {
                if matches!(m.commands.get(row), Some(menu::Command::CloseDuplicateTabs(_))) {
                    return true;
                }
            }
        }
        if let Some(p) = &self.palette {
            let row = p.hover.unwrap_or(p.selected);
            if matches!(p.chosen_action(row), Some(power::PaletteAction::Command(menu::Command::CloseDuplicateTabs(_)))) {
                return true;
            }
        }
        false
    }

    /// Unload a background tab's DOM/layout/fonts/renderer to free RAM while
    /// preserving title, favicon, scroll position, history, and form drafts.
    fn hibernate_tab(&mut self, i: usize, manual: bool) -> bool {
        if i >= self.tabs.len() {
            return false;
        }
        let now = Instant::now();
        let status = {
            let t = &self.tabs[i];
            hibernation::TabStatus {
                is_active: i == self.active,
                is_pinned: t.pinned,
                is_audible: t.audible,
                is_hibernated: t.hibernated,
                has_loaded_content: t.page.is_some() || t.remote.is_some(),
                is_http: t.current.as_ref().is_some_and(|u| matches!(u.scheme(), "http" | "https")),
                last_active: t.last_active,
            }
        };
        if !hibernation::is_eligible(&status, now, hibernation::DEFAULT_IDLE_TIMEOUT, manual) {
            return false;
        }
        let title = self.tab_title(i);
        let t = &mut self.tabs[i];
        if let Some(page) = &t.page {
            drafts::save_dom_drafts(&page.url, &page.dom);
        }
        t.hibernated_title = Some(title);
        t.pending_scroll = Some(t.scroll_y);
        t.page = None;
        t.layout = None;
        t.scaled.clear();
        t.fonts = FontLibrary::new();
        t.bfcache.clear();
        t.remote = None;
        t.page_events = None;
        t.loading = false;
        t.live = false;
        t.hibernated = true;
        true
    }

    /// Hibernate all eligible inactive background tabs. Returns how many were hibernated.
    fn hibernate_inactive_tabs(&mut self, idle_timeout: Duration, manual: bool) -> usize {
        let now = Instant::now();
        let mut count = 0usize;
        for i in 0..self.tabs.len() {
            let eligible = {
                let t = &self.tabs[i];
                hibernation::is_eligible(
                    &hibernation::TabStatus {
                        is_active: i == self.active,
                        is_pinned: t.pinned,
                        is_audible: t.audible,
                        is_hibernated: t.hibernated,
                        has_loaded_content: t.page.is_some() || t.remote.is_some(),
                        is_http: t.current.as_ref().is_some_and(|u| matches!(u.scheme(), "http" | "https")),
                        last_active: t.last_active,
                    },
                    now,
                    idle_timeout,
                    manual,
                )
            };
            if eligible && self.hibernate_tab(i, manual) {
                count += 1;
            }
        }
        count
    }

    fn toggle_mute_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        let muted = if i == self.active {
            self.muted = !self.muted;
            if let Some(events) = &self.page_events {
                let _ = events.send(PageEvent::SetMuted(self.muted));
            }
            if let Some(remote) = &self.remote {
                let _ = remote.send(&slop_ipc::BrowserToRenderer::SetMuted { muted: self.muted });
            }
            self.muted
        } else {
            let t = &mut self.tabs[i];
            t.muted = !t.muted;
            if let Some(events) = &t.page_events {
                let _ = events.send(PageEvent::SetMuted(t.muted));
            }
            if let Some(remote) = &t.remote {
                let _ = remote.send(&slop_ipc::BrowserToRenderer::SetMuted { muted: t.muted });
            }
            t.muted
        };
        self.show_toast(if muted { "Ljud avstängt i flik" } else { "Ljud påslaget i flik" });
        self.request_redraw();
    }

    fn set_fullscreen(&mut self, on: bool, node: Option<slop_html::NodeId>) {
        let was_fs = self.fullscreen;
        let had_node = self.fullscreen_node.is_some();
        self.fullscreen = on;
        self.fullscreen_node = if on { node } else { None };
        self.fullscreen_fit = None;
        self.fullscreen_change = self.remote.as_ref().map(|_| Instant::now());
        if on {
            self.remote_player = None;
            self.last_player_frame = None;
        }
        if let Some(s) = &self.surface {
            let mode = on.then_some(winit::window::Fullscreen::Borderless(None));
            s.window.set_fullscreen(mode);
        }
        if !on && (had_node || was_fs) {
            if let (true, Some(events)) = (self.live, &self.page_events) {
                let _ = events.send(PageEvent::FullscreenExited);
            }
            if let Some(remote) = &self.remote {
                let _ = remote.send(&slop_ipc::BrowserToRenderer::FullscreenExited);
            }
        }
        if on && !was_fs {
            self.show_toast("Tryck på Esc eller F11 för att lämna helskärm");
        }
        // The native size change is asynchronous. Sending the old size
        // without the toolbar first triggers a redundant viewport layout.
        // Fall back if e.g. a maximized window receives no resize event.
        self.fullscreen_sync = self.remote.as_ref().map(|_| Instant::now() + Duration::from_millis(80));
        self.layout_dirty = LayoutDirty::Full;
        if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
            gpu.invalidate_scene();
        }
        self.request_redraw();
    }

    /// If a `<video>` (or an element containing one) is in fullscreen, return its latest frame.
    fn fullscreen_video_image(&self) -> Option<slop_image::Image> {
        if !self.fullscreen {
            return None;
        }
        let node = self.fullscreen_node?;
        let page = self.page.as_ref()?;
        if let Some(pic) = page.images.get(&node) {
            return Some((*pic.image).clone());
        }
        // Container element wrapping a `<video>` (e.g. YouTube/video player wrapper).
        for desc in page.dom.descendants(node) {
            if page.dom.element(desc).is_some_and(|e| e.is_html("video")) {
                if let Some(pic) = page.images.get(&desc) {
                    return Some((*pic.image).clone());
                }
            }
        }
        None
    }

    fn tab_menu_info(&self, i: usize) -> menu::TabMenuInfo {
        let closable_duplicates = self.duplicate_analysis().closable_count();
        let same_domain = self.tab_url(i).and_then(|u| u.host().map(|h| h.to_ascii_lowercase())).and_then(|host| {
            let count = (0..self.tabs.len())
                .filter(|&idx| !self.tab_pinned(idx) && self.tab_url(idx).and_then(|u| u.host().map(|h| h.to_ascii_lowercase())).as_deref() == Some(host.as_str()))
                .count();
            (count >= 2).then_some((host, count))
        });
        menu::TabMenuInfo {
            tab: i,
            pinned: self.tab_pinned(i),
            muted: self.tab_muted(i),
            count: self.tabs.len(),
            has_closed: !self.closed.is_empty(),
            closable_duplicates,
            same_domain,
            vertical_tabs: self.settings.vertical_tabs,
        }
    }

    fn duplicate_tab(&mut self, i: usize) {
        let (url, scroll) = if i == self.active {
            (self.current.clone(), self.scroll_y)
        } else {
            (self.tabs.get(i).and_then(|t| t.current.clone()), self.tabs.get(i).map_or(0.0, |t| t.scroll_y))
        };
        self.open_tab(url, true);
        if scroll > 1.0 {
            self.pending_scroll = Some(scroll);
        }
    }

    fn close_other_tabs(&mut self, keep: usize) {
        if keep >= self.tabs.len() || self.tabs.len() <= 1 {
            return;
        }
        if keep != self.active {
            self.switch_to(keep);
        }
        // Close tabs after `self.active`, then before it (leaving pinned tabs untouched).
        for idx in (0..self.tabs.len()).rev() {
            if idx != self.active && !self.tab_pinned(idx) {
                self.close_tab(idx);
            }
        }
    }

    fn close_tabs_left(&mut self, from: usize) {
        if from == 0 || from >= self.tabs.len() {
            return;
        }
        for idx in (0..from).rev() {
            if !self.tab_pinned(idx) {
                self.close_tab(idx);
            }
        }
    }

    fn close_tabs_right(&mut self, from: usize) {
        if from + 1 >= self.tabs.len() {
            return;
        }
        for idx in (from + 1..self.tabs.len()).rev() {
            if !self.tab_pinned(idx) {
                self.close_tab(idx);
            }
        }
    }

    fn close_same_domain_tabs(&mut self, from: usize) {
        let Some(host) = self.tab_url(from).and_then(|u| u.host().map(|h| h.to_ascii_lowercase())) else { return };
        let targets: Vec<usize> = (0..self.tabs.len())
            .filter(|&idx| !self.tab_pinned(idx) && self.tab_url(idx).and_then(|u| u.host().map(|h| h.to_ascii_lowercase())).as_deref() == Some(host.as_str()))
            .collect();
        let count = targets.len();
        for idx in targets.into_iter().rev() {
            self.close_tab(idx);
        }
        if count > 0 {
            self.show_toast(format!("Stängde {count} flikar från {host}"));
        }
    }

    fn close_duplicate_tabs(&mut self) {
        let to_close = self.duplicate_analysis().closable_indices;
        let count = to_close.len();
        for idx in to_close.into_iter().rev() {
            self.close_tab(idx);
        }
        if count == 0 {
            self.show_toast("Inga dubblettflikar att stänga");
        } else if count == 1 {
            self.show_toast("Stängde 1 dubblettflik");
        } else {
            self.show_toast(format!("Stängde {count} dubblettflikar"));
        }
    }

    fn sort_tabs_by_domain(&mut self) {
        if self.tabs.len() <= 1 {
            return;
        }
        let old_active = self.active;
        self.swap_tab(old_active);
        let mut indexed: Vec<(usize, Tab)> = self.tabs.drain(..).enumerate().collect();
        indexed.sort_by(|(ia, a), (ib, b)| {
            match (a.pinned, b.pinned) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                (true, true) => ia.cmp(ib),
                (false, false) => {
                    let key = |t: &Tab| {
                        let host = t.current.as_ref().and_then(|u| u.host()).unwrap_or("~").to_ascii_lowercase();
                        let title = t.title().to_ascii_lowercase();
                        (host, title)
                    };
                    key(a).cmp(&key(b)).then_with(|| ia.cmp(ib))
                }
            }
        });
        let new_active = indexed.iter().position(|(orig, _)| *orig == old_active).unwrap_or(0);
        let mut old_to_new = vec![0usize; indexed.len()];
        for (new_idx, (orig, _)) in indexed.iter().enumerate() {
            old_to_new[*orig] = new_idx;
        }
        self.tabs = indexed.into_iter().map(|(_, t)| t).collect();
        self.active = new_active;
        self.tab_mru.on_remap(&old_to_new, self.tabs.len());
        self.swap_tab(new_active);
        self.save_session();
        self.request_redraw();
        self.show_toast("Flikar sorterade efter domän");
    }

    fn copy_clean_current_url(&mut self) {
        let Some(url) = self.current.clone() else { return };
        let (clean, removed) = power::strip_tracking_params(&url);
        let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(clean.to_string()));
        if removed == 0 {
            self.show_toast("Adress kopierad");
        } else if removed == 1 {
            self.show_toast("Ren adress kopierad (1 spårningsparameter borttagen)");
        } else {
            self.show_toast(format!("Ren adress kopierad ({removed} spårningsparametrar borttagna)"));
        }
    }

    fn copy_page_markdown(&mut self) {
        let Some(url) = self.current.clone() else { return };
        let (clean, _) = power::strip_tracking_params(&url);
        let title = self.tab_title(self.active);
        let md = power::markdown_link(&title, &clean);
        let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(md));
        self.show_toast("Sida kopierad som Markdown");
    }

    fn copy_all_tabs_markdown(&mut self) {
        let mut lines = Vec::new();
        for i in 0..self.tabs.len() {
            if let Some(url) = self.tab_url(i) {
                if matches!(url.scheme(), "http" | "https") {
                    let (clean, _) = power::strip_tracking_params(&url);
                    lines.push(format!("- {}", power::markdown_link(&self.tab_title(i), &clean)));
                }
            }
        }
        if lines.is_empty() {
            self.show_toast("Inga webbsidor att kopiera");
            return;
        }
        let n = lines.len();
        let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(lines.join("\n")));
        self.show_toast(format!("Kopierade {n} flikar som Markdown"));
    }

    /// Ctrl+Shift+D: save all open web tabs into a dated bookmark folder.
    fn bookmark_all_tabs(&mut self) -> String {
        let mut open = Vec::new();
        for i in 0..self.tabs.len() {
            if let Some(url) = self.tab_url(i) {
                if matches!(url.scheme(), "http" | "https") {
                    open.push((url.to_string(), self.tab_title(i)));
                }
            }
        }
        let Some(summary) = self.bookmarks.bookmark_tabs_in_dated_folder(&open) else {
            let msg = "Inga webbsidor att bokmärka".to_string();
            self.show_toast(&msg);
            return msg;
        };
        let msg = if summary.skipped_duplicates > 0 {
            format!(
                "Bokmärkte {} flikar i ”{}” ({} dubbletter hoppades över)",
                summary.saved, summary.folder, summary.skipped_duplicates
            )
        } else {
            format!("Bokmärkte {} flikar i ”{}”", summary.saved, summary.folder)
        };
        self.bookmarks_notice = Some(msg.clone());
        self.show_toast(&msg);
        if let Some(cur) = self.current.clone().filter(|u| matches!(u.to_string().as_str(), BOOKMARKS | NEW_TAB)) {
            let y = self.scroll_y;
            if let Some(page) = self.internal_page(&cur) {
                self.show(page);
                self.scroll_y = y;
            }
        }
        self.request_redraw();
        msg
    }

    fn go_up_one_level(&mut self) {
        let Some(cur) = self.current.clone() else { return };
        if let Some(parent) = power::url_up_one_level(&cur) {
            self.navigate(parent, true);
        } else {
            self.show_toast("Redan på domänens rot");
        }
    }

    fn toggle_active_tab_scroll(&mut self) {
        let max = self.max_scroll();
        match self.smooth_scroll.toggle_active_tab_scroll(self.scroll_y, max, &mut self.prev_scroll_y, Instant::now()) {
            smooth_scroll::ActiveTabScrollOutcome::ScrolledToTop(y) => {
                self.scroll_document_to_y(y);
                self.show_toast("Scrollade till toppen (klicka igen för att återgå)");
            }
            smooth_scroll::ActiveTabScrollOutcome::Restored(y) => {
                self.scroll_document_to_y(y);
                self.show_toast("Återgick till scrollposition");
            }
            smooth_scroll::ActiveTabScrollOutcome::NoOp => {}
        }
    }

    fn toggle_reader_mode(&mut self) {
        if let Some(orig) = self.reader_origin.take() {
            self.suppress_auto_reader = true;
            self.navigate(orig, false);
            self.show_toast("Lämnade läsläge");
            return;
        }
        let article = if let Some(page) = &self.page {
            reader::extract(&page.dom, &page.url, &page.base)
        } else if let Some(url) = self.current.clone().filter(|u| matches!(u.scheme(), "http" | "https")) {
            // In multiprocess mode the page DOM lives in the sandboxed renderer;
            // re-read the HTML through our warm HTTP cache to extract the article.
            self.client.get(&url).ok().and_then(|resp| {
                let text = String::from_utf8_lossy(&resp.body);
                let dom = slop_html::parse(&text);
                reader::extract(&dom, &resp.url, &resp.url)
            })
        } else {
            None
        };
        let Some(article) = article else {
            self.show_toast("Kunde inte hitta någon artikeltext på sidan");
            return;
        };
        let orig_url = article.url.clone();
        let html = reader::render_html(&article, self.theme().is_dark);
        self.remote = None;
        self.remote_title = None;
        self.remote_hover_url = None;
        self.show(Page::from_html(orig_url.clone(), &html));
        self.current = Some(orig_url.clone());
        self.address = orig_url.to_string();
        self.reader_origin = Some(orig_url);
        self.show_toast("Läsläge aktiverat (F8 för att stänga)");
    }

    fn toggle_pip(&mut self) {
        if self.pip.take().is_some() {
            self.pip_geo = None;
            self.show_toast("Bild-i-bild stängd");
            self.request_redraw();
            return;
        }
        // Find a `<video>` node on the active page first, else any background tab.
        let find_video = |page: &Page| -> Option<slop_html::NodeId> {
            (0..page.dom.nodes.len()).find(|&id| page.dom.element(id).is_some_and(|e| e.is_html("video")))
        };
        if let Some(node) = self.page.as_ref().and_then(find_video) {
            self.pip = Some(pip::PipState { tab: self.active, node });
            self.show_toast("Bild-i-bild aktiverad (Alt+P för att stänga)");
            self.request_redraw();
            return;
        }
        for (i, t) in self.tabs.iter().enumerate() {
            if i == self.active {
                continue;
            }
            if let Some(node) = t.page.as_ref().and_then(find_video) {
                self.pip = Some(pip::PipState { tab: i, node });
                self.show_toast("Bild-i-bild aktiverad (Alt+P för att stänga)");
                self.request_redraw();
                return;
            }
        }
        self.show_toast("Ingen video hittades på sidan för Bild-i-bild");
    }

    fn pip_snapshot(&self) -> Option<(Option<slop_image::Image>, String, bool)> {
        let p = self.pip.as_ref()?;
        if p.tab >= self.tabs.len() {
            return None;
        }
        let page = if p.tab == self.active {
            self.page.as_ref()
        } else {
            self.tabs[p.tab].page.as_ref()
        };
        let frame = page.and_then(|pg| pg.images.get(&p.node).map(|pic| (*pic.image).clone()));
        let title = self.tab_title(p.tab);
        let muted = self.tab_muted(p.tab);
        Some((frame, title, muted))
    }

    fn active_client(&self) -> Arc<Client> {
        self.containers.client(self.container)
    }

    fn toggle_split_view(&mut self, target: Option<usize>) {
        if let Some(target_idx) = target {
            if target_idx == self.active || target_idx >= self.tabs.len() {
                self.show_toast("Välj en annan flik för delad vy");
                return;
            }
            self.split = Some(split::SplitView::new(target_idx));
            self.show_toast("Delad vy aktiverad (Ctrl+Alt+S för att stänga)");
            self.request_redraw();
            return;
        }
        if self.split.take().is_some() {
            self.split_geo = None;
            self.show_toast("Delad vy stängd");
            self.request_redraw();
            return;
        }
        if self.tabs.len() < 2 {
            self.show_toast("Öppna minst två flikar för delad vy");
            return;
        }
        let sec = if self.active + 1 < self.tabs.len() { self.active + 1 } else { self.active - 1 };
        self.split = Some(split::SplitView::new(sec));
        self.show_toast("Delad vy aktiverad (Ctrl+Alt+S för att stänga)");
        self.request_redraw();
    }

    fn split_pane_snapshot(&self) -> Option<(String, String, f32, Vec<String>)> {
        let sv = self.split?;
        let sec = sv.secondary_tab;
        if sec >= self.tabs.len() || sec == self.active {
            return None;
        }
        let t = &self.tabs[sec];
        let title = self.tab_title(sec);
        let url = t.current.as_ref().map(|u| u.to_string()).unwrap_or_default();
        let mut paragraphs = Vec::new();
        if let Some(page) = &t.page {
            let mut chars = 0usize;
            for id in 0..page.dom.nodes.len() {
                let Some(el) = page.dom.element(id) else { continue };
                if matches!(el.name.as_str(), "h1" | "h2" | "h3" | "p" | "li" | "blockquote") && chars < 8000 && paragraphs.len() < 60 {
                    let mut text = String::new();
                    for &c in &page.dom.nodes[id].children {
                        if let slop_html::NodeData::Text(s) = &page.dom.nodes[c].data {
                            text.push_str(s);
                            text.push(' ');
                        }
                    }
                    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if clean.len() >= 10 {
                        chars += clean.len();
                        paragraphs.push(clean);
                    }
                }
            }
        }
        if paragraphs.is_empty() {
            paragraphs.push(if t.hibernated {
                "(Fliken är i viloläge — klicka på 'Byt' för att ladda och visa den.)".into()
            } else {
                "(Klicka på 'Byt' för att växla fokus till denna flik.)".into()
            });
        }
        Some((title, url, t.scroll_y, paragraphs))
    }

    fn start_peek(&mut self, url: Url) {
        if !matches!(url.scheme(), "http" | "https") {
            self.open_tab(Some(url), true);
            return;
        }
        self.menu = None;
        self.palette = None;
        self.hints = None;
        self.peek = Some(peek::PeekState::loading(url.clone()));
        self.peek_geo = None;
        let client = self.active_client();
        let proxy = self.proxy.clone();
        let req_url = url.clone();
        std::thread::spawn(move || {
            let result = match client.get(&req_url) {
                Ok(resp) if resp.is_success() => {
                    let html = String::from_utf8_lossy(&resp.body);
                    Ok(peek::extract_preview(&resp.url, &html))
                }
                Ok(resp) => Err(format!("HTTP {}", resp.status)),
                Err(e) => Err(e.to_string()),
            };
            let _ = proxy.send_event(UserEvent::PeekLoaded { url: req_url, result });
        });
        self.request_redraw();
    }

    fn start_link_hints(&mut self) {
        let (Some(page), Some((_, layout))) = (&self.page, &self.layout) else {
            self.show_toast("Länkhints är tillgängliga för lokala och läsläges-sidor");
            return;
        };
        self.site_popover = false;
        self.menu = None;
        self.palette = None;
        self.editing = false;
        self.zapper_mode = false;
        let (vw, vh) = self.viewport_css();
        let state = hints::collect_hints(&page.dom, layout, self.scroll_y, vw, vh);
        if state.is_empty() {
            self.show_toast("Inga synliga klickbara element i vyporten");
            return;
        }
        self.hints = Some(state);
        self.request_redraw();
    }

    fn hint_overlay_items(&self) -> (Vec<(String, chrome::Rect)>, String) {
        let Some(h) = &self.hints else {
            return (Vec::new(), String::new());
        };
        let (s, ps) = (self.scale(), self.page_scale());
        let top_px = self.toolbar_height() * s;
        let items = h
            .matching()
            .map(|t| (t.label.clone(), chrome::Rect::new(t.x * ps, t.y * ps + top_px, t.w * ps, t.h * ps)))
            .collect();
        (items, h.typed.clone())
    }

    fn on_hints_key(&mut self, event: &KeyEvent) {
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.hints = None;
                self.request_redraw();
            }
            Key::Named(NamedKey::Backspace) => {
                if let Some(h) = &mut self.hints {
                    h.backspace();
                }
                self.request_redraw();
            }
            Key::Character(c) => {
                let Some(ch) = c.chars().next() else { return };
                let outcome = self.hints.as_mut().map(|h| h.push_char(ch));
                if let Some(hints::HintOutcome::Matched(node)) = outcome {
                    let target = self
                        .hints
                        .as_ref()
                        .and_then(|h| h.targets.iter().find(|t| t.node == node).cloned());
                    self.hints = None;
                    if let Some(t) = target {
                        let (s, ps) = (self.scale(), self.page_scale());
                        let top_px = self.toolbar_height() * s;
                        self.cursor = ((t.x + t.w * 0.5) * ps, (t.y + t.h * 0.5) * ps + top_px);
                        self.click_page();
                    }
                }
                self.request_redraw();
            }
            _ => {}
        }
    }

    fn start_zapper(&mut self) {
        if self.page.is_none() {
            return;
        }
        self.site_popover = false;
        self.menu = None;
        self.palette = None;
        self.editing = false;
        self.zapper_mode = true;
        self.set_cursor(CursorIcon::Crosshair);
        self.request_redraw();
    }

    /// The DOM element currently highlighted by Element Zapper, its screen rect,
    /// and a short selector label (e.g. `div#banner.sticky`).
    fn zapper_target(&self) -> Option<(slop_html::NodeId, chrome::Rect, String)> {
        if !self.zapper_mode {
            return None;
        }
        let page = self.page.as_ref()?;
        let (_, layout) = self.layout.as_ref()?;
        let mut node = self.element_under_cursor()?;
        // Avoid zapping html/body root accidentally.
        if let Some(el) = page.dom.element(node) {
            if el.is_html("html") || el.is_html("body") {
                return None;
            }
        }
        let (s, ps) = (self.scale(), self.page_scale());
        let top_px = self.toolbar_height() * s;
        let box_rect = layout
            .fixed_boxes
            .iter()
            .rfind(|b| b.node == node)
            .map(|b| chrome::Rect::new(b.x * ps, b.y * ps + top_px, b.w * ps, b.h * ps))
            .or_else(|| {
                layout
                    .boxes
                    .iter()
                    .rfind(|b| b.node == node)
                    .map(|b| chrome::Rect::new(b.x * ps, (b.y - self.scroll_y) * ps + top_px, b.w * ps, b.h * ps))
            })?;
        // Walk up if somehow pointing at a non-element node.
        while page.dom.element(node).is_none() {
            node = page.dom.nodes.get(node)?.parent?;
        }
        let el = page.dom.element(node)?;
        let mut label = el.name.clone();
        if let Some(id) = el.attr("id").filter(|v| !v.is_empty()) {
            label.push('#');
            label.push_str(id);
        }
        if let Some(cls) = el.attr("class") {
            for c in cls.split_whitespace().take(2) {
                label.push('.');
                label.push_str(c);
            }
        }
        Some((node, box_rect, label))
    }

    fn zap_node_at_cursor(&mut self, keep_active: bool) {
        let Some((node, _, label)) = self.zapper_target() else {
            if !keep_active {
                self.zapper_mode = false;
                self.set_cursor(CursorIcon::Default);
                self.request_redraw();
            }
            return;
        };
        if let Some(page) = &mut self.page {
            let host = page.url.host().map(str::to_string);
            let persisted = host
                .as_deref()
                .zip(usercss::selector_for_element(&page.dom, node))
                .and_then(|(h, sel)| usercss::add_hidden(h, &sel).then_some((h.to_string(), sel)));
            page.dom.remove_child(node);
            if !self.zapped_nodes.contains(&node) {
                self.zapped_nodes.push(node);
            }
            self.relayout();
            if let Some((h, sel)) = persisted {
                self.show_toast(format!("Dold permanent på {h}: {sel}"));
            } else {
                self.show_toast(format!("Tog bort <{label}>"));
            }
        }
        if !keep_active {
            self.zapper_mode = false;
            self.set_cursor(CursorIcon::Default);
            self.update_hover();
        }
        self.request_redraw();
    }

    fn open_command_palette(&mut self, initial: &str) {
        self.menu = None;
        self.site_popover = false;
        self.editing = false;
        self.zapper_mode = false;
        let mut items: Vec<power::PaletteItem> = Vec::new();
        // 1. Open tabs
        let dup_analysis = self.duplicate_analysis();
        for i in 0..self.tabs.len() {
            let title = self.tab_title(i);
            let sub = self.tab_url(i).map(|u| profile::typed_form(&u.to_string()).to_string()).unwrap_or_default();
            let dup = dup_analysis.kind(i);
            let shortcut = match (i == self.active, dup.is_duplicate()) {
                (true, true) => format!("Aktiv · ×{}", dup.copies()),
                (true, false) => "Aktiv".into(),
                (false, true) => format!("Dubblett ×{}", dup.copies()),
                (false, false) => String::new(),
            };
            items.push(power::PaletteItem {
                kind: power::PaletteKind::Tab,
                icon: if self.tab_pinned(i) { icons::Icon::Pin } else { icons::Icon::Tab },
                title,
                subtitle: sub,
                shortcut,
                active: i == self.active,
                action: power::PaletteAction::SwitchTab(i),
            });
        }
        // 2. Recently closed tabs (most recent first)
        for (rev_idx, closed) in self.closed.iter().enumerate().rev() {
            let title = if closed.title.trim().is_empty() { closed.current.to_string() } else { closed.title.clone() };
            items.push(power::PaletteItem {
                kind: power::PaletteKind::ClosedTab,
                icon: icons::Icon::History,
                title,
                subtitle: profile::typed_form(&closed.current.to_string()).to_string(),
                shortcut: String::new(),
                active: false,
                action: power::PaletteAction::ReopenClosed(rev_idx),
            });
        }
        // 3. Browser & power commands
        let mut cmds: Vec<menu::Command> = vec![
            menu::Command::CopyCleanAddress,
            menu::Command::CopyAsMarkdown,
            menu::Command::CopyAllTabsMarkdown,
            menu::Command::BookmarkAllTabs,
            menu::Command::UrlUpLevel,
            menu::Command::HardReload,
            menu::Command::ToggleReaderMode,
            menu::Command::ToggleAutoReader,
            menu::Command::ToggleSmartDarkMode,
            menu::Command::ToggleSmartDarkHost,
            menu::Command::StartLinkHints,
            menu::Command::StartZapper,
            menu::Command::ToggleDeSticky,
            menu::Command::ResetZappedHost,
            menu::Command::SortTabsByDomain,
            menu::Command::HibernateInactiveTabs,
            menu::Command::ToggleSplitView,
            menu::Command::TogglePip,
            menu::Command::CycleTabContainer,
            menu::Command::NewContainerTab(containers::ContainerId::Work),
            menu::Command::NewContainerTab(containers::ContainerId::Personal),
            menu::Command::NewContainerTab(containers::ContainerId::Shopping),
            menu::Command::CloseDuplicateTabs(dup_analysis.closable_count()),
            menu::Command::CloseTabsLeft(self.active),
            menu::Command::CloseTabsRight(self.active),
            menu::Command::CloseOtherTabs(self.active),
            menu::Command::DuplicateTab(self.active),
            menu::Command::TogglePinTab(self.active, self.pinned),
            menu::Command::NewTab,
            menu::Command::ReopenTab,
            menu::Command::Find,
            menu::Command::ToggleTextOnlyZoom(self.settings.zoom_text_only),
            menu::Command::CycleTheme(self.settings.theme),
            menu::Command::ToggleDensity(self.settings.density),
            menu::Command::ToggleVerticalTabs(self.settings.vertical_tabs),
            menu::Command::ToggleVerticalTabsCollapse(self.settings.vertical_tabs_mode == settings::VerticalTabsMode::Collapsed),
            menu::Command::ToggleVerticalTabsAutoHide(self.settings.vertical_tabs_mode == settings::VerticalTabsMode::AutoHide),
            menu::Command::Console,
            menu::Command::Timings,
            menu::Command::ReportBug,
            menu::Command::Page("about:bookmarks"),
            menu::Command::Page("about:history"),
            menu::Command::Page("about:search"),
            menu::Command::Page("about:downloads"),
            menu::Command::Page("about:passwords"),
            menu::Command::Page("about:settings"),
        ];
        if self.settings.password_manager {
            cmds.push(menu::Command::FillPassword);
        }
        if let Some(marked) = self.bookmarkable().map(|u| self.bookmarks.contains(&u)) {
            cmds.insert(0, menu::Command::Bookmark(marked));
        }
        if let Some((host, n)) = self.tab_menu_info(self.active).same_domain {
            cmds.insert(0, menu::Command::CloseSameDomainTabs(self.active, host, n));
        }
        for cmd in cmds {
            let label = cmd.label();
            let (title, shortcut) = match label.split_once('\t') {
                Some((t, k)) => (t.to_string(), k.to_string()),
                None => (label, String::new()),
            };
            items.push(power::PaletteItem {
                kind: power::PaletteKind::Command,
                icon: cmd.icon().unwrap_or(icons::Icon::Settings),
                title,
                subtitle: String::new(),
                shortcut,
                active: false,
                action: power::PaletteAction::Command(cmd),
            });
        }
        // 4. Bookmarks
        for b in self.bookmarks.all() {
            if let Ok(u) = Url::parse(&b.url) {
                let subtitle = if b.folder.is_empty() {
                    profile::typed_form(&b.url).to_string()
                } else {
                    format!("{} · {}", b.folder, profile::typed_form(&b.url))
                };
                items.push(power::PaletteItem {
                    kind: power::PaletteKind::Bookmark,
                    icon: icons::Icon::StarFilled,
                    title: if b.title.trim().is_empty() { profile::typed_form(&b.url).to_string() } else { b.title.clone() },
                    subtitle,
                    shortcut: String::new(),
                    active: false,
                    action: power::PaletteAction::OpenUrl(u),
                });
            }
        }
        self.palette = Some(power::PaletteState::new(items, initial));
        self.request_redraw();
    }

    fn run_palette_action(&mut self, action: power::PaletteAction) {
        self.palette = None;
        match action {
            power::PaletteAction::SwitchTab(i) => self.switch_to(i),
            power::PaletteAction::ReopenClosed(idx) => {
                self.reopen_closed_tab_at(idx);
                self.show_toast("Stängd flik återöppnad");
            }
            power::PaletteAction::OpenUrl(u) => self.open_tab(Some(u), true),
            power::PaletteAction::Command(cmd) => self.run_command(cmd),
            power::PaletteAction::RunInput(text) => {
                if !text.is_empty() {
                    self.navigate_to_input(&text);
                }
            }
        }
        self.request_redraw();
    }

    fn on_palette_key(&mut self, event: &KeyEvent) {
        let ctrl = self.modifiers.control_key();
        let shift = self.modifiers.shift_key();
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.palette = None;
                return self.request_redraw();
            }
            Key::Named(NamedKey::ArrowDown) => {
                if let Some(p) = &mut self.palette {
                    p.step(1);
                }
                return self.request_redraw();
            }
            Key::Named(NamedKey::ArrowUp) => {
                if let Some(p) = &mut self.palette {
                    p.step(-1);
                }
                return self.request_redraw();
            }
            Key::Named(NamedKey::Enter) => {
                let action = self.palette.as_ref().and_then(|p| p.chosen_action(p.selected));
                if let Some(action) = action {
                    self.run_palette_action(action);
                } else {
                    self.palette = None;
                    self.request_redraw();
                }
                return;
            }
            Key::Named(NamedKey::Backspace) => {
                if let Some(p) = &mut self.palette {
                    p.edit.backspace(ctrl);
                    p.refilter();
                }
            }
            Key::Named(NamedKey::Delete) => {
                if let Some(p) = &mut self.palette {
                    p.edit.delete(ctrl);
                    p.refilter();
                }
            }
            Key::Named(NamedKey::ArrowLeft) => {
                if let Some(p) = &mut self.palette {
                    p.edit.left(shift, ctrl);
                }
            }
            Key::Named(NamedKey::ArrowRight) => {
                if let Some(p) = &mut self.palette {
                    p.edit.right(shift, ctrl);
                }
            }
            Key::Named(NamedKey::Home) => {
                if let Some(p) = &mut self.palette {
                    p.edit.move_to(0, shift);
                }
            }
            Key::Named(NamedKey::End) => {
                if let Some(p) = &mut self.palette {
                    let end = p.edit.text().len();
                    p.edit.move_to(end, shift);
                }
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("a") => {
                if let Some(p) = &mut self.palette {
                    p.edit.select_all();
                }
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("v") => {
                if let Ok(text) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
                    if let Some(p) = &mut self.palette {
                        p.edit.insert(&text.replace(['\r', '\n'], " "));
                        p.refilter();
                    }
                }
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("k") => {
                self.palette = None;
                return self.request_redraw();
            }
            _ if !ctrl && !self.modifiers.alt_key() => {
                if let Some(text) = event.text.as_ref().filter(|t| !t.is_empty() && t.chars().all(|c| !c.is_control())) {
                    if let Some(p) = &mut self.palette {
                        p.edit.insert(text);
                        p.refilter();
                    }
                }
            }
            _ => {}
        }
        self.request_redraw();
    }

    fn open_history_menu(&mut self, forward: bool) {
        let s = self.scale();
        let list = if forward { &self.forward } else { &self.history };
        if list.is_empty() {
            return;
        }
        let commands: Vec<menu::Command> = list
            .iter()
            .rev()
            .take(12)
            .enumerate()
            .map(|(i, url)| {
                let u = url.to_string();
                let title = self.visits.title(&u).unwrap_or_else(|| profile::typed_form(&u)).to_string();
                if forward {
                    menu::Command::GoForwardSteps(i + 1, title)
                } else {
                    menu::Command::GoBackSteps(i + 1, title)
                }
            })
            .collect();
        self.site_popover = false;
        self.press = None;
        self.menu = Some(menu::Menu::with_width(commands, (self.cursor.0, self.toolbar_height() * s + 2.0 * s), (self.canvas.width as f32, self.canvas.height as f32), s, 300.0));
        self.menu_hover = None;
        self.request_redraw();
    }

    fn open_tab_switcher(&mut self) {
        let s = self.scale();
        let dup_analysis = self.duplicate_analysis();
        let commands: Vec<menu::Command> = (0..self.tabs.len())
            .map(|i| {
                let prefix = if i == self.active { "● " } else { "" };
                let dup = dup_analysis.kind(i);
                let suffix = if dup.is_duplicate() { format!(" [×{}]", dup.copies()) } else { String::new() };
                menu::Command::SwitchTab(i, format!("{prefix}{}{suffix}", self.tab_title(i)))
            })
            .collect();
        if commands.is_empty() {
            return;
        }
        let at = (self.cursor.0.clamp(12.0 * s, (self.canvas.width as f32 - 320.0 * s).max(12.0 * s)), self.tab_height() * s + 4.0 * s);
        self.site_popover = false;
        self.press = None;
        self.menu = Some(menu::Menu::with_width(commands, at, (self.canvas.width as f32, self.canvas.height as f32), s, 320.0));
        self.menu_hover = Some(self.active);
        self.request_redraw();
    }

    fn go_history_steps(&mut self, steps: usize, forward: bool) {
        for _ in 0..steps {
            if forward {
                self.go_forward();
            } else {
                self.go_back();
            }
        }
    }

    /// Right click: the commands that apply where it was.
    /// Resolved URL (and link text when local) of the link currently under the
    /// pointer — works in both local and multiprocess renderer modes.
    fn hovered_link_url(&self) -> Option<(Url, String)> {
        if let Some(local) = self.link_under_cursor().and_then(|n| {
            let page = self.page.as_ref()?;
            let u = page.link_target(n)?.ok()?;
            let text = page.dom.text_content(n);
            Some((u, text))
        }) {
            return Some(local);
        }
        self.remote_hover_url
            .as_deref()
            .and_then(|s| Url::parse(s).ok())
            .map(|u| (u, String::new()))
    }

    fn open_menu(&mut self) {
        if self.zapper_mode {
            self.zapper_mode = false;
            self.set_cursor(CursorIcon::Default);
            self.show_toast("Element-zapper avslutad");
            self.request_redraw();
            return;
        }
        let s = self.scale();
        let (x, y) = self.cursor;
        self.site_popover = false;
        self.palette = None;
        self.js_dialog = None;
        self.audible = false;
        if self.fullscreen {
            self.set_fullscreen(false, None);
        }
        let hit = self.chrome_geo.hit(x, y);
        let commands = match hit {
            chrome::ChromeHover::Tab(i) | chrome::ChromeHover::TabClose(i) | chrome::ChromeHover::TabAudio(i) => menu::tab_commands(self.tab_menu_info(i)),
            chrome::ChromeHover::Nav(view::Button::Back) => return self.open_history_menu(false),
            chrome::ChromeHover::Nav(view::Button::Forward) => return self.open_history_menu(true),
            chrome::ChromeHover::Address => {
                let mut cmds = vec![menu::Command::PasteAndGo, menu::Command::CopyAddress];
                if self.current.as_ref().is_some_and(|u| power::strip_tracking_params(u).1 > 0) {
                    cmds.push(menu::Command::CopyCleanAddress);
                }
                if self.current.is_some() {
                    cmds.push(menu::Command::CopyAsMarkdown);
                }
                if self.current.as_ref().and_then(power::url_up_one_level).is_some() {
                    cmds.push(menu::Command::Separator);
                    cmds.push(menu::Command::UrlUpLevel);
                }
                cmds
            }
            _ if self.point_in_chrome(x, y) => return,
            _ => {
                let link = self.hovered_link_url();
                let (_, selected) = self.selected();
                menu::page_commands(link, self.image_under_cursor(), &selected, !self.history.is_empty(), !self.forward.is_empty())
            }
        };
        self.press = None;
        self.menu = Some(menu::Menu::new(commands, (x, y), (self.canvas.width as f32, self.canvas.height as f32), s));
        self.menu_hover = None;
        self.request_redraw();
    }

    /// The menu button: grouped browser commands, inline zoom, theme/density toggles.
    fn open_app_menu(&mut self) {
        let s = self.scale();
        let bookmarked = self.bookmarkable().map(|u| self.bookmarks.contains(&u));
        let zoom_pct = (self.zoom * 100.0).round() as u32;
        let at = (self.canvas.width as f32 - 8.0 * s, self.toolbar_height() * s + 2.0 * s);
        let mut m = menu::Menu::new(
            menu::app_commands(
                bookmarked,
                zoom_pct,
                self.settings.zoom_text_only,
                self.settings.theme,
                self.settings.density,
                self.settings.vertical_tabs,
                self.settings.password_manager,
                self.available_update.as_ref(),
            ),
            at,
            (self.canvas.width as f32, self.canvas.height as f32),
            s,
        );
        m.app = true;
        self.site_popover = false;
        self.press = None;
        self.editing = false;
        self.menu = Some(m);
        self.menu_hover = None;
        self.request_redraw();
    }

    fn run_command(&mut self, command: menu::Command) {
        use menu::Command as C;
        let copy = |text: String| {
            let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(text));
        };
        match command {
            C::Separator | C::ZoomRow(_, _) => {}
            C::OpenLinkInNewTab(u) | C::OpenImageInNewTab(u) => self.open_tab(Some(u), false),
            C::PeekLink(u) => self.start_peek(u),
            C::OpenSelectedUrl(_, u) => self.open_tab(Some(u), true),
            C::CopyLinkAddress(u) => {
                copy(u.to_string());
                self.show_toast("Länkadress kopierad");
            }
            C::CopyCleanLink(u) => {
                let (clean, removed) = power::strip_tracking_params(&u);
                copy(clean.to_string());
                if removed > 0 {
                    self.show_toast(format!("Ren länk kopierad ({removed} borttagna)"));
                } else {
                    self.show_toast("Länkadress kopierad");
                }
            }
            C::CopyLinkText(text) => {
                copy(text);
                self.show_toast("Länktext kopierad");
            }
            C::CopyLinkMarkdown(text, u) => {
                let (clean, _) = power::strip_tracking_params(&u);
                copy(power::markdown_link(&text, &clean));
                self.show_toast("Länk kopierad som Markdown");
            }
            C::CopyImageAddress(u) => {
                copy(u.to_string());
                self.show_toast("Bildadress kopierad");
            }
            C::SaveLink(u) | C::SaveImage(u) => self.download(u),
            C::Copy(text) => {
                copy(text);
                self.show_toast("Kopierat till urklipp");
            }
            C::SearchFor(text) => {
                if let Ok(u) = Url::parse(&format!("{}{}", self.settings.search.url(), query_encode(&text))) {
                    self.open_tab(Some(u), true);
                }
            }
            C::ReloadTab(i) => {
                if i == self.active {
                    self.reload();
                } else if i < self.tabs.len() {
                    self.in_tab(i, |app| app.reload());
                }
            }
            C::ReloadTabNoCache(i) => {
                if i == self.active {
                    self.reload_with(true);
                } else if i < self.tabs.len() {
                    self.in_tab(i, |app| app.reload_with(true));
                    self.show_toast("Läser in flik utan cache…");
                }
            }
            C::DuplicateTab(i) => self.duplicate_tab(i),
            C::TogglePinTab(i, _) => self.toggle_pin_tab(i),
            C::ToggleMuteTab(i, _) => self.toggle_mute_tab(i),
            C::CloseTab(i) => self.close_tab(i),
            C::CloseOtherTabs(i) => self.close_other_tabs(i),
            C::CloseTabsLeft(i) => self.close_tabs_left(i),
            C::CloseTabsRight(i) => self.close_tabs_right(i),
            C::CloseSameDomainTabs(i, _, _) => self.close_same_domain_tabs(i),
            C::CloseDuplicateTabs(_) => self.close_duplicate_tabs(),
            C::HibernateTab(i) => {
                if self.hibernate_tab(i, true) {
                    self.show_toast("Flik satt i viloläge (RAM frigjort)");
                    self.request_redraw();
                } else {
                    self.show_toast("Kan inte vila aktiv eller ljudspelande flik");
                }
            }
            C::HibernateInactiveTabs => {
                let n = self.hibernate_inactive_tabs(Duration::ZERO, true);
                if n > 0 {
                    self.show_toast(format!("Satte {n} bakgrundsflikar i viloläge"));
                    self.request_redraw();
                } else {
                    self.show_toast("Inga bakgrundsflikar att vila");
                }
            }
            C::ToggleSplitView => self.toggle_split_view(None),
            C::TogglePip => self.toggle_pip(),
            C::SplitWithTab(i) => self.toggle_split_view(Some(i)),
            C::NewContainerTab(cid) => {
                self.open_tab(None, true);
                self.container = cid;
                self.show_toast(format!("Ny flik i container: {}", cid.name()));
                self.request_redraw();
            }
            C::CycleTabContainer => {
                self.container = self.container.next();
                self.show_toast(format!("Flik-container: {} (isolerade cookies)", self.container.name()));
                if self.current.as_ref().is_some_and(|u| matches!(u.scheme(), "http" | "https")) {
                    self.reload();
                } else {
                    self.request_redraw();
                }
            }
            C::SortTabsByDomain => self.sort_tabs_by_domain(),
            C::CopyAllTabsMarkdown => self.copy_all_tabs_markdown(),
            C::BookmarkAllTabs => {
                self.bookmark_all_tabs();
            }
            C::SwitchTab(i, _) => self.switch_to(i),
            C::GoBackSteps(n, _) => self.go_history_steps(n, false),
            C::GoForwardSteps(n, _) => self.go_history_steps(n, true),
            C::NewTab => self.open_tab(None, true),
            C::ReopenTab => {
                let had = !self.closed.is_empty();
                self.reopen_closed_tab();
                if had {
                    self.show_toast("Stängd flik återöppnad");
                }
            }
            C::OpenPalette => self.open_command_palette(""),
            C::StartZapper => self.start_zapper(),
            C::ResetZappedHost => {
                if let Some(host) = self.current.as_ref().and_then(|u| u.host()).map(str::to_string) {
                    let removed = usercss::clear_host(&host);
                    if removed > 0 {
                        self.show_toast(format!("Återställde {removed} dolda element på {host}"));
                        self.reload();
                    } else {
                        self.show_toast(format!("Inga permanent dolda element på {host}"));
                    }
                }
            }
            C::ToggleDeSticky => {
                if let Some(host) = self.current.as_ref().and_then(|u| u.host()).map(str::to_string) {
                    let on = usercss::toggle_desticky(&host);
                    self.show_toast(if on {
                        format!("Tämjer klibbiga element på {host}")
                    } else {
                        format!("Avstängd de-sticky på {host}")
                    });
                    self.reload();
                }
            }
            C::ToggleReaderMode => self.toggle_reader_mode(),
            C::ToggleAutoReader => {
                if let Some(host) = self.current.as_ref().and_then(|u| u.host()).map(str::to_string) {
                    let on = usercss::toggle_auto_reader(&host);
                    self.show_toast(if on {
                        format!("Auto-läsläge aktiverat för {host}")
                    } else {
                        format!("Auto-läsläge avstängt för {host}")
                    });
                    if on && self.reader_origin.is_none() {
                        self.toggle_reader_mode();
                    }
                }
            }
            C::ToggleSmartDarkMode => {
                self.settings.smart_dark_mode = !self.settings.smart_dark_mode;
                usercss::set_smart_dark_mode(self.settings.smart_dark_mode);
                self.settings.save();
                self.show_toast(if self.settings.smart_dark_mode {
                    "Smart mörkt läge aktiverat"
                } else {
                    "Smart mörkt läge avstängt"
                });
                self.reload();
            }
            C::ToggleSmartDarkHost => {
                if let Some(host) = self.current.as_ref().and_then(|u| u.host()).map(str::to_string) {
                    let exempt = usercss::toggle_smart_dark_exempt(&host);
                    self.show_toast(if exempt {
                        format!("Smart mörkt läge undantaget på {host}")
                    } else {
                        format!("Smart mörkt läge aktivt igen på {host}")
                    });
                    self.reload();
                }
            }
            C::StartLinkHints => self.start_link_hints(),
            C::Bookmark(_) => self.toggle_bookmark(),
            C::Find => {
                self.focus = None;
                self.editing = false;
                if self.find.is_none() {
                    self.find = Some((String::new(), 0));
                    self.request_redraw();
                } else {
                    self.find_next(false);
                }
            }
            C::ZoomIn => self.set_zoom(self.zoom * 1.1),
            C::ZoomOut => self.set_zoom(self.zoom / 1.1),
            C::ToggleTextOnlyZoom(_) => {
                self.settings.zoom_text_only = !self.settings.zoom_text_only;
                self.settings.save();
                self.apply_zoom_mode_change();
                self.show_toast(if self.settings.zoom_text_only {
                    "Zoomläge: endast text"
                } else {
                    "Zoomläge: hela sidan"
                });
            }
            C::CycleTheme(_) => {
                self.settings.theme = self.settings.theme.next();
                self.settings.save();
                let name = self.settings.theme.name();
                self.apply_theme_and_density();
                self.show_toast(format!("Tema: {name}"));
            }
            C::ToggleDensity(_) => {
                self.settings.density = match self.settings.density {
                    settings::Density::Normal => settings::Density::Compact,
                    settings::Density::Compact => settings::Density::Normal,
                };
                self.settings.save();
                let label = match self.settings.density {
                    settings::Density::Normal => "Normal täthet",
                    settings::Density::Compact => "Kompakt läge",
                };
                self.apply_theme_and_density();
                self.show_toast(label);
            }
            C::ToggleVerticalTabs(_) => self.toggle_vertical_tabs(),
            C::ToggleVerticalTabsCollapse(_) => self.toggle_vertical_tabs_collapse(),
            C::ToggleVerticalTabsAutoHide(_) => self.toggle_vertical_tabs_autohide(),
            C::Console => {
                self.toggle_devtools(None);
            }
            C::InspectElement => {
                self.inspect_at_cursor();
            }
            C::Timings => self.toggle_timings(),
            C::ReportBug => self.open_bug_dialog(),
            C::FillPassword => self.autofill_login(true),
            C::PickOption(select, index, _, _) => self.pick_select_option(select, index),
            C::Page(page) => self.open_tab(Url::parse(page).ok(), true),
            C::OpenUpdate(_, url) => {
                if let Ok(u) = Url::parse(&url) {
                    self.open_tab(Some(u), true);
                }
            }
            C::Back => self.go_back(),
            C::Forward => self.go_forward(),
            C::Reload => self.reload(),
            C::HardReload => self.reload_with(true),
            C::CopyAddress => {
                copy(self.current.as_ref().map(Url::to_string).unwrap_or_default());
                self.show_toast("Adress kopierad");
            }
            C::CopyCleanAddress => self.copy_clean_current_url(),
            C::CopyAsMarkdown => self.copy_page_markdown(),
            C::UrlUpLevel => self.go_up_one_level(),
            C::PasteAndGo => {
                if let Ok(text) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
                    if !text.trim().is_empty() {
                        self.navigate_to_input(text.trim());
                    }
                }
            }
        }
    }

    /// Move tab `from` to place `to` in the strip.
    fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = moved_index(self.active, from, to);
        self.tab_mru.on_move(from, to, self.tabs.len());
        self.save_session();
        self.request_redraw();
    }

    /// Remember tab `i` for Ctrl+Shift+T and the command palette.
    fn remember_closed(&mut self, i: usize) {
        let title = self.tab_title(i);
        let (history, current, forward) = if i == self.active {
            (&self.history, &self.current, &self.forward)
        } else {
            let t = &self.tabs[i];
            (&t.history, &t.current, &t.forward)
        };
        if let Some(current) = current.as_ref().filter(|u| u.to_string() != NEW_TAB) {
            self.closed.push(ClosedTab { index: i, title, history: history.clone(), current: current.clone(), forward: forward.clone() });
            let excess = self.closed.len().saturating_sub(MAX_CLOSED_TABS);
            self.closed.drain(..excess);
        }
    }

    /// Ctrl+Shift+T: open the most recently closed tab again, where it was,
    /// with its Back and Forward lists.
    fn reopen_closed_tab(&mut self) {
        if let Some(last) = self.closed.len().checked_sub(1) {
            self.reopen_closed_tab_at(last);
        }
    }

    fn reopen_closed_tab_at(&mut self, idx: usize) {
        if idx >= self.closed.len() {
            return;
        }
        let closed = self.closed.remove(idx);
        // The lone empty tab a closed last tab left is replaced, not added to.
        let reuse = self.tabs.len() == 1 && self.current.as_ref().is_none_or(|u| u.to_string() == NEW_TAB) && !self.loading;
        if !reuse {
            let at = closed.index.min(self.tabs.len());
            self.tabs.insert(at, Tab::new());
            self.tab_mru.on_insert(at, self.tabs.len());
            if at <= self.active {
                self.active += 1;
            }
            self.switch_to(at);
        }
        self.history = closed.history;
        self.forward = closed.forward;
        self.navigate(closed.current, false);
    }

    fn close_tab(&mut self, i: usize) {
        self.remember_closed(i);
        if self.tabs.len() == 1 {
            // The last tab stays, with the new tab page.
            self.history.clear();
            self.forward.clear();
            return self.show_new_tab();
        }
        if i == self.active {
            let next = if i + 1 < self.tabs.len() { i + 1 } else { i - 1 };
            self.switch_to(next);
        }
        // Dropping the tab ends its script thread.
        let gone = self.tabs.remove(i);
        if self.js_dialog.as_ref().is_some_and(|d| d.navigation == gone.navigation) {
            self.js_dialog = None;
        }
        script::drop_storage_session(gone.session);
        if self.active > i {
            self.active -= 1;
        }
        self.tab_mru.on_remove(i, self.tabs.len());
        self.save_session();
        self.request_redraw();
    }

    /// The toolbar's progress bar and its line about the load: the stage
    /// while loading, pictures still coming, then the time until the page
    /// showed, requests, data over the network, the share the cache
    /// answered, and errors (failed requests and uncaught script errors).
    /// The counts are the client's since the load began, so a tab loading
    /// at the same time adds to them.
    fn toolbar_info(&self) -> (Option<f32>, String, bool) {
        let info = &self.load_info;
        if info.started.is_none() {
            return (None, String::new(), false);
        }
        if self.loading {
            return (Some(info.done), format!("{} …", info.stage), false);
        }
        let stats = self.client.stats() - info.stats_start;
        load_summary(info.shown_after, stats, script_errors(&self.console), info.images)
    }

    /// Run `f` with tab `i`'s state swapped in, without touching the window.
    fn in_tab(&mut self, i: usize, f: impl FnOnce(&mut App)) {
        if i == self.active {
            return f(self);
        }
        self.swap_tab(i);
        script::set_device_pixel_ratio(self.page_scale());
        script::set_text_zoom(self.text_zoom());
        self.sync_remote_viewport();
        self.smooth_scroll.cancel();
        self.tab_click.cancel();
        self.background = true;
        f(self);
        self.background = false;
        self.swap_tab(i);
        script::set_device_pixel_ratio(self.page_scale());
        script::set_text_zoom(self.text_zoom());
        self.sync_remote_viewport();
        self.smooth_scroll.cancel();
        self.tab_click.cancel();
    }

    fn set_title(&self, title: &str) {
        if self.background {
            return;
        }
        if let Some(s) = &self.surface {
            s.window.set_title(&format_window_title(title, &build_info()));
        }
    }

    fn set_cursor(&self, icon: CursorIcon) {
        if self.background {
            return;
        }
        if let Some(s) = &self.surface {
            s.window.set_cursor(icon);
        }
    }

    fn navigate_to_input(&mut self, input: &str) {
        match parse_user_input(input, self.settings.search) {
            Ok(url) => self.navigate_from_chrome(url),
            Err(e) => self.show(message_page(Url::parse("about:error").unwrap(), "Ogiltig adress", &e, "#c5221f")),
        }
    }

    /// Navigate from trusted browser chrome (address bar / suggestion row),
    /// honoring read-only query filters on `about:search`, `about:bookmarks`,
    /// and `about:history` while keeping mutating `about:*` actions strictly
    /// gated by `from_itself`.
    fn navigate_from_chrome(&mut self, url: Url) {
        if url.scheme() == "about" && let Some(q) = url.query() {
            let fields = settings::form_pairs(q);
            let field = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
            match url.path() {
                "search" => {
                    if let Some(val) = field("q") {
                        self.search_query = val.to_string();
                    }
                    return self.navigate(Url::parse(SEARCH).unwrap(), true);
                }
                "bookmarks" => {
                    if let Some(tag) = field("tag") {
                        let t = tag.trim().trim_start_matches('#');
                        self.bookmarks_query = if t.is_empty() { String::new() } else { format!("#{t}") };
                        return self.navigate(Url::parse(BOOKMARKS).unwrap(), true);
                    } else if let Some(val) = field("q") {
                        self.bookmarks_query = val.to_string();
                        return self.navigate(Url::parse(BOOKMARKS).unwrap(), true);
                    }
                }
                "history" => {
                    if let Some(val) = field("q") {
                        self.history_query = val.to_string();
                        return self.navigate(Url::parse(pages::HISTORY).unwrap(), true);
                    }
                }
                _ => {}
            }
        }
        self.navigate(url, true);
    }

    fn navigate(&mut self, url: Url, record_history: bool) {
        self.navigate_with(url, record_history, false, None);
    }

    /// Follow a link, submit a form or obey a script on the page shown:
    /// a navigation that page started, which matters to `SameSite` cookies.
    fn navigate_from_page(&mut self, url: Url, post: Option<(String, Vec<u8>)>) {
        let source = self.page.as_ref().map(|p| &p.url).or(self.current.as_ref());
        let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
        if !page_may_open_url(source, site_lock, &url) {
            diag::event(
                "ipc_policy_violation",
                &[
                    ("kind", "NavigateRequestSchemeBlocked".into()),
                    ("from", source.map(|u| diag::redact_log_url(&u.to_string())).unwrap_or_default()),
                    ("to", diag::redact_log_url(&url.to_string())),
                ],
            );
            self.show_toast("Blockerad av säkerhetspolicy");
            return;
        }
        self.from_page = self.page.as_ref().map(|p| p.url.clone()).or_else(|| self.current.clone());
        self.navigate_with(url, true, false, post);
    }

    fn navigate_with(&mut self, url: Url, record_history: bool, reload: bool, post: Option<(String, Vec<u8>)>) {
        self.navigate_document(url, record_history, reload, post, None);
    }

    fn navigate_document(&mut self, mut url: Url, record_history: bool, reload: bool, post: Option<(String, Vec<u8>)>, mut response: Option<Box<slop_net::Response>>) {
        diag::event(
            "navigate",
            &[
                ("url", diag::redact_log_url(&url.to_string())),
                ("reload", reload.to_string()),
                ("post", post.is_some().to_string()),
            ],
        );
        self.smooth_scroll.cancel();
        // Persist any typed form drafts before navigating away (unless submitting a form).
        if post.is_none() {
            if let Some(prev) = &self.page {
                drafts::save_dom_drafts(&prev.url, &prev.dom);
            }
        }
        // Automatically strip known tracking query parameters on top-level GET navigation.
        if response.is_none() && self.settings.strip_tracking_on_nav && post.is_none() && matches!(url.scheme(), "http" | "https") {
            let (clean, removed) = power::strip_tracking_params(&url);
            if removed > 0 {
                url = clean;
            }
        }
        // The browser's own pages take their forms and buttons as
        // addresses with a query or POST body (e.g. `about:passwords` manual
        // add uses POST so credentials never appear in a URL or log): only
        // from that page itself, never from a link elsewhere.
        if url.scheme() == "about" && (url.query().is_some() || post.is_some()) {
            let page = Url::parse(&format!("about:{}", url.path())).unwrap_or(url.clone());
            let from_itself = self.current.as_ref().is_some_and(|c| c.without_fragment() == page) && !self.loading;
            if from_itself {
                let post_body = post
                    .as_ref()
                    .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned());
                let payload = post_body
                    .as_deref()
                    .unwrap_or_else(|| url.query().unwrap_or_default());
                if url.path() == "https-only" {
                    let fields = settings::form_pairs(payload);
                    if let Some((_, token)) = fields.iter().find(|(k, _)| k == "proceed")
                        && let Some((http_url, pending_post)) = self.https_only.consume_proceed(token)
                    {
                        diag::event(
                            "https_only_proceed",
                            &[("url", diag::redact_log_url(&http_url.to_string()))],
                        );
                        self.navigate_with(http_url, false, false, pending_post);
                        return;
                    }
                    return self.navigate_with(Url::parse(NEW_TAB).unwrap(), false, false, None);
                }
                self.internal_action(url.path(), payload);
                let y = self.scroll_y;
                self.navigate_with(page, false, false, None);
                self.scroll_y = y;
                return;
            }
            return self.navigate_with(page, record_history, false, None);
        }
        // HTTPS-Only mode: upgrade plain HTTP navigations or present the interstitial warning.
        let mut https_upgrade_origin: Option<(Url, Url)> = None;
        let mut https_allowed_hp: Option<https_only::HostPort> = None;
        match self.https_only.decide(self.settings.https_only, &url, post.is_some(), response.is_some(), self.navigation) {
            https_only::Decision::Allow => {}
            https_only::Decision::AllowOnce(hp) | https_only::Decision::AllowRedirect(hp) => {
                https_allowed_hp = Some(hp);
            }
            https_only::Decision::Upgrade { http_url, https_url } => {
                diag::event(
                    "https_only_upgrade",
                    &[
                        ("from", diag::redact_log_url(&http_url.to_string())),
                        ("to", diag::redact_log_url(&https_url.to_string())),
                    ],
                );
                url = https_url.clone();
                // Never hand a pre-fetched plain-HTTP response to the upgraded HTTPS load.
                response = None;
                https_upgrade_origin = Some((http_url, https_url));
            }
            https_only::Decision::Warn { http_url, reason } => {
                self.from_page = None;
                if record_history {
                    if let Some(previous) = self.current.take()
                        && previous.without_fragment().to_string() != HTTPS_ONLY
                    {
                        self.history.push(previous);
                    }
                    self.forward.clear();
                }
                self.show_https_only_interstitial(http_url, reason, post);
                return;
            }
        }
        let initiator = self.from_page.take();
        self.remember_scroll();
        // A link to another part of the same page only scrolls.
        let same_document = !reload
            && post.is_none()
            && url.fragment().is_some()
            && self.current.as_ref().is_some_and(|c| c.without_fragment() == url.without_fragment())
            && self.page.as_ref().is_some_and(|p| p.url.without_fragment() == url.without_fragment());
        if record_history {
            if let Some(previous) = self.current.take()
                && previous.without_fragment().to_string() != HTTPS_ONLY
            {
                self.history.push(previous);
            }
            self.forward.clear();
        }
        if same_document {
            self.address = url.to_string();
            self.current = Some(url.clone());
            self.editing = false;
            let fragment = url.fragment().unwrap_or("").to_string();
            if !self.scroll_to_fragment(&fragment) {
                self.pending_fragment = Some(fragment);
            }
            return;
        }
        if !reload && post.is_none() && !self.loading && self.reader_origin.is_none() {
            if let Some(prev_page) = self.page.take() {
                if bfcache::BfCache::<Page>::is_eligible(&prev_page.url) {
                    let bytes = prev_page.approx_bytes();
                    self.bfcache.store_sized(prev_page.url.clone(), prev_page, self.scroll_y, bytes);
                } else {
                    self.page = Some(prev_page);
                }
            }
        }
        self.pending_fragment = url.fragment().map(str::to_string);
        self.current = Some(url.clone());
        self.committed_origin = exact_origin_for(&url);
        self.address = url.to_string();
        self.editing = false;
        self.site_popover = false;
        self.palette = None;
        self.js_dialog = None;
        self.audible = false;
        if self.fullscreen {
            self.set_fullscreen(false, None);
        }
        self.zapper_mode = false;
        self.hints = None;
        self.prev_scroll_y = None;
        self.zapped_nodes.clear();
        self.reader_origin = None;
        self.favicon = if url.scheme() == "about" {
            icons::app_icon_image()
        } else {
            url.host().and_then(|h| self.favicon_cache.get(&h.to_ascii_lowercase()).cloned())
        };
        self.next_navigation += 1;
        self.navigation = self.next_navigation;
        if let Some((http_url, https_url)) = https_upgrade_origin {
            self.https_only.arm_upgrade(self.navigation, http_url, https_url);
        } else if let Some(hp) = https_allowed_hp {
            self.https_only.arm_allowed_nav(self.navigation, hp);
        } else if url.without_fragment().to_string() != HTTPS_ONLY {
            self.https_only.clear_for_navigation();
        }
        self.console.clear();
        self.devtools.on_navigation();
        // A new document: the old one's own history entries are plain ones now.
        self.page_back = 0;
        self.page_forward = 0;
        if let Some(page) = self.internal_page(&url) {
            // The browser's own pages are made here, with nothing to load.
            self.remote = None;
            self.remote_title = None;
            self.remote_hover_url = None;
            self.remote_doc_height = 0.0;
            self.address = shown_address(&url);
            if let Some(hub) = self.debugger_hub.take() {
            hub.shutdown();
        }
        self.page_events = None;
            self.live = false;
            self.load_info = LoadInfo::default();
            self.set_title(page.title.as_deref().unwrap_or_default());
            return self.show(page);
        }
        if self.multiprocess && matches!(url.scheme(), "http" | "https") {
            self.navigate_remote(url, reload, post, initiator, response);
            return;
        }
        self.remote = None;
        self.remote_title = None;
        self.remote_hover_url = None;
        self.remote_doc_height = 0.0;
        // Paint holding: keep the current page visible until the new page's
        // preview or final document arrives, instead of flashing a "Laddar…"
        // placeholder screen between navigations. The tab spinner, stop icon,
        // progress bar and subtle corner status pill give immediate feedback.
        self.loading = true;
        self.hovered = None;
        self.focus = None;
        self.selection = None;
        self.press = None;

        let navigation = self.navigation;
        let client = self.active_client();
        let proxy = self.proxy.clone();
        self.load_info = LoadInfo { started: Some(Instant::now()), stats_start: self.client.stats(), stage: "Hämtar sidan", done: 0.05, ..LoadInfo::default() };
        let reporter = proxy.clone();
        let progress: ProgressFn = Arc::new(move |stage, done| {
            let _ = reporter.send_event(UserEvent::Progress { navigation, stage, done });
        });
        // The preview's pictures start loading with it; the same loader
        // takes the rest once the page has loaded.
        let early: Arc<Mutex<Option<ImageLoader>>> = Arc::default();
        let (previewer, preview_client, preview_loader) = (proxy.clone(), client.clone(), early.clone());
        let preview: PreviewFn = Arc::new(move |page, pictures, options| {
            if previewer.send_event(UserEvent::Preview { navigation, page }).is_ok() {
                let images = ImageLoader::new(preview_client.clone(), options.clone(), previewer.clone(), navigation);
                images.request(pictures);
                *preview_loader.lock().unwrap() = Some(images);
            }
        });
        let host = url.host().unwrap_or("");
        let scripts = self.scripts && !self.settings.is_js_disabled(host);
        let viewport = self.viewport_css();
        script::set_device_pixel_ratio(self.page_scale());
        self.load_viewport = viewport;
        self.typed = None;
        self.frame_focus = None;
        self.js_dialog = None;
        self.request_redraw();
        let how = LoadOptions { reload, scripts, viewport, post, wait: Wait::None, frames: true, window: true, progress: Some(progress), preview: Some(preview), video_threads: true, initiator, frame: false, hard: std::mem::take(&mut self.hard_reload) };
        // Dropping the old sender ends the previous page's script thread.
        let (sender, events) = mpsc::channel();
        self.page_events = Some(sender);
        self.live = false;
        let session = self.session;
        let download_dir = self.settings.downloads();
        let referrer = self.current.as_ref().filter(|c| c.scheme().starts_with("http")).map(Url::to_string);
        spawn_script_thread(move || {
            let load_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                script::set_thread_storage_session(session);
                load(&client, &url, how)
            }))
            .unwrap_or_else(|payload| Err(format!("Fliken kraschade under laddning: {}", panic_message(payload))));
            match load_result {
                Ok(Loaded { download: Some((name, body)), .. }) => {
                    if downloads::is_executable(&name) {
                        let _ = proxy.send_event(UserEvent::ConfirmExecutableDownload { navigation, id: 0, url, referrer, name, body });
                    } else {
                        let result = downloads::save_with_source(&download_dir, &name, &body, Some(&url.to_string()), referrer.as_deref())
                            .map(|p| (p, body.len() as u64))
                            .map_err(|e| e.to_string());
                        let _ = proxy.send_event(UserEvent::Downloaded { navigation, id: 0, url, name, result });
                    }
                }
                Ok(mut loaded) => {
                    // The page itself goes to the window; its scripts stay here.
                    let host = loaded.host.take();
                    let shown = Page {
                        url: loaded.page.url.clone(),
                        base: loaded.page.base.clone(),
                        dom: loaded.page.dom.clone(),
                        sheets: std::mem::take(&mut loaded.page.sheets),
                        title: loaded.page.title.clone(),
                        images: std::mem::take(&mut loaded.page.images),
                        backgrounds: std::mem::take(&mut loaded.page.backgrounds),
                        web_fonts: std::mem::take(&mut loaded.page.web_fonts),
                        timeline: Default::default(),
                        dom_version: loaded.page.dom_version,
                        custom_highlights: std::mem::take(&mut loaded.page.custom_highlights),
                        svg_rules: std::cell::OnceCell::new(),
                        uses_cq_sheets: std::cell::Cell::new(None),
                    };
                    let live = host.as_ref().is_some_and(|h| h.is_live());
                    // What comes after the page is shown starts after the window has
                    // it, so that nothing arrives for the preview instead.
                    let already_fonts: Vec<(String, bool, bool)> = shown.web_fonts.iter().map(|f| (f.family.clone(), f.bold, f.italic)).collect();
                    let later = Page { images: HashMap::new(), backgrounds: HashMap::new(), web_fonts: Vec::new(), dom: shown.dom.clone(), sheets: shown.sheets.clone(), url: shown.url.clone(), base: shown.base.clone(), title: None, timeline: Default::default(), dom_version: shown.dom_version, custom_highlights: Vec::new(), svg_rules: std::cell::OnceCell::new(), uses_cq_sheets: std::cell::Cell::new(None) };
                    let phases = std::mem::take(&mut loaded.phases);
                    let csp_for_later = loaded.csp.clone();
                    if proxy.send_event(UserEvent::Loaded { navigation, result: Ok(shown), live, phases }).is_ok() {
                        let early = early.lock().unwrap_or_else(|e| e.into_inner()).take();
                        let images = early.unwrap_or_else(|| ImageLoader::new(client.clone(), loaded.options.clone(), proxy.clone(), navigation));
                        images.request(std::mem::take(&mut loaded.pending_images));
                        images.later(later, loaded.sheet_urls.clone(), already_fonts, scripts, viewport, live, csp_for_later);
                        if live {
                            loaded.host = host;
                            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                serve(loaded, events, &proxy, navigation, &images);
                            })) {
                                let msg = format!("Fliken kraschade: {}", panic_message(payload));
                                let _ = proxy.send_event(UserEvent::Loaded { navigation, result: Err(msg), live: false, phases: Vec::new() });
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = proxy.send_event(UserEvent::Loaded { navigation, result: Err(e), live: false, phases: Vec::new() });
                }
            }
        });
    }

    /// Show the HTTPS-Only mode warning interstitial with a browser-minted
    /// single-use proceed token for `http_url`.
    fn show_https_only_interstitial(
        &mut self,
        http_url: Url,
        reason: https_only::WarnReason,
        post: Option<(String, Vec<u8>)>,
    ) {
        diag::event(
            "https_only_interstitial",
            &[("url", diag::redact_log_url(&http_url.to_string()))],
        );
        self.loading = false;
        self.live = false;
        self.remote = None;
        self.remote_title = None;
        self.remote_hover_url = None;
        self.remote_doc_height = 0.0;
        if let Some(hub) = self.debugger_hub.take() {
            hub.shutdown();
        }
        self.page_events = None;
        self.js_dialog = None;
        self.hovered = None;
        self.focus = None;
        self.selection = None;
        self.press = None;
        self.site_popover = false;
        self.palette = None;
        self.zapper_mode = false;
        self.hints = None;
        self.reader_origin = None;
        self.load_info = LoadInfo::default();
        self.next_navigation += 1;
        self.navigation = self.next_navigation;
        let previous = self.history.last().cloned();
        let theme = self.theme();
        let shown_addr = security_ui::safe_display_url(&http_url);
        let page = {
            let pending = self.https_only.open_interstitial(http_url, reason, post, previous.as_ref());
            pages::https_only_page(pending, &theme)
        };
        let interstitial_url = Url::parse(HTTPS_ONLY).unwrap();
        self.current = Some(interstitial_url.clone());
        self.committed_origin = exact_origin_for(&interstitial_url);
        self.address = shown_addr;
        self.editing = false;
        self.favicon = icons::app_icon_image();
        self.set_title(page.title.as_deref().unwrap_or("HTTPS-Only-läge"));
        self.show(page);
    }

    /// The browser's own pages: the new tab page, history, downloads, settings and errors.
    fn internal_page(&self, url: &Url) -> Option<Page> {
        let theme = self.theme();
        match url.to_string().as_str() {
            NEW_TAB => Some(pages::new_tab_page(&self.visits, &self.bookmarks, &theme, &build_info(), self.available_update.as_ref())),
            BOOKMARKS => Some(pages::bookmarks_page(
                &self.bookmarks,
                &self.page_index,
                &self.bookmarks_query,
                self.bookmarks_notice.as_deref(),
                &theme,
            )),
            "about:history" => Some(pages::history_page(&self.visits, &self.page_index, &self.history_query, &theme)),
            SEARCH => Some(pages::search_page(
                &self.page_index,
                &self.bookmarks,
                &self.visits,
                &self.search_query,
                self.settings.fulltext_index,
                &theme,
            )),
            DOWNLOADS => Some(pages::downloads_page(&self.downloads, &theme)),
            PASSWORDS => Some(pages::passwords_page(
                &self.passwords,
                self.settings.password_manager,
                &self.passwords_query,
                self.passwords_reveal,
                self.passwords_notice.as_deref(),
                &theme,
            )),
            SETTINGS => Some(pages::settings_page(&self.settings, self.settings_notice.as_deref(), &theme)),
            HTTPS_ONLY => Some(match self.https_only.active_interstitial() {
                Some(pending) => pages::https_only_page(pending, &theme),
                None => pages::https_only_status_page(self.settings.https_only, &theme),
            }),
            bugreport::ERRORS => Some(bugreport::errors_page(&theme)),
            _ => None,
        }
    }

    /// Fetch the favicon for `page` on a background thread (non-blocking, cached by host).
    fn fetch_favicon_for(&self, page: &Page, navigation: u64) {
        let Some(host) = page.url.host().map(|h| h.to_ascii_lowercase()) else { return };
        if self.favicon_cache.contains_key(&host) {
            return;
        }
        let Some(icon_url) = favicon_url(&page.dom, &page.base) else { return };
        let client = self.active_client();
        let proxy = self.proxy.clone();
        let mut options = RequestOptions::default();
        options.destination = slop_net::Destination::Image;
        options = options.with_referrer(&page.url);
        std::thread::spawn(move || {
            let Ok(resp) = client.get_with(&icon_url, &options) else { return };
            if !resp.is_success() || resp.body.is_empty() || resp.body.len() > 2 * 1024 * 1024 {
                return;
            }
            let Some(pic) = view::Picture::decode(&resp.body) else { return };
            if pic.image.width == 0 || pic.image.height == 0 {
                return;
            }
            let _ = proxy.send_event(UserEvent::Favicon { navigation, host, image: Arc::unwrap_or_clone(pic.image) });
        });
    }

    /// A button or form on about:bookmarks, about:history, about:downloads, about:passwords or about:settings.
    fn internal_action(&mut self, page: &str, query: &str) {
        let fields = settings::form_pairs(query);
        let field = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        match page {
            "bookmarks" => {
                self.bookmarks_notice = None;
                if let Some(tag) = field("tag") {
                    let t = tag.trim().trim_start_matches('#');
                    self.bookmarks_query = if t.is_empty() { String::new() } else { format!("#{t}") };
                } else if let Some(q) = field("q") {
                    self.bookmarks_query = q.to_string();
                } else if let Some(edit_url) = field("edit_tags_url") {
                    let folder = field("edit_tags_folder").unwrap_or("");
                    let raw_tags = field("edit_tags").unwrap_or("");
                    if self.bookmarks.set_tags(edit_url, folder, raw_tags) {
                        let norm = profile::normalize_tags(raw_tags);
                        let msg = if norm.is_empty() {
                            "Taggar borttagna från bokmärket.".to_string()
                        } else {
                            format!("Sparade taggar: {}", norm.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" "))
                        };
                        self.bookmarks_notice = Some(msg);
                        self.show_toast("Taggar sparade");
                    }
                } else if let Some(remove) = field("remove") {
                    let removed = match field("folder") {
                        Some(folder) => self.bookmarks.remove_in_folder(remove, folder),
                        None => self.bookmarks.remove_in_folder(remove, "") || self.bookmarks.remove(remove),
                    };
                    if removed {
                        self.bookmarks_notice = Some("Bokmärket togs bort.".into());
                        self.show_toast("Bokmärke borttaget");
                    }
                } else if let Some(folder) = field("open_folder") {
                    let urls = self.bookmarks.folder_urls(folder);
                    let mut opened = 0usize;
                    for raw in urls {
                        if let Ok(u) = Url::parse(&raw) {
                            self.open_tab(Some(u), false);
                            opened += 1;
                        }
                    }
                    if opened > 0 {
                        let msg = format!("Öppnade {opened} flikar från ”{folder}”.");
                        self.bookmarks_notice = Some(msg.clone());
                        self.show_toast(msg);
                    }
                } else if let Some(folder) = field("remove_folder") {
                    let n = self.bookmarks.remove_folder(folder);
                    if n > 0 {
                        let msg = format!("Tog bort mappen ”{folder}” ({n} bokmärken).");
                        self.bookmarks_notice = Some(msg.clone());
                        self.show_toast(msg);
                    }
                } else if let Some(raw_url) = field("add_url") {
                    let trimmed = raw_url.trim();
                    let title = field("add_title").unwrap_or("").trim();
                    let tags = profile::normalize_tags(field("add_tags").unwrap_or(""));
                    match parse_user_url(trimmed) {
                        Ok(u) if matches!(u.scheme(), "http" | "https") => {
                            let url_str = u.to_string();
                            if self.bookmarks.add_with_tags(&url_str, title, "", tags) {
                                self.bookmarks_notice = Some(format!("Lade till bokmärke: {url_str}"));
                                self.show_toast("Bokmärke sparat");
                            } else {
                                self.bookmarks_notice = Some("Adressen finns redan bland dina bokmärken.".into());
                            }
                        }
                        _ => {
                            self.bookmarks_notice = Some("Ange en giltig webbadress (https://… eller http://…).".into());
                        }
                    }
                } else if field("import").is_some() {
                    let proxy = self.proxy.clone();
                    let _ = std::thread::Builder::new().name("bookmarks-import".into()).spawn(move || {
                        let picked = forms::pick_html_file_dialog();
                        let _ = proxy.send_event(UserEvent::BookmarksImportFile(picked));
                    });
                    self.show_toast("Välj bookmarks.html …");
                } else if field("export").is_some() {
                    self.export_bookmarks_html();
                }
            }
            "history" => {
                if let Some(q) = field("q") {
                    self.history_query = q.to_string();
                } else if let Some(remove) = field("remove") {
                    if self.visits.remove(remove) {
                        self.visits.save();
                        if self.page_index.remove(remove) {
                            self.page_index.save();
                        }
                        self.show_toast("Borttagen ur historiken");
                    }
                }
            }
            "search" => {
                if let Some(q) = field("q") {
                    self.search_query = q.to_string();
                }
            }
            "downloads" => {
                let path = |id: Option<&str>| self.downloads.get(id?.parse().ok()?).filter(|d| matches!(d.state, downloads::State::Done { .. }))?.path.clone();
                if let Some(p) = path(field("open")) {
                    self.open_download(&p);
                } else if let Some(p) = path(field("show")) {
                    downloads::show_in_folder(&p);
                } else if field("clear").is_some() {
                    self.downloads.clear();
                    self.downloads.save();
                    self.download_bar = None;
                }
            }
            "passwords" => {
                self.passwords_notice = None;
                if let Some(enabled) = field("enabled") {
                    match enabled {
                        "on" => {
                            self.settings.password_manager = true;
                            self.settings.save();
                            self.passwords_notice = Some("Inbyggd lösenordshanterare aktiverad.".into());
                        }
                        "off" => {
                            self.settings.password_manager = false;
                            self.settings.save();
                            self.dismiss_pending_password_save_dialog();
                            self.passwords_notice = Some("Inbyggd lösenordshanterare avstängd.".into());
                        }
                        _ => {}
                    }
                } else if let Some(q) = field("q") {
                    self.passwords_query = q.to_string();
                    self.passwords_reveal = None;
                } else if let Some(rev) = field("reveal") {
                    self.passwords_reveal = if rev == "none" { None } else { rev.parse::<usize>().ok() };
                } else if let Some(idx_str) = field("remove") {
                    if let Ok(idx) = idx_str.parse::<usize>() && self.passwords.remove_sorted_index(idx) {
                        self.passwords.save();
                        self.passwords_reveal = None;
                        self.passwords_notice = Some("Inloggningen togs bort.".into());
                    }
                } else if let Some(origin_raw) = field("add_origin") {
                    let user = field("add_user").unwrap_or("").trim();
                    let pass = field("add_pass").unwrap_or("");
                    if let Some(origin) = passwords::normalize_origin(origin_raw) {
                        if pass.is_empty() {
                            self.passwords_notice = Some("Ange ett lösenord för att spara.".into());
                        } else {
                            self.passwords.save_credential(&origin, user, pass);
                            self.passwords.save();
                            self.passwords_reveal = None;
                            self.passwords_notice = Some(format!("Lösenord sparat för {origin}."));
                        }
                    } else {
                        self.passwords_notice = Some("Ogiltigt ursprung — använd https://… eller lokal adress (localhost / 127.0.0.1).".into());
                    }
                } else if let Some(origin) = field("never") {
                    if let Some(norm) = passwords::normalize_origin(origin) && self.passwords.add_never(&norm) {
                        self.passwords.save();
                        self.passwords_notice = Some(format!("Sparar aldrig lösenord för {norm}."));
                    }
                } else if let Some(origin) = field("unnever") {
                    if self.passwords.remove_never(origin) {
                        self.passwords.save();
                        self.passwords_notice = Some(format!("Lösenordssparande tillåtet igen för {origin}."));
                    }
                } else if field("clear") == Some("all") {
                    self.passwords.clear_all();
                    self.passwords.save();
                    self.passwords_reveal = None;
                    self.passwords_notice = Some("Alla sparade lösenord har rensats.".into());
                }
            }
            "settings" => {
                if let Some(host) = field("unpause") {
                    self.settings.adblock_paused.retain(|h| h != &host.to_ascii_lowercase());
                    self.settings.save();
                    adblock::set_paused_hosts(&self.settings.adblock_paused);
                    self.settings_notice = Some(format!("Annonsblockerare återaktiverad för {host}."));
                    return;
                }
                match field("clear") {
                    Some("history") => {
                        self.visits.clear();
                        self.visits.save();
                        self.page_index.clear();
                        self.page_index.save();
                        self.settings_notice = Some("Historiken och sökindexet har rensats.".into());
                    }
                    Some("page_index") => {
                        self.page_index.clear();
                        self.page_index.save();
                        self.settings_notice = Some("Det lokala sökindexet har rensats.".into());
                    }
                    Some("cookies") => {
                        self.client.clear_cookies();
                        self.containers.clear_all_cookies();
                        self.client.clear_hsts();
                        self.client.clear_cache();
                        self.bfcache.clear();
        drafts::clear_all();
                        for t in &mut self.tabs {
                            t.bfcache.clear();
                        }
                        script::clear_site_storage();
                        self.settings_notice = Some("Cookies, webbplatsdata och cache har rensats.".into());
                    }
                    Some(_) => {}
                    None => {
                        let (zoom, old_text_only, blocking, old_theme, old_density, old_vtabs, old_vmode) = (
                            self.settings.zoom,
                            self.settings.zoom_text_only,
                            self.settings.adblock,
                            self.settings.theme,
                            self.settings.density,
                            self.settings.vertical_tabs,
                            self.settings.vertical_tabs_mode,
                        );
                        self.settings.apply_form(query);
                        self.settings.save();
                        self.client.set_send_gpc(self.settings.send_gpc);
                        self.containers.set_send_gpc(self.settings.send_gpc);
                        media::set_autoplay_policy(self.settings.autoplay);
                        usercss::set_hide_cookie_banners(self.settings.hide_cookie_banners);
                        usercss::set_smart_dark_mode(self.settings.smart_dark_mode);
                        self.smooth_scroll.enabled = self.settings.smooth_scroll;
                        if !self.settings.ctrl_tab_mru {
                            self.tab_mru.cancel_cycle();
                        }
                        if !self.settings.https_only {
                            self.https_only.clear_all();
                            for t in &mut self.tabs {
                                t.https_only.clear_all();
                            }
                        }
                        if !self.settings.password_manager {
                            self.dismiss_pending_password_save_dialog();
                        }
                        if self.settings.adblock != blocking {
                            adblock::start(self.settings.adblock, false);
                        }
                        if self.settings.theme != old_theme || self.settings.density != old_density {
                            self.apply_theme_and_density();
                        }
                        if self.settings.vertical_tabs != old_vtabs || self.settings.vertical_tabs_mode != old_vmode || self.settings.density != old_density {
                            self.apply_vertical_tabs_change();
                        }
                        // A new default zoom applies to the tabs still at the old one.
                        if self.settings.zoom != zoom {
                            let (old, new) = (zoom as f32 / 100.0, self.settings.zoom as f32 / 100.0);
                            if (self.zoom - old).abs() < 0.01 {
                                self.zoom = new;
                            }
                            for t in self.tabs.iter_mut().filter(|t| (t.zoom - old).abs() < 0.01) {
                                t.zoom = new;
                            }
                        }
                        if self.settings.zoom != zoom || self.settings.zoom_text_only != old_text_only {
                            self.apply_zoom_mode_change();
                        }
                        self.settings_notice = Some("Inställningarna sparades.".into());
                    }
                }
            }
            _ => {}
        }
    }

    /// Save what `url` leads to in the downloads folder (Save link, Save image).
    fn download(&mut self, url: Url) {
        let guess = downloads::file_name(None, &url, "");
        let id = self.downloads.start(&url.to_string(), &guess);
        self.download_bar = Some(id);
        let (client, proxy, dir) = (self.client.clone(), self.proxy.clone(), self.settings.downloads());
        let mut options = RequestOptions::default();
        if let Some(page) = self.current.as_ref().filter(|c| c.scheme().starts_with("http")) {
            options = options.with_referrer(page);
        }
        let referrer = self.current.as_ref().filter(|c| c.scheme().starts_with("http")).map(Url::to_string);
        std::thread::spawn(move || {
            match client.get_with(&url, &options) {
                Ok(r) if r.is_success() => {
                    let mime = r.content_type().unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                    let name = downloads::file_name(r.headers.get("content-disposition"), &r.url, &mime);
                    if downloads::is_executable(&name) {
                        let _ = proxy.send_event(UserEvent::ConfirmExecutableDownload { navigation: 0, id, url: r.url, referrer, name, body: r.body });
                        return;
                    }
                    let result = downloads::save_with_source(&dir, &name, &r.body, Some(&r.url.to_string()), referrer.as_deref())
                        .map(|p| (p, r.body.len() as u64))
                        .map_err(|e| e.to_string());
                    let _ = proxy.send_event(UserEvent::Downloaded { navigation: 0, id, url, name, result });
                }
                Ok(r) => {
                    let _ = proxy.send_event(UserEvent::Downloaded { navigation: 0, id, url, name: guess, result: Err(format!("servern svarade {}", r.status)) });
                }
                Err(e) => {
                    let _ = proxy.send_event(UserEvent::Downloaded { navigation: 0, id, url, name: guess, result: Err(e.to_string()) });
                }
            }
        });
        self.request_redraw();
    }

    /// A download ended: note it, show it on the bar, and send the tab that
    /// was loading it (if one was) to the downloads list.
    fn downloaded(&mut self, navigation: u64, id: u64, url: Url, name: String, result: Result<(PathBuf, u64), String>) {
        let id = if id == 0 { self.downloads.start(&url.to_string(), &name) } else { id };
        self.downloads.finish(id, result);
        self.downloads.save();
        self.download_bar = Some(id);
        let leave = |app: &mut App| {
            // Not back to the page before: a page that started the download
            // from a script would start it again.
            app.loading = false;
            app.current = None;
            app.navigate(Url::parse(DOWNLOADS).unwrap(), false);
        };
        if navigation != 0 && navigation == self.navigation {
            leave(self);
        } else if let Some(i) = self.tabs.iter().position(|t| navigation != 0 && t.navigation == navigation) {
            self.in_tab(i, leave);
        } else if self.current.as_ref().is_some_and(|c| c.to_string() == DOWNLOADS) {
            let y = self.scroll_y;
            self.navigate(Url::parse(DOWNLOADS).unwrap(), false);
            self.scroll_y = y;
        }
        self.request_redraw();
    }

    /// Prompt before saving a downloaded executable file.
    fn prompt_executable_download(&mut self, navigation: u64, id: u64, url: Url, referrer: Option<String>, name: String, body: Vec<u8>) {
        let host = url.host().map(security_ui::safe_display_host).unwrap_or_else(|| "okänd källa".to_string());
        let size = downloads::format_size(body.len() as u64);
        let msg = format!(
            "Filen \"{name}\" ({size}) från {host} är en körbar filtyp som kan skada datorn.\n\nVill du ändå spara den?"
        );
        let (dlg, rx) = dialog::ModalDialog::browser_confirm(
            "Säkerhetsvarning — körbar fil",
            msg,
            "Spara ändå",
            "Avbryt",
        );
        self.security_dialog = Some((
            dlg,
            rx,
            PendingSecurityAction::SaveExecutable { navigation, id, url, referrer, name, body },
        ));
        self.request_redraw();
    }

    /// Open a downloaded file, asking first if it is an executable file type.
    fn open_download(&mut self, path: &std::path::Path) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
        if downloads::is_executable(&name) {
            let msg = format!(
                "Filen \"{name}\" är en körbar filtyp. SlopBrowse kör aldrig program direkt — vill du visa den i sin mapp i stället?"
            );
            let (dlg, rx) = dialog::ModalDialog::browser_confirm(
                "Säkerhetsvarning — körbar fil",
                msg,
                "Visa i mapp",
                "Avbryt",
            );
            self.security_dialog = Some((dlg, rx, PendingSecurityAction::OpenExecutable { path: path.to_path_buf() }));
            self.request_redraw();
        } else {
            downloads::open(path);
        }
    }

    fn finish_security_dialog(&mut self, accepted: bool, action: PendingSecurityAction) {
        match action {
            PendingSecurityAction::SaveExecutable { navigation, id, url, referrer, name, body } => {
                if accepted {
                    let dir = self.settings.downloads();
                    let result = downloads::save_with_source(&dir, &name, &body, Some(&url.to_string()), referrer.as_deref())
                        .map(|p| (p, body.len() as u64))
                        .map_err(|e| e.to_string());
                    self.downloaded(navigation, id, url, name, result);
                } else {
                    self.downloaded(navigation, id, url, name, Err("Avbruten av användaren".into()));
                }
            }
            PendingSecurityAction::OpenExecutable { path } => {
                if accepted {
                    downloads::show_in_folder(&path);
                }
            }
            PendingSecurityAction::SubmitInsecureForm { page_url, url, post } => {
                if accepted {
                    drafts::clear_url(&page_url);
                    self.navigate_from_page(url, post);
                }
            }
            PendingSecurityAction::SavePassword { origin, username, password } => {
                if accepted && self.settings.password_manager {
                    let updated = self.passwords.has_username(&origin, &username);
                    self.passwords.save_credential(&origin, &username, &password);
                    self.passwords.save();
                    let host = Url::parse(&origin).ok().and_then(|u| u.host().map(str::to_string)).unwrap_or(origin);
                    self.show_toast(if updated {
                        format!("Lösenord uppdaterat för {host}")
                    } else {
                        format!("Lösenord sparat för {host}")
                    });
                }
            }
        }
    }

    /// Compose the full accessibility tree (chrome + active document) for
    /// Windows UI Automation and `GET /a11y`.
    pub(crate) fn build_a11y_tree(&self) -> a11y::A11yTree {
        let win_w = self.canvas.width as f32;
        let win_h = self.canvas.height as f32;
        let active_title = self.tab_title(self.active);
        let window_title = if active_title.is_empty() {
            "SlopBrowse".to_string()
        } else {
            format!("{active_title} — SlopBrowse")
        };
        let mut tabs_info: Vec<(usize, String, chrome::Rect, bool)> = Vec::with_capacity(self.tabs.len());
        for i in 0..self.tabs.len() {
            let rect = self
                .chrome_geo
                .tabs
                .iter()
                .find(|(idx, _, _)| *idx == i)
                .map(|(_, r, _)| *r)
                .unwrap_or_default();
            tabs_info.push((i, self.tab_title(i), rect, i == self.active));
        }
        let nav_rect = |btn: view::Button| {
            self.chrome_geo
                .nav
                .iter()
                .find(|(b, _)| *b == btn)
                .map(|(_, r)| *r)
                .unwrap_or_default()
        };
        let active_dialog = if let Some((_, _, act)) = &self.security_dialog {
            let title = match act {
                PendingSecurityAction::SavePassword { .. } => "Spara lösenord?",
                PendingSecurityAction::SubmitInsecureForm { .. } => "Osäkert formulär (HTTP)",
                PendingSecurityAction::SaveExecutable { .. } | PendingSecurityAction::OpenExecutable { .. } => {
                    "Säkerhetsvarning — körbar fil"
                }
            };
            Some((title.to_string(), String::new()))
        } else if self.js_dialog.is_some() {
            Some(("Meddelande från sidan".to_string(), String::new()))
        } else {
            None
        };
        let toolbar_bottom = if self.fullscreen {
            0.0
        } else if self.chrome_geo.toolbar_bottom > 0.0 {
            self.chrome_geo.toolbar_bottom
        } else {
            self.toolbar_height() * self.scale()
        };
        let chrome_info = a11y::ChromeA11yInfo {
            window_title: &window_title,
            window_size: (win_w, win_h),
            toolbar_bottom,
            tabs: &tabs_info,
            new_tab_rect: self.chrome_geo.new_tab,
            back_rect: nav_rect(view::Button::Back),
            can_back: !self.history.is_empty() || self.page_back > 0,
            forward_rect: nav_rect(view::Button::Forward),
            can_forward: !self.forward.is_empty() || self.page_forward > 0,
            reload_rect: nav_rect(view::Button::Reload),
            loading: self.loading,
            address: &self.address,
            address_rect: self.chrome_geo.field_rect,
            editing_address: self.editing,
            bookmark_rect: self.chrome_geo.star,
            bookmarked: self.bookmarkable().is_some_and(|u| self.bookmarks.contains(&u)),
            menu_rect: self.chrome_geo.menu,
            active_dialog,
        };
        let owned_doc = if self.remote.is_some() {
            None
        } else {
            self.page.as_ref().map(|page| {
                a11y::build_document_snapshot(
                    &page.dom,
                    self.layout.as_ref().map(|(_, l)| l),
                    self.scroll_y,
                    (0.0, 0.0),
                    self.page_scale(),
                    self.focus,
                    page.title.as_deref().unwrap_or(""),
                )
            })
        };
        let doc_ref = if self.remote.is_some() {
            self.remote_a11y.as_ref()
        } else {
            owned_doc.as_ref()
        };
        a11y::compose_window_tree(&chrome_info, doc_ref)
    }

    fn sync_a11y(&mut self) {
        #[cfg(windows)]
        if self.uia.is_some() {
            let tree = self.build_a11y_tree();
            if let Some(uia) = &mut self.uia {
                uia.update_tree(tree);
            }
        }
    }

    fn handle_a11y_action(&mut self, node_id: u64, action: a11y::A11yAction) {
        use a11y::{A11yAction as A, ID_ADDRESS, ID_BACK, ID_BOOKMARK, ID_DOM_BASE, ID_FORWARD, ID_MENU, ID_NEW_TAB, ID_RELOAD, ID_TAB_BASE};
        if node_id < ID_DOM_BASE {
            match (node_id, action) {
                (ID_BACK, A::Invoke) => self.go_back(),
                (ID_FORWARD, A::Invoke) => self.go_forward(),
                (ID_RELOAD, A::Invoke) => {
                    if self.loading {
                        self.stop();
                    } else {
                        self.reload();
                    }
                }
                (ID_NEW_TAB, A::Invoke) => self.open_tab(None, true),
                (ID_BOOKMARK, A::Invoke) => self.toggle_bookmark(),
                (ID_MENU, A::Invoke) => self.open_app_menu(),
                (ID_ADDRESS, A::Focus) => self.begin_editing(),
                (ID_ADDRESS, A::SetValue(val)) => {
                    self.editing = false;
                    self.navigate_to_input(&val);
                }
                (id, A::Invoke) if (ID_TAB_BASE..ID_DOM_BASE).contains(&id) => {
                    let idx = (id - ID_TAB_BASE) as usize;
                    if idx < self.tabs.len() {
                        self.switch_to(idx);
                    }
                }
                _ => {}
            }
            self.sync_a11y();
            self.request_redraw();
            return;
        }
        let dom_node = node_id - ID_DOM_BASE;
        if let Some(remote) = &self.remote {
            let (code, value) = match action {
                A::Invoke => (slop_ipc::A11Y_ACTION_INVOKE, String::new()),
                A::Focus => (slop_ipc::A11Y_ACTION_FOCUS, String::new()),
                A::SetValue(v) => (slop_ipc::A11Y_ACTION_SET_VALUE, v),
                A::Toggle => (slop_ipc::A11Y_ACTION_TOGGLE, String::new()),
            };
            let _ = remote.send(&slop_ipc::BrowserToRenderer::A11yAction {
                navigation_id: self.navigation,
                dom_node,
                action: code,
                value,
            });
            return;
        }
        let node = dom_node as slop_html::NodeId;
        let valid = self.page.as_ref().is_some_and(|p| node < p.dom.nodes.len());
        if !valid {
            return;
        }
        match action {
            A::Invoke | A::Toggle => {
                if let (true, Some(events)) = (self.live, &self.page_events) {
                    let _ = events.send(PageEvent::Click(node, script::UiInit::default()));
                } else if let Some(page) = &mut self.page {
                    match forms::click(&mut page.dom, node) {
                        forms::Action::Focus(c) => {
                            self.focus_field(c);
                            self.relayout();
                        }
                        forms::Action::Changed(_) => self.relayout(),
                        forms::Action::Submit { form, submitter } => self.submit(form, submitter),
                        _ => {
                            if let Some(Ok(url)) = page.link_target(node) {
                                self.navigate_from_page(url, None);
                            }
                        }
                    }
                }
            }
            A::Focus => {
                self.focus_field(node);
                self.relayout();
            }
            A::SetValue(val) => {
                if let Some(page) = &mut self.page {
                    forms::set_value(&mut page.dom, node, &val);
                }
                if let (true, Some(events)) = (self.live, &self.page_events) {
                    self.typed_count += 1;
                    let _ = events.send(PageEvent::Input(node, val, self.typed_count));
                }
                self.relayout();
            }
        }
        self.sync_a11y();
    }

    /// Dismiss any open "Save password?" modal if the user turned the built-in
    /// password manager off.
    fn dismiss_pending_password_save_dialog(&mut self) {
        if matches!(self.security_dialog, Some((_, _, PendingSecurityAction::SavePassword { .. }))) {
            self.security_dialog = None;
        }
    }

    /// Ask the user whether to save or update submitted credentials for `origin`.
    fn prompt_save_password(&mut self, origin: String, username: String, password: String) {
        if !self.settings.password_manager {
            return;
        }
        let Some(origin) = passwords::normalize_origin(&origin) else { return };
        if password.is_empty() {
            return;
        }
        if self.passwords.is_never(&origin) || self.passwords.has_exact(&origin, &username, &password) {
            return;
        }
        // Do not clobber another pending security confirmation (e.g. executable warning).
        if self.security_dialog.is_some() {
            return;
        }
        let host = Url::parse(&origin)
            .ok()
            .and_then(|u| u.host().map(security_ui::safe_display_host))
            .unwrap_or_else(|| origin.clone());
        let updating = self.passwords.has_username(&origin, &username);
        let title = if updating { "Uppdatera sparat lösenord?" } else { "Spara lösenord?" };
        let user_line = if username.is_empty() {
            "(inget användarnamn)".to_string()
        } else {
            username.clone()
        };
        let msg = format!(
            "Vill du {} lösenordet för {user_line} på {host}?\n\nLösenord lagras krypterat lokalt på denna dator (hantera via about:passwords).",
            if updating { "uppdatera" } else { "spara" }
        );
        let (dlg, rx) = dialog::ModalDialog::browser_confirm(
            title,
            msg,
            if updating { "Uppdatera" } else { "Spara" },
            "Inte nu",
        );
        self.security_dialog = Some((
            dlg,
            rx,
            PendingSecurityAction::SavePassword { origin, username, password },
        ));
        self.request_redraw();
    }

    /// Autofill saved credentials for the active tab's current origin.
    /// When `overwrite` is `false` (automatic fill on page load), only empty
    /// fields are populated. When `overwrite` is `true` (`Ctrl+Shift+L` / menu),
    /// cycles through multiple saved accounts for the same origin.
    fn autofill_login(&mut self, overwrite: bool) {
        if !self.settings.password_manager {
            if overwrite {
                self.show_toast("Inbyggd lösenordshanterare är avstängd (about:settings)");
            }
            return;
        }
        let Some(origin) = self.current.as_ref().and_then(passwords::canonical_origin) else {
            if overwrite {
                self.show_toast("Lösenordsifyllning kräver HTTPS eller lokal värd");
            }
            return;
        };
        self.autofill_login_for_origin(&origin, overwrite);
    }

    fn autofill_login_for_origin(&mut self, origin: &str, overwrite: bool) {
        if !self.settings.password_manager {
            if overwrite {
                self.show_toast("Inbyggd lösenordshanterare är avstängd (about:settings)");
            }
            return;
        }
        let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
        // Never send plaintext credentials automatically without an explicit
        // user gesture (`overwrite == true`, e.g. `Ctrl+Shift+L` or menu click),
        // and always verify `committed_origin`, `current`, and `site_lock`.
        if !can_autofill_origin(
            self.settings.password_manager,
            self.committed_origin.as_deref(),
            self.current.as_ref(),
            site_lock,
            origin,
            overwrite,
        ) {
            if should_show_autofill_hint(
                self.settings.password_manager,
                self.committed_origin.as_deref(),
                self.current.as_ref(),
                site_lock,
                origin,
                overwrite,
                !self.passwords.for_origin(origin).is_empty(),
            ) {
                self.show_toast("Sparad inloggning finns — tryck Ctrl+Skift+L för att fylla i");
            }
            return;
        }
        let matches = self.passwords.for_origin(origin);
        if matches.is_empty() {
            if overwrite {
                self.show_toast("Inga sparade lösenord för den här sajten");
            }
            return;
        }
        let idx = if overwrite {
            let i = self.password_fill_index % matches.len();
            self.password_fill_index = (i + 1) % matches.len();
            i
        } else {
            0
        };
        let cred = matches[idx];
        let username = cred.username.clone();
        let password = cred.password.clone();
        let host = Url::parse(origin).ok().and_then(|u| u.host().map(str::to_string)).unwrap_or_else(|| origin.to_string());
        if let Some(remote) = &self.remote {
            if !remote.allows_origin(origin) {
                diag::event(
                    "ipc_policy_violation",
                    &[("kind", "AutofillSiteLockMismatch".into()), ("origin", origin.to_string())],
                );
                return;
            }
            let _ = remote.send(&slop_ipc::BrowserToRenderer::AutofillCredentials {
                navigation_id: self.navigation,
                username: username.clone(),
                password,
                overwrite,
            });
            if overwrite {
                let label = if username.is_empty() { host } else { format!("{username} ({host})") };
                self.show_toast(format!("Fyllde i inloggning för {label}"));
            }
        } else if let Some(page) = &mut self.page {
            let filled = forms::fill_login_form(&mut page.dom, &username, &password, overwrite);
            if let (true, Some(events)) = (self.live, &self.page_events) {
                let _ = events.send(PageEvent::AutofillCredentials {
                    username: username.clone(),
                    password,
                    overwrite,
                });
            }
            if !filled.is_empty() {
                self.relayout_keeping_styles();
                if overwrite {
                    let label = if username.is_empty() { host } else { format!("{username} ({host})") };
                    self.show_toast(format!("Fyllde i inloggning för {label}"));
                }
            } else if overwrite {
                self.show_toast("Inget inloggningsformulär hittades på sidan");
            }
        }
    }

    fn security_dialog_event(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
                if !self.modifiers.control_key() {
                    self.tab_mru.commit_cycle(self.active, self.tabs.len());
                }
                false
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x as f32, position.y as f32);
                self.request_redraw();
                true
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                let closed = self.security_dialog.as_mut().is_some_and(|(d, _, _)| d.on_click(self.cursor));
                if closed {
                    if let Some((_, rx, action)) = self.security_dialog.take() {
                        let accepted = matches!(rx.try_recv(), Ok((dialog::DialogReply::Confirm(true), _)));
                        self.finish_security_dialog(accepted, action);
                    }
                }
                self.request_redraw();
                true
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let ctrl = self.modifiers.control_key();
                let shift = self.modifiers.shift_key();
                let closed = self.security_dialog.as_mut().is_some_and(|(d, _, _)| d.on_key(&event.logical_key, event.text.as_deref(), ctrl, shift));
                if closed {
                    if let Some((_, rx, action)) = self.security_dialog.take() {
                        let accepted = matches!(rx.try_recv(), Ok((dialog::DialogReply::Confirm(true), _)));
                        self.finish_security_dialog(accepted, action);
                    }
                }
                self.request_redraw();
                true
            }
            WindowEvent::MouseWheel { .. } | WindowEvent::KeyboardInput { .. } | WindowEvent::MouseInput { .. } => true,
            _ => false,
        }
    }

    /// A click on the download bar: true if it was on it.
    fn click_download_bar(&mut self) -> bool {
        if self.download_bar.is_none() {
            return false;
        }
        let Some(hit) = self.chrome_geo.download_bar.hit(self.cursor.0, self.cursor.1) else { return false };
        let path = self.download_bar.and_then(|id| self.downloads.get(id)).and_then(|d| d.path.clone());
        match hit {
            Some(view::BarAction::Open) => {
                if let Some(p) = path {
                    self.open_download(&p);
                }
            }
            Some(view::BarAction::ShowInFolder) => path.iter().for_each(|p| downloads::show_in_folder(p)),
            Some(view::BarAction::All) => {
                self.download_bar = None;
                self.open_tab(Url::parse(DOWNLOADS).ok(), true);
            }
            Some(view::BarAction::Close) => self.download_bar = None,
            None => {}
        }
        self.request_redraw();
        true
    }

    fn show(&mut self, mut page: Page) {
        let restored = drafts::restore_dom_drafts(&page.url, &mut page.dom);
        if restored > 0 {
            self.show_toast(format!("Återställde {restored} formulärutkast"));
        }
        let spec_urls = speculate::extract_speculation_urls(&page.dom, &page.base);
        if !spec_urls.is_empty() {
            speculate::prefetch_urls(self.active_client(), spec_urls);
        }
        // Fonts are per page: start from the system fonts again.
        self.fonts = FontLibrary::new();
        register_fonts(&mut self.fonts, &page);
        self.scaled.clear();
        if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
            gpu.clear_page_cache();
        }
        // In the window, animations run from now on (preserving any timeline
        // handed off from the initial load settle window).
        if page.timeline.borrow().is_none() {
            *page.timeline.borrow_mut() = Some((Instant::now(), slop_style::Animations::new()));
        }
        self.page = Some(page);
        self.loading = false;
        self.element_scroll.clear();
        self.layout = None;
        self.layout_dirty = LayoutDirty::Full;
        self.kept_styles = None;
        self.sheets_version += 1;
        self.prepared_sheets = None;
        self.scroll_y = 0.0;
        self.hovered = None;
        self.focus = None;
        self.selection = None;
        self.press = None;
        self.set_cursor(CursorIcon::Default);
        self.request_redraw();
    }

    /// The element under the mouse pointer.
    fn element_under_cursor(&self) -> Option<slop_html::NodeId> {
        if self.point_in_chrome(self.cursor.0, self.cursor.1) {
            return None;
        }
        let (s, ps) = (self.scale(), self.page_scale());
        let left = self.sidebar_docked_width_px();
        let (x, y) = ((self.cursor.0 - left) / ps, (self.cursor.1 - self.toolbar_height() * s) / ps);
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let (_, layout) = self.layout.as_ref()?;
        layout.element_at_viewport(x, y, self.scroll_y)
    }

    /// Whether dragging from `node` should begin a text selection.
    /// Interactive controls (buttons, sliders, video players) and subtrees
    /// with `user-select: none` suppress drag selection so scrubbing sliders
    /// never highlights text and small pointer jitter never cancels clicks.
    fn node_allows_text_selection(&self, node: Option<slop_html::NodeId>) -> bool {
        if self.remote.is_some() {
            return false;
        }
        let Some(node) = node else { return true };
        if let Some((_, layout)) = &self.layout
            && let Some(styles) = &layout.styles
            && styles.get(node).and_then(|s| s.as_ref()).is_some_and(|s| s.user_select_none)
        {
            return false;
        }
        let Some(page) = &self.page else { return true };
        for anc in std::iter::successors(Some(node), |&n| page.dom.parent(n)) {
            let Some(e) = page.dom.element(anc) else { continue };
            if matches!(e.name.as_str(), "video" | "audio" | "button" | "input" | "select" | "textarea" | "canvas") {
                return false;
            }
            if let Some(role) = e.attr("role")
                && matches!(role, "slider" | "button" | "menuitem" | "switch" | "tab" | "progressbar" | "scrollbar")
            {
                return false;
            }
        }
        true
    }

    /// The live iframe under the pointer, and the pointer in the frame's
    /// own coordinates (CSS pixels from the top left of its content).
    fn frame_under_cursor(&self) -> Option<(slop_html::NodeId, f32, f32)> {
        if !self.live {
            return None;
        }
        let node = self.element_under_cursor()?;
        let page = self.page.as_ref()?;
        // Live frames are those that have sent a picture.
        if !page.dom.element(node).is_some_and(|e| e.is_html("iframe")) || !page.images.contains_key(&node) {
            return None;
        }
        let (_, layout) = self.layout.as_ref()?;
        let (s, ps) = (self.scale(), self.page_scale());
        let left = self.sidebar_docked_width_px();
        let (x, y) = ((self.cursor.0 - left) / ps, (self.cursor.1 - self.toolbar_height() * s) / ps);
        // The iframe's box: among the fixed boxes (viewport coordinates) or the page's.
        let (bx, by) = layout
            .fixed_boxes
            .iter()
            .find(|b| b.node == node)
            .map(|b| (b.x, b.y))
            .or_else(|| layout.boxes.iter().find(|b| b.node == node).map(|b| (b.x, b.y - self.scroll_y)))?;
        // Its content starts inside its border and padding.
        let inset = layout.styles.as_ref().and_then(|styles| styles.get(node)?.as_ref().map(|st| (st.border_width[3] + st.padding[3].resolve(0.0), st.border_width[0] + st.padding[0].resolve(0.0)))).unwrap_or((0.0, 0.0));
        Some((node, x - bx - inset.0, y - by - inset.1))
    }

    /// The cursor in page coordinates.
    fn page_point(&self) -> (f32, f32) {
        let (s, ps) = (self.scale(), self.page_scale());
        let left = self.sidebar_docked_width_px();
        ((self.cursor.0 - left) / ps, (self.cursor.1 - self.toolbar_height() * s) / ps + self.scroll_y)
    }

    /// Like page_point, but relative to the renderer viewport, including
    /// the inverse of any temporary projection used during fullscreen.
    fn remote_point(&self) -> (f32, f32) {
        let x = self.cursor.0 - self.sidebar_docked_width_px();
        let y = self.cursor.1 - self.toolbar_height() * self.scale();
        let (x, y) = self.fullscreen_fit.map_or((x, y), |fit| fit.unproject(x, y));
        (x / self.page_scale(), y / self.page_scale())
    }

    /// A click on the page: form controls, links, or the page's scripts.
    fn click_page(&mut self) {
        if self.editing {
            self.stop_editing();
        }
        if let Some(remote) = &self.remote {
            let (x_css, y_css) = self.remote_point();
            if y_css >= 0.0 {
                let m = self.modifiers;
                let modifiers = u8::from(m.control_key()) | u8::from(m.shift_key()) << 1 | u8::from(m.alt_key()) << 2 | u8::from(m.super_key()) << 3;
                if !remote.route_click(x_css, y_css, 0, modifiers) {
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::Click { x_css, y_css, button: 0, modifiers });
                }
            }
            return;
        }
        let node = self.element_under_cursor();
        if self.focus.take().is_some() {
            self.relayout();
        }
        // A click in a live iframe is that frame's, not the page's.
        self.frame_focus = None;
        if let Some((frame, x, y)) = self.frame_under_cursor()
            && let Some(events) = &self.page_events
        {
            self.frame_focus = Some(frame);
            let _ = events.send(PageEvent::Frame(frame, frames::ToFrame::Click { x, y }));
            return;
        }
        // A page with running scripts decides for itself what a click does.
        if self.live {
            if let (Some(node), Some(events)) = (node, &self.page_events) {
                let init = script::UiInit { detail: 1, ..self.ui_init(0) };
                if events.send(PageEvent::Click(node, init)).is_ok() {
                    return;
                }
            }
        }
        if let (Some(node), Some(page)) = (node, &mut self.page) {
            match forms::click(&mut page.dom, node) {
                forms::Action::Focus(control) => {
                    self.focus_field(control);
                    return self.relayout();
                }
                forms::Action::Changed(_) => return self.relayout(),
                forms::Action::Select(control) => {
                    self.open_select_menu(control);
                    return;
                }
                forms::Action::FilePicker(control) => {
                    let multiple = page.dom.attribute(control, "multiple").is_some();
                    self.open_file_picker(control, multiple);
                    return;
                }
                forms::Action::Submit { form, submitter } => return self.submit(form, submitter),
                forms::Action::None => {}
            }
        }
        let link_node = self.link_under_cursor();
        let blank = link_node
            .and_then(|n| self.page.as_ref()?.dom.attribute(n, "target"))
            .is_some_and(|t| t.eq_ignore_ascii_case("_blank"));
        let target = link_node.and_then(|n| self.page.as_ref()?.link_target(n));
        match target {
            // Ctrl+click opens in a new background tab; Shift+click opens Peek preview; target="_blank" opens in a foreground tab.
            Some(Ok(url)) if self.modifiers.control_key() => self.open_tab(Some(url), false),
            Some(Ok(url)) if self.modifiers.shift_key() => self.start_peek(url),
            Some(Ok(url)) if blank => self.open_tab(Some(url), true),
            Some(Ok(url)) => self.navigate_from_page(url, None),
            Some(Err(e)) => self.show(message_page(Url::parse("about:error").unwrap(), "Ogiltig länk", &e, "#c5221f")),
            None => {}
        }
    }

    /// Text under the selection rectangle (from the press to the cursor), as
    /// rectangles in page coordinates and the text itself, in reading order.
    fn selected(&mut self) -> (Vec<(f32, f32, f32, f32)>, String) {
        if self.selection.is_none() {
            return self.page_selected();
        }
        let (Some((a, b)), Some((_, layout))) = (self.selection, &self.layout) else { return (Vec::new(), String::new()) };
        // Reading order: the point higher up starts the selection.
        let (start, end) = if (a.1, a.0) <= (b.1, b.0) { (a, b) } else { (b, a) };
        let mut rects = Vec::new();
        let mut text = String::new();
        let mut last_baseline = f32::NAN;
        for item in layout.page_items() {
            let slop_layout::DisplayItem::Text { x, baseline, text: t, font, size, .. } = item else { continue };
            let renderer = self.fonts.get(*font);
            let m = renderer.font().v_metrics(*size);
            let (top, bottom) = (baseline - m.ascent, baseline + m.descent);
            if bottom < start.1 || top > end.1 {
                continue;
            }
            let chars: Vec<char> = t.chars().collect();
            // Character positions within the run.
            let mut edges = Vec::with_capacity(chars.len() + 1);
            let mut pen = *x;
            edges.push(pen);
            for &c in &chars {
                pen += renderer.advance(c, *size);
                edges.push(pen);
            }
            let first_line = start.1 >= top && start.1 <= bottom;
            let last_line = end.1 >= top && end.1 <= bottom;
            let from = if first_line { edges.iter().position(|&e| e > start.0).map_or(chars.len(), |p| p.saturating_sub(1)) } else { 0 };
            let to = if last_line { edges.iter().position(|&e| e >= end.0).unwrap_or(chars.len()) } else { chars.len() };
            if from >= to {
                continue;
            }
            rects.push((edges[from], top, edges[to] - edges[from], bottom - top));
            if !text.is_empty() {
                text.push(if (baseline - last_baseline).abs() > 1.0 { '\n' } else { ' ' });
            }
            text.extend(&chars[from..to]);
            last_baseline = *baseline;
        }
        (rects, text)
    }

    /// The document's own selection (`page_selection`), found among the
    /// text drawn inside the box around it: its characters, white space
    /// ignored, in the order they are drawn.
    fn page_selected(&mut self) -> (Vec<(f32, f32, f32, f32)>, String) {
        let (Some((nav, text, area)), Some((_, layout))) = (&self.page_selection, &self.layout) else { return (Vec::new(), String::new()) };
        if *nav != self.navigation || self.remote.is_some() {
            return (Vec::new(), String::new());
        }
        // The page's own boxes of it, from its layout's text (caret.rs).
        if self.page_edit.0 == self.navigation && !self.page_edit.1.rects.is_empty() {
            return (self.page_edit.1.rects.iter().map(|r| (r[0], r[1], r[2], r[3])).collect(), text.clone());
        }
        let want: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect();
        if want.is_empty() {
            return (Vec::new(), String::new());
        }
        // Each drawn character in the box: (rect index, char's left and right edge).
        let (top_limit, bottom_limit) = (area[1] - 2.0, area[1] + area[3] + 2.0);
        let mut runs: Vec<(f32, f32, f32, f32)> = Vec::new();
        let mut chars: Vec<(char, usize, f32, f32)> = Vec::new();
        for item in layout.page_items() {
            let slop_layout::DisplayItem::Text { x, baseline, text: t, font, size, .. } = item else { continue };
            let renderer = self.fonts.get(*font);
            let m = renderer.font().v_metrics(*size);
            let (top, bottom) = (baseline - m.ascent, baseline + m.descent);
            if bottom < top_limit || top > bottom_limit {
                continue;
            }
            let run = runs.len();
            runs.push((*x, top, 0.0, bottom - top));
            let mut pen = *x;
            for c in t.chars() {
                let next = pen + renderer.advance(c, *size);
                if !c.is_whitespace() {
                    for l in c.to_lowercase() {
                        chars.push((l, run, pen, next));
                    }
                }
                pen = next;
            }
        }
        let Some(start) = (0..chars.len().saturating_sub(want.len() - 1)).find(|&i| chars[i..i + want.len()].iter().map(|c| c.0).eq(want.iter().copied())) else {
            return (Vec::new(), String::new());
        };
        let mut rects: Vec<(f32, f32, f32, f32)> = Vec::new();
        let mut current: Option<(usize, f32, f32)> = None;
        for &(_, run, l, r) in &chars[start..start + want.len()] {
            match current {
                Some((cur, a, _)) if cur == run => current = Some((cur, a, r)),
                _ => {
                    if let Some((cur, a, b)) = current {
                        rects.push((a, runs[cur].1, b - a, runs[cur].3));
                    }
                    current = Some((run, l, r));
                }
            }
        }
        if let Some((cur, a, b)) = current {
            rects.push((a, runs[cur].1, b - a, runs[cur].3));
        }
        (rects, text.clone())
    }

    /// The word drawn at the page point `at`: where a double click selects,
    /// as a drag selection from its first to its last character.
    fn word_at(&mut self, at: (f32, f32)) -> Option<((f32, f32), (f32, f32))> {
        let (_, layout) = self.layout.as_ref()?;
        for item in layout.page_items() {
            let slop_layout::DisplayItem::Text { x, baseline, text, font, size, .. } = item else { continue };
            let renderer = self.fonts.get(*font);
            let m = renderer.font().v_metrics(*size);
            let (top, bottom) = (baseline - m.ascent, baseline + m.descent);
            if at.1 < top || at.1 > bottom || at.0 < *x {
                continue;
            }
            let chars: Vec<char> = text.chars().collect();
            let mut edges = Vec::with_capacity(chars.len() + 1);
            let mut pen = *x;
            edges.push(pen);
            for &c in &chars {
                pen += renderer.advance(c, *size);
                edges.push(pen);
            }
            if at.0 > pen {
                continue;
            }
            let i = edges.iter().position(|&e| e > at.0).map_or(chars.len(), |p| p.saturating_sub(1)).min(chars.len().saturating_sub(1));
            let word = |c: char| c.is_alphanumeric() || c == '_';
            let (mut a, mut b) = (i, i + 1);
            if chars.get(i).is_some_and(|&c| word(c)) {
                while a > 0 && word(chars[a - 1]) {
                    a -= 1;
                }
                while b < chars.len() && word(chars[b]) {
                    b += 1;
                }
            }
            let mid = (top + bottom) / 2.0;
            return Some(((edges[a] + 0.01, mid), (edges[b] - 0.01, mid)));
        }
        None
    }

    /// Tell the page's scripts what the window selected, so that the
    /// document's selection holds that text.
    fn tell_page_selection(&mut self) {
        let Some((a, b)) = self.selection else { return };
        let (_, text) = self.selected();
        if text.is_empty() {
            return;
        }
        let (from, to) = ((a.0, a.1 - self.scroll_y), (b.0, b.1 - self.scroll_y));
        if let (true, Some(events)) = (self.live, &self.page_events) {
            let _ = events.send(PageEvent::UserSelect(text, from, to));
        }
    }

    fn submit(&mut self, form: slop_html::NodeId, submitter: Option<slop_html::NodeId>) {
        let Some(page) = &self.page else { return };
        // Interactive validation: an invalid control gets the keyboard instead.
        if let Some(invalid) = forms::first_invalid(&page.dom, form, submitter) {
            self.focus = forms::is_text_field(&page.dom, invalid).then_some(invalid);
            return self.relayout();
        }
        if let Some(s) = forms::submission(&page.dom, &page.base, &page.url, form, submitter) {
            if forms::is_insecure_submission(&s.url) {
                let host = s.url.host().map(security_ui::safe_display_host).unwrap_or_else(|| "okänd server".to_string());
                let msg = if page.url.scheme() == "https" {
                    format!(
                        "Den här HTTPS-sidan försöker skicka ett formulär okrypterat via HTTP till {host}. Uppgifterna du har fyllt i kan läsas av andra på nätverket.\n\nVill du ändå skicka formuläret?"
                    )
                } else {
                    format!(
                        "Formuläret skickas okrypterat via HTTP till {host}. Uppgifterna du har fyllt i kan läsas av andra på nätverket.\n\nVill du ändå skicka formuläret?"
                    )
                };
                let (dlg, rx) = dialog::ModalDialog::browser_confirm(
                    "Osäkert formulär (HTTP)",
                    msg,
                    "Skicka ändå",
                    "Avbryt",
                );
                self.security_dialog = Some((
                    dlg,
                    rx,
                    PendingSecurityAction::SubmitInsecureForm {
                        page_url: page.url.clone(),
                        url: s.url,
                        post: s.post,
                    },
                ));
                self.request_redraw();
            } else {
                let saved_creds = self
                    .settings
                    .password_manager
                    .then(|| passwords::canonical_origin(&page.url).and_then(|origin| forms::extract_login_credentials(&page.dom, Some(form)).map(|c| (origin, c))))
                    .flatten();
                drafts::clear_url(&page.url);
                self.navigate_from_page(s.url, s.post);
                if let Some((origin, creds)) = saved_creds {
                    self.prompt_save_password(origin, creds.username, creds.password);
                }
            }
        }
    }

    /// Lay the page out again with the styles it has: for a change that
    /// styles do not see (text typed into a field, an element scrolled, a
    /// text-only DOM edit). Restyling a large page takes tens of milliseconds.
    fn relayout_keeping_styles(&mut self) {
        if self.layout_dirty == LayoutDirty::Clean {
            self.layout_dirty = LayoutDirty::KeepStyles;
        }
        self.request_redraw();
    }

    /// Lay the page out again after incrementally restyling only `roots`.
    fn relayout_subtrees(&mut self, roots: Vec<slop_html::NodeId>) {
        match &mut self.layout_dirty {
            LayoutDirty::Clean | LayoutDirty::KeepStyles => {
                self.layout_dirty = LayoutDirty::Subtrees(roots);
            }
            LayoutDirty::Subtrees(existing) => {
                existing.extend(roots);
                if existing.len() > 64 {
                    self.layout_dirty = LayoutDirty::Full;
                    self.kept_styles = None;
                }
            }
            LayoutDirty::Full => {}
        }
        self.request_redraw();
    }

    /// The page's DOM changed on this side: lay it out again.
    fn relayout(&mut self) {
        self.layout_dirty = LayoutDirty::Full;
        self.kept_styles = None;
        self.request_redraw();
    }

    /// Give keyboard focus to a page element (text field, link, button, etc.),
    /// syncing `dom.focused_node` and seeding `field_edit` when editable.
    fn focus_field(&mut self, node: slop_html::NodeId) {
        self.focus = Some(node);
        if let Some(page) = &mut self.page {
            page.dom.focused_node = Some(node);
            if forms::is_text_field(&page.dom, node) {
                let value = forms::value(&page.dom, node);
                self.field_edit.set(&value);
            }
        }
    }

    /// Move sequential keyboard focus (`Tab` / `Shift+Tab`) on an in-process page.
    fn move_focus_tab(&mut self, backwards: bool) {
        let next = self
            .page
            .as_ref()
            .and_then(|p| forms::next_focusable(&p.dom, self.focus, backwards));
        self.focus = next;
        if let Some(page) = &mut self.page {
            page.dom.focused_node = next;
            if let Some(n) = next && forms::is_text_field(&page.dom, n) {
                let value = forms::value(&page.dom, n);
                self.field_edit.set(&value);
            }
        }
        if self.live {
            if let Some(n) = next {
                self.send_ui(Some(n), "focus", script::UiInit::default());
            } else {
                self.send_ui(None, "blur", script::UiInit::default());
            }
        }
        if let Some(n) = next
            && let Some((_, layout)) = &self.layout
            && let Some(b) = layout.boxes.iter().find(|b| b.node == n)
        {
            let (_, vh) = self.viewport_css();
            if b.y < self.scroll_y || b.y + b.h > self.scroll_y + vh {
                self.scroll_y = (b.y - vh / 3.0).clamp(0.0, self.max_scroll());
                if let (true, Some(events)) = (self.live, &self.page_events) {
                    let _ = events.send(PageEvent::Scrolled(self.scroll_y));
                }
            }
        }
        self.relayout();
    }

    /// Activate the currently focused non-text element via Enter (link, button,
    /// checkbox, radio, select, or file input).
    fn activate_focused(&mut self) -> bool {
        let Some(node) = self.focus else { return false };
        let is_text = self.page.as_ref().is_some_and(|p| forms::is_text_field(&p.dom, node));
        if is_text {
            return false;
        }
        if let (true, Some(events)) = (self.live, &self.page_events) {
            let _ = events.send(PageEvent::Click(node, script::UiInit::default()));
            return true;
        }
        if let Some(page) = &mut self.page {
            match forms::click(&mut page.dom, node) {
                forms::Action::Changed(_) => {
                    self.relayout();
                    return true;
                }
                forms::Action::Select(control) => {
                    self.open_select_menu(control);
                    return true;
                }
                forms::Action::FilePicker(control) => {
                    let multiple = page.dom.attribute(control, "multiple").is_some();
                    self.open_file_picker(control, multiple);
                    return true;
                }
                forms::Action::Submit { form, submitter } => {
                    self.submit(form, submitter);
                    return true;
                }
                _ => {
                    if let Some(Ok(url)) = page.link_target(node) {
                        self.navigate_from_page(url, None);
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Open a dropdown menu listing the enabled `<option>`s of `<select>`.
    fn open_select_menu(&mut self, node: slop_html::NodeId) {
        let Some(page) = &self.page else { return };
        let opts = forms::select_options(&page.dom, node);
        if opts.is_empty() {
            return;
        }
        let selected_idx = opts.iter().position(|(_, _, sel)| *sel);
        let commands: Vec<menu::Command> = opts
            .into_iter()
            .map(|(i, label, sel)| menu::Command::PickOption(node, i, label, sel))
            .collect();
        let s = self.scale();
        // Anchor at the <select> box when laid out, else at the cursor.
        let pos = self
            .layout
            .as_ref()
            .and_then(|(_, l)| {
                let ps = self.page_scale();
                l.boxes.iter().find(|b| b.node == node).map(|b| {
                    let x = self.sidebar_docked_width_px() + b.x * ps;
                    let y = (b.y + b.h - self.scroll_y) * ps + self.toolbar_height() * s;
                    (x, y)
                })
            })
            .unwrap_or(self.cursor);
        self.menu = Some(menu::Menu::with_width(commands, pos, (self.canvas.width as f32, self.canvas.height as f32), s, 260.0));
        self.menu_hover = selected_idx;
        self.request_redraw();
    }

    /// Apply a chosen `<option>` from the `<select>` dropdown popup.
    fn pick_select_option(&mut self, select: slop_html::NodeId, index: usize) {
        if let Some(page) = &mut self.page {
            forms::set_select_option(&mut page.dom, select, index);
        }
        if let (true, Some(events)) = (self.live, &self.page_events) {
            let _ = events.send(PageEvent::SelectOption(select, index));
        }
        self.relayout();
    }

    /// Spawn a background thread to run the OS file chooser for `<input type="file">`.
    fn open_file_picker(&mut self, node: slop_html::NodeId, multiple: bool) {
        let proxy = self.proxy.clone();
        let navigation = self.navigation;
        let _ = std::thread::Builder::new().name("file-picker".into()).spawn(move || {
            let files = forms::pick_files_dialog(multiple);
            let _ = proxy.send_event(UserEvent::FilesPicked { navigation, node, files });
        });
    }

    /// Apply a committed text edit to the focused page field and sync with scripts.
    fn commit_field_edit(&mut self, node: slop_html::NodeId) {
        let Some(page) = &mut self.page else { return };
        let value = self.field_edit.text().to_string();
        forms::set_value(&mut page.dom, node, &value);
        if let (true, Some(events)) = (self.live, &self.page_events) {
            self.typed_count += 1;
            self.typed = Some((node, value.clone(), self.typed_count));
            let _ = events.send(PageEvent::Input(node, value, self.typed_count));
        }
        self.relayout_keeping_styles();
    }

    /// Keys while a text field on the page has the keyboard. Returns false
    /// for keys it does not handle.
    fn on_field_key(&mut self, node: slop_html::NodeId, event: &KeyEvent) -> bool {
        let ctrl = self.modifiers.control_key();
        let shift = self.modifiers.shift_key();
        let Some(page) = &self.page else { return false };
        // An editing host is the page's to edit while its scripts run (prelude.js).
        if self.live && forms::is_content_editable(&page.dom, node) {
            return false;
        }
        if !forms::is_text_field(&page.dom, node) {
            return match &event.logical_key {
                Key::Named(NamedKey::Tab) if !ctrl && !self.modifiers.alt_key() => {
                    self.move_focus_tab(shift);
                    true
                }
                Key::Named(NamedKey::Escape) => {
                    self.focus = None;
                    if let Some(page) = &mut self.page {
                        page.dom.focused_node = None;
                    }
                    self.relayout();
                    true
                }
                Key::Named(NamedKey::Enter) => self.activate_focused(),
                _ => false,
            };
        }
        let dom_value = forms::value(&page.dom, node);
        if self.field_edit.text() != dom_value {
            self.field_edit.set(&dom_value);
        }
        let multiline = forms::is_multiline(&page.dom, node);
        let mut changed = false;
        match &event.logical_key {
            Key::Named(NamedKey::Tab) if !ctrl && !self.modifiers.alt_key() => {
                self.move_focus_tab(shift);
                return true;
            }
            Key::Named(NamedKey::Escape) => {
                self.focus = None;
                if let Some(page) = &mut self.page {
                    page.dom.focused_node = None;
                }
                self.relayout();
                return true;
            }
            Key::Named(NamedKey::Enter) if !multiline => {
                self.focus = None;
                if let (true, Some(events)) = (self.live, &self.page_events) {
                    let _ = events.send(PageEvent::Submit(node));
                } else if let Some(page) = &self.page {
                    if let Some(form) = forms::form_of(&page.dom, node) {
                        if let Some(button) = forms::implicit_submission(&page.dom, form) {
                            self.submit(form, button);
                        }
                    }
                }
                self.relayout();
                return true;
            }
            Key::Named(NamedKey::Enter) => {
                self.field_edit.insert_multiline("\n");
                changed = true;
            }
            Key::Named(NamedKey::Backspace) => {
                self.field_edit.backspace(ctrl);
                changed = true;
            }
            Key::Named(NamedKey::Delete) => {
                self.field_edit.delete(ctrl);
                changed = true;
            }
            Key::Named(NamedKey::ArrowLeft) => {
                self.field_edit.left(ctrl, shift);
                return true;
            }
            Key::Named(NamedKey::ArrowRight) => {
                self.field_edit.right(ctrl, shift);
                return true;
            }
            Key::Named(NamedKey::Home) => {
                self.field_edit.move_to(0, shift);
                return true;
            }
            Key::Named(NamedKey::End) => {
                let end = self.field_edit.text().len();
                self.field_edit.move_to(end, shift);
                return true;
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("a") => {
                self.field_edit.select_all();
                return true;
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("c") => {
                let selected = self.field_edit.selected_text().to_string();
                if !selected.is_empty() {
                    let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(selected));
                }
                return true;
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("x") => {
                let cut = self.field_edit.cut();
                if !cut.is_empty() {
                    let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(cut));
                    changed = true;
                } else {
                    return true;
                }
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("v") => {
                if let Ok(text) = arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
                    if multiline {
                        self.field_edit.insert_multiline(&text);
                    } else {
                        self.field_edit.insert(&text);
                    }
                    changed = true;
                }
            }
            _ if !ctrl => match &event.text {
                Some(text) if !text.is_empty() && text.chars().all(|c| !c.is_control()) => {
                    if multiline {
                        self.field_edit.insert_multiline(text);
                    } else {
                        self.field_edit.insert(text);
                    }
                    changed = true;
                }
                _ => return false,
            },
            _ => return false,
        }
        if changed {
            self.commit_field_edit(node);
        }
        true
    }

    /// Modal event handler for `alert()`/`confirm()`/`prompt()` dialogs.
    fn js_dialog_event(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
                if !self.modifiers.control_key() {
                    self.tab_mru.commit_cycle(self.active, self.tabs.len());
                }
                false
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x as f32, position.y as f32);
                self.request_redraw();
                true
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                let closed = self.js_dialog.as_mut().is_some_and(|d| d.on_click(self.cursor));
                if closed {
                    self.js_dialog = None;
                }
                self.request_redraw();
                true
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let ctrl = self.modifiers.control_key();
                let shift = self.modifiers.shift_key();
                let closed = self.js_dialog.as_mut().is_some_and(|d| d.on_key(&event.logical_key, event.text.as_deref(), ctrl, shift));
                if closed {
                    self.js_dialog = None;
                }
                self.request_redraw();
                true
            }
            WindowEvent::Ime(winit::event::Ime::Commit(text)) => {
                if let Some(d) = &mut self.js_dialog {
                    d.on_ime(text);
                    self.request_redraw();
                }
                true
            }
            WindowEvent::MouseWheel { .. } | WindowEvent::KeyboardInput { .. } | WindowEvent::MouseInput { .. } => true,
            _ => false,
        }
    }

    /// Commit composed IME text (dead keys, accents, CJK) into whichever field is active.
    fn on_ime_commit(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(p) = &mut self.palette {
            p.edit.insert(text);
            p.refilter();
            self.request_redraw();
            return;
        }
        if self.editing {
            self.edit.insert(text);
            self.address = self.edit.text().to_string();
            self.update_suggestions();
            self.request_redraw();
            return;
        }
        if let Some((query, idx)) = &mut self.find {
            query.push_str(text);
            *idx = 0;
            self.show_find_match();
            return;
        }
        // In an editing host the page's own editing types it, key by key.
        if let (Some(node), Some(page), true) = (self.focus, &self.page, self.live && self.remote.is_none())
            && forms::is_content_editable(&page.dom, node)
        {
            for c in text.chars() {
                let key = c.to_string();
                let init = script::UiInit { key: key.clone(), key_code: c as u32, text: Some(key), ..self.ui_init(0) };
                self.send_ui(self.focus, "keydown", init.clone());
                self.send_ui(self.focus, "keypress", init.clone());
                self.send_ui(self.focus, "keyup", init);
            }
            return;
        }
        if let Some(node) = self.focus {
            let Some(page) = &self.page else { return };
            let multiline = forms::is_multiline(&page.dom, node);
            let dom_value = forms::value(&page.dom, node);
            if self.field_edit.text() != dom_value {
                self.field_edit.set(&dom_value);
            }
            if multiline {
                self.field_edit.insert_multiline(text);
            } else {
                self.field_edit.insert(text);
            }
            self.commit_field_edit(node);
        }
    }

    fn go_back(&mut self) {
        if self.page_back > 0 && self.traverse_page(-1) {
            return;
        }
        if let Some(previous) = self.history.pop() {
            if let Some(current) = self.current.clone() {
                self.forward.push(current);
            }
            self.navigate_restoring(previous);
        }
    }

    fn go_forward(&mut self) {
        if self.page_forward > 0 && self.traverse_page(1) {
            return;
        }
        if let Some(next) = self.forward.pop() {
            if let Some(current) = self.current.clone() {
                self.history.push(current);
            }
            self.navigate_restoring(next);
        }
    }

    /// Back (-1) or Forward (1) to an entry the shown page made: the page
    /// goes there itself. False if its scripts are not running.
    fn traverse_page(&mut self, delta: i32) -> bool {
        if !self.live {
            return false;
        }
        if let Some(remote) = &self.remote {
            if remote.send(&slop_ipc::BrowserToRenderer::Traverse { delta }).is_err() {
                return false;
            }
            self.move_in_history(delta);
            return true;
        }
        let Some(events) = &self.page_events else { return false };
        if events.send(PageEvent::Traverse(delta)).is_err() {
            return false;
        }
        self.move_in_history(delta);
        true
    }

    /// Move the current entry `delta` steps through Back/Forward without
    /// loading anything (the page's own entries).
    fn move_in_history(&mut self, delta: i32) {
        for _ in 0..delta.unsigned_abs() {
            let (from, to) = if delta < 0 { (&mut self.history, &mut self.forward) } else { (&mut self.forward, &mut self.history) };
            let Some(next) = from.pop() else { break };
            if let Some(current) = self.current.replace(next) {
                to.push(current);
            }
            if delta < 0 {
                self.page_back = self.page_back.saturating_sub(1);
                self.page_forward += 1;
            } else {
                self.page_forward = self.page_forward.saturating_sub(1);
                self.page_back += 1;
            }
        }
        self.show_current_address();
    }

    /// The address field shows the current entry (unless the user is typing there).
    fn show_current_address(&mut self) {
        if let (false, Some(url)) = (self.editing, &self.current) {
            self.address = url.to_string();
        }
        self.save_session();
        self.request_redraw();
    }

    /// Go to a page in the Back or Forward list, scrolled to where it was left.
    fn navigate_restoring(&mut self, url: Url) {
        if !https_only::blocks_bfcache_restore(self.settings.https_only, &url)
            && let Some(entry) = self.bfcache.take(&url)
        {
            self.remember_scroll();
            if !self.loading && self.reader_origin.is_none() {
                if let Some(prev_page) = self.page.take() {
                    if bfcache::BfCache::<Page>::is_eligible(&prev_page.url) {
                        let bytes = prev_page.approx_bytes();
                        self.bfcache.store_sized(prev_page.url.clone(), prev_page, self.scroll_y, bytes);
                    }
                }
            }
            self.remote = None;
            self.remote_title = None;
            self.remote_hover_url = None;
            self.loading = false;
            self.editing = false;
            self.zapper_mode = false;
            self.hints = None;
            self.reader_origin = None;
            self.current = Some(entry.url.clone());
            self.address = entry.url.to_string();
            self.show(entry.page);
            self.scroll_y = entry.scroll_y;
            self.save_session();
            self.request_redraw();
            return;
        }
        let y = self.scroll_memory.get(&url.to_string()).copied();
        self.navigate(url, false);
        if self.loading {
            self.pending_scroll = y;
        }
    }

    fn devtools_insets_px(&self) -> (f32, f32) {
        let s = self.scale();
        let (win_w, win_h) = self
            .surface
            .as_ref()
            .map(|surf| {
                let sz = surf.window.inner_size();
                (sz.width.max(1) as f32, sz.height.max(1) as f32)
            })
            .unwrap_or((self.canvas.width.max(1) as f32, self.canvas.height.max(1) as f32));
        self.devtools.viewport_insets_px(win_w, win_h, self.toolbar_height(), s)
    }

    pub(crate) fn sync_devtools_viewport(&mut self) {
        self.sync_remote_viewport();
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll());
        if self.remote.is_none() {
            if self.page.is_some() {
                self.relayout();
            }
            if let (true, Some(events)) = (self.live, &self.page_events) {
                let (w, h) = self.viewport_css();
                let _ = events.send(PageEvent::Resized(w, h));
            }
        }
    }

    fn remote_viewport_px(&self) -> (u32, u32) {
        let s = self.scale();
        let top_px = (self.toolbar_height() * s).round().max(0.0) as u32;
        let left_px = self.sidebar_docked_width_px().round().max(0.0) as u32;
        let (win_w, win_h) = self
            .surface
            .as_ref()
            .map(|surf| {
                let sz = surf.window.inner_size();
                (sz.width.max(1), sz.height.max(1))
            })
            .unwrap_or((self.canvas.width.max(1) as u32, self.canvas.height.max(1) as u32));
        let (inset_r, inset_b) = self.devtools.viewport_insets_px(win_w as f32, win_h as f32, self.toolbar_height(), s);
        let w = win_w.saturating_sub(left_px).saturating_sub(inset_r.round().max(0.0) as u32).max(1);
        let h = win_h.saturating_sub(top_px).saturating_sub(inset_b.round().max(0.0) as u32).max(1);
        (w, h)
    }

    fn sync_remote_viewport(&self) {
        if let Some(remote) = &self.remote {
            let (w, h) = self.remote_viewport_px();
            let _ = remote.send(&slop_ipc::BrowserToRenderer::Resize {
                width_px: w,
                height_px: h,
                scale: self.scale(),
                zoom: self.zoom,
                text_only_zoom: self.settings.zoom_text_only,
            });
        }
    }

    fn navigate_remote(&mut self, url: Url, reload: bool, post: Option<(String, Vec<u8>)>, initiator: Option<Url>, response: Option<Box<slop_net::Response>>) {
        self.page = None;
        self.layout = None;
        if let Some(hub) = self.debugger_hub.take() {
            hub.shutdown();
        }
        self.page_events = None;
        self.loading = true;
        self.live = false;
        self.scripts_emptied = false;
        self.hovered = None;
        self.focus = None;
        self.selection = None;
        self.press = None;
        self.remote_title = None;
        self.remote_hover_url = None;
        self.scroll_y = 0.0;
        let navigation = self.navigation;
        self.remote_nav.store(navigation, Ordering::Release);
        self.load_info = LoadInfo { started: Some(Instant::now()), stats_start: self.client.stats(), stage: "Startar renderer", done: 0.05, ..LoadInfo::default() };

        let host_str = url.host().unwrap_or("");
        let scripts = self.scripts && !self.settings.is_js_disabled(host_str);
        let (w, h) = self.remote_viewport_px();
        let scale = self.scale();
        let zoom = self.zoom;
        let hard = std::mem::take(&mut self.hard_reload);

        // Process-per-site (Site Isolation) + Container isolation: swap to a
        // fresh sandboxed renderer process whenever navigating cross-site or
        // switching container.
        let target_site = multiprocess::SiteKey::from_url(&url);
        if self
            .remote
            .as_ref()
            .is_some_and(|r| r.site_lock() != target_site.as_ref() || r.container_id() != self.container)
        {
            self.remote = None;
        }

        if self.remote.is_none() {
            let nav_atom = self.remote_nav.clone();
            let proxy = self.proxy.clone();
            let dlg_proxy = self.proxy.clone();
            let dlg_nav = self.remote_nav.clone();
            let dialog_handler: multiprocess::DialogBrokerFn = Arc::new(move |origin, kind_u8, message, default_value, can_suppress| {
                let kind = match kind_u8 {
                    1 => dialog::DialogKind::Confirm,
                    2 => dialog::DialogKind::Prompt { default: default_value },
                    _ => dialog::DialogKind::Alert,
                };
                let (tx, rx) = mpsc::channel();
                let req = dialog::DialogRequest { origin, kind: kind.clone(), message, can_suppress, reply: tx };
                let nav = dlg_nav.load(Ordering::Acquire);
                if dlg_proxy.send_event(UserEvent::ShowDialog { navigation: nav, request: req }).is_err() {
                    return (false, None, false);
                }
                match rx.recv() {
                    Ok((dialog::DialogReply::AlertDone, sup)) => (true, None, sup),
                    Ok((dialog::DialogReply::Confirm(ok), sup)) => (ok, None, sup),
                    Ok((dialog::DialogReply::Prompt(txt), sup)) => (txt.is_some(), txt, sup),
                    Err(_) => (false, None, false),
                }
            });
            match multiprocess::RendererHost::spawn_locked_in_container_with_broker(
                self.active_client(),
                Some(dialog_handler),
                target_site,
                self.container,
                Arc::clone(&self.cross_tab),
                self.pending_window_id.take(),
                Arc::new(move |event| {
                    let nav = nav_atom.load(Ordering::Acquire);
                    let _ = proxy.send_event(UserEvent::Remote { navigation: nav, event });
                }),
            ) {
                Ok(host) => {
                    host.set_committed_origin(self.committed_origin.clone());
                    let _ = host.send(&slop_ipc::BrowserToRenderer::Init {
                        width_px: w,
                        height_px: h,
                        scale,
                        zoom,
                        text_only_zoom: self.settings.zoom_text_only,
                        scripts_enabled: scripts,
                        session_id: self.session,
                    });
                    // Videos are drawn here on the GPU, in holes the
                    // renderer leaves (docs/video-overlay.md).
                    let gpu = matches!(&self.surface, Some(Surface { presenter: Presenter::Gpu(_), .. }));
                    let _ = host.send(&slop_ipc::BrowserToRenderer::VideoOverlay { enabled: gpu });
                    self.remote = Some(Arc::new(host));
                }
                Err(e) => {
                    self.loading = false;
                    self.show(message_page(url, "Kunde inte starta rendererprocess", &e, "#c5221f"));
                    return;
                }
            }
        } else {
            if let Some(remote) = &self.remote {
                remote.set_committed_origin(self.committed_origin.clone());
            }
            self.sync_remote_viewport();
        }

        if let Some(remote) = &self.remote {
            let _ = remote.send_document(&slop_ipc::BrowserToRenderer::Navigate {
                navigation_id: navigation,
                url: url.to_string(),
                reload,
                hard,
                post,
                initiator: initiator.map(|u| u.to_string()),
            }, response);
        }
        self.request_redraw();
    }

    fn handle_remote_event(&mut self, navigation: u64, event: multiprocess::HostEvent) {
        if navigation != self.navigation {
            return;
        }
        match event {
            multiprocess::HostEvent::Ready { .. }
            | multiprocess::HostEvent::SandboxSelfTestResult { .. }
            | multiprocess::HostEvent::OopifSpawned { .. } => {}
            multiprocess::HostEvent::VideoFrame | multiprocess::HostEvent::OopifFrameReady { .. } => {
                if !self.background
                    && let Some(s) = &self.surface
                {
                    s.window.request_redraw();
                }
            }
            multiprocess::HostEvent::Progress { navigation_id, done, .. } => {
                if navigation_id == self.navigation {
                    self.load_info.done = done;
                    if self.devtools.open && self.devtools.last_refresh.elapsed().as_millis() >= 250 {
                        self.devtools.last_refresh = Instant::now();
                        self.devtools_refresh_network();
                    }
                    self.request_redraw();
                }
            }
            multiprocess::HostEvent::FrameReady { navigation_id, scroll_y, doc_height, background_rgb, .. } => {
                if navigation_id == self.navigation {
                    self.scroll_y = scroll_y;
                    self.remote_doc_height = doc_height;
                    self.remote_bg = background_rgb;
                    if self.load_info.shown_after.is_none() {
                        self.load_info.shown_after = self.load_info.started.map(|s| s.elapsed());
                    }
                    self.request_redraw();
                }
            }
            multiprocess::HostEvent::TitleChanged { navigation_id, title } => {
                if navigation_id == self.navigation {
                    if title.trim().is_empty() {
                        self.remote_title = None;
                        let fallback = self.current.as_ref().map(|u| u.to_string()).unwrap_or_default();
                        self.set_title(&fallback);
                    } else {
                        self.remote_title = Some(title.clone());
                        self.set_title(&title);
                    }
                    self.request_redraw();
                }
            }
            multiprocess::HostEvent::UrlChanged { navigation_id, url, push_history } => {
                if navigation_id == self.navigation {
                    let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                    match validate_url_changed(self.current.as_ref(), site_lock, &url) {
                        Ok(parsed) => {
                            if push_history
                                && let Some(prev) = self.current.replace(parsed.clone())
                            {
                                self.history.push(prev);
                                self.forward.clear();
                                self.page_back += 1;
                                self.page_forward = 0;
                            } else {
                                self.current = Some(parsed.clone());
                            }
                            self.address = shown_address(&parsed);
                            self.save_session();
                            self.request_redraw();
                        }
                        Err(reason) => {
                            diag::event(
                                "ipc_policy_violation",
                                &[
                                    ("kind", "UrlChanged".into()),
                                    ("reason", reason.into()),
                                    ("url", diag::redact_log_url(&url)),
                                    ("expected", self.committed_origin.clone().unwrap_or_default()),
                                ],
                            );
                        }
                    }
                }
            }
            multiprocess::HostEvent::RedirectedDocument { navigation_id, response } => {
                if navigation_id != self.navigation || !self.loading {
                    return;
                }
                let Some(current) = &self.current else { return };
                let url = response.url.with_fragment_of(current);
                // Old process events must keep their old navigation number
                // even if they arrive after the new renderer was started.
                self.remote_nav = Arc::new(std::sync::atomic::AtomicU64::new(0));
                self.navigate_document(url, false, false, None, Some(response));
            }
            multiprocess::HostEvent::LoadFinished { navigation_id, ok, error, live, title, final_url, scripts_emptied } => {
                if navigation_id != self.navigation {
                    return;
                }
                self.loading = false;
                self.live = live;
                self.scripts_emptied = scripts_emptied;
                let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                if !final_url.is_empty() {
                    match validate_load_finished_url(site_lock, &final_url) {
                        Ok(u) => {
                            self.current = Some(u.clone());
                            self.committed_origin = exact_origin_for(&u);
                            if let Some(remote) = &self.remote {
                                remote.set_committed_origin(self.committed_origin.clone());
                            }
                            self.address = shown_address(&u);
                        }
                        Err(reason) => {
                            diag::event(
                                "ipc_policy_violation",
                                &[
                                    ("kind", "LoadFinished".into()),
                                    ("reason", reason.into()),
                                    ("url", diag::redact_log_url(&final_url)),
                                ],
                            );
                            if let Some(bad) = self.remote.take() {
                                bad.kill();
                            }
                            self.live = false;
                            let safe_url = self.current.clone().unwrap_or_else(|| Url::parse("about:error").unwrap());
                            self.show(error_page(safe_url, "Rendererprocessen bröt mot ursprungspolicyn (site_lock)", None));
                            self.request_redraw();
                            return;
                        }
                    }
                }
                if live && self.muted
                    && let Some(remote) = &self.remote
                {
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::SetMuted { muted: true });
                }
                if live
                    && let Some(opener_id) = self.pending_opener_id
                    && let Some(remote) = &self.remote
                {
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::SetWindowOpener { opener_window_id: opener_id });
                }
                if ok {
                    if let Some(u) = self.current.clone()
                        && let Some((http_url, reason)) = self.https_only.check_loaded_url(self.settings.https_only, navigation_id, &u)
                    {
                        self.show_https_only_interstitial(http_url, reason, None);
                        self.request_redraw();
                        return;
                    }
                    if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
                        self.remote_title = Some(t.clone());
                        self.set_title(&t);
                    } else {
                        self.remote_title = None;
                        let fallback = self.current.as_ref().map(|u| u.to_string()).unwrap_or_default();
                        self.set_title(&fallback);
                    }
                    if let Some(u) = &self.current {
                        let shown_title = self.remote_title.as_deref().unwrap_or("");
                        self.visits.record(&u.to_string(), shown_title);
                    }
                } else {
                    let msg = error.unwrap_or_else(|| "Kunde inte ladda sidan".into());
                    if let Some((http_url, reason)) = self.https_only.take_failed_upgrade(navigation_id, msg.clone()) {
                        self.show_https_only_interstitial(http_url, reason, None);
                    } else {
                        let url = self.current.clone().unwrap_or_else(|| Url::parse("about:error").unwrap());
                        self.remote = None;
                        self.show(error_page(url, &msg, None));
                    }
                }
                self.save_session();
                if self.devtools.open {
                    self.devtools_refresh_all();
                }
                self.request_redraw();
            }
            multiprocess::HostEvent::Console { navigation_id, lines } => {
                if navigation_id == self.navigation {
                    for line in lines {
                        if self.devtools_ingest_console_storage(&line) {
                            continue;
                        }
                        if let Some(rest) = line.strip_prefix('\x0c') {
                            self.console.clear();
                            if !rest.is_empty() {
                                self.console.push(format!("ℹ {rest}"));
                            }
                            continue;
                        }
                        self.console.push(line);
                    }
                    let excess = self.console.len().saturating_sub(500);
                    self.console.drain(..excess);
                    self.request_redraw();
                }
            }
            multiprocess::HostEvent::CursorChanged { cursor } => {
                let icon = match cursor {
                    slop_ipc::CursorShape::Default => CursorIcon::Default,
                    slop_ipc::CursorShape::Pointer => CursorIcon::Pointer,
                    slop_ipc::CursorShape::Text => CursorIcon::Text,
                };
                self.set_cursor(icon);
            }
            multiprocess::HostEvent::HoverLink { url } => {
                if let Some(u) = url.as_deref().and_then(|s| Url::parse(s).ok())
                    && matches!(u.scheme(), "http" | "https")
                {
                    let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                    let client = self.active_client();
                    if multiprocess::site_lock_allows_url(site_lock, &u) {
                        client.preconnect(&u);
                        if self.current.as_ref().is_some_and(|cur| speculate::should_hover_prefetch(cur, &u)) {
                            speculate::prefetch_urls(client, vec![u]);
                        }
                    }
                }
                self.remote_hover_url = url;
                self.request_redraw();
            }
            multiprocess::HostEvent::NavigateRequest { navigation_id, url, post } => {
                if navigation_id == self.navigation {
                    self.navigate_from_page(url, post);
                }
            }
            multiprocess::HostEvent::OpenTabRequest { navigation_id, url, activate } => {
                if navigation_id == self.navigation {
                    let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                    if !page_may_open_url(self.current.as_ref(), site_lock, &url) {
                        diag::event(
                            "ipc_policy_violation",
                            &[("kind", "OpenTabRequestSchemeBlocked".into()), ("to", diag::redact_log_url(&url.to_string()))],
                        );
                        self.show_toast("Blockerad av säkerhetspolicy");
                    } else {
                        self.open_tab(Some(url), activate);
                    }
                }
            }
            multiprocess::HostEvent::WindowOpenRequest { window_id, opener_window_id, url, target: _, noopener, noreferrer: _ } => {
                let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                let is_blank = url.to_string().eq_ignore_ascii_case("about:blank");
                if !is_blank && !page_may_open_url(self.current.as_ref(), site_lock, &url) {
                    diag::event(
                        "ipc_policy_violation",
                        &[("kind", "WindowOpenRequestSchemeBlocked".into()), ("to", diag::redact_log_url(&url.to_string()))],
                    );
                    self.show_toast("Blockerad av säkerhetspolicy");
                } else {
                    let container = self.container;
                    let mut at = self.active + 1;
                    while at < self.tabs.len() && self.tabs[at].opener == Some(self.navigation) {
                        at += 1;
                    }
                    let mut tab = Tab::new();
                    tab.zoom = self.settings.zoom as f32 / 100.0;
                    tab.opener = Some(self.navigation);
                    tab.container = container;
                    tab.pending_window_id = (window_id > 0).then_some(window_id);
                    tab.pending_opener_id = (!noopener && opener_window_id > 0).then_some(opener_window_id);
                    self.tabs.insert(at, tab);
                    self.tab_mru.on_insert(at, self.tabs.len());
                    self.switch_to(at);
                    if !is_blank {
                        self.navigate(url, false);
                    }
                    self.request_redraw();
                }
            }
            multiprocess::HostEvent::WindowCloseRequest { window_id } => {
                if self.tabs.len() > 1 {
                    let target_idx = if self.remote.as_ref().is_some_and(|r| r.window_id() == window_id) {
                        Some(self.active)
                    } else {
                        self.tabs.iter().position(|t| t.remote.as_ref().is_some_and(|r| r.window_id() == window_id))
                    };
                    if let Some(idx) = target_idx {
                        self.close_tab(idx);
                    }
                }
            }
            multiprocess::HostEvent::WindowFocusRequest { window_id } => {
                if let Some(idx) = self.tabs.iter().position(|t| t.remote.as_ref().is_some_and(|r| r.window_id() == window_id))
                    && idx != self.active
                {
                    self.switch_to(idx);
                }
            }
            multiprocess::HostEvent::AudioState { navigation_id, audible } => {
                if navigation_id == self.navigation {
                    self.audible = audible;
                    self.request_redraw();
                }
            }
            multiprocess::HostEvent::Fullscreen { navigation_id, enter, video } => {
                if navigation_id == self.navigation {
                    self.set_fullscreen(enter, None);
                    if enter {
                        self.remote_player = self.remote.as_ref().zip(video).map(|(r, v)| (r.pid(), navigation_id, v));
                    }
                }
            }
            multiprocess::HostEvent::FindResult { navigation_id, total, current } => {
                if navigation_id == self.navigation {
                    self.remote_find = (current as usize, total as usize);
                    self.request_redraw();
                }
            }
            multiprocess::HostEvent::OpenFilePicker { navigation_id, node, multiple } => {
                if navigation_id == self.navigation {
                    self.open_file_picker(node as slop_html::NodeId, multiple);
                }
            }
            multiprocess::HostEvent::DownloadData { navigation_id, url, name, body } => {
                if navigation_id == self.navigation {
                    let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                    let motw_host = verified_download_motw_url(&url, self.current.as_ref(), site_lock);
                    let safe_url = Url::parse(&motw_host).unwrap_or(url);
                    let referrer = self.current.as_ref().filter(|c| c.scheme().starts_with("http")).map(Url::to_string);
                    if downloads::is_executable(&name) {
                        self.prompt_executable_download(navigation_id, 0, safe_url, referrer, name, body);
                    } else if !allow_auto_download(&mut self.download_timestamps, Instant::now()) {
                        diag::event("ipc_policy_violation", &[("kind", "DownloadRateLimited".into()), ("name", name)]);
                        self.show_toast("För många automatiska hämtningar blockerades");
                    } else {
                        let dir = self.settings.downloads();
                        let result = downloads::save_with_source(&dir, &name, &body, Some(&motw_host), referrer.as_deref())
                            .map(|p| (p, body.len() as u64))
                            .map_err(|e| e.to_string());
                        self.downloaded(navigation_id, 0, safe_url, name, result);
                    }
                }
            }
            multiprocess::HostEvent::CredentialsSubmitted { navigation_id, origin, username, password } => {
                if navigation_id == self.navigation {
                    let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                    if can_accept_submitted_credentials(
                        self.committed_origin.as_deref(),
                        self.current.as_ref(),
                        site_lock,
                        &origin,
                    ) {
                        if can_prompt_save_password(
                            self.settings.password_manager,
                            self.committed_origin.as_deref(),
                            self.current.as_ref(),
                            site_lock,
                            &origin,
                        ) {
                            self.prompt_save_password(origin, username, password);
                        }
                    } else {
                        diag::event(
                            "ipc_policy_violation",
                            &[("kind", "CredentialsSubmittedOriginMismatch".into()), ("origin", origin)],
                        );
                    }
                }
            }
            multiprocess::HostEvent::LoginFormDetected { navigation_id, origin } => {
                if navigation_id == self.navigation {
                    let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                    if can_accept_submitted_credentials(
                        self.committed_origin.as_deref(),
                        self.current.as_ref(),
                        site_lock,
                        &origin,
                    ) {
                        self.autofill_login_for_origin(&origin, false);
                    } else {
                        diag::event(
                            "ipc_policy_violation",
                            &[("kind", "LoginFormDetectedOriginMismatch".into()), ("origin", origin)],
                        );
                    }
                }
            }
            multiprocess::HostEvent::PageIndexText { navigation_id, url, title, text } => {
                if navigation_id == self.navigation && self.settings.fulltext_index {
                    let site_lock = self.remote.as_ref().and_then(|r| r.site_lock());
                    if validate_load_finished_url(site_lock, &url).is_ok() {
                        if self.page_index.record(&url, &title, &text) {
                            self.page_index.save();
                        }
                    } else {
                        diag::event(
                            "ipc_policy_violation",
                            &[("kind", "PageIndexTextSiteLockMismatch".into()), ("url", diag::redact_log_url(&url))],
                        );
                    }
                }
            }
            multiprocess::HostEvent::EditState { navigation_id, editing } => {
                if navigation_id == self.navigation {
                    self.page_editing = editing;
                    self.caret_since = Instant::now();
                    self.request_redraw();
                }
            }
            multiprocess::HostEvent::A11yTreeUpdated { navigation_id, title, focus_node, nodes } => {
                if navigation_id == self.navigation {
                    self.remote_a11y = Some(a11y::A11yDocumentSnapshot {
                        title,
                        focus_dom_node: focus_node,
                        nodes,
                    });
                    self.sync_a11y();
                }
            }
            multiprocess::HostEvent::Crashed { pid, reason } => {
                // Only treat as a tab crash if `pid` still matches the active
                // renderer process; an exit event from an older swapped-out
                // renderer (e.g. cross-site process swap) must never kill the
                // newly spawned renderer.
                if self.remote.as_ref().is_some_and(|r| r.pid() == pid) {
                    self.remote = None;
                    self.loading = false;
                    self.live = false;
                    self.remote_title = Some("Fliken kraschade".into());
                    let url = self.current.clone().unwrap_or_else(|| Url::parse("about:error").unwrap());
                    let (summary, details) = reason.split_once("\n\n").unwrap_or((&reason, ""));
                    let sandbox_failed = summary.starts_with("Sandlådan kunde inte aktiveras");
                    let heading = if sandbox_failed { "Sandlådan saknas" } else { "Fliken kraschade" };
                    self.remote_title = Some(heading.into());
                    let body = if sandbox_failed {
                        format!("{summary}. Sidan laddades inte eftersom rendererprocessens sandlåda inte kunde sättas upp.")
                    } else {
                        format!("{summary}. Tryck F5 eller klicka på Ladda om för att starta en ny rendererprocess.")
                    };
                    diag::event("tab_crashed", &[("url", diag::redact_log_url(&url.to_string())), ("reason", summary.to_string())]);
                    let theme = theme::Theme::for_mode(self.settings.theme);
                    self.show(if details.is_empty() {
                        pages::message_page(url, heading, &body, &theme)
                    } else {
                        pages::message_page_with_details(url, heading, &body, details, &theme)
                    });
                }
            }
        }
    }

    /// Note where the page being left was scrolled to.
    fn remember_scroll(&mut self) {
        self.pending_scroll = None;
        if let (Some(current), false) = (&self.current, self.loading) {
            self.scroll_memory.insert(current.to_string(), self.scroll_y);
            if self.scroll_memory.len() > 200 {
                self.scroll_memory.clear();
            }
        }
    }

    /// Stop loading: the next result of this navigation is ignored.
    /// If the previous page is still held on screen, restore the address bar
    /// and history back to it cleanly.
    fn stop(&mut self) {
        self.next_navigation += 1;
        self.navigation = self.next_navigation;
        self.loading = false;
        if let Some(hub) = self.debugger_hub.take() {
            hub.shutdown();
        }
        self.page_events = None;
        self.js_dialog = None;
        self.load_info = LoadInfo::default();
        if let Some(page) = &self.page {
            let page_url = page.url.clone();
            if self.current.as_ref().is_some_and(|c| c != &page_url) {
                if self.history.last() == Some(&page_url) {
                    self.history.pop();
                }
                self.current = Some(page_url.clone());
                if !self.editing {
                    self.address = shown_address(&page_url);
                }
                self.favicon = if page_url.scheme() == "about" {
                    icons::app_icon_image()
                } else {
                    page_url.host().and_then(|h| self.favicon_cache.get(&h.to_ascii_lowercase()).cloned())
                };
                let title = page.title.clone().unwrap_or_else(|| page_url.to_string());
                self.set_title(&title);
            }
        }
        self.request_redraw();
    }

    /// Bottom-corner status pill text: hovered link URL, or (after 250 ms) a
    /// quiet loading notice while a navigation waits on the network.
    fn status_text(&self) -> Option<String> {
        if self.remote.is_some()
            && let Some(url) = &self.remote_hover_url
        {
            return Some(url.clone());
        }
        if let (Some(node), Some(page)) = (self.hovered, &self.page) {
            if let Some(Ok(url)) = page.link_target(node) {
                return Some(url.to_string());
            }
        }
        if self.loading && self.load_info.started.is_some_and(|t| t.elapsed() >= Duration::from_millis(250)) {
            let host = self.current.as_ref().and_then(|u| u.host()).unwrap_or("");
            let stage = self.load_info.stage;
            if host.is_empty() {
                return Some(format!("{stage} …"));
            }
            if stage.is_empty() || stage == "Hämtar sidan" {
                return Some(format!("Väntar på {host} …"));
            }
            return Some(format!("{stage} · {host} …"));
        }
        None
    }

    fn reload(&mut self) {
        self.reload_with(false);
    }

    /// Load the page again; `hard`: bypass the cache for everything on it.
    /// Whether the shown page has an animation or transition running where
    /// it can be seen (at the scroll position the window shows).
    fn animation_in_view(&self) -> bool {
        let (Some(page), Some((_, layout))) = (&self.page, &self.layout) else {
            return self.page.as_ref().is_some_and(Page::animating);
        };
        let height = self.viewport_css().1;
        page.animating_in_view(layout, self.scroll_y, self.scroll_y + height)
    }

    /// Fast GPU compositor animation step: when every active animation/transition
    /// on the page only animates `transform` / `opacity` and stays mid-flight,
    /// update the cached GPU scene in place and request a redraw with zero
    /// restyle, zero relayout and zero display-list rebuild.
    fn try_compositor_animation_frame(&mut self) -> bool {
        if self.layout_dirty != LayoutDirty::Clean {
            return false;
        }
        let (Some(page), Some(_)) = (&self.page, &self.layout) else { return false };
        let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface else { return false };
        if !gpu.has_cached_scene() {
            return false;
        }
        let Some(updates) = page.sample_compositor_animations() else {
            return false;
        };
        if !gpu.apply_compositor_animations(&updates) {
            return false;
        }
        self.request_redraw();
        true
    }

    /// Shows or hides the load timing chart.
    fn toggle_timings(&mut self) {
        self.show_timings = !self.show_timings;
        self.request_redraw();
    }

    fn reload_with(&mut self, hard: bool) {
        let target = self
            .https_only
            .active_interstitial()
            .filter(|_| self.current.as_ref().is_some_and(|u| u.without_fragment().to_string() == HTTPS_ONLY))
            .map(|p| p.http_url.clone())
            .or_else(|| self.current.clone());
        if let Some(url) = target {
            self.hard_reload = hard;
            if hard && !self.background {
                self.show_toast("Läser in utan cache…");
            }
            // The reloaded page comes back where it was scrolled to.
            let y = self.scroll_y;
            self.navigate_with(url, false, true, None);
            self.pending_scroll = Some(y);
        }
    }

    fn viewport_css(&self) -> (f32, f32) {
        let (s, ps) = (self.scale(), self.page_scale());
        let left_px = self.sidebar_docked_width_px();
        let (inset_r, inset_b) = self.devtools_insets_px();
        (
            (self.canvas.width as f32 - left_px - inset_r).max(1.0) / ps,
            (self.canvas.height as f32 - self.toolbar_height() * s - inset_b).max(1.0) / ps,
        )
    }

    fn max_scroll(&self) -> f32 {
        let (_, vh) = self.viewport_css();
        if self.remote.is_some() {
            return (self.remote_doc_height - vh).max(0.0);
        }
        self.layout.as_ref().map_or(0.0, |(_, l)| (l.height - vh).max(0.0))
    }

    /// The scrollbar as it is drawn now.
    fn scrollbar(&self) -> Option<view::Scrollbar> {
        let content_h = if self.remote.is_some() {
            (self.remote_doc_height > 0.0).then_some(self.remote_doc_height)?
        } else {
            self.layout.as_ref()?.1.height
        };
        let (_, inset_b) = self.devtools_insets_px();
        let vz = self.visual_zoom();
        view::Scrollbar::new_from((self.canvas.height as f32 - inset_b).max(1.0), content_h * vz, self.scroll_y * vz, self.scale(), self.toolbar_height())
    }

    /// A press on the scrollbar: grab the thumb, or page towards a press on
    /// the track. Returns whether the press was on the scrollbar.
    fn press_scrollbar(&mut self) -> bool {
        let (x, y) = self.cursor;
        let (inset_r, _) = self.devtools_insets_px();
        if !view::Scrollbar::hit_x(x, (self.canvas.width as f32 - inset_r).max(1.0), self.scale()) {
            return false;
        }
        let Some(bar) = self.scrollbar() else { return false };
        self.smooth_scroll.cancel();
        if y >= bar.thumb_y && y <= bar.thumb_y + bar.thumb_h {
            self.scrollbar_grab = Some(y - bar.thumb_y);
            self.request_redraw();
        } else {
            let page = self.viewport_css().1 * 0.9;
            self.scroll_by(if y < bar.thumb_y { -page } else { page });
        }
        true
    }

    /// Follow the mouse with the thumb grabbed `grab` pixels below its top.
    fn drag_scrollbar(&mut self, grab: f32) {
        let Some(bar) = self.scrollbar() else { return };
        let target = bar.fraction_at(self.cursor.1 - grab) * self.max_scroll();
        self.scroll_by(target - self.scroll_y);
    }

    /// Scroll the innermost element under the cursor that scrolls its own
    /// overflow and has further to go that way (`dx` sideways, `dy` down).
    /// False: none did, the wheel is the page's.
    fn scroll_element(&mut self, dx: f32, dy: f32) -> bool {
        let Some((_, layout)) = &self.layout else { return false };
        if layout.scrollers.is_empty() {
            return false;
        }
        let Some(page) = &self.page else { return false };
        let found = std::iter::successors(self.element_under_cursor(), |&n| page.dom.parent(n))
            .find_map(|node| element_scroll_step(&layout.scrollers, &self.element_scroll, node, dx, dy).map(|to| (node, to)));
        let Some((node, to)) = found else { return false };
        self.element_scroll.insert(node, to);
        if let (true, Some(events)) = (self.live, &self.page_events) {
            let _ = events.send(PageEvent::ElementScrolled(node, to));
        }
        // Fast zero-relayout GPU inner scroll: shift the scroller's spatial
        // nodes directly inside `CachedPageScene` without rebuilding layout.
        if self.layout_dirty == LayoutDirty::Clean
            && let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface
            && gpu.update_element_scroll(node, to)
        {
            self.element_scroll_hit_dirty = true;
            self.request_redraw();
            return true;
        }
        self.element_scroll_hit_dirty = false;
        self.relayout_keeping_styles();
        true
    }

    /// Synchronise `layout.boxes`/`links` after zero-relayout GPU inner scrolls
    /// right before hit-testing a click.
    fn sync_element_scroll_layout(&mut self) {
        if !self.element_scroll_hit_dirty {
            return;
        }
        self.element_scroll_hit_dirty = false;
        let (vw, vh) = self.viewport_css();
        let page_scale = self.page_scale();
        let (Some(page), Some((_, layout))) = (&self.page, &mut self.layout) else { return };
        let kept = layout.styles.take();
        let new_layout = page.render_with(&mut self.fonts, vw, vh, page_scale, self.focus, &self.element_scroll, kept, None);
        *layout = new_layout;
    }

    /// The scrolling keys: the element under the cursor that scrolls and
    /// has further to go, else the page.
    /// The same sideways (the left and right arrows).
    fn scroll_keys_x(&mut self, dx: f32) {
        if !self.scroll_element(dx, 0.0) {
            self.scroll_page_x_by(dx);
        }
    }

    fn scroll_keys(&mut self, dy: f32) {
        self.smooth_scroll.cancel();
        if !self.scroll_element(0.0, dy) {
            self.scroll_by(dy);
        }
    }

    /// Only the first step of a physical input carries a wheel event.
    /// Key scrolling and interpolated steps carry movement alone.
    fn send_remote_scroll(&self, dx: f32, dy: f32, wheel: Option<(f32, f32)>) -> bool {
        let Some(remote) = &self.remote else { return false };
        let (x_css, y_css) = self.remote_point();
        let y_css = y_css.max(0.0);
        if !remote.route_scroll(dx, dy, x_css, y_css, wheel) {
            let _ = remote.send(&slop_ipc::BrowserToRenderer::ScrollBy { dx, dy, x_css, y_css, wheel });
        }
        true
    }

    /// Scroll the main document directly to absolute vertical offset `y` (CSS px),
    /// bypassing pointer hit-testing of inner overflow containers and OOPIFs.
    fn scroll_document_to_y(&mut self, y: f32) {
        let clamped = y.clamp(0.0, self.max_scroll());
        if let Some(remote) = &self.remote {
            self.scroll_y = clamped;
            let _ = remote.send(&slop_ipc::BrowserToRenderer::ScrollTo { scroll_y: clamped });
            self.request_redraw();
            return;
        }
        if self.layout.is_none() {
            return;
        }
        if (clamped - self.scroll_y).abs() < 0.01 && !(clamped == 0.0 && self.scroll_y > 0.0) {
            return;
        }
        self.scroll_y = clamped;
        if let (true, Some(events)) = (self.live, &self.page_events) {
            let _ = events.send(PageEvent::Scrolled(self.scroll_y));
        }
        self.update_hover();
        self.request_redraw();
    }

    fn scroll_by(&mut self, dy: f32) {
        if self.send_remote_scroll(0.0, dy, None) {
            return;
        }
        // Wait for the first layout of a brand-new page instead of clamping
        // an existing scroll position (e.g. from a preview or history restore)
        // down to 0.
        if self.layout.is_none() {
            return;
        }
        let next = (self.scroll_y + dy).clamp(0.0, self.max_scroll());
        if (next - self.scroll_y).abs() < 0.01 {
            return;
        }
        self.scroll_y = next;
        if let (true, Some(events)) = (self.live, &self.page_events) {
            let _ = events.send(PageEvent::Scrolled(self.scroll_y));
        }
        self.update_hover();
        self.request_redraw();
    }

    /// A sideways wheel the elements under the pointer could not take: the
    /// page scrolls, when it is wider than the window. (Layout moves the
    /// page's content for it: the document's entry in `element_scroll`.)
    fn scroll_page_x_by(&mut self, dx: f32) {
        if self.send_remote_scroll(dx, 0.0, None) {
            return;
        }
        let Some((_, layout)) = &self.layout else { return };
        let max = (layout.width - self.viewport_css().0).max(0.0);
        let at = self.element_scroll.get(&slop_html::Document::ROOT).map_or(0.0, |s| s.x);
        let to = ScrollOffset::new((at + dx).clamp(0.0, max), 0.0);
        if (to.x - at).abs() < 0.5 {
            return;
        }
        self.element_scroll.insert(slop_html::Document::ROOT, to);
        if let (true, Some(events)) = (self.live, &self.page_events) {
            let _ = events.send(PageEvent::ElementScrolled(slop_html::Document::ROOT, to));
        }
        self.relayout_keeping_styles();
    }

    /// The link element under the mouse pointer, if any.
    fn link_under_cursor(&self) -> Option<slop_html::NodeId> {
        let (x, y) = self.cursor;
        if self.point_in_chrome(x, y) {
            return None;
        }
        let (s, ps) = (self.scale(), self.page_scale());
        let top = self.toolbar_height() * s;
        let left = self.sidebar_docked_width_px();
        if x < left || y < top {
            return None;
        }
        let (_, layout) = self.layout.as_ref()?;
        layout.link_at_viewport((x - left) / ps, (y - top) / ps, self.scroll_y)
    }

    /// The pointer and modifier keys now, for a UI event; `buttons` held.
    fn ui_init(&self, buttons: u16) -> script::UiInit {
        let (x, y) = self.page_point();
        let m = self.modifiers;
        let modifiers = u8::from(m.control_key()) | u8::from(m.shift_key()) << 1 | u8::from(m.alt_key()) << 2 | u8::from(m.super_key()) << 3;
        script::UiInit { x, y: y - self.scroll_y, buttons, modifiers, ..Default::default() }
    }

    /// Tell the page's scripts about user input (when they run).
    fn send_ui(&self, node: Option<slop_html::NodeId>, kind: &'static str, init: script::UiInit) {
        if let (true, Some(events)) = (self.live, &self.page_events) {
            let _ = events.send(PageEvent::Ui(node, kind, init));
        }
    }

    fn clear_remote_hover(&mut self) {
        if self.remote_hovered {
            self.remote_hovered = false;
            if let Some(remote) = &self.remote {
                let _ = remote.send(&slop_ipc::BrowserToRenderer::MouseMove {
                    x_css: -1.0,
                    y_css: -1.0,
                    buttons: 0,
                });
            }
        }
    }

    /// Deliver the last position of every input burst. The remote renderer
    /// already coalesces consecutive moves, in order with button events.
    /// Dropping moves here instead could leave :hover on the previous card
    /// indefinitely when the user stopped inside the frame interval.
    fn pointer_moved(&mut self, was_on_page: bool) {
        let in_chrome = self.point_in_chrome(self.cursor.0, self.cursor.1);
        if let Some(remote) = &self.remote {
            let (x_css, y_css) = self.remote_point();
            let buttons = u16::from(self.press.is_some());
            let (x_css, y_css) = if in_chrome || x_css < 0.0 || y_css < 0.0 {
                if !was_on_page && !self.remote_hovered {
                    return;
                }
                self.remote_hovered = false;
                // Entering browser chrome does not generate CursorLeft.
                (-1.0, -1.0)
            } else {
                self.remote_hovered = true;
                (x_css, y_css)
            };
            if y_css < 0.0 || !remote.route_mouse_move(x_css, y_css, buttons) {
                let _ = remote.send(&slop_ipc::BrowserToRenderer::MouseMove { x_css, y_css, buttons });
            }
            return;
        }
        if !self.live || in_chrome {
            return;
        }
        let node = self.element_under_cursor();
        let buttons = u16::from(self.press.is_some());
        self.pointer_over_changed(node, buttons);
        if self.last_move.is_some_and(|t| t.elapsed() < ANIMATION_FRAME) {
            return;
        }
        if let Some(node) = node {
            self.last_move = Some(Instant::now());
            let init = self.ui_init(buttons);
            self.send_ui(Some(node), "pointermove", init.clone());
            self.send_ui(Some(node), "mousemove", init);
        }
    }

    /// The element under the pointer is now `node` (in-process pages):
    /// out/over where it changed.
    fn pointer_over_changed(&mut self, node: Option<slop_html::NodeId>, buttons: u16) {
        let before = self.pointer_over.filter(|(n, _)| *n == self.navigation).map(|(_, node)| node);
        if before == node {
            return;
        }
        if let Some(old) = before {
            let init = script::UiInit { related: node, ..self.ui_init(buttons) };
            self.send_ui(Some(old), "pointerout", init.clone());
            self.send_ui(Some(old), "mouseout", init);
        }
        if let Some(new) = node {
            let init = script::UiInit { related: before, ..self.ui_init(buttons) };
            self.send_ui(Some(new), "pointerover", init.clone());
            self.send_ui(Some(new), "mouseover", init);
        }
        self.pointer_over = node.map(|n| (self.navigation, n));
    }

    /// After a layout or when the pointer left the window (in-process
    /// pages): a still pointer may be over another element now. Boundary
    /// events only, no move (Pointer Events 3, boundary events after layout
    /// changes).
    fn recheck_pointer_over(&mut self) {
        if !self.live || self.remote.is_some() || self.pointer_over.is_none_or(|(n, _)| n != self.navigation) {
            return;
        }
        let node = if self.cursor.0 < 0.0 { None } else { self.element_under_cursor() };
        let buttons = u16::from(self.press.is_some());
        self.pointer_over_changed(node, buttons);
    }

    /// A key for the page's scripts: keydown (and keypress for characters)
    /// or keyup, at the focused element.
    fn key_to_page(&self, event: &KeyEvent, down: bool) {
        if let Some(remote) = &self.remote {
            if self.editing {
                return;
            }
            let (key, code, key_code) = dom_key(event);
            let m = self.modifiers;
            let modifiers = u8::from(m.control_key()) | u8::from(m.shift_key()) << 1 | u8::from(m.alt_key()) << 2 | u8::from(m.super_key()) << 3;
            let text = key_text(event);
            if !remote.route_key(down, key.clone(), code.clone(), key_code, event.repeat, text.clone(), modifiers) {
                let _ = remote.send(&slop_ipc::BrowserToRenderer::Key { down, key, code, key_code, repeat: event.repeat, text, modifiers });
            }
            return;
        }
        if !self.live || self.editing {
            return;
        }
        let (key, code, key_code) = dom_key(event);
        let text = key_text(event);
        let init = script::UiInit { key, code, key_code, repeat: event.repeat, text: text.clone(), ..self.ui_init(0) };
        // (AltGr is Ctrl and Alt held: a character typed with it still types.)
        let alt_gr = self.modifiers.control_key() && self.modifiers.alt_key() && text.is_some();
        let typed = matches!(&event.logical_key, Key::Character(_)) && ((!self.modifiers.control_key() && !self.modifiers.alt_key()) || alt_gr);
        if down {
            self.send_ui(self.focus, "keydown", init.clone());
            if typed || event.logical_key == Key::Named(NamedKey::Enter) {
                let press_code = init.key.chars().next().map_or(13, |c| if init.key.chars().count() == 1 { c as u32 } else { 13 });
                self.send_ui(self.focus, "keypress", script::UiInit { key_code: press_code, ..init });
            }
        } else {
            self.send_ui(self.focus, "keyup", init);
        }
    }

    fn update_hover(&mut self) {
        if let Some(p) = &mut self.palette {
            let hit = self.chrome_geo.hit(self.cursor.0, self.cursor.1);
            let new_hover = match hit {
                chrome::ChromeHover::PaletteRow(i) => Some(i),
                _ => None,
            };
            if new_hover != p.hover {
                p.hover = new_hover;
                self.request_redraw();
            }
            self.set_cursor(if new_hover.is_some() { CursorIcon::Pointer } else { CursorIcon::Default });
            return;
        }
        if self.zapper_mode {
            let over_page = !self.point_in_chrome(self.cursor.0, self.cursor.1);
            self.set_cursor(if over_page { CursorIcon::Crosshair } else { CursorIcon::Default });
            self.request_redraw();
            return;
        }
        let chrome_hit = if self.menu.is_some() {
            chrome::ChromeHover::None
        } else {
            self.chrome_geo.hit(self.cursor.0, self.cursor.1)
        };
        let hovered = if chrome_hit == chrome::ChromeHover::None && self.menu.is_none() && !self.site_popover {
            self.link_under_cursor()
        } else {
            None
        };
        let mut changed = false;
        if chrome_hit != self.chrome_hover {
            self.chrome_hover = chrome_hit;
            self.hover_since = (chrome_hit != chrome::ChromeHover::None).then(Instant::now);
            changed = true;
        }
        if hovered != self.hovered {
            if let (Some(node), Some(page)) = (hovered, &self.page) {
                if let Some(u) = page.dom.element(node).and_then(|e| e.attr("href")).and_then(|h| page.base.join(h).ok()) {
                    let client = self.active_client();
                    client.preconnect(&u);
                    if speculate::should_hover_prefetch(&page.url, &u) {
                        speculate::prefetch_urls(client, vec![u]);
                    }
                }
            }
            self.hovered = hovered;
            changed = true;
        }
        if changed {
            let icon = if self.chrome_hover != chrome::ChromeHover::None {
                self.chrome_hover.cursor()
            } else if self.hovered.is_some() {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            };
            self.set_cursor(icon);
            self.request_redraw();
        }
    }

    /// Give the address field the keyboard, its whole text selected.
    fn begin_editing(&mut self) {
        self.site_popover = false;
        self.editing = true;
        self.edit.set(&self.address);
        self.edit.select_all();
        self.suggestions.clear();
        self.suggestion = None;
        self.request_redraw();
    }

    fn stop_editing(&mut self) {
        self.editing = false;
        self.suggestions.clear();
        self.address = self.current.as_ref().map(shown_address).unwrap_or_default();
        self.request_redraw();
    }

    /// Suggestions for what is typed now: `@keyword` scopes (`@tabs`,
    /// `@bookmarks`, `@history`), `!bang` search shortcuts, or open tabs,
    /// bookmarks, visited pages and a default search row.
    fn update_suggestions(&mut self) {
        let mut tabs: Vec<(usize, String, String)> = (0..self.tabs.len())
            .filter(|&i| i != self.active)
            .filter_map(|i| Some((i, self.tabs[i].current.as_ref()?.to_string(), self.tab_title(i))))
            .collect();
        let other_tab_count = tabs.len();
        if let Some(cur) = self.current.as_ref() {
            tabs.push((self.active, cur.to_string(), self.tab_title(self.active)));
        }
        // What was typed, without an inline completion's selected rest.
        let typed = match self.edit.selection() {
            Some((a, b)) if b == self.edit.text().len() => &self.edit.text()[..a],
            _ => self.edit.text(),
        };
        self.suggestions = bangs::suggest_for_input(
            typed,
            &tabs,
            other_tab_count,
            &self.visits,
            &self.bookmarks,
            &self.page_index,
            self.settings.search,
        );
        self.suggestion = None;
    }

    fn suggestion_under_cursor(&self) -> Option<usize> {
        chrome::suggestion_at(self.cursor.0, self.cursor.1, self.suggestions.len(), self.chrome_geo.address.field, self.toolbar_height(), self.scale())
    }

    /// Go where suggestion `i` points: fill a keyword/bang prefix, switch to
    /// its tab, or navigate to its page.
    fn take_suggestion(&mut self, i: usize) {
        let Some(s) = self.suggestions.get(i).cloned() else { return };
        if let Some(fill) = s.fill {
            self.edit.set(&fill);
            self.update_suggestions();
            self.request_redraw();
            return;
        }
        self.stop_editing();
        match (s.tab, Url::parse(&s.url)) {
            (Some(tab), _) if tab < self.tabs.len() => self.switch_to(tab),
            (_, Ok(url)) => self.navigate_from_chrome(url),
            _ => {}
        }
    }

    /// The caret position in the address field under window x.
    fn address_offset_at(&mut self, x: f32) -> usize {
        let g = self.chrome_geo.address;
        view::offset_at(&mut self.fonts, self.edit.text(), x - g.origin, g.size)
    }

    /// Keys while the address field has the keyboard.
    fn on_address_key(&mut self, event: &KeyEvent) {
        let ctrl = self.modifiers.control_key();
        let shift = self.modifiers.shift_key();
        let clipboard = || arboard::Clipboard::new();
        let mut typed = false;
        match &event.logical_key {
            Key::Named(NamedKey::Enter) if self.suggestion.is_some() => {
                return self.take_suggestion(self.suggestion.unwrap_or(0));
            }
            Key::Named(NamedKey::Tab) if !ctrl => {
                let idx = self.suggestion.unwrap_or(0);
                if self.suggestions.get(idx).is_some_and(|s| s.fill.is_some()) {
                    return self.take_suggestion(idx);
                }
            }
            // ↑ and ↓ walk the suggestions, putting each one's address (or keyword fill) in the field.
            Key::Named(key @ (NamedKey::ArrowDown | NamedKey::ArrowUp)) if !self.suggestions.is_empty() => {
                let n = self.suggestions.len();
                self.suggestion = match (self.suggestion, key) {
                    (None, NamedKey::ArrowDown) => Some(0),
                    (None, _) => Some(n - 1),
                    (Some(i), NamedKey::ArrowDown) => (i + 1 < n).then_some(i + 1),
                    (Some(i), _) => i.checked_sub(1),
                };
                if let Some(i) = self.suggestion {
                    let text = self.suggestions[i].fill.clone().unwrap_or_else(|| self.suggestions[i].url.clone());
                    if !text.is_empty() {
                        self.edit.set(&text);
                    }
                }
                return self.request_redraw();
            }
            Key::Named(NamedKey::Enter) => {
                let mut input = self.edit.text().to_string();
                if let Some(kw) = bangs::parse_keyword(&input) {
                    if !self.suggestions.is_empty() {
                        return self.take_suggestion(0);
                    }
                    if kw.query.is_empty() {
                        match kw.scope {
                            bangs::KeywordScope::Bookmarks => self.navigate_to_input(pages::BOOKMARKS),
                            bangs::KeywordScope::History => self.navigate_to_input(pages::HISTORY),
                            bangs::KeywordScope::Pages => {
                                self.search_query.clear();
                                self.navigate_to_input(pages::SEARCH);
                            }
                            bangs::KeywordScope::Tabs => {}
                        }
                    } else if kw.scope == bangs::KeywordScope::Pages {
                        self.search_query = kw.query.to_string();
                        self.navigate_to_input(pages::SEARCH);
                    }
                    return;
                }
                // Ctrl+Enter: "example" → www.example.com.
                if ctrl && !input.contains(['.', ':', '/', ' ']) && !input.trim().is_empty() {
                    input = format!("www.{}.com", input.trim());
                }
                self.navigate_to_input(&input);
            }
            Key::Named(NamedKey::Escape) => self.stop_editing(),
            Key::Named(NamedKey::Backspace) => self.edit.backspace(ctrl),
            Key::Named(NamedKey::Delete) => self.edit.delete(ctrl),
            Key::Named(NamedKey::ArrowLeft) => self.edit.left(ctrl, shift),
            Key::Named(NamedKey::ArrowRight) => self.edit.right(ctrl, shift),
            Key::Named(NamedKey::Home) => self.edit.move_to(0, shift),
            Key::Named(NamedKey::End) => self.edit.move_to(usize::MAX, shift),
            Key::Named(NamedKey::Space) if !ctrl => self.edit.insert(" "),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("a") => self.edit.select_all(),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("v") => {
                if let Ok(text) = clipboard().and_then(|mut c| c.get_text()) {
                    self.edit.insert(text.trim());
                }
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("c") => {
                // Nothing selected copies the whole address.
                let text = match self.edit.selected_text() {
                    "" => self.edit.text().to_string(),
                    s => s.to_string(),
                };
                let _ = clipboard().and_then(|mut c| c.set_text(text));
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("x") => {
                let text = self.edit.cut();
                if !text.is_empty() {
                    let _ = clipboard().and_then(|mut c| c.set_text(text));
                }
            }
            _ if !ctrl => {
                if let Some(text) = event.text.as_ref().filter(|t| t.chars().all(|c| !c.is_control())) {
                    self.edit.insert(text);
                    typed = true;
                }
            }
            _ => {}
        }
        if !self.editing {
            return; // Enter went somewhere
        }
        // Typing at the end completes a host visited before, inline.
        if typed && self.edit.caret() == self.edit.text().len() {
            let input = self.edit.text().to_string();
            if let Some(full) = self.visits.complete(&input) {
                self.edit.complete(&input, &full[input.len()..]);
            }
        }
        if !matches!(event.logical_key, Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight | NamedKey::Home | NamedKey::End | NamedKey::Shift | NamedKey::Control)) {
            self.update_suggestions();
        }
        self.request_redraw();
    }

    /// Typing into the open console: Enter runs the line in the page.
    fn on_console_key(&mut self, event: &KeyEvent) -> bool {
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => self.show_console = false,
            Key::Named(NamedKey::Backspace) => {
                self.console_input.pop();
            }
            Key::Named(NamedKey::Space) => self.console_input.push(' '),
            Key::Named(NamedKey::ArrowUp) if !self.console_history.is_empty() => {
                self.console_recall = self.console_recall.saturating_sub(1);
                self.console_input = self.console_history[self.console_recall].clone();
            }
            Key::Named(NamedKey::ArrowDown) if !self.console_history.is_empty() => {
                self.console_recall = (self.console_recall + 1).min(self.console_history.len());
                self.console_input = self.console_history.get(self.console_recall).cloned().unwrap_or_default();
            }
            Key::Named(NamedKey::Enter) => {
                let code = std::mem::take(&mut self.console_input);
                if code.trim().is_empty() {
                    return true;
                }
                self.console.push(format!("› {code}"));
                self.console_history.push(code.clone());
                self.console_recall = self.console_history.len();
                let sent = if let Some(remote) = &self.remote {
                    self.live && remote.send(&slop_ipc::BrowserToRenderer::Eval { code }).is_ok()
                } else {
                    self.live && self.page_events.as_ref().is_some_and(|e| e.send(PageEvent::Eval(code)).is_ok())
                };
                if !sent {
                    self.console.push("✖ Sidan kör inga skript".into());
                }
            }
            Key::Character(c) => self.console_input.push_str(c),
            _ => return false,
        }
        self.request_redraw();
        true
    }

    fn on_key(&mut self, event: &KeyEvent) {
        let ctrl = self.modifiers.control_key();
        let alt = self.modifiers.alt_key();
        let page_step = self.viewport_css().1 * 0.9;

        let shift = self.modifiers.shift_key();
        if self.palette.is_some() {
            return self.on_palette_key(event);
        }
        if let Some(peek) = &mut self.peek {
            match &event.logical_key {
                Key::Named(NamedKey::Escape) => {
                    self.peek = None;
                    self.peek_geo = None;
                }
                Key::Named(NamedKey::Enter) => {
                    let url = peek.url.clone();
                    self.peek = None;
                    self.peek_geo = None;
                    self.open_tab(Some(url), true);
                    return;
                }
                Key::Named(NamedKey::ArrowDown) => peek.scroll_y += 40.0,
                Key::Named(NamedKey::ArrowUp) => peek.scroll_y = (peek.scroll_y - 40.0).max(0.0),
                Key::Named(NamedKey::PageDown) => peek.scroll_y += 240.0,
                Key::Named(NamedKey::PageUp) => peek.scroll_y = (peek.scroll_y - 240.0).max(0.0),
                _ => {}
            }
            return self.request_redraw();
        }
        if self.hints.is_some() {
            return self.on_hints_key(event);
        }
        if self.zapper_mode && event.logical_key == Key::Named(NamedKey::Escape) {
            self.zapper_mode = false;
            self.set_cursor(CursorIcon::Default);
            self.show_toast("Element-zapper avslutad");
            return self.request_redraw();
        }
        // Keyboard navigation while a menu is open: ↑/↓ select, Enter runs, Esc closes.
        if let Some(m) = &self.menu {
            match &event.logical_key {
                Key::Named(NamedKey::ArrowDown) => {
                    self.menu_hover = m.step(self.menu_hover, 1);
                    return self.request_redraw();
                }
                Key::Named(NamedKey::ArrowUp) => {
                    self.menu_hover = m.step(self.menu_hover, -1);
                    return self.request_redraw();
                }
                Key::Named(NamedKey::Enter) => {
                    let chosen = self.menu_hover.and_then(|i| m.commands.get(i).cloned());
                    self.menu = None;
                    if let Some(cmd) = chosen {
                        self.run_command(cmd);
                    }
                    return self.request_redraw();
                }
                Key::Named(NamedKey::Escape) => {
                    self.menu = None;
                    return self.request_redraw();
                }
                _ => {
                    self.menu = None;
                    self.request_redraw();
                }
            }
        }
        if self.site_popover && event.logical_key == Key::Named(NamedKey::Escape) {
            self.site_popover = false;
            return self.request_redraw();
        }
        match &event.logical_key {
            Key::Character(c) if ctrl && shift && c.eq_ignore_ascii_case("a") => return self.open_command_palette(""),
            Key::Character(c) if ctrl && !shift && c.eq_ignore_ascii_case("k") => return self.open_command_palette(""),
            Key::Character(c) if ctrl && shift && c.eq_ignore_ascii_case("c") => return self.copy_clean_current_url(),
            Key::Named(NamedKey::ArrowUp) if alt => return self.go_up_one_level(),
            Key::Character(c) if self.settings.password_manager && ctrl && shift && c.eq_ignore_ascii_case("l") => return self.autofill_login(true),
            Key::Character(c) if ctrl && !shift && c.eq_ignore_ascii_case("l") => return self.begin_editing(),
            Key::Character(c) if alt && c.eq_ignore_ascii_case("d") => return self.begin_editing(),
            Key::Character(c) if alt && !ctrl && c.eq_ignore_ascii_case("f") => return self.start_link_hints(),
            Key::Character(c) if alt && !ctrl && c.eq_ignore_ascii_case("p") => return self.toggle_pip(),
            Key::Character(c) if ctrl && alt && c.eq_ignore_ascii_case("s") => return self.toggle_split_view(None),
            Key::Character(c) if ctrl && shift && !alt && c.eq_ignore_ascii_case("s") => return self.toggle_vertical_tabs(),
            // F6 moves the keyboard between the address field and the page.
            Key::Named(NamedKey::F6) if self.editing => return self.stop_editing(),
            Key::Named(NamedKey::F6) => return self.begin_editing(),
            Key::Named(NamedKey::F5) => return self.reload_with(ctrl),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("r") => return self.reload_with(shift),
            Key::Character(c) if ctrl && shift && c.eq_ignore_ascii_case("t") => return self.reopen_closed_tab(),
            Key::Character(c) if ctrl && shift && c.eq_ignore_ascii_case("b") => return self.open_bug_dialog(),
            // F3 and Ctrl+G: the next find match (Shift: the previous one).
            Key::Named(NamedKey::F3) => return self.find_next(shift),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("g") => return self.find_next(shift),
            Key::Named(NamedKey::F12) => {
                self.toggle_devtools(None);
                return;
            }
            Key::Character(c) if ctrl && shift && c.eq_ignore_ascii_case("i") => {
                self.toggle_devtools(Some(devtools::DevToolsTab::Elements));
                return;
            }
            Key::Named(NamedKey::F11) => return self.set_fullscreen(!self.fullscreen, None),
            Key::Named(NamedKey::Escape) if self.fullscreen => return self.set_fullscreen(false, None),
            Key::Named(NamedKey::F8) => return self.toggle_reader_mode(),
            Key::Named(NamedKey::F9) => return self.toggle_timings(),
            Key::Named(NamedKey::ArrowLeft) if alt => return self.go_back(),
            Key::Named(NamedKey::BrowserBack) => return self.go_back(),
            Key::Named(NamedKey::ArrowRight) if alt => return self.go_forward(),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("t") => return self.open_tab(None, true),
            Key::Character(c) if ctrl && shift && c.eq_ignore_ascii_case("o") => return self.open_tab(Url::parse(BOOKMARKS).ok(), true),
            Key::Character(c) if ctrl && shift && !alt && c.eq_ignore_ascii_case("d") => {
                self.bookmark_all_tabs();
                return;
            }
            Key::Character(c) if ctrl && !shift && !alt && c.eq_ignore_ascii_case("d") => return self.toggle_bookmark(),
            Key::Character(c) if ctrl && !shift && !alt && c.eq_ignore_ascii_case("p") => return self.save_page_as_pdf(),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("h") => return self.open_tab(Url::parse("about:history").ok(), true),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("j") => return self.open_tab(Url::parse(DOWNLOADS).ok(), true),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("w") => return self.close_tab(self.active),
            Key::Named(NamedKey::Tab) if ctrl && !alt => {
                return self.switch_tab_for_key(tab_mru::TabSwitchKey::CtrlTab { shift });
            }
            Key::Named(NamedKey::PageDown) if ctrl && !alt => {
                return self.switch_tab_for_key(tab_mru::TabSwitchKey::CtrlPageDown);
            }
            Key::Named(NamedKey::PageUp) if ctrl && !alt => {
                return self.switch_tab_for_key(tab_mru::TabSwitchKey::CtrlPageUp);
            }
            Key::Character(c) if ctrl && c.len() == 1 && c.as_bytes()[0].is_ascii_digit() && c != "0" => {
                let d = (c.as_bytes()[0] - b'0') as usize;
                let i = if d == 9 { self.tabs.len() - 1 } else { d - 1 };
                return self.switch_to(i);
            }
            Key::Named(NamedKey::BrowserForward) => return self.go_forward(),
            Key::Character(c) if ctrl && (c == "+" || c == "=") => return self.set_zoom(self.zoom * 1.1),
            Key::Character(c) if ctrl && c == "-" => return self.set_zoom(self.zoom / 1.1),
            Key::Character(c) if ctrl && c == "0" => return self.set_zoom(1.0),
            // Ctrl+A on the page: all its text (the page's scripts select the body's contents themselves).
            Key::Character(c) if ctrl && !shift && c.eq_ignore_ascii_case("a") && !self.editing && self.focus.is_none() && self.find.is_none() && self.remote.is_none() && self.layout.is_some() => {
                self.selection = Some(((-1.0e6, -1.0e6), (1.0e6, 1.0e6)));
                return self.request_redraw();
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("c") && !self.editing && self.focus.is_none() && (self.selection.is_some() || self.page_selection.is_some()) => {
                let (_, text) = self.selected();
                if !text.is_empty() {
                    let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(text));
                    self.show_toast("Kopierat till urklipp");
                }
                return;
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("f") => {
                self.focus = None;
                self.editing = false;
                self.find = Some((String::new(), 0));
                return self.request_redraw();
            }
            _ if self.find.is_some() && !self.editing => {
                if self.on_find_key(event) {
                    return;
                }
            }
            _ if self.devtools.open && !self.editing && self.focus.is_none() => {
                if let Some(action) = self.devtools.on_key(event, ctrl) {
                    self.devtools_handle_action(action);
                    return;
                }
            }
            _ if self.show_console && !self.editing && self.focus.is_none() && !ctrl => {
                if self.on_console_key(event) {
                    return;
                }
            }
            _ => {}
        }

        if let (false, Some(node)) = (self.editing, self.focus) {
            if self.on_field_key(node, event) {
                return;
            }
        }

        // Typing while a live iframe has the keyboard goes to its frame.
        if let (false, Some(frame), Some(events)) = (self.editing, self.frame_focus, &self.page_events)
            && !ctrl
            && !alt
        {
            let key = match &event.logical_key {
                Key::Named(NamedKey::Backspace) => Some(frames::Key::Backspace),
                Key::Named(NamedKey::Enter) => Some(frames::Key::Enter),
                _ => event.text.as_ref().filter(|t| !t.is_empty() && t.chars().all(|c| !c.is_control())).map(|t| frames::Key::Text(t.to_string())),
            };
            if let Some(key) = key {
                let _ = events.send(PageEvent::Frame(frame, frames::ToFrame::Key(key)));
                return;
            }
        }

        if self.editing {
            return self.on_address_key(event);
        }

        match &event.logical_key {
            // Esc stops a load, else drops the text selection.
            Key::Named(NamedKey::Escape) if self.loading => self.stop(),
            Key::Named(NamedKey::Escape) if self.selection.is_some() => {
                self.selection = None;
                self.request_redraw();
            }
            // In multiprocess mode, default key scrolling runs inside the renderer
            // only if the page's `keydown` listener did NOT call `preventDefault()`
            // (so Space/Arrows control YouTube playback instead of jumping the page).
            _ if self.remote.is_some() => {}
            // Keys in an editing host are the page's (prelude.js edits).
            _ if self.page_editing && self.live && !matches!(event.logical_key, Key::Named(NamedKey::Tab | NamedKey::Escape)) => {}
            Key::Named(NamedKey::Tab) if !ctrl && !alt => self.move_focus_tab(shift),
            Key::Named(NamedKey::ArrowDown) => self.scroll_keys(40.0),
            Key::Named(NamedKey::ArrowRight) => self.scroll_keys_x(40.0),
            Key::Named(NamedKey::ArrowLeft) => self.scroll_keys_x(-40.0),
            Key::Named(NamedKey::ArrowUp) => self.scroll_keys(-40.0),
            Key::Named(NamedKey::PageDown) => self.scroll_keys(page_step),
            Key::Named(NamedKey::PageUp) => self.scroll_keys(-page_step),
            Key::Named(NamedKey::Space) if self.modifiers.shift_key() => self.scroll_keys(-page_step),
            Key::Named(NamedKey::Space) => self.scroll_keys(page_step),
            Key::Named(NamedKey::Home) => {
                self.smooth_scroll.cancel();
                self.scroll_by(f32::NEG_INFINITY);
            }
            Key::Named(NamedKey::End) => {
                self.smooth_scroll.cancel();
                self.scroll_by(f32::INFINITY);
            }
            Key::Character(c) if !ctrl && !alt && self.focus.is_none() && c == "j" => {
                let step = self.settings.scroll_step as f32;
                let kick = self.smooth_scroll.push_delta(step, Instant::now());
                if kick.abs() >= 0.01 {
                    self.scroll_by(kick);
                }
                self.request_redraw();
            }
            Key::Character(c) if !ctrl && !alt && self.focus.is_none() && c == "k" => {
                let step = self.settings.scroll_step as f32;
                let kick = self.smooth_scroll.push_delta(-step, Instant::now());
                if kick.abs() >= 0.01 {
                    self.scroll_by(kick);
                }
                self.request_redraw();
            }
            Key::Character(c) if !ctrl && !alt && self.focus.is_none() && c == "G" => {
                let max = self.max_scroll();
                let kick = self.smooth_scroll.scroll_to(self.scroll_y, max, max, Instant::now());
                if kick.abs() >= 0.01 {
                    self.scroll_by(kick);
                }
                self.request_redraw();
            }
            _ => {}
        }
    }

    fn redraw(&mut self) {
        let Some(surface) = &self.surface else { return };
        let started = Instant::now();
        let size = surface.window.inner_size();
        let (width, height) = (size.width.max(1), size.height.max(1));
        let scale = surface.window.scale_factor() as f32;
        let visual_zoom = self.visual_zoom();
        let text_zoom = self.text_zoom();
        let page_scale = scale * visual_zoom;
        self.canvas.resize(width as usize, height as usize);

        let (vw, vh) = self.viewport_css();
        let key = (vw.round() as u32, vh.round() as u32);
        let mut full = self.full_redraw.replace(false);
        let damage = std::mem::take(&mut self.video_damage);
        let mut laid_out = false;
        let needs_layout = self.layout_dirty != LayoutDirty::Clean || self.layout.as_ref().is_none_or(|(k, _)| *k != key);
        if needs_layout {
            full = true;
            let dirty = std::mem::replace(&mut self.layout_dirty, LayoutDirty::Clean);
            let subtree_roots = match dirty {
                LayoutDirty::KeepStyles => {
                    if let Some((k, l)) = &mut self.layout
                        && *k == key
                        && let Some(styles) = l.styles.take()
                    {
                        self.kept_styles = Some((key, styles));
                    }
                    None
                }
                LayoutDirty::Subtrees(roots) => {
                    if self.kept_styles.as_ref().is_none_or(|(k, _)| *k != key)
                        && let Some((k, l)) = &mut self.layout
                        && *k == key
                        && let Some(styles) = l.styles.take()
                    {
                        self.kept_styles = Some((key, styles));
                    }
                    Some(roots)
                }
                LayoutDirty::Full => {
                    self.kept_styles = None;
                    None
                }
                LayoutDirty::Clean => None,
            };
            if let Some(page) = &self.page {
                let started = Instant::now();
                let mut kept = self.kept_styles.take().filter(|(k, _)| *k == key).map(|(_, styles)| styles);
                let need_prepared = kept.is_none() || subtree_roots.is_some();
                let prepared = if need_prepared {
                    let env = MediaEnv { width: vw, height: vh, device_pixel_ratio: page_scale };
                    let fits = self.prepared_sheets.as_ref().is_some_and(|(nav, ver, p)| *nav == self.navigation && *ver == self.sheets_version && p.fits_env(&page.dom, &env));
                    if !fits {
                        let p = slop_style::PreparedSheets::new(Rc::new(page.sheets.clone()), &env, page.dom.quirks_mode, page.dom.scripting);
                        self.prepared_sheets = Some((self.navigation, self.sheets_version, p));
                    }
                    self.prepared_sheets.as_ref().map(|(_, _, p)| p)
                } else {
                    None
                };
                if let (Some(roots), Some(p), Some(styles)) = (&subtree_roots, prepared, &mut kept) {
                    // Only incrementally restyle when none of the mutated roots
                    // are actively driven by the CSS animation timeline.
                    let touches_anim = page.timeline.borrow().as_ref().is_some_and(|(_, a)| {
                        a.is_active()
                            && a.moving_nodes().any(|mn| {
                                roots.iter().any(|&raw_r| {
                                    let r = raw_r & !slop_style::SHALLOW_ROOT;
                                    r == mn || std::iter::successors(Some(mn), |&n| page.dom.parent(n)).any(|anc| anc == r)
                                })
                            })
                    });
                    if touches_anim || slop_style::with_text_zoom(text_zoom, || slop_layout::with_font_units(&mut self.fonts, || p.restyle_subtrees_checked(&page.dom, styles, roots))).is_none() {
                        kept = None;
                    }
                }
                let scroll_anchor = self
                    .layout
                    .as_ref()
                    .filter(|(old_key, _)| old_key.0 == key.0 && old_key.1 == key.1)
                    .and_then(|(_, old_layout)| old_layout.pick_scroll_anchor(self.scroll_y, vh));
                let layout = slop_style::with_text_zoom(text_zoom, || {
                    page.render_with(&mut self.fonts, vw, vh, page_scale, self.focus, &self.element_scroll, kept, prepared)
                });
                if let Some(delta) = scroll_anchor.and_then(|a| layout.scroll_anchor_delta(a)) {
                    let max_s = (layout.height - vh).max(0.0);
                    self.scroll_y = (self.scroll_y + delta).clamp(0.0, max_s);
                    if let (true, Some(events)) = (self.live, &self.page_events) {
                        let _ = events.send(PageEvent::Scrolled(self.scroll_y));
                    }
                }
                if self.load_info.shown_after.is_some() && self.load_info.layout.is_none() {
                    self.load_info.layout = Some(started.elapsed());
                }
                // Scripts can ask where things are: tell them about the new layout.
                if let (true, Some(events)) = (self.live, &self.page_events) {
                    let _ = events.send(PageEvent::Geometry(
                        page.dom_version,
                        page.dom.nodes.len(),
                        script::element_boxes(&layout, self.scroll_y),
                        layout.hit_layout(),
                        layout.styles.as_ref().map(|s| s.container_sizes().clone()).unwrap_or_default(),
                    ));
                    let _ = events.send(PageEvent::Scrollers(layout.scrollers.clone(), overflow_extents(&layout), ScrollOffset::new(layout.width, layout.height)));
                    // And about the animations and transitions that began or ended.
                    let ended = page.timeline.borrow_mut().as_mut().map(|(_, a)| a.take_events()).unwrap_or_default();
                    if !ended.is_empty() {
                        let _ = events.send(PageEvent::Animations(ended));
                    }
                }
                self.layout = Some((key, layout));
                self.element_scroll_hit_dirty = false;
                if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                    gpu.invalidate_scene();
                }
                laid_out = true;
            }
        }
        if laid_out {
            self.recheck_pointer_over();
        }
        if let Some(fragment) = self.pending_fragment.take() {
            if self.page.as_ref().is_some_and(|p| !self.loading && p.url.without_fragment() == self.current.as_ref().map(Url::without_fragment).unwrap_or_else(|| p.url.clone())) {
                self.scroll_to_fragment(&fragment);
            } else {
                self.pending_fragment = Some(fragment);
            }
        }
        let clamped = self.scroll_y.clamp(0.0, self.max_scroll());
        if (clamped - self.scroll_y).abs() >= 0.01 {
            self.scroll_y = clamped;
            if let (true, Some(events)) = (self.live, &self.page_events) {
                let _ = events.send(PageEvent::Scrolled(self.scroll_y));
            }
        }
        let matches = self.find_matches();
        let (selection, _) = self.selected();

        // Only videos moved on since the canvas was painted whole: repaint
        // their rectangles (everything there, in order, so what is drawn
        // over a video stays over it), not the page.
        let left_px = self.sidebar_docked_width_px().round() as i32;
        let paint_key = PaintKey { size: (width, height), scale: scale.to_bits(), zoom: self.zoom.to_bits(), text_only_zoom: self.settings.zoom_text_only, left_px, scroll_y: self.scroll_y.to_bits(), navigation: self.navigation, tab: self.active };
        let edit_overlay = self.edit_overlay();
        self.fullscreen_fit = None;
        // GPU presentation path: render the page directly on the GPU, caching
        // the top chrome texture across scroll/video frames.
        if matches!(&self.surface, Some(Surface { presenter: Presenter::Gpu(_), .. })) {
            let theme = self.theme();
            let metrics = self.metrics();
            let top_css = metrics.total_height;
            let top_px = (top_css * scale).round() as i32;
            let top_h = top_px.max(0) as u32;
            let sidebar_revealed = self.sidebar_is_revealed();
            let titles: Vec<String> = (0..self.tabs.len()).map(|i| self.tab_title(i)).collect();
            let dup_analysis = self.duplicate_analysis();
            let tab_views: Vec<chrome::TabView> = (0..self.tabs.len())
                .map(|i| {
                    let (pinned, loading, audible, muted, favicon) = if i == self.active {
                        (self.pinned, self.loading, self.audible, self.muted, self.favicon.as_ref())
                    } else {
                        (self.tabs[i].pinned, self.tabs[i].loading, self.tabs[i].audible, self.tabs[i].muted, self.tabs[i].favicon.as_ref())
                    };
                    chrome::TabView { title: &titles[i], pinned, loading, audible, muted, duplicate: dup_analysis.kind(i), favicon }
                })
                .collect();
            let preview_close_duplicates = self.previewing_close_duplicates();
            let spinner_frame = ((self.spinner_origin.elapsed().as_millis() / 85) % 12) as u8;
            let (progress, info, info_alert) = self.toolbar_info();
            let load_stats = if self.load_info.started.is_some() { self.client.stats() - self.load_info.stats_start } else { slop_net::Stats::default() };
            let error_count = load_stats.failed + script_errors(&self.console);
            let current_host = self.current.as_ref().and_then(|u| u.host()).unwrap_or("");
            let is_web_page = self.current.as_ref().is_some_and(|u| matches!(u.scheme(), "http" | "https"));
            let adblock_paused = !current_host.is_empty() && self.settings.is_adblock_paused(current_host);
            let chrome_state = chrome::ChromeState {
                tabs: &tab_views,
                active: self.active,
                dragging_tab: self.tab_click.is_dragging().then_some(self.active),
                spinner_frame,
                can_back: !self.history.is_empty(),
                can_forward: !self.forward.is_empty(),
                address: &self.address,
                edit: self.editing.then_some(&self.edit),
                bookmarked: self.bookmarkable().map(|u| self.bookmarks.contains(&u)),
                loading: self.loading,
                zoom: self.zoom,
                zoom_text_only: self.settings.zoom_text_only,
                progress,
                info: &info,
                info_alert,
                error_count,
                show_load_stats: self.settings.show_load_stats,
                adblock_enabled: self.settings.adblock,
                adblock_paused,
                adblock_blocked: load_stats.blocked,
                is_web_page,
                menu_open: self.menu.as_ref().is_some_and(|m| m.app),
                preview_close_duplicates,
                update_available: self.available_update.is_some(),
                site_popover_open: self.site_popover,
                hover: self.chrome_hover,
                pressed: self.chrome_pressed,
                theme,
                metrics,
                gpu_loading_overlay: true,
                vertical_tabs: !self.fullscreen && self.settings.vertical_tabs,
                vertical_tabs_mode: self.settings.vertical_tabs_mode,
                sidebar_revealed,
                vertical_tab_scroll: self.vertical_tab_scroll,
            };
            let tb_hash = chrome::chrome_hash(&chrome_state, width, scale);
            let cached_tb = if top_h == 0 {
                self.chrome_geo = chrome::ChromeGeometry::default();
                None
            } else {
                let c = match &self.surface {
                    Some(Surface { presenter: Presenter::Gpu(gpu), .. }) => gpu.cached_toolbar(tb_hash, width, top_h),
                    _ => None,
                };
                if c.is_none() {
                    chrome::paint_toolbar(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &chrome_state, scale, &mut self.chrome_geo);
                    self.address_geometry = self.chrome_geo.address;
                }
                c
            };
            let sb_surf_w = chrome::vertical_sidebar_surface_width_px(
                chrome_state.vertical_tabs,
                chrome_state.vertical_tabs_mode,
                chrome_state.sidebar_revealed,
                metrics,
                width,
                scale,
            );
            let sb_surf_h = height.saturating_sub(top_h);
            let sb_hash = if sb_surf_w > 0 && sb_surf_h > 0 {
                chrome::sidebar_hash(&chrome_state, sb_surf_w, sb_surf_h, scale)
            } else {
                0
            };
            let (cached_sb, sb_rgba) = if sb_surf_w == 0 || sb_surf_h == 0 {
                if chrome_state.vertical_tabs {
                    self.chrome_geo.sidebar_rect = None;
                    self.chrome_geo.sidebar_collapse = None;
                    self.chrome_geo.sidebar_autohide = None;
                }
                (None, None)
            } else {
                let c = match &self.surface {
                    Some(Surface { presenter: Presenter::Gpu(gpu), .. }) => gpu.cached_sidebar(sb_hash, sb_surf_w, sb_surf_h),
                    _ => None,
                };
                if c.is_some() {
                    (c, None)
                } else {
                    let fonts = &mut self.fonts;
                    let cache = &mut self.chrome_cache;
                    let geo = &mut self.chrome_geo;
                    let rgba = gpu_view::rasterize_chrome_overlay(sb_surf_w as usize, sb_surf_h as usize, |c| {
                        chrome::paint_vertical_tabs_at(c, fonts, cache, &chrome_state, scale, 0.0, top_px as f32, sb_surf_h as f32, width as f32, geo);
                    });
                    (None, Some(rgba))
                }
            };

            let hovered_url = self.status_text();
            let has_download = self.download_bar.and_then(|id| self.downloads.get(id)).is_some();
            let tooltip_text = if self.menu.is_none() && !self.site_popover && self.palette.is_none() && !self.zapper_mode && self.bug.is_none() && !self.tab_click.is_dragging() {
                self.hover_since
                    .filter(|s| s.elapsed() >= Duration::from_millis(450))
                    .and_then(|_| chrome::tooltip_for(self.chrome_hover, &chrome_state))
            } else {
                None
            };
            let toast_text = self.toast.as_ref().filter(|(_, until)| Instant::now() < *until).map(|(m, _)| m.clone());
            self.chrome_geo.console = None;
            self.chrome_geo.find = None;
            self.chrome_geo.download_bar.top = None;
            self.chrome_geo.site_popover = None;
            self.chrome_geo.palette = None;

            let fs_video = self.fullscreen_video_image();
            let zapper_target = self.zapper_target().map(|(_, rect, label)| (rect, label));
            let hints_active = self.hints.is_some();
            let (hint_items, hint_typed) = self.hint_overlay_items();
            let peek_state = self.peek.clone();
            let split_snap = self.split_pane_snapshot();
            let split_ratio = self.split.map(|s| s.ratio).unwrap_or(0.5);
            let pip_snap = self.pip_snapshot();
            let peek_geo_out = &mut self.peek_geo;
            let split_geo_out = &mut self.split_geo;
            let pip_geo_out = &mut self.pip_geo;
            let has_overlay = fs_video.is_some()
                || peek_state.is_some()
                || split_snap.is_some()
                || pip_snap.is_some()
                || self.devtools.open
                || self.devtools.picker_hit.is_some()
                || self.show_console
                || self.show_timings
                || hovered_url.is_some()
                || self.find.is_some()
                || has_download
                || self.site_popover
                || self.menu.is_some()
                || self.editing
                || tooltip_text.is_some()
                || toast_text.is_some()
                || self.zapper_mode
                || self.palette.is_some()
                || self.bug.is_some()
                || self.js_dialog.is_some()
                || self.security_dialog.is_some();
            let overlay_rgba = if has_overlay {
                let timing = (self.show_timings || (self.devtools.open && self.devtools.tab == devtools::DevToolsTab::Performance))
                    .then(|| timing_rows(&self.load_info));
                let dl_info = self.download_bar.and_then(|id| self.downloads.get(id)).map(|d| (d.name.clone(), download_bar_contents(d)));
                let find_info = self.find.as_ref().map(|(q, i)| {
                    if self.remote.is_some() {
                        let (cur, total) = self.remote_find;
                        (q.clone(), if total == 0 { 0 } else { cur % total + 1 }, total)
                    } else {
                        (q.clone(), if matches.is_empty() { 0 } else { i % matches.len() + 1 }, matches.len())
                    }
                });
                let sug_rows: Vec<(String, String, Option<String>, profile::SuggestionKind)> = if self.editing {
                    self.suggestions.iter().map(|s| (s.title.clone(), s.url.clone(), s.badge.clone(), s.kind)).collect()
                } else {
                    Vec::new()
                };
                let site_info = if self.site_popover {
                    self.chrome_geo.adblock.zip(self.current.as_ref()).map(|(anchor, url)| {
                        let url_str = url.to_string();
                        let host = url.host().map(str::to_string).unwrap_or(url_str);
                        let js_off = self.settings.is_js_disabled(&host);
                        let img_off = self.settings.is_images_disabled(&host);
                        (anchor, host, url.scheme() == "https", js_off, img_off)
                    })
                } else {
                    None
                };
                if self.site_popover && site_info.is_none() {
                    self.site_popover = false;
                }
                let fonts = &mut self.fonts;
                let cache = &mut self.chrome_cache;
                let geo = &mut self.chrome_geo;
                let console = &self.console;
                let console_input = &self.console_input;
                let console_height = self.console_height;
                let console_scroll = self.console_scroll;
                let devtools = &mut self.devtools;
                let page_scale_val = visual_zoom * scale;
                let show_timings_card = self.show_timings;
                let show_console = self.show_console;
                let menu = &self.menu;
                let menu_hover = self.menu_hover;
                let suggestion = self.suggestion;
                let suggestion_hover = self.suggestion_hover;
                let addr_field = geo.address.field;
                let editing = self.editing;
                let hover = self.chrome_hover;
                let cursor = self.cursor;
                let adblock_enabled = self.settings.adblock;
                let zapper_mode = self.zapper_mode;
                let palette = &self.palette;
                let bug = &mut self.bug;
                let js_dialog = &mut self.js_dialog;
                let security_dialog = &mut self.security_dialog;
                let rgba = gpu_view::rasterize_chrome_overlay(width as usize, height as usize, |c| {
                    if let Some(img) = &fs_video {
                        paint_fullscreen_video(c, img);
                    }
                    if devtools.open && devtools.show_layout_overlay
                        && let Some(lo) = devtools.selected_detail.as_ref().and_then(|d| d.layout_overlay.as_ref())
                    {
                        devtools::paint_layout_overlay(c, fonts, lo, top_css * scale, page_scale_val, scale, &theme);
                    }
                    if let Some(hit) = &devtools.picker_hit {
                        devtools::paint_element_overlay(c, fonts, hit, top_css * scale, page_scale_val, scale, &theme);
                    }
                    if devtools.open {
                        devtools::paint_devtools(c, fonts, cache, devtools, console, timing.as_ref(), top_css, cursor, &theme, scale);
                    } else if show_console {
                        geo.console = Some(chrome::paint_console(c, fonts, cache, console, console_input, console_height * scale, console_scroll, top_css, hover, &theme, scale));
                    }
                    if show_timings_card && let Some((title, rows)) = &timing {
                        chrome::paint_timings(c, fonts, cache, title, rows, top_css, &theme, scale);
                    }
                    if let Some(url) = &hovered_url {
                        chrome::paint_status(c, fonts, cache, url, cursor, &theme, scale);
                    }
                    if let Some((q, cur, cnt)) = &find_info {
                        geo.find = Some(chrome::paint_find_bar(c, fonts, cache, q, *cur, *cnt, top_css, hover, &theme, scale));
                    }
                    if let Some((name, (detail, failed, actions))) = &dl_info {
                        chrome::paint_download_bar(c, fonts, cache, name, detail, *failed, actions, hover, &theme, scale, &mut geo.download_bar);
                    }
                    if let Some((anchor, host, is_https, js_off, img_off)) = &site_info {
                        geo.site_popover = Some(chrome::paint_site_popover(c, fonts, cache, host, *is_https, adblock_enabled, adblock_paused, *js_off, *img_off, load_stats.blocked, error_count, *anchor, hover, &theme, scale));
                    }
                    if let Some(m) = menu {
                        chrome::paint_menu(c, fonts, cache, m, menu_hover, cursor, &theme, scale);
                    }
                    if editing {
                        let rows: Vec<chrome::SuggestionView> = sug_rows.iter().map(|(t, u, b, k)| chrome::SuggestionView { title: t, url: u, badge: b.as_deref(), kind: *k }).collect();
                        chrome::paint_suggestions(c, fonts, cache, &rows, suggestion, suggestion_hover, addr_field, top_css, &theme, scale);
                    }
                    if zapper_mode {
                        let target_ref = zapper_target.as_ref().map(|(r, l)| (*r, l.as_str()));
                        chrome::paint_zapper_overlay(c, fonts, cache, target_ref, top_css * scale, &theme, scale);
                    }
                    if hints_active {
                        chrome::paint_link_hints(c, fonts, cache, &hint_items, &hint_typed, top_css * scale, &theme, scale);
                    }
                    if let Some((ref st, ref su, sy, ref paras)) = split_snap {
                        let geo = split::SplitGeometry::compute(c.width as f32, c.height as f32, top_css * scale, split_ratio, scale);
                        let data = split::SecondaryPaneData { title: st, url: su, scroll_y: sy, paragraphs: paras.clone() };
                        split::paint_split_pane(c, fonts, &data, geo, &theme, scale);
                        *split_geo_out = Some(geo);
                    } else {
                        *split_geo_out = None;
                    }
                    if let Some((ref frame, ref title, muted)) = pip_snap {
                        let geo = pip::PipGeometry::compute(c.width as f32, c.height as f32, scale);
                        pip::paint_pip(c, fonts, frame.as_ref(), title, muted, geo, &theme, scale);
                        *pip_geo_out = Some(geo);
                    } else {
                        *pip_geo_out = None;
                    }
                    if let Some(pk) = &peek_state {
                        *peek_geo_out = Some(peek::paint_peek(c, fonts, cache, pk, top_css * scale, &theme, scale));
                    }
                    if let Some(pal) = palette {
                        geo.palette = Some(chrome::paint_command_palette(c, fonts, cache, pal, &theme, scale));
                    }
                    if let Some(tip) = &tooltip_text {
                        chrome::paint_tooltip(c, fonts, cache, tip, cursor, &theme, scale);
                    }
                    if let Some(msg) = &toast_text {
                        chrome::paint_toast(c, fonts, cache, msg, &theme, scale);
                    }
                    if let Some(dialog) = bug.as_mut() {
                        dialog.paint_themed(c, fonts, cache, &theme, cursor, scale);
                    }
                    if let Some(dlg) = js_dialog.as_mut() {
                        dlg.paint_themed(c, fonts, cache, &theme, cursor, scale);
                    }
                    if let Some((dlg, _, _)) = security_dialog.as_mut() {
                        dlg.paint_themed(c, fonts, cache, &theme, cursor, scale);
                    }
                });
                Some(rgba)
            } else {
                None
            };

            let current = self.find.as_ref().map_or(usize::MAX, |f| f.1 % matches.len().max(1));
            let (dt_inset_r, dt_inset_b) = self.devtools_insets_px();
            let active_bar = self.scrollbar_grab.is_some() || view::Scrollbar::hit_x(self.cursor.0, (self.canvas.width as f32 - dt_inset_r).max(1.0), scale) && self.cursor.1 > top_css * scale && self.cursor.1 < self.canvas.height as f32 - dt_inset_b;
            let scrollbar = if self.remote.is_some() {
                (self.remote_doc_height > 0.0).then_some((self.remote_doc_height * visual_zoom, self.scroll_y * visual_zoom, active_bar))
            } else {
                self.layout.as_ref().map(|(_, l)| (l.height * visual_zoom, self.scroll_y * visual_zoom, active_bar))
            };
            let pictures = match (&self.layout, &self.page) {
                (Some((_, layout)), Some(page)) => Some(view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() }),
                _ => None,
            };
            let layout_ref = self.layout.as_ref().map(|(_, l)| l);
            let paint_started = Instant::now();

            if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                let toolbar_tex = if top_h == 0 {
                    None
                } else {
                    cached_tb.or_else(|| gpu.upload_toolbar(&self.canvas, top_h, tb_hash).ok().flatten())
                };
                let sidebar_tex = if sb_surf_w == 0 || sb_surf_h == 0 {
                    None
                } else {
                    cached_sb.or_else(|| {
                        sb_rgba
                            .as_deref()
                            .and_then(|rgba| gpu.upload_sidebar_rgba(sb_surf_w, sb_surf_h, rgba, sb_hash).ok().flatten())
                    })
                };
                let overlay_tex = overlay_rgba.as_deref().and_then(|rgba| gpu.upload_overlay(width, height, rgba).ok().flatten());
                let spinners: Vec<[f32; 4]> = self.chrome_geo.loading_spinners.iter().map(|r| [r.x, r.y, r.w, r.h]).collect();
                let angle_rad = (self.spinner_origin.elapsed().as_secs_f32() * std::f32::consts::TAU * 1.1) % std::f32::consts::TAU;
                gpu.set_loading_chrome(gpu_view::LoadingChrome {
                    spinners,
                    angle_rad,
                    progress,
                    accent_rgb: theme.accent,
                });
                gpu.edit_overlay = edit_overlay.clone();
                gpu.viewport_left_px = left_px;
                gpu.active_sidebar = sidebar_tex;
                gpu.viewport_insets = (dt_inset_r, dt_inset_b);
                let res = if let Some(remote) = &self.remote {
                    let pid = remote.pid();
                    let (remote_tex, videos, visible_video) = remote
                        .surface
                        .lock()
                        .ok()
                        .map(|s| {
                            let (surf_gen, rw, rh) = (s.generation, s.width, s.height);
                            let mut layers = s.videos();
                            let target = self.remote_player.and_then(|(owner, nav, node)| {
                                ((owner, nav) == (pid, self.navigation)).then_some(node)
                            });
                            let mut visible = None;
                            if let [v] = layers.as_mut_slice()
                                && Some(v.node) == target && s.oopif_layers.is_empty()
                            {
                                let clipped = PlayerFrame::clipped(v.rect, v.uv, rw, rh);
                                if !self.fullscreen && clipped
                                    && self.fullscreen_change.is_some_and(|t| t.elapsed() < Duration::from_secs(5))
                                    && let Some(old) = self.last_player_frame
                                    && let Some(tex) = gpu.cached_remote_page(pid, old.generation, old.width, old.height)
                                {
                                    v.rect = old.rect;
                                    v.uv = old.uv;
                                    return (Some(tex), gpu.sync_remote_videos(&layers), Some(old.rect));
                                }
                                if self.fullscreen && !clipped {
                                    self.last_player_frame = Some(PlayerFrame {
                                        generation: surf_gen, width: rw, height: rh, rect: v.rect, uv: v.uv,
                                    });
                                }
                                visible = Some(v.rect);
                            }
                            let tex = gpu.upload_remote_page_from(pid, surf_gen, rw, rh, |buf| s.write_rgba_into(buf)).ok().flatten();
                            (tex, gpu.sync_remote_videos(&layers), visible)
                        })
                        .unwrap_or((None, Vec::new(), None));
                    let oopifs = gpu.sync_remote_oopifs(&remote.oopif_composites());
                    if let (Some(since), Some((_, rw, rh))) = (self.fullscreen_change, remote_tex) {
                        let vh = height.saturating_sub(top_h);
                        let old_size = (rw, rh) != (width, vh);
                        // A player can receive the resize before its script
                        // has adjusted the movie. Only fit a visible region
                        // of the current composited frame, never raw planes.
                        let pending = self.fullscreen && visible_video.is_some_and(|[_, _, w, h]| {
                            w + 2.0 < width as f32 && h + 2.0 < vh as f32
                        });
                        if (self.fullscreen_sync.is_none() && !old_size && !pending) || since.elapsed() >= Duration::from_secs(5) {
                            self.fullscreen_change = None;
                        } else if oopifs.is_empty() && (old_size || pending) {
                            let src = visible_video.unwrap_or([0.0, 0.0, rw as f32, rh as f32]);
                            self.fullscreen_fit = gpu_view::ViewportFit::new(src, width, vh);
                        }
                    }
                    gpu.render_remote_browser_frame(
                        width,
                        height,
                        remote_tex,
                        self.fullscreen_fit,
                        self.remote_bg,
                        self.scroll_y,
                        scale,
                        page_scale,
                        top_px,
                        scrollbar,
                        toolbar_tex,
                        overlay_tex,
                        &videos,
                        &oopifs,
                        true,
                    )
                } else {
                    gpu.render_browser_frame(
                        width,
                        height,
                        &mut self.fonts,
                        layout_ref,
                        pictures.as_ref(),
                        self.scroll_y,
                        scale,
                        page_scale,
                        top_px,
                        (!matches.is_empty()).then_some((matches.as_slice(), current)),
                        &selection,
                        scrollbar,
                        toolbar_tex,
                        overlay_tex,
                        true,
                    )
                };
                if let Err(e) = res {
                    eprintln!("slopbrowse: GPU frame error: {e}");
                }
            }
            if self.load_info.shown_after.is_some() && self.load_info.paint.is_none() {
                self.load_info.paint = Some(paint_started.elapsed());
            }
            self.painted = Some(paint_key);
            if full {
                self.frame_cost = started.elapsed();
                self.sync_a11y();
            }
            if media::video_log() && !damage.is_empty() {
                eprintln!("video: {:9.3} s  GPU painted {} frame(s) in {:.1} ms", media::video_log_time(), damage.len(), started.elapsed().as_secs_f64() * 1000.0);
            }
            return;
        }

        // Software (CPU Canvas + softbuffer) presentation path.
        let region = if full || damage.is_empty() || self.painted.as_ref() != Some(&paint_key) {
            None
        } else {
            let rects: Vec<_> = damage.iter().filter_map(|&n| self.scaled.placed(n)).collect();
            let Some(&first) = rects.first() else {
                // None of them shows (scrolled away): nothing to paint.
                return;
            };
            Some(rects.iter().fold(first, |(x, y, w, h), &(x1, y1, w1, h1)| {
                let (x0, y0) = (x.min(x1), y.min(y1));
                (x0, y0, (x + w).max(x1 + w1) - x0, (y + h).max(y1 + h1) - y0)
            }))
        };
        let theme = self.theme();
        let metrics = self.metrics();
        let top_css = metrics.total_height;
        match region {
            Some((x, y, w, h)) => {
                self.canvas.set_limit(Some((x, y, w, h)));
                self.canvas.fill_rect(x, y, w, h, theme.page_bg);
            }
            None => self.canvas.clear(theme.page_bg),
        }
        if let Some(remote) = &self.remote {
            let top_px = ((top_css * scale) as i32).max(0) as usize;
            let left_u = left_px.max(0) as usize;
            if let Ok(surf) = remote.surface.lock() {
                surf.blit_to_canvas_at(&mut self.canvas, left_u, top_px);
            }
            for comp in remote.oopif_composites() {
                if let Ok(child_surf) = comp.surface.lock() {
                    child_surf.blit_oopif_to_canvas_at(&mut self.canvas, left_u, top_px, comp.rect, comp.clip);
                }
            }
            view::paint_selection_at_origin(&mut self.canvas, &edit_overlay.selection, self.scroll_y, scale, page_scale, left_px as f32, top_css);
            if let Some((rect, color)) = edit_overlay.caret {
                view::paint_caret_at_origin(&mut self.canvas, rect, color, self.scroll_y, scale, page_scale, left_px as f32, top_css);
            }
            if self.remote_doc_height > 0.0 {
                let active = self.scrollbar_grab.is_some() || view::Scrollbar::hit_x(self.cursor.0, self.canvas.width as f32, scale) && self.cursor.1 > top_css * scale;
                chrome::paint_scrollbar(&mut self.canvas, &mut self.chrome_cache, self.remote_doc_height * visual_zoom, self.scroll_y * visual_zoom, scale, top_css, active, &theme);
            }
        } else if let (Some((_, layout)), Some(page)) = (&self.layout, &self.page) {
            let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
            let started = Instant::now();
            view::paint_viewport_at(&mut self.canvas, &mut self.fonts, layout, &pictures, &mut self.scaled, self.scroll_y, page_scale, left_px, (top_css * scale) as i32);
            if self.load_info.shown_after.is_some() && self.load_info.paint.is_none() && region.is_none() {
                self.load_info.paint = Some(started.elapsed());
            }
            let current = self.find.as_ref().map_or(usize::MAX, |f| f.1 % matches.len().max(1));
            view::paint_highlights_at_origin(&mut self.canvas, &matches, current, self.scroll_y, scale, page_scale, left_px as f32, top_css);
            view::paint_selection_at_origin(&mut self.canvas, &selection, self.scroll_y, scale, page_scale, left_px as f32, top_css);
            if let Some((rect, color)) = edit_overlay.caret {
                view::paint_caret_at_origin(&mut self.canvas, rect, color, self.scroll_y, scale, page_scale, left_px as f32, top_css);
            }
            let active = self.scrollbar_grab.is_some() || view::Scrollbar::hit_x(self.cursor.0, self.canvas.width as f32, scale) && self.cursor.1 > top_css * scale;
            chrome::paint_scrollbar(&mut self.canvas, &mut self.chrome_cache, layout.height * visual_zoom, self.scroll_y * visual_zoom, scale, top_css, active, &theme);
            if !matches.is_empty() {
                let match_ys: Vec<f32> = matches.iter().map(|&(_, y, _, _)| y * visual_zoom).collect();
                chrome::paint_scrollbar_ticks(&mut self.canvas, layout.height * visual_zoom, self.scroll_y * visual_zoom, scale, top_css, &match_ys, current, &theme);
            }
        }
        self.chrome_geo.console = None;
        if self.devtools.open && self.devtools.show_layout_overlay
            && let Some(lo) = self.devtools.selected_detail.as_ref().and_then(|d| d.layout_overlay.as_ref()).cloned()
        {
            devtools::paint_layout_overlay(&mut self.canvas, &mut self.fonts, &lo, top_css * scale, page_scale, scale, &theme);
        }
        if let Some(hit) = self.devtools.picker_hit.clone() {
            devtools::paint_element_overlay(&mut self.canvas, &mut self.fonts, &hit, top_css * scale, page_scale, scale, &theme);
        }
        if self.devtools.open {
            let dt_timing = (self.devtools.tab == devtools::DevToolsTab::Performance).then(|| timing_rows(&self.load_info));
            devtools::paint_devtools(
                &mut self.canvas,
                &mut self.fonts,
                &mut self.chrome_cache,
                &mut self.devtools,
                &self.console,
                dt_timing.as_ref(),
                top_css,
                self.cursor,
                &theme,
                scale,
            );
        } else if self.show_console {
            self.chrome_geo.console = Some(chrome::paint_console(
                &mut self.canvas,
                &mut self.fonts,
                &mut self.chrome_cache,
                &self.console,
                &self.console_input,
                self.console_height * scale,
                self.console_scroll,
                top_css,
                self.chrome_hover,
                &theme,
                scale,
            ));
        }
        if self.show_timings {
            let (title, rows) = timing_rows(&self.load_info);
            chrome::paint_timings(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &title, &rows, top_css, &theme, scale);
        }
        if let Some(status) = self.status_text() {
            chrome::paint_status(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &status, self.cursor, &theme, scale);
        }
        let titles: Vec<String> = (0..self.tabs.len()).map(|i| self.tab_title(i)).collect();
        let dup_analysis = self.duplicate_analysis();
        let tab_views: Vec<chrome::TabView> = (0..self.tabs.len())
            .map(|i| {
                let (pinned, loading, audible, muted, favicon) = if i == self.active {
                    (self.pinned, self.loading, self.audible, self.muted, self.favicon.as_ref())
                } else {
                    (self.tabs[i].pinned, self.tabs[i].loading, self.tabs[i].audible, self.tabs[i].muted, self.tabs[i].favicon.as_ref())
                };
                chrome::TabView { title: &titles[i], pinned, loading, audible, muted, duplicate: dup_analysis.kind(i), favicon }
            })
            .collect();
        let preview_close_duplicates = self.previewing_close_duplicates();
        let spinner_frame = ((self.spinner_origin.elapsed().as_millis() / 85) % 12) as u8;
        let (progress, info, info_alert) = self.toolbar_info();
        let load_stats = if self.load_info.started.is_some() { self.client.stats() - self.load_info.stats_start } else { slop_net::Stats::default() };
        let error_count = load_stats.failed + script_errors(&self.console);
        let current_host = self.current.as_ref().and_then(|u| u.host()).unwrap_or("");
        let is_web_page = self.current.as_ref().is_some_and(|u| matches!(u.scheme(), "http" | "https"));
        let adblock_paused = !current_host.is_empty() && self.settings.is_adblock_paused(current_host);
        let chrome_state = chrome::ChromeState {
            tabs: &tab_views,
            active: self.active,
            dragging_tab: self.tab_click.is_dragging().then_some(self.active),
            spinner_frame,
            can_back: !self.history.is_empty(),
            can_forward: !self.forward.is_empty(),
            address: &self.address,
            edit: self.editing.then_some(&self.edit),
            bookmarked: self.bookmarkable().map(|u| self.bookmarks.contains(&u)),
            loading: self.loading,
            zoom: self.zoom,
            zoom_text_only: self.settings.zoom_text_only,
            progress,
            info: &info,
            info_alert,
            error_count,
            show_load_stats: self.settings.show_load_stats,
            adblock_enabled: self.settings.adblock,
            adblock_paused,
            adblock_blocked: load_stats.blocked,
            is_web_page,
            menu_open: self.menu.as_ref().is_some_and(|m| m.app),
            preview_close_duplicates,
            update_available: self.available_update.is_some(),
            site_popover_open: self.site_popover,
            hover: self.chrome_hover,
            pressed: self.chrome_pressed,
            theme,
            metrics,
            gpu_loading_overlay: false,
            vertical_tabs: !self.fullscreen && self.settings.vertical_tabs,
            vertical_tabs_mode: self.settings.vertical_tabs_mode,
            sidebar_revealed: self.sidebar_is_revealed(),
            vertical_tab_scroll: self.vertical_tab_scroll,
        };
        if self.fullscreen {
            self.chrome_geo = chrome::ChromeGeometry::default();
            if let Some(img) = self.fullscreen_video_image() {
                paint_fullscreen_video(&mut self.canvas, &img);
            }
        } else {
            chrome::paint_toolbar(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &chrome_state, scale, &mut self.chrome_geo);
            self.address_geometry = self.chrome_geo.address;
            if chrome_state.vertical_tabs {
                let top_px_f = (top_css * scale).round();
                let win_w = self.canvas.width as f32;
                let panel_h = (self.canvas.height as f32 - top_px_f).max(0.0);
                chrome::paint_vertical_tabs_at(
                    &mut self.canvas,
                    &mut self.fonts,
                    &mut self.chrome_cache,
                    &chrome_state,
                    scale,
                    top_px_f,
                    top_px_f,
                    panel_h,
                    win_w,
                    &mut self.chrome_geo,
                );
            }
        }

        // Floating Find-in-Page card (below toolbar, top-right)
        self.chrome_geo.find = self.find.as_ref().map(|(q, i)| {
            let (cur, total) = if self.remote.is_some() {
                let (c, t) = self.remote_find;
                (if t == 0 { 0 } else { c % t + 1 }, t)
            } else {
                (if matches.is_empty() { 0 } else { i % matches.len() + 1 }, matches.len())
            };
            chrome::paint_find_bar(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, q, cur, total, top_css, self.chrome_hover, &theme, scale)
        });

        // Download bar
        self.chrome_geo.download_bar.top = None;
        if let Some(d) = self.download_bar.and_then(|id| self.downloads.get(id)) {
            let (detail, failed, actions) = download_bar_contents(d);
            chrome::paint_download_bar(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &d.name, &detail, failed, &actions, self.chrome_hover, &theme, scale, &mut self.chrome_geo.download_bar);
        }

        // Site Info / Adblock popover
        self.chrome_geo.site_popover = None;
        self.chrome_geo.palette = None;
        if self.site_popover {
            if let (Some(anchor), Some(url)) = (self.chrome_geo.adblock, &self.current) {
                let url_str = url.to_string();
                let host = url.host().unwrap_or(&url_str);
                let is_https = url.scheme() == "https";
                let js_off = self.settings.is_js_disabled(host);
                let img_off = self.settings.is_images_disabled(host);
                self.chrome_geo.site_popover = Some(chrome::paint_site_popover(
                    &mut self.canvas,
                    &mut self.fonts,
                    &mut self.chrome_cache,
                    host,
                    is_https,
                    self.settings.adblock,
                    adblock_paused,
                    js_off,
                    img_off,
                    load_stats.blocked,
                    error_count,
                    anchor,
                    self.chrome_hover,
                    &theme,
                    scale,
                ));
            } else {
                self.site_popover = false;
            }
        }

        // Menus
        if let Some(m) = &self.menu {
            chrome::paint_menu(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, m, self.menu_hover, self.cursor, &theme, scale);
        }

        // Address bar suggestions dropdown
        if self.editing {
            let rows: Vec<chrome::SuggestionView> = self.suggestions.iter().map(|s| chrome::SuggestionView { title: &s.title, url: &s.url, badge: s.badge.as_deref(), kind: s.kind }).collect();
            chrome::paint_suggestions(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &rows, self.suggestion, self.suggestion_hover, self.chrome_geo.address.field, top_css, &theme, scale);
        }

        // Element Zapper overlay
        if self.zapper_mode {
            let target = self.zapper_target().map(|(_, r, l)| (r, l));
            let target_ref = target.as_ref().map(|(r, l)| (*r, l.as_str()));
            chrome::paint_zapper_overlay(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, target_ref, top_css * scale, &theme, scale);
        }
        if self.hints.is_some() {
            let (hint_items, hint_typed) = self.hint_overlay_items();
            chrome::paint_link_hints(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &hint_items, &hint_typed, top_css * scale, &theme, scale);
        }
        if let Some((st, su, sy, paras)) = self.split_pane_snapshot() {
            let ratio = self.split.map(|s| s.ratio).unwrap_or(0.5);
            let geo = split::SplitGeometry::compute(self.canvas.width as f32, self.canvas.height as f32, top_css * scale, ratio, scale);
            let data = split::SecondaryPaneData { title: &st, url: &su, scroll_y: sy, paragraphs: paras };
            split::paint_split_pane(&mut self.canvas, &mut self.fonts, &data, geo, &theme, scale);
            self.split_geo = Some(geo);
        } else {
            self.split_geo = None;
        }
        if let Some((frame, title, muted)) = self.pip_snapshot() {
            let geo = pip::PipGeometry::compute(self.canvas.width as f32, self.canvas.height as f32, scale);
            pip::paint_pip(&mut self.canvas, &mut self.fonts, frame.as_ref(), &title, muted, geo, &theme, scale);
            self.pip_geo = Some(geo);
        } else {
            self.pip_geo = None;
        }
        if let Some(pk) = &self.peek {
            self.peek_geo = Some(peek::paint_peek(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, pk, top_css * scale, &theme, scale));
        }

        // Command Palette overlay
        if let Some(pal) = &self.palette {
            self.chrome_geo.palette = Some(chrome::paint_command_palette(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, pal, &theme, scale));
        }

        // Delayed hover tooltip (after 450 ms, hidden while menus or dialogs are open)
        if self.menu.is_none() && !self.site_popover && self.palette.is_none() && !self.zapper_mode && self.bug.is_none() && !self.tab_click.is_dragging() {
            if let Some(since) = self.hover_since {
                if since.elapsed() >= Duration::from_millis(450) {
                    if let Some(tip) = chrome::tooltip_for(self.chrome_hover, &chrome_state) {
                        chrome::paint_tooltip(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &tip, self.cursor, &theme, scale);
                    }
                }
            }
        }

        // Transient confirmation toast
        if let Some((msg, until)) = &self.toast {
            if Instant::now() < *until {
                chrome::paint_toast(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, msg, &theme, scale);
            }
        }

        // Modal bug report dialog
        if let Some(dialog) = &mut self.bug {
            dialog.paint_themed(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &theme, self.cursor, scale);
        }
        // Modal JS alert/confirm/prompt dialog
        if let Some(dlg) = &mut self.js_dialog {
            dlg.paint_themed(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &theme, self.cursor, scale);
        }
        // Modal browser security confirmation dialog (executable save/open)
        if let Some((dlg, _, _)) = &mut self.security_dialog {
            dlg.paint_themed(&mut self.canvas, &mut self.fonts, &mut self.chrome_cache, &theme, self.cursor, scale);
        }
        let limit = self.canvas.limit();
        self.canvas.set_limit(None);
        self.painted = Some(paint_key);
        if full {
            self.frame_cost = started.elapsed();
            self.sync_a11y();
        }

        let Some(Surface { presenter: Presenter::Software { surface, .. }, .. }) = &mut self.surface else { return };
        let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        if let Ok(mut buffer) = surface.buffer_mut() {
            if buffer.len() == self.canvas.pixels.len() {
                let damage = region.and_then(|_| {
                    let (x, y, w, h) = limit;
                    Some(softbuffer::Rect { x: x as u32, y: y as u32, width: NonZeroU32::new(w as u32)?, height: NonZeroU32::new(h as u32)? })
                });
                match damage {
                    // The buffer still holds the last frame: copy and show the part repainted.
                    Some(rect) if buffer.age() > 0 => {
                        let (x0, x1) = (rect.x as usize, (rect.x + rect.width.get()) as usize);
                        for row in rect.y as usize..(rect.y + rect.height.get()) as usize {
                            let at = row * width as usize;
                            buffer[at + x0..at + x1].copy_from_slice(&self.canvas.pixels[at + x0..at + x1]);
                        }
                        let _ = buffer.present_with_damage(&[rect]);
                    }
                    _ => {
                        buffer.copy_from_slice(&self.canvas.pixels);
                        let _ = buffer.present();
                    }
                }
            }
        }
        if media::video_log() && !damage.is_empty() {
            let how = if region.is_some() { format!("{}x{} px", limit.2, limit.3) } else { "the whole window".into() };
            eprintln!("video: {:9.3} s  painted {} frame(s), {how}, in {:.1} ms", media::video_log_time(), damage.len(), started.elapsed().as_secs_f64() * 1000.0);
        }
    }
}

/// Note the events the debug server's `/events` lists (and the log keeps):
/// loads, script errors, sound starting and stopping, renderer events.
fn note_event(event: &UserEvent) {
    let script_errors = |navigation: u64, lines: &[String]| {
        for line in lines.iter().filter(|l| l.starts_with('✖')) {
            diag::event("script_error", &[("navigation", navigation.to_string()), ("message", line.clone())]);
        }
    };
    match event {
        UserEvent::Loaded { navigation, result, .. } => match result {
            Ok(page) => diag::event("loaded", &[("navigation", navigation.to_string()), ("url", diag::redact_log_url(&page.url.to_string())), ("title", page.title.clone().unwrap_or_default())]),
            Err(e) => diag::event("load_failed", &[("navigation", navigation.to_string()), ("error", e.clone())]),
        },
        UserEvent::Console { navigation, lines } => script_errors(*navigation, lines),
        UserEvent::AudioState { navigation, audible } => diag::event("audio", &[("navigation", navigation.to_string()), ("audible", audible.to_string())]),
        UserEvent::Remote { navigation, event } => match event {
            multiprocess::HostEvent::LoadFinished { ok, error, final_url, title, .. } => {
                let mut fields = vec![("navigation", navigation.to_string()), ("url", diag::redact_log_url(final_url)), ("title", title.clone().unwrap_or_default())];
                if !ok {
                    fields.push(("error", error.clone().unwrap_or_default()));
                }
                diag::event(if *ok { "loaded" } else { "load_failed" }, &fields);
            }
            multiprocess::HostEvent::UrlChanged { url, .. } => diag::event("url_changed", &[("navigation", navigation.to_string()), ("url", diag::redact_log_url(url))]),
            multiprocess::HostEvent::Console { lines, .. } => script_errors(*navigation, lines),
            multiprocess::HostEvent::AudioState { audible, .. } => diag::event("audio", &[("navigation", navigation.to_string()), ("audible", audible.to_string())]),
            multiprocess::HostEvent::NavigateRequest { url, .. } => diag::event("page_navigates", &[("navigation", navigation.to_string()), ("url", diag::redact_log_url(&url.to_string()))]),
            _ => {}
        },
        UserEvent::Navigate { navigation, url, .. } => diag::event("page_navigates", &[("navigation", navigation.to_string()), ("url", diag::redact_log_url(&url.to_string()))]),
        _ => {}
    }
}

impl App {
    fn handle_event(&mut self, mut event: UserEvent) {
        // Answers to the debug server's `/eval` are not the page's output.
        match &mut event {
            UserEvent::Console { lines, .. } | UserEvent::Remote { event: multiprocess::HostEvent::Console { lines, .. }, .. } => debug_server::take_eval_results(lines),
            _ => {}
        }
        note_event(&event);
        let (navigation, result, live, phases) = match event {
            UserEvent::Loaded { navigation, result, live, phases } => (navigation, result, live, phases),
            UserEvent::Remote { navigation, event } => return self.handle_remote_event(navigation, event),
            UserEvent::Downloaded { navigation, id, url, name, result } => return self.downloaded(navigation, id, url, name, result),
            UserEvent::ConfirmExecutableDownload { navigation, id, url, referrer, name, body } => {
                return self.prompt_executable_download(navigation, id, url, referrer, name, body);
            }
            // Answered in `user_event` before it gets here.
            UserEvent::Debug(request) => return self.answer_debug(None, request),
            UserEvent::Cdp(request) => return self.answer_cdp(request),
            UserEvent::A11yAction { node_id, action } => return self.handle_a11y_action(node_id, action),
            UserEvent::UpdateAvailable(info) => {
                self.available_update = Some(info);
                if self.current.as_ref().is_some_and(|u| u.to_string() == NEW_TAB) {
                    if let Some(page) = self.internal_page(&Url::parse(NEW_TAB).unwrap()) {
                        self.show(page);
                    }
                }
                self.request_redraw();
                return;
            }
            UserEvent::BookmarksImportFile(picked) => {
                self.handle_bookmarks_import_file(picked);
                return;
            }
            UserEvent::Favicon { navigation, host, image } => {
                self.favicon_cache.insert(host, image.clone());
                if navigation == self.navigation {
                    self.favicon = Some(image);
                    self.request_redraw();
                }
                return;
            }
            UserEvent::Updated { navigation, mut dom, dom_version, title, images, sheets, typed, style_dirty } => {
                if navigation == self.navigation {
                    if let Some(page) = &mut self.page {
                        page.dom_version = dom_version;
                        if title != page.title {
                            page.title = title;
                            let shown = page.title.clone().unwrap_or_else(|| page.url.to_string());
                            self.set_title(&shown);
                        }
                        // A snapshot from before the scripts heard of the last
                        // key typed must not take it back: the field keeps
                        // what the user typed since.
                        match &self.typed {
                            Some((node, value, number)) if *number > typed => forms::set_value(&mut dom, *node, value),
                            _ => self.typed = None,
                        }
                        let has_images = !images.is_empty();
                        let has_sheets = sheets.is_some();
                        for &zapped in &self.zapped_nodes {
                            if zapped < dom.nodes.len() {
                                dom.remove_child(zapped);
                            }
                        }
                        if let Some(page) = &mut self.page {
                            page.dom = dom;
                            if has_images {
                                // A redrawn canvas keeps its node: update GPU textures in-place
                                // or zero-copy instead of wiping the whole page cache.
                                for (&node, pic) in &images {
                                    self.scaled.forget_node(node);
                                    if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                                        if let Some(ext) = pic.external.clone() {
                                            let _ = gpu.set_node_external_texture(node, ext);
                                        } else if pic.vector.is_none() && !pic.image.rgba.is_empty() {
                                            if !gpu.update_node_rgba(node, pic.image.width, pic.image.height, &pic.image.rgba).unwrap_or(false) {
                                                gpu.forget_node(node);
                                            }
                                        } else {
                                            gpu.forget_node(node);
                                        }
                                    }
                                }
                            }
                            page.images.extend(images);
                            prune_detached_images(page, &mut self.scaled);
                            if let Some(sheets) = sheets {
                                page.sheets = sheets;
                                page.invalidate_sheet_caches();
                                self.sheets_version += 1;
                                self.prepared_sheets = None;
                            }
                        }
                        if has_sheets || !self.zapped_nodes.is_empty() {
                            self.relayout();
                        } else {
                            match style_dirty {
                                script::StyleDirty::Clean => self.relayout_keeping_styles(),
                                script::StyleDirty::Subtrees(roots) => self.relayout_subtrees(roots),
                                script::StyleDirty::Full => self.relayout(),
                            }
                        }
                    }
                }
                return;
            }
            UserEvent::Frames { navigation, frames } => {
                if navigation == self.navigation {
                    self.show_frames(frames);
                }
                return;
            }
            UserEvent::VideoFrames { navigation, slot } => {
                if navigation == self.navigation {
                    self.show_video_frames(slot.take());
                }
                return;
            }
            UserEvent::Progress { navigation, stage, done } => {
                if navigation == self.navigation && self.loading {
                    self.load_info.stage = stage;
                    self.load_info.done = done;
                    self.request_redraw();
                }
                return;
            }
            UserEvent::Preview { navigation, page } => {
                // Shown while the load goes on: it is not live, and the
                // loaded page replaces it where the user has scrolled to.
                if navigation == self.navigation && self.loading {
                    if self.https_only.should_suppress_preview(self.settings.https_only, navigation, &page.url) {
                        return;
                    }
                    if let Some(title) = &page.title {
                        self.set_title(title);
                    }
                    self.show(page);
                    self.loading = true;
                    if let Some(y) = self.pending_scroll {
                        self.scroll_y = y;
                    }
                }
                return;
            }
            UserEvent::Images { navigation, loader } => {
                let Taken { images, backgrounds, fonts, fonts_done, counts } = ImageLoader::take(&loader);
                if std::env::var_os("SLOP_TIMING").is_some() {
                    eprintln!("[timing] {} picture(s), {} background(s) and {} font(s) reached the window", images.len(), backgrounds.len(), fonts.len());
                }
                if navigation == self.navigation && !fonts.is_empty() {
                    // The page's text moves to its own fonts: lay it out again.
                    if let Some(page) = &mut self.page {
                        register_web_fonts(&mut self.fonts, &fonts);
                        self.load_info.fonts += fonts.len();
                        page.web_fonts.extend(fonts);
                        self.relayout();
                    }
                }
                if navigation == self.navigation && fonts_done && self.load_info.fonts_done.is_none() {
                    self.load_info.fonts_done = self.load_info.started.map(|t| t.elapsed());
                }
                if navigation == self.navigation {
                    self.load_info.images = counts;
                    if counts.1 > 0 && counts.0 >= counts.1 && self.load_info.images_done.is_none() {
                        self.load_info.images_done = self.load_info.started.map(|t| t.elapsed());
                    }
                    self.request_redraw();
                }
                if navigation == self.navigation && !(images.is_empty() && backgrounds.is_empty()) {
                    if let Some(page) = &mut self.page {
                        page.images.extend(images);
                        page.backgrounds.extend(backgrounds);
                        // A changed source keeps its node: drop scaled copies of the old picture.
                        self.scaled.clear();
                        if let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface {
                            gpu.clear_page_cache();
                        }
                        self.relayout();
                    }
                }
                return;
            }
            UserEvent::Navigate { navigation, url, post } => {
                if navigation == self.navigation {
                    self.navigate_from_page(url, post);
                }
                return;
            }
            UserEvent::OpenTab { navigation, url, activate } => {
                if navigation == self.navigation {
                    if self.page.as_ref().is_none_or(|p| csp::may_request_url(&p.url, &url)) {
                        self.open_tab(Some(url), activate);
                    }
                }
                return;
            }
            UserEvent::OpenSelect { navigation, node } => {
                if navigation == self.navigation {
                    self.open_select_menu(node);
                }
                return;
            }
            UserEvent::OpenFilePicker { navigation, node, multiple } => {
                if navigation == self.navigation {
                    self.open_file_picker(node, multiple);
                }
                return;
            }
            UserEvent::FilesPicked { navigation, node, files } => {
                if navigation == self.navigation && !files.is_empty() {
                    let fakepath = files.first().map(|f| format!("C:\\fakepath\\{}", f.name)).unwrap_or_default();
                    let label = if files.len() == 1 {
                        format!("Valde fil: {}", files[0].name)
                    } else {
                        format!("Valde {} filer", files.len())
                    };
                    if let Some(remote) = &self.remote {
                        let ipc_files = files
                            .into_iter()
                            .map(|f| (f.name, f.content_type, f.data))
                            .collect();
                        let _ = remote.send(&slop_ipc::BrowserToRenderer::FilesPicked {
                            navigation_id: navigation,
                            node: node as u64,
                            files: ipc_files,
                        });
                        self.show_toast(label);
                        return;
                    }
                    forms::set_files(node, files.clone());
                    if let Some(page) = &mut self.page {
                        page.dom.set_attribute(node, "value", &fakepath);
                    }
                    if let (true, Some(events)) = (self.live, &self.page_events) {
                        let _ = events.send(PageEvent::FilesSelected(node, files));
                    }
                    self.show_toast(label);
                    self.relayout();
                }
                return;
            }
            UserEvent::ShowDialog { navigation, request } => {
                if navigation == self.navigation && !self.background {
                    // Replace any previous dialog cleanly (Drop unblocks the old one).
                    self.js_dialog = Some(dialog::ModalDialog::new(navigation, request));
                    self.request_redraw();
                }
                // Background or stale navigation: dropping `request.reply` unblocks the script thread safely.
                return;
            }
            UserEvent::AudioState { navigation, audible } => {
                if navigation == self.navigation {
                    self.audible = audible;
                    self.request_redraw();
                }
                return;
            }
            UserEvent::Fullscreen { navigation, node } => {
                if navigation == self.navigation && !self.background {
                    self.set_fullscreen(node.is_some(), node);
                }
                return;
            }
            UserEvent::Console { navigation, lines } => {
                if navigation == self.navigation {
                    for line in lines {
                        if self.devtools_ingest_console_storage(&line) {
                            continue;
                        }
                        if let Some(rest) = line.strip_prefix('\x0c') {
                            self.console.clear();
                            if !rest.is_empty() {
                                self.console.push(format!("ℹ {rest}"));
                            }
                            continue;
                        }
                        self.console.push(line);
                    }
                    let excess = self.console.len().saturating_sub(500);
                    self.console.drain(..excess);
                    if self.show_console || self.devtools.open {
                        self.request_redraw();
                    }
                }
                return;
            }
            UserEvent::DevToolsPayload { kind, body } => {
                if kind == "dt_dbg_wake" {
                    self.devtools_refresh_scripts();
                    self.request_redraw();
                } else {
                    self.devtools_apply_payload(&kind, &body);
                }
                return;
            }
            UserEvent::DebuggerAttached { navigation, hub } => {
                if navigation == self.navigation {
                    if let Some(old) = self.debugger_hub.replace(hub) {
                        old.shutdown();
                    }
                    if self.devtools.open {
                        self.devtools_refresh_scripts();
                    }
                }
                return;
            }
            UserEvent::PageHistory { navigation, change } => {
                if navigation == self.navigation {
                    match change {
                        script::HistoryChange::Push(url) => {
                            if let Some(current) = self.current.replace(url) {
                                self.history.push(current);
                            }
                            self.forward.clear();
                            self.page_back += 1;
                            self.page_forward = 0;
                            self.show_current_address();
                        }
                        script::HistoryChange::Replace(url) => {
                            self.current = Some(url);
                            self.show_current_address();
                        }
                        // history.back() and the like: the page went there already.
                        script::HistoryChange::Traverse(url, delta) => {
                            let delta = if delta < 0 { -(self.page_back.min(delta.unsigned_abs() as usize) as i32) } else { self.page_forward.min(delta as usize) as i32 };
                            self.move_in_history(delta);
                            self.current = Some(url);
                            self.show_current_address();
                        }
                    }
                }
                return;
            }
            UserEvent::PageSelection { navigation, text, rect, edit } => {
                if navigation == self.navigation {
                    self.page_selection = rect.map(|r| (navigation, text, r));
                    self.page_editing = edit.editing;
                    if edit != self.page_edit.1 {
                        self.caret_since = Instant::now();
                        self.request_redraw();
                    }
                    self.page_edit = (navigation, edit);
                    if self.selection.is_none() {
                        self.request_redraw();
                    }
                }
                return;
            }
            UserEvent::ScrollTo { navigation, y } => {
                if navigation == self.navigation {
                    self.scroll_y = if self.layout.is_some() { y.clamp(0.0, self.max_scroll()) } else { y.max(0.0) };
                    self.request_redraw();
                }
                return;
            }
            UserEvent::ElementScroll { navigation, node, to } => {
                if navigation == self.navigation {
                    self.element_scroll.insert(node, to);
                    if node != slop_html::Document::ROOT
                        && self.layout_dirty == LayoutDirty::Clean
                        && self.layout.as_ref().is_some_and(|(_, l)| !l.inner_stickies.keys().any(|&(sc, _)| sc == node))
                        && let Some(Surface { presenter: Presenter::Gpu(gpu), .. }) = &mut self.surface
                        && gpu.update_element_scroll(node, to)
                    {
                        self.element_scroll_hit_dirty = true;
                        self.request_redraw();
                        return;
                    }
                    self.relayout_keeping_styles();
                }
                return;
            }
            UserEvent::Focus { navigation, node } => {
                if navigation == self.navigation {
                    self.focus_field(node);
                    self.relayout();
                }
                return;
            }
            UserEvent::CredentialsSubmitted { navigation, origin, username, password } => {
                if navigation == self.navigation
                    && let Some(cur_origin) = self.current.as_ref().and_then(passwords::canonical_origin)
                    && cur_origin == origin
                {
                    self.prompt_save_password(cur_origin, username, password);
                }
                return;
            }
            UserEvent::PeekLoaded { .. } => return,
        };
        if navigation != self.navigation {
            return; // a newer navigation has started since
        }
        self.live = live;
        // Resizes are not sent to a page that is still loading: tell it now
        // if the window changed size meanwhile.
        if let (true, Some(events)) = (live, &self.page_events) {
            let now = self.viewport_css();
            script::set_device_pixel_ratio(self.page_scale());
            if now != self.load_viewport {
                let _ = events.send(PageEvent::Resized(now.0, now.1));
            }
            if self.muted {
                let _ = events.send(PageEvent::SetMuted(true));
            }
        }
        self.load_info.shown_after = self.load_info.started.map(|t| t.elapsed());
        self.load_info.phases = phases;
        match result {
            Ok(page) => {
                if let Some((http_url, reason)) = self.https_only.check_loaded_url(self.settings.https_only, navigation, &page.url) {
                    self.show_https_only_interstitial(http_url, reason, None);
                    return;
                }
                self.set_title(page.title.as_deref().unwrap_or(&page.url.to_string()));
                // The response URL has no fragment; keep the one that was asked for.
                let mut shown = page.url.clone();
                if let Some(fragment) = self.current.as_ref().filter(|c| c.without_fragment() == page.url.without_fragment()).and_then(Url::fragment) {
                    shown = Url::parse(&format!("{}#{fragment}", page.url.without_fragment())).unwrap_or(shown);
                }
                if !self.editing {
                    self.address = shown.to_string();
                }
                self.current = Some(shown);
                self.visits.record(&page.url.to_string(), page.title.as_deref().unwrap_or_default());
                self.visits.save();
                if self.settings.fulltext_index && matches!(page.url.scheme(), "http" | "https") {
                    let body_text = page_index::extract_page_text(&page.dom);
                    if self.page_index.record(&page.url.to_string(), page.title.as_deref().unwrap_or_default(), &body_text) {
                        self.page_index.save();
                    }
                }
                self.save_session();
                if self.devtools.open {
                    self.devtools_refresh_all();
                }
                // Replacing its preview, the page stays where the user scrolled.
                let mut page = page;
                let preview = self.page.take().filter(|p| self.loading && p.url == page.url);
                let mut scrolled = if preview.is_some() { self.scroll_y } else { 0.0 };
                // Back and Forward return to where the page was left.
                if let Some(y) = self.pending_scroll.take() {
                    scrolled = y;
                }
                if let Some(preview) = preview {
                    // Pictures that came for the preview, where the node
                    // still shows the same source.
                    for (node, picture) in preview.images {
                        if node < page.dom.nodes.len() && image_source(&page.dom, node).is_some() && image_source(&page.dom, node) == image_source(&preview.dom, node) {
                            page.images.entry(node).or_insert(picture);
                        }
                    }
                }
                self.fetch_favicon_for(&page, navigation);
                let auto_host = page.url.host().map(str::to_string);
                self.show(page);
                self.scroll_y = scrolled;
                if self.settings.password_manager && self.page.as_ref().is_some_and(|p| forms::has_login_form(&p.dom)) {
                    self.autofill_login(false);
                }
                if self.suppress_auto_reader {
                    self.suppress_auto_reader = false;
                } else if self.reader_origin.is_none()
                    && auto_host.as_deref().is_some_and(usercss::is_auto_reader)
                    && self.page.as_ref().is_some_and(|p| reader::extract(&p.dom, &p.url, &p.base).is_some())
                {
                    self.toggle_reader_mode();
                }
            }
            Err(e) => {
                if let Some((http_url, reason)) = self.https_only.take_failed_upgrade(navigation, e.clone()) {
                    self.show_https_only_interstitial(http_url, reason, None);
                } else {
                    if let Some(hub) = self.debugger_hub.take() {
                        hub.shutdown();
                    }
                    self.page_events = None;
                    self.js_dialog = None;
                    let url = self.current.clone().unwrap_or_else(|| Url::parse("about:error").unwrap());
                    let page = pages::error_page(url, &e, self.history.last(), &self.theme());
                    self.show(page);
                }
            }
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.surface.is_some() {
            return;
        }
        icons::ensure_desktop_icon();
        let attributes = Window::default_attributes()
            .with_title(build_info())
            .with_inner_size(winit::dpi::LogicalSize::new(1100.0, 800.0))
            // SLOP_WINDOW_MAXIMIZED=1: start maximized, for tests that need a
            // window as large as the user's (players pick renditions by size).
            .with_maximized(std::env::var_os("SLOP_WINDOW_MAXIMIZED").is_some_and(|v| !v.is_empty() && v != "0"))
            .with_window_icon(icons::app_window_icon());
        #[cfg(target_os = "linux")]
        let attributes = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            let app_id = icons::linux_app_id();
            let attributes = WindowAttributesExtX11::with_name(attributes, &app_id, &app_id);
            WindowAttributesExtWayland::with_name(attributes, &app_id, &app_id)
        };
        let window = Rc::new(event_loop.create_window(attributes).expect("could not open a window"));
        window.set_ime_allowed(true);
        // The canvas has the window's size from the start: a page opened
        // right away (from the command line, a restored session) is loaded
        // for that viewport, not for the 1x1 of a canvas not yet drawn to.
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        self.canvas.resize(w as usize, h as usize);
        let presenter = match gpu_view::GpuState::new_window(&window, w, h) {
            Ok(gpu) => Presenter::Gpu(gpu),
            Err(e) => {
                if std::env::var_os("SLOP_DEBUG_GPU").is_some_and(|v| !v.is_empty() && v != "0") {
                    eprintln!("[gpu] falling back to software renderer: {e}");
                }
                let context = softbuffer::Context::new(window.clone()).expect("could not create a drawing context");
                let surface = softbuffer::Surface::new(&context, window.clone()).expect("could not create a drawing surface");
                Presenter::Software { surface, _context: context }
            }
        };
        self.surface = Some(Surface { window, presenter });
        #[cfg(windows)]
        if let Some(Surface { window, .. }) = &self.surface {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = window.window_handle()
                && let RawWindowHandle::Win32(w) = handle.as_raw()
            {
                self.uia = uia_win::UiaBridge::attach(w.hwnd.get(), self.proxy.clone());
                webauthn::set_parent_window_hwnd(w.hwnd.get());
            }
        }

        match self.start_url.take() {
            Some(start) => self.navigate_to_input(&start),
            None => {
                self.keep_session = std::env::args().all(|a| a != "--fresh");
                let restore = self.keep_session && self.settings.startup == settings::Startup::Restore;
                if !(restore && self.restore_session()) {
                    self.show_new_tab();
                }
            }
        }
    }

    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if matches!(cause, StartCause::ResumeTimeReached { .. }) {
            let now = Instant::now();
            if self.next_frame.is_some_and(|due| due <= now) {
                self.next_frame = None;
                if !self.try_compositor_animation_frame() {
                    self.relayout();
                }
            }
            // Clear expired toast or redraw for spinner/tooltip.
            if self.toast.as_ref().is_some_and(|(_, until)| now >= *until) {
                self.toast = None;
                self.request_redraw();
            } else if self.any_tab_loading() || self.hover_since.is_some_and(|s| s.elapsed() >= Duration::from_millis(450)) {
                self.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let mut wake: Option<Instant> = None;
        let mut schedule = |t: Instant| {
            wake = Some(wake.map_or(t, |w| w.min(t)));
        };

        if let Some(since) = self.fullscreen_change {
            let deadline = since + Duration::from_secs(5);
            if now >= deadline {
                self.fullscreen_change = None;
                self.request_redraw();
            } else {
                schedule(deadline);
            }
        }
        if let Some(due) = self.fullscreen_sync {
            if now >= due {
                self.fullscreen_sync = None;
                self.sync_remote_viewport();
            } else {
                schedule(due);
            }
        }
        // Compositor-paced smooth scroll tick (~120 Hz while gliding).
        if self.smooth_scroll.is_active() {
            if let Some(step) = self.smooth_scroll.tick_step(now) {
                match step {
                    smooth_scroll::ScrollStep::Delta(dy) => self.scroll_by(dy),
                    smooth_scroll::ScrollStep::DocumentY(y) => self.scroll_document_to_y(y),
                }
                self.request_redraw();
            }
            if let Some(due) = self.smooth_scroll.next_frame_due(now) {
                schedule(due);
            }
        }
        if self.animation_in_view() {
            // A frame that takes long to style, lay out and paint leaves
            // the window time for input in between: scrolling stays smooth
            // while a heavy page animates at a lower rate. On GPU we can target
            // 60 fps instead of 30 fps when layout is fast enough.
            let target = if matches!(&self.surface, Some(Surface { presenter: Presenter::Gpu(_), .. })) {
                Duration::from_millis(16)
            } else {
                ANIMATION_FRAME
            };
            let gap = target.max(self.frame_cost * 2);
            let due = *self.next_frame.get_or_insert_with(|| now + gap);
            schedule(due);
        } else {
            self.next_frame = None;
        }
        // The editing caret blinks, then rests (shown) after a while.
        if self.page_editing {
            let since = self.caret_since.elapsed();
            if since < caret::BLINK_FOR {
                let next = (since.as_millis() / caret::BLINK.as_millis() + 1) as u32;
                schedule(self.caret_since + caret::BLINK * next);
                if since.as_millis() / caret::BLINK.as_millis() != self.caret_phase {
                    self.request_redraw();
                }
            }
        }
        // Smooth tab loading spinner (~12 fps while any tab is loading).
        if self.any_tab_loading() {
            schedule(now + Duration::from_millis(85));
        }
        // Delayed tooltip wakeup (450 ms after hovering a chrome item).
        if self.menu.is_none() && !self.site_popover && self.bug.is_none() {
            if let Some(since) = self.hover_since {
                let tip_at = since + Duration::from_millis(450);
                if tip_at > now {
                    schedule(tip_at);
                }
            }
        }
        // Toast auto-dismiss wakeup.
        if let Some((_, until)) = &self.toast {
            if *until > now {
                schedule(*until);
            } else {
                self.toast = None;
                self.request_redraw();
            }
        }
        // Periodic automatic background-tab hibernation (every 60 s when >1 tab).
        if self.tabs.len() > 1 {
            const HIBERNATION_INTERVAL: Duration = Duration::from_secs(60);
            if now.duration_since(self.last_hibernation_check) >= HIBERNATION_INTERVAL {
                self.last_hibernation_check = now;
                let _ = self.hibernate_inactive_tabs(hibernation::DEFAULT_IDLE_TIMEOUT, false);
            }
            schedule(self.last_hibernation_check + HIBERNATION_INTERVAL);
        }
        match wake {
            Some(due) => event_loop.set_control_flow(ControlFlow::WaitUntil(due)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        // Results for a tab that is not shown go to that tab.
        let navigation = match &event {
            UserEvent::Loaded { navigation, .. }
            | UserEvent::Updated { navigation, .. }
            | UserEvent::Navigate { navigation, .. }
            | UserEvent::OpenTab { navigation, .. }
            | UserEvent::OpenSelect { navigation, .. }
            | UserEvent::OpenFilePicker { navigation, .. }
            | UserEvent::FilesPicked { navigation, .. }
            | UserEvent::ShowDialog { navigation, .. }
            | UserEvent::AudioState { navigation, .. }
            | UserEvent::Fullscreen { navigation, .. }
            | UserEvent::ScrollTo { navigation, .. }
            | UserEvent::PageSelection { navigation, .. }
            | UserEvent::ElementScroll { navigation, .. }
            | UserEvent::PageHistory { navigation, .. }
            | UserEvent::Focus { navigation, .. }
            | UserEvent::CredentialsSubmitted { navigation, .. }
            | UserEvent::Console { navigation, .. }
            | UserEvent::DebuggerAttached { navigation, .. }
            | UserEvent::Frames { navigation, .. }
            | UserEvent::VideoFrames { navigation, .. }
            | UserEvent::Images { navigation, .. }
            | UserEvent::Progress { navigation, .. }
            | UserEvent::Preview { navigation, .. }
            | UserEvent::Favicon { navigation, .. }
            | UserEvent::Remote { navigation, .. } => *navigation,
            UserEvent::PeekLoaded { url, result } => {
                if let Some(pk) = &mut self.peek {
                    if pk.url == *url {
                        pk.loading = false;
                        match result {
                            Ok((title, paragraphs)) => {
                                pk.title = title.clone();
                                pk.paragraphs = paragraphs.clone();
                                pk.error = None;
                            }
                            Err(e) => pk.error = Some(e.clone()),
                        }
                        self.request_redraw();
                    }
                }
                return;
            }
            UserEvent::Downloaded { .. } => {
                if let UserEvent::Downloaded { navigation, id, url, name, result } = event {
                    self.downloaded(navigation, id, url, name, result);
                }
                return;
            }
            UserEvent::ConfirmExecutableDownload { .. } => {
                if let UserEvent::ConfirmExecutableDownload { navigation, id, url, referrer, name, body } = event {
                    self.prompt_executable_download(navigation, id, url, referrer, name, body);
                }
                return;
            }
            UserEvent::Debug(_) => {
                if let UserEvent::Debug(request) = event {
                    self.answer_debug(Some(_event_loop), request);
                }
                return;
            }
            UserEvent::Cdp(_) => {
                if let UserEvent::Cdp(request) = event {
                    self.answer_cdp(request);
                }
                return;
            }
            UserEvent::DevToolsPayload { .. } => {
                if let UserEvent::DevToolsPayload { kind, body } = event {
                    if kind == "dt_dbg_wake" {
                        self.devtools_refresh_scripts();
                        self.request_redraw();
                    } else {
                        self.devtools_apply_payload(&kind, &body);
                    }
                }
                return;
            }
            UserEvent::A11yAction { .. } => {
                if let UserEvent::A11yAction { node_id, action } = event {
                    self.handle_a11y_action(node_id, action);
                }
                return;
            }
            UserEvent::UpdateAvailable(info) => {
                self.available_update = Some(info.clone());
                if self.current.as_ref().is_some_and(|u| u.to_string() == NEW_TAB) {
                    if let Some(page) = self.internal_page(&Url::parse(NEW_TAB).unwrap()) {
                        self.show(page);
                    }
                }
                self.request_redraw();
                return;
            }
            UserEvent::BookmarksImportFile(_) => {
                if let UserEvent::BookmarksImportFile(picked) = event {
                    self.handle_bookmarks_import_file(picked);
                }
                return;
            }
        };
        if navigation != self.navigation {
            if let Some(i) = self.tabs.iter().position(|t| t.navigation == navigation) {
                // A video in a tab that is not shown changes nothing on screen.
                let video = matches!(event, UserEvent::Frames { .. } | UserEvent::VideoFrames { .. });
                let loaded = matches!(event, UserEvent::Loaded { .. });
                self.in_tab(i, |app| app.handle_event(event));
                if loaded {
                    self.save_session();
                }
                if !video {
                    self.request_redraw();
                }
            }
            return;
        }
        self.handle_event(event);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // Tear down the GPU surface/context and native window while winit's
        // X11/Wayland Display connection is still alive (`EventLoop::run_app`
        // consumes and drops the EventLoop before `App` drops).
        #[cfg(windows)]
        {
            self.uia = None;
        }
        if let Some(hub) = self.debugger_hub.take() {
            hub.shutdown();
        }
        self.page_events = None;
        self.remote = None;
        self.tabs.clear();
        self.surface = None;
    }

    #[cfg(target_os = "linux")]
    fn device_event(&mut self, event_loop: &ActiveEventLoop, device: winit::event::DeviceId, event: winit::event::DeviceEvent) {
        use winit::platform::x11::ActiveEventLoopExtX11;
        if let winit::event::DeviceEvent::Button { button, state } = event
            && event_loop.is_x11()
        {
            self.wheel_buttons.button(device, button, state);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::Focused(false)) {
            self.tab_mru.commit_cycle(self.active, self.tabs.len());
            self.tab_click.cancel();
        }
        #[cfg(target_os = "linux")]
        match &event {
            WindowEvent::Focused(false) => self.wheel_buttons = Default::default(),
            WindowEvent::MouseWheel { device_id, delta, .. } if self.wheel_buttons.duplicate(*device_id, *delta) => return,
            _ => {}
        }
        if self.security_dialog.is_some() && self.security_dialog_event(&event) {
            return;
        }
        if self.bug.is_some() && self.bug_event(&event) {
            return;
        }
        if self.js_dialog.is_some() && self.js_dialog_event(&event) {
            return;
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.fullscreen_sync = None;
                self.sync_remote_viewport();
                script::set_device_pixel_ratio(self.page_scale());
                if let (true, Some(events)) = (self.live, &self.page_events) {
                    let (w, h) = self.viewport_css();
                    let _ = events.send(PageEvent::Resized(w, h));
                }
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
                if !self.modifiers.control_key() {
                    self.tab_mru.commit_cycle(self.active, self.tabs.len());
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let was_over_bar = view::Scrollbar::hit_x(self.cursor.0, self.canvas.width as f32, self.scale());
                let was_on_page = !self.point_in_chrome(self.cursor.0, self.cursor.1);
                self.cursor = (position.x as f32, position.y as f32);
                // Auto-hide vertical tabs: reveal on left-edge hover and dismiss when leaving.
                if self.settings.vertical_tabs
                    && self.settings.vertical_tabs_mode == settings::VerticalTabsMode::AutoHide
                    && !self.fullscreen
                {
                    let s = self.scale();
                    let top_px = self.toolbar_height() * s;
                    if !self.sidebar_autohide_open
                        && self.cursor.0 >= 0.0
                        && self.cursor.0 <= 10.0 * s
                        && self.cursor.1 >= top_px
                    {
                        self.sidebar_autohide_open = true;
                        self.request_redraw();
                    } else if self.sidebar_autohide_open
                        && !self.sidebar_autohide_locked
                        && self.menu.is_none()
                        && !self.tab_click.is_dragging()
                    {
                        let sb_right = self.chrome_geo.sidebar_rect.map_or(self.metrics().sidebar_expanded_w * s, |r| r.x + r.w);
                        if self.cursor.0 > sb_right + 10.0 * s || self.cursor.1 < top_px - 2.0 * s {
                            self.sidebar_autohide_open = false;
                            self.request_redraw();
                        }
                    }
                }
                let on_page = !self.point_in_chrome(self.cursor.0, self.cursor.1);
                if !on_page {
                    self.clear_remote_hover();
                }
                if self.devtools.on_resize_drag(self.cursor, self.canvas.width as f32, self.canvas.height as f32, self.toolbar_height(), self.scale()) {
                    self.clear_remote_hover();
                    self.sync_devtools_viewport();
                    self.request_redraw();
                    return;
                }
                if self.devtools.picker_active {
                    self.devtools_update_picker_hover();
                    return;
                }
                if self.console_resizing {
                    self.clear_remote_hover();
                    let s = self.scale();
                    let new_h = (self.canvas.height as f32 - self.cursor.1) / s;
                    let max_h = (self.canvas.height as f32 / s - self.toolbar_height() - 40.0).max(96.0);
                    self.console_height = new_h.clamp(96.0, max_h);
                    self.request_redraw();
                    return;
                }
                if let Some(grab) = self.scrollbar_grab {
                    self.clear_remote_hover();
                    self.drag_scrollbar(grab);
                    return;
                }
                if self.menu.is_some() {
                    self.clear_remote_hover();
                }
                if let Some(m) = &self.menu {
                    let hover = m.row_at(self.cursor, self.scale());
                    let is_zoom_row = hover.is_some_and(|i| matches!(m.commands.get(i), Some(menu::Command::ZoomRow(_, _))));
                    if hover != self.menu_hover || is_zoom_row {
                        self.menu_hover = hover;
                        self.request_redraw();
                    }
                    return;
                }
                if self.editing && !self.suggestions.is_empty() {
                    let hover = self.suggestion_under_cursor();
                    if hover != self.suggestion_hover {
                        self.suggestion_hover = hover;
                        self.request_redraw();
                    }
                }
                // Dragging a tab along the strip or vertical sidebar moves it.
                if self.tab_click.is_dragging() {
                    self.clear_remote_hover();
                    let found = if self.settings.vertical_tabs {
                        self.chrome_geo
                            .tabs
                            .iter()
                            .find(|(_, r, _)| r.contains(self.cursor.0, self.cursor.1))
                            .or_else(|| {
                                self.chrome_geo
                                    .tabs
                                    .iter()
                                    .find(|&(idx, r, _)| !self.tab_pinned(*idx) && self.cursor.1 >= r.y && self.cursor.1 < r.y + r.h)
                            })
                    } else {
                        self.chrome_geo.tabs.iter().find(|(_, r, _)| self.cursor.0 >= r.x && self.cursor.0 < r.x + r.w)
                    };
                    if let Some(&(target, _, _)) = found {
                        if target != self.active && self.tab_pinned(target) == self.pinned {
                            self.tab_click.on_tab_reordered();
                            self.move_tab(self.active, target);
                        }
                    }
                    return;
                }
                if self.address_drag && self.editing {
                    self.clear_remote_hover();
                    let at = self.address_offset_at(self.cursor.0);
                    self.edit.move_to(at, true);
                    return self.request_redraw();
                }
                if was_over_bar != view::Scrollbar::hit_x(self.cursor.0, self.canvas.width as f32, self.scale()) {
                    self.request_redraw();
                }
                // Dragging with the button down selects text (except on
                // `user-select: none` elements, video players, buttons, and sliders).
                if let Some(start) = self.press
                    && self.press_selectable
                {
                    let now = self.page_point();
                    let moved = (now.0 - start.0).hypot(now.1 - start.1) * self.page_scale();
                    if moved > 4.0 || self.selection.is_some() {
                        self.selection = Some((start, now));
                        self.request_redraw();
                    }
                }
                self.update_hover();
                self.pointer_moved(was_on_page);
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor = (-1.0, -1.0);
                self.remote_hovered = false;
                // The pointer left the page: its out and leave events (UI
                // Events: the pointer moved out of the element).
                if let Some(remote) = &self.remote {
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::MouseMove { x_css: -1.0, y_css: -1.0, buttons: 0 });
                }
                self.recheck_pointer_over();
                self.chrome_hover = chrome::ChromeHover::None;
                self.hover_since = None;
                if self.sidebar_autohide_open && !self.sidebar_autohide_locked && self.menu.is_none() && !self.tab_click.is_dragging() {
                    self.sidebar_autohide_open = false;
                    self.request_redraw();
                }
                self.update_hover();
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                if let (Some(pk), Some(geo)) = (&self.peek, self.peek_geo) {
                    match geo.hit(self.cursor.0, self.cursor.1) {
                        peek::PeekHit::Promote => {
                            let url = pk.url.clone();
                            self.peek = None;
                            self.peek_geo = None;
                            self.open_tab(Some(url), true);
                        }
                        peek::PeekHit::Close | peek::PeekHit::Backdrop => {
                            self.peek = None;
                            self.peek_geo = None;
                            self.request_redraw();
                        }
                        peek::PeekHit::Card => {}
                    }
                    return;
                }
                if let (Some(p), Some(geo)) = (self.pip.clone(), self.pip_geo) {
                    match geo.hit(self.cursor.0, self.cursor.1) {
                        pip::PipHit::Close => {
                            self.pip = None;
                            self.pip_geo = None;
                            self.request_redraw();
                            return;
                        }
                        pip::PipHit::ToggleMute => {
                            self.toggle_mute_tab(p.tab);
                            return;
                        }
                        pip::PipHit::ReturnToTab => {
                            if p.tab < self.tabs.len() {
                                self.switch_to(p.tab);
                            }
                            return;
                        }
                        pip::PipHit::Body => return,
                        pip::PipHit::Outside => {}
                    }
                }
                if let (Some(sv), Some(geo)) = (self.split, self.split_geo) {
                    match geo.hit(self.cursor.0, self.cursor.1) {
                        split::SplitHit::Close => {
                            self.split = None;
                            self.split_geo = None;
                            self.request_redraw();
                            return;
                        }
                        split::SplitHit::Swap => {
                            let old_active = self.active;
                            let target = sv.secondary_tab;
                            if target < self.tabs.len() && target != old_active {
                                self.switch_to(target);
                                self.split = Some(split::SplitView { secondary_tab: old_active, ratio: sv.ratio });
                                self.request_redraw();
                            }
                            return;
                        }
                        split::SplitHit::Divider | split::SplitHit::RightPane => return,
                        split::SplitHit::LeftPane => {}
                    }
                }
                // Command palette intercepts clicks while open.
                if self.palette.is_some() {
                    let hit = self.chrome_geo.hit(self.cursor.0, self.cursor.1);
                    if let chrome::ChromeHover::PaletteRow(row) = hit {
                        let action = self.palette.as_ref().and_then(|p| p.chosen_action(row));
                        if let Some(action) = action {
                            self.run_palette_action(action);
                        }
                        return;
                    }
                    let inside = self.chrome_geo.palette.as_ref().is_some_and(|p| p.card.contains(self.cursor.0, self.cursor.1));
                    if !inside {
                        self.palette = None;
                        self.request_redraw();
                    }
                    return;
                }
                if self.devtools_finish_picker_click() {
                    return;
                }
                // Element Zapper intercepts page clicks.
                if self.zapper_mode {
                    if !self.point_in_chrome(self.cursor.0, self.cursor.1) {
                        self.zap_node_at_cursor(self.modifiers.shift_key());
                        return;
                    }
                    self.zapper_mode = false;
                    self.set_cursor(CursorIcon::Default);
                }
                // With a menu open, handle inline zoom row (keeps menu open) or run command.
                if let Some(m) = self.menu.take() {
                    if let Some(i) = m.row_at(self.cursor, self.scale()) {
                        if let Some(zhit) = m.zoom_hit(i, self.cursor, self.scale()) {
                            match zhit {
                                menu::ZoomHit::Out => self.set_zoom(self.zoom / 1.1),
                                menu::ZoomHit::Reset => self.set_zoom(1.0),
                                menu::ZoomHit::In => self.set_zoom(self.zoom * 1.1),
                            }
                            let mut m = m;
                            m.commands[i] = menu::Command::ZoomRow((self.zoom * 100.0).round() as u32, self.settings.zoom_text_only);
                            self.menu = Some(m);
                            return self.request_redraw();
                        }
                        self.run_command(m.commands[i].clone());
                    }
                    return self.request_redraw();
                }
                // Site Info / Adblock popover
                if self.site_popover {
                    let hit = self.chrome_geo.hit(self.cursor.0, self.cursor.1);
                    match hit {
                        chrome::ChromeHover::SiteToggleAdblock => {
                            if !self.settings.adblock {
                                self.settings.adblock = true;
                                self.settings.save();
                                adblock::start(true, false);
                                self.show_toast("Annonsblockerare aktiverad");
                            } else if let Some(host) = self.current.as_ref().and_then(|u| u.host()).map(str::to_string) {
                                let paused = self.settings.toggle_adblock_host(&host);
                                self.settings.save();
                                adblock::set_paused_hosts(&self.settings.adblock_paused);
                                self.show_toast(if paused { format!("Skydd pausat för {host}") } else { format!("Skydd aktivt för {host}") });
                            }
                            self.site_popover = false;
                            self.reload();
                            return;
                        }
                        chrome::ChromeHover::SiteToggleJs => {
                            if let Some(host) = self.current.as_ref().and_then(|u| u.host()).map(str::to_string) {
                                let disabled = self.settings.toggle_js_host(&host);
                                self.settings.save();
                                self.show_toast(if disabled { format!("JavaScript avstängt för {host}") } else { format!("JavaScript aktiverat för {host}") });
                                self.site_popover = false;
                                self.reload();
                            }
                            return;
                        }
                        chrome::ChromeHover::SiteToggleImages => {
                            if let Some(host) = self.current.as_ref().and_then(|u| u.host()).map(str::to_string) {
                                let disabled = self.settings.toggle_images_host(&host);
                                self.settings.save();
                                adblock::set_images_disabled_hosts(&self.settings.images_disabled);
                                self.show_toast(if disabled { format!("Bilder avstängda för {host}") } else { format!("Bilder aktiverade för {host}") });
                                self.site_popover = false;
                                self.reload();
                            }
                            return;
                        }
                        chrome::ChromeHover::SiteZapper => {
                            self.start_zapper();
                            return;
                        }
                        chrome::ChromeHover::SiteHardReload => {
                            self.site_popover = false;
                            self.reload_with(true);
                            return;
                        }
                        chrome::ChromeHover::SiteShowErrors => {
                            self.site_popover = false;
                            self.show_load_errors();
                            return;
                        }
                        _ => {
                            let inside = self.chrome_geo.site_popover.is_some_and(|p| p.card.contains(self.cursor.0, self.cursor.1));
                            if !inside {
                                self.site_popover = false;
                                self.request_redraw();
                                if hit == chrome::ChromeHover::Adblock {
                                    return;
                                }
                            } else {
                                return;
                            }
                        }
                    }
                }
                if let (true, Some(i)) = (self.editing, self.suggestion_under_cursor()) {
                    return self.take_suggestion(i);
                }
                if self.click_download_bar() {
                    return;
                }
                // Floating find bar & console header controls
                let hit = self.chrome_geo.hit(self.cursor.0, self.cursor.1);
                self.chrome_pressed = (hit != chrome::ChromeHover::None).then_some(hit);
                match hit {
                    chrome::ChromeHover::FindPrev => return self.find_next(true),
                    chrome::ChromeHover::FindNext => return self.find_next(false),
                    chrome::ChromeHover::FindClose => {
                        self.find = None;
                        return self.request_redraw();
                    }
                    chrome::ChromeHover::FindInput => return,
                    chrome::ChromeHover::ConsoleResize => {
                        self.console_resizing = true;
                        return;
                    }
                    chrome::ChromeHover::ConsoleClear => {
                        self.console.clear();
                        self.console_scroll = 0;
                        return self.request_redraw();
                    }
                    chrome::ChromeHover::ConsoleClose => {
                        self.show_console = false;
                        return self.request_redraw();
                    }
                    chrome::ChromeHover::Tab(i) => {
                        let active_before = self.active;
                        self.switch_to(i);
                        self.tab_click.on_tab_press(i, active_before);
                        return;
                    }
                    chrome::ChromeHover::TabClose(i) => return self.close_tab(i),
                    chrome::ChromeHover::TabAudio(i) => return self.toggle_mute_tab(i),
                    chrome::ChromeHover::NewTab => return self.open_tab(None, true),
                    chrome::ChromeHover::TabOverflowLeft | chrome::ChromeHover::TabOverflowRight => return self.open_tab_switcher(),
                    chrome::ChromeHover::SidebarToggle => {
                        match self.settings.vertical_tabs_mode {
                            settings::VerticalTabsMode::AutoHide => {
                                let open = !self.sidebar_is_revealed();
                                self.sidebar_autohide_open = open;
                                self.sidebar_autohide_locked = open;
                                self.request_redraw();
                            }
                            _ => self.toggle_vertical_tabs_collapse(),
                        }
                        return;
                    }
                    chrome::ChromeHover::SidebarCollapse => return self.toggle_vertical_tabs_collapse(),
                    chrome::ChromeHover::SidebarAutoHide => return self.toggle_vertical_tabs_autohide(),
                    chrome::ChromeHover::Nav(view::Button::Back) => return self.go_back(),
                    chrome::ChromeHover::Nav(view::Button::Forward) => return self.go_forward(),
                    chrome::ChromeHover::Nav(view::Button::Reload) if self.loading => return self.stop(),
                    chrome::ChromeHover::Nav(view::Button::Reload) => return self.reload(),
                    chrome::ChromeHover::Adblock => {
                        self.site_popover = !self.site_popover;
                        return self.request_redraw();
                    }
                    chrome::ChromeHover::Zoom => {
                        self.set_zoom(1.0);
                        self.show_toast("Zoom återställd (100 %)");
                        return;
                    }
                    chrome::ChromeHover::Star => return self.toggle_bookmark(),
                    chrome::ChromeHover::LoadInfo => return self.show_load_errors(),
                    chrome::ChromeHover::Bug => return self.open_bug_dialog(),
                    chrome::ChromeHover::Menu => return self.open_app_menu(),
                    chrome::ChromeHover::Address => {
                        if !self.editing {
                            self.begin_editing();
                        } else {
                            let at = self.address_offset_at(self.cursor.0);
                            self.edit.move_to(at, self.modifiers.shift_key());
                            self.address_drag = true;
                            self.request_redraw();
                        }
                        return;
                    }
                    _ => {}
                }
                if self.point_in_chrome(self.cursor.0, self.cursor.1) {
                    if self.editing {
                        self.stop_editing();
                    }
                    return;
                }
                if self.sidebar_autohide_open || self.sidebar_autohide_locked {
                    self.sidebar_autohide_open = false;
                    self.sidebar_autohide_locked = false;
                    self.request_redraw();
                }
                if self.editing {
                    self.stop_editing();
                }
                // Docked DevTools sits below menus, popovers, find bar, and download bar,
                // but above the page scrollbar and page content.
                if self.devtools.open
                    && (self.devtools.panel_contains(self.cursor.0, self.cursor.1)
                        || self.devtools.geo.resize.contains(self.cursor.0, self.cursor.1)
                        || self.devtools.geo.device_bar.contains(self.cursor.0, self.cursor.1))
                {
                    let action = self.devtools.on_click(self.cursor.0, self.cursor.1);
                    self.devtools_handle_action(action);
                    return;
                }
                if self.press_scrollbar() {
                    return;
                }
                self.sync_element_scroll_layout();
                if let Some(remote) = &self.remote {
                    let (x_css, y_css) = self.remote_point();
                    if y_css >= 0.0 {
                        if self.modifiers.shift_key() {
                            if let Some((url, _)) = self.hovered_link_url() {
                                self.start_peek(url);
                                return;
                            }
                        }
                        let m = self.modifiers;
                        let modifiers = u8::from(m.control_key()) | u8::from(m.shift_key()) << 1 | u8::from(m.alt_key()) << 2 | u8::from(m.super_key()) << 3;
                        if !remote.route_mouse_down(x_css, y_css, 0, 1, modifiers) {
                            let _ = remote.send(&slop_ipc::BrowserToRenderer::MouseDown {
                                x_css,
                                y_css,
                                button: 0,
                                buttons: 1,
                                modifiers,
                            });
                        }
                    }
                }
                let node = self.element_under_cursor();
                self.send_ui(node, "pointerdown", self.ui_init(1));
                // Presses close in time and place count up (2: a double click).
                let here = self.page_point();
                self.clicks = match self.clicks {
                    (n, Some((at, p))) if at.elapsed() < Duration::from_millis(500) && (p.0 - here.0).hypot(p.1 - here.1) < 5.0 => (n.saturating_add(1).min(3), Some((Instant::now(), here))),
                    _ => (1, Some((Instant::now(), here))),
                };
                self.send_ui(node, "mousedown", script::UiInit { detail: u32::from(self.clicks.0), ..self.ui_init(1) });
                // A click happens when the button comes up without a drag.
                self.press = Some(self.page_point());
                // Remote (multiprocess) tabs have no local `self.page` to
                // select text in; letting `self.selection` activate there
                // would swallow clicks and slider drags whenever the pointer
                // moves > 4 px during a press.
                self.press_selectable = self.remote.is_none() && self.node_allows_text_selection(node);
                if self.selection.take().is_some() {
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => {
                self.address_drag = false;
                let was_dt_resizing = self.devtools.resizing;
                self.console_resizing = false;
                self.devtools.resizing = false;
                if was_dt_resizing {
                    self.sync_devtools_viewport();
                }
                let was_dragging = self.tab_click.is_dragging();
                let released_tab = match self.chrome_geo.hit(self.cursor.0, self.cursor.1) {
                    chrome::ChromeHover::Tab(i) => Some(i),
                    _ => None,
                };
                let clicked_active_tab = self.tab_click.on_release(released_tab, self.active);
                if self.chrome_pressed.take().is_some() || was_dragging {
                    if clicked_active_tab {
                        self.toggle_active_tab_scroll();
                    }
                    self.request_redraw();
                }
                if self.scrollbar_grab.take().is_some() {
                    self.request_redraw();
                    return;
                }
                if self.press.is_some() {
                    self.sync_element_scroll_layout();
                    if let Some(remote) = &self.remote {
                        let (x_css, y_css) = self.remote_point();
                        if y_css >= 0.0 {
                            let m = self.modifiers;
                            let modifiers = u8::from(m.control_key()) | u8::from(m.shift_key()) << 1 | u8::from(m.alt_key()) << 2 | u8::from(m.super_key()) << 3;
                            if !remote.route_mouse_up(x_css, y_css, 0, 0, modifiers) {
                                let _ = remote.send(&slop_ipc::BrowserToRenderer::MouseUp {
                                    x_css,
                                    y_css,
                                    button: 0,
                                    buttons: 0,
                                    modifiers,
                                });
                            }
                        }
                    }
                    let node = self.element_under_cursor();
                    self.send_ui(node, "pointerup", self.ui_init(0));
                    self.send_ui(node, "mouseup", script::UiInit { detail: 1, ..self.ui_init(0) });
                }
                if self.press.take().is_some() && self.selection.is_none() {
                    self.click_page();
                    // A double click: `dblclick`, and the word under the pointer is selected.
                    if self.clicks.0 == 2 {
                        let node = self.element_under_cursor();
                        self.send_ui(node, "dblclick", script::UiInit { detail: 2, ..self.ui_init(0) });
                        if self.press_selectable && self.remote.is_none() && self.focus.is_none() {
                            let at = self.page_point();
                            if let Some(word) = self.word_at(at) {
                                self.selection = Some(word);
                                self.tell_page_selection();
                                self.request_redraw();
                            }
                        }
                    }
                } else if self.selection.is_some() {
                    // The end of a drag: the page learns which text it selected.
                    self.tell_page_selection();
                }
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Middle, .. } => {
                match self.chrome_geo.hit(self.cursor.0, self.cursor.1) {
                    chrome::ChromeHover::Tab(i) | chrome::ChromeHover::TabClose(i) if !self.tab_pinned(i) => self.close_tab(i),
                    chrome::ChromeHover::Nav(view::Button::Back) => {
                        if let Some(url) = self.history.last().cloned() {
                            let scroll = self.scroll_memory.get(&url.to_string()).copied();
                            self.open_tab(Some(url.clone()), false);
                            if let Some(y) = scroll.filter(|&y| y > 1.0) {
                                if let Some(t) = self.tabs.iter_mut().rev().find(|t| t.opener == Some(self.navigation) && t.current.as_ref() == Some(&url)) {
                                    t.pending_scroll = Some(y);
                                }
                            }
                        }
                    }
                    chrome::ChromeHover::Nav(view::Button::Forward) => {
                        if let Some(url) = self.forward.last().cloned() {
                            self.open_tab(Some(url), false);
                        }
                    }
                    chrome::ChromeHover::Nav(view::Button::Reload) => self.duplicate_tab(self.active),
                    _ if !self.point_in_chrome(self.cursor.0, self.cursor.1) => {
                        if let Some((url, _)) = self.hovered_link_url() {
                            self.open_tab(Some(url), false);
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Right, .. } => self.open_menu(),
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Back, .. } => self.go_back(),
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Forward, .. } => self.go_forward(),
            WindowEvent::MouseWheel { delta, .. } => {
                if self.menu.take().is_some() {
                    self.request_redraw();
                }
                let up = match delta {
                    MouseScrollDelta::LineDelta(_, lines) => lines,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 50.0,
                };
                if let Some(pk) = &mut self.peek {
                    pk.scroll_y = (pk.scroll_y - up * 48.0).max(0.0);
                    self.request_redraw();
                    return;
                }
                if let (Some(sv), Some(geo)) = (self.split, self.split_geo) {
                    if geo.right_pane.contains(self.cursor.0, self.cursor.1) {
                        if let Some(t) = self.tabs.get_mut(sv.secondary_tab) {
                            t.scroll_y = (t.scroll_y - up * 48.0).max(0.0);
                            self.request_redraw();
                        }
                        return;
                    }
                }
                if let Some(p) = &mut self.palette {
                    if up.abs() >= 0.3 {
                        p.step(if up > 0.0 { -1 } else { 1 });
                        self.request_redraw();
                    }
                    return;
                }
                // Over the DevTools panel: scroll whichever DevTools pane is under the cursor.
                if self.devtools.on_scroll(self.cursor.0, self.cursor.1, up) {
                    return self.request_redraw();
                }
                // Over the console panel: scroll its output history.
                if self.show_console && self.chrome_geo.console.is_some_and(|c| c.panel.contains(self.cursor.0, self.cursor.1)) {
                    let step = (up.abs().ceil() as usize).max(1) * 2;
                    if up > 0.0 {
                        self.console_scroll = (self.console_scroll + step).min(self.console.len());
                    } else {
                        self.console_scroll = self.console_scroll.saturating_sub(step);
                    }
                    return self.request_redraw();
                }
                // Over the vertical tab sidebar: scroll the tab list smoothly.
                if self.settings.vertical_tabs
                    && self.chrome_geo.sidebar_rect.is_some_and(|r| r.contains(self.cursor.0, self.cursor.1))
                {
                    let max_s = self.chrome_geo.sidebar_max_scroll;
                    if max_s > 0.0 {
                        let next = (self.vertical_tab_scroll - up * 42.0).clamp(0.0, max_s);
                        if (next - self.vertical_tab_scroll).abs() > 0.1 {
                            self.vertical_tab_scroll = next;
                            self.request_redraw();
                        }
                    }
                    return;
                }
                // Over the horizontal tab strip the wheel goes through the tabs.
                if self.cursor.1 >= 0.0 && self.cursor.1 < self.tab_height() * self.scale() {
                    let n = self.tabs.len();
                    if up.abs() >= 0.5 {
                        return self.switch_to(if up > 0.0 { (self.active + n - 1) % n } else { (self.active + 1) % n });
                    }
                    return;
                }
                if self.modifiers.control_key() {
                    return self.set_zoom(if up > 0.0 { self.zoom * 1.1 } else { self.zoom / 1.1 });
                }
                let step_px = self.settings.scroll_step as f32;
                let is_wheel_notch = matches!(delta, MouseScrollDelta::LineDelta(_, _));
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, lines) => -lines * step_px,
                    MouseScrollDelta::PixelDelta(p) => -p.y as f32 / self.page_scale(),
                };
                let dx = match delta {
                    MouseScrollDelta::LineDelta(cols, _) => -cols * step_px,
                    MouseScrollDelta::PixelDelta(p) => -p.x as f32 / self.page_scale(),
                };
                // Shift turns a vertical wheel sideways, as in other browsers.
                let (dx, dy) = if self.modifiers.shift_key() && dx == 0.0 { (dy, 0.0) } else { (dx, dy) };
                // Over a live iframe the wheel is the frame's; it hands back
                // what it cannot scroll.
                if let Some((frame, ..)) = self.frame_under_cursor()
                    && let Some(events) = &self.page_events
                {
                    let _ = events.send(PageEvent::Frame(frame, frames::ToFrame::Wheel { dy }));
                    return;
                }
                if self.remote.is_some() {
                    let step = if is_wheel_notch && dy != 0.0 {
                        let kick = self.smooth_scroll.push_delta(dy, Instant::now());
                        self.request_redraw();
                        kick
                    } else {
                        if dy != 0.0 {
                            self.smooth_scroll.cancel();
                        }
                        dy
                    };
                    self.send_remote_scroll(dx, step, Some((dx, dy)));
                    return;
                }
                self.send_ui(self.element_under_cursor(), "wheel", script::UiInit { delta: (dx, dy), ..self.ui_init(0) });
                if !self.scroll_element(dx, dy) {
                    if dy == 0.0 {
                        self.scroll_page_x_by(dx);
                    } else if is_wheel_notch {
                        let kick = self.smooth_scroll.push_delta(dy, Instant::now());
                        if kick.abs() >= 0.01 {
                            self.scroll_by(kick);
                        }
                        self.request_redraw();
                    } else {
                        // Precision touchpad already delivers high-rate pixel deltas.
                        self.smooth_scroll.cancel();
                        self.scroll_by(dy);
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                self.key_to_page(&event, true);
                self.on_key(&event);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if matches!(event.logical_key, Key::Named(NamedKey::Control)) {
                    self.tab_mru.commit_cycle(self.active, self.tabs.len());
                }
                self.key_to_page(&event, false);
            }
            WindowEvent::Ime(winit::event::Ime::Commit(text)) => self.on_ime_commit(&text),
            _ => {}
        }
    }
}

/// Where a wheel or key scroll of (`dx`, `dy`) takes `node`, if it scrolls
/// its own overflow and has further to go that way; `None` passes the
/// scroll on to its ancestors.
pub(crate) fn element_scroll_step(scrollers: &HashMap<slop_html::NodeId, ScrollOffset>, scroll: &HashMap<slop_html::NodeId, ScrollOffset>, node: slop_html::NodeId, dx: f32, dy: f32) -> Option<ScrollOffset> {
    let max = *scrollers.get(&node)?;
    let at = scroll.get(&node).copied().unwrap_or_default().clamp(max);
    let to = ScrollOffset::new(at.x + dx, at.y + dy).clamp(max);
    ((to.x - at.x).abs() > 0.5 || (to.y - at.y).abs() > 0.5).then_some(to)
}

/// How far each element's content overflows it, right and down, for
/// `scrollWidth` and `scrollHeight`.
pub(crate) fn overflow_extents(layout: &LayoutResult) -> HashMap<slop_html::NodeId, ScrollOffset> {
    let mut out: HashMap<slop_html::NodeId, ScrollOffset> = layout.overflow_y.iter().map(|(&n, &y)| (n, ScrollOffset::new(0.0, y))).collect();
    for (&n, &x) in &layout.overflow_x {
        out.entry(n).or_default().x = x;
    }
    out
}

/// A key as the DOM names it: its `key` value, its physical `code`, and
/// the legacy `keyCode`.
/// The text a key event types: its characters, or a dead key's accent
/// (composition starts with it). Control characters type nothing.
fn key_text(event: &KeyEvent) -> Option<String> {
    if let Key::Dead(c) = &event.logical_key {
        return c.map(|c| c.to_string());
    }
    event.text.as_ref().map(|t| t.to_string()).filter(|t| !t.is_empty() && t.chars().all(|c| !c.is_control()))
}

fn dom_key(event: &KeyEvent) -> (String, String, u32) {
    let key = match &event.logical_key {
        Key::Character(c) => c.to_string(),
        Key::Named(NamedKey::Space) => " ".to_string(),
        Key::Named(n) => format!("{n:?}"),
        // UI Events KeyboardEvent key values 3.2: a dead key is "Dead".
        Key::Dead(_) => "Dead".to_string(),
        _ => "Unidentified".to_string(),
    };
    let code = match event.physical_key {
        winit::keyboard::PhysicalKey::Code(c) => format!("{c:?}"),
        _ => String::new(),
    };
    let key_code = match &event.logical_key {
        Key::Named(n) => match n {
            NamedKey::Backspace => 8,
            NamedKey::Tab => 9,
            NamedKey::Enter => 13,
            NamedKey::Shift => 16,
            NamedKey::Control => 17,
            NamedKey::Alt => 18,
            NamedKey::Escape => 27,
            NamedKey::Space => 32,
            NamedKey::PageUp => 33,
            NamedKey::PageDown => 34,
            NamedKey::End => 35,
            NamedKey::Home => 36,
            NamedKey::ArrowLeft => 37,
            NamedKey::ArrowUp => 38,
            NamedKey::ArrowRight => 39,
            NamedKey::ArrowDown => 40,
            NamedKey::Delete => 46,
            _ => 0,
        },
        // Letters and digits: their uppercase ASCII code, as browsers give.
        Key::Character(c) => c.chars().next().filter(char::is_ascii_alphanumeric).map_or(0, |ch| ch.to_ascii_uppercase() as u32),
        _ => 0,
    };
    (key, code, key_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_projection_maps_the_visible_player_and_letterbox() {
        let fit = gpu_view::ViewportFit::new([55.0, 56.0, 960.0, 540.0], 3440, 1440).unwrap();
        assert_eq!(fit.unproject(10.0, 10.0), (-1.0, -1.0));
        assert_eq!(fit.unproject(1720.0, 720.0), (535.0, 326.0));
        assert_eq!(fit.unproject(440.0, 0.0), (55.0, 56.0));
        assert!(gpu_view::ViewportFit::new([0.0; 4], 3440, 1440).is_none());
        let rect = [55.0, 56.0, 990.0, 557.0];
        assert!(!PlayerFrame::clipped(rect, [0.0, 0.0, 1.0, 1.0], 1100, 726));
        assert!(PlayerFrame::clipped(rect, [0.0, 0.0, 0.43, 0.51], 1100, 726));
        assert!(PlayerFrame::clipped([440.0, 0.0, 2560.0, 1440.0], [0.0, 0.0, 1.0, 1.0], 1100, 726));
    }

    #[test]
    fn gpu_cli_flag_is_parsed_and_stripped() {
        let args: Vec<String> = ["--gpu", "--no-chrome", "--screenshot", "https://example.com", "out.png"].into_iter().map(String::from).collect();
        assert!(gpu_screenshot_enabled(&args));
        assert!(no_chrome_enabled(&args));
        assert_eq!(strip_global_flags(args), vec!["--screenshot", "https://example.com", "out.png"]);
        let plain: Vec<String> = ["--screenshot", "https://example.com"].into_iter().map(String::from).collect();
        if std::env::var_os("SLOP_GPU_SCREENSHOT").is_none() {
            assert!(!gpu_screenshot_enabled(&plain));
        }
        if std::env::var_os("SLOP_NO_CHROME").is_none() {
            assert!(!no_chrome_enabled(&plain));
        }
    }

    #[test]
    fn astro_island_modules_are_fetched_up_front() {
        let dom = slop_html::parse(r#"<link rel=modulepreload href="/a.js"><astro-island component-url="/c.js" renderer-url="/r.js"></astro-island><astro-island component-url="/d.js" renderer-url="/r.js"></astro-island>"#);
        let base = Url::parse("https://example.com/").unwrap();
        let found: Vec<String> = collect_scripts(&dom, &base, true).preloads.iter().map(|u| u.path().to_string()).collect();
        assert_eq!(found, ["/a.js", "/c.js", "/r.js", "/d.js"]);
        assert_eq!(collect_scripts(&dom, &base, false).preloads.len(), 1);
    }

    #[test]
    fn moving_a_tab_shifts_the_ones_between() {
        // Tabs a b c d; move b (1) to 3: a c d b.
        let order = |from, to| {
            let mut v: Vec<usize> = (0..4).collect();
            let t = v.remove(from);
            v.insert(to, t);
            v
        };
        for (from, to) in [(1, 3), (3, 0), (2, 2), (0, 1)] {
            let after = order(from, to);
            for i in 0..4 {
                assert_eq!(after[moved_index(i, from, to)], i, "tab {i} after moving {from} to {to}");
            }
        }
    }

    /// The timeline tells when an animation starts and ends and when a
    /// transition ends, for the events scripts wait for.
    #[test]
    fn the_timeline_reports_animations_and_transitions_ending() {
        let html = "<style>@keyframes p { from { opacity: 0 } to { opacity: 1 } } #a { animation: p 200ms } #t { transition: opacity 200ms; opacity: 1 } #t.off { opacity: 0 }</style><div id=a>a</div><div id=t>t</div>";
        let mut page = Page::from_html(Url::parse("http://example.com/").unwrap(), html);
        let mut fonts = FontLibrary::new();
        *page.timeline.borrow_mut() = Some((Instant::now(), slop_style::Animations::new()));
        let events = |page: &Page| page.timeline.borrow_mut().as_mut().unwrap().1.take_events().into_iter().map(|e| format!("{} {}", e.kind, e.name)).collect::<Vec<_>>();
        page.render(&mut fonts, 800.0, 600.0, 1.0, None);
        assert_eq!(events(&page), ["animationstart p"]);
        let t = page.dom.composed_descendants(slop_html::Document::ROOT).find(|&n| page.dom.attribute(n, "id") == Some("t")).unwrap();
        page.dom.set_attribute(t, "class", "off");
        page.render(&mut fonts, 800.0, 600.0, 1.0, None);
        assert!(page.animating());
        assert_eq!(events(&page), ["transitionrun opacity", "transitionstart opacity"]);
        std::thread::sleep(Duration::from_millis(280));
        page.render(&mut fonts, 800.0, 600.0, 1.0, None);
        let mut ended = events(&page);
        ended.sort();
        assert_eq!(ended, ["animationend p", "transitionend opacity"]);
        page.render(&mut fonts, 800.0, 600.0, 1.0, None);
        assert!(events(&page).is_empty());
    }

    /// An animation below the fold does not keep the window restyling:
    /// only one in view (or inside an element in view) does.
    #[test]
    fn animations_out_of_view_need_no_frames() {
        let html = "<style>@keyframes p { from { opacity: 0 } to { opacity: 1 } } .a { animation: p 1s infinite; height: 50px } body { margin: 0 }</style><div style='height: 2000px'></div><div class=a><span class=a>x</span></div>";
        let page = Page::from_html(Url::parse("http://example.com/").unwrap(), html);
        *page.timeline.borrow_mut() = Some((Instant::now(), slop_style::Animations::new()));
        let layout = page.render(&mut FontLibrary::new(), 800.0, 600.0, 1.0, None);
        assert!(page.animating());
        assert!(!page.animating_in_view(&layout, 0.0, 600.0));
        assert!(page.animating_in_view(&layout, 1700.0, 2300.0));
    }

    /// What the browser cannot show, and what the server says to save,
    /// comes back as a file to save, named as the server or the address says.
    #[test]
    fn files_are_downloaded_not_shown() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                let (status, headers, body): (&str, &str, &[u8]) = match path.as_str() {
                    "/files/paket.zip" => ("200 OK", "content-type: application/zip\r\n", b"PK\x03\x04zip"),
                    "/export" => ("200 OK", "content-type: text/csv\r\ncontent-disposition: attachment; filename=\"tabell.csv\"\r\n", b"a,b\n1,2\n"),
                    "/broken.png" => ("200 OK", "content-type: image/png\r\n", b"not a picture"),
                    "/gone.zip" => ("404 Not Found", "content-type: application/zip\r\n", b"nope"),
                    _ => ("200 OK", "content-type: text/html\r\n", b"<title>sida</title>hej"),
                };
                let reply = format!("HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        let client = Arc::new(Client::new());
        let how = LoadOptions { post: None, reload: false, scripts: false, viewport: (200.0, 100.0), wait: Wait::None, frames: false, window: true, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let get = |path: &str| load(&client, &Url::parse(&format!("http://127.0.0.1:{port}{path}")).unwrap(), how.clone()).unwrap().download;
        assert_eq!(get("/files/paket.zip"), Some(("paket.zip".to_string(), b"PK\x03\x04zip".to_vec())));
        assert_eq!(get("/export").map(|d| d.0), Some("tabell.csv".to_string()));
        assert_eq!(get("/broken.png").map(|d| d.0), Some("broken.png".to_string()));
        assert_eq!(get("/gone.zip"), None, "an error answer is not saved as the file");
        assert_eq!(get("/"), None);
        // The steps of the load, for the timing chart (F9).
        let page = load(&client, &Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap(), how.clone()).unwrap();
        let names: Vec<_> = page.phases.iter().map(|p| p.0).collect();
        assert_eq!(names, ["Dokument (nätverk)", "HTML-tolkning", "Stilmallar"]);
        let info = LoadInfo { phases: page.phases, shown_after: Some(Duration::from_secs(1)), layout: Some(Duration::from_millis(20)), paint: Some(Duration::from_millis(5)), images: (1, 2), images_done: Some(Duration::from_millis(1500)), ..LoadInfo::default() };
        let (title, rows) = timing_rows(&info);
        assert_eq!(title, "Laddtider – visad efter 1000 ms, klar efter 1025 ms (F9)");
        let labels: Vec<_> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(&labels[3..], ["Till fönstret", "Stil och layout", "Målning", "Bilder 1/2"]);
        assert_eq!((rows[4].start, rows[6].start, rows[6].ms), (1000.0, 1000.0, 500.0));
    }

    /// F5 asks the server about the page again but takes its fresh style
    /// sheets from the cache; Ctrl+F5 fetches everything again.
    #[test]
    fn reloads_keep_fresh_subresources() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(path.clone());
                let (headers, body) = match path.as_str() {
                    "/a.css" => ("content-type: text/css\r\ncache-control: max-age=3600\r\n", "p { color: red }"),
                    _ => ("content-type: text/html\r\ncache-control: max-age=3600\r\n", "<title>sida</title><link rel=stylesheet href=a.css><p>hej"),
                };
                let reply = format!("HTTP/1.1 200 OK\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let client = Arc::new(Client::new());
        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let how = |reload, hard| LoadOptions { post: None, reload, scripts: false, viewport: (200.0, 100.0), wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard };
        for (reload, hard) in [(false, false), (false, false), (true, false), (true, true)] {
            load(&client, &url, how(reload, hard)).unwrap();
        }
        // Loaded, from the cache, the page again (F5), and everything (Ctrl+F5).
        assert_eq!(seen.lock().unwrap().join(" "), "/ /a.css / / /a.css");
    }

    /// The settings page is a form that sends itself back as about:settings?…,
    /// which the settings take as they are.
    #[test]
    fn the_settings_form_sends_what_it_shows() {
        let mut s = settings::Settings::default();
        s.search = settings::Search::Bing;
        s.zoom = 125;
        s.ctrl_tab_mru = true;
        s.https_only = true;
        let page = settings_page(&s);
        let dom = &page.dom;
        let form = dom.find_element("form").unwrap();
        let sent = forms::submission(dom, &page.base, &page.url, form, None).unwrap();
        assert!(sent.post.is_none());
        assert_eq!(sent.url.scheme(), "about");
        assert_eq!(sent.url.path(), "settings");
        let query = sent.url.query().unwrap().to_string();
        assert!(query.contains("search=bing") && query.contains("zoom=125") && query.contains("startup=restore") && query.contains("ctrl_tab_mru=on") && query.contains("https_only=on"), "{query}");
        let mut again = settings::Settings::default();
        again.apply_form(&query);
        assert_eq!(again, s);
        // The downloads page's buttons are addresses on the page itself.
        let mut list = downloads::Downloads::default();
        let id = list.start("https://a.se/x.zip", "x.zip");
        list.finish(id, Ok((std::env::temp_dir(), 3)));
        let page = downloads_page(&list);
        let links: Vec<&str> = page.dom.descendants(slop_html::Document::ROOT).filter_map(|n| page.dom.attribute(n, "href")).collect();
        assert!(links.contains(&format!("about:downloads?show={id}").as_str()), "{links:?}");

        // The passwords page masks secrets by default, reveals only the selected row,
        // and exposes action links targeting about:passwords.
        let mut store = passwords::PasswordStore::default();
        store.save_credential("https://bank.example", "alice@bank.example", "TopSecret#99");
        let theme = theme::Theme::for_mode(settings::ThemeMode::Light);
        let masked = pages::passwords_page(&store, true, "", None, None, &theme);
        let masked_html = bugreport::dom_markup(&masked.dom);
        assert!(masked_html.contains("https://bank.example"));
        assert!(masked_html.contains("alice@bank.example"));
        assert!(masked_html.contains("••••••••"));
        assert!(!masked_html.contains("TopSecret#99"), "password must stay masked by default");
        let masked_links: Vec<&str> = masked.dom.descendants(slop_html::Document::ROOT).filter_map(|n| masked.dom.attribute(n, "href")).collect();
        assert!(masked_links.contains(&"about:passwords?reveal=0"), "{masked_links:?}");
        assert!(masked_links.contains(&"about:passwords?remove=0"), "{masked_links:?}");
        assert!(masked_links.contains(&"about:passwords?enabled=off"), "{masked_links:?}");
        let revealed = pages::passwords_page(&store, true, "", Some(0), None, &theme);
        assert!(bugreport::dom_markup(&revealed.dom).contains("TopSecret#99"));
        let disabled = pages::passwords_page(&store, false, "", None, None, &theme);
        let disabled_html = bugreport::dom_markup(&disabled.dom);
        assert!(disabled_html.contains("avstängd"));
        assert!(disabled_html.contains("about:passwords?enabled=on"));
        let mut s_off = settings::Settings::default();
        s_off.password_manager = false;
        let settings_off_html = bugreport::dom_markup(&pages::settings_page(&s_off, None, &theme).dom);
        assert!(settings_off_html.contains("name=\"password_manager\""));
        assert!(settings_off_html.contains("Bitwarden"));

        // The bookmarks page exposes one-click Netscape HTML import/export links,
        // per-item delete links, dated folder sections (Ctrl+Shift+D) with
        // open-all/remove-folder actions, query filtering, and one-shot notice banners.
        let mut bm = profile::Bookmarks::default();
        bm.add("https://rust-lang.org/", "Rust Language");
        bm.add("https://docs.rs/", "Docs.rs");
        let snap = bm
            .bookmark_tabs_in_dated_folder_at(
                &[
                    ("https://example.com/a".into(), "Tab Alpha".into()),
                    ("https://example.com/b".into(), "Tab Beta".into()),
                ],
                1_797_595_200,
            )
            .unwrap();
        assert_eq!(snap.folder, "Flikar 2026-12-18");
        let mut bm_index = page_index::PageIndex::default();
        bm_index.record_at(
            "https://rust-lang.org/",
            "Rust Language",
            "Fearless concurrency and zero-cost abstractions in systems programming.",
            1_797_595_200,
        );
        bm.set_tags("https://rust-lang.org/", "", "systems, #lang");
        let bm_page = pages::bookmarks_page(&bm, &bm_index, "", Some("Importerade 2 bokmärken."), &theme);
        let bm_html = bugreport::dom_markup(&bm_page.dom);
        assert!(bm_html.contains("Rust Language") && bm_html.contains("Docs.rs"));
        assert!(bm_html.contains("Flikar 2026-12-18") && bm_html.contains("Tab Alpha") && bm_html.contains("Tab Beta"));
        assert!(bm_html.contains("Importerade 2 bokmärken."));
        assert!(bm_html.contains("#systems") && bm_html.contains("#lang"), "{bm_html}");
        let bm_links: Vec<&str> = bm_page.dom.descendants(slop_html::Document::ROOT).filter_map(|n| bm_page.dom.attribute(n, "href")).collect();
        assert!(bm_links.contains(&"about:bookmarks?import=1"), "{bm_links:?}");
        assert!(bm_links.contains(&"about:bookmarks?export=1"), "{bm_links:?}");
        assert!(bm_links.contains(&"about:bookmarks?tag=systems"), "{bm_links:?}");
        assert!(bm_links.iter().any(|l| l.starts_with("about:bookmarks?remove=")), "{bm_links:?}");
        assert!(bm_links.iter().any(|l| l.starts_with("about:bookmarks?open_folder=")), "{bm_links:?}");
        assert!(bm_links.iter().any(|l| l.starts_with("about:bookmarks?remove_folder=")), "{bm_links:?}");
        let bm_filtered = pages::bookmarks_page(&bm, &bm_index, "rust", None, &theme);
        let bm_filtered_html = bugreport::dom_markup(&bm_filtered.dom);
        assert!(bm_filtered_html.contains("Rust Language") && !bm_filtered_html.contains("Docs.rs"));
        let bm_tag_filtered = pages::bookmarks_page(&bm, &bm_index, "#systems", None, &theme);
        let bm_tag_html = bugreport::dom_markup(&bm_tag_filtered.dom);
        assert!(bm_tag_html.contains("Rust Language") && !bm_tag_html.contains("Docs.rs"));
        let bm_body_filtered = pages::bookmarks_page(&bm, &bm_index, "\"zero-cost abstractions\"", None, &theme);
        let bm_body_html = bugreport::dom_markup(&bm_body_filtered.dom);
        assert!(bm_body_html.contains("Rust Language") && bm_body_html.contains("<mark>zero-cost abstractions</mark>"));
        let bm_folder_filtered = pages::bookmarks_page(&bm, &bm_index, "2026-12-18", None, &theme);
        let bm_folder_html = bugreport::dom_markup(&bm_folder_filtered.dom);
        assert!(bm_folder_html.contains("Tab Alpha") && !bm_folder_html.contains("Docs.rs"));

        // Local full-text search page (`about:search`) finds indexed phrases & tags.
        let mut visits = profile::History::default();
        visits.record("https://rust-lang.org/", "Rust Language");
        let search_pg = pages::search_page(&bm_index, &bm, &visits, "\"fearless concurrency\"", true, &theme);
        let search_html = bugreport::dom_markup(&search_pg.dom);
        assert!(search_html.contains("Rust Language") && search_html.contains("#systems"));
        assert!(search_html.contains("<mark>Fearless concurrency</mark>"), "{search_html}");

        // History page also matches indexed body text and displays a highlighted snippet.
        let hist_pg = pages::history_page(&visits, &bm_index, "zero-cost", &theme);
        let hist_html = bugreport::dom_markup(&hist_pg.dom);
        assert!(hist_html.contains("Rust Language") && hist_html.contains("<mark>zero-cost</mark>"), "{hist_html}");
    }

    #[test]
    fn a_certificate_error_leads_back_to_safety() {
        let url = Url::parse("https://expired.example/").unwrap();
        let back = Url::parse("https://example.com/").unwrap();
        let page = error_page(url.clone(), "TLS error: invalid peer certificate: certificate expired", Some(&back));
        let links: Vec<&str> = page.dom.descendants(slop_html::Document::ROOT).filter_map(|n| page.dom.attribute(n, "href")).collect();
        assert_eq!(page.title.as_deref(), Some("Anslutningen är inte säker"));
        assert_eq!(links, ["https://example.com/"], "the only way on is back, not into the site");
        let page = error_page(url, "connection refused", None);
        let links: Vec<&str> = page.dom.descendants(slop_html::Document::ROOT).filter_map(|n| page.dom.attribute(n, "href")).collect();
        assert_eq!(links, ["https://expired.example/"], "other errors offer to try again");
    }

    #[test]
    fn https_only_interstitial_renders_safe_back_and_one_time_proceed() {
        let mut st = https_only::TabState::default();
        let http = Url::parse("http://user:secret@legacy.example/path?a=1").unwrap();
        let prev = Url::parse("https://safe.example/home").unwrap();
        let theme = theme::Theme::for_mode(settings::ThemeMode::Dark);
        let page = {
            let pending = st.open_interstitial(
                http,
                https_only::WarnReason::UpgradeFailed("connection refused".into()),
                None,
                Some(&prev),
            );
            pages::https_only_page(pending, &theme)
        };
        assert_eq!(page.url.to_string(), HTTPS_ONLY);
        assert_eq!(page.title.as_deref(), Some("HTTPS-Only-läge: anslutningen är inte krypterad"));
        let markup = bugreport::dom_markup(&page.dom);
        assert!(markup.contains("legacy.example"), "{markup}");
        assert!(markup.contains("connection refused"), "{markup}");
        assert!(!markup.contains("user:secret"), "userinfo must be stripped from interstitial URL display");
        let links: Vec<&str> = page
            .dom
            .descendants(slop_html::Document::ROOT)
            .filter_map(|n| page.dom.attribute(n, "href"))
            .collect();
        let expected_proceed = format!("{HTTPS_ONLY}?proceed={}", st.active_interstitial().unwrap().token);
        assert!(links.contains(&"https://safe.example/home"), "{links:?}");
        assert!(links.contains(&expected_proceed.as_str()), "{links:?}");
        assert!(links.contains(&SETTINGS), "{links:?}");
    }

    #[test]
    fn address_bar_input() {
        let u = |s: &str| parse_user_url(s).unwrap().to_string();
        assert_eq!(u("example.com"), "https://example.com/");
        assert_eq!(u("localhost:8000/x"), "http://localhost:8000/x");
        assert_eq!(u("localhost"), "http://localhost/");
        assert_eq!(u("app.localhost:3000"), "http://app.localhost:3000/");
        assert_eq!(u("192.168.0.1/admin"), "http://192.168.0.1/admin");
        assert_eq!(u("[::1]:8080"), "http://[::1]:8080/");
        assert_eq!(u("sv.wikipedia.org:443/wiki"), "https://sv.wikipedia.org/wiki");
        assert_eq!(u("http://a.b/"), "http://a.b/");
        assert_eq!(u("bananflugor"), "https://html.duckduckgo.com/html/?q=bananflugor");
        assert_eq!(u("få bort flugor"), "https://html.duckduckgo.com/html/?q=f%C3%A5+bort+flugor");
        // Search !bangs (prefix, suffix, bare, case-insensitive) and explicit URL immunity.
        assert_eq!(u("!w rust"), "https://en.wikipedia.org/w/index.php?search=rust");
        assert_eq!(u("!yt lo-fi"), "https://www.youtube.com/results?search_query=lo-fi");
        assert_eq!(u("!gh slopbrowse"), "https://github.com/search?q=slopbrowse");
        assert_eq!(u("!r rustlang"), "https://www.reddit.com/search/?q=rustlang");
        assert_eq!(u("!ddg privacy"), "https://html.duckduckgo.com/html/?q=privacy");
        assert_eq!(u("!mdn flexbox"), "https://developer.mozilla.org/en-US/search?q=flexbox");
        assert_eq!(u("rust borrow checker !w"), "https://en.wikipedia.org/w/index.php?search=rust+borrow+checker");
        assert_eq!(u("!gh"), "https://github.com/");
        assert_eq!(u("!unknown foo"), "https://html.duckduckgo.com/html/?q=%21unknown+foo");
        assert_eq!(u("data:text/plain,hello !w"), "data:text/plain,hello !w");
        assert_eq!(u("https://example.com/#!w"), "https://example.com/#!w");
    }

    #[test]
    fn shown_pages_animate() {
        let url = Url::parse("about:blank").unwrap();
        let page = Page::from_html(url, "<style>@keyframes f { from { opacity: 0 } } p { animation: f 10s linear }</style><p id=p>x</p>");
        let env = MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
        let p = page.dom.descendants(slop_html::Document::ROOT).find(|&n| page.dom.attribute(n, "id") == Some("p")).unwrap();
        let styler = slop_style::Styler::new(&page.dom, &page.sheets, &env);
        // Off-screen renders have no timeline: the animation is long over.
        assert_eq!(page.style(&styler, &HashMap::new())[p].as_ref().unwrap().opacity, 1.0);
        assert!(!page.animating());
        // In the window it starts from its first frame and asks for more.
        *page.timeline.borrow_mut() = Some((Instant::now(), slop_style::Animations::new()));
        assert!(page.style(&styler, &HashMap::new())[p].as_ref().unwrap().opacity < 0.5);
        assert!(page.animating());
    }

    #[test]
    fn picture_sources_and_srcset() {
        let dom = slop_html::parse(
            "<picture><source type=image/webp srcset=w.webp><img id=w></picture><picture><source type=image/x-unknown srcset=u.img><source media='(max-width: 600px)' srcset=small.jpg>
             <source srcset='m.jpg 400w, l.jpg 900w, xl.jpg 1800w'><img id=p src='data:image/gif;base64,R0lGOD'></picture>
             <img id=s srcset='a.png 1x, b.png 2x' src=fallback.png><img id=l src='data:image/gif;base64,x' data-src=lazy.jpg>",
        );
        let id = |want: &str| dom.descendants(slop_html::Document::ROOT).find(|&n| dom.attribute(n, "id") == Some(want)).unwrap();
        assert_eq!(image_source(&dom, id("p")).as_deref(), Some("l.jpg"));
        assert_eq!(image_source(&dom, id("w")).as_deref(), Some("w.webp"));
        let formats = slop_html::parse("<picture><source type=image/jxl srcset=j.jxl><img id=j src=f.jpg></picture><picture><source type=image/avif srcset=a.avif><img id=a src=f.jpg></picture>");
        let fid = |want: &str| formats.descendants(slop_html::Document::ROOT).find(|&n| formats.attribute(n, "id") == Some(want)).unwrap();
        assert_eq!(image_source(&formats, fid("j")).as_deref(), Some("j.jxl"));
        assert_eq!(image_source(&formats, fid("a")).as_deref(), Some("a.avif"));
        assert_eq!(pick_srcset("data:image/gif;base64,R0lGOD 2x, small.png 1x"), Some("small.png"));
        assert_eq!(pick_srcset("data:image/gif;base64,R0lGOD"), Some("data:image/gif;base64,R0lGOD"));
        assert_eq!(pick_srcset("a.png 400w,b.png 900w"), Some("b.png"));
        assert_eq!(pick_srcset("only.png,"), Some("only.png"));
        assert_eq!(image_source(&dom, id("s")).as_deref(), Some("a.png"));
        assert_eq!(image_source(&dom, id("l")).as_deref(), Some("lazy.jpg"));
    }

    /// An `<img>` inside a shadow root (a web component's logo, say) is
    /// rendered, so it has to be among the images that get fetched.
    #[test]
    fn images_in_shadow_trees_are_fetched() {
        let mut dom = slop_html::parse("<img id=a src=a.png><x-header><template shadowrootmode=open><span><img id=b src=logo.svg></span></template></x-header><video id=v poster=p.jpg></video>");
        dom.attach_declarative_shadow_roots();
        let found: Vec<String> = image_elements(&dom).filter_map(|n| dom.attribute(n, "id").map(str::to_string)).collect();
        assert_eq!(found, ["a", "b", "v"]);
    }

    #[test]
    fn icon_sprite_sheets_are_fetched_once() {
        let dom = slop_html::parse("<svg><use id=a href='/i.svg#play'/><use id=b xlink:href='/i.svg#stop'/><use id=c href='#local'/><use id=d href='/j.svg#x'/></svg>");
        let id = |s: &str| dom.descendants(slop_html::Document::ROOT).find(|&n| dom.attribute(n, "id") == Some(s)).unwrap();
        assert_eq!(external_use(&dom, id("b")), Some("/i.svg"));
        assert_eq!(external_use(&dom, id("c")), None);
        let base = Url::parse("https://example.test/").unwrap();
        let fetched: Vec<(slop_html::NodeId, String)> = images_to_fetch(&dom, &base, &mut HashMap::new()).into_iter().map(|(n, u)| (n, u.to_string())).collect();
        assert_eq!(fetched, [(id("a"), "https://example.test/i.svg".to_string()), (id("d"), "https://example.test/j.svg".to_string())]);
    }

    /// The window shows a page before its pictures: they are listed for the
    /// background loader, and asked for once.
    #[test]
    fn pictures_can_be_left_for_later() {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let url = Url::parse(&format!("data:text/html,<img id=a src='data:image/png;base64,{png}'><img id=b src='data:image/png;base64,{png}'><script>1</script>")).unwrap();
        let client = Arc::new(Client::new());
        let how = |window| LoadOptions { post: None, reload: false, scripts: true, viewport: (200.0, 100.0), wait: Wait::None, frames: false, window, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let now = load(&client, &url, how(false)).unwrap();
        assert_eq!(now.page.images.len(), 2);
        assert!(now.pending_images.is_empty());
        let mut later = load(&client, &url, how(true)).unwrap();
        assert!(later.page.images.is_empty());
        assert_eq!(later.pending_images.len(), 2);
        // Known sources are not asked for again.
        assert!(images_to_fetch(&later.page.dom, &later.page.base, &mut later.image_sources).is_empty());
    }

    /// A page with text to read is previewed as the server sent it, before
    /// its scripts run; an empty shell is not.
    #[test]
    fn pages_with_text_are_previewed_before_their_scripts_run() {
        let client = Arc::new(Client::new());
        let previewed = |html: &str| {
            let url = Url::parse(&format!("data:text/html,{html}")).unwrap();
            let seen: Arc<Mutex<Vec<String>>> = Arc::default();
            let into = seen.clone();
            let preview: PreviewFn = Arc::new(move |page, _, _| into.lock().unwrap().push(page.dom.find_element("p").map(|p| page.dom.text_content(p)).unwrap_or_default()));
            let how = LoadOptions { post: None, reload: false, scripts: true, viewport: (200.0, 100.0), wait: Wait::None, frames: false, window: true, progress: None, preview: Some(preview), video_threads: false, initiator: None, frame: false, hard: false };
            let loaded = load(&client, &url, how).unwrap();
            let after = loaded.page.dom.find_element("p").map(|p| loaded.page.dom.text_content(p)).unwrap_or_default();
            let seen = seen.lock().unwrap().clone();
            (seen, after)
        };
        let text = "x".repeat(500);
        let (seen, after) = previewed(&format!("<p>{text}</p><script>document.querySelector('p').textContent += 'done'</script>"));
        assert_eq!((seen, after), (vec![text.clone()], text + "done"));
        let (seen, after) = previewed("<p></p><script>document.querySelector('p').textContent = 'built'</script>");
        assert_eq!((seen.len(), after.as_str()), (0, "built"));
    }

    #[test]
    fn head_inline_scripts_run_before_preview() {
        let client = Arc::new(Client::new());
        let text = "x".repeat(500);
        let html = format!(
            "<html class='client-nojs'><head><script>document.documentElement.className = 'client-js';</script></head><body><p>{text}</p><script>document.querySelector('p').textContent += 'done';</script></body></html>"
        );
        let url = Url::parse(&format!("data:text/html,{html}")).unwrap();
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let into = seen.clone();
        let preview: PreviewFn = Arc::new(move |page, _, _| {
            let cls = page.dom.document_element().and_then(|h| page.dom.attribute(h, "class")).unwrap_or("").to_string();
            let p = page.dom.find_element("p").map(|p| page.dom.text_content(p)).unwrap_or_default();
            into.lock().unwrap().push((cls, p));
        });
        let how = LoadOptions { post: None, reload: false, scripts: true, viewport: (200.0, 100.0), wait: Wait::None, frames: false, window: true, progress: None, preview: Some(preview), video_threads: false, initiator: None, frame: false, hard: false };
        let loaded = load(&client, &url, how).unwrap();
        let after = loaded.page.dom.find_element("p").map(|p| loaded.page.dom.text_content(p)).unwrap_or_default();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen, vec![("client-js".to_string(), text.clone())]);
        assert_eq!(after, text + "done");
    }

    /// Markup from the code review that panicked or asked for gigabytes:
    /// a non-ASCII property after `border`, an SVG transform argument that
    /// is not a number, four billion columns, and a table of 1000-column
    /// cells with collapsed borders.
    #[test]
    fn hostile_markup_lays_out() {
        let wide = "<td colspan=1000></td>".repeat(50);
        let rows = format!("<tr>{wide}</tr>").repeat(200);
        let html = format!("<div style='borderé:0; column-count: 4000000000'>a b c</div>\
            <svg width=10 height=10><rect transform='translate(1-2 x)' width=5 height=5/></svg>\
            <table style='border-collapse: collapse'>{rows}</table>");
        let page = Page::from_html(Url::parse("https://example.test/").unwrap(), &html);
        let mut fonts = FontLibrary::new();
        let layout = page.render(&mut fonts, 400.0, 300.0, 1.0, None);
        assert!(!layout.boxes.is_empty());
    }

    #[test]
    fn canvas_bitmaps_are_laid_out_and_painted() {
        let html = "<body style='margin:0'><canvas id=c width=50 height=20 style='display:block'></canvas><canvas id=d width=30 height=10></canvas>\
            <script>const x = document.getElementById('c').getContext('2d'); x.fillStyle = 'blue'; x.fillRect(0, 0, 25, 20)</script>";
        let url = Url::parse(&format!("data:text/html,{html}")).unwrap();
        let how = LoadOptions { post: None, reload: false, scripts: true, viewport: (200.0, 100.0), wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let page = load(&Arc::new(Client::new()), &url, how).unwrap().page;
        let canvas_node = page.dom.find_element("canvas").unwrap();
        assert_eq!(page.images.get(&canvas_node).map(|p| (p.image.width, p.image.height)), Some((50, 20)));
        let mut fonts = FontLibrary::new();
        let layout = page.render(&mut fonts, 200.0, 100.0, 1.0, None);
        // The undrawn canvas keeps its attribute size, and stays clear.
        let boxes: Vec<_> = layout.boxes.iter().filter(|b| page.dom.element(b.node).is_some_and(|e| e.is_html("canvas"))).map(|b| (b.w, b.h)).collect();
        assert!(boxes.contains(&(50.0, 20.0)) && boxes.contains(&(30.0, 10.0)), "{boxes:?}");
        let mut canvas = Canvas::new(200, 100 + view::TOOLBAR_HEIGHT as usize);
        let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
        view::paint_page(&mut canvas, &mut fonts, &layout, &pictures, &mut view::ScaledImages::default(), 0.0, 1.0);
        let at = |x: usize, y: usize| canvas.pixels[(y + view::TOOLBAR_HEIGHT as usize) * 200 + x] & 0xffffff;
        assert_eq!(at(10, 10), 0x0000ff);
        // The bitmap's clear half shows the page behind it.
        assert_eq!(at(40, 10), 0xffffff);
        assert_eq!(at(5, 25), 0xffffff);
    }

    #[test]
    fn a_new_video_frame_repaints_only_its_rectangle_and_what_covers_it() {
        // A picture of a node (as a video frame is) with a box and text over
        // part of it, and text beside it.
        let html = "<body style='margin:0'><p style='margin:0'>before</p><div style='position:relative'>\
            <canvas width=80 height=40 style='display:block'></canvas>\
            <div style='position:absolute;left:10px;top:10px;width:20px;height:20px;background:lime'>x</div></div><p>after</p>\
            <script>const x = document.querySelector('canvas').getContext('2d'); x.fillStyle = 'blue'; x.fillRect(0, 0, 80, 40)</script>";
        let url = Url::parse(&format!("data:text/html,{html}")).unwrap();
        let how = LoadOptions { post: None, reload: false, scripts: true, viewport: (200.0, 120.0), wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let mut page = load(&Arc::new(Client::new()), &url, how).unwrap().page;
        let node = page.dom.find_element("canvas").unwrap();
        let mut fonts = FontLibrary::new();
        let layout = page.render(&mut fonts, 200.0, 120.0, 1.0, None);
        let paint = |canvas: &mut Canvas, fonts: &mut FontLibrary, page: &Page, scaled: &mut view::ScaledImages| {
            let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
            view::paint_page(canvas, fonts, &layout, &pictures, scaled, 0.0, 1.0);
        };
        let height = 120 + view::TOOLBAR_HEIGHT as usize;
        let mut canvas = Canvas::new(200, height);
        let mut scaled = view::ScaledImages::default();
        canvas.clear(0xffffff);
        paint(&mut canvas, &mut fonts, &page, &mut scaled);
        let rect = scaled.placed(node).expect("the picture showed");
        assert_eq!((rect.2, rect.3), (80, 40));
        // The next frame: red. Repaint only where the picture shows.
        let red = slop_image::Image { width: 80, height: 40, rgba: [255, 0, 0, 255].repeat(80 * 40) };
        page.images.insert(node, Picture::from_image(red));
        scaled.forget_node(node);
        canvas.set_limit(Some(rect));
        canvas.fill_rect(rect.0, rect.1, rect.2, rect.3, 0xffffff);
        paint(&mut canvas, &mut fonts, &page, &mut scaled);
        canvas.set_limit(None);
        // The same as painting everything again.
        let mut whole = Canvas::new(200, height);
        whole.clear(0xffffff);
        paint(&mut whole, &mut fonts, &page, &mut view::ScaledImages::default());
        assert!(canvas.pixels == whole.pixels, "a partial repaint differs from a whole one");
        let at = |x: i32, y: i32| canvas.pixels[(rect.1 + y) as usize * 200 + (rect.0 + x) as usize] & 0xffffff;
        assert_eq!(at(60, 30), 0xff0000, "the new frame shows");
        assert_eq!(at(27, 27), 0x00ff00, "the box over it stays over it");
    }

    #[test]
    fn masked_boxes_show_their_colour_through_the_mask() {
        // A red 40x40 box masked by a 20x20 SVG circle in its centre.
        let html = "<style>body{margin:0} #m{width:40px;height:40px;background-color:#ff0000;\
            -webkit-mask:url(\"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='20' height='20'%3E%3Ccircle cx='10' cy='10' r='10'/%3E%3C/svg%3E\") no-repeat center / 20px 20px}</style><div id=m></div>";
        let url = Url::parse(&format!("data:text/html,{}", html.replace('%', "%25").replace('#', "%23"))).unwrap();
        let how = LoadOptions { post: None, reload: false, scripts: false, viewport: (100.0, 100.0), wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let page = load(&Arc::new(Client::new()), &url, how).unwrap().page;
        assert_eq!(page.backgrounds.len(), 1, "the mask image is fetched");
        let mut fonts = FontLibrary::new();
        let layout = page.render(&mut fonts, 100.0, 100.0, 1.0, None);
        let mut canvas = Canvas::new(100, 100 + view::TOOLBAR_HEIGHT as usize);
        view::paint_page(&mut canvas, &mut fonts, &layout, &page.pictures(), &mut view::ScaledImages::default(), 0.0, 1.0);
        let at = |x: usize, y: usize| canvas.pixels[(y + view::TOOLBAR_HEIGHT as usize) * 100 + x] & 0xffffff;
        // Red in the circle, white outside it (the box's corners and edges).
        assert_eq!(at(20, 20), 0xff0000);
        assert_eq!(at(15, 25), 0xff0000);
        assert_eq!(at(2, 2), 0xffffff);
        assert_eq!(at(20, 5), 0xffffff);
        assert_eq!(at(11, 11), 0xffffff);
        assert_eq!(at(50, 20), 0xffffff);
    }

    #[test]
    fn style_sheets_notice_what_scripts_change() {
        // A live page's sheets are worked out again when its <style> and
        // <link> elements change, and kept when they do not.
        let mut dom = slop_html::parse("<style>p { color: red }</style><p>x</p>");
        let base = Url::parse("https://example.test/").unwrap();
        let (client, options) = (Client::new(), RequestOptions::default());
        let first = style_sheets(&client, &dom, &base, &options, None);
        assert!(first.new);
        let same = style_sheets(&client, &dom, &base, &options, Some(first));
        assert!(!same.new);
        let head = dom.find_element("head").unwrap();
        let style = dom.create_element("style");
        let css = dom.create_text("p { color: blue }");
        dom.append_child(style, css);
        dom.append_child(head, style);
        let changed = style_sheets(&client, &dom, &base, &options, Some(same));
        assert!(changed.new);
        assert_eq!(changed.sheets.len(), 2);
    }

    #[test]
    fn sheet_refresher_does_not_hide_new_sheets_from_ui() {
        // When a script injects a <style> and immediately reads a computed
        // style in the same turn, `sheet_refresher` updates the shared
        // `known` cache for the script host. The UI's snapshot loop must
        // still see `new: true` on its next `style_sheets` call so the new
        // sheet is actually delivered for painting.
        let mut dom = slop_html::parse("<style>p { color: red }</style><p>x</p>");
        let base = Url::parse("https://example.test/").unwrap();
        let client = Arc::new(Client::new());
        let options = RequestOptions::default();
        let first = style_sheets(&client, &dom, &base, &options, None);
        let known = Rc::new(RefCell::new(Some(first)));
        let mut refresher = sheet_refresher(client.clone(), base.clone(), options.clone(), known.clone());

        let head = dom.find_element("head").unwrap();
        let style = dom.create_element("style");
        let css = dom.create_text(".widget { float: right; max-width: 338px }");
        dom.append_child(style, css);
        dom.append_child(head, style);

        // Mid-turn script host refresh sees the new sheet once, and not again on a no-op refresh.
        let mid_turn = refresher(&dom);
        assert_eq!(mid_turn.as_ref().map(Vec::len), Some(2));
        assert!(refresher(&dom).is_none());

        // End-of-turn UI snapshot still receives `new: true` with both sheets.
        let delivered = style_sheets(&client, &dom, &base, &options, known.borrow_mut().take());
        assert!(delivered.new);
        assert_eq!(delivered.sheets.len(), 2);
        *known.borrow_mut() = Some(delivered);

        // Once delivered, a subsequent unchanged snapshot sees `new: false`.
        let steady = style_sheets(&client, &dom, &base, &options, known.borrow_mut().take());
        assert!(!steady.new);
    }

    /// A linked sheet already in is not fetched again when scripts add
    /// another one, nor once per shadow tree that links it.
    #[test]
    fn style_sheets_fetch_each_file_once() {
        let dir = std::env::temp_dir().join(format!("slop-sheets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let css = dir.join("a.css");
        std::fs::write(&css, "p { color: red }").unwrap();
        let base = Url::parse(&format!("file:///{}/", dir.to_string_lossy().replace('\\', "/").trim_start_matches('/'))).unwrap();
        let mut dom = slop_html::parse("<link rel=stylesheet href=a.css><x-a><template shadowrootmode=open><link rel=stylesheet href=a.css><p>x</p></template></x-a>");
        dom.attach_declarative_shadow_roots();
        let (client, options) = (Client::new(), RequestOptions::default());
        let first = style_sheets(&client, &dom, &base, &options, None);
        assert_eq!(first.sheets.len(), 2);
        assert!(first.sheets[0].scope.is_none() && first.sheets[1].scope.is_some());
        // The file changes; a script adds a <style>. The link is the one already in.
        std::fs::write(&css, "p { color: blue }").unwrap();
        let head = dom.find_element("head").unwrap();
        let style = dom.create_element("style");
        let text = dom.create_text("p { margin: 0 }");
        dom.append_child(style, text);
        dom.append_child(head, style);
        let changed = style_sheets(&client, &dom, &base, &options, Some(first));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(changed.sheets.len(), 3);
        assert_eq!(changed.counts, [1, 1, 1]);
        let colors: Vec<bool> = changed.sheets.iter().map(|s| format!("{:?}", s.sheet).contains("red")).collect();
        assert_eq!(colors, [true, false, true]);
    }

    /// A file `@import`ed by several sheets is fetched once and cascades
    /// where each import is; sheets importing each other (a cycle) leave
    /// the import back out, and a sheet scripts add later finds its
    /// imports fetched already.
    #[test]
    fn style_sheets_fetch_each_import_once() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                    log.lock().unwrap().push(path.clone());
                    let body = match path.as_str() {
                        "/a.css" => "@import 'shared.css'; a { color: red }",
                        "/b.css" => "@import url(shared.css); b { color: red }",
                        "/c.css" => "@import \"shared.css\"; c { color: red }",
                        "/d.css" => "@import 'shared.css'; d { color: red }",
                        "/shared.css" => "@import 'deep.css'; s { color: red }",
                        "/deep.css" => "q { color: red }",
                        "/x.css" => "@import 'y.css'; x { color: red }",
                        "/y.css" => "@import 'x.css'; y { color: red }",
                        _ => "",
                    };
                    // Slow enough that the sheets are fetched side by side.
                    std::thread::sleep(Duration::from_millis(50));
                    let reply = format!("HTTP/1.1 200 OK\r\ncontent-type: text/css\r\ncache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                    let _ = stream.write_all(reply.as_bytes());
                });
            }
        });
        let base = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let mut dom = slop_html::parse("<link rel=stylesheet href=a.css><link rel=stylesheet href=b.css><link rel=stylesheet href=c.css><link rel=stylesheet href=x.css><link rel=stylesheet href=y.css><p>x</p>");
        let (client, options) = (Client::new(), RequestOptions::default());
        // The sheets by file name, in cascade order.
        let names = |s: &Sheets| -> String { s.urls.iter().map(|u| u.path().trim_start_matches('/').trim_end_matches(".css").to_string()).collect::<Vec<_>>().join(" ") };
        let fetches = |path: &str| seen.lock().unwrap().iter().filter(|p| *p == path).count();
        let first = style_sheets(&client, &dom, &base, &options, None);
        // Each link's imports cascade ahead of it; x and y import each other.
        assert_eq!(names(&first), "deep shared a deep shared b deep shared c y x x y");
        assert_eq!(first.counts, [3, 3, 3, 2, 2]);
        for path in ["/a.css", "/b.css", "/c.css", "/shared.css", "/deep.css", "/x.css", "/y.css"] {
            assert_eq!(fetches(path), 1, "{path} in {:?}", seen.lock().unwrap());
        }
        // A script adds a sheet importing the shared file.
        let head = dom.find_element("head").unwrap();
        let link = dom.create_element("link");
        dom.set_attribute(link, "rel", "stylesheet");
        dom.set_attribute(link, "href", "d.css");
        dom.append_child(head, link);
        let changed = style_sheets(&client, &dom, &base, &options, Some(first));
        assert_eq!(names(&changed), "deep shared a deep shared b deep shared c y x x y deep shared d");
        assert_eq!(fetches("/d.css"), 1);
        assert_eq!(fetches("/shared.css"), 1);
        assert_eq!(fetches("/deep.css"), 1);
    }

    #[test]
    fn svg_style_elements_style_the_document() {
        // An icon sprite's own sheet, as Illustrator exports write it.
        let html = "<style>p {}</style><svg><symbol id=i><style>.st0 { fill: red }</style></symbol></svg><svg><use href=#i /></svg>";
        let dom = slop_html::parse(html);
        assert_eq!(inline_sheets(&dom).len(), 2);
        let base = Url::parse("https://example.test/").unwrap();
        let sheets = style_sheets(&Client::new(), &dom, &base, &RequestOptions::default(), None);
        assert_eq!(sheets.sheets.len(), 2);
    }

    /// End to end, as `--screenshot` does it: a page served over HTTP with
    /// `<video autoplay muted loop>` shows a decoded frame of the clip,
    /// scaled into the element's box.
    #[test]
    fn a_playing_video_paints_its_frame() {
        let dir = std::env::temp_dir().join(format!("slop-video-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("clip.webm"), include_bytes!("../testdata/clip-vp8.webm")).unwrap();
        std::fs::write(dir.join("v.html"), "<!doctype html><style>body { margin: 0 } video { display: block; width: 320px; height: 240px }</style>\
            <video src=clip.webm poster=missing.png autoplay muted loop></video>").unwrap();
        let server = wpt::server::start(&dir, 0).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/v.html", server.port)).unwrap();
        let how = LoadOptions { reload: false, scripts: true, viewport: (400.0, 300.0), post: None, wait: Wait::Quiet(Duration::from_secs(3)), frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let page = load_following(&Arc::new(Client::new()), &url, how).unwrap().page;
        let mut fonts = FontLibrary::new();
        let layout = page.render(&mut fonts, 400.0, 300.0, 1.0, None);
        let mut canvas = Canvas::new(400, 300);
        let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
        view::paint_viewport(&mut canvas, &mut fonts, &layout, &pictures, &mut view::ScaledImages::default(), 0.0, 1.0, 0);
        let _ = std::fs::remove_dir_all(&dir);
        let px = |x: usize, y: usize| {
            let p = canvas.pixels[y * 400 + x];
            [(p >> 16) as u8, (p >> 8) as u8, p as u8]
        };
        // Left half red, right half blue, at the bottom (the green bar moves down from the top).
        let (left, right) = (px(60, 235), px(260, 235));
        assert!(left[0] > 180 && left[1] < 90 && left[2] < 90, "{left:?}");
        assert!(right[2] > 180 && right[0] < 90, "{right:?}");
    }

    /// A style sheet a script adds, rewrites or removes is what
    /// `getComputedStyle` answers from in the same task (feature tests
    /// add a rule and read it back; CSS-in-JS measures after injecting).
    #[test]
    fn computed_styles_follow_sheets_scripts_change() {
        let dir = std::env::temp_dir().join(format!("slop-live-sheets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("page.html"),
            "<title>t</title><style>#a{color:rgb(1,1,1)}</style><div id=a>x</div><script>
             const a = document.getElementById('a'), log = [], c = () => log.push(getComputedStyle(a).color.replace(/rgb\\((\\d+).*/, '$1'));
             c(); const st = document.createElement('style'); st.textContent = '#a{color:rgb(2,2,2)}'; document.head.appendChild(st); c();
             st.textContent = '#a{color:rgb(3,3,3)}'; c(); st.sheet.insertRule('#a{color:rgb(4,4,4)}', 1); c();
             const sheet = new CSSStyleSheet(); sheet.replaceSync('#a{color:rgb(5,5,5)}'); document.adoptedStyleSheets = [sheet]; c();
             st.remove(); document.adoptedStyleSheets = []; c(); document.title = log.join(' ');</script>",
        )
        .unwrap();
        let url = Url::parse(&format!("file://{}", dir.join("page.html").display())).unwrap();
        let how = LoadOptions { reload: false, scripts: true, viewport: (400.0, 300.0), post: None, wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let page = load_following(&Arc::new(Client::new()), &url, how).unwrap().page;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(page.dom.title().unwrap_or_default(), "1 2 3 4 5 1");
    }

    /// Once the page is laid out, changes restyle only what they can reach
    /// (a sheet's matched elements, a class no rule names, a child of
    /// `<body>`): what `getComputedStyle` answers must be what styling
    /// the whole document again gives.
    #[test]
    fn computed_styles_follow_changes_after_layout() {
        let dir = std::env::temp_dir().join(format!("slop-restyle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("page.html"),
            "<title>t</title><style>.on{color:rgb(9,9,9)} #b:nth-last-child(3){color:rgb(7,7,7)} .x .in{color:rgb(8,8,8)} x-el:defined{color:rgb(6,6,6)}</style>\
             <div id=a><span id=s>x</span></div><div id=b>y</div><x-el id=e>z</x-el><script>
             const $ = id => document.getElementById(id), log = [];
             const c = (id, p = 'color') => { document.body.offsetWidth; const v = getComputedStyle($(id))[p]; log.push(v.replace(/rgb\\((\\d+).*/, '$1')); };
             c('s');
             $('a').classList.add('unused'); c('s');
             $('a').classList.add('on'); c('s');
             $('a').className = 'x'; c('s'); $('s').className = 'in'; c('s'); $('a').className = ''; c('s');
             c('b'); const d = document.createElement('div'); d.id = 'n'; document.body.appendChild(d); c('b'); c('n');
             d.remove(); c('b');
             const st = document.createElement('style'); st.textContent = '#s{color:rgb(2,2,2)}'; document.head.appendChild(st); c('s');
             st.sheet.insertRule('#a{color:rgb(3,3,3)}', 0); st.sheet.deleteRule(1); c('s');
             st.sheet.insertRule('#a span{color:rgb(4,4,4)}', 1); c('s');
             st.textContent = ''; c('s'); st.textContent = 'span{color:rgb(5,5,5)}'; c('s'); st.media = 'print'; c('s'); st.remove(); c('s');
             c('e'); customElements.define('x-el', class extends HTMLElement {}); c('e');
             document.title = log.join(' ');</script>",
        )
        .unwrap();
        let url = Url::parse(&format!("file://{}", dir.join("page.html").display())).unwrap();
        let how = LoadOptions { reload: false, scripts: true, viewport: (400.0, 300.0), post: None, wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let page = load_following(&Arc::new(Client::new()), &url, how).unwrap().page;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(page.dom.title().unwrap_or_default(), "0 0 9 0 8 0 7 0 0 7 2 3 4 0 5 0 0 0 6");
    }

    /// A page served as XHTML is parsed as XML: a style sheet in a CDATA
    /// section applies, scripts in one run, element names keep their case
    /// and the document says it is XHTML; one that is not well-formed
    /// becomes an error page.
    #[test]
    fn xhtml_pages_are_parsed_as_xml() {
        let dir = std::env::temp_dir().join(format!("slop-xhtml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("page.xhtml"),
            "<?xml version=\"1.0\"?>\n<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Strict//EN\" \"x.dtd\">\n\
             <html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title><style><![CDATA[ p { color: rgb(1, 2, 3) } ]]></style></head>\
             <body><p id=\"p\">a&nbsp;b</p><script><![CDATA[ if (1 < 2) document.title = [document.contentType, document.getElementById('p').tagName, getComputedStyle(document.getElementById('p')).color, document.createElement('Foo').localName, document.querySelector('style').firstChild.nodeType].join(' '); ]]></script></body></html>",
        )
        .unwrap();
        std::fs::write(dir.join("bad.xhtml"), "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>a</b></body></html>").unwrap();
        std::fs::write(dir.join("pic.svg"), "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"20\" height=\"10\"/><text id=\"t\">x</text><script><![CDATA[ document.getElementById('t').textContent = document.contentType + ' ' + (1 < 2); ]]></script></svg>").unwrap();
        std::fs::write(dir.join("feed.xml"), "<rss><channel><title>Feed</title><script>document.title = 'ran'</script></channel></rss>").unwrap();
        let how = || LoadOptions { reload: false, scripts: true, viewport: (400.0, 300.0), post: None, wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let page = load_following(&Arc::new(Client::new()), &Url::parse(&format!("file://{}", dir.join("page.xhtml").display())).unwrap(), how()).unwrap().page;
        let bad = load_following(&Arc::new(Client::new()), &Url::parse(&format!("file://{}", dir.join("bad.xhtml").display())).unwrap(), how()).unwrap().page;
        let svg = load_following(&Arc::new(Client::new()), &Url::parse(&format!("file://{}", dir.join("pic.svg").display())).unwrap(), how()).unwrap().page;
        let feed = load_following(&Arc::new(Client::new()), &Url::parse(&format!("file://{}", dir.join("feed.xml").display())).unwrap(), how()).unwrap().page;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(page.dom.title().unwrap_or_default(), "application/xhtml+xml p rgb(1, 2, 3) Foo 4");
        // An SVG document is a document: its scripts run, and it is drawn.
        let t = svg.dom.descendants(slop_html::Document::ROOT).find(|&n| svg.dom.attribute(n, "id") == Some("t")).unwrap();
        assert_eq!(svg.dom.text_content(t), "image/svg+xml true");
        let layout = svg.render(&mut FontLibrary::new(), 200.0, 100.0, 1.0, None);
        // Without a size of its own, the root takes the viewport's.
        assert!(layout.items.iter().any(|i| matches!(i, slop_layout::DisplayItem::Svg { w, h, .. } if *w == 200.0 && *h == 100.0)), "{:?}", layout.items);
        // Other XML is shown as its source, and nothing in it runs.
        assert!(feed.dom.text_content(slop_html::Document::ROOT).contains("<rss>"));
        assert_ne!(feed.dom.title().as_deref(), Some("ran"));
        assert!(page.dom.xml);
        assert_eq!(bad.dom.title().unwrap_or_default(), "XML-tolkningsfel");
        assert!(bad.dom.text_content(slop_html::Document::ROOT).contains("does not match"));
    }

    /// Scripts in the markup get `load` when they have run and `error`
    /// when they cannot be fetched (pages wait for either).
    #[test]
    fn scripts_in_the_markup_fire_load_and_error() {
        let dir = std::env::temp_dir().join(format!("slop-script-events-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ok.js"), "log.push('ran')").unwrap();
        std::fs::write(
            dir.join("page.html"),
            "<title>t</title><script>var log = []</script><script src=ok.js onload=\"log.push('load')\" onerror=\"log.push('error')\"></script>\
             <script src=missing.js onload=\"log.push('load2')\" onerror=\"log.push('error2')\"></script><script>log.push('inline'); document.title = log.join(' ')</script>",
        )
        .unwrap();
        let url = Url::parse(&format!("file://{}", dir.join("page.html").display())).unwrap();
        let how = LoadOptions { reload: false, scripts: true, viewport: (400.0, 300.0), post: None, wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let page = load_following(&Arc::new(Client::new()), &url, how).unwrap().page;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(page.dom.title().unwrap_or_default(), "ran load error2 inline");
    }

    /// Off-screen renders draw a page's iframes and background images
    /// before it is done; the window shows the page without waiting for
    /// them (they come later, like its pictures).
    #[test]
    fn the_window_does_not_wait_for_iframes_or_backgrounds() {
        let dir = std::env::temp_dir().join(format!("slop-frames-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = Canvas::new(1, 1).to_png();
        std::fs::write(dir.join("bg.png"), png).unwrap();
        std::fs::write(dir.join("top.html"), "<!doctype html><p style='background: url(bg.png)'>top</p><iframe id=f src=inner.html width=200 height=100></iframe>").unwrap();
        std::fs::write(dir.join("inner.html"), "<!doctype html><body style='background: red'>inner").unwrap();
        let server = wpt::server::start(&dir, 0).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/top.html", server.port)).unwrap();
        let how = |window| LoadOptions { reload: false, scripts: false, viewport: (400.0, 300.0), post: None, wait: Wait::None, frames: true, window, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let client = Arc::new(Client::new());
        let offscreen = load(&client, &url, how(false)).unwrap().page;
        let shown = load(&client, &url, how(true)).unwrap().page;
        let _ = std::fs::remove_dir_all(&dir);
        let frame = offscreen.dom.find_element("iframe").unwrap();
        assert!(offscreen.images.contains_key(&frame));
        assert!(!shown.images.contains_key(&frame));
        assert_eq!(offscreen.backgrounds.len(), 1);
        assert!(shown.backgrounds.is_empty());
    }
    /// A page's iframes are live: each is a document on a thread of its
    /// own that sends pictures of itself, takes clicks and typing in its
    /// own coordinates, and talks with the page through `postMessage`.
    #[test]
    fn iframes_are_live_documents() {
        let dir = std::env::temp_dir().join(format!("slop-live-frames-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("top.html"),
            "<!doctype html><title>t</title><iframe id=f src=inner.html width=200 height=100 style='border:0'></iframe>
             <script>const log = [];
             addEventListener('message', e => {
               log.push(e.data + (e.source === document.getElementById('f').contentWindow ? '' : '?'));
               document.title = log.join(' ') + ' from ' + e.origin.replace(/:\\d+$/, '');
               if (e.data === 'ready') e.source.postMessage({ ping: [1, 2] }, '*');
             });</script>",
        )
        .unwrap();
        std::fs::write(
            dir.join("inner.html"),
            "<!doctype html><body style='margin:0;background:#00ff00'><button id=b style='display:block;width:200px;height:40px'>go</button><input id=i style='display:block;width:150px;height:30px'>
             <script>
             addEventListener('message', e => parent.postMessage('pong' + e.data.ping.length + (e.source === parent) + (self !== top) + (typeof window.frameElement), '*'));
             document.getElementById('b').onclick = e => parent.postMessage('clicked' + Math.round(e.clientX), '*');
             document.getElementById('i').oninput = e => parent.postMessage('typed:' + e.target.value, '*');
             parent.postMessage('ready', '*');
             // Not for another origin's eyes.
             parent.postMessage('secret', 'https://example.org');
             </script>",
        )
        .unwrap();
        let server = wpt::server::start(&dir, 0).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/top.html", server.port)).unwrap();
        let how = LoadOptions { reload: false, scripts: true, viewport: (400.0, 300.0), post: None, wait: Wait::None, frames: true, window: true, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let mut loaded = load(&Arc::new(Client::new()), &url, how).unwrap();
        let mut host = loaded.host.take().expect("a page with an iframe has a script host");
        assert!(host.is_live());
        host.loaded();
        host.enable_frames();
        let frame = host.dom().find_element("iframe").unwrap();
        // The window's layout says where the iframe is; then its frame starts.
        host.set_geometry(HashMap::from([(frame, [0.0, 0.0, 200.0, 100.0])]));
        let title = |h: &mut script::ScriptHost, wanted: &str| {
            h.run_until(Duration::from_secs(20), Duration::from_secs(20), &mut |h| h.dom().title().is_some_and(|t| t.contains(wanted)));
            h.dom().title().unwrap_or_default()
        };
        assert_eq!(title(&mut host, "pong"), "ready pong2truetrueobject from http://127.0.0.1");
        assert!(host.has_frame(frame));
        // Its picture: the frame's size, green where nothing is drawn over the body.
        let pictures = host.take_frame_pictures();
        let (node, image) = pictures.last().expect("a picture of the frame");
        assert_eq!((*node, image.width, image.height), (frame, 200, 100));
        let at = ((90 * 200 + 190) * 4) as usize;
        assert_eq!(image.rgba[at..at + 3], [0, 255, 0]);
        // A click on the button, and typing after a click on the field.
        host.frame_input(frame, frames::ToFrame::Click { x: 120.0, y: 20.0 });
        assert!(title(&mut host, "clicked").starts_with("ready pong2truetrueobject clicked120 from"));
        host.frame_input(frame, frames::ToFrame::Click { x: 50.0, y: 55.0 });
        host.frame_input(frame, frames::ToFrame::Key(frames::Key::Text("hej".into())));
        host.frame_input(frame, frames::ToFrame::Key(frames::Key::Backspace));
        assert!(title(&mut host, "typed:he ").contains("typed:hej typed:he from"), "{:?}", host.dom().title());
        // An iframe taken out of the page lets its frame go.
        host.eval_string("document.getElementById('f').remove()");
        host.tend_frames();
        assert!(!host.has_frame(frame));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Named sibling iframes see their own `window.name`, reach each other
    /// through `parent.frames[name]` (including `MessagePort` transfers and
    /// `event.source` replies), and fetch `<img>` elements inserted after load.
    #[test]
    fn sibling_frames_name_postmessage_and_dynamic_images() {
        let dir = std::env::temp_dir().join(format!("slop-sibling-frames-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut red = Canvas::new(40, 40);
        red.pixels.fill(0xffff0000);
        std::fs::write(dir.join("tile.png"), red.to_png()).unwrap();
        std::fs::write(
            dir.join("top.html"),
            "<!doctype html><title>t</title>\
             <iframe id=a name=a-1 src=a.html width=100 height=60 style='border:0'></iframe>\
             <iframe id=c name=c-1 src=c.html width=100 height=60 style='border:0'></iframe>\
             <script>\
               addEventListener('message', e => { document.title = String(e.data); });\
             </script>",
        )
        .unwrap();
        std::fs::write(
            dir.join("a.html"),
            "<!doctype html><script>\
               addEventListener('message', e => {\
                 if (e.data === 'handshake' && e.ports[0]) {\
                   const sameDoc = Boolean(parent.frames['c-1'] && parent.frames['c-1'].document);\
                   e.ports[0].postMessage('port:' + window.name + ':' + parent.frames.length + ':' + (parent.frames[window.name] === window) + ':' + sameDoc);\
                   e.source.postMessage('reply-ok', '*');\
                 }\
               });\
             </script>",
        )
        .unwrap();
        std::fs::write(
            dir.join("c.html"),
            "<!doctype html><body style='margin:0;background:#ffffff'><script>\
               const seen = [];\
               const ch = new MessageChannel();\
               ch.port1.onmessage = e => {\
                 seen.push(e.data);\
                 if (seen.length === 2) {\
                   const img = document.createElement('img');\
                   img.src = 'tile.png';\
                   img.width = 40; img.height = 40;\
                   document.body.appendChild(img);\
                   parent.postMessage(window.name + '|' + seen.sort().join('|'), '*');\
                 }\
               };\
               addEventListener('message', e => {\
                 if (e.data === 'reply-ok') {\
                   seen.push(e.data);\
                   if (seen.length === 2) {\
                     const img = document.createElement('img');\
                     img.src = 'tile.png';\
                     img.width = 40; img.height = 40;\
                     document.body.appendChild(img);\
                     parent.postMessage(window.name + '|' + seen.sort().join('|'), '*');\
                   }\
                 }\
               });\
               const peer = window.parent.frames[window.name.replace('c-', 'a-')];\
               peer.postMessage('handshake', '*', [ch.port2]);\
             </script>",
        )
        .unwrap();
        let server = wpt::server::start(&dir, 0).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/top.html", server.port)).unwrap();
        let how = LoadOptions { reload: false, scripts: true, viewport: (400.0, 300.0), post: None, wait: Wait::None, frames: true, window: true, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let mut loaded = load(&Arc::new(Client::new()), &url, how).unwrap();
        let mut host = loaded.host.take().expect("page with iframes has a script host");
        host.loaded();
        host.enable_frames();
        let iframes: Vec<_> = host.dom().descendants(slop_html::Document::ROOT).filter(|&n| host.dom().element(n).is_some_and(|e| e.is_html("iframe"))).collect();
        assert_eq!(iframes.len(), 2);
        let (a_node, c_node) = (iframes[0], iframes[1]);
        host.set_geometry(HashMap::from([(a_node, [0.0, 0.0, 100.0, 60.0]), (c_node, [0.0, 60.0, 100.0, 60.0])]));
        host.run_until(Duration::from_secs(20), Duration::from_secs(20), &mut |h| h.dom().title().is_some_and(|t| t.starts_with("c-1|")));
        assert_eq!(host.dom().title().unwrap_or_default(), "c-1|port:a-1:2:true:true|reply-ok");
        // Wait for c-1's repainted picture containing the dynamically-inserted red tile.png.
        let mut saw_red = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !saw_red {
            host.run_timers();
            for (node, img) in host.take_frame_pictures() {
                if node == c_node && img.width >= 40 && img.height >= 40 {
                    let at = ((20 * img.width + 20) * 4) as usize;
                    if img.rgba[at..at + 3] == [255, 0, 0] {
                        saw_red = true;
                    }
                }
            }
            if !saw_red {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(saw_red, "expected live iframe to fetch and paint dynamically-inserted <img>");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_recovers_from_panics_and_preserves_order() {
        let items = [1u32, 2, 3, 4, 5, 6];
        let results: Vec<Option<u32>> = parallel(&items, |&x| {
            if x == 3 {
                panic!("simulated worker panic");
            }
            Some(x * 10)
        });
        assert_eq!(results, vec![Some(10), Some(20), None, Some(40), Some(50), Some(60)]);
    }

    #[test]
    fn csp_and_x_frame_options_enforced_end_to_end() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET /csp ") {
                    let body = "<!doctype html><title>before</title>\
                        <script>document.title = 'blocked';</script>\
                        <script nonce='ok'>document.title = 'allowed';</script>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Security-Policy: script-src 'nonce-ok'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let body = "<!doctype html><title>secret</title>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nX-Frame-Options: DENY\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let client = Arc::new(Client::new());
        // 1. CSP allows only the nonce-matching inline script.
        let csp_url = Url::parse(&format!("http://127.0.0.1:{port}/csp")).unwrap();
        let how = LoadOptions { reload: false, scripts: true, viewport: (800.0, 600.0), post: None, wait: Wait::None, frames: false, window: false, progress: None, preview: None, video_threads: false, initiator: None, frame: false, hard: false };
        let loaded = load(&client, &csp_url, how).unwrap();
        assert_eq!(loaded.page.dom.title().as_deref(), Some("allowed"));

        // 2. X-Frame-Options: DENY blocks framing from an ancestor.
        let xfo_url = Url::parse(&format!("http://127.0.0.1:{port}/deny")).unwrap();
        let frame_how = LoadOptions {
            reload: false,
            scripts: false,
            viewport: (400.0, 300.0),
            post: None,
            wait: Wait::None,
            frames: false,
            window: false,
            progress: None,
            preview: None,
            video_threads: false,
            initiator: Some(Url::parse("https://other.test/").unwrap()),
            frame: true,
            hard: false,
        };
        let framed = load(&client, &xfo_url, frame_how);
        assert!(framed.is_err(), "X-Frame-Options: DENY should reject iframe load");
        let _ = server.join();
    }

    #[test]
    fn same_origin_iframe_populates_content_document_with_live_frames_enabled() {
        let dir = std::env::temp_dir().join(format!("slop-so-iframe-{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("inner.css"), "#box { width: 120px; height: 45px; color: rgb(1, 2, 3); display: block; }").unwrap();
        std::fs::write(sub.join("lib.js"), "window.fromClassic = 'ok';").unwrap();
        std::fs::write(
            sub.join("mod.mjs"),
            "export const tag = 'x-card';\n\
             class Card extends HTMLElement { connectedCallback() { this.dataset.up = 'yes'; } }\n\
             customElements.define(tag, Card);\n\
             window.fromModule = (window.fromModule || 0) + 1;\n",
        )
        .unwrap();
        std::fs::write(
            sub.join("inner.html"),
            "<!doctype html><head><title>Inner One</title><link rel='stylesheet' href='inner.css'></head>\
             <body style='margin:0'><div id='box'>hello</div><x-card id='c'></x-card>\
             <script src='lib.js'></script>\
             <script type='module' src='mod.mjs'></script>\
             <script>\
               window.events = [];\
               document.addEventListener('DOMContentLoaded', () => window.events.push('dcl'));\
               window.addEventListener('load', () => window.events.push('load'));\
             </script></body>",
        )
        .unwrap();
        std::fs::write(
            sub.join("second.html"),
            "<!doctype html><head><title>Inner Two</title></head>\
             <body><x-card id='c2'></x-card>\
             <script type='module' src='mod.mjs'></script>\
             <script>window.onlySecond = true;</script></body>",
        )
        .unwrap();
        std::fs::write(
            dir.join("top.html"),
            "<!doctype html><title>top</title>\
             <iframe id='f' src='sub/inner.html#/home' width='300' height='200'></iframe>\
             <iframe id='sb_ok' sandbox='allow-same-origin allow-scripts' src='sub/second.html' width='200' height='100'></iframe>\
             <iframe id='sb_opaque' sandbox='allow-scripts' src='sub/second.html' width='200' height='100'></iframe>",
        )
        .unwrap();

        let server = wpt::server::start(&dir, 0).unwrap();
        let url = Url::parse(&format!("http://127.0.0.1:{}/top.html", server.port)).unwrap();
        let how = LoadOptions {
            reload: false,
            scripts: true,
            viewport: (800.0, 600.0),
            post: None,
            wait: Wait::None,
            frames: true,
            window: true,
            progress: None,
            preview: None,
            video_threads: false,
            initiator: None,
            frame: false,
            hard: false,
        };
        let mut loaded = load(&Arc::new(Client::new()), &url, how).unwrap();
        let mut host = loaded.host.take().expect("page with iframes has a script host");
        host.loaded();
        host.enable_frames();
        let iframes: Vec<_> = host
            .dom()
            .descendants(slop_html::Document::ROOT)
            .filter(|&n| host.dom().element(n).is_some_and(|e| e.is_html("iframe")))
            .collect();
        assert_eq!(iframes.len(), 3);
        host.set_geometry(HashMap::from([
            (iframes[0], [0.0, 0.0, 300.0, 200.0]),
            (iframes[1], [0.0, 200.0, 200.0, 100.0]),
            (iframes[2], [0.0, 300.0, 200.0, 100.0]),
        ]));
        host.tend_frames();

        let summary = host
            .eval_string(
                "(() => {\
                  const f = document.getElementById('f');\
                  const d = f.contentDocument;\
                  const w = f.contentWindow;\
                  const box = d.getElementById('box');\
                  const rect = box.getBoundingClientRect();\
                  const cs = w.getComputedStyle(box);\
                  const sbOk = document.getElementById('sb_ok');\
                  const sbOpaque = document.getElementById('sb_opaque');\
                  return JSON.stringify({\
                    title: d.title,\
                    ready: d.readyState,\
                    hash: w.location.hash,\
                    classic: w.fromClassic,\
                    mod: w.fromModule,\
                    events: w.events,\
                    cardUp: d.getElementById('c').dataset.up,\
                    w: Math.round(rect.width),\
                    h: Math.round(rect.height),\
                    color: cs.color,\
                    sbOkTitle: sbOk.contentDocument ? sbOk.contentDocument.title : null,\
                    sbOkCard: sbOk.contentDocument ? sbOk.contentDocument.getElementById('c2').dataset.up : null,\
                    sbOpaqueDoc: sbOpaque.contentDocument,\
                  });\
                })()",
            )
            .unwrap();
        assert_eq!(
            summary,
            r##"{"title":"Inner One","ready":"complete","hash":"#/home","classic":"ok","mod":1,"events":["dcl","load"],"cardUp":"yes","w":120,"h":45,"color":"rgb(1, 2, 3)","sbOkTitle":"Inner Two","sbOkCard":"yes","sbOpaqueDoc":null}"##
        );

        // Navigating the same <iframe> to a second URL creates a fresh Window
        // realm (no leaked globals, fresh CustomElementRegistry, re-evaluated ES module).
        host.eval_string("(() => { window._navDone = false; const f = document.getElementById('f'); f.addEventListener('load', () => { window._navDone = true; }, { once: true }); f.src = 'sub/second.html'; })()");
        assert!(host.run_until(Duration::from_secs(10), Duration::from_secs(2), &mut |h| h.eval_string("String(window._navDone)").as_deref() == Some("true")));
        let nav_summary = host
            .eval_string(
                "(() => {\
                  const f = document.getElementById('f');\
                  return JSON.stringify({\
                    title: f.contentDocument.title,\
                    leakedClassic: f.contentWindow.fromClassic === undefined,\
                    onlySecond: f.contentWindow.onlySecond,\
                    mod: f.contentWindow.fromModule,\
                    cardUp: f.contentDocument.getElementById('c2').dataset.up,\
                  });\
                })()",
            )
            .unwrap();
        assert_eq!(nav_summary, r#"{"title":"Inner Two","leakedClassic":true,"onlySecond":true,"mod":1,"cardUp":"yes"}"#);

        // Navigating to about:blank resets to an empty document and fires load.
        host.eval_string("(() => { window._blankDone = false; const f = document.getElementById('f'); f.addEventListener('load', () => { window._blankDone = true; }, { once: true }); f.src = 'about:blank'; })()");
        assert!(host.run_until(Duration::from_secs(10), Duration::from_secs(2), &mut |h| h.eval_string("String(window._blankDone)").as_deref() == Some("true")));
        let blank_summary = host
            .eval_string("JSON.stringify({ href: document.getElementById('f').contentWindow.location.href, bodyLen: document.getElementById('f').contentDocument.body.innerHTML.length })")
            .unwrap();
        assert_eq!(blank_summary, r#"{"href":"about:blank","bodyLen":0}"#);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compromised_renderer_url_changed_spoof_cannot_extract_passwords() {
        let evil_url = Url::parse("https://evil.example/phish").unwrap();
        let evil_lock = multiprocess::SiteKey::from_url(&evil_url);
        let committed_origin = exact_origin_for(&evil_url);
        assert_eq!(committed_origin.as_deref(), Some("https://evil.example"));

        // 1. Cross-origin UrlChanged spoof to accounts.google.com MUST be rejected.
        assert!(
            validate_url_changed(
                Some(&evil_url),
                evil_lock.as_ref(),
                "https://accounts.google.com/v3/signin/"
            )
            .is_err(),
            "cross-origin UrlChanged must be rejected"
        );
        // Subdomain, scheme, and port changes MUST also be rejected by pushState same-origin rule.
        assert!(validate_url_changed(Some(&evil_url), evil_lock.as_ref(), "https://sub.evil.example/").is_err());
        assert!(validate_url_changed(Some(&evil_url), evil_lock.as_ref(), "http://evil.example/phish").is_err());
        assert!(validate_url_changed(Some(&evil_url), evil_lock.as_ref(), "https://evil.example:8443/phish").is_err());
        assert!(validate_url_changed(Some(&evil_url), evil_lock.as_ref(), "about:passwords").is_err());
        // Legitimate same-origin pushState succeeds.
        assert_eq!(
            validate_url_changed(Some(&evil_url), evil_lock.as_ref(), "https://evil.example/step2?a=1#h")
                .unwrap()
                .to_string(),
            "https://evil.example/step2?a=1#h"
        );

        // 2. Spoofed LoadFinished final_url outside site_lock MUST be rejected.
        assert!(validate_load_finished_url(evil_lock.as_ref(), "https://accounts.google.com/").is_err());
        assert!(validate_load_finished_url(evil_lock.as_ref(), "file:///C:/Windows/win.ini").is_err());
        assert!(validate_load_finished_url(evil_lock.as_ref(), "https://sub.evil.example/home").is_ok());

        // 3. Spoofed LoginFormDetected / CredentialsSubmitted for accounts.google.com MUST be refused.
        assert!(!can_accept_submitted_credentials(
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://accounts.google.com"
        ));
        assert!(!can_autofill_origin(
            true,
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://accounts.google.com",
            true
        ));

        // 4. Even for the tab's OWN origin, unsolicited LoginFormDetected (user_initiated = false)
        // must NOT send plaintext passwords automatically; only explicit Ctrl+Shift+L (true) may fill.
        assert!(!can_autofill_origin(
            true,
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://evil.example",
            false
        ));
        assert!(can_autofill_origin(
            true,
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://evil.example",
            true
        ));

        // 5. When the built-in password manager is disabled in settings, ALL save prompts,
        // autofill attempts (even explicit user gesture), and passive hints MUST be blocked.
        assert!(can_prompt_save_password(
            true,
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://evil.example",
        ));
        assert!(!can_prompt_save_password(
            false,
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://evil.example",
        ));
        assert!(!can_autofill_origin(
            false,
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://evil.example",
            true
        ));
        assert!(should_show_autofill_hint(
            true,
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://evil.example",
            false,
            true,
        ));
        assert!(!should_show_autofill_hint(
            false,
            committed_origin.as_deref(),
            Some(&evil_url),
            evil_lock.as_ref(),
            "https://evil.example",
            false,
            true,
        ));
    }

    #[test]
    fn compromised_renderer_navigate_and_open_tab_block_file_and_privileged_about() {
        let web = Url::parse("https://evil.example/page").unwrap();
        let lock = multiprocess::SiteKey::from_url(&web);
        let file_url = Url::parse("file:///C:/Windows/win.ini").unwrap();
        let about_pw = Url::parse("about:passwords").unwrap();
        let about_settings = Url::parse("about:settings").unwrap();
        let about_https_only = Url::parse("about:https-only?proceed=deadbeef").unwrap();
        let about_blank = Url::parse("about:blank").unwrap();
        let https_target = Url::parse("https://accounts.google.com/").unwrap();

        // Both with `current = Some(&web)` and with `current = None, site_lock = Some(...)` (multiprocess fallback):
        for cur in [Some(&web), None] {
            assert!(!page_may_open_url(cur, lock.as_ref(), &file_url), "web page must not open file://");
            assert!(!page_may_open_url(cur, lock.as_ref(), &about_pw), "web page must not open about:passwords");
            assert!(!page_may_open_url(cur, lock.as_ref(), &about_settings), "web page must not open about:settings");
            assert!(!page_may_open_url(cur, lock.as_ref(), &about_https_only), "web page must not open about:https-only");
            assert!(page_may_open_url(cur, lock.as_ref(), &about_blank), "about:blank is allowed");
            assert!(page_may_open_url(cur, lock.as_ref(), &https_target), "https:// navigation is allowed");
        }
    }

    #[test]
    fn compromised_renderer_download_rate_limit_and_motw_host_override() {
        let mut ts = Vec::new();
        let t0 = Instant::now();
        for i in 0..5 {
            assert!(allow_auto_download(&mut ts, t0 + Duration::from_millis(i * 100)));
        }
        // 6th automatic download within 10s MUST be rate-limited.
        assert!(!allow_auto_download(&mut ts, t0 + Duration::from_secs(1)));
        // After the 10s window elapses, downloads are allowed again.
        assert!(allow_auto_download(&mut ts, t0 + Duration::from_secs(11)));

        let cur = Url::parse("https://evil.example/dropper").unwrap();
        let lock = multiprocess::SiteKey::from_url(&cur);
        // Spoofed `file://` or cross-site `https://trusted.example` HostUrl is overridden by tab's verified URL.
        assert_eq!(
            verified_download_motw_url(&Url::parse("file:///C:/safe.txt").unwrap(), Some(&cur), lock.as_ref()),
            "https://evil.example/dropper"
        );
        assert_eq!(
            verified_download_motw_url(&Url::parse("https://trusted.example/clean.pdf").unwrap(), Some(&cur), lock.as_ref()),
            "https://evil.example/dropper"
        );
        // Same-site URL is preserved.
        assert_eq!(
            verified_download_motw_url(&Url::parse("https://cdn.evil.example/f.pdf").unwrap(), Some(&cur), lock.as_ref()),
            "https://cdn.evil.example/f.pdf"
        );
    }

    #[test]
    fn passwords_page_manual_add_uses_post_never_url_query() {
        let store = passwords::PasswordStore::default();
        let theme = theme::Theme::for_mode(settings::ThemeMode::Light);
        let page = pages::passwords_page(&store, true, "", None, None, &theme);
        let dom = &page.dom;
        let add_form = dom
            .descendants(slop_html::Document::ROOT)
            .find(|&n| {
                dom.element(n).is_some_and(|e| e.is_html("form"))
                    && dom
                        .descendants(n)
                        .any(|c| dom.attribute(c, "name") == Some("add_pass"))
            })
            .expect("manual add form must exist");
        assert_eq!(
            dom.attribute(add_form, "method").map(|m| m.to_ascii_lowercase()).as_deref(),
            Some("post"),
            "manual password add form must use method=post so passwords never appear in URLs or logs"
        );
        let sub = forms::submission(dom, &page.base, &page.url, add_form, None).expect("form submission");
        assert!(sub.post.is_some(), "POST body must carry form fields");
        assert!(sub.url.query().is_none(), "URL must NOT carry query params: {}", sub.url);
    }

    #[test]
    fn settings_form_round_trips_password_manager_toggle() {
        let theme = theme::Theme::for_mode(settings::ThemeMode::Dark);
        let mut s = settings::Settings::default();
        assert!(s.password_manager);

        let submit_query = |settings: &settings::Settings| -> String {
            let page = pages::settings_page(settings, None, &theme);
            let form = page
                .dom
                .descendants(slop_html::Document::ROOT)
                .find(|&n| {
                    page.dom.element(n).is_some_and(|e| e.is_html("form"))
                        && page
                            .dom
                            .descendants(n)
                            .any(|c| page.dom.attribute(c, "name") == Some("password_manager"))
                })
                .expect("settings form must contain password_manager select");
            forms::submission(&page.dom, &page.base, &page.url, form, None)
                .expect("settings form submission")
                .url
                .query()
                .expect("settings GET query")
                .to_string()
        };

        let q_on = submit_query(&s);
        assert!(q_on.contains("password_manager=on"), "{q_on}");

        s.password_manager = false;
        let q_off = submit_query(&s);
        assert!(q_off.contains("password_manager=off"), "{q_off}");

        let mut applied = settings::Settings::default();
        applied.apply_form(&q_off);
        assert!(!applied.password_manager);
        applied.apply_form(&q_on);
        assert!(applied.password_manager);
    }

    #[test]
    fn cached_web_fonts_attached_to_preview_and_loaded_without_refetch() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let font_hits = Arc::new(AtomicUsize::new(0));
        let font_hits_srv = Arc::clone(&font_hits);

        let body_text = "Hej Aftonbladet! ".repeat(40);
        let html = format!(
            "<!doctype html><html><head><style>@font-face {{ font-family: 'TestFont'; src: url('/font.woff2') format('woff2'); }}</style><script>document.title = 'ready';</script></head><body style=\"font-family:'TestFont'\">{body_text}</body></html>"
        );
        let font_bytes = b"wOF2_FAKE_FONT_BYTES".to_vec();

        let server = std::thread::spawn(move || {
            listener.set_nonblocking(false).unwrap();
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /font.woff2 ") {
                    font_hits_srv.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: font/woff2\r\nCache-Control: max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        font_bytes.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(&font_bytes);
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let client = Arc::new(Client::new());
        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let preview_fonts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let pf = Arc::clone(&preview_fonts);
        let preview: PreviewFn = Arc::new(move |page, _, _| {
            let mut g = pf.lock().unwrap();
            *g = page.web_fonts.iter().map(|f| f.family.clone()).collect();
        });
        let how = LoadOptions {
            reload: false,
            scripts: true,
            viewport: (1100.0, 726.0),
            post: None,
            wait: Wait::None,
            frames: false,
            window: true,
            progress: None,
            preview: Some(preview),
            video_threads: false,
            initiator: None,
            frame: false,
            hard: false,
        };
        let loaded = load(&client, &url, how).expect("load should succeed");

        let seen_preview = preview_fonts.lock().unwrap().clone();
        assert_eq!(seen_preview, vec!["testfont".to_string()], "preview must receive fast/cached web fonts immediately");
        let seen_loaded: Vec<String> = loaded.page.web_fonts.iter().map(|f| f.family.clone()).collect();
        assert_eq!(seen_loaded, vec!["testfont".to_string()], "loaded page must keep prefetched web fonts");
        assert_eq!(font_hits.load(Ordering::SeqCst), 1, "font must be fetched only once (no duplicate fetch)");

        let already: Vec<(String, bool, bool)> = loaded.page.web_fonts.iter().map(|f| (f.family.clone(), f.bold, f.italic)).collect();
        assert!(
            !has_missing_web_fonts(&loaded.page.sheets, &loaded.sheet_urls, &already),
            "no missing web fonts should remain after load"
        );
        drop(server);
    }

    #[test]
    fn build_info_and_window_title_format_release_and_dev_versions() {
        assert_eq!(resolve_build_version(Some("0.1.2-preview"), Some("v0.1.1-preview"), "0.1.0"), "0.1.2-preview");
        assert_eq!(resolve_build_version(Some("v0.1.2-preview"), None, "0.1.0"), "0.1.2-preview");
        assert_eq!(resolve_build_version(Some(" V0.2.0 "), None, "0.1.0"), "0.2.0");
        assert_eq!(resolve_build_version(Some("  "), Some("v0.1.2-preview"), "0.1.0"), "0.1.2-preview");
        assert_eq!(resolve_build_version(Some("v"), None, "0.1.0"), "0.1.0");
        assert_eq!(resolve_build_version(None, None, "0.1.0"), "0.1.0");

        let rel = format_build_info("0.1.2-preview", "126", "7e56f71", false, "2026-12-18 19:57");
        assert_eq!(rel, "The Dam Browser 0.1.2-preview (SlopBrowse) · commit 126 (7e56f71) · byggd 2026-12-18 19:57");
        assert_eq!(
            format_window_title("Example Domain", &rel),
            "Example Domain — The Dam Browser 0.1.2-preview (SlopBrowse) · commit 126 (7e56f71) · byggd 2026-12-18 19:57"
        );
        assert_eq!(format_window_title("   ", &rel), rel);

        let dev = format_build_info("0.1.0", "126", "7e56f71", true, "2026-12-18 19:57");
        assert_eq!(dev, "The Dam Browser 0.1.0 (SlopBrowse) · commit 126 (7e56f71+) · byggd 2026-12-18 19:57");

        let no_git = format_build_info("0.1.2-preview", "", "", false, "2026-12-18 19:57");
        assert_eq!(no_git, "The Dam Browser 0.1.2-preview (SlopBrowse) · byggd 2026-12-18 19:57");

        // The live binary's build_info() must include both product/engine names
        // and the compiled SLOP_BUILD_VERSION (matching update::current_version_tag()).
        let live = build_info();
        assert!(live.starts_with("The Dam Browser "), "unexpected build_info: {live}");
        assert!(live.contains("(SlopBrowse)"), "unexpected build_info: {live}");
        assert!(live.contains(env!("SLOP_BUILD_VERSION")), "build_info missing SLOP_BUILD_VERSION: {live}");
        assert_eq!(update::current_version_tag(), env!("SLOP_BUILD_VERSION"));
    }

    #[test]
    fn text_only_zoom_scales_layout_text_and_computed_style_while_keeping_box_dimensions() {
        let html = r#"<!doctype html>
            <style>
                body { margin: 0; }
                #box { width: 240px; height: 120px; }
                #copy { font-size: 16px; }
            </style>
            <div id="box"></div>
            <p id="copy">Readable text</p>
            <script>
                window.__probe = function() {
                    var cs = getComputedStyle(document.getElementById('copy')).fontSize;
                    var r = document.getElementById('box').getBoundingClientRect();
                    return cs + '|' + Math.round(r.width) + 'x' + Math.round(r.height);
                };
            </script>"#;
        let url = Url::parse("https://example.test/zoom").unwrap();
        let page = Page::from_html(url.clone(), html);
        let mut fonts = FontLibrary::new();
        let l1 = slop_style::with_text_zoom(1.0, || page.render(&mut fonts, 800.0, 600.0, 1.0, None));
        let l15 = slop_style::with_text_zoom(1.5, || page.render(&mut fonts, 800.0, 600.0, 1.0, None));

        let text_size = |layout: &LayoutResult| -> f32 {
            layout
                .page_items()
                .find_map(|item| match item {
                    slop_layout::DisplayItem::Text { text, size, .. } if text.contains("Readable") => Some(*size),
                    _ => None,
                })
                .expect("expected laid-out text item")
        };
        let box_size = |layout: &LayoutResult| -> (f32, f32) {
            let node = page
                .dom
                .descendants(slop_html::Document::ROOT)
                .find(|&n| page.dom.element(n).and_then(|e| e.attr("id")) == Some("box"))
                .unwrap();
            let b = layout.boxes.iter().find(|b| b.node == node).expect("expected #box");
            (b.w, b.h)
        };

        assert!((text_size(&l1) - 16.0).abs() < 0.05, "unzoomed text should be 16px, got {}", text_size(&l1));
        assert!((text_size(&l15) - 24.0).abs() < 0.05, "1.5x text zoom should lay out 24px text, got {}", text_size(&l15));
        assert_eq!(box_size(&l1), (240.0, 120.0));
        assert_eq!(box_size(&l15), (240.0, 120.0), "fixed px box must keep exact 240x120 dimensions under text-only zoom");

        // Script runtime (`getComputedStyle` & `getBoundingClientRect`) tracks `script::set_text_zoom` dynamically.
        let mut host = script::ScriptHost::new(page.dom.clone(), &url, &url, Arc::new(Client::new()), (800.0, 600.0));
        host.set_sheets(page.sheets.clone());
        let probe = "getComputedStyle(document.getElementById('copy')).fontSize + '|' + Math.round(document.getElementById('box').getBoundingClientRect().width) + 'x' + Math.round(document.getElementById('box').getBoundingClientRect().height)";
        let prev = script::text_zoom();
        script::set_text_zoom(1.0);
        let r1 = host.eval_string(probe).unwrap();
        script::set_text_zoom(1.5);
        let r15 = host.eval_string(probe).unwrap();
        script::set_text_zoom(prev);
        assert_eq!(r1, "16px|240x120");
        assert_eq!(r15, "24px|240x120");

        // `about:settings` exposes the `zoom_text_only` selector with the active setting selected.
        let theme = theme::Theme::for_mode(settings::ThemeMode::Dark);
        let mut s = settings::Settings::default();
        let p_off = pages::settings_page(&s, None, &theme);
        assert!(p_off.dom.descendants(slop_html::Document::ROOT).any(|n| {
            p_off.dom.element(n).is_some_and(|e| e.is_html("select") && e.attr("name") == Some("zoom_text_only"))
        }));
        s.zoom_text_only = true;
        let p_on = pages::settings_page(&s, None, &theme);
        let has_selected_on = p_on.dom.descendants(slop_html::Document::ROOT).any(|n| {
            p_on.dom.element(n).is_some_and(|e| {
                e.is_html("option")
                    && e.attr("value") == Some("on")
                    && e.attr("selected").is_some()
                    && p_on.dom.text_content(n).contains("Endast text")
            })
        });
        assert!(has_selected_on, "about:settings must mark zoom_text_only=on selected when enabled");
    }

    #[test]
    fn vertical_tabs_settings_ui_and_viewport_left_offset_work() {
        let theme = theme::Theme::for_mode(settings::ThemeMode::Dark);
        let mut s = settings::Settings::default();
        assert!(!s.vertical_tabs, "vertical tabs must be opt-in by default");
        let p_default = pages::settings_page(&s, None, &theme);
        assert!(p_default.dom.descendants(slop_html::Document::ROOT).any(|n| {
            p_default.dom.element(n).is_some_and(|e| e.is_html("select") && e.attr("name") == Some("vertical_tabs"))
        }));
        assert!(p_default.dom.descendants(slop_html::Document::ROOT).any(|n| {
            p_default.dom.element(n).is_some_and(|e| e.is_html("select") && e.attr("name") == Some("vertical_tabs_mode"))
        }));

        s.vertical_tabs = true;
        s.vertical_tabs_mode = settings::VerticalTabsMode::AutoHide;
        let p_on = pages::settings_page(&s, None, &theme);
        let has_vtabs_on = p_on.dom.descendants(slop_html::Document::ROOT).any(|n| {
            p_on.dom.element(n).is_some_and(|e| {
                e.is_html("option")
                    && e.attr("value") == Some("on")
                    && e.attr("selected").is_some()
                    && p_on.dom.text_content(n).contains("Vertikal")
            })
        });
        let has_autohide_sel = p_on.dom.descendants(slop_html::Document::ROOT).any(|n| {
            p_on.dom.element(n).is_some_and(|e| {
                e.is_html("option")
                    && e.attr("value") == Some("autohide")
                    && e.attr("selected").is_some()
            })
        });
        assert!(has_vtabs_on, "about:settings must select vertical_tabs=on when enabled");
        assert!(has_autohide_sel, "about:settings must select vertical_tabs_mode=autohide when active");

        // `paint_viewport_at` shifts the rendered page right by `left` px while leaving the sidebar region untouched.
        let url = Url::parse("https://example.test/vtabs").unwrap();
        let html = "<!doctype html><style>html,body{margin:0;background:#123456}#box{width:40px;height:40px;background:#fe7c04}</style><div id=box></div>";
        let page = Page::from_html(url, html);
        let mut fonts = FontLibrary::new();
        let layout = page.render(&mut fonts, 140.0, 100.0, 1.0, None);
        let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
        let mut canvas = Canvas::new(200, 120);
        canvas.clear(0x00112233);
        let mut scaled = view::ScaledImages::default();
        view::paint_viewport_at(&mut canvas, &mut fonts, &layout, &pictures, &mut scaled, 0.0, 1.0, 60, 20);
        // Sidebar area (x=10, y=30) must remain untouched (0x112233).
        assert_eq!(canvas.pixels[30 * 200 + 10] & 0x00ff_ffff, 0x112233);
        // Page #box starts at (60, 20) -> pixel (70, 30) must be #fe7c04.
        assert_eq!(canvas.pixels[30 * 200 + 70] & 0x00ff_ffff, 0xfe7c04);
        // Page background to the right of #box (x=130, y=30) must be #123456.
        assert_eq!(canvas.pixels[30 * 200 + 130] & 0x00ff_ffff, 0x123456);
    }
}
