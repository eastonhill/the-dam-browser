//! URL parsing for SlopBrowse.
//!
//! Implements the basic URL parser of the WHATWG URL Standard
//! (<https://url.spec.whatwg.org/#concept-basic-url-parser>) as the spec's
//! code-point state machine: special schemes, relative resolution,
//! dot-segment removal, the spec's percent-encode sets, IPv4 and IPv6 host
//! parsing/serialisation, `file:` URLs with Windows drive letters, opaque
//! hosts and paths, and IDNA (UTS #46 subset + Punycode) for domains.
//!
//! The crate is checked against the WPT `urltestdata.json` suite
//! (`tests/wpt.rs`).

mod host;
mod idna;
mod idna_tables;

use std::fmt;

/// The parser's "encoding" for the query of a special URL (URL Standard
/// 4.4, query state, "percent-encode after encoding"): a page in a legacy
/// encoding resolves links with it, so `?ß` from a windows-1252 page is
/// `?%DF`. Given the query text, it hands `out` the encoded bytes, and
/// `Err(c)` for each code point the encoding does not have (which becomes
/// `%26%23` + its number + `%3B`).
pub type QueryEncoder<'e> = &'e dyn Fn(&str, &mut dyn FnMut(Result<&[u8], char>));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    scheme: String,
    username: String,
    password: String,
    /// `None` for URLs without an authority (`mailto:x`). IPv6 keeps its brackets.
    host: Option<String>,
    /// `None` when absent or equal to the scheme's default port.
    port: Option<u16>,
    /// Serialised path: `/seg/seg` for hierarchical paths, the raw text for opaque ones.
    path: String,
    /// True for URLs like `mailto:` or `data:` whose path is not a `/` hierarchy.
    opaque_path: bool,
    query: Option<String>,
    fragment: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    RelativeWithoutBase,
    MissingHost,
    InvalidHost,
    InvalidPort,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ParseError::Empty => "empty URL",
            ParseError::RelativeWithoutBase => "relative URL without a base",
            ParseError::MissingHost => "URL is missing a host",
            ParseError::InvalidHost => "invalid host",
            ParseError::InvalidPort => "invalid port",
        })
    }
}

impl std::error::Error for ParseError {}

const SPECIAL_SCHEMES: [(&str, Option<u16>); 6] = [
    ("ftp", Some(21)),
    ("file", None),
    ("http", Some(80)),
    ("https", Some(443)),
    ("ws", Some(80)),
    ("wss", Some(443)),
];

pub fn is_special(scheme: &str) -> bool {
    SPECIAL_SCHEMES.iter().any(|(s, _)| *s == scheme)
}

pub fn default_port(scheme: &str) -> Option<u16> {
    SPECIAL_SCHEMES.iter().find(|(s, _)| *s == scheme).and_then(|(_, p)| *p)
}

impl Url {
    pub fn parse(input: &str) -> Result<Url, ParseError> {
        Self::parse_with_base(input, None)
    }

    /// Resolve `input` relative to `self`, like a link on a page.
    pub fn join(&self, input: &str) -> Result<Url, ParseError> {
        Self::parse_with_base(input, Some(self))
    }

    pub fn parse_with_base(input: &str, base: Option<&Url>) -> Result<Url, ParseError> {
        Self::parse_with_encoding(input, base, None)
    }

    /// Resolve `input` relative to `self` with a document's encoding for
    /// the query (`None`: UTF-8), as HTML's "encoding-parsing a URL" does.
    pub fn join_with_encoding(&self, input: &str, encoder: Option<QueryEncoder>) -> Result<Url, ParseError> {
        Self::parse_with_encoding(input, Some(self), encoder)
    }

    /// The basic URL parser with an encoding for the query (`None`: UTF-8).
    pub fn parse_with_encoding(input: &str, base: Option<&Url>, encoder: Option<QueryEncoder>) -> Result<Url, ParseError> {
        let trimmed = input.trim_matches(|c: char| c <= ' ');
        let chars: Vec<char> = trimmed.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
        if chars.is_empty() && base.is_none() {
            return Err(ParseError::Empty);
        }
        let mut parser = Parser::new(chars, base);
        parser.encoder = encoder;
        parser.run()
    }

    /// The `URL` setters (URL Standard 6.1): each changes its part as the
    /// spec does, or leaves the URL as it was where the spec returns.
    fn apply(&mut self, input: &str, state: State, hostname_only: bool) {
        let mut parser = Parser::overriding(input, self, state);
        parser.hostname_only = hostname_only;
        if let Ok(url) = parser.run() {
            *self = url;
        }
    }
    fn cannot_have_credentials_or_port(&self) -> bool {
        matches!(self.host.as_deref(), None | Some("")) || self.scheme == "file"
    }
    pub fn set_protocol(&mut self, value: &str) {
        self.apply(&format!("{value}:"), State::SchemeStart, false);
    }
    pub fn set_username(&mut self, value: &str) {
        if !self.cannot_have_credentials_or_port() {
            self.username = percent_encode(value, EncodeSet::Userinfo);
        }
    }
    pub fn set_password(&mut self, value: &str) {
        if !self.cannot_have_credentials_or_port() {
            self.password = percent_encode(value, EncodeSet::Userinfo);
        }
    }
    pub fn set_host(&mut self, value: &str) {
        if !self.opaque_path {
            self.apply(value, State::Host, false);
        }
    }
    pub fn set_hostname(&mut self, value: &str) {
        if !self.opaque_path {
            self.apply(value, State::Host, true);
        }
    }
    pub fn set_port(&mut self, value: &str) {
        if self.cannot_have_credentials_or_port() {
            return;
        }
        if value.is_empty() {
            self.port = None;
        } else {
            self.apply(value, State::Port, false);
        }
    }
    pub fn set_pathname(&mut self, value: &str) {
        if self.opaque_path {
            return;
        }
        let saved = std::mem::take(&mut self.path);
        let mut parser = Parser::overriding(value, self, State::PathStart);
        parser.path.clear();
        match parser.run() {
            Ok(url) => *self = url,
            Err(_) => self.path = saved,
        }
    }
    pub fn set_search(&mut self, value: &str) {
        if value.is_empty() {
            self.query = None;
            self.strip_opaque_trailing_spaces();
            return;
        }
        let input = value.strip_prefix('?').unwrap_or(value);
        self.query = Some(String::new());
        self.apply(input, State::Query, false);
    }
    pub fn set_hash(&mut self, value: &str) {
        if value.is_empty() {
            self.fragment = None;
            self.strip_opaque_trailing_spaces();
            return;
        }
        let input = value.strip_prefix('#').unwrap_or(value);
        self.fragment = Some(String::new());
        self.apply(input, State::Fragment, false);
    }
    /// "Potentially strip trailing spaces from an opaque path".
    fn strip_opaque_trailing_spaces(&mut self) {
        if self.opaque_path && self.fragment.is_none() && self.query.is_none() {
            let kept = self.path.trim_end_matches(' ').len();
            self.path.truncate(kept);
        }
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }
    pub fn username(&self) -> &str {
        &self.username
    }
    pub fn password(&self) -> &str {
        &self.password
    }
    /// The host as serialised, with brackets for IPv6 (`[::1]`).
    pub fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }
    /// The host for display, with `xn--` Punycode labels decoded back to Unicode.
    pub fn host_unicode(&self) -> Option<String> {
        let host = self.host.as_deref()?;
        Some(if is_special(&self.scheme) { idna::domain_to_unicode(host) } else { host.to_string() })
    }
    /// The explicit port, or `None` if absent or the scheme's default.
    pub fn port(&self) -> Option<u16> {
        self.port
    }
    pub fn port_or_default(&self) -> Option<u16> {
        self.port.or_else(|| default_port(&self.scheme))
    }
    /// The serialised path (`pathname` in the URL API).
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }
    pub fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }
    pub fn has_opaque_path(&self) -> bool {
        self.opaque_path
    }

    /// `host[:port]`, or the empty string without a host (the `host` getter).
    pub fn host_with_port(&self) -> String {
        match (&self.host, self.port) {
            (None, _) => String::new(),
            (Some(h), None) => h.clone(),
            (Some(h), Some(p)) => format!("{h}:{p}"),
        }
    }

    /// `?query`, or the empty string when the query is absent or empty (the `search` getter).
    pub fn search(&self) -> String {
        match self.query.as_deref() {
            None | Some("") => String::new(),
            Some(q) => format!("?{q}"),
        }
    }

    /// `#fragment`, or the empty string when absent or empty (the `hash` getter).
    pub fn hash(&self) -> String {
        match self.fragment.as_deref() {
            None | Some("") => String::new(),
            Some(f) => format!("#{f}"),
        }
    }

    /// The ASCII serialisation of the URL's origin
    /// (<https://url.spec.whatwg.org/#concept-url-origin>). Opaque origins are `"null"`.
    pub fn origin(&self) -> String {
        match self.scheme.as_str() {
            "http" | "https" | "ws" | "wss" | "ftp" => format!("{}://{}", self.scheme, self.host_with_port()),
            "blob" => match Url::parse(&self.path) {
                Ok(inner) if inner.scheme == "http" || inner.scheme == "https" => inner.origin(),
                _ => "null".to_string(),
            },
            _ => "null".to_string(),
        }
    }

    /// Path plus query, as sent in an HTTP request line.
    pub fn request_target(&self) -> String {
        let path = if self.path.is_empty() { "/" } else { &self.path };
        match &self.query {
            Some(q) => format!("{path}?{q}"),
            None => path.to_string(),
        }
    }

    pub fn without_fragment(&self) -> Url {
        Url { fragment: None, ..self.clone() }
    }

    /// This URL with the fragment of `other` when it has none of its own
    /// (Fetch §4.4, HTTP-redirect fetch, step 6: a redirect keeps the
    /// fragment the request had; the document's URL keeps it too).
    pub fn with_fragment_of(&self, other: &Url) -> Url {
        match (&self.fragment, &other.fragment) {
            (None, Some(f)) => Url { fragment: Some(f.clone()), ..self.clone() },
            _ => self.clone(),
        }
    }

    /// The path as a list of segments (empty for opaque paths).
    fn path_segments(&self) -> Vec<String> {
        if self.opaque_path || self.path.is_empty() {
            return Vec::new();
        }
        self.path[1..].split('/').map(str::to_string).collect()
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.scheme)?;
        if let Some(host) = &self.host {
            f.write_str("//")?;
            if !self.username.is_empty() || !self.password.is_empty() {
                f.write_str(&self.username)?;
                if !self.password.is_empty() {
                    write!(f, ":{}", self.password)?;
                }
                f.write_str("@")?;
            }
            f.write_str(host)?;
            if let Some(port) = self.port {
                write!(f, ":{port}")?;
            }
        } else if !self.opaque_path && self.path.starts_with("//") {
            // Keep "web+demo:/.//not-a-host/" from re-parsing as an authority.
            f.write_str("/.")?;
        }
        f.write_str(&self.path)?;
        if let Some(q) = &self.query {
            write!(f, "?{q}")?;
        }
        if let Some(frag) = &self.fragment {
            write!(f, "#{frag}")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for Url {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Url, ParseError> {
        Url::parse(s)
    }
}

// ---------------------------------------------------------------------------
// The basic URL parser state machine.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    SchemeStart,
    Scheme,
    NoScheme,
    SpecialRelativeOrAuthority,
    PathOrAuthority,
    Relative,
    RelativeSlash,
    SpecialAuthoritySlashes,
    SpecialAuthorityIgnoreSlashes,
    Authority,
    Host,
    Port,
    File,
    FileSlash,
    FileHost,
    PathStart,
    Path,
    OpaquePath,
    Query,
    Fragment,
}

struct Parser<'a> {
    input: Vec<char>,
    base: Option<&'a Url>,
    scheme: String,
    username: String,
    password: String,
    host: Option<String>,
    port: Option<u16>,
    path: Vec<String>,
    opaque: Option<String>,
    query: Option<String>,
    fragment: Option<String>,
    /// The setters' "state override": parse only this part into an existing URL.
    over: Option<State>,
    /// The hostname setter: a port is not taken.
    hostname_only: bool,
    /// The encoding for the query; `None` for UTF-8.
    encoder: Option<QueryEncoder<'a>>,
}

fn is_windows_drive_letter(s: &[char]) -> bool {
    s.len() == 2 && s[0].is_ascii_alphabetic() && (s[1] == ':' || s[1] == '|')
}

fn is_normalized_windows_drive_letter(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn starts_with_windows_drive_letter(s: &[char]) -> bool {
    s.len() >= 2 && is_windows_drive_letter(&s[..2]) && (s.len() == 2 || matches!(s[2], '/' | '\\' | '?' | '#'))
}

fn is_single_dot(s: &str) -> bool {
    s == "." || s.eq_ignore_ascii_case("%2e")
}

fn is_double_dot(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), ".." | ".%2e" | "%2e." | "%2e%2e")
}

impl<'a> Parser<'a> {
    fn new(input: Vec<char>, base: Option<&'a Url>) -> Self {
        Parser {
            input,
            base,
            scheme: String::new(),
            username: String::new(),
            password: String::new(),
            host: None,
            port: None,
            path: Vec::new(),
            opaque: None,
            query: None,
            fragment: None,
            over: None,
            hostname_only: false,
            encoder: None,
        }
    }

    /// A parser that changes one part of `url`, starting in `state`.
    fn overriding(input: &str, url: &Url, state: State) -> Self {
        let chars: Vec<char> = input.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
        let mut p = Parser::new(chars, None);
        p.scheme = url.scheme.clone();
        p.username = url.username.clone();
        p.password = url.password.clone();
        p.host = url.host.clone();
        p.port = url.port;
        if url.opaque_path {
            p.opaque = Some(url.path.clone());
        } else {
            p.path = url.path_segments();
        }
        p.query = url.query.clone();
        p.fragment = url.fragment.clone();
        p.over = Some(state);
        p
    }

    fn special(&self) -> bool {
        is_special(&self.scheme)
    }

    fn shorten_path(&mut self) {
        if self.scheme == "file" && self.path.len() == 1 && is_normalized_windows_drive_letter(&self.path[0]) {
            return;
        }
        self.path.pop();
    }

    fn copy_base_authority(&mut self, base: &Url) {
        self.username = base.username.clone();
        self.password = base.password.clone();
        self.host = base.host.clone();
        self.port = base.port;
    }

    fn run(mut self) -> Result<Url, ParseError> {
        let len = self.input.len() as isize;
        let mut state = self.over.unwrap_or(State::SchemeStart);
        let over = self.over.is_some();
        let mut buf = String::new();
        let mut ptr: isize = 0;
        let mut at_sign_seen = false;
        let mut inside_brackets = false;
        let mut password_token_seen = false;

        loop {
            let c: Option<char> = if ptr >= 0 && ptr < len { Some(self.input[ptr as usize]) } else { None };
            let rem = |k: isize| -> Option<char> {
                let i = ptr + 1 + k;
                if i >= 0 && i < len { Some(self.input[i as usize]) } else { None }
            };
            match state {
                State::SchemeStart => match c {
                    Some(ch) if ch.is_ascii_alphabetic() => {
                        buf.push(ch.to_ascii_lowercase());
                        state = State::Scheme;
                    }
                    _ if over => return Err(ParseError::Empty),
                    _ => {
                        state = State::NoScheme;
                        ptr -= 1;
                    }
                },
                State::Scheme => match c {
                    Some(ch) if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.') => {
                        buf.push(ch.to_ascii_lowercase());
                    }
                    Some(':') if over => {
                        // The protocol setter: special and other schemes do
                        // not trade places, and a URL with credentials, a
                        // port or an empty host keeps out of or in file:.
                        if is_special(&self.scheme) != is_special(&buf)
                            || ((!self.username.is_empty() || !self.password.is_empty() || self.port.is_some()) && buf == "file")
                            || (self.scheme == "file" && self.host.as_deref() == Some(""))
                        {
                            return Err(ParseError::Empty);
                        }
                        self.scheme = std::mem::take(&mut buf);
                        if self.port.is_some() && self.port == default_port(&self.scheme) {
                            self.port = None;
                        }
                        break;
                    }
                    Some(':') => {
                        self.scheme = std::mem::take(&mut buf);
                        if self.scheme == "file" {
                            state = State::File;
                        } else if self.special() && self.base.is_some_and(|b| b.scheme == self.scheme) {
                            state = State::SpecialRelativeOrAuthority;
                        } else if self.special() {
                            state = State::SpecialAuthoritySlashes;
                        } else if rem(0) == Some('/') {
                            state = State::PathOrAuthority;
                            ptr += 1;
                        } else {
                            self.opaque = Some(String::new());
                            state = State::OpaquePath;
                        }
                    }
                    _ if over => return Err(ParseError::Empty),
                    _ => {
                        buf.clear();
                        state = State::NoScheme;
                        ptr = -1;
                    }
                },
                State::NoScheme => {
                    let base = self.base.ok_or(ParseError::RelativeWithoutBase)?;
                    if base.opaque_path {
                        if c != Some('#') {
                            return Err(ParseError::RelativeWithoutBase);
                        }
                        self.scheme = base.scheme.clone();
                        self.opaque = Some(base.path.clone());
                        self.query = base.query.clone();
                        self.fragment = Some(String::new());
                        state = State::Fragment;
                    } else if base.scheme != "file" {
                        state = State::Relative;
                        ptr -= 1;
                    } else {
                        state = State::File;
                        ptr -= 1;
                    }
                }
                State::SpecialRelativeOrAuthority => {
                    if c == Some('/') && rem(0) == Some('/') {
                        state = State::SpecialAuthorityIgnoreSlashes;
                        ptr += 1;
                    } else {
                        state = State::Relative;
                        ptr -= 1;
                    }
                }
                State::PathOrAuthority => {
                    if c == Some('/') {
                        state = State::Authority;
                    } else {
                        state = State::Path;
                        ptr -= 1;
                    }
                }
                State::Relative => {
                    let base = self.base.ok_or(ParseError::RelativeWithoutBase)?;
                    self.scheme = base.scheme.clone();
                    if c == Some('/') || (self.special() && c == Some('\\')) {
                        state = State::RelativeSlash;
                    } else {
                        self.copy_base_authority(base);
                        self.path = base.path_segments();
                        self.query = base.query.clone();
                        match c {
                            Some('?') => {
                                self.query = Some(String::new());
                                state = State::Query;
                            }
                            Some('#') => {
                                self.fragment = Some(String::new());
                                state = State::Fragment;
                            }
                            Some(_) => {
                                self.query = None;
                                self.shorten_path();
                                state = State::Path;
                                ptr -= 1;
                            }
                            None => {}
                        }
                    }
                }
                State::RelativeSlash => {
                    if self.special() && matches!(c, Some('/' | '\\')) {
                        state = State::SpecialAuthorityIgnoreSlashes;
                    } else if c == Some('/') {
                        state = State::Authority;
                    } else {
                        let base = self.base.ok_or(ParseError::RelativeWithoutBase)?;
                        self.copy_base_authority(base);
                        state = State::Path;
                        ptr -= 1;
                    }
                }
                State::SpecialAuthoritySlashes => {
                    if c == Some('/') && rem(0) == Some('/') {
                        ptr += 1;
                    } else {
                        ptr -= 1;
                    }
                    state = State::SpecialAuthorityIgnoreSlashes;
                }
                State::SpecialAuthorityIgnoreSlashes => {
                    if !matches!(c, Some('/' | '\\')) {
                        state = State::Authority;
                        ptr -= 1;
                    }
                }
                State::Authority => match c {
                    Some('@') => {
                        if at_sign_seen {
                            buf.insert_str(0, "%40");
                        }
                        at_sign_seen = true;
                        for ch in buf.chars() {
                            if ch == ':' && !password_token_seen {
                                password_token_seen = true;
                                continue;
                            }
                            let target = if password_token_seen { &mut self.password } else { &mut self.username };
                            encode_char(ch, EncodeSet::Userinfo, target);
                        }
                        buf.clear();
                    }
                    None | Some('/' | '?' | '#') => {
                        if at_sign_seen && buf.is_empty() {
                            return Err(ParseError::MissingHost);
                        }
                        ptr -= buf.chars().count() as isize + 1;
                        buf.clear();
                        state = State::Host;
                    }
                    Some('\\') if self.special() => {
                        if at_sign_seen && buf.is_empty() {
                            return Err(ParseError::MissingHost);
                        }
                        ptr -= buf.chars().count() as isize + 1;
                        buf.clear();
                        state = State::Host;
                    }
                    Some(ch) => buf.push(ch),
                },
                State::Host if over && self.scheme == "file" => {
                    ptr -= 1;
                    state = State::FileHost;
                }
                State::Host => {
                    let special = self.special();
                    match c {
                        Some(':') if !inside_brackets => {
                            if buf.is_empty() || self.hostname_only {
                                return Err(ParseError::MissingHost);
                            }
                            self.host = Some(host::parse(&buf, !special)?);
                            buf.clear();
                            state = State::Port;
                        }
                        None | Some('/' | '?' | '#') => {
                            ptr -= 1;
                            if special && buf.is_empty() {
                                return Err(ParseError::MissingHost);
                            }
                            if over && buf.is_empty() && (!self.username.is_empty() || !self.password.is_empty() || self.port.is_some()) {
                                return Err(ParseError::MissingHost);
                            }
                            self.host = Some(host::parse(&buf, !special)?);
                            buf.clear();
                            if over {
                                break;
                            }
                            state = State::PathStart;
                        }
                        Some('\\') if special => {
                            ptr -= 1;
                            if buf.is_empty() {
                                return Err(ParseError::MissingHost);
                            }
                            self.host = Some(host::parse(&buf, !special)?);
                            buf.clear();
                            if over {
                                break;
                            }
                            state = State::PathStart;
                        }
                        Some(ch) => {
                            if ch == '[' {
                                inside_brackets = true;
                            }
                            if ch == ']' {
                                inside_brackets = false;
                            }
                            buf.push(ch);
                        }
                    }
                }
                State::Port => match c {
                    Some(ch) if ch.is_ascii_digit() => buf.push(ch),
                    _ if over => {
                        // The port setter takes the digits it starts with;
                        // a bad port after a new host keeps the host.
                        let _ = self.finish_port(&buf);
                        break;
                    }
                    None | Some('/' | '?' | '#') => {
                        self.finish_port(&buf)?;
                        buf.clear();
                        state = State::PathStart;
                        ptr -= 1;
                    }
                    Some('\\') if self.special() => {
                        self.finish_port(&buf)?;
                        buf.clear();
                        state = State::PathStart;
                        ptr -= 1;
                    }
                    Some(_) => return Err(ParseError::InvalidPort),
                },
                State::File => {
                    self.scheme = "file".to_string();
                    self.host = Some(String::new());
                    if matches!(c, Some('/' | '\\')) {
                        state = State::FileSlash;
                    } else if let Some(base) = self.base.filter(|b| b.scheme == "file") {
                        self.host = base.host.clone();
                        self.path = base.path_segments();
                        self.query = base.query.clone();
                        match c {
                            Some('?') => {
                                self.query = Some(String::new());
                                state = State::Query;
                            }
                            Some('#') => {
                                self.fragment = Some(String::new());
                                state = State::Fragment;
                            }
                            Some(_) => {
                                self.query = None;
                                if !starts_with_windows_drive_letter(&self.input[ptr as usize..]) {
                                    self.shorten_path();
                                } else {
                                    self.path.clear();
                                }
                                state = State::Path;
                                ptr -= 1;
                            }
                            None => {}
                        }
                    } else {
                        state = State::Path;
                        ptr -= 1;
                    }
                }
                State::FileSlash => {
                    if matches!(c, Some('/' | '\\')) {
                        state = State::FileHost;
                    } else {
                        if let Some(base) = self.base.filter(|b| b.scheme == "file") {
                            self.host = base.host.clone();
                            let rest = if ptr >= 0 && ptr <= len { &self.input[ptr as usize..] } else { &[][..] };
                            let first = base.path_segments().into_iter().next();
                            if let Some(first) = first.filter(|f| is_normalized_windows_drive_letter(f))
                                && !starts_with_windows_drive_letter(rest)
                            {
                                self.path.push(first);
                            }
                        }
                        state = State::Path;
                        ptr -= 1;
                    }
                }
                State::FileHost => match c {
                    None | Some('/' | '\\' | '?' | '#') => {
                        ptr -= 1;
                        let chars: Vec<char> = buf.chars().collect();
                        if !over && is_windows_drive_letter(&chars) {
                            // The buffer is kept and becomes the first path segment.
                            state = State::Path;
                        } else if buf.is_empty() {
                            self.host = Some(String::new());
                            if over {
                                break;
                            }
                            state = State::PathStart;
                        } else {
                            let mut h = host::parse(&buf, false)?;
                            if h == "localhost" {
                                h.clear();
                            }
                            self.host = Some(h);
                            buf.clear();
                            if over {
                                break;
                            }
                            state = State::PathStart;
                        }
                    }
                    Some(ch) => buf.push(ch),
                },
                State::PathStart => {
                    if self.special() {
                        state = State::Path;
                        if !matches!(c, Some('/' | '\\')) {
                            ptr -= 1;
                        }
                    } else {
                        match c {
                            Some('?') if !over => {
                                self.query = Some(String::new());
                                state = State::Query;
                            }
                            Some('#') if !over => {
                                self.fragment = Some(String::new());
                                state = State::Fragment;
                            }
                            Some(ch) => {
                                state = State::Path;
                                if ch != '/' {
                                    ptr -= 1;
                                }
                            }
                            None if over && self.host.is_none() => self.path.push(String::new()),
                            None => {}
                        }
                    }
                }
                State::Path => {
                    let special = self.special();
                    let slash = c == Some('/') || (special && c == Some('\\'));
                    if c.is_none() || slash || (!over && matches!(c, Some('?' | '#'))) {
                        if is_double_dot(&buf) {
                            self.shorten_path();
                            if !slash {
                                self.path.push(String::new());
                            }
                        } else if is_single_dot(&buf) {
                            if !slash {
                                self.path.push(String::new());
                            }
                        } else {
                            if self.scheme == "file" && self.path.is_empty() {
                                let chars: Vec<char> = buf.chars().collect();
                                if is_windows_drive_letter(&chars) {
                                    buf = format!("{}:", chars[0]);
                                }
                            }
                            self.path.push(std::mem::take(&mut buf));
                        }
                        buf.clear();
                        match c {
                            Some('?') => {
                                self.query = Some(String::new());
                                state = State::Query;
                            }
                            Some('#') => {
                                self.fragment = Some(String::new());
                                state = State::Fragment;
                            }
                            _ => {}
                        }
                    } else if let Some(ch) = c {
                        encode_char(ch, EncodeSet::Path, &mut buf);
                    }
                }
                State::OpaquePath => {
                    let opaque = self.opaque.get_or_insert_with(String::new);
                    match c {
                        Some('?') => {
                            self.query = Some(String::new());
                            state = State::Query;
                        }
                        Some('#') => {
                            self.fragment = Some(String::new());
                            state = State::Fragment;
                        }
                        Some(' ') => {
                            if matches!(rem(0), Some('?' | '#')) {
                                opaque.push_str("%20");
                            } else {
                                opaque.push(' ');
                            }
                        }
                        Some(ch) => encode_char(ch, EncodeSet::C0, opaque),
                        None => {}
                    }
                }
                State::Query => match c {
                    None => self.flush_query(&mut buf),
                    Some('#') if !over => {
                        self.flush_query(&mut buf);
                        self.fragment = Some(String::new());
                        state = State::Fragment;
                    }
                    Some(ch) => buf.push(ch),
                },
                State::Fragment => {
                    if let Some(ch) = c {
                        encode_char(ch, EncodeSet::Fragment, self.fragment.get_or_insert_with(String::new));
                    }
                }
            }
            if ptr >= len {
                break;
            }
            ptr += 1;
        }

        let (path, opaque_path) = match self.opaque {
            Some(p) => (p, true),
            None => {
                let mut s = String::new();
                for seg in &self.path {
                    s.push('/');
                    s.push_str(seg);
                }
                (s, false)
            }
        };
        Ok(Url {
            scheme: self.scheme,
            username: self.username,
            password: self.password,
            host: self.host,
            port: self.port,
            path,
            opaque_path,
            query: self.query,
            fragment: self.fragment,
        })
    }

    /// The query state's buffer, percent-encoded onto the query.
    fn flush_query(&mut self, buf: &mut String) {
        let set = if self.special() { EncodeSet::SpecialQuery } else { EncodeSet::Query };
        // Not special, or ws/wss: UTF-8 whatever the encoding.
        let encoder = self.encoder.filter(|_| self.special() && !matches!(self.scheme.as_str(), "ws" | "wss"));
        let q = self.query.get_or_insert_with(String::new);
        match encoder {
            Some(encode) if !buf.bytes().all(|b| (0x20..0x7F).contains(&b)) => encode(buf, &mut |piece| match piece {
                Ok(bytes) => {
                    for &b in bytes {
                        push_byte(b, set, q);
                    }
                }
                Err(c) => {
                    q.push_str("%26%23");
                    q.push_str(&(c as u32).to_string());
                    q.push_str("%3B");
                }
            }),
            _ => {
                for ch in buf.chars() {
                    encode_char(ch, set, q);
                }
            }
        }
        buf.clear();
    }

    fn finish_port(&mut self, digits: &str) -> Result<(), ParseError> {
        if digits.is_empty() {
            return Ok(());
        }
        let mut n: u32 = 0;
        for b in digits.bytes() {
            n = n * 10 + u32::from(b - b'0');
            if n > 65535 {
                return Err(ParseError::InvalidPort);
            }
        }
        let n = n as u16;
        self.port = if Some(n) == default_port(&self.scheme) { None } else { Some(n) };
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Percent-encoding.

#[derive(Clone, Copy)]
enum EncodeSet {
    C0,
    Fragment,
    Query,
    SpecialQuery,
    Path,
    Userinfo,
}

fn needs_encoding(b: u8, set: EncodeSet) -> bool {
    if !(0x20..=0x7e).contains(&b) {
        return true;
    }
    let query = matches!(b, b' ' | b'"' | b'#' | b'<' | b'>');
    let path = query || matches!(b, b'?' | b'^' | b'`' | b'{' | b'}');
    match set {
        EncodeSet::C0 => false,
        EncodeSet::Fragment => matches!(b, b' ' | b'"' | b'<' | b'>' | b'`'),
        EncodeSet::Query => query,
        EncodeSet::SpecialQuery => query || b == b'\'',
        EncodeSet::Path => path,
        EncodeSet::Userinfo => {
            path || matches!(b, b'/' | b':' | b';' | b'=' | b'@' | b'[' | b'\\' | b']' | b'|')
        }
    }
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

fn encode_char(c: char, set: EncodeSet, out: &mut String) {
    let mut tmp = [0u8; 4];
    for &b in c.encode_utf8(&mut tmp).as_bytes() {
        push_byte(b, set, out);
    }
}

fn push_byte(b: u8, set: EncodeSet, out: &mut String) {
    if needs_encoding(b, set) {
        out.push('%');
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    } else {
        out.push(b as char);
    }
}

fn percent_encode(s: &str, set: EncodeSet) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        encode_char(c, set, &mut out);
    }
    out
}

/// Decode `%XX` escapes. Invalid escapes are kept as-is.
pub fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> String {
        Url::parse(s).unwrap().to_string()
    }

    #[test]
    fn query_in_a_legacy_encoding() {
        // A stand-in for windows-1252: Latin-1 bytes, nothing else.
        let latin1 = |s: &str, out: &mut dyn FnMut(Result<&[u8], char>)| {
            for c in s.chars() {
                if (c as u32) < 0x100 { out(Ok(&[c as u8])) } else { out(Err(c)) }
            }
        };
        let base = Url::parse("http://example.com/dir/").unwrap();
        let j = |s: &str| base.join_with_encoding(s, Some(&latin1)).unwrap().to_string();
        assert_eq!(j("a?end=ß#ß"), "http://example.com/dir/a?end=%DF#%C3%9F");
        assert_eq!(j("ß?☃'"), "http://example.com/dir/%C3%9F?%26%239731%3B%27");
        assert_eq!(j("ws://h/?ß"), "ws://h/?%C3%9F");
        assert_eq!(j("foo:/?ß"), "foo:/?%C3%9F");
        assert_eq!(base.join("?ß").unwrap().to_string(), "http://example.com/dir/?%C3%9F");
    }

    #[test]
    fn basics() {
        assert_eq!(p("https://Example.COM"), "https://example.com/");
        assert_eq!(p("http://example.com:80/a"), "http://example.com/a");
        assert_eq!(p("http://example.com:8080/a?b=c#d"), "http://example.com:8080/a?b=c#d");
        assert_eq!(p("  http://example.com/a b  "), "http://example.com/a%20b");
        assert_eq!(p("http:\\\\example.com\\x"), "http://example.com/x");
        assert_eq!(p("https://user:pw@host/"), "https://user:pw@host/");
        assert_eq!(p("http://[::1]:8000/"), "http://[::1]:8000/");
        assert_eq!(p("mailto:someone@example.com"), "mailto:someone@example.com");
        assert_eq!(p("file:///C:/temp/x.html"), "file:///C:/temp/x.html");
        assert_eq!(p("http://example.com/ä"), "http://example.com/%C3%A4");
    }

    #[test]
    fn dot_segments() {
        assert_eq!(p("http://a/b/c/./../d"), "http://a/b/d");
        assert_eq!(p("http://a/b/.."), "http://a/");
        assert_eq!(p("http://a/../../x"), "http://a/x");
        assert_eq!(p("http://a/b/%2e/c"), "http://a/b/c");
    }

    #[test]
    fn relative() {
        let base = Url::parse("http://a/b/c/d;p?q").unwrap();
        let j = |s: &str| base.join(s).unwrap().to_string();
        // Cases from RFC 3986 section 5.4.1.
        assert_eq!(j("g"), "http://a/b/c/g");
        assert_eq!(j("./g"), "http://a/b/c/g");
        assert_eq!(j("g/"), "http://a/b/c/g/");
        assert_eq!(j("/g"), "http://a/g");
        assert_eq!(j("//g"), "http://g/");
        assert_eq!(j("?y"), "http://a/b/c/d;p?y");
        assert_eq!(j("g?y"), "http://a/b/c/g?y");
        assert_eq!(j("#s"), "http://a/b/c/d;p?q#s");
        assert_eq!(j(""), "http://a/b/c/d;p?q");
        assert_eq!(j("."), "http://a/b/c/");
        assert_eq!(j(".."), "http://a/b/");
        assert_eq!(j("../g"), "http://a/b/g");
        assert_eq!(j("../../../g"), "http://a/g");
        assert_eq!(j("https://other/x"), "https://other/x");
        assert_eq!(j("http:g"), "http://a/b/c/g");
    }

    #[test]
    fn errors() {
        assert_eq!(Url::parse("foo"), Err(ParseError::RelativeWithoutBase));
        assert_eq!(Url::parse("http://"), Err(ParseError::MissingHost));
        assert_eq!(Url::parse("http://a:99999/"), Err(ParseError::InvalidPort));
        assert_eq!(Url::parse("http://a b/"), Err(ParseError::InvalidHost));
        assert_eq!(Url::parse(""), Err(ParseError::Empty));
    }

    #[test]
    fn ipv4_hosts() {
        assert_eq!(p("http://0x7f.1/"), "http://127.0.0.1/");
        assert_eq!(p("http://2130706433/"), "http://127.0.0.1/");
        assert_eq!(p("http://0300.0250.1.1/"), "http://192.168.1.1/");
        assert_eq!(p("http://1.2.3.4./"), "http://1.2.3.4/");
        assert_eq!(Url::parse("http://256.0.0.1/"), Err(ParseError::InvalidHost));
        assert_eq!(Url::parse("http://1.2.3.4.5/"), Err(ParseError::InvalidHost));
        // Non-special schemes keep the host opaque.
        assert_eq!(p("foo://0x7f.1/"), "foo://0x7f.1/");
    }

    #[test]
    fn ipv6_hosts() {
        assert_eq!(p("http://[0:0::1]/"), "http://[::1]/");
        assert_eq!(p("http://[1:0:0:2::3:0]/"), "http://[1::2:0:0:3:0]/");
        assert_eq!(p("http://[::127.0.0.1]/"), "http://[::7f00:1]/");
        assert_eq!(p("http://[ABCD::]/"), "http://[abcd::]/");
        assert_eq!(Url::parse("http://[1:2:3:4:5:6:7:8:9]/"), Err(ParseError::InvalidHost));
        assert_eq!(Url::parse("http://[::1::]/"), Err(ParseError::InvalidHost));
        assert_eq!(Url::parse("http://[::1/"), Err(ParseError::InvalidHost));
    }

    #[test]
    fn file_urls() {
        assert_eq!(p("file:c:\\foo\\bar.html"), "file:///c:/foo/bar.html");
        assert_eq!(p("file:///C|/x"), "file:///C:/x");
        assert_eq!(p("file://localhost/etc"), "file:///etc");
        let base = Url::parse("file:///C:/a/b").unwrap();
        assert_eq!(base.join("/x").unwrap().to_string(), "file:///C:/x");
        assert_eq!(base.join("..\\..\\..").unwrap().to_string(), "file:///C:/");
    }

    #[test]
    fn getters_and_origin() {
        let u = Url::parse("https://u:p@example.com:8443/a?b#c").unwrap();
        assert_eq!(u.host_with_port(), "example.com:8443");
        assert_eq!(u.search(), "?b");
        assert_eq!(u.hash(), "#c");
        assert_eq!(u.origin(), "https://example.com:8443");
        assert_eq!(Url::parse("blob:https://a.com/uuid").unwrap().origin(), "https://a.com");
        assert_eq!(Url::parse("data:text/plain,x").unwrap().origin(), "null");
        assert_eq!(p("web+demo:/.//not-a-host/"), "web+demo:/.//not-a-host/");
        assert_eq!(Url::parse("web+demo:/.//not-a-host/").unwrap().path(), "//not-a-host/");
    }

    #[test]
    fn idna_hosts() {
        assert_eq!(p("http://räksmörgås.se/"), "http://xn--rksmrgs-5wao1o.se/");
        assert_eq!(p("http://bücher.example/"), "http://xn--bcher-kva.example/");
        let u = Url::parse("http://xn--bcher-kva.example/").unwrap();
        assert_eq!(u.host_unicode().as_deref(), Some("bücher.example"));
        assert_eq!(p("http://０Ｘｃ０．０２５０．０１"), "http://192.168.0.1/");
    }

    #[test]
    fn decode() {
        assert_eq!(percent_decode("a%20b%zz%4"), b"a b%zz%4");
        assert_eq!(percent_encode("a b", EncodeSet::Path), "a%20b");
    }
}
