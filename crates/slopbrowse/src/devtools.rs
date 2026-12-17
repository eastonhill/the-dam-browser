//! Docked Chrome-style Developer Tools panel for SlopBrowse (`F12` / `Ctrl+Shift+I` / Inspect).
//!
//! Six tabs:
//! - **Elements**: collapsible DOM tree, element picker with Chrome-style box-model overlay,
//!   inline style live editor, computed CSS list, and visual box-model diagram (`$0` binding).
//! - **Console**: level filter pills (All/Errors/Warnings/Info), search, formatted multi-level
//!   output, and JS REPL with history.
//! - **Network**: live request table with status badges, type filters, waterfall bars,
//!   and Headers / Response preview detail pane.
//! - **Sources**: script list, line-numbered source viewer with clickable breakpoint gutter,
//!   Resume / Step Over / Step Into / Step Out controls, Call Stack, and Scope/Locals inspector.
//! - **Application**: Cookies, `localStorage`, and `sessionStorage` inspector with refresh & clear.
//! - **Performance**: load-timing waterfall, live Browser/Renderer memory breakdown, and JS profiler.

use crate::bugreport::NetEntry;
use crate::chrome::{ChromeCache, Rect};
use crate::devtools_inspect::{
    BreakpointEntry, DomTreeRow, HitResult, LayoutOverlay, NodeDetail, NodeKind, PausedSnapshot, ScriptSnapshot,
};
use crate::devtools_net::{self, EditResendDraft, MockDraft, ThrottleProfile};
use crate::theme::Theme;
use crate::view::{self, TimingRow};
use slop_gfx::{Canvas, Color, FontLibrary, rgb};
use std::collections::HashSet;
use std::time::Instant;
use winit::event::KeyEvent;
use winit::keyboard::{Key, NamedKey};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevToolsTab {
    Elements,
    Console,
    Network,
    Sources,
    Application,
    Performance,
}

impl DevToolsTab {
    pub const ALL: [DevToolsTab; 6] = [
        DevToolsTab::Elements,
        DevToolsTab::Console,
        DevToolsTab::Network,
        DevToolsTab::Sources,
        DevToolsTab::Application,
        DevToolsTab::Performance,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DevToolsTab::Elements => "Elements",
            DevToolsTab::Console => "Console",
            DevToolsTab::Network => "Network",
            DevToolsTab::Sources => "Sources",
            DevToolsTab::Application => "Application",
            DevToolsTab::Performance => "Performance",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockSide {
    Bottom,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleFilter {
    All,
    Errors,
    Warnings,
    Info,
}

impl ConsoleFilter {
    pub const ALL: [ConsoleFilter; 4] = [
        ConsoleFilter::All,
        ConsoleFilter::Errors,
        ConsoleFilter::Warnings,
        ConsoleFilter::Info,
    ];
    pub fn label(self) -> &'static str {
        match self {
            ConsoleFilter::All => "All",
            ConsoleFilter::Errors => "Errors",
            ConsoleFilter::Warnings => "Warnings",
            ConsoleFilter::Info => "Info",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetFilter {
    All,
    Doc,
    Fetch,
    Js,
    Css,
    Img,
}

impl NetFilter {
    pub const ALL: [NetFilter; 6] = [
        NetFilter::All,
        NetFilter::Doc,
        NetFilter::Fetch,
        NetFilter::Js,
        NetFilter::Css,
        NetFilter::Img,
    ];
    pub fn label(self) -> &'static str {
        match self {
            NetFilter::All => "All",
            NetFilter::Doc => "Doc",
            NetFilter::Fetch => "Fetch/XHR",
            NetFilter::Js => "JS",
            NetFilter::Css => "CSS",
            NetFilter::Img => "Img",
        }
    }
    pub fn matches(self, e: &NetEntry) -> bool {
        match self {
            NetFilter::All => true,
            NetFilter::Doc => e.destination.eq_ignore_ascii_case("document") || e.content_type.contains("html"),
            NetFilter::Fetch => {
                e.destination.eq_ignore_ascii_case("fetch")
                    || e.content_type.contains("json")
                    || e.content_type.contains("xml")
            }
            NetFilter::Js => e.destination.eq_ignore_ascii_case("script") || e.content_type.contains("javascript"),
            NetFilter::Css => e.destination.eq_ignore_ascii_case("style") || e.content_type.contains("css"),
            NetFilter::Img => e.destination.eq_ignore_ascii_case("image") || e.content_type.starts_with("image/"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StyleSubTab {
    Styles,
    Computed,
    LayoutA11y,
    Changes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevicePreset {
    Iphone,
    Pixel,
    Ipad,
    Desktop,
}

impl DevicePreset {
    pub const ALL: [DevicePreset; 4] = [
        DevicePreset::Iphone,
        DevicePreset::Pixel,
        DevicePreset::Ipad,
        DevicePreset::Desktop,
    ];
    pub fn label(self) -> &'static str {
        match self {
            DevicePreset::Iphone => "iPhone",
            DevicePreset::Pixel => "Pixel",
            DevicePreset::Ipad => "iPad",
            DevicePreset::Desktop => "Desktop",
        }
    }
    pub fn size_css(self, rotated: bool) -> (f32, f32) {
        let (w, h) = match self {
            DevicePreset::Iphone => (390.0, 844.0),
            DevicePreset::Pixel => (412.0, 915.0),
            DevicePreset::Ipad => (768.0, 1024.0),
            DevicePreset::Desktop => (1280.0, 800.0),
        };
        if rotated { (h, w) } else { (w, h) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetDetailTab {
    Headers,
    Preview,
    Response,
    EditResend,
    Mock,
}

/// Cached decoded & scaled raster preview for the currently selected Network entry.
pub struct NetImagePreview {
    key: (String, usize),
    pub natural_w: u32,
    pub natural_h: u32,
    pub frames: usize,
    pub format: &'static str,
    image: std::sync::Arc<slop_image::Image>,
    scaled_key: (u32, u32),
    scaled_rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetSortCol {
    Status,
    Method,
    Name,
    Type,
    Size,
    Time,
}

impl NetSortCol {
    /// Default direction on first click (`true` = ascending, `false` = descending).
    fn default_asc(self) -> bool {
        !matches!(self, NetSortCol::Size | NetSortCol::Time)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppStorageTab {
    Cookies,
    LocalStorage,
    SessionStorage,
}

impl AppStorageTab {
    pub const ALL: [AppStorageTab; 3] = [
        AppStorageTab::Cookies,
        AppStorageTab::LocalStorage,
        AppStorageTab::SessionStorage,
    ];
    pub fn label(self) -> &'static str {
        match self {
            AppStorageTab::Cookies => "Cookies",
            AppStorageTab::LocalStorage => "Local Storage",
            AppStorageTab::SessionStorage => "Session Storage",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveInput {
    Console,
    DomFilter,
    StyleEdit,
    NetSearch,
    EvalFrame,
    ResendUrl,
    ResendHeaders,
    ResendBody,
    MockPattern,
    MockStatus,
    MockDelay,
    MockContentType,
    MockBody,
    None,
}

/// Action returned by DevTools interaction handlers to be dispatched by `App`.
#[derive(Clone, Debug)]
pub enum DevToolsAction {
    None,
    Redraw,
    Close,
    DockChanged,
    DeviceModeChanged,
    ToggleEmulateDark,
    ToggleEmulateReducedMotion,
    TogglePicker,
    RefreshAll,
    SelectNode(usize),
    SetNodeStyle { node: usize, css: String },
    ApplySuggestedColor { node: usize, hex: String },
    ScreenshotElement,
    ClearStyleChanges,
    CopyStyleChanges,
    RemoveNode(usize),
    EvalConsole(String),
    ClearConsole,
    RefreshNetwork,
    ClearNetwork,
    DownloadNetEntry(usize),
    BulkDownloadFiltered,
    ExportSanitizedHar,
    CycleThrottle,
    AddBlockRule(String),
    SaveMockRule(MockDraft),
    ClearNetRules,
    SendEditResend(EditResendDraft),
    OpenUrlInNewTab(String),
    CopyText { label: &'static str, text: String },
    RefreshScripts,
    ToggleBreakpoint { url: String, line: u32 },
    TogglePauseOnExceptions,
    DebugPause,
    DebugResume,
    DebugStepOver,
    DebugStepInto,
    DebugStepOut,
    EvalInFrame { frame: usize, expr: String },
    RefreshStorage,
    ClearStorage(AppStorageTab),
    DeleteStorageKey { tab: AppStorageTab, key: String },
    RefreshMemory,
    ToggleProfiler(bool),
}

/// Interactive hit-test regions recorded during `paint`.
#[derive(Clone, Debug, Default)]
pub struct DevToolsGeometry {
    pub panel: Rect,
    pub resize: Rect,
    pub picker_btn: Rect,
    pub device_btn: Rect,
    pub layout_overlay_btn: Rect,
    pub device_bar: Rect,
    pub device_preset_btns: Vec<(DevicePreset, Rect)>,
    pub device_rotate_btn: Rect,
    pub device_dark_btn: Rect,
    pub device_motion_btn: Rect,
    pub device_close_btn: Rect,
    pub tabs: Vec<(DevToolsTab, Rect)>,
    pub refresh_btn: Rect,
    pub dock_btn: Rect,
    pub close_btn: Rect,
    // Elements tab
    pub dom_pane: Rect,
    pub style_pane: Rect,
    pub dom_filter_box: Rect,
    pub style_edit_box: Rect,
    pub style_mode_styles_btn: Rect,
    pub style_mode_computed_btn: Rect,
    pub style_mode_layout_btn: Rect,
    pub style_mode_changes_btn: Rect,
    pub delete_node_btn: Rect,
    pub screenshot_node_btn: Rect,
    pub contrast_fix_btn: Rect,
    pub layout_overlay_toggle_btn: Rect,
    pub changes_copy_btn: Rect,
    pub changes_clear_btn: Rect,
    pub dom_rows: Vec<(usize, Rect, Option<Rect>)>, // (node_id, row_rect, twisty_rect)
    // Console tab
    pub console_body: Rect,
    pub console_input_box: Rect,
    pub console_clear_btn: Rect,
    pub console_filters: Vec<(ConsoleFilter, Rect)>,
    // Network tab
    pub net_list_pane: Rect,
    pub net_detail_pane: Rect,
    pub net_search_box: Rect,
    pub net_clear_btn: Rect,
    pub net_filters: Vec<(NetFilter, Rect)>,
    pub net_first_party_btn: Rect,
    pub net_throttle_btn: Rect,
    pub net_bulk_dl_btn: Rect,
    pub net_har_btn: Rect,
    pub net_rules_btn: Rect,
    pub net_col_headers: Vec<(NetSortCol, Rect)>,
    pub net_rows: Vec<(usize, Rect)>,
    pub net_detail_headers_btn: Rect,
    pub net_detail_preview_btn: Rect,
    pub net_detail_response_btn: Rect,
    pub net_detail_edit_btn: Rect,
    pub net_detail_mock_btn: Rect,
    pub net_detail_close_btn: Rect,
    pub net_detail_download_btn: Rect,
    pub net_detail_open_btn: Rect,
    pub net_detail_copy_url_btn: Rect,
    pub net_detail_curl_btn: Rect,
    pub net_detail_fetch_btn: Rect,
    pub net_detail_block_btn: Rect,
    pub net_detail_copy_body_btn: Rect,
    // Edit & Resend form
    pub resend_method_btn: Rect,
    pub resend_url_box: Rect,
    pub resend_headers_box: Rect,
    pub resend_body_box: Rect,
    pub resend_send_btn: Rect,
    // Mock form
    pub mock_pattern_box: Rect,
    pub mock_status_box: Rect,
    pub mock_delay_box: Rect,
    pub mock_ct_box: Rect,
    pub mock_body_box: Rect,
    pub mock_save_btn: Rect,
    pub mock_clear_btn: Rect,
    pub net_json_toggles: Vec<(String, Rect)>,
    // Sources tab
    pub src_list_pane: Rect,
    pub src_code_pane: Rect,
    pub src_side_pane: Rect,
    pub src_script_rows: Vec<(usize, Rect)>,
    pub src_gutter_lines: Vec<(u32, Rect)>,
    pub dbg_resume_btn: Rect,
    pub dbg_step_over_btn: Rect,
    pub dbg_step_into_btn: Rect,
    pub dbg_step_out_btn: Rect,
    pub dbg_pause_exc_btn: Rect,
    pub dbg_frame_rows: Vec<(usize, Rect)>,
    pub dbg_eval_box: Rect,
    // Application tab
    pub app_sidebar_btns: Vec<(AppStorageTab, Rect)>,
    pub app_clear_btn: Rect,
    pub app_body: Rect,
    pub app_rows: Vec<(usize, Rect)>,
    pub app_detail_pane: Rect,
    pub app_detail_close_btn: Rect,
    pub app_detail_copy_val_btn: Rect,
    pub app_detail_copy_key_btn: Rect,
    pub app_detail_delete_btn: Rect,
    pub app_detail_expand_btn: Rect,
    pub app_json_toggles: Vec<(String, Rect)>,
    // Performance tab
    pub perf_body: Rect,
    pub perf_profiler_btn: Rect,
}

pub struct DevToolsState {
    pub open: bool,
    pub tab: DevToolsTab,
    pub dock: DockSide,
    pub bottom_height: f32,
    pub right_width: f32,
    pub resizing: bool,
    pub picker_active: bool,
    pub picker_hit: Option<HitResult>,
    pub show_layout_overlay: bool,
    pub device_mode: bool,
    pub device_preset: DevicePreset,
    pub device_rotated: bool,
    pub emulate_dark: Option<bool>,
    pub emulate_reduced_motion: bool,
    pub page_url: String,
    pub active_input: ActiveInput,

    // Elements
    pub dom_rows: Vec<DomTreeRow>,
    pub collapsed: HashSet<usize>,
    pub selected_node: Option<usize>,
    pub selected_detail: Option<NodeDetail>,
    pub dom_scroll: usize,
    pub style_scroll: usize,
    pub dom_filter: String,
    pub style_edit_buf: String,
    pub style_subtab: StyleSubTab,
    pub style_changes: Vec<(String, String, String)>,

    // Console
    pub console_filter: ConsoleFilter,
    pub console_scroll: usize,
    pub console_input: String,
    pub console_history: Vec<String>,
    pub console_recall: usize,

    // Network
    pub net_entries: Vec<NetEntry>,
    pub net_filter: NetFilter,
    pub net_first_party_only: bool,
    pub net_search: String,
    pub net_sort: Option<(NetSortCol, bool)>,
    pub net_scroll: usize,
    pub net_selected: Option<usize>,
    pub net_detail_tab: NetDetailTab,
    pub net_detail_scroll: usize,
    pub net_cleared_at: Option<Instant>,
    pub net_preview_cache: Option<NetImagePreview>,
    pub resend_draft: Option<EditResendDraft>,
    pub mock_draft: Option<MockDraft>,
    pub net_json_collapsed: HashSet<String>,

    // Sources / Debugger
    pub scripts: Vec<ScriptSnapshot>,
    pub selected_script: Option<usize>,
    pub source_scroll: usize,
    pub breakpoints: Vec<BreakpointEntry>,
    pub pause_on_exceptions: bool,
    pub paused: Option<PausedSnapshot>,
    pub selected_frame: usize,
    pub eval_frame_buf: String,
    pub eval_frame_out: String,

    // Application / Storage
    pub storage_tab: AppStorageTab,
    pub cookies: Vec<(String, String)>,
    pub local_storage: Vec<(String, String)>,
    pub session_storage: Vec<(String, String)>,
    pub storage_scroll: usize,
    pub storage_selected: Option<usize>,
    pub storage_detail_scroll: usize,
    pub storage_json_collapsed: HashSet<String>,

    // Performance / Memory
    pub memory_lines: Vec<(String, String)>,
    pub profiler_active: bool,
    pub profiler_report: String,
    pub perf_scroll: usize,

    pub last_refresh: Instant,
    pub geo: DevToolsGeometry,
}

impl Default for DevToolsState {
    fn default() -> Self {
        Self {
            open: false,
            tab: DevToolsTab::Elements,
            dock: DockSide::Bottom,
            bottom_height: 310.0,
            right_width: 480.0,
            resizing: false,
            picker_active: false,
            picker_hit: None,
            show_layout_overlay: true,
            device_mode: false,
            device_preset: DevicePreset::Iphone,
            device_rotated: false,
            emulate_dark: None,
            emulate_reduced_motion: false,
            page_url: String::new(),
            active_input: ActiveInput::None,
            dom_rows: Vec::new(),
            collapsed: HashSet::new(),
            selected_node: None,
            selected_detail: None,
            dom_scroll: 0,
            style_scroll: 0,
            dom_filter: String::new(),
            style_edit_buf: String::new(),
            style_subtab: StyleSubTab::Styles,
            style_changes: Vec::new(),
            console_filter: ConsoleFilter::All,
            console_scroll: 0,
            console_input: String::new(),
            console_history: Vec::new(),
            console_recall: 0,
            net_entries: Vec::new(),
            net_filter: NetFilter::All,
            net_first_party_only: false,
            net_search: String::new(),
            net_sort: None,
            net_scroll: 0,
            net_selected: None,
            net_detail_tab: NetDetailTab::Headers,
            net_detail_scroll: 0,
            net_cleared_at: None,
            net_preview_cache: None,
            resend_draft: None,
            mock_draft: None,
            net_json_collapsed: HashSet::new(),
            scripts: Vec::new(),
            selected_script: None,
            source_scroll: 0,
            breakpoints: Vec::new(),
            pause_on_exceptions: false,
            paused: None,
            selected_frame: 0,
            eval_frame_buf: String::new(),
            eval_frame_out: String::new(),
            storage_tab: AppStorageTab::Cookies,
            cookies: Vec::new(),
            local_storage: Vec::new(),
            session_storage: Vec::new(),
            storage_scroll: 0,
            storage_selected: None,
            storage_detail_scroll: 0,
            storage_json_collapsed: HashSet::new(),
            memory_lines: Vec::new(),
            profiler_active: false,
            profiler_report: String::new(),
            perf_scroll: 0,
            last_refresh: Instant::now(),
            geo: DevToolsGeometry::default(),
        }
    }
}

impl DevToolsState {
    pub fn open_tab(&mut self, tab: DevToolsTab) {
        self.open = true;
        self.tab = tab;
        if tab == DevToolsTab::Console {
            self.active_input = ActiveInput::Console;
        }
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        if !self.open {
            self.picker_active = false;
            self.picker_hit = None;
            self.resizing = false;
            self.active_input = ActiveInput::None;
        } else if self.tab == DevToolsTab::Console {
            self.active_input = ActiveInput::Console;
        }
    }

    pub fn on_navigation(&mut self) {
        self.dom_rows.clear();
        self.collapsed.clear();
        self.selected_node = None;
        self.selected_detail = None;
        self.dom_scroll = 0;
        self.style_scroll = 0;
        self.picker_hit = None;
        self.net_entries.clear();
        self.net_selected = None;
        self.net_scroll = 0;
        self.net_cleared_at = None;
        self.net_preview_cache = None;
        self.resend_draft = None;
        self.mock_draft = None;
        self.net_json_collapsed.clear();
        self.scripts.clear();
        self.selected_script = None;
        self.source_scroll = 0;
        self.paused = None;
        self.cookies.clear();
        self.local_storage.clear();
        self.session_storage.clear();
        self.storage_selected = None;
        self.storage_detail_scroll = 0;
        self.storage_json_collapsed.clear();
    }

    pub fn set_dom_rows(&mut self, rows: Vec<DomTreeRow>) {
        // On first load for a page, collapse <head>, <script>, <style>, <svg> for readability.
        if self.dom_rows.is_empty() && self.collapsed.is_empty() {
            for r in &rows {
                if matches!(r.tag.as_str(), "head" | "script" | "style" | "svg") && r.child_count > 0 {
                    self.collapsed.insert(r.node_id);
                }
            }
        }
        self.dom_rows = rows;
        if self.selected_node.is_none() {
            if let Some(body) = self.dom_rows.iter().find(|r| r.tag == "body") {
                self.selected_node = Some(body.node_id);
            } else if let Some(first) = self.dom_rows.first() {
                self.selected_node = Some(first.node_id);
            }
        }
    }

    pub fn set_node_detail(&mut self, detail: Option<NodeDetail>) {
        if let Some(d) = &detail {
            if self.active_input != ActiveInput::StyleEdit {
                self.style_edit_buf = d.inline_style.clone();
            }
        }
        self.selected_detail = detail;
    }

    pub fn expand_ancestors(&mut self, node_id: usize) {
        let mut cur = Some(node_id);
        let mut guard = 0;
        while let Some(id) = cur {
            guard += 1;
            if guard > 128 {
                break;
            }
            self.collapsed.remove(&id);
            cur = self.dom_rows.iter().find(|r| r.node_id == id).and_then(|r| r.parent_id);
        }
    }

    pub fn visible_dom_rows(&self) -> Vec<&DomTreeRow> {
        let filter = self.dom_filter.trim().to_ascii_lowercase();
        if !filter.is_empty() {
            return self
                .dom_rows
                .iter()
                .filter(|r| {
                    r.tag.to_ascii_lowercase().contains(&filter)
                        || r.text.to_ascii_lowercase().contains(&filter)
                        || r.attrs
                            .iter()
                            .any(|(k, v)| k.to_ascii_lowercase().contains(&filter) || v.to_ascii_lowercase().contains(&filter))
                })
                .collect();
        }
        let mut out = Vec::with_capacity(self.dom_rows.len());
        let mut skip_above_depth: Option<u16> = None;
        for r in &self.dom_rows {
            if let Some(d) = skip_above_depth {
                if r.depth > d {
                    continue;
                }
                skip_above_depth = None;
            }
            out.push(r);
            if r.child_count > 0 && self.collapsed.contains(&r.node_id) {
                skip_above_depth = Some(r.depth);
            }
        }
        out
    }

    pub fn toggle_net_sort(&mut self, col: NetSortCol) {
        self.net_sort = match self.net_sort {
            Some((c, asc)) if c == col && asc == col.default_asc() => Some((col, !asc)),
            Some((c, _)) if c == col => None,
            _ => Some((col, col.default_asc())),
        };
    }

    /// Device pixels reserved by the docked DevTools panel (and Responsive Device Mode):
    /// `(right_inset_px, bottom_inset_px)`.
    pub fn viewport_insets_px(&self, win_w: f32, win_h: f32, top_css: f32, scale: f32) -> (f32, f32) {
        if !self.open {
            return (0.0, 0.0);
        }
        let (mut r, mut b) = match self.dock {
            DockSide::Bottom => {
                let max_h = (win_h - top_css * scale - 60.0 * scale).max(120.0 * scale);
                let h = (self.bottom_height * scale).clamp(140.0 * scale, max_h);
                (0.0, h)
            }
            DockSide::Right => {
                let max_w = (win_w - 220.0 * scale).max(260.0 * scale);
                let w = (self.right_width * scale).clamp(280.0 * scale, max_w);
                (w, 0.0)
            }
        };
        if self.device_mode {
            let (dw_css, dh_css) = self.device_preset.size_css(self.device_rotated);
            let avail_w = (win_w - r).max(120.0 * scale);
            let avail_h = (win_h - top_css * scale - b).max(120.0 * scale);
            let target_w = (dw_css * scale).min(avail_w).max(200.0 * scale).min(avail_w);
            let target_h = (dh_css * scale).min(avail_h).max(200.0 * scale).min(avail_h);
            r += (avail_w - target_w).max(0.0);
            b += (avail_h - target_h).max(0.0);
        }
        (r, b)
    }

    pub fn record_style_change(&mut self, selector: &str, old_style: &str, new_style: &str) {
        if old_style.trim() == new_style.trim() {
            return;
        }
        if let Some(existing) = self.style_changes.iter_mut().find(|(s, _, _)| s == selector) {
            existing.2 = new_style.to_string();
        } else {
            self.style_changes.push((selector.to_string(), old_style.to_string(), new_style.to_string()));
        }
    }

    pub fn format_style_changes_css(&self) -> String {
        let mut out = String::new();
        for (sel, _old, new) in &self.style_changes {
            out.push_str(sel);
            out.push_str(" {\n");
            for (k, v) in crate::devtools_inspect::parse_inline_decls(new) {
                out.push_str(&format!("  {k}: {v};\n"));
            }
            out.push_str("}\n\n");
        }
        out
    }

    /// Returns the filtered (and sorted) indices of `net_entries` matching active Network filters.
    pub fn filtered_net_indices(&self) -> Vec<usize> {
        let search = self.net_search.trim().to_ascii_lowercase();
        let page_url = (!self.page_url.is_empty()).then_some(self.page_url.as_str());
        let mut rows: Vec<(usize, &NetEntry)> = self
            .net_entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                self.net_filter.matches(e)
                    && (!self.net_first_party_only || devtools_net::is_first_party(&e.url, page_url))
                    && (search.is_empty()
                        || e.url.to_ascii_lowercase().contains(&search)
                        || e.method.to_ascii_lowercase().contains(&search))
            })
            .collect();
        sort_net_entries(&mut rows, self.net_sort);
        rows.into_iter().map(|(i, _)| i).collect()
    }

    pub fn panel_contains(&self, x: f32, y: f32) -> bool {
        self.open && self.geo.panel.contains(x, y)
    }

    pub fn on_resize_drag(&mut self, cursor: (f32, f32), canvas_w: f32, canvas_h: f32, top_css: f32, scale: f32) -> bool {
        if !self.resizing {
            return false;
        }
        match self.dock {
            DockSide::Bottom => {
                let max_h = (canvas_h / scale - top_css - 80.0).max(120.0);
                self.bottom_height = ((canvas_h - cursor.1) / scale).clamp(140.0, max_h);
            }
            DockSide::Right => {
                let max_w = (canvas_w / scale - 240.0).max(260.0);
                self.right_width = ((canvas_w - cursor.0) / scale).clamp(280.0, max_w);
            }
        }
        true
    }

    pub fn on_scroll(&mut self, x: f32, y: f32, up: f32) -> bool {
        if !self.panel_contains(x, y) {
            return false;
        }
        let step = (up.abs().ceil() as usize).max(1) * 3;
        let down = up < 0.0;
        match self.tab {
            DevToolsTab::Elements => {
                if self.geo.style_pane.contains(x, y) {
                    if down {
                        self.style_scroll = self.style_scroll.saturating_add(step);
                    } else {
                        self.style_scroll = self.style_scroll.saturating_sub(step);
                    }
                } else if down {
                    self.dom_scroll = self.dom_scroll.saturating_add(step);
                } else {
                    self.dom_scroll = self.dom_scroll.saturating_sub(step);
                }
            }
            DevToolsTab::Console => {
                if !down {
                    self.console_scroll = self.console_scroll.saturating_add(step);
                } else {
                    self.console_scroll = self.console_scroll.saturating_sub(step);
                }
            }
            DevToolsTab::Network => {
                if self.geo.net_detail_pane.contains(x, y) {
                    if down {
                        self.net_detail_scroll = self.net_detail_scroll.saturating_add(step);
                    } else {
                        self.net_detail_scroll = self.net_detail_scroll.saturating_sub(step);
                    }
                } else if down {
                    self.net_scroll = self.net_scroll.saturating_add(step);
                } else {
                    self.net_scroll = self.net_scroll.saturating_sub(step);
                }
            }
            DevToolsTab::Sources => {
                if down {
                    self.source_scroll = self.source_scroll.saturating_add(step);
                } else {
                    self.source_scroll = self.source_scroll.saturating_sub(step);
                }
            }
            DevToolsTab::Application => {
                if self.geo.app_detail_pane.contains(x, y) {
                    if down {
                        self.storage_detail_scroll = self.storage_detail_scroll.saturating_add(step);
                    } else {
                        self.storage_detail_scroll = self.storage_detail_scroll.saturating_sub(step);
                    }
                } else if down {
                    self.storage_scroll = self.storage_scroll.saturating_add(step);
                } else {
                    self.storage_scroll = self.storage_scroll.saturating_sub(step);
                }
            }
            DevToolsTab::Performance => {
                if down {
                    self.perf_scroll = self.perf_scroll.saturating_add(step);
                } else {
                    self.perf_scroll = self.perf_scroll.saturating_sub(step);
                }
            }
        }
        true
    }

    pub fn on_click(&mut self, x: f32, y: f32) -> DevToolsAction {
        if !self.open {
            return DevToolsAction::None;
        }
        // Responsive Device Bar (sits above/beside the emulated viewport)
        if self.device_mode && self.geo.device_bar.contains(x, y) {
            for &(preset, r) in &self.geo.device_preset_btns {
                if r.contains(x, y) {
                    self.device_preset = preset;
                    return DevToolsAction::DeviceModeChanged;
                }
            }
            if self.geo.device_rotate_btn.contains(x, y) {
                self.device_rotated = !self.device_rotated;
                return DevToolsAction::DeviceModeChanged;
            }
            if self.geo.device_dark_btn.contains(x, y) {
                return DevToolsAction::ToggleEmulateDark;
            }
            if self.geo.device_motion_btn.contains(x, y) {
                return DevToolsAction::ToggleEmulateReducedMotion;
            }
            if self.geo.device_close_btn.contains(x, y) {
                self.device_mode = false;
                return DevToolsAction::DeviceModeChanged;
            }
            return DevToolsAction::Redraw;
        }
        if self.geo.resize.contains(x, y) {
            self.resizing = true;
            return DevToolsAction::Redraw;
        }
        if !self.geo.panel.contains(x, y) {
            self.active_input = ActiveInput::None;
            return DevToolsAction::None;
        }
        if self.geo.close_btn.contains(x, y) {
            self.toggle();
            return DevToolsAction::Close;
        }
        if self.geo.dock_btn.contains(x, y) {
            self.dock = match self.dock {
                DockSide::Bottom => DockSide::Right,
                DockSide::Right => DockSide::Bottom,
            };
            return DevToolsAction::DockChanged;
        }
        if self.geo.refresh_btn.contains(x, y) {
            return DevToolsAction::RefreshAll;
        }
        if self.geo.picker_btn.contains(x, y) {
            self.picker_active = !self.picker_active;
            if !self.picker_active {
                self.picker_hit = None;
            }
            return DevToolsAction::TogglePicker;
        }
        if self.geo.device_btn.contains(x, y) {
            self.device_mode = !self.device_mode;
            return DevToolsAction::DeviceModeChanged;
        }
        if self.geo.layout_overlay_btn.contains(x, y) {
            self.show_layout_overlay = !self.show_layout_overlay;
            return DevToolsAction::Redraw;
        }
        for &(t, r) in &self.geo.tabs {
            if r.contains(x, y) {
                self.tab = t;
                self.picker_active = false;
                self.picker_hit = None;
                self.active_input = if t == DevToolsTab::Console {
                    ActiveInput::Console
                } else {
                    ActiveInput::None
                };
                return match t {
                    DevToolsTab::Elements => DevToolsAction::RefreshAll,
                    DevToolsTab::Network => DevToolsAction::RefreshNetwork,
                    DevToolsTab::Sources => DevToolsAction::RefreshScripts,
                    DevToolsTab::Application => DevToolsAction::RefreshStorage,
                    DevToolsTab::Performance => DevToolsAction::RefreshMemory,
                    DevToolsTab::Console => DevToolsAction::Redraw,
                };
            }
        }

        match self.tab {
            DevToolsTab::Elements => {
                if self.geo.dom_filter_box.contains(x, y) {
                    self.active_input = ActiveInput::DomFilter;
                    return DevToolsAction::Redraw;
                }
                if self.geo.style_edit_box.contains(x, y) {
                    self.active_input = ActiveInput::StyleEdit;
                    return DevToolsAction::Redraw;
                }
                if self.geo.style_mode_styles_btn.contains(x, y) {
                    self.style_subtab = StyleSubTab::Styles;
                    self.style_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.style_mode_computed_btn.contains(x, y) {
                    self.style_subtab = StyleSubTab::Computed;
                    self.style_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.style_mode_layout_btn.contains(x, y) {
                    self.style_subtab = StyleSubTab::LayoutA11y;
                    self.style_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.style_mode_changes_btn.contains(x, y) {
                    self.style_subtab = StyleSubTab::Changes;
                    self.style_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.screenshot_node_btn.contains(x, y) {
                    return DevToolsAction::ScreenshotElement;
                }
                if self.geo.contrast_fix_btn.contains(x, y) {
                    if let (Some(nid), Some(hex)) = (
                        self.selected_node,
                        self.selected_detail.as_ref().and_then(|d| d.contrast.as_ref()).and_then(|c| c.suggested_fg.clone()),
                    ) {
                        return DevToolsAction::ApplySuggestedColor { node: nid, hex };
                    }
                }
                if self.geo.layout_overlay_toggle_btn.contains(x, y) {
                    self.show_layout_overlay = !self.show_layout_overlay;
                    return DevToolsAction::Redraw;
                }
                if self.geo.changes_copy_btn.contains(x, y) {
                    return DevToolsAction::CopyStyleChanges;
                }
                if self.geo.changes_clear_btn.contains(x, y) {
                    return DevToolsAction::ClearStyleChanges;
                }
                if self.geo.delete_node_btn.contains(x, y) {
                    if let Some(nid) = self.selected_node {
                        return DevToolsAction::RemoveNode(nid);
                    }
                }
                for &(nid, row_rect, twisty) in &self.geo.dom_rows {
                    if let Some(tw) = twisty {
                        if tw.contains(x, y) {
                            if !self.collapsed.remove(&nid) {
                                self.collapsed.insert(nid);
                            }
                            return DevToolsAction::Redraw;
                        }
                    }
                    if row_rect.contains(x, y) {
                        self.selected_node = Some(nid);
                        self.style_scroll = 0;
                        self.active_input = ActiveInput::None;
                        return DevToolsAction::SelectNode(nid);
                    }
                }
            }
            DevToolsTab::Console => {
                if self.geo.console_clear_btn.contains(x, y) {
                    self.console_scroll = 0;
                    return DevToolsAction::ClearConsole;
                }
                for &(flt, r) in &self.geo.console_filters {
                    if r.contains(x, y) {
                        self.console_filter = flt;
                        self.console_scroll = 0;
                        return DevToolsAction::Redraw;
                    }
                }
                self.active_input = ActiveInput::Console;
                return DevToolsAction::Redraw;
            }
            DevToolsTab::Network => {
                if self.geo.net_clear_btn.contains(x, y) {
                    self.net_cleared_at = Some(Instant::now());
                    self.net_entries.clear();
                    self.net_selected = None;
                    self.net_preview_cache = None;
                    self.net_scroll = 0;
                    return DevToolsAction::ClearNetwork;
                }
                if self.geo.net_search_box.contains(x, y) {
                    self.active_input = ActiveInput::NetSearch;
                    return DevToolsAction::Redraw;
                }
                for &(flt, r) in &self.geo.net_filters {
                    if r.contains(x, y) {
                        self.net_filter = flt;
                        self.net_scroll = 0;
                        return DevToolsAction::Redraw;
                    }
                }
                if self.geo.net_first_party_btn.contains(x, y) {
                    self.net_first_party_only = !self.net_first_party_only;
                    self.net_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.net_throttle_btn.contains(x, y) {
                    return DevToolsAction::CycleThrottle;
                }
                if self.geo.net_bulk_dl_btn.contains(x, y) {
                    return DevToolsAction::BulkDownloadFiltered;
                }
                if self.geo.net_har_btn.contains(x, y) {
                    return DevToolsAction::ExportSanitizedHar;
                }
                if self.geo.net_rules_btn.contains(x, y) {
                    return DevToolsAction::ClearNetRules;
                }
                if self.geo.net_detail_close_btn.contains(x, y) {
                    self.net_selected = None;
                    return DevToolsAction::Redraw;
                }
                if self.geo.net_detail_headers_btn.contains(x, y) {
                    self.net_detail_tab = NetDetailTab::Headers;
                    self.net_detail_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.net_detail_preview_btn.contains(x, y) {
                    self.net_detail_tab = NetDetailTab::Preview;
                    self.net_detail_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.net_detail_response_btn.contains(x, y) {
                    self.net_detail_tab = NetDetailTab::Response;
                    self.net_detail_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.net_detail_edit_btn.contains(x, y) {
                    if let Some(entry) = self.net_selected.and_then(|i| self.net_entries.get(i)) {
                        self.resend_draft = Some(EditResendDraft::from_entry(entry));
                    }
                    self.net_detail_tab = NetDetailTab::EditResend;
                    self.net_detail_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.net_detail_mock_btn.contains(x, y) {
                    if let Some(entry) = self.net_selected.and_then(|i| self.net_entries.get(i)) {
                        self.mock_draft = Some(MockDraft::from_entry(entry));
                    }
                    self.net_detail_tab = NetDetailTab::Mock;
                    self.net_detail_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                if self.geo.net_detail_download_btn.contains(x, y) {
                    if let Some(idx) = self.net_selected {
                        return DevToolsAction::DownloadNetEntry(idx);
                    }
                }
                if self.geo.net_detail_open_btn.contains(x, y) {
                    if let Some(url) = self.net_selected.and_then(|i| self.net_entries.get(i)).map(|e| e.url.clone()) {
                        return DevToolsAction::OpenUrlInNewTab(url);
                    }
                }
                if self.geo.net_detail_copy_url_btn.contains(x, y) {
                    if let Some(url) = self.net_selected.and_then(|i| self.net_entries.get(i)).map(|e| e.url.clone()) {
                        return DevToolsAction::CopyText { label: "URL", text: url };
                    }
                }
                if self.geo.net_detail_curl_btn.contains(x, y) {
                    if let Some(entry) = self.net_selected.and_then(|i| self.net_entries.get(i)) {
                        return DevToolsAction::CopyText { label: "cURL", text: devtools_net::format_as_curl(entry) };
                    }
                }
                if self.geo.net_detail_fetch_btn.contains(x, y) {
                    if let Some(entry) = self.net_selected.and_then(|i| self.net_entries.get(i)) {
                        return DevToolsAction::CopyText { label: "fetch()", text: devtools_net::format_as_fetch(entry) };
                    }
                }
                if self.geo.net_detail_block_btn.contains(x, y) {
                    if let Some(entry) = self.net_selected.and_then(|i| self.net_entries.get(i)) {
                        return DevToolsAction::AddBlockRule(devtools_net::default_rule_pattern(&entry.url));
                    }
                }
                if self.geo.net_detail_copy_body_btn.contains(x, y) {
                    if let Some(text) = self.net_selected.and_then(|i| self.net_entries.get(i)).and_then(|e| e.body_preview.clone()) {
                        return DevToolsAction::CopyText { label: "svarskropp", text };
                    }
                }
                // Edit & Resend form hits
                if self.net_detail_tab == NetDetailTab::EditResend {
                    if self.geo.resend_method_btn.contains(x, y) {
                        if let Some(d) = &mut self.resend_draft {
                            d.cycle_method();
                        }
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.resend_url_box.contains(x, y) {
                        self.active_input = ActiveInput::ResendUrl;
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.resend_headers_box.contains(x, y) {
                        self.active_input = ActiveInput::ResendHeaders;
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.resend_body_box.contains(x, y) {
                        self.active_input = ActiveInput::ResendBody;
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.resend_send_btn.contains(x, y) {
                        if let Some(d) = self.resend_draft.clone() {
                            return DevToolsAction::SendEditResend(d);
                        }
                    }
                }
                // Mock form hits
                if self.net_detail_tab == NetDetailTab::Mock {
                    if self.geo.mock_pattern_box.contains(x, y) {
                        self.active_input = ActiveInput::MockPattern;
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.mock_status_box.contains(x, y) {
                        self.active_input = ActiveInput::MockStatus;
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.mock_delay_box.contains(x, y) {
                        self.active_input = ActiveInput::MockDelay;
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.mock_ct_box.contains(x, y) {
                        self.active_input = ActiveInput::MockContentType;
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.mock_body_box.contains(x, y) {
                        self.active_input = ActiveInput::MockBody;
                        return DevToolsAction::Redraw;
                    }
                    if self.geo.mock_save_btn.contains(x, y) {
                        if let Some(d) = self.mock_draft.clone() {
                            return DevToolsAction::SaveMockRule(d);
                        }
                    }
                    if self.geo.mock_clear_btn.contains(x, y) {
                        return DevToolsAction::ClearNetRules;
                    }
                }
                for &(col, r) in &self.geo.net_col_headers {
                    if r.contains(x, y) {
                        self.toggle_net_sort(col);
                        self.net_scroll = 0;
                        return DevToolsAction::Redraw;
                    }
                }
                for (path, r) in &self.geo.net_json_toggles {
                    if r.contains(x, y) {
                        if !self.net_json_collapsed.remove(path) {
                            self.net_json_collapsed.insert(path.clone());
                        }
                        return DevToolsAction::Redraw;
                    }
                }
                for &(idx, r) in &self.geo.net_rows {
                    if r.contains(x, y) {
                        let was_none = self.net_selected.is_none();
                        self.net_selected = Some(idx);
                        self.net_detail_scroll = 0;
                        self.net_json_collapsed.clear();
                        if let Some(entry) = self.net_entries.get(idx) {
                            if self.net_detail_tab == NetDetailTab::EditResend {
                                self.resend_draft = Some(EditResendDraft::from_entry(entry));
                            } else if self.net_detail_tab == NetDetailTab::Mock {
                                self.mock_draft = Some(MockDraft::from_entry(entry));
                            } else if was_none && (entry_is_image(entry) || entry_is_json(entry)) {
                                self.net_detail_tab = NetDetailTab::Preview;
                            }
                        }
                        return DevToolsAction::Redraw;
                    }
                }
            }
            DevToolsTab::Sources => {
                if self.geo.dbg_resume_btn.contains(x, y) {
                    return if self.paused.is_some() {
                        DevToolsAction::DebugResume
                    } else {
                        DevToolsAction::DebugPause
                    };
                }
                if self.geo.dbg_step_over_btn.contains(x, y) {
                    return DevToolsAction::DebugStepOver;
                }
                if self.geo.dbg_step_into_btn.contains(x, y) {
                    return DevToolsAction::DebugStepInto;
                }
                if self.geo.dbg_step_out_btn.contains(x, y) {
                    return DevToolsAction::DebugStepOut;
                }
                if self.geo.dbg_pause_exc_btn.contains(x, y) {
                    return DevToolsAction::TogglePauseOnExceptions;
                }
                if self.geo.dbg_eval_box.contains(x, y) {
                    self.active_input = ActiveInput::EvalFrame;
                    return DevToolsAction::Redraw;
                }
                for &(idx, r) in &self.geo.src_script_rows {
                    if r.contains(x, y) {
                        self.selected_script = Some(idx);
                        self.source_scroll = 0;
                        return DevToolsAction::Redraw;
                    }
                }
                for &(line_no, r) in &self.geo.src_gutter_lines {
                    if r.contains(x, y) {
                        if let Some(script) = self.selected_script.and_then(|i| self.scripts.get(i)) {
                            return DevToolsAction::ToggleBreakpoint {
                                url: script.url.clone(),
                                line: line_no,
                            };
                        }
                    }
                }
                for &(fidx, r) in &self.geo.dbg_frame_rows {
                    if r.contains(x, y) {
                        self.selected_frame = fidx;
                        return DevToolsAction::Redraw;
                    }
                }
            }
            DevToolsTab::Application => {
                for &(st, r) in &self.geo.app_sidebar_btns {
                    if r.contains(x, y) {
                        self.storage_tab = st;
                        self.storage_scroll = 0;
                        self.storage_selected = None;
                        self.storage_detail_scroll = 0;
                        self.storage_json_collapsed.clear();
                        return DevToolsAction::RefreshStorage;
                    }
                }
                if self.geo.app_clear_btn.contains(x, y) {
                    self.storage_selected = None;
                    self.storage_detail_scroll = 0;
                    self.storage_json_collapsed.clear();
                    return DevToolsAction::ClearStorage(self.storage_tab);
                }
                if self.geo.app_detail_close_btn.contains(x, y) {
                    self.storage_selected = None;
                    self.storage_detail_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                let active_entries = match self.storage_tab {
                    AppStorageTab::Cookies => &self.cookies,
                    AppStorageTab::LocalStorage => &self.local_storage,
                    AppStorageTab::SessionStorage => &self.session_storage,
                };
                if self.geo.app_detail_copy_val_btn.contains(x, y) {
                    if let Some((_, val)) = self.storage_selected.and_then(|i| active_entries.get(i)) {
                        let pretty = if looks_like_json(val) { pretty_json(val) } else { val.clone() };
                        return DevToolsAction::CopyText { label: if looks_like_json(val) { "JSON" } else { "värde" }, text: pretty };
                    }
                }
                if self.geo.app_detail_copy_key_btn.contains(x, y) {
                    if let Some((key, _)) = self.storage_selected.and_then(|i| active_entries.get(i)) {
                        return DevToolsAction::CopyText { label: "nyckel", text: key.clone() };
                    }
                }
                if self.geo.app_detail_delete_btn.contains(x, y) {
                    if let Some((key, _)) = self.storage_selected.and_then(|i| active_entries.get(i)) {
                        let key = key.clone();
                        self.storage_selected = None;
                        self.storage_detail_scroll = 0;
                        return DevToolsAction::DeleteStorageKey { tab: self.storage_tab, key };
                    }
                }
                if self.geo.app_detail_expand_btn.contains(x, y) {
                    if self.storage_json_collapsed.is_empty() {
                        if let Some((_, val)) = self.storage_selected.and_then(|i| active_entries.get(i)) {
                            if let Some(root) = parse_storage_json(val) {
                                collect_collapsible_paths(&root, "$", 1, &mut self.storage_json_collapsed);
                            }
                        }
                    } else {
                        self.storage_json_collapsed.clear();
                    }
                    self.storage_detail_scroll = 0;
                    return DevToolsAction::Redraw;
                }
                for (path, r) in &self.geo.app_json_toggles {
                    if r.contains(x, y) {
                        if !self.storage_json_collapsed.remove(path) {
                            self.storage_json_collapsed.insert(path.clone());
                        }
                        return DevToolsAction::Redraw;
                    }
                }
                for &(idx, r) in &self.geo.app_rows {
                    if r.contains(x, y) {
                        self.storage_selected = Some(idx);
                        self.storage_detail_scroll = 0;
                        self.storage_json_collapsed.clear();
                        if let Some((_, val)) = active_entries.get(idx)
                            && let Some(root) = parse_storage_json(val)
                        {
                            // Auto-collapse deep/huge subtrees (depth >= 2) so massive objects stay readable.
                            collect_collapsible_paths(&root, "$", 2, &mut self.storage_json_collapsed);
                        }
                        return DevToolsAction::Redraw;
                    }
                }
            }
            DevToolsTab::Performance => {
                if self.geo.perf_profiler_btn.contains(x, y) {
                    return DevToolsAction::ToggleProfiler(!self.profiler_active);
                }
            }
        }
        DevToolsAction::Redraw
    }

    pub fn on_key(&mut self, event: &KeyEvent, ctrl: bool) -> Option<DevToolsAction> {
        if !self.open {
            return None;
        }
        // Debugger stepping shortcuts when paused in Sources tab.
        if self.tab == DevToolsTab::Sources && self.paused.is_some() && self.active_input == ActiveInput::None {
            match &event.logical_key {
                Key::Named(NamedKey::F8) => return Some(DevToolsAction::DebugResume),
                Key::Named(NamedKey::F10) => return Some(DevToolsAction::DebugStepOver),
                Key::Named(NamedKey::F11) => return Some(DevToolsAction::DebugStepInto),
                _ => {}
            }
        }
        if event.logical_key == Key::Named(NamedKey::Escape) {
            if self.picker_active {
                self.picker_active = false;
                self.picker_hit = None;
                return Some(DevToolsAction::TogglePicker);
            }
            if self.active_input != ActiveInput::None {
                self.active_input = ActiveInput::None;
                return Some(DevToolsAction::Redraw);
            }
            return None;
        }

        // Ctrl+V paste into active DevTools input
        if ctrl && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("v")) {
            if self.active_input != ActiveInput::None {
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    if let Ok(text) = cb.get_text() {
                        let clean: String = text.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
                        self.push_input_str(&clean);
                        return Some(DevToolsAction::Redraw);
                    }
                }
            }
        }
        if ctrl {
            return None;
        }

        // Keyboard navigation in Elements DOM tree when no input is focused
        if self.tab == DevToolsTab::Elements && self.active_input == ActiveInput::None {
            let visible: Vec<usize> = self.visible_dom_rows().iter().map(|r| r.node_id).collect();
            if !visible.is_empty() {
                let cur_pos = self.selected_node.and_then(|id| visible.iter().position(|&v| v == id)).unwrap_or(0);
                match &event.logical_key {
                    Key::Named(NamedKey::ArrowDown) => {
                        let next = (cur_pos + 1).min(visible.len() - 1);
                        let nid = visible[next];
                        self.selected_node = Some(nid);
                        return Some(DevToolsAction::SelectNode(nid));
                    }
                    Key::Named(NamedKey::ArrowUp) => {
                        let prev = cur_pos.saturating_sub(1);
                        let nid = visible[prev];
                        self.selected_node = Some(nid);
                        return Some(DevToolsAction::SelectNode(nid));
                    }
                    Key::Named(NamedKey::ArrowLeft) => {
                        if let Some(nid) = self.selected_node {
                            self.collapsed.insert(nid);
                            return Some(DevToolsAction::Redraw);
                        }
                    }
                    Key::Named(NamedKey::ArrowRight) => {
                        if let Some(nid) = self.selected_node {
                            self.collapsed.remove(&nid);
                            return Some(DevToolsAction::Redraw);
                        }
                    }
                    Key::Named(NamedKey::Delete) => {
                        if let Some(nid) = self.selected_node {
                            return Some(DevToolsAction::RemoveNode(nid));
                        }
                    }
                    _ => {}
                }
            }
            return None;
        }

        if self.active_input == ActiveInput::None {
            if self.tab == DevToolsTab::Console {
                self.active_input = ActiveInput::Console;
            } else {
                return None;
            }
        }

        match self.active_input {
            ActiveInput::Console => match &event.logical_key {
                Key::Named(NamedKey::Backspace) => {
                    self.console_input.pop();
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::Space) => {
                    self.console_input.push(' ');
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::ArrowUp) if !self.console_history.is_empty() => {
                    self.console_recall = self.console_recall.saturating_sub(1);
                    self.console_input = self.console_history[self.console_recall].clone();
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::ArrowDown) if !self.console_history.is_empty() => {
                    self.console_recall = (self.console_recall + 1).min(self.console_history.len());
                    self.console_input = self.console_history.get(self.console_recall).cloned().unwrap_or_default();
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::Enter) => {
                    let code = std::mem::take(&mut self.console_input);
                    if code.trim().is_empty() {
                        return Some(DevToolsAction::Redraw);
                    }
                    self.console_history.push(code.clone());
                    self.console_recall = self.console_history.len();
                    if code.trim() == "clear()" {
                        return Some(DevToolsAction::ClearConsole);
                    }
                    Some(DevToolsAction::EvalConsole(code))
                }
                Key::Character(c) => {
                    self.console_input.push_str(c);
                    Some(DevToolsAction::Redraw)
                }
                _ => None,
            },
            ActiveInput::DomFilter => match &event.logical_key {
                Key::Named(NamedKey::Backspace) => {
                    self.dom_filter.pop();
                    self.dom_scroll = 0;
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::Space) => {
                    self.dom_filter.push(' ');
                    self.dom_scroll = 0;
                    Some(DevToolsAction::Redraw)
                }
                Key::Character(c) => {
                    self.dom_filter.push_str(c);
                    self.dom_scroll = 0;
                    Some(DevToolsAction::Redraw)
                }
                _ => None,
            },
            ActiveInput::StyleEdit => match &event.logical_key {
                Key::Named(NamedKey::Backspace) => {
                    self.style_edit_buf.pop();
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::Space) => {
                    self.style_edit_buf.push(' ');
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::Enter) => {
                    if let Some(nid) = self.selected_node {
                        let css = self.style_edit_buf.clone();
                        return Some(DevToolsAction::SetNodeStyle { node: nid, css });
                    }
                    Some(DevToolsAction::Redraw)
                }
                Key::Character(c) => {
                    self.style_edit_buf.push_str(c);
                    Some(DevToolsAction::Redraw)
                }
                _ => None,
            },
            ActiveInput::NetSearch => match &event.logical_key {
                Key::Named(NamedKey::Backspace) => {
                    self.net_search.pop();
                    self.net_scroll = 0;
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::Space) => {
                    self.net_search.push(' ');
                    self.net_scroll = 0;
                    Some(DevToolsAction::Redraw)
                }
                Key::Character(c) => {
                    self.net_search.push_str(c);
                    self.net_scroll = 0;
                    Some(DevToolsAction::Redraw)
                }
                _ => None,
            },
            ActiveInput::EvalFrame => match &event.logical_key {
                Key::Named(NamedKey::Backspace) => {
                    self.eval_frame_buf.pop();
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::Space) => {
                    self.eval_frame_buf.push(' ');
                    Some(DevToolsAction::Redraw)
                }
                Key::Named(NamedKey::Enter) => {
                    let expr = std::mem::take(&mut self.eval_frame_buf);
                    if expr.trim().is_empty() {
                        return Some(DevToolsAction::Redraw);
                    }
                    Some(DevToolsAction::EvalInFrame {
                        frame: self.selected_frame,
                        expr,
                    })
                }
                Key::Character(c) => {
                    self.eval_frame_buf.push_str(c);
                    Some(DevToolsAction::Redraw)
                }
                _ => None,
            },
            ActiveInput::ResendUrl
            | ActiveInput::ResendHeaders
            | ActiveInput::ResendBody
            | ActiveInput::MockPattern
            | ActiveInput::MockStatus
            | ActiveInput::MockDelay
            | ActiveInput::MockContentType
            | ActiveInput::MockBody => {
                let multiline = matches!(self.active_input, ActiveInput::ResendHeaders | ActiveInput::ResendBody | ActiveInput::MockBody);
                let digits_only = matches!(self.active_input, ActiveInput::MockStatus | ActiveInput::MockDelay);
                let buf: Option<&mut String> = match self.active_input {
                    ActiveInput::ResendUrl => self.resend_draft.as_mut().map(|d| &mut d.url),
                    ActiveInput::ResendHeaders => self.resend_draft.as_mut().map(|d| &mut d.headers),
                    ActiveInput::ResendBody => self.resend_draft.as_mut().map(|d| &mut d.body),
                    ActiveInput::MockPattern => self.mock_draft.as_mut().map(|d| &mut d.pattern),
                    ActiveInput::MockStatus => self.mock_draft.as_mut().map(|d| &mut d.status),
                    ActiveInput::MockDelay => self.mock_draft.as_mut().map(|d| &mut d.delay_ms),
                    ActiveInput::MockContentType => self.mock_draft.as_mut().map(|d| &mut d.content_type),
                    ActiveInput::MockBody => self.mock_draft.as_mut().map(|d| &mut d.body),
                    _ => None,
                };
                let Some(buf) = buf else { return None };
                match &event.logical_key {
                    Key::Named(NamedKey::Backspace) => {
                        buf.pop();
                        Some(DevToolsAction::Redraw)
                    }
                    Key::Named(NamedKey::Space) if !digits_only => {
                        buf.push(' ');
                        Some(DevToolsAction::Redraw)
                    }
                    Key::Named(NamedKey::Enter) => {
                        if multiline {
                            buf.push('\n');
                            Some(DevToolsAction::Redraw)
                        } else if matches!(self.active_input, ActiveInput::ResendUrl) {
                            self.resend_draft.clone().map(DevToolsAction::SendEditResend)
                        } else {
                            self.mock_draft.clone().map(DevToolsAction::SaveMockRule)
                        }
                    }
                    Key::Character(c) => {
                        if digits_only {
                            for ch in c.chars().filter(|ch| ch.is_ascii_digit()) {
                                buf.push(ch);
                            }
                        } else {
                            buf.push_str(c);
                        }
                        Some(DevToolsAction::Redraw)
                    }
                    _ => None,
                }
            }
            ActiveInput::None => None,
        }
    }

    fn push_input_str(&mut self, s: &str) {
        match self.active_input {
            ActiveInput::Console => self.console_input.push_str(s),
            ActiveInput::DomFilter => self.dom_filter.push_str(s),
            ActiveInput::StyleEdit => self.style_edit_buf.push_str(s),
            ActiveInput::NetSearch => self.net_search.push_str(s),
            ActiveInput::EvalFrame => self.eval_frame_buf.push_str(s),
            ActiveInput::ResendUrl => {
                if let Some(d) = &mut self.resend_draft { d.url.push_str(s); }
            }
            ActiveInput::ResendHeaders => {
                if let Some(d) = &mut self.resend_draft { d.headers.push_str(s); }
            }
            ActiveInput::ResendBody => {
                if let Some(d) = &mut self.resend_draft { d.body.push_str(s); }
            }
            ActiveInput::MockPattern => {
                if let Some(d) = &mut self.mock_draft { d.pattern.push_str(s); }
            }
            ActiveInput::MockStatus => {
                if let Some(d) = &mut self.mock_draft {
                    d.status.extend(s.chars().filter(|c| c.is_ascii_digit()));
                }
            }
            ActiveInput::MockDelay => {
                if let Some(d) = &mut self.mock_draft {
                    d.delay_ms.extend(s.chars().filter(|c| c.is_ascii_digit()));
                }
            }
            ActiveInput::MockContentType => {
                if let Some(d) = &mut self.mock_draft { d.content_type.push_str(s); }
            }
            ActiveInput::MockBody => {
                if let Some(d) = &mut self.mock_draft { d.body.push_str(s); }
            }
            ActiveInput::None => {}
        }
    }
}

// ---------------------------------------------------------------------
// Painting: Chrome-style Box-Model Overlay on the Page

/// Paints a Chrome-style element box-model overlay (margin/border/padding/content + tooltip)
/// for the Element Picker or currently hovered/selected element.
pub fn paint_element_overlay(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    hit: &HitResult,
    top_px: f32,
    page_scale: f32,
    scale: f32,
    theme: &Theme,
) {
    let ps = page_scale;
    let s = scale;
    let [rx, ry, rw, rh] = hit.rect;
    let bx = rx * ps;
    let by = ry * ps + top_px;
    let bw = rw * ps;
    let bh = rh * ps;
    let bm = &hit.box_model;

    canvas.set_clip(None);
    // Margin box (orange)
    let mx = bx - bm.margin[3] * ps;
    let my = by - bm.margin[0] * ps;
    let mw = bw + (bm.margin[1] + bm.margin[3]) * ps;
    let mh = bh + (bm.margin[0] + bm.margin[2]) * ps;
    if bm.margin.iter().any(|&v| v.abs() > 0.5) {
        canvas.blend_rect(mx as i32, my as i32, mw.max(1.0) as i32, mh.max(1.0) as i32, rgb(246, 178, 107), 85);
    }
    // Border box (yellow)
    if bm.border.iter().any(|&v| v > 0.5) {
        canvas.blend_rect(bx as i32, by as i32, bw.max(1.0) as i32, bh.max(1.0) as i32, rgb(255, 229, 153), 100);
    }
    // Padding box (green)
    let px = bx + bm.border[3] * ps;
    let py = by + bm.border[0] * ps;
    let pw = (bw - (bm.border[1] + bm.border[3]) * ps).max(0.0);
    let ph = (bh - (bm.border[0] + bm.border[2]) * ps).max(0.0);
    if bm.padding.iter().any(|&v| v > 0.5) {
        canvas.blend_rect(px as i32, py as i32, pw.max(1.0) as i32, ph.max(1.0) as i32, rgb(147, 196, 125), 100);
    }
    // Content box (blue)
    let cx = px + bm.padding[3] * ps;
    let cy = py + bm.padding[0] * ps;
    let cw = (pw - (bm.padding[1] + bm.padding[3]) * ps).max(1.0);
    let ch = (ph - (bm.padding[0] + bm.padding[2]) * ps).max(1.0);
    canvas.blend_rect(cx as i32, cy as i32, cw as i32, ch as i32, rgb(111, 168, 220), 115);

    // Crisp outline around border box
    let b = (1.5 * s).max(1.0) as i32;
    let outline = rgb(59, 130, 246);
    canvas.fill_rect(bx as i32, by as i32, bw.max(1.0) as i32, b, outline);
    canvas.fill_rect(bx as i32, (by + bh - b as f32) as i32, bw.max(1.0) as i32, b, outline);
    canvas.fill_rect(bx as i32, by as i32, b, bh.max(1.0) as i32, outline);
    canvas.fill_rect((bx + bw - b as f32) as i32, by as i32, b, bh.max(1.0) as i32, outline);

    // Tooltip pill showing selector + dimensions
    let label = format!("{}  {} × {}", hit.label, rw.round() as i32, rh.round() as i32);
    let ui_bold = view::ui_font_bold(fonts);
    let fsz = 11.5 * s;
    let tw = fonts.get(ui_bold).measure(&label, fsz) + 14.0 * s;
    let th = 22.0 * s;
    let tx = bx.clamp(6.0 * s, (canvas.width as f32 - tw - 6.0 * s).max(6.0 * s));
    let ty = if by - th - 6.0 * s >= top_px {
        by - th - 6.0 * s
    } else {
        (by + bh + 6.0 * s).min(canvas.height as f32 - th - 6.0 * s)
    };
    canvas.blend_rect(tx as i32, ty as i32, tw as i32, th as i32, rgb(24, 28, 36), 240);
    canvas.fill_rect(tx as i32, ty as i32, tw as i32, 1, theme.accent);
    fonts.get(ui_bold).draw_clipped(canvas, &label, tx + 7.0 * s, ty + 15.0 * s, fsz, rgb(240, 244, 250), tx + tw - 5.0 * s);
}

fn draw_dashed_rect(canvas: &mut Canvas, x: i32, y: i32, w: i32, h: i32, color: Color, dash: i32, gap: i32) {
    if w <= 1 || h <= 1 {
        return;
    }
    let step = (dash + gap).max(2);
    let mut cx = x;
    while cx < x + w {
        let len = dash.min(x + w - cx);
        canvas.fill_rect(cx, y, len, 1, color);
        canvas.fill_rect(cx, y + h - 1, len, 1, color);
        cx += step;
    }
    let mut cy = y;
    while cy < y + h {
        let len = dash.min(y + h - cy);
        canvas.fill_rect(x, cy, 1, len, color);
        canvas.fill_rect(x + w - 1, cy, 1, len, color);
        cy += step;
    }
}

/// Paints a visual Flex/Grid overlay on top of the page for the currently inspected container.
pub fn paint_layout_overlay(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    lo: &LayoutOverlay,
    top_px: f32,
    page_scale: f32,
    scale: f32,
    _theme: &Theme,
) {
    let s = scale;
    let [rx, ry, rw, rh] = lo.container_rect;
    if rw <= 0.0 || rh <= 0.0 {
        return;
    }
    let bx = (rx * page_scale).round() as i32;
    let by = (top_px + ry * page_scale).round() as i32;
    let bw = (rw * page_scale).round().max(1.0) as i32;
    let bh = (rh * page_scale).round().max(1.0) as i32;
    let is_grid = lo.kind == "grid";
    let main_col = if is_grid { rgb(176, 110, 255) } else { rgb(56, 189, 248) };
    let child_col = if is_grid { rgb(216, 165, 255) } else { rgb(125, 211, 252) };

    canvas.set_clip(None);
    canvas.blend_rect(bx, by, bw, bh, main_col, 24);
    draw_dashed_rect(canvas, bx, by, bw, bh, main_col, (6.0 * s) as i32, (4.0 * s) as i32);

    for (idx, &[cx, cy, cw, ch]) in lo.children.iter().enumerate() {
        let x0 = (cx * page_scale).round() as i32;
        let y0 = (top_px + cy * page_scale).round() as i32;
        let w0 = (cw * page_scale).round().max(1.0) as i32;
        let h0 = (ch * page_scale).round().max(1.0) as i32;
        canvas.blend_rect(x0, y0, w0, h0, child_col, 26);
        draw_dashed_rect(canvas, x0, y0, w0, h0, child_col, (4.0 * s) as i32, (3.0 * s) as i32);
        if w0 >= (22.0 * s) as i32 && h0 >= (16.0 * s) as i32 && idx < 24 {
            let mono = view::mono_font(fonts);
            let badge = format!("{}", idx + 1);
            canvas.blend_rect(x0 + 2, y0 + 2, (16.0 * s) as i32, (13.0 * s) as i32, rgb(18, 22, 30), 210);
            fonts.get(mono).draw(canvas, &badge, x0 as f32 + 5.0 * s, y0 as f32 + 12.0 * s, 9.5 * s, child_col);
        }
    }

    let ui_bold = view::ui_font_bold(fonts);
    let label = format!("{}  ({} barn)", lo.info, lo.children.len());
    let tw = fonts.get(ui_bold).measure(&label, 10.5 * s) + 12.0 * s;
    let th = 19.0 * s;
    let lx = (bx as f32).clamp(4.0 * s, (canvas.width as f32 - tw - 4.0 * s).max(4.0 * s));
    let ly = if by as f32 - th - 4.0 * s >= top_px {
        by as f32 - th - 4.0 * s
    } else {
        (by as f32 + 4.0 * s).min(canvas.height as f32 - th - 4.0 * s)
    };
    canvas.blend_rect(lx as i32, ly as i32, tw as i32, th as i32, rgb(20, 24, 34), 235);
    canvas.fill_rect(lx as i32, ly as i32, tw as i32, 2, main_col);
    fonts.get(ui_bold).draw_clipped(canvas, &label, lx + 6.0 * s, ly + 13.5 * s, 10.5 * s, rgb(242, 245, 250), lx + tw - 4.0 * s);
}

// ---------------------------------------------------------------------
// Painting: Docked DevTools Panel

#[allow(clippy::too_many_arguments)]
pub fn paint_devtools(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    _cache: &mut ChromeCache,
    state: &mut DevToolsState,
    console_lines: &[String],
    timings: Option<&(String, Vec<TimingRow>)>,
    top_css: f32,
    cursor: (f32, f32),
    theme: &Theme,
    scale: f32,
) {
    if !state.open {
        state.geo = DevToolsGeometry::default();
        return;
    }
    let s = scale;
    let cw = canvas.width as f32;
    let ch = canvas.height as f32;
    let top_px = top_css * s;

    let (panel, resize) = match state.dock {
        DockSide::Bottom => {
            let max_h = (ch - top_px - 60.0 * s).max(120.0 * s);
            let h = (state.bottom_height * s).clamp(140.0 * s, max_h);
            let y0 = ch - h;
            (Rect::new(0.0, y0, cw, h), Rect::new(0.0, y0 - 3.0 * s, cw, 7.0 * s))
        }
        DockSide::Right => {
            let max_w = (cw - 220.0 * s).max(260.0 * s);
            let w = (state.right_width * s).clamp(280.0 * s, max_w);
            let x0 = cw - w;
            (Rect::new(x0, top_px, w, ch - top_px), Rect::new(x0 - 3.0 * s, top_px, 7.0 * s, ch - top_px))
        }
    };

    let mut geo = DevToolsGeometry {
        panel,
        resize,
        ..Default::default()
    };

    canvas.set_clip(None);
    // Panel background & outer divider border
    canvas.fill_rect(panel.x as i32, panel.y as i32, panel.w as i32, panel.h as i32, theme.console_bg);
    let border_col = if resize.contains(cursor.0, cursor.1) || state.resizing {
        theme.accent
    } else {
        theme.console_border
    };
    let bw = (2.0 * s).max(1.0) as i32;
    match state.dock {
        DockSide::Bottom => canvas.fill_rect(panel.x as i32, panel.y as i32, panel.w as i32, bw, border_col),
        DockSide::Right => canvas.fill_rect(panel.x as i32, panel.y as i32, bw, panel.h as i32, border_col),
    }

    // Header bar
    let header_h = 30.0 * s;
    canvas.fill_rect(panel.x as i32, panel.y as i32, panel.w as i32, header_h as i32, theme.console_header);
    canvas.fill_rect(panel.x as i32, (panel.y + header_h) as i32, panel.w as i32, s.max(1.0) as i32, theme.console_border);

    let ui = view::ui_font(fonts);
    let ui_bold = view::ui_font_bold(fonts);
    let mono = view::mono_font(fonts);
    let h_sz = 12.0 * s;
    let m_sz = 11.5 * s;

    // Picker button on far left (crisp geometric box + pointer icon)
    let picker = Rect::new(panel.x + 6.0 * s, panel.y + 4.0 * s, 26.0 * s, header_h - 8.0 * s);
    geo.picker_btn = picker;
    if state.picker_active {
        canvas.fill_rect(picker.x as i32, picker.y as i32, picker.w as i32, picker.h as i32, theme.accent);
    } else if picker.contains(cursor.0, cursor.1) {
        canvas.fill_rect(picker.x as i32, picker.y as i32, picker.w as i32, picker.h as i32, theme.console_border);
    }
    let picker_col = if state.picker_active { rgb(255, 255, 255) } else { theme.console_text };
    {
        let ix = (picker.x + 7.0 * s) as i32;
        let iy = (picker.y + 5.0 * s) as i32;
        let iw = (11.0 * s).round() as i32;
        let ih = (10.0 * s).round() as i32;
        canvas.stroke_rect(ix, iy, iw, ih, picker_col);
        canvas.fill_rect(ix + iw - 3, iy + ih - 3, 5, 5, picker_col);
    }

    // Responsive Device Mode button right next to Picker (phone + tablet outline)
    let dev_btn = Rect::new(picker.x + picker.w + 3.0 * s, panel.y + 4.0 * s, 26.0 * s, header_h - 8.0 * s);
    geo.device_btn = dev_btn;
    if state.device_mode {
        canvas.fill_rect(dev_btn.x as i32, dev_btn.y as i32, dev_btn.w as i32, dev_btn.h as i32, theme.accent);
    } else if dev_btn.contains(cursor.0, cursor.1) {
        canvas.fill_rect(dev_btn.x as i32, dev_btn.y as i32, dev_btn.w as i32, dev_btn.h as i32, theme.console_border);
    }
    let dev_col = if state.device_mode { rgb(255, 255, 255) } else { theme.console_text };
    {
        let dx = (dev_btn.x + 8.0 * s) as i32;
        let dy = (dev_btn.y + 4.0 * s) as i32;
        let dw = (9.0 * s).round() as i32;
        let dh = (13.0 * s).round() as i32;
        canvas.stroke_rect(dx, dy, dw, dh, dev_col);
        canvas.fill_rect(dx + dw / 2 - 1, dy + dh - 3, 2, 1, dev_col);
    }

    // Flex/Grid Layout Overlay toggle button
    let lo_btn = Rect::new(dev_btn.x + dev_btn.w + 3.0 * s, panel.y + 4.0 * s, 24.0 * s, header_h - 8.0 * s);
    geo.layout_overlay_btn = lo_btn;
    let has_lo = state.selected_detail.as_ref().and_then(|d| d.layout_overlay.as_ref()).is_some();
    if state.show_layout_overlay && has_lo {
        canvas.blend_rect(lo_btn.x as i32, lo_btn.y as i32, lo_btn.w as i32, lo_btn.h as i32, rgb(140, 95, 240), 140);
    } else if lo_btn.contains(cursor.0, cursor.1) {
        canvas.fill_rect(lo_btn.x as i32, lo_btn.y as i32, lo_btn.w as i32, lo_btn.h as i32, theme.console_border);
    }
    let lo_col = if state.show_layout_overlay && has_lo {
        rgb(240, 230, 255)
    } else if state.show_layout_overlay {
        theme.console_text
    } else {
        theme.console_muted
    };
    {
        let gx = (lo_btn.x + 6.0 * s) as i32;
        let gy = (lo_btn.y + 5.0 * s) as i32;
        let gw = (11.0 * s).round() as i32;
        let gh = (11.0 * s).round() as i32;
        canvas.stroke_rect(gx, gy, gw, gh, lo_col);
        canvas.fill_rect(gx + gw / 2, gy + 1, 1, gh - 2, lo_col);
        canvas.fill_rect(gx + 1, gy + gh / 2, gw - 2, 1, lo_col);
    }

    // Responsive Device Backdrop + Floating Device Control Bar when Device Mode is active
    if state.device_mode {
        let (inset_r, inset_b) = state.viewport_insets_px(cw, ch, top_css, s);
        let vp_w = (cw - inset_r).max(1.0);
        let vp_h = (ch - top_px - inset_b).max(1.0);
        let avail_right = match state.dock {
            DockSide::Right => panel.x,
            DockSide::Bottom => cw,
        };
        let avail_bottom = match state.dock {
            DockSide::Bottom => panel.y,
            DockSide::Right => ch,
        };
        let backdrop = rgb(16, 18, 24);
        if avail_right > vp_w {
            canvas.fill_rect(vp_w as i32, top_px as i32, (avail_right - vp_w) as i32, (avail_bottom - top_px).max(0.0) as i32, backdrop);
        }
        if avail_bottom > top_px + vp_h {
            canvas.fill_rect(0, (top_px + vp_h) as i32, avail_right as i32, (avail_bottom - (top_px + vp_h)) as i32, backdrop);
        }
        // Crisp bezel border around the emulated mobile/tablet viewport
        canvas.stroke_rect(0, top_px as i32, vp_w as i32 + 1, vp_h as i32 + 1, theme.accent);

        // Device control bar placed in the backdrop area (or floating at top-right of page area if tight)
        let bar_h = 28.0 * s;
        let (bar_x, bar_y, bar_w) = if avail_right - vp_w >= 260.0 * s {
            (vp_w + 8.0 * s, top_px + 8.0 * s, (avail_right - vp_w - 16.0 * s).min(460.0 * s))
        } else if avail_bottom - (top_px + vp_h) >= bar_h + 8.0 * s {
            (8.0 * s, top_px + vp_h + 6.0 * s, (avail_right - 16.0 * s).min(560.0 * s))
        } else {
            (8.0 * s, top_px + 6.0 * s, (avail_right - 16.0 * s).min(560.0 * s))
        };
        let dbar = Rect::new(bar_x, bar_y, bar_w.max(200.0 * s), bar_h);
        geo.device_bar = dbar;
        canvas.blend_rect(dbar.x as i32, dbar.y as i32, dbar.w as i32, dbar.h as i32, rgb(26, 28, 36), 242);
        canvas.stroke_rect(dbar.x as i32, dbar.y as i32, dbar.w as i32, dbar.h as i32, theme.console_border);

        let mut dx = dbar.x + 6.0 * s;
        let dmax = dbar.x + dbar.w - 24.0 * s;
        for preset in DevicePreset::ALL {
            let lbl = preset.label();
            let bw = fonts.get(ui).measure(lbl, 10.5 * s) + 10.0 * s;
            if dx + bw > dmax {
                break;
            }
            let r = Rect::new(dx, dbar.y + 4.0 * s, bw, bar_h - 8.0 * s);
            let active = state.device_preset == preset;
            if active {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.accent, 90);
            } else if r.contains(cursor.0, cursor.1) {
                canvas.fill_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_border);
            }
            fonts.get(if active { ui_bold } else { ui }).draw(
                canvas,
                lbl,
                r.x + 5.0 * s,
                r.y + 13.5 * s,
                10.5 * s,
                if active { theme.accent_text } else { theme.console_text },
            );
            geo.device_preset_btns.push((preset, r));
            dx += bw + 3.0 * s;
        }
        let (dw_css, dh_css) = state.device_preset.size_css(state.device_rotated);
        let dim_lbl = format!("{}×{}", dw_css as i32, dh_css as i32);
        let dim_w = fonts.get(mono).measure(&dim_lbl, 10.0 * s) + 8.0 * s;
        if dx + dim_w < dmax {
            fonts.get(mono).draw(canvas, &dim_lbl, dx + 3.0 * s, dbar.y + 17.5 * s, 10.0 * s, theme.console_muted);
            dx += dim_w + 2.0 * s;
        }
        let mut add_dev_btn = |lbl: &str, active: bool| -> Rect {
            let bw = fonts.get(ui).measure(lbl, 10.5 * s) + 10.0 * s;
            if dx + bw > dmax {
                return Rect::default();
            }
            let r = Rect::new(dx, dbar.y + 4.0 * s, bw, bar_h - 8.0 * s);
            if active {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.accent, 85);
            } else if r.contains(cursor.0, cursor.1) {
                canvas.fill_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_border);
            }
            fonts.get(ui).draw(canvas, lbl, r.x + 5.0 * s, r.y + 13.5 * s, 10.5 * s, if active { theme.accent_text } else { theme.console_text });
            dx += bw + 3.0 * s;
            r
        };
        geo.device_rotate_btn = add_dev_btn("↻", state.device_rotated);
        let dark_lbl = match state.emulate_dark {
            Some(true) => "☾ Mörk",
            Some(false) => "☀ Ljus",
            None => "Tema",
        };
        geo.device_dark_btn = add_dev_btn(dark_lbl, state.emulate_dark.is_some());
        geo.device_motion_btn = add_dev_btn("Rörelse", state.emulate_reduced_motion);
        let xbtn = Rect::new(dbar.x + dbar.w - 22.0 * s, dbar.y + 4.0 * s, 18.0 * s, bar_h - 8.0 * s);
        geo.device_close_btn = xbtn;
        if xbtn.contains(cursor.0, cursor.1) {
            canvas.fill_rect(xbtn.x as i32, xbtn.y as i32, xbtn.w as i32, xbtn.h as i32, theme.console_border);
        }
        fonts.get(ui_bold).draw(canvas, "×", xbtn.x + 5.0 * s, xbtn.y + 13.5 * s, 11.5 * s, theme.console_muted);
    }

    // Right-side header buttons: Close, Dock toggle, Refresh
    let btn_w = 24.0 * s;
    let btn_h = header_h - 8.0 * s;
    let btn_y = panel.y + 4.0 * s;
    let close_r = Rect::new(panel.x + panel.w - btn_w - 6.0 * s, btn_y, btn_w, btn_h);
    let dock_r = Rect::new(close_r.x - btn_w - 4.0 * s, btn_y, btn_w, btn_h);
    let refresh_r = Rect::new(dock_r.x - btn_w - 4.0 * s, btn_y, btn_w, btn_h);
    geo.close_btn = close_r;
    geo.dock_btn = dock_r;
    geo.refresh_btn = refresh_r;
    for r in [refresh_r, dock_r, close_r] {
        if r.contains(cursor.0, cursor.1) {
            canvas.fill_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_border);
        }
    }
    fonts.get(ui_bold).draw(canvas, "↻", refresh_r.x + 6.0 * s, refresh_r.y + 16.0 * s, 13.0 * s, theme.console_text);
    // Crisp geometric dock icon (bottom bar vs right bar)
    {
        let dx = (dock_r.x + 6.0 * s) as i32;
        let dy = (dock_r.y + 5.0 * s) as i32;
        let dw = (12.0 * s).round() as i32;
        let dh = (11.0 * s).round() as i32;
        canvas.stroke_rect(dx, dy, dw, dh, theme.console_text);
        if state.dock == DockSide::Bottom {
            // Show dock-right target preview
            canvas.fill_rect(dx + dw - 4, dy + 1, 3, dh - 2, theme.accent_text);
        } else {
            // Show dock-bottom target preview
            canvas.fill_rect(dx + 1, dy + dh - 4, dw - 2, 3, theme.accent_text);
        }
    }
    fonts.get(ui_bold).draw(canvas, "×", close_r.x + 6.0 * s, close_r.y + 16.0 * s, 13.0 * s, theme.console_text);

    // Tabs
    let err_count = console_lines.iter().filter(|l| l.starts_with('✖')).count();
    let warn_count = console_lines.iter().filter(|l| l.starts_with('⚠')).count();
    let mut tx = lo_btn.x + lo_btn.w + 8.0 * s;
    let tabs_right = refresh_r.x - 6.0 * s;
    for tab in DevToolsTab::ALL {
        let mut title = tab.label().to_string();
        if tab == DevToolsTab::Console && (err_count > 0 || warn_count > 0) {
            title = format!("Console ({})", err_count + warn_count);
        } else if tab == DevToolsTab::Network && !state.net_entries.is_empty() {
            title = format!("Network ({})", state.net_entries.len());
        } else if tab == DevToolsTab::Sources && state.paused.is_some() {
            title = "Sources ●".into();
        }
        let tw = fonts.get(ui_bold).measure(&title, h_sz) + 16.0 * s;
        if tx + tw > tabs_right {
            break;
        }
        let tr = Rect::new(tx, panel.y, tw, header_h);
        let active = state.tab == tab;
        if active {
            canvas.fill_rect(tr.x as i32, (tr.y + tr.h - 2.0 * s) as i32, tr.w as i32, (2.0 * s).max(1.0) as i32, theme.accent);
        } else if tr.contains(cursor.0, cursor.1) {
            canvas.blend_rect(tr.x as i32, tr.y as i32, tr.w as i32, tr.h as i32, theme.console_border, 120);
        }
        let col = if tab == DevToolsTab::Sources && state.paused.is_some() {
            theme.danger
        } else if active {
            theme.accent_text
        } else {
            theme.console_muted
        };
        fonts.get(if active { ui_bold } else { ui }).draw(canvas, &title, tr.x + 8.0 * s, tr.y + 19.0 * s, h_sz, col);
        geo.tabs.push((tab, tr));
        tx += tw + 2.0 * s;
    }

    let body = Rect::new(panel.x, panel.y + header_h + s.max(1.0), panel.w, (panel.h - header_h - s.max(1.0)).max(1.0));
    match state.tab {
        DevToolsTab::Elements => paint_elements_tab(canvas, fonts, state, &mut geo, body, cursor, theme, s, ui, ui_bold, mono, m_sz),
        DevToolsTab::Console => paint_console_tab(canvas, fonts, state, &mut geo, console_lines, body, cursor, theme, s, ui, ui_bold, mono, m_sz),
        DevToolsTab::Network => paint_network_tab(canvas, fonts, state, &mut geo, body, cursor, theme, s, ui, ui_bold, mono, m_sz),
        DevToolsTab::Sources => paint_sources_tab(canvas, fonts, state, &mut geo, body, cursor, theme, s, ui, ui_bold, mono, m_sz),
        DevToolsTab::Application => paint_application_tab(canvas, fonts, state, &mut geo, body, cursor, theme, s, ui, ui_bold, mono, m_sz),
        DevToolsTab::Performance => paint_performance_tab(canvas, fonts, state, &mut geo, timings, body, cursor, theme, s, ui, ui_bold, mono, m_sz),
    }

    state.geo = geo;
}

// ---------------------------------------------------------------------
// Tab 1: Elements (DOM Tree + Styles/Computed + Visual Box Model)

#[allow(clippy::too_many_arguments)]
fn paint_elements_tab(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    state: &DevToolsState,
    geo: &mut DevToolsGeometry,
    body: Rect,
    cursor: (f32, f32),
    theme: &Theme,
    s: f32,
    ui: slop_gfx::FontKey,
    ui_bold: slop_gfx::FontKey,
    mono: slop_gfx::FontKey,
    m_sz: f32,
) {
    let split_x = if body.w > 640.0 * s {
        body.x + (body.w * 0.56).round()
    } else {
        body.x + (body.w * 0.50).round()
    };
    let left = Rect::new(body.x, body.y, (split_x - body.x).max(120.0 * s), body.h);
    let right = Rect::new(split_x + s.max(1.0), body.y, (body.x + body.w - split_x - s.max(1.0)).max(120.0 * s), body.h);
    geo.dom_pane = left;
    geo.style_pane = right;
    canvas.fill_rect(split_x as i32, body.y as i32, s.max(1.0) as i32, body.h as i32, theme.console_border);

    // Left toolbar: DOM filter input + Delete node button
    let bar_h = 26.0 * s;
    canvas.fill_rect(left.x as i32, left.y as i32, left.w as i32, bar_h as i32, theme.console_input_bg);
    canvas.fill_rect(left.x as i32, (left.y + bar_h) as i32, left.w as i32, s.max(1.0) as i32, theme.console_border);
    let del_w = 56.0 * s;
    let del_r = Rect::new(left.x + left.w - del_w - 4.0 * s, left.y + 3.0 * s, del_w, bar_h - 6.0 * s);
    let flt_r = Rect::new(left.x + 6.0 * s, left.y + 3.0 * s, (del_r.x - left.x - 10.0 * s).max(40.0 * s), bar_h - 6.0 * s);
    geo.dom_filter_box = flt_r;
    geo.delete_node_btn = del_r;
    if state.active_input == ActiveInput::DomFilter {
        canvas.fill_rect(flt_r.x as i32, (flt_r.y + flt_r.h - 1.0) as i32, flt_r.w as i32, 1, theme.accent);
    }
    let flt_txt = if state.dom_filter.is_empty() && state.active_input != ActiveInput::DomFilter {
        "Filtrera DOM (tag, #id, .klass, text)…".to_string()
    } else if state.active_input == ActiveInput::DomFilter {
        format!("{}▏", state.dom_filter)
    } else {
        state.dom_filter.clone()
    };
    let flt_col = if state.dom_filter.is_empty() && state.active_input != ActiveInput::DomFilter {
        theme.console_muted
    } else {
        theme.console_text
    };
    fonts.get(ui).draw_clipped(canvas, &flt_txt, flt_r.x + 4.0 * s, flt_r.y + 14.0 * s, 11.5 * s, flt_col, flt_r.x + flt_r.w);

    if del_r.contains(cursor.0, cursor.1) {
        canvas.fill_rect(del_r.x as i32, del_r.y as i32, del_r.w as i32, del_r.h as i32, theme.danger_soft);
    }
    fonts.get(ui).draw_clipped(canvas, "Ta bort", del_r.x + 6.0 * s, del_r.y + 14.0 * s, 11.0 * s, theme.danger, del_r.x + del_r.w);

    // DOM Tree rows
    let visible = state.visible_dom_rows();
    let row_h = 18.0 * s;
    let list_top = left.y + bar_h + 3.0 * s;
    let max_rows = ((left.h - bar_h - 6.0 * s) / row_h).floor().max(1.0) as usize;
    let scroll = state.dom_scroll.min(visible.len().saturating_sub(1));
    let end = (scroll + max_rows).min(visible.len());

    let tag_col = rgb(125, 196, 255);
    let attr_col = rgb(166, 218, 149);
    let val_col = rgb(245, 169, 127);
    let comment_col = rgb(128, 135, 162);

    for (vi, row) in visible[scroll..end].iter().enumerate() {
        let ry = list_top + vi as f32 * row_h;
        let row_rect = Rect::new(left.x, ry, left.w, row_h);
        let selected = state.selected_node == Some(row.node_id);
        if selected {
            canvas.blend_rect(row_rect.x as i32, row_rect.y as i32, row_rect.w as i32, row_rect.h as i32, theme.accent, 65);
        } else if row_rect.contains(cursor.0, cursor.1) {
            canvas.blend_rect(row_rect.x as i32, row_rect.y as i32, row_rect.w as i32, row_rect.h as i32, theme.console_border, 90);
        }

        let indent = (row.depth.min(18) as f32) * 12.0 * s;
        let mut x = left.x + 6.0 * s + indent;
        let base_y = ry + 13.5 * s;
        let max_x = left.x + left.w - 6.0 * s;

        let twisty = if row.child_count > 0 {
            let tw = Rect::new(x, ry, 14.0 * s, row_h);
            let arrow = if state.collapsed.contains(&row.node_id) { "▸" } else { "▾" };
            fonts.get(mono).draw_clipped(canvas, arrow, x + 2.0 * s, base_y, m_sz, theme.console_muted, max_x);
            x += 14.0 * s;
            Some(tw)
        } else {
            x += 14.0 * s;
            None
        };

        match row.kind {
            NodeKind::Element => {
                let open = format!("<{}", row.tag);
                fonts.get(mono).draw_clipped(canvas, &open, x, base_y, m_sz, tag_col, max_x);
                x += fonts.get(mono).measure(&open, m_sz);
                for (k, v) in row.attrs.iter().take(4) {
                    if x >= max_x - 16.0 * s {
                        break;
                    }
                    let ks = format!(" {k}=");
                    fonts.get(mono).draw_clipped(canvas, &ks, x, base_y, m_sz, attr_col, max_x);
                    x += fonts.get(mono).measure(&ks, m_sz);
                    let vs = format!("\"{v}\"");
                    fonts.get(mono).draw_clipped(canvas, &vs, x, base_y, m_sz, val_col, max_x);
                    x += fonts.get(mono).measure(&vs, m_sz);
                }
                let close = if row.child_count > 0 && state.collapsed.contains(&row.node_id) {
                    format!(">…</{}>", row.tag)
                } else {
                    ">".to_string()
                };
                fonts.get(mono).draw_clipped(canvas, &close, x, base_y, m_sz, tag_col, max_x);
                if selected {
                    x += fonts.get(mono).measure(&close, m_sz) + 6.0 * s;
                    fonts.get(mono).draw_clipped(canvas, "== $0", x, base_y, 10.5 * s, theme.console_muted, max_x);
                }
            }
            NodeKind::Text => {
                let txt = format!("\"{}\"", row.text);
                fonts.get(mono).draw_clipped(canvas, &txt, x, base_y, m_sz, theme.console_text, max_x);
            }
            NodeKind::Comment => {
                let txt = format!("<!-- {} -->", row.text);
                fonts.get(mono).draw_clipped(canvas, &txt, x, base_y, m_sz, comment_col, max_x);
            }
            _ => {
                fonts.get(mono).draw_clipped(canvas, &row.tag, x, base_y, m_sz, theme.console_muted, max_x);
            }
        }
        geo.dom_rows.push((row.node_id, row_rect, twisty));
    }

    if visible.is_empty() {
        fonts.get(ui).draw_clipped(canvas, "Ingen DOM laddad än.", left.x + 12.0 * s, list_top + 16.0 * s, 12.0 * s, theme.console_muted, left.x + left.w - 8.0 * s);
    }

    // Right pane: Styles / Computed / Layout+A11y / Changes sub-tabs + Screenshot element button
    canvas.fill_rect(right.x as i32, right.y as i32, right.w as i32, bar_h as i32, theme.console_header);
    canvas.fill_rect(right.x as i32, (right.y + bar_h) as i32, right.w as i32, s.max(1.0) as i32, theme.console_border);
    let inactive_n = state.selected_detail.as_ref().map_or(0, |d| d.inactive_css.len());
    let layout_lbl = if inactive_n > 0 { format!("Layout/A11y ⚠{inactive_n}") } else { "Layout/A11y".into() };
    let changes_lbl = if state.style_changes.is_empty() { "Changes".into() } else { format!("Changes ({})", state.style_changes.len()) };

    let shot_w = 56.0 * s;
    let shot_btn = Rect::new(right.x + right.w - shot_w - 4.0 * s, right.y + 3.0 * s, shot_w, bar_h - 6.0 * s);
    geo.screenshot_node_btn = shot_btn;
    if shot_btn.contains(cursor.0, cursor.1) {
        canvas.blend_rect(shot_btn.x as i32, shot_btn.y as i32, shot_btn.w as i32, shot_btn.h as i32, theme.accent, 80);
    } else {
        canvas.fill_rect(shot_btn.x as i32, shot_btn.y as i32, shot_btn.w as i32, shot_btn.h as i32, theme.console_input_bg);
    }
    fonts.get(ui).draw(canvas, "📷 PNG", shot_btn.x + 6.0 * s, shot_btn.y + 13.5 * s, 10.5 * s, theme.console_text);

    let mut stx = right.x + 4.0 * s;
    let st_max = shot_btn.x - 4.0 * s;
    let mut sub_rects = [Rect::default(); 4];
    for (i, (sub, lbl)) in [
        (StyleSubTab::Styles, "Styles".to_string()),
        (StyleSubTab::Computed, "Computed".to_string()),
        (StyleSubTab::LayoutA11y, layout_lbl),
        (StyleSubTab::Changes, changes_lbl),
    ]
    .into_iter()
    .enumerate()
    {
        let bw = fonts.get(ui_bold).measure(&lbl, 11.0 * s) + 12.0 * s;
        if stx + bw > st_max {
            break;
        }
        let r = Rect::new(stx, right.y, bw, bar_h);
        let active = state.style_subtab == sub;
        if active {
            canvas.fill_rect(r.x as i32, (r.y + r.h - 2.0 * s) as i32, r.w as i32, (2.0 * s).max(1.0) as i32, theme.accent);
        } else if r.contains(cursor.0, cursor.1) {
            canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_border, 120);
        }
        let col = if active {
            theme.accent_text
        } else if sub == StyleSubTab::LayoutA11y && inactive_n > 0 {
            rgb(250, 204, 21)
        } else {
            theme.console_muted
        };
        fonts.get(if active { ui_bold } else { ui }).draw(canvas, &lbl, r.x + 6.0 * s, r.y + 17.0 * s, 11.0 * s, col);
        sub_rects[i] = r;
        stx += bw + 2.0 * s;
    }
    geo.style_mode_styles_btn = sub_rects[0];
    geo.style_mode_computed_btn = sub_rects[1];
    geo.style_mode_layout_btn = sub_rects[2];
    geo.style_mode_changes_btn = sub_rects[3];

    let mut cy = right.y + bar_h + 6.0 * s;
    let rx = right.x + 8.0 * s;
    let rmax = right.x + right.w - 8.0 * s;
    let rbottom = right.y + right.h - 6.0 * s;

    if state.style_subtab == StyleSubTab::Changes {
        // Session CSS Changes Diff tab
        let btn_h = 20.0 * s;
        let copy_r = Rect::new(rx, cy, 86.0 * s, btn_h);
        let clr_r = Rect::new(copy_r.x + copy_r.w + 6.0 * s, cy, 52.0 * s, btn_h);
        geo.changes_copy_btn = copy_r;
        geo.changes_clear_btn = clr_r;
        for (r, lbl, hi) in [(copy_r, "Kopiera CSS", true), (clr_r, "Rensa", false)] {
            if r.contains(cursor.0, cursor.1) {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.accent, 85);
            } else if hi {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.accent, 45);
            } else {
                canvas.fill_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_input_bg);
            }
            fonts.get(ui).draw(canvas, lbl, r.x + 6.0 * s, r.y + 13.5 * s, 10.5 * s, if hi { theme.accent_text } else { theme.console_text });
        }
        cy += btn_h + 8.0 * s;
        if state.style_changes.is_empty() {
            fonts.get(ui).draw_clipped(canvas, "Inga CSS-ändringar gjorda ännu. Redigera inline CSS under Styles eller klicka WCAG-fixen.", rx, cy + 12.0 * s, 11.0 * s, theme.console_muted, rmax);
            return;
        }
        let css = state.format_style_changes_css();
        let lines: Vec<&str> = css.lines().collect();
        let lh = 16.0 * s;
        let scroll = state.style_scroll.min(lines.len().saturating_sub(1));
        for line in lines.iter().skip(scroll) {
            if cy + lh > rbottom {
                break;
            }
            let col = if line.starts_with("  ") { rgb(130, 224, 155) } else { tag_col };
            fonts.get(mono).draw_clipped(canvas, line, rx, cy + 12.0 * s, 11.0 * s, col, rmax);
            cy += lh;
        }
        return;
    }

    let Some(detail) = &state.selected_detail else {
        fonts.get(ui).draw_clipped(canvas, "Välj ett element i DOM-trädet.", right.x + 10.0 * s, right.y + bar_h + 22.0 * s, 12.0 * s, theme.console_muted, right.x + right.w - 8.0 * s);
        return;
    };

    match state.style_subtab {
        StyleSubTab::Styles => {
            // Element selector header
            fonts.get(mono).draw_clipped(canvas, &format!("{} {{", detail.selector), rx, cy + 12.0 * s, m_sz, tag_col, rmax);
            cy += 18.0 * s;

            // Live inline style editor box
            let edit_r = Rect::new(rx, cy, (rmax - rx).max(40.0 * s), 22.0 * s);
            geo.style_edit_box = edit_r;
            canvas.fill_rect(edit_r.x as i32, edit_r.y as i32, edit_r.w as i32, edit_r.h as i32, theme.console_input_bg);
            let ed_border = if state.active_input == ActiveInput::StyleEdit { theme.accent } else { theme.console_border };
            canvas.fill_rect(edit_r.x as i32, (edit_r.y + edit_r.h - 1.0) as i32, edit_r.w as i32, 1, ed_border);
            let edit_disp = if state.active_input == ActiveInput::StyleEdit {
                format!("style=\"{}▏\"", state.style_edit_buf)
            } else if state.style_edit_buf.is_empty() {
                "Klicka för att redigera inline CSS (t.ex. color: red; padding: 8px) + Enter".into()
            } else {
                format!("style=\"{}\"", state.style_edit_buf)
            };
            let edit_col = if state.style_edit_buf.is_empty() && state.active_input != ActiveInput::StyleEdit {
                theme.console_muted
            } else {
                theme.console_prompt
            };
            fonts.get(mono).draw_clipped(canvas, &edit_disp, edit_r.x + 5.0 * s, edit_r.y + 15.0 * s, 11.0 * s, edit_col, edit_r.x + edit_r.w - 4.0 * s);
            cy += 26.0 * s;

            // Inline Inactive CSS alert banner if present
            if !detail.inactive_css.is_empty() && cy + 18.0 * s < rbottom {
                let msg = format!("⚠ {} inaktiv CSS-regel — se fliken Layout/A11y", detail.inactive_css.len());
                canvas.blend_rect(rx as i32, cy as i32, (rmax - rx).max(1.0) as i32, (18.0 * s) as i32, rgb(250, 204, 21), 40);
                fonts.get(ui).draw_clipped(canvas, &msg, rx + 5.0 * s, cy + 13.0 * s, 10.5 * s, rgb(250, 204, 21), rmax - 4.0 * s);
                cy += 22.0 * s;
            }

            // Visual Box Model diagram (Chrome-style nested boxes) if enough vertical room
            if rbottom - cy > 110.0 * s && right.w > 220.0 * s {
                let bm_w = (right.w - 24.0 * s).min(240.0 * s);
                let bm_h = 96.0 * s;
                let bm_x = right.x + (right.w - bm_w) * 0.5;
                paint_box_model_diagram(canvas, fonts, &detail.box_model, Rect::new(bm_x, cy, bm_w, bm_h), theme, s, mono);
                cy += bm_h + 8.0 * s;
            }

            // Inline declarations + key computed styles
            let mut pairs: Vec<(&str, &str, bool)> = Vec::new();
            for (k, v) in &detail.inline_decls {
                pairs.push((k.as_str(), v.as_str(), true));
            }
            for (k, v) in &detail.computed {
                if matches!(
                    k.as_str(),
                    "display" | "position" | "width" | "height" | "color" | "background-color" | "font-family" | "font-size" | "font-weight" | "z-index" | "flex-direction" | "justify-content" | "align-items"
                ) {
                    pairs.push((k.as_str(), v.as_str(), false));
                }
            }
            let line_h = 16.5 * s;
            let scroll = state.style_scroll.min(pairs.len().saturating_sub(1));
            for &(k, v, is_inline) in pairs.iter().skip(scroll) {
                if cy + line_h > rbottom {
                    break;
                }
                let is_inactive = detail.inactive_css.iter().any(|(ik, _)| ik.eq_ignore_ascii_case(k));
                let prefix = if is_inactive { "⚠ " } else if is_inline { "• " } else { "  " };
                let ks = format!("{prefix}{k}: ");
                let kcol = if is_inactive { rgb(250, 204, 21) } else if is_inline { attr_col } else { tag_col };
                fonts.get(mono).draw_clipped(canvas, &ks, rx, cy + 12.0 * s, 11.0 * s, kcol, rmax);
                let kw = fonts.get(mono).measure(&ks, 11.0 * s);
                fonts.get(mono).draw_clipped(canvas, v, rx + kw, cy + 12.0 * s, 11.0 * s, if is_inactive { theme.console_muted } else { theme.console_text }, rmax);
                cy += line_h;
            }
        }
        StyleSubTab::Computed => {
            let line_h = 16.5 * s;
            let scroll = state.style_scroll.min(detail.computed.len().saturating_sub(1));
            for (k, v) in detail.computed.iter().skip(scroll) {
                if cy + line_h > rbottom {
                    break;
                }
                let ks = format!("{k}: ");
                fonts.get(mono).draw_clipped(canvas, &ks, rx, cy + 12.0 * s, 11.0 * s, tag_col, rmax);
                let kw = fonts.get(mono).measure(&ks, 11.0 * s);
                fonts.get(mono).draw_clipped(canvas, v, rx + kw, cy + 12.0 * s, 11.0 * s, theme.console_text, rmax);
                cy += line_h;
            }
        }
        StyleSubTab::LayoutA11y => {
            let lh = 16.0 * s;
            // 1. WCAG Contrast card (with color swatches + 1-click fix button!)
            if let Some(c) = &detail.contrast {
                if cy + 38.0 * s < rbottom {
                    fonts.get(ui_bold).draw_clipped(canvas, "Kontrast (WCAG 2.1)", rx, cy + 12.0 * s, 11.0 * s, theme.accent_text, rmax);
                    cy += 16.0 * s;
                    let sw = (12.0 * s) as i32;
                    canvas.fill_rect(rx as i32, (cy + 2.0 * s) as i32, sw, sw, rgb(c.fg[0], c.fg[1], c.fg[2]));
                    canvas.stroke_rect(rx as i32, (cy + 2.0 * s) as i32, sw, sw, theme.console_border);
                    canvas.fill_rect((rx + 16.0 * s) as i32, (cy + 2.0 * s) as i32, sw, sw, rgb(c.bg[0], c.bg[1], c.bg[2]));
                    canvas.stroke_rect((rx + 16.0 * s) as i32, (cy + 2.0 * s) as i32, sw, sw, theme.console_border);
                    let badge = if c.pass_aaa {
                        format!("{:.2}:1  AAA ✓  AA ✓", c.ratio)
                    } else if c.pass_aa {
                        format!("{:.2}:1  AA ✓", c.ratio)
                    } else {
                        format!("{:.2}:1  FAIL ✖ (kräver {})", c.ratio, if c.large_text { "3.0:1" } else { "4.5:1" })
                    };
                    let bcol = if c.pass_aa { rgb(115, 224, 145) } else { theme.danger };
                    fonts.get(mono).draw_clipped(canvas, &badge, rx + 34.0 * s, cy + 12.5 * s, 11.0 * s, bcol, rmax);
                    cy += 18.0 * s;
                    if let Some(sug) = &c.suggested_fg {
                        let lbl = format!("Applicera förslag: {sug}");
                        let bw = fonts.get(ui).measure(&lbl, 10.5 * s) + 14.0 * s;
                        let fr = Rect::new(rx, cy, bw.min(rmax - rx), 19.0 * s);
                        geo.contrast_fix_btn = fr;
                        if fr.contains(cursor.0, cursor.1) {
                            canvas.blend_rect(fr.x as i32, fr.y as i32, fr.w as i32, fr.h as i32, theme.accent, 110);
                        } else {
                            canvas.blend_rect(fr.x as i32, fr.y as i32, fr.w as i32, fr.h as i32, theme.accent, 55);
                        }
                        fonts.get(ui).draw_clipped(canvas, &lbl, fr.x + 7.0 * s, fr.y + 13.5 * s, 10.5 * s, theme.accent_text, fr.x + fr.w - 4.0 * s);
                        cy += 23.0 * s;
                    }
                    cy += 4.0 * s;
                }
            }
            // 2. Flex/Grid overlay summary + toggle button
            if let Some(lo) = &detail.layout_overlay {
                if cy + 22.0 * s < rbottom {
                    let lbl = format!("⊞ Overlay ({}): {}", lo.kind, if state.show_layout_overlay { "PÅ" } else { "AV" });
                    let bw = fonts.get(ui_bold).measure(&lbl, 10.5 * s) + 12.0 * s;
                    let tr = Rect::new(rx, cy, bw.min(rmax - rx), 19.0 * s);
                    geo.layout_overlay_toggle_btn = tr;
                    canvas.blend_rect(tr.x as i32, tr.y as i32, tr.w as i32, tr.h as i32, rgb(140, 95, 240), if state.show_layout_overlay { 110 } else { 40 });
                    fonts.get(ui_bold).draw_clipped(canvas, &lbl, tr.x + 6.0 * s, tr.y + 13.0 * s, 10.5 * s, rgb(235, 225, 255), tr.x + tr.w - 4.0 * s);
                    cy += 22.0 * s;
                }
            }

            // 3. Scrollable diagnostics list: Inactive CSS + Stacking Context / z-index + Font Inspector
            let mut rows: Vec<(Color, String)> = Vec::new();
            if !detail.inactive_css.is_empty() {
                rows.push((rgb(250, 204, 21), format!("⚠ Inaktiv CSS ({})", detail.inactive_css.len())));
                for (prop, reason) in &detail.inactive_css {
                    rows.push((rgb(250, 204, 21), format!("  {prop}: {reason}")));
                }
                rows.push((theme.console_muted, String::new()));
            }
            rows.push((theme.accent_text, format!("Stacking Context & z-index  (offsetParent: {})", detail.offset_parent)));
            if detail.stacking.is_empty() {
                rows.push((theme.console_muted, "  Inga stacking contexts hittades.".into()));
            } else {
                for st in &detail.stacking {
                    let mark = if st.is_self { "▶ [detta element]" } else { "↳" };
                    let col = if st.is_self { rgb(125, 211, 252) } else { theme.console_text };
                    rows.push((col, format!("  {mark} {}  (z: {}, {})", st.selector, st.z_index, st.reason)));
                }
            }
            rows.push((theme.console_muted, String::new()));
            rows.push((theme.accent_text, "Teckensnitt (Font Inspector)".into()));
            let cget = |k: &str| {
                detail.computed.iter().find(|(p, _)| p == k).map(|(_, v)| v.as_str()).unwrap_or("-")
            };
            rows.push((theme.console_text, format!("  family: {}", cget("font-family"))));
            rows.push((
                theme.console_text,
                format!("  size: {} · weight: {} · line-height: {} · spacing: {}", cget("font-size"), cget("font-weight"), cget("line-height"), cget("letter-spacing")),
            ));
            let web_fonts: Vec<&NetEntry> = state
                .net_entries
                .iter()
                .filter(|e| e.destination.eq_ignore_ascii_case("Font") || e.content_type.starts_with("font/"))
                .collect();
            if !web_fonts.is_empty() {
                rows.push((theme.console_muted, format!("  Laddade webbfonter på sidan ({}):", web_fonts.len())));
                for wf in web_fonts.iter().take(8) {
                    rows.push((attr_col, format!("    • {} ({})", net_short_name(&wf.url), fmt_bytes(wf.bytes))));
                }
            }

            let scroll = state.style_scroll.min(rows.len().saturating_sub(1));
            for (col, text) in rows.iter().skip(scroll) {
                if cy + lh > rbottom {
                    break;
                }
                fonts.get(mono).draw_clipped(canvas, text, rx, cy + 12.0 * s, 10.5 * s, *col, rmax);
                cy += lh;
            }
        }
        StyleSubTab::Changes => {}
    }
}

fn paint_box_model_diagram(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    bm: &crate::devtools_inspect::BoxModel,
    r: Rect,
    _theme: &Theme,
    s: f32,
    mono: slop_gfx::FontKey,
) {
    let fsz = 9.5 * s;
    let draw_box = |c: &mut Canvas, b: Rect, fill: Color, border: Color| {
        c.blend_rect(b.x as i32, b.y as i32, b.w.max(1.0) as i32, b.h.max(1.0) as i32, fill, 75);
        c.fill_rect(b.x as i32, b.y as i32, b.w.max(1.0) as i32, 1, border);
        c.fill_rect(b.x as i32, (b.y + b.h - 1.0) as i32, b.w.max(1.0) as i32, 1, border);
        c.fill_rect(b.x as i32, b.y as i32, 1, b.h.max(1.0) as i32, border);
        c.fill_rect((b.x + b.w - 1.0) as i32, b.y as i32, 1, b.h.max(1.0) as i32, border);
    };
    let inset = |b: Rect, dx: f32, dy: f32| Rect::new(b.x + dx, b.y + dy, (b.w - dx * 2.0).max(10.0), (b.h - dy * 2.0).max(10.0));
    let m_r = r;
    let b_r = inset(m_r, 20.0 * s, 13.0 * s);
    let p_r = inset(b_r, 20.0 * s, 13.0 * s);
    let c_r = inset(p_r, 20.0 * s, 13.0 * s);

    draw_box(canvas, m_r, rgb(246, 178, 107), rgb(210, 145, 80));
    draw_box(canvas, b_r, rgb(255, 229, 153), rgb(215, 190, 110));
    draw_box(canvas, p_r, rgb(147, 196, 125), rgb(115, 165, 95));
    draw_box(canvas, c_r, rgb(111, 168, 220), rgb(80, 135, 195));

    let txt_col = rgb(235, 238, 245);
    let fmt = |v: f32| if v.abs() < 0.05 { "-".to_string() } else { format!("{}", v.round() as i32) };
    // Margin labels
    fonts.get(mono).draw(canvas, "margin", m_r.x + 3.0 * s, m_r.y + 10.0 * s, 8.5 * s, rgb(246, 178, 107));
    fonts.get(mono).draw(canvas, &fmt(bm.margin[0]), m_r.x + m_r.w * 0.5 - 4.0 * s, m_r.y + 10.5 * s, fsz, txt_col);
    fonts.get(mono).draw(canvas, &fmt(bm.margin[2]), m_r.x + m_r.w * 0.5 - 4.0 * s, m_r.y + m_r.h - 2.5 * s, fsz, txt_col);
    fonts.get(mono).draw(canvas, &fmt(bm.margin[3]), m_r.x + 4.0 * s, m_r.y + m_r.h * 0.5 + 3.0 * s, fsz, txt_col);
    fonts.get(mono).draw(canvas, &fmt(bm.margin[1]), m_r.x + m_r.w - 16.0 * s, m_r.y + m_r.h * 0.5 + 3.0 * s, fsz, txt_col);
    // Border labels
    fonts.get(mono).draw(canvas, &fmt(bm.border[0]), b_r.x + b_r.w * 0.5 - 4.0 * s, b_r.y + 10.5 * s, fsz, txt_col);
    fonts.get(mono).draw(canvas, &fmt(bm.border[2]), b_r.x + b_r.w * 0.5 - 4.0 * s, b_r.y + b_r.h - 2.5 * s, fsz, txt_col);
    // Padding labels
    fonts.get(mono).draw(canvas, &fmt(bm.padding[0]), p_r.x + p_r.w * 0.5 - 4.0 * s, p_r.y + 10.5 * s, fsz, txt_col);
    fonts.get(mono).draw(canvas, &fmt(bm.padding[2]), p_r.x + p_r.w * 0.5 - 4.0 * s, p_r.y + p_r.h - 2.5 * s, fsz, txt_col);
    // Center content size
    let center = format!("{} × {}", bm.content_w.round() as i32, bm.content_h.round() as i32);
    let cw = fonts.get(mono).measure(&center, 10.5 * s);
    fonts.get(mono).draw(canvas, &center, c_r.x + (c_r.w - cw) * 0.5, c_r.y + c_r.h * 0.5 + 3.5 * s, 10.5 * s, rgb(255, 255, 255));
}

// ---------------------------------------------------------------------
// Tab 2: Console

#[allow(clippy::too_many_arguments)]
fn paint_console_tab(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    state: &DevToolsState,
    geo: &mut DevToolsGeometry,
    lines: &[String],
    body: Rect,
    cursor: (f32, f32),
    theme: &Theme,
    s: f32,
    ui: slop_gfx::FontKey,
    ui_bold: slop_gfx::FontKey,
    mono: slop_gfx::FontKey,
    m_sz: f32,
) {
    let bar_h = 26.0 * s;
    canvas.fill_rect(body.x as i32, body.y as i32, body.w as i32, bar_h as i32, theme.console_input_bg);
    canvas.fill_rect(body.x as i32, (body.y + bar_h) as i32, body.w as i32, s.max(1.0) as i32, theme.console_border);

    let clear_r = Rect::new(body.x + 6.0 * s, body.y + 3.0 * s, 50.0 * s, bar_h - 6.0 * s);
    geo.console_clear_btn = clear_r;
    if clear_r.contains(cursor.0, cursor.1) {
        canvas.fill_rect(clear_r.x as i32, clear_r.y as i32, clear_r.w as i32, clear_r.h as i32, theme.console_border);
    }
    fonts.get(ui).draw(canvas, "Rensa", clear_r.x + 8.0 * s, clear_r.y + 14.0 * s, 11.0 * s, theme.console_text);

    let mut fx = clear_r.x + clear_r.w + 8.0 * s;
    for flt in ConsoleFilter::ALL {
        let lbl = flt.label();
        let fw = fonts.get(ui).measure(lbl, 11.0 * s) + 14.0 * s;
        let fr = Rect::new(fx, body.y + 3.0 * s, fw, bar_h - 6.0 * s);
        let active = state.console_filter == flt;
        if active {
            canvas.blend_rect(fr.x as i32, fr.y as i32, fr.w as i32, fr.h as i32, theme.accent, 65);
        } else if fr.contains(cursor.0, cursor.1) {
            canvas.fill_rect(fr.x as i32, fr.y as i32, fr.w as i32, fr.h as i32, theme.console_border);
        }
        fonts.get(if active { ui_bold } else { ui }).draw(
            canvas,
            lbl,
            fr.x + 7.0 * s,
            fr.y + 14.0 * s,
            11.0 * s,
            if active { theme.accent_text } else { theme.console_muted },
        );
        geo.console_filters.push((flt, fr));
        fx += fw + 4.0 * s;
    }

    let filtered: Vec<&String> = lines
        .iter()
        .filter(|l| match state.console_filter {
            ConsoleFilter::All => true,
            ConsoleFilter::Errors => l.starts_with('✖'),
            ConsoleFilter::Warnings => l.starts_with('⚠'),
            ConsoleFilter::Info => l.starts_with('ℹ') || l.starts_with('◦'),
        })
        .collect();

    // Flatten multi-line entries (e.g. console.table, console.trace) into individual visual rows while preserving color.
    let mut visual_rows: Vec<(Color, &str)> = Vec::new();
    for line in filtered {
        let color = if line.starts_with('✖') {
            theme.console_error
        } else if line.starts_with('⚠') {
            rgb(245, 194, 80)
        } else if line.starts_with('ℹ') {
            rgb(125, 196, 255)
        } else if line.starts_with('←') || line.starts_with('›') {
            theme.console_prompt
        } else {
            theme.console_text
        };
        for sub in line.split('\n') {
            visual_rows.push((color, sub));
        }
    }

    let input_h = 26.0 * s;
    let out_top = body.y + bar_h + 3.0 * s;
    let out_h = (body.h - bar_h - input_h - 6.0 * s).max(16.0 * s);
    geo.console_body = Rect::new(body.x, out_top, body.w, out_h);

    let line_h = 16.5 * s;
    let rows = (out_h / line_h).floor().max(1.0) as usize;
    let max_scroll = visual_rows.len().saturating_sub(rows);
    let scroll = state.console_scroll.min(max_scroll);
    let end = visual_rows.len().saturating_sub(scroll);
    let start = end.saturating_sub(rows);
    let max_w = body.x + body.w - 10.0 * s;

    for (i, &(color, sub)) in visual_rows[start..end].iter().enumerate() {
        let text: String = sub.chars().take(500).collect();
        let baseline = out_top + line_h * (i as f32 + 0.78);
        fonts.get(mono).draw_clipped(canvas, &text, body.x + 10.0 * s, baseline, m_sz, color, max_w);
    }
    if visual_rows.is_empty() {
        fonts.get(ui).draw_clipped(
            canvas,
            "Inga meddelanden — skriv JavaScript nedan (t.ex. $0, document.title, console.table(...)).",
            body.x + 10.0 * s,
            out_top + 15.0 * s,
            11.5 * s,
            theme.console_muted,
            max_w,
        );
    }

    let input_r = Rect::new(body.x, body.y + body.h - input_h, body.w, input_h);
    geo.console_input_box = input_r;
    canvas.fill_rect(input_r.x as i32, input_r.y as i32, input_r.w as i32, input_r.h as i32, theme.console_input_bg);
    canvas.fill_rect(input_r.x as i32, input_r.y as i32, input_r.w as i32, s.max(1.0) as i32, theme.console_border);
    let caret = if state.active_input == ActiveInput::Console { "▏" } else { "" };
    let prompt = format!("› {}{caret}", state.console_input);
    fonts.get(mono).draw_clipped(canvas, &prompt, input_r.x + 10.0 * s, input_r.y + input_h * 0.68, m_sz, theme.console_prompt, max_w);
}

// ---------------------------------------------------------------------
// Tab 3: Network

#[allow(clippy::too_many_arguments)]
fn paint_network_tab(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    state: &mut DevToolsState,
    geo: &mut DevToolsGeometry,
    body: Rect,
    cursor: (f32, f32),
    theme: &Theme,
    s: f32,
    ui: slop_gfx::FontKey,
    ui_bold: slop_gfx::FontKey,
    mono: slop_gfx::FontKey,
    m_sz: f32,
) {
    let bar_h = 26.0 * s;
    let bar2_h = 24.0 * s;
    canvas.fill_rect(body.x as i32, body.y as i32, body.w as i32, (bar_h + bar2_h) as i32, theme.console_input_bg);
    canvas.fill_rect(body.x as i32, (body.y + bar_h) as i32, body.w as i32, s.max(1.0) as i32, theme.console_border);
    canvas.fill_rect(body.x as i32, (body.y + bar_h + bar2_h) as i32, body.w as i32, s.max(1.0) as i32, theme.console_border);

    let clear_r = Rect::new(body.x + 6.0 * s, body.y + 3.0 * s, 50.0 * s, bar_h - 6.0 * s);
    geo.net_clear_btn = clear_r;
    if clear_r.contains(cursor.0, cursor.1) {
        canvas.fill_rect(clear_r.x as i32, clear_r.y as i32, clear_r.w as i32, clear_r.h as i32, theme.console_border);
    }
    fonts.get(ui).draw(canvas, "Rensa", clear_r.x + 8.0 * s, clear_r.y + 14.0 * s, 11.0 * s, theme.console_text);

    let mut fx = clear_r.x + clear_r.w + 6.0 * s;
    for flt in NetFilter::ALL {
        let lbl = flt.label();
        let fw = fonts.get(ui).measure(lbl, 11.0 * s) + 12.0 * s;
        let fr = Rect::new(fx, body.y + 3.0 * s, fw, bar_h - 6.0 * s);
        let active = state.net_filter == flt;
        if active {
            canvas.blend_rect(fr.x as i32, fr.y as i32, fr.w as i32, fr.h as i32, theme.accent, 65);
        }
        fonts.get(if active { ui_bold } else { ui }).draw(
            canvas,
            lbl,
            fr.x + 6.0 * s,
            fr.y + 14.0 * s,
            11.0 * s,
            if active { theme.accent_text } else { theme.console_muted },
        );
        geo.net_filters.push((flt, fr));
        fx += fw + 3.0 * s;
    }

    // First-party filter toggle pill ("1:a-part")
    let fp_lbl = "1:a-part";
    let fp_w = fonts.get(ui).measure(fp_lbl, 11.0 * s) + 12.0 * s;
    let fp_r = Rect::new(fx + 2.0 * s, body.y + 3.0 * s, fp_w, bar_h - 6.0 * s);
    geo.net_first_party_btn = fp_r;
    if state.net_first_party_only {
        canvas.blend_rect(fp_r.x as i32, fp_r.y as i32, fp_r.w as i32, fp_r.h as i32, rgb(56, 189, 248), 85);
    } else if fp_r.contains(cursor.0, cursor.1) {
        canvas.fill_rect(fp_r.x as i32, fp_r.y as i32, fp_r.w as i32, fp_r.h as i32, theme.console_border);
    }
    fonts.get(if state.net_first_party_only { ui_bold } else { ui }).draw(
        canvas,
        fp_lbl,
        fp_r.x + 6.0 * s,
        fp_r.y + 14.0 * s,
        11.0 * s,
        if state.net_first_party_only { rgb(186, 230, 253) } else { theme.console_muted },
    );
    fx = fp_r.x + fp_r.w + 4.0 * s;

    let search_r = Rect::new(fx + 4.0 * s, body.y + 3.0 * s, (body.x + body.w - fx - 10.0 * s).max(60.0 * s), bar_h - 6.0 * s);
    geo.net_search_box = search_r;
    if state.active_input == ActiveInput::NetSearch {
        canvas.fill_rect(search_r.x as i32, (search_r.y + search_r.h - 1.0) as i32, search_r.w as i32, 1, theme.accent);
    }
    let stxt = if state.net_search.is_empty() && state.active_input != ActiveInput::NetSearch {
        "Filtrera URL…".into()
    } else if state.active_input == ActiveInput::NetSearch {
        format!("{}▏", state.net_search)
    } else {
        state.net_search.clone()
    };
    fonts.get(ui).draw_clipped(
        canvas,
        &stxt,
        search_r.x + 4.0 * s,
        search_r.y + 14.0 * s,
        11.0 * s,
        if state.net_search.is_empty() { theme.console_muted } else { theme.console_text },
        search_r.x + search_r.w,
    );

    let filtered_indices = state.filtered_net_indices();
    let filtered: Vec<(usize, &NetEntry)> = filtered_indices
        .iter()
        .filter_map(|&i| state.net_entries.get(i).map(|e| (i, e)))
        .collect();

    // Secondary Power toolbar: Throttling · Bulk download · Sanitized HAR · Active Rules badge
    let b2y = body.y + bar_h + s.max(1.0);
    let mut bx2 = body.x + 6.0 * s;
    let b2max = body.x + body.w - 6.0 * s;
    let mut draw_pbtn = |lbl: &str, bg: Option<Color>, fg: Color| -> Rect {
        let bw = fonts.get(ui).measure(lbl, 10.5 * s) + 12.0 * s;
        if bx2 + bw > b2max {
            return Rect::default();
        }
        let r = Rect::new(bx2, b2y + 3.0 * s, bw, bar2_h - 6.0 * s);
        if r.contains(cursor.0, cursor.1) {
            canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.accent, 90);
        } else if let Some(col) = bg {
            canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, col, 75);
        } else {
            canvas.fill_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_header);
        }
        fonts.get(ui).draw(canvas, lbl, r.x + 6.0 * s, r.y + 13.0 * s, 10.5 * s, fg);
        bx2 += bw + 5.0 * s;
        r
    };
    let thr = devtools_net::throttle();
    let thr_lbl = format!("Nät: {}", thr.label());
    let (thr_bg, thr_fg) = match thr {
        ThrottleProfile::Online => (None, theme.console_text),
        ThrottleProfile::Offline => (Some(theme.danger), rgb(255, 220, 220)),
        _ => (Some(rgb(245, 194, 80)), rgb(255, 240, 190)),
    };
    geo.net_throttle_btn = draw_pbtn(&thr_lbl, thr_bg, thr_fg);
    let dl_all_lbl = format!("⬇ Alla ({})", filtered.len());
    geo.net_bulk_dl_btn = draw_pbtn(&dl_all_lbl, None, theme.console_text);
    geo.net_har_btn = draw_pbtn("HAR (sanerad)", None, theme.console_text);
    let rule_n = devtools_net::active_rule_count();
    if rule_n > 0 {
        let rlbl = format!("● Regler: {rule_n} (rensa)");
        geo.net_rules_btn = draw_pbtn(&rlbl, Some(theme.accent), theme.accent_text);
    }

    let footer_h = 20.0 * s;
    let top_bars = bar_h + bar2_h + s.max(1.0) * 2.0;
    let content_y = body.y + top_bars;
    let content_h = (body.h - top_bars - footer_h).max(24.0 * s);
    let has_detail = state.net_selected.and_then(|i| state.net_entries.get(i)).is_some();
    let list_w = if has_detail { (body.w * 0.50).max(190.0 * s) } else { body.w };
    let list_r = Rect::new(body.x, content_y, list_w, content_h);
    geo.net_list_pane = list_r;

    // Sortable table header
    let hdr_h = 20.0 * s;
    canvas.fill_rect(list_r.x as i32, list_r.y as i32, list_r.w as i32, hdr_h as i32, theme.console_header);
    canvas.fill_rect(list_r.x as i32, (list_r.y + hdr_h) as i32, list_r.w as i32, s.max(1.0) as i32, theme.console_border);
    let c_status = list_r.x + 6.0 * s;
    let c_method = c_status + 48.0 * s;
    let c_name = c_method + 48.0 * s;
    let c_time = list_r.x + list_r.w - 72.0 * s;
    let c_size = c_time - 66.0 * s;
    let c_type = c_size - 68.0 * s;
    let show_type = c_type > c_name + 80.0 * s;
    let show_size = c_size > c_name + 40.0 * s;
    let name_right = if show_type { c_type } else if show_size { c_size } else { c_time };

    let mut hdr_cols: Vec<(NetSortCol, &str, f32, f32)> = vec![
        (NetSortCol::Status, "Status", c_status, c_method),
        (NetSortCol::Method, "Metod", c_method, c_name),
        (NetSortCol::Name, "Namn", c_name, name_right),
    ];
    if show_type {
        hdr_cols.push((NetSortCol::Type, "Typ", c_type, c_size));
    }
    if show_size {
        hdr_cols.push((NetSortCol::Size, "Storlek", c_size, c_time));
    }
    hdr_cols.push((NetSortCol::Time, "Tid", c_time, list_r.x + list_r.w));

    for (col, label, x0, x1) in hdr_cols {
        let hr = Rect::new(x0 - 4.0 * s, list_r.y, (x1 - x0).max(16.0 * s), hdr_h);
        let active = state.net_sort.filter(|(c, _)| *c == col);
        if hr.contains(cursor.0, cursor.1) {
            canvas.blend_rect(hr.x as i32, hr.y as i32, hr.w as i32, hr.h as i32, theme.console_border, 160);
        }
        let text = match active {
            Some((_, true)) => format!("{label} ▲"),
            Some((_, false)) => format!("{label} ▼"),
            None => label.to_string(),
        };
        let col_color = if active.is_some() { theme.accent_text } else { theme.console_muted };
        fonts.get(ui_bold).draw_clipped(canvas, &text, x0, list_r.y + 14.0 * s, 10.5 * s, col_color, x1 - 4.0 * s);
        geo.net_col_headers.push((col, hr));
    }

    let row_h = 18.0 * s;
    let max_rows = ((list_r.h - hdr_h) / row_h).floor().max(1.0) as usize;
    let scroll = state.net_scroll.min(filtered.len().saturating_sub(1));
    let end = (scroll + max_rows).min(filtered.len());
    let max_end_ms = filtered.iter().map(|(_, e)| e.start_ms + e.elapsed_ms).fold(1.0f64, f64::max);

    for (vi, &(orig_idx, e)) in filtered[scroll..end].iter().enumerate() {
        let ry = list_r.y + hdr_h + vi as f32 * row_h;
        let rr = Rect::new(list_r.x, ry, list_r.w, row_h);
        if state.net_selected == Some(orig_idx) {
            canvas.blend_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.accent, 65);
        } else if vi % 2 == 1 {
            canvas.blend_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.console_header, 90);
        }
        let base_y = ry + 13.0 * s;
        let (st_txt, st_col) = if e.blocked {
            ("BLK".into(), theme.danger)
        } else if let Some(code) = e.status {
            let col = if code >= 400 {
                theme.danger
            } else if code >= 300 {
                rgb(245, 194, 80)
            } else {
                rgb(129, 201, 149)
            };
            (code.to_string(), col)
        } else {
            ("ERR".into(), theme.danger)
        };
        fonts.get(mono).draw_clipped(canvas, &st_txt, c_status, base_y, 11.0 * s, st_col, c_method - 4.0 * s);
        fonts.get(mono).draw_clipped(canvas, &e.method, c_method, base_y, 11.0 * s, theme.console_muted, c_name - 4.0 * s);
        let short_name = e.url.rsplit('/').find(|p| !p.is_empty()).unwrap_or(&e.url);
        let name_end = if c_type > c_name + 80.0 * s { c_type - 6.0 * s } else { c_size - 6.0 * s };
        fonts.get(mono).draw_clipped(canvas, short_name, c_name, base_y, 11.0 * s, theme.console_text, name_end);
        if c_type > c_name + 80.0 * s {
            fonts.get(mono).draw_clipped(canvas, &e.destination, c_type, base_y, 10.5 * s, theme.console_muted, c_size - 4.0 * s);
        }
        if c_size > c_name + 40.0 * s {
            let sz = if e.cached { "cache".into() } else { fmt_bytes(e.bytes) };
            fonts.get(mono).draw_clipped(canvas, &sz, c_size, base_y, 10.5 * s, theme.console_muted, c_time - 4.0 * s);
        }
        // Mini waterfall bar behind time column
        let bar_w = 56.0 * s;
        let bx = c_time + (e.start_ms / max_end_ms) as f32 * bar_w * 0.5;
        let bw = ((e.elapsed_ms / max_end_ms) as f32 * bar_w).max(3.0 * s).min(bar_w);
        canvas.blend_rect(bx as i32, (ry + 4.0 * s) as i32, bw as i32, (row_h - 8.0 * s) as i32, theme.accent, 65);
        fonts.get(mono).draw_clipped(canvas, &format!("{:.0} ms", e.elapsed_ms), c_time, base_y, 10.5 * s, theme.console_text, list_r.x + list_r.w - 4.0 * s);
        geo.net_rows.push((orig_idx, rr));
    }

    // Detail side pane (Headers / Preview / Response / Edit & Resend / Mock + Actions)
    let selected_entry = state.net_selected.and_then(|i| state.net_entries.get(i)).cloned();
    if let Some(entry) = selected_entry {
        let dr = Rect::new(list_r.x + list_r.w + s.max(1.0), content_y, (body.w - list_r.w - s.max(1.0)).max(120.0 * s), content_h);
        geo.net_detail_pane = dr;
        canvas.fill_rect((dr.x - s.max(1.0)) as i32, dr.y as i32, s.max(1.0) as i32, dr.h as i32, theme.console_border);
        canvas.fill_rect(dr.x as i32, dr.y as i32, dr.w as i32, hdr_h as i32, theme.console_header);
        let x_btn = Rect::new(dr.x + dr.w - 22.0 * s, dr.y, 20.0 * s, hdr_h);
        geo.net_detail_close_btn = x_btn;
        let mut dtx = dr.x + 4.0 * s;
        let dt_max = x_btn.x - 4.0 * s;
        let mut dt_rects = [Rect::default(); 5];
        for (i, (tab, lbl)) in [
            (NetDetailTab::Headers, "Headers"),
            (NetDetailTab::Preview, "Preview"),
            (NetDetailTab::Response, "Response"),
            (NetDetailTab::EditResend, "Edit/Resend"),
            (NetDetailTab::Mock, "Mock"),
        ]
        .into_iter()
        .enumerate()
        {
            let bw = fonts.get(ui_bold).measure(lbl, 10.5 * s) + 10.0 * s;
            if dtx + bw > dt_max {
                break;
            }
            let btn = Rect::new(dtx, dr.y, bw, hdr_h);
            let active = state.net_detail_tab == tab;
            if active {
                canvas.fill_rect(btn.x as i32, (btn.y + btn.h - 2.0 * s) as i32, btn.w as i32, (2.0 * s).max(1.0) as i32, theme.accent);
            } else if btn.contains(cursor.0, cursor.1) {
                canvas.blend_rect(btn.x as i32, btn.y as i32, btn.w as i32, btn.h as i32, theme.console_border, 120);
            }
            fonts.get(if active { ui_bold } else { ui }).draw(canvas, lbl, btn.x + 5.0 * s, btn.y + 14.0 * s, 10.5 * s, if active { theme.accent_text } else { theme.console_muted });
            dt_rects[i] = btn;
            dtx += bw + 1.0 * s;
        }
        geo.net_detail_headers_btn = dt_rects[0];
        geo.net_detail_preview_btn = dt_rects[1];
        geo.net_detail_response_btn = dt_rects[2];
        geo.net_detail_edit_btn = dt_rects[3];
        geo.net_detail_mock_btn = dt_rects[4];
        if x_btn.contains(cursor.0, cursor.1) {
            canvas.fill_rect(x_btn.x as i32, x_btn.y as i32, x_btn.w as i32, x_btn.h as i32, theme.console_border);
        }
        fonts.get(ui_bold).draw(canvas, "×", x_btn.x + 5.0 * s, x_btn.y + 14.0 * s, 12.0 * s, theme.console_muted);

        // Action bar (Download, Open, URL, cURL, fetch, Block, Copy text)
        let act_h = 24.0 * s;
        let act_y = dr.y + hdr_h;
        canvas.fill_rect(dr.x as i32, act_y as i32, dr.w as i32, act_h as i32, theme.console_input_bg);
        canvas.fill_rect(dr.x as i32, (act_y + act_h - s.max(1.0)) as i32, dr.w as i32, s.max(1.0) as i32, theme.console_border);
        let mut ax = dr.x + 6.0 * s;
        let mut draw_act = |lbl: &str, highlight: bool, danger: bool| -> Rect {
            let bw = fonts.get(ui).measure(lbl, 10.0 * s) + 10.0 * s;
            if ax + bw > dr.x + dr.w - 4.0 * s {
                return Rect::default();
            }
            let r = Rect::new(ax, act_y + 3.0 * s, bw, act_h - 6.0 * s);
            if r.contains(cursor.0, cursor.1) {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, if danger { theme.danger } else { theme.accent }, 95);
            } else if highlight {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.accent, 45);
            } else if danger {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.danger, 40);
            } else {
                canvas.fill_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_header);
            }
            fonts.get(ui).draw(
                canvas,
                lbl,
                r.x + 5.0 * s,
                r.y + 13.0 * s,
                10.0 * s,
                if highlight { theme.accent_text } else if danger { theme.danger } else { theme.console_text },
            );
            ax += bw + 3.0 * s;
            r
        };
        geo.net_detail_download_btn = draw_act("⬇ Spara", true, false);
        geo.net_detail_open_btn = draw_act("↗ Flik", false, false);
        geo.net_detail_copy_url_btn = draw_act("URL", false, false);
        geo.net_detail_curl_btn = draw_act("cURL", false, false);
        geo.net_detail_fetch_btn = draw_act("fetch", false, false);
        geo.net_detail_block_btn = draw_act("Blockera", false, true);
        geo.net_detail_copy_body_btn = if entry.body_preview.is_some() {
            draw_act("Text", false, false)
        } else {
            Rect::default()
        };

        let cr = Rect::new(dr.x, act_y + act_h, dr.w, (dr.h - hdr_h - act_h).max(1.0));
        let mut detail_lines: Vec<String> = Vec::new();
        let mut rendered_visual = false;
        match state.net_detail_tab {
            NetDetailTab::Headers => {
                detail_lines.push(format!("URL: {}", entry.url));
                detail_lines.push(format!("Method: {}", entry.method));
                detail_lines.push(format!(
                    "Status: {}",
                    entry.status.map(|c| c.to_string()).or_else(|| entry.error.clone()).unwrap_or_else(|| "blocked".into())
                ));
                detail_lines.push(format!("Type: {} ({})", entry.destination, entry.content_type));
                detail_lines.push(format!("Size: {} · Time: {:.1} ms{}", fmt_bytes(entry.bytes), entry.elapsed_ms, if entry.cached { " (cached)" } else { "" }));
                if !entry.referrer.is_empty() {
                    detail_lines.push(format!("Referrer: {}", entry.referrer));
                }
                detail_lines.push("--- Response Headers ---".into());
                for (k, v) in &entry.headers {
                    detail_lines.push(format!("{k}: {v}"));
                }
            }
            NetDetailTab::Preview => {
                if entry_is_image(&entry) {
                    if let Some(raw) = &entry.raw_body {
                        let key = (entry.url.clone(), raw.len());
                        let cache_hit = state.net_preview_cache.as_ref().is_some_and(|c| c.key == key);
                        if !cache_hit {
                            state.net_preview_cache = decode_net_preview(&entry.url, &entry.content_type, raw);
                        }
                        if let Some(prev) = state.net_preview_cache.as_mut()
                            && prev.natural_w > 0
                            && prev.natural_h > 0
                        {
                            let pad = 10.0 * s;
                            let info_h = 36.0 * s;
                            let avail_w = (cr.w - pad * 2.0).max(16.0);
                            let avail_h = (cr.h - pad * 2.0 - info_h).max(16.0);
                            let nw = prev.natural_w as f32;
                            let nh = prev.natural_h as f32;
                            // Fit inside available space; keep crisp 1:1 device pixels for small icons unless upscaling tiny SVGs.
                            let max_scale = if prev.format == "SVG" { (avail_w / nw).min(avail_h / nh).min(4.0 * s) } else { 1.0f32.max(s) };
                            let fit = (avail_w / nw).min(avail_h / nh).min(max_scale);
                            let dw = (nw * fit).round().max(1.0) as u32;
                            let dh = (nh * fit).round().max(1.0) as u32;
                            if prev.scaled_key != (dw, dh) {
                                prev.scaled_rgba = scale_rgba_bilinear(&prev.image.rgba, prev.image.width, prev.image.height, dw, dh);
                                prev.scaled_key = (dw, dh);
                            }
                            let ix = (cr.x + (cr.w - dw as f32) * 0.5).round() as i32;
                            let iy = (cr.y + pad + (avail_h - dh as f32) * 0.5).round() as i32;
                            paint_checkerboard(canvas, ix, iy, dw as i32, dh as i32, (8.0 * s).round().max(4.0) as i32);
                            canvas.draw_rgba(&prev.scaled_rgba, dw as usize, dh as usize, ix, iy, 255);
                            canvas.stroke_rect(ix - 1, iy - 1, dw as i32 + 2, dh as i32 + 2, theme.console_border);

                            let meta_y = (iy + dh as i32) as f32 + 16.0 * s;
                            let anim_note = if prev.frames > 1 { format!(" · {} bildrutor", prev.frames) } else { String::new() };
                            let meta = format!("{} × {} px · {} · {}{}", prev.natural_w, prev.natural_h, prev.format, fmt_bytes(entry.bytes), anim_note);
                            fonts.get(ui_bold).draw_clipped(canvas, &meta, cr.x + pad, meta_y, 11.0 * s, theme.console_text, cr.x + cr.w - pad);
                            let sub = format!("{} · {}", net_short_name(&entry.url), if entry.content_type.is_empty() { "image" } else { &entry.content_type });
                            fonts.get(mono).draw_clipped(canvas, &sub, cr.x + pad, meta_y + 15.0 * s, 10.0 * s, theme.console_muted, cr.x + cr.w - pad);
                            rendered_visual = true;
                        } else {
                            let fmt = detect_binary_format(&entry.content_type, raw);
                            detail_lines.push(format!("Kunde inte förhandsvisa bild ({fmt}, {})", fmt_bytes(raw.len())));
                            detail_lines.push("Klicka '⬇ Ladda ner' eller '↗ Ny flik' ovan.".into());
                            detail_lines.push(String::new());
                            detail_lines.extend(format_hex_dump(raw, 4096));
                        }
                    } else {
                        detail_lines.push("(Bilden finns inte längre i minnescachen)".into());
                        detail_lines.push("Klicka '⬇ Ladda ner' för att hämta och spara den, eller '↗ Ny flik' för att visa den.".into());
                    }
                } else if entry_is_json(&entry)
                    && let Some(preview) = &entry.body_preview
                {
                    if let Some(root) = crate::devtools_inspect::parse_json(preview) {
                        paint_json_tree(
                            canvas,
                            fonts,
                            &root,
                            &state.net_json_collapsed,
                            state.net_detail_scroll,
                            cr,
                            cursor,
                            theme,
                            s,
                            mono,
                            m_sz - 0.5 * s,
                            &mut geo.net_json_toggles,
                        );
                        rendered_visual = true;
                    } else {
                        let pretty = pretty_json(preview);
                        for line in pretty.lines().take(600) {
                            detail_lines.push(line.chars().take(240).collect());
                        }
                    }
                } else if let Some(preview) = &entry.body_preview {
                    for line in preview.lines().take(500) {
                        detail_lines.push(line.chars().take(240).collect());
                    }
                } else if let Some(raw) = &entry.raw_body {
                    let fmt = detect_binary_format(&entry.content_type, raw);
                    detail_lines.push(format!("Binär resurs: {fmt} · {}", fmt_bytes(raw.len())));
                    if !entry.content_type.is_empty() {
                        detail_lines.push(format!("Content-Type: {}", entry.content_type));
                    }
                    detail_lines.push("Klicka '⬇ Ladda ner' ovan för att spara filen.".into());
                    detail_lines.push("--- Hex-dump (första 4 kB) ---".into());
                    detail_lines.extend(format_hex_dump(raw, 4096));
                } else {
                    detail_lines.push("(Ingen sparad svarskropp för denna resurs)".into());
                    detail_lines.push("Resursen kan vara 304/streamad/blockerad eller större än 4 MB.".into());
                    detail_lines.push("Klicka '⬇ Ladda ner' eller '↗ Ny flik' för att hämta den.".into());
                }
            }
            NetDetailTab::Response => {
                if let Some(preview) = &entry.body_preview {
                    for line in preview.lines().take(500) {
                        detail_lines.push(line.chars().take(240).collect());
                    }
                } else if let Some(raw) = &entry.raw_body {
                    let fmt = detect_binary_format(&entry.content_type, raw);
                    if entry_is_image(&entry) {
                        detail_lines.push(format!("Binär bild ({fmt}, {}) — byt till fliken Preview för förhandsvisning, eller klicka '⬇ Ladda ner'.", fmt_bytes(raw.len())));
                    } else {
                        detail_lines.push(format!("Binär data ({fmt}, {}) — klicka '⬇ Ladda ner' för att spara.", fmt_bytes(raw.len())));
                    }
                    detail_lines.push("--- Hex-dump (första 4 kB) ---".into());
                    detail_lines.extend(format_hex_dump(raw, 4096));
                } else {
                    detail_lines.push("(Ingen sparad svarskropp för denna resurs)".into());
                    detail_lines.push("Klicka '⬇ Spara' eller '↗ Flik' för att hämta den.".into());
                }
            }
            NetDetailTab::EditResend => {
                let draft = state.resend_draft.get_or_insert_with(|| EditResendDraft::from_entry(&entry)).clone();
                let mut fy = cr.y + 6.0 * s;
                let fx0 = cr.x + 8.0 * s;
                let fw = (cr.w - 16.0 * s).max(60.0 * s);
                // Method + URL + Send row
                let m_r = Rect::new(fx0, fy, 56.0 * s, 22.0 * s);
                let send_w = 78.0 * s;
                let send_r = Rect::new(fx0 + fw - send_w, fy, send_w, 22.0 * s);
                let url_r = Rect::new(m_r.x + m_r.w + 4.0 * s, fy, (send_r.x - (m_r.x + m_r.w) - 8.0 * s).max(40.0 * s), 22.0 * s);
                geo.resend_method_btn = m_r;
                geo.resend_url_box = url_r;
                geo.resend_send_btn = send_r;
                canvas.fill_rect(m_r.x as i32, m_r.y as i32, m_r.w as i32, m_r.h as i32, theme.console_header);
                canvas.stroke_rect(m_r.x as i32, m_r.y as i32, m_r.w as i32, m_r.h as i32, theme.console_border);
                fonts.get(ui_bold).draw(canvas, &draft.method, m_r.x + 8.0 * s, m_r.y + 15.0 * s, 11.0 * s, theme.accent_text);
                canvas.fill_rect(url_r.x as i32, url_r.y as i32, url_r.w as i32, url_r.h as i32, theme.console_input_bg);
                canvas.stroke_rect(url_r.x as i32, url_r.y as i32, url_r.w as i32, url_r.h as i32, if state.active_input == ActiveInput::ResendUrl { theme.accent } else { theme.console_border });
                let udisp = if state.active_input == ActiveInput::ResendUrl { format!("{}▏", draft.url) } else { draft.url.clone() };
                fonts.get(mono).draw_clipped(canvas, &udisp, url_r.x + 5.0 * s, url_r.y + 15.0 * s, 10.5 * s, theme.console_text, url_r.x + url_r.w - 4.0 * s);
                canvas.blend_rect(send_r.x as i32, send_r.y as i32, send_r.w as i32, send_r.h as i32, theme.accent, if send_r.contains(cursor.0, cursor.1) { 150 } else { 95 });
                fonts.get(ui_bold).draw(canvas, "▶ Skicka", send_r.x + 12.0 * s, send_r.y + 15.0 * s, 11.0 * s, rgb(255, 255, 255));
                fy += 28.0 * s;

                // Headers box
                fonts.get(ui).draw(canvas, "Headers (Namn: Värde per rad)", fx0, fy + 10.0 * s, 10.0 * s, theme.console_muted);
                fy += 14.0 * s;
                let hh = ((cr.h - 90.0 * s) * 0.45).clamp(38.0 * s, 90.0 * s);
                let hr = Rect::new(fx0, fy, fw, hh);
                geo.resend_headers_box = hr;
                canvas.fill_rect(hr.x as i32, hr.y as i32, hr.w as i32, hr.h as i32, theme.console_input_bg);
                canvas.stroke_rect(hr.x as i32, hr.y as i32, hr.w as i32, hr.h as i32, if state.active_input == ActiveInput::ResendHeaders { theme.accent } else { theme.console_border });
                let htext = if state.active_input == ActiveInput::ResendHeaders { format!("{}▏", draft.headers) } else { draft.headers.clone() };
                for (li, line) in htext.lines().take(5).enumerate() {
                    fonts.get(mono).draw_clipped(canvas, line, hr.x + 5.0 * s, hr.y + 13.0 * s + li as f32 * 14.0 * s, 10.0 * s, theme.console_text, hr.x + hr.w - 4.0 * s);
                }
                fy += hh + 8.0 * s;

                // Body box
                if fy + 36.0 * s < cr.y + cr.h {
                    fonts.get(ui).draw(canvas, "Body (för POST/PUT/PATCH)", fx0, fy + 10.0 * s, 10.0 * s, theme.console_muted);
                    fy += 14.0 * s;
                    let bh = (cr.y + cr.h - fy - 20.0 * s).max(28.0 * s);
                    let br = Rect::new(fx0, fy, fw, bh);
                    geo.resend_body_box = br;
                    canvas.fill_rect(br.x as i32, br.y as i32, br.w as i32, br.h as i32, theme.console_input_bg);
                    canvas.stroke_rect(br.x as i32, br.y as i32, br.w as i32, br.h as i32, if state.active_input == ActiveInput::ResendBody { theme.accent } else { theme.console_border });
                    let btext = if state.active_input == ActiveInput::ResendBody {
                        format!("{}▏", draft.body)
                    } else if draft.body.is_empty() {
                        "{\"exempel\": true}".into()
                    } else {
                        draft.body.clone()
                    };
                    let bcol = if draft.body.is_empty() && state.active_input != ActiveInput::ResendBody { theme.console_muted } else { theme.console_text };
                    for (li, line) in btext.lines().take(6).enumerate() {
                        fonts.get(mono).draw_clipped(canvas, line, br.x + 5.0 * s, br.y + 13.0 * s + li as f32 * 14.0 * s, 10.0 * s, bcol, br.x + br.w - 4.0 * s);
                    }
                    if !draft.status_msg.is_empty() {
                        fonts.get(ui).draw_clipped(canvas, &draft.status_msg, fx0, br.y + br.h + 14.0 * s, 10.5 * s, theme.accent_text, fx0 + fw);
                    }
                }
                rendered_visual = true;
            }
            NetDetailTab::Mock => {
                let draft = state.mock_draft.get_or_insert_with(|| MockDraft::from_entry(&entry)).clone();
                let mut fy = cr.y + 6.0 * s;
                let fx0 = cr.x + 8.0 * s;
                let fw = (cr.w - 16.0 * s).max(60.0 * s);

                // Pattern input
                fonts.get(ui).draw(canvas, "URL-mönster (delsträng eller * wildcard)", fx0, fy + 10.0 * s, 10.0 * s, theme.console_muted);
                fy += 14.0 * s;
                let pr = Rect::new(fx0, fy, fw, 21.0 * s);
                geo.mock_pattern_box = pr;
                canvas.fill_rect(pr.x as i32, pr.y as i32, pr.w as i32, pr.h as i32, theme.console_input_bg);
                canvas.stroke_rect(pr.x as i32, pr.y as i32, pr.w as i32, pr.h as i32, if state.active_input == ActiveInput::MockPattern { theme.accent } else { theme.console_border });
                let pdisp = if state.active_input == ActiveInput::MockPattern { format!("{}▏", draft.pattern) } else { draft.pattern.clone() };
                fonts.get(mono).draw_clipped(canvas, &pdisp, pr.x + 5.0 * s, pr.y + 14.5 * s, 10.5 * s, theme.console_text, pr.x + pr.w - 4.0 * s);
                fy += 26.0 * s;

                // Status + Delay + Content-Type row
                let st_w = 54.0 * s;
                let dl_w = 62.0 * s;
                let sr = Rect::new(fx0, fy, st_w, 21.0 * s);
                let dr_box = Rect::new(sr.x + sr.w + 4.0 * s, fy, dl_w, 21.0 * s);
                let ctr = Rect::new(dr_box.x + dr_box.w + 4.0 * s, fy, (fw - st_w - dl_w - 8.0 * s).max(50.0 * s), 21.0 * s);
                geo.mock_status_box = sr;
                geo.mock_delay_box = dr_box;
                geo.mock_ct_box = ctr;
                for (r, inp, txt, lbl) in [
                    (sr, ActiveInput::MockStatus, &draft.status, "Status"),
                    (dr_box, ActiveInput::MockDelay, &draft.delay_ms, "ms"),
                    (ctr, ActiveInput::MockContentType, &draft.content_type, "Content-Type"),
                ] {
                    canvas.fill_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_input_bg);
                    canvas.stroke_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, if state.active_input == inp { theme.accent } else { theme.console_border });
                    let disp = if state.active_input == inp { format!("{txt}▏") } else if txt.is_empty() { lbl.into() } else { format!("{txt}") };
                    fonts.get(mono).draw_clipped(canvas, &disp, r.x + 5.0 * s, r.y + 14.5 * s, 10.0 * s, theme.console_text, r.x + r.w - 4.0 * s);
                }
                fy += 26.0 * s;

                // Mock body box
                let btn_row_h = 24.0 * s;
                let bh = (cr.y + cr.h - fy - btn_row_h - 10.0 * s).max(28.0 * s);
                let br = Rect::new(fx0, fy, fw, bh);
                geo.mock_body_box = br;
                canvas.fill_rect(br.x as i32, br.y as i32, br.w as i32, br.h as i32, theme.console_input_bg);
                canvas.stroke_rect(br.x as i32, br.y as i32, br.w as i32, br.h as i32, if state.active_input == ActiveInput::MockBody { theme.accent } else { theme.console_border });
                let btext = if state.active_input == ActiveInput::MockBody { format!("{}▏", draft.body) } else { draft.body.clone() };
                for (li, line) in btext.lines().take(6).enumerate() {
                    fonts.get(mono).draw_clipped(canvas, line, br.x + 5.0 * s, br.y + 13.0 * s + li as f32 * 14.0 * s, 10.0 * s, theme.console_text, br.x + br.w - 4.0 * s);
                }
                fy += bh + 6.0 * s;

                let save_r = Rect::new(fx0, fy, 112.0 * s, 21.0 * s);
                let clr_r = Rect::new(save_r.x + save_r.w + 6.0 * s, fy, 88.0 * s, 21.0 * s);
                geo.mock_save_btn = save_r;
                geo.mock_clear_btn = clr_r;
                canvas.blend_rect(save_r.x as i32, save_r.y as i32, save_r.w as i32, save_r.h as i32, theme.accent, if save_r.contains(cursor.0, cursor.1) { 150 } else { 95 });
                fonts.get(ui_bold).draw(canvas, "✓ Aktivera mock", save_r.x + 8.0 * s, save_r.y + 14.5 * s, 10.5 * s, rgb(255, 255, 255));
                canvas.fill_rect(clr_r.x as i32, clr_r.y as i32, clr_r.w as i32, clr_r.h as i32, theme.console_header);
                fonts.get(ui).draw(canvas, "Rensa regler", clr_r.x + 8.0 * s, clr_r.y + 14.5 * s, 10.5 * s, theme.console_text);
                rendered_visual = true;
            }
        }
        if !rendered_visual {
            let lh = 16.0 * s;
            let dscroll = state.net_detail_scroll.min(detail_lines.len().saturating_sub(1));
            let mut dy = cr.y + 4.0 * s;
            for line in detail_lines.iter().skip(dscroll) {
                if dy + lh > cr.y + cr.h {
                    break;
                }
                fonts.get(mono).draw_clipped(canvas, line, cr.x + 8.0 * s, dy + 12.0 * s, m_sz - 0.5 * s, theme.console_text, cr.x + cr.w - 6.0 * s);
                dy += lh;
            }
        }
    }

    // Summary footer
    let fy = body.y + body.h - footer_h;
    canvas.fill_rect(body.x as i32, fy as i32, body.w as i32, footer_h as i32, theme.console_header);
    canvas.fill_rect(body.x as i32, fy as i32, body.w as i32, s.max(1.0) as i32, theme.console_border);
    let total_bytes: usize = filtered.iter().map(|(_, e)| e.bytes).sum();
    let summary = format!("{} requests · {} transferred · Finish: {:.0} ms", filtered.len(), fmt_bytes(total_bytes), max_end_ms);
    fonts.get(ui).draw_clipped(canvas, &summary, body.x + 10.0 * s, fy + 14.0 * s, 11.0 * s, theme.console_muted, body.x + body.w - 8.0 * s);
}

// ---------------------------------------------------------------------
// Tab 4: Sources / JS Debugger

#[allow(clippy::too_many_arguments)]
fn paint_sources_tab(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    state: &DevToolsState,
    geo: &mut DevToolsGeometry,
    body: Rect,
    cursor: (f32, f32),
    theme: &Theme,
    s: f32,
    ui: slop_gfx::FontKey,
    ui_bold: slop_gfx::FontKey,
    mono: slop_gfx::FontKey,
    m_sz: f32,
) {
    let bar_h = 26.0 * s;
    canvas.fill_rect(body.x as i32, body.y as i32, body.w as i32, bar_h as i32, theme.console_input_bg);
    canvas.fill_rect(body.x as i32, (body.y + bar_h) as i32, body.w as i32, s.max(1.0) as i32, theme.console_border);

    // Debugger control toolbar
    let mut bx = body.x + 6.0 * s;
    let paused = state.paused.is_some();
    let resume_lbl = if paused { "▶ Fortsätt (F8)" } else { "⏸ Pausa" };
    let btns = [
        (resume_lbl, true, paused),
        ("⤵ Steg över (F10)", paused, false),
        ("↓ Steg in (F11)", paused, false),
        ("↑ Steg ut", paused, false),
        (if state.pause_on_exceptions { "● Pausa vid fel" } else { "○ Pausa vid fel" }, true, state.pause_on_exceptions),
    ];
    let mut rects = [Rect::default(); 5];
    for (i, (lbl, enabled, highlight)) in btns.iter().enumerate() {
        let bw = fonts.get(ui).measure(lbl, 11.0 * s) + 12.0 * s;
        let br = Rect::new(bx, body.y + 3.0 * s, bw, bar_h - 6.0 * s);
        if *highlight {
            canvas.blend_rect(br.x as i32, br.y as i32, br.w as i32, br.h as i32, theme.accent, 75);
        } else if *enabled && br.contains(cursor.0, cursor.1) {
            canvas.fill_rect(br.x as i32, br.y as i32, br.w as i32, br.h as i32, theme.console_border);
        }
        let col = if !*enabled {
            theme.console_muted
        } else if *highlight {
            theme.accent_text
        } else {
            theme.console_text
        };
        fonts.get(ui).draw(canvas, lbl, br.x + 6.0 * s, br.y + 14.0 * s, 11.0 * s, col);
        rects[i] = br;
        bx += bw + 4.0 * s;
    }
    geo.dbg_resume_btn = rects[0];
    geo.dbg_step_over_btn = rects[1];
    geo.dbg_step_into_btn = rects[2];
    geo.dbg_step_out_btn = rects[3];
    geo.dbg_pause_exc_btn = rects[4];

    if let Some(p) = &state.paused {
        let status = format!("Pausad: {}", p.reason);
        fonts.get(ui_bold).draw_clipped(canvas, &status, bx + 6.0 * s, body.y + 17.0 * s, 11.0 * s, theme.danger, body.x + body.w - 8.0 * s);
    }

    let cy = body.y + bar_h + s.max(1.0);
    let ch = (body.h - bar_h - s.max(1.0)).max(24.0 * s);
    let left_w = (body.w * 0.22).clamp(110.0 * s, 210.0 * s);
    let right_w = (body.w * 0.28).clamp(140.0 * s, 280.0 * s);
    let mid_w = (body.w - left_w - right_w).max(120.0 * s);

    let left = Rect::new(body.x, cy, left_w, ch);
    let mid = Rect::new(left.x + left.w + s.max(1.0), cy, mid_w - s.max(1.0), ch);
    let right = Rect::new(mid.x + mid.w + s.max(1.0), cy, (body.x + body.w - mid.x - mid.w - s.max(1.0)).max(80.0 * s), ch);
    geo.src_list_pane = left;
    geo.src_code_pane = mid;
    geo.src_side_pane = right;
    canvas.fill_rect((mid.x - s.max(1.0)) as i32, cy as i32, s.max(1.0) as i32, ch as i32, theme.console_border);
    canvas.fill_rect((right.x - s.max(1.0)) as i32, cy as i32, s.max(1.0) as i32, ch as i32, theme.console_border);

    // Left: scripts list
    let row_h = 18.0 * s;
    for (i, sc) in state.scripts.iter().enumerate() {
        let ry = left.y + 4.0 * s + i as f32 * row_h;
        if ry + row_h > left.y + left.h {
            break;
        }
        let rr = Rect::new(left.x, ry, left.w, row_h);
        let sel = state.selected_script == Some(i);
        if sel {
            canvas.blend_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.accent, 65);
        }
        let name = sc.url.rsplit('/').find(|p| !p.is_empty()).unwrap_or(&sc.url);
        fonts.get(mono).draw_clipped(canvas, name, left.x + 6.0 * s, ry + 13.0 * s, 11.0 * s, if sel { theme.accent_text } else { theme.console_text }, left.x + left.w - 4.0 * s);
        geo.src_script_rows.push((i, rr));
    }
    if state.scripts.is_empty() {
        fonts.get(ui).draw_clipped(canvas, "Inga skript", left.x + 8.0 * s, left.y + 18.0 * s, 11.0 * s, theme.console_muted, left.x + left.w - 4.0 * s);
    }

    // Center: source viewer with clickable breakpoint gutter
    if let Some(sc) = state.selected_script.and_then(|i| state.scripts.get(i)) {
        let gutter_w = 42.0 * s;
        canvas.fill_rect(mid.x as i32, mid.y as i32, gutter_w as i32, mid.h as i32, theme.console_header);
        let paused_line = state.paused.as_ref().and_then(|p| p.frames.get(state.selected_frame)).filter(|f| f.url == sc.url).map(|f| f.line);
        let src_lines: Vec<&str> = sc.source.lines().collect();
        let line_h = 16.5 * s;
        let max_lines = ((mid.h - 4.0 * s) / line_h).floor().max(1.0) as usize;
        let scroll = state.source_scroll.min(src_lines.len().saturating_sub(1));
        let end = (scroll + max_lines).min(src_lines.len());
        for (vi, text) in src_lines[scroll..end].iter().enumerate() {
            let line_no = (scroll + vi + 1) as u32;
            let ry = mid.y + 2.0 * s + vi as f32 * line_h;
            let gr = Rect::new(mid.x, ry, gutter_w, line_h);
            let has_bp = state.breakpoints.iter().any(|b| b.enabled && b.url == sc.url && b.line == line_no);
            let is_paused_here = paused_line == Some(line_no);
            if is_paused_here {
                canvas.blend_rect(mid.x as i32, ry as i32, mid.w as i32, line_h as i32, rgb(245, 194, 80), 60);
            }
            if has_bp {
                canvas.fill_rect((mid.x + 4.0 * s) as i32, (ry + 4.0 * s) as i32, (8.0 * s) as i32, (8.0 * s) as i32, theme.danger);
            }
            fonts.get(mono).draw_clipped(canvas, &format!("{line_no:>4}"), mid.x + 12.0 * s, ry + 12.5 * s, 10.5 * s, theme.console_muted, mid.x + gutter_w - 2.0 * s);
            let code_line: String = text.chars().take(240).collect();
            fonts.get(mono).draw_clipped(canvas, &code_line, mid.x + gutter_w + 6.0 * s, ry + 12.5 * s, m_sz - 0.5 * s, theme.console_text, mid.x + mid.w - 4.0 * s);
            geo.src_gutter_lines.push((line_no, gr));
        }
    } else {
        fonts.get(ui).draw_clipped(canvas, "Välj ett skript till vänster. Klicka radnummer för brytpunkt.", mid.x + 10.0 * s, mid.y + 20.0 * s, 11.5 * s, theme.console_muted, mid.x + mid.w - 8.0 * s);
    }

    // Right sidebar: Call Stack, Locals, Breakpoints, and Eval-in-Frame
    let mut sy = right.y + 4.0 * s;
    let rx = right.x + 6.0 * s;
    let rmax = right.x + right.w - 6.0 * s;
    let rbottom = right.y + right.h - 4.0 * s;

    fonts.get(ui_bold).draw_clipped(canvas, "Call Stack", rx, sy + 12.0 * s, 11.0 * s, theme.console_muted, rmax);
    sy += 17.0 * s;
    if let Some(p) = &state.paused {
        for (i, f) in p.frames.iter().take(6).enumerate() {
            if sy + 16.0 * s > rbottom { break; }
            let fr = Rect::new(right.x, sy, right.w, 16.0 * s);
            if i == state.selected_frame {
                canvas.blend_rect(fr.x as i32, fr.y as i32, fr.w as i32, fr.h as i32, theme.accent, 55);
            }
            let short_u = f.url.rsplit('/').next().unwrap_or(&f.url);
            fonts.get(mono).draw_clipped(canvas, &format!("{} ({short_u}:{})", f.function_name, f.line), rx, sy + 12.0 * s, 10.5 * s, theme.console_text, rmax);
            geo.dbg_frame_rows.push((i, fr));
            sy += 16.0 * s;
        }
        sy += 6.0 * s;
        fonts.get(ui_bold).draw_clipped(canvas, "Scope / Locals", rx, sy + 12.0 * s, 11.0 * s, theme.console_muted, rmax);
        sy += 17.0 * s;
        for v in p.locals.iter().take(8) {
            if sy + 16.0 * s > rbottom - 26.0 * s { break; }
            fonts.get(mono).draw_clipped(canvas, &format!("{}: {}", v.name, v.value), rx, sy + 12.0 * s, 10.5 * s, rgb(166, 218, 149), rmax);
            sy += 16.0 * s;
        }
        // Eval expression in paused frame
        let ev_r = Rect::new(rx, (rbottom - 22.0 * s).max(sy + 4.0 * s), (rmax - rx).max(40.0 * s), 20.0 * s);
        geo.dbg_eval_box = ev_r;
        canvas.fill_rect(ev_r.x as i32, ev_r.y as i32, ev_r.w as i32, ev_r.h as i32, theme.console_input_bg);
        let ev_txt = if state.active_input == ActiveInput::EvalFrame {
            format!("› {}▏", state.eval_frame_buf)
        } else if !state.eval_frame_out.is_empty() {
            format!("← {}", state.eval_frame_out)
        } else {
            "Utvärdera uttryck i frame…".into()
        };
        fonts.get(mono).draw_clipped(canvas, &ev_txt, ev_r.x + 4.0 * s, ev_r.y + 14.0 * s, 10.5 * s, theme.console_prompt, ev_r.x + ev_r.w - 4.0 * s);
    } else {
        fonts.get(ui).draw_clipped(canvas, "Ej pausad", rx, sy + 12.0 * s, 11.0 * s, theme.console_muted, rmax);
        sy += 20.0 * s;
        fonts.get(ui_bold).draw_clipped(canvas, &format!("Breakpoints ({})", state.breakpoints.len()), rx, sy + 12.0 * s, 11.0 * s, theme.console_muted, rmax);
        sy += 17.0 * s;
        for bp in &state.breakpoints {
            if sy + 16.0 * s > rbottom { break; }
            let short_u = bp.url.rsplit('/').next().unwrap_or(&bp.url);
            fonts.get(mono).draw_clipped(canvas, &format!("● {short_u}:{}", bp.line), rx, sy + 12.0 * s, 10.5 * s, theme.danger, rmax);
            sy += 16.0 * s;
        }
    }
}

// ---------------------------------------------------------------------
// Tab 5: Application / Storage

#[allow(clippy::too_many_arguments)]
fn paint_application_tab(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    state: &DevToolsState,
    geo: &mut DevToolsGeometry,
    body: Rect,
    cursor: (f32, f32),
    theme: &Theme,
    s: f32,
    ui: slop_gfx::FontKey,
    ui_bold: slop_gfx::FontKey,
    mono: slop_gfx::FontKey,
    m_sz: f32,
) {
    let side_w = (body.w * 0.22).clamp(115.0 * s, 180.0 * s);
    let side = Rect::new(body.x, body.y, side_w, body.h);
    let main = Rect::new(body.x + side_w + s.max(1.0), body.y, (body.w - side_w - s.max(1.0)).max(120.0 * s), body.h);
    geo.app_body = main;
    canvas.fill_rect(side.x as i32, side.y as i32, side.w as i32, side.h as i32, theme.console_header);
    canvas.fill_rect((main.x - s.max(1.0)) as i32, body.y as i32, s.max(1.0) as i32, body.h as i32, theme.console_border);

    for (i, st) in AppStorageTab::ALL.iter().enumerate() {
        let rr = Rect::new(side.x, side.y + 6.0 * s + i as f32 * 24.0 * s, side.w, 22.0 * s);
        let active = state.storage_tab == *st;
        if active {
            canvas.blend_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.accent, 65);
        } else if rr.contains(cursor.0, cursor.1) {
            canvas.fill_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.console_border);
        }
        fonts.get(if active { ui_bold } else { ui }).draw_clipped(canvas, st.label(), rr.x + 10.0 * s, rr.y + 15.0 * s, 11.5 * s, if active { theme.accent_text } else { theme.console_text }, rr.x + rr.w - 4.0 * s);
        geo.app_sidebar_btns.push((*st, rr));
    }

    let bar_h = 26.0 * s;
    canvas.fill_rect(main.x as i32, main.y as i32, main.w as i32, bar_h as i32, theme.console_input_bg);
    canvas.fill_rect(main.x as i32, (main.y + bar_h) as i32, main.w as i32, s.max(1.0) as i32, theme.console_border);
    let clr = Rect::new(main.x + main.w - 64.0 * s, main.y + 3.0 * s, 58.0 * s, bar_h - 6.0 * s);
    geo.app_clear_btn = clr;
    if clr.contains(cursor.0, cursor.1) {
        canvas.fill_rect(clr.x as i32, clr.y as i32, clr.w as i32, clr.h as i32, theme.danger_soft);
    }
    fonts.get(ui).draw(canvas, "Rensa", clr.x + 12.0 * s, clr.y + 14.0 * s, 11.0 * s, theme.danger);
    fonts.get(ui_bold).draw(canvas, state.storage_tab.label(), main.x + 10.0 * s, main.y + 17.0 * s, 11.5 * s, theme.console_text);

    let entries = match state.storage_tab {
        AppStorageTab::Cookies => &state.cookies,
        AppStorageTab::LocalStorage => &state.local_storage,
        AppStorageTab::SessionStorage => &state.session_storage,
    };
    let selected = state.storage_selected.and_then(|i| entries.get(i).map(|(k, v)| (i, k.as_str(), v.as_str())));
    let content_top = main.y + bar_h + s.max(1.0);
    let content_h = (main.h - bar_h - s.max(1.0)).max(24.0 * s);
    let list_h = if selected.is_some() {
        (content_h * 0.44).clamp(64.0 * s, content_h - 80.0 * s).max(40.0 * s)
    } else {
        content_h
    };
    let row_h = 19.0 * s;
    let key_w = (main.w * 0.34).min(240.0 * s);
    let scroll = state.storage_scroll.min(entries.len().saturating_sub(1));
    let mut y = content_top + 3.0 * s;
    for (idx, (k, v)) in entries.iter().enumerate().skip(scroll) {
        if y + row_h > content_top + list_h {
            break;
        }
        let rr = Rect::new(main.x, y, main.w, row_h);
        let is_sel = state.storage_selected == Some(idx);
        if is_sel {
            canvas.blend_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.accent, 70);
        } else if rr.contains(cursor.0, cursor.1) {
            canvas.blend_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.console_border, 90);
        } else if idx % 2 == 1 {
            canvas.blend_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.console_header, 90);
        }
        fonts.get(mono).draw_clipped(
            canvas,
            k,
            main.x + 10.0 * s,
            y + 13.5 * s,
            m_sz - 0.5 * s,
            if is_sel { theme.accent_text } else { rgb(125, 196, 255) },
            main.x + key_w - 6.0 * s,
        );
        // Subtle type badge ({JSON} / JWT / timestamp) in front of the value preview
        let mut vx = main.x + key_w;
        let badge: Option<(&str, Color)> = if looks_like_json(v) {
            Some(("JSON", rgb(163, 217, 134)))
        } else if decode_jwt_json(v).is_some() {
            Some(("JWT", rgb(198, 138, 255)))
        } else if format_unix_timestamp_hint(v).is_some() {
            Some(("TID", rgb(255, 198, 109)))
        } else {
            None
        };
        if let Some((blbl, bcol)) = badge {
            let bw = fonts.get(ui_bold).measure(blbl, 9.0 * s) + 8.0 * s;
            let br = Rect::new(vx, y + 3.0 * s, bw, row_h - 6.0 * s);
            canvas.blend_rect(br.x as i32, br.y as i32, br.w as i32, br.h as i32, bcol, 45);
            fonts.get(ui_bold).draw(canvas, blbl, br.x + 4.0 * s, br.y + 10.0 * s, 9.0 * s, bcol);
            vx += bw + 6.0 * s;
        }
        let val_col = if looks_like_json(v) {
            rgb(198, 224, 185)
        } else if v.trim().parse::<f64>().is_ok() {
            rgb(255, 198, 109)
        } else {
            theme.console_text
        };
        fonts.get(mono).draw_clipped(canvas, v, vx, y + 13.5 * s, m_sz - 0.5 * s, val_col, main.x + main.w - 8.0 * s);
        geo.app_rows.push((idx, rr));
        y += row_h;
    }
    if entries.is_empty() {
        fonts.get(ui).draw(canvas, "Inga lagrade poster för denna sida.", main.x + 10.0 * s, content_top + 20.0 * s, 11.5 * s, theme.console_muted);
    }

    // Bottom detail value inspector (syntax-highlighted collapsible JSON / JWT / timestamp / text)
    if let Some((_sel_idx, key, val)) = selected {
        let dy = content_top + list_h;
        let dh = (content_top + content_h - dy).max(40.0 * s);
        let dp = Rect::new(main.x, dy, main.w, dh);
        geo.app_detail_pane = dp;
        canvas.fill_rect(dp.x as i32, dp.y as i32, dp.w as i32, dp.h as i32, theme.console_bg);
        canvas.fill_rect(dp.x as i32, dp.y as i32, dp.w as i32, (2.0 * s).max(1.0) as i32, theme.accent);

        let dhdr_h = 24.0 * s;
        canvas.fill_rect(dp.x as i32, (dp.y + 2.0 * s) as i32, dp.w as i32, dhdr_h as i32, theme.console_header);
        canvas.fill_rect(dp.x as i32, (dp.y + 2.0 * s + dhdr_h) as i32, dp.w as i32, s.max(1.0) as i32, theme.console_border);

        let parsed_json = parse_storage_json(val);
        let is_jwt = !looks_like_json(val) && parsed_json.is_some();
        let ts_hint = format_unix_timestamp_hint(val);

        // Right-aligned action buttons in detail header
        let close_r = Rect::new(dp.x + dp.w - 22.0 * s, dp.y + 3.0 * s, 18.0 * s, dhdr_h - 4.0 * s);
        geo.app_detail_close_btn = close_r;
        if close_r.contains(cursor.0, cursor.1) {
            canvas.fill_rect(close_r.x as i32, close_r.y as i32, close_r.w as i32, close_r.h as i32, theme.console_border);
        }
        fonts.get(ui_bold).draw(canvas, "×", close_r.x + 5.0 * s, close_r.y + 14.0 * s, 12.0 * s, theme.console_muted);

        let mut rx_btn = close_r.x - 4.0 * s;
        let mut add_rbtn = |lbl: &str, bg: Option<Color>, fg: Color| -> Rect {
            let bw = fonts.get(ui).measure(lbl, 10.0 * s) + 10.0 * s;
            if rx_btn - bw < dp.x + 90.0 * s {
                return Rect::default();
            }
            rx_btn -= bw;
            let r = Rect::new(rx_btn, dp.y + 4.0 * s, bw, dhdr_h - 6.0 * s);
            if r.contains(cursor.0, cursor.1) {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, bg.unwrap_or(theme.accent), 95);
            } else if let Some(col) = bg {
                canvas.blend_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, col, 45);
            } else {
                canvas.fill_rect(r.x as i32, r.y as i32, r.w as i32, r.h as i32, theme.console_input_bg);
            }
            fonts.get(ui).draw(canvas, lbl, r.x + 5.0 * s, r.y + 12.5 * s, 10.0 * s, fg);
            rx_btn -= 4.0 * s;
            r
        };
        geo.app_detail_delete_btn = add_rbtn("Ta bort", Some(theme.danger), theme.danger);
        geo.app_detail_copy_key_btn = add_rbtn("Nyckel", None, theme.console_text);
        let copy_lbl = if parsed_json.is_some() { "Kopiera JSON" } else { "Kopiera" };
        geo.app_detail_copy_val_btn = add_rbtn(copy_lbl, Some(theme.accent), theme.accent_text);
        if parsed_json.is_some() {
            let exp_lbl = if state.storage_json_collapsed.is_empty() { "Fäll ihop" } else { "Fäll ut alla" };
            geo.app_detail_expand_btn = add_rbtn(exp_lbl, None, theme.console_text);
        }

        // Left title: key + type tag
        let kind_tag = if is_jwt {
            "JWT (avkodad)"
        } else if parsed_json.is_some() {
            "JSON"
        } else if ts_hint.is_some() {
            "Tidsstämpel"
        } else {
            "Text"
        };
        let hdr_title = format!("{key}  ·  {kind_tag} ({})", fmt_bytes(val.len()));
        fonts.get(ui_bold).draw_clipped(canvas, &hdr_title, dp.x + 10.0 * s, dp.y + 17.5 * s, 11.0 * s, theme.accent_text, rx_btn - 4.0 * s);

        let body_r = Rect::new(dp.x, dp.y + 2.0 * s + dhdr_h + 1.0, dp.w, (dp.h - dhdr_h - 4.0 * s).max(16.0 * s));
        if let Some(root) = parsed_json {
            paint_json_tree(
                canvas,
                fonts,
                &root,
                &state.storage_json_collapsed,
                state.storage_detail_scroll,
                body_r,
                cursor,
                theme,
                s,
                mono,
                m_sz - 0.5 * s,
                &mut geo.app_json_toggles,
            );
        } else {
            let lh = 16.5 * s;
            let mut lines: Vec<(Color, String)> = Vec::new();
            if let Some(ts) = ts_hint {
                lines.push((rgb(255, 198, 109), format!("📅 {ts}")));
                lines.push((theme.console_muted, format!("Råvärde: {val}")));
            } else {
                // Soft-wrap long non-JSON strings into readable ~110-char chunks
                for raw_line in val.lines() {
                    let chars: Vec<char> = raw_line.chars().collect();
                    if chars.is_empty() {
                        lines.push((theme.console_text, String::new()));
                    } else {
                        for chunk in chars.chunks(110) {
                            lines.push((theme.console_text, chunk.iter().collect()));
                        }
                    }
                }
            }
            let dscroll = state.storage_detail_scroll.min(lines.len().saturating_sub(1));
            let mut ty = body_r.y + 4.0 * s;
            for (col, line) in lines.iter().skip(dscroll) {
                if ty + lh > body_r.y + body_r.h {
                    break;
                }
                fonts.get(mono).draw_clipped(canvas, line, body_r.x + 10.0 * s, ty + 12.5 * s, m_sz - 0.5 * s, *col, body_r.x + body_r.w - 8.0 * s);
                ty += lh;
            }
        }
    }
}

// ---------------------------------------------------------------------
// Tab 6: Performance & Memory

#[allow(clippy::too_many_arguments)]
fn paint_performance_tab(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    state: &DevToolsState,
    geo: &mut DevToolsGeometry,
    timings: Option<&(String, Vec<TimingRow>)>,
    body: Rect,
    cursor: (f32, f32),
    theme: &Theme,
    s: f32,
    ui: slop_gfx::FontKey,
    ui_bold: slop_gfx::FontKey,
    mono: slop_gfx::FontKey,
    m_sz: f32,
) {
    geo.perf_body = body;
    let bar_h = 26.0 * s;
    canvas.fill_rect(body.x as i32, body.y as i32, body.w as i32, bar_h as i32, theme.console_input_bg);
    canvas.fill_rect(body.x as i32, (body.y + bar_h) as i32, body.w as i32, s.max(1.0) as i32, theme.console_border);

    let prof_lbl = if state.profiler_active { "■ Stoppa JS-profilering" } else { "● Starta JS-profilering" };
    let pw = fonts.get(ui_bold).measure(prof_lbl, 11.0 * s) + 16.0 * s;
    let pr = Rect::new(body.x + 8.0 * s, body.y + 3.0 * s, pw, bar_h - 6.0 * s);
    geo.perf_profiler_btn = pr;
    if state.profiler_active {
        canvas.fill_rect(pr.x as i32, pr.y as i32, pr.w as i32, pr.h as i32, theme.danger_soft);
    } else if pr.contains(cursor.0, cursor.1) {
        canvas.fill_rect(pr.x as i32, pr.y as i32, pr.w as i32, pr.h as i32, theme.console_border);
    }
    fonts.get(ui_bold).draw(canvas, prof_lbl, pr.x + 8.0 * s, pr.y + 14.0 * s, 11.0 * s, if state.profiler_active { theme.danger } else { theme.accent_text });

    let split_x = body.x + (body.w * 0.52).round();
    let cy = body.y + bar_h + 6.0 * s;
    let rbottom = body.y + body.h - 6.0 * s;
    canvas.fill_rect(split_x as i32, (body.y + bar_h) as i32, s.max(1.0) as i32, (body.h - bar_h) as i32, theme.console_border);

    // Left: Load timings waterfall
    let lx = body.x + 10.0 * s;
    let lw = (split_x - body.x - 20.0 * s).max(120.0 * s);
    let mut y = cy;
    let title = timings.map(|(t, _)| t.as_str()).unwrap_or("Sidladdningstider");
    fonts.get(ui_bold).draw_clipped(canvas, title, lx, y + 12.0 * s, 11.5 * s, theme.console_text, split_x - 8.0 * s);
    y += 20.0 * s;
    if let Some((_, rows)) = timings {
        let end = rows.iter().map(|r| r.start + r.ms).fold(1.0f32, f32::max);
        let label_w = (lw * 0.42).min(150.0 * s);
        let val_w = 54.0 * s;
        let bar_w = (lw - label_w - val_w).max(20.0 * s);
        for row in rows {
            if y + 18.0 * s > rbottom { break; }
            fonts.get(ui).draw_clipped(canvas, &row.label, lx, y + 13.0 * s, 11.0 * s, theme.console_text, lx + label_w - 4.0 * s);
            let bx = lx + label_w + bar_w * (row.start / end);
            let bw = (bar_w * (row.ms / end)).max(3.0 * s);
            canvas.fill_rect(bx as i32, (y + 4.0 * s) as i32, bw as i32, (10.0 * s) as i32, row.color);
            fonts.get(mono).draw(canvas, &format!("{:.0} ms", row.ms), lx + label_w + bar_w + 6.0 * s, y + 13.0 * s, 10.5 * s, theme.console_muted);
            y += 18.0 * s;
        }
    }

    // Right: Memory breakdown + JS profile report
    let rx = split_x + 10.0 * s;
    let rmax = body.x + body.w - 8.0 * s;
    let mut ry = cy;
    fonts.get(ui_bold).draw_clipped(canvas, "Minne (Browser & Renderer)", rx, ry + 12.0 * s, 11.5 * s, theme.console_text, rmax);
    ry += 20.0 * s;
    for (k, v) in &state.memory_lines {
        if ry + 16.0 * s > rbottom { break; }
        fonts.get(mono).draw_clipped(canvas, &format!("{k}: {v}"), rx, ry + 12.0 * s, m_sz - 0.5 * s, theme.console_text, rmax);
        ry += 16.0 * s;
    }
    if !state.profiler_report.is_empty() && ry + 24.0 * s < rbottom {
        ry += 6.0 * s;
        fonts.get(ui_bold).draw_clipped(canvas, "JS Profiler", rx, ry + 12.0 * s, 11.5 * s, theme.accent_text, rmax);
        ry += 18.0 * s;
        for line in state.profiler_report.lines().skip(state.perf_scroll) {
            if ry + 15.0 * s > rbottom { break; }
            fonts.get(mono).draw_clipped(canvas, line, rx, ry + 11.5 * s, 10.5 * s, theme.console_text, rmax);
            ry += 15.0 * s;
        }
    }
}

fn net_short_name(url: &str) -> &str {
    url.rsplit('/').find(|p| !p.is_empty()).unwrap_or(url)
}

fn sort_net_entries(rows: &mut [(usize, &NetEntry)], sort: Option<(NetSortCol, bool)>) {
    let Some((col, asc)) = sort else { return };
    rows.sort_by(|(_, a), (_, b)| {
        let ord = match col {
            NetSortCol::Status => {
                let rank = |e: &NetEntry| -> u32 {
                    if e.blocked {
                        1000
                    } else if let Some(c) = e.status {
                        c as u32
                    } else {
                        1001
                    }
                };
                rank(a).cmp(&rank(b))
            }
            NetSortCol::Method => a.method.cmp(&b.method),
            NetSortCol::Name => net_short_name(&a.url)
                .to_ascii_lowercase()
                .cmp(&net_short_name(&b.url).to_ascii_lowercase()),
            NetSortCol::Type => a
                .destination
                .to_ascii_lowercase()
                .cmp(&b.destination.to_ascii_lowercase()),
            NetSortCol::Size => a.bytes.cmp(&b.bytes),
            NetSortCol::Time => a.elapsed_ms.total_cmp(&b.elapsed_ms),
        };
        let ord = if asc { ord } else { ord.reverse() };
        ord.then_with(|| a.id.cmp(&b.id))
    });
}

fn fmt_bytes(b: usize) -> String {
    if b >= 1 << 20 {
        format!("{:.1} MB", b as f64 / f64::from(1 << 20))
    } else if b >= 1 << 10 {
        format!("{:.1} kB", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

// ---------------------------------------------------------------------
// App integration (both in-process and out-of-process renderers)

impl crate::App {
    /// Toggles the DevTools panel (or switches it to `tab` if specified and closed/on another tab).
    pub(crate) fn toggle_devtools(&mut self, tab: Option<DevToolsTab>) {
        if let Some(t) = tab {
            if self.devtools.open && self.devtools.tab == t {
                self.devtools.toggle();
            } else {
                self.devtools.open_tab(t);
            }
        } else {
            self.devtools.toggle();
        }
        self.show_console = self.devtools.open;
        self.sync_devtools_viewport();
        if self.devtools.open {
            self.devtools_refresh_all();
        }
        self.request_redraw();
    }

    /// Opens DevTools on the Elements tab and selects the element under the cursor.
    pub(crate) fn inspect_at_cursor(&mut self) {
        let was_open = self.devtools.open;
        self.devtools.open_tab(DevToolsTab::Elements);
        self.show_console = true;
        if !was_open {
            self.sync_devtools_viewport();
        }
        self.devtools_refresh_all();
        let (vx, vy) = self.cursor_viewport_css();
        if let Some(remote) = &self.remote {
            let proxy = self.proxy.clone();
            let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                let _ = proxy.send_event(crate::UserEvent::DevToolsPayload {
                    kind: "dt_pick_select".into(),
                    body,
                });
            }));
            let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect {
                id,
                kind: format!("dt_hit:{vx:.1},{vy:.1}"),
            });
        } else if let (Some(page), Some((_, layout))) = (&self.page, &self.layout) {
            if let Some(hit) = crate::devtools_inspect::hit_test_element(&page.dom, layout, self.scroll_y, vx, vy) {
                self.devtools.selected_node = Some(hit.node_id);
                self.devtools.expand_ancestors(hit.node_id);
                self.devtools_select_node(hit.node_id);
            }
        }
        self.request_redraw();
    }

    pub(crate) fn cursor_viewport_css(&self) -> (f32, f32) {
        let s = self.scale();
        let ps = self.page_scale();
        let vx = self.cursor.0 / ps;
        let vy = (self.cursor.1 - self.toolbar_height() * s) / ps;
        (vx, vy)
    }

    fn send_remote_dt(&self, ipc_kind: String, payload_kind: String) {
        let Some(remote) = &self.remote else { return };
        let proxy = self.proxy.clone();
        let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
            let _ = proxy.send_event(crate::UserEvent::DevToolsPayload {
                kind: payload_kind,
                body,
            });
        }));
        let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: ipc_kind });
    }

    pub(crate) fn devtools_refresh_all(&mut self) {
        self.devtools.last_refresh = Instant::now();
        self.devtools.page_url = self.current.as_ref().map(|u| u.to_string()).unwrap_or_default();
        self.devtools_refresh_network();
        self.devtools_refresh_memory();
        self.devtools_refresh_dom();
        self.devtools_refresh_scripts();
        if self.devtools.tab == DevToolsTab::Application {
            self.devtools_refresh_storage();
        }
    }

    pub(crate) fn devtools_refresh_dom(&mut self) {
        if self.remote.is_some() {
            self.send_remote_dt("dt_tree".into(), "dt_tree".into());
            if let Some(nid) = self.devtools.selected_node {
                self.send_remote_dt(format!("dt_node:{nid}"), "dt_node".into());
            }
            return;
        }
        if let Some(page) = &self.page {
            let layout = self.layout.as_ref().map(|(_, l)| l);
            let rows = crate::devtools_inspect::build_dom_tree(&page.dom, layout, self.scroll_y, 1500);
            self.devtools.set_dom_rows(rows);
            if let Some(nid) = self.devtools.selected_node {
                let detail = crate::devtools_inspect::build_node_detail(&page.dom, layout, nid, self.scroll_y);
                self.devtools.set_node_detail(detail);
            }
        } else {
            self.devtools.dom_rows.clear();
            self.devtools.selected_detail = None;
        }
    }

    pub(crate) fn devtools_select_node(&mut self, nid: usize) {
        self.devtools.selected_node = Some(nid);
        self.devtools.expand_ancestors(nid);
        if self.remote.is_some() {
            self.send_remote_dt(format!("dt_node:{nid}"), "dt_node".into());
            self.send_remote_dt(format!("dt_dollar0:{nid}"), "dt_noop".into());
            return;
        }
        if let Some(page) = &self.page {
            let layout = self.layout.as_ref().map(|(_, l)| l);
            let detail = crate::devtools_inspect::build_node_detail(&page.dom, layout, nid, self.scroll_y);
            self.devtools.set_node_detail(detail);
        }
        if self.live {
            if let Some(events) = &self.page_events {
                let _ = events.send(crate::PageEvent::DevToolsDollarZero(nid));
            }
        }
    }

    pub(crate) fn devtools_refresh_network(&mut self) {
        let since = self.devtools.net_cleared_at.or(self.load_info.started);
        self.devtools.net_entries = crate::bugreport::net_entries_since(since);
    }

    pub(crate) fn devtools_refresh_scripts(&mut self) {
        if self.remote.is_some() {
            self.send_remote_dt("dt_scripts".into(), "dt_scripts".into());
            self.send_remote_dt("dt_dbg:state".into(), "dt_dbg".into());
            return;
        }
        if let Some(hub) = &self.debugger_hub {
            self.devtools.scripts = hub.scripts();
            if self.devtools.selected_script.is_none() && !self.devtools.scripts.is_empty() {
                self.devtools.selected_script = Some(0);
            }
            self.devtools.breakpoints = hub.breakpoints();
            self.devtools.pause_on_exceptions = hub.pause_on_exceptions();
            self.devtools.paused = hub.paused();
            let (pa, pr) = hub.profiler_state();
            self.devtools.profiler_active = pa;
            if !pr.is_empty() {
                self.devtools.profiler_report = pr;
            }
        }
    }

    pub(crate) fn devtools_refresh_storage(&mut self) {
        // Cookies from the active client's cookie jar for the current URL
        self.devtools.cookies.clear();
        if let Some(url) = &self.current {
            let cookie_hdr = self.active_client().cookies_for(url);
            if !cookie_hdr.is_empty() {
                for pair in cookie_hdr.split(';') {
                    let pair = pair.trim();
                    if let Some((k, v)) = pair.split_once('=') {
                        self.devtools.cookies.push((k.trim().to_string(), v.trim().to_string()));
                    } else if !pair.is_empty() {
                        self.devtools.cookies.push((pair.to_string(), String::new()));
                    }
                }
            }
        }
        // localStorage & sessionStorage via safe JS eval routed back via __slopEvalOut
        let code = "/*slop-eval*/(() => { try { const dump = s => { const a = []; for (let i = 0; i < Math.min(s.length, 200); i++) { const k = s.key(i); a.push([k, String(s.getItem(k))]); } return a; }; __slopEvalOut('__SLOP_DT_STORAGE__' + JSON.stringify({ ls: dump(localStorage), ss: dump(sessionStorage) })); } catch (e) { __slopEvalOut('__SLOP_DT_STORAGE__{\"ls\":[],\"ss\":[]}'); } })()";
        self.send_eval_code(code.to_string());
    }

    pub(crate) fn devtools_refresh_memory(&mut self) {
        let (rss, priv_b) = crate::bugreport::process_memory_bytes();
        let dom_n = self.page.as_ref().map_or(0, |p| p.dom.nodes.len());
        let box_n = self.layout.as_ref().map_or(0, |(_, l)| l.boxes.len() + l.fixed_boxes.len());
        let mut lines = vec![
            ("Browser RSS".into(), fmt_bytes(rss as usize)),
            ("Browser Private".into(), fmt_bytes(priv_b as usize)),
            ("Canvas".into(), fmt_bytes(self.canvas.pixels.len() * 4)),
            ("DOM-noder (lokalt)".into(), dom_n.to_string()),
            ("Layout-boxar".into(), box_n.to_string()),
        ];
        if let Some(remote) = &self.remote {
            lines.push(("Renderer SHM".into(), fmt_bytes(remote.shm_bytes())));
            self.send_remote_dt("memory".into(), "dt_memory".into());
        }
        self.devtools.memory_lines = lines;
    }

    pub(crate) fn send_eval_code(&mut self, code: String) -> bool {
        if let Some(remote) = &self.remote {
            self.live && remote.send(&slop_ipc::BrowserToRenderer::Eval { code }).is_ok()
        } else {
            self.live && self.page_events.as_ref().is_some_and(|e| e.send(crate::PageEvent::Eval(code)).is_ok())
        }
    }

    pub(crate) fn devtools_update_picker_hover(&mut self) {
        if !self.devtools.picker_active {
            return;
        }
        if self.devtools.panel_contains(self.cursor.0, self.cursor.1) || self.cursor.1 < self.toolbar_height() * self.scale() {
            if self.devtools.picker_hit.is_some() {
                self.devtools.picker_hit = None;
                self.request_redraw();
            }
            return;
        }
        let (vx, vy) = self.cursor_viewport_css();
        if self.remote.is_some() {
            // Throttle remote hit-tests slightly (~25 fps) so mouse movement stays silky.
            if self.devtools.last_refresh.elapsed().as_millis() >= 40 {
                self.devtools.last_refresh = Instant::now();
                self.send_remote_dt(format!("dt_hit:{vx:.1},{vy:.1}"), "dt_hit".into());
            }
        } else if let (Some(page), Some((_, layout))) = (&self.page, &self.layout) {
            self.devtools.picker_hit = crate::devtools_inspect::hit_test_element(&page.dom, layout, self.scroll_y, vx, vy);
            self.request_redraw();
        }
    }

    pub(crate) fn devtools_finish_picker_click(&mut self) -> bool {
        if !self.devtools.picker_active {
            return false;
        }
        if self.devtools.panel_contains(self.cursor.0, self.cursor.1) {
            return false;
        }
        self.devtools.picker_active = false;
        self.set_cursor(winit::window::CursorIcon::Default);
        if let Some(hit) = self.devtools.picker_hit.take() {
            self.devtools.tab = DevToolsTab::Elements;
            self.devtools_select_node(hit.node_id);
        } else {
            let (vx, vy) = self.cursor_viewport_css();
            if self.remote.is_some() {
                self.send_remote_dt(format!("dt_hit:{vx:.1},{vy:.1}"), "dt_pick_select".into());
            } else if let (Some(page), Some((_, layout))) = (&self.page, &self.layout) {
                if let Some(hit) = crate::devtools_inspect::hit_test_element(&page.dom, layout, self.scroll_y, vx, vy) {
                    self.devtools.tab = DevToolsTab::Elements;
                    self.devtools_select_node(hit.node_id);
                }
            }
        }
        self.request_redraw();
        true
    }

    pub(crate) fn devtools_handle_action(&mut self, action: DevToolsAction) {
        match action {
            DevToolsAction::None => return,
            DevToolsAction::Redraw => {}
            DevToolsAction::Close => {
                self.show_console = false;
                self.devtools.device_mode = false;
                slop_css::media::set_device_size(None);
                self.set_cursor(winit::window::CursorIcon::Default);
                self.sync_devtools_viewport();
            }
            DevToolsAction::DockChanged => {
                self.sync_devtools_viewport();
            }
            DevToolsAction::DeviceModeChanged => {
                if self.devtools.device_mode {
                    let (dw, dh) = self.devtools.device_preset.size_css(self.devtools.device_rotated);
                    slop_css::media::set_device_size(Some((dw, dh)));
                    self.show_toast(format!("Responsiv: {} ({}×{})", self.devtools.device_preset.label(), dw as i32, dh as i32));
                } else {
                    slop_css::media::set_device_size(None);
                    self.show_toast("Responsivt läge av");
                }
                self.sync_devtools_viewport();
            }
            DevToolsAction::ToggleEmulateDark => {
                self.devtools.emulate_dark = match self.devtools.emulate_dark {
                    None => Some(true),
                    Some(true) => Some(false),
                    Some(false) => None,
                };
                let dark = self.devtools.emulate_dark.unwrap_or_else(|| self.theme().is_dark);
                slop_css::media::set_prefers_dark(dark);
                if self.remote.is_none() {
                    self.prepared_sheets = None;
                    self.kept_styles = None;
                    self.relayout();
                } else {
                    self.reload();
                }
                let lbl = match self.devtools.emulate_dark {
                    Some(true) => "Emulerar prefers-color-scheme: dark",
                    Some(false) => "Emulerar prefers-color-scheme: light",
                    None => "Återställde systemets färgtema",
                };
                self.show_toast(lbl);
            }
            DevToolsAction::ToggleEmulateReducedMotion => {
                self.devtools.emulate_reduced_motion = !self.devtools.emulate_reduced_motion;
                slop_css::media::set_prefers_reduced_motion(self.devtools.emulate_reduced_motion);
                if self.remote.is_none() {
                    self.prepared_sheets = None;
                    self.kept_styles = None;
                    self.relayout();
                }
                self.show_toast(if self.devtools.emulate_reduced_motion {
                    "Emulerar prefers-reduced-motion: reduce"
                } else {
                    "prefers-reduced-motion: no-preference"
                });
            }
            DevToolsAction::TogglePicker => {
                self.set_cursor(if self.devtools.picker_active {
                    winit::window::CursorIcon::Crosshair
                } else {
                    winit::window::CursorIcon::Default
                });
            }
            DevToolsAction::RefreshAll => self.devtools_refresh_all(),
            DevToolsAction::SelectNode(nid) => self.devtools_select_node(nid),
            DevToolsAction::SetNodeStyle { node, css } => {
                if let Some(d) = self.devtools.selected_detail.as_ref().filter(|d| d.node_id == node).cloned() {
                    self.devtools.record_style_change(&d.selector, &d.inline_style, &css);
                }
                if self.remote.is_some() {
                    self.send_remote_dt(format!("dt_set_style:{node}:{css}"), "dt_mutated".into());
                } else {
                    if let Some(page) = &mut self.page {
                        crate::devtools_inspect::apply_set_style(&mut page.dom, node, &css);
                    }
                    if self.live {
                        if let Some(ev) = &self.page_events {
                            let _ = ev.send(crate::PageEvent::DevToolsStyle(node, css));
                        }
                    }
                    self.relayout();
                    self.devtools_refresh_dom();
                }
            }
            DevToolsAction::ApplySuggestedColor { node, hex } => {
                let existing = self
                    .devtools
                    .selected_detail
                    .as_ref()
                    .filter(|d| d.node_id == node)
                    .map(|d| d.inline_style.clone())
                    .unwrap_or_default();
                let mut decls = crate::devtools_inspect::parse_inline_decls(&existing);
                let mut found = false;
                for (k, v) in &mut decls {
                    if k.eq_ignore_ascii_case("color") {
                        *v = hex.clone();
                        found = true;
                    }
                }
                if !found {
                    decls.push(("color".into(), hex.clone()));
                }
                let new_css = decls.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("; ");
                self.devtools.style_edit_buf = new_css.clone();
                self.devtools_handle_action(DevToolsAction::SetNodeStyle { node, css: new_css });
                self.show_toast(format!("Applicerade tillgänglig färg {hex}"));
                return;
            }
            DevToolsAction::ScreenshotElement => {
                if let Some(detail) = self.devtools.selected_detail.clone() {
                    let [rx, ry, rw, rh] = detail.box_model.rect;
                    if rw <= 0.5 || rh <= 0.5 {
                        self.show_toast("Elementet har ingen synlig yta");
                    } else {
                        let s = self.scale();
                        let ps = self.page_scale();
                        let top_px = self.toolbar_height() * s;
                        let mut full = Canvas::new(1, 1);
                        let got_gpu = match &mut self.surface {
                            Some(crate::Surface { presenter: crate::Presenter::Gpu(gpu), .. }) => gpu.readback_to_canvas(&mut full).is_ok(),
                            _ => false,
                        };
                        let (src_w, src_h, src_px): (usize, usize, &[u32]) = if got_gpu && full.width > 0 && full.height > 0 {
                            (full.width, full.height, &full.pixels)
                        } else {
                            (self.canvas.width, self.canvas.height, &self.canvas.pixels)
                        };
                        let x0 = ((rx * ps).floor() as isize).clamp(0, src_w as isize) as usize;
                        let y0 = ((top_px + ry * ps).floor() as isize).clamp(0, src_h as isize) as usize;
                        let x1 = (((rx + rw) * ps).ceil() as isize).clamp(x0 as isize, src_w as isize) as usize;
                        let y1 = (((top_px + (ry + rh) * ps).ceil()) as isize).clamp(y0 as isize, src_h as isize) as usize;
                        let cw = x1.saturating_sub(x0);
                        let ch = y1.saturating_sub(y0);
                        if cw > 0 && ch > 0 {
                            let mut cropped = Vec::with_capacity(cw * ch);
                            for row in y0..y1 {
                                cropped.extend_from_slice(&src_px[row * src_w + x0..row * src_w + x1]);
                            }
                            let png_bytes = crate::bugreport::encode_png_rgb(cw, ch, &cropped);
                            let safe_tag: String = detail.tag.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
                            let name = format!("element-{}.png", if safe_tag.is_empty() { "node" } else { &safe_tag });
                            let dir = self.settings.downloads();
                            let id = self.downloads.start(&self.devtools.page_url, &name);
                            let res = crate::downloads::save_with_source(&dir, &name, &png_bytes, None, None)
                                .map(|p| (p, png_bytes.len() as u64))
                                .map_err(|e| e.to_string());
                            let toast = match &res {
                                Ok((p, _)) => format!("Sparade {} ({cw}×{ch})", p.file_name().and_then(|n| n.to_str()).unwrap_or(&name)),
                                Err(e) => format!("Kunde inte spara: {e}"),
                            };
                            self.downloads.finish(id, res);
                            self.downloads.save();
                            self.download_bar = Some(id);
                            self.show_toast(toast);
                        }
                    }
                }
            }
            DevToolsAction::ClearStyleChanges => {
                self.devtools.style_changes.clear();
                self.show_toast("Rensade CSS-ändringar");
            }
            DevToolsAction::CopyStyleChanges => {
                let css = self.devtools.format_style_changes_css();
                if css.is_empty() {
                    self.show_toast("Inga CSS-ändringar att kopiera");
                } else {
                    if let Ok(mut cb) = arboard::Clipboard::new() {
                        let _ = cb.set_text(css);
                    }
                    self.show_toast("Kopierade CSS-diff");
                }
            }
            DevToolsAction::RemoveNode(node) => {
                if self.remote.is_some() {
                    self.send_remote_dt(format!("dt_remove:{node}"), "dt_mutated".into());
                } else {
                    if let Some(page) = &mut self.page {
                        crate::devtools_inspect::apply_remove_node(&mut page.dom, node);
                    }
                    if self.live {
                        if let Some(ev) = &self.page_events {
                            let _ = ev.send(crate::PageEvent::DevToolsRemove(node));
                        }
                    }
                    self.devtools.selected_node = None;
                    self.relayout();
                    self.devtools_refresh_dom();
                }
            }
            DevToolsAction::EvalConsole(code) => {
                self.console.push(format!("› {code}"));
                if !self.send_eval_code(code) {
                    self.console.push("✖ Sidan kör inga skript".into());
                }
            }
            DevToolsAction::ClearConsole => {
                self.console.clear();
                self.devtools.console_scroll = 0;
            }
            DevToolsAction::RefreshNetwork => self.devtools_refresh_network(),
            DevToolsAction::ClearNetwork => {}
            DevToolsAction::DownloadNetEntry(idx) => {
                if let Some(entry) = self.devtools.net_entries.get(idx).cloned()
                    && let Ok(url) = slop_url::Url::parse(&entry.url)
                {
                    if let Some(raw) = &entry.raw_body {
                        let cd = entry
                            .headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-disposition"))
                            .map(|(_, v)| v.as_str());
                        let mime = entry.content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                        let name = crate::downloads::file_name(cd, &url, &mime);
                        if crate::downloads::is_executable(&name) {
                            self.download(url);
                        } else {
                            let dir = self.settings.downloads();
                            let referrer = (!entry.referrer.is_empty()).then_some(entry.referrer.as_str());
                            let id = self.downloads.start(&entry.url, &name);
                            let res = crate::downloads::save_with_source(&dir, &name, raw, Some(&entry.url), referrer)
                                .map(|p| (p, raw.len() as u64))
                                .map_err(|e| e.to_string());
                            let toast = match &res {
                                Ok((p, _)) => format!("Sparade {}", p.file_name().and_then(|n| n.to_str()).unwrap_or(&name)),
                                Err(e) => format!("Kunde inte spara: {e}"),
                            };
                            self.downloads.finish(id, res);
                            self.downloads.save();
                            self.download_bar = Some(id);
                            self.show_toast(toast);
                        }
                    } else {
                        self.download(url);
                        self.show_toast("Laddar ner…");
                    }
                }
            }
            DevToolsAction::OpenUrlInNewTab(url_str) => {
                if let Ok(url) = slop_url::Url::parse(&url_str) {
                    self.open_tab(Some(url), true);
                }
            }
            DevToolsAction::BulkDownloadFiltered => {
                let indices = self.devtools.filtered_net_indices();
                let entries: Vec<NetEntry> = indices
                    .iter()
                    .filter_map(|&i| self.devtools.net_entries.get(i).cloned())
                    .filter(|e| e.raw_body.is_some())
                    .collect();
                if entries.is_empty() {
                    self.show_toast("Inga sparade resurser i nuvarande filter");
                } else {
                    let host = self
                        .current
                        .as_ref()
                        .and_then(|u| u.host())
                        .unwrap_or("sida")
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
                        .collect::<String>();
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    let folder = self.settings.downloads().join(format!("slopbrowse-{host}-{stamp}"));
                    match std::fs::create_dir_all(&folder) {
                        Ok(()) => {
                            let mut saved_count = 0usize;
                            let mut total_bytes = 0u64;
                            let mut last_path = folder.clone();
                            for entry in &entries {
                                if let (Ok(url), Some(raw)) = (slop_url::Url::parse(&entry.url), &entry.raw_body) {
                                    let mime = entry.content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                                    let name = crate::downloads::file_name(None, &url, &mime);
                                    if crate::downloads::is_executable(&name) {
                                        continue;
                                    }
                                    if let Ok(p) = crate::downloads::save_with_source(&folder, &name, raw, Some(&entry.url), None) {
                                        saved_count += 1;
                                        total_bytes += raw.len() as u64;
                                        last_path = p;
                                    }
                                }
                            }
                            let label = format!("{saved_count} filer i {}", folder.file_name().and_then(|n| n.to_str()).unwrap_or("mapp"));
                            let id = self.downloads.start(&self.devtools.page_url, &label);
                            self.downloads.finish(id, Ok((last_path, total_bytes)));
                            self.downloads.save();
                            self.download_bar = Some(id);
                            self.show_toast(format!("Sparade {saved_count} filer ({})", fmt_bytes(total_bytes as usize)));
                        }
                        Err(e) => self.show_toast(format!("Kunde inte skapa mapp: {e}")),
                    }
                }
            }
            DevToolsAction::ExportSanitizedHar => {
                let indices = self.devtools.filtered_net_indices();
                let entries: Vec<NetEntry> = indices
                    .iter()
                    .filter_map(|&i| self.devtools.net_entries.get(i).cloned())
                    .collect();
                let har = devtools_net::export_sanitized_har(&entries, &self.devtools.page_url);
                let host = self
                    .current
                    .as_ref()
                    .and_then(|u| u.host())
                    .unwrap_or("network")
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
                    .collect::<String>();
                let name = format!("{host}-sanitized.har");
                let dir = self.settings.downloads();
                let id = self.downloads.start(&self.devtools.page_url, &name);
                let res = crate::downloads::save_with_source(&dir, &name, har.as_bytes(), None, None)
                    .map(|p| (p, har.len() as u64))
                    .map_err(|e| e.to_string());
                let toast = match &res {
                    Ok((p, _)) => format!("Exporterade sanerad HAR: {}", p.file_name().and_then(|n| n.to_str()).unwrap_or(&name)),
                    Err(e) => format!("Kunde inte spara HAR: {e}"),
                };
                self.downloads.finish(id, res);
                self.downloads.save();
                self.download_bar = Some(id);
                self.show_toast(toast);
            }
            DevToolsAction::CycleThrottle => {
                let next = devtools_net::throttle().next();
                devtools_net::set_throttle(next);
                self.show_toast(format!("Nätverksläge: {}", next.label()));
            }
            DevToolsAction::AddBlockRule(pattern) => {
                devtools_net::add_block_rule(pattern.clone());
                self.show_toast(format!("Blockerar: {pattern}"));
            }
            DevToolsAction::SaveMockRule(draft) => {
                let status = draft.status.trim().parse::<u16>().unwrap_or(200).clamp(100, 599);
                let delay = draft.delay_ms.trim().parse::<u32>().unwrap_or(0).min(15_000);
                if draft.pattern.trim().is_empty() {
                    self.show_toast("Ange ett URL-mönster för mock-regeln");
                } else {
                    devtools_net::add_mock_rule(draft.pattern.trim(), status, draft.content_type.trim(), draft.body, delay);
                    self.show_toast(format!("Mock aktiv ({status}) för {}", draft.pattern.trim()));
                }
            }
            DevToolsAction::ClearNetRules => {
                devtools_net::clear_rules();
                self.show_toast("Rensade alla Block/Mock-regler");
            }
            DevToolsAction::SendEditResend(draft) => {
                match draft.build_request() {
                    Ok(req) => {
                        if let Some(d) = &mut self.devtools.resend_draft {
                            d.status_msg = "Skickar…".into();
                        }
                        let client = self.client.clone();
                        let proxy = self.proxy.clone();
                        std::thread::spawn(move || {
                            let msg = match client.request(&req) {
                                Ok(r) => format!("Svar: {} {} ({} bytes)", r.status, r.reason, r.body.len()),
                                Err(e) => format!("Fel: {e}"),
                            };
                            let _ = proxy.send_event(crate::UserEvent::DevToolsPayload {
                                kind: "dt_net_resend_done".into(),
                                body: msg.into_bytes(),
                            });
                        });
                        self.show_toast("Skickar om förfrågan…");
                    }
                    Err(e) => {
                        if let Some(d) = &mut self.devtools.resend_draft {
                            d.status_msg = e.clone();
                        }
                        self.show_toast(e);
                    }
                }
            }
            DevToolsAction::CopyText { label, text } => {
                if let Ok(mut cb) = arboard::Clipboard::new() {
                    let _ = cb.set_text(text);
                }
                self.show_toast(format!("Kopierade {label}"));
            }
            DevToolsAction::RefreshScripts => self.devtools_refresh_scripts(),
            DevToolsAction::ToggleBreakpoint { url, line } => {
                if self.remote.is_some() {
                    self.send_remote_dt(format!("dt_dbg:bp_toggle:{line}:{url}"), "dt_dbg".into());
                } else if let Some(hub) = &self.debugger_hub {
                    hub.toggle_breakpoint(&url, line, None);
                    if let Some(ev) = &self.page_events {
                        let _ = ev.send(crate::PageEvent::DevToolsDebugSync);
                    }
                    self.devtools_refresh_scripts();
                }
            }
            DevToolsAction::TogglePauseOnExceptions => {
                let next = !self.devtools.pause_on_exceptions;
                if self.remote.is_some() {
                    self.send_remote_dt(format!("dt_dbg:pause_exc:{}", if next { 1 } else { 0 }), "dt_dbg".into());
                } else if let Some(hub) = &self.debugger_hub {
                    hub.set_pause_on_exceptions(next);
                    if let Some(ev) = &self.page_events {
                        let _ = ev.send(crate::PageEvent::DevToolsDebugSync);
                    }
                    self.devtools_refresh_scripts();
                }
            }
            DevToolsAction::DebugPause => {
                if self.remote.is_some() {
                    self.send_remote_dt("dt_dbg:pause".into(), "dt_dbg".into());
                } else if let Some(hub) = &self.debugger_hub {
                    hub.request_pause();
                    if let Some(ev) = &self.page_events {
                        let _ = ev.send(crate::PageEvent::DevToolsDebugSync);
                    }
                }
            }
            DevToolsAction::DebugResume => {
                if self.remote.is_some() {
                    self.send_remote_dt("dt_dbg:resume".into(), "dt_dbg".into());
                } else if let Some(hub) = &self.debugger_hub {
                    hub.send_action(slop_js::DebugAction::Resume);
                }
            }
            DevToolsAction::DebugStepOver => {
                if self.remote.is_some() {
                    self.send_remote_dt("dt_dbg:step_over".into(), "dt_dbg".into());
                } else if let Some(hub) = &self.debugger_hub {
                    hub.send_action(slop_js::DebugAction::StepOver);
                }
            }
            DevToolsAction::DebugStepInto => {
                if self.remote.is_some() {
                    self.send_remote_dt("dt_dbg:step_into".into(), "dt_dbg".into());
                } else if let Some(hub) = &self.debugger_hub {
                    hub.send_action(slop_js::DebugAction::StepInto);
                }
            }
            DevToolsAction::DebugStepOut => {
                if self.remote.is_some() {
                    self.send_remote_dt("dt_dbg:step_out".into(), "dt_dbg".into());
                } else if let Some(hub) = &self.debugger_hub {
                    hub.send_action(slop_js::DebugAction::StepOut);
                }
            }
            DevToolsAction::EvalInFrame { frame, expr } => {
                if self.remote.is_some() {
                    self.send_remote_dt(format!("dt_dbg:eval:{frame}:{expr}"), "dt_eval_frame".into());
                } else if let Some(hub) = &self.debugger_hub {
                    if let Some(out) = hub.eval_while_paused(frame, expr) {
                        self.devtools.eval_frame_out = out;
                    }
                    self.devtools_refresh_scripts();
                }
            }
            DevToolsAction::RefreshStorage => self.devtools_refresh_storage(),
            DevToolsAction::ClearStorage(kind) => {
                match kind {
                    AppStorageTab::Cookies => {
                        let _ = self.send_eval_code("/*slop-eval*/document.cookie.split(';').forEach(c => { const n = c.split('=')[0].trim(); if (n) document.cookie = n + '=; expires=Thu, 01 Jan 1970 00:00:00 GMT; path=/'; })".into());
                        self.devtools.cookies.clear();
                    }
                    AppStorageTab::LocalStorage => {
                        let _ = self.send_eval_code("/*slop-eval*/try { localStorage.clear(); } catch (_) {}".into());
                        self.devtools.local_storage.clear();
                    }
                    AppStorageTab::SessionStorage => {
                        let _ = self.send_eval_code("/*slop-eval*/try { sessionStorage.clear(); } catch (_) {}".into());
                        self.devtools.session_storage.clear();
                    }
                }
            }
            DevToolsAction::DeleteStorageKey { tab, key } => {
                let kjson = crate::devtools_inspect::json_str(&key);
                match tab {
                    AppStorageTab::Cookies => {
                        let _ = self.send_eval_code(format!("/*slop-eval*/document.cookie = {kjson} + '=; expires=Thu, 01 Jan 1970 00:00:00 GMT; path=/';"));
                        self.devtools.cookies.retain(|(k, _)| k != &key);
                    }
                    AppStorageTab::LocalStorage => {
                        let _ = self.send_eval_code(format!("/*slop-eval*/try {{ localStorage.removeItem({kjson}); }} catch (_) {{}}"));
                        self.devtools.local_storage.retain(|(k, _)| k != &key);
                    }
                    AppStorageTab::SessionStorage => {
                        let _ = self.send_eval_code(format!("/*slop-eval*/try {{ sessionStorage.removeItem({kjson}); }} catch (_) {{}}"));
                        self.devtools.session_storage.retain(|(k, _)| k != &key);
                    }
                }
                self.show_toast(format!("Tog bort {key}"));
            }
            DevToolsAction::RefreshMemory => self.devtools_refresh_memory(),
            DevToolsAction::ToggleProfiler(start) => {
                self.devtools.profiler_active = start;
                if self.remote.is_some() {
                    self.send_remote_dt(if start { "dt_dbg:prof_start" } else { "dt_dbg:prof_stop" }.into(), "dt_dbg".into());
                } else if let Some(ev) = &self.page_events {
                    let _ = ev.send(crate::PageEvent::DevToolsProfiler(start));
                    if !start {
                        self.devtools_refresh_scripts();
                    }
                }
            }
        }
        self.request_redraw();
    }

    pub(crate) fn devtools_apply_payload(&mut self, kind: &str, body: &[u8]) {
        let text = String::from_utf8_lossy(body);
        match kind {
            "dt_tree" => {
                if let Some(rows) = crate::devtools_inspect::dom_tree_from_json(&text) {
                    self.devtools.set_dom_rows(rows);
                    if self.devtools.selected_detail.is_none() {
                        if let Some(nid) = self.devtools.selected_node {
                            self.send_remote_dt(format!("dt_node:{nid}"), "dt_node".into());
                        }
                    }
                }
            }
            "dt_node" => {
                self.devtools.set_node_detail(crate::devtools_inspect::node_detail_from_json(&text));
            }
            "dt_hit" => {
                self.devtools.picker_hit = crate::devtools_inspect::hit_result_from_json(&text);
            }
            "dt_pick_select" => {
                if let Some(hit) = crate::devtools_inspect::hit_result_from_json(&text) {
                    self.devtools.tab = DevToolsTab::Elements;
                    self.devtools_select_node(hit.node_id);
                }
            }
            "dt_mutated" => {
                self.devtools_refresh_dom();
            }
            "dt_scripts" => {
                if let Some(arr) = crate::devtools_inspect::parse_json(&text).and_then(|v| v.as_arr().map(|a| a.to_vec())) {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        if let (Some(id), Some(url), Some(lines), Some(src)) = (
                            item.get("id").and_then(|v| v.as_u64()),
                            item.get("url").and_then(|v| v.as_str()),
                            item.get("lines").and_then(|v| v.as_u64()),
                            item.get("src").and_then(|v| v.as_str()),
                        ) {
                            out.push(ScriptSnapshot {
                                id: id as u32,
                                url: url.to_string(),
                                source: src.to_string(),
                                line_count: lines as u32,
                            });
                        }
                    }
                    self.devtools.scripts = out;
                    if self.devtools.selected_script.is_none() && !self.devtools.scripts.is_empty() {
                        self.devtools.selected_script = Some(0);
                    }
                }
            }
            "dt_dbg" => {
                if let Some(obj) = crate::devtools_inspect::parse_json(&text) {
                    self.devtools.pause_on_exceptions = obj.get("pause_exc").and_then(|v| v.as_bool()).unwrap_or(false);
                    self.devtools.profiler_active = obj.get("prof_active").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(rep) = obj.get("prof_report").and_then(|v| v.as_str()) {
                        if !rep.is_empty() {
                            self.devtools.profiler_report = rep.to_string();
                        }
                    }
                    if let Some(bps) = obj.get("bps").and_then(|v| v.as_arr()) {
                        self.devtools.breakpoints = bps
                            .iter()
                            .filter_map(|b| {
                                Some(BreakpointEntry {
                                    id: b.get("id")?.as_u64()? as u32,
                                    url: b.get("url")?.as_str()?.to_string(),
                                    line: b.get("line")?.as_u64()? as u32,
                                    condition: None,
                                    enabled: b.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
                                })
                            })
                            .collect();
                    }
                    self.devtools.paused = obj.get("paused").and_then(|p| {
                        let reason = p.get("reason")?.as_str()?.to_string();
                        let frames = p
                            .get("frames")
                            .and_then(|v| v.as_arr())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|f| {
                                        Some(slop_js::CallFrameInfo {
                                            index: f.get("idx")?.as_usize()?,
                                            function_name: f.get("fn")?.as_str()?.to_string(),
                                            url: f.get("url")?.as_str()?.to_string(),
                                            line: f.get("line")?.as_u64()? as u32,
                                            column: f.get("col")?.as_u64()? as u32,
                                            script_id: f.get("sid").and_then(|v| v.as_u64()).map(|n| n as u32),
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let locals = p
                            .get("locals")
                            .and_then(|v| v.as_arr())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| {
                                        Some(slop_js::LocalVar {
                                            name: v.get("n")?.as_str()?.to_string(),
                                            value: v.get("v")?.as_str()?.to_string(),
                                            type_name: v.get("t")?.as_str()?.to_string(),
                                            scope: v.get("s")?.as_str()?.to_string(),
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        Some(PausedSnapshot { reason, frames, locals })
                    });
                }
            }
            "dt_eval_frame" => {
                if let Some(val) = crate::devtools_inspect::parse_json(&text).and_then(|v| v.get("value")?.as_str().map(str::to_string)) {
                    self.devtools.eval_frame_out = val;
                }
            }
            "dt_memory" => {
                if let Some(obj) = crate::devtools_inspect::parse_json(&text) {
                    if let Some(rss) = obj.get("rss_bytes").and_then(|v| v.as_u64()) {
                        self.devtools.memory_lines.retain(|(k, _)| !k.starts_with("Renderer "));
                        self.devtools.memory_lines.push(("Renderer RSS".into(), fmt_bytes(rss as usize)));
                        if let Some(pb) = obj.get("private_bytes").and_then(|v| v.as_u64()) {
                            self.devtools.memory_lines.push(("Renderer Private".into(), fmt_bytes(pb as usize)));
                        }
                        if let Some(dn) = obj.get("dom_nodes").and_then(|v| v.as_u64()) {
                            self.devtools.memory_lines.push(("Renderer DOM-noder".into(), dn.to_string()));
                        }
                        if let Some(lb) = obj.get("layout_boxes").and_then(|v| v.as_u64()) {
                            self.devtools.memory_lines.push(("Renderer Layout-boxar".into(), lb.to_string()));
                        }
                        if let Some(ib) = obj.get("images_bytes").and_then(|v| v.as_u64()) {
                            self.devtools.memory_lines.push(("Renderer Bilder".into(), fmt_bytes(ib as usize)));
                        }
                    }
                }
            }
            "dt_net_resend_done" => {
                let msg = text.into_owned();
                if let Some(d) = &mut self.devtools.resend_draft {
                    d.status_msg = msg.clone();
                }
                self.devtools_refresh_network();
                if !self.devtools.net_entries.is_empty() {
                    self.devtools.net_selected = Some(self.devtools.net_entries.len() - 1);
                }
                self.show_toast(msg);
            }
            _ => {}
        }
        self.request_redraw();
    }

    pub(crate) fn devtools_ingest_console_storage(&mut self, line: &str) -> bool {
        let Some(rest) = line.strip_prefix("__SLOP_DT_STORAGE__") else {
            return false;
        };
        if let Some(obj) = crate::devtools_inspect::parse_json(rest) {
            let parse_pairs = |key: &str| -> Vec<(String, String)> {
                obj.get(key)
                    .and_then(|v| v.as_arr())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| {
                                let a = p.as_arr()?;
                                Some((a.first()?.as_str()?.to_string(), a.get(1)?.as_str()?.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            self.devtools.local_storage = parse_pairs("ls");
            self.devtools.session_storage = parse_pairs("ss");
            self.request_redraw();
        }
        true
    }
}

fn entry_is_image(entry: &NetEntry) -> bool {
    if entry.content_type.starts_with("image/") || entry.destination.eq_ignore_ascii_case("Image") {
        return true;
    }
    let path = entry.url.split('?').next().unwrap_or(&entry.url).to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".gif", ".svg", ".ico", ".bmp", ".avif", ".jxl"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

fn entry_is_json(entry: &NetEntry) -> bool {
    if entry.content_type.contains("json") {
        return true;
    }
    entry.body_preview.as_deref().is_some_and(|s| {
        let t = s.trim_start();
        t.starts_with('{') || t.starts_with('[')
    })
}

fn detect_binary_format(content_type: &str, data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "PNG";
    }
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "JPEG";
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return "WebP";
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return "GIF";
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        if data[8..12].starts_with(b"avif") || data[8..12].starts_with(b"avis") {
            return "AVIF";
        }
        return "MP4/ISOBMFF";
    }
    if data.starts_with(&[0xFF, 0x0A]) || (data.len() >= 12 && &data[..12] == b"\x00\x00\x00\x0CJXL \r\n\x87\n") {
        return "JPEG XL";
    }
    if data.starts_with(b"BM") {
        return "BMP";
    }
    if data.starts_with(&[0x00, 0x00, 0x01, 0x00]) || data.starts_with(&[0x00, 0x00, 0x02, 0x00]) {
        return "ICO";
    }
    if content_type.contains("svg") || slop_svg::sniff(data) {
        return "SVG";
    }
    if data.starts_with(b"wOF2") {
        return "WOFF2-teckensnitt";
    }
    if data.starts_with(b"wOFF") {
        return "WOFF-teckensnitt";
    }
    if data.starts_with(b"OTTO") {
        return "OpenType-teckensnitt";
    }
    if data.starts_with(&[0x00, 0x01, 0x00, 0x00]) {
        return "TrueType-teckensnitt";
    }
    if data.starts_with(b"%PDF-") {
        return "PDF";
    }
    if data.starts_with(b"\0asm") {
        return "WebAssembly";
    }
    if data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return "WebM/Matroska";
    }
    if data.starts_with(b"ID3") || (data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0) {
        return "MP3";
    }
    if data.starts_with(b"OggS") {
        return "Ogg";
    }
    if data.starts_with(b"PK\x03\x04") {
        return "ZIP";
    }
    if data.starts_with(&[0x1F, 0x8B]) {
        return "GZIP";
    }
    if content_type.starts_with("image/") {
        return "Bild";
    }
    if content_type.starts_with("font/") {
        return "Teckensnitt";
    }
    if content_type.starts_with("audio/") {
        return "Ljud";
    }
    if content_type.starts_with("video/") {
        return "Video";
    }
    "Binärdata"
}

fn decode_net_preview(url: &str, content_type: &str, raw: &[u8]) -> Option<NetImagePreview> {
    let pic = view::Picture::decode(raw)?;
    let (natural_w, natural_h) = (pic.image.width, pic.image.height);
    if natural_w == 0 || natural_h == 0 {
        return None;
    }
    let frames = pic.animation.as_ref().map_or(1, |a| a.frames.len());
    let format = detect_binary_format(content_type, raw);
    Some(NetImagePreview {
        key: (url.to_string(), raw.len()),
        natural_w,
        natural_h,
        frames,
        format,
        image: pic.image,
        scaled_key: (0, 0),
        scaled_rgba: Vec::new(),
    })
}

/// Bilinear RGBA resize for crisp DevTools image previews.
fn scale_rgba_bilinear(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return Vec::new();
    }
    if sw == dw && sh == dh && src.len() >= (sw as usize) * (sh as usize) * 4 {
        return src[..(sw as usize) * (sh as usize) * 4].to_vec();
    }
    let (sw_u, sh_u, dw_u, dh_u) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw_u * dh_u * 4];
    if src.len() < sw_u * sh_u * 4 {
        return out;
    }
    let sx_ratio = sw as f32 / dw as f32;
    let sy_ratio = sh as f32 / dh as f32;
    for y in 0..dh_u {
        let fy = ((y as f32 + 0.5) * sy_ratio - 0.5).clamp(0.0, (sh_u - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh_u - 1);
        let wy = fy - y0 as f32;
        for x in 0..dw_u {
            let fx = ((x as f32 + 0.5) * sx_ratio - 0.5).clamp(0.0, (sw_u - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw_u - 1);
            let wx = fx - x0 as f32;
            let i00 = (y0 * sw_u + x0) * 4;
            let i10 = (y0 * sw_u + x1) * 4;
            let i01 = (y1 * sw_u + x0) * 4;
            let i11 = (y1 * sw_u + x1) * 4;
            let dst = (y * dw_u + x) * 4;
            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;
            for c in 0..4 {
                let v = src[i00 + c] as f32 * w00
                    + src[i10 + c] as f32 * w10
                    + src[i01 + c] as f32 * w01
                    + src[i11 + c] as f32 * w11;
                out[dst + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Draws a light Chrome-style transparency checkerboard behind image previews so
/// both dark logos/SVGs and light icons remain clearly visible.
fn paint_checkerboard(canvas: &mut Canvas, x: i32, y: i32, w: i32, h: i32, cell: i32) {
    let cell = cell.max(4);
    let light = rgb(232, 232, 236);
    let mid = rgb(198, 198, 204);
    canvas.fill_rect(x, y, w, h, light);
    let mut cy = 0;
    let mut row = 0;
    while cy < h {
        let ch = cell.min(h - cy);
        let mut cx = if row % 2 == 0 { 0 } else { cell };
        while cx < w {
            let cw = cell.min(w - cx);
            canvas.fill_rect(x + cx, y + cy, cw, ch, mid);
            cx += cell * 2;
        }
        cy += cell;
        row += 1;
    }
}

/// Pretty-prints valid JSON with 2-space indentation; falls back to raw input if invalid.
fn pretty_json(raw: &str) -> String {
    let trimmed = raw.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + raw.len() / 4);
    let mut indent: usize = 0;
    let mut in_str = false;
    let mut esc = false;
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = trimmed[i..].chars().next().unwrap();
        let clen = ch.len_utf8();
        if in_str {
            out.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
        } else {
            match ch {
                '"' => {
                    in_str = true;
                    out.push(ch);
                }
                '{' | '[' => {
                    out.push(ch);
                    // Keep empty `{}` / `[]` compact.
                    let rest = trimmed[i + clen..].trim_start();
                    let closing = if ch == '{' { '}' } else { ']' };
                    if !rest.starts_with(closing) {
                        indent += 1;
                        out.push('\n');
                        for _ in 0..indent {
                            out.push_str("  ");
                        }
                    }
                }
                '}' | ']' => {
                    let prev_open = out.ends_with('{') || out.ends_with('[');
                    if !prev_open {
                        indent = indent.saturating_sub(1);
                        out.push('\n');
                        for _ in 0..indent {
                            out.push_str("  ");
                        }
                    }
                    out.push(ch);
                }
                ',' => {
                    out.push(',');
                    out.push('\n');
                    for _ in 0..indent {
                        out.push_str("  ");
                    }
                }
                ':' => {
                    out.push_str(": ");
                }
                c if c.is_ascii_whitespace() => {}
                _ => out.push(ch),
            }
        }
        i += clen;
    }
    if in_str { raw.to_string() } else { out }
}

/// Formats a compact 16-byte-per-line hex + ASCII dump of `data` (up to `max_bytes`).
fn format_hex_dump(data: &[u8], max_bytes: usize) -> Vec<String> {
    let take = data.len().min(max_bytes);
    let mut lines = Vec::with_capacity(take.div_ceil(16) + 1);
    for (row, chunk) in data[..take].chunks(16).enumerate() {
        let mut s = format!("{:06x}  ", row * 16);
        for i in 0..16 {
            if let Some(&b) = chunk.get(i) {
                s.push_str(&format!("{b:02x} "));
            } else {
                s.push_str("   ");
            }
            if i == 7 {
                s.push(' ');
            }
        }
        s.push(' ');
        for &b in chunk {
            s.push(if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' });
        }
        lines.push(s);
    }
    if data.len() > take {
        lines.push(format!("… ({} bytes totalt)", data.len()));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_net(id: usize, method: &str, url: &str, status: Option<u16>, bytes: usize, elapsed_ms: f64, ct: &str) -> NetEntry {
        NetEntry {
            id,
            start_ms: id as f64 * 10.0,
            elapsed_ms,
            method: method.into(),
            url: url.into(),
            status,
            error: None,
            blocked: false,
            cached: false,
            bytes,
            content_type: ct.into(),
            destination: String::new(),
            referrer: String::new(),
            headers: Vec::new(),
            body_preview: None,
            raw_body: None,
        }
    }

    #[test]
    fn net_sort_toggle_cycles_default_reverse_none() {
        let mut st = DevToolsState::default();
        assert_eq!(st.net_sort, None);
        // Size defaults to descending, then ascending, then unsorted.
        st.toggle_net_sort(NetSortCol::Size);
        assert_eq!(st.net_sort, Some((NetSortCol::Size, false)));
        st.toggle_net_sort(NetSortCol::Size);
        assert_eq!(st.net_sort, Some((NetSortCol::Size, true)));
        st.toggle_net_sort(NetSortCol::Size);
        assert_eq!(st.net_sort, None);

        // Name defaults to ascending; switching column resets to new column's default.
        st.toggle_net_sort(NetSortCol::Name);
        assert_eq!(st.net_sort, Some((NetSortCol::Name, true)));
        st.toggle_net_sort(NetSortCol::Time);
        assert_eq!(st.net_sort, Some((NetSortCol::Time, false)));
    }

    #[test]
    fn net_sort_orders_entries_by_each_column() {
        let entries = vec![
            mk_net(0, "POST", "https://ex.test/zeta.js", Some(404), 500, 120.0, "application/javascript"),
            mk_net(1, "GET", "https://ex.test/alpha.css", Some(200), 2000, 45.0, "text/css"),
            mk_net(2, "GET", "https://ex.test/mid.png", Some(304), 100, 250.0, "image/png"),
        ];

        let run = |col: NetSortCol, asc: bool| -> Vec<usize> {
            let mut rows: Vec<(usize, &NetEntry)> = entries.iter().enumerate().collect();
            sort_net_entries(&mut rows, Some((col, asc)));
            rows.into_iter().map(|(i, _)| i).collect()
        };

        assert_eq!(run(NetSortCol::Status, true), vec![1, 2, 0]);
        assert_eq!(run(NetSortCol::Status, false), vec![0, 2, 1]);
        assert_eq!(run(NetSortCol::Name, true), vec![1, 2, 0]);
        assert_eq!(run(NetSortCol::Size, false), vec![1, 0, 2]);
        assert_eq!(run(NetSortCol::Size, true), vec![2, 0, 1]);
        assert_eq!(run(NetSortCol::Time, false), vec![2, 0, 1]);
        assert_eq!(run(NetSortCol::Method, true), vec![1, 2, 0]);
    }

    #[test]
    fn viewport_insets_match_dock_and_clamping() {
        let mut st = DevToolsState::default();
        assert_eq!(st.viewport_insets_px(1200.0, 900.0, 72.0, 1.0), (0.0, 0.0));

        st.open = true;
        st.dock = DockSide::Bottom;
        st.bottom_height = 320.0;
        assert_eq!(st.viewport_insets_px(1200.0, 900.0, 72.0, 1.0), (0.0, 320.0));
        // High-DPI scales insets cleanly.
        assert_eq!(st.viewport_insets_px(2400.0, 1800.0, 72.0, 2.0), (0.0, 640.0));

        st.dock = DockSide::Right;
        st.right_width = 450.0;
        assert_eq!(st.viewport_insets_px(1200.0, 900.0, 72.0, 1.0), (450.0, 0.0));
        // Narrow window clamps right dock so the page keeps at least 220 CSS px.
        assert_eq!(st.viewport_insets_px(600.0, 900.0, 72.0, 1.0), (380.0, 0.0));
    }

    #[test]
    fn preview_helpers_format_json_hex_binary_and_scale_images() {
        let pretty = pretty_json(r#"{"a":1,"b":[true,{}],"c":"x:y"}"#);
        assert_eq!(
            pretty,
            "{\n  \"a\": 1,\n  \"b\": [\n    true,\n    {}\n  ],\n  \"c\": \"x:y\"\n}"
        );

        assert_eq!(detect_binary_format("image/png", b"\x89PNG\r\n\x1a\n1234"), "PNG");
        assert_eq!(detect_binary_format("image/jpeg", &[0xFF, 0xD8, 0xFF, 0xE0]), "JPEG");
        assert_eq!(detect_binary_format("font/woff2", b"wOF20000"), "WOFF2-teckensnitt");
        assert_eq!(detect_binary_format("application/pdf", b"%PDF-1.7"), "PDF");

        let dump = format_hex_dump(b"Hello\x00World!", 64);
        assert_eq!(dump.len(), 1);
        assert!(dump[0].contains("48 65 6c 6c 6f 00"));
        assert!(dump[0].ends_with("Hello.World!"));

        // 2x2 solid red RGBA scaled to 1x1 stays solid red.
        let src = [255, 0, 0, 255].repeat(4);
        let scaled = scale_rgba_bilinear(&src, 2, 2, 1, 1);
        assert_eq!(scaled, vec![255, 0, 0, 255]);

        // Decode an inline SVG via decode_net_preview.
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='24' height='12'><rect width='24' height='12' fill='red'/></svg>";
        let prev = decode_net_preview("https://ex.test/logo.svg", "image/svg+xml", svg).expect("SVG preview");
        assert_eq!((prev.natural_w, prev.natural_h, prev.format), (24, 12, "SVG"));
    }

    #[test]
    fn json_tree_collapses_and_decodes_jwt_and_timestamps() {
        let val = crate::devtools_inspect::parse_json(r#"{"ime":{"language":"sv","list":[1,2]},"ok":true,"n":null}"#).unwrap();
        let mut collapsed = HashSet::new();
        let open_rows = build_json_tree_rows(&val, &collapsed, 500);
        assert!(open_rows.len() >= 8);
        assert!(open_rows.iter().any(|r| r.key.as_deref() == Some("language")));

        collapsed.insert("$.ime".into());
        let folded_rows = build_json_tree_rows(&val, &collapsed, 500);
        assert!(folded_rows.len() < open_rows.len());
        assert!(!folded_rows.iter().any(|r| r.key.as_deref() == Some("language")));

        // JWT decoding: {"alg":"HS256"}.{"sub":"123","name":"Ada"}.sig
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMiLCJuYW1lIjoiQWRhIn0.sig";
        let decoded = decode_jwt_json(jwt).expect("jwt should decode");
        assert!(decoded.get("payload").and_then(|p| p.get("name")).and_then(|n| n.as_str()) == Some("Ada"));

        // Unix timestamp hint (ms & s)
        let ts = format_unix_timestamp_hint("1797437111600").expect("ms timestamp");
        assert!(ts.starts_with("2026-12-16 "));
        assert!(format_unix_timestamp_hint("70").is_none());
    }
}

// ---------------------------------------------------------------------
// Syntax-Highlighted, Collapsible JSON Tree View + JWT & Timestamp Helpers

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsonValKind {
    ObjOpen,
    ArrOpen,
    Close,
    Str,
    Num,
    Bool,
    Null,
}

struct JsonTreeRow {
    path: String,
    depth: usize,
    collapsible: bool,
    collapsed: bool,
    key: Option<String>,
    kind: JsonValKind,
    val_text: String,
    trailing_comma: bool,
    hint: Option<String>,
}

fn looks_like_json(s: &str) -> bool {
    let t = s.trim();
    (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']'))
}

fn parse_storage_json(val: &str) -> Option<crate::devtools_inspect::JsonVal> {
    if looks_like_json(val) {
        if let Some(j) = crate::devtools_inspect::parse_json(val) {
            return Some(j);
        }
    }
    decode_jwt_json(val)
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    };
    let bytes: Vec<u8> = input.bytes().filter(|&b| b != b'=' && !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk.len() >= 3 {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk.len() == 4 {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

/// Decodes a 3-part JWT (`header.payload.signature`) into a structured `{ header, payload, signature }` JsonVal.
fn decode_jwt_json(s: &str) -> Option<crate::devtools_inspect::JsonVal> {
    use crate::devtools_inspect::{JsonVal, parse_json};
    let t = s.trim();
    if !t.starts_with("eyJ") {
        return None;
    }
    let mut parts = t.split('.');
    let h_b64 = parts.next()?;
    let p_b64 = parts.next()?;
    let sig = parts.next()?;
    if parts.next().is_some() || h_b64.len() < 4 || p_b64.len() < 4 {
        return None;
    }
    let h_str = String::from_utf8(decode_base64url(h_b64)?).ok()?;
    let p_str = String::from_utf8(decode_base64url(p_b64)?).ok()?;
    let h_json = parse_json(&h_str)?;
    let p_json = parse_json(&p_str)?;
    Some(JsonVal::Obj(vec![
        ("header".into(), h_json),
        ("payload".into(), p_json),
        ("signature".into(), JsonVal::Str(sig.to_string())),
    ]))
}

/// Detects Unix timestamps (seconds or milliseconds between 2000-01-01 and 2100-01-01)
/// and formats them as human-readable UTC timestamps.
fn format_unix_timestamp_hint(s: &str) -> Option<String> {
    let t = s.trim();
    if !(t.len() == 10 || t.len() == 13) || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let raw: u64 = t.parse().ok()?;
    let (secs, ms) = if t.len() == 13 { (raw / 1000, Some(raw % 1000)) } else { (raw, None) };
    // 2000-01-01..2100-01-01
    if !(946_684_800..=4_102_444_800).contains(&secs) {
        return None;
    }
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    Some(match ms {
        Some(ms) => format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{sec:02}.{ms:03} UTC"),
        None => format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{sec:02} UTC"),
    })
}

fn collect_collapsible_paths(val: &crate::devtools_inspect::JsonVal, path: &str, min_depth: usize, out: &mut HashSet<String>) {
    fn walk(val: &crate::devtools_inspect::JsonVal, path: &str, depth: usize, min_depth: usize, out: &mut HashSet<String>) {
        use crate::devtools_inspect::JsonVal;
        match val {
            JsonVal::Obj(entries) if !entries.is_empty() => {
                if depth >= min_depth {
                    out.insert(path.to_string());
                }
                for (k, v) in entries.iter().take(400) {
                    walk(v, &format!("{path}.{k}"), depth + 1, min_depth, out);
                }
            }
            JsonVal::Arr(items) if !items.is_empty() => {
                if depth >= min_depth {
                    out.insert(path.to_string());
                }
                for (i, v) in items.iter().take(400).enumerate() {
                    walk(v, &format!("{path}[{i}]"), depth + 1, min_depth, out);
                }
            }
            _ => {}
        }
    }
    walk(val, path, 0, min_depth, out);
}

fn format_json_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

fn build_json_tree_rows(val: &crate::devtools_inspect::JsonVal, collapsed: &HashSet<String>, max_rows: usize) -> Vec<JsonTreeRow> {
    fn push_node(
        val: &crate::devtools_inspect::JsonVal,
        path: String,
        depth: usize,
        key: Option<String>,
        trailing_comma: bool,
        collapsed: &HashSet<String>,
        out: &mut Vec<JsonTreeRow>,
        max_rows: usize,
    ) {
        use crate::devtools_inspect::JsonVal;
        if out.len() >= max_rows {
            return;
        }
        match val {
            JsonVal::Obj(entries) => {
                if entries.is_empty() {
                    out.push(JsonTreeRow {
                        path,
                        depth,
                        collapsible: false,
                        collapsed: false,
                        key,
                        kind: JsonValKind::ObjOpen,
                        val_text: "{}".into(),
                        trailing_comma,
                        hint: None,
                    });
                    return;
                }
                let is_col = collapsed.contains(&path);
                let summary = if is_col {
                    format!("{{ … {} nycklar }}", entries.len())
                } else {
                    format!("{{  // {}", entries.len())
                };
                out.push(JsonTreeRow {
                    path: path.clone(),
                    depth,
                    collapsible: true,
                    collapsed: is_col,
                    key,
                    kind: JsonValKind::ObjOpen,
                    val_text: summary,
                    trailing_comma: is_col && trailing_comma,
                    hint: None,
                });
                if !is_col {
                    let len = entries.len();
                    for (i, (k, v)) in entries.iter().enumerate() {
                        if out.len() >= max_rows {
                            break;
                        }
                        push_node(
                            v,
                            format!("{path}.{k}"),
                            depth + 1,
                            Some(k.clone()),
                            i + 1 < len,
                            collapsed,
                            out,
                            max_rows,
                        );
                    }
                    if out.len() < max_rows {
                        out.push(JsonTreeRow {
                            path,
                            depth,
                            collapsible: false,
                            collapsed: false,
                            key: None,
                            kind: JsonValKind::Close,
                            val_text: "}".into(),
                            trailing_comma,
                            hint: None,
                        });
                    }
                }
            }
            JsonVal::Arr(items) => {
                if items.is_empty() {
                    out.push(JsonTreeRow {
                        path,
                        depth,
                        collapsible: false,
                        collapsed: false,
                        key,
                        kind: JsonValKind::ArrOpen,
                        val_text: "[]".into(),
                        trailing_comma,
                        hint: None,
                    });
                    return;
                }
                let is_col = collapsed.contains(&path);
                let summary = if is_col {
                    format!("[ … {} objekt ]", items.len())
                } else {
                    format!("[  // {}", items.len())
                };
                out.push(JsonTreeRow {
                    path: path.clone(),
                    depth,
                    collapsible: true,
                    collapsed: is_col,
                    key,
                    kind: JsonValKind::ArrOpen,
                    val_text: summary,
                    trailing_comma: is_col && trailing_comma,
                    hint: None,
                });
                if !is_col {
                    let len = items.len();
                    for (i, v) in items.iter().enumerate() {
                        if out.len() >= max_rows {
                            break;
                        }
                        push_node(
                            v,
                            format!("{path}[{i}]"),
                            depth + 1,
                            None,
                            i + 1 < len,
                            collapsed,
                            out,
                            max_rows,
                        );
                    }
                    if out.len() < max_rows {
                        out.push(JsonTreeRow {
                            path,
                            depth,
                            collapsible: false,
                            collapsed: false,
                            key: None,
                            kind: JsonValKind::Close,
                            val_text: "]".into(),
                            trailing_comma,
                            hint: None,
                        });
                    }
                }
            }
            JsonVal::Str(s) => {
                let mut shown: String = s.chars().take(160).map(|c| match c {
                    '\n' => '↵',
                    '\r' | '\t' => ' ',
                    _ => c,
                }).collect();
                let clipped = s.chars().count() > 160;
                if clipped {
                    shown.push('…');
                }
                let hint = if clipped { Some(format!("({} tecken)", s.len())) } else { format_unix_timestamp_hint(s) };
                out.push(JsonTreeRow {
                    path,
                    depth,
                    collapsible: false,
                    collapsed: false,
                    key,
                    kind: JsonValKind::Str,
                    val_text: format!("\"{shown}\""),
                    trailing_comma,
                    hint,
                });
            }
            JsonVal::Num(n) => {
                let num_s = format_json_number(*n);
                let hint = format_unix_timestamp_hint(&num_s);
                out.push(JsonTreeRow {
                    path,
                    depth,
                    collapsible: false,
                    collapsed: false,
                    key,
                    kind: JsonValKind::Num,
                    val_text: num_s,
                    trailing_comma,
                    hint,
                });
            }
            JsonVal::Bool(b) => {
                out.push(JsonTreeRow {
                    path,
                    depth,
                    collapsible: false,
                    collapsed: false,
                    key,
                    kind: JsonValKind::Bool,
                    val_text: if *b { "true" } else { "false" }.into(),
                    trailing_comma,
                    hint: None,
                });
            }
            JsonVal::Null => {
                out.push(JsonTreeRow {
                    path,
                    depth,
                    collapsible: false,
                    collapsed: false,
                    key,
                    kind: JsonValKind::Null,
                    val_text: "null".into(),
                    trailing_comma,
                    hint: None,
                });
            }
        }
    }
    let mut rows = Vec::new();
    push_node(val, "$".into(), 0, None, false, collapsed, &mut rows, max_rows);
    rows
}

#[allow(clippy::too_many_arguments)]
fn paint_json_tree(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    root: &crate::devtools_inspect::JsonVal,
    collapsed: &HashSet<String>,
    scroll: usize,
    area: Rect,
    cursor: (f32, f32),
    theme: &Theme,
    s: f32,
    mono: slop_gfx::FontKey,
    fsz: f32,
    toggles_out: &mut Vec<(String, Rect)>,
) {
    let rows = build_json_tree_rows(root, collapsed, 1500);
    let lh = 17.0 * s;
    let indent_w = 14.0 * s;
    let pad_x = 8.0 * s;
    let max_x = area.x + area.w - 6.0 * s;
    let start = scroll.min(rows.len().saturating_sub(1));

    // Syntax colors (crisp dark-theme DevTools palette)
    let key_col = rgb(136, 206, 250);
    let str_col = rgb(163, 217, 134);
    let num_col = rgb(255, 198, 109);
    let bool_col = rgb(198, 138, 255);
    let null_col = rgb(244, 135, 135);
    let punct_col = theme.console_muted;
    let guide_col = theme.console_border;

    let mut y = area.y + 4.0 * s;
    for row in rows.iter().skip(start) {
        if y + lh > area.y + area.h {
            break;
        }
        let rr = Rect::new(area.x, y, area.w, lh);
        if rr.contains(cursor.0, cursor.1) {
            canvas.blend_rect(rr.x as i32, rr.y as i32, rr.w as i32, rr.h as i32, theme.console_border, 70);
        }
        // Subtle vertical indent guides
        for d in 0..row.depth {
            let gx = (area.x + pad_x + 5.0 * s + d as f32 * indent_w) as i32;
            canvas.blend_rect(gx, y as i32, 1, lh as i32, guide_col, 110);
        }
        let mut x = area.x + pad_x + row.depth as f32 * indent_w;
        let base_y = y + 12.5 * s;

        if row.collapsible {
            let tw_r = Rect::new(area.x, y, area.w, lh);
            let arrow = if row.collapsed { "▸ " } else { "▾ " };
            fonts.get(mono).draw(canvas, arrow, x, base_y, fsz, theme.accent_text);
            x += fonts.get(mono).measure(arrow, fsz);
            toggles_out.push((row.path.clone(), tw_r));
        } else {
            x += 12.0 * s;
        }

        if let Some(k) = &row.key {
            let ks = format!("\"{k}\"");
            fonts.get(mono).draw_clipped(canvas, &ks, x, base_y, fsz, key_col, max_x);
            x += fonts.get(mono).measure(&ks, fsz);
            if x < max_x {
                fonts.get(mono).draw_clipped(canvas, ": ", x, base_y, fsz, punct_col, max_x);
                x += fonts.get(mono).measure(": ", fsz);
            }
        }

        let vcol = match row.kind {
            JsonValKind::Str => str_col,
            JsonValKind::Num => num_col,
            JsonValKind::Bool => bool_col,
            JsonValKind::Null => null_col,
            JsonValKind::ObjOpen | JsonValKind::ArrOpen | JsonValKind::Close => punct_col,
        };
        if x < max_x {
            // For open `{  // N`, highlight bracket vs dimmed count comment
            if let Some((brace, comment)) = row.val_text.split_once("  // ") {
                fonts.get(mono).draw_clipped(canvas, brace, x, base_y, fsz, theme.console_text, max_x);
                x += fonts.get(mono).measure(brace, fsz);
                let cm = format!("  {comment} poster");
                fonts.get(mono).draw_clipped(canvas, &cm, x, base_y, fsz - 0.5 * s, punct_col, max_x);
                x += fonts.get(mono).measure(&cm, fsz - 0.5 * s);
            } else {
                fonts.get(mono).draw_clipped(canvas, &row.val_text, x, base_y, fsz, vcol, max_x);
                x += fonts.get(mono).measure(&row.val_text, fsz);
            }
        }
        if row.trailing_comma && x < max_x {
            fonts.get(mono).draw_clipped(canvas, ",", x, base_y, fsz, punct_col, max_x);
            x += fonts.get(mono).measure(",", fsz);
        }
        if let Some(hint) = &row.hint
            && x + 8.0 * s < max_x
        {
            let hs = format!("  // {hint}");
            fonts.get(mono).draw_clipped(canvas, &hs, x, base_y, fsz - 0.5 * s, punct_col, max_x);
        }
        y += lh;
    }
}


