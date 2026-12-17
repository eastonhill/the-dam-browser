//! A local HTTP server for a WPT checkout, standing in for wptserve.
//!
//! Serves static files with their MIME types and `.headers` / `.sub.headers`
//! files, generates the `.any.html` / `.window.html` / `.worker.html` wrappers
//! for multi-global tests, performs `.sub.` substitutions across dual ports
//! and multi-origin hostnames, applies `?pipe=` transforms, serves our own
//! `/resources/testharnessreport.js` and `testdriver-vendor.js`, and executes
//! WPT `.py` handlers via a persistent `python3` worker (`py_worker.py`).

use super::json::{self, Json};
use super::meta;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex};
use std::time::Duration;

/// Our results reporter, in place of the checkout's.
pub const TESTHARNESSREPORT: &str = include_str!("testharnessreport.js");
/// What WebDriver would do for `testdriver.js`, done in the page.
pub const TESTDRIVER_VENDOR: &str = include_str!("testdriver-vendor.js");
/// Persistent Python `.py` handler worker script.
const PY_WORKER_SCRIPT: &str = include_str!("py_worker.py");

static PY_WORKER_ID: AtomicU64 = AtomicU64::new(1);
static UUID_COUNTER: AtomicU64 = AtomicU64::new(1);

struct PyWorkerProcess {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Response>>>>,
    alive: Arc<AtomicBool>,
}

impl PyWorkerProcess {
    fn terminate(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for PyWorkerProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

struct PyWorker {
    root: PathBuf,
    script_path: Mutex<Option<PathBuf>>,
    proc: Mutex<Option<Arc<PyWorkerProcess>>>,
    next_id: AtomicU64,
    unavailable: AtomicBool,
}

impl PyWorker {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            script_path: Mutex::new(None),
            proc: Mutex::new(None),
            next_id: AtomicU64::new(1),
            unavailable: AtomicBool::new(false),
        }
    }

    fn ensure_script(&self) -> std::io::Result<PathBuf> {
        let mut guard = self.script_path.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref p) = *guard {
            if p.is_file() {
                return Ok(p.clone());
            }
        }
        let id = PY_WORKER_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("slop-wpt-pyworker-{}-{id}.py", std::process::id()));
        std::fs::write(&path, PY_WORKER_SCRIPT)?;
        *guard = Some(path.clone());
        Ok(path)
    }

    fn spawn_proc(&self) -> Option<Arc<PyWorkerProcess>> {
        let script = self.ensure_script().ok()?;
        let debug_py = std::env::var_os("SLOP_DEBUG_WPT_PY").is_some();
        for exe in ["python3", "python"] {
            let mut cmd = Command::new(exe);
            cmd.arg("-u")
                .arg(&script)
                .arg(&self.root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(if debug_py { Stdio::inherit() } else { Stdio::null() });
            if let Ok(mut child) = cmd.spawn() {
                let stdin = child.stdin.take()?;
                let stdout = child.stdout.take()?;
                let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Response>>>> =
                    Arc::new(Mutex::new(HashMap::new()));
                let alive = Arc::new(AtomicBool::new(true));
                let pending_reader = pending.clone();
                let alive_reader = alive.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if let Some((id, resp)) = parse_py_reply(&line) {
                                    let tx = pending_reader
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove(&id);
                                    if let Some(tx) = tx {
                                        let _ = tx.send(resp);
                                    }
                                }
                            }
                        }
                    }
                    alive_reader.store(false, Ordering::SeqCst);
                    pending_reader.lock().unwrap_or_else(|e| e.into_inner()).clear();
                });
                return Some(Arc::new(PyWorkerProcess {
                    child: Mutex::new(child),
                    stdin: Mutex::new(stdin),
                    pending,
                    alive,
                }));
            }
        }
        self.unavailable.store(true, Ordering::Relaxed);
        None
    }

    fn get_or_spawn(&self) -> Option<Arc<PyWorkerProcess>> {
        let mut guard = self.proc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref p) = *guard {
            if p.alive.load(Ordering::SeqCst) {
                return Some(p.clone());
            }
        }
        if let Some(dead) = guard.take() {
            dead.terminate();
        }
        let spawned = self.spawn_proc()?;
        *guard = Some(spawned.clone());
        Some(spawned)
    }

    fn invalidate_proc(&self, dead: &Arc<PyWorkerProcess>) {
        dead.terminate();
        let mut guard = self.proc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cur) = *guard {
            if Arc::ptr_eq(cur, dead) {
                *guard = None;
            }
        }
    }

    fn invoke(
        &self,
        file: &Path,
        req: &RequestInfo<'_>,
        host: &str,
        port: u16,
        port2: u16,
        listen_port: u16,
    ) -> Option<Response> {
        if self.unavailable.load(Ordering::Relaxed) {
            return None;
        }
        let headers_json = Json::Array(
            req.headers
                .iter()
                .map(|(k, v)| Json::Array(vec![json::str(k.clone()), json::str(v.clone())]))
                .collect(),
        );

        for attempt in 0..2 {
            let proc = self.get_or_spawn()?;
            let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let payload = json::obj(vec![
                ("id", Json::Number(req_id as f64)),
                ("file", json::str(file.to_string_lossy().into_owned())),
                ("method", json::str(req.method)),
                ("url", json::str(req.target)),
                ("headers", headers_json.clone()),
                ("body_b64", json::str(base64_encode(req.body))),
                ("doc_root", json::str(self.root.to_string_lossy().into_owned())),
                ("host", json::str(host)),
                ("port", Json::Number(port as f64)),
                ("port2", Json::Number(port2 as f64)),
                ("listen_port", Json::Number(listen_port as f64)),
            ])
            .to_text();

            let (tx, rx) = mpsc::channel();
            {
                let mut pending = proc.pending.lock().unwrap_or_else(|e| e.into_inner());
                if !proc.alive.load(Ordering::SeqCst) {
                    drop(pending);
                    self.invalidate_proc(&proc);
                    continue;
                }
                pending.insert(req_id, tx);
            }

            let write_ok = {
                let mut stdin = proc.stdin.lock().unwrap_or_else(|e| e.into_inner());
                stdin.write_all(payload.as_bytes()).is_ok()
                    && stdin.write_all(b"\n").is_ok()
                    && stdin.flush().is_ok()
            };
            if !write_ok {
                proc.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
                self.invalidate_proc(&proc);
                if attempt == 1 {
                    return None;
                }
                continue;
            }

            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(resp) => return Some(resp),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    proc.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
                    return None;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.invalidate_proc(&proc);
                    if attempt == 1 {
                        return None;
                    }
                }
            }
        }
        None
    }

    fn shutdown(&self) {
        if let Some(proc) = self.proc.lock().unwrap_or_else(|e| e.into_inner()).take() {
            proc.terminate();
        }
        if let Some(path) = self.script_path.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for PyWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn parse_py_reply(line: &str) -> Option<(u64, Response)> {
    let v = json::parse(line.trim())?;
    let id = match v.get("id") {
        Some(Json::Number(n)) if *n >= 0.0 => *n as u64,
        _ => return None,
    };
    let status = match v.get("status") {
        Some(Json::Number(n)) => (*n as u16).clamp(100, 599),
        _ => 200,
    };
    let mut headers = Vec::new();
    if let Some(arr) = v.get("headers").and_then(Json::as_array) {
        for item in arr {
            if let Some(pair) = item.as_array() {
                if pair.len() >= 2 {
                    if let (Some(k), Some(val)) = (pair[0].as_str(), pair[1].as_str()) {
                        headers.push((k.to_string(), val.to_string()));
                    }
                }
            }
        }
    }
    let body = v
        .get("body_b64")
        .and_then(Json::as_str)
        .and_then(base64_decode)
        .unwrap_or_default();
    let close_connection = matches!(v.get("close_connection"), Some(Json::Bool(true)));
    let mut resp = Response::new(status, headers, body);
    resp.close_connection = close_connection;
    Some((id, resp))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

struct ServerState {
    root: PathBuf,
    host: String,
    port: u16,
    port2: u16,
    tls_port: u16,
    py_worker: PyWorker,
}

pub struct Server {
    pub port: u16,
    pub port2: u16,
    pub tls_port: u16,
    pub ca_cert_path: Option<PathBuf>,
    state: Arc<ServerState>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.state.py_worker.shutdown();
    }
}

fn spawn_accept_loop(listener: TcpListener, state: Arc<ServerState>, listen_port: u16) {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state = state.clone();
            std::thread::spawn(move || {
                let _ = handle(&state, super::ws_server::WsStream::Plain(stream), listen_port, false);
            });
        }
    });
}

fn spawn_tls_accept_loop(
    listener: TcpListener,
    state: Arc<ServerState>,
    acceptor: Arc<slop_net::TlsAcceptor>,
    listen_port: u16,
) {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state = state.clone();
            let acceptor = acceptor.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                if let Ok(tls) = acceptor.accept(stream) {
                    let _ = handle(&state, super::ws_server::WsStream::Tls(Box::new(tls)), listen_port, true);
                }
            });
        }
    });
}

/// Start serving `root` on loopback at `port` (0: an ephemeral one) plus a
/// second ephemeral HTTP port (`port2`) for WPT multi-origin/dual-port tests,
/// and a TLS port (`tls_port`) for `wss://` and `https://` when WPT's certs
/// exist under `root/tools/certs/`.
pub fn start(root: &Path, port: u16) -> std::io::Result<Server> {
    let listener1 = TcpListener::bind(("127.0.0.1", port))?;
    let port1 = listener1.local_addr()?.port();
    let listener2 = TcpListener::bind(("127.0.0.1", 0))?;
    let port2 = listener2.local_addr()?.port();
    // Best-effort IPv6 loopback binds so `www.localhost` / `www1.localhost` /
    // `www2.localhost` work immediately on systems that resolve them to `::1`.
    let listener1_v6 = TcpListener::bind(("::1", port1)).ok();
    let listener2_v6 = TcpListener::bind(("::1", port2)).ok();

    let cert_path = root.join("tools/certs/web-platform.test.pem");
    let key_path = root.join("tools/certs/web-platform.test.key");
    let ca_path = root.join("tools/certs/cacert.pem");
    let tls_setup = if cert_path.is_file() && key_path.is_file() {
        slop_net::TlsAcceptor::from_pem_files(&cert_path, &key_path).ok().and_then(|acceptor| {
            let l_v4 = TcpListener::bind(("127.0.0.1", 0)).ok()?;
            let tport = l_v4.local_addr().ok()?.port();
            let l_v6 = TcpListener::bind(("::1", tport)).ok();
            Some((Arc::new(acceptor), l_v4, l_v6, tport))
        })
    } else {
        None
    };
    let tls_port = tls_setup.as_ref().map_or(port1, |(_, _, _, p)| *p);
    let ca_cert_path = if tls_setup.is_some() && ca_path.is_file() {
        Some(ca_path)
    } else {
        None
    };

    let state = Arc::new(ServerState {
        root: root.to_path_buf(),
        host: "localhost".to_string(),
        port: port1,
        port2,
        tls_port,
        py_worker: PyWorker::new(root.to_path_buf()),
    });

    spawn_accept_loop(listener1, state.clone(), port1);
    spawn_accept_loop(listener2, state.clone(), port2);
    if let Some(l) = listener1_v6 {
        spawn_accept_loop(l, state.clone(), port1);
    }
    if let Some(l) = listener2_v6 {
        spawn_accept_loop(l, state.clone(), port2);
    }
    if let Some((acceptor, l_v4, l_v6, tport)) = tls_setup {
        spawn_tls_accept_loop(l_v4, state.clone(), acceptor.clone(), tport);
        if let Some(l) = l_v6 {
            spawn_tls_accept_loop(l, state.clone(), acceptor, tport);
        }
    }

    Ok(Server { port: port1, port2, tls_port, ca_cert_path, state })
}

fn handle(
    state: &ServerState,
    stream: super::ws_server::WsStream,
    listen_port: u16,
    is_tls: bool,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream);
    // Keep-alive: answer requests on this connection until it closes.
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_ascii_whitespace();
        let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("/").to_string());
        let mut length = 0usize;
        let mut chunked = false;
        let mut req_headers: Vec<(String, String)> = Vec::new();
        let mut close = parts.next() == Some("HTTP/1.0");
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h)? == 0 {
                return Ok(());
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((name, value)) = h.split_once(':') {
                let name_t = name.trim();
                let val_t = value.trim();
                match name_t.to_ascii_lowercase().as_str() {
                    "content-length" => length = val_t.parse().unwrap_or(0),
                    "transfer-encoding" => chunked = val_t.to_ascii_lowercase().contains("chunked"),
                    "connection" => close = val_t.eq_ignore_ascii_case("close"),
                    _ => {}
                }
                req_headers.push((name_t.to_string(), val_t.to_string()));
            }
        }
        // RFC 6455 WebSocket upgrade dispatch: hand off stream to ws_server.
        let is_ws_upgrade = method.eq_ignore_ascii_case("GET")
            && req_headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("upgrade")
                    && v.split(',').any(|t| t.trim().eq_ignore_ascii_case("websocket"))
            })
            && req_headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("connection")
                    && v.split(',').any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
            });
        if is_ws_upgrade {
            let buffered = reader.buffer().to_vec();
            let stream = reader.into_inner();
            return super::ws_server::handle_ws_upgrade(stream, buffered, &target, &req_headers);
        }
        let mut req_body = Vec::new();
        if chunked {
            loop {
                let mut sz = String::new();
                if reader.read_line(&mut sz)? == 0 {
                    break;
                }
                let n = usize::from_str_radix(sz.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
                if n == 0 {
                    // Consume trailing CRLF / trailers.
                    loop {
                        let mut tr = String::new();
                        if reader.read_line(&mut tr)? == 0 || tr.trim().is_empty() {
                            break;
                        }
                    }
                    break;
                }
                let start = req_body.len();
                req_body.resize(start + n, 0);
                reader.read_exact(&mut req_body[start..])?;
                let mut crlf = String::new();
                let _ = reader.read_line(&mut crlf);
            }
        } else if length > 0 {
            let capped = length.min(16 * 1024 * 1024);
            (&mut reader).take(capped as u64).read_to_end(&mut req_body)?;
            if length > capped {
                std::io::copy(&mut (&mut reader).take((length - capped) as u64), &mut std::io::sink())?;
            }
        }
        let req = RequestInfo {
            method: &method,
            target: &target,
            headers: &req_headers,
            body: &req_body,
        };
        let response = respond_with_state(
            &state.root,
            &req,
            &state.host,
            state.port,
            state.port2,
            state.tls_port,
            listen_port,
            is_tls,
            Some(&state.py_worker),
        );
        if response.close_without_response {
            return Ok(());
        }
        if response.close_connection {
            close = true;
        }
        let has_cache_control = response.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cache-control"));
        let has_content_length = response.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        let has_transfer_encoding = response.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
        let no_body_status = response.status < 200 || response.status == 204 || response.status == 304;
        let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, reason(response.status));
        if !has_content_length && !has_transfer_encoding && !no_body_status {
            head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
        }
        for (k, v) in &response.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        if !has_cache_control && !response.suppress_no_store {
            head.push_str("Cache-Control: no-store\r\n");
        }
        if close {
            head.push_str("Connection: close\r\n");
        }
        head.push_str("\r\n");
        let out = reader.get_mut();
        out.write_all(head.as_bytes())?;
        if method != "HEAD" && !no_body_status {
            if response.trickle.is_empty() {
                out.write_all(&response.body)?;
            } else {
                out.flush()?;
                write_trickled(out, &response.body, &response.trickle)?;
            }
        }
        out.flush()?;
        if close {
            return Ok(());
        }
    }
}

fn write_trickled(stream: &mut impl Write, body: &[u8], ops: &[TrickleOp]) -> std::io::Result<()> {
    let mut offset = 0usize;
    let mut total_slept = Duration::ZERO;
    let max_total = Duration::from_secs(10);
    let mut idx = 0usize;
    let mut repeat_guard = 0usize;
    while idx < ops.len() {
        match ops[idx] {
            TrickleOp::Delay(d) => {
                let remaining = max_total.saturating_sub(total_slept);
                let sleep_dur = d.min(remaining);
                if !sleep_dur.is_zero() {
                    std::thread::sleep(sleep_dur);
                    total_slept += sleep_dur;
                }
                idx += 1;
            }
            TrickleOp::Bytes(n) => {
                if offset < body.len() {
                    let end = (offset + n).min(body.len());
                    stream.write_all(&body[offset..end])?;
                    stream.flush()?;
                    offset = end;
                }
                idx += 1;
            }
            TrickleOp::Repeat(n) => {
                repeat_guard += 1;
                if offset < body.len() && n > 0 && n <= idx && repeat_guard < 10_000 {
                    idx -= n;
                } else {
                    idx += 1;
                }
            }
        }
    }
    if offset < body.len() {
        stream.write_all(&body[offset..])?;
    }
    Ok(())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

pub struct RequestInfo<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
}

impl RequestInfo<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TrickleOp {
    Delay(Duration),
    Bytes(usize),
    Repeat(usize),
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub suppress_no_store: bool,
    pub close_without_response: bool,
    pub close_connection: bool,
    pub trickle: Vec<TrickleOp>,
}

impl Response {
    fn new(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Self {
        Self {
            status,
            headers,
            body,
            suppress_no_store: false,
            close_without_response: false,
            close_connection: false,
            trickle: Vec::new(),
        }
    }
}

fn not_found() -> Response {
    Response::new(404, vec![("Content-Type".into(), "text/plain".into())], b"not found".to_vec())
}

/// In-memory WPT stash shared across requests (used by `stash-take.py` / `long-wav.py`).
static STASH: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct CustomResponseState {
    network_error: bool,
    run_count: usize,
    status_code: u16,
    content_type: String,
}

impl Default for CustomResponseState {
    fn default() -> Self {
        Self {
            network_error: false,
            run_count: 0,
            status_code: 200,
            content_type: "application/javascript".into(),
        }
    }
}

static CUSTOM_RESPONSES: LazyLock<Mutex<HashMap<String, CustomResponseState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `%XX` escapes decoded.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn mime_type(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        // No charset, as wptserve: a page's <meta charset> must count.
        "html" | "htm" => "text/html",
        "xhtml" | "xht" => "application/xhtml+xml",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "css" => "text/css",
        "txt" => "text/plain",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "jxl" => "image/jxl",
        "heic" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "ogg" | "oga" => "audio/ogg",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "vtt" => "text/vtt",
        _ => "application/octet-stream",
    }
}

fn query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                return Some(percent_decode(v));
            }
        }
    }
    None
}

fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Parse a single HTTP byte-range spec (`Range: bytes=start-end`, `bytes=start-`, `bytes=-suffix`).
/// Returns `None` if the header is not a single byte range (serve full 200),
/// `Some(Ok((start, end_inclusive)))` if satisfiable, or `Some(Err(()))` for 416.
fn parse_byte_range(header: &str, total: usize) -> Option<Result<(usize, usize), ()>> {
    let rest = header.trim().strip_prefix("bytes=")?;
    if rest.contains(',') {
        return None;
    }
    let (s_part, e_part) = rest.split_once('-')?;
    let (s_part, e_part) = (s_part.trim(), e_part.trim());
    if s_part.is_empty() && e_part.is_empty() {
        return None;
    }
    if s_part.is_empty() {
        let suffix: usize = e_part.parse().ok()?;
        if suffix == 0 || total == 0 {
            return Some(Err(()));
        }
        return Some(Ok((total.saturating_sub(suffix), total - 1)));
    }
    let start: usize = s_part.parse().ok()?;
    if e_part.is_empty() {
        if start >= total {
            return Some(Err(()));
        }
        return Some(Ok((start, total - 1)));
    }
    let end: usize = e_part.parse().ok()?;
    if start > end || start >= total {
        return Some(Err(()));
    }
    Some(Ok((start, end.min(total - 1))))
}

/// Create a 44-byte PCM WAV header matching WPT's `fetch/range/resources/long-wav.py`.
fn create_wav_header(sample_rate: u32, bit_depth: u16, channels: u16, duration: u32) -> Vec<u8> {
    let bytes_per_sample = (bit_depth / 8) as u32;
    let block_align = channels * (bit_depth / 8);
    let byte_rate = sample_rate * bytes_per_sample * channels as u32;
    let sub_chunk_2_size = duration * byte_rate;
    let mut data = Vec::with_capacity(44);
    data.extend_from_slice(b"RIFF");
    data.extend_from_slice(&(36 + sub_chunk_2_size).to_le_bytes());
    data.extend_from_slice(b"WAVE");
    data.extend_from_slice(b"fmt ");
    data.extend_from_slice(&16u32.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&channels.to_le_bytes());
    data.extend_from_slice(&sample_rate.to_le_bytes());
    data.extend_from_slice(&byte_rate.to_le_bytes());
    data.extend_from_slice(&block_align.to_le_bytes());
    data.extend_from_slice(&bit_depth.to_le_bytes());
    data.extend_from_slice(b"data");
    data.extend_from_slice(&sub_chunk_2_size.to_le_bytes());
    data
}

/// Parse `bytes=(\d*)-(\d*)` as used by WPT's Python range handlers.
fn parse_py_range(header: &str) -> Option<(Option<usize>, Option<usize>)> {
    let rest = header.strip_prefix("bytes=")?;
    let (s, e) = rest.split_once('-')?;
    if !s.bytes().all(|b| b.is_ascii_digit()) || !e.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let start = if s.is_empty() { None } else { Some(s.parse().ok()?) };
    let end = if e.is_empty() { None } else { Some(e.parse().ok()?) };
    Some((start, end))
}

/// The answer to a GET of `target` (path and query) under `root`.
#[allow(dead_code)]
pub fn respond(root: &Path, target: &str, port: u16) -> Response {
    let req = RequestInfo { method: "GET", target, headers: &[], body: &[] };
    respond_request(root, &req, port)
}

/// The answer to a full HTTP request under `root`.
pub fn respond_request(root: &Path, req: &RequestInfo<'_>, port: u16) -> Response {
    respond_with_state(root, req, "127.0.0.1", port, port, port, port, false, None)
}

#[allow(clippy::too_many_arguments)]
fn respond_with_state(
    root: &Path,
    req: &RequestInfo<'_>,
    host: &str,
    port: u16,
    port2: u16,
    tls_port: u16,
    listen_port: u16,
    is_tls: bool,
    py_worker: Option<&PyWorker>,
) -> Response {
    let target = req.target;
    let path = target.split(['?', '#']).next().unwrap_or("/");
    let path = percent_decode(path);
    if !path.starts_with('/') || path.split('/').any(|p| p == "..") {
        return Response::new(403, vec![], b"forbidden".to_vec());
    }
    // WPT `tools/serve/serve.py` global rewrite (`rewrites = [("GET", "/resources/WebIDLParser.js", "/resources/webidl2/lib/webidl2.js")]`).
    let path = if path == "/resources/WebIDLParser.js" {
        "/resources/webidl2/lib/webidl2.js".to_string()
    } else {
        path
    };
    for (name, body) in [("/resources/testharnessreport.js", TESTHARNESSREPORT), ("/resources/testdriver-vendor.js", TESTDRIVER_VENDOR)] {
        if path == name {
            return Response::new(200, vec![("Content-Type".into(), "text/javascript; charset=utf-8".into())], body.as_bytes().to_vec());
        }
    }
    let query = target.split_once('?').map_or("", |(_, q)| q.split('#').next().unwrap_or(""));
    let (req_host, req_port) = req
        .header("host")
        .map(|h| match h.rsplit_once(':') {
            Some((hn, hp)) if hp.bytes().all(|b| b.is_ascii_digit()) => (hn, hp.parse().unwrap_or(listen_port)),
            _ => (h, listen_port),
        })
        .unwrap_or((host, listen_port));
    let sub_ctx = SubContext {
        host,
        req_host,
        port,
        port2,
        tls_port,
        req_port,
        is_tls,
        path: &path,
        query,
        headers: req.headers,
    };
    let file: PathBuf = root.join(&path[1..]);
    let apply_sidecar_headers = |headers: &mut Vec<(String, String)>, primary: &Path, secondary: Option<&Path>| {
        let mut extras: Vec<(PathBuf, bool)> = Vec::new();
        if let Some(d) = primary.parent() {
            extras.push((d.join("__dir__.headers"), false));
            extras.push((d.join("__dir__.sub.headers"), true));
        }
        extras.push((PathBuf::from(format!("{}.headers", primary.display())), false));
        extras.push((PathBuf::from(format!("{}.sub.headers", primary.display())), true));
        if let Some(sec) = secondary {
            extras.push((PathBuf::from(format!("{}.headers", sec.display())), false));
            extras.push((PathBuf::from(format!("{}.sub.headers", sec.display())), true));
        }
        for (extra, do_sub) in extras {
            if let Ok(raw_text) = std::fs::read_to_string(&extra) {
                let text = if do_sub {
                    substitute_full(&raw_text, &sub_ctx)
                } else {
                    raw_text
                };
                let mut seen_in_file: Vec<String> = Vec::new();
                for line in text.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        let (k, v) = (k.trim().to_string(), v.trim().to_string());
                        if !seen_in_file.iter().any(|s| s.eq_ignore_ascii_case(&k)) {
                            headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&k));
                            seen_in_file.push(k.clone());
                        }
                        headers.push((k, v));
                    }
                }
            }
        }
    };
    // Generated wrappers for multi-global and dedicated-worker tests.
    for (html, js, any) in [(".any.html", ".any.js", true), (".window.html", ".window.js", false)] {
        if let Some(stem) = path.strip_suffix(html) {
            if file.is_file() {
                break;
            }
            let script = format!("{stem}{js}");
            let script_file = root.join(&script[1..]);
            let Ok(source) = std::fs::read_to_string(&script_file) else { return not_found() };
            let metadata = meta::script_metadata(&source);
            let mut headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
            apply_sidecar_headers(&mut headers, &script_file, Some(&file));
            return Response::new(200, headers, meta::wrapper_page(&script, &metadata, any).into_bytes());
        }
    }
    if let Some(stem) = path.strip_suffix(".any.worker.html") {
        if !file.is_file() {
            let script = format!("{stem}.any.js");
            let script_file = root.join(&script[1..]);
            let Ok(source) = std::fs::read_to_string(&script_file) else { return not_found() };
            let metadata = meta::script_metadata(&source);
            let mut headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
            apply_sidecar_headers(&mut headers, &script_file, Some(&file));
            let worker_js = format!("{stem}.any.worker.js");
            return Response::new(200, headers, meta::worker_wrapper_page(&worker_js, &metadata).into_bytes());
        }
    }
    if let Some(stem) = path.strip_suffix(".any.worker.js") {
        if !file.is_file() {
            let script = format!("{stem}.any.js");
            let script_file = root.join(&script[1..]);
            let Ok(source) = std::fs::read_to_string(&script_file) else { return not_found() };
            let metadata = meta::script_metadata(&source);
            let mut headers = vec![("Content-Type".into(), "text/javascript; charset=utf-8".into())];
            apply_sidecar_headers(&mut headers, &script_file, Some(&file));
            return Response::new(200, headers, meta::any_worker_script(&script, &metadata).into_bytes());
        }
    }
    if let Some(stem) = path.strip_suffix(".any.sharedworker.html") {
        if !file.is_file() {
            let script = format!("{stem}.any.js");
            let script_file = root.join(&script[1..]);
            let Ok(source) = std::fs::read_to_string(&script_file) else { return not_found() };
            let metadata = meta::script_metadata(&source);
            let mut headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
            apply_sidecar_headers(&mut headers, &script_file, Some(&file));
            let worker_js = format!("{stem}.any.sharedworker.js");
            return Response::new(200, headers, meta::sharedworker_wrapper_page(&worker_js, &metadata).into_bytes());
        }
    }
    if let Some(stem) = path.strip_suffix(".any.sharedworker.js") {
        if !file.is_file() {
            let script = format!("{stem}.any.js");
            let script_file = root.join(&script[1..]);
            let Ok(source) = std::fs::read_to_string(&script_file) else { return not_found() };
            let metadata = meta::script_metadata(&source);
            let mut headers = vec![("Content-Type".into(), "text/javascript; charset=utf-8".into())];
            apply_sidecar_headers(&mut headers, &script_file, Some(&file));
            return Response::new(200, headers, meta::any_worker_script(&script, &metadata).into_bytes());
        }
    }
    if let Some(stem) = path.strip_suffix(".worker.html") {
        if !file.is_file() {
            let script = format!("{stem}.worker.js");
            let script_file = root.join(&script[1..]);
            let Ok(source) = std::fs::read_to_string(&script_file) else { return not_found() };
            let metadata = meta::script_metadata(&source);
            let mut headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
            apply_sidecar_headers(&mut headers, &script_file, Some(&file));
            return Response::new(200, headers, meta::worker_wrapper_page(&script, &metadata).into_bytes());
        }
    }
    // Dynamic WPT `.py` handler execution via persistent Python worker.
    if path.ends_with(".py") && file.is_file() {
        if let Some(worker) = py_worker {
            if let Some(resp) = worker.invoke(&file, req, host, port, port2, listen_port) {
                return apply_pipes(resp, query, &sub_ctx);
            }
        }
    }
    // Fallback pure-Rust handlers (used when python3 is unavailable or in
    // unit tests calling `respond()` without a `.py` file on disk).
    if path.ends_with(".py") {
        if let Some(resp) = fallback_py_handler(root, &file, &path, query, req) {
            return apply_pipes(resp, query, &sub_ctx);
        }
        return not_found();
    }
    if file.is_dir() {
        return Response::new(
            200,
            vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
            b"<!doctype html><title>Directory</title>".to_vec(),
        );
    }
    if !file.is_file() {
        return not_found();
    }
    let Ok(mut body) = std::fs::read(&file) else { return not_found() };
    // WPT `.asis` files contain raw HTTP responses (`HTTP/1.1 <code> ...\r\nHeaders\r\n\r\nBody`).
    if path.ends_with(".asis") {
        let filename = path.rsplit('/').next().unwrap_or("");
        if filename.split('.').any(|f| f == "sub") {
            body = substitute_full(&String::from_utf8_lossy(&body), &sub_ctx).into_bytes();
        }
        let (head_bytes, body_bytes) = if let Some(pos) = body.windows(4).position(|w| w == b"\r\n\r\n") {
            (&body[..pos], body[pos + 4..].to_vec())
        } else if let Some(pos) = body.windows(2).position(|w| w == b"\n\n") {
            (&body[..pos], body[pos + 2..].to_vec())
        } else {
            (body.as_slice(), Vec::new())
        };
        let head_str = String::from_utf8_lossy(head_bytes);
        let mut lines = head_str.lines();
        let status = lines
            .next()
            .and_then(|l| l.split_ascii_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(200);
        let mut asis_headers = Vec::new();
        for line in lines {
            let line = line.trim_end_matches('\r');
            if let Some((k, v)) = line.split_once(':') {
                asis_headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        return apply_pipes(Response::new(status, asis_headers, body_bytes), query, &sub_ctx);
    }
    let mut headers = vec![("Content-Type".to_string(), mime_type(&path).to_string())];
    apply_sidecar_headers(&mut headers, &file, None);
    let filename = path.rsplit('/').next().unwrap_or("");
    if filename.split('.').any(|f| f == "sub") {
        body = substitute_full(&String::from_utf8_lossy(&body), &sub_ctx).into_bytes();
    }
    let mut resp = apply_pipes(Response::new(200, headers, body), query, &sub_ctx);
    // HTTP Range requests (RFC 9110 §14.2) on 200 static responses.
    if resp.status == 200 && matches!(req.method, "GET" | "HEAD") {
        if !resp.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("accept-ranges")) {
            resp.headers.push(("Accept-Ranges".into(), "bytes".into()));
        }
        if let Some(range_hdr) = req.header("range") {
            let total = resp.body.len();
            match parse_byte_range(range_hdr, total) {
                Some(Ok((start, end))) => {
                    resp.status = 206;
                    resp.body = resp.body[start..=end].to_vec();
                    resp.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-range"));
                    resp.headers.push(("Content-Range".into(), format!("bytes {start}-{end}/{total}")));
                }
                Some(Err(())) => {
                    resp.status = 416;
                    resp.body.clear();
                    resp.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-range"));
                    resp.headers.push(("Content-Range".into(), format!("bytes */{total}")));
                }
                None => {}
            }
        }
    }
    resp
}

fn fallback_py_handler(root: &Path, file: &Path, path: &str, query: &str, req: &RequestInfo<'_>) -> Option<Response> {
    if path == "/common/redirect.py" {
        let mut status: u16 = 302;
        let mut location = String::new();
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "status" {
                    status = v.parse().unwrap_or(302);
                } else if k == "location" {
                    location = percent_decode(v);
                }
            }
        }
        return Some(Response::new(
            status,
            vec![("Location".into(), location), ("Content-Type".into(), "text/plain".into())],
            Vec::new(),
        ));
    }
    if path.ends_with("/echo-content.py") {
        let headers = vec![
            ("X-Request-Method".into(), req.method.to_string()),
            ("X-Request-Content-Length".into(), req.header("content-length").unwrap_or("NO").to_string()),
            ("X-Request-Content-Type".into(), req.header("content-type").unwrap_or("NO").to_string()),
            ("Content-Type".into(), "text/plain".into()),
        ];
        return Some(Response::new(200, headers, req.body.to_vec()));
    }
    if path.ends_with("/serve-with-content-type.py") {
        let Some(fn_name) = query_param(query, "fn") else {
            return Some(Response::new(400, vec![("Content-Type".into(), "text/plain".into())], b"missing fn".to_vec()));
        };
        if fn_name.split('/').any(|p| p == "..") {
            return Some(Response::new(403, vec![], b"forbidden".to_vec()));
        }
        let ct = query_param(query, "ct").unwrap_or_else(|| mime_type(&fn_name).to_string());
        let Some(dir) = file.parent() else { return Some(not_found()) };
        let Ok(content) = std::fs::read(dir.join(&fn_name)) else {
            return Some(Response::new(400, vec![("Content-Type".into(), "text/plain".into())], b"file not found".to_vec()));
        };
        return Some(Response::new(200, vec![("Content-Type".into(), ct)], content));
    }
    if path.ends_with("/serve-custom-response.py") {
        let key = query_param(query, "key").unwrap_or_default();
        let action = query_param(query, "action");
        let mut map = CUSTOM_RESPONSES.lock().unwrap_or_else(|e| e.into_inner());
        let state = map.entry(key).or_default();
        match action.as_deref() {
            Some("stat") => {
                return Some(Response::new(200, vec![("Content-Type".into(), "text/plain".into())], state.run_count.to_string().into_bytes()));
            }
            Some("reset-stat") => {
                state.run_count = 0;
                return Some(Response::new(200, vec![("Content-Type".into(), "text/plain".into())], b"OK".to_vec()));
            }
            Some("set") => {
                if let Some(code) = query_param(query, "code").and_then(|c| c.parse::<u16>().ok()) {
                    state.status_code = code;
                }
                if let Some(ct) = query_param(query, "content-type") {
                    state.content_type = ct;
                }
                if let Some(ne) = query_param(query, "network-error") {
                    state.network_error = ne.eq_ignore_ascii_case("true");
                }
                return Some(Response::new(200, vec![("Content-Type".into(), "text/plain".into())], b"OK".to_vec()));
            }
            _ => {
                state.run_count += 1;
                if state.network_error {
                    let mut r = Response::new(500, vec![], Vec::new());
                    r.close_without_response = true;
                    return Some(r);
                }
                let ct = state.content_type.clone();
                let status = state.status_code;
                let body = match ct.as_str() {
                    "application/javascript" => b"export default 'hello';".to_vec(),
                    "application/json" => b"{\"hello\": \"world\"}".to_vec(),
                    "text/css" => b"#test { background-color: rgb(0, 255, 0); }".to_vec(),
                    _ => b"42".to_vec(),
                };
                return Some(Response::new(status, vec![("Content-Type".into(), ct)], body));
            }
        }
    }
    if path == "/fetch/range/resources/stash-take.py" {
        let key = query_param(query, "key").unwrap_or_default();
        let val = STASH.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        let body = match val {
            Some(v) => json_quote(&v),
            None => "null".into(),
        };
        return Some(Response::new(200, vec![("Content-Type".into(), "application/json".into())], body.into_bytes()));
    }
    if path == "/fetch/range/resources/long-wav.py" {
        if req.method.eq_ignore_ascii_case("OPTIONS") {
            return Some(Response::new(404, vec![("Content-Type".into(), "text/plain".into())], b"Preflight not accepted".to_vec()));
        }
        let range_header = req.header("range").unwrap_or("");
        if let Some(k) = query_param(query, "range-received-key").filter(|k| !k.is_empty()) {
            if !range_header.is_empty() {
                STASH.lock().unwrap_or_else(|e| e.into_inner()).insert(k, "range-header-received".into());
            }
        }
        if let Some(k) = query_param(query, "accept-encoding-key").filter(|k| !k.is_empty()) {
            let ae = req.header("accept-encoding").unwrap_or("").to_string();
            STASH.lock().unwrap_or_else(|e| e.into_inner()).insert(k, ae);
        }
        let origin = req.header("origin").unwrap_or("");
        let mut headers = vec![
            ("Content-Type".into(), "audio/wav".into()),
            ("Accept-Ranges".into(), "bytes".into()),
            ("Cache-Control".into(), "no-cache".into()),
            ("Access-Control-Allow-Origin".into(), origin.to_string()),
        ];
        let total_length: usize = 8000 * 60 * 5;
        let wav_header = create_wav_header(8000, 8, 1, 60 * 5);
        if let Some((s_opt, e_opt)) = parse_py_range(range_header) {
            let start = s_opt.unwrap_or(0);
            let end_val = e_opt.unwrap_or(0);
            let bytes_to_send = if end_val > 0 {
                (end_val + 1).saturating_sub(start)
            } else {
                total_length.saturating_sub(start)
            };
            let range_end = if end_val > 0 { end_val } else { total_length - 1 };
            headers.push(("Content-Range".into(), format!("bytes {start}-{range_end}/{total_length}")));
            let mut body = vec![0u8; bytes_to_send.min(total_length)];
            if start < wav_header.len() {
                let copy_len = (wav_header.len() - start).min(body.len());
                body[..copy_len].copy_from_slice(&wav_header[start..start + copy_len]);
            }
            return Some(Response::new(206, headers, body));
        } else {
            let mut body = vec![0u8; total_length];
            body[..wav_header.len()].copy_from_slice(&wav_header);
            return Some(Response::new(200, headers, body));
        }
    }
    if path == "/fetch/range/resources/partial-script.py" {
        let require_range = query_param(query, "require-range").unwrap_or_default();
        let pretend_offset: usize = query_param(query, "pretend-offset").and_then(|v| v.parse().ok()).unwrap_or(0);
        let range_not_satisfiable = query_param(query, "range-not-satisfiable").unwrap_or_default();
        let ct = query_param(query, "type").unwrap_or_else(|| "text/plain".into());
        let range_header = req.header("range").unwrap_or("");
        if !require_range.is_empty() && range_header.is_empty() {
            return Some(Response::new(412, vec![("Content-Type".into(), "text/plain".into())], b"Range header required".to_vec()));
        }
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde\x00\x00\x00\x0cIDATx\x9cc\xf8\xcf\xc0\x00\x00\x00\x03\x00\x01\x00\x18\xdd\x8d\xb4\x00\x00\x00\x00IEND\xaeB`\x82";
        let to_send = if ct == "image/png" { PNG.to_vec() } else { b"self.scriptExecuted = true;".to_vec() };
        let length = to_send.len();
        let mut headers = vec![
            ("Content-Type".into(), ct),
            ("Accept-Ranges".into(), "bytes".into()),
            ("Cache-Control".into(), "no-cache".into()),
        ];
        if !range_not_satisfiable.is_empty() {
            headers.push(("Content-Range".into(), format!("bytes */{}", pretend_offset + length)));
            return Some(Response::new(416, headers, to_send));
        }
        headers.push((
            "Content-Range".into(),
            format!("bytes {}-{}/{}", pretend_offset, pretend_offset + length - 1, pretend_offset + length),
        ));
        return Some(Response::new(206, headers, to_send));
    }
    if path == "/fetch/range/resources/video-with-aged-proxy-cache.py" {
        let Ok(media) = std::fs::read(root.join("media").join("sine440.mp3")) else { return Some(not_found()) };
        let total_size = media.len();
        let entity_tag = "\"sine440-v1\"";
        let if_modified_since = req.header("if-modified-since");
        let if_none_match = req.header("if-not-match").or_else(|| req.header("if-none-match"));
        let range_match = req.header("range").and_then(parse_py_range);
        let (status, headers, body) = if let Some((s_opt, e_opt)) = range_match {
            let start = s_opt.unwrap_or(0).min(total_size);
            let end_req = e_opt.unwrap_or(total_size);
            let end_excl = (end_req + 1).min(total_size);
            let slice = if start < end_excl { media[start..end_excl].to_vec() } else { Vec::new() };
            let headers = vec![
                ("Content-Range".into(), format!("bytes {start}-{end_req}/{total_size}")),
                ("Accept-Ranges".into(), "bytes".into()),
                ("ETag".into(), entity_tag.into()),
                ("Content-Type".into(), "audio/mp3".into()),
            ];
            (206, headers, slice)
        } else if if_modified_since.is_some() || if_none_match.is_some() {
            (304, vec![("Content-Type".into(), "audio/mp3".into())], Vec::new())
        } else {
            let headers = vec![
                ("Age".into(), "86400".into()),
                ("Expires".into(), "Wed, 21 Oct 2015 07:28:00 GMT".into()),
                ("Last-Modified".into(), "Wed, 21 Oct 2015 07:28:00 GMT".into()),
                ("ETag".into(), entity_tag.into()),
                ("Content-Type".into(), "audio/mp3".into()),
            ];
            (200, headers, media)
        };
        let mut resp = Response::new(status, headers, body);
        resp.suppress_no_store = true;
        return Some(resp);
    }
    if path == "/fetch/range/resources/video-with-range.py" {
        let Ok(media) = std::fs::read(root.join("media").join("sine440.mp3")) else { return Some(not_found()) };
        let total_size = media.len();
        let range_header = req.header("range");
        let range_match = range_header.and_then(|h| {
            let rest = h.strip_prefix("bytes=")?;
            let (s, e) = rest.split_once('-')?;
            if s.bytes().all(|b| b.is_ascii_digit()) && e.bytes().all(|b| b.is_ascii_digit()) {
                Some((s.to_string(), e.to_string()))
            } else {
                None
            }
        });
        let mut start_s = range_match.as_ref().map(|(s, _)| s.clone());
        let mut end_s = range_match.as_ref().map(|(_, e)| e.clone());
        let mut status: u16 = if range_header.is_some() { 206 } else { 200 };
        let mut response_range_overridden = false;
        if let Some(rw_json) = query_param(query, "rewrites") {
            let mut rt = slop_js::Runtime::new();
            if let Ok(arr) = rt.json_parse(&rw_json) {
                let len = rt.get(&arr, "length").ok().and_then(|v| v.as_number()).unwrap_or(0.0) as usize;
                for i in 0..len {
                    let Ok(item) = rt.get(&arr, &i.to_string()) else { continue };
                    let Ok(req_arr) = rt.get(&item, "request") else { continue };
                    let req_start = rt.get(&req_arr, "0").ok().and_then(|v| v.as_string()).unwrap_or_default();
                    let req_end = rt.get(&req_arr, "1").ok().and_then(|v| v.as_string()).unwrap_or_default();
                    if start_s.as_deref() == Some(req_start.as_str()) || req_start == "*" {
                        if end_s.as_deref() == Some(req_end.as_str()) || req_end == "*" {
                            if let Ok(resp_arr) = rt.get(&item, "response") {
                                if let (Some(rs), Some(re)) = (
                                    rt.get(&resp_arr, "0").ok().and_then(|v| v.as_number()),
                                    rt.get(&resp_arr, "1").ok().and_then(|v| v.as_number()),
                                ) {
                                    start_s = Some((rs as usize).to_string());
                                    end_s = Some((re as usize).to_string());
                                    response_range_overridden = true;
                                }
                            }
                            if let Ok(st) = rt.get(&item, "status") {
                                if let Some(n) = st.as_number() {
                                    status = n as u16;
                                }
                            }
                        }
                    }
                }
            }
        }
        if status == 200 && !response_range_overridden {
            start_s = None;
            end_s = None;
        }
        let start = start_s.as_deref().and_then(|s| s.parse::<usize>().ok()).unwrap_or(0).min(total_size);
        let end = end_s.as_deref().and_then(|s| s.parse::<usize>().ok()).unwrap_or(total_size).min(total_size);
        let mut headers = Vec::new();
        if status == 206 {
            headers.push(("Content-Range".into(), format!("bytes {start}-{}/{total_size}", end.saturating_sub(1))));
            headers.push(("Accept-Ranges".into(), "bytes".into()));
        }
        headers.push(("Content-Type".into(), "audio/mp3".into()));
        headers.push(("Cache-Control".into(), "no-cache".into()));
        let slice = if start < end { media[start..end].to_vec() } else { Vec::new() };
        return Some(Response::new(status, headers, slice));
    }
    if path.ends_with("/contenttype_setter.py") {
        let mut ty: Option<String> = None;
        let mut sub: Option<String> = None;
        let mut remove_ct = false;
        let mut mime_head: Option<String> = None;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "type" => ty = Some(percent_decode(v)),
                    "subtype" => sub = Some(percent_decode(v)),
                    "removeContentType" => remove_ct = !v.is_empty(),
                    "mime" => mime_head = Some(percent_decode(v)),
                    _ => {}
                }
            }
        }
        let mut headers = Vec::new();
        if !remove_ct {
            if let (Some(t), Some(s)) = (ty, sub) {
                headers.push(("Content-Type".into(), format!("{t}/{s}")));
            } else {
                headers.push(("Content-Type".into(), "text/html".into()));
            }
        }
        let mut body = String::from("<head>");
        if let Some(m) = mime_head {
            body.push_str(&format!("<meta http-equiv=\"Content-Type\" content=\"{m}; charset=utf-8\"/>"));
        }
        body.push_str("</head>");
        return Some(Response::new(200, headers, body.into_bytes()));
    }
    if path.ends_with("/encoding.py") {
        let mut label = String::new();
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "label" {
                    label = percent_decode(v);
                }
            }
        }
        let escaped = label
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let body = format!("<!doctype html><meta charset=\"{escaped}\">");
        return Some(Response::new(
            200,
            vec![("Content-Type".into(), "text/html".into())],
            body.into_bytes(),
        ));
    }
    None
}

/// wptserve's pipes, from `?pipe=a(x,y)|b`: `header(name,value[,True])`,
/// `headers(name,value[,True])`, `status(code)`, `sub`, `slice(start[,end])`,
/// `gzip`, and `trickle(spec)`.
fn apply_pipes(mut response: Response, query: &str, sub_ctx: &SubContext<'_>) -> Response {
    let Some(spec) = query.split('&').find_map(|pair| pair.strip_prefix("pipe=")) else { return response };
    let spec = percent_decode(&spec.replace('+', " "));
    for (name, args) in parse_pipes(&spec) {
        match name.as_str() {
            "header" | "headers" if args.len() >= 2 => {
                let is_single = args.len() == 2
                    || (args.len() == 3
                        && (args[2].eq_ignore_ascii_case("true") || args[2].eq_ignore_ascii_case("false")));
                if is_single {
                    let append = args.get(2).is_some_and(|a| a.eq_ignore_ascii_case("true"));
                    if !append {
                        response.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&args[0]));
                    }
                    response.headers.push((args[0].clone(), args[1].clone()));
                } else {
                    let mut seen_in_pipe: Vec<String> = Vec::new();
                    for pair in args.chunks_exact(2) {
                        if !seen_in_pipe.iter().any(|s| s.eq_ignore_ascii_case(&pair[0])) {
                            response.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&pair[0]));
                            seen_in_pipe.push(pair[0].clone());
                        }
                        response.headers.push((pair[0].clone(), pair[1].clone()));
                    }
                }
            }
            "status" => {
                if let Some(code) = args.first().and_then(|c| c.parse().ok()) {
                    response.status = code;
                }
            }
            "sub" => {
                let clean_query = query.split('&').filter(|p| !p.starts_with("pipe=")).collect::<Vec<_>>().join("&");
                let ctx = SubContext {
                    query: &clean_query,
                    ..*sub_ctx
                };
                response.body = substitute_full(&String::from_utf8_lossy(&response.body), &ctx).into_bytes();
            }
            "slice" => {
                let len = response.body.len() as i64;
                let at = |a: Option<&String>, default: i64| -> usize {
                    let v = a.filter(|v| !v.is_empty() && *v != "null").and_then(|v| v.parse::<i64>().ok()).unwrap_or(default);
                    (if v < 0 { len + v } else { v }).clamp(0, len) as usize
                };
                let (start, end) = (at(args.first(), 0), at(args.get(1), len));
                response.body = if start < end { response.body[start..end].to_vec() } else { Vec::new() };
            }
            "gzip" => {
                response.body = slop_deflate::gzip_compress(&response.body, 6);
                response.headers.retain(|(n, _)| !n.eq_ignore_ascii_case("content-encoding"));
                response.headers.push(("Content-Encoding".into(), "gzip".into()));
            }
            "trickle" => {
                if let Some(spec) = args.first() {
                    response.trickle.extend(parse_trickle(spec));
                }
            }
            _ => {}
        }
    }
    response
}

fn parse_trickle(spec: &str) -> Vec<TrickleOp> {
    let mut ops = Vec::new();
    for part in spec.split(':') {
        let part = part.trim();
        if let Some(secs) = part.strip_prefix('d').or_else(|| part.strip_prefix('D')) {
            if let Ok(s) = secs.parse::<f64>() {
                if s.is_finite() && s > 0.0 {
                    ops.push(TrickleOp::Delay(Duration::from_secs_f64(s.min(5.0))));
                }
            }
        } else if let Some(rep) = part.strip_prefix('r').or_else(|| part.strip_prefix('R')) {
            if let Ok(n) = rep.parse::<usize>() {
                if n > 0 {
                    ops.push(TrickleOp::Repeat(n));
                }
            }
        } else if let Ok(n) = part.parse::<usize>() {
            if n > 0 {
                ops.push(TrickleOp::Bytes(n));
            }
        }
    }
    ops
}

/// `a(x,y)|b` as `[(a, [x, y]), (b, [])]`; `\` escapes the next character.
fn parse_pipes(spec: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut chars = spec.chars().peekable();
    loop {
        let mut name = String::new();
        while let Some(&c) = chars.peek() {
            if c == '(' || c == '|' {
                break;
            }
            name.push(c);
            chars.next();
        }
        let mut args = Vec::new();
        if chars.peek() == Some(&'(') {
            chars.next();
            let mut arg = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        if let Some(n) = chars.next() {
                            arg.push(n);
                        }
                    }
                    ',' => args.push(std::mem::take(&mut arg).trim().to_string()),
                    ')' => break,
                    _ => arg.push(c),
                }
            }
            args.push(arg.trim().to_string());
            if args.len() == 1 && args[0].is_empty() {
                args.clear();
            }
        }
        let name = name.trim().to_string();
        if !name.is_empty() {
            out.push((name, args));
        }
        match chars.next() {
            Some('|') => continue,
            _ => break,
        }
    }
    out
}

#[derive(Clone, Copy)]
pub struct SubContext<'a> {
    pub host: &'a str,
    pub req_host: &'a str,
    pub port: u16,
    pub port2: u16,
    pub tls_port: u16,
    pub req_port: u16,
    pub is_tls: bool,
    pub path: &'a str,
    pub query: &'a str,
    pub headers: &'a [(String, String)],
}

fn sub_domain(base: &str, sub: &str) -> String {
    if sub.is_empty() {
        return base.to_string();
    }
    if base == "127.0.0.1" {
        return base.to_string();
    }
    if sub.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.') {
        format!("{sub}.{base}")
    } else {
        base.to_string()
    }
}

fn alt_host(base: &str) -> String {
    if base == "127.0.0.1" {
        "localhost".to_string()
    } else {
        "127.0.0.1".to_string()
    }
}

fn generate_uuid() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let seq = UUID_COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let hi = ((nanos as u64) ^ (std::process::id() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .wrapping_add((seq as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9));
    let lo = ((nanos >> 64) as u64)
        .wrapping_mul(0x94d0_49bb_1331_11eb)
        ^ (seq as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    let b = ((hi as u128) << 64) | (lo as u128);
    let p1 = ((b >> 96) & 0xffff_ffff) as u32;
    let p2 = ((b >> 80) & 0xffff) as u16;
    let p3 = ((((b >> 64) & 0x0fff) as u16) | 0x4000);
    let p4 = ((((b >> 48) & 0x3fff) as u16) | 0x8000);
    let p5 = (b & 0xffff_ffff_ffff) as u64;
    format!("{p1:08x}-{p2:04x}-{p3:04x}-{p4:04x}-{p5:012x}")
}

/// The simple wptserve `{{...}}` substitutions for `.sub.` files: hosts,
/// ports, the request's location, headers and query parameters.
pub fn substitute(text: &str, port: u16, path: &str, query: &str) -> String {
    let ctx = SubContext {
        host: "127.0.0.1",
        req_host: "127.0.0.1",
        port,
        port2: port,
        tls_port: port,
        req_port: port,
        is_tls: false,
        path,
        query,
        headers: &[],
    };
    substitute_full(text, &ctx)
}

/// Full wptserve `{{...}}` substitution with dual ports, multi-origin hosts,
/// and request header access.
pub fn substitute_full(text: &str, ctx: &SubContext<'_>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find("}}") else {
            rest = &rest[start..];
            break;
        };
        let expr = rest[start + 2..start + end].trim();
        rest = &rest[start + end + 2..];
        let value = match expr {
            "host" | "domains[]" | "hosts[][]" => ctx.host.to_string(),
            e if e.starts_with("ports[") => {
                // e.g. ports[http][0], ports[http][1], ports[https][0], ports[ws][0], ports[wss][0]
                let is_tls = e.starts_with("ports[wss]")
                    || e.starts_with("ports[https]")
                    || e.starts_with("ports[h2]");
                if is_tls {
                    ctx.tls_port.to_string()
                } else if e.ends_with("[1]") {
                    ctx.port2.to_string()
                } else {
                    ctx.port.to_string()
                }
            }
            e if e.starts_with("domains[") && e.ends_with(']') => {
                let sub = &e["domains[".len()..e.len() - 1];
                sub_domain(ctx.host, sub)
            }
            e if e.starts_with("hosts[") && e.ends_with(']') => {
                let inner = &e["hosts[".len()..e.len() - 1];
                if let Some((group, sub)) = inner.split_once("][") {
                    if group == "alt" {
                        alt_host(ctx.host)
                    } else {
                        sub_domain(ctx.host, sub)
                    }
                } else {
                    ctx.host.to_string()
                }
            }
            "location[host]" => format!("{}:{}", ctx.req_host, ctx.req_port),
            "location[hostname]" => ctx.req_host.to_string(),
            "location[port]" => ctx.req_port.to_string(),
            "location[scheme]" => if ctx.is_tls { "https" } else { "http" }.to_string(),
            "location[path]" | "location[pathname]" => ctx.path.to_string(),
            "location[query]" => if ctx.query.is_empty() { String::new() } else { format!("?{}", ctx.query) },
            "location[server]" => format!("{}://{}:{}", if ctx.is_tls { "https" } else { "http" }, ctx.req_host, ctx.req_port),
            e if e.starts_with("GET[") && e.ends_with(']') => {
                let name = &e["GET[".len()..e.len() - 1];
                ctx.query
                    .split('&')
                    .filter_map(|kv| kv.split_once('='))
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| percent_decode(v))
                    .unwrap_or_default()
            }
            e if e.starts_with("headers[") && e.ends_with(']') => {
                let name = e["headers[".len()..e.len() - 1].trim().trim_matches('"').trim_matches('\'');
                ctx.headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            }
            "uuid()" => generate_uuid(),
            _ => String::new(),
        };
        out.push_str(&value);
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    #[test]
    fn mime_types() {
        assert_eq!(mime_type("/a/b.html"), "text/html");
        assert_eq!(mime_type("/a/b.XHT"), "application/xhtml+xml");
        assert_eq!(mime_type("/a/b.svg"), "image/svg+xml");
        assert_eq!(mime_type("/resources/testharness.js"), "text/javascript");
    }

    #[test]
    fn substitutions() {
        let s = substitute("http://{{host}}:{{ports[http][0]}}/x?{{GET[a]}}{{unknown}}", 8000, "/p.sub.html", "a=1%202&b=3");
        assert_eq!(s, "http://127.0.0.1:8000/x?1 2");
    }

    #[test]
    fn serves_files_wrappers_and_our_reporter() {
        let dir = std::env::temp_dir().join(format!("slop-wpt-server-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/t.any.js"), "// META: title=T\ntest(() => {});\n").unwrap();
        std::fs::write(dir.join("d/page.html"), "<p>hi").unwrap();
        std::fs::write(dir.join("d/page.html.headers"), "X-Test: yes\nContent-Type: text/plain\n").unwrap();
        let r = respond(&dir, "/d/t.any.html?x", 1);
        assert_eq!(r.status, 200);
        assert!(String::from_utf8_lossy(&r.body).contains("<script src=\"/d/t.any.js\"></script>"));
        let r = respond(&dir, "/d/page.html", 1);
        assert_eq!(r.body, b"<p>hi");
        assert!(r.headers.contains(&("X-Test".into(), "yes".into())));
        assert!(r.headers.contains(&("Content-Type".into(), "text/plain".into())));
        assert_eq!(respond(&dir, "/d/missing.html", 1).status, 404);
        assert_eq!(respond(&dir, "/d/../../etc/passwd", 1).status, 403);
        assert_eq!(respond(&dir, "/resources/testharnessreport.js", 1).body, TESTHARNESSREPORT.as_bytes());
        std::fs::create_dir_all(dir.join("resources/webidl2/lib")).unwrap();
        std::fs::write(dir.join("resources/webidl2/lib/webidl2.js"), b"self.WebIDL2 = {};").unwrap();
        let r_idl = respond(&dir, "/resources/WebIDLParser.js", 1);
        assert_eq!(r_idl.status, 200);
        assert_eq!(r_idl.body, b"self.WebIDL2 = {};");
        // Pipes.
        let r = respond(&dir, "/d/page.html?pipe=header(Content-Type,text/wasm)|status(404)", 1);
        assert_eq!(r.status, 404);
        assert!(r.headers.contains(&("Content-Type".into(), "text/wasm".into())));
        assert_eq!(r.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("content-type")).count(), 1);
        let r = respond(&dir, "/d/page.html?pipe=header(X-A,1,True)|header(X-A,2,True)|slice(1,-1)", 1);
        assert_eq!(r.headers.iter().filter(|(n, _)| n == "X-A").count(), 2);
        assert_eq!(r.body, b"p>h");
        let r = respond(&dir, "/d/page.html?pipe=header(X-B,a\\,b)", 1);
        assert!(r.headers.contains(&("X-B".into(), "a,b".into())));
        std::fs::write(dir.join("d/s.html"), "{{GET[a]}}").unwrap();
        assert_eq!(respond(&dir, "/d/s.html?a=7&pipe=sub", 1).body, b"7");
        assert_eq!(slop_deflate::gunzip(&respond(&dir, "/d/page.html?pipe=gzip", 1).body).unwrap(), b"<p>hi");
        // HTTP Range 206 & 416 on static files.
        let req_range = RequestInfo {
            method: "GET",
            target: "/d/page.html",
            headers: &[("Range".into(), "bytes=1-3".into())],
            body: &[],
        };
        let r = respond_request(&dir, &req_range, 1);
        assert_eq!(r.status, 206);
        assert_eq!(r.body, b"p>h");
        assert!(r.headers.contains(&("Content-Range".into(), "bytes 1-3/5".into())));
        let req_bad_range = RequestInfo {
            method: "GET",
            target: "/d/page.html",
            headers: &[("Range".into(), "bytes=10-20".into())],
            body: &[],
        };
        let r = respond_request(&dir, &req_bad_range, 1);
        assert_eq!(r.status, 416);
        assert!(r.headers.contains(&("Content-Range".into(), "bytes */5".into())));
        // echo-content.py
        let req_echo = RequestInfo {
            method: "POST",
            target: "/fetch/api/resources/echo-content.py",
            headers: &[("Content-Type".into(), "text/plain".into())],
            body: b"hello body",
        };
        let r = respond_request(&dir, &req_echo, 1);
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello body");
        // serve-with-content-type.py
        let r = respond(&dir, "/d/serve-with-content-type.py?fn=page.html&ct=text/json", 1);
        assert_eq!(r.status, 200);
        assert!(r.headers.contains(&("Content-Type".into(), "text/json".into())));
        assert_eq!(r.body, b"<p>hi");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dual_port_and_multi_origin_substitute() {
        let hdrs = vec![("X-Custom".to_string(), "magic-val".to_string())];
        let ctx = SubContext {
            host: "localhost",
            req_host: "www1.localhost",
            port: 8000,
            port2: 8001,
            tls_port: 8443,
            req_port: 8001,
            is_tls: false,
            path: "/t.sub.html",
            query: "k=v",
            headers: &hdrs,
        };
        let out = substitute_full(
            "{{host}}|{{domains[www]}}|{{domains[www2]}}|{{hosts[alt][]}}|{{ports[http][0]}}|{{ports[http][1]}}|{{ports[wss][0]}}|{{ports[https][0]}}|{{headers[x-custom]}}|{{location[host]}}",
            &ctx,
        );
        assert_eq!(
            out,
            "localhost|www.localhost|www2.localhost|127.0.0.1|8000|8001|8443|8443|magic-val|www1.localhost:8001"
        );
        // .sub.headers sidecar file
        let dir = std::env::temp_dir().join(format!("slop-wpt-subhdr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "ok").unwrap();
        std::fs::write(dir.join("a.txt.sub.headers"), "X-Origin: http://{{host}}:{{ports[http][1]}}\nX-Echo: {{headers[X-In]}}\n").unwrap();
        let req = RequestInfo {
            method: "GET",
            target: "/a.txt",
            headers: &[("X-In".into(), "abc".into())],
            body: &[],
        };
        let r = respond_with_state(&dir, &req, "localhost", 8000, 8001, 8443, 8000, false, None);
        assert!(r.headers.contains(&("X-Origin".into(), "http://localhost:8001".into())));
        assert!(r.headers.contains(&("X-Echo".into(), "abc".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn http_roundtrip(port: u16, raw_req: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(raw_req).unwrap();
        s.flush().unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n").expect("valid HTTP response");
        let head = String::from_utf8_lossy(&buf[..split]);
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap();
        let status: u16 = status_line.split_ascii_whitespace().nth(1).unwrap().parse().unwrap();
        let mut headers = Vec::new();
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        (status, headers, buf[split + 4..].to_vec())
    }

    #[test]
    fn py_handler_execution_stash_and_pipes() {
        let dir = std::env::temp_dir().join(format!("slop-wpt-py-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("echo.py"),
            "def main(request, response):\n\
             \tq = request.GET.first(b'q', b'')\n\
             \tresponse.status = 202\n\
             \tresponse.headers.set(b'X-Query', q)\n\
             \tresponse.headers.set(b'Content-Type', b'application/octet-stream')\n\
             \treturn b'BODY:' + request.body\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("stash.py"),
            "def main(request, response):\n\
             \tkey = request.GET.first(b'key')\n\
             \tif b'val' in request.GET:\n\
             \t\trequest.server.stash.put(key, request.GET.first(b'val'))\n\
             \t\treturn b'stored'\n\
             \tv = request.server.stash.take(key)\n\
             \treturn v if v is not None else b'empty'\n",
        )
        .unwrap();

        let server = start(&dir, 0).unwrap();
        assert_ne!(server.port, server.port2);

        // 1. POST to .py handler with query param and binary body.
        let body = b"\x00hello\xff";
        let mut req = format!(
            "POST /echo.py?q=testval HTTP/1.1\r\nHost: localhost:{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            server.port,
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(body);
        let (status, headers, resp_body) = http_roundtrip(server.port, &req);
        assert_eq!(status, 202);
        assert!(headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("x-query") && v == "testval"));
        assert_eq!(resp_body, b"BODY:\x00hello\xff");

        // 2. Stash put on port1, take on port2, then second take returns empty.
        let put_req = format!(
            "GET /stash.py?key=11111111-1111-4111-8111-111111111111&val=secret42 HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n",
            server.port
        );
        let (st, _, b) = http_roundtrip(server.port, put_req.as_bytes());
        assert_eq!(st, 200);
        assert_eq!(b, b"stored");

        let take_req = format!(
            "GET /stash.py?key=11111111-1111-4111-8111-111111111111 HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n",
            server.port2
        );
        let (st, _, b) = http_roundtrip(server.port2, take_req.as_bytes());
        assert_eq!(st, 200);
        assert_eq!(b, b"secret42");

        let (st, _, b) = http_roundtrip(server.port, take_req.as_bytes());
        assert_eq!(st, 200);
        assert_eq!(b, b"empty");

        // 3. ?pipe= on .py handler response.
        let pipe_req = format!(
            "POST /echo.py?q=p&pipe=status(201)|headers(X-Piped,yes)|slice(0,5) HTTP/1.1\r\nHost: localhost:{}\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDATA",
            server.port
        );
        let (st, headers, b) = http_roundtrip(server.port, pipe_req.as_bytes());
        assert_eq!(st, 201);
        assert!(headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("x-piped") && v == "yes"));
        assert_eq!(b, b"BODY:");

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn py_worker_concurrent_execution_multi_set_cookie_and_server_config() {
        let dir = std::env::temp_dir().join(format!("slop-wpt-py-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("slow.py"),
            "import time\n\
             def main(request, response):\n\
             \tdelay = float(request.GET.first(b'ms', b'150')) / 1000.0\n\
             \ttime.sleep(delay)\n\
             \tid_val = request.GET.first(b'id', b'0')\n\
             \treturn b'done:' + id_val\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("cookies.py"),
            "def main(request, response):\n\
             \tresponse.set_cookie(b'a', b'1', path='/')\n\
             \tresponse.set_cookie(b'b', b'2', path='/')\n\
             \tresponse.headers.append(b'Set-Cookie', b'c=3; Path=/')\n\
             \treturn b'ok'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("cfg.py"),
            "import json\n\
             def main(request, response):\n\
             \tc = request.server.config\n\
             \tout = {\n\
             \t\t'host': c['browser_host'],\n\
             \t\t'host_attr': c.browser_host,\n\
             \t\t'http_ports': c['ports']['http'],\n\
             \t\t'www': c['domains']['www'],\n\
             \t\t'alt': c['alternate_hosts']['alt'],\n\
             \t\t'has_sub': 'www2' in c['subdomains'],\n\
             \t}\n\
             \treturn json.dumps(out)\n",
        )
        .unwrap();

        let server = start(&dir, 0).unwrap();
        let port = server.port;
        let port2 = server.port2;

        // Warm up the Python worker process first so spawn time doesn't skew concurrency timing.
        let warm = format!("GET /cookies.py HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
        let (st, hdrs, body) = http_roundtrip(port, warm.as_bytes());
        assert_eq!(st, 200);
        assert_eq!(body, b"ok");
        let set_cookies: Vec<&str> = hdrs
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(set_cookies.len(), 3, "multiple Set-Cookie headers must remain separate: {set_cookies:?}");
        assert!(set_cookies.iter().any(|v| v.starts_with("a=1")));
        assert!(set_cookies.iter().any(|v| v.starts_with("b=2")));
        assert!(set_cookies.iter().any(|v| v.starts_with("c=3")));

        // Verify ServerEnv.config populates ports, browser_host, domains, subdomains, alternate_hosts.
        let cfg_req = format!("GET /cfg.py HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
        let (st, _, cfg_body) = http_roundtrip(port, cfg_req.as_bytes());
        assert_eq!(st, 200);
        let cfg_str = String::from_utf8_lossy(&cfg_body);
        assert!(cfg_str.contains("\"host\": \"localhost\""), "cfg={cfg_str}");
        assert!(cfg_str.contains("\"host_attr\": \"localhost\""), "cfg={cfg_str}");
        assert!(cfg_str.contains(&format!("[{port}, {port2}]")), "cfg={cfg_str}");
        assert!(cfg_str.contains("\"www\": \"www.localhost\""), "cfg={cfg_str}");
        assert!(cfg_str.contains("\"alt\": \"127.0.0.1\""), "cfg={cfg_str}");
        assert!(cfg_str.contains("\"has_sub\": true"), "cfg={cfg_str}");

        // Verify 4 concurrent slow .py requests overlap in parallel instead of serializing.
        let started = std::time::Instant::now();
        let handles: Vec<_> = (0..4)
            .map(|i| {
                std::thread::spawn(move || {
                    let req = format!(
                        "GET /slow.py?ms=200&id={i} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
                    );
                    let (st, _, body) = http_roundtrip(port, req.as_bytes());
                    (i, st, body)
                })
            })
            .collect();
        for h in handles {
            let (i, st, body) = h.join().unwrap();
            assert_eq!(st, 200);
            assert_eq!(body, format!("done:{i}").into_bytes());
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(650),
            "4x200ms concurrent .py requests should overlap (<650ms), took {elapsed:?}"
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
