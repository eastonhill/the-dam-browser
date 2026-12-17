//! Downloads: which responses are saved instead of shown, under what name
//! and where, and the list of what has been saved (kept in the profile).

use crate::profile;
use slop_url::Url;
use std::path::{Path, PathBuf};

/// Whether a response is a file to save rather than a page to show:
/// anything the server marks as an attachment, and anything the browser
/// cannot show (it shows HTML, text, JSON, scripts and images).
pub fn should_download(mime: &str, disposition: Option<&str>) -> bool {
    if disposition.is_some_and(|d| d.trim().to_ascii_lowercase().starts_with("attachment")) {
        return true;
    }
    let shown = mime.is_empty() || mime == "text/html" || mime == "application/xhtml+xml" || mime.starts_with("text/") || mime.ends_with("json") || mime.ends_with("javascript") || mime.ends_with("+xml") || mime == "application/xml" || mime.starts_with("image/");
    !shown
}

/// The name to save a response under: the one `Content-Disposition` gives
/// (`filename*` before `filename`), else the last part of the URL's path,
/// with an extension from the content type when it has none, made safe to
/// use as a file name.
pub fn file_name(disposition: Option<&str>, url: &Url, mime: &str) -> String {
    let from_header = disposition.and_then(disposition_name);
    let name = from_header.unwrap_or_else(|| {
        let last = url.path().rsplit('/').next().unwrap_or("");
        String::from_utf8_lossy(&slop_url::percent_decode(last)).into_owned()
    });
    let mut name = sanitize(&name);
    if name.is_empty() {
        name = url.host().filter(|h| !h.is_empty()).map_or("hämtning".to_string(), |h| sanitize(h));
    }
    if !name.contains('.') || name.ends_with('.') {
        if let Some(ext) = extension_for(mime) {
            name = format!("{}.{ext}", name.trim_end_matches('.'));
        }
    }
    name
}

/// The file name in a `Content-Disposition` header (RFC 6266).
fn disposition_name(header: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for part in split_params(header).into_iter().skip(1) {
        let Some((key, value)) = part.split_once('=') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "filename*" => {
                // charset'language'percent-encoded
                let mut it = value.splitn(3, '\'');
                let (charset, _, encoded) = (it.next()?, it.next()?, it.next()?);
                let bytes = slop_url::percent_decode(encoded);
                extended = Some(if charset.eq_ignore_ascii_case("utf-8") { String::from_utf8_lossy(&bytes).into_owned() } else { bytes.iter().map(|&b| b as char).collect() });
            }
            "filename" => plain = Some(unquote(value)),
            _ => {}
        }
    }
    extended.or(plain).filter(|n| !n.trim().is_empty())
}

/// Split a header at the semicolons that are not inside quotes.
fn split_params(header: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut escaped) = (Vec::new(), String::new(), false, false);
    for c in header.chars() {
        match c {
            _ if escaped => {
                cur.push(c);
                escaped = false;
            }
            '\\' if quoted => {
                cur.push(c);
                escaped = true;
            }
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            ';' if !quoted => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let mut out = String::new();
        // A backslash escapes a quote or a backslash; elsewhere it is kept
        // (Windows paths sent by some servers).
        let mut chars = s[1..s.len() - 1].chars().peekable();
        while let Some(c) = chars.next() {
            match (c, chars.peek()) {
                ('\\', Some(&next @ ('"' | '\\'))) => {
                    out.push(next);
                    chars.next();
                }
                _ => out.push(c),
            }
        }
        out
    } else {
        s.to_string()
    }
}

fn extension_for(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-7z-compressed" => "7z",
        "application/x-tar" => "tar",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/jxl" => "jxl",
        "image/tiff" => "tif",
        "image/bmp" => "bmp",
        "text/plain" => "txt",
        "text/csv" => "csv",
        "application/json" => "json",
        _ => return None,
    })
}

/// A name that is safe as a file name on every system: no directories, no
/// characters Windows forbids, no device names, not hidden, not too long.
pub fn sanitize(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut out: String = base.chars().map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c }).collect();
    out = out.trim().trim_start_matches('.').trim_end_matches(['.', ' ']).to_string();
    let stem = out.split('.').next().unwrap_or("").trim().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
    if device {
        out.insert(0, '_');
    }
    if out.chars().count() > 150 {
        let (stem, ext) = match out.rsplit_once('.') {
            Some((s, e)) if e.chars().count() <= 10 => (s.to_string(), format!(".{e}")),
            _ => (out.clone(), String::new()),
        };
        out = stem.chars().take(150 - ext.chars().count()).collect::<String>() + &ext;
    }
    out
}

/// `name` in `dir`, or `name (1)`, `name (2)` … if that file exists.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    (1..)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

/// The user's Downloads folder.
pub fn default_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = if cfg!(windows) { env("USERPROFILE") } else { env("HOME") };
    home.map(|h| h.join("Downloads"))
}

/// Sanitize a URL for Windows Mark of the Web (`Zone.Identifier`):
/// strip credentials (`user:pass@`), control characters, and reject non-http(s)
/// schemes (returning `"about:internet"` for data/blob or other non-http schemes
/// when `fallback_internet` is true).
pub fn motw_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    // Rebuild without userinfo or control characters so secrets never enter Zone.Identifier.
    let host = parsed.host()?;
    let mut out = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        out.push(':');
        out.push_str(&port.to_string());
    }
    out.push_str(parsed.path());
    if let Some(q) = parsed.query() {
        out.push('?');
        out.push_str(q);
    }
    let clean: String = out.chars().filter(|c| !c.is_control()).collect();
    Some(clean)
}

/// Build the INI payload for a Windows NTFS `Zone.Identifier` Alternate Data Stream
/// (`ZoneId=3` = Internet Zone) so SmartScreen and Office Protected View engage.
pub fn mark_of_the_web_content(host_url: Option<&str>, referrer_url: Option<&str>) -> String {
    let mut out = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
    if let Some(r) = referrer_url.and_then(motw_url) {
        out.push_str("ReferrerUrl=");
        out.push_str(&r);
        out.push_str("\r\n");
    }
    let host = host_url.and_then(motw_url).unwrap_or_else(|| "about:internet".to_string());
    out.push_str("HostUrl=");
    out.push_str(&host);
    out.push_str("\r\n");
    out
}

/// Attach Windows Mark of the Web (`<path>:Zone.Identifier`) to a downloaded file.
/// On non-Windows platforms this is a no-op.
pub fn write_mark_of_the_web(path: &Path, host_url: Option<&str>, referrer_url: Option<&str>) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut ads = path.as_os_str().to_os_string();
        ads.push(":Zone.Identifier");
        let content = mark_of_the_web_content(host_url, referrer_url);
        std::fs::write(PathBuf::from(ads), content.as_bytes())?;
    }
    #[cfg(not(windows))]
    {
        let _ = (path, host_url, referrer_url);
    }
    Ok(())
}

/// Save `bytes` as `name` in `dir`, beside any file of that name. The file
/// is written under a temporary name first, so a half-written file never
/// has the real one. On Windows, attaches Mark of the Web (`Zone.Identifier`).
#[allow(dead_code)]
pub fn save(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    save_with_source(dir, name, bytes, None, None)
}

/// Like [`save`], recording `source` in Windows `Zone.Identifier` (`HostUrl`).
#[allow(dead_code)]
pub fn save_from(dir: &Path, name: &str, bytes: &[u8], source: Option<&Url>) -> std::io::Result<PathBuf> {
    let url_str = source.map(Url::to_string);
    save_with_source(dir, name, bytes, url_str.as_deref(), None)
}

/// Like [`save`], recording `source_url` and `referrer_url` in Windows
/// `Zone.Identifier` (`HostUrl` / `ReferrerUrl`). Local `file:` downloads are
/// not tagged with Internet `ZoneId=3`.
pub fn save_with_source(dir: &Path, name: &str, bytes: &[u8], source_url: Option<&str>, referrer_url: Option<&str>) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = unique_path(dir, name);
    let part = path.with_file_name(format!("{}.part", path.file_name().and_then(|n| n.to_str()).unwrap_or("hämtning")));
    std::fs::write(&part, bytes)?;
    if let Err(e) = std::fs::rename(&part, &path) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    // Best-effort on non-NTFS volumes (FAT32/exFAT do not support ADS).
    // Local file:// copies are not tagged with Internet ZoneId=3.
    let is_local_file = source_url.is_some_and(|u| u.trim().to_ascii_lowercase().starts_with("file:"));
    if !is_local_file {
        let _ = write_mark_of_the_web(&path, source_url, referrer_url);
    }
    Ok(path)
}

/// Files that run code when they are opened: the browser asks before saving
/// them and never executes them directly (only shows them in their folder).
pub fn is_executable(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(
        ext.as_str(),
        "exe"
            | "msi"
            | "msix"
            | "appx"
            | "bat"
            | "cmd"
            | "com"
            | "scr"
            | "pif"
            | "ps1"
            | "psm1"
            | "vbs"
            | "vbe"
            | "js"
            | "jse"
            | "wsf"
            | "wsh"
            | "hta"
            | "jar"
            | "jnlp"
            | "lnk"
            | "reg"
            | "dll"
            | "cpl"
            | "msc"
            | "url"
            | "website"
            | "sh"
            | "py"
            | "pyw"
            | "app"
            | "dmg"
            | "deb"
            | "rpm"
            | "iso"
            | "img"
            | "vhd"
            | "vhdx"
            | "chm"
            | "scf"
            | "inf"
            | "application"
            | "appref-ms"
            | "settingcontent-ms"
            | "library-ms"
            | "searchconnector-ms"
            | "diagcab"
            | "docm"
            | "xlsm"
            | "pptm"
            | "xll"
            | "xlam"
            | "svg"
            | "html"
            | "htm"
            | "mhtml"
    )
}

/// Open a saved file with the program the system uses for it.
pub fn open(path: &Path) {
    if is_executable(&path.to_string_lossy()) {
        return show_in_folder(path);
    }
    let program = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(program).arg(path).spawn();
}

/// Show a saved file in its folder.
pub fn show_in_folder(path: &Path) {
    if cfg!(windows) {
        let mut arg = std::ffi::OsString::from("/select,");
        arg.push(path);
        let _ = std::process::Command::new("explorer").arg(arg).spawn();
    } else {
        let dir = path.parent().unwrap_or(path);
        let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let _ = std::process::Command::new(program).arg(dir).spawn();
    }
}

/// A size in words: "840 byte", "12 kB", "2,3 MB".
pub fn format_size(bytes: u64) -> String {
    let b = bytes as f64;
    let one = |v: f64, unit: &str| {
        let s = if v < 10.0 { format!("{v:.1}") } else { format!("{v:.0}") };
        format!("{} {unit}", s.replace('.', ","))
    };
    match bytes {
        0..1000 => format!("{bytes} byte"),
        1000..1_000_000 => one(b / 1e3, "kB"),
        1_000_000..1_000_000_000 => one(b / 1e6, "MB"),
        _ => one(b / 1e9, "GB"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Running,
    Done { bytes: u64 },
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Download {
    pub id: u64,
    pub url: String,
    pub name: String,
    pub path: Option<PathBuf>,
    pub state: State,
    /// When it started (seconds since 1970).
    pub when: u64,
}

/// The downloads, newest last; finished ones are kept in the profile.
#[derive(Default)]
pub struct Downloads {
    list: Vec<Download>,
    next_id: u64,
}

const KEEP: usize = 200;

impl Downloads {
    fn file() -> Option<PathBuf> {
        profile::directory().map(|d| d.join("downloads.tsv"))
    }

    pub fn load() -> Downloads {
        let text = Self::file().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        Downloads::parse(&text)
    }

    pub fn parse(text: &str) -> Downloads {
        let mut d = Downloads::default();
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            let [when, state, url, name, path] = f[..] else { continue };
            let state = match state.split_once(':') {
                Some(("done", bytes)) => State::Done { bytes: bytes.parse().unwrap_or(0) },
                Some(("failed", why)) => State::Failed(why.to_string()),
                _ => State::Failed("avbröts".into()),
            };
            d.next_id += 1;
            d.list.push(Download { id: d.next_id, url: url.into(), name: name.into(), path: (!path.is_empty()).then(|| PathBuf::from(path)), state, when: when.parse().unwrap_or(0) });
        }
        d
    }

    pub fn serialize(&self) -> String {
        let clean = |s: &str| s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>();
        let mut out = String::new();
        for d in self.list.iter().filter(|d| d.state != State::Running) {
            let state = match &d.state {
                State::Done { bytes } => format!("done:{bytes}"),
                State::Failed(why) => format!("failed:{}", clean(why)),
                State::Running => unreachable!(),
            };
            let path = d.path.as_ref().map(|p| clean(&p.to_string_lossy())).unwrap_or_default();
            out.push_str(&format!("{}\t{state}\t{}\t{}\t{path}\n", d.when, clean(&d.url), clean(&d.name)));
        }
        out
    }

    pub fn save(&self) {
        if let Some(path) = Self::file() {
            let _ = profile::write_atomic(&path, &self.serialize());
        }
    }

    /// A download that has started; its id.
    pub fn start(&mut self, url: &str, name: &str) -> u64 {
        self.next_id += 1;
        let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.list.push(Download { id: self.next_id, url: url.into(), name: name.into(), path: None, state: State::Running, when });
        let excess = self.list.len().saturating_sub(KEEP);
        self.list.drain(..excess);
        self.next_id
    }

    /// A download has ended: saved at `path`, or failed.
    pub fn finish(&mut self, id: u64, result: Result<(PathBuf, u64), String>) {
        if let Some(d) = self.list.iter_mut().find(|d| d.id == id) {
            match result {
                Ok((path, bytes)) => {
                    d.name = path.file_name().map_or(d.name.clone(), |n| n.to_string_lossy().into_owned());
                    d.path = Some(path);
                    d.state = State::Done { bytes };
                }
                Err(e) => d.state = State::Failed(e),
            }
        }
    }

    pub fn get(&self, id: u64) -> Option<&Download> {
        self.list.iter().find(|d| d.id == id)
    }

    pub fn all(&self) -> &[Download] {
        &self.list
    }

    /// Forget the downloads that have ended (the files stay).
    pub fn clear(&mut self) {
        self.list.retain(|d| d.state == State::Running);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn what_is_saved_and_what_is_shown() {
        assert!(should_download("application/zip", None));
        assert!(should_download("application/octet-stream", None));
        assert!(should_download("application/pdf", None));
        assert!(should_download("video/mp4", None));
        assert!(should_download("text/html", Some("attachment; filename=a.html")));
        assert!(should_download("text/csv", Some(" Attachment")));
        assert!(!should_download("text/html", None));
        assert!(!should_download("text/html", Some("inline")));
        assert!(!should_download("", None));
        assert!(!should_download("text/plain", None));
        assert!(!should_download("application/json", None));
        assert!(!should_download("image/png", None));
        assert!(!should_download("image/svg+xml", None));
    }

    #[test]
    fn file_names_come_from_the_header_or_the_address() {
        let u = url("https://a.se/files/r%C3%A4kning%201.pdf?x=1");
        assert_eq!(file_name(None, &u, "application/pdf"), "räkning 1.pdf");
        assert_eq!(file_name(Some("attachment; filename=\"rapport \\\"x\\\".pdf\""), &u, ""), "rapport _x_.pdf");
        assert_eq!(file_name(Some("attachment; filename=plain.txt; filename*=UTF-8''%C3%A5r.txt"), &u, ""), "år.txt");
        assert_eq!(file_name(Some("attachment; filename=\"a;b.zip\""), &u, ""), "a;b.zip");
        assert_eq!(file_name(Some("attachment"), &url("https://a.se/get"), "application/zip"), "get.zip");
        assert_eq!(file_name(None, &url("https://dl.a.se/"), "application/octet-stream"), "dl.a.se");
        assert_eq!(file_name(Some("attachment; filename=\"../../evil.exe\""), &u, ""), "evil.exe");
        assert_eq!(file_name(Some("attachment; filename=\"C:\\Windows\\x.dll\""), &u, ""), "x.dll");
    }

    #[test]
    fn names_are_safe_on_windows() {
        assert_eq!(sanitize("a<b>c:d|e?f*g.txt"), "a_b_c_d_e_f_g.txt");
        assert_eq!(sanitize("con.txt"), "_con.txt");
        assert_eq!(sanitize("COM1"), "_COM1");
        assert_eq!(sanitize("COMPUTER.txt"), "COMPUTER.txt");
        assert_eq!(sanitize("..hidden"), "hidden");
        assert_eq!(sanitize("trailing. . "), "trailing");
        assert_eq!(sanitize("tab\there"), "tab_here");
        let long = format!("{}.pdf", "x".repeat(400));
        assert_eq!(sanitize(&long).chars().count(), 150);
        assert!(sanitize(&long).ends_with(".pdf"));
    }

    #[test]
    fn saving_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("slop-downloads-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = save(&dir, "fil.txt", b"ett").unwrap();
        let b = save(&dir, "fil.txt", b"tva").unwrap();
        let c = save(&dir, "README", b"tre").unwrap();
        let d = save(&dir, "README", b"fyra").unwrap();
        assert_eq!(a.file_name().unwrap(), "fil.txt");
        assert_eq!(b.file_name().unwrap(), "fil (1).txt");
        assert_eq!(d.file_name().unwrap(), "README (1)");
        assert_eq!(std::fs::read(&a).unwrap(), b"ett");
        assert_eq!(std::fs::read(&b).unwrap(), b"tva");
        assert_eq!(std::fs::read(&c).unwrap(), b"tre");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4, "no .part files are left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn executables_are_not_opened() {
        assert!(is_executable("setup.EXE"));
        assert!(is_executable("x.ps1"));
        assert!(is_executable("disk.iso"));
        assert!(is_executable("help.chm"));
        for risky in [
            "disk.vhd",
            "disk.VHDX",
            "invoice.docm",
            "budget.xlsm",
            "deck.pptm",
            "addin.xll",
            "macro.xlam",
            "script.py",
            "gui.pyw",
            "vector.svg",
            "phish.html",
            "phish.htm",
            "archive.mhtml",
            "evil.SettingContent-ms",
            "share.library-ms",
            "search.searchConnector-ms",
            "troubleshoot.diagcab",
            "link.website",
            "app.jnlp",
        ] {
            assert!(is_executable(risky), "expected {risky} to be flagged as executable/dangerous");
        }
        assert!(!is_executable("a.pdf"));
        assert!(!is_executable("photo.png"));
        assert!(!is_executable("report.docx"));
        assert!(!is_executable("exe"));
    }

    #[test]
    fn mark_of_the_web_strips_credentials_and_writes_ads_on_windows() {
        let content = mark_of_the_web_content(
            Some("https://alice:secret@example.com/dl/app.exe?a=1"),
            Some("https://ref.example/page"),
        );
        assert!(content.starts_with("[ZoneTransfer]\r\nZoneId=3\r\n"));
        assert!(content.contains("ReferrerUrl=https://ref.example/page\r\n"));
        assert!(content.contains("HostUrl=https://example.com/dl/app.exe?a=1\r\n"));
        assert!(!content.contains("alice") && !content.contains("secret"));

        // Non-http(s) URLs fall back to about:internet.
        let fallback = mark_of_the_web_content(Some("data:text/plain,hi"), Some("file:///C:/x"));
        assert!(fallback.contains("HostUrl=about:internet\r\n"));
        assert!(!fallback.contains("ReferrerUrl="));

        #[cfg(windows)]
        {
            let dir = std::env::temp_dir().join(format!("slop-motw-a-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let saved = save_with_source(
                &dir,
                "report.pdf",
                b"%PDF-1.4",
                Some("https://files.example/report.pdf"),
                Some("https://portal.example/"),
            )
            .unwrap();
            let mut ads = saved.as_os_str().to_os_string();
            ads.push(":Zone.Identifier");
            let read_back = std::fs::read_to_string(PathBuf::from(ads)).expect("Zone.Identifier ADS must exist on NTFS");
            assert!(read_back.contains("[ZoneTransfer]"));
            assert!(read_back.contains("ZoneId=3"));
            assert!(read_back.contains("HostUrl=https://files.example/report.pdf"));
            assert!(read_back.contains("ReferrerUrl=https://portal.example/"));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn sizes_in_words() {
        assert_eq!(format_size(840), "840 byte");
        assert_eq!(format_size(12_400), "12 kB");
        assert_eq!(format_size(2_340_000), "2,3 MB");
        assert_eq!(format_size(1_500_000_000), "1,5 GB");
    }

    #[test]
    fn the_list_survives_a_restart() {
        let mut d = Downloads::default();
        let a = d.start("https://a.se/x.zip", "x.zip");
        let b = d.start("https://a.se/y.zip", "y.zip");
        let running = d.start("https://a.se/z.zip", "z.zip");
        d.finish(a, Ok((PathBuf::from("C:/Downloads/x (1).zip"), 1234)));
        d.finish(b, Err("Anslutningen bröts".into()));
        assert_eq!(d.get(a).unwrap().name, "x (1).zip");
        let again = Downloads::parse(&d.serialize());
        assert_eq!(again.all().len(), 2, "running downloads are not saved");
        assert_eq!(again.all()[0].state, State::Done { bytes: 1234 });
        assert_eq!(again.all()[0].path.as_deref(), Some(Path::new("C:/Downloads/x (1).zip")));
        assert_eq!(again.all()[1].state, State::Failed("Anslutningen bröts".into()));
        d.clear();
        assert_eq!(d.all().iter().map(|x| x.id).collect::<Vec<_>>(), [running]);
    }

    #[cfg(windows)]
    #[test]
    fn mark_of_the_web_writes_zone_identifier() {
        let dir = std::env::temp_dir().join(format!("slop-motw-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = Url::parse("https://user:secret@example.com/files/setup.zip?a=1#frag").unwrap();
        let saved = save_from(&dir, "setup.zip", b"payload", Some(&url)).unwrap();
        let mut ads = saved.as_os_str().to_os_string();
        ads.push(":Zone.Identifier");
        let content = std::fs::read_to_string(PathBuf::from(&ads)).expect("Zone.Identifier ADS written on NTFS");
        assert!(content.contains("[ZoneTransfer]"), "{content}");
        assert!(content.contains("ZoneId=3"), "{content}");
        assert!(content.contains("HostUrl=https://example.com/files/setup.zip?a=1"), "{content}");
        assert!(!content.contains("secret") && !content.contains("#frag"), "credentials and fragment must be stripped: {content}");

        // file:// downloads do not get Internet ZoneId=3.
        let local = Url::parse("file:///C:/temp/local.txt").unwrap();
        let local_saved = save_from(&dir, "local.txt", b"ok", Some(&local)).unwrap();
        let mut local_ads = local_saved.as_os_str().to_os_string();
        local_ads.push(":Zone.Identifier");
        assert!(std::fs::read_to_string(PathBuf::from(&local_ads)).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
