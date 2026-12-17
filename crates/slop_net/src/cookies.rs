//! An in-memory cookie jar after RFC 6265 and RFC 6265bis (cookie prefixes,
//! "leave secure cookies alone", 400-day lifetime cap, Secure-first eviction,
//! Schemeful `SameSite`, and CHIPS `Partitioned` cookies).
//!
//! `SameSite` is enforced from the [`Context`] a request is made in: a
//! cookie without the attribute counts as `Lax`, with Chrome's "Lax + POST"
//! grace for cookies younger than two minutes.

use slop_url::Url;
use std::cmp::Reverse;
use std::collections::HashMap;

const MAX_NAME_VALUE: usize = 4096;
const MAX_ATTRIBUTE: usize = 1024;
const MAX_PER_DOMAIN: usize = 180;
const MAX_COOKIES: usize = 3000;
const MAX_LIFETIME: i64 = 400 * 86_400;
/// Sites holding at most this many cookies keep their `Secure` cookies
/// protected during global eviction while heavier flooding sites are pruned.
const GLOBAL_EVICT_FAIR_SHARE: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SameSite {
    Unset,
    None,
    Lax,
    Strict,
}

/// How a request relates to the site that makes it (RFC 6265bis §5.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Context {
    /// Made by a page of the same schemeful site, or by the user (the address bar).
    pub same_site: bool,
    /// A top-level navigation (a link, a form, `location`), not a subresource.
    pub navigation: bool,
    /// GET or HEAD.
    pub safe_method: bool,
    /// Schemeful top-level site (`"https://example.com"`) for CHIPS `Partitioned` cookies.
    pub partition_site: Option<String>,
}

impl Context {
    #[cfg(test)]
    pub const SAME_SITE: Context = Context {
        same_site: true,
        navigation: true,
        safe_method: true,
        partition_site: None,
    };

    pub fn same_site_for(url: &Url) -> Self {
        Context {
            same_site: true,
            navigation: true,
            safe_method: true,
            partition_site: schemeful_site_string(url),
        }
    }

    /// Whether a cookie with this `SameSite` goes out (set at `set_at`).
    fn sends(&self, same_site: SameSite, set_at: i64, now: i64) -> bool {
        if self.same_site {
            return true;
        }
        match same_site {
            SameSite::None => true,
            SameSite::Strict => false,
            SameSite::Lax => self.navigation && self.safe_method,
            // Lax by default, but a fresh cookie still goes with a cross-site
            // POST navigation (single sign-on flows rely on it).
            SameSite::Unset => self.navigation && (self.safe_method || now - set_at < 120),
        }
    }
}

/// The site of a host: its registrable domain (or the host itself, for an
/// IP address or a name that is a public suffix).
pub(crate) fn site(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if is_ip_address(&host) || host.starts_with('[') {
        return host;
    }
    let labels: Vec<&str> = host.split('.').collect();
    for start in (0..labels.len()).rev() {
        let candidate = labels[start..].join(".");
        if !is_public_suffix(&candidate) {
            return candidate;
        }
    }
    host
}

/// Schemeful site tuple `(scheme, registrable_domain)` per RFC 6265bis §5.2.
/// WebSocket schemes are normalized (`ws` -> `http`, `wss` -> `https`).
pub(crate) fn schemeful_site(url: &Url) -> Option<(&'static str, String)> {
    let scheme = match url.scheme() {
        "http" | "ws" => "http",
        "https" | "wss" => "https",
        _ => return None,
    };
    let host = url.host()?;
    if host.is_empty() {
        return None;
    }
    Some((scheme, site(host)))
}

/// Canonical string form of [`schemeful_site`], e.g. `"https://example.com"`.
pub(crate) fn schemeful_site_string(url: &Url) -> Option<String> {
    let (scheme, reg) = schemeful_site(url)?;
    Some(format!("{scheme}://{reg}"))
}

#[derive(Clone, Debug)]
pub(crate) struct Cookie {
    pub name: String,
    pub value: String,
    /// Lower case, no leading dot.
    pub domain: String,
    /// Only sent to exactly `domain` (no `Domain` attribute was given).
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: SameSite,
    /// Whether the `Partitioned` (CHIPS) attribute was present on `Set-Cookie`.
    pub partitioned: bool,
    /// Top-level schemeful site key when `Partitioned` is active (`None` for unpartitioned cookies).
    pub partition_site: Option<String>,
    /// Unix seconds; `None` for a session cookie.
    pub expires: Option<i64>,
    /// When it was last set (Unix seconds), for the Lax + POST grace.
    set_at: i64,
    /// Order of creation, kept when a cookie is replaced.
    creation: u64,
}

#[derive(Default)]
pub(crate) struct CookieJar {
    cookies: Vec<Cookie>,
    counter: u64,
}

impl CookieJar {
    /// Handle one `Set-Cookie` value received for `url`. `from_http` is false
    /// for cookies set through a script API (`document.cookie`), which may not
    /// create or touch `HttpOnly` cookies. Returns true if persistent cookies changed.
    pub fn set(&mut self, url: &Url, header: &str, from_http: bool, now: i64) -> bool {
        self.set_in(url, header, from_http, now, &Context::same_site_for(url))
    }

    /// [`CookieJar::set`] for a response to a request made in `context`:
    /// a cross-site subresource cannot set a same-site cookie.
    /// Returns true if the set of persistent cookies changed.
    pub fn set_in(&mut self, url: &Url, header: &str, from_http: bool, now: i64, context: &Context) -> bool {
        let Some(host) = cookie_host(url) else { return false };
        let secure_origin = is_secure_origin(url);
        let Some((mut cookie, domain_attr)) = parse_set_cookie(header, now) else { return false };
        if !context.same_site && !context.navigation && cookie.same_site != SameSite::None {
            return false;
        }
        // `SameSite=None` is only for Secure cookies (6265bis 5.6, step 18).
        if cookie.same_site == SameSite::None && !cookie.secure {
            return false;
        }
        // CHIPS: `Partitioned` cookies MUST have the `Secure` attribute.
        if cookie.partitioned {
            if !cookie.secure {
                return false;
            }
            cookie.partition_site = context.partition_site.clone().or_else(|| schemeful_site_string(url));
        }

        let has_domain_attr = domain_attr.is_some();
        match domain_attr {
            None => {
                cookie.host_only = true;
                cookie.domain = host.clone();
            }
            Some(domain) => {
                // RFC 6265bis §5.2.3: reject `Domain=.`, `Domain=..foo`, and IP-literal `Domain=`.
                if domain.is_empty() || domain.starts_with('.') || domain.contains("..") || is_ip_address(&domain) {
                    return false;
                }
                if is_public_suffix(domain.trim_end_matches('.')) {
                    // A site that *is* a public suffix may still set a cookie for itself.
                    if domain != host {
                        return false;
                    }
                    cookie.host_only = true;
                } else if !domain_match(&host, &domain) {
                    return false;
                }
                cookie.domain = domain;
            }
        }
        // RFC 6265bis: `__Host-` and `__Host-Http-` require an explicit `Path=/` attribute
        // (not merely a default path of `/` from a single-segment URL) and no `Domain` attribute.
        let explicit_root_path = cookie.path == "/";
        if cookie.path.is_empty() {
            cookie.path = default_path(url.path());
        }
        if cookie.secure && !secure_origin {
            return false;
        }
        if cookie.http_only && !from_http {
            return false;
        }
        let name = cookie.name.to_ascii_lowercase();
        if name.starts_with("__secure-") && !cookie.secure {
            return false;
        }
        if name.starts_with("__host-") && !(cookie.secure && !has_domain_attr && cookie.host_only && explicit_root_path) {
            return false;
        }
        if name.starts_with("__http-") && !(cookie.secure && cookie.http_only && from_http) {
            return false;
        }
        if name.starts_with("__host-http-")
            && !(cookie.secure && cookie.http_only && from_http && !has_domain_attr && cookie.host_only && explicit_root_path)
        {
            return false;
        }
        // An insecure origin must not shadow or overwrite a Secure cookie.
        if !secure_origin
            && self.cookies.iter().any(|c| {
                c.secure
                    && c.name == cookie.name
                    && c.partition_site == cookie.partition_site
                    && (domain_match(&c.domain, &cookie.domain) || domain_match(&cookie.domain, &c.domain))
                    && path_match(&cookie.path, &c.path)
            })
        {
            return false;
        }

        let mut removed_persistent = false;
        let same = |c: &Cookie| {
            c.name == cookie.name
                && c.domain == cookie.domain
                && c.host_only == cookie.host_only
                && c.path == cookie.path
                && c.partition_site == cookie.partition_site
        };
        if let Some(index) = self.cookies.iter().position(same) {
            if self.cookies[index].http_only && !from_http {
                return false;
            }
            removed_persistent = self.cookies[index].expires.is_some();
            cookie.creation = self.cookies[index].creation;
            self.cookies.remove(index);
        } else {
            self.counter += 1;
            cookie.creation = self.counter;
        }
        if cookie.expires.is_some_and(|e| e <= now) {
            return removed_persistent; // that was a deletion
        }
        let added_persistent = cookie.expires.is_some();
        self.cookies.push(cookie);
        self.evict(now);
        removed_persistent || added_persistent
    }

    /// The value of the `Cookie` header for a request to `url`; empty if no
    /// cookie applies. Script APIs pass `include_http_only = false`.
    pub fn header_for(&mut self, url: &Url, include_http_only: bool, now: i64) -> String {
        self.header_in(url, include_http_only, now, &Context::same_site_for(url))
    }

    /// [`CookieJar::header_for`] for a request made in `context`.
    pub fn header_in(&mut self, url: &Url, include_http_only: bool, now: i64, context: &Context) -> String {
        let Some(host) = cookie_host(url) else { return String::new() };
        let secure = is_secure_origin(url);
        let path = if url.path().is_empty() { "/" } else { url.path() };
        self.cookies.retain(|c| !c.expires.is_some_and(|e| e <= now));
        let mut matching: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| if c.host_only { c.domain == host } else { domain_match(&host, &c.domain) })
            .filter(|c| path_match(path, &c.path))
            .filter(|c| secure || !c.secure)
            .filter(|c| include_http_only || !c.http_only)
            .filter(|c| c.partition_site.is_none() || c.partition_site == context.partition_site)
            .filter(|c| context.sends(c.same_site, c.set_at, now))
            .collect();
        matching.sort_by(|a, b| b.path.len().cmp(&a.path.len()).then(a.creation.cmp(&b.creation)));
        let pairs: Vec<String> = matching
            .iter()
            .map(|c| if c.name.is_empty() { c.value.clone() } else { format!("{}={}", c.name, c.value) })
            .collect();
        pairs.join("; ")
    }

    pub fn clear(&mut self) {
        self.cookies.clear();
    }

    /// Serialize all non-expired persistent cookies to a TSV document.
    pub fn to_tsv(&self, now: i64) -> String {
        let mut out = String::from("# slopbrowse cookies v1\n");
        for c in &self.cookies {
            let Some(expires) = c.expires.filter(|&e| e > now) else { continue };
            let ss = match c.same_site {
                SameSite::Unset => "unset",
                SameSite::None => "none",
                SameSite::Lax => "lax",
                SameSite::Strict => "strict",
            };
            out.push_str(&escape_tsv(&c.domain));
            out.push('\t');
            out.push(if c.host_only { '1' } else { '0' });
            out.push('\t');
            out.push_str(&escape_tsv(&c.path));
            out.push('\t');
            out.push(if c.secure { '1' } else { '0' });
            out.push('\t');
            out.push(if c.http_only { '1' } else { '0' });
            out.push('\t');
            out.push_str(ss);
            out.push('\t');
            out.push_str(&expires.to_string());
            out.push('\t');
            out.push_str(&c.set_at.to_string());
            out.push('\t');
            out.push_str(&escape_tsv(&c.name));
            out.push('\t');
            out.push_str(&escape_tsv(&c.value));
            if let Some(partition) = &c.partition_site {
                out.push('\t');
                out.push_str(&escape_tsv(partition));
            }
            out.push('\n');
        }
        out
    }

    /// Load persistent cookies from a TSV document produced by [`CookieJar::to_tsv`].
    /// Expired or malformed lines are skipped.
    pub fn load_tsv(&mut self, data: &str, now: i64) {
        for line in data.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() != 10 && parts.len() != 11 {
                continue;
            }
            let Ok(expires) = parts[6].parse::<i64>() else { continue };
            if expires <= now {
                continue;
            }
            let set_at = parts[7].parse::<i64>().unwrap_or(now);
            let same_site = match parts[5] {
                "none" => SameSite::None,
                "lax" => SameSite::Lax,
                "strict" => SameSite::Strict,
                _ => SameSite::Unset,
            };
            let domain = unescape_tsv(parts[0]).to_ascii_lowercase();
            let path = unescape_tsv(parts[2]);
            let name = unescape_tsv(parts[8]);
            let value = unescape_tsv(parts[9]);
            let partition_site = parts
                .get(10)
                .map(|p| unescape_tsv(p))
                .filter(|p| !p.is_empty());
            if domain.is_empty() || path.is_empty() {
                continue;
            }
            let host_only = parts[1] == "1";
            let secure = parts[3] == "1";
            let http_only = parts[4] == "1";
            if partition_site.is_some() && !secure {
                continue;
            }
            let same = |c: &Cookie| {
                c.name == name
                    && c.domain == domain
                    && c.host_only == host_only
                    && c.path == path
                    && c.partition_site == partition_site
            };
            if let Some(index) = self.cookies.iter().position(same) {
                self.cookies.remove(index);
            }
            self.counter += 1;
            self.cookies.push(Cookie {
                name,
                value,
                domain,
                host_only,
                path,
                secure,
                http_only,
                same_site,
                partitioned: partition_site.is_some(),
                partition_site,
                expires: Some(expires),
                set_at,
                creation: self.counter,
            });
            self.evict(now);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    /// RFC 6265bis §5.4 eviction:
    /// 1. Always drop expired cookies first.
    /// 2. Per-domain overflow (`> MAX_PER_DOMAIN`): drop non-`Secure` before
    ///    `Secure`, non-`HttpOnly` before `HttpOnly`, then oldest `creation`.
    /// 3. Global overflow (`> MAX_COOKIES`): drop from the heaviest flooding
    ///    site(s)/domain(s) (non-`Secure` first, then oldest) so an attacker
    ///    flooding `evil1.com..evil20.com` or `sub1..20.evil.com` can never
    ///    evict another domain's long-lived `Secure` session cookies.
    fn evict(&mut self, now: i64) {
        let Some(domain) = self.cookies.last().map(|c| c.domain.clone()) else { return };
        let in_domain = self.cookies.iter().filter(|c| c.domain == domain).count();
        if in_domain <= MAX_PER_DOMAIN && self.cookies.len() <= MAX_COOKIES {
            return;
        }
        // Step 1: always drop expired cookies first.
        self.cookies.retain(|c| !c.expires.is_some_and(|e| e <= now));

        // Step 2: per-domain cap (non-Secure before Secure, non-HttpOnly before HttpOnly, oldest first).
        let mut in_domain = self.cookies.iter().filter(|c| c.domain == domain).count();
        while in_domain > MAX_PER_DOMAIN {
            let victim = self
                .cookies
                .iter()
                .enumerate()
                .filter(|(_, c)| c.domain == domain)
                .min_by_key(|(_, c)| (c.secure, c.http_only, c.creation));
            let Some((index, _)) = victim else { break };
            self.cookies.remove(index);
            in_domain -= 1;
        }

        // Step 3: global cap — evict from the site(s)/domain(s) holding the most cookies,
        // protecting low-count sites' Secure cookies from cross-site flooding DoS.
        while self.cookies.len() > MAX_COOKIES {
            let mut domain_counts: HashMap<&str, usize> = HashMap::new();
            let mut site_counts: HashMap<String, usize> = HashMap::new();
            for c in &self.cookies {
                *domain_counts.entry(c.domain.as_str()).or_insert(0) += 1;
                *site_counts.entry(site(&c.domain)).or_insert(0) += 1;
            }
            let victim = self
                .cookies
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| {
                    let s_count = site_counts.get(&site(&c.domain)).copied().unwrap_or(1);
                    let d_count = domain_counts.get(c.domain.as_str()).copied().unwrap_or(1);
                    let protected_secure = c.secure && s_count <= GLOBAL_EVICT_FAIR_SHARE;
                    (protected_secure, Reverse(s_count), Reverse(d_count), c.secure, c.http_only, c.creation)
                })
                .map(|(i, _)| i);
            let Some(index) = victim else { break };
            self.cookies.remove(index);
        }
    }
}

fn escape_tsv(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_tsv(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Whether `url` has a potentially trustworthy origin (W3C Secure Contexts §3.2 /
/// RFC 6265bis) for `Secure` cookies and cookie prefixes.
fn is_secure_origin(url: &Url) -> bool {
    match url.scheme() {
        "https" | "wss" => true,
        "http" | "ws" => {
            let Some(raw_host) = url.host() else { return false };
            let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
            let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(&host);
            host == "localhost"
                || host.ends_with(".localhost")
                || bare.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
                || bare.parse::<std::net::Ipv6Addr>().is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

/// The canonical host of an http(s) URL, or `None` if cookies do not apply.
/// Preserves trailing dots per RFC 6265bis §5.2.3.
fn cookie_host(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host()?.to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Parse a `Set-Cookie` value (RFC 6265bis §5.6). `domain` and `path` are left
/// empty when the attribute is missing; the caller fills in the defaults.
/// Returns `(cookie, domain_attr)` where `domain_attr` is `Some(...)` if a
/// non-empty `Domain` attribute was present.
fn parse_set_cookie(header: &str, now: i64) -> Option<(Cookie, Option<String>)> {
    if header.chars().any(|c| (c.is_ascii_control() && c != '\t') || c == '\u{7f}') {
        return None;
    }
    let trim = |s: &str| s.trim_matches([' ', '\t']).to_string();
    let mut parts = header.split(';');
    let pair = parts.next()?;
    let (name, value) = match pair.split_once('=') {
        Some((name, value)) => (trim(name), trim(value)),
        None => (String::new(), trim(pair)),
    };
    if (name.is_empty() && value.is_empty()) || name.len() + value.len() > MAX_NAME_VALUE {
        return None;
    }
    // RFC 6265bis §5.6: reject nameless cookies whose value starts with a
    // forbidden cookie prefix (case-insensitive). Nameless cookies whose value
    // contains `=` (e.g. `=test=2`, `===test=2b`) are valid per RFC 6265bis.
    if name.is_empty() {
        let lower_val = value.to_ascii_lowercase();
        if lower_val.starts_with("__secure-")
            || lower_val.starts_with("__host-")
            || lower_val.starts_with("__http-")
            || lower_val.starts_with("__host-http-")
        {
            return None;
        }
    }

    let mut cookie = Cookie {
        name,
        value,
        domain: String::new(),
        host_only: false,
        path: String::new(),
        secure: false,
        http_only: false,
        same_site: SameSite::Unset,
        partitioned: false,
        partition_site: None,
        expires: None,
        set_at: now,
        creation: 0,
    };
    let mut domain_attr: Option<String> = None;
    let mut expires = None;
    let mut max_age = None;
    for attribute in parts {
        let (key, value) = match attribute.split_once('=') {
            Some((key, value)) => (trim(key), trim(value)),
            None => (trim(attribute), String::new()),
        };
        if value.len() > MAX_ATTRIBUTE {
            continue;
        }
        match key.to_ascii_lowercase().as_str() {
            "expires" => {
                if let Some(time) = crate::date::parse(&value) {
                    expires = Some(time);
                }
            }
            "max-age" => {
                let digits = value.strip_prefix('-').unwrap_or(&value);
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    // Out of range only happens for absurdly large numbers.
                    let seconds = value.parse::<i64>().unwrap_or(if value.starts_with('-') { 0 } else { i64::MAX });
                    max_age = Some(seconds);
                }
            }
            "domain" => {
                // RFC 6265bis §5.2.3: ignore empty `Domain=`, strip at most one
                // leading dot, and do not strip trailing dots.
                if !value.is_empty() {
                    let domain = value.strip_prefix('.').unwrap_or(&value).to_ascii_lowercase();
                    domain_attr = Some(domain);
                }
            }
            "path" => {
                cookie.path = if value.starts_with('/') { value } else { String::new() };
            }
            "secure" => cookie.secure = true,
            "httponly" => cookie.http_only = true,
            "partitioned" => cookie.partitioned = true,
            "samesite" => {
                cookie.same_site = match value.to_ascii_lowercase().as_str() {
                    "none" => SameSite::None,
                    "strict" => SameSite::Strict,
                    "lax" => SameSite::Lax,
                    _ => SameSite::Unset,
                }
            }
            _ => {}
        }
    }
    // Winning Path attribute must be ASCII (URL path segments are ASCII).
    if !cookie.path.is_ascii() {
        return None;
    }
    // Max-Age wins over Expires.
    let limit = now.saturating_add(MAX_LIFETIME);
    cookie.expires = match (max_age, expires) {
        (Some(seconds), _) if seconds <= 0 => Some(i64::MIN),
        (Some(seconds), _) => Some(now.saturating_add(seconds).min(limit)),
        (None, Some(time)) => Some(time.min(limit)),
        (None, None) => None,
    };
    Some((cookie, domain_attr))
}

fn is_ip_address(host: &str) -> bool {
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    host.starts_with('[')
        || bare.parse::<std::net::Ipv4Addr>().is_ok()
        || bare.parse::<std::net::Ipv6Addr>().is_ok()
}

/// RFC 6265 §5.1.3: `host` is `domain` or a subdomain of it.
fn domain_match(host: &str, domain: &str) -> bool {
    if host == domain {
        return true;
    }
    !domain.is_empty()
        && !is_ip_address(host)
        && host.strip_suffix(domain).is_some_and(|rest| rest.ends_with('.'))
}

/// RFC 6265 §5.1.4.
fn path_match(request_path: &str, cookie_path: &str) -> bool {
    match request_path.strip_prefix(cookie_path) {
        Some(rest) => rest.is_empty() || cookie_path.ends_with('/') || rest.starts_with('/'),
        None => false,
    }
}

/// RFC 6265 §5.1.4: the directory of the request path.
fn default_path(request_path: &str) -> String {
    if !request_path.starts_with('/') {
        return "/".into();
    }
    match request_path.rfind('/') {
        Some(0) | None => "/".into(),
        Some(last) => request_path[..last].to_string(),
    }
}

/// Delegate to the embedded Public Suffix List (`psl.rs`).
pub(crate) fn is_public_suffix(domain: &str) -> bool {
    crate::psl::is_public_suffix(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn jar_with(origin: &str, cookies: &[&str]) -> CookieJar {
        let mut jar = CookieJar::default();
        for cookie in cookies {
            jar.set(&url(origin), cookie, true, NOW);
        }
        jar
    }

    fn sent(jar: &mut CookieJar, to: &str) -> String {
        jar.header_for(&url(to), true, NOW)
    }

    #[test]
    fn host_only_and_domain_cookies() {
        let mut jar = jar_with("http://www.example.org/", &["host=1", "wide=2; Domain=example.org", "dot=3; Domain=.Example.ORG"]);
        assert_eq!(sent(&mut jar, "http://www.example.org/"), "host=1; wide=2; dot=3");
        assert_eq!(sent(&mut jar, "http://example.org/"), "wide=2; dot=3");
        assert_eq!(sent(&mut jar, "http://other.example.org/x"), "wide=2; dot=3");
        assert_eq!(sent(&mut jar, "http://sub.www.example.org/"), "wide=2; dot=3");
        assert_eq!(sent(&mut jar, "http://badexample.org/"), "");
        assert_eq!(sent(&mut jar, "http://example.com/"), "");
    }

    #[test]
    fn foreign_and_public_suffix_domains_are_rejected() {
        let mut jar = jar_with(
            "http://www.example.co.uk/",
            &["a=1; Domain=other.co.uk", "b=2; Domain=co.uk", "c=3; Domain=uk", "d=4; Domain=sub.www.example.co.uk", "e=5; Domain=example.co.uk"],
        );
        assert_eq!(sent(&mut jar, "http://www.example.co.uk/"), "e=5");
        assert_eq!(jar.len(), 1);
        // A host that is itself a "public suffix" gets a host-only cookie.
        let mut jar = jar_with("http://localhost:8080/", &["a=1; Domain=localhost"]);
        assert_eq!(sent(&mut jar, "http://localhost/"), "a=1");
        // IP-literal Domain= attributes are rejected (RFC 6265bis §5.2.3); host-only cookies work.
        let mut jar = jar_with("http://127.0.0.1/", &["a=1; Domain=0.0.1", "b=2; Domain=127.0.0.1", "c=3"]);
        assert_eq!(sent(&mut jar, "http://127.0.0.1/"), "c=3");
        assert!(is_public_suffix("com") && is_public_suffix("com.au") && is_public_suffix("github.io"));
        assert!(!is_public_suffix("example.com") && !is_public_suffix("wikipedia.org") && !is_public_suffix("me.uk.example"));
    }

    #[test]
    fn paths() {
        let mut jar = jar_with("http://example.org/shop/cart/view", &["default=1", "root=2; Path=/", "deep=3; Path=/shop/cart/view/x", "bad=4; Path=nope"]);
        assert_eq!(sent(&mut jar, "http://example.org/shop/cart/other"), "default=1; bad=4; root=2");
        assert_eq!(sent(&mut jar, "http://example.org/shop/cart"), "default=1; bad=4; root=2");
        assert_eq!(sent(&mut jar, "http://example.org/shop/cartoon"), "root=2");
        assert_eq!(sent(&mut jar, "http://example.org/shop/cart/view/x/y"), "deep=3; default=1; bad=4; root=2");
        assert_eq!(sent(&mut jar, "http://example.org"), "root=2");
        assert_eq!(default_path("/"), "/");
        assert_eq!(default_path("/a"), "/");
        assert_eq!(default_path("/a/b"), "/a");
        assert_eq!(default_path(""), "/");
    }

    #[test]
    fn expiry_replace_and_delete() {
        let mut jar = jar_with("http://example.org/", &["a=1", "b=2; Max-Age=60", "c=3; Expires=Wed, 21 Oct 2015 07:28:00 GMT", "d=4; Max-Age=0"]);
        assert_eq!(sent(&mut jar, "http://example.org/"), "a=1; b=2");
        assert_eq!(jar.header_for(&url("http://example.org/"), true, NOW + 61), "a=1");
        // Replacing keeps the creation order; Max-Age beats Expires.
        let mut jar = jar_with("http://example.org/", &["a=1", "b=2", "a=changed; Max-Age=10; Expires=Wed, 21 Oct 2015 07:28:00 GMT"]);
        assert_eq!(sent(&mut jar, "http://example.org/"), "a=changed; b=2");
        jar.set(&url("http://example.org/"), "a=; Expires=Thu, 01 Jan 1970 00:00:00 GMT", true, NOW);
        assert_eq!(sent(&mut jar, "http://example.org/"), "b=2");
        jar.set(&url("http://example.org/"), "b=x; Max-Age=-1", true, NOW);
        assert_eq!(jar.len(), 0);
        // A different path is a different cookie.
        let mut jar = jar_with("http://example.org/", &["a=1", "a=2; Path=/x"]);
        assert_eq!(sent(&mut jar, "http://example.org/x"), "a=2; a=1");
    }

    #[test]
    fn secure_and_http_only() {
        let mut jar = jar_with("https://example.org/", &["s=1; Secure", "h=2; HttpOnly", "p=3"]);
        assert_eq!(sent(&mut jar, "https://example.org/"), "s=1; h=2; p=3");
        assert_eq!(sent(&mut jar, "http://example.org/"), "h=2; p=3");
        assert_eq!(jar.header_for(&url("https://example.org/"), false, NOW), "s=1; p=3");
        // Scripts can neither create nor overwrite HttpOnly cookies.
        jar.set(&url("https://example.org/"), "h=evil", false, NOW);
        jar.set(&url("https://example.org/"), "new=1; HttpOnly", false, NOW);
        jar.set(&url("https://example.org/"), "p=script", false, NOW);
        assert_eq!(sent(&mut jar, "https://example.org/"), "s=1; h=2; p=script");
        // Plain http can neither set Secure cookies nor clobber them.
        jar.set(&url("http://example.org/"), "s=evil", true, NOW);
        jar.set(&url("http://example.org/"), "t=1; Secure", true, NOW);
        assert_eq!(sent(&mut jar, "https://example.org/"), "s=1; h=2; p=script");
    }

    #[test]
    fn prefixes() {
        let mut jar = jar_with(
            "https://www.example.org/dir/",
            &["__Secure-a=1", "__Secure-b=2; Secure", "__Host-c=3; Secure", "__Host-d=4; Secure; Path=/", "__Host-e=5; Secure; Path=/; Domain=example.org"],
        );
        assert_eq!(sent(&mut jar, "https://www.example.org/dir/"), "__Secure-b=2; __Host-d=4");
    }

    #[test]
    fn odd_syntax() {
        let mut jar = jar_with(
            "http://example.org/",
            &["  spaced = out ; Path=/", "flag", "=", "", "q=\"quoted\"", "eq=a=b", "bad\u{1}=x", "x=1; Max-Age=abc; Expires=nonsense; SameSite=Lax; Unknown"],
        );
        assert_eq!(sent(&mut jar, "http://example.org/"), "spaced=out; flag; q=\"quoted\"; eq=a=b; x=1");
        assert_eq!(jar.cookies.last().unwrap().same_site, SameSite::Lax);
        assert!(jar.cookies.last().unwrap().expires.is_none());
        let huge = format!("big={}", "x".repeat(5000));
        jar.set(&url("http://example.org/"), &huge, true, NOW);
        assert_eq!(jar.len(), 5);
        // Not for file: and friends.
        jar.set(&url("file:///tmp/x.html"), "f=1", true, NOW);
        assert_eq!(jar.len(), 5);
    }

    #[test]
    fn limits() {
        let mut jar = CookieJar::default();
        for i in 0..MAX_PER_DOMAIN + 20 {
            jar.set(&url("http://example.org/"), &format!("c{i}=v"), true, NOW);
        }
        assert_eq!(jar.len(), MAX_PER_DOMAIN);
        assert!(sent(&mut jar, "http://example.org/").starts_with("c20=v; c21=v"));
        // Lifetimes are capped at 400 days.
        jar.clear();
        jar.set(&url("http://example.org/"), "long=1; Max-Age=99999999999999999999", true, NOW);
        assert_eq!(jar.cookies[0].expires, Some(NOW + MAX_LIFETIME));
    }

    #[test]
    fn same_site_cookies_stay_on_their_site() {
        assert_eq!(site("www.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(site("a.b.example.com"), "example.com");
        assert_eq!(site("me.github.io"), "me.github.io");
        assert_eq!(site("127.0.0.1"), "127.0.0.1");
        let mut jar = CookieJar::default();
        let bank = url("https://bank.example/");
        for c in ["s=1; SameSite=Strict; Secure", "l=2; SameSite=Lax; Secure", "n=3; SameSite=None; Secure", "u=4; Secure", "bad=5; SameSite=None"] {
            jar.set(&bank, c, true, NOW);
        }
        let cross = |navigation, safe_method| Context {
            same_site: false,
            navigation,
            safe_method,
            partition_site: Some("https://evil.example".into()),
        };
        assert_eq!(jar.header_in(&bank, true, NOW, &Context::SAME_SITE), "s=1; l=2; n=3; u=4");
        // A link from another site: no Strict cookies.
        assert_eq!(jar.header_in(&bank, true, NOW + 600, &cross(true, true)), "l=2; n=3; u=4");
        // A form POST from another site: only None, and fresh unmarked cookies.
        assert_eq!(jar.header_in(&bank, true, NOW + 60, &cross(true, false)), "n=3; u=4");
        assert_eq!(jar.header_in(&bank, true, NOW + 600, &cross(true, false)), "n=3");
        // An image or script on another site.
        assert_eq!(jar.header_in(&bank, true, NOW, &cross(false, true)), "n=3");
        // And such a request cannot set a same-site cookie.
        jar.set_in(&bank, "t=6; Secure", true, NOW, &cross(false, true));
        jar.set_in(&bank, "v=7; SameSite=None; Secure", true, NOW, &cross(false, true));
        assert_eq!(jar.header_in(&bank, true, NOW, &Context::SAME_SITE), "s=1; l=2; n=3; u=4; v=7");
    }

    #[test]
    fn tsv_round_trip_keeps_persistent_and_drops_session_or_expired() {
        let mut jar = CookieJar::default();
        let site_url = url("https://app.example.org/panel/");
        assert!(!jar.set(&site_url, "sess=1; Path=/", true, NOW));
        assert!(jar.set(&site_url, "auth=tok%20en; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=Strict", true, NOW));
        assert!(jar.set(&site_url, "prefs=åäö\t1; Domain=example.org; Path=/; Max-Age=7200; SameSite=Lax", true, NOW));
        assert!(jar.set(&site_url, "short=gone; Path=/; Max-Age=10", true, NOW));

        let tsv = jar.to_tsv(NOW);
        let mut loaded = CookieJar::default();
        loaded.load_tsv(&tsv, NOW + 20);
        // Session cookie and expired `short` are absent; auth and prefs survive with attributes intact.
        assert_eq!(loaded.header_for(&site_url, true, NOW + 20), "auth=tok%20en; prefs=åäö\t1");
        assert_eq!(loaded.header_for(&site_url, false, NOW + 20), "prefs=åäö\t1");
        assert_eq!(loaded.header_for(&url("https://other.example.org/"), true, NOW + 20), "prefs=åäö\t1");
        // Deleting a persistent cookie reports a change.
        assert!(loaded.set(&site_url, "auth=; Path=/; Max-Age=0; Secure; HttpOnly", true, NOW + 25));
        assert_eq!(loaded.header_for(&site_url, true, NOW + 25), "prefs=åäö\t1");
    }

    #[test]
    fn googleusercontent_subdomains_cannot_share_cookies() {
        assert_eq!(site("lh3.googleusercontent.com"), "lh3.googleusercontent.com");
        assert_eq!(site("doc-01.googleusercontent.com"), "doc-01.googleusercontent.com");
        let mut jar = CookieJar::default();
        let a = url("https://a.googleusercontent.com/");
        let b = url("https://b.googleusercontent.com/");
        jar.set(&a, "leak=1; Domain=googleusercontent.com; Secure", true, NOW);
        jar.set(&a, "own=2; Secure", true, NOW);
        assert_eq!(jar.header_for(&a, true, NOW), "own=2");
        assert_eq!(jar.header_for(&b, true, NOW), "");
    }

    #[test]
    fn per_domain_eviction_protects_secure_and_httponly_cookies() {
        let mut jar = CookieJar::default();
        let https = url("https://bank.example/");
        let http = url("http://bank.example/");
        // Long-lived Secure; HttpOnly and Secure-only cookies created first (oldest).
        jar.set(&https, "sid=secret; Secure; HttpOnly", true, NOW);
        jar.set(&https, "csrf=tok; Secure", true, NOW);
        // Attacker floods MAX_PER_DOMAIN + 40 insecure cookies over http.
        for i in 0..MAX_PER_DOMAIN + 40 {
            jar.set(&http, &format!("junk{i}=x"), true, NOW);
        }
        assert_eq!(jar.len(), MAX_PER_DOMAIN);
        let sent = jar.header_for(&https, true, NOW);
        assert!(sent.contains("sid=secret"), "Secure+HttpOnly cookie must survive insecure flood: {sent}");
        assert!(sent.contains("csrf=tok"), "Secure cookie must survive insecure flood: {sent}");

        // Even if Secure non-HttpOnly cookies flood the domain, Secure+HttpOnly survives longest.
        for i in 0..MAX_PER_DOMAIN + 20 {
            jar.set(&https, &format!("s{i}=v; Secure"), true, NOW);
        }
        let sent = jar.header_for(&https, true, NOW);
        assert!(sent.contains("sid=secret"), "Secure+HttpOnly cookie must beat non-HttpOnly tiebreaker");
    }

    #[test]
    fn global_eviction_prevents_cross_domain_cookie_bomb_against_secure_session() {
        let mut jar = CookieJar::default();
        let google = url("https://accounts.google.com/");
        jar.set(&google, "__Secure-SID=vital; Secure; HttpOnly; Max-Age=86400", true, NOW);
        jar.set(&google, "__Host-GAPS=vital2; Secure; HttpOnly; Path=/; Max-Age=86400", true, NOW);

        // Attacker floods 20 unrelated HTTPS domains with 180 Secure cookies each (= 3600 > MAX_COOKIES).
        for d in 1..=20 {
            let evil = url(&format!("https://evil{d}.example/"));
            for i in 0..MAX_PER_DOMAIN {
                jar.set(&evil, &format!("bomb{i}=x; Secure; HttpOnly"), true, NOW);
            }
        }
        assert!(jar.len() <= MAX_COOKIES);
        let sent = jar.header_for(&google, true, NOW);
        assert!(sent.contains("__Secure-SID=vital"), "Google Secure session was evicted by evil1..20 flood!");
        assert!(sent.contains("__Host-GAPS=vital2"), "Google Host session was evicted by evil1..20 flood!");

        // Attacker also floods 20 subdomains of one site.
        for s in 1..=20 {
            let sub = url(&format!("https://sub{s}.flood.example/"));
            for i in 0..MAX_PER_DOMAIN {
                jar.set(&sub, &format!("sub{i}=y; Secure"), true, NOW);
            }
        }
        assert!(jar.len() <= MAX_COOKIES);
        let sent = jar.header_for(&google, true, NOW);
        assert!(sent.contains("__Secure-SID=vital") && sent.contains("__Host-GAPS=vital2"));
    }

    #[test]
    fn chips_partitioned_cookies_require_secure_and_isolate_by_top_level_site() {
        let mut jar = CookieJar::default();
        let embed = url("https://embed.example/");
        let ctx_a = Context {
            same_site: false,
            navigation: false,
            safe_method: true,
            partition_site: Some("https://site-a.example".into()),
        };
        let ctx_b = Context {
            same_site: false,
            navigation: false,
            safe_method: true,
            partition_site: Some("https://site-b.example".into()),
        };

        // Partitioned without Secure is rejected.
        jar.set_in(&embed, "bad=1; SameSite=None; Partitioned", true, NOW, &ctx_a);
        assert_eq!(jar.len(), 0);

        // Partitioned with Secure is stored scoped to site-a.
        jar.set_in(&embed, "p=from_a; SameSite=None; Secure; Partitioned; Max-Age=3600", true, NOW, &ctx_a);
        jar.set_in(&embed, "p=from_b; SameSite=None; Secure; Partitioned; Max-Age=3600", true, NOW, &ctx_b);
        assert_eq!(jar.header_in(&embed, true, NOW, &ctx_a), "p=from_a");
        assert_eq!(jar.header_in(&embed, true, NOW, &ctx_b), "p=from_b");
        // Unrelated top-level site does not see either partitioned cookie.
        assert_eq!(jar.header_for(&embed, true, NOW), "");

        // TSV round-trip preserves partition keys.
        let tsv = jar.to_tsv(NOW);
        let mut reloaded = CookieJar::default();
        reloaded.load_tsv(&tsv, NOW);
        assert_eq!(reloaded.header_in(&embed, true, NOW, &ctx_a), "p=from_a");
        assert_eq!(reloaded.header_in(&embed, true, NOW, &ctx_b), "p=from_b");
    }

    #[test]
    fn potentially_trustworthy_origins_allow_secure_and_prefixed_cookies() {
        for origin in [
            "https://example.org/",
            "http://localhost/",
            "http://sub.localhost/",
            "http://127.0.0.1/",
            "http://127.42.0.1/",
            "http://[::1]/",
        ] {
            let mut jar = CookieJar::default();
            let u = url(origin);
            jar.set(&u, "s=1; Secure", true, NOW);
            jar.set(&u, "__Secure-a=2; Secure", true, NOW);
            jar.set(&u, "__Host-b=3; Secure; Path=/", true, NOW);
            jar.set(&u, "__Http-c=4; Secure; HttpOnly", true, NOW);
            jar.set(&u, "__Host-Http-d=5; Secure; HttpOnly; Path=/", true, NOW);
            assert_eq!(
                jar.header_for(&u, true, NOW),
                "s=1; __Secure-a=2; __Host-b=3; __Http-c=4; __Host-Http-d=5",
                "origin {origin}"
            );
        }
        // Plain HTTP non-loopback origin must still reject Secure and prefixed cookies.
        let mut jar = CookieJar::default();
        let plain = url("http://example.org/");
        jar.set(&plain, "s=1; Secure", true, NOW);
        jar.set(&plain, "__Secure-a=2; Secure", true, NOW);
        jar.set(&plain, "__Host-b=3; Secure; Path=/", true, NOW);
        jar.set(&plain, "__Http-c=4; Secure; HttpOnly", true, NOW);
        jar.set(&plain, "__Host-Http-d=5; Secure; HttpOnly; Path=/", true, NOW);
        assert_eq!(jar.len(), 0);
    }

    #[test]
    fn http_and_host_http_prefixes() {
        let u = url("https://www.example.org/dir/");
        let mut jar = CookieJar::default();
        // __Http- requires Secure + HttpOnly + from_http.
        jar.set(&u, "__Http-no-secure=1; HttpOnly", true, NOW);
        jar.set(&u, "__Http-no-ho=2; Secure", true, NOW);
        jar.set(&u, "__Http-from-js=3; Secure; HttpOnly", false, NOW);
        jar.set(&u, "__Http-ok=4; Secure; HttpOnly; Domain=example.org", true, NOW);
        // __Host-Http- additionally requires host-only and Path=/.
        jar.set(&u, "__Host-Http-bad-path=5; Secure; HttpOnly", true, NOW);
        jar.set(&u, "__Host-Http-has-domain=6; Secure; HttpOnly; Path=/; Domain=example.org", true, NOW);
        jar.set(&u, "__Host-Http-no-ho=7; Secure; Path=/", true, NOW);
        jar.set(&u, "__Host-Http-from-js=8; Secure; HttpOnly; Path=/", false, NOW);
        jar.set(&u, "__Host-Http-ok=9; Secure; HttpOnly; Path=/", true, NOW);
        // Case-insensitive prefix matching.
        jar.set(&u, "__HTTP-ci=10; Secure", true, NOW);
        jar.set(&u, "__HOST-HTTP-ci=11; Secure; HttpOnly; Path=/", true, NOW);
        assert_eq!(
            jar.header_for(&u, true, NOW),
            "__Http-ok=4; __Host-Http-ok=9; __HOST-HTTP-ci=11"
        );
    }

    #[test]
    fn nameless_cookies_accept_equals_and_reject_forbidden_prefixes() {
        let u = url("https://example.org/");
        let mut jar = CookieJar::default();
        // Forbidden nameless cookies (RFC 6265bis §5.6).
        for bad in [
            "=__Secure-foo=123",
            "=__Secure-foo; Secure",
            "__Secure-foo; Secure",
            "=__Host-bar=123",
            "=__Host-bar; Secure; Path=/",
            "__host-bar; Secure; Path=/",
            "=__Http-baz; Secure; HttpOnly",
            "__HTTP-baz; Secure; HttpOnly",
            "=__Host-Http-qux; Secure; HttpOnly; Path=/",
            "__host-http-qux; Secure; HttpOnly; Path=/",
            "=",
            "",
        ] {
            jar.set(&u, bad, true, NOW);
        }
        assert_eq!(jar.len(), 0);
        // Valid nameless cookies (including values containing `=`).
        jar.set(&u, "plainflag", true, NOW);
        assert_eq!(jar.header_for(&u, true, NOW), "plainflag");
        jar.set(&u, "=test=2", true, NOW);
        assert_eq!(jar.header_for(&u, true, NOW), "test=2");
        jar.set(&u, "===test=2b", true, NOW);
        assert_eq!(jar.header_for(&u, true, NOW), "==test=2b");
        jar.set(&u, "=leadingeq", true, NOW);
        // All have empty name, so each replaces the previous one.
        assert_eq!(jar.header_for(&u, true, NOW), "leadingeq");
        // Clearing empties the jar (backing test_driver.delete_all_cookies).
        jar.clear();
        assert_eq!(jar.len(), 0);
        assert_eq!(jar.header_for(&u, true, NOW), "");
    }

    #[test]
    fn domain_trailing_dot_and_malformed_domain_attributes() {
        let mut jar = CookieJar::default();
        let nodot = url("https://www.example.org/");
        let withdot = url("https://www.example.org./");
        // Trailing dot mismatch must be rejected.
        jar.set(&nodot, "a=1; Domain=example.org.", true, NOW);
        jar.set(&withdot, "b=2; Domain=example.org", true, NOW);
        // Malformed Domain= values must be rejected.
        jar.set(&nodot, "c=3; Domain=.", true, NOW);
        jar.set(&nodot, "d=4; Domain=..example.org", true, NOW);
        jar.set(&nodot, "e=5; Domain=example..org", true, NOW);
        // IP-literal Domain= must be rejected (both IPv4 and IPv6).
        jar.set(&url("http://[::1]/"), "f=6; Domain=[::1]", true, NOW);
        jar.set(&url("http://[::1]/"), "g=7; Domain=::1", true, NOW);
        assert_eq!(jar.len(), 0);
        // Empty Domain= is ignored (host-only cookie).
        jar.set(&nodot, "h=8; Domain=", true, NOW);
        assert_eq!(jar.header_for(&nodot, true, NOW), "h=8");
        assert_eq!(jar.header_for(&withdot, true, NOW), "");
        // Matching trailing dot works only for trailing-dot host.
        jar.set(&withdot, "dot=9; Domain=example.org.", true, NOW);
        assert_eq!(jar.header_for(&withdot, true, NOW), "dot=9");
        assert_eq!(jar.header_for(&nodot, true, NOW), "h=8");
    }

    #[test]
    fn control_chars_and_size_limits() {
        let u = url("https://example.org/dir/page");
        let mut jar = CookieJar::default();
        // Control chars in \x00..\x08, \x0a..\x1f, \x7f are rejected; \t is allowed.
        for ctl in ['\x00', '\x08', '\x0a', '\x0d', '\x1f', '\x7f'] {
            jar.set(&u, &format!("k=v{ctl}x"), true, NOW);
        }
        assert_eq!(jar.len(), 0);
        jar.set(&u, "tab=a\tb", true, NOW);
        assert_eq!(jar.header_for(&u, true, NOW), "tab=a\tb");

        // 4096-byte name+value limit (4096 ok, 4097 rejected).
        let exact = format!("a={}", "x".repeat(4095));
        let over = format!("b={}", "x".repeat(4096));
        jar.set(&u, &exact, true, NOW);
        jar.set(&u, &over, true, NOW);
        assert_eq!(jar.len(), 2);

        // 1024-byte attribute value limit (1024 accepted, 1025 ignored -> falls back to default path).
        let ok_path = format!("/{}", "p".repeat(1023));
        let too_long_path = format!("/{}", "q".repeat(1024));
        jar.set(&u, &format!("p1=1; Path={ok_path}"), true, NOW);
        jar.set(&u, &format!("p2=2; Path={too_long_path}"), true, NOW);
        // p2's Path was ignored (>1024 bytes), so it received default_path("/dir/page") == "/dir".
        assert!(jar.header_for(&url("https://example.org/dir/other"), true, NOW).contains("p2=2"));
        assert!(!jar.header_for(&url("https://example.org/dir/other"), true, NOW).contains("p1=1"));
    }
}
