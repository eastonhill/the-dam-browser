//! Tokenizer (ECMA-262 §12). Works on UTF-16 code units. Regular expression
//! literals and template continuations are rescanned on request from the parser,
//! which knows the syntactic context.

use crate::interner::Interner;
use crate::value::{Atom, JsStr};

#[derive(Debug, Clone)]
pub struct SyntaxError {
    pub msg: String,
    /// Offset in UTF-16 code units.
    pub pos: u32,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum P {
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    Ellipsis,
    Semi,
    Comma,
    Lt,
    Gt,
    Le,
    Ge,
    EqEq,
    Ne,
    EqEqEq,
    NeEq,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    StarStar,
    PlusPlus,
    MinusMinus,
    Shl,
    Shr,
    UShr,
    Amp,
    Pipe,
    Caret,
    Bang,
    Tilde,
    AmpAmp,
    PipePipe,
    QQ,
    Question,
    QDot,
    Colon,
    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
    PercentAssign,
    StarStarAssign,
    ShlAssign,
    ShrAssign,
    UShrAssign,
    AmpAssign,
    PipeAssign,
    CaretAssign,
    AmpAmpAssign,
    PipePipeAssign,
    QQAssign,
    Arrow,
}

#[derive(Clone, Debug)]
pub enum Tok {
    Eof,
    /// Identifier name (keywords included); the flag is true if it contained escapes.
    Ident(Atom, bool),
    Private(Atom),
    Num(f64),
    BigInt(crate::bigint::BigInt),
    /// String value; the flag is true if it contained escapes or continuations.
    Str(JsStr, bool),
    Template { cooked: Option<JsStr>, raw: JsStr, tail: bool },
    Regex(JsStr, JsStr),
    P(P),
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub start: u32,
    pub end: u32,
    /// A line terminator precedes this token.
    pub nl: bool,
    /// Contains a legacy octal literal or escape (an error in strict code).
    pub octal: bool,
}

pub struct Lexer<'a> {
    pub src: &'a [u16],
    pub pos: usize,
    pub interner: &'a mut Interner,
    /// Legacy octal literal/escape seen (an error in strict code).
    pub octal_pos: Option<u32>,
    /// Annex B HTML-like comments (`<!--`, `-->`); not in module code.
    pub html_comments: bool,
}

fn is_line_term(u: u16) -> bool {
    matches!(u, 10 | 13 | 0x2028 | 0x2029)
}

fn is_ws(u: u16) -> bool {
    matches!(u, 9 | 11 | 12 | 32 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000 | 0xFEFF)
}

pub fn is_id_start(c: u32) -> bool {
    if c < 128 {
        let b = c as u8;
        return b.is_ascii_alphabetic() || b == b'$' || b == b'_';
    }
    if c == 0x2E2F {
        return false;
    }
    match char::from_u32(c) {
        Some(ch) => ch.is_alphabetic() || matches!(c, 0x2118 | 0x212E | 0x309B | 0x309C | 0x1885 | 0x1886),
        None => false,
    }
}

pub fn is_id_part(c: u32) -> bool {
    if c < 128 {
        let b = c as u8;
        return b.is_ascii_alphanumeric() || b == b'$' || b == b'_';
    }
    if c == 0x200C || c == 0x200D {
        return true;
    }
    if c == 0x2E2F || c == 0x180E {
        return false;
    }
    match char::from_u32(c) {
        // No Unicode tables for ID_Continue (combining marks, digits of all
        // scripts): beyond the known letters accept anything that is not
        // whitespace, punctuation or a symbol block.
        Some(ch) if c >= 0x300 => {
            ch.is_alphanumeric()
                || matches!(c, 0x2118 | 0x212E | 0x309B | 0x309C | 0x30FB | 0xFF65)
                || !(ch.is_whitespace()
                    || matches!(c, 0x2000..=0x200B | 0x200E..=0x203E | 0x2041..=0x2053 | 0x2055..=0x20CF | 0x2100..=0x2BFF | 0x2E00..=0x2E7F | 0x3000..=0x3004 | 0x3008..=0x3020 | 0x3030 | 0x303D..=0x303F
                        | 0xD800..=0xF8FF | 0xFD3E | 0xFD3F | 0xFE10..=0xFE1F | 0xFE30..=0xFE32 | 0xFE35..=0xFE4C | 0xFE50..=0xFE6F | 0xFEFF | 0xFF00..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF3E | 0xFF40 | 0xFF5B..=0xFF64 | 0xFFF0..=0xFFFF
                        | 0x1D000..=0x1D164 | 0x1D16A..=0x1D16C | 0x1D173..=0x1D17A | 0x1D183..=0x1D184 | 0x1D18C..=0x1D1A9 | 0x1D1AE..=0x1D241 | 0x1D245..=0x1D3FF | 0x1F000..=0x1FAFF | 0xE0000..=0xE00FF | 0xF0000..=0x10FFFF)
                    || (c & 0xFFFE) == 0xFFFE)
        }
        Some(ch) => {
            ch.is_alphanumeric()
                || matches!(c, 0x300..=0x36F | 0x483..=0x487 | 0x591..=0x5BD | 0x610..=0x61A | 0x64B..=0x669 | 0x900..=0x963
                    | 0x1DC0..=0x1DFF | 0x20D0..=0x20DC | 0x203F | 0x2040 | 0x2054 | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0xFE33 | 0xFE34
                    | 0xFE4D..=0xFE4F | 0xFF3F | 0xB7 | 0x387 | 0x1369..=0x1371 | 0x19DA | 0xE0100..=0xE01EF | 0x2118 | 0x212E | 0x309B | 0x309C)
        }
        None => false,
    }
}

fn hex_val(u: u16) -> Option<u32> {
    char::from_u32(u as u32).and_then(|c| c.to_digit(16))
}

fn push_cp(out: &mut Vec<u16>, c: u32) {
    if c >= 0x10000 {
        let c = c - 0x10000;
        out.push(0xD800 + (c >> 10) as u16);
        out.push(0xDC00 + (c & 0x3FF) as u16);
    } else {
        out.push(c as u16);
    }
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a [u16], interner: &'a mut Interner) -> Lexer<'a> {
        let mut l = Lexer { src, pos: 0, interner, octal_pos: None, html_comments: true };
        // Hashbang (§12.5).
        if l.at(0) == b'#' as u16 && l.at(1) == b'!' as u16 {
            while l.pos < l.src.len() && !is_line_term(l.src[l.pos]) {
                l.pos += 1;
            }
        }
        l
    }

    fn at(&self, off: usize) -> u16 {
        self.src.get(self.pos + off).copied().unwrap_or(0)
    }
    fn eof(&self) -> bool {
        self.pos >= self.src.len()
    }
    fn err<T>(&self, msg: &str) -> Result<T, SyntaxError> {
        Err(SyntaxError { msg: msg.to_string(), pos: self.pos.min(self.src.len()) as u32 })
    }
    /// Code point at the cursor and its width in code units.
    fn cp(&self) -> (u32, usize) {
        let a = self.at(0) as u32;
        if (0xD800..0xDC00).contains(&a) {
            let b = self.at(1) as u32;
            if (0xDC00..0xE000).contains(&b) {
                return (0x10000 + ((a - 0xD800) << 10) + (b - 0xDC00), 2);
            }
        }
        (a, 1)
    }

    /// Skips whitespace and comments; returns true if a line terminator was crossed.
    fn skip_trivia(&mut self, mut line_start: bool) -> Result<bool, SyntaxError> {
        let mut nl = false;
        loop {
            if self.eof() {
                break;
            }
            let c = self.at(0);
            if is_line_term(c) {
                nl = true;
                line_start = true;
                self.pos += 1;
            } else if is_ws(c) {
                self.pos += 1;
            } else if c == b'/' as u16 && self.at(1) == b'/' as u16 {
                self.skip_line();
            } else if c == b'/' as u16 && self.at(1) == b'*' as u16 {
                self.pos += 2;
                loop {
                    if self.eof() {
                        return self.err("Unterminated comment");
                    }
                    if self.at(0) == b'*' as u16 && self.at(1) == b'/' as u16 {
                        self.pos += 2;
                        break;
                    }
                    if is_line_term(self.at(0)) {
                        nl = true;
                        line_start = true;
                    }
                    self.pos += 1;
                }
            } else if !self.html_comments {
                break;
            } else if c == b'<' as u16 && self.at(1) == b'!' as u16 && self.at(2) == b'-' as u16 && self.at(3) == b'-' as u16 {
                // Annex B.1.1 HTML-like comments.
                self.skip_line();
            } else if c == b'-' as u16 && line_start && self.at(1) == b'-' as u16 && self.at(2) == b'>' as u16 {
                self.skip_line();
            } else {
                break;
            }
        }
        Ok(nl)
    }
    fn skip_line(&mut self) {
        while !self.eof() && !is_line_term(self.at(0)) {
            self.pos += 1;
        }
    }

    pub fn next(&mut self) -> Result<Token, SyntaxError> {
        let nl = self.skip_trivia(self.pos == 0)?;
        let start = self.pos as u32;
        let before = self.octal_pos;
        let tok = self.scan()?;
        Ok(Token { tok, start, end: self.pos as u32, nl, octal: self.octal_pos != before })
    }

    fn scan(&mut self) -> Result<Tok, SyntaxError> {
        if self.eof() {
            return Ok(Tok::Eof);
        }
        let c = self.at(0);
        let (cp, _) = self.cp();
        if is_id_start(cp) || c == b'\\' as u16 {
            let (name, esc) = self.ident_name()?;
            return Ok(Tok::Ident(name, esc));
        }
        if c < 128 {
            let b = c as u8;
            if b.is_ascii_digit() || (b == b'.' && (self.at(1) as u8).is_ascii_digit() && self.at(1) < 128) {
                return self.number();
            }
            if b == b'"' || b == b'\'' {
                return self.string(c);
            }
            if b == b'`' {
                self.pos += 1;
                return self.template();
            }
            if b == b'#' {
                self.pos += 1;
                let (cp, _) = self.cp();
                if !is_id_start(cp) && self.at(0) != b'\\' as u16 {
                    return self.err("Invalid or unexpected token");
                }
                let (name, _) = self.ident_name()?;
                return Ok(Tok::Private(name));
            }
            return self.punct();
        }
        self.err("Invalid or unexpected token")
    }

    fn ident_name(&mut self) -> Result<(Atom, bool), SyntaxError> {
        let start = self.pos;
        let mut esc = false;
        let mut buf: Vec<u16> = Vec::new();
        let mut first = true;
        loop {
            let c = self.at(0);
            if c == b'\\' as u16 {
                if self.at(1) != b'u' as u16 {
                    return self.err("Invalid Unicode escape sequence");
                }
                if !esc {
                    esc = true;
                    buf.extend_from_slice(&self.src[start..self.pos]);
                }
                self.pos += 2;
                let v = self.unicode_escape_body()?;
                let ok = if first { is_id_start(v) } else { is_id_part(v) };
                if !ok {
                    return self.err("Invalid Unicode escape sequence");
                }
                push_cp(&mut buf, v);
            } else {
                let (cp, w) = self.cp();
                if self.eof() || !is_id_part(cp) {
                    break;
                }
                if esc {
                    buf.extend_from_slice(&self.src[self.pos..self.pos + w]);
                }
                self.pos += w;
            }
            first = false;
        }
        let atom = if esc { self.interner.intern_units(&buf) } else { self.interner.intern_units(&self.src[start..self.pos]) };
        Ok((atom, esc))
    }

    /// After `\u`: `XXXX` or `{X...}`.
    fn unicode_escape_body(&mut self) -> Result<u32, SyntaxError> {
        if self.at(0) == b'{' as u16 {
            self.pos += 1;
            let mut v: u32 = 0;
            let mut n = 0;
            while let Some(d) = hex_val(self.at(0)) {
                if self.eof() {
                    break;
                }
                v = v.saturating_mul(16).saturating_add(d);
                if v > 0x10FFFF {
                    return self.err("Undefined Unicode code-point");
                }
                n += 1;
                self.pos += 1;
            }
            if n == 0 || self.at(0) != b'}' as u16 {
                return self.err("Invalid Unicode escape sequence");
            }
            self.pos += 1;
            Ok(v)
        } else {
            let mut v = 0;
            for _ in 0..4 {
                match hex_val(self.at(0)) {
                    Some(d) if !self.eof() => v = v * 16 + d,
                    _ => return self.err("Invalid Unicode escape sequence"),
                }
                self.pos += 1;
            }
            Ok(v)
        }
    }

    fn digits(&mut self, radix: u32, out: &mut String) -> Result<(), SyntaxError> {
        let mut last_sep = true;
        loop {
            let c = self.at(0);
            if c == b'_' as u16 {
                if last_sep {
                    return self.err("Numeric separators are not allowed here");
                }
                last_sep = true;
                self.pos += 1;
                continue;
            }
            match char::from_u32(c as u32) {
                Some(ch) if !self.eof() && ch.is_digit(radix) => {
                    out.push(ch);
                    last_sep = false;
                    self.pos += 1;
                }
                _ => break,
            }
        }
        if last_sep && !out.is_empty() {
            return self.err("Numeric separators are not allowed at the end of numeric literals");
        }
        Ok(())
    }

    fn number(&mut self) -> Result<Tok, SyntaxError> {
        let begin = self.pos;
        let c0 = self.at(0) as u8;
        let c1 = self.at(1) as u8 as char;
        let mut value;
        let radix = if c0 == b'0' {
            match c1 {
                'x' | 'X' => 16,
                'o' | 'O' => 8,
                'b' | 'B' => 2,
                _ => 0,
            }
        } else {
            0
        };
        if radix != 0 {
            self.pos += 2;
            let mut s = String::new();
            self.digits(radix, &mut s)?;
            if s.is_empty() {
                return self.err("Invalid or unexpected token");
            }
            value = 0.0;
            for ch in s.chars() {
                value = value * radix as f64 + ch.to_digit(radix).unwrap_or(0) as f64;
            }
        } else if c0 == b'0' && self.at(1) == b'_' as u16 {
            return self.err("Numeric separators are not allowed after a leading 0");
        } else if c0 == b'0' && self.at(1) < 128 && (self.at(1) as u8).is_ascii_digit() {
            // Legacy octal (or decimal with leading zero when it contains 8/9).
            let start = self.pos;
            self.octal_pos = Some(start as u32);
            let mut s = String::new();
            while self.at(0) < 128 && (self.at(0) as u8).is_ascii_digit() {
                s.push(self.at(0) as u8 as char);
                self.pos += 1;
            }
            if s.bytes().all(|b| b < b'8') {
                value = 0.0;
                for b in s.bytes() {
                    value = value * 8.0 + (b - b'0') as f64;
                }
            } else {
                let mut t = s;
                if self.at(0) == b'.' as u16 {
                    self.pos += 1;
                    t.push('.');
                    if self.at(0) == b'_' as u16 {
                        return self.err("Numeric separators are not allowed here");
                    }
                    let mut f = String::new();
                    self.digits(10, &mut f)?;
                    t.push_str(&f);
                }
                self.exponent(&mut t)?;
                value = t.parse().unwrap_or(f64::NAN);
            }
        } else {
            let mut s = String::new();
            self.digits(10, &mut s)?;
            if self.at(0) == b'.' as u16 {
                self.pos += 1;
                s.push('.');
                if self.at(0) == b'_' as u16 {
                    return self.err("Numeric separators are not allowed here");
                }
                let mut f = String::new();
                self.digits(10, &mut f)?;
                s.push_str(&f);
            }
            self.exponent(&mut s)?;
            if s.ends_with('.') {
                s.push('0');
            }
            if s.starts_with('.') {
                s.insert(0, '0');
            }
            value = s.parse().unwrap_or(f64::NAN);
        }
        if self.at(0) == b'n' as u16 {
            let text = &self.src[begin..self.pos];
            let integer = radix != 0 || !text.iter().any(|&u| u == b'.' as u16 || u == b'e' as u16 || u == b'E' as u16);
            // No legacy octal or leading-zero decimal BigInts either (`07n`, `08n`).
            let leading_zero = radix == 0 && text.len() > 1 && text[0] == b'0' as u16;
            if !integer || leading_zero {
                return self.err("Invalid BigInt literal");
            }
            let digits: String = text.iter().skip(if radix != 0 { 2 } else { 0 }).filter(|&&u| u != b'_' as u16).map(|&u| u as u8 as char).collect();
            self.pos += 1;
            let (cp, _) = self.cp();
            if !self.eof() && (is_id_start(cp) || (cp < 128 && (cp as u8).is_ascii_digit()) || cp == b'\\' as u32) {
                return self.err("Identifier starts immediately after numeric literal");
            }
            return match crate::bigint::BigInt::parse_digits(&digits, if radix == 0 { 10 } else { radix }) {
                Some(b) => Ok(Tok::BigInt(b)),
                None => self.err("Invalid BigInt literal"),
            };
        }
        let (cp, _) = self.cp();
        if !self.eof() && (is_id_start(cp) || (cp < 128 && (cp as u8).is_ascii_digit()) || cp == b'\\' as u32) {
            return self.err("Identifier starts immediately after numeric literal");
        }
        Ok(Tok::Num(value))
    }

    fn exponent(&mut self, s: &mut String) -> Result<(), SyntaxError> {
        if self.at(0) == b'e' as u16 || self.at(0) == b'E' as u16 {
            self.pos += 1;
            s.push('e');
            if self.at(0) == b'+' as u16 || self.at(0) == b'-' as u16 {
                s.push(self.at(0) as u8 as char);
                self.pos += 1;
            }
            let mut d = String::new();
            self.digits(10, &mut d)?;
            if d.is_empty() {
                return self.err("Invalid or unexpected token");
            }
            s.push_str(&d);
        }
        Ok(())
    }

    /// Escape sequence after the backslash. Ok(None) means "contributes nothing"
    /// (line continuation); Err in template mode makes the cooked value undefined.
    fn escape(&mut self, out: &mut Vec<u16>, template: bool) -> Result<(), SyntaxError> {
        let c = self.at(0);
        if self.eof() {
            return self.err("Invalid or unexpected token");
        }
        self.pos += 1;
        match c {
            0x6E => out.push(10),
            0x74 => out.push(9),
            0x72 => out.push(13),
            0x62 => out.push(8),
            0x66 => out.push(12),
            0x76 => out.push(11),
            13 => {
                if self.at(0) == 10 {
                    self.pos += 1;
                }
            }
            10 | 0x2028 | 0x2029 => {}
            0x78 => {
                let a = hex_val(self.at(0));
                let b = hex_val(self.at(1));
                match (a, b) {
                    (Some(a), Some(b)) if self.pos + 1 < self.src.len() => {
                        out.push((a * 16 + b) as u16);
                        self.pos += 2;
                    }
                    _ => return self.err("Invalid hexadecimal escape sequence"),
                }
            }
            0x75 => {
                let v = self.unicode_escape_body()?;
                push_cp(out, v);
            }
            0x30..=0x37 => {
                let next = self.at(0);
                let next_digit = next < 128 && (next as u8).is_ascii_digit();
                if c == 0x30 && !next_digit {
                    out.push(0);
                } else {
                    if template {
                        return self.err("Octal escape sequences are not allowed in template strings");
                    }
                    self.octal_pos = Some(self.pos as u32 - 1);
                    let mut v = (c - 0x30) as u32;
                    let max = if c <= 0x33 { 2 } else { 1 };
                    for _ in 0..max {
                        let d = self.at(0);
                        if (0x30..=0x37).contains(&d) {
                            v = v * 8 + (d - 0x30) as u32;
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    out.push(v as u16);
                }
            }
            0x38 | 0x39 => {
                if template {
                    return self.err("\\8 and \\9 are not allowed in template strings");
                }
                self.octal_pos = Some(self.pos as u32 - 1);
                out.push(c);
            }
            _ => out.push(c),
        }
        Ok(())
    }

    fn string(&mut self, quote: u16) -> Result<Tok, SyntaxError> {
        self.pos += 1;
        let mut out = Vec::new();
        let mut esc = false;
        loop {
            if self.eof() {
                return self.err("Invalid or unexpected token");
            }
            let c = self.at(0);
            if c == quote {
                self.pos += 1;
                break;
            }
            if c == b'\\' as u16 {
                self.pos += 1;
                esc = true;
                self.escape(&mut out, false)?;
            } else if c == 10 || c == 13 {
                return self.err("Invalid or unexpected token");
            } else {
                out.push(c);
                self.pos += 1;
            }
        }
        Ok(Tok::Str(JsStr::from_units(out), esc))
    }

    /// Scans template characters up to `${` or the closing backtick; the cursor
    /// is just past the opening backtick or the `}` of a substitution.
    fn template(&mut self) -> Result<Tok, SyntaxError> {
        let mut cooked: Option<Vec<u16>> = Some(Vec::new());
        let mut raw = Vec::new();
        loop {
            if self.eof() {
                return self.err("Unterminated template literal");
            }
            let c = self.at(0);
            if c == b'`' as u16 {
                self.pos += 1;
                return Ok(Tok::Template { cooked: cooked.map(JsStr::from_units), raw: JsStr::from_units(raw), tail: true });
            }
            if c == b'$' as u16 && self.at(1) == b'{' as u16 {
                self.pos += 2;
                return Ok(Tok::Template { cooked: cooked.map(JsStr::from_units), raw: JsStr::from_units(raw), tail: false });
            }
            if c == b'\\' as u16 {
                let start = self.pos;
                self.pos += 1;
                let mut tmp = Vec::new();
                match self.escape(&mut tmp, true) {
                    Ok(()) => {
                        if let Some(c) = cooked.as_mut() {
                            c.extend_from_slice(&tmp)
                        }
                    }
                    Err(_) => {
                        cooked = None;
                        // Resynchronise: skip the backslash and the next unit.
                        self.pos = (start + 2).min(self.src.len());
                    }
                }
                // Raw: source text with CR LF normalised.
                let mut i = start;
                while i < self.pos {
                    let u = self.src[i];
                    if u == 13 {
                        raw.push(10);
                        if self.src.get(i + 1) == Some(&10) {
                            i += 1;
                        }
                    } else {
                        raw.push(u);
                    }
                    i += 1;
                }
            } else if c == 13 {
                self.pos += 1;
                if self.at(0) == 10 {
                    self.pos += 1;
                }
                raw.push(10);
                if let Some(c) = cooked.as_mut() {
                    c.push(10)
                }
            } else {
                raw.push(c);
                if let Some(k) = cooked.as_mut() {
                    k.push(c)
                }
                self.pos += 1;
            }
        }
    }

    /// The parser saw `}` closing a template substitution at `start`.
    pub fn rescan_template(&mut self, start: u32) -> Result<Token, SyntaxError> {
        self.pos = start as usize + 1;
        let tok = self.template()?;
        Ok(Token { tok, start, end: self.pos as u32, nl: false, octal: false })
    }

    /// The parser saw `/` or `/=` at `start` where an expression is expected.
    pub fn rescan_regex(&mut self, start: u32, nl: bool) -> Result<Token, SyntaxError> {
        self.pos = start as usize + 1;
        let body_start = self.pos;
        let mut in_class = false;
        loop {
            if self.eof() || is_line_term(self.at(0)) {
                return self.err("Invalid regular expression: missing /");
            }
            let c = self.at(0);
            if c == b'\\' as u16 {
                self.pos += 1;
                if self.eof() || is_line_term(self.at(0)) {
                    return self.err("Invalid regular expression: missing /");
                }
            } else if c == b'[' as u16 {
                in_class = true;
            } else if c == b']' as u16 {
                in_class = false;
            } else if c == b'/' as u16 && !in_class {
                break;
            }
            self.pos += 1;
        }
        let body = JsStr::from_slice(&self.src[body_start..self.pos]);
        self.pos += 1;
        let fstart = self.pos;
        loop {
            let (cp, w) = self.cp();
            if self.eof() || !is_id_part(cp) {
                break;
            }
            self.pos += w;
        }
        let flags = JsStr::from_slice(&self.src[fstart..self.pos]);
        Ok(Token { tok: Tok::Regex(body, flags), start, end: self.pos as u32, nl, octal: false })
    }

    fn punct(&mut self) -> Result<Tok, SyntaxError> {
        let a = self.at(0) as u8;
        let b = if self.at(1) < 128 { self.at(1) as u8 } else { 0 };
        let c = if self.at(2) < 128 { self.at(2) as u8 } else { 0 };
        let d = if self.at(3) < 128 { self.at(3) as u8 } else { 0 };
        let (p, n) = match (a, b, c, d) {
            (b'{', ..) => (P::LBrace, 1),
            (b'}', ..) => (P::RBrace, 1),
            (b'(', ..) => (P::LParen, 1),
            (b')', ..) => (P::RParen, 1),
            (b'[', ..) => (P::LBracket, 1),
            (b']', ..) => (P::RBracket, 1),
            (b'.', b'.', b'.', _) => (P::Ellipsis, 3),
            (b'.', ..) => (P::Dot, 1),
            (b';', ..) => (P::Semi, 1),
            (b',', ..) => (P::Comma, 1),
            (b'<', b'<', b'=', _) => (P::ShlAssign, 3),
            (b'<', b'<', ..) => (P::Shl, 2),
            (b'<', b'=', ..) => (P::Le, 2),
            (b'<', ..) => (P::Lt, 1),
            (b'>', b'>', b'>', b'=') => (P::UShrAssign, 4),
            (b'>', b'>', b'>', _) => (P::UShr, 3),
            (b'>', b'>', b'=', _) => (P::ShrAssign, 3),
            (b'>', b'>', ..) => (P::Shr, 2),
            (b'>', b'=', ..) => (P::Ge, 2),
            (b'>', ..) => (P::Gt, 1),
            (b'=', b'=', b'=', _) => (P::EqEqEq, 3),
            (b'=', b'=', ..) => (P::EqEq, 2),
            (b'=', b'>', ..) => (P::Arrow, 2),
            (b'=', ..) => (P::Assign, 1),
            (b'!', b'=', b'=', _) => (P::NeEq, 3),
            (b'!', b'=', ..) => (P::Ne, 2),
            (b'!', ..) => (P::Bang, 1),
            (b'+', b'+', ..) => (P::PlusPlus, 2),
            (b'+', b'=', ..) => (P::PlusAssign, 2),
            (b'+', ..) => (P::Plus, 1),
            (b'-', b'-', ..) => (P::MinusMinus, 2),
            (b'-', b'=', ..) => (P::MinusAssign, 2),
            (b'-', ..) => (P::Minus, 1),
            (b'*', b'*', b'=', _) => (P::StarStarAssign, 3),
            (b'*', b'*', ..) => (P::StarStar, 2),
            (b'*', b'=', ..) => (P::StarAssign, 2),
            (b'*', ..) => (P::Star, 1),
            (b'/', b'=', ..) => (P::SlashAssign, 2),
            (b'/', ..) => (P::Slash, 1),
            (b'%', b'=', ..) => (P::PercentAssign, 2),
            (b'%', ..) => (P::Percent, 1),
            (b'&', b'&', b'=', _) => (P::AmpAmpAssign, 3),
            (b'&', b'&', ..) => (P::AmpAmp, 2),
            (b'&', b'=', ..) => (P::AmpAssign, 2),
            (b'&', ..) => (P::Amp, 1),
            (b'|', b'|', b'=', _) => (P::PipePipeAssign, 3),
            (b'|', b'|', ..) => (P::PipePipe, 2),
            (b'|', b'=', ..) => (P::PipeAssign, 2),
            (b'|', ..) => (P::Pipe, 1),
            (b'^', b'=', ..) => (P::CaretAssign, 2),
            (b'^', ..) => (P::Caret, 1),
            (b'~', ..) => (P::Tilde, 1),
            (b'?', b'?', b'=', _) => (P::QQAssign, 3),
            (b'?', b'?', ..) => (P::QQ, 2),
            (b'?', b'.', x, _) if !x.is_ascii_digit() => (P::QDot, 2),
            (b'?', ..) => (P::Question, 1),
            (b':', ..) => (P::Colon, 1),
            _ => return self.err("Invalid or unexpected token"),
        };
        self.pos += n;
        Ok(Tok::P(p))
    }
}
