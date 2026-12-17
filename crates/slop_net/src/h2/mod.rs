//! HTTP/2 (RFC 9113) over a connection that negotiated `h2` with ALPN.
//!
//! This file has the frame layer; [`conn`] has [`Connection`], one HTTP/2
//! connection that many requests share at the same time, each on its own
//! stream.

#[cfg(test)]
mod client_tests;
pub(crate) mod conn;
pub(crate) mod hpack;
#[cfg(test)]
mod mux_tests;

pub(crate) use conn::Connection;

use crate::NetError;
use std::io::{self, Read};

pub(crate) const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

pub(crate) const DATA: u8 = 0x0;
pub(crate) const HEADERS: u8 = 0x1;
pub(crate) const RST_STREAM: u8 = 0x3;
pub(crate) const SETTINGS: u8 = 0x4;
pub(crate) const PUSH_PROMISE: u8 = 0x5;
pub(crate) const PING: u8 = 0x6;
pub(crate) const GOAWAY: u8 = 0x7;
pub(crate) const WINDOW_UPDATE: u8 = 0x8;
pub(crate) const CONTINUATION: u8 = 0x9;

pub(crate) const END_STREAM: u8 = 0x1;
pub(crate) const ACK: u8 = 0x1;
pub(crate) const END_HEADERS: u8 = 0x4;
pub(crate) const PADDED: u8 = 0x8;
pub(crate) const PRIORITY_FLAG: u8 = 0x20;

pub(crate) const SETTINGS_HEADER_TABLE_SIZE: u16 = 0x1;
pub(crate) const SETTINGS_ENABLE_PUSH: u16 = 0x2;
pub(crate) const SETTINGS_MAX_CONCURRENT_STREAMS: u16 = 0x3;
pub(crate) const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
pub(crate) const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;
pub(crate) const SETTINGS_MAX_HEADER_LIST_SIZE: u16 = 0x6;

// Error codes (RFC 9113 §7).
pub(crate) const NO_ERROR: u32 = 0x0;
pub(crate) const PROTOCOL_ERROR: u32 = 0x1;
pub(crate) const FLOW_CONTROL_ERROR: u32 = 0x3;
pub(crate) const REFUSED_STREAM: u32 = 0x7;
pub(crate) const CANCEL: u32 = 0x8;
pub(crate) const COMPRESSION_ERROR: u32 = 0x9;

/// Our receive window for the whole connection.
pub(crate) const CONN_WINDOW: u32 = 16 * 1024 * 1024;
/// Our receive window per stream (SETTINGS_INITIAL_WINDOW_SIZE). Smaller
/// than the connection's, so one big body cannot take all of it.
pub(crate) const STREAM_WINDOW: u32 = 6 * 1024 * 1024;
/// The largest frame we accept (our SETTINGS_MAX_FRAME_SIZE is the default).
pub(crate) const MAX_FRAME: usize = 16384;
/// Give credit back once this much has been consumed.
pub(crate) const WINDOW_REFILL: u32 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub kind: u8,
    pub flags: u8,
    pub stream: u32,
    pub payload: Vec<u8>,
}

/// Read one frame. Frames longer than `max_size` are a connection error.
pub(crate) fn read_frame<R: Read>(r: &mut R, max_size: usize) -> io::Result<Frame> {
    let mut head = [0u8; 9];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
    if len > max_size {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP/2 frame too large"));
    }
    let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7FFF_FFFF;
    let mut payload = vec![0; len];
    r.read_exact(&mut payload)?;
    Ok(Frame { kind: head[3], flags: head[4], stream, payload })
}

/// Append a frame to `out`.
pub(crate) fn write_frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    let len = payload.len() as u32;
    out.extend_from_slice(&len.to_be_bytes()[1..]);
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&(stream & 0x7FFF_FFFF).to_be_bytes());
    out.extend_from_slice(payload);
}

/// The payload of a DATA or HEADERS frame without its padding (and, for
/// HEADERS, without the priority fields).
pub(crate) fn frame_content(frame: &Frame) -> Result<&[u8], NetError> {
    let mut p = &frame.payload[..];
    let mut pad = 0;
    if frame.flags & PADDED != 0 {
        pad = *p.first().ok_or_else(|| protocol("empty padded frame"))? as usize;
        p = &p[1..];
    }
    if frame.kind == HEADERS && frame.flags & PRIORITY_FLAG != 0 {
        p = p.get(5..).ok_or_else(|| protocol("short HEADERS frame"))?;
    }
    if pad > p.len() {
        return Err(protocol("padding longer than the frame"));
    }
    Ok(&p[..p.len() - pad])
}

pub(crate) fn settings_payload(settings: &[(u16, u32)]) -> Vec<u8> {
    let mut p = Vec::new();
    for &(id, value) in settings {
        p.extend_from_slice(&id.to_be_bytes());
        p.extend_from_slice(&value.to_be_bytes());
    }
    p
}

pub(crate) fn protocol(msg: &str) -> NetError {
    NetError::Protocol(format!("HTTP/2: {msg}"))
}

/// How an exchange failed.
#[derive(Debug)]
pub(crate) enum H2Error {
    /// The server did not process the request (it went away first, or
    /// refused the stream): sending it again on another connection is safe.
    Retry(NetError),
    Fatal(NetError),
}

impl From<NetError> for H2Error {
    fn from(e: NetError) -> Self {
        H2Error::Fatal(e)
    }
}

/// HTTP/2 has no reason phrase; use the usual one so callers see the same
/// text as over HTTP/1.1.
pub(crate) fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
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
        410 => "Gone",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip() {
        let mut out = Vec::new();
        write_frame(&mut out, HEADERS, END_HEADERS | END_STREAM, 3, b"abc");
        assert_eq!(&out[..9], &[0, 0, 3, 1, 5, 0, 0, 0, 3]);
        let frame = read_frame(&mut &out[..], MAX_FRAME).unwrap();
        assert_eq!(frame, Frame { kind: HEADERS, flags: END_HEADERS | END_STREAM, stream: 3, payload: b"abc".to_vec() });
        // The reserved bit of the stream id is ignored.
        let raw = [0, 0, 0, 4, 0, 0x80, 0, 0, 0];
        assert_eq!(read_frame(&mut &raw[..], MAX_FRAME).unwrap().stream, 0);
        // Too long, or cut short.
        let big = [0, 0x40, 1, 0, 0, 0, 0, 0, 1];
        assert!(read_frame(&mut &big[..], MAX_FRAME).is_err());
        assert!(read_frame(&mut &out[..10], MAX_FRAME).is_err());
    }

    #[test]
    fn padding_and_priority() {
        let padded = Frame { kind: DATA, flags: PADDED, stream: 1, payload: vec![2, b'h', b'i', 0, 0] };
        assert_eq!(frame_content(&padded).unwrap(), b"hi");
        let headers = Frame { kind: HEADERS, flags: PADDED | PRIORITY_FLAG, stream: 1, payload: vec![1, 0, 0, 0, 0, 16, 0x82, 0] };
        assert_eq!(frame_content(&headers).unwrap(), &[0x82]);
        let bad = Frame { kind: DATA, flags: PADDED, stream: 1, payload: vec![5, b'x'] };
        assert!(frame_content(&bad).is_err());
    }
}
