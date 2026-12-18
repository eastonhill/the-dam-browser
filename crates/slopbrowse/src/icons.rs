//! Crisp vector SVG icons for the browser chrome, rasterised once per size
//! via `slop_svg` and cached as 8-bit alpha masks so they can be tinted to any
//! theme colour at zero cost.

use slop_gfx::{Canvas, Color};
use slop_svg::Svg;
use std::collections::HashMap;

/// The SlopBrowse application icon (stylised beaver teeth on a warm orange
/// circle), shared between the OS window/taskbar icon, `about:` tab favicons,
/// and `about:newtab`.
pub const APP_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="#ffa310"/>
      <stop offset="55%" stop-color="#fe7c04"/>
      <stop offset="100%" stop-color="#ea4b03"/>
    </linearGradient>
    <linearGradient id="tooth" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="#fffbf8"/>
      <stop offset="82%" stop-color="#fcf4ee"/>
      <stop offset="100%" stop-color="#f5e6d9"/>
    </linearGradient>
    <clipPath id="circle-clip">
      <circle cx="128" cy="128" r="115"/>
    </clipPath>
  </defs>
  <circle cx="128" cy="128" r="115" fill="url(#bg)"/>
  <g clip-path="url(#circle-clip)">
    <path d="M 127.5 6 L 32 6 L 43 58 L 68 168 C 70 176 74.5 180.5 82 183 L 104 189 C 112 191 117 187 118.5 178 L 127.5 82 Z" fill="url(#tooth)" stroke="#4a1500" stroke-width="9" stroke-linejoin="round"/>
    <path d="M 128.5 6 L 224 6 L 213 58 L 188 168 C 186 176 181.5 180.5 174 183 L 152 189 C 144 191 139 187 137.5 178 L 128.5 82 Z" fill="url(#tooth)" stroke="#4a1500" stroke-width="9" stroke-linejoin="round"/>
    <path d="M 96 31 C 76 37 62 48 57 62 C 56 76 60 93 65 112" fill="none" stroke="#ffffff" stroke-width="8" stroke-linecap="round" stroke-linejoin="round" opacity="0.92"/>
    <path d="M 160 31 C 180 37 194 48 199 62 C 200 76 196 93 191 112" fill="none" stroke="#ffffff" stroke-width="8" stroke-linecap="round" stroke-linejoin="round" opacity="0.92"/>
  </g>
  <circle cx="128" cy="128" r="115" fill="none" stroke="#4a1500" stroke-width="10"/>
</svg>"##;

/// Render the application icon as a 64×64 RGBA `slop_image::Image` (cached
/// once per process), used for the window icon and internal `about:` tabs.
pub fn app_icon_image() -> Option<slop_image::Image> {
    static CACHED: std::sync::OnceLock<Option<slop_image::Image>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let svg = Svg::from_bytes(APP_ICON_SVG.as_bytes())?;
            let img = svg.render(64, 64);
            Some(slop_image::Image { width: img.width, height: img.height, rgba: img.rgba })
        })
        .clone()
}

/// Render the application icon as a 64×64 RGBA `winit` window icon.
pub fn app_window_icon() -> Option<winit::window::Icon> {
    let img = app_icon_image()?;
    winit::window::Icon::from_rgba(img.rgba, img.width, img.height).ok()
}

/// Window `app_id` / `WM_CLASS` on Linux: matches `$FLATPAK_ID` inside a
/// Flatpak sandbox so desktop shells resolve the exported `.desktop` entry and
/// icon, and falls back to `"slopbrowse"` everywhere else.
pub fn linux_app_id_from(flatpak_id: Option<&str>) -> String {
    flatpak_id.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("slopbrowse").to_string()
}

#[cfg(target_os = "linux")]
pub fn linux_app_id() -> String {
    let flatpak_id = std::env::var("FLATPAK_ID").ok();
    linux_app_id_from(flatpak_id.as_deref())
}

#[cfg(any(target_os = "linux", test))]
fn is_system_install_path(exe: &std::path::Path) -> bool {
    exe.starts_with("/usr") || exe.starts_with("/opt") || exe.starts_with("/app")
}

#[cfg(any(target_os = "linux", test))]
fn should_install_desktop_icon_with(
    env_profile: Option<&std::ffi::OsStr>,
    portable: bool,
    flatpak_id: Option<&std::ffi::OsStr>,
    exe: Option<&std::path::Path>,
    system_desktop_exists: bool,
) -> bool {
    if env_profile.is_some_and(|v| !v.is_empty()) || portable {
        return false;
    }
    if flatpak_id.is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if system_desktop_exists && exe.is_some_and(is_system_install_path) {
        return false;
    }
    true
}

/// On Linux desktops (GNOME/KDE/Wayland/X11), the dock/taskbar resolves the
/// application icon from `~/.local/share/applications/slopbrowse.desktop` and
/// `~/.local/share/icons/hicolor/scalable/apps/slopbrowse.svg` via `WM_CLASS`
/// / `app_id`. Install them cleanly if missing or outdated, unless running
/// with a custom profile, portable mode, Flatpak, or a system package that
/// already provides a desktop entry.
#[cfg(target_os = "linux")]
pub fn ensure_desktop_icon() {
    let env_profile = std::env::var_os("SLOP_PROFILE");
    let flatpak_id = std::env::var_os("FLATPAK_ID");
    let exe_path = std::env::current_exe().ok();
    let system_desktop_exists = [
        "/usr/share/applications/io.github.eastonhill.TheDamBrowser.desktop",
        "/usr/share/applications/slopbrowse.desktop",
        "/usr/local/share/applications/io.github.eastonhill.TheDamBrowser.desktop",
        "/usr/local/share/applications/slopbrowse.desktop",
    ]
    .iter()
    .any(|p| std::path::Path::new(p).is_file());
    if !should_install_desktop_icon_with(
        env_profile.as_deref(),
        crate::profile::is_portable(),
        flatpak_id.as_deref(),
        exe_path.as_deref(),
        system_desktop_exists,
    ) {
        return;
    }
    let Some(data_home) = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share")))
    else {
        return;
    };
    let icon_path = data_home.join("icons/hicolor/scalable/apps/slopbrowse.svg");
    if std::fs::read_to_string(&icon_path).ok().as_deref() != Some(APP_ICON_SVG) {
        let _ = crate::profile::write_atomic(&icon_path, APP_ICON_SVG);
    }
    let exe = exe_path.as_deref().and_then(|p| p.to_str().map(str::to_string)).unwrap_or_else(|| "slopbrowse".into());
    let desktop = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=The Dam Browser\n\
         GenericName=Web Browser\n\
         Comment=An independent web browser written from scratch in Rust\n\
         Exec=\"{exe}\" %u\n\
         Icon={}\n\
         Terminal=false\n\
         Categories=Network;WebBrowser;\n\
         MimeType=text/html;text/xml;application/xhtml+xml;x-scheme-handler/http;x-scheme-handler/https;\n\
         StartupWMClass=slopbrowse\n",
        icon_path.display()
    );
    let desktop_path = data_home.join("applications/slopbrowse.desktop");
    if std::fs::read_to_string(&desktop_path).ok().as_deref() != Some(desktop.as_str()) {
        let _ = crate::profile::write_atomic(&desktop_path, &desktop);
    }
}

#[cfg(not(target_os = "linux"))]
pub fn ensure_desktop_icon() {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    Back,
    Forward,
    Reload,
    Stop,
    Plus,
    Close,
    StarOutline,
    StarFilled,
    Shield,
    ShieldOff,
    Bug,
    MenuDots,
    Search,
    ChevronUp,
    ChevronDown,
    ChevronLeft,
    ChevronRight,
    Sidebar,
    Tab,
    History,
    Download,
    Settings,
    Console,
    Clock,
    Pin,
    Warning,
    Globe,
    Trash,
    Check,
    Copy,
    Sun,
    Moon,
    ZoomIn,
    ZoomOut,
    External,
    Zap,
    Sort,
    ArrowUp,
    Code,
    Image,
    VolumeOn,
    VolumeOff,
    /// Animated loading spinner frame (0..12).
    Spinner(u8),
}

impl Icon {
    fn svg(self) -> String {
        let body: String = match self {
            Icon::Back => r##"<path d="M19 12H5M12 19l-7-7 7-7" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Forward => r##"<path d="M5 12h14M12 5l7 7-7 7" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Reload => r##"<path d="M21 12a9 9 0 1 1-2.64-6.36L21 8" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/><path d="M21 3v5h-5" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Stop | Icon::Close => r##"<path d="M18 6L6 18M6 6l12 12" fill="none" stroke="#000" stroke-width="2.1" stroke-linecap="round"/>"##.into(),
            Icon::Plus => r##"<path d="M12 5v14M5 12h14" fill="none" stroke="#000" stroke-width="2.1" stroke-linecap="round"/>"##.into(),
            Icon::StarOutline => r##"<path d="M12 2.5l2.9 5.9 6.5.9-4.7 4.6 1.1 6.5L12 17.3 6.2 20.4l1.1-6.5-4.7-4.6 6.5-.9L12 2.5z" fill="none" stroke="#000" stroke-width="1.8" stroke-linejoin="round"/>"##.into(),
            Icon::StarFilled => r##"<path d="M12 2.5l2.9 5.9 6.5.9-4.7 4.6 1.1 6.5L12 17.3 6.2 20.4l1.1-6.5-4.7-4.6 6.5-.9L12 2.5z" fill="#000"/>"##.into(),
            Icon::Shield => r##"<path d="M12 2.5L4.5 5.8v5.7c0 4.8 3.2 9.1 7.5 10.5 4.3-1.4 7.5-5.7 7.5-10.5V5.8L12 2.5z" fill="none" stroke="#000" stroke-width="1.9" stroke-linejoin="round"/><path d="M9.2 12.2l2 2 3.8-4.2" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::ShieldOff => r##"<path d="M12 2.5L4.5 5.8v5.7c0 4.8 3.2 9.1 7.5 10.5 4.3-1.4 7.5-5.7 7.5-10.5V5.8L12 2.5z" fill="none" stroke="#000" stroke-width="1.9" stroke-linejoin="round"/><path d="M4 4l16 16" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round"/>"##.into(),
            Icon::Bug => r##"<rect x="8" y="8" width="8" height="10" rx="4" fill="none" stroke="#000" stroke-width="1.8"/><path d="M9 8V6.5a3 3 0 0 1 6 0V8M4 11h4M16 11h4M4.5 16h3.8M15.7 16h3.8M6 6.5l2.5 2M18 6.5l-2.5 2M12 8v10" fill="none" stroke="#000" stroke-width="1.7" stroke-linecap="round"/>"##.into(),
            Icon::MenuDots => r##"<circle cx="12" cy="5.5" r="1.7" fill="#000"/><circle cx="12" cy="12" r="1.7" fill="#000"/><circle cx="12" cy="18.5" r="1.7" fill="#000"/>"##.into(),
            Icon::Search => r##"<circle cx="10.5" cy="10.5" r="6.5" fill="none" stroke="#000" stroke-width="2"/><path d="M15.5 15.5L20.5 20.5" fill="none" stroke="#000" stroke-width="2.1" stroke-linecap="round"/>"##.into(),
            Icon::ChevronUp => r##"<path d="M6 15l6-6 6 6" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::ChevronDown => r##"<path d="M6 9l6 6 6-6" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::ChevronLeft => r##"<path d="M15 6l-6 6 6 6" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::ChevronRight => r##"<path d="M9 6l6 6-6 6" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Sidebar => r##"<rect x="3" y="4.5" width="18" height="15" rx="2.5" fill="none" stroke="#000" stroke-width="1.8"/><path d="M9 4.5v15" fill="none" stroke="#000" stroke-width="1.8"/><path d="M5.5 9h1.5M5.5 12h1.5M5.5 15h1.5" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round"/>"##.into(),
            Icon::Tab => r##"<rect x="3" y="5" width="18" height="14" rx="2.5" fill="none" stroke="#000" stroke-width="1.8"/><path d="M3 9.5h18M9.5 5v4.5" fill="none" stroke="#000" stroke-width="1.8"/>"##.into(),
            Icon::History | Icon::Clock => r##"<circle cx="12" cy="12" r="8.5" fill="none" stroke="#000" stroke-width="1.8"/><path d="M12 7.5V12l3.2 2" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Download => r##"<path d="M12 4v11M7.5 11.5L12 16l4.5-4.5M5 19.5h14" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Settings => r##"<circle cx="12" cy="12" r="3" fill="none" stroke="#000" stroke-width="1.9"/><path d="M12 3v2.5M12 18.5V21M3 12h2.5M18.5 12H21M5.6 5.6l1.8 1.8M16.6 16.6l1.8 1.8M18.4 5.6l-1.8 1.8M7.4 16.6l-1.8 1.8" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round"/>"##.into(),
            Icon::Console => r##"<rect x="3" y="4.5" width="18" height="15" rx="2.5" fill="none" stroke="#000" stroke-width="1.8"/><path d="M7.5 9.5l3 2.5-3 2.5M12.5 14.5h4" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Pin => r##"<path d="M9 4h6l-1 5.5 3 2.5v1.5H7V12l3-2.5L9 4zM12 13.5V20" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Warning => r##"<path d="M12 3.5L2.5 19.5h19L12 3.5z" fill="none" stroke="#000" stroke-width="1.9" stroke-linejoin="round"/><path d="M12 9.5v4.5" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round"/><circle cx="12" cy="16.8" r="1.1" fill="#000"/>"##.into(),
            Icon::Globe => r##"<circle cx="12" cy="12" r="8.5" fill="none" stroke="#000" stroke-width="1.7"/><ellipse cx="12" cy="12" rx="3.8" ry="8.5" fill="none" stroke="#000" stroke-width="1.5"/><path d="M4 12h16" fill="none" stroke="#000" stroke-width="1.5"/>"##.into(),
            Icon::Trash => r##"<path d="M5 7h14M9 7V5a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2M7 7l1 13h8l1-13" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Check => r##"<path d="M5 12.5l4.5 4.5L19 7.5" fill="none" stroke="#000" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Copy => r##"<rect x="9" y="9" width="11" height="11" rx="2" fill="none" stroke="#000" stroke-width="1.8"/><path d="M5 15H4.5A1.5 1.5 0 0 1 3 13.5v-9A1.5 1.5 0 0 1 4.5 3h9A1.5 1.5 0 0 1 15 4.5V5" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round"/>"##.into(),
            Icon::Sun => r##"<circle cx="12" cy="12" r="4" fill="none" stroke="#000" stroke-width="1.9"/><path d="M12 2.5v2.5M12 19v2.5M2.5 12H5M19 12h2.5M5.3 5.3l1.8 1.8M16.9 16.9l1.8 1.8M18.7 5.3l-1.8 1.8M7.1 16.9l-1.8 1.8" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round"/>"##.into(),
            Icon::Moon => r##"<path d="M19.5 14.5A7.5 7.5 0 0 1 9.5 4.5a7.5 7.5 0 1 0 10 10z" fill="none" stroke="#000" stroke-width="1.9" stroke-linejoin="round"/>"##.into(),
            Icon::ZoomIn => r##"<circle cx="10.5" cy="10.5" r="6.5" fill="none" stroke="#000" stroke-width="1.9"/><path d="M15.5 15.5L20 20M10.5 7.5v6M7.5 10.5h6" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round"/>"##.into(),
            Icon::ZoomOut => r##"<circle cx="10.5" cy="10.5" r="6.5" fill="none" stroke="#000" stroke-width="1.9"/><path d="M15.5 15.5L20 20M7.5 10.5h6" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round"/>"##.into(),
            Icon::External => r##"<path d="M14 4h6v6M20 4l-9 9M18 13v5a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h5" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Zap => r##"<polygon points="13 2 4 14 11.5 14 10.5 22 20 10 12.5 10 13 2" fill="none" stroke="#000" stroke-width="1.9" stroke-linejoin="round"/>"##.into(),
            Icon::Sort => r##"<path d="M7 5v14M7 19l-3.5-3.5M7 19l3.5-3.5M17 19V5M17 5l-3.5 3.5M17 5l3.5 3.5" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::ArrowUp => r##"<path d="M12 19V5M5 12l7-7 7 7" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Code => r##"<path d="M8.5 7.5L3.5 12l5 4.5M15.5 7.5l5 4.5-5 4.5M13.5 5l-3 14" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::Image => r##"<rect x="3.5" y="4.5" width="17" height="15" rx="2.5" fill="none" stroke="#000" stroke-width="1.8"/><circle cx="9" cy="9.5" r="1.5" fill="#000"/><path d="M20.5 15.5l-4.5-4.5-6 6-2.5-2.5-4 4" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"##.into(),
            Icon::VolumeOn => r##"<path d="M11 5L6 9H3v6h3l5 4V5z" fill="none" stroke="#000" stroke-width="1.9" stroke-linejoin="round"/><path d="M15.5 8.5a5 5 0 0 1 0 7M18.5 6a8.5 8.5 0 0 1 0 12" fill="none" stroke="#000" stroke-width="1.9" stroke-linecap="round"/>"##.into(),
            Icon::VolumeOff => r##"<path d="M11 5L6 9H3v6h3l5 4V5z" fill="none" stroke="#000" stroke-width="1.9" stroke-linejoin="round"/><path d="M16 9l5 6M21 9l-5 6" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round"/>"##.into(),
            Icon::Spinner(frame) => {
                let deg = (frame % 12) as f32 * 30.0;
                format!(
                    r##"<g transform="rotate({deg} 12 12)"><circle cx="12" cy="12" r="8" fill="none" stroke="#000" stroke-opacity="0.22" stroke-width="2.4"/><path d="M12 4a8 8 0 0 1 8 8" fill="none" stroke="#000" stroke-width="2.4" stroke-linecap="round"/></g>"##
                )
            }
        };
        format!(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">{body}</svg>"##)
    }
}

/// Cached rasterised alpha masks of chrome SVG icons by `(Icon, pixel_size)`.
#[derive(Default)]
pub struct IconCache {
    masks: HashMap<(Icon, u32), Vec<u8>>,
}

impl IconCache {
    fn mask(&mut self, icon: Icon, px: u32) -> &[u8] {
        let px = px.clamp(8, 128);
        if self.masks.len() > 256 && !self.masks.contains_key(&(icon, px)) {
            self.masks.clear();
        }
        self.masks.entry((icon, px)).or_insert_with(|| {
            let src = icon.svg();
            match Svg::from_bytes(src.as_bytes()) {
                Some(svg) => {
                    let img = svg.render(px, px);
                    img.rgba.chunks_exact(4).map(|p| p[3]).collect()
                }
                None => vec![0u8; (px * px) as usize],
            }
        })
    }

    /// Draw `icon` centred inside `(x, y, w, h)` at `size` device pixels in `color`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(&mut self, canvas: &mut Canvas, icon: Icon, x: f32, y: f32, w: f32, h: f32, size: f32, color: Color, alpha: u8) {
        let px = size.round().clamp(8.0, 128.0) as u32;
        let dx = (x + (w - px as f32) / 2.0).round() as i32;
        let dy = (y + (h - px as f32) / 2.0).round() as i32;
        let mask = self.mask(icon, px);
        canvas.blend_coverage_u8(mask, px as usize, px as usize, dx, dy, color, alpha, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_icons_render_visible_pixels() {
        let mut cache = IconCache::default();
        for icon in [
            Icon::Back,
            Icon::Forward,
            Icon::Reload,
            Icon::Stop,
            Icon::Plus,
            Icon::Close,
            Icon::StarOutline,
            Icon::StarFilled,
            Icon::Shield,
            Icon::ShieldOff,
            Icon::Bug,
            Icon::MenuDots,
            Icon::Search,
            Icon::ChevronUp,
            Icon::ChevronDown,
            Icon::ChevronLeft,
            Icon::ChevronRight,
            Icon::Sidebar,
            Icon::Tab,
            Icon::History,
            Icon::Download,
            Icon::Settings,
            Icon::Console,
            Icon::Pin,
            Icon::Warning,
            Icon::Globe,
            Icon::Zap,
            Icon::Sort,
            Icon::ArrowUp,
            Icon::Code,
            Icon::Image,
            Icon::Spinner(0),
            Icon::Spinner(5),
        ] {
            let m = cache.mask(icon, 20);
            assert_eq!(m.len(), 400);
            assert!(m.iter().any(|&a| a > 128), "icon {icon:?} produced no opaque pixels");
        }
        assert!(app_window_icon().is_some(), "app icon renders to a valid winit Icon");
    }

    #[test]
    fn linux_app_id_prefers_flatpak_id() {
        assert_eq!(linux_app_id_from(None), "slopbrowse");
        assert_eq!(linux_app_id_from(Some("")), "slopbrowse");
        assert_eq!(linux_app_id_from(Some("   ")), "slopbrowse");
        assert_eq!(
            linux_app_id_from(Some("io.github.eastonhill.TheDamBrowser")),
            "io.github.eastonhill.TheDamBrowser"
        );
    }

    #[test]
    fn desktop_icon_install_respects_flatpak_portable_profile_and_system_packages() {
        use std::ffi::OsStr;
        use std::path::Path;
        let local_exe = Path::new("/home/user/bin/slopbrowse");
        let sys_exe = Path::new("/usr/bin/slopbrowse");

        assert!(should_install_desktop_icon_with(None, false, None, Some(local_exe), false));
        assert!(should_install_desktop_icon_with(None, false, None, Some(local_exe), true));
        assert!(!should_install_desktop_icon_with(Some(OsStr::new("/tmp/p")), false, None, Some(local_exe), false));
        assert!(!should_install_desktop_icon_with(None, true, None, Some(local_exe), false));
        assert!(!should_install_desktop_icon_with(
            None,
            false,
            Some(OsStr::new("io.github.eastonhill.TheDamBrowser")),
            Some(local_exe),
            false
        ));
        assert!(!should_install_desktop_icon_with(None, false, None, Some(sys_exe), true));
        assert!(should_install_desktop_icon_with(None, false, None, Some(sys_exe), false));
    }
}
