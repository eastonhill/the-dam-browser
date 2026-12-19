//! A content blocker that reads filter lists in the Adblock Plus syntax
//! (EasyList and its relatives).
//!
//! Two kinds of rule are understood:
//!
//! - network rules (`||ads.example^$third-party`, `@@||example.com/ok.js`),
//!   which say whether a request is made at all: [`Engine::should_block`];
//! - element hiding rules (`example.com##.banner`, `##.ad-slot`), which
//!   name the elements a page should not show: [`Engine::hidden_selectors`].
//!
//! What is left out: regular expression rules (`/…/`), rules that rewrite a
//! request or a response (`$redirect`, `$removeparam`, `$csp`, `$replace`),
//! scriptlets (`##+js(…)`) and the procedural selectors of the extended
//! syntax (`#?#`, `:has-text()`, …). Such rules are counted and skipped.
//!
//! A list has tens of thousands of network rules, and a page makes a
//! hundred requests, so rules are found through an index: each rule is
//! filed under one word of its pattern, and a request only looks at the
//! rules filed under the words of its URL.

use std::collections::HashMap;

mod pattern;
#[cfg(test)]
mod tests;

use pattern::Pattern;

/// What a request is for, as far as filter options tell them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Script,
    Image,
    Stylesheet,
    /// `fetch` and `XMLHttpRequest`.
    Xhr,
    /// An iframe's document.
    Subdocument,
    Font,
    Media,
    WebSocket,
    Ping,
    Other,
}

impl Kind {
    fn bit(self) -> u16 {
        1 << self as u16
    }

    const ALL: u16 = (1 << 10) - 1;

    fn from_option(name: &str) -> Option<u16> {
        Some(match name {
            "script" => Kind::Script.bit(),
            "image" => Kind::Image.bit(),
            "stylesheet" | "css" => Kind::Stylesheet.bit(),
            "xmlhttprequest" | "xhr" => Kind::Xhr.bit(),
            "subdocument" | "frame" => Kind::Subdocument.bit(),
            "font" => Kind::Font.bit(),
            "media" => Kind::Media.bit(),
            "websocket" => Kind::WebSocket.bit(),
            "ping" | "beacon" => Kind::Ping.bit(),
            "other" | "object" | "object-subrequest" => Kind::Other.bit(),
            _ => return None,
        })
    }

    /// A guess from the URL's path, for requests whose purpose the caller
    /// does not know.
    pub fn guess(url: &str) -> Kind {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        let ext = path.rsplit('/').next().and_then(|name| name.rsplit_once('.')).map_or("", |(_, e)| e);
        match ext.to_ascii_lowercase().as_str() {
            "js" | "mjs" => Kind::Script,
            "css" => Kind::Stylesheet,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "avif" | "bmp" => Kind::Image,
            "woff" | "woff2" | "ttf" | "otf" | "eot" => Kind::Font,
            "mp4" | "webm" | "mp3" | "ogg" | "m4a" | "m4s" | "ts" | "m3u8" | "mpd" => Kind::Media,
            "html" | "htm" => Kind::Subdocument,
            "json" => Kind::Xhr,
            _ => Kind::Other,
        }
    }
}

/// A request to judge.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// The whole URL.
    pub url: &'a str,
    /// The host of the page the request is made by (lower case).
    pub page_host: &'a str,
    /// The request goes to another site than the page's.
    pub third_party: bool,
    /// `None`: guessed from the URL.
    pub kind: Option<Kind>,
}

/// Hosts a rule is limited to (`$domain=a.com|~b.a.com`, or the part before
/// `##`). A host matches a name if it is that name or a subdomain of it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Domains {
    include: Vec<Box<str>>,
    exclude: Vec<Box<str>>,
}

fn host_is(host: &str, name: &str) -> bool {
    host == name || (host.len() > name.len() && host.ends_with(name) && host.as_bytes()[host.len() - name.len() - 1] == b'.')
}

impl Domains {
    fn parse(list: &str, separator: char) -> Domains {
        let mut d = Domains::default();
        for name in list.split(separator).map(str::trim).filter(|n| !n.is_empty()) {
            match name.strip_prefix('~') {
                Some(n) => d.exclude.push(n.to_ascii_lowercase().into()),
                None => d.include.push(name.to_ascii_lowercase().into()),
            }
        }
        d
    }

    fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    fn matches(&self, host: &str) -> bool {
        if self.exclude.iter().any(|n| host_is(host, n)) {
            return false;
        }
        self.include.is_empty() || self.include.iter().any(|n| host_is(host, n))
    }
}

#[derive(Clone, Debug)]
struct NetRule {
    pattern: Pattern,
    /// The kinds of request the rule applies to, as [`Kind::bit`]s.
    kinds: u16,
    /// `Some(true)`: third-party requests only; `Some(false)`: first-party only.
    third_party: Option<bool>,
    domains: Option<Box<Domains>>,
    /// `$important`: exceptions do not override it.
    important: bool,
}

impl NetRule {
    fn matches(&self, r: &Request, url: &str, kind: Kind, host_span: (usize, usize)) -> bool {
        self.kinds & kind.bit() != 0
            && self.third_party.is_none_or(|t| t == r.third_party)
            && self.domains.as_ref().is_none_or(|d| d.matches(r.page_host))
            && self.pattern.matches(url, host_span)
    }
}

/// Network rules, filed under a word of their pattern.
#[derive(Default)]
struct Index {
    by_token: HashMap<u32, Vec<NetRule>>,
    /// Rules whose pattern has no word to file them under.
    rest: Vec<NetRule>,
    len: usize,
}

impl Index {
    fn add(&mut self, rule: NetRule) {
        self.len += 1;
        match rule.pattern.token() {
            Some(t) => self.by_token.entry(t).or_default().push(rule),
            None => self.rest.push(rule),
        }
    }

    fn find(&self, r: &Request, url: &str, kind: Kind, host_span: (usize, usize), tokens: &[u32], want: impl Fn(&NetRule) -> bool) -> bool {
        let hit = |rules: &[NetRule]| rules.iter().any(|rule| want(rule) && rule.matches(r, url, kind, host_span));
        tokens.iter().any(|t| self.by_token.get(t).is_some_and(|rules| hit(rules))) || hit(&self.rest)
    }
}

/// An element hiding rule that applies to some hosts only.
#[derive(Clone, Debug)]
struct HideRule {
    domains: Domains,
    selector: Box<str>,
}

/// What a list had in it; see [`Engine::counts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Network rules that block.
    pub block: usize,
    /// Network rules that allow (`@@`).
    pub allow: usize,
    /// Element hiding rules.
    pub hide: usize,
    /// Rules that are not understood, and left out.
    pub skipped: usize,
}

/// What to hide on a page; see [`Engine::hidden_selectors`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hidden {
    pub selectors: Vec<String>,
}

impl Hidden {
    /// A style sheet that hides the elements. Each selector gets a rule of
    /// its own: one that a CSS parser rejects then takes no other with it.
    pub fn to_css(&self) -> String {
        let mut css = String::with_capacity(self.selectors.iter().map(|s| s.len() + 32).sum());
        for s in &self.selectors {
            css.push_str(s);
            css.push_str("{display:none!important}\n");
        }
        css
    }
}

#[derive(Default)]
pub struct Engine {
    block: Index,
    allow: Index,
    /// Exceptions with `$document`: pages on which nothing is blocked.
    allow_pages: Vec<NetRule>,
    /// Exceptions with `$elemhide` / `$generichide`: pages on which nothing,
    /// or nothing generic, is hidden. The flag is true for `$generichide`.
    allow_hiding: Vec<(NetRule, bool)>,
    /// Generic hiding selectors that end in a compound with a class or an
    /// id, filed under that name (`.` or `#` first): they are only asked
    /// for on pages that have such an element.
    hide_by_name: HashMap<Box<str>, Vec<Box<str>>>,
    /// The generic hiding selectors that are not filed under a name.
    hide_always: Vec<Box<str>>,
    /// Hiding rules for some hosts, filed under each host they name.
    hide_by_host: HashMap<Box<str>, Vec<HideRule>>,
    /// Hiding rules that only exclude hosts (`~example.com##.x`).
    hide_except: Vec<HideRule>,
    /// `#@#` rules: selectors not to hide, by host (`""` for every host).
    unhide: HashMap<Box<str>, Vec<Box<str>>>,
    counts: Counts,
}

/// Options that make a rule do something other than block or allow a
/// request; such rules are skipped.
const UNSUPPORTED_OPTIONS: [&str; 16] = [
    "redirect", "redirect-rule", "removeparam", "csp", "replace", "rewrite", "permissions", "header", "method", "to", "denyallow", "cookie",
    "urltransform", "uritransform", "empty", "mp4",
];

impl Engine {
    pub fn new() -> Engine {
        Engine::default()
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// Add the rules of a filter list (one per line).
    pub fn add_list(&mut self, text: &str) {
        for line in text.lines() {
            self.add_rule(line);
        }
    }

    /// Add one rule. Comments and rules that are not understood are ignored.
    pub fn add_rule(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('!') || (line.starts_with('[') && line.ends_with(']')) {
            return;
        }
        if let Some((at, marker)) = cosmetic_marker(line) {
            let (domains, selector) = (&line[..at], line[at + marker.len()..].trim());
            match marker {
                "##" => self.add_hide(domains, selector),
                "#@#" => self.add_unhide(domains, selector),
                _ => self.counts.skipped += 1,
            }
            return;
        }
        if self.add_net(line).is_none() {
            self.counts.skipped += 1;
        }
    }

    fn add_net(&mut self, line: &str) -> Option<()> {
        let (exception, body) = match line.strip_prefix("@@") {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        // Options follow the last `$`, unless what follows cannot be options
        // (a `$` inside the pattern).
        let (mut text, mut options) = (body, "");
        if let Some(at) = body.rfind('$') {
            let tail = &body[at + 1..];
            if !tail.is_empty() && !tail.contains('/') && tail.bytes().all(|b| b.is_ascii_alphanumeric() || b"~=,|-_.*".contains(&b)) {
                (text, options) = (&body[..at], tail);
            }
        }
        if text.len() > 1 && text.starts_with('/') && text.ends_with('/') {
            return None; // a regular expression
        }
        let (mut include, mut exclude) = (0u16, 0u16);
        let (mut third_party, mut domains, mut important) = (None, None, false);
        let (mut document, mut elemhide, mut generichide) = (false, false, false);
        for option in options.split(',').map(str::trim).filter(|o| !o.is_empty()) {
            let (name, value) = option.split_once('=').unwrap_or((option, ""));
            let (negated, name) = match name.strip_prefix('~') {
                Some(n) => (true, n),
                None => (false, name),
            };
            let name = name.to_ascii_lowercase();
            match name.as_str() {
                "third-party" | "3p" => third_party = Some(!negated),
                "first-party" | "1p" => third_party = Some(negated),
                "domain" | "from" => domains = Some(Box::new(Domains::parse(value, '|'))),
                "important" => important = true,
                "all" => include |= Kind::ALL,
                "match-case" | "strict3p" | "strict1p" => {}
                "document" | "doc" if exception => document = true,
                "elemhide" | "ehide" if exception => elemhide = true,
                "generichide" | "ghide" if exception => generichide = true,
                "genericblock" | "popup" | "popunder" | "document" | "doc" | "badfilter" | "webrtc" | "inline-script" | "inline-font" => return None,
                n if UNSUPPORTED_OPTIONS.contains(&n) => return None,
                n => match Kind::from_option(n) {
                    Some(bit) if negated => exclude |= bit,
                    Some(bit) => include |= bit,
                    None => return None,
                },
            }
        }
        let kinds = if include == 0 { Kind::ALL & !exclude } else { include & !exclude };
        let rule = NetRule { pattern: Pattern::parse(text)?, kinds, third_party, domains: domains.filter(|d| !d.is_empty()), important };
        if document || elemhide || generichide {
            if document {
                self.allow_pages.push(rule.clone());
            }
            if document || elemhide || generichide {
                self.allow_hiding.push((rule, generichide && !document && !elemhide));
            }
            self.counts.allow += 1;
        } else if exception {
            self.allow.add(rule);
            self.counts.allow += 1;
        } else {
            // A rule that would block everything everywhere is a mistake.
            if rule.pattern.is_trivial() && rule.domains.is_none() {
                return None;
            }
            self.block.add(rule);
            self.counts.block += 1;
        }
        Some(())
    }

    fn add_hide(&mut self, domains: &str, selector: &str) {
        if !plain_selector(selector) {
            self.counts.skipped += 1;
            return;
        }
        self.counts.hide += 1;
        let domains = Domains::parse(domains, ',');
        if domains.is_empty() {
            match selector_name(selector) {
                Some(name) => self.hide_by_name.entry(name.into()).or_default().push(selector.into()),
                None => self.hide_always.push(selector.into()),
            }
        } else if domains.include.is_empty() {
            self.hide_except.push(HideRule { domains, selector: selector.into() });
        } else {
            for host in &domains.include {
                self.hide_by_host.entry(host.clone()).or_default().push(HideRule { domains: domains.clone(), selector: selector.into() });
            }
        }
    }

    fn add_unhide(&mut self, domains: &str, selector: &str) {
        let domains = Domains::parse(domains, ',');
        if domains.include.is_empty() {
            self.unhide.entry("".into()).or_default().push(selector.into());
        }
        for host in domains.include {
            self.unhide.entry(host).or_default().push(selector.into());
        }
    }

    /// Whether a request should not be made.
    pub fn should_block(&self, r: &Request) -> bool {
        let url = lower(r.url);
        let url = url.as_ref();
        let kind = r.kind.unwrap_or_else(|| Kind::guess(url));
        let host_span = pattern::host_span(url);
        let tokens = pattern::url_tokens(url);
        let blocked = |want: fn(&NetRule) -> bool| self.block.find(r, url, kind, host_span, &tokens, want);
        if !blocked(|_| true) {
            return false;
        }
        if blocked(|rule| rule.important) {
            return true;
        }
        !self.allow.find(r, url, kind, host_span, &tokens, |_| true)
    }

    /// Whether the page at `url` is one nothing is blocked on (an `@@…$document` rule).
    pub fn page_allowed(&self, url: &str) -> bool {
        let url = lower(url);
        let host_span = pattern::host_span(&url);
        let host = &url[host_span.0..host_span.1];
        let r = Request { url: &url, page_host: host, third_party: false, kind: Some(Kind::Subdocument) };
        self.allow_pages.iter().any(|rule| rule.third_party.is_none() && rule.domains.as_ref().is_none_or(|d| d.matches(r.page_host)) && rule.pattern.matches(&url, host_span))
    }

    /// The selectors of the elements to hide on the page at `url`.
    /// `has_name` says whether the page has an element with a class
    /// (`".name"`) or an id (`"#name"`); generic rules for names it does not
    /// have are left out.
    pub fn hidden_selectors(&self, url: &str, has_name: &dyn Fn(&str) -> bool) -> Hidden {
        let url = lower(url);
        let host_span = pattern::host_span(&url);
        let host = &url[host_span.0..host_span.1];
        let mut generic = true;
        for (rule, generic_only) in &self.allow_hiding {
            if rule.domains.as_ref().is_none_or(|d| d.matches(host)) && rule.pattern.matches(&url, host_span) {
                if !generic_only {
                    return Hidden::default();
                }
                generic = false;
            }
        }
        // The exceptions for this host and the names above it.
        let mut unhidden: Vec<&str> = self.unhide.get("").into_iter().flatten().map(|s| &**s).collect();
        let mut selectors: Vec<&str> = Vec::new();
        for name in host_and_parents(host) {
            unhidden.extend(self.unhide.get(name).into_iter().flatten().map(|s| &**s));
            for rule in self.hide_by_host.get(name).into_iter().flatten() {
                if rule.domains.matches(host) {
                    selectors.push(&rule.selector);
                }
            }
        }
        if generic {
            selectors.extend(self.hide_except.iter().filter(|r| r.domains.matches(host)).map(|r| &*r.selector));
            selectors.extend(self.hide_always.iter().map(|s| &**s));
            for (name, list) in &self.hide_by_name {
                if has_name(name) {
                    selectors.extend(list.iter().map(|s| &**s));
                }
            }
        }
        selectors.retain(|s| !unhidden.contains(s));
        selectors.sort_unstable();
        selectors.dedup();
        Hidden { selectors: selectors.into_iter().map(str::to_string).collect() }
    }

    /// Like [`Self::hidden_selectors`], but takes the page's unique element IDs
    /// (without `#`) and class names (without `.`) directly so it looks up
    /// O(|page names|) entries in `hide_by_name` instead of scanning all
    /// ~30,000 generic EasyList cosmetic rules.
    pub fn hidden_selectors_for<'a>(
        &self,
        url: &str,
        ids: impl IntoIterator<Item = &'a str>,
        classes: impl IntoIterator<Item = &'a str>,
    ) -> Hidden {
        let url = lower(url);
        let host_span = pattern::host_span(&url);
        let host = &url[host_span.0..host_span.1];
        let mut generic = true;
        for (rule, generic_only) in &self.allow_hiding {
            if rule.domains.as_ref().is_none_or(|d| d.matches(host)) && rule.pattern.matches(&url, host_span) {
                if !generic_only {
                    return Hidden::default();
                }
                generic = false;
            }
        }
        let mut unhidden: Vec<&str> = self.unhide.get("").into_iter().flatten().map(|s| &**s).collect();
        let mut selectors: Vec<&str> = Vec::new();
        for name in host_and_parents(host) {
            unhidden.extend(self.unhide.get(name).into_iter().flatten().map(|s| &**s));
            for rule in self.hide_by_host.get(name).into_iter().flatten() {
                if rule.domains.matches(host) {
                    selectors.push(&rule.selector);
                }
            }
        }
        if generic {
            selectors.extend(self.hide_except.iter().filter(|r| r.domains.matches(host)).map(|r| &*r.selector));
            selectors.extend(self.hide_always.iter().map(|s| &**s));
            if !self.hide_by_name.is_empty() {
                let mut key = String::with_capacity(64);
                for id in ids {
                    key.clear();
                    key.push('#');
                    key.push_str(id);
                    if let Some(list) = self.hide_by_name.get(key.as_str()) {
                        selectors.extend(list.iter().map(|s| &**s));
                    }
                }
                for class in classes {
                    key.clear();
                    key.push('.');
                    key.push_str(class);
                    if let Some(list) = self.hide_by_name.get(key.as_str()) {
                        selectors.extend(list.iter().map(|s| &**s));
                    }
                }
            }
        }
        if unhidden.len() > 8 {
            let unhidden_set: std::collections::HashSet<&str> = unhidden.into_iter().collect();
            selectors.retain(|s| !unhidden_set.contains(s));
        } else if !unhidden.is_empty() {
            selectors.retain(|s| !unhidden.contains(s));
        }
        selectors.sort_unstable();
        selectors.dedup();
        Hidden { selectors: selectors.into_iter().map(str::to_string).collect() }
    }

    fn has_hiding_key(&self, prefix: u8, name: &str) -> bool {
        if self.hide_by_name.is_empty() || name.is_empty() {
            return false;
        }
        let mut stack = [0u8; 128];
        if name.len() < stack.len() {
            stack[0] = prefix;
            stack[1..1 + name.len()].copy_from_slice(name.as_bytes());
            if let Ok(key) = std::str::from_utf8(&stack[..1 + name.len()]) {
                return self.hide_by_name.contains_key(key);
            }
        }
        let mut key = String::with_capacity(1 + name.len());
        key.push(prefix as char);
        key.push_str(name);
        self.hide_by_name.contains_key(key.as_str())
    }

    /// Whether any generic cosmetic hiding rule is indexed under `#id`.
    pub fn has_hiding_id(&self, id: &str) -> bool {
        self.has_hiding_key(b'#', id)
    }

    /// Whether any generic cosmetic hiding rule is indexed under `.class`.
    pub fn has_hiding_class(&self, class: &str) -> bool {
        self.has_hiding_key(b'.', class)
    }
}

/// `host`, then each name above it that still has a dot (`a.b.c`, `b.c`).
fn host_and_parents(host: &str) -> impl Iterator<Item = &str> {
    let mut next = Some(host);
    std::iter::from_fn(move || {
        let now = next?;
        next = now.split_once('.').map(|(_, rest)| rest).filter(|rest| rest.contains('.'));
        Some(now)
    })
}

fn lower(s: &str) -> std::borrow::Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) { s.to_ascii_lowercase().into() } else { s.into() }
}

/// Where a cosmetic rule's marker is (`##`, `#@#`, `#?#`, `#$#`, …), and
/// the marker. Network rules have none: a `#` there is inside a URL, and is
/// not followed by one of these.
fn cosmetic_marker(line: &str) -> Option<(usize, &'static str)> {
    const MARKERS: [&str; 8] = ["#@?#", "#@$#", "#@%#", "#?#", "#$#", "#%#", "#@#", "##"];
    let at = line.find('#')?;
    // What is before the marker is a list of hosts (or nothing).
    if !line[..at].bytes().all(|b| b.is_ascii_alphanumeric() || b"~,.-_*".contains(&b)) {
        return None;
    }
    MARKERS.iter().find(|m| line[at..].starts_with(**m)).map(|m| (at, *m))
}

/// A selector that CSS itself can express: none of the procedural
/// operators, scriptlets or style injections of the extended syntax.
fn plain_selector(selector: &str) -> bool {
    const EXTENDED: [&str; 19] = [
        ":has-text(", ":contains(", ":-abp-", ":xpath(", ":matches-css", ":matches-path(", ":matches-attr(", ":matches-media(", ":upward(", ":remove(",
        ":style(", ":min-text-length(", ":watch-attr(", ":others(", ":nth-ancestor(", ":if(", ":if-not(", ":matches-property(", ":remove-",
    ];
    !selector.is_empty() && !selector.starts_with("+js(") && !selector.starts_with('^') && !selector.contains('{') && !EXTENDED.iter().any(|e| selector.contains(e))
}

/// The class or id in a selector's last compound (`.name` or `#name`): an
/// element the selector matches has it. `None` if the last compound has
/// neither, or the selector is a list.
fn selector_name(selector: &str) -> Option<&str> {
    if selector.contains(',') {
        return None;
    }
    let bytes = selector.as_bytes();
    // The last compound starts after the last combinator outside brackets.
    let (mut depth, mut start) = (0usize, 0usize);
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' | b'(' => depth += 1,
            b']' | b')' => depth = depth.saturating_sub(1),
            b' ' | b'>' | b'+' | b'~' if depth == 0 => start = i + 1,
            _ => {}
        }
    }
    let compound = &selector[start..];
    let bytes = compound.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' | b'(' => depth += 1,
            b']' | b')' => depth = depth.saturating_sub(1),
            // A pseudo-class may negate what follows (`:not(.x)`): stop.
            b':' if depth == 0 => return None,
            b'.' | b'#' if depth == 0 => {
                let end = bytes[i + 1..].iter().position(|b| !(b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || *b >= 0x80)).map_or(bytes.len(), |n| i + 1 + n);
                // An escape in the name: not worth unescaping.
                if end > i + 1 && bytes.get(end) != Some(&b'\\') {
                    return Some(&compound[i..end]);
                }
                return None;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod perf_tests {
    use super::*;

    #[test]
    fn hidden_selectors_for_matches_hidden_selectors() {
        let rules = "\
##.ad-banner
###sponsored-box
##.promo-card > .inner
example.com##.site-specific
example.com#@#.ad-banner
##.always-hidden:not(.keep)
~other.org##.except-other
";
        let mut engine = Engine::new();
        engine.add_list(rules);
        let ids = ["sponsored-box", "header", "main"];
        let classes = ["ad-banner", "promo-card", "article"];
        let mut names = std::collections::HashSet::new();
        for id in ids {
            names.insert(format!("#{id}"));
        }
        for c in classes {
            names.insert(format!(".{c}"));
        }
        for url in ["https://example.com/news", "https://news.ycombinator.com/", "https://other.org/"] {
            let expected = engine.hidden_selectors(url, &|n| names.contains(n));
            let actual = engine.hidden_selectors_for(url, ids.iter().copied(), classes.iter().copied());
            assert_eq!(actual.selectors, expected.selectors, "mismatch for {url}");
        }
    }

    #[test]
    fn has_hiding_id_and_class_lookup() {
        let long_cls = format!("ad-{}", "x".repeat(160));
        let rules = format!("##.ad-banner\n###sponsored-box\n##.{long_cls}\n");
        let mut engine = Engine::new();
        engine.add_list(&rules);
        assert!(engine.has_hiding_id("sponsored-box"));
        assert!(!engine.has_hiding_id("header"));
        assert!(!engine.has_hiding_id(""));
        assert!(engine.has_hiding_class("ad-banner"));
        assert!(engine.has_hiding_class(&long_cls));
        assert!(!engine.has_hiding_class("ytd-video-renderer"));
        assert!(!engine.has_hiding_class(""));
    }
}
