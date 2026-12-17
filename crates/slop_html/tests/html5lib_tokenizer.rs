//! The html5lib tokenizer tests (`tests/html5lib/tokenizer/*.test`, from
//! <https://github.com/html5lib/html5lib-tests>; the format is described in
//! the README there). Each test is an input string, the tokenizer states to
//! start in, and the tokens that must come out. Expected parse errors are not
//! compared: the tokenizer does not report any.
//!
//! Every test must pass unless a rule in [`skip_reason`] applies. Set
//! `HTML5LIB_VERBOSE=1` to print each failure in full.

use slop_html::tokenizer::{State, Token, Tokenizer};
use std::collections::BTreeMap;
use std::path::Path;

/// Why a test is out of scope, if it is.
fn skip_reason(file: &str, input: Option<&str>, expected: Option<&[Tok]>) -> Option<&'static str> {
    // This file is not about the HTML tokenizer proper: it expects the output
    // after the optional "coercing an HTML DOM into an infoset" tweaks, used
    // when feeding the result to XML tools.
    if file == "xmlViolation.test" {
        return Some("expects XML infoset coercion, an optional post-processing step");
    }
    // The tokenizer's input is a Rust `&str`, which cannot contain unpaired
    // UTF-16 surrogates; a decoder would have replaced them with U+FFFD before
    // the text got this far. Tests feeding lone surrogates to the tokenizer
    // (or expecting them back) therefore cannot be expressed.
    if input.is_none() || expected.is_none() {
        return Some("lone surrogate in input or expected output, not representable in &str");
    }
    None
}

// ----- A tiny JSON parser ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    /// UTF-16 code units, since the tests contain unpaired surrogates.
    String(Vec<u16>),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl JsonParser<'_> {
    fn skip_whitespace(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) {
        assert_eq!(self.bytes.get(self.pos), Some(&byte), "JSON: expected {:?} at byte {}", byte as char, self.pos);
        self.pos += 1;
    }

    fn literal(&mut self, word: &str, value: Json) -> Json {
        assert!(self.bytes[self.pos..].starts_with(word.as_bytes()), "JSON: bad literal at byte {}", self.pos);
        self.pos += word.len();
        value
    }

    fn value(&mut self) -> Json {
        self.skip_whitespace();
        match self.bytes[self.pos] {
            b'n' => self.literal("null", Json::Null),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'"' => Json::String(self.string()),
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_whitespace();
                    if self.bytes[self.pos] == b']' {
                        self.pos += 1;
                        return Json::Array(items);
                    }
                    if !items.is_empty() {
                        self.expect(b',');
                    }
                    items.push(self.value());
                }
            }
            b'{' => {
                self.pos += 1;
                let mut members = BTreeMap::new();
                loop {
                    self.skip_whitespace();
                    if self.bytes[self.pos] == b'}' {
                        self.pos += 1;
                        return Json::Object(members);
                    }
                    if !members.is_empty() {
                        self.expect(b',');
                        self.skip_whitespace();
                    }
                    let key = String::from_utf16(&self.string()).expect("JSON: object key");
                    self.skip_whitespace();
                    self.expect(b':');
                    let value = self.value();
                    members.insert(key, value);
                }
            }
            _ => {
                let start = self.pos;
                while matches!(self.bytes.get(self.pos), Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')) {
                    self.pos += 1;
                }
                let text = std::str::from_utf8(&self.bytes[start..self.pos]).unwrap();
                Json::Number(text.parse().unwrap_or_else(|_| panic!("JSON: bad number at byte {start}")))
            }
        }
    }

    fn string(&mut self) -> Vec<u16> {
        self.expect(b'"');
        let mut out = Vec::new();
        loop {
            let start = self.pos;
            while !matches!(self.bytes[self.pos], b'"' | b'\\') {
                self.pos += 1;
            }
            out.extend(std::str::from_utf8(&self.bytes[start..self.pos]).expect("JSON: UTF-8").encode_utf16());
            self.pos += 1;
            if self.bytes[self.pos - 1] == b'"' {
                return out;
            }
            let escape = self.bytes[self.pos];
            self.pos += 1;
            out.push(match escape {
                b'"' | b'\\' | b'/' => escape as u16,
                b'b' => 8,
                b'f' => 12,
                b'n' => 10,
                b'r' => 13,
                b't' => 9,
                b'u' => {
                    let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).unwrap();
                    self.pos += 4;
                    u16::from_str_radix(hex, 16).expect("JSON: \\u escape")
                }
                other => panic!("JSON: bad escape \\{}", other as char),
            });
        }
    }
}

fn parse_json(text: &str) -> Json {
    let mut parser = JsonParser { bytes: text.as_bytes(), pos: 0 };
    let value = parser.value();
    parser.skip_whitespace();
    assert_eq!(parser.pos, text.len(), "JSON: trailing data");
    value
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(members) => members.get(key),
            _ => None,
        }
    }

    fn array(&self) -> &[Json] {
        match self {
            Json::Array(items) => items,
            other => panic!("expected an array, found {other:?}"),
        }
    }

    /// The string as text; None if it has an unpaired surrogate. With
    /// `double_escaped`, `\uXXXX` sequences in it are unescaped first.
    fn text(&self, double_escaped: bool) -> Option<String> {
        let Json::String(units) = self else { panic!("expected a string, found {self:?}") };
        if !double_escaped {
            return String::from_utf16(units).ok();
        }
        let mut out = Vec::with_capacity(units.len());
        let mut i = 0;
        while i < units.len() {
            let hex = (units[i] == b'\\' as u16 && units.get(i + 1) == Some(&(b'u' as u16)))
                .then(|| units.get(i + 2..i + 6))
                .flatten()
                .and_then(|h| String::from_utf16(h).ok())
                .and_then(|h| u16::from_str_radix(&h, 16).ok());
            match hex {
                Some(unit) => {
                    out.push(unit);
                    i += 6;
                }
                None => {
                    out.push(units[i]);
                    i += 1;
                }
            }
        }
        String::from_utf16(&out).ok()
    }
}

// ----- Running the tests ---------------------------------------------------------------

/// A token in the shape the tests describe them.
#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Doctype { name: Option<String>, public_id: Option<String>, system_id: Option<String>, correct: bool },
    StartTag { name: String, attrs: BTreeMap<String, String>, self_closing: bool },
    EndTag(String),
    Comment(String),
    ProcessingInstruction(String, String),
    Character(String),
}

/// The expected tokens; None if one of them is not representable.
fn expected_tokens(output: &Json, double_escaped: bool) -> Option<Vec<Tok>> {
    let optional = |v: &Json| match v {
        Json::Null => Some(None),
        v => v.text(double_escaped).map(Some),
    };
    let mut tokens = Vec::new();
    for token in output.array() {
        let parts = token.array();
        let kind = parts[0].text(false).unwrap();
        tokens.push(match kind.as_str() {
            "DOCTYPE" => Tok::Doctype {
                name: optional(&parts[1])?,
                public_id: optional(&parts[2])?,
                system_id: optional(&parts[3])?,
                correct: parts[4] == Json::Bool(true),
            },
            "StartTag" => {
                let mut attrs = BTreeMap::new();
                if let Some(Json::Object(members)) = parts.get(2) {
                    for (name, value) in members {
                        attrs.insert(name.clone(), value.text(double_escaped)?);
                    }
                }
                Tok::StartTag {
                    name: parts[1].text(double_escaped)?,
                    attrs,
                    self_closing: parts.get(3) == Some(&Json::Bool(true)),
                }
            }
            "EndTag" => Tok::EndTag(parts[1].text(double_escaped)?),
            "Comment" => Tok::Comment(parts[1].text(double_escaped)?),
            "ProcessingInstruction" => {
                Tok::ProcessingInstruction(parts[1].text(double_escaped)?, parts[2].text(double_escaped)?)
            }
            "Character" => Tok::Character(parts[1].text(double_escaped)?),
            other => panic!("unknown token kind {other}"),
        });
    }
    Some(tokens)
}

fn initial_state(name: &str) -> State {
    match name {
        "Data state" => State::Data,
        "PLAINTEXT state" => State::Plaintext,
        "RCDATA state" => State::Rcdata,
        "RAWTEXT state" => State::Rawtext,
        "Script data state" => State::ScriptData,
        "CDATA section state" => State::CdataSection,
        other => panic!("unknown initial state {other}"),
    }
}

fn tokenize(input: &str, state: State, last_start_tag: Option<&str>) -> Vec<Tok> {
    let mut tokenizer = Tokenizer::new(input);
    tokenizer.set_state(state);
    if let Some(name) = last_start_tag {
        tokenizer.set_last_start_tag(name);
    }
    let mut out: Vec<Tok> = Vec::new();
    loop {
        let token = match tokenizer.next_token() {
            Token::Eof => return out,
            Token::Doctype(d) => {
                Tok::Doctype { name: d.name, public_id: d.public_id, system_id: d.system_id, correct: !d.force_quirks }
            }
            Token::StartTag(tag) => Tok::StartTag {
                name: tag.name,
                attrs: tag.attrs.into_iter().map(|a| (a.name, a.value)).collect(),
                self_closing: tag.self_closing,
            },
            Token::EndTag(tag) => Tok::EndTag(tag.name),
            Token::Comment(data) => Tok::Comment(data),
            Token::ProcessingInstruction { target, data } => Tok::ProcessingInstruction(target, data),
            Token::Text(text) => {
                // "All adjacent character tokens are coalesced."
                if let Some(Tok::Character(previous)) = out.last_mut() {
                    previous.push_str(&text);
                    continue;
                }
                Tok::Character(text)
            }
        };
        out.push(token);
    }
}

#[test]
fn tokenizer() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/html5lib/tokenizer");
    let verbose = std::env::var_os("HTML5LIB_VERBOSE").is_some();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("vendored tests")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "test"))
        .collect();
    files.sort();
    assert!(files.len() >= 14, "the vendored .test files are missing");

    let (mut total_pass, mut total_fail, mut total_skip) = (0, 0, 0);
    let mut failures = Vec::new();
    let mut skip_reasons: BTreeMap<&str, usize> = BTreeMap::new();
    for path in &files {
        let file = path.file_name().unwrap().to_str().unwrap();
        let json = parse_json(&std::fs::read_to_string(path).unwrap());
        let tests = json.get("tests").or_else(|| json.get("xmlViolationTests")).expect("tests member").array();
        let (mut pass, mut fail, mut skip) = (0, 0, 0);
        for test in tests {
            let double_escaped = test.get("doubleEscaped") == Some(&Json::Bool(true));
            let input = test.get("input").unwrap().text(double_escaped);
            let expected = expected_tokens(test.get("output").unwrap(), double_escaped);
            if let Some(reason) = skip_reason(file, input.as_deref(), expected.as_deref()) {
                *skip_reasons.entry(reason).or_default() += 1;
                skip += 1;
                continue;
            }
            let (input, expected) = (input.unwrap(), expected.unwrap());
            let last_start_tag = test.get("lastStartTag").map(|t| t.text(false).unwrap());
            let states: Vec<String> = match test.get("initialStates") {
                Some(states) => states.array().iter().map(|s| s.text(false).unwrap()).collect(),
                None => vec!["Data state".to_string()],
            };
            let mut ok = true;
            for state in &states {
                let actual = tokenize(&input, initial_state(state), last_start_tag.as_deref());
                if actual != expected {
                    ok = false;
                    let description = test.get("description").and_then(|d| d.text(false)).unwrap_or_default();
                    failures.push(format!(
                        "{file}: {description} ({state})\n  input    {input:?}\n  expected {expected:?}\n  actual   {actual:?}\n"
                    ));
                    break;
                }
            }
            if ok {
                pass += 1;
            } else {
                fail += 1;
            }
        }
        println!("{file:32} {pass:5} passed {fail:4} failed {skip:4} skipped");
        total_pass += pass;
        total_fail += fail;
        total_skip += skip;
    }
    println!("tokenizer: {total_pass} passed, {total_fail} failed, {total_skip} skipped");
    for (reason, count) in &skip_reasons {
        println!("  skipped {count}: {reason}");
    }
    for failure in failures.iter().take(if verbose { usize::MAX } else { 10 }) {
        println!("{failure}");
    }
    assert_eq!(total_fail, 0, "{total_fail} html5lib tokenizer tests failed");
    assert!(total_pass > 6000, "suspiciously few tests ran: {total_pass}");
}
