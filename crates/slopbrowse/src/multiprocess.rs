//! Multi-process renderer host and child process runtime (Step 1 of
//! `docs/sandbox-plan.md`).
//!
//! When enabled (`--multiprocess` or `SLOP_MULTIPROC=1`), each web tab runs
//! HTML/CSS/JS/Wasm parsing, DOM, script execution, styling, layout and page
//! painting inside an isolated child OS process (`slopbrowse --renderer-process`).
//!
//! The child process never loads browser profile files, never opens a window,
//! never opens direct TCP/TLS sockets, and never writes `localStorage`,
//! `IndexedDB`, cookies or clipboard directly: all privileged operations are
//! brokered over [`slop_ipc`] to the browser process, and painted viewports are
//! transferred via shared memory (`memfd_create` + `SCM_RIGHTS` on Linux;
//! named file mappings on Windows).

use crate::{
    AuthorSheet, LayoutDirty, LoadOptions, Loaded, Page, PageEvent, Picture, PreviewFn, ProgressFn,
    SCRIPT_STACK, Sheets, UNDELIVERED_KEY, Wait, WebFont, canvas_pictures, dialog,
    fetch_backgrounds, fetch_missing_web_fonts, fetch_picture, forms, has_missing_web_fonts, image_source, images_to_fetch_with_csp, load,
    panic_message, parallel, register_fonts, script, sheet_refresher_with_csp, spawn_script_thread,
    style_sheets_with_csp, video_pictures, view,
};
use slop_gfx::{Canvas, FontLibrary};
use slop_html::NodeId;
use slop_ipc::{
    BrokerRequest, BrokerResponse, BrowserToRenderer, CursorShape, Decode, Encode, Incoming,
    IpcError, IpcNetError, IpcNetRequest, IpcNetResponse, IpcSender, IpcStreamHead,
    IpcWebAuthnCredentialDescriptor, IpcWebAuthnError, IpcWebAuthnGetRequest,
    IpcWebAuthnGetResponse, IpcWebAuthnMakeRequest, IpcWebAuthnMakeResponse, IpcWsEvent,
    RendererToBrowser, ShmRegion, Transport, start_channel, tags,
};
use slop_layout::{LayoutResult, ScrollOffset};
use slop_net::{
    CacheMode, Client, Destination, Headers, NetError, NetworkBroker, Priority, RedirectMode,
    RemoteWebSocket, Request, RequestOptions, Response, StreamingResponse, WebSocket,
    WebSocketMessage,
};
use slop_css::MediaEnv;
use slop_url::Url;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read};
#[cfg(unix)]
use std::process::{Child, Command};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::OwnedFd;

pub const RENDERER_FLAG: &str = "--renderer-process";
#[cfg(unix)]
pub const IPC_FD_FLAG: &str = "--ipc-fd";
#[cfg(windows)]
pub const IPC_PIPE_FLAG: &str = "--ipc-pipe";
/// `--ipc-handles <child writes>,<child reads>`: the inherited anonymous
/// pipe handles of a child started by [`spawn_child_process`] on Windows.
#[cfg(windows)]
pub const IPC_HANDLES_FLAG: &str = "--ipc-handles";

/// A renderer or media child process.
#[cfg(windows)]
pub type ChildProc = slop_sandbox::SandboxedChild;
#[cfg(unix)]
pub type ChildProc = Child;

/// Start `slopbrowse <flag>` (the renderer or the media process) with an
/// IPC transport. On Windows the parent sets up the sandbox: a restricted,
/// low-integrity token and a job object of its own (`slop_sandbox::
/// spawn_sandboxed`); `SLOP_NO_SANDBOX=1` starts it with the browser's token.
/// Returns the child, the transport and the child's stderr.
pub fn spawn_child_process(flag: &str) -> Result<(ChildProc, Transport, Option<Box<dyn Read + Send>>), String> {
    let exe = std::env::var_os("SLOP_RENDERER_EXE")
        .map(std::path::PathBuf::from)
        .map(Ok)
        .unwrap_or_else(|| {
            // On Linux, if the binary on disk is replaced while the browser is
            // running (e.g. a concurrent `cargo build` or package upgrade),
            // `current_exe()` returns `"... (deleted)"`, causing `ENOENT` on
            // `spawn`. Executing `/proc/self/exe` directly spawns the exact
            // same binary inode as the running browser process so child
            // spawns never break and IPC versions always match.
            #[cfg(target_os = "linux")]
            if std::path::Path::new("/proc/self/exe").exists() {
                return Ok(std::path::PathBuf::from("/proc/self/exe"));
            }
            std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))
        })?;
    #[cfg(unix)]
    {
        let mut cmd = Command::new(exe);
        cmd.arg(flag);
        // What the child prints (its panics above all) goes to the
        // browser's log instead of a console nobody watches.
        cmd.stderr(std::process::Stdio::piped());
        let (mut child, transport) = Transport::spawn_child(&mut cmd, IPC_FD_FLAG).map_err(|e| format!("spawn {flag} failed: {e}"))?;
        let stderr = child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>);
        Ok((child, transport, stderr))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let (transport, child_ends) = Transport::anonymous_for_child().map_err(|e| format!("IPC pipes for {flag}: {e}"))?;
        let handles = format!("{},{}", child_ends[0].as_raw_handle() as usize, child_ends[1].as_raw_handle() as usize);
        let args = [flag.into(), IPC_HANDLES_FLAG.into(), handles.into()];
        // Renderers get the strictest token: after start-up they can open no
        // file, registry key or socket. The media process needs Media
        // Foundation, which loads DLLs and reads the registry as decoders
        // are made, so it stays at `Limited` (as Chromium's GPU process).
        let default = if flag == RENDERER_FLAG { slop_sandbox::TokenLevel::Lockdown } else { slop_sandbox::TokenLevel::Limited };
        let level = slop_sandbox::TokenLevel::from_env(default);
        let inherit = [child_ends[0].as_raw_handle(), child_ends[1].as_raw_handle()];
        let (child, stderr) = slop_sandbox::spawn_sandboxed(&exe, &args, &inherit, level).map_err(|e| format!("spawn {flag} failed: {e}"))?;
        drop(child_ends);
        Ok((child, transport, Some(Box::new(stderr))))
    }
}

/// The child's side of the transport from its command line.
#[cfg(windows)]
pub fn adopt_windows_transport(args: &[String]) -> io::Result<Transport> {
    if let Some(v) = args.windows(2).find(|w| w[0] == IPC_HANDLES_FLAG).map(|w| w[1].as_str()) {
        let bad = || io::Error::new(io::ErrorKind::InvalidInput, "invalid --ipc-handles");
        let (tx, rx) = v.split_once(',').ok_or_else(bad)?;
        let tx: usize = tx.parse().map_err(|_| bad())?;
        let rx: usize = rx.parse().map_err(|_| bad())?;
        // SAFETY: the parent passed these two pipe ends in the handle list.
        return Ok(unsafe { Transport::from_inherited_handles(tx, rx) });
    }
    let pipe = args
        .windows(2)
        .find(|w| w[0] == IPC_PIPE_FLAG)
        .map(|w| w[1].as_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing --ipc-handles or --ipc-pipe"))?;
    Transport::connect_named_pipe(pipe)
}

/// Lock this child process down; if a layer that `policy` needs is
/// missing, exit instead of reading web content unsandboxed. Returns the
/// summary, with the self-test's result.
pub fn lockdown_or_exit(policy: slop_sandbox::SandboxPolicy, who: &str) -> String {
    let report = match slop_sandbox::lockdown(policy) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{who}: sandbox lockdown failed: {e}; exiting (SLOP_NO_SANDBOX=1 runs without the sandbox)");
            std::process::exit(SANDBOX_EXIT_CODE);
        }
    };
    if let Err(e) = report.check_required(policy) {
        eprintln!("{who}: sandbox incomplete: {e}; exiting (SLOP_NO_SANDBOX=1 runs without the sandbox)");
        std::process::exit(SANDBOX_EXIT_CODE);
    }
    let mut summary = report.summary();
    if !report.disabled {
        match sandbox_selftest() {
            (true, _) => summary.push_str(" selftest=ok"),
            (false, detail) => {
                eprintln!("{who}: {detail}");
                summary.push_str(&format!(" selftest=FAILED({detail})"));
            }
        }
    }
    summary
}

/// The exit code of a child that refused to run without its sandbox.
pub const SANDBOX_EXIT_CODE: i32 = 3;

/// Try what a compromised child would (read the user's files, write files,
/// open a socket, start a process, map executable memory); `true` when the
/// OS refused all of it.
pub fn sandbox_selftest() -> (bool, String) {
    #[cfg(any(target_os = "linux", windows))]
    {
        match slop_sandbox::verify_renderer_locked_down() {
            Ok(()) => (true, "every forbidden file, socket, process and exec-memory probe was refused".to_string()),
            Err(e) => (false, e),
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        (false, "no sandbox self-test on this platform".to_string())
    }
}

// ---------------------------------------------------------------------------
// Site Isolation (`SiteKey`, Site Lock, and ORB / CORB filtering)
// ---------------------------------------------------------------------------

/// Site Isolation boundary key: `(scheme, registrable eTLD+1 domain, optional port)`.
///
/// Ordinary hostnames are grouped by `(scheme, eTLD+1)` so subdomains of the
/// same site (`a.example.co.uk`, `b.example.co.uk`) share a site key, whereas
/// distinct sites (`example.com`, `bank.se`) or distinct schemes (`http` vs
/// `https`) get separate renderer processes. For loopback and IP literals
/// (`localhost`, `127.0.0.1`, `::1`), the effective port is included so local
/// multi-service setups and tests isolate cleanly per origin.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SiteKey {
    pub scheme: String,
    pub site: String,
    pub port: Option<u16>,
}

impl SiteKey {
    pub fn from_url(url: &Url) -> Option<Self> {
        let scheme = url.scheme().to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https") {
            return None;
        }
        let host = url.host()?.to_ascii_lowercase();
        let is_local_or_ip = host == "localhost"
            || host.ends_with(".localhost")
            || host.parse::<std::net::IpAddr>().is_ok()
            || (host.starts_with('[') && host.ends_with(']'));
        let site = if is_local_or_ip { host } else { slop_net::site(&host) };
        let port = if is_local_or_ip {
            Some(url.port_or_default().unwrap_or(if scheme == "https" { 443 } else { 80 }))
        } else {
            None
        };
        Some(Self { scheme, site, port })
    }

    pub fn from_origin_str(origin: &str) -> Option<Self> {
        let url = Url::parse(origin).ok()?;
        Self::from_url(&url)
    }

    pub fn origin_string(&self) -> String {
        match self.port {
            Some(p) => format!("{}://{}:{p}", self.scheme, self.site),
            None => format!("{}://{}", self.scheme, self.site),
        }
    }
}

/// Whether two URLs belong to different Site Isolation boundaries.
pub fn is_cross_site(a: &Url, b: &Url) -> bool {
    match (SiteKey::from_url(a), SiteKey::from_url(b)) {
        (Some(sa), Some(sb)) => sa != sb,
        _ => false,
    }
}

pub fn site_lock_allows_url(site_lock: Option<&SiteKey>, url: &Url) -> bool {
    match site_lock {
        None => true,
        Some(locked) => SiteKey::from_url(url).as_ref() == Some(locked),
    }
}

pub fn site_lock_allows_origin(site_lock: Option<&SiteKey>, origin: &str) -> bool {
    match site_lock {
        None => true,
        Some(locked) => SiteKey::from_origin_str(origin).as_ref() == Some(locked),
    }
}

fn sniff_json_start(s: &[u8]) -> bool {
    if s.is_empty() {
        return false;
    }
    if s[0] == b'{' || s[0] == b'[' {
        let rest = &s[1..];
        let next_pos = rest
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
        if let Some(p) = next_pos {
            let c = rest[p];
            if s[0] == b'{' && matches!(c, b'"' | b'}') {
                return true;
            }
            if s[0] == b'[' && matches!(c, b'{' | b'"' | b'[' | b']') {
                return true;
            }
        }
    }
    false
}

fn sniff_sensitive_body(body: &[u8]) -> bool {
    let prefix = &body[..body.len().min(1024)];
    let trimmed = prefix
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(prefix);
    let start = trimmed
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c))
        .unwrap_or(trimmed.len());
    let s = &trimmed[start..];
    if s.is_empty() {
        return false;
    }
    // Google & standard XSSI protection prefixes (`)]}'`, `while(1);`, `for(;;);`, `throw 1;`, `&&&START&&&`).
    if s.starts_with(b")]}'")
        || s.starts_with(b"&&&START&&&")
    {
        return true;
    }
    let lower: Vec<u8> = s.iter().take(24).map(u8::to_ascii_lowercase).collect();
    if lower.starts_with(b"<!doctype html")
        || lower.starts_with(b"<html")
        || lower.starts_with(b"<head")
        || lower.starts_with(b"<body")
        || lower.starts_with(b"<script")
        || lower.starts_with(b"<!--")
        || lower.starts_with(b"<?xml")
        || lower.starts_with(b"while(1);")
        || lower.starts_with(b"while (1);")
        || lower.starts_with(b"while(true);")
        || lower.starts_with(b"for(;;);")
        || lower.starts_with(b"for (;;);")
        || lower.starts_with(b"throw 1;")
    {
        return true;
    }
    // `/* ... */` comment followed by JSON (or XSSI prefix)
    if let Some(after_open) = s.strip_prefix(b"/*") {
        if let Some(close_pos) = after_open.windows(2).position(|w| w == b"*/") {
            let after_comment = &after_open[close_pos + 2..];
            let next_start = after_comment
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c))
                .unwrap_or(after_comment.len());
            let tail = &after_comment[next_start..];
            if tail.starts_with(b")]}'") || sniff_json_start(tail) {
                return true;
            }
        }
    }
    // Heuristic JSON object/array sniffing (e.g. `{"secret":...}` or `[{"id":1}]`).
    sniff_json_start(s)
}

/// Opaque Response Blocking (ORB / CORB) decision in the browser broker.
///
/// Prevents sensitive cross-site responses (`text/html`, JSON, XML, multipart,
/// `nosniff` `text/plain`, XSSI-prefixed payloads, or `Cross-Origin-Resource-Policy:
/// same-origin/same-site`) from ever entering a renderer process's address space
/// unless explicitly authorized by `Access-Control-Allow-Origin` (and
/// `Access-Control-Allow-Credentials: true` without wildcard `*` when
/// `credentials == true`) or `CORP: cross-origin`.
#[allow(dead_code)]
pub fn orb_should_block(site_lock: &SiteKey, resp_url: &Url, headers: &Headers, body_prefix: &[u8]) -> bool {
    orb_should_block_with_credentials(site_lock, resp_url, headers, body_prefix, false)
}

pub fn orb_should_block_with_credentials(
    site_lock: &SiteKey,
    resp_url: &Url,
    headers: &Headers,
    body_prefix: &[u8],
    credentials: bool,
) -> bool {
    let Some(resp_site) = SiteKey::from_url(resp_url) else {
        return false;
    };
    if &resp_site == site_lock {
        return false;
    }
    if let Some(corp) = headers.get("cross-origin-resource-policy") {
        let v = corp.trim().to_ascii_lowercase();
        if v == "same-origin" || v == "same-site" {
            return true;
        }
        if v == "cross-origin" {
            return false;
        }
    }
    if let Some(acao) = headers.get("access-control-allow-origin") {
        let v = acao.trim();
        if credentials {
            let acac = headers
                .get("access-control-allow-credentials")
                .is_some_and(|c| c.trim() == "true");
            if v != "*" && acac && SiteKey::from_origin_str(v).as_ref() == Some(site_lock) {
                return false;
            }
        } else if v == "*" || SiteKey::from_origin_str(v).as_ref() == Some(site_lock) {
            return false;
        }
    }
    let nosniff = headers
        .get("x-content-type-options")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("nosniff"));
    let mime = headers
        .get("content-type")
        .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();

    if mime == "text/html"
        || mime == "application/xhtml+xml"
        || mime == "application/json"
        || mime == "text/json"
        || mime.ends_with("+json")
        || mime == "text/xml"
        || mime == "application/xml"
        || (mime.ends_with("+xml") && mime != "image/svg+xml")
        || mime.starts_with("multipart/")
        || mime == "text/csv"
    {
        return true;
    }
    if mime == "text/plain" {
        return nosniff || sniff_sensitive_body(body_prefix);
    }
    if mime.is_empty() || mime == "application/octet-stream" {
        return sniff_sensitive_body(body_prefix);
    }
    false
}

/// Whether `headers` require body-prefix sniffing for ORB (used to decide
/// whether `NetStreamStart` should buffer the first 1024 bytes).
fn orb_needs_body_sniff(headers: &Headers) -> bool {
    let nosniff = headers
        .get("x-content-type-options")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("nosniff"));
    let mime = headers
        .get("content-type")
        .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    (mime == "text/plain" && !nosniff) || mime.is_empty() || mime == "application/octet-stream"
}

/// Strip forbidden or spoofed renderer-supplied headers at the browser broker boundary.
pub(crate) fn sanitize_renderer_headers(headers: &mut Headers, site_lock: Option<&SiteKey>) {
    let mut clean = Headers::new();
    for (k, v) in headers.iter() {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            continue;
        }
        let lower = k.trim().to_ascii_lowercase();
        let forbidden = matches!(
            lower.as_str(),
            "cookie"
                | "cookie2"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "upgrade"
                | "expect"
                | "te"
                | "trailer"
                | "dnt"
                | "via"
        ) || lower.starts_with("proxy-")
            || lower.starts_with("sec-");
        if forbidden {
            continue;
        }
        if lower == "origin" {
            if !site_lock_allows_origin(site_lock, v.trim()) {
                continue;
            }
        } else if lower == "referer" {
            let ok = Url::parse(v.trim())
                .ok()
                .is_some_and(|u| site_lock_allows_url(site_lock, &u));
            if !ok {
                continue;
            }
        }
        clean.push(k, v);
    }
    *headers = clean;
}

/// Fetch §2.2.2 CORS-safelisted request-header check (used by the broker to
/// decide whether a cross-site credentialed request requires a broker-side
/// `OPTIONS` CORS preflight).
fn is_cors_safelisted_request_header(name: &str, value: &str) -> bool {
    if value.len() > 128 {
        return false;
    }
    match name.trim().to_ascii_lowercase().as_str() {
        "accept" | "accept-language" | "content-language" | "last-event-id" | "range" => true,
        "content-type" => {
            let essence = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            matches!(
                essence.as_str(),
                "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
            )
        }
        _ => false,
    }
}

fn non_safelisted_request_headers(headers: &Headers) -> Vec<String> {
    let mut names: Vec<String> = headers
        .iter()
        .filter(|(k, v)| {
            let lower = k.trim().to_ascii_lowercase();
            lower != "origin"
                && lower != "referer"
                && lower != "user-agent"
                && !is_cors_safelisted_request_header(k, v)
        })
        .map(|(k, _)| k.trim().to_ascii_lowercase())
        .collect();
    names.sort();
    names.dedup();
    names
}

fn cors_response_allowed(
    headers: &Headers,
    origin: &str,
    site_lock: &SiteKey,
    exact_origin_known: bool,
    credentials: bool,
) -> bool {
    let Some(acao) = headers.get("access-control-allow-origin").map(str::trim) else {
        return false;
    };
    if credentials {
        if acao == "*" {
            return false;
        }
        let acac = headers
            .get("access-control-allow-credentials")
            .is_some_and(|c| c.trim() == "true");
        if !acac {
            return false;
        }
        if exact_origin_known {
            acao.eq_ignore_ascii_case(origin)
        } else {
            SiteKey::from_origin_str(acao).as_ref() == Some(site_lock)
        }
    } else {
        acao == "*"
            || acao.eq_ignore_ascii_case(origin)
            || (!exact_origin_known && SiteKey::from_origin_str(acao).as_ref() == Some(site_lock))
    }
}

#[allow(clippy::too_many_arguments)]
fn broker_cors_preflight(
    client: &Client,
    target: &Url,
    method: &str,
    unsafe_headers: &[String],
    origin: &str,
    origin_url: &Url,
    site_lock: &SiteKey,
    exact_origin_known: bool,
    credentials: bool,
) -> bool {
    let mut preflight = Request::new("OPTIONS", target)
        .with_header("Origin", origin)
        .with_header("Access-Control-Request-Method", method);
    if !unsafe_headers.is_empty() {
        preflight = preflight.with_header("Access-Control-Request-Headers", &unsafe_headers.join(","));
    }
    let mut opts = RequestOptions::default();
    opts.credentials = false;
    opts.navigation = false;
    opts.destination = Destination::Fetch;
    opts.initiator = Some(origin_url.clone());
    opts.timeout = Some(Duration::from_secs(10));
    let Ok(answer) = client.request(&preflight.with_options(opts)) else {
        return false;
    };
    if !(200..300).contains(&answer.status) {
        return false;
    }
    if !cors_response_allowed(&answer.headers, origin, site_lock, exact_origin_known, credentials) {
        return false;
    }
    let listed = |hdr: &str| -> Vec<String> {
        answer
            .headers
            .get(hdr)
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let simple_method = matches!(method.to_ascii_uppercase().as_str(), "GET" | "HEAD" | "POST");
    let allowed_methods = listed("access-control-allow-methods");
    if !simple_method
        && !allowed_methods
            .iter()
            .any(|m| (!credentials && m == "*") || m.eq_ignore_ascii_case(method))
    {
        return false;
    }
    let allowed_headers = listed("access-control-allow-headers");
    for h in unsafe_headers {
        let ok = allowed_headers
            .iter()
            .any(|a| (!credentials && a == "*" && h != "authorization") || a == h);
        if !ok {
            return false;
        }
    }
    true
}

/// Returns `true` if a `BrowserToRenderer::Key` event is a real user paste
/// shortcut (`Ctrl+V`, `Shift+Insert`, or `Meta+V`).
fn is_paste_shortcut(key: &str, modifiers: u8) -> bool {
    let ctrl = (modifiers & 1) != 0;
    let shift = (modifiers & 2) != 0;
    let alt = (modifiers & 4) != 0;
    let meta = (modifiers & 8) != 0;
    ((ctrl || meta) && !alt && key.eq_ignore_ascii_case("v"))
        || (shift && !ctrl && !alt && key.eq_ignore_ascii_case("Insert"))
}

/// Whether multi-process + OS-sandboxed renderer mode is active.
///
/// Enabled by default on Linux and Windows (Steg 4 M4.4). Pass
/// `--single-process` or set `SLOP_NO_MULTIPROC=1` to force single-process mode.
pub fn is_multiprocess_enabled(args: &[String]) -> bool {
    if std::env::var_os("SLOP_NO_MULTIPROC").is_some_and(|v| !v.is_empty() && v != "0") {
        return false;
    }
    if args.iter().any(|a| a == "--single-process") {
        return false;
    }
    if args.iter().any(|a| a == "--multiprocess") {
        return true;
    }
    if std::env::var_os("SLOP_MULTIPROC").is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    cfg!(any(target_os = "linux", target_os = "windows"))
}

/// Strip `--multiprocess` and `--single-process` from CLI arguments before dispatch.
pub fn strip_multiprocess_flag(args: Vec<String>) -> Vec<String> {
    args.into_iter().filter(|a| a != "--multiprocess" && a != "--single-process").collect()
}

// ---------------------------------------------------------------------------
// Wire conversions between `slop_net` and `slop_ipc`
// ---------------------------------------------------------------------------

fn encode_cache_mode(m: CacheMode) -> u8 {
    match m {
        CacheMode::Default => 0,
        CacheMode::Revalidate => 1,
        CacheMode::Reload => 2,
        CacheMode::NoStore => 3,
    }
}

fn decode_cache_mode(b: u8) -> CacheMode {
    match b {
        1 => CacheMode::Revalidate,
        2 => CacheMode::Reload,
        3 => CacheMode::NoStore,
        _ => CacheMode::Default,
    }
}

fn encode_redirect_mode(m: RedirectMode) -> u8 {
    match m {
        RedirectMode::Follow => 0,
        RedirectMode::Manual => 1,
        RedirectMode::Error => 2,
    }
}

fn decode_redirect_mode(b: u8) -> RedirectMode {
    match b {
        1 => RedirectMode::Manual,
        2 => RedirectMode::Error,
        _ => RedirectMode::Follow,
    }
}

fn encode_priority(p: Priority) -> u8 {
    match p {
        Priority::High => 0,
        Priority::Normal => 1,
        Priority::Low => 2,
    }
}

fn decode_priority(b: u8) -> Priority {
    match b {
        0 => Priority::High,
        2 => Priority::Low,
        _ => Priority::Normal,
    }
}

fn encode_destination(d: Destination) -> u8 {
    match d {
        Destination::Unknown => 0,
        Destination::Frame => 1,
        Destination::Script => 2,
        Destination::Style => 3,
        Destination::Image => 4,
        Destination::Font => 5,
        Destination::Media => 6,
        Destination::Fetch => 7,
    }
}

fn decode_destination(b: u8) -> Destination {
    match b {
        1 => Destination::Frame,
        2 => Destination::Script,
        3 => Destination::Style,
        4 => Destination::Image,
        5 => Destination::Font,
        6 => Destination::Media,
        7 => Destination::Fetch,
        _ => Destination::Unknown,
    }
}

fn to_ipc_request(req: &Request) -> IpcNetRequest {
    IpcNetRequest {
        method: req.method.clone(),
        url: req.url.to_string(),
        headers: req.headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        body: req.body.clone(),
        cache_mode: encode_cache_mode(req.options.cache),
        redirect_mode: encode_redirect_mode(req.options.redirect),
        referrer: req.options.referrer.as_ref().map(ToString::to_string),
        referrer_policy: req.options.referrer_policy.to_u8(),
        credentials: req.options.credentials,
        timeout_ms: req.options.timeout.map(|d| d.as_millis() as u64),
        priority: encode_priority(req.options.priority),
        initiator: req.options.initiator.as_ref().map(ToString::to_string),
        navigation: req.options.navigation,
        destination: encode_destination(req.options.destination),
    }
}

fn from_ipc_request(req: IpcNetRequest) -> Result<Request, IpcNetError> {
    let url = Url::parse(&req.url).map_err(|e| IpcNetError::BadUrl(e.to_string()))?;
    // Enforce scheme isolation at the browser broker boundary: an out-of-process
    // web renderer may never read local `file:` URLs from the host filesystem.
    if !matches!(url.scheme(), "http" | "https" | "data") {
        return Err(IpcNetError::UnsupportedScheme(url.scheme().to_string()));
    }
    let mut headers = Headers::new();
    for (k, v) in req.headers {
        headers.push(&k, &v);
    }
    let options = RequestOptions {
        cache: decode_cache_mode(req.cache_mode),
        redirect: decode_redirect_mode(req.redirect_mode),
        referrer: req.referrer.and_then(|u| Url::parse(&u).ok()),
        referrer_policy: slop_net::ReferrerPolicy::from_u8(req.referrer_policy),
        credentials: req.credentials,
        timeout: req.timeout_ms.map(Duration::from_millis),
        priority: decode_priority(req.priority),
        initiator: req.initiator.and_then(|u| Url::parse(&u).ok()),
        navigation: req.navigation,
        destination: decode_destination(req.destination),
    };
    Ok(Request { method: req.method, url, headers, body: req.body, options })
}

fn to_ipc_response(resp: Response) -> IpcNetResponse {
    IpcNetResponse {
        url: resp.url.to_string(),
        status: resp.status,
        reason: resp.reason,
        headers: resp.headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        body: resp.body,
    }
}

fn from_ipc_response(resp: IpcNetResponse) -> Result<Response, NetError> {
    let url = Url::parse(&resp.url).map_err(NetError::BadUrl)?;
    let mut headers = Headers::new();
    for (k, v) in resp.headers {
        headers.push(&k, &v);
    }
    Ok(Response { url, status: resp.status, reason: resp.reason, headers, body: resp.body })
}

fn to_ipc_error(err: NetError) -> IpcNetError {
    match err {
        NetError::Io(e) => IpcNetError::Io(e.to_string()),
        NetError::Tls(s) => IpcNetError::Tls(s),
        NetError::Protocol(s) => IpcNetError::Protocol(s),
        NetError::UnsupportedScheme(s) => IpcNetError::UnsupportedScheme(s),
        NetError::NoTlsBackend => IpcNetError::NoTlsBackend,
        NetError::TooManyRedirects => IpcNetError::TooManyRedirects,
        NetError::BadUrl(e) => IpcNetError::BadUrl(e.to_string()),
        NetError::Blocked => IpcNetError::Blocked,
        e @ NetError::MixedContent(_) => IpcNetError::Protocol(e.to_string()),
    }
}

fn from_ipc_error(err: IpcNetError) -> NetError {
    match err {
        IpcNetError::Io(s) => NetError::Io(io::Error::other(s)),
        IpcNetError::Tls(s) => NetError::Tls(s),
        IpcNetError::Protocol(s) => NetError::Protocol(s),
        IpcNetError::UnsupportedScheme(s) => NetError::UnsupportedScheme(s),
        IpcNetError::NoTlsBackend => NetError::NoTlsBackend,
        IpcNetError::TooManyRedirects => NetError::TooManyRedirects,
        IpcNetError::BadUrl(s) => NetError::Protocol(format!("bad URL: {s}")),
        IpcNetError::Blocked => NetError::Blocked,
    }
}

// ---------------------------------------------------------------------------
// Renderer-side IPC brokers (Network, Cookies, Storage, Clipboard)
// ---------------------------------------------------------------------------

struct IpcNetworkBroker {
    tx: IpcSender,
}

impl IpcNetworkBroker {
    fn new(tx: IpcSender) -> Self {
        Self { tx }
    }

    fn rpc(&self, req: &BrokerRequest) -> Result<BrokerResponse, IpcError> {
        let raw = self.tx.call(tags::BROKER_RPC, &req.to_bytes())?;
        Ok(BrokerResponse::from_bytes(&raw)?)
    }
}

impl NetworkBroker for IpcNetworkBroker {
    fn request(&self, request: &Request) -> Result<Response, NetError> {
        let req = BrokerRequest::NetFetch(to_ipc_request(request));
        match self.rpc(&req) {
            Ok(BrokerResponse::NetFetch(Ok(resp))) => from_ipc_response(resp),
            Ok(BrokerResponse::NetFetch(Err(err))) => Err(from_ipc_error(err)),
            Ok(_) => Err(NetError::Protocol("unexpected broker response".into())),
            Err(e) => Err(NetError::Io(io::Error::other(e.to_string()))),
        }
    }

    fn request_streaming(&self, request: &Request) -> Result<StreamingResponse, NetError> {
        let req = BrokerRequest::NetStreamStart(to_ipc_request(request));
        match self.rpc(&req) {
            Ok(BrokerResponse::NetStreamStart(Ok(head))) => {
                let url = Url::parse(&head.url).map_err(NetError::BadUrl)?;
                let mut headers = Headers::new();
                for (k, v) in head.headers {
                    headers.push(&k, &v);
                }
                let close_tx = self.tx.clone();
                let sid = head.stream_id;
                let shutdown: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    let _ = close_tx.call(tags::BROKER_RPC, &BrokerRequest::NetStreamClose { stream_id: sid }.to_bytes());
                });
                let reader = Box::new(IpcStreamReader { tx: self.tx.clone(), stream_id: head.stream_id, buf: Vec::new(), pos: 0, eof: false });
                Ok(StreamingResponse::from_reader(url, head.status, head.reason, headers, reader, Some(shutdown)))
            }
            Ok(BrokerResponse::NetStreamStart(Err(err))) => Err(from_ipc_error(err)),
            Ok(_) => Err(NetError::Protocol("unexpected broker stream response".into())),
            Err(e) => Err(NetError::Io(io::Error::other(e.to_string()))),
        }
    }

    fn cookies_for(&self, url: &Url) -> String {
        match self.rpc(&BrokerRequest::CookieGet { url: url.to_string() }) {
            Ok(BrokerResponse::CookieValue(s)) => s,
            _ => String::new(),
        }
    }

    fn set_cookie(&self, url: &Url, cookie: &str) {
        let _ = self.rpc(&BrokerRequest::CookieSet { url: url.to_string(), header: cookie.to_string() });
    }

    fn websocket(&self, url: &Url, protocols: &[String], origin: &str) -> Result<WebSocket, NetError> {
        let req = BrokerRequest::WsOpen { url: url.to_string(), protocols: protocols.to_vec(), origin: origin.to_string() };
        let (socket_id, protocol) = match self.rpc(&req) {
            Ok(BrokerResponse::WsOpened(Ok(opened))) => opened,
            Ok(BrokerResponse::WsOpened(Err(err))) => return Err(from_ipc_error(err)),
            Ok(_) => return Err(NetError::Protocol("unexpected broker WebSocket response".into())),
            Err(e) => return Err(NetError::Io(io::Error::other(e.to_string()))),
        };
        // A thread of its own waits on the broker for what arrives, so that
        // the socket's owner can send in between (and idle sockets cost one
        // round trip a second, not a hundred).
        let (events_tx, events) = mpsc::channel();
        let tx = self.tx.clone();
        let reader = std::thread::Builder::new().name("ipc-websocket".into()).spawn(move || {
            loop {
                let req = BrokerRequest::WsPoll { socket_id, wait_ms: WS_LONG_POLL_MS };
                let reply = tx.call(tags::BROKER_RPC, &req.to_bytes()).map_err(|e| e.to_string()).and_then(|raw| BrokerResponse::from_bytes(&raw).map_err(|e| e.to_string()));
                match reply {
                    Ok(BrokerResponse::WsEvents(list)) => {
                        let end = list.iter().any(|e| matches!(e, IpcWsEvent::Closed { .. }));
                        for event in list {
                            if events_tx.send(Ok(event)).is_err() {
                                return;
                            }
                        }
                        if end {
                            return;
                        }
                    }
                    Ok(_) => return drop(events_tx.send(Err("unexpected broker WebSocket poll reply".to_string()))),
                    Err(e) => return drop(events_tx.send(Err(e))),
                }
            }
        });
        let socket = IpcWebSocket { tx: self.tx.clone(), socket_id, events, done: false };
        if reader.is_err() {
            // `socket` lets the broker's end go as it drops.
            drop(socket);
            return Err(NetError::Io(io::Error::other("could not start the WebSocket's thread")));
        }
        Ok(WebSocket::remote(Box::new(socket), protocol))
    }
}

/// How long a renderer's `WsPoll` waits on the broker for something to arrive.
const WS_LONG_POLL_MS: u32 = 1000;

/// The renderer's end of a WebSocket the browser process holds.
struct IpcWebSocket {
    tx: IpcSender,
    socket_id: u64,
    /// What the broker has passed on (from the long-poll thread).
    events: mpsc::Receiver<Result<IpcWsEvent, String>>,
    /// The connection is over.
    done: bool,
}

impl IpcWebSocket {
    fn call(&self, req: &BrokerRequest) -> Result<(), NetError> {
        let raw = self.tx.call(tags::BROKER_RPC, &req.to_bytes()).map_err(|e| NetError::Io(io::Error::other(e.to_string())))?;
        match BrokerResponse::from_bytes(&raw) {
            Ok(BrokerResponse::Bool(true)) => Ok(()),
            Ok(_) => Err(NetError::Protocol("the WebSocket is closed".into())),
            Err(e) => Err(NetError::Protocol(e.to_string())),
        }
    }
}

impl RemoteWebSocket for IpcWebSocket {
    fn send_text(&mut self, text: &str) -> Result<(), NetError> {
        self.call(&BrokerRequest::WsSend { socket_id: self.socket_id, binary: false, data: text.as_bytes().to_vec() })
    }

    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), NetError> {
        self.call(&BrokerRequest::WsSend { socket_id: self.socket_id, binary: true, data: bytes.to_vec() })
    }

    fn close(&mut self, code: Option<u16>, reason: &str) -> Result<(), NetError> {
        self.call(&BrokerRequest::WsClose { socket_id: self.socket_id, code, reason: reason.to_string() })
    }

    fn poll(&mut self) -> Result<Option<WebSocketMessage>, NetError> {
        if self.done {
            return Err(NetError::Protocol("the connection closed".into()));
        }
        let event = match self.events.recv_timeout(Duration::from_millis(10)) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the connection closed".to_string()),
        };
        match event {
            Ok(IpcWsEvent::Text(text)) => Ok(Some(WebSocketMessage::Text(text))),
            Ok(IpcWsEvent::Binary(bytes)) => Ok(Some(WebSocketMessage::Binary(bytes))),
            Ok(IpcWsEvent::Closed { code, reason, clean: true }) => {
                self.done = true;
                Ok(Some(WebSocketMessage::Close((code != 1005).then_some(code), reason)))
            }
            Ok(IpcWsEvent::Closed { clean: false, .. }) => {
                self.done = true;
                Err(NetError::Protocol("the connection closed".into()))
            }
            Err(e) => {
                self.done = true;
                Err(NetError::Protocol(e))
            }
        }
    }
}

impl Drop for IpcWebSocket {
    fn drop(&mut self) {
        if !self.tx.is_closed() {
            let _ = self.tx.call(tags::BROKER_RPC, &BrokerRequest::WsDrop { socket_id: self.socket_id }.to_bytes());
        }
    }
}

struct IpcStreamReader {
    tx: IpcSender,
    stream_id: u64,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl Read for IpcStreamReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        // The stream producer pushes `StreamEvent::Head` (or the previous
        // `Chunk`) immediately before calling `read`, so waking the script
        // thread here delivers headers/chunks without waiting on the 30 ms poll.
        notify_script_wake();
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos < self.buf.len() {
            let n = (self.buf.len() - self.pos).min(out.len());
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        if self.eof {
            return Ok(0);
        }
        let max_bytes = out.len().clamp(4096, 256 * 1024) as u32;
        let req = BrokerRequest::NetStreamRead { stream_id: self.stream_id, max_bytes };
        let raw = self.tx.call(tags::BROKER_RPC, &req.to_bytes()).map_err(|e| io::Error::other(e.to_string()))?;
        let resp = BrokerResponse::from_bytes(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        match resp {
            BrokerResponse::NetStreamChunk(Ok(chunk)) => {
                if chunk.is_empty() {
                    self.eof = true;
                    return Ok(0);
                }
                let n = chunk.len().min(out.len());
                out[..n].copy_from_slice(&chunk[..n]);
                if n < chunk.len() {
                    self.buf = chunk;
                    self.pos = n;
                } else {
                    self.buf.clear();
                    self.pos = 0;
                }
                Ok(n)
            }
            BrokerResponse::NetStreamChunk(Err(e)) => Err(io::Error::other(e)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected stream chunk reply")),
        }
    }
}

impl Drop for IpcStreamReader {
    fn drop(&mut self) {
        // The stream producer pushes `StreamEvent::End` / `Error` right before
        // dropping the response; wake the script thread immediately.
        notify_script_wake();
        if !self.eof && !self.tx.is_closed() {
            let _ = self.tx.call(tags::BROKER_RPC, &BrokerRequest::NetStreamClose { stream_id: self.stream_id }.to_bytes());
        }
    }
}

struct IpcStorageBroker {
    tx: IpcSender,
}

impl IpcStorageBroker {
    fn rpc(&self, req: &BrokerRequest) -> Option<BrokerResponse> {
        let raw = self.tx.call(tags::BROKER_RPC, &req.to_bytes()).ok()?;
        BrokerResponse::from_bytes(&raw).ok()
    }
}

impl script::StorageBroker for IpcStorageBroker {
    fn local_storage_get_all(&self, origin: &str) -> Vec<(String, String)> {
        match self.rpc(&BrokerRequest::LocalStorageGetAll { origin: origin.to_string() }) {
            Some(BrokerResponse::LocalStorageEntries(v)) => v,
            _ => Vec::new(),
        }
    }

    fn local_storage_set(&self, origin: &str, key: &str, value: &str) {
        let _ = self.rpc(&BrokerRequest::LocalStorageSet {
            origin: origin.to_string(),
            key: key.to_string(),
            value: value.to_string(),
        });
    }

    fn local_storage_remove(&self, origin: &str, key: &str) {
        let _ = self.rpc(&BrokerRequest::LocalStorageRemove { origin: origin.to_string(), key: key.to_string() });
    }

    fn local_storage_clear(&self, origin: &str) {
        let _ = self.rpc(&BrokerRequest::LocalStorageClear { origin: origin.to_string() });
    }

    fn idb_get(&self, origin: &str, name: &str, have: u64) -> Option<(u64, Vec<crate::idb_store::Part>)> {
        match self.rpc(&BrokerRequest::IndexedDbGet { origin: origin.to_string(), name: name.to_string(), have }) {
            Some(BrokerResponse::IndexedDbValue(v)) => v,
            _ => None,
        }
    }

    fn idb_commit(&self, origin: &str, name: &str, base: u64, part: crate::idb_store::Part, snapshot: bool, version: u64) -> Option<u64> {
        let (json, buffers) = part;
        match self.rpc(&BrokerRequest::IndexedDbPut { origin: origin.to_string(), name: name.to_string(), json, buffers, base, snapshot, version }) {
            Some(BrokerResponse::IndexedDbValue(Some((generation, _)))) => Some(generation),
            _ => None,
        }
    }

    fn idb_delete(&self, origin: &str, name: &str) {
        let _ = self.rpc(&BrokerRequest::IndexedDbDelete { origin: origin.to_string(), name: name.to_string() });
    }

    fn idb_list(&self, origin: &str) -> Vec<(String, u64)> {
        match self.rpc(&BrokerRequest::IndexedDbList { origin: origin.to_string() }) {
            Some(BrokerResponse::IndexedDbNames(v)) => v,
            _ => Vec::new(),
        }
    }

    fn clipboard_read(&self) -> Option<String> {
        match self.rpc(&BrokerRequest::ClipboardRead) {
            Some(BrokerResponse::ClipboardText(v)) => v,
            _ => None,
        }
    }

    fn clipboard_write(&self, text: &str) -> bool {
        matches!(self.rpc(&BrokerRequest::ClipboardWrite { text: text.to_string() }), Some(BrokerResponse::Bool(true)))
    }

    fn webauthn_is_uvpaa(&self) -> bool {
        matches!(self.rpc(&BrokerRequest::WebAuthnIsUvpaa), Some(BrokerResponse::Bool(true)))
    }

    fn webauthn_create(
        &self,
        req: crate::webauthn::MakeCredentialRequest,
    ) -> Result<crate::webauthn::MakeCredentialResponse, crate::webauthn::WebAuthnError> {
        let ipc_req = IpcWebAuthnMakeRequest {
            rp_id: req.rp_id,
            rp_name: req.rp_name,
            user_id: req.user_id,
            user_name: req.user_name,
            user_display_name: req.user_display_name,
            challenge: req.challenge,
            pub_key_cred_params: req.pub_key_cred_params,
            exclude_credentials: req
                .exclude_credentials
                .into_iter()
                .map(|c| IpcWebAuthnCredentialDescriptor { id: c.id, transports: c.transports })
                .collect(),
            timeout_ms: req.timeout_ms,
            user_verification: encode_webauthn_uv(req.user_verification),
            resident_key: encode_webauthn_rk(req.resident_key),
            attestation: encode_webauthn_att(req.attestation),
            cross_origin: req.cross_origin,
        };
        match self.rpc(&BrokerRequest::WebAuthnCreate(ipc_req)) {
            Some(BrokerResponse::WebAuthnCreated(Ok(resp))) => Ok(crate::webauthn::MakeCredentialResponse {
                credential_id: resp.credential_id,
                client_data_json: resp.client_data_json,
                attestation_object: resp.attestation_object,
                transports: resp.transports,
            }),
            Some(BrokerResponse::WebAuthnCreated(Err(e))) => Err(decode_webauthn_err(e)),
            _ => Err(crate::webauthn::WebAuthnError::unknown("WebAuthn broker IPC failed")),
        }
    }

    fn webauthn_get(
        &self,
        req: crate::webauthn::GetAssertionRequest,
    ) -> Result<crate::webauthn::GetAssertionResponse, crate::webauthn::WebAuthnError> {
        let ipc_req = IpcWebAuthnGetRequest {
            rp_id: req.rp_id,
            challenge: req.challenge,
            allow_credentials: req
                .allow_credentials
                .into_iter()
                .map(|c| IpcWebAuthnCredentialDescriptor { id: c.id, transports: c.transports })
                .collect(),
            timeout_ms: req.timeout_ms,
            user_verification: encode_webauthn_uv(req.user_verification),
            cross_origin: req.cross_origin,
        };
        match self.rpc(&BrokerRequest::WebAuthnGet(ipc_req)) {
            Some(BrokerResponse::WebAuthnAssertion(Ok(resp))) => Ok(crate::webauthn::GetAssertionResponse {
                credential_id: resp.credential_id,
                client_data_json: resp.client_data_json,
                authenticator_data: resp.authenticator_data,
                signature: resp.signature,
                user_handle: resp.user_handle,
            }),
            Some(BrokerResponse::WebAuthnAssertion(Err(e))) => Err(decode_webauthn_err(e)),
            _ => Err(crate::webauthn::WebAuthnError::unknown("WebAuthn broker IPC failed")),
        }
    }

    fn broadcast_post(&self, channel: &str, json: &str, buffers: Vec<Vec<u8>>) {
        let _ = self.rpc(&BrokerRequest::BroadcastPost {
            channel: channel.to_string(),
            json: json.to_string(),
            buffers,
        });
    }

    fn window_open(&self, url: &str, target: &str, noopener: bool, noreferrer: bool) -> Option<u64> {
        match self.rpc(&BrokerRequest::WindowOpen {
            url: url.to_string(),
            target: target.to_string(),
            noopener,
            noreferrer,
        }) {
            Some(BrokerResponse::WindowOpened(Ok(id))) => Some(id),
            _ => None,
        }
    }

    fn window_post_message(&self, target_window_id: u64, target_origin: &str, json: &str, buffers: Vec<Vec<u8>>) {
        let _ = self.rpc(&BrokerRequest::WindowPostMessage {
            target_window_id,
            target_origin: target_origin.to_string(),
            json: json.to_string(),
            buffers,
        });
    }

    fn window_close(&self, window_id: u64) {
        let _ = self.rpc(&BrokerRequest::WindowClose { window_id });
    }

    fn window_focus(&self, window_id: u64) {
        let _ = self.rpc(&BrokerRequest::WindowFocus { window_id });
    }
}

fn encode_webauthn_uv(v: crate::webauthn::UserVerification) -> u8 {
    match v {
        crate::webauthn::UserVerification::Required => 0,
        crate::webauthn::UserVerification::Preferred => 1,
        crate::webauthn::UserVerification::Discouraged => 2,
    }
}

fn decode_webauthn_uv(v: u8) -> crate::webauthn::UserVerification {
    match v {
        0 => crate::webauthn::UserVerification::Required,
        2 => crate::webauthn::UserVerification::Discouraged,
        _ => crate::webauthn::UserVerification::Preferred,
    }
}

fn encode_webauthn_rk(v: crate::webauthn::ResidentKey) -> u8 {
    match v {
        crate::webauthn::ResidentKey::Required => 0,
        crate::webauthn::ResidentKey::Preferred => 1,
        crate::webauthn::ResidentKey::Discouraged => 2,
    }
}

fn decode_webauthn_rk(v: u8) -> crate::webauthn::ResidentKey {
    match v {
        0 => crate::webauthn::ResidentKey::Required,
        1 => crate::webauthn::ResidentKey::Preferred,
        _ => crate::webauthn::ResidentKey::Discouraged,
    }
}

fn encode_webauthn_att(v: crate::webauthn::AttestationPref) -> u8 {
    match v {
        crate::webauthn::AttestationPref::None => 0,
        crate::webauthn::AttestationPref::Indirect => 1,
        crate::webauthn::AttestationPref::Direct => 2,
        crate::webauthn::AttestationPref::Enterprise => 3,
    }
}

fn decode_webauthn_att(v: u8) -> crate::webauthn::AttestationPref {
    match v {
        1 => crate::webauthn::AttestationPref::Indirect,
        2 => crate::webauthn::AttestationPref::Direct,
        3 => crate::webauthn::AttestationPref::Enterprise,
        _ => crate::webauthn::AttestationPref::None,
    }
}

fn encode_webauthn_err(e: crate::webauthn::WebAuthnError) -> IpcWebAuthnError {
    IpcWebAuthnError {
        name: e.dom_name().to_string(),
        message: e.message,
    }
}

fn decode_webauthn_err(e: IpcWebAuthnError) -> crate::webauthn::WebAuthnError {
    let kind = match e.name.as_str() {
        "SecurityError" => crate::webauthn::WebAuthnErrorKind::SecurityError,
        "NotAllowedError" => crate::webauthn::WebAuthnErrorKind::NotAllowedError,
        "InvalidStateError" => crate::webauthn::WebAuthnErrorKind::InvalidStateError,
        "NotSupportedError" => crate::webauthn::WebAuthnErrorKind::NotSupportedError,
        "ConstraintError" => crate::webauthn::WebAuthnErrorKind::ConstraintError,
        "AbortError" => crate::webauthn::WebAuthnErrorKind::AbortError,
        "TypeError" => crate::webauthn::WebAuthnErrorKind::TypeError,
        _ => crate::webauthn::WebAuthnErrorKind::UnknownError,
    };
    crate::webauthn::WebAuthnError::new(kind, e.message)
}

struct IpcAudioBroker {
    tx: IpcSender,
}

impl IpcAudioBroker {
    fn rpc(&self, req: &BrokerRequest) -> Result<BrokerResponse, String> {
        let raw = self.tx.call(tags::BROKER_RPC, &req.to_bytes()).map_err(|e| format!("{e}"))?;
        BrokerResponse::from_bytes(&raw).map_err(|e| format!("{e}"))
    }
}

impl crate::audio::AudioBroker for IpcAudioBroker {
    fn open(&self, preferred_rate: u32, channels: u16) -> Result<(u64, u32, u16), String> {
        match self.rpc(&BrokerRequest::AudioOpen { rate: preferred_rate, channels })? {
            BrokerResponse::AudioOpened(res) => res,
            _ => Err("unexpected broker response".into()),
        }
    }

    fn write(&self, stream_id: u64, samples: &[f32]) -> Result<(u64, u64), String> {
        let mut pcm_f32_le = Vec::with_capacity(samples.len() * 4);
        for &s in samples {
            pcm_f32_le.extend_from_slice(&s.to_le_bytes());
        }
        match self.rpc(&BrokerRequest::AudioWrite { stream_id, pcm_f32_le })? {
            BrokerResponse::AudioWritten(res) => res,
            _ => Err("unexpected broker response".into()),
        }
    }

    fn set_playing(&self, stream_id: u64, playing: bool) {
        let _ = self.rpc(&BrokerRequest::AudioSetPlaying { stream_id, playing });
    }

    fn flush(&self, stream_id: u64) {
        let _ = self.rpc(&BrokerRequest::AudioFlush { stream_id });
    }

    fn close(&self, stream_id: u64) {
        if !self.tx.is_closed() {
            let _ = self.rpc(&BrokerRequest::AudioClose { stream_id });
        }
    }
}

// ---------------------------------------------------------------------------
// Renderer child process entry point & runtime
// ---------------------------------------------------------------------------

/// Entry point for `slopbrowse --renderer-process --ipc-fd <fd>`.
/// Opt out of Windows 11 Efficiency Mode / EcoQoS background throttling and
/// timer-resolution throttling so visible or media-playing renderers (which
/// have no HWND of their own) are not pinned to E-cores or forced onto the
/// 15.625 ms default OS timer tick.
#[cfg(windows)]
pub(crate) fn disable_windows_power_throttling() {
    #[repr(C)]
    struct ProcessPowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }
    const PROCESS_POWER_THROTTLING: u32 = 4;
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const PROCESS_POWER_THROTTLING_EXECUTION_SPEED: u32 = 0x1;
    const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x4;
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn SetProcessInformation(
            process: *mut std::ffi::c_void,
            info_class: u32,
            info: *const std::ffi::c_void,
            info_size: u32,
        ) -> i32;
    }
    let proc = unsafe { GetCurrentProcess() };
    let full = ProcessPowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        state_mask: 0,
    };
    let ok = unsafe {
        SetProcessInformation(
            proc,
            PROCESS_POWER_THROTTLING,
            (&raw const full).cast(),
            std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
        )
    };
    // Fall back to execution-speed only on older Windows 10 builds that do not
    // recognize `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`.
    if ok == 0 {
        let fallback = ProcessPowerThrottlingState {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            state_mask: 0,
        };
        unsafe {
            let _ = SetProcessInformation(
                proc,
                PROCESS_POWER_THROTTLING,
                (&raw const fallback).cast(),
                std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
            );
        }
    }
}

/// Requests 1 ms OS timer resolution on Windows so `recv_timeout`, `rAF`,
/// `setTimeout`, and background fetch/frame polling do not quantize to the
/// 15.625 ms default clock tick. Released automatically on drop (and on exit).
#[cfg(windows)]
pub(crate) struct WinTimerResolutionGuard {
    active: bool,
}

#[cfg(windows)]
impl WinTimerResolutionGuard {
    pub(crate) fn enable_1ms() -> Self {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(u_period: u32) -> u32;
        }
        const TIMERR_NOERROR: u32 = 0;
        let active = unsafe { timeBeginPeriod(1) == TIMERR_NOERROR };
        Self { active }
    }
}

#[cfg(windows)]
impl Drop for WinTimerResolutionGuard {
    fn drop(&mut self) {
        if self.active {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeEndPeriod(u_period: u32) -> u32;
            }
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

pub fn run_renderer_cli(args: &[String]) -> ! {
    #[cfg(windows)]
    disable_windows_power_throttling();
    #[cfg(windows)]
    let _timer_guard = WinTimerResolutionGuard::enable_1ms();
    let transport = match adopt_renderer_transport(args) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("slopbrowse-renderer: failed to open IPC transport: {e}");
            std::process::exit(2);
        }
    };
    // Index system font directories and preload core generic faces into RAM
    // BEFORE activating the OS sandbox (which blocks direct filesystem opens).
    let renderer_settings = crate::settings::Settings::load();
    slop_css::media::set_prefers_dark(crate::theme::Theme::for_mode(renderer_settings.theme).is_dark);
    slop_css::media::set_prefers_reduced_motion(crate::theme::system_prefers_reduced_motion());
    slop_css::media::set_scripting(std::env::var_os("SLOP_NO_JS").is_none());
    crate::media::set_autoplay_policy(renderer_settings.autoplay);
    crate::usercss::set_hide_cookie_banners(renderer_settings.hide_cookie_banners);
    crate::usercss::set_smart_dark_mode(renderer_settings.smart_dark_mode);
    crate::usercss::load();
    FontLibrary::new().preload_for_sandbox();
    crate::script::preload_time_zone();
    // On Windows, `SandboxPolicy::Renderer` enables `DisallowWin32kSystemCalls`,
    // ACG (`ProcessDynamicCodePolicy`), and a restricted low-integrity Lockdown
    // token. OpenGL/WGL ICD drivers (e.g. NVIDIA `nvoglv64.dll` / `NVOGLDC`)
    // crash with `0xC0000005` when creating or using WGL contexts under those
    // mitigations, and WGL textures are not shared across processes on Windows
    // anyway (`PlatformContext::is_shared() == false`). Keep hardware GPU
    // compositing in the unsandboxed browser process and use the fast CPU
    // rasterizer inside sandboxed Windows renderers unless explicitly opted in.
    #[cfg(windows)]
    {
        let sandbox_off = std::env::var_os("SLOP_NO_SANDBOX").is_some_and(|v| !v.is_empty() && v != "0");
        let allow_wgl = std::env::var_os("SLOP_ALLOW_SANDBOXED_WGL").is_some_and(|v| !v.is_empty() && v != "0");
        if !sandbox_off && !allow_wgl {
            slop_gpu::GpuRenderer::disable_in_process();
        } else if !slop_gpu::GpuRenderer::disabled_by_env() {
            match slop_gpu::WebGlContext::new(1, 1, slop_gpu::WebGlContextAttrs::default()) {
                Ok(ctx) => std::mem::forget(ctx),
                Err(e) => eprintln!("[webgl] no context before the sandbox: {e}"),
            }
        }
    }

    // Activate OS process sandbox while still single-threaded so Linux
    // namespaces, Landlock LSM and seccomp-bpf (and Windows Job/Mitigations)
    // lock down this process and every thread it spawns before touching any
    // untrusted web data.
    let sandbox_summary = lockdown_or_exit(slop_sandbox::SandboxPolicy::Renderer, "slopbrowse-renderer");

    let code = std::thread::Builder::new()
        .name("renderer-main".into())
        .stack_size(SCRIPT_STACK)
        .spawn(move || run_renderer(transport, sandbox_summary))
        .expect("failed to start renderer thread")
        .join()
        .unwrap_or(101);
    #[cfg(windows)]
    drop(_timer_guard);
    std::process::exit(code);
}

fn adopt_renderer_transport(args: &[String]) -> io::Result<Transport> {
    #[cfg(unix)]
    {
        let fd_str = args
            .windows(2)
            .find(|w| w[0] == IPC_FD_FLAG)
            .map(|w| w[1].as_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing --ipc-fd"))?;
        let raw_fd: i32 = fd_str.parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid --ipc-fd"))?;
        // SAFETY: `raw_fd` was specifically inherited from the parent browser's `socketpair`.
        unsafe { Transport::from_inherited_fd(raw_fd) }
    }
    #[cfg(windows)]
    {
        adopt_windows_transport(args)
    }
}

struct OopifLocal {
    node: NodeId,
    from_tx: mpsc::Sender<crate::frames::FromFrame>,
    outbox: Arc<AtomicUsize>,
    active: Arc<AtomicBool>,
}

#[derive(Default)]
struct OopifRegistry {
    locals: HashMap<u64, OopifLocal>,
    pending_pictures: HashMap<u64, slop_image::Image>,
}

type OopifMap = Arc<Mutex<OopifRegistry>>;

enum RendererScriptEvent {
    Page(PageEvent),
    PostMessage {
        json: String,
        buffers: Vec<Vec<u8>>,
        origin: String,
        source_name: Option<String>,
    },
    BroadcastDeliver {
        channel: String,
        origin: String,
        json: String,
        buffers: Vec<Vec<u8>>,
    },
    WindowMessage {
        source_window_id: u64,
        origin: String,
        target_origin: String,
        json: String,
        buffers: Vec<Vec<u8>>,
    },
    WindowClosed {
        window_id: u64,
    },
    SetWindowOpener {
        opener_window_id: u64,
    },
    /// Coalesced wakeup from background fetch streams / image decodes so
    /// `serve_renderer_scripts` drains completed work without waiting for
    /// polling timeouts.
    Wake,
}

static SCRIPT_WAKER: std::sync::LazyLock<Mutex<Option<(u64, mpsc::Sender<RendererScriptEvent>, Arc<AtomicBool>)>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

static SCRIPT_WAKE_SIGNAL: std::sync::LazyLock<(Mutex<u64>, std::sync::Condvar)> =
    std::sync::LazyLock::new(|| (Mutex::new(0), std::sync::Condvar::new()));

/// Current wakeup generation counter, read before polling queues and passed
/// to [`wait_for_script_wake`] so concurrent completions are never missed.
pub(crate) fn script_wake_epoch() -> u64 {
    let (lock, _) = &*SCRIPT_WAKE_SIGNAL;
    *lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sleep up to `dur` unless [`notify_script_wake`] advances the generation
/// past `epoch`.
pub(crate) fn wait_for_script_wake(epoch: u64, dur: Duration) {
    if dur.is_zero() {
        return;
    }
    let (lock, cvar) = &*SCRIPT_WAKE_SIGNAL;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard == epoch {
        let _ = cvar.wait_timeout_while(guard, dur, |g| *g == epoch);
    }
}

/// Wakes the active renderer script thread immediately when a background
/// fetch stream or image decode finishes, coalescing concurrent notifications.
pub(crate) fn notify_script_wake() {
    {
        let (lock, cvar) = &*SCRIPT_WAKE_SIGNAL;
        let mut epoch = lock.lock().unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.wrapping_add(1);
        cvar.notify_all();
    }
    if let Ok(guard) = SCRIPT_WAKER.lock()
        && let Some((_, tx, pending)) = guard.as_ref()
        && !pending.swap(true, Ordering::AcqRel)
    {
        let _ = tx.send(RendererScriptEvent::Wake);
    }
}

struct ScriptWakerGuard {
    navigation_id: u64,
    pending: Arc<AtomicBool>,
}

impl ScriptWakerGuard {
    fn register(navigation_id: u64, tx: mpsc::Sender<RendererScriptEvent>) -> Self {
        let pending = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = SCRIPT_WAKER.lock() {
            *guard = Some((navigation_id, tx, Arc::clone(&pending)));
        }
        Self { navigation_id, pending }
    }
}

impl Drop for ScriptWakerGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = SCRIPT_WAKER.lock()
            && guard.as_ref().is_some_and(|(id, _, _)| *id == self.navigation_id)
        {
            *guard = None;
        }
    }
}

/// Coalescing video-frame handoff from media presenter threads to the renderer
/// main loop: newer frames overwrite older ones in-place and send at most one
/// wake notification until drained.
#[derive(Clone)]
struct RendererVideoSlot {
    frames: Arc<Mutex<HashMap<NodeId, Option<crate::media::VideoPicture>>>>,
    notified: Arc<AtomicBool>,
    wake: mpsc::Sender<RendererWake>,
    navigation_id: u64,
}

impl RendererVideoSlot {
    fn new(wake: mpsc::Sender<RendererWake>, navigation_id: u64) -> Self {
        Self {
            frames: Arc::new(Mutex::new(HashMap::new())),
            notified: Arc::new(AtomicBool::new(false)),
            wake,
            navigation_id,
        }
    }

    fn put(&self, node: NodeId, frame: Option<crate::media::VideoPicture>) {
        self.frames.lock().unwrap_or_else(|e| e.into_inner()).insert(node, frame);
        if !self.notified.swap(true, Ordering::AcqRel) {
            let _ = self.wake.send(RendererWake::VideoFrames {
                navigation_id: self.navigation_id,
                slot: self.clone(),
            });
        }
    }

    fn take(&self) -> Vec<(NodeId, Option<Picture>)> {
        self.notified.store(false, Ordering::Release);
        let mut guard = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .drain()
            .map(|(n, frame)| {
                let pic = frame.map(|frame| match frame {
                    crate::media::VideoPicture::Yuv420(yuv) => Picture::from_yuv(yuv),
                    crate::media::VideoPicture::Nv12(nv12) => Picture::from_nv12(nv12),
                    crate::media::VideoPicture::Rgba(img) => Picture::from_image(img),
                });
                (n, pic)
            })
            .collect()
    }
}

fn extend_damage(damage: &mut Option<(i32, i32, i32, i32)>, rect: (i32, i32, i32, i32)) {
    *damage = Some(match *damage {
        None => rect,
        Some((ax, ay, aw, ah)) => {
            let x = ax.min(rect.0);
            let y = ay.min(rect.1);
            (x, y, (ax + aw).max(rect.0 + rect.2) - x, (ay + ah).max(rect.1 + rect.3) - y)
        }
    });
}

enum RendererWake {
    Browser(BrowserToRenderer),
    Disconnected,
    Progress { navigation_id: u64, stage: &'static str, done: f32 },
    Preview { navigation_id: u64, page: Page },
    Loaded { navigation_id: u64, result: Result<Page, String>, live: bool, final_url: String, scripts_emptied: bool, sidebar: Option<Box<crate::youtube::Sidebar>> },
    Storyboard { navigation_id: u64, video: String, result: Option<view::AnimatedPicture> },
    Updated {
        navigation_id: u64,
        dom: slop_html::Document,
        dom_version: u64,
        applied_input: u64,
        title: Option<String>,
        images: HashMap<NodeId, Picture>,
        sheets: Option<Vec<AuthorSheet>>,
        style_dirty: script::StyleDirty,
        hints: script::UiMutationHints,
        scroll_to: Option<f32>,
        element_scrolls: Vec<(NodeId, ScrollOffset)>,
        container_sizes: ((f32, f32), Vec<(NodeId, (f32, f32))>),
    },
    ImagesReady { navigation_id: u64, images: Vec<(NodeId, Picture)> },
    /// `loading=lazy` images, fetched once they come near the viewport
    /// (`RendererState::release_lazy_images`).
    LazyImages { navigation_id: u64, items: Vec<(NodeId, Url)>, options: RequestOptions },
    BackgroundsReady { navigation_id: u64, backgrounds: HashMap<String, Picture> },
    FontsReady { navigation_id: u64, fonts: Vec<WebFont> },
    Frames { navigation_id: u64, frames: Vec<(NodeId, Picture)> },
    VideoFrames { navigation_id: u64, slot: RendererVideoSlot },
    Navigate { navigation_id: u64, url: Url, post: Option<(String, Vec<u8>)> },
    OpenTab { navigation_id: u64, url: Url, activate: bool },
    Console { navigation_id: u64, lines: Vec<String> },
    ScrollTo { navigation_id: u64, y: f32 },
    ElementScroll { navigation_id: u64, node: NodeId, to: ScrollOffset },
    PageHistory { navigation_id: u64, change: script::HistoryChange },
    Focus { navigation_id: u64, node: NodeId },
    AudioState { navigation_id: u64, audible: bool },
    Fullscreen { navigation_id: u64, enter: bool, video: Option<u64> },
    KeyScroll { navigation_id: u64, key: String, shift: bool },
    Downloaded { navigation_id: u64, url: Url, name: String, body: Vec<u8> },
    OpenFilePicker { navigation_id: u64, node: NodeId, multiple: bool },
    CredentialsSubmitted { navigation_id: u64, origin: String, username: String, password: String },
    /// The page's caret and selection, for the browser to draw.
    EditState { navigation_id: u64, paint: crate::caret::EditPaint },
}

fn perf_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLOP_PERF").is_some_and(|v| !v.is_empty() && v != "0"))
}

#[derive(Clone)]
struct RenderTurnRecord {
    kind: &'static str,
    roots: usize,
    shallow: usize,
    paint_only: bool,
    miss_reason: &'static str,
    restyle_ms: f64,
    layout_ms: f64,
    boxes_ms: f64,
    paint_ms: f64,
    full_paint: bool,
}

#[derive(Default)]
struct RendererPerfDiag {
    layouts_clean: u64,
    layouts_sub: u64,
    layouts_sub_fallback: u64,
    layouts_paint_only: u64,
    layouts_full: u64,
    restyle_ms: f64,
    layout_ms: f64,
    boxes_ms: f64,
    paints: u64,
    paint_ms: f64,
    shm_ms: f64,
    moves: u64,
    clicks: u64,
    last_paint_ms: f64,
    last_full_paint: bool,
    recent_renders: VecDeque<RenderTurnRecord>,
}

#[derive(Clone)]
struct ScriptUiTurnRecord {
    kind: &'static str,
    queue_wait_ms: f64,
    dispatch_ms: f64,
    dirty: bool,
    snap_sent: bool,
    clone_ms: f64,
    style_dirty: &'static str,
    roots: usize,
}

#[derive(Default)]
struct ScriptPerfDiag {
    last_ui_enqueued: Option<Instant>,
    urgent_input: Option<Arc<AtomicBool>>,
    debugger_hub: Option<Arc<crate::devtools_inspect::DebuggerHub>>,
    timers: u64,
    timers_ms: f64,
    ui: u64,
    ui_ms: f64,
    clicks: u64,
    clicks_ms: f64,
    other: u64,
    other_ms: f64,
    max_turn_ms: f64,
    snaps: u64,
    clone_ms: f64,
    sheets_ms: f64,
    qmax: usize,
    recent_ui_turns: VecDeque<ScriptUiTurnRecord>,
    recent_slow_turns: VecDeque<(&'static str, f64)>,
}

struct RendererPerf {
    last_report: Instant,
    layouts_clean: u32,
    layouts_sub: u32,
    layouts_sub_fallback: u32,
    layouts_paint_only: u32,
    layouts_full: u32,
    restyle_ms: f64,
    layout_ms: f64,
    boxes_ms: f64,
    paints: u32,
    paint_ms: f64,
    shm_ms: f64,
    video_frames: u32,
    video_conv_ms: f64,
    moves: u32,
    clicks: u32,
}

impl RendererPerf {
    fn new() -> Self {
        Self {
            last_report: Instant::now(),
            layouts_clean: 0,
            layouts_sub: 0,
            layouts_sub_fallback: 0,
            layouts_paint_only: 0,
            layouts_full: 0,
            restyle_ms: 0.0,
            layout_ms: 0.0,
            boxes_ms: 0.0,
            paints: 0,
            paint_ms: 0.0,
            shm_ms: 0.0,
            video_frames: 0,
            video_conv_ms: 0.0,
            moves: 0,
            clicks: 0,
        }
    }

    fn maybe_report(&mut self) {
        if !perf_enabled() || self.last_report.elapsed() < Duration::from_secs(1) {
            return;
        }
        eprintln!(
            "[perf:renderer] layouts={}+{}+{}(fb={},po={}) restyle={:.1}ms layout={:.1}ms boxes={:.1}ms | paints={} paint={:.1}ms shm={:.1}ms | video={} conv={:.1}ms | moves={} clicks={}",
            self.layouts_clean,
            self.layouts_sub,
            self.layouts_full,
            self.layouts_sub_fallback,
            self.layouts_paint_only,
            self.restyle_ms,
            self.layout_ms,
            self.boxes_ms,
            self.paints,
            self.paint_ms,
            self.shm_ms,
            self.video_frames,
            self.video_conv_ms,
            self.moves,
            self.clicks,
        );
        *self = Self::new();
    }
}

struct RendererState {
    tx: IpcSender,
    client: Arc<Client>,
    wake_tx: mpsc::Sender<RendererWake>,
    oopifs: OopifMap,
    width_px: u32,
    height_px: u32,
    scale: f32,
    zoom: f32,
    text_only_zoom: bool,
    scripts_enabled: bool,
    session_id: u64,
    navigation_id: u64,
    preview_nav: Option<u64>,
    sidebar: Option<Box<crate::youtube::Sidebar>>,
    /// A focus the page's scripts asked for while the page shown was not
    /// theirs yet (the preview, before `Loaded`): applied once it is.
    deferred_focus: Option<NodeId>,
    login_form_reported_nav: u64,
    /// True when an inner `overflow: auto/scroll` container was painted via
    /// zero-relayout `PushScroll` offset and needs a relayout before hit-testing clicks.
    element_scroll_needs_relayout: bool,
    fonts: FontLibrary,
    canvas: Canvas,
    scaled: view::ScaledImages,
    shm_slots: [Option<(u64, ShmRegion, bool)>; 2],
    next_shm_slot: usize,
    next_shm_id: u64,
    page: Option<Page>,
    layout: Option<LayoutResult>,
    prepared_sheets: Option<(u64, u64, slop_style::PreparedSheets)>,
    ancestor_pseudo: Option<(u64, u64, AncestorPseudoIndex)>,
    sheets_version: u64,
    kept_styles: Option<((u32, u32), slop_style::StyleMap)>,
    container_sizes: (u64, (u32, u32), HashMap<NodeId, (f32, f32)>),
    pending_script_containers: ((f32, f32), Vec<(NodeId, (f32, f32))>),
    layout_dirty: LayoutDirty,
    needs_paint: bool,
    full_paint: bool,
    has_painted: bool,
    video_damage: Vec<NodeId>,
    /// Union damage rect in device pixels from a paint-only subtree update.
    paint_damage: Option<(i32, i32, i32, i32)>,
    /// Last scroll-blittable viewport paint state (for fast scroll-blitting).
    painted_scroll_y_px: Option<i32>,
    painted_layout_rev: u64,
    painted_scale_bits: u32,
    painted_size: (u32, u32),
    /// Inner scroll containers scrolled via fast path since the last paint.
    scrolled_elements: Vec<NodeId>,
    scroll_y: f32,
    pending_scroll_to: Option<f32>,
    last_scroll_input: Option<Instant>,
    last_heavy_layout: Option<Instant>,
    last_layout_ms: f64,
    element_scroll: HashMap<NodeId, ScrollOffset>,
    focus: Option<NodeId>,
    find_query: String,
    find_index: usize,
    input_seq: u64,
    /// Latest local edit per field until the script snapshot acknowledges it.
    pending_edits: HashMap<NodeId, u64>,
    text_changed: bool,
    pending_hints: script::UiMutationHints,
    page_events: Option<mpsc::Sender<RendererScriptEvent>>,
    live: bool,
    cursor_css: (f32, f32),
    pointer_over: Option<(u64, NodeId)>,
    hovered_node: Option<NodeId>,
    active_node: Option<NodeId>,
    press_node: Option<NodeId>,
    hovered_url: Option<String>,
    cursor_shape: CursorShape,
    perf: RendererPerf,
    perf_diag: RendererPerfDiag,
    script_perf: Arc<Mutex<ScriptPerfDiag>>,
    /// Videos the browser draws on the GPU (see `docs/video-overlay.md`).
    video: VideoOverlayState,
    /// `loading=lazy` images not fetched yet, and how to fetch them.
    lazy_images: Vec<(NodeId, Url)>,
    lazy_options: RequestOptions,
    /// The scroll position they were last checked at; `None` after a layout.
    lazy_checked_at: Option<f32>,
    /// Throttling for `A11yTreeUpdated` IPC snapshots during rapid playback/animation layouts.
    a11y_last_emitted: Option<Instant>,
    a11y_dirty: bool,
    a11y_urgent: bool,
    /// Last CSS viewport size known to the current navigation's script host.
    script_viewport: (f32, f32),
}

/// Minimum interval between non-urgent `A11yTreeUpdated` IPC snapshots so rapid
/// playback/animation layouts don't rebuild & serialize the full a11y tree at 60Hz.
const A11Y_THROTTLE: Duration = Duration::from_millis(250);

/// Fast matcher for `:hover` / `:active` compounds that appear in an ancestor
/// position (before a ` ` or `>` combinator, or inside `:host-context(...)`).
/// Elements matching ONLY subject-position `:hover`/`:active` rules can be
/// dirtied as `SHALLOW_ROOT` instead of escalating a small card hover into a
/// giant ancestor (`<html>`, `<body>`, `ytd-app`, etc.) on toolbar exit.
#[derive(Default)]
struct AncestorPseudoMatcher {
    tag: Option<String>,
    ids: Vec<String>,
    classes: Vec<String>,
    attr_names: Vec<String>,
}

impl AncestorPseudoMatcher {
    fn from_compounds(c: &slop_css::selector::Compound, enclosing: Option<&slop_css::selector::Compound>) -> Self {
        let mut ids = c.ids.clone();
        let mut classes = c.classes.clone();
        let mut attr_names: Vec<String> = c
            .attrs
            .iter()
            .filter(|a| a.namespace == slop_css::selector::AttrNamespace::None)
            .map(|a| a.name.clone())
            .collect();
        let mut tag = c.tag.clone();
        if let Some(enc) = enclosing {
            if tag.is_none() {
                tag = enc.tag.clone();
            }
            ids.extend(enc.ids.iter().cloned());
            classes.extend(enc.classes.iter().cloned());
            attr_names.extend(
                enc.attrs
                    .iter()
                    .filter(|a| a.namespace == slop_css::selector::AttrNamespace::None)
                    .map(|a| a.name.clone()),
            );
        }
        Self { tag, ids, classes, attr_names }
    }

    fn may_match(&self, el: &slop_html::ElementData) -> bool {
        if let Some(tag) = &self.tag
            && !el.name.eq_ignore_ascii_case(tag)
        {
            return false;
        }
        if !self.ids.is_empty() && !self.ids.iter().all(|id| el.attr("id") == Some(id.as_str())) {
            return false;
        }
        if !self.classes.is_empty() {
            let cls = el.attr("class").unwrap_or("");
            if !self.classes.iter().all(|want| cls.split_ascii_whitespace().any(|have| have == want)) {
                return false;
            }
        }
        if !self.attr_names.is_empty()
            && !self
                .attr_names
                .iter()
                .all(|name| el.attrs.iter().any(|at| at.name.eq_ignore_ascii_case(name)))
        {
            return false;
        }
        true
    }
}

#[derive(Default)]
struct AncestorPseudoTable {
    by_id: HashMap<String, Vec<AncestorPseudoMatcher>>,
    by_class: HashMap<String, Vec<AncestorPseudoMatcher>>,
    by_tag: HashMap<String, Vec<AncestorPseudoMatcher>>,
    universal: Vec<AncestorPseudoMatcher>,
}

impl AncestorPseudoTable {
    fn insert(&mut self, m: AncestorPseudoMatcher) {
        if let Some(id) = m.ids.first() {
            self.by_id.entry(id.clone()).or_default().push(m);
        } else if let Some(cls) = m.classes.first() {
            self.by_class.entry(cls.clone()).or_default().push(m);
        } else if let Some(tag) = &m.tag {
            self.by_tag.entry(tag.to_ascii_lowercase()).or_default().push(m);
        } else {
            self.universal.push(m);
        }
    }

    fn may_match(&self, el: &slop_html::ElementData) -> bool {
        if !self.by_id.is_empty()
            && let Some(id) = el.attr("id")
            && let Some(list) = self.by_id.get(id)
            && list.iter().any(|m| m.may_match(el))
        {
            return true;
        }
        if !self.by_class.is_empty()
            && let Some(cls_attr) = el.attr("class")
        {
            for cls in cls_attr.split_ascii_whitespace() {
                if let Some(list) = self.by_class.get(cls)
                    && list.iter().any(|m| m.may_match(el))
                {
                    return true;
                }
            }
        }
        if !self.by_tag.is_empty()
            && let Some(list) = self.by_tag.get(&el.name.to_ascii_lowercase())
            && list.iter().any(|m| m.may_match(el))
        {
            return true;
        }
        self.universal.iter().any(|m| m.may_match(el))
    }
}

#[derive(Default)]
struct AncestorPseudoIndex {
    hover: AncestorPseudoTable,
    active: AncestorPseudoTable,
}

impl AncestorPseudoIndex {
    fn build(sheets: &[AuthorSheet]) -> Self {
        let mut idx = Self::default();
        for s in sheets {
            idx.collect_rules(&s.sheet.rules);
        }
        idx
    }

    fn collect_rules(&mut self, rules: &[slop_css::Rule]) {
        for r in rules {
            match r {
                slop_css::Rule::Style(sr) => {
                    for sel in &sr.selectors {
                        self.collect_selector(sel, false, None);
                    }
                }
                slop_css::Rule::Media { rules, .. }
                | slop_css::Rule::Group(rules)
                | slop_css::Rule::Container { rules, .. } => self.collect_rules(rules),
                slop_css::Rule::Layer { rules: Some(rules), .. } => self.collect_rules(rules),
                _ => {}
            }
        }
    }

    fn collect_selector(
        &mut self,
        sel: &slop_css::selector::Selector,
        in_ancestor_outer: bool,
        enclosing: Option<&slop_css::selector::Compound>,
    ) {
        use slop_css::selector::PseudoClass;
        let last = sel.compounds.len().saturating_sub(1);
        for (i, c) in sel.compounds.iter().enumerate() {
            let has_descendant_combinator = i < last;
            let in_ancestor = in_ancestor_outer || has_descendant_combinator;
            let enc = if i == last { enclosing } else { None };
            for pc in &c.pseudo_classes {
                match pc {
                    PseudoClass::Hover if in_ancestor => {
                        self.hover.insert(AncestorPseudoMatcher::from_compounds(c, enc));
                    }
                    PseudoClass::Active if in_ancestor => {
                        self.active.insert(AncestorPseudoMatcher::from_compounds(c, enc));
                    }
                    PseudoClass::Not(list)
                    | PseudoClass::Is(list)
                    | PseudoClass::Where(list)
                    | PseudoClass::Host(list) => {
                        for sub in list {
                            self.collect_selector(sub, in_ancestor, Some(c));
                        }
                    }
                    PseudoClass::HostContext(list) => {
                        for sub in list {
                            self.collect_selector(sub, true, None);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn may_match(&self, dom: &slop_html::Document, node: NodeId, is_hover: bool) -> bool {
        let Some(el) = dom.element(node) else { return false };
        if is_hover {
            self.hover.may_match(el)
        } else {
            self.active.may_match(el)
        }
    }
}

/// The renderer's side of drawing videos in the browser: which videos show
/// through holes in the last whole paint, and the shared memory their
/// pictures go through.
#[derive(Default)]
struct VideoOverlayState {
    /// The browser said it draws them (`BrowserToRenderer::VideoOverlay`),
    /// and `SLOP_NO_VIDEO_OVERLAY` is not set.
    enabled: bool,
    /// Videos with an intact hole in the last whole paint: their new
    /// pictures go to the browser, and the page is not painted again.
    shown: HashMap<NodeId, [f32; 4]>,
    /// Exact video layer holes last sent to the browser, kept in step across
    /// scroll-blits so GPU-composited video overlays shift without full repaints.
    layers: Vec<(NodeId, (i32, i32, i32, i32), [f32; 4])>,
    /// Something requiring backdrop pixels (e.g. `backdrop-filter`) overlapped
    /// a video's hole at this DOM version: paint it here until DOM changes.
    software_dom_version: HashMap<NodeId, u64>,
    /// Per video, three regions used in turn, and the picture last sent.
    rings: HashMap<NodeId, VideoRing>,
}

impl VideoOverlayState {
    /// A partial paint may reveal a formerly hidden video or move a
    /// reused player to a different card. Only whole paints publish the
    /// layer list. A newly punched hole without its layer would be blank.
    fn needs_layer_update(&self, scaled: &view::ScaledImages) -> bool {
        scaled.holes.iter().any(|(node, _, full)| self.shown.get(node) != Some(full))
    }

    fn remove_node(&mut self, node: NodeId) {
        self.shown.remove(&node);
        self.layers.retain(|&(n, _, _)| n != node);
    }

    fn clear_shown(&mut self) {
        self.shown.clear();
        self.layers.clear();
    }

    /// Attempt to shift active GPU video overlay layers by `-dy_px` during a
    /// viewport scroll-blit. Returns `Some(shifted)` when every video on the
    /// page can be updated purely by shifting existing layers (with `shifted`
    /// containing the new layer list when `!self.layers.is_empty()`), or `None`
    /// when a full paint is needed (e.g., fixed/sticky video, a viewport-edge-
    /// clipped video growing back into view, or a hidden/offscreen video
    /// scrolling into the viewport).
    #[allow(clippy::too_many_arguments)]
    fn plan_scroll_blit_layers(
        &self,
        layout: &slop_layout::LayoutResult,
        scaled: &mut view::ScaledImages,
        images: &HashMap<NodeId, view::Picture>,
        dom_version: u64,
        dy_px: i32,
        old_scroll_y: f32,
        new_scroll_y: f32,
        page_scale: f32,
        vw_px: i32,
        vh_px: i32,
    ) -> Option<Option<Vec<(NodeId, (i32, i32, i32, i32), [f32; 4])>>> {
        if !self.enabled {
            return Some(None);
        }
        // If any GPU-eligible video that is NOT currently shown enters (or sits
        // inside) the new viewport, fall back to a full paint so its hole and
        // layer are registered cleanly.
        let vp_h_css = vh_px as f32 / page_scale;
        for (&vnode, pic) in images {
            if self.shown.contains_key(&vnode) || video_planes(pic).is_none() {
                continue;
            }
            if self.software_dom_version.get(&vnode) == Some(&dom_version) {
                continue;
            }
            if layout.fixed_boxes.iter().any(|b| b.node == vnode && b.w > 0.0 && b.h > 0.0) {
                return None;
            }
            if layout.boxes.iter().any(|b| {
                b.node == vnode
                    && b.w > 0.0
                    && b.h > 0.0
                    && (b.y + b.h - new_scroll_y) > -2.0
                    && (b.y - new_scroll_y) < vp_h_css + 2.0
            }) {
                return None;
            }
        }
        if self.layers.is_empty() {
            return Some(None);
        }
        if !self.shown.is_empty()
            && layout.fixed_boxes.iter().any(|b| self.shown.contains_key(&b.node))
        {
            return None;
        }
        let mut shifted = Vec::with_capacity(self.layers.len());
        for &(node, rect, full) in &self.layers {
            if !scaled.punch.contains(&node) {
                return None;
            }
            // If a video was clipped at a viewport edge and we scroll in the
            // direction that would reveal more of it, fall back to full paint so
            // any ancestor overflow clip is respected accurately.
            if (dy_px < 0 && rect.1 <= 0) || (dy_px > 0 && rect.1 + rect.3 >= vh_px) {
                return None;
            }
            if view::has_sticky_overlapping(layout, scaled, old_scroll_y, page_scale, vw_px, vh_px, rect) {
                return None;
            }
            let ny0 = rect.1 - dy_px;
            let ny1 = rect.1 + rect.3 - dy_px;
            let cy0 = ny0.max(0);
            let cy1 = ny1.min(vh_px);
            if cy1 > cy0 {
                let nrect = (rect.0, cy0, rect.2, cy1 - cy0);
                if view::has_sticky_overlapping(layout, scaled, new_scroll_y, page_scale, vw_px, vh_px, nrect) {
                    return None;
                }
                let nfull = [full[0], full[1] - dy_px as f32, full[2], full[3]];
                shifted.push((node, nrect, nfull));
            }
        }
        Some(Some(shifted))
    }
}

#[derive(Default)]
struct VideoRing {
    /// (shm id, region, sent to the browser yet).
    slots: [Option<(u64, ShmRegion, bool)>; 3],
    next: usize,
    /// The picture last sent (its planes' address), so a whole paint
    /// sends a video's current picture only if the browser lacks it.
    sent: usize,
}

/// `SLOP_DEBUG_VIDEO_OVERLAY`: say which videos the browser draws, and why not.
fn debug_video_overlay() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLOP_DEBUG_VIDEO_OVERLAY").is_some_and(|v| !v.is_empty() && v != "0"))
}

/// Exact minimum byte length of a strided plane: `(h - 1) * stride + row_bytes`.
/// Decoders (such as FFmpeg/OpenH264 on non-16-aligned widths like 854×480)
/// frequently omit trailing stride padding after the final row.
fn strided_plane_len(row_bytes: usize, rows: usize, stride: usize) -> Option<usize> {
    if rows == 0 || row_bytes == 0 || stride < row_bytes {
        return None;
    }
    rows.checked_sub(1)?.checked_mul(stride)?.checked_add(row_bytes)
}

/// The planes of a video picture the browser can draw: (nv12, width,
/// height, Y stride, chroma stride, planes in order).
fn video_planes(pic: &view::Picture) -> Option<(bool, u32, u32, usize, usize, [&[u8]; 3], usize)> {
    if let Some(f) = &pic.yuv {
        let cw = f.width.div_ceil(2) as usize;
        let ch = f.height.div_ceil(2) as usize;
        let ylen = strided_plane_len(f.width as usize, f.height as usize, f.y_stride)?;
        let clen = strided_plane_len(cw, ch, f.uv_stride)?;
        if f.y.len() < ylen || f.u.len() < clen || f.v.len() < clen {
            return None;
        }
        return Some((false, f.width, f.height, f.y_stride, f.uv_stride, [&f.y[..ylen], &f.u[..clen], &f.v[..clen]], Arc::as_ptr(f) as usize));
    }
    if let Some(f) = &pic.nv12 {
        let cw = f.width.div_ceil(2) as usize;
        let ch = f.height.div_ceil(2) as usize;
        let ylen = strided_plane_len(f.width as usize, f.height as usize, f.y_stride)?;
        let clen = strided_plane_len(cw.checked_mul(2)?, ch, f.uv_stride)?;
        if f.y.len() < ylen || f.uv.len() < clen {
            return None;
        }
        return Some((true, f.width, f.height, f.y_stride, f.uv_stride, [&f.y[..ylen], &f.uv[..clen], &[]], Arc::as_ptr(f) as usize));
    }
    None
}

impl RendererState {
    fn new(tx: IpcSender, client: Arc<Client>, wake_tx: mpsc::Sender<RendererWake>, oopifs: OopifMap) -> Self {
        Self {
            tx,
            client,
            wake_tx,
            oopifs,
            width_px: 1200,
            height_px: 800,
            scale: 1.0,
            zoom: 1.0,
            text_only_zoom: false,
            scripts_enabled: true,
            session_id: 1,
            navigation_id: 0,
            preview_nav: None,
            sidebar: None,
            deferred_focus: None,
            login_form_reported_nav: 0,
            element_scroll_needs_relayout: false,
            fonts: FontLibrary::new(),
            canvas: Canvas::new(1200, 800),
            scaled: view::ScaledImages::default(),
            shm_slots: [None, None],
            next_shm_slot: 0,
            next_shm_id: 1,
            page: None,
            layout: None,
            prepared_sheets: None,
            ancestor_pseudo: None,
            sheets_version: 0,
            kept_styles: None,
            container_sizes: (0, (0, 0), HashMap::new()),
            pending_script_containers: ((0.0, 0.0), Vec::new()),
            layout_dirty: LayoutDirty::Clean,
            needs_paint: false,
            full_paint: true,
            has_painted: false,
            video_damage: Vec::new(),
            paint_damage: None,
            painted_scroll_y_px: None,
            painted_layout_rev: 0,
            painted_scale_bits: 0,
            painted_size: (0, 0),
            scrolled_elements: Vec::new(),
            scroll_y: 0.0,
            pending_scroll_to: None,
            last_scroll_input: None,
            last_heavy_layout: None,
            last_layout_ms: 0.0,
            element_scroll: HashMap::new(),
            focus: None,
            find_query: String::new(),
            find_index: 0,
            input_seq: 0,
            pending_edits: HashMap::new(),
            text_changed: false,
            pending_hints: script::UiMutationHints::default(),
            page_events: None,
            live: false,
            cursor_css: (-1.0, -1.0),
            pointer_over: None,
            hovered_node: None,
            active_node: None,
            press_node: None,
            hovered_url: None,
            cursor_shape: CursorShape::Default,
            perf: RendererPerf::new(),
            perf_diag: RendererPerfDiag::default(),
            script_perf: Arc::new(Mutex::new(ScriptPerfDiag::default())),
            video: VideoOverlayState::default(),
            lazy_images: Vec::new(),
            lazy_options: RequestOptions::default(),
            lazy_checked_at: None,
            a11y_last_emitted: None,
            a11y_dirty: false,
            a11y_urgent: true,
            script_viewport: (0.0, 0.0),
        }
    }

    /// Give the browser `node`'s current picture to draw, through shared
    /// memory. False if it has none the browser can draw.
    fn send_video_picture(&mut self, node: NodeId) -> bool {
        let Some(pic) = self.page.as_ref().and_then(|p| p.images.get(&node)) else {
            if debug_video_overlay() {
                eprintln!("[video-overlay] send_video_picture({node}): missing from page.images");
            }
            return false;
        };
        let Some((nv12, width, height, y_stride, uv_stride, planes, id)) = video_planes(pic) else {
            if debug_video_overlay() {
                eprintln!("[video-overlay] send_video_picture({node}): video_planes=None (yuv={} nv12={})", pic.yuv.is_some(), pic.nv12.is_some());
            }
            return false;
        };
        let ring = self.video.rings.entry(node).or_default();
        if ring.sent == id {
            return true;
        }
        let len: usize = planes.iter().map(|p| p.len()).sum();
        let i = ring.next;
        ring.next = (i + 1) % ring.slots.len();
        if ring.slots[i].as_ref().is_none_or(|(_, r, _)| r.len() != len) {
            let Ok(region) = ShmRegion::create(len) else { return false };
            let shm_id = self.next_shm_id;
            self.next_shm_id += 1;
            ring.slots[i] = Some((shm_id, region, false));
        }
        let Some((shm_id, region, sent)) = ring.slots[i].as_mut() else { return false };
        let dst = region.as_mut_slice();
        let mut at = 0;
        for p in planes {
            dst[at..at + p.len()].copy_from_slice(p);
            at += p.len();
        }
        ring.sent = id;
        let msg = RendererToBrowser::VideoFrame {
            navigation_id: self.navigation_id,
            node: node as u64,
            shm_id: *shm_id,
            #[cfg(windows)]
            shm_name: if !*sent { Some(region.name().to_string()) } else { None },
            #[cfg(unix)]
            shm_name: None,
            nv12,
            width,
            height,
            y_stride: y_stride as u32,
            uv_stride: uv_stride as u32,
        };
        let bytes = msg.to_bytes();
        #[cfg(unix)]
        if !*sent {
            if self.tx.push_with_fd(tags::RENDERER_TO_BROWSER, &bytes, region.raw_fd()).is_ok() {
                *sent = true;
            }
            return true;
        }
        *sent = true;
        let _ = self.tx.push(tags::RENDERER_TO_BROWSER, &bytes);
        true
    }

    fn mark_keep_styles(&mut self) {
        if self.layout_dirty == LayoutDirty::Clean {
            self.layout_dirty = LayoutDirty::KeepStyles;
        }
        self.needs_paint = true;
    }

    fn mark_subtrees(&mut self, roots: Vec<NodeId>) {
        let push_dedup = |existing: &mut Vec<NodeId>, raw: NodeId| {
            let id = raw & !slop_style::SHALLOW_ROOT;
            let is_shallow = raw & slop_style::SHALLOW_ROOT != 0;
            for entry in existing.iter_mut() {
                if (*entry & !slop_style::SHALLOW_ROOT) == id {
                    if !is_shallow {
                        *entry = id;
                    }
                    return;
                }
            }
            existing.push(raw);
        };
        match &mut self.layout_dirty {
            LayoutDirty::Clean | LayoutDirty::KeepStyles => {
                let mut dedup = Vec::with_capacity(roots.len());
                for r in roots {
                    push_dedup(&mut dedup, r);
                }
                if dedup.len() > 512 {
                    self.layout_dirty = LayoutDirty::Full;
                    self.kept_styles = None;
                } else {
                    self.layout_dirty = LayoutDirty::Subtrees(dedup);
                }
            }
            LayoutDirty::Subtrees(existing) => {
                for r in roots {
                    push_dedup(existing, r);
                }
                if existing.len() > 512 {
                    self.layout_dirty = LayoutDirty::Full;
                    self.kept_styles = None;
                }
            }
            LayoutDirty::Full => {}
        }
        self.needs_paint = true;
    }

    fn mark_full_relayout(&mut self) {
        self.layout_dirty = LayoutDirty::Full;
        self.kept_styles = None;
        self.needs_paint = true;
    }

    fn send_page_event(&self, ev: PageEvent) -> bool {
        if let Some(events) = &self.page_events {
            if matches!(ev, PageEvent::Ui(..) | PageEvent::Click(..) | PageEvent::Input(..) | PageEvent::Traverse(..))
                && let Ok(mut sp) = self.script_perf.lock()
            {
                if matches!(ev, PageEvent::Ui(..)) {
                    sp.last_ui_enqueued = Some(Instant::now());
                }
                if let Some(flag) = &sp.urgent_input {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            events.send(RendererScriptEvent::Page(ev)).is_ok()
        } else {
            false
        }
    }

    fn visual_zoom(&self) -> f32 {
        if self.text_only_zoom { 1.0 } else { self.zoom }
    }

    fn text_zoom(&self) -> f32 {
        if self.text_only_zoom { self.zoom } else { 1.0 }
    }

    fn page_scale(&self) -> f32 {
        (self.scale * self.visual_zoom()).max(0.25)
    }

    fn viewport_css(&self) -> (f32, f32) {
        let s = self.page_scale();
        ((self.width_px.max(1) as f32 / s).max(1.0), (self.height_px.max(1) as f32 / s).max(1.0))
    }

    fn max_scroll(&self) -> f32 {
        let (_, vh) = self.viewport_css();
        self.layout.as_ref().map_or(0.0, |l| (l.height - vh).max(0.0))
    }

    /// A sideways scroll no element under the pointer could take: the page
    /// scrolls, when it is wider than the viewport (layout moves its
    /// content: the document's entry in `element_scroll`).
    fn scroll_page_x_by(&mut self, dx: f32) {
        let Some(layout) = &self.layout else { return };
        let max = (layout.width - self.viewport_css().0).max(0.0);
        let at = self.element_scroll.get(&slop_html::Document::ROOT).map_or(0.0, |s| s.x);
        let to = ScrollOffset::new((at + dx).clamp(0.0, max), 0.0);
        if (to.x - at).abs() < 0.5 {
            return;
        }
        self.element_scroll.insert(slop_html::Document::ROOT, to);
        if self.live {
            let _ = self.send_page_event(PageEvent::ElementScrolled(slop_html::Document::ROOT, to));
        }
        self.mark_keep_styles();
    }

    fn send_event(&self, msg: &RendererToBrowser) {
        let _ = self.tx.push(tags::RENDERER_TO_BROWSER, &msg.to_bytes());
    }

    fn debug_inspect(&mut self, kind: &str) -> (String, Vec<u8>) {
        const CAP: usize = 16 << 20;
        let cap_text = |mut s: String| -> Vec<u8> {
            if s.len() > CAP {
                let mut end = CAP;
                while end > 0 && !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
                s.push_str("\n... truncated at 16 MiB ...\n");
            }
            s.into_bytes()
        };
        let (tag, arg) = kind.split_once(':').map_or((kind, None), |(k, v)| (k, Some(v)));
        match tag {
            "dom" => match &self.page {
                Some(page) => ("text/html; charset=utf-8".into(), cap_text(crate::bugreport::dom_markup(&page.dom))),
                None => ("text/plain; charset=utf-8".into(), b"no document in renderer\n".to_vec()),
            },
            "text" => match &self.layout {
                Some(layout) => ("text/plain; charset=utf-8".into(), cap_text(layout.text())),
                None => ("text/plain; charset=utf-8".into(), b"no layout in renderer\n".to_vec()),
            },
            "tree" => match (&self.page, &self.layout) {
                (Some(page), Some(layout)) => {
                    let boxes = crate::script::element_boxes(layout, self.scroll_y);
                    ("text/plain; charset=utf-8".into(), cap_text(crate::bugreport::dom_tree(&page.dom, &boxes)))
                }
                (Some(page), None) => ("text/plain; charset=utf-8".into(), cap_text(crate::bugreport::dom_tree(&page.dom, &HashMap::new()))),
                _ => ("text/plain; charset=utf-8".into(), b"no document in renderer\n".to_vec()),
            },
            "layout" => match (&self.page, &self.layout) {
                (Some(page), Some(layout)) => ("text/plain; charset=utf-8".into(), cap_text(crate::bugreport::layout_boxes_tsv(&page.dom, layout, arg))),
                _ => ("text/plain; charset=utf-8".into(), b"no layout in renderer\n".to_vec()),
            },
            "items" => match &self.layout {
                Some(layout) => {
                    let last = arg.and_then(|v| v.parse::<usize>().ok());
                    ("text/plain; charset=utf-8".into(), cap_text(crate::bugreport::display_items_txt(layout, last)))
                }
                None => ("text/plain; charset=utf-8".into(), b"no layout in renderer\n".to_vec()),
            },
            "styles" => match (&self.page, &self.layout) {
                (Some(page), Some(layout)) => ("text/plain; charset=utf-8".into(), cap_text(crate::bugreport::computed_styles_txt(&page.dom, layout, arg))),
                _ => ("text/plain; charset=utf-8".into(), b"no layout in renderer\n".to_vec()),
            },
            "memory" => {
                let frame_shm: usize = self.shm_slots.iter().flatten().map(|(_, r, _)| r.len()).sum();
                let video_shm: usize = self.video.rings.values().flat_map(|ring| ring.slots.iter().flatten()).map(|(_, r, _)| r.len()).sum();
                let json = crate::bugreport::page_memory_json(
                    self.page.as_ref(),
                    self.layout.as_ref(),
                    &self.canvas,
                    frame_shm + video_shm,
                    self.scaled.total_bytes(),
                    self.video.shown.len(),
                    self.element_scroll.len(),
                );
                ("application/json; charset=utf-8".into(), json.into_bytes())
            }
            "perf" => {
                let reset = arg == Some("reset");
                let d = &self.perf_diag;
                let mut out = String::with_capacity(4096);
                let _ = std::fmt::Write::write_fmt(
                    &mut out,
                    format_args!(
                        "{{\"layouts_clean\":{},\"layouts_sub\":{},\"layouts_sub_fallback\":{},\"layouts_paint_only\":{},\"layouts_full\":{},\"restyle_ms\":{:.2},\"layout_ms\":{:.2},\"boxes_ms\":{:.2},\"paints\":{},\"paint_ms\":{:.2},\"shm_ms\":{:.2},\"moves\":{},\"clicks\":{},\"recent_renders\":[",
                        d.layouts_clean,
                        d.layouts_sub,
                        d.layouts_sub_fallback,
                        d.layouts_paint_only,
                        d.layouts_full,
                        d.restyle_ms,
                        d.layout_ms,
                        d.boxes_ms,
                        d.paints,
                        d.paint_ms,
                        d.shm_ms,
                        d.moves,
                        d.clicks,
                    ),
                );
                for (i, r) in d.recent_renders.iter().enumerate() {
                    let _ = std::fmt::Write::write_fmt(
                        &mut out,
                        format_args!(
                            "{}{{\"kind\":\"{}\",\"roots\":{},\"shallow\":{},\"paint_only\":{},\"miss_reason\":\"{}\",\"restyle_ms\":{:.2},\"layout_ms\":{:.2},\"boxes_ms\":{:.2},\"paint_ms\":{:.2},\"full_paint\":{}}}",
                            if i > 0 { "," } else { "" },
                            r.kind,
                            r.roots,
                            r.shallow,
                            r.paint_only,
                            r.miss_reason,
                            r.restyle_ms,
                            r.layout_ms,
                            r.boxes_ms,
                            r.paint_ms,
                            r.full_paint,
                        ),
                    );
                }
                out.push_str("],\"script\":");
                if let Ok(mut sp) = self.script_perf.lock() {
                    let _ = std::fmt::Write::write_fmt(
                        &mut out,
                        format_args!(
                            "{{\"timers\":{},\"timers_ms\":{:.2},\"ui\":{},\"ui_ms\":{:.2},\"clicks\":{},\"clicks_ms\":{:.2},\"other\":{},\"other_ms\":{:.2},\"max_turn_ms\":{:.2},\"snaps\":{},\"clone_ms\":{:.2},\"sheets_ms\":{:.2},\"qmax\":{},\"recent_ui_turns\":[",
                            sp.timers,
                            sp.timers_ms,
                            sp.ui,
                            sp.ui_ms,
                            sp.clicks,
                            sp.clicks_ms,
                            sp.other,
                            sp.other_ms,
                            sp.max_turn_ms,
                            sp.snaps,
                            sp.clone_ms,
                            sp.sheets_ms,
                            sp.qmax,
                        ),
                    );
                    for (i, u) in sp.recent_ui_turns.iter().enumerate() {
                        let _ = std::fmt::Write::write_fmt(
                            &mut out,
                            format_args!(
                                "{}{{\"kind\":\"{}\",\"queue_wait_ms\":{:.2},\"dispatch_ms\":{:.2},\"dirty\":{},\"snap_sent\":{},\"clone_ms\":{:.2},\"style_dirty\":\"{}\",\"roots\":{}}}",
                                if i > 0 { "," } else { "" },
                                u.kind,
                                u.queue_wait_ms,
                                u.dispatch_ms,
                                u.dirty,
                                u.snap_sent,
                                u.clone_ms,
                                u.style_dirty,
                                u.roots,
                            ),
                        );
                    }
                    out.push_str("],\"recent_slow_turns\":[");
                    for (i, (k, ms)) in sp.recent_slow_turns.iter().enumerate() {
                        let _ = std::fmt::Write::write_fmt(
                            &mut out,
                            format_args!("{}{{\"kind\":\"{}\",\"ms\":{:.2}}}", if i > 0 { "," } else { "" }, k, ms),
                        );
                    }
                    out.push_str("]}");
                    if reset {
                        let urgent = sp.urgent_input.take();
                        let dbg_hub = sp.debugger_hub.take();
                        *sp = ScriptPerfDiag {
                            urgent_input: urgent,
                            debugger_hub: dbg_hub,
                            ..Default::default()
                        };
                    }
                } else {
                    out.push_str("null");
                }
                out.push('}');
                if reset {
                    self.perf_diag = RendererPerfDiag::default();
                }
                ("application/json; charset=utf-8".into(), out.into_bytes())
            }
            "bugbundle" => {
                let mut files: Vec<(&str, Vec<u8>)> = Vec::new();
                let frame_shm: usize = self.shm_slots.iter().flatten().map(|(_, r, _)| r.len()).sum();
                let video_shm: usize = self.video.rings.values().flat_map(|ring| ring.slots.iter().flatten()).map(|(_, r, _)| r.len()).sum();
                let mem = crate::bugreport::page_memory_json(
                    self.page.as_ref(),
                    self.layout.as_ref(),
                    &self.canvas,
                    frame_shm + video_shm,
                    self.scaled.total_bytes(),
                    self.video.shown.len(),
                    self.element_scroll.len(),
                );
                files.push(("memory.json", mem.into_bytes()));
                if let Some(page) = &self.page {
                    files.push(("dom.html", cap_text(crate::bugreport::dom_markup(&page.dom))));
                    files.push(("images.tsv", cap_text(crate::bugreport::images_tsv(page))));
                    if let Some(layout) = &self.layout {
                        let boxes = crate::script::element_boxes(layout, self.scroll_y);
                        files.push(("dom-tree.txt", cap_text(crate::bugreport::dom_tree(&page.dom, &boxes))));
                        files.push(("page-text.txt", cap_text(layout.text())));
                        files.push(("layout-boxes.tsv", cap_text(crate::bugreport::layout_boxes_tsv(&page.dom, layout, None))));
                        files.push(("display-items.txt", cap_text(crate::bugreport::display_items_txt(layout, Some(20_000)))));
                    }
                }
                let mut encoded = crate::bugreport::encode_bundle(&files);
                if encoded.len() > 32 << 20 {
                    // Drop the largest optional file if over 32 MiB.
                    files.retain(|(n, _)| *n != "display-items.txt");
                    encoded = crate::bugreport::encode_bundle(&files);
                }
                ("application/octet-stream".into(), encoded)
            }
            "pdf" => match &self.page {
                Some(page) => ("application/pdf".into(), crate::pdf::render_page_to_pdf(page, &mut self.fonts)),
                None => ("text/plain; charset=utf-8".into(), b"no document in renderer\n".to_vec()),
            },
            "dt_tree" => match &self.page {
                Some(page) => {
                    let rows = crate::devtools_inspect::build_dom_tree(&page.dom, self.layout.as_ref(), self.scroll_y, 1500);
                    ("application/json; charset=utf-8".into(), crate::devtools_inspect::dom_tree_to_json(&rows).into_bytes())
                }
                None => ("application/json; charset=utf-8".into(), b"[]".to_vec()),
            },
            "dt_node" => {
                let node_id = arg.and_then(|s| s.parse::<usize>().ok());
                match (&self.page, node_id) {
                    (Some(page), Some(nid)) => {
                        if let Some(detail) = crate::devtools_inspect::build_node_detail(&page.dom, self.layout.as_ref(), nid, self.scroll_y) {
                            ("application/json; charset=utf-8".into(), crate::devtools_inspect::node_detail_to_json(&detail).into_bytes())
                        } else {
                            ("application/json; charset=utf-8".into(), b"null".to_vec())
                        }
                    }
                    _ => ("application/json; charset=utf-8".into(), b"null".to_vec()),
                }
            }
            "dt_hit" => {
                let coords = arg.and_then(|s| s.split_once(',')).and_then(|(x, y)| Some((x.parse::<f32>().ok()?, y.parse::<f32>().ok()?)));
                match (&self.page, &self.layout, coords) {
                    (Some(page), Some(layout), Some((vx, vy))) => {
                        if let Some(hit) = crate::devtools_inspect::hit_test_element(&page.dom, layout, self.scroll_y, vx, vy) {
                            ("application/json; charset=utf-8".into(), crate::devtools_inspect::hit_result_to_json(&hit).into_bytes())
                        } else {
                            ("application/json; charset=utf-8".into(), b"null".to_vec())
                        }
                    }
                    _ => ("application/json; charset=utf-8".into(), b"null".to_vec()),
                }
            }
            "dt_set_style" => {
                let mut ok = false;
                if let Some((nid_s, css)) = arg.and_then(|s| s.split_once(':')) {
                    if let Ok(nid) = nid_s.parse::<usize>() {
                        if let Some(page) = &mut self.page {
                            ok = crate::devtools_inspect::apply_set_style(&mut page.dom, nid, css);
                        }
                        if ok {
                            if self.live {
                                let _ = self.send_page_event(PageEvent::DevToolsStyle(nid, css.to_string()));
                            }
                            self.relayout_and_paint();
                        }
                    }
                }
                ("application/json; charset=utf-8".into(), format!("{{\"ok\":{ok}}}").into_bytes())
            }
            "dt_set_attr" => {
                let mut ok = false;
                if let Some((nid_s, rest)) = arg.and_then(|s| s.split_once(':')) {
                    if let (Ok(nid), Some((name, val))) = (nid_s.parse::<usize>(), rest.split_once('=')) {
                        if let Some(page) = &mut self.page {
                            ok = crate::devtools_inspect::apply_set_attr(&mut page.dom, nid, name, val);
                        }
                        if ok {
                            if self.live {
                                let _ = self.send_page_event(PageEvent::DevToolsAttr(nid, name.to_string(), val.to_string()));
                            }
                            self.relayout_and_paint();
                        }
                    }
                }
                ("application/json; charset=utf-8".into(), format!("{{\"ok\":{ok}}}").into_bytes())
            }
            "dt_remove" => {
                let mut ok = false;
                if let Some(nid) = arg.and_then(|s| s.parse::<usize>().ok()) {
                    if let Some(page) = &mut self.page {
                        ok = crate::devtools_inspect::apply_remove_node(&mut page.dom, nid);
                    }
                    if ok {
                        if self.live {
                            let _ = self.send_page_event(PageEvent::DevToolsRemove(nid));
                        }
                        self.relayout_and_paint();
                    }
                }
                ("application/json; charset=utf-8".into(), format!("{{\"ok\":{ok}}}").into_bytes())
            }
            "dt_dollar0" => {
                if let Some(nid) = arg.and_then(|s| s.parse::<usize>().ok()) {
                    if self.live {
                        let _ = self.send_page_event(PageEvent::DevToolsDollarZero(nid));
                    }
                }
                ("application/json; charset=utf-8".into(), b"{\"ok\":true}".to_vec())
            }
            "dt_scripts" => {
                let hub = self.script_perf.lock().ok().and_then(|sp| sp.debugger_hub.clone());
                let json = hub
                    .map(|h| crate::devtools_inspect::scripts_to_json(&h.scripts()))
                    .unwrap_or_else(|| "[]".to_string());
                ("application/json; charset=utf-8".into(), json.into_bytes())
            }
            "dt_dbg" => {
                let hub = self.script_perf.lock().ok().and_then(|sp| sp.debugger_hub.clone());
                let Some(hub) = hub else {
                    return ("application/json; charset=utf-8".into(), b"{\"pause_exc\":false,\"prof_active\":false,\"prof_report\":\"\",\"bps\":[],\"paused\":null}".to_vec());
                };
                let cmd = arg.unwrap_or("state");
                let (verb, rest) = cmd.split_once(':').map_or((cmd, ""), |(a, b)| (a, b));
                match verb {
                    "enable" => {
                        hub.set_enabled(true);
                        if self.live { let _ = self.send_page_event(PageEvent::DevToolsDebugSync); }
                    }
                    "disable" => {
                        hub.set_enabled(false);
                        if self.live { let _ = self.send_page_event(PageEvent::DevToolsDebugSync); }
                    }
                    "pause" => {
                        hub.request_pause();
                        if self.live { let _ = self.send_page_event(PageEvent::DevToolsDebugSync); }
                    }
                    "resume" => hub.send_action(slop_js::DebugAction::Resume),
                    "step_over" => hub.send_action(slop_js::DebugAction::StepOver),
                    "step_into" => hub.send_action(slop_js::DebugAction::StepInto),
                    "step_out" => hub.send_action(slop_js::DebugAction::StepOut),
                    "pause_exc" => {
                        hub.set_pause_on_exceptions(rest == "1" || rest == "true");
                        if self.live { let _ = self.send_page_event(PageEvent::DevToolsDebugSync); }
                    }
                    "bp_toggle" => {
                        if let Some((line_s, url)) = rest.split_once(':') {
                            if let Ok(line) = line_s.parse::<u32>() {
                                hub.toggle_breakpoint(url, line, None);
                                if self.live { let _ = self.send_page_event(PageEvent::DevToolsDebugSync); }
                            }
                        }
                    }
                    "bp_set" => {
                        if let Some((line_s, url)) = rest.split_once(':') {
                            if let Ok(line) = line_s.parse::<u32>() {
                                let id = hub.set_breakpoint(url, line, None);
                                if self.live { let _ = self.send_page_event(PageEvent::DevToolsDebugSync); }
                                return ("application/json; charset=utf-8".into(), format!("{{\"id\":{id}}}").into_bytes());
                            }
                        }
                    }
                    "bp_rm" => {
                        if let Ok(id) = rest.parse::<u32>() {
                            hub.remove_breakpoint(id);
                            if self.live { let _ = self.send_page_event(PageEvent::DevToolsDebugSync); }
                        }
                    }
                    "eval" => {
                        if let Some((fr_s, expr)) = rest.split_once(':') {
                            let fr = fr_s.parse::<usize>().unwrap_or(0);
                            let val = hub.eval_while_paused(fr, expr.to_string()).unwrap_or_default();
                            return ("application/json; charset=utf-8".into(), format!("{{\"value\":{}}}", crate::devtools_inspect::json_str(&val)).into_bytes());
                        }
                    }
                    "prof_start" => {
                        if self.live { let _ = self.send_page_event(PageEvent::DevToolsProfiler(true)); }
                    }
                    "prof_stop" => {
                        if self.live { let _ = self.send_page_event(PageEvent::DevToolsProfiler(false)); }
                    }
                    _ => {}
                }
                let json = crate::devtools_inspect::debugger_state_to_json(&hub);
                ("application/json; charset=utf-8".into(), json.into_bytes())
            }
            _ => ("text/plain; charset=utf-8".into(), format!("unknown inspect kind: {kind}\n").into_bytes()),
        }
    }

    fn find_matches_in(layout: &LayoutResult, fonts: &mut FontLibrary, query: &str) -> Vec<(f32, f32, f32, f32)> {
        let needle: Vec<char> = query.to_lowercase().chars().collect();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for item in layout.page_items() {
            let slop_layout::DisplayItem::Text { x, baseline, text, font, size, .. } = item else { continue };
            let lower: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
            if lower.len() != text.chars().count() || lower.len() < needle.len() {
                continue;
            }
            let chars: Vec<char> = text.chars().collect();
            let renderer = fonts.get(*font);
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

    fn find_matches(&mut self) -> Vec<(f32, f32, f32, f32)> {
        let Some(layout) = &self.layout else { return Vec::new() };
        Self::find_matches_in(layout, &mut self.fonts, &self.find_query)
    }

    fn apply_find(&mut self, query: String, index: usize) {
        self.find_query = query;
        self.find_index = index;
        if let Some(page) = &mut self.page
            && !self.find_query.is_empty()
            && crate::textfrag::reveal_hidden_matches(&mut page.dom, &self.find_query)
        {
            self.mark_full_relayout();
            self.flush_render();
        }
        let matches = self.find_matches();
        let total = matches.len();
        let current = if total == 0 { 0 } else { self.find_index % total };
        self.find_index = current;
        if let Some(&(_, y, _, h)) = matches.get(current) {
            let (_, vh) = self.viewport_css();
            if y < self.scroll_y || y + h > self.scroll_y + vh {
                self.scroll_y = (y - vh / 3.0).clamp(0.0, self.max_scroll());
                if self.live {
                    let _ = self.send_page_event(PageEvent::Scrolled(self.scroll_y));
                }
            }
        }
        self.send_event(&RendererToBrowser::FindResult {
            navigation_id: self.navigation_id,
            total: total as u32,
            current: current as u32,
        });
        self.needs_paint = true;
        self.full_paint = true;
    }

    fn scroll_node_into_view(&mut self, node: NodeId) {
        let Some(layout) = &self.layout else { return };
        let Some(b) = layout.boxes.iter().find(|b| b.node == node) else { return };
        let (_, vh) = self.viewport_css();
        if b.y < self.scroll_y || b.y + b.h > self.scroll_y + vh {
            let target = (b.y - vh / 3.0).clamp(0.0, self.max_scroll());
            if (target - self.scroll_y).abs() >= 0.5 {
                self.scroll_y = target;
                if self.live {
                    let _ = self.send_page_event(PageEvent::Scrolled(self.scroll_y));
                }
                self.needs_paint = true;
            }
        }
    }

    fn invalidate_shm(&mut self) {
        self.shm_slots = [None, None];
    }

    fn defer_heavy_layout(&self) -> bool {
        self.layout.is_some()
            && self.layout_dirty != LayoutDirty::Clean
            && self.last_layout_ms >= 25.0
            && self.last_scroll_input.is_some_and(|t| t.elapsed() < Duration::from_millis(120))
            && self.last_heavy_layout.is_some_and(|t| t.elapsed() < Duration::from_millis(900))
    }

    fn next_deferred_layout_wait(&self) -> Option<Duration> {
        if self.layout.is_some() && self.layout_dirty != LayoutDirty::Clean {
            if let Some(t) = self.last_scroll_input {
                let elapsed = t.elapsed();
                if elapsed < Duration::from_millis(125) {
                    return Some(Duration::from_millis(125) - elapsed);
                }
            }
        }
        None
    }

    fn flush_render(&mut self) {
        if self.page.is_none() {
            self.layout_dirty = LayoutDirty::Clean;
            self.needs_paint = false;
            return;
        }
        let (vw, vh) = self.viewport_css();
        let page_scale = self.page_scale();
        let key = (vw.round() as u32, vh.round() as u32);
        let mut render_rec: Option<RenderTurnRecord> = None;
        if !self.defer_heavy_layout() {
        for pass in 0..2 {
            if pass == 0 {
                if self.try_compositor_animation_step(page_scale) {
                    break;
                }
                self.include_moving_elements();
            }
            let text_changed = std::mem::take(&mut self.text_changed);
            let hints = std::mem::take(&mut self.pending_hints);
            let mut dirty = std::mem::replace(&mut self.layout_dirty, LayoutDirty::Clean);
            // Fast path: Clean styles with only inline-SVG/canvas paint-only nodes
            // and/or single-line leaf `textContent` edits.
            if dirty == LayoutDirty::Clean
                && self.layout.is_some()
                && !hints.layout_needed
                && (!hints.leaf_text_nodes.is_empty() || !hints.paint_nodes.is_empty())
            {
                let old_rev = self.layout.as_ref().map_or(0, |l| l.revision);
                let mut fast_ok = true;
                let mut leaf_dmg = slop_layout::LeafTextPatchDamage::default();
                if !hints.leaf_text_nodes.is_empty() {
                    if let (Some(page), Some(old_layout)) = (self.page.as_ref(), self.layout.as_mut()) {
                        match old_layout.try_patch_leaf_texts(&page.dom, &mut self.fonts, &hints.leaf_text_nodes) {
                            Ok(d) => leaf_dmg = d,
                            Err(_) => fast_ok = false,
                        }
                    } else {
                        fast_ok = false;
                    }
                }
                if fast_ok {
                    if let (Some(page), Some(old_layout)) = (self.page.as_ref(), self.layout.as_ref()) {
                        let mut dmg = None;
                        let mut all_found = true;
                        let pad = (24.0 * page_scale).ceil();
                        let sticky_shift = |box_idx: usize, fixed: bool| -> (f32, f32) {
                            if fixed || old_layout.sticky.is_empty() {
                                return (0.0, 0.0);
                            }
                            let (mut sdx, mut sdy) = (0.0f32, 0.0f32);
                            for s in &old_layout.sticky {
                                if s.boxes.contains(&box_idx) {
                                    let (dx, dy) = s.offset_2d(0.0, self.scroll_y, vw, vh);
                                    sdx += dx;
                                    sdy += dy;
                                }
                            }
                            (sdx, sdy)
                        };
                        let mut add_box = |[x, y, w, h]: [f32; 4], fixed: bool, sdx: f32, sdy: f32| {
                            let left = x + sdx;
                            let top = if fixed { y } else { y + sdy - self.scroll_y };
                            let x0 = ((left * page_scale).floor() - pad).max(0.0) as i32;
                            let y0 = ((top * page_scale).floor() - pad).max(0.0) as i32;
                            let x1 = (((left + w) * page_scale).ceil() + pad).min(self.width_px as f32) as i32;
                            let y1 = (((top + h) * page_scale).ceil() + pad).min(self.height_px as f32) as i32;
                            if x1 > x0 && y1 > y0 {
                                extend_damage(&mut dmg, (x0, y0, x1 - x0, y1 - y0));
                            }
                        };
                        for &(rect, fixed, box_idx) in &leaf_dmg.regions {
                            let (sdx, sdy) = sticky_shift(box_idx, fixed);
                            add_box(rect, fixed, sdx, sdy);
                        }
                        let box_by_node: Option<HashMap<NodeId, Vec<(usize, bool)>>> = (hints.paint_nodes.len() > 8).then(|| {
                            let mut m: HashMap<NodeId, Vec<(usize, bool)>> = HashMap::with_capacity(old_layout.boxes.len() + old_layout.fixed_boxes.len());
                            for (bi, b) in old_layout.boxes.iter().enumerate() {
                                m.entry(b.node).or_default().push((bi, false));
                            }
                            for (bi, b) in old_layout.fixed_boxes.iter().enumerate() {
                                m.entry(b.node).or_default().push((bi, true));
                            }
                            m
                        });
                        for &node in &hints.paint_nodes {
                            let mut cur = Some(node);
                            let mut found = false;
                            while let Some(n) = cur {
                                if let Some(ref bm) = box_by_node {
                                    if let Some(entries) = bm.get(&n) {
                                        found = true;
                                        for &(bi, fixed) in entries {
                                            let b = if fixed { &old_layout.fixed_boxes[bi] } else { &old_layout.boxes[bi] };
                                            let (sdx, sdy) = sticky_shift(bi, fixed);
                                            add_box(b.transformed_border_box(), fixed, sdx, sdy);
                                            add_box(b.border_box(), fixed, sdx, sdy);
                                        }
                                    }
                                } else {
                                    for (boxes, fixed) in [(&old_layout.boxes, false), (&old_layout.fixed_boxes, true)] {
                                        for (bi, b) in boxes.iter().enumerate().filter(|(_, b)| b.node == n) {
                                            found = true;
                                            let (sdx, sdy) = sticky_shift(bi, fixed);
                                            add_box(b.transformed_border_box(), fixed, sdx, sdy);
                                            add_box(b.border_box(), fixed, sdx, sdy);
                                        }
                                    }
                                }
                                if found {
                                    break;
                                }
                                cur = page.dom.parent(n);
                            }
                            all_found &= found;
                        }
                        if leaf_dmg.any_item_changed || !hints.paint_nodes.is_empty() {
                            self.perf_diag.layouts_paint_only += 1;
                            if perf_enabled() {
                                self.perf.layouts_paint_only += 1;
                            }
                            if !all_found {
                                self.needs_paint = true;
                                self.full_paint = true;
                            } else {
                                if old_layout.revision != old_rev {
                                    self.scaled.preserve_display_index_rev(
                                        old_rev,
                                        old_layout.revision,
                                        old_layout.items.len(),
                                        old_layout.items.as_ptr() as usize,
                                    );
                                    if self.painted_layout_rev == old_rev {
                                        self.painted_layout_rev = old_layout.revision;
                                    }
                                }
                                if let Some(rect) = dmg {
                                    self.needs_paint = true;
                                    extend_damage(&mut self.paint_damage, rect);
                                }
                            }
                        }
                        if let Some(y) = self.pending_scroll_to.take() {
                            self.scroll_y = y.clamp(0.0, self.max_scroll());
                            self.needs_paint = true;
                        }
                        if self.live
                            && let Some(events) = &self.page_events
                        {
                            let update = if leaf_dmg.geometry_changed {
                                PageEvent::Geometry(
                                    page.dom_version,
                                    page.dom.nodes.len(),
                                    script::element_boxes(old_layout, self.scroll_y),
                                    old_layout.hit_layout(),
                                    self.container_sizes.2.clone(),
                                )
                            } else {
                                PageEvent::GeometryVersion(page.dom_version, page.dom.nodes.len())
                            };
                            let _ = events.send(RendererScriptEvent::Page(update));
                        }
                    }
                    break;
                } else {
                    dirty = LayoutDirty::KeepStyles;
                }
            }
            let needs_layout = dirty != LayoutDirty::Clean || self.layout.is_none();
            if needs_layout {
            let perf = perf_enabled();
            let turn_kind: &'static str;
            let mut turn_miss: &'static str = "ok";
            let mut turn_roots = 0usize;
            let mut turn_shallow = 0usize;
            let subtree_roots = match dirty {
                LayoutDirty::KeepStyles => {
                    turn_kind = "keep";
                    turn_miss = "keep_styles";
                    self.perf_diag.layouts_clean += 1;
                    if perf {
                        self.perf.layouts_clean += 1;
                    }
                    if let Some(l) = &mut self.layout
                        && let Some(styles) = l.styles.take()
                    {
                        self.kept_styles = Some((key, styles));
                    }
                    None
                }
                LayoutDirty::Subtrees(roots) => {
                    turn_kind = "sub";
                    turn_roots = roots.len();
                    turn_shallow = roots.iter().filter(|&&r| r & slop_style::SHALLOW_ROOT != 0).count();
                    self.perf_diag.layouts_sub += 1;
                    if perf {
                        self.perf.layouts_sub += 1;
                    }
                    if self.kept_styles.as_ref().is_none_or(|(k, _)| *k != key)
                        && let Some(l) = &mut self.layout
                        && let Some(styles) = l.styles.take()
                    {
                        self.kept_styles = Some((key, styles));
                    }
                    Some(roots)
                }
                LayoutDirty::Full => {
                    turn_kind = "full";
                    turn_miss = "full_dirty";
                    self.perf_diag.layouts_full += 1;
                    if perf {
                        self.perf.layouts_full += 1;
                    }
                    self.kept_styles = None;
                    None
                }
                LayoutDirty::Clean => {
                    turn_kind = "initial";
                    turn_miss = "no_layout";
                    None
                }
            };
            if let Some(page) = &self.page {
                let t_restyle = Instant::now();
                let mut kept = self.kept_styles.take().filter(|(k, _)| *k == key).map(|(_, s)| s);
                if subtree_roots.is_some() && kept.is_none() {
                    turn_miss = "no_kept_styles";
                }
                let need_prepared = kept.is_none() || subtree_roots.is_some();
                let prepared = if need_prepared {
                    let env = MediaEnv { width: vw, height: vh, device_pixel_ratio: page_scale };
                    let fits = self.prepared_sheets.as_ref().is_some_and(|(nav, ver, p)| {
                        *nav == self.navigation_id && *ver == self.sheets_version && p.fits_env(&page.dom, &env)
                    });
                    if !fits {
                        let p = slop_style::PreparedSheets::new(
                            Rc::new(page.sheets.clone()),
                            &env,
                            page.dom.quirks_mode,
                            page.dom.scripting,
                        );
                        self.prepared_sheets = Some((self.navigation_id, self.sheets_version, p));
                    }
                    self.prepared_sheets.as_ref().map(|(_, _, p)| p)
                } else {
                    None
                };
                if self.container_sizes.0 != self.navigation_id || self.container_sizes.1 != key {
                    self.container_sizes = (self.navigation_id, key, HashMap::new());
                }
                let ((sc_vw, sc_vh), sc_entries) = std::mem::take(&mut self.pending_script_containers);
                if !sc_entries.is_empty() && (sc_vw - vw).abs() < 0.5 && (sc_vh - vh).abs() < 0.5 {
                    let dom_len = page.dom.nodes.len();
                    for (n, sz) in sc_entries {
                        if n < dom_len && page.dom.is_ancestor_or_self(slop_html::Document::ROOT, n) {
                            self.container_sizes.2.entry(n).or_insert(sz);
                        }
                    }
                }
                let mut paint_only_patched = false;
                let mut paint_damage_update = None;
                let mut leaf_text_damage: Option<slop_layout::LeafTextPatchDamage> = None;
                let pre_patch_rev = self.layout.as_ref().map_or(0, |l| l.revision);
                if let (Some(roots), Some(p), Some(styles)) = (&subtree_roots, prepared, &mut kept) {
                    let mut old_sub_miss: &'static str = "no_old_layout";
                    let old_sub = if text_changed || hints.layout_needed {
                        // Color/transform patches cannot replace structural layout changes.
                        old_sub_miss = if text_changed { "text_edit" } else { "layout_needed" };
                        None
                    } else if self.layout.is_none() {
                        old_sub_miss = "no_old_layout";
                        None
                    } else if roots.len().saturating_sub(turn_shallow) > 32 || roots.len() > 512 {
                        old_sub_miss = "roots_gt_32";
                        None
                    } else {
                        let mut m = HashMap::new();
                        let mut count = 0usize;
                        for &raw_r in roots {
                            let shallow = raw_r & slop_style::SHALLOW_ROOT != 0;
                            let r = raw_r & !slop_style::SHALLOW_ROOT;
                            if r >= page.dom.nodes.len() {
                                count = usize::MAX;
                                break;
                            }
                            if shallow {
                                count += 1;
                                m.insert(r, styles.get(r).and_then(|s| s.clone()));
                            } else {
                                for n in std::iter::once(r).chain(page.dom.composed_descendants(r)) {
                                    count += 1;
                                    if count > 512 {
                                        break;
                                    }
                                    m.insert(n, styles.get(n).and_then(|s| s.clone()));
                                }
                            }
                            if count > 512 {
                                break;
                            }
                        }
                        if count <= 512 {
                            Some(m)
                        } else {
                            old_sub_miss = "sub_nodes_gt_512";
                            None
                        }
                    };
                    let restyled = slop_style::with_text_zoom(self.text_zoom(), || {
                        slop_layout::with_font_units(&mut self.fonts, || {
                            let mut timeline = page.timeline.borrow_mut();
                            let animations = timeline.as_mut().map(|(origin, animations)| {
                                animations.now = origin.elapsed().as_secs_f64() * 1000.0;
                                animations
                            });
                            p.restyle_subtrees_timed_predicting(&page.dom, styles, roots, &mut self.container_sizes.2, animations)
                        })
                    });
                    match restyled {
                        None => {
                            turn_miss = "restyle_none";
                            self.perf_diag.layouts_sub_fallback += 1;
                            if perf {
                                self.perf.layouts_sub_fallback += 1;
                            }
                            kept = None;
                        }
                        Some(layout_changed) => {
                            if let (Some(old_sub), Some(old_layout)) = (old_sub.as_ref(), self.layout.as_mut()) {
                                match old_layout.try_update_paint_with_damage(&page.dom, roots, old_sub, styles, layout_changed) {
                                    Ok(damage) => {
                                        if hints.leaf_text_nodes.is_empty() {
                                            paint_damage_update = Some(damage);
                                            paint_only_patched = true;
                                            turn_miss = "ok";
                                            self.perf_diag.layouts_paint_only += 1;
                                            if perf {
                                                self.perf.layouts_paint_only += 1;
                                            }
                                        } else {
                                            // Also patch pending single-line leaf text updates in place.
                                            let restored = std::mem::take(styles);
                                            old_layout.styles = Some(restored);
                                            match old_layout.try_patch_leaf_texts(&page.dom, &mut self.fonts, &hints.leaf_text_nodes) {
                                                Ok(ld) => {
                                                    if let Some(s) = old_layout.styles.take() {
                                                        *styles = s;
                                                    }
                                                    paint_damage_update = Some(damage);
                                                    leaf_text_damage = Some(ld);
                                                    paint_only_patched = true;
                                                    turn_miss = "ok";
                                                    self.perf_diag.layouts_paint_only += 1;
                                                    if perf {
                                                        self.perf.layouts_paint_only += 1;
                                                    }
                                                }
                                                Err(why) => {
                                                    if let Some(s) = old_layout.styles.take() {
                                                        *styles = s;
                                                    }
                                                    turn_miss = why;
                                                }
                                            }
                                        }
                                    }
                                    Err(why) => {
                                        turn_miss = why;
                                    }
                                }
                            } else {
                                turn_miss = old_sub_miss;
                            }
                        }
                    }
                }
                let turn_restyle_ms = t_restyle.elapsed().as_secs_f64() * 1000.0;
                self.perf_diag.restyle_ms += turn_restyle_ms;
                if perf {
                    self.perf.restyle_ms += turn_restyle_ms;
                }
                let mut turn_layout_ms = 0.0;
                let mut turn_boxes_ms = 0.0;
                if paint_only_patched
                    && let (Some(damage), Some(old_layout), Some(styles)) =
                        (paint_damage_update.take(), self.layout.as_mut(), kept.take())
                {
                    old_layout.styles = Some(styles);
                    let leaf_dmg = leaf_text_damage.take().unwrap_or_default();
                    let any_changed = damage.any_item_changed
                        || damage.transformed.is_some()
                        || leaf_dmg.any_item_changed
                        || !hints.paint_nodes.is_empty();
                    if !any_changed {
                        if self.live
                            && let Some(events) = &self.page_events
                        {
                            let _ = events.send(RendererScriptEvent::Page(PageEvent::GeometryVersion(
                                page.dom_version,
                                page.dom.nodes.len(),
                            )));
                        }
                    } else {
                        let mut dmg = None;
                        let mut all_found = !damage.mutated_nodes.is_empty()
                            || damage.transformed.is_some()
                            || !leaf_dmg.regions.is_empty()
                            || !hints.paint_nodes.is_empty();
                        let pad = (24.0 * page_scale).ceil();
                        let sticky_shift = |box_idx: usize, fixed: bool| -> (f32, f32) {
                            if fixed || old_layout.sticky.is_empty() {
                                return (0.0, 0.0);
                            }
                            let (mut sdx, mut sdy) = (0.0f32, 0.0f32);
                            for s in &old_layout.sticky {
                                if s.boxes.contains(&box_idx) {
                                    let (dx, dy) = s.offset_2d(0.0, self.scroll_y, vw, vh);
                                    sdx += dx;
                                    sdy += dy;
                                }
                            }
                            (sdx, sdy)
                        };
                        let mut add_box_shifted = |[x, y, w, h]: [f32; 4], fixed: bool, sdx: f32, sdy: f32| {
                            let left = x + sdx;
                            let top = if fixed { y } else { y + sdy - self.scroll_y };
                            let x0 = ((left * page_scale).floor() - pad).max(0.0) as i32;
                            let y0 = ((top * page_scale).floor() - pad).max(0.0) as i32;
                            let x1 = (((left + w) * page_scale).ceil() + pad).min(self.width_px as f32) as i32;
                            let y1 = (((top + h) * page_scale).ceil() + pad).min(self.height_px as f32) as i32;
                            if x1 > x0 && y1 > y0 {
                                extend_damage(&mut dmg, (x0, y0, x1 - x0, y1 - y0));
                            }
                        };
                        let dmg_node_count = damage.mutated_nodes.len() + hints.paint_nodes.len();
                        let box_by_node: Option<HashMap<NodeId, Vec<(usize, bool)>>> = (dmg_node_count > 8).then(|| {
                            let mut m: HashMap<NodeId, Vec<(usize, bool)>> = HashMap::with_capacity(old_layout.boxes.len() + old_layout.fixed_boxes.len());
                            for (bi, b) in old_layout.boxes.iter().enumerate() {
                                m.entry(b.node).or_default().push((bi, false));
                            }
                            for (bi, b) in old_layout.fixed_boxes.iter().enumerate() {
                                m.entry(b.node).or_default().push((bi, true));
                            }
                            m
                        });
                        for &node in damage.mutated_nodes.iter().chain(hints.paint_nodes.iter()) {
                            let mut cur = Some(node);
                            let mut found = false;
                            while let Some(n) = cur {
                                if let Some(ref bm) = box_by_node {
                                    if let Some(entries) = bm.get(&n) {
                                        found = true;
                                        for &(bi, fixed) in entries {
                                            let b = if fixed { &old_layout.fixed_boxes[bi] } else { &old_layout.boxes[bi] };
                                            let (sdx, sdy) = sticky_shift(bi, fixed);
                                            add_box_shifted(b.transformed_border_box(), fixed, sdx, sdy);
                                            add_box_shifted(b.border_box(), fixed, sdx, sdy);
                                        }
                                    }
                                } else {
                                    for (boxes, fixed) in [(&old_layout.boxes, false), (&old_layout.fixed_boxes, true)] {
                                        for (bi, b) in boxes.iter().enumerate().filter(|(_, b)| b.node == n) {
                                            found = true;
                                            let (sdx, sdy) = sticky_shift(bi, fixed);
                                            add_box_shifted(b.transformed_border_box(), fixed, sdx, sdy);
                                            add_box_shifted(b.border_box(), fixed, sdx, sdy);
                                        }
                                    }
                                }
                                if found {
                                    break;
                                }
                                cur = page.dom.parent(n);
                            }
                            all_found &= found;
                        }
                        for &(rect, fixed, box_idx) in &leaf_dmg.regions {
                            let (sdx, sdy) = sticky_shift(box_idx, fixed);
                            add_box_shifted(rect, fixed, sdx, sdy);
                        }
                        if let Some(regions) = &damage.transformed {
                            // Transformed descendants can extend beyond the root.
                            // Fall back to a full paint for GPU video hole changes.
                            for region in regions {
                                if page.images.get(&region.node).is_some_and(|pic| video_planes(pic).is_some()) {
                                    all_found = false;
                                    break;
                                }
                                add_box_shifted(region.before, region.fixed, 0.0, 0.0);
                                add_box_shifted(region.after, region.fixed, 0.0, 0.0);
                            }
                        }
                        if self.live
                            && let Some(events) = &self.page_events
                        {
                            let update = if damage.transformed.is_some() || leaf_dmg.geometry_changed {
                                PageEvent::Geometry(
                                    page.dom_version,
                                    page.dom.nodes.len(),
                                    script::element_boxes(old_layout, self.scroll_y),
                                    old_layout.hit_layout(),
                                    self.container_sizes.2.clone(),
                                )
                            } else {
                                PageEvent::GeometryVersion(page.dom_version, page.dom.nodes.len())
                            };
                            let _ = events.send(RendererScriptEvent::Page(update));
                        }
                        if !all_found {
                            self.needs_paint = true;
                            self.full_paint = true;
                        } else {
                            if damage.transformed.is_none() && old_layout.revision != pre_patch_rev {
                                self.scaled.preserve_display_index_rev(
                                    pre_patch_rev,
                                    old_layout.revision,
                                    old_layout.items.len(),
                                    old_layout.items.as_ptr() as usize,
                                );
                                if self.painted_layout_rev == pre_patch_rev {
                                    self.painted_layout_rev = old_layout.revision;
                                }
                            }
                            if let Some(rect) = dmg {
                                self.needs_paint = true;
                                extend_damage(&mut self.paint_damage, rect);
                            }
                        }
                        // else: all mutated nodes are known and completely offscreen/empty -> skip painting!
                    }
                } else {
                    let prev_scroll_y = self.scroll_y;
                    let scroll_anchor = self
                        .layout
                        .as_ref()
                        .and_then(|old_layout| old_layout.pick_scroll_anchor(self.scroll_y, vh));
                    let t_layout = Instant::now();
                    let text_zoom = self.text_zoom();
                    let layout = slop_style::with_text_zoom(text_zoom, || {
                        page.render_with_containers(
                            &mut self.fonts,
                            vw,
                            vh,
                            page_scale,
                            self.focus,
                            &self.element_scroll,
                            kept,
                            prepared,
                            Some(&mut self.container_sizes.2),
                        )
                    });
                    if let Some(y) = self.pending_scroll_to.take() {
                        let max_s = (layout.height - vh).max(0.0);
                        self.scroll_y = y.clamp(0.0, max_s);
                    } else if let Some(delta) = scroll_anchor.and_then(|a| layout.scroll_anchor_delta(a)) {
                        let max_s = (layout.height - vh).max(0.0);
                        self.scroll_y = (self.scroll_y + delta).clamp(0.0, max_s);
                        if self.live {
                            let _ = self.send_page_event(PageEvent::Scrolled(self.scroll_y));
                        }
                    }
                    turn_layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;
                    self.last_layout_ms = turn_layout_ms;
                    self.last_heavy_layout = Some(Instant::now());
                    self.perf_diag.layout_ms += turn_layout_ms;
                    if perf {
                        self.perf.layout_ms += turn_layout_ms;
                    }
                    if self.live {
                        let t_boxes = Instant::now();
                        let _ = self.send_page_event(PageEvent::Geometry(
                            page.dom_version,
                            page.dom.nodes.len(),
                            script::element_boxes(&layout, self.scroll_y),
                            layout.hit_layout(),
                            self.container_sizes.2.clone(),
                        ));
                        let _ = self.send_page_event(PageEvent::Scrollers(
                            layout.scrollers.clone(),
                            crate::overflow_extents(&layout),
                            ScrollOffset::new(layout.width, layout.height),
                        ));
                        turn_boxes_ms = t_boxes.elapsed().as_secs_f64() * 1000.0;
                        self.perf_diag.boxes_ms += turn_boxes_ms;
                        if perf {
                            self.perf.boxes_ms += turn_boxes_ms;
                        }
                    }
                    let max_s_new = (layout.height - vh).max(0.0);
                    let next_scroll_y = self.scroll_y.clamp(0.0, max_s_new);
                    let partial_dmg = if self.has_painted
                        && !self.full_paint
                        && (next_scroll_y - prev_scroll_y).abs() < 0.05
                        && let Some(old_layout) = self.layout.as_ref()
                        && old_layout.background == layout.background
                        && (old_layout.width - layout.width).abs() < 0.5
                        && let Some(roots) = &subtree_roots
                        && roots.len() <= 32
                    {
                        compute_post_layout_damage(
                            &page.dom,
                            &page.images,
                            old_layout,
                            &layout,
                            roots,
                            next_scroll_y,
                            page_scale,
                            self.width_px as i32,
                            self.height_px as i32,
                        )
                    } else {
                        None
                    };
                    self.layout = Some(layout);
                    self.element_scroll_needs_relayout = false;
                    self.scroll_y = next_scroll_y;
                    self.needs_paint = true;
                    if let Some(rect) = partial_dmg {
                        self.paint_damage = Some(match self.paint_damage {
                            None => rect,
                            Some((ax, ay, aw, ah)) => {
                                let nx0 = ax.min(rect.0);
                                let ny0 = ay.min(rect.1);
                                let nx1 = (ax + aw).max(rect.0 + rect.2);
                                let ny1 = (ay + ah).max(rect.1 + rect.3);
                                (nx0, ny0, nx1 - nx0, ny1 - ny0)
                            }
                        });
                    } else {
                        self.full_paint = true;
                    }
                    self.mark_a11y_dirty();
                    if pass == 0 {
                        self.recheck_pointer_over();
                    }
                    self.lazy_checked_at = None;
                }
                render_rec = Some(RenderTurnRecord {
                    kind: turn_kind,
                    roots: turn_roots,
                    shallow: turn_shallow,
                    paint_only: paint_only_patched,
                    miss_reason: turn_miss,
                    restyle_ms: turn_restyle_ms,
                    layout_ms: turn_layout_ms,
                    boxes_ms: turn_boxes_ms,
                    paint_ms: 0.0,
                    full_paint: false,
                });
            }
            }
            // An opacity/transform-only frame may finish an animation without
            // computing any new layout boxes.
            if needs_layout && self.live
                && let Some(page) = &self.page
                && let Some((_, animations)) = page.timeline.borrow_mut().as_mut()
            {
                let events = animations.take_events();
                if !events.is_empty() {
                    let _ = self.send_page_event(PageEvent::Animations(events));
                }
            }
            // If `recheck_pointer_over()` dirtied hover subtrees on pass 0,
            // run one incremental pass before painting so the updated hover
            // styles are painted on this very same frame.
            if self.layout_dirty == LayoutDirty::Clean {
                break;
            }
        }
        }
        if let Some(y) = self.pending_scroll_to.take() {
            self.scroll_y = y.clamp(0.0, self.max_scroll());
            self.needs_paint = true;
        }
        self.release_lazy_images();
        self.perf_diag.last_paint_ms = 0.0;
        self.perf_diag.last_full_paint = false;
        if std::mem::replace(&mut self.needs_paint, false) {
            self.paint_and_present();
        }
        if let Some(mut rec) = render_rec {
            rec.paint_ms = self.perf_diag.last_paint_ms;
            rec.full_paint = self.perf_diag.last_full_paint;
            if self.perf_diag.recent_renders.len() >= 32 {
                self.perf_diag.recent_renders.pop_front();
            }
            self.perf_diag.recent_renders.push_back(rec);
        }
        self.perf.maybe_report();
    }

    /// Fetches the deferred lazy images that layout and scrolling have
    /// brought near the viewport. Looked at after a layout, and when the
    /// page has scrolled a quarter of a viewport since the last look.
    fn release_lazy_images(&mut self) {
        if self.lazy_images.is_empty() {
            return;
        }
        let Some(layout) = &self.layout else { return };
        let (_, vh) = self.viewport_css();
        if self.lazy_checked_at.is_some_and(|y| (y - self.scroll_y).abs() < vh / 4.0) {
            return;
        }
        self.lazy_checked_at = Some(self.scroll_y);
        let boxes = script::element_boxes(layout, self.scroll_y);
        let (mut near, far) = near_lazy_images(std::mem::take(&mut self.lazy_images), &boxes, self.scroll_y, vh, lazy_margin(vh));
        self.lazy_images = far;
        if !near.is_empty() {
            prioritize_images_for_viewport(&mut near, |n| boxes.get(&n).copied(), self.scroll_y, vh);
            spawn_image_waves(self.client.clone(), self.wake_tx.clone(), self.navigation_id, self.lazy_options.clone(), near);
        }
    }

    fn mark_a11y_dirty(&mut self) {
        self.a11y_dirty = true;
        if self.a11y_urgent
            || self.a11y_last_emitted.is_none_or(|t| t.elapsed() >= A11Y_THROTTLE)
        {
            self.emit_a11y_snapshot();
        }
    }

    fn next_a11y_wait(&self) -> Option<Duration> {
        if !self.a11y_dirty {
            return None;
        }
        Some(
            self.a11y_last_emitted
                .map(|t| A11Y_THROTTLE.saturating_sub(t.elapsed()))
                .unwrap_or(Duration::ZERO),
        )
    }

    fn flush_pending_a11y(&mut self) {
        if self.a11y_dirty
            && (self.a11y_urgent
                || self.a11y_last_emitted.is_none_or(|t| t.elapsed() >= A11Y_THROTTLE))
        {
            self.emit_a11y_snapshot();
        }
    }

    fn emit_a11y_snapshot(&mut self) {
        self.a11y_dirty = false;
        self.a11y_urgent = false;
        self.a11y_last_emitted = Some(Instant::now());
        let Some(page) = &self.page else { return };
        let title = page.title.as_deref().unwrap_or("");
        let snap = crate::a11y::build_document_snapshot(
            &page.dom,
            self.layout.as_ref(),
            self.scroll_y,
            (0.0, 0.0),
            self.page_scale(),
            self.focus,
            title,
        );
        self.send_event(&RendererToBrowser::A11yTreeUpdated {
            navigation_id: self.navigation_id,
            title: snap.title,
            focus_node: snap.focus_dom_node,
            nodes: snap.nodes,
        });
    }

    fn relayout_and_paint(&mut self) {
        self.mark_full_relayout();
        self.flush_render();
    }

    fn paint_and_present(&mut self) {
        let page_scale = self.page_scale();
        let (Some(page), Some(layout)) = (&self.page, &self.layout) else { return };
        let w = self.width_px.max(1);
        let h = self.height_px.max(1);
        let resized = self.canvas.width != w as usize || self.canvas.height != h as usize;
        self.canvas.resize(w as usize, h as usize);
        let scroll_y_px = (self.scroll_y * page_scale).round() as i32;
        let paint_scroll_y = scroll_y_px as f32 / page_scale;
        let damage = std::mem::take(&mut self.video_damage);
        let mut paint_dmg = self.paint_damage.take();
        let scrolled_els = std::mem::take(&mut self.scrolled_elements);
        let forced_full = std::mem::replace(&mut self.full_paint, false);

        // Compute scoped viewport device rectangles for fast-scrolled inner
        // containers (`overflow: auto/scroll`) so offscreen inner scrolls skip
        // painting and onscreen ones preserve viewport scroll-blitting.
        let mut elem_scroll_rects: Vec<(i32, i32, i32, i32)> = Vec::new();
        let mut elem_scroll_force_full = false;
        if !scrolled_els.is_empty() {
            for node in scrolled_els {
                if layout.fixed_boxes.iter().any(|b| b.node == node) {
                    elem_scroll_force_full = true;
                    break;
                }
                let mut found = false;
                for (b_idx, b) in layout.boxes.iter().enumerate() {
                    if b.node != node {
                        continue;
                    }
                    found = true;
                    if layout.sticky.iter().any(|s| s.boxes.contains(&b_idx)) {
                        elem_scroll_force_full = true;
                        break;
                    }
                    let [bx, by, bw, bh] = b.transformed_border_box();
                    if bw <= 0.0 || bh <= 0.0 {
                        continue;
                    }
                    let x0 = ((bx * page_scale).floor() as i32 - 4).max(0);
                    let y0 = (((by - paint_scroll_y) * page_scale).floor() as i32 - 4).max(0);
                    let x1 = (((bx + bw) * page_scale).ceil() as i32 + 4).min(w as i32);
                    let y1 = (((by + bh - paint_scroll_y) * page_scale).ceil() as i32 + 4).min(h as i32);
                    if x1 > x0 && y1 > y0 {
                        elem_scroll_rects.push((x0, y0, x1 - x0, y1 - y0));
                    }
                }
                if !found || elem_scroll_force_full {
                    elem_scroll_force_full = true;
                    break;
                }
            }
        }

        let prev_scroll_px = self.painted_scroll_y_px;
        let scroll_changed = prev_scroll_px != Some(scroll_y_px);
        let canvas_matches_layout = self.has_painted
            && !resized
            && self.painted_layout_rev == layout.revision
            && self.painted_scale_bits == page_scale.to_bits()
            && self.painted_size == (w, h)
            && self.find_query.is_empty();

        // Pure offscreen inner scroll or sub-device-pixel scroll no-op: nothing
        // on screen changed, so skip repainting and SHM presentation.
        if !forced_full
            && !elem_scroll_force_full
            && canvas_matches_layout
            && !scroll_changed
            && damage.is_empty()
            && paint_dmg.is_none()
            && elem_scroll_rects.is_empty()
        {
            return;
        }

        let perf = perf_enabled();
        let t_paint = Instant::now();
        let preview = self.sidebar.as_ref().and_then(|s| s.picture());
        let pictures = view::PageImages { preview, styles: layout.styles.as_ref(), element_scroll: Some(&self.element_scroll), ..page.pictures() };

        // Fast viewport scroll-blit path: shift preserved pixel rows in place
        // and repaint only the newly exposed strip plus fixed/sticky/backdrop
        // dirty rectangles.
        let mut did_scroll_blit = false;
        let mut full = false;
        let mut layers = None;
        if !forced_full
            && !elem_scroll_force_full
            && canvas_matches_layout
            && scroll_changed
            && damage.is_empty()
            && let Some(old_px) = prev_scroll_px
        {
            let dy_px = scroll_y_px - old_px;
            let old_scroll_y = old_px as f32 / page_scale;
            let mut blit_extra = elem_scroll_rects.clone();
            if let Some(pd) = paint_dmg {
                blit_extra.push(pd);
                blit_extra.push((pd.0, pd.1 - dy_px, pd.2, pd.3));
            }
            if let Some(shifted_video_layers) = self.video.plan_scroll_blit_layers(
                layout,
                &mut self.scaled,
                &page.images,
                page.dom_version,
                dy_px,
                old_scroll_y,
                paint_scroll_y,
                page_scale,
                w as i32,
                h as i32,
            ) && let Some(dirty_rects) = view::plan_scroll_blit(
                layout,
                &mut self.scaled,
                old_scroll_y,
                paint_scroll_y,
                dy_px,
                page_scale,
                w as i32,
                h as i32,
                &blit_extra,
            ) {
                let cw = self.canvas.width;
                let ch = self.canvas.height;
                if dy_px > 0 {
                    let shift = dy_px as usize;
                    self.canvas.pixels.copy_within(shift * cw..ch * cw, 0);
                } else {
                    let shift = (-dy_px) as usize;
                    self.canvas.pixels.copy_within(0..(ch - shift) * cw, shift * cw);
                }
                self.scaled.clear_placed();
                self.scaled.holes.clear();
                let mut backdrop_hit_video = false;
                for rect in dirty_rects {
                    self.canvas.set_limit(Some(rect));
                    view::paint_viewport(&mut self.canvas, &mut self.fonts, layout, &pictures, &mut self.scaled, paint_scroll_y, page_scale, 0);
                    if let Some(ref shifted) = shifted_video_layers
                        && !self.scaled.backdrop_over_holes.is_empty()
                        && shifted.iter().any(|(_, r, _)| {
                            self.scaled.backdrop_over_holes.iter().any(|b| {
                                r.0.max(b.0) < (r.0 + r.2).min(b.0 + b.2) && r.1.max(b.1) < (r.1 + r.3).min(b.1 + b.3)
                            })
                        })
                    {
                        backdrop_hit_video = true;
                        break;
                    }
                }
                self.canvas.set_limit(None);
                if !backdrop_hit_video {
                    if let Some(shifted) = shifted_video_layers {
                        self.scaled.punch.retain(|n| shifted.iter().any(|&(sn, _, _)| sn == *n));
                        layers = Some(shifted);
                    }
                    did_scroll_blit = true;
                }
            }
        }

        if !did_scroll_blit {
            if !elem_scroll_force_full && !scroll_changed && !elem_scroll_rects.is_empty() {
                for r in elem_scroll_rects {
                    extend_damage(&mut paint_dmg, r);
                }
            }
            full = forced_full
                || elem_scroll_force_full
                || !self.has_painted
                || resized
                || scroll_changed
                || (damage.is_empty() && paint_dmg.is_none());
            let region = if full {
                None
            } else {
                let mut rects: Vec<_> = damage.iter().filter_map(|&n| self.animated_image_device_rect(n)).collect();
                if let Some(pd) = paint_dmg {
                    rects.push(pd);
                }
                let Some(&first) = rects.first() else {
                    // Video is scrolled completely out of the viewport: nothing to paint.
                    return;
                };
                let union = rects.iter().fold(first, |(x, y, rw, rh), &(x1, y1, w1, h1)| {
                    let (x0, y0) = (x.min(x1), y.min(y1));
                    (x0, y0, (x + rw).max(x1 + w1) - x0, (y + rh).max(y1 + h1) - y0)
                });
                match view::expand_partial_damage_for_backdrops(
                    layout,
                    &mut self.scaled,
                    union,
                    paint_scroll_y,
                    page_scale,
                    w as i32,
                    h as i32,
                ) {
                    Some(expanded) => Some(expanded),
                    None => {
                        full = true;
                        None
                    }
                }
            };
            if let Some(rect) = region {
                self.canvas.set_limit(Some(rect));
            }
            // Videos the browser draws: leave holes for them (a whole paint
            // decides which; a partial one keeps the holes it has). Overlays like
            // captions, hover controls, and rounded corners composite over the GPU
            // video via premultiplied alpha in the top byte of `Canvas::pixels`;
            // only `backdrop-filter` overlapping a hole falls back to software.
            if full {
                self.scaled.punch = if self.video.enabled {
                    let sw = &self.video.software_dom_version;
                    page.images
                        .iter()
                        .filter(|(n, p)| video_planes(p).is_some() && sw.get(n).is_none_or(|&v| v != page.dom_version))
                        .map(|(&n, _)| n)
                        .collect()
                } else {
                    Default::default()
                };
            }
            self.scaled.holes.clear();
            view::paint_viewport(&mut self.canvas, &mut self.fonts, layout, &pictures, &mut self.scaled, paint_scroll_y, page_scale, 0);
            if !full && self.video.needs_layer_update(&self.scaled) {
                // Discard the partial pass before it can be presented. Rebuild
                // all clips and publish pictures, layers and canvas together.
                if debug_video_overlay() {
                    eprintln!("[video-overlay] partial paint needs a new video layer");
                }
                self.canvas.set_limit(None);
                self.full_paint = true;
                return self.paint_and_present();
            }
            if !self.find_query.is_empty() {
                let matches = Self::find_matches_in(layout, &mut self.fonts, &self.find_query);
                if !matches.is_empty() {
                    let current = self.find_index % matches.len();
                    view::paint_highlights_at(&mut self.canvas, &matches, current, paint_scroll_y, self.scale, page_scale, 0.0);
                }
            }
            if full && !self.scaled.punch.is_empty() {
                // Normal translucent/opaque overlays (captions, hover controls,
                // rounded corners) composite in hardware on the GPU via the top-byte
                // inv_alpha channel. Only `backdrop-filter` reading pixels from a
                // hole requires painting that video in software.
                let covered: Vec<(NodeId, (i32, i32, i32, i32))> = if self.scaled.backdrop_over_holes.is_empty() {
                    Vec::new()
                } else {
                    self.scaled
                        .holes
                        .iter()
                        .filter(|(_, r, _)| {
                            self.scaled.backdrop_over_holes.iter().any(|b| {
                                r.0.max(b.0) < (r.0 + r.2).min(b.0 + b.2) && r.1.max(b.1) < (r.1 + r.3).min(b.1 + b.3)
                            })
                        })
                        .map(|&(n, r, _)| (n, r))
                        .collect()
                };
                if debug_video_overlay() {
                    eprintln!(
                        "[video-overlay] punch {:?} holes {:?} backdrop_covered {:?}",
                        self.scaled.punch,
                        self.scaled.holes.iter().map(|h| (h.0, h.1)).collect::<Vec<_>>(),
                        covered.iter().map(|c| c.0).collect::<Vec<_>>(),
                    );
                }
                if !covered.is_empty() {
                    let mut union = covered[0].1;
                    for &(n, r) in &covered {
                        self.scaled.punch.remove(&n);
                        self.video.software_dom_version.insert(n, page.dom_version);
                        let x0 = union.0.min(r.0);
                        let y0 = union.1.min(r.1);
                        union = (x0, y0, (union.0 + union.2).max(r.0 + r.2) - x0, (union.1 + union.3).max(r.1 + r.3) - y0);
                    }
                    self.scaled.holes.retain(|h| !covered.iter().any(|c| c.0 == h.0));
                    self.canvas.set_limit(Some(union));
                    view::paint_viewport(&mut self.canvas, &mut self.fonts, layout, &pictures, &mut self.scaled, paint_scroll_y, page_scale, 0);
                }
                layers = Some(std::mem::take(&mut self.scaled.holes));
            } else if full && self.video.enabled {
                layers = Some(Vec::new());
            }
            self.canvas.set_limit(None);
        }
        self.has_painted = true;
        if self.find_query.is_empty() {
            self.painted_scroll_y_px = Some(scroll_y_px);
            self.painted_layout_rev = layout.revision;
            self.painted_scale_bits = page_scale.to_bits();
            self.painted_size = (w, h);
        } else {
            self.painted_scroll_y_px = None;
        }
        let (bg, doc_height, dom_version) = (layout.background, layout.height, page.dom_version);
        let paint_took_ms = t_paint.elapsed().as_secs_f64() * 1000.0;
        self.perf_diag.paints += 1;
        self.perf_diag.paint_ms += paint_took_ms;
        self.perf_diag.last_paint_ms = paint_took_ms;
        self.perf_diag.last_full_paint = full;
        if perf {
            self.perf.paints += 1;
            self.perf.paint_ms += paint_took_ms;
        }
        // The browser gets the videos' pictures, then where they show, and
        // then the frame they show over.
        if let Some(holes) = layers {
            let mut shown = HashMap::new();
            let mut saved_layers = Vec::with_capacity(holes.len());
            let mut list = Vec::with_capacity(holes.len());
            for (node, rect, full) in holes {
                if shown.contains_key(&node) || self.send_video_picture(node) {
                    shown.insert(node, full);
                    saved_layers.push((node, rect, full));
                    list.push(slop_ipc::VideoLayer { node: node as u64, rect: [rect.0, rect.1, rect.2, rect.3], full });
                }
            }
            self.video.shown = shown;
            self.video.layers = saved_layers;
            self.send_event(&RendererToBrowser::VideoLayers { navigation_id: self.navigation_id, layers: list });
        }
        // Report active OOPIF viewport rectangles so the browser process can
        // composite child OOPIF surfaces directly and route input directly to them.
        if let Some(layout) = &self.layout {
            let oopif_nodes: Vec<(u64, NodeId)> = self
                .oopifs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .locals
                .iter()
                .map(|(&fid, local)| (fid, local.node))
                .collect();
            let mut oopif_layers = Vec::with_capacity(oopif_nodes.len());
            let page_scale = self.page_scale();
            let vw_px = w as i32;
            let vh_px = h as i32;
            for (frame_id, node) in oopif_nodes {
                let geom = layout
                    .fixed_boxes
                    .iter()
                    .find(|b| b.node == node)
                    .map(|b| (b.x, b.y, b.w, b.h))
                    .or_else(|| {
                        layout
                            .boxes
                            .iter()
                            .find(|b| b.node == node)
                            .map(|b| (b.x, b.y - self.scroll_y, b.w, b.h))
                    });
                let Some((bx, by, bw, bh)) = geom else { continue };
                if bw <= 0.0 || bh <= 0.0 {
                    continue;
                }
                let rx = (bx * page_scale).round() as i32;
                let ry = (by * page_scale).round() as i32;
                let rw = (bw * page_scale).round() as i32;
                let rh = (bh * page_scale).round() as i32;
                let cx0 = rx.clamp(0, vw_px);
                let cy0 = ry.clamp(0, vh_px);
                let cx1 = (rx + rw).clamp(0, vw_px);
                let cy1 = (ry + rh).clamp(0, vh_px);
                oopif_layers.push(slop_ipc::OopifLayer {
                    frame_id,
                    rect: [rx, ry, rw, rh],
                    clip: [cx0, cy0, (cx1 - cx0).max(0), (cy1 - cy0).max(0)],
                    css_rect: [bx, by, bw, bh],
                });
            }
            self.send_event(&RendererToBrowser::OopifLayers {
                navigation_id: self.navigation_id,
                layers: oopif_layers,
            });
        }

        let t_shm = Instant::now();
        let byte_len = (w as usize) * (h as usize) * 4;
        let slot_idx = self.next_shm_slot;
        self.next_shm_slot = 1 - self.next_shm_slot;

        let needs_alloc = self.shm_slots[slot_idx].as_ref().is_none_or(|(_, r, _)| r.len() != byte_len);
        if needs_alloc {
            let Ok(region) = ShmRegion::create(byte_len) else { return };
            let id = self.next_shm_id;
            self.next_shm_id += 1;
            self.shm_slots[slot_idx] = Some((id, region, false));
        }
        let Some((shm_id, region, sent)) = self.shm_slots[slot_idx].as_mut() else { return };
        let dst = region.as_mut_slice();
        // Copy `Canvas::pixels` (`u32` in native LE order) directly into ShmRegion.
        #[cfg(target_endian = "little")]
        {
            let src_bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(self.canvas.pixels.as_ptr().cast::<u8>(), self.canvas.pixels.len() * 4)
            };
            let n = dst.len().min(src_bytes.len());
            dst[..n].copy_from_slice(&src_bytes[..n]);
        }
        #[cfg(not(target_endian = "little"))]
        for (chunk, &px) in dst.chunks_exact_mut(4).zip(self.canvas.pixels.iter()) {
            chunk.copy_from_slice(&px.to_le_bytes());
        }
        let shm_took_ms = t_shm.elapsed().as_secs_f64() * 1000.0;
        self.perf_diag.shm_ms += shm_took_ms;
        if perf {
            self.perf.shm_ms += shm_took_ms;
        }
        let msg = RendererToBrowser::FrameReady {
            navigation_id: self.navigation_id,
            shm_id: *shm_id,
            #[cfg(windows)]
            shm_name: if !*sent { Some(region.name().to_string()) } else { None },
            #[cfg(unix)]
            shm_name: None,
            width: w,
            height: h,
            scroll_y: self.scroll_y,
            doc_height,
            dom_version,
            background_rgb: [bg.r, bg.g, bg.b],
        };
        let bytes = msg.to_bytes();
        #[cfg(unix)]
        if !*sent {
            if self.tx.push_with_fd(tags::RENDERER_TO_BROWSER, &bytes, region.raw_fd()).is_ok() {
                *sent = true;
            }
            return;
        }
        #[cfg(windows)]
        {
            *sent = true;
        }
        let _ = self.tx.push(tags::RENDERER_TO_BROWSER, &bytes);
    }

    fn clear_document_input(&mut self) {
        self.input_seq = 0;
        self.pending_edits.clear();
        self.text_changed = false;
        self.pending_hints = script::UiMutationHints::default();
        self.focus = None;
        self.pointer_over = None;
        self.hovered_node = None;
        self.active_node = None;
        self.press_node = None;
        self.element_scroll.clear();
    }

    /// Input can still hit the outgoing document while a load is in flight.
    /// A preview and the scripts' document also have separate node arenas,
    /// even when the navigation id and some node numbers happen to match.
    /// Keep the pointer coordinates and resolve them against the new layout.
    fn show_document(&mut self, page: Page, live: bool) {
        self.show_document_with_prev_fonts(page, live, &[]);
    }

    fn show_document_with_prev_fonts(&mut self, page: Page, live: bool, prev_fonts: &[crate::WebFont]) {
        self.clear_document_input();
        self.layout = None;
        self.container_sizes.2.clear();
        self.pending_script_containers.1.clear();
        self.prepared_sheets = None;
        self.sheets_version += 1;
        // Skip re-parsing identical web fonts already registered by the
        // preview so we keep the decoded faces and glyph/shaping cache warm.
        if prev_fonts.is_empty() {
            register_fonts(&mut self.fonts, &page);
        } else {
            let new_fonts: Vec<_> = page
                .web_fonts
                .iter()
                .filter(|f| !prev_fonts.iter().any(|p| p.family == f.family && p.bold == f.bold && p.italic == f.italic && p.data == f.data))
                .cloned()
                .collect();
            if !new_fonts.is_empty() {
                crate::register_web_fonts(&mut self.fonts, &new_fonts);
            }
        }
        // A preview has its own DOM. Start a fresh clock when installing
        // the document, unless the load settle phase already handed off a
        // timeline with active transitions/before-change styles.
        if self.preview_nav.is_none() && page.timeline.borrow().is_none() {
            *page.timeline.borrow_mut() = Some((Instant::now(), slop_style::Animations::new()));
        }
        self.page = Some(page);
        self.live = live;
        // Deferred focus belongs to the incoming script DOM, never its preview.
        if self.preview_nav.is_none()
            && let Some(node) = self.deferred_focus.take()
            && self.script_dom_shown(node)
        {
            self.focus = Some(node);
            self.sync_dom_interactive_state();
        }
        self.relayout_and_paint();
        if let Some(node) = self.focus {
            self.scroll_node_into_view(node);
        }
        let (x, y) = self.cursor_css;
        if x >= 0.0 && y >= 0.0 {
            let hit = self.update_pointer_target(x, y);
            if self.live {
                self.pointer_over_changed(hit, x, y, 0);
            }
        }
    }

    fn start_navigation(
        &mut self,
        navigation_id: u64,
        url_str: String,
        reload: bool,
        hard: bool,
        post: Option<(String, Vec<u8>)>,
        initiator: Option<String>,
    ) {
        self.navigation_id = navigation_id;
        self.preview_nav = None;
        self.sidebar = None;
        self.deferred_focus = None;
        // Dropping the old sender ends the previous page's script thread.
        self.page_events = None;
        self.live = false;
        self.clear_document_input();
        self.find_query.clear();
        self.find_index = 0;
        self.scroll_y = 0.0;
        self.pending_scroll_to = None;
        self.lazy_images.clear();
        self.lazy_checked_at = None;
        self.scaled = view::ScaledImages::default();
        self.fonts.clear_web_fonts();
        self.prepared_sheets = None;
        self.ancestor_pseudo = None;
        self.a11y_last_emitted = None;
        self.a11y_dirty = false;
        self.a11y_urgent = true;
        self.kept_styles = None;
        self.layout_dirty = LayoutDirty::Clean;
        self.needs_paint = false;
        self.full_paint = true;
        self.has_painted = false;
        self.video_damage.clear();
        self.paint_damage = None;
        self.painted_scroll_y_px = None;
        self.scrolled_elements.clear();
        self.video.clear_shown();
        self.video.software_dom_version.clear();
        self.video.rings.clear();
        let url = match Url::parse(&url_str) {
            Ok(u) => u,
            Err(e) => {
                self.send_event(&RendererToBrowser::LoadFinished {
                    navigation_id,
                    ok: false,
                    error: Some(format!("Ogiltig adress: {e}")),
                    live: false,
                    title: None,
                    final_url: url_str,
                    scripts_emptied: false,
                });
                return;
            }
        };

        self.perf_diag = RendererPerfDiag::default();
        if let Ok(mut sp) = self.script_perf.lock() {
            *sp = ScriptPerfDiag::default();
        }
        let script_perf = Arc::clone(&self.script_perf);
        let client = self.client.clone();
        let wake = self.wake_tx.clone();
        let tx = self.tx.clone();
        let scripts = self.scripts_enabled;
        let viewport = self.viewport_css();
        self.script_viewport = viewport;
        let session = self.session_id;
        let initiator_url = initiator.and_then(|s| Url::parse(&s).ok());

        let progress_wake = wake.clone();
        let progress: ProgressFn = Arc::new(move |stage, done| {
            let _ = progress_wake.send(RendererWake::Progress { navigation_id, stage, done });
        });
        let preview_wake = wake.clone();
        let preview_client = client.clone();
        let preview: PreviewFn = Arc::new(move |page, pictures, options| {
            // `load()` records `pictures` in `image_sources` before calling `preview`,
            // so those initial HTML `<img>` elements will NOT reappear in
            // `Loaded::pending_images` — start fetching them immediately in waves!
            let (pictures, lazy) = split_lazy_images(&page.dom, pictures, scripts);
            if preview_wake.send(RendererWake::Preview { navigation_id, page }).is_ok() {
                defer_lazy_images(&preview_wake, navigation_id, lazy, options);
                spawn_image_waves(preview_client.clone(), preview_wake.clone(), navigation_id, options.clone(), pictures);
            }
        });

        let (ev_tx, ev_rx) = mpsc::channel();
        let script_wake_tx = ev_tx.clone();
        self.page_events = Some(ev_tx);

        let how = LoadOptions {
            reload,
            scripts,
            viewport,
            post,
            wait: Wait::None,
            frames: true,
            window: true,
            progress: Some(progress),
            preview: Some(preview),
            video_threads: true,
            initiator: initiator_url,
            frame: false,
            hard,
        };

        spawn_script_thread(move || {
            let load_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                script::set_thread_storage_session(session);
                load(&client, &url, how)
            }))
            .unwrap_or_else(|payload| Err(format!("Renderern kraschade under laddning: {}", panic_message(payload))));

            match load_result {
                Ok(Loaded { download: Some((name, body)), .. }) => {
                    let _ = wake.send(RendererWake::Downloaded { navigation_id, url, name, body });
                }
                Ok(mut loaded) => {
                    let mut host = loaded.host.take();
                    let handoff_timeline = host.as_mut().and_then(|h| h.take_headless_animations());
                    let shown = Page {
                        url: loaded.page.url.clone(),
                        base: loaded.page.base.clone(),
                        dom: loaded.page.dom.clone(),
                        sheets: loaded.page.sheets.clone(),
                        title: loaded.page.title.clone(),
                        images: std::mem::take(&mut loaded.page.images),
                        backgrounds: std::mem::take(&mut loaded.page.backgrounds),
                        web_fonts: std::mem::take(&mut loaded.page.web_fonts),
                        timeline: std::cell::RefCell::new(handoff_timeline),
                        dom_version: loaded.page.dom_version,
                        custom_highlights: std::mem::take(&mut loaded.page.custom_highlights),
                        svg_rules: std::cell::OnceCell::new(),
                        uses_cq_sheets: std::cell::Cell::new(None),
                    };
                    let already_fonts: Vec<(String, bool, bool)> = shown.web_fonts.iter().map(|f| (f.family.clone(), f.bold, f.italic)).collect();
                    let bg_dom = loaded.page.dom.clone();
                    let bg_sheets = loaded.page.sheets.clone();
                    let bg_sheet_urls = loaded.sheet_urls.clone();
                    let bg_url = loaded.page.url.clone();
                    let bg_base = loaded.page.base.clone();
                    let bg_csp = loaded.csp.clone();
                    let final_url = shown.url.to_string();
                    let live = host.as_ref().is_some_and(|h| h.is_live());
                    let (pending_images, lazy_images) = split_lazy_images(&loaded.page.dom, std::mem::take(&mut loaded.pending_images), scripts);
                    let opts = loaded.options.clone();
                    let scripts_emptied = loaded.scripts_emptied;
                    let sidebar = crate::youtube::Sidebar::new(&shown.url, loaded.csp.clone()).map(Box::new);
                    if wake.send(RendererWake::Loaded { navigation_id, result: Ok(shown), live, final_url, scripts_emptied, sidebar }).is_err() {
                        return;
                    }
                    // Fetch deferred <img> pictures (both raster and SVG) in
                    // waves via the brokered client so on-screen and upcoming
                    // thumbnails show immediately while off-screen images
                    // preload in the background.
                    defer_lazy_images(&wake, navigation_id, lazy_images, &opts);
                    if !pending_images.is_empty() {
                        spawn_image_waves(client.clone(), wake.clone(), navigation_id, opts.clone(), pending_images);
                    }
                    // Fetch deferred CSS background images and any @font-face
                    // web fonts not already loaded during the initial fetch
                    // (e.g. stylesheets added by scripts or slow uncached fonts
                    // on static pages).
                    {
                        if has_missing_web_fonts(&bg_sheets, &bg_sheet_urls, &already_fonts) {
                            let bg_client = client.clone();
                            let bg_wake = wake.clone();
                            let bg_opts = opts.clone();
                            let bg_sheets_f = bg_sheets.clone();
                            let bg_url_f = bg_url.clone();
                            let bg_csp_f = bg_csp.clone();
                            std::thread::spawn(move || {
                                let fonts = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    fetch_missing_web_fonts(&bg_client, &bg_sheets_f, &bg_sheet_urls, &bg_url_f, &bg_opts, &bg_csp_f, &already_fonts)
                                }))
                                .unwrap_or_default();
                                if !fonts.is_empty() {
                                    let _ = bg_wake.send(RendererWake::FontsReady { navigation_id, fonts });
                                }
                            });
                        }
                        let bg_client = client.clone();
                        let bg_wake = wake.clone();
                        let bg_opts = opts.clone();
                        std::thread::spawn(move || {
                            let backgrounds = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                fetch_backgrounds(&bg_client, &bg_dom, &bg_sheets, &bg_url, &bg_base, &bg_opts, viewport, &bg_csp)
                            }))
                            .unwrap_or_default();
                            if !backgrounds.is_empty() {
                                let _ = bg_wake.send(RendererWake::BackgroundsReady { navigation_id, backgrounds });
                            }
                        });
                    }
                    if live {
                        loaded.host = host;
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            serve_renderer_scripts(loaded, ev_rx, script_wake_tx, wake.clone(), tx, client, navigation_id, script_perf);
                        }));
                    }
                }
                Err(msg) => {
                    let _ = wake.send(RendererWake::Loaded {
                        navigation_id,
                        result: Err(msg),
                        live: false,
                        final_url: url.to_string(),
                        scripts_emptied: false,
                        sidebar: None,
                    });
                }
            }
        });
    }

    fn hit_node(&self, x_css: f32, y_css: f32) -> Option<NodeId> {
        let layout = self.layout.as_ref()?;
        layout.element_at_viewport(x_css, y_css, self.scroll_y)
    }

    fn hit_link(&self, x_css: f32, y_css: f32) -> Option<NodeId> {
        let layout = self.layout.as_ref()?;
        if let Some(link) = layout.link_at_viewport(x_css, y_css, self.scroll_y) {
            return Some(link);
        }
        let node = layout.element_at_viewport(x_css, y_css, self.scroll_y)?;
        let dom = &self.page.as_ref()?.dom;
        std::iter::successors(Some(node), |&n| dom.parent(n))
            .find(|&n| dom.element(n).is_some_and(|e| e.is_html("a") && e.attr("href").is_some()))
    }

    fn frame_at(&self, x_css: f32, y_css: f32) -> Option<(NodeId, f32, f32)> {
        if !self.live {
            return None;
        }
        let node = self.hit_node(x_css, y_css)?;
        let page = self.page.as_ref()?;
        if !page.dom.element(node).is_some_and(|e| e.is_html("iframe")) || !page.images.contains_key(&node) {
            return None;
        }
        let layout = self.layout.as_ref()?;
        let (bx, by) = layout
            .fixed_boxes
            .iter()
            .find(|b| b.node == node)
            .map(|b| (b.x, b.y))
            .or_else(|| layout.boxes.iter().find(|b| b.node == node).map(|b| (b.x, b.y - self.scroll_y)))?;
        let inset = layout
            .styles
            .as_ref()
            .and_then(|styles| {
                styles.get(node)?.as_ref().map(|st| {
                    (st.border_width[3] + st.padding[3].resolve(0.0), st.border_width[0] + st.padding[0].resolve(0.0))
                })
            })
            .unwrap_or((0.0, 0.0));
        Some((node, x_css - bx - inset.0, y_css - by - inset.1))
    }

    /// Compute the minimal set of subtree roots whose `:hover`/`:active` state
    /// changed when transitioning from `old` to `new` (highest ancestor of `old`
    /// not containing `new`, plus highest ancestor of `new` not containing `old`).
    fn interactive_dirty_roots(dom: &slop_html::Document, old: Option<NodeId>, new: Option<NodeId>) -> Vec<NodeId> {
        let highest_exclusive = |node: NodeId, other: Option<NodeId>| -> Option<NodeId> {
            let mut cur = node;
            let mut best = None;
            loop {
                if other.is_some_and(|o| dom.is_ancestor_or_self(cur, o)) {
                    break;
                }
                if dom.element(cur).is_some() {
                    best = Some(cur);
                }
                match dom.parent(cur) {
                    Some(p) if p != slop_html::Document::ROOT => cur = p,
                    _ => break,
                }
            }
            best
        };
        let mut roots = Vec::with_capacity(2);
        if let Some(o) = old
            && let Some(r) = highest_exclusive(o, new)
        {
            roots.push(r);
        }
        if let Some(n) = new
            && let Some(r) = highest_exclusive(n, old)
            && !roots.contains(&r)
        {
            roots.push(r);
        }
        roots
    }

    fn lowest_common_ancestor(dom: &slop_html::Document, a: NodeId, b: NodeId) -> NodeId {
        if a == b {
            return a;
        }
        let mut cur = Some(a);
        while let Some(n) = cur {
            if dom.is_ancestor_or_self(n, b) {
                return n;
            }
            cur = dom.parent(n);
        }
        b
    }

    /// Whether the page shown is the DOM the page's scripts run on, so that
    /// node ids they send name its nodes. While a navigation shows its
    /// preview (the server's markup, parsed without scripts), and after the
    /// scripts' DOM was replaced by that markup (`scripts_emptied`), their
    /// ids name nodes of another tree, and may be past its end.
    fn script_dom_shown(&self, node: NodeId) -> bool {
        self.live && self.preview_nav.is_none() && self.page.as_ref().is_some_and(|p| node < p.dom.nodes.len())
    }

    /// Focus `node` because the page's scripts moved focus there.
    fn apply_script_focus(&mut self, node: NodeId) {
        if !self.script_dom_shown(node) {
            self.deferred_focus = Some(node);
            return;
        }
        let old = self.focus;
        self.focus = Some(node);
        self.a11y_urgent = true;
        self.sync_dom_interactive_state();
        self.scroll_node_into_view(node);
        let mut dirty = vec![node];
        if let Some(prev) = old
            && prev != node
            && self.page.as_ref().is_some_and(|p| prev < p.dom.nodes.len())
        {
            dirty.push(prev);
        }
        self.mark_subtrees(dirty);
    }

    /// Pruned version of `interactive_dirty_roots` that consults `PreparedSheets`
    /// so giant containers without `:hover`/`:active` rules (`#primary`,
    /// `#secondary`, `ytd-rich-grid-row`, `<html>`) are not dirtied when the
    /// pointer moves across them. Returns `None` if an unindexed `:has()` rule
    /// requires a full relayout.
    fn interactive_dirty_roots_pruned(
        dom: &slop_html::Document,
        p: &slop_style::PreparedSheets,
        anc_pseudo: &AncestorPseudoIndex,
        old: Option<NodeId>,
        new: Option<NodeId>,
        is_hover: bool,
    ) -> Option<Vec<NodeId>> {
        let mut roots = Vec::with_capacity(4);
        let mut scan_chain = |node: NodeId, other: Option<NodeId>| -> bool {
            let mut cur = node;
            let mut best: Option<NodeId> = None;
            let mut shallow_candidates: Vec<NodeId> = Vec::new();
            loop {
                if other.is_some_and(|o| dom.is_ancestor_or_self(cur, o)) {
                    break;
                }
                if dom.element(cur).is_some() {
                    let matches_pseudo = if is_hover {
                        p.may_match_hover(dom, cur)
                    } else {
                        p.may_match_active(dom, cur)
                    };
                    if matches_pseudo {
                        if anc_pseudo.may_match(dom, cur, is_hover) {
                            best = Some(cur);
                        } else {
                            // Subject-only :hover/:active rule: restyle `cur`
                            // shallowly so its subtree is only walked if `cur`'s
                            // own ComputedStyle actually changes, avoiding
                            // escalating a small card hover to `<html>`/giant
                            // containers when `other` is `None` (toolbar exit).
                            shallow_candidates.push(cur);
                        }
                    }
                    let reach = p.sibling_pseudo_reach(dom, cur);
                    if reach > 0
                        && let Some(parent) = dom.parent(cur)
                    {
                        let kids = dom.children(parent);
                        if let Some(pos) = kids.iter().position(|&k| k == cur) {
                            for &sib in &kids[pos + 1..] {
                                if dom.element(sib).is_some() {
                                    if !roots.contains(&sib) {
                                        roots.push(sib);
                                    }
                                    if reach == 1 {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if !p.collect_has_for_pointer(dom, cur, is_hover, &mut roots) {
                        return false;
                    }
                }
                match dom.parent(cur) {
                    Some(parent) if parent != slop_html::Document::ROOT => cur = parent,
                    _ => break,
                }
            }
            if let Some(b) = best
                && !roots.contains(&b)
            {
                roots.push(b);
            }
            for s in shallow_candidates {
                if best.is_some_and(|b| dom.is_ancestor_or_self(b, s)) {
                    continue;
                }
                let tagged = s | slop_style::SHALLOW_ROOT;
                if !roots.contains(&tagged) && !roots.contains(&s) {
                    roots.push(tagged);
                }
            }
            true
        };
        if let Some(o) = old
            && !scan_chain(o, new)
        {
            return None;
        }
        if let Some(n) = new
            && !scan_chain(n, old)
        {
            return None;
        }
        Some(roots)
    }

    fn track_sidebar(&mut self, hit: Option<NodeId>) {
        if let (Some(sidebar), Some(page)) = (&mut self.sidebar, &self.page)
            && let Some(node) = sidebar.pointer(&page.url, &page.dom, hit)
        {
            self.damage_thumbnail(node);
        }
    }

    fn damage_thumbnail(&mut self, node: NodeId) {
        self.scaled.forget_node_pixels(node);
        if let Some(rect) = self.animated_image_device_rect(node) {
            extend_damage(&mut self.paint_damage, rect);
            self.needs_paint = true;
        }
    }

    fn tick_sidebar(&mut self) {
        let now = Instant::now();
        if self.sidebar.as_ref().and_then(|s| s.wait(now)) != Some(Duration::ZERO) {
            return;
        }
        // Scrolling, card recycling, or the site's own overlay can move
        // under a stationary pointer between the request and its response.
        let hit = self.hit_node(self.cursor_css.0, self.cursor_css.1);
        self.track_sidebar(hit);
        let (Some(sidebar), Some(page)) = (&mut self.sidebar, &self.page) else { return };
        let (damage, fetch) = sidebar.tick(&page.url, now);
        if let Some(node) = damage {
            self.damage_thumbnail(node);
        }
        if let Some(job) = fetch {
            let client = self.client.clone();
            let wake = self.wake_tx.clone();
            let navigation_id = self.navigation_id;
            std::thread::spawn(move || {
                let result = job.run(&client);
                let _ = wake.send(RendererWake::Storyboard { navigation_id, video: job.video, result });
            });
        }
    }

    fn ensure_ancestor_pseudo(&mut self) {
        let valid = self
            .ancestor_pseudo
            .as_ref()
            .is_some_and(|(nav, ver, _)| *nav == self.navigation_id && *ver == self.sheets_version);
        if !valid
            && let Some(page) = &self.page
        {
            let idx = AncestorPseudoIndex::build(&page.sheets);
            self.ancestor_pseudo = Some((self.navigation_id, self.sheets_version, idx));
        }
    }

    fn set_hovered_node(&mut self, next: Option<NodeId>) {
        self.track_sidebar(next);
        if self.hovered_node == next {
            return;
        }
        let old = self.hovered_node;
        self.hovered_node = next;
        self.ensure_ancestor_pseudo();
        let prepared = self
            .prepared_sheets
            .as_ref()
            .filter(|(nav, ver, _)| *nav == self.navigation_id && *ver == self.sheets_version)
            .map(|(_, _, p)| p);
        let anc_pseudo = self
            .ancestor_pseudo
            .as_ref()
            .filter(|(nav, ver, _)| *nav == self.navigation_id && *ver == self.sheets_version)
            .map(|(_, _, a)| a);
        let dirty = if let Some(page) = &mut self.page {
            page.dom.hovered_node = next;
            if let (Some(p), Some(a)) = (prepared, anc_pseudo) {
                Self::interactive_dirty_roots_pruned(&page.dom, p, a, old, next, true)
            } else {
                Some(Self::interactive_dirty_roots(&page.dom, old, next))
            }
        } else {
            Some(Vec::new())
        };
        match dirty {
            None => self.mark_full_relayout(),
            Some(roots) if !roots.is_empty() => self.mark_subtrees(roots),
            Some(_) => {}
        }
    }

    fn set_active_node(&mut self, next: Option<NodeId>) {
        if self.active_node == next {
            return;
        }
        let old = self.active_node;
        self.active_node = next;
        self.ensure_ancestor_pseudo();
        let prepared = self
            .prepared_sheets
            .as_ref()
            .filter(|(nav, ver, _)| *nav == self.navigation_id && *ver == self.sheets_version)
            .map(|(_, _, p)| p);
        let anc_pseudo = self
            .ancestor_pseudo
            .as_ref()
            .filter(|(nav, ver, _)| *nav == self.navigation_id && *ver == self.sheets_version)
            .map(|(_, _, a)| a);
        let dirty = if let Some(page) = &mut self.page {
            page.dom.active_node = next;
            if let (Some(p), Some(a)) = (prepared, anc_pseudo) {
                Self::interactive_dirty_roots_pruned(&page.dom, p, a, old, next, false)
            } else {
                Some(Self::interactive_dirty_roots(&page.dom, old, next))
            }
        } else {
            Some(Vec::new())
        };
        match dirty {
            None => self.mark_full_relayout(),
            Some(roots) if !roots.is_empty() => self.mark_subtrees(roots),
            Some(_) => {}
        }
    }

    fn sync_dom_interactive_state(&mut self) {
        if let Some(page) = &mut self.page {
            page.dom.hovered_node = self.hovered_node;
            page.dom.active_node = self.active_node;
            page.dom.focused_node = self.focus;
        }
    }

    fn next_css_frame(&self) -> Option<Duration> {
        let page = self.page.as_ref()?;
        let timeline = page.timeline.borrow();
        let (origin, animations) = timeline.as_ref()?;
        if !animations.is_active() {
            return None;
        }
        let since_sample = origin.elapsed().saturating_sub(Duration::from_secs_f64(animations.now / 1000.0));
        let in_view = match self.layout.as_ref() {
            None => true,
            Some(layout) => {
                let moving: HashSet<NodeId> = animations.moving_nodes().collect();
                if moving.is_empty() {
                    false
                } else {
                    let (vw, vh) = self.viewport_css();
                    let top = self.scroll_y;
                    let bottom = top + vh;
                    let hits_rect = |[x, y, w, h]: [f32; 4], fixed: bool| {
                        let (y0, y1) = if fixed { (0.0, vh) } else { (top, bottom) };
                        x + w >= 0.0 && x <= vw && y + h >= y0 && y <= y1
                    };
                    let mut has_box: HashSet<NodeId> = HashSet::new();
                    let mut visible = false;
                    'scan: for (boxes, fixed) in [(&layout.boxes, false), (&layout.fixed_boxes, true)] {
                        for b in boxes {
                            if moving.contains(&b.node) {
                                if hits_rect(b.border_box(), fixed)
                                    || hits_rect(b.transformed_border_box(), fixed)
                                {
                                    visible = true;
                                    break 'scan;
                                }
                                has_box.insert(b.node);
                            }
                        }
                    }
                    if !visible && has_box.len() < moving.len() {
                        'ancestors: for &node in &moving {
                            if has_box.contains(&node) {
                                continue;
                            }
                            let mut cur = page.dom.parent(node);
                            while let Some(id) = cur {
                                let mut found = false;
                                for (boxes, fixed) in [(&layout.boxes, false), (&layout.fixed_boxes, true)] {
                                    for b in boxes.iter().filter(|b| b.node == id) {
                                        found = true;
                                        if hits_rect(b.border_box(), fixed)
                                            || hits_rect(b.transformed_border_box(), fixed)
                                        {
                                            visible = true;
                                            break 'ancestors;
                                        }
                                    }
                                }
                                if found {
                                    break;
                                }
                                cur = page.dom.parent(id);
                            }
                        }
                    }
                    visible
                }
            }
        };
        if in_view {
            Some(Duration::from_millis(16).saturating_sub(since_sample))
        } else {
            animations.next_event_in().map(|d| d.saturating_sub(since_sample))
        }
    }

    /// Zero-restyle, zero-relayout animation step for multiprocess rendering:
    /// when no DOM/style mutation is pending and every active CSS animation or
    /// transition only animates `transform` / `opacity` mid-flight, sample the
    /// compositor tracks directly and patch `self.layout.items` in place.
    fn try_compositor_animation_step(&mut self, page_scale: f32) -> bool {
        if self.layout_dirty != LayoutDirty::Clean
            || self.layout.is_none()
            || !self.pending_hints.leaf_text_nodes.is_empty()
            || !self.pending_hints.paint_nodes.is_empty()
        {
            return false;
        }
        if !self.next_css_frame().is_some_and(|wait| wait.is_zero()) {
            return false;
        }
        let Some(page) = &self.page else { return false };
        let (prev_now, updates) = {
            let mut timeline = page.timeline.borrow_mut();
            let Some((origin, animations)) = timeline.as_mut() else { return false };
            if !animations.can_compositor_step() {
                return false;
            }
            let prev_now = animations.now;
            let now = origin.elapsed().as_secs_f64() * 1000.0;
            let Some(updates) = animations.sample_compositor(now) else {
                return false;
            };
            (prev_now, updates)
        };
        let Some(layout) = self.layout.as_mut() else {
            return false;
        };
        let Some(damage) = layout.apply_compositor_animations(&updates) else {
            if let Some((_, animations)) = page.timeline.borrow_mut().as_mut() {
                animations.now = prev_now;
            }
            return false;
        };
        let perf = perf_enabled();
        self.perf_diag.layouts_paint_only += 1;
        if perf {
            self.perf.layouts_paint_only += 1;
        }
        if !damage.any_item_changed && damage.transformed.is_none() {
            return true;
        }
        let mut dmg = None;
        let mut all_found = !damage.mutated_nodes.is_empty() || damage.transformed.is_some();
        let pad = (24.0 * page_scale).ceil();
        let mut add_box = |[x, y, w, h]: [f32; 4], fixed: bool| {
            let top = if fixed { y } else { y - self.scroll_y };
            let x0 = ((x * page_scale).floor() - pad).max(0.0) as i32;
            let y0 = ((top * page_scale).floor() - pad).max(0.0) as i32;
            let x1 = (((x + w) * page_scale).ceil() + pad).min(self.width_px as f32) as i32;
            let y1 = (((top + h) * page_scale).ceil() + pad).min(self.height_px as f32) as i32;
            if x1 > x0 && y1 > y0 {
                extend_damage(&mut dmg, (x0, y0, x1 - x0, y1 - y0));
            }
        };
        if !damage.mutated_nodes.is_empty() {
            let mutated_set: HashSet<NodeId> = damage.mutated_nodes.iter().copied().collect();
            let mut seen: HashSet<NodeId> = HashSet::with_capacity(mutated_set.len());
            for (boxes, fixed) in [(&layout.boxes, false), (&layout.fixed_boxes, true)] {
                for b in boxes {
                    if mutated_set.contains(&b.node) {
                        seen.insert(b.node);
                        add_box(b.transformed_border_box(), fixed);
                        add_box(b.border_box(), fixed);
                    }
                }
            }
            if seen.len() < mutated_set.len() {
                all_found = false;
            }
        }
        if let Some(regions) = &damage.transformed {
            for region in regions {
                if page.images.get(&region.node).is_some_and(|pic| video_planes(pic).is_some()) {
                    all_found = false;
                    break;
                }
                add_box(region.before, region.fixed);
                add_box(region.after, region.fixed);
            }
        }
        if self.live
            && damage.transformed.is_some()
            && let Some(events) = &self.page_events
        {
            let _ = events.send(RendererScriptEvent::Page(PageEvent::Geometry(
                page.dom_version,
                page.dom.nodes.len(),
                script::element_boxes(layout, self.scroll_y),
                layout.hit_layout(),
                self.container_sizes.2.clone(),
            )));
        }
        if !all_found {
            self.needs_paint = true;
            self.full_paint = true;
        } else if let Some(rect) = dmg {
            self.needs_paint = true;
            extend_damage(&mut self.paint_damage, rect);
        }
        true
    }

    /// Reuse unchanged styles. CSS frames must advance even when video or
    /// pointer input keeps the message queue continuously nonempty.
    fn include_moving_elements(&mut self) {
        if self.layout_dirty == LayoutDirty::Full {
            return;
        }
        if !matches!(self.layout_dirty, LayoutDirty::Subtrees(_))
            && !self.next_css_frame().is_some_and(|wait| wait.is_zero())
        {
            return;
        }
        let moving = self.page.as_ref().and_then(|p| {
            let timeline = p.timeline.borrow();
            let (_, animations) = timeline.as_ref()?;
            animations
                .is_active()
                .then(|| animations.moving_nodes().map(|n| n | slop_style::SHALLOW_ROOT).collect::<Vec<_>>())
        });
        if let Some(roots) = moving {
            self.mark_subtrees(roots);
        }
    }

    fn animated_image_device_rect(&self, node: NodeId) -> Option<(i32, i32, i32, i32)> {
        let vw = self.width_px as i32;
        let vh = self.height_px as i32;
        if vw <= 0 || vh <= 0 {
            return None;
        }
        let clip_to_vp = |(x, y, w, h): (i32, i32, i32, i32)| -> Option<(i32, i32, i32, i32)> {
            let x0 = x.max(0);
            let y0 = y.max(0);
            let x1 = (x + w).min(vw);
            let y1 = (y + h).min(vh);
            (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
        };
        if let Some(r) = self.scaled.placed(node) {
            return clip_to_vp(r);
        }
        // Images inside a `PushLayer` (`border-radius` / `overflow: hidden` /
        // `opacity` / `transform`) are skipped by `ScaledCache::place` because
        // `in_layer > 0`; fall back to the laid-out border box in device pixels.
        let layout = self.layout.as_ref()?;
        let page_scale = self.page_scale();
        let mut dmg: Option<(i32, i32, i32, i32)> = None;
        let mut add = |bx: f32, by: f32, bw: f32, bh: f32, fixed: bool| {
            if bw <= 0.0 || bh <= 0.0 {
                return;
            }
            let vy = if fixed { by } else { by - self.scroll_y };
            let x0 = (bx * page_scale).floor() as i32 - 2;
            let y0 = (vy * page_scale).floor() as i32 - 2;
            let x1 = ((bx + bw) * page_scale).ceil() as i32 + 2;
            let y1 = ((vy + bh) * page_scale).ceil() as i32 + 2;
            if let Some((cx, cy, cw, ch)) = clip_to_vp((x0, y0, x1 - x0, y1 - y0)) {
                dmg = Some(match dmg {
                    None => (cx, cy, cw, ch),
                    Some((ax, ay, aw, ah)) => {
                        let nx0 = ax.min(cx);
                        let ny0 = ay.min(cy);
                        let nx1 = (ax + aw).max(cx + cw);
                        let ny1 = (ay + ah).max(cy + ch);
                        (nx0, ny0, nx1 - nx0, ny1 - ny0)
                    }
                });
            }
        };
        for b in &layout.boxes {
            if b.node == node {
                let [bx, by, bw, bh] = b.transformed_border_box();
                add(bx, by, bw, bh, false);
            }
        }
        for b in &layout.fixed_boxes {
            if b.node == node {
                let [bx, by, bw, bh] = b.transformed_border_box();
                add(bx, by, bw, bh, true);
            }
        }
        dmg
    }

    fn next_image_animation_wait(&self) -> Option<Duration> {
        let page = self.page.as_ref()?;
        if !self.has_painted {
            return None;
        }
        let now = Instant::now();
        let mut best = self.sidebar.as_ref().and_then(|s| s.wait(now));
        for (&node, pic) in &page.images {
            let Some(anim) = &pic.animation else { continue };
            if self.animated_image_device_rect(node).is_none() {
                continue;
            }
            if let Some(w) = anim.next_frame_in(now) {
                best = Some(best.map_or(w, |b| b.min(w)));
            }
        }
        best
    }

    fn tick_animated_images(&mut self) {
        if !self.has_painted {
            return;
        }
        let candidates: Vec<(NodeId, (i32, i32, i32, i32))> = match &self.page {
            Some(page) => page
                .images
                .iter()
                .filter(|(_, pic)| pic.animation.is_some())
                .filter_map(|(&node, _)| self.animated_image_device_rect(node).map(|r| (node, r)))
                .collect(),
            None => return,
        };
        if candidates.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut advanced = false;
        if let Some(page) = &mut self.page {
            for (node, rect) in candidates {
                let Some(pic) = page.images.get_mut(&node) else { continue };
                let Some(anim) = &mut pic.animation else { continue };
                if let Some(next_img) = anim.advance(now) {
                    pic.image = next_img;
                    self.scaled.forget_node_pixels(node);
                    extend_damage(&mut self.paint_damage, rect);
                    advanced = true;
                }
            }
        }
        if advanced {
            self.needs_paint = true;
        }
    }

    /// Refresh CSS hover, the status link and the cursor without inventing a move.
    fn update_pointer_target(&mut self, x_css: f32, y_css: f32) -> Option<NodeId> {
        // (-1, -1) marks departure into the toolbar or out of the window.
        let inside = x_css >= 0.0 && y_css >= 0.0;
        let node = inside.then(|| self.hit_node(x_css, y_css)).flatten();
        self.set_hovered_node(node);
        let link = inside.then(|| self.hit_link(x_css, y_css)).flatten();
        let hover_url = link
            .and_then(|n| self.page.as_ref()?.link_target(n))
            .and_then(|r| r.ok())
            .map(|u| u.to_string());
        if hover_url != self.hovered_url {
            self.hovered_url = hover_url.clone();
            self.send_event(&RendererToBrowser::HoverLink { url: hover_url });
        }
        let css_cursor = node
            .and_then(|n| self.layout.as_ref()?.styles.as_ref()?.get(n)?.as_ref().map(|st| st.cursor));
        let shape = match css_cursor {
            Some("pointer") => CursorShape::Pointer,
            Some("text") => CursorShape::Text,
            Some("default") => CursorShape::Default,
            _ if link.is_some() => CursorShape::Pointer,
            _ if node.is_some_and(|n| {
                self.page.as_ref().is_some_and(|p| {
                    p.dom.element(n).is_some_and(|e| e.is_html("input") || e.is_html("textarea"))
                })
            }) => CursorShape::Text,
            _ => CursorShape::Default,
        };
        if shape != self.cursor_shape {
            self.cursor_shape = shape;
            self.send_event(&RendererToBrowser::CursorChanged { cursor: shape });
        }
        node
    }

    fn handle_mouse_move(&mut self, x_css: f32, y_css: f32, buttons: u16) {
        self.cursor_css = (x_css, y_css);
        self.perf_diag.moves += 1;
        if perf_enabled() {
            self.perf.moves += 1;
        }
        let node = self.update_pointer_target(x_css, y_css);
        if self.live {
            self.pointer_over_changed(node, x_css, y_css, buttons);
            // During a primary-button drag (e.g. seek bar / volume slider), keep
            // delivering move events even if the pointer briefly leaves the hit area.
            let move_target = node.or_else(|| if buttons & 1 != 0 { self.press_node } else { None });
            if let Some(move_node) = move_target {
                let init = script::UiInit {
                    x: x_css,
                    y: y_css,
                    buttons,
                    ..Default::default()
                };
                let _ = self.send_page_event(PageEvent::Ui(Some(move_node), "pointermove", init.clone()));
                let _ = self.send_page_event(PageEvent::Ui(Some(move_node), "mousemove", init));
            }
        }
    }

    /// The element under the pointer is now `node`: out/over (and, from the
    /// page, leave/enter) where it changed.
    fn pointer_over_changed(&mut self, node: Option<NodeId>, x_css: f32, y_css: f32, buttons: u16) {
        let before = self.pointer_over.filter(|(n, _)| *n == self.navigation_id).map(|(_, id)| id);
        if before == node {
            return;
        }
        if let Some(old) = before {
            let init = script::UiInit { x: x_css, y: y_css, buttons, related: node, ..Default::default() };
            let _ = self.send_page_event(PageEvent::Ui(Some(old), "pointerout", init.clone()));
            let _ = self.send_page_event(PageEvent::Ui(Some(old), "mouseout", init));
        }
        if let Some(new) = node {
            let init = script::UiInit { x: x_css, y: y_css, buttons, related: before, ..Default::default() };
            let _ = self.send_page_event(PageEvent::Ui(Some(new), "pointerover", init.clone()));
            let _ = self.send_page_event(PageEvent::Ui(Some(new), "mouseover", init));
        }
        self.pointer_over = node.map(|n| (self.navigation_id, n));
    }

    /// After a layout, a still pointer may be over another element (one was
    /// removed, added or moved there): it gets the boundary events, and no
    /// move (Pointer Events 3, boundary events "as a result of ... layout
    /// changes"). Only while the pointer is over the page.
    fn recheck_pointer_over(&mut self) {
        if !self.live || self.pointer_over.is_none_or(|(n, _)| n != self.navigation_id) {
            return;
        }
        let (x, y) = self.cursor_css;
        let node = self.hit_node(x, y);
        if self.pointer_over.map(|(_, n)| n) == node {
            return;
        }
        self.set_hovered_node(node);
        let buttons = u16::from(self.press_node.is_some());
        self.pointer_over_changed(node, x, y, buttons);
    }

    fn handle_click(&mut self, x_css: f32, y_css: f32, button: u8, modifiers: u8) {
        self.cursor_css = (x_css, y_css);
        let hit = self.hit_node(x_css, y_css);
        let pressed = self.press_node.take();
        // Per UI Events, `click` targets the lowest common ancestor of the
        // `mousedown` and `mouseup` targets (prevents a seek-bar drag released
        // over `<video>` from clicking `<video>` and toggling play/pause).
        let node = match (pressed, hit, self.page.as_ref()) {
            (Some(p), Some(h), Some(page)) if p != h => Some(Self::lowest_common_ancestor(&page.dom, p, h)),
            (_, h, _) => h,
        };
        if perf_enabled() {
            self.perf.clicks += 1;
            let desc = node
                .and_then(|n| self.page.as_ref()?.dom.element(n))
                .map(|e| format!("<{} id={:?} class={:?}>", e.name, e.attr("id").unwrap_or(""), e.attr("class").unwrap_or("")))
                .unwrap_or_else(|| "<none>".to_string());
            eprintln!("[perf:click] ({x_css:.1}, {y_css:.1}) -> node={node:?} {desc}");
        }
        // A text field is focusable without tabindex. Keys following the
        // click can arrive before the script thread answers it. Do not lose
        // them to the player or to the previously focused element.
        let tabindex_focus = node.and_then(|n| {
            let page = self.page.as_ref()?;
            let dom = &page.dom;
            if dom.element(n).is_some_and(|e| e.is_html("input") || e.is_html("textarea"))
                && forms::is_text_field(dom, n) && !slop_css::validity::is_disabled(dom, n)
            {
                return Some(n);
            }
            std::iter::successors(Some(n), |&cur| dom.parent(cur))
                .find(|&cur| dom.element(cur).is_some_and(|e| e.attr("tabindex").is_some()))
        });
        if self.focus != tabindex_focus {
            self.focus = tabindex_focus;
            self.sync_dom_interactive_state();
            if self.live {
                let init = script::UiInit::default();
                let _ = self.send_page_event(PageEvent::Ui(tabindex_focus, if tabindex_focus.is_some() { "focus" } else { "blur" }, init));
            }
        }
        if let Some((frame, fx, fy)) = self.frame_at(x_css, y_css)
            && self.send_page_event(PageEvent::Frame(frame, crate::frames::ToFrame::Click { x: fx, y: fy }))
        {
            return;
        }
        if self.live
            && let Some(node) = node
        {
            let init = script::UiInit {
                x: x_css,
                y: y_css,
                button: i16::from(button),
                detail: 1,
                modifiers,
                ..Default::default()
            };
            if self.send_page_event(PageEvent::Click(node, init)) {
                return;
            }
        }
        if let (Some(node), Some(page)) = (node, &mut self.page) {
            match forms::click(&mut page.dom, node) {
                forms::Action::Focus(control) => {
                    self.focus = Some(control);
                    self.relayout_and_paint();
                    return;
                }
                forms::Action::Changed(_) => {
                    self.relayout_and_paint();
                    return;
                }
                forms::Action::FilePicker(control) => {
                    let multiple = page.dom.attribute(control, "multiple").is_some();
                    self.send_event(&RendererToBrowser::OpenFilePicker {
                        navigation_id: self.navigation_id,
                        node: control as u64,
                        multiple,
                    });
                    return;
                }
                forms::Action::Submit { form, submitter } => {
                    let origin = page.url.origin();
                    let creds = forms::extract_login_credentials(&page.dom, Some(form));
                    let sub = forms::submission(&page.dom, &page.base, &page.url, form, submitter);
                    if let Some(creds) = creds {
                        self.send_event(&RendererToBrowser::CredentialsSubmitted {
                            navigation_id: self.navigation_id,
                            origin,
                            username: creds.username,
                            password: creds.password,
                        });
                    }
                    if let Some(sub) = sub {
                        self.send_event(&RendererToBrowser::NavigateRequest {
                            navigation_id: self.navigation_id,
                            url: sub.url.to_string(),
                            post: sub.post,
                        });
                    }
                    return;
                }
                _ => {}
            }
        }
        let link = self.hit_link(x_css, y_css);
        if let Some(link_node) = link
            && let Some(page) = &self.page
            && let Some(Ok(url)) = page.link_target(link_node)
        {
            let blank = page.dom.attribute(link_node, "target").is_some_and(|t| t.eq_ignore_ascii_case("_blank"));
            let ctrl = (modifiers & 1) != 0;
            if ctrl || blank {
                self.send_event(&RendererToBrowser::OpenTabRequest {
                    navigation_id: self.navigation_id,
                    url: url.to_string(),
                    activate: !ctrl,
                });
            } else {
                self.send_event(&RendererToBrowser::NavigateRequest {
                    navigation_id: self.navigation_id,
                    url: url.to_string(),
                    post: None,
                });
            }
        }
    }

    fn edit_text(&mut self, node: NodeId, value: String) {
        let Some(page) = &mut self.page else { return };
        if slop_css::validity::is_disabled(&page.dom, node) || page.dom.attribute(node, "readonly").is_some() {
            return;
        }
        forms::set_value(&mut page.dom, node, &value);
        self.input_seq += 1;
        if self.live && self.send_page_event(PageEvent::Input(node, value, self.input_seq)) {
            self.pending_edits.insert(node, self.input_seq);
        }
        // The renderer flushes once after draining the event batch. Keep
        // all the input events, but don't lay out the document per letter.
        self.text_changed = true;
        self.mark_subtrees(vec![node]);
    }

    fn keep_unacknowledged_edits(&mut self, dom: &mut slop_html::Document, applied_input: u64) {
        let Some(page) = &self.page else { return };
        self.pending_edits.retain(|&node, seq| {
            if *seq <= applied_input { return false; }
            // An older snapshot can even predate the inserted control.
            if node < dom.nodes.len() && let Some(value) = page.dom.input_values.get(&node) {
                dom.input_values.insert(node, value.clone());
            }
            true
        });
    }

    fn handle_key(&mut self, down: bool, key: String, code: String, key_code: u32, repeat: bool, text: Option<String>, modifiers: u8) {
        let ctrl = modifiers & 1 != 0;
        let shift = modifiers & 2 != 0;
        let alt = modifiers & 4 != 0;
        // (An editing host is the page's to edit while its scripts run.)
        let is_editable_focus = self.focus.is_some_and(|f| {
            self.page.as_ref().is_some_and(|p| forms::is_text_field(&p.dom, f) && !(self.live && forms::is_content_editable(&p.dom, f)))
        });
        if down && key == "Tab" && !ctrl && !alt && !self.live {
            if let Some(page) = &self.page
                && let Some(next) = forms::next_focusable(&page.dom, self.focus, shift)
            {
                let old = self.focus;
                self.focus = Some(next);
                self.sync_dom_interactive_state();
                self.scroll_node_into_view(next);
                let mut dirty = vec![next];
                if let Some(prev) = old && prev != next {
                    dirty.push(prev);
                }
                self.mark_subtrees(dirty);
                self.flush_render();
            }
            return;
        }
        if down && key == "Escape" && self.focus.is_some() && !self.live {
            let old = self.focus.take();
            self.sync_dom_interactive_state();
            if let Some(prev) = old {
                self.mark_subtrees(vec![prev]);
                self.flush_render();
            }
            return;
        }
        if down && key == "Enter" && !is_editable_focus && !self.live && let Some(focus) = self.focus {
            if let Some(page) = &mut self.page {
                match forms::click(&mut page.dom, focus) {
                    forms::Action::Changed(_) => {
                        self.relayout_and_paint();
                        return;
                    }
                    forms::Action::FilePicker(control) => {
                        let multiple = page.dom.attribute(control, "multiple").is_some();
                        self.send_event(&RendererToBrowser::OpenFilePicker {
                            navigation_id: self.navigation_id,
                            node: control as u64,
                            multiple,
                        });
                        return;
                    }
                    forms::Action::Submit { form, submitter } => {
                        let origin = page.url.origin();
                        let creds = forms::extract_login_credentials(&page.dom, Some(form));
                        let sub = forms::submission(&page.dom, &page.base, &page.url, form, submitter);
                        if let Some(creds) = creds {
                            self.send_event(&RendererToBrowser::CredentialsSubmitted {
                                navigation_id: self.navigation_id,
                                origin,
                                username: creds.username,
                                password: creds.password,
                            });
                        }
                        if let Some(sub) = sub {
                            self.send_event(&RendererToBrowser::NavigateRequest {
                                navigation_id: self.navigation_id,
                                url: sub.url.to_string(),
                                post: sub.post,
                            });
                        }
                        return;
                    }
                    _ => {
                        if let Some(Ok(url)) = page.link_target(focus) {
                            self.send_event(&RendererToBrowser::NavigateRequest {
                                navigation_id: self.navigation_id,
                                url: url.to_string(),
                                post: None,
                            });
                            return;
                        }
                    }
                }
            }
        }
        if down && is_editable_focus && key != "Tab" && key != "Escape" && let Some(focus) = self.focus {
            if key == "Enter" {
                if self.live {
                    let _ = self.send_page_event(PageEvent::Submit(focus));
                } else if let Some(page) = &self.page
                    && let Some(form) = forms::form_of(&page.dom, focus)
                    && let Some(sub) = forms::submission(&page.dom, &page.base, &page.url, form, None)
                {
                    if let Some(creds) = forms::extract_login_credentials(&page.dom, Some(form)) {
                        self.send_event(&RendererToBrowser::CredentialsSubmitted {
                            navigation_id: self.navigation_id,
                            origin: page.url.origin(),
                            username: creds.username,
                            password: creds.password,
                        });
                    }
                    self.send_event(&RendererToBrowser::NavigateRequest {
                        navigation_id: self.navigation_id,
                        url: sub.url.to_string(),
                        post: sub.post,
                    });
                }
                return;
            }
            if key == "Backspace" {
                if let Some(page) = &mut self.page {
                    let mut val = forms::value(&page.dom, focus);
                    val.pop();
                    self.edit_text(focus, val);
                    return;
                }
            } else if let Some(ref txt) = text
                && !txt.is_empty()
                && txt.chars().all(|c| !c.is_control())
                && let Some(page) = &mut self.page
            {
                let mut val = forms::value(&page.dom, focus);
                val.push_str(txt);
                self.edit_text(focus, val);
                return;
            }
        }
        if self.live {
            // A character typed with AltGr comes with Ctrl and Alt held: it still types.
            let typed_text = text.clone().filter(|t| !t.is_empty() && t.chars().all(|c| !c.is_control()));
            let init = script::UiInit { key: key.clone(), code, key_code, repeat, modifiers, text: typed_text.clone().or_else(|| (key == "Dead").then(|| text.clone()).flatten()), ..Default::default() };
            let _ = self.send_page_event(PageEvent::Ui(self.focus, if down { "keydown" } else { "keyup" }, init.clone()));
            let ctrl = modifiers & 1 != 0;
            let alt = modifiers & 4 != 0;
            let alt_gr = ctrl && alt && typed_text.is_some();
            if down && ((!ctrl && !alt) || alt_gr) && (key == "Enter" || key.chars().count() == 1 || typed_text.is_some()) && key != "Dead" {
                let press_code = key.chars().next().map_or(13, |c| if key.chars().count() == 1 { c as u32 } else { 13 });
                let _ = self.send_page_event(PageEvent::Ui(self.focus, "keypress", script::UiInit { key_code: press_code, ..init }));
            }
        }
    }
}

/// Order pending `<img>` fetches so images visible in the current viewport load
/// first, followed immediately by a below-the-fold preload band (`1.5x` viewport
/// height) for smooth downward scrolling, then a small band just above the
/// viewport (`0.5x` viewport height) and unknown-geometry nodes, and finally
/// distant off-screen images. Ties preserve original DOM order.
pub(crate) fn prioritize_images_for_viewport(
    items: &mut [(NodeId, Url)],
    rect_of: impl Fn(NodeId) -> Option<[f32; 4]>,
    scroll_y: f32,
    viewport_h: f32,
) {
    if items.len() <= 1 {
        return;
    }
    let vh = viewport_h.max(1.0);
    let view_top = scroll_y.max(0.0);
    let view_bot = view_top + vh;
    let preload_below_end = view_bot + 1.5 * vh;
    let preload_above_start = (view_top - 0.5 * vh).max(0.0);
    let key = |node: NodeId| -> (u8, f32) {
        match rect_of(node) {
            Some([_, y, w, h]) if w > 0.0 || h > 0.0 => {
                let bot = y + h.max(0.0);
                if bot >= view_top && y <= view_bot {
                    (0, (y - view_top).max(0.0))
                } else if y > view_bot && y <= preload_below_end {
                    (1, y - view_bot)
                } else if bot < view_top && bot >= preload_above_start {
                    (2, view_top - bot)
                } else {
                    let dist = if y > view_bot { y - view_bot } else { view_top - bot };
                    (3, dist)
                }
            }
            _ => (2, f32::MAX),
        }
    };
    items.sort_by(|a, b| {
        let (ba, da) = key(a.0);
        let (bb, db) = key(b.0);
        ba.cmp(&bb).then_with(|| da.total_cmp(&db))
    });
}

/// Fetch `items` in small prioritized waves via the brokered HTTP client,
/// delivering `RendererWake::ImagesReady` after each wave so visible and
/// preload-band thumbnails appear immediately without waiting for distant
/// off-screen images in the same batch.
/// Splits `<img loading=lazy>` off a list of images to fetch (HTML
/// 4.8.4.3.14, lazy loading attributes): those wait until they come near
/// the viewport. Only with scripting on, as HTML says (otherwise a page
/// could learn the scroll position through image requests anyway, and
/// scriptless pages want them all).
pub(crate) fn split_lazy_images(dom: &slop_html::Document, items: Vec<(NodeId, Url)>, scripting: bool) -> (Vec<(NodeId, Url)>, Vec<(NodeId, Url)>) {
    if !scripting {
        return (items, Vec::new());
    }
    items.into_iter().partition(|&(node, _)| {
        !dom.element(node).is_some_and(|e| e.is_html("img") && e.attr("loading").is_some_and(|v| v.trim().eq_ignore_ascii_case("lazy")))
    })
}

fn defer_lazy_images(wake: &mpsc::Sender<RendererWake>, navigation_id: u64, items: Vec<(NodeId, Url)>, options: &RequestOptions) {
    if !items.is_empty() {
        let _ = wake.send(RendererWake::LazyImages { navigation_id, items, options: options.clone() });
    }
}

/// Which deferred lazy images are near enough the viewport to fetch: those
/// whose box reaches into the viewport grown by `margin` above and below.
/// Images without a box (not rendered) wait, as HTML's lazy loading says.
pub(crate) fn near_lazy_images(
    items: Vec<(NodeId, Url)>,
    boxes: &HashMap<NodeId, [f32; 4]>,
    scroll_y: f32,
    viewport_h: f32,
    margin: f32,
) -> (Vec<(NodeId, Url)>, Vec<(NodeId, Url)>) {
    let (top, bottom) = (scroll_y - margin, scroll_y + viewport_h + margin);
    items.into_iter().partition(|(node, _)| boxes.get(node).is_some_and(|r| r[1] <= bottom && r[1] + r[3] >= top))
}

/// How far outside the viewport a lazy image starts loading, in CSS px:
/// HTML leaves the distance to the user agent. 1.5 viewports, at least
/// 1250 px, so that scrolling at an ordinary pace finds them loaded.
fn lazy_margin(viewport_h: f32) -> f32 {
    (1.5 * viewport_h).max(1250.0)
}

fn spawn_image_waves(
    client: Arc<Client>,
    wake: mpsc::Sender<RendererWake>,
    navigation_id: u64,
    options: RequestOptions,
    items: Vec<(NodeId, Url)>,
) {
    if items.is_empty() {
        return;
    }
    // Deduplicate URLs in priority order so repeating <img> sources decode
    // once and share one `Arc<Image>` across all matching nodes, then fetch
    // concurrently and deliver each decoded image incrementally so one slow
    // or stalled URL never head-of-line blocks banners, avatars, or thumbs.
    let mut by_url: HashMap<String, usize> = HashMap::new();
    let mut unique: Vec<(Url, Vec<NodeId>)> = Vec::new();
    for (node, url) in items {
        let key = url.to_string();
        if let Some(&idx) = by_url.get(&key) {
            unique[idx].1.push(node);
        } else {
            by_url.insert(key, unique.len());
            unique.push((url, vec![node]));
        }
    }
    let n_workers = unique.len().min(8);
    let queue = Arc::new(Mutex::new(VecDeque::from(unique)));
    for _ in 0..n_workers {
        let client = Arc::clone(&client);
        let wake = wake.clone();
        let options = options.clone();
        let queue = Arc::clone(&queue);
        std::thread::spawn(move || {
            loop {
                let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                let Some((url, nodes)) = next else { break };
                let pic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fetch_picture(&client, &url, &options)
                }))
                .ok()
                .flatten();
                if let Some(pic) = pic {
                    let images: Vec<(NodeId, Picture)> =
                        nodes.into_iter().map(|n| (n, pic.clone())).collect();
                    if wake.send(RendererWake::ImagesReady { navigation_id, images }).is_err() {
                        break;
                    }
                }
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_post_layout_damage(
    dom: &slop_html::Document,
    images: &HashMap<NodeId, Picture>,
    old_layout: &slop_layout::LayoutResult,
    new_layout: &slop_layout::LayoutResult,
    roots: &[NodeId],
    scroll_y: f32,
    page_scale: f32,
    vw_px: i32,
    vh_px: i32,
) -> Option<(i32, i32, i32, i32)> {
    if vw_px <= 0 || vh_px <= 0 {
        return None;
    }
    // If any GPU-composited `<video>` hole moved or changed presence, run a full
    // paint so `VideoLayers` hole punches are recomputed cleanly.
    for (&vnode, pic) in images {
        if video_planes(pic).is_none() {
            continue;
        }
        let old_v = old_layout.boxes.iter().find(|b| b.node == vnode).map(|b| b.border_box());
        let new_v = new_layout.boxes.iter().find(|b| b.node == vnode).map(|b| b.border_box());
        if old_v != new_v {
            return None;
        }
    }
    let mut dirty_nodes: HashSet<NodeId> = HashSet::new();
    for &raw_r in roots {
        let r = raw_r & !slop_style::SHALLOW_ROOT;
        if r >= dom.nodes.len() {
            return None;
        }
        for n in std::iter::once(r).chain(dom.composed_descendants(r)) {
            dirty_nodes.insert(n);
            if dirty_nodes.len() > 1024 {
                return None;
            }
        }
    }
    let collect_boxes = |lay: &slop_layout::LayoutResult| -> HashMap<NodeId, ([f32; 4], bool)> {
        let mut map: HashMap<NodeId, ([f32; 4], bool)> = HashMap::with_capacity(lay.boxes.len() + lay.fixed_boxes.len());
        let mut add = |node: NodeId, bb: [f32; 4], tb: [f32; 4], fixed: bool| {
            let x0 = bb[0].min(tb[0]);
            let y0 = bb[1].min(tb[1]);
            let x1 = (bb[0] + bb[2]).max(tb[0] + tb[2]);
            let y1 = (bb[1] + bb[3]).max(tb[1] + tb[3]);
            let u = [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)];
            map.entry(node)
                .and_modify(|(cur, f)| {
                    let nx0 = cur[0].min(u[0]);
                    let ny0 = cur[1].min(u[1]);
                    let nx1 = (cur[0] + cur[2]).max(u[0] + u[2]);
                    let ny1 = (cur[1] + cur[3]).max(u[1] + u[3]);
                    *cur = [nx0, ny0, nx1 - nx0, ny1 - ny0];
                    *f |= fixed;
                })
                .or_insert((u, fixed));
        };
        for b in &lay.boxes {
            add(b.node, b.border_box(), b.transformed_border_box(), false);
        }
        for b in &lay.fixed_boxes {
            add(b.node, b.border_box(), b.transformed_border_box(), true);
        }
        map
    };
    let old_map = collect_boxes(old_layout);
    let new_map = collect_boxes(new_layout);
    let pad = (24.0 * page_scale).ceil() as i32;
    let mut dmg: Option<(i32, i32, i32, i32)> = None;
    let mut any_changed = false;
    let mut add_rect = |r: [f32; 4], fixed: bool| {
        if r[2] <= 0.0 && r[3] <= 0.0 {
            return;
        }
        any_changed = true;
        let vy = if fixed { r[1] } else { r[1] - scroll_y };
        let x0 = (r[0] * page_scale).floor() as i32 - pad;
        let y0 = (vy * page_scale).floor() as i32 - pad;
        let x1 = ((r[0] + r[2]) * page_scale).ceil() as i32 + pad;
        let y1 = ((vy + r[3]) * page_scale).ceil() as i32 + pad;
        let cx0 = x0.max(0);
        let cy0 = y0.max(0);
        let cx1 = x1.min(vw_px);
        let cy1 = y1.min(vh_px);
        if cx1 > cx0 && cy1 > cy0 {
            let rect = (cx0, cy0, cx1 - cx0, cy1 - cy0);
            dmg = Some(match dmg {
                None => rect,
                Some((ax, ay, aw, ah)) => {
                    let nx0 = ax.min(rect.0);
                    let ny0 = ay.min(rect.1);
                    let nx1 = (ax + aw).max(rect.0 + rect.2);
                    let ny1 = (ay + ah).max(rect.1 + rect.3);
                    (nx0, ny0, nx1 - nx0, ny1 - ny0)
                }
            });
        }
    };
    let mut shifted_outside = 0usize;
    let same_bb = |a: ([f32; 4], bool), b: ([f32; 4], bool)| -> bool {
        a.1 == b.1
            && (a.0[0] - b.0[0]).abs() <= 0.25
            && (a.0[1] - b.0[1]).abs() <= 0.25
            && (a.0[2] - b.0[2]).abs() <= 0.25
            && (a.0[3] - b.0[3]).abs() <= 0.25
    };
    for (&node, &new_entry) in &new_map {
        if dirty_nodes.contains(&node) {
            add_rect(new_entry.0, new_entry.1);
            if let Some(&old_entry) = old_map.get(&node) {
                add_rect(old_entry.0, old_entry.1);
            }
        } else if match old_map.get(&node) {
            Some(&old_entry) => !same_bb(old_entry, new_entry),
            None => true,
        } {
            shifted_outside += 1;
            if shifted_outside > 64 {
                return None;
            }
            add_rect(new_entry.0, new_entry.1);
            if let Some(&old_entry) = old_map.get(&node) {
                add_rect(old_entry.0, old_entry.1);
            }
        }
    }
    for (&node, &old_entry) in &old_map {
        if new_map.contains_key(&node) {
            continue;
        }
        if !dirty_nodes.contains(&node) {
            shifted_outside += 1;
            if shifted_outside > 64 {
                return None;
            }
        }
        add_rect(old_entry.0, old_entry.1);
    }
    match dmg {
        Some((cx, cy, cw, ch)) => {
            if (cw as i64) * (ch as i64) * 2 <= (vw_px as i64) * (vh_px as i64) {
                Some((cx, cy, cw, ch))
            } else {
                None
            }
        }
        None if any_changed => Some((0, 0, 1, 1)),
        None => Some((0, 0, 1, 1)),
    }
}

fn serve_renderer_scripts(
    mut loaded: Loaded,
    events: mpsc::Receiver<RendererScriptEvent>,
    script_wake_tx: mpsc::Sender<RendererScriptEvent>,
    wake: mpsc::Sender<RendererWake>,
    tx: IpcSender,
    client: Arc<Client>,
    navigation_id: u64,
    script_perf: Arc<Mutex<ScriptPerfDiag>>,
) {
    let Some(mut host) = loaded.host.take() else { return };
    let urgent_input = host.urgent_input_flag();
    let dbg_hub = host.debugger_hub();
    host.sync_debugger();
    if let Ok(mut sp) = script_perf.lock() {
        sp.urgent_input = Some(Arc::clone(&urgent_input));
        if let Some(old) = sp.debugger_hub.replace(dbg_hub) {
            old.shutdown();
        }
    }
    let waker_guard = ScriptWakerGuard::register(navigation_id, script_wake_tx);
    // Push decoded video frames straight from presenter threads to the renderer
    // main loop via a coalescing slot so video keeps playing smoothly even while
    // JS is idle or running a slow turn.
    let video_slot = RendererVideoSlot::new(wake.clone(), navigation_id);
    host.set_frame_sink(Arc::new(move |node, image| video_slot.put(node, image)));
    let doc_url = loaded.page.url.clone();
    let base = loaded.page.base.clone();
    let csp = loaded.csp.clone();
    let known_first = Some(Sheets {
        key: std::mem::take(&mut loaded.sheet_key),
        counts: std::mem::take(&mut loaded.sheet_counts),
        sheets: loaded.page.sheets.clone(),
        urls: std::mem::take(&mut loaded.sheet_urls),
        files: loaded.sheet_files.clone(),
        new: false,
    });
    let known_sheets = std::rc::Rc::new(std::cell::RefCell::new(known_first));
    host.set_sheet_refresher(Some(sheet_refresher_with_csp(
        client.clone(),
        doc_url.clone(),
        base.clone(),
        loaded.options.clone(),
        known_sheets.clone(),
        csp.clone(),
    )));

    // Modal dialogs (`alert`, `confirm`, `prompt`) are brokered synchronously via IPC.
    {
        let dlg_tx = tx.clone();
        let dlg_origin = base.host().unwrap_or("").to_string();
        host.set_dialog_handler(Some(Box::new(move |kind, message, can_suppress| {
            let (kind_u8, default_value) = match &kind {
                dialog::DialogKind::Alert => (0, String::new()),
                dialog::DialogKind::Confirm => (1, String::new()),
                dialog::DialogKind::Prompt { default } => (2, default.clone()),
            };
            let req = BrokerRequest::Dialog {
                origin: dlg_origin.clone(),
                kind: kind_u8,
                message,
                default_value,
                can_suppress,
            };
            let reply = dlg_tx
                .call(tags::BROKER_RPC, &req.to_bytes())
                .ok()
                .and_then(|raw| BrokerResponse::from_bytes(&raw).ok());
            match (kind, reply) {
                (dialog::DialogKind::Alert, Some(BrokerResponse::DialogReply { suppress, .. })) => {
                    (dialog::DialogReply::AlertDone, suppress)
                }
                (dialog::DialogKind::Confirm, Some(BrokerResponse::DialogReply { accepted, suppress, .. })) => {
                    (dialog::DialogReply::Confirm(accepted), suppress)
                }
                (dialog::DialogKind::Prompt { .. }, Some(BrokerResponse::DialogReply { text, suppress, .. })) => {
                    (dialog::DialogReply::Prompt(text), suppress)
                }
                (dialog::DialogKind::Alert, _) => (dialog::DialogReply::AlertDone, false),
                (dialog::DialogKind::Confirm, _) => (dialog::DialogReply::Confirm(false), false),
                (dialog::DialogKind::Prompt { .. }, _) => (dialog::DialogReply::Prompt(None), false),
            }
        })));
    }

    if let Some(url) = host.take_navigation() {
        let _ = wake.send(RendererWake::Navigate { navigation_id, url, post: host.take_navigation_post() });
        return;
    }
    for change in host.take_history_changes() {
        let _ = wake.send(RendererWake::PageHistory { navigation_id, change });
    }
    host.loaded();
    host.enable_frames();
    let page_origin = doc_url.origin();
    let mut credentials_reported = false;
    let report_creds = |dom: &slop_html::Document, scope: Option<NodeId>, reported: &mut bool| {
        if *reported {
            return;
        }
        if let Some(creds) = forms::extract_login_credentials(dom, scope) {
            *reported = true;
            let _ = wake.send(RendererWake::CredentialsSubmitted {
                navigation_id,
                origin: page_origin.clone(),
                username: creds.username,
                password: creds.password,
            });
        }
    };
    let mut scrolled_to = 0.0f32;
    let mut last_audible = false;
    let mut selection_seen = -1.0f64;
    let mut applied_input = 0;
    let mut pending_snapshot = false;
    let mut pending_style_dirty = script::StyleDirty::Clean;
    let mut pending_hints = script::UiMutationHints::default();
    let mut pending_resources_dirty = 0u8;
    let mut last_snapshot: Option<Instant> = None;
    let mut last_user_input_at: Option<Instant> = None;
    let mut pending_canvases: HashMap<NodeId, Picture> = HashMap::new();
    let mut pending_scroll_to: Option<f32> = None;
    let mut pending_element_scrolls: Vec<(NodeId, ScrollOffset)> = Vec::new();
    let mut last_container_ver: u64 = 0;
    let mut seen_images: HashSet<(NodeId, String)> = loaded.image_sources.iter().map(|(&n, u)| (n, u.to_string())).collect();
    let mut seen_backgrounds: HashSet<String> = loaded.page.backgrounds.keys().cloned().collect();
    let mut queued: VecDeque<RendererScriptEvent> = VecDeque::new();
    let profile_js = std::env::var_os("SLOP_PROFILE_JS").is_some();
    let perf = perf_enabled();
    let mut perf_t0 = Instant::now();
    let (mut p_timers, mut p_timers_ms, mut p_max_ms, mut p_ui, mut p_ui_ms, mut p_clicks, mut p_clicks_ms) = (0u32, 0.0f64, 0.0f64, 0u32, 0.0f64, 0u32, 0.0f64);
    let (mut p_snaps, mut p_clone_ms, mut p_sheets_ms, mut p_qmax) = (0u32, 0.0f64, 0.0f64, 0usize);

    loop {
        let lines = host.take_console();
        if !lines.is_empty() && wake.send(RendererWake::Console { navigation_id, lines }).is_err() {
            return;
        }
        let wait = host.next_timer().map_or(Duration::from_secs(3600), |due| due.saturating_duration_since(Instant::now()));
        let snap_interval = if pending_resources_dirty == 0 && matches!(pending_style_dirty, script::StyleDirty::Full) && host.dom().nodes.len() > 2000 {
            Duration::from_millis(120)
        } else {
            Duration::from_millis(30)
        };
        let wait = if pending_snapshot {
            let flush_in = last_snapshot.map_or(Duration::ZERO, |p| snap_interval.saturating_sub(p.elapsed()));
            wait.min(flush_in)
        } else {
            wait
        };

        let mut event = match queued.pop_front() {
            Some(e) => Ok(e),
            None => events.recv_timeout(wait),
        };
        if let Ok(ref mut cur) = event {
            while let Ok(next) = events.try_recv() {
                queued.push_back(next);
            }
            // Prioritize user input (`Ui`, `Click`, `Input`) ahead of background
            // `Wake` timer turns so hover/click feedback is never stalled behind
            // a long timer/stream delivery batch.
            let is_user_input = |e: &RendererScriptEvent| {
                matches!(
                    e,
                    RendererScriptEvent::Page(
                        PageEvent::Ui(..) | PageEvent::Click(..) | PageEvent::Input(..)
                    )
                )
            };
            if matches!(cur, RendererScriptEvent::Wake)
                && let Some(pos) = queued.iter().position(is_user_input)
            {
                let input = queued.remove(pos).unwrap();
                let wake_ev = std::mem::replace(cur, input);
                if !queued.iter().any(|e| matches!(e, RendererScriptEvent::Wake)) {
                    queued.push_back(wake_ev);
                }
            }
            // Drop stale `pointermove`/`mousemove` events in `queued` whenever a
            // newer move of the same kind is already queued (so a rapid mouse
            // sweep never builds up a backlog behind boundary events or wakes).
            let mut seen_pm = false;
            let mut seen_mm = false;
            for i in (0..queued.len()).rev() {
                match &queued[i] {
                    RendererScriptEvent::Page(PageEvent::Ui(_, "pointermove", _)) => {
                        if seen_pm {
                            queued.remove(i);
                        } else {
                            seen_pm = true;
                        }
                    }
                    RendererScriptEvent::Page(PageEvent::Ui(_, "mousemove", _)) => {
                        if seen_mm {
                            queued.remove(i);
                        } else {
                            seen_mm = true;
                        }
                    }
                    _ => {}
                }
            }
            let is_move = |e: &RendererScriptEvent| matches!(e, RendererScriptEvent::Page(PageEvent::Ui(_, "pointermove" | "mousemove", _)));
            if is_move(cur) {
                let mut last_pm = if matches!(cur, RendererScriptEvent::Page(PageEvent::Ui(_, "pointermove", _))) {
                    Some(std::mem::replace(cur, RendererScriptEvent::Page(PageEvent::Scrolled(0.0))))
                } else {
                    None
                };
                let mut last_mm = if matches!(cur, RendererScriptEvent::Page(PageEvent::Ui(_, "mousemove", _))) {
                    Some(std::mem::replace(cur, RendererScriptEvent::Page(PageEvent::Scrolled(0.0))))
                } else {
                    None
                };
                while queued.front().is_some_and(is_move) {
                    let ev = queued.pop_front().unwrap();
                    if matches!(ev, RendererScriptEvent::Page(PageEvent::Ui(_, "pointermove", _))) {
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
                        (RendererScriptEvent::Page(PageEvent::Scrolled(y)), RendererScriptEvent::Page(PageEvent::Scrolled(ny))) => *y = ny,
                        (
                            RendererScriptEvent::Page(PageEvent::Geometry(v, n, b, h, c)),
                            RendererScriptEvent::Page(PageEvent::Geometry(nv, nn, nb, nh, nc)),
                        ) => {
                            *v = nv;
                            *n = nn;
                            *b = nb;
                            *h = nh;
                            *c = nc;
                        }
                        (RendererScriptEvent::Page(PageEvent::GeometryVersion(v, n)), RendererScriptEvent::Page(PageEvent::GeometryVersion(nv, nn))) => {
                            *v = nv;
                            *n = nn;
                        }
                        (RendererScriptEvent::Page(PageEvent::Scrollers(e, o, h)), RendererScriptEvent::Page(PageEvent::Scrollers(ne, no, nh))) => {
                            *e = ne;
                            *o = no;
                            *h = nh;
                        }
                        (RendererScriptEvent::Wake, RendererScriptEvent::Wake) => {}
                        (_, other) => {
                            queued.push_front(other);
                            break;
                        }
                    }
                }
            }
        }

        let qlen_now = queued.len();
        if perf {
            p_qmax = p_qmax.max(qlen_now);
        }
        if profile_js {
            host.restart_profile();
        }
        let t_ev = Instant::now();
        let (ev_kind, ev_label, ui_kind_opt): (u8, &'static str, Option<&'static str>) = match &event {
            Ok(RendererScriptEvent::Page(PageEvent::Ui(_, k, _))) => (1, "ui", Some(*k)),
            Ok(RendererScriptEvent::Page(PageEvent::Click(..))) => (2, "click", None),
            Ok(RendererScriptEvent::Page(PageEvent::Traverse(..))) => (2, "traverse", None),
            Ok(RendererScriptEvent::Wake) | Err(mpsc::RecvTimeoutError::Timeout) => (3, "timer", None),
            Ok(RendererScriptEvent::Page(PageEvent::Eval(..))) => (0, "eval", None),
            Ok(RendererScriptEvent::Page(PageEvent::Geometry(..)))
            | Ok(RendererScriptEvent::Page(PageEvent::GeometryVersion(..))) => (0, "geometry", None),
            Ok(RendererScriptEvent::Page(PageEvent::Scrollers(..))) => (0, "scrollers", None),
            _ => (0, "other", None),
        };
        let ui_queue_wait_ms = if ev_kind == 1 {
            script_perf
                .lock()
                .ok()
                .and_then(|mut sp| sp.last_ui_enqueued.take())
                .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0)
        } else {
            0.0
        };
        // A timer callback can take longer than the snap timeout. Look
        // again at the end of the turn, without dispatching out of order.
        let mut scroll_waiting = || {
            queued.extend(events.try_iter());
            queued.iter().any(|e| matches!(e, RendererScriptEvent::Page(ev) if ev.is_scroll_input()))
        };
        match event {
            Ok(RendererScriptEvent::Wake) => {
                waker_guard.pending.store(false, Ordering::Release);
                host.run_window_timers(&mut scroll_waiting);
            }
            Ok(RendererScriptEvent::PostMessage { json, buffers, origin, source_name }) => {
                host.frame_receive(&json, buffers, &origin, source_name.as_deref());
            }
            Ok(RendererScriptEvent::BroadcastDeliver { channel, origin, json, buffers }) => {
                host.broadcast_receive(&channel, &origin, &json, buffers);
            }
            Ok(RendererScriptEvent::WindowMessage { source_window_id, origin, target_origin, json, buffers }) => {
                host.window_message_receive(source_window_id, &origin, &target_origin, &json, buffers);
            }
            Ok(RendererScriptEvent::WindowClosed { window_id }) => {
                host.window_closed_notify(window_id);
            }
            Ok(RendererScriptEvent::SetWindowOpener { opener_window_id }) => {
                host.set_window_opener(opener_window_id);
            }
            Ok(RendererScriptEvent::Page(PageEvent::Ui(node, kind, init))) => {
                let not_cancelled = host.dispatch_ui(node, kind, &init);
                if kind == "keydown" && not_cancelled {
                    let ctrl = (init.modifiers & 1) != 0;
                    let shift = (init.modifiers & 2) != 0;
                    let alt = (init.modifiers & 4) != 0;
                    if init.key == "Tab" && !ctrl && !alt {
                        let cur = host.dom().focused_node.or(node);
                        let next = forms::next_focusable(&host.dom(), cur, shift);
                        if let Some(next) = next {
                            host.dispatch_ui(Some(next), "focus", &script::UiInit::default());
                            let _ = wake.send(RendererWake::Focus { navigation_id, node: next });
                        }
                    } else if init.key == "Enter" && !ctrl && !alt {
                        let target = host.dom().focused_node.or(node);
                        let is_text = target.is_some_and(|n| forms::is_text_field(&host.dom(), n) || forms::is_content_editable(&host.dom(), n));
                        if let Some(target) = target && !is_text {
                            if host.dispatch_ui(Some(target), "click", &script::UiInit::default()) {
                                match host.activate_control(target) {
                                    forms::Action::Changed(control) => {
                                        host.dispatch(Some(control), "input", true, false);
                                        host.dispatch(Some(control), "change", true, false);
                                    }
                                    forms::Action::FilePicker(control) => {
                                        let multiple = host.dom().attribute(control, "multiple").is_some();
                                        let _ = wake.send(RendererWake::OpenFilePicker { navigation_id, node: control, multiple });
                                    }
                                    forms::Action::Submit { form, submitter } => {
                                        report_creds(&host.dom(), Some(form), &mut credentials_reported);
                                        host.submit_form(form, submitter);
                                    }
                                    forms::Action::None => {
                                        let link = {
                                            let dom = host.dom();
                                            std::iter::successors(Some(target), |&n| dom.parent(n))
                                                .find(|&n| dom.element(n).is_some_and(|e| e.is_html("a") && e.attr("href").is_some()))
                                                .and_then(|a| dom.attribute(a, "href").map(|h| h.trim().to_string()))
                                                .filter(|h| !h.to_ascii_lowercase().starts_with("javascript:"))
                                                .and_then(|h| base.join(&h).ok())
                                        };
                                        if let Some(url) = link {
                                            let _ = wake.send(RendererWake::Navigate { navigation_id, url, post: None });
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    } else {
                        let is_editable = host.dom().focused_node.or(node).is_some_and(|n| {
                            host.dom().element(n).is_some_and(|e| e.is_html("input") || e.is_html("textarea") || e.is_html("select")) || forms::is_content_editable(&host.dom(), n)
                        });
                        if !is_editable && matches!(init.key.as_str(), " " | "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "PageUp" | "PageDown" | "Home" | "End") {
                            let _ = wake.send(RendererWake::KeyScroll {
                                navigation_id,
                                key: init.key,
                                shift,
                            });
                        }
                    }
                }
            }
            Ok(RendererScriptEvent::Page(PageEvent::Click(node, init))) => {
                if host.dispatch_ui(Some(node), "click", &init) {
                    match host.activate_control(node) {
                        forms::Action::Focus(control) => {
                            let _ = wake.send(RendererWake::Focus { navigation_id, node: control });
                        }
                        forms::Action::Changed(control) => {
                            if !std::iter::successors(Some(node), |&n| host.dom().parent(n)).any(|n| n == control) {
                                host.dispatch(Some(control), "click", true, false);
                            }
                            host.dispatch(Some(control), "input", true, false);
                            host.dispatch(Some(control), "change", true, false);
                        }
                        forms::Action::FilePicker(control) => {
                            let multiple = host.dom().attribute(control, "multiple").is_some();
                            let _ = wake.send(RendererWake::OpenFilePicker { navigation_id, node: control, multiple });
                        }
                        forms::Action::Submit { form, submitter } => {
                            report_creds(&host.dom(), Some(form), &mut credentials_reported);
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
                                    let _ = wake.send(RendererWake::OpenTab { navigation_id, url, activate: !ctrl });
                                } else {
                                    let _ = wake.send(RendererWake::Navigate { navigation_id, url, post: None });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(RendererScriptEvent::Page(PageEvent::Input(node, value, seq))) => {
                applied_input = applied_input.max(seq);
                let node = host.resolve_input_target(node);
                host.edit_control(node, &value);
                host.dispatch(Some(node), "input", true, false);
            }
            Ok(RendererScriptEvent::Page(PageEvent::Submit(node))) => {
                let node = host.resolve_input_target(node);
                let form = forms::form_of(&host.dom(), node);
                let how = form.and_then(|f| forms::implicit_submission(&host.dom(), f).map(|b| (f, b)));
                match how {
                    Some((form, Some(button))) => {
                        report_creds(&host.dom(), Some(form), &mut credentials_reported);
                        if host.dispatch(Some(button), "click", true, true) {
                            host.submit_form(form, Some(button));
                        }
                    }
                    Some((form, None)) => {
                        report_creds(&host.dom(), Some(form), &mut credentials_reported);
                        host.submit_form(form, None);
                    }
                    None => {}
                }
            }
            Ok(RendererScriptEvent::Page(PageEvent::Geometry(ver, nodes, boxes, hit, containers))) => {
                host.set_geometry_versioned_with_containers(ver, nodes, boxes, Some(hit), Some(containers));
            }
            Ok(RendererScriptEvent::Page(PageEvent::GeometryVersion(ver, nodes))) => {
                host.advance_geometry_version(ver, nodes);
            }
            Ok(RendererScriptEvent::Page(PageEvent::Scrolled(y))) => {
                scrolled_to = y;
                host.scrolled(y);
            }
            Ok(RendererScriptEvent::Page(PageEvent::Eval(code))) => host.eval_console(&code),
            Ok(RendererScriptEvent::Page(PageEvent::Frame(node, input))) => host.frame_input(node, input),
            Ok(RendererScriptEvent::Page(PageEvent::Scrollers(extents, overflow, size))) => {
                host.set_scroll_extents(extents);
                host.set_overflow_extents(overflow);
                host.set_page_size(size);
            }
            Ok(RendererScriptEvent::Page(PageEvent::ElementScrolled(node, to))) => host.element_scrolled(node, to),
            Ok(RendererScriptEvent::Page(PageEvent::Animations(evs))) => host.animation_events(&evs),
            Ok(RendererScriptEvent::Page(PageEvent::Traverse(delta))) => host.traverse_history(delta),
            Ok(RendererScriptEvent::Page(PageEvent::SetMuted(muted))) => host.set_tab_muted(muted),
            Ok(RendererScriptEvent::Page(PageEvent::Resized(w, h))) => {
                host.set_viewport(w, h);
                host.dispatch(None, "resize", false, false);
            }
            Ok(RendererScriptEvent::Page(PageEvent::FullscreenExited)) => {
                host.exit_fullscreen_from_window();
            }
            Ok(RendererScriptEvent::Page(PageEvent::FilesSelected(node, files))) => {
                let fakepath = files.first().map(|f| format!("C:\\fakepath\\{}", f.name)).unwrap_or_default();
                forms::set_files(node, files);
                host.with_dom_mut(|dom| dom.set_attribute(node, "value", &fakepath));
                host.dispatch(Some(node), "input", true, false);
                host.dispatch(Some(node), "change", true, false);
            }
            Ok(RendererScriptEvent::Page(PageEvent::AutofillCredentials { username, password, overwrite })) => {
                let filled = host.with_dom_mut(|dom| forms::fill_login_form(dom, &username, &password, overwrite));
                for node in filled {
                    host.dispatch(Some(node), "input", true, false);
                    host.dispatch(Some(node), "change", true, false);
                }
            }
            Ok(RendererScriptEvent::Page(PageEvent::SelectOption(..))) => {}
            Ok(RendererScriptEvent::Page(PageEvent::UserSelect(text, from, to))) => host.user_select(&text, from, to),
            Ok(RendererScriptEvent::Page(PageEvent::DevToolsDollarZero(node))) => host.set_dollar_zero(node),
            Ok(RendererScriptEvent::Page(PageEvent::DevToolsStyle(node, css))) => host.devtools_set_style(node, &css),
            Ok(RendererScriptEvent::Page(PageEvent::DevToolsAttr(node, name, val))) => host.devtools_set_attr(node, &name, &val),
            Ok(RendererScriptEvent::Page(PageEvent::DevToolsRemove(node))) => host.devtools_remove_node(node),
            Ok(RendererScriptEvent::Page(PageEvent::DevToolsDebugSync)) => host.sync_debugger(),
            Ok(RendererScriptEvent::Page(PageEvent::DevToolsProfiler(start))) => {
                if start {
                    host.start_js_profiler();
                } else {
                    let _ = host.stop_js_profiler();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                host.run_window_timers(&mut scroll_waiting);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let ev_ms = t_ev.elapsed().as_secs_f64() * 1000.0;
        if profile_js && ev_ms > 125.0 {
            eprintln!("[profile:window] {ev_label} {ev_ms:.1} ms\n{}", host.profile_top(8));
        }
        if perf {
            let ms = ev_ms;
            p_max_ms = p_max_ms.max(ms);
            match ev_kind {
                1 => { p_ui += 1; p_ui_ms += ms; }
                2 => { p_clicks += 1; p_clicks_ms += ms; eprintln!("[perf:script:click] handled in {ms:.1} ms"); }
                3 => { p_timers += 1; p_timers_ms += ms; }
                _ => {}
            }
        }

        if let Some(url) = host.take_navigation() {
            report_creds(&host.dom(), None, &mut credentials_reported);
            let _ = wake.send(RendererWake::Navigate { navigation_id, url, post: host.take_navigation_post() });
        }
        for url in host.take_open_tabs() {
            let _ = wake.send(RendererWake::OpenTab { navigation_id, url, activate: true });
        }
        if let Some(fs_node) = host.take_fullscreen_change() {
            let video = fs_node.and_then(|node| {
                let dom = host.dom();
                let mut videos = std::iter::once(node).chain(dom.composed_descendants(node))
                    .filter(|&n| dom.element(n).is_some_and(|el| el.is_html("video")));
                let first = videos.next()?;
                videos.next().is_none().then_some(first as u64)
            });
            let _ = wake.send(RendererWake::Fullscreen { navigation_id, enter: fs_node.is_some(), video });
        }
        let audible = host.has_audible_media();
        if audible != last_audible {
            last_audible = audible;
            let _ = wake.send(RendererWake::AudioState { navigation_id, audible });
        }
        let mut scroll_req = host.take_scroll_request();
        for change in host.take_history_changes() {
            let _ = wake.send(RendererWake::PageHistory { navigation_id, change });
        }
        if let Some(node) = host.take_focus() {
            let _ = wake.send(RendererWake::Focus { navigation_id, node });
        }
        // The caret and the selection, for the browser to draw.
        if let Some(sel) = host.selection_state(selection_seen) {
            selection_seen = sel.version;
            let _ = wake.send(RendererWake::EditState { navigation_id, paint: sel.paint() });
        }
        host.tend_frames();
        if let Some(url) = host.take_top_navigation() {
            let _ = wake.send(RendererWake::Navigate { navigation_id, url, post: None });
        }
        let elem_scrolls = host.take_element_scrolls();
        let passed = host.take_frame_unscrolled();
        if passed != 0.0 {
            scroll_req = Some((scrolled_to + passed).max(0.0));
        }
        let mut frames = video_pictures(&host);
        if !host.has_due_timers() {
            frames.extend(host.take_frame_pictures().into_iter().map(|(node, img)| (node, Picture::from_image(img))));
        }
        if !frames.is_empty() && wake.send(RendererWake::Frames { navigation_id, frames }).is_err() {
            return;
        }
        let canvases = canvas_pictures(&host);
        let turn_dirty = host.take_dirty();
        if turn_dirty {
            pending_snapshot = true;
            pending_style_dirty.merge(host.take_ui_style_dirty());
            pending_hints.merge(host.take_ui_mutation_hints());
            pending_resources_dirty |= host.take_ui_resources_dirty_mask();
            pending_canvases.extend(canvases);
        } else if !canvases.is_empty() {
            let frames: Vec<(NodeId, Picture)> = canvases.into_iter().collect();
            if wake.send(RendererWake::Frames { navigation_id, frames }).is_err() {
                return;
            }
        }
        // Coalesce script scroll updates (`window.scrollTo` / `el.scrollTop = ...`)
        // with pending DOM snapshots so a single frame that both scrolls and
        // mutates the DOM (e.g. virtualized lists or live feeds) never wakes the
        // renderer for an extra intermediate layout + paint before `Updated`.
        if pending_snapshot {
            if let Some(y) = scroll_req {
                pending_scroll_to = Some(y);
            }
            for (node, to) in elem_scrolls {
                if let Some(existing) = pending_element_scrolls.iter_mut().find(|(n, _)| *n == node) {
                    existing.1 = to;
                } else {
                    pending_element_scrolls.push((node, to));
                }
            }
        } else {
            if let Some(y) = scroll_req.or_else(|| pending_scroll_to.take()) {
                let _ = wake.send(RendererWake::ScrollTo { navigation_id, y });
            }
            for (node, to) in pending_element_scrolls.drain(..).chain(elem_scrolls) {
                let _ = wake.send(RendererWake::ElementScroll { navigation_id, node, to });
            }
        }
        let from_user = matches!(ev_kind, 1 | 2);
        if from_user {
            last_user_input_at = Some(Instant::now());
        }
        let interactive = from_user || last_user_input_at.is_some_and(|t| t.elapsed() < Duration::from_millis(200));
        let due_soon = host.next_timer().is_some_and(|due| due.saturating_duration_since(Instant::now()) < Duration::from_millis(5));
        let snap_interval = if !interactive && pending_resources_dirty == 0 && matches!(pending_style_dirty, script::StyleDirty::Full) && host.dom().nodes.len() > 2000 {
            Duration::from_millis(120)
        } else {
            Duration::from_millis(30)
        };
        let has_more_user_input = queued.iter().any(|e| match e {
            RendererScriptEvent::Page(PageEvent::Ui(_, kind, _)) => !matches!(*kind, "pointermove" | "mousemove"),
            RendererScriptEvent::Page(
                PageEvent::Click(..) | PageEvent::Input(..) | PageEvent::Submit(..) | PageEvent::Traverse(..)
            ) => true,
            _ => false,
        });
        if !has_more_user_input {
            urgent_input.store(false, Ordering::Relaxed);
        }
        // A mouseover/mouseout handler can already have changed the visible
        // card (adding or removing hover classes). Let the renderer start
        // while the script thread runs the following move handlers (which can
        // synchronously measure the new DOM). Keep batching if another
        // boundary, click, edit, or traverse is queued.
        let entered = matches!(ui_kind_opt, Some("mouseover" | "mouseout")) && !has_more_user_input;
        let ready_to_send = pending_snapshot
            && if interactive {
                !has_more_user_input || entered
            } else if !has_more_user_input {
                last_snapshot.is_none_or(|p| p.elapsed() >= snap_interval)
                    || (queued.is_empty() && !due_soon && !matches!(pending_style_dirty, script::StyleDirty::Full))
            } else {
                false
            };
        let mut snap_clone_ms = 0.0f64;
        let mut snap_sheets_ms = 0.0f64;
        let mut snap_style_label: &'static str = "none";
        let mut snap_roots = 0usize;
        if ready_to_send {
            pending_snapshot = false;
            let style_dirty = std::mem::take(&mut pending_style_dirty);
            let hints = std::mem::take(&mut pending_hints);
            match &style_dirty {
                script::StyleDirty::Clean => snap_style_label = "clean",
                script::StyleDirty::Subtrees(r) => {
                    snap_style_label = "sub";
                    snap_roots = r.len();
                }
                script::StyleDirty::Full => snap_style_label = "full",
            }
            let resources_dirty = std::mem::replace(&mut pending_resources_dirty, 0);
            last_snapshot = Some(Instant::now());
            let dom_version = host.dom_version();
            let t_clone = Instant::now();
            let dom = host.dom().clone();
            snap_clone_ms = t_clone.elapsed().as_secs_f64() * 1000.0;
            if perf {
                p_snaps += 1;
                p_clone_ms += snap_clone_ms;
            }
            let title = dom.title();
            let mut images = std::mem::take(&mut pending_canvases);
            let sheets_undelivered = known_sheets.borrow().as_ref().is_some_and(|s| s.key.last().is_some_and(|k| k == UNDELIVERED_KEY));
            let t_sheets = Instant::now();
            let mut deferred_lazy: Vec<(NodeId, Url)> = Vec::new();
            if resources_dirty & script::UI_RES_IMAGES != 0 {
                // Prune detached nodes (including inside detached subtrees) from
                // `seen_images` when approaching MAX_IMAGES so SPA navigations
                // never exhaust the cap or pay parent walks on every scroll tick.
                if seen_images.len() >= crate::MAX_IMAGES / 2 {
                    seen_images.retain(|(n, _)| *n < dom.nodes.len() && crate::is_node_connected(&dom, *n));
                }
                let mut to_fetch: Vec<(NodeId, Url)> = Vec::new();
                for (node, img_url) in images_to_fetch_with_csp(&dom, &doc_url, &base, &mut loaded.image_sources, &csp) {
                    loaded.image_sources.insert(node, img_url.clone());
                    let img_url_str = img_url.to_string();
                    if !seen_images.insert((node, img_url_str.clone())) {
                        continue;
                    }
                    // Reuse images already decoded by `canvas_js::loadImage` (preserving
                    // multi-frame `AnimatedPicture` state) to avoid a second fetch/decode.
                    if let Some(pic) = host.cached_picture(&img_url_str) {
                        images.insert(node, pic);
                    } else {
                        to_fetch.push((node, img_url));
                    }
                }
                let (eager, lazy) = split_lazy_images(&dom, to_fetch, true);
                if std::env::var_os("SLOP_DEBUG_IMAGES").is_some() {
                    eprintln!("images: {} now, {} lazy, {} reused", eager.len(), lazy.len(), images.len());
                }
                let mut to_fetch = eager;
                deferred_lazy = lazy;
                if !to_fetch.is_empty() {
                    let (_, vh) = host.viewport();
                    let rect_of = |n: NodeId| {
                        std::iter::successors(Some(n), |&cur| dom.parent(cur))
                            .take(5)
                            .take_while(|&cur| !dom.element(cur).is_some_and(|e| e.is_html("body") || e.is_html("html")))
                            .find_map(|cur| host.node_rect(cur).filter(|r| r[2] > 0.0 || r[3] > 0.0))
                    };
                    prioritize_images_for_viewport(&mut to_fetch, rect_of, scrolled_to, vh);
                    spawn_image_waves(client.clone(), wake.clone(), navigation_id, loaded.options.clone(), to_fetch);
                }
            }
            let sheets = if (resources_dirty & script::UI_RES_SHEETS != 0) || sheets_undelivered {
                let fresh = style_sheets_with_csp(&client, &dom, &doc_url, &base, &loaded.options, known_sheets.borrow_mut().take(), &csp);
                let sheets = fresh.new.then(|| fresh.sheets.clone());
                if let Some(s) = &sheets {
                    host.set_sheets(s.clone());
                }
                *known_sheets.borrow_mut() = Some(fresh);
                sheets
            } else {
                None
            };
            // Fetch only newly added inline `background-image: url(...)` URLs
            // (e.g. YouTube seek-bar storyboard previews and posters) without
            // re-styling the whole document or re-fetching already-seen URLs.
            if resources_dirty & script::UI_RES_BG != 0 {
                let mut new_bgs: Vec<(String, Url)> = Vec::new();
                for n in dom.composed_descendants(slop_html::Document::ROOT) {
                    let Some(style_attr) = dom.element(n).and_then(|e| e.attr("style")) else { continue };
                    if !style_attr.contains("url(") {
                        continue;
                    }
                    let mut rest = style_attr;
                    while let Some(pos) = rest.find("url(") {
                        rest = &rest[pos + 4..];
                        let Some(end) = rest.find(')') else { break };
                        let raw = rest[..end].trim().trim_matches(|c| c == '"' || c == '\'').trim();
                        rest = &rest[end + 1..];
                        if raw.is_empty() || raw.starts_with('#') || !seen_backgrounds.insert(raw.to_string()) {
                            continue;
                        }
                        if let Ok(u) = base.join(raw) {
                            let u = csp.upgrade_url(&u);
                            if csp.allows_image(&doc_url, &u) {
                                new_bgs.push((raw.to_string(), u));
                            }
                        }
                    }
                }
                if !new_bgs.is_empty() {
                    let bg_c = client.clone();
                    let bg_w = wake.clone();
                    let bg_o = loaded.options.clone();
                    std::thread::spawn(move || {
                        let backgrounds: HashMap<String, Picture> = parallel(&new_bgs, |(key, img_url)| {
                            fetch_picture(&bg_c, img_url, &bg_o).map(|pic| (key.clone(), pic))
                        })
                        .into_iter()
                        .flatten()
                        .collect();
                        if !backgrounds.is_empty() {
                            let _ = bg_w.send(RendererWake::BackgroundsReady { navigation_id, backgrounds });
                        }
                    });
                }
            }
            snap_sheets_ms = t_sheets.elapsed().as_secs_f64() * 1000.0;
            if perf {
                p_sheets_ms += snap_sheets_ms;
            }
            let scroll_to = pending_scroll_to.take();
            let element_scrolls = std::mem::take(&mut pending_element_scrolls);
            let container_sizes = host.container_sizes_snapshot_since(&mut last_container_ver);
            if wake.send(RendererWake::Updated { navigation_id, dom, dom_version, applied_input, title, images, sheets, style_dirty, hints, scroll_to, element_scrolls, container_sizes }).is_err() {
                return;
            }
            // Send lazy images AFTER `Updated` so `release_lazy_images()`
            // sees the newly laid-out boxes instead of the previous layout.
            defer_lazy_images(&wake, navigation_id, deferred_lazy, &loaded.options);
        }
        if let Ok(mut sp) = script_perf.lock() {
            sp.qmax = sp.qmax.max(qlen_now);
            sp.max_turn_ms = sp.max_turn_ms.max(ev_ms);
            match ev_kind {
                1 => {
                    sp.ui += 1;
                    sp.ui_ms += ev_ms;
                    if sp.recent_ui_turns.len() >= 32 {
                        sp.recent_ui_turns.pop_front();
                    }
                    sp.recent_ui_turns.push_back(ScriptUiTurnRecord {
                        kind: ui_kind_opt.unwrap_or("ui"),
                        queue_wait_ms: ui_queue_wait_ms,
                        dispatch_ms: ev_ms,
                        dirty: turn_dirty,
                        snap_sent: ready_to_send,
                        clone_ms: snap_clone_ms,
                        style_dirty: snap_style_label,
                        roots: snap_roots,
                    });
                }
                2 => {
                    sp.clicks += 1;
                    sp.clicks_ms += ev_ms;
                }
                3 => {
                    sp.timers += 1;
                    sp.timers_ms += ev_ms;
                }
                _ => {
                    sp.other += 1;
                    sp.other_ms += ev_ms;
                }
            }
            if ready_to_send {
                sp.snaps += 1;
                sp.clone_ms += snap_clone_ms;
                sp.sheets_ms += snap_sheets_ms;
            }
            if ev_ms >= 15.0 {
                if sp.recent_slow_turns.len() >= 16 {
                    sp.recent_slow_turns.pop_front();
                }
                sp.recent_slow_turns.push_back((ev_label, ev_ms));
            }
        }
        if perf && perf_t0.elapsed() >= Duration::from_secs(1) {
            eprintln!(
                "[perf:script] timers={} ({:.1}ms) ui={} ({:.1}ms) clicks={} ({:.1}ms) max={:.1}ms | snaps={} clone={:.1}ms sheets={:.1}ms | qmax={}",
                p_timers, p_timers_ms, p_ui, p_ui_ms, p_clicks, p_clicks_ms, p_max_ms, p_snaps, p_clone_ms, p_sheets_ms, p_qmax
            );
            perf_t0 = Instant::now();
            (p_timers, p_timers_ms, p_max_ms, p_ui, p_ui_ms, p_clicks, p_clicks_ms) = (0, 0.0, 0.0, 0, 0.0, 0, 0.0);
            (p_snaps, p_clone_ms, p_sheets_ms, p_qmax) = (0, 0.0, 0.0, 0);
        }
    }
}

fn run_renderer(transport: Transport, sandbox_summary: String) -> i32 {
    let Ok((tx, rx)) = start_channel(transport, "renderer-ipc") else {
        return 2;
    };
    // Install process-wide IPC brokers before touching any web content.
    script::set_storage_broker(Arc::new(IpcStorageBroker { tx: tx.clone() }));
    crate::sysdec::set_broker(Arc::new(crate::media_process::IpcCodecProvider::new(tx.clone())));
    crate::audio::set_broker(Arc::new(IpcAudioBroker { tx: tx.clone() }));
    {
        let font_tx = tx.clone();
        slop_gfx::set_font_file_broker(Arc::new(move |path| {
            let req = BrokerRequest::FontRead { path: path.to_string_lossy().into_owned() };
            let raw = font_tx.call(tags::BROKER_RPC, &req.to_bytes()).ok()?;
            match BrokerResponse::from_bytes(&raw).ok()? {
                BrokerResponse::FontBytes(bytes) => bytes,
                _ => None,
            }
        }));
    }
    let oopifs: OopifMap = Arc::new(Mutex::new(OopifRegistry::default()));
    {
        let oopif_tx = tx.clone();
        let oopif_map = Arc::clone(&oopifs);
        crate::frames::set_oopif_spawner(Arc::new(move |node, url, size, scripts, name, _parent_origin| {
            let req = BrokerRequest::OopifSpawn {
                url: url.to_string(),
                width: size.0.max(1),
                height: size.1.max(1),
                scripts,
                name,
            };
            let raw = oopif_tx.call(tags::BROKER_RPC, &req.to_bytes()).ok()?;
            let frame_id = match BrokerResponse::from_bytes(&raw).ok()? {
                BrokerResponse::OopifSpawned(Ok(id)) => id,
                _ => return None,
            };
            let (to_tx, to_rx) = mpsc::channel::<crate::frames::ToFrame>();
            let (from_tx, from_rx) = mpsc::channel::<crate::frames::FromFrame>();
            let active = Arc::new(AtomicBool::new(true));
            let outbox = Arc::new(AtomicUsize::new(0));
            {
                let mut reg = oopif_map.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(early_img) = reg.pending_pictures.remove(&frame_id) {
                    outbox.fetch_add(1, Ordering::SeqCst);
                    if from_tx.send(crate::frames::FromFrame::Picture(early_img)).is_err() {
                        outbox.fetch_sub(1, Ordering::SeqCst);
                    } else {
                        active.store(false, Ordering::SeqCst);
                    }
                }
                reg.locals.insert(
                    frame_id,
                    OopifLocal { node, from_tx, outbox: Arc::clone(&outbox), active: Arc::clone(&active) },
                );
            }
            let fwd_tx = oopif_tx.clone();
            let fwd_map = Arc::clone(&oopif_map);
            let fwd_active = Arc::clone(&active);
            let _ = std::thread::Builder::new()
                .name(format!("oopif-fwd-{frame_id}"))
                .spawn(move || {
                    while let Ok(msg) = to_rx.recv() {
                        let req = match msg {
                            crate::frames::ToFrame::Click { x, y } => BrokerRequest::OopifClick { frame_id, x, y },
                            crate::frames::ToFrame::Wheel { dy } => BrokerRequest::OopifWheel { frame_id, dy },
                            crate::frames::ToFrame::Key(k) => {
                                let (kind, text) = match k {
                                    crate::frames::Key::Text(t) => (0, t),
                                    crate::frames::Key::Backspace => (1, String::new()),
                                    crate::frames::Key::Enter => (2, String::new()),
                                };
                                BrokerRequest::OopifKey { frame_id, kind, text }
                            }
                            crate::frames::ToFrame::Resize(width, height) => BrokerRequest::OopifResize { frame_id, width, height },
                            crate::frames::ToFrame::Message { json, buffers, origin: _, source_name } => {
                                BrokerRequest::OopifPostMessage { frame_id, json, buffers, source_name }
                            }
                            crate::frames::ToFrame::Close => break,
                        };
                        if fwd_tx.call(tags::BROKER_RPC, &req.to_bytes()).is_err() {
                            break;
                        }
                    }
                    fwd_active.store(false, Ordering::SeqCst);
                    {
                        let mut reg = fwd_map.lock().unwrap_or_else(|e| e.into_inner());
                        reg.locals.remove(&frame_id);
                        reg.pending_pictures.remove(&frame_id);
                    }
                    if !fwd_tx.is_closed() {
                        let _ = fwd_tx.call(tags::BROKER_RPC, &BrokerRequest::OopifClose { frame_id }.to_bytes());
                    }
                });
            Some(crate::frames::Handle {
                to: to_tx,
                from: from_rx,
                active,
                outbox,
                src: url.to_string(),
                size,
                done: None,
            })
        }));
    }
    let client = Arc::new(Client::with_broker(Arc::new(IpcNetworkBroker::new(tx.clone()))));

    let (wake_tx, wake_rx) = mpsc::channel::<RendererWake>();
    let ipc_wake = wake_tx.clone();
    std::thread::Builder::new()
        .name("renderer-ipc-dispatch".into())
        .spawn(move || {
            while let Ok(msg) = rx.recv() {
                if let Incoming::Push { tag: tags::BROWSER_TO_RENDERER, payload, .. } = msg
                    && let Ok(cmd) = BrowserToRenderer::from_bytes(&payload)
                {
                    if ipc_wake.send(RendererWake::Browser(cmd)).is_err() {
                        break;
                    }
                }
            }
            let _ = ipc_wake.send(RendererWake::Disconnected);
        })
        .expect("spawn ipc dispatch");

    let mut state = RendererState::new(tx.clone(), client, wake_tx, oopifs);
    state.send_event(&RendererToBrowser::Ready { pid: std::process::id(), sandbox: sandbox_summary });

    'renderer: loop {
        let wait_timeout = state
            .next_css_frame()
            .into_iter()
            .chain(state.next_image_animation_wait())
            .chain(state.next_a11y_wait())
            .chain(state.next_deferred_layout_wait())
            .min();
        let first_ev = if let Some(timeout) = wait_timeout {
            match wake_rx.recv_timeout(timeout) {
                Ok(ev) => Some(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break 'renderer,
            }
        } else {
            match wake_rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => break 'renderer,
            }
        };
        // Drain every already-queued event into a single batch so rapid video
        // frames, DOM snapshots, image arrivals, and mouse moves coalesce into
        // at most one incremental relayout + one paint per turn, and clicks
        // are never starved behind a backlog of stale frames.
        let mut batch = Vec::with_capacity(16);
        if let Some(ev) = first_ev {
            batch.push(ev);
        }
        while let Ok(more) = wake_rx.try_recv() {
            batch.push(more);
        }
        // Coalesce all `Browser(MouseMove)` events in the batch (even when
        // interleaved with video frames or DOM snapshots) so only the last
        // `MouseMove` is processed, keeping its final position in order.
        let last_move_idx = batch
            .iter()
            .rposition(|ev| matches!(ev, RendererWake::Browser(BrowserToRenderer::MouseMove { .. })));
        let coalesced = batch.into_iter().enumerate().filter_map(|(i, ev)| {
            if matches!(ev, RendererWake::Browser(BrowserToRenderer::MouseMove { .. }))
                && Some(i) != last_move_idx
            {
                None
            } else {
                Some(ev)
            }
        });
        for ev in coalesced {
            match ev {
                RendererWake::Disconnected => break 'renderer,
                RendererWake::Browser(cmd) => match cmd {
                    BrowserToRenderer::Init { width_px, height_px, scale, zoom, text_only_zoom, scripts_enabled, session_id } => {
                        state.width_px = width_px.max(1);
                        state.height_px = height_px.max(1);
                        state.scale = scale.max(0.5);
                        state.zoom = zoom.max(0.25);
                        state.text_only_zoom = text_only_zoom;
                        crate::script::set_device_pixel_ratio(state.page_scale());
                        crate::script::set_text_zoom(state.text_zoom());
                        state.scripts_enabled = scripts_enabled;
                        state.session_id = session_id;
                        state.invalidate_shm();
                    }
                    BrowserToRenderer::Navigate { navigation_id, url, reload, hard, post, initiator } => {
                        state.start_navigation(navigation_id, url, reload, hard, post, initiator);
                    }
                    BrowserToRenderer::Resize { width_px, height_px, scale, zoom, text_only_zoom } => {
                        let changed = state.width_px != width_px
                            || state.height_px != height_px
                            || (state.scale - scale).abs() > 1e-4
                            || (state.zoom - zoom).abs() > 1e-4
                            || state.text_only_zoom != text_only_zoom;
                        if changed {
                            let old_vp = state.viewport_css();
                            state.width_px = width_px.max(1);
                            state.height_px = height_px.max(1);
                            state.scale = scale.max(0.5);
                            state.zoom = zoom.max(0.25);
                            state.text_only_zoom = text_only_zoom;
                            crate::script::set_device_pixel_ratio(state.page_scale());
                            crate::script::set_text_zoom(state.text_zoom());
                            state.invalidate_shm();
                            if state.live {
                                let (vw, vh) = state.viewport_css();
                                if (vw - old_vp.0).abs() > 0.25 || (vh - old_vp.1).abs() > 0.25 {
                                    state.script_viewport = (vw, vh);
                                    let _ = state.send_page_event(PageEvent::Resized(vw, vh));
                                }
                            }
                            state.last_scroll_input = None;
                            state.last_heavy_layout = None;
                            state.last_layout_ms = 0.0;
                            state.mark_full_relayout();
                        }
                    }
                    BrowserToRenderer::ScrollTo { scroll_y } => {
                        let clamped = scroll_y.clamp(0.0, state.max_scroll());
                        if (clamped - state.scroll_y).abs() >= 0.5 || (clamped == 0.0 && state.scroll_y > 0.0) {
                            state.scroll_y = clamped;
                            state.last_scroll_input = Some(Instant::now());
                            if state.live {
                                let _ = state.send_page_event(PageEvent::Scrolled(state.scroll_y));
                            }
                            state.needs_paint = true;
                        }
                    }
                    BrowserToRenderer::ScrollBy { dx, dy, x_css, y_css, wheel } => {
                        state.cursor_css = (x_css, y_css);
                        let hit = state.hit_node(x_css, y_css);
                        if state.live && let Some(delta) = wheel {
                            let init = script::UiInit { x: x_css, y: y_css, delta, ..Default::default() };
                            let _ = state.send_page_event(PageEvent::Ui(hit, "wheel", init));
                        }
                        // Scroll the innermost `overflow: auto/scroll` container under
                        // the cursor (e.g. YouTube's quality menu, playlist, guide) first.
                        let mut scrolled_inner = false;
                        if let (Some(hit_node), Some(page), Some(layout)) = (hit, &state.page, &state.layout) {
                            let found = std::iter::successors(Some(hit_node), |&n| page.dom.parent(n))
                                .find_map(|anc| crate::element_scroll_step(&layout.scrollers, &state.element_scroll, anc, dx, dy).map(|to| (anc, to)));
                            if let Some((anc, next)) = found {
                                let fast_scroll = !layout.inner_stickies.keys().any(|&(sc, _)| sc == anc);
                                state.element_scroll.insert(anc, next);
                                if state.live {
                                    let _ = state.send_page_event(PageEvent::ElementScrolled(anc, next));
                                }
                                if fast_scroll {
                                    state.element_scroll_needs_relayout = true;
                                    state.last_scroll_input = Some(Instant::now());
                                    if !state.scrolled_elements.contains(&anc) {
                                        state.scrolled_elements.push(anc);
                                    }
                                    state.needs_paint = true;
                                } else {
                                    state.mark_keep_styles();
                                }
                                scrolled_inner = true;
                            }
                        }
                        if !scrolled_inner && dx != 0.0 {
                            state.scroll_page_x_by(dx);
                        }
                        if !scrolled_inner && dy != 0.0 {
                            let clamped = (state.scroll_y + dy).clamp(0.0, state.max_scroll());
                            if (clamped - state.scroll_y).abs() >= 0.5 {
                                state.scroll_y = clamped;
                                state.last_scroll_input = Some(Instant::now());
                                if state.live {
                                    let _ = state.send_page_event(PageEvent::Scrolled(state.scroll_y));
                                }
                                state.needs_paint = true;
                            }
                        }
                    }
                    BrowserToRenderer::MouseMove { x_css, y_css, buttons } => {
                        state.handle_mouse_move(x_css, y_css, buttons);
                    }
                    BrowserToRenderer::MouseDown { x_css, y_css, button, buttons, modifiers } => {
                        if std::mem::take(&mut state.element_scroll_needs_relayout) {
                            state.mark_keep_styles();
                            state.flush_render();
                        }
                        let node = state.hit_node(x_css, y_css);
                        if button == 0 {
                            state.press_node = node;
                            state.set_active_node(node);
                        }
                        if state.live {
                            let p_init = script::UiInit {
                                x: x_css,
                                y: y_css,
                                button: i16::from(button),
                                buttons,
                                modifiers,
                                ..Default::default()
                            };
                            let m_init = script::UiInit { detail: 1, ..p_init.clone() };
                            let _ = state.send_page_event(PageEvent::Ui(node, "pointerdown", p_init));
                            let _ = state.send_page_event(PageEvent::Ui(node, "mousedown", m_init));
                        }
                    }
                    BrowserToRenderer::MouseUp { x_css, y_css, button, buttons, modifiers } => {
                        let hit = state.hit_node(x_css, y_css);
                        let node = hit.or(state.press_node);
                        if button == 0 {
                            state.set_active_node(None);
                        }
                        if state.live {
                            let p_init = script::UiInit {
                                x: x_css,
                                y: y_css,
                                button: i16::from(button),
                                buttons,
                                modifiers,
                                ..Default::default()
                            };
                            let m_init = script::UiInit { detail: 1, ..p_init.clone() };
                            let _ = state.send_page_event(PageEvent::Ui(node, "pointerup", p_init));
                            let _ = state.send_page_event(PageEvent::Ui(node, "mouseup", m_init));
                        }
                    }
                    BrowserToRenderer::Click { x_css, y_css, button, modifiers } => {
                        state.a11y_urgent = true;
                        state.handle_click(x_css, y_css, button, modifiers);
                    }
                    BrowserToRenderer::Key { down, key, code, key_code, repeat, text, modifiers } => {
                        state.a11y_urgent = true;
                        state.handle_key(down, key, code, key_code, repeat, text, modifiers);
                    }
                    BrowserToRenderer::Eval { code } => {
                        if state.live {
                            let _ = state.send_page_event(PageEvent::Eval(code));
                        }
                    }
                    BrowserToRenderer::Traverse { delta } => {
                        state.a11y_urgent = true;
                        if state.live {
                            let _ = state.send_page_event(PageEvent::Traverse(delta));
                        }
                    }
                    BrowserToRenderer::SetMuted { muted } => {
                        if state.live {
                            let _ = state.send_page_event(PageEvent::SetMuted(muted));
                        }
                    }
                    BrowserToRenderer::RunSandboxSelfTest => {
                        let (ok, detail) = sandbox_selftest();
                        state.send_event(&RendererToBrowser::SandboxSelfTestResult { ok, detail });
                    }
                    BrowserToRenderer::OopifPicture { frame_id, width, height, rgba } => {
                        let img = slop_image::Image { width, height, rgba };
                        let mut reg = state.oopifs.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = reg.locals.get(&frame_id) {
                            entry.outbox.fetch_add(1, Ordering::SeqCst);
                            if entry.from_tx.send(crate::frames::FromFrame::Picture(img)).is_err() {
                                entry.outbox.fetch_sub(1, Ordering::SeqCst);
                            } else {
                                entry.active.store(false, Ordering::SeqCst);
                                notify_script_wake();
                            }
                        } else {
                            reg.pending_pictures.insert(frame_id, img);
                        }
                    }
                    BrowserToRenderer::OopifMessage { frame_id, json, buffers, origin } => {
                        if let Some(entry) = state.oopifs.lock().unwrap_or_else(|e| e.into_inner()).locals.get(&frame_id) {
                            entry.outbox.fetch_add(1, Ordering::SeqCst);
                            if entry.from_tx.send(crate::frames::FromFrame::Message { json, buffers, origin }).is_err() {
                                entry.outbox.fetch_sub(1, Ordering::SeqCst);
                            } else {
                                notify_script_wake();
                            }
                        }
                    }
                    BrowserToRenderer::OopifNavigateTop { frame_id, url } => {
                        if let Ok(parsed) = Url::parse(&url)
                            && let Some(entry) = state.oopifs.lock().unwrap_or_else(|e| e.into_inner()).locals.get(&frame_id)
                        {
                            entry.outbox.fetch_add(1, Ordering::SeqCst);
                            if entry.from_tx.send(crate::frames::FromFrame::Navigate(parsed)).is_err() {
                                entry.outbox.fetch_sub(1, Ordering::SeqCst);
                            } else {
                                notify_script_wake();
                            }
                        }
                    }
                    BrowserToRenderer::DeliverPostMessage { json, buffers, origin } => {
                        if let (true, Some(events)) = (state.live, &state.page_events) {
                            let _ = events.send(RendererScriptEvent::PostMessage { json, buffers, origin, source_name: None });
                        }
                    }
                    BrowserToRenderer::BroadcastDeliver { channel, origin, json, buffers } => {
                        if let (true, Some(events)) = (state.live, &state.page_events) {
                            let _ = events.send(RendererScriptEvent::BroadcastDeliver { channel, origin, json, buffers });
                        }
                    }
                    BrowserToRenderer::WindowMessage { source_window_id, origin, target_origin, json, buffers } => {
                        if let (true, Some(events)) = (state.live, &state.page_events) {
                            let _ = events.send(RendererScriptEvent::WindowMessage {
                                source_window_id,
                                origin,
                                target_origin,
                                json,
                                buffers,
                            });
                        }
                    }
                    BrowserToRenderer::WindowClosed { window_id } => {
                        if let (true, Some(events)) = (state.live, &state.page_events) {
                            let _ = events.send(RendererScriptEvent::WindowClosed { window_id });
                        }
                    }
                    BrowserToRenderer::SetWindowOpener { opener_window_id } => {
                        if let (true, Some(events)) = (state.live, &state.page_events) {
                            let _ = events.send(RendererScriptEvent::SetWindowOpener { opener_window_id });
                        }
                    }
                    BrowserToRenderer::VideoOverlay { enabled } => {
                        state.video.enabled = enabled && std::env::var_os("SLOP_NO_VIDEO_OVERLAY").is_none_or(|v| v.is_empty() || v == "0");
                        if debug_video_overlay() {
                            eprintln!("[video-overlay] browser draws videos: {enabled}; here: {}", state.video.enabled);
                        }
                        state.full_paint = true;
                        state.needs_paint = true;
                    }
                    BrowserToRenderer::FullscreenExited => {
                        if state.live {
                            let _ = state.send_page_event(PageEvent::FullscreenExited);
                        }
                    }
                    BrowserToRenderer::DebugInspect { id, kind } => {
                        let (content_type, body) = state.debug_inspect(&kind);
                        state.send_event(&RendererToBrowser::DebugInspectResult { id, content_type, body });
                    }
                    BrowserToRenderer::Find { query, index } => {
                        state.apply_find(query, index as usize);
                    }
                    BrowserToRenderer::FilesPicked { navigation_id, node, files } => {
                        if navigation_id == state.navigation_id && !files.is_empty() {
                            let node = node as NodeId;
                            let selected: Vec<forms::SelectedFile> = files
                                .into_iter()
                                .map(|(name, content_type, data)| forms::SelectedFile { name, content_type, data })
                                .collect();
                            let fakepath = selected.first().map(|f| format!("C:\\fakepath\\{}", f.name)).unwrap_or_default();
                            forms::set_files(node, selected.clone());
                            if let Some(page) = &mut state.page && node < page.dom.nodes.len() {
                                page.dom.set_attribute(node, "value", &fakepath);
                            }
                            if state.live {
                                let _ = state.send_page_event(PageEvent::FilesSelected(node, selected));
                            }
                            state.relayout_and_paint();
                        }
                    }
                    BrowserToRenderer::AutofillCredentials { navigation_id, username, password, overwrite } => {
                        if navigation_id == state.navigation_id {
                            if let Some(page) = &mut state.page {
                                forms::fill_login_form(&mut page.dom, &username, &password, overwrite);
                            }
                            if state.live {
                                let _ = state.send_page_event(PageEvent::AutofillCredentials { username, password, overwrite });
                            }
                            state.relayout_and_paint();
                        }
                    }
                    BrowserToRenderer::A11yAction { navigation_id, dom_node, action, value } => {
                        if navigation_id == state.navigation_id {
                            let node = dom_node as NodeId;
                            let valid = state.page.as_ref().is_some_and(|p| node < p.dom.nodes.len());
                            if valid {
                                match action {
                                    slop_ipc::A11Y_ACTION_INVOKE | slop_ipc::A11Y_ACTION_TOGGLE => {
                                        if state.live {
                                            let _ = state.send_page_event(PageEvent::Click(node, script::UiInit::default()));
                                        } else if let Some(page) = &mut state.page {
                                            let act = forms::click(&mut page.dom, node);
                                            match act {
                                                forms::Action::Focus(c) => {
                                                    state.focus = Some(c);
                                                    state.relayout_and_paint();
                                                }
                                                forms::Action::Changed(_) => state.relayout_and_paint(),
                                                forms::Action::Submit { form, submitter } => {
                                                    let sub = forms::submission(&page.dom, &page.base, &page.url, form, submitter);
                                                    if let Some(sub) = sub {
                                                        state.send_event(&RendererToBrowser::NavigateRequest {
                                                            navigation_id,
                                                            url: sub.url.to_string(),
                                                            post: sub.post,
                                                        });
                                                    }
                                                }
                                                _ => {
                                                    if let Some(Ok(url)) = page.link_target(node) {
                                                        state.send_event(&RendererToBrowser::NavigateRequest {
                                                            navigation_id,
                                                            url: url.to_string(),
                                                            post: None,
                                                        });
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    slop_ipc::A11Y_ACTION_FOCUS => {
                                        state.focus = Some(node);
                                        state.sync_dom_interactive_state();
                                        state.scroll_node_into_view(node);
                                        state.relayout_and_paint();
                                    }
                                    slop_ipc::A11Y_ACTION_SET_VALUE => {
                                        if let Some(page) = &mut state.page {
                                            forms::set_value(&mut page.dom, node, &value);
                                        }
                                        if state.live {
                                            let _ = state.send_page_event(PageEvent::Input(node, value, 0));
                                        }
                                        state.relayout_and_paint();
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    BrowserToRenderer::Shutdown => break 'renderer,
                },
                RendererWake::Progress { navigation_id, stage, done } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::Progress { navigation_id, stage: stage.to_string(), done });
                    }
                }
                RendererWake::Preview { navigation_id, page } => {
                    if navigation_id == state.navigation_id {
                        if let Some(title) = &page.title {
                            state.send_event(&RendererToBrowser::TitleChanged { navigation_id, title: title.clone() });
                        }
                        state.preview_nav = Some(navigation_id);
                        state.show_document(page, false);
                    }
                }
                RendererWake::Storyboard { navigation_id, video, result } => {
                    if navigation_id == state.navigation_id && let Some(sidebar) = &mut state.sidebar {
                        sidebar.complete(video, result);
                    }
                }
                RendererWake::Loaded { navigation_id, result, live, final_url, scripts_emptied, sidebar } => {
                    if navigation_id != state.navigation_id {
                        continue;
                    }
                    state.sidebar = sidebar;
                    let was_preview = state.preview_nav.take() == Some(navigation_id);
                    match result {
                        Ok(mut page) => {
                            let mut preview_fonts = Vec::new();
                            if was_preview && let Some(preview) = state.page.take() {
                                // Preserve images that already arrived for the preview
                                // while scripts were running, where the node still has
                                // the same source.
                                for (node, picture) in preview.images {
                                    if node < page.dom.nodes.len()
                                        && image_source(&page.dom, node).is_some()
                                        && image_source(&page.dom, node) == image_source(&preview.dom, node)
                                    {
                                        page.images.entry(node).or_insert(picture);
                                    }
                                }
                                preview_fonts = preview.web_fonts;
                            }
                            let title = page.title.clone();
                            state.show_document_with_prev_fonts(page, live, &preview_fonts);
                            if live {
                                let (vw, vh) = state.viewport_css();
                                if (vw - state.script_viewport.0).abs() > 0.5 || (vh - state.script_viewport.1).abs() > 0.5 {
                                    state.script_viewport = (vw, vh);
                                    let _ = state.send_page_event(PageEvent::Resized(vw, vh));
                                }
                            }
                            let has_login = state.page.as_ref().is_some_and(|p| forms::has_login_form(&p.dom));
                            let origin = state.page.as_ref().map(|p| p.url.origin()).unwrap_or_default();
                            let index_text = if final_url.starts_with("http://") || final_url.starts_with("https://") {
                                state.page.as_ref().map(|p| crate::page_index::extract_page_text(&p.dom)).filter(|t| !t.is_empty())
                            } else {
                                None
                            };
                            let index_title = title.clone().unwrap_or_default();
                            let index_url = final_url.clone();
                            state.send_event(&RendererToBrowser::LoadFinished {
                                navigation_id,
                                ok: true,
                                error: None,
                                live,
                                title,
                                final_url,
                                scripts_emptied,
                            });
                            if let Some(text) = index_text {
                                state.send_event(&RendererToBrowser::PageIndexText {
                                    navigation_id,
                                    url: index_url,
                                    title: index_title,
                                    text,
                                });
                            }
                            if has_login && state.login_form_reported_nav != navigation_id && !origin.is_empty() {
                                state.login_form_reported_nav = navigation_id;
                                state.send_event(&RendererToBrowser::LoginFormDetected { navigation_id, origin });
                            }
                        }
                        Err(err) => {
                            state.clear_document_input();
                            state.live = false;
                            state.page = None;
                            state.layout = None;
                            state.prepared_sheets = None;
                            state.kept_styles = None;
                            state.send_event(&RendererToBrowser::LoadFinished {
                                navigation_id,
                                ok: false,
                                error: Some(err),
                                live: false,
                                title: None,
                                final_url,
                                scripts_emptied: false,
                            });
                        }
                    }
                }
                RendererWake::Updated { navigation_id, mut dom, dom_version, applied_input, title, images, sheets, style_dirty, hints, scroll_to, element_scrolls, container_sizes } => {
                    if navigation_id != state.navigation_id {
                        continue;
                    }
                    if !container_sizes.1.is_empty() {
                        state.pending_script_containers = container_sizes;
                    }
                    state.keep_unacknowledged_edits(&mut dom, applied_input);
                    let mut new_title = None;
                    let has_sheets = sheets.is_some();
                    let mut old_sheets_for_diff = None;
                    state.pending_hints.merge(hints);
                    if let Some(y) = scroll_to {
                        state.pending_scroll_to = Some(y);
                        state.needs_paint = true;
                    }
                    for (node, to) in element_scrolls {
                        if node < dom.nodes.len() {
                            let fast_scroll = node != slop_html::Document::ROOT
                                && state.layout.as_ref().is_some_and(|layout| {
                                    layout.scrollers.contains_key(&node)
                                        && !layout.inner_stickies.keys().any(|&(sc, _)| sc == node)
                                });
                            state.element_scroll.insert(node, to);
                            if fast_scroll {
                                state.element_scroll_needs_relayout = true;
                                if !state.scrolled_elements.contains(&node) {
                                    state.scrolled_elements.push(node);
                                }
                                state.needs_paint = true;
                            } else {
                                state.pending_hints.layout_needed = true;
                            }
                        }
                    }
                    if let Some(page) = &mut state.page {
                        page.dom = dom;
                        page.dom.hovered_node = state.hovered_node;
                        page.dom.active_node = state.active_node;
                        page.dom.focused_node = state.focus;
                        page.dom_version = dom_version;
                        if let Some(t) = title {
                            if page.title.as_deref() != Some(t.as_str()) {
                                page.title = Some(t.clone());
                                new_title = Some(t);
                            }
                        }
                        for (node, pic) in images {
                            let new_sz = pic.background_size();
                            let prev_sz = page.images.get(&node).map(|p| p.background_size());
                            state.scaled.forget_node(node);
                            page.images.insert(node, pic);
                            if prev_sz == Some(new_sz) {
                                state.pending_hints.push_paint_node(node);
                            } else {
                                let old_rev = state.layout.as_ref().map_or(0, |l| l.revision);
                                if let Some(l) = state.layout.as_mut()
                                    && l.try_patch_loaded_image(&page.dom, node, new_sz).is_some()
                                {
                                    state.scaled.preserve_display_index_rev(old_rev, l.revision, l.items.len(), l.items.as_ptr() as usize);
                                    if state.painted_layout_rev == old_rev {
                                        state.painted_layout_rev = l.revision;
                                    }
                                    state.pending_hints.push_paint_node(node);
                                } else {
                                    state.pending_hints.layout_needed = true;
                                }
                            }
                        }
                        crate::prune_detached_images(page, &mut state.scaled);
                        if let Some(s) = sheets {
                            old_sheets_for_diff = Some(std::mem::replace(&mut page.sheets, s));
                            page.invalidate_sheet_caches();
                            state.sheets_version += 1;
                            state.prepared_sheets = None;
                        }
                    }
                    if let Some(t) = new_title {
                        state.send_event(&RendererToBrowser::TitleChanged { navigation_id, title: t });
                    }
                    if state.login_form_reported_nav != navigation_id
                        && let Some(page) = &state.page
                        && forms::has_login_form(&page.dom)
                    {
                        let origin = page.url.origin();
                        if !origin.is_empty() {
                            state.login_form_reported_nav = navigation_id;
                            state.send_event(&RendererToBrowser::LoginFormDetected { navigation_id, origin });
                        }
                    }
                    if state.page.is_some() {
                        if has_sheets {
                            let mut sheet_subtrees: Option<Vec<slop_html::NodeId>> = None;
                            if !matches!(style_dirty, script::StyleDirty::Full)
                                && let Some(old_sheets) = old_sheets_for_diff.as_deref()
                                && let Some(page) = &state.page
                                && let Some(styles) = state
                                    .kept_styles
                                    .as_ref()
                                    .map(|(_, s)| s)
                                    .or_else(|| state.layout.as_ref().and_then(|l| l.styles.as_ref()))
                            {
                                let (vw, vh) = state.viewport_css();
                                let env = MediaEnv { width: vw, height: vh, device_pixel_ratio: state.page_scale() };
                                if let Ok(roots) = slop_style::sheet_change_roots(old_sheets, &page.sheets, &page.dom, &env, styles, 256) {
                                    sheet_subtrees = Some(roots);
                                }
                            }
                            if let Some(mut sroots) = sheet_subtrees {
                                match style_dirty {
                                    script::StyleDirty::Clean => {
                                        if sroots.is_empty() {
                                            if state.layout.is_none() || state.pending_hints.layout_needed {
                                                state.mark_keep_styles();
                                            }
                                        } else {
                                            state.mark_subtrees(sroots);
                                        }
                                    }
                                    script::StyleDirty::Subtrees(roots) => {
                                        sroots.extend(roots);
                                        if sroots.is_empty() {
                                            if state.layout.is_none() || state.pending_hints.layout_needed {
                                                state.mark_keep_styles();
                                            }
                                        } else {
                                            state.mark_subtrees(sroots);
                                        }
                                    }
                                    script::StyleDirty::Full => state.mark_full_relayout(),
                                }
                            } else {
                                state.mark_full_relayout();
                            }
                        } else {
                            match style_dirty {
                                script::StyleDirty::Clean => {
                                    if state.layout.is_none() || state.pending_hints.layout_needed {
                                        state.mark_keep_styles();
                                    }
                                }
                                script::StyleDirty::Subtrees(roots) => state.mark_subtrees(roots),
                                script::StyleDirty::Full => state.mark_full_relayout(),
                            }
                        }
                    }
                }
                RendererWake::ImagesReady { navigation_id, images } => {
                    if navigation_id == state.navigation_id
                        && let Some(page) = &mut state.page
                    {
                        let mut may_change_layout = false;
                        let mut patched_nodes: Vec<NodeId> = Vec::new();
                        let old_rev = state.layout.as_ref().map_or(0, |l| l.revision);
                        for (node, picture) in images {
                            let new_sz = picture.background_size();
                            let prev_sz = page.images.get(&node).map(|p| p.background_size());
                            state.scaled.forget_node(node);
                            page.images.insert(node, picture);
                            if may_change_layout {
                                continue;
                            }
                            if prev_sz == Some(new_sz) {
                                patched_nodes.push(node);
                                continue;
                            }
                            if state
                                .layout
                                .as_mut()
                                .and_then(|l| l.try_patch_loaded_image(&page.dom, node, new_sz))
                                .is_some()
                            {
                                patched_nodes.push(node);
                            } else {
                                may_change_layout = true;
                            }
                        }
                        if may_change_layout {
                            state.mark_keep_styles();
                        } else if !patched_nodes.is_empty() {
                            if let Some(l) = state.layout.as_ref()
                                && l.revision != old_rev
                            {
                                state.scaled.preserve_display_index_rev(old_rev, l.revision, l.items.len(), l.items.as_ptr() as usize);
                                if state.painted_layout_rev == old_rev {
                                    state.painted_layout_rev = l.revision;
                                }
                            }
                            if patched_nodes.len() > 16 {
                                state.needs_paint = true;
                                state.full_paint = true;
                            } else {
                                for node in patched_nodes {
                                    state.pending_hints.push_paint_node(node);
                                }
                            }
                        }
                    }
                }
                RendererWake::LazyImages { navigation_id, items, options } => {
                    if navigation_id == state.navigation_id {
                        state.lazy_images.extend(items);
                        state.lazy_options = options;
                        state.lazy_checked_at = None;
                        if state.layout_dirty == LayoutDirty::Clean {
                            state.release_lazy_images();
                        }
                    }
                }
                RendererWake::BackgroundsReady { navigation_id, backgrounds } => {
                    if navigation_id == state.navigation_id
                        && let Some(page) = &mut state.page
                    {
                        page.backgrounds.extend(backgrounds);
                        state.mark_keep_styles();
                    }
                }
                RendererWake::FontsReady { navigation_id, fonts } => {
                    if navigation_id == state.navigation_id
                        && let Some(page) = &mut state.page
                    {
                        page.web_fonts.extend(fonts);
                        register_fonts(&mut state.fonts, page);
                        state.mark_full_relayout();
                    }
                }
                RendererWake::Frames { navigation_id, frames } => {
                    let shown = state.live && state.preview_nav.is_none();
                    if navigation_id == state.navigation_id
                        && shown
                        && let Some(page) = &mut state.page
                    {
                        let mut needs_relayout = false;
                        let len = page.dom.nodes.len();
                        for (node, pic) in frames.into_iter().filter(|(n, _)| *n < len) {
                            let size = (pic.image.width, pic.image.height);
                            if page.images.get(&node).is_none_or(|p| (p.image.width, p.image.height) != size) {
                                needs_relayout = true;
                            }
                            state.scaled.forget_node_pixels(node);
                            page.images.insert(node, pic);
                            state.video_damage.push(node);
                        }
                        if needs_relayout {
                            state.mark_keep_styles();
                        } else {
                            state.needs_paint = true;
                        }
                    }
                }
                RendererWake::VideoFrames { navigation_id, slot } => {
                    let shown = state.live && state.preview_nav.is_none();
                    if navigation_id == state.navigation_id
                        && shown
                        && let Some(page) = &mut state.page
                    {
                        let t_conv = Instant::now();
                        let frames = slot.take();
                        if perf_enabled() {
                            state.perf.video_frames += frames.len() as u32;
                            state.perf.video_conv_ms += t_conv.elapsed().as_secs_f64() * 1000.0;
                        }
                        let mut needs_relayout = false;
                        let mut to_browser = Vec::new();
                        let len = page.dom.nodes.len();
                        for (node, pic) in frames.into_iter().filter(|(n, _)| *n < len) {
                            let Some(pic) = pic else {
                                page.images.remove(&node);
                                state.scaled.forget_node(node);
                                state.video.remove_node(node);
                                state.video.software_dom_version.remove(&node);
                                state.video.rings.remove(&node);
                                // Publish a fresh layer list as well as a bitmap
                                // without the old picture or its transparent hole.
                                state.full_paint = true;
                                needs_relayout = true;
                                continue;
                            };
                            let size = (pic.image.width, pic.image.height);
                            let same_size = page.images.get(&node).is_some_and(|p| (p.image.width, p.image.height) == size);
                            if !same_size {
                                needs_relayout = true;
                            }
                            state.scaled.forget_node_pixels(node);
                            page.images.insert(node, pic);
                            // A video the browser draws: only it needs the picture.
                            if same_size && state.video.shown.contains_key(&node) {
                                to_browser.push(node);
                            } else {
                                state.video_damage.push(node);
                                // If painted here because of a backdrop-filter at an older
                                // DOM version, retry GPU overlay once the DOM actually changes.
                                if state.video.enabled && state.video.software_dom_version.get(&node).is_some_and(|&v| v != page.dom_version) {
                                    state.video.software_dom_version.remove(&node);
                                    state.full_paint = true;
                                }
                            }
                        }
                        let painted_here = !state.video_damage.is_empty();
                        for node in to_browser {
                            if !state.send_video_picture(node) {
                                state.video.remove_node(node);
                                state.full_paint = true;
                                state.needs_paint = true;
                            }
                        }
                        if needs_relayout {
                            state.mark_keep_styles();
                        } else if painted_here {
                            state.needs_paint = true;
                        }
                    }
                }
                RendererWake::Navigate { navigation_id, url, post } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::NavigateRequest { navigation_id, url: url.to_string(), post });
                    }
                }
                RendererWake::OpenTab { navigation_id, url, activate } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::OpenTabRequest { navigation_id, url: url.to_string(), activate });
                    }
                }
                RendererWake::Console { navigation_id, lines } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::Console { navigation_id, lines });
                    }
                }
                RendererWake::ScrollTo { navigation_id, y } => {
                    if navigation_id == state.navigation_id {
                        state.pending_scroll_to = None;
                        state.scroll_y = y.clamp(0.0, state.max_scroll());
                        state.needs_paint = true;
                    }
                }
                RendererWake::ElementScroll { navigation_id, node, to } => {
                    if navigation_id == state.navigation_id && state.script_dom_shown(node) {
                        let fast_scroll = node != slop_html::Document::ROOT
                            && state.layout.as_ref().is_some_and(|layout| {
                                layout.scrollers.contains_key(&node)
                                    && !layout.inner_stickies.keys().any(|&(sc, _)| sc == node)
                            });
                        state.element_scroll.insert(node, to);
                        if fast_scroll {
                            state.element_scroll_needs_relayout = true;
                            if !state.scrolled_elements.contains(&node) {
                                state.scrolled_elements.push(node);
                            }
                            state.needs_paint = true;
                        } else {
                            state.mark_keep_styles();
                        }
                    }
                }
                RendererWake::PageHistory { navigation_id, change } => {
                    if navigation_id == state.navigation_id {
                        let (url, push_history) = match change {
                            script::HistoryChange::Push(u) => (u, true),
                            script::HistoryChange::Replace(u) | script::HistoryChange::Traverse(u, _) => (u, false),
                        };
                        if let Some(page) = &mut state.page {
                            page.url = url.clone();
                        }
                        state.send_event(&RendererToBrowser::UrlChanged { navigation_id, url: url.to_string(), push_history });
                    }
                }
                RendererWake::EditState { navigation_id, paint } => {
                    if navigation_id == state.navigation_id {
                        let (r, a) = paint.color;
                        state.send_event(&RendererToBrowser::EditState {
                            navigation_id,
                            caret: paint.caret.map(|c| c.to_vec()).unwrap_or_default(),
                            color: u32::from(a) << 24 | r,
                            rects: paint.rects.iter().flatten().copied().collect(),
                            editing: paint.editing,
                        });
                    }
                }
                RendererWake::Focus { navigation_id, node } => {
                    if navigation_id == state.navigation_id {
                        state.apply_script_focus(node);
                    }
                }
                RendererWake::OpenFilePicker { navigation_id, node, multiple } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::OpenFilePicker {
                            navigation_id,
                            node: node as u64,
                            multiple,
                        });
                    }
                }
                RendererWake::CredentialsSubmitted { navigation_id, origin, username, password } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::CredentialsSubmitted {
                            navigation_id,
                            origin,
                            username,
                            password,
                        });
                    }
                }
                RendererWake::AudioState { navigation_id, audible } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::AudioState { navigation_id, audible });
                    }
                }
                RendererWake::Fullscreen { navigation_id, enter, video } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::Fullscreen { navigation_id, enter, video });
                    }
                }
                RendererWake::KeyScroll { navigation_id, key, shift } => {
                    if navigation_id == state.navigation_id && matches!(key.as_str(), "ArrowLeft" | "ArrowRight") {
                        state.scroll_page_x_by(if key == "ArrowLeft" { -40.0 } else { 40.0 });
                    } else if navigation_id == state.navigation_id {
                        let page_step = state.viewport_css().1 * 0.9;
                        let target = match key.as_str() {
                            "ArrowDown" => state.scroll_y + 40.0,
                            "ArrowUp" => state.scroll_y - 40.0,
                            "PageDown" => state.scroll_y + page_step,
                            "PageUp" => state.scroll_y - page_step,
                            " " if shift => state.scroll_y - page_step,
                            " " => state.scroll_y + page_step,
                            "Home" => 0.0,
                            "End" => state.max_scroll(),
                            _ => state.scroll_y,
                        };
                        let clamped = target.clamp(0.0, state.max_scroll());
                        if (clamped - state.scroll_y).abs() >= 0.5 {
                            state.scroll_y = clamped;
                            if state.live {
                                let _ = state.send_page_event(PageEvent::Scrolled(state.scroll_y));
                            }
                            state.needs_paint = true;
                        }
                    }
                }
                RendererWake::Downloaded { navigation_id, url, name, body } => {
                    if navigation_id == state.navigation_id {
                        state.send_event(&RendererToBrowser::DownloadData { navigation_id, url: url.to_string(), name, body });
                    }
                }
            }
        }
        state.tick_sidebar();
        state.tick_animated_images();
        state.flush_render();
        state.flush_pending_a11y();
    }
    state.page_events = None;
    tx.shutdown();
    0
}

// ---------------------------------------------------------------------------
// Browser-side host (`RendererHost`) + broker service
// ---------------------------------------------------------------------------

/// Callback invoked when a renderer requests a modal JS dialog.
pub type DialogBrokerFn = Arc<dyn Fn(String, u8, String, String, bool) -> (bool, Option<String>, bool) + Send + Sync>;

/// High-level events pushed from a [`RendererHost`] to the browser UI.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum HostEvent {
    /// Browser-only message from the network broker. The source renderer
    /// must never receive the response body from a different site.
    RedirectedDocument { navigation_id: u64, response: Box<Response> },
    Ready { pid: u32, sandbox: String },
    Progress { navigation_id: u64, stage: String, done: f32 },
    FrameReady {
        navigation_id: u64,
        width: u32,
        height: u32,
        scroll_y: f32,
        doc_height: f32,
        dom_version: u64,
        background_rgb: [u8; 3],
    },
    /// A new picture for a video the browser draws: draw again.
    VideoFrame,
    TitleChanged { navigation_id: u64, title: String },
    UrlChanged { navigation_id: u64, url: String, push_history: bool },
    LoadFinished {
        navigation_id: u64,
        ok: bool,
        error: Option<String>,
        live: bool,
        title: Option<String>,
        final_url: String,
        scripts_emptied: bool,
    },
    Console { navigation_id: u64, lines: Vec<String> },
    CursorChanged { cursor: CursorShape },
    HoverLink { url: Option<String> },
    NavigateRequest { navigation_id: u64, url: Url, post: Option<(String, Vec<u8>)> },
    OpenTabRequest { navigation_id: u64, url: Url, activate: bool },
    AudioState { navigation_id: u64, audible: bool },
    Fullscreen { navigation_id: u64, enter: bool, video: Option<u64> },
    FindResult { navigation_id: u64, total: u32, current: u32 },
    OpenFilePicker { navigation_id: u64, node: u64, multiple: bool },
    CredentialsSubmitted { navigation_id: u64, origin: String, username: String, password: String },
    LoginFormDetected { navigation_id: u64, origin: String },
    PageIndexText { navigation_id: u64, url: String, title: String, text: String },
    A11yTreeUpdated { navigation_id: u64, title: String, focus_node: Option<u64>, nodes: Vec<slop_ipc::A11ySnapshotNode> },
    DownloadData { navigation_id: u64, url: Url, name: String, body: Vec<u8> },
    SandboxSelfTestResult { ok: bool, detail: String },
    OopifSpawned { frame_id: u64, pid: u32, url: String },
    /// A child OOPIF produced a new framebuffer that the browser compositor
    /// should composite directly over the parent's surface.
    OopifFrameReady { frame_id: u64 },
    /// A renderer called `window.open(url, target, features)` via the broker.
    WindowOpenRequest {
        window_id: u64,
        opener_window_id: u64,
        url: Url,
        target: String,
        noopener: bool,
        noreferrer: bool,
    },
    /// A renderer requested closing itself (`window_id == self`) or a linked popup.
    WindowCloseRequest { window_id: u64 },
    /// A renderer requested focusing a linked popup or opener window.
    WindowFocusRequest { window_id: u64 },
    Crashed { pid: u32, reason: String },
    /// The page's caret or selection changed (it is in the surface).
    EditState { navigation_id: u64, editing: bool },
}

/// Shared-memory framebuffer state owned by the browser process for one renderer.
pub struct RemoteSurface {
    regions: HashMap<u64, ShmRegion>,
    order: Vec<u64>,
    pub active_shm_id: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub scroll_y: f32,
    pub doc_height: f32,
    pub background_rgb: [u8; 3],
    pub generation: u64,
    /// Videos drawn over the current frame, and those named for the next.
    pub video_layers: Vec<slop_ipc::VideoLayer>,
    pending_layers: Option<Vec<slop_ipc::VideoLayer>>,
    /// Out-of-process iframe layers composited directly by the browser over
    /// the parent renderer's frame (never exposing child pixels to the parent).
    pub oopif_layers: Vec<slop_ipc::OopifLayer>,
    pending_oopif_layers: Option<Vec<slop_ipc::OopifLayer>>,
    /// Each video's latest picture: where it is and how it is laid out.
    video_frames: HashMap<u64, RemoteVideoFrame>,
    /// Mapped regions holding video pictures, oldest first.
    video_regions: HashMap<u64, ShmRegion>,
    video_order: Vec<u64>,
    /// The page's caret and selection, drawn over its frame, and the
    /// navigation they belong to.
    pub edit: (u64, crate::caret::EditPaint),
}

/// A video picture in one of [`RemoteSurface`]'s regions.
#[derive(Clone, Copy)]
struct RemoteVideoFrame {
    shm_id: u64,
    nv12: bool,
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    /// Bumped with each picture, so the browser uploads each once.
    generation: u64,
}

/// A video for the browser to draw over the renderer's frame.
pub struct RemoteVideo<'a> {
    pub node: u64,
    pub generation: u64,
    pub nv12: bool,
    pub width: u32,
    pub height: u32,
    pub y_stride: usize,
    pub uv_stride: usize,
    /// Backing shared memory region (read via race-free atomic loads).
    region: &'a ShmRegion,
    plane_lens: [usize; 3],
    /// Where it shows, in device pixels of the frame.
    pub rect: [f32; 4],
    /// The part of the picture that shows there (u0, v0, u1, v1).
    pub uv: [f32; 4],
}

impl RemoteVideo<'_> {
    /// Copy the Y, U/UV, and V planes out of shared memory using atomic loads
    /// so a concurrently-writing renderer process cannot cause Rust aliasing UB.
    pub fn copy_planes(&self) -> Option<[Vec<u8>; 3]> {
        let total: usize = self.plane_lens.iter().try_fold(0usize, |acc, &n| acc.checked_add(n))?;
        if self.region.len() < total {
            return None;
        }
        let mut y = vec![0u8; self.plane_lens[0]];
        let mut a = vec![0u8; self.plane_lens[1]];
        let mut b = vec![0u8; self.plane_lens[2]];
        self.region.read_range_into(0, &mut y);
        self.region.read_range_into(self.plane_lens[0], &mut a);
        self.region.read_range_into(self.plane_lens[0] + self.plane_lens[1], &mut b);
        Some([y, a, b])
    }
}

impl RemoteVideoFrame {
    fn plane_lens(&self) -> [usize; 3] {
        let cw = (self.width as usize).div_ceil(2);
        let ch = (self.height as usize).div_ceil(2);
        let c_row = if self.nv12 { cw.saturating_mul(2) } else { cw };
        let Some(y) = strided_plane_len(self.width as usize, self.height as usize, self.y_stride) else {
            return [0, 0, 0];
        };
        let Some(c) = strided_plane_len(c_row, ch, self.uv_stride) else {
            return [0, 0, 0];
        };
        if self.nv12 { [y, c, 0] } else { [y, c, c] }
    }
}

impl RemoteSurface {
    fn new() -> Self {
        Self {
            regions: HashMap::new(),
            order: Vec::new(),
            active_shm_id: None,
            width: 0,
            height: 0,
            scroll_y: 0.0,
            doc_height: 0.0,
            background_rgb: [255, 255, 255],
            generation: 0,
            video_layers: Vec::new(),
            pending_layers: None,
            oopif_layers: Vec::new(),
            pending_oopif_layers: None,
            video_frames: HashMap::new(),
            video_regions: HashMap::new(),
            video_order: Vec::new(),
            edit: (0, crate::caret::EditPaint::default()),
        }
    }

    fn insert_video_region(&mut self, shm_id: u64, region: ShmRegion) {
        self.video_regions.insert(shm_id, region);
        self.video_order.retain(|&id| id != shm_id);
        self.video_order.push(shm_id);
        // Three per video; room for a few videos and a size change.
        while self.video_order.len() > 12 {
            let old = self.video_order.remove(0);
            self.video_regions.remove(&old);
        }
    }

    /// The videos to draw over the current frame, with their latest
    /// pictures. Those whose picture is missing are left out.
    pub fn videos(&self) -> Vec<RemoteVideo<'_>> {
        let mut out = Vec::new();
        for layer in &self.video_layers {
            let Some(f) = self.video_frames.get(&layer.node) else {
                if debug_video_overlay() {
                    eprintln!("[video-overlay] videos(): node {} missing from video_frames", layer.node);
                }
                continue;
            };
            let Some(region) = self.video_regions.get(&f.shm_id) else {
                if debug_video_overlay() {
                    eprintln!("[video-overlay] videos(): shm_id {} missing from video_regions", f.shm_id);
                }
                continue;
            };
            let lens = f.plane_lens();
            let total: usize = lens.iter().sum();
            if region.len() < total || f.width == 0 || f.height == 0 {
                continue;
            }
            let [x, yy, w, h] = layer.rect.map(|v| v as f32);
            let [fx, fy, fw, fh] = layer.full;
            if fw <= 0.0 || fh <= 0.0 || w <= 0.0 || h <= 0.0 {
                continue;
            }
            out.push(RemoteVideo {
                node: layer.node,
                generation: f.generation,
                nv12: f.nv12,
                width: f.width,
                height: f.height,
                y_stride: f.y_stride,
                uv_stride: f.uv_stride,
                region,
                plane_lens: lens,
                rect: [x, yy, w, h],
                uv: [(x - fx) / fw, (yy - fy) / fh, (x + w - fx) / fw, (yy + h - fy) / fh],
            });
        }
        out
    }

    fn insert_region(&mut self, shm_id: u64, region: ShmRegion) {
        self.regions.insert(shm_id, region);
        self.order.retain(|&id| id != shm_id);
        self.order.push(shm_id);
        // Keep at most 4 mapped slots (2 active double-buffers + brief resize overlap).
        while self.order.len() > 4 {
            let old = self.order.remove(0);
            self.regions.remove(&old);
        }
    }

    /// Blit the latest shared-memory viewport pixels (`0x00RRGGBB`) directly
    /// onto `canvas` starting at device row `top_px`. Returns `true` if a frame
    /// was present and blitted.
    pub fn blit_to_canvas(&self, canvas: &mut Canvas, top_px: usize) -> bool {
        self.blit_to_canvas_at(canvas, 0, top_px)
    }

    /// Blit the latest shared-memory viewport pixels (`0x00RRGGBB`) directly
    /// onto `canvas` starting at `(left_px, top_px)`. Returns `true` if a frame
    /// was present and blitted.
    pub fn blit_to_canvas_at(&self, canvas: &mut Canvas, left_px: usize, top_px: usize) -> bool {
        let Some(shm_id) = self.active_shm_id else { return false };
        let Some(region) = self.regions.get(&shm_id) else { return false };
        let rw = self.width as usize;
        let rh = self.height as usize;
        if rw == 0 || rh == 0 || region.len() < rw * rh * 4 || left_px >= canvas.width || top_px >= canvas.height {
            return false;
        }
        let copy_w = rw.min(canvas.width - left_px);
        let copy_h = rh.min(canvas.height - top_px);
        let mut row_buf = vec![0u8; copy_w * 4];
        for y in 0..copy_h {
            region.read_range_into(y * rw * 4, &mut row_buf);
            let row_start = (top_px + y) * canvas.width + left_px;
            let dst_row = &mut canvas.pixels[row_start..row_start + copy_w];
            for (dst_px, chunk) in dst_row.iter_mut().zip(row_buf.chunks_exact(4)) {
                *dst_px = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
        }
        true
    }

    /// Blit a child OOPIF's shared-memory framebuffer directly onto the browser
    /// `canvas` at viewport-relative `rect` clipped to `clip` (both in device
    /// pixels, shifted down by `top_px`). The parent renderer never sees these pixels.
    #[allow(dead_code)]
    pub fn blit_oopif_to_canvas(&self, canvas: &mut Canvas, top_px: usize, rect: [i32; 4], clip: [i32; 4]) -> bool {
        self.blit_oopif_to_canvas_at(canvas, 0, top_px, rect, clip)
    }

    /// Same as [`Self::blit_oopif_to_canvas`] with a horizontal offset `left_px`.
    pub fn blit_oopif_to_canvas_at(&self, canvas: &mut Canvas, left_px: usize, top_px: usize, rect: [i32; 4], clip: [i32; 4]) -> bool {
        let Some(shm_id) = self.active_shm_id else { return false };
        let Some(region) = self.regions.get(&shm_id) else { return false };
        let rw = self.width as usize;
        let rh = self.height as usize;
        if rw == 0 || rh == 0 || region.len() < rw * rh * 4 {
            return false;
        }
        let dst_x0 = clip[0].max(rect[0]).max(0);
        let dst_y0 = clip[1].max(rect[1]).max(0);
        let dst_x1 = (clip[0] + clip[2]).min(rect[0] + rect[2]).min((canvas.width as i32 - left_px as i32).max(0));
        let dst_y1 = (clip[1] + clip[3]).min(rect[1] + rect[3]);
        if dst_x1 <= dst_x0 || dst_y1 <= dst_y0 {
            return false;
        }
        let mut blitted = false;
        let mut row_buf = vec![0u8; rw * 4];
        for vy in dst_y0..dst_y1 {
            let cy = top_px as i32 + vy;
            if cy < 0 || (cy as usize) >= canvas.height {
                continue;
            }
            let sy = vy - rect[1];
            if sy < 0 || (sy as usize) >= rh {
                continue;
            }
            region.read_range_into((sy as usize) * rw * 4, &mut row_buf);
            let row_base = (cy as usize) * canvas.width;
            for vx in dst_x0..dst_x1 {
                let sx = vx - rect[0];
                if sx < 0 || (sx as usize) >= rw {
                    continue;
                }
                let cx = left_px as i32 + vx;
                if cx < 0 || (cx as usize) >= canvas.width {
                    continue;
                }
                let off = (sx as usize) * 4;
                canvas.pixels[row_base + cx as usize] = u32::from_le_bytes([
                    row_buf[off],
                    row_buf[off + 1],
                    row_buf[off + 2],
                    row_buf[off + 3],
                ]);
                blitted = true;
            }
        }
        blitted
    }

    /// Write the latest viewport pixels into an existing RGBA8 buffer (reusing its allocation).
    pub fn write_rgba_into(&self, rgba: &mut Vec<u8>) -> bool {
        let Some(shm_id) = self.active_shm_id else { return false };
        let Some(region) = self.regions.get(&shm_id) else { return false };
        let rw = self.width as usize;
        let rh = self.height as usize;
        let nbytes = rw.saturating_mul(rh).saturating_mul(4);
        if nbytes == 0 || region.len() < nbytes {
            return false;
        }
        rgba.resize(nbytes, 0);
        // Copy out of peer-writable shared memory using relaxed atomic loads
        // (no `&[u8]` aliasing UB), then swizzle BGRA -> RGBA in place.
        region.read_into(rgba);
        for px in rgba.chunks_exact_mut(4) {
            // `Canvas::pixels` stores premultiplied RGB in the low 24 bits and
            // `inv_alpha = 255 - alpha` in the top byte (`0` = opaque, `255` =
            // transparent `VIDEO_HOLE`, `1..=254` = translucent overlay over a hole).
            let b = px[0];
            let g = px[1];
            let r = px[2];
            let inv_a = px[3];
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 255 - inv_a;
        }
        true
    }

    /// Copy the latest viewport pixels into an RGBA8 byte vector (for GPU upload
    /// or offscreen screenshots).
    pub fn to_rgba_bytes(&self) -> Option<(u32, u32, Vec<u8>)> {
        let mut rgba = Vec::new();
        if self.write_rgba_into(&mut rgba) {
            Some((self.width, self.height, rgba))
        } else {
            None
        }
    }
}

/// One child OOPIF owned by a parent renderer's broker.
struct BrokerOopif {
    /// Owned child process handle (dropped when OOPIF closes or parent dies).
    host: Option<Arc<RendererHost>>,
    /// IPC sender to the child renderer process.
    tx: IpcSender,
    /// True when the child's `SiteKey` differs from the parent's `site_lock`.
    cross_site: bool,
}

/// A browser-composited child OOPIF surface ready to be blitted or drawn as a
/// GPU quad directly on top of the parent page by the browser process.
pub struct OopifComposite {
    pub frame_id: u64,
    pub pid: u32,
    pub surface: Arc<Mutex<RemoteSurface>>,
    pub rect: [i32; 4],
    pub clip: [i32; 4],
    #[allow(dead_code)]
    pub cross_site: bool,
}

/// Registered renderer endpoint inside [`CrossTabBroker`].
struct CrossTabEndpoint {
    tx: IpcSender,
    container_id: crate::containers::ContainerId,
    committed_origin: Arc<Mutex<Option<String>>>,
    site_lock: Option<SiteKey>,
    window_id: u64,
}

impl CrossTabEndpoint {
    /// Browser-verified origin: exact `committed_origin` (validated against
    /// `site_lock`) when known, else `site_lock.origin_string()`. NEVER trusts
    /// any renderer-claimed origin.
    fn verified_origin(&self) -> Option<String> {
        if let Some(orig) = self
            .committed_origin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            && site_lock_allows_origin(self.site_lock.as_ref(), &orig)
        {
            return Some(orig);
        }
        self.site_lock.as_ref().map(|s| s.origin_string())
    }
}

/// Browser-process relay for cross-tab `BroadcastChannel` and `window.open` /
/// `window.opener` / `postMessage`, enforcing browser-verified `committed_origin`,
/// same-`ContainerId` isolation, and explicit opener↔popup linkage.
#[derive(Default)]
pub struct CrossTabBroker {
    endpoints: Mutex<HashMap<u64, CrossTabEndpoint>>,
    links: Mutex<HashMap<u64, std::collections::HashSet<u64>>>,
    next_window_id: AtomicU64,
}

impl CrossTabBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            endpoints: Mutex::new(HashMap::new()),
            links: Mutex::new(HashMap::new()),
            next_window_id: AtomicU64::new(1),
        })
    }

    pub fn allocate_window_id(&self) -> u64 {
        self.next_window_id.fetch_add(1, Ordering::Relaxed).max(1)
    }

    pub fn register(
        &self,
        window_id: u64,
        tx: IpcSender,
        container_id: crate::containers::ContainerId,
        committed_origin: Arc<Mutex<Option<String>>>,
        site_lock: Option<SiteKey>,
    ) {
        if window_id == 0 {
            return;
        }
        self.endpoints.lock().unwrap_or_else(|e| e.into_inner()).insert(
            window_id,
            CrossTabEndpoint { tx, container_id, committed_origin, site_lock, window_id },
        );
    }

    pub fn unregister(&self, window_id: u64) {
        if window_id == 0 {
            return;
        }
        self.endpoints.lock().unwrap_or_else(|e| e.into_inner()).remove(&window_id);
        let peers: Vec<u64> = {
            let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            let removed = links.remove(&window_id).unwrap_or_default();
            for &peer in &removed {
                if let Some(set) = links.get_mut(&peer) {
                    set.remove(&window_id);
                }
            }
            removed.into_iter().collect()
        };
        if !peers.is_empty() {
            let msg = BrowserToRenderer::WindowClosed { window_id }.to_bytes();
            let eps = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            for peer in peers {
                if let Some(ep) = eps.get(&peer) {
                    let _ = ep.tx.push(tags::BROWSER_TO_RENDERER, &msg);
                }
            }
        }
    }

    /// Record a symmetric opener↔popup link between two window IDs.
    /// If both endpoints are already registered, refuses cross-container links.
    pub fn link_opener_popup(&self, opener_id: u64, popup_id: u64) -> bool {
        if opener_id == 0 || popup_id == 0 || opener_id == popup_id {
            return false;
        }
        let popup_tx = {
            let eps = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            if let (Some(a), Some(b)) = (eps.get(&opener_id), eps.get(&popup_id))
                && a.container_id != b.container_id
            {
                return false;
            }
            eps.get(&popup_id).map(|b| b.tx.clone())
        };
        {
            let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
            links.entry(opener_id).or_default().insert(popup_id);
            links.entry(popup_id).or_default().insert(opener_id);
        }
        if let Some(tx) = popup_tx {
            let _ = tx.push(
                tags::BROWSER_TO_RENDERER,
                &BrowserToRenderer::SetWindowOpener { opener_window_id: opener_id }.to_bytes(),
            );
        }
        true
    }

    pub fn is_linked(&self, a: u64, b: u64) -> bool {
        self.links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&a)
            .is_some_and(|set| set.contains(&b))
    }

    /// Relay a `BroadcastChannel` message to all OTHER tabs in the SAME
    /// container with the SAME browser-verified `committed_origin`.
    pub fn broadcast_post(&self, sender_window_id: u64, channel: &str, json: &str, buffers: &[Vec<u8>]) -> usize {
        if channel.len() > 1024 || json.len() > 2 * 1024 * 1024 || buffers.len() > 64 {
            return 0;
        }
        let (sender_origin, targets) = {
            let eps = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let Some(sender) = eps.get(&sender_window_id) else {
                return 0;
            };
            let Some(sender_origin) = sender.verified_origin() else {
                return 0;
            };
            let container = sender.container_id;
            let targets: Vec<IpcSender> = eps
                .values()
                .filter(|ep| {
                    ep.window_id != sender_window_id
                        && ep.container_id == container
                        && ep.verified_origin().as_deref() == Some(sender_origin.as_str())
                })
                .map(|ep| ep.tx.clone())
                .collect();
            (sender_origin, targets)
        };
        if targets.is_empty() {
            return 0;
        }
        let payload = BrowserToRenderer::BroadcastDeliver {
            channel: channel.to_string(),
            origin: sender_origin,
            json: json.to_string(),
            buffers: buffers.to_vec(),
        }
        .to_bytes();
        let mut delivered = 0usize;
        for tx in targets {
            if tx.push(tags::BROWSER_TO_RENDERER, &payload).is_ok() {
                delivered += 1;
            }
        }
        delivered
    }

    /// Relay `windowProxy.postMessage(data, targetOrigin)` between linked
    /// opener↔popup windows in the same container, stamping browser-verified
    /// `sender_origin` and enforcing `target_origin` in the browser process.
    pub fn window_post_message(
        &self,
        sender_window_id: u64,
        target_window_id: u64,
        target_origin: &str,
        json: &str,
        buffers: &[Vec<u8>],
    ) -> bool {
        if json.len() > 2 * 1024 * 1024 || buffers.len() > 64 {
            return false;
        }
        if !self.is_linked(sender_window_id, target_window_id) {
            crate::diag::event(
                "ipc_policy_violation",
                &[
                    ("kind", "CrossTabPostMessageUnlinked".into()),
                    ("from", sender_window_id.to_string()),
                    ("to", target_window_id.to_string()),
                ],
            );
            return false;
        }
        let delivery = {
            let eps = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let (Some(sender), Some(target)) = (eps.get(&sender_window_id), eps.get(&target_window_id)) else {
                return false;
            };
            if sender.container_id != target.container_id {
                crate::diag::event(
                    "ipc_policy_violation",
                    &[
                        ("kind", "CrossTabContainerMismatch".into()),
                        ("from", sender_window_id.to_string()),
                        ("to", target_window_id.to_string()),
                    ],
                );
                return false;
            }
            let Some(sender_origin) = sender.verified_origin() else {
                return false;
            };
            let Some(dst_origin) = target.verified_origin() else {
                return false;
            };
            if target_origin != "*" && target_origin != dst_origin {
                return false;
            }
            (target.tx.clone(), sender_origin)
        };
        let (target_tx, sender_origin) = delivery;
        let payload = BrowserToRenderer::WindowMessage {
            source_window_id: sender_window_id,
            origin: sender_origin,
            target_origin: target_origin.to_string(),
            json: json.to_string(),
            buffers: buffers.to_vec(),
        }
        .to_bytes();
        target_tx.push(tags::BROWSER_TO_RENDERER, &payload).is_ok()
    }
}

/// Handle owned by the browser process for one running renderer child process.
pub struct RendererHost {
    pending_document: Arc<Mutex<Option<PendingDocument>>>,
    tx: IpcSender,
    child: Arc<Mutex<ChildProc>>,
    pid: u32,
    window_id: u64,
    cross_tab: Arc<CrossTabBroker>,
    site_lock: Option<SiteKey>,
    container_id: crate::containers::ContainerId,
    committed_origin: Arc<Mutex<Option<String>>>,
    last_paste_gesture: Arc<Mutex<Option<Instant>>>,
    oopifs: Arc<Mutex<HashMap<u64, BrokerOopif>>>,
    focused_oopif: Arc<Mutex<Option<u64>>>,
    shutting_down: Arc<AtomicBool>,
    pub surface: Arc<Mutex<RemoteSurface>>,
}

struct BrokerNetStream {
    stream: Arc<Mutex<StreamingResponse>>,
    /// First bytes pre-read by the broker for streaming ORB sniffing; drained
    /// before reading further from `stream` so allowed streams lose zero bytes.
    prefix: Arc<Mutex<VecDeque<u8>>>,
    /// Extracted at stream-open time so `NetStreamClose` can abort a blocked
    /// `NetStreamRead` without ever locking `stream` (locking `stream` on the
    /// broker thread while `NetStreamRead` holds it deadlocks the entire tab).
    shutdown: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// A WebSocket the browser process holds for a renderer: the socket's
/// thread (`websocket.rs`) and the two ends of its channels.
struct BrokerWebSocket {
    to: Mutex<mpsc::Sender<crate::websocket::ToSocket>>,
    from: Mutex<mpsc::Receiver<crate::websocket::FromSocket>>,
}

/// Most WebSockets one renderer may have open through its broker.
const MAX_BROKER_WEBSOCKETS: usize = 256;
/// Maximum concurrent in-flight `NetFetch` worker threads per renderer.
const MAX_IN_FLIGHT_FETCHES: usize = 64;
/// Validity window for a browser-verified user paste gesture (`Ctrl+V` / `Shift+Insert`).
const PASTE_GESTURE_WINDOW: Duration = Duration::from_secs(2);

struct FetchPermit(Arc<AtomicUsize>);

impl FetchPermit {
    fn try_acquire(counter: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= max {
                return None;
            }
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Self(Arc::clone(counter))),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for FetchPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct BrokerAudioStream {
    output: crate::audio::AudioOutput,
    sink: crate::audio::AudioSink,
    channels: usize,
}

static NEXT_BROKER_RENDERER_ID: AtomicU64 = AtomicU64::new(1);

/// One outstanding document load authorized by the browser. A renderer
/// setting the navigation bit on a subrequest cannot start a site swap.
struct PendingDocument {
    navigation_id: u64,
    url: Url,
    post: bool,
    response: Option<Box<Response>>,
}

impl PendingDocument {
    fn claim(slot: &Mutex<Option<Self>>, req: &Request) -> Option<Self> {
        if !req.options.navigation || req.options.destination != Destination::Unknown || req.headers.get("range").is_some() {
            return None;
        }
        let mut pending = slot.lock().unwrap_or_else(|e| e.into_inner());
        let load = pending.as_ref()?;
        if req.url.without_fragment() != load.url.without_fragment()
            || req.method != (if load.post { "POST" } else { "GET" })
        {
            return None;
        }
        pending.take()
    }
}

struct BrokerContext {
    pending_document: Arc<Mutex<Option<PendingDocument>>>,
    renderer_id: u64,
    window_id: u64,
    cross_tab: Arc<CrossTabBroker>,
    tx: IpcSender,
    client: Arc<Client>,
    site_lock: Option<SiteKey>,
    container_id: crate::containers::ContainerId,
    committed_origin: Arc<Mutex<Option<String>>>,
    last_paste_gesture: Arc<Mutex<Option<Instant>>>,
    in_flight_fetches: Arc<AtomicUsize>,
    streams: Arc<Mutex<HashMap<u64, BrokerNetStream>>>,
    next_stream_id: Arc<AtomicU64>,
    audio_streams: Arc<Mutex<HashMap<u64, BrokerAudioStream>>>,
    next_audio_id: Arc<AtomicU64>,
    websockets: Arc<Mutex<HashMap<u64, Arc<BrokerWebSocket>>>>,
    next_websocket_id: Arc<AtomicU64>,
    dialog_handler: Option<DialogBrokerFn>,
    oopifs: Arc<Mutex<HashMap<u64, BrokerOopif>>>,
    next_oopif_id: Arc<AtomicU64>,
    on_event: Arc<dyn Fn(HostEvent) + Send + Sync>,
}

impl BrokerContext {
    /// Browser-verified sender origin: exact `committed_origin` (validated
    /// against `site_lock`) when known, falling back to `SiteKey::origin_string`.
    fn verified_origin_info(&self) -> Option<(String, bool)> {
        if let Some(orig) = self
            .committed_origin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            && site_lock_allows_origin(self.site_lock.as_ref(), &orig)
        {
            return Some((orig, true));
        }
        self.site_lock.as_ref().map(|l| (l.origin_string(), false))
    }

    fn verified_origin(&self) -> Option<String> {
        self.verified_origin_info().map(|(o, _)| o)
    }

    fn verified_url(&self) -> Option<Url> {
        self.verified_origin().and_then(|o| Url::parse(&o).ok())
    }

    fn scoped_storage_origin(&self, origin: &str) -> String {
        self.container_id.scope_origin(origin)
    }
}

/// The child's exit status, waiting up to `wait` for it to have exited.
fn exit_status_within(child: &Mutex<ChildProc>, wait: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(status) = child.lock().ok().and_then(|mut c| c.try_wait().ok().flatten()) {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

impl RendererHost {
    /// Spawn an unlocked renderer child process (prefer [`Self::spawn_locked`]
    /// for web navigations so Site Isolation & ORB are enforced).
    #[allow(dead_code)]
    pub fn spawn(
        client: Arc<Client>,
        dialog_handler: Option<DialogBrokerFn>,
        on_event: Arc<dyn Fn(HostEvent) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::spawn_locked(client, dialog_handler, None, on_event)
    }

    /// Spawn a new renderer child process (`slopbrowse --renderer-process`)
    /// locked to `site_lock` for broker-enforced Site Isolation (cookies,
    /// storage, navigation lock, ORB/CORB, OOPIFs, and isolated media).
    pub fn spawn_locked(
        client: Arc<Client>,
        dialog_handler: Option<DialogBrokerFn>,
        site_lock: Option<SiteKey>,
        on_event: Arc<dyn Fn(HostEvent) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::spawn_locked_in_container(
            client,
            dialog_handler,
            site_lock,
            crate::containers::ContainerId::Default,
            on_event,
        )
    }

    /// Like [`Self::spawn_locked`], additionally scoping `localStorage`,
    /// `IndexedDB`, and child OOPIFs to `container_id`.
    pub fn spawn_locked_in_container(
        client: Arc<Client>,
        dialog_handler: Option<DialogBrokerFn>,
        site_lock: Option<SiteKey>,
        container_id: crate::containers::ContainerId,
        on_event: Arc<dyn Fn(HostEvent) + Send + Sync>,
    ) -> Result<Self, String> {
        Self::spawn_locked_in_container_with_broker(
            client,
            dialog_handler,
            site_lock,
            container_id,
            CrossTabBroker::new(),
            None,
            on_event,
        )
    }

    /// Like [`Self::spawn_locked_in_container`], registering this renderer with
    /// a shared [`CrossTabBroker`] (optionally using a pre-allocated `window_id`
    /// from `window.open`).
    pub fn spawn_locked_in_container_with_broker(
        client: Arc<Client>,
        dialog_handler: Option<DialogBrokerFn>,
        site_lock: Option<SiteKey>,
        container_id: crate::containers::ContainerId,
        cross_tab: Arc<CrossTabBroker>,
        preallocated_window_id: Option<u64>,
        on_event: Arc<dyn Fn(HostEvent) + Send + Sync>,
    ) -> Result<Self, String> {
        let (child, transport, stderr) = spawn_child_process(RENDERER_FLAG)?;
        let pid = child.id();
        if let Some(stderr) = stderr {
            crate::diag::capture_child_stderr("renderer", pid, stderr);
        }
        crate::diag::event("renderer_started", &[("pid", pid.to_string()), ("site", site_lock.as_ref().map(|s| format!("{s:?}")).unwrap_or_default())]);
        let (tx, rx) = start_channel(transport, "browser-ipc").map_err(|e| format!("start IPC channel failed: {e}"))?;
        // Frames come in sections the renderer creates; the browser copies
        // their handles out of it (Windows). The handle lives as long as
        // `child`, which outlives the broker thread's use of it.
        #[cfg(windows)]
        let process_handle = child.raw_handle() as usize;
        let child = Arc::new(Mutex::new(child));
        let surface = Arc::new(Mutex::new(RemoteSurface::new()));
        let oopifs: Arc<Mutex<HashMap<u64, BrokerOopif>>> = Arc::default();
        let focused_oopif: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
        let committed_origin: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let last_paste_gesture: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let window_id = preallocated_window_id.filter(|&id| id > 0).unwrap_or_else(|| cross_tab.allocate_window_id());
        cross_tab.register(
            window_id,
            tx.clone(),
            container_id,
            Arc::clone(&committed_origin),
            site_lock.clone(),
        );

        let broker_child = Arc::clone(&child);
        let broker_surface = Arc::clone(&surface);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let broker_shutting_down = Arc::clone(&shutting_down);
        let renderer_id = NEXT_BROKER_RENDERER_ID.fetch_add(1, Ordering::Relaxed);
        let pending_document = Arc::default();
        let ctx = Arc::new(BrokerContext {
            pending_document: Arc::clone(&pending_document),
            renderer_id,
            window_id,
            cross_tab: Arc::clone(&cross_tab),
            tx: tx.clone(),
            client,
            site_lock: site_lock.clone(),
            container_id,
            committed_origin: Arc::clone(&committed_origin),
            last_paste_gesture: Arc::clone(&last_paste_gesture),
            in_flight_fetches: Arc::new(AtomicUsize::new(0)),
            streams: Arc::default(),
            next_stream_id: Arc::new(AtomicU64::new(1)),
            audio_streams: Arc::default(),
            next_audio_id: Arc::new(AtomicU64::new(1)),
            websockets: Arc::default(),
            next_websocket_id: Arc::new(AtomicU64::new(1)),
            dialog_handler,
            oopifs: Arc::clone(&oopifs),
            next_oopif_id: Arc::new(AtomicU64::new(1)),
            on_event: Arc::clone(&on_event),
        });

        std::thread::Builder::new()
            .name(format!("renderer-broker-{pid}"))
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    match msg {
                        Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload } => {
                            let Ok(req) = BrokerRequest::from_bytes(&payload) else {
                                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
                                continue;
                            };
                            handle_broker_rpc(req_id, req, Arc::clone(&ctx));
                        }
                        Incoming::Push {
                            tag: tags::RENDERER_TO_BROWSER,
                            payload,
                            #[cfg(unix)]
                            fd,
                        } => {
                            let Ok(ev) = RendererToBrowser::from_bytes(&payload) else { continue };
                            handle_renderer_push(
                                ev,
                                #[cfg(unix)]
                                fd,
                                #[cfg(windows)]
                                process_handle,
                                &broker_surface,
                                &ctx.on_event,
                            );
                        }
                        _ => {}
                    }
                }
                // Channel closed: abort any in-flight streaming fetches and tear down
                // child OOPIFs and brokered audio streams owned by this renderer.
                {
                    let drained: Vec<BrokerNetStream> = ctx
                        .streams
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .drain()
                        .map(|(_, s)| s)
                        .collect();
                    for s in drained {
                        if let Some(stop) = s.shutdown {
                            stop();
                        }
                    }
                }
                ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).clear();
                ctx.audio_streams.lock().unwrap_or_else(|e| e.into_inner()).clear();
                // Release media decoders owned by this renderer in the shared media process.
                crate::media_process::cleanup_renderer_media(ctx.renderer_id);
                // Its WebSockets: dropping the channels ends each socket's
                // thread, which closes the connection (1001, going away).
                ctx.websockets.lock().unwrap_or_else(|e| e.into_inner()).clear();
                if !broker_shutting_down.load(Ordering::SeqCst) {
                    // The pipe closes as the process dies, a moment before
                    // Windows has its exit code: wait for it (and for its
                    // last words on stderr) instead of saying only that it
                    // disconnected.
                    let status = exit_status_within(&broker_child, Duration::from_secs(2));
                    let last = crate::diag::last_lines(pid, Duration::from_millis(500));
                    let sandbox_missing = status.and_then(|s| s.code()) == Some(3);
                    let how = status.map(crate::diag::describe_exit);
                    let mut reason = if sandbox_missing {
                        format!(
                            "Sandlådan saknades eller kunde inte aktiveras — rendererprocessen (PID {pid}) stängdes av säkerhetsskäl innan något webbinnehåll laddades (kod 3)."
                        )
                    } else {
                        match &how {
                            Some(how) => format!("Rendererprocessen (PID {pid}) avslutades: {how}"),
                            None => format!("Rendererprocessen (PID {pid}) kopplade från oväntat och kör fortfarande"),
                        }
                    };
                    crate::diag::event(
                        "renderer_crashed",
                        &[("pid", pid.to_string()), ("exit", how.clone().unwrap_or_default()), ("last_lines", last.join("\n"))],
                    );
                    if !last.is_empty() {
                        let tail = &last[last.len().saturating_sub(25)..];
                        reason.push_str(&format!("\n\nSista raderna från processen:\n{}", tail.join("\n")));
                    }
                    (ctx.on_event)(HostEvent::Crashed { pid, reason });
                }
            })
            .map_err(|e| format!("spawn broker thread failed: {e}"))?;

        Ok(Self {
            pending_document,
            tx,
            child,
            pid,
            window_id,
            cross_tab,
            site_lock,
            container_id,
            committed_origin,
            last_paste_gesture,
            oopifs,
            focused_oopif,
            shutting_down,
            surface,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn window_id(&self) -> u64 {
        self.window_id
    }

    /// Snapshot of active child OOPIF surfaces + validated geometry for
    /// browser-side compositing (parent renderer never receives child pixels).
    pub fn oopif_composites(&self) -> Vec<OopifComposite> {
        let layers = {
            let s = self.surface.lock().unwrap_or_else(|e| e.into_inner());
            s.oopif_layers.clone()
        };
        if layers.is_empty() {
            return Vec::new();
        }
        let oopifs = self.oopifs.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(layers.len());
        for layer in layers {
            if layer.clip[2] <= 0 || layer.clip[3] <= 0 || layer.rect[2] <= 0 || layer.rect[3] <= 0 {
                continue;
            }
            if let Some(child) = oopifs.get(&layer.frame_id)
                && let Some(ref host) = child.host
            {
                out.push(OopifComposite {
                    frame_id: layer.frame_id,
                    pid: host.pid(),
                    surface: Arc::clone(&host.surface),
                    rect: layer.rect,
                    clip: layer.clip,
                    cross_site: child.cross_site,
                });
            }
        }
        out
    }

    /// Browser-side hit-test against reported OOPIF geometry (topmost first).
    /// Returns `Some((frame_id, local_x_css, local_y_css))` when `(x_css, y_css)`
    /// lands inside a visible, live child OOPIF.
    pub fn hit_test_oopif(&self, x_css: f32, y_css: f32) -> Option<(u64, f32, f32)> {
        let layers = {
            let s = self.surface.lock().unwrap_or_else(|e| e.into_inner());
            s.oopif_layers.clone()
        };
        let oopifs = self.oopifs.lock().unwrap_or_else(|e| e.into_inner());
        for layer in layers.iter().rev() {
            if layer.clip[2] <= 0 || layer.clip[3] <= 0 {
                continue;
            }
            let [rx, ry, rw, rh] = layer.css_rect;
            if rw <= 0.0 || rh <= 0.0 {
                continue;
            }
            if x_css >= rx && x_css < rx + rw && y_css >= ry && y_css < ry + rh && oopifs.contains_key(&layer.frame_id) {
                return Some((layer.frame_id, x_css - rx, y_css - ry));
            }
        }
        None
    }

    pub fn focused_oopif(&self) -> Option<u64> {
        *self.focused_oopif.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Route a browser-side `MouseDown` directly to a hit child OOPIF (updating
    /// OOPIF keyboard focus). Returns `true` if handled by a child OOPIF.
    pub fn route_mouse_down(&self, x_css: f32, y_css: f32, button: u8, buttons: u16, modifiers: u8) -> bool {
        if let Some((frame_id, lx, ly)) = self.hit_test_oopif(x_css, y_css) {
            *self.focused_oopif.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame_id);
            if let Some(child_tx) = self.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| o.tx.clone()) {
                let _ = child_tx.push(
                    tags::BROWSER_TO_RENDERER,
                    &BrowserToRenderer::MouseDown { x_css: lx, y_css: ly, button, buttons, modifiers }.to_bytes(),
                );
                return true;
            }
        }
        *self.focused_oopif.lock().unwrap_or_else(|e| e.into_inner()) = None;
        false
    }

    /// Route a browser-side `MouseUp` directly to a hit child OOPIF.
    pub fn route_mouse_up(&self, x_css: f32, y_css: f32, button: u8, buttons: u16, modifiers: u8) -> bool {
        if let Some((frame_id, lx, ly)) = self.hit_test_oopif(x_css, y_css)
            && let Some(child_tx) = self.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| o.tx.clone())
        {
            let _ = child_tx.push(
                tags::BROWSER_TO_RENDERER,
                &BrowserToRenderer::MouseUp { x_css: lx, y_css: ly, button, buttons, modifiers }.to_bytes(),
            );
            return true;
        }
        false
    }

    /// Route a browser-side `Click` directly to a hit child OOPIF (updating focus).
    pub fn route_click(&self, x_css: f32, y_css: f32, button: u8, modifiers: u8) -> bool {
        if let Some((frame_id, lx, ly)) = self.hit_test_oopif(x_css, y_css) {
            *self.focused_oopif.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame_id);
            if let Some(child_tx) = self.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| o.tx.clone()) {
                let _ = child_tx.push(
                    tags::BROWSER_TO_RENDERER,
                    &BrowserToRenderer::Click { x_css: lx, y_css: ly, button, modifiers }.to_bytes(),
                );
                return true;
            }
        }
        *self.focused_oopif.lock().unwrap_or_else(|e| e.into_inner()) = None;
        false
    }

    /// Route a browser-side `MouseMove` directly to a hit child OOPIF.
    pub fn route_mouse_move(&self, x_css: f32, y_css: f32, buttons: u16) -> bool {
        if let Some((frame_id, lx, ly)) = self.hit_test_oopif(x_css, y_css)
            && let Some(child_tx) = self.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| o.tx.clone())
        {
            let _ = child_tx.push(
                tags::BROWSER_TO_RENDERER,
                &BrowserToRenderer::MouseMove { x_css: lx, y_css: ly, buttons }.to_bytes(),
            );
            return true;
        }
        false
    }

    /// Route a browser-side wheel `ScrollBy` directly to a hit child OOPIF.
    pub fn route_scroll(&self, dx: f32, dy: f32, x_css: f32, y_css: f32, wheel: Option<(f32, f32)>) -> bool {
        if let Some((frame_id, lx, ly)) = self.hit_test_oopif(x_css, y_css)
            && let Some(child_tx) = self.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| o.tx.clone())
        {
            let _ = child_tx.push(
                tags::BROWSER_TO_RENDERER,
                &BrowserToRenderer::ScrollBy { dx, dy, x_css: lx, y_css: ly, wheel }.to_bytes(),
            );
            return true;
        }
        false
    }

    /// Route a browser-side `Key` event directly to the currently focused child OOPIF.
    #[allow(clippy::too_many_arguments)]
    pub fn route_key(
        &self,
        down: bool,
        key: String,
        code: String,
        key_code: u32,
        repeat: bool,
        text: Option<String>,
        modifiers: u8,
    ) -> bool {
        let Some(frame_id) = self.focused_oopif() else { return false };
        let child_tx = self.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| o.tx.clone());
        if let Some(tx) = child_tx {
            let _ = tx.push(
                tags::BROWSER_TO_RENDERER,
                &BrowserToRenderer::Key { down, key, code, key_code, repeat, text, modifiers }.to_bytes(),
            );
            true
        } else {
            *self.focused_oopif.lock().unwrap_or_else(|e| e.into_inner()) = None;
            false
        }
    }

    pub fn shm_bytes(&self) -> usize {
        let s = self.surface.lock().unwrap_or_else(|e| e.into_inner());
        s.regions.values().map(|r| r.len()).sum::<usize>() + s.video_regions.values().map(|r| r.len()).sum::<usize>()
    }

    pub fn site_lock(&self) -> Option<&SiteKey> {
        self.site_lock.as_ref()
    }

    pub fn container_id(&self) -> crate::containers::ContainerId {
        self.container_id
    }

    /// Whether `url` is allowed by this renderer's browser-enforced `site_lock`.
    #[allow(dead_code)]
    pub fn allows_url(&self, url: &Url) -> bool {
        site_lock_allows_url(self.site_lock.as_ref(), url)
    }

    /// Whether `origin` is allowed by this renderer's browser-enforced `site_lock`.
    pub fn allows_origin(&self, origin: &str) -> bool {
        site_lock_allows_origin(self.site_lock.as_ref(), origin)
    }

    /// Record the browser-verified exact committed origin for this renderer
    /// (used for `OopifPostMessage` and broker CORS checks). Ignored if
    /// `origin` falls outside `self.site_lock`.
    pub fn set_committed_origin(&self, origin: Option<String>) {
        let checked = origin.filter(|o| site_lock_allows_origin(self.site_lock.as_ref(), o));
        *self.committed_origin.lock().unwrap_or_else(|e| e.into_inner()) = checked;
    }

    /// Register the top-level request before it can reach the broker.
    /// On a site swap the network already followed the redirect, so the
    /// new renderer consumes that exact response without a second fetch.
    pub fn send_document(&self, msg: &BrowserToRenderer, response: Option<Box<Response>>) -> Result<(), IpcError> {
        if let BrowserToRenderer::Navigate { navigation_id, url, post, .. } = msg {
            let mut pending = self.pending_document.lock().unwrap_or_else(|e| e.into_inner());
            *pending = Url::parse(url).ok().map(|url| PendingDocument {
                navigation_id: *navigation_id, url, post: post.is_some(), response,
            });
        }
        self.send(msg)
    }

    pub fn send(&self, msg: &BrowserToRenderer) -> Result<(), IpcError> {
        if let BrowserToRenderer::Key { down: true, key, modifiers, .. } = msg
            && is_paste_shortcut(key, *modifiers)
        {
            *self.last_paste_gesture.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        self.tx.push(tags::BROWSER_TO_RENDERER, &msg.to_bytes())
    }

    /// Forcefully terminate the renderer process (also used by crash-isolation tests).
    #[allow(dead_code)]
    pub fn kill(&self) {
        self.oopifs.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.tx.shutdown();
    }
}

impl Drop for RendererHost {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.cross_tab.unregister(self.window_id);
        self.oopifs.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let _ = self.send(&BrowserToRenderer::Shutdown);
        self.tx.shutdown();
        if let Ok(mut c) = self.child.lock() {
            let deadline = Instant::now() + Duration::from_millis(200);
            loop {
                match c.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    _ => {
                        let _ = c.kill();
                        let _ = c.wait();
                        break;
                    }
                }
            }
        }
    }
}

fn handle_renderer_push(
    ev: RendererToBrowser,
    #[cfg(unix)] fd: Option<OwnedFd>,
    #[cfg(windows)] process_handle: usize,
    surface: &Arc<Mutex<RemoteSurface>>,
    on_event: &Arc<dyn Fn(HostEvent) + Send + Sync>,
) {
    match ev {
        RendererToBrowser::Ready { pid, sandbox } => {
            crate::diag::event("renderer_sandbox", &[("pid", pid.to_string()), ("sandbox", sandbox.clone())]);
            on_event(HostEvent::Ready { pid, sandbox })
        }
        RendererToBrowser::Progress { navigation_id, stage, done } => {
            on_event(HostEvent::Progress { navigation_id, stage, done });
        }
        RendererToBrowser::FrameReady {
            navigation_id,
            shm_id,
            shm_name,
            width,
            height,
            scroll_y,
            doc_height,
            dom_version,
            background_rgb,
        } => {
            let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
            if width == 0 || height == 0 || expected == 0 || expected > slop_ipc::MAX_SHM_BYTES {
                return;
            }
            if let Ok(mut surf) = surface.lock() {
                #[cfg(unix)]
                if let Some(owned_fd) = fd
                    && let Ok(region) = ShmRegion::from_fd(owned_fd, expected)
                {
                    surf.insert_region(shm_id, region);
                }
                #[cfg(windows)]
                if let Some(name) = shm_name
                    && let Ok(region) = ShmRegion::open_from_process(process_handle as std::os::windows::io::RawHandle, &name, expected)
                {
                    surf.insert_region(shm_id, region);
                }
                #[cfg(unix)]
                let _ = shm_name;

                surf.active_shm_id = Some(shm_id);
                surf.width = width;
                surf.height = height;
                surf.scroll_y = scroll_y;
                surf.doc_height = doc_height;
                surf.background_rgb = background_rgb;
                surf.generation = surf.generation.wrapping_add(1);
                if let Some(layers) = surf.pending_layers.take() {
                    surf.video_layers = layers;
                }
                if let Some(oopif_layers) = surf.pending_oopif_layers.take() {
                    surf.oopif_layers = oopif_layers;
                }
            }
            on_event(HostEvent::FrameReady { navigation_id, width, height, scroll_y, doc_height, dom_version, background_rgb });
        }
        RendererToBrowser::VideoLayers { navigation_id: _, layers } => {
            if let Ok(mut surf) = surface.lock() {
                surf.pending_layers = Some(layers);
            }
        }
        RendererToBrowser::OopifLayers { navigation_id: _, mut layers } => {
            // Clamp reported OOPIF layer count to MAX_OOPIFS (16) and validate dimensions.
            layers.truncate(16);
            for l in &mut layers {
                l.rect[2] = l.rect[2].clamp(0, 8192);
                l.rect[3] = l.rect[3].clamp(0, 8192);
                l.clip[2] = l.clip[2].clamp(0, 8192);
                l.clip[3] = l.clip[3].clamp(0, 8192);
            }
            if let Ok(mut surf) = surface.lock() {
                surf.pending_oopif_layers = Some(layers);
            }
        }
        RendererToBrowser::VideoFrame { navigation_id: _, node, shm_id, shm_name, nv12, width, height, y_stride, uv_stride } => {
            let frame = RemoteVideoFrame {
                shm_id,
                nv12,
                width,
                height,
                y_stride: y_stride as usize,
                uv_stride: uv_stride as usize,
                generation: 0,
            };
            let expected: usize = frame.plane_lens().iter().sum();
            if (width as usize) > y_stride as usize || expected == 0 || expected > slop_ipc::MAX_SHM_BYTES {
                return;
            }
            if let Ok(mut surf) = surface.lock() {
                #[cfg(unix)]
                if let Some(owned_fd) = fd {
                    match ShmRegion::from_fd(owned_fd, expected) {
                        Ok(region) => surf.insert_video_region(shm_id, region),
                        Err(e) if debug_video_overlay() => eprintln!("[video-overlay] browser VideoFrame from_fd failed: {e}"),
                        Err(_) => {}
                    }
                } else if debug_video_overlay() && !surf.video_regions.contains_key(&shm_id) {
                    eprintln!("[video-overlay] browser VideoFrame shm_id={shm_id} missing fd and not in video_regions");
                }
                #[cfg(windows)]
                if let Some(name) = shm_name
                    && let Ok(region) = ShmRegion::open_from_process(process_handle as std::os::windows::io::RawHandle, &name, expected)
                {
                    surf.insert_video_region(shm_id, region);
                }
                #[cfg(unix)]
                let _ = shm_name;
                let generation = surf.video_frames.get(&node).map_or(1, |f| f.generation.wrapping_add(1));
                surf.video_frames.insert(node, RemoteVideoFrame { generation, ..frame });
            }
            on_event(HostEvent::VideoFrame);
        }
        RendererToBrowser::TitleChanged { navigation_id, title } => {
            on_event(HostEvent::TitleChanged { navigation_id, title });
        }
        RendererToBrowser::UrlChanged { navigation_id, url, push_history } => {
            on_event(HostEvent::UrlChanged { navigation_id, url, push_history });
        }
        RendererToBrowser::LoadFinished { navigation_id, ok, error, live, title, final_url, scripts_emptied } => {
            on_event(HostEvent::LoadFinished { navigation_id, ok, error, live, title, final_url, scripts_emptied });
        }
        RendererToBrowser::Console { navigation_id, lines } => {
            on_event(HostEvent::Console { navigation_id, lines });
        }
        RendererToBrowser::CursorChanged { cursor } => {
            on_event(HostEvent::CursorChanged { cursor });
        }
        RendererToBrowser::HoverLink { url } => {
            on_event(HostEvent::HoverLink { url });
        }
        RendererToBrowser::NavigateRequest { navigation_id, url, post } => {
            if let Ok(parsed) = Url::parse(&url) {
                on_event(HostEvent::NavigateRequest { navigation_id, url: parsed, post });
            }
        }
        RendererToBrowser::OpenTabRequest { navigation_id, url, activate } => {
            if let Ok(parsed) = Url::parse(&url) {
                on_event(HostEvent::OpenTabRequest { navigation_id, url: parsed, activate });
            }
        }
        RendererToBrowser::AudioState { navigation_id, audible } => {
            on_event(HostEvent::AudioState { navigation_id, audible });
        }
        RendererToBrowser::DownloadData { navigation_id, url, name, body } => {
            if let Ok(parsed) = Url::parse(&url) {
                on_event(HostEvent::DownloadData { navigation_id, url: parsed, name, body });
            }
        }
        RendererToBrowser::SandboxSelfTestResult { ok, detail } => {
            on_event(HostEvent::SandboxSelfTestResult { ok, detail });
        }
        RendererToBrowser::Fullscreen { navigation_id, enter, video } => {
            on_event(HostEvent::Fullscreen { navigation_id, enter, video });
        }
        RendererToBrowser::DebugInspectResult { id, content_type, body } => {
            crate::debug_server::complete_inspect(id, content_type, body);
        }
        RendererToBrowser::FindResult { navigation_id, total, current } => {
            on_event(HostEvent::FindResult { navigation_id, total, current });
        }
        RendererToBrowser::OpenFilePicker { navigation_id, node, multiple } => {
            on_event(HostEvent::OpenFilePicker { navigation_id, node, multiple });
        }
        RendererToBrowser::CredentialsSubmitted { navigation_id, origin, username, password } => {
            on_event(HostEvent::CredentialsSubmitted { navigation_id, origin, username, password });
        }
        RendererToBrowser::LoginFormDetected { navigation_id, origin } => {
            on_event(HostEvent::LoginFormDetected { navigation_id, origin });
        }
        RendererToBrowser::PageIndexText { navigation_id, url, title, text } => {
            on_event(HostEvent::PageIndexText { navigation_id, url, title, text });
        }
        RendererToBrowser::A11yTreeUpdated { navigation_id, title, focus_node, nodes } => {
            let (title, focus_node, nodes) = crate::a11y::sanitize_ipc_a11y_snapshot(title, focus_node, nodes);
            on_event(HostEvent::A11yTreeUpdated { navigation_id, title, focus_node, nodes });
        }
        RendererToBrowser::EditState { navigation_id, caret, color, rects, editing } => {
            let four = |v: &[f32]| -> Option<[f32; 4]> { (v.len() == 4 && v.iter().all(|x| x.is_finite())).then(|| [v[0], v[1], v[2], v[3]]) };
            let paint = crate::caret::EditPaint {
                caret: four(&caret),
                color: (color & 0xff_ffff, (color >> 24) as u8),
                rects: rects.chunks_exact(4).filter_map(four).take(10_000).collect(),
                editing,
            };
            if let Ok(mut surf) = surface.lock() {
                surf.edit = (navigation_id, paint);
            }
            on_event(HostEvent::EditState { navigation_id, editing });
        }
    }
}

fn broker_websocket(ctx: &BrokerContext, socket_id: u64) -> Option<Arc<BrokerWebSocket>> {
    ctx.websockets.lock().unwrap_or_else(|e| e.into_inner()).get(&socket_id).cloned()
}

/// Open a WebSocket for a renderer, once its handshake is over.
fn broker_websocket_open(ctx: &BrokerContext, url: &str, protocols: Vec<String>, origin: String) -> Result<(u64, String), IpcNetError> {
    let url = Url::parse(url).map_err(|e| IpcNetError::BadUrl(e.to_string()))?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(IpcNetError::UnsupportedScheme(url.scheme().to_string()));
    }
    // The renderer names the document's origin (the `Origin` header); a
    // renderer locked to a site may only speak for that site.
    if !site_lock_allows_origin(ctx.site_lock.as_ref(), &origin) {
        crate::diag::event("websocket_refused", &[("url", url.to_string()), ("origin", origin)]);
        return Err(IpcNetError::Blocked);
    }
    if ctx.websockets.lock().unwrap_or_else(|e| e.into_inner()).len() >= MAX_BROKER_WEBSOCKETS {
        return Err(IpcNetError::Protocol("too many WebSockets".into()));
    }
    let handle = crate::websocket::spawn(Arc::clone(&ctx.client), url, protocols, origin)
        .ok_or_else(|| IpcNetError::Io("could not start the WebSocket's thread".into()))?;
    let protocol = match handle.from.recv() {
        Ok(crate::websocket::FromSocket::Open(protocol)) => protocol,
        _ => return Err(IpcNetError::Protocol("the WebSocket handshake failed".into())),
    };
    let id = ctx.next_websocket_id.fetch_add(1, Ordering::Relaxed);
    let socket = Arc::new(BrokerWebSocket { to: Mutex::new(handle.to), from: Mutex::new(handle.from) });
    ctx.websockets.lock().unwrap_or_else(|e| e.into_inner()).insert(id, socket);
    // The renderer may have gone during the handshake, after its sockets
    // were let go: then this one goes too.
    if ctx.tx.is_closed() {
        ctx.websockets.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        return Err(IpcNetError::Io("the renderer is gone".into()));
    }
    Ok((id, protocol))
}

/// What has arrived on a renderer's WebSocket, waiting up to `wait` for
/// the first of it. The socket is let go once it has closed.
fn broker_websocket_poll(ctx: &BrokerContext, socket_id: u64, wait: Duration) -> Vec<IpcWsEvent> {
    use crate::websocket::FromSocket;
    let gone = || IpcWsEvent::Closed { code: 1006, reason: String::new(), clean: false };
    let Some(socket) = broker_websocket(ctx, socket_id) else { return vec![gone()] };
    let from = socket.from.lock().unwrap_or_else(|e| e.into_inner());
    let mut events = Vec::new();
    let mut next = match from.recv_timeout(wait) {
        Ok(event) => Some(event),
        Err(mpsc::RecvTimeoutError::Timeout) => return events,
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
    };
    loop {
        match next {
            Some(FromSocket::Open(_)) => {}
            Some(FromSocket::Text(text)) => events.push(IpcWsEvent::Text(text)),
            Some(FromSocket::Binary(bytes)) => events.push(IpcWsEvent::Binary(bytes)),
            Some(FromSocket::Closed { code, reason, clean }) => {
                events.push(IpcWsEvent::Closed { code, reason, clean });
                break;
            }
            None => {
                events.push(gone());
                break;
            }
        }
        next = match from.try_recv() {
            Ok(event) => Some(event),
            Err(mpsc::TryRecvError::Empty) => return events,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
    }
    drop(from);
    ctx.websockets.lock().unwrap_or_else(|e| e.into_inner()).remove(&socket_id);
    events
}

/// Enforce broker-side network policy on an outgoing renderer `NetFetch` or
/// `NetStreamStart` request:
/// - scheme & navigation site-lock enforcement
/// - force `initiator` (and cross-site `referrer`) to the locked site
/// - strip forbidden / spoofed renderer-supplied headers
/// - perform broker-side `OPTIONS` CORS preflight for cross-site credentialed
///   non-simple requests before the real request ever touches the target server
fn enforce_broker_request_policy(ctx: &BrokerContext, net_req: &mut Request) -> Result<(), IpcNetError> {
    let disallowed_scheme = ctx.site_lock.is_some()
        && !matches!(net_req.url.scheme(), "http" | "https" | "data");
    if disallowed_scheme
        || (net_req.options.navigation && !site_lock_allows_url(ctx.site_lock.as_ref(), &net_req.url))
    {
        return Err(IpcNetError::Blocked);
    }
    let Some(lock) = ctx.site_lock.as_ref() else {
        return Ok(());
    };
    let locked_url = ctx
        .verified_url()
        .or_else(|| Url::parse(&lock.origin_string()).ok());
    // Override untrusted/forged `initiator` so a compromised renderer can never
    // attach SameSite=Strict/Lax cookies to cross-site requests.
    let initiator_valid = net_req
        .options
        .initiator
        .as_ref()
        .is_some_and(|u| site_lock_allows_url(Some(lock), u));
    if !initiator_valid {
        net_req.options.initiator = locked_url.clone();
    }
    if let Some(ref r) = net_req.options.referrer
        && !site_lock_allows_url(Some(lock), r)
    {
        net_req.options.referrer = locked_url.clone();
    }
    sanitize_renderer_headers(&mut net_req.headers, Some(lock));

    // Cross-site subresource request: enforce broker-side CORS preflight for
    // credentialed non-simple requests (non-simple method or non-safelisted headers).
    let is_cross_site = !net_req.options.navigation
        && SiteKey::from_url(&net_req.url).as_ref().is_some_and(|s| s != lock);
    if is_cross_site {
        let (origin_str, exact_known) = ctx
            .verified_origin_info()
            .unwrap_or_else(|| (lock.origin_string(), false));
        let simple_method = matches!(net_req.method.to_ascii_uppercase().as_str(), "GET" | "HEAD" | "POST");
        let unsafe_headers = non_safelisted_request_headers(&net_req.headers);
        if net_req.options.credentials && (!simple_method || !unsafe_headers.is_empty()) {
            let Some(origin_url) = locked_url.as_ref() else {
                return Err(IpcNetError::Blocked);
            };
            let approved = broker_cors_preflight(
                &ctx.client,
                &net_req.url,
                &net_req.method,
                &unsafe_headers,
                &origin_str,
                origin_url,
                lock,
                exact_known,
                true,
            );
            if !approved {
                crate::diag::event(
                    "ipc_policy_violation",
                    &[("kind", "BrokerCorsPreflightDenied".into()), ("url", net_req.url.to_string())],
                );
                return Err(IpcNetError::Blocked);
            }
            net_req.headers.set("Origin", &origin_str);
        } else if net_req.options.destination == Destination::Fetch
            && !net_req.method.eq_ignore_ascii_case("OPTIONS")
            && net_req.headers.get("origin").is_none()
        {
            net_req.headers.set("Origin", &origin_str);
        }
    }
    Ok(())
}

/// Check broker-side CORS response policy for cross-site `Destination::Fetch`
/// responses before returning headers/body to the renderer.
fn broker_fetch_response_cors_ok(
    ctx: &BrokerContext,
    net_req: &Request,
    resp_url: &Url,
    resp_headers: &Headers,
) -> bool {
    if net_req.options.navigation || net_req.options.destination != Destination::Fetch {
        return true;
    }
    let Some(lock) = ctx.site_lock.as_ref() else {
        return true;
    };
    let Some(resp_site) = SiteKey::from_url(resp_url) else {
        return true;
    };
    if &resp_site == lock {
        return true;
    }
    let (origin_str, exact_known) = ctx
        .verified_origin_info()
        .unwrap_or_else(|| (lock.origin_string(), false));
    cors_response_allowed(resp_headers, &origin_str, lock, exact_known, net_req.options.credentials)
}

fn handle_broker_rpc(req_id: u64, req: BrokerRequest, ctx: Arc<BrokerContext>) {
    match req {
        // Network, dialog, OOPIF spawn, and media calls can block — run them
        // on worker threads so the IPC dispatch loop stays responsive.
        BrokerRequest::NetFetch(ipc_req) => {
            let Some(permit) = FetchPermit::try_acquire(&ctx.in_flight_fetches, MAX_IN_FLIGHT_FETCHES) else {
                let resp = BrokerResponse::NetFetch(Err(IpcNetError::Protocol("too many concurrent fetches".into())));
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
                return;
            };
            std::thread::spawn(move || {
                let _permit = permit;
                let resp = match from_ipc_request(ipc_req) {
                    Ok(mut net_req) => {
                        if let Err(err) = enforce_broker_request_policy(&ctx, &mut net_req) {
                            BrokerResponse::NetFetch(Err(err))
                        } else {
                            let mut document = PendingDocument::claim(&ctx.pending_document, &net_req);
                            let result = match document.as_mut().and_then(|d| d.response.take()) {
                                Some(response) => Ok(*response),
                                None => ctx.client.request(&net_req),
                            };
                            match result {
                                Ok(r) if net_req.options.navigation && !site_lock_allows_url(ctx.site_lock.as_ref(), &r.url) => {
                                    // Only the browser's own HTTP result can authorize
                                    // this handoff. Never follow a renderer's URL claim.
                                    if let Some(load) = document
                                        && matches!(r.url.scheme(), "http" | "https")
                                        && SiteKey::from_url(&r.url).is_some()
                                    {
                                        (ctx.on_event)(HostEvent::RedirectedDocument {
                                            navigation_id: load.navigation_id,
                                            response: Box::new(r),
                                        });
                                    }
                                    BrokerResponse::NetFetch(Err(IpcNetError::Blocked))
                                }
                                Ok(mut r) => {
                                    let orb_blocked = !net_req.options.navigation
                                        && ctx.site_lock.as_ref().is_some_and(|lock| {
                                            orb_should_block_with_credentials(
                                                lock,
                                                &r.url,
                                                &r.headers,
                                                &r.body,
                                                net_req.options.credentials,
                                            )
                                        });
                                    let cors_blocked = !broker_fetch_response_cors_ok(&ctx, &net_req, &r.url, &r.headers);
                                    if orb_blocked || cors_blocked {
                                        BrokerResponse::NetFetch(Err(IpcNetError::Blocked))
                                    } else {
                                        if net_req.options.destination == Destination::Fetch {
                                            r.headers.remove("set-cookie");
                                            r.headers.remove("set-cookie2");
                                        }
                                        // Apply browser-process content-blocker response filtering
                                        // (e.g. stripping YouTube `adPlacements`/`adSlots` manifests)
                                        // since renderer child processes do not load user settings.
                                        crate::adblock::filter_response(&r.url, &mut r.body);
                                        BrokerResponse::NetFetch(Ok(to_ipc_response(r)))
                                    }
                                }
                                Err(e) => BrokerResponse::NetFetch(Err(to_ipc_error(e))),
                            }
                        }
                    }
                    Err(e) => BrokerResponse::NetFetch(Err(e)),
                };
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
            });
        }
        BrokerRequest::NetStreamStart(ipc_req) => {
            const MAX_BROKER_STREAMS: usize = 64;
            const STREAM_ORB_SNIFF_BYTES: usize = 1024;
            std::thread::spawn(move || {
                let resp = match from_ipc_request(ipc_req) {
                    Ok(mut net_req) => {
                        if let Err(err) = enforce_broker_request_policy(&ctx, &mut net_req) {
                            BrokerResponse::NetStreamStart(Err(err))
                        } else if ctx.streams.lock().unwrap_or_else(|e| e.into_inner()).len() >= MAX_BROKER_STREAMS {
                            BrokerResponse::NetStreamStart(Err(IpcNetError::Protocol("too many active streams".into())))
                        } else {
                            match ctx.client.request_streaming(&net_req) {
                                Ok(sr) if net_req.options.navigation && !site_lock_allows_url(ctx.site_lock.as_ref(), &sr.url) => {
                                    BrokerResponse::NetStreamStart(Err(IpcNetError::Blocked))
                                }
                                Ok(mut sr) => {
                                    let cors_blocked = !broker_fetch_response_cors_ok(&ctx, &net_req, &sr.url, &sr.headers);
                                    let header_orb_blocked = !net_req.options.navigation
                                        && ctx.site_lock.as_ref().is_some_and(|lock| {
                                            orb_should_block_with_credentials(
                                                lock,
                                                &sr.url,
                                                &sr.headers,
                                                &[],
                                                net_req.options.credentials,
                                            )
                                        });
                                    let mut prefix = Vec::new();
                                    let mut body_orb_blocked = false;
                                    if !cors_blocked
                                        && !header_orb_blocked
                                        && !net_req.options.navigation
                                        && let Some(lock) = ctx.site_lock.as_ref()
                                        && SiteKey::from_url(&sr.url).as_ref().is_some_and(|s| s != lock)
                                        && orb_needs_body_sniff(&sr.headers)
                                    {
                                        // Buffer up to the first 1024 bytes BEFORE exposing any
                                        // stream bytes to the renderer so text/plain / JSON /
                                        // HTML / XSSI payloads are caught by ORB.
                                        let has_content_len = sr.headers.get("content-length").is_some();
                                        let mut tmp = [0u8; STREAM_ORB_SNIFF_BYTES];
                                        loop {
                                            let need = STREAM_ORB_SNIFF_BYTES.saturating_sub(prefix.len());
                                            if need == 0 {
                                                break;
                                            }
                                            match sr.read(&mut tmp[..need]) {
                                                Ok(0) | Err(_) => break,
                                                Ok(n) => {
                                                    prefix.extend_from_slice(&tmp[..n]);
                                                    if !has_content_len {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        body_orb_blocked = orb_should_block_with_credentials(
                                            lock,
                                            &sr.url,
                                            &sr.headers,
                                            &prefix,
                                            net_req.options.credentials,
                                        );
                                    }
                                    if cors_blocked || header_orb_blocked || body_orb_blocked {
                                        if let Some(stop) = sr.shutdown_handle() {
                                            stop();
                                        }
                                        BrokerResponse::NetStreamStart(Err(IpcNetError::Blocked))
                                    } else {
                                        let sid = ctx.next_stream_id.fetch_add(1, Ordering::Relaxed);
                                        let shutdown = sr.shutdown_handle();
                                        let headers = sr
                                            .headers
                                            .iter()
                                            .filter(|(k, _)| {
                                                net_req.options.destination != Destination::Fetch
                                                    || !(k.eq_ignore_ascii_case("set-cookie")
                                                        || k.eq_ignore_ascii_case("set-cookie2"))
                                            })
                                            .map(|(k, v)| (k.to_string(), v.to_string()))
                                            .collect();
                                        let head = IpcStreamHead {
                                            stream_id: sid,
                                            url: sr.url.to_string(),
                                            status: sr.status,
                                            reason: sr.reason.clone(),
                                            headers,
                                        };
                                        ctx.streams.lock().unwrap_or_else(|e| e.into_inner()).insert(
                                            sid,
                                            BrokerNetStream {
                                                stream: Arc::new(Mutex::new(sr)),
                                                prefix: Arc::new(Mutex::new(VecDeque::from(prefix))),
                                                shutdown,
                                            },
                                        );
                                        BrokerResponse::NetStreamStart(Ok(head))
                                    }
                                }
                                Err(e) => BrokerResponse::NetStreamStart(Err(to_ipc_error(e))),
                            }
                        }
                    }
                    Err(e) => BrokerResponse::NetStreamStart(Err(e)),
                };
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
            });
        }
        BrokerRequest::NetStreamRead { stream_id, max_bytes } => {
            std::thread::spawn(move || {
                let entry = ctx
                    .streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&stream_id)
                    .map(|e| (Arc::clone(&e.stream), Arc::clone(&e.prefix)));
                let resp = match entry {
                    Some((sr, prefix)) => {
                        let cap = (max_bytes as usize).clamp(1, 1024 * 1024);
                        let buffered = {
                            let mut pref = prefix.lock().unwrap_or_else(|e| e.into_inner());
                            if !pref.is_empty() {
                                let take = cap.min(pref.len());
                                Some(pref.drain(..take).collect::<Vec<u8>>())
                            } else {
                                None
                            }
                        };
                        if let Some(bytes) = buffered {
                            BrokerResponse::NetStreamChunk(Ok(bytes))
                        } else {
                            let mut buf = vec![0u8; cap];
                            match sr.lock().unwrap_or_else(|e| e.into_inner()).read(&mut buf) {
                                Ok(n) => {
                                    buf.truncate(n);
                                    if n == 0 {
                                        ctx.streams.lock().unwrap_or_else(|e| e.into_inner()).remove(&stream_id);
                                    }
                                    BrokerResponse::NetStreamChunk(Ok(buf))
                                }
                                Err(e) => {
                                    ctx.streams.lock().unwrap_or_else(|e| e.into_inner()).remove(&stream_id);
                                    BrokerResponse::NetStreamChunk(Err(e.to_string()))
                                }
                            }
                        }
                    }
                    None => BrokerResponse::NetStreamChunk(Ok(Vec::new())),
                };
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
            });
        }
        BrokerRequest::NetStreamClose { stream_id } => {
            if let Some(entry) = ctx.streams.lock().unwrap_or_else(|e| e.into_inner()).remove(&stream_id)
                && let Some(stop) = entry.shutdown
            {
                // Call the lock-free shutdown handle directly without locking
                // `entry.stream`, which may be held by a blocked `NetStreamRead`.
                stop();
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::CookieGet { url } => {
            let val = Url::parse(&url)
                .ok()
                .filter(|u| site_lock_allows_url(ctx.site_lock.as_ref(), u))
                .map(|u| ctx.client.cookies_for(&u))
                .unwrap_or_default();
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::CookieValue(val).to_bytes());
        }
        BrokerRequest::CookieSet { url, header } => {
            if let Ok(u) = Url::parse(&url)
                && site_lock_allows_url(ctx.site_lock.as_ref(), &u)
            {
                ctx.client.set_cookie(&u, &header);
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::LocalStorageGetAll { origin } => {
            let entries = if site_lock_allows_origin(ctx.site_lock.as_ref(), &origin) {
                let scoped = ctx.scoped_storage_origin(&origin);
                script::broker_local_storage_get_all(&scoped)
            } else {
                Vec::new()
            };
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::LocalStorageEntries(entries).to_bytes());
        }
        BrokerRequest::LocalStorageSet { origin, key, value } => {
            const MAX_LS_ITEM_BYTES: usize = 5 * 1024 * 1024;
            if site_lock_allows_origin(ctx.site_lock.as_ref(), &origin)
                && key.len().saturating_add(value.len()) <= MAX_LS_ITEM_BYTES
            {
                let scoped = ctx.scoped_storage_origin(&origin);
                script::broker_local_storage_set(&scoped, &key, &value);
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::LocalStorageRemove { origin, key } => {
            if site_lock_allows_origin(ctx.site_lock.as_ref(), &origin) {
                let scoped = ctx.scoped_storage_origin(&origin);
                script::broker_local_storage_remove(&scoped, &key);
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::LocalStorageClear { origin } => {
            if site_lock_allows_origin(ctx.site_lock.as_ref(), &origin) {
                let scoped = ctx.scoped_storage_origin(&origin);
                script::broker_local_storage_clear(&scoped);
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::IndexedDbGet { origin, name, have } => {
            let val = if site_lock_allows_origin(ctx.site_lock.as_ref(), &origin) {
                let scoped = ctx.scoped_storage_origin(&origin);
                script::broker_idb_get(&scoped, &name, have)
            } else {
                None
            };
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::IndexedDbValue(val).to_bytes());
        }
        BrokerRequest::IndexedDbPut { origin, name, json, buffers, base, snapshot, version } => {
            // idb_store refuses parts with too many buffers or bytes.
            let generation = if site_lock_allows_origin(ctx.site_lock.as_ref(), &origin) {
                let scoped = ctx.scoped_storage_origin(&origin);
                script::broker_idb_commit(&scoped, &name, base, (json, buffers), snapshot, version)
            } else {
                None
            };
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::IndexedDbValue(generation.map(|g| (g, Vec::new()))).to_bytes());
        }
        BrokerRequest::IndexedDbDelete { origin, name } => {
            if site_lock_allows_origin(ctx.site_lock.as_ref(), &origin) {
                let scoped = ctx.scoped_storage_origin(&origin);
                script::broker_idb_delete(&scoped, &name);
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::IndexedDbList { origin } => {
            let names = if site_lock_allows_origin(ctx.site_lock.as_ref(), &origin) {
                let scoped = ctx.scoped_storage_origin(&origin);
                script::broker_idb_list(&scoped)
            } else {
                Vec::new()
            };
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::IndexedDbNames(names).to_bytes());
        }
        BrokerRequest::ClipboardRead => {
            // Refuse silent background clipboard theft: require a fresh
            // browser-verified user paste gesture (`Ctrl+V` / `Shift+Insert`)
            // sent to this renderer within `PASTE_GESTURE_WINDOW` (2 s).
            let has_paste_gesture = ctx
                .last_paste_gesture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some_and(|t| t.elapsed() <= PASTE_GESTURE_WINDOW);
            let text = if has_paste_gesture {
                #[cfg(test)]
                {
                    Some("test-clipboard".to_string())
                }
                #[cfg(not(test))]
                {
                    arboard::Clipboard::new().and_then(|mut cb| cb.get_text()).ok()
                }
            } else {
                crate::diag::event("ipc_policy_violation", &[("kind", "ClipboardReadWithoutGesture".into())]);
                None
            };
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::ClipboardText(text).to_bytes());
        }
        BrokerRequest::ClipboardWrite { text } => {
            const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;
            let ok = if text.len() > MAX_CLIPBOARD_BYTES {
                false
            } else {
                #[cfg(test)]
                {
                    let _ = text;
                    true
                }
                #[cfg(not(test))]
                {
                    arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)).is_ok()
                }
            };
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Bool(ok).to_bytes());
        }
        BrokerRequest::Dialog { origin, kind, message, default_value, can_suppress } => {
            std::thread::spawn(move || {
                // Enforce browser-verified origin from `site_lock` so a
                // compromised renderer cannot spoof another site's name in modal dialogs.
                let trusted_origin = ctx
                    .site_lock
                    .as_ref()
                    .map(|l| crate::security_ui::safe_display_host(&l.site))
                    .unwrap_or_else(|| crate::security_ui::safe_display_host(&origin));
                let safe_msg = crate::security_ui::sanitize_dialog_message(&message, 4096);
                let safe_default = crate::security_ui::sanitize_ui_line(&default_value, 1024);
                let (accepted, text, suppress) = match &ctx.dialog_handler {
                    Some(h) => h(trusted_origin, kind, safe_msg, safe_default, can_suppress),
                    None => (false, None, false),
                };
                let resp = BrokerResponse::DialogReply { accepted, text, suppress };
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
            });
        }
        BrokerRequest::FontRead { path } => {
            let bytes = broker_read_system_font(&path);
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::FontBytes(bytes).to_bytes());
        }
        BrokerRequest::OopifSpawn { url, width, height, scripts, name: _ } => {
            std::thread::spawn(move || {
                const MAX_OOPIFS: usize = 16;
                const MAX_OOPIF_DIM: u32 = 8192;
                let resp = (|| -> Result<u64, String> {
                    if width == 0 || height == 0 || width > MAX_OOPIF_DIM || height > MAX_OOPIF_DIM {
                        return Err("invalid OOPIF dimensions".into());
                    }
                    if ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).len() >= MAX_OOPIFS {
                        return Err("too many out-of-process iframes".into());
                    }
                    let parsed = Url::parse(&url).map_err(|e| format!("bad OOPIF URL: {e}"))?;
                    if !matches!(parsed.scheme(), "http" | "https") {
                        return Err(format!("disallowed OOPIF scheme: {}", parsed.scheme()));
                    }
                    let parent_origin = ctx.verified_origin();
                    let parent_url = ctx.verified_url();
                    let mut final_target = parsed.clone();
                    let initial_child_site = SiteKey::from_url(&parsed);
                    let initial_cross_site = match (&ctx.site_lock, &initial_child_site) {
                        (Some(p), Some(c)) => p != c,
                        _ => false,
                    };
                    // Broker-side X-Frame-Options & CSP frame-ancestors check BEFORE
                    // spawning a cross-site child renderer process.
                    if initial_cross_site
                        && let Some(ref ancestor_url) = parent_url
                    {
                        let mut opts = RequestOptions::default();
                        opts.navigation = false;
                        opts.destination = Destination::Frame;
                        opts.initiator = Some(ancestor_url.clone());
                        opts.referrer = Some(ancestor_url.clone());
                        opts.credentials = true;
                        opts.timeout = Some(Duration::from_secs(10));
                        let preflight = ctx
                            .client
                            .get_with(&parsed, &opts)
                            .map_err(|e| format!("OOPIF framing preflight failed: {e}"))?;
                        if !crate::csp::Csp::allows_framing(&preflight.headers, &preflight.url, ancestor_url) {
                            crate::diag::event(
                                "oopif_framing_blocked",
                                &[("url", preflight.url.to_string()), ("from", ancestor_url.to_string())],
                            );
                            return Err("framing blocked by X-Frame-Options or CSP frame-ancestors".into());
                        }
                        final_target = preflight.url;
                    }
                    let child_site = SiteKey::from_url(&final_target);
                    let is_cross_site = match (&ctx.site_lock, &child_site) {
                        (Some(p), Some(c)) => p != c,
                        _ => false,
                    };
                    let frame_id = ctx.next_oopif_id.fetch_add(1, Ordering::Relaxed);
                    let parent_tx = ctx.tx.clone();
                    let parent_on_event = Arc::clone(&ctx.on_event);
                    let surface_slot: Arc<OnceLock<Arc<Mutex<RemoteSurface>>>> = Arc::new(OnceLock::new());
                    let surface_slot_cb = Arc::clone(&surface_slot);

                    let child_host = RendererHost::spawn_locked_in_container(
                        ctx.client.clone(),
                        ctx.dialog_handler.clone(),
                        child_site,
                        ctx.container_id,
                        Arc::new(move |ev| match ev {
                            HostEvent::FrameReady { .. } => {
                                // NEVER send raw cross-site RGBA pixels back into
                                // the parent renderer's address space (prevents
                                // cross-site screen scraping / Gmail exfiltration).
                                if !is_cross_site
                                    && let Some(surf_arc) = surface_slot_cb.get()
                                    && let Some((w, h, rgba)) = surf_arc.lock().unwrap_or_else(|e| e.into_inner()).to_rgba_bytes()
                                {
                                    let msg = BrowserToRenderer::OopifPicture { frame_id, width: w, height: h, rgba };
                                    let _ = parent_tx.push(tags::BROWSER_TO_RENDERER, &msg.to_bytes());
                                }
                                // Notify the browser compositor to redraw with the
                                // updated child OOPIF surface composited directly on top.
                                (parent_on_event)(HostEvent::OopifFrameReady { frame_id });
                            }
                            HostEvent::NavigateRequest { url, .. } => {
                                let msg = BrowserToRenderer::OopifNavigateTop { frame_id, url: url.to_string() };
                                let _ = parent_tx.push(tags::BROWSER_TO_RENDERER, &msg.to_bytes());
                            }
                            _ => {}
                        }),
                    )?;
                    if let Some(child_orig) = crate::passwords::canonical_origin(&final_target) {
                        child_host.set_committed_origin(Some(child_orig));
                    }
                    let _ = surface_slot.set(Arc::clone(&child_host.surface));
                    let child_pid = child_host.pid();
                    let child_tx = child_host.tx.clone();
                    let child_arc = Arc::new(child_host);
                    ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).insert(
                        frame_id,
                        BrokerOopif { host: Some(Arc::clone(&child_arc)), tx: child_tx, cross_site: is_cross_site },
                    );
                    (ctx.on_event)(HostEvent::OopifSpawned { frame_id, pid: child_pid, url: final_target.to_string() });

                    let _ = child_arc.send(&BrowserToRenderer::Init {
                        width_px: width.max(1),
                        height_px: height.max(1),
                        scale: 1.0,
                        zoom: 1.0,
                        text_only_zoom: false,
                        scripts_enabled: scripts,
                        session_id: 1,
                    });
                    let _ = child_arc.send(&BrowserToRenderer::Navigate {
                        navigation_id: 1,
                        url: final_target.to_string(),
                        reload: false,
                        hard: false,
                        post: None,
                        initiator: parent_origin,
                    });
                    Ok(frame_id)
                })();
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::OopifSpawned(resp).to_bytes());
            });
        }
        BrokerRequest::OopifClose { frame_id } => {
            ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).remove(&frame_id);
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::OopifClick { frame_id, x, y } => {
            let entry = ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| (o.tx.clone(), o.cross_site));
            if let Some((child_tx, cross_site)) = entry {
                if cross_site {
                    crate::diag::event("ipc_policy_violation", &[("kind", "OopifCrossSiteClickBlocked".into()), ("frame_id", frame_id.to_string())]);
                } else {
                    let _ = child_tx.push(tags::BROWSER_TO_RENDERER, &BrowserToRenderer::Click { x_css: x, y_css: y, button: 0, modifiers: 0 }.to_bytes());
                }
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::OopifWheel { frame_id, dy } => {
            let entry = ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| (o.tx.clone(), o.cross_site));
            if let Some((child_tx, cross_site)) = entry {
                if cross_site {
                    crate::diag::event("ipc_policy_violation", &[("kind", "OopifCrossSiteWheelBlocked".into()), ("frame_id", frame_id.to_string())]);
                } else {
                    let _ = child_tx.push(tags::BROWSER_TO_RENDERER, &BrowserToRenderer::ScrollBy { dx: 0.0, dy, x_css: 0.0, y_css: 0.0, wheel: Some((0.0, dy)) }.to_bytes());
                }
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::OopifKey { frame_id, kind, text } => {
            let entry = ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| (o.tx.clone(), o.cross_site));
            if let Some((child_tx, cross_site)) = entry {
                if cross_site {
                    crate::diag::event("ipc_policy_violation", &[("kind", "OopifCrossSiteKeyBlocked".into()), ("frame_id", frame_id.to_string())]);
                } else {
                    let (key, txt) = match kind {
                        1 => ("Backspace".to_string(), None),
                        2 => ("Enter".to_string(), None),
                        _ => (text.clone(), Some(text)),
                    };
                    let _ = child_tx.push(tags::BROWSER_TO_RENDERER, &BrowserToRenderer::Key { down: true, key, code: String::new(), key_code: 0, repeat: false, text: txt, modifiers: 0 }.to_bytes());
                }
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::OopifResize { frame_id, width, height } => {
            const MAX_OOPIF_DIM: u32 = 8192;
            if let Some(child_tx) = ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| o.tx.clone()) {
                let _ = child_tx.push(
                    tags::BROWSER_TO_RENDERER,
                    &BrowserToRenderer::Resize {
                        width_px: width.clamp(1, MAX_OOPIF_DIM),
                        height_px: height.clamp(1, MAX_OOPIF_DIM),
                        scale: 1.0,
                        zoom: 1.0,
                        text_only_zoom: false,
                    }
                    .to_bytes(),
                );
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::OopifPostMessage { frame_id, json, buffers, source_name: _ } => {
            // The browser supplies the exact verified committed origin (falling
            // back to SiteKey::origin_string only when exact origin is unknown)
            // so a compromised parent renderer can never forge an origin.
            let verified_origin = ctx
                .verified_origin()
                .unwrap_or_else(|| "null".to_string());
            if let Some(child_tx) = ctx.oopifs.lock().unwrap_or_else(|e| e.into_inner()).get(&frame_id).map(|o| o.tx.clone()) {
                let _ = child_tx.push(
                    tags::BROWSER_TO_RENDERER,
                    &BrowserToRenderer::DeliverPostMessage { json, buffers, origin: verified_origin }.to_bytes(),
                );
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::MediaRpc(raw) => {
            std::thread::spawn(move || {
                let reply = crate::media_process::forward_media_rpc_for_renderer(ctx.renderer_id, &raw);
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::MediaReply(reply).to_bytes());
            });
        }
        BrokerRequest::AudioOpen { rate: _, channels: _ } => {
            const MAX_AUDIO_STREAMS_PER_RENDERER: usize = 16;
            std::thread::spawn(move || {
                let count = ctx.audio_streams.lock().unwrap_or_else(|e| e.into_inner()).len();
                if count >= MAX_AUDIO_STREAMS_PER_RENDERER {
                    let resp = BrokerResponse::AudioOpened(Err("too many audio streams".into()));
                    let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
                    return;
                }
                // Open the native host output at 48 kHz stereo: matches Linux
                // PulseAudio/PipeWire natively (zero browser-side resampling)
                // and keeps IPC bandwidth bounded even for 5.1/high-rate media.
                const BROKER_RATE: u32 = 48_000;
                const BROKER_CHANNELS: u16 = 2;
                let resp = match crate::audio::AudioOutput::open(BROKER_RATE, BROKER_CHANNELS) {
                    Ok(output) => {
                        if ctx.tx.is_closed() {
                            drop(output);
                            return;
                        }
                        let sink = output.sink();
                        let id = ctx.next_audio_id.fetch_add(1, Ordering::Relaxed);
                        ctx.audio_streams.lock().unwrap_or_else(|e| e.into_inner()).insert(
                            id,
                            BrokerAudioStream { output, sink, channels: usize::from(BROKER_CHANNELS) },
                        );
                        BrokerResponse::AudioOpened(Ok((id, BROKER_RATE, BROKER_CHANNELS)))
                    }
                    Err(err) => BrokerResponse::AudioOpened(Err(format!("{err}"))),
                };
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
            });
        }
        BrokerRequest::AudioWrite { stream_id, pcm_f32_le } => {
            const MAX_AUDIO_CHUNK_BYTES: usize = 131_072;
            let resp = if pcm_f32_le.len() > MAX_AUDIO_CHUNK_BYTES || pcm_f32_le.len() % 4 != 0 {
                BrokerResponse::AudioWritten(Err("invalid audio chunk size".into()))
            } else {
                let streams = ctx.audio_streams.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(st) = streams.get(&stream_id) {
                    if !pcm_f32_le.is_empty() {
                        let sample_count = pcm_f32_le.len() / 4;
                        let usable = sample_count - (sample_count % st.channels);
                        let mut samples = Vec::with_capacity(usable);
                        for chunk in pcm_f32_le[..usable * 4].chunks_exact(4) {
                            samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                        }
                        st.sink.push(&samples);
                    }
                    let queued = st.sink.queued_frames() as u64;
                    let heard = st.output.position_frames().max(0.0).floor() as u64;
                    BrokerResponse::AudioWritten(Ok((queued, heard)))
                } else {
                    BrokerResponse::AudioWritten(Err("unknown audio stream".into()))
                }
            };
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
        }
        BrokerRequest::AudioSetPlaying { stream_id, playing } => {
            if let Some(st) = ctx.audio_streams.lock().unwrap_or_else(|e| e.into_inner()).get(&stream_id) {
                if playing {
                    st.output.play();
                } else {
                    st.output.pause();
                }
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::AudioFlush { stream_id } => {
            if let Some(st) = ctx.audio_streams.lock().unwrap_or_else(|e| e.into_inner()).get(&stream_id) {
                st.output.flush(0.0);
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::AudioClose { stream_id } => {
            let removed = ctx.audio_streams.lock().unwrap_or_else(|e| e.into_inner()).remove(&stream_id);
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
            if let Some(st) = removed {
                // Dropping `AudioOutput` joins its backend thread; do it off
                // the broker loop so IPC stays responsive.
                std::thread::spawn(move || drop(st));
            }
        }
        // WebSockets: the browser process holds the connection with its own
        // client, so HSTS, TLS and its cookies apply as for a fetch.
        BrokerRequest::WsOpen { url, protocols, origin } => {
            std::thread::spawn(move || {
                let resp = BrokerResponse::WsOpened(broker_websocket_open(&ctx, &url, protocols, origin));
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &resp.to_bytes());
            });
        }
        BrokerRequest::WsSend { socket_id, binary, data } => {
            const MAX_WS_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
            let sent = if data.len() > MAX_WS_PAYLOAD_BYTES {
                false
            } else {
                let message = if binary {
                    crate::websocket::ToSocket::Binary(data)
                } else {
                    crate::websocket::ToSocket::Text(String::from_utf8_lossy(&data).into_owned())
                };
                broker_websocket(&ctx, socket_id).is_some_and(|ws| ws.to.lock().unwrap_or_else(|e| e.into_inner()).send(message).is_ok())
            };
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Bool(sent).to_bytes());
        }
        BrokerRequest::WsClose { socket_id, code, reason } => {
            let message = crate::websocket::ToSocket::Close(code, reason);
            let sent = broker_websocket(&ctx, socket_id).is_some_and(|ws| ws.to.lock().unwrap_or_else(|e| e.into_inner()).send(message).is_ok());
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Bool(sent).to_bytes());
        }
        BrokerRequest::WsPoll { socket_id, wait_ms } => {
            std::thread::spawn(move || {
                let events = broker_websocket_poll(&ctx, socket_id, Duration::from_millis(u64::from(wait_ms.min(5000))));
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::WsEvents(events).to_bytes());
            });
        }
        BrokerRequest::WsDrop { socket_id } => {
            ctx.websockets.lock().unwrap_or_else(|e| e.into_inner()).remove(&socket_id);
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::WebAuthnIsUvpaa => {
            std::thread::spawn(move || {
                let ok = crate::webauthn::is_uvpaa();
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Bool(ok).to_bytes());
            });
        }
        BrokerRequest::WebAuthnCreate(ipc_req) => {
            std::thread::spawn(move || {
                let resp = match ctx.verified_origin() {
                    None => Err(encode_webauthn_err(crate::webauthn::WebAuthnError::security(
                        "WebAuthn requires a browser-verified document origin",
                    ))),
                    Some(origin) => {
                        let req = crate::webauthn::MakeCredentialRequest {
                            origin: origin.clone(),
                            rp_id: ipc_req.rp_id,
                            rp_name: ipc_req.rp_name,
                            user_id: ipc_req.user_id,
                            user_name: ipc_req.user_name,
                            user_display_name: ipc_req.user_display_name,
                            challenge: ipc_req.challenge,
                            pub_key_cred_params: ipc_req.pub_key_cred_params,
                            exclude_credentials: ipc_req
                                .exclude_credentials
                                .into_iter()
                                .map(|c| crate::webauthn::CredentialDescriptor { id: c.id, transports: c.transports })
                                .collect(),
                            timeout_ms: ipc_req.timeout_ms,
                            user_verification: decode_webauthn_uv(ipc_req.user_verification),
                            resident_key: decode_webauthn_rk(ipc_req.resident_key),
                            attestation: decode_webauthn_att(ipc_req.attestation),
                            cross_origin: ipc_req.cross_origin,
                        };
                        let hwnd = crate::webauthn::parent_window_hwnd();
                        match crate::webauthn::make_credential(hwnd, &req) {
                            Ok(res) => {
                                crate::diag::event("webauthn_create", &[("origin", origin), ("status", "ok".into())]);
                                Ok(IpcWebAuthnMakeResponse {
                                    credential_id: res.credential_id,
                                    client_data_json: res.client_data_json,
                                    attestation_object: res.attestation_object,
                                    transports: res.transports,
                                })
                            }
                            Err(e) => {
                                crate::diag::event("webauthn_create", &[("origin", origin), ("status", e.dom_name().into())]);
                                Err(encode_webauthn_err(e))
                            }
                        }
                    }
                };
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::WebAuthnCreated(resp).to_bytes());
            });
        }
        BrokerRequest::WebAuthnGet(ipc_req) => {
            std::thread::spawn(move || {
                let resp = match ctx.verified_origin() {
                    None => Err(encode_webauthn_err(crate::webauthn::WebAuthnError::security(
                        "WebAuthn requires a browser-verified document origin",
                    ))),
                    Some(origin) => {
                        let req = crate::webauthn::GetAssertionRequest {
                            origin: origin.clone(),
                            rp_id: ipc_req.rp_id,
                            challenge: ipc_req.challenge,
                            allow_credentials: ipc_req
                                .allow_credentials
                                .into_iter()
                                .map(|c| crate::webauthn::CredentialDescriptor { id: c.id, transports: c.transports })
                                .collect(),
                            timeout_ms: ipc_req.timeout_ms,
                            user_verification: decode_webauthn_uv(ipc_req.user_verification),
                            cross_origin: ipc_req.cross_origin,
                        };
                        let hwnd = crate::webauthn::parent_window_hwnd();
                        match crate::webauthn::get_assertion(hwnd, &req) {
                            Ok(res) => {
                                crate::diag::event("webauthn_get", &[("origin", origin), ("status", "ok".into())]);
                                Ok(IpcWebAuthnGetResponse {
                                    credential_id: res.credential_id,
                                    client_data_json: res.client_data_json,
                                    authenticator_data: res.authenticator_data,
                                    signature: res.signature,
                                    user_handle: res.user_handle,
                                })
                            }
                            Err(e) => {
                                crate::diag::event("webauthn_get", &[("origin", origin), ("status", e.dom_name().into())]);
                                Err(encode_webauthn_err(e))
                            }
                        }
                    }
                };
                let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::WebAuthnAssertion(resp).to_bytes());
            });
        }
        BrokerRequest::BroadcastPost { channel, json, buffers } => {
            ctx.cross_tab.broadcast_post(ctx.window_id, &channel, &json, &buffers);
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::WindowOpen { url, target, noopener, noreferrer } => {
            let resp = (|| -> Result<u64, String> {
                let parsed = if url.is_empty() || url.eq_ignore_ascii_case("about:blank") {
                    Url::parse("about:blank").map_err(|e| e.to_string())?
                } else {
                    let u = Url::parse(&url).map_err(|e| format!("bad window.open URL: {e}"))?;
                    if !matches!(u.scheme(), "http" | "https") {
                        crate::diag::event(
                            "ipc_policy_violation",
                            &[("kind", "WindowOpenSchemeBlocked".into()), ("to", crate::diag::redact_log_url(&url))],
                        );
                        return Err(format!("disallowed window.open scheme: {}", u.scheme()));
                    }
                    u
                };
                let isolated = noopener || noreferrer;
                let popup_id = if isolated {
                    0
                } else {
                    let id = ctx.cross_tab.allocate_window_id();
                    ctx.cross_tab.link_opener_popup(ctx.window_id, id);
                    id
                };
                (ctx.on_event)(HostEvent::WindowOpenRequest {
                    window_id: popup_id,
                    opener_window_id: if isolated { 0 } else { ctx.window_id },
                    url: parsed,
                    target,
                    noopener: isolated,
                    noreferrer,
                });
                Ok(popup_id)
            })();
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::WindowOpened(resp).to_bytes());
        }
        BrokerRequest::WindowPostMessage { target_window_id, target_origin, json, buffers } => {
            ctx.cross_tab
                .window_post_message(ctx.window_id, target_window_id, &target_origin, &json, &buffers);
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::WindowClose { window_id } => {
            if window_id == 0 {
                (ctx.on_event)(HostEvent::WindowCloseRequest { window_id: ctx.window_id });
            } else if ctx.cross_tab.is_linked(ctx.window_id, window_id) {
                (ctx.on_event)(HostEvent::WindowCloseRequest { window_id });
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
        BrokerRequest::WindowFocus { window_id } => {
            if window_id > 0 && ctx.cross_tab.is_linked(ctx.window_id, window_id) {
                (ctx.on_event)(HostEvent::WindowFocusRequest { window_id });
            }
            let _ = ctx.tx.reply(req_id, tags::BROKER_RPC, &BrokerResponse::Ok.to_bytes());
        }
    }
}

/// Strictly validated browser-side system font reader: only reads regular font
/// files (<= 32 MiB) whose canonical path resides inside one of the OS system
/// font directories, refusing path traversal or arbitrary host files.
fn broker_read_system_font(raw_path: &str) -> Option<Vec<u8>> {
    const MAX_FONT_BYTES: u64 = 32 * 1024 * 1024;
    let p = std::path::Path::new(raw_path);
    let ext = p.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "ttf" | "otf" | "ttc" | "otc" | "woff" | "woff2") {
        return None;
    }
    let canon = std::fs::canonicalize(p).ok()?;
    let allowed = slop_gfx::system_font_dirs()
        .into_iter()
        .filter_map(|d| std::fs::canonicalize(d).ok())
        .any(|dir| canon.starts_with(&dir));
    if !allowed {
        return None;
    }
    let meta = std::fs::metadata(&canon).ok()?;
    if !meta.is_file() || meta.len() > MAX_FONT_BYTES {
        return None;
    }
    std::fs::read(&canon).ok()
}

/// Render a page via an actual out-of-process, site-locked renderer child and
/// return its painted RGBA pixel canvas (`--screenshot --multiprocess` & tests).
pub fn render_url_out_of_process(client: Arc<Client>, url: &Url, width: u32, height: u32, scripts: bool) -> Result<(u32, Canvas), String> {
    let (ev_tx, ev_rx) = mpsc::channel();
    let site_lock = SiteKey::from_url(url);
    let host = RendererHost::spawn_locked(
        client,
        None,
        site_lock,
        Arc::new(move |ev| {
            let _ = ev_tx.send(ev);
        }),
    )?;
    let child_pid = host.pid();
    host.send(&BrowserToRenderer::Init {
        width_px: width,
        height_px: height,
        scale: 1.0,
        zoom: 1.0,
        text_only_zoom: false,
        scripts_enabled: scripts,
        session_id: 1,
    })
    .map_err(|e| e.to_string())?;
    host.send(&BrowserToRenderer::Navigate {
        navigation_id: 1,
        url: url.to_string(),
        reload: false,
        hard: false,
        post: None,
        initiator: None,
    })
    .map_err(|e| e.to_string())?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut loaded_at: Option<Instant> = None;
    let mut got_frame = false;
    while Instant::now() < deadline {
        let rem = if let Some(t) = loaded_at {
            // Give image/font/background waves a settle window after
            // LoadFinished so screenshots include deferred <img> elements:
            // up to 8 s, ending once no frame has come for 1 s (image waves
            // fetched from the network often arrive more than 250 ms apart).
            let max_extra = t + Duration::from_secs(8);
            let until = deadline.min(max_extra);
            if Instant::now() >= until {
                break;
            }
            until.saturating_duration_since(Instant::now()).min(Duration::from_millis(1000))
        } else {
            deadline.saturating_duration_since(Instant::now())
        };
        let ev = ev_rx.recv_timeout(rem);
        if std::env::var_os("SLOP_DEBUG_SHOT").is_some()
            && let Ok(e) = &ev
        {
            let name = format!("{e:?}");
            eprintln!("[shot] {:>6} ms {}", (Instant::now() + Duration::from_secs(30) - deadline).as_millis(), name.chars().take(90).collect::<String>());
        }
        match ev {
            Ok(HostEvent::FrameReady { navigation_id: 1, .. }) => {
                got_frame = true;
            }
            Ok(HostEvent::LoadFinished { navigation_id: 1, ok, error, .. }) => {
                if !ok {
                    return Err(error.unwrap_or_else(|| "load failed".into()));
                }
                loaded_at = Some(Instant::now());
            }
            Ok(HostEvent::Crashed { reason, .. }) => return Err(reason),
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) if loaded_at.is_some() && got_frame => break,
            Err(_) => return Err("timed out waiting for renderer process".into()),
        }
    }
    let mut canvas = Canvas::new(width as usize, height as usize);
    let blitted = host.surface.lock().unwrap_or_else(|e| e.into_inner()).blit_to_canvas(&mut canvas, 0);
    if !blitted {
        return Err("renderer produced no framebuffer".into());
    }
    Ok((child_pid, canvas))
}

/// Run a live out-of-process renderer for `seconds` after initial load to
/// measure real multiprocess FPS, layout/paint/script timings (`SLOP_PERF=1`),
/// and interactive click / JS-eval probes (`SLOP_WATCH_CLICKS`, `SLOP_WATCH_EVAL`).
pub fn watch_out_of_process(client: Arc<Client>, url: &Url, seconds: u64, width: u32, height: u32) -> Result<i32, String> {
    let (ev_tx, ev_rx) = mpsc::channel::<HostEvent>();
    let site_lock = SiteKey::from_url(url);
    let t0 = Instant::now();
    let host = RendererHost::spawn_locked(
        client,
        None,
        site_lock,
        Arc::new(move |ev| {
            let _ = ev_tx.send(ev);
        }),
    )?;
    eprintln!("[watch-mp] spawned renderer PID {}", host.pid());
    host.send(&BrowserToRenderer::Init {
        width_px: width,
        height_px: height,
        scale: 1.0,
        zoom: 1.0,
        text_only_zoom: false,
        scripts_enabled: true,
        session_id: 1,
    })
    .map_err(|e| e.to_string())?;
    host.send(&BrowserToRenderer::Navigate {
        navigation_id: 1,
        url: url.to_string(),
        reload: false,
        hard: false,
        post: None,
        initiator: None,
    })
    .map_err(|e| e.to_string())?;

    let mut clicks: Vec<(f64, f32, f32)> = std::env::var("SLOP_WATCH_CLICKS")
        .unwrap_or_default()
        .split(';')
        .filter_map(|entry| {
            let mut it = entry.split(',').map(|s| s.trim().parse::<f32>().ok());
            Some((f64::from(it.next()??), it.next()??, it.next()??))
        })
        .collect();
    let probe = std::env::var("SLOP_WATCH_EVAL").ok();

    let mut loaded_at: Option<Instant> = None;
    let mut next_report = Instant::now() + Duration::from_secs(1);
    let mut frames_sec = 0u32;
    let mut blit_ms_sec = 0.0f64;
    let mut canvas = Canvas::new(width as usize, height as usize);
    let mut sec_idx = 0u32;

    loop {
        if let Some(la) = loaded_at
            && la.elapsed() >= Duration::from_secs(seconds)
        {
            break;
        }
        if loaded_at.is_none() && t0.elapsed() > Duration::from_secs(30) {
            return Err("timed out waiting for load".into());
        }
        let wait = next_report.saturating_duration_since(Instant::now()).min(Duration::from_millis(50));
        match ev_rx.recv_timeout(wait) {
            Ok(HostEvent::LoadFinished { navigation_id: 1, ok, error, .. }) => {
                if !ok {
                    return Err(error.unwrap_or_else(|| "load failed".into()));
                }
                eprintln!("[watch-mp] loaded in {:.2}s", t0.elapsed().as_secs_f64());
                loaded_at = Some(Instant::now());
            }
            Ok(HostEvent::FrameReady { navigation_id: 1, .. }) => {
                let tb = Instant::now();
                let _ = host.surface.lock().unwrap_or_else(|e| e.into_inner()).blit_to_canvas(&mut canvas, 0);
                blit_ms_sec += tb.elapsed().as_secs_f64() * 1000.0;
                frames_sec += 1;
            }
            Ok(HostEvent::Console { lines, .. }) => {
                for l in lines {
                    eprintln!("[watch-mp:console] {l}");
                }
            }
            Ok(HostEvent::Crashed { reason, .. }) => return Err(reason),
            Ok(_) | Err(_) => {}
        }
        if let Some(la) = loaded_at {
            let elapsed = la.elapsed().as_secs_f64();
            let mut remaining = Vec::new();
            for (at, x, y) in clicks.drain(..) {
                if elapsed >= at {
                    eprintln!("[watch-mp] sending hover+click at ({x:.1}, {y:.1}) @ t={elapsed:.2}s");
                    let _ = host.send(&BrowserToRenderer::MouseMove { x_css: x, y_css: y, buttons: 0 });
                    let _ = host.send(&BrowserToRenderer::MouseDown { x_css: x, y_css: y, button: 0, buttons: 1, modifiers: 0 });
                    let _ = host.send(&BrowserToRenderer::MouseUp { x_css: x, y_css: y, button: 0, buttons: 0, modifiers: 0 });
                    let _ = host.send(&BrowserToRenderer::Click { x_css: x, y_css: y, button: 0, modifiers: 0 });
                } else {
                    remaining.push((at, x, y));
                }
            }
            clicks = remaining;
        }
        if Instant::now() >= next_report {
            next_report += Duration::from_secs(1);
            sec_idx += 1;
            eprintln!("[perf:browser] frames={frames_sec}/s blit={blit_ms_sec:.1}ms");
            frames_sec = 0;
            blit_ms_sec = 0.0;
            if loaded_at.is_some()
                && sec_idx % 2 == 0
                && let Some(code) = &probe
            {
                let _ = host.send(&BrowserToRenderer::Eval { code: code.clone() });
            }
        }
    }
    let _ = host.send(&BrowserToRenderer::Shutdown);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newly_visible_or_moved_video_requires_a_layer_before_presentation() {
        let mut video = VideoOverlayState::default();
        let mut scaled = view::ScaledImages::default();
        let full = [428.0, 136.0, 316.0, 178.0];
        assert!(!video.needs_layer_update(&scaled));
        scaled.holes.push((42, (428, 136, 316, 178), full));
        assert!(video.needs_layer_update(&scaled));
        video.shown.insert(42, full);
        scaled.holes[0].1 = (430, 140, 50, 20); // only the damage clip changed
        assert!(!video.needs_layer_update(&scaled));
        scaled.holes[0].2[0] = 760.0;
        assert!(video.needs_layer_update(&scaled));
    }

    #[test]
    fn gpu_video_overlay_scroll_blit_shifts_clips_and_guards_edge_growth() {
        let mut video = VideoOverlayState { enabled: true, ..Default::default() };
        let mut scaled = view::ScaledImages::default();
        let dom = slop_html::parse("<!doctype html><div style='height:2000px'></div>");
        let env = MediaEnv { width: 1100.0, height: 726.0, device_pixel_ratio: 1.0 };
        let styles = slop_style::style_document(&dom, &[], &env);
        let mut fonts = slop_gfx::FontLibrary::new();
        let layout = slop_layout::layout(&dom, &styles, &mut fonts, 1100.0);
        let images: HashMap<NodeId, view::Picture> = HashMap::new();
        let full = [24.0, 80.0, 640.0, 360.0];
        let rect = (24, 80, 640, 360);
        video.shown.insert(42, full);
        video.layers.push((42, rect, full));
        scaled.punch.insert(42);

        // Scroll down 120px: video shifts to y=-40..320, clipped to y=0..320 (h=320).
        let shifted = video
            .plan_scroll_blit_layers(&layout, &mut scaled, &images, 1, 120, 0.0, 120.0, 1.0, 1100, 726)
            .expect("normal scroll-down with GPU video must allow scroll-blit")
            .expect("active GPU video must emit shifted layers");
        assert_eq!(shifted, vec![(42, (24, 0, 640, 320), [24.0, -40.0, 640.0, 360.0])]);

        // Scroll down 500px: video exits top of viewport -> empty layer list, still scroll-blits.
        let exited = video
            .plan_scroll_blit_layers(&layout, &mut scaled, &images, 1, 500, 0.0, 500.0, 1.0, 1100, 726)
            .expect("exiting top of viewport must allow scroll-blit")
            .expect("exiting video must emit empty layer list");
        assert!(exited.is_empty());

        // Once clipped at y=0, scrolling UP must fall back to full paint so ancestor clips are exact.
        video.layers[0] = (42, (24, 0, 640, 320), [24.0, -40.0, 640.0, 360.0]);
        assert!(
            video
                .plan_scroll_blit_layers(&layout, &mut scaled, &images, 1, -40, 120.0, 80.0, 1.0, 1100, 726)
                .is_none()
        );
    }

    /// Two ends of one IPC channel in this process.
    fn transport_pair() -> (Transport, Transport) {
        #[cfg(unix)]
        {
            Transport::pair().expect("transport pair")
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::IntoRawHandle;
            let (parent, [child_writes, child_reads]) = Transport::anonymous_for_child().expect("pipes");
            // SAFETY: both handles are fresh pipe ends this process owns.
            let child = unsafe { Transport::from_inherited_handles(child_writes.into_raw_handle() as usize, child_reads.into_raw_handle() as usize) };
            (child, parent)
        }
    }

    /// A WebSocket server on 127.0.0.1 that echoes each frame and answers a
    /// close; it says on `closes` the code of each close frame it gets.
    fn websocket_echo_server(closes: mpsc::Sender<u16>) -> u16 {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { return };
                let closes = closes.clone();
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if s.read_exact(&mut byte).is_err() {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8(head).unwrap();
                    let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap().trim().to_string();
                    let digest = slop_net::sha::sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
                    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
                    let mut accept = String::new();
                    for c in digest.chunks(3) {
                        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
                        for i in 0..4 {
                            accept.push(if i <= c.len() { alphabet[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
                        }
                    }
                    let _ = write!(s, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: chat\r\n\r\n");
                    loop {
                        let mut h = [0u8; 2];
                        if s.read_exact(&mut h).is_err() {
                            return;
                        }
                        let len = usize::from(h[1] & 0x7F);
                        let mut mask = [0u8; 4];
                        let mut payload = vec![0u8; len];
                        if s.read_exact(&mut mask).is_err() || s.read_exact(&mut payload).is_err() {
                            return;
                        }
                        payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
                        let mut out = vec![h[0], len as u8];
                        out.extend_from_slice(&payload);
                        let _ = s.write_all(&out);
                        if h[0] & 0x0F == 8 {
                            let _ = closes.send(payload.get(..2).map_or(1005, |c| u16::from_be_bytes([c[0], c[1]])));
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    /// A renderer's WebSocket goes through the broker: the browser process
    /// opens it with its own client, messages cross both ways, a close is
    /// a clean close, an origin outside the renderer's site lock is
    /// refused, and the renderer's sockets close when it goes.
    #[test]
    fn brokered_websockets_echo_close_and_respect_the_site_lock() {
        let (a_transport, b_transport) = transport_pair();
        let (renderer_tx, _renderer_rx) = start_channel(a_transport, "fake-renderer-ws").unwrap();
        let (broker_tx, broker_rx) = start_channel(b_transport, "test-broker-ws").unwrap();
        let page = Url::parse("http://127.0.0.1:41001/").unwrap();
        let websockets: Arc<Mutex<HashMap<u64, Arc<BrokerWebSocket>>>> = Arc::default();
        let cross_tab = CrossTabBroker::new();
        let window_id = cross_tab.allocate_window_id();
        let ctx = Arc::new(BrokerContext {
            pending_document: Arc::default(),
            renderer_id: NEXT_BROKER_RENDERER_ID.fetch_add(1, Ordering::Relaxed),
            window_id,
            cross_tab,
            tx: broker_tx,
            client: Arc::new(Client::new()),
            site_lock: SiteKey::from_url(&page),
            container_id: crate::containers::ContainerId::Default,
            committed_origin: Arc::new(Mutex::new(None)),
            last_paste_gesture: Arc::new(Mutex::new(None)),
            in_flight_fetches: Arc::new(AtomicUsize::new(0)),
            streams: Arc::default(),
            next_stream_id: Arc::new(AtomicU64::new(1)),
            audio_streams: Arc::default(),
            next_audio_id: Arc::new(AtomicU64::new(1)),
            websockets: Arc::clone(&websockets),
            next_websocket_id: Arc::new(AtomicU64::new(1)),
            dialog_handler: None,
            oopifs: Arc::default(),
            next_oopif_id: Arc::new(AtomicU64::new(1)),
            on_event: Arc::new(|_| {}),
        });
        std::thread::spawn(move || {
            while let Ok(msg) = broker_rx.recv() {
                if let Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload } = msg
                    && let Ok(req) = BrokerRequest::from_bytes(&payload)
                {
                    handle_broker_rpc(req_id, req, Arc::clone(&ctx));
                }
            }
        });

        let (closes_tx, closes) = mpsc::channel();
        let port = websocket_echo_server(closes_tx);
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/echo")).unwrap();
        let client = Client::with_broker(Arc::new(IpcNetworkBroker::new(renderer_tx)));
        let next = |ws: &mut WebSocket| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(Instant::now() < deadline, "nothing arrived");
                if let Some(m) = ws.poll().unwrap() {
                    return m;
                }
            }
        };

        let mut ws = client.websocket(&url, &["chat".to_string()], "http://127.0.0.1:41001").unwrap();
        assert_eq!(ws.protocol, "chat");
        ws.send_text("hej").unwrap();
        assert_eq!(next(&mut ws), WebSocketMessage::Text("hej".into()));
        ws.send_binary(&[1, 2, 3]).unwrap();
        assert_eq!(next(&mut ws), WebSocketMessage::Binary(vec![1, 2, 3]));
        ws.close(Some(1000), "bye").unwrap();
        assert_eq!(next(&mut ws), WebSocketMessage::Close(Some(1000), "bye".into()));
        assert_eq!(closes.recv_timeout(Duration::from_secs(5)), Ok(1000));
        drop(ws);

        // Another site's origin is not this renderer's to claim.
        assert!(matches!(client.websocket(&url, &[], "http://127.0.0.1:41002"), Err(NetError::Blocked)));

        // The renderer goes: its sockets close, going away (1001).
        let _ws = client.websocket(&url, &["chat".to_string()], "http://127.0.0.1:41001").unwrap();
        assert_eq!(websockets.lock().unwrap().len(), 1);
        websockets.lock().unwrap().clear();
        assert_eq!(closes.recv_timeout(Duration::from_secs(5)), Ok(1001));
    }

    #[test]
    fn broker_rejects_file_and_about_schemes_from_renderer() {
        let req = IpcNetRequest {
            method: "GET".into(),
            url: "file:///etc/passwd".into(),
            headers: Vec::new(),
            body: None,
            cache_mode: 0,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: false,
            timeout_ms: None,
            priority: 1,
            initiator: None,
            navigation: false,
            destination: 7,
        };
        assert!(matches!(from_ipc_request(req), Err(IpcNetError::UnsupportedScheme(s)) if s == "file"));

        let about_req = IpcNetRequest {
            method: "GET".into(),
            url: "about:settings".into(),
            headers: Vec::new(),
            body: None,
            cache_mode: 0,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: false,
            timeout_ms: None,
            priority: 1,
            initiator: None,
            navigation: false,
            destination: 7,
        };
        assert!(matches!(from_ipc_request(about_req), Err(IpcNetError::UnsupportedScheme(s)) if s == "about"));
    }

    #[test]
    fn font_broker_rejects_non_font_and_traversal_paths() {
        assert!(broker_read_system_font("/etc/passwd").is_none());
        assert!(broker_read_system_font("/usr/share/fonts/../../etc/passwd").is_none());
        assert!(broker_read_system_font("/tmp/evil.ttf").is_none());
    }

    #[test]
    fn site_key_groups_same_site_and_separates_cross_site_and_local_ports() {
        let a = Url::parse("https://a.example.co.uk/page").unwrap();
        let b = Url::parse("https://b.example.co.uk/other").unwrap();
        let http_a = Url::parse("http://a.example.co.uk/page").unwrap();
        let bank = Url::parse("https://bank.se/login").unwrap();
        assert_eq!(SiteKey::from_url(&a), SiteKey::from_url(&b));
        assert_ne!(SiteKey::from_url(&a), SiteKey::from_url(&http_a));
        assert_ne!(SiteKey::from_url(&a), SiteKey::from_url(&bank));
        assert!(!is_cross_site(&a, &b));
        assert!(is_cross_site(&a, &bank));

        let l1 = Url::parse("http://127.0.0.1:8001/").unwrap();
        let l2 = Url::parse("http://127.0.0.1:8002/").unwrap();
        assert_ne!(SiteKey::from_url(&l1), SiteKey::from_url(&l2));
        assert!(is_cross_site(&l1, &l2));
    }

    #[test]
    fn orb_blocks_sensitive_cross_site_responses_and_allows_media_and_cors() {
        let lock = SiteKey::from_url(&Url::parse("https://evil.example/").unwrap()).unwrap();
        let bank_url = Url::parse("https://bank.se/api/account").unwrap();

        let mut json_h = Headers::new();
        json_h.push("Content-Type", "application/json; charset=utf-8");
        assert!(orb_should_block(&lock, &bank_url, &json_h, br#"{"balance":1000}"#));

        let mut html_h = Headers::new();
        html_h.push("Content-Type", "text/html");
        assert!(orb_should_block(&lock, &bank_url, &html_h, b"<!doctype html><html>"));

        let mut plain_nosniff = Headers::new();
        plain_nosniff.push("Content-Type", "text/plain");
        plain_nosniff.push("X-Content-Type-Options", "nosniff");
        assert!(orb_should_block(&lock, &bank_url, &plain_nosniff, b"secret token"));

        let mut plain_json = Headers::new();
        plain_json.push("Content-Type", "text/plain");
        assert!(orb_should_block(&lock, &bank_url, &plain_json, br#"  {"token":"abc"}"#));

        let mut corp_img = Headers::new();
        corp_img.push("Content-Type", "image/png");
        corp_img.push("Cross-Origin-Resource-Policy", "same-origin");
        assert!(orb_should_block(&lock, &bank_url, &corp_img, b"\x89PNG"));

        let mut img_h = Headers::new();
        img_h.push("Content-Type", "image/png");
        assert!(!orb_should_block(&lock, &bank_url, &img_h, b"\x89PNG"));

        let mut cors_json = Headers::new();
        cors_json.push("Content-Type", "application/json");
        cors_json.push("Access-Control-Allow-Origin", "*");
        assert!(!orb_should_block(&lock, &bank_url, &cors_json, br#"{"ok":true}"#));

        let same_site_url = Url::parse("https://api.evil.example/data").unwrap();
        assert!(!orb_should_block(&lock, &same_site_url, &json_h, br#"{"ok":true}"#));
    }

    #[test]
    #[cfg(unix)] // Transport::pair is a Unix socket pair.
    fn compromised_renderer_rpc_cannot_read_cross_site_cookies_or_storage() {
        let (a_transport, b_transport) = Transport::pair().expect("transport pair");
        let (renderer_tx, _renderer_rx) = start_channel(a_transport, "fake-renderer").unwrap();
        let (broker_tx, broker_rx) = start_channel(b_transport, "test-broker").unwrap();

        let client = Arc::new(Client::new());
        let site_a = Url::parse("http://127.0.0.1:41001/").unwrap();
        let site_b = Url::parse("http://127.0.0.1:41002/").unwrap();
        client.set_cookie(&site_a, "a_sess=ok");
        client.set_cookie(&site_b, "bank_sess=TOP_SECRET");
        script::broker_local_storage_set("http://127.0.0.1:41001", "k", "allowed");
        script::broker_local_storage_set("http://127.0.0.1:41002", "secret", "BANK_PIN_9999");

        let cross_tab = CrossTabBroker::new();
        let window_id = cross_tab.allocate_window_id();
        let ctx = Arc::new(BrokerContext {
            pending_document: Arc::default(),
            renderer_id: NEXT_BROKER_RENDERER_ID.fetch_add(1, Ordering::Relaxed),
            window_id,
            cross_tab,
            tx: broker_tx,
            client: Arc::clone(&client),
            site_lock: SiteKey::from_url(&site_a),
            container_id: crate::containers::ContainerId::Default,
            committed_origin: Arc::new(Mutex::new(None)),
            last_paste_gesture: Arc::new(Mutex::new(None)),
            in_flight_fetches: Arc::new(AtomicUsize::new(0)),
            streams: Arc::default(),
            next_stream_id: Arc::new(AtomicU64::new(1)),
            audio_streams: Arc::default(),
            next_audio_id: Arc::new(AtomicU64::new(1)),
            websockets: Arc::default(),
            next_websocket_id: Arc::new(AtomicU64::new(1)),
            dialog_handler: None,
            oopifs: Arc::default(),
            next_oopif_id: Arc::new(AtomicU64::new(1)),
            on_event: Arc::new(|_| {}),
        });
        let broker_thread = std::thread::spawn(move || {
            while let Ok(msg) = broker_rx.recv() {
                if let Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload } = msg
                    && let Ok(req) = BrokerRequest::from_bytes(&payload)
                {
                    handle_broker_rpc(req_id, req, Arc::clone(&ctx));
                }
            }
        });

        let call = |req: &BrokerRequest| -> BrokerResponse {
            let raw = renderer_tx.call(tags::BROKER_RPC, &req.to_bytes()).unwrap();
            BrokerResponse::from_bytes(&raw).unwrap()
        };

        // Same-site cookies and localStorage succeed.
        match call(&BrokerRequest::CookieGet { url: site_a.to_string() }) {
            BrokerResponse::CookieValue(v) => assert!(v.contains("a_sess=ok"), "got: {v}"),
            other => panic!("unexpected: {other:?}"),
        }
        match call(&BrokerRequest::LocalStorageGetAll { origin: "http://127.0.0.1:41001".into() }) {
            BrokerResponse::LocalStorageEntries(v) => assert!(v.iter().any(|(k, val)| k == "k" && val == "allowed")),
            other => panic!("unexpected: {other:?}"),
        }

        // Cross-site cookies, localStorage, and cross-site navigation are BLOCKED.
        match call(&BrokerRequest::CookieGet { url: site_b.to_string() }) {
            BrokerResponse::CookieValue(v) => assert!(v.is_empty(), "cross-site cookie leaked: {v}"),
            other => panic!("unexpected: {other:?}"),
        }
        let _ = call(&BrokerRequest::CookieSet { url: site_b.to_string(), header: "evil=1".into() });
        assert!(!client.cookies_for(&site_b).contains("evil=1"));

        match call(&BrokerRequest::LocalStorageGetAll { origin: "http://127.0.0.1:41002".into() }) {
            BrokerResponse::LocalStorageEntries(v) => assert!(v.is_empty(), "cross-site localStorage leaked: {v:?}"),
            other => panic!("unexpected: {other:?}"),
        }
        let _ = call(&BrokerRequest::LocalStorageSet {
            origin: "http://127.0.0.1:41002".into(),
            key: "pwn".into(),
            value: "1".into(),
        });
        assert!(!script::broker_local_storage_get_all("http://127.0.0.1:41002").iter().any(|(k, _)| k == "pwn"));

        let nav_req = IpcNetRequest {
            method: "GET".into(),
            url: site_b.to_string(),
            headers: Vec::new(),
            body: None,
            cache_mode: 0,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: true,
            timeout_ms: None,
            priority: 0,
            initiator: None,
            navigation: true,
            destination: 1,
        };
        assert!(matches!(call(&BrokerRequest::NetFetch(nav_req)), BrokerResponse::NetFetch(Err(IpcNetError::Blocked))));

        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    #[cfg(unix)] // Transport::pair is a Unix socket pair.
    fn net_stream_close_does_not_deadlock_while_read_is_blocked() {
        let (a_transport, b_transport) = Transport::pair().expect("transport pair");
        let (renderer_tx, _renderer_rx) = start_channel(a_transport, "fake-renderer-stream").unwrap();
        let (broker_tx, broker_rx) = start_channel(b_transport, "test-broker-stream").unwrap();

        let (read_entered_tx, read_entered_rx) = mpsc::channel::<()>();
        let (unblock_tx, unblock_rx) = mpsc::channel::<()>();
        let unblock_tx = Arc::new(Mutex::new(Some(unblock_tx)));
        let shutdown_tx = Arc::clone(&unblock_tx);

        struct BlockingReader {
            entered: Option<mpsc::Sender<()>>,
            unblock: mpsc::Receiver<()>,
        }
        impl Read for BlockingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                if let Some(tx) = self.entered.take() {
                    let _ = tx.send(());
                }
                let _ = self.unblock.recv();
                Ok(0)
            }
        }

        let sr = StreamingResponse::from_reader(
            Url::parse("https://video.example/chunk").unwrap(),
            200,
            "OK".into(),
            Headers::new(),
            Box::new(BlockingReader { entered: Some(read_entered_tx), unblock: unblock_rx }),
            Some(Arc::new(move || {
                if let Some(tx) = shutdown_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            })),
        );
        let shutdown = sr.shutdown_handle();
        let streams: Arc<Mutex<HashMap<u64, BrokerNetStream>>> = Arc::default();
        streams.lock().unwrap().insert(
            42,
            BrokerNetStream {
                stream: Arc::new(Mutex::new(sr)),
                prefix: Arc::new(Mutex::new(VecDeque::new())),
                shutdown,
            },
        );

        let cross_tab = CrossTabBroker::new();
        let window_id = cross_tab.allocate_window_id();
        let ctx = Arc::new(BrokerContext {
            pending_document: Arc::default(),
            renderer_id: NEXT_BROKER_RENDERER_ID.fetch_add(1, Ordering::Relaxed),
            window_id,
            cross_tab,
            tx: broker_tx,
            client: Arc::new(Client::new()),
            site_lock: None,
            container_id: crate::containers::ContainerId::Default,
            committed_origin: Arc::new(Mutex::new(None)),
            last_paste_gesture: Arc::new(Mutex::new(None)),
            in_flight_fetches: Arc::new(AtomicUsize::new(0)),
            streams,
            next_stream_id: Arc::new(AtomicU64::new(1)),
            audio_streams: Arc::default(),
            next_audio_id: Arc::new(AtomicU64::new(1)),
            websockets: Arc::default(),
            next_websocket_id: Arc::new(AtomicU64::new(1)),
            dialog_handler: None,
            oopifs: Arc::default(),
            next_oopif_id: Arc::new(AtomicU64::new(1)),
            on_event: Arc::new(|_| {}),
        });
        let broker_thread = std::thread::spawn(move || {
            while let Ok(msg) = broker_rx.recv() {
                if let Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload } = msg
                    && let Ok(req) = BrokerRequest::from_bytes(&payload)
                {
                    handle_broker_rpc(req_id, req, Arc::clone(&ctx));
                }
            }
        });

        let read_tx = renderer_tx.clone();
        let reader_thread = std::thread::spawn(move || {
            let raw = read_tx
                .call(tags::BROKER_RPC, &BrokerRequest::NetStreamRead { stream_id: 42, max_bytes: 4096 }.to_bytes())
                .unwrap();
            BrokerResponse::from_bytes(&raw).unwrap()
        });

        // Wait until `NetStreamRead` holds `stream.lock()` inside blocking `read()`.
        read_entered_rx.recv_timeout(Duration::from_secs(2)).expect("reader entered read()");

        // Closing the stream from the renderer must NOT deadlock on `stream.lock()`.
        let t0 = Instant::now();
        let raw = renderer_tx
            .call(tags::BROKER_RPC, &BrokerRequest::NetStreamClose { stream_id: 42 }.to_bytes())
            .expect("NetStreamClose RPC");
        assert_eq!(BrokerResponse::from_bytes(&raw).unwrap(), BrokerResponse::Ok);
        assert!(t0.elapsed() < Duration::from_secs(1), "NetStreamClose blocked");

        let read_resp = reader_thread.join().expect("reader thread unblocked");
        assert!(matches!(read_resp, BrokerResponse::NetStreamChunk(Ok(ref b)) if b.is_empty()));

        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    fn typing_after_click_stays_local_until_the_script_catches_up() {
        let (a, _b) = transport_pair();
        let (tx, _rx) = start_channel(a, "test-typing").unwrap();
        let (wake_tx, _wake_rx) = mpsc::channel();
        let mut state = RendererState::new(tx, Arc::new(Client::new()), wake_tx, Arc::new(Mutex::new(OopifRegistry::default())));
        state.width_px = 400;
        state.height_px = 250;
        let (events, rx) = mpsc::channel();
        state.page_events = Some(events);
        let page = Page::from_html(Url::parse("https://example.com/").unwrap(),
            "<input type=search style='width:200px;height:40px'>");
        let field = page.dom.find_element("input").unwrap();
        let mut late = page.dom.clone();
        state.show_document(page, true);
        state.handle_click(24.0, 24.0, 0, 0);
        assert_eq!(state.focus, Some(field));
        for key in ["a", "b", "c"] {
            state.handle_key(true, key.into(), String::new(), 0, false, Some(key.into()), 0);
        }
        assert!(state.text_changed, "no synchronous full layout in the key handler");
        let edits = rx.try_iter().filter_map(|e| match e {
            RendererScriptEvent::Page(PageEvent::Input(_, text, seq)) => Some((text, seq)),
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(edits, [("a".into(), 1), ("ab".into(), 2), ("abc".into(), 3)]);
        state.keep_unacknowledged_edits(&mut late, 1);
        assert_eq!(forms::value(&late, field), "abc");
        state.flush_render();
        assert!(!state.text_changed);
        forms::set_value(&mut late, field, "controlled");
        state.keep_unacknowledged_edits(&mut late, 3);
        assert_eq!(forms::value(&late, field), "controlled");
        assert!(state.pending_edits.is_empty());
    }

    #[test]
    fn window_timeline_runs_on_subtree_change_and_reports_end_while_busy() {
        let (a, _b) = transport_pair();
        let (tx, _rx) = start_channel(a, "test-window-timeline").unwrap();
        let (wake_tx, _wake_rx) = mpsc::channel();
        let mut state = RendererState::new(tx, Arc::new(Client::new()), wake_tx, Arc::new(Mutex::new(OopifRegistry::default())));
        state.width_px = 200;
        state.height_px = 160;
        let (events, rx) = mpsc::channel();
        state.page_events = Some(events);
        let page = Page::from_html(Url::parse("https://example.com/").unwrap(),
            "<style>@keyframes fade { from { opacity:1 } to { opacity:0 } }
             .leaving { animation-name:fade;animation-duration:.4s }</style><div>panel</div>");
        let panel = page.dom.find_element("div").unwrap();
        state.show_document(page, true);
        let take = || rx.try_iter().filter_map(|e| match e {
            RendererScriptEvent::Page(PageEvent::Animations(events)) => Some(events),
            _ => None,
        }).flatten().map(|e| (e.kind, e.name)).collect::<Vec<_>>();
        state.page.as_mut().unwrap().dom.set_attribute(panel, "class", "leaving");
        state.mark_subtrees(vec![panel]);
        state.flush_render();
        assert_eq!(take(), [("animationstart", "fade".to_owned())]);
        assert!(state.next_css_frame().is_some());
        // Advance the clock without depending on sleep or queue idleness.
        state.page.as_ref().unwrap().timeline.borrow_mut().as_mut().unwrap().0 -= Duration::from_secs(1);
        state.needs_paint = true;
        state.flush_render();
        assert_eq!(take(), [("animationend", "fade".to_owned())]);
        assert!(state.next_css_frame().is_none());
        state.flush_render();
        assert!(take().is_empty());
    }

    #[test]
    fn document_swap_retargets_a_stationary_pointer_and_discards_the_old_press() {
        let (a, _b) = transport_pair();
        let (tx, _rx) = start_channel(a, "test-document-swap").unwrap();
        let (wake_tx, _wake_rx) = mpsc::channel();
        let mut state = RendererState::new(tx, Arc::new(Client::new()), wake_tx, Arc::new(Mutex::new(OopifRegistry::default())));
        state.width_px = 200;
        state.height_px = 160;
        state.navigation_id = 7;
        let page = |padding: usize| {
            let html = format!(
                "<!doctype html><style>body{{margin:0}}div{{width:100px;height:80px}}div:hover{{color:red}}</style>{}<div></div>",
                "<i hidden></i>".repeat(padding)
            );
            Page::from_html(Url::parse("https://example.com/").unwrap(), &html)
        };
        // A move after navigation starts can hit either the old page or
        // the preview. Neither can lend node numbers to the live page.
        state.show_document(page(100), false);
        assert!(state.hovered_node.is_none());
        state.handle_mouse_move(50.0, 40.0, 0);
        let old = state.hovered_node.unwrap();
        state.preview_nav = Some(7);
        state.show_document(page(50), false);
        let preview = state.hovered_node.unwrap();
        assert_ne!(old, preview);
        state.set_active_node(Some(preview));
        state.press_node = Some(preview);
        state.focus = Some(preview);
        let live = page(0);
        let target = live.dom.find_element("div").unwrap();
        assert!(preview >= live.dom.nodes.len());
        state.apply_script_focus(target);
        let (events, rx) = mpsc::channel();
        state.page_events = Some(events);
        state.preview_nav = None;
        state.show_document(live, true);
        assert_eq!(state.hovered_node, Some(target));
        assert_eq!(state.focus, Some(target));
        assert_eq!(state.active_node, None);
        assert_eq!(state.press_node, None);
        let kinds: Vec<_> = rx.try_iter().filter_map(|e| match e {
            RendererScriptEvent::Page(PageEvent::Ui(node, kind, init)) => {
                assert_eq!(node, Some(target));
                assert!(init.related.is_none());
                Some(kind)
            }
            _ => None,
        }).collect();
        assert_eq!(kinds, ["pointerover", "mouseover"]);
        // A numerically valid old id must not retain its press or focus either.
        state.press_node = Some(target);
        state.set_active_node(Some(target));
        state.show_document(page(0), true);
        assert_eq!((state.press_node, state.active_node, state.focus), (None, None, None));
        state.handle_mouse_move(-1.0, -1.0, 0);
        assert_eq!(state.hovered_node, None);
    }

    /// The page's scripts name nodes of their own DOM. While the renderer
    /// shows a navigation's preview (the server's markup without scripts,
    /// a smaller tree), a focus they send is kept until their page is
    /// shown, not applied to the preview, where the id can be past the end
    /// (SVT Play: "index out of bounds: the len is 1054 but the index is
    /// 1106" in `Document::element`).
    #[test]
    fn script_node_ids_wait_for_the_scripts_dom() {
        let (a, _b) = transport_pair();
        let (tx, _rx) = start_channel(a, "test-renderer-state").unwrap();
        let (wake_tx, _wake_rx) = mpsc::channel();
        let mut state = RendererState::new(tx, Arc::new(Client::new()), wake_tx, Arc::new(Mutex::new(OopifRegistry::default())));
        let url = Url::parse("https://example.com/").unwrap();
        let preview = crate::Page::from_html(url.clone(), "<p>preview</p>");
        let far = preview.dom.nodes.len() + 50;
        state.navigation_id = 7;
        state.preview_nav = Some(7);
        state.live = false;
        state.page = Some(preview);
        assert!(!state.script_dom_shown(far));
        state.apply_script_focus(far);
        assert_eq!(state.focus, None);
        assert_eq!(state.page.as_ref().unwrap().dom.focused_node, None);
        assert!(matches!(state.layout_dirty, LayoutDirty::Clean));
        assert_eq!(state.deferred_focus, Some(far));
        // The scripts' page arrives: a larger tree in which the id exists.
        let body: String = (0..far).map(|i| format!("<span>{i}</span>")).collect();
        let live = crate::Page::from_html(url, &body);
        assert!(far < live.dom.nodes.len());
        state.preview_nav = None;
        state.live = true;
        state.page = Some(live);
        assert!(state.script_dom_shown(far));
        let node = state.deferred_focus.take().unwrap();
        state.apply_script_focus(node);
        assert_eq!(state.focus, Some(far));
        assert_eq!(state.page.as_ref().unwrap().dom.focused_node, Some(far));
        // An id past the end of the shown tree is never applied.
        let past = state.page.as_ref().unwrap().dom.nodes.len() + 1;
        assert!(!state.script_dom_shown(past));
    }

    /// `<img loading=lazy>` waits (with scripting on) until it nears the
    /// viewport; other images, and all of them without scripting, are
    /// fetched at once; an image with no box (not rendered) keeps waiting.
    #[test]
    fn lazy_images_wait_until_near_the_viewport() {
        let dom = slop_html::parse("<img id=a src=a.jpg><img id=b loading=LAZY src=b.jpg><img id=c loading=eager src=c.jpg><img id=d loading=lazy src=d.jpg><img id=e loading=lazy src=e.jpg>");
        let id = |s: &str| dom.descendants(slop_html::Document::ROOT).find(|&n| dom.attribute(n, "id") == Some(s)).unwrap();
        let u = |s: &str| Url::parse(&format!("https://example.com/{s}.jpg")).unwrap();
        let items: Vec<(NodeId, Url)> = ["a", "b", "c", "d", "e"].iter().map(|s| (id(s), u(s))).collect();
        let (eager, lazy) = split_lazy_images(&dom, items.clone(), true);
        assert_eq!(eager.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![id("a"), id("c")]);
        assert_eq!(lazy.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![id("b"), id("d"), id("e")]);
        assert_eq!(split_lazy_images(&dom, items, false).1.len(), 0);
        // Viewport [0, 800], margin 1250: b just inside the margin, d far
        // below, e not rendered.
        let boxes: HashMap<NodeId, [f32; 4]> = [(id("b"), [0.0, 2000.0, 100.0, 0.0]), (id("d"), [0.0, 5000.0, 100.0, 100.0])].into_iter().collect();
        let (near, far) = near_lazy_images(lazy.clone(), &boxes, 0.0, 800.0, lazy_margin(800.0));
        assert_eq!(near.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![id("b")]);
        assert_eq!(far.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![id("d"), id("e")]);
        // Scrolled to 3500, d comes within reach.
        let (near, _) = near_lazy_images(far, &boxes, 3500.0, 800.0, lazy_margin(800.0));
        assert_eq!(near.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![id("d")]);
    }

    #[test]
    fn prioritize_images_for_viewport_orders_visible_then_preload_band() {
        let u = |n: usize| Url::parse(&format!("https://example.com/{n}.jpg")).unwrap();
        // Viewport is y in [1000, 1800] (scroll_y = 1000, vh = 800).
        // Preload below: (1800, 3000]. Preload above: [600, 1000).
        let mut items = vec![
            (1, u(1)), // far below: y=4000
            (2, u(2)), // unknown rect
            (3, u(3)), // preload below (further): y=2600
            (4, u(4)), // preload above: y=700..800
            (5, u(5)), // visible (lower): y=1500
            (6, u(6)), // far above: y=100..200
            (7, u(7)), // preload below (closer): y=1900
            (8, u(8)), // visible (upper): y=1050
        ];
        let rects = |n: NodeId| match n {
            1 => Some([0.0, 4000.0, 168.0, 94.0]),
            2 => None,
            3 => Some([0.0, 2600.0, 168.0, 94.0]),
            4 => Some([0.0, 700.0, 168.0, 100.0]),
            5 => Some([0.0, 1500.0, 168.0, 94.0]),
            6 => Some([0.0, 100.0, 168.0, 100.0]),
            7 => Some([0.0, 1900.0, 168.0, 94.0]),
            8 => Some([0.0, 1050.0, 168.0, 94.0]),
            _ => None,
        };
        prioritize_images_for_viewport(&mut items, rects, 1000.0, 800.0);
        let order: Vec<NodeId> = items.into_iter().map(|(n, _)| n).collect();
        // Visible (8, 5) -> preload below (7, 3) -> preload above (4) & unknown (2) -> far offscreen (6 dist 800, 1 dist 2200).
        assert_eq!(order, vec![8, 5, 7, 3, 4, 2, 6, 1]);
    }

    #[test]
    fn compromised_renderer_is_denied_by_broker() {
        let (a_transport, b_transport) = Transport::pair().expect("transport pair");
        let (renderer_tx, _renderer_rx) = start_channel(a_transport, "compromised-renderer").unwrap();
        let (broker_tx, broker_rx) = start_channel(b_transport, "broker-under-attack").unwrap();

        let client = Arc::new(Client::new());
        let site_a = Url::parse("https://evil.example/page").unwrap();
        let site_b = Url::parse("https://bank.example/account").unwrap();
        client.set_cookie(&site_a, "a_tok=1");
        client.set_cookie(&site_b, "bank_sid=TOP_SECRET_BANK");
        script::broker_local_storage_set("https://evil.example", "ok", "1");
        script::broker_local_storage_set("https://bank.example", "vault", "SECRET_PIN");
        script::broker_idb_commit("https://bank.example", "secrets", u64::MAX, ("{\"pin\":1234}".into(), vec![]), true, 1);

        let seen_dialog: Arc<Mutex<Option<(String, String)>>> = Arc::default();
        let seen_dialog_cb = Arc::clone(&seen_dialog);
        let dialog_handler: DialogBrokerFn = Arc::new(move |origin, _kind, msg, _def, _sup| {
            *seen_dialog_cb.lock().unwrap() = Some((origin, msg));
            (false, None, false)
        });

        let cross_tab = CrossTabBroker::new();
        let window_id = cross_tab.allocate_window_id();
        let ctx = Arc::new(BrokerContext {
            pending_document: Arc::default(),
            renderer_id: NEXT_BROKER_RENDERER_ID.fetch_add(1, Ordering::Relaxed),
            window_id,
            cross_tab,
            tx: broker_tx,
            client: Arc::clone(&client),
            site_lock: SiteKey::from_url(&site_a),
            container_id: crate::containers::ContainerId::Default,
            committed_origin: Arc::new(Mutex::new(None)),
            last_paste_gesture: Arc::new(Mutex::new(None)),
            in_flight_fetches: Arc::new(AtomicUsize::new(0)),
            streams: Arc::default(),
            next_stream_id: Arc::new(AtomicU64::new(1)),
            audio_streams: Arc::default(),
            next_audio_id: Arc::new(AtomicU64::new(1)),
            websockets: Arc::default(),
            next_websocket_id: Arc::new(AtomicU64::new(1)),
            dialog_handler: Some(dialog_handler),
            oopifs: Arc::default(),
            next_oopif_id: Arc::new(AtomicU64::new(1)),
            on_event: Arc::new(|_| {}),
        });
        let broker_thread = std::thread::spawn(move || {
            while let Ok(msg) = broker_rx.recv() {
                if let Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload } = msg
                    && let Ok(req) = BrokerRequest::from_bytes(&payload)
                {
                    handle_broker_rpc(req_id, req, Arc::clone(&ctx));
                }
            }
        });

        let call = |req: &BrokerRequest| -> BrokerResponse {
            let raw = renderer_tx.call(tags::BROKER_RPC, &req.to_bytes()).unwrap();
            BrokerResponse::from_bytes(&raw).unwrap()
        };

        // 1. WRONG SITE: cross-site cookies, localStorage, IndexedDB, navigation, file://, WS, dialog spoofing, OOPIF scheme, FontRead traversal.
        assert_eq!(call(&BrokerRequest::CookieGet { url: site_b.to_string() }), BrokerResponse::CookieValue(String::new()));
        let _ = call(&BrokerRequest::CookieSet { url: site_b.to_string(), header: "forged=1".into() });
        assert!(!client.cookies_for(&site_b).contains("forged=1"));

        assert_eq!(
            call(&BrokerRequest::LocalStorageGetAll { origin: "https://bank.example".into() }),
            BrokerResponse::LocalStorageEntries(Vec::new())
        );
        let _ = call(&BrokerRequest::LocalStorageSet { origin: "https://bank.example".into(), key: "x".into(), value: "y".into() });
        let _ = call(&BrokerRequest::LocalStorageRemove { origin: "https://bank.example".into(), key: "vault".into() });
        let _ = call(&BrokerRequest::LocalStorageClear { origin: "https://bank.example".into() });
        assert!(script::broker_local_storage_get_all("https://bank.example").iter().any(|(k, v)| k == "vault" && v == "SECRET_PIN"));

        assert_eq!(
            call(&BrokerRequest::IndexedDbGet { origin: "https://bank.example".into(), name: "secrets".into(), have: 0 }),
            BrokerResponse::IndexedDbValue(None)
        );
        assert_eq!(
            call(&BrokerRequest::IndexedDbList { origin: "https://bank.example".into() }),
            BrokerResponse::IndexedDbNames(Vec::new())
        );
        assert_eq!(
            call(&BrokerRequest::IndexedDbPut { origin: "https://bank.example".into(), name: "secrets".into(), json: "{}".into(), buffers: vec![], base: u64::MAX, snapshot: true, version: 9 }),
            BrokerResponse::IndexedDbValue(None)
        );
        let _ = call(&BrokerRequest::IndexedDbDelete { origin: "https://bank.example".into(), name: "secrets".into() });
        assert!(script::broker_idb_get("https://bank.example", "secrets", 0).is_some_and(|(_, parts)| parts[0].0.contains("1234")));

        let mk_req = |url: &str, navigation: bool| IpcNetRequest {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
            cache_mode: 0,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: true,
            timeout_ms: None,
            priority: 0,
            initiator: None,
            navigation,
            destination: 1,
        };
        assert!(matches!(call(&BrokerRequest::NetFetch(mk_req(&site_b.to_string(), true))), BrokerResponse::NetFetch(Err(IpcNetError::Blocked))));
        assert!(matches!(call(&BrokerRequest::NetStreamStart(mk_req(&site_b.to_string(), true))), BrokerResponse::NetStreamStart(Err(IpcNetError::Blocked))));
        assert!(matches!(call(&BrokerRequest::NetFetch(mk_req("file:///C:/Windows/win.ini", false))), BrokerResponse::NetFetch(Err(IpcNetError::UnsupportedScheme(_)))));
        assert!(matches!(call(&BrokerRequest::NetStreamStart(mk_req("file:///etc/passwd", false))), BrokerResponse::NetStreamStart(Err(IpcNetError::UnsupportedScheme(_)))));

        assert!(matches!(
            call(&BrokerRequest::WsOpen { url: "wss://bank.example/ws".into(), protocols: vec![], origin: "https://bank.example".into() }),
            BrokerResponse::WsOpened(Err(IpcNetError::Blocked))
        ));
        assert!(matches!(
            call(&BrokerRequest::WsOpen { url: "http://evil.example/".into(), protocols: vec![], origin: "https://evil.example".into() }),
            BrokerResponse::WsOpened(Err(IpcNetError::UnsupportedScheme(_)))
        ));

        // Dialog origin spoofing & BiDi RLO stripping.
        let _ = call(&BrokerRequest::Dialog {
            origin: "bank.example".into(),
            kind: 0,
            message: "Hello\u{202E}spoof".into(),
            default_value: String::new(),
            can_suppress: false,
        });
        let (dlg_origin, dlg_msg) = seen_dialog.lock().unwrap().clone().expect("dialog invoked");
        assert_eq!(dlg_origin, "evil.example", "browser must enforce site_lock origin");
        assert!(!dlg_msg.contains('\u{202E}'), "BiDi override must be stripped");

        // Arbitrary host file read via FontRead traversal.
        for bad_path in [
            "C:\\Windows\\win.ini",
            "C:\\Windows\\Fonts\\..\\win.ini",
            "/etc/passwd",
            "../../Cargo.toml",
            "C:\\Windows\\System32\\cmd.exe",
        ] {
            assert_eq!(call(&BrokerRequest::FontRead { path: bad_path.into() }), BrokerResponse::FontBytes(None), "FontRead allowed {bad_path}");
        }

        // Disallowed OOPIF schemes.
        assert!(matches!(
            call(&BrokerRequest::OopifSpawn { url: "file:///C:/Windows/win.ini".into(), width: 100, height: 100, scripts: false, name: String::new() }),
            BrokerResponse::OopifSpawned(Err(_))
        ));
        assert!(matches!(
            call(&BrokerRequest::OopifSpawn { url: "javascript:alert(1)".into(), width: 100, height: 100, scripts: false, name: String::new() }),
            BrokerResponse::OopifSpawned(Err(_))
        ));

        // 2. OVERSIZED / ABSURD VALUES.
        assert!(matches!(
            call(&BrokerRequest::AudioWrite { stream_id: 1, pcm_f32_le: vec![0u8; 131_076] }),
            BrokerResponse::AudioWritten(Err(_))
        ));
        assert!(matches!(
            call(&BrokerRequest::AudioWrite { stream_id: 1, pcm_f32_le: vec![0u8; 3] }),
            BrokerResponse::AudioWritten(Err(_))
        ));
        assert_eq!(
            call(&BrokerRequest::ClipboardWrite { text: "A".repeat(4 * 1024 * 1024 + 1) }),
            BrokerResponse::Bool(false)
        );
        let _ = call(&BrokerRequest::LocalStorageSet {
            origin: "https://evil.example".into(),
            key: "huge".into(),
            value: "X".repeat(5 * 1024 * 1024 + 1),
        });
        assert!(!script::broker_local_storage_get_all("https://evil.example").iter().any(|(k, _)| k == "huge"));

        // A log record for a database that does not exist is refused.
        let _ = call(&BrokerRequest::IndexedDbPut {
            origin: "https://evil.example".into(),
            name: "bomb".into(),
            json: "{}".into(),
            buffers: vec![vec![]; 1025],
            base: 0,
            snapshot: false,
            version: 1,
        });
        assert!(script::broker_idb_get("https://evil.example", "bomb", 0).is_none());

        assert!(matches!(
            call(&BrokerRequest::OopifSpawn { url: "https://other.example/".into(), width: 100_000, height: 100_000, scripts: false, name: String::new() }),
            BrokerResponse::OopifSpawned(Err(_))
        ));
        assert!(matches!(
            call(&BrokerRequest::OopifSpawn { url: "https://other.example/".into(), width: 0, height: 100, scripts: false, name: String::new() }),
            BrokerResponse::OopifSpawned(Err(_))
        ));
        assert_eq!(
            call(&BrokerRequest::WsSend { socket_id: 1, binary: true, data: vec![0u8; 16 * 1024 * 1024 + 1] }),
            BrokerResponse::Bool(false)
        );

        // 3. OUT-OF-ORDER / UNKNOWN IDs (before open or after close).
        assert!(matches!(
            call(&BrokerRequest::NetStreamRead { stream_id: 99999, max_bytes: u32::MAX }),
            BrokerResponse::NetStreamChunk(Ok(ref b)) if b.is_empty()
        ));
        assert_eq!(call(&BrokerRequest::NetStreamClose { stream_id: 99999 }), BrokerResponse::Ok);
        assert!(matches!(
            call(&BrokerRequest::AudioWrite { stream_id: 99999, pcm_f32_le: vec![0u8; 16] }),
            BrokerResponse::AudioWritten(Err(_))
        ));
        assert_eq!(call(&BrokerRequest::AudioSetPlaying { stream_id: 99999, playing: true }), BrokerResponse::Ok);
        assert_eq!(call(&BrokerRequest::AudioFlush { stream_id: 99999 }), BrokerResponse::Ok);
        assert_eq!(call(&BrokerRequest::AudioClose { stream_id: 99999 }), BrokerResponse::Ok);
        assert_eq!(call(&BrokerRequest::WsSend { socket_id: 99999, binary: false, data: b"hi".to_vec() }), BrokerResponse::Bool(false));
        assert_eq!(call(&BrokerRequest::WsClose { socket_id: 99999, code: Some(1000), reason: String::new() }), BrokerResponse::Bool(false));
        let poll_start = Instant::now();
        assert!(matches!(
            call(&BrokerRequest::WsPoll { socket_id: 99999, wait_ms: 50_000 }),
            BrokerResponse::WsEvents(ref ev) if ev.len() == 1 && matches!(ev[0], slop_ipc::IpcWsEvent::Closed { code: 1006, clean: false, .. })
        ));
        assert!(poll_start.elapsed() < Duration::from_millis(500), "unknown WsPoll must not wait");
        assert_eq!(call(&BrokerRequest::WsDrop { socket_id: 99999 }), BrokerResponse::Ok);
        assert_eq!(call(&BrokerRequest::OopifClick { frame_id: 99999, x: 1.0, y: 1.0 }), BrokerResponse::Ok);
        assert_eq!(call(&BrokerRequest::OopifResize { frame_id: 99999, width: u32::MAX, height: u32::MAX }), BrokerResponse::Ok);
        assert_eq!(call(&BrokerRequest::OopifClose { frame_id: 99999 }), BrokerResponse::Ok);

        // Broker still answers valid same-site requests after all invalid/malicious RPCs.
        match call(&BrokerRequest::CookieGet { url: site_a.to_string() }) {
            BrokerResponse::CookieValue(v) => assert!(v.contains("a_tok=1"), "got: {v}"),
            other => panic!("unexpected: {other:?}"),
        }

        // Malformed wire bytes fail decoding cleanly without panicking.
        assert!(BrokerRequest::from_bytes(&[0xff, 0xfe, 0x00, 0x01]).is_err());
        assert!(RendererToBrowser::from_bytes(&[0xff, 0x00]).is_err());

        renderer_tx.shutdown();
        drop(renderer_tx);
        let _ = broker_thread.join();
    }

    #[test]
    fn compromised_renderer_push_rejects_oversized_frames() {
        let surface = Arc::new(Mutex::new(RemoteSurface::new()));
        let fired = Arc::new(AtomicU64::new(0));
        let fired_cb = Arc::clone(&fired);
        let on_event: Arc<dyn Fn(HostEvent) + Send + Sync> = Arc::new(move |_| {
            fired_cb.fetch_add(1, Ordering::Relaxed);
        });

        // Overflowing FrameReady dimensions must be rejected without touching surface or firing event.
        handle_renderer_push(
            RendererToBrowser::FrameReady {
                navigation_id: 1,
                shm_id: 1,
                shm_name: None,
                width: u32::MAX,
                height: u32::MAX,
                scroll_y: 0.0,
                doc_height: 0.0,
                dom_version: 1,
                background_rgb: [0, 0, 0],
            },
            #[cfg(unix)]
            None,
            #[cfg(windows)]
            0,
            &surface,
            &on_event,
        );
        // Zero dimensions must also be rejected.
        handle_renderer_push(
            RendererToBrowser::FrameReady {
                navigation_id: 1,
                shm_id: 1,
                shm_name: None,
                width: 0,
                height: 100,
                scroll_y: 0.0,
                doc_height: 0.0,
                dom_version: 1,
                background_rgb: [0, 0, 0],
            },
            #[cfg(unix)]
            None,
            #[cfg(windows)]
            0,
            &surface,
            &on_event,
        );
        // VideoFrame with y_stride < width must be rejected.
        handle_renderer_push(
            RendererToBrowser::VideoFrame {
                navigation_id: 1,
                node: 1,
                shm_id: 1,
                shm_name: None,
                nv12: false,
                width: 1920,
                height: 1080,
                y_stride: 100,
                uv_stride: 100,
            },
            #[cfg(unix)]
            None,
            #[cfg(windows)]
            0,
            &surface,
            &on_event,
        );

        assert_eq!(fired.load(Ordering::Relaxed), 0, "malicious frames must not trigger HostEvent");
        assert_eq!(surface.lock().unwrap().generation, 0, "surface must stay untouched");
    }

    fn spawn_test_broker(
        client: Arc<Client>,
        site_lock: Option<SiteKey>,
        container_id: crate::containers::ContainerId,
        committed_origin: Option<String>,
    ) -> (
        IpcSender,
        Arc<BrokerContext>,
        std::thread::JoinHandle<()>,
    ) {
        let (a_transport, b_transport) = transport_pair();
        let (renderer_tx, _renderer_rx) = start_channel(a_transport, "test-sec-renderer").unwrap();
        let (broker_tx, broker_rx) = start_channel(b_transport, "test-sec-broker").unwrap();
        let cross_tab = CrossTabBroker::new();
        let window_id = cross_tab.allocate_window_id();
        let ctx = Arc::new(BrokerContext {
            pending_document: Arc::default(),
            renderer_id: NEXT_BROKER_RENDERER_ID.fetch_add(1, Ordering::Relaxed),
            window_id,
            cross_tab,
            tx: broker_tx,
            client,
            site_lock,
            container_id,
            committed_origin: Arc::new(Mutex::new(committed_origin)),
            last_paste_gesture: Arc::new(Mutex::new(None)),
            in_flight_fetches: Arc::new(AtomicUsize::new(0)),
            streams: Arc::default(),
            next_stream_id: Arc::new(AtomicU64::new(1)),
            audio_streams: Arc::default(),
            next_audio_id: Arc::new(AtomicU64::new(1)),
            websockets: Arc::default(),
            next_websocket_id: Arc::new(AtomicU64::new(1)),
            dialog_handler: None,
            oopifs: Arc::default(),
            next_oopif_id: Arc::new(AtomicU64::new(1)),
            on_event: Arc::new(|_| {}),
        });
        let broker_ctx = Arc::clone(&ctx);
        let handle = std::thread::spawn(move || {
            while let Ok(msg) = broker_rx.recv() {
                if let Incoming::RpcRequest { req_id, tag: tags::BROKER_RPC, payload } = msg
                    && let Ok(req) = BrokerRequest::from_bytes(&payload)
                {
                    handle_broker_rpc(req_id, req, Arc::clone(&broker_ctx));
                }
            }
        });
        (renderer_tx, ctx, handle)
    }

    #[test]
    fn only_the_registered_top_level_fetch_claims_a_document_once() {
        let url = Url::parse("https://first.example/page#target").unwrap();
        let pending = Mutex::new(Some(PendingDocument { navigation_id: 31, url: url.clone(), post: false, response: None }));
        let nav = RequestOptions::default().navigation_from(None);
        let resource = Request::get(&url).with_options(RequestOptions::default().with_referrer(&url));
        assert!(PendingDocument::claim(&pending, &resource).is_none());
        let other = Url::parse("https://first.example/other").unwrap();
        assert!(PendingDocument::claim(&pending, &Request::get(&other).with_options(nav.clone())).is_none());
        let post = Request::post(&url, "text/plain", Vec::<u8>::new()).with_options(nav.clone());
        assert!(PendingDocument::claim(&pending, &post).is_none());
        let probe = Request::get(&url).with_header("Range", "bytes=0-15").with_options(nav.clone());
        assert!(PendingDocument::claim(&pending, &probe).is_none());
        let get = Request::get(&url.without_fragment()).with_options(nav);
        assert_eq!(PendingDocument::claim(&pending, &get).unwrap().navigation_id, 31);
        assert!(PendingDocument::claim(&pending, &get).is_none());
    }

    #[test]
    fn broker_only_delivers_redirected_bytes_under_the_destination_site_lock() {
        let destination = Url::parse("https://second.test/arrived").unwrap();
        let source = Url::parse("https://first.example/start").unwrap();
        for url in [&source, &destination] {
            let (tx, ctx, thread) = spawn_test_broker(
                Arc::new(Client::new()), SiteKey::from_url(url), crate::containers::ContainerId::Default, None,
            );
            let response = Response {
                url: destination.clone(), status: 200, reason: "OK".into(),
                headers: Headers::new(), body: b"final document".to_vec(),
            };
            *ctx.pending_document.lock().unwrap() = Some(PendingDocument {
                navigation_id: 1, url: url.clone(), post: false, response: Some(Box::new(response)),
            });
            let request = Request::get(url).with_options(RequestOptions::default().navigation_from(None));
            let raw = tx.call(tags::BROKER_RPC, &BrokerRequest::NetFetch(to_ipc_request(&request)).to_bytes()).unwrap();
            let reply = BrokerResponse::from_bytes(&raw).unwrap();
            if url == &source {
                assert!(matches!(reply, BrokerResponse::NetFetch(Err(IpcNetError::Blocked))));
            } else {
                assert!(matches!(reply, BrokerResponse::NetFetch(Ok(r)) if r.body == b"final document" && r.url == destination.to_string()));
            }
            assert!(ctx.pending_document.lock().unwrap().is_none());
            tx.shutdown();
            thread.join().unwrap();
        }
    }

    #[test]
    fn compromised_renderer_clipboard_read_requires_recent_paste_gesture() {
        let site_a = Url::parse("https://evil.example/").unwrap();
        let (renderer_tx, ctx, broker_thread) = spawn_test_broker(
            Arc::new(Client::new()),
            SiteKey::from_url(&site_a),
            crate::containers::ContainerId::Default,
            Some("https://evil.example".into()),
        );
        let call = |req: &BrokerRequest| -> BrokerResponse {
            let raw = renderer_tx.call(tags::BROKER_RPC, &req.to_bytes()).unwrap();
            BrokerResponse::from_bytes(&raw).unwrap()
        };

        // 1. Background/unsolicited ClipboardRead without paste gesture MUST be refused.
        assert_eq!(call(&BrokerRequest::ClipboardRead), BrokerResponse::ClipboardText(None));

        // 2. Expired paste gesture (> 2 s ago) MUST also be refused.
        *ctx.last_paste_gesture.lock().unwrap() = Instant::now().checked_sub(Duration::from_secs(5));
        assert_eq!(call(&BrokerRequest::ClipboardRead), BrokerResponse::ClipboardText(None));

        // 3. Shortcut classifier only accepts real paste gestures (Ctrl+V / Shift+Insert / Meta+V).
        assert!(is_paste_shortcut("v", 1));
        assert!(is_paste_shortcut("V", 1));
        assert!(is_paste_shortcut("Insert", 2));
        assert!(is_paste_shortcut("v", 8));
        assert!(!is_paste_shortcut("v", 0));
        assert!(!is_paste_shortcut("c", 1));
        assert!(!is_paste_shortcut("Insert", 0));

        // 4. Fresh paste gesture (< 2 s) allows ClipboardRead.
        *ctx.last_paste_gesture.lock().unwrap() = Some(Instant::now());
        assert_eq!(
            call(&BrokerRequest::ClipboardRead),
            BrokerResponse::ClipboardText(Some("test-clipboard".into()))
        );

        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    fn compromised_renderer_orb_blocks_xssi_prefixes_and_wildcard_with_credentials() {
        let lock = SiteKey::from_url(&Url::parse("https://evil.example/").unwrap()).unwrap();
        let gmail_url = Url::parse("https://mail.google.com/mail/u/0/api").unwrap();

        let mut plain = Headers::new();
        plain.push("Content-Type", "text/plain");
        assert!(orb_should_block(&lock, &gmail_url, &plain, b")]}'\n[[\"secret\"]]"));
        assert!(orb_should_block(&lock, &gmail_url, &plain, b"while(1);{\"inbox\":1}"));
        assert!(orb_should_block(&lock, &gmail_url, &plain, b"for(;;);{\"inbox\":1}"));
        assert!(orb_should_block(&lock, &gmail_url, &plain, b"throw 1; <dont be evil>"));
        assert!(orb_should_block(&lock, &gmail_url, &plain, b"/* comment */ {\"token\":\"abc\"}"));
        assert!(!orb_should_block(&lock, &gmail_url, &plain, b"just plain greeting text"));

        // With credentials == true: wildcard ACAO `*` MUST be blocked, and matching ACAO
        // without `Access-Control-Allow-Credentials: true` MUST ALSO be blocked!
        let mut json_wildcard = Headers::new();
        json_wildcard.push("Content-Type", "application/json");
        json_wildcard.push("Access-Control-Allow-Origin", "*");
        assert!(!orb_should_block_with_credentials(&lock, &gmail_url, &json_wildcard, b"{}", false));
        assert!(orb_should_block_with_credentials(&lock, &gmail_url, &json_wildcard, b"{}", true));

        let mut json_no_acac = Headers::new();
        json_no_acac.push("Content-Type", "application/json");
        json_no_acac.push("Access-Control-Allow-Origin", "https://evil.example");
        assert!(orb_should_block_with_credentials(&lock, &gmail_url, &json_no_acac, b"{}", true));

        let mut json_with_acac = Headers::new();
        json_with_acac.push("Content-Type", "application/json");
        json_with_acac.push("Access-Control-Allow-Origin", "https://evil.example");
        json_with_acac.push("Access-Control-Allow-Credentials", "true");
        assert!(!orb_should_block_with_credentials(&lock, &gmail_url, &json_with_acac, b"{}", true));
    }

    /// In-memory `NetworkBroker` for zero-socket, deterministic security tests.
    struct MockNetBroker {
        on_req: Box<dyn Fn(&Request) -> Result<Response, NetError> + Send + Sync>,
    }

    impl NetworkBroker for MockNetBroker {
        fn request(&self, request: &Request) -> Result<Response, NetError> {
            (self.on_req)(request)
        }
        fn request_streaming(&self, request: &Request) -> Result<StreamingResponse, NetError> {
            let r = (self.on_req)(request)?;
            Ok(StreamingResponse::from_reader(
                r.url,
                r.status,
                r.reason,
                r.headers,
                Box::new(std::io::Cursor::new(r.body)),
                None,
            ))
        }
        fn cookies_for(&self, _url: &Url) -> String {
            String::new()
        }
        fn set_cookie(&self, _url: &Url, _cookie: &str) {}
    }

    #[test]
    fn compromised_renderer_net_fetch_strips_forbidden_headers_and_forces_initiator() {
        let seen_requests: Arc<Mutex<Vec<Request>>> = Arc::default();
        let seen_cb = Arc::clone(&seen_requests);
        let mock = MockNetBroker {
            on_req: Box::new(move |req| {
                seen_cb.lock().unwrap().push(req.clone());
                let mut h = Headers::new();
                h.push("Content-Type", "image/png");
                Ok(Response {
                    url: req.url.clone(),
                    status: 200,
                    reason: "OK".into(),
                    headers: h,
                    body: b"\x89PNG".to_vec(),
                })
            }),
        };
        let client = Arc::new(Client::with_broker(Arc::new(mock)));
        let site_a = Url::parse("https://evil.example/page").unwrap();
        let site_b = Url::parse("https://mail.google.com/mail/u/0/pixel.png").unwrap();

        let (renderer_tx, _ctx, broker_thread) = spawn_test_broker(
            client,
            SiteKey::from_url(&site_a),
            crate::containers::ContainerId::Default,
            Some("https://evil.example".into()),
        );

        let forged = IpcNetRequest {
            method: "GET".into(),
            url: site_b.to_string(),
            headers: vec![
                ("Cookie".into(), "forged=1".into()),
                ("Origin".into(), "https://mail.google.com".into()),
                ("Referer".into(), "https://mail.google.com/inbox".into()),
                ("Sec-Fetch-Site".into(), "same-origin".into()),
                ("Sec-Ch-Ua".into(), "\"Spoof\"".into()),
                ("Proxy-Authorization".into(), "Basic evil".into()),
                ("Host".into(), "mail.google.com".into()),
                ("Content-Length".into(), "999".into()),
                ("Transfer-Encoding".into(), "chunked".into()),
                ("Connection".into(), "keep-alive".into()),
                ("Accept".into(), "image/png".into()),
            ],
            body: None,
            cache_mode: 3,
            redirect_mode: 0,
            referrer: Some("https://mail.google.com/inbox".into()),
            referrer_policy: 6,
            credentials: true,
            timeout_ms: Some(5000),
            priority: 1,
            initiator: Some("https://mail.google.com/inbox".into()),
            navigation: false,
            destination: encode_destination(Destination::Image),
        };

        let raw = renderer_tx.call(tags::BROKER_RPC, &BrokerRequest::NetFetch(forged).to_bytes()).unwrap();
        assert!(matches!(BrokerResponse::from_bytes(&raw).unwrap(), BrokerResponse::NetFetch(Ok(_))));

        let reqs = seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let sent = &reqs[0];
        // Initiator & referrer MUST be overridden from forged `mail.google.com` to `evil.example`!
        assert_eq!(
            sent.options.initiator.as_ref().map(|u| u.origin()).as_deref(),
            Some("https://evil.example"),
            "broker must override forged initiator to locked site"
        );
        assert_eq!(
            sent.options.referrer.as_ref().map(|u| u.origin()).as_deref(),
            Some("https://evil.example"),
            "broker must override forged cross-site referrer"
        );
        // Every forbidden / spoofed header MUST be stripped!
        for bad in [
            "cookie",
            "origin",
            "referer",
            "sec-fetch-site",
            "sec-ch-ua",
            "proxy-authorization",
            "host",
            "content-length",
            "transfer-encoding",
            "connection",
        ] {
            assert!(sent.headers.get(bad).is_none(), "forbidden header `{bad}` leaked through broker");
        }
        assert_eq!(sent.headers.get("accept"), Some("image/png"));

        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    fn compromised_renderer_cross_site_credentialed_fetch_requires_broker_cors_preflight() {
        let saw_denied_mutation = Arc::new(AtomicBool::new(false));
        let saw_mut_cb = Arc::clone(&saw_denied_mutation);
        let saw_preflight = Arc::new(AtomicBool::new(false));
        let saw_pre_cb = Arc::clone(&saw_preflight);

        let mock = MockNetBroker {
            on_req: Box::new(move |req| {
                let mut h = Headers::new();
                match (req.method.as_str(), req.url.path()) {
                    ("OPTIONS", "/deny-preflight") => {
                        saw_pre_cb.store(true, Ordering::SeqCst);
                        assert!(!req.options.credentials, "preflight must never send credentials");
                        Ok(Response { url: req.url.clone(), status: 403, reason: "Forbidden".into(), headers: h, body: vec![] })
                    }
                    (_, "/deny-preflight") => {
                        saw_mut_cb.store(true, Ordering::SeqCst);
                        Ok(Response { url: req.url.clone(), status: 200, reason: "OK".into(), headers: h, body: b"ok".to_vec() })
                    }
                    ("GET", "/wildcard") => {
                        h.push("Content-Type", "text/plain");
                        h.push("Access-Control-Allow-Origin", "*");
                        Ok(Response { url: req.url.clone(), status: 200, reason: "OK".into(), headers: h, body: b"secret".to_vec() })
                    }
                    ("OPTIONS", "/allow-cred") => {
                        h.push("Access-Control-Allow-Origin", "https://evil.example");
                        h.push("Access-Control-Allow-Credentials", "true");
                        h.push("Access-Control-Allow-Methods", "POST");
                        h.push("Access-Control-Allow-Headers", "content-type, x-requested-with");
                        Ok(Response { url: req.url.clone(), status: 204, reason: "No Content".into(), headers: h, body: vec![] })
                    }
                    ("POST", "/allow-cred") => {
                        h.push("Content-Type", "application/json");
                        h.push("Access-Control-Allow-Origin", "https://evil.example");
                        h.push("Access-Control-Allow-Credentials", "true");
                        h.push("Set-Cookie", "sid=MUST_BE_STRIPPED; HttpOnly");
                        Ok(Response { url: req.url.clone(), status: 200, reason: "OK".into(), headers: h, body: b"{\"ok\":true}".to_vec() })
                    }
                    _ => Ok(Response { url: req.url.clone(), status: 404, reason: "Not Found".into(), headers: h, body: vec![] }),
                }
            }),
        };

        let site_a = Url::parse("https://evil.example/").unwrap();
        let (renderer_tx, _ctx, broker_thread) = spawn_test_broker(
            Arc::new(Client::with_broker(Arc::new(mock))),
            SiteKey::from_url(&site_a),
            crate::containers::ContainerId::Default,
            Some("https://evil.example".into()),
        );
        let call = |req: &BrokerRequest| -> BrokerResponse {
            let raw = renderer_tx.call(tags::BROKER_RPC, &req.to_bytes()).unwrap();
            BrokerResponse::from_bytes(&raw).unwrap()
        };

        // 1. Credentialed POST with `Content-Type: application/json` -> broker runs OPTIONS preflight,
        // server returns 403 -> BLOCKED before POST ever reaches server!
        let bad_post = IpcNetRequest {
            method: "POST".into(),
            url: "https://mail.google.com/deny-preflight".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: Some(b"{\"delete\":true}".to_vec()),
            cache_mode: 3,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: true,
            timeout_ms: Some(5000),
            priority: 1,
            initiator: None,
            navigation: false,
            destination: encode_destination(Destination::Fetch),
        };
        assert!(matches!(call(&BrokerRequest::NetFetch(bad_post)), BrokerResponse::NetFetch(Err(IpcNetError::Blocked))));
        assert!(saw_preflight.load(Ordering::SeqCst), "broker must send OPTIONS preflight");
        assert!(!saw_denied_mutation.load(Ordering::SeqCst), "denied credentialed POST must NEVER reach target server");

        // 2. Credentialed DELETE -> blocked before DELETE reaches server.
        let bad_del = IpcNetRequest {
            method: "DELETE".into(),
            url: "https://mail.google.com/deny-preflight".into(),
            headers: vec![],
            body: None,
            cache_mode: 3,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: true,
            timeout_ms: Some(5000),
            priority: 1,
            initiator: None,
            navigation: false,
            destination: encode_destination(Destination::Fetch),
        };
        assert!(matches!(call(&BrokerRequest::NetFetch(bad_del)), BrokerResponse::NetFetch(Err(IpcNetError::Blocked))));
        assert!(!saw_denied_mutation.load(Ordering::SeqCst), "denied credentialed DELETE must NEVER reach target server");

        // 3. Cross-site Destination::Fetch with credentials == true and ACAO: * MUST be blocked.
        let wildcard_get = IpcNetRequest {
            method: "GET".into(),
            url: "https://mail.google.com/wildcard".into(),
            headers: vec![],
            body: None,
            cache_mode: 3,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: true,
            timeout_ms: Some(5000),
            priority: 1,
            initiator: None,
            navigation: false,
            destination: encode_destination(Destination::Fetch),
        };
        assert!(matches!(call(&BrokerRequest::NetFetch(wildcard_get)), BrokerResponse::NetFetch(Err(IpcNetError::Blocked))));

        // 4. Legitimate CORS-approved credentialed POST succeeds (and Set-Cookie is stripped).
        let ok_post = IpcNetRequest {
            method: "POST".into(),
            url: "https://mail.google.com/allow-cred".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("X-Requested-With".into(), "XMLHttpRequest".into()),
            ],
            body: Some(b"{}".to_vec()),
            cache_mode: 3,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: true,
            timeout_ms: Some(5000),
            priority: 1,
            initiator: None,
            navigation: false,
            destination: encode_destination(Destination::Fetch),
        };
        match call(&BrokerRequest::NetFetch(ok_post)) {
            BrokerResponse::NetFetch(Ok(r)) => {
                assert_eq!(r.body, b"{\"ok\":true}");
                assert!(!r.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("set-cookie")));
            }
            other => panic!("expected CORS-approved POST to succeed, got {other:?}"),
        }

        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    fn compromised_renderer_net_stream_start_buffers_orb_prefix_and_blocks_xssi() {
        let mock = MockNetBroker {
            on_req: Box::new(|req| {
                let body: &[u8] = match req.url.path() {
                    "/xssi" => b")]}'\n{\"gmail\":\"TOP_SECRET_THREAD\"}",
                    "/json-plain" => b"  {\"balance\":99999}",
                    "/safe-stream" => b"hello world streamed payload 0123456789",
                    _ => b"not found",
                };
                let mut h = Headers::new();
                h.push("Content-Type", "text/plain");
                h.push("Content-Length", body.len().to_string());
                Ok(Response {
                    url: req.url.clone(),
                    status: 200,
                    reason: "OK".into(),
                    headers: h,
                    body: body.to_vec(),
                })
            }),
        };

        let site_a = Url::parse("https://evil.example/").unwrap();
        let (renderer_tx, _ctx, broker_thread) = spawn_test_broker(
            Arc::new(Client::with_broker(Arc::new(mock))),
            SiteKey::from_url(&site_a),
            crate::containers::ContainerId::Default,
            Some("https://evil.example".into()),
        );
        let call = |req: &BrokerRequest| -> BrokerResponse {
            let raw = renderer_tx.call(tags::BROKER_RPC, &req.to_bytes()).unwrap();
            BrokerResponse::from_bytes(&raw).unwrap()
        };
        let mk_stream = |path: &str| IpcNetRequest {
            method: "GET".into(),
            url: format!("https://mail.google.com{path}"),
            headers: vec![],
            body: None,
            cache_mode: 3,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: false,
            timeout_ms: Some(5000),
            priority: 1,
            initiator: None,
            navigation: false,
            destination: encode_destination(Destination::Media),
        };

        // Cross-site text/plain streams containing XSSI or JSON are blocked BEFORE any bytes leave the broker.
        assert!(matches!(
            call(&BrokerRequest::NetStreamStart(mk_stream("/xssi"))),
            BrokerResponse::NetStreamStart(Err(IpcNetError::Blocked))
        ));
        assert!(matches!(
            call(&BrokerRequest::NetStreamStart(mk_stream("/json-plain"))),
            BrokerResponse::NetStreamStart(Err(IpcNetError::Blocked))
        ));

        // Safe plain stream succeeds AND returns every byte including the pre-sniffed prefix!
        let sid = match call(&BrokerRequest::NetStreamStart(mk_stream("/safe-stream"))) {
            BrokerResponse::NetStreamStart(Ok(head)) => head.stream_id,
            other => panic!("expected safe stream to start, got {other:?}"),
        };
        let mut received = Vec::new();
        loop {
            match call(&BrokerRequest::NetStreamRead { stream_id: sid, max_bytes: 16 }) {
                BrokerResponse::NetStreamChunk(Ok(chunk)) if !chunk.is_empty() => received.extend_from_slice(&chunk),
                BrokerResponse::NetStreamChunk(Ok(_)) => break,
                other => panic!("unexpected stream read: {other:?}"),
            }
        }
        assert_eq!(received, b"hello world streamed payload 0123456789");

        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    fn compromised_renderer_oopif_framing_blocked_and_cross_site_input_denied() {
        let mock = MockNetBroker {
            on_req: Box::new(|req| {
                let mut h = Headers::new();
                h.push("Content-Type", "text/html");
                match req.url.path() {
                    "/xfo-deny" => h.push("X-Frame-Options", "DENY"),
                    "/xfo-sameorigin" => h.push("X-Frame-Options", "SAMEORIGIN"),
                    "/csp-none" => h.push("Content-Security-Policy", "frame-ancestors 'none'"),
                    "/csp-self" => h.push("Content-Security-Policy", "frame-ancestors 'self'"),
                    _ => {}
                }
                Ok(Response {
                    url: req.url.clone(),
                    status: 200,
                    reason: "OK".into(),
                    headers: h,
                    body: b"<html><body>secret inbox</body></html>".to_vec(),
                })
            }),
        };

        let site_a = Url::parse("https://mail.google.com/mail/u/0/").unwrap();
        let (renderer_tx, ctx, broker_thread) = spawn_test_broker(
            Arc::new(Client::with_broker(Arc::new(mock))),
            SiteKey::from_url(&site_a),
            crate::containers::ContainerId::Default,
            Some("https://mail.google.com".into()),
        );
        let call = |req: &BrokerRequest| -> BrokerResponse {
            let raw = renderer_tx.call(tags::BROKER_RPC, &req.to_bytes()).unwrap();
            BrokerResponse::from_bytes(&raw).unwrap()
        };

        // 1. Cross-site OOPIF spawn against XFO/CSP-protected targets MUST be blocked in broker.
        for path in ["/xfo-deny", "/xfo-sameorigin", "/csp-none", "/csp-self"] {
            let resp = call(&BrokerRequest::OopifSpawn {
                url: format!("https://victim.example{path}"),
                width: 400,
                height: 300,
                scripts: true,
                name: "victim".into(),
            });
            assert!(
                matches!(resp, BrokerResponse::OopifSpawned(Err(ref msg)) if msg.contains("framing blocked")),
                "expected framing block for {path}, got {resp:?}"
            );
        }

        // 2. Cross-site OOPIF synthetic input (OopifClick, OopifWheel, OopifKey) MUST be blocked,
        // while OopifPostMessage delivers the exact browser-verified origin (`https://mail.google.com`),
        // NOT eTLD+1 (`https://google.com`)!
        let (child_end, parent_end) = transport_pair();
        let (child_tx, _child_rx_unused) = start_channel(parent_end, "oopif-child-tx").unwrap();
        let (_child_back_tx, child_rx) = start_channel(child_end, "oopif-child-rx").unwrap();
        ctx.oopifs.lock().unwrap().insert(
            77,
            BrokerOopif { host: None, tx: child_tx, cross_site: true },
        );

        let _ = call(&BrokerRequest::OopifClick { frame_id: 77, x: 10.0, y: 20.0 });
        let _ = call(&BrokerRequest::OopifWheel { frame_id: 77, dy: 40.0 });
        let _ = call(&BrokerRequest::OopifKey { frame_id: 77, kind: 0, text: "x".into() });
        let _ = call(&BrokerRequest::OopifPostMessage {
            frame_id: 77,
            json: "\"ping\"".into(),
            buffers: vec![],
            source_name: None,
        });

        // The ONLY message received by the cross-site OOPIF must be DeliverPostMessage with exact origin!
        let msg = child_rx.recv_timeout(Duration::from_secs(2)).expect("postMessage delivered");
        match msg {
            Incoming::Push { tag: tags::BROWSER_TO_RENDERER, payload, .. } => {
                match BrowserToRenderer::from_bytes(&payload).unwrap() {
                    BrowserToRenderer::DeliverPostMessage { origin, json, .. } => {
                        assert_eq!(origin, "https://mail.google.com", "must deliver exact committed origin, not eTLD+1");
                        assert_eq!(json, "\"ping\"");
                    }
                    other => panic!("cross-site OOPIF received forbidden input message: {other:?}"),
                }
            }
            _ => panic!("unexpected IPC message variant"),
        }
        assert!(child_rx.recv_timeout(Duration::from_millis(50)).is_err(), "no extra input messages allowed");

        // 3. Same-site OOPIF still receives input cleanly.
        let (same_child, same_parent) = transport_pair();
        let (same_tx, _) = start_channel(same_parent, "oopif-same-tx").unwrap();
        let (_, same_rx) = start_channel(same_child, "oopif-same-rx").unwrap();
        ctx.oopifs.lock().unwrap().insert(
            78,
            BrokerOopif { host: None, tx: same_tx, cross_site: false },
        );
        let _ = call(&BrokerRequest::OopifClick { frame_id: 78, x: 5.0, y: 6.0 });
        let same_msg = same_rx.recv_timeout(Duration::from_secs(2)).expect("same-site click delivered");
        match same_msg {
            Incoming::Push { payload, .. } => {
                assert!(matches!(BrowserToRenderer::from_bytes(&payload).unwrap(), BrowserToRenderer::Click { .. }));
            }
            _ => panic!("unexpected IPC message variant for same-site OOPIF"),
        }

        // 4. Forged out-of-lock committed_origin falls back to SiteKey::origin_string.
        *ctx.committed_origin.lock().unwrap() = Some("https://evil.example".into());
        assert_eq!(ctx.verified_origin().as_deref(), Some("https://google.com"));

        ctx.oopifs.lock().unwrap().clear();
        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    fn compromised_renderer_container_storage_isolates_local_storage_and_idb() {
        let origin = "https://container-iso-test.example";
        let url = Url::parse(&format!("{origin}/")).unwrap();
        let lock = SiteKey::from_url(&url);

        let (work_tx, _work_ctx, work_thr) = spawn_test_broker(
            Arc::new(Client::new()),
            lock.clone(),
            crate::containers::ContainerId::Work,
            Some(origin.into()),
        );
        let (pers_tx, _pers_ctx, pers_thr) = spawn_test_broker(
            Arc::new(Client::new()),
            lock.clone(),
            crate::containers::ContainerId::Personal,
            Some(origin.into()),
        );
        let (def_tx, _def_ctx, def_thr) = spawn_test_broker(
            Arc::new(Client::new()),
            lock,
            crate::containers::ContainerId::Default,
            Some(origin.into()),
        );
        let call = |tx: &IpcSender, req: &BrokerRequest| -> BrokerResponse {
            let raw = tx.call(tags::BROKER_RPC, &req.to_bytes()).unwrap();
            BrokerResponse::from_bytes(&raw).unwrap()
        };

        // Write secret into Work container's localStorage & IndexedDB.
        let _ = call(&work_tx, &BrokerRequest::LocalStorageSet {
            origin: origin.into(),
            key: "corp_token".into(),
            value: "WORK_SECRET_777".into(),
        });
        let _ = call(&work_tx, &BrokerRequest::IndexedDbPut {
            origin: origin.into(),
            name: "corp_db".into(),
            json: "{\"secret\":\"WORK_IDB\"}".into(),
            buffers: vec![],
            base: u64::MAX,
            snapshot: true,
            version: 1,
        });

        // Work container reads its own data back.
        match call(&work_tx, &BrokerRequest::LocalStorageGetAll { origin: origin.into() }) {
            BrokerResponse::LocalStorageEntries(v) => {
                assert!(v.iter().any(|(k, val)| k == "corp_token" && val == "WORK_SECRET_777"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(matches!(
            call(&work_tx, &BrokerRequest::IndexedDbGet { origin: origin.into(), name: "corp_db".into(), have: 0 }),
            BrokerResponse::IndexedDbValue(Some(_))
        ));

        // Personal and Default containers on the SAME origin MUST NOT see Work's localStorage or IndexedDB!
        for (name, tx) in [("Personal", &pers_tx), ("Default", &def_tx)] {
            match call(tx, &BrokerRequest::LocalStorageGetAll { origin: origin.into() }) {
                BrokerResponse::LocalStorageEntries(v) => {
                    assert!(
                        !v.iter().any(|(k, _)| k == "corp_token"),
                        "{name} container leaked Work localStorage: {v:?}"
                    );
                }
                other => panic!("unexpected: {other:?}"),
            }
            assert_eq!(
                call(tx, &BrokerRequest::IndexedDbGet { origin: origin.into(), name: "corp_db".into(), have: 0 }),
                BrokerResponse::IndexedDbValue(None),
                "{name} container leaked Work IndexedDB"
            );
        }

        work_tx.shutdown();
        pers_tx.shutdown();
        def_tx.shutdown();
        let _ = work_thr.join();
        let _ = pers_thr.join();
        let _ = def_thr.join();
    }

    #[test]
    fn compromised_renderer_a11y_push_bounds_nodes_and_breaks_cycles() {
        let surface = Arc::new(Mutex::new(RemoteSurface::new()));
        let received: Arc<Mutex<Option<(String, Vec<slop_ipc::A11ySnapshotNode>)>>> = Arc::default();
        let rec_cb = Arc::clone(&received);
        let on_event: Arc<dyn Fn(HostEvent) + Send + Sync> = Arc::new(move |ev| {
            if let HostEvent::A11yTreeUpdated { title, nodes, .. } = ev {
                *rec_cb.lock().unwrap() = Some((title, nodes));
            }
        });

        let mut malicious_nodes = Vec::with_capacity(crate::a11y::MAX_IPC_A11Y_NODES + 200);
        for i in 0..(crate::a11y::MAX_IPC_A11Y_NODES as u64 + 200) {
            let parent = if i == 0 { Some(1) } else if i == 1 { Some(0) } else { None };
            malicious_nodes.push(slop_ipc::A11ySnapshotNode {
                dom_node: i,
                parent_dom_node: parent,
                role: 7,
                heading_level: 0,
                flags: 0,
                x: 0.0,
                y: 0.0,
                w: 10.0,
                h: 10.0,
                name: "A".repeat(4000),
                value: "B".repeat(4000),
                description: "C".repeat(4000),
            });
        }
        handle_renderer_push(
            RendererToBrowser::A11yTreeUpdated {
                navigation_id: 1,
                title: "T".repeat(4000),
                focus_node: Some(0),
                nodes: malicious_nodes,
            },
            #[cfg(unix)]
            None,
            #[cfg(windows)]
            0,
            &surface,
            &on_event,
        );

        let (title, nodes) = received.lock().unwrap().take().expect("sanitized a11y event emitted");
        assert_eq!(title.chars().count(), crate::a11y::MAX_IPC_A11Y_STR_CHARS);
        assert_eq!(nodes.len(), crate::a11y::MAX_IPC_A11Y_NODES);
        assert_eq!(nodes[0].name.chars().count(), crate::a11y::MAX_IPC_A11Y_STR_CHARS);
        assert!(
            !(nodes[0].parent_dom_node == Some(1) && nodes[1].parent_dom_node == Some(0)),
            "cycle between nodes 0 and 1 must be broken"
        );
    }

    #[test]
    fn compromised_renderer_fetch_concurrency_cap_enforced() {
        let site_a = Url::parse("https://evil.example/").unwrap();
        let (renderer_tx, ctx, broker_thread) = spawn_test_broker(
            Arc::new(Client::new()),
            SiteKey::from_url(&site_a),
            crate::containers::ContainerId::Default,
            Some("https://evil.example".into()),
        );
        // Saturate the per-renderer in-flight fetch semaphore.
        ctx.in_flight_fetches.store(MAX_IN_FLIGHT_FETCHES, Ordering::SeqCst);
        let req = IpcNetRequest {
            method: "GET".into(),
            url: "https://evil.example/flood".into(),
            headers: vec![],
            body: None,
            cache_mode: 0,
            redirect_mode: 0,
            referrer: None,
            referrer_policy: 6,
            credentials: false,
            timeout_ms: None,
            priority: 1,
            initiator: None,
            navigation: false,
            destination: encode_destination(Destination::Fetch),
        };
        let raw = renderer_tx.call(tags::BROKER_RPC, &BrokerRequest::NetFetch(req).to_bytes()).unwrap();
        assert!(matches!(
            BrokerResponse::from_bytes(&raw).unwrap(),
            BrokerResponse::NetFetch(Err(IpcNetError::Protocol(ref msg))) if msg.contains("too many concurrent fetches")
        ));
        ctx.in_flight_fetches.store(0, Ordering::SeqCst);
        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    fn compromised_renderer_webauthn_rejects_cross_site_rpid_and_insecure_origin() {
        let evil = Url::parse("https://evil.example/").unwrap();
        let (renderer_tx, _ctx, broker_thread) = spawn_test_broker(
            Arc::new(Client::new()),
            SiteKey::from_url(&evil),
            crate::containers::ContainerId::Default,
            Some("https://evil.example".into()),
        );
        // 1. Compromised renderer tries to claim rpId = "google.com" from https://evil.example.
        let req_cross = IpcWebAuthnGetRequest {
            rp_id: Some("google.com".into()),
            challenge: vec![1, 2, 3, 4],
            allow_credentials: vec![],
            timeout_ms: 5000,
            user_verification: 1,
            cross_origin: false,
        };
        let raw = renderer_tx.call(tags::BROKER_RPC, &BrokerRequest::WebAuthnGet(req_cross).to_bytes()).unwrap();
        assert!(matches!(
            BrokerResponse::from_bytes(&raw).unwrap(),
            BrokerResponse::WebAuthnAssertion(Err(ref e)) if e.name == "SecurityError"
        ));

        // 2. Compromised renderer tries a Public Suffix rpId ("co.uk").
        let req_psl = IpcWebAuthnMakeRequest {
            rp_id: Some("co.uk".into()),
            rp_name: "Evil".into(),
            user_id: vec![1],
            user_name: "u".into(),
            user_display_name: "U".into(),
            challenge: vec![9, 9, 9, 9],
            pub_key_cred_params: vec![-7],
            exclude_credentials: vec![],
            timeout_ms: 5000,
            user_verification: 1,
            resident_key: 1,
            attestation: 0,
            cross_origin: false,
        };
        let raw = renderer_tx.call(tags::BROKER_RPC, &BrokerRequest::WebAuthnCreate(req_psl).to_bytes()).unwrap();
        assert!(matches!(
            BrokerResponse::from_bytes(&raw).unwrap(),
            BrokerResponse::WebAuthnCreated(Err(ref e)) if e.name == "SecurityError"
        ));

        renderer_tx.shutdown();
        let _ = broker_thread.join();

        // 3. Insecure http:// (non-loopback) origin must be rejected with SecurityError.
        let http_site = Url::parse("http://insecure.example/").unwrap();
        let (http_tx, _http_ctx, http_thread) = spawn_test_broker(
            Arc::new(Client::new()),
            SiteKey::from_url(&http_site),
            crate::containers::ContainerId::Default,
            Some("http://insecure.example".into()),
        );
        let req_http = IpcWebAuthnGetRequest {
            rp_id: Some("insecure.example".into()),
            challenge: vec![1, 2, 3, 4],
            allow_credentials: vec![],
            timeout_ms: 5000,
            user_verification: 1,
            cross_origin: false,
        };
        let raw = http_tx.call(tags::BROKER_RPC, &BrokerRequest::WebAuthnGet(req_http).to_bytes()).unwrap();
        assert!(matches!(
            BrokerResponse::from_bytes(&raw).unwrap(),
            BrokerResponse::WebAuthnAssertion(Err(ref e)) if e.name == "SecurityError"
        ));
        http_tx.shutdown();
        let _ = http_thread.join();
    }

    #[test]
    fn cross_tab_broker_enforces_origin_container_and_opener_linkage() {
        let broker = CrossTabBroker::new();
        let mk_peer = |name: &str| {
            let (t_browser, t_renderer) = transport_pair();
            let (tx, _brx) = start_channel(t_browser, &format!("test-{name}-b")).unwrap();
            let (rtx, rx) = start_channel(t_renderer, &format!("test-{name}-r")).unwrap();
            (tx, rtx, rx)
        };
        let (a_tx, a_rtx, a_rx) = mk_peer("a");
        let (b_tx, b_rtx, b_rx) = mk_peer("b");
        let (c_tx, c_rtx, c_rx) = mk_peer("c");
        let (d_tx, d_rtx, d_rx) = mk_peer("d");

        let recv_push = |rx: &mpsc::Receiver<Incoming>| -> BrowserToRenderer {
            match rx.recv_timeout(std::time::Duration::from_secs(2)).expect("expected push") {
                Incoming::Push { tag, payload, .. } => {
                    assert_eq!(tag, tags::BROWSER_TO_RENDERER);
                    BrowserToRenderer::from_bytes(&payload).unwrap()
                }
                _ => panic!("expected Incoming::Push"),
            }
        };

        let id_a = broker.allocate_window_id();
        let id_b = broker.allocate_window_id();
        let id_c = broker.allocate_window_id();
        let id_d = broker.allocate_window_id();

        let orig_a = Arc::new(Mutex::new(Some("https://app.example".to_string())));
        let orig_b = Arc::new(Mutex::new(Some("https://app.example".to_string())));
        let orig_c = Arc::new(Mutex::new(Some("https://evil.example".to_string())));
        let orig_d = Arc::new(Mutex::new(Some("https://app.example".to_string())));

        let lock_app = SiteKey::from_url(&Url::parse("https://app.example/").unwrap());
        let lock_evil = SiteKey::from_url(&Url::parse("https://evil.example/").unwrap());

        broker.register(id_a, a_tx.clone(), crate::containers::ContainerId::Default, orig_a, lock_app.clone());
        broker.register(id_b, b_tx.clone(), crate::containers::ContainerId::Default, orig_b, lock_app.clone());
        broker.register(id_c, c_tx.clone(), crate::containers::ContainerId::Default, orig_c, lock_evil);
        broker.register(id_d, d_tx.clone(), crate::containers::ContainerId::Work, orig_d, lock_app);

        // 1. BroadcastChannel from A delivers ONLY to same-origin + same-container peer B.
        assert_eq!(broker.broadcast_post(id_a, "sync", "\"hi\"", &[]), 1);
        assert!(matches!(
            recv_push(&b_rx),
            BrowserToRenderer::BroadcastDeliver { ref channel, ref origin, ref json, .. }
                if channel == "sync" && origin == "https://app.example" && json == "\"hi\""
        ));
        std::thread::sleep(std::time::Duration::from_millis(30));
        // A (sender), C (cross-origin), and D (cross-container) must not receive anything.
        assert!(a_rx.try_recv().is_err());
        assert!(c_rx.try_recv().is_err());
        assert!(d_rx.try_recv().is_err());

        // 2. Unlinked window_post_message is rejected.
        assert!(!broker.window_post_message(id_a, id_c, "*", "\"nope\"", &[]));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(c_rx.try_recv().is_err());

        // 3. Link A (opener) <-> C (cross-origin popup in same container).
        assert!(broker.link_opener_popup(id_a, id_c));
        assert!(broker.is_linked(id_a, id_c));
        assert!(broker.is_linked(id_c, id_a));
        // link_opener_popup notifies popup C of its opener.
        assert!(matches!(
            recv_push(&c_rx),
            BrowserToRenderer::SetWindowOpener { opener_window_id } if opener_window_id == id_a
        ));

        // Wrong targetOrigin is rejected by the browser broker.
        assert!(!broker.window_post_message(id_a, id_c, "https://wrong.example", "\"secret\"", &[]));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(c_rx.try_recv().is_err());

        // Matching targetOrigin succeeds and carries the browser-verified sender origin.
        assert!(broker.window_post_message(id_a, id_c, "https://evil.example", "\"ok\"", &[]));
        assert!(matches!(
            recv_push(&c_rx),
            BrowserToRenderer::WindowMessage { source_window_id, ref origin, ref target_origin, ref json, .. }
                if source_window_id == id_a
                    && origin == "https://app.example"
                    && target_origin == "https://evil.example"
                    && json == "\"ok\""
        ));

        // Cross-container link_opener_popup and window_post_message are rejected.
        assert!(!broker.link_opener_popup(id_a, id_d));
        assert!(!broker.window_post_message(id_a, id_d, "*", "\"leak\"", &[]));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(d_rx.try_recv().is_err());

        // 4. Unregistering C notifies its linked opener A with WindowClosed.
        broker.unregister(id_c);
        assert!(matches!(
            recv_push(&a_rx),
            BrowserToRenderer::WindowClosed { window_id } if window_id == id_c
        ));

        for tx in [a_tx, a_rtx, b_tx, b_rtx, c_tx, c_rtx, d_tx, d_rtx] {
            tx.shutdown();
        }
    }

    #[test]
    fn broker_window_open_blocks_disallowed_schemes_and_links_popups() {
        let site = Url::parse("https://opener.example/").unwrap();
        let (renderer_tx, ctx, broker_thread) = spawn_test_broker(
            Arc::new(Client::new()),
            SiteKey::from_url(&site),
            crate::containers::ContainerId::Default,
            Some("https://opener.example".into()),
        );

        // 1. Disallowed schemes (file:, javascript:) are rejected.
        for bad_url in ["file:///etc/passwd", "javascript:alert(1)"] {
            let raw = renderer_tx
                .call(
                    tags::BROKER_RPC,
                    &BrokerRequest::WindowOpen {
                        url: bad_url.into(),
                        target: "_blank".into(),
                        noopener: false,
                        noreferrer: false,
                    }
                    .to_bytes(),
                )
                .unwrap();
            assert!(matches!(
                BrokerResponse::from_bytes(&raw).unwrap(),
                BrokerResponse::WindowOpened(Err(_))
            ));
        }

        // 2. Normal https:// popup allocates a positive window_id and links opener <-> popup.
        let raw = renderer_tx
            .call(
                tags::BROKER_RPC,
                &BrokerRequest::WindowOpen {
                    url: "https://auth.example/login".into(),
                    target: "_blank".into(),
                    noopener: false,
                    noreferrer: false,
                }
                .to_bytes(),
            )
            .unwrap();
        let popup_id = match BrokerResponse::from_bytes(&raw).unwrap() {
            BrokerResponse::WindowOpened(Ok(id)) => id,
            other => panic!("expected WindowOpened(Ok(id)), got {other:?}"),
        };
        assert!(popup_id > 0);
        assert!(ctx.cross_tab.is_linked(ctx.window_id, popup_id));

        // 3. noopener popup returns 0 and is NOT linked to opener.
        let raw = renderer_tx
            .call(
                tags::BROKER_RPC,
                &BrokerRequest::WindowOpen {
                    url: "https://external.example/".into(),
                    target: "_blank".into(),
                    noopener: true,
                    noreferrer: false,
                }
                .to_bytes(),
            )
            .unwrap();
        assert!(matches!(
            BrokerResponse::from_bytes(&raw).unwrap(),
            BrokerResponse::WindowOpened(Ok(0))
        ));

        renderer_tx.shutdown();
        let _ = broker_thread.join();
    }

    #[test]
    fn remote_surface_blit_oopif_to_canvas_respects_clip_and_bounds() {
        let mut child_shm = ShmRegion::create(4 * 4 * 4).unwrap();
        // Fill child 4x4 BGRA framebuffer with solid red (B=0, G=0, R=255, A=255).
        let child_bytes = child_shm.as_mut_slice();
        for px in child_bytes.chunks_exact_mut(4) {
            px.copy_from_slice(&[0, 0, 255, 255]);
        }
        let mut child = RemoteSurface::new();
        child.regions.insert(1, child_shm);
        child.active_shm_id = Some(1);
        child.width = 4;
        child.height = 4;
        child.generation = 1;

        // Parent canvas is 10x10 filled with solid background color.
        let bg = 0xFF112233u32;
        let mut canvas = Canvas::new(10, 10);
        canvas.pixels.fill(bg);
        // Draw child at rect [2, 2, 4, 4] clipped to [3, 3, 2, 2] -> only (3..5, 3..5) should change.
        assert!(child.blit_oopif_to_canvas(&mut canvas, 0, [2, 2, 4, 4], [3, 3, 2, 2]));
        for y in 0..10 {
            for x in 0..10 {
                let p = canvas.pixels[y * 10 + x];
                if (3..5).contains(&x) && (3..5).contains(&y) {
                    assert_eq!(p, 0xFFFF0000, "pixel ({x},{y}) inside clip should be red");
                } else {
                    assert_eq!(p, bg, "pixel ({x},{y}) outside clip should be untouched");
                }
            }
        }
    }

    #[test]
    fn navigator_service_worker_enforces_secure_context_and_same_origin() {
        // 1. Secure context (https://): serviceWorker exists, getRegistrations -> [],
        //    cross-origin register -> SecurityError, same-origin register -> NotSupportedError.
        let https_url = Url::parse("https://app.example/page").unwrap();
        let mut host = crate::script::ScriptHost::new(
            slop_html::parse("<title>sw</title>"),
            &https_url,
            &https_url,
            Arc::new(Client::new()),
            (800.0, 600.0),
        );
        let _ = host.eval_string(
            r#"
            globalThis.__swOut = 'pending';
            (async () => {
                const sw = navigator.serviceWorker;
                if (!sw || typeof sw.register !== 'function') { globalThis.__swOut = 'missing'; return; }
                const reg = await sw.getRegistration();
                const regs = await sw.getRegistrations();
                let crossErr = '';
                try { await sw.register('https://evil.example/sw.js'); } catch (e) { crossErr = e.name; }
                let sameErr = '';
                try { await sw.register('/sw.js'); } catch (e) { sameErr = e.name; }
                globalThis.__swOut = [reg === undefined, Array.isArray(regs) && regs.length === 0, crossErr, sameErr].join('|');
            })();
            "#,
        );
        let res = host.eval_string("globalThis.__swOut").unwrap_or_default();
        assert_eq!(res, "true|true|SecurityError|NotSupportedError");

        // 2. Insecure context (http://example.com): navigator.serviceWorker must be undefined.
        let http_url = Url::parse("http://insecure.example/page").unwrap();
        let mut http_host = crate::script::ScriptHost::new(
            slop_html::parse("<title>sw-http</title>"),
            &http_url,
            &http_url,
            Arc::new(Client::new()),
            (800.0, 600.0),
        );
        let insecure_res = http_host.eval_string("String(navigator.serviceWorker)").unwrap_or_default();
        assert_eq!(insecure_res, "undefined");
    }
}
