//! RFC 6455 WebSocket server and native Rust implementations of the WPT
//! `websockets/handlers/*_wsh.py` endpoints for SlopBrowse's WPT server.
//!
//! Invoked directly from `wpt::server` when an incoming HTTP/1.1 request carries
//! `Upgrade: websocket` and `Connection: ... upgrade ...`.

use super::json::{self, Json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_FRAME_SIZE: usize = 64 << 20;

/// Compute the RFC 6455 §1.3 `Sec-WebSocket-Accept` header value for `key`.
pub fn compute_accept_key(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = slop_net::sha::sha1(&input);
    base64_encode(&digest)
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { ALPHABET[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        } else if b[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if query.is_empty() {
        return out;
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            out.push((percent_decode(k), percent_decode(v)));
        } else {
            out.push((percent_decode(pair), String::new()));
        }
    }
    out
}

fn query_get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn header_get<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn header_all<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

/// Shared stash for `/stash_responder`.
static WS_STASH: LazyLock<Mutex<HashMap<(String, String), String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Shared blocking stash for `/stash_responder_blocking`.
static WS_BLOCKING_STASH: LazyLock<(Mutex<HashMap<String, Json>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(HashMap::new()), Condvar::new()));

/// Shared pub/sub channels for `/msg_channel`.
struct MsgChannel {
    queue: Mutex<VecDeque<(String, Option<Json>)>>,
    cvar: Condvar,
}

static MSG_CHANNELS: LazyLock<Mutex<HashMap<String, Arc<MsgChannel>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn get_or_create_channel(uuid: &str) -> Arc<MsgChannel> {
    let mut map = MSG_CHANNELS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(uuid.to_string())
        .or_insert_with(|| {
            Arc::new(MsgChannel {
                queue: Mutex::new(VecDeque::new()),
                cvar: Condvar::new(),
            })
        })
        .clone()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WsMsg {
    Text(String),
    Binary(Vec<u8>),
}

/// A plain TCP or TLS-encrypted server stream handled by `wpt::server` and `wpt::ws_server`.
pub enum WsStream {
    Plain(TcpStream),
    Tls(Box<slop_net::ServerTlsStream>),
}

impl WsStream {
    fn tcp_ref(&self) -> &TcpStream {
        match self {
            WsStream::Plain(s) => s,
            WsStream::Tls(t) => t.get_ref(),
        }
    }

    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.tcp_ref().set_nodelay(nodelay)
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.tcp_ref().set_read_timeout(dur)
    }

    /// Close cleanly (sending TLS `close_notify` when encrypted) then shut down TCP.
    pub fn shutdown_clean(&mut self, how: Shutdown) -> io::Result<()> {
        if let WsStream::Tls(t) = self {
            t.send_close_notify();
        }
        self.tcp_ref().shutdown(how)
    }

    /// Abruptly close the underlying TCP socket without sending TLS `close_notify`.
    pub fn shutdown_abrupt(&self, how: Shutdown) -> io::Result<()> {
        self.tcp_ref().shutdown(how)
    }
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            WsStream::Plain(s) => s.read(buf),
            WsStream::Tls(t) => t.read(buf),
        }
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            WsStream::Plain(s) => s.write(buf),
            WsStream::Tls(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            WsStream::Plain(s) => s.flush(),
            WsStream::Tls(t) => t.flush(),
        }
    }
}

/// Server-side RFC 6455 WebSocket framing over a plain TCP or TLS stream.
struct WsConn {
    stream: WsStream,
    buf: Vec<u8>,
    partial: Option<(u8, Vec<u8>)>,
    sent_close: bool,
    client_close: Option<(Option<u16>, String)>,
}

impl WsConn {
    fn new(stream: WsStream, initial: Vec<u8>) -> Self {
        let _ = stream.set_nodelay(true);
        Self {
            stream,
            buf: initial,
            partial: None,
            sent_close: false,
            client_close: None,
        }
    }

    fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes)?;
        self.stream.flush()
    }

    fn send_handshake(
        &mut self,
        accept: &str,
        protocol: Option<&str>,
        extra_headers: &[(&str, String)],
    ) -> io::Result<()> {
        let mut resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n"
        );
        if let Some(p) = protocol {
            if !p.is_empty() {
                resp.push_str(&format!("Sec-WebSocket-Protocol: {p}\r\n"));
            }
        }
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        self.write_raw(resp.as_bytes())
    }

    fn build_unmasked_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 10);
        out.push(0x80 | (opcode & 0x0F));
        match payload.len() {
            n if n < 126 => out.push(n as u8),
            n if n <= 0xFFFF => {
                out.push(126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(127);
                out.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        out.extend_from_slice(payload);
        out
    }

    fn build_close_payload(code: Option<u16>, reason: &str) -> Vec<u8> {
        let mut payload = Vec::new();
        if let Some(c) = code {
            payload.extend_from_slice(&c.to_be_bytes());
            let mut end = reason.len().min(123);
            while end > 0 && !reason.is_char_boundary(end) {
                end -= 1;
            }
            payload.extend_from_slice(&reason.as_bytes()[..end]);
        }
        payload
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let frame = Self::build_unmasked_frame(opcode, payload);
        self.write_raw(&frame)
    }

    fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.send_frame(1, text.as_bytes())
    }

    fn send_binary(&mut self, data: &[u8]) -> io::Result<()> {
        self.send_frame(2, data)
    }

    fn send_ping(&mut self, data: &[u8]) -> io::Result<()> {
        self.send_frame(9, data)
    }

    fn send_close(&mut self, code: Option<u16>, reason: &str) -> io::Result<()> {
        if self.sent_close {
            return Ok(());
        }
        self.sent_close = true;
        let payload = Self::build_close_payload(code, reason);
        self.send_frame(8, &payload)
    }

    fn read_more(&mut self) -> io::Result<bool> {
        let mut chunk = [0u8; 16 << 10];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(true);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Receive the next complete Text or Binary message from the client.
    /// Automatically answers Ping frames with Pong.
    /// Returns `Ok(None)` when the client sends a Close frame or closes the connection.
    fn recv_message(&mut self) -> io::Result<Option<WsMsg>> {
        loop {
            while self.buf.len() < 2 {
                if !self.read_more()? {
                    return Ok(None);
                }
            }
            let first = self.buf[0];
            let second = self.buf[1];
            let fin = first & 0x80 != 0;
            let opcode = first & 0x0F;
            let masked = second & 0x80 != 0;
            let len_code = second & 0x7F;

            let (length, mut at): (usize, usize) = match len_code {
                126 => {
                    while self.buf.len() < 4 {
                        if !self.read_more()? {
                            return Ok(None);
                        }
                    }
                    (usize::from(u16::from_be_bytes([self.buf[2], self.buf[3]])), 4)
                }
                127 => {
                    while self.buf.len() < 10 {
                        if !self.read_more()? {
                            return Ok(None);
                        }
                    }
                    let raw = u64::from_be_bytes([
                        self.buf[2], self.buf[3], self.buf[4], self.buf[5],
                        self.buf[6], self.buf[7], self.buf[8], self.buf[9],
                    ]);
                    (raw.min(usize::MAX as u64) as usize, 10)
                }
                n => (usize::from(n), 2),
            };
            if length > MAX_FRAME_SIZE {
                let _ = self.send_close(Some(1009), "");
                return Ok(None);
            }
            let mask_len = if masked { 4 } else { 0 };
            let total = at.saturating_add(mask_len).saturating_add(length);
            while self.buf.len() < total {
                if !self.read_more()? {
                    return Ok(None);
                }
            }
            let mask = if masked {
                let m = [self.buf[at], self.buf[at + 1], self.buf[at + 2], self.buf[at + 3]];
                at += 4;
                Some(m)
            } else {
                None
            };
            let mut payload = self.buf[at..at + length].to_vec();
            self.buf.drain(..at + length);
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }

            match opcode {
                0 | 1 | 2 => {
                    let (kind, mut data) = match (opcode, self.partial.take()) {
                        (0, Some(p)) => p,
                        (0, None) => {
                            let _ = self.send_close(Some(1002), "");
                            return Ok(None);
                        }
                        (k, _) => (k, Vec::new()),
                    };
                    data.extend_from_slice(&payload);
                    if !fin {
                        self.partial = Some((kind, data));
                        continue;
                    }
                    if kind == 1 {
                        return Ok(Some(WsMsg::Text(String::from_utf8_lossy(&data).into_owned())));
                    } else {
                        return Ok(Some(WsMsg::Binary(data)));
                    }
                }
                8 => {
                    let (code, reason) = if payload.len() >= 2 {
                        let c = u16::from_be_bytes([payload[0], payload[1]]);
                        let r = String::from_utf8_lossy(&payload[2..]).into_owned();
                        (Some(c), r)
                    } else {
                        (None, String::new())
                    };
                    self.client_close = Some((code, reason));
                    return Ok(None);
                }
                9 => {
                    let _ = self.send_frame(10, &payload);
                }
                10 => {}
                _ => {
                    let _ = self.send_close(Some(1002), "");
                    return Ok(None);
                }
            }
        }
    }

    /// Finish the closing handshake cleanly:
    /// - If the client initiated close (passive close), echo its code & reason.
    /// - If the server initiated close (active close), send Close(1000) and wait briefly
    ///   for the client's Close reply so TCP FIN doesn't race the Close frame.
    fn finish_close(&mut self) {
        if let Some((code, reason)) = self.client_close.clone() {
            let _ = self.send_close(code, &reason);
        } else {
            let _ = self.send_close(Some(1000), "");
            self.wait_for_client_close(Duration::from_millis(500));
        }
        let _ = self.stream.shutdown_clean(Shutdown::Both);
    }

    fn wait_for_client_close(&mut self, timeout: Duration) {
        let _ = self.stream.set_read_timeout(Some(timeout));
        let mut discard = [0u8; 256];
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match self.stream.read(&mut discard) {
                Ok(0) => break,
                Ok(_) => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
}

fn send_http_error(stream: &mut WsStream, status: u16, reason: &str, extra_headers: &[(&str, &str)]) -> io::Result<()> {
    let mut resp = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\n");
    for (k, v) in extra_headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    stream.write_all(resp.as_bytes())?;
    stream.flush()?;
    let _ = stream.shutdown_clean(Shutdown::Both);
    Ok(())
}

/// Handle an incoming HTTP/1.1 WebSocket upgrade request on `stream`.
pub fn handle_ws_upgrade(
    mut stream: WsStream,
    initial_buf: Vec<u8>,
    target: &str,
    headers: &[(String, String)],
) -> io::Result<()> {
    let (raw_path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p, q.split('#').next().unwrap_or("")),
        None => (target.split('#').next().unwrap_or(target), ""),
    };
    let handler_name = raw_path
        .trim_start_matches('/')
        .strip_prefix("websockets/handlers/")
        .unwrap_or_else(|| raw_path.trim_start_matches('/'))
        .trim_end_matches("_wsh.py");

    let key = match header_get(headers, "sec-websocket-key") {
        Some(k) if !k.is_empty() => k,
        _ => return send_http_error(&mut stream, 400, "Bad Request", &[]),
    };
    let accept = compute_accept_key(key);
    let origin = header_get(headers, "origin").unwrap_or("");
    let requested_protocols: Vec<String> = header_all(headers, "sec-websocket-protocol")
        .into_iter()
        .flat_map(|v| v.split(',').map(str::trim))
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .collect();
    let cookie_header: Option<String> = {
        let all = header_all(headers, "cookie");
        if all.is_empty() {
            None
        } else {
            Some(all.join("; "))
        }
    };

    match handler_name {
        "invalid" => {
            let _ = stream.write_all(b"FOO BAR BAZ\r\n\r\n");
            let _ = stream.flush();
            let _ = stream.shutdown_abrupt(Shutdown::Both);
            return Ok(());
        }
        "wrong_accept_key" => {
            let msg = format!(
                "HTTP/1.1 101 Switching Protocols:\r\n\
                 Connection: Upgrade\r\n\
                 Upgrade: WebSocket\r\n\
                 Sec-WebSocket-Origin: {origin}\r\n\
                 Sec-WebSocket-Accept: thisisawrongacceptkey\r\n\r\n"
            );
            let mut conn = WsConn::new(stream, initial_buf);
            let _ = conn.write_raw(msg.as_bytes());
            let _ = conn.send_text("test");
            let _ = conn.stream.shutdown_clean(Shutdown::Both);
            return Ok(());
        }
        "simple_handshake" => {
            let mut payload = format!(
                "HTTP/1.1 101 Switching Protocols:\r\n\
                 Connection: Upgrade\r\n\
                 Upgrade: WebSocket\r\n\
                 Set-Cookie: ws_test=test\r\n\
                 Sec-WebSocket-Origin: {origin}\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .into_bytes();
            let close_body = WsConn::build_close_payload(Some(1001), "PASS");
            let close_frame = WsConn::build_unmasked_frame(8, &close_body);
            payload.extend_from_slice(&close_frame);
            let mut conn = WsConn::new(stream, initial_buf);
            let _ = conn.write_raw(&payload);
            conn.wait_for_client_close(Duration::from_millis(500));
            let _ = conn.stream.shutdown_clean(Shutdown::Both);
            return Ok(());
        }
        "basic_auth" => {
            let auth = header_get(headers, "authorization");
            if auth != Some("Basic Zm9vOmJhcg==") {
                return send_http_error(
                    &mut stream,
                    401,
                    "Unauthorized",
                    &[("WWW-Authenticate", "Basic realm=\"camelot\"")],
                );
            }
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            conn.finish_close();
            return Ok(());
        }
        "echo" => {
            let selected = if requested_protocols.is_empty() {
                None
            } else if requested_protocols.iter().any(|p| p == "echo") {
                Some("echo")
            } else {
                return send_http_error(&mut stream, 400, "Bad Request", &[]);
            };
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, selected, &[])?;
            while let Ok(Some(msg)) = conn.recv_message() {
                match msg {
                    WsMsg::Text(s) => {
                        if conn.send_text(&s).is_err() {
                            break;
                        }
                        if s == "Goodbye" {
                            break;
                        }
                    }
                    WsMsg::Binary(b) => {
                        if conn.send_binary(&b).is_err() {
                            break;
                        }
                    }
                }
            }
            conn.finish_close();
            return Ok(());
        }
        "echo_raw" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            while let Ok(Some(msg)) = conn.recv_message() {
                match msg {
                    WsMsg::Binary(b) => {
                        if b == b"exit" {
                            break;
                        }
                        if conn.write_raw(&b).is_err() {
                            break;
                        }
                    }
                    WsMsg::Text(s) => {
                        if s == "exit" {
                            break;
                        }
                        if conn.write_raw(s.as_bytes()).is_err() {
                            break;
                        }
                    }
                }
            }
            conn.finish_close();
            return Ok(());
        }
        "echo_exit" | "echo_close_data" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            while let Ok(Some(msg)) = conn.recv_message() {
                if let WsMsg::Text(s) = msg {
                    if s == "Goodbye" {
                        break;
                    }
                }
            }
            conn.finish_close();
            return Ok(());
        }
        "echo-cookie" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            let reply = cookie_header.as_deref().unwrap_or("(none)");
            let _ = conn.send_text(reply);
            conn.finish_close();
            return Ok(());
        }
        "echo-query" | "echo-query_v13" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            let _ = conn.send_text(raw_query);
            conn.finish_close();
            return Ok(());
        }
        "empty-message" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            let reply = match conn.recv_message() {
                Ok(Some(WsMsg::Text(s))) if s.is_empty() => "pass",
                _ => "fail",
            };
            let _ = conn.send_text(reply);
            conn.finish_close();
            return Ok(());
        }
        "origin" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            let _ = conn.send_text(origin);
            conn.finish_close();
            return Ok(());
        }
        "referrer" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            let referrer = header_get(headers, "referer").unwrap_or("MISSING AS PER FETCH");
            let _ = conn.send_text(referrer);
            conn.finish_close();
            return Ok(());
        }
        "protocol" => {
            let raw_proto = header_get(headers, "sec-websocket-protocol").unwrap_or("");
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, if raw_proto.is_empty() { None } else { Some(raw_proto) }, &[])?;
            let _ = conn.send_text(raw_proto);
            conn.finish_close();
            return Ok(());
        }
        "protocol_array" => {
            let first_proto = header_get(headers, "sec-websocket-protocol")
                .and_then(|v| v.split(',').next())
                .map(str::trim)
                .unwrap_or("");
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(
                &accept,
                if first_proto.is_empty() { None } else { Some(first_proto) },
                &[],
            )?;
            let _ = conn.send_text(first_proto);
            conn.finish_close();
            return Ok(());
        }
        "handshake_protocol" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, Some("foobar"), &[])?;
            conn.finish_close();
            return Ok(());
        }
        "handshake_no_protocol" | "handshake_no_extensions" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            conn.finish_close();
            return Ok(());
        }
        "handshake_sleep_2" => {
            std::thread::sleep(Duration::from_secs(2));
            let mut conn = WsConn::new(stream, initial_buf);
            let _ = conn.send_handshake(&accept, None, &[]);
            conn.finish_close();
            return Ok(());
        }
        "sleep_10_v13" => {
            std::thread::sleep(Duration::from_secs(10));
            let mut conn = WsConn::new(stream, initial_buf);
            if conn.send_handshake(&accept, None, &[]).is_ok() {
                while let Ok(Some(msg)) = conn.recv_message() {
                    if let WsMsg::Text(s) = msg {
                        if s == "Goodbye" {
                            break;
                        }
                        if conn.send_text(&s).is_err() {
                            break;
                        }
                    }
                }
                conn.finish_close();
            }
            return Ok(());
        }
        "delayed-passive-close" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            let _ = conn.recv_message();
            std::thread::sleep(Duration::from_secs(1));
            conn.finish_close();
            return Ok(());
        }
        "passive-close-abort" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            while let Ok(Some(_)) = conn.recv_message() {}
            // Abruptly close without sending a Close frame.
            let _ = conn.stream.shutdown_abrupt(Shutdown::Both);
            return Ok(());
        }
        "remote-close" => {
            let params = parse_query(raw_query);
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            if query_get(&params, "abrupt").is_some() {
                let _ = conn.send_ping(b"ping");
                let _ = conn.stream.shutdown_abrupt(Shutdown::Both);
                return Ok(());
            }
            let (code, reason) = if let Some(c_str) = query_get(&params, "code") {
                let c = c_str.parse::<u16>().ok();
                let r = query_get(&params, "reason").unwrap_or("").to_string();
                (c, r)
            } else {
                (None, String::new())
            };
            let _ = conn.send_close(code, &reason);
            conn.wait_for_client_close(Duration::from_millis(500));
            let _ = conn.stream.shutdown_clean(Shutdown::Both);
            return Ok(());
        }
        "set-cookie" => {
            let cookie = format!("ws_test_{raw_query}=test; Path=/");
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[("Set-Cookie", cookie)])?;
            let _ = conn.recv_message();
            conn.finish_close();
            return Ok(());
        }
        "set-cookie_http" => {
            let cookie = format!("ws_test_{raw_query}=test; Path=/; HttpOnly");
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(
                &accept,
                None,
                &[
                    ("Set-Cookie", cookie),
                    ("Sec-WebSocket-Origin", origin.to_string()),
                ],
            )?;
            let _ = conn.recv_message();
            conn.finish_close();
            return Ok(());
        }
        "set-cookie-secure" => {
            let cookie = format!("ws_test_{raw_query}=test; Secure; Path=/");
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[("Set-Cookie", cookie)])?;
            let _ = conn.recv_message();
            conn.finish_close();
            return Ok(());
        }
        "set-cookies-samesite" => {
            let params = parse_query(raw_query);
            let max_age = if raw_query.contains("clear") { "; Max-Age=0" } else { "" };
            let value = query_get(&params, "value").unwrap_or("1");
            let extra = vec![
                ("Set-Cookie", format!("samesite-unspecified={value}; Path=/{max_age}")),
                ("Set-Cookie", format!("samesite-lax={value}; Path=/; SameSite=Lax{max_age}")),
                ("Set-Cookie", format!("samesite-strict={value}; Path=/; SameSite=Strict{max_age}")),
                ("Set-Cookie", format!("samesite-none={value}; Path=/; SameSite=None; Secure{max_age}")),
            ];
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &extra)?;
            let _ = conn.recv_message();
            conn.finish_close();
            return Ok(());
        }
        "receive-backpressure" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            std::thread::sleep(Duration::from_secs(2));
            let _ = conn.recv_message();
            conn.finish_close();
            return Ok(());
        }
        "receive-many-with-backpressure" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            loop {
                std::thread::sleep(Duration::from_millis(100));
                match conn.recv_message() {
                    Ok(Some(WsMsg::Text(s))) => {
                        if conn.send_text(&s.chars().count().to_string()).is_err() {
                            break;
                        }
                    }
                    Ok(Some(WsMsg::Binary(b))) => {
                        if conn.send_text(&b.len().to_string()).is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            conn.finish_close();
            return Ok(());
        }
        "send-backpressure" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            if conn.send_binary(&[]).is_ok() {
                let start = Instant::now();
                let chunk = vec![b' '; 1024 * 1024];
                let mut ok = true;
                for _ in 0..16 {
                    if conn.send_binary(&chunk).is_err() {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let elapsed = start.elapsed().as_secs_f64();
                    let _ = conn.send_text(&format!("{elapsed}"));
                }
            }
            conn.finish_close();
            return Ok(());
        }
        "stash_responder" => {
            let params = parse_query(raw_query);
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            while let Ok(Some(msg)) = conn.recv_message() {
                if let WsMsg::Text(s) = msg {
                    if s == "echo" {
                        let path = query_get(&params, "path").unwrap_or(raw_path).to_string();
                        let key = query_get(&params, "key").unwrap_or("").to_string();
                        let action = query_get(&params, "action").unwrap_or("");
                        let resp_json = {
                            let mut map = WS_STASH.lock().unwrap_or_else(|e| e.into_inner());
                            match action {
                                "put" => {
                                    let val = query_get(&params, "value").unwrap_or("").to_string();
                                    map.insert((path, key.clone()), val);
                                    json::obj(vec![
                                        ("status", json::str("success")),
                                        ("result", json::str(key)),
                                    ])
                                }
                                "purge" => {
                                    let val = map.remove(&(path, key));
                                    json::obj(vec![
                                        ("status", json::str("success")),
                                        ("result", val.map_or(Json::Null, json::str)),
                                    ])
                                }
                                "check-scheme" => json::obj(vec![
                                    ("status", json::str("success")),
                                    ("result", json::str(key)),
                                ]),
                                "take" => {
                                    let val = map.remove(&(path, key));
                                    let status = if val.is_none() { "allowed" } else { "blocked" };
                                    json::obj(vec![
                                        ("status", json::str(status)),
                                        ("result", val.map_or(Json::Null, json::str)),
                                    ])
                                }
                                _ => json::obj(vec![("status", json::str("error"))]),
                            }
                        };
                        let _ = conn.send_text(&resp_json.to_text());
                        break;
                    }
                }
            }
            conn.finish_close();
            return Ok(());
        }
        "stash_responder_blocking" => {
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            if let Ok(Some(WsMsg::Text(line))) = conn.recv_message() {
                if let Some(parsed) = json::parse(&line) {
                    let action = parsed.get("action").and_then(Json::as_str).unwrap_or("");
                    let key = parsed.get("key").and_then(Json::as_str).unwrap_or("").to_string();
                    let resp = match action {
                        "set" => {
                            let val = parsed.get("value").cloned().unwrap_or(Json::Null);
                            let (lock, cvar) = &*WS_BLOCKING_STASH;
                            let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
                            map.insert(key, val);
                            cvar.notify_all();
                            json::obj(vec![])
                        }
                        "get" => {
                            let (lock, cvar) = &*WS_BLOCKING_STASH;
                            let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
                            let deadline = Instant::now() + Duration::from_secs(15);
                            let val = loop {
                                if let Some(v) = map.remove(&key) {
                                    break Some(v);
                                }
                                let rem = deadline.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    break None;
                                }
                                let (g, _) = cvar
                                    .wait_timeout(map, rem)
                                    .unwrap_or_else(|e| e.into_inner());
                                map = g;
                            };
                            match val {
                                Some(v) => json::obj(vec![("value", v)]),
                                None => json::obj(vec![]),
                            }
                        }
                        _ => json::obj(vec![]),
                    };
                    let _ = conn.send_text(&resp.to_text());
                }
            }
            conn.finish_close();
            return Ok(());
        }
        "msg_channel" => {
            let params = parse_query(raw_query);
            let uuid = query_get(&params, "uuid").unwrap_or("").to_string();
            let direction = query_get(&params, "direction").unwrap_or("").to_string();
            let mut conn = WsConn::new(stream, initial_buf);
            conn.send_handshake(&accept, None, &[])?;
            let chan = get_or_create_channel(&uuid);
            if direction == "write" {
                while let Ok(Some(WsMsg::Text(line))) = conn.recv_message() {
                    if let Some(Json::Array(arr)) = json::parse(&line) {
                        let cmd = arr.first().and_then(Json::as_str).unwrap_or("");
                        let body = arr.get(1).cloned();
                        match cmd {
                            "disconnectReader" => {
                                let mut q = chan.queue.lock().unwrap_or_else(|e| e.into_inner());
                                q.push_back(("close".to_string(), None));
                                chan.cvar.notify_all();
                            }
                            "message" => {
                                let mut q = chan.queue.lock().unwrap_or_else(|e| e.into_inner());
                                q.push_back(("message".to_string(), body));
                                chan.cvar.notify_all();
                            }
                            "delete" => {
                                MSG_CHANNELS.lock().unwrap_or_else(|e| e.into_inner()).remove(&uuid);
                            }
                            _ => {}
                        }
                    }
                }
            } else if direction == "read" {
                let _ = conn.stream.set_read_timeout(Some(Duration::from_millis(50)));
                let deadline = Instant::now() + Duration::from_secs(25);
                loop {
                    // Check queue first.
                    let item = {
                        let mut q = chan.queue.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(it) = q.pop_front() {
                            Some(it)
                        } else {
                            let (mut g, _) = chan
                                .cvar
                                .wait_timeout(q, Duration::from_millis(50))
                                .unwrap_or_else(|e| e.into_inner());
                            g.pop_front()
                        }
                    };
                    if let Some((cmd, body)) = item {
                        if cmd == "close" {
                            break;
                        }
                        if cmd == "message" {
                            let text = body.unwrap_or(Json::Null).to_text();
                            if conn.send_text(&text).is_err() {
                                break;
                            }
                        }
                        continue;
                    }
                    // Poll socket for client close or explicit ["close", ...] message.
                    match conn.recv_message() {
                        Ok(None) => break,
                        Ok(Some(WsMsg::Text(s))) => {
                            if let Some(Json::Array(arr)) = json::parse(&s) {
                                if arr.first().and_then(Json::as_str) == Some("close") {
                                    break;
                                }
                            }
                        }
                        Ok(Some(_)) => {}
                        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                            if Instant::now() >= deadline {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            conn.finish_close();
            return Ok(());
        }
        _ => {
            return send_http_error(&mut stream, 404, "Not Found", &[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wpt::server;
    use slop_net::{Client, WebSocketMessage};
    use slop_url::Url;

    fn next_msg(ws: &mut slop_net::WebSocket) -> Result<WebSocketMessage, slop_net::NetError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match ws.poll()? {
                Some(m) => return Ok(m),
                None if Instant::now() >= deadline => {
                    return Err(slop_net::NetError::Protocol("timed out waiting for WS message".into()));
                }
                None => {}
            }
        }
    }

    #[test]
    fn rfc6455_accept_key_vector() {
        // RFC 6455 §1.3 test vector.
        assert_eq!(
            compute_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn wpt_ws_server_echo_protocol_origin_and_close() {
        let dir = std::env::temp_dir().join(format!("slop-wpt-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let srv = server::start(&dir, 0).unwrap();
        let port = srv.port;
        let client = Client::new();

        // 1. /echo with text, binary, subprotocol "echo", and clean close.
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/echo")).unwrap();
        let mut ws = client
            .websocket(&url, &["echo".to_string(), "chat".to_string()], "http://localhost")
            .unwrap();
        assert_eq!(ws.protocol, "echo");
        ws.send_text("hello wpt").unwrap();
        assert_eq!(next_msg(&mut ws).unwrap(), WebSocketMessage::Text("hello wpt".into()));
        ws.send_binary(&[1, 2, 3, 4]).unwrap();
        assert_eq!(next_msg(&mut ws).unwrap(), WebSocketMessage::Binary(vec![1, 2, 3, 4]));
        ws.close(Some(1000), "done").unwrap();
        assert_eq!(next_msg(&mut ws).unwrap(), WebSocketMessage::Close(Some(1000), "done".into()));

        // 2. /origin echoes Origin header.
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/origin")).unwrap();
        let mut ws = client.websocket(&url, &[], "http://example.test:8000").unwrap();
        assert_eq!(next_msg(&mut ws).unwrap(), WebSocketMessage::Text("http://example.test:8000".into()));
        assert_eq!(next_msg(&mut ws).unwrap(), WebSocketMessage::Close(Some(1000), String::new()));

        // 3. /set-cookie followed by /echo-cookie verifies cookie round-trip.
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/set-cookie?abc")).unwrap();
        let mut ws = client
            .websocket(&url, &[], &format!("http://127.0.0.1:{port}"))
            .unwrap();
        ws.close(Some(1000), "").unwrap();
        let _ = next_msg(&mut ws);

        let url = Url::parse(&format!("ws://127.0.0.1:{port}/echo-cookie")).unwrap();
        let mut ws = client
            .websocket(&url, &[], &format!("http://127.0.0.1:{port}"))
            .unwrap();
        let cookie_msg = next_msg(&mut ws).unwrap();
        assert!(
            matches!(cookie_msg, WebSocketMessage::Text(ref s) if s.contains("ws_test_abc=test")),
            "expected ws_test_abc=test cookie, got {cookie_msg:?}"
        );

        // 4. /wrong_accept_key fails client handshake.
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/wrong_accept_key")).unwrap();
        assert!(client.websocket(&url, &[], "http://localhost").is_err());

        // 5. /handshake_protocol fails when client did not offer "foobar".
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/handshake_protocol")).unwrap();
        assert!(client.websocket(&url, &[], "http://localhost").is_err());
        assert!(client.websocket(&url, &["FOOBAR".to_string()], "http://localhost").is_err());

        // 6. /remote-close?code=3001&reason=bye delivers clean close with code 3001 & reason "bye".
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/remote-close?code=3001&reason=bye")).unwrap();
        let mut ws = client.websocket(&url, &[], "http://localhost").unwrap();
        assert_eq!(next_msg(&mut ws).unwrap(), WebSocketMessage::Close(Some(3001), "bye".into()));

        // 7. /echo_raw sending a text frame + reserved opcode 3 fails after delivering the text frame.
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/echo_raw")).unwrap();
        let mut ws = client.websocket(&url, &[], "http://localhost").unwrap();
        ws.send_binary(&[0x81, 4, b't', b'e', b's', b't', 0x83, 3, b'L', b'O', b'L']).unwrap();
        assert_eq!(next_msg(&mut ws).unwrap(), WebSocketMessage::Text("test".into()));
        assert!(next_msg(&mut ws).is_err());

        // 8. /basic_auth rejects without creds and succeeds with foo:bar.
        let url_noauth = Url::parse(&format!("ws://127.0.0.1:{port}/basic_auth")).unwrap();
        assert!(client.websocket(&url_noauth, &[], "http://localhost").is_err());
        let url_auth = Url::parse(&format!("ws://foo:bar@127.0.0.1:{port}/basic_auth")).unwrap();
        let mut ws = client.websocket(&url_auth, &[], "http://localhost").unwrap();
        assert_eq!(next_msg(&mut ws).unwrap(), WebSocketMessage::Close(Some(1000), String::new()));

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
