//! HTTP/3 Framing, Control Streams, and Client (RFC 9114).

use crate::QuicError;
use crate::conn::{QuicConn, QuicState, WakeHandle};
use crate::frame::Frame;
use crate::qpack::{Header, QpackDecoder, encode_headers};
use crate::stream::is_bidi;
use crate::transport_params::TransportParams;
use crate::varint::{decode_varint, encode_varint};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

// HTTP/3 Unidirectional Stream Types (RFC 9114 §6.2, RFC 9204 §4.2)
pub const UNI_CONTROL: u64 = 0x00;
pub const UNI_PUSH: u64 = 0x01;
pub const UNI_QPACK_ENCODER: u64 = 0x02;
pub const UNI_QPACK_DECODER: u64 = 0x03;

// HTTP/3 Frame Types (RFC 9114 §7.2)
pub const FRAME_DATA: u64 = 0x00;
pub const FRAME_HEADERS: u64 = 0x01;
pub const FRAME_CANCEL_PUSH: u64 = 0x03;
pub const FRAME_SETTINGS: u64 = 0x04;
pub const FRAME_PUSH_PROMISE: u64 = 0x05;
pub const FRAME_GOAWAY: u64 = 0x07;
pub const FRAME_MAX_PUSH_ID: u64 = 0x0d;

// HTTP/3 SETTINGS Identifiers (RFC 9114 §7.2.4.1, RFC 9204 §5)
pub const SETTING_QPACK_MAX_TABLE_CAPACITY: u64 = 0x01;
pub const SETTING_MAX_FIELD_SECTION_SIZE: u64 = 0x06;
pub const SETTING_QPACK_BLOCKED_STREAMS: u64 = 0x07;

/// Decoded HTTP/3 frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum H3Frame {
    Data(Vec<u8>),
    Headers(Vec<u8>),
    Settings(Vec<(u64, u64)>),
    Goaway(u64),
    Unknown(u64, Vec<u8>),
}

/// Encode one HTTP/3 frame (`Type (i)`, `Length (i)`, `Payload`).
pub fn encode_h3_frame(frame_type: u64, payload: &[u8], out: &mut Vec<u8>) {
    encode_varint(frame_type, out);
    encode_varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

/// Encode an HTTP/3 `SETTINGS` frame.
pub fn encode_settings(settings: &[(u64, u64)]) -> Vec<u8> {
    let mut payload = Vec::new();
    for &(id, val) in settings {
        encode_varint(id, &mut payload);
        encode_varint(val, &mut payload);
    }
    let mut out = Vec::new();
    encode_h3_frame(FRAME_SETTINGS, &payload, &mut out);
    out
}

/// Try decoding one complete HTTP/3 frame from `buf`.
/// Returns `Ok(Some((frame, bytes_consumed)))`, `Ok(None)` if incomplete, or `Err` on malformed frame.
pub fn decode_h3_frame(buf: &[u8]) -> Result<Option<(H3Frame, usize)>, QuicError> {
    if buf.is_empty() {
        return Ok(None);
    }
    let (ty, n1) = match decode_varint(buf) {
        Ok(v) => v,
        Err(QuicError::UnexpectedEof) => return Ok(None),
        Err(e) => return Err(e),
    };
    let (len, n2) = match decode_varint(&buf[n1..]) {
        Ok(v) => v,
        Err(QuicError::UnexpectedEof) => return Ok(None),
        Err(e) => return Err(e),
    };
    let header_len = n1 + n2;
    let payload_len = len as usize;
    let total = match header_len.checked_add(payload_len) {
        Some(t) => t,
        None => return Err(QuicError::H3("HTTP/3 frame length overflow".into())),
    };
    if buf.len() < total {
        return Ok(None);
    }
    let payload = &buf[header_len..total];
    let frame = match ty {
        FRAME_DATA => H3Frame::Data(payload.to_vec()),
        FRAME_HEADERS => H3Frame::Headers(payload.to_vec()),
        FRAME_SETTINGS => {
            let mut settings = Vec::new();
            let mut off = 0;
            while off < payload.len() {
                let (k, nk) = decode_varint(&payload[off..])?;
                off += nk;
                let (v, nv) = decode_varint(&payload[off..])?;
                off += nv;
                settings.push((k, v));
            }
            H3Frame::Settings(settings)
        }
        FRAME_GOAWAY => {
            let (id, _) = decode_varint(payload)?;
            H3Frame::Goaway(id)
        }
        other => H3Frame::Unknown(other, payload.to_vec()),
    };
    Ok(Some((frame, total)))
}

/// Encode an HTTP/3 request (`HEADERS` + optional `DATA` frame) into wire bytes.
pub fn encode_request_bytes(
    method: &str,
    scheme: &str,
    authority: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Vec<u8> {
    let mut hdr_list: Vec<(&str, &[u8])> = Vec::with_capacity(4 + extra_headers.len());
    hdr_list.push((":method", method.as_bytes()));
    hdr_list.push((":scheme", scheme.as_bytes()));
    hdr_list.push((":authority", authority.as_bytes()));
    hdr_list.push((":path", path.as_bytes()));
    // Lowercase header names per RFC 9114 §4.2, skipping connection-specific headers.
    let lowered: Vec<(String, &[u8])> = extra_headers
        .iter()
        .filter_map(|&(k, v)| {
            let lk = k.to_ascii_lowercase();
            if matches!(
                lk.as_str(),
                "connection"
                    | "keep-alive"
                    | "proxy-connection"
                    | "transfer-encoding"
                    | "upgrade"
                    | "host"
            ) {
                None
            } else {
                Some((lk, v.as_bytes()))
            }
        })
        .collect();
    for (k, v) in &lowered {
        hdr_list.push((k.as_str(), *v));
    }

    let qpack_block = encode_headers(&hdr_list);
    let mut req_bytes = Vec::with_capacity(qpack_block.len() + 16 + body.map_or(0, |b| b.len() + 16));
    encode_h3_frame(FRAME_HEADERS, &qpack_block, &mut req_bytes);
    if let Some(b) = body {
        if !b.is_empty() {
            encode_h3_frame(FRAME_DATA, b, &mut req_bytes);
        }
    }
    req_bytes
}

/// Incremental per-stream HTTP/3 response decoder.
/// Streams `DATA` frame payloads directly into `body` without buffering whole multi-MB frames.
pub(crate) struct H3StreamDecoder {
    raw_buf: Vec<u8>,
    data_remaining: usize,
    skip_remaining: usize,
    status: Option<u16>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl H3StreamDecoder {
    pub(crate) fn new() -> Self {
        Self {
            raw_buf: Vec::new(),
            data_remaining: 0,
            skip_remaining: 0,
            status: None,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub(crate) fn feed(&mut self, chunk: &[u8], qpack: &mut QpackDecoder) -> Result<(), QuicError> {
        let mut slice = chunk;

        // Fast path: if we are currently inside a DATA payload and raw_buf is empty, copy directly!
        if self.raw_buf.is_empty() && self.data_remaining > 0 && !slice.is_empty() {
            let take = slice.len().min(self.data_remaining);
            self.body.extend_from_slice(&slice[..take]);
            self.data_remaining -= take;
            slice = &slice[take..];
        }
        if self.raw_buf.is_empty() && self.skip_remaining > 0 && !slice.is_empty() {
            let take = slice.len().min(self.skip_remaining);
            self.skip_remaining -= take;
            slice = &slice[take..];
        }
        if !slice.is_empty() {
            self.raw_buf.extend_from_slice(slice);
        }

        loop {
            if self.data_remaining > 0 {
                if self.raw_buf.is_empty() {
                    break;
                }
                let take = self.raw_buf.len().min(self.data_remaining);
                self.body.extend_from_slice(&self.raw_buf[..take]);
                self.raw_buf.drain(..take);
                self.data_remaining -= take;
                continue;
            }
            if self.skip_remaining > 0 {
                if self.raw_buf.is_empty() {
                    break;
                }
                let take = self.raw_buf.len().min(self.skip_remaining);
                self.raw_buf.drain(..take);
                self.skip_remaining -= take;
                continue;
            }
            if self.raw_buf.is_empty() {
                break;
            }

            let (ty, n1) = match decode_varint(&self.raw_buf) {
                Ok(v) => v,
                Err(QuicError::UnexpectedEof) => break,
                Err(e) => return Err(e),
            };
            let (len, n2) = match decode_varint(&self.raw_buf[n1..]) {
                Ok(v) => v,
                Err(QuicError::UnexpectedEof) => break,
                Err(e) => return Err(e),
            };
            let header_len = n1 + n2;
            let payload_len = usize::try_from(len)
                .map_err(|_| QuicError::H3("HTTP/3 frame length overflow".into()))?;

            match ty {
                FRAME_DATA => {
                    self.raw_buf.drain(..header_len);
                    self.data_remaining = payload_len;
                }
                FRAME_HEADERS => {
                    let total = header_len
                        .checked_add(payload_len)
                        .ok_or_else(|| QuicError::H3("HTTP/3 frame length overflow".into()))?;
                    if self.raw_buf.len() < total {
                        break;
                    }
                    let decoded: Vec<Header> = qpack.decode(&self.raw_buf[header_len..total])?;
                    self.raw_buf.drain(..total);

                    let mut frame_status = None;
                    let mut frame_headers = Vec::new();
                    for (name, val) in decoded {
                        let ns = String::from_utf8_lossy(&name).into_owned();
                        let vs = String::from_utf8_lossy(&val).into_owned();
                        if ns == ":status" {
                            frame_status = vs.parse::<u16>().ok();
                        } else if !ns.starts_with(':') {
                            frame_headers.push((ns, vs));
                        }
                    }
                    if let Some(code) = frame_status {
                        // Skip 1xx interim responses (100 Continue, 103 Early Hints); keep final status.
                        if !(100..200).contains(&code) {
                            self.status = Some(code);
                            self.headers = frame_headers;
                        }
                    }
                }
                _ => {
                    // Ignore unknown/GREASE frames per RFC 9114 §9 without buffering huge payloads.
                    self.raw_buf.drain(..header_len);
                    self.skip_remaining = payload_len;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<H3Response, QuicError> {
        let status = self
            .status
            .ok_or_else(|| QuicError::H3("HTTP/3 response missing :status".into()))?;
        Ok(H3Response {
            status,
            headers: self.headers,
            body: self.body,
        })
    }
}

/// Response head returned immediately once HTTP/3 `HEADERS` arrive (for streaming responses).
#[derive(Clone, Debug)]
pub struct H3ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

/// Completed HTTP/3 response.
#[derive(Clone, Debug)]
pub struct H3Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

enum PeerUniKind {
    Unknown,
    Control,
    QpackEncoder,
    QpackDecoder,
    Ignored,
}

struct PeerUniStream {
    kind: PeerUniKind,
    buf: Vec<u8>,
}

/// Persistent HTTP/3 connection over a [`QuicConn`].
pub struct H3Conn {
    pub quic: QuicConn,
    qpack: QpackDecoder,
    peer_uni: HashMap<u64, PeerUniStream>,
    pub peer_goaway: Option<u64>,
    pub peer_settings_received: bool,
}

/// Write the HTTP/3 client unidirectional preface (Control + SETTINGS, QPACK Encoder, QPACK Decoder).
fn write_client_preface(state: &mut QuicState) -> Result<(), QuicError> {
    // 1. Control stream (type 0x00) + SETTINGS frame (RFC 9114 §6.2.1).
    let ctrl_id = state.open_uni_stream();
    let mut ctrl_bytes = Vec::new();
    encode_varint(UNI_CONTROL, &mut ctrl_bytes);
    ctrl_bytes.extend_from_slice(&encode_settings(&[
        (SETTING_QPACK_MAX_TABLE_CAPACITY, 0),
        (SETTING_QPACK_BLOCKED_STREAMS, 0),
        (SETTING_MAX_FIELD_SECTION_SIZE, 256 * 1024),
    ]));
    state.stream_write(ctrl_id, &ctrl_bytes, false)?;

    // 2. QPACK Encoder stream (type 0x02) & Decoder stream (type 0x03).
    let enc_id = state.open_uni_stream();
    let mut enc_b = Vec::new();
    encode_varint(UNI_QPACK_ENCODER, &mut enc_b);
    state.stream_write(enc_id, &enc_b, false)?;

    let dec_id = state.open_uni_stream();
    let mut dec_b = Vec::new();
    encode_varint(UNI_QPACK_DECODER, &mut dec_b);
    state.stream_write(dec_id, &dec_b, false)?;
    Ok(())
}

impl H3Conn {
    /// Connect to `peer` (`server_name`) over QUIC v1 with ALPN `h3` and open HTTP/3 control streams.
    pub fn connect(
        peer: SocketAddr,
        server_name: &str,
        tls_config: Arc<rustls::ClientConfig>,
        timeout: Duration,
    ) -> Result<Self, QuicError> {
        Self::connect_with_0rtt(peer, server_name, tls_config, None, timeout)
    }

    /// Connect with optional remembered peer [`TransportParams`] so the HTTP/3 client preface can
    /// ride in QUIC 0-RTT Flight 1 when `rustls` has a cached TLS 1.3 early-data session ticket.
    pub fn connect_with_0rtt(
        peer: SocketAddr,
        server_name: &str,
        tls_config: Arc<rustls::ClientConfig>,
        remembered_peer_params: Option<TransportParams>,
        timeout: Duration,
    ) -> Result<Self, QuicError> {
        let mut preface_sent_in_0rtt = false;
        let quic = QuicConn::connect_with_0rtt(
            peer,
            server_name,
            &[b"h3"],
            tls_config,
            remembered_peer_params,
            timeout,
            |state| {
                write_client_preface(state)?;
                preface_sent_in_0rtt = true;
                Ok(())
            },
        )?;
        if quic.state.negotiated_alpn() != Some(b"h3") {
            return Err(QuicError::H3(format!(
                "server did not negotiate h3 ALPN (got {:?})",
                quic.state.negotiated_alpn()
            )));
        }
        let mut h3 = Self {
            quic,
            qpack: QpackDecoder::new(0),
            peer_uni: HashMap::new(),
            peer_goaway: None,
            peer_settings_received: false,
        };
        if !preface_sent_in_0rtt {
            h3.send_client_preface()?;
        }
        Ok(h3)
    }

    fn send_client_preface(&mut self) -> Result<(), QuicError> {
        write_client_preface(&mut self.quic.state)?;
        self.quic.flush()?;
        Ok(())
    }

    /// Process any incoming server unidirectional streams (Control, QPACK Encoder/Decoder, GREASE).
    fn poll_peer_uni(&mut self) -> Result<(), QuicError> {
        let uni_ids: Vec<u64> = self
            .quic
            .state
            .streams
            .keys()
            .copied()
            .filter(|&id| !is_bidi(id) && (id & 0x01) == 1)
            .collect();

        for id in uni_ids {
            if let Some(chunk) = self.quic.state.stream_read(id) {
                let entry = self.peer_uni.entry(id).or_insert(PeerUniStream {
                    kind: PeerUniKind::Unknown,
                    buf: Vec::new(),
                });
                entry.buf.extend_from_slice(&chunk);
            }
        }

        let ids: Vec<u64> = self.peer_uni.keys().copied().collect();
        for id in ids {
            let entry = self.peer_uni.get_mut(&id).unwrap();
            if matches!(entry.kind, PeerUniKind::Unknown) {
                if let Ok((ty, n)) = decode_varint(&entry.buf) {
                    entry.buf.drain(..n);
                    entry.kind = match ty {
                        UNI_CONTROL => PeerUniKind::Control,
                        UNI_QPACK_ENCODER => PeerUniKind::QpackEncoder,
                        UNI_QPACK_DECODER => PeerUniKind::QpackDecoder,
                        _ => PeerUniKind::Ignored,
                    };
                } else {
                    continue;
                }
            }
            match entry.kind {
                PeerUniKind::Control => {
                    while let Some((frame, n)) = decode_h3_frame(&entry.buf)? {
                        entry.buf.drain(..n);
                        match frame {
                            H3Frame::Settings(_) => {
                                self.peer_settings_received = true;
                            }
                            H3Frame::Goaway(sid) => {
                                self.peer_goaway = Some(sid);
                            }
                            _ => {}
                        }
                    }
                }
                PeerUniKind::QpackEncoder => {
                    let consumed = self.qpack.process_encoder_stream(&entry.buf)?;
                    if consumed > 0 {
                        entry.buf.drain(..consumed);
                    }
                }
                PeerUniKind::QpackDecoder | PeerUniKind::Ignored => {
                    entry.buf.clear();
                }
                PeerUniKind::Unknown => {}
            }
        }
        Ok(())
    }

    pub fn is_usable(&self) -> bool {
        !self.quic.state.closed && self.peer_goaway.is_none()
    }

    /// Execute one HTTP/3 request and read the full response (status, headers, body).
    pub fn request(
        &mut self,
        method: &str,
        scheme: &str,
        authority: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<H3Response, QuicError> {
        let stream_id = self.quic.state.open_bidi_stream();
        let req_bytes = encode_request_bytes(method, scheme, authority, path, extra_headers, body);
        self.quic.state.stream_write(stream_id, &req_bytes, true)?;
        self.quic.flush()?;

        let deadline = Instant::now() + timeout;
        let mut decoder = H3StreamDecoder::new();

        loop {
            self.poll_peer_uni()?;
            if let Some(chunk) = self.quic.state.stream_read(stream_id) {
                decoder.feed(&chunk, &mut self.qpack)?;
            }

            if self.quic.state.stream_is_finished(stream_id) {
                let reset_err = self
                    .quic
                    .state
                    .streams
                    .get(&stream_id)
                    .and_then(|st| st.reset_error);
                self.quic.state.remove_stream(stream_id);
                if let Some(err) = reset_err {
                    return Err(QuicError::H3(format!(
                        "HTTP/3 stream {stream_id} reset by peer (0x{err:x})"
                    )));
                }
                break;
            }
            if self.quic.state.closed {
                self.quic.state.remove_stream(stream_id);
                if decoder.status.is_some() {
                    break;
                }
                return Err(QuicError::Protocol(
                    self.quic
                        .state
                        .close_reason
                        .clone()
                        .unwrap_or_else(|| "connection closed before response".into()),
                ));
            }
            if Instant::now() >= deadline {
                self.quic.state.remove_stream(stream_id);
                return Err(QuicError::Timeout);
            }
            self.quic.step(deadline)?;
        }

        decoder.finish()
    }

    pub fn close(&mut self) {
        self.quic.close(true, 0x0100, "done"); // H3_NO_ERROR = 0x0100
    }
}

const H3_REQUEST_CANCELLED: u64 = 0x010c;
const DEFAULT_SESSION_IDLE: Duration = Duration::from_secs(25);
const STREAM_CHANNEL_CAPACITY: usize = 64;
const UNASSIGNED_STREAM_ID: u64 = u64::MAX;

/// Cancellation handle for an active streaming HTTP/3 request.
/// Calling [`H3StreamCancel::cancel`] sends `STOP_SENDING` + `RESET_STREAM` (`H3_REQUEST_CANCELLED`)
/// on just that stream without interrupting sibling multiplexed streams on the same QUIC connection.
#[derive(Clone)]
pub struct H3StreamCancel {
    tx: Arc<Mutex<mpsc::Sender<SessionCmd>>>,
    wake: Arc<WakeHandle>,
    stream_id: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
}

impl H3StreamCancel {
    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::AcqRel) {
            let sid = self.stream_id.load(Ordering::Acquire);
            if sid != UNASSIGNED_STREAM_ID {
                if let Ok(g) = self.tx.lock() {
                    let _ = g.send(SessionCmd::CancelStream(sid));
                }
                self.wake.wake();
            }
        }
    }
}

/// Incremental `std::io::Read` body reader for a streaming HTTP/3 response.
/// Automatically cancels the underlying QUIC stream if dropped before EOF.
pub struct H3BodyReader {
    rx: mpsc::Receiver<Result<Vec<u8>, QuicError>>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    cancel: H3StreamCancel,
    backpressured: Arc<AtomicBool>,
    wake: Arc<WakeHandle>,
}

impl io::Read for H3BodyReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos < self.buf.len() {
            let n = out.len().min(self.buf.len() - self.pos);
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            if self.pos == self.buf.len() {
                self.buf.clear();
                self.pos = 0;
            }
            return Ok(n);
        }
        if self.eof {
            return Ok(0);
        }
        loop {
            match self.rx.recv() {
                Ok(Ok(chunk)) => {
                    if self.backpressured.swap(false, Ordering::AcqRel) {
                        self.wake.wake();
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    let n = out.len().min(chunk.len());
                    out[..n].copy_from_slice(&chunk[..n]);
                    if n < chunk.len() {
                        self.buf = chunk;
                        self.pos = n;
                    }
                    return Ok(n);
                }
                Ok(Err(e)) => {
                    self.eof = true;
                    return Err(io::Error::new(io::ErrorKind::Other, e.to_string()));
                }
                Err(_) => {
                    self.eof = true;
                    return Ok(0);
                }
            }
        }
    }
}

impl Drop for H3BodyReader {
    fn drop(&mut self) {
        if !self.eof {
            self.cancel.cancel();
        }
    }
}

enum SessionCmd {
    Request {
        req_bytes: Vec<u8>,
        deadline: Instant,
        resp_tx: mpsc::SyncSender<Result<H3Response, QuicError>>,
    },
    RequestStreaming {
        req_bytes: Vec<u8>,
        head_deadline: Instant,
        head_tx: mpsc::SyncSender<Result<H3ResponseHead, QuicError>>,
        body_tx: mpsc::SyncSender<Result<Vec<u8>, QuicError>>,
        stream_id_slot: Arc<AtomicU64>,
        cancelled: Arc<AtomicBool>,
        backpressured: Arc<AtomicBool>,
    },
    CancelStream(u64),
    Shutdown,
}

enum ActiveSink {
    Buffered {
        deadline: Instant,
        resp_tx: mpsc::SyncSender<Result<H3Response, QuicError>>,
    },
    Streaming {
        head_deadline: Instant,
        head_tx: Option<mpsc::SyncSender<Result<H3ResponseHead, QuicError>>>,
        body_tx: mpsc::SyncSender<Result<Vec<u8>, QuicError>>,
        pending_chunk: Option<Vec<u8>>,
        cancelled: Arc<AtomicBool>,
        backpressured: Arc<AtomicBool>,
    },
}

struct ActiveRequest {
    decoder: H3StreamDecoder,
    sink: ActiveSink,
}

impl ActiveRequest {
    fn fail(self, err: QuicError) {
        match self.sink {
            ActiveSink::Buffered { resp_tx, .. } => {
                let _ = resp_tx.send(Err(err));
            }
            ActiveSink::Streaming {
                head_tx, body_tx, ..
            } => {
                if let Some(htx) = head_tx {
                    let _ = htx.send(Err(err));
                } else {
                    let _ = body_tx.send(Err(err));
                }
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match &self.sink {
            ActiveSink::Buffered { deadline, .. } => Some(*deadline),
            ActiveSink::Streaming {
                head_deadline,
                head_tx,
                ..
            } => head_tx.as_ref().map(|_| *head_deadline),
        }
    }
}

enum QueuedSink {
    Buffered {
        deadline: Instant,
        resp_tx: mpsc::SyncSender<Result<H3Response, QuicError>>,
    },
    Streaming {
        head_deadline: Instant,
        head_tx: mpsc::SyncSender<Result<H3ResponseHead, QuicError>>,
        body_tx: mpsc::SyncSender<Result<Vec<u8>, QuicError>>,
        stream_id_slot: Arc<AtomicU64>,
        cancelled: Arc<AtomicBool>,
        backpressured: Arc<AtomicBool>,
    },
}

struct QueuedRequest {
    req_bytes: Vec<u8>,
    sink: QueuedSink,
}

impl QueuedRequest {
    fn deadline(&self) -> Instant {
        match &self.sink {
            QueuedSink::Buffered { deadline, .. } => *deadline,
            QueuedSink::Streaming { head_deadline, .. } => *head_deadline,
        }
    }

    fn is_cancelled(&self) -> bool {
        match &self.sink {
            QueuedSink::Buffered { .. } => false,
            QueuedSink::Streaming { cancelled, .. } => cancelled.load(Ordering::Acquire),
        }
    }

    fn fail(self, err: QuicError) {
        match self.sink {
            QueuedSink::Buffered { resp_tx, .. } => {
                let _ = resp_tx.send(Err(err));
            }
            QueuedSink::Streaming { head_tx, .. } => {
                let _ = head_tx.send(Err(err));
            }
        }
    }
}

/// Thread-safe, multiplexed HTTP/3 client session backed by a single QUIC connection
/// and a dedicated background I/O driver thread.
///
/// Multiple caller threads can invoke [`H3Session::request`] and [`H3Session::request_streaming`]
/// concurrently; each request opens its own QUIC bidirectional stream over the shared connection
/// with instant loopback wakeup and zero TCP head-of-line blocking.
pub struct H3Session {
    tx: Arc<Mutex<mpsc::Sender<SessionCmd>>>,
    wake: Arc<WakeHandle>,
    alive: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
    peer_params: Option<TransportParams>,
    zero_rtt_accepted: bool,
}

impl H3Session {
    /// Connect to `peer` (`server_name`) over QUIC v1 (`ALPN = h3`) and spawn the
    /// multiplexed I/O driver thread.
    pub fn connect(
        peer: SocketAddr,
        server_name: &str,
        tls_config: Arc<rustls::ClientConfig>,
        timeout: Duration,
    ) -> Result<Self, QuicError> {
        Self::connect_with_0rtt(peer, server_name, tls_config, None, timeout)
    }

    /// Connect with optional remembered peer [`TransportParams`] to enable QUIC 0-RTT early data.
    pub fn connect_with_0rtt(
        peer: SocketAddr,
        server_name: &str,
        tls_config: Arc<rustls::ClientConfig>,
        remembered_peer_params: Option<TransportParams>,
        timeout: Duration,
    ) -> Result<Self, QuicError> {
        let h3 = H3Conn::connect_with_0rtt(
            peer,
            server_name,
            tls_config,
            remembered_peer_params,
            timeout,
        )?;
        let negotiated_idle = h3
            .quic
            .state
            .effective_idle_timeout()
            .saturating_sub(Duration::from_secs(2))
            .max(Duration::from_secs(5))
            .min(DEFAULT_SESSION_IDLE);
        Self::from_conn(h3, negotiated_idle)
    }

    /// Wrap an already-connected [`H3Conn`] in a multiplexed [`H3Session`].
    pub fn from_conn(h3: H3Conn, idle_timeout: Duration) -> Result<Self, QuicError> {
        let wake = Arc::new(h3.quic.wake_handle()?);
        let peer_params = h3.quic.state.peer_params.clone();
        let zero_rtt_accepted = h3.quic.state.zero_rtt_accepted;
        let (tx, rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let in_flight = Arc::new(AtomicUsize::new(0));

        let d_alive = alive.clone();
        let d_in_flight = in_flight.clone();
        thread::Builder::new()
            .name("slop-h3-driver".into())
            .spawn(move || run_h3_driver(h3, rx, d_alive, d_in_flight, idle_timeout))
            .map_err(QuicError::Io)?;

        Ok(Self {
            tx: Arc::new(Mutex::new(tx)),
            wake,
            alive,
            in_flight,
            peer_params,
            zero_rtt_accepted,
        })
    }

    /// Peer's negotiated QUIC transport parameters (cacheable for future 0-RTT reconnects).
    pub fn peer_transport_params(&self) -> Option<TransportParams> {
        self.peer_params.clone()
    }

    /// Whether QUIC 0-RTT early data was accepted on this connection.
    pub fn zero_rtt_accepted(&self) -> bool {
        self.zero_rtt_accepted
    }

    /// Returns `true` while the underlying QUIC connection is open and has not received `GOAWAY`.
    pub fn is_usable(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Number of currently in-flight or queued requests on this session.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    /// Send an HTTP/3 request multiplexed over this shared QUIC connection and return the full response.
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &self,
        method: &str,
        scheme: &str,
        authority: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<H3Response, QuicError> {
        if !self.is_usable() {
            return Err(QuicError::Protocol("HTTP/3 session closed".into()));
        }
        let req_bytes = encode_request_bytes(method, scheme, authority, path, extra_headers, body);
        let deadline = Instant::now() + timeout;
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        {
            let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .send(SessionCmd::Request {
                    req_bytes,
                    deadline,
                    resp_tx,
                })
                .map_err(|_| QuicError::Protocol("HTTP/3 driver stopped".into()))?;
        }
        self.wake.wake();

        match resp_rx.recv_timeout(timeout + Duration::from_millis(250)) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(QuicError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(QuicError::Protocol("HTTP/3 driver exited".into()))
            }
        }
    }

    /// Send an HTTP/3 request and return as soon as response headers arrive, streaming the
    /// body incrementally via [`H3BodyReader`] with per-stream QUIC flow-control backpressure
    /// and independent stream cancellation via [`H3StreamCancel`].
    #[allow(clippy::too_many_arguments)]
    pub fn request_streaming(
        &self,
        method: &str,
        scheme: &str,
        authority: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        head_timeout: Duration,
    ) -> Result<(H3ResponseHead, H3BodyReader, H3StreamCancel), QuicError> {
        if !self.is_usable() {
            return Err(QuicError::Protocol("HTTP/3 session closed".into()));
        }
        let req_bytes = encode_request_bytes(method, scheme, authority, path, extra_headers, body);
        let head_deadline = Instant::now() + head_timeout;
        let (head_tx, head_rx) = mpsc::sync_channel(1);
        let (body_tx, body_rx) = mpsc::sync_channel(STREAM_CHANNEL_CAPACITY);
        let stream_id_slot = Arc::new(AtomicU64::new(UNASSIGNED_STREAM_ID));
        let cancelled = Arc::new(AtomicBool::new(false));
        let backpressured = Arc::new(AtomicBool::new(false));

        let cancel = H3StreamCancel {
            tx: self.tx.clone(),
            wake: self.wake.clone(),
            stream_id: stream_id_slot.clone(),
            cancelled: cancelled.clone(),
        };

        {
            let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .send(SessionCmd::RequestStreaming {
                    req_bytes,
                    head_deadline,
                    head_tx,
                    body_tx,
                    stream_id_slot,
                    cancelled,
                    backpressured: backpressured.clone(),
                })
                .map_err(|_| QuicError::Protocol("HTTP/3 driver stopped".into()))?;
        }
        self.wake.wake();

        let head = match head_rx.recv_timeout(head_timeout + Duration::from_millis(250)) {
            Ok(Ok(h)) => h,
            Ok(Err(e)) => return Err(e),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancel.cancel();
                return Err(QuicError::Timeout);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(QuicError::Protocol("HTTP/3 driver exited".into()));
            }
        };

        let reader = H3BodyReader {
            rx: body_rx,
            buf: Vec::new(),
            pos: 0,
            eof: false,
            cancel: cancel.clone(),
            backpressured,
            wake: self.wake.clone(),
        };
        Ok((head, reader, cancel))
    }
}

impl Drop for H3Session {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Ok(guard) = self.tx.lock() {
            let _ = guard.send(SessionCmd::Shutdown);
        }
        self.wake.wake();
    }
}

fn cancel_stream_on_wire(h3: &mut H3Conn, sid: u64) {
    let final_size = h3
        .quic
        .state
        .streams
        .get(&sid)
        .map_or(0, |s| s.send.send_offset);
    h3.quic.state.pending_control.push_back(Frame::StopSending {
        stream_id: sid,
        error_code: H3_REQUEST_CANCELLED,
    });
    h3.quic.state.pending_control.push_back(Frame::ResetStream {
        stream_id: sid,
        error_code: H3_REQUEST_CANCELLED,
        final_size,
    });
    h3.quic.state.remove_stream(sid);
}

fn run_h3_driver(
    mut h3: H3Conn,
    rx: mpsc::Receiver<SessionCmd>,
    alive: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
    idle_timeout: Duration,
) {
    let mut active: HashMap<u64, ActiveRequest> = HashMap::new();
    let mut queued: VecDeque<QueuedRequest> = VecDeque::new();
    let mut last_work = Instant::now();
    let mut shutdown_requested = false;

    let fail_all = |active: &mut HashMap<u64, ActiveRequest>,
                    queued: &mut VecDeque<QueuedRequest>,
                    msg: &str| {
        for (_, req) in active.drain() {
            req.fail(QuicError::Protocol(msg.into()));
        }
        for req in queued.drain(..) {
            req.fail(QuicError::Protocol(msg.into()));
        }
    };

    loop {
        let now = Instant::now();

        // 1. Drain newly submitted requests and cancellations from caller threads.
        let mut received_new = false;
        loop {
            match rx.try_recv() {
                Ok(SessionCmd::Request {
                    req_bytes,
                    deadline,
                    resp_tx,
                }) => {
                    if h3.peer_goaway.is_some() || h3.quic.state.closed || shutdown_requested {
                        let _ = resp_tx.send(Err(QuicError::Protocol(
                            "HTTP/3 session closing".into(),
                        )));
                    } else {
                        queued.push_back(QueuedRequest {
                            req_bytes,
                            sink: QueuedSink::Buffered { deadline, resp_tx },
                        });
                        received_new = true;
                    }
                }
                Ok(SessionCmd::RequestStreaming {
                    req_bytes,
                    head_deadline,
                    head_tx,
                    body_tx,
                    stream_id_slot,
                    cancelled,
                    backpressured,
                }) => {
                    if h3.peer_goaway.is_some() || h3.quic.state.closed || shutdown_requested {
                        let _ = head_tx.send(Err(QuicError::Protocol(
                            "HTTP/3 session closing".into(),
                        )));
                    } else if !cancelled.load(Ordering::Acquire) {
                        queued.push_back(QueuedRequest {
                            req_bytes,
                            sink: QueuedSink::Streaming {
                                head_deadline,
                                head_tx,
                                body_tx,
                                stream_id_slot,
                                cancelled,
                                backpressured,
                            },
                        });
                        received_new = true;
                    }
                }
                Ok(SessionCmd::CancelStream(sid)) => {
                    if active.remove(&sid).is_some() {
                        cancel_stream_on_wire(&mut h3, sid);
                        received_new = true;
                    }
                }
                Ok(SessionCmd::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                    shutdown_requested = true;
                    alive.store(false, Ordering::Release);
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }

        // 2. Open QUIC bidi streams for queued requests whenever MAX_STREAMS allows.
        let mut started_any = false;
        while h3.peer_goaway.is_none()
            && !h3.quic.state.closed
            && h3.quic.state.can_open_bidi_stream()
        {
            let Some(req) = queued.pop_front() else {
                break;
            };
            if req.is_cancelled() {
                continue;
            }
            if now >= req.deadline() {
                req.fail(QuicError::Timeout);
                continue;
            }
            let sid = h3.quic.state.open_bidi_stream();
            if let Err(e) = h3.quic.state.stream_write(sid, &req.req_bytes, true) {
                h3.quic.state.remove_stream(sid);
                req.fail(e);
                continue;
            }
            let sink = match req.sink {
                QueuedSink::Buffered { deadline, resp_tx } => {
                    ActiveSink::Buffered { deadline, resp_tx }
                }
                QueuedSink::Streaming {
                    head_deadline,
                    head_tx,
                    body_tx,
                    stream_id_slot,
                    cancelled,
                    backpressured,
                } => {
                    stream_id_slot.store(sid, Ordering::Release);
                    if cancelled.load(Ordering::Acquire) {
                        cancel_stream_on_wire(&mut h3, sid);
                        continue;
                    }
                    ActiveSink::Streaming {
                        head_deadline,
                        head_tx: Some(head_tx),
                        body_tx,
                        pending_chunk: None,
                        cancelled,
                        backpressured,
                    }
                }
            };
            active.insert(
                sid,
                ActiveRequest {
                    decoder: H3StreamDecoder::new(),
                    sink,
                },
            );
            started_any = true;
        }
        if started_any || received_new {
            last_work = now;
            if let Err(e) = h3.quic.flush() {
                alive.store(false, Ordering::Release);
                fail_all(&mut active, &mut queued, &format!("H3 flush error: {e}"));
                break;
            }
        }

        // 3. Process server unidirectional streams (SETTINGS, GOAWAY, QPACK).
        if let Err(e) = h3.poll_peer_uni() {
            alive.store(false, Ordering::Release);
            fail_all(&mut active, &mut queued, &format!("H3 control error: {e}"));
            break;
        }
        if let Some(goaway_id) = h3.peer_goaway {
            alive.store(false, Ordering::Release);
            for req in queued.drain(..) {
                req.fail(QuicError::H3("peer sent GOAWAY".into()));
            }
            let rejected: Vec<u64> = active
                .keys()
                .copied()
                .filter(|&sid| sid >= goaway_id)
                .collect();
            for sid in rejected {
                if let Some(req) = active.remove(&sid) {
                    h3.quic.state.remove_stream(sid);
                    req.fail(QuicError::H3("stream rejected by GOAWAY".into()));
                }
            }
        }

        // 4. Advance all active HTTP/3 streams (both buffered and streaming).
        let active_ids: Vec<u64> = active.keys().copied().collect();
        let mut to_finish: Vec<(u64, Option<QuicError>, bool)> = Vec::new();
        for sid in active_ids {
            // Check streaming cancellation & flush any backpressured chunk first.
            let mut pause_read = false;
            let mut drop_cancel = false;
            if let Some(req) = active.get_mut(&sid) {
                if let ActiveSink::Streaming {
                    pending_chunk,
                    body_tx,
                    cancelled,
                    backpressured,
                    ..
                } = &mut req.sink
                {
                    if cancelled.load(Ordering::Acquire) {
                        drop_cancel = true;
                    } else if let Some(chunk) = pending_chunk.take() {
                        match body_tx.try_send(Ok(chunk)) {
                            Ok(()) => {
                                backpressured.store(false, Ordering::Release);
                            }
                            Err(mpsc::TrySendError::Full(Ok(c))) => {
                                *pending_chunk = Some(c);
                                backpressured.store(true, Ordering::Release);
                                pause_read = true;
                            }
                            Err(_) => {
                                drop_cancel = true;
                            }
                        }
                    }
                }
            }
            if drop_cancel {
                to_finish.push((sid, None, true));
                continue;
            }

            let mut decode_err: Option<QuicError> = None;
            if !pause_read {
                if let Some(chunk) = h3.quic.state.stream_read(sid) {
                    if let Some(req) = active.get_mut(&sid) {
                        if let Err(e) = req.decoder.feed(&chunk, &mut h3.qpack) {
                            decode_err = Some(e);
                        }
                    }
                }
            }
            if let Some(e) = decode_err {
                to_finish.push((sid, Some(e), true));
                continue;
            }

            // For streaming requests, deliver HEADERS immediately and push any decoded DATA chunks.
            let mut stream_disconnected = false;
            let mut has_pending_chunk = false;
            if let Some(req) = active.get_mut(&sid) {
                if let ActiveSink::Streaming {
                    head_tx,
                    body_tx,
                    pending_chunk,
                    backpressured,
                    ..
                } = &mut req.sink
                {
                    if let Some(code) = req.decoder.status {
                        if let Some(htx) = head_tx.take() {
                            let head = H3ResponseHead {
                                status: code,
                                headers: std::mem::take(&mut req.decoder.headers),
                            };
                            if htx.send(Ok(head)).is_err() {
                                stream_disconnected = true;
                            }
                            last_work = now;
                        }
                    }
                    if !stream_disconnected
                        && head_tx.is_none()
                        && pending_chunk.is_none()
                        && !req.decoder.body.is_empty()
                    {
                        let chunk = std::mem::take(&mut req.decoder.body);
                        match body_tx.try_send(Ok(chunk)) {
                            Ok(()) => {
                                backpressured.store(false, Ordering::Release);
                                last_work = now;
                            }
                            Err(mpsc::TrySendError::Full(Ok(c))) => {
                                *pending_chunk = Some(c);
                                backpressured.store(true, Ordering::Release);
                            }
                            Err(_) => {
                                stream_disconnected = true;
                            }
                        }
                    }
                    has_pending_chunk = pending_chunk.is_some();
                }
            }
            if stream_disconnected {
                to_finish.push((sid, None, true));
                continue;
            }

            if !has_pending_chunk && h3.quic.state.stream_is_finished(sid) {
                let reset_err = h3
                    .quic
                    .state
                    .streams
                    .get(&sid)
                    .and_then(|st| st.reset_error);
                if let Some(code) = reset_err {
                    to_finish.push((
                        sid,
                        Some(QuicError::H3(format!(
                            "HTTP/3 stream {sid} reset by peer (0x{code:x})"
                        ))),
                        false,
                    ));
                } else {
                    to_finish.push((sid, None, false));
                }
                continue;
            }

            if let Some(req) = active.get(&sid) {
                if let Some(dl) = req.deadline() {
                    if now >= dl {
                        to_finish.push((sid, Some(QuicError::Timeout), true));
                    }
                }
            }
        }

        for (sid, err_opt, cancel_on_wire) in to_finish {
            let Some(req) = active.remove(&sid) else {
                continue;
            };
            if cancel_on_wire {
                cancel_stream_on_wire(&mut h3, sid);
            } else {
                h3.quic.state.remove_stream(sid);
            }
            match err_opt {
                Some(e) => req.fail(e),
                None if cancel_on_wire => {
                    // Consumer cancelled/dropped; nothing to deliver.
                }
                None => match req.sink {
                    ActiveSink::Buffered { resp_tx, .. } => {
                        let _ = resp_tx.send(req.decoder.finish());
                    }
                    ActiveSink::Streaming {
                        head_tx, body_tx, ..
                    } => {
                        if let Some(htx) = head_tx {
                            match req.decoder.status {
                                Some(code) => {
                                    let _ = htx.send(Ok(H3ResponseHead {
                                        status: code,
                                        headers: req.decoder.headers,
                                    }));
                                }
                                None => {
                                    let _ = htx.send(Err(QuicError::H3(
                                        "HTTP/3 response missing :status".into(),
                                    )));
                                }
                            }
                        }
                        // Dropping `body_tx` signals clean EOF to H3BodyReader!
                        drop(body_tx);
                    }
                },
            }
            last_work = now;
        }

        // Expire any queued requests past their deadline.
        let mut i = 0;
        while i < queued.len() {
            if queued[i].is_cancelled() {
                queued.remove(i);
            } else if now >= queued[i].deadline() {
                if let Some(req) = queued.remove(i) {
                    req.fail(QuicError::Timeout);
                }
            } else {
                i += 1;
            }
        }

        in_flight.store(active.len() + queued.len(), Ordering::Relaxed);

        // 5. Check connection close / shutdown / idle exit conditions.
        if h3.quic.state.closed {
            alive.store(false, Ordering::Release);
            let reason = h3
                .quic
                .state
                .close_reason
                .clone()
                .unwrap_or_else(|| "connection closed".into());
            for (sid, req) in active.drain() {
                h3.quic.state.remove_stream(sid);
                match req.sink {
                    ActiveSink::Buffered { resp_tx, .. } => {
                        if req.decoder.status.is_some() {
                            let _ = resp_tx.send(req.decoder.finish());
                        } else {
                            let _ = resp_tx.send(Err(QuicError::Protocol(reason.clone())));
                        }
                    }
                    ActiveSink::Streaming {
                        head_tx, body_tx, ..
                    } => {
                        if let Some(htx) = head_tx {
                            let _ = htx.send(Err(QuicError::Protocol(reason.clone())));
                        } else {
                            let _ = body_tx.send(Err(QuicError::Protocol(reason.clone())));
                        }
                    }
                }
            }
            for req in queued.drain(..) {
                req.fail(QuicError::Protocol(reason.clone()));
            }
            break;
        }

        if active.is_empty() && queued.is_empty() {
            if shutdown_requested
                || h3.peer_goaway.is_some()
                || now.saturating_duration_since(last_work) >= idle_timeout
            {
                alive.store(false, Ordering::Release);
                h3.close();
                break;
            }
        }

        // Flush any newly generated MAX_DATA / MAX_STREAM_DATA / STOP_SENDING / ACKs before sleeping.
        if let Err(e) = h3.quic.flush() {
            alive.store(false, Ordering::Release);
            fail_all(&mut active, &mut queued, &format!("H3 flush error: {e}"));
            break;
        }

        // 6. Compute next wakeup deadline and wait on UDP socket (interrupted instantly by WakeHandle).
        let mut next_deadline = last_work + idle_timeout;
        for req in active.values() {
            if let Some(dl) = req.deadline() {
                if dl < next_deadline {
                    next_deadline = dl;
                }
            }
        }
        for req in &queued {
            let dl = req.deadline();
            if dl < next_deadline {
                next_deadline = dl;
            }
        }
        let max_wait = if active.is_empty() && queued.is_empty() {
            Duration::from_millis(250)
        } else {
            Duration::from_millis(20)
        };
        if let Err(e) = h3.quic.step_with_max_wait(next_deadline, max_wait) {
            alive.store(false, Ordering::Release);
            fail_all(&mut active, &mut queued, &format!("H3 I/O error: {e}"));
            break;
        }
    }

    alive.store(false, Ordering::Release);
    in_flight.store(0, Ordering::Relaxed);
}
