//! "Rapportera bugg": a dialog for a description of what looks wrong, and
//! a folder per report in the profile (`bug-reports/<time>/`) with all the
//! window knows about the shown page: what is on screen, the whole page,
//! the document as fetched and as it is now, the layout, the console, and
//! every request with its answer. Made to be read afterwards by whoever
//! looks for the bug, without having to ask what the page was.
//!
//! The page's state is taken when the dialog opens (before it covers the
//! page) and written when the description is saved.

use crate::{App, view};
use slop_gfx::{Canvas, FontLibrary};
use slop_html::{Document, NodeData, NodeId};
use slop_url::Url;
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::keyboard::{Key, NamedKey};

// ---------------------------------------------------------------------
// The network log: every request the window's client makes.

/// Requests remembered, and the bytes of response bodies kept with them.
/// Sized to capture recent navigations for bug reports without pinning
/// hundreds of megabytes of passive RAM in the browser process.
const MAX_EXCHANGES: usize = 2_000;
const MAX_BODY: usize = 4 << 20;
const MAX_OTHER_BINARY_BODY: usize = 2 << 20;
const MAX_STREAM_CAPTURE: usize = 512 << 10;
const BODY_BUDGET: usize = 32 << 20;

#[derive(Clone)]
struct Exchange {
    at: Instant,
    method: String,
    url: String,
    /// The status, or why there was no response.
    outcome: Result<u16, String>,
    blocked: bool,
    cached: bool,
    elapsed: Duration,
    bytes: usize,
    content_type: String,
    destination: String,
    navigation: bool,
    referrer: String,
    location: String,
    headers: Vec<(String, String)>,
    /// Text the page was made from: documents, style sheets, scripts, data.
    body: Option<Arc<Vec<u8>>>,
    /// A streaming response's body as it was read (its size is only known
    /// once it has been read).
    stream: Option<Arc<slop_net::StreamWatch>>,
    /// Captured prefix of a non-media streaming response (e.g. `fetch()` JSON/text/image)
    /// so DevTools Preview/Response/Download works on streamed Fetch/XHR answers too.
    stream_body: Option<Arc<Mutex<Vec<u8>>>>,
    /// What a YouTube video stream (SABR, `application/vnd.yt-ump`) said.
    ump: Option<Arc<Mutex<Ump>>>,
}

impl Exchange {
    /// The body's size: for a streaming response, as much as has been read.
    fn size(&self) -> usize {
        self.stream.as_ref().map_or(self.bytes, |s| s.bytes())
    }
}

// ---------------------------------------------------------------------
// YouTube's video stream: SABR answers are UMP, a sequence of parts
// (`varint(type) varint(size) payload`, research/youtube/02 §4.4). What a
// report wants from it is whether the server kept serving: the stream
// protection status (part 58: 1 OK, 2 attestation pending, 3 attestation
// required), SABR errors (44), redirects (43) and requests to reload the
// player response (46). The media itself (21) is only counted.

/// The parts of a UMP stream, read as it arrives.
#[derive(Default)]
struct Ump {
    /// Bytes of a part not yet complete.
    pending: Vec<u8>,
    /// Bytes of a large part (media) still to pass.
    skipping: usize,
    /// Part type → (count, bytes).
    parts: std::collections::BTreeMap<u64, (usize, usize)>,
    /// The protection statuses, in order.
    statuses: Vec<u64>,
    events: Vec<String>,
    /// Not UMP after all, or a part too large to keep.
    broken: bool,
}

/// Parts larger than this are passed over, not kept to be read.
const MAX_UMP_PART: usize = 256 << 10;
const MAX_UMP_EVENTS: usize = 100;

impl Ump {
    fn feed(&mut self, mut data: &[u8]) {
        if self.broken {
            return;
        }
        let pass = self.skipping.min(data.len());
        self.skipping -= pass;
        data = &data[pass..];
        if data.is_empty() {
            return;
        }
        self.pending.extend_from_slice(data);
        loop {
            let Some((kind, a)) = ump_varint(&self.pending) else { break };
            let Some((size, b)) = ump_varint(&self.pending[a..]) else { break };
            let (header, size) = (a + b, size as usize);
            if kind == 21 || size > MAX_UMP_PART {
                self.count(kind, size);
                let take = size.min(self.pending.len() - header);
                self.pending.drain(..header + take);
                self.skipping = size - take;
                if self.skipping > 0 {
                    break;
                }
                continue;
            }
            if self.pending.len() < header + size {
                break;
            }
            let payload: Vec<u8> = self.pending.drain(..header + size).skip(header).collect();
            self.count(kind, size);
            self.part(kind, &payload);
        }
        if self.pending.len() > MAX_UMP_PART + 16 {
            self.broken = true;
            self.pending = Vec::new();
        }
    }

    fn count(&mut self, kind: u64, size: usize) {
        let entry = self.parts.entry(kind).or_default();
        entry.0 += 1;
        entry.1 += size;
    }

    fn part(&mut self, kind: u64, payload: &[u8]) {
        let fields = protobuf_fields(payload);
        let int = |n: u32| fields.iter().find_map(|(f, v)| (*f == n).then_some(v).and_then(|v| v.as_int()));
        let text = |n: u32| fields.iter().find_map(|(f, v)| (*f == n).then_some(v).and_then(|v| v.as_text()));
        let event = match kind {
            58 => {
                let status = int(1).unwrap_or(0);
                self.statuses.push(status);
                format!("stream protection status {status} ({}), max retries {}", protection_status(status), int(2).map_or("-".into(), |n| n.to_string()))
            }
            44 => format!("SABR error: type {:?}, code {}", text(1).unwrap_or_default(), int(2).map_or("-".into(), |n| n.to_string())),
            43 => format!("SABR redirect to {}", text(1).unwrap_or_default()),
            46 => "the server asks to reload the player response".into(),
            _ => return,
        };
        if self.events.len() < MAX_UMP_EVENTS {
            self.events.push(event);
        }
    }

    /// The parts, "58×1 (4 B), 21×6 (1.2 MB)", most bytes first.
    fn summary(&self) -> String {
        let mut parts: Vec<_> = self.parts.iter().collect();
        parts.sort_by(|a, b| b.1.1.cmp(&a.1.1).then(a.0.cmp(b.0)));
        parts.iter().map(|(kind, (count, bytes))| format!("{kind}{}×{count} ({})", ump_name(**kind).map_or(String::new(), |n| format!(" {n}")), size_text(*bytes))).collect::<Vec<_>>().join(", ")
    }
}

/// The protection statuses of a page's video stream, as runs in order:
/// "2 ×14 (attestation pending, …), then 3 ×2 (…)".
fn protection_summary(statuses: &[u64]) -> String {
    if statuses.is_empty() {
        return "none sent".into();
    }
    let mut runs: Vec<(u64, usize)> = Vec::new();
    for &s in statuses {
        match runs.last_mut() {
            Some((last, n)) if *last == s => *n += 1,
            _ => runs.push((s, 1)),
        }
    }
    runs.iter().map(|(s, n)| format!("{s} ×{n} ({})", protection_status(*s))).collect::<Vec<_>>().join(", then ")
}

fn protection_status(status: u64) -> &'static str {
    match status {
        1 => "OK",
        2 => "attestation pending, a grace of about 1–2 MB",
        3 => "attestation required or rejected: the stream stops",
        _ => "unknown",
    }
}

fn ump_name(kind: u64) -> Option<&'static str> {
    Some(match kind {
        20 => "MEDIA_HEADER",
        21 => "MEDIA",
        22 => "MEDIA_END",
        35 => "NEXT_REQUEST_POLICY",
        42 => "FORMAT_INITIALIZATION_METADATA",
        43 => "SABR_REDIRECT",
        44 => "SABR_ERROR",
        46 => "RELOAD_PLAYER_RESPONSE",
        57 => "SABR_CONTEXT_UPDATE",
        58 => "STREAM_PROTECTION_STATUS",
        _ => return None,
    })
}

fn size_text(bytes: usize) -> String {
    match bytes {
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / f64::from(1 << 20)),
        b if b >= 1 << 10 => format!("{:.1} kB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

/// A UMP varint: the count of leading 1-bits of the first byte gives its length.
fn ump_varint(b: &[u8]) -> Option<(u64, usize)> {
    let first = *b.first()?;
    let len = match first {
        0x00..=0x7f => 1,
        0x80..=0xbf => 2,
        0xc0..=0xdf => 3,
        0xe0..=0xef => 4,
        _ => 5,
    };
    let b = b.get(..len)?;
    let at = |i: usize| u64::from(b[i]);
    let value = match len {
        1 => at(0),
        2 => (at(0) & 0x3f) | at(1) << 6,
        3 => (at(0) & 0x1f) | at(1) << 5 | at(2) << 13,
        4 => (at(0) & 0x0f) | at(1) << 4 | at(2) << 12 | at(3) << 20,
        _ => u64::from(u32::from_le_bytes([b[1], b[2], b[3], b[4]])),
    };
    Some((value, len))
}

enum Proto<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

impl<'a> Proto<'a> {
    fn as_int(&self) -> Option<u64> {
        match self {
            Proto::Int(n) => Some(*n),
            Proto::Bytes(_) => None,
        }
    }

    fn as_text(&self) -> Option<String> {
        match self {
            Proto::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
            Proto::Int(_) => None,
        }
    }
}

/// The top-level fields of a protobuf message, as far as it reads.
fn protobuf_fields(mut b: &[u8]) -> Vec<(u32, Proto<'_>)> {
    fn leb128(b: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = b.split_first()?;
            *b = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(value);
            }
        }
        None
    }
    let mut fields = Vec::new();
    while !b.is_empty() {
        let Some(key) = leb128(&mut b) else { break };
        let (field, wire) = ((key >> 3) as u32, key & 7);
        let value = match wire {
            0 => match leb128(&mut b) {
                Some(n) => Proto::Int(n),
                None => break,
            },
            2 => {
                let Some(len) = leb128(&mut b).map(|n| n as usize).filter(|n| *n <= b.len()) else { break };
                let (bytes, rest) = b.split_at(len);
                b = rest;
                Proto::Bytes(bytes)
            }
            1 | 5 => {
                let width = if wire == 1 { 8 } else { 4 };
                let Some(bytes) = b.get(..width) else { break };
                b = &b[width..];
                Proto::Int(bytes.iter().rev().fold(0, |n, &x| n << 8 | u64::from(x)))
            }
            _ => break,
        };
        fields.push((field, value));
    }
    fields
}

struct Log {
    exchanges: VecDeque<Exchange>,
    kept: usize,
}

static LOG: Mutex<Log> = Mutex::new(Log { exchanges: VecDeque::new(), kept: 0 });

/// Whether a content type is text-readable (documents, stylesheets, scripts, JSON, XML, SVG).
fn is_text_content_type(content_type: &str) -> bool {
    content_type.starts_with("text/")
        || ["json", "javascript", "ecmascript", "xml", "svg", "x-www-form-urlencoded"]
            .iter()
            .any(|t| content_type.contains(t))
}

/// Whether a response's body is worth keeping in memory for DevTools preview,
/// inspection, download, and bug reports.
fn keeps_body(e: &slop_net::Exchange, content_type: &str, len: usize) -> bool {
    use slop_net::Destination as D;
    if len == 0 || len > MAX_BODY {
        return false;
    }
    if is_text_content_type(content_type) {
        return true;
    }
    match e.options.destination {
        D::Image => true,
        D::Script | D::Style | D::Frame | D::Fetch => true,
        D::Font | D::Media | D::Unknown => content_type.starts_with("image/") || len <= MAX_OTHER_BINARY_BODY,
    }
}

/// Whether a kept body should be written into a saved bug report (`resources/`).
/// Keeps bug reports compact (text/SVG only, matching previous behaviour).
fn keeps_body_for_report(destination: &str, content_type: &str) -> bool {
    if is_text_content_type(content_type) {
        return true;
    }
    !matches!(destination, "Image" | "Font" | "Media")
        && !content_type.starts_with("image/")
        && !content_type.starts_with("font/")
        && !content_type.starts_with("audio/")
        && !content_type.starts_with("video/")
}

/// The observer for the window's network client.
pub fn observer() -> slop_net::Observer {
    Arc::new(|e: &slop_net::Exchange| {
        let content_type = e.result.ok().and_then(|r| r.content_type()).unwrap_or_default().to_ascii_lowercase();
        let body = e.result.ok().filter(|r| keeps_body(e, &content_type, r.body.len())).map(|r| Arc::new(r.body.clone()));
        // A YouTube video stream is read as it arrives, for what the server says of it.
        let is_yt_ump = content_type.starts_with("application/vnd.yt-ump");
        let ump = e.stream.filter(|_| is_yt_ump).map(|watch| {
            let ump = Arc::new(Mutex::new(Ump::default()));
            let fed = ump.clone();
            watch.tap(move |data| fed.lock().unwrap_or_else(|e| e.into_inner()).feed(data));
            ump
        });
        // Capture up to MAX_STREAM_CAPTURE bytes for streamed non-media responses (e.g. fetch() JSON/text/images).
        let capture_stream = body.is_none()
            && !is_yt_ump
            && !content_type.starts_with("video/")
            && !content_type.starts_with("audio/")
            && !content_type.contains("event-stream")
            && e.options.destination != slop_net::Destination::Media;
        let stream_body = e.stream.filter(|_| capture_stream).map(|watch| {
            let buf = Arc::new(Mutex::new(Vec::new()));
            let fed = buf.clone();
            watch.tap(move |data| {
                let mut b = fed.lock().unwrap_or_else(|e| e.into_inner());
                let rem = MAX_STREAM_CAPTURE.saturating_sub(b.len());
                if rem > 0 {
                    b.extend_from_slice(&data[..data.len().min(rem)]);
                }
            });
            buf
        });
        let exchange = Exchange {
            at: Instant::now(),
            method: e.method.to_string(),
            url: e.url.to_string(),
            outcome: e.result.map(|r| r.status).map_err(|error| error.to_string()),
            blocked: matches!(e.result, Err(slop_net::NetError::Blocked)),
            cached: e.cached,
            elapsed: e.elapsed,
            bytes: e.result.map_or(0, |r| r.body.len()),
            content_type,
            destination: if e.options.navigation { "Document".into() } else { format!("{:?}", e.options.destination) },
            navigation: e.options.navigation,
            referrer: e.options.referrer.as_ref().map(Url::to_string).unwrap_or_default(),
            location: e.result.ok().and_then(|r| r.headers.get("location")).unwrap_or_default().to_string(),
            headers: e.result.map(|r| r.headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()).unwrap_or_default(),
            ump,
            stream: e.stream.cloned(),
            stream_body,
            body,
        };
        if !exchange.blocked && !exchange.outcome.as_ref().is_ok_and(|s| *s < 400) {
            let status = match &exchange.outcome {
                Ok(status) => status.to_string(),
                Err(error) => format!("ERROR {}", short(error, 300)),
            };
            crate::diag::event("request_failed", &[("status", status), ("method", exchange.method.clone()), ("url", short(&exchange.url, 600))]);
        }
        let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
        log.kept += exchange.body.as_ref().map_or(0, |b| b.len());
        log.exchanges.push_back(exchange);
        while log.exchanges.len() > MAX_EXCHANGES {
            let gone = log.exchanges.pop_front().and_then(|e| e.body).map_or(0, |b| b.len());
            log.kept -= gone;
        }
        // Over budget: the oldest bodies go, their requests stay.
        if log.kept > BODY_BUDGET {
            let Log { exchanges, kept } = &mut *log;
            for old in exchanges.iter_mut() {
                if *kept <= BODY_BUDGET * 3 / 4 {
                    break;
                }
                *kept -= old.body.take().map_or(0, |b| b.len());
                old.stream_body.take();
            }
        }
    })
}

/// `SLOP_DEBUG_SABR` (CLI modes): each YouTube video stream request seen
/// so far, with its size and protection statuses, and their summary.
pub fn sabr_report() -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let mut all = Vec::new();
    let mut bytes = 0;
    let first = exchanges_since(None).first().map(|e| e.at);
    for e in exchanges_since(None) {
        let Some(ump) = &e.ump else { continue };
        let ump = ump.lock().unwrap_or_else(|e| e.into_inner());
        let size = e.size();
        bytes += size;
        let at = first.map_or(0, |t| e.at.saturating_duration_since(t).as_millis());
        let _ = writeln!(out, "[sabr] {at} ms {} status {:?}{}", size_text(size), ump.statuses, ump.events.iter().filter(|e| !e.starts_with("stream protection")).map(|e| format!("; {e}")).collect::<String>());
        all.extend(ump.statuses.iter().copied());
    }
    let _ = writeln!(out, "[sabr] {} received; stream protection status: {}", size_text(bytes), protection_summary(&all));
    out
}

/// The requests made since `since` (all that are remembered, without it).
fn exchanges_since(since: Option<Instant>) -> Vec<Exchange> {
    let log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    log.exchanges.iter().filter(|e| since.is_none_or(|t| e.at >= t)).cloned().collect()
}

/// Structured network entry exposed to DevTools Network tab and CDP Network domain.
#[derive(Clone, Debug)]
pub(crate) struct NetEntry {
    pub id: usize,
    pub start_ms: f64,
    pub elapsed_ms: f64,
    pub method: String,
    pub url: String,
    pub status: Option<u16>,
    pub error: Option<String>,
    pub blocked: bool,
    pub cached: bool,
    pub bytes: usize,
    pub content_type: String,
    pub destination: String,
    pub referrer: String,
    pub headers: Vec<(String, String)>,
    pub body_preview: Option<String>,
    pub raw_body: Option<Arc<Vec<u8>>>,
}

/// Returns structured network entries recorded since `since` (oldest first).
pub(crate) fn net_entries_since(since: Option<Instant>) -> Vec<NetEntry> {
    let list = exchanges_since(since);
    let first = list.first().map(|e| e.at);
    list.iter()
        .enumerate()
        .map(|(idx, e)| {
            let start_ms = first.map_or(0.0, |t| e.at.saturating_duration_since(t).as_secs_f64() * 1000.0);
            let (status, error) = match &e.outcome {
                Ok(code) => (Some(*code), None),
                Err(err) => (None, Some(err.clone())),
            };
            let raw_body: Option<Arc<Vec<u8>>> = e.body.clone().or_else(|| {
                let sb = e.stream_body.as_ref()?;
                let data = sb.lock().unwrap_or_else(|e| e.into_inner());
                (!data.is_empty()).then(|| Arc::new(data.clone()))
            });
            let body_preview = raw_body.as_ref().and_then(|b| {
                let sample = &b[..b.len().min(1024)];
                let known_binary = (e.content_type.starts_with("image/") && !e.content_type.contains("svg"))
                    || e.content_type.starts_with("font/")
                    || e.content_type.starts_with("audio/")
                    || e.content_type.starts_with("video/")
                    || e.content_type.contains("octet-stream")
                    || e.content_type.contains("wasm")
                    || e.content_type.contains("pdf");
                let text_ok = is_text_content_type(&e.content_type)
                    || (!known_binary && !sample.contains(&0) && std::str::from_utf8(sample).is_ok());
                if !text_ok {
                    return None;
                }
                let take = b.len().min(65_536);
                let mut s = String::from_utf8_lossy(&b[..take]).into_owned();
                if b.len() > take {
                    s.push_str(&format!("\n… ({} bytes total)", b.len()));
                }
                Some(s)
            });
            NetEntry {
                id: idx + 1,
                start_ms,
                elapsed_ms: e.elapsed.as_secs_f64() * 1000.0,
                method: e.method.clone(),
                url: e.url.clone(),
                status,
                error,
                blocked: e.blocked,
                cached: e.cached,
                bytes: e.size(),
                content_type: e.content_type.clone(),
                destination: e.destination.clone(),
                referrer: e.referrer.clone(),
                headers: e.headers.clone(),
                body_preview,
                raw_body,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------
// The errors of a load, listed (a click on the toolbar's count of them).

/// The address of the page that lists a load's errors.
pub const ERRORS: &str = "about:errors";

/// The list as it was made at the last click on the toolbar's line.
static ERROR_LIST: Mutex<String> = Mutex::new(String::new());

pub fn errors_page(theme: &crate::theme::Theme) -> crate::Page {
    let list = ERROR_LIST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let body = if list.is_empty() { "<div class=card><h1>Fel</h1><p>Klicka på felmarkeringen eller laddningsraden i verktygsfältet för att se en sidas fel här.</p></div>".to_string() } else { list };
    crate::Page::from_html(
        Url::parse(ERRORS).unwrap(),
        &format!(
            "<!doctype html><title>Fel</title>{}<style>.wrap{{max-width:1000px}} .row{{font-size:13px;overflow-wrap:anywhere}} .row b{{display:inline;margin-right:8px}} pre{{font-size:12px;white-space:pre-wrap;overflow-wrap:anywhere;margin:4px 0 0}} .bad{{color:var(--danger)}}</style><div class=wrap>{body}</div>",
            theme.page_css()
        ),
    )
}

/// What the toolbar's count of errors counts, written out: the uncaught
/// script errors in `console`, the requests among `network` that failed,
/// and (not counted as errors) those the content blocker refused.
fn error_list(page: &str, console: &[String], network: &[Exchange]) -> String {
    let escape = crate::escape;
    // A script error is its line and the lines of its stack after it.
    let mut scripts: Vec<String> = Vec::new();
    let mut within = false;
    for line in console {
        if line.starts_with('✖') {
            scripts.push(line.clone());
            within = true;
        } else if within && line.starts_with(' ') {
            if let Some(last) = scripts.last_mut() {
                let _ = write!(last, "\n{line}");
            }
        } else {
            within = false;
        }
    }
    let failed: Vec<&Exchange> = network.iter().filter(|e| !e.blocked && !e.outcome.as_ref().is_ok_and(|s| *s < 400)).collect();
    let blocked: Vec<&Exchange> = network.iter().filter(|e| e.blocked).collect();
    let link = |url: &str| format!("<a href=\"{0}\">{0}</a>", escape(url));
    let mut html = format!("<h1>Fel på sidan</h1><p>{}</p>", escape(page));
    let _ = write!(html, "<h2>Skriptfel ({})</h2>", scripts.len());
    for error in &scripts {
        let _ = write!(html, "<div class=row><pre class=bad>{}</pre></div>", escape(error));
    }
    let _ = write!(html, "<h2>Misslyckade förfrågningar ({})</h2>", failed.len());
    for e in &failed {
        let status = match &e.outcome {
            Ok(status) => status.to_string(),
            Err(error) => error.clone(),
        };
        let from = if e.referrer.is_empty() { String::new() } else { format!(" · från {}", escape(&e.referrer)) };
        let _ = write!(html, "<div class=row><b class=bad>{}</b>{}<div class=muted>{} · {}{from}</div></div>", escape(&status), link(&e.url), escape(&e.method), escape(&e.destination));
    }
    let _ = write!(html, "<h2>Blockerade av annonsblockeraren ({})</h2><p>Räknas inte som fel.</p>", blocked.len());
    for e in &blocked {
        let _ = write!(html, "<div class=row>{}</div>", escape(&e.url));
    }
    html
}

impl App {
    /// A click on the toolbar's line about the load: its errors, in a new tab.
    pub(crate) fn show_load_errors(&mut self) {
        let page = self.current.as_ref().map(Url::to_string).unwrap_or_default();
        let list = error_list(&page, &self.console, &exchanges_since(self.load_info.started));
        *ERROR_LIST.lock().unwrap_or_else(|e| e.into_inner()) = list;
        self.open_tab(Url::parse(ERRORS).ok(), true);
    }
}

// ---------------------------------------------------------------------
// What is taken from the window when the dialog opens.

/// A picture to save as PNG: `0xRRGGBB` pixels.
struct Shot {
    width: usize,
    height: usize,
    pixels: Vec<u32>,
}

/// One file of a report: its name in the folder, what it is, and its contents.
struct File {
    name: String,
    about: &'static str,
    data: Vec<u8>,
}

/// Everything about the shown page, ready to be written.
pub struct Capture {
    taken: SystemTime,
    /// Facts about the page and the window, in the order they are listed.
    info: Vec<(&'static str, String)>,
    /// The window as it was, and the whole page from its top.
    window: Shot,
    page: Option<Shot>,
    files: Vec<File>,
    network: Vec<Exchange>,
    /// When the shown page's load started, for the times in the network log.
    load_started: Option<Instant>,
    /// The shown page's address without its fragment.
    page_url: String,
}

/// The whole page is painted down to this many device pixels.
const MAX_PAGE_SHOT: usize = 16_000;

/// `div#main.wide.dark`, for telling elements apart in the dumps.
pub(crate) fn describe(dom: &Document, node: NodeId) -> String {
    match dom.nodes.get(node).map(|n| &n.data) {
        Some(NodeData::Element(e)) => {
            let mut out = e.name.clone();
            if let Some(id) = e.attr("id").filter(|v| !v.is_empty()) {
                let _ = write!(out, "#{id}");
            }
            for class in e.attr("class").unwrap_or_default().split_whitespace().take(6) {
                let _ = write!(out, ".{class}");
            }
            out
        }
        Some(NodeData::Text(_)) => "#text".into(),
        Some(NodeData::Document) => "#document".into(),
        Some(_) => "#node".into(),
        None => "#gone".into(),
    }
}

/// At most `max` characters of `s` on one line.
pub(crate) fn short(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).map(|c| if c.is_control() { ' ' } else { c }).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// The document as an indented tree: node numbers (as the layout dumps use
/// them), elements with their attributes, text, and each element's border
/// box on the page (`x,y wxh`, CSS px) where layout made one.
pub(crate) fn dom_tree(dom: &Document, boxes: &HashMap<NodeId, [f32; 4]>) -> String {
    let mut out = String::new();
    // (node, depth, a shadow root)
    let mut stack = vec![(Document::ROOT, 0usize, false)];
    while let Some((node, depth, shadow)) = stack.pop() {
        let Some(n) = dom.nodes.get(node) else { continue };
        let _ = write!(out, "{:indent$}{node} ", "", indent = depth * 2);
        match &n.data {
            NodeData::Element(e) => {
                let _ = write!(out, "<{}", e.name);
                for a in &e.attrs {
                    let _ = write!(out, " {}=\"{}\"", a.name, short(&a.value, 200));
                }
                out.push('>');
                match boxes.get(&node) {
                    Some([x, y, w, h]) => {
                        let _ = write!(out, "  [{x:.1},{y:.1} {w:.1}x{h:.1}]");
                    }
                    None => out.push_str("  [no box]"),
                }
            }
            NodeData::Text(t) if t.trim().is_empty() => {
                let _ = write!(out, "#text (whitespace, {} chars)", t.chars().count());
            }
            NodeData::Text(t) => {
                let _ = write!(out, "#text {:?}", short(t, 160));
            }
            NodeData::Comment(t) => {
                let _ = write!(out, "<!--{}-->", short(t, 80));
            }
            NodeData::Doctype { name, .. } => {
                let _ = write!(out, "<!doctype {name}>");
            }
            NodeData::Document => out.push_str("#document"),
            _ if shadow => out.push_str("#shadow-root"),
            _ => out.push_str("#fragment"),
        }
        out.push('\n');
        for &child in n.children.iter().rev() {
            stack.push((child, depth + 1, false));
        }
        if let Some(contents) = n.template_contents {
            stack.push((contents, depth + 1, false));
        }
        if let Some(root) = n.shadow_root {
            stack.push((root, depth + 1, true));
        }
    }
    out
}

/// The document as markup, with its shadow trees as declarative templates
/// (what `--dom` prints).
pub(crate) fn dom_markup(dom: &Document) -> String {
    let roots: Vec<_> = dom.composed_descendants(Document::ROOT).filter(|&n| dom.is_shadow_root(n)).collect();
    let options = slop_html::SerializeOptions { serializable_shadow_roots: true, shadow_roots: &roots };
    dom.get_html(Document::ROOT, &options)
}

pub(crate) fn layout_boxes_tsv(dom: &Document, layout: &slop_layout::LayoutResult, filter: Option<&str>) -> String {
    let filter_lc = filter.map(str::to_ascii_lowercase);
    let matches = |desc: &str| filter_lc.as_deref().is_none_or(|f| desc.to_ascii_lowercase().contains(f));
    let mut out = String::from("list\tnode\telement\tx\ty\tw\th\thit\tlayer\n");
    for (list, areas) in [("box", &layout.boxes), ("fixed-box", &layout.fixed_boxes), ("link", &layout.links), ("fixed-link", &layout.fixed_links)] {
        for b in areas {
            let desc = describe(dom, b.node);
            if matches(&desc) {
                let _ = writeln!(out, "{list}\t{}\t{desc}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{}\t{}", b.node, b.x, b.y, b.w, b.h, b.hit, b.layer);
            }
        }
    }
    let _ = writeln!(out, "\npage height {} · canvas colour {:?} · {} sticky area(s)", layout.height, layout.background, layout.sticky.len());
    for (n, max) in &layout.scrollers {
        let desc = describe(dom, *n);
        if matches(&desc) {
            let _ = writeln!(out, "scroller\t{n}\t{desc}\tcan scroll {} right, {} down", max.x, max.y);
        }
    }
    out
}

pub(crate) fn display_items_txt(layout: &slop_layout::LayoutResult, last: Option<usize>) -> String {
    let slice = match last {
        Some(n) if n < layout.items.len() => &layout.items[layout.items.len() - n..],
        _ => &layout.items[..],
    };
    let mut out = String::new();
    for item in slice {
        let _ = writeln!(out, "{}", short(&format!("{item:?}"), 600));
    }
    out
}

pub(crate) fn computed_styles_txt(dom: &Document, layout: &slop_layout::LayoutResult, filter: Option<&str>) -> String {
    let Some(styles) = &layout.styles else {
        return String::from("(no computed styles retained)\n");
    };
    let filter_lc = filter.map(str::to_ascii_lowercase);
    let mut out = String::new();
    let max_bytes = 4 << 20;
    for (n, style) in styles.iter().enumerate() {
        let (Some(style), Some(_)) = (style, dom.element(n)) else { continue };
        let desc = describe(dom, n);
        if let Some(f) = &filter_lc
            && !desc.to_ascii_lowercase().contains(f)
            && n.to_string() != *f
        {
            continue;
        }
        let _ = writeln!(out, "{n} {desc}\n  {style:?}\n");
        if filter_lc.is_some() && out.len() >= max_bytes {
            let _ = writeln!(out, "... truncated at {} bytes ...", max_bytes);
            break;
        }
    }
    out
}

pub(crate) fn images_tsv(page: &crate::Page) -> String {
    let dom = &page.dom;
    let mut images = String::from("node\telement\tsource\tdecoded\n");
    for n in crate::image_elements(dom) {
        let decoded = page.images.get(&n).map_or("not loaded".to_string(), |p| format!("{}x{}{}", p.image.width, p.image.height, if p.vector.is_some() { " vector" } else { "" }));
        let _ = writeln!(images, "{n}\t{}\t{}\t{decoded}", describe(dom, n), crate::image_source(dom, n).unwrap_or_default());
    }
    let _ = writeln!(images, "\nbackground images decoded:");
    for (url, p) in &page.backgrounds {
        let _ = writeln!(images, "{}x{}\t{}", p.image.width, p.image.height, short(url, 300));
    }
    images
}

/// Process resident set size (working set) and private memory in bytes.
pub(crate) fn process_memory_bytes() -> (u64, u64) {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[allow(non_snake_case)]
        struct ProcessMemoryCountersEx {
            cb: u32,
            PageFaultCount: u32,
            PeakWorkingSetSize: usize,
            WorkingSetSize: usize,
            QuotaPeakPagedPoolUsage: usize,
            QuotaPagedPoolUsage: usize,
            QuotaPeakNonPagedPoolUsage: usize,
            QuotaNonPagedPoolUsage: usize,
            PagefileUsage: usize,
            PeakPagefileUsage: usize,
            PrivateUsage: usize,
        }
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn K32GetProcessMemoryInfo(process: *mut std::ffi::c_void, ppsmemCounters: *mut ProcessMemoryCountersEx, cb: u32) -> i32;
        }
        let mut info: ProcessMemoryCountersEx = unsafe { std::mem::zeroed() };
        info.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut info, info.cb) };
        if ok != 0 {
            return (info.WorkingSetSize as u64, info.PrivateUsage as u64);
        }
        (0, 0)
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(status) = std::fs::read_to_string("/proc/self/status") else { return (0, 0) };
        let kb = |prefix: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(prefix))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
                * 1024
        };
        (kb("VmRSS:"), kb("RssAnon:"))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        (0, 0)
    }
}

/// Bytes of HTTP response bodies currently pinned in the bug-report log.
pub(crate) fn log_body_bytes() -> usize {
    LOG.lock().unwrap_or_else(|e| e.into_inner()).kept
}

/// Memory breakdown of a process (browser or renderer) as a JSON object string.
#[allow(clippy::too_many_arguments)]
pub(crate) fn page_memory_json(
    page: Option<&crate::Page>,
    layout: Option<&slop_layout::LayoutResult>,
    canvas: &Canvas,
    shm_bytes: usize,
    scaled_bytes: usize,
    video_layers: usize,
    element_scroll_entries: usize,
) -> String {
    let (rss_bytes, private_bytes) = process_memory_bytes();
    let (alloc_slab_bytes, alloc_pooled_bytes) = {
        #[cfg(windows)]
        {
            crate::alloc::stats()
        }
        #[cfg(not(windows))]
        {
            (0usize, 0usize)
        }
    };
    let bugreport_bytes = log_body_bytes();
    let (dom_nodes, stylesheets, web_fonts, images_count, images_bytes, backgrounds_count, backgrounds_bytes) = match page {
        Some(p) => {
            let mut seen_imgs = std::collections::HashSet::new();
            let img_bytes: usize = p
                .images
                .values()
                .filter(|pic| seen_imgs.insert(Arc::as_ptr(&pic.image) as usize))
                .map(|pic| pic.image.rgba.len())
                .sum();
            let mut seen_bgs = std::collections::HashSet::new();
            let bg_bytes: usize = p
                .backgrounds
                .values()
                .filter(|pic| seen_bgs.insert(Arc::as_ptr(&pic.image) as usize))
                .map(|pic| pic.image.rgba.len())
                .sum();
            (p.dom.nodes.len(), p.sheets.len(), p.web_fonts.len(), p.images.len(), img_bytes, p.backgrounds.len(), bg_bytes)
        }
        None => (0, 0, 0, 0, 0, 0, 0),
    };
    let (layout_boxes, display_items, styles_count) = match layout {
        Some(l) => (
            l.boxes.len() + l.fixed_boxes.len() + l.links.len() + l.fixed_links.len(),
            l.items.len(),
            l.styles.as_ref().map_or(0, |s| s.iter().filter(|x| x.is_some()).count()),
        ),
        None => (0, 0, 0),
    };
    let canvas_bytes = canvas.pixels.len() * std::mem::size_of::<u32>();
    format!(
        "{{\"pid\":{},\"rss_bytes\":{rss_bytes},\"private_bytes\":{private_bytes},\"dom_nodes\":{dom_nodes},\"stylesheets\":{stylesheets},\"web_fonts\":{web_fonts},\"images_count\":{images_count},\"images_bytes\":{images_bytes},\"backgrounds_count\":{backgrounds_count},\"backgrounds_bytes\":{backgrounds_bytes},\"scaled_bytes\":{scaled_bytes},\"canvas_bytes\":{canvas_bytes},\"shm_bytes\":{shm_bytes},\"alloc_slab_bytes\":{alloc_slab_bytes},\"alloc_pooled_bytes\":{alloc_pooled_bytes},\"bugreport_bytes\":{bugreport_bytes},\"layout_boxes\":{layout_boxes},\"display_items\":{display_items},\"styles_count\":{styles_count},\"video_layers\":{video_layers},\"element_scroll_entries\":{element_scroll_entries}}}",
        std::process::id()
    )
}

/// Encode `(filename, bytes)` pairs into a compact bundle for IPC transfer.
pub(crate) fn encode_bundle(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for (name, data) in files {
        let nb = name.as_bytes();
        out.extend_from_slice(&(nb.len() as u32).to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}

/// Decode a bundle produced by [`encode_bundle`].
pub(crate) fn decode_bundle(mut bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let read_u32 = |b: &mut &[u8]| -> Option<usize> {
        let (head, rest) = b.split_at_checked(4)?;
        *b = rest;
        Some(u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize)
    };
    let Some(count) = read_u32(&mut bytes) else { return Vec::new() };
    let mut out = Vec::with_capacity(count.min(64));
    for _ in 0..count.min(64) {
        let Some(nlen) = read_u32(&mut bytes) else { break };
        let Some((nb, rest)) = bytes.split_at_checked(nlen) else { break };
        bytes = rest;
        let name = String::from_utf8_lossy(nb).into_owned();
        let Some(dlen) = read_u32(&mut bytes) else { break };
        let Some((db, rest)) = bytes.split_at_checked(dlen) else { break };
        bytes = rest;
        out.push((name, db.to_vec()));
    }
    out
}

/// Append files from a renderer `bugbundle` to a browser-side [`Capture`].
pub(crate) fn attach_bundle(capture: &mut Capture, bundle: &[u8]) {
    for (name, data) in decode_bundle(bundle) {
        let about: &'static str = match name.as_str() {
            "dom.html" => "The document from the renderer process, as markup.",
            "dom-tree.txt" => "The document tree from the renderer process, with element border boxes.",
            "page-text.txt" => "The page's text in reading order from the renderer process.",
            "layout-boxes.tsv" => "The layout boxes from the renderer process (CSS px).",
            "display-items.txt" => "The display list from the renderer process, in paint order.",
            "images.tsv" => "The images in the renderer process and whether each was decoded.",
            "memory.json" => "Memory breakdown of the renderer process.",
            _ => "Extra debug file from the renderer process.",
        };
        capture.files.push(File { name, about, data });
    }
}

fn text_file(name: &str, about: &'static str, text: String) -> File {
    File { name: name.into(), about, data: text.into_bytes() }
}

impl App {
    /// The facts about the shown page and the window that a bug report
    /// lists first (`report.json`'s `state`) and the debug server's `/state`
    /// answers with.
    pub(crate) fn facts(&mut self) -> Vec<(&'static str, String)> {
        let scale = self.scale();
        let (vw, vh) = self.viewport_css();
        let max_scroll = self.max_scroll();
        let (_, selected) = self.selected();
        let (_, toolbar_line, _) = self.toolbar_info();
        let mut info: Vec<(&'static str, String)> = Vec::new();
        let some = |u: &Option<Url>| u.as_ref().map(|x| redact_url(&x.to_string())).unwrap_or_default();

        info.push(("address", some(&self.current)));
        info.push(("address_field", redact_url(&self.address)));
        if let Some(page) = &self.page {
            info.push(("page_url", redact_url(&page.url.to_string())));
            info.push(("base_url", redact_url(&page.base.to_string())));
            info.push(("title", page.title.clone().unwrap_or_default()));
        }
        info.push(("build", crate::build_info()));
        info.push(("system", format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)));
        info.push(("window_px", format!("{}x{}", self.canvas.width, self.canvas.height)));
        info.push(("scale_factor", scale.to_string()));
        info.push(("zoom", self.zoom.to_string()));
        info.push(("zoom_mode", if self.settings.zoom_text_only { "text" } else { "full" }.into()));
        info.push(("zoom_text_only", self.settings.zoom_text_only.to_string()));
        info.push(("vertical_tabs", self.settings.vertical_tabs.to_string()));
        info.push(("vertical_tabs_mode", self.settings.vertical_tabs_mode.key().into()));
        info.push(("sidebar_width_css", self.sidebar_docked_width_css().to_string()));
        info.push(("toolbar_height_px", (self.toolbar_height() * scale).to_string()));
        info.push(("viewport_css", format!("{vw}x{vh}")));
        info.push(("loaded_for_viewport_css", format!("{}x{}", self.load_viewport.0, self.load_viewport.1)));
        info.push(("scroll_y_css", self.scroll_y.to_string()));
        info.push(("max_scroll_y_css", max_scroll.to_string()));
        info.push(("page_height_css", self.layout.as_ref().map(|(_, l)| l.height.to_string()).unwrap_or_default()));
        info.push(("cursor_px", format!("{},{}", self.cursor.0, self.cursor.1)));
        info.push(("loading", self.loading.to_string()));
        info.push(("scripts_enabled", self.scripts.to_string()));
        info.push(("page_scripts_running", self.live.to_string()));
        info.push(("page_scripts_emptied", self.scripts_emptied.to_string()));
        info.push(("adblock", if crate::adblock::enabled() { "on" } else { "off" }.into()));
        info.push(("settings", self.settings.serialize().trim_end().replace('\t', "=").replace('\n', "; ")));
        info.push(("toolbar_line", toolbar_line));
        info.push(("load_stage", self.load_info.stage.to_string()));
        info.push(("shown_after_ms", self.load_info.shown_after.map(|d| d.as_millis().to_string()).unwrap_or_default()));
        info.push(("load_phases_ms", self.load_info.phases.iter().map(|(name, d)| format!("{name}: {}", d.as_millis())).collect::<Vec<_>>().join("; ")));
        info.push(("pictures_arrived_of_asked", format!("{}/{}", self.load_info.images.0, self.load_info.images.1)));
        info.push(("find", self.find.as_ref().map(|f| f.0.clone()).unwrap_or_default()));
        info.push((
            "find_matches",
            if self.find.is_some() && self.remote.is_some() {
                let (c, t) = self.remote_find;
                format!("{}/{}", if t == 0 { 0 } else { c % t + 1 }, t)
            } else {
                String::new()
            },
        ));
        info.push(("zoom", format!("{:.2}", self.zoom)));
        info.push(("selected_text", short(&selected, 2000)));
        info.push(("console_open", self.show_console.to_string()));
        info.push(("back_list", self.history.iter().map(|u| redact_url(&u.to_string())).collect::<Vec<_>>().join(" ")));
        info.push(("forward_list", self.forward.iter().map(|u| redact_url(&u.to_string())).collect::<Vec<_>>().join(" ")));
        let environment: Vec<String> = std::env::vars()
            .filter(|(k, _)| k.starts_with("SLOP_"))
            .map(|(k, v)| {
                if k == "SLOP_COOKIE" || k == "SLOP_VAULT_KEY" || k.contains("TOKEN") || k.contains("SECRET") {
                    format!("{k}=[REDACTED]")
                } else {
                    format!("{k}={v}")
                }
            })
            .collect();
        info.push(("environment", environment.join(" ")));
        let net = self.client.stats() - self.load_info.stats_start;
        info.push(("requests_since_load", format!("{} requests, {} from cache, {} bytes, {} failed, {} blocked", net.requests, net.cached, net.bytes, net.failed, net.blocked)));
        info.push(("script_errors", crate::script_errors(&self.console).to_string()));
        info
    }
}

impl App {
    /// Take everything a report holds from the window as it is now.
    pub(crate) fn capture_bug(&mut self) -> Capture {
        // A whole paint without menus: the canvas then is what the user saw.
        self.full_redraw.set(true);
        self.redraw();
        let started = Instant::now();
        let window = Shot { width: self.canvas.width, height: self.canvas.height, pixels: self.canvas.pixels.clone() };
        let page_scale = self.page_scale();
        let under_cursor = self.element_under_cursor();
        let mut info = self.facts();
        let mut files = Vec::new();
        let some = |u: &Option<Url>| u.as_ref().map(|x| redact_url(&x.to_string())).unwrap_or_default();

        let mut tabs = String::new();
        for i in 0..self.tabs.len() {
            let url = if i == self.active { some(&self.current) } else { some(&self.tabs[i].current) };
            let _ = writeln!(tabs, "{}\t{}\t{url}\t{}", i + 1, if i == self.active { "shown" } else { "" }, self.tab_title(i));
        }
        files.push(text_file("tabs.tsv", "The open tabs: number, which is shown, address, title.", tabs));
        files.push(text_file("console.txt", "The page's console, oldest first. Lines that start with ✖ are uncaught script errors.", self.console.join("\n") + "\n"));
        files.push(text_file(
            "log.txt",
            "The browser's log, last lines (all tabs and processes): navigations, loads, failed requests, crashes and panics with their backtraces, and what the renderer and media processes printed. The whole file is logs/slopbrowse.log in the profile.",
            crate::diag::recent(800).join("\n") + "\n",
        ));

        let mut shot = None;
        if let Some(page) = &self.page {
            let dom = &page.dom;
            let node_line = |n: Option<NodeId>| n.map(|n| format!("{n} {}", describe(dom, n))).unwrap_or_default();
            info.push(("focused_element", node_line(self.focus)));
            info.push(("hovered_element", node_line(self.hovered)));
            info.push(("element_under_cursor", node_line(under_cursor)));
            info.push(("dom_nodes", dom.nodes.len().to_string()));
            info.push(("style_sheets", page.sheets.len().to_string()));
            info.push(("web_fonts", page.web_fonts.iter().map(|f| format!("{}{}{}", f.family, if f.bold { " bold" } else { "" }, if f.italic { " italic" } else { "" })).collect::<Vec<_>>().join(", ")));
            info.push(("element_scroll", self.element_scroll.iter().map(|(n, at)| format!("{n} {}: {},{}", describe(dom, *n), at.x, at.y)).collect::<Vec<_>>().join("; ")));
            if matches!(page.url.scheme(), "http" | "https") {
                let names_only = redact_cookie_header(&self.client.cookies_for(&page.url));
                info.push(("cookies_scripts_see", names_only));
            }
            files.push(text_file("dom.html", "The document as it is now, after scripts, as markup (shadow trees as declarative templates).", dom_markup(dom)));

            // The pictures of the page: what each element asks for and what was decoded.
            files.push(text_file("images.tsv", "Every picture element with its source and the size decoded (or that nothing was), then the background images.", images_tsv(page)));

            // The style sheets and scripts the document names.
            let mut parts = String::from("kind\tnode\twhere\n");
            for n in dom.composed_descendants(Document::ROOT) {
                let Some(e) = dom.element(n) else { continue };
                if e.is_html("link") && e.attr("rel").is_some_and(|r| r.split_ascii_whitespace().any(|w| w.eq_ignore_ascii_case("stylesheet"))) {
                    let href = e.attr("href").unwrap_or_default();
                    let url = page.base.join(href.trim()).map(|u| u.to_string()).unwrap_or_else(|_| href.to_string());
                    let _ = writeln!(parts, "stylesheet\t{n}\t{url}\tmedia={}", e.attr("media").unwrap_or_default());
                } else if crate::is_style_element(e) {
                    let _ = writeln!(parts, "style\t{n}\tinline, {} bytes (in dom.html)", dom.text_content(n).len());
                }
            }
            for (n, source, deferred) in crate::collect_scripts(dom, &page.base, true).scripts {
                let (kind, place) = match source {
                    crate::Source::Inline(code) => ("script", format!("inline, {} bytes (in dom.html)", code.len())),
                    crate::Source::InlineModule(code) => ("module", format!("inline, {} bytes (in dom.html)", code.len())),
                    crate::Source::External(u) => ("script", u.to_string()),
                    crate::Source::ExternalModule(u) => ("module", u.to_string()),
                };
                let _ = writeln!(parts, "{kind}\t{n}\t{place}{}", if deferred { "\tdeferred" } else { "" });
            }
            files.push(text_file("stylesheets-and-scripts.tsv", "The style sheets and scripts the document names, in order. The fetched ones are in network.tsv, with their contents under resources/.", parts));

            if let Some((_, layout)) = &self.layout {
                let boxes = crate::script::element_boxes(layout, self.scroll_y);
                files.push(text_file("dom-tree.txt", "The document as an indented tree: node number, element or text, and the element's border box on the page [x,y wxh] in CSS px.", dom_tree(dom, &boxes)));
                files.push(text_file("page-text.txt", "The page's text in reading order as laid out, one line per line box (what --dump prints).", layout.text()));

                files.push(text_file("layout-boxes.tsv", "The boxes layout made, in layout order: element border boxes and link areas in page coordinates (CSS px); the fixed ones in viewport coordinates.", layout_boxes_tsv(dom, layout, None)));
                files.push(text_file("display-items.txt", "The display list, in paint order: what is drawn where (CSS px), one item per line, long ones cut.", display_items_txt(layout, None)));

                if layout.styles.is_some() {
                    files.push(text_file("computed-styles.txt", "The computed style of every element, by node number (as in dom-tree.txt).", computed_styles_txt(dom, layout, None)));
                }

                // The whole page from its top, as wide as the window shows it.
                let height = ((layout.height * page_scale).ceil() as usize).clamp(1, MAX_PAGE_SHOT);
                let mut canvas = Canvas::new(self.canvas.width.max(1), height);
                let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
                view::paint_viewport(&mut canvas, &mut self.fonts, layout, &pictures, &mut view::ScaledImages::default(), 0.0, page_scale, 0);
                info.push(("page_shot_cut", ((layout.height * page_scale).ceil() as usize > MAX_PAGE_SHOT).to_string()));
                shot = Some(Shot { width: canvas.width, height: canvas.height, pixels: canvas.pixels });
            }
        }
        if std::env::var_os("SLOP_TIMING").is_some() {
            eprintln!("[timing] bug report captured in {} ms", started.elapsed().as_millis());
        }
        Capture {
            taken: SystemTime::now(),
            info,
            window,
            page: shot,
            files,
            network: exchanges_since(self.load_info.started),
            load_started: self.load_info.started,
            page_url: self.page.as_ref().map(|p| redact_url(&p.url.without_fragment().to_string())).unwrap_or_default(),
        }
    }
}

// ---------------------------------------------------------------------
// Writing a report.

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = ((doy - (153 * mp + 2) / 5 + 1) as u32, if mp < 10 { mp + 3 } else { mp - 9 } as u32);
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `2026-12-08_14-03-59` (UTC), a folder name that sorts by time.
fn stamp(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (y, m, d) = civil(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}_{:02}-{:02}-{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A PNG of `0xRRGGBB` pixels, compressed (screenshots of pages are mostly
/// flat colour: a tenth of the stored size).
/// Encodes an `0x00RRGGBB` pixel buffer (`width × height`) as a PNG file.
pub(crate) fn encode_png_rgb(width: usize, height: usize, pixels: &[u32]) -> Vec<u8> {
    png(&Shot { width, height, pixels: pixels.to_vec() })
}

fn png(shot: &Shot) -> Vec<u8> {
    let (w, h) = (shot.width, shot.height);
    let mut raw = Vec::with_capacity((w * 3 + 1) * h);
    for row in shot.pixels.chunks(w.max(1)).take(h) {
        // Filter 1 (Sub): each byte minus the same channel of the pixel before.
        raw.push(1);
        let mut before = [0u8; 3];
        for &p in row {
            let rgb = [(p >> 16) as u8, (p >> 8) as u8, p as u8];
            raw.extend([rgb[0].wrapping_sub(before[0]), rgb[1].wrapping_sub(before[1]), rgb[2].wrapping_sub(before[2])]);
            before = rgb;
        }
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        out.extend((data.len() as u32).to_be_bytes());
        let at = out.len();
        out.extend(kind);
        out.extend(data);
        let crc = slop_deflate::crc32(&out[at..]);
        out.extend(crc.to_be_bytes());
    };
    let mut header = Vec::new();
    header.extend((w as u32).to_be_bytes());
    header.extend((h as u32).to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &slop_deflate::zlib_compress_level(&raw, 3));
    chunk(b"IEND", &[]);
    out
}

/// A file name for a fetched resource: its number in the log and the last
/// part of its path, with an extension for its type when the path has none.
fn resource_name(index: usize, url: &str, content_type: &str) -> String {
    let rest = url.split_once("//").map_or(url, |(_, rest)| rest);
    let path = rest.split(['?', '#']).next().unwrap_or_default();
    let last = path.split_once('/').map_or("", |(_, p)| p).trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    let kept: String = last.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).take(60).collect();
    let mut name = kept.trim_matches('.').to_string();
    if name.is_empty() {
        name = "index".into();
    }
    if !name.contains('.') {
        let extension = match content_type {
            t if t.contains("html") => "html",
            t if t.contains("css") => "css",
            t if t.contains("javascript") || t.contains("ecmascript") => "js",
            t if t.contains("json") => "json",
            t if t.contains("svg") => "svg",
            t if t.contains("xml") => "xml",
            _ => "txt",
        };
        name = format!("{name}.{extension}");
    }
    format!("{index:04}-{name}")
}

/// Redact sensitive secrets from a URL before writing it to a bug report:
/// userinfo (`user:pass@`), sensitive query/fragment parameters (`token`,
/// `access_token`, `api_key`, `auth`, `secret`, `password`, `session`, `sig`,
/// `jwt`, `code`, `cookie`, etc.), and JWT-shaped parameter values.
pub(crate) fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "about:passwords"
        || lower.starts_with("about:passwords?")
        || lower.starts_with("about:passwords#")
    {
        return "about:passwords".to_string();
    }
    let mut out = raw.to_string();
    // 1. Strip credentials from authority (`scheme://user:pass@host`).
    if let Some(scheme_end) = out.find("://") {
        let auth_start = scheme_end + 3;
        let auth_end = out[auth_start..].find(['/', '?', '#']).map_or(out.len(), |i| auth_start + i);
        if let Some(at_rel) = out[auth_start..auth_end].rfind('@') {
            out.replace_range(auth_start..auth_start + at_rel, "[REDACTED]");
        }
    }
    // 2. Redact sensitive query and fragment key=value pairs.
    let redact_pairs = |segment: &str| -> String {
        segment
            .split('&')
            .map(|pair| {
                let Some((k, v)) = pair.split_once('=') else { return pair.to_string() };
                if is_sensitive_param(k, v) {
                    format!("{k}=[REDACTED]")
                } else {
                    pair.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    };
    let (before_frag, frag) = match out.split_once('#') {
        Some((a, b)) => (a.to_string(), Some(b.to_string())),
        None => (out, None),
    };
    let mut rebuilt = match before_frag.split_once('?') {
        Some((base, query)) => format!("{base}?{}", redact_pairs(query)),
        None => before_frag,
    };
    if let Some(f) = frag {
        rebuilt.push('#');
        if f.contains('=') {
            rebuilt.push_str(&redact_pairs(&f));
        } else {
            rebuilt.push_str(&f);
        }
    }
    rebuilt
}

fn is_sensitive_param(key: &str, value: &str) -> bool {
    let k = key.trim().to_ascii_lowercase();
    let sensitive_key = matches!(
        k.as_str(),
        "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth"
            | "authorization"
            | "api_key"
            | "apikey"
            | "key"
            | "secret"
            | "client_secret"
            | "private_key"
            | "password"
            | "passwd"
            | "pwd"
            | "pass"
            | "add_pass"
            | "passphrase"
            | "session"
            | "sessionid"
            | "session_id"
            | "sid"
            | "sig"
            | "signature"
            | "jwt"
            | "code"
            | "oauth_token"
            | "csrf"
            | "csrf_token"
            | "xsrf"
            | "xsrf_token"
            | "cookie"
            | "pot"
            | "po_token"
            | "bearer"
            | "credential"
            | "credentials"
            | "x-amz-security-token"
            | "x-amz-signature"
            | "x-goog-signature"
    ) || k.ends_with("_token")
        || k.ends_with("_secret")
        || k.ends_with("_key")
        || k.ends_with("apikey");
    if sensitive_key {
        return true;
    }
    // Redact JWT-shaped values (`eyJ... . eyJ... . ...`) regardless of parameter name.
    let parts: Vec<&str> = value.split('.').collect();
    parts.len() == 3 && parts[0].starts_with("eyJ") && parts[1].starts_with("eyJ")
}

/// Redact cookie values in a `Cookie` header or `document.cookie` string,
/// keeping only cookie names (`name=[REDACTED]`).
pub(crate) fn redact_cookie_header(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    value
        .split(';')
        .map(|part| {
            let trimmed = part.trim();
            match trimmed.split_once('=') {
                Some((name, _)) => format!("{}=[REDACTED]", name.trim()),
                None if trimmed.is_empty() => String::new(),
                None => "[REDACTED]".to_string(),
            }
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Redact the value of a `Set-Cookie` header while preserving cookie name and
/// security attributes (`Path`, `HttpOnly`, `Secure`, `SameSite`, etc.).
fn redact_set_cookie_header(value: &str) -> String {
    let mut parts = value.split(';');
    let first = parts.next().unwrap_or("").trim();
    let mut out = match first.split_once('=') {
        Some((name, _)) => format!("{}=[REDACTED]", name.trim()),
        None => "[REDACTED]".to_string(),
    };
    for attr in parts {
        let a = attr.trim();
        if !a.is_empty() {
            out.push_str("; ");
            out.push_str(a);
        }
    }
    out
}

/// Redact sensitive HTTP header values (`Authorization`, `Cookie`, `Set-Cookie`,
/// API keys, CSRF/session tokens, `Location` with URL tokens).
pub(crate) fn redact_header(name: &str, value: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "authorization"
        | "proxy-authorization"
        | "x-api-key"
        | "x-auth-token"
        | "x-csrf-token"
        | "x-xsrf-token"
        | "x-session-token"
        | "x-access-token" => "[REDACTED]".to_string(),
        "cookie" => redact_cookie_header(value),
        "set-cookie" => redact_set_cookie_header(value),
        "location" | "referer" | "referrer" => redact_url(value),
        _ => value.to_string(),
    }
}

/// Write a report under `root` (`<root>/<time>/`), and give its folder.
pub(crate) fn write(root: &Path, description: &str, capture: &Capture) -> std::io::Result<PathBuf> {
    let base = stamp(capture.taken);
    let mut dir = root.join(&base);
    let mut n = 2;
    while dir.exists() {
        dir = root.join(format!("{base}-{n}"));
        n += 1;
    }
    std::fs::create_dir_all(dir.join("resources"))?;
    // (name, what it is, bytes)
    let mut index: Vec<(String, String, usize)> = Vec::new();
    let mut put = |name: &str, about: &str, data: &[u8]| -> std::io::Result<()> {
        std::fs::write(dir.join(name), data)?;
        index.push((name.to_string(), about.to_string(), data.len()));
        Ok(())
    };
    put("description.txt", "What the user wrote about the bug.", format!("{}\n", description.trim()).as_bytes())?;
    put("screenshot.png", "The window as it was when the report was started (toolbar and page, device pixels).", &png(&capture.window))?;
    if let Some(shot) = &capture.page {
        put("page-full.png", "The whole page from its top, as wide as the window showed it (device pixels; fixed content is drawn at the top; cut at 16000 px).", &png(shot))?;
    }
    for f in &capture.files {
        put(&f.name, f.about, &f.data)?;
    }

    // The network log, and the bodies kept with it.
    let mut table = String::from("n\tstart_ms\tmethod\tstatus\tcache\ttook_ms\tbytes\ttype\tdestination\turl\treferrer\tredirects_to\tsaved_as\n");
    let mut headers = String::new();
    let mut saved: HashMap<(String, usize), String> = HashMap::new();
    let mut source = None;
    let (mut failed, mut blocked) = (Vec::new(), Vec::new());
    // Streaming responses, and what YouTube's video stream said.
    let mut streams = String::new();
    let (mut video_streams, mut video_bytes, mut statuses, mut sabr_events) = (0, 0, Vec::new(), Vec::new());
    for (i, e) in capture.network.iter().enumerate() {
        let n = i + 1;
        let status = match &e.outcome {
            Ok(status) => status.to_string(),
            Err(_) if e.blocked => "BLOCKED".into(),
            Err(error) => format!("ERROR {}", short(error, 200)),
        };
        let safe_url = redact_url(&e.url);
        let safe_referrer = redact_url(&e.referrer);
        let safe_location = redact_url(&e.location);
        if e.blocked {
            blocked.push(safe_url.clone());
        } else if !e.outcome.as_ref().is_ok_and(|s| *s < 400) {
            failed.push(format!("{status} {safe_url}"));
        }
        let mut file = String::new();
        if let Some(body) = &e.body && keeps_body_for_report(&e.destination, &e.content_type) {
            file = match saved.get(&(safe_url.clone(), body.len())) {
                Some(same) => same.clone(),
                None => {
                    let name = format!("resources/{}", resource_name(n, &safe_url, &e.content_type));
                    std::fs::write(dir.join(&name), body.as_slice())?;
                    saved.insert((safe_url.clone(), body.len()), name.clone());
                    name
                }
            };
            if e.navigation && safe_url == capture.page_url {
                source = Some(body.clone());
            }
        }
        let start = capture.load_started.map_or(0, |t| e.at.saturating_duration_since(t).saturating_sub(e.elapsed).as_millis());
        let cache = if e.cached { "cache" } else { "" };
        let destination = match &e.stream {
            Some(s) if s.ended() => format!("{} (streamed)", e.destination),
            Some(_) => format!("{} (streaming)", e.destination),
            None => e.destination.clone(),
        };
        let _ = writeln!(table, "{n}\t{start}\t{}\t{status}\t{cache}\t{}\t{}\t{}\t{destination}\t{safe_url}\t{safe_referrer}\t{safe_location}\t{file}", e.method, e.elapsed.as_millis(), e.size(), e.content_type);
        if let Some(watch) = &e.stream {
            let _ = writeln!(streams, "#{n} {start} ms {} {status} {safe_url}\n  body: {} {}", e.method, size_text(watch.bytes()), if watch.ended() { "(ended)" } else { "(still open, or closed early)" });
            if let Some(ump) = &e.ump {
                let ump = ump.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(streams, "  UMP parts: {}{}", ump.summary(), if ump.broken { " (could not be read further)" } else { "" });
                for event in &ump.events {
                    let _ = writeln!(streams, "  {event}");
                }
                video_streams += 1;
                video_bytes += watch.bytes();
                statuses.extend(ump.statuses.iter().copied());
                sabr_events.extend(ump.events.iter().filter(|e| !e.starts_with("stream protection")).map(|e| format!("#{n}: {e}")));
            }
        }
        let _ = writeln!(headers, "#{n} {} {safe_url} -> {status}", e.method);
        for (name, value) in &e.headers {
            let _ = writeln!(headers, "  {name}: {}", redact_header(name, value));
        }
    }
    put("network.tsv", "Every request since the page's load started (all tabs' requests; the referrer says whose): when it started (ms into the load), status (or ERROR/BLOCKED by the content blocker), whether the cache answered, size (of a streamed body, as much as was read), type, and the file under resources/ with the body (documents, style sheets, scripts and data are kept; pictures, fonts, media and streamed bodies are not).", table.as_bytes())?;
    put("network-headers.txt", "The response headers of each request in network.tsv, by its number.", headers.as_bytes())?;
    if !streams.is_empty() {
        put("streams.txt", "The streamed responses in network.tsv, by its number: how much of each body was read and whether it ended. For YouTube's video stream (SABR, application/vnd.yt-ump), its UMP parts and what the server said: stream protection status (1 OK, 2 attestation pending, 3 attestation required: the stream stops), SABR errors, redirects.", streams.as_bytes())?;
    }
    match &source {
        Some(body) => put("source.html", "The document as the server sent it (the last response for the page's address), before parsing and scripts.", body)?,
        None => put("source.html", "MISSING: no response for the page's address is in the network log (a built-in page, or loaded too long ago).", b"")?,
    }

    let get = |key: &str| capture.info.iter().find(|(k, _)| *k == key).map_or("", |(_, v)| v.as_str());
    let time = match stamp(capture.taken).split_once('_') {
        Some((date, clock)) => format!("{date} {} UTC", clock.replace('-', ":")),
        None => String::new(),
    };
    let errors: Vec<&str> = capture.files.iter().find(|f| f.name == "console.txt").map(|f| std::str::from_utf8(&f.data).unwrap_or_default().lines().filter(|l| l.starts_with('✖')).collect()).unwrap_or_default();

    let mut md = String::new();
    let _ = writeln!(md, "# SlopBrowse bug report\n");
    let _ = writeln!(md, "- **Time:** {time}");
    let _ = writeln!(md, "- **Address:** {}", get("address"));
    let _ = writeln!(md, "- **Page URL (after redirects):** {}", get("page_url"));
    let _ = writeln!(md, "- **Title:** {}", get("title"));
    let _ = writeln!(md, "- **Build:** {}", get("build"));
    let _ = writeln!(md, "- **Window:** {} px, scale {}, zoom {}, viewport {} CSS px, scrolled to y={} of {}", get("window_px"), get("scale_factor"), get("zoom"), get("viewport_css"), get("scroll_y_css"), get("max_scroll_y_css"));
    let _ = writeln!(md, "- **Content blocker:** {} · **scripts:** {}", get("adblock"), get("scripts_enabled"));
    let _ = writeln!(md, "\n## Description\n\n{}\n", description.trim());
    let _ = writeln!(md, "## Redirects of the page\n");
    let hops: Vec<&Exchange> = capture.network.iter().filter(|e| e.navigation && !e.location.is_empty()).collect();
    if hops.is_empty() {
        let _ = writeln!(md, "None in the network log.");
    }
    for e in hops {
        let _ = writeln!(md, "- {} {} → {}", e.outcome.as_ref().map(u16::to_string).unwrap_or_default(), redact_url(&e.url), redact_url(&e.location));
    }
    let _ = writeln!(md, "\n## Problems seen\n");
    let _ = writeln!(md, "- {} uncaught script error(s) in the console", errors.len());
    for line in errors.iter().take(20) {
        let _ = writeln!(md, "  - `{}`", short(line, 300));
    }
    let _ = writeln!(md, "- {} failed request(s)", failed.len());
    for line in failed.iter().take(30) {
        let _ = writeln!(md, "  - {}", short(line, 300));
    }
    let _ = writeln!(md, "- {} request(s) refused by the content blocker", blocked.len());
    for line in blocked.iter().take(30) {
        let _ = writeln!(md, "  - {}", short(line, 300));
    }
    let protection = protection_summary(&statuses);
    if video_streams > 0 {
        let _ = writeln!(md, "- {video_streams} YouTube video stream request(s) (SABR), {} received; stream protection status: {protection}", size_text(video_bytes));
        for line in sabr_events.iter().take(20) {
            let _ = writeln!(md, "  - {}", short(line, 300));
        }
    }
    let _ = writeln!(md, "\n## State\n");
    for (key, value) in &capture.info {
        let _ = writeln!(md, "- `{key}`: {}", short(value, 4000));
    }
    let _ = writeln!(md, "\n## Files\n");
    let _ = writeln!(md, "- `report.md` — this file. `report.json` has the same facts for programs.");
    for (name, about, bytes) in &index {
        let _ = writeln!(md, "- `{name}` ({bytes} bytes) — {about}");
    }
    let _ = writeln!(md, "- `resources/` — {} response bodies, named by their number in `network.tsv`.", saved.len());
    let _ = writeln!(md, "\nTo see the page again: `slopbrowse --screenshot '{}' out.png {} {} {}` (window size in CSS px, then the scroll position).", get("page_url"), (capture.window.width as f32 / get("scale_factor").parse::<f32>().unwrap_or(1.0)).round(), (capture.window.height as f32 / get("scale_factor").parse::<f32>().unwrap_or(1.0)).round(), get("scroll_y_css"));
    std::fs::write(dir.join("report.md"), &md)?;

    let mut js = String::from("{\n");
    let _ = writeln!(js, "  \"time_utc\": {},", json(&time));
    let _ = writeln!(js, "  \"description\": {},", json(description.trim()));
    let _ = writeln!(js, "  \"state\": {{");
    for (i, (key, value)) in capture.info.iter().enumerate() {
        let _ = writeln!(js, "    {}: {}{}", json(key), json(value), if i + 1 < capture.info.len() { "," } else { "" });
    }
    let _ = writeln!(js, "  }},");
    let list = |items: &[String]| items.iter().map(|s| json(s)).collect::<Vec<_>>().join(", ");
    let _ = writeln!(js, "  \"script_errors\": [{}],", list(&errors.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
    let _ = writeln!(js, "  \"failed_requests\": [{}],", list(&failed));
    let _ = writeln!(js, "  \"blocked_requests\": [{}],", list(&blocked));
    let _ = writeln!(js, "  \"requests\": {},", capture.network.len());
    let _ = writeln!(js, "  \"video_stream\": {{\"requests\": {video_streams}, \"bytes\": {video_bytes}, \"protection_statuses\": [{}], \"events\": [{}]}},", statuses.iter().map(u64::to_string).collect::<Vec<_>>().join(", "), list(&sabr_events));
    let _ = writeln!(js, "  \"files\": [");
    for (i, (name, about, bytes)) in index.iter().enumerate() {
        let _ = writeln!(js, "    {{\"name\": {}, \"bytes\": {bytes}, \"about\": {}}}{}", json(name), json(about), if i + 1 < index.len() { "," } else { "" });
    }
    js.push_str("  ]\n}\n");
    std::fs::write(dir.join("report.json"), js)?;
    Ok(dir)
}

/// Where reports are kept: `bug-reports` in the profile.
pub fn directory() -> PathBuf {
    crate::profile::directory().unwrap_or_else(std::env::temp_dir).join("bug-reports")
}

// ---------------------------------------------------------------------
// The dialog.

#[derive(Clone, Copy, PartialEq, Debug)]
enum Focus {
    Text,
    Save,
    Cancel,
}

pub struct Dialog {
    text: String,
    focus: Focus,
    capture: Capture,
    /// After Save: the report's folder, or why it could not be written.
    saved: Option<Result<PathBuf, String>>,
    /// Where the buttons were drawn (window px): Save (or Close), Cancel.
    buttons: [(i32, i32, i32, i32); 2],
}

/// What a key or a click in the dialog asks for.
#[derive(PartialEq, Debug)]
enum Action {
    None,
    Save,
    Close,
}

#[allow(dead_code)]
const WHITE: u32 = 0xffffff;
#[allow(dead_code)]
const TEXT: u32 = 0x202124;
#[allow(dead_code)]
const MUTED: u32 = 0x5f6368;
#[allow(dead_code)]
const LINE: u32 = 0xdadce0;
#[allow(dead_code)]
const BLUE: u32 = 0x1a73e8;
#[allow(dead_code)]
const RED: u32 = 0xc5221f;

/// `text` broken into lines at most `width` wide: at spaces, in the middle
/// of a word that alone is too long, and at its own line breaks.
fn wrap(text: &str, width: f32, mut measure: impl FnMut(&str) -> f32) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        for word in paragraph.split_inclusive(' ') {
            if !line.is_empty() && measure(&format!("{line}{}", word.trim_end())) > width {
                lines.push(std::mem::take(&mut line));
            }
            for c in word.chars() {
                line.push(c);
                if measure(line.trim_end()) > width && line.chars().count() > 1 {
                    line.pop();
                    lines.push(std::mem::take(&mut line));
                    line.push(c);
                }
            }
        }
        lines.push(line);
    }
    lines
}

impl Dialog {
    /// Human-readable preview of what this bug report will save and share.
    pub(crate) fn share_summary(&self) -> Vec<String> {
        let url = if self.capture.page_url.is_empty() {
            "(ingen sida)".to_string()
        } else {
            short(&redact_url(&self.capture.page_url), 72)
        };
        let bodies = self.capture.network.iter().filter(|e| e.body.is_some() && keeps_body_for_report(&e.destination, &e.content_type)).count();
        let shots = if self.capture.page.is_some() { "fönsterbild + helsida" } else { "fönsterbild" };
        let tabs = self
            .capture
            .files
            .iter()
            .find(|f| f.name == "tabs.tsv")
            .map(|f| std::str::from_utf8(&f.data).unwrap_or("").lines().count())
            .unwrap_or(0);
        vec![
            format!("• Sida: {url}"),
            format!("• Bilder & siddata: {shots}, DOM, layout, konsol och {tabs} flikar"),
            format!(
                "• Nätverk: {} anrop ({bodies} sparade svar) — Authorization, cookies och URL-tokens rensas",
                self.capture.network.len()
            ),
            "• OBS: dom.html och screenshot.png innehåller synligt sidinnehåll (t.ex. mejl)".to_string(),
        ]
    }

    fn key(&mut self, key: &Key, text: Option<&str>, ctrl: bool, shift: bool) -> Action {
        if self.saved.is_some() {
            return if matches!(key, Key::Named(NamedKey::Enter | NamedKey::Escape | NamedKey::Space)) { Action::Close } else { Action::None };
        }
        match key {
            Key::Named(NamedKey::Escape) => return Action::Close,
            Key::Named(NamedKey::Enter) if ctrl || self.focus == Focus::Save => return Action::Save,
            Key::Named(NamedKey::Enter) if self.focus == Focus::Cancel => return Action::Close,
            Key::Named(NamedKey::Space) if self.focus == Focus::Save => return Action::Save,
            Key::Named(NamedKey::Space) if self.focus == Focus::Cancel => return Action::Close,
            Key::Named(NamedKey::Tab) => {
                let order = [Focus::Text, Focus::Save, Focus::Cancel];
                let at = order.iter().position(|f| *f == self.focus).unwrap_or(0);
                self.focus = order[(at + if shift { 2 } else { 1 }) % 3];
            }
            Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight) if self.focus != Focus::Text => {
                self.focus = if self.focus == Focus::Save { Focus::Cancel } else { Focus::Save };
            }
            _ if self.focus != Focus::Text => {}
            Key::Named(NamedKey::Enter) => self.text.push('\n'),
            Key::Named(NamedKey::Backspace) if ctrl => {
                let kept = self.text.trim_end_matches(|c: char| c.is_whitespace()).trim_end_matches(|c: char| !c.is_whitespace()).len();
                self.text.truncate(kept);
            }
            Key::Named(NamedKey::Backspace) => {
                self.text.pop();
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("v") => {
                if let Ok(pasted) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
                    self.text.push_str(&pasted.replace('\r', ""));
                }
            }
            _ if ctrl => {}
            _ => {
                if let Some(typed) = text.filter(|t| t.chars().all(|c| !c.is_control())) {
                    self.text.push_str(typed);
                }
            }
        }
        Action::None
    }

    fn ime(&mut self, text: &str) {
        if self.saved.is_none() && self.focus == Focus::Text {
            for c in text.chars() {
                if !c.is_control() {
                    self.text.push(c);
                }
            }
        }
    }

    fn click(&mut self, at: (f32, f32)) -> Action {
        let inside = |(x, y, w, h): (i32, i32, i32, i32)| at.0 >= x as f32 && at.0 < (x + w) as f32 && at.1 >= y as f32 && at.1 < (y + h) as f32;
        match (inside(self.buttons[0]), inside(self.buttons[1]), self.saved.is_some()) {
            (true, _, true) | (_, true, _) => Action::Close,
            (true, _, false) => Action::Save,
            _ => {
                if self.saved.is_none() {
                    self.focus = Focus::Text;
                }
                Action::None
            }
        }
    }

    /// Paint the dialog over the window, in its middle (using the default light theme).
    #[allow(dead_code)]
    pub fn paint(&mut self, canvas: &mut Canvas, fonts: &mut FontLibrary, scale: f32) {
        let mut cache = crate::chrome::ChromeCache::default();
        self.paint_themed(canvas, fonts, &mut cache, &crate::theme::Theme::light(), (-1.0, -1.0), scale);
    }

    /// Paint the dialog over the window with rounded corners, shadow and active theme.
    pub fn paint_themed(&mut self, canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut crate::chrome::ChromeCache, theme: &crate::theme::Theme, cursor: (f32, f32), scale: f32) {
        let s = scale;
        let px = |v: f32| (v * s).round() as i32;
        let (cw, ch) = (canvas.width as i32, canvas.height as i32);
        canvas.set_clip(None);
        canvas.blend_rect(0, 0, cw, ch, 0x000000, if theme.is_dark { 140 } else { 95 });
        let w = px(620.0).min(cw - px(24.0)).max(px(200.0));
        let h = px(468.0).min(ch - px(24.0)).max(px(220.0));
        let (x, y) = ((cw - w) / 2, (ch - h) / 2);
        let rad = [px(12.0); 4];
        view::paint_shadow(canvas, &mut cache.masks, x, y, w, h, rad, 0, px(8.0), px(24.0), 0, theme.shadow_color, theme.shadow_alpha.saturating_add(24));
        view::paint_round_rect(canvas, &mut cache.masks, x, y, w, h, rad, theme.popup_bg, 255);
        view::paint_round_border(canvas, &mut cache.masks, x, y, w, h, rad, [px(1.0).max(1); 4], theme.popup_border, 255);
        let key = view::ui_font(fonts);
        let bold = view::ui_font_bold(fonts);
        let pad = px(20.0);
        let (title, size, small) = (17.0 * s, 14.0 * s, 12.0 * s);
        let line_h = (size * 1.4).round();
        let heading = match &self.saved {
            None => "Rapportera bugg",
            Some(Ok(_)) => "Buggrapporten är sparad",
            Some(Err(_)) => "Rapporten kunde inte sparas",
        };
        fonts.get(bold).draw(canvas, heading, (x + pad) as f32, (y + pad) as f32 + title * 0.85, title, theme.text);
        let top = y + pad + px(34.0);
        let (bw, bh) = (px(100.0), px(34.0));
        let by = y + h - pad - bh;
        let inner_w = (w - 2 * pad) as f32;
        let brad = [px(8.0); 4];
        let draw_button = |canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut crate::chrome::ChromeCache, bx: i32, label: &str, primary: bool, focused: bool| {
            let hovered = cursor.0 >= bx as f32 && cursor.0 < (bx + bw) as f32 && cursor.1 >= by as f32 && cursor.1 < (by + bh) as f32;
            let bg = if primary {
                theme.accent
            } else if hovered {
                theme.btn_hover
            } else {
                theme.popup_hover
            };
            view::paint_round_rect(canvas, &mut cache.masks, bx, by, bw, bh, brad, bg, 255);
            if !primary {
                view::paint_round_border(canvas, &mut cache.masks, bx, by, bw, bh, brad, [px(1.0).max(1); 4], theme.popup_border, 255);
            }
            if focused {
                view::paint_round_border(canvas, &mut cache.masks, bx - px(2.0), by - px(2.0), bw + px(4.0), bh + px(4.0), [px(10.0); 4], [px(2.0).max(2); 4], theme.field_focus, 255);
            }
            let f = fonts.get(bold);
            let lw = f.measure(label, size);
            f.draw(canvas, label, bx as f32 + (bw as f32 - lw) / 2.0, by as f32 + (bh as f32 + size * 0.7) / 2.0, size, if primary { 0xffffff } else { theme.text });
            (bx, by, bw, bh)
        };
        match &self.saved {
            None => {
                let preview_h = px(104.0);
                let preview_y = by - px(28.0) - preview_h;
                let field_h = (preview_y - px(12.0) - top).max(px(64.0));
                let frad = [px(8.0); 4];
                view::paint_round_rect(canvas, &mut cache.masks, x + pad, top, w - 2 * pad, field_h, frad, theme.field_focus_bg, 255);
                let bw_f = if self.focus == Focus::Text { px(2.0).max(2) } else { px(1.0).max(1) };
                view::paint_round_border(canvas, &mut cache.masks, x + pad, top, w - 2 * pad, field_h, frad, [bw_f; 4], if self.focus == Focus::Text { theme.field_focus } else { theme.field_border }, 255);
                let font = fonts.get(key);
                let room = inner_w - 20.0 * s;
                let lines = wrap(&self.text, room, |t| font.measure(t, size));
                let fit = ((field_h as f32 - 14.0 * s) / line_h).floor().max(1.0) as usize;
                let first = lines.len().saturating_sub(fit);
                let tx = (x + pad) as f32 + 10.0 * s;
                if self.text.is_empty() {
                    font.draw(canvas, "Beskriv vad som ser fel ut …", tx, top as f32 + 10.0 * s + size, size, theme.muted);
                }
                let mut caret = (tx, top as f32 + 10.0 * s);
                for (i, line) in lines[first..].iter().enumerate() {
                    let baseline = top as f32 + 10.0 * s + size + i as f32 * line_h;
                    font.draw(canvas, line, tx, baseline, size, theme.text);
                    caret = (tx + font.measure(line, size), baseline - size);
                }
                if self.focus == Focus::Text {
                    canvas.fill_rect(caret.0 as i32 + 1, caret.1 as i32, (1.5 * s).round().max(1.0) as i32, (size * 1.25) as i32, theme.accent);
                }
                // Preview of what will be shared in the saved report.
                view::paint_round_rect(canvas, &mut cache.masks, x + pad, preview_y, w - 2 * pad, preview_h, frad, theme.popup_hover, 255);
                view::paint_round_border(canvas, &mut cache.masks, x + pad, preview_y, w - 2 * pad, preview_h, frad, [px(1.0).max(1); 4], theme.popup_border, 255);
                let preview_right = (x + w - pad - px(8.0)) as f32;
                let px_x = (x + pad + px(10.0)) as f32;
                fonts.get(bold).draw_clipped(canvas, "Innehåll som sparas i rapporten:", px_x, preview_y as f32 + 6.0 * s + small, small, theme.text, preview_right);
                let summary = self.share_summary();
                let font = fonts.get(key);
                let small_lh = (small * 1.38).round();
                for (i, row) in summary.iter().enumerate() {
                    let ry = preview_y as f32 + 8.0 * s + small + (i as f32 + 1.0) * small_lh;
                    font.draw_clipped(canvas, row, px_x, ry, small, theme.muted, preview_right);
                }
                font.draw(canvas, "Ctrl+Enter sparar · Esc avbryter · Tab byter fält", (x + pad) as f32, (by - px(8.0)) as f32, small, theme.muted);
                font.draw_clipped(canvas, "Skärmbild och siddata är redan tagna.", (x + pad) as f32, by as f32 + (bh as f32 + small * 0.7) / 2.0, small, theme.muted, (x + w - 2 * bw - pad - px(20.0)) as f32);
                let cancel = draw_button(canvas, fonts, cache, x + w - pad - bw, "Avbryt", false, self.focus == Focus::Cancel);
                let save = draw_button(canvas, fonts, cache, x + w - pad - 2 * bw - px(10.0), "Spara", true, self.focus == Focus::Save);
                self.buttons = [save, cancel];
            }
            Some(result) => {
                let font = fonts.get(key);
                let (message, color, note) = match result {
                    Ok(path) => (path.display().to_string(), theme.text, "Sökvägen är kopierad till urklipp. Be Claude läsa mappen (report.md)."),
                    Err(error) => (error.clone(), theme.danger, "Inget sparades."),
                };
                let lines = wrap(&message, inner_w, |t| font.measure(t, size));
                for (i, line) in lines.iter().take(6).enumerate() {
                    font.draw(canvas, line, (x + pad) as f32, top as f32 + size + i as f32 * line_h, size, color);
                }
                font.draw(canvas, note, (x + pad) as f32, top as f32 + size + (lines.len().min(6) as f32 + 0.8) * line_h, small, theme.muted);
                font.draw(canvas, "Enter eller Esc stänger", (x + pad) as f32, by as f32 + (bh as f32 + small * 0.7) / 2.0, small, theme.muted);
                let close = draw_button(canvas, fonts, cache, x + w - pad - bw, "Stäng", true, true);
                self.buttons = [close, (0, 0, 0, 0)];
            }
        }
    }
}

impl App {
    /// While the dialog is open it is modal: keys, clicks and the wheel
    /// are its own. Says whether `event` was one of those.
    pub(crate) fn bug_event(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed {
                    self.bug_key(event);
                }
            }
            WindowEvent::Ime(winit::event::Ime::Commit(text)) => {
                if let Some(dialog) = &mut self.bug {
                    dialog.ime(text);
                    self.request_redraw();
                }
            }
            WindowEvent::Ime(_) => {}
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x as f32, position.y as f32);
                self.request_redraw();
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => self.bug_click(),
            WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. } => {}
            _ => return false,
        }
        true
    }

    /// The button, the menu row and Ctrl+Shift+B: take the page's state and
    /// ask what is wrong with it.
    pub(crate) fn open_bug_dialog(&mut self) {
        if self.bug.is_some() || self.surface.is_none() {
            return;
        }
        self.menu = None;
        if self.editing {
            self.stop_editing();
        }
        if let Some(crate::Surface { presenter: crate::Presenter::Gpu(gpu), .. }) = &mut self.surface {
            let _ = gpu.readback_to_canvas(&mut self.canvas);
        }
        let capture = self.capture_bug();
        self.bug = Some(Dialog { text: String::new(), focus: Focus::Text, capture, saved: None, buttons: Default::default() });
        self.request_redraw();
    }

    fn bug_action(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::Close => self.bug = None,
            Action::Save => {
                let Some(dialog) = &mut self.bug else { return };
                let result = write(&directory(), &dialog.text, &dialog.capture).map_err(|e| format!("{}: {e}", directory().display()));
                match &result {
                    Ok(path) => {
                        let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(path.display().to_string()));
                        eprintln!("slopbrowse: bug report saved in {}", path.display());
                        self.console.push(format!("Buggrapport sparad: {}", path.display()));
                    }
                    Err(error) => eprintln!("slopbrowse: bug report not saved: {error}"),
                }
                dialog.saved = Some(result);
            }
        }
        self.request_redraw();
    }

    /// A key while the dialog is open: all of them are the dialog's.
    fn bug_key(&mut self, event: &KeyEvent) {
        let (ctrl, shift) = (self.modifiers.control_key(), self.modifiers.shift_key());
        let Some(dialog) = &mut self.bug else { return };
        let action = dialog.key(&event.logical_key, event.text.as_deref(), ctrl, shift);
        self.bug_action(action);
    }

    /// A click while the dialog is open.
    fn bug_click(&mut self) {
        let at = self.cursor;
        let Some(dialog) = &mut self.bug else { return };
        let action = dialog.click(at);
        self.bug_action(action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture() -> Capture {
        let exchange = |url: &str, outcome: Result<u16, String>, navigation: bool, body: Option<&str>| Exchange {
            at: Instant::now(),
            method: "GET".into(),
            url: url.into(),
            blocked: outcome.as_ref().is_err_and(|e| e.contains("blocked")),
            outcome,
            cached: false,
            elapsed: Duration::from_millis(12),
            bytes: body.map_or(0, str::len),
            content_type: if url.ends_with(".js") { "text/javascript".into() } else { "text/html; charset=utf-8".into() },
            destination: if navigation { "Document".into() } else { "Script".into() },
            navigation,
            referrer: String::new(),
            location: if url.ends_with("/old") { "/".into() } else { String::new() },
            headers: vec![("content-type".into(), "text/html".into())],
            body: body.map(|b| Arc::new(b.as_bytes().to_vec())),
            stream: None,
            stream_body: None,
            ump: None,
        };
        Capture {
            taken: UNIX_EPOCH + Duration::from_secs(1_796_738_639),
            info: vec![("address", "https://a.se/#x".into()), ("page_url", "https://a.se/".into()), ("title", "En \"sida\"".into()), ("scale_factor", "1".into()), ("scroll_y_css", "120".into())],
            window: Shot { width: 4, height: 2, pixels: vec![0xff0000, 0x00ff00, 0x0000ff, 0xffffff, 0, 0x123456, 0x123456, 0x123456] },
            page: Some(Shot { width: 1, height: 3, pixels: vec![1, 2, 3] }),
            files: vec![text_file("console.txt", "The console.", "hej\n✖ ReferenceError: x is not defined\n".into())],
            network: vec![
                exchange("https://a.se/old", Ok(301), true, None),
                exchange("https://a.se/", Ok(200), true, Some("<!doctype html><p>Hej")),
                exchange("https://a.se/js/app.js", Ok(200), false, Some("x()")),
                exchange("https://a.se/js/app.js", Ok(200), false, Some("x()")),
                exchange("https://ads.example/t.js", Err("blocked by the content blocker".into()), false, None),
                exchange("https://a.se/gone.js", Ok(404), false, None),
            ],
            load_started: None,
            page_url: "https://a.se/".into(),
        }
    }

    #[test]
    fn a_report_is_a_folder_with_everything_and_an_index() {
        let root = std::env::temp_dir().join(format!("slop-bugreport-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let capture = capture();
        let dir = write(&root, "  Rubriken hamnar\nutanför rutan ", &capture).unwrap();
        assert_eq!(dir.file_name().unwrap(), "2026-12-08_14-03-59");
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(read("description.txt"), "Rubriken hamnar\nutanför rutan\n");
        assert_eq!(read("source.html"), "<!doctype html><p>Hej");
        assert_eq!(read("resources/0003-app.js"), "x()");
        assert!(!dir.join("resources/0004-app.js").exists(), "the same body is saved once");
        let network = read("network.tsv");
        assert!(network.contains("\tBLOCKED\t") && network.contains("\t404\t") && network.contains("resources/0002-index.html"), "{network}");
        assert_eq!(network.lines().count(), 7);
        let md = read("report.md");
        for part in ["Rubriken hamnar", "https://a.se/#x", "301 https://a.se/old → /", "1 uncaught script error(s)", "ReferenceError", "404 https://a.se/gone.js", "https://ads.example/t.js", "`page-full.png`", "`scroll_y_css`: 120"] {
            assert!(md.contains(part), "{part} is missing in:\n{md}");
        }
        let js = read("report.json");
        assert!(js.contains("\"title\": \"En \\\"sida\\\"\"") && js.contains("\"description\": \"Rubriken hamnar\\nutanför rutan\""), "{js}");
        // The pictures decode to what was on screen.
        let shot = crate::view::Picture::decode(&std::fs::read(dir.join("screenshot.png")).unwrap()).unwrap().image;
        assert_eq!((shot.width, shot.height), (4, 2));
        assert_eq!(&shot.rgba[..8], [255, 0, 0, 255, 0, 255, 0, 255]);
        assert_eq!(&shot.rgba[20..24], [0x12, 0x34, 0x56, 255]);
        // A second report in the same second gets its own folder.
        let again = write(&root, "", &capture).unwrap();
        assert_eq!(again.file_name().unwrap(), "2026-12-08_14-03-59-2");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A UMP part: one-byte varints for type and size.
    fn ump_part(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut part = vec![kind, payload.len() as u8];
        part.extend_from_slice(payload);
        part
    }

    #[test]
    fn ump_varints_and_protobuf_fields_are_read() {
        assert_eq!(ump_varint(&[0x7f]), Some((127, 1)));
        assert_eq!(ump_varint(&[0x80 | 0x01, 0x02]), Some((1 | 2 << 6, 2)));
        assert_eq!(ump_varint(&[0xc0 | 0x01, 0x02, 0x03]), Some((1 | 2 << 5 | 3 << 13, 3)));
        assert_eq!(ump_varint(&[0xe0 | 0x01, 0x02, 0x03, 0x04]), Some((1 | 2 << 4 | 3 << 12 | 4 << 20, 4)));
        assert_eq!(ump_varint(&[0xf0, 0x78, 0x56, 0x34, 0x12]), Some((0x1234_5678, 5)));
        assert_eq!(ump_varint(&[0x80]), None, "a varint split across pieces waits");
        // {1: 3, 2: "ab", 3: 300}
        let fields = protobuf_fields(&[0x08, 0x03, 0x12, 0x02, b'a', b'b', 0x18, 0xac, 0x02]);
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].1.as_int(), Some(3));
        assert_eq!(fields[1].1.as_text().as_deref(), Some("ab"));
        assert_eq!(fields[2].1.as_int(), Some(300));
    }

    #[test]
    fn a_youtube_video_stream_is_read_for_what_the_server_said() {
        let mut body = Vec::new();
        body.extend(ump_part(58, &[0x08, 0x02, 0x10, 0x05])); // status 2, max retries 5
        body.extend(ump_part(20, &[0x08, 0x00]));
        body.extend(ump_part(21, &[0u8; 100])); // media, passed over
        body.extend(ump_part(43, &[0x0a, 0x04, b'h', b'o', b's', b't']));
        body.extend(ump_part(44, &[0x0a, 0x03, b'b', b'a', b'd', 0x10, 0x07]));
        body.extend(ump_part(58, &[0x08, 0x03]));
        // Fed in pieces of every size, parts and varints split between them.
        for piece in [1, 2, 3, 7, 64, body.len()] {
            let mut ump = Ump::default();
            for chunk in body.chunks(piece) {
                ump.feed(chunk);
            }
            assert!(!ump.broken && ump.pending.is_empty() && ump.skipping == 0, "piece {piece}");
            assert_eq!(ump.statuses, [2, 3], "piece {piece}");
            assert_eq!(ump.parts[&21], (1, 100));
            assert_eq!(ump.events, [
                "stream protection status 2 (attestation pending, a grace of about 1–2 MB), max retries 5",
                "SABR redirect to host",
                "SABR error: type \"bad\", code 7",
                "stream protection status 3 (attestation required or rejected: the stream stops), max retries -",
            ]);
        }
        assert_eq!(protection_summary(&[2, 2, 2, 3]), "2 ×3 (attestation pending, a grace of about 1–2 MB), then 3 ×1 (attestation required or rejected: the stream stops)");
        assert_eq!(protection_summary(&[]), "none sent");
    }

    #[test]
    fn the_errors_of_a_load_are_listed() {
        let console = vec!["hej".to_string(), "✖ uncaught TypeError: x is <null>".into(), "    at f (a.js:1:2)".into(), "senare".into(), "    inte en stack".into()];
        let html = error_list("https://a.se/", &console, &capture().network);
        for part in ["Skriptfel (1)", "✖ uncaught TypeError: x is &lt;null&gt;\n    at f (a.js:1:2)", "Misslyckade förfrågningar (1)", "<b class=bad>404</b><a href=\"https://a.se/gone.js\">", "Blockerade av annonsblockeraren (1)", "https://ads.example/t.js"] {
            assert!(html.contains(part), "{part} is missing in:\n{html}");
        }
        assert!(!html.contains("inte en stack") && !html.contains("https://a.se/js/app.js"), "{html}");
    }

    #[test]
    fn names_dates_and_json() {
        assert_eq!(stamp(UNIX_EPOCH), "1970-01-01_00-00-00");
        assert_eq!(stamp(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29_00-00-00");
        assert_eq!(resource_name(7, "https://a.se/css/site.min.css?v=3", "text/css"), "0007-site.min.css");
        assert_eq!(resource_name(1, "https://a.se/", "text/html"), "0001-index.html");
        assert_eq!(resource_name(2, "https://a.se/api/v1/list", "application/json"), "0002-list.json");
        assert_eq!(resource_name(3, "https://a.se/a/..%2f../x", "text/plain"), "0003-x.txt");
        assert_eq!(json("a\"b\\c\n\u{1}å"), "\"a\\\"b\\\\c\\n\\u0001å\"");
    }

    #[test]
    fn the_dialog_is_worked_with_the_keyboard() {
        let mut d = Dialog { text: String::new(), focus: Focus::Text, capture: capture(), saved: None, buttons: [(10, 10, 20, 10), (40, 10, 20, 10)] };
        let named = |k| Key::Named(k);
        for typed in ["Menyn", " ", "är", " ", "trasig"] {
            assert_eq!(d.key(&Key::Character(typed.into()), Some(typed), false, false), Action::None);
        }
        assert_eq!(d.key(&named(NamedKey::Enter), Some("\r"), false, false), Action::None);
        assert_eq!(d.text, "Menyn är trasig\n");
        d.key(&named(NamedKey::Backspace), None, false, false);
        d.key(&named(NamedKey::Backspace), None, true, false);
        assert_eq!(d.text, "Menyn är ");
        // Ctrl+letter types nothing; Ctrl+Enter saves from the text.
        assert_eq!(d.key(&Key::Character("s".into()), Some("s"), true, false), Action::None);
        assert_eq!(d.text, "Menyn är ");
        assert_eq!(d.key(&named(NamedKey::Enter), None, true, false), Action::Save);
        // IME commits (e.g. Swedish åäö / dead keys on Linux) insert into the text field.
        d.ime("åäö");
        assert_eq!(d.text, "Menyn är åäö");
        d.key(&named(NamedKey::Backspace), None, true, false);
        assert_eq!(d.text, "Menyn är ");
        // Tab goes to Save and Cancel and back; Enter presses the one focused.
        d.key(&named(NamedKey::Tab), None, false, false);
        assert_eq!(d.focus, Focus::Save);
        d.ime("ö");
        assert_eq!(d.key(&Key::Character("x".into()), Some("x"), false, false), Action::None);
        assert_eq!(d.text, "Menyn är ", "typing on a button changes nothing");
        assert_eq!(d.key(&named(NamedKey::Enter), None, false, false), Action::Save);
        d.key(&named(NamedKey::Tab), None, false, false);
        assert_eq!(d.key(&named(NamedKey::Enter), None, false, false), Action::Close);
        d.key(&named(NamedKey::Tab), None, false, true);
        assert_eq!(d.focus, Focus::Save);
        assert_eq!(d.key(&named(NamedKey::Escape), None, false, false), Action::Close);
        // The mouse: the buttons, and anywhere else is the text.
        assert_eq!(d.click((15.0, 15.0)), Action::Save);
        assert_eq!(d.click((45.0, 15.0)), Action::Close);
        assert_eq!(d.click((200.0, 200.0)), Action::None);
        assert_eq!(d.focus, Focus::Text);
        // Saved: it only closes.
        d.saved = Some(Ok(PathBuf::from("/tmp/x")));
        assert_eq!(d.key(&Key::Character("a".into()), Some("a"), false, false), Action::None);
        assert_eq!(d.key(&named(NamedKey::Enter), None, false, false), Action::Close);
        assert_eq!(d.click((15.0, 15.0)), Action::Close);
    }

    #[test]
    fn text_wraps_at_spaces_and_inside_long_words() {
        let measure = |t: &str| t.chars().count() as f32;
        assert_eq!(wrap("ett två tre", 7.0, measure), ["ett två ", "tre"]);
        assert_eq!(wrap("abcdefghij", 4.0, measure), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a\n\nb", 10.0, measure), ["a", "", "b"]);
        assert_eq!(wrap("", 10.0, measure), [""]);
    }

    #[test]
    fn the_tree_dump_numbers_nodes_and_shows_boxes() {
        let dom = slop_html::parse("<!doctype html><body><div id=a class='b c'>Hej<!-- x --></div>");
        let div = dom.find_element("div").unwrap();
        let tree = dom_tree(&dom, &HashMap::from([(div, [8.0, 8.0, 100.0, 18.5])]));
        assert!(tree.contains(&format!("{div} <div id=\"a\" class=\"b c\">  [8.0,8.0 100.0x18.5]")), "{tree}");
        assert!(tree.contains("#text \"Hej\"") && tree.contains("<!-- x -->") && tree.contains("<body>  [no box]"), "{tree}");
        assert_eq!(describe(&dom, div), "div#a.b.c");
        assert!(dom_markup(&dom).contains("<div id=\"a\" class=\"b c\">Hej<!-- x --></div>"));
    }

    #[test]
    fn bundles_round_trip() {
        let files = [("dom.html", b"<p>hi</p>".to_vec()), ("memory.json", b"{}".to_vec())];
        let raw = encode_bundle(&files);
        let decoded = decode_bundle(&raw);
        assert_eq!(decoded, vec![("dom.html".into(), b"<p>hi</p>".to_vec()), ("memory.json".into(), b"{}".to_vec())]);
    }

    #[test]
    fn process_memory_is_non_zero_on_supported_platforms() {
        let (rss, _priv_bytes) = process_memory_bytes();
        #[cfg(any(windows, target_os = "linux"))]
        assert!(rss > 0, "expected positive RSS, got 0");
    }
}

// ---------------------------------------------------------------------
// Answers for the debug server (`crate::debug_server`), from the same
// sources as a report.

impl App {
    /// Answer a question from the debug server, on the window's thread.
    pub(crate) fn answer_debug(&mut self, event_loop: Option<&winit::event_loop::ActiveEventLoop>, request: crate::debug_server::Request) {
        use crate::debug_server::{Query, Reply};
        if request.query.controls() || request.query.runs_script() {
            return self.debug_control(event_loop, request.query, request.reply);
        }
        let reply = match request.query {
            Query::State => {
                let mut out = String::from("{\"state\":{");
                for (i, (name, value)) in self.facts().iter().enumerate() {
                    let _ = write!(out, "{}{}:{}", if i > 0 { "," } else { "" }, json(name), json(value));
                }
                out.push_str("},\"tabs\":[");
                let dup_analysis = self.duplicate_analysis();
                for i in 0..self.tabs.len() {
                    let url = if i == self.active { self.current.as_ref() } else { self.tabs[i].current.as_ref() };
                    let url = url.map(Url::to_string).unwrap_or_default();
                    let dup = dup_analysis.kind(i);
                    let _ = write!(
                        out,
                        "{}{{\"number\":{},\"shown\":{},\"url\":{},\"title\":{},\"duplicate\":{},\"duplicate_copies\":{},\"duplicate_closable\":{}}}",
                        if i > 0 { "," } else { "" },
                        i + 1,
                        i == self.active,
                        json(&url),
                        json(&self.tab_title(i)),
                        dup.is_duplicate(),
                        dup.copies(),
                        dup.is_closable()
                    );
                }
                let remote = self.remote.as_ref().map_or("null".to_string(), |r| r.pid().to_string());
                let _ = write!(
                    out,
                    "],\"duplicate_groups\":{},\"duplicate_closable_count\":{},\"renderer_pid\":{remote},\"browser_pid\":{},\"log_file\":{}}}\n",
                    dup_analysis.group_count,
                    dup_analysis.closable_count(),
                    std::process::id(),
                    json(&crate::diag::log_path().map(|p| p.display().to_string()).unwrap_or_default())
                );
                Reply::json(out)
            }
            Query::Console { last } => {
                let lines = &self.console[self.console.len().saturating_sub(last)..];
                Reply::text(lines.join("\n") + "\n")
            }
            Query::Network { last } => {
                let all = exchanges_since(self.load_info.started);
                Reply::text(network_table(&all[all.len().saturating_sub(last)..], self.load_info.started))
            }
            Query::Screenshot { rect } => {
                // With GPU presentation the page is drawn on the GPU and the
                // canvas holds only the toolbar: read the window back from
                // there, as a report does.
                let shot = match &mut self.surface {
                    Some(crate::Surface { presenter: crate::Presenter::Gpu(gpu), .. }) => {
                        let mut canvas = Canvas::new(1, 1);
                        match gpu.readback_to_canvas(&mut canvas) {
                            Ok(()) => Some(Shot { width: canvas.width, height: canvas.height, pixels: canvas.pixels }),
                            Err(_) => None,
                        }
                    }
                    _ => None,
                };
                let mut shot = shot.unwrap_or_else(|| {
                    self.full_redraw.set(true);
                    self.redraw();
                    Shot { width: self.canvas.width, height: self.canvas.height, pixels: self.canvas.pixels.clone() }
                });
                if let Some([rx, ry, rw, rh]) = rect
                    && shot.width > 0
                    && shot.height > 0
                {
                    let x0 = (rx as usize).min(shot.width - 1);
                    let y0 = (ry as usize).min(shot.height - 1);
                    let cw = (rw as usize).min(shot.width - x0).max(1);
                    let ch = (rh as usize).min(shot.height - y0).max(1);
                    let mut cropped = Vec::with_capacity(cw * ch);
                    for row in y0..y0 + ch {
                        let start = row * shot.width + x0;
                        cropped.extend_from_slice(&shot.pixels[start..start + cw]);
                    }
                    shot = Shot { width: cw, height: ch, pixels: cropped };
                }
                Reply { content_type: "image/png", body: png(&shot) }
            }
            Query::Dom => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect(request.reply);
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "dom".into() }).is_ok() {
                        return;
                    }
                    crate::debug_server::complete_inspect(id, "text/plain; charset=utf-8".into(), b"renderer disconnected\n".to_vec());
                    return;
                }
                match &self.page {
                    Some(page) => Reply { content_type: "text/html; charset=utf-8", body: dom_markup(&page.dom).into_bytes() },
                    None => Reply::text("no document in the window\n".into()),
                }
            }
            Query::Text => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect(request.reply);
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "text".into() }).is_ok() {
                        return;
                    }
                    crate::debug_server::complete_inspect(id, "text/plain; charset=utf-8".into(), b"renderer disconnected\n".to_vec());
                    return;
                }
                match &self.layout {
                    Some((_, layout)) => Reply::text(layout.text()),
                    None => Reply::text("no layout in the window\n".into()),
                }
            }
            Query::Tree => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect(request.reply);
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "tree".into() }).is_ok() {
                        return;
                    }
                    crate::debug_server::complete_inspect(id, "text/plain; charset=utf-8".into(), b"renderer disconnected\n".to_vec());
                    return;
                }
                match (&self.page, &self.layout) {
                    (Some(page), Some((_, layout))) => {
                        let boxes = crate::script::element_boxes(layout, self.scroll_y);
                        Reply::text(dom_tree(&page.dom, &boxes))
                    }
                    (Some(page), None) => Reply::text(dom_tree(&page.dom, &HashMap::new())),
                    _ => Reply::text("no document in the window\n".into()),
                }
            }
            Query::Layout { filter } => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect(request.reply);
                    let kind = match filter {
                        Some(f) => format!("layout:{f}"),
                        None => "layout".into(),
                    };
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind }).is_ok() {
                        return;
                    }
                    crate::debug_server::complete_inspect(id, "text/plain; charset=utf-8".into(), b"renderer disconnected\n".to_vec());
                    return;
                }
                match (&self.page, &self.layout) {
                    (Some(page), Some((_, layout))) => Reply::text(layout_boxes_tsv(&page.dom, layout, filter.as_deref())),
                    _ => Reply::text("no layout in the window\n".into()),
                }
            }
            Query::Items { last } => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect(request.reply);
                    let kind = match last {
                        Some(n) => format!("items:{n}"),
                        None => "items".into(),
                    };
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind }).is_ok() {
                        return;
                    }
                    crate::debug_server::complete_inspect(id, "text/plain; charset=utf-8".into(), b"renderer disconnected\n".to_vec());
                    return;
                }
                match &self.layout {
                    Some((_, layout)) => Reply::text(display_items_txt(layout, last)),
                    None => Reply::text("no layout in the window\n".into()),
                }
            }
            Query::Styles { filter } => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect(request.reply);
                    let kind = match filter {
                        Some(f) => format!("styles:{f}"),
                        None => "styles".into(),
                    };
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind }).is_ok() {
                        return;
                    }
                    crate::debug_server::complete_inspect(id, "text/plain; charset=utf-8".into(), b"renderer disconnected\n".to_vec());
                    return;
                }
                match (&self.page, &self.layout) {
                    (Some(page), Some((_, layout))) => Reply::text(computed_styles_txt(&page.dom, layout, filter.as_deref())),
                    _ => Reply::text("no layout in the window\n".into()),
                }
            }
            Query::Memory => {
                let remote_shm = self.remote.as_ref().map_or(0, |r| r.shm_bytes());
                let browser_json = page_memory_json(
                    self.page.as_ref(),
                    self.layout.as_ref().map(|(_, l)| l),
                    &self.canvas,
                    remote_shm,
                    self.scaled.total_bytes(),
                    0,
                    self.element_scroll.len(),
                );
                if let Some(remote) = &self.remote {
                    let reply = request.reply;
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                        let renderer_json = String::from_utf8_lossy(&body);
                        let renderer_json = renderer_json.trim();
                        let combined = if renderer_json.starts_with('{') {
                            format!("{{\"browser\":{browser_json},\"renderer\":{renderer_json}}}\n")
                        } else {
                            format!("{{\"browser\":{browser_json},\"renderer\":null,\"error\":{}}}\n", json(renderer_json))
                        };
                        let _ = reply.send(Reply::json(combined));
                    }));
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "memory".into() }).is_ok() {
                        return;
                    }
                    crate::debug_server::complete_inspect(id, "text/plain".into(), b"renderer disconnected".to_vec());
                    return;
                }
                Reply::json(format!("{{\"browser\":{browser_json},\"renderer\":null}}\n"))
            }
            Query::Perf { reset } => {
                let win_w = self.canvas.width;
                let win_h = self.canvas.height;
                let scroll_y = self.scroll_y;
                if let Some(remote) = &self.remote {
                    let reply = request.reply;
                    let kind = if reset { "perf:reset" } else { "perf" };
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                        let renderer_json = String::from_utf8_lossy(&body);
                        let renderer_json = renderer_json.trim();
                        let combined = if renderer_json.starts_with('{') {
                            format!("{{\"window\":[{win_w},{win_h}],\"scroll_y\":{scroll_y:.1},\"renderer\":{renderer_json}}}\n")
                        } else {
                            format!("{{\"window\":[{win_w},{win_h}],\"scroll_y\":{scroll_y:.1},\"renderer\":null,\"error\":{}}}\n", json(renderer_json))
                        };
                        let _ = reply.send(Reply::json(combined));
                    }));
                    if remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: kind.into() }).is_ok() {
                        return;
                    }
                    crate::debug_server::complete_inspect(id, "text/plain".into(), b"renderer disconnected".to_vec());
                    return;
                }
                Reply::json(format!("{{\"window\":[{win_w},{win_h}],\"scroll_y\":{scroll_y:.1},\"renderer\":null}}\n"))
            }
            Query::Passwords => {
                // Redacted metadata only — NEVER include plaintext passwords.
                let entries = self.passwords.all();
                let mut out = format!("{{\"enabled\":{},\"count\":{},\"entries\":[", self.settings.password_manager, entries.len());
                for (i, c) in entries.iter().enumerate() {
                    let _ = write!(
                        out,
                        "{}{{\"origin\":{},\"username\":{}}}",
                        if i > 0 { "," } else { "" },
                        json(&c.origin),
                        json(&c.username),
                    );
                }
                out.push_str("],\"never\":[");
                for (i, o) in self.passwords.never_origins().iter().enumerate() {
                    let _ = write!(out, "{}{}", if i > 0 { "," } else { "" }, json(o));
                }
                let pending_prompt = matches!(
                    &self.security_dialog,
                    Some((_, _, crate::PendingSecurityAction::SavePassword { .. }))
                );
                let _ = write!(out, "],\"pending_prompt\":{pending_prompt}}}\n");
                Reply::json(out)
            }
            Query::A11y => {
                let tree = self.build_a11y_tree();
                Reply::json(tree.to_json())
            }
            _ => Reply::text("not a question\n".into()),
        };
        let _ = request.reply.send(reply);
    }
}

/// Requests as a table: number, ms into the load, method, status, cache,
/// time taken, size, type, address, and for a stream how far it got (and,
/// for YouTube's, its protection statuses).
fn network_table(list: &[Exchange], load_started: Option<Instant>) -> String {
    let mut table = String::from("n\tstart_ms\tmethod\tstatus\tcache\ttook_ms\tbytes\ttype\turl\tstream\n");
    for (i, e) in list.iter().enumerate() {
        let status = match &e.outcome {
            Ok(status) => status.to_string(),
            Err(_) if e.blocked => "BLOCKED".into(),
            Err(error) => format!("ERROR {}", short(error, 200)),
        };
        let start = load_started.map_or(0, |t| e.at.saturating_duration_since(t).saturating_sub(e.elapsed).as_millis());
        let stream = match (&e.stream, &e.ump) {
            (Some(watch), ump) => {
                let mut s = format!("{} {}", size_text(watch.bytes()), if watch.ended() { "ended" } else { "open" });
                if let Some(ump) = ump {
                    let ump = ump.lock().unwrap_or_else(|e| e.into_inner());
                    if !ump.statuses.is_empty() {
                        let _ = write!(s, "; protection {}", protection_summary(&ump.statuses));
                    }
                }
                s
            }
            (None, _) => String::new(),
        };
        let _ = writeln!(table, "{}\t{start}\t{}\t{status}\t{}\t{}\t{}\t{}\t{}\t{stream}", i + 1, e.method, if e.cached { "cache" } else { "" }, e.elapsed.as_millis(), e.size(), e.content_type, short(&e.url, 400));
    }
    table
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    #[test]
    fn redacts_url_credentials_tokens_and_jwts() {
        assert_eq!(
            redact_url("https://alice:pw@api.example/v1?q=hello&access_token=abc123&page=2&api_key=xyz#id_token=tok999"),
            "https://[REDACTED]@api.example/v1?q=hello&access_token=[REDACTED]&page=2&api_key=[REDACTED]#id_token=[REDACTED]"
        );
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.sigvalue";
        assert_eq!(
            redact_url(&format!("https://app.example/cb?state={jwt}&ok=1")),
            "https://app.example/cb?state=[REDACTED]&ok=1"
        );
        // Non-sensitive URLs stay intact.
        assert_eq!(
            redact_url("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=12"),
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&t=12"
        );
    }

    #[test]
    fn redacts_sensitive_headers_and_cookies() {
        assert_eq!(redact_header("Authorization", "Bearer secret-token"), "[REDACTED]");
        assert_eq!(redact_header("Proxy-Authorization", "Basic dXNlcjpwYXNz"), "[REDACTED]");
        assert_eq!(redact_header("X-API-Key", "k12345"), "[REDACTED]");
        assert_eq!(redact_header("Cookie", "sid=secret1; theme=dark"), "sid=[REDACTED]; theme=[REDACTED]");
        assert_eq!(
            redact_header("Set-Cookie", "sid=secret1; Path=/; HttpOnly; Secure"),
            "sid=[REDACTED]; Path=/; HttpOnly; Secure"
        );
        assert_eq!(
            redact_header("Location", "https://app.example/done?code=oauth123&next=/home"),
            "https://app.example/done?code=[REDACTED]&next=/home"
        );
        assert_eq!(redact_header("Content-Type", "text/html; charset=utf-8"), "text/html; charset=utf-8");
    }

    #[test]
    fn written_bug_report_strips_secrets_from_network_log() {
        let dir = std::env::temp_dir().join(format!("slop-bugreport-redact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let capture = Capture {
            taken: SystemTime::now(),
            info: vec![("page_url", "https://app.example/?token=[REDACTED]".into())],
            window: Shot { width: 2, height: 2, pixels: vec![0; 4] },
            page: None,
            files: vec![text_file("tabs.tsv", "tabs", "1\tshown\thttps://app.example/\tApp\n".into())],
            network: vec![Exchange {
                at: Instant::now(),
                elapsed: Duration::from_millis(12),
                method: "GET".into(),
                url: "https://user:pass@app.example/api?access_token=SUPERSECRET&v=1".into(),
                destination: "fetch".into(),
                navigation: false,
                outcome: Ok(302),
                cached: false,
                blocked: false,
                bytes: 0,
                content_type: "text/plain".into(),
                referrer: "https://app.example/login?session_id=SESS999".into(),
                location: "https://app.example/home?code=AUTHCODE888".into(),
                headers: vec![
                    ("Authorization".into(), "Bearer BEARER777".into()),
                    ("Set-Cookie".into(), "sid=COOKIE666; HttpOnly; Secure".into()),
                ],
                body: None,
                stream: None,
                stream_body: None,
                ump: None,
            }],
            load_started: None,
            page_url: "https://app.example/".into(),
        };
        let out_dir = write(&dir, "test report", &capture).expect("write report");
        let net_tsv = std::fs::read_to_string(out_dir.join("network.tsv")).unwrap();
        let net_hdrs = std::fs::read_to_string(out_dir.join("network-headers.txt")).unwrap();
        for secret in ["user:pass", "SUPERSECRET", "SESS999", "AUTHCODE888", "BEARER777", "COOKIE666"] {
            assert!(!net_tsv.contains(secret), "network.tsv leaked {secret}: {net_tsv}");
            assert!(!net_hdrs.contains(secret), "network-headers.txt leaked {secret}: {net_hdrs}");
        }
        assert!(net_tsv.contains("access_token=[REDACTED]"));
        assert!(net_hdrs.contains("Authorization: [REDACTED]"));
        assert!(net_hdrs.contains("Set-Cookie: sid=[REDACTED]; HttpOnly; Secure"));

        let dlg = Dialog {
            text: String::new(),
            focus: Focus::Text,
            capture,
            saved: None,
            buttons: [(0, 0, 0, 0); 2],
        };
        let summary = dlg.share_summary().join("\n");
        assert!(summary.contains("Authorization, cookies och URL-tokens rensas"));
        assert!(
            summary.contains("dom.html") && summary.contains("screenshot.png"),
            "bug-report confirmation preview must warn about visible page content in dom.html and screenshot.png: {summary}"
        );
        assert_eq!(
            redact_url("about:passwords?add_origin=https://accounts.google.com&add_user=u&add_pass=SECRET"),
            "about:passwords"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
