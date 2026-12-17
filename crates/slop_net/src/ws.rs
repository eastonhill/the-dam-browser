//! WebSocket client (RFC 6455): the opening handshake over a connection of
//! this crate's own (with the client's TLS backend and cookies), and the
//! framing of messages.
//!
//! A [`WebSocket`] is used from one thread, which both writes and reads:
//! [`WebSocket::poll`] reads for a short while and gives a message if one
//! is complete, so the same thread can send in between.

use crate::{Client, NetError, Stream};
use slop_url::Url;
use std::io::{ErrorKind, Read, Write};
use std::time::Duration;

/// The GUID of RFC 6455 section 1.3.
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// The largest message taken.
const MAX_MESSAGE: usize = 64 << 20;
/// How long `poll` waits for bytes.
const POLL: Duration = Duration::from_millis(10);

/// A message from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Text(String),
    Binary(Vec<u8>),
    /// The closing handshake (section 7): the status code and reason, if
    /// the server gave them.
    Close(Option<u16>, String),
}

/// A WebSocket whose connection is held by another process (a sandboxed
/// renderer's, held by the browser process through its network broker).
pub trait RemoteWebSocket: Send {
    fn send_text(&mut self, text: &str) -> Result<(), NetError>;
    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), NetError>;
    fn close(&mut self, code: Option<u16>, reason: &str) -> Result<(), NetError>;
    /// As [`WebSocket::poll`]: waits a moment, then a message or nothing.
    fn poll(&mut self) -> Result<Option<Message>, NetError>;
}

/// An open WebSocket connection.
pub struct WebSocket {
    conn: Conn,
    /// The subprotocol the server picked, or empty.
    pub protocol: String,
    /// The extensions the server negotiated (`Sec-WebSocket-Extensions`), or empty.
    pub extensions: String,
}

enum Conn {
    Direct(Direct),
    Remote(Box<dyn RemoteWebSocket>),
}

/// A connection of this process's own.
struct Direct {
    stream: Box<dyn Stream>,
    /// Bytes read and not yet a whole frame.
    input: Vec<u8>,
    /// The message being put together from fragments: its opcode and bytes.
    partial: Option<(u8, Vec<u8>)>,
    /// A close frame has been sent.
    closing: bool,
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16 | u32::from(*chunk.get(1).unwrap_or(&0)) << 8 | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// Validate `WebSocket.close(code, reason)` arguments per WHATWG WebSockets:
/// `code` (if present) must be `1000` or in `3000..=4999`, and `reason` must
/// be at most 123 UTF-8 bytes.
pub fn validate_close_args(code: Option<u16>, reason: &str) -> Result<(), NetError> {
    if let Some(c) = code {
        if c != 1000 && !(3000..=4999).contains(&c) {
            return Err(NetError::Protocol(format!(
                "InvalidAccessError: WebSocket close code {c} must be 1000 or 3000..=4999"
            )));
        }
    }
    if reason.len() > 123 {
        return Err(NetError::Protocol(
            "SyntaxError: WebSocket close reason exceeds 123 UTF-8 bytes".into(),
        ));
    }
    Ok(())
}

/// Whether `code` is permitted on the wire in a Close frame (RFC 6455 §7.4).
fn is_valid_wire_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// Validate WebSocket handshake caller inputs (`protocols` and `origin`) to
/// prevent CRLF / HTTP header injection and request smuggling (RFC 6455 §4.1).
pub(crate) fn validate_handshake_params(protocols: &[String], origin: &str) -> Result<(), NetError> {
    if origin.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(NetError::Protocol("WebSocket: invalid control character in Origin".into()));
    }
    for proto in protocols {
        if !crate::is_token(proto) {
            return Err(NetError::Protocol(format!("WebSocket: invalid subprotocol token {proto:?}")));
        }
    }
    Ok(())
}

/// Compute the Schemeful `SameSite` cookie context and `Sec-Fetch-Site` value
/// for a WebSocket opening handshake from `origin` to `as_http`.
pub(crate) fn websocket_security_context(origin: &str, as_http: &Url) -> (crate::cookies::Context, &'static str) {
    if origin.is_empty() {
        return (
            crate::cookies::Context {
                same_site: true,
                navigation: false,
                safe_method: true,
                partition_site: crate::cookies::schemeful_site_string(as_http),
            },
            "none",
        );
    }
    let Ok(origin_url) = Url::parse(origin) else {
        // Opaque (`"null"`) or unparseable origin is always cross-site.
        return (
            crate::cookies::Context {
                same_site: false,
                navigation: false,
                safe_method: true,
                partition_site: None,
            },
            "cross-site",
        );
    };
    let same_origin = crate::same_origin(&origin_url, as_http);
    let orig_site = crate::cookies::schemeful_site(&origin_url);
    let target_site = crate::cookies::schemeful_site(as_http);
    let same_site = orig_site.is_some() && orig_site == target_site;
    let sec_fetch_site = if same_origin {
        "same-origin"
    } else if same_site {
        "same-site"
    } else {
        "cross-site"
    };
    let ctx = crate::cookies::Context {
        same_site,
        navigation: false,
        safe_method: true,
        partition_site: crate::cookies::schemeful_site_string(&origin_url),
    };
    (ctx, sec_fetch_site)
}

impl Client {
    /// Open a WebSocket to `url` (`ws:` or `wss:`), offering `protocols`,
    /// as the document of `origin` (the `Origin` header; sent when not empty).
    pub fn websocket(&self, url: &Url, protocols: &[String], origin: &str) -> Result<WebSocket, NetError> {
        validate_handshake_params(protocols, origin)?;
        // A brokered client (a sandboxed renderer) has no network of its
        // own: the broker's process holds the connection.
        if let Some(broker) = &self.broker {
            return broker.websocket(url, protocols, origin);
        }
        // A Known HSTS Host gets wss: (RFC 6797 §8.3).
        let upgraded = match url.host() {
            Some(host) if url.scheme() == "ws" && self.is_hsts_host(host) => crate::hsts::upgrade(url),
            _ => None,
        };
        let url = upgraded.as_ref().unwrap_or(url);
        let secure = match url.scheme() {
            "ws" => false,
            "wss" => true,
            other => return Err(NetError::UnsupportedScheme(other.to_string())),
        };
        let host = url.host().ok_or_else(|| NetError::Protocol("no host".into()))?;
        if host.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(NetError::Protocol("WebSocket: invalid character in host".into()));
        }
        let path = if url.path().is_empty() { "/" } else { url.path() };
        let target = match url.query() {
            Some(q) => format!("{path}?{q}"),
            None => path.to_string(),
        };
        if target.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(NetError::Protocol("WebSocket: invalid character in request target".into()));
        }
        if self.user_agent.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
            return Err(NetError::Protocol("WebSocket: invalid character in User-Agent".into()));
        }
        let port = url.port().unwrap_or(if secure { 443 } else { 80 });
        let now = std::time::Instant::now();
        let mut trace = crate::Trace { on: false, url: String::new(), start: now, last: now, phases: String::new() };
        let tcp = crate::connect(host, port, self.timeout, &mut trace)?;
        let _ = tcp.set_nodelay(true);
        tcp.set_read_timeout(Some(self.timeout))?;
        tcp.set_write_timeout(Some(self.timeout))?;
        // Later reads are short, so that the owner can send in between. The
        // timeout is set on this very socket: on Windows, one set through a
        // `try_clone` of it does not apply to it (each descriptor keeps its
        // own SO_RCVTIMEO), and every read waited the full `self.timeout`.
        let socket = crate::socket::SocketRef::of(&tcp);
        let stream: Box<dyn Stream> = if secure {
            self.tls.as_ref().ok_or(NetError::NoTlsBackend)?.connect(host, tcp)?
        } else {
            Box::new(tcp)
        };
        let mut ws = Direct { stream, input: Vec::new(), partial: None, closing: false };

        // The opening handshake (section 4.1): an HTTP/1.1 upgrade.
        let mut nonce = [0u8; 16];
        if !crate::fill_secure_random(&mut nonce) {
            let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos());
            nonce.copy_from_slice(&seed.wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835).to_le_bytes());
        }
        let key = base64(&nonce);
        let authority = if port == if secure { 443 } else { 80 } { host.to_string() } else { format!("{host}:{port}") };
        let mut request = format!("GET {target} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nUser-Agent: {}\r\n", self.user_agent);
        if !origin.is_empty() {
            request.push_str(&format!("Origin: {origin}\r\n"));
        }
        if !protocols.is_empty() {
            request.push_str(&format!("Sec-WebSocket-Protocol: {}\r\n", protocols.join(", ")));
        }
        if !url.username().is_empty() || !url.password().is_empty() {
            let mut creds = slop_url::percent_decode(url.username());
            creds.push(b':');
            creds.extend_from_slice(&slop_url::percent_decode(url.password()));
            request.push_str(&format!("Authorization: Basic {}\r\n", base64(&creds)));
        }
        // Cookies and Fetch Metadata follow the equivalent http(s) URL, with
        // Schemeful SameSite (navigation: false) and HttpOnly included.
        let http_ctx = Url::parse(&format!("{}://{authority}{target}", if secure { "https" } else { "http" }))
            .ok()
            .map(|as_http| {
                let (cookie_ctx, sec_fetch_site) = websocket_security_context(origin, &as_http);
                if crate::mixed::potentially_trustworthy(&as_http) {
                    request.push_str(&format!(
                        "Sec-Fetch-Site: {sec_fetch_site}\r\nSec-Fetch-Mode: websocket\r\nSec-Fetch-Dest: empty\r\n"
                    ));
                }
                let cookies = self.jar().header_in(&as_http, true, crate::date::now(), &cookie_ctx);
                if !cookies.is_empty() {
                    request.push_str(&format!("Cookie: {cookies}\r\n"));
                }
                (as_http, cookie_ctx)
            });
        request.push_str("\r\n");
        ws.stream.write_all(request.as_bytes())?;
        ws.stream.flush()?;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() > 64 << 10 {
                return Err(NetError::Protocol("WebSocket handshake: the response is too long".into()));
            }
            match ws.stream.read(&mut byte) {
                Ok(0) => return Err(NetError::Protocol("WebSocket handshake: the connection closed".into())),
                Ok(_) => head.push(byte[0]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or("");
        let mut status_parts = status.split_ascii_whitespace();
        let version = status_parts.next().unwrap_or("");
        let status_code = status_parts.next().unwrap_or("");
        if !version.starts_with("HTTP/1.") || status_code != "101" {
            return Err(NetError::Protocol(format!("WebSocket handshake refused: {status}")));
        }
        let mut resp_headers: Vec<(&str, &str)> = Vec::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                resp_headers.push((k.trim(), v.trim()));
            }
        }
        // RFC 6455 §4.1 step 2: Upgrade header must be an ASCII case-insensitive match for "websocket".
        let upgrade_tokens: Vec<&str> = resp_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("upgrade"))
            .flat_map(|(_, v)| v.split(',').map(str::trim))
            .filter(|t| !t.is_empty())
            .collect();
        if upgrade_tokens.is_empty() || !upgrade_tokens.iter().all(|t| t.eq_ignore_ascii_case("websocket")) {
            return Err(NetError::Protocol("WebSocket handshake: missing or invalid Upgrade header".into()));
        }
        // RFC 6455 §4.1 step 3: Connection header must include an "upgrade" token.
        let connection_ok = resp_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("connection"))
            .flat_map(|(_, v)| v.split(','))
            .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"));
        if !connection_ok {
            return Err(NetError::Protocol("WebSocket handshake: missing or invalid Connection header".into()));
        }
        // RFC 6455 §4.1 step 4: Sec-WebSocket-Accept must appear once and match SHA-1(key + GUID).
        let accept_vals: Vec<&str> = resp_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-accept"))
            .map(|(_, v)| *v)
            .collect();
        let expected_accept = base64(&crate::sha::sha1(format!("{key}{GUID}").as_bytes()));
        if accept_vals.len() != 1 || accept_vals[0] != expected_accept {
            return Err(NetError::Protocol("WebSocket handshake: wrong Sec-WebSocket-Accept".into()));
        }
        // RFC 6455 §4.1 step 5: Reject any unrequested Sec-WebSocket-Extensions.
        let extensions: String = resp_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-extensions"))
            .map(|(_, v)| *v)
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        if !extensions.is_empty() {
            return Err(NetError::Protocol(format!("WebSocket handshake: unrequested extension {extensions:?}")));
        }
        // RFC 6455 §4.1 step 6: Sec-WebSocket-Protocol must match one of the requested protocols (no duplicates).
        let proto_vals: Vec<&str> = resp_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-protocol"))
            .flat_map(|(_, v)| v.split(',').map(str::trim))
            .filter(|v| !v.is_empty())
            .collect();
        let protocol = if proto_vals.is_empty() {
            if !protocols.is_empty() {
                return Err(NetError::Protocol("WebSocket handshake: server did not select a subprotocol".into()));
            }
            String::new()
        } else if proto_vals.len() > 1 {
            return Err(NetError::Protocol("WebSocket handshake: multiple Sec-WebSocket-Protocol values".into()));
        } else {
            let selected = proto_vals[0];
            if !protocols.iter().any(|p| p == selected) {
                return Err(NetError::Protocol("WebSocket handshake: a subprotocol that was not offered".into()));
            }
            selected.to_string()
        };
        // Process Set-Cookie headers from the 101 response into the cookie jar.
        if let Some((ref as_http, ref cookie_ctx)) = http_ctx {
            let now = crate::date::now();
            let mut jar = self.jar();
            for (k, v) in &resp_headers {
                if k.eq_ignore_ascii_case("set-cookie") {
                    jar.set_in(as_http, v, true, now, cookie_ctx);
                }
            }
        }
        // From here on reads are short, so that the owner can send in between.
        socket.set_read_timeout(Some(POLL))?;
        Ok(WebSocket { conn: Conn::Direct(ws), protocol, extensions })
    }
}

impl WebSocket {
    /// A socket held by another process, opened with `protocol`.
    pub fn remote(conn: Box<dyn RemoteWebSocket>, protocol: String) -> Self {
        WebSocket { conn: Conn::Remote(conn), protocol, extensions: String::new() }
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), NetError> {
        match &mut self.conn {
            Conn::Direct(d) => d.frame(1, text.as_bytes()),
            Conn::Remote(r) => r.send_text(text),
        }
    }

    pub fn send_binary(&mut self, bytes: &[u8]) -> Result<(), NetError> {
        match &mut self.conn {
            Conn::Direct(d) => d.frame(2, bytes),
            Conn::Remote(r) => r.send_binary(bytes),
        }
    }

    /// Start (or answer) the closing handshake.
    pub fn close(&mut self, code: Option<u16>, reason: &str) -> Result<(), NetError> {
        match &mut self.conn {
            Conn::Direct(d) => d.close(code, reason),
            Conn::Remote(r) => r.close(code, reason),
        }
    }

    /// Read for a moment. `Ok(Some)` is a whole message; `Ok(None)` nothing
    /// yet. After a `Close` (or an error) the connection is done.
    pub fn poll(&mut self) -> Result<Option<Message>, NetError> {
        match &mut self.conn {
            Conn::Direct(d) => d.poll(),
            Conn::Remote(r) => r.poll(),
        }
    }
}

impl Direct {
    /// One frame from this (client) end: masked, as section 5.3 requires.
    fn frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), NetError> {
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            n if n < 126 => frame.push(0x80 | n as u8),
            n if n <= 0xFFFF => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        let mut mask = [0u8; 4];
        if !crate::fill_secure_random(&mut mask) {
            mask = (payload.len() as u32 ^ 0xA5A5_5A5A).to_le_bytes();
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        // Writes are not cut short by the read timeout.
        self.stream.write_all(&frame)?;
        self.stream.flush()?;
        Ok(())
    }

    fn close(&mut self, code: Option<u16>, reason: &str) -> Result<(), NetError> {
        if self.closing {
            return Ok(());
        }
        self.closing = true;
        let mut payload = Vec::new();
        if let Some(code) = code {
            payload.extend_from_slice(&code.to_be_bytes());
            let mut end = reason.len().min(123);
            while end > 0 && !reason.is_char_boundary(end) {
                end -= 1;
            }
            payload.extend_from_slice(&reason.as_bytes()[..end]);
        }
        self.frame(8, &payload)
    }

    fn poll(&mut self) -> Result<Option<Message>, NetError> {
        loop {
            if let Some(message) = self.take_frame()? {
                return Ok(Some(message));
            }
            let mut chunk = [0u8; 16 << 10];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(NetError::Protocol("the connection closed".into())),
                Ok(n) => self.input.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// A whole frame out of `input`, if one is there; a message when the
    /// frame completes one (control frames are answered here).
    fn take_frame(&mut self) -> Result<Option<Message>, NetError> {
        loop {
            let (Some(&first), Some(&second)) = (self.input.first(), self.input.get(1)) else { return Ok(None) };
            let fin = first & 0x80 != 0;
            let rsv = first & 0x70;
            let opcode = first & 0x0F;
            let masked = second & 0x80 != 0;
            let len_code = second & 0x7F;

            // RFC 6455 §5.2: RSV1/RSV2/RSV3 MUST be 0 when no extension was negotiated.
            if rsv != 0 {
                let _ = self.close(Some(1002), "");
                return Err(NetError::Protocol("WebSocket: non-zero RSV bits".into()));
            }
            // RFC 6455 §5.1: server-to-client frames MUST NOT be masked.
            if masked {
                let _ = self.close(Some(1002), "");
                return Err(NetError::Protocol("WebSocket: server sent masked frame".into()));
            }
            // RFC 6455 §5.2: reject unknown/reserved opcodes (3..=7, 11..=15).
            if !matches!(opcode, 0 | 1 | 2 | 8 | 9 | 10) {
                let _ = self.close(Some(1002), "");
                return Err(NetError::Protocol(format!("WebSocket: unknown opcode {opcode}")));
            }
            // RFC 6455 §5.5: control frames MUST NOT be fragmented and MUST have payload <= 125 bytes.
            if opcode >= 8 {
                if !fin {
                    let _ = self.close(Some(1002), "");
                    return Err(NetError::Protocol("WebSocket: fragmented control frame".into()));
                }
                if len_code > 125 {
                    let _ = self.close(Some(1002), "");
                    return Err(NetError::Protocol("WebSocket: control frame payload > 125 bytes".into()));
                }
            }

            let (length, at) = match len_code {
                126 => match self.input.get(2..4) {
                    Some(b) => (usize::from(u16::from_be_bytes([b[0], b[1]])), 4),
                    None => return Ok(None),
                },
                127 => match self.input.get(2..10) {
                    Some(b) => {
                        if b[0] & 0x80 != 0 {
                            let _ = self.close(Some(1002), "");
                            return Err(NetError::Protocol("WebSocket: 64-bit length MSB set".into()));
                        }
                        let raw = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                        (raw.min(usize::MAX as u64) as usize, 10)
                    }
                    None => return Ok(None),
                },
                n => (usize::from(n), 2),
            };
            if length > MAX_MESSAGE {
                let _ = self.close(Some(1009), "");
                return Err(NetError::Protocol("WebSocket: message too large".into()));
            }
            if self.input.len() < at + length {
                return Ok(None);
            }
            let payload: Vec<u8> = self.input[at..at + length].to_vec();
            self.input.drain(..at + length);

            match opcode {
                // Continuation of a fragmented message.
                0 => {
                    let Some((kind, mut bytes)) = self.partial.take() else {
                        let _ = self.close(Some(1002), "");
                        return Err(NetError::Protocol("WebSocket: a continuation of nothing".into()));
                    };
                    if bytes.len() + payload.len() > MAX_MESSAGE {
                        let _ = self.close(Some(1009), "");
                        return Err(NetError::Protocol("WebSocket: message too large".into()));
                    }
                    bytes.extend_from_slice(&payload);
                    if !fin {
                        self.partial = Some((kind, bytes));
                        continue;
                    }
                    if kind == 1 {
                        let text = match String::from_utf8(bytes) {
                            Ok(s) => s,
                            Err(_) => {
                                let _ = self.close(Some(1007), "");
                                return Err(NetError::Protocol("WebSocket: invalid UTF-8 in text frame".into()));
                            }
                        };
                        return Ok(Some(Message::Text(text)));
                    }
                    return Ok(Some(Message::Binary(bytes)));
                }
                // Start of a text or binary message.
                1 | 2 => {
                    if self.partial.is_some() {
                        let _ = self.close(Some(1002), "");
                        return Err(NetError::Protocol("WebSocket: data frame during fragmented message".into()));
                    }
                    if !fin {
                        self.partial = Some((opcode, payload));
                        continue;
                    }
                    if opcode == 1 {
                        let text = match String::from_utf8(payload) {
                            Ok(s) => s,
                            Err(_) => {
                                let _ = self.close(Some(1007), "");
                                return Err(NetError::Protocol("WebSocket: invalid UTF-8 in text frame".into()));
                            }
                        };
                        return Ok(Some(Message::Text(text)));
                    }
                    return Ok(Some(Message::Binary(payload)));
                }
                // Close frame (RFC 6455 §5.5.1, §7.4).
                8 => {
                    if payload.len() == 1 {
                        let _ = self.close(Some(1002), "");
                        return Err(NetError::Protocol("WebSocket: close frame with 1-byte payload".into()));
                    }
                    let (code, reason) = if payload.is_empty() {
                        (None, String::new())
                    } else {
                        let c = u16::from_be_bytes([payload[0], payload[1]]);
                        if !is_valid_wire_close_code(c) {
                            let _ = self.close(Some(1002), "");
                            return Err(NetError::Protocol(format!("WebSocket: invalid close code {c}")));
                        }
                        let r = match std::str::from_utf8(&payload[2..]) {
                            Ok(s) => s.to_string(),
                            Err(_) => {
                                let _ = self.close(Some(1007), "");
                                return Err(NetError::Protocol("WebSocket: invalid UTF-8 in close reason".into()));
                            }
                        };
                        (Some(c), r)
                    };
                    // Echo it, unless this answers ours (section 5.5.1).
                    let _ = self.close(code, "");
                    return Ok(Some(Message::Close(code, reason)));
                }
                // Ping frame: reply with Pong carrying identical payload.
                9 => {
                    if !self.closing {
                        self.frame(10, &payload)?;
                    }
                }
                // Pong frame: ignore.
                10 => {}
                _ => unreachable!(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    /// A server on 127.0.0.1 for one connection: it answers the handshake,
    /// then echoes text frames back (unmasked, as servers send), sends a
    /// fragmented binary message and a ping after the first, and answers
    /// a close.
    fn echo_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                s.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap().trim().to_string();
            assert!(head.contains("Origin: https://example.org\r\n") && head.contains("Sec-WebSocket-Protocol: chat, other\r\n") && head.starts_with("GET /socket?x=1 HTTP/1.1\r\n"));
            let accept = base64(&crate::sha::sha1(format!("{key}{GUID}").as_bytes()));
            write!(s, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: chat\r\n\r\n").unwrap();
            let mut first = true;
            loop {
                let mut h = [0u8; 2];
                if s.read_exact(&mut h).is_err() {
                    return;
                }
                assert!(h[1] & 0x80 != 0, "client frames are masked");
                let len = match h[1] & 0x7F {
                    126 => {
                        let mut l = [0u8; 2];
                        s.read_exact(&mut l).unwrap();
                        usize::from(u16::from_be_bytes(l))
                    }
                    n => usize::from(n),
                };
                let mut mask = [0u8; 4];
                s.read_exact(&mut mask).unwrap();
                let mut payload = vec![0u8; len];
                s.read_exact(&mut payload).unwrap();
                payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
                match h[0] & 0x0F {
                    1 => {
                        let mut out = vec![0x81];
                        if len < 126 {
                            out.push(len as u8);
                        } else {
                            out.push(126);
                            out.extend_from_slice(&(len as u16).to_be_bytes());
                        }
                        out.extend_from_slice(&payload);
                        if std::mem::take(&mut first) {
                            // A ping, then a binary message in two fragments.
                            out.extend_from_slice(&[0x89, 2, b'h', b'i', 0x02, 2, 1, 2, 0x80, 1, 3]);
                        }
                        s.write_all(&out).unwrap();
                    }
                    8 => {
                        s.write_all(&[0x88, 2, payload[0], payload[1]]).unwrap();
                        return;
                    }
                    10 => assert_eq!(payload, b"hi"),
                    _ => {}
                }
            }
        });
        port
    }

    #[test]
    fn handshake_messages_fragments_ping_and_close() {
        let port = echo_server();
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/socket?x=1")).unwrap();
        let mut ws = Client::new().websocket(&url, &["chat".to_string(), "other".to_string()], "https://example.org").unwrap();
        assert_eq!(ws.protocol, "chat");
        let next = |ws: &mut WebSocket| loop {
            if let Some(m) = ws.poll().unwrap() {
                return m;
            }
        };
        ws.send_text("hej").unwrap();
        assert_eq!(next(&mut ws), Message::Text("hej".into()));
        assert_eq!(next(&mut ws), Message::Binary(vec![1, 2, 3]));
        let long = "x".repeat(300);
        ws.send_text(&long).unwrap();
        assert_eq!(next(&mut ws), Message::Text(long));
        ws.close(Some(1000), "bye").unwrap();
        assert_eq!(next(&mut ws), Message::Close(Some(1000), String::new()));
    }

    /// With nothing from the server, `poll` comes back at once, so the
    /// owner can send in between (on Windows it used to wait the client's
    /// whole timeout: the short timeout went to a clone of the socket).
    #[test]
    fn poll_comes_back_when_nothing_arrives() {
        let port = echo_server();
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/socket?x=1")).unwrap();
        let mut ws = Client::new().websocket(&url, &["chat".to_string(), "other".to_string()], "https://example.org").unwrap();
        let start = std::time::Instant::now();
        assert_eq!(ws.poll().unwrap(), None);
        assert!(start.elapsed() < Duration::from_secs(2), "poll waited {:?}", start.elapsed());
    }

    #[test]
    fn a_refusal_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        });
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        assert!(matches!(Client::new().websocket(&url, &[], ""), Err(NetError::Protocol(e)) if e.contains("403")));
        assert!(matches!(Client::new().websocket(&Url::parse("https://example.org/").unwrap(), &[], ""), Err(NetError::UnsupportedScheme(_))));
    }

    #[test]
    fn handshake_rejects_crlf_injection_in_protocols_and_origin() {
        let target = Url::parse("ws://127.0.0.1:9/chat").unwrap();
        let client = Client::new();
        for bad_proto in [
            "",
            "chat\r\nEvil: injected",
            "chat\nEvil: injected",
            "chat\rEvil: injected",
            "chat\0null",
            "chat, other",
            "bad space",
            "bad:colon",
            "bad/slash",
            "bad;semi",
        ] {
            let err = client.websocket(&target, &[bad_proto.to_string()], "https://example.org").err().expect("must reject bad subprotocol");
            assert!(matches!(err, NetError::Protocol(_)), "unexpected error for {bad_proto:?}: {err}");
        }
        for bad_origin in [
            "https://example.org\r\nCookie: stolen=1",
            "https://example.org\nX-Injected: 1",
            "https://example.org\0",
            "https://example.org\x07",
        ] {
            let err = client.websocket(&target, &["chat".into()], bad_origin).err().expect("must reject bad origin");
            assert!(matches!(err, NetError::Protocol(_)), "unexpected error for {bad_origin:?}: {err}");
        }
        assert!(validate_handshake_params(&["chat".into(), "graphql-transport-ws".into(), "v1.0_beta".into()], "https://accounts.google.com").is_ok());
    }

    #[test]
    fn websocket_security_context_enforces_schemeful_samesite_and_sec_fetch_site() {
        let target = Url::parse("https://app.example.com/ws").unwrap();

        let (ctx, site) = websocket_security_context("https://app.example.com", &target);
        assert!(ctx.same_site && !ctx.navigation && ctx.safe_method);
        assert_eq!(site, "same-origin");

        let (ctx, site) = websocket_security_context("https://other.example.com", &target);
        assert!(ctx.same_site && !ctx.navigation);
        assert_eq!(site, "same-site");

        // Schemeful Same-Site: http -> https on the same domain is CROSS-SITE!
        let (ctx, site) = websocket_security_context("http://app.example.com", &target);
        assert!(!ctx.same_site && !ctx.navigation);
        assert_eq!(site, "cross-site");

        // Different site is cross-site.
        let (ctx, site) = websocket_security_context("https://evil.example", &target);
        assert!(!ctx.same_site && !ctx.navigation);
        assert_eq!(site, "cross-site");

        // Opaque "null" origin is cross-site.
        let (ctx, site) = websocket_security_context("null", &target);
        assert!(!ctx.same_site);
        assert_eq!(site, "cross-site");

        // Empty origin (browser-initiated) -> none.
        let (ctx, site) = websocket_security_context("", &target);
        assert!(ctx.same_site);
        assert_eq!(site, "none");
    }

    #[test]
    fn websocket_handshake_sends_httponly_same_site_and_blocks_cswsh_cross_site() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let cap_srv = captured.clone();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    s.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap();
                let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap().trim().to_string();
                cap_srv.lock().unwrap().push(head);
                let accept = base64(&crate::sha::sha1(format!("{key}{GUID}").as_bytes()));
                write!(s, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();
            }
        });

        let client = Client::new();
        let http_url = Url::parse(&format!("http://127.0.0.1:{port}/ws")).unwrap();
        {
            let mut jar = client.jar();
            let now = crate::date::now();
            jar.set(&http_url, "sid=secret; HttpOnly; SameSite=Strict", true, now);
            jar.set(&http_url, "lax=1; HttpOnly; SameSite=Lax", true, now);
        }

        let ws_url = Url::parse(&format!("ws://127.0.0.1:{port}/ws")).unwrap();
        // 1. Same-origin WebSocket: MUST send HttpOnly + SameSite=Strict/Lax cookies and Sec-Fetch-Site: same-origin.
        let _ws1 = client.websocket(&ws_url, &[], &format!("http://127.0.0.1:{port}")).unwrap();
        // 2. Cross-site WebSocket (CSWSH): MUST NOT send SameSite=Strict or SameSite=Lax cookies!
        let _ws2 = client.websocket(&ws_url, &[], "https://evil.example").unwrap();

        let heads = captured.lock().unwrap();
        assert!(heads[0].contains("Cookie: sid=secret; lax=1\r\n"), "same-site WS missing HttpOnly cookies: {}", heads[0]);
        assert!(heads[0].contains("Sec-Fetch-Site: same-origin\r\n"));
        assert!(heads[0].contains("Sec-Fetch-Mode: websocket\r\n"));
        assert!(heads[0].contains("Sec-Fetch-Dest: empty\r\n"));

        assert!(!heads[1].contains("Cookie:"), "cross-site WS leaked SameSite cookies (CSWSH!): {}", heads[1]);
        assert!(heads[1].contains("Sec-Fetch-Site: cross-site\r\n"));
        assert!(heads[1].contains("Sec-Fetch-Mode: websocket\r\n"));
        assert!(heads[1].contains("Sec-Fetch-Dest: empty\r\n"));
    }
}
