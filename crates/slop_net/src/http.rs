//! HTTP/1.1 response parsing (RFC 9112).

use crate::NetError;
use std::io::{self, BufRead, Read};

const MAX_LINE: u64 = 64 * 1024;
const MAX_HEADERS: usize = 512;
const MAX_HEADER_BYTES: usize = 256 * 1024;
const MAX_INTERIM: usize = 32;
pub(crate) const MAX_BODY: usize = 256 * 1024 * 1024;

/// Header fields in arrival order. Names compare case-insensitively.
#[derive(Debug, Clone, Default)]
pub struct Headers {
    entries: Vec<(String, String)>,
}

impl Headers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.entries.push((name.into(), value.into()));
    }

    /// The first value for `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.entries.iter().filter(move |(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Replace every field called `name` with a single one.
    pub fn set(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into();
        self.remove(&name);
        self.entries.push((name, value.into()));
    }

    /// Remove every field called `name`; true if there was one.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.entries.len() != before
    }

    /// Keep only the fields whose name `keep` accepts.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|(n, _)| keep(n));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub(crate) struct RawResponse {
    pub status: u16,
    pub reason: String,
    pub headers: Headers,
    pub body: Vec<u8>,
    /// The whole body arrived as framed (not cut short by the peer).
    pub complete: bool,
    /// The message ended at a known boundary and neither side asked to close,
    /// so the connection can carry another request.
    pub reusable: bool,
}

fn protocol(msg: &str) -> NetError {
    NetError::Protocol(msg.to_string())
}

/// Servers often close TLS connections without `close_notify`; treat that as EOF.
fn is_eof(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::UnexpectedEof
}

/// Does a comma-separated header (`Connection`, `Transfer-Encoding`) list `token`?
pub(crate) fn has_token(headers: &Headers, name: &str, token: &str) -> bool {
    headers.get_all(name).any(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
}

/// Parsed HTTP response status line and headers, before reading the body.
pub(crate) struct ResponseHead {
    pub status: u16,
    pub reason: String,
    pub headers: Headers,
    pub http11: bool,
}

/// Read an HTTP/1.x status line and headers, skipping 1xx interim responses (except 101).
pub(crate) fn read_response_head<R: BufRead>(r: &mut R) -> Result<ResponseHead, NetError> {
    let mut skipped = 0;
    loop {
        let line = read_line(r)?.ok_or_else(|| protocol("connection closed before a response arrived"))?;
        skipped += 1;
        if skipped > MAX_INTERIM {
            return Err(protocol("too many interim responses"));
        }
        if line.is_empty() {
            continue; // tolerate stray blank lines before the status line
        }
        let (http11, status, reason) = parse_status_line(&line)?;
        let (headers, _) = read_headers(r)?;
        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        return Ok(ResponseHead { status, reason, headers, http11 });
    }
}

/// Incremental reader for HTTP/1.1 `Transfer-Encoding: chunked` bodies.
/// Yields bytes from each chunk immediately as they arrive.
pub(crate) struct ChunkedReader<R> {
    inner: R,
    remaining: usize,
    need_crlf: bool,
    done: bool,
}

impl<R: BufRead> ChunkedReader<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self { inner, remaining: 0, need_crlf: false, done: false }
    }

    pub(crate) fn is_done(&self) -> bool {
        self.done
    }

    pub(crate) fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: BufRead> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        while self.remaining == 0 {
            if self.need_crlf {
                self.need_crlf = false;
                let _ = read_line(&mut self.inner).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            }
            let Some(line) = read_line(&mut self.inner).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))? else {
                self.done = true;
                return Ok(0);
            };
            let size_str = line.split(';').next().unwrap_or("").trim();
            if size_str.is_empty() {
                continue;
            }
            if !size_str.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"));
            }
            let size = usize::from_str_radix(size_str, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
            if size == 0 {
                let _ = read_headers(&mut self.inner);
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
            self.need_crlf = true;
        }
        let want = buf.len().min(self.remaining);
        match self.inner.read(&mut buf[..want]) {
            Ok(0) => {
                self.done = true;
                Ok(0)
            }
            Ok(n) => {
                self.remaining -= n;
                Ok(n)
            }
            Err(e) if is_eof(&e) => {
                self.done = true;
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}

/// Read one response. `head` says the request was a HEAD, whose response
/// carries headers describing a body that is never sent.
pub(crate) fn read_response<R: BufRead>(r: &mut R, head: bool) -> Result<RawResponse, NetError> {
    let ResponseHead { http11, status, reason, headers } = read_response_head(r)?;

    let chunked = has_token(&headers, "transfer-encoding", "chunked");
    // (body, complete, ends at a boundary we can see)
    let (body, complete, delimited) = if status == 101 {
        (Vec::new(), true, false)
    } else if head || status == 204 || status == 304 {
        (Vec::new(), true, true)
    } else if chunked {
        let (body, complete) = read_chunked(r)?;
        (body, complete, true)
    } else if let Some(len) = content_length(&headers)? {
        if len > MAX_BODY {
            return Err(protocol("response body too large"));
        }
        let body = read_up_to(r, len)?;
        let complete = body.len() == len;
        (body, complete, true)
    } else {
        let body = read_up_to(r, MAX_BODY + 1)?;
        if body.len() > MAX_BODY {
            return Err(protocol("response body too large"));
        }
        (body, true, false)
    };

    let keep_alive = if has_token(&headers, "connection", "close") {
        false
    } else {
        http11 || has_token(&headers, "connection", "keep-alive")
    };
    let reusable = complete && delimited && keep_alive;
    Ok(RawResponse { status, reason, headers, body, complete, reusable })
}

/// The agreed `Content-Length`, if any. Conflicting values are an error
/// (RFC 9112 §6.3); repeated identical ones are tolerated.
pub(crate) fn content_length(headers: &Headers) -> Result<Option<usize>, NetError> {
    let mut length = None;
    for value in headers.get_all("content-length").flat_map(|v| v.split(',')) {
        let value = value.trim();
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(protocol("invalid Content-Length"));
        }
        // Too many digits to fit is certainly too large.
        let n: usize = value.parse().unwrap_or(usize::MAX);
        if length.is_some_and(|l| l != n) {
            return Err(protocol("conflicting Content-Length values"));
        }
        length = Some(n);
    }
    Ok(length)
}

fn parse_status_line(line: &str) -> Result<(bool, u16, String), NetError> {
    let (version, rest) = line.split_once(' ').ok_or_else(|| protocol("malformed status line"))?;
    if !version.starts_with("HTTP/") {
        let shown: String = line.chars().take(60).collect();
        return Err(NetError::Protocol(format!("not an HTTP response: {shown}")));
    }
    // HTTP/1.0 connections close by default; anything later persists.
    let http11 = version != "HTTP/1.0" && version != "HTTP/0.9";
    let rest = rest.trim_start();
    let code = rest.get(..3).ok_or_else(|| protocol("malformed status code"))?;
    if !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(protocol("malformed status code"));
    }
    let status: u16 = code.parse().map_err(|_| protocol("malformed status code"))?;
    Ok((http11, status, rest[3..].trim().to_string()))
}

/// One line without its CRLF, decoded as Latin-1. `None` at end of stream.
fn read_line<R: BufRead>(r: &mut R) -> Result<Option<String>, NetError> {
    let mut buf = Vec::new();
    match (&mut *r).take(MAX_LINE).read_until(b'\n', &mut buf) {
        Ok(_) => {}
        Err(e) if is_eof(&e) => {}
        Err(e) => return Err(e.into()),
    }
    if buf.is_empty() {
        return Ok(None);
    }
    if buf.len() as u64 >= MAX_LINE && buf.last() != Some(&b'\n') {
        return Err(protocol("header line too long"));
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    Ok(Some(buf.iter().map(|&b| b as char).collect()))
}

/// Header fields up to the blank line. The flag is false if the stream ended
/// before that blank line.
fn read_headers<R: BufRead>(r: &mut R) -> Result<(Headers, bool), NetError> {
    let mut headers = Headers::new();
    let mut total = 0;
    while let Some(line) = read_line(r)? {
        if line.is_empty() {
            return Ok((headers, true));
        }
        total += line.len();
        if headers.entries.len() >= MAX_HEADERS || total > MAX_HEADER_BYTES {
            return Err(protocol("too many header fields"));
        }
        if line.contains('\0') {
            return Err(protocol("null byte in header"));
        }
        if line.starts_with([' ', '\t']) {
            // Obsolete line folding: continue the previous value.
            if let Some((_, value)) = headers.entries.last_mut() {
                value.push(' ');
                value.push_str(line.trim_matches([' ', '\t']));
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push(name.trim_matches([' ', '\t']), value.trim_matches([' ', '\t']));
        }
    }
    Ok((headers, false))
}

/// The decoded body, and whether the terminating chunk and trailers were seen.
fn read_chunked<R: BufRead>(r: &mut R) -> Result<(Vec<u8>, bool), NetError> {
    let mut body = Vec::new();
    let mut blank = 0;
    while let Some(line) = read_line(r)? {
        let size_str = line.split(';').next().unwrap_or("").trim();
        if size_str.is_empty() {
            blank += 1;
            if blank > 2 {
                return Err(protocol("invalid chunk size"));
            }
            continue;
        }
        blank = 0;
        if !size_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(protocol("invalid chunk size"));
        }
        let size = usize::from_str_radix(size_str, 16).map_err(|_| protocol("invalid chunk size"))?;
        if size == 0 {
            let (_, terminated) = read_headers(r)?; // trailer fields, ignored
            return Ok((body, terminated));
        }
        if size > MAX_BODY || body.len() + size > MAX_BODY {
            return Err(protocol("response body too large"));
        }
        let chunk = read_up_to(r, size)?;
        let truncated = chunk.len() < size;
        body.extend_from_slice(&chunk);
        if truncated {
            break;
        }
        read_line(r)?; // the CRLF after the chunk data
    }
    Ok((body, false))
}

/// Read up to `limit` bytes, stopping quietly at end of stream.
fn read_up_to<R: BufRead>(r: &mut R, limit: usize) -> Result<Vec<u8>, NetError> {
    let mut buf = Vec::new();
    match (&mut *r).take(limit as u64).read_to_end(&mut buf) {
        Ok(_) => Ok(buf),
        Err(e) if is_eof(&e) => Ok(buf),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn parse(raw: &str) -> RawResponse {
        read_response(&mut Cursor::new(raw.as_bytes().to_vec()), false).unwrap()
    }

    #[test]
    fn content_length() {
        let r = parse("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\n\r\nhelloEXTRA");
        assert_eq!(r.status, 200);
        assert_eq!(r.reason, "OK");
        assert_eq!(r.headers.get("CONTENT-TYPE"), Some("text/html"));
        assert_eq!(r.body, b"hello");
    }

    #[test]
    fn chunked() {
        let r = parse(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n6;ext=1\r\npedia \r\nE\r\nin \r\n\r\nchunks.\r\n0\r\nX-Trailer: y\r\n\r\n",
        );
        assert_eq!(String::from_utf8(r.body).unwrap(), "Wikipedia in \r\n\r\nchunks.");
    }

    #[test]
    fn until_close_and_continue() {
        let r = parse("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.0 404 Not Found\nX: a\n  b\n\nbody");
        assert_eq!(r.status, 404);
        assert_eq!(r.headers.get("x"), Some("a b"));
        assert_eq!(r.body, b"body");
    }

    #[test]
    fn reusability() {
        assert!(parse("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi").reusable);
        assert!(parse("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n").reusable);
        assert!(parse("HTTP/1.0 200 OK\r\nConnection: Keep-Alive\r\nContent-Length: 2\r\n\r\nhi").reusable);
        assert!(parse("HTTP/1.1 204 No Content\r\n\r\n").reusable);
        // Closed by request, by HTTP/1.0 default, by framing, or cut short.
        assert!(!parse("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nhi").reusable);
        assert!(!parse("HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nhi").reusable);
        assert!(!parse("HTTP/1.1 200 OK\r\n\r\nhi").reusable);
        let cut = parse("HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nhi");
        assert!(!cut.reusable && !cut.complete);
        let cut = parse("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n");
        assert!(!cut.reusable && !cut.complete);
        assert_eq!(cut.body, b"hi");
    }

    #[test]
    fn head_has_no_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHTTP/1.1 200 OK\r\n".to_vec();
        let r = read_response(&mut Cursor::new(raw), true).unwrap();
        assert!(r.body.is_empty() && r.reusable);
    }

    #[test]
    fn malformed_input_is_an_error() {
        let bad = |raw: &str| read_response(&mut Cursor::new(raw.as_bytes().to_vec()), false).is_err();
        assert!(bad(""));
        assert!(bad("SSH-2.0-OpenSSH\r\n"));
        assert!(bad("HTTP/1.1 2x0 OK\r\n\r\n"));
        assert!(bad("HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab"));
        assert!(bad("HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\nab"));
        assert!(bad("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n"));
        assert!(bad("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffffffff\r\n"));
        assert!(bad(&"HTTP/1.1 100 Continue\r\n\r\n".repeat(100)));
    }

    #[test]
    fn no_body_for_304() {
        let r = parse("HTTP/1.1 304 Not Modified\r\nContent-Length: 10\r\n\r\n");
        assert!(r.body.is_empty());
    }

    #[test]
    fn header_value_null_byte_and_ows_trimming() {
        // NUL byte in header line must be rejected as a protocol error (Fetch §2.2.2).
        let raw = b"HTTP/1.1 200 OK\r\nX-Bad: a\x00b\r\nContent-Length: 0\r\n\r\n".to_vec();
        assert!(read_response(&mut Cursor::new(raw), false).is_err());

        // Only SP and HTAB are trimmed; VT (\x0b) and FF (\x0c) must be preserved for header combining.
        let r = parse("HTTP/1.1 200 OK\r\nHeya:\r\nHeya: \x0b\x0c \r\nHeya: 1\r\nHeya:\r\nHeya:\r\nHeya: 2\r\nContent-Length: 0\r\n\r\n");
        let combined = r.headers.get_all("heya").collect::<Vec<_>>().join(", ");
        assert_eq!(combined, ", \x0b\x0c, 1, , , 2");
    }
}
