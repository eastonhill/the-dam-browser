//! Context menus, browser menu, tab menus, history menus and tab switcher:
//! grouped with separators, icons, inline zoom row, and keyboard navigation.

use crate::icons::Icon;
use crate::power;
use crate::settings::{Density, ThemeMode};
use slop_url::Url;

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Non-interactive thin horizontal divider.
    Separator,
    OpenLinkInNewTab(Url),
    /// Preview a link in a lightweight floating Peek overlay (`Shift+Click`).
    PeekLink(Url),
    /// Selected plain text that looks like a URL, opened in a new tab.
    OpenSelectedUrl(String, Url),
    CopyLinkAddress(Url),
    /// Copy a link with tracking query parameters stripped.
    CopyCleanLink(Url),
    /// Copy the visible text inside an `<a>` element.
    CopyLinkText(String),
    /// Copy `[link text](url)` as Markdown.
    CopyLinkMarkdown(String, Url),
    /// Save what the link leads to in the downloads folder.
    SaveLink(Url),
    OpenImageInNewTab(Url),
    CopyImageAddress(Url),
    SaveImage(Url),
    Copy(String),
    /// Search the web for the selected text, in a new tab.
    SearchFor(String),
    Back,
    Forward,
    Reload,
    /// Hard reload bypassing cache (`Ctrl+Shift+R`).
    HardReload,
    /// Address field: paste the clipboard and go there.
    PasteAndGo,
    CopyAddress,
    /// Copy current page URL with tracking parameters removed (`Ctrl+Shift+C`).
    CopyCleanAddress,
    /// Copy current page as `[Title](url)`.
    CopyAsMarkdown,
    /// Step one path level up in the current URL (`Alt+↑`).
    UrlUpLevel,
    // Tab context menu
    ReloadTab(usize),
    ReloadTabNoCache(usize),
    DuplicateTab(usize),
    TogglePinTab(usize, bool),
    ToggleMuteTab(usize, bool),
    CloseTab(usize),
    CloseOtherTabs(usize),
    CloseTabsLeft(usize),
    CloseTabsRight(usize),
    /// Close non-pinned tabs sharing `host` (tab index, host, count).
    CloseSameDomainTabs(usize, String, usize),
    /// Close duplicate open tabs keeping the active/pinned copy (carries the
    /// number of closable duplicates, or `0` for the generic palette entry).
    CloseDuplicateTabs(usize),
    /// Hibernate a background tab to free RAM while preserving scroll/title/drafts.
    HibernateTab(usize),
    /// Hibernate all eligible inactive background tabs.
    HibernateInactiveTabs,
    /// Toggle Split View (side-by-side tabs) (`Ctrl+Alt+S`).
    ToggleSplitView,
    /// Open Split View with tab `0` in the right pane.
    SplitWithTab(usize),
    /// Open a new tab inside an isolated container/workspace.
    NewContainerTab(crate::containers::ContainerId),
    /// Cycle the active tab's isolated container/workspace.
    CycleTabContainer,
    /// Toggle Picture-in-Picture (PiP) floating mini-player (`Alt+P`).
    TogglePip,
    /// Sort non-pinned tabs alphabetically by domain/host.
    SortTabsByDomain,
    /// Copy all open tabs as a Markdown bullet list.
    CopyAllTabsMarkdown,
    /// Save all open web tabs into a dated bookmark folder (`Ctrl+Shift+D`).
    BookmarkAllTabs,
    /// Switch directly to tab `0` (used by the tab switcher menu).
    SwitchTab(usize, String),
    /// Jump to entry `0` steps back (`1` = immediate previous) or forward.
    GoBackSteps(usize, String),
    GoForwardSteps(usize, String),
    // The browser menu (the button at the toolbar's right end).
    NewTab,
    ReopenTab,
    /// Open the searchable command & tab palette (`Ctrl+K`).
    OpenPalette,
    /// Start interactive DOM element zapper.
    StartZapper,
    /// Reset permanently hidden (zapped) elements for the current host.
    ResetZappedHost,
    /// Toggle per-host de-sticky CSS (unstick fixed/sticky headers and banners).
    ToggleDeSticky,
    /// Toggle distraction-free Reader Mode (`F8`).
    ToggleReaderMode,
    /// Toggle automatic Reader Mode on navigation for the current host.
    ToggleAutoReader,
    /// Toggle global Smart Dark Mode for light-only sites.
    ToggleSmartDarkMode,
    /// Toggle per-host opt-out from Smart Dark Mode.
    ToggleSmartDarkHost,
    /// Show keyboard link hints over clickable elements (`Alt+F`).
    StartLinkHints,
    /// Bookmark the page, or take the bookmark away.
    Bookmark(bool),
    Find,
    /// Special inline row with `−`, `100%`, `+` controls (`pct`, `text_only`).
    ZoomRow(u32, bool),
    /// Toggle text-only zoom mode (`current` value: when true, zoom scales text only).
    ToggleTextOnlyZoom(bool),
    #[allow(dead_code)]
    ZoomIn,
    #[allow(dead_code)]
    ZoomOut,
    CycleTheme(ThemeMode),
    ToggleDensity(Density),
    /// Toggle optional vertical tab sidebar (`current` value).
    ToggleVerticalTabs(bool),
    /// Collapse/expand the vertical tab sidebar (`current_collapsed` value).
    ToggleVerticalTabsCollapse(bool),
    /// Toggle auto-hide mode for the vertical tab sidebar (`current_autohide` value).
    ToggleVerticalTabsAutoHide(bool),
    Console,
    InspectElement,
    Timings,
    /// Save everything about the shown page with a description (`bugreport.rs`).
    ReportBug,
    /// Fill saved login credentials for the current origin (`Ctrl+Shift+L`).
    FillPassword,
    /// One of the browser's own pages (about:history, about:downloads, about:passwords, about:settings), in a new tab.
    Page(&'static str),
    /// Open the GitHub Releases page for a newly discovered update (`tag`, `url`).
    OpenUpdate(String, String),
    /// Pick an `<option>` inside a page's `<select>` dropdown (`select_node`, `option_index`, `label`, `selected`).
    PickOption(slop_html::NodeId, usize, String, bool),
}

impl Command {
    pub fn is_separator(&self) -> bool {
        matches!(self, Command::Separator)
    }

    pub fn is_selectable(&self) -> bool {
        !matches!(self, Command::Separator | Command::ZoomRow(_, _))
    }

    pub fn icon(&self) -> Option<Icon> {
        match self {
            Command::Separator | Command::ZoomRow(_, _) => None,
            Command::OpenLinkInNewTab(_) | Command::PeekLink(_) | Command::OpenSelectedUrl(_, _) | Command::OpenImageInNewTab(_) | Command::DuplicateTab(_) => Some(Icon::External),
            Command::CopyLinkAddress(_)
            | Command::CopyCleanLink(_)
            | Command::CopyLinkText(_)
            | Command::CopyLinkMarkdown(_, _)
            | Command::CopyImageAddress(_)
            | Command::Copy(_)
            | Command::CopyAddress
            | Command::CopyCleanAddress
            | Command::CopyAsMarkdown
            | Command::CopyAllTabsMarkdown => Some(Icon::Copy),
            Command::SaveLink(_) | Command::SaveImage(_) | Command::Page("about:downloads") | Command::OpenUpdate(_, _) => Some(Icon::Download),
            Command::SearchFor(_) | Command::Find | Command::OpenPalette => Some(Icon::Search),
            Command::Back | Command::GoBackSteps(_, _) => Some(Icon::Back),
            Command::Forward | Command::GoForwardSteps(_, _) => Some(Icon::Forward),
            Command::Reload | Command::HardReload | Command::ReloadTab(_) | Command::ReloadTabNoCache(_) => Some(Icon::Reload),
            Command::UrlUpLevel => Some(Icon::ArrowUp),
            Command::PasteAndGo => Some(Icon::External),
            Command::TogglePinTab(_, _) => Some(Icon::Pin),
            Command::ToggleMuteTab(_, true) => Some(Icon::VolumeOn),
            Command::ToggleMuteTab(_, false) => Some(Icon::VolumeOff),
            Command::CloseTab(_)
            | Command::CloseOtherTabs(_)
            | Command::CloseTabsLeft(_)
            | Command::CloseTabsRight(_)
            | Command::CloseSameDomainTabs(_, _, _)
            | Command::CloseDuplicateTabs(_) => Some(Icon::Close),
            Command::SortTabsByDomain => Some(Icon::Sort),
            Command::StartZapper | Command::ToggleDeSticky => Some(Icon::Zap),
            Command::ResetZappedHost => Some(Icon::Reload),
            Command::ToggleReaderMode | Command::ToggleAutoReader | Command::ToggleSplitView | Command::SplitWithTab(_) | Command::TogglePip => Some(Icon::Globe),
            Command::StartLinkHints => Some(Icon::Search),
            Command::SwitchTab(_, _) | Command::NewTab | Command::ReopenTab | Command::NewContainerTab(_) | Command::CycleTabContainer => Some(Icon::Tab),
            Command::Bookmark(true) | Command::Page("about:bookmarks") => Some(Icon::StarFilled),
            Command::Bookmark(false) | Command::BookmarkAllTabs => Some(Icon::StarOutline),
            Command::ZoomIn | Command::ToggleTextOnlyZoom(_) => Some(Icon::ZoomIn),
            Command::ZoomOut => Some(Icon::ZoomOut),
            Command::CycleTheme(ThemeMode::Dark)
            | Command::ToggleSmartDarkMode
            | Command::ToggleSmartDarkHost
            | Command::HibernateTab(_)
            | Command::HibernateInactiveTabs => Some(Icon::Moon),
            Command::CycleTheme(_) => Some(Icon::Sun),
            Command::ToggleDensity(_) | Command::Page("about:settings") => Some(Icon::Settings),
            Command::ToggleVerticalTabs(_)
            | Command::ToggleVerticalTabsCollapse(_)
            | Command::ToggleVerticalTabsAutoHide(_) => Some(Icon::Sidebar),
            Command::Console | Command::InspectElement => Some(Icon::Console),
            Command::Timings => Some(Icon::Clock),
            Command::ReportBug => Some(Icon::Bug),
            Command::FillPassword | Command::Page("about:passwords") => Some(Icon::Shield),
            Command::Page("about:history") => Some(Icon::History),
            Command::Page("about:search") => Some(Icon::Search),
            Command::Page(_) => Some(Icon::Globe),
            Command::PickOption(_, _, _, _) => None,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Command::Separator => String::new(),
            Command::OpenLinkInNewTab(_) => "Öppna länk i ny flik".into(),
            Command::PeekLink(_) => "Förhandsvisa länk (Peek)\tSkift+klick".into(),
            Command::OpenSelectedUrl(raw, _) => {
                let short: String = raw.chars().take(24).collect();
                let more = if raw.chars().count() > 24 { "…" } else { "" };
                format!("Öppna ”{short}{more}” i ny flik")
            }
            Command::CopyLinkAddress(_) => "Kopiera länkadress".into(),
            Command::CopyCleanLink(_) => "Kopiera ren länkadress".into(),
            Command::CopyLinkText(_) => "Kopiera länktext".into(),
            Command::CopyLinkMarkdown(_, _) => "Kopiera länk som Markdown".into(),
            Command::SaveLink(_) => "Spara länkens mål".into(),
            Command::OpenImageInNewTab(_) => "Öppna bild i ny flik".into(),
            Command::CopyImageAddress(_) => "Kopiera bildadress".into(),
            Command::SaveImage(_) => "Spara bild".into(),
            Command::Copy(_) => "Kopiera\tCtrl+C".into(),
            Command::SearchFor(text) => {
                let short: String = text.chars().take(22).collect();
                let more = if text.chars().count() > 22 { "…" } else { "" };
                format!("Sök efter ”{short}{more}”")
            }
            Command::Back => "Bakåt\tAlt+←".into(),
            Command::Forward => "Framåt\tAlt+→".into(),
            Command::Reload | Command::ReloadTab(_) => "Läs in igen\tF5".into(),
            Command::HardReload | Command::ReloadTabNoCache(_) => "Läs in utan cache\tCtrl+Skift+R".into(),
            Command::PasteAndGo => "Klistra in och gå".into(),
            Command::CopyAddress => "Kopiera adress".into(),
            Command::CopyCleanAddress => "Kopiera ren adress\tCtrl+Skift+C".into(),
            Command::CopyAsMarkdown => "Kopiera sida som Markdown".into(),
            Command::UrlUpLevel => "Gå upp en nivå\tAlt+↑".into(),
            Command::DuplicateTab(_) => "Duplicera flik".into(),
            Command::TogglePinTab(_, true) => "Lossa flik".into(),
            Command::TogglePinTab(_, false) => "Fäst flik".into(),
            Command::ToggleMuteTab(_, true) => "Slå på ljud i flik".into(),
            Command::ToggleMuteTab(_, false) => "Stäng av ljud i flik".into(),
            Command::CloseTab(_) => "Stäng flik\tCtrl+W".into(),
            Command::CloseOtherTabs(_) => "Stäng övriga flikar".into(),
            Command::CloseTabsLeft(_) => "Stäng flikar till vänster".into(),
            Command::CloseTabsRight(_) => "Stäng flikar till höger".into(),
            Command::CloseSameDomainTabs(_, host, count) => format!("Stäng {count} flikar från {host}"),
            Command::CloseDuplicateTabs(count) => crate::tab_duplicates::close_command_label(*count),
            Command::HibernateTab(_) => "Vila flik (frigör RAM)".into(),
            Command::HibernateInactiveTabs => "Vila inaktiva flikar (frigör RAM)".into(),
            Command::ToggleSplitView => "Dela vy (Split View)\tCtrl+Alt+S".into(),
            Command::SplitWithTab(_) => "Visa sida vid sida (Split View)".into(),
            Command::NewContainerTab(c) => format!("Ny flik i container: {}", c.name()),
            Command::CycleTabContainer => "Byt container / arbetsyta för flik".into(),
            Command::TogglePip => "Bild-i-bild (PiP)\tAlt+P".into(),
            Command::SortTabsByDomain => "Sortera flikar efter domän".into(),
            Command::CopyAllTabsMarkdown => "Kopiera alla flikar (Markdown)".into(),
            Command::BookmarkAllTabs => "Bokmärk alla flikar\tCtrl+Skift+D".into(),
            Command::SwitchTab(_, title) => title.clone(),
            Command::GoBackSteps(_, title) | Command::GoForwardSteps(_, title) => title.clone(),
            Command::NewTab => "Ny flik\tCtrl+T".into(),
            Command::ReopenTab => "Öppna stängd flik igen\tCtrl+Skift+T".into(),
            Command::OpenPalette => "Kommandopalett\tCtrl+K".into(),
            Command::StartZapper => "Ta bort element (Zapper)".into(),
            Command::ResetZappedHost => "Återställ dolda element på denna sajt".into(),
            Command::ToggleDeSticky => "Tämj klibbiga element (denna sajt)".into(),
            Command::ToggleReaderMode => "Läsläge\tF8".into(),
            Command::ToggleAutoReader => "Auto-läsläge för denna sajt".into(),
            Command::ToggleSmartDarkMode => "Smart mörkt läge (globalt)".into(),
            Command::ToggleSmartDarkHost => "Undanta denna sajt från smart mörkt läge".into(),
            Command::StartLinkHints => "Tangentbords-länkhints\tAlt+F".into(),
            Command::Bookmark(true) => "Ta bort bokmärke\tCtrl+D".into(),
            Command::Bookmark(false) => "Bokmärk sidan\tCtrl+D".into(),
            Command::Find => "Sök på sidan\tCtrl+F".into(),
            Command::ZoomRow(pct, true) => format!("Textzoom\t{pct} %"),
            Command::ZoomRow(pct, false) => format!("Zoom\t{pct} %"),
            Command::ToggleTextOnlyZoom(true) => "Zooma endast text\tPå".into(),
            Command::ToggleTextOnlyZoom(false) => "Zooma endast text\tAv".into(),
            Command::ZoomIn => "Zooma in\tCtrl++".into(),
            Command::ZoomOut => "Zooma ut\tCtrl+−".into(),
            Command::CycleTheme(m) => format!("Tema: {}", m.name()),
            Command::ToggleDensity(d) => format!("Täthet: {}", match d { Density::Normal => "Normal", Density::Compact => "Kompakt" }),
            Command::ToggleVerticalTabs(true) => "Vertikala flikar\tPå".into(),
            Command::ToggleVerticalTabs(false) => "Vertikala flikar\tAv".into(),
            Command::ToggleVerticalTabsCollapse(true) => "Fäll ut vertikal flikrad".into(),
            Command::ToggleVerticalTabsCollapse(false) => "Fäll ihop vertikal flikrad".into(),
            Command::ToggleVerticalTabsAutoHide(true) => "Dölj vertikal flikrad automatiskt\tPå".into(),
            Command::ToggleVerticalTabsAutoHide(false) => "Dölj vertikal flikrad automatiskt\tAv".into(),
            Command::Console => "DevTools\tF12".into(),
            Command::InspectElement => "Inspektera\tCtrl+Skift+I".into(),
            Command::Timings => "Laddtider\tF9".into(),
            Command::ReportBug => "Rapportera bugg\tCtrl+Skift+B".into(),
            Command::FillPassword => "Fyll i sparat lösenord\tCtrl+Skift+L".into(),
            Command::Page("about:bookmarks") => "Bokmärken\tCtrl+Skift+O".into(),
            Command::Page("about:history") => "Historik\tCtrl+H".into(),
            Command::Page("about:search") => "Fulltextsök i sidor".into(),
            Command::Page("about:downloads") => "Hämtningar\tCtrl+J".into(),
            Command::OpenUpdate(tag, _) => format!("Ny version: {tag}"),
            Command::Page("about:passwords") => "Lösenord".into(),
            Command::Page("about:settings") => "Inställningar".into(),
            Command::Page(other) => other.to_string(),
            Command::PickOption(_, _, label, true) => format!("✓ {label}"),
            Command::PickOption(_, _, label, false) => format!("   {label}"),
        }
    }
}

/// What a right click on the page offers: the link's and the image's
/// commands when it was on one, the selection's when text is selected,
/// and Back, Forward, Reload, Markdown copy & Element Zapper otherwise.
pub fn page_commands(link: Option<(Url, String)>, image: Option<Url>, selection: &str, can_back: bool, can_forward: bool) -> Vec<Command> {
    let mut out = Vec::new();
    if let Some((u, link_text)) = link {
        out.push(Command::OpenLinkInNewTab(u.clone()));
        out.push(Command::PeekLink(u.clone()));
        out.push(Command::CopyLinkAddress(u.clone()));
        if power::strip_tracking_params(&u).1 > 0 {
            out.push(Command::CopyCleanLink(u.clone()));
        }
        let cleaned_text: String = link_text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !cleaned_text.is_empty() {
            out.push(Command::CopyLinkText(cleaned_text.clone()));
        }
        out.push(Command::CopyLinkMarkdown(cleaned_text, u.clone()));
        out.push(Command::SaveLink(u));
    }
    if let Some(u) = image {
        if !out.is_empty() {
            out.push(Command::Separator);
        }
        out.push(Command::OpenImageInNewTab(u.clone()));
        out.push(Command::SaveImage(u.clone()));
        out.push(Command::CopyImageAddress(u));
    }
    let selection = selection.trim();
    if !selection.is_empty() {
        if !out.is_empty() {
            out.push(Command::Separator);
        }
        out.push(Command::Copy(selection.to_string()));
        if let Some(parsed) = power::parse_selected_url(selection) {
            out.push(Command::OpenSelectedUrl(selection.to_string(), parsed));
        }
        out.push(Command::SearchFor(selection.split_whitespace().collect::<Vec<_>>().join(" ")));
    }
    if out.is_empty() {
        if can_back {
            out.push(Command::Back);
        }
        if can_forward {
            out.push(Command::Forward);
        }
        out.push(Command::Reload);
        out.push(Command::Separator);
        out.push(Command::CopyAsMarkdown);
        out.push(Command::StartZapper);
        out.push(Command::InspectElement);
    }
    out
}

/// Context needed to populate a tab's right-click menu.
pub struct TabMenuInfo {
    pub tab: usize,
    pub pinned: bool,
    pub muted: bool,
    pub count: usize,
    pub has_closed: bool,
    pub closable_duplicates: usize,
    pub same_domain: Option<(String, usize)>,
    pub vertical_tabs: bool,
}

/// What a right click on a tab in the tab strip offers.
pub fn tab_commands(info: TabMenuInfo) -> Vec<Command> {
    let tab = info.tab;
    let mut out = vec![
        Command::ReloadTab(tab),
        Command::ReloadTabNoCache(tab),
        Command::DuplicateTab(tab),
        Command::TogglePinTab(tab, info.pinned),
        Command::ToggleMuteTab(tab, info.muted),
        Command::HibernateTab(tab),
        Command::SplitWithTab(tab),
        Command::Separator,
        Command::CloseTab(tab),
    ];
    if info.count > 1 {
        out.push(Command::CloseOtherTabs(tab));
    }
    if tab > 0 {
        out.push(Command::CloseTabsLeft(tab));
    }
    if tab + 1 < info.count {
        out.push(Command::CloseTabsRight(tab));
    }
    if let Some((host, n)) = info.same_domain {
        if n >= 2 {
            out.push(Command::CloseSameDomainTabs(tab, host, n));
        }
    }
    if info.closable_duplicates > 0 {
        out.push(Command::CloseDuplicateTabs(info.closable_duplicates));
    }
    out.push(Command::Separator);
    if info.count > 2 {
        out.push(Command::SortTabsByDomain);
    }
    out.push(Command::CopyAllTabsMarkdown);
    out.push(Command::BookmarkAllTabs);
    out.push(Command::ToggleVerticalTabs(info.vertical_tabs));
    if info.has_closed {
        out.push(Command::ReopenTab);
    }
    out
}

/// What the browser menu offers. `bookmarked`: whether the page shown is
/// bookmarked (None: it cannot be).
#[allow(clippy::too_many_arguments)]
pub fn app_commands(
    bookmarked: Option<bool>,
    zoom_pct: u32,
    zoom_text_only: bool,
    theme: ThemeMode,
    density: Density,
    vertical_tabs: bool,
    password_manager: bool,
    update: Option<&crate::update::ReleaseInfo>,
) -> Vec<Command> {
    let mut out = Vec::new();
    if let Some(rel) = update {
        out.push(Command::OpenUpdate(rel.tag.clone(), rel.url.clone()));
        out.push(Command::Separator);
    }
    out.extend([
        Command::NewTab,
        Command::ReopenTab,
        Command::OpenPalette,
        Command::Separator,
        Command::Page("about:bookmarks"),
        Command::Page("about:history"),
        Command::Page("about:search"),
        Command::Page("about:downloads"),
        Command::Page("about:passwords"),
    ]);
    if password_manager {
        out.push(Command::FillPassword);
    }
    if let Some(marked) = bookmarked {
        out.push(Command::Bookmark(marked));
    }
    out.push(Command::BookmarkAllTabs);
    out.extend([
        Command::Separator,
        Command::ZoomRow(zoom_pct, zoom_text_only),
        Command::ToggleTextOnlyZoom(zoom_text_only),
        Command::Find,
        Command::ToggleReaderMode,
        Command::Separator,
        Command::CycleTheme(theme),
        Command::ToggleDensity(density),
        Command::ToggleVerticalTabs(vertical_tabs),
        Command::Page("about:settings"),
        Command::Separator,
        Command::Console,
        Command::Timings,
        Command::ReportBug,
    ]);
    out
}

/// Sub-target inside a `Command::ZoomRow`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoomHit {
    Out,
    Reset,
    In,
}

/// A shown menu: its commands and where its top left corner is (window px).
pub struct Menu {
    pub commands: Vec<Command>,
    pub origin: (f32, f32),
    /// The browser menu (not a context menu).
    pub app: bool,
    /// Width in CSS pixels.
    pub width: f32,
}

/// Menu row height, separator height and default width (CSS px).
pub const ROW_H: f32 = 30.0;
pub const SEP_H: f32 = 9.0;
pub const PAD_Y: f32 = 6.0;
pub const WIDTH: f32 = 286.0;

impl Menu {
    pub fn row_height(cmd: &Command) -> f32 {
        if cmd.is_separator() { SEP_H } else { ROW_H }
    }

    pub fn total_height(commands: &[Command]) -> f32 {
        PAD_Y * 2.0 + commands.iter().map(Self::row_height).sum::<f32>()
    }

    /// A menu opened at `at`, moved in so that it stays inside the window.
    pub fn new(commands: Vec<Command>, at: (f32, f32), window: (f32, f32), scale: f32) -> Menu {
        Self::with_width(commands, at, window, scale, WIDTH)
    }

    pub fn with_width(commands: Vec<Command>, at: (f32, f32), window: (f32, f32), scale: f32, width: f32) -> Menu {
        let (w, h) = (width * scale, Self::total_height(&commands) * scale);
        let x = if at.0 + w > window.0 - 4.0 * scale { (at.0 - w).max(4.0 * scale) } else { at.0.max(4.0 * scale) };
        let y = if at.1 + h > window.1 - 4.0 * scale { (window.1 - h - 4.0 * scale).max(4.0 * scale) } else { at.1.max(4.0 * scale) };
        Menu { commands, origin: (x, y), app: false, width }
    }

    /// The top y offset (in CSS px from `origin.1`) of row `idx`.
    pub fn row_top_css(&self, idx: usize) -> f32 {
        PAD_Y + self.commands[..idx].iter().map(Self::row_height).sum::<f32>()
    }

    /// The row at window point `p` (ignoring separators).
    pub fn row_at(&self, p: (f32, f32), scale: f32) -> Option<usize> {
        let (x, y) = ((p.0 - self.origin.0) / scale, (p.1 - self.origin.1) / scale);
        if x < 0.0 || x >= self.width || y < PAD_Y {
            return None;
        }
        let mut cy = PAD_Y;
        for (i, cmd) in self.commands.iter().enumerate() {
            let h = Self::row_height(cmd);
            if y >= cy && y < cy + h {
                return (!cmd.is_separator()).then_some(i);
            }
            cy += h;
        }
        None
    }

    /// Hit-test the three controls (`−`, `100%`, `+`) inside a `ZoomRow` at window point `p`.
    pub fn zoom_hit(&self, row: usize, p: (f32, f32), scale: f32) -> Option<ZoomHit> {
        if !matches!(self.commands.get(row), Some(Command::ZoomRow(_, _))) {
            return None;
        }
        let x = (p.0 - self.origin.0) / scale;
        let right = self.width - 10.0;
        let in_x0 = right - 28.0;
        let reset_x0 = in_x0 - 54.0;
        let out_x0 = reset_x0 - 28.0;
        if x >= in_x0 && x <= right {
            Some(ZoomHit::In)
        } else if x >= reset_x0 && x < in_x0 {
            Some(ZoomHit::Reset)
        } else if x >= out_x0 && x < reset_x0 {
            Some(ZoomHit::Out)
        } else {
            None
        }
    }

    /// Move selection up (`delta = -1`) or down (`delta = 1`), skipping separators.
    pub fn step(&self, current: Option<usize>, delta: isize) -> Option<usize> {
        let selectable: Vec<usize> = self.commands.iter().enumerate().filter(|(_, c)| c.is_selectable()).map(|(i, _)| i).collect();
        if selectable.is_empty() {
            return None;
        }
        let Some(cur) = current.and_then(|c| selectable.iter().position(|&i| i == c)) else {
            return Some(if delta >= 0 { selectable[0] } else { *selectable.last().unwrap() });
        };
        let next = (cur as isize + delta).rem_euclid(selectable.len() as isize) as usize;
        Some(selectable[next])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn the_menu_offers_what_was_clicked() {
        let link = page_commands(Some((url("https://a.se/?utm_source=x"), "Läs mer".into())), None, "", true, false);
        assert!(link.contains(&Command::OpenLinkInNewTab(url("https://a.se/?utm_source=x"))));
        assert!(link.contains(&Command::CopyCleanLink(url("https://a.se/?utm_source=x"))));
        assert!(link.contains(&Command::CopyLinkText("Läs mer".into())));
        assert!(link.contains(&Command::CopyLinkMarkdown("Läs mer".into(), url("https://a.se/?utm_source=x"))));
        let image_in_link = page_commands(Some((url("https://a.se/"), String::new())), Some(url("https://a.se/b.png")), "", false, false);
        assert!(image_in_link.contains(&Command::SaveImage(url("https://a.se/b.png"))));
        let text = page_commands(None, None, "  hej\n  världen ", false, false);
        assert_eq!(text, [Command::Copy("hej\n  världen".into()), Command::SearchFor("hej världen".into())]);
        let selected_url = page_commands(None, None, "example.com/test", false, false);
        assert!(selected_url.contains(&Command::OpenSelectedUrl("example.com/test".into(), url("https://example.com/test"))));
        let nothing = page_commands(None, None, "", true, true);
        assert_eq!(nothing, [Command::Back, Command::Forward, Command::Reload, Command::Separator, Command::CopyAsMarkdown, Command::StartZapper, Command::InspectElement]);
        assert_eq!(page_commands(None, None, " ", false, false), [Command::Reload, Command::Separator, Command::CopyAsMarkdown, Command::StartZapper, Command::InspectElement]);
    }

    #[test]
    fn the_menu_stays_in_the_window_and_finds_its_rows() {
        let commands = vec![Command::Back, Command::Separator, Command::Forward, Command::Reload];
        let m = Menu::new(commands.clone(), (100.0, 100.0), (1000.0, 800.0), 1.0);
        assert_eq!(m.origin, (100.0, 100.0));
        assert_eq!(m.row_at((110.0, 100.0 + PAD_Y + 5.0), 1.0), Some(0));
        // Separator returns None.
        assert_eq!(m.row_at((110.0, 100.0 + PAD_Y + ROW_H + 3.0), 1.0), None);
        assert_eq!(m.row_at((110.0, 100.0 + PAD_Y + ROW_H + SEP_H + 5.0), 1.0), Some(2));
        // Keyboard step skips separators.
        assert_eq!(m.step(Some(0), 1), Some(2));
        assert_eq!(m.step(Some(2), -1), Some(0));
        // Near the bottom right corner it opens up and to the left.
        let m = Menu::new(commands, (990.0, 790.0), (1000.0, 800.0), 1.0);
        assert!(m.origin.0 + WIDTH <= 1000.0);
        assert!(m.origin.1 + Menu::total_height(&m.commands) <= 800.0);
        let app = app_commands(Some(true), 100, false, ThemeMode::Light, Density::Normal, false, true, None);
        assert!(app.contains(&Command::Page("about:settings")) && app.contains(&Command::Page("about:bookmarks")) && app.contains(&Command::Bookmark(true)) && app.contains(&Command::BookmarkAllTabs) && app.contains(&Command::FillPassword));
        assert!(app.contains(&Command::ZoomRow(100, false)));
        assert!(app.contains(&Command::ToggleTextOnlyZoom(false)));
        assert!(app.contains(&Command::ToggleVerticalTabs(false)));
        assert_eq!(Command::ToggleVerticalTabs(false).label(), "Vertikala flikar\tAv");
        assert_eq!(Command::ToggleVerticalTabs(true).label(), "Vertikala flikar\tPå");
        assert_eq!(Command::ZoomRow(125, false).label(), "Zoom\t125 %");
        assert_eq!(Command::ZoomRow(125, true).label(), "Textzoom\t125 %");
        assert_eq!(Command::ToggleTextOnlyZoom(false).label(), "Zooma endast text\tAv");
        assert_eq!(Command::ToggleTextOnlyZoom(true).label(), "Zooma endast text\tPå");
        let app_text = app_commands(Some(true), 130, true, ThemeMode::Light, Density::Normal, true, true, None);
        assert!(app_text.contains(&Command::ZoomRow(130, true)));
        assert!(app_text.contains(&Command::ToggleTextOnlyZoom(true)));
        assert!(app_text.contains(&Command::ToggleVerticalTabs(true)));
        assert!(!app_commands(None, 100, false, ThemeMode::Light, Density::Normal, false, true, None).iter().any(|c| matches!(c, Command::Bookmark(_))));
        assert!(app_commands(None, 100, false, ThemeMode::Light, Density::Normal, false, true, None).contains(&Command::BookmarkAllTabs));
        let no_pw = app_commands(Some(false), 100, false, ThemeMode::Light, Density::Normal, false, false, None);
        assert!(!no_pw.contains(&Command::FillPassword));
        assert!(no_pw.contains(&Command::Page("about:passwords")));
        assert_eq!(Command::Page("about:settings").label(), "Inställningar");
        assert_eq!(Command::Page("about:bookmarks").label(), "Bokmärken\tCtrl+Skift+O");
        assert_eq!(Command::BookmarkAllTabs.label(), "Bokmärk alla flikar\tCtrl+Skift+D");
        let mid = tab_commands(TabMenuInfo { tab: 1, pinned: false, muted: false, count: 3, has_closed: true, closable_duplicates: 2, same_domain: Some(("sv.wikipedia.org".into(), 2)), vertical_tabs: false });
        assert!(mid.contains(&Command::CloseTabsLeft(1)) && mid.contains(&Command::CloseTabsRight(1)));
        assert!(mid.contains(&Command::CloseDuplicateTabs(2)));
        assert!(mid.contains(&Command::ToggleVerticalTabs(false)));
        assert_eq!(Command::CloseDuplicateTabs(1).label(), "Stäng 1 dubblettflik");
        assert_eq!(Command::CloseDuplicateTabs(2).label(), "Stäng 2 dubblettflikar");
        assert_eq!(Command::CloseDuplicateTabs(0).label(), "Stäng dubblettflikar");
        assert!(mid.contains(&Command::SortTabsByDomain));
        assert!(mid.contains(&Command::CopyAllTabsMarkdown) && mid.contains(&Command::BookmarkAllTabs));
        assert!(mid.contains(&Command::ToggleMuteTab(1, false)));
        assert!(mid.contains(&Command::CloseSameDomainTabs(1, "sv.wikipedia.org".into(), 2)));
        let no_dups = tab_commands(TabMenuInfo { tab: 0, pinned: false, muted: false, count: 3, has_closed: false, closable_duplicates: 0, same_domain: None, vertical_tabs: true });
        assert!(no_dups.contains(&Command::ToggleVerticalTabs(true)));
        assert!(!no_dups.contains(&Command::CloseTabsLeft(0)));
        assert!(!no_dups.iter().any(|c| matches!(c, Command::CloseDuplicateTabs(_))));
        assert!(!tab_commands(TabMenuInfo { tab: 2, pinned: false, muted: true, count: 3, has_closed: false, closable_duplicates: 0, same_domain: None, vertical_tabs: false }).contains(&Command::CloseTabsRight(2)));
    }
}
