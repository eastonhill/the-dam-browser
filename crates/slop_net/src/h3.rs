//! HTTP/3 (QUIC) adapter, RFC 7838 `Alt-Svc` discovery & persistence cache,
//! dual-stack fallback, 0-RTT transport-parameter cache, and singleflight
//! multiplexed session pool for `slop_net`.

use crate::Headers;
use crate::http::{RawResponse, ResponseHead};
use slop_quic::{H3BodyReader, H3Session, H3StreamCancel, TransportParams, default_client_tls_config};
use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_ALT_SVC_AGE_SECS: i64 = 7 * 86_400;
const DEFAULT_ALT_SVC_AGE_SECS: i64 = 86_400;
const FAILURE_BACKOFF: Duration = Duration::from_secs(300);
const MAX_PERSISTED_ALT_SVC: usize = 512;

#[derive(Clone, Debug)]
struct AltEntry {
    h3_port: u16,
    /// Unix timestamp (seconds) when this RFC 7838 Alt-Svc advertisement expires.
    expires_unix: i64,
    /// If QUIC/UDP recently failed for this origin, don't retry until after this instant.
    backoff_until: Option<Instant>,
}

/// Parsed result from an `Alt-Svc` response header (RFC 7838).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AltSvcAction {
    Clear,
    UseH3 { port: u16, max_age: Duration },
    None,
}

/// Parse an RFC 7838 `Alt-Svc` header value for same-host `h3` advertisement.
///
/// Examples:
/// - `h3=":443"; ma=86400, h3-29=":443"; ma=86400` -> `UseH3 { port: 443, max_age: 86400s }`
/// - `clear` -> `Clear`
pub(crate) fn parse_alt_svc(value: &str, origin_host: &str) -> AltSvcAction {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("clear") {
        return AltSvcAction::Clear;
    }
    for entry in split_respecting_quotes(trimmed, ',') {
        let mut parts = split_respecting_quotes(entry.trim(), ';');
        let Some(first) = parts.next() else { continue };
        let Some((proto, authority_raw)) = first.split_once('=') else { continue };
        // Only RFC 9114 final HTTP/3 (`h3`), ignore drafts like `h3-29`.
        if proto.trim() != "h3" {
            continue;
        }
        let auth = authority_raw.trim().trim_matches('"');
        let Some((alt_host, port_str)) = auth.rsplit_once(':') else { continue };
        let Ok(port) = port_str.parse::<u16>() else { continue };
        if port == 0 {
            continue;
        }
        // Only allow same-host (empty alt_host like `:443`, or matching origin_host).
        if !alt_host.is_empty() && !alt_host.eq_ignore_ascii_case(origin_host) {
            continue;
        }
        let mut max_age_secs = DEFAULT_ALT_SVC_AGE_SECS as u64;
        for param in parts {
            if let Some((k, v)) = param.split_once('=') {
                if k.trim().eq_ignore_ascii_case("ma") {
                    if let Ok(secs) = v.trim().trim_matches('"').parse::<u64>() {
                        max_age_secs = secs.min(MAX_ALT_SVC_AGE_SECS as u64);
                    }
                }
            }
        }
        if max_age_secs == 0 {
            return AltSvcAction::Clear;
        }
        return AltSvcAction::UseH3 {
            port,
            max_age: Duration::from_secs(max_age_secs),
        };
    }
    AltSvcAction::None
}

fn split_respecting_quotes(s: &str, sep: char) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escape = false;
    let mut start = 0;
    for (i, ch) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escape = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == sep && !in_quotes {
            parts.push(&s[start..i]);
            start = i + ch.len_utf8();
        }
    }
    parts.push(&s[start..]);
    parts.into_iter()
}

pub(crate) fn env_h3_enabled() -> bool {
    std::env::var("SLOP_H3").map_or(true, |v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

fn env_h3_force() -> bool {
    std::env::var("SLOP_H3")
        .map_or(false, |v| v.eq_ignore_ascii_case("force") || v == "2")
}

fn debug_h3() -> bool {
    std::env::var_os("SLOP_DEBUG_H3").is_some()
}

fn shared_quic_tls() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(default_client_tls_config).clone()
}

/// Resolve candidate socket addresses with dual-stack fallback (preferred IPv4 + fallback IPv6,
/// or IPv6-only when no IPv4 exists).
fn resolve_candidates(host: &str, port: u16) -> Vec<SocketAddr> {
    let Ok(iter) = (host, port).to_socket_addrs() else {
        return Vec::new();
    };
    let mut v4: Option<SocketAddr> = None;
    let mut v6: Option<SocketAddr> = None;
    for addr in iter {
        if addr.is_ipv4() && v4.is_none() {
            v4 = Some(addr);
        } else if addr.is_ipv6() && v6.is_none() {
            v6 = Some(addr);
        }
        if v4.is_some() && v6.is_some() {
            break;
        }
    }
    let mut out = Vec::with_capacity(2);
    if let Some(a) = v4 {
        out.push(a);
    }
    if let Some(a) = v6 {
        out.push(a);
    }
    out
}

type ConnectWaiter = Arc<(Mutex<Option<Option<Arc<H3Session>>>>, Condvar)>;

enum SessionSlot {
    Connecting(ConnectWaiter),
    Ready(Arc<H3Session>),
}

/// Thread-safe HTTP/3 Alt-Svc cache + singleflight multiplexed session pool (1 QUIC conn/origin).
#[derive(Default)]
pub(crate) struct H3Pool {
    alt_svc: Mutex<HashMap<(String, u16), AltEntry>>,
    sessions: Arc<Mutex<HashMap<(String, u16), SessionSlot>>>,
    /// Remembered peer QUIC transport parameters per origin for 0-RTT early-data reconnects.
    peer_params: Arc<Mutex<HashMap<(String, u16), TransportParams>>>,
}

impl H3Pool {
    /// Load persisted `Alt-Svc` entries from TSV (`host\torigin_port\th3_port\texpires_unix`).
    pub(crate) fn load_tsv(&self, data: &str, now_unix: i64) {
        let mut guard = self.alt_svc.lock().unwrap_or_else(|e| e.into_inner());
        for line in data.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut cols = line.split('\t');
            let (Some(host), Some(op), Some(hp), Some(exp)) =
                (cols.next(), cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            let (Ok(origin_port), Ok(h3_port), Ok(expires_unix)) =
                (op.parse::<u16>(), hp.parse::<u16>(), exp.parse::<i64>())
            else {
                continue;
            };
            if host.is_empty() || origin_port == 0 || h3_port == 0 || expires_unix <= now_unix {
                continue;
            }
            let capped = expires_unix.min(now_unix.saturating_add(MAX_ALT_SVC_AGE_SECS));
            guard.insert(
                (host.to_ascii_lowercase(), origin_port),
                AltEntry {
                    h3_port,
                    expires_unix: capped,
                    backoff_until: None,
                },
            );
            if guard.len() >= MAX_PERSISTED_ALT_SVC {
                break;
            }
        }
    }

    /// Serialize unexpired `Alt-Svc` entries to TSV for sealed profile persistence.
    pub(crate) fn to_tsv(&self, now_unix: i64) -> String {
        let guard = self.alt_svc.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<(&(String, u16), &AltEntry)> = guard
            .iter()
            .filter(|(_, e)| e.expires_unix > now_unix && e.backoff_until.is_none())
            .collect();
        rows.sort_by(|a, b| b.1.expires_unix.cmp(&a.1.expires_unix));
        rows.truncate(MAX_PERSISTED_ALT_SVC);
        let mut out = String::new();
        for ((host, origin_port), entry) in rows {
            out.push_str(&format!(
                "{host}\t{origin_port}\t{}\t{}\n",
                entry.h3_port, entry.expires_unix
            ));
        }
        out
    }

    /// Record any `Alt-Svc` header from an HTTPS response so future requests upgrade to HTTP/3.
    /// Returns `true` if the persisted `Alt-Svc` table meaningfully changed.
    pub(crate) fn note_alt_svc(&self, host: &str, port: u16, headers: &Headers, now_unix: i64) -> bool {
        if host.is_empty() {
            return false;
        }
        let host_lc = host.to_ascii_lowercase();
        let mut guard = self.alt_svc.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for val in headers.get_all("alt-svc") {
            match parse_alt_svc(val, &host_lc) {
                AltSvcAction::Clear => {
                    if guard.remove(&(host_lc.clone(), port)).is_some() {
                        changed = true;
                    }
                }
                AltSvcAction::UseH3 {
                    port: h3_port,
                    max_age,
                } => {
                    let expires_unix = now_unix.saturating_add(max_age.as_secs() as i64);
                    let prev = guard.get(&(host_lc.clone(), port));
                    let meaningful = match prev {
                        None => true,
                        Some(p) => {
                            p.h3_port != h3_port
                                || expires_unix.saturating_sub(p.expires_unix) >= 3600
                        }
                    };
                    if meaningful && debug_h3() {
                        eprintln!(
                            "[h3] learned Alt-Svc for {host_lc}:{port} -> h3=:{h3_port} (ma={}s)",
                            max_age.as_secs()
                        );
                    }
                    let backoff = prev.and_then(|e| e.backoff_until);
                    guard.insert(
                        (host_lc.clone(), port),
                        AltEntry {
                            h3_port,
                            expires_unix,
                            backoff_until: backoff,
                        },
                    );
                    changed |= meaningful;
                }
                AltSvcAction::None => {}
            }
        }
        changed
    }

    fn target_h3_port(&self, host_lc: &str, port: u16, now_unix: i64) -> Option<u16> {
        let now = Instant::now();
        let mut guard = self.alt_svc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(&(host_lc.to_string(), port)) {
            if entry.backoff_until.map_or(false, |b| now < b) {
                return None;
            }
            if now_unix < entry.expires_unix {
                return Some(entry.h3_port);
            }
            guard.remove(&(host_lc.to_string(), port));
        }
        if env_h3_force() {
            return Some(port);
        }
        None
    }

    fn record_failure(&self, host_lc: &str, port: u16) {
        let now = Instant::now();
        let now_unix = crate::date::now();
        let mut guard = self.alt_svc.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry((host_lc.to_string(), port))
            .or_insert(AltEntry {
                h3_port: port,
                expires_unix: now_unix + FAILURE_BACKOFF.as_secs() as i64,
                backoff_until: None,
            });
        entry.backoff_until = Some(now + FAILURE_BACKOFF);
    }

    /// Close all active/idle HTTP/3 sessions (called by `Client::close_idle_connections`).
    pub(crate) fn clear(&self) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    fn has_live_session(&self, key: &(String, u16)) -> bool {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        matches!(guard.get(key), Some(SessionSlot::Ready(s)) if s.is_usable())
    }

    fn evict_session(&self, key: &(String, u16), dead: &Arc<H3Session>) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let remove = matches!(
            guard.get(key),
            Some(SessionSlot::Ready(cur)) if Arc::ptr_eq(cur, dead)
        );
        if remove {
            guard.remove(key);
        }
    }

    /// Spawn a background QUIC/HTTP/3 handshake for `host:h3_port` without blocking the caller.
    /// Used when an origin already has a warm HTTP/2 connection so the upgrade to HTTP/3 incurs
    /// zero handshake latency on the active request burst.
    fn warm_up_background(&self, host: &str, host_lc: &str, h3_port: u16, connect_timeout: Duration) {
        let pool_key = (host_lc.to_string(), h3_port);
        let our_waiter: ConnectWaiter = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            match guard.get(&pool_key) {
                Some(SessionSlot::Ready(s)) if s.is_usable() => return,
                Some(SessionSlot::Connecting(_)) => return, // Already warming up!
                _ => {
                    let w: ConnectWaiter = Arc::new((Mutex::new(None), Condvar::new()));
                    guard.insert(pool_key.clone(), SessionSlot::Connecting(w.clone()));
                    w
                }
            }
        };

        let sessions = self.sessions.clone();
        let peer_params = self.peer_params.clone();
        let host_owned = host.to_string();
        let _ = std::thread::Builder::new()
            .name("slop-h3-warmup".into())
            .spawn(move || {
                let remembered = peer_params
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&pool_key)
                    .cloned();
                let connected = connect_dual_stack(&host_owned, h3_port, remembered, connect_timeout);
                if let Some(ref sess) = connected {
                    if let Some(tp) = sess.peer_transport_params() {
                        peer_params
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(pool_key.clone(), tp);
                    }
                    if debug_h3() {
                        eprintln!(
                            "[h3] background warmup ready for {host_owned}:{h3_port} (0-RTT={})",
                            sess.zero_rtt_accepted()
                        );
                    }
                }
                {
                    let mut guard = sessions.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref sess) = connected {
                        guard.insert(pool_key.clone(), SessionSlot::Ready(sess.clone()));
                    } else {
                        guard.remove(&pool_key);
                    }
                }
                let (lock, cvar) = &*our_waiter;
                let mut res = lock.lock().unwrap_or_else(|e| e.into_inner());
                *res = Some(connected);
                cvar.notify_all();
            });
    }

    /// Warm up an HTTP/3 session in the background if the origin is known H3-capable (or forced).
    /// Returns `true` if H3 preconnect was initiated (or already live) so `Client::preconnect`
    /// can skip opening an unused TCP+H2 socket.
    pub(crate) fn preconnect(&self, host: &str, origin_port: u16) -> bool {
        let host_lc = host.to_ascii_lowercase();
        let Some(h3_port) = self.target_h3_port(&host_lc, origin_port, crate::date::now()) else {
            return false;
        };
        self.warm_up_background(host, &host_lc, h3_port, Duration::from_secs(4));
        true
    }

    /// Return a live multiplexed [`H3Session`] for `pool_key`, coalescing concurrent connects
    /// so parallel requests to the same origin share a single QUIC handshake and connection.
    /// Returns `(session, was_reused)`.
    fn get_or_connect_session(
        &self,
        host: &str,
        host_lc: &str,
        origin_port: u16,
        h3_port: u16,
        connect_timeout: Duration,
    ) -> Option<(Arc<H3Session>, bool)> {
        let pool_key = (host_lc.to_string(), h3_port);

        loop {
            let waiter_to_join: Option<ConnectWaiter>;
            let our_waiter: ConnectWaiter;
            {
                let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                match guard.get(&pool_key) {
                    Some(SessionSlot::Ready(sess)) if sess.is_usable() => {
                        return Some((sess.clone(), true));
                    }
                    Some(SessionSlot::Connecting(w)) => {
                        waiter_to_join = Some(w.clone());
                        our_waiter = w.clone();
                    }
                    _ => {
                        let w: ConnectWaiter = Arc::new((Mutex::new(None), Condvar::new()));
                        guard.insert(pool_key.clone(), SessionSlot::Connecting(w.clone()));
                        waiter_to_join = None;
                        our_waiter = w;
                    }
                }
            }

            if let Some(w) = waiter_to_join {
                let (lock, cvar) = &*w;
                let mut result = lock.lock().unwrap_or_else(|e| e.into_inner());
                while result.is_none() {
                    result = cvar.wait(result).unwrap_or_else(|e| e.into_inner());
                }
                if let Some(sess) = result.as_ref().and_then(|o| o.clone()) {
                    if sess.is_usable() {
                        return Some((sess, true));
                    }
                    continue;
                }
                return None;
            }

            // We own the singleflight connect slot for this origin.
            let remembered = self
                .peer_params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&pool_key)
                .cloned();
            let connected = connect_dual_stack(host, h3_port, remembered, connect_timeout);

            if let Some(ref sess) = connected {
                if let Some(tp) = sess.peer_transport_params() {
                    self.peer_params
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(pool_key.clone(), tp);
                }
            }
            {
                let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref sess) = connected {
                    guard.insert(pool_key.clone(), SessionSlot::Ready(sess.clone()));
                } else {
                    guard.remove(&pool_key);
                }
            }
            if connected.is_none() {
                self.record_failure(host_lc, origin_port);
            }
            {
                let (lock, cvar) = &*our_waiter;
                let mut res = lock.lock().unwrap_or_else(|e| e.into_inner());
                *res = Some(connected.clone());
                cvar.notify_all();
            }

            return connected.map(|s| (s, false));
        }
    }

    /// Attempt an HTTPS request over HTTP/3 if the origin is known H3-capable (or `SLOP_H3=force`).
    /// When `has_warm_h2` is `true` and no H3 session is open yet (and H3 is not forced), warms up
    /// QUIC in the background and returns `None` so this request runs immediately over warm H2.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_request(
        &self,
        host: &str,
        origin_port: u16,
        method: &str,
        scheme: &str,
        authority: &str,
        path: &str,
        headers: &Headers,
        body: Option<&[u8]>,
        timeout: Duration,
        has_warm_h2: bool,
    ) -> Option<RawResponse> {
        let host_lc = host.to_ascii_lowercase();
        let h3_port = self.target_h3_port(&host_lc, origin_port, crate::date::now())?;
        let pool_key = (host_lc.clone(), h3_port);
        let connect_timeout = timeout.min(Duration::from_secs(4));

        // Zero-stall Alt-Svc upgrade: if HTTP/2 is already warm and QUIC isn't open yet,
        // warm QUIC asynchronously while serving this burst over warm HTTP/2!
        if has_warm_h2 && !env_h3_force() && !self.has_live_session(&pool_key) {
            self.warm_up_background(host, &host_lc, h3_port, connect_timeout);
            return None;
        }

        let extra: Vec<(&str, &str)> = headers.iter().collect();

        for attempt in 0..2 {
            let (sess, was_reused) = self.get_or_connect_session(
                host,
                &host_lc,
                origin_port,
                h3_port,
                connect_timeout,
            )?;

            if debug_h3() && was_reused {
                eprintln!("[h3] mux H3 stream for {method} https://{authority}{path}");
            }

            match sess.request(method, scheme, authority, path, &extra, body, timeout) {
                Ok(resp) => {
                    // RFC 9114 §4.3: 421 Misdirected Request -> retry over a fresh TCP/H2 connection.
                    if resp.status == 421 {
                        if debug_h3() {
                            eprintln!("[h3] 421 Misdirected Request for https://{authority}{path}, falling back");
                        }
                        return None;
                    }
                    if debug_h3() {
                        eprintln!(
                            "[h3] OK HTTP/3 {} {method} https://{authority}{path} ({} bytes)",
                            resp.status,
                            resp.body.len()
                        );
                    }
                    return Some(to_raw_response(resp));
                }
                Err(e) => {
                    let dead = !sess.is_usable();
                    if dead {
                        self.evict_session(&pool_key, &sess);
                    }
                    if dead && was_reused && attempt == 0 {
                        if debug_h3() {
                            eprintln!("[h3] mux H3 session closed ({e}), retrying on fresh session");
                        }
                        continue;
                    }
                    if debug_h3() {
                        eprintln!(
                            "[h3] request {host}:{h3_port}{path} failed ({e}), falling back"
                        );
                    }
                    if !was_reused {
                        self.record_failure(&host_lc, origin_port);
                    }
                    return None;
                }
            }
        }
        None
    }

    /// Attempt a streaming HTTPS request over HTTP/3 (used by `Client::request_streaming` for
    /// YouTube/MSE video chunks, `fetch()` `Response.body`, SSE, and large downloads).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_request_streaming(
        &self,
        host: &str,
        origin_port: u16,
        method: &str,
        scheme: &str,
        authority: &str,
        path: &str,
        headers: &Headers,
        body: Option<&[u8]>,
        head_timeout: Duration,
    ) -> Option<(ResponseHead, H3BodyReader, H3StreamCancel)> {
        let host_lc = host.to_ascii_lowercase();
        let h3_port = self.target_h3_port(&host_lc, origin_port, crate::date::now())?;
        let pool_key = (host_lc.clone(), h3_port);
        let extra: Vec<(&str, &str)> = headers.iter().collect();
        let connect_timeout = head_timeout.min(Duration::from_secs(4));

        for attempt in 0..2 {
            let (sess, was_reused) = self.get_or_connect_session(
                host,
                &host_lc,
                origin_port,
                h3_port,
                connect_timeout,
            )?;

            match sess.request_streaming(method, scheme, authority, path, &extra, body, head_timeout)
            {
                Ok((head, reader, cancel)) => {
                    if head.status == 421 {
                        cancel.cancel();
                        return None;
                    }
                    if debug_h3() {
                        eprintln!(
                            "[h3] STREAM HTTP/3 {} {method} https://{authority}{path}",
                            head.status
                        );
                    }
                    let mut h = Headers::new();
                    for (k, v) in head.headers {
                        h.push(k, v);
                    }
                    return Some((
                        ResponseHead {
                            status: head.status,
                            reason: String::new(),
                            headers: h,
                            http11: false,
                        },
                        reader,
                        cancel,
                    ));
                }
                Err(e) => {
                    let dead = !sess.is_usable();
                    if dead {
                        self.evict_session(&pool_key, &sess);
                    }
                    if dead && was_reused && attempt == 0 {
                        if debug_h3() {
                            eprintln!(
                                "[h3] stream H3 session closed ({e}), retrying on fresh session"
                            );
                        }
                        continue;
                    }
                    if debug_h3() {
                        eprintln!(
                            "[h3] stream {host}:{h3_port}{path} failed ({e}), falling back"
                        );
                    }
                    if !was_reused {
                        self.record_failure(&host_lc, origin_port);
                    }
                    return None;
                }
            }
        }
        None
    }
}

fn connect_dual_stack(
    host: &str,
    h3_port: u16,
    remembered: Option<TransportParams>,
    connect_timeout: Duration,
) -> Option<Arc<H3Session>> {
    let candidates = resolve_candidates(host, h3_port);
    if candidates.is_empty() {
        return None;
    }
    let per_attempt = if candidates.len() > 1 {
        connect_timeout.min(Duration::from_secs(2))
    } else {
        connect_timeout
    };
    for (idx, peer) in candidates.iter().copied().enumerate() {
        match H3Session::connect_with_0rtt(
            peer,
            host,
            shared_quic_tls(),
            remembered.clone(),
            per_attempt,
        ) {
            Ok(s) => return Some(Arc::new(s)),
            Err(e) => {
                if debug_h3() {
                    eprintln!(
                        "[h3] connect {host}:{h3_port} ({peer}, attempt {}/{}) failed ({e})",
                        idx + 1,
                        candidates.len()
                    );
                }
            }
        }
    }
    None
}

fn to_raw_response(resp: slop_quic::H3Response) -> RawResponse {
    let mut headers = Headers::new();
    for (k, v) in resp.headers {
        headers.push(k, v);
    }
    RawResponse {
        status: resp.status,
        reason: String::new(),
        headers,
        body: resp.body,
        complete: true,
        reusable: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn alt_svc_parsing() {
        assert_eq!(
            parse_alt_svc(r#"h3=":443"; ma=86400, h3-29=":443"; ma=86400"#, "example.com"),
            AltSvcAction::UseH3 {
                port: 443,
                max_age: Duration::from_secs(86400),
            }
        );
        assert_eq!(
            parse_alt_svc(r#"h3-29=":443"; ma=3600, h3=":8443"; ma=600"#, "example.com"),
            AltSvcAction::UseH3 {
                port: 8443,
                max_age: Duration::from_secs(600),
            }
        );
        assert_eq!(parse_alt_svc("clear", "example.com"), AltSvcAction::Clear);
        assert_eq!(
            parse_alt_svc(r#"h3="other.example:443"; ma=600"#, "example.com"),
            AltSvcAction::None
        );
        assert_eq!(
            parse_alt_svc(r#"h3="example.com:443"; ma=600"#, "example.com"),
            AltSvcAction::UseH3 {
                port: 443,
                max_age: Duration::from_secs(600),
            }
        );
    }

    #[test]
    fn alt_svc_tsv_persistence_roundtrip() {
        let pool = H3Pool::default();
        let now = 1_700_000_000i64;
        let mut h = Headers::new();
        h.push("Alt-Svc", r#"h3=":443"; ma=86400"#);
        assert!(pool.note_alt_svc("www.youtube.com", 443, &h, now));
        // Repeating the same advertisement within an hour should not trigger redundant disk writes.
        assert!(!pool.note_alt_svc("www.youtube.com", 443, &h, now + 60));

        let tsv = pool.to_tsv(now);
        assert!(tsv.contains("www.youtube.com\t443\t443\t1700086460"), "got: {tsv:?}");

        let pool2 = H3Pool::default();
        pool2.load_tsv(&tsv, now + 100);
        assert_eq!(pool2.target_h3_port("www.youtube.com", 443, now + 100), Some(443));
        // Expired entries are ignored.
        assert_eq!(
            pool2.target_h3_port("www.youtube.com", 443, now + 90_000),
            None
        );
    }

    #[test]
    fn client_alt_svc_file_persists_sealed_across_restarts() {
        let dir = std::env::temp_dir().join(format!("slop-altsvc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("altsvc.tsv");

        let c1 = crate::Client::new().with_alt_svc_file(&path);
        let mut h = Headers::new();
        h.push("Alt-Svc", r#"h3=":443"; ma=86400"#);
        let now = crate::date::now();
        assert!(c1.h3.note_alt_svc("www.cloudflare.com", 443, &h, now));
        c1.persist_alt_svc(now);

        let raw = std::fs::read_to_string(&path).expect("sealed altsvc file created");
        assert!(raw.starts_with("SLOPV1\n"), "expected sealed vault file, got {raw:?}");

        let c2 = crate::Client::new().with_alt_svc_file(&path);
        assert_eq!(
            c2.h3.target_h3_port("www.cloudflare.com", 443, now + 10),
            Some(443)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn live_client_alt_svc_upgrade_and_h3_reuse() {
        let client = crate::Client::new();
        let home = slop_url::Url::parse("https://www.cloudflare.com/").unwrap();
        let trace = slop_url::Url::parse("https://www.cloudflare.com/cdn-cgi/trace").unwrap();
        let mut opts = crate::RequestOptions::default();
        opts.cache = crate::CacheMode::NoStore;

        // 1st request: HTTP/2 -> learns Alt-Svc: h3=":443"
        let r1 = client.get_with(&home, &opts).expect("1st GET");
        assert!(r1.status < 400, "unexpected status {}", r1.status);
        eprintln!("[live_client] 1st alt-svc={:?}", r1.headers.get("alt-svc"));

        // Close idle H2 so next request upgrades immediately (simulates 2nd visit / persisted Alt-Svc)
        // OR wait briefly for background warmup!
        client.close_idle_connections();
        let r2 = client.get_with(&trace, &opts).expect("2nd GET");
        assert_eq!(r2.status, 200);
        let b2 = String::from_utf8_lossy(&r2.body);
        eprintln!("[live_client] 2nd trace:\n{b2}");
        assert!(
            b2.contains("http=http/3"),
            "expected automatic Alt-Svc upgrade to http=http/3, got:\n{b2}"
        );

        // 3rd request: streaming over the SAME multiplexed HTTP/3 session!
        let mut stream_req = crate::Request::get(&trace);
        stream_req.options.cache = crate::CacheMode::NoStore;
        let mut sr = client
            .request_streaming(&stream_req)
            .expect("streaming H3 GET");
        assert_eq!(sr.status, 200);
        let mut sbody = String::new();
        sr.read_to_string(&mut sbody).expect("read streaming body");
        assert!(
            sbody.contains("http=http/3"),
            "expected streaming HTTP/3 response, got:\n{sbody}"
        );
    }

    #[test]
    #[ignore]
    fn live_h2_vs_h3_benchmark() {
        let trace_url = slop_url::Url::parse("https://www.cloudflare.com/cdn-cgi/trace").unwrap();
        let big_url = slop_url::Url::parse("https://speed.cloudflare.com/__down?bytes=5000000").unwrap();
        // Warm OS DNS resolver before timing so both protocols face identical DNS state.
        let _ = ("www.cloudflare.com", 443u16).to_socket_addrs();
        let _ = ("speed.cloudflare.com", 443u16).to_socket_addrs();

        for (round, label, use_h3) in [
            (1, "HTTP/2", false),
            (1, "HTTP/3", true),
            (2, "HTTP/3", true),
            (2, "HTTP/2", false),
        ] {
            let mut client = crate::Client::new();
            client.http3 = use_h3;
            let mut opts = crate::RequestOptions::default();
            opts.cache = crate::CacheMode::NoStore;

            if use_h3 {
                // Seed Alt-Svc as a warm profile would have.
                let mut h = Headers::new();
                h.push("Alt-Svc", r#"h3=":443"; ma=86400"#);
                let now = crate::date::now();
                client.h3.note_alt_svc("www.cloudflare.com", 443, &h, now);
                client.h3.note_alt_svc("speed.cloudflare.com", 443, &h, now);
            }

            // 1. Cold first request (handshake + TTFB)
            let t_cold = Instant::now();
            let r0 = client.get_with(&trace_url, &opts).expect("cold GET");
            assert_eq!(r0.status, 200);
            let d_cold = t_cold.elapsed();

            // 2. 16 concurrent multiplexed requests on warm connection
            let c_arc = Arc::new(client);
            let t_par = Instant::now();
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let c = c_arc.clone();
                    let u = trace_url.clone();
                    let o = opts.clone();
                    std::thread::spawn(move || {
                        let r = c.get_with(&u, &o).expect("par GET");
                        assert_eq!(r.status, 200);
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            let d_par = t_par.elapsed();

            // 3. 16 concurrent streaming requests (H3 mux vs H1 per-request!)
            let t_spar = Instant::now();
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let c = c_arc.clone();
                    let u = trace_url.clone();
                    std::thread::spawn(move || {
                        let mut req = crate::Request::get(&u);
                        req.options.cache = crate::CacheMode::NoStore;
                        let mut sr = c.request_streaming(&req).expect("par stream");
                        assert_eq!(sr.status, 200);
                        let mut s = String::new();
                        sr.read_to_string(&mut s).unwrap();
                        assert!(!s.is_empty());
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            let d_spar = t_spar.elapsed();

            // 4. 5 MB streaming download throughput
            let t_big = Instant::now();
            let mut req = crate::Request::get(&big_url);
            req.options.cache = crate::CacheMode::NoStore;
            let mut sr = c_arc.request_streaming(&req).expect("5MB stream");
            assert_eq!(sr.status, 200);
            let mut total = 0usize;
            let mut buf = [0u8; 32768];
            loop {
                let n = sr.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                total += n;
            }
            let d_big = t_big.elapsed();
            assert_eq!(total, 5_000_000);
            let mbps = (total as f64 * 8.0) / (d_big.as_secs_f64() * 1_000_000.0);

            eprintln!(
                "[bench r{round} {label}] cold_1st={d_cold:?}  16x_par_get={d_par:?}  16x_par_stream={d_spar:?}  5MB_stream={d_big:?} ({mbps:.1} Mbps)"
            );
        }
    }
}
