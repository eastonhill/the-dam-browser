//! WebVTT (W3C "WebVTT: The Web Video Text Tracks Format"): the file
//! parser (section 6.1, with the cue timings and settings of 6.3) and the
//! cue text parser (6.4), for `<track>` files and `VTTCue.getCueAsHTML()`.
//!
//! The text track model, the time marches on algorithm and the display of
//! cues are in `texttrack.js`; it reaches this module through `__vtt`
//! ([`install`]), which hands results over as JSON text.

use slop_js::{Runtime, Value};

/// A cue's settings (WebVTT 3.1, "WebVTT cue"), as parsed.
#[derive(Clone, Debug, PartialEq)]
pub struct CueSettings {
    /// Index into the file's regions.
    pub region: Option<usize>,
    /// "", "rl" or "lr".
    pub vertical: &'static str,
    /// `None` is `auto`.
    pub line: Option<f64>,
    pub snap_to_lines: bool,
    /// "start", "center" or "end".
    pub line_align: &'static str,
    /// `None` is `auto`.
    pub position: Option<f64>,
    /// "line-left", "center", "line-right" or "auto".
    pub position_align: &'static str,
    pub size: f64,
    /// "start", "center", "end", "left" or "right".
    pub align: &'static str,
}

impl Default for CueSettings {
    fn default() -> Self {
        CueSettings {
            region: None,
            vertical: "",
            line: None,
            snap_to_lines: true,
            line_align: "start",
            position: None,
            position_align: "auto",
            size: 100.0,
            align: "center",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub id: String,
    pub start: f64,
    pub end: f64,
    pub settings: CueSettings,
    pub text: String,
}

/// A WebVTT region (WebVTT 3.3).
#[derive(Clone, Debug, PartialEq)]
pub struct Region {
    pub id: String,
    pub width: f64,
    pub lines: f64,
    pub anchor: (f64, f64),
    pub viewport_anchor: (f64, f64),
    pub scroll_up: bool,
}

impl Default for Region {
    fn default() -> Self {
        Region { id: String::new(), width: 100.0, lines: 3.0, anchor: (0.0, 100.0), viewport_anchor: (0.0, 100.0), scroll_up: false }
    }
}

/// What a WebVTT file holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct File {
    pub cues: Vec<Cue>,
    pub regions: Vec<Region>,
    /// The text of each STYLE block.
    pub styles: Vec<String>,
}

enum Block {
    Cue(Cue),
    Style(String),
    Region(Region),
}

struct Parser {
    s: Vec<char>,
    pos: usize,
    seen_cue: bool,
    regions: Vec<Region>,
}

fn is_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' ')
}

/// The WebVTT parser algorithm (6.1). `None`: the file's signature is not
/// valid (it does not start with "WEBVTT").
#[allow(dead_code)]
pub fn parse(input: &str) -> Option<File> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    parse_decoded(input)
}

/// The WebVTT parser algorithm (6.1) on text that has already undergone UTF-8
/// decoding (which strips at most one leading BOM).
pub fn parse_decoded(input: &str) -> Option<File> {
    // Step 1: NUL to U+FFFD, CRLF and CR to LF.
    let mut s = Vec::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\0' => s.push('\u{fffd}'),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                s.push('\n');
            }
            c => s.push(c),
        }
    }
    let sig: Vec<char> = "WEBVTT".chars().collect();
    if s.len() < 6 || s[..6] != sig[..] {
        return None;
    }
    if s.len() > 6 && !matches!(s[6], ' ' | '\t' | '\n') {
        return None;
    }
    let mut p = Parser { s, pos: 0, seen_cue: false, regions: Vec::new() };
    let mut file = File::default();
    p.collect_line();
    if p.pos >= p.s.len() {
        return Some(file);
    }
    p.pos += 1;
    if p.pos >= p.s.len() {
        return Some(file);
    }
    if p.s[p.pos] != '\n' {
        p.collect_block(true);
    } else {
        p.pos += 1;
    }
    p.skip_newlines();
    while p.pos < p.s.len() {
        match p.collect_block(false) {
            Some(Block::Cue(c)) => file.cues.push(c),
            Some(Block::Style(css)) => file.styles.push(css),
            Some(Block::Region(r)) => p.regions.push(r),
            None => {}
        }
        p.skip_newlines();
    }
    file.regions = p.regions;
    Some(file)
}

impl Parser {
    fn collect_line(&mut self) -> String {
        let start = self.pos;
        while self.pos < self.s.len() && self.s[self.pos] != '\n' {
            self.pos += 1;
        }
        self.s[start..self.pos].iter().collect()
    }

    fn skip_newlines(&mut self) {
        while self.pos < self.s.len() && self.s[self.pos] == '\n' {
            self.pos += 1;
        }
    }

    /// Collect a WebVTT block (6.1).
    fn collect_block(&mut self, in_header: bool) -> Option<Block> {
        let mut line_count = 0;
        let mut previous = self.pos;
        let mut buffer = String::new();
        let mut seen_eof = false;
        let mut seen_arrow = false;
        let mut cue: Option<Cue> = None;
        let mut style = false;
        let mut region: Option<Region> = None;
        loop {
            let line = self.collect_line();
            line_count += 1;
            if self.pos >= self.s.len() {
                seen_eof = true;
            } else {
                self.pos += 1;
            }
            if line.contains("-->") {
                if !in_header && (line_count == 1 || (line_count == 2 && !seen_arrow)) {
                    seen_arrow = true;
                    previous = self.pos;
                    let mut c = Cue { id: buffer.clone(), start: 0.0, end: 0.0, settings: CueSettings::default(), text: String::new() };
                    if timings_and_settings(&line, &self.regions, &mut c) {
                        buffer.clear();
                        self.seen_cue = true;
                        cue = Some(c);
                    } else {
                        cue = None;
                    }
                } else {
                    self.pos = previous;
                    break;
                }
            } else if line.is_empty() {
                break;
            } else {
                if !in_header && line_count == 2 {
                    let rest_blank = |prefix: &str| buffer.strip_prefix(prefix).is_some_and(|r| r.chars().all(is_ws));
                    if !self.seen_cue && rest_blank("STYLE") {
                        style = true;
                        buffer.clear();
                    } else if !self.seen_cue && rest_blank("REGION") {
                        region = Some(Region::default());
                        buffer.clear();
                    }
                }
                if !buffer.is_empty() {
                    buffer.push('\n');
                }
                buffer.push_str(&line);
                previous = self.pos;
            }
            if seen_eof {
                break;
            }
        }
        if let Some(mut c) = cue {
            c.text = buffer;
            return Some(Block::Cue(c));
        }
        if style {
            return Some(Block::Style(buffer));
        }
        if let Some(mut r) = region {
            region_settings(&buffer, &mut r);
            return Some(Block::Region(r));
        }
        None
    }
}

/// Parse a percentage string (6.3): digits, optionally a dot and digits, then `%`; 0 to 100.
pub fn percentage(s: &str) -> Option<f64> {
    let body = s.strip_suffix('%')?;
    let (int, frac) = match body.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (body, None),
    };
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(f) = frac {
        if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let v: f64 = body.parse().ok()?;
    (0.0..=100.0).contains(&v).then_some(v)
}

/// Collect WebVTT region settings (6.2).
fn region_settings(input: &str, r: &mut Region) {
    for token in input.split(is_ws).filter(|t| !t.is_empty()) {
        let Some(colon) = token.find(':') else { continue };
        if colon == 0 || colon == token.len() - 1 {
            continue;
        }
        let (name, value) = (&token[..colon], &token[colon + 1..]);
        match name {
            "id" => r.id = value.to_string(),
            "width" => {
                if let Some(v) = percentage(value) {
                    r.width = v;
                }
            }
            "lines" => {
                if value.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(v) = value.parse::<f64>() {
                        r.lines = v;
                    }
                }
            }
            "regionanchor" | "viewportanchor" => {
                let Some((x, y)) = value.split_once(',') else { continue };
                let (Some(x), Some(y)) = (percentage(x), percentage(y)) else { continue };
                if name == "regionanchor" {
                    r.anchor = (x, y);
                } else {
                    r.viewport_anchor = (x, y);
                }
            }
            "scroll" => {
                if value == "up" {
                    r.scroll_up = true;
                }
            }
            _ => {}
        }
    }
}

/// Collect a WebVTT timestamp (6.3) from `s` at `*pos`.
pub fn timestamp(s: &[char], pos: &mut usize) -> Option<f64> {
    let digits = |pos: &mut usize| {
        let start = *pos;
        while *pos < s.len() && s[*pos].is_ascii_digit() {
            *pos += 1;
        }
        s[start..*pos].iter().collect::<String>()
    };
    if *pos >= s.len() || !s[*pos].is_ascii_digit() {
        return None;
    }
    let d1 = digits(pos);
    let mut v1: f64 = d1.parse().ok()?;
    let hours = d1.len() != 2 || v1 > 59.0;
    if s.get(*pos) != Some(&':') {
        return None;
    }
    *pos += 1;
    let d2 = digits(pos);
    if d2.len() != 2 {
        return None;
    }
    let mut v2: f64 = d2.parse().ok()?;
    let v3: f64;
    if hours || s.get(*pos) == Some(&':') {
        if s.get(*pos) != Some(&':') {
            return None;
        }
        *pos += 1;
        let d3 = digits(pos);
        if d3.len() != 2 {
            return None;
        }
        v3 = d3.parse().ok()?;
    } else {
        v3 = v2;
        v2 = v1;
        v1 = 0.0;
    }
    if s.get(*pos) != Some(&'.') {
        return None;
    }
    *pos += 1;
    let d4 = digits(pos);
    if d4.len() != 3 {
        return None;
    }
    let v4: f64 = d4.parse().ok()?;
    if v2 > 59.0 || v3 > 59.0 {
        return None;
    }
    Some(v1 * 3600.0 + v2 * 60.0 + v3 + v4 / 1000.0)
}

/// Collect WebVTT cue timings and settings (6.3). False when the timings fail.
fn timings_and_settings(line: &str, regions: &[Region], cue: &mut Cue) -> bool {
    let s: Vec<char> = line.chars().collect();
    let mut pos = 0;
    let skip = |pos: &mut usize| {
        while *pos < s.len() && is_ws(s[*pos]) {
            *pos += 1;
        }
    };
    skip(&mut pos);
    let Some(start) = timestamp(&s, &mut pos) else { return false };
    cue.start = start;
    skip(&mut pos);
    for want in ['-', '-', '>'] {
        if s.get(pos) != Some(&want) {
            return false;
        }
        pos += 1;
    }
    skip(&mut pos);
    let Some(end) = timestamp(&s, &mut pos) else { return false };
    cue.end = end;
    let rest: String = s[pos..].iter().collect();
    cue_settings(&rest, regions, &mut cue.settings);
    true
}

/// Parse the WebVTT cue settings (6.3).
pub fn cue_settings(input: &str, regions: &[Region], st: &mut CueSettings) {
    for token in input.split(is_ws).filter(|t| !t.is_empty()) {
        let Some(colon) = token.find(':') else { continue };
        if colon == 0 || colon == token.len() - 1 {
            continue;
        }
        let (name, value) = (&token[..colon], &token[colon + 1..]);
        match name {
            "region" => st.region = regions.iter().rposition(|r| r.id == value),
            "vertical" => {
                if value == "rl" {
                    st.vertical = "rl";
                } else if value == "lr" {
                    st.vertical = "lr";
                }
                if !st.vertical.is_empty() {
                    st.region = None;
                }
            }
            "line" => {
                let (linepos, linealign) = match value.split_once(',') {
                    Some((p, a)) => (p, Some(a)),
                    None => (value, None),
                };
                if !linepos.bytes().any(|b| b.is_ascii_digit()) {
                    continue;
                }
                let number = if linepos.ends_with('%') {
                    match percentage(linepos) {
                        Some(n) => n,
                        None => continue,
                    }
                } else {
                    if !linepos.bytes().all(|b| b == b'-' || b == b'.' || b.is_ascii_digit()) {
                        continue;
                    }
                    if linepos[1..].contains('-') {
                        continue;
                    }
                    if linepos.matches('.').count() > 1 {
                        continue;
                    }
                    if let Some(dot) = linepos.find('.') {
                        let b = linepos.as_bytes();
                        if dot == 0 || dot == b.len() - 1 || !b[dot - 1].is_ascii_digit() || !b[dot + 1].is_ascii_digit() {
                            continue;
                        }
                    }
                    match linepos.parse::<f64>() {
                        Ok(n) if n.is_finite() => if n == 0.0 { 0.0 } else { n },
                        _ => continue,
                    }
                };
                let align = match linealign {
                    Some("start") => "start",
                    Some("center") => "center",
                    Some("end") => "end",
                    Some(_) => continue,
                    None => "start",
                };
                st.line_align = align;
                st.line = Some(number);
                st.snap_to_lines = !linepos.ends_with('%');
                st.region = None;
            }
            "position" => {
                let (colpos, colalign) = match value.split_once(',') {
                    Some((p, a)) => (p, Some(a)),
                    None => (value, None),
                };
                let Some(number) = percentage(colpos) else { continue };
                let align = match colalign {
                    Some("line-left") => "line-left",
                    Some("center") => "center",
                    Some("line-right") => "line-right",
                    Some(_) => continue,
                    None => "auto",
                };
                st.position_align = align;
                st.position = Some(number);
            }
            "size" => {
                let Some(number) = percentage(value) else { continue };
                st.size = number;
                if number != 100.0 {
                    st.region = None;
                }
            }
            "align" => {
                st.align = match value {
                    "start" => "start",
                    "center" => "center",
                    "end" => "end",
                    "left" => "left",
                    "right" => "right",
                    _ => continue,
                };
            }
            _ => {}
        }
    }
}

// ----- Cue text (6.4) ------------------------------------------------------------------------

/// A WebVTT node object (WebVTT 3.5).
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Text(String),
    Timestamp(f64),
    /// An internal node: "c", "i", "b", "u", "ruby", "rt", "v" or "lang".
    Element {
        name: &'static str,
        classes: Vec<String>,
        /// The voice of a `v`, the language of a `lang`.
        annotation: Option<String>,
        /// The applicable language.
        lang: Option<String>,
        children: Vec<Node>,
    },
}

enum Token {
    Text(String),
    Start { name: String, classes: Vec<String>, annotation: Option<String> },
    End(String),
    Timestamp(String),
}

/// Consume an HTML character reference at `*pos` (just past the `&`), with
/// `extra` as the additional allowed character. `None`: nothing consumed.
fn char_ref(s: &[char], pos: &mut usize, extra: Option<char>) -> Option<String> {
    let c = *s.get(*pos)?;
    if matches!(c, '\t' | '\n' | '\x0c' | ' ' | '<' | '&') || Some(c) == extra {
        return None;
    }
    if c == '#' {
        let mut p = *pos + 1;
        let hex = matches!(s.get(p), Some('x' | 'X'));
        if hex {
            p += 1;
        }
        let start = p;
        let mut value: u32 = 0;
        while let Some(&d) = s.get(p) {
            let Some(v) = d.to_digit(if hex { 16 } else { 10 }) else { break };
            value = value.saturating_mul(if hex { 16 } else { 10 }).saturating_add(v);
            p += 1;
        }
        if p == start {
            return None;
        }
        if s.get(p) == Some(&';') {
            p += 1;
        }
        *pos = p;
        return Some(slop_html::entities::numeric(value.min(0x110000)).to_string());
    }
    let rest: String = s[*pos..s.len().min(*pos + 40)].iter().collect();
    let (len, text) = slop_html::entities::longest_match(rest.as_bytes())?;
    // The match is ASCII, so bytes are chars.
    *pos += len;
    Some(text.to_string())
}

/// The WebVTT cue text tokenizer (6.4). At the end of the input it gives an
/// empty string token.
fn next_token(s: &[char], pos: &mut usize) -> Token {
    #[derive(PartialEq)]
    enum St {
        Data,
        Tag,
        StartTag,
        Class,
        Annotation,
        EndTag,
        Timestamp,
    }
    let mut state = St::Data;
    let mut result = String::new();
    let mut buffer = String::new();
    let mut classes: Vec<String> = Vec::new();
    loop {
        let c = s.get(*pos).copied();
        match state {
            St::Data => match c {
                Some('&') => {
                    *pos += 1;
                    match char_ref(s, pos, None) {
                        Some(t) => result.push_str(&t),
                        None => result.push('&'),
                    }
                    continue;
                }
                Some('<') => {
                    if result.is_empty() {
                        state = St::Tag;
                    } else {
                        return Token::Text(result);
                    }
                }
                None => return Token::Text(result),
                Some(c) => result.push(c),
            },
            St::Tag => match c {
                Some('\t' | '\n' | '\x0c' | ' ') => state = St::Annotation,
                Some('.') => state = St::Class,
                Some('/') => state = St::EndTag,
                Some(d) if d.is_ascii_digit() => {
                    result.push(d);
                    state = St::Timestamp;
                }
                Some('>') => {
                    *pos += 1;
                    return Token::Start { name: String::new(), classes, annotation: None };
                }
                None => return Token::Start { name: String::new(), classes, annotation: None },
                Some(c) => {
                    result.push(c);
                    state = St::StartTag;
                }
            },
            St::StartTag => match c {
                Some('\t' | '\x0c' | ' ') => state = St::Annotation,
                Some('\n') => {
                    buffer.push('\n');
                    state = St::Annotation;
                }
                Some('.') => state = St::Class,
                Some('>') => {
                    *pos += 1;
                    return Token::Start { name: result, classes, annotation: None };
                }
                None => return Token::Start { name: result, classes, annotation: None },
                Some(c) => result.push(c),
            },
            St::Class => match c {
                Some('\t' | '\x0c' | ' ') => {
                    classes.push(std::mem::take(&mut buffer));
                    state = St::Annotation;
                }
                Some('\n') => {
                    classes.push(std::mem::take(&mut buffer));
                    buffer.push('\n');
                    state = St::Annotation;
                }
                Some('.') => classes.push(std::mem::take(&mut buffer)),
                Some('>') => {
                    *pos += 1;
                    classes.push(buffer);
                    return Token::Start { name: result, classes, annotation: None };
                }
                None => {
                    classes.push(buffer);
                    return Token::Start { name: result, classes, annotation: None };
                }
                Some(c) => buffer.push(c),
            },
            St::Annotation => match c {
                Some('&') => {
                    *pos += 1;
                    match char_ref(s, pos, Some('>')) {
                        Some(t) => buffer.push_str(&t),
                        None => buffer.push('&'),
                    }
                    continue;
                }
                Some('>') | None => {
                    if c.is_some() {
                        *pos += 1;
                    }
                    let annotation = buffer.split(is_ws).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
                    return Token::Start { name: result, classes, annotation: Some(annotation) };
                }
                Some(c) => buffer.push(c),
            },
            St::EndTag => match c {
                Some('>') => {
                    *pos += 1;
                    return Token::End(result);
                }
                None => return Token::End(result),
                Some(c) => result.push(c),
            },
            St::Timestamp => match c {
                Some('>') => {
                    *pos += 1;
                    return Token::Timestamp(result);
                }
                None => return Token::Timestamp(result),
                Some(c) => result.push(c),
            },
        }
        *pos += 1;
    }
}

/// The WebVTT cue text parsing rules (6.4).
pub fn parse_cue_text(text: &str) -> Vec<Node> {
    let s: Vec<char> = text.chars().collect();
    let mut pos = 0;
    // The open elements: (name, classes, annotation, lang, children).
    struct Open {
        name: &'static str,
        classes: Vec<String>,
        annotation: Option<String>,
        lang: Option<String>,
        children: Vec<Node>,
    }
    let mut stack: Vec<Open> = Vec::new();
    let mut root: Vec<Node> = Vec::new();
    let mut langs: Vec<String> = Vec::new();
    fn close(stack: &mut Vec<Open>, root: &mut Vec<Node>) {
        let Some(o) = stack.pop() else { return };
        let node = Node::Element { name: o.name, classes: o.classes, annotation: o.annotation, lang: o.lang, children: o.children };
        match stack.last_mut() {
            Some(p) => p.children.push(node),
            None => root.push(node),
        }
    }
    fn push(stack: &mut [Open], root: &mut Vec<Node>, node: Node) {
        match stack.last_mut() {
            Some(p) => p.children.push(node),
            None => root.push(node),
        }
    }
    // The tokenizer runs at least once: an empty text is one empty text node.
    let mut first = true;
    loop {
        if !first && pos >= s.len() {
            break;
        }
        first = false;
        match next_token(&s, &mut pos) {
            Token::Text(t) => push(&mut stack, &mut root, Node::Text(t)),
            Token::Start { name, classes, annotation } => {
                let current = stack.last().map(|o| o.name);
                let kind: &'static str = match name.as_str() {
                    "c" => "c",
                    "i" => "i",
                    "b" => "b",
                    "u" => "u",
                    "ruby" => "ruby",
                    "rt" if current == Some("ruby") => "rt",
                    "v" => "v",
                    "lang" => "lang",
                    _ => continue,
                };
                let annotation = match kind {
                    "v" => Some(annotation.unwrap_or_default()),
                    "lang" => {
                        langs.push(annotation.clone().unwrap_or_default());
                        None
                    }
                    _ => None,
                };
                let classes = classes.into_iter().filter(|c| !c.is_empty()).collect();
                stack.push(Open { name: kind, classes, annotation, lang: langs.last().cloned(), children: Vec::new() });
            }
            Token::End(name) => {
                let current = stack.last().map(|o| o.name);
                match (name.as_str(), current) {
                    ("c" | "i" | "b" | "u" | "ruby" | "rt" | "v", Some(cur)) if cur == name => close(&mut stack, &mut root),
                    ("lang", Some("lang")) => {
                        close(&mut stack, &mut root);
                        langs.pop();
                    }
                    ("ruby", Some("rt")) => {
                        close(&mut stack, &mut root);
                        close(&mut stack, &mut root);
                    }
                    _ => {}
                }
            }
            Token::Timestamp(t) => {
                let chars: Vec<char> = t.chars().collect();
                let mut p = 0;
                if let Some(v) = timestamp(&chars, &mut p) {
                    if p == chars.len() {
                        push(&mut stack, &mut root, Node::Timestamp(v));
                    }
                }
            }
        }
    }
    while !stack.is_empty() {
        close(&mut stack, &mut root);
    }
    root
}

// ----- JSON for the script side ----------------------------------------------------------------

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_num(out: &mut String, v: f64) {
    if v.is_finite() {
        let v = if v == 0.0 { 0.0 } else { v };
        out.push_str(&format!("{v}"));
    } else {
        out.push_str("null");
    }
}

fn json_nodes(out: &mut String, nodes: &[Node]) {
    out.push('[');
    for (i, n) in nodes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match n {
            Node::Text(t) => json_str(out, t),
            Node::Timestamp(v) => {
                out.push_str("{\"t\":");
                json_num(out, *v);
                out.push('}');
            }
            Node::Element { name, classes, annotation, lang, children } => {
                out.push_str("{\"n\":");
                json_str(out, name);
                out.push_str(",\"c\":[");
                for (j, c) in classes.iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    json_str(out, c);
                }
                out.push(']');
                if let Some(a) = annotation {
                    out.push_str(",\"a\":");
                    json_str(out, a);
                }
                if let Some(l) = lang {
                    out.push_str(",\"l\":");
                    json_str(out, l);
                }
                out.push_str(",\"k\":");
                json_nodes(out, children);
                out.push('}');
            }
        }
    }
    out.push(']');
}

/// The file as JSON: `{cues: [{id, start, end, text, region, vertical, line,
/// snapToLines, lineAlign, position, positionAlign, size, align}], regions:
/// [{id, width, lines, anchor: [x, y], viewport: [x, y], scroll}], styles: [css]}`.
pub fn file_json(f: &File) -> String {
    let mut o = String::from("{\"cues\":[");
    for (i, c) in f.cues.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let st = &c.settings;
        o.push_str("{\"id\":");
        json_str(&mut o, &c.id);
        o.push_str(",\"start\":");
        json_num(&mut o, c.start);
        o.push_str(",\"end\":");
        json_num(&mut o, c.end);
        o.push_str(",\"text\":");
        json_str(&mut o, &c.text);
        o.push_str(",\"region\":");
        match st.region {
            Some(r) => o.push_str(&r.to_string()),
            None => o.push_str("null"),
        }
        o.push_str(",\"vertical\":");
        json_str(&mut o, st.vertical);
        o.push_str(",\"line\":");
        match st.line {
            Some(l) => json_num(&mut o, l),
            None => o.push_str("\"auto\""),
        }
        o.push_str(&format!(",\"snapToLines\":{}", st.snap_to_lines));
        o.push_str(",\"lineAlign\":");
        json_str(&mut o, st.line_align);
        o.push_str(",\"position\":");
        match st.position {
            Some(p) => json_num(&mut o, p),
            None => o.push_str("\"auto\""),
        }
        o.push_str(",\"positionAlign\":");
        json_str(&mut o, st.position_align);
        o.push_str(",\"size\":");
        json_num(&mut o, st.size);
        o.push_str(",\"align\":");
        json_str(&mut o, st.align);
        o.push('}');
    }
    o.push_str("],\"regions\":[");
    for (i, r) in f.regions.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        o.push_str("{\"id\":");
        json_str(&mut o, &r.id);
        o.push_str(",\"width\":");
        json_num(&mut o, r.width);
        o.push_str(",\"lines\":");
        json_num(&mut o, r.lines);
        o.push_str(",\"anchor\":[");
        json_num(&mut o, r.anchor.0);
        o.push(',');
        json_num(&mut o, r.anchor.1);
        o.push_str("],\"viewport\":[");
        json_num(&mut o, r.viewport_anchor.0);
        o.push(',');
        json_num(&mut o, r.viewport_anchor.1);
        o.push_str(&format!("],\"scroll\":{}}}", r.scroll_up));
    }
    o.push_str("],\"styles\":[");
    for (i, s) in f.styles.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        json_str(&mut o, s);
    }
    o.push_str("]}");
    o
}

/// Install `__vtt`: `parse(text)` gives the file as JSON ([`file_json`]) or
/// null for a bad signature; `cueText(text)` the cue text's node tree as
/// JSON (a string is a text node, `{t}` a timestamp, `{n, c, a, l, k}` an
/// internal node: name, classes, annotation, language, children).
pub fn install(rt: &mut Runtime, o: &Value) {
    rt.define_method(o, "parse", 1, |rt, _this, args| {
        let text = args.first().and_then(|v| v.as_string()).unwrap_or_default();
        Ok(match parse_decoded(&text) {
            Some(f) => rt.new_string(&file_json(&f)),
            None => Value::Null,
        })
    });
    rt.define_method(o, "cueText", 1, |rt, _this, args| {
        let text = args.first().and_then(|v| v.as_string()).unwrap_or_default();
        let mut out = String::new();
        json_nodes(&mut out, &parse_cue_text(&text));
        Ok(rt.new_string(&out))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Option<f64> {
        let c: Vec<char> = s.chars().collect();
        let mut p = 0;
        timestamp(&c, &mut p).filter(|_| p == c.len())
    }

    #[test]
    fn signature() {
        assert!(parse("WEBVTT").is_some());
        assert!(parse("\u{feff}WEBVTT\n").is_some());
        assert!(parse("WEBVTT FILE").is_some());
        assert!(parse("WEBVTT\tx").is_some());
        assert!(parse("WEBVTTX").is_none());
        assert!(parse("WEBVT").is_none());
        assert!(parse("webvtt").is_none());
        assert!(parse("").is_none());
    }

    #[test]
    fn timestamps() {
        assert_eq!(ts("00:01.500"), Some(1.5));
        assert_eq!(ts("01:00:01.500"), Some(3601.5));
        assert_eq!(ts("100:00:00.000"), Some(360000.0));
        // Over 59 makes the first number hours, and then the seconds are missing.
        assert_eq!(ts("60:00.000"), None);
        assert_eq!(ts("00:60.000"), None);
        assert_eq!(ts("00:00:60.000"), None);
        // One digit makes it hours, and then the seconds are missing.
        assert_eq!(ts("0:00.000"), None);
        assert_eq!(ts("0:00:00.000"), Some(0.0));
        assert_eq!(ts("00:00.00"), None);
        assert_eq!(ts("00:00,000"), None);
    }

    #[test]
    fn cues_and_ids() {
        let f = parse("WEBVTT\n\n1\n00:00.000 --> 00:01.000\nHello\nworld\n\n00:01.000 --> 00:02.000 align:start\r\nNo id\r\n").unwrap();
        assert_eq!(f.cues.len(), 2);
        assert_eq!(f.cues[0].id, "1");
        assert_eq!(f.cues[0].text, "Hello\nworld");
        assert_eq!(f.cues[0].end, 1.0);
        assert_eq!(f.cues[1].id, "");
        assert_eq!(f.cues[1].settings.align, "start");
        assert_eq!(f.cues[1].text, "No id");
    }

    #[test]
    fn cue_right_after_header_and_bad_timings() {
        let f = parse("WEBVTT header text\n00:00.000 --> 00:01.000\nA\n\n00:01.000 -> 00:02.000\nskipped\n\nid\n00:02.000 --> 00:03.000\nB --> C\n").unwrap();
        // A line with "-->" ends a cue's text: it starts the next block, here
        // one whose timings are bad (WebVTT 6.1, collect a WebVTT block).
        assert_eq!(f.cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["A", ""]);
        assert_eq!(f.cues[1].id, "id");
    }

    #[test]
    fn settings() {
        let mut st = CueSettings::default();
        cue_settings("vertical:rl line:-2 position:10%,line-right size:50% align:end bogus line:x", &[], &mut st);
        assert_eq!(st.vertical, "rl");
        assert_eq!(st.line, Some(-2.0));
        assert!(st.snap_to_lines);
        assert_eq!(st.position, Some(10.0));
        assert_eq!(st.position_align, "line-right");
        assert_eq!(st.size, 50.0);
        assert_eq!(st.align, "end");
        let mut st = CueSettings::default();
        cue_settings("line:50%,center position:101% size:-1% line:1.", &[], &mut st);
        assert_eq!(st.line, Some(50.0));
        assert!(!st.snap_to_lines);
        assert_eq!(st.line_align, "center");
        assert_eq!(st.position, None);
        assert_eq!(st.size, 100.0);
        let mut st = CueSettings::default();
        cue_settings("line:1-2 line:--1 line:0,bad", &[], &mut st);
        assert_eq!(st.line, None);
        // -0 normalizes to +0 and out-of-range finite overflow is ignored.
        let mut st = CueSettings::default();
        cue_settings("line:-0", &[], &mut st);
        assert_eq!(st.line.map(f64::to_bits), Some(0.0_f64.to_bits()));
        let mut st = CueSettings::default();
        cue_settings(&format!("line:1{}", "0".repeat(400)), &[], &mut st);
        assert_eq!(st.line, None);
    }

    #[test]
    fn regions_and_styles() {
        let f = parse(
            "WEBVTT\n\nREGION\nid:fred width:40% lines:3 regionanchor:0%,100% viewportanchor:10%,90% scroll:up\n\nSTYLE\n::cue { color: red }\n\n00:00.000 --> 00:01.000 region:fred\nX\n\nSTYLE\n::cue { ignored }\n\n00:01.000 --> 00:02.000 region:fred line:0\nY\n",
        )
        .unwrap();
        assert_eq!(f.regions.len(), 1);
        let r = &f.regions[0];
        assert_eq!((r.id.as_str(), r.width, r.lines, r.viewport_anchor, r.scroll_up), ("fred", 40.0, 3.0, (10.0, 90.0), true));
        assert_eq!(f.styles, ["::cue { color: red }"]);
        assert_eq!(f.cues[0].settings.region, Some(0));
        assert_eq!(f.cues[1].settings.region, None);
        // A STYLE block after a cue is a cue-less block: dropped.
        assert_eq!(f.cues.len(), 2);
    }

    #[test]
    fn cue_text_tree() {
        // An empty text is one empty text node; a lone tag is nothing.
        assert_eq!(parse_cue_text(""), [Node::Text(String::new())]);
        assert_eq!(parse_cue_text("<"), []);
        assert_eq!(parse_cue_text("&amp;"), [Node::Text("&".into())]);
        assert_eq!(parse_cue_text("<c.>"), [Node::Element { name: "c", classes: vec![], annotation: None, lang: None, children: vec![] }]);
        let nodes = parse_cue_text("<v.loud Esme Bee>Hi <b>there</b></v> &amp; <i.a.b>x<00:00:01.000>y</i><rt>no</rt><ruby>漢<rt>kan</ruby><lang en>z");
        let Node::Element { name, classes, annotation, children, .. } = &nodes[0] else { panic!() };
        assert_eq!((*name, classes.as_slice(), annotation.as_deref()), ("v", &["loud".to_string()][..], Some("Esme Bee")));
        assert_eq!(children[0], Node::Text("Hi ".into()));
        assert_eq!(nodes[1], Node::Text(" & ".into()));
        let Node::Element { name: "i", classes, children, .. } = &nodes[2] else { panic!() };
        assert_eq!(classes.len(), 2);
        assert_eq!(children[1], Node::Timestamp(1.0));
        // <rt> outside <ruby> is ignored, its text kept.
        assert_eq!(nodes[3], Node::Text("no".into()));
        let Node::Element { name: "ruby", children, .. } = &nodes[4] else { panic!() };
        assert!(matches!(&children[1], Node::Element { name: "rt", .. }));
        let Node::Element { name: "lang", lang, .. } = &nodes[5] else { panic!() };
        assert_eq!(lang.as_deref(), Some("en"));
    }

    #[test]
    fn character_references() {
        assert_eq!(parse_cue_text("&lt;&gt;&nbsp;&#65;&#x42;&bogus; & x&amp"), vec![Node::Text("<>\u{a0}AB&bogus; & x&".into())]);
    }
}
