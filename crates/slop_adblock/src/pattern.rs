//! The address part of a network rule: literal text with `*` for anything,
//! `^` for a separator, `|` for the start or the end of the address and
//! `||` for the start of a host name or of one of its labels.

/// Where a pattern's first part may start in the address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    Anywhere,
    /// `|`: at the very start.
    Start,
    /// `||`: at the start of the host name or after a dot in it.
    Host,
}

#[derive(Clone, Debug)]
pub struct Pattern {
    anchor: Anchor,
    /// `|` at the end: the last part ends the address.
    end: bool,
    /// The literal runs between `*`s, in lower case; `^` is kept as is.
    parts: Vec<Box<[u8]>>,
    token: Option<u32>,
}

/// A character `^` matches: anything but a letter, a digit and `_ - . %`.
fn is_separator(b: u8) -> bool {
    !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'%') || b >= 0x80)
}

/// A character of a word that rules are filed under.
fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'%'
}

fn hash(word: &[u8]) -> u32 {
    word.iter().fold(0x811c_9dc5u32, |h, b| (h ^ *b as u32).wrapping_mul(0x0100_0193))
}

/// Words nearly every address has: a rule is only filed under one of them
/// when it has no other.
const COMMON: [&[u8]; 14] = [b"http", b"https", b"www", b"com", b"net", b"org", b"js", b"html", b"php", b"css", b"png", b"jpg", b"gif", b"cdn"];

/// The words of an address, hashed.
pub fn url_tokens(url: &str) -> Vec<u32> {
    let mut out = Vec::with_capacity(24);
    for word in url.as_bytes().split(|b| !is_token(*b)) {
        if word.len() >= 2 {
            let h = hash(word);
            if !out.contains(&h) {
                out.push(h);
            }
        }
    }
    out
}

/// Where the host name is in an address, as a byte range (empty if there is none).
pub fn host_span(url: &str) -> (usize, usize) {
    let Some(at) = url.find("://") else { return (0, 0) };
    let start = at + 3;
    let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |n| start + n);
    let start = url[start..end].rfind('@').map_or(start, |n| start + n + 1);
    // A port, but not the colons of an IPv6 address.
    let end = match url[start..end].rfind(':') {
        Some(n) if !url[start + n..end].contains(']') => start + n,
        _ => end,
    };
    (start, end)
}

impl Pattern {
    /// `None` for a pattern that cannot be used (it is empty of meaning).
    pub fn parse(text: &str) -> Option<Pattern> {
        let text = text.trim().to_ascii_lowercase();
        let mut s = text.as_str();
        let mut anchor = Anchor::Anywhere;
        if let Some(rest) = s.strip_prefix("||") {
            (anchor, s) = (Anchor::Host, rest);
        } else if let Some(rest) = s.strip_prefix('|') {
            (anchor, s) = (Anchor::Start, rest);
        }
        let mut end = false;
        if let Some(rest) = s.strip_suffix('|') {
            (end, s) = (true, rest);
        }
        // A `*` beside an anchor undoes it.
        if s.starts_with('*') {
            anchor = Anchor::Anywhere;
        }
        if s.ends_with('*') {
            end = false;
        }
        if s.contains(char::is_whitespace) {
            return None;
        }
        let parts: Vec<Box<[u8]>> = s.split('*').filter(|p| !p.is_empty()).map(|p| p.as_bytes().into()).collect();
        let mut pattern = Pattern { anchor, end, parts, token: None };
        pattern.token = pattern.pick_token();
        Some(pattern)
    }

    /// Nothing or next to nothing to match: it fits every address.
    pub fn is_trivial(&self) -> bool {
        self.parts.iter().map(|p| p.iter().filter(|b| **b != b'^').count()).sum::<usize>() < 3
    }

    /// The word the pattern is filed under: one that every address the
    /// pattern matches has as a whole word.
    pub fn token(&self) -> Option<u32> {
        self.token
    }

    fn pick_token(&self) -> Option<u32> {
        let mut best: Option<(usize, &[u8])> = None;
        let last = self.parts.len().saturating_sub(1);
        for (i, part) in self.parts.iter().enumerate() {
            let mut at = 0;
            while at < part.len() {
                if !is_token(part[at]) {
                    at += 1;
                    continue;
                }
                let start = at;
                while at < part.len() && is_token(part[at]) {
                    at += 1;
                }
                // A word at the edge of a part may go on in the address,
                // unless the edge is anchored.
                let whole_left = start > 0 || (i == 0 && self.anchor != Anchor::Anywhere);
                let whole_right = at < part.len() || (i == last && self.end);
                let word = &part[start..at];
                if whole_left && whole_right && word.len() >= 2 {
                    let score = if COMMON.contains(&word) { 1 } else { word.len() + 1 };
                    if best.is_none_or(|(s, _)| score > s) {
                        best = Some((score, word));
                    }
                }
            }
        }
        best.map(|(_, word)| hash(word))
    }

    /// Whether the pattern fits `url` (in lower case), whose host name is
    /// at `host`.
    pub fn matches(&self, url: &str, host: (usize, usize)) -> bool {
        let url = url.as_bytes();
        let Some(first) = self.parts.first() else { return true };
        match self.anchor {
            Anchor::Start => part_at(first, url, 0).is_some_and(|next| self.rest(1, url, next)),
            Anchor::Host => {
                (host.0..host.1).filter(|&p| p == host.0 || url[p - 1] == b'.').any(|p| part_at(first, url, p).is_some_and(|next| self.rest(1, url, next)))
            }
            Anchor::Anywhere => self.rest(0, url, 0),
        }
    }

    /// Parts `i..` fit somewhere at or after `from`, in order.
    fn rest(&self, i: usize, url: &[u8], from: usize) -> bool {
        let Some(part) = self.parts.get(i) else { return !self.end || from == url.len() };
        let lead = part[0];
        (from..=url.len()).any(|p| {
            // Most positions fail on the first character.
            (lead == b'^' || url.get(p) == Some(&lead)) && part_at(part, url, p).is_some_and(|next| self.rest(i + 1, url, next))
        })
    }
}

/// Where a part ends if it fits at `at`.
fn part_at(part: &[u8], url: &[u8], mut at: usize) -> Option<usize> {
    for &b in part {
        match url.get(at) {
            Some(&u) if b == b'^' && is_separator(u) => at += 1,
            Some(&u) if b != b'^' && u == b => at += 1,
            // `^` also fits the end of the address.
            None if b == b'^' => {}
            _ => return None,
        }
    }
    Some(at)
}
