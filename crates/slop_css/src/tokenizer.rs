//! CSS tokenization, CSS Syntax Module Level 3 section 4
//! (<https://www.w3.org/TR/css-syntax-3/#tokenization>).

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Ident(String),
    Function(String),
    AtKeyword(String),
    /// The bool is true for "id" type hashes (valid as `#id` selectors).
    Hash(String, bool),
    Str(String),
    BadString,
    Url(String),
    BadUrl,
    Delim(char),
    /// The bool is true if the number was written as an integer.
    Number(f32, bool),
    Percentage(f32),
    Dimension(f32, String),
    /// Legacy `<unicode-range-token>` variant kept for compatibility; no longer
    /// emitted by [`tokenize`] per CSS Syntax 3.
    UnicodeRange(u32, u32),
    Whitespace,
    Cdo,
    Cdc,
    Colon,
    Semicolon,
    Comma,
    LBracket,
    RBracket,
    LParen,
    RParen,
    LBrace,
    RBrace,
}

pub fn tokenize(input: &str) -> Vec<Token> {
    let input = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let mut chars = Vec::with_capacity(input.len());
    let mut it = input.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\r' => {
                if it.peek() == Some(&'\n') {
                    it.next();
                }
                chars.push('\n');
            }
            '\x0C' => chars.push('\n'),
            '\0' => chars.push('\u{FFFD}'),
            c => chars.push(c),
        }
    }
    let mut lexer = Lexer { c: chars, i: 0 };
    let mut tokens = Vec::new();
    while let Some(t) = lexer.next_token() {
        tokens.push(t);
    }
    tokens
}

/// CSS Syntax 3 §4.2: non-ASCII ident code point.
fn is_non_ascii_ident(c: char) -> bool {
    matches!(
        c as u32,
        0x00B7
            | 0x00C0..=0x00D6
            | 0x00D8..=0x00F6
            | 0x00F8..=0x037D
            | 0x037F..=0x1FFF
            | 0x200C..=0x200D
            | 0x203F..=0x2040
            | 0x2070..=0x218F
            | 0x2C00..=0x2FEF
            | 0x3001..=0xD7FF
            | 0xF900..=0xFDCF
            | 0xFDF0..=0xFFFD
            | 0x10000..=0x10FFFF
    )
}

/// CSS Syntax 3 §4.2: non-printable code point.
fn is_non_printable(c: char) -> bool {
    matches!(c as u32, 0x00..=0x08 | 0x0B | 0x0E..=0x1F | 0x7F)
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || is_non_ascii_ident(c)
}

fn is_name(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '-'
}

fn is_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

/// CSS Syntax 3 §4.3.8: `\` followed by anything other than a newline (including EOF).
fn valid_escape(a: Option<char>, b: Option<char>) -> bool {
    a == Some('\\') && b != Some('\n')
}

fn would_start_ident(a: Option<char>, b: Option<char>, c: Option<char>) -> bool {
    match a {
        Some('-') => b.is_some_and(|b| is_name_start(b) || b == '-') || valid_escape(b, c),
        Some(a) if is_name_start(a) => true,
        Some('\\') => valid_escape(a, b),
        _ => false,
    }
}

fn starts_number(a: Option<char>, b: Option<char>, c: Option<char>) -> bool {
    match a {
        Some('+' | '-') => b.is_some_and(|b| b.is_ascii_digit()) || (b == Some('.') && c.is_some_and(|c| c.is_ascii_digit())),
        Some('.') => b.is_some_and(|b| b.is_ascii_digit()),
        Some(a) => a.is_ascii_digit(),
        None => false,
    }
}

struct Lexer {
    c: Vec<char>,
    i: usize,
}

impl Lexer {
    fn peek(&self, n: usize) -> Option<char> {
        self.c.get(self.i + n).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek(0);
        if c.is_some() {
            self.i += 1;
        }
        c
    }

    fn skip_comments(&mut self) {
        while self.peek(0) == Some('/') && self.peek(1) == Some('*') {
            self.i += 2;
            while self.i < self.c.len() && !(self.peek(0) == Some('*') && self.peek(1) == Some('/')) {
                self.i += 1;
            }
            self.i = (self.i + 2).min(self.c.len());
        }
    }

    fn next_token(&mut self) -> Option<Token> {
        self.skip_comments();
        let c = self.bump()?;
        let (p0, p1, p2) = (self.peek(0), self.peek(1), self.peek(2));
        Some(match c {
            c if is_ws(c) => {
                while self.peek(0).is_some_and(is_ws) {
                    self.i += 1;
                }
                Token::Whitespace
            }
            '"' | '\'' => self.string(c),
            '#' => {
                if p0.is_some_and(is_name) || valid_escape(p0, p1) {
                    let is_id = would_start_ident(p0, p1, p2);
                    Token::Hash(self.name(), is_id)
                } else {
                    Token::Delim('#')
                }
            }
            '(' => Token::LParen,
            ')' => Token::RParen,
            '[' => Token::LBracket,
            ']' => Token::RBracket,
            '{' => Token::LBrace,
            '}' => Token::RBrace,
            ',' => Token::Comma,
            ':' => Token::Colon,
            ';' => Token::Semicolon,
            '+' | '.' if starts_number(Some(c), p0, p1) => {
                self.i -= 1;
                self.numeric()
            }
            '-' => {
                if starts_number(Some(c), p0, p1) {
                    self.i -= 1;
                    self.numeric()
                } else if p0 == Some('-') && p1 == Some('>') {
                    self.i += 2;
                    Token::Cdc
                } else if would_start_ident(Some(c), p0, p1) {
                    self.i -= 1;
                    self.ident_like()
                } else {
                    Token::Delim('-')
                }
            }
            '<' if p0 == Some('!') && p1 == Some('-') && p2 == Some('-') => {
                self.i += 3;
                Token::Cdo
            }
            '@' if would_start_ident(p0, p1, p2) => Token::AtKeyword(self.name()),
            '\\' if valid_escape(Some(c), p0) => {
                self.i -= 1;
                self.ident_like()
            }
            c if c.is_ascii_digit() => {
                self.i -= 1;
                self.numeric()
            }
            c if is_name_start(c) => {
                self.i -= 1;
                self.ident_like()
            }
            c => Token::Delim(c),
        })
    }

    /// After a backslash.
    fn escape(&mut self) -> char {
        match self.bump() {
            None => '\u{FFFD}',
            Some(c) if c.is_ascii_hexdigit() => {
                let mut hex = String::from(c);
                while hex.len() < 6 && self.peek(0).is_some_and(|h| h.is_ascii_hexdigit()) {
                    hex.push(self.bump().unwrap());
                }
                if self.peek(0).is_some_and(is_ws) {
                    self.i += 1;
                }
                let v = u32::from_str_radix(&hex, 16).unwrap_or(0xFFFD);
                if v == 0 || (0xD800..=0xDFFF).contains(&v) || v > 0x10FFFF {
                    '\u{FFFD}'
                } else {
                    char::from_u32(v).unwrap_or('\u{FFFD}')
                }
            }
            Some(c) => c,
        }
    }

    fn name(&mut self) -> String {
        let mut s = String::new();
        loop {
            match self.peek(0) {
                Some(c) if is_name(c) => {
                    s.push(c);
                    self.i += 1;
                }
                Some('\\') if valid_escape(self.peek(0), self.peek(1)) => {
                    self.i += 1;
                    s.push(self.escape());
                }
                _ => return s,
            }
        }
    }

    fn number(&mut self) -> (f32, bool) {
        let mut repr = String::new();
        let mut integer = true;
        if matches!(self.peek(0), Some('+' | '-')) {
            repr.push(self.bump().unwrap());
        }
        let digits = |l: &mut Lexer, repr: &mut String| {
            while l.peek(0).is_some_and(|c| c.is_ascii_digit()) {
                repr.push(l.bump().unwrap());
            }
        };
        digits(self, &mut repr);
        if self.peek(0) == Some('.') && self.peek(1).is_some_and(|c| c.is_ascii_digit()) {
            integer = false;
            repr.push(self.bump().unwrap());
            digits(self, &mut repr);
        }
        if matches!(self.peek(0), Some('e' | 'E')) {
            let sign = matches!(self.peek(1), Some('+' | '-'));
            let digit_at = if sign { 2 } else { 1 };
            if self.peek(digit_at).is_some_and(|c| c.is_ascii_digit()) {
                integer = false;
                repr.push(self.bump().unwrap());
                if sign {
                    repr.push(self.bump().unwrap());
                }
                digits(self, &mut repr);
            }
        }
        (repr.parse::<f64>().unwrap_or(0.0) as f32, integer)
    }

    fn numeric(&mut self) -> Token {
        let (value, integer) = self.number();
        if would_start_ident(self.peek(0), self.peek(1), self.peek(2)) {
            Token::Dimension(value, self.name())
        } else if self.peek(0) == Some('%') {
            self.i += 1;
            Token::Percentage(value)
        } else {
            Token::Number(value, integer)
        }
    }

    fn ident_like(&mut self) -> Token {
        let name = self.name();
        if name.eq_ignore_ascii_case("url") && self.peek(0) == Some('(') {
            self.i += 1;
            while self.peek(0).is_some_and(is_ws) && self.peek(1).is_some_and(is_ws) {
                self.i += 1;
            }
            let next = if self.peek(0).is_some_and(is_ws) { self.peek(1) } else { self.peek(0) };
            if matches!(next, Some('"' | '\'')) {
                return Token::Function(name);
            }
            return self.url();
        }
        if self.peek(0) == Some('(') {
            self.i += 1;
            return Token::Function(name);
        }
        Token::Ident(name)
    }

    fn url(&mut self) -> Token {
        let mut s = String::new();
        while self.peek(0).is_some_and(is_ws) {
            self.i += 1;
        }
        loop {
            match self.bump() {
                Some(')') | None => return Token::Url(s),
                Some(c) if is_ws(c) => {
                    while self.peek(0).is_some_and(is_ws) {
                        self.i += 1;
                    }
                    if matches!(self.peek(0), Some(')') | None) {
                        self.bump();
                        return Token::Url(s);
                    }
                    self.bad_url_remnants();
                    return Token::BadUrl;
                }
                Some(c) if matches!(c, '"' | '\'' | '(') || is_non_printable(c) => {
                    self.bad_url_remnants();
                    return Token::BadUrl;
                }
                Some('\\') => {
                    if self.peek(0) != Some('\n') {
                        s.push(self.escape());
                    } else {
                        self.bad_url_remnants();
                        return Token::BadUrl;
                    }
                }
                Some(c) => s.push(c),
            }
        }
    }

    fn bad_url_remnants(&mut self) {
        loop {
            match self.bump() {
                Some(')') | None => return,
                Some('\\') if self.peek(0) != Some('\n') => {
                    self.escape();
                }
                _ => {}
            }
        }
    }

    fn string(&mut self, quote: char) -> Token {
        let mut s = String::new();
        loop {
            match self.bump() {
                None => return Token::Str(s),
                Some(c) if c == quote => return Token::Str(s),
                Some('\n') => {
                    self.i -= 1;
                    return Token::BadString;
                }
                Some('\\') => match self.peek(0) {
                    None => {}
                    Some('\n') => self.i += 1,
                    Some(_) => s.push(self.escape()),
                },
                Some(c) => s.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Token::*;

    #[test]
    fn basic_tokens() {
        let t: Vec<Token> = tokenize("a.b > #x{color:red;margin:-1.5em 10% /* c */ 0}").into_iter().filter(|t| *t != Whitespace).collect();
        assert_eq!(
            t,
            vec![
                Ident("a".into()),
                Delim('.'),
                Ident("b".into()),
                Delim('>'),
                Hash("x".into(), true),
                LBrace,
                Ident("color".into()),
                Colon,
                Ident("red".into()),
                Semicolon,
                Ident("margin".into()),
                Colon,
                Dimension(-1.5, "em".into()),
                Percentage(10.0),
                Number(0.0, true),
                RBrace,
            ]
        );
    }

    #[test]
    fn non_legacy_unicode_range_tokens() {
        // CSS Syntax 3: u+... is not a special token; u+a tokenizes as ident, delim('+'), ident.
        assert_eq!(tokenize("u+a"), vec![Ident("u".into()), Delim('+'), Ident("a".into())]);
        assert_eq!(
            tokenize("U+0000-00FF, u+4??, U+26"),
            vec![
                Ident("U".into()),
                Number(0.0, true),
                Dimension(-0.0, "FF".into()),
                Comma,
                Whitespace,
                Ident("u".into()),
                Number(4.0, true),
                Delim('?'),
                Delim('?'),
                Comma,
                Whitespace,
                Ident("U".into()),
                Number(26.0, true),
            ]
        );
    }

    #[test]
    fn input_preprocessing_and_bom() {
        assert_eq!(tokenize("\u{FEFF}body"), vec![Ident("body".into())]);
        assert_eq!(tokenize("a\r\nb\rc\x0Cd"), vec![Ident("a".into()), Whitespace, Ident("b".into()), Whitespace, Ident("c".into()), Whitespace, Ident("d".into())]);
        assert_eq!(tokenize("foo\0bar"), vec![Ident("foo\u{FFFD}bar".into())]);
        assert_eq!(tokenize("\0"), vec![Ident("\u{FFFD}".into())]);
    }

    #[test]
    fn escaped_eof() {
        assert_eq!(tokenize("foo\\"), vec![Ident("foo\u{FFFD}".into())]);
        assert_eq!(tokenize("1foo\\"), vec![Dimension(1.0, "foo\u{FFFD}".into())]);
        assert_eq!(tokenize("#foo\\"), vec![Hash("foo\u{FFFD}".into(), true)]);
        assert_eq!(tokenize("#\\"), vec![Hash("\u{FFFD}".into(), true)]);
        assert_eq!(tokenize("url(foo\\"), vec![Url("foo\u{FFFD}".into())]);
        assert_eq!(tokenize("\"foo\\"), vec![Str("foo".into())]);
        assert_eq!(tokenize("'foo\\"), vec![Str("foo".into())]);
    }

    #[test]
    fn non_ascii_and_non_printable() {
        // U+0080 is not a non-ASCII ident code point; U+00B7 and U+00C0 and U+10000 are.
        assert_eq!(tokenize("f\u{0080}oo"), vec![Ident("f".into()), Delim('\u{0080}'), Ident("oo".into())]);
        assert_eq!(tokenize("f\u{00B7}oo"), vec![Ident("f\u{00B7}oo".into())]);
        assert_eq!(tokenize("f\u{00C0}oo"), vec![Ident("f\u{00C0}oo".into())]);
        assert_eq!(tokenize("f\u{00D7}oo"), vec![Ident("f".into()), Delim('\u{00D7}'), Ident("oo".into())]);
        assert_eq!(tokenize("f\u{10000}oo"), vec![Ident("f\u{10000}oo".into())]);
        // Non-printable code points in unquoted url() produce BadUrl.
        assert_eq!(tokenize("url(a\x01b)"), vec![BadUrl]);
        assert_eq!(tokenize("url(a\x7Fb)"), vec![BadUrl]);
    }

    #[test]
    fn strings_urls_escapes() {
        assert_eq!(tokenize("'a\\'b'"), vec![Str("a'b".into())]);
        assert_eq!(tokenize("url( x.png )"), vec![Url("x.png".into())]);
        assert_eq!(tokenize("url(\"x.png\")")[0], Function("url".into()));
        assert_eq!(tokenize("\\31 23"), vec![Ident("123".into())]);
        assert_eq!(tokenize("#123"), vec![Hash("123".into(), false)]);
        assert_eq!(tokenize("--my-var"), vec![Ident("--my-var".into())]);
        assert_eq!(tokenize("<!-- -->"), vec![Cdo, Whitespace, Cdc]);
        assert_eq!(tokenize("1e3 +.5"), vec![Number(1000.0, false), Whitespace, Number(0.5, false)]);
    }
}
