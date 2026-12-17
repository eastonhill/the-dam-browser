//! Runs the Web Platform Tests URL parsing suite (`url/resources/urltestdata.json`,
//! vendored in `tests/data`) against `slop_url`.
//!
//! Every case parses `input` against `base` (or no base when `base` is null) and
//! compares the canonical href plus each component getter, or expects failure.
//! Cases whose strings contain lone surrogates cannot be represented as Rust
//! `&str` and are skipped.

use slop_url::Url;

// ---------------------------------------------------------------------------
// A tiny JSON reader, just enough for the fixture (no dependencies allowed).

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(#[allow(dead_code)] bool),
    Num(#[allow(dead_code)] f64),
    /// `None` when the string held a lone surrogate.
    Str(Option<String>),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

struct Reader<'a> {
    s: &'a [u8],
    i: usize,
}

impl Reader<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn value(&mut self) -> Json {
        self.ws();
        match self.s[self.i] {
            b'{' => {
                self.i += 1;
                let mut m = Vec::new();
                loop {
                    self.ws();
                    if self.s[self.i] == b'}' {
                        self.i += 1;
                        break;
                    }
                    let key = match self.value() {
                        Json::Str(Some(k)) => k,
                        other => panic!("bad key {other:?}"),
                    };
                    self.ws();
                    assert_eq!(self.s[self.i], b':');
                    self.i += 1;
                    let v = self.value();
                    m.push((key, v));
                    self.ws();
                    if self.s[self.i] == b',' {
                        self.i += 1;
                    }
                }
                Json::Obj(m)
            }
            b'[' => {
                self.i += 1;
                let mut a = Vec::new();
                loop {
                    self.ws();
                    if self.s[self.i] == b']' {
                        self.i += 1;
                        break;
                    }
                    a.push(self.value());
                    self.ws();
                    if self.s[self.i] == b',' {
                        self.i += 1;
                    }
                }
                Json::Arr(a)
            }
            b'"' => self.string(),
            b'n' => {
                self.i += 4;
                Json::Null
            }
            b't' => {
                self.i += 4;
                Json::Bool(true)
            }
            b'f' => {
                self.i += 5;
                Json::Bool(false)
            }
            _ => {
                let start = self.i;
                while self.i < self.s.len() && matches!(self.s[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    self.i += 1;
                }
                Json::Num(std::str::from_utf8(&self.s[start..self.i]).unwrap().parse().unwrap())
            }
        }
    }
    fn hex4(&mut self) -> u32 {
        let h = std::str::from_utf8(&self.s[self.i..self.i + 4]).unwrap();
        self.i += 4;
        u32::from_str_radix(h, 16).unwrap()
    }
    fn string(&mut self) -> Json {
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        let mut ok = true;
        loop {
            let b = self.s[self.i];
            self.i += 1;
            match b {
                b'"' => break,
                b'\\' => {
                    let e = self.s[self.i];
                    self.i += 1;
                    let c = match e {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'u' => {
                            let u = self.hex4();
                            if (0xD800..0xDC00).contains(&u) {
                                if self.s[self.i] == b'\\' && self.s[self.i + 1] == b'u' {
                                    self.i += 2;
                                    let lo = self.hex4();
                                    if (0xDC00..0xE000).contains(&lo) {
                                        char::from_u32(0x10000 + ((u - 0xD800) << 10) + (lo - 0xDC00)).unwrap()
                                    } else {
                                        ok = false;
                                        '?'
                                    }
                                } else {
                                    ok = false;
                                    '?'
                                }
                            } else if (0xDC00..0xE000).contains(&u) {
                                ok = false;
                                '?'
                            } else {
                                char::from_u32(u).unwrap()
                            }
                        }
                        other => other as char,
                    };
                    let mut buf = [0; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                other => out.push(other),
            }
        }
        Json::Str(if ok { Some(String::from_utf8(out).unwrap()) } else { None })
    }
}

fn load() -> Vec<Json> {
    let text = include_bytes!("data/urltestdata.json");
    match (Reader { s: text, i: 0 }).value() {
        Json::Arr(a) => a,
        _ => panic!("fixture is not an array"),
    }
}

fn s(j: Option<&Json>) -> Option<&str> {
    match j {
        Some(Json::Str(Some(s))) => Some(s),
        _ => None,
    }
}

/// Returns `None` when the case passed, else a description of the mismatch.
fn run_case(case: &Json) -> Option<String> {
    let input = s(case.get("input"))?;
    let base = match case.get("base") {
        Some(Json::Str(Some(b))) => Some(b.as_str()),
        Some(Json::Str(None)) => return None,
        _ => None,
    };
    let expect_failure = matches!(case.get("failure"), Some(Json::Bool(true)));
    let base_url = match base {
        Some(b) => match Url::parse(b) {
            Ok(u) => Some(u),
            Err(e) => {
                return if expect_failure { None } else { Some(format!("base {b:?} failed to parse: {e}")) };
            }
        },
        None => None,
    };
    let result = Url::parse_with_base(input, base_url.as_ref());
    let url = match (result, expect_failure) {
        (Err(_), true) => return None,
        (Ok(u), true) => return Some(format!("{input:?} (base {base:?}) should fail, got {u}")),
        (Err(e), false) => return Some(format!("{input:?} (base {base:?}) failed: {e}")),
        (Ok(u), false) => u,
    };
    let checks: [(&str, String); 10] = [
        ("href", url.to_string()),
        ("protocol", format!("{}:", url.scheme())),
        ("username", url.username().to_string()),
        ("password", url.password().to_string()),
        ("host", url.host_with_port()),
        ("hostname", url.host().unwrap_or("").to_string()),
        ("port", url.port().map(|p| p.to_string()).unwrap_or_default()),
        ("pathname", url.path().to_string()),
        ("search", url.search()),
        ("hash", url.hash()),
    ];
    for (key, got) in checks {
        if let Some(want) = s(case.get(key))
            && want != got
        {
            return Some(format!("{input:?} (base {base:?}): {key} = {got:?}, want {want:?}"));
        }
    }
    if let Some(want) = s(case.get("origin")) {
        let got = url.origin();
        if want != got {
            return Some(format!("{input:?} (base {base:?}): origin = {got:?}, want {want:?}"));
        }
    }
    None
}

#[test]
fn wpt_urltestdata() {
    let cases = load();
    let mut total = 0;
    let mut failures = Vec::new();
    for case in cases.iter().filter(|c| matches!(c, Json::Obj(_))) {
        total += 1;
        if let Some(f) = run_case(case) {
            failures.push(f);
        }
    }
    for f in &failures {
        println!("FAIL {f}");
    }
    println!("urltestdata: {}/{} passed", total - failures.len(), total);
    assert!(failures.is_empty(), "{} of {} WPT URL cases failed", failures.len(), total);
}

/// Mutates every WPT input many times and checks that parsing never panics
/// and that serialisation is idempotent: re-parsing an href yields the same href.
#[test]
fn mutated_inputs_never_panic_and_round_trip() {
    const ALPHABET: &[char] = &[
        '/', '\\', ':', '@', '?', '#', '[', ']', '.', '%', '2', 'e', 'x', '0', 'f', ' ', '\t', '|', 'C', 'ü', '。',
        '\u{AD}', '\u{FFFD}', 'Ｇ', '\0', '-', 'n',
    ];
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let bases: Vec<Url> = ["http://example.org/a/b?q#f", "file:///C:/dir/x", "sc://h/p", "about:blank"]
        .iter()
        .map(|b| Url::parse(b).unwrap())
        .collect();
    let mut checked = 0;
    for case in load() {
        let Some(input) = s(case.get("input")).map(str::to_string) else { continue };
        for _ in 0..12 {
            let mut chars: Vec<char> = input.chars().collect();
            for _ in 0..1 + rand() % 3 {
                let pos = if chars.is_empty() { 0 } else { (rand() as usize) % (chars.len() + 1) };
                match rand() % 3 {
                    0 => chars.insert(pos, ALPHABET[(rand() as usize) % ALPHABET.len()]),
                    1 if pos < chars.len() => {
                        chars.remove(pos);
                    }
                    _ => {
                        let tail: Vec<char> = chars[pos..].iter().take(4).copied().collect();
                        for (i, c) in tail.into_iter().enumerate() {
                            chars.insert(pos + i, c);
                        }
                    }
                }
            }
            let mutated: String = chars.into_iter().collect();
            let base = &bases[(rand() as usize) % bases.len()];
            for url in [Url::parse(&mutated), Url::parse_with_base(&mutated, Some(base))].into_iter().flatten() {
                let href = url.to_string();
                let again =
                    Url::parse(&href).unwrap_or_else(|e| panic!("{mutated:?} -> {href:?} does not re-parse: {e}"));
                assert_eq!(again.to_string(), href, "input {mutated:?}");
                checked += 1;
            }
        }
    }
    assert!(checked > 5000, "only {checked} URLs parsed");
}

/// The WPT setter cases (`url/resources/setters_tests.json`, vendored in
/// `tests/data`): parse `href`, set one part to `new_value`, and compare
/// the parts the case expects.
#[test]
fn wpt_setters() {
    let text = include_bytes!("data/setters_tests.json");
    let Json::Obj(parts) = (Reader { s: text, i: 0 }).value() else { panic!("fixture is not an object") };
    let (mut total, mut failures) = (0, Vec::new());
    for (part, cases) in &parts {
        let Json::Arr(cases) = cases else { continue };
        for case in cases {
            let (Some(href), Some(value)) = (s(case.get("href")), s(case.get("new_value"))) else { continue };
            total += 1;
            let mut url = Url::parse(href).expect("setter case href parses");
            match part.as_str() {
                "protocol" => url.set_protocol(value),
                "username" => url.set_username(value),
                "password" => url.set_password(value),
                "host" => url.set_host(value),
                "hostname" => url.set_hostname(value),
                "port" => url.set_port(value),
                "pathname" => url.set_pathname(value),
                "search" => url.set_search(value),
                "hash" => url.set_hash(value),
                _ => continue,
            }
            let Some(Json::Obj(expected)) = case.get("expected") else { continue };
            for (key, want) in expected {
                let Json::Str(Some(want)) = want else { continue };
                let got = match key.as_str() {
                    "href" => url.to_string(),
                    "protocol" => format!("{}:", url.scheme()),
                    "username" => url.username().to_string(),
                    "password" => url.password().to_string(),
                    "host" => url.host_with_port(),
                    "hostname" => url.host().unwrap_or("").to_string(),
                    "port" => url.port().map(|p| p.to_string()).unwrap_or_default(),
                    "pathname" => url.path().to_string(),
                    "search" => url.search(),
                    "hash" => url.hash(),
                    _ => continue,
                };
                if &got != want {
                    failures.push(format!("{part} {href:?} := {value:?}: {key} = {got:?}, want {want:?}"));
                    break;
                }
            }
        }
    }
    for f in &failures {
        println!("FAIL {f}");
    }
    println!("setters: {}/{} passed", total - failures.len(), total);
    assert!(failures.is_empty(), "{} of {} WPT URL setter cases failed", failures.len(), total);
}
