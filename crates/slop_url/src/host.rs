//! Host parsing and serialisation (<https://url.spec.whatwg.org/#host-parsing>):
//! domains (via IDNA), IPv4 addresses with the legacy number forms
//! (`0x7f.1`, `017700000001`, `2130706433`), IPv6 addresses with compression,
//! and opaque hosts for non-special schemes.

use crate::{idna, percent_decode, percent_encode, EncodeSet, ParseError};

const FORBIDDEN_HOST: &[char] =
    &['\0', '\t', '\n', '\r', ' ', '#', '/', ':', '<', '>', '?', '@', '[', '\\', ']', '^', '|'];

fn is_forbidden_domain(c: char) -> bool {
    FORBIDDEN_HOST.contains(&c) || c <= '\u{1f}' || c == '%' || c == '\u{7f}'
}

/// The host parser. `is_opaque` is true for non-special schemes.
pub(crate) fn parse(input: &str, is_opaque: bool) -> Result<String, ParseError> {
    if let Some(inner) = input.strip_prefix('[') {
        let inner = inner.strip_suffix(']').ok_or(ParseError::InvalidHost)?;
        let addr = parse_ipv6(inner).ok_or(ParseError::InvalidHost)?;
        return Ok(format!("[{}]", serialize_ipv6(&addr)));
    }
    if is_opaque {
        if input.chars().any(|c| FORBIDDEN_HOST.contains(&c)) {
            return Err(ParseError::InvalidHost);
        }
        return Ok(percent_encode(input, EncodeSet::C0));
    }
    let domain = String::from_utf8_lossy(&percent_decode(input)).into_owned();
    let ascii = idna::domain_to_ascii(&domain).ok_or(ParseError::InvalidHost)?;
    if ascii.chars().any(is_forbidden_domain) {
        return Err(ParseError::InvalidHost);
    }
    if ends_in_a_number(&ascii) {
        let v4 = parse_ipv4(&ascii).ok_or(ParseError::InvalidHost)?;
        return Ok(serialize_ipv4(v4));
    }
    Ok(ascii)
}

fn ends_in_a_number(s: &str) -> bool {
    let mut parts: Vec<&str> = s.split('.').collect();
    if parts.last() == Some(&"") {
        if parts.len() == 1 {
            return false;
        }
        parts.pop();
    }
    let last = parts.last().copied().unwrap_or("");
    if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    parse_ipv4_number(last).is_some()
}

/// Parses one dotted part: decimal, `0x` hex or `0` octal. Values saturate at
/// `u64::MAX`, which is always out of range for the caller.
fn parse_ipv4_number(mut s: &str) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut radix = 10;
    if s.len() >= 2 && (s.starts_with("0x") || s.starts_with("0X")) {
        radix = 16;
        s = &s[2..];
    } else if s.len() >= 2 && s.starts_with('0') {
        radix = 8;
        s = &s[1..];
    }
    if s.is_empty() {
        return Some(0);
    }
    let mut v: u64 = 0;
    for c in s.chars() {
        let d = c.to_digit(radix)? as u64;
        v = v.saturating_mul(radix as u64).saturating_add(d);
    }
    Some(v)
}

fn parse_ipv4(s: &str) -> Option<u32> {
    let mut parts: Vec<&str> = s.split('.').collect();
    if parts.last() == Some(&"") && parts.len() > 1 {
        parts.pop();
    }
    if parts.len() > 4 {
        return None;
    }
    let numbers: Vec<u64> = parts.iter().map(|p| parse_ipv4_number(p)).collect::<Option<_>>()?;
    let (last, init) = numbers.split_last()?;
    if init.iter().any(|&n| n > 255) {
        return None;
    }
    if *last >= 256u64.pow(5 - numbers.len() as u32) {
        return None;
    }
    let mut v = *last;
    for (i, &n) in init.iter().enumerate() {
        v += n << (8 * (3 - i));
    }
    Some(v as u32)
}

fn serialize_ipv4(v: u32) -> String {
    let b = v.to_be_bytes();
    format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
}

/// The IPv6 parser from the URL Standard, including embedded IPv4 (`::1.2.3.4`).
fn parse_ipv6(input: &str) -> Option<[u16; 8]> {
    let s: Vec<char> = input.chars().collect();
    let at = |i: usize| s.get(i).copied();
    let mut addr = [0u16; 8];
    let mut piece = 0usize;
    let mut compress: Option<usize> = None;
    let mut p = 0usize;
    if at(p) == Some(':') {
        if at(p + 1) != Some(':') {
            return None;
        }
        p += 2;
        piece += 1;
        compress = Some(piece);
    }
    while at(p).is_some() {
        if piece == 8 {
            return None;
        }
        if at(p) == Some(':') {
            if compress.is_some() {
                return None;
            }
            p += 1;
            piece += 1;
            compress = Some(piece);
            continue;
        }
        let mut value: u32 = 0;
        let mut length = 0;
        while length < 4 {
            match at(p).and_then(|c| c.to_digit(16)) {
                Some(d) => {
                    value = value * 16 + d;
                    p += 1;
                    length += 1;
                }
                None => break,
            }
        }
        if at(p) == Some('.') {
            if length == 0 {
                return None;
            }
            p -= length;
            if piece > 6 {
                return None;
            }
            let mut numbers_seen = 0;
            while at(p).is_some() {
                let mut v4: Option<u32> = None;
                if numbers_seen > 0 {
                    if at(p) == Some('.') && numbers_seen < 4 {
                        p += 1;
                    } else {
                        return None;
                    }
                }
                at(p).filter(char::is_ascii_digit)?;
                while let Some(d) = at(p).and_then(|c| c.to_digit(10)) {
                    v4 = match v4 {
                        None => Some(d),
                        Some(0) => return None,
                        Some(n) => Some(n * 10 + d),
                    };
                    if v4 > Some(255) {
                        return None;
                    }
                    p += 1;
                }
                addr[piece] = addr[piece].wrapping_mul(0x100).wrapping_add(v4? as u16);
                numbers_seen += 1;
                if numbers_seen == 2 || numbers_seen == 4 {
                    piece += 1;
                }
            }
            if numbers_seen != 4 {
                return None;
            }
            break;
        } else if at(p) == Some(':') {
            p += 1;
            at(p)?;
        } else if at(p).is_some() {
            return None;
        }
        addr[piece] = value as u16;
        piece += 1;
    }
    match compress {
        Some(c) => {
            let mut swaps = piece - c;
            piece = 7;
            while piece != 0 && swaps > 0 {
                addr.swap(piece, c + swaps - 1);
                piece -= 1;
                swaps -= 1;
            }
        }
        None if piece != 8 => return None,
        None => {}
    }
    Some(addr)
}

fn serialize_ipv6(addr: &[u16; 8]) -> String {
    // The first longest run of two or more zero pieces is compressed.
    let mut compress = None;
    let (mut best, mut i) = (1, 0);
    while i < 8 {
        if addr[i] == 0 {
            let start = i;
            while i < 8 && addr[i] == 0 {
                i += 1;
            }
            if i - start > best {
                best = i - start;
                compress = Some(start);
            }
        } else {
            i += 1;
        }
    }
    let mut out = String::new();
    let mut ignore0 = false;
    for (i, &piece) in addr.iter().enumerate() {
        if ignore0 && piece == 0 {
            continue;
        }
        ignore0 = false;
        if compress == Some(i) {
            out.push_str(if i == 0 { "::" } else { ":" });
            ignore0 = true;
            continue;
        }
        out.push_str(&format!("{piece:x}"));
        if i != 7 {
            out.push(':');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_forms() {
        assert_eq!(parse_ipv4("0x7f.1"), Some(0x7f00_0001));
        assert_eq!(parse_ipv4("017700000001"), Some(0x7f00_0001));
        assert_eq!(parse_ipv4("4294967295"), Some(u32::MAX));
        assert_eq!(parse_ipv4("4294967296"), None);
        assert_eq!(parse_ipv4("1.256"), Some(0x0100_0100));
        assert_eq!(parse_ipv4("1.2.3.256"), None);
        assert!(ends_in_a_number("foo.0x1"));
        assert!(!ends_in_a_number("foo.0xg"));
        assert!(ends_in_a_number("a.1."));
    }

    #[test]
    fn ipv6_round_trips() {
        let s = |i: &str| parse_ipv6(i).map(|a| serialize_ipv6(&a));
        assert_eq!(s("::"), Some("::".into()));
        assert_eq!(s("1:0:0:0:0:0:0:0"), Some("1::".into()));
        assert_eq!(s("1:0:1:0:0:1:0:0"), Some("1:0:1::1:0:0".into()));
        assert_eq!(s("0:0:1:0:0:0:1:0"), Some("0:0:1::1:0".into()));
        assert_eq!(s("::ffff:1.2.3.4"), Some("::ffff:102:304".into()));
        assert_eq!(s("::1.2.3"), None);
        assert_eq!(s("::01.2.3.4"), None);
        assert_eq!(s("1:2:3:4:5:6:7"), None);
        assert_eq!(s(":1"), None);
    }
}
