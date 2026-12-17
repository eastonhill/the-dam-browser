# slop_net

An HTTP/1.1 and HTTP/2 client written from scratch, the first stage of SlopBrowse. Every
resource the browser loads goes through it: documents, stylesheets, scripts and
ES modules, images and fonts. The bytes it returns go on to HTML parsing, then CSS
parsing, style, layout and paint, with the JS engine running next to them. The
crate does the HTTP/1.1 and HTTP/2 framing, HPACK, keep-alive pooling, cookies,
the in-memory cache, redirects, content decoding and text decoding
(charset sniffing and legacy encodings) itself. The only part left to a library is TLS,
which sits behind a small trait, so a home-grown TLS stack can replace the
default `rustls` backend without touching the HTTP code.

```rust
let client = Arc::new(Client::new());                // shared by every thread
let response = client.get(&Url::parse("https://example.com/")?)?;
let reload = client.get_with(&url, &RequestOptions::reload())?;
let post = client.request(&Request::post(&url, "application/x-www-form-urlencoded", "q=1"))?;
let custom = Client::new().with_tls(Arc::new(MyOwnTls::new()));
```

## Features

**HTTP/1.1 messages (RFC 9112 / RFC 9110)**
- Request serialisation with default `User-Agent`, `Accept`, `Accept-Language`, `Accept-Encoding: gzip, deflate, br`.
- Caller headers override the defaults. Framing headers (`Host`, `Content-Length`, `Connection`, `Transfer-Encoding`, `TE`, `Upgrade`, `Expect`, ...) are managed by the client. Header names must be tokens, and values containing CR, LF or NUL are rejected.
- Any token method. Standard methods are upper-cased, and `CONNECT` is refused.
- Response parsing handles `Content-Length`, `chunked` (trailers are read and ignored) and read-until-close bodies. Interim 1xx responses (100, 103) are skipped. Header values are read as Latin-1.
- Limits: 64 KiB lines, 512 header fields, 256 KiB of headers, 256 MiB bodies.

**HTTP/2 (RFC 9113, RFC 7541)** ([src/h2/](src/h2/mod.rs))
- Offered with TLS ALPN (`h2`, `http/1.1`) on every https connection; `Client::http2 = false` turns it off. A `TlsConnector` that does not override `connect_alpn` gets HTTP/1.1; one that returns `Negotiated::H2` hands over a reading and a writing half that work from two threads at once.
- **Multiplexed**: requests to an origin share its connection, each on its own stream, up to the server's `SETTINGS_MAX_CONCURRENT_STREAMS` (100 until it says); beyond that they wait for a free stream. Once every connection of a busy origin has a few streams open, another one is opened, up to `Client::h2_connections_per_origin` (3), and new requests go to the least busy. HTTP/2 requests take no slot in the HTTP/1.1 pool.
- HPACK: static and dynamic tables, table size updates, every literal form, Huffman coding. The encoder never indexes, so it keeps no state; credentials are sent never-indexed.
- Frames: SETTINGS (applied and acknowledged), PING (answered), GOAWAY, RST_STREAM, WINDOW_UPDATE, CONTINUATION, padding and priority fields. Push is turned off.
- Flow control both ways: request bodies wait for window updates; our receive windows are 16 MiB for the connection and 6 MiB per stream, and credit is given back every MiB as the requests take their bodies, so what is buffered is bounded by the windows.
- A request that gives up (timeout, body too large) resets its stream with `RST_STREAM`; the other streams go on. A server that sends nothing on the whole connection for the timeout has the connection closed under every stream.
- Interim 1xx responses are skipped, trailers ignored, connection-specific request fields (`Connection`, `Host`, ...) dropped, `Host` becomes `:authority`.
- A request the server never processed (GOAWAY with a lower last stream id, `REFUSED_STREAM`, a connection that broke before answering it) is retried on a new connection. After GOAWAY the streams the server kept finish normally and new requests open a new connection.

**Connections**
- Keep-alive pool keyed by (scheme, host, port), at most 6 connections per host by default. The pool hands out the most recently used idle connection first and closes idle ones after 30 s. (HTTP/2 connections are shared, not pooled; they close after 30 s without streams.)
- Request priorities: `RequestOptions::priority` (`High`, `Normal`, `Low`) is sent as the RFC 9218 `Priority` field (`u=1` / `u=5`), and when a host is at its cap the next free connection goes to the most urgent waiting request.
- A reused connection that turns out to be dead before the first response byte arrives gets one retry on a fresh connection.
- Happy Eyeballs (RFC 8305): resolved addresses alternate between IPv6 and IPv4, and a new attempt starts every 250 ms (or as soon as one fails); the first connection to succeed wins.
- `TCP_NODELAY` and per-request connect/read/write timeouts.

**Text encodings (WHATWG Encoding Standard)** ([src/encoding/](src/encoding/mod.rs))
- Every label of the standard. Decoders for UTF-8, UTF-16LE/BE, all 28 single-byte encodings (windows-125x, ISO-8859-x, KOI8-R/U, IBM866, macintosh, x-mac-cyrillic), Shift_JIS, EUC-JP, ISO-2022-JP, EUC-KR, GBK/gb18030 (incl. four-byte sequences), Big5, `replacement` and `x-user-defined`, with U+FFFD for malformed input as the standard says.
- HTML encoding sniffing: byte order mark, then the `Content-Type` charset, then the HTML Standard's prescan of the first 1024 bytes for `<meta charset>` / `<meta http-equiv=content-type content=...>` (comments and other tags' attributes skipped), then UTF-8 if the bytes are valid UTF-8 and windows-1252 otherwise. `slopbrowse` decodes documents with `encoding::decode_html`.
- The tables in `src/encoding/` are generated by `tools/gen_encoding_tables.py` from Python's codecs (the gb18030 ranges match the standard's 207 entries).

**Redirects (Fetch semantics)**
- `Follow` / `Manual` / `Error` modes, with up to 10 hops by default.
- 301/302 turn a POST into a GET, 303 turns everything except HEAD into a GET, and 307/308 keep the method and body.
- `Authorization` is dropped on cross-origin hops, and redirects to anything other than http(s) are refused.

**Cookies (RFC 6265 + parts of 6265bis)** ([src/cookies.rs](src/cookies.rs))
- Domain and path matching, `Secure`, `HttpOnly`, `Max-Age` / `Expires`, `__Secure-` / `__Host-` prefixes, "leave secure cookies alone", and a 400-day lifetime cap.
- Size and count limits: 4096 B name+value, 180 per domain, 3000 total.
- `document.cookie` access via `Client::cookies_for` / `Client::set_cookie`. These calls cannot see or set `HttpOnly` cookies.

**HTTP cache (RFC 9111)** ([src/cache.rs](src/cache.rs))
- Private, in-memory, 64 MiB by default (`set_cache_size`, where 0 turns it off).
- Stores complete GET responses with status 200, 301, 308 or 404. Freshness comes from `max-age` / `Expires` / heuristic (10% of `Last-Modified` age, at most one day).
- Revalidation uses `If-None-Match` / `If-Modified-Since`, and a 304 merges the new headers into the stored entry.
- `Vary`-aware, with up to 8 variants per URL. LRU eviction, and one entry may use at most a quarter of the budget.
- Successful unsafe requests (POST, PUT, ...) invalidate the URL (§4.4).
- Cache modes `Default`, `Revalidate` (normal reload), `Reload` (forced, `no-cache`) and `NoStore`. Caller-supplied conditional or `Range` headers bypass the cache.

**Bodies and other schemes**
- `Content-Encoding` decoding: gzip/x-gzip, deflate (zlib, with a fallback for a bare deflate stream) via `slop_deflate`, and Brotli via `slop_brotli`. Stacked codings are undone in reverse order. Unknown codings (e.g. `zstd`) are left in place.
- `Referer` follows `strict-origin-when-cross-origin`: the full URL within an origin, the origin only across origins, and nothing when going from https to http.
- `data:` URLs (RFC 2397, processed as the Fetch Standard says), `file:` URLs (media type guessed from the extension) and `about:` (an empty HTML document).

## Design

| File | Role |
|------|------|
| [src/lib.rs](src/lib.rs) | Public API: `Client`, `Request`, `RequestOptions`, `Priority`, `CacheMode`, `RedirectMode`, `Response`, `NetError`. Redirect loop, request headers, cache integration, content decoding, Happy Eyeballs connecting. |
| [src/http.rs](src/http.rs) | `Headers` (ordered, case-insensitive) and `read_response`, the RFC 9112 response parser. |
| [src/h2/mod.rs](src/h2/mod.rs) | HTTP/2 frames, settings and error codes. |
| [src/h2/conn.rs](src/h2/conn.rs) | `Connection`, the multiplexer: a reader thread that reads frames, decodes header blocks and routes them to per-stream channels; a writer thread fed through one queue; requests that open streams, send within the windows and give credit back. |
| [src/h2/hpack.rs](src/h2/hpack.rs) | HPACK decoder, encoder and Huffman code. |
| [src/encoding/mod.rs](src/encoding/mod.rs) | `Encoding`, labels, decoders, BOM / `Content-Type` / `<meta>` sniffing. Public as `slop_net::encoding`. |
| [src/pool.rs](src/pool.rs) | `Pool` / `Lease` / `Conn`: idle connections plus a per-host cap enforced with a `Condvar`, waiting requests ordered by priority. |
| [src/cache.rs](src/cache.rs) | `Cache`, `Entry`, `CacheControl`: storage, freshness, validators, LRU. |
| [src/cookies.rs](src/cookies.rs) | `CookieJar` and the small built-in public-suffix check. |
| [src/tls.rs](src/tls.rs) | `Stream` and `TlsConnector` traits, plus `RustlsConnector` (rustls + Mozilla roots, behind the `rustls` feature). |
| [src/data_url.rs](src/data_url.rs), [src/date.rs](src/date.rs) | `data:` decoding with its own base64 decoder; HTTP/cookie date parsing to Unix seconds. |

Request flow: `Client::run` handles redirects and calls `fetch_once`, which
dispatches on the scheme. For http(s), `fetch_http` builds the headers
(defaults, then the caller's, then cookies from the jar), checks the cache
(serves a fresh entry or adds validators), and calls `exchange`. `exchange`
serialises the request and, for https, looks for a shared HTTP/2 connection
to the origin (waiting while another request opens the first one). Without
one it leases a connection from the pool (or opens TCP and wraps it in TLS,
offering `h2` with ALPN). A new HTTP/2 connection leaves the pool and becomes
shared; the request runs as one stream on it. Otherwise it writes the
HTTP/1.1 request, waits for the first response byte and parses the
response, and returns the connection to the pool only when the message
ended at a known boundary. Back in `fetch_http`, `Set-Cookie` goes into the jar, a 304 refreshes
the cached entry, the body is decoded, and the result is stored in or removed
from the cache.

Notable details:
- **Shareable client.** The pool, jar and cache each sit behind their own mutex, so one `Arc<Client>` serves every loader thread. Poisoned locks are recovered rather than propagated.
- **Cheap cache hits.** Bodies are cached after decoding, so a hit is just a copy, with no decompression.
- **Bounded waiting.** When a host is at its connection cap, `acquire` waits on the condvar up to the timeout and then goes over the cap rather than failing.
- **Truncated bodies are never cached.** The `complete` flag from the parser is false for a short `Content-Length` body or a chunked body without its last chunk, and such a response is not stored.

## Status

| Area | State |
|------|-------|
| HTTP/1.1 framing, keep-alive, redirects, decoding | Solid; covered by a local test server |
| Cookies | Solid for RFC 6265. `SameSite` is parsed and stored but **not enforced** (the client does not know the initiating site). The public-suffix check is a short built-in table, not the real PSL. Cookies are not persisted. |
| Cache | Solid core. Stale responses are never served (no `stale-while-revalidate` / `stale-if-error`). Request `Cache-Control` is honoured only through `CacheMode`. No `HEAD` or partial-content caching. Memory only, no disk cache. |
| HTTP/2 | Works against real servers (Google, GitHub, Wikipedia, Cloudflare, DN, Aftonbladet), multiplexed. Two threads per connection. No server push, no `PRIORITY_UPDATE` frames, no extended CONNECT, no stream-level receive-window enforcement against a misbehaving server (the connection window still bounds it). |
| Encodings | Complete for decoding, except JIS X 0212 in EUC-JP (decoded as U+FFFD). No encoders (form submission and URL query encoding stay UTF-8). CSS `@charset` and script `charset` are not looked at by the browser. |
| TLS | Delegated to rustls; no home-grown backend yet |

Missing:
- HTTP/3.
- Proxies.
- Streaming request and response bodies: the whole body is buffered in memory.
- Async or non-blocking I/O: calls block the calling thread.
- `Expect: 100-continue` sending.
- `zstd` decoding.
- CORS checks, which belong to callers.

## Testing

99 `#[test]` functions:
- 27 in [src/tests.rs](src/tests.rs), which run the client against a canned-response server on `127.0.0.1`. They cover pooling and stale-connection retry, every framing, per-host caps, headers and `Referer`, `Priority`, methods and bodies, redirect rules and modes, cookies across redirect hops, cache freshness, revalidation, `Vary`, truncated responses, gzip/deflate, `data:` / `file:` URLs, and Happy Eyeballs (a dead address next to a live one).
- 7 in [src/h2/client_tests.rs](src/h2/client_tests.rs), which run the client against a small HTTP/2 server on `127.0.0.1` behind a fake TLS connector that claims ALPN picked `h2`: connection reuse, dynamic-table state across responses, 103 + CONTINUATION, PING, request-body flow control, GOAWAY and retry, turning HTTP/2 off, 24 concurrent requests on one connection, a busy origin spread over at most 3.
- 13 in [src/h2/mux_tests.rs](src/h2/mux_tests.rs), which drive the multiplexer against a fake server over in-memory pipes, frame by frame: interleaved streams, HPACK order across streams, PING, `MAX_CONCURRENT_STREAMS` queueing, credit given back, request bodies waiting for stream and connection windows, GOAWAY mid-flight, `RST_STREAM` of one stream, cancellation, a silent server, connection loss, a protocol error answered with GOAWAY.
- 47 unit tests inside the modules: encoding 9, cookies 8, hpack 7 (the RFC 7541 Appendix C vectors), http 7, cache 6, data_url 4, date 3, h2 frames 2, pool 1 (priority order).

No external test suite is used. Three tests, `live_smoke_test`, `live_h2` and `live_parallel` (throughput over HTTP/2 and HTTP/1.1 for a list of URLs in `SLOP_URLS`), talk to real servers and are `#[ignore]`d.

```sh
cargo test -p slop_net
cargo test -p slop_net -- --ignored --nocapture   # live smoke tests, HTTP/1.1 and HTTP/2 (need internet)
```

To build without rustls: `default-features = false`, then pass a `TlsConnector` to `Client::with_tls`.

## Debugging

The crate reads no `SLOP_*` environment variables. Network errors come back as
`NetError` (`Io`, `Tls`, `Protocol`, `UnsupportedScheme`, `NoTlsBackend`,
`TooManyRedirects`, `BadUrl`) with readable `Display` messages. In the browser,
`SLOP_DEBUG_JS` logs ES module fetches made through this client (in
`crates/slopbrowse/src/modules.rs`).
