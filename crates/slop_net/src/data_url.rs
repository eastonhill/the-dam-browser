//! `data:` URLs (RFC 2397), processed per the WHATWG Fetch Standard §6 and
//! WHATWG MIME Sniffing Standard §4.4–§4.5.

use crate::NetError;
use slop_url::Url;

/// The serialized MIME type and decoded bytes of a `data:` URL (Fetch §6).
pub(crate) fn decode(url: &Url) -> Result<(String, Vec<u8>), NetError> {
    // Steps 1–3: Serialize URL with exclude-fragment = true, strip leading "data:".
    let serialized = url.without_fragment().to_string();
    let input = serialized
        .strip_prefix("data:")
        .or_else(|| {
            if serialized.len() >= 5 && serialized[..5].eq_ignore_ascii_case("data:") {
                Some(&serialized[5..])
            } else {
                None
            }
        })
        .ok_or_else(|| NetError::Protocol("not a data: URL".into()))?;

    // Steps 4–5: Collect up to the first ','.
    let (raw_mime, encoded_body) =
        input.split_once(',').ok_or_else(|| NetError::Protocol("data: URL without a comma".into()))?;

    // Step 6: Strip leading and trailing ASCII whitespace (\t, \n, \x0c, \r, ' ').
    let mut mime_type = raw_mime.trim_matches(|c: char| c.is_ascii_whitespace());

    // Steps 7–9: Percent-decode the remainder.
    let mut body = slop_url::percent_decode(encoded_body);

    // Step 10: Optional ";<spaces>base64" (ASCII case-insensitive) suffix.
    if let Some(rest) = strip_suffix_ignore_case(mime_type, "base64") {
        let rest = rest.trim_end_matches(' ');
        if let Some(rest) = rest.strip_suffix(';') {
            mime_type = rest;
            body = base64_decode(&body).ok_or_else(|| NetError::Protocol("invalid base64 in data: URL".into()))?;
        }
    }

    // Step 11: If mimeType starts with ';', prepend "text/plain".
    let owned;
    let to_parse = if mime_type.starts_with(';') {
        owned = format!("text/plain{mime_type}");
        owned.as_str()
    } else {
        mime_type
    };

    // Steps 12–14: Parse and serialize MIME type, falling back to text/plain;charset=US-ASCII.
    let media_type = match parse_mime_type(to_parse) {
        Some(record) => serialize_mime_type(&record),
        None => "text/plain;charset=US-ASCII".to_string(),
    };
    Ok((media_type, body))
}

fn strip_suffix_ignore_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(suffix.len())?;
    let (head, tail) = (s.get(..split)?, s.get(split..)?);
    tail.eq_ignore_ascii_case(suffix).then_some(head)
}

/// WHATWG Fetch / Infra HTTP whitespace: LF, CR, HTAB, SP.
fn is_http_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' ')
}

/// WHATWG MIME Sniffing §4.1 HTTP token code point.
fn is_http_token_code_point(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '!' | '#' | '$' | '%' | '&' | '\'' | '*' | '+' | '-' | '.' | '^' | '_' | '`' | '|' | '~'
        )
}

/// WHATWG MIME Sniffing §4.1 HTTP quoted-string token code point:
/// U+0009 TAB, U+0020 SPACE to U+007E '~', and U+0080 to U+00FF.
fn is_http_quoted_string_token_code_point(c: char) -> bool {
    let cp = c as u32;
    cp == 0x09 || (0x20..=0x7E).contains(&cp) || (0x80..=0xFF).contains(&cp)
}

struct MimeType {
    essence_type: String,
    subtype: String,
    parameters: Vec<(String, String)>,
}

/// WHATWG MIME Sniffing Standard §4.4: Parse a MIME type.
fn parse_mime_type(input: &str) -> Option<MimeType> {
    let input = input.trim_matches(is_http_whitespace);
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut pos = 0;

    // Steps 3–6: type before '/'.
    let type_start = pos;
    while pos < len && chars[pos] != '/' {
        pos += 1;
    }
    if pos == type_start || pos >= len {
        return None;
    }
    let raw_type = &chars[type_start..pos];
    if !raw_type.iter().copied().all(is_http_token_code_point) {
        return None;
    }
    pos += 1; // skip '/'

    // Steps 7–9: subtype before ';'.
    let sub_start = pos;
    while pos < len && chars[pos] != ';' {
        pos += 1;
    }
    let mut sub_end = pos;
    while sub_end > sub_start && is_http_whitespace(chars[sub_end - 1]) {
        sub_end -= 1;
    }
    let raw_subtype = &chars[sub_start..sub_end];
    if raw_subtype.is_empty() || !raw_subtype.iter().copied().all(is_http_token_code_point) {
        return None;
    }

    let essence_type: String = raw_type.iter().map(|c| c.to_ascii_lowercase()).collect();
    let subtype: String = raw_subtype.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut parameters: Vec<(String, String)> = Vec::new();

    // Step 11: parameters.
    while pos < len {
        // Advance past ';'.
        pos += 1;
        // Skip HTTP whitespace.
        while pos < len && is_http_whitespace(chars[pos]) {
            pos += 1;
        }
        // Collect parameterName up to ';' or '='.
        let name_start = pos;
        while pos < len && chars[pos] != ';' && chars[pos] != '=' {
            pos += 1;
        }
        let param_name: String = chars[name_start..pos].iter().map(|c| c.to_ascii_lowercase()).collect();
        if pos < len {
            if chars[pos] == ';' {
                continue;
            }
            pos += 1; // skip '='
        }
        if pos >= len {
            break;
        }
        let param_value = if chars[pos] == '"' {
            // Collect an HTTP quoted string (extract-value = true).
            pos += 1; // skip opening '"'
            let mut val = String::new();
            while pos < len {
                let c = chars[pos];
                if c == '"' {
                    pos += 1;
                    break;
                } else if c == '\\' {
                    pos += 1;
                    if pos >= len {
                        val.push('\\');
                        break;
                    }
                    val.push(chars[pos]);
                    pos += 1;
                } else {
                    val.push(c);
                    pos += 1;
                }
            }
            // Collect and discard up to next ';'.
            while pos < len && chars[pos] != ';' {
                pos += 1;
            }
            val
        } else {
            let val_start = pos;
            while pos < len && chars[pos] != ';' {
                pos += 1;
            }
            let mut val_end = pos;
            while val_end > val_start && is_http_whitespace(chars[val_end - 1]) {
                val_end -= 1;
            }
            if val_end == val_start {
                continue;
            }
            chars[val_start..val_end].iter().collect()
        };

        if !param_name.is_empty()
            && param_name.chars().all(is_http_token_code_point)
            && param_value.chars().all(is_http_quoted_string_token_code_point)
            && !parameters.iter().any(|(n, _)| n == &param_name)
        {
            parameters.push((param_name, param_value));
        }
    }

    Some(MimeType { essence_type, subtype, parameters })
}

/// WHATWG MIME Sniffing Standard §4.5: Serialize a MIME type.
fn serialize_mime_type(mime: &MimeType) -> String {
    let mut out = format!("{}/{}", mime.essence_type, mime.subtype);
    for (name, value) in &mime.parameters {
        out.push(';');
        out.push_str(name);
        out.push('=');
        if value.is_empty() || !value.chars().all(is_http_token_code_point) {
            out.push('"');
            for c in value.chars() {
                if c == '"' || c == '\\' {
                    out.push('\\');
                }
                out.push(c);
            }
            out.push('"');
        } else {
            out.push_str(value);
        }
    }
    out
}

/// "Forgiving base64" from the Infra Standard: ASCII whitespace is skipped
/// and padding is optional. `None` for anything else that is off.
pub(crate) fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut symbols: Vec<u8> =
        input.iter().copied().filter(|b| !matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' ')).collect();
    if symbols.len() % 4 == 0 {
        for _ in 0..2 {
            if symbols.last() == Some(&b'=') {
                symbols.pop();
            }
        }
    }
    if symbols.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(symbols.len() / 4 * 3 + 2);
    let mut buffer = 0u32;
    let mut bits = 0;
    for symbol in symbols {
        let value = match symbol {
            b'A'..=b'Z' => symbol - b'A',
            b'a'..=b'z' => symbol - b'a' + 26,
            b'0'..=b'9' => symbol - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(url: &str) -> (String, Vec<u8>) {
        decode(&Url::parse(url).unwrap()).unwrap()
    }

    #[test]
    fn base64() {
        assert_eq!(base64_decode(b"").unwrap(), b"");
        assert_eq!(base64_decode(b"Zg==").unwrap(), b"f");
        assert_eq!(base64_decode(b"Zm8=").unwrap(), b"fo");
        assert_eq!(base64_decode(b"Zm9v").unwrap(), b"foo");
        assert_eq!(base64_decode(b"Zm9vYg").unwrap(), b"foob");
        assert_eq!(base64_decode(b"Zm9v\r\n YmFy").unwrap(), b"foobar");
        assert_eq!(base64_decode(b"+/+/").unwrap(), [0xfb, 0xff, 0xbf]);
        assert!(base64_decode(b"Z").is_none());
        assert!(base64_decode(b"Zm9v=").is_none());
        assert!(base64_decode(b"Zm9v-_").is_none());
        assert!(base64_decode(b"Z=g=").is_none());
    }

    #[test]
    fn plain_and_percent_encoded() {
        assert_eq!(data("data:,Hello%2C%20World!"), ("text/plain;charset=US-ASCII".into(), b"Hello, World!".to_vec()));
        assert_eq!(data("data:text/html,%3Ch1%3EHi%3C%2Fh1%3E"), ("text/html".into(), b"<h1>Hi</h1>".to_vec()));
        assert_eq!(data("data:;charset=utf-8,%C3%A5"), ("text/plain;charset=utf-8".into(), "å".as_bytes().to_vec()));
        assert_eq!(data("data:text/css,a?b#frag").1, b"a?b");
    }

    #[test]
    fn base64_payload() {
        assert_eq!(data("data:text/plain;base64,SGVsbG8sIFdvcmxkIQ=="), ("text/plain".into(), b"Hello, World!".to_vec()));
        assert_eq!(data("data:image/png;BASE64,iVBORw0KGgo").0, "image/png");
        assert_eq!(data("data:image/png;BASE64,iVBORw0KGgo").1, b"\x89PNG\r\n\x1a\n");
        assert_eq!(data("data:;base64,SGk").0, "text/plain;charset=US-ASCII");
        // "base64" must be a parameter of its own to count.
        assert_eq!(data("data:text/plain;charset=x-base64,SGk").1, b"SGk");
    }

    #[test]
    fn broken() {
        assert!(decode(&Url::parse("data:text/plain").unwrap()).is_err());
        assert!(decode(&Url::parse("data:;base64,@@@").unwrap()).is_err());
        assert_eq!(data("data:nonsense,x").0, "text/plain;charset=US-ASCII");
    }

    #[test]
    fn whatwg_mime_parsing_and_serialization() {
        // Essence and parameter name lowercasing; parameter value preserves case.
        assert_eq!(data("data:IMAGE/gif;CHARSET=UTF-8,X"), ("image/gif;charset=UTF-8".into(), b"X".to_vec()));
        // Trailing space after subtype and before ;base64.
        assert_eq!(data("data:text/plain ,X"), ("text/plain".into(), b"X".to_vec()));
        assert_eq!(data("data:  ;charset=x   ;  base64,WA"), ("text/plain;charset=x".into(), b"X".to_vec()));
        assert_eq!(data("data:; base64,WA"), ("text/plain;charset=US-ASCII".into(), b"X".to_vec()));
        assert_eq!(data("data:;base64 ,WA"), ("text/plain;charset=US-ASCII".into(), b"X".to_vec()));
        // Double ;base64 strips only the last one; the first becomes an ignored param.
        assert_eq!(data("data:;base64;base64,WA"), ("text/plain".into(), b"X".to_vec()));
        assert_eq!(data("data:x/x;base64;charset=x;base64,WA"), ("x/x;charset=x".into(), b"X".to_vec()));
        assert_eq!(data("data:x/x;base64;base64x,WA"), ("x/x".into(), b"WA".to_vec()));
        // Comma splits before MIME parsing, so unclosed quote yields empty quoted value.
        assert_eq!(data("data:text/plain;a=\",\",X"), ("text/plain;a=\"\"".into(), b"\",X".to_vec()));
        // Parameter quoting / unquoting / whitespace / duplicates.
        assert_eq!(data("data:;charset= x,X"), ("text/plain;charset=\" x\"".into(), b"X".to_vec()));
        assert_eq!(data("data:;charset =x,X"), ("text/plain".into(), b"X".to_vec()));
        assert_eq!(data("data:;charset=,X"), ("text/plain".into(), b"X".to_vec()));
        assert_eq!(data("data:;charset,X"), ("text/plain".into(), b"X".to_vec()));
        assert_eq!(data("data:;charset=\"x\",X"), ("text/plain;charset=x".into(), b"X".to_vec()));
        assert_eq!(data("data:;CHARSET=\"X\",X"), ("text/plain;charset=X".into(), b"X".to_vec()));
        assert_eq!(data("data:text/plain;a=1;A=2,X"), ("text/plain;a=1".into(), b"X".to_vec()));
        // Authority-like data URL falls back to text/plain;charset=US-ASCII.
        assert_eq!(data("data://test/,X"), ("text/plain;charset=US-ASCII".into(), b"X".to_vec()));
    }
}
