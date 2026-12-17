//! The client against a small HTTP/2 server on 127.0.0.1. A fake TLS
//! connector hands over the plain TCP stream and claims ALPN picked `h2`.

use super::*;
use crate::{Client, Request, TlsConnector};
use slop_url::Url;
use std::collections::HashMap;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct FakeAlpn;

impl TlsConnector for FakeAlpn {
    fn connect(&self, _: &str, tcp: TcpStream) -> Result<Box<dyn crate::Stream>, NetError> {
        Ok(Box::new(tcp))
    }
    fn connect_alpn(&self, _: &str, tcp: TcpStream, alpn: &[&str]) -> Result<crate::Negotiated, NetError> {
        assert_eq!(alpn, ["h2", "http/1.1"]);
        Ok(crate::Negotiated::H2 { reader: Box::new(tcp.try_clone()?), writer: Box::new(tcp) })
    }
}

#[derive(Clone, Debug)]
struct Seen {
    conn: usize,
    stream: u32,
    fields: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn get(&self, name: &str) -> Option<&str> {
        self.fields.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Copy, Default)]
struct Behaviour {
    /// SETTINGS_INITIAL_WINDOW_SIZE the server announces.
    window: Option<u32>,
    /// Send GOAWAY and close after answering this many requests on a connection.
    goaway_after: Option<usize>,
}

struct H2Server {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    connections: Arc<AtomicUsize>,
    pongs: Arc<AtomicUsize>,
}

impl H2Server {
    fn start(behaviour: Behaviour) -> H2Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = H2Server {
            port,
            seen: Arc::default(),
            connections: Arc::default(),
            pongs: Arc::default(),
        };
        let (seen, connections, pongs) = (server.seen.clone(), server.connections.clone(), server.pongs.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let conn = connections.fetch_add(1, Ordering::SeqCst);
                let (seen, pongs) = (seen.clone(), pongs.clone());
                std::thread::spawn(move || {
                    let _ = serve(stream, conn, behaviour, &seen, &pongs);
                });
            }
        });
        server
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("https://127.0.0.1:{}{path}", self.port)).unwrap()
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve(mut tcp: TcpStream, conn: usize, behaviour: Behaviour, seen: &Mutex<Vec<Seen>>, pongs: &AtomicUsize) -> io::Result<()> {
    let mut preface = [0u8; 24];
    tcp.read_exact(&mut preface)?;
    assert_eq!(&preface[..], PREFACE);
    let mut out = Vec::new();
    let mut settings = Vec::new();
    if let Some(window) = behaviour.window {
        settings.extend_from_slice(&4u16.to_be_bytes());
        settings.extend_from_slice(&window.to_be_bytes());
    }
    write_frame(&mut out, SETTINGS, 0, 0, &settings);
    tcp.write_all(&out)?;

    let mut decoder = hpack::Decoder::default();
    let mut streams: HashMap<u32, Seen> = HashMap::new();
    let mut answered = 0;
    let mut block = Vec::new();
    loop {
        let frame = read_frame(&mut tcp, 1 << 20)?;
        let mut finished = None;
        match frame.kind {
            HEADERS | CONTINUATION => {
                if frame.kind == HEADERS {
                    block = frame_content(&frame).unwrap().to_vec();
                    let entry = streams.entry(frame.stream).or_insert(Seen { conn, stream: frame.stream, fields: vec![], body: vec![] });
                    let _ = entry;
                } else {
                    block.extend_from_slice(&frame.payload);
                }
                if frame.flags & END_HEADERS != 0 {
                    let fields = decoder.decode(&block).expect("client header block decodes");
                    let s = streams.get_mut(&frame.stream).unwrap();
                    s.fields = fields
                        .into_iter()
                        .map(|(n, v)| (String::from_utf8(n).unwrap(), String::from_utf8(v).unwrap()))
                        .collect();
                }
                // END_STREAM sits on the HEADERS frame even with CONTINUATIONs after it.
                if frame.kind == HEADERS && frame.flags & END_STREAM != 0 {
                    finished = Some(frame.stream);
                }
            }
            DATA => {
                let s = streams.get_mut(&frame.stream).unwrap();
                s.body.extend_from_slice(frame_content(&frame).unwrap());
                let mut credit = Vec::new();
                let len = (frame.payload.len() as u32).to_be_bytes();
                if !frame.payload.is_empty() {
                    write_frame(&mut credit, WINDOW_UPDATE, 0, 0, &len);
                    write_frame(&mut credit, WINDOW_UPDATE, 0, frame.stream, &len);
                    tcp.write_all(&credit)?;
                }
                if frame.flags & END_STREAM != 0 {
                    finished = Some(frame.stream);
                }
            }
            PING if frame.flags & ACK != 0 => {
                pongs.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        let Some(id) = finished else { continue };
        let request = streams.remove(&id).unwrap();
        seen.lock().unwrap().push(request.clone());
        let path = request.get(":path").unwrap_or("/").to_string();
        let body: Vec<u8> = match path.as_str() {
            "/big" => (0..100_000u32).map(|i| (i % 251) as u8).collect(),
            "/echo" => format!("got {} bytes", request.body.len()).into_bytes(),
            _ => format!("hello {path}").into_bytes(),
        };

        let mut out = Vec::new();
        write_frame(&mut out, PING, 0, 0, b"12345678");
        // The first response on a connection adds "x-server: h2test" to the
        // dynamic table; later ones refer to it as index 62.
        let mut block = hpack::encode(&[(":status", b"200"), ("content-type", b"text/plain")]);
        if answered == 0 {
            block.push(0x40);
            hpack::encode_int(&mut block, 0, 7, 8);
            block.extend_from_slice(b"x-server");
            hpack::encode_int(&mut block, 0, 7, 6);
            block.extend_from_slice(b"h2test");
        } else {
            block.push(0x80 | 62);
        }
        // An interim 103 first, then the real response split over a CONTINUATION.
        let early = hpack::encode(&[(":status", b"103"), ("link", b"</a.css>; rel=preload")]);
        write_frame(&mut out, HEADERS, END_HEADERS, id, &early);
        let (a, b) = block.split_at(2);
        write_frame(&mut out, HEADERS, 0, id, a);
        write_frame(&mut out, CONTINUATION, END_HEADERS, id, b);
        for chunk in body.chunks(16384) {
            write_frame(&mut out, DATA, 0, id, chunk);
        }
        write_frame(&mut out, DATA, END_STREAM, id, &[]);
        answered += 1;
        if behaviour.goaway_after == Some(answered) {
            let mut payload = id.to_be_bytes().to_vec();
            payload.extend_from_slice(&0u32.to_be_bytes());
            write_frame(&mut out, GOAWAY, 0, 0, &payload);
            tcp.write_all(&out)?;
            // Give the client time to read everything before the socket goes.
            std::thread::sleep(Duration::from_millis(100));
            return Ok(());
        }
        tcp.write_all(&out)?;
    }
}

fn client() -> Client {
    let mut client = Client::new().with_tls(Arc::new(FakeAlpn));
    client.timeout = Duration::from_secs(5);
    client
}

#[test]
fn get_over_h2_reuses_the_connection() {
    let server = H2Server::start(Behaviour::default());
    let client = client();
    let first = client.get(&server.url("/one?x=1")).unwrap();
    assert_eq!((first.status, first.reason.as_str()), (200, "OK"));
    assert_eq!(first.body, b"hello /one?x=1");
    assert_eq!(first.headers.get("x-server"), Some("h2test"));
    assert_eq!(first.content_type(), Some("text/plain"));
    assert!(!first.headers.contains("link"), "the 103's fields are not the response's");

    let big = client.get(&server.url("/big")).unwrap();
    assert_eq!(big.body.len(), 100_000);
    assert!(big.body.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
    // The dynamic table entry from the first response is still known.
    assert_eq!(big.headers.get("x-server"), Some("h2test"));

    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    let seen = server.seen();
    assert_eq!(seen.iter().map(|s| s.stream).collect::<Vec<_>>(), [1, 3]);
    let r = &seen[0];
    assert_eq!(r.get(":method"), Some("GET"));
    assert_eq!(r.get(":scheme"), Some("https"));
    assert_eq!(r.get(":path"), Some("/one?x=1"));
    assert_eq!(r.get(":authority"), Some(format!("127.0.0.1:{}", server.port).as_str()));
    assert!(r.get("user-agent").is_some_and(|ua| ua.starts_with("Mozilla/5.0 (") && ua.contains("SlopBrowse/")));
    // Connection-specific fields are not allowed in HTTP/2.
    assert_eq!(r.get("connection"), None);
    assert_eq!(r.get("host"), None);
    // Pseudo-headers come first.
    assert!(r.fields[..4].iter().all(|(n, _)| n.starts_with(':')));
    assert!(server.pongs.load(Ordering::SeqCst) >= 1, "PINGs are answered");
}

#[test]
fn request_body_respects_flow_control() {
    // The server lets only 1000 bytes per stream through before WINDOW_UPDATE.
    let server = H2Server::start(Behaviour { window: Some(1000), ..Default::default() });
    let client = client();
    // Make sure the server's SETTINGS have been seen before the POST.
    client.get(&server.url("/warm")).unwrap();
    let body = vec![b'x'; 70_000];
    let response = client.request(&Request::post(&server.url("/echo"), "text/plain", body)).unwrap();
    assert_eq!(response.body, b"got 70000 bytes");
    let seen = server.seen();
    assert_eq!(seen[1].get("content-length"), Some("70000"));
    assert_eq!(seen[1].body.len(), 70_000);
}

#[test]
fn concurrent_requests_share_one_connection() {
    let server = H2Server::start(Behaviour::default());
    let mut client = client();
    // Far more requests than the HTTP/1.1 cap: over HTTP/2 none of them waits for a slot.
    client.max_connections_per_host = 2;
    client.h2_connections_per_origin = 1;
    let client = Arc::new(client);
    client.get(&server.url("/first")).unwrap();
    let handles: Vec<_> = (0..24)
        .map(|i| {
            let (client, url) = (client.clone(), server.url(&format!("/r{i}")));
            std::thread::spawn(move || client.get(&url).unwrap().body)
        })
        .collect();
    for (i, h) in handles.into_iter().enumerate() {
        assert_eq!(h.join().unwrap(), format!("hello /r{i}").into_bytes());
    }
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    assert_eq!(client.h2_count(), 1);
    let mut streams: Vec<u32> = server.seen().iter().map(|s| s.stream).collect();
    streams.sort();
    assert_eq!(streams, (0..25).map(|i| 1 + 2 * i).collect::<Vec<u32>>());
}

#[test]
fn a_busy_origin_spreads_over_a_few_connections() {
    let server = H2Server::start(Behaviour::default());
    let client = client();
    client.set_cache_size(0);
    let client = Arc::new(client);
    client.get(&server.url("/first")).unwrap();
    let handles: Vec<_> = (0..40)
        .map(|_| {
            let (client, url) = (client.clone(), server.url("/big"));
            std::thread::spawn(move || client.get(&url).unwrap().body.len())
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().unwrap(), 100_000);
    }
    let connections = server.connections.load(Ordering::SeqCst);
    assert!((1..=3).contains(&connections), "{connections} connections");
    assert!(client.h2_count() <= 3);
}

#[test]
fn goaway_moves_to_a_new_connection() {
    let server = H2Server::start(Behaviour { goaway_after: Some(1), ..Default::default() });
    let client = client();
    assert_eq!(client.get(&server.url("/a")).unwrap().body, b"hello /a");
    assert_eq!(client.get(&server.url("/b")).unwrap().body, b"hello /b");
    assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    let seen = server.seen();
    assert_eq!((seen[0].conn, seen[1].conn), (0, 1));
}

/// Talks to real HTTP/2 servers: `cargo test -p slop_net -- --ignored live_h2 --nocapture`.
#[test]
#[ignore]
fn live_h2() {
    let client = Client::new();
    for address in [
        "https://www.google.com/",
        "https://github.com/",
        "https://sv.wikipedia.org/wiki/Portal:Huvudsida",
        "https://www.svt.se/",
        "https://www.cloudflare.com/",
        "https://crates.io/",
    ] {
        let url = Url::parse(address).unwrap();
        let started = std::time::Instant::now();
        let response = client.get(&url).unwrap();
        let again = client.get_with(&url, &crate::RequestOptions::reload()).unwrap();
        println!(
            "{address} -> {} {} bytes, again {} {} bytes, {:?}",
            response.status,
            response.body.len(),
            again.status,
            again.body.len(),
            started.elapsed()
        );
        assert!(response.is_success() && again.is_success());
    }
    let h2 = client.h2_count();
    println!("idle HTTP/2 connections: {h2}");
    assert!(h2 > 0);
}

#[test]
fn http2_can_be_turned_off() {
    let mut client = client();
    client.http2 = false;
    // With HTTP/2 off the fake connector is used without ALPN, so the
    // client speaks HTTP/1.1 to a server that understands only HTTP/2 and
    // fails; what matters is that no preface was sent.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        // Read the whole request head before answering: closing the socket
        // with request bytes still unread makes the OS reset the connection
        // (on Windows), and the client then sees an error instead of the 204.
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") && s.read_exact(&mut byte).is_ok() {
            request.push(byte[0]);
        }
        s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        let mut first = [0u8; 4];
        first.copy_from_slice(&request[..4.min(request.len())]);
        first
    });
    let url = Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap();
    assert_eq!(client.get(&url).unwrap().status, 204);
    assert_eq!(&handle.join().unwrap(), b"GET ");
}

/// Fetches the URLs listed in the file `SLOP_URLS` (one per line) with
/// `SLOP_THREADS` threads (default 8), over HTTP/2 and then over HTTP/1.1,
/// and prints how long each took: `SLOP_URLS=urls.txt cargo test -p
/// slop_net --release -- --ignored live_parallel --nocapture`.
#[test]
#[ignore]
fn live_parallel() {
    let Some(list) = std::env::var_os("SLOP_URLS") else { return };
    let urls: Vec<Url> = std::fs::read_to_string(list).unwrap().lines().filter_map(|l| Url::parse(l.trim()).ok()).collect();
    let threads: usize = std::env::var("SLOP_THREADS").ok().and_then(|s| s.parse().ok()).unwrap_or(8);
    for http2 in [true, false, true, false] {
        let mut client = Client::new();
        client.http2 = http2;
        client.set_cache_size(0);
        let client = Arc::new(client);
        let next = Arc::new(AtomicUsize::new(0));
        let urls = Arc::new(urls.clone());
        let started = std::time::Instant::now();
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                let (client, next, urls) = (client.clone(), next.clone(), urls.clone());
                std::thread::spawn(move || {
                    let mut bytes = 0;
                    loop {
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        let Some(url) = urls.get(i) else { break bytes };
                        bytes += client.get(url).map(|r| r.body.len()).unwrap_or(0);
                    }
                })
            })
            .collect();
        let bytes: usize = workers.into_iter().map(|w| w.join().unwrap()).sum();
        let took = started.elapsed();
        println!("http2={http2}: {} URLs, {} KiB in {took:?}, {:.0} KiB/s", urls.len(), bytes / 1024, bytes as f64 / 1024.0 / took.as_secs_f64());
    }
}
