//! Client tests against a small canned-response server on 127.0.0.1.

use super::*;
use std::io::{BufRead, BufReader, Read};
use std::net::{Shutdown, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};

const TEXT: &[u8] = b"hello hello hello hello, compressed world!\n";
/// `TEXT` through `gzip`, `zlib.compress` and a raw deflate stream.
const GZIP: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xcb\x48\xcd\xc9\xc9\x57\xc8\x40\x27\x75\x14\x92\xf3\x73\x0b\x8a\x52\x8b\x8b\x53\x53\x14\xca\xf3\x8b\x72\x52\x14\xb9\x00\xfc\x3e\x8b\xc6\x2b\x00\x00\x00";
const ZLIB: &[u8] = b"\x78\x9c\xcb\x48\xcd\xc9\xc9\x57\xc8\x40\x27\x75\x14\x92\xf3\x73\x0b\x8a\x52\x8b\x8b\x53\x53\x14\xca\xf3\x8b\x72\x52\x14\xb9\x00\x60\xd0\x0f\xa5";
const RAW_DEFLATE: &[u8] = b"\xcb\x48\xcd\xc9\xc9\x57\xc8\x40\x27\x75\x14\x92\xf3\x73\x0b\x8a\x52\x8b\x8b\x53\x53\x14\xca\xf3\x8b\x72\x52\x14\xb9\x00";

/// One request as the server received it.
#[derive(Clone)]
struct Seen {
    /// Which accepted socket it arrived on, counting from 0.
    conn: usize,
    method: String,
    target: String,
    headers: Headers,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)
    }
}

/// What the server does with a request.
struct Reply {
    bytes: Vec<u8>,
    /// Close the socket after writing `bytes`.
    close: bool,
}

/// A response with a `Content-Length`, given the status line tail and extra header lines.
fn reply(status: &str, headers: &[&str], body: &[u8]) -> Reply {
    let mut bytes = format!("HTTP/1.1 {status}\r\n").into_bytes();
    for header in headers {
        bytes.extend_from_slice(format!("{header}\r\n").as_bytes());
    }
    bytes.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    bytes.extend_from_slice(body);
    Reply { bytes, close: false }
}

fn ok(headers: &[&str], body: &str) -> Reply {
    reply("200 OK", headers, body.as_bytes())
}

/// Exactly these bytes, keeping the connection open.
fn raw(bytes: impl AsRef<[u8]>) -> Reply {
    Reply { bytes: bytes.as_ref().to_vec(), close: false }
}

impl Reply {
    fn close(mut self) -> Reply {
        self.close = true;
        self
    }
}

struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    connections: Arc<AtomicUsize>,
}

impl Server {
    /// Serve `handler(request, number of earlier requests)` until the test ends.
    fn start(handler: impl Fn(&Seen, usize) -> Reply + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(handler);
        let (log, count) = (seen.clone(), connections.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let conn = count.fetch_add(1, Ordering::SeqCst);
                let (log, handler) = (log.clone(), handler.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    while let Some(request) = read_request(&mut reader, conn) {
                        let index = {
                            let mut log = log.lock().unwrap();
                            log.push(request.clone());
                            log.len() - 1
                        };
                        let reply = handler(&request, index);
                        let stream = reader.get_mut();
                        if stream.write_all(&reply.bytes).is_err() || reply.close {
                            let _ = stream.shutdown(Shutdown::Both);
                            break;
                        }
                    }
                });
            }
        });
        Server { port, seen, connections }
    }

    fn url(&self, path: &str) -> Url {
        self.url_on("127.0.0.1", path)
    }

    fn url_on(&self, host: &str, path: &str) -> Url {
        Url::parse(&format!("http://{host}:{}{path}", self.port)).unwrap()
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

fn read_request(reader: &mut BufReader<TcpStream>, conn: usize) -> Option<Seen> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next()?.to_string(), parts.next()?.to_string());
    let mut headers = Headers::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push(name.trim(), value.trim());
    }
    let length = headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Seen { conn, method, target, headers, body })
}

fn client() -> Client {
    let mut client = Client::new();
    client.timeout = Duration::from_secs(5);
    client
}

fn text(response: &Response) -> String {
    String::from_utf8_lossy(&response.body).into_owned()
}

#[test]
fn client_is_shareable() {
    fn check<T: Send + Sync>() {}
    check::<Client>();
}

// ---- Connections ----

#[test]
fn keep_alive_reuses_the_connection() {
    let server = Server::start(|request, _| ok(&[], &format!("you asked for {}", request.target)));
    let client = client();
    for path in ["/a", "/b", "/c"] {
        let response = client.get(&server.url(path)).unwrap();
        assert_eq!(text(&response), format!("you asked for {path}"));
    }
    let seen = server.seen();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|r| r.conn == 0));
    assert_eq!(server.connections(), 1);
    assert_eq!(seen[0].header("connection"), Some("keep-alive"));
    assert_eq!(client.pool.idle_count(), 1);
    client.close_idle_connections();
    assert_eq!(client.pool.idle_count(), 0);
}

#[test]
fn every_framing_leaves_the_connection_in_sync() {
    let server = Server::start(|request, _| match request.target.as_str() {
        "/chunked" => raw("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n1;x=y\r\n \r\n5\r\nworld\r\n0\r\nX-Trailer: 1\r\nX-More: 2\r\n\r\n"),
        "/empty" => raw("HTTP/1.1 204 No Content\r\n\r\n"),
        "/early" => raw("HTTP/1.1 103 Early Hints\r\nLink: </x.css>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi"),
        "/head" => raw("HTTP/1.1 200 OK\r\nContent-Length: 1234\r\nContent-Encoding: gzip\r\n\r\n"),
        "/unmodified" => raw("HTTP/1.1 304 Not Modified\r\nContent-Length: 99\r\n\r\n"),
        _ => ok(&[], "plain"),
    });
    let client = client();
    assert_eq!(text(&client.get(&server.url("/chunked")).unwrap()), "hello world");
    let empty = client.get(&server.url("/empty")).unwrap();
    assert_eq!((empty.status, empty.body.len()), (204, 0));
    assert_eq!(text(&client.get(&server.url("/early")).unwrap()), "hi");
    let head = client.request(&Request::head(&server.url("/head"))).unwrap();
    assert_eq!((head.status, head.body.len()), (200, 0));
    assert_eq!(head.headers.get("content-length"), Some("1234"));
    let unmodified = client.request(&Request::get(&server.url("/unmodified")).with_header("If-None-Match", "\"x\"")).unwrap();
    assert_eq!((unmodified.status, unmodified.body.len()), (304, 0));
    assert_eq!(text(&client.get(&server.url("/plain")).unwrap()), "plain");
    let seen = server.seen();
    assert_eq!(seen.len(), 6);
    assert_eq!(seen[3].method, "HEAD");
    assert_eq!(server.connections(), 1);
}

#[test]
fn connection_close_is_honoured() {
    let server = Server::start(|request, _| match request.target.as_str() {
        "/close" => ok(&["Connection: close"], "bye").close(),
        "/http10" => raw("HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nold").close(),
        "/until-eof" => raw("HTTP/1.1 200 OK\r\n\r\nall the way to the end").close(),
        _ => ok(&[], "hi"),
    });
    let client = client();
    assert_eq!(text(&client.get(&server.url("/close")).unwrap()), "bye");
    assert_eq!(client.pool.idle_count(), 0);
    assert_eq!(text(&client.get(&server.url("/http10")).unwrap()), "old");
    assert_eq!(client.pool.idle_count(), 0);
    assert_eq!(text(&client.get(&server.url("/until-eof")).unwrap()), "all the way to the end");
    assert_eq!(client.pool.idle_count(), 0);
    assert_eq!(text(&client.get(&server.url("/x")).unwrap()), "hi");
    assert_eq!(server.seen().iter().map(|r| r.conn).collect::<Vec<_>>(), [0, 1, 2, 3]);
    // Asking for it ourselves works too.
    client.request(&Request::get(&server.url("/y")).with_header("Connection", "close")).unwrap();
    assert_eq!(server.seen()[4].header("connection"), Some("keep-alive")); // managed by the client
}

#[test]
fn a_stale_pooled_connection_is_retried_once() {
    // The server answers the first request on a connection, then hangs up on
    // the second one without a word.
    let per_conn: Arc<Mutex<Vec<usize>>> = Arc::default();
    let counts = per_conn.clone();
    let server = Server::start(move |request, _| {
        let mut counts = counts.lock().unwrap();
        if counts.len() <= request.conn {
            counts.resize(request.conn + 1, 0);
        }
        counts[request.conn] += 1;
        if counts[request.conn] == 2 { raw("").close() } else { ok(&[], "fine") }
    });
    let client = client();
    assert_eq!(text(&client.get(&server.url("/1")).unwrap()), "fine");
    assert_eq!(text(&client.get(&server.url("/2")).unwrap()), "fine");
    let seen = server.seen();
    let trace: Vec<(usize, &str)> = seen.iter().map(|r| (r.conn, r.target.as_str())).collect();
    assert_eq!(trace, [(0, "/1"), (0, "/2"), (1, "/2")]);
    // POST is retried the same way: no response byte was seen.
    let posted = client.request(&Request::post(&server.url("/3"), "text/plain", "data")).unwrap();
    assert_eq!(text(&posted), "fine");
    let seen = server.seen();
    assert_eq!((seen[3].conn, seen[4].conn), (1, 2));
    assert_eq!(seen[4].body, b"data");
}

#[test]
fn a_connection_closed_while_idle_is_not_used() {
    // The response looks reusable but the server closes anyway.
    let server = Server::start(|_, _| ok(&[], "fine").close());
    let client = client();
    for _ in 0..3 {
        assert_eq!(text(&client.get(&server.url("/")).unwrap()), "fine");
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(server.requests(), 3);
    assert_eq!(server.connections(), 3);
}

#[test]
fn a_fresh_connection_without_a_response_is_an_error() {
    let server = Server::start(|_, _| raw("").close());
    let error = client().get(&server.url("/")).unwrap_err();
    assert!(matches!(error, NetError::Protocol(_) | NetError::Io(_)), "{error}");
    assert_eq!(server.requests(), 1);
    // Garbage instead of HTTP is an error too, not a panic.
    let server = Server::start(|_, _| raw("\0\u{1}\u{2} what?\r\n\r\n").close());
    assert!(client().get(&server.url("/")).is_err());
}

#[test]
fn idle_connections_expire() {
    let server = Server::start(|_, _| ok(&[], "hi"));
    let mut client = client();
    client.idle_timeout = Duration::ZERO;
    client.get(&server.url("/a")).unwrap();
    client.get(&server.url("/b")).unwrap();
    assert_eq!(server.connections(), 2);
}

#[test]
fn connections_per_host_are_capped() {
    let server = Server::start(|_, _| {
        std::thread::sleep(Duration::from_millis(40));
        ok(&[], "slow")
    });
    let mut client = client();
    client.max_connections_per_host = 2;
    std::thread::scope(|scope| {
        for i in 0..8 {
            let (client, server) = (&client, &server);
            scope.spawn(move || {
                let response = client.get(&server.url(&format!("/{i}"))).unwrap();
                assert_eq!(text(&response), "slow");
            });
        }
    });
    assert_eq!(server.requests(), 8);
    assert!(server.connections() <= 2, "{} connections", server.connections());
    assert!(client.pool.idle_count() <= 2);
}

// ---- Requests ----

#[test]
fn default_and_custom_request_headers() {
    let server = Server::start(|_, _| ok(&[], "hi"));
    let client = client();
    let page = server.url("/dir/page?q=1#frag");
    let request = Request::get(&server.url("/x"))
        .with_header("Accept", "text/css")
        .with_header("X-Custom", "a")
        .with_header("x-custom", "b")
        .with_header("Host", "evil.example")
        .with_header("Content-Length", "999")
        .with_options(RequestOptions::default().with_referrer(&page));
    client.request(&request).unwrap();
    let seen = &server.seen()[0];
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.header("host"), Some(format!("127.0.0.1:{}", server.port).as_str()));
    assert_eq!(seen.header("user-agent"), Some(client.user_agent.as_str()));
    assert_eq!(seen.header("accept"), Some("text/css"));
    assert_eq!(seen.headers.get_all("accept").count(), 1);
    assert_eq!(seen.header("accept-encoding"), Some("gzip, deflate, br"));
    assert_eq!(seen.header("accept-language"), Some(client.accept_language.as_str()));
    assert_eq!(seen.header("referer"), Some(format!("http://127.0.0.1:{}/dir/page?q=1", server.port).as_str()));
    assert_eq!(seen.headers.get_all("x-custom").collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(seen.header("content-length"), None);
    assert_eq!(seen.header("cookie"), None);

    // Header injection and odd methods are refused before anything is sent.
    let before = server.requests();
    assert!(client.request(&Request::get(&server.url("/")).with_header("X", "a\r\nEvil: 1")).is_err());
    assert!(client.request(&Request::get(&server.url("/")).with_header("Bad Name", "a")).is_err());
    assert!(client.request(&Request::new("GET /evil HTTP/1.1\r\n", &server.url("/"))).is_err());
    assert!(client.request(&Request::new("CONNECT", &server.url("/"))).is_err());
    assert_eq!(server.requests(), before);
}

#[test]
fn referer_policy() {
    let url = |s: &str| Url::parse(s).unwrap();
    let from = url("https://user:pw@a.example/secret/page?x=1#top");
    let def = ReferrerPolicy::StrictOriginWhenCrossOrigin;
    assert_eq!(referer_for(&from, &url("https://a.example/other"), def).as_deref(), Some("https://a.example/secret/page?x=1"));
    assert_eq!(referer_for(&from, &url("https://b.example/"), def).as_deref(), Some("https://a.example/"));
    assert_eq!(referer_for(&from, &url("http://a.example/"), def), None);
    assert_eq!(referer_for(&url("http://a.example:8080/p"), &url("https://b.example/"), def).as_deref(), Some("http://a.example:8080/"));
    assert_eq!(referer_for(&url("file:///home/me/secret.html"), &url("https://b.example/"), def), None);
    assert_eq!(referer_for(&url("about:blank"), &url("https://b.example/"), def), None);

    // Explicit policies:
    assert_eq!(referer_for(&from, &url("https://a.example/other"), ReferrerPolicy::NoReferrer), None);
    assert_eq!(referer_for(&from, &url("https://b.example/"), ReferrerPolicy::SameOrigin), None);
    assert_eq!(referer_for(&from, &url("https://a.example/other"), ReferrerPolicy::SameOrigin).as_deref(), Some("https://a.example/secret/page?x=1"));
    assert_eq!(referer_for(&from, &url("http://b.example/"), ReferrerPolicy::Origin).as_deref(), Some("https://a.example/"));
    assert_eq!(referer_for(&from, &url("http://b.example/"), ReferrerPolicy::StrictOrigin), None);
    assert_eq!(referer_for(&from, &url("https://a.example/other"), ReferrerPolicy::StrictOrigin).as_deref(), Some("https://a.example/"));
    assert_eq!(referer_for(&from, &url("http://b.example/"), ReferrerPolicy::UnsafeUrl).as_deref(), Some("https://a.example/secret/page?x=1"));
    // Comma-separated fallback parsing (last valid token wins per W3C spec):
    assert_eq!(ReferrerPolicy::parse("no-referrer, unknown-token, strict-origin"), Some(ReferrerPolicy::StrictOrigin));
    assert_eq!(ReferrerPolicy::parse("origin, not-a-valid-token"), Some(ReferrerPolicy::Origin));
    assert_eq!(ReferrerPolicy::parse("origin no-referrer"), None);
    // Legacy aliases are rejected in HTTP headers, accepted in <meta name="referrer">:
    assert_eq!(ReferrerPolicy::parse("never"), None);
    assert_eq!(ReferrerPolicy::parse("always"), None);
    assert_eq!(ReferrerPolicy::parse("default"), None);
    assert_eq!(ReferrerPolicy::parse_meta("never"), Some(ReferrerPolicy::NoReferrer));
    assert_eq!(ReferrerPolicy::parse_meta("default"), Some(ReferrerPolicy::NoReferrerWhenDowngrade));
    assert_eq!(ReferrerPolicy::parse_meta("always"), Some(ReferrerPolicy::UnsafeUrl));
    assert_eq!(ReferrerPolicy::parse_meta("origin-when-crossorigin"), Some(ReferrerPolicy::OriginWhenCrossOrigin));
    assert_eq!(ReferrerPolicy::parse_meta("origin, no-referrer"), None);
    assert_eq!(ReferrerPolicy::parse_meta(""), None);

    // Multi-header Referrer-Policy parsing (§8.1):
    let mut h1 = Headers::new();
    h1.push("Referrer-Policy", "origin");
    h1.push("Referrer-Policy", "origin no-referrer");
    assert_eq!(ReferrerPolicy::from_headers(&h1), Some(ReferrerPolicy::Origin));

    let mut h2 = Headers::new();
    h2.push("Referrer-Policy", "no-referrer");
    h2.push("Referrer-Policy", "origin,not-a-valid-token");
    assert_eq!(ReferrerPolicy::from_headers(&h2), Some(ReferrerPolicy::Origin));

    let mut h3 = Headers::new();
    h3.push("Referrer-Policy", "no-referrer");
    h3.push("Referrer-Policy", "no-referrer,origin");
    assert_eq!(ReferrerPolicy::from_headers(&h3), Some(ReferrerPolicy::Origin));

    // W3C Referrer Policy §8.3 step 4: 4096-byte URL length cap (4K-1, 4K, 4K+1):
    let prefix = "https://a.example/";
    let exact_4095 = format!("{prefix}{}", "a".repeat(4095 - prefix.len()));
    let exact_4096 = format!("{prefix}{}", "a".repeat(4096 - prefix.len()));
    let exact_4097 = format!("{prefix}{}", "a".repeat(4097 - prefix.len()));
    assert_eq!(exact_4095.len(), 4095);
    assert_eq!(exact_4096.len(), 4096);
    assert_eq!(exact_4097.len(), 4097);
    let target = url("https://a.example/dest");
    assert_eq!(referer_for(&url(&exact_4095), &target, ReferrerPolicy::UnsafeUrl).as_deref(), Some(exact_4095.as_str()));
    assert_eq!(referer_for(&url(&exact_4096), &target, ReferrerPolicy::UnsafeUrl).as_deref(), Some(exact_4096.as_str()));
    assert_eq!(referer_for(&url(&exact_4097), &target, ReferrerPolicy::UnsafeUrl).as_deref(), Some("https://a.example/"));
}

#[test]
fn methods_and_bodies() {
    let server = Server::start(|request, _| ok(&[], &format!("{} {}", request.method, String::from_utf8_lossy(&request.body))));
    let client = client();
    let post = Request::post(&server.url("/form"), "application/x-www-form-urlencoded", "a=1&b=2");
    assert_eq!(text(&client.request(&post).unwrap()), "POST a=1&b=2");
    let put = Request::new("put", &server.url("/thing")).with_body(vec![b'x'; 3]);
    assert_eq!(text(&client.request(&put).unwrap()), "PUT xxx");
    assert_eq!(text(&client.request(&Request::new("DELETE", &server.url("/thing"))).unwrap()), "DELETE ");
    assert_eq!(text(&client.request(&Request::new("POST", &server.url("/empty"))).unwrap()), "POST ");
    let seen = server.seen();
    assert_eq!(seen[0].header("content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(seen[0].header("content-length"), Some("7"));
    assert_eq!(seen[2].header("content-length"), None);
    assert_eq!(seen[3].header("content-length"), Some("0"));
    assert!(seen.iter().all(|r| r.conn == 0));
}

// ---- Redirects ----

#[test]
fn redirects_change_or_keep_the_method() {
    let server = Server::start(|request, _| {
        let code = request.target.trim_start_matches('/');
        match code {
            "301" | "302" | "303" | "307" | "308" => reply(&format!("{code} Redirect"), &["Location: /landed#part"], b"moved"),
            _ => ok(&[], "landed"),
        }
    });
    let client = client();
    let landed = |method: &str, code: &str| {
        let before = server.requests();
        let request = Request::new(method, &server.url(&format!("/{code}"))).with_header("Content-Type", "text/plain").with_body("payload");
        let response = client.request(&request).unwrap();
        assert_eq!(text(&response), "landed");
        assert_eq!(response.url, server.url("/landed"));
        let hop = server.seen()[before + 1].clone();
        (hop.method.clone(), String::from_utf8(hop.body.clone()).unwrap(), hop.header("content-type").map(str::to_string))
    };
    let get = ("GET".to_string(), String::new(), None);
    let keep = |method: &str| (method.to_string(), "payload".to_string(), Some("text/plain".to_string()));
    assert_eq!(landed("POST", "301"), get);
    assert_eq!(landed("POST", "302"), get);
    assert_eq!(landed("POST", "303"), get);
    assert_eq!(landed("PUT", "303"), get);
    assert_eq!(landed("PUT", "302"), keep("PUT"));
    assert_eq!(landed("DELETE", "301"), keep("DELETE"));
    assert_eq!(landed("POST", "307"), keep("POST"));
    assert_eq!(landed("POST", "308"), keep("POST"));
    assert_eq!(server.connections(), 1);
}

#[test]
fn redirect_modes_and_limits() {
    let server = Server::start(|request, _| match request.target.as_str() {
        "/loop" => reply("302 Found", &["Location: /loop"], b""),
        "/away" => reply("302 Found", &["Location: /there"], b"go away"),
        "/local" => reply("302 Found", &["Location: file:///etc/passwd"], b""),
        "/data" => reply("302 Found", &["Location: data:text/html,boo"], b""),
        "/nowhere" => reply("302 Found", &[], b"no location"),
        _ => ok(&[], "there"),
    });
    let mut client = client();
    client.max_redirects = 4;
    assert!(matches!(client.get(&server.url("/loop")), Err(NetError::TooManyRedirects)));
    assert_eq!(server.requests(), 5);
    let manual = RequestOptions::default().with_redirect(RedirectMode::Manual);
    let response = client.get_with(&server.url("/away"), &manual).unwrap();
    assert_eq!((response.status, text(&response)), (302, "go away".to_string()));
    assert_eq!(response.headers.get("location"), Some("/there"));
    let strict = RequestOptions::default().with_redirect(RedirectMode::Error);
    assert!(matches!(client.get_with(&server.url("/away"), &strict), Err(NetError::Protocol(_))));
    assert!(matches!(client.get(&server.url("/local")), Err(NetError::UnsupportedScheme(_))));
    assert!(matches!(client.get(&server.url("/data")), Err(NetError::UnsupportedScheme(_))));
    assert_eq!(client.get(&server.url("/nowhere")).unwrap().status, 302);
    assert_eq!(text(&client.get(&server.url("/away")).unwrap()), "there");
}

// ---- Cookies ----

#[test]
fn cookies_round_trip() {
    let server = Server::start(|request, _| match request.target.as_str() {
        "/login" => ok(&["Set-Cookie: session=abc123; Path=/; HttpOnly", "Set-Cookie: theme=dark; Max-Age=3600", "Set-Cookie: deep=1; Path=/account/settings"], "in"),
        "/logout" => ok(&["Set-Cookie: session=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT"], "out"),
        _ => ok(&[], "page"),
    });
    let client = client();
    client.get(&server.url("/login")).unwrap();
    client.get(&server.url("/account/settings/profile")).unwrap();
    client.get(&server.url("/")).unwrap();
    let seen = server.seen();
    assert_eq!(seen[0].header("cookie"), None);
    assert_eq!(seen[1].header("cookie"), Some("deep=1; session=abc123; theme=dark"));
    assert_eq!(seen[2].header("cookie"), Some("session=abc123; theme=dark"));

    // The script view: no HttpOnly cookies, and it cannot touch them.
    assert_eq!(client.cookies_for(&server.url("/")), "theme=dark");
    client.set_cookie(&server.url("/"), "fromjs=1; Path=/");
    client.set_cookie(&server.url("/"), "session=stolen; Path=/");
    client.set_cookie(&server.url("/"), "theme=light");
    assert_eq!(client.cookies_for(&server.url("/")), "theme=light; fromjs=1");
    // Cookies ignore the port but not the host.
    assert_eq!(client.cookies_for(&Url::parse("http://127.0.0.1:1/").unwrap()), "theme=light; fromjs=1");
    assert_eq!(client.cookies_for(&server.url_on("localhost", "/")), "");

    client.get(&server.url("/logout")).unwrap();
    client.get(&server.url("/")).unwrap();
    let seen = server.seen();
    assert_eq!(seen[3].header("cookie"), Some("session=abc123; theme=light; fromjs=1"));
    assert_eq!(seen[4].header("cookie"), Some("theme=light; fromjs=1"));

    // Without credentials nothing is sent or stored.
    let anonymous = RequestOptions { credentials: false, ..RequestOptions::default() };
    client.clear_cookies();
    client.get_with(&server.url("/login"), &anonymous).unwrap();
    assert_eq!(server.seen()[5].header("cookie"), None);
    assert_eq!(client.cookies_for(&server.url("/")), "");
}

#[test]
fn cookies_apply_on_every_redirect_hop() {
    let server = Server::start(|request, _| {
        let port = request.header("host").and_then(|h| h.rsplit(':').next()).unwrap_or("").to_string();
        match request.target.as_str() {
            "/start" => reply("302 Found", &["Location: /middle", "Set-Cookie: first=1"], b""),
            "/middle" => reply("303 See Other", &[&format!("Location: http://localhost:{port}/elsewhere"), "Set-Cookie: second=2"], b""),
            "/elsewhere" => reply("307 Temporary Redirect", &[&format!("Location: http://127.0.0.1:{port}/end"), "Set-Cookie: other=3"], b""),
            _ => ok(&[], "end"),
        }
    });
    let client = client();
    let response = client.get(&server.url("/start")).unwrap();
    assert_eq!(text(&response), "end");
    assert_eq!(response.url, server.url("/end"));
    let seen = server.seen();
    let cookies: Vec<(&str, Option<&str>)> = seen.iter().map(|r| (r.target.as_str(), r.header("cookie"))).collect();
    assert_eq!(
        cookies,
        [("/start", None), ("/middle", Some("first=1")), ("/elsewhere", None), ("/end", Some("first=1; second=2"))]
    );
    assert_eq!(client.cookies_for(&server.url_on("localhost", "/")), "other=3");
}

// ---- Cache ----

#[test]
fn fresh_responses_are_served_from_the_cache() {
    let server = Server::start(|request, n| match request.target.as_str() {
        "/fresh" => ok(&["Cache-Control: max-age=60", "Content-Type: text/css"], &format!("fresh {n}")),
        "/no-store" => ok(&["Cache-Control: no-store, max-age=60"], &format!("no-store {n}")),
        "/plain" => ok(&[], &format!("plain {n}")),
        "/missing" => reply("404 Not Found", &["Cache-Control: max-age=60"], format!("missing {n}").as_bytes()),
        "/expired" => ok(&["Cache-Control: max-age=60", "Age: 100"], &format!("expired {n}")),
        _ => ok(&["Cache-Control: max-age=60"], &format!("other {n}")),
    });
    let client = client();
    let first = client.get(&server.url("/fresh")).unwrap();
    let second = client.get(&server.url("/fresh#fragment")).unwrap();
    assert_eq!((text(&first), text(&second)), ("fresh 0".to_string(), "fresh 0".to_string()));
    assert_eq!(second.content_type(), Some("text/css"));
    assert_eq!(second.url, server.url("/fresh"));
    assert_eq!(server.requests(), 1);

    // A different query is a different resource.
    assert_eq!(text(&client.get(&server.url("/fresh?v=2")).unwrap()), "other 1");
    for (path, expected) in [("/no-store", ["no-store 2", "no-store 3"]), ("/plain", ["plain 4", "plain 5"]), ("/missing", ["missing 6", "missing 6"]), ("/expired", ["expired 7", "expired 8"])] {
        for body in expected {
            assert_eq!(text(&client.get(&server.url(path)).unwrap()), body);
        }
    }

    // Reloads go to the network and refresh what is stored.
    let reloaded = client.get_with(&server.url("/fresh"), &RequestOptions::reload()).unwrap();
    assert_eq!(text(&reloaded), "fresh 9");
    let seen = server.seen();
    assert_eq!(seen[9].header("cache-control"), Some("no-cache"));
    assert_eq!(seen[9].header("pragma"), Some("no-cache"));
    assert_eq!(seen[0].header("cache-control"), None);
    assert_eq!(text(&client.get(&server.url("/fresh")).unwrap()), "fresh 9");

    // NoStore neither reads nor writes; HEAD and POST do not read either.
    let no_store = RequestOptions::default().with_cache(CacheMode::NoStore);
    assert_eq!(text(&client.get_with(&server.url("/fresh"), &no_store).unwrap()), "fresh 10");
    assert_eq!(text(&client.get(&server.url("/fresh")).unwrap()), "fresh 9");
    client.request(&Request::head(&server.url("/fresh"))).unwrap();
    assert_eq!(server.requests(), 12);
    // An unsafe request invalidates the stored response.
    client.request(&Request::post(&server.url("/fresh"), "text/plain", "x")).unwrap();
    assert_eq!(text(&client.get(&server.url("/fresh")).unwrap()), "fresh 13");
    client.clear_cache();
    assert_eq!(text(&client.get(&server.url("/fresh")).unwrap()), "fresh 14");
    client.set_cache_size(0);
    assert_eq!(text(&client.get(&server.url("/fresh")).unwrap()), "fresh 15");
    assert_eq!(text(&client.get(&server.url("/fresh")).unwrap()), "fresh 16");
}

#[test]
fn stale_responses_are_revalidated() {
    let server = Server::start(|request, n| match (request.target.as_str(), request.header("if-none-match"), request.header("if-modified-since")) {
        ("/etag", Some("\"v1\""), _) => raw("HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nCache-Control: max-age=60\r\nX-Revalidated: yes\r\nSet-Cookie: seen=304\r\n\r\n"),
        ("/etag", _, _) => ok(&["ETag: \"v1\"", "Cache-Control: no-cache", "Content-Type: text/plain"], &format!("etag {n}")),
        ("/dated", _, Some("Mon, 01 Jan 2024 00:00:00 GMT")) => raw("HTTP/1.1 304 Not Modified\r\n\r\n"),
        ("/dated", _, _) => ok(&["Last-Modified: Mon, 01 Jan 2024 00:00:00 GMT", "Cache-Control: max-age=0, must-revalidate"], &format!("dated {n}")),
        ("/changing", Some(tag), _) => ok(&[&format!("ETag: \"v{n}\""), "Cache-Control: max-age=0"], &format!("changed from {tag} {n}")),
        (_, _, _) => ok(&[&format!("ETag: \"v{n}\""), "Cache-Control: max-age=0"], &format!("changing {n}")),
    });
    let client = client();
    let first = client.get(&server.url("/etag")).unwrap();
    let second = client.get(&server.url("/etag")).unwrap();
    assert_eq!((first.status, text(&first)), (200, "etag 0".to_string()));
    assert_eq!((second.status, text(&second)), (200, "etag 0".to_string()));
    // The 304 freshened the stored headers...
    assert_eq!(second.headers.get("x-revalidated"), Some("yes"));
    assert_eq!(second.headers.get("content-type"), Some("text/plain"));
    assert_eq!(second.headers.get("content-length"), Some("6"));
    assert_eq!(second.headers.get("cache-control"), Some("max-age=60"));
    assert_eq!(client.cookies_for(&server.url("/")), "seen=304");
    let seen = server.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!((seen[0].header("if-none-match"), seen[1].header("if-none-match")), (None, Some("\"v1\"")));
    // ...so the third request needs no network at all,
    assert_eq!(text(&client.get(&server.url("/etag")).unwrap()), "etag 0");
    assert_eq!(server.requests(), 2);
    // unless a revalidation is asked for.
    let revalidate = RequestOptions::default().with_cache(CacheMode::Revalidate);
    assert_eq!(text(&client.get_with(&server.url("/etag"), &revalidate).unwrap()), "etag 0");
    let seen = server.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2].header("if-none-match"), Some("\"v1\""));
    assert_eq!(seen[2].header("cache-control"), Some("max-age=0"));

    // Last-Modified works the same way.
    assert_eq!(text(&client.get(&server.url("/dated")).unwrap()), "dated 3");
    assert_eq!(text(&client.get(&server.url("/dated")).unwrap()), "dated 3");
    assert_eq!(server.seen()[4].header("if-modified-since"), Some("Mon, 01 Jan 2024 00:00:00 GMT"));

    // A full response to the conditional request replaces the stored one.
    assert_eq!(text(&client.get(&server.url("/changing")).unwrap()), "changing 5");
    assert_eq!(text(&client.get(&server.url("/changing")).unwrap()), "changed from \"v5\" 6");
    assert_eq!(text(&client.get(&server.url("/changing")).unwrap()), "changed from \"v6\" 7");
    // The caller's own conditional request is passed through untouched.
    let own = client.request(&Request::get(&server.url("/etag")).with_header("If-None-Match", "\"v1\"")).unwrap();
    assert_eq!((own.status, own.body.len()), (304, 0));
    assert_eq!(server.connections(), 1);
}

#[test]
fn vary_and_cached_redirects() {
    let server = Server::start(|request, n| match request.target.as_str() {
        "/vary" => ok(&["Cache-Control: max-age=60", "Vary: Accept-Language"], &format!("{} {n}", request.header("accept-language").unwrap_or("-"))),
        "/star" => ok(&["Cache-Control: max-age=60", "Vary: *"], &format!("star {n}")),
        "/moved" => reply("301 Moved Permanently", &["Location: /target"], b""),
        "/found" => reply("302 Found", &["Location: /target"], b""),
        "/found-fresh" => reply("302 Found", &["Location: /target", "Cache-Control: max-age=60"], b""),
        _ => ok(&["Cache-Control: max-age=60"], &format!("target {n}")),
    });
    let client = client();
    let in_language = |language: &str| {
        let request = Request::get(&server.url("/vary")).with_header("Accept-Language", language);
        text(&client.request(&request).unwrap())
    };
    assert_eq!(in_language("sv"), "sv 0");
    assert_eq!(in_language("en"), "en 1");
    assert_eq!(in_language("sv"), "sv 0");
    assert_eq!(in_language("en"), "en 1");
    assert_eq!(server.requests(), 2);
    assert_eq!(text(&client.get(&server.url("/star")).unwrap()), "star 2");
    assert_eq!(text(&client.get(&server.url("/star")).unwrap()), "star 3");

    // A permanent redirect is remembered; a temporary one without explicit freshness is not.
    assert_eq!(text(&client.get(&server.url("/moved")).unwrap()), "target 5");
    let again = client.get(&server.url("/moved")).unwrap();
    assert_eq!((text(&again), again.url.clone()), ("target 5".to_string(), server.url("/target")));
    assert_eq!(server.requests(), 6);
    client.get(&server.url("/found")).unwrap();
    client.get(&server.url("/found")).unwrap();
    assert_eq!(server.requests(), 8);
    // A 302 with explicit max-age IS cached per RFC 9111 §3.
    client.get(&server.url("/found-fresh")).unwrap();
    client.get(&server.url("/found-fresh")).unwrap();
    assert_eq!(server.requests(), 9);
}

#[test]
fn truncated_responses_are_not_cached() {
    let server = Server::start(|_, n| raw(format!("HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\nContent-Length: 100\r\n\r\nshort {n}")).close());
    let client = client();
    assert_eq!(text(&client.get(&server.url("/")).unwrap()), "short 0");
    assert_eq!(text(&client.get(&server.url("/")).unwrap()), "short 1");
    assert_eq!(client.pool.idle_count(), 0);
}

// ---- Content-Encoding ----

fn encoded(coding: &str, body: &[u8]) -> Reply {
    reply("200 OK", &[&format!("Content-Encoding: {coding}"), "Content-Type: text/plain", "Cache-Control: max-age=60"], body)
}

#[test]
fn gzip_and_deflate_bodies_are_decoded() {
    let server = Server::start(|request, _| match request.target.as_str() {
        "/gzip" => encoded("gzip", GZIP),
        "/x-gzip" => encoded("X-GZIP", GZIP),
        "/zlib" => encoded("deflate", ZLIB),
        "/raw" => encoded("deflate", RAW_DEFLATE),
        "/identity" => encoded("identity", TEXT),
        "/chunked" => {
            let mut bytes = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for chunk in GZIP.chunks(7) {
                bytes.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                bytes.extend_from_slice(chunk);
                bytes.extend_from_slice(b"\r\n");
            }
            bytes.extend_from_slice(b"0\r\n\r\n");
            raw(bytes)
        }
        "/twice" => encoded("deflate, gzip", &{
            // gzip (stored block) around the zlib stream
            let mut bytes = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xff\x01".to_vec();
            bytes.extend_from_slice(&(ZLIB.len() as u16).to_le_bytes());
            bytes.extend_from_slice(&(!(ZLIB.len() as u16)).to_le_bytes());
            bytes.extend_from_slice(ZLIB);
            bytes.extend_from_slice(&slop_deflate::crc32(ZLIB).to_le_bytes());
            bytes.extend_from_slice(&(ZLIB.len() as u32).to_le_bytes());
            bytes
        }),
        "/brotli" => encoded("br", b"\x0b\x02\x80hello\x03"),
        "/broken" => encoded("gzip", &GZIP[..20]),
        "/lies" => encoded("gzip", TEXT),
        "/head" => raw("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 63\r\n\r\n"),
        _ => ok(&[], "plain"),
    });
    let client = client();
    for path in ["/gzip", "/x-gzip", "/zlib", "/raw", "/identity", "/chunked", "/twice"] {
        let response = client.get(&server.url(path)).unwrap();
        assert_eq!(response.body, TEXT, "{path}");
        assert_eq!(response.headers.get("content-encoding").filter(|c| *c != "identity"), None, "{path}");
        if path != "/chunked" {
            assert_eq!(response.headers.get("content-length"), Some(TEXT.len().to_string().as_str()), "{path}");
        }
        // The cache holds the decoded form.
        let cached = client.get(&server.url(path)).unwrap();
        assert_eq!(cached.body, TEXT, "{path}");
    }
    assert_eq!(server.requests(), 8); // only "/chunked" had nothing saying it may be cached
    // Brotli is decoded too.
    let brotli = client.get(&server.url("/brotli")).unwrap();
    assert_eq!(brotli.headers.get("content-encoding"), None);
    assert_eq!(brotli.body, b"hello");
    assert!(matches!(client.get(&server.url("/broken")), Err(NetError::Protocol(_))));
    assert!(matches!(client.get(&server.url("/lies")), Err(NetError::Protocol(_))));
    let head = client.request(&Request::head(&server.url("/head"))).unwrap();
    assert_eq!(head.headers.get("content-encoding"), Some("gzip"));
    // Through all of that the connection stayed usable.
    assert_eq!(text(&client.get(&server.url("/plain")).unwrap()), "plain");
    assert_eq!(server.connections(), 1);
}

/// A streamed request asks for `identity`, but a server that sends the body
/// compressed anyway (Spotify's CDN sends its JSON gzipped whatever is asked)
/// still gives the page the decoded bytes.
#[test]
fn streamed_bodies_compressed_against_the_request_are_decoded() {
    let server = Server::start(|request, _| match request.target.as_str() {
        "/gzip" => encoded("gzip", GZIP),
        "/chunked" => {
            let mut bytes = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            bytes.extend_from_slice(format!("{:x}\r\n", GZIP.len()).as_bytes());
            bytes.extend_from_slice(GZIP);
            bytes.extend_from_slice(b"\r\n0\r\n\r\n");
            raw(bytes)
        }
        _ => ok(&[], "plain"),
    });
    let client = client();
    for path in ["/gzip", "/chunked"] {
        let mut response = client.request_streaming(&Request::get(&server.url(path))).unwrap();
        let mut body = Vec::new();
        response.read_to_end(&mut body).unwrap();
        assert_eq!(body, TEXT, "{path}");
        assert_eq!(response.headers.get("content-encoding"), None, "{path}");
    }
}

// ---- Other schemes ----

#[test]
fn data_urls() {
    let client = client().without_tls();
    let response = client.get(&Url::parse("data:text/html;charset=utf-8;base64,PGgxPkhlaiE8L2gxPg==#x").unwrap()).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.content_type(), Some("text/html;charset=utf-8"));
    assert_eq!(text(&response), "<h1>Hej!</h1>");
    let response = client.get(&Url::parse("data:,a%20b").unwrap()).unwrap();
    assert_eq!(response.content_type(), Some("text/plain;charset=US-ASCII"));
    assert_eq!(text(&response), "a b");
    assert_eq!(response.headers.get("content-length"), Some("3"));
    assert!(client.get(&Url::parse("data:text/plain;base64,!!!").unwrap()).is_err());
    assert!(client.get(&Url::parse("data:nocomma").unwrap()).is_err());
    assert!(matches!(client.get(&Url::parse("gopher://example.org/").unwrap()), Err(NetError::UnsupportedScheme(_))));
    assert_eq!(client.get(&Url::parse("about:blank").unwrap()).unwrap().content_type(), Some("text/html"));
}

#[cfg(unix)]
#[test]
fn file_urls() {
    let path = std::env::temp_dir().join(format!("slop_net_test_{}.css", std::process::id()));
    std::fs::write(&path, "a { color: red }").unwrap();
    let url = Url::parse(&format!("file://{}", path.display())).unwrap();
    let response = client().get(&url).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(response.content_type(), Some("text/css"));
    assert_eq!(text(&response), "a { color: red }");
}

#[test]
fn priority_is_sent_as_a_header() {
    let server = Server::start(|_, _| ok(&[], "x"));
    let client = client();
    client.get(&server.url("/")).unwrap();
    client.get_with(&server.url("/"), &RequestOptions::default().with_priority(Priority::High)).unwrap();
    client.get_with(&server.url("/"), &RequestOptions::default().with_priority(Priority::Low)).unwrap();
    let seen: Vec<Option<String>> = server.seen().iter().map(|s| s.header("priority").map(str::to_string)).collect();
    assert_eq!(seen, [None, Some("u=1".into()), Some("u=5".into())]);
}

// ---- Connecting ----

#[test]
fn address_families_alternate() {
    let a = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
    let addrs = [a("[::1]:80"), a("[::2]:80"), a("[::3]:80"), a("1.1.1.1:80"), a("2.2.2.2:80")];
    assert_eq!(
        interleave_families(&addrs),
        [a("[::1]:80"), a("1.1.1.1:80"), a("[::2]:80"), a("2.2.2.2:80"), a("[::3]:80")]
    );
    let v4_first = [a("1.1.1.1:80"), a("[::1]:80")];
    assert_eq!(interleave_families(&v4_first), v4_first);
}

#[test]
fn a_dead_address_does_not_stall_the_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // 192.0.2.1 (TEST-NET-1) is never routed: the attempt either hangs or
    // fails at once. Either way the second address must win quickly.
    let dead = format!("192.0.2.1:{port}").parse().unwrap();
    let alive = format!("127.0.0.1:{port}").parse().unwrap();
    let started = std::time::Instant::now();
    let stream = connect_any(&[dead, alive], Duration::from_secs(20)).unwrap();
    assert_eq!(stream.peer_addr().unwrap(), alive);
    assert!(started.elapsed() < Duration::from_secs(3), "took {:?}", started.elapsed());
    // Every address failing is an error, not a hang. Use port 0 rather than
    // dropping `listener` and re-probing its ephemeral port: another parallel
    // test or process can bind that port in the gap and make the connect succeed.
    drop(stream);
    drop(listener);
    let refused: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let fail_started = std::time::Instant::now();
    assert!(connect_any(&[refused, refused], Duration::from_secs(5)).is_err());
    assert!(fail_started.elapsed() < Duration::from_secs(2), "took {:?}", fail_started.elapsed());
    let timeout_started = std::time::Instant::now();
    assert!(connect_any(&[dead, dead], Duration::from_millis(350)).is_err());
    assert!(timeout_started.elapsed() < Duration::from_secs(2), "took {:?}", timeout_started.elapsed());
}

// ---- The real network ----

/// `cargo test -p slop_net -- --ignored --nocapture` talks to real servers.
#[test]
#[ignore = "needs the internet"]
fn live_smoke_test() {
    let client = Client::new();
    for address in ["https://example.com/", "http://sv.wikipedia.org/", "https://sv.wikipedia.org/wiki/Portal:Huvudsida"] {
        let url = Url::parse(address).unwrap();
        let started = std::time::Instant::now();
        let response = client.get(&url).unwrap();
        println!(
            "{address} -> {} {} ({}), {} bytes, cache-control {:?}, {:?}; idle connections {}, cookies {:?}",
            response.status,
            response.url,
            response.content_type().unwrap_or("?"),
            response.body.len(),
            response.headers.get("cache-control"),
            started.elapsed(),
            client.pool.idle_count(),
            client.cookies_for(&response.url),
        );
        assert!(response.is_success());
        assert!(response.headers.get("content-encoding").is_none());
        assert!(String::from_utf8_lossy(&response.body).to_ascii_lowercase().contains("</html>"));
    }
}

#[test]
fn stats_count_requests_cache_hits_bytes_and_failures() {
    let server = Server::start(|seen, _| match seen.target.as_str() {
        "/fresh" => ok(&["Cache-Control: max-age=60"], "twelve bytes"),
        _ => reply("404 Not Found", &[], b"gone"),
    });
    let client = client();
    let before = client.stats();
    client.get(&server.url("/fresh")).unwrap();
    client.get(&server.url("/fresh")).unwrap();
    client.get(&server.url("/missing")).unwrap();
    client.get(&Url::parse("data:text/plain,not%20counted").unwrap()).unwrap();
    let stats = client.stats() - before;
    assert_eq!(stats, Stats { requests: 3, cached: 1, bytes: 16, failed: 1, blocked: 0 });
}

#[test]
fn web_pages_cannot_load_local_files() {
    let path = std::env::temp_dir().join(format!("slop_net_local_{}.css", std::process::id()));
    std::fs::write(&path, "a { color: red }").unwrap();
    let url = Url::parse(&format!("file:///{}", path.display().to_string().replace('\\', "/").trim_start_matches('/'))).unwrap();
    let from_web = client().get_with(&url, &RequestOptions::default().with_referrer(&Url::parse("https://evil.example/").unwrap()));
    let from_file = client().get_with(&url, &RequestOptions::default().with_referrer(&Url::parse("file:///home/me/page.html").unwrap()));
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(from_web, Err(NetError::UnsupportedScheme(_))), "{from_web:?}");
    assert_eq!(text(&from_file.unwrap()), "a { color: red }");
}

#[test]
fn cross_site_requests_leave_same_site_cookies_behind() {
    let server = Server::start(|_, _| ok(&["Set-Cookie: s=1; SameSite=Strict", "Set-Cookie: l=2; SameSite=Lax"], "x"));
    let client = client();
    let page = server.url("/page");
    client.get(&page).unwrap();
    let other = Url::parse("http://other.example/").unwrap();
    client.get_with(&server.url("/img"), &RequestOptions::default().with_referrer(&page)).unwrap();
    client.get_with(&server.url("/img"), &RequestOptions::default().with_referrer(&other)).unwrap();
    client.get_with(&server.url("/link"), &RequestOptions::default().navigation_from(Some(&other))).unwrap();
    let seen: Vec<Option<String>> = server.seen().iter().map(|s| s.header("cookie").map(str::to_string)).collect();
    assert_eq!(seen, [None, Some("s=1; l=2".into()), None, Some("l=2".into())]);
}

#[test]
fn persistent_cookies_survive_new_client_and_clear() {
    let dir = std::env::temp_dir().join(format!("slop_net_cookies_{}", std::process::id()));
    let path = dir.join("cookies.tsv");
    let _ = std::fs::remove_dir_all(&dir);
    let server = Server::start(|_, n| {
        if n == 0 {
            ok(&["Set-Cookie: stay=yes; Max-Age=3600; HttpOnly", "Set-Cookie: temp=no"], "ok")
        } else {
            ok(&[], "ok")
        }
    });
    let c1 = client().with_cookie_file(&path);
    c1.get(&server.url("/")).unwrap();
    c1.set_cookie(&server.url("/"), "js=1; Max-Age=3600");
    drop(c1);

    // A brand-new Client reads the persisted file: `stay` and `js` survive, `temp` (session) does not.
    let c2 = client().with_cookie_file(&path);
    c2.get(&server.url("/next")).unwrap();
    assert_eq!(c2.cookies_for(&server.url("/")), "js=1");
    assert_eq!(server.seen()[1].header("cookie"), Some("stay=yes; js=1"));

    // Clearing cookies removes them from disk as well.
    c2.clear_cookies();
    drop(c2);
    let c3 = client().with_cookie_file(&path);
    assert_eq!(c3.cookies_for(&server.url("/")), "");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- Preloads ----

#[test]
fn a_preload_answers_the_request_that_follows_it() {
    // Slow and uncacheable: only the preload itself can save a second trip.
    let server = Server::start(|request, n| {
        std::thread::sleep(Duration::from_millis(200));
        ok(&["Cache-Control: no-store"], &format!("{} #{n}", request.target))
    });
    let client = Arc::new(client());
    let url = server.url("/script.js");
    client.preload(&url, &RequestOptions::default());
    // Asked for while the preload is still in flight: it waits for it.
    assert_eq!(text(&client.get(&url).unwrap()), "/script.js #0");
    assert_eq!(server.requests(), 1);
    // A preload answers one request; the next one goes to the server.
    assert_eq!(text(&client.get(&url).unwrap()), "/script.js #1");
    // A request that wants redirects handed back is not answered by a
    // preload that followed them.
    client.preload(&url, &RequestOptions::default());
    let start = Instant::now();
    while server.requests() < 3 {
        assert!(start.elapsed() < Duration::from_secs(5), "the preload never reached the server");
        std::thread::sleep(Duration::from_millis(2));
    }
    let manual = RequestOptions::default().with_redirect(RedirectMode::Manual);
    assert_eq!(text(&client.get_with(&url, &manual).unwrap()), "/script.js #3");
}

#[test]
fn a_gate_refuses_subresources_but_not_navigations() {
    let server = Server::start(|seen, _| match seen.target.as_str() {
        "/hop" => reply("302 Found", &["Location: /ads/banner.js"], b""),
        _ => ok(&[], "body"),
    });
    let gate: Gate = Arc::new(|url: &Url, _: &RequestOptions| !url.path().starts_with("/ads/"));
    let client = client().with_gate(gate);
    let page = server.url("/");
    let sub = RequestOptions::default().with_referrer(&page);
    let before = client.stats();
    assert!(client.get_with(&server.url("/app.js"), &sub).is_ok());
    assert!(matches!(client.get_with(&server.url("/ads/banner.js"), &sub), Err(NetError::Blocked)));
    // Every hop of a redirect is asked about.
    assert!(matches!(client.get_with(&server.url("/hop"), &sub), Err(NetError::Blocked)));
    // What the user navigates to is theirs to decide.
    assert!(client.get(&server.url("/ads/banner.js")).is_ok());
    let stats = client.stats() - before;
    assert_eq!((stats.blocked, stats.failed), (2, 0));
    // The refused requests never reached the server: /app.js, /hop, the navigation.
    assert_eq!(stats.requests, 3);
}

#[test]
fn an_observer_sees_every_hop_with_its_outcome() {
    let server = Server::start(|request, _| match request.target.as_str() {
        "/hop" => reply("302 Found", &["Location: /page"], b""),
        "/page" => ok(&["Cache-Control: max-age=60"], "page"),
        "/ads/x.js" => ok(&[], "ad"),
        _ => reply("404 Not Found", &[], b"no"),
    });
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = log.clone();
    let observer: Observer = Arc::new(move |e: &Exchange| {
        let outcome = match e.result {
            Ok(r) => r.status.to_string(),
            Err(error) => error.to_string(),
        };
        seen.lock().unwrap().push(format!("{} {} {outcome}{}", e.method, e.url.path(), if e.cached { " cached" } else { "" }));
    });
    let gate: Gate = Arc::new(|url, _| !url.path().starts_with("/ads/"));
    let client = client().with_gate(gate).with_observer(observer);
    client.get(&server.url("/hop")).unwrap();
    client.get(&server.url("/page")).unwrap();
    client.get(&server.url("/gone")).unwrap();
    let sub = RequestOptions { navigation: false, ..RequestOptions::default() };
    assert!(client.get_with(&server.url("/ads/x.js"), &sub).is_err());
    assert_eq!(*log.lock().unwrap(), ["GET /hop 302", "GET /page 200", "GET /page 200 cached", "GET /gone 404", "GET /ads/x.js blocked by the content blocker"]);
}

#[test]
fn an_observer_sees_streaming_responses_and_their_bodies() {
    let server = Server::start(|request, _| match request.target.as_str() {
        "/stream" => ok(&["Content-Type: application/vnd.yt-ump"], "0123456789"),
        _ => reply("404 Not Found", &[], b"no"),
    });
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let tapped: Arc<Mutex<Vec<u8>>> = Arc::default();
    let watches: Arc<Mutex<Vec<Arc<StreamWatch>>>> = Arc::default();
    let (seen, tap, kept) = (log.clone(), tapped.clone(), watches.clone());
    let observer: Observer = Arc::new(move |e: &Exchange| {
        let outcome = match e.result {
            Ok(r) => format!("{} {}B", r.status, r.body.len()),
            Err(error) => error.to_string(),
        };
        seen.lock().unwrap().push(format!("{} {} {outcome}{}", e.method, e.url.path(), if e.stream.is_some() { " streamed" } else { "" }));
        if let Some(watch) = e.stream {
            let tap = tap.clone();
            watch.tap(move |data| tap.lock().unwrap().extend_from_slice(data));
            kept.lock().unwrap().push(watch.clone());
        }
    });
    let gate: Gate = Arc::new(|url, _| !url.path().starts_with("/ads/"));
    let client = client().with_gate(gate).with_observer(observer);
    let mut response = client.request_streaming(&Request::get(&server.url("/stream"))).unwrap();
    let watch = watches.lock().unwrap()[0].clone();
    assert_eq!((watch.bytes(), watch.ended()), (0, false));
    let mut body = Vec::new();
    response.read_to_end(&mut body).unwrap();
    assert_eq!(body, b"0123456789");
    assert_eq!((watch.bytes(), watch.ended()), (10, true));
    assert_eq!(*tapped.lock().unwrap(), b"0123456789");
    // Refused and failed streams are told about too.
    let sub = RequestOptions { navigation: false, ..RequestOptions::default() };
    assert!(client.request_streaming(&Request::get(&server.url("/ads/x")).with_options(sub)).is_err());
    assert_eq!(*log.lock().unwrap(), ["GET /stream 200 0B streamed", "GET /ads/x blocked by the content blocker"]);
}

#[test]
fn streaming_chunked_response_delivers_before_eof() {
    use std::sync::mpsc;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req = [0u8; 1024];
        let _ = stream.read(&mut req);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        stream.write_all(b"6\r\nfirst\n\r\n").unwrap();
        stream.flush().unwrap();
        // Wait until the client has already received the first chunk before sending the second.
        let _ = gate_rx.recv_timeout(Duration::from_secs(5));
        stream.write_all(b"7\r\nsecond\n\r\n0\r\n\r\n").unwrap();
        stream.flush().unwrap();
    });

    let c = client();
    let url = Url::parse(&format!("http://127.0.0.1:{port}/events")).unwrap();
    let mut resp = c.request_streaming(&Request::get(&url)).unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.headers.get("content-type"), Some("text/event-stream"));

    let mut buf = [0u8; 64];
    let n1 = resp.read(&mut buf).unwrap();
    assert_eq!(&buf[..n1], b"first\n");
    // Unblock the server to send the second chunk.
    gate_tx.send(()).unwrap();
    let mut rest = Vec::new();
    resp.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"second\n");
    server.join().unwrap();
}

#[test]
fn a_streaming_response_may_pause_longer_than_the_timeout() {
    // Once the headers are in, a streaming body (SSE, a long fetch) waits
    // for its next chunk as long as it takes. On Windows the read timeout
    // used to be cleared on a clone of the socket, which a read of the
    // socket itself never sees.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0u8; 1024]);
        stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nfirst\n\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        stream.write_all(b"7\r\nsecond\n\r\n0\r\n\r\n").unwrap();
    });
    let mut c = client();
    c.timeout = Duration::from_millis(500);
    let url = Url::parse(&format!("http://127.0.0.1:{port}/events")).unwrap();
    let mut resp = c.request_streaming(&Request::get(&url)).unwrap();
    let mut body = Vec::new();
    resp.read_to_end(&mut body).expect("the pause outlasted the timeout");
    assert_eq!(body, b"first\nsecond\n");
    server.join().unwrap();
}

#[test]
fn a_reused_connection_takes_the_timeout_of_the_new_request() {
    let server = Server::start(|request, _| {
        if request.target == "/slow" {
            std::thread::sleep(Duration::from_millis(2500));
        }
        ok(&[], "done")
    });
    let client = client(); // 5 s
    assert_eq!(text(&client.get(&server.url("/fast")).unwrap()), "done");
    let options = RequestOptions { timeout: Some(Duration::from_millis(300)), ..RequestOptions::default() };
    let started = std::time::Instant::now();
    let result = client.request(&Request::get(&server.url("/slow")).with_options(options));
    let waited = started.elapsed();
    assert!(result.is_err(), "the 300 ms timeout was not applied");
    assert!(waited < Duration::from_millis(2000), "waited {waited:?}");
    assert_eq!(server.connections(), 1, "the second request must have reused the connection");
}

#[test]
fn send_gpc_header_can_be_toggled() {
    let server = Server::start(|req, _| {
        let gpc = req.header("sec-gpc").unwrap_or("none");
        ok(&[], gpc)
    });
    let c = client();
    assert!(c.send_gpc());
    let r1 = c.get(&server.url("/a")).unwrap();
    assert_eq!(r1.body, b"1");
    c.set_send_gpc(false);
    assert!(!c.send_gpc());
    let r2 = c.get(&server.url("/b")).unwrap();
    assert_eq!(r2.body, b"none");
}

/// Fetch section 4.1, step 12: an image request asks for images; other
/// requests keep the client's default.
#[test]
fn image_requests_send_the_fetch_image_accept_value() {
    let server = Server::start(|req, _| ok(&[], req.header("accept").unwrap_or("none")));
    let c = client();
    let image = RequestOptions::default().with_destination(Destination::Image);
    let r = c.get_with(&server.url("/i.avif"), &image).unwrap();
    assert_eq!(text(&r), "image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5");
    let r = c.get(&server.url("/page")).unwrap();
    assert!(text(&r).starts_with("text/html"), "{}", text(&r));
}

#[test]
fn preconnect_warms_connection_pool() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_srv = accepts.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok");
        }
    });
    let c = Arc::new(client());
    let url = Url::parse(&format!("http://127.0.0.1:{port}/hello")).unwrap();
    c.preconnect(&url);
    // Wait briefly for the background preconnect to establish the TCP socket.
    for _ in 0..50 {
        if accepts.load(Ordering::SeqCst) >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(accepts.load(Ordering::SeqCst), 1, "preconnect should open a TCP socket");
    let resp = c.get(&url).unwrap();
    assert_eq!(resp.body, b"ok");
    assert_eq!(accepts.load(Ordering::SeqCst), 1, "GET should reuse the preconnected socket");
    srv.join().unwrap();
}

#[test]
fn known_hsts_hosts_are_reached_over_https_and_mixed_content_is_refused() {
    let client = Client::new().without_tls();
    let page = Url::parse("https://site.test/").unwrap();
    // A script over http from an https page never leaves the client.
    let script = RequestOptions::default().with_referrer(&page).with_destination(Destination::Script);
    let result = client.get_with(&Url::parse("http://cdn.test/x.js").unwrap(), &script);
    assert!(matches!(result, Err(NetError::MixedContent(_))), "{result:?}");
    // An image is upgraded instead.
    let image = RequestOptions::default().with_referrer(&page).with_destination(Destination::Image);
    let url = client.secure_url(Url::parse("http://cdn.test/a.png").unwrap(), &image).unwrap();
    assert_eq!(url.to_string(), "https://cdn.test/a.png");

    // A Known HSTS Host (and its subdomains) is made https before connecting.
    let mut headers = Headers::new();
    headers.push("Strict-Transport-Security", "max-age=600; includeSubDomains");
    client.note_hsts(&Url::parse("http://hsts.test/").unwrap(), &headers);
    assert!(!client.is_hsts_host("hsts.test"), "a field over http is ignored (RFC 6797 §8.1)");
    client.note_hsts(&Url::parse("https://hsts.test/").unwrap(), &headers);
    assert!(client.is_hsts_host("www.hsts.test"));
    let url = client.secure_url(Url::parse("http://www.hsts.test:80/p?q").unwrap(), &RequestOptions::default()).unwrap();
    assert_eq!(url.to_string(), "https://www.hsts.test/p?q");
    client.clear_hsts();
    assert!(!client.is_hsts_host("hsts.test"));
}

#[test]
fn range_requests_send_identity_accept_encoding_and_serve_from_cache() {
    let server = Server::start(|req, _| {
        if let Some(range) = req.header("range") {
            let ae = req.header("accept-encoding").unwrap_or("missing");
            let body = format!("{range}|{ae}");
            reply("206 Partial Content", &["Content-Range: bytes 0-9/100"], body.as_bytes())
        } else {
            ok(&["Cache-Control: max-age=60", "ETag: \"v1\""], "full-body")
        }
    });
    let c = client();
    // An uncached Range request sends Accept-Encoding: identity to the origin.
    let uncached_url = server.url("/uncached.bin");
    let r0 = c.request(&Request::get(&uncached_url).with_header("Range", "bytes=0-9")).unwrap();
    assert_eq!(r0.status, 206);
    assert_eq!(text(&r0), "bytes=0-9|identity");

    // Prime the HTTP cache with a fresh 200 response.
    let url = server.url("/media.bin");
    let r1 = c.get(&url).unwrap();
    assert_eq!(r1.status, 200);
    assert_eq!(r1.body, b"full-body");
    assert_eq!(server.requests(), 2);

    // A subsequent Range request is served as 206 directly from the cached 200.
    let r2 = c.request(&Request::get(&url).with_header("Range", "bytes=0-3")).unwrap();
    assert_eq!(r2.status, 206);
    assert_eq!(r2.body, b"full");
    assert_eq!(r2.headers.get("content-range"), Some("bytes 0-3/9"));
    assert_eq!(server.requests(), 2);

    // The original cached 200 entry remains intact for non-Range requests.
    let r3 = c.get(&url).unwrap();
    assert_eq!(r3.status, 200);
    assert_eq!(r3.body, b"full-body");
    assert_eq!(server.requests(), 2);
}

#[test]
fn schemeful_same_site_treats_http_and_https_as_cross_site() {
    let https_app = Url::parse("https://app.example.com/api").unwrap();
    let https_other = Url::parse("https://other.example.com/page").unwrap();
    let http_same_host = Url::parse("http://app.example.com/page").unwrap();
    let guc_a = Url::parse("https://user-a.googleusercontent.com/").unwrap();
    let guc_b = Url::parse("https://user-b.googleusercontent.com/").unwrap();

    // Same scheme + same registrable domain -> same-site.
    let ctx_same = RequestOptions::default().with_referrer(&https_other).cookie_context(&https_app, "GET");
    assert!(ctx_same.same_site);

    // Different scheme (http -> https) on the SAME host -> cross-site!
    let ctx_downgrade = RequestOptions::default().with_referrer(&http_same_host).cookie_context(&https_app, "GET");
    assert!(!ctx_downgrade.same_site, "http:// must be cross-site to https:// (Schemeful Same-Site)");

    // Multi-tenant PSL (googleusercontent.com) -> different subdomains are cross-site!
    let ctx_guc = RequestOptions::default().with_referrer(&guc_a).cookie_context(&guc_b, "GET");
    assert!(!ctx_guc.same_site, "distinct googleusercontent.com subdomains must be cross-site");
}

#[test]
fn fetch_metadata_headers_follow_w3c_spec() {
    let c = client();
    let https_target = Url::parse("https://mail.google.com/mail/u/0/").unwrap();

    // 1. User-initiated navigation -> Sec-Fetch-Site: none, Mode: navigate, Dest: document, User: ?1.
    let h = c.request_headers(&https_target, "GET", &Headers::new(), None, &RequestOptions::default()).unwrap();
    assert_eq!(h.get("sec-fetch-site"), Some("none"));
    assert_eq!(h.get("sec-fetch-mode"), Some("navigate"));
    assert_eq!(h.get("sec-fetch-dest"), Some("document"));
    assert_eq!(h.get("sec-fetch-user"), Some("?1"));

    // 2. Link navigation from same-site subdomain -> same-site, navigate, document, no Sec-Fetch-User.
    let from_accounts = Url::parse("https://accounts.google.com/signin").unwrap();
    let opts = RequestOptions::default().navigation_from(Some(&from_accounts));
    let h = c.request_headers(&https_target, "GET", &Headers::new(), None, &opts).unwrap();
    assert_eq!(h.get("sec-fetch-site"), Some("same-site"));
    assert_eq!(h.get("sec-fetch-mode"), Some("navigate"));
    assert_eq!(h.get("sec-fetch-dest"), Some("document"));
    assert_eq!(h.get("sec-fetch-user"), None);

    // 3. Schemeful cross-site (http -> https on same host) -> cross-site.
    let from_http = Url::parse("http://mail.google.com/").unwrap();
    let opts = RequestOptions::default().with_referrer(&from_http).with_destination(Destination::Script);
    let h = c.request_headers(&https_target, "GET", &Headers::new(), None, &opts).unwrap();
    assert_eq!(h.get("sec-fetch-site"), Some("cross-site"));
    assert_eq!(h.get("sec-fetch-mode"), Some("no-cors"));
    assert_eq!(h.get("sec-fetch-dest"), Some("script"));
    assert_eq!(h.get("sec-fetch-user"), None);

    // 4. Cross-site CORS fetch (Origin header present) -> cors, empty.
    let mut extra = Headers::new();
    extra.push("Origin", "https://evil.example");
    let from_evil = Url::parse("https://evil.example/").unwrap();
    let opts = RequestOptions::default().with_referrer(&from_evil).with_destination(Destination::Fetch);
    let h = c.request_headers(&https_target, "POST", &extra, Some(b"{}"), &opts).unwrap();
    assert_eq!(h.get("sec-fetch-site"), Some("cross-site"));
    assert_eq!(h.get("sec-fetch-mode"), Some("cors"));
    assert_eq!(h.get("sec-fetch-dest"), Some("empty"));

    // 5. All destinations map cleanly.
    for (dest, expected) in [
        (Destination::Frame, "iframe"),
        (Destination::Script, "script"),
        (Destination::Style, "style"),
        (Destination::Image, "image"),
        (Destination::Font, "font"),
        (Destination::Media, "media"),
        (Destination::Fetch, "empty"),
    ] {
        let opts = RequestOptions::default().with_referrer(&https_target).with_destination(dest);
        let h = c.request_headers(&https_target, "GET", &Headers::new(), None, &opts).unwrap();
        assert_eq!(h.get("sec-fetch-site"), Some("same-origin"));
        assert_eq!(h.get("sec-fetch-dest"), Some(expected), "{dest:?}");
    }

    // 6. Plain non-loopback HTTP MUST NOT receive Sec-Fetch-* headers.
    let plain_http = Url::parse("http://example.com/page").unwrap();
    let h = c.request_headers(&plain_http, "GET", &Headers::new(), None, &RequestOptions::default()).unwrap();
    assert_eq!(h.get("sec-fetch-site"), None);
    assert_eq!(h.get("sec-fetch-mode"), None);
    assert_eq!(h.get("sec-fetch-dest"), None);
    assert_eq!(h.get("sec-fetch-user"), None);

    // 7. Loopback HTTP DOES receive Sec-Fetch-* headers over the wire.
    let server = Server::start(|req, _| {
        let summary = format!(
            "{}|{}|{}|{}",
            req.header("sec-fetch-site").unwrap_or("-"),
            req.header("sec-fetch-mode").unwrap_or("-"),
            req.header("sec-fetch-dest").unwrap_or("-"),
            req.header("sec-fetch-user").unwrap_or("-"),
        );
        ok(&[], &summary)
    });
    let r = c.get(&server.url("/")).unwrap();
    assert_eq!(text(&r), "none|navigate|document|?1");
}

#[test]
fn http_cache_is_partitioned_by_top_level_site() {
    let server = Server::start(|_, n| ok(&["Cache-Control: max-age=60"], &format!("resp-{n}")));
    let c = client();
    let res_url = server.url("/shared.js");

    let site_a_page1 = Url::parse("https://site-a.example/one").unwrap();
    let site_a_page2 = Url::parse("https://sub.site-a.example/two").unwrap();
    let evil_page = Url::parse("https://evil.example/probe").unwrap();

    // Site A fetches /shared.js -> misses cache (resp-0), then same top-level site hits cache (resp-0).
    let r1 = c.get_with(&res_url, &RequestOptions::default().with_referrer(&site_a_page1)).unwrap();
    let r2 = c.get_with(&res_url, &RequestOptions::default().with_referrer(&site_a_page2)).unwrap();
    assert_eq!(text(&r1), "resp-0");
    assert_eq!(text(&r2), "resp-0");
    assert_eq!(server.requests(), 1);

    // Evil site fetches the exact same URL -> MUST MISS cache (resp-1), preventing cache-probing XS-Leaks!
    let r3 = c.get_with(&res_url, &RequestOptions::default().with_referrer(&evil_page)).unwrap();
    assert_eq!(text(&r3), "resp-1");
    assert_eq!(server.requests(), 2);

    // Evil site's own second fetch hits its own partition (resp-1), while Site A still gets resp-0.
    let r4 = c.get_with(&res_url, &RequestOptions::default().with_referrer(&evil_page)).unwrap();
    let r5 = c.get_with(&res_url, &RequestOptions::default().with_referrer(&site_a_page1)).unwrap();
    assert_eq!(text(&r4), "resp-1");
    assert_eq!(text(&r5), "resp-0");
    assert_eq!(server.requests(), 2);
}

#[test]
fn client_observes_dbsc_headers_and_exports_security_helpers() {
    // Public crate-root re-exports for slopbrowse (WebAuthn rpId + password zeroize).
    assert!(crate::is_public_suffix("googleusercontent.com"));
    assert!(!crate::is_public_suffix("accounts.google.com"));
    let mut buf = [0x55u8; 16];
    crate::zeroize_bytes(&mut buf);
    assert_eq!(buf, [0u8; 16]);

    // DBSC header hook on Client.
    let server = Server::start(|_, _| {
        ok(
            &[r#"Sec-Session-Registration: (ES256); path="/RotateBoundCookies"; challenge="c1""#],
            "ok",
        )
    });
    let c = client();
    c.get(&server.url("/login")).unwrap();
    assert_eq!(c.dbsc_store().pending_registrations().len(), 1);
    assert_eq!(c.dbsc_store().pending_registrations()[0].1.path, "/RotateBoundCookies");

    // Plain non-loopback HTTP DBSC headers are ignored.
    let mut hdrs = Headers::new();
    hdrs.push("Sec-Session-Registration", r#"(ES256); path="/evil""#);
    c.note_dbsc_headers(&Url::parse("http://insecure.example/").unwrap(), &hdrs);
    assert_eq!(c.dbsc_store().pending_registrations().len(), 1);

    // Clearing cookies also clears DBSC state.
    c.clear_cookies();
    assert!(c.dbsc_store().pending_registrations().is_empty());
}

#[test]
fn unsafe_method_invalidates_target_and_same_origin_locations() {
    let server = Server::start(|req, n| {
        if req.method == "POST" {
            reply(
                "201 Created",
                &["Location: /item/1", "Content-Location: /latest"],
                b"created",
            )
        } else {
            ok(&["Cache-Control: max-age=60"], &format!("v{n}"))
        }
    });
    let c = client();
    let target = server.url("/items");
    let item1 = server.url("/item/1");
    let latest = server.url("/latest");
    let untouched = server.url("/other");

    // Populate cache for all four URIs.
    assert_eq!(text(&c.get(&target).unwrap()), "v0");
    assert_eq!(text(&c.get(&item1).unwrap()), "v1");
    assert_eq!(text(&c.get(&latest).unwrap()), "v2");
    assert_eq!(text(&c.get(&untouched).unwrap()), "v3");
    assert_eq!(server.requests(), 4);

    // POST /items returns 201 with same-origin Location & Content-Location -> invalidates those three.
    let post = c.request(&Request::post(&target, "text/plain", b"new")).unwrap();
    assert_eq!(post.status, 201);
    assert_eq!(server.requests(), 5);

    // Untouched URI still served from cache; invalidated URIs hit the server again.
    assert_eq!(text(&c.get(&untouched).unwrap()), "v3");
    assert_eq!(server.requests(), 5);
    assert_eq!(text(&c.get(&target).unwrap()), "v5");
    assert_eq!(text(&c.get(&item1).unwrap()), "v6");
    assert_eq!(text(&c.get(&latest).unwrap()), "v7");
    assert_eq!(server.requests(), 8);
}

#[test]
fn only_if_cached_returns_504_on_miss_and_serves_cached_hit() {
    let server = Server::start(|_, n| ok(&["Cache-Control: max-age=60"], &format!("hit-{n}")));
    let c = client();
    let url = server.url("/cached");

    // Miss with only-if-cached returns 504 without hitting the server.
    let miss = c.request(&Request::get(&url).with_header("Cache-Control", "only-if-cached")).unwrap();
    assert_eq!(miss.status, 504);
    assert_eq!(server.requests(), 0);

    // Prime the cache.
    let primed = c.get(&url).unwrap();
    assert_eq!(text(&primed), "hit-0");
    assert_eq!(server.requests(), 1);

    // Hit with only-if-cached returns 200 from cache without contacting the server.
    let hit = c.request(&Request::get(&url).with_header("Cache-Control", "only-if-cached")).unwrap();
    assert_eq!(hit.status, 200);
    assert_eq!(text(&hit), "hit-0");
    assert_eq!(server.requests(), 1);
}

#[test]
fn non_default_status_codes_cached_with_explicit_freshness() {
    let server = Server::start(|req, n| match req.target.as_str() {
        "/400" => reply("400 Bad Request", &["Cache-Control: max-age=60"], format!("bad-{n}").as_bytes()),
        "/500" => reply("500 Internal Server Error", &["Cache-Control: max-age=60"], format!("err-{n}").as_bytes()),
        "/204" => reply("204 No Content", &["Cache-Control: max-age=60"], b""),
        _ => ok(&[], "other"),
    });
    let c = client();

    // Streaming path (used by fetch()) caches 400, 500, and 204 with explicit freshness.
    for path in ["/400", "/500", "/204"] {
        let u = server.url(path);
        let mut s1 = c.request_streaming(&Request::get(&u)).unwrap();
        let mut b1 = Vec::new();
        s1.read_to_end(&mut b1).unwrap();
        let mut s2 = c.request_streaming(&Request::get(&u)).unwrap();
        let mut b2 = Vec::new();
        s2.read_to_end(&mut b2).unwrap();
        assert_eq!(s1.status, s2.status);
        assert_eq!(b1, b2);
    }
    assert_eq!(server.requests(), 3);
}

#[test]
fn stale_while_revalidate_triggers_background_refresh() {
    let server = Server::start(|_, n| {
        ok(
            &["Cache-Control: private, max-age=0, stale-while-revalidate=60"],
            &format!("gen-{n}"),
        )
    });
    let c = client();
    let url = server.url("/swr.js");

    // 1st request primes the cache with gen-0.
    let r1 = c.get(&url).unwrap();
    assert_eq!(text(&r1), "gen-0");
    assert_eq!(server.requests(), 1);

    // 2nd request serves stale gen-0 immediately and spawns background revalidation.
    let r2 = c.get(&url).unwrap();
    assert_eq!(text(&r2), "gen-0");

    // Wait for background revalidation to reach the server and update the cache.
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.requests() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.requests(), 2);

    // Give the background thread a brief moment to store gen-1 into the cache.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_refreshed = false;
    while Instant::now() < deadline {
        let r3 = c.get(&url).unwrap();
        if text(&r3) == "gen-1" {
            saw_refreshed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_refreshed, "background SWR revalidation must refresh cached entry to gen-1");
}

#[test]
fn post_and_patch_with_content_location_populate_cache() {
    let server = Server::start(|req, n| match req.method.as_str() {
        "POST" | "PATCH" => ok(
            &["Cache-Control: private, max-age=60", "Content-Location: /res"],
            &format!("{}-{n}", req.method),
        ),
        _ => ok(&[], &format!("get-{n}")),
    });
    let c = client();
    let url = server.url("/res");

    let post = c.request(&Request::post(&url, "text/plain", b"abc")).unwrap();
    assert_eq!(text(&post), "POST-0");
    let get1 = c.get(&url).unwrap();
    assert_eq!(text(&get1), "POST-0");
    assert_eq!(server.requests(), 1);

    let patch = c.request(&Request::new("PATCH", &url).with_body(b"xyz".to_vec())).unwrap();
    assert_eq!(text(&patch), "PATCH-1");
    let get2 = c.get(&url).unwrap();
    assert_eq!(text(&get2), "PATCH-1");
    assert_eq!(server.requests(), 2);
}

#[test]
fn no_vary_search_serves_cached_entry_across_ignored_params() {
    let server = Server::start(|_, n| {
        ok(
            &["Cache-Control: max-age=60", "No-Vary-Search: params=(\"utm\"), key-order"],
            &format!("v{n}"),
        )
    });
    let c = client();
    let r1 = c.get(&server.url("/page?utm=1&b=2&a=1")).unwrap();
    let r2 = c.get(&server.url("/page?a=1&b=2&utm=999")).unwrap();
    assert_eq!(text(&r1), "v0");
    assert_eq!(text(&r2), "v0");
    assert_eq!(server.requests(), 1);
}

#[test]
fn bad_gzip_body_errors_on_request_and_on_stream_read() {
    let server = Server::start(|_, _| reply("200 OK", &["Content-Encoding: gzip"], b"not actually gzip"));
    let c = client();
    let url = server.url("/bad.gz");

    // Buffered request returns a protocol error.
    assert!(c.get(&url).is_err());

    // Streaming request resolves status 200, then fails when consuming the body.
    let mut stream = c.request_streaming(&Request::get(&url)).unwrap();
    assert_eq!(stream.status, 200);
    let mut buf = Vec::new();
    assert!(stream.read_to_end(&mut buf).is_err());
}

fn ws_test_accept(key: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let digest = crate::sha::sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
    let mut out = String::new();
    for chunk in digest.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

fn spawn_raw_ws_frame_server(frames: Vec<u8>) -> u16 {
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
        let key = head
            .lines()
            .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
            .unwrap()
            .trim()
            .to_string();
        let accept = ws_test_accept(&key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        s.write_all(resp.as_bytes()).unwrap();
        s.write_all(&frames).unwrap();
        let _ = s.flush();
    });
    port
}

fn poll_ws_until(ws: &mut WebSocket) -> Result<WebSocketMessage, NetError> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match ws.poll()? {
            Some(m) => return Ok(m),
            None if Instant::now() >= deadline => {
                return Err(NetError::Protocol("timed out".into()));
            }
            None => {}
        }
    }
}

#[test]
fn ws_rejects_invalid_utf8_in_text_and_close_reason() {
    // 1. Invalid UTF-8 in a text frame (0xFF 0xFE).
    let port = spawn_raw_ws_frame_server(vec![0x81, 0x02, 0xFF, 0xFE]);
    let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
    let mut ws = Client::new().websocket(&url, &[], "http://127.0.0.1").unwrap();
    assert!(matches!(poll_ws_until(&mut ws), Err(NetError::Protocol(ref m)) if m.contains("UTF-8")));

    // 2. Invalid UTF-8 in Close frame reason (code 1000 + 0xFF).
    let port = spawn_raw_ws_frame_server(vec![0x88, 0x03, 0x03, 0xE8, 0xFF]);
    let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
    let mut ws = Client::new().websocket(&url, &[], "http://127.0.0.1").unwrap();
    assert!(matches!(poll_ws_until(&mut ws), Err(NetError::Protocol(ref m)) if m.contains("UTF-8")));
}

#[test]
fn ws_rejects_rsv_masked_control_unknown_opcode_and_bad_fragmentation() {
    let cases: &[(&str, Vec<u8>)] = &[
        // Non-zero RSV1 bit on text frame.
        ("RSV", vec![0xC1, 0x02, b'h', b'i']),
        // Masked server-to-client frame.
        ("masked", vec![0x81, 0x82, 0x11, 0x22, 0x33, 0x44, b'h' ^ 0x11, b'i' ^ 0x22]),
        // Fragmented Ping control frame (FIN=0, opcode=9).
        ("fragmented control", vec![0x09, 0x00]),
        // Control frame with payload length 126 (> 125).
        ("control frame payload", {
            let mut v = vec![0x89, 126, 0, 126];
            v.extend(std::iter::repeat(b'a').take(126));
            v
        }),
        // Unknown reserved opcode 3.
        ("unknown opcode", vec![0x83, 0x02, b'o', b'k']),
        // Continuation frame without active fragmented message.
        ("continuation", vec![0x80, 0x02, b'h', b'i']),
        // New data frame while fragmented message is in progress.
        ("fragmented message", vec![0x01, 0x01, b'a', 0x81, 0x01, b'b']),
        // Close frame with 1-byte payload.
        ("1-byte", vec![0x88, 0x01, 0x00]),
        // Close frame with forbidden wire status code 1005.
        ("invalid close code", vec![0x88, 0x02, 0x03, 0xED]),
    ];
    for (expected_substr, raw_frames) in cases {
        let port = spawn_raw_ws_frame_server(raw_frames.clone());
        let url = Url::parse(&format!("ws://127.0.0.1:{port}/")).unwrap();
        let mut ws = Client::new().websocket(&url, &[], "http://127.0.0.1").unwrap();
        let err = poll_ws_until(&mut ws).err().expect("invalid frame must fail");
        assert!(
            matches!(err, NetError::Protocol(ref m) if m.contains(expected_substr)),
            "expected error containing {expected_substr:?}, got {err:?}"
        );
    }
}

#[test]
fn ws_validates_handshake_headers_and_stores_set_cookie() {
    let spawn_handshake = |extra: &'static str, omit_upgrade: bool, omit_conn: bool| -> u16 {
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
            let key = head
                .lines()
                .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap()
                .trim()
                .to_string();
            let accept = ws_test_accept(&key);
            let mut resp = String::from("HTTP/1.1 101 Switching Protocols\r\n");
            if !omit_upgrade {
                resp.push_str("Upgrade: websocket\r\n");
            }
            if !omit_conn {
                resp.push_str("Connection: Upgrade\r\n");
            }
            resp.push_str(&format!("Sec-WebSocket-Accept: {accept}\r\n{extra}\r\n"));
            let _ = s.write_all(resp.as_bytes());
        });
        port
    };

    let c = Client::new();
    // Missing Upgrade header.
    let p = spawn_handshake("", true, false);
    assert!(c.websocket(&Url::parse(&format!("ws://127.0.0.1:{p}/")).unwrap(), &[], "").is_err());

    // Missing Connection: Upgrade header.
    let p = spawn_handshake("", false, true);
    assert!(c.websocket(&Url::parse(&format!("ws://127.0.0.1:{p}/")).unwrap(), &[], "").is_err());

    // Unrequested Sec-WebSocket-Extensions header.
    let p = spawn_handshake("Sec-WebSocket-Extensions: permessage-deflate\r\n", false, false);
    assert!(c.websocket(&Url::parse(&format!("ws://127.0.0.1:{p}/")).unwrap(), &[], "").is_err());

    // Offered protocol not selected by server.
    let p = spawn_handshake("", false, false);
    assert!(c
        .websocket(&Url::parse(&format!("ws://127.0.0.1:{p}/")).unwrap(), &["chat".into()], "")
        .is_err());

    // Multiple Sec-WebSocket-Protocol headers.
    let p = spawn_handshake("Sec-WebSocket-Protocol: chat, other\r\n", false, false);
    assert!(c
        .websocket(
            &Url::parse(&format!("ws://127.0.0.1:{p}/")).unwrap(),
            &["chat".into(), "other".into()],
            "",
        )
        .is_err());

    // Set-Cookie on 101 response is stored in the client's cookie jar.
    let p = spawn_handshake("Set-Cookie: ws_sid=xyz123; Path=/\r\n", false, false);
    let ws_url = Url::parse(&format!("ws://127.0.0.1:{p}/ws")).unwrap();
    let origin = format!("http://127.0.0.1:{p}");
    let _ws = c.websocket(&ws_url, &[], &origin).unwrap();
    let http_url = Url::parse(&format!("http://127.0.0.1:{p}/ws")).unwrap();
    assert!(c.cookies_for(&http_url).contains("ws_sid=xyz123"));
}

#[test]
fn ws_validate_close_args_enforces_code_and_reason_limits() {
    assert!(crate::ws::validate_close_args(None, "").is_ok());
    assert!(crate::ws::validate_close_args(Some(1000), "normal").is_ok());
    assert!(crate::ws::validate_close_args(Some(3000), "").is_ok());
    assert!(crate::ws::validate_close_args(Some(4999), &"a".repeat(123)).is_ok());
    // Invalid close codes.
    assert!(crate::ws::validate_close_args(Some(999), "").is_err());
    assert!(crate::ws::validate_close_args(Some(1001), "").is_err());
    assert!(crate::ws::validate_close_args(Some(2999), "").is_err());
    assert!(crate::ws::validate_close_args(Some(5000), "").is_err());
    // Reason exceeding 123 UTF-8 bytes.
    assert!(crate::ws::validate_close_args(Some(1000), &"a".repeat(124)).is_err());
}

#[test]
fn rfc6265bis_cookies_ctls_nameless_max_age_expires_path_prefixes_and_size_limits() {
    let mut jar = crate::cookies::CookieJar::default();
    let now: i64 = 1_750_000_000;
    let root_https = Url::parse("https://localhost/").unwrap();
    let sub_https = Url::parse("https://localhost/dir/page.html").unwrap();

    // 1. Control characters: reject 0x00..=0x08, 0x0A..=0x1F, 0x7F; accept HTAB (0x09).
    for b in (0x00u8..=0x1Fu8).chain(std::iter::once(0x7Fu8)) {
        let ch = b as char;
        let header = format!("k{b}{ch}x=v");
        jar.set(&root_https, &header, true, now);
        let got = jar.header_for(&root_https, true, now);
        if b == 0x09 {
            assert!(got.contains("k9\tx=v"), "HTAB must be accepted: {got:?}");
        } else {
            assert!(!got.contains(&format!("k{b}")), "CTL 0x{b:02x} must be rejected: {got:?}");
        }
    }
    jar.clear();

    // 2. Nameless cookies, empty name+value rejection, and nameless prefix impersonation.
    jar.set(&root_https, "=", true, now);
    jar.set(&root_https, "", true, now);
    jar.set(&root_https, "=__Secure-fake=1", true, now);
    jar.set(&root_https, "=__Host-fake=1", true, now);
    assert_eq!(jar.header_for(&root_https, true, now), "");
    jar.set(&root_https, "=test=2", true, now);
    assert_eq!(jar.header_for(&root_https, true, now), "test=2");
    jar.set(&root_https, "===test=2b", true, now);
    assert_eq!(jar.header_for(&root_https, true, now), "==test=2b");
    jar.clear();

    // 3. Max-Age edge cases & Expires month-first / non-ASCII timezone / asctime.
    jar.set(&root_https, "a=1; Max-Age=+0", true, now);
    jar.set(&root_https, "b=2; Max-Age=--0", true, now);
    jar.set(&root_https, "c=3; Max-Age=$0", true, now);
    jar.set(&root_https, "d=4; Max-Age=50,399", true, now);
    jar.set(&root_https, "e=5; Max-Age=-999999999999999999999999", true, now);
    jar.set(&root_https, "f=6; Expires=Thu Apr 10 1980 16:33:12 GMT-0700 (\u{0398}\u{03b5}\u{03c1}\u{03b9}\u{03bd}\u{03ae})", true, now);
    jar.set(&root_https, "g=7; Expires=Fri Jan 01 03:14:07 2038", true, now);
    assert_eq!(jar.header_for(&root_https, true, now), "a=1; b=2; c=3; d=4; g=7");
    jar.clear();

    // 4. __Host- prefix: reject Domain=localhost and missing/empty/bare Path even on `/`.
    jar.set(&root_https, "__Host-dom=1; Secure; Path=/; Domain=localhost", true, now);
    jar.set(&root_https, "__Host-nopath=1; Secure", true, now);
    jar.set(&root_https, "__Host-empty=1; Secure; Path=", true, now);
    jar.set(&root_https, "__Host-bare=1; Secure; Path", true, now);
    jar.set(&root_https, "__Host-ok=1; Secure; Path=/", true, now);
    assert_eq!(jar.header_for(&root_https, true, now), "__Host-ok=1");
    jar.clear();

    // 5. Non-ASCII winning Path attribute fails to parse; losing non-ASCII Path overridden by ASCII succeeds.
    jar.set(&sub_https, "badpath=1; Path=/dir/\u{4e2d}", true, now);
    jar.set(&sub_https, "goodpath=2; Path=/dir/\u{4e2d}; Path=/dir", true, now);
    assert_eq!(jar.header_for(&sub_https, true, now), "goodpath=2");
    jar.clear();

    // 6. 4096-byte name+value limit and 1024-byte attribute limit.
    let ok_4096 = format!("{}={}", "t".repeat(2048), "1".repeat(2048));
    let bad_4097 = format!("{}={}", "t".repeat(2048), "1".repeat(2049));
    jar.set(&root_https, &bad_4097, true, now);
    assert_eq!(jar.header_for(&root_https, true, now), "");
    jar.set(&root_https, &ok_4096, true, now);
    assert_eq!(jar.header_for(&root_https, true, now), ok_4096);
    jar.clear();
    let long_neg_max_age = format!("m=1; Max-Age=-{}", "1".repeat(1024));
    jar.set(&root_https, &long_neg_max_age, true, now);
    assert_eq!(jar.header_for(&root_https, true, now), "m=1");
}

#[test]
fn response_headers_reject_nul_and_bare_cr() {
    let server = Server::start(|req, _| match req.target.as_str() {
        "/nul" => raw("HTTP/1.1 200 OK\r\nSet-Cookie: a\0b=1\r\nContent-Length: 2\r\n\r\nok").close(),
        "/cr" => raw("HTTP/1.1 200 OK\r\nSet-Cookie: a\rb=1\r\nContent-Length: 2\r\n\r\nok").close(),
        _ => ok(&[], "ok"),
    });
    let c = client();
    assert!(matches!(c.get(&server.url("/nul")), Err(NetError::Protocol(_))));
    assert!(matches!(c.get(&server.url("/cr")), Err(NetError::Protocol(_))));
    assert_eq!(text(&c.get(&server.url("/ok")).unwrap()), "ok");
}

#[cfg(feature = "rustls")]
#[test]
fn wss_tls_websocket_handshake_and_echo_over_loopback() {
    let certs_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../wpt/tools/certs");
    let cert_path = certs_dir.join("web-platform.test.pem");
    let key_path = certs_dir.join("web-platform.test.key");
    let ca_path = certs_dir.join("cacert.pem");
    if !cert_path.is_file() || !key_path.is_file() || !ca_path.is_file() {
        return;
    }
    let acceptor = Arc::new(TlsAcceptor::from_pem_files(&cert_path, &key_path).unwrap());
    let ca_pem = std::fs::read_to_string(&ca_path).unwrap();
    let connector = Arc::new(RustlsConnector::with_extra_root_pem(&ca_pem).unwrap());

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut tls = acceptor.accept(tcp).unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            tls.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        let head_str = String::from_utf8_lossy(&head);
        let key = head_str
            .lines()
            .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
            .unwrap()
            .trim()
            .to_string();
        let mut digest_in = Vec::new();
        digest_in.extend_from_slice(key.as_bytes());
        digest_in.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let digest = crate::sha::sha1(&digest_in);
        const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut accept = String::new();
        for chunk in digest.chunks(3) {
            let n = u32::from(chunk[0]) << 16
                | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
                | u32::from(*chunk.get(2).unwrap_or(&0));
            for i in 0..4 {
                accept.push(if i <= chunk.len() { ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
            }
        }
        write!(
            tls,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .unwrap();
        tls.flush().unwrap();

        // Read one masked text frame and echo it back unmasked, then send Close(1000, "bye").
        let mut hdr = [0u8; 2];
        tls.read_exact(&mut hdr).unwrap();
        let len = usize::from(hdr[1] & 0x7F);
        let mut mask = [0u8; 4];
        tls.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; len];
        tls.read_exact(&mut payload).unwrap();
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        let mut reply = vec![0x81, payload.len() as u8];
        reply.extend_from_slice(&payload);
        reply.extend_from_slice(&[0x88, 5, 0x03, 0xE8, b'b', b'y', b'e']);
        tls.write_all(&reply).unwrap();
        tls.flush().unwrap();
        tls.send_close_notify();
    });

    let c = Client::new().with_tls(connector);
    let url = Url::parse(&format!("wss://localhost:{port}/echo")).unwrap();
    let mut ws = c.websocket(&url, &[], "https://localhost").unwrap();
    ws.send_text("hello wss").unwrap();
    let next = |ws: &mut WebSocket| loop {
        if let Some(m) = ws.poll().unwrap() {
            return m;
        }
    };
    assert_eq!(next(&mut ws), WebSocketMessage::Text("hello wss".into()));
    assert_eq!(next(&mut ws), WebSocketMessage::Close(Some(1000), "bye".into()));
    srv.join().unwrap();
}
