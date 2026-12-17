//! Chrome DevTools Protocol (CDP) HTTP discovery & RFC 6455 WebSocket server.
//!
//! Started when `--remote-debugging-port [N]` (default 9222) or
//! `SLOP_REMOTE_DEBUGGING_PORT` is given. Listens on `127.0.0.1` only and
//! verifies a loopback `Host` header to defend against DNS rebinding.
//!
//! HTTP endpoints:
//! - `GET /json/version`
//! - `GET /json` and `GET /json/list`
//! - `GET /json/protocol`
//!
//! WebSocket endpoints:
//! - `/devtools/browser`
//! - `/devtools/page/<tab-id>`
//!
//! Supported CDP domains: `Browser`, `Target`, `Page`, `Runtime`, `DOM`, `CSS`,
//! `Network`, `Debugger`, `Console`, `Log`.

use crate::devtools_inspect::{JsonVal, json_str, parse_json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use winit::event_loop::EventLoopProxy;

pub const DEFAULT_PORT: u16 = 9222;
const WINDOW_TIMEOUT: Duration = Duration::from_secs(10);

pub struct CdpInfo {
    pub port: u16,
    pub port_file: PathBuf,
}

/// Request delivered from a CDP HTTP/WebSocket thread to the window thread.
pub struct CdpRequest {
    pub method: String,
    pub params: JsonVal,
    pub reply: mpsc::Sender<Result<String, (i32, String)>>,
}

/// Extract `--remote-debugging-port [N]` / `--remote-debugging-port=N` from CLI args
/// or read `SLOP_REMOTE_DEBUGGING_PORT`.
pub fn take_port_flag(args: Vec<String>) -> (Option<u16>, Vec<String>) {
    let mut port = std::env::var("SLOP_REMOTE_DEBUGGING_PORT")
        .ok()
        .filter(|v| !v.is_empty() && v != "0")
        .map(|v| v.parse::<u16>().unwrap_or(DEFAULT_PORT));
    let mut rest = Vec::with_capacity(args.len());
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        if a == "--remote-debugging-port" {
            let n = it
                .peek()
                .and_then(|s| s.parse::<u16>().ok())
                .map(|n| {
                    it.next();
                    n
                });
            port = Some(n.unwrap_or(DEFAULT_PORT));
        } else if let Some(n) = a.strip_prefix("--remote-debugging-port=") {
            port = Some(n.parse::<u16>().unwrap_or(DEFAULT_PORT));
        } else {
            rest.push(a);
        }
    }
    (port, rest)
}

pub fn start(port: u16, proxy: EventLoopProxy<crate::UserEvent>) -> std::io::Result<CdpInfo> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let port = listener.local_addr()?.port();
    let port_file = crate::profile::directory()
        .unwrap_or_else(std::env::temp_dir)
        .join("DevToolsActivePort");
    if let Some(parent) = port_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&port_file, format!("{port}\n/devtools/browser\n"));

    std::thread::Builder::new()
        .name("cdp-server".into())
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { continue };
                let proxy = proxy.clone();
                let _ = std::thread::Builder::new().name("cdp-conn".into()).spawn(move || {
                    let _ = handle_conn(stream, port, proxy);
                });
            }
        })?;
    Ok(CdpInfo { port, port_file })
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    let name = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        h.split(':').next().unwrap_or("")
    };
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "::1"
}

fn ask_window(
    proxy: &EventLoopProxy<crate::UserEvent>,
    method: String,
    params: JsonVal,
) -> Result<String, (i32, String)> {
    let (tx, rx) = mpsc::channel();
    let req = CdpRequest { method, params, reply: tx };
    if proxy.send_event(crate::UserEvent::Cdp(req)).is_err() {
        return Err((-32000, "window closed".into()));
    }
    rx.recv_timeout(WINDOW_TIMEOUT)
        .unwrap_or_else(|_| Err((-32000, "timed out waiting for window".into())))
}

fn handle_conn(mut stream: TcpStream, port: u16, proxy: EventLoopProxy<crate::UserEvent>) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");
    let path_only = path.split('?').next().unwrap_or("/");

    let mut host = String::new();
    let mut upgrade = String::new();
    let mut ws_key = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("host") {
                host = v.to_string();
            } else if k.eq_ignore_ascii_case("upgrade") {
                upgrade = v.to_string();
            } else if k.eq_ignore_ascii_case("sec-websocket-key") {
                ws_key = v.to_string();
            }
        }
    }

    if !host.is_empty() && !is_loopback_host(&host) {
        return http_reply(&mut stream, "403 Forbidden", "text/plain", b"loopback Host required\n");
    }

    if upgrade.eq_ignore_ascii_case("websocket") && !ws_key.is_empty() {
        let accept = ws_accept_key(&ws_key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(resp.as_bytes())?;
        stream.flush()?;
        let _ = stream.set_read_timeout(None);
        return serve_websocket(reader, stream, proxy);
    }

    if method != "GET" {
        return http_reply(&mut stream, "405 Method Not Allowed", "text/plain", b"GET or WebSocket required\n");
    }

    match path_only {
        "/json/version" => {
            let ua = slop_net::default_user_agent();
            let body = format!(
                "{{\"Browser\":\"SlopBrowse/0.1\",\"Protocol-Version\":\"1.3\",\"User-Agent\":{},\"V8-Version\":\"slop_js\",\"webSocketDebuggerUrl\":\"ws://127.0.0.1:{port}/devtools/browser\"}}",
                json_str(&ua),
            );
            http_reply(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes())
        }
        "/json" | "/json/list" => {
            let body = match ask_window(&proxy, "__targets".into(), JsonVal::Num(port as f64)) {
                Ok(json) => json,
                Err(_) => "[]".into(),
            };
            http_reply(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes())
        }
        "/json/protocol" => {
            let body = r#"{"version":{"major":"1","minor":"3"},"domains":[{"domain":"Browser"},{"domain":"Target"},{"domain":"Page"},{"domain":"Runtime"},{"domain":"DOM"},{"domain":"CSS"},{"domain":"Network"},{"domain":"Debugger"}]}"#;
            http_reply(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes())
        }
        _ => http_reply(&mut stream, "404 Not Found", "text/plain", b"not found\n"),
    }
}

fn http_reply(stream: &mut TcpStream, status: &str, ct: &str, body: &[u8]) -> std::io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

// ---------------------------------------------------------------------
// RFC 6455 WebSocket handshake & framing

pub fn ws_accept_key(client_key: &str) -> String {
    let digest = slop_net::sha::sha1(format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", client_key.trim()).as_bytes());
    encode_base64(&digest)
}

pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 0x3F) as usize] as char } else { '=' });
    }
    out
}

fn read_ws_frame(reader: &mut impl Read) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 2];
    if let Err(e) = reader.read_exact(&mut hdr) {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            return Ok(None);
        }
        return Err(e);
    }
    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    let mut len = (hdr[1] & 0x7F) as u64;
    if len == 126 {
        let mut ext = [0u8; 2];
        reader.read_exact(&mut ext)?;
        len = u16::from_be_bytes(ext) as u64;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext)?;
        len = u64::from_be_bytes(ext);
    }
    if len > 16 << 20 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "ws frame too large"));
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        reader.read_exact(&mut m)?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len as usize];
    reader.read_exact(&mut payload)?;
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i & 3];
        }
    }
    Ok(Some((opcode, payload)))
}

fn write_ws_frame(writer: &mut impl Write, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut hdr = Vec::with_capacity(10);
    hdr.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len < 126 {
        hdr.push(len as u8);
    } else if len <= u16::MAX as usize {
        hdr.push(126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    writer.write_all(&hdr)?;
    writer.write_all(payload)?;
    writer.flush()
}

fn serve_websocket(
    mut reader: BufReader<TcpStream>,
    mut writer: TcpStream,
    proxy: EventLoopProxy<crate::UserEvent>,
) -> std::io::Result<()> {
    while let Some((opcode, payload)) = read_ws_frame(&mut reader)? {
        match opcode {
            0x8 => {
                // Close
                let _ = write_ws_frame(&mut writer, 0x8, &[]);
                break;
            }
            0x9 => {
                // Ping -> Pong
                write_ws_frame(&mut writer, 0xA, &payload)?;
            }
            0xA => {} // Pong
            0x1 => {
                // Text JSON-RPC message
                let text = String::from_utf8_lossy(&payload);
                let resp = handle_cdp_message(&text, &proxy);
                write_ws_frame(&mut writer, 0x1, resp.as_bytes())?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn handle_cdp_message(text: &str, proxy: &EventLoopProxy<crate::UserEvent>) -> String {
    let Some(msg) = parse_json(text) else {
        return r#"{"id":0,"error":{"code":-32700,"message":"Parse error"}}"#.into();
    };
    let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    let Some(method) = msg.get("method").and_then(|v| v.as_str()) else {
        return format!("{{\"id\":{id},\"error\":{{\"code\":-32600,\"message\":\"missing method\"}}}}");
    };
    let params = msg.get("params").cloned().unwrap_or(JsonVal::Obj(Vec::new()));

    // Fast path for stateless/metadata commands
    if method == "Browser.getVersion" {
        let ua = slop_net::default_user_agent();
        return format!(
            "{{\"id\":{id},\"result\":{{\"protocolVersion\":\"1.3\",\"product\":\"SlopBrowse/0.1\",\"revision\":\"dev\",\"userAgent\":{},\"jsVersion\":\"slop_js\"}}}}",
            json_str(&ua),
        );
    }

    match ask_window(proxy, method.to_string(), params) {
        Ok(result_json) => format!("{{\"id\":{id},\"result\":{result_json}}}"),
        Err((code, message)) => format!(
            "{{\"id\":{id},\"error\":{{\"code\":{code},\"message\":{}}}}}",
            json_str(&message),
        ),
    }
}

// ---------------------------------------------------------------------
// Window-thread CDP command dispatcher (in-process & out-of-process)

impl crate::App {
    pub(crate) fn answer_cdp(&mut self, req: CdpRequest) {
        let method = req.method.as_str();
        let params = req.params;
        let reply = req.reply;

        let ok = |json: String| {
            let _ = reply.send(Ok(json));
        };
        let err = |code: i32, msg: &str| {
            let _ = reply.send(Err((code, msg.to_string())));
        };

        match method {
            "__targets" => {
                let port = params.as_u64().unwrap_or(DEFAULT_PORT as u64);
                let mut out = String::from("[");
                for i in 0..self.tabs.len() {
                    if i > 0 {
                        out.push(',');
                    }
                    let title = self.tab_title(i);
                    let url = self.tab_url(i).map(|u| u.to_string()).unwrap_or_else(|| "about:blank".into());
                    let tid = format!("tab-{}", i + 1);
                    let ws = format!("ws://127.0.0.1:{port}/devtools/page/{tid}");
                    out.push_str(&format!(
                        "{{\"id\":{},\"type\":\"page\",\"title\":{},\"url\":{},\"webSocketDebuggerUrl\":{}}}",
                        json_str(&tid),
                        json_str(&title),
                        json_str(&url),
                        json_str(&ws),
                    ));
                }
                out.push(']');
                ok(out);
            }
            "Target.getTargets" => {
                let mut out = String::from("{\"targetInfos\":[");
                for i in 0..self.tabs.len() {
                    if i > 0 {
                        out.push(',');
                    }
                    let title = self.tab_title(i);
                    let url = self.tab_url(i).map(|u| u.to_string()).unwrap_or_else(|| "about:blank".into());
                    out.push_str(&format!(
                        "{{\"targetId\":\"tab-{}\",\"type\":\"page\",\"title\":{},\"url\":{},\"attached\":false}}",
                        i + 1,
                        json_str(&title),
                        json_str(&url),
                    ));
                }
                out.push_str("]}");
                ok(out);
            }
            "Target.createTarget" => {
                let url = params.get("url").and_then(|v| v.as_str()).and_then(|u| slop_url::Url::parse(u).ok());
                self.open_tab(url, true);
                ok(format!("{{\"targetId\":\"tab-{}\"}}", self.active + 1));
            }
            "Target.activateTarget" => {
                if let Some(tid) = params.get("targetId").and_then(|v| v.as_str()) {
                    if let Some(n) = tid.strip_prefix("tab-").and_then(|s| s.parse::<usize>().ok()) {
                        if n >= 1 && n <= self.tabs.len() {
                            self.switch_to(n - 1);
                        }
                    }
                }
                ok("{}".into());
            }
            // Enable no-ops
            "Page.enable" | "Runtime.enable" | "DOM.enable" | "CSS.enable" | "Network.enable" | "Log.enable" | "Console.enable" => {
                ok("{}".into());
            }
            "Page.navigate" => {
                let Some(url) = params.get("url").and_then(|v| v.as_str()) else {
                    return err(-32602, "missing url");
                };
                match crate::parse_user_input(url, self.settings.search) {
                    Ok(u) => {
                        self.editing = false;
                        self.navigate(u, true);
                        ok(format!("{{\"frameId\":\"main\",\"loaderId\":\"{}\"}}", self.navigation));
                    }
                    Err(e) => err(-32602, &e),
                }
            }
            "Page.reload" => {
                let ignore_cache = params.get("ignoreCache").and_then(|v| v.as_bool()).unwrap_or(false);
                self.reload_with(ignore_cache);
                ok("{}".into());
            }
            "Page.getFrameTree" => {
                let url = self.current.as_ref().map(|u| u.to_string()).unwrap_or_else(|| "about:blank".into());
                let origin = self.current.as_ref().and_then(|u| u.host()).unwrap_or("");
                ok(format!(
                    "{{\"frameTree\":{{\"frame\":{{\"id\":\"main\",\"loaderId\":\"{}\",\"url\":{},\"securityOrigin\":{},\"mimeType\":\"text/html\"}}}}}}",
                    self.navigation,
                    json_str(&url),
                    json_str(origin),
                ));
            }
            "Page.captureScreenshot" => {
                // Reuse the debug server screenshot pipeline
                let (dtx, drx) = mpsc::channel();
                self.answer_debug(None, crate::debug_server::Request {
                    query: crate::debug_server::Query::Screenshot { rect: None },
                    reply: dtx,
                });
                match drx.recv_timeout(Duration::from_secs(5)) {
                    Ok(r) => ok(format!("{{\"data\":{}}}", json_str(&encode_base64(&r.body)))),
                    Err(_) => err(-32000, "screenshot failed"),
                }
            }
            "Runtime.evaluate" => {
                let Some(expr) = params.get("expression").and_then(|v| v.as_str()) else {
                    return err(-32602, "missing expression");
                };
                let (dtx, drx) = mpsc::channel();
                self.answer_debug(None, crate::debug_server::Request {
                    query: crate::debug_server::Query::Eval { code: expr.to_string() },
                    reply: dtx,
                });
                // Reply arrives asynchronously via debug_server pending eval channel; spawn waiter so we don't block the window thread!
                std::thread::spawn(move || {
                    match drx.recv_timeout(WINDOW_TIMEOUT) {
                        Ok(r) => {
                            let body = String::from_utf8_lossy(&r.body);
                            if let Some(parsed) = parse_json(&body) {
                                let is_ok = parsed.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                                if is_ok {
                                    // Extract raw `"value":...` slice for CDP `result.value`
                                    let val_json = body
                                        .find("\"value\":")
                                        .map(|i| body[i + 8..].trim_end().trim_end_matches('}').trim())
                                        .unwrap_or("null");
                                    let ty = match parsed.get("value") {
                                        Some(JsonVal::Bool(_)) => "boolean",
                                        Some(JsonVal::Num(_)) => "number",
                                        Some(JsonVal::Str(_)) => "string",
                                        Some(JsonVal::Null) | None => "undefined",
                                        _ => "object",
                                    };
                                    let _ = reply.send(Ok(format!(
                                        "{{\"result\":{{\"type\":\"{ty}\",\"value\":{val_json}}}}}"
                                    )));
                                } else {
                                    let msg = parsed.get("error").and_then(|v| v.as_str()).unwrap_or("Evaluation error");
                                    let _ = reply.send(Ok(format!(
                                        "{{\"result\":{{\"type\":\"object\",\"subtype\":\"error\",\"description\":{}}},\"exceptionDetails\":{{\"text\":{}}}}}",
                                        json_str(msg),
                                        json_str(msg),
                                    )));
                                }
                            } else {
                                let _ = reply.send(Ok(format!("{{\"result\":{{\"type\":\"string\",\"value\":{}}}}}", json_str(&body))));
                            }
                        }
                        Err(_) => {
                            let _ = reply.send(Err((-32000, "eval timed out".into())));
                        }
                    }
                });
            }
            "DOM.getDocument" => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                        let txt = String::from_utf8_lossy(&body);
                        let rows = crate::devtools_inspect::dom_tree_from_json(&txt).unwrap_or_default();
                        let _ = reply.send(Ok(format!("{{\"root\":{}}}", rows_to_cdp_root(&rows))));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "dt_tree".into() });
                } else if let Some(page) = &self.page {
                    let layout = self.layout.as_ref().map(|(_, l)| l);
                    let rows = crate::devtools_inspect::build_dom_tree(&page.dom, layout, self.scroll_y, 1500);
                    ok(format!("{{\"root\":{}}}", rows_to_cdp_root(&rows)));
                } else {
                    err(-32000, "no document");
                }
            }
            "DOM.getOuterHTML" => {
                let node_id = params.get("nodeId").and_then(|v| v.as_usize());
                if let Some(remote) = &self.remote {
                    let kind = match node_id {
                        Some(nid) => format!("dt_node:{nid}"),
                        None => "dom".into(),
                    };
                    let is_node = node_id.is_some();
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                        let txt = String::from_utf8_lossy(&body);
                        let html = if is_node {
                            crate::devtools_inspect::node_detail_from_json(&txt).map(|d| d.outer_html).unwrap_or_default()
                        } else {
                            txt.into_owned()
                        };
                        let _ = reply.send(Ok(format!("{{\"outerHTML\":{}}}", json_str(&html))));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind });
                } else if let Some(page) = &self.page {
                    let html = match node_id {
                        Some(nid) => page.dom.outer_html(nid),
                        None => crate::bugreport::dom_markup(&page.dom),
                    };
                    ok(format!("{{\"outerHTML\":{}}}", json_str(&html)));
                } else {
                    err(-32000, "no document");
                }
            }
            "DOM.setAttributeValue" => {
                let (Some(nid), Some(name), Some(val)) = (
                    params.get("nodeId").and_then(|v| v.as_usize()),
                    params.get("name").and_then(|v| v.as_str()),
                    params.get("value").and_then(|v| v.as_str()),
                ) else {
                    return err(-32602, "missing nodeId/name/value");
                };
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, _body| {
                        let _ = reply.send(Ok("{}".into()));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect {
                        id,
                        kind: format!("dt_set_attr:{nid}:{name}={val}"),
                    });
                } else {
                    if let Some(page) = &mut self.page {
                        crate::devtools_inspect::apply_set_attr(&mut page.dom, nid, name, val);
                    }
                    if self.live {
                        if let Some(ev) = &self.page_events {
                            let _ = ev.send(crate::PageEvent::DevToolsAttr(nid, name.into(), val.into()));
                        }
                    }
                    self.relayout();
                    ok("{}".into());
                }
            }
            "DOM.removeNode" => {
                let Some(nid) = params.get("nodeId").and_then(|v| v.as_usize()) else {
                    return err(-32602, "missing nodeId");
                };
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, _body| {
                        let _ = reply.send(Ok("{}".into()));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect {
                        id,
                        kind: format!("dt_remove:{nid}"),
                    });
                } else {
                    if let Some(page) = &mut self.page {
                        crate::devtools_inspect::apply_remove_node(&mut page.dom, nid);
                    }
                    if self.live {
                        if let Some(ev) = &self.page_events {
                            let _ = ev.send(crate::PageEvent::DevToolsRemove(nid));
                        }
                    }
                    self.relayout();
                    ok("{}".into());
                }
            }
            "CSS.getComputedStyleForNode" => {
                let Some(nid) = params.get("nodeId").and_then(|v| v.as_usize()) else {
                    return err(-32602, "missing nodeId");
                };
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                        let txt = String::from_utf8_lossy(&body);
                        let pairs = crate::devtools_inspect::node_detail_from_json(&txt).map(|d| d.computed).unwrap_or_default();
                        let _ = reply.send(Ok(computed_to_cdp(&pairs)));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: format!("dt_node:{nid}") });
                } else if let Some(page) = &self.page {
                    let layout = self.layout.as_ref().map(|(_, l)| l);
                    let pairs = crate::devtools_inspect::build_node_detail(&page.dom, layout, nid, self.scroll_y)
                        .map(|d| d.computed)
                        .unwrap_or_default();
                    ok(computed_to_cdp(&pairs));
                } else {
                    err(-32000, "no document");
                }
            }
            "CSS.getInlineStylesForNode" => {
                let Some(nid) = params.get("nodeId").and_then(|v| v.as_usize()) else {
                    return err(-32602, "missing nodeId");
                };
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                        let txt = String::from_utf8_lossy(&body);
                        let css = crate::devtools_inspect::node_detail_from_json(&txt).map(|d| d.inline_style).unwrap_or_default();
                        let _ = reply.send(Ok(format!("{{\"inlineStyle\":{{\"cssText\":{}}}}}", json_str(&css))));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: format!("dt_node:{nid}") });
                } else if let Some(page) = &self.page {
                    let css = page.dom.element(nid).and_then(|e| e.attr("style")).unwrap_or("");
                    ok(format!("{{\"inlineStyle\":{{\"cssText\":{}}}}}", json_str(css)));
                } else {
                    err(-32000, "no document");
                }
            }
            "Network.getResponseBody" => {
                let req_id = params.get("requestId").and_then(|v| v.as_str()).and_then(|s| s.parse::<usize>().ok());
                let entries = crate::bugreport::net_entries_since(self.load_info.started);
                if let Some(e) = req_id.and_then(|id| entries.into_iter().find(|x| x.id == id)) {
                    if let Some(body) = e.body_preview {
                        ok(format!("{{\"body\":{},\"base64Encoded\":false}}", json_str(&body)));
                    } else if let Some(raw) = e.raw_body {
                        ok(format!("{{\"body\":{},\"base64Encoded\":true}}", json_str(&encode_base64(&raw))));
                    } else {
                        ok("{\"body\":\"\",\"base64Encoded\":false}".into());
                    }
                } else {
                    err(-32000, "request body not found");
                }
            }
            "Network.getRequestList" => {
                let entries = crate::bugreport::net_entries_since(self.load_info.started);
                let mut out = String::from("{\"requests\":[");
                for (i, e) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&format!(
                        "{{\"requestId\":\"{}\",\"method\":{},\"url\":{},\"status\":{},\"bytes\":{},\"elapsedMs\":{:.1},\"type\":{}}}",
                        e.id,
                        json_str(&e.method),
                        json_str(&e.url),
                        e.status.unwrap_or(0),
                        e.bytes,
                        e.elapsed_ms,
                        json_str(&e.destination),
                    ));
                }
                out.push_str("]}");
                ok(out);
            }
            "Debugger.enable" => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, _body| {
                        let _ = reply.send(Ok("{\"debuggerId\":\"slop-1\"}".into()));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "dt_dbg:enable".into() });
                } else if let Some(hub) = &self.debugger_hub {
                    hub.set_enabled(true);
                    if let Some(ev) = &self.page_events {
                        let _ = ev.send(crate::PageEvent::DevToolsDebugSync);
                    }
                    ok("{\"debuggerId\":\"slop-1\"}".into());
                } else {
                    ok("{\"debuggerId\":\"slop-1\"}".into());
                }
            }
            "Debugger.disable" => {
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, _body| {
                        let _ = reply.send(Ok("{}".into()));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "dt_dbg:disable".into() });
                } else if let Some(hub) = &self.debugger_hub {
                    hub.set_enabled(false);
                    if let Some(ev) = &self.page_events {
                        let _ = ev.send(crate::PageEvent::DevToolsDebugSync);
                    }
                    ok("{}".into());
                } else {
                    ok("{}".into());
                }
            }
            "Debugger.setBreakpointByUrl" => {
                // CDP lineNumber is 0-based; slop_js is 1-based.
                let line = params.get("lineNumber").and_then(|v| v.as_u64()).unwrap_or(0) as u32 + 1;
                let url = params.get("url").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                        let txt = String::from_utf8_lossy(&body);
                        let bid = parse_json(&txt).and_then(|v| v.get("id")?.as_u64()).unwrap_or(1);
                        let _ = reply.send(Ok(format!("{{\"breakpointId\":\"{bid}\",\"locations\":[]}}")));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect {
                        id,
                        kind: format!("dt_dbg:bp_set:{line}:{url}"),
                    });
                } else if let Some(hub) = &self.debugger_hub {
                    let cond = params.get("condition").and_then(|v| v.as_str()).map(str::to_string);
                    let bid = hub.set_breakpoint(url, line, cond);
                    if let Some(ev) = &self.page_events {
                        let _ = ev.send(crate::PageEvent::DevToolsDebugSync);
                    }
                    ok(format!("{{\"breakpointId\":\"{bid}\",\"locations\":[]}}"));
                } else {
                    err(-32000, "no script host");
                }
            }
            "Debugger.removeBreakpoint" => {
                let bid = params.get("breakpointId").and_then(|v| v.as_str()).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, _body| {
                        let _ = reply.send(Ok("{}".into()));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: format!("dt_dbg:bp_rm:{bid}") });
                } else if let Some(hub) = &self.debugger_hub {
                    hub.remove_breakpoint(bid);
                    if let Some(ev) = &self.page_events {
                        let _ = ev.send(crate::PageEvent::DevToolsDebugSync);
                    }
                    ok("{}".into());
                } else {
                    ok("{}".into());
                }
            }
            "Debugger.pause" | "Debugger.resume" | "Debugger.stepOver" | "Debugger.stepInto" | "Debugger.stepOut" => {
                let verb = match method {
                    "Debugger.pause" => "pause",
                    "Debugger.resume" => "resume",
                    "Debugger.stepOver" => "step_over",
                    "Debugger.stepInto" => "step_into",
                    _ => "step_out",
                };
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, _body| {
                        let _ = reply.send(Ok("{}".into()));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: format!("dt_dbg:{verb}") });
                } else if let Some(hub) = &self.debugger_hub {
                    match verb {
                        "pause" => {
                            hub.request_pause();
                            if let Some(ev) = &self.page_events {
                                let _ = ev.send(crate::PageEvent::DevToolsDebugSync);
                            }
                        }
                        "resume" => hub.send_action(slop_js::DebugAction::Resume),
                        "step_over" => hub.send_action(slop_js::DebugAction::StepOver),
                        "step_into" => hub.send_action(slop_js::DebugAction::StepInto),
                        _ => hub.send_action(slop_js::DebugAction::StepOut),
                    }
                    ok("{}".into());
                } else {
                    ok("{}".into());
                }
            }
            "Debugger.getScriptSource" => {
                let sid = params.get("scriptId").and_then(|v| v.as_str()).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                if let Some(remote) = &self.remote {
                    let id = crate::debug_server::register_inspect_with(Box::new(move |_ct, body| {
                        let txt = String::from_utf8_lossy(&body);
                        let src = parse_json(&txt)
                            .and_then(|v| v.as_arr().and_then(|a| a.iter().find(|s| s.get("id").and_then(|x| x.as_u64()) == Some(sid as u64)).and_then(|s| s.get("src")?.as_str().map(str::to_string))))
                            .unwrap_or_default();
                        let _ = reply.send(Ok(format!("{{\"scriptSource\":{}}}", json_str(&src))));
                    }));
                    let _ = remote.send(&slop_ipc::BrowserToRenderer::DebugInspect { id, kind: "dt_scripts".into() });
                } else if let Some(hub) = &self.debugger_hub {
                    let src = hub.scripts().into_iter().find(|s| s.id == sid).map(|s| s.source).unwrap_or_default();
                    ok(format!("{{\"scriptSource\":{}}}", json_str(&src)));
                } else {
                    ok("{\"scriptSource\":\"\"}".into());
                }
            }
            _ => err(-32601, &format!("method not implemented: {method}")),
        }
    }
}

fn computed_to_cdp(pairs: &[(String, String)]) -> String {
    let mut out = String::from("{\"computedStyle\":[");
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{{\"name\":{},\"value\":{}}}", json_str(k), json_str(v)));
    }
    out.push_str("]}");
    out
}

fn rows_to_cdp_root(rows: &[crate::devtools_inspect::DomTreeRow]) -> String {
    use std::collections::HashMap;
    let mut children_map: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut by_id: HashMap<usize, &crate::devtools_inspect::DomTreeRow> = HashMap::new();
    for r in rows {
        by_id.insert(r.node_id, r);
        if let Some(p) = r.parent_id {
            children_map.entry(p).or_default().push(r.node_id);
        }
    }
    fn emit(
        id: usize,
        by_id: &HashMap<usize, &crate::devtools_inspect::DomTreeRow>,
        children_map: &HashMap<usize, Vec<usize>>,
        depth: usize,
        out: &mut String,
    ) {
        let Some(r) = by_id.get(&id) else {
            out.push_str("null");
            return;
        };
        let node_type = match r.kind {
            crate::devtools_inspect::NodeKind::Element => 1,
            crate::devtools_inspect::NodeKind::Text => 3,
            crate::devtools_inspect::NodeKind::Comment => 8,
            crate::devtools_inspect::NodeKind::Document => 9,
            crate::devtools_inspect::NodeKind::Doctype => 10,
            _ => 11,
        };
        let node_name = if node_type == 1 { r.tag.to_ascii_uppercase() } else { r.tag.clone() };
        let kids = children_map.get(&id);
        let child_count = kids.map_or(0, Vec::len);
        out.push_str(&format!(
            "{{\"nodeId\":{},\"backendNodeId\":{},\"nodeType\":{},\"nodeName\":{},\"localName\":{},\"nodeValue\":{},\"childNodeCount\":{}",
            r.node_id,
            r.node_id,
            node_type,
            json_str(&node_name),
            json_str(&r.tag),
            json_str(&r.text),
            child_count,
        ));
        if node_type == 1 {
            out.push_str(",\"attributes\":[");
            for (i, (k, v)) in r.attrs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&format!("{},{}", json_str(k), json_str(v)));
            }
            out.push(']');
        }
        if depth < 16 {
            if let Some(kids) = kids {
                out.push_str(",\"children\":[");
                for (i, &cid) in kids.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    emit(cid, by_id, children_map, depth + 1, out);
                }
                out.push(']');
            }
        }
        out.push('}');
    }
    let Some(first) = rows.first() else {
        return "{\"nodeId\":0,\"nodeType\":9,\"nodeName\":\"#document\",\"localName\":\"\",\"nodeValue\":\"\",\"childNodeCount\":0}".into();
    };
    let mut out = String::with_capacity(rows.len() * 80);
    emit(first.node_id, &by_id, &children_map, 0, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_key_matches_spec_vector() {
        // RFC 6455 §1.3 official test vector
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn ws_frame_roundtrip_handles_small_and_medium_payloads() {
        for payload in [b"hello".as_slice(), &vec![b'x'; 300]] {
            let mut buf = Vec::new();
            write_ws_frame(&mut buf, 0x1, payload).unwrap();
            let mut cursor = std::io::Cursor::new(buf);
            let (op, decoded) = read_ws_frame(&mut cursor).unwrap().unwrap();
            assert_eq!(op, 0x1);
            assert_eq!(decoded, payload);
        }
    }

    #[test]
    fn remote_debugging_port_flag_parsing() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(take_port_flag(s(&["--remote-debugging-port", "9225", "https://a.test"])), (Some(9225), s(&["https://a.test"])));
        assert_eq!(take_port_flag(s(&["--remote-debugging-port=9229"])), (Some(9229), s(&[])));
        assert_eq!(take_port_flag(s(&["--remote-debugging-port", "https://a.test"])), (Some(DEFAULT_PORT), s(&["https://a.test"])));
    }
}
