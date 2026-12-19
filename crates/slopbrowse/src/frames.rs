//! Live iframes: a nested document on a thread of its own.
//!
//! The page's script host starts one for each `<iframe>` that has an
//! address and a place on the page (`ScriptHost::tend_frames`). The thread
//! loads the document as a page is loaded, keeps its scripts running, and
//! sends a picture of it at the iframe's size whenever it changes; the
//! picture is drawn where the iframe is, like a video frame. Clicks, the
//! wheel and keys over the iframe come here from the window by way of the
//! page's host, in the frame's own coordinates. `postMessage` between the
//! page and the frame crosses in the same wire form as for workers.
//!
//! A frame's host tends frames of its own the same way, down to
//! [`MAX_DEPTH`].

use crate::script::{self, ScriptHost, UiInit};
use crate::{FontLibrary, LoadOptions, Picture, Wait, forms, load, register_fonts, view};
use slop_gfx::Canvas;
use slop_html::NodeId;
use slop_net::Client;
use slop_url::Url;
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Most live frames one document has.
pub const MAX_FRAMES: usize = 8;
/// Most frames started at a time for iframes that do not show.
pub const MAX_HIDDEN: usize = 3;
/// How deep frames nest: a frame in a frame in the page.
pub const MAX_DEPTH: usize = 2;
/// Stack size for live and static iframe threads: 32 MiB supports 1500 levels
/// of JS parser/compiler recursion while keeping virtual address space bounded
/// when pages spawn many cross-origin iframes under `RLIMIT_AS`.
pub const FRAME_STACK: usize = 32 << 20;
/// Maximum time `Handle::drop` waits for an in-process frame thread to exit.
const SHUTDOWN_WAIT: Duration = Duration::from_millis(250);
/// How long a frame's scripts may run while it loads.
const SCRIPT_TIME: Duration = Duration::from_secs(4);
/// Internal control origin for `ToFrame::Message` carrying a cross-window navigation request.
pub const NAV_CONTROL_ORIGIN: &str = "\0__slop_nav__";
/// Internal control origin for `FromFrame::Message` notifying the parent that a frame loaded.
pub const NAV_LOADED_ORIGIN: &str = "\0__slop_loaded__";
/// Internal control origin for cross-frame User Activation propagation and consumption.
pub const UA_CONTROL_ORIGIN: &str = "\0__slop_ua__";

/// To a frame from the document it is in.
pub enum ToFrame {
    /// A click at this point of the frame (CSS pixels from its top left).
    Click { x: f32, y: f32 },
    /// The wheel turned over the frame: scroll by this much.
    Wheel { dy: f32 },
    /// A key while the frame has the keyboard: text typed, or a named key.
    Key(Key),
    /// `contentWindow.postMessage` (or a sibling frame's `postMessage`): a
    /// message in the wire form, its sender's origin, and the sender's frame
    /// name when sent from a sibling.
    Message { json: String, buffers: Vec<Vec<u8>>, origin: String, source_name: Option<String> },
    /// The iframe has a new size.
    Resize(u32, u32),
    /// The embedding document is tearing down this frame.
    Close,
}

pub enum Key {
    Text(String),
    Backspace,
    Enter,
}

/// From a frame to the document it is in.
pub enum FromFrame {
    /// How the frame looks now, at its size.
    Picture(slop_image::Image),
    /// `parent.postMessage`: a message, and the frame's origin.
    Message { json: String, buffers: Vec<Vec<u8>>, origin: String },
    /// The frame sends the whole page somewhere (a link with `target=_top`).
    Navigate(Url),
    /// The wheel turned where the frame had no further to scroll: the
    /// document it is in scrolls instead.
    Unscrolled(f32),
}

/// The embedding document's end of a frame. Dropping it ends the frame.
pub struct Handle {
    pub to: Sender<ToFrame>,
    pub from: Receiver<FromFrame>,
    /// The frame has work in hand or timers pending.
    pub active: Arc<AtomicBool>,
    /// Messages and pictures on their way to the embedding document.
    pub outbox: Arc<AtomicUsize>,
    /// The address the frame was started with (the iframe's `src`, resolved).
    pub src: String,
    pub size: (u32, u32),
    /// Completion signal for in-process frame threads (`None` for OOPIF proxies).
    pub(crate) done: Option<Arc<(Mutex<bool>, Condvar)>>,
}

impl Handle {
    /// Ask the frame thread to stop without blocking; `Drop` then waits
    /// briefly for completion.
    pub fn signal_close(&self) {
        let _ = self.to.send(ToFrame::Close);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.signal_close();
        if let Some(done) = &self.done {
            let (lock, cvar) = &**done;
            let deadline = Instant::now() + SHUTDOWN_WAIT;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (guard, res) = cvar.wait_timeout(finished, rem).unwrap_or_else(|e| e.into_inner());
                finished = guard;
                if res.timed_out() {
                    break;
                }
            }
        }
    }
}

/// One live child frame in its parent document's frame list, shared with
/// its siblings so `parent.frames[name]` / `parent.frames[i]` and sibling
/// `postMessage` work across frame threads (HTML §7.2.2 / §7.4.3).
#[derive(Clone)]
pub struct Sibling {
    pub node: NodeId,
    pub name: String,
    pub origin: String,
    pub to: Sender<ToFrame>,
    pub active: Arc<AtomicBool>,
}

/// The parent document's live child frames, in document order.
pub type Siblings = Arc<std::sync::Mutex<Vec<Sibling>>>;

/// The frame's end: how its host reaches the document it is in.
#[derive(Clone)]
pub struct ParentLink {
    to: Sender<FromFrame>,
    outbox: Arc<AtomicUsize>,
    /// The embedding document's origin, for `postMessage`'s target check.
    pub origin: String,
    /// This frame's `<iframe>` node id in the embedding document.
    pub node: NodeId,
    /// This frame's `<iframe name="...">` attribute, for `window.name`.
    pub name: String,
    /// All live sibling frames of the embedding document.
    pub siblings: Siblings,
    /// `<iframe sandbox="...">` restrictions enforced on this frame.
    pub sandbox: crate::csp::IframeSandbox,
}

impl ParentLink {
    pub fn send(&self, message: FromFrame) {
        let message = match message {
            FromFrame::Navigate(_) if !self.sandbox.allow_top_navigation => return,
            FromFrame::Message { json, buffers, origin } => FromFrame::Message {
                json,
                buffers,
                origin: if origin == NAV_LOADED_ORIGIN || origin == UA_CONTROL_ORIGIN {
                    origin
                } else if self.sandbox.is_opaque_origin() {
                    if let Some(rest) = origin.strip_prefix("\0ua:") {
                        if let Some((flags, _)) = rest.split_once('|') {
                            format!("\0ua:{flags}|null")
                        } else {
                            "null".into()
                        }
                    } else {
                        "null".into()
                    }
                } else {
                    origin
                },
            },
            other => other,
        };
        self.outbox.fetch_add(1, Ordering::SeqCst);
        if self.to.send(message).is_err() {
            self.outbox.fetch_sub(1, Ordering::SeqCst);
        } else {
            crate::multiprocess::notify_script_wake();
        }
    }
}

thread_local! {
    /// On a frame's thread: the way to the document it is in. A script host
    /// made on the thread is that frame's.
    static PARENT: RefCell<Option<ParentLink>> = const { RefCell::new(None) };
    /// How many documents are around the one this thread runs.
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// The embedding document of the frame this thread runs, if it runs one.
pub fn thread_parent() -> Option<ParentLink> {
    PARENT.with(|p| p.borrow().clone())
}

/// Whether a document on this thread may have live frames of its own.
pub fn may_nest() -> bool {
    DEPTH.with(Cell::get) < MAX_DEPTH
}

/// Callback installed inside a multi-process renderer to spawn cross-site
/// `<iframe>` documents in a separate, site-locked OS renderer process (OOPIF).
pub type OopifSpawner = Arc<dyn Fn(NodeId, Url, (u32, u32), bool, String, String) -> Option<Handle> + Send + Sync>;

static OOPIF_SPAWNER: std::sync::OnceLock<OopifSpawner> = std::sync::OnceLock::new();

/// Encode `<iframe srcdoc="...">` HTML as a `data:text/html;charset=utf-8;base64,...`
/// URL so the frame pipeline (`tend_frames` / `load_frames`) can load and paint it.
pub fn srcdoc_url(html: &str) -> Option<Url> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(32 + bytes.len().div_ceil(3) * 4);
    out.push_str("data:text/html;charset=utf-8;base64,");
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    Url::parse(&out).ok()
}

/// Install the process-wide Out-of-Process Iframe (OOPIF) spawner.
pub fn set_oopif_spawner(spawner: OopifSpawner) {
    let _ = OOPIF_SPAWNER.set(spawner);
}

/// Start a frame showing `url` at `size`, inside a document of `origin`
/// in a page at `top`, subject to `<iframe sandbox="...">` flags.
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    client: Arc<Client>,
    top: Url,
    origin: String,
    node: NodeId,
    name: String,
    siblings: Siblings,
    url: Url,
    size: (u32, u32),
    scripts: bool,
    sandbox: crate::csp::IframeSandbox,
) -> Option<Handle> {
    let scripts = scripts && sandbox.allow_scripts;
    if let Some(spawner) = OOPIF_SPAWNER.get()
        && (crate::multiprocess::is_cross_site(&top, &url) || sandbox.is_opaque_origin())
    {
        return spawner(node, url, size, scripts, name, origin);
    }
    let (to, inbox) = mpsc::channel();
    let (out, from) = mpsc::channel();
    let active = Arc::new(AtomicBool::new(true));
    let outbox = Arc::new(AtomicUsize::new(0));
    let link = ParentLink { to: out, outbox: outbox.clone(), origin, node, name, siblings, sandbox };
    let (busy, depth, src) = (active.clone(), DEPTH.with(Cell::get) + 1, url.to_string());
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_tx = done.clone();
    std::thread::Builder::new()
        .name("frame".into())
        .stack_size(FRAME_STACK)
        .spawn(move || {
            struct BusyReset(Arc<AtomicBool>, Arc<(Mutex<bool>, Condvar)>);
            impl Drop for BusyReset {
                fn drop(&mut self) {
                    crate::canvas_gpu::shutdown_thread();
                    self.0.store(false, Ordering::SeqCst);
                    let (lock, cvar) = &*self.1;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cvar.notify_all();
                }
            }
            let _reset = BusyReset(busy.clone(), done_tx);
            PARENT.with(|p| *p.borrow_mut() = Some(link.clone()));
            DEPTH.with(|d| d.set(depth));
            script::set_thread_load_limit(SCRIPT_TIME);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(&client, &top, url, size, scripts, &inbox, &link, &busy);
            }));
        })
        .ok()?;
    Some(Handle { to, from, active, outbox, src, size, done: Some(done) })
}

/// One document after another (the frame navigates by its links and
/// scripts), each served until the next, or until the embedding document
/// lets go.
#[allow(clippy::too_many_arguments)]
fn run(client: &Arc<Client>, top: &Url, mut url: Url, mut size: (u32, u32), scripts: bool, inbox: &Receiver<ToFrame>, parent: &ParentLink, active: &AtomicBool) {
    loop {
        let how = LoadOptions {
            reload: false,
            scripts,
            viewport: (size.0 as f32, size.1 as f32),
            post: None,
            wait: Wait::None,
            frames: false,
            window: false,
            progress: None,
            preview: None,
            video_threads: false,
            initiator: Some(top.clone()),
            frame: true,
            hard: false,
        };
        let Ok(mut loaded) = load(client, &url, how) else {
            // Fire the iframe's load event even when navigation fails (HTML §7.4.2), then wait to be let go.
            parent.send(FromFrame::Message {
                json: url.to_string(),
                buffers: Vec::new(),
                origin: NAV_LOADED_ORIGIN.to_string(),
            });
            active.store(false, Ordering::SeqCst);
            while let Ok(msg) = inbox.recv() {
                if matches!(msg, ToFrame::Close) {
                    break;
                }
            }
            return;
        };
        if let Ok(mut list) = parent.siblings.lock()
            && let Some(entry) = list.iter_mut().find(|s| s.node == parent.node)
        {
            entry.origin = if parent.sandbox.is_opaque_origin() { "null".into() } else { loaded.page.url.origin() };
        }
        let mut host = loaded.host.take();
        // The sheets the document's scripts add or change later are
        // collected again as they go (a consent dialog styles itself that
        // way): by the host when a script asks for a computed style, and
        // here before the document is drawn again.
        let known = crate::Sheets {
            key: std::mem::take(&mut loaded.sheet_key),
            counts: std::mem::take(&mut loaded.sheet_counts),
            sheets: loaded.page.sheets.clone(),
            urls: std::mem::take(&mut loaded.sheet_urls),
            files: loaded.sheet_files.clone(),
            new: false,
        };
        let known = std::rc::Rc::new(RefCell::new(Some(known)));
        let mut refresh: script::SheetRefresher = {
            let (client, base, options, known) = (client.clone(), loaded.page.base.clone(), loaded.options.clone(), known.clone());
            Box::new(move |dom| {
                let before = known.borrow_mut().take();
                let fresh = crate::style_sheets(&client, dom, &base, &options, before);
                let sheets = fresh.new.then(|| fresh.sheets.clone());
                *known.borrow_mut() = Some(fresh);
                sheets
            })
        };
        if let Some(h) = &mut host {
            h.loaded();
            h.enable_frames();
            h.set_sheet_refresher(Some(crate::sheet_refresher(client.clone(), loaded.page.base.clone(), loaded.options.clone(), known.clone())));
        }
        parent.send(FromFrame::Message {
            json: loaded.page.url.to_string(),
            buffers: Vec::new(),
            origin: NAV_LOADED_ORIGIN.to_string(),
        });
        match serve(&mut loaded.page, host, client, &loaded.options, &mut loaded.image_sources, &loaded.csp, &mut size, inbox, parent, active, &mut refresh) {
            Some(next) => url = next,
            None => return,
        }
    }
}

/// Keep one document of a frame going: draw it when it changes, run its
/// timers, and act on what comes from the embedding document. Returns the
/// address the frame goes to next, or `None` when it is let go.
#[allow(clippy::too_many_arguments)]
fn serve(
    page: &mut crate::Page,
    mut host: Option<ScriptHost>,
    client: &Arc<Client>,
    options: &slop_net::RequestOptions,
    image_sources: &mut std::collections::HashMap<NodeId, Url>,
    csp: &crate::csp::Csp,
    size: &mut (u32, u32),
    inbox: &Receiver<ToFrame>,
    parent: &ParentLink,
    active: &AtomicBool,
    refresh: &mut script::SheetRefresher,
) -> Option<Url> {
    let mut fonts = FontLibrary::new();
    register_fonts(&mut fonts, page);
    let mut seen_backgrounds: std::collections::HashSet<String> = page.backgrounds.keys().cloned().collect();
    let (mut scroll, mut dirty, mut focus) = (0.0f32, true, None::<NodeId>);
    // How far the document's scripts have scrolled its scrolling elements.
    let mut element_scroll = std::collections::HashMap::new();
    let mut layout: Option<slop_layout::LayoutResult> = None;
    loop {
        if let Some(h) = &mut host {
            if let Some(next) = h.take_navigation() {
                return Some(next);
            }
            h.tend_frames();
            if let Some(top) = h.take_top_navigation() {
                parent.send(FromFrame::Navigate(top));
            }
            let mut pictures = h.take_frame_pictures();
            pictures.extend(h.take_video_frames());
            pictures.extend(h.take_canvases());
            for (node, image) in pictures {
                page.images.insert(node, Picture::from_image(image));
                dirty = true;
            }
            for (node, to) in h.take_element_scrolls() {
                element_scroll.insert(node, to);
                dirty = true;
            }
            if h.take_dirty() {
                page.dom = h.dom().clone();
                page.title = page.dom.title();
                // Scripts add and change <style> and <link> elements as they go.
                if let Some(sheets) = refresh(&page.dom) {
                    h.set_sheets(sheets.clone());
                    page.sheets = sheets;
                    page.invalidate_sheet_caches();
                }
                // Fetch any <img> elements scripts inserted or updated after load.
                let new_images = crate::fetch_images(client, &page.dom, &page.url, &page.base, options, image_sources, csp);
                page.images.extend(new_images);
                dirty = true;
            }
        }
        if dirty {
            dirty = false;
            let (w, h) = (size.0.max(1) as usize, size.1.max(1) as usize);
            let mut drawn = page.render_scrolled(&mut fonts, w as f32, h as f32, 1.0, focus, &element_scroll);
            scroll = scroll.clamp(0.0, (drawn.height - h as f32).max(0.0));
            // paint_page draws below the toolbar's place: paint taller, keep the page part.
            let bar = view::TOOLBAR_HEIGHT.round() as usize;
            let mut canvas = Canvas::new(w, h + bar);
            let styles = drawn.styles.take();
            if let Some(st) = styles.as_ref() {
                let new_bgs = crate::fetch_new_backgrounds(client, st, &page.url, &page.base, options, &mut seen_backgrounds, csp);
                page.backgrounds.extend(new_bgs);
            }
            let pictures = view::PageImages { styles: styles.as_ref(), ..page.pictures() };
            view::paint_page(&mut canvas, &mut fonts, &drawn, &pictures, &mut view::ScaledImages::default(), scroll, 1.0);
            let rgba: Vec<u8> = if drawn.transparent {
                // A document without a background of its own shows the page
                // it is in where it draws nothing. The painter has no
                // transparency, so it paints twice, over white and over
                // black: where the two differ the picture is see-through,
                // by as much as they differ.
                let mut over_black = Canvas::new(w, h + bar);
                let light = std::mem::replace(&mut drawn.background, slop_style::Color::BLACK);
                view::paint_page(&mut over_black, &mut fonts, &drawn, &pictures, &mut view::ScaledImages::default(), scroll, 1.0);
                drawn.background = light;
                canvas.pixels[bar * w..]
                    .iter()
                    .zip(&over_black.pixels[bar * w..])
                    .flat_map(|(white, black)| {
                        let channel = |shift: u32| ((white >> shift) as u8, (black >> shift) as u8);
                        let (rw, rb) = channel(16);
                        let (gw, gb) = channel(8);
                        let (bw, bb) = channel(0);
                        // alpha = 1 - (white - black); colour = black / alpha.
                        let gap = (i32::from(rw) - i32::from(rb)).max(i32::from(gw) - i32::from(gb)).max(i32::from(bw) - i32::from(bb)).clamp(0, 255);
                        let alpha = 255 - gap;
                        let unmix = |c: u8| if alpha == 0 { 0 } else { (i32::from(c) * 255 / alpha).min(255) as u8 };
                        [unmix(rb), unmix(gb), unmix(bb), alpha as u8]
                    })
                    .collect()
            } else {
                canvas.pixels[bar * w..].iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 255]).collect()
            };
            drop(pictures);
            drawn.styles = styles;
            parent.send(FromFrame::Picture(slop_image::Image { width: w as u32, height: h as u32, rgba }));
            if let Some(h) = &host {
                h.set_geometry(script::element_boxes(&drawn, scroll));
                h.set_scroll_extents(drawn.scrollers.clone());
                h.set_overflow_extents(crate::overflow_extents(&drawn));
                h.set_page_size(slop_layout::ScrollOffset::new(drawn.width, drawn.height));
            }
            layout = Some(drawn);
        }
        let next = host.as_ref().and_then(ScriptHost::next_timer);
        active.store(next.is_some(), Ordering::SeqCst);
        let wait = next.map_or(Duration::from_secs(3600), |due| due.saturating_duration_since(Instant::now()));
        match inbox.recv_timeout(wait) {
            Ok(event) => {
                active.store(true, Ordering::SeqCst);
                match event {
                    ToFrame::Click { x, y } => {
                        let node = layout
                            .as_ref()
                            .and_then(|l| l.element_at_viewport(x, y, scroll))
                            .or_else(|| page.dom.descendants(slop_html::Document::ROOT).find(|&n| page.dom.element(n).is_some_and(|e| e.is_html("body"))))
                            .or_else(|| page.dom.document_element());
                        // SLOP_DEBUG_FRAMES: what a click in a frame lands on.
                        if std::env::var_os("SLOP_DEBUG_FRAMES").is_some() {
                            let what = node.and_then(|n| page.dom.element(n).map(|e| format!("<{} class={:?} id={:?}>", e.name, e.attr("class").unwrap_or(""), e.attr("id").unwrap_or(""))));
                            eprintln!("[frame] click at {x},{y} (scrolled {scroll}) on {what:?} in {}", page.url);
                            // Where the frame's buttons are, to aim the next click.
                            if let Some(l) = &layout {
                                for b in l.fixed_boxes.iter().chain(&l.boxes).filter(|b| page.dom.element(b.node).is_some_and(|e| e.is_html("button"))) {
                                    let label: String = page.dom.descendants(b.node).filter_map(|n| match &page.dom.nodes[n].data { slop_html::NodeData::Text(t) => Some(t.as_str()), _ => None }).collect::<Vec<_>>().join(" ");
                                    eprintln!("[frame]   button {:?} at {},{} {}x{}", label.trim(), b.x, b.y, b.w, b.h);
                                }
                            }
                            if let Some(l) = &layout {
                                for (kind, b) in l.fixed_boxes.iter().map(|b| ("fixed", b)).chain(l.boxes.iter().map(|b| ("box", b))).chain(l.links.iter().map(|b| ("link", b))) {
                                    if b.x <= x && x < b.x + b.w && b.y <= y + scroll && y + scroll < b.y + b.h {
                                        let e = page.dom.element(b.node);
                                        eprintln!("[frame]   {kind} stack {:?} {:?} <{} class={:?}> {}x{} at {},{}", b.stack(), b.node, e.map_or("?", |e| e.name.as_str()), e.and_then(|e| e.attr("class")).unwrap_or(""), b.w, b.h, b.x, b.y);
                                    }
                                }
                            }
                        }
                        if focus.take().is_some() {
                            dirty = true;
                        }
                        if let Some(node) = node {
                            match click(page, host.as_mut(), node, x, y, &mut focus, parent.sandbox) {
                                Clicked::Here => dirty = true,
                                Clicked::Go(next) => return Some(next),
                                Clicked::Top(next) => parent.send(FromFrame::Navigate(next)),
                            }
                        }
                    }
                    ToFrame::Wheel { dy } => {
                        let room = layout.as_ref().map_or(0.0, |l| (l.height - size.1 as f32).max(0.0));
                        let to = (scroll + dy).clamp(0.0, room);
                        if (to - scroll).abs() < 0.5 {
                            parent.send(FromFrame::Unscrolled(dy));
                        } else {
                            scroll = to;
                            dirty = true;
                            if let Some(h) = &mut host {
                                h.scrolled(scroll);
                            }
                        }
                    }
                    ToFrame::Key(key) => {
                        if let Some(field) = focus
                            && let Some(next) = type_key(page, host.as_mut(), field, key, &mut focus)
                        {
                            return Some(next);
                        }
                        dirty = true;
                    }
                    ToFrame::Message { json, buffers, origin, source_name } => {
                        if origin == NAV_CONTROL_ORIGIN {
                            let flags = source_name.as_deref().unwrap_or("");
                            let replace = flags.contains('r');
                            let cross_origin = flags.contains('c');
                            if let Some(h) = &mut host {
                                h.frame_navigate(&json, replace, cross_origin);
                                if let Some(next) = h.take_navigation() {
                                    return Some(next);
                                }
                            } else if let Ok(parsed) = Url::parse(&json) {
                                return Some(parsed);
                            }
                        } else if origin == UA_CONTROL_ORIGIN {
                            if let Some(h) = &mut host {
                                h.frame_user_activation(&json, source_name.as_deref());
                            }
                        } else if let Some(h) = &mut host {
                            h.frame_receive(&json, buffers, &origin, source_name.as_deref());
                        }
                    }
                    ToFrame::Resize(w, h) => {
                        *size = (w, h);
                        dirty = true;
                        if let Some(host) = &mut host {
                            host.set_viewport(w as f32, h as f32);
                            host.dispatch(None, "resize", false, false);
                        }
                    }
                    ToFrame::Close => return None,
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
        if let Some(h) = &mut host {
            h.run_timers();
        }
    }
}

enum Clicked {
    /// Handled in the document (or nothing to do).
    Here,
    /// The frame goes to this address.
    Go(Url),
    /// The whole page goes to this address.
    Top(Url),
}

/// A click on `node`: the pointer and click events for the document's
/// scripts, then what a click does by itself (form controls, links).
fn click(page: &mut crate::Page, host: Option<&mut ScriptHost>, node: NodeId, x: f32, y: f32, focus: &mut Option<NodeId>, sandbox: crate::csp::IframeSandbox) -> Clicked {
    let link_of = |dom: &slop_html::Document, base: &Url| {
        let anchor = std::iter::successors(Some(node), |&n| dom.parent(n)).find(|&n| dom.element(n).is_some_and(|e| e.is_html("a") && e.attr("href").is_some()))?;
        let href = dom.attribute(anchor, "href")?.trim().to_string();
        if href.to_ascii_lowercase().starts_with("javascript:") {
            return None;
        }
        let target = dom.attribute(anchor, "target").unwrap_or("").to_ascii_lowercase();
        Some((base.join(&href).ok()?, matches!(target.as_str(), "_top" | "_parent" | "_blank")))
    };
    let go = |(url, top): (Url, bool)| if top { Clicked::Top(url) } else { Clicked::Go(url) };
    let Some(h) = host else {
        // No scripts: the document as it was loaded.
        return match forms::click(&mut page.dom, node) {
            forms::Action::Focus(control) => {
                *focus = Some(control);
                Clicked::Here
            }
            forms::Action::Submit { form, submitter } => {
                if !sandbox.allow_forms {
                    return Clicked::Here;
                }
                forms::submission(&page.dom, &page.base, &page.url, form, submitter).filter(|s| s.post.is_none()).map_or(Clicked::Here, |s| Clicked::Go(s.url))
            }
            forms::Action::Changed(_) => Clicked::Here,
            forms::Action::Select(control) => {
                forms::cycle_select(&mut page.dom, control);
                Clicked::Here
            }
            forms::Action::FilePicker(_) => Clicked::Here,
            forms::Action::None => link_of(&page.dom, &page.base).map_or(Clicked::Here, go),
        };
    };
    let init = |buttons: u16, detail: u32| UiInit { x, y, buttons, detail, ..Default::default() };
    for (kind, buttons) in [("pointerdown", 1), ("mousedown", 1), ("pointerup", 0), ("mouseup", 0)] {
        h.dispatch_ui(Some(node), kind, &init(buttons, 1));
    }
    if !h.dispatch_ui(Some(node), "click", &init(0, 1)) {
        return Clicked::Here;
    }
    match h.with_dom_mut(|dom| forms::click(dom, node)) {
        forms::Action::Focus(control) => *focus = Some(control),
        forms::Action::Changed(control) => {
            // A <label> forwards the click to its control.
            if !std::iter::successors(Some(node), |&n| h.dom().parent(n)).any(|n| n == control) {
                h.dispatch(Some(control), "click", true, false);
            }
            h.dispatch(Some(control), "input", true, false);
            h.dispatch(Some(control), "change", true, false);
        }
        forms::Action::Select(control) => {
            if h.with_dom_mut(|dom| forms::cycle_select(dom, control)) {
                h.dispatch(Some(control), "input", true, false);
                h.dispatch(Some(control), "change", true, false);
            }
        }
        forms::Action::FilePicker(_) => {}
        forms::Action::Submit { form, submitter } => {
            if sandbox.allow_forms {
                h.submit_form(form, submitter);
            }
        }
        forms::Action::None if h.media_click(node) => {}
        forms::Action::None => {
            let link = link_of(&h.dom(), &page.base);
            if let Some(link) = link {
                return go(link);
            }
        }
    }
    Clicked::Here
}

/// A key typed while `field` of the frame has the keyboard. Returns where
/// the frame goes when Enter submits a form of a document without scripts.
fn type_key(page: &mut crate::Page, mut host: Option<&mut ScriptHost>, field: NodeId, key: Key, focus: &mut Option<NodeId>) -> Option<Url> {
    let read = |dom: &slop_html::Document| (forms::value(dom, field), dom.element(field).is_some_and(|e| e.is_html("textarea")));
    let (mut value, multiline) = match &host {
        Some(h) => read(&h.dom()),
        None => read(&page.dom),
    };
    match key {
        Key::Text(text) => value.push_str(&text),
        Key::Backspace => {
            value.pop();
        }
        Key::Enter if multiline => value.push('\n'),
        Key::Enter => {
            *focus = None;
            return match host {
                Some(h) => {
                    // Implicit submission clicks the default button, which listeners can cancel.
                    let form = forms::form_of(&h.dom(), field);
                    let how = form.and_then(|form| forms::implicit_submission(&h.dom(), form).map(|button| (form, button)));
                    match how {
                        Some((form, Some(button))) => {
                            if h.dispatch(Some(button), "click", true, true) {
                                h.submit_form(form, Some(button));
                            }
                        }
                        Some((form, None)) => h.submit_form(form, None),
                        None => {}
                    }
                    None
                }
                None => {
                    let form = forms::form_of(&page.dom, field)?;
                    let button = forms::implicit_submission(&page.dom, form)?;
                    forms::submission(&page.dom, &page.base, &page.url, form, button).filter(|s| s.post.is_none()).map(|s| s.url)
                }
            };
        }
    }
    match host.as_mut() {
        Some(h) => {
            h.with_dom_mut(|dom| forms::set_value(dom, field, &value));
            h.dispatch(Some(field), "input", true, false);
        }
        None => forms::set_value(&mut page.dom, field, &value),
    }
    None
}
