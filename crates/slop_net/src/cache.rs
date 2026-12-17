//! A private, in-memory HTTP cache after RFC 9111 (and RFC 5861 stale extensions).
//!
//! Stored: complete responses to GET with heuristically cacheable status codes
//! (RFC 9111 §6.1) that are either fresh for a while or can be revalidated.
//! Bodies are stored after content decoding, so a hit costs nothing but a copy.

use crate::http::Headers;
use std::collections::HashMap;
use std::sync::Arc;

/// Heuristic freshness (RFC 9111 §4.2.2) never exceeds a day.
const MAX_HEURISTIC_LIFETIME: i64 = 86_400;
/// Permanent redirects without any caching headers are remembered this long.
const REDIRECT_LIFETIME: i64 = 3600;
/// How many `Vary` variants of one URL are kept.
const MAX_VARIANTS: usize = 8;

/// The request and response `Cache-Control` directives a private cache cares about.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CacheControl {
    pub max_age: Option<i64>,
    pub no_store: bool,
    pub no_cache: bool,
    pub private: bool,
    pub public: bool,
    pub must_revalidate: bool,
    pub immutable: bool,
    /// `Some(None)` = `max-stale` with no limit; `Some(Some(s))` = `max-stale=s`.
    pub max_stale: Option<Option<i64>>,
    pub min_fresh: Option<i64>,
    pub only_if_cached: bool,
    pub stale_while_revalidate: Option<i64>,
    pub stale_if_error: Option<i64>,
}

impl CacheControl {
    pub fn parse(headers: &Headers) -> Self {
        let mut cc = CacheControl::default();
        for directive in headers.get_all("cache-control").flat_map(|v| v.split(',')) {
            let (name, value) = match directive.split_once('=') {
                Some((name, value)) => (name.trim(), Some(value.trim().trim_matches('"'))),
                None => (directive.trim(), None),
            };
            let val = value.unwrap_or("");
            match name.to_ascii_lowercase().as_str() {
                // A max-age we cannot read means "do not trust this": stale at once.
                "max-age" => cc.max_age = Some(val.parse::<i64>().unwrap_or(0).max(0)),
                "no-store" => cc.no_store = true,
                "no-cache" => cc.no_cache = true,
                "private" => cc.private = true,
                "public" => cc.public = true,
                "must-revalidate" | "proxy-revalidate" => cc.must_revalidate = true,
                "immutable" => cc.immutable = true,
                "only-if-cached" => cc.only_if_cached = true,
                "max-stale" => {
                    cc.max_stale = match value {
                        None | Some("") => Some(None),
                        Some(v) => v.parse::<i64>().ok().filter(|&n| n >= 0).map(Some),
                    };
                }
                "min-fresh" => {
                    if let Ok(n) = val.parse::<i64>() {
                        if n >= 0 {
                            cc.min_fresh = Some(n);
                        }
                    }
                }
                "stale-while-revalidate" => {
                    if let Ok(n) = val.parse::<i64>() {
                        if n >= 0 {
                            cc.stale_while_revalidate = Some(n);
                        }
                    }
                }
                "stale-if-error" => {
                    if let Ok(n) = val.parse::<i64>() {
                        if n >= 0 {
                            cc.stale_if_error = Some(n);
                        }
                    }
                }
                _ => {} // s-maxage is for shared caches
            }
        }
        cc
    }
}

/// RFC 9110 §15.1 / RFC 9111 §3: status codes cacheable by default (heuristic freshness).
fn is_heuristically_cacheable(status: u16) -> bool {
    matches!(status, 200 | 203 | 204 | 206 | 300 | 301 | 308 | 404 | 405 | 410 | 414 | 501)
}

/// A single byte range from an HTTP `Range` request header (RFC 9110 §14.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByteRange {
    /// `bytes=start-end` (inclusive).
    FromTo(usize, usize),
    /// `bytes=start-` (to end of representation).
    From(usize),
    /// `bytes=-suffix` (last `suffix` bytes).
    Suffix(usize),
}

impl ByteRange {
    pub fn parse(header: &str) -> Option<Self> {
        let trimmed = header.trim();
        let rest = if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("bytes=") {
            trimmed[6..].trim()
        } else {
            return None;
        };
        // Multi-range requests are passed through to the origin.
        if rest.contains(',') {
            return None;
        }
        let (a, b) = rest.split_once('-')?;
        let (a, b) = (a.trim(), b.trim());
        if a.is_empty() {
            let n: usize = b.parse().ok()?;
            (n > 0).then_some(ByteRange::Suffix(n))
        } else if b.is_empty() {
            let start: usize = a.parse().ok()?;
            Some(ByteRange::From(start))
        } else {
            let start: usize = a.parse().ok()?;
            let end: usize = b.parse().ok()?;
            (start <= end).then_some(ByteRange::FromTo(start, end))
        }
    }
}

/// Parsed `Content-Range: bytes start-end/total` (RFC 9110 §14.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContentRange {
    pub start: usize,
    pub end: usize,
    pub total: usize,
}

impl ContentRange {
    pub fn parse(header: &str) -> Option<Self> {
        let trimmed = header.trim();
        let rest = if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("bytes ") {
            trimmed[6..].trim()
        } else {
            return None;
        };
        let (range_part, total_part) = rest.split_once('/')?;
        let total: usize = total_part.trim().parse().ok()?;
        let (start_s, end_s) = range_part.split_once('-')?;
        let start: usize = start_s.trim().parse().ok()?;
        let end: usize = end_s.trim().parse().ok()?;
        if start <= end && end < total {
            Some(ContentRange { start, end, total })
        } else {
            None
        }
    }
}

/// Parsed `No-Vary-Search` response header (WICG No-Vary-Search spec).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NoVarySearch {
    pub key_order: bool,
    pub params: NoVarySearchParams,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NoVarySearchParams {
    None,
    AllExcept(Vec<String>),
    Listed(Vec<String>),
}

impl NoVarySearch {
    /// Parse all `No-Vary-Search` response headers as an RFC 8941 dictionary.
    /// Returns `None` if absent, invalid, or a no-op.
    pub fn parse(headers: &Headers) -> Option<Self> {
        let mut combined = String::new();
        for (i, v) in headers.get_all("no-vary-search").enumerate() {
            if i > 0 {
                combined.push_str(", ");
            }
            combined.push_str(v);
        }
        let s = combined.trim();
        if s.is_empty() {
            return None;
        }
        let mut key_order = false;
        let mut params_bool: Option<bool> = None;
        let mut params_list: Option<Vec<String>> = None;
        let mut except_list: Option<Vec<String>> = None;

        for member in split_sf_dictionary(s)? {
            let member = member.trim();
            if member.is_empty() {
                continue;
            }
            // Split key from optional `=value` (ignoring `;param` on the member).
            let (raw_key, raw_val) = match member.find('=') {
                Some(eq) => {
                    let before = &member[..eq];
                    // If a ';' appears before '=', it's a bare boolean true with parameters.
                    if let Some(semi) = before.find(';') {
                        (&before[..semi], None)
                    } else {
                        (before, Some(&member[eq + 1..]))
                    }
                }
                None => match member.find(';') {
                    Some(semi) => (&member[..semi], None),
                    None => (member, None),
                },
            };
            let key = raw_key.trim();
            match key {
                "key-order" => match raw_val.map(strip_sf_params) {
                    None | Some("?1") => key_order = true,
                    Some("?0") => key_order = false,
                    _ => return None,
                },
                "params" => match raw_val.map(strip_sf_params) {
                    None | Some("?1") => {
                        params_bool = Some(true);
                        params_list = None;
                    }
                    Some("?0") => {
                        params_bool = Some(false);
                        params_list = None;
                    }
                    Some(v) if v.starts_with('(') => {
                        params_list = Some(parse_sf_string_list(v)?);
                        params_bool = None;
                    }
                    _ => return None,
                },
                "except" => {
                    let v = strip_sf_params(raw_val?);
                    if !v.starts_with('(') {
                        return None;
                    }
                    except_list = Some(parse_sf_string_list(v)?);
                }
                _ => {} // Unknown dictionary keys ignored per spec.
            }
        }

        // Spec validation: `except` is only valid when `params` is boolean true.
        if except_list.is_some() && params_bool != Some(true) {
            return None;
        }
        let params = if params_bool == Some(true) {
            NoVarySearchParams::AllExcept(except_list.unwrap_or_default())
        } else if let Some(list) = params_list {
            NoVarySearchParams::Listed(list)
        } else {
            NoVarySearchParams::None
        };
        if !key_order && params == NoVarySearchParams::None {
            return None;
        }
        Some(NoVarySearch { key_order, params })
    }

    /// Whether `stored_query` and `request_query` (the substrings after `?`, or `""`)
    /// are equivalent under this `No-Vary-Search` policy.
    pub fn matches_queries(&self, stored_query: &str, request_query: &str) -> bool {
        self.canonicalize(stored_query) == self.canonicalize(request_query)
    }

    fn canonicalize(&self, query: &str) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = if query.is_empty() {
            Vec::new()
        } else {
            query
                .split('&')
                .map(|part| match part.split_once('=') {
                    Some((k, v)) => (decode_query_component(k), decode_query_component(v)),
                    None => (decode_query_component(part), String::new()),
                })
                .filter(|(k, _)| match &self.params {
                    NoVarySearchParams::None => true,
                    NoVarySearchParams::AllExcept(except) => except.iter().any(|e| e == k),
                    NoVarySearchParams::Listed(ignored) => !ignored.iter().any(|ig| ig == k),
                })
                .collect()
        };
        if self.key_order {
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
        }
        pairs
    }
}

fn decode_query_component(s: &str) -> String {
    let plus_as_space = s.replace('+', " ");
    String::from_utf8_lossy(&slop_url::percent_decode(&plus_as_space)).into_owned()
}

/// Split an RFC 8941 dictionary string on top-level commas (outside quotes and parens).
fn split_sf_dictionary(s: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut paren_depth = 0usize;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quotes = false;
            }
            continue;
        }
        match c {
            '"' => in_quotes = true,
            '(' => paren_depth += 1,
            ')' => {
                if paren_depth == 0 {
                    return None;
                }
                paren_depth -= 1;
            }
            ',' if paren_depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if in_quotes || paren_depth != 0 {
        return None;
    }
    parts.push(&s[start..]);
    Some(parts)
}

/// Strip trailing RFC 8941 `;param=...` outside quotes and parens.
fn strip_sf_params(s: &str) -> &str {
    let s = s.trim();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut paren_depth = 0usize;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quotes = false;
            }
            continue;
        }
        match c {
            '"' => in_quotes = true,
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            ';' if paren_depth == 0 => return s[..i].trim(),
            _ => {}
        }
    }
    s
}

/// Parse an RFC 8941 inner list of strings: `("a" "b")`.
fn parse_sf_string_list(s: &str) -> Option<Vec<String>> {
    let inner = s.strip_prefix('(')?.strip_suffix(')')?;
    let mut out = Vec::new();
    let chars: Vec<char> = inner.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] != '"' {
            return None;
        }
        i += 1;
        let mut item = String::new();
        let mut closed = false;
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                i += 1;
                if i >= chars.len() {
                    return None;
                }
                item.push(chars[i]);
                i += 1;
            } else if c == '"' {
                i += 1;
                closed = true;
                break;
            } else {
                item.push(c);
                i += 1;
            }
        }
        if !closed {
            return None;
        }
        // Skip optional item parameters `;...` until whitespace.
        if i < chars.len() && chars[i] == ';' {
            while i < chars.len() && !matches!(chars[i], ' ' | '\t') {
                i += 1;
            }
        }
        out.push(decode_query_component(&item));
    }
    Some(out)
}

/// Split a cache key `"{partition}\0{url}"` into `(base_without_query, query)`.
fn split_cache_key_query(key: &str) -> (&str, &str) {
    match key.split_once('?') {
        Some((base, query)) => (base, query),
        None => (key, ""),
    }
}

/// Whether request headers ask for revalidation via `Cache-Control: no-cache`
/// or `Pragma: no-cache` (RFC 9111 §5.4: `Pragma` applies only when
/// `Cache-Control` is absent).
pub(crate) fn request_no_cache(headers: &Headers) -> bool {
    if CacheControl::parse(headers).no_cache {
        return true;
    }
    if !headers.contains("cache-control") {
        return headers
            .get_all("pragma")
            .flat_map(|v| v.split(','))
            .any(|t| t.trim().eq_ignore_ascii_case("no-cache"));
    }
    false
}

/// RFC 9111 §4.1: normalize selecting header values by combining multiple lines
/// with `", "` and collapsing OWS runs.
fn normalize_vary_value(headers: &Headers, name: &str) -> Option<String> {
    let mut values = headers.get_all(name).peekable();
    values.peek()?;
    let mut combined = String::new();
    for (i, raw) in values.enumerate() {
        if i > 0 {
            combined.push_str(", ");
        }
        let mut prev_ws = false;
        for c in raw.trim_matches([' ', '\t']).chars() {
            if c == ' ' || c == '\t' {
                if !prev_ws {
                    combined.push(' ');
                    prev_ws = true;
                }
            } else {
                combined.push(c);
                prev_ws = false;
            }
        }
    }
    Some(combined)
}

#[derive(Clone)]
pub(crate) struct Entry {
    pub status: u16,
    pub reason: String,
    pub headers: Headers,
    pub body: Arc<Vec<u8>>,
    /// The request header values the response was selected by (`Vary`).
    vary: Vec<(String, Option<String>)>,
    /// Optional `No-Vary-Search` query-normalization rules.
    no_vary_search: Option<NoVarySearch>,
    /// When the request was sent and the response received, Unix seconds.
    request_time: i64,
    response_time: i64,
    last_used: u64,
}

impl Entry {
    /// Build an entry if the response may be stored at all.
    pub fn new(
        status: u16,
        reason: &str,
        headers: &Headers,
        body: Vec<u8>,
        request_headers: &Headers,
        request_time: i64,
        response_time: i64,
    ) -> Option<Entry> {
        if !(200..600).contains(&status) || status == 304 {
            return None;
        }
        let cc = CacheControl::parse(headers);
        if cc.no_store || CacheControl::parse(request_headers).no_store {
            return None;
        }
        // RFC 9111 §3: status codes not heuristically cacheable require explicit
        // freshness (max-age or Expires) or Cache-Control: public.
        let has_explicit_freshness = cc.max_age.is_some() || headers.contains("expires");
        if !is_heuristically_cacheable(status) && !has_explicit_freshness && !cc.public {
            return None;
        }
        let mut vary: Vec<(String, Option<String>)> = Vec::new();
        for name in headers.get_all("vary").flat_map(|v| v.split(',')).map(str::trim) {
            if name == "*" {
                return None;
            }
            if !name.is_empty() {
                let lower = name.to_ascii_lowercase();
                if !vary.iter().any(|(n, _)| n == &lower) {
                    let val = normalize_vary_value(request_headers, &lower);
                    vary.push((lower, val));
                }
            }
        }
        let no_vary_search = NoVarySearch::parse(headers);
        let entry = Entry {
            status,
            reason: reason.to_string(),
            headers: headers.clone(),
            body: Arc::new(body),
            vary,
            no_vary_search,
            request_time,
            response_time,
            last_used: 0,
        };
        // Keep entries that are fresh, revalidatable, or usable via stale extensions.
        if entry.freshness_lifetime() <= 0
            && !entry.has_validator()
            && cc.stale_while_revalidate.unwrap_or(0) <= 0
            && cc.stale_if_error.unwrap_or(0) <= 0
        {
            return None;
        }
        Some(entry)
    }

    /// Reconstruct an `Entry` deserialized from persistent disk storage.
    pub(crate) fn from_parts(
        status: u16,
        reason: String,
        headers: Headers,
        body: Vec<u8>,
        vary: Vec<(String, Option<String>)>,
        request_time: i64,
        response_time: i64,
    ) -> Entry {
        let no_vary_search = NoVarySearch::parse(&headers);
        Entry {
            status,
            reason,
            headers,
            body: Arc::new(body),
            vary,
            no_vary_search,
            request_time,
            response_time,
            last_used: 0,
        }
    }

    pub(crate) fn vary_fields(&self) -> &[(String, Option<String>)] {
        &self.vary
    }

    pub(crate) fn request_time(&self) -> i64 {
        self.request_time
    }

    pub(crate) fn response_time(&self) -> i64 {
        self.response_time
    }

    pub(crate) fn has_no_vary_search(&self) -> bool {
        self.no_vary_search.is_some()
    }

    fn has_validator(&self) -> bool {
        self.headers.contains("etag") || self.headers.contains("last-modified")
    }

    fn date(&self) -> i64 {
        self.headers.get("date").and_then(crate::date::parse).unwrap_or(self.response_time)
    }

    /// RFC 9111 §4.2.1 and §4.2.2.
    pub fn freshness_lifetime(&self) -> i64 {
        let cc = CacheControl::parse(&self.headers);
        if let Some(max_age) = cc.max_age {
            return max_age;
        }
        if let Some(expires) = self.headers.get("expires") {
            // An unreadable Expires ("0", "-1") means already expired.
            return crate::date::parse(expires).map_or(0, |e| e.saturating_sub(self.date()).max(0));
        }
        // Heuristic freshness only applies to heuristically cacheable status codes or `public`.
        if is_heuristically_cacheable(self.status) || cc.public {
            if let Some(modified) = self.headers.get("last-modified").and_then(crate::date::parse) {
                return (self.date().saturating_sub(modified) / 10).clamp(0, MAX_HEURISTIC_LIFETIME);
            }
            if matches!(self.status, 301 | 308) && !cc.private {
                return REDIRECT_LIFETIME;
            }
        }
        0
    }

    /// RFC 9111 §4.2.3.
    pub fn current_age(&self, now: i64) -> i64 {
        let apparent_age = self.response_time.saturating_sub(self.date()).max(0);
        let age_value = self.headers.get("age").and_then(|a| a.trim().parse::<i64>().ok()).unwrap_or(0).max(0);
        let response_delay = self.response_time.saturating_sub(self.request_time).max(0);
        let corrected_age_value = age_value.saturating_add(response_delay);
        let corrected_initial_age = apparent_age.max(corrected_age_value);
        let resident_time = now.saturating_sub(self.response_time).max(0);
        corrected_initial_age.saturating_add(resident_time)
    }

    /// May the entry be served without asking the server?
    pub fn is_fresh(&self, now: i64) -> bool {
        !CacheControl::parse(&self.headers).no_cache && self.current_age(now) < self.freshness_lifetime()
    }

    /// May the entry be served for `request_headers` at `now` without contacting
    /// the server (RFC 9111 §4, §5.2.1, §5.4 and RFC 5861 §3)?
    pub fn can_serve(&self, now: i64, request_headers: &Headers) -> bool {
        let resp_cc = CacheControl::parse(&self.headers);
        let req_cc = CacheControl::parse(request_headers);
        if resp_cc.no_cache || req_cc.no_store || request_no_cache(request_headers) {
            return false;
        }
        let age = self.current_age(now);
        let lifetime = self.freshness_lifetime();
        // Request max-age (RFC 9111 §5.2.1.1).
        if let Some(req_max_age) = req_cc.max_age {
            if req_max_age == 0 || age > req_max_age {
                return false;
            }
        }
        // Request min-fresh (RFC 9111 §5.2.1.3).
        if let Some(min_fresh) = req_cc.min_fresh {
            if age >= lifetime || lifetime.saturating_sub(age) < min_fresh {
                return false;
            }
        }
        if age < lifetime {
            return true;
        }
        // Response is stale: must-revalidate forbids serving stale without revalidation.
        if resp_cc.must_revalidate {
            return false;
        }
        let staleness = age.saturating_sub(lifetime);
        // Request max-stale (RFC 9111 §5.2.1.2).
        if let Some(limit) = req_cc.max_stale {
            if limit.is_none_or(|max| staleness <= max) {
                return true;
            }
        }
        // Response stale-while-revalidate (RFC 5861 §3).
        if let Some(swr) = resp_cc.stale_while_revalidate {
            if staleness <= swr {
                return true;
            }
        }
        false
    }

    /// Whether serving this entry at `now` is a stale-while-revalidate hit
    /// that must trigger an asynchronous background revalidation (RFC 5861 §3).
    pub fn needs_swr_revalidation(&self, now: i64, request_headers: &Headers) -> bool {
        let resp_cc = CacheControl::parse(&self.headers);
        let req_cc = CacheControl::parse(request_headers);
        if resp_cc.no_cache || resp_cc.must_revalidate || req_cc.no_store || request_no_cache(request_headers) {
            return false;
        }
        let age = self.current_age(now);
        let lifetime = self.freshness_lifetime();
        if age < lifetime {
            return false;
        }
        let staleness = age.saturating_sub(lifetime);
        resp_cc.stale_while_revalidate.is_some_and(|swr| staleness <= swr)
    }

    /// May this stale entry be served when the origin returns a 5xx error or
    /// fails to connect (RFC 5861 §4 `stale-if-error`)?
    pub fn can_serve_stale_on_error(&self, now: i64, request_headers: &Headers) -> bool {
        let resp_cc = CacheControl::parse(&self.headers);
        let req_cc = CacheControl::parse(request_headers);
        if resp_cc.no_cache || req_cc.no_store || request_no_cache(request_headers) {
            return false;
        }
        let limit = match (resp_cc.stale_if_error, req_cc.stale_if_error) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => return false,
        };
        let age = self.current_age(now);
        let lifetime = self.freshness_lifetime();
        age >= lifetime && age.saturating_sub(lifetime) <= limit
    }

    /// Construct a `206 Partial Content` response satisfying `range` from this
    /// cached `200` or `206` entry, or `None` if the range is not covered.
    pub fn serve_range(&self, url: &slop_url::Url, range: ByteRange) -> Option<crate::Response> {
        let (slice, start, end, total) = match self.status {
            200 => {
                let total = self.body.len();
                if total == 0 {
                    return None;
                }
                let (start, end) = match range {
                    ByteRange::FromTo(a, b) => {
                        if a >= total {
                            return None;
                        }
                        (a, b.min(total - 1))
                    }
                    ByteRange::From(a) => {
                        if a >= total {
                            return None;
                        }
                        (a, total - 1)
                    }
                    ByteRange::Suffix(n) => {
                        if n == 0 {
                            return None;
                        }
                        (total.saturating_sub(n), total - 1)
                    }
                };
                (&self.body[start..=end], start, end, total)
            }
            206 => {
                let cr = ContentRange::parse(self.headers.get("content-range")?)?;
                let b_len = self.body.len();
                if b_len == 0 {
                    return None;
                }
                match range {
                    ByteRange::Suffix(n) => {
                        if cr.end + 1 != cr.total || b_len < n.min(cr.total) {
                            return None;
                        }
                        let take = n.min(b_len);
                        let slice = &self.body[b_len - take..];
                        let start = cr.total.saturating_sub(take);
                        let end = cr.total - 1;
                        (slice, start, end, cr.total)
                    }
                    ByteRange::From(req_start) => {
                        if req_start < cr.start || cr.end + 1 != cr.total {
                            return None;
                        }
                        let rel_start = req_start - cr.start;
                        if rel_start >= b_len {
                            return None;
                        }
                        (&self.body[rel_start..], req_start, cr.end, cr.total)
                    }
                    ByteRange::FromTo(req_start, req_end) => {
                        let req_end = req_end.min(cr.total.saturating_sub(1));
                        if req_start > req_end || req_start < cr.start || req_end > cr.end {
                            return None;
                        }
                        let rel_start = req_start - cr.start;
                        let rel_end = (req_end - cr.start).min(b_len - 1);
                        if rel_start > rel_end {
                            return None;
                        }
                        (&self.body[rel_start..=rel_end], req_start, req_end, cr.total)
                    }
                }
            }
            _ => return None,
        };
        let mut headers = self.headers.clone();
        headers.set("Content-Range", format!("bytes {start}-{end}/{total}"));
        headers.set("Content-Length", slice.len().to_string());
        Some(crate::Response {
            url: url.clone(),
            status: 206,
            reason: "Partial Content".into(),
            headers,
            body: slice.to_vec(),
        })
    }

    /// If this entry is a stored prefix `206` (`bytes 0-end/total` with `end + 1 < total`),
    /// return the next byte offset `end + 1` to request to complete it.
    pub fn completion_offset(&self) -> Option<usize> {
        if self.status != 206 {
            return None;
        }
        let cr = ContentRange::parse(self.headers.get("content-range")?)?;
        if cr.start == 0 && cr.end + 1 < cr.total && self.body.len() == cr.end + 1 {
            Some(cr.end + 1)
        } else {
            None
        }
    }

    /// The headers that turn a request into a revalidation of this entry.
    pub fn validators(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(etag) = self.headers.get("etag") {
            out.push(("If-None-Match", etag.to_string()));
        }
        if let Some(modified) = self.headers.get("last-modified") {
            out.push(("If-Modified-Since", modified.to_string()));
        }
        out
    }

    /// Freshen the entry with a `304 Not Modified` (RFC 9111 §4.3.4).
    pub fn update(&mut self, not_modified: &Headers, request_time: i64, response_time: i64) {
        const KEEP: [&str; 8] = [
            "content-length",
            "content-encoding",
            "content-range",
            "transfer-encoding",
            "connection",
            "keep-alive",
            "set-cookie",
            "vary",
        ];
        // The stored Age described the old response.
        self.headers.remove("age");
        let mut replaced: Vec<String> = Vec::new();
        for (name, value) in not_modified.iter() {
            let lower = name.to_ascii_lowercase();
            if KEEP.contains(&lower.as_str()) {
                continue;
            }
            if !replaced.contains(&lower) {
                self.headers.remove(name);
                replaced.push(lower);
            }
            self.headers.push(name, value);
        }
        self.no_vary_search = NoVarySearch::parse(&self.headers);
        self.request_time = request_time;
        self.response_time = response_time;
    }

    fn matches(&self, request_headers: &Headers) -> bool {
        self.vary
            .iter()
            .all(|(name, value)| normalize_vary_value(request_headers, name).as_deref() == value.as_deref())
    }

    fn size(&self) -> usize {
        let headers: usize = self.headers.iter().map(|(n, v)| n.len() + v.len() + 4).sum();
        self.body.len() + headers + 256
    }
}

pub(crate) struct Cache {
    entries: HashMap<String, Vec<Entry>>,
    /// Secondary index for `No-Vary-Search`: maps `base_key` (key without `?query`)
    /// to full cache keys that hold at least one `No-Vary-Search` entry.
    nvs_index: HashMap<String, Vec<String>>,
    size: usize,
    max_size: usize,
    clock: u64,
    disk: Option<crate::disk_cache::DiskCache>,
}

impl Cache {
    pub fn new(max_size: usize) -> Self {
        Cache {
            entries: HashMap::new(),
            nvs_index: HashMap::new(),
            size: 0,
            max_size,
            clock: 0,
            disk: None,
        }
    }

    pub fn set_disk(&mut self, disk: crate::disk_cache::DiskCache) {
        self.disk = Some(disk);
    }

    #[cfg(test)]
    pub fn flush_disk(&self) {
        if let Some(ref disk) = self.disk {
            disk.flush();
        }
    }

    /// Promote variants loaded lazily from disk into RAM without rewriting them to disk.
    fn promote_from_disk(&mut self, key: &str, mut variants: Vec<Entry>) {
        if self.max_size == 0 || variants.is_empty() {
            return;
        }
        let mut total_add = 0usize;
        for e in &mut variants {
            self.clock += 1;
            e.last_used = self.clock;
            total_add += e.size() + key.len();
        }
        if total_add > self.max_size / 2 {
            return; // Keep giant entries disk-resident without thrashing RAM.
        }
        let has_nvs = variants.iter().any(|e| e.no_vary_search.is_some());
        if let Some(old) = self.entries.insert(key.to_string(), variants) {
            for e in old {
                self.size = self.size.saturating_sub(e.size() + key.len());
            }
        }
        if has_nvs {
            let (base, _) = split_cache_key_query(key);
            let list = self.nvs_index.entry(base.to_string()).or_default();
            if !list.iter().any(|k| k == key) {
                list.push(key.to_string());
            }
        }
        self.size += total_add;
        self.evict();
    }

    /// The stored response for `url` that was selected by matching headers
    /// (falling back to `No-Vary-Search` query-normalized lookup, then persistent disk cache).
    pub fn lookup(&mut self, url: &str, request_headers: &Headers) -> Option<Entry> {
        self.clock += 1;
        if let Some(variants) = self.entries.get_mut(url) {
            if let Some(entry) = variants.iter_mut().find(|e| e.matches(request_headers)) {
                entry.last_used = self.clock;
                return Some(entry.clone());
            }
        }
        // Check RAM No-Vary-Search candidates sharing the same base key (before '?').
        let (base, req_query) = split_cache_key_query(url);
        if let Some(candidates) = self.nvs_index.get(base).cloned() {
            for stored_key in candidates {
                if stored_key == url {
                    continue;
                }
                let (_, stored_query) = split_cache_key_query(&stored_key);
                if let Some(variants) = self.entries.get_mut(&stored_key) {
                    if let Some(entry) = variants.iter_mut().find(|e| {
                        e.no_vary_search
                            .as_ref()
                            .is_some_and(|nvs| nvs.matches_queries(stored_query, req_query))
                            && e.matches(request_headers)
                    }) {
                        entry.last_used = self.clock;
                        return Some(entry.clone());
                    }
                }
            }
        }
        // Fall back to persistent disk cache on RAM miss.
        let disk_variants = self.disk.as_ref().and_then(|d| d.load(url));
        if let Some(variants) = disk_variants {
            let matched = variants.iter().find(|e| e.matches(request_headers)).cloned();
            self.promote_from_disk(url, variants);
            if matched.is_some() {
                return matched;
            }
        }
        // Check on-disk No-Vary-Search candidates if any exist for `base`.
        let disk_nvs = self.disk.as_ref().map(|d| d.nvs_candidates(base)).unwrap_or_default();
        for stored_key in disk_nvs {
            if stored_key == url || self.entries.contains_key(&stored_key) {
                continue;
            }
            let (_, stored_query) = split_cache_key_query(&stored_key);
            if let Some(variants) = self.disk.as_ref().and_then(|d| d.load(&stored_key)) {
                let matched = variants
                    .iter()
                    .find(|e| {
                        e.no_vary_search
                            .as_ref()
                            .is_some_and(|nvs| nvs.matches_queries(stored_query, req_query))
                            && e.matches(request_headers)
                    })
                    .cloned();
                self.promote_from_disk(&stored_key, variants);
                if matched.is_some() {
                    return matched;
                }
            }
        }
        None
    }

    /// Store `entry`, replacing what the same request would have found.
    pub fn store(&mut self, url: &str, mut entry: Entry, request_headers: &Headers) {
        // Do not clobber a stored complete 200 entry with a partial 206 entry.
        if entry.status == 206 {
            if let Some(variants) = self.entries.get(url) {
                if variants.iter().any(|e| e.status == 200 && e.matches(request_headers)) {
                    return;
                }
            }
        }
        self.remove_where(url, |e| e.matches(request_headers), false);
        let size = entry.size() + url.len();
        if size > self.max_size / 4 {
            // Too big for RAM budget, but still persist to disk cache if configured.
            if self.max_size > 0 {
                if let Some(ref disk) = self.disk {
                    disk.store(url, std::slice::from_ref(&entry));
                }
            }
            return;
        }
        self.clock += 1;
        entry.last_used = self.clock;
        let has_nvs = entry.no_vary_search.is_some();
        let variants = self.entries.entry(url.to_string()).or_default();
        if variants.len() >= MAX_VARIANTS {
            let oldest = variants.iter().enumerate().min_by_key(|(_, e)| e.last_used).map(|(i, _)| i);
            if let Some(index) = oldest {
                self.size = self.size.saturating_sub(variants[index].size() + url.len());
                variants.remove(index);
            }
        }
        variants.push(entry);
        if let Some(ref disk) = self.disk {
            disk.store(url, variants);
        }
        if has_nvs {
            let (base, _) = split_cache_key_query(url);
            let list = self.nvs_index.entry(base.to_string()).or_default();
            if !list.iter().any(|k| k == url) {
                list.push(url.to_string());
            }
        }
        self.size += size;
        self.evict();
    }

    /// Forget what this request would have found (its replacement may not be stored).
    pub fn remove_matching(&mut self, url: &str, request_headers: &Headers) {
        self.remove_where(url, |e| e.matches(request_headers), true);
    }

    /// Forget everything stored for `url` (after an unsafe request to it).
    pub fn invalidate(&mut self, url: &str) {
        self.remove_where(url, |_| true, true);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.nvs_index.clear();
        self.size = 0;
        if let Some(ref disk) = self.disk {
            disk.clear();
        }
    }

    pub fn set_max_size(&mut self, max_size: usize) {
        self.max_size = max_size;
        self.evict();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.values().map(Vec::len).sum()
    }

    fn remove_where(&mut self, url: &str, doomed: impl Fn(&Entry) -> bool, sync_disk: bool) {
        if let Some(variants) = self.entries.get_mut(url) {
            let mut freed = 0;
            variants.retain(|e| {
                let remove = doomed(e);
                if remove {
                    freed += e.size() + url.len();
                }
                !remove
            });
            let empty = variants.is_empty();
            let still_has_nvs = variants.iter().any(|e| e.no_vary_search.is_some());
            if sync_disk {
                if let Some(ref disk) = self.disk {
                    if empty {
                        disk.remove(url);
                    } else {
                        disk.store(url, variants);
                    }
                }
            }
            if empty {
                self.entries.remove(url);
            }
            if empty || !still_has_nvs {
                let (base, _) = split_cache_key_query(url);
                if let Some(list) = self.nvs_index.get_mut(base) {
                    list.retain(|k| k != url);
                    if list.is_empty() {
                        self.nvs_index.remove(base);
                    }
                }
            }
            self.size = self.size.saturating_sub(freed);
        } else if sync_disk {
            // Entry might be disk-resident only (evicted from RAM earlier or after restart).
            if let Some(ref disk) = self.disk {
                disk.remove(url);
            }
        }
    }

    /// Drop least recently used entries from RAM until it fits its budget (never deletes from disk).
    fn evict(&mut self) {
        while self.size > self.max_size {
            let oldest = self
                .entries
                .iter()
                .flat_map(|(url, variants)| variants.iter().map(move |e| (e.last_used, url)))
                .min_by_key(|(used, _)| *used)
                .map(|(used, url)| (used, url.clone()));
            let Some((used, url)) = oldest else {
                self.size = 0;
                return;
            };
            self.remove_where(&url, |e| e.last_used == used, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 1_700_000_000; // Tue, 14 Nov 2023 22:13:20 GMT
    const DATE: &str = "Tue, 14 Nov 2023 22:13:20 GMT";

    fn headers(fields: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (n, v) in fields {
            h.push(*n, *v);
        }
        h
    }

    fn entry(status: u16, fields: &[(&str, &str)]) -> Option<Entry> {
        Entry::new(status, "OK", &headers(fields), b"body".to_vec(), &Headers::new(), T, T)
    }

    #[test]
    fn cache_control_parsing() {
        let cc = CacheControl::parse(&headers(&[("Cache-Control", "Public, MAX-AGE=\"60\" , immutable"), ("cache-control", "must-revalidate")]));
        assert_eq!(cc, CacheControl { max_age: Some(60), public: true, must_revalidate: true, immutable: true, ..Default::default() });
        let cc = CacheControl::parse(&headers(&[("Cache-Control", "no-cache=\"set-cookie\", private, no-store, max-age=x, s-maxage=9")]));
        assert_eq!(cc, CacheControl { max_age: Some(0), no_cache: true, private: true, no_store: true, ..Default::default() });
    }

    #[test]
    fn what_is_stored() {
        assert!(entry(200, &[("Cache-Control", "max-age=60")]).is_some());
        assert!(entry(200, &[("Cache-Control", "private, max-age=60")]).is_some());
        assert!(entry(200, &[("ETag", "\"x\"")]).is_some());
        assert!(entry(404, &[("Cache-Control", "max-age=60")]).is_some());
        assert!(entry(301, &[("Location", "/x")]).is_some());
        assert!(entry(301, &[("Cache-Control", "private"), ("Location", "/x")]).is_none());
        assert!(entry(200, &[]).is_none());
        assert!(entry(404, &[]).is_none());
        assert!(entry(200, &[("Cache-Control", "no-store, max-age=60")]).is_none());
        assert!(entry(200, &[("Cache-Control", "max-age=60"), ("Vary", "*")]).is_none());
        // RFC 9111 §3: non-default status codes are storable when explicit freshness or `public` is present.
        assert!(entry(302, &[("Cache-Control", "max-age=60")]).is_some());
        assert!(entry(500, &[("Cache-Control", "max-age=60")]).is_some());
        assert!(entry(299, &[("Date", DATE), ("Expires", "Tue, 14 Nov 2023 22:15:00 GMT")]).is_some());
        assert!(entry(299, &[("Date", DATE), ("Last-Modified", "Tue, 14 Nov 2023 21:13:20 GMT"), ("Cache-Control", "public")]).is_some());
        // Without explicit freshness or `public`, non-default status codes are NOT heuristically cached.
        assert!(entry(299, &[("Date", DATE), ("Last-Modified", "Tue, 14 Nov 2023 21:13:20 GMT")]).is_none());
        assert!(entry(503, &[("Date", DATE), ("Last-Modified", "Tue, 14 Nov 2023 21:13:20 GMT")]).is_none());
        // Stale-while-revalidate with max-age=0 and no validators is still storable.
        assert!(entry(200, &[("Cache-Control", "private, max-age=0, stale-while-revalidate=60")]).is_some());
        // All RFC 9111 §6.1 heuristically cacheable status codes are storable.
        for status in [200, 203, 204, 206, 300, 301, 308, 404, 405, 410, 414, 501] {
            assert!(entry(status, &[("Cache-Control", "max-age=60")]).is_some(), "status {status}");
        }
    }

    #[test]
    fn freshness() {
        let e = entry(200, &[("Cache-Control", "max-age=60"), ("Expires", "0")]).unwrap();
        assert_eq!(e.freshness_lifetime(), 60);
        assert!(e.is_fresh(T + 59) && !e.is_fresh(T + 60));
        // Age counts against the lifetime.
        let e = entry(200, &[("Cache-Control", "max-age=60"), ("Age", "50")]).unwrap();
        assert_eq!(e.current_age(T + 5), 55);
        assert!(e.is_fresh(T + 9) && !e.is_fresh(T + 10));
        // So does a Date in the past.
        let e = entry(200, &[("Cache-Control", "max-age=60"), ("Date", "Tue, 14 Nov 2023 22:12:50 GMT")]).unwrap();
        assert_eq!(e.current_age(T), 30);
        // Expires relative to Date.
        let e = entry(200, &[("Date", DATE), ("Expires", "Tue, 14 Nov 2023 22:15:00 GMT")]).unwrap();
        assert_eq!(e.freshness_lifetime(), 100);
        let e = entry(200, &[("Date", DATE), ("Expires", "-1"), ("ETag", "\"a\"")]).unwrap();
        assert_eq!(e.freshness_lifetime(), 0);
        // Heuristic: a tenth of the time since the last change, at most a day.
        let e = entry(200, &[("Date", DATE), ("Last-Modified", "Tue, 14 Nov 2023 21:13:20 GMT")]).unwrap();
        assert_eq!(e.freshness_lifetime(), 360);
        let e = entry(200, &[("Date", DATE), ("Last-Modified", "Tue, 14 Nov 2003 21:13:20 GMT")]).unwrap();
        assert_eq!(e.freshness_lifetime(), MAX_HEURISTIC_LIFETIME);
        // no-cache is stored but never fresh.
        let e = entry(200, &[("Cache-Control", "no-cache, max-age=60"), ("ETag", "\"a\"")]).unwrap();
        assert!(!e.is_fresh(T));
        assert_eq!(e.validators(), vec![("If-None-Match", "\"a\"".to_string())]);
    }

    #[test]
    fn not_modified_updates_headers() {
        let mut e = entry(200, &[("Cache-Control", "max-age=1"), ("ETag", "\"a\""), ("Content-Length", "4"), ("Age", "7"), ("X-Old", "1")]).unwrap();
        assert!(!e.is_fresh(T + 100));
        e.update(&headers(&[("Cache-Control", "max-age=500"), ("ETag", "\"b\""), ("Content-Length", "0"), ("X-New", "2")]), T + 100, T + 100);
        assert!(e.is_fresh(T + 150));
        assert_eq!(e.headers.get("etag"), Some("\"b\""));
        assert_eq!(e.headers.get("content-length"), Some("4"));
        assert_eq!(e.headers.get("x-old"), Some("1"));
        assert_eq!(e.headers.get("x-new"), Some("2"));
        assert_eq!(e.headers.get("age"), None);
        assert_eq!(e.headers.get_all("cache-control").count(), 1);
    }

    #[test]
    fn vary_selects_variants() {
        let mut cache = Cache::new(1 << 20);
        let response = headers(&[("Cache-Control", "max-age=60"), ("Vary", "Accept-Language, X-Missing")]);
        let swedish = headers(&[("Accept-Language", "sv")]);
        let english = headers(&[("Accept-Language", "en")]);
        let store = |cache: &mut Cache, request: &Headers, body: &[u8]| {
            let e = Entry::new(200, "OK", &response, body.to_vec(), request, T, T).unwrap();
            cache.store("http://x/", e, request);
        };
        store(&mut cache, &swedish, b"hej");
        assert_eq!(*cache.lookup("http://x/", &swedish).unwrap().body, b"hej");
        assert!(cache.lookup("http://x/", &english).is_none());
        assert!(cache.lookup("http://x/", &headers(&[("Accept-Language", "sv"), ("X-Missing", "1")])).is_none());
        assert!(cache.lookup("http://y/", &swedish).is_none());
        store(&mut cache, &english, b"hello");
        store(&mut cache, &swedish, b"hej igen");
        assert_eq!(cache.len(), 2);
        assert_eq!(*cache.lookup("http://x/", &swedish).unwrap().body, b"hej igen");
        assert_eq!(*cache.lookup("http://x/", &english).unwrap().body, b"hello");
        cache.invalidate("http://x/");
        assert_eq!((cache.len(), cache.size), (0, 0));
    }

    #[test]
    fn least_recently_used_goes_first() {
        let mut cache = Cache::new(8000);
        let none = Headers::new();
        let put = |cache: &mut Cache, url: &str| {
            let e = Entry::new(200, "OK", &headers(&[("Cache-Control", "max-age=60")]), vec![0; 1500], &none, T, T).unwrap();
            cache.store(url, e, &none);
        };
        for url in ["a", "b", "c", "d"] {
            put(&mut cache, url);
        }
        assert_eq!(cache.len(), 4);
        assert!(cache.lookup("a", &none).is_some()); // now "b" is the oldest
        put(&mut cache, "e");
        assert!(cache.lookup("b", &none).is_none());
        assert!(cache.lookup("a", &none).is_some() && cache.lookup("e", &none).is_some());
        assert!(cache.size <= 8000);
        // Too big to be worth it.
        let e = Entry::new(200, "OK", &headers(&[("Cache-Control", "max-age=60")]), vec![0; 3000], &none, T, T).unwrap();
        cache.store("huge", e, &none);
        assert!(cache.lookup("huge", &none).is_none());
        cache.set_max_size(0);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn request_cache_control_and_pragma() {
        let e = entry(200, &[("Cache-Control", "max-age=60")]).unwrap();
        let none = Headers::new();
        assert!(e.can_serve(T + 30, &none));

        // Request max-age=20 rejects an entry of age 30, accepts age 20; max-age=0 forces revalidation.
        assert!(e.can_serve(T + 20, &headers(&[("Cache-Control", "max-age=20")])));
        assert!(!e.can_serve(T + 21, &headers(&[("Cache-Control", "max-age=20")])));
        assert!(!e.can_serve(T, &headers(&[("Cache-Control", "max-age=0")])));

        // Request no-cache forces revalidation.
        assert!(!e.can_serve(T + 10, &headers(&[("Cache-Control", "no-cache")])));

        // Pragma: no-cache forces revalidation only when Cache-Control is absent (RFC 9111 §5.4).
        assert!(!e.can_serve(T + 10, &headers(&[("Pragma", "no-cache")])));
        assert!(e.can_serve(T + 10, &headers(&[("Pragma", "no-cache"), ("Cache-Control", "max-age=60")])));

        // Request min-fresh requires at least N seconds of remaining freshness.
        assert!(e.can_serve(T + 40, &headers(&[("Cache-Control", "min-fresh=20")])));
        assert!(!e.can_serve(T + 41, &headers(&[("Cache-Control", "min-fresh=20")])));

        // Request max-stale allows stale responses within limit (or unbounded without value).
        assert!(!e.can_serve(T + 70, &none));
        assert!(e.can_serve(T + 70, &headers(&[("Cache-Control", "max-stale")])));
        assert!(e.can_serve(T + 70, &headers(&[("Cache-Control", "max-stale=10")])));
        assert!(!e.can_serve(T + 71, &headers(&[("Cache-Control", "max-stale=10")])));

        // Response must-revalidate overrides max-stale.
        let mr = entry(200, &[("Cache-Control", "max-age=60, must-revalidate")]).unwrap();
        assert!(!mr.can_serve(T + 70, &headers(&[("Cache-Control", "max-stale")])));

        // only-if-cached is parsed.
        assert!(CacheControl::parse(&headers(&[("Cache-Control", "only-if-cached")])).only_if_cached);
    }

    #[test]
    fn stale_while_revalidate_and_stale_if_error() {
        let none = Headers::new();
        let swr = entry(200, &[("Cache-Control", "max-age=60, stale-while-revalidate=30")]).unwrap();
        assert!(swr.can_serve(T + 59, &none));
        assert!(swr.can_serve(T + 60, &none));
        assert!(swr.can_serve(T + 90, &none));
        assert!(!swr.can_serve(T + 91, &none));

        // must-revalidate prevents stale-while-revalidate.
        let swr_mr = entry(200, &[("Cache-Control", "max-age=60, must-revalidate, stale-while-revalidate=30")]).unwrap();
        assert!(!swr_mr.can_serve(T + 65, &none));

        // stale-if-error allows serving stale within window on origin error.
        let sie = entry(200, &[("Cache-Control", "max-age=60, stale-if-error=120")]).unwrap();
        assert!(!sie.can_serve_stale_on_error(T + 30, &none)); // still fresh
        assert!(sie.can_serve_stale_on_error(T + 60, &none));
        assert!(sie.can_serve_stale_on_error(T + 180, &none));
        assert!(!sie.can_serve_stale_on_error(T + 181, &none));
        // Request stale-if-error can also allow (or tighten) the window.
        assert!(sie.can_serve_stale_on_error(T + 70, &headers(&[("Cache-Control", "stale-if-error=10")])));
        assert!(!sie.can_serve_stale_on_error(T + 71, &headers(&[("Cache-Control", "stale-if-error=10")])));
    }

    #[test]
    fn normalized_vary_matching() {
        let mut cache = Cache::new(1 << 20);
        let response = headers(&[("Cache-Control", "max-age=60"), ("Vary", "Accept-Language, accept-language")]);
        let req1 = headers(&[("Accept-Language", "  en,   \t sv  ")]);
        let e = Entry::new(200, "OK", &response, b"ok".to_vec(), &req1, T, T).unwrap();
        cache.store("http://x/", e, &req1);

        // Collapsed whitespace matches.
        let req2 = headers(&[("Accept-Language", "en, sv")]);
        assert!(cache.lookup("http://x/", &req2).is_some());

        // Multiple field lines combined with ", " match.
        let req3 = headers(&[("Accept-Language", "en"), ("Accept-Language", "sv")]);
        assert!(cache.lookup("http://x/", &req3).is_some());

        // Different value does not match.
        let req4 = headers(&[("Accept-Language", "en, de")]);
        assert!(cache.lookup("http://x/", &req4).is_none());
    }

    #[test]
    fn request_no_store_bypasses_cached_entry() {
        let e = entry(200, &[("Cache-Control", "max-age=3600")]).unwrap();
        assert!(!e.can_serve(T + 10, &headers(&[("Cache-Control", "no-store")])));
    }

    #[test]
    fn no_vary_search_matching() {
        let mut cache = Cache::new(1 << 20);
        let none = Headers::new();

        // key-order
        let e1 = Entry::new(
            200,
            "OK",
            &headers(&[("Cache-Control", "max-age=60"), ("No-Vary-Search", "key-order")]),
            b"ordered".to_vec(),
            &none,
            T,
            T,
        )
        .unwrap();
        cache.store("site\0http://x/a?a=1&b=2", e1, &none);
        assert_eq!(*cache.lookup("site\0http://x/a?b=2&a=1", &none).unwrap().body, b"ordered");
        assert!(cache.lookup("site\0http://x/a?a=1&b=3", &none).is_none());

        // params=("utm")
        let e2 = Entry::new(
            200,
            "OK",
            &headers(&[("Cache-Control", "max-age=60"), ("No-Vary-Search", "params=(\"utm\"), key-order")]),
            b"utm".to_vec(),
            &none,
            T,
            T,
        )
        .unwrap();
        cache.store("site\0http://x/b?utm=x&b=2&a=1", e2, &none);
        assert_eq!(*cache.lookup("site\0http://x/b?a=1&b=2&utm=y", &none).unwrap().body, b"utm");
        assert!(cache.lookup("site\0http://x/b?a=1&b=9&utm=y", &none).is_none());

        // params, except=("id")
        let e3 = Entry::new(
            200,
            "OK",
            &headers(&[("Cache-Control", "max-age=60"), ("No-Vary-Search", "params, except=(\"id\")")]),
            b"except".to_vec(),
            &none,
            T,
            T,
        )
        .unwrap();
        cache.store("site\0http://x/c?id=42&noise=1", e3, &none);
        assert_eq!(*cache.lookup("site\0http://x/c?id=42&noise=2", &none).unwrap().body, b"except");
        assert!(cache.lookup("site\0http://x/c?id=99&noise=1", &none).is_none());

        // Invalid combinations fall back to exact match.
        assert!(NoVarySearch::parse(&headers(&[("No-Vary-Search", "params=(\"a\"), except=(\"b\")")])).is_none());
        assert!(NoVarySearch::parse(&headers(&[("No-Vary-Search", "except=(\"a\")")])).is_none());
    }

    #[test]
    fn partial_content_and_range_serving() {
        let url = slop_url::Url::parse("http://example.com/file").unwrap();
        let full = Entry::new(200, "OK", &headers(&[("Cache-Control", "max-age=60")]), b"0123456789A".to_vec(), &Headers::new(), T, T).unwrap();

        let r1 = full.serve_range(&url, ByteRange::parse("bytes=0-1").unwrap()).unwrap();
        assert_eq!((r1.status, r1.body.as_slice(), r1.headers.get("content-range")), (206, &b"01"[..], Some("bytes 0-1/11")));

        let r2 = full.serve_range(&url, ByteRange::parse("bytes=1-").unwrap()).unwrap();
        assert_eq!((r2.status, r2.body.as_slice()), (206, &b"123456789A"[..]));

        let r3 = full.serve_range(&url, ByteRange::parse("bytes=-1").unwrap()).unwrap();
        assert_eq!((r3.status, r3.body.as_slice()), (206, &b"A"[..]));

        // Serving sub-ranges from a cached 206 entry.
        let partial = Entry::new(
            206,
            "Partial Content",
            &headers(&[("Cache-Control", "max-age=60"), ("Content-Range", "bytes 4-9/10")]),
            b"01234".to_vec(),
            &Headers::new(),
            T,
            T,
        )
        .unwrap();
        assert_eq!(partial.serve_range(&url, ByteRange::parse("bytes=-5").unwrap()).unwrap().body, b"01234");
        assert_eq!(partial.serve_range(&url, ByteRange::parse("bytes=6-8").unwrap()).unwrap().body, b"234");
        assert_eq!(partial.serve_range(&url, ByteRange::parse("bytes=6-").unwrap()).unwrap().body, b"234");
        assert_eq!(partial.serve_range(&url, ByteRange::parse("bytes=-1").unwrap()).unwrap().body, b"4");

        // Prefix 206 reports completion offset.
        let prefix = Entry::new(
            206,
            "Partial Content",
            &headers(&[("Cache-Control", "max-age=60"), ("Content-Range", "bytes 0-4/10")]),
            b"01234".to_vec(),
            &Headers::new(),
            T,
            T,
        )
        .unwrap();
        assert_eq!(prefix.completion_offset(), Some(5));
    }
}
