//! Networking for SlopBrowse: an HTTP/1.1 and HTTP/2 client written from scratch.
//!
//! TLS is the one part handed to a library. It sits behind the
//! [`TlsConnector`] trait, so a home-grown TLS stack can replace the default
//! `rustls` backend without touching any of the HTTP code:
//!
//! ```ignore
//! let client = Client::new().with_tls(Arc::new(MyOwnTls::new()));
//! ```
//!
//! A [`Client`] keeps connections alive in a pool, remembers cookies
//! (RFC 6265), caches responses in memory (RFC 9111) and decodes gzip,
//! deflate and Brotli bodies. It is meant to be shared: all of that state sits behind
//! mutexes, so one `Arc<Client>` serves every thread.

mod cache;
mod cookies;
mod data_url;
mod date;
/// W3C Device Bound Session Credentials (DBSC) with Windows CNG TPM 2.0 backend.
pub mod dbsc;
mod disk_cache;
pub mod encoding;
mod h2;
#[cfg(feature = "rustls")]
mod h3;
pub mod hsts;
mod http;
pub mod mixed;
mod pool;
mod psl;
mod socket;
/// The Secure Hash Algorithms (FIPS 180-4).
pub mod sha;
#[cfg(test)]
mod tests;
mod tls;
/// Authenticated encryption at rest (ChaCha20-Poly1305) for persistent profile secrets.
pub mod vault;
mod ws;

pub use disk_cache::DEFAULT_DISK_CACHE_SIZE;
pub use http::Headers;
pub use psl::is_public_suffix;
#[cfg(feature = "rustls")]
pub use tls::RustlsConnector;
pub use tls::{add_extra_root_cert_pem, Negotiated, ServerTlsStream, Stream, TlsAcceptor, TlsConnector};
pub use vault::zeroize_bytes;
pub use ws::{Message as WebSocketMessage, RemoteWebSocket, WebSocket};

/// Fill `buf` from the operating system's cryptographic random source (the
/// one TLS uses). False when there is none (built without the TLS backend).
pub fn fill_secure_random(buf: &mut [u8]) -> bool {
    #[cfg(feature = "rustls")]
    {
        // The same provider tls.rs uses (see there for why ring).
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        provider.secure_random.fill(buf).is_ok()
    }
    #[cfg(not(feature = "rustls"))]
    {
        let _ = buf;
        false
    }
}

use slop_url::Url;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum NetError {
    Io(io::Error),
    Tls(String),
    Protocol(String),
    UnsupportedScheme(String),
    NoTlsBackend,
    TooManyRedirects,
    BadUrl(slop_url::ParseError),
    /// The client's gate ([`Client::with_gate`]) refused the request.
    Blocked,
    /// An https page asked for this http URL as a subresource that cannot
    /// be upgraded (Mixed Content §4.4).
    MixedContent(String),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::Io(e) => write!(f, "I/O error: {e}"),
            NetError::Tls(e) => write!(f, "TLS error: {e}"),
            NetError::Protocol(e) => write!(f, "HTTP error: {e}"),
            NetError::UnsupportedScheme(s) => write!(f, "unsupported scheme \"{s}:\""),
            NetError::NoTlsBackend => f.write_str("https is not available: no TLS backend configured"),
            NetError::TooManyRedirects => f.write_str("too many redirects"),
            NetError::BadUrl(e) => write!(f, "bad URL: {e}"),
            NetError::Blocked => f.write_str("blocked by the content blocker"),
            NetError::MixedContent(url) => write!(f, "blocked as mixed content: {url}"),
        }
    }
}

impl std::error::Error for NetError {}

impl From<io::Error> for NetError {
    fn from(e: io::Error) -> Self {
        NetError::Io(e)
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    /// The final URL, after redirects.
    pub url: Url,
    pub status: u16,
    pub reason: String,
    pub headers: Headers,
    /// The body with any `Content-Encoding` already removed.
    pub body: Vec<u8>,
}

impl Response {
    pub fn content_type(&self) -> Option<&str> {
        self.headers.get("content-type")
    }
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// An HTTP response whose headers have arrived and whose body is read incrementally.
pub struct StreamingResponse {
    pub url: Url,
    pub status: u16,
    pub reason: String,
    pub headers: Headers,
    body: StreamBody,
    shutdown: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Told about the body as it is read, when an observer watches.
    watch: Option<Arc<StreamWatch>>,
}

/// A streaming response's body as it is read, for observers
/// ([`Exchange::stream`]): how much of it has come so far, whether it
/// ended, and a tap that is shown each piece.
#[derive(Default)]
pub struct StreamWatch {
    bytes: std::sync::atomic::AtomicUsize,
    ended: AtomicBool,
    tap: Mutex<Option<Box<dyn FnMut(&[u8]) + Send>>>,
}

impl StreamWatch {
    /// The bytes of the body read so far.
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Whether the body was read to its end.
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    /// Show `tap` every piece of the body from now on, on the thread that reads it.
    pub fn tap(&self, tap: impl FnMut(&[u8]) + Send + 'static) {
        *self.tap.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(tap));
    }

    fn read(&self, data: &[u8]) {
        if data.is_empty() {
            self.ended.store(true, Ordering::Relaxed);
            return;
        }
        self.bytes.fetch_add(data.len(), Ordering::Relaxed);
        if let Some(tap) = self.tap.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            tap(data);
        }
    }
}

struct StreamPoolReturn {
    lease: pool::OwnedLease,
    keep_alive: bool,
    shutdown_tcp: Arc<Mutex<Option<TcpStream>>>,
}

impl StreamPoolReturn {
    fn finish(self, conn: pool::Conn) {
        let mut guard = self.shutdown_tcp.lock().unwrap_or_else(|e| e.into_inner());
        // If `shutdown` was already called, `guard` is `None` (disarmed/aborted):
        // do not return a shut-down socket to the idle pool.
        if self.keep_alive && guard.take().is_some() {
            drop(guard);
            self.lease.release(conn);
        }
    }
}

enum StreamBody {
    Empty,
    Memory(io::Cursor<Vec<u8>>),
    Fixed {
        conn: Option<pool::Conn>,
        remaining: usize,
        pool_return: Option<StreamPoolReturn>,
    },
    Chunked {
        reader: Option<http::ChunkedReader<BufReader<Box<dyn Stream>>>>,
        socket: socket::SocketRef,
        pool_return: Option<StreamPoolReturn>,
    },
    UntilClose {
        reader: BufReader<Box<dyn Stream>>,
        _lease: Option<pool::OwnedLease>,
    },
    External(Box<dyn Read + Send>),
    Error(String),
}

impl StreamingResponse {
    fn from_response(resp: Response) -> Self {
        Self {
            url: resp.url,
            status: resp.status,
            reason: resp.reason,
            headers: resp.headers,
            body: StreamBody::Memory(io::Cursor::new(resp.body)),
            shutdown: None,
            watch: None,
        }
    }

    /// Construct a streaming response backed by a custom reader (e.g. an IPC
    /// network broker in a multi-process renderer).
    pub fn from_reader(
        url: Url,
        status: u16,
        reason: String,
        headers: Headers,
        reader: Box<dyn Read + Send>,
        shutdown: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self { url, status, reason, headers, body: StreamBody::External(reader), shutdown, watch: None }
    }

    /// A handle that immediately shuts down the underlying TCP socket to unblock
    /// a pending `read` (used by `EventSource.close()` and `AbortController.abort()`).
    pub fn shutdown_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.shutdown.clone()
    }
}

impl From<Response> for StreamingResponse {
    fn from(resp: Response) -> Self {
        Self::from_response(resp)
    }
}

impl Read for StreamingResponse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.read_body(buf)?;
        if let Some(watch) = &self.watch {
            watch.read(&buf[..n]);
        }
        Ok(n)
    }
}

impl StreamingResponse {
    fn read_body(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.body {
            StreamBody::Empty => Ok(0),
            StreamBody::Memory(c) => c.read(buf),
            StreamBody::Fixed { conn, remaining, pool_return } => {
                if *remaining == 0 {
                    if let (Some(c), Some(pr)) = (conn.take(), pool_return.take()) {
                        pr.finish(c);
                    }
                    return Ok(0);
                }
                let Some(c) = conn.as_mut() else {
                    return Ok(0);
                };
                let want = buf.len().min(*remaining);
                match c.reader.read(&mut buf[..want]) {
                    Ok(0) => {
                        // Premature EOF: do not return to pool.
                        *remaining = 0;
                        conn.take();
                        pool_return.take();
                        Ok(0)
                    }
                    Ok(n) => {
                        *remaining -= n;
                        if *remaining == 0 {
                            if let (Some(c), Some(pr)) = (conn.take(), pool_return.take()) {
                                pr.finish(c);
                            }
                        }
                        Ok(n)
                    }
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                        *remaining = 0;
                        conn.take();
                        pool_return.take();
                        Ok(0)
                    }
                    Err(e) => Err(e),
                }
            }
            StreamBody::Chunked { reader, socket, pool_return } => {
                let Some(r) = reader.as_mut() else {
                    return Ok(0);
                };
                match r.read(buf) {
                    Ok(0) => {
                        if let (Some(r), Some(pr)) = (reader.take(), pool_return.take()) {
                            if r.is_done() {
                                let conn = pool::Conn::from_reader(r.into_inner(), *socket);
                                pr.finish(conn);
                            }
                        }
                        Ok(0)
                    }
                    Ok(n) => {
                        if r.is_done() {
                            if let (Some(r), Some(pr)) = (reader.take(), pool_return.take()) {
                                let conn = pool::Conn::from_reader(r.into_inner(), *socket);
                                pr.finish(conn);
                            }
                        }
                        Ok(n)
                    }
                    Err(e) => Err(e),
                }
            }
            StreamBody::UntilClose { reader, .. } => match reader.read(buf) {
                Ok(n) => Ok(n),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                Err(e) => Err(e),
            },
            StreamBody::External(r) => r.read(buf),
            StreamBody::Error(msg) => Err(io::Error::new(io::ErrorKind::InvalidData, msg.clone())),
        }
    }
}

/// How a request uses the HTTP cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheMode {
    /// Serve fresh responses from the cache, revalidate stale ones.
    #[default]
    Default,
    /// Always ask the server, with a conditional request when possible
    /// (a normal reload).
    Revalidate,
    /// Ignore what is stored and send `Cache-Control: no-cache`; the answer
    /// replaces the stored response (a forced reload).
    Reload,
    /// Neither read from nor write to the cache.
    NoStore,
}

/// What to do with a 3xx response that has a `Location`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RedirectMode {
    #[default]
    Follow,
    /// Return the redirect response itself.
    Manual,
    /// Fail with a [`NetError::Protocol`].
    Error,
}

/// How urgent a request is: the Fetch Standard's `priority`, sent as the
/// RFC 9218 `Priority` field. When a host is at its connection cap, waiting
/// requests are served most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Priority {
    /// Documents, render-blocking style sheets and scripts.
    High,
    #[default]
    Normal,
    /// Images, prefetches and other things nobody waits for.
    Low,
}

impl Priority {
    /// The `Priority` field value (RFC 9218 urgency); none for the default.
    fn header(self) -> Option<&'static str> {
        match self {
            Priority::High => Some("u=1"),
            Priority::Normal => None,
            Priority::Low => Some("u=5"),
        }
    }
}

/// What a subresource request is for (the Fetch Standard's destination,
/// coarsely). The client itself does nothing with it; a gate may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Destination {
    #[default]
    Unknown,
    /// An iframe's document.
    Frame,
    Script,
    Style,
    Image,
    Font,
    Media,
    /// `fetch` and `XMLHttpRequest`.
    Fetch,
}

/// Decides whether a subresource request is made: `false` refuses it, and
/// the request fails with [`NetError::Blocked`] without touching the
/// network. It is asked about the URL of every hop of a redirect chain.
pub type Gate = Arc<dyn Fn(&Url, &RequestOptions) -> bool + Send + Sync>;

/// Outcome returned by a [`Client`] request [`Interceptor`] (used by DevTools
/// request blocking, response mocking, and artificial latency simulation).
pub enum InterceptAction {
    /// Fail the request with [`NetError::Blocked`] without touching the network.
    Block,
    /// Answer immediately with a synthetic response without touching the network or cache.
    Mock(Response),
}

/// Optional request interceptor invoked before every HTTP(S) request.
pub type Interceptor = Arc<dyn Fn(&str, &Url, &RequestOptions) -> Option<InterceptAction> + Send + Sync>;

/// One request the client made (each hop of a redirect chain is one), as
/// an observer ([`Client::with_observer`]) sees it.
pub struct Exchange<'a> {
    pub url: &'a Url,
    pub method: &'a str,
    pub options: &'a RequestOptions,
    /// The response (a redirect too), or why there is none. A streaming
    /// response is told about when its headers arrive, with an empty body.
    pub result: Result<&'a Response, &'a NetError>,
    /// The cache answered: a fresh stored response, or one a 304 confirmed.
    pub cached: bool,
    pub elapsed: Duration,
    /// For a streaming response ([`Client::request_streaming`]): its body
    /// as it is read.
    pub stream: Option<&'a Arc<StreamWatch>>,
}

/// Told about every `http`, `https` and `file` request once it has its
/// answer, on the thread that made it: a network log.
pub type Observer = Arc<dyn Fn(&Exchange) + Send + Sync>;

thread_local! {
    /// How many requests of this thread the cache has answered.
    static CACHE_ANSWERS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The registrable domain of a host (`www.example.co.uk` → `example.co.uk`),
/// or the host itself for an IP address or a public suffix.
pub fn site(host: &str) -> String {
    cookies::site(host)
}

/// W3C Referrer Policy governing what `Referer` header is sent on requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReferrerPolicy {
    NoReferrer,
    NoReferrerWhenDowngrade,
    Origin,
    OriginWhenCrossOrigin,
    SameOrigin,
    StrictOrigin,
    #[default]
    StrictOriginWhenCrossOrigin,
    UnsafeUrl,
}

impl ReferrerPolicy {
    /// Parse a single standard W3C Referrer Policy token (case-insensitive, no legacy aliases).
    /// Used for `Referrer-Policy` HTTP headers (§8.1) and `referrerpolicy` HTML attributes.
    pub fn parse_token(token: &str) -> Option<Self> {
        match token.to_ascii_lowercase().as_str() {
            "no-referrer" => Some(Self::NoReferrer),
            "no-referrer-when-downgrade" => Some(Self::NoReferrerWhenDowngrade),
            "origin" => Some(Self::Origin),
            "origin-when-cross-origin" => Some(Self::OriginWhenCrossOrigin),
            "same-origin" => Some(Self::SameOrigin),
            "strict-origin" => Some(Self::StrictOrigin),
            "strict-origin-when-cross-origin" => Some(Self::StrictOriginWhenCrossOrigin),
            "unsafe-url" => Some(Self::UnsafeUrl),
            _ => None,
        }
    }

    /// Parse a `<meta name="referrer" content="...">` value per HTML §4.2.5.1.
    /// Does not split on commas; supports legacy aliases (`never`, `default`,
    /// `always`, `origin-when-crossorigin`).
    pub fn parse_meta(raw: &str) -> Option<Self> {
        let trimmed = raw.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '));
        if let Some(p) = Self::parse_token(trimmed) {
            return Some(p);
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "never" => Some(Self::NoReferrer),
            "default" => Some(Self::NoReferrerWhenDowngrade),
            "origin-when-crossorigin" => Some(Self::OriginWhenCrossOrigin),
            "always" => Some(Self::UnsafeUrl),
            _ => None,
        }
    }

    /// Parse a `Referrer-Policy` header value (comma-separated fallback list).
    /// Per W3C Referrer Policy §8.1, comma-separated tokens are scanned
    /// left-to-right and the last recognized standard token wins.
    pub fn parse(raw: &str) -> Option<Self> {
        let mut chosen = None;
        for token in raw.split(',') {
            let trimmed = token.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '));
            if let Some(p) = Self::parse_token(trimmed) {
                chosen = Some(p);
            }
        }
        chosen
    }

    /// Parse all `Referrer-Policy` headers on a response per W3C Referrer Policy §8.1
    /// (last recognized standard token across all headers wins; unknown/invalid tokens are ignored).
    pub fn from_headers(headers: &Headers) -> Option<Self> {
        let mut chosen = None;
        for h in headers.get_all("referrer-policy") {
            if let Some(p) = Self::parse(h) {
                chosen = Some(p);
            }
        }
        chosen
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoReferrer => "no-referrer",
            Self::NoReferrerWhenDowngrade => "no-referrer-when-downgrade",
            Self::Origin => "origin",
            Self::OriginWhenCrossOrigin => "origin-when-cross-origin",
            Self::SameOrigin => "same-origin",
            Self::StrictOrigin => "strict-origin",
            Self::StrictOriginWhenCrossOrigin => "strict-origin-when-cross-origin",
            Self::UnsafeUrl => "unsafe-url",
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::NoReferrer => 0,
            Self::NoReferrerWhenDowngrade => 1,
            Self::Origin => 2,
            Self::OriginWhenCrossOrigin => 3,
            Self::SameOrigin => 4,
            Self::StrictOrigin => 5,
            Self::StrictOriginWhenCrossOrigin => 6,
            Self::UnsafeUrl => 7,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::NoReferrer,
            1 => Self::NoReferrerWhenDowngrade,
            2 => Self::Origin,
            3 => Self::OriginWhenCrossOrigin,
            4 => Self::SameOrigin,
            5 => Self::StrictOrigin,
            7 => Self::UnsafeUrl,
            _ => Self::StrictOriginWhenCrossOrigin,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RequestOptions {
    pub cache: CacheMode,
    pub redirect: RedirectMode,
    /// The document the request comes from; used for the `Referer` header
    /// according to [`Self::referrer_policy`].
    pub referrer: Option<Url>,
    /// W3C Referrer Policy applied to [`Self::referrer`].
    pub referrer_policy: ReferrerPolicy,
    /// Send and store cookies. On by default.
    pub credentials: bool,
    /// Give up on connecting or waiting for data after this long, instead
    /// of the client's own timeout.
    pub timeout: Option<Duration>,
    pub priority: Priority,
    /// The page that makes the request, for `SameSite` cookies: a page of
    /// another site gets only the cookies that allow it. `None`: the user.
    pub initiator: Option<Url>,
    /// A top-level navigation rather than a subresource.
    pub navigation: bool,
    pub destination: Destination,
}

impl Default for RequestOptions {
    fn default() -> Self {
        RequestOptions {
            cache: CacheMode::Default,
            redirect: RedirectMode::Follow,
            referrer: None,
            referrer_policy: ReferrerPolicy::StrictOriginWhenCrossOrigin,
            credentials: true,
            timeout: None,
            priority: Priority::Normal,
            initiator: None,
            navigation: true,
            destination: Destination::Unknown,
        }
    }
}

impl RequestOptions {
    /// Options for a forced reload: bypass the cache.
    pub fn reload() -> Self {
        RequestOptions { cache: CacheMode::Reload, ..Self::default() }
    }

    pub fn with_cache(mut self, cache: CacheMode) -> Self {
        self.cache = cache;
        self
    }

    pub fn with_redirect(mut self, redirect: RedirectMode) -> Self {
        self.redirect = redirect;
        self
    }

    /// A subresource of the document at `referrer`: the `Referer` header,
    /// and the site its cookies are judged against.
    pub fn with_referrer(mut self, referrer: &Url) -> Self {
        self.referrer = Some(referrer.clone());
        self.initiator = Some(referrer.clone());
        self.navigation = false;
        self
    }

    /// A navigation the page at `initiator` started (a link or a form).
    pub fn navigation_from(mut self, initiator: Option<&Url>) -> Self {
        self.initiator = initiator.cloned();
        self.navigation = true;
        self
    }

    /// How this request relates to the schemeful site of `url`, for its cookies
    /// (RFC 6265bis Schemeful Same-Site + CHIPS `Partitioned`).
    fn cookie_context(&self, url: &Url, method: &str) -> cookies::Context {
        let same_site = match &self.initiator {
            None => true,
            Some(from) if from.scheme() == "file" || from.scheme() == "about" => true,
            Some(from) => {
                let a = cookies::schemeful_site(from);
                let b = cookies::schemeful_site(url);
                a.is_some() && a == b
            }
        };
        let partition_site = match &self.initiator {
            Some(from) if !self.navigation => cookies::schemeful_site_string(from),
            _ => cookies::schemeful_site_string(url),
        };
        cookies::Context {
            same_site,
            navigation: self.navigation,
            safe_method: matches!(method, "GET" | "HEAD"),
            partition_site,
        }
    }

    pub fn with_priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_destination(mut self, destination: Destination) -> Self {
        self.destination = destination;
        self
    }
}

/// A request for [`Client::request`].
#[derive(Debug, Clone)]
pub struct Request {
    /// `GET`, `POST`, `HEAD`, `PUT`, `DELETE`, ... (any token; case is normalised
    /// for the standard methods).
    pub method: String,
    pub url: Url,
    /// Extra header fields. They override the client's defaults of the same
    /// name; `Host`, `Content-Length`, `Connection` and other framing fields
    /// are managed by the client and ignored here.
    pub headers: Headers,
    pub body: Option<Vec<u8>>,
    pub options: RequestOptions,
}

impl Request {
    pub fn new(method: &str, url: &Url) -> Self {
        Request { method: method.to_string(), url: url.clone(), headers: Headers::new(), body: None, options: RequestOptions::default() }
    }

    pub fn get(url: &Url) -> Self {
        Self::new("GET", url)
    }

    pub fn head(url: &Url) -> Self {
        Self::new("HEAD", url)
    }

    /// A POST with a body of the given media type, e.g.
    /// `application/x-www-form-urlencoded`.
    pub fn post(url: &Url, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self::new("POST", url).with_header("Content-Type", content_type).with_body(body)
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push(name, value);
        self
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn with_options(mut self, options: RequestOptions) -> Self {
        self.options = options;
        self
    }
}

/// Backend that proxies all network and cookie operations to another process
/// (e.g. a privileged browser network broker over IPC) so a sandboxed renderer
/// never opens sockets or touches disk.
pub trait NetworkBroker: Send + Sync {
    fn request(&self, request: &Request) -> Result<Response, NetError>;
    fn request_streaming(&self, request: &Request) -> Result<StreamingResponse, NetError>;
    fn cookies_for(&self, url: &Url) -> String;
    fn set_cookie(&self, url: &Url, cookie: &str);
    /// Open a WebSocket in the broker's process (see [`Client::websocket`]).
    fn websocket(&self, _url: &Url, _protocols: &[String], _origin: &str) -> Result<WebSocket, NetError> {
        Err(NetError::Protocol("this network broker does not carry WebSockets".into()))
    }
}

/// Seal `plain` with the profile's key and replace `path` with it.
fn write_sealed(path: &std::path::Path, plain: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(data) = vault::seal_for_file(path, plain) else {
        return;
    };
    let tmp = path.with_extension("tmp");
    #[cfg(unix)]
    let wrote = {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(data.as_bytes()))
            .is_ok()
    };
    #[cfg(not(unix))]
    let wrote = std::fs::write(&tmp, data).is_ok();
    if wrote {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// The default size of the in-memory HTTP cache.
pub const DEFAULT_CACHE_SIZE: usize = 32 * 1024 * 1024;

pub struct Client {
    tls: Option<Arc<dyn TlsConnector>>,
    broker: Option<Arc<dyn NetworkBroker>>,
    pub user_agent: String,
    pub max_redirects: u32,
    pub timeout: Duration,
    /// The `Accept-Language` header; nothing is sent if empty.
    pub accept_language: String,
    /// Send `Sec-GPC: 1` (Global Privacy Control) on HTTP requests. On by default.
    send_gpc: AtomicBool,
    /// At most this many connections per (scheme, host, port) at a time.
    pub max_connections_per_host: usize,
    /// Idle keep-alive connections are closed after this long.
    pub idle_timeout: Duration,
    /// Offer HTTP/2 with ALPN on https connections. On by default.
    pub http2: bool,
    /// Upgrade https connections to HTTP/3 (QUIC) via `Alt-Svc`. On by default (disable with `SLOP_H3=0`).
    pub http3: bool,
    /// At most this many HTTP/2 connections per origin. Requests share them
    /// (each connection carries up to the server's limit of streams); more
    /// than one only spreads a busy origin over a few TCP flows. 3 by default.
    pub h2_connections_per_origin: usize,
    pool: Arc<pool::Pool>,
    /// The shared HTTP/2 connections of each origin.
    h2: H2Origins,
    /// HTTP/3 `Alt-Svc` cache and QUIC connection pool.
    #[cfg(feature = "rustls")]
    h3: h3::H3Pool,
    #[cfg(feature = "rustls")]
    alt_svc_path: Option<std::path::PathBuf>,
    cookies: Mutex<cookies::CookieJar>,
    cookie_path: Option<std::path::PathBuf>,
    cookie_write_lock: Mutex<()>,
    /// The Known HSTS Hosts (RFC 6797), and the file they are kept in.
    hsts: Mutex<hsts::Store>,
    hsts_path: Option<std::path::PathBuf>,
    /// W3C Device Bound Session Credentials (DBSC) store and vault path.
    dbsc: Mutex<dbsc::DbscSessionStore>,
    dbsc_path: Option<std::path::PathBuf>,
    cache: Arc<Mutex<cache::Cache>>,
    /// Cache keys currently being revalidated in the background (RFC 5861 SWR).
    swr_in_flight: Arc<Mutex<HashSet<String>>>,
    counters: Counters,
    /// Responses fetched ahead of need, by URL (see [`Client::preload`]).
    preloads: Mutex<HashMap<String, Arc<Preload>>>,
    /// Recently preconnected origins, to debounce hover-preconnects.
    preconnects: Mutex<HashMap<(String, String, u16), Instant>>,
    gate: Option<Gate>,
    interceptor: Option<Interceptor>,
    observer: Option<Observer>,
}

/// A GET started by [`Client::preload`], and its outcome once it has one.
struct Preload {
    /// The request it can answer: one with the same redirect mode and
    /// credentials (the rest of the options only order or label it).
    redirect: RedirectMode,
    credentials: bool,
    started: Instant,
    /// `None` while in flight; then the response, if there was one.
    outcome: Mutex<Option<Option<Response>>>,
    finished: Condvar,
}

/// How long a preloaded response waits to be asked for before it is dropped.
const PRELOAD_LIFETIME: Duration = Duration::from_secs(60);

/// What a client has done so far: HTTP requests (not `data:` or `file:`),
/// how many of them the cache answered (fresh, or confirmed with a 304),
/// bytes received over the network, and requests that failed (no answer,
/// or a status of 400 or more). Take two and subtract for a span of time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub requests: u64,
    pub cached: u64,
    pub bytes: u64,
    pub failed: u64,
    /// Requests the gate refused; they are in none of the other counts.
    pub blocked: u64,
}

impl std::ops::Sub for Stats {
    type Output = Stats;
    fn sub(self, o: Stats) -> Stats {
        Stats {
            requests: self.requests.saturating_sub(o.requests),
            cached: self.cached.saturating_sub(o.cached),
            bytes: self.bytes.saturating_sub(o.bytes),
            failed: self.failed.saturating_sub(o.failed),
            blocked: self.blocked.saturating_sub(o.blocked),
        }
    }
}

#[derive(Default)]
struct Counters {
    requests: std::sync::atomic::AtomicU64,
    cached: std::sync::atomic::AtomicU64,
    bytes: std::sync::atomic::AtomicU64,
    failed: std::sync::atomic::AtomicU64,
    blocked: std::sync::atomic::AtomicU64,
}

impl Counters {
    fn add(counter: &std::sync::atomic::AtomicU64, n: u64) {
        counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

const DEFAULT_ACCEPT: &str = "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.8";

/// The Fetch Standard's `Accept` value for the "image" destination
/// (section 4.1 "fetch", step 12).
const IMAGE_ACCEPT: &str = "image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5";

/// Request header fields the client writes itself.
const MANAGED_HEADERS: [&str; 9] =
    ["host", "content-length", "connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade", "expect"];

/// Request header fields that make a request conditional; with one of them
/// given by the caller the cache stays out of the way.
const CONDITIONAL_HEADERS: [&str; 5] =
    ["if-none-match", "if-modified-since", "if-match", "if-unmodified-since", "if-range"];

impl Client {
    /// A client with the default TLS backend (if the `rustls` feature is on).
    pub fn new() -> Self {
        Client {
            tls: default_tls(),
            broker: None,
            user_agent: default_user_agent(),
            max_redirects: 20,
            timeout: Duration::from_secs(30),
            accept_language: "sv-SE,sv;q=0.9,en;q=0.8".into(),
            send_gpc: AtomicBool::new(true),
            max_connections_per_host: 6,
            idle_timeout: Duration::from_secs(30),
            http2: true,
            #[cfg(feature = "rustls")]
            http3: h3::env_h3_enabled(),
            #[cfg(not(feature = "rustls"))]
            http3: false,
            h2_connections_per_origin: 3,
            pool: Arc::new(pool::Pool::default()),
            h2: H2Origins::default(),
            #[cfg(feature = "rustls")]
            h3: h3::H3Pool::default(),
            #[cfg(feature = "rustls")]
            alt_svc_path: None,
            cookies: Mutex::new(cookies::CookieJar::default()),
            cookie_path: None,
            cookie_write_lock: Mutex::new(()),
            hsts: Mutex::default(),
            hsts_path: None,
            dbsc: Mutex::default(),
            dbsc_path: None,
            counters: Counters::default(),
            cache: Arc::new(Mutex::new(cache::Cache::new(DEFAULT_CACHE_SIZE))),
            swr_in_flight: Arc::new(Mutex::new(HashSet::new())),
            preloads: Mutex::default(),
            preconnects: Mutex::default(),
            gate: None,
            interceptor: None,
            observer: None,
        }
    }

    /// Use a different TLS implementation, e.g. your own.
    pub fn with_tls(mut self, tls: Arc<dyn TlsConnector>) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Enable or disable sending `Sec-GPC: 1` (Global Privacy Control).
    pub fn set_send_gpc(&self, on: bool) {
        self.send_gpc.store(on, Ordering::Relaxed);
    }

    /// Whether `Sec-GPC: 1` is sent on outgoing HTTP requests.
    pub fn send_gpc(&self) -> bool {
        self.send_gpc.load(Ordering::Relaxed)
    }

    /// Ask `gate` before every subresource request (one whose options say
    /// it is not a navigation). Navigations are never refused.
    pub fn with_gate(mut self, gate: Gate) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Tell `observer` about every request made (see [`Exchange`]).
    pub fn with_observer(mut self, observer: Observer) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Install a request interceptor (block or mock matching HTTP(S) requests).
    pub fn with_interceptor(mut self, interceptor: Interceptor) -> Self {
        self.interceptor = Some(interceptor);
        self
    }

    /// Persist non-session cookies to `path` (encrypted at rest with
    /// ChaCha20-Poly1305; transparently migrates legacy plaintext TSV files).
    pub fn with_cookie_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Some(data) = vault::open_for_file(&path, &raw)
        {
            self.jar().load_tsv(&data, date::now());
        }
        self.cookie_path = Some(path);
        self
    }

    /// Keep the Known HSTS Hosts in `path` (sealed like the cookies), and
    /// load those already there.
    pub fn with_hsts_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Some(data) = vault::open_for_file(&path, &raw)
        {
            self.hsts_store().load_tsv(&data, date::now());
        }
        self.hsts_path = Some(path);
        self
    }

    /// Persist learned HTTP/3 `Alt-Svc` entries in `path` (sealed like HSTS) so
    /// subsequent launches connect directly over QUIC without an initial HTTP/2 hop.
    #[allow(unused_mut)]
    pub fn with_alt_svc_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        #[cfg(feature = "rustls")]
        {
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Some(data) = vault::open_for_file(&path, &raw)
            {
                self.h3.load_tsv(&data, date::now());
            }
            self.alt_svc_path = Some(path);
        }
        #[cfg(not(feature = "rustls"))]
        let _ = path;
        self
    }

    #[cfg(feature = "rustls")]
    fn persist_alt_svc(&self, now: i64) {
        let Some(path) = &self.alt_svc_path else { return };
        let plain = self.h3.to_tsv(now);
        let _guard = self.cookie_write_lock.lock().unwrap_or_else(|e| e.into_inner());
        write_sealed(path, &plain);
    }

    /// Back the HTTP cache with persistent on-disk storage in `dir` up to `max_bytes`
    /// (disabled when `SLOP_DISK_CACHE=0`). Entries are loaded lazily on RAM misses and
    /// written asynchronously so network threads never block on disk I/O.
    pub fn with_disk_cache(self, dir: impl Into<std::path::PathBuf>, max_bytes: usize) -> Self {
        if disk_cache::env_disk_cache_enabled() {
            if let Ok(dc) = disk_cache::DiskCache::open(dir.into(), max_bytes) {
                self.http_cache().set_disk(dc);
            }
        }
        self
    }
    /// Keep DBSC session metadata in `path` (sealed with `SLOPV1`; private keys
    /// never leave the hardware TPM), and load any sessions already stored there.
    pub fn with_dbsc_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        let _ = self.dbsc_store().load_from_file(&path);
        self.dbsc_path = Some(path);
        self
    }

    fn dbsc_store(&self) -> MutexGuard<'_, dbsc::DbscSessionStore> {
        self.dbsc.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn persist_dbsc(&self) {
        let Some(path) = &self.dbsc_path else { return };
        let plain = self.dbsc_store().to_tsv();
        let _guard = self.cookie_write_lock.lock().unwrap_or_else(|e| e.into_inner());
        write_sealed(path, &plain);
    }

    /// Inspect `Sec-Session-Registration` and `Sec-Session-Challenge` headers on
    /// potentially trustworthy responses and update the DBSC store.
    pub fn note_dbsc_headers(&self, url: &Url, headers: &Headers) {
        if !mixed::potentially_trustworthy(url) {
            return;
        }
        let mut store = self.dbsc_store();
        for reg in headers.get_all("sec-session-registration") {
            store.note_registration(url, reg);
        }
        for chal in headers.get_all("sec-session-challenge") {
            store.note_challenge(url, chal);
        }
    }

    /// Return any registered DBSC sessions whose scope matches `url` and whose
    /// bound short-lived cookies are currently missing or expired.
    pub fn dbsc_sessions_needing_refresh(&self, url: &Url) -> Vec<dbsc::DbscSession> {
        let cookie_header = self
            .jar()
            .header_in(url, true, date::now(), &cookies::Context::same_site_for(url));
        self.dbsc_store().sessions_needing_refresh(url, &cookie_header)
    }

    /// Forget every Known HSTS Host.
    pub fn clear_hsts(&self) {
        self.hsts_store().clear();
        self.persist_hsts();
    }

    /// Whether `host` is a Known HSTS Host now (RFC 6797 §8.2).
    pub fn is_hsts_host(&self, host: &str) -> bool {
        self.hsts_store().is_known(host, date::now())
    }

    /// Note a `Strict-Transport-Security` field: only the first one, and
    /// only from a response that came over https (§8.1). The client cannot
    /// go past a certificate error, so an https response had none.
    fn note_hsts(&self, url: &Url, headers: &Headers) {
        if url.scheme() != "https" {
            return;
        }
        let Some(policy) = headers.get("strict-transport-security").and_then(hsts::parse) else { return };
        let changed = self.hsts_store().note(url.host().unwrap_or(""), policy, date::now());
        if changed {
            self.persist_hsts();
        }
    }

    fn hsts_store(&self) -> MutexGuard<'_, hsts::Store> {
        self.hsts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn persist_hsts(&self) {
        let Some(path) = &self.hsts_path else { return };
        let plain = self.hsts_store().to_tsv(date::now());
        let _guard = self.cookie_write_lock.lock().unwrap_or_else(|e| e.into_inner());
        write_sealed(path, &plain);
    }

    /// What a request to `url` becomes before it is made: an http URL of a
    /// Known HSTS Host is made https (RFC 6797 §8.3), and mixed content is
    /// upgraded or refused (Mixed Content §4.1, §4.4).
    fn secure_url(&self, url: Url, options: &RequestOptions) -> Result<Url, NetError> {
        let url = match url.host() {
            Some(host) if matches!(url.scheme(), "http" | "ws") && self.is_hsts_host(host) => hsts::upgrade(&url).unwrap_or(url),
            _ => url,
        };
        match mixed::check(&url, options) {
            mixed::Verdict::Allow => Ok(url),
            mixed::Verdict::Upgrade(upgraded) => Ok(upgraded),
            mixed::Verdict::Block => Err(NetError::MixedContent(url.to_string())),
        }
    }

    pub fn without_tls(mut self) -> Self {
        self.tls = None;
        self
    }

    /// Create a brokered client that delegates every network request and cookie
    /// access to `broker` instead of opening sockets or touching disk directly.
    pub fn with_broker(broker: Arc<dyn NetworkBroker>) -> Self {
        let mut c = Self::new().without_tls();
        c.broker = Some(broker);
        c
    }

    /// GET a URL, following redirects.
    pub fn get(&self, url: &Url) -> Result<Response, NetError> {
        self.get_with(url, &RequestOptions::default())
    }

    /// GET a URL with options, e.g. `RequestOptions::reload()` to bypass the cache.
    pub fn get_with(&self, url: &Url, options: &RequestOptions) -> Result<Response, NetError> {
        if let Some(response) = self.take_preload(url, options) {
            return Ok(response);
        }
        self.run("GET", url, &Headers::new(), None, options)
    }

    /// Send any request. Redirects are followed according to
    /// `request.options.redirect`: 301 and 302 turn a POST into a GET, 303
    /// turns everything but HEAD into a GET, 307 and 308 repeat the request
    /// with its method and body.
    pub fn request(&self, request: &Request) -> Result<Response, NetError> {
        self.run(&request.method, &request.url, &request.headers, request.body.as_deref(), &request.options)
    }

    /// Start a GET of `url` on a thread of its own, for a later [`get_with`]
    /// of the same URL (with the same redirect mode and credentials) to
    /// take instead of asking the network again: what a browser's preload
    /// scanner does with the scripts, style sheets and fonts a page names,
    /// so that they come in parallel rather than stage after stage. A
    /// request made while the preload is still in flight waits for it. Each
    /// preload answers one request; one nobody asks for within
    /// [`PRELOAD_LIFETIME`] is forgotten.
    ///
    /// [`get_with`]: Client::get_with
    pub fn preload(self: &Arc<Self>, url: &Url, options: &RequestOptions) {
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        let url = url.without_fragment();
        let preload = Arc::new(Preload {
            redirect: options.redirect,
            credentials: options.credentials,
            started: Instant::now(),
            outcome: Mutex::new(None),
            finished: Condvar::new(),
        });
        {
            let mut preloads = self.preloads.lock().unwrap_or_else(|e| e.into_inner());
            preloads.retain(|_, p| p.started.elapsed() < PRELOAD_LIFETIME);
            let key = cache_key(&url, options);
            if preloads.contains_key(&key) {
                return;
            }
            preloads.insert(key, preload.clone());
        }
        let (client, options) = (self.clone(), options.clone());
        std::thread::spawn(move || {
            let response = client.run("GET", &url, &Headers::new(), None, &options).ok();
            *preload.outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(response);
            preload.finished.notify_all();
        });
    }

    /// Warm up the TCP + TLS (and HTTP/2) connection to `url`'s origin in the
    /// background without sending an HTTP request (e.g. when hovering a link).
    /// Debounced per origin so repeated hovers do not spam sockets.
    pub fn preconnect(self: &Arc<Self>, url: &Url) {
        if self.broker.is_some() || !matches!(url.scheme(), "http" | "https") {
            return;
        }
        let Some(host) = url.host().filter(|h| !h.is_empty()) else {
            return;
        };
        let port = url.port().unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
        let key = (url.scheme().to_string(), host.to_ascii_lowercase(), port);
        if url.scheme() == "https" && self.http2 && self.h2.has_live(&key) {
            return;
        }
        {
            let mut recent = self.preconnects.lock().unwrap_or_else(|e| e.into_inner());
            recent.retain(|_, t| t.elapsed() < Duration::from_secs(15));
            if recent.contains_key(&key) {
                return;
            }
            recent.insert(key.clone(), Instant::now());
        }
        let client = self.clone();
        let url = url.clone();
        let connect_host = host.trim_start_matches('[').trim_end_matches(']').to_string();
        #[cfg(feature = "rustls")]
        if url.scheme() == "https" && self.http3 && self.tls.is_some() && self.h3.preconnect(&connect_host, port) {
            return;
        }
        std::thread::spawn(move || {
            let mut lease = client.pool.acquire(&key, client.max_connections_per_host, client.idle_timeout, Duration::from_secs(5), 2);
            if let Some(conn) = lease.take_idle() {
                lease.release(conn, client.max_connections_per_host);
                return;
            }
            let mut trace = Trace::start(&url);
            match client.open(url.scheme(), &connect_host, port, Duration::from_secs(5), &mut trace) {
                Ok(Opened::H1(conn)) => lease.release(conn, client.max_connections_per_host),
                Ok(Opened::H2(conn)) => {
                    drop(lease);
                    client.h2.opened(&key, Some(&Arc::new(conn)), client.h2_connections_per_origin);
                }
                Err(_) => {}
            }
        });
    }

    /// The preloaded response for this request, waiting for it if it is
    /// still on its way. `None` if there is none (or it failed): then the
    /// caller fetches as usual.
    fn take_preload(&self, url: &Url, options: &RequestOptions) -> Option<Response> {
        let preload = {
            let mut preloads = self.preloads.lock().unwrap_or_else(|e| e.into_inner());
            let key = cache_key(&url.without_fragment(), options);
            let p = preloads.get(&key)?;
            if p.redirect != options.redirect || p.credentials != options.credentials || p.started.elapsed() >= PRELOAD_LIFETIME {
                return None;
            }
            preloads.remove(&key)?
        };
        let mut outcome = preload.outcome.lock().unwrap_or_else(|e| e.into_inner());
        while outcome.is_none() {
            outcome = preload.finished.wait(outcome).unwrap_or_else(|e| e.into_inner());
        }
        outcome.take().flatten()
    }

    /// The cookies a script on `url` may see, as `document.cookie` returns
    /// them: `name=value` pairs joined by `"; "`, without `HttpOnly` cookies.
    pub fn cookies_for(&self, url: &Url) -> String {
        if let Some(broker) = &self.broker {
            return broker.cookies_for(url);
        }
        self.jar().header_for(url, false, date::now())
    }

    /// Set a cookie as an assignment to `document.cookie` on `url` does.
    /// `cookie` is a `Set-Cookie` value; `HttpOnly` cookies cannot be set or
    /// replaced this way.
    pub fn set_cookie(&self, url: &Url, cookie: &str) {
        if let Some(broker) = &self.broker {
            broker.set_cookie(url, cookie);
            return;
        }
        let now = date::now();
        let changed = self.jar().set(url, cookie, false, now);
        if changed {
            self.persist_cookies(now);
        }
    }

    pub fn clear_cookies(&self) {
        self.jar().clear();
        self.persist_cookies(date::now());
        self.dbsc_store().clear();
        self.persist_dbsc();
    }

    fn persist_cookies(&self, now: i64) {
        let Some(path) = &self.cookie_path else { return };
        let _guard = self.cookie_write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let plain = self.jar().to_tsv(now);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        write_sealed(path, &plain);
    }

    /// The client's counters so far.
    pub fn stats(&self) -> Stats {
        let get = |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
        let c = &self.counters;
        Stats { requests: get(&c.requests), cached: get(&c.cached), bytes: get(&c.bytes), failed: get(&c.failed), blocked: get(&c.blocked) }
    }

    pub fn clear_cache(&self) {
        self.http_cache().clear();
    }

    /// Change the cache's size budget in bytes; 0 turns caching off.
    pub fn set_cache_size(&self, bytes: usize) {
        self.http_cache().set_max_size(bytes);
    }

    /// Close the idle keep-alive connections. HTTP/2 connections close once
    /// the requests still running on them are done.
    pub fn close_idle_connections(&self) {
        self.pool.clear();
        self.h2.clear();
        #[cfg(feature = "rustls")]
        self.h3.clear();
    }

    /// How many shared HTTP/2 connections are open.
    #[cfg(test)]
    pub(crate) fn h2_count(&self) -> usize {
        self.h2.count()
    }

    /// Send a request and return as soon as the response headers arrive,
    /// exposing the body incrementally via [`std::io::Read`].
    ///
    /// Designed for Server-Sent Events (`EventSource`), streaming `fetch`
    /// (`Response.body`), and large downloads.
    pub fn request_streaming(&self, request: &Request) -> Result<StreamingResponse, NetError> {
        if let Some(broker) = &self.broker {
            if request.url.scheme() == "data" {
                let (ct, data) = data_url::decode(&request.url)?;
                let mut h = Headers::new();
                h.push("Content-Type", &ct);
                h.push("Content-Length", data.len().to_string());
                let resp = Response { url: request.url.clone(), status: 200, reason: "OK".into(), headers: h, body: data };
                return Ok(StreamingResponse::from_response(resp));
            }
            return broker.request_streaming(request);
        }
        let started = Instant::now();
        match self.stream_direct(request) {
            Ok(mut response) => {
                self.observe_stream(&request.method, &request.options, &mut response, started.elapsed());
                Ok(response)
            }
            Err(error) => {
                self.observe(&request.url, &request.method, &request.options, Err(&error), false, started.elapsed());
                Err(error)
            }
        }
    }

    fn stream_direct(&self, request: &Request) -> Result<StreamingResponse, NetError> {
        let mut method = normalize_method(&request.method)?;
        let mut url = request.url.without_fragment();
        let mut headers = request.headers.clone();
        let mut body = request.body.as_deref();
        let options = &request.options;

        for _ in 0..=self.max_redirects {
            url = self.secure_url(url, options)?;
            if !options.navigation
                && matches!(url.scheme(), "http" | "https")
                && self.gate.as_ref().is_some_and(|allow| !allow(&url, options))
            {
                Counters::add(&self.counters.blocked, 1);
                return Err(NetError::Blocked);
            }
            if matches!(url.scheme(), "http" | "https")
                && let Some(act) = self.interceptor.as_ref().and_then(|f| f(&method, &url, options))
            {
                match act {
                    InterceptAction::Block => {
                        Counters::add(&self.counters.blocked, 1);
                        return Err(NetError::Blocked);
                    }
                    InterceptAction::Mock(resp) => {
                        Counters::add(&self.counters.requests, 1);
                        return Ok(StreamingResponse::from_response(resp));
                    }
                }
            }
            if !matches!(url.scheme(), "http" | "https") {
                let resp = self.fetch_once(&url, &method, &headers, body, options)?;
                return Ok(StreamingResponse::from_response(resp));
            }
            Counters::add(&self.counters.requests, 1);
            let mut req_headers = self.request_headers(&url, &method, &headers, body, options)?;
            let key = cache_key(&url, options);
            let req_range = headers.get("range").and_then(cache::ByteRange::parse);
            let has_range_header = headers.contains("range");
            let use_cache = method == "GET"
                && options.cache != CacheMode::NoStore
                && !CONDITIONAL_HEADERS.iter().any(|name| headers.contains(name));
            let selecting = req_headers.clone();
            let req_cc = cache::CacheControl::parse(&selecting);
            let mut validating = None;
            let mut stale_fallback = None;
            let mut completing = None;
            if options.cache == CacheMode::NoStore || options.cache == CacheMode::Reload {
                if !headers.contains("cache-control") {
                    req_headers.set("Cache-Control", "no-cache");
                }
                if !headers.contains("pragma") {
                    req_headers.set("Pragma", "no-cache");
                }
            } else if use_cache {
                let mode = options.cache;
                let now = date::now();
                let stored = self.http_cache().lookup(&key, &selecting);
                if let Some(entry) = stored {
                    if mode == CacheMode::Default && entry.can_serve(now, &selecting) {
                        if has_range_header {
                            if let Some(partial) = req_range.and_then(|r| entry.serve_range(&url, r)) {
                                if entry.needs_swr_revalidation(now, &selecting) {
                                    self.spawn_swr_revalidation(&url, &key, &selecting, entry.clone(), options);
                                }
                                Counters::add(&self.counters.cached, 1);
                                CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                                return Ok(StreamingResponse::from_response(partial));
                            }
                        } else if entry.status == 206 {
                            if let Some(offset) = entry.completion_offset() {
                                req_headers.set("Range", format!("bytes={offset}-"));
                                completing = Some(entry);
                            }
                        } else {
                            if entry.needs_swr_revalidation(now, &selecting) {
                                self.spawn_swr_revalidation(&url, &key, &selecting, entry.clone(), options);
                            }
                            Counters::add(&self.counters.cached, 1);
                            CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                            return Ok(StreamingResponse::from_response(response_from(&url, &entry)));
                        }
                    } else if !has_range_header && !req_cc.no_store {
                        if mode == CacheMode::Default {
                            stale_fallback = Some(entry.clone());
                        }
                        let validators = entry.validators();
                        if !validators.is_empty() {
                            for (name, value) in validators {
                                req_headers.set(name, value);
                            }
                            validating = Some(entry);
                        }
                    }
                }
                if mode == CacheMode::Default && req_cc.only_if_cached {
                    return Ok(StreamingResponse::from_response(Response {
                        url: url.clone(),
                        status: 504,
                        reason: "Gateway Timeout".into(),
                        headers: Headers::new(),
                        body: Vec::new(),
                    }));
                }
                if mode == CacheMode::Revalidate && !headers.contains("cache-control") {
                    req_headers.set("Cache-Control", "max-age=0");
                }
            }
            // Request uncompressed bytes so chunks stream immediately without waiting for compression blocks.
            req_headers.set("Accept-Encoding", "identity");
            if !req_headers.contains("connection") {
                req_headers.set("Connection", "keep-alive");
            }

            let host = url.host().unwrap_or("");
            let connect_host = host.trim_start_matches('[').trim_end_matches(']');
            let port = url.port_or_default().ok_or_else(|| NetError::Protocol("no port".into()))?;
            let target = url.request_target();
            if target.bytes().any(|b| b <= b' ' || b == 0x7f) {
                return Err(NetError::Protocol("invalid character in request target".into()));
            }
            let request_time = date::now();
            enum StreamTransport {
                Http1 {
                    conn: pool::Conn,
                    lease: pool::OwnedLease,
                },
                #[cfg(feature = "rustls")]
                Http3 {
                    reader: Box<dyn Read + Send>,
                    shutdown: Arc<dyn Fn() + Send + Sync>,
                },
            }

            let timeout = options.timeout.unwrap_or(self.timeout);
            #[allow(unused_mut)]
            let mut h3_stream: Option<(http::ResponseHead, StreamTransport)> = None;
            #[cfg(feature = "rustls")]
            if url.scheme() == "https" && self.http3 && self.tls.is_some() {
                let authority = req_headers.get("host").unwrap_or(host).to_string();
                if let Some((head, h3_reader, h3_cancel)) = self.h3.try_request_streaming(
                    connect_host,
                    port,
                    &method,
                    url.scheme(),
                    &authority,
                    &target,
                    &req_headers,
                    body,
                    timeout,
                ) {
                    let shutdown: Arc<dyn Fn() + Send + Sync> = Arc::new(move || h3_cancel.cancel());
                    h3_stream = Some((
                        head,
                        StreamTransport::Http3 {
                            reader: Box::new(h3_reader),
                            shutdown,
                        },
                    ));
                }
            }

            let conn_result: Result<(StreamTransport, http::ResponseHead), NetError> = if let Some((head, tr)) = h3_stream {
                Ok((tr, head))
            } else {
                (|| -> Result<(StreamTransport, http::ResponseHead), NetError> {
                    let pool_key: pool::Key = (url.scheme().to_string(), connect_host.to_ascii_lowercase(), port);
                    let mut lease = self.pool.acquire_owned(
                        &pool_key,
                        self.max_connections_per_host,
                        self.idle_timeout,
                        timeout,
                        options.priority as usize,
                    );
                    let mut message = format!("{method} {target} HTTP/1.1\r\n").into_bytes();
                    for (name, value) in req_headers.iter() {
                        message.extend_from_slice(name.as_bytes());
                        message.extend_from_slice(b": ");
                        for c in value.chars() {
                            match u8::try_from(u32::from(c)) {
                                Ok(byte) => message.push(byte),
                                Err(_) => message.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                            }
                        }
                        message.extend_from_slice(b"\r\n");
                    }
                    message.extend_from_slice(b"\r\n");

                    let mut idle = lease.take_idle();
                    loop {
                        let (mut conn, reused) = match idle.take() {
                            Some(c) => (c, true),
                            None => {
                                let (stream, socket, _tcp) = self.raw_connection(connect_host, port, url.scheme() == "https")?;
                                (pool::Conn::new(stream, socket), false)
                            }
                        };
                        conn.set_timeout(timeout);
                        let sent = send(&mut conn, &message, body);
                        let first = sent.and_then(|()| conn.reader.fill_buf().map(|buf| !buf.is_empty()));
                        match first {
                            Ok(true) => {}
                            Ok(false) if reused => continue,
                            Err(e) if reused && !is_timeout(&e) => continue,
                            Ok(false) => return Err(NetError::Protocol("connection closed before a response arrived".into())),
                            Err(e) => return Err(e.into()),
                        }
                        let head = http::read_response_head(&mut conn.reader)?;
                        return Ok((StreamTransport::Http1 { conn, lease }, head));
                    }
                })()
            };
            let (transport, head) = match conn_result {
                Ok(v) => v,
                Err(e) => {
                    if let Some(entry) = stale_fallback {
                        if entry.can_serve_stale_on_error(date::now(), &selecting) {
                            Counters::add(&self.counters.cached, 1);
                            CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                            return Ok(StreamingResponse::from_response(response_from(&url, &entry)));
                        }
                    }
                    return Err(e);
                }
            };
            validate_response_headers(&head.headers)?;
            let response_time = date::now();
            if matches!(head.status, 500 | 502 | 503 | 504) {
                if let Some(entry) = stale_fallback {
                    if entry.can_serve_stale_on_error(response_time, &selecting) {
                        Counters::add(&self.counters.cached, 1);
                        CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                        return Ok(StreamingResponse::from_response(response_from(&url, &entry)));
                    }
                }
            }
            self.note_hsts(&url, &head.headers);
            self.note_dbsc_headers(&url, &head.headers);
            #[cfg(feature = "rustls")]
            if url.scheme() == "https" && self.http3 {
                if self.h3.note_alt_svc(
                    url.host().unwrap_or(""),
                    url.port_or_default().unwrap_or(443),
                    &head.headers,
                    response_time,
                ) {
                    self.persist_alt_svc(response_time);
                }
            }
            if options.credentials {
                let mut changed = false;
                {
                    let mut jar = self.jar();
                    let context = options.cookie_context(&url, &method);
                    for cookie in head.headers.get_all("set-cookie") {
                        let decoded = decode_set_cookie_header(cookie);
                        changed |= jar.set_in(&url, &decoded, true, response_time, &context);
                    }
                }
                if changed {
                    self.persist_cookies(response_time);
                }
            }
            if head.status == 304 {
                if let Some(mut entry) = validating {
                    Counters::add(&self.counters.cached, 1);
                    CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                    entry.update(&head.headers, request_time, response_time);
                    let response = response_from(&url, &entry);
                    self.http_cache().store(&key, entry, &selecting);
                    return Ok(StreamingResponse::from_response(response));
                }
            }
            if !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE") && (200..400).contains(&head.status) {
                self.invalidate_unsafe(&url, &head.headers, options);
            }
            if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
                if use_cache && !has_range_header {
                    if let Some(entry) = cache::Entry::new(
                        head.status,
                        &head.reason,
                        &head.headers,
                        Vec::new(),
                        &selecting,
                        request_time,
                        response_time,
                    ) {
                        self.http_cache().store(&key, entry, &selecting);
                    }
                }
                if let Some(location) = head.headers.get("location") {
                    match options.redirect {
                        RedirectMode::Follow => {
                            let next = url.join(location).map_err(NetError::BadUrl)?.without_fragment();
                            if !matches!(next.scheme(), "http" | "https") {
                                return Err(NetError::UnsupportedScheme(next.scheme().to_string()));
                            }
                            let hop_site = sec_fetch_site(options.initiator.as_ref(), &url);
                            let floor = match headers.get("sec-fetch-site") {
                                Some(prev) => combine_sec_fetch_site(prev, hop_site),
                                None => hop_site,
                            };
                            headers.set("Sec-Fetch-Site", floor);
                            let to_get = match head.status {
                                301 | 302 => method == "POST",
                                303 => method != "GET" && method != "HEAD",
                                _ => false,
                            };
                            if to_get {
                                method = "GET".into();
                                body = None;
                                for name in ["content-type", "content-encoding", "content-language", "content-location"] {
                                    headers.remove(name);
                                }
                            }
                            if !same_origin(&url, &next) {
                                headers.remove("authorization");
                            }
                            url = next;
                            continue;
                        }
                        RedirectMode::Manual => {
                            return Ok(StreamingResponse {
                                url,
                                status: head.status,
                                reason: head.reason,
                                headers: head.headers,
                                body: StreamBody::Empty,
                                shutdown: None,
                                watch: None,
                            });
                        }
                        RedirectMode::Error => {
                            return Err(NetError::Protocol(format!("unexpected redirect to {location}")));
                        }
                    }
                }
            }
            let content_len = if method == "HEAD" || head.status == 204 || head.status == 304 || head.status == 101 {
                None
            } else if http::has_token(&head.headers, "transfer-encoding", "chunked") {
                None
            } else {
                http::content_length(&head.headers)?
            };
            let (body_reader, shutdown) = match transport {
                StreamTransport::Http1 { conn, lease } => {
                    // Clear the read timeout now that headers arrived, so long-lived
                    // SSE / streaming fetch responses stay open between chunks.
                    conn.clear_read_timeout();
                    let keep_alive = !http::has_token(&head.headers, "connection", "close")
                        && !http::has_token(&req_headers, "connection", "close");
                    let shutdown_tcp: Arc<Mutex<Option<TcpStream>>> =
                        Arc::new(Mutex::new(conn.socket().try_clone().ok()));
                    let shutdown_clone = Arc::clone(&shutdown_tcp);
                    let shutdown: Option<Arc<dyn Fn() + Send + Sync>> = Some(Arc::new(move || {
                        if let Some(s) = shutdown_clone.lock().unwrap_or_else(|e| e.into_inner()).take() {
                            let _ = s.shutdown(std::net::Shutdown::Both);
                        }
                    }));
                    let br = if method == "HEAD" || head.status == 204 || head.status == 304 || head.status == 101 {
                        if keep_alive {
                            let pr = StreamPoolReturn { lease, keep_alive: true, shutdown_tcp };
                            pr.finish(conn);
                        }
                        StreamBody::Empty
                    } else if http::has_token(&head.headers, "transfer-encoding", "chunked") {
                        let (reader, socket) = conn.into_parts();
                        StreamBody::Chunked {
                            reader: Some(http::ChunkedReader::new(reader)),
                            socket,
                            pool_return: Some(StreamPoolReturn { lease, keep_alive, shutdown_tcp }),
                        }
                    } else if let Some(len) = content_len {
                        if len == 0 {
                            if keep_alive {
                                let pr = StreamPoolReturn { lease, keep_alive: true, shutdown_tcp };
                                pr.finish(conn);
                            }
                            StreamBody::Empty
                        } else {
                            StreamBody::Fixed {
                                conn: Some(conn),
                                remaining: len,
                                pool_return: Some(StreamPoolReturn { lease, keep_alive, shutdown_tcp }),
                            }
                        }
                    } else {
                        let (reader, _socket) = conn.into_parts();
                        StreamBody::UntilClose { reader, _lease: Some(lease) }
                    };
                    (br, shutdown)
                }
                #[cfg(feature = "rustls")]
                StreamTransport::Http3 { reader, shutdown } => {
                    let br = if method == "HEAD" || head.status == 204 || head.status == 304 || head.status == 101 {
                        StreamBody::Empty
                    } else {
                        StreamBody::External(reader)
                    };
                    (br, Some(shutdown))
                }
            };
            let encoded = head
                .headers
                .get_all("content-encoding")
                .flat_map(|v| v.split(','))
                .any(|c| !c.trim().is_empty() && !c.trim().eq_ignore_ascii_case("identity"));
            let is_sse = head
                .headers
                .get("content-type")
                .is_some_and(|ct| ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/event-stream"));
            let small_or_empty = matches!(body_reader, StreamBody::Empty)
                || content_len.is_some_and(|len| len <= 2 * 1024 * 1024);
            let post_patch_store = is_post_patch_cacheable(&method, &url, head.status, &head.headers, &headers, options);
            let want_cache_store = !is_sse
                && small_or_empty
                && ((use_cache
                    && (200..600).contains(&head.status)
                    && head.status != 304
                    && (head.headers.contains("etag")
                        || head.headers.contains("last-modified")
                        || head.headers.contains("cache-control")
                        || head.headers.contains("expires")
                        || matches!(head.status, 301 | 308)))
                    || post_patch_store
                    || completing.is_some());
            let mut response = StreamingResponse {
                url: url.clone(),
                status: head.status,
                reason: head.reason,
                headers: head.headers,
                body: body_reader,
                shutdown,
                watch: None,
            };
            if encoded || want_cache_store {
                let raw = if matches!(response.body, StreamBody::Empty) {
                    Vec::new()
                } else {
                    let mut buf = Vec::new();
                    (&mut response).take(http::MAX_BODY as u64 + 1).read_to_end(&mut buf).map_err(NetError::Io)?;
                    if buf.len() > http::MAX_BODY {
                        return Err(NetError::Protocol("response body too large".into()));
                    }
                    buf
                };
                let decoded = if encoded {
                    match decode_content(&mut response.headers, raw) {
                        Ok(d) => d,
                        Err(e) => {
                            // Resolve headers (status 200) and error the body stream on read (Fetch §4.5).
                            response.body = StreamBody::Error(e.to_string());
                            response.shutdown = None;
                            return Ok(response);
                        }
                    }
                } else {
                    raw
                };
                let decoded = if let Some(prefix) = completing {
                    if let Some(full) = combine_partial_response(&prefix, response.status, &mut response.headers, decoded.clone()) {
                        response.status = 200;
                        response.reason = "OK".into();
                        full
                    } else {
                        decoded
                    }
                } else {
                    decoded
                };
                if want_cache_store {
                    let store_ok = !has_range_header || response.status == 206;
                    if store_ok {
                        let entry = cache::Entry::new(
                            response.status,
                            &response.reason,
                            &response.headers,
                            decoded.clone(),
                            &selecting,
                            request_time,
                            response_time,
                        );
                        let mut cache = self.http_cache();
                        match entry {
                            Some(entry) if !post_patch_store || entry.freshness_lifetime() > 0 => {
                                cache.store(&key, entry, &selecting);
                            }
                            _ if use_cache && !has_range_header && response.status < 500 => {
                                cache.remove_matching(&key, &selecting);
                            }
                            _ => {}
                        }
                    }
                }
                if !matches!(response.body, StreamBody::Empty) {
                    response.body = StreamBody::Memory(io::Cursor::new(decoded));
                    response.shutdown = None;
                }
            } else if use_cache && !has_range_header && response.status < 500 {
                self.http_cache().remove_matching(&key, &selecting);
            }
            return Ok(response);
        }
        Err(NetError::TooManyRedirects)
    }

    fn jar(&self) -> MutexGuard<'_, cookies::CookieJar> {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn http_cache(&self) -> MutexGuard<'_, cache::Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn run(
        &self,
        method: &str,
        url: &Url,
        headers: &Headers,
        body: Option<&[u8]>,
        options: &RequestOptions,
    ) -> Result<Response, NetError> {
        if let Some(broker) = &self.broker {
            if url.scheme() == "data" {
                let (ct, data) = data_url::decode(url)?;
                let mut h = Headers::new();
                h.push("Content-Type", &ct);
                h.push("Content-Length", data.len().to_string());
                let data = if method.eq_ignore_ascii_case("HEAD") { Vec::new() } else { data };
                return Ok(Response { url: url.clone(), status: 200, reason: "OK".into(), headers: h, body: data });
            }
            let req = Request {
                method: method.to_string(),
                url: url.clone(),
                headers: headers.clone(),
                body: body.map(|b| b.to_vec()),
                options: options.clone(),
            };
            let res = broker.request(&req);
            match &res {
                Ok(resp) => {
                    Counters::add(&self.counters.requests, 1);
                    Counters::add(&self.counters.bytes, resp.body.len() as u64);
                    if resp.status >= 400 {
                        Counters::add(&self.counters.failed, 1);
                    }
                }
                Err(NetError::Blocked) => Counters::add(&self.counters.blocked, 1),
                Err(_) => {
                    Counters::add(&self.counters.requests, 1);
                    Counters::add(&self.counters.failed, 1);
                }
            }
            return res;
        }
        let mut method = normalize_method(method)?;
        let mut url = url.without_fragment();
        let mut headers = headers.clone();
        let mut body = body;
        for _ in 0..=self.max_redirects {
            url = match self.secure_url(url.clone(), options) {
                Ok(url) => url,
                Err(error) => {
                    self.observe(&url, &method, options, Err(&error), false, Duration::ZERO);
                    return Err(error);
                }
            };
            if !options.navigation && matches!(url.scheme(), "http" | "https") && self.gate.as_ref().is_some_and(|allow| !allow(&url, options)) {
                Counters::add(&self.counters.blocked, 1);
                self.observe(&url, &method, options, Err(&NetError::Blocked), false, Duration::ZERO);
                return Err(NetError::Blocked);
            }
            if matches!(url.scheme(), "http" | "https")
                && let Some(act) = self.interceptor.as_ref().and_then(|f| f(&method, &url, options))
            {
                let started = Instant::now();
                match act {
                    InterceptAction::Block => {
                        Counters::add(&self.counters.blocked, 1);
                        self.observe(&url, &method, options, Err(&NetError::Blocked), false, started.elapsed());
                        return Err(NetError::Blocked);
                    }
                    InterceptAction::Mock(resp) => {
                        Counters::add(&self.counters.requests, 1);
                        self.observe(&url, &method, options, Ok(&resp), false, started.elapsed());
                        return Ok(resp);
                    }
                }
            }
            let (started, answers) = (Instant::now(), CACHE_ANSWERS.get());
            let result = self.fetch_once(&url, &method, &headers, body, options);
            self.observe(&url, &method, options, result.as_ref(), CACHE_ANSWERS.get() != answers, started.elapsed());
            let response = result?;
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let Some(location) = response.headers.get("location") else { return Ok(response) };
            match options.redirect {
                RedirectMode::Follow => {}
                RedirectMode::Manual => return Ok(response),
                RedirectMode::Error => return Err(NetError::Protocol(format!("unexpected redirect to {location}"))),
            }
            let next = url.join(location).map_err(NetError::BadUrl)?.without_fragment();
            // A web server must not be able to point us at file: or data:.
            if !matches!(next.scheme(), "http" | "https") {
                return Err(NetError::UnsupportedScheme(next.scheme().to_string()));
            }
            let to_get = match response.status {
                301 | 302 => method == "POST",
                303 => method != "GET" && method != "HEAD",
                _ => false,
            };
            if to_get {
                method = "GET".into();
                body = None;
                for name in ["content-type", "content-encoding", "content-language", "content-location"] {
                    headers.remove(name);
                }
            }
            let hop_site = sec_fetch_site(options.initiator.as_ref(), &url);
            let floor = match headers.get("sec-fetch-site") {
                Some(prev) => combine_sec_fetch_site(prev, hop_site),
                None => hop_site,
            };
            headers.set("Sec-Fetch-Site", floor);
            if !same_origin(&url, &next) {
                headers.remove("authorization");
            }
            url = next;
        }
        Err(NetError::TooManyRedirects)
    }

    fn observe(&self, url: &Url, method: &str, options: &RequestOptions, result: Result<&Response, &NetError>, cached: bool, elapsed: Duration) {
        if let Some(observer) = self.observer.as_ref().filter(|_| matches!(url.scheme(), "http" | "https" | "file")) {
            observer(&Exchange { url, method, options, result, cached, elapsed, stream: None });
        }
    }

    /// Tell the observer about a streaming response whose headers arrived
    /// (with an empty body), and give it the response's body to watch.
    fn observe_stream(&self, method: &str, options: &RequestOptions, response: &mut StreamingResponse, elapsed: Duration) {
        let Some(observer) = self.observer.as_ref().filter(|_| matches!(response.url.scheme(), "http" | "https")) else { return };
        let watch = Arc::new(StreamWatch::default());
        let head = Response { url: response.url.clone(), status: response.status, reason: response.reason.clone(), headers: response.headers.clone(), body: Vec::new() };
        observer(&Exchange { url: &response.url, method, options, result: Ok(&head), cached: false, elapsed, stream: Some(&watch) });
        response.watch = Some(watch);
    }

    fn fetch_once(
        &self,
        url: &Url,
        method: &str,
        headers: &Headers,
        body: Option<&[u8]>,
        options: &RequestOptions,
    ) -> Result<Response, NetError> {
        let local = |content_type: &str, body: Vec<u8>| {
            let mut headers = Headers::new();
            headers.push("Content-Type", content_type);
            headers.push("Content-Length", body.len().to_string());
            let body = if method == "HEAD" { Vec::new() } else { body };
            Response { url: url.clone(), status: 200, reason: "OK".into(), headers, body }
        };
        match url.scheme() {
            "http" | "https" => {
                let c = &self.counters;
                Counters::add(&c.requests, 1);
                let result = self.fetch_http(url, method, headers, body, options);
                if !result.as_ref().is_ok_and(|r| r.status < 400) {
                    Counters::add(&c.failed, 1);
                }
                result
            }
            // Local files are for local pages: a web page (or a redirect from
            // one) may not load them as images, style sheets or scripts.
            "file"
                if options.referrer.as_ref().is_some_and(|r| r.scheme() != "file")
                    || options.initiator.as_ref().is_some_and(|r| r.scheme() != "file") =>
            {
                Err(NetError::UnsupportedScheme("file".into()))
            }
            "file" => {
                let (content_type, body) = read_file(url)?;
                Ok(local(content_type, body))
            }
            "data" => {
                let (content_type, body) = data_url::decode(url)?;
                Ok(local(&content_type, body))
            }
            "about" => Ok(local("text/html", Vec::new())),
            other => Err(NetError::UnsupportedScheme(other.to_string())),
        }
    }

    /// One HTTP exchange (no redirects), through the cookie jar and the cache.
    fn fetch_http(
        &self,
        url: &Url,
        method: &str,
        extra: &Headers,
        body: Option<&[u8]>,
        options: &RequestOptions,
    ) -> Result<Response, NetError> {
        let mut headers = self.request_headers(url, method, extra, body, options)?;
        let key = cache_key(url, options);
        let req_range = extra.get("range").and_then(cache::ByteRange::parse);
        let has_range_header = extra.contains("range");
        let use_cache = method == "GET"
            && options.cache != CacheMode::NoStore
            && !CONDITIONAL_HEADERS.iter().any(|name| extra.contains(name));

        // The headers a stored response is selected by (`Vary`), before the
        // cache adds its own.
        let selecting = headers.clone();
        let mut validating = None;
        let mut stale_fallback = None;
        let mut completing = None;
        let req_cc = cache::CacheControl::parse(&selecting);
        if options.cache == CacheMode::NoStore || options.cache == CacheMode::Reload {
            if !extra.contains("cache-control") {
                headers.set("Cache-Control", "no-cache");
            }
            if !extra.contains("pragma") {
                headers.set("Pragma", "no-cache");
            }
        } else if use_cache {
            let mode = options.cache;
            let now = date::now();
            let stored = self.http_cache().lookup(&key, &selecting);
            if let Some(entry) = stored {
                if mode == CacheMode::Default && entry.can_serve(now, &selecting) {
                    if has_range_header {
                        if let Some(partial) = req_range.and_then(|r| entry.serve_range(url, r)) {
                            if entry.needs_swr_revalidation(now, &selecting) {
                                self.spawn_swr_revalidation(url, &key, &selecting, entry.clone(), options);
                            }
                            Counters::add(&self.counters.cached, 1);
                            CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                            return Ok(partial);
                        }
                    } else if entry.status == 206 {
                        if let Some(offset) = entry.completion_offset() {
                            headers.set("Range", format!("bytes={offset}-"));
                            completing = Some(entry);
                        }
                    } else {
                        if entry.needs_swr_revalidation(now, &selecting) {
                            self.spawn_swr_revalidation(url, &key, &selecting, entry.clone(), options);
                        }
                        Counters::add(&self.counters.cached, 1);
                        CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                        return Ok(response_from(url, &entry));
                    }
                } else if !has_range_header && !req_cc.no_store {
                    if mode == CacheMode::Default {
                        stale_fallback = Some(entry.clone());
                    }
                    let validators = entry.validators();
                    if !validators.is_empty() {
                        for (name, value) in validators {
                            headers.set(name, value);
                        }
                        validating = Some(entry);
                    }
                }
            }
            if mode == CacheMode::Default && req_cc.only_if_cached {
                return Ok(Response {
                    url: url.clone(),
                    status: 504,
                    reason: "Gateway Timeout".into(),
                    headers: Headers::new(),
                    body: Vec::new(),
                });
            }
            if mode == CacheMode::Revalidate && !extra.contains("cache-control") {
                headers.set("Cache-Control", "max-age=0");
            }
        }

        let request_time = date::now();
        let raw = match self.exchange(url, method, &headers, body, options.timeout.unwrap_or(self.timeout), options.priority) {
            Ok(raw) => raw,
            Err(e) => {
                if let Some(entry) = stale_fallback {
                    if entry.can_serve_stale_on_error(date::now(), &selecting) {
                        Counters::add(&self.counters.cached, 1);
                        CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                        return Ok(response_from(url, &entry));
                    }
                }
                return Err(e);
            }
        };
        validate_response_headers(&raw.headers)?;
        let response_time = date::now();
        if matches!(raw.status, 500 | 502 | 503 | 504) {
            if let Some(entry) = stale_fallback {
                if entry.can_serve_stale_on_error(response_time, &selecting) {
                    Counters::add(&self.counters.cached, 1);
                    CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                    return Ok(response_from(url, &entry));
                }
            }
        }
        Counters::add(&self.counters.bytes, raw.body.len() as u64);
        self.note_hsts(url, &raw.headers);
        self.note_dbsc_headers(url, &raw.headers);
        #[cfg(feature = "rustls")]
        if url.scheme() == "https" && self.http3 {
            if self.h3.note_alt_svc(
                url.host().unwrap_or(""),
                url.port_or_default().unwrap_or(443),
                &raw.headers,
                response_time,
            ) {
                self.persist_alt_svc(response_time);
            }
        }

        if options.credentials {
            let mut changed = false;
            {
                let mut jar = self.jar();
                let context = options.cookie_context(url, method);
                for cookie in raw.headers.get_all("set-cookie") {
                    let decoded = decode_set_cookie_header(cookie);
                    changed |= jar.set_in(url, &decoded, true, response_time, &context);
                }
            }
            if changed {
                self.persist_cookies(response_time);
            }
        }

        if raw.status == 304 {
            if let Some(mut entry) = validating {
                Counters::add(&self.counters.cached, 1);
                CACHE_ANSWERS.set(CACHE_ANSWERS.get() + 1);
                entry.update(&raw.headers, request_time, response_time);
                let response = response_from(url, &entry);
                self.http_cache().store(&key, entry, &selecting);
                return Ok(response);
            }
        }

        let mut status = raw.status;
        let mut reason = raw.reason;
        let mut response_headers = raw.headers;
        let mut body = decode_content(&mut response_headers, raw.body)?;
        if let Some(prefix) = completing {
            if let Some(full) = combine_partial_response(&prefix, status, &mut response_headers, body.clone()) {
                status = 200;
                reason = "OK".into();
                body = full;
            }
        }
        if use_cache {
            let store_ok = !has_range_header || status == 206;
            if store_ok {
                let entry = if raw.complete {
                    cache::Entry::new(status, &reason, &response_headers, body.clone(), &selecting, request_time, response_time)
                } else {
                    None
                };
                let mut cache = self.http_cache();
                match entry {
                    Some(entry) => cache.store(&key, entry, &selecting),
                    // A server error says nothing about the stored response.
                    None if !has_range_header && status < 500 => cache.remove_matching(&key, &selecting),
                    None => {}
                }
            }
        } else if !matches!(method, "GET" | "HEAD" | "OPTIONS" | "TRACE") && (200..400).contains(&status) {
            // The resource has probably changed (RFC 9111 §4.4): invalidate target URI
            // and same-origin Location / Content-Location URIs.
            self.invalidate_unsafe(url, &response_headers, options);
            // RFC 9110 §9.3.3 / RFC 5789 §2: POST/PATCH with matching Content-Location and
            // explicit freshness may populate the cache for subsequent GET requests.
            if raw.complete && is_post_patch_cacheable(method, url, status, &response_headers, extra, options) {
                if let Some(entry) =
                    cache::Entry::new(status, &reason, &response_headers, body.clone(), &selecting, request_time, response_time)
                {
                    if entry.freshness_lifetime() > 0 {
                        self.http_cache().store(&key, entry, &selecting);
                    }
                }
            }
        }
        Ok(Response { url: url.clone(), status, reason, headers: response_headers, body })
    }

    /// RFC 5861 §3: asynchronously revalidate a stale-while-revalidate entry in
    /// the background without blocking the caller.
    fn spawn_swr_revalidation(
        &self,
        url: &Url,
        key: &str,
        selecting: &Headers,
        mut entry: cache::Entry,
        options: &RequestOptions,
    ) {
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        {
            let mut in_flight = self.swr_in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if !in_flight.insert(key.to_string()) {
                return;
            }
        }
        let mut req_headers = selecting.clone();
        req_headers.set("Connection", "close");
        for (name, value) in entry.validators() {
            req_headers.set(name, value);
        }
        let url = url.clone();
        let key = key.to_string();
        let selecting = selecting.clone();
        let tls = self.tls.clone();
        let cache = self.cache.clone();
        let in_flight = self.swr_in_flight.clone();
        let timeout = options.timeout.unwrap_or(self.timeout);

        let _ = std::thread::Builder::new().name("swr-revalidate".into()).spawn(move || {
            struct InFlightGuard {
                set: Arc<Mutex<HashSet<String>>>,
                key: String,
            }
            impl Drop for InFlightGuard {
                fn drop(&mut self) {
                    self.set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
                }
            }
            let _guard = InFlightGuard { set: in_flight, key: key.clone() };

            let host = url.host().unwrap_or("");
            let connect_host = host.trim_start_matches('[').trim_end_matches(']');
            let Some(port) = url.port_or_default() else { return };
            let target = url.request_target();
            if target.bytes().any(|b| b <= b' ' || b == 0x7f) {
                return;
            }
            let request_time = date::now();
            let now = Instant::now();
            let mut trace = Trace { on: false, url: String::new(), start: now, last: now, phases: String::new() };
            let Ok(tcp) = connect(connect_host, port, timeout, &mut trace) else { return };
            let _ = tcp.set_nodelay(true);
            let _ = tcp.set_read_timeout(Some(timeout));
            let _ = tcp.set_write_timeout(Some(timeout));
            let stream: Box<dyn Stream> = if url.scheme() == "https" {
                let Some(tls) = tls.as_ref() else { return };
                match tls.connect(connect_host, tcp) {
                    Ok(s) => s,
                    Err(_) => return,
                }
            } else {
                Box::new(tcp)
            };

            let mut message = format!("GET {target} HTTP/1.1\r\n").into_bytes();
            for (name, value) in req_headers.iter() {
                message.extend_from_slice(name.as_bytes());
                message.extend_from_slice(b": ");
                for c in value.chars() {
                    match u8::try_from(u32::from(c)) {
                        Ok(byte) => message.push(byte),
                        Err(_) => message.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                    }
                }
                message.extend_from_slice(b"\r\n");
            }
            message.extend_from_slice(b"\r\n");

            let mut reader = BufReader::new(stream);
            if reader.get_mut().write_all(&message).is_err() || reader.get_mut().flush().is_err() {
                return;
            }
            let Ok(raw) = http::read_response(&mut reader, false) else { return };
            if validate_response_headers(&raw.headers).is_err() {
                return;
            }
            let response_time = date::now();

            if raw.status == 304 {
                entry.update(&raw.headers, request_time, response_time);
                cache.lock().unwrap_or_else(|e| e.into_inner()).store(&key, entry, &selecting);
                return;
            }
            if !raw.complete {
                return;
            }
            let mut response_headers = raw.headers;
            let Ok(body) = decode_content(&mut response_headers, raw.body) else { return };
            let new_entry = cache::Entry::new(
                raw.status,
                &raw.reason,
                &response_headers,
                body,
                &selecting,
                request_time,
                response_time,
            );
            let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
            match new_entry {
                Some(e) => c.store(&key, e, &selecting),
                None if raw.status < 500 => c.remove_matching(&key, &selecting),
                None => {}
            }
        });
    }

    /// RFC 9111 §4.4: invalidate cached entries for the target URI and any
    /// same-origin `Location` / `Content-Location` URIs after a non-error
    /// response to an unsafe method.
    fn invalidate_unsafe(&self, url: &Url, response_headers: &Headers, options: &RequestOptions) {
        let mut cache = self.http_cache();
        cache.invalidate(&cache_key(url, options));
        for header_name in ["location", "content-location"] {
            if let Some(loc) = response_headers.get(header_name) {
                if let Ok(resolved) = url.join(loc.trim()) {
                    let resolved = resolved.without_fragment();
                    if same_origin(url, &resolved) {
                        cache.invalidate(&cache_key(&resolved, options));
                    }
                }
            }
        }
    }

    /// The header section of a request: the client's defaults, cookies, and
    /// the caller's own fields on top.
    fn request_headers(
        &self,
        url: &Url,
        method: &str,
        extra: &Headers,
        body: Option<&[u8]>,
        options: &RequestOptions,
    ) -> Result<Headers, NetError> {
        let host = url
            .host()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| NetError::Protocol("URL has no host".into()))?;
        let mut headers = Headers::new();
        headers.push("Host", match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_string(),
        });
        headers.push("User-Agent", self.user_agent.clone());
        headers.push(
            "Accept",
            match options.destination {
                Destination::Image => IMAGE_ACCEPT,
                Destination::Fetch => "*/*",
                _ => DEFAULT_ACCEPT,
            },
        );
        if !self.accept_language.is_empty() {
            headers.push("Accept-Language", self.accept_language.clone());
        }
        if self.send_gpc.load(Ordering::Relaxed) {
            headers.push("Sec-GPC", "1");
        }
        // W3C Fetch Metadata Request Headers (https:// and loopback only).
        if mixed::potentially_trustworthy(url) {
            let raw_site = sec_fetch_site(options.initiator.as_ref(), url);
            let fetch_site = match extra.get("sec-fetch-site") {
                Some(floor) => combine_sec_fetch_site(floor, raw_site),
                None => raw_site,
            };
            let fetch_mode = extra.get("sec-fetch-mode").unwrap_or_else(|| {
                if options.navigation {
                    "navigate"
                } else if extra.contains("origin") {
                    "cors"
                } else {
                    "no-cors"
                }
            });
            let fetch_dest = extra
                .get("sec-fetch-dest")
                .unwrap_or_else(|| sec_fetch_dest(options.navigation, options.destination));
            headers.push("Sec-Fetch-Site", fetch_site);
            headers.push("Sec-Fetch-Mode", fetch_mode);
            if options.navigation && options.initiator.is_none() {
                headers.push("Sec-Fetch-User", "?1");
            }
            headers.push("Sec-Fetch-Dest", fetch_dest);
        }
        // Fetch §4.6 HTTP-network-or-cache fetch: if the request has a `Range`
        // header and no explicit `Accept-Encoding`, send `Accept-Encoding: identity`.
        headers.push("Accept-Encoding", if extra.contains("range") { "identity" } else { "gzip, deflate, br" });
        if let Some(referer) = options.referrer.as_ref().and_then(|r| referer_for(r, url, options.referrer_policy)) {
            headers.push("Referer", referer);
        }
        if let Some(priority) = options.priority.header() {
            headers.push("Priority", priority);
        }
        headers.push("Connection", "keep-alive");
        if let Some(body) = body {
            headers.push("Content-Length", body.len().to_string());
        } else if matches!(method, "POST" | "PUT" | "PATCH") {
            headers.push("Content-Length", "0");
        }

        let mut overridden: Vec<String> = Vec::new();
        for (name, value) in extra.iter() {
            let lower = name.to_ascii_lowercase();
            if !is_token(name) || value.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
                return Err(NetError::Protocol(format!("invalid request header {name:?}")));
            }
            // With credentials on, cookies come from the jar and nowhere else.
            // Sec-Fetch-* headers are always computed above (and omitted on non-trustworthy origins).
            if MANAGED_HEADERS.contains(&lower.as_str())
                || (lower == "cookie" && options.credentials)
                || matches!(lower.as_str(), "sec-fetch-site" | "sec-fetch-mode" | "sec-fetch-dest" | "sec-fetch-user")
            {
                continue;
            }
            if !overridden.contains(&lower) {
                headers.remove(name);
                overridden.push(lower);
            }
            headers.push(name, value.trim_matches([' ', '\t']));
        }

        if options.credentials {
            let cookie = self.jar().header_in(url, true, date::now(), &options.cookie_context(url, method));
            if !cookie.is_empty() {
                headers.push("Cookie", cookie);
            }
        }
        Ok(headers)
    }

    /// Send one request and read its response.
    ///
    /// Over HTTP/2, every request to an origin shares one connection, each
    /// on its own stream, and takes no slot in the pool. Over HTTP/1.1 a
    /// request leases a connection (an idle one if there is one). A request
    /// that opens a connection to an https origin leases a slot for that, and
    /// if ALPN picks `h2` the new connection becomes the origin's shared one.
    /// While it is being opened, other requests to the origin wait for it
    /// rather than open their own (unless the origin spoke HTTP/1.1 last time).
    ///
    /// If a reused connection turns out to be dead before a single byte of
    /// the response arrived (the server closed it while it sat idle), or an
    /// HTTP/2 server did not process the request (GOAWAY, `REFUSED_STREAM`),
    /// the request is sent again on another connection.
    fn exchange(
        &self,
        url: &Url,
        method: &str,
        headers: &Headers,
        body: Option<&[u8]>,
        timeout: Duration,
        priority: Priority,
    ) -> Result<http::RawResponse, NetError> {
        let mut trace = Trace::start(url);
        let result = self.exchange_traced(url, method, headers, body, timeout, priority, &mut trace);
        if let Err(e) = &result {
            trace.failed(e);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn exchange_traced(
        &self,
        url: &Url,
        method: &str,
        headers: &Headers,
        body: Option<&[u8]>,
        timeout: Duration,
        priority: Priority,
        trace: &mut Trace,
    ) -> Result<http::RawResponse, NetError> {
        let host = url.host().unwrap_or("");
        let connect_host = host.trim_start_matches('[').trim_end_matches(']');
        let port = url.port_or_default().ok_or_else(|| NetError::Protocol("no port".into()))?;
        let target = url.request_target();
        if target.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(NetError::Protocol("invalid character in request target".into()));
        }

        let mut message = format!("{method} {target} HTTP/1.1\r\n").into_bytes();
        for (name, value) in headers.iter() {
            message.extend_from_slice(name.as_bytes());
            message.extend_from_slice(b": ");
            // Header values were read as Latin-1, so write them back that way.
            for c in value.chars() {
                match u8::try_from(u32::from(c)) {
                    Ok(byte) => message.push(byte),
                    Err(_) => message.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                }
            }
            message.extend_from_slice(b"\r\n");
        }
        message.extend_from_slice(b"\r\n");

        let key = (url.scheme().to_string(), host.to_ascii_lowercase(), port);
        let wants_h2 = url.scheme() == "https" && self.http2 && self.tls.is_some();
        let authority = headers.get("host").unwrap_or(host).to_string();
        #[cfg(feature = "rustls")]
        if url.scheme() == "https" && self.http3 && self.tls.is_some() {
            let has_warm_h2 = wants_h2 && self.h2.has_live(&key);
            if let Some(raw) = self.h3.try_request(
                connect_host,
                port,
                method,
                url.scheme(),
                &authority,
                &target,
                headers,
                body,
                timeout,
                has_warm_h2,
            ) {
                trace.mark("h3");
                return Ok(raw);
            }
        }
        let h2_request = H2Request { method, scheme: url.scheme(), authority: &authority, path: &target, headers, body, timeout };
        // HTTP/2 attempts so far, and trips back from the pool to a shared connection.
        let (mut attempts, mut detours) = (0, 0);
        'attempt: loop {
            let mut opening = None;
            if wants_h2 {
                match self.h2.get(&key, self.idle_timeout, timeout, self.h2_connections_per_origin) {
                    H2Pick::Shared(conn) => {
                        attempts += 1;
                        match h2_request.run(&conn, trace, true) {
                            Err(h2::H2Error::Retry(e)) if attempts < retry_limit(&e) => continue,
                            Err(h2::H2Error::Retry(e) | h2::H2Error::Fatal(e)) => return Err(e),
                            Ok(raw) => return Ok(raw),
                        }
                    }
                    H2Pick::Open(guard) => opening = guard,
                }
            }

            let mut lease = self.pool.acquire(&key, self.max_connections_per_host, self.idle_timeout, self.timeout, priority as usize);
            trace.mark("slot");
            if wants_h2 && opening.is_none() && detours < 3 && self.h2.has_live(&key) {
                // Another request opened a shared connection while this one waited.
                detours += 1;
                continue;
            }
            let mut idle = lease.take_idle();
            let shared = loop {
                let (mut conn, reused) = match idle.take() {
                    Some(conn) => (conn, true),
                    None => match self.open(url.scheme(), connect_host, port, timeout, trace) {
                        // An extra HTTP/2 connection failed to open: use the ones there are.
                        Err(_) if wants_h2 && detours < 3 && self.h2.has_live(&key) => {
                            detours += 1;
                            continue 'attempt;
                        }
                        Err(e) => return Err(e),
                        Ok(Opened::H1(conn)) => {
                            if wants_h2 {
                                self.h2.opened(&key, None, self.h2_connections_per_origin);
                            }
                            (conn, false)
                        }
                        Ok(Opened::H2(conn)) => break Arc::new(conn),
                    },
                };
                conn.set_timeout(timeout);

                let sent = send(&mut conn, &message, body);
                // Wait for the first byte of the response before judging the connection.
                let first = sent.and_then(|()| conn.reader.fill_buf().map(|buf| !buf.is_empty()));
                match first {
                    Ok(true) => {}
                    Ok(false) if reused => continue,
                    Err(e) if reused && !is_timeout(&e) => continue,
                    Ok(false) => return Err(NetError::Protocol("connection closed before a response arrived".into())),
                    Err(e) => return Err(e.into()),
                }
                trace.mark("ttfb");

                let raw = http::read_response(&mut conn.reader, method == "HEAD")?;
                trace.done(reused, "h1", raw.body.len());
                if raw.reusable && !http::has_token(headers, "connection", "close") {
                    lease.release(conn, self.max_connections_per_host);
                }
                return Ok(raw);
            };
            // An HTTP/2 connection is shared rather than leased.
            drop(lease);
            self.h2.opened(&key, Some(&shared), self.h2_connections_per_origin);
            drop(opening);
            attempts += 1;
            match h2_request.run(&shared, trace, false) {
                Err(h2::H2Error::Retry(e)) if attempts < retry_limit(&e) => continue,
                Err(h2::H2Error::Retry(e) | h2::H2Error::Fatal(e)) => return Err(e),
                Ok(raw) => return Ok(raw),
            }
        }
    }

    /// A connection of the caller's own to `host`, encrypted with the
    /// client's TLS backend when `secure` (speaking HTTP/1.1); the socket
    /// under it, to change its timeouts while the stream is alive; and a
    /// second handle to that socket, which may outlive the stream, to shut
    /// it down. (Timeouts set on that handle do not reach the stream on
    /// Windows; see `socket.rs`.)
    pub(crate) fn raw_connection(&self, host: &str, port: u16, secure: bool) -> Result<(Box<dyn Stream>, socket::SocketRef, Option<TcpStream>), NetError> {
        let now = Instant::now();
        let mut trace = Trace { on: false, url: String::new(), start: now, last: now, phases: String::new() };
        let tcp = connect(host, port, self.timeout, &mut trace)?;
        let _ = tcp.set_nodelay(true);
        tcp.set_read_timeout(Some(self.timeout))?;
        tcp.set_write_timeout(Some(self.timeout))?;
        let socket = socket::SocketRef::of(&tcp);
        let handle = tcp.try_clone().ok();
        if !secure {
            return Ok((Box::new(tcp), socket, handle));
        }
        let tls = self.tls.as_ref().ok_or(NetError::NoTlsBackend)?;
        Ok((tls.connect(host, tcp)?, socket, handle))
    }

    fn open(&self, scheme: &str, host: &str, port: u16, timeout: Duration, trace: &mut Trace) -> Result<Opened, NetError> {
        let tcp = connect(host, port, timeout, trace)?;
        trace.mark("tcp");
        let _ = tcp.set_nodelay(true);
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(timeout))?;
        let socket = socket::SocketRef::of(&tcp);
        if scheme != "https" {
            return Ok(Opened::H1(pool::Conn::new(Box::new(tcp), socket)));
        }
        let tls = self.tls.as_ref().ok_or(NetError::NoTlsBackend)?;
        if !self.http2 {
            return Ok(Opened::H1(pool::Conn::new(tls.connect(host, tcp)?, socket)));
        }
        let handle = tcp.try_clone().ok();
        let negotiated = tls.connect_alpn(host, tcp, &["h2", "http/1.1"])?;
        trace.mark("tls");
        match negotiated {
            Negotiated::Http1(stream) => Ok(Opened::H1(pool::Conn::new(stream, socket))),
            Negotiated::H2 { reader, writer } => {
                // The reader thread waits for frames for as long as the
                // connection lives; each request has its own timeout, and
                // closing the connection shuts the socket down. The reader
                // owns the original socket (`connect_alpn`), so this reaches
                // its reads.
                let _ = socket.set_read_timeout(None);
                let shutdown: h2::conn::Shutdown = Box::new(move || {
                    if let Some(tcp) = &handle {
                        let _ = tcp.shutdown(std::net::Shutdown::Both);
                    }
                });
                Ok(Opened::H2(h2::Connection::start(reader, writer, shutdown)?))
            }
        }
    }
}

/// A new connection, by the protocol ALPN picked.
enum Opened {
    H1(pool::Conn),
    H2(h2::Connection),
}

/// One request as an HTTP/2 connection needs it.
struct H2Request<'a> {
    method: &'a str,
    scheme: &'a str,
    authority: &'a str,
    path: &'a str,
    headers: &'a Headers,
    body: Option<&'a [u8]>,
    timeout: Duration,
}

impl H2Request<'_> {
    /// Run the request on `conn`. On a shared connection the time until the
    /// stream opened is the request's slot wait.
    fn run(&self, conn: &h2::Connection, trace: &mut Trace, shared: bool) -> Result<http::RawResponse, h2::H2Error> {
        let mut progress = |p: h2::conn::Progress| match p {
            h2::conn::Progress::Opened if shared => trace.mark("slot"),
            h2::conn::Progress::Opened => {}
            h2::conn::Progress::Headers => trace.mark("ttfb"),
        };
        let raw = conn.exchange(self.method, self.scheme, self.authority, self.path, self.headers, self.body, self.timeout, &mut progress)?;
        trace.done(shared, "h2", raw.body.len());
        Ok(raw)
    }
}

/// HTTP/2 connections per origin. Requests share them, each on its own
/// stream; a request goes to the one with the fewest open streams.
///
/// One connection would carry everything, but it is one TCP flow, and on a
/// lossy or shaped link a single flow gets less of the bandwidth than a few
/// do (measured: ~340 KiB/s on one connection against ~470 KiB/s on six for
/// a page's images). So once every connection of an origin has a few
/// streams open, a request opens one more, up to
/// [`Client::h2_connections_per_origin`]. Requests never wait for those
/// extra connections; they wait only while an origin has none at all.
#[derive(Default)]
struct H2Origins {
    origins: Mutex<HashMap<pool::Key, H2Origin>>,
    /// Signalled when a connection opens (or fails to).
    changed: Condvar,
}

/// Open streams on every connection of an origin before a request opens
/// another connection.
const H2_SPREAD_STREAMS: usize = 2;

#[derive(Default)]
struct H2Origin {
    conns: Vec<Arc<h2::Connection>>,
    /// The last new connection to the origin spoke HTTP/1.1: requests do not
    /// wait for each other's connections.
    http1: bool,
    /// A request is opening a connection to the origin.
    connecting: bool,
    /// The last attempt to open one failed: until then, requests open their
    /// own rather than wait in turn (or, if the origin has connections, no
    /// more are opened).
    ungated_until: Option<Instant>,
}

enum H2Pick<'a> {
    /// A live connection to share.
    Shared(Arc<h2::Connection>),
    /// Open a connection. With a guard, this request is the one opening it,
    /// and the origin's other requests wait for it or use the ones it has.
    Open(Option<Opening<'a>>),
}

/// Held by the request that opens an origin's connection; dropping it lets
/// the requests waiting for it go on.
struct Opening<'a> {
    origins: &'a H2Origins,
    key: pool::Key,
    /// The origin's connections when it started.
    had: usize,
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        if let Some(origin) = self.origins.lock().get_mut(&self.key) {
            origin.connecting = false;
            if origin.conns.len() <= self.had && !origin.http1 {
                // No connection came of it (it failed): don't make the
                // others try one at a time.
                origin.ungated_until = Some(Instant::now() + Duration::from_secs(10));
            }
        }
        self.origins.changed.notify_all();
    }
}

impl H2Origins {
    fn lock(&self) -> MutexGuard<'_, HashMap<pool::Key, H2Origin>> {
        self.origins.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The connection to use for `key`. While another request opens the
    /// origin's first one, wait for it (up to `patience`) rather than open
    /// another: an https origin is taken to speak HTTP/2 until a connection
    /// to it says otherwise.
    fn get(&self, key: &pool::Key, idle_timeout: Duration, patience: Duration, max_conns: usize) -> H2Pick<'_> {
        let deadline = Instant::now() + patience;
        let mut origins = self.lock();
        loop {
            // Forget connections that are closing, broken, or idle too long.
            let now = Instant::now();
            origins.retain(|_, origin| {
                origin.conns.retain(|c| c.is_usable() && !c.idle_for().is_some_and(|idle| idle >= idle_timeout));
                if origin.ungated_until.is_some_and(|t| t <= now) {
                    origin.ungated_until = None;
                }
                !origin.conns.is_empty() || origin.http1 || origin.connecting || origin.ungated_until.is_some()
            });
            let origin = origins.entry(key.clone()).or_default();
            let least = origin.conns.iter().map(|c| (c.open_streams(), c)).min_by_key(|(n, _)| *n);
            if let Some((streams, conn)) = least {
                let conn = conn.clone();
                if streams >= H2_SPREAD_STREAMS && origin.conns.len() < max_conns.max(1) && !origin.connecting && origin.ungated_until.is_none() {
                    origin.connecting = true;
                    return H2Pick::Open(Some(Opening { origins: self, key: key.clone(), had: origin.conns.len() }));
                }
                return H2Pick::Shared(conn);
            }
            if origin.http1 || origin.ungated_until.is_some() {
                return H2Pick::Open(None);
            }
            if !origin.connecting || now >= deadline {
                origin.connecting = true;
                return H2Pick::Open(Some(Opening { origins: self, key: key.clone(), had: origin.conns.len() }));
            }
            origins = self.changed.wait_timeout(origins, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Whether `key` has a connection to share.
    fn has_live(&self, key: &pool::Key) -> bool {
        self.lock().get(key).is_some_and(|o| o.conns.iter().any(|c| c.is_usable()))
    }

    /// A new connection to `key` speaks HTTP/2 (`Some`) or HTTP/1.1 (`None`).
    /// An HTTP/2 one is kept for sharing if the origin has room for it.
    fn opened(&self, key: &pool::Key, conn: Option<&Arc<h2::Connection>>, max_conns: usize) {
        let mut origins = self.lock();
        let origin = origins.entry(key.clone()).or_default();
        origin.http1 = conn.is_none();
        if let Some(conn) = conn {
            origin.ungated_until = None;
            origin.conns.retain(|c| c.is_usable());
            if origin.conns.len() < max_conns.max(1) {
                origin.conns.push(conn.clone());
            }
        }
        drop(origins);
        self.changed.notify_all();
    }

    /// Let go of every connection (requests still running keep theirs until they end).
    fn clear(&self) {
        let mut origins = self.lock();
        for origin in origins.values_mut() {
            origin.conns.clear();
        }
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        self.lock().values().map(|o| o.conns.len()).sum()
    }
}

/// `SLOP_DEBUG_NET`: one line per exchange on stderr with the time spent
/// in each phase (waiting for a connection slot, DNS, TCP, TLS, over
/// HTTP/1.1 the first byte, the rest) and in all, to see where a page
/// load waits.
struct Trace {
    on: bool,
    url: String,
    start: Instant,
    last: Instant,
    phases: String,
}

impl Trace {
    fn start(url: &Url) -> Trace {
        let on = std::env::var_os("SLOP_DEBUG_NET").is_some();
        if on {
            LazyLock::force(&NET_EPOCH);
        }
        let now = Instant::now();
        Trace { on, url: if on { url.to_string() } else { String::new() }, start: now, last: now, phases: String::new() }
    }

    fn mark(&mut self, phase: &str) {
        if self.on {
            let now = Instant::now();
            self.phases += &format!(" {phase}={}", (now - self.last).as_millis());
            self.last = now;
        }
    }

    fn done(&mut self, reused: bool, protocol: &str, bytes: usize) {
        if self.on {
            self.mark("rest");
            let at = self.start.duration_since(*NET_EPOCH).as_millis();
            let total = self.start.elapsed().as_millis();
            let how = if reused { "reused" } else { "new" };
            eprintln!("[net] @{at} {total}ms {protocol} {how}{} {bytes}B {}", self.phases, self.url.chars().take(140).collect::<String>());
        }
    }

    fn failed(&self, error: &NetError) {
        if self.on {
            let at = self.start.duration_since(*NET_EPOCH).as_millis();
            let total = self.start.elapsed().as_millis();
            eprintln!("[net] @{at} {total}ms FAILED{} ({error}) {}", self.phases, self.url.chars().take(140).collect::<String>());
        }
    }
}

/// When the process first used the network, for `[net]` start times.
static NET_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn send(conn: &mut pool::Conn, head: &[u8], body: Option<&[u8]>) -> io::Result<()> {
    let stream = conn.reader.get_mut();
    stream.write_all(head)?;
    if let Some(body) = body {
        stream.write_all(body)?;
    }
    stream.flush()
}

/// How many HTTP/2 attempts a request gets when the last failed with `e`,
/// which the connection said is safe to retry: three when the server did
/// not take the request, but two when it timed out (each attempt waits the
/// whole timeout).
fn retry_limit(e: &NetError) -> u32 {
    if matches!(e, NetError::Io(io) if is_timeout(io)) { 2 } else { 3 }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
}

fn response_from(url: &Url, entry: &cache::Entry) -> Response {
    Response {
        url: url.clone(),
        status: entry.status,
        reason: entry.reason.clone(),
        headers: entry.headers.clone(),
        body: entry.body.to_vec(),
    }
}

/// Combine a cached prefix `206` entry (`0..start`) with a completing `206`
/// response (`start..total`) into a complete `200` body and headers.
fn combine_partial_response(
    prefix: &cache::Entry,
    status: u16,
    headers: &mut Headers,
    tail: Vec<u8>,
) -> Option<Vec<u8>> {
    if status != 206 {
        return None;
    }
    let cr = cache::ContentRange::parse(headers.get("content-range")?)?;
    if cr.start != prefix.body.len() || cr.end + 1 != cr.total || cr.start + tail.len() != cr.total {
        return None;
    }
    let mut full = Vec::with_capacity(cr.total);
    full.extend_from_slice(&prefix.body);
    full.extend_from_slice(&tail);
    headers.remove("content-range");
    headers.set("Content-Length", full.len().to_string());
    Some(full)
}

/// RFC 9110 §9.3.3 / RFC 5789 §2: whether a `POST` or `PATCH` response with
/// `Content-Location` equal to the effective request URI and explicit freshness
/// may be stored in the cache for subsequent `GET` requests.
fn is_post_patch_cacheable(
    method: &str,
    url: &Url,
    status: u16,
    response_headers: &Headers,
    request_headers: &Headers,
    options: &RequestOptions,
) -> bool {
    if !matches!(method, "POST" | "PATCH")
        || !(200..300).contains(&status)
        || options.cache == CacheMode::NoStore
        || request_headers.contains("range")
    {
        return false;
    }
    let Some(cl) = response_headers.get("content-location") else {
        return false;
    };
    let Ok(resolved) = url.join(cl.trim()) else {
        return false;
    };
    if resolved.without_fragment() != *url {
        return false;
    }
    let cc = cache::CacheControl::parse(response_headers);
    cc.max_age.is_some() || response_headers.contains("expires")
}

/// RFC 9110 `token`: what a method or a header name may consist of.
fn is_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn normalize_method(method: &str) -> Result<String, NetError> {
    if !is_token(method) {
        return Err(NetError::Protocol(format!("invalid request method {method:?}")));
    }
    let upper = method.to_ascii_uppercase();
    match upper.as_str() {
        "GET" | "HEAD" | "POST" | "PUT" | "DELETE" | "OPTIONS" => Ok(upper),
        // A tunnel is not a request/response exchange.
        "CONNECT" => Err(NetError::Protocol("CONNECT is not supported".into())),
        _ => Ok(method.to_string()),
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && a.host() == b.host() && a.port_or_default() == b.port_or_default()
}

/// Partitioned HTTP cache key `(top_level_site, url)` preventing cross-site
/// cache probing (XS-Leaks).
fn cache_key(url: &Url, options: &RequestOptions) -> String {
    let partition = match &options.initiator {
        Some(from) if !options.navigation => {
            cookies::schemeful_site_string(from).unwrap_or_else(|| format!("{}://", from.scheme()))
        }
        _ => cookies::schemeful_site_string(url).unwrap_or_default(),
    };
    format!("{partition}\0{url}")
}

/// RFC 9110 §5.5: field values containing NUL (`\0`) or bare CR (`\r`) MUST
/// either cause the message to be rejected or be replaced with SP.
fn validate_response_headers(headers: &Headers) -> Result<(), NetError> {
    for (_, v) in headers.iter() {
        if v.bytes().any(|b| b == 0 || b == b'\r') {
            return Err(NetError::Protocol("invalid control character in response header".into()));
        }
    }
    Ok(())
}

/// Re-interpret a Latin-1 HTTP `Set-Cookie` header value as UTF-8 (RFC 6265bis).
fn decode_set_cookie_header(raw: &str) -> std::borrow::Cow<'_, str> {
    if raw.is_ascii() || !raw.chars().all(|c| (c as u32) <= 0xFF) {
        return std::borrow::Cow::Borrowed(raw);
    }
    let bytes: Vec<u8> = raw.chars().map(|c| c as u8).collect();
    std::borrow::Cow::Owned(String::from_utf8_lossy(&bytes).into_owned())
}

/// W3C Fetch Metadata `Sec-Fetch-Site` value (using Schemeful Same-Site).
pub fn sec_fetch_site_for(initiator: Option<&Url>, target: &Url) -> &'static str {
    sec_fetch_site(initiator, target)
}

/// Combine two `Sec-Fetch-Site` values across a redirect chain, keeping the
/// more restrictive relationship (`none` < `same-origin` < `same-site` < `cross-site`).
pub fn combine_sec_fetch_site(a: &str, b: &str) -> &'static str {
    let rank = |s: &str| match s {
        "cross-site" => 3,
        "same-site" => 2,
        "same-origin" => 1,
        _ => 0,
    };
    match rank(a).max(rank(b)) {
        3 => "cross-site",
        2 => "same-site",
        1 => "same-origin",
        _ => "none",
    }
}

/// W3C Fetch Metadata `Sec-Fetch-Site` value (using Schemeful Same-Site).
fn sec_fetch_site(initiator: Option<&Url>, target: &Url) -> &'static str {
    let Some(from) = initiator else {
        return "none";
    };
    if same_origin(from, target) {
        return "same-origin";
    }
    let a = cookies::schemeful_site(from);
    let b = cookies::schemeful_site(target);
    if a.is_some() && a == b {
        "same-site"
    } else {
        "cross-site"
    }
}

/// W3C Fetch Metadata `Sec-Fetch-Dest` value from navigation flag & [`Destination`].
fn sec_fetch_dest(navigation: bool, destination: Destination) -> &'static str {
    match destination {
        Destination::Frame => "iframe",
        Destination::Script => "script",
        Destination::Style => "style",
        Destination::Image => "image",
        Destination::Font => "font",
        Destination::Media => "media",
        Destination::Fetch => "empty",
        Destination::Unknown => {
            if navigation {
                "document"
            } else {
                "empty"
            }
        }
    }
}

/// Compute the `Referer` header value for a request to `target` from `referrer`
/// according to `policy` (W3C Referrer Policy).
pub fn referer_for(referrer: &Url, target: &Url, policy: ReferrerPolicy) -> Option<String> {
    if !matches!(referrer.scheme(), "http" | "https") {
        return None;
    }
    let downgrade = referrer.scheme() == "https" && target.scheme() != "https";
    let is_same_origin = same_origin(referrer, target);

    let origin_only = || -> Option<String> {
        let mut out = format!("{}://{}", referrer.scheme(), referrer.host()?);
        if let Some(port) = referrer.port() {
            out.push_str(&format!(":{port}"));
        }
        out.push('/');
        out.bytes().all(|b| (0x21..0x7f).contains(&b)).then_some(out)
    };
    let full_url = || -> Option<String> {
        let mut out = format!("{}://{}", referrer.scheme(), referrer.host()?);
        if let Some(port) = referrer.port() {
            out.push_str(&format!(":{port}"));
        }
        out.push_str(&referrer.request_target());
        if !out.bytes().all(|b| (0x21..0x7f).contains(&b)) {
            return None;
        }
        // W3C Referrer Policy §8.3 step 4: if the serialized referrer URL
        // exceeds 4096 bytes, strip it to its origin.
        if out.len() > 4096 {
            return origin_only();
        }
        Some(out)
    };

    match policy {
        ReferrerPolicy::NoReferrer => None,
        ReferrerPolicy::NoReferrerWhenDowngrade => if downgrade { None } else { full_url() },
        ReferrerPolicy::Origin => origin_only(),
        ReferrerPolicy::OriginWhenCrossOrigin => if is_same_origin { full_url() } else { origin_only() },
        ReferrerPolicy::SameOrigin => if is_same_origin { full_url() } else { None },
        ReferrerPolicy::StrictOrigin => if downgrade { None } else { origin_only() },
        ReferrerPolicy::StrictOriginWhenCrossOrigin => {
            if downgrade {
                None
            } else if is_same_origin {
                full_url()
            } else {
                origin_only()
            }
        }
        ReferrerPolicy::UnsafeUrl => full_url(),
    }
}

/// Undo the `Content-Encoding` of a body and make the headers describe the
/// result. Codings we never asked for (`zstd`) are left alone.
fn decode_content(headers: &mut Headers, mut body: Vec<u8>) -> Result<Vec<u8>, NetError> {
    if body.is_empty() || !headers.contains("content-encoding") {
        return Ok(body);
    }
    let mut codings: Vec<String> = headers
        .get_all("content-encoding")
        .flat_map(|v| v.split(','))
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty() && c != "identity")
        .collect();
    let before = codings.len();
    // Encodings are listed in the order they were applied.
    while let Some(coding) = codings.last() {
        let decoded = match coding.as_str() {
            "gzip" | "x-gzip" => slop_deflate::gunzip(&body).map_err(|e| e.to_string()),
            // "deflate" means zlib, but some servers send the bare stream.
            "deflate" => slop_deflate::zlib_decompress(&body).or_else(|e| slop_deflate::inflate(&body).map_err(|_| e)).map_err(|e| e.to_string()),
            "br" => slop_brotli::decompress_limited(&body, http::MAX_BODY).map_err(|e| format!("{e:?}")),
            _ => break,
        };
        body = decoded.map_err(|e| NetError::Protocol(format!("cannot decode {coding} body: {e}")))?;
        if body.len() > http::MAX_BODY {
            return Err(NetError::Protocol("response body too large".into()));
        }
        codings.pop();
    }
    if codings.len() != before {
        if codings.is_empty() {
            headers.remove("content-encoding");
        } else {
            headers.set("Content-Encoding", codings.join(", "));
        }
        if headers.contains("content-length") {
            headers.set("Content-Length", body.len().to_string());
        }
    }
    Ok(body)
}

pub fn default_user_agent() -> String {
    // SLOP_USER_AGENT: another identity, to see how a site treats it.
    if let Ok(ua) = std::env::var("SLOP_USER_AGENT") {
        if !ua.is_empty() {
            return ua;
        }
    }
    let platform = if cfg!(target_os = "windows") {
        "Windows NT 10.0; Win64; x64"
    } else if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else {
        "X11; Linux x86_64"
    };
    format!("Mozilla/5.0 ({platform}) SlopBrowse/{}", env!("CARGO_PKG_VERSION"))
}

fn default_tls() -> Option<Arc<dyn TlsConnector>> {
    #[cfg(feature = "rustls")]
    {
        Some(Arc::new(RustlsConnector::new()))
    }
    #[cfg(not(feature = "rustls"))]
    {
        None
    }
}

fn connect(host: &str, port: u16, timeout: Duration, trace: &mut Trace) -> Result<TcpStream, NetError> {
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    trace.mark("dns");
    if addrs.is_empty() {
        return Err(NetError::Protocol(format!("could not resolve {host}")));
    }
    connect_any(&addrs, timeout)
}

/// How long one connection attempt runs alone before the next address is
/// tried next to it (RFC 8305's "Connection Attempt Delay").
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Happy Eyeballs (RFC 8305): try the addresses in turn, alternating between
/// IPv6 and IPv4, starting the next attempt when the previous one has failed
/// or has not finished within [`ATTEMPT_DELAY`]. The first connection to
/// succeed wins; the others are closed when they finish. A host with a dead
/// IPv6 route therefore costs a quarter of a second, not a full timeout.
fn connect_any(addrs: &[SocketAddr], timeout: Duration) -> Result<TcpStream, NetError> {
    if let [addr] = addrs {
        return Ok(TcpStream::connect_timeout(addr, timeout)?);
    }
    let order = interleave_families(addrs);
    let deadline = Instant::now() + timeout;
    let (tx, rx) = std::sync::mpsc::channel();
    let (mut started, mut failed) = (0, 0);
    let mut last_error = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if started < order.len() {
            let (addr, tx, budget) = (order[started], tx.clone(), deadline - now);
            std::thread::spawn(move || {
                // If someone else already won, the stream is just dropped.
                let _ = tx.send(TcpStream::connect_timeout(&addr, budget));
            });
            started += 1;
        }
        let wait = if started < order.len() { ATTEMPT_DELAY } else { deadline - now };
        match rx.recv_timeout(wait.min(deadline.saturating_duration_since(Instant::now()))) {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => {
                failed += 1;
                last_error = Some(e);
                if failed == order.len() {
                    break;
                }
            }
            Err(_) => {} // still waiting: start the next attempt
        }
    }
    Err(NetError::Io(last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "connection timed out"))))
}

/// The addresses with IPv6 and IPv4 alternating, keeping the resolver's
/// order within each family and starting with the family it put first.
fn interleave_families(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let first_v6 = addrs[0].is_ipv6();
    let (mut a, mut b): (Vec<SocketAddr>, Vec<SocketAddr>) = addrs.iter().partition(|addr| addr.is_ipv6() == first_v6);
    let mut out = Vec::with_capacity(addrs.len());
    a.reverse();
    b.reverse();
    loop {
        match (a.pop(), b.pop()) {
            (None, None) => return out,
            (x, y) => out.extend(x.into_iter().chain(y)),
        }
    }
}

/// The guessed media type and contents of a local file.
fn read_file(url: &Url) -> Result<(&'static str, Vec<u8>), NetError> {
    let decoded = String::from_utf8_lossy(&slop_url::percent_decode(url.path())).into_owned();
    // "/C:/dir/file" on Windows becomes "C:/dir/file".
    let bytes = decoded.as_bytes();
    let path = if cfg!(windows) && bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        &decoded[1..]
    } else {
        &decoded[..]
    };
    let body = std::fs::read(path)?;
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let content_type = match ext.as_str() {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "txt" | "md" | "rs" => "text/plain",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "jxl" => "image/jxl",
        "tif" | "tiff" => "image/tiff",
        "xml" => "application/xml",
        "xhtml" | "xht" => "application/xhtml+xml",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    };
    Ok((content_type, body))
}
