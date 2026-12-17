//! Power-tools for the DevTools Network tab:
//! - Request interception: Block URL patterns, Mock responses (status/CT/body/delay),
//!   and network throttling profiles (Online, Fast 3G, Slow 3G, Offline).
//! - First-party domain filtering (`is_first_party`).
//! - `Copy as cURL` and `Copy as fetch()`.
//! - Sanitized HAR 1.2 export (automatically redacting tokens, cookies, and auth headers).
//! - Edit & Resend request builder.

use crate::bugreport::{NetEntry, redact_header, redact_url};
use crate::devtools_inspect::json_str;
use slop_net::{Headers, InterceptAction, Interceptor, Request, RequestOptions, Response};
use slop_url::Url;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------
// Request Blocking, Response Mocking & Throttling

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThrottleProfile {
    Online,
    Fast3G,
    Slow3G,
    Offline,
}

impl ThrottleProfile {
    pub fn label(self) -> &'static str {
        match self {
            ThrottleProfile::Online => "Online",
            ThrottleProfile::Fast3G => "Fast 3G",
            ThrottleProfile::Slow3G => "Slow 3G",
            ThrottleProfile::Offline => "Offline",
        }
    }

    pub fn next(self) -> Self {
        match self {
            ThrottleProfile::Online => ThrottleProfile::Fast3G,
            ThrottleProfile::Fast3G => ThrottleProfile::Slow3G,
            ThrottleProfile::Slow3G => ThrottleProfile::Offline,
            ThrottleProfile::Offline => ThrottleProfile::Online,
        }
    }

    fn code(self) -> u32 {
        match self {
            ThrottleProfile::Online => 0,
            ThrottleProfile::Fast3G => 1,
            ThrottleProfile::Slow3G => 2,
            ThrottleProfile::Offline => 3,
        }
    }

    fn from_code(code: u32) -> Self {
        match code {
            1 => ThrottleProfile::Fast3G,
            2 => ThrottleProfile::Slow3G,
            3 => ThrottleProfile::Offline,
            _ => ThrottleProfile::Online,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetRuleKind {
    Block,
    Mock {
        status: u16,
        content_type: String,
        body: String,
        delay_ms: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetRule {
    pub id: u64,
    pub enabled: bool,
    pub pattern: String,
    pub kind: NetRuleKind,
}

static NEXT_RULE_ID: AtomicU64 = AtomicU64::new(1);
static HAS_ACTIVE_INTERCEPT: AtomicBool = AtomicBool::new(false);
static THROTTLE_CODE: AtomicU32 = AtomicU32::new(0);
static RULES: Mutex<Vec<NetRule>> = Mutex::new(Vec::new());

fn refresh_active_flag(rules: &[NetRule]) {
    let any = THROTTLE_CODE.load(Ordering::Relaxed) != 0 || rules.iter().any(|r| r.enabled);
    HAS_ACTIVE_INTERCEPT.store(any, Ordering::Release);
}

pub fn set_throttle(profile: ThrottleProfile) {
    THROTTLE_CODE.store(profile.code(), Ordering::Relaxed);
    let rules = RULES.lock().unwrap_or_else(|e| e.into_inner());
    refresh_active_flag(&rules);
}

pub fn throttle() -> ThrottleProfile {
    ThrottleProfile::from_code(THROTTLE_CODE.load(Ordering::Relaxed))
}

pub fn add_block_rule(pattern: impl Into<String>) -> u64 {
    let id = NEXT_RULE_ID.fetch_add(1, Ordering::Relaxed);
    let mut rules = RULES.lock().unwrap_or_else(|e| e.into_inner());
    let pat = pattern.into();
    if let Some(existing) = rules.iter_mut().find(|r| r.pattern == pat && matches!(r.kind, NetRuleKind::Block)) {
        existing.enabled = true;
        let eid = existing.id;
        refresh_active_flag(&rules);
        return eid;
    }
    rules.push(NetRule { id, enabled: true, pattern: pat, kind: NetRuleKind::Block });
    refresh_active_flag(&rules);
    id
}

pub fn add_mock_rule(
    pattern: impl Into<String>,
    status: u16,
    content_type: impl Into<String>,
    body: impl Into<String>,
    delay_ms: u32,
) -> u64 {
    let id = NEXT_RULE_ID.fetch_add(1, Ordering::Relaxed);
    let mut rules = RULES.lock().unwrap_or_else(|e| e.into_inner());
    let pat = pattern.into();
    // Replace any previous mock for the exact same pattern so re-mocking updates cleanly.
    rules.retain(|r| !(r.pattern == pat && matches!(r.kind, NetRuleKind::Mock { .. })));
    rules.push(NetRule {
        id,
        enabled: true,
        pattern: pat,
        kind: NetRuleKind::Mock {
            status,
            content_type: content_type.into(),
            body: body.into(),
            delay_ms,
        },
    });
    refresh_active_flag(&rules);
    id
}

pub fn clear_rules() {
    let mut rules = RULES.lock().unwrap_or_else(|e| e.into_inner());
    rules.clear();
    refresh_active_flag(&rules);
}

#[allow(dead_code)]
pub fn list_rules() -> Vec<NetRule> {
    RULES.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn active_rule_count() -> usize {
    RULES.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|r| r.enabled).count()
}

/// Case-insensitive substring or `*` glob matcher for DevTools request rules.
pub fn pattern_matches(pattern: &str, url: &str) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    let u = url.to_ascii_lowercase();
    if !p.contains('*') {
        return u.contains(&p);
    }
    let parts: Vec<&str> = p.split('*').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    let mut pos = 0usize;
    for part in parts {
        let Some(found) = u[pos..].find(part) else {
            return false;
        };
        pos += found + part.len();
    }
    true
}

fn evaluate_rules(rules: &[NetRule], throttle_profile: ThrottleProfile, url: &Url) -> Option<InterceptAction> {
    if throttle_profile == ThrottleProfile::Offline {
        return Some(InterceptAction::Block);
    }
    let url_str = url.to_string();
    for rule in rules.iter().rev() {
        if !rule.enabled {
            continue;
        }
        if pattern_matches(&rule.pattern, &url_str) {
            return match &rule.kind {
                NetRuleKind::Block => Some(InterceptAction::Block),
                NetRuleKind::Mock { status, content_type, body, delay_ms } => {
                    if *delay_ms > 0 {
                        std::thread::sleep(Duration::from_millis((*delay_ms).min(15_000) as u64));
                    }
                    let mut headers = Headers::new();
                    let ct = if content_type.trim().is_empty() {
                        "application/json; charset=utf-8"
                    } else {
                        content_type.trim()
                    };
                    headers.push("Content-Type", ct);
                    headers.push("Content-Length", body.len().to_string());
                    headers.push("Access-Control-Allow-Origin", "*");
                    headers.push("X-SlopBrowse-Mock", "1");
                    let reason = match *status {
                        200 => "OK",
                        201 => "Created",
                        204 => "No Content",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        500 => "Internal Server Error",
                        502 => "Bad Gateway",
                        503 => "Service Unavailable",
                        _ => "Mocked",
                    };
                    Some(InterceptAction::Mock(Response {
                        url: url.clone(),
                        status: *status,
                        reason: reason.into(),
                        headers,
                        body: body.as_bytes().to_vec(),
                    }))
                }
            };
        }
    }
    match throttle_profile {
        ThrottleProfile::Fast3G => std::thread::sleep(Duration::from_millis(180)),
        ThrottleProfile::Slow3G => std::thread::sleep(Duration::from_millis(650)),
        ThrottleProfile::Online | ThrottleProfile::Offline => {}
    }
    None
}

/// Returns the `slop_net::Interceptor` wired into `App`'s HTTP client.
pub fn net_interceptor() -> Interceptor {
    Arc::new(|_method: &str, url: &Url, _options: &RequestOptions| -> Option<InterceptAction> {
        if !HAS_ACTIVE_INTERCEPT.load(Ordering::Acquire) {
            return None;
        }
        let throttle_profile = throttle();
        let rules = RULES.lock().unwrap_or_else(|e| e.into_inner()).clone();
        evaluate_rules(&rules, throttle_profile, url)
    })
}

/// Suggests a sensible default URL pattern when blocking/mocking a network entry
/// (host + path, dropping volatile query parameters).
pub fn default_rule_pattern(url: &str) -> String {
    if let Ok(u) = Url::parse(url) {
        let host = u.host().unwrap_or("");
        let path = u.path();
        if !host.is_empty() {
            return format!("{host}{path}");
        }
    }
    url.split('?').next().unwrap_or(url).to_string()
}

// ---------------------------------------------------------------------
// First-Party Filter

/// Returns `true` when `entry_url` shares the same registrable domain (eTLD+1) as `page_url`.
pub fn is_first_party(entry_url: &str, page_url: Option<&str>) -> bool {
    let Some(page) = page_url.and_then(|s| Url::parse(s).ok()) else {
        return true;
    };
    let Some(page_host) = page.host().filter(|h| !h.is_empty()) else {
        return true;
    };
    let Ok(entry) = Url::parse(entry_url) else {
        return true;
    };
    let Some(entry_host) = entry.host().filter(|h| !h.is_empty()) else {
        return true;
    };
    if page_host.eq_ignore_ascii_case(entry_host) {
        return true;
    }
    slop_net::site(page_host)
        .eq_ignore_ascii_case(&slop_net::site(entry_host))
}

// ---------------------------------------------------------------------
// Copy as cURL / Copy as fetch()

fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn format_as_curl(entry: &NetEntry) -> String {
    let mut out = String::from("curl ");
    if !entry.method.eq_ignore_ascii_case("GET") {
        let _ = write!(out, "-X {} ", entry.method.to_ascii_uppercase());
    }
    out.push_str(&sh_single_quote(&entry.url));
    if !entry.referrer.is_empty() {
        let _ = write!(out, " \\\n  -H {}", sh_single_quote(&format!("Referer: {}", entry.referrer)));
    }
    out
}

pub fn format_as_fetch(entry: &NetEntry) -> String {
    let mut opts = Vec::new();
    opts.push(format!("  method: {}", json_str(&entry.method)));
    if !entry.referrer.is_empty() {
        opts.push(format!("  referrer: {}", json_str(&entry.referrer)));
    }
    opts.push("  credentials: \"include\"".into());
    format!("fetch({}, {{\n{}\n}});", json_str(&entry.url), opts.join(",\n"))
}

// ---------------------------------------------------------------------
// Sanitized HAR 1.2 Export

/// Exports `entries` as a valid HAR 1.2 JSON document with sensitive URL tokens
/// and auth/cookie headers redacted via `bugreport::redact_url` and `redact_header`.
pub fn export_sanitized_har(entries: &[NetEntry], page_url: &str) -> String {
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let iso_now = format_iso_utc(now_secs);
    let safe_page = redact_url(page_url);
    let mut out = String::with_capacity(entries.len() * 380 + 512);
    let _ = write!(
        out,
        "{{\"log\":{{\"version\":\"1.2\",\"creator\":{{\"name\":\"SlopBrowse DevTools\",\"version\":\"0.1.0\"}},\"comment\":\"Sanitized HAR export (sensitive tokens, cookies, and authorization headers redacted)\",\"pages\":[{{\"startedDateTime\":{},\"id\":\"page_1\",\"title\":{},\"pageTimings\":{{}}}}],\"entries\":[",
        json_str(&iso_now),
        json_str(&safe_page),
    );
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let safe_url = redact_url(&e.url);
        let status = e.status.unwrap_or(0);
        let status_text = if e.blocked {
            "Blocked"
        } else if let Some(err) = &e.error {
            err.as_str()
        } else if status == 200 {
            "OK"
        } else {
            ""
        };
        let mut req_headers = String::from("[");
        if !e.referrer.is_empty() {
            let _ = write!(
                req_headers,
                "{{\"name\":\"Referer\",\"value\":{}}}",
                json_str(&redact_url(&e.referrer))
            );
        }
        req_headers.push(']');

        let mut resp_headers = String::from("[");
        for (hi, (k, v)) in e.headers.iter().enumerate() {
            if hi > 0 {
                resp_headers.push(',');
            }
            let safe_v = redact_header(k, v);
            let _ = write!(resp_headers, "{{\"name\":{},\"value\":{}}}", json_str(k), json_str(&safe_v));
        }
        resp_headers.push(']');

        let mut content = format!(
            "{{\"size\":{},\"mimeType\":{}",
            e.bytes,
            json_str(&e.content_type),
        );
        if let Some(text) = &e.body_preview {
            let _ = write!(content, ",\"text\":{}", json_str(text));
        }
        content.push('}');

        let _ = write!(
            out,
            "{{\"pageref\":\"page_1\",\"startedDateTime\":{},\"time\":{:.2},\"request\":{{\"method\":{},\"url\":{},\"httpVersion\":\"HTTP/1.1\",\"cookies\":[],\"headers\":{},\"queryString\":[],\"headersSize\":-1,\"bodySize\":-1}},\"response\":{{\"status\":{},\"statusText\":{},\"httpVersion\":\"HTTP/1.1\",\"cookies\":[],\"headers\":{},\"content\":{},\"redirectURL\":\"\",\"headersSize\":-1,\"bodySize\":{}}},\"cache\":{{}},\"timings\":{{\"send\":0,\"wait\":{:.2},\"receive\":0}}}}",
            json_str(&iso_now),
            e.elapsed_ms,
            json_str(&e.method),
            json_str(&safe_url),
            req_headers,
            status,
            json_str(status_text),
            resp_headers,
            content,
            e.bytes,
            e.elapsed_ms,
        );
    }
    out.push_str("]}}");
    out
}

fn format_iso_utc(secs: u64) -> String {
    // Civil date from Unix days (Howard Hinnant's algorithm)
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.000Z")
}

// ---------------------------------------------------------------------
// Edit & Resend Request Builder

#[derive(Clone, Debug)]
pub struct EditResendDraft {
    pub method: String,
    pub url: String,
    pub headers: String,
    pub body: String,
    pub status_msg: String,
}

impl EditResendDraft {
    pub fn from_entry(entry: &NetEntry) -> Self {
        let mut headers = String::new();
        if !entry.referrer.is_empty() {
            let _ = writeln!(headers, "Referer: {}", entry.referrer);
        }
        headers.push_str("Accept: */*");
        Self {
            method: entry.method.clone(),
            url: entry.url.clone(),
            headers,
            body: String::new(),
            status_msg: String::new(),
        }
    }

    pub fn cycle_method(&mut self) {
        self.method = match self.method.to_ascii_uppercase().as_str() {
            "GET" => "POST",
            "POST" => "PUT",
            "PUT" => "PATCH",
            "PATCH" => "DELETE",
            "DELETE" => "HEAD",
            _ => "GET",
        }
        .to_string();
    }

    pub fn build_request(&self) -> Result<Request, String> {
        let url = Url::parse(self.url.trim()).map_err(|e| format!("Ogiltig URL: {e}"))?;
        let mut headers = Headers::new();
        for line in self.headers.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                if !k.is_empty() {
                    headers.push(k, v);
                }
            }
        }
        let body = if self.body.is_empty() || matches!(self.method.as_str(), "GET" | "HEAD") {
            None
        } else {
            Some(self.body.as_bytes().to_vec())
        };
        let mut options = RequestOptions::reload();
        options.destination = slop_net::Destination::Fetch;
        Ok(Request {
            method: self.method.clone(),
            url,
            headers,
            body,
            options,
        })
    }
}

/// Editable mock rule draft for the Network detail pane.
#[derive(Clone, Debug)]
pub struct MockDraft {
    pub pattern: String,
    pub status: String,
    pub content_type: String,
    pub body: String,
    pub delay_ms: String,
}

impl MockDraft {
    pub fn from_entry(entry: &NetEntry) -> Self {
        let ct = if entry.content_type.is_empty() {
            "application/json; charset=utf-8".into()
        } else {
            entry.content_type.clone()
        };
        let body = entry
            .body_preview
            .clone()
            .unwrap_or_else(|| "{\"mock\":true}".into());
        Self {
            pattern: default_rule_pattern(&entry.url),
            status: entry.status.unwrap_or(200).to_string(),
            content_type: ct,
            body,
            delay_ms: "0".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(method: &str, url: &str, headers: Vec<(&str, &str)>) -> NetEntry {
        NetEntry {
            id: 1,
            start_ms: 0.0,
            elapsed_ms: 42.5,
            method: method.into(),
            url: url.into(),
            status: Some(200),
            error: None,
            blocked: false,
            cached: false,
            bytes: 18,
            content_type: "application/json".into(),
            destination: "Fetch".into(),
            referrer: "https://app.example/home?token=SECRET123".into(),
            headers: headers.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
            body_preview: Some("{\"ok\":true}".into()),
            raw_body: None,
        }
    }

    #[test]
    fn first_party_distinguishes_subdomains_and_third_party() {
        assert!(is_first_party("https://cdn.example.com/app.js", Some("https://www.example.com/page")));
        assert!(is_first_party("https://sv.wikipedia.org/a.png", Some("https://en.wikipedia.org/b")));
        assert!(!is_first_party("https://tracker.evil.net/px.gif", Some("https://www.example.com/page")));
        assert!(is_first_party("http://127.0.0.1:8080/api", Some("http://127.0.0.1:8080/")));
    }

    #[test]
    fn curl_and_fetch_format_cleanly() {
        let e = mk("POST", "https://api.example.com/v1/items?a=1", vec![]);
        let curl = format_as_curl(&e);
        assert!(curl.starts_with("curl -X POST 'https://api.example.com/v1/items?a=1'"));
        assert!(curl.contains("-H 'Referer: https://app.example/home?token=SECRET123'"));
        let f = format_as_fetch(&e);
        assert!(f.contains("fetch(\"https://api.example.com/v1/items?a=1\""));
        assert!(f.contains("method: \"POST\""));
    }

    #[test]
    fn sanitized_har_redacts_tokens_and_auth_headers() {
        let e = mk(
            "GET",
            "https://api.example.com/me?access_token=SUPERSECRET",
            vec![
                ("Authorization", "Bearer my-jwt-token"),
                ("Set-Cookie", "sid=COOKIE999; HttpOnly"),
                ("Content-Type", "application/json"),
            ],
        );
        let har = export_sanitized_har(&[e], "https://app.example/login?api_key=XYZ999");
        assert!(har.contains("\"version\":\"1.2\""));
        assert!(!har.contains("SUPERSECRET"));
        assert!(!har.contains("my-jwt-token"));
        assert!(!har.contains("COOKIE999"));
        assert!(!har.contains("XYZ999"));
        assert!(har.contains("[REDACTED]"));
        // Verify valid JSON via our parser.
        assert!(crate::devtools_inspect::parse_json(&har).is_some());
    }

    #[test]
    fn rules_match_wildcards_block_and_mock() {
        assert!(pattern_matches("api.example.com/v1/*", "https://api.example.com/v1/users?id=7"));
        assert!(!pattern_matches("api.example.com/v2/*", "https://api.example.com/v1/users"));
        let rules = vec![
            NetRule {
                id: 1,
                enabled: true,
                pattern: "ads.tracker.test".into(),
                kind: NetRuleKind::Block,
            },
            NetRule {
                id: 2,
                enabled: true,
                pattern: "api.example.test/user".into(),
                kind: NetRuleKind::Mock {
                    status: 201,
                    content_type: "application/json".into(),
                    body: "{\"mocked\":1}".into(),
                    delay_ms: 0,
                },
            },
        ];
        let u1 = Url::parse("https://ads.tracker.test/pixel.js").unwrap();
        assert!(matches!(evaluate_rules(&rules, ThrottleProfile::Online, &u1), Some(InterceptAction::Block)));
        let u2 = Url::parse("https://api.example.test/user?foo=bar").unwrap();
        match evaluate_rules(&rules, ThrottleProfile::Online, &u2) {
            Some(InterceptAction::Mock(r)) => {
                assert_eq!(r.status, 201);
                assert_eq!(r.body, b"{\"mocked\":1}");
            }
            _ => panic!("expected mock response"),
        }
        let u3 = Url::parse("https://clean.example.test/ok").unwrap();
        assert!(evaluate_rules(&rules, ThrottleProfile::Online, &u3).is_none());
        assert!(matches!(evaluate_rules(&rules, ThrottleProfile::Offline, &u3), Some(InterceptAction::Block)));
    }
}
