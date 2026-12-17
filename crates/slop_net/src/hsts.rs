//! HTTP Strict Transport Security (RFC 6797).
//!
//! A host that answers over https with a valid `Strict-Transport-Security`
//! field becomes a Known HSTS Host (§8.1). After that, every `http:` URL of
//! that host (and of its subdomains, with `includeSubDomains`) is turned into
//! `https:` before a connection is made (§8.3). The client has no way to go
//! past a certificate error, so §12.1 (no user recourse) holds already.
//!
//! Not done: full multi-hundred-thousand entry Chromium preload list; a curated
//! built-in preload list (HTTPS-only TLDs + high-profile Swedish and global
//! preloaded domains) protects first visits (§12.3).

use std::collections::HashMap;

/// Chromium HSTS-preloaded top-level domains: every host under these TLDs is
/// always upgraded to HTTPS on its very first visit (RFC 6797 §12.3).
const PRELOAD_TLDS: &[&str] = &[
    "android", "app", "bank", "boo", "channel", "chrome", "dad", "day", "dev", "esq",
    "fly", "foo", "gle", "gmail", "goog", "google", "how", "ing", "insurance", "meme",
    "mov", "new", "nexus", "page", "phd", "prof", "rsvp", "youtube", "zip",
];

/// High-profile Chromium HSTS-preloaded domains (`(domain, include_subdomains)`),
/// kept strictly sorted for binary search.
const PRELOAD_DOMAINS: &[(&str, bool)] = &[
    ("1177.se", true),
    ("1password.com", true),
    ("accounts.google.com", true),
    ("apple.com", false),
    ("bankid.com", true),
    ("bitwarden.com", true),
    ("chase.com", true),
    ("cloudflare.com", true),
    ("crates.io", true),
    ("docker.com", true),
    ("dropbox.com", true),
    ("facebook.com", true),
    ("github.com", true),
    ("gitlab.com", true),
    ("google.com", false),
    ("handelsbanken.se", true),
    ("instagram.com", true),
    ("kivra.se", true),
    ("linkedin.com", false),
    ("login.live.com", true),
    ("mozilla.org", false),
    ("nordea.se", true),
    ("npmjs.com", true),
    ("paypal.com", true),
    ("proton.me", true),
    ("rust-lang.org", true),
    ("seb.se", true),
    ("signal.org", true),
    ("skatteverket.se", true),
    ("stripe.com", true),
    ("swedbank.se", true),
    ("twitter.com", true),
    ("wellsfargo.com", true),
    ("wikipedia.org", true),
    ("x.com", true),
    ("youtube.com", true),
];

/// Whether `host` (already normalized to lowercase, no trailing dot) is on the
/// built-in HSTS preload list (§12.3).
pub fn is_preloaded(host: &str) -> bool {
    let Some(host) = normalize(host) else { return false };
    if let Some((_, tld)) = host.rsplit_once('.') {
        if PRELOAD_TLDS.binary_search(&tld).is_ok() {
            return true;
        }
    }
    if PRELOAD_DOMAINS.binary_search_by_key(&host.as_str(), |(d, _)| *d).is_ok() {
        return true;
    }
    let mut rest = host.as_str();
    while let Some((_, parent)) = rest.split_once('.') {
        if let Ok(idx) = PRELOAD_DOMAINS.binary_search_by_key(&parent, |(d, _)| *d) {
            if PRELOAD_DOMAINS[idx].1 {
                return true;
            }
        }
        rest = parent;
    }
    false
}

/// The most hosts kept; past it, those that expire first are dropped.
const MAX_HOSTS: usize = 20_000;

/// The directives of one valid `Strict-Transport-Security` field value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// Seconds (§6.1.1); 0 means "forget this host".
    pub max_age: u64,
    pub include_subdomains: bool,
}

/// Parse a field value by the grammar of §6.1. `None` when it does not
/// conform: no `max-age`, a directive given twice, a `max-age` that is no
/// number, `includeSubDomains` with a value. Unknown directives are ignored
/// (§6.1).
pub fn parse(value: &str) -> Option<Policy> {
    let mut max_age = None;
    let mut include_subdomains = false;
    let mut seen = Vec::new();
    for directive in split_directives(value)? {
        let directive = directive.trim_matches([' ', '\t']);
        if directive.is_empty() {
            continue;
        }
        let (name, value) = match directive.split_once('=') {
            Some((n, v)) => (n.trim_matches([' ', '\t']), Some(unquote(v.trim_matches([' ', '\t']))?)),
            None => (directive, None),
        };
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return None;
        }
        let name = name.to_ascii_lowercase();
        // §6.1: each directive at most once.
        if seen.contains(&name) {
            return None;
        }
        seen.push(name.clone());
        match name.as_str() {
            "max-age" => {
                let digits = value?;
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                // A number too large for u64 is "forever" in practice.
                max_age = Some(digits.parse::<u64>().unwrap_or(u64::MAX));
            }
            "includesubdomains" => {
                if value.is_some() {
                    return None;
                }
                include_subdomains = true;
            }
            _ => {}
        }
    }
    Some(Policy { max_age: max_age?, include_subdomains })
}

/// Split at `;` outside quoted strings. `None` for an unterminated quote.
fn split_directives(value: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in value.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        } else if c == ';' && !quoted {
            parts.push(&value[start..i]);
            start = i + 1;
        }
    }
    if quoted {
        return None;
    }
    parts.push(&value[start..]);
    Some(parts)
}

/// A token, or a quoted-string with its quotes and escapes removed.
fn unquote(v: &str) -> Option<String> {
    if let Some(inner) = v.strip_prefix('"') {
        let inner = inner.strip_suffix('"')?;
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            out.push(if c == '\\' { chars.next()? } else { c });
        }
        Some(out)
    } else if v.bytes().all(is_token_byte) {
        Some(v.to_string())
    } else {
        None
    }
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// The host as HSTS compares it (§8.2): lower case, no trailing dot.
/// `None` for an IP address, which is never a Known HSTS Host (§8.1.1).
fn normalize(host: &str) -> Option<String> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok() {
        return None;
    }
    Some(host)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    /// Unix seconds.
    expires: i64,
    include_subdomains: bool,
}

/// The Known HSTS Hosts.
#[derive(Debug, Default)]
pub struct Store {
    hosts: HashMap<String, Entry>,
}

impl Store {
    /// Note a valid field received from `host` over secure transport at
    /// `now` (§8.1). Returns whether anything changed.
    pub fn note(&mut self, host: &str, policy: Policy, now: i64) -> bool {
        let Some(host) = normalize(host) else { return false };
        if policy.max_age == 0 {
            return self.hosts.remove(&host).is_some();
        }
        let expires = now.saturating_add(i64::try_from(policy.max_age).unwrap_or(i64::MAX));
        let entry = Entry { expires, include_subdomains: policy.include_subdomains };
        let old = self.hosts.insert(host, entry);
        if self.hosts.len() > MAX_HOSTS {
            self.drop_soonest(now);
        }
        old != Some(entry)
    }

    fn drop_soonest(&mut self, now: i64) {
        self.hosts.retain(|_, e| e.expires > now);
        while self.hosts.len() > MAX_HOSTS {
            let Some(first) = self.hosts.iter().min_by_key(|(_, e)| e.expires).map(|(h, _)| h.clone()) else { break };
            self.hosts.remove(&first);
        }
    }

    /// Whether `host` is a Known HSTS Host at `now`: on the built-in preload
    /// list, a congruent dynamic match, or a superdomain match whose entry has
    /// `includeSubDomains` (§8.2, §12.3).
    pub fn is_known(&self, host: &str, now: i64) -> bool {
        let Some(host) = normalize(host) else { return false };
        if is_preloaded(&host) {
            return true;
        }
        let live = |h: &str| self.hosts.get(h).filter(|e| e.expires > now);
        if live(&host).is_some() {
            return true;
        }
        let mut rest = host.as_str();
        while let Some((_, parent)) = rest.split_once('.') {
            if live(parent).is_some_and(|e| e.include_subdomains) {
                return true;
            }
            rest = parent;
        }
        false
    }

    pub fn clear(&mut self) {
        self.hosts.clear();
    }

    pub fn len(&self) -> usize {
        self.hosts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    /// One line per live host: `host \t expires \t 1|0`.
    pub fn to_tsv(&self, now: i64) -> String {
        let mut hosts: Vec<_> = self.hosts.iter().filter(|(_, e)| e.expires > now).collect();
        hosts.sort_by(|a, b| a.0.cmp(b.0));
        let mut out = String::new();
        for (host, e) in hosts {
            out.push_str(&format!("{host}\t{}\t{}\n", e.expires, u8::from(e.include_subdomains)));
        }
        out
    }

    pub fn load_tsv(&mut self, data: &str, now: i64) {
        for line in data.lines() {
            let mut fields = line.split('\t');
            let (Some(host), Some(expires), Some(sub)) = (fields.next(), fields.next(), fields.next()) else { continue };
            let (Some(host), Ok(expires)) = (normalize(host), expires.parse::<i64>()) else { continue };
            if expires > now {
                self.hosts.insert(host, Entry { expires, include_subdomains: sub == "1" });
            }
        }
        if self.hosts.len() > MAX_HOSTS {
            self.drop_soonest(now);
        }
    }
}

/// The `https:` form of an `http:` (or `ws:`) URL (§8.3): the scheme
/// becomes secure, an explicit port 80 becomes 443, any other port stays.
pub fn upgrade(url: &slop_url::Url) -> Option<slop_url::Url> {
    let secure = match url.scheme() {
        "http" => "https",
        "ws" => "wss",
        _ => return None,
    };
    let mut out = url.clone();
    let explicit = url.port();
    out.set_protocol(secure);
    if out.scheme() != secure {
        return None;
    }
    if explicit == Some(80) {
        out.set_port("443");
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grammar_of_section_6_1() {
        assert_eq!(parse("max-age=31536000"), Some(Policy { max_age: 31_536_000, include_subdomains: false }));
        assert_eq!(parse("max-age=\"15768000\" ; includeSubDomains"), Some(Policy { max_age: 15_768_000, include_subdomains: true }));
        assert_eq!(parse(" MAX-AGE=0;INCLUDESUBDOMAINS; preload"), Some(Policy { max_age: 0, include_subdomains: true }));
        assert_eq!(parse("max-age=10; foo=\"a;b\""), Some(Policy { max_age: 10, include_subdomains: false }));
        // Not conforming: ignored as a whole.
        for bad in ["", "includeSubDomains", "max-age=", "max-age=-1", "max-age=1.5", "max-age=1; max-age=2", "max-age=1; includeSubDomains=1", "max-age=\"1", "max age=1"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn known_hosts_match_congruently_or_as_superdomains() {
        let mut s = Store::default();
        let now = 1_000;
        assert!(s.note("Example.com.", Policy { max_age: 100, include_subdomains: false }, now));
        assert!(s.is_known("example.com", now));
        assert!(!s.is_known("www.example.com", now));
        s.note("example.com", Policy { max_age: 100, include_subdomains: true }, now);
        assert!(s.is_known("a.b.example.com", now));
        assert!(!s.is_known("notexample.com", now));
        assert!(!s.is_known("example.com", now + 100), "expired");
        s.note("example.com", Policy { max_age: 0, include_subdomains: false }, now);
        assert!(!s.is_known("example.com", now));
        assert!(!s.note("127.0.0.1", Policy { max_age: 100, include_subdomains: true }, now), "IP addresses are never noted");
        assert!(!s.note("[::1]", Policy { max_age: 100, include_subdomains: true }, now));
    }

    #[test]
    fn the_store_survives_a_round_trip_and_drops_expired_hosts() {
        let mut s = Store::default();
        s.note("a.test", Policy { max_age: 50, include_subdomains: true }, 0);
        s.note("b.test", Policy { max_age: 5, include_subdomains: false }, 0);
        let mut t = Store::default();
        t.load_tsv(&s.to_tsv(0), 10);
        assert!(t.is_known("x.a.test", 10));
        assert!(!t.is_known("b.test", 10));
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn urls_are_upgraded_as_section_8_3_says() {
        let up = |s: &str| upgrade(&slop_url::Url::parse(s).unwrap()).map(|u| u.to_string());
        assert_eq!(up("http://example.com/a?b#c").as_deref(), Some("https://example.com/a?b#c"));
        assert_eq!(up("http://example.com:80/").as_deref(), Some("https://example.com/"));
        assert_eq!(up("http://example.com:8080/").as_deref(), Some("https://example.com:8080/"));
        assert_eq!(up("ws://example.com/s").as_deref(), Some("wss://example.com/s"));
        assert_eq!(up("https://example.com/"), None);
    }

    #[test]
    fn preloaded_tlds_and_domains_are_known_on_first_visit() {
        // Ensure binary search tables stay sorted.
        assert!(PRELOAD_TLDS.windows(2).all(|w| w[0] < w[1]));
        assert!(PRELOAD_DOMAINS.windows(2).all(|w| w[0].0 < w[1].0));

        let empty = Store::default();
        assert!(empty.is_known("my-service.dev", 0));
        assert!(empty.is_known("demo.app", 0));
        assert!(empty.is_known("github.com", 0));
        assert!(empty.is_known("gist.github.com", 0));
        assert!(empty.is_known("www.bankid.com", 0));
        assert!(empty.is_known("sv.wikipedia.org", 0));
        assert!(empty.is_known("google.com", 0));
        assert!(!empty.is_known("example.com", 0));
        assert!(!empty.is_known("127.0.0.1", 0));
    }
}
