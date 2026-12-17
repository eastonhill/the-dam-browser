//! The multiplexer in [`conn`](super::conn) against a fake server over
//! in-memory pipes. Each test plays the server's side frame by frame while
//! requests run on their own threads.

use super::conn::Connection;
use super::*;
use crate::http::{Headers, RawResponse};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// One direction of an in-memory connection.
#[derive(Default)]
struct Pipe {
    /// The bytes in flight, and whether the pipe is closed.
    buf: Mutex<(VecDeque<u8>, bool)>,
    ready: Condvar,
}

impl Pipe {
    fn close(&self) {
        self.buf.lock().unwrap().1 = true;
        self.ready.notify_all();
    }

    /// Wait until bytes are there (true) or the pipe closed or `deadline` passed (false).
    fn wait(&self, deadline: Option<Instant>) -> bool {
        let mut g = self.buf.lock().unwrap();
        loop {
            if !g.0.is_empty() {
                return true;
            }
            if g.1 {
                return false;
            }
            match deadline {
                None => g = self.ready.wait(g).unwrap(),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return false;
                    }
                    g = self.ready.wait_timeout(g, d - now).unwrap().0;
                }
            }
        }
    }

    fn read_into(&self, out: &mut [u8], deadline: Option<Instant>) -> io::Result<usize> {
        if !self.wait(deadline) {
            let g = self.buf.lock().unwrap();
            if g.1 && g.0.is_empty() {
                return Ok(0);
            }
            return Err(io::Error::new(io::ErrorKind::TimedOut, "nothing to read"));
        }
        let mut g = self.buf.lock().unwrap();
        let n = out.len().min(g.0.len());
        for byte in out.iter_mut().take(n) {
            *byte = g.0.pop_front().unwrap();
        }
        Ok(n)
    }

    fn write(&self, data: &[u8]) -> io::Result<()> {
        let mut g = self.buf.lock().unwrap();
        if g.1 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
        }
        g.0.extend(data);
        drop(g);
        self.ready.notify_all();
        Ok(())
    }
}

struct PipeReader(Arc<Pipe>);

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.read_into(out, None)
    }
}

struct PipeWriter(Arc<Pipe>);

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write(data)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A request as the fake server saw it.
#[derive(Debug)]
struct Seen {
    stream: u32,
    path: String,
    end_stream: bool,
}

/// The server's end.
struct Peer {
    from_client: Arc<Pipe>,
    to_client: Arc<Pipe>,
    decoder: hpack::Decoder,
    /// The connection shut its transport down.
    shut: Arc<AtomicBool>,
}

const WAIT: Duration = Duration::from_secs(5);

impl Peer {
    /// A connection and its server, past the client preface.
    fn start() -> (Arc<Connection>, Peer) {
        let (c2s, s2c) = (Arc::new(Pipe::default()), Arc::new(Pipe::default()));
        let shut = Arc::new(AtomicBool::new(false));
        let (a, b, flag) = (c2s.clone(), s2c.clone(), shut.clone());
        let conn = Connection::start(
            Box::new(PipeReader(s2c.clone())),
            Box::new(PipeWriter(c2s.clone())),
            Box::new(move || {
                flag.store(true, Ordering::SeqCst);
                a.close();
                b.close();
            }),
        )
        .unwrap();
        let peer = Peer { from_client: c2s, to_client: s2c, decoder: hpack::Decoder::default(), shut };
        let mut preface = [0u8; 24];
        peer.read_exact(&mut preface);
        assert_eq!(&preface[..], PREFACE);
        let settings = peer.frame();
        assert_eq!((settings.kind, settings.flags), (SETTINGS, 0));
        let window = peer.frame();
        assert_eq!((window.kind, window.stream), (WINDOW_UPDATE, 0));
        // The server's own (empty) SETTINGS.
        peer.send(SETTINGS, 0, 0, &[]);
        (Arc::new(conn), peer)
    }

    fn read_exact(&self, out: &mut [u8]) {
        let deadline = Instant::now() + WAIT;
        let mut got = 0;
        while got < out.len() {
            let n = self.from_client.read_into(&mut out[got..], Some(deadline)).expect("the client kept writing");
            assert!(n > 0, "the client closed the connection");
            got += n;
        }
    }

    /// The next frame from the client, if one starts within `wait`.
    fn try_frame(&self, wait: Duration) -> Option<Frame> {
        if !self.from_client.wait(Some(Instant::now() + wait)) {
            return None;
        }
        let mut head = [0u8; 9];
        self.read_exact(&mut head);
        let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
        let mut payload = vec![0; len];
        self.read_exact(&mut payload);
        let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7FFF_FFFF;
        Some(Frame { kind: head[3], flags: head[4], stream, payload })
    }

    fn frame(&self) -> Frame {
        self.try_frame(WAIT).expect("a frame from the client")
    }

    /// The next frame of one of `kinds`, skipping the rest.
    fn next_of(&self, kinds: &[u8]) -> Frame {
        loop {
            let f = self.frame();
            if kinds.contains(&f.kind) {
                return f;
            }
        }
    }

    /// Frames of `kinds` arriving within `wait`.
    fn frames_within(&self, wait: Duration, kinds: &[u8]) -> Vec<Frame> {
        let deadline = Instant::now() + wait;
        let mut out = Vec::new();
        while let Some(f) = self.try_frame(deadline.saturating_duration_since(Instant::now())) {
            if kinds.contains(&f.kind) {
                out.push(f);
            }
        }
        out
    }

    /// The next request head.
    fn request(&mut self) -> Seen {
        let f = self.next_of(&[HEADERS]);
        assert!(f.flags & END_HEADERS != 0);
        let fields = self.decoder.decode(frame_content(&f).unwrap()).unwrap();
        let path = fields.iter().find(|(n, _)| n == b":path").map(|(_, v)| String::from_utf8(v.clone()).unwrap()).unwrap();
        Seen { stream: f.stream, path, end_stream: f.flags & END_STREAM != 0 }
    }

    fn send(&self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let mut out = Vec::new();
        write_frame(&mut out, kind, flags, stream, payload);
        let _ = self.to_client.write(&out);
    }

    fn settings(&self, settings: &[(u16, u32)]) {
        self.send(SETTINGS, 0, 0, &settings_payload(settings));
        // Once the ACK is back, the client has applied them.
        loop {
            let f = self.next_of(&[SETTINGS]);
            if f.flags & ACK != 0 {
                break;
            }
        }
    }

    fn head(&self, stream: u32, status: &str, end: bool) {
        let block = hpack::encode(&[(":status", status.as_bytes()), ("content-type", b"text/plain")]);
        self.send(HEADERS, END_HEADERS | if end { END_STREAM } else { 0 }, stream, &block);
    }

    fn data(&self, stream: u32, bytes: &[u8], end: bool) {
        self.send(DATA, if end { END_STREAM } else { 0 }, stream, bytes);
    }

    fn reset(&self, stream: u32, code: u32) {
        self.send(RST_STREAM, 0, stream, &code.to_be_bytes());
    }

    fn goaway(&self, last: u32) {
        let mut payload = last.to_be_bytes().to_vec();
        payload.extend_from_slice(&NO_ERROR.to_be_bytes());
        self.send(GOAWAY, 0, 0, &payload);
    }
}

type Pending = JoinHandle<Result<RawResponse, H2Error>>;

fn request(conn: &Arc<Connection>, method: &str, path: &str, body: Option<Vec<u8>>, timeout: Duration) -> Pending {
    let (conn, method, path) = (conn.clone(), method.to_string(), path.to_string());
    std::thread::spawn(move || conn.exchange(&method, "https", "example.test", &path, &Headers::new(), body.as_deref(), timeout, &mut |_| {}))
}

fn get(conn: &Arc<Connection>, path: &str) -> Pending {
    request(conn, "GET", path, None, WAIT)
}

fn body(pending: Pending) -> String {
    let response = pending.join().unwrap().expect("a response");
    assert_eq!(response.status, 200);
    String::from_utf8(response.body).unwrap()
}

fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < WAIT, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Requests `paths` at once; returns the stream id of each path.
fn open_all(conn: &Arc<Connection>, peer: &mut Peer, paths: &[&str]) -> (Vec<Pending>, HashMap<String, u32>) {
    let pending: Vec<Pending> = paths.iter().map(|p| get(conn, p)).collect();
    let mut ids = HashMap::new();
    for _ in paths {
        let seen = peer.request();
        assert!(seen.end_stream, "a GET has no body");
        ids.insert(seen.path, seen.stream);
    }
    (pending, ids)
}

#[test]
fn concurrent_streams_interleave() {
    let (conn, mut peer) = Peer::start();
    let (pending, ids) = open_all(&conn, &mut peer, &["/a", "/b", "/c"]);
    let mut streams: Vec<u32> = ids.values().copied().collect();
    streams.sort();
    assert_eq!(streams, [1, 3, 5], "client streams are odd and increase");
    assert_eq!(conn.open_streams(), 3);

    // Heads in reverse order, then the bodies a piece at a time, round-robin.
    for path in ["/c", "/b", "/a"] {
        peer.head(ids[path], "200", false);
    }
    for round in 0..3 {
        for path in ["/b", "/a", "/c"] {
            peer.data(ids[path], format!("{path}{round}").as_bytes(), round == 2);
        }
    }
    let bodies: Vec<String> = pending.into_iter().map(body).collect();
    assert_eq!(bodies, ["/a0/a1/a2", "/b0/b1/b2", "/c0/c1/c2"]);
    assert_eq!(conn.open_streams(), 0);
    assert!(conn.is_usable());
}

#[test]
fn header_table_follows_frame_order_across_streams() {
    let (conn, mut peer) = Peer::start();
    let (pending, ids) = open_all(&conn, &mut peer, &["/x", "/y"]);
    // The first response adds "x-server: fake" to the dynamic table; the
    // second, on another stream, refers to it by index.
    let mut first = hpack::encode(&[(":status", b"200")]);
    first.push(0x40);
    hpack::encode_int(&mut first, 0, 7, 8);
    first.extend_from_slice(b"x-server");
    hpack::encode_int(&mut first, 0, 7, 4);
    first.extend_from_slice(b"fake");
    peer.send(HEADERS, END_HEADERS, ids["/y"], &first);
    let mut second = hpack::encode(&[(":status", b"200")]);
    second.push(0x80 | 62);
    peer.send(HEADERS, END_HEADERS | END_STREAM, ids["/x"], &second);
    peer.data(ids["/y"], b"y", true);
    for p in pending {
        let response = p.join().unwrap().unwrap();
        assert_eq!(response.headers.get("x-server"), Some("fake"));
    }
}

#[test]
fn ping_is_answered() {
    let (_conn, peer) = Peer::start();
    peer.send(PING, 0, 0, b"pingpong");
    let pong = peer.next_of(&[PING]);
    assert_eq!((pong.flags, pong.payload.as_slice()), (ACK, &b"pingpong"[..]));
}

#[test]
fn max_concurrent_streams_queues_the_rest() {
    let (conn, mut peer) = Peer::start();
    peer.settings(&[(SETTINGS_MAX_CONCURRENT_STREAMS, 2)]);
    let pending: Vec<Pending> = ["/1", "/2", "/3", "/4"].iter().map(|p| get(&conn, p)).collect();
    let first = peer.request();
    let second = peer.request();
    // The other two wait for a free stream.
    assert!(peer.frames_within(Duration::from_millis(200), &[HEADERS]).is_empty());
    assert_eq!(conn.open_streams(), 2);

    peer.head(first.stream, "200", false);
    peer.data(first.stream, first.path.as_bytes(), true);
    let third = peer.request();
    assert!(peer.frames_within(Duration::from_millis(100), &[HEADERS]).is_empty());
    for seen in [&second, &third] {
        peer.head(seen.stream, "200", false);
        peer.data(seen.stream, seen.path.as_bytes(), true);
    }
    let fourth = peer.request();
    peer.head(fourth.stream, "200", true);
    let mut paths: Vec<String> = [&first, &second, &third, &fourth].iter().map(|s| s.path.clone()).collect();
    paths.sort();
    assert_eq!(paths, ["/1", "/2", "/3", "/4"]);
    for (p, path) in pending.into_iter().zip(["/1", "/2", "/3", "/4"]) {
        let b = body(p);
        assert!(b == path || b.is_empty(), "{b} for {path}");
    }
}

#[test]
fn received_data_is_credited_back() {
    let (conn, mut peer) = Peer::start();
    let (pending, ids) = open_all(&conn, &mut peer, &["/big", "/small"]);
    let big = ids["/big"];
    peer.head(big, "200", false);
    // 2 MiB on one stream: past the refill point, so credit comes back for
    // both the stream and the connection.
    let chunk = vec![7u8; 16384];
    for _ in 0..128 {
        peer.data(big, &chunk, false);
    }
    let (mut stream_credit, mut conn_credit) = (0u64, 0u64);
    let deadline = Instant::now() + WAIT;
    while (stream_credit < WINDOW_REFILL as u64 || conn_credit < WINDOW_REFILL as u64) && Instant::now() < deadline {
        if let Some(f) = peer.try_frame(Duration::from_millis(50)) {
            if f.kind == WINDOW_UPDATE {
                let n = u32::from_be_bytes(f.payload[..4].try_into().unwrap()) as u64;
                if f.stream == 0 { conn_credit += n } else { assert_eq!(f.stream, big); stream_credit += n }
            }
        }
    }
    assert!(stream_credit >= WINDOW_REFILL as u64 && conn_credit >= WINDOW_REFILL as u64, "{stream_credit} {conn_credit}");
    // The other stream was never held up by the big one.
    peer.head(ids["/small"], "200", false);
    peer.data(ids["/small"], b"small", true);
    peer.data(big, b"", true);
    let mut it = pending.into_iter();
    assert_eq!(it.next().unwrap().join().unwrap().unwrap().body.len(), 128 * 16384);
    assert_eq!(body(it.next().unwrap()), "small");
}

/// Collect DATA bytes for `stream` until nothing more comes for a while.
fn data_until_quiet(peer: &Peer, stream: u32) -> (usize, bool) {
    let mut total = 0;
    let mut ended = false;
    for f in peer.frames_within(Duration::from_millis(250), &[DATA]) {
        assert_eq!(f.stream, stream);
        total += f.payload.len();
        ended |= f.flags & END_STREAM != 0;
    }
    (total, ended)
}

#[test]
fn request_body_waits_for_the_stream_window() {
    let (conn, mut peer) = Peer::start();
    peer.settings(&[(SETTINGS_INITIAL_WINDOW_SIZE, 100)]);
    let post = request(&conn, "POST", "/upload", Some(vec![b'x'; 1000]), WAIT);
    let seen = peer.request();
    assert!(!seen.end_stream);
    assert_eq!(data_until_quiet(&peer, seen.stream), (100, false));
    peer.send(WINDOW_UPDATE, 0, seen.stream, &400u32.to_be_bytes());
    assert_eq!(data_until_quiet(&peer, seen.stream), (400, false));
    peer.send(WINDOW_UPDATE, 0, seen.stream, &1000u32.to_be_bytes());
    assert_eq!(data_until_quiet(&peer, seen.stream), (500, true));
    peer.head(seen.stream, "200", false);
    peer.data(seen.stream, b"thanks", true);
    assert_eq!(body(post), "thanks");
}

#[test]
fn request_body_waits_for_the_connection_window() {
    let (conn, mut peer) = Peer::start();
    peer.settings(&[(SETTINGS_INITIAL_WINDOW_SIZE, 1 << 20)]);
    let post = request(&conn, "POST", "/upload", Some(vec![b'x'; 70_000]), WAIT);
    let seen = peer.request();
    // The connection window starts at 65535 and the server gave no more.
    assert_eq!(data_until_quiet(&peer, seen.stream), (65_535, false));
    peer.send(WINDOW_UPDATE, 0, 0, &10_000u32.to_be_bytes());
    assert_eq!(data_until_quiet(&peer, seen.stream), (70_000 - 65_535, true));
    peer.head(seen.stream, "200", true);
    assert_eq!(body(post), "");
}

#[test]
fn goaway_mid_flight() {
    let (conn, mut peer) = Peer::start();
    let (pending, ids) = open_all(&conn, &mut peer, &["/1", "/2", "/3"]);
    let mut by_stream: Vec<(u32, &str)> = ids.iter().map(|(p, &s)| (s, p.as_str())).collect();
    by_stream.sort();
    peer.head(1, "200", false);
    // The server will finish streams 1 and 3 but never looked at 5.
    peer.goaway(3);
    wait_for("the connection to stop taking streams", || !conn.is_usable());
    let late = get(&conn, "/late").join().unwrap();
    assert!(matches!(late, Err(H2Error::Retry(_))), "a new request goes elsewhere");
    peer.data(1, b"one", true);
    peer.head(3, "200", false);
    peer.data(3, b"three", true);
    let results: HashMap<&str, Result<RawResponse, H2Error>> =
        ["/1", "/2", "/3"].into_iter().zip(pending).map(|(p, h)| (p, h.join().unwrap())).collect();
    let path_of = |s: u32| by_stream.iter().find(|(id, _)| *id == s).unwrap().1;
    assert_eq!(results[path_of(1)].as_ref().unwrap().body, b"one");
    assert_eq!(results[path_of(3)].as_ref().unwrap().body, b"three");
    assert!(matches!(results[path_of(5)], Err(H2Error::Retry(_))), "stream 5 is safe to retry");
    // With its last stream done, the connection closes.
    wait_for("the transport to be shut down", || peer.shut.load(Ordering::SeqCst));
}

#[test]
fn reset_of_one_stream_spares_the_others() {
    let (conn, mut peer) = Peer::start();
    let (pending, ids) = open_all(&conn, &mut peer, &["/a", "/b", "/c"]);
    peer.head(ids["/a"], "200", false);
    peer.reset(ids["/a"], CANCEL);
    peer.reset(ids["/c"], REFUSED_STREAM);
    peer.head(ids["/b"], "200", false);
    peer.data(ids["/b"], b"fine", true);
    let mut it = pending.into_iter();
    assert!(matches!(it.next().unwrap().join().unwrap(), Err(H2Error::Fatal(_))));
    assert_eq!(body(it.next().unwrap()), "fine");
    assert!(matches!(it.next().unwrap().join().unwrap(), Err(H2Error::Retry(_))), "a refused stream can be retried");
    assert!(conn.is_usable());
    // Late frames for the reset stream are ignored.
    peer.data(ids["/a"], b"late", true);
    let again = get(&conn, "/again");
    let seen = peer.request();
    peer.head(seen.stream, "200", false);
    peer.data(seen.stream, b"again", true);
    assert_eq!(body(again), "again");
}

#[test]
fn a_cancelled_request_resets_its_stream() {
    let (conn, mut peer) = Peer::start();
    let slow = request(&conn, "GET", "/slow", None, Duration::from_millis(300));
    let seen = peer.request();
    // Keep the connection busy (PINGs) without answering the request.
    let deadline = Instant::now() + WAIT;
    let reset = loop {
        assert!(Instant::now() < deadline, "no RST_STREAM");
        match peer.try_frame(Duration::from_millis(50)) {
            Some(f) if f.kind == RST_STREAM => break f,
            Some(_) => {}
            None => peer.send(PING, 0, 0, b"stayhere"),
        }
    };
    assert_eq!(reset.stream, seen.stream);
    assert_eq!(u32::from_be_bytes(reset.payload[..4].try_into().unwrap()), CANCEL);
    let Err(err) = slow.join().unwrap() else { panic!("the request timed out") };
    // A GET with no answer yet may be sent again.
    assert!(matches!(err, H2Error::Retry(NetError::Io(ref e)) if e.kind() == io::ErrorKind::TimedOut), "{err:?}");
    // The answer arriving late is dropped (and its credit given back), and
    // the connection goes on.
    peer.head(seen.stream, "200", false);
    peer.data(seen.stream, &[0; 1000], true);
    assert!(conn.is_usable());
    let next = get(&conn, "/next");
    let seen = peer.request();
    peer.head(seen.stream, "200", true);
    assert_eq!(body(next), "");
}

/// A stream that waits longer than the timeout for its turn, while the
/// connection keeps receiving frames, still gets its answer (a server that
/// sends a page's images one after another on a slow line).
#[test]
fn a_stream_waiting_its_turn_on_a_live_connection_is_answered() {
    let (conn, mut peer) = Peer::start();
    let slow = request(&conn, "GET", "/late", None, Duration::from_millis(300));
    let seen = peer.request();
    let answer_at = Instant::now() + Duration::from_millis(700);
    while Instant::now() < answer_at {
        if peer.try_frame(Duration::from_millis(50)).is_none() {
            peer.send(PING, 0, 0, b"stayhere");
        }
    }
    peer.head(seen.stream, "200", false);
    peer.data(seen.stream, b"late", true);
    assert_eq!(body(slow), "late");
}

/// Time out the request `method path` (with `body`) after the peer did
/// `answer` to it, keeping the connection alive with PINGs meanwhile.
fn timed_out(method: &str, body: Option<&[u8]>, answer: impl FnOnce(&mut Peer, u32)) -> H2Error {
    let (conn, mut peer) = Peer::start();
    let slow = request(&conn, method, "/slow", body.map(<[u8]>::to_vec), Duration::from_millis(300));
    let seen = peer.request();
    answer(&mut peer, seen.stream);
    let deadline = Instant::now() + WAIT;
    while !slow.is_finished() {
        assert!(Instant::now() < deadline, "the request never timed out");
        if peer.try_frame(Duration::from_millis(50)).is_none() {
            peer.send(PING, 0, 0, b"stayhere");
        }
    }
    match slow.join().unwrap() {
        Err(e) => e,
        Ok(_) => panic!("the request timed out"),
    }
}

#[test]
fn only_a_safe_request_without_an_answer_is_retried_after_a_timeout() {
    assert!(matches!(timed_out("GET", None, |_, _| {}), H2Error::Retry(_)));
    assert!(matches!(timed_out("HEAD", None, |_, _| {}), H2Error::Retry(_)));
    // The server may have acted on a POST.
    assert!(matches!(timed_out("POST", Some(b"x=1"), |_, _| {}), H2Error::Fatal(_)));
    // It began answering: the response is the server's, not to be asked again.
    assert!(matches!(timed_out("GET", None, |p, s| p.head(s, "200", false)), H2Error::Fatal(_)));
}

#[test]
fn a_silent_server_fails_the_connection() {
    let (conn, mut peer) = Peer::start();
    let pending = request(&conn, "GET", "/", None, Duration::from_millis(200));
    peer.request();
    assert!(pending.join().unwrap().is_err());
    // Nothing came on the whole connection for the timeout: it is given up.
    assert!(!conn.is_usable());
    wait_for("the transport to be shut down", || peer.shut.load(Ordering::SeqCst));
}

#[test]
fn connection_loss_fails_open_streams() {
    let (conn, mut peer) = Peer::start();
    let (pending, ids) = open_all(&conn, &mut peer, &["/answered", "/unanswered"]);
    peer.head(ids["/answered"], "200", false);
    peer.data(ids["/answered"], b"partial", false);
    wait_for("the data to arrive", || peer.to_client.buf.lock().unwrap().0.is_empty());
    peer.to_client.close();
    let mut it = pending.into_iter();
    assert!(matches!(it.next().unwrap().join().unwrap(), Err(H2Error::Fatal(_))), "an answered stream may have had effects");
    assert!(matches!(it.next().unwrap().join().unwrap(), Err(H2Error::Retry(_))), "an unanswered one can be retried");
    assert!(!conn.is_usable());
}

#[test]
fn protocol_error_sends_goaway() {
    let (conn, mut peer) = Peer::start();
    let pending = get(&conn, "/");
    peer.request();
    // A CONTINUATION out of nowhere is a connection error.
    peer.send(CONTINUATION, END_HEADERS, 1, &[]);
    let goaway = peer.next_of(&[GOAWAY]);
    assert_eq!(u32::from_be_bytes(goaway.payload[4..8].try_into().unwrap()), PROTOCOL_ERROR);
    assert!(matches!(pending.join().unwrap(), Err(H2Error::Retry(_))));
    assert!(!conn.is_usable());
}
