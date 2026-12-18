//! A small read-only HTTP interface for looking at a running browser from
//! outside it (a developer, or an agent helping one): what the window shows,
//! its console and network log, the browser's log, and events as they
//! happen. Off unless started with `--debug-port [N]` or `SLOP_DEBUG_PORT`.
//!
//! It listens on 127.0.0.1 only and answers only requests that carry the
//! key written to `debug-port.json` in the profile (a random 128-bit value,
//! new for every start), as `Authorization: Bearer <key>` or `?key=<key>`.
//! The `Host` header must name the loopback address, so a web page cannot
//! reach it by rebinding a domain name to 127.0.0.1. Without
//! `--debug-control` nothing here changes the browser; with it, only POST
//! requests do (so a link or an image cannot).
//!
//! | Path | Answer |
//! |---|---|
//! | `/` | this list, as text |
//! | `/state` | the shown page and window as JSON (the bug report's facts) and the tabs |
//! | `/console?last=N` | the shown page's console, last N lines (default 200) |
//! | `/network?last=N` | requests since the shown page's load began, as TSV |
//! | `/screenshot` | the window as PNG, as last painted |
//! | `/dom` | the document as it is now, as markup (also out-of-process) |
//! | `/text` | the page's text as laid out (also out-of-process) |
//! | `/tree` | the indented DOM tree with element border boxes |
//! | `/layout[?filter=S]` | layout boxes and scrollers as TSV, optionally filtered by element description |
//! | `/items[?last=N]` | display list items in paint order |
//! | `/styles[?filter=S]` | computed styles (filter by node id or element description) |
//! | `/memory` | browser and renderer memory breakdown (RSS, DOM, images, canvas, shm) as JSON |
//! | `/elements?all=1&json=1` | the page's controls, numbered, with roles, names and where to click them (`elements.js`) |
//! | `/log?last=N` | the browser's log, last N lines (default 300) |
//! | `/events?since=S&wait=W` | events after number S (JSON lines), waiting up to W seconds (max 60) for one |
//!
//! With `--debug-control` (or `SLOP_DEBUG_CONTROL=1`) as well, these POST
//! requests steer the window, through the same code as the mouse and
//! keyboard (synthetic window events, or the renderer's key messages):
//!
//! | Path | Does |
//! |---|---|
//! | `/navigate?url=U` | go to U (as typed in the address bar: words search) |
//! | `/reload`, `/back`, `/forward` | as the toolbar buttons |
//! | `/tab/new?url=U`, `/tab/select?n=N` | open a tab (shown), show tab N (from 1) |
//! | `/click?x=X&y=Y&button=left` | move the mouse to window pixel X,Y (as in `/screenshot`) and click |
//! | `/click?element=N&name=T&force=1` | click control N of `/elements` (scrolled into view first); `name`: refuse unless its name contains T |
//! | `/move?x=X&y=Y` | only move the mouse there (hover) |
//! | `/scroll?lines=N&x=X&y=Y` | turn the wheel N lines (positive: down) over X,Y |
//! | `/type?text=T` | type T into what has focus |
//! | `/key?key=K[&ctrl=1&shift=1&alt=1]` | press and release a named key (`Enter`, `Tab`, `Escape`, `F11`, `ArrowDown`, …) or one character |
//! | `/eval?timeout=S` | run the body as script in the page, answer with its value as JSON (promises are awaited) |
//! | `/bugreport[?desc=T]` | write a bug-report folder to the profile (with renderer DOM/layout too) and return its path |
//!
//! Requests that need the window's state are answered on the window's
//! thread ([`crate::UserEvent::Debug`]); `/log` and `/events` are not, so
//! they still answer while the window hangs.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use winit::event_loop::EventLoopProxy;

/// The port used when `--debug-port` names none.
pub const DEFAULT_PORT: u16 = 9333;
/// How long a question to the window may take before it is given up.
const WINDOW_TIMEOUT: Duration = Duration::from_secs(10);

/// What the window is asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum Query {
    State,
    Console { last: usize },
    Network { last: usize },
    Screenshot { rect: Option<[u32; 4]> },
    Dom,
    Text,
    Tree,
    Layout { filter: Option<String> },
    Items { last: Option<usize> },
    Styles { filter: Option<String> },
    Memory,
    /// Structured renderer + script-thread performance & paint-only diagnostics (JSON).
    Perf { reset: bool },
    /// Saved password metadata (redacted — never includes plaintext passwords).
    Passwords,
    /// Composed accessibility tree (chrome + active document, passwords masked) as JSON.
    A11y,
    /// The page's controls (`elements.js`): with those out of view too, as JSON.
    Elements { all: bool, json: bool },
    // Control (`--debug-control`, POST only).
    Navigate { url: String },
    Reload,
    Back,
    Forward,
    NewTab { url: Option<String> },
    SelectTab { n: usize },
    Click { x: f64, y: f64, button: String },
    Move { x: f64, y: f64 },
    Scroll { lines: f32, cols: f32, at: Option<(f64, f64)> },
    Type { text: String },
    Key { key: String, modifiers: u8 },
    Eval { code: String },
    BugReport { desc: String },
    /// Where to click control `n` of `/elements` (scrolling it into view):
    /// answers `x y\tdescription` or `error: …` as text.
    Pick { n: usize, name: Option<String>, force: bool },
}

/// Pending IPC inspection requests (`BrowserToRenderer::DebugInspect` →
/// `RendererToBrowser::DebugInspectResult`), keyed by sequence id.
type InspectHandler = Box<dyn FnOnce(String, Vec<u8>) + Send>;
static INSPECTS: std::sync::Mutex<Vec<(u64, InspectHandler)>> = std::sync::Mutex::new(Vec::new());
static INSPECT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn static_content_type(ct: &str) -> &'static str {
    if ct.starts_with("text/html") {
        "text/html; charset=utf-8"
    } else if ct.starts_with("application/json") {
        "application/json; charset=utf-8"
    } else if ct.starts_with("image/png") {
        "image/png"
    } else if ct.starts_with("application/octet-stream") {
        "application/octet-stream"
    } else {
        "text/plain; charset=utf-8"
    }
}

/// Register a custom callback for an out-of-process `DebugInspect` reply.
pub(crate) fn register_inspect_with(handler: InspectHandler) -> u64 {
    let id = INSPECT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut list = INSPECTS.lock().unwrap_or_else(|e| e.into_inner());
    if list.len() >= 32 {
        let _ = list.remove(0);
    }
    list.push((id, handler));
    id
}

/// Register a direct HTTP reply channel for an out-of-process `DebugInspect`.
pub(crate) fn register_inspect(reply: mpsc::Sender<Reply>) -> u64 {
    register_inspect_with(Box::new(move |ct, body| {
        let _ = reply.send(Reply { content_type: static_content_type(&ct), body });
    }))
}

/// Deliver a renderer's `DebugInspectResult` to the waiting debug request.
pub(crate) fn complete_inspect(id: u64, content_type: String, body: Vec<u8>) {
    let handler = {
        let mut list = INSPECTS.lock().unwrap_or_else(|e| e.into_inner());
        list.iter().position(|(i, _)| *i == id).map(|pos| list.remove(pos).1)
    };
    if let Some(handler) = handler {
        handler(content_type, body);
    }
}

/// Answers to `/eval` waiting for the page's console: marker → where to send it.
/// The kind is `None` for `/eval`, or the content type for a script whose
/// value is a string to answer as it is (`/elements`).
static EVALS: std::sync::Mutex<Vec<(String, mpsc::Sender<Reply>, Option<&'static str>)>> = std::sync::Mutex::new(Vec::new());
static EVAL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Script that runs `code` (indirect eval: as a global script), awaits a
/// promise it gives, and prints the value as JSON after a marker that
/// [`take_eval_results`] looks for in the console.
pub fn eval_wrapper(code: &str, reply: mpsc::Sender<Reply>) -> String {
    script_wrapper(code, reply, None)
}

/// [`eval_wrapper`], answering a string value as it is, with this content type.
fn script_wrapper(code: &str, reply: mpsc::Sender<Reply>, raw: Option<&'static str>) -> String {
    let marker = format!("\u{2063}slop-eval-{}-{}:", std::process::id(), EVAL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let mut evals = EVALS.lock().unwrap_or_else(|e| e.into_inner());
    // Answers that never came (the page went away, the script never
    // settled) are given up on after the newest 32.
    if evals.len() >= 32 {
        evals.remove(0);
    }
    evals.push((marker.clone(), reply, raw));
    drop(evals);
    format!(
        "/*slop-eval*/(() => {{ const __emit = globalThis.__slopEvalOut; delete globalThis.__slopEvalOut; const m = {m}; \
         const out = (ok, v) => {{ let j; try {{ j = JSON.stringify(v); }} catch (e) {{}} \
         if (j === undefined) j = JSON.stringify(v === undefined ? null : String(v)); \
         const line = m + (ok ? 'ok ' : 'err ') + j; if (typeof __emit === 'function') __emit(line); else console.log(line); }}; \
         const fail = e => out(false, e && e.stack ? String(e.stack) : String(e)); \
         try {{ Promise.resolve((0, eval)({c})).then(v => out(true, v), fail); }} catch (e) {{ fail(e); }} }})(); undefined",
        m = crate::diag::json(&marker),
        c = crate::diag::json(code),
    )
}

/// Take the answers to `/eval` out of console lines (so they do not
/// clutter the console) and send them on.
pub fn take_eval_results(lines: &mut Vec<String>) {
    let mut evals = EVALS.lock().unwrap_or_else(|e| e.into_inner());
    if evals.is_empty() {
        return;
    }
    lines.retain(|line| {
        let Some(i) = evals.iter().position(|(m, _, _)| line.contains(m.as_str())) else { return true };
        let (marker, reply, raw) = evals.remove(i);
        let rest = &line[line.find(marker.as_str()).unwrap_or(0) + marker.len()..];
        let (ok, value) = rest.split_once(' ').unwrap_or((rest, "null"));
        let answer = match raw {
            None => Reply::json(format!("{{\"ok\":{},\"value\":{}}}\n", ok == "ok", value.trim_end())),
            Some(content_type) => {
                let text = json_unquote(value.trim_end()).unwrap_or_else(|| value.trim_end().to_string());
                if ok == "ok" { Reply { content_type, body: text.into_bytes() } } else { Reply::text(format!("error: the script failed: {text}\n")) }
            }
        };
        let _ = reply.send(answer);
        false
    });
}

/// The string a JSON string literal stands for (`None` if it is not one).
fn json_unquote(s: &str) -> Option<String> {
    let body = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(i) = rest.find('\\') {
        out.push_str(&rest[..i]);
        let esc = &rest[i + 1..];
        let c = esc.chars().next()?;
        rest = &esc[c.len_utf8()..];
        match c {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'u' => {
                let unit = u32::from_str_radix(rest.get(..4)?, 16).ok()?;
                rest = &rest[4..];
                // A surrogate pair is two escapes.
                let low = rest.strip_prefix("\\u").and_then(|r| u32::from_str_radix(r.get(..4)?, 16).ok()).filter(|l| (0xDC00..0xE000).contains(l));
                match low {
                    Some(low) if (0xD800..0xDC00).contains(&unit) => {
                        rest = &rest[6..];
                        out.push(char::from_u32(0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00))?);
                    }
                    _ => out.push(char::from_u32(unit).unwrap_or('\u{FFFD}')),
                }
            }
            c => out.push(c),
        }
    }
    out.push_str(rest);
    Some(out)
}

/// The script behind `/elements` and `/click?element=`: `elements.js`
/// called with where the page sits in the window.
pub(crate) fn elements_script(origin: (f32, f32), page_scale: f32, query: &Query) -> String {
    let params = match query {
        Query::Elements { all, json } => format!("{{\"all\":{all},\"json\":{json}}}"),
        Query::Pick { n, name, force } => format!("{{\"pick\":{n},\"force\":{force},\"name\":{}}}", name.as_deref().map_or("null".into(), crate::diag::json)),
        _ => "{}".into(),
    };
    format!(
        "({})(Object.assign({{\"ox\":{},\"oy\":{},\"ps\":{}}}, {params}))",
        include_str!("elements.js").trim_end().trim_end_matches(';'),
        origin.0,
        origin.1,
        page_scale
    )
}

impl Query {
    /// Whether the query changes the browser (needs `--debug-control`).
    pub(crate) fn controls(&self) -> bool {
        !matches!(
            self,
            Query::State
                | Query::Console { .. }
                | Query::Network { .. }
                | Query::Screenshot { .. }
                | Query::Dom
                | Query::Text
                | Query::Tree
                | Query::Layout { .. }
                | Query::Items { .. }
                | Query::Styles { .. }
                | Query::Memory
                | Query::Perf { .. }
                | Query::Passwords
                | Query::A11y
                | Query::Elements { .. }
        )
    }

    /// Whether the window answers by running a script in the page.
    pub(crate) fn runs_script(&self) -> bool {
        matches!(self, Query::Eval { .. } | Query::Elements { .. } | Query::Pick { .. })
    }
}

/// The window's answer: a content type and the body.
pub struct Reply {
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(body: String) -> Self {
        Reply { content_type: "application/json; charset=utf-8", body: body.into_bytes() }
    }
    pub fn text(body: String) -> Self {
        Reply { content_type: "text/plain; charset=utf-8", body: body.into_bytes() }
    }
}

/// A question for the window, with where to send the answer.
pub struct Request {
    pub query: Query,
    pub reply: mpsc::Sender<Reply>,
}

/// Take `--debug-control` out of the arguments, or read
/// `SLOP_DEBUG_CONTROL`: whether the debug server may steer the window.
pub fn take_control_flag(args: Vec<String>) -> (bool, Vec<String>) {
    let env = std::env::var_os("SLOP_DEBUG_CONTROL").is_some_and(|v| !v.is_empty() && v != "0");
    let given = args.iter().any(|a| a == "--debug-control");
    (env || given, args.into_iter().filter(|a| a != "--debug-control").collect())
}

/// Take `--debug-port [N]` / `--debug-port=N` out of the arguments, or
/// read `SLOP_DEBUG_PORT` (`1` meaning the default port): the port to use,
/// if any (0 for any free port).
pub fn take_port_flag(args: Vec<String>) -> (Option<u16>, Vec<String>) {
    let mut port = std::env::var("SLOP_DEBUG_PORT").ok().filter(|v| !v.is_empty() && v != "0").map(|v| match v.parse::<u16>() {
        Ok(1) | Err(_) => DEFAULT_PORT,
        Ok(n) => n,
    });
    let mut rest = Vec::with_capacity(args.len());
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        if a == "--debug-port" {
            port = Some(match it.peek().and_then(|n| n.parse::<u16>().ok()) {
                Some(n) => {
                    it.next();
                    n
                }
                None => DEFAULT_PORT,
            });
        } else if let Some(n) = a.strip_prefix("--debug-port=") {
            port = Some(n.parse().unwrap_or(DEFAULT_PORT));
        } else {
            rest.push(a);
        }
    }
    (port, rest)
}

/// Where the server says where it is: `{"port": …, "key": …, "pid": …}`.
pub fn key_file() -> PathBuf {
    crate::profile::directory().unwrap_or_else(std::env::temp_dir).join("debug-port.json")
}

pub struct Started {
    pub port: u16,
    pub key_file: PathBuf,
}

/// Start listening on 127.0.0.1:`port` (another port if that one is
/// taken), write the key file and serve on a thread of its own.
pub fn start(port: u16, control: bool, proxy: EventLoopProxy<crate::UserEvent>) -> std::io::Result<Started> {
    let listener = TcpListener::bind(("127.0.0.1", port)).or_else(|_| TcpListener::bind(("127.0.0.1", 0)))?;
    let port = listener.local_addr()?.port();
    let mut bytes = [0u8; 16];
    slop_net::vault::os_random(&mut bytes)?;
    let key: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let file = key_file();
    let log = crate::diag::log_path().map(|p| p.display().to_string()).unwrap_or_default();
    crate::profile::write_atomic(
        &file,
        &format!("{{\"port\":{port},\"key\":\"{key}\",\"pid\":{},\"control\":{control},\"log\":{}}}\n", std::process::id(), crate::diag::json(&log)),
    )?;
    std::thread::Builder::new().name("debug-server".into()).spawn(move || {
        for stream in listener.incoming().flatten() {
            let (key, proxy) = (key.clone(), proxy.clone());
            let _ = std::thread::Builder::new().name("debug-request".into()).spawn(move || {
                let _ = serve(stream, port, &key, control, &proxy);
            });
        }
    })?;
    Ok(Started { port, key_file: file })
}

/// A request line's path and its query parameters.
struct Target {
    path: String,
    params: Vec<(String, String)>,
}

impl Target {
    fn parse(target: &str) -> Target {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let params = query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (percent_decode(k), percent_decode(v))
            })
            .collect();
        Target { path: path.to_string(), params }
    }

    fn param(&self, name: &str) -> Option<&str> {
        self.params.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    fn number(&self, name: &str, default: u64) -> u64 {
        self.param(name).and_then(|v| v.parse().ok()).unwrap_or(default)
    }
}

/// `%XX` escapes and `+` (a space) of a query parameter, as UTF-8.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether a request's `Host` names this server on the loopback address.
fn host_allowed(host: &str, port: u16) -> bool {
    let host = host.trim().to_ascii_lowercase();
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|name| host == *name || host == format!("{name}:{port}"))
}

/// Compare without stopping at the first difference.
fn same_key(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

const HELP: &str = "SlopBrowse debug server (read-only)\n\n\
    /state                    shown page and window (JSON), tabs\n\
    /console?last=N           shown page's console\n\
    /network?last=N           requests since the shown page's load began (TSV)\n\
    /screenshot[?rect=x,y,w,h] window (or sub-rectangle) as PNG\n\
    /dom                      document as markup (in-process and out-of-process)\n\
    /text                     page text as laid out\n\
    /tree                     indented DOM tree with element border boxes\n\
    /layout[?filter=S]        layout boxes and scrollers (TSV)\n\
    /items[?last=N]           display list items in paint order\n\
    /styles[?filter=S]        computed styles (filter by node id or description)\n\
    /memory                   browser and renderer memory breakdown (JSON)\n\
    /perf[?reset=1]           renderer & script pipeline latency + paint-only miss reasons (JSON)\n\
    /passwords                saved password metadata, redacted (JSON)\n\
    /a11y                     composed accessibility tree (chrome + page, JSON)\n\
    /elements[?all=1&json=1]  the page's controls, numbered: role, name, value, states, where to click\n\
    /log?last=N               browser log (all processes)\n\
    /events?since=S&wait=W    events after number S, waiting up to W s (JSON lines; last line: {\"next\":…})\n\n\
    With --debug-control, POST:\n\
    /navigate?url=U  /reload  /back  /forward  /tab/new?url=U  /tab/select?n=N\n\
    /click?x=X&y=Y[&button=left|right|middle]  /move?x=X&y=Y   (window pixels, as in /screenshot)\n\
    /click?element=N[&name=T][&force=1]   click control N of /elements (refused if its name lacks T)\n\
    /scroll?lines=N[&cols=C][&x=X&y=Y]  /type?text=T\n\
    /key?key=Enter|Tab|Escape|F11|ArrowDown|…[&ctrl=1&shift=1&alt=1]\n\
    /eval[?timeout=S]  body: script; answers {\"ok\":…,\"value\":…}\n\
    /bugreport[?desc=T]  body/desc: description; saves a bug-report folder and returns its path\n\n\
    Send the key from debug-port.json as 'Authorization: Bearer <key>' or '?key=<key>'.\n";

fn serve(mut stream: TcpStream, port: u16, key: &str, control: bool, proxy: &EventLoopProxy<crate::UserEvent>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let (mut host, mut bearer, mut length) = (String::new(), String::new(), 0usize);
    let mut header_bytes = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        header_bytes += line.len();
        if header_bytes > 32 * 1024 {
            return respond(&mut stream, "431 Request Header Fields Too Large", "text/plain", b"headers too large\n");
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "host" => host = value.trim().to_string(),
                "authorization" => bearer = value.trim().strip_prefix("Bearer ").unwrap_or_default().trim().to_string(),
                "content-length" => length = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut parts = request_line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or_default(), parts.next().unwrap_or("/"));
    if method != "GET" && method != "POST" {
        return respond(&mut stream, "405 Method Not Allowed", "text/plain", b"GET or POST\n");
    }
    if length > 1 << 20 {
        return respond(&mut stream, "413 Content Too Large", "text/plain", b"body over 1 MB\n");
    }
    let mut body = vec![0u8; length];
    std::io::Read::read_exact(&mut reader, &mut body)?;
    let body = String::from_utf8_lossy(&body).into_owned();
    if !host_allowed(&host, port) {
        return respond(&mut stream, "403 Forbidden", "text/plain", b"Host must be 127.0.0.1 or localhost\n");
    }
    let target = Target::parse(target);
    let given = if bearer.is_empty() { target.param("key").unwrap_or_default().to_string() } else { bearer };
    if !same_key(&given, key) {
        return respond(&mut stream, "401 Unauthorized", "text/plain", b"missing or wrong key (see debug-port.json in the profile)\n");
    }
    let last = |default| target.number("last", default) as usize;
    let float = |name: &str| target.param(name).and_then(|v| v.parse::<f64>().ok());
    let text = |name: &str| target.param(name).map(str::to_string);
    let query = match target.path.as_str() {
        "/" => return respond(&mut stream, "200 OK", "text/plain; charset=utf-8", HELP.as_bytes()),
        "/log" => {
            let text = crate::diag::recent(last(300)).join("\n") + "\n";
            return respond(&mut stream, "200 OK", "text/plain; charset=utf-8", text.as_bytes());
        }
        "/events" => {
            let wait = Duration::from_secs(target.number("wait", 0).min(60));
            let (events, next) = crate::diag::events_since(target.number("since", 0), wait);
            let mut body = events.join("\n");
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("{{\"next\":{next}}}\n"));
            return respond(&mut stream, "200 OK", "application/x-ndjson; charset=utf-8", body.as_bytes());
        }
        "/state" => Query::State,
        "/console" => Query::Console { last: last(200) },
        "/network" => Query::Network { last: last(1000) },
        "/screenshot" => {
            let rect = target.param("rect").and_then(|s| {
                let mut parts = s.split(',').filter_map(|p| p.trim().parse::<u32>().ok());
                let (x, y, w, h) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
                (w > 0 && h > 0).then_some([x, y, w, h])
            });
            Query::Screenshot { rect }
        }
        "/dom" => Query::Dom,
        "/text" => Query::Text,
        "/tree" => Query::Tree,
        "/layout" => Query::Layout { filter: text("filter").filter(|s| !s.is_empty()) },
        "/items" => Query::Items { last: target.param("last").and_then(|v| v.parse().ok()) },
        "/styles" => Query::Styles { filter: text("filter").filter(|s| !s.is_empty()) },
        "/memory" => Query::Memory,
        "/perf" => Query::Perf { reset: target.number("reset", 0) != 0 },
        "/passwords" => Query::Passwords,
        "/a11y" => Query::A11y,
        "/elements" => Query::Elements { all: target.number("all", 0) != 0, json: target.number("json", 0) != 0 },
        "/click" if target.param("element").is_some() => match target.param("element").and_then(|n| n.parse::<usize>().ok()).filter(|n| *n > 0) {
            Some(n) => Query::Pick { n, name: text("name").filter(|t| !t.is_empty()), force: target.number("force", 0) != 0 },
            None => return respond(&mut stream, "400 Bad Request", "text/plain", b"?element= must be a number from /elements\n"),
        },
        "/navigate" => match text("url") {
            Some(url) if !url.trim().is_empty() => Query::Navigate { url },
            _ => return respond(&mut stream, "400 Bad Request", "text/plain", b"?url= is missing\n"),
        },
        "/reload" => Query::Reload,
        "/back" => Query::Back,
        "/forward" => Query::Forward,
        "/tab/new" => Query::NewTab { url: text("url").filter(|u| !u.trim().is_empty()) },
        "/tab/select" => Query::SelectTab { n: target.number("n", 0) as usize },
        "/click" | "/move" => {
            let (Some(x), Some(y)) = (float("x"), float("y")) else {
                return respond(&mut stream, "400 Bad Request", "text/plain", b"?x= and ?y= (window pixels, as in /screenshot) are missing\n");
            };
            if target.path == "/move" { Query::Move { x, y } } else { Query::Click { x, y, button: text("button").unwrap_or_else(|| "left".into()) } }
        }
        "/scroll" => {
            let cols = float("cols").unwrap_or(0.0) as f32;
            Query::Scroll { lines: float("lines").unwrap_or(if cols == 0.0 { 3.0 } else { 0.0 }) as f32, cols, at: float("x").zip(float("y")) }
        }
        "/type" => Query::Type { text: text("text").unwrap_or_else(|| body.clone()) },
        "/key" => match text("key") {
            Some(key) if !key.is_empty() => {
                let modifiers = u8::from(target.number("ctrl", 0) != 0)
                    | (u8::from(target.number("shift", 0) != 0) << 1)
                    | (u8::from(target.number("alt", 0) != 0) << 2)
                    | (u8::from(target.number("meta", 0) != 0) << 3);
                Query::Key { key, modifiers }
            }
            _ => return respond(&mut stream, "400 Bad Request", "text/plain", b"?key= is missing\n"),
        },
        "/bugreport" => Query::BugReport { desc: text("desc").unwrap_or_else(|| body.clone()) },
        "/eval" => {
            let code = text("code").unwrap_or_else(|| body.clone());
            if code.trim().is_empty() {
                return respond(&mut stream, "400 Bad Request", "text/plain", b"send the script as the body (or ?code=)\n");
            }
            Query::Eval { code }
        }
        _ => return respond(&mut stream, "404 Not Found", "text/plain; charset=utf-8", HELP.as_bytes()),
    };
    if query.controls() {
        if !control {
            return respond(&mut stream, "403 Forbidden", "text/plain", b"control is off: start the browser with --debug-control\n");
        }
        if method != "POST" {
            return respond(&mut stream, "405 Method Not Allowed", "text/plain", b"control requests must be POST\n");
        }
    }
    let timeout = match query {
        Query::Eval { .. } | Query::Elements { .. } | Query::Pick { .. } | Query::BugReport { .. } => Duration::from_secs(target.number("timeout", 15).clamp(1, 120)),
        _ => WINDOW_TIMEOUT,
    };
    let ask = |query: Query| -> Result<Reply, &'static [u8]> {
        let (tx, rx) = mpsc::channel();
        if proxy.send_event(crate::UserEvent::Debug(Request { query, reply: tx })).is_err() {
            return Err(b"the window has closed\n");
        }
        rx.recv_timeout(timeout).map_err(|_| &b"the window did not answer in time (busy or hung; /log and /events still work)\n"[..])
    };
    let pick = matches!(query, Query::Pick { .. });
    let reply = match ask(query) {
        Ok(reply) => reply,
        Err(why) => return respond(&mut stream, "504 Gateway Timeout", "text/plain", why),
    };
    if !pick {
        return respond(&mut stream, "200 OK", reply.content_type, &reply.body);
    }
    // A click on control N: where it is now, then a click there through the
    // mouse's path.
    let answer = String::from_utf8_lossy(&reply.body).into_owned();
    let fail = |why: &str| format!("{{\"ok\":false,\"error\":{}}}\n", crate::diag::json(why.trim()));
    let Some((x, y, what)) = parse_pick(&answer) else {
        let body = if answer.starts_with('{') { answer.clone() } else { fail(answer.strip_prefix("error: ").unwrap_or(&answer)) };
        return respond(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes());
    };
    match ask(Query::Click { x, y, button: text("button").unwrap_or_else(|| "left".into()) }) {
        Ok(_) => {
            let body = format!("{{\"ok\":true,\"did\":{}}}\n", crate::diag::json(&format!("click at {x},{y} on {what}")));
            respond(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes())
        }
        Err(why) => respond(&mut stream, "504 Gateway Timeout", "text/plain", why),
    }
}

/// `x y\tdescription` from `elements.js`'s pick.
fn parse_pick(answer: &str) -> Option<(f64, f64, String)> {
    let (point, what) = answer.trim_end().split_once('\t')?;
    let (x, y) = point.split_once(' ')?;
    Some((x.parse().ok()?, y.parse().ok()?, what.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_port_flag_is_taken_out_of_the_arguments() {
        let (port, rest) = take_port_flag(strings(&["--debug-port", "https://example.test/"]));
        assert_eq!((port, rest), (Some(DEFAULT_PORT), strings(&["https://example.test/"])));
        let (port, rest) = take_port_flag(strings(&["--debug-port", "9444", "x"]));
        assert_eq!((port, rest), (Some(9444), strings(&["x"])));
        let (port, rest) = take_port_flag(strings(&["--debug-port=0"]));
        assert_eq!((port, rest), (Some(0), Vec::new()));
    }

    #[test]
    fn only_loopback_hosts_are_answered() {
        assert!(host_allowed("127.0.0.1:9333", 9333));
        assert!(host_allowed("localhost:9333", 9333));
        assert!(host_allowed("LOCALHOST", 9333));
        assert!(!host_allowed("evil.example:9333", 9333));
        assert!(!host_allowed("127.0.0.1:80", 9333));
        assert!(!host_allowed("", 9333));
    }

    #[test]
    fn keys_compare_whole() {
        assert!(same_key("abcd", "abcd"));
        assert!(!same_key("abcd", "abce"));
        assert!(!same_key("abc", "abcd"));
        assert!(!same_key("", "abcd"));
    }

    #[test]
    fn parameters_are_percent_decoded() {
        let t = Target::parse("/navigate?url=https%3A%2F%2Fexample.test%2F%3Fq%3D1&text=r%C3%A4ksm%C3%B6rg%C3%A5s+med+mer&bad=%ZZ%");
        assert_eq!(t.param("url"), Some("https://example.test/?q=1"));
        assert_eq!(t.param("text"), Some("räksmörgås med mer"));
        assert_eq!(t.param("bad"), Some("%ZZ%"));
    }

    #[test]
    fn the_control_flag_is_taken_out() {
        let (on, rest) = take_control_flag(strings(&["--debug-control", "x"]));
        assert!(on);
        assert_eq!(rest, strings(&["x"]));
    }

    #[test]
    fn eval_answers_are_taken_out_of_the_console() {
        let (tx, rx) = mpsc::channel();
        let script = eval_wrapper("1 + 1", tx);
        let marker = script.split('"').nth(1).unwrap().replace("\\u2063", "\u{2063}");
        let mut lines = vec!["before".to_string(), format!("{marker}ok 2"), "after".to_string()];
        take_eval_results(&mut lines);
        assert_eq!(lines, ["before", "after"]);
        assert_eq!(String::from_utf8(rx.try_recv().unwrap().body).unwrap(), "{\"ok\":true,\"value\":2}\n");
    }

    #[test]
    fn json_strings_are_unquoted() {
        assert_eq!(json_unquote(r#""a\"b\\c\nd""#).as_deref(), Some("a\"b\\c\nd"));
        assert_eq!(json_unquote(r#""\u00d7 \ud83d\ude00 \u2026""#).as_deref(), Some("\u{d7} \u{1F600} \u{2026}"));
        assert_eq!(json_unquote(r#""lone \ud83d!""#).as_deref(), Some("lone \u{FFFD}!"));
        assert_eq!(json_unquote("null"), None);
    }

    #[test]
    fn raw_script_answers_are_unquoted() {
        let (tx, rx) = mpsc::channel();
        let script = script_wrapper("'x'", tx, Some("text/plain; charset=utf-8"));
        let marker = script.split('"').nth(1).unwrap().replace("\\u2063", "\u{2063}");
        let mut lines = vec![format!("{marker}ok \"[1] button \\\"OK\\\"\\n\"")];
        take_eval_results(&mut lines);
        assert!(lines.is_empty());
        assert_eq!(String::from_utf8(rx.try_recv().unwrap().body).unwrap(), "[1] button \"OK\"\n");
    }

    #[test]
    fn element_clicks_are_parsed() {
        let t = Target::parse("/click?element=7&name=S%C3%B6k");
        assert_eq!((t.param("element"), t.param("name")), (Some("7"), Some("Sök")));
        assert_eq!(parse_pick("640 212\tbutton \"Sök\""), Some((640.0, 212.0, "button \"Sök\"".to_string())));
        assert_eq!(parse_pick("error: no element 9 (the page has 3)"), None);
        let script = elements_script((0.0, 85.0), 1.25, &Query::Pick { n: 3, name: Some("a\"b".into()), force: false });
        assert!(script.ends_with(r#"(Object.assign({"ox":0,"oy":85,"ps":1.25}, {"pick":3,"force":false,"name":"a\"b"}))"#), "{}", &script[script.len() - 120..]);
    }

    #[test]
    fn query_parameters_are_read() {
        let t = Target::parse("/events?since=12&wait=5");
        assert_eq!(t.path, "/events");
        assert_eq!((t.number("since", 0), t.number("wait", 0), t.number("x", 7)), (12, 5, 7));
    }

    #[test]
    fn inspect_registry_delivers_replies() {
        let (tx, rx) = mpsc::channel();
        let id = register_inspect(tx);
        complete_inspect(id, "text/html; charset=utf-8".into(), b"<p>hi</p>".to_vec());
        let reply = rx.try_recv().unwrap();
        assert_eq!(reply.content_type, "text/html; charset=utf-8");
        assert_eq!(reply.body, b"<p>hi</p>");
    }

    #[test]
    fn function_keys_are_recognized() {
        assert_eq!(named_key("F11").unwrap().0, "F11");
        assert_eq!(named_key("F5").unwrap().2, 116);
        assert_eq!(named_key("Escape").unwrap().2, 27);
    }
}

// ---------------------------------------------------------------------
// The window's side of control: what each request does, on its thread.

use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::ActiveEventLoop;

/// DOM `key`, `code` and legacy `keyCode` for a key named as in
/// `KeyboardEvent.key` (`Enter`, `ArrowDown`, …) or one character, and the
/// text the platform gives with it.
fn named_key(name: &str) -> Option<(String, String, u32, Option<String>)> {
    let named = |code: &str, key_code: u32, text: Option<&str>| Some((name.to_string(), code.to_string(), key_code, text.map(str::to_string)));
    match name {
        "Enter" => named("Enter", 13, Some("\r")),
        "Tab" => named("Tab", 9, Some("\t")),
        "Escape" => named("Escape", 27, Some("\u{1b}")),
        "Backspace" => named("Backspace", 8, Some("\u{8}")),
        "Delete" => named("Delete", 46, None),
        "ArrowLeft" => named("ArrowLeft", 37, None),
        "ArrowUp" => named("ArrowUp", 38, None),
        "ArrowRight" => named("ArrowRight", 39, None),
        "ArrowDown" => named("ArrowDown", 40, None),
        "Home" => named("Home", 36, None),
        "End" => named("End", 35, None),
        "PageUp" => named("PageUp", 33, None),
        "PageDown" => named("PageDown", 34, None),
        "F1" => named("F1", 112, None),
        "F2" => named("F2", 113, None),
        "F3" => named("F3", 114, None),
        "F4" => named("F4", 115, None),
        "F5" => named("F5", 116, None),
        "F6" => named("F6", 117, None),
        "F7" => named("F7", 118, None),
        "F8" => named("F8", 119, None),
        "F9" => named("F9", 120, None),
        "F10" => named("F10", 121, None),
        "F11" => named("F11", 122, None),
        "F12" => named("F12", 123, None),
        " " | "Space" => Some((" ".into(), "Space".into(), 32, Some(" ".into()))),
        _ => {
            let mut chars = name.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else { return None };
            let upper = c.to_ascii_uppercase();
            let code = if c.is_ascii_alphabetic() {
                format!("Key{upper}")
            } else if c.is_ascii_digit() {
                format!("Digit{c}")
            } else {
                String::new()
            };
            Some((c.to_string(), code, if c.is_ascii_alphanumeric() { upper as u32 } else { 0 }, Some(c.to_string())))
        }
    }
}

impl crate::App {
    /// Do what a control request asks, through the code the mouse and
    /// keyboard use, and answer `{"ok":…}` (an `/eval` answers later, from
    /// the page's console).
    pub(crate) fn debug_control(&mut self, event_loop: Option<&ActiveEventLoop>, query: Query, reply: mpsc::Sender<Reply>) {
        let json = crate::diag::json;
        let done = |what: String| Reply::json(format!("{{\"ok\":true,\"did\":{}}}\n", json(&what)));
        let fail = |why: &str| Reply::json(format!("{{\"ok\":false,\"error\":{}}}\n", json(why)));
        let window = self.surface.as_ref().map(|s| s.window.id());
        // A placeholder device for synthetic events; the window's handlers
        // never look at it.
        let device = winit::event::DeviceId::dummy();
        let answer = match query {
            Query::Navigate { url } => match crate::parse_user_input(&url, self.settings.search) {
                Ok(u) => {
                    self.editing = false;
                    self.navigate(u.clone(), true);
                    done(format!("navigate {u}"))
                }
                Err(e) => fail(&e),
            },
            Query::Reload => {
                self.reload();
                done("reload".into())
            }
            Query::Back => {
                self.go_back();
                done("back".into())
            }
            Query::Forward => {
                self.go_forward();
                done("forward".into())
            }
            Query::NewTab { url } => match url.map(|u| crate::parse_user_input(&u, self.settings.search)).transpose() {
                Ok(u) => {
                    self.open_tab(u, true);
                    done(format!("new tab, now tab {} of {}", self.active + 1, self.tabs.len()))
                }
                Err(e) => fail(&e),
            },
            Query::SelectTab { n } if (1..=self.tabs.len()).contains(&n) => {
                self.switch_to(n - 1);
                done(format!("tab {n}"))
            }
            Query::SelectTab { n } => fail(&format!("no tab {n}: there are {}", self.tabs.len())),
            Query::Click { x, y, button } => match (event_loop, window) {
                (Some(el), Some(id)) => {
                    let button = match button.as_str() {
                        "right" => MouseButton::Right,
                        "middle" => MouseButton::Middle,
                        _ => MouseButton::Left,
                    };
                    let position = winit::dpi::PhysicalPosition::new(x, y);
                    self.window_event(el, id, WindowEvent::CursorMoved { device_id: device, position });
                    self.window_event(el, id, WindowEvent::MouseInput { device_id: device, state: ElementState::Pressed, button });
                    self.window_event(el, id, WindowEvent::MouseInput { device_id: device, state: ElementState::Released, button });
                    done(format!("click {button:?} at {x},{y}"))
                }
                _ => fail("no window to click in"),
            },
            Query::Move { x, y } => match (event_loop, window) {
                (Some(el), Some(id)) => {
                    let position = winit::dpi::PhysicalPosition::new(x, y);
                    self.window_event(el, id, WindowEvent::CursorMoved { device_id: device, position });
                    done(format!("mouse at {x},{y}"))
                }
                _ => fail("no window"),
            },
            Query::Scroll { lines, cols, at } => match (event_loop, window) {
                (Some(el), Some(id)) => {
                    if let Some((x, y)) = at {
                        let position = winit::dpi::PhysicalPosition::new(x, y);
                        self.window_event(el, id, WindowEvent::CursorMoved { device_id: device, position });
                    }
                    // The wheel's lines are positive upwards, its columns leftwards.
                    let delta = MouseScrollDelta::LineDelta(-cols, -lines);
                    self.window_event(el, id, WindowEvent::MouseWheel { device_id: device, delta, phase: TouchPhase::Moved });
                    done(format!("scroll {lines} lines, {cols} columns"))
                }
                _ => fail("no window"),
            },
            Query::Type { text } => {
                if self.editing || self.find.is_some() || self.remote.is_none() {
                    // The address bar, find bar or an in-process page's field.
                    self.on_ime_commit(&text);
                } else if let Some(remote) = &self.remote {
                    for c in text.chars() {
                        let Some((key, code, key_code, text)) = named_key(&c.to_string()) else { continue };
                        for down in [true, false] {
                            let text = if down { text.clone() } else { None };
                            let _ = remote.send(&slop_ipc::BrowserToRenderer::Key { down, key: key.clone(), code: code.clone(), key_code, repeat: false, text, modifiers: 0 });
                        }
                    }
                }
                done(format!("typed {} characters", text.chars().count()))
            }
            Query::Key { key, modifiers } => match named_key(&key) {
                None => fail(&format!("unknown key {key:?}")),
                Some((dom_key, code, key_code, text)) => {
                    let ctrl = (modifiers & 1) != 0;
                    let shift = (modifiers & 2) != 0;
                    let alt = (modifiers & 4) != 0;
                    // Browser-owned security confirmation dialogs (e.g. Save Password).
                    if self.security_dialog.is_some() {
                        let wkey = match dom_key.as_str() {
                            "Enter" => Some(winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter)),
                            "Escape" => Some(winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape)),
                            _ => None,
                        };
                        if let Some(wkey) = wkey {
                            let closed = self.security_dialog.as_mut().is_some_and(|(d, _, _)| d.on_key(&wkey, text.as_deref(), ctrl, shift));
                            if closed {
                                if let Some((_, rx, action)) = self.security_dialog.take() {
                                    let accepted = matches!(rx.try_recv(), Ok((crate::dialog::DialogReply::Confirm(true), _)));
                                    self.finish_security_dialog(accepted, action);
                                }
                            }
                            let _ = reply.send(done(format!("{dom_key} on security dialog")));
                            return self.request_redraw();
                        }
                    }
                    // Browser-level shortcuts and overlays (same priority as `App::on_key`).
                    if dom_key == "Escape" {
                        if self.palette.is_some() {
                            self.palette = None;
                            let _ = reply.send(done("Escape closed palette".into()));
                            return self.request_redraw();
                        }
                        if self.peek.is_some() {
                            self.peek = None;
                            self.peek_geo = None;
                            let _ = reply.send(done("Escape closed peek".into()));
                            return self.request_redraw();
                        }
                        if self.hints.is_some() {
                            self.hints = None;
                            let _ = reply.send(done("Escape closed hints".into()));
                            return self.request_redraw();
                        }
                        if self.zapper_mode {
                            self.zapper_mode = false;
                            let _ = reply.send(done("Escape exited zapper".into()));
                            return self.request_redraw();
                        }
                        if self.menu.is_some() {
                            self.menu = None;
                            let _ = reply.send(done("Escape closed menu".into()));
                            return self.request_redraw();
                        }
                        if self.site_popover {
                            self.site_popover = false;
                            let _ = reply.send(done("Escape closed site popover".into()));
                            return self.request_redraw();
                        }
                        if self.fullscreen {
                            self.set_fullscreen(false, None);
                            let _ = reply.send(done("Escape exited fullscreen".into()));
                            return self.request_redraw();
                        }
                        if self.find.is_some() {
                            self.find = None;
                            self.remote_find = (0, 0);
                            self.sync_remote_find();
                            let _ = reply.send(done("Escape closed find".into()));
                            return self.request_redraw();
                        }
                        if self.editing {
                            self.stop_editing();
                            let _ = reply.send(done("Escape left address bar".into()));
                            return self.request_redraw();
                        }
                        if self.loading {
                            self.stop();
                            let _ = reply.send(done("Escape stopped load".into()));
                            return self.request_redraw();
                        }
                    }
                    match dom_key.as_str() {
                        "F11" => {
                            self.set_fullscreen(!self.fullscreen, None);
                            let _ = reply.send(done("F11 toggled fullscreen".into()));
                            return self.request_redraw();
                        }
                        "F5" => {
                            self.reload_with(ctrl);
                            let _ = reply.send(done("F5 reload".into()));
                            return self.request_redraw();
                        }
                        "F6" => {
                            if self.editing {
                                self.stop_editing();
                            } else {
                                self.begin_editing();
                            }
                            let _ = reply.send(done("F6 toggled address bar".into()));
                            return self.request_redraw();
                        }
                        "F8" => {
                            self.toggle_reader_mode();
                            let _ = reply.send(done("F8 toggled reader mode".into()));
                            return self.request_redraw();
                        }
                        "F9" => {
                            self.toggle_timings();
                            let _ = reply.send(done("F9 toggled timings".into()));
                            return self.request_redraw();
                        }
                        "F12" => {
                            self.toggle_devtools(None);
                            let _ = reply.send(done("F12 toggled devtools".into()));
                            return self.request_redraw();
                        }
                        "d" | "D" if ctrl && shift && !alt => {
                            let msg = self.bookmark_all_tabs();
                            let _ = reply.send(done(format!("Ctrl+Shift+D: {msg}")));
                            return self.request_redraw();
                        }
                        "d" | "D" if ctrl && !shift && !alt => {
                            self.toggle_bookmark();
                            let _ = reply.send(done("Ctrl+D toggled bookmark".into()));
                            return self.request_redraw();
                        }
                        "f" | "F" if ctrl && !alt => {
                            self.focus = None;
                            self.editing = false;
                            self.find = Some((String::new(), 0));
                            let _ = reply.send(done("Ctrl+F opened find".into()));
                            return self.request_redraw();
                        }
                        "p" | "P" if ctrl && !shift && !alt => {
                            self.save_page_as_pdf();
                            let _ = reply.send(done("Ctrl+P saved PDF".into()));
                            return self.request_redraw();
                        }
                        "j" | "J" if ctrl && !alt => {
                            self.open_tab(slop_url::Url::parse(crate::DOWNLOADS).ok(), true);
                            let _ = reply.send(done("Ctrl+J opened downloads".into()));
                            return self.request_redraw();
                        }
                        "l" | "L" if self.settings.password_manager && ctrl && shift && !alt => {
                            self.autofill_login(true);
                            let _ = reply.send(done("Ctrl+Shift+L autofill login".into()));
                            return self.request_redraw();
                        }
                        "+" | "=" if ctrl && !alt => {
                            self.set_zoom(self.zoom * 1.1);
                            let _ = reply.send(done(format!("Ctrl+= zoom {:.0}%", self.zoom * 100.0)));
                            return self.request_redraw();
                        }
                        "-" if ctrl && !alt => {
                            self.set_zoom(self.zoom / 1.1);
                            let _ = reply.send(done(format!("Ctrl+- zoom {:.0}%", self.zoom * 100.0)));
                            return self.request_redraw();
                        }
                        "0" if ctrl && !alt => {
                            self.set_zoom(1.0);
                            let _ = reply.send(done("Ctrl+0 zoom 100%".into()));
                            return self.request_redraw();
                        }
                        "Tab" if ctrl && !alt => {
                            self.switch_tab_for_key(crate::tab_mru::TabSwitchKey::CtrlTab { shift });
                            self.tab_mru.commit_cycle(self.active, self.tabs.len());
                            let _ = reply.send(done(format!("Ctrl+{}Tab -> tab {}", if shift { "Shift+" } else { "" }, self.active + 1)));
                            return self.request_redraw();
                        }
                        "PageDown" if ctrl && !alt => {
                            self.switch_tab_for_key(crate::tab_mru::TabSwitchKey::CtrlPageDown);
                            let _ = reply.send(done(format!("Ctrl+PageDown -> tab {}", self.active + 1)));
                            return self.request_redraw();
                        }
                        "PageUp" if ctrl && !alt => {
                            self.switch_tab_for_key(crate::tab_mru::TabSwitchKey::CtrlPageUp);
                            let _ = reply.send(done(format!("Ctrl+PageUp -> tab {}", self.active + 1)));
                            return self.request_redraw();
                        }
                        _ => {}
                    }
                    if self.find.is_some() && !self.editing {
                        match dom_key.as_str() {
                            "Enter" => {
                                self.find_next(shift);
                                let _ = reply.send(done("Enter next find match".into()));
                                return self.request_redraw();
                            }
                            "Backspace" => {
                                if let Some((query, index)) = &mut self.find {
                                    query.pop();
                                    *index = 0;
                                }
                                self.show_find_match();
                                let _ = reply.send(done("Backspace in find".into()));
                                return self.request_redraw();
                            }
                            _ => {}
                        }
                    }
                    if self.editing {
                        match dom_key.as_str() {
                            "Enter" => {
                                let input = self.address.clone();
                                self.editing = false;
                                self.navigate_to_input(&input);
                                done("Enter in the address bar".into())
                            }
                            "Backspace" => {
                                self.address.pop();
                                done("Backspace in the address bar".into())
                            }
                            _ => {
                                if !ctrl && !alt && let Some(t) = text.as_deref().filter(|t| t.chars().all(|c| !c.is_control())) {
                                    self.on_ime_commit(t);
                                }
                                done(format!("key {dom_key} in address bar"))
                            }
                        }
                    } else if let Some(remote) = &self.remote {
                        for down in [true, false] {
                            let text = if down { text.clone() } else { None };
                            let _ = remote.send(&slop_ipc::BrowserToRenderer::Key { down, key: dom_key.clone(), code: code.clone(), key_code, repeat: false, text, modifiers });
                        }
                        done(format!("key {dom_key}"))
                    } else {
                        // In-process page (`file://`, `about:`, `--single-process`):
                        // dispatch DOM key events and run the same field/scroll defaults.
                        if self.live {
                            let init = crate::script::UiInit {
                                key: dom_key.clone(),
                                code: code.clone(),
                                key_code,
                                repeat: false,
                                modifiers,
                                text: text.clone().filter(|t| !t.is_empty() && t.chars().all(|c| !c.is_control())),
                                ..self.ui_init(0)
                            };
                            self.send_ui(self.focus, "keydown", init.clone());
                            let typed = text.as_deref().is_some_and(|t| t.chars().all(|c| !c.is_control())) && !ctrl && !alt;
                            if typed || dom_key == "Enter" {
                                let press_code = dom_key.chars().next().map_or(13, |c| if dom_key.chars().count() == 1 { c as u32 } else { 13 });
                                self.send_ui(self.focus, "keypress", crate::script::UiInit { key_code: press_code, ..init.clone() });
                            }
                            self.send_ui(self.focus, "keyup", init);
                        }
                        // An editing host edits itself (the page's scripts, prelude.js).
                        let page_edits = self.live && self.focus.is_some_and(|n| self.page.as_ref().is_some_and(|p| crate::forms::is_content_editable(&p.dom, n)));
                        if dom_key == "Tab" && !ctrl && !alt {
                            self.move_focus_tab(shift);
                        } else if page_edits {
                        } else if let Some(node) = self.focus {
                            match dom_key.as_str() {
                                "Escape" => {
                                    self.focus = None;
                                    if let Some(page) = &mut self.page {
                                        page.dom.focused_node = None;
                                    }
                                    self.relayout();
                                }
                                "Enter" => {
                                    let is_text = self.page.as_ref().is_some_and(|p| crate::forms::is_text_field(&p.dom, node));
                                    if !is_text {
                                        self.activate_focused();
                                    } else {
                                        let multiline = self.page.as_ref().is_some_and(|p| crate::forms::is_multiline(&p.dom, node));
                                        if !multiline {
                                            self.focus = None;
                                            if let (true, Some(events)) = (self.live, &self.page_events) {
                                                let _ = events.send(crate::PageEvent::Submit(node));
                                            } else if let Some(page) = &self.page
                                                && let Some(form) = crate::forms::form_of(&page.dom, node)
                                                && let Some(button) = crate::forms::implicit_submission(&page.dom, form)
                                            {
                                                self.submit(form, button);
                                            }
                                            self.relayout();
                                        } else {
                                            self.on_ime_commit("\n");
                                        }
                                    }
                                }
                                "Backspace" => {
                                    if let Some(page) = &mut self.page {
                                        let mut v = crate::forms::value(&page.dom, node);
                                        v.pop();
                                        crate::forms::set_value(&mut page.dom, node, &v);
                                        self.field_edit.set(&v);
                                        self.relayout();
                                    }
                                }
                                _ => {
                                    if !ctrl && !alt && let Some(t) = text.as_deref().filter(|t| t.chars().all(|c| !c.is_control())) {
                                        self.on_ime_commit(t);
                                    }
                                }
                            }
                        } else {
                            let page_step = self.viewport_css().1 * 0.9;
                            match dom_key.as_str() {
                                "Escape" if self.selection.is_some() => self.selection = None,
                                "ArrowDown" => self.scroll_keys(40.0),
                                "ArrowUp" => self.scroll_keys(-40.0),
                                "ArrowRight" => self.scroll_keys_x(40.0),
                                "ArrowLeft" => self.scroll_keys_x(-40.0),
                                "PageDown" => self.scroll_keys(page_step),
                                "PageUp" => self.scroll_keys(-page_step),
                                " " if shift => self.scroll_keys(-page_step),
                                " " => self.scroll_keys(page_step),
                                "Home" => self.scroll_by(f32::NEG_INFINITY),
                                "End" => self.scroll_by(f32::INFINITY),
                                _ => {}
                            }
                        }
                        done(format!("key {dom_key} (in-process)"))
                    }
                }
            },
            Query::BugReport { desc } => {
                let mut capture = self.capture_bug();
                if let Some(remote) = &self.remote {
                    let reply_tx = reply.clone();
                    let id = register_inspect_with(Box::new(move |_ct, body| {
                        crate::bugreport::attach_bundle(&mut capture, &body);
                        let ans = match crate::bugreport::write(&crate::bugreport::directory(), &desc, &capture) {
                            Ok(path) => Reply::json(format!("{{\"ok\":true,\"path\":{}}}\n", crate::diag::json(&path.display().to_string()))),
                            Err(e) => Reply::json(format!("{{\"ok\":false,\"error\":{}}}\n", crate::diag::json(&e.to_string()))),
                        };
                        let _ = reply_tx.send(ans);
                    }));
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "bugbundle".into() }).is_ok() {
                        return;
                    }
                    complete_inspect(id, "application/octet-stream".into(), Vec::new());
                    return;
                }
                match crate::bugreport::write(&crate::bugreport::directory(), &desc, &capture) {
                    Ok(path) => Reply::json(format!("{{\"ok\":true,\"path\":{}}}\n", json(&path.display().to_string()))),
                    Err(e) => fail(&e.to_string()),
                }
            }
            query @ (Query::Eval { .. } | Query::Elements { .. } | Query::Pick { .. }) => {
                let origin = (self.sidebar_docked_width_px(), self.toolbar_height() * self.scale());
                let script = match &query {
                    Query::Eval { code } => eval_wrapper(code, reply.clone()),
                    Query::Elements { json, .. } => {
                        let code = elements_script(origin, self.page_scale(), &query);
                        script_wrapper(&code, reply.clone(), Some(if *json { "application/json; charset=utf-8" } else { "text/plain; charset=utf-8" }))
                    }
                    _ => script_wrapper(&elements_script(origin, self.page_scale(), &query), reply.clone(), Some("text/plain; charset=utf-8")),
                };
                let sent = if let Some(remote) = &self.remote {
                    self.live && remote.send(&slop_ipc::BrowserToRenderer::Eval { code: script }).is_ok()
                } else {
                    self.live && self.page_events.as_ref().is_some_and(|e| e.send(crate::PageEvent::Eval(script)).is_ok())
                };
                if sent {
                    return; // The answer comes from the console.
                }
                if self.scripts_emptied {
                    fail("the page's scripts emptied it, so it is shown as the server sent it, without scripts")
                } else {
                    fail("the page runs no scripts")
                }
            }
            other => fail(&format!("{other:?} is not a control request")),
        };
        let _ = reply.send(answer);
        self.request_redraw();
    }
}
