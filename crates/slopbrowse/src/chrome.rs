//! Modern browser chrome rendering, hit-testing, hover states, tooltips,
//! toasts, floating find bar, site/adblock popover, grouped menus, and
//! enhanced console/timings panels.

use crate::icons::{Icon, IconCache};
use crate::menu::{Command, Menu, ZoomHit};
use crate::profile::SuggestionKind;
use crate::theme::{Metrics, Theme};
use crate::view::{self, AddressGeometry, BarAction, BarGeometry, Button, ScaledImages, TimingRow};
use slop_gfx::{Canvas, Color, FontLibrary};
use slop_image::Image;
use std::collections::HashMap;
use winit::window::CursorIcon;

/// A rectangle in device pixels `(x, y, w, h)`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        self.w > 0.0 && self.h > 0.0 && px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Cached masks, icons and scaled favicons used by chrome painting.
#[derive(Default)]
pub struct ChromeCache {
    pub icons: IconCache,
    pub masks: ScaledImages,
    favicons: HashMap<(usize, u32), Image>,
}

impl ChromeCache {
    fn scaled_favicon(&mut self, img: &Image, px: u32) -> &Image {
        let key = (img.rgba.as_ptr() as usize, px);
        if self.favicons.len() > 128 && !self.favicons.contains_key(&key) {
            self.favicons.clear();
        }
        self.favicons.entry(key).or_insert_with(|| {
            if img.width == px && img.height == px {
                img.clone()
            } else {
                img.resize(px, px)
            }
        })
    }
}

/// What chrome element the mouse cursor is currently hovering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChromeHover {
    #[default]
    None,
    Tab(usize),
    TabClose(usize),
    TabAudio(usize),
    NewTab,
    TabOverflowLeft,
    TabOverflowRight,
    SidebarToggle,
    SidebarCollapse,
    SidebarAutoHide,
    Nav(Button),
    Address,
    Adblock,
    Zoom,
    Star,
    LoadInfo,
    Bug,
    Menu,
    FindInput,
    FindPrev,
    FindNext,
    FindClose,
    DownloadBtn(BarAction),
    ConsoleClear,
    ConsoleClose,
    ConsoleResize,
    SiteToggleAdblock,
    SiteToggleJs,
    SiteToggleImages,
    SiteZapper,
    SiteHardReload,
    SiteShowErrors,
    PaletteRow(usize),
}

impl ChromeHover {
    pub fn cursor(self) -> CursorIcon {
        match self {
            ChromeHover::None => CursorIcon::Default,
            ChromeHover::Address | ChromeHover::FindInput => CursorIcon::Text,
            ChromeHover::ConsoleResize => CursorIcon::NsResize,
            _ => CursorIcon::Pointer,
        }
    }
}

/// Information about a single tab for rendering the tab strip.
pub struct TabView<'a> {
    pub title: &'a str,
    pub pinned: bool,
    pub loading: bool,
    pub audible: bool,
    pub muted: bool,
    pub duplicate: crate::tab_duplicates::DuplicateKind,
    pub favicon: Option<&'a Image>,
}

/// All inputs required to paint the top chrome (tab strip + toolbar).
pub struct ChromeState<'a> {
    pub tabs: &'a [TabView<'a>],
    pub active: usize,
    pub dragging_tab: Option<usize>,
    pub spinner_frame: u8,
    pub can_back: bool,
    pub can_forward: bool,
    pub address: &'a str,
    pub edit: Option<&'a crate::lineedit::LineEdit>,
    pub bookmarked: Option<bool>,
    pub loading: bool,
    pub zoom: f32,
    pub zoom_text_only: bool,
    pub progress: Option<f32>,
    pub info: &'a str,
    pub info_alert: bool,
    pub error_count: u64,
    pub show_load_stats: bool,
    pub adblock_enabled: bool,
    pub adblock_paused: bool,
    pub adblock_blocked: u64,
    pub is_web_page: bool,
    pub menu_open: bool,
    /// True while hovering/highlighting `CloseDuplicateTabs` in a menu or the
    /// command palette so every closable duplicate tab lights up in preview.
    pub preview_close_duplicates: bool,
    pub update_available: bool,
    pub site_popover_open: bool,
    pub hover: ChromeHover,
    pub pressed: Option<ChromeHover>,
    pub theme: Theme,
    pub metrics: Metrics,
    /// True on the GPU path: skips rasterising the animated tab spinner and
    /// loading progress bar into the CPU toolbar texture (drawn natively on GPU
    /// instead so the toolbar texture stays cached across loading frames).
    pub gpu_loading_overlay: bool,
    /// Optional vertical tab sidebar enabled (moves tabs to left sidebar; top
    /// tab strip is omitted).
    pub vertical_tabs: bool,
    /// Sidebar layout mode (`Expanded`, `Collapsed`, or `AutoHide`).
    pub vertical_tabs_mode: crate::settings::VerticalTabsMode,
    /// Whether the vertical sidebar is currently visible (always true for
    /// `Expanded`/`Collapsed`, and true while hover/toggle-revealed in `AutoHide`).
    pub sidebar_revealed: bool,
    /// Scroll offset (CSS px) of the vertical regular-tab list.
    pub vertical_tab_scroll: f32,
}

/// Content hash for GPU toolbar texture caching: identical hash means the top
/// chrome pixels have not changed and do not need re-rasterisation or upload.
pub fn chrome_hash(state: &ChromeState, width: u32, scale: f32) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    width.hash(&mut h);
    scale.to_bits().hash(&mut h);
    state.vertical_tabs.hash(&mut h);
    state.vertical_tabs_mode.hash(&mut h);
    state.sidebar_revealed.hash(&mut h);
    if !state.vertical_tabs {
        state.tabs.len().hash(&mut h);
        for t in state.tabs {
            t.title.hash(&mut h);
            t.pinned.hash(&mut h);
            t.loading.hash(&mut h);
            t.audible.hash(&mut h);
            t.muted.hash(&mut h);
            t.duplicate.hash(&mut h);
            t.favicon.map(|f| f.rgba.as_ptr() as usize).hash(&mut h);
        }
        state.active.hash(&mut h);
        state.dragging_tab.hash(&mut h);
        if !state.gpu_loading_overlay && state.tabs.iter().any(|t| t.loading) {
            state.spinner_frame.hash(&mut h);
        }
        state.preview_close_duplicates.hash(&mut h);
    }
    state.can_back.hash(&mut h);
    state.can_forward.hash(&mut h);
    state.address.hash(&mut h);
    if let Some(e) = state.edit {
        1u8.hash(&mut h);
        e.text().hash(&mut h);
        e.caret().hash(&mut h);
        e.selection().hash(&mut h);
    } else {
        0u8.hash(&mut h);
    }
    state.bookmarked.hash(&mut h);
    state.loading.hash(&mut h);
    state.zoom.to_bits().hash(&mut h);
    state.zoom_text_only.hash(&mut h);
    if !state.gpu_loading_overlay {
        state.progress.map(f32::to_bits).hash(&mut h);
    }
    state.info.hash(&mut h);
    state.info_alert.hash(&mut h);
    state.error_count.hash(&mut h);
    state.show_load_stats.hash(&mut h);
    state.adblock_enabled.hash(&mut h);
    state.adblock_paused.hash(&mut h);
    state.adblock_blocked.hash(&mut h);
    state.is_web_page.hash(&mut h);
    state.menu_open.hash(&mut h);
    state.update_available.hash(&mut h);
    state.site_popover_open.hash(&mut h);
    std::mem::discriminant(&state.hover).hash(&mut h);
    if !state.vertical_tabs
        && let ChromeHover::Tab(i) | ChromeHover::TabClose(i) | ChromeHover::TabAudio(i) = state.hover
    {
        i.hash(&mut h);
    } else if let ChromeHover::Nav(b) = state.hover {
        (b as u8).hash(&mut h);
    }
    state.pressed.is_some().hash(&mut h);
    state.theme.mode.hash(&mut h);
    state.metrics.total_height.to_bits().hash(&mut h);
    state.metrics.bar_height.to_bits().hash(&mut h);
    h.finish()
}

/// Content hash for GPU vertical-tab sidebar texture caching.
pub fn sidebar_hash(state: &ChromeState, panel_w: u32, panel_h: u32, scale: f32) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    panel_w.hash(&mut h);
    panel_h.hash(&mut h);
    scale.to_bits().hash(&mut h);
    state.vertical_tabs.hash(&mut h);
    state.vertical_tabs_mode.hash(&mut h);
    state.sidebar_revealed.hash(&mut h);
    state.vertical_tab_scroll.to_bits().hash(&mut h);
    state.tabs.len().hash(&mut h);
    for t in state.tabs {
        t.title.hash(&mut h);
        t.pinned.hash(&mut h);
        t.loading.hash(&mut h);
        t.audible.hash(&mut h);
        t.muted.hash(&mut h);
        t.duplicate.hash(&mut h);
        t.favicon.map(|f| f.rgba.as_ptr() as usize).hash(&mut h);
    }
    state.active.hash(&mut h);
    state.dragging_tab.hash(&mut h);
    if !state.gpu_loading_overlay && state.tabs.iter().any(|t| t.loading) {
        state.spinner_frame.hash(&mut h);
    }
    state.preview_close_duplicates.hash(&mut h);
    let sb_hover = match state.hover {
        ChromeHover::Tab(i) => (1u8, i),
        ChromeHover::TabClose(i) => (2, i),
        ChromeHover::TabAudio(i) => (3, i),
        ChromeHover::NewTab => (4, 0),
        ChromeHover::SidebarCollapse => (5, 0),
        ChromeHover::SidebarAutoHide => (6, 0),
        _ => (0, 0),
    };
    sb_hover.hash(&mut h);
    let sb_press = matches!(
        state.pressed,
        Some(ChromeHover::NewTab | ChromeHover::SidebarCollapse | ChromeHover::SidebarAutoHide)
    );
    sb_press.hash(&mut h);
    state.theme.mode.hash(&mut h);
    state.metrics.sidebar_row_h.to_bits().hash(&mut h);
    h.finish()
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FindGeometry {
    #[allow(dead_code)]
    pub card: Rect,
    pub input: Rect,
    pub prev: Rect,
    pub next: Rect,
    pub close: Rect,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SitePopoverGeometry {
    pub card: Rect,
    pub toggle_adblock: Rect,
    pub toggle_js: Rect,
    pub toggle_images: Rect,
    pub zapper: Rect,
    pub hard_reload: Rect,
    pub show_errors: Option<Rect>,
}

#[derive(Clone, Debug, Default)]
pub struct PaletteGeometry {
    pub card: Rect,
    pub rows: Vec<(usize, Rect)>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ConsoleGeometry {
    pub panel: Rect,
    pub resize: Rect,
    pub clear: Rect,
    pub close: Rect,
}

/// Hit-test geometry recorded during chrome painting.
#[derive(Default)]
pub struct ChromeGeometry {
    pub tabs: Vec<(usize, Rect, Option<Rect>)>,
    /// Spinner icon boxes for tabs that are currently loading (rendered natively
    /// on GPU when `gpu_loading_overlay` is set).
    pub loading_spinners: Vec<Rect>,
    pub tab_audio: Vec<(usize, Rect)>,
    pub new_tab: Rect,
    pub overflow_left: Option<Rect>,
    pub overflow_right: Option<Rect>,
    pub sidebar_toggle: Option<Rect>,
    pub sidebar_rect: Option<Rect>,
    pub sidebar_collapse: Option<Rect>,
    pub sidebar_autohide: Option<Rect>,
    pub sidebar_tab_list_rect: Option<Rect>,
    pub sidebar_max_scroll: f32,
    pub sidebar_floating: bool,
    pub nav: [(Button, Rect); 3],
    pub address: AddressGeometry,
    pub field_rect: Rect,
    pub adblock: Option<Rect>,
    pub zoom: Option<Rect>,
    pub star: Option<Rect>,
    pub info: Option<Rect>,
    pub bug: Rect,
    pub menu: Rect,
    pub find: Option<FindGeometry>,
    pub site_popover: Option<SitePopoverGeometry>,
    pub palette: Option<PaletteGeometry>,
    pub console: Option<ConsoleGeometry>,
    pub download_bar: BarGeometry,
    pub toolbar_bottom: f32,
}

impl ChromeGeometry {
    /// Identify which chrome element `(x, y)` (in device pixels) is over.
    pub fn hit(&self, x: f32, y: f32) -> ChromeHover {
        // Floating overlays sit above the page & toolbar.
        if let Some(pal) = &self.palette {
            for &(idx, r) in &pal.rows {
                if r.contains(x, y) {
                    return ChromeHover::PaletteRow(idx);
                }
            }
            if pal.card.contains(x, y) {
                return ChromeHover::None;
            }
        }
        if let Some(pop) = self.site_popover {
            if pop.toggle_adblock.contains(x, y) {
                return ChromeHover::SiteToggleAdblock;
            }
            if pop.toggle_js.contains(x, y) {
                return ChromeHover::SiteToggleJs;
            }
            if pop.toggle_images.contains(x, y) {
                return ChromeHover::SiteToggleImages;
            }
            if pop.zapper.contains(x, y) {
                return ChromeHover::SiteZapper;
            }
            if pop.hard_reload.contains(x, y) {
                return ChromeHover::SiteHardReload;
            }
            if pop.show_errors.is_some_and(|r| r.contains(x, y)) {
                return ChromeHover::SiteShowErrors;
            }
            if pop.card.contains(x, y) {
                return ChromeHover::None;
            }
        }
        if let Some(find) = self.find {
            if find.close.contains(x, y) {
                return ChromeHover::FindClose;
            }
            if find.next.contains(x, y) {
                return ChromeHover::FindNext;
            }
            if find.prev.contains(x, y) {
                return ChromeHover::FindPrev;
            }
            if find.input.contains(x, y) {
                return ChromeHover::FindInput;
            }
        }
        if let Some(con) = self.console {
            if con.resize.contains(x, y) {
                return ChromeHover::ConsoleResize;
            }
            if con.close.contains(x, y) {
                return ChromeHover::ConsoleClose;
            }
            if con.clear.contains(x, y) {
                return ChromeHover::ConsoleClear;
            }
        }
        if let Some(Some(action)) = self.download_bar.hit(x, y) {
            return ChromeHover::DownloadBtn(action);
        }
        // Tab strip / vertical sidebar
        if self.sidebar_collapse.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::SidebarCollapse;
        }
        if self.sidebar_autohide.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::SidebarAutoHide;
        }
        if self.overflow_left.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::TabOverflowLeft;
        }
        if self.overflow_right.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::TabOverflowRight;
        }
        for &(idx, rect) in &self.tab_audio {
            if rect.contains(x, y) {
                return ChromeHover::TabAudio(idx);
            }
        }
        for &(idx, rect, close) in &self.tabs {
            if close.is_some_and(|c| c.contains(x, y)) {
                return ChromeHover::TabClose(idx);
            }
            if rect.contains(x, y) {
                return ChromeHover::Tab(idx);
            }
        }
        if self.new_tab.contains(x, y) {
            return ChromeHover::NewTab;
        }
        // Toolbar row
        if self.sidebar_toggle.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::SidebarToggle;
        }
        for &(btn, rect) in &self.nav {
            if rect.contains(x, y) {
                return ChromeHover::Nav(btn);
            }
        }
        if self.adblock.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::Adblock;
        }
        if self.zoom.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::Zoom;
        }
        if self.star.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::Star;
        }
        if self.field_rect.contains(x, y) {
            return ChromeHover::Address;
        }
        if self.info.is_some_and(|r| r.contains(x, y)) {
            return ChromeHover::LoadInfo;
        }
        if self.bug.contains(x, y) {
            return ChromeHover::Bug;
        }
        if self.menu.contains(x, y) {
            return ChromeHover::Menu;
        }
        ChromeHover::None
    }
}

/// Tooltip label for the currently hovered chrome item.
pub fn tooltip_for(hover: ChromeHover, state: &ChromeState) -> Option<String> {
    match hover {
        ChromeHover::Nav(Button::Back) => Some("Bakåt (Alt+← · Högerklick för historik)".into()),
        ChromeHover::Nav(Button::Forward) => Some("Framåt (Alt+→ · Högerklick för historik)".into()),
        ChromeHover::Nav(Button::Reload) => Some(if state.loading { "Stoppa inläsning (Esc)" } else { "Läs in sidan igen (F5)" }.into()),
        ChromeHover::NewTab => Some("Ny flik (Ctrl+T)".into()),
        ChromeHover::TabClose(_) => Some("Stäng flik (Ctrl+W)".into()),
        ChromeHover::TabAudio(i) => state.tabs.get(i).map(|t| {
            if t.muted {
                "Slå på ljud i flik".into()
            } else {
                "Stäng av ljud i flik".into()
            }
        }),
        ChromeHover::TabOverflowLeft | ChromeHover::TabOverflowRight => Some("Visa alla öppna flikar (Ctrl+Skift+A)".into()),
        ChromeHover::SidebarToggle => Some(match state.vertical_tabs_mode {
            crate::settings::VerticalTabsMode::Expanded => "Fäll ihop sidopanel till ikonrad".into(),
            crate::settings::VerticalTabsMode::Collapsed => "Fäll ut sidopanel med fliknamn".into(),
            crate::settings::VerticalTabsMode::AutoHide => {
                if state.sidebar_revealed {
                    "Dölj sidopanel".into()
                } else {
                    "Visa vertikal flikrad".into()
                }
            }
        }),
        ChromeHover::SidebarCollapse => Some(match state.vertical_tabs_mode {
            crate::settings::VerticalTabsMode::Collapsed => "Fäll ut sidopanel".into(),
            _ => "Fäll ihop till ikonrad".into(),
        }),
        ChromeHover::SidebarAutoHide => Some(match state.vertical_tabs_mode {
            crate::settings::VerticalTabsMode::AutoHide => "Fäst sidopanel (sluta dölja automatiskt)".into(),
            _ => "Dölj sidopanel automatiskt vid utgång".into(),
        }),
        ChromeHover::Tab(i) => state.tabs.get(i).map(|t| match t.duplicate {
            crate::tab_duplicates::DuplicateKind::None => t.title.to_string(),
            crate::tab_duplicates::DuplicateKind::Kept { copies, .. } => {
                format!("{} — dubblettflik ({copies} kopior, behålls vid rensning)", t.title)
            }
            crate::tab_duplicates::DuplicateKind::Closable { copies, .. } => {
                format!("{} — dubblettflik ({copies} kopior, stängs av ”Stäng dubblettflikar”)", t.title)
            }
        }),
        ChromeHover::Star => Some(match state.bookmarked {
            Some(true) => "Ta bort bokmärke (Ctrl+D)".into(),
            _ => "Bokmärk den här sidan (Ctrl+D)".into(),
        }),
        ChromeHover::Adblock => Some(if !state.adblock_enabled {
            "Annonsblockerare avstängd".into()
        } else if state.adblock_paused {
            "Annonsblockerare pausad på den här sajten — klicka för att ändra".into()
        } else if state.adblock_blocked > 0 {
            format!("{} blockerade annonser/spårare — klicka för inställningar", state.adblock_blocked)
        } else {
            "Annonsblockerare aktiv — klicka för sidinformation".into()
        }),
        ChromeHover::Zoom => Some(if state.zoom_text_only {
            format!("Textzoom {:.0} % — klicka för att återställa (Ctrl+0)", state.zoom * 100.0)
        } else {
            format!("Zoom {:.0} % — klicka för att återställa (Ctrl+0)", state.zoom * 100.0)
        }),
        ChromeHover::LoadInfo => Some("Klicka för att se sidans fel och blockerade förfrågningar".into()),
        ChromeHover::Bug => Some("Rapportera bugg (Ctrl+Skift+B)".into()),
        ChromeHover::Menu => Some(if state.update_available { "Meny — ny uppdatering finns".into() } else { "Meny".into() }),
        ChromeHover::FindPrev => Some("Föregående träff (Skift+Enter)".into()),
        ChromeHover::FindNext => Some("Nästa träff (Enter)".into()),
        ChromeHover::FindClose => Some("Stäng sökning (Esc)".into()),
        ChromeHover::ConsoleClear => Some("Rensa konsolen".into()),
        ChromeHover::ConsoleClose => Some("Stäng konsolen (F12)".into()),
        _ => None,
    }
}

fn fill_rrect(canvas: &mut Canvas, cache: &mut ChromeCache, r: Rect, radii: [i32; 4], color: Color, alpha: u8) {
    let (x0, y0, w, h) = (r.x.round() as i32, r.y.round() as i32, r.w.round() as i32, r.h.round() as i32);
    if w > 0 && h > 0 {
        view::paint_round_rect(canvas, &mut cache.masks, x0, y0, w, h, radii, color, alpha);
    }
}

fn stroke_rrect(canvas: &mut Canvas, cache: &mut ChromeCache, r: Rect, radii: [i32; 4], width: i32, color: Color, alpha: u8) {
    let (x0, y0, w, h) = (r.x.round() as i32, r.y.round() as i32, r.w.round() as i32, r.h.round() as i32);
    if w > 0 && h > 0 {
        view::paint_round_border(canvas, &mut cache.masks, x0, y0, w, h, radii, [width; 4], color, alpha);
    }
}

fn shadow_rrect(canvas: &mut Canvas, cache: &mut ChromeCache, r: Rect, radii: [i32; 4], dx: i32, dy: i32, blur: i32, theme: &Theme) {
    let (x0, y0, w, h) = (r.x.round() as i32, r.y.round() as i32, r.w.round() as i32, r.h.round() as i32);
    if w > 0 && h > 0 {
        view::paint_shadow(canvas, &mut cache.masks, x0, y0, w, h, radii, dx, dy, blur, 0, theme.shadow_color, theme.shadow_alpha);
    }
}

const PINNED_TAB_W: f32 = 38.0;
const TAB_MIN_W: f32 = 115.0;
const TAB_MAX_W: f32 = 220.0;
const NEW_TAB_W: f32 = 30.0;

fn paint_tabs(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, state: &ChromeState, scale: f32, geo: &mut ChromeGeometry) {
    let s = scale;
    let t = &state.theme;
    let m = state.metrics;
    let strip_h = (m.tab_height * s).round();
    canvas.fill_rect(0, 0, canvas.width as i32, strip_h as i32, t.strip_bg);

    geo.tabs.clear();
    geo.loading_spinners.clear();
    geo.tab_audio.clear();
    geo.overflow_left = None;
    geo.overflow_right = None;

    let pinned_indices: Vec<usize> = state.tabs.iter().enumerate().filter(|(_, tb)| tb.pinned).map(|(i, _)| i).collect();
    let regular_indices: Vec<usize> = state.tabs.iter().enumerate().filter(|(_, tb)| !tb.pinned).map(|(i, _)| i).collect();

    let win_w = canvas.width as f32 / s;
    let mut x_css = 6.0f32;
    let tab_top_css = 3.0f32;
    let tab_h_css = (m.tab_height - tab_top_css).max(16.0);
    let r_top = (m.tab_radius * s).round() as i32;
    let ui = view::ui_font(fonts);
    let size = (if m.tab_height < 28.0 { 11.8 } else { 12.5 }) * s;
    let hovered_dup_group = if state.preview_close_duplicates {
        None
    } else {
        match state.hover {
            ChromeHover::Tab(hi) | ChromeHover::TabClose(hi) | ChromeHover::TabAudio(hi) => {
                state.tabs.get(hi).and_then(|tb| tb.duplicate.group())
            }
            _ => None,
        }
    };

    // 1. Pinned tabs on the left (compact favicon-only).
    for &idx in &pinned_indices {
        let tab = &state.tabs[idx];
        let is_active = idx == state.active;
        let is_hover = state.hover == ChromeHover::Tab(idx) || state.hover == ChromeHover::TabAudio(idx);
        let group_linked = hovered_dup_group.is_some() && tab.duplicate.group() == hovered_dup_group;
        let rect = Rect::new(x_css * s, tab_top_css * s, PINNED_TAB_W * s, tab_h_css * s);
        if is_active {
            fill_rrect(canvas, cache, rect, [r_top, r_top, 0, 0], t.tab_active_bg, 255);
            // Subtle accent cap on pinned active tab.
            fill_rrect(canvas, cache, Rect::new(rect.x + 8.0 * s, rect.y, rect.w - 16.0 * s, (2.5 * s).max(2.0),), [2; 4], if group_linked { t.warning } else { t.accent }, 255);
        } else if is_hover || group_linked {
            let hr = Rect::new(rect.x + 1.0 * s, rect.y + 1.0 * s, rect.w - 2.0 * s, rect.h - 3.0 * s);
            fill_rrect(canvas, cache, hr, [r_top - 1; 4], if group_linked && !is_hover { t.warning_soft } else { t.tab_hover_bg }, 255);
        }
        if tab.audible || tab.muted {
            let icon = if tab.muted { Icon::VolumeOff } else { Icon::VolumeOn };
            let col = if tab.muted { t.muted } else { t.accent };
            let badge = Rect::new(rect.x + (rect.w - 18.0 * s) / 2.0, rect.y + (rect.h - 18.0 * s) / 2.0, 18.0 * s, 18.0 * s);
            if state.hover == ChromeHover::TabAudio(idx) {
                fill_rrect(canvas, cache, badge, [(9.0 * s) as i32; 4], t.btn_active, 255);
            }
            cache.icons.draw(canvas, icon, badge.x, badge.y, badge.w, badge.h, 13.0 * s, col, 255);
            geo.tab_audio.push((idx, badge));
        } else if tab.loading && state.gpu_loading_overlay {
            geo.loading_spinners.push(rect);
        } else {
            draw_tab_icon(canvas, cache, tab, rect.x, rect.y, rect.w, rect.h, state.spinner_frame, s, t, is_active);
        }
        if tab.duplicate.is_duplicate() {
            let dot = (5.5 * s).round().max(4.0);
            let halo = dot + (2.0 * s).round().max(2.0);
            let cx = rect.x + rect.w - 6.5 * s;
            let cy = rect.y + 6.5 * s;
            let halo_col = if is_active {
                t.tab_active_bg
            } else if is_hover {
                t.tab_hover_bg
            } else if group_linked {
                t.warning_soft
            } else {
                t.strip_bg
            };
            fill_rrect(canvas, cache, Rect::new(cx - halo / 2.0, cy - halo / 2.0, halo, halo), [(halo / 2.0).round() as i32; 4], halo_col, 255);
            fill_rrect(canvas, cache, Rect::new(cx - dot / 2.0, cy - dot / 2.0, dot, dot), [(dot / 2.0).round() as i32; 4], t.warning, 255);
        }
        geo.tabs.push((idx, rect, None));
        x_css += PINNED_TAB_W + 2.0;
    }
    if !pinned_indices.is_empty() && !regular_indices.is_empty() {
        canvas.fill_rect((x_css * s) as i32, (8.0 * s) as i32, s.max(1.0) as i32, ((m.tab_height - 14.0).max(8.0) * s) as i32, t.tab_sep);
        x_css += 6.0;
    }

    // 2. Regular tabs with minimum width & scrolling overflow.
    let reg_count = regular_indices.len();
    if reg_count > 0 {
        let room = (win_w - x_css - NEW_TAB_W - 14.0).max(TAB_MIN_W);
        let tw = (room / reg_count as f32).clamp(TAB_MIN_W.min(room), TAB_MAX_W);
        let fit = ((room / tw).floor() as usize).max(1).min(reg_count);
        let active_pos = regular_indices.iter().position(|&i| i == state.active).unwrap_or(0);
        let first = active_pos.saturating_sub(fit / 2).min(reg_count - fit);
        let after = reg_count - first - fit;

        if first > 0 {
            let label = format!("+{first}");
            let lw = fonts.get(ui).measure(&label, 11.0 * s) + 12.0 * s;
            let pill = Rect::new(x_css * s, (tab_top_css + 3.0) * s, lw, (tab_h_css - 6.0) * s);
            let hovered = state.hover == ChromeHover::TabOverflowLeft;
            fill_rrect(canvas, cache, pill, [6 * s as i32; 4], if hovered { t.accent } else { t.accent_soft }, 255);
            let font = fonts.get(ui);
            let baseline = pill.y + pill.h / 2.0 + 11.0 * s * 0.35;
            font.draw(canvas, &label, pill.x + 6.0 * s, baseline, 11.0 * s, if hovered { 0xffffff } else { t.accent_text });
            geo.overflow_left = Some(pill);
            x_css += lw / s + 4.0;
        }

        // Recompute room if overflow pills took space.
        let overflow_right_reserve = if after > 0 { 36.0 } else { 0.0 };
        let eff_room = (win_w - x_css - NEW_TAB_W - 12.0 - overflow_right_reserve).max(TAB_MIN_W);
        let tw = (eff_room / fit as f32).clamp(TAB_MIN_W.min(eff_room), TAB_MAX_W);

        for (slot, &idx) in regular_indices.iter().skip(first).take(fit).enumerate() {
            let tab = &state.tabs[idx];
            let is_active = idx == state.active;
            let is_hover = state.hover == ChromeHover::Tab(idx) || state.hover == ChromeHover::TabClose(idx) || state.hover == ChromeHover::TabAudio(idx);
            let is_dragged = state.dragging_tab == Some(idx);
            let close_preview = state.preview_close_duplicates && tab.duplicate.is_closable();
            let group_linked = hovered_dup_group.is_some() && tab.duplicate.group() == hovered_dup_group;
            let rect = Rect::new(x_css * s, tab_top_css * s, tw * s, tab_h_css * s);

            if is_active {
                fill_rrect(canvas, cache, rect, [r_top, r_top, 0, 0], t.tab_active_bg, 255);
                if is_dragged {
                    fill_rrect(canvas, cache, Rect::new(rect.x + 4.0 * s, rect.y, rect.w - 8.0 * s, (2.5 * s).max(2.0)), [2; 4], t.tab_drag_ring, 255);
                } else if group_linked {
                    fill_rrect(canvas, cache, Rect::new(rect.x + 8.0 * s, rect.y, rect.w - 16.0 * s, (2.0 * s).max(2.0)), [2; 4], t.warning, 255);
                }
            } else {
                if close_preview {
                    let hr = Rect::new(rect.x + 2.0 * s, rect.y + 1.0 * s, rect.w - 4.0 * s, rect.h - 3.0 * s);
                    fill_rrect(canvas, cache, hr, [r_top - 1; 4], t.danger_soft, 255);
                } else if is_hover {
                    let hr = Rect::new(rect.x + 2.0 * s, rect.y + 1.0 * s, rect.w - 4.0 * s, rect.h - 3.0 * s);
                    fill_rrect(canvas, cache, hr, [r_top - 1; 4], t.tab_hover_bg, 255);
                } else if group_linked {
                    let hr = Rect::new(rect.x + 2.0 * s, rect.y + 1.0 * s, rect.w - 4.0 * s, rect.h - 3.0 * s);
                    fill_rrect(canvas, cache, hr, [r_top - 1; 4], t.warning_soft, 255);
                }
                if close_preview {
                    fill_rrect(canvas, cache, Rect::new(rect.x + 6.0 * s, rect.y, rect.w - 12.0 * s, (2.5 * s).max(2.0)), [2; 4], t.danger, 255);
                } else if tab.duplicate.is_closable() || group_linked {
                    fill_rrect(canvas, cache, Rect::new(rect.x + 8.0 * s, rect.y, rect.w - 16.0 * s, (2.0 * s).max(2.0)), [2; 4], t.warning, 255);
                }
                let next_is_active = regular_indices.get(first + slot + 1).is_some_and(|&n| n == state.active);
                if !is_hover && !close_preview && !group_linked && !next_is_active && slot + 1 < fit {
                    let sep_h = (m.tab_height * 0.44 * s).round() as i32;
                    let sep_y = ((m.tab_height * 0.30) * s).round() as i32;
                    canvas.fill_rect((rect.x + rect.w - 1.0) as i32, sep_y, s.max(1.0) as i32, sep_h, t.tab_sep);
                }
            }

            // Favicon or spinner
            let icon_box = Rect::new(rect.x + 8.0 * s, rect.y, 18.0 * s, rect.h);
            if tab.loading && state.gpu_loading_overlay {
                geo.loading_spinners.push(icon_box);
            } else {
                draw_tab_icon(canvas, cache, tab, icon_box.x, icon_box.y, icon_box.w, icon_box.h, state.spinner_frame, s, t, is_active);
            }

            // Close button (shown on active, hovered, or wide enough tabs)
            let close_sz = 18.0 * s;
            let close_rect = Rect::new(rect.x + rect.w - close_sz - 6.0 * s, rect.y + (rect.h - close_sz) / 2.0, close_sz, close_sz);
            let show_close = is_active || is_hover || tw >= 135.0;
            let show_audio = tab.audible || tab.muted;
            let mut text_right = if show_close { close_rect.x - 4.0 * s } else { rect.x + rect.w - 8.0 * s };
            if show_audio {
                let audio_sz = 18.0 * s;
                let audio_x = if show_close { close_rect.x - audio_sz - 2.0 * s } else { rect.x + rect.w - audio_sz - 6.0 * s };
                let audio_rect = Rect::new(audio_x, rect.y + (rect.h - audio_sz) / 2.0, audio_sz, audio_sz);
                let audio_hover = state.hover == ChromeHover::TabAudio(idx);
                if audio_hover {
                    fill_rrect(canvas, cache, audio_rect, [(audio_sz / 2.0) as i32; 4], t.btn_active, 255);
                }
                let icon = if tab.muted { Icon::VolumeOff } else { Icon::VolumeOn };
                let col = if tab.muted { t.muted } else { t.accent };
                cache.icons.draw(canvas, icon, audio_rect.x, audio_rect.y, audio_rect.w, audio_rect.h, 12.5 * s, col, 255);
                geo.tab_audio.push((idx, audio_rect));
                text_right = audio_rect.x - 4.0 * s;
            }

            // Duplicate-tab badge pill (×2, ×3, …) right of title, left of audio/close.
            if tab.duplicate.is_duplicate() {
                let badge_label = format!("×{}", tab.duplicate.copies());
                let badge_font_sz = 10.0 * s;
                let badge_w = fonts.get(ui).measure(&badge_label, badge_font_sz) + 8.0 * s;
                let badge_h = (15.0 * s).min(rect.h - 6.0 * s).max(11.0 * s);
                let badge_x = text_right - badge_w;
                if badge_x >= icon_box.x + icon_box.w + 20.0 * s {
                    let badge_rect = Rect::new(badge_x, rect.y + (rect.h - badge_h) / 2.0, badge_w, badge_h);
                    let br = [(badge_h / 2.0).round() as i32; 4];
                    let (pill_bg, pill_border, pill_fg) = if close_preview {
                        (t.danger, None, 0xffffff)
                    } else if tab.duplicate.is_closable() || group_linked {
                        (t.warning_soft, Some(t.warning), t.warning)
                    } else {
                        (t.warning_soft, None, t.warning)
                    };
                    fill_rrect(canvas, cache, badge_rect, br, pill_bg, 255);
                    if let Some(border_col) = pill_border {
                        stroke_rrect(canvas, cache, badge_rect, br, s.round().max(1.0) as i32, border_col, 255);
                    }
                    let font = fonts.get(ui);
                    let badge_baseline = badge_rect.y + badge_rect.h / 2.0 + badge_font_sz * 0.34;
                    font.draw(canvas, &badge_label, badge_rect.x + 4.0 * s, badge_baseline, badge_font_sz, pill_fg);
                    text_right = badge_rect.x - 4.0 * s;
                }
            }

            // Title text
            let font = fonts.get(ui);
            let baseline = rect.y + rect.h / 2.0 + size * 0.34;
            let title_col = if close_preview {
                t.danger
            } else if is_active {
                t.text
            } else {
                t.muted
            };
            font.draw_clipped(canvas, tab.title, icon_box.x + icon_box.w + 5.0 * s, baseline, size, title_col, text_right);

            if show_close {
                let close_hover = state.hover == ChromeHover::TabClose(idx);
                if close_hover {
                    fill_rrect(canvas, cache, close_rect, [(close_sz / 2.0) as i32; 4], t.btn_active, 255);
                }
                cache.icons.draw(canvas, Icon::Close, close_rect.x, close_rect.y, close_rect.w, close_rect.h, 11.0 * s, if close_hover { t.text } else { t.muted }, 255);
                geo.tabs.push((idx, rect, Some(close_rect)));
            } else {
                geo.tabs.push((idx, rect, None));
            }
            x_css += tw;
        }

        if after > 0 {
            x_css += 4.0;
            let label = format!("+{after}");
            let lw = fonts.get(ui).measure(&label, 11.0 * s) + 12.0 * s;
            let pill = Rect::new(x_css * s, (tab_top_css + 3.0) * s, lw, (tab_h_css - 6.0) * s);
            let hovered = state.hover == ChromeHover::TabOverflowRight;
            fill_rrect(canvas, cache, pill, [6 * s as i32; 4], if hovered { t.accent } else { t.accent_soft }, 255);
            let font = fonts.get(ui);
            let baseline = pill.y + pill.h / 2.0 + 11.0 * s * 0.35;
            font.draw(canvas, &label, pill.x + 6.0 * s, baseline, 11.0 * s, if hovered { 0xffffff } else { t.accent_text });
            geo.overflow_right = Some(pill);
            x_css += lw / s;
        }
    }

    // 3. New tab `+` button
    let plus_sz = (m.tab_height - 6.0).clamp(20.0, 26.0) * s;
    let plus_rect = Rect::new((x_css + 5.0) * s, (strip_h - plus_sz) / 2.0 + 1.0 * s, plus_sz, plus_sz);
    let plus_hover = state.hover == ChromeHover::NewTab;
    let plus_press = state.pressed == Some(ChromeHover::NewTab);
    if plus_press || plus_hover {
        fill_rrect(canvas, cache, plus_rect, [(plus_sz / 2.0) as i32; 4], if plus_press { t.btn_active } else { t.tab_hover_bg }, 255);
    }
    cache.icons.draw(canvas, Icon::Plus, plus_rect.x, plus_rect.y, plus_rect.w, plus_rect.h, 14.0 * s, if plus_hover { t.text } else { t.btn_icon }, 255);
    geo.new_tab = plus_rect;
}

#[allow(clippy::too_many_arguments)]
fn draw_tab_icon(canvas: &mut Canvas, cache: &mut ChromeCache, tab: &TabView, x: f32, y: f32, w: f32, h: f32, spinner_frame: u8, scale: f32, theme: &Theme, active: bool) {
    let px = (15.0 * scale).round() as u32;
    if tab.loading {
        cache.icons.draw(canvas, Icon::Spinner(spinner_frame), x, y, w, h, 15.0 * scale, theme.accent, 255);
    } else if let Some(img) = tab.favicon {
        let scaled = cache.scaled_favicon(img, px);
        let dx = (x + (w - px as f32) / 2.0).round() as i32;
        let dy = (y + (h - px as f32) / 2.0).round() as i32;
        canvas.draw_rgba(&scaled.rgba, scaled.width as usize, scaled.height as usize, dx, dy, if active { 255 } else { 225 });
    } else {
        cache.icons.draw(canvas, Icon::Globe, x, y, w, h, 14.0 * scale, if active { theme.muted } else { theme.btn_disabled }, 230);
    }
}

/// Paint the tab strip (when horizontal) and toolbar, recording exact hit-test
/// regions in `geo`. When `state.vertical_tabs` is true, tabs are painted by
/// [`paint_vertical_tabs_at`] instead and the toolbar gains a sidebar toggle.
pub fn paint_toolbar(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, state: &ChromeState, scale: f32, geo: &mut ChromeGeometry) {
    let s = scale;
    let t = &state.theme;
    let m = state.metrics;

    canvas.set_clip(None);
    if !state.vertical_tabs {
        paint_tabs(canvas, fonts, cache, state, scale, geo);
        geo.sidebar_toggle = None;
        geo.sidebar_rect = None;
        geo.sidebar_collapse = None;
        geo.sidebar_autohide = None;
        geo.sidebar_tab_list_rect = None;
        geo.sidebar_max_scroll = 0.0;
        geo.sidebar_floating = false;
    }

    let top = if state.vertical_tabs { 0.0 } else { (m.tab_height * s).round() };
    let height = (m.bar_height * s).round();
    let width = canvas.width as f32;
    geo.toolbar_bottom = top + height;

    canvas.fill_rect(0, top as i32, width as i32, height as i32, t.toolbar_bg);
    canvas.fill_rect(0, (top + height) as i32 - 1, width as i32, 1, t.toolbar_line);

    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);

    // Optional vertical-tabs sidebar toggle button on the far left of the toolbar.
    let btn_sz = (m.bar_height - 12.0).clamp(24.0, 32.0) * s;
    let btn_y = top + (height - btn_sz) / 2.0;
    let mut left_x = 8.0 * s;
    if state.vertical_tabs {
        let sb_rect = Rect::new(left_x, btn_y, btn_sz, btn_sz);
        let hovered = state.hover == ChromeHover::SidebarToggle;
        let pressed = state.pressed == Some(ChromeHover::SidebarToggle);
        let active_sb = state.sidebar_revealed && state.vertical_tabs_mode != crate::settings::VerticalTabsMode::Collapsed;
        if pressed || hovered {
            fill_rrect(canvas, cache, sb_rect, [(btn_sz / 2.0) as i32; 4], if pressed { t.btn_active } else { t.btn_hover }, 255);
        } else if active_sb {
            fill_rrect(canvas, cache, sb_rect, [(btn_sz / 2.0) as i32; 4], t.accent_soft, 150);
        }
        cache.icons.draw(
            canvas,
            Icon::Sidebar,
            sb_rect.x,
            sb_rect.y,
            sb_rect.w,
            sb_rect.h,
            16.0 * s,
            if active_sb || hovered { t.accent_text } else { t.btn_icon },
            255,
        );
        geo.sidebar_toggle = Some(sb_rect);
        left_x += btn_sz + 5.0 * s;
    }

    // Navigation buttons: Back, Forward, Reload/Stop
    let buttons = [Button::Back, Button::Forward, Button::Reload];
    for (i, btn) in buttons.iter().enumerate() {
        let (icon, enabled) = match btn {
            Button::Back => (Icon::Back, state.can_back),
            Button::Forward => (Icon::Forward, state.can_forward),
            Button::Reload => (if state.loading { Icon::Stop } else { Icon::Reload }, true),
        };
        let rect = Rect::new(left_x, btn_y, btn_sz, btn_sz);
        let hovered = enabled && state.hover == ChromeHover::Nav(*btn);
        let pressed = enabled && state.pressed == Some(ChromeHover::Nav(*btn));
        if pressed || hovered {
            fill_rrect(canvas, cache, rect, [(btn_sz / 2.0) as i32; 4], if pressed { t.btn_active } else { t.btn_hover }, 255);
        }
        cache.icons.draw(canvas, icon, rect.x, rect.y, rect.w, rect.h, 16.0 * s, if enabled { t.btn_icon } else { t.btn_disabled }, 255);
        geo.nav[i] = (*btn, rect);
        left_x += btn_sz + 3.0 * s;
    }

    // Right-side buttons: Menu (⋮), Bug icon, and optional Load Info / Error badge
    let mut right_x = width - 8.0 * s;
    let menu_rect = Rect::new(right_x - btn_sz, btn_y, btn_sz, btn_sz);
    let menu_hover = state.hover == ChromeHover::Menu;
    if state.menu_open || menu_hover {
        fill_rrect(canvas, cache, menu_rect, [(btn_sz / 2.0) as i32; 4], if state.menu_open { t.btn_active } else { t.btn_hover }, 255);
    }
    cache.icons.draw(canvas, Icon::MenuDots, menu_rect.x, menu_rect.y, menu_rect.w, menu_rect.h, 16.0 * s, t.btn_icon, 255);
    if state.update_available {
        let dot = (7.5 * s).round().max(5.0);
        let halo = dot + (2.5 * s).round().max(2.0);
        let cx = menu_rect.x + menu_rect.w - 6.0 * s;
        let cy = menu_rect.y + 6.5 * s;
        fill_rrect(canvas, cache, Rect::new(cx - halo / 2.0, cy - halo / 2.0, halo, halo), [(halo / 2.0).round() as i32; 4], t.toolbar_bg, 255);
        fill_rrect(canvas, cache, Rect::new(cx - dot / 2.0, cy - dot / 2.0, dot, dot), [(dot / 2.0).round() as i32; 4], t.accent, 255);
    }
    geo.menu = menu_rect;
    right_x = menu_rect.x - 4.0 * s;

    let bug_rect = Rect::new(right_x - btn_sz, btn_y, btn_sz, btn_sz);
    let bug_hover = state.hover == ChromeHover::Bug;
    let bug_press = state.pressed == Some(ChromeHover::Bug);
    if bug_press || bug_hover {
        fill_rrect(canvas, cache, bug_rect, [(btn_sz / 2.0) as i32; 4], if bug_press { t.btn_active } else { t.btn_hover }, 255);
    }
    cache.icons.draw(canvas, Icon::Bug, bug_rect.x, bug_rect.y, bug_rect.w, bug_rect.h, 15.5 * s, if bug_hover { t.danger } else { t.btn_icon }, 255);
    geo.bug = bug_rect;
    right_x = bug_rect.x - 6.0 * s;

    // Load stats / compact error pill
    geo.info = None;
    let info_size = 11.5 * s;
    if state.show_load_stats && !state.info.is_empty() {
        let max_info = (width * 0.42).max(140.0 * s);
        let (plain, alert) = match state.info.rsplit_once(" · ") {
            Some((rest, last)) if state.info_alert => (format!("{rest} · "), last),
            _ if state.info_alert => (String::new(), state.info),
            _ => (state.info.to_string(), ""),
        };
        let plain_w = fonts.get(ui).measure(&plain, info_size);
        let alert_w = if alert.is_empty() { 0.0 } else { fonts.get(ui_bold).measure(alert, info_size) };
        let text_w = (plain_w + alert_w).min(max_info);
        let pill_w = text_w + 18.0 * s;
        let pill_h = (24.0 * s).min(height - 10.0 * s);
        let pill = Rect::new(right_x - pill_w, top + (height - pill_h) / 2.0, pill_w, pill_h);
        let hover = state.hover == ChromeHover::LoadInfo;
        let bg = if state.info_alert { t.danger_soft } else if hover { t.btn_hover } else { t.field_bg };
        fill_rrect(canvas, cache, pill, [(pill_h / 2.0) as i32; 4], bg, 255);
        if hover {
            stroke_rrect(canvas, cache, pill, [(pill_h / 2.0) as i32; 4], s.round().max(1.0) as i32, if state.info_alert { t.danger } else { t.field_border }, 180);
        }
        let baseline = pill.y + pill.h / 2.0 + info_size * 0.35;
        let tx = pill.x + 9.0 * s;
        let limit = pill.x + pill.w - 8.0 * s;
        fonts.get(ui).draw_clipped(canvas, &plain, tx, baseline, info_size, t.muted, limit);
        if !alert.is_empty() {
            fonts.get(ui_bold).draw_clipped(canvas, alert, tx + plain_w, baseline, info_size, t.danger, limit);
        }
        geo.info = Some(pill);
        right_x = pill.x - 6.0 * s;
    } else if state.error_count > 0 {
        let label = format!("{} fel", state.error_count);
        let lw = fonts.get(ui_bold).measure(&label, info_size);
        let pill_w = lw + 16.0 * s;
        let pill_h = (22.0 * s).min(height - 10.0 * s);
        let pill = Rect::new(right_x - pill_w, top + (height - pill_h) / 2.0, pill_w, pill_h);
        let hover = state.hover == ChromeHover::LoadInfo;
        fill_rrect(canvas, cache, pill, [(pill_h / 2.0) as i32; 4], if hover { t.danger } else { t.danger_soft }, 255);
        let font = fonts.get(ui_bold);
        let baseline = pill.y + pill.h / 2.0 + info_size * 0.35;
        font.draw(canvas, &label, pill.x + 8.0 * s, baseline, info_size, if hover { 0xffffff } else { t.danger });
        geo.info = Some(pill);
        right_x = pill.x - 6.0 * s;
    }

    // Address bar (rounded modern pill with focus ring)
    let field_x = left_x + 6.0 * s;
    let field_w = (right_x - field_x).max(120.0 * s);
    let field_h = (height - m.field_pad_y * 2.0 * s).max(24.0 * s);
    let field_y = top + (height - field_h) / 2.0;
    let field_rect = Rect::new(field_x, field_y, field_w, field_h);
    let radius = (m.field_radius * s).round().min(field_h / 2.0) as i32;
    let editing = state.edit.is_some();
    let field_bg = if editing {
        t.field_focus_bg
    } else if state.hover == ChromeHover::Address {
        t.field_hover_bg
    } else {
        t.field_bg
    };
    fill_rrect(canvas, cache, field_rect, [radius; 4], field_bg, 255);
    if editing {
        let bw = (2.0 * s).round().max(2.0) as i32;
        stroke_rrect(canvas, cache, field_rect, [radius; 4], bw, t.field_focus, 255);
    } else if state.hover == ChromeHover::Address {
        stroke_rrect(canvas, cache, field_rect, [radius; 4], s.round().max(1.0) as i32, t.field_border, 255);
    } else {
        stroke_rrect(canvas, cache, field_rect, [radius; 4], s.round().max(1.0) as i32, t.field_border, 150);
    }
    geo.field_rect = field_rect;

    // Right-aligned controls INSIDE the address bar: Star, Zoom pill, Adblock shield
    let mut inner_right = field_rect.x + field_rect.w - 4.0 * s;
    let inner_btn_h = (field_h - 6.0 * s).max(18.0 * s);
    let inner_btn_y = field_rect.y + (field_h - inner_btn_h) / 2.0;

    geo.star = None;
    let mut star_bounds = (0.0, 0.0);
    if let Some(marked) = state.bookmarked {
        let sw = inner_btn_h + 2.0 * s;
        let sr = Rect::new(inner_right - sw, inner_btn_y, sw, inner_btn_h);
        if state.hover == ChromeHover::Star {
            fill_rrect(canvas, cache, sr, [(inner_btn_h / 2.0) as i32; 4], t.btn_hover, 255);
        }
        cache.icons.draw(
            canvas,
            if marked { Icon::StarFilled } else { Icon::StarOutline },
            sr.x,
            sr.y,
            sr.w,
            sr.h,
            15.0 * s,
            if marked { t.accent } else { t.muted },
            255,
        );
        geo.star = Some(sr);
        star_bounds = (sr.x, sr.x + sr.w);
        inner_right = sr.x - 2.0 * s;
    }

    geo.zoom = None;
    if (state.zoom - 1.0).abs() > 0.001 && !editing {
        let label = if state.zoom_text_only {
            format!("Aa {:.0} %", state.zoom * 100.0)
        } else {
            format!("{:.0} %", state.zoom * 100.0)
        };
        let zsize = 11.5 * s;
        let zw = fonts.get(ui_bold).measure(&label, zsize) + 14.0 * s;
        let zr = Rect::new(inner_right - zw, inner_btn_y, zw, inner_btn_h);
        let hover = state.hover == ChromeHover::Zoom;
        fill_rrect(canvas, cache, zr, [(inner_btn_h / 2.0) as i32; 4], if hover { t.accent } else { t.accent_soft }, 255);
        let font = fonts.get(ui_bold);
        let base = zr.y + zr.h / 2.0 + zsize * 0.35;
        font.draw(canvas, &label, zr.x + 7.0 * s, base, zsize, if hover { 0xffffff } else { t.accent_text });
        geo.zoom = Some(zr);
        inner_right = zr.x - 4.0 * s;
    }

    geo.adblock = None;
    if state.is_web_page && !editing {
        let count_str = if state.adblock_enabled && !state.adblock_paused && state.adblock_blocked > 0 {
            Some(state.adblock_blocked.to_string())
        } else {
            None
        };
        let bsize = 11.0 * s;
        let extra_w = count_str.as_ref().map_or(0.0, |c| fonts.get(ui_bold).measure(c, bsize) + 6.0 * s);
        let aw = inner_btn_h + extra_w + 4.0 * s;
        let ar = Rect::new(inner_right - aw, inner_btn_y, aw, inner_btn_h);
        let hover = state.hover == ChromeHover::Adblock || state.site_popover_open;
        if hover {
            fill_rrect(canvas, cache, ar, [(inner_btn_h / 2.0) as i32; 4], t.btn_hover, 255);
        } else if count_str.is_some() {
            fill_rrect(canvas, cache, ar, [(inner_btn_h / 2.0) as i32; 4], t.accent_soft, 160);
        }
        let icon = if state.adblock_enabled && !state.adblock_paused { Icon::Shield } else { Icon::ShieldOff };
        let color = if !state.adblock_enabled || state.adblock_paused {
            t.muted
        } else if state.adblock_blocked > 0 {
            t.accent_text
        } else {
            t.btn_icon
        };
        cache.icons.draw(canvas, icon, ar.x + 2.0 * s, ar.y, inner_btn_h, ar.h, 14.5 * s, color, 255);
        if let Some(c) = &count_str {
            let font = fonts.get(ui_bold);
            let base = ar.y + ar.h / 2.0 + bsize * 0.35;
            font.draw(canvas, c, ar.x + inner_btn_h + 1.0 * s, base, bsize, color);
        }
        geo.adblock = Some(ar);
        inner_right = ar.x - 4.0 * s;
    }

    // Address bar text content
    let size = (if m.bar_height < 40.0 { 13.0 } else { 13.5 }) * s;
    let mut text_x = field_rect.x + 11.0 * s;
    let max_x = (inner_right - 6.0 * s).max(text_x + 20.0 * s);
    let font = fonts.get(ui);
    let metrics = font.font().v_metrics(size);
    let baseline = field_rect.y + (field_rect.h + metrics.ascent - metrics.descent) / 2.0;
    let (line_top, line_h) = ((baseline - metrics.ascent) as i32, (metrics.ascent + metrics.descent) as i32);

    match state.edit {
        Some(edit) => {
            let text = edit.text();
            let caret_px = font.measure(&text[..edit.caret()], size);
            let scroll = (caret_px - (max_x - text_x) + 2.0 * s).max(0.0);
            let origin = text_x - scroll;
            canvas.set_clip(Some((field_rect.x as i32 + 2, field_rect.y as i32, field_rect.w as i32 - 4, field_rect.h as i32)));
            if let Some((a, b)) = edit.selection() {
                let (xa, xb) = (origin + font.measure(&text[..a], size), origin + font.measure(&text[..b], size));
                canvas.fill_rect(xa as i32, line_top, (xb - xa).ceil() as i32, line_h, t.selection);
            }
            if text.is_empty() {
                font.draw(canvas, "Skriv en webbadress eller sök …", origin, baseline, size, t.muted);
            } else {
                font.draw(canvas, text, origin, baseline, size, t.text);
            }
            canvas.fill_rect((origin + caret_px) as i32, line_top, (1.5 * s).round().max(1.0) as i32, line_h, t.accent);
            canvas.set_clip(None);
            geo.address = AddressGeometry {
                origin,
                size,
                field: (field_rect.x, field_rect.x + field_rect.w),
                star: star_bounds,
                info: geo.info.map_or((0.0, 0.0), |r| (r.x, r.x + r.w)),
            };
        }
        None => {
            // Plain HTTP warning pill (never shown for localhost).
            let host = view::split_host(state.address).1;
            if state.address.starts_with("http://") && !matches!(host, "localhost" | "127.0.0.1" | "[::1]") && !host.ends_with(".localhost") {
                let label = "Inte säker";
                let lsize = 11.5 * s;
                let lw = fonts.get(ui_bold).measure(label, lsize);
                let pill_w = lw + 26.0 * s;
                let pill = Rect::new(field_rect.x + 5.0 * s, inner_btn_y, pill_w, inner_btn_h);
                fill_rrect(canvas, cache, pill, [(inner_btn_h / 2.0) as i32; 4], t.danger_soft, 255);
                cache.icons.draw(canvas, Icon::Warning, pill.x + 4.0 * s, pill.y, 16.0 * s, pill.h, 12.5 * s, t.danger, 255);
                let bfont = fonts.get(ui_bold);
                bfont.draw(canvas, label, pill.x + 21.0 * s, pill.y + pill.h / 2.0 + lsize * 0.35, lsize, t.danger);
                text_x = pill.x + pill.w + 8.0 * s;
            }
            let font = fonts.get(ui);
            if state.address.is_empty() {
                font.draw_clipped(canvas, "Skriv en webbadress eller sök …", text_x, baseline, size, t.muted, max_x);
            } else {
                let (before, host, after) = view::split_host(state.address);
                let mut x = text_x;
                for (part, color) in [(before, t.muted), (host, if state.loading { t.muted } else { t.text }), (after, t.muted)] {
                    if x >= max_x {
                        break;
                    }
                    font.draw_clipped(canvas, part, x, baseline, size, color, max_x);
                    x += font.measure(part, size);
                }
            }
            geo.address = AddressGeometry {
                origin: text_x,
                size,
                field: (field_rect.x, field_rect.x + field_rect.w),
                star: star_bounds,
                info: geo.info.map_or((0.0, 0.0), |r| (r.x, r.x + r.w)),
            };
        }
    }

    // Loading progress bar along bottom edge of toolbar
    if !state.gpu_loading_overlay
        && let Some(done) = state.progress
    {
        let bar_h = (2.5 * s).round().max(2.0) as i32;
        let w = (width * done.clamp(0.03, 1.0)) as i32;
        canvas.fill_rect(0, (top + height) as i32 - bar_h, w, bar_h, t.accent);
    }
}

/// Effective CSS pixel width of the vertical tab sidebar panel itself
/// (excluding any floating drop-shadow gutter). Returns `0.0` when vertical
/// tabs are disabled or when in `AutoHide` mode and currently hidden.
pub fn vertical_sidebar_panel_width_css(
    vertical_tabs: bool,
    mode: crate::settings::VerticalTabsMode,
    revealed: bool,
    metrics: Metrics,
    window_w_css: f32,
) -> f32 {
    use crate::settings::VerticalTabsMode;
    if !vertical_tabs {
        return 0.0;
    }
    let raw = match mode {
        VerticalTabsMode::Expanded => metrics.sidebar_expanded_w,
        VerticalTabsMode::Collapsed => metrics.sidebar_collapsed_w,
        VerticalTabsMode::AutoHide => {
            if revealed {
                metrics.sidebar_expanded_w
            } else {
                return 0.0;
            }
        }
    };
    let max_allowed = if mode == VerticalTabsMode::AutoHide {
        (window_w_css * 0.72).max(metrics.sidebar_collapsed_w)
    } else {
        (window_w_css - 180.0).max(0.0)
    };
    raw.min(max_allowed)
}

/// Width in device pixels needed for the GPU sidebar texture when
/// `vertical_tabs` is enabled (including shadow gutter for floating `AutoHide`,
/// or a slim edge strip when `AutoHide` is hidden).
pub fn vertical_sidebar_surface_width_px(
    vertical_tabs: bool,
    mode: crate::settings::VerticalTabsMode,
    revealed: bool,
    metrics: Metrics,
    window_w_px: u32,
    scale: f32,
) -> u32 {
    use crate::settings::VerticalTabsMode;
    if !vertical_tabs || window_w_px == 0 {
        return 0;
    }
    if mode == VerticalTabsMode::AutoHide && !revealed {
        return (12.0 * scale).round().max(8.0).min(window_w_px as f32) as u32;
    }
    let panel_css = vertical_sidebar_panel_width_css(vertical_tabs, mode, revealed, metrics, window_w_px as f32 / scale.max(0.1));
    if panel_css <= 0.0 {
        return 0;
    }
    let shadow_extra = if mode == VerticalTabsMode::AutoHide { (22.0 * scale).round() } else { 0.0 };
    ((panel_css * scale).round() + shadow_extra).min(window_w_px as f32).max(1.0) as u32
}

/// Paint the optional vertical tab sidebar at vertical canvas offset
/// `y_offset_px` (with recorded hit-test geometry shifted to window offset
/// `geo_y_offset_px`, allowing both direct CPU painting and tight GPU texture
/// caching).
#[allow(clippy::too_many_arguments)]
pub fn paint_vertical_tabs_at(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    cache: &mut ChromeCache,
    state: &ChromeState,
    scale: f32,
    y_offset_px: f32,
    geo_y_offset_px: f32,
    panel_h_px: f32,
    window_w_px: f32,
    geo: &mut ChromeGeometry,
) {
    use crate::settings::VerticalTabsMode;
    geo.tabs.clear();
    geo.loading_spinners.clear();
    geo.tab_audio.clear();
    geo.overflow_left = None;
    geo.overflow_right = None;
    geo.new_tab = Rect::default();
    geo.sidebar_rect = None;
    geo.sidebar_collapse = None;
    geo.sidebar_autohide = None;
    geo.sidebar_tab_list_rect = None;
    geo.sidebar_max_scroll = 0.0;
    geo.sidebar_floating = false;

    if !state.vertical_tabs || panel_h_px <= 1.0 {
        return;
    }

    let s = scale;
    let t = &state.theme;
    let m = state.metrics;
    let dy_geo = geo_y_offset_px - y_offset_px;
    let to_win = |r: Rect| Rect::new(r.x, r.y + dy_geo, r.w, r.h);

    // AutoHide while hidden: paint a sleek, unobtrusive edge grab pill on the far left.
    if state.vertical_tabs_mode == VerticalTabsMode::AutoHide && !state.sidebar_revealed {
        let pill_w = (4.0 * s).round().max(3.0);
        let pill_h = (56.0 * s).min((panel_h_px - 24.0 * s).max(16.0));
        let pill_y = y_offset_px + (panel_h_px - pill_h) * 0.5;
        let pill = Rect::new((1.5 * s).round(), pill_y, pill_w, pill_h);
        fill_rrect(canvas, cache, pill, [(pill_w * 0.5).round().max(1.0) as i32; 4], t.accent, 155);
        return;
    }

    let panel_w_css = vertical_sidebar_panel_width_css(
        state.vertical_tabs,
        state.vertical_tabs_mode,
        state.sidebar_revealed,
        m,
        window_w_px / s.max(0.1),
    );
    if panel_w_css <= 0.0 {
        return;
    }
    let panel_w = (panel_w_css * s).round().min(canvas.width as f32);
    let is_collapsed = state.vertical_tabs_mode == VerticalTabsMode::Collapsed;
    let is_floating = state.vertical_tabs_mode == VerticalTabsMode::AutoHide;
    let panel_rect = Rect::new(0.0, y_offset_px, panel_w, panel_h_px);

    canvas.set_clip(None);
    if is_floating {
        shadow_rrect(canvas, cache, panel_rect, [0, 0, 0, 0], (4.0 * s).round() as i32, 0, (14.0 * s).round() as i32, t);
    }
    canvas.fill_rect(0, y_offset_px.round() as i32, panel_w as i32, panel_h_px.round() as i32, t.strip_bg);
    let border_col = if is_floating { t.popup_border } else { t.toolbar_line };
    canvas.fill_rect((panel_w as i32 - 1).max(0), y_offset_px.round() as i32, 1, panel_h_px.round() as i32, border_col);

    geo.sidebar_rect = Some(to_win(panel_rect));
    geo.sidebar_floating = is_floating;

    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);
    let hovered_dup_group = if state.preview_close_duplicates {
        None
    } else {
        match state.hover {
            ChromeHover::Tab(hi) | ChromeHover::TabClose(hi) | ChromeHover::TabAudio(hi) => {
                state.tabs.get(hi).and_then(|tb| tb.duplicate.group())
            }
            _ => None,
        }
    };

    // 1. Header row (tab counter + auto-hide pin + collapse/expand)
    let header_h = (34.0 * s).round();
    let header_y = y_offset_px;
    if is_collapsed {
        let btn_w = (32.0 * s).min(panel_w - 8.0 * s);
        let btn_h = (26.0 * s).min(header_h - 6.0 * s);
        let btn = Rect::new((panel_w - btn_w) * 0.5, header_y + (header_h - btn_h) * 0.5, btn_w, btn_h);
        let hov = state.hover == ChromeHover::SidebarCollapse;
        let prs = state.pressed == Some(ChromeHover::SidebarCollapse);
        if prs || hov {
            fill_rrect(canvas, cache, btn, [(6.0 * s).round() as i32; 4], if prs { t.btn_active } else { t.tab_hover_bg }, 255);
        }
        cache.icons.draw(canvas, Icon::ChevronRight, btn.x, btn.y, btn.w, btn.h, 15.0 * s, if hov { t.text } else { t.btn_icon }, 255);
        geo.sidebar_collapse = Some(to_win(btn));
    } else {
        let lbl_sz = 10.5 * s;
        let lbl_y = header_y + header_h * 0.5 + lbl_sz * 0.35;
        fonts.get(ui_bold).draw(canvas, "FLIKAR", 12.0 * s, lbl_y, lbl_sz, t.muted);
        let count_str = state.tabs.len().to_string();
        let lbl_w = fonts.get(ui_bold).measure("FLIKAR", lbl_sz);
        let cnt_sz = 10.5 * s;
        let cnt_w = fonts.get(ui_bold).measure(&count_str, cnt_sz) + 10.0 * s;
        let cnt_h = 16.0 * s;
        let cnt_rect = Rect::new(12.0 * s + lbl_w + 6.0 * s, header_y + (header_h - cnt_h) * 0.5, cnt_w, cnt_h);
        fill_rrect(canvas, cache, cnt_rect, [(cnt_h * 0.5).round() as i32; 4], t.tab_hover_bg, 255);
        fonts.get(ui_bold).draw(canvas, &count_str, cnt_rect.x + 5.0 * s, cnt_rect.y + cnt_rect.h * 0.5 + cnt_sz * 0.35, cnt_sz, t.muted);

        let btn_sz = 24.0 * s;
        let btn_y = header_y + (header_h - btn_sz) * 0.5;
        // Collapse button (far right)
        let col_rect = Rect::new(panel_w - btn_sz - 8.0 * s, btn_y, btn_sz, btn_sz);
        let col_hov = state.hover == ChromeHover::SidebarCollapse;
        let col_prs = state.pressed == Some(ChromeHover::SidebarCollapse);
        if col_prs || col_hov {
            fill_rrect(canvas, cache, col_rect, [(6.0 * s).round() as i32; 4], if col_prs { t.btn_active } else { t.tab_hover_bg }, 255);
        }
        cache.icons.draw(canvas, Icon::ChevronLeft, col_rect.x, col_rect.y, col_rect.w, col_rect.h, 14.0 * s, if col_hov { t.text } else { t.muted }, 255);
        geo.sidebar_collapse = Some(to_win(col_rect));

        // Auto-hide pin toggle (left of collapse)
        let ah_rect = Rect::new(col_rect.x - btn_sz - 3.0 * s, btn_y, btn_sz, btn_sz);
        let ah_hov = state.hover == ChromeHover::SidebarAutoHide;
        let ah_prs = state.pressed == Some(ChromeHover::SidebarAutoHide);
        let ah_active = state.vertical_tabs_mode == VerticalTabsMode::AutoHide;
        if ah_prs || ah_hov {
            fill_rrect(canvas, cache, ah_rect, [(6.0 * s).round() as i32; 4], if ah_prs { t.btn_active } else { t.tab_hover_bg }, 255);
        } else if ah_active {
            fill_rrect(canvas, cache, ah_rect, [(6.0 * s).round() as i32; 4], t.accent_soft, 200);
        }
        cache.icons.draw(
            canvas,
            Icon::Pin,
            ah_rect.x,
            ah_rect.y,
            ah_rect.w,
            ah_rect.h,
            13.5 * s,
            if ah_active { t.accent_text } else if ah_hov { t.text } else { t.muted },
            255,
        );
        geo.sidebar_autohide = Some(to_win(ah_rect));
    }
    let sep_y = (header_y + header_h).round() as i32;
    canvas.fill_rect((6.0 * s) as i32, sep_y, (panel_w - 13.0 * s).max(0.0) as i32, 1, t.toolbar_line);

    // Reserve footer at the bottom for the `+ Ny flik` button.
    let footer_h = (42.0 * s).round();
    let footer_top = (y_offset_px + panel_h_px - footer_h).max(header_y + header_h + 1.0);
    canvas.fill_rect((6.0 * s) as i32, footer_top.round() as i32, (panel_w - 13.0 * s).max(0.0) as i32, 1, t.toolbar_line);

    let pinned_indices: Vec<usize> = state.tabs.iter().enumerate().filter(|(_, tb)| tb.pinned).map(|(i, _)| i).collect();
    let regular_indices: Vec<usize> = state.tabs.iter().enumerate().filter(|(_, tb)| !tb.pinned).map(|(i, _)| i).collect();

    let mut cur_y = header_y + header_h + 6.0 * s;
    let rad = (m.tab_radius * s).round() as i32;

    // 2. Pinned tabs section (compact icon grid when expanded, icon stack when collapsed)
    if !pinned_indices.is_empty() && cur_y + 20.0 * s < footer_top {
        let tile_w = if is_collapsed { (panel_w - 12.0 * s).max(24.0 * s) } else { 38.0 * s };
        let tile_h = 32.0 * s;
        let gap = 4.0 * s;
        let cols = if is_collapsed {
            1usize
        } else {
            (((panel_w - 12.0 * s + gap) / (tile_w + gap)).floor() as usize).max(1)
        };
        let total_grid_w = cols as f32 * tile_w + (cols.saturating_sub(1) as f32) * gap;
        let start_x = if is_collapsed { (panel_w - tile_w) * 0.5 } else { ((panel_w - total_grid_w) * 0.5).max(6.0 * s) };

        for (p_idx, &idx) in pinned_indices.iter().enumerate() {
            let row = p_idx / cols;
            let col = p_idx % cols;
            let rx = start_x + col as f32 * (tile_w + gap);
            let ry = cur_y + row as f32 * (tile_h + gap);
            if ry + tile_h > footer_top - 4.0 * s {
                break;
            }
            let tab = &state.tabs[idx];
            let is_active = idx == state.active;
            let is_hover = state.hover == ChromeHover::Tab(idx) || state.hover == ChromeHover::TabAudio(idx);
            let group_linked = hovered_dup_group.is_some() && tab.duplicate.group() == hovered_dup_group;
            let rect = Rect::new(rx, ry, tile_w, tile_h);

            if is_active {
                fill_rrect(canvas, cache, rect, [rad; 4], t.tab_active_bg, 255);
                let bar = Rect::new(rect.x + 6.0 * s, rect.y + rect.h - (2.5 * s).max(2.0), rect.w - 12.0 * s, (2.5 * s).max(2.0));
                fill_rrect(canvas, cache, bar, [2; 4], if group_linked { t.warning } else { t.accent }, 255);
            } else if is_hover || group_linked {
                fill_rrect(canvas, cache, rect, [rad; 4], if group_linked && !is_hover { t.warning_soft } else { t.tab_hover_bg }, 255);
            }

            if tab.audible || tab.muted {
                let icon = if tab.muted { Icon::VolumeOff } else { Icon::VolumeOn };
                let col_c = if tab.muted { t.muted } else { t.accent };
                let badge = Rect::new(rect.x + (rect.w - 18.0 * s) * 0.5, rect.y + (rect.h - 18.0 * s) * 0.5, 18.0 * s, 18.0 * s);
                if state.hover == ChromeHover::TabAudio(idx) {
                    fill_rrect(canvas, cache, badge, [(9.0 * s) as i32; 4], t.btn_active, 255);
                }
                cache.icons.draw(canvas, icon, badge.x, badge.y, badge.w, badge.h, 13.0 * s, col_c, 255);
                geo.tab_audio.push((idx, to_win(badge)));
            } else if tab.loading && state.gpu_loading_overlay {
                geo.loading_spinners.push(to_win(rect));
            } else {
                draw_tab_icon(canvas, cache, tab, rect.x, rect.y, rect.w, rect.h, state.spinner_frame, s, t, is_active);
            }

            if tab.duplicate.is_duplicate() {
                let dot = (5.5 * s).round().max(4.0);
                let halo = dot + (2.0 * s).round().max(2.0);
                let cx = rect.x + rect.w - 6.0 * s;
                let cy = rect.y + 6.0 * s;
                let halo_col = if is_active {
                    t.tab_active_bg
                } else if is_hover {
                    t.tab_hover_bg
                } else if group_linked {
                    t.warning_soft
                } else {
                    t.strip_bg
                };
                fill_rrect(canvas, cache, Rect::new(cx - halo * 0.5, cy - halo * 0.5, halo, halo), [(halo * 0.5).round() as i32; 4], halo_col, 255);
                fill_rrect(canvas, cache, Rect::new(cx - dot * 0.5, cy - dot * 0.5, dot, dot), [(dot * 0.5).round() as i32; 4], t.warning, 255);
            }
            geo.tabs.push((idx, to_win(rect), None));
        }

        let pinned_rows = pinned_indices.len().div_ceil(cols);
        cur_y += pinned_rows as f32 * (tile_h + gap) + 3.0 * s;
        if !regular_indices.is_empty() && cur_y < footer_top - 8.0 * s {
            canvas.fill_rect((10.0 * s) as i32, cur_y.round() as i32, (panel_w - 21.0 * s).max(0.0) as i32, 1, t.tab_sep);
            cur_y += 6.0 * s;
        }
    }

    // 3. Scrollable regular tabs list
    let list_top = cur_y;
    let list_h = (footer_top - list_top).max(0.0);
    let list_rect = Rect::new(0.0, list_top, panel_w, list_h);
    geo.sidebar_tab_list_rect = Some(to_win(list_rect));

    let row_h = (m.sidebar_row_h * s).round();
    let row_gap = (3.0 * s).round();
    let step = row_h + row_gap;
    let total_list_h = regular_indices.len() as f32 * step + 6.0 * s;
    let max_scroll_px = (total_list_h - list_h).max(0.0);
    geo.sidebar_max_scroll = max_scroll_px / s.max(0.1);
    let scroll_px = (state.vertical_tab_scroll * s).clamp(0.0, max_scroll_px);

    if list_h > 4.0 && !regular_indices.is_empty() {
        canvas.set_clip(Some((0, list_top.round() as i32, (panel_w as i32 - 1).max(0), list_h.round() as i32)));
        let title_sz = (if m.sidebar_row_h < 32.0 { 12.0 } else { 12.5 }) * s;
        let pad_x = 6.0 * s;
        let row_w = (panel_w - pad_x * 2.0 - 1.0).max(20.0 * s);

        for (slot, &idx) in regular_indices.iter().enumerate() {
            let ry = list_top + 2.0 * s + slot as f32 * step - scroll_px;
            if ry + row_h <= list_top || ry >= list_top + list_h {
                continue;
            }
            let tab = &state.tabs[idx];
            let is_active = idx == state.active;
            let is_hover = state.hover == ChromeHover::Tab(idx) || state.hover == ChromeHover::TabClose(idx) || state.hover == ChromeHover::TabAudio(idx);
            let is_dragged = state.dragging_tab == Some(idx);
            let close_preview = state.preview_close_duplicates && tab.duplicate.is_closable();
            let group_linked = hovered_dup_group.is_some() && tab.duplicate.group() == hovered_dup_group;

            let rect = Rect::new(pad_x, ry, row_w, row_h);
            // Clipped hit rect so partially scrolled rows don't steal header/footer clicks.
            let hit_y0 = rect.y.max(list_top);
            let hit_y1 = (rect.y + rect.h).min(list_top + list_h);
            let hit_rect = Rect::new(rect.x, hit_y0, rect.w, (hit_y1 - hit_y0).max(0.0));

            if is_active {
                fill_rrect(canvas, cache, rect, [rad; 4], t.tab_active_bg, 255);
                let bar_col = if is_dragged {
                    t.tab_drag_ring
                } else if group_linked {
                    t.warning
                } else {
                    t.accent
                };
                let bar_w = (3.0 * s).round().max(2.0);
                let bar_pad = (5.0 * s).round();
                fill_rrect(canvas, cache, Rect::new(rect.x, rect.y + bar_pad, bar_w, (rect.h - bar_pad * 2.0).max(6.0)), [2; 4], bar_col, 255);
            } else {
                if close_preview {
                    fill_rrect(canvas, cache, rect, [rad; 4], t.danger_soft, 255);
                } else if is_hover {
                    fill_rrect(canvas, cache, rect, [rad; 4], t.tab_hover_bg, 255);
                } else if group_linked {
                    fill_rrect(canvas, cache, rect, [rad; 4], t.warning_soft, 255);
                }
                if close_preview || tab.duplicate.is_closable() || group_linked {
                    let bar_w = (2.5 * s).round().max(2.0);
                    let bar_pad = (6.0 * s).round();
                    let bar_col = if close_preview { t.danger } else { t.warning };
                    fill_rrect(canvas, cache, Rect::new(rect.x, rect.y + bar_pad, bar_w, (rect.h - bar_pad * 2.0).max(6.0)), [2; 4], bar_col, 255);
                }
            }

            if is_collapsed {
                if tab.audible || tab.muted {
                    let icon = if tab.muted { Icon::VolumeOff } else { Icon::VolumeOn };
                    let col_c = if tab.muted { t.muted } else { t.accent };
                    let badge = Rect::new(rect.x + (rect.w - 18.0 * s) * 0.5, rect.y + (rect.h - 18.0 * s) * 0.5, 18.0 * s, 18.0 * s);
                    if state.hover == ChromeHover::TabAudio(idx) {
                        fill_rrect(canvas, cache, badge, [(9.0 * s) as i32; 4], t.btn_active, 255);
                    }
                    cache.icons.draw(canvas, icon, badge.x, badge.y, badge.w, badge.h, 13.0 * s, col_c, 255);
                    if badge.y >= list_top && badge.y + badge.h <= list_top + list_h {
                        geo.tab_audio.push((idx, to_win(badge)));
                    }
                } else if tab.loading && state.gpu_loading_overlay {
                    if rect.y >= list_top && rect.y + rect.h <= list_top + list_h {
                        geo.loading_spinners.push(to_win(rect));
                    }
                } else {
                    draw_tab_icon(canvas, cache, tab, rect.x, rect.y, rect.w, rect.h, state.spinner_frame, s, t, is_active);
                }
                if tab.duplicate.is_duplicate() {
                    let dot = (5.5 * s).round().max(4.0);
                    let halo = dot + (2.0 * s).round().max(2.0);
                    let cx = rect.x + rect.w - 5.5 * s;
                    let cy = rect.y + 5.5 * s;
                    let halo_col = if is_active {
                        t.tab_active_bg
                    } else if close_preview {
                        t.danger_soft
                    } else if is_hover {
                        t.tab_hover_bg
                    } else if group_linked {
                        t.warning_soft
                    } else {
                        t.strip_bg
                    };
                    fill_rrect(canvas, cache, Rect::new(cx - halo * 0.5, cy - halo * 0.5, halo, halo), [(halo * 0.5).round() as i32; 4], halo_col, 255);
                    fill_rrect(canvas, cache, Rect::new(cx - dot * 0.5, cy - dot * 0.5, dot, dot), [(dot * 0.5).round() as i32; 4], if close_preview { t.danger } else { t.warning }, 255);
                }
                if hit_rect.h > 0.0 {
                    geo.tabs.push((idx, to_win(hit_rect), None));
                }
                continue;
            }

            // Expanded / Floating row: icon + title + duplicate badge + audio + close
            let icon_box = Rect::new(rect.x + 8.0 * s, rect.y, 18.0 * s, rect.h);
            if tab.loading && state.gpu_loading_overlay {
                if icon_box.y >= list_top && icon_box.y + icon_box.h <= list_top + list_h {
                    geo.loading_spinners.push(to_win(icon_box));
                }
            } else {
                draw_tab_icon(canvas, cache, tab, icon_box.x, icon_box.y, icon_box.w, icon_box.h, state.spinner_frame, s, t, is_active);
            }

            let close_sz = 18.0 * s;
            let close_rect = Rect::new(rect.x + rect.w - close_sz - 6.0 * s, rect.y + (rect.h - close_sz) * 0.5, close_sz, close_sz);
            let show_close = is_active || is_hover;
            let show_audio = tab.audible || tab.muted;
            let mut text_right = if show_close { close_rect.x - 4.0 * s } else { rect.x + rect.w - 8.0 * s };

            if show_audio {
                let audio_sz = 18.0 * s;
                let audio_x = if show_close { close_rect.x - audio_sz - 2.0 * s } else { rect.x + rect.w - audio_sz - 6.0 * s };
                let audio_rect = Rect::new(audio_x, rect.y + (rect.h - audio_sz) * 0.5, audio_sz, audio_sz);
                if state.hover == ChromeHover::TabAudio(idx) {
                    fill_rrect(canvas, cache, audio_rect, [(audio_sz * 0.5) as i32; 4], t.btn_active, 255);
                }
                let icon = if tab.muted { Icon::VolumeOff } else { Icon::VolumeOn };
                let col_c = if tab.muted { t.muted } else { t.accent };
                cache.icons.draw(canvas, icon, audio_rect.x, audio_rect.y, audio_rect.w, audio_rect.h, 12.5 * s, col_c, 255);
                if audio_rect.y >= list_top && audio_rect.y + audio_rect.h <= list_top + list_h {
                    geo.tab_audio.push((idx, to_win(audio_rect)));
                }
                text_right = audio_rect.x - 4.0 * s;
            }

            if tab.duplicate.is_duplicate() {
                let badge_label = format!("×{}", tab.duplicate.copies());
                let badge_font_sz = 10.0 * s;
                let badge_w = fonts.get(ui).measure(&badge_label, badge_font_sz) + 8.0 * s;
                let badge_h = (15.0 * s).min(rect.h - 6.0 * s).max(11.0 * s);
                let badge_x = text_right - badge_w;
                if badge_x >= icon_box.x + icon_box.w + 20.0 * s {
                    let badge_rect = Rect::new(badge_x, rect.y + (rect.h - badge_h) * 0.5, badge_w, badge_h);
                    let br = [(badge_h * 0.5).round() as i32; 4];
                    let (pill_bg, pill_border, pill_fg) = if close_preview {
                        (t.danger, None, 0xffffff)
                    } else if tab.duplicate.is_closable() || group_linked {
                        (t.warning_soft, Some(t.warning), t.warning)
                    } else {
                        (t.warning_soft, None, t.warning)
                    };
                    fill_rrect(canvas, cache, badge_rect, br, pill_bg, 255);
                    if let Some(border_c) = pill_border {
                        stroke_rrect(canvas, cache, badge_rect, br, s.round().max(1.0) as i32, border_c, 255);
                    }
                    let badge_baseline = badge_rect.y + badge_rect.h * 0.5 + badge_font_sz * 0.34;
                    fonts.get(ui).draw(canvas, &badge_label, badge_rect.x + 4.0 * s, badge_baseline, badge_font_sz, pill_fg);
                    text_right = badge_rect.x - 4.0 * s;
                }
            }

            let baseline = rect.y + rect.h * 0.5 + title_sz * 0.34;
            let title_col = if close_preview {
                t.danger
            } else if is_active {
                t.text
            } else {
                t.muted
            };
            fonts.get(ui).draw_clipped(canvas, tab.title, icon_box.x + icon_box.w + 6.0 * s, baseline, title_sz, title_col, text_right);

            let close_hit = if show_close {
                let close_hover = state.hover == ChromeHover::TabClose(idx);
                if close_hover {
                    fill_rrect(canvas, cache, close_rect, [(close_sz * 0.5) as i32; 4], t.btn_active, 255);
                }
                cache.icons.draw(canvas, Icon::Close, close_rect.x, close_rect.y, close_rect.w, close_rect.h, 11.0 * s, if close_hover { t.text } else { t.muted }, 255);
                (close_rect.y >= list_top && close_rect.y + close_rect.h <= list_top + list_h).then(|| to_win(close_rect))
            } else {
                None
            };
            if hit_rect.h > 0.0 {
                geo.tabs.push((idx, to_win(hit_rect), close_hit));
            }
        }
        canvas.set_clip(None);

        // Subtle thin scroll indicator when vertical tabs overflow.
        if max_scroll_px > 1.0 && total_list_h > 0.0 {
            let thumb_h = ((list_h / total_list_h) * list_h).clamp(20.0 * s, list_h);
            let frac = scroll_px / max_scroll_px;
            let thumb_y = list_top + frac * (list_h - thumb_h);
            let thumb_w = (3.0 * s).round().max(2.0);
            let thumb = Rect::new(panel_w - thumb_w - (2.0 * s).round(), thumb_y, thumb_w, thumb_h);
            fill_rrect(canvas, cache, thumb, [(thumb_w * 0.5).round().max(1.0) as i32; 4], t.scrollbar_thumb, 175);
        }
    }

    // 4. Footer: `+ Ny flik` (expanded) or `+` (collapsed)
    let nt_h = (30.0 * s).min(footer_h - 10.0 * s).max(20.0 * s);
    let nt_y = footer_top + (footer_h - nt_h) * 0.5;
    let nt_rect = if is_collapsed {
        let sz = nt_h.min(panel_w - 12.0 * s);
        Rect::new((panel_w - sz) * 0.5, nt_y, sz, nt_h)
    } else {
        Rect::new(8.0 * s, nt_y, (panel_w - 17.0 * s).max(24.0 * s), nt_h)
    };
    let nt_hover = state.hover == ChromeHover::NewTab;
    let nt_press = state.pressed == Some(ChromeHover::NewTab);
    if nt_press || nt_hover {
        fill_rrect(canvas, cache, nt_rect, [rad; 4], if nt_press { t.btn_active } else { t.tab_hover_bg }, 255);
    } else if !is_collapsed {
        fill_rrect(canvas, cache, nt_rect, [rad; 4], t.field_bg, 140);
    }
    if is_collapsed {
        cache.icons.draw(canvas, Icon::Plus, nt_rect.x, nt_rect.y, nt_rect.w, nt_rect.h, 15.0 * s, if nt_hover { t.text } else { t.btn_icon }, 255);
    } else {
        cache.icons.draw(canvas, Icon::Plus, nt_rect.x + 6.0 * s, nt_rect.y, 20.0 * s, nt_rect.h, 14.0 * s, if nt_hover { t.text } else { t.btn_icon }, 255);
        let lsz = 12.5 * s;
        let base = nt_rect.y + nt_rect.h * 0.5 + lsz * 0.34;
        fonts.get(ui).draw(canvas, "Ny flik", nt_rect.x + 30.0 * s, base, lsz, if nt_hover { t.text } else { t.btn_icon });
        let hint_sz = 10.5 * s;
        let hw = fonts.get(ui).measure("Ctrl+T", hint_sz);
        if nt_rect.w > 130.0 * s {
            fonts.get(ui).draw(canvas, "Ctrl+T", nt_rect.x + nt_rect.w - hw - 10.0 * s, nt_rect.y + nt_rect.h * 0.5 + hint_sz * 0.34, hint_sz, t.muted);
        }
    }
    geo.new_tab = to_win(nt_rect);
}

/// Paint a themed classic-safe pill scrollbar.
pub fn paint_scrollbar(canvas: &mut Canvas, cache: &mut ChromeCache, page_height: f32, scroll_y: f32, scale: f32, top_css: f32, active: bool, theme: &Theme) {
    let Some(bar) = view::Scrollbar::new_from(canvas.height as f32, page_height, scroll_y, scale, top_css) else { return };
    // Subtle always-visible track so scrollability is clear.
    let track_w = (12.0 * scale).round() as i32;
    let track_x = canvas.width as i32 - track_w;
    canvas.blend_rect(track_x, bar.track_top as i32, track_w, bar.track_len as i32, theme.scrollbar_track, if active { 180 } else { 95 });
    let w = if active { 8.0 } else { 6.0 } * scale;
    let x = canvas.width as f32 - (12.0 * scale + w) / 2.0;
    let r = Rect::new(x, bar.thumb_y + 2.0 * scale, w, (bar.thumb_h - 4.0 * scale).max(16.0 * scale));
    let rad = (w / 2.0).round() as i32;
    let color = if active { theme.scrollbar_thumb_active } else { theme.scrollbar_thumb };
    fill_rrect(canvas, cache, r, [rad; 4], color, if active { 235 } else { 185 });
}

/// Paint Find-in-Page match tick marks along the scrollbar track.
pub fn paint_scrollbar_ticks(canvas: &mut Canvas, page_height: f32, scroll_y: f32, scale: f32, top_css: f32, match_ys: &[f32], current: usize, theme: &Theme) {
    if match_ys.is_empty() || page_height <= 1.0 {
        return;
    }
    let Some(bar) = view::Scrollbar::new_from(canvas.height as f32, page_height, scroll_y, scale, top_css) else { return };
    let track_w = (12.0 * scale).round() as i32;
    let track_x = canvas.width as i32 - track_w + (2.0 * scale).round() as i32;
    let tick_w = (track_w - (4.0 * scale).round() as i32).max(2);
    let tick_h = (3.0 * scale).round().max(2.0) as i32;
    for (idx, &y_px) in match_ys.iter().enumerate() {
        let frac = (y_px / page_height).clamp(0.0, 1.0);
        let ty = (bar.track_top + frac * (bar.track_len - tick_h as f32).max(0.0)).round() as i32;
        let color = if idx == current { theme.accent } else { 0xF5B82E };
        canvas.blend_rect(track_x, ty, tick_w, tick_h, color, 230);
    }
}

/// Floating Find-in-Page card anchored top-right below the toolbar.
#[allow(clippy::too_many_arguments)]
pub fn paint_find_bar(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, query: &str, current: usize, count: usize, top_css: f32, hover: ChromeHover, theme: &Theme, scale: f32) -> FindGeometry {
    let s = scale;
    let card_w = (348.0 * s).min(canvas.width as f32 - 24.0 * s);
    let card_h = 42.0 * s;
    let card = Rect::new(canvas.width as f32 - card_w - 16.0 * s, top_css * s + 10.0 * s, card_w, card_h);
    let rad = (10.0 * s).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, card, [rad; 4], 0, (4.0 * s) as i32, (14.0 * s) as i32, theme);
    fill_rrect(canvas, cache, card, [rad; 4], theme.popup_bg, 255);
    stroke_rrect(canvas, cache, card, [rad; 4], s.round().max(1.0) as i32, theme.popup_border, 255);

    let btn_sz = 26.0 * s;
    let btn_y = card.y + (card.h - btn_sz) / 2.0;
    let close = Rect::new(card.x + card.w - btn_sz - 7.0 * s, btn_y, btn_sz, btn_sz);
    let next = Rect::new(close.x - btn_sz - 2.0 * s, btn_y, btn_sz, btn_sz);
    let prev = Rect::new(next.x - btn_sz - 2.0 * s, btn_y, btn_sz, btn_sz);

    // Subtle divider between input/counter and nav buttons
    let div_x = prev.x - 5.0 * s;
    canvas.fill_rect(div_x as i32, (card.y + 9.0 * s) as i32, s.max(1.0) as i32, (card.h - 18.0 * s) as i32, theme.popup_sep);

    for (rect, icon, h_kind) in [
        (prev, Icon::ChevronUp, ChromeHover::FindPrev),
        (next, Icon::ChevronDown, ChromeHover::FindNext),
        (close, Icon::Close, ChromeHover::FindClose),
    ] {
        if hover == h_kind {
            fill_rrect(canvas, cache, rect, [(btn_sz / 2.0) as i32; 4], theme.btn_hover, 255);
        }
        cache.icons.draw(canvas, icon, rect.x, rect.y, rect.w, rect.h, 14.0 * s, if hover == h_kind { theme.text } else { theme.btn_icon }, 255);
    }

    // Search icon + query + match counter
    cache.icons.draw(canvas, Icon::Search, card.x + 8.0 * s, card.y, 20.0 * s, card.h, 14.0 * s, theme.muted, 255);
    let ui = view::ui_font(fonts);
    let font = fonts.get(ui);
    let size = 13.0 * s;
    let metrics = font.font().v_metrics(size);
    let baseline = card.y + (card.h + metrics.ascent - metrics.descent) / 2.0;
    let counter = if query.is_empty() { String::new() } else { format!("{current}/{count}") };
    let counter_w = font.measure(&counter, 12.0 * s);
    let counter_x = div_x - counter_w - 8.0 * s;
    if !counter.is_empty() {
        let color = if count == 0 { theme.danger } else { theme.muted };
        font.draw(canvas, &counter, counter_x, baseline, 12.0 * s, color);
    }
    let text_x = card.x + 32.0 * s;
    let max_x = (counter_x - 8.0 * s).max(text_x + 20.0 * s);
    let shown = if query.is_empty() { "Sök på sidan …" } else { query };
    font.draw_clipped(canvas, shown, text_x, baseline, size, if query.is_empty() { theme.muted } else { theme.text }, max_x);
    let caret_x = (text_x + font.measure(query, size).min(max_x - text_x) + 1.0) as i32;
    canvas.fill_rect(caret_x, (baseline - metrics.ascent) as i32, (1.5 * s).round().max(1.0) as i32, (metrics.ascent + metrics.descent) as i32, theme.accent);

    FindGeometry {
        card,
        input: Rect::new(card.x, card.y, div_x - card.x, card.h),
        prev,
        next,
        close,
    }
}

/// Paint a grouped menu with rounded corners, soft shadow, icons, separators, and inline zoom row.
#[allow(clippy::too_many_arguments)]
pub fn paint_menu(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, menu: &Menu, hovered: Option<usize>, cursor: (f32, f32), theme: &Theme, scale: f32) {
    let s = scale;
    let w = menu.width * s;
    let h = Menu::total_height(&menu.commands) * s;
    let card = Rect::new(menu.origin.0, menu.origin.1, w, h);
    let rad = (10.0 * s).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, card, [rad; 4], 0, (6.0 * s) as i32, (18.0 * s) as i32, theme);
    fill_rrect(canvas, cache, card, [rad; 4], theme.popup_bg, 255);
    stroke_rrect(canvas, cache, card, [rad; 4], s.round().max(1.0) as i32, theme.popup_border, 255);

    let ui = view::ui_font(fonts);
    let size = 13.0 * s;
    let small = 11.5 * s;
    let has_any_icon = menu.commands.iter().any(|c| c.icon().is_some());
    let text_inset = if has_any_icon { 36.0 * s } else { 14.0 * s };

    for (i, cmd) in menu.commands.iter().enumerate() {
        let top = menu.origin.1 + menu.row_top_css(i) * s;
        let row_h = Menu::row_height(cmd) * s;

        if cmd.is_separator() {
            let ly = (top + row_h / 2.0).round() as i32;
            canvas.fill_rect((menu.origin.0 + 10.0 * s) as i32, ly, (w - 20.0 * s) as i32, s.max(1.0) as i32, theme.popup_sep);
            continue;
        }

        if let Command::ZoomRow(pct, text_only) = *cmd {
            let baseline = top + row_h / 2.0 + size * 0.35;
            let row_label = if text_only { "Textzoom" } else { "Zoom" };
            fonts.get(ui).draw(canvas, row_label, menu.origin.0 + text_inset, baseline, size, theme.text);
            let zhit = menu.zoom_hit(i, cursor, scale);
            let right = menu.origin.0 + w - 10.0 * s;
            let in_r = Rect::new(right - 28.0 * s, top + 3.0 * s, 28.0 * s, row_h - 6.0 * s);
            let reset_r = Rect::new(in_r.x - 54.0 * s, top + 3.0 * s, 54.0 * s, row_h - 6.0 * s);
            let out_r = Rect::new(reset_r.x - 28.0 * s, top + 3.0 * s, 28.0 * s, row_h - 6.0 * s);
            let pill_r = (6.0 * s).round() as i32;
            for (r, hit_kind, label) in [(out_r, ZoomHit::Out, "−"), (reset_r, ZoomHit::Reset, &format!("{pct} %")), (in_r, ZoomHit::In, "+")] {
                let bg = if zhit == Some(hit_kind) { theme.popup_selected } else { theme.popup_hover };
                fill_rrect(canvas, cache, r, [pill_r; 4], bg, 255);
                let font = fonts.get(ui);
                let lw = font.measure(label, small);
                font.draw(canvas, label, r.x + (r.w - lw) / 2.0, r.y + r.h / 2.0 + small * 0.35, small, theme.text);
            }
            continue;
        }

        if Some(i) == hovered {
            let hl = Rect::new(menu.origin.0 + 5.0 * s, top + 1.0 * s, w - 10.0 * s, row_h - 2.0 * s);
            fill_rrect(canvas, cache, hl, [(6.0 * s).round() as i32; 4], theme.popup_selected, 255);
        }

        if let Some(icon) = cmd.icon() {
            let icon_color = match cmd {
                Command::Bookmark(true) => theme.accent,
                Command::ReportBug => theme.danger,
                _ if Some(i) == hovered => theme.accent_text,
                _ => theme.muted,
            };
            cache.icons.draw(canvas, icon, menu.origin.0 + 12.0 * s, top, 18.0 * s, row_h, 14.5 * s, icon_color, 255);
        }

        let label_full = cmd.label();
        let (label, keys) = label_full.split_once('\t').unwrap_or((&label_full, ""));
        let font = fonts.get(ui);
        let baseline = top + row_h / 2.0 + size * 0.35;
        let keys_w = font.measure(keys, small);
        let right = menu.origin.0 + w - 14.0 * s;
        font.draw_clipped(canvas, label, menu.origin.0 + text_inset, baseline, size, theme.text, right - keys_w - 8.0 * s);
        if !keys.is_empty() {
            font.draw(canvas, keys, right - keys_w, baseline, small, theme.muted);
        }
    }
}

/// One row of the upgraded address-bar suggestion dropdown.
pub struct SuggestionView<'a> {
    pub title: &'a str,
    pub url: &'a str,
    pub badge: Option<&'a str>,
    pub kind: SuggestionKind,
}

pub const SUGGESTION_H: f32 = 34.0;
pub const SUGGESTION_GAP: f32 = 4.0;
pub const SUGGESTION_PAD: f32 = 6.0;

pub fn suggestion_at(x: f32, y: f32, count: usize, field: (f32, f32), top_css: f32, scale: f32) -> Option<usize> {
    let top = (top_css + SUGGESTION_GAP + SUGGESTION_PAD) * scale;
    if x < field.0 || x >= field.1 || y < top {
        return None;
    }
    let i = ((y - top) / (SUGGESTION_H * scale)) as usize;
    (i < count).then_some(i)
}

#[allow(clippy::too_many_arguments)]
pub fn paint_suggestions(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, rows: &[SuggestionView], selected: Option<usize>, hovered: Option<usize>, field: (f32, f32), top_css: f32, theme: &Theme, scale: f32) {
    if rows.is_empty() {
        return;
    }
    let s = scale;
    let x = field.0;
    let w = field.1 - field.0;
    let top = (top_css + SUGGESTION_GAP) * s;
    let row_h = SUGGESTION_H * s;
    let h = rows.len() as f32 * row_h + SUGGESTION_PAD * 2.0 * s;
    let card = Rect::new(x, top, w, h);
    let rad = (10.0 * s).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, card, [rad; 4], 0, (6.0 * s) as i32, (18.0 * s) as i32, theme);
    fill_rrect(canvas, cache, card, [rad; 4], theme.popup_bg, 255);
    stroke_rrect(canvas, cache, card, [rad; 4], s.round().max(1.0) as i32, theme.popup_border, 255);

    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);
    let size = 13.0 * s;
    let small = 11.5 * s;

    for (i, row) in rows.iter().enumerate() {
        let y = top + SUGGESTION_PAD * s + i as f32 * row_h;
        let hl = Rect::new(x + 6.0 * s, y + 1.0 * s, w - 12.0 * s, row_h - 2.0 * s);
        if Some(i) == selected {
            fill_rrect(canvas, cache, hl, [(6.0 * s).round() as i32; 4], theme.popup_selected, 255);
        } else if Some(i) == hovered {
            fill_rrect(canvas, cache, hl, [(6.0 * s).round() as i32; 4], theme.popup_hover, 255);
        }

        let (icon, icon_color) = match row.kind {
            SuggestionKind::Tab => (Icon::Tab, theme.accent),
            SuggestionKind::Bookmark => (Icon::StarFilled, theme.accent),
            SuggestionKind::History => (Icon::Clock, theme.muted),
            SuggestionKind::Search => (Icon::Search, theme.accent),
        };
        cache.icons.draw(canvas, icon, x + 14.0 * s, y, 18.0 * s, row_h, 14.5 * s, icon_color, 255);

        let baseline = y + row_h / 2.0 + size * 0.35;
        let max_x = x + w - 14.0 * s;
        let mut tx = x + 38.0 * s;

        let pill_label = row.badge.or(match row.kind {
            SuggestionKind::Tab => Some("Byt till flik"),
            _ => None,
        });
        if let Some(pill_label) = pill_label {
            let pw = fonts.get(ui_bold).measure(pill_label, small) + 12.0 * s;
            let pr = Rect::new(tx, y + (row_h - 20.0 * s) / 2.0, pw, 20.0 * s);
            fill_rrect(canvas, cache, pr, [(10.0 * s) as i32; 4], theme.accent_soft, 255);
            fonts.get(ui_bold).draw(canvas, pill_label, pr.x + 6.0 * s, pr.y + pr.h / 2.0 + small * 0.35, small, theme.accent_text);
            tx += pw + 8.0 * s;
        }

        let font = fonts.get(ui);
        let title = if row.title.is_empty() { row.url } else { row.title };
        font.draw_clipped(canvas, title, tx, baseline, size, theme.text, max_x);
        if row.kind != SuggestionKind::Search && !row.title.is_empty() && !row.url.is_empty() {
            let url_x = tx + (font.measure(title, size) + 10.0 * s).min((max_x - tx) * 0.58);
            if url_x + 30.0 * s < max_x {
                font.draw_clipped(canvas, crate::profile::typed_form(row.url), url_x, baseline, 12.0 * s, theme.accent_text, max_x);
            }
        }
    }
}

/// Site info, adblock, per-domain JS/image toggles, element zapper & hard reload popover.
#[allow(clippy::too_many_arguments)]
pub fn paint_site_popover(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    cache: &mut ChromeCache,
    host: &str,
    is_https: bool,
    adblock_enabled: bool,
    adblock_paused: bool,
    js_disabled: bool,
    images_disabled: bool,
    blocked_count: u64,
    error_count: u64,
    anchor: Rect,
    hover: ChromeHover,
    theme: &Theme,
    scale: f32,
) -> SitePopoverGeometry {
    let s = scale;
    let w = (312.0 * s).min(canvas.width as f32 - 20.0 * s);
    let h = if error_count > 0 { 324.0 } else { 282.0 } * s;
    let x = (anchor.x + anchor.w - w).clamp(10.0 * s, canvas.width as f32 - w - 10.0 * s);
    let y = anchor.y + anchor.h + 8.0 * s;
    let card = Rect::new(x, y, w, h);
    let rad = (12.0 * s).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, card, [rad; 4], 0, (6.0 * s) as i32, (20.0 * s) as i32, theme);
    fill_rrect(canvas, cache, card, [rad; 4], theme.popup_bg, 255);
    stroke_rrect(canvas, cache, card, [rad; 4], s.round().max(1.0) as i32, theme.popup_border, 255);

    let pad = 16.0 * s;
    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);
    let title_sz = 14.0 * s;
    let body_sz = 12.5 * s;
    let small_sz = 11.5 * s;

    // Hostname + connection status
    fonts.get(ui_bold).draw_clipped(canvas, host, x + pad, y + pad + 12.0 * s, title_sz, theme.text, x + w - pad);
    let (conn_text, conn_color) = if is_https {
        ("Krypterad anslutning (HTTPS)", theme.success)
    } else {
        ("Ej krypterad anslutning (HTTP)", theme.danger)
    };
    fonts.get(ui).draw_clipped(canvas, conn_text, x + pad, y + pad + 31.0 * s, body_sz, conn_color, x + w - pad);

    // Divider
    let div_y = y + pad + 44.0 * s;
    canvas.fill_rect((x + pad) as i32, div_y as i32, (w - pad * 2.0) as i32, s.max(1.0) as i32, theme.popup_sep);

    // Adblock summary
    let ab_y = div_y + 16.0 * s;
    let ab_status = if !adblock_enabled {
        "Innehållsblockeraren är avstängd globalt".to_string()
    } else if adblock_paused {
        "Blockeraren är pausad på den här sajten".to_string()
    } else if blocked_count == 0 {
        "Inga annonser/spårare blockerade här än".to_string()
    } else {
        format!("{blocked_count} blockerade annonser/spårare på sidan")
    };
    cache.icons.draw(
        canvas,
        if adblock_enabled && !adblock_paused { Icon::Shield } else { Icon::ShieldOff },
        x + pad,
        ab_y - 12.0 * s,
        18.0 * s,
        18.0 * s,
        15.0 * s,
        if adblock_enabled && !adblock_paused { theme.accent } else { theme.muted },
        255,
    );
    fonts.get(ui).draw_clipped(canvas, &ab_status, x + pad + 24.0 * s, ab_y + 1.0 * s, body_sz, theme.text, x + w - pad);

    // Primary adblock toggle button
    let btn_h = 32.0 * s;
    let toggle_rect = Rect::new(x + pad, ab_y + 14.0 * s, w - pad * 2.0, btn_h);
    let toggle_hover = hover == ChromeHover::SiteToggleAdblock;
    let (btn_bg, btn_fg, btn_label) = if !adblock_enabled {
        (if toggle_hover { theme.accent } else { theme.accent_soft }, if toggle_hover { 0xffffff } else { theme.accent_text }, "Slå på annonsblockeraren")
    } else if adblock_paused {
        (theme.accent, 0xffffff, "Aktivera skydd på den här sajten")
    } else {
        (if toggle_hover { theme.danger } else { theme.danger_soft }, if toggle_hover { 0xffffff } else { theme.danger }, "Pausa skydd på den här sajten")
    };
    fill_rrect(canvas, cache, toggle_rect, [(8.0 * s) as i32; 4], btn_bg, 255);
    let lw = fonts.get(ui_bold).measure(btn_label, body_sz);
    fonts.get(ui_bold).draw(canvas, btn_label, toggle_rect.x + (toggle_rect.w - lw) / 2.0, toggle_rect.y + toggle_rect.h / 2.0 + body_sz * 0.35, body_sz, btn_fg);

    // Per-domain JavaScript & Images toggles
    let row_h = 30.0 * s;
    let js_rect = Rect::new(x + pad, toggle_rect.y + btn_h + 10.0 * s, w - pad * 2.0, row_h);
    let img_rect = Rect::new(x + pad, js_rect.y + row_h + 4.0 * s, w - pad * 2.0, row_h);
    let draw_toggle_row = |canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, r: Rect, icon: Icon, label: &str, enabled: bool, hovered: bool| {
        if hovered {
            fill_rrect(canvas, cache, r, [(7.0 * s) as i32; 4], theme.popup_hover, 255);
        }
        cache.icons.draw(canvas, icon, r.x + 6.0 * s, r.y, 18.0 * s, r.h, 14.0 * s, if enabled { theme.text } else { theme.danger }, 255);
        fonts.get(ui).draw_clipped(canvas, label, r.x + 28.0 * s, r.y + r.h / 2.0 + body_sz * 0.35, body_sz, theme.text, r.x + r.w - 46.0 * s);
        let pill_w = 38.0 * s;
        let pill_h = 20.0 * s;
        let pr = Rect::new(r.x + r.w - pill_w - 4.0 * s, r.y + (r.h - pill_h) / 2.0, pill_w, pill_h);
        let (pbg, pfg, ptxt) = if enabled {
            (theme.accent_soft, theme.accent_text, "På")
        } else {
            (theme.danger_soft, theme.danger, "Av")
        };
        fill_rrect(canvas, cache, pr, [(10.0 * s) as i32; 4], pbg, 255);
        let pw = fonts.get(ui_bold).measure(ptxt, small_sz);
        fonts.get(ui_bold).draw(canvas, ptxt, pr.x + (pr.w - pw) / 2.0, pr.y + pr.h / 2.0 + small_sz * 0.35, small_sz, pfg);
    };
    draw_toggle_row(canvas, fonts, cache, js_rect, Icon::Code, "JavaScript på domänen", !js_disabled, hover == ChromeHover::SiteToggleJs);
    draw_toggle_row(canvas, fonts, cache, img_rect, Icon::Image, "Bilder på domänen", !images_disabled, hover == ChromeHover::SiteToggleImages);

    // Divider before quick tools
    let div2_y = img_rect.y + row_h + 9.0 * s;
    canvas.fill_rect((x + pad) as i32, div2_y as i32, (w - pad * 2.0) as i32, s.max(1.0) as i32, theme.popup_sep);

    // Side-by-side action buttons: Element Zapper & Hard Reload (No Cache)
    let gap = 8.0 * s;
    let half_w = (w - pad * 2.0 - gap) / 2.0;
    let tools_y = div2_y + 10.0 * s;
    let zapper = Rect::new(x + pad, tools_y, half_w, btn_h);
    let hard_reload = Rect::new(x + pad + half_w + gap, tools_y, half_w, btn_h);
    let draw_tool_btn = |canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, r: Rect, icon: Icon, label: &str, hovered: bool| {
        fill_rrect(canvas, cache, r, [(8.0 * s) as i32; 4], if hovered { theme.btn_hover } else { theme.popup_hover }, 255);
        stroke_rrect(canvas, cache, r, [(8.0 * s) as i32; 4], s.round().max(1.0) as i32, theme.popup_border, 255);
        let tw = fonts.get(ui).measure(label, small_sz);
        let total = 16.0 * s + tw;
        let sx = r.x + (r.w - total) / 2.0;
        cache.icons.draw(canvas, icon, sx, r.y, 14.0 * s, r.h, 13.0 * s, theme.text, 255);
        fonts.get(ui).draw(canvas, label, sx + 17.0 * s, r.y + r.h / 2.0 + small_sz * 0.35, small_sz, theme.text);
    };
    draw_tool_btn(canvas, fonts, cache, zapper, Icon::Zap, "Ta bort element", hover == ChromeHover::SiteZapper);
    draw_tool_btn(canvas, fonts, cache, hard_reload, Icon::Reload, "Utan cache", hover == ChromeHover::SiteHardReload);

    let show_errors = if error_count > 0 {
        let er = Rect::new(x + pad, tools_y + btn_h + 10.0 * s, w - pad * 2.0, btn_h);
        let eh = hover == ChromeHover::SiteShowErrors;
        fill_rrect(canvas, cache, er, [(8.0 * s) as i32; 4], if eh { theme.btn_hover } else { theme.popup_hover }, 255);
        stroke_rrect(canvas, cache, er, [(8.0 * s) as i32; 4], s.round().max(1.0) as i32, theme.popup_border, 255);
        let el = format!("Visa {error_count} sidfel och blockerade");
        let ew = fonts.get(ui).measure(&el, body_sz);
        fonts.get(ui).draw(canvas, &el, er.x + (er.w - ew) / 2.0, er.y + er.h / 2.0 + body_sz * 0.35, body_sz, theme.text);
        Some(er)
    } else {
        None
    };

    SitePopoverGeometry { card, toggle_adblock: toggle_rect, toggle_js: js_rect, toggle_images: img_rect, zapper, hard_reload, show_errors }
}

/// The hovered link's URL pill in the bottom corner (moves right if cursor is in bottom-left).
pub fn paint_status(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, text: &str, cursor: (f32, f32), theme: &Theme, scale: f32) {
    let s = scale;
    let size = 11.5 * s;
    let key = view::ui_font(fonts);
    let font = fonts.get(key);
    let max_w = canvas.width as f32 * 0.55;
    let w = font.measure(text, size).min(max_w) + 20.0 * s;
    let h = 24.0 * s;
    let y = canvas.height as f32 - h - 6.0 * s;
    let dodge_left = cursor.0 < w + 24.0 * s && cursor.1 > canvas.height as f32 - h - 36.0 * s;
    let x = if dodge_left { canvas.width as f32 - w - 8.0 * s } else { 8.0 * s };
    let pill = Rect::new(x, y, w, h);
    let rad = (6.0 * s).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, pill, [rad; 4], 0, (2.0 * s) as i32, (8.0 * s) as i32, theme);
    fill_rrect(canvas, cache, pill, [rad; 4], theme.popup_bg, 245);
    stroke_rrect(canvas, cache, pill, [rad; 4], s.round().max(1.0) as i32, theme.popup_border, 255);
    font.draw_clipped(canvas, text, x + 10.0 * s, y + h / 2.0 + size * 0.35, size, theme.muted, x + w - 10.0 * s);
}

/// Themed download bar at the bottom of the window.
#[allow(clippy::too_many_arguments)]
pub fn paint_download_bar(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, title: &str, detail: &str, failed: bool, actions: &[BarAction], hover: ChromeHover, theme: &Theme, scale: f32, geometry: &mut BarGeometry) {
    let s = scale;
    let h = view::BAR_H * s;
    let top = canvas.height as f32 - h;
    canvas.set_clip(None);
    canvas.fill_rect(0, top as i32, canvas.width as i32, h as i32 + 1, theme.toolbar_bg);
    canvas.fill_rect(0, top as i32, canvas.width as i32, s.max(1.0) as i32, theme.toolbar_line);
    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);
    let size = 12.5 * s;
    let base = top + h / 2.0 + size * 0.35;

    let mut right = canvas.width as f32 - 10.0 * s;
    geometry.buttons.clear();
    for &a in actions.iter().rev() {
        let is_hover = hover == ChromeHover::DownloadBtn(a);
        if a == BarAction::Close {
            let sz = 26.0 * s;
            let r = Rect::new(right - sz, top + (h - sz) / 2.0, sz, sz);
            if is_hover {
                fill_rrect(canvas, cache, r, [(sz / 2.0) as i32; 4], theme.btn_hover, 255);
            }
            cache.icons.draw(canvas, Icon::Close, r.x, r.y, r.w, r.h, 13.0 * s, if is_hover { theme.text } else { theme.muted }, 255);
            geometry.buttons.push((r.x, r.x + r.w, a));
            right = r.x - 8.0 * s;
        } else {
            let label = match a {
                BarAction::Open => "Öppna",
                BarAction::ShowInFolder => "Visa i mapp",
                BarAction::All => "Alla hämtningar",
                BarAction::Close => "",
            };
            let w = fonts.get(ui_bold).measure(label, size) + 22.0 * s;
            let bh = (h - 14.0 * s).max(22.0 * s);
            let r = Rect::new(right - w, top + (h - bh) / 2.0, w, bh);
            let primary = a == BarAction::Open;
            let (bg, fg) = if primary {
                (theme.accent, 0xffffff)
            } else if is_hover {
                (theme.btn_hover, theme.text)
            } else {
                (theme.popup_bg, theme.text)
            };
            fill_rrect(canvas, cache, r, [(7.0 * s) as i32; 4], bg, 255);
            if !primary {
                stroke_rrect(canvas, cache, r, [(7.0 * s) as i32; 4], s.round().max(1.0) as i32, theme.popup_border, 255);
            }
            fonts.get(ui_bold).draw_clipped(canvas, label, r.x + 11.0 * s, base, size, fg, r.x + r.w - 4.0 * s);
            geometry.buttons.push((r.x, r.x + r.w, a));
            right = r.x - 6.0 * s;
        }
    }

    let badge = Rect::new(12.0 * s, top + (h - 24.0 * s) / 2.0, 24.0 * s, 24.0 * s);
    fill_rrect(canvas, cache, badge, [(6.0 * s) as i32; 4], if failed { theme.danger_soft } else { theme.accent_soft }, 255);
    cache.icons.draw(canvas, if failed { Icon::Warning } else { Icon::Download }, badge.x, badge.y, badge.w, badge.h, 14.0 * s, if failed { theme.danger } else { theme.accent_text }, 255);

    let title_x = badge.x + badge.w + 10.0 * s;
    let title_w = fonts.get(ui_bold).measure(title, size).min((right - title_x) * 0.55);
    fonts.get(ui_bold).draw_clipped(canvas, title, title_x, base, size, theme.text, title_x + title_w);
    fonts.get(ui).draw_clipped(canvas, detail, title_x + title_w + 10.0 * s, base, size, if failed { theme.danger } else { theme.muted }, right - 8.0 * s);
    geometry.top = Some(top);
}

/// Upgraded developer console (F12): monospace font, header bar, clear/close buttons, resizable, scrollable.
#[allow(clippy::too_many_arguments)]
pub fn paint_console(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    cache: &mut ChromeCache,
    lines: &[String],
    input: &str,
    height_px: f32,
    scroll_from_bottom: usize,
    top_css: f32,
    hover: ChromeHover,
    theme: &Theme,
    scale: f32,
) -> ConsoleGeometry {
    let s = scale;
    let top_limit = top_css * s + 40.0 * s;
    let max_h = (canvas.height as f32 - top_limit).max(96.0 * s);
    let h = height_px.clamp(96.0 * s, max_h);
    let y0 = canvas.height as f32 - h;
    let w = canvas.width as f32;
    canvas.set_clip(None);

    // Panel background + header bar
    let header_h = 28.0 * s;
    canvas.fill_rect(0, y0 as i32, w as i32, h as i32, theme.console_bg);
    canvas.fill_rect(0, y0 as i32, w as i32, header_h as i32, theme.console_header);
    canvas.fill_rect(0, y0 as i32, w as i32, (2.0 * s).max(1.0) as i32, if hover == ChromeHover::ConsoleResize { theme.accent } else { theme.console_border });
    canvas.fill_rect(0, (y0 + header_h) as i32, w as i32, s.max(1.0) as i32, theme.console_border);

    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);
    let mono = view::mono_font(fonts);
    let h_size = 12.0 * s;
    let m_size = 12.0 * s;
    let line_h = 17.0 * s;

    // Header title + error count pill
    cache.icons.draw(canvas, Icon::Console, 8.0 * s, y0, 20.0 * s, header_h, 13.5 * s, theme.console_muted, 255);
    fonts.get(ui_bold).draw(canvas, "Konsol", 32.0 * s, y0 + header_h / 2.0 + h_size * 0.35, h_size, theme.console_text);
    let errs = lines.iter().filter(|l| l.starts_with('✖')).count();
    if errs > 0 {
        let el = format!("{errs} fel");
        let ew = fonts.get(ui_bold).measure(&el, 11.0 * s) + 12.0 * s;
        let er = Rect::new(82.0 * s, y0 + (header_h - 18.0 * s) / 2.0, ew, 18.0 * s);
        fill_rrect(canvas, cache, er, [(9.0 * s) as i32; 4], theme.danger_soft, 255);
        fonts.get(ui_bold).draw(canvas, &el, er.x + 6.0 * s, er.y + er.h / 2.0 + 11.0 * s * 0.35, 11.0 * s, theme.danger);
    }

    // Header buttons: Clear & Close
    let btn_sz = 22.0 * s;
    let btn_y = y0 + (header_h - btn_sz) / 2.0;
    let close = Rect::new(w - btn_sz - 6.0 * s, btn_y, btn_sz, btn_sz);
    let clear = Rect::new(close.x - btn_sz - 4.0 * s, btn_y, btn_sz, btn_sz);
    for (r, icon, h_kind) in [(clear, Icon::Trash, ChromeHover::ConsoleClear), (close, Icon::Close, ChromeHover::ConsoleClose)] {
        if hover == h_kind {
            fill_rrect(canvas, cache, r, [(5.0 * s) as i32; 4], theme.console_border, 255);
        }
        cache.icons.draw(canvas, icon, r.x, r.y, r.w, r.h, 13.0 * s, if hover == h_kind { theme.console_text } else { theme.console_muted }, 255);
    }

    // Output lines (scrollable from bottom)
    let input_h = 26.0 * s;
    let body_top = y0 + header_h + 4.0 * s;
    let body_h = (h - header_h - input_h - 8.0 * s).max(line_h);
    let rows = (body_h / line_h).floor().max(1.0) as usize;
    let max_scroll = lines.len().saturating_sub(rows);
    let scroll = scroll_from_bottom.min(max_scroll);
    let end = lines.len().saturating_sub(scroll);
    let start = end.saturating_sub(rows);
    let max_w = w - 16.0 * s;

    let mfont = fonts.get(mono);
    for (i, line) in lines[start..end].iter().enumerate() {
        let color = if line.starts_with('✖') { theme.console_error } else { theme.console_text };
        let text: String = line.chars().map(|c| if c == '\n' { ' ' } else { c }).take(400).collect();
        let baseline = body_top + line_h * (i as f32 + 0.78);
        mfont.draw_clipped(canvas, &text, 10.0 * s, baseline, m_size, color, max_w);
    }
    if lines.is_empty() {
        fonts.get(ui).draw(canvas, "Inga meddelanden än — skriv JavaScript nedan och tryck Enter.", 10.0 * s, body_top + line_h * 0.78, h_size, theme.console_muted);
    } else if scroll > 0 {
        let note = format!("↑ {scroll} nyare rader nedan");
        let nw = fonts.get(ui).measure(&note, 11.0 * s) + 12.0 * s;
        let nr = Rect::new(w - nw - 12.0 * s, body_top + 2.0 * s, nw, 18.0 * s);
        fill_rrect(canvas, cache, nr, [(9.0 * s) as i32; 4], theme.console_header, 230);
        fonts.get(ui).draw(canvas, &note, nr.x + 6.0 * s, nr.y + 13.0 * s, 11.0 * s, theme.console_prompt);
    }

    // Input prompt bar
    let input_top = canvas.height as f32 - input_h;
    canvas.fill_rect(0, input_top as i32, w as i32, input_h as i32, theme.console_input_bg);
    canvas.fill_rect(0, input_top as i32, w as i32, s.max(1.0) as i32, theme.console_border);
    let prompt = format!("› {input}▏");
    fonts.get(mono).draw_clipped(canvas, &prompt, 10.0 * s, input_top + input_h * 0.68, m_size, theme.console_prompt, max_w);

    ConsoleGeometry {
        panel: Rect::new(0.0, y0, w, h),
        resize: Rect::new(0.0, y0 - 3.0 * s, w, 7.0 * s),
        clear,
        close,
    }
}

/// Upgraded load timing chart (F9): rounded shadowed card with smooth bars.
pub fn paint_timings(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, title: &str, rows: &[TimingRow], top_css: f32, theme: &Theme, scale: f32) {
    let s = scale;
    let size = 12.0 * s;
    let row_h = 20.0 * s;
    let pad = 14.0 * s;
    let label_w = 172.0 * s;
    let value_w = 64.0 * s;
    let w = (canvas.width as f32 - 24.0 * s).min(540.0 * s);
    let bar_w = (w - label_w - value_w - pad * 2.0).max(20.0 * s);
    let h = pad * 2.0 + 24.0 * s + row_h * rows.len().max(1) as f32 + 4.0 * s;
    let card = Rect::new(canvas.width as f32 - w - 12.0 * s, top_css * s + 10.0 * s, w, h);
    let rad = (10.0 * s).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, card, [rad; 4], 0, (6.0 * s) as i32, (18.0 * s) as i32, theme);
    fill_rrect(canvas, cache, card, [rad; 4], theme.console_bg, 248);
    stroke_rrect(canvas, cache, card, [rad; 4], s.round().max(1.0) as i32, theme.console_border, 255);

    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);
    fonts.get(ui_bold).draw_clipped(canvas, title, card.x + pad, card.y + pad + 11.0 * s, size, theme.console_text, card.x + w - pad);
    let top = card.y + pad + 24.0 * s;
    if rows.is_empty() {
        fonts.get(ui).draw(canvas, "Inga mätvärden än", card.x + pad, top + row_h * 0.72, size, theme.console_muted);
        return;
    }
    let end = rows.iter().map(|r| r.start + r.ms).fold(1.0f32, f32::max);
    let bars_x = card.x + pad + label_w;
    for i in 1..4 {
        let gx = bars_x + bar_w * i as f32 / 4.0;
        canvas.fill_rect(gx as i32, top as i32, s.max(1.0) as i32, (row_h * rows.len() as f32) as i32, theme.console_border);
    }
    for (i, row) in rows.iter().enumerate() {
        let y = top + row_h * i as f32;
        fonts.get(ui).draw_clipped(canvas, &row.label, card.x + pad, y + row_h * 0.72, size, theme.console_text, card.x + pad + label_w - 8.0 * s);
        let bx = bars_x + bar_w * (row.start / end);
        let bw = (bar_w * (row.ms / end)).max(3.0 * s);
        let bar = Rect::new(bx, y + 4.0 * s, bw, row_h - 8.0 * s);
        fill_rrect(canvas, cache, bar, [(3.0 * s) as i32; 4], row.color, 255);
        let value = if row.ms >= 10_000.0 { format!("{:.1} s", row.ms / 1000.0) } else { format!("{} ms", row.ms.round()) };
        let vw = fonts.get(ui).measure(&value, 11.5 * s);
        fonts.get(ui).draw(canvas, &value, card.x + w - pad - vw, y + row_h * 0.72, 11.5 * s, theme.console_muted);
    }
}

/// Delayed hover tooltip pill positioned near the cursor inside window bounds.
pub fn paint_tooltip(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, text: &str, cursor: (f32, f32), theme: &Theme, scale: f32) {
    if text.is_empty() {
        return;
    }
    let s = scale;
    let size = 11.5 * s;
    let ui = view::ui_font(fonts);
    let max_w = (360.0 * s).min(canvas.width as f32 - 20.0 * s);
    let tw = fonts.get(ui).measure(text, size).min(max_w);
    let w = tw + 16.0 * s;
    let h = 25.0 * s;
    let x = (cursor.0 + 4.0 * s).clamp(8.0 * s, (canvas.width as f32 - w - 8.0 * s).max(8.0 * s));
    let mut y = cursor.1 + 20.0 * s;
    if y + h > canvas.height as f32 - 8.0 * s {
        y = (cursor.1 - h - 8.0 * s).max(8.0 * s);
    }
    let pill = Rect::new(x, y, w, h);
    let rad = (6.0 * s).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, pill, [rad; 4], 0, (3.0 * s) as i32, (10.0 * s) as i32, theme);
    fill_rrect(canvas, cache, pill, [rad; 4], theme.tooltip_bg, 245);
    stroke_rrect(canvas, cache, pill, [rad; 4], s.round().max(1.0) as i32, theme.tooltip_border, 255);
    fonts.get(ui).draw_clipped(canvas, text, x + 8.0 * s, y + h / 2.0 + size * 0.35, size, theme.tooltip_text, x + w - 8.0 * s);
}

/// Subtle bottom-center transient confirmation toast pill.
pub fn paint_toast(canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, text: &str, theme: &Theme, scale: f32) {
    let s = scale;
    let size = 12.5 * s;
    let ui_bold = view::ui_font_bold(fonts);
    let tw = fonts.get(ui_bold).measure(text, size);
    let w = tw + 42.0 * s;
    let h = 32.0 * s;
    let x = (canvas.width as f32 - w) / 2.0;
    let y = canvas.height as f32 - h - 22.0 * s;
    let pill = Rect::new(x, y, w, h);
    let rad = (h / 2.0).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, pill, [rad; 4], 0, (4.0 * s) as i32, (14.0 * s) as i32, theme);
    fill_rrect(canvas, cache, pill, [rad; 4], theme.tooltip_bg, 245);
    stroke_rrect(canvas, cache, pill, [rad; 4], s.round().max(1.0) as i32, theme.tooltip_border, 255);
    cache.icons.draw(canvas, Icon::Check, x + 10.0 * s, y, 18.0 * s, h, 14.0 * s, theme.success, 255);
    fonts.get(ui_bold).draw(canvas, text, x + 31.0 * s, y + h / 2.0 + size * 0.35, size, theme.tooltip_text);
}

/// Centered searchable Command & Tab Palette (`Ctrl+K` / `Ctrl+Shift+A`).
pub fn paint_command_palette(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    cache: &mut ChromeCache,
    palette: &crate::power::PaletteState,
    theme: &Theme,
    scale: f32,
) -> PaletteGeometry {
    let s = scale;
    let cw = canvas.width as f32;
    let ch = canvas.height as f32;
    canvas.set_clip(None);
    // Subtle backdrop dim.
    canvas.blend_rect(0, 0, canvas.width as i32, canvas.height as i32, 0x000000, if theme.is_dark { 115 } else { 70 });

    let w = (560.0 * s).min(cw - 32.0 * s).max(260.0 * s);
    let input_h = 46.0 * s;
    let row_h = 38.0 * s;
    let foot_h = 26.0 * s;
    let visible = palette.visible_count().min(crate::power::PALETTE_VISIBLE);
    let list_h = if visible == 0 { 42.0 * s } else { visible as f32 * row_h + 8.0 * s };
    let h = input_h + list_h + foot_h;
    let x = ((cw - w) / 2.0).round();
    let y = (86.0 * s).min((ch - h - 16.0 * s).max(16.0 * s)).round();
    let card = Rect::new(x, y, w, h);
    let rad = (14.0 * s).round() as i32;

    shadow_rrect(canvas, cache, card, [rad; 4], 0, (10.0 * s) as i32, (28.0 * s) as i32, theme);
    fill_rrect(canvas, cache, card, [rad; 4], theme.popup_bg, 255);
    stroke_rrect(canvas, cache, card, [rad; 4], s.round().max(1.0) as i32, theme.popup_border, 255);

    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);
    let pad = 16.0 * s;

    // Input row
    cache.icons.draw(canvas, Icon::Search, x + pad - 2.0 * s, y, 20.0 * s, input_h, 16.0 * s, theme.accent, 255);
    let text_x = x + pad + 26.0 * s;
    let text_max = x + w - pad;
    let input_sz = 14.5 * s;
    let input_base = y + input_h / 2.0 + input_sz * 0.35;
    if palette.edit.text().is_empty() {
        fonts.get(ui).draw_clipped(canvas, "Sök flikar, bokmärken eller kommandon… (> för bara kommandon)", text_x, input_base, 13.0 * s, theme.muted, text_max);
    } else {
        let font = fonts.get(ui);
        let txt = palette.edit.text();
        if let Some((a, b)) = palette.edit.selection() {
            let sx = text_x + font.measure(&txt[..a], input_sz);
            let sw = font.measure(&txt[a..b], input_sz);
            canvas.blend_rect(sx as i32, (y + 11.0 * s) as i32, sw.max(2.0) as i32, (input_h - 22.0 * s) as i32, theme.accent, 64);
        }
        font.draw_clipped(canvas, txt, text_x, input_base, input_sz, theme.text, text_max);
        let cx = (text_x + font.measure(&txt[..palette.edit.caret()], input_sz)).min(text_max);
        canvas.fill_rect(cx as i32, (y + 11.0 * s) as i32, (1.5 * s).max(1.0) as i32, (input_h - 22.0 * s) as i32, theme.accent);
    }

    // Divider under input
    let list_top = y + input_h;
    canvas.fill_rect(x as i32, list_top as i32, w as i32, s.max(1.0) as i32, theme.popup_sep);

    // Rows
    let mut rows = Vec::new();
    let title_sz = 13.0 * s;
    let sub_sz = 11.5 * s;
    if visible == 0 {
        fonts.get(ui).draw_clipped(canvas, "Inga träffar", x + pad, list_top + 26.0 * s, title_sz, theme.muted, x + w - pad);
    } else if palette.filtered.is_empty() {
        let raw_q = palette.edit.text().trim();
        let q = raw_q.strip_prefix('>').unwrap_or(raw_q).trim();
        let rr = Rect::new(x + 6.0 * s, list_top + 4.0 * s, w - 12.0 * s, row_h);
        fill_rrect(canvas, cache, rr, [(8.0 * s) as i32; 4], theme.accent_soft, 255);
        cache.icons.draw(canvas, Icon::Search, rr.x + 10.0 * s, rr.y, 18.0 * s, rr.h, 15.0 * s, theme.accent, 255);
        let label = format!("Gå till eller sök efter ”{q}”");
        fonts.get(ui_bold).draw_clipped(canvas, &label, rr.x + 36.0 * s, rr.y + rr.h / 2.0 + title_sz * 0.35, title_sz, theme.text, rr.x + rr.w - 12.0 * s);
        rows.push((0, rr));
    } else {
        let start = palette.scroll.min(palette.filtered.len().saturating_sub(1));
        let end = (start + crate::power::PALETTE_VISIBLE).min(palette.filtered.len());
        for (slot, row_idx) in (start..end).enumerate() {
            let item = &palette.all[palette.filtered[row_idx]];
            let rr = Rect::new(x + 6.0 * s, list_top + 4.0 * s + slot as f32 * row_h, w - 12.0 * s, row_h);
            let is_sel = row_idx == palette.selected;
            let is_hov = palette.hover == Some(row_idx);
            if is_sel {
                fill_rrect(canvas, cache, rr, [(8.0 * s) as i32; 4], theme.accent_soft, 255);
            } else if is_hov {
                fill_rrect(canvas, cache, rr, [(8.0 * s) as i32; 4], theme.popup_hover, 255);
            }
            let icon_col = if is_sel || item.active { theme.accent } else { theme.muted };
            cache.icons.draw(canvas, item.icon, rr.x + 10.0 * s, rr.y, 18.0 * s, rr.h, 15.0 * s, icon_col, 255);

            // Right-side badge or shortcut
            let right_label = if !item.shortcut.is_empty() { item.shortcut.as_str() } else { item.kind.badge() };
            let rw = fonts.get(ui).measure(right_label, sub_sz);
            let right_x = rr.x + rr.w - rw - 12.0 * s;
            let pill = Rect::new(right_x - 6.0 * s, rr.y + (rr.h - 20.0 * s) / 2.0, rw + 12.0 * s, 20.0 * s);
            fill_rrect(canvas, cache, pill, [(5.0 * s) as i32; 4], if is_sel { theme.popup_bg } else { theme.popup_hover }, 255);
            fonts.get(ui).draw(canvas, right_label, right_x, rr.y + rr.h / 2.0 + sub_sz * 0.35, sub_sz, theme.muted);

            let max_text_x = pill.x - 10.0 * s;
            let tx = rr.x + 36.0 * s;
            if item.subtitle.is_empty() {
                let f = if is_sel { ui_bold } else { ui };
                fonts.get(f).draw_clipped(canvas, &item.title, tx, rr.y + rr.h / 2.0 + title_sz * 0.35, title_sz, theme.text, max_text_x);
            } else {
                let f = if is_sel { ui_bold } else { ui };
                fonts.get(f).draw_clipped(canvas, &item.title, tx, rr.y + 16.0 * s, title_sz, theme.text, max_text_x);
                fonts.get(ui).draw_clipped(canvas, &item.subtitle, tx, rr.y + 31.0 * s, sub_sz, theme.muted, max_text_x);
            }
            rows.push((row_idx, rr));
        }
    }

    // Footer bar
    let foot_y = y + h - foot_h;
    canvas.fill_rect(x as i32, foot_y as i32, w as i32, s.max(1.0) as i32, theme.popup_sep);
    let total = palette.filtered.len();
    let hint = format!("↑↓ välj · Enter kör · Esc stäng · {total} poster");
    fonts.get(ui).draw_clipped(canvas, &hint, x + pad, foot_y + foot_h / 2.0 + sub_sz * 0.35, sub_sz, theme.muted, x + w - pad);

    PaletteGeometry { card, rows }
}

/// Interactive DOM Element Zapper overlay: highlights hovered element + banner pill.
pub fn paint_zapper_overlay(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    cache: &mut ChromeCache,
    target: Option<(Rect, &str)>,
    top_px: f32,
    theme: &Theme,
    scale: f32,
) {
    let s = scale;
    let ui_bold = view::ui_font_bold(fonts);
    let label_sz = 11.5 * s;

    if let Some((rect, label)) = target {
        let rx = rect.x.max(0.0);
        let ry = rect.y.max(top_px);
        let rr = (rect.x + rect.w).min(canvas.width as f32);
        let rb = (rect.y + rect.h).min(canvas.height as f32);
        let rw = (rr - rx).max(0.0);
        let rh = (rb - ry).max(0.0);
        if rw >= 2.0 && rh >= 2.0 {
            let bw = (2.0 * s).round().max(2.0) as i32;
            canvas.set_clip(None);
            canvas.blend_rect(rx as i32, ry as i32, rw as i32, rh as i32, theme.danger, 55);
            canvas.fill_rect(rx as i32, ry as i32, rw as i32, bw, theme.danger);
            canvas.fill_rect(rx as i32, (rb as i32 - bw).max(ry as i32), rw as i32, bw, theme.danger);
            canvas.fill_rect(rx as i32, ry as i32, bw, rh as i32, theme.danger);
            canvas.fill_rect((rr as i32 - bw).max(rx as i32), ry as i32, bw, rh as i32, theme.danger);

            let tw = fonts.get(ui_bold).measure(label, label_sz).min(300.0 * s);
            let pw = tw + 14.0 * s;
            let ph = 22.0 * s;
            let px = rx.clamp(6.0 * s, (canvas.width as f32 - pw - 6.0 * s).max(6.0 * s));
            let py = if ry - ph - 4.0 * s >= top_px { ry - ph - 4.0 * s } else { (ry + 4.0 * s).min(canvas.height as f32 - ph - 4.0 * s) };
            let pill = Rect::new(px, py, pw, ph);
            fill_rrect(canvas, cache, pill, [(5.0 * s) as i32; 4], theme.danger, 240);
            fonts.get(ui_bold).draw_clipped(canvas, label, px + 7.0 * s, py + ph / 2.0 + label_sz * 0.35, label_sz, 0xffffff, px + pw - 7.0 * s);
        }
    }

    // Bottom status banner explaining controls.
    let msg = "Element-zapper · klicka för att ta bort · Skift+klick för flera · Esc avbryt";
    let sz = 12.0 * s;
    let tw = fonts.get(ui_bold).measure(msg, sz);
    let w = (tw + 40.0 * s).min(canvas.width as f32 - 20.0 * s);
    let h = 32.0 * s;
    let x = (canvas.width as f32 - w) / 2.0;
    let y = canvas.height as f32 - h - 18.0 * s;
    let pill = Rect::new(x, y, w, h);
    let rad = (h / 2.0).round() as i32;
    canvas.set_clip(None);
    shadow_rrect(canvas, cache, pill, [rad; 4], 0, (4.0 * s) as i32, (14.0 * s) as i32, theme);
    fill_rrect(canvas, cache, pill, [rad; 4], theme.tooltip_bg, 245);
    stroke_rrect(canvas, cache, pill, [rad; 4], s.round().max(1.0) as i32, theme.danger, 255);
    cache.icons.draw(canvas, Icon::Zap, x + 10.0 * s, y, 18.0 * s, h, 14.0 * s, theme.danger, 255);
    fonts.get(ui_bold).draw_clipped(canvas, msg, x + 30.0 * s, y + h / 2.0 + sz * 0.35, sz, theme.tooltip_text, x + w - 10.0 * s);
}

/// Keyboard Link Hints overlay (`Alt+F`): amber badges over clickable elements.
pub fn paint_link_hints(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    cache: &mut ChromeCache,
    hints: &[(String, Rect)],
    typed: &str,
    top_px: f32,
    theme: &Theme,
    scale: f32,
) {
    let s = scale;
    let ui_bold = view::ui_font_bold(fonts);
    let sz = 11.0 * s;
    let badge_h = 18.0 * s;
    let rad = (4.0 * s).round().max(2.0) as i32;
    let bg = 0xf5c542u32;
    let border = 0x8a6500u32;
    let fg = 0x181818u32;
    let matched_fg = 0x9a3412u32;

    canvas.set_clip(None);
    for (label, rect) in hints {
        let up = label.to_ascii_uppercase();
        let tw = fonts.get(ui_bold).measure(&up, sz);
        let bw = tw + 10.0 * s;
        let bx = rect.x.clamp(2.0 * s, (canvas.width as f32 - bw - 2.0 * s).max(2.0 * s));
        let by = rect.y.clamp(top_px + 2.0 * s, (canvas.height as f32 - badge_h - 2.0 * s).max(top_px + 2.0 * s));
        let pill = Rect::new(bx, by, bw, badge_h);
        fill_rrect(canvas, cache, pill, [rad; 4], bg, 245);
        stroke_rrect(canvas, cache, pill, [rad; 4], s.round().max(1.0) as i32, border, 255);
        let baseline = by + badge_h / 2.0 + sz * 0.35;
        let tx = bx + 5.0 * s;
        if !typed.is_empty() && typed.len() <= up.len() {
            let prefix = &up[..typed.len()];
            let rest = &up[typed.len()..];
            let pw = fonts.get(ui_bold).measure(prefix, sz);
            fonts.get(ui_bold).draw_clipped(canvas, prefix, tx, baseline, sz, matched_fg, bx + bw - 3.0 * s);
            fonts.get(ui_bold).draw_clipped(canvas, rest, tx + pw, baseline, sz, fg, bx + bw - 3.0 * s);
        } else {
            fonts.get(ui_bold).draw_clipped(canvas, &up, tx, baseline, sz, fg, bx + bw - 3.0 * s);
        }
    }

    let msg = if typed.is_empty() {
        format!("Länkhints ({} mål) · skriv bokstäver · Esc avbryt", hints.len())
    } else {
        format!("Länkhints · \"{}\" ({} kvar) · Backsteg / Esc", typed.to_ascii_uppercase(), hints.len())
    };
    let bsz = 12.0 * s;
    let tw = fonts.get(ui_bold).measure(&msg, bsz);
    let w = (tw + 32.0 * s).min(canvas.width as f32 - 20.0 * s);
    let h = 32.0 * s;
    let x = (canvas.width as f32 - w) / 2.0;
    let y = canvas.height as f32 - h - 18.0 * s;
    let pill = Rect::new(x, y, w, h);
    let brad = (h / 2.0).round() as i32;
    shadow_rrect(canvas, cache, pill, [brad; 4], 0, (4.0 * s) as i32, (14.0 * s) as i32, theme);
    fill_rrect(canvas, cache, pill, [brad; 4], theme.tooltip_bg, 245);
    stroke_rrect(canvas, cache, pill, [brad; 4], s.round().max(1.0) as i32, bg, 255);
    fonts.get(ui_bold).draw_clipped(canvas, &msg, x + 16.0 * s, y + h / 2.0 + bsz * 0.35, bsz, theme.tooltip_text, x + w - 12.0 * s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Density, ThemeMode};

    #[test]
    fn toolbar_paints_and_hit_tests_all_regions() {
        let mut canvas = Canvas::new(1100, 200);
        let mut fonts = FontLibrary::new();
        let mut cache = ChromeCache::default();
        let mut geo = ChromeGeometry::default();
        let tabs = [
            TabView { title: "Pinned", pinned: true, loading: false, audible: false, muted: false, duplicate: crate::tab_duplicates::DuplicateKind::None, favicon: None },
            TabView { title: "Example", pinned: false, loading: true, audible: true, muted: false, duplicate: crate::tab_duplicates::DuplicateKind::None, favicon: None },
        ];
        let state = ChromeState {
            tabs: &tabs,
            active: 1,
            dragging_tab: None,
            spinner_frame: 3,
            can_back: true,
            can_forward: false,
            address: "https://example.com/path",
            edit: None,
            bookmarked: Some(true),
            loading: true,
            zoom: 1.25,
            zoom_text_only: false,
            progress: Some(0.5),
            info: "",
            info_alert: false,
            error_count: 2,
            show_load_stats: false,
            adblock_enabled: true,
            adblock_paused: false,
            adblock_blocked: 7,
            is_web_page: true,
            menu_open: false,
            preview_close_duplicates: false,
            update_available: false,
            site_popover_open: false,
            hover: ChromeHover::None,
            pressed: None,
            theme: Theme::for_mode(ThemeMode::Dark),
            metrics: Metrics::for_density(Density::Compact),
            gpu_loading_overlay: false,
            vertical_tabs: false,
            vertical_tabs_mode: crate::settings::VerticalTabsMode::Expanded,
            sidebar_revealed: false,
            vertical_tab_scroll: 0.0,
        };
        paint_toolbar(&mut canvas, &mut fonts, &mut cache, &state, 1.0, &mut geo);
        assert_eq!(geo.tabs.len(), 2);
        assert!(geo.tabs[0].2.is_none(), "pinned tab has no close button");
        assert!(geo.tabs[1].2.is_some(), "active regular tab has close button");
        let center = |r: Rect| (r.x + r.w / 2.0, r.y + r.h / 2.0);
        assert_eq!(geo.hit(center(geo.tabs[0].1).0, center(geo.tabs[0].1).1), ChromeHover::Tab(0));
        let close = geo.tabs[1].2.unwrap();
        assert_eq!(geo.hit(center(close).0, center(close).1), ChromeHover::TabClose(1));
        assert_eq!(geo.hit(center(geo.new_tab).0, center(geo.new_tab).1), ChromeHover::NewTab);
        assert_eq!(geo.hit(center(geo.nav[0].1).0, center(geo.nav[0].1).1), ChromeHover::Nav(Button::Back));
        let shield = geo.adblock.unwrap();
        assert_eq!(geo.hit(center(shield).0, center(shield).1), ChromeHover::Adblock);
        let zoom = geo.zoom.unwrap();
        assert_eq!(geo.hit(center(zoom).0, center(zoom).1), ChromeHover::Zoom);
        let star = geo.star.unwrap();
        assert_eq!(geo.hit(center(star).0, center(star).1), ChromeHover::Star);
        let info = geo.info.unwrap();
        assert_eq!(geo.hit(center(info).0, center(info).1), ChromeHover::LoadInfo);
        assert_eq!(geo.hit(center(geo.bug).0, center(geo.bug).1), ChromeHover::Bug);
        assert_eq!(geo.hit(center(geo.menu).0, center(geo.menu).1), ChromeHover::Menu);
    }

    #[test]
    fn duplicate_tab_indicators_render_distinct_pixels_hash_and_tooltips() {
        use crate::tab_duplicates::DuplicateKind;

        fn make_state<'a>(tabs: &'a [TabView<'a>], hover: ChromeHover, preview: bool, mode: ThemeMode) -> ChromeState<'a> {
            ChromeState {
                tabs,
                active: 1,
                dragging_tab: None,
                spinner_frame: 0,
                can_back: false,
                can_forward: false,
                address: "https://example.com/",
                edit: None,
                bookmarked: Some(false),
                loading: false,
                zoom: 1.0,
                zoom_text_only: false,
                progress: None,
                info: "",
                info_alert: false,
                error_count: 0,
                show_load_stats: false,
                adblock_enabled: true,
                adblock_paused: false,
                adblock_blocked: 0,
                is_web_page: true,
                menu_open: false,
                preview_close_duplicates: preview,
                update_available: false,
                site_popover_open: false,
                hover,
                pressed: None,
                theme: Theme::for_mode(mode),
                metrics: Metrics::for_density(Density::Normal),
                gpu_loading_overlay: false,
                vertical_tabs: false,
                vertical_tabs_mode: crate::settings::VerticalTabsMode::Expanded,
                sidebar_revealed: false,
                vertical_tab_scroll: 0.0,
            }
        }

        let unique_tabs = [
            TabView { title: "Pinned", pinned: true, loading: false, audible: false, muted: false, duplicate: DuplicateKind::None, favicon: None },
            TabView { title: "Example", pinned: false, loading: false, audible: false, muted: false, duplicate: DuplicateKind::None, favicon: None },
            TabView { title: "Example", pinned: false, loading: false, audible: false, muted: false, duplicate: DuplicateKind::None, favicon: None },
        ];
        let dup_tabs = [
            TabView { title: "Pinned", pinned: true, loading: false, audible: false, muted: false, duplicate: DuplicateKind::Kept { group: 1, copies: 3 }, favicon: None },
            TabView { title: "Example", pinned: false, loading: false, audible: false, muted: false, duplicate: DuplicateKind::Kept { group: 1, copies: 3 }, favicon: None },
            TabView { title: "Example", pinned: false, loading: false, audible: false, muted: false, duplicate: DuplicateKind::Closable { group: 1, copies: 3 }, favicon: None },
        ];

        // chrome_hash must invalidate when duplicate state or close-preview toggles.
        let s_unique = make_state(&unique_tabs, ChromeHover::None, false, ThemeMode::Dark);
        let s_dup = make_state(&dup_tabs, ChromeHover::None, false, ThemeMode::Dark);
        let s_preview = make_state(&dup_tabs, ChromeHover::None, true, ThemeMode::Dark);
        assert_ne!(chrome_hash(&s_unique, 1100, 1.0), chrome_hash(&s_dup, 1100, 1.0));
        assert_ne!(chrome_hash(&s_dup, 1100, 1.0), chrome_hash(&s_preview, 1100, 1.0));

        // Tooltips clearly report kept vs closable duplicate counts.
        assert_eq!(tooltip_for(ChromeHover::Tab(1), &s_unique).as_deref(), Some("Example"));
        let kept_tip = tooltip_for(ChromeHover::Tab(1), &s_dup).unwrap();
        assert!(kept_tip.contains("3 kopior") && kept_tip.contains("behålls"), "unexpected kept tooltip: {kept_tip}");
        let closable_tip = tooltip_for(ChromeHover::Tab(2), &s_dup).unwrap();
        assert!(closable_tip.contains("3 kopior") && closable_tip.contains("Stäng dubblettflikar"), "unexpected closable tooltip: {closable_tip}");

        // Rendering across all three themes paints distinct pixels for unique vs duplicate vs close-preview.
        let mut fonts = FontLibrary::new();
        for mode in [ThemeMode::Dark, ThemeMode::Light, ThemeMode::Slate] {
            let mut cache = ChromeCache::default();
            let mut geo = ChromeGeometry::default();
            let mut c_unique = Canvas::new(900, 80);
            let mut c_dup = Canvas::new(900, 80);
            let mut c_hover = Canvas::new(900, 80);
            let mut c_preview = Canvas::new(900, 80);

            paint_toolbar(&mut c_unique, &mut fonts, &mut cache, &make_state(&unique_tabs, ChromeHover::None, false, mode), 1.0, &mut geo);
            paint_toolbar(&mut c_dup, &mut fonts, &mut cache, &make_state(&dup_tabs, ChromeHover::None, false, mode), 1.0, &mut geo);
            paint_toolbar(&mut c_hover, &mut fonts, &mut cache, &make_state(&dup_tabs, ChromeHover::Tab(1), false, mode), 1.0, &mut geo);
            paint_toolbar(&mut c_preview, &mut fonts, &mut cache, &make_state(&dup_tabs, ChromeHover::None, true, mode), 1.0, &mut geo);

            assert_ne!(c_unique.pixels, c_dup.pixels, "duplicate indicator must visibly change tab strip in {mode:?}");
            assert_ne!(c_dup.pixels, c_hover.pixels, "hovering a duplicate tab must visually link sibling duplicates in {mode:?}");
            assert_ne!(c_dup.pixels, c_preview.pixels, "close-duplicate preview must visually highlight closable tabs in {mode:?}");

            // Verify exact semantic colors land inside the expected tab rects.
            let theme = Theme::for_mode(mode);
            let rect_has_color = |canvas: &Canvas, rect: Rect, col: Color| -> bool {
                let target = col & 0x00ff_ffff;
                let x0 = (rect.x.floor() as usize).min(canvas.width);
                let x1 = (rect.x + rect.w).ceil().min(canvas.width as f32) as usize;
                let y0 = (rect.y.floor() as usize).min(canvas.height);
                let y1 = (rect.y + rect.h).ceil().min(canvas.height as f32) as usize;
                for y in y0..y1 {
                    for x in x0..x1 {
                        if (canvas.pixels[y * canvas.width + x] & 0x00ff_ffff) == target {
                            return true;
                        }
                    }
                }
                false
            };
            let pinned_rect = geo.tabs[0].1;
            let kept_rect = geo.tabs[1].1;
            let closable_rect = geo.tabs[2].1;
            assert!(rect_has_color(&c_dup, pinned_rect, theme.warning), "pinned duplicate tab must show warning dot in {mode:?}");
            assert!(rect_has_color(&c_dup, closable_rect, theme.warning), "closable duplicate tab must show warning badge/bar in {mode:?}");
            assert!(rect_has_color(&c_preview, closable_rect, theme.danger), "close-preview must highlight closable tab in danger color in {mode:?}");
            assert!(!rect_has_color(&c_preview, pinned_rect, theme.danger), "close-preview must not highlight pinned tab in danger color in {mode:?}");
            assert!(!rect_has_color(&c_preview, kept_rect, theme.danger), "close-preview must not highlight active kept tab in danger color in {mode:?}");
        }
    }

    #[test]
    fn text_only_zoom_badge_has_distinct_hash_tooltip_width_and_pixels() {
        let tabs = [TabView { title: "Docs", pinned: false, loading: false, audible: false, muted: false, duplicate: crate::tab_duplicates::DuplicateKind::None, favicon: None }];
        let make = |text_only: bool| ChromeState {
            tabs: &tabs,
            active: 0,
            dragging_tab: None,
            spinner_frame: 0,
            can_back: false,
            can_forward: false,
            address: "https://example.com/",
            edit: None,
            bookmarked: Some(false),
            loading: false,
            zoom: 1.4,
            zoom_text_only: text_only,
            progress: None,
            info: "",
            info_alert: false,
            error_count: 0,
            show_load_stats: false,
            adblock_enabled: true,
            adblock_paused: false,
            adblock_blocked: 0,
            is_web_page: true,
            menu_open: false,
            preview_close_duplicates: false,
            update_available: false,
            site_popover_open: false,
            hover: ChromeHover::None,
            pressed: None,
            theme: Theme::for_mode(ThemeMode::Dark),
            metrics: Metrics::for_density(Density::Normal),
            gpu_loading_overlay: false,
            vertical_tabs: false,
            vertical_tabs_mode: crate::settings::VerticalTabsMode::Expanded,
            sidebar_revealed: false,
            vertical_tab_scroll: 0.0,
        };
        let s_full = make(false);
        let s_text = make(true);
        assert_ne!(chrome_hash(&s_full, 1000, 1.0), chrome_hash(&s_text, 1000, 1.0));
        assert_eq!(tooltip_for(ChromeHover::Zoom, &s_full).as_deref(), Some("Zoom 140 % — klicka för att återställa (Ctrl+0)"));
        assert_eq!(tooltip_for(ChromeHover::Zoom, &s_text).as_deref(), Some("Textzoom 140 % — klicka för att återställa (Ctrl+0)"));

        let mut fonts = FontLibrary::new();
        let mut cache = ChromeCache::default();
        let mut geo_full = ChromeGeometry::default();
        let mut geo_text = ChromeGeometry::default();
        let mut c_full = Canvas::new(900, 80);
        let mut c_text = Canvas::new(900, 80);
        paint_toolbar(&mut c_full, &mut fonts, &mut cache, &s_full, 1.0, &mut geo_full);
        paint_toolbar(&mut c_text, &mut fonts, &mut cache, &s_text, 1.0, &mut geo_text);
        let z_full = geo_full.zoom.expect("full zoom pill");
        let z_text = geo_text.zoom.expect("text zoom pill");
        assert!(z_text.w > z_full.w, "Aa 140 % text-zoom badge should be wider than 140 % ({} vs {})", z_text.w, z_full.w);
        assert_ne!(c_full.pixels, c_text.pixels, "text-only zoom pill must render distinctly");
    }

    #[test]
    fn vertical_tabs_expanded_collapsed_autohide_hit_test_scroll_and_hash() {
        use crate::settings::VerticalTabsMode;
        use crate::tab_duplicates::DuplicateKind;

        let tabs = [
            TabView { title: "Pinned", pinned: true, loading: false, audible: false, muted: false, duplicate: DuplicateKind::Kept { group: 1, copies: 2 }, favicon: None },
            TabView { title: "The Dam Browser", pinned: false, loading: false, audible: true, muted: false, duplicate: DuplicateKind::None, favicon: None },
            TabView { title: "Duplicate Tab", pinned: false, loading: false, audible: false, muted: false, duplicate: DuplicateKind::Closable { group: 1, copies: 2 }, favicon: None },
            TabView { title: "Docs & Specs", pinned: false, loading: true, audible: false, muted: false, duplicate: DuplicateKind::None, favicon: None },
        ];
        let mut metrics = Metrics::for_density(Density::Normal);
        metrics.tab_height = 0.0;
        metrics.total_height = metrics.bar_height;

        let make = |mode: VerticalTabsMode, revealed: bool, scroll: f32, preview: bool, theme_mode: ThemeMode| ChromeState {
            tabs: &tabs,
            active: 1,
            dragging_tab: None,
            spinner_frame: 2,
            can_back: true,
            can_forward: false,
            address: "https://example.com/",
            edit: None,
            bookmarked: Some(true),
            loading: false,
            zoom: 1.0,
            zoom_text_only: false,
            progress: None,
            info: "",
            info_alert: false,
            error_count: 0,
            show_load_stats: false,
            adblock_enabled: true,
            adblock_paused: false,
            adblock_blocked: 0,
            is_web_page: true,
            menu_open: false,
            preview_close_duplicates: preview,
            update_available: false,
            site_popover_open: false,
            hover: ChromeHover::None,
            pressed: None,
            theme: Theme::for_mode(theme_mode),
            metrics,
            gpu_loading_overlay: false,
            vertical_tabs: true,
            vertical_tabs_mode: mode,
            sidebar_revealed: revealed,
            vertical_tab_scroll: scroll,
        };

        let center = |r: Rect| (r.x + r.w * 0.5, r.y + r.h * 0.5);
        let mut fonts = FontLibrary::new();

        // 1. Expanded docked sidebar: toolbar has sidebar toggle (no top tab strip),
        // sidebar renders header controls, pinned tab, regular tabs, audio/close, and `+ Ny flik`.
        let s_exp = make(VerticalTabsMode::Expanded, true, 0.0, false, ThemeMode::Dark);
        let mut c_exp = Canvas::new(1100, 600);
        let mut cache = ChromeCache::default();
        let mut geo = ChromeGeometry::default();
        paint_toolbar(&mut c_exp, &mut fonts, &mut cache, &s_exp, 1.0, &mut geo);
        assert_eq!(geo.toolbar_bottom, metrics.bar_height, "vertical tabs omits top tab strip");
        let sb_toggle = geo.sidebar_toggle.expect("toolbar sidebar toggle");
        assert_eq!(geo.hit(center(sb_toggle).0, center(sb_toggle).1), ChromeHover::SidebarToggle);
        paint_vertical_tabs_at(&mut c_exp, &mut fonts, &mut cache, &s_exp, 1.0, metrics.bar_height, metrics.bar_height, 600.0 - metrics.bar_height, 1100.0, &mut geo);
        let sb_rect = geo.sidebar_rect.expect("expanded sidebar rect");
        assert_eq!(sb_rect.w, metrics.sidebar_expanded_w);
        assert!(!geo.sidebar_floating);
        assert_eq!(geo.tabs.len(), 4);
        let col_btn = geo.sidebar_collapse.expect("collapse button");
        let ah_btn = geo.sidebar_autohide.expect("autohide button");
        assert_eq!(geo.hit(center(col_btn).0, center(col_btn).1), ChromeHover::SidebarCollapse);
        assert_eq!(geo.hit(center(ah_btn).0, center(ah_btn).1), ChromeHover::SidebarAutoHide);
        assert_eq!(geo.hit(center(geo.tabs[0].1).0, center(geo.tabs[0].1).1), ChromeHover::Tab(0));
        assert_eq!(geo.hit(center(geo.tabs[1].1).0, center(geo.tabs[1].1).1), ChromeHover::Tab(1));
        let active_close = geo.tabs[1].2.expect("active vertical tab has close button");
        assert_eq!(geo.hit(center(active_close).0, center(active_close).1), ChromeHover::TabClose(1));
        assert_eq!(geo.hit(center(geo.tab_audio[0].1).0, center(geo.tab_audio[0].1).1), ChromeHover::TabAudio(1));
        assert_eq!(geo.hit(center(geo.new_tab).0, center(geo.new_tab).1), ChromeHover::NewTab);

        // 2. Collapsed icon rail: narrow width, expand button, icons + new tab hit-test cleanly.
        let s_col = make(VerticalTabsMode::Collapsed, true, 0.0, false, ThemeMode::Light);
        let mut c_col = Canvas::new(1100, 600);
        let mut geo_col = ChromeGeometry::default();
        paint_toolbar(&mut c_col, &mut fonts, &mut cache, &s_col, 1.0, &mut geo_col);
        paint_vertical_tabs_at(&mut c_col, &mut fonts, &mut cache, &s_col, 1.0, metrics.bar_height, metrics.bar_height, 600.0 - metrics.bar_height, 1100.0, &mut geo_col);
        let col_rect = geo_col.sidebar_rect.expect("collapsed sidebar rect");
        assert_eq!(col_rect.w, metrics.sidebar_collapsed_w);
        assert!(geo_col.sidebar_autohide.is_none());
        let exp_btn = geo_col.sidebar_collapse.expect("expand button in collapsed rail");
        assert_eq!(geo_col.hit(center(exp_btn).0, center(exp_btn).1), ChromeHover::SidebarCollapse);
        assert_eq!(geo_col.hit(center(geo_col.new_tab).0, center(geo_col.new_tab).1), ChromeHover::NewTab);

        // 3. AutoHide hidden vs revealed (floating overlay): hidden leaves sidebar_rect=None so page clicks pass through;
        // revealed sets sidebar_floating=true and shifts geo_y_offset correctly for GPU surface upload.
        let s_ah_hidden = make(VerticalTabsMode::AutoHide, false, 0.0, false, ThemeMode::Slate);
        let mut c_ah_h = Canvas::new(16, 556);
        let mut geo_ah_h = ChromeGeometry::default();
        paint_vertical_tabs_at(&mut c_ah_h, &mut fonts, &mut cache, &s_ah_hidden, 1.0, 0.0, metrics.bar_height, 556.0, 1100.0, &mut geo_ah_h);
        assert!(geo_ah_h.sidebar_rect.is_none(), "hidden autohide must not block page clicks");
        assert!(geo_ah_h.tabs.is_empty());

        let s_ah_open = make(VerticalTabsMode::AutoHide, true, 0.0, true, ThemeMode::Slate);
        let surf_w = vertical_sidebar_surface_width_px(true, VerticalTabsMode::AutoHide, true, metrics, 1100, 1.0);
        assert!(surf_w > metrics.sidebar_expanded_w as u32, "floating autohide texture reserves drop-shadow gutter");
        let mut c_ah_o = Canvas::new(surf_w as usize, 556);
        let mut geo_ah_o = ChromeGeometry::default();
        paint_vertical_tabs_at(&mut c_ah_o, &mut fonts, &mut cache, &s_ah_open, 1.0, 0.0, metrics.bar_height, 556.0, 1100.0, &mut geo_ah_o);
        let float_rect = geo_ah_o.sidebar_rect.expect("revealed autohide rect");
        assert!(geo_ah_o.sidebar_floating);
        assert_eq!(float_rect.y, metrics.bar_height, "GPU-style y=0 paint must map geo to window y=toolbar_bottom");
        assert_eq!(geo_ah_o.tabs.len(), 4);

        // 4. Vertical scrolling with many tabs computes non-zero max_scroll and responds to scroll offset.
        let many_titles: Vec<String> = (0..25).map(|i| format!("Tab number {i}")).collect();
        let many_tabs: Vec<TabView> = many_titles
            .iter()
            .map(|t| TabView { title: t, pinned: false, loading: false, audible: false, muted: false, duplicate: DuplicateKind::None, favicon: None })
            .collect();
        let mut s_many = s_exp;
        s_many.tabs = &many_tabs;
        let mut c_many = Canvas::new(260, 300);
        let mut geo_many = ChromeGeometry::default();
        paint_vertical_tabs_at(&mut c_many, &mut fonts, &mut cache, &s_many, 1.0, 0.0, 44.0, 300.0, 1100.0, &mut geo_many);
        assert!(geo_many.sidebar_max_scroll > 200.0, "25 tabs in 300px height must overflow vertically: {}", geo_many.sidebar_max_scroll);
        let first_top_y = geo_many.tabs[0].1.y;
        s_many.vertical_tab_scroll = 100.0;
        let mut geo_scrolled = ChromeGeometry::default();
        paint_vertical_tabs_at(&mut c_many, &mut fonts, &mut cache, &s_many, 1.0, 0.0, 44.0, 300.0, 1100.0, &mut geo_scrolled);
        assert!(geo_scrolled.tabs[0].0 > 0 || geo_scrolled.tabs[0].1.y < first_top_y, "scrolling must shift visible vertical tabs");

        // 5. sidebar_hash invalidates on mode, reveal, scroll, and close-preview changes; tooltips exist.
        let h_exp = sidebar_hash(&make(VerticalTabsMode::Expanded, true, 0.0, false, ThemeMode::Dark), 228, 556, 1.0);
        let h_col = sidebar_hash(&make(VerticalTabsMode::Collapsed, true, 0.0, false, ThemeMode::Dark), 50, 556, 1.0);
        let h_scr = sidebar_hash(&make(VerticalTabsMode::Expanded, true, 40.0, false, ThemeMode::Dark), 228, 556, 1.0);
        let h_prv = sidebar_hash(&make(VerticalTabsMode::Expanded, true, 0.0, true, ThemeMode::Dark), 228, 556, 1.0);
        assert_ne!(h_exp, h_col);
        assert_ne!(h_exp, h_scr);
        assert_ne!(h_exp, h_prv);
        assert!(tooltip_for(ChromeHover::SidebarToggle, &s_col).unwrap().contains("Fäll ut"));
        assert!(tooltip_for(ChromeHover::SidebarCollapse, &s_col).unwrap().contains("Fäll ut"));
        assert!(tooltip_for(ChromeHover::SidebarAutoHide, &s_ah_open).unwrap().contains("Fäst"));
    }
}
