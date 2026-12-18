//! The user's settings (about:settings), kept in the profile as
//! `settings.tsv`: one `key<TAB>value` line per setting.

use crate::profile;
use std::path::PathBuf;

/// Where words typed in the address field are searched for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Search {
    DuckDuckGo,
    Google,
    Bing,
    Startpage,
}

impl Search {
    pub const ALL: [Search; 4] = [Search::DuckDuckGo, Search::Google, Search::Bing, Search::Startpage];

    pub fn key(self) -> &'static str {
        match self {
            Search::DuckDuckGo => "duckduckgo",
            Search::Google => "google",
            Search::Bing => "bing",
            Search::Startpage => "startpage",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Search::DuckDuckGo => "DuckDuckGo",
            Search::Google => "Google",
            Search::Bing => "Bing",
            Search::Startpage => "Startpage",
        }
    }

    /// The address a query is appended to (encoded as a form value).
    /// DuckDuckGo's HTML version works without scripts and without a bot check.
    pub fn url(self) -> &'static str {
        match self {
            Search::DuckDuckGo => "https://html.duckduckgo.com/html/?q=",
            Search::Google => "https://www.google.com/search?q=",
            Search::Bing => "https://www.bing.com/search?q=",
            Search::Startpage => "https://www.startpage.com/do/search?q=",
        }
    }

    fn from_key(key: &str) -> Option<Search> {
        Search::ALL.into_iter().find(|s| s.key() == key)
    }
}

/// What the window shows when it is started without an address.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Startup {
    /// The tabs that were open last time.
    Restore,
    /// One new tab.
    NewTab,
}

/// Visual theme for browser chrome and built-in pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThemeMode {
    Dark,
    Light,
    Slate,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 3] = [ThemeMode::Dark, ThemeMode::Light, ThemeMode::Slate];

    pub fn key(self) -> &'static str {
        match self {
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
            ThemeMode::Slate => "slate",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ThemeMode::Dark => "Bäver mörk",
            ThemeMode::Light => "Bäver ljus",
            ThemeMode::Slate => "Skiffer",
        }
    }

    pub fn next(self) -> ThemeMode {
        match self {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Slate,
            ThemeMode::Slate => ThemeMode::Dark,
        }
    }

    pub fn from_key(key: &str) -> Option<ThemeMode> {
        match key {
            "dark" | "beaver-dark" => Some(ThemeMode::Dark),
            "light" | "warm" | "beaver-light" => Some(ThemeMode::Light),
            "slate" => Some(ThemeMode::Slate),
            _ => None,
        }
    }
}

/// Toolbar & tab strip vertical density.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Density {
    Normal,
    Compact,
}

impl Density {
    pub const ALL: [Density; 2] = [Density::Normal, Density::Compact];

    pub fn key(self) -> &'static str {
        match self {
            Density::Normal => "normal",
            Density::Compact => "compact",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Density::Normal => "Normal (74 px)",
            Density::Compact => "Kompakt (64 px)",
        }
    }

    pub fn from_key(key: &str) -> Option<Density> {
        Density::ALL.into_iter().find(|d| d.key() == key)
    }
}

/// How the optional vertical tab sidebar behaves when `vertical_tabs` is enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VerticalTabsMode {
    /// Docked sidebar showing full tab titles, badges, and controls.
    Expanded,
    /// Narrow docked icon rail showing favicons (hover for full tab title).
    Collapsed,
    /// Hidden at the left edge (zero page width lost); slides out on hover or toggle.
    AutoHide,
}

impl VerticalTabsMode {
    pub const ALL: [VerticalTabsMode; 3] = [
        VerticalTabsMode::Expanded,
        VerticalTabsMode::Collapsed,
        VerticalTabsMode::AutoHide,
    ];

    pub fn key(self) -> &'static str {
        match self {
            VerticalTabsMode::Expanded => "expanded",
            VerticalTabsMode::Collapsed => "collapsed",
            VerticalTabsMode::AutoHide => "autohide",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            VerticalTabsMode::Expanded => "Utfälld (fliknamn + ikoner)",
            VerticalTabsMode::Collapsed => "Ihopfälld (bara ikoner)",
            VerticalTabsMode::AutoHide => "Dölj automatiskt (visa vid hovring)",
        }
    }

    pub fn from_key(key: &str) -> Option<VerticalTabsMode> {
        match key {
            "expanded" | "open" | "normal" => Some(VerticalTabsMode::Expanded),
            "collapsed" | "compact" | "icons" | "rail" => Some(VerticalTabsMode::Collapsed),
            "autohide" | "auto-hide" | "auto_hide" | "hidden" => Some(VerticalTabsMode::AutoHide),
            _ => None,
        }
    }
}

/// Zoom levels to choose the default from.
pub const ZOOMS: [u32; 9] = [67, 75, 80, 90, 100, 110, 125, 150, 175];

/// Mouse-wheel scroll distance per notch (CSS px) choices.
pub const SCROLL_STEPS: [u32; 4] = [60, 96, 135, 180];

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub search: Search,
    pub startup: Startup,
    /// None: the user's Downloads folder.
    pub download_dir: Option<PathBuf>,
    /// Default page zoom, in percent.
    pub zoom: u32,
    /// When true, zoom scales text only (keeping viewport, images, and fixed-px boxes at 100%).
    pub zoom_text_only: bool,
    /// Mouse-wheel scroll step in CSS pixels per click (default 96 px).
    pub scroll_step: u32,
    /// Enable snappy smooth scroll interpolation (60/120 Hz).
    pub smooth_scroll: bool,
    /// Cycle tabs with `Ctrl+Tab` in most-recently-used (MRU) order (keeping `Ctrl+PgUp`/`Ctrl+PgDn` sequential).
    pub ctrl_tab_mru: bool,
    /// Block ads and trackers (`adblock.rs`).
    pub adblock: bool,
    /// Automatically strip known tracking query parameters (`utm_*`, `fbclid`, …) on navigation.
    pub strip_tracking_on_nav: bool,
    /// Send `Sec-GPC: 1` (Global Privacy Control) on HTTP requests.
    pub send_gpc: bool,
    /// Automatically upgrade plain `http://` navigations to `https://` and warn before falling back to HTTP.
    pub https_only: bool,
    /// Index visible body text of visited http(s) pages locally for full-text search (`about:search`, `@pages`).
    pub fulltext_index: bool,
    /// Enable the built-in encrypted password manager (save prompts, login hints, and `Ctrl+Shift+L` autofill).
    /// Turn off to avoid conflicting with Bitwarden, KeePassXC, or OS autofill.
    pub password_manager: bool,
    /// Automatically hide common cookie consent banners and unlock modal scroll locks.
    pub hide_cookie_banners: bool,
    /// Policy for `<video autoplay>` / `<audio autoplay>`.
    pub autoplay: crate::media::AutoplayPolicy,
    /// Visual theme.
    pub theme: ThemeMode,
    /// Automatically remap light-only web pages to dark colors while preserving images/video.
    pub smart_dark_mode: bool,
    /// Chrome vertical density.
    pub density: Density,
    /// Optional vertical tab sidebar on the left (default off; never forced).
    pub vertical_tabs: bool,
    /// Behaviour of the vertical tab sidebar (`Expanded`, `Collapsed`, or `AutoHide`).
    pub vertical_tabs_mode: VerticalTabsMode,
    /// Show detailed load timing/request line in the toolbar.
    pub show_load_stats: bool,
    /// Passively check GitHub Releases once per 24 h for newer versions.
    pub check_updates: bool,
    /// Hosts where the content blocker is paused.
    pub adblock_paused: Vec<String>,
    /// Hosts where JavaScript execution is disabled.
    pub js_disabled: Vec<String>,
    /// Hosts where image loading is disabled.
    pub images_disabled: Vec<String>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            search: Search::DuckDuckGo,
            startup: Startup::Restore,
            download_dir: None,
            zoom: 100,
            zoom_text_only: false,
            scroll_step: 96,
            smooth_scroll: true,
            ctrl_tab_mru: false,
            adblock: true,
            strip_tracking_on_nav: true,
            send_gpc: true,
            https_only: false,
            fulltext_index: true,
            password_manager: true,
            hide_cookie_banners: true,
            autoplay: crate::media::AutoplayPolicy::BlockUnmuted,
            theme: ThemeMode::Dark,
            smart_dark_mode: false,
            density: Density::Normal,
            vertical_tabs: false,
            vertical_tabs_mode: VerticalTabsMode::Expanded,
            show_load_stats: true,
            check_updates: true,
            adblock_paused: Vec::new(),
            js_disabled: Vec::new(),
            images_disabled: Vec::new(),
        }
    }
}

impl Settings {
    fn file() -> Option<PathBuf> {
        profile::directory().map(|d| d.join("settings.tsv"))
    }

    pub fn load() -> Settings {
        Settings::parse(&Self::file().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default())
    }

    pub fn save(&self) {
        if let Some(path) = Self::file() {
            let _ = profile::write_atomic(&path, &self.serialize());
        }
    }

    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            if let Some((key, value)) = line.split_once('\t') {
                s.set(key, value);
            }
        }
        s
    }

    pub fn serialize(&self) -> String {
        let dir = self.download_dir.as_ref().map(|d| d.to_string_lossy().replace(['\t', '\n', '\r'], " ")).unwrap_or_default();
        let startup = if self.startup == Startup::Restore { "restore" } else { "newtab" };
        let paused = self.adblock_paused.join(",");
        let js_off = self.js_disabled.join(",");
        let img_off = self.images_disabled.join(",");
        format!(
            "search\t{}\nstartup\t{startup}\ndownloads\t{dir}\nzoom\t{}\nzoom_text_only\t{}\nscroll_step\t{}\nsmooth_scroll\t{}\nctrl_tab_mru\t{}\nadblock\t{}\nstrip_tracking\t{}\nsend_gpc\t{}\nhttps_only\t{}\nfulltext_index\t{}\npassword_manager\t{}\ncookie_banners\t{}\nautoplay\t{}\ntheme\t{}\nsmart_dark\t{}\ndensity\t{}\nvertical_tabs\t{}\nvertical_tabs_mode\t{}\nload_stats\t{}\ncheck_updates\t{}\nadblock_paused\t{paused}\njs_disabled\t{js_off}\nimages_disabled\t{img_off}\n",
            self.search.key(),
            self.zoom,
            if self.zoom_text_only { "on" } else { "off" },
            self.scroll_step,
            if self.smooth_scroll { "on" } else { "off" },
            if self.ctrl_tab_mru { "on" } else { "off" },
            if self.adblock { "on" } else { "off" },
            if self.strip_tracking_on_nav { "on" } else { "off" },
            if self.send_gpc { "on" } else { "off" },
            if self.https_only { "on" } else { "off" },
            if self.fulltext_index { "on" } else { "off" },
            if self.password_manager { "on" } else { "off" },
            if self.hide_cookie_banners { "on" } else { "off" },
            self.autoplay.key(),
            self.theme.key(),
            if self.smart_dark_mode { "on" } else { "off" },
            self.density.key(),
            if self.vertical_tabs { "on" } else { "off" },
            self.vertical_tabs_mode.key(),
            if self.show_load_stats { "on" } else { "off" },
            if self.check_updates { "on" } else { "off" },
        )
    }

    /// Change one setting; values that make no sense are ignored.
    fn set(&mut self, key: &str, value: &str) {
        let value = value.trim();
        let parse_hosts = |v: &str| {
            let mut list: Vec<String> = v.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()).collect();
            list.sort();
            list.dedup();
            list
        };
        match key {
            "search" => self.search = Search::from_key(value).unwrap_or(self.search),
            "startup" => match value {
                "restore" => self.startup = Startup::Restore,
                "newtab" => self.startup = Startup::NewTab,
                _ => {}
            },
            "downloads" => self.download_dir = (!value.is_empty()).then(|| PathBuf::from(value)),
            "adblock" => match value {
                "on" => self.adblock = true,
                "off" => self.adblock = false,
                _ => {}
            },
            "strip_tracking" => match value {
                "on" => self.strip_tracking_on_nav = true,
                "off" => self.strip_tracking_on_nav = false,
                _ => {}
            },
            "send_gpc" => match value {
                "on" => self.send_gpc = true,
                "off" => self.send_gpc = false,
                _ => {}
            },
            "https_only" => match value {
                "on" => self.https_only = true,
                "off" => self.https_only = false,
                _ => {}
            },
            "fulltext_index" => match value {
                "on" => self.fulltext_index = true,
                "off" => self.fulltext_index = false,
                _ => {}
            },
            "password_manager" => match value {
                "on" => self.password_manager = true,
                "off" => self.password_manager = false,
                _ => {}
            },
            "cookie_banners" => match value {
                "on" => self.hide_cookie_banners = true,
                "off" => self.hide_cookie_banners = false,
                _ => {}
            },
            "autoplay" => self.autoplay = crate::media::AutoplayPolicy::from_key(value).unwrap_or(self.autoplay),
            "theme" => self.theme = ThemeMode::from_key(value).unwrap_or(self.theme),
            "smart_dark" => match value {
                "on" => self.smart_dark_mode = true,
                "off" => self.smart_dark_mode = false,
                _ => {}
            },
            "density" => self.density = Density::from_key(value).unwrap_or(self.density),
            "vertical_tabs" => match value {
                "on" => self.vertical_tabs = true,
                "off" => self.vertical_tabs = false,
                _ => {}
            },
            "vertical_tabs_mode" => self.vertical_tabs_mode = VerticalTabsMode::from_key(value).unwrap_or(self.vertical_tabs_mode),
            "load_stats" => match value {
                "on" => self.show_load_stats = true,
                "off" => self.show_load_stats = false,
                _ => {}
            },
            "check_updates" => match value {
                "on" => self.check_updates = true,
                "off" => self.check_updates = false,
                _ => {}
            },
            "adblock_paused" => self.adblock_paused = parse_hosts(value),
            "js_disabled" => self.js_disabled = parse_hosts(value),
            "images_disabled" => self.images_disabled = parse_hosts(value),
            "zoom" => {
                if let Some(z) = value.parse().ok().filter(|z| ZOOMS.contains(z)) {
                    self.zoom = z;
                }
            }
            "zoom_text_only" => match value {
                "on" => self.zoom_text_only = true,
                "off" => self.zoom_text_only = false,
                _ => {}
            },
            "scroll_step" => {
                if let Some(s) = value.parse().ok().filter(|s| SCROLL_STEPS.contains(s)) {
                    self.scroll_step = s;
                }
            }
            "smooth_scroll" => match value {
                "on" => self.smooth_scroll = true,
                "off" => self.smooth_scroll = false,
                _ => {}
            },
            "ctrl_tab_mru" => match value {
                "on" => self.ctrl_tab_mru = true,
                "off" => self.ctrl_tab_mru = false,
                _ => {}
            },
            _ => {}
        }
    }

    fn toggle_host(list: &mut Vec<String>, host: &str) -> bool {
        let h = host.trim().to_ascii_lowercase();
        if h.is_empty() {
            return false;
        }
        if let Some(pos) = list.iter().position(|x| x == &h) {
            list.remove(pos);
            false
        } else {
            list.push(h);
            list.sort();
            list.dedup();
            true
        }
    }

    fn has_host(list: &[String], host: &str) -> bool {
        let h = host.trim().to_ascii_lowercase();
        !h.is_empty() && list.iter().any(|x| x == &h)
    }

    /// Pause or resume the content blocker on `host`. Returns true if now paused.
    pub fn toggle_adblock_host(&mut self, host: &str) -> bool {
        Self::toggle_host(&mut self.adblock_paused, host)
    }

    pub fn is_adblock_paused(&self, host: &str) -> bool {
        Self::has_host(&self.adblock_paused, host)
    }

    /// Toggle JavaScript on `host`. Returns true if JS is now disabled.
    pub fn toggle_js_host(&mut self, host: &str) -> bool {
        Self::toggle_host(&mut self.js_disabled, host)
    }

    pub fn is_js_disabled(&self, host: &str) -> bool {
        Self::has_host(&self.js_disabled, host)
    }

    /// Toggle image loading on `host`. Returns true if images are now disabled.
    pub fn toggle_images_host(&mut self, host: &str) -> bool {
        Self::toggle_host(&mut self.images_disabled, host)
    }

    pub fn is_images_disabled(&self, host: &str) -> bool {
        Self::has_host(&self.images_disabled, host)
    }

    /// Take the settings form's fields (an `application/x-www-form-urlencoded` query).
    pub fn apply_form(&mut self, query: &str) {
        for (key, value) in form_pairs(query) {
            self.set(&key, &value);
        }
    }

    /// The folder downloads are saved in.
    pub fn downloads(&self) -> PathBuf {
        self.download_dir.clone().or_else(crate::downloads::default_dir).unwrap_or_else(std::env::temp_dir)
    }
}

/// The fields of a form-encoded query, decoded.
pub fn form_pairs(query: &str) -> Vec<(String, String)> {
    let decode = |s: &str| String::from_utf8_lossy(&slop_url::percent_decode(&s.replace('+', " "))).into_owned();
    query.split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').map_or((decode(p), String::new()), |(k, v)| (decode(k), decode(v)))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_restart() {
        let s = Settings {
            search: Search::Bing,
            startup: Startup::NewTab,
            download_dir: Some(PathBuf::from("D:\\Filer")),
            zoom: 125,
            zoom_text_only: true,
            scroll_step: 135,
            smooth_scroll: false,
            ctrl_tab_mru: true,
            adblock: false,
            strip_tracking_on_nav: false,
            send_gpc: false,
            https_only: true,
            fulltext_index: false,
            password_manager: false,
            hide_cookie_banners: false,
            autoplay: crate::media::AutoplayPolicy::BlockAll,
            theme: ThemeMode::Light,
            smart_dark_mode: true,
            density: Density::Compact,
            vertical_tabs: true,
            vertical_tabs_mode: VerticalTabsMode::AutoHide,
            show_load_stats: true,
            check_updates: false,
            adblock_paused: vec!["example.com".into(), "news.se".into()],
            js_disabled: vec!["heavy.example".into()],
            images_disabled: vec!["slow.example".into()],
        };
        assert_eq!(Settings::parse(&s.serialize()), s);
        assert_eq!(Settings::parse(&Settings::default().serialize()), Settings::default());
        assert!(Settings::default().password_manager, "built-in password manager is enabled by default");
        assert!(Settings::default().fulltext_index, "local fulltext page index is enabled by default");
        assert!(!Settings::default().zoom_text_only, "full-page zoom is the default");
        assert!(!Settings::default().vertical_tabs, "horizontal tabs are the default (vertical tabs never forced)");
        assert_eq!(Settings::default().vertical_tabs_mode, VerticalTabsMode::Expanded);
        assert_eq!(Settings::default().theme, ThemeMode::Dark);
        assert_eq!(ThemeMode::from_key("warm"), Some(ThemeMode::Light));
        assert_eq!(ThemeMode::from_key("slate"), Some(ThemeMode::Slate));
        assert_eq!(VerticalTabsMode::from_key("collapsed"), Some(VerticalTabsMode::Collapsed));
        assert_eq!(VerticalTabsMode::from_key("autohide"), Some(VerticalTabsMode::AutoHide));
        assert_eq!(Settings::parse("zoom\t333\nzoom_text_only\tmaybe\nvertical_tabs\tmaybe\nvertical_tabs_mode\tbogus\nsearch\tnope\npassword_manager\tmaybe\nfulltext_index\tnope\nwhat\tever\n"), Settings::default());
    }

    #[test]
    fn the_form_changes_what_it_sends() {
        let mut s = Settings::default();
        s.apply_form("search=google&startup=newtab&downloads=C%3A%5CUsers%5Cx%5CH%C3%A4mtat&zoom=90&zoom_text_only=on&adblock=off&ctrl_tab_mru=on&https_only=on&fulltext_index=off&password_manager=off&vertical_tabs=on&vertical_tabs_mode=collapsed");
        assert!(!s.adblock);
        assert!(s.ctrl_tab_mru);
        assert!(s.https_only);
        assert!(!s.fulltext_index);
        assert!(!s.password_manager);
        assert!(s.zoom_text_only);
        assert!(s.vertical_tabs);
        assert_eq!(s.vertical_tabs_mode, VerticalTabsMode::Collapsed);
        assert_eq!(s.search, Search::Google);
        assert_eq!(s.startup, Startup::NewTab);
        assert_eq!(s.download_dir, Some(PathBuf::from("C:\\Users\\x\\Hämtat")));
        assert_eq!(s.zoom, 90);
        s.apply_form("downloads=+&zoom=7&zoom_text_only=off&ctrl_tab_mru=off&https_only=off&fulltext_index=on&password_manager=on&vertical_tabs=off&vertical_tabs_mode=autohide");
        assert_eq!(s.download_dir, None, "an empty folder means the default");
        assert_eq!(s.zoom, 90);
        assert!(!s.zoom_text_only);
        assert!(!s.vertical_tabs);
        assert_eq!(s.vertical_tabs_mode, VerticalTabsMode::AutoHide);
        assert!(!s.ctrl_tab_mru);
        assert!(!s.https_only);
        assert!(s.fulltext_index);
        assert!(s.password_manager);
        s.apply_form("password_manager=invalid&zoom_text_only=bogus&vertical_tabs=nope&vertical_tabs_mode=nope");
        assert!(s.password_manager, "unknown password_manager value must be ignored");
        assert!(!s.zoom_text_only, "unknown zoom_text_only value must be ignored");
        assert!(!s.vertical_tabs, "unknown vertical_tabs value must be ignored");
        assert_eq!(s.vertical_tabs_mode, VerticalTabsMode::AutoHide, "unknown vertical_tabs_mode must be ignored");
        assert_eq!(form_pairs("a=1+2&b&c=%26"), [("a".into(), "1 2".into()), ("b".into(), String::new()), ("c".into(), "&".into())]);
    }
}
