//! One HTTP/2 connection shared by many requests at the same time, each on
//! its own stream.
//!
//! Three kinds of thread work on a connection:
//! - the **reader** thread owns the reading half. It reads frames, decodes
//!   header blocks (so HPACK decoding happens in frame order, on one
//!   thread), answers SETTINGS and PING, and routes HEADERS, DATA and
//!   RST_STREAM to the stream they belong to through a channel per stream;
//! - the **writer** thread owns the writing half and writes what is queued
//!   for it, in queue order;
//! - each **request** runs on its caller's thread: it waits for a free stream
//!   (the server's SETTINGS_MAX_CONCURRENT_STREAMS, 100 until it says),
//!   queues its HEADERS (and DATA as far as the windows allow), then waits
//!   on its channel and gives flow-control credit back as it takes the body.
//!
//! The shared state sits behind one mutex that is never held during I/O,
//! and the writer queue is only fed under that mutex, so stream ids go out
//! in increasing order and a header block is never split by other frames.
//! (The HPACK encoder keeps no state, so encoding order does not matter.)
//! Nothing blocks while holding the lock, so there is no lock order to get
//! wrong; the reader never waits for the writer.
//!
//! Buffering is bounded: a stream's channel holds at most what its window
//! lets the server send, request bodies wait while much is queued for the
//! writer, and a peer that makes us queue control frames faster than the
//! socket takes them loses the connection.
//!
//! When the connection fails (a read or write error, a protocol error) every
//! open stream fails; streams the server never answered fail as safe to
//! retry. After GOAWAY no new streams open, streams above the server's last
//! stream id fail as safe to retry, and the rest finish normally.

use super::*;
use crate::http::{Headers, RawResponse, MAX_BODY};
use std::collections::HashMap;
use std::io::{BufReader, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// SETTINGS_MAX_CONCURRENT_STREAMS until the server says otherwise.
const DEFAULT_MAX_STREAMS: usize = 100;
/// We never open more than this many streams at once, whatever the server allows.
const MAX_STREAMS_CAP: usize = 256;
/// A request body waits while more than this is queued for the writer.
const BODY_QUEUE_LIMIT: usize = 1024 * 1024;
/// More than this queued for the writer and the connection is given up.
const QUEUE_LIMIT: usize = 16 * 1024 * 1024;
/// The largest header block we accept.
const MAX_HEADER_BLOCK: usize = 1024 * 1024;
const FRAME_SIZE_ERROR: u32 = 0x6;

/// Closes the transport under a connection (shuts the socket down), which
/// also wakes the reader thread.
pub(crate) type Shutdown = Box<dyn Fn() + Send + Sync>;

/// What the reader thread tells a stream.
enum Event {
    /// The final response head (interim 1xx responses are skipped).
    Headers(u16, Headers),
    /// Body bytes, and the flow-control credit they used (padding included).
    Data(Vec<u8>, u32),
    End,
    Failed(H2Error),
}

struct StreamState {
    events: Sender<Event>,
    /// Our credit for sending DATA on this stream.
    send_window: i64,
    /// Any frame came for this stream (then a retry is no longer safe).
    answered: bool,
    /// The final response head arrived.
    got_headers: bool,
}

struct State {
    streams: HashMap<u32, StreamState>,
    next_stream: u32,
    max_streams: usize,
    peer_initial_window: i64,
    peer_max_frame: usize,
    /// Stateful HPACK encoder, used under the lock so encoding order matches wire order.
    encoder: hpack::Encoder,
    /// Our credit for sending DATA on the connection.
    send_window: i64,
    /// DATA consumed (or thrown away) that the server has not got credit back for.
    unacked: u32,
    /// No new streams: the server sent GOAWAY, or the connection failed.
    closed: bool,
    /// The writer queue. `None` once the connection is finished: the writer
    /// then writes what is left and shuts the transport down.
    out: Option<Sender<Vec<u8>>>,
    queued: Arc<AtomicUsize>,
    /// When the last frame arrived.
    last_read: Instant,
    /// When the last stream closed.
    idle_since: Instant,
}

impl State {
    fn queue(&mut self, bytes: Vec<u8>) {
        let Some(out) = &self.out else { return };
        let total = self.queued.fetch_add(bytes.len(), Ordering::SeqCst) + bytes.len();
        if total > QUEUE_LIMIT {
            self.fail("the server sends faster than we can write");
        } else if out.send(bytes).is_err() {
            self.fail("connection closed");
        }
    }

    fn frame(&mut self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let mut out = Vec::with_capacity(9 + payload.len());
        write_frame(&mut out, kind, flags, stream, payload);
        self.queue(out);
    }

    /// Fail every open stream and finish the connection.
    fn fail(&mut self, reason: &str) {
        self.closed = true;
        for (_, stream) in self.streams.drain() {
            let err = protocol(&format!("connection failed: {reason}"));
            let _ = stream.events.send(Event::Failed(if stream.answered { H2Error::Fatal(err) } else { H2Error::Retry(err) }));
        }
        self.idle_since = Instant::now();
        self.out = None;
    }

    /// A connection error: tell the server why, then fail.
    fn connection_error(&mut self, code: u32, reason: &str) {
        let mut payload = 0u32.to_be_bytes().to_vec();
        payload.extend_from_slice(&code.to_be_bytes());
        self.frame(GOAWAY, 0, 0, &payload);
        self.fail(reason);
    }

    /// Forget a stream. A connection with no new streams to come ends with its last one.
    fn remove(&mut self, id: u32) -> Option<StreamState> {
        let stream = self.streams.remove(&id);
        if self.streams.is_empty() {
            self.idle_since = Instant::now();
            if self.closed {
                self.out = None;
            }
        }
        stream
    }

    /// `n` bytes of DATA were consumed: give the connection credit back in batches.
    fn credit_connection(&mut self, n: u32) {
        self.unacked = self.unacked.saturating_add(n);
        if self.unacked >= WINDOW_REFILL {
            let credit = std::mem::take(&mut self.unacked);
            self.frame(WINDOW_UPDATE, 0, 0, &credit.to_be_bytes());
        }
    }
}

/// How many times the timeout a stream waits for its answer while its
/// connection keeps receiving frames for other streams.
const STALLED_STREAM_PATIENCE: u32 = 4;

struct Inner {
    state: Mutex<State>,
    /// Signalled when a stream closes, a window grows, settings change or the
    /// writer catches up.
    changed: Condvar,
    queued: Arc<AtomicUsize>,
    shutdown: Shutdown,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a request has got to, for timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Progress {
    /// The stream is open and the request head queued.
    Opened,
    /// The response head arrived.
    Headers,
}

/// A handle to one HTTP/2 connection. Share it (in an `Arc`) between every
/// request to the origin; dropping the last handle closes the connection.
pub(crate) struct Connection {
    inner: Arc<Inner>,
}

impl Connection {
    /// Start a connection over the two halves of a transport: send the
    /// client preface, our SETTINGS and a bigger connection window, and start
    /// the reader and writer threads.
    pub fn start(reader: Box<dyn Read + Send>, writer: Box<dyn Write + Send>, shutdown: Shutdown) -> io::Result<Connection> {
        let (tx, rx) = mpsc::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let now = Instant::now();
        let state = State {
            streams: HashMap::new(),
            next_stream: 1,
            max_streams: DEFAULT_MAX_STREAMS,
            peer_initial_window: 65535,
            peer_max_frame: 16384,
            encoder: hpack::Encoder::default(),
            send_window: 65535,
            unacked: 0,
            closed: false,
            out: Some(tx),
            queued: queued.clone(),
            last_read: now,
            idle_since: now,
        };
        let inner = Arc::new(Inner { state: Mutex::new(state), changed: Condvar::new(), queued, shutdown });
        {
            let mut st = inner.lock();
            let mut out = PREFACE.to_vec();
            let settings = settings_payload(&[
                (SETTINGS_HEADER_TABLE_SIZE, 4096),
                (SETTINGS_ENABLE_PUSH, 0),
                (SETTINGS_INITIAL_WINDOW_SIZE, STREAM_WINDOW),
                (SETTINGS_MAX_HEADER_LIST_SIZE, 256 * 1024),
            ]);
            write_frame(&mut out, SETTINGS, 0, 0, &settings);
            write_frame(&mut out, WINDOW_UPDATE, 0, 0, &(CONN_WINDOW - 65535).to_be_bytes());
            st.queue(out);
        }
        let for_writer = inner.clone();
        std::thread::Builder::new().name("h2 writer".into()).spawn(move || write_loop(for_writer, rx, writer))?;
        let for_reader = inner.clone();
        if let Err(e) = std::thread::Builder::new().name("h2 reader".into()).spawn(move || read_loop(for_reader, reader)) {
            inner.lock().fail("no reader thread");
            return Err(e);
        }
        Ok(Connection { inner })
    }

    /// New streams can still open here.
    pub fn is_usable(&self) -> bool {
        let st = self.inner.lock();
        !st.closed && st.out.is_some()
    }

    /// How long the connection has had no open streams (`None` while it has some).
    pub fn idle_for(&self) -> Option<Duration> {
        let st = self.inner.lock();
        st.streams.is_empty().then(|| st.idle_since.elapsed())
    }

    /// How many streams are open (or reserved by requests) right now.
    pub fn open_streams(&self) -> usize {
        self.inner.lock().streams.len()
    }

    /// Send one request on a new stream and wait for its whole response.
    /// `authority` and `path` become the `:authority` and `:path`
    /// pseudo-headers. `timeout` bounds each wait: for a free stream, for
    /// window to send the body, and between pieces of the response.
    #[allow(clippy::too_many_arguments)]
    pub fn exchange(
        &self,
        method: &str,
        scheme: &str,
        authority: &str,
        path: &str,
        headers: &Headers,
        body: Option<&[u8]>,
        timeout: Duration,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<RawResponse, H2Error> {
        if method == "CONNECT" {
            return Err(H2Error::Fatal(protocol("CONNECT is not supported")));
        }
        let owned_fields = header_fields(method, scheme, authority, path, headers);
        let body = body.filter(|b| !b.is_empty());
        let inner = &*self.inner;

        // Open a stream once there is room for one.
        let deadline = Instant::now() + timeout;
        let mut st = inner.lock();
        loop {
            if st.closed || st.out.is_none() || st.next_stream > 0x7FFF_FFFF {
                return Err(H2Error::Retry(protocol("connection is closing")));
            }
            if st.streams.len() < st.max_streams {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(H2Error::Fatal(timed_out("waited too long for a free HTTP/2 stream")));
            }
            st = inner.changed.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        let id = st.next_stream;
        st.next_stream += 2;
        let (tx, rx) = mpsc::channel();
        let send_window = st.peer_initial_window;
        st.streams.insert(id, StreamState { events: tx, send_window, answered: false, got_headers: false });
        // Encode under the lock so dynamic-table updates match wire order.
        let block = {
            let refs: Vec<(&str, &[u8])> = owned_fields.iter().map(|(n, v)| (n.as_str(), v.as_slice())).collect();
            st.encoder.encode(&refs)
        };
        // The header block, split into HEADERS and CONTINUATION frames, queued as one piece.
        let mut out = Vec::new();
        let chunks: Vec<&[u8]> = if block.is_empty() { vec![&[][..]] } else { block.chunks(st.peer_max_frame).collect() };
        for (i, chunk) in chunks.iter().enumerate() {
            let mut flags = if i + 1 == chunks.len() { END_HEADERS } else { 0 };
            let kind = if i == 0 {
                if body.is_none() {
                    flags |= END_STREAM;
                }
                HEADERS
            } else {
                CONTINUATION
            };
            write_frame(&mut out, kind, flags, id, chunk);
        }
        st.queue(out);
        drop(st);
        // From here on, leaving early cancels the stream.
        let open = OpenStream { inner, id, events: rx };
        progress(Progress::Opened);

        // The body, as far as the flow-control windows allow.
        let mut body_sent = body.is_none();
        if let Some(body) = body {
            let mut sent = 0;
            let mut last_progress = Instant::now();
            while sent < body.len() {
                let mut st = inner.lock();
                let Some(stream) = st.streams.get(&id) else { break }; // answered or reset already
                let room = st.send_window.min(stream.send_window).min(st.peer_max_frame as i64);
                if room <= 0 || inner.queued.load(Ordering::SeqCst) > BODY_QUEUE_LIMIT {
                    if last_progress.elapsed() >= timeout {
                        return Err(H2Error::Fatal(timed_out("timed out sending the request body")));
                    }
                    drop(inner.changed.wait_timeout(st, Duration::from_millis(50)));
                    continue;
                }
                let n = (room as usize).min(body.len() - sent);
                let end = sent + n == body.len();
                st.send_window -= n as i64;
                if let Some(stream) = st.streams.get_mut(&id) {
                    stream.send_window -= n as i64;
                }
                st.frame(DATA, if end { END_STREAM } else { 0 }, id, &body[sent..sent + n]);
                sent += n;
                last_progress = Instant::now();
            }
            body_sent = sent == body.len();
        }

        // The response.
        let mut status = None;
        let mut response_headers = Headers::new();
        let mut response_body = Vec::new();
        let mut stream_unacked = 0u32;
        let waiting_since = Instant::now();
        loop {
            match open.events.recv_timeout(timeout) {
                Ok(Event::Headers(code, fields)) => {
                    status = Some(code);
                    response_headers = fields;
                    progress(Progress::Headers);
                }
                Ok(Event::Data(bytes, credit)) => {
                    response_body.extend_from_slice(&bytes);
                    stream_unacked += credit;
                    let mut st = inner.lock();
                    st.credit_connection(credit);
                    if stream_unacked >= WINDOW_REFILL && st.streams.contains_key(&id) {
                        st.frame(WINDOW_UPDATE, 0, id, &stream_unacked.to_be_bytes());
                        stream_unacked = 0;
                    }
                    drop(st);
                    if response_body.len() > MAX_BODY {
                        return Err(H2Error::Fatal(protocol("response body too large")));
                    }
                }
                Ok(Event::End) => break,
                Ok(Event::Failed(e)) => return Err(e),
                Err(RecvTimeoutError::Timeout) => {
                    let mut st = inner.lock();
                    // Not a frame on the whole connection for that long: it is dead.
                    if st.last_read.elapsed() >= timeout {
                        st.fail("no data from the server");
                        drop(st);
                        inner.changed.notify_all();
                    } else if waiting_since.elapsed() < timeout * STALLED_STREAM_PATIENCE {
                        // The connection is busy with other streams: a server
                        // sends a page's many images one after another, and
                        // on a slow line the last ones wait their turn
                        // longer than `timeout` (static.bonniernews.se,
                        // locker.klarna.com). Theirs is coming; wait on.
                        continue;
                    }
                    let err = timed_out("HTTP/2 response timed out");
                    // A request without effects that got no answer yet may
                    // be sent again (RFC 9110 §9.2.2: idempotent methods),
                    // on a new stream: one stalled stream on a connection
                    // that is otherwise alive (redditstatic.com) need not fail
                    // the load. The client retries a timeout only once.
                    let safe = matches!(method, "GET" | "HEAD" | "OPTIONS") && body.is_none();
                    return Err(if safe && status.is_none() { H2Error::Retry(err) } else { H2Error::Fatal(err) });
                }
                Err(RecvTimeoutError::Disconnected) => return Err(H2Error::Fatal(protocol("stream closed"))),
            }
        }
        if !body_sent {
            // The server answered before taking the whole body: end our side too.
            inner.lock().frame(RST_STREAM, 0, id, &NO_ERROR.to_be_bytes());
        }
        drop(open);
        let status = status.ok_or_else(|| protocol("stream ended without a response"))?;
        Ok(RawResponse {
            status,
            reason: reason_phrase(status).to_string(),
            headers: response_headers,
            body: response_body,
            complete: true,
            reusable: true,
        })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut st = self.inner.lock();
        if st.out.is_some() {
            st.connection_error(NO_ERROR, "closed");
        }
        drop(st);
        self.inner.changed.notify_all();
    }
}

/// A stream a request has open. Dropping it before the stream ended cancels
/// the stream (RST_STREAM) and gives back the connection credit of body
/// bytes nobody will read.
struct OpenStream<'a> {
    inner: &'a Inner,
    id: u32,
    events: Receiver<Event>,
}

impl Drop for OpenStream<'_> {
    fn drop(&mut self) {
        let mut st = self.inner.lock();
        if st.remove(self.id).is_some() {
            st.frame(RST_STREAM, 0, self.id, &CANCEL.to_be_bytes());
        }
        // The reader sends only to streams in the table, under the lock, so
        // nothing more arrives on the channel after this.
        let mut credit = 0;
        while let Ok(event) = self.events.try_recv() {
            if let Event::Data(_, n) = event {
                credit += n;
            }
        }
        if credit > 0 {
            st.credit_connection(credit);
        }
        drop(st);
        self.inner.changed.notify_all();
    }
}

fn timed_out(msg: &str) -> NetError {
    NetError::Io(io::Error::new(io::ErrorKind::TimedOut, msg.to_string()))
}

/// The request's header fields: pseudo-headers first, connection-specific
/// fields dropped, names lower-cased.
fn header_fields(method: &str, scheme: &str, authority: &str, path: &str, headers: &Headers) -> Vec<(String, Vec<u8>)> {
    let latin1 = |s: &str| -> Vec<u8> { s.chars().map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?')).collect() };
    let mut owned: Vec<(String, Vec<u8>)> = vec![
        (":method".into(), method.as_bytes().to_vec()),
        (":scheme".into(), scheme.as_bytes().to_vec()),
        (":authority".into(), latin1(authority)),
        (":path".into(), path.as_bytes().to_vec()),
    ];
    for (name, value) in headers.iter() {
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "host" | "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade" => continue,
            "te" if !value.eq_ignore_ascii_case("trailers") => continue,
            _ => {}
        }
        owned.push((name, latin1(value)));
    }
    owned
}

fn write_loop(inner: Arc<Inner>, rx: Receiver<Vec<u8>>, mut w: Box<dyn Write + Send>) {
    while let Ok(mut batch) = rx.recv() {
        // Whatever else is already queued goes out in the same write.
        while batch.len() < 256 * 1024 {
            match rx.try_recv() {
                Ok(more) => batch.extend_from_slice(&more),
                Err(_) => break,
            }
        }
        let result = w.write_all(&batch).and_then(|()| w.flush());
        inner.queued.fetch_sub(batch.len(), Ordering::SeqCst);
        if let Err(e) = result {
            inner.lock().fail(&format!("write failed: {e}"));
            inner.changed.notify_all();
            break;
        }
        inner.changed.notify_all();
    }
    // The queue is closed (or writing failed): the connection is over.
    (inner.shutdown)();
}

fn read_loop(inner: Arc<Inner>, r: Box<dyn Read + Send>) {
    let mut r = BufReader::with_capacity(64 * 1024, r);
    let mut decoder = hpack::Decoder::new(4096);
    loop {
        let frame = match read_frame(&mut r, MAX_FRAME) {
            Ok(frame) => frame,
            Err(e) => {
                let reason = if e.kind() == io::ErrorKind::UnexpectedEof { "closed by the server".to_string() } else { e.to_string() };
                inner.lock().fail(&reason);
                break;
            }
        };
        // A header block is read whole and decoded here, whatever stream it
        // is for, so the HPACK table follows the server's.
        let fields = if frame.kind == HEADERS {
            match read_header_block(&mut r, &frame, &mut decoder) {
                Ok(fields) => Some(fields),
                Err((code, reason)) => {
                    inner.lock().connection_error(code, &reason);
                    break;
                }
            }
        } else {
            None
        };
        let mut st = inner.lock();
        if st.out.is_none() {
            break; // finished while we were reading
        }
        st.last_read = Instant::now();
        let notify = match handle(&mut st, frame, fields) {
            Ok(notify) => notify,
            Err((code, reason)) => {
                st.connection_error(code, &reason);
                true
            }
        };
        let finished = st.out.is_none();
        drop(st);
        if notify {
            inner.changed.notify_all();
        }
        if finished {
            break;
        }
    }
    inner.changed.notify_all();
}

type ConnError = (u32, String);

fn conn_error(code: u32, msg: &str) -> ConnError {
    (code, msg.to_string())
}

/// Read the CONTINUATION frames of a header block and decode it.
fn read_header_block<R: Read>(r: &mut R, first: &Frame, decoder: &mut hpack::Decoder) -> Result<Vec<hpack::Field>, ConnError> {
    let mut block = frame_content(first).map_err(|_| conn_error(PROTOCOL_ERROR, "bad HEADERS frame"))?.to_vec();
    let mut flags = first.flags;
    while flags & END_HEADERS == 0 {
        let next = read_frame(r, MAX_FRAME).map_err(|e| conn_error(PROTOCOL_ERROR, &e.to_string()))?;
        if next.kind != CONTINUATION || next.stream != first.stream {
            return Err(conn_error(PROTOCOL_ERROR, "expected CONTINUATION"));
        }
        block.extend_from_slice(&next.payload);
        if block.len() > MAX_HEADER_BLOCK {
            return Err(conn_error(PROTOCOL_ERROR, "header block too large"));
        }
        flags = next.flags;
    }
    decoder.decode(&block).map_err(|e| conn_error(COMPRESSION_ERROR, e.0))
}

fn read_u32(payload: &[u8]) -> u32 {
    payload.get(..4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}

/// Act on one frame from the server. True when waiting requests should look
/// again (a stream closed, a window grew, settings changed).
fn handle(st: &mut State, frame: Frame, fields: Option<Vec<hpack::Field>>) -> Result<bool, ConnError> {
    let id = frame.stream;
    match frame.kind {
        DATA => {
            if id == 0 {
                return Err(conn_error(PROTOCOL_ERROR, "DATA on stream 0"));
            }
            let credit = frame.payload.len() as u32;
            let content = frame_content(&frame).map_err(|_| conn_error(PROTOCOL_ERROR, "bad DATA padding"))?;
            let end = frame.flags & END_STREAM != 0;
            let Some(stream) = st.streams.get_mut(&id) else {
                // A stream we gave up on: nobody reads it, but the credit counts.
                st.credit_connection(credit);
                return Ok(false);
            };
            stream.answered = true;
            if !stream.got_headers {
                let _ = stream.events.send(Event::Failed(H2Error::Fatal(protocol("DATA before HEADERS"))));
                st.remove(id);
                st.frame(RST_STREAM, 0, id, &PROTOCOL_ERROR.to_be_bytes());
                st.credit_connection(credit);
                return Ok(true);
            }
            if stream.events.send(Event::Data(content.to_vec(), credit)).is_err() {
                st.remove(id);
                st.frame(RST_STREAM, 0, id, &CANCEL.to_be_bytes());
                st.credit_connection(credit);
                return Ok(true);
            }
            if end {
                let _ = stream.events.send(Event::End);
                st.remove(id);
                return Ok(true);
            }
            Ok(false)
        }
        HEADERS => {
            if id == 0 {
                return Err(conn_error(PROTOCOL_ERROR, "HEADERS on stream 0"));
            }
            let fields = fields.unwrap_or_default();
            let end = frame.flags & END_STREAM != 0;
            let Some(stream) = st.streams.get_mut(&id) else { return Ok(false) };
            stream.answered = true;
            let is_trailer = stream.got_headers;
            let validated = match validate_response_headers(&fields, is_trailer) {
                Ok(status) => status,
                Err(msg) => {
                    let _ = stream.events.send(Event::Failed(H2Error::Fatal(protocol(msg))));
                    st.remove(id);
                    st.frame(RST_STREAM, 0, id, &PROTOCOL_ERROR.to_be_bytes());
                    return Ok(true);
                }
            };
            if let Some(status) = validated {
                if (100..200).contains(&status) {
                    // Interim responses (100, 103) are skipped.
                    if end {
                        let _ = stream.events.send(Event::Failed(H2Error::Fatal(protocol("stream ended without a response"))));
                        st.remove(id);
                        return Ok(true);
                    }
                    return Ok(false);
                }
                stream.got_headers = true;
                let mut headers = Headers::new();
                for (name, value) in fields {
                    if name.first() == Some(&b':') {
                        continue;
                    }
                    let name: String = name.iter().map(|&b| b as char).collect();
                    let value: String = value.iter().map(|&b| b as char).collect();
                    headers.push(name, value);
                }
                let _ = stream.events.send(Event::Headers(status, headers));
            }
            // A later block is trailers, which are validated above and ignored.
            if end {
                let _ = stream.events.send(Event::End);
                st.remove(id);
                return Ok(true);
            }
            Ok(false)
        }
        RST_STREAM => {
            if id == 0 {
                return Err(conn_error(PROTOCOL_ERROR, "RST_STREAM on stream 0"));
            }
            if frame.payload.len() != 4 {
                return Err(conn_error(FRAME_SIZE_ERROR, "bad RST_STREAM frame"));
            }
            let code = read_u32(&frame.payload);
            if let Some(stream) = st.remove(id) {
                let err = protocol(&format!("stream reset by the server (error {code})"));
                let err = if code == REFUSED_STREAM { H2Error::Retry(err) } else { H2Error::Fatal(err) };
                let _ = stream.events.send(Event::Failed(err));
                return Ok(true);
            }
            Ok(false)
        }
        SETTINGS => {
            if id != 0 {
                return Err(conn_error(PROTOCOL_ERROR, "SETTINGS on non-zero stream"));
            }
            if frame.flags & ACK != 0 {
                if !frame.payload.is_empty() {
                    return Err(conn_error(FRAME_SIZE_ERROR, "SETTINGS ACK with payload"));
                }
                return Ok(false);
            }
            if frame.payload.len() % 6 != 0 {
                return Err(conn_error(FRAME_SIZE_ERROR, "bad SETTINGS frame"));
            }
            for s in frame.payload.chunks(6) {
                let key = u16::from_be_bytes([s[0], s[1]]);
                let value = read_u32(&s[2..]);
                match key {
                    SETTINGS_HEADER_TABLE_SIZE => {
                        let limit = (value as usize).min(64 * 1024);
                        st.encoder.set_max_table_size(limit);
                    }
                    SETTINGS_ENABLE_PUSH => {
                        if value > 1 {
                            return Err(conn_error(PROTOCOL_ERROR, "bad SETTINGS_ENABLE_PUSH"));
                        }
                    }
                    SETTINGS_MAX_CONCURRENT_STREAMS => st.max_streams = (value as usize).min(MAX_STREAMS_CAP),
                    SETTINGS_INITIAL_WINDOW_SIZE => {
                        if value > 0x7FFF_FFFF {
                            return Err(conn_error(FLOW_CONTROL_ERROR, "window too large"));
                        }
                        // Applies to open streams as a delta (§6.9.2).
                        let delta = value as i64 - st.peer_initial_window;
                        for stream in st.streams.values_mut() {
                            stream.send_window += delta;
                            if stream.send_window > 0x7FFF_FFFF {
                                return Err(conn_error(FLOW_CONTROL_ERROR, "stream window overflow"));
                            }
                        }
                        st.peer_initial_window = value as i64;
                    }
                    SETTINGS_MAX_FRAME_SIZE => {
                        if !(16384..=16_777_215).contains(&value) {
                            return Err(conn_error(PROTOCOL_ERROR, "bad SETTINGS_MAX_FRAME_SIZE"));
                        }
                        st.peer_max_frame = value as usize;
                    }
                    _ => {}
                }
            }
            st.frame(SETTINGS, ACK, 0, &[]);
            Ok(true)
        }
        PING => {
            if id != 0 {
                return Err(conn_error(PROTOCOL_ERROR, "PING on non-zero stream"));
            }
            if frame.payload.len() != 8 {
                return Err(conn_error(FRAME_SIZE_ERROR, "bad PING frame"));
            }
            if frame.flags & ACK == 0 {
                st.frame(PING, ACK, 0, &frame.payload);
            }
            Ok(false)
        }
        GOAWAY => {
            if id != 0 {
                return Err(conn_error(PROTOCOL_ERROR, "GOAWAY on non-zero stream"));
            }
            if frame.payload.len() < 8 {
                return Err(conn_error(FRAME_SIZE_ERROR, "bad GOAWAY frame"));
            }
            let last = read_u32(&frame.payload) & 0x7FFF_FFFF;
            st.closed = true;
            // Streams the server will not process can go elsewhere.
            let refused: Vec<u32> = st.streams.keys().copied().filter(|&s| s > last).collect();
            for s in refused {
                if let Some(stream) = st.remove(s) {
                    let _ = stream.events.send(Event::Failed(H2Error::Retry(protocol("server is going away"))));
                }
            }
            if st.streams.is_empty() {
                st.out = None;
            }
            Ok(true)
        }
        WINDOW_UPDATE => {
            if frame.payload.len() != 4 {
                return Err(conn_error(FRAME_SIZE_ERROR, "bad WINDOW_UPDATE frame"));
            }
            let increment = (read_u32(&frame.payload) & 0x7FFF_FFFF) as i64;
            if increment == 0 {
                if id == 0 {
                    return Err(conn_error(PROTOCOL_ERROR, "WINDOW_UPDATE increment 0"));
                }
                if let Some(stream) = st.remove(id) {
                    let _ = stream.events.send(Event::Failed(H2Error::Fatal(protocol("WINDOW_UPDATE increment 0"))));
                }
                st.frame(RST_STREAM, 0, id, &PROTOCOL_ERROR.to_be_bytes());
                return Ok(true);
            }
            if id == 0 {
                st.send_window += increment;
                if st.send_window > 0x7FFF_FFFF {
                    return Err(conn_error(FLOW_CONTROL_ERROR, "connection window too large"));
                }
            } else if let Some(stream) = st.streams.get_mut(&id) {
                stream.send_window += increment;
                if stream.send_window > 0x7FFF_FFFF {
                    let _ = stream.events.send(Event::Failed(H2Error::Fatal(protocol("stream window too large"))));
                    st.remove(id);
                    st.frame(RST_STREAM, 0, id, &FLOW_CONTROL_ERROR.to_be_bytes());
                }
            }
            Ok(true)
        }
        PUSH_PROMISE => Err(conn_error(PROTOCOL_ERROR, "PUSH_PROMISE although push is disabled")),
        CONTINUATION => Err(conn_error(PROTOCOL_ERROR, "unexpected CONTINUATION")),
        // PRIORITY and unknown frame types.
        _ => Ok(false),
    }
}

/// Validate decoded response headers (or trailers) per RFC 9113 §8.2 and §8.3:
/// - field names must be non-empty and lowercase;
/// - pseudo-headers must precede all regular headers;
/// - responses must have exactly one `:status` (3-digit 100..999) and no other pseudo-headers;
/// - trailers must not contain any pseudo-headers.
pub(crate) fn validate_response_headers(fields: &[hpack::Field], is_trailer: bool) -> Result<Option<u16>, &'static str> {
    let mut seen_regular = false;
    let mut status: Option<u16> = None;
    for (name, value) in fields {
        if name.is_empty() || name.iter().any(|&b| b.is_ascii_uppercase()) {
            return Err("invalid header name");
        }
        if name[0] == b':' {
            if is_trailer {
                return Err("pseudo-header in trailers");
            }
            if seen_regular {
                return Err("pseudo-header after regular header");
            }
            if name != b":status" {
                return Err("invalid response pseudo-header");
            }
            if status.is_some() {
                return Err("duplicate :status pseudo-header");
            }
            let code = std::str::from_utf8(value)
                .ok()
                .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|s| (100..1000).contains(s))
                .ok_or("invalid :status value")?;
            status = Some(code);
        } else {
            seen_regular = true;
        }
    }
    if !is_trailer && status.is_none() {
        return Err("response without :status");
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_fields(pairs: &[(&str, &str)]) -> Vec<hpack::Field> {
        pairs.iter().map(|(n, v)| (n.as_bytes().to_vec(), v.as_bytes().to_vec())).collect()
    }

    fn test_state() -> (State, Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        let now = Instant::now();
        let st = State {
            streams: HashMap::new(),
            next_stream: 1,
            max_streams: DEFAULT_MAX_STREAMS,
            peer_initial_window: 65535,
            peer_max_frame: 16384,
            encoder: hpack::Encoder::default(),
            send_window: 65535,
            unacked: 0,
            closed: false,
            out: Some(tx),
            queued: Arc::new(AtomicUsize::new(0)),
            last_read: now,
            idle_since: now,
        };
        (st, rx)
    }

    #[test]
    fn pseudo_header_validation_rules() {
        // Valid response headers.
        assert_eq!(
            validate_response_headers(&mk_fields(&[(":status", "200"), ("content-type", "text/plain")]), false),
            Ok(Some(200))
        );
        // Valid trailers (no pseudo-headers).
        assert_eq!(validate_response_headers(&mk_fields(&[("x-checksum", "abc")]), true), Ok(None));

        // Pseudo-header after regular header is malformed (RFC 9113 §8.3).
        assert!(validate_response_headers(&mk_fields(&[("x-a", "1"), (":status", "200")]), false).is_err());
        // Duplicate :status is malformed (RFC 9113 §8.3.2).
        assert!(validate_response_headers(&mk_fields(&[(":status", "200"), (":status", "200")]), false).is_err());
        // Unknown / request pseudo-header in response is malformed.
        assert!(validate_response_headers(&mk_fields(&[(":status", "200"), (":method", "GET")]), false).is_err());
        // Missing :status is malformed.
        assert!(validate_response_headers(&mk_fields(&[("content-type", "text/plain")]), false).is_err());
        // Pseudo-header in trailers is malformed.
        assert!(validate_response_headers(&mk_fields(&[(":status", "200")]), true).is_err());
        // Uppercase header name is malformed (RFC 9113 §8.2.1).
        assert!(validate_response_headers(&mk_fields(&[(":status", "200"), ("Content-Type", "text/plain")]), false).is_err());
    }

    #[test]
    fn window_update_and_settings_rfc9113_validation() {
        // WINDOW_UPDATE increment 0 on stream 0 -> PROTOCOL_ERROR.
        let (mut st, _rx) = test_state();
        let err = handle(&mut st, Frame { kind: WINDOW_UPDATE, flags: 0, stream: 0, payload: 0u32.to_be_bytes().to_vec() }, None).unwrap_err();
        assert_eq!(err.0, PROTOCOL_ERROR);

        // WINDOW_UPDATE increment 0 on a stream -> RST_STREAM(PROTOCOL_ERROR).
        let (mut st, rx) = test_state();
        let (etx, erx) = mpsc::channel();
        st.streams.insert(1, StreamState { events: etx, send_window: 65535, answered: false, got_headers: false });
        assert!(handle(&mut st, Frame { kind: WINDOW_UPDATE, flags: 0, stream: 1, payload: 0u32.to_be_bytes().to_vec() }, None).is_ok());
        assert!(matches!(erx.try_recv(), Ok(Event::Failed(H2Error::Fatal(_)))));
        let rst_bytes = rx.try_recv().unwrap();
        let rst = read_frame(&mut &rst_bytes[..], MAX_FRAME).unwrap();
        assert_eq!((rst.kind, rst.stream, read_u32(&rst.payload)), (RST_STREAM, 1, PROTOCOL_ERROR));

        // Connection window overflow > 2^31 - 1 -> FLOW_CONTROL_ERROR.
        let (mut st, _rx) = test_state();
        let err = handle(
            &mut st,
            Frame { kind: WINDOW_UPDATE, flags: 0, stream: 0, payload: 0x7FFF_FFFFu32.to_be_bytes().to_vec() },
            None,
        )
        .unwrap_err();
        assert_eq!(err.0, FLOW_CONTROL_ERROR);

        // SETTINGS_INITIAL_WINDOW_SIZE causing open stream window overflow -> FLOW_CONTROL_ERROR.
        let (mut st, _rx) = test_state();
        let (etx, _erx) = mpsc::channel();
        st.streams.insert(1, StreamState { events: etx, send_window: 0x7FFF_FFFF, answered: false, got_headers: false });
        let err = handle(
            &mut st,
            Frame { kind: SETTINGS, flags: 0, stream: 0, payload: settings_payload(&[(SETTINGS_INITIAL_WINDOW_SIZE, 70_000)]) },
            None,
        )
        .unwrap_err();
        assert_eq!(err.0, FLOW_CONTROL_ERROR);

        // SETTINGS_MAX_FRAME_SIZE bounds: < 16384 or > 16777215 -> PROTOCOL_ERROR; bounds accepted.
        let (mut st, _rx) = test_state();
        assert_eq!(
            handle(&mut st, Frame { kind: SETTINGS, flags: 0, stream: 0, payload: settings_payload(&[(SETTINGS_MAX_FRAME_SIZE, 16383)]) }, None).unwrap_err().0,
            PROTOCOL_ERROR
        );
        assert_eq!(
            handle(&mut st, Frame { kind: SETTINGS, flags: 0, stream: 0, payload: settings_payload(&[(SETTINGS_MAX_FRAME_SIZE, 16_777_216)]) }, None).unwrap_err().0,
            PROTOCOL_ERROR
        );
        assert!(handle(&mut st, Frame { kind: SETTINGS, flags: 0, stream: 0, payload: settings_payload(&[(SETTINGS_MAX_FRAME_SIZE, 16384)]) }, None).is_ok());
        assert!(handle(&mut st, Frame { kind: SETTINGS, flags: 0, stream: 0, payload: settings_payload(&[(SETTINGS_MAX_FRAME_SIZE, 16_777_215)]) }, None).is_ok());
        assert_eq!(st.peer_max_frame, 16_777_215);

        // SETTINGS_HEADER_TABLE_SIZE updates encoder max_table_size.
        assert!(handle(&mut st, Frame { kind: SETTINGS, flags: 0, stream: 0, payload: settings_payload(&[(SETTINGS_HEADER_TABLE_SIZE, 512)]) }, None).is_ok());
        assert_eq!(st.encoder.max_table_size(), 512);
    }
}
