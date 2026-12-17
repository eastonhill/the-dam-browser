//! Bytes to text and back, after the WHATWG Encoding Standard, plus the HTML
//! Standard's way of picking a document's encoding: byte order mark, then the
//! `charset` of `Content-Type`, then a prescan for `<meta charset>` /
//! `<meta http-equiv=content-type>`, then a guess.
//!
//! Every encoding the standard names is recognised by its labels, and has
//! its decoder and encoder: UTF-8, UTF-16LE/BE (decoders only), the
//! single-byte encodings (windows-125x, ISO-8859-x, KOI8, IBM866, Mac),
//! Shift_JIS, EUC-JP, ISO-2022-JP, EUC-KR, GBK, gb18030, Big5,
//! `replacement` (decoder only) and `x-user-defined`. The tables in this
//! directory come from `tools/gen_encoding_tables.py`; the codecs are in
//! `codec.rs`.

mod codec;
mod tables;

pub use codec::{Decoder, Encoded};

use std::borrow::Cow;

/// A character encoding from the WHATWG Encoding Standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    /// One of the single-byte encodings, as an index into `SINGLE_BYTE`.
    SingleByte(u8),
    ShiftJis,
    EucJp,
    Iso2022Jp,
    EucKr,
    Gbk,
    Gb18030,
    Big5,
    /// Encodings that are unsafe to decode (ISO-2022-KR, HZ, ...): any input
    /// becomes a single U+FFFD.
    Replacement,
    XUserDefined,
}

struct SingleByte {
    name: &'static str,
    table: &'static [u16; 128],
    labels: &'static [&'static str],
}

static SINGLE_BYTE: [SingleByte; 28] = [
    SingleByte { name: "IBM866", table: &tables::IBM866, labels: &["866", "cp866", "csibm866", "ibm866"] },
    SingleByte {
        name: "ISO-8859-2",
        table: &tables::ISO_8859_2,
        labels: &["csisolatin2", "iso-8859-2", "iso-ir-101", "iso8859-2", "iso88592", "iso_8859-2", "iso_8859-2:1987", "l2", "latin2"],
    },
    SingleByte {
        name: "ISO-8859-3",
        table: &tables::ISO_8859_3,
        labels: &["csisolatin3", "iso-8859-3", "iso-ir-109", "iso8859-3", "iso88593", "iso_8859-3", "iso_8859-3:1988", "l3", "latin3"],
    },
    SingleByte {
        name: "ISO-8859-4",
        table: &tables::ISO_8859_4,
        labels: &["csisolatin4", "iso-8859-4", "iso-ir-110", "iso8859-4", "iso88594", "iso_8859-4", "iso_8859-4:1988", "l4", "latin4"],
    },
    SingleByte {
        name: "ISO-8859-5",
        table: &tables::ISO_8859_5,
        labels: &["csisolatincyrillic", "cyrillic", "iso-8859-5", "iso-ir-144", "iso8859-5", "iso88595", "iso_8859-5", "iso_8859-5:1988"],
    },
    SingleByte {
        name: "ISO-8859-6",
        table: &tables::ISO_8859_6,
        labels: &[
            "arabic", "asmo-708", "csiso88596e", "csiso88596i", "csisolatinarabic", "ecma-114", "iso-8859-6", "iso-8859-6-e",
            "iso-8859-6-i", "iso-ir-127", "iso8859-6", "iso88596", "iso_8859-6", "iso_8859-6:1987",
        ],
    },
    SingleByte {
        name: "ISO-8859-7",
        table: &tables::ISO_8859_7,
        labels: &[
            "csisolatingreek", "ecma-118", "elot_928", "greek", "greek8", "iso-8859-7", "iso-ir-126", "iso8859-7", "iso88597",
            "iso_8859-7", "iso_8859-7:1987", "sun_eu_greek",
        ],
    },
    SingleByte {
        name: "ISO-8859-8",
        table: &tables::ISO_8859_8,
        labels: &[
            "csiso88598e", "csisolatinhebrew", "hebrew", "iso-8859-8", "iso-8859-8-e", "iso-ir-138", "iso8859-8", "iso88598",
            "iso_8859-8", "iso_8859-8:1988", "visual",
        ],
    },
    SingleByte { name: "ISO-8859-8-I", table: &tables::ISO_8859_8, labels: &["csiso88598i", "iso-8859-8-i", "logical"] },
    SingleByte {
        name: "ISO-8859-10",
        table: &tables::ISO_8859_10,
        labels: &["csisolatin6", "iso-8859-10", "iso-ir-157", "iso8859-10", "iso885910", "l6", "latin6"],
    },
    SingleByte { name: "ISO-8859-13", table: &tables::ISO_8859_13, labels: &["iso-8859-13", "iso8859-13", "iso885913"] },
    SingleByte { name: "ISO-8859-14", table: &tables::ISO_8859_14, labels: &["iso-8859-14", "iso8859-14", "iso885914"] },
    SingleByte {
        name: "ISO-8859-15",
        table: &tables::ISO_8859_15,
        labels: &["csisolatin9", "iso-8859-15", "iso8859-15", "iso885915", "iso_8859-15", "l9"],
    },
    SingleByte { name: "ISO-8859-16", table: &tables::ISO_8859_16, labels: &["iso-8859-16"] },
    SingleByte { name: "KOI8-R", table: &tables::KOI8_R, labels: &["cskoi8r", "koi", "koi8", "koi8-r", "koi8_r"] },
    SingleByte { name: "KOI8-U", table: &tables::KOI8_U, labels: &["koi8-ru", "koi8-u"] },
    SingleByte { name: "macintosh", table: &tables::MACINTOSH, labels: &["csmacintosh", "mac", "macintosh", "x-mac-roman"] },
    SingleByte {
        name: "windows-874",
        table: &tables::WINDOWS_874,
        labels: &["dos-874", "iso-8859-11", "iso8859-11", "iso885911", "tis-620", "windows-874"],
    },
    SingleByte { name: "windows-1250", table: &tables::WINDOWS_1250, labels: &["cp1250", "windows-1250", "x-cp1250"] },
    SingleByte { name: "windows-1251", table: &tables::WINDOWS_1251, labels: &["cp1251", "windows-1251", "x-cp1251"] },
    SingleByte {
        name: "windows-1252",
        table: &tables::WINDOWS_1252,
        labels: &[
            "ansi_x3.4-1968", "ascii", "cp1252", "cp819", "csisolatin1", "ibm819", "iso-8859-1", "iso-ir-100", "iso8859-1",
            "iso88591", "iso_8859-1", "iso_8859-1:1987", "l1", "latin1", "us-ascii", "windows-1252", "x-cp1252",
        ],
    },
    SingleByte { name: "windows-1253", table: &tables::WINDOWS_1253, labels: &["cp1253", "windows-1253", "x-cp1253"] },
    SingleByte {
        name: "windows-1254",
        table: &tables::WINDOWS_1254,
        labels: &[
            "cp1254", "csisolatin5", "iso-8859-9", "iso-ir-148", "iso8859-9", "iso88599", "iso_8859-9", "iso_8859-9:1989", "l5",
            "latin5", "windows-1254", "x-cp1254",
        ],
    },
    SingleByte { name: "windows-1255", table: &tables::WINDOWS_1255, labels: &["cp1255", "windows-1255", "x-cp1255"] },
    SingleByte { name: "windows-1256", table: &tables::WINDOWS_1256, labels: &["cp1256", "windows-1256", "x-cp1256"] },
    SingleByte { name: "windows-1257", table: &tables::WINDOWS_1257, labels: &["cp1257", "windows-1257", "x-cp1257"] },
    SingleByte { name: "windows-1258", table: &tables::WINDOWS_1258, labels: &["cp1258", "windows-1258", "x-cp1258"] },
    SingleByte { name: "x-mac-cyrillic", table: &tables::X_MAC_CYRILLIC, labels: &["x-mac-cyrillic", "x-mac-ukrainian"] },
];

/// Labels of the encodings that are not single-byte.
static OTHER_LABELS: &[(Encoding, &[&str])] = &[
    (Encoding::Utf8, &["unicode-1-1-utf-8", "unicode11utf8", "unicode20utf8", "utf-8", "utf8", "x-unicode20utf8"]),
    (Encoding::Gbk, &["chinese", "csgb2312", "csiso58gb231280", "gb2312", "gb_2312", "gb_2312-80", "gbk", "iso-ir-58", "x-gbk"]),
    (Encoding::Gb18030, &["gb18030"]),
    (Encoding::Big5, &["big5", "big5-hkscs", "cn-big5", "csbig5", "x-x-big5"]),
    (Encoding::EucJp, &["cseucpkdfmtjapanese", "euc-jp", "x-euc-jp"]),
    (Encoding::Iso2022Jp, &["csiso2022jp", "iso-2022-jp"]),
    (Encoding::ShiftJis, &["csshiftjis", "ms932", "ms_kanji", "shift-jis", "shift_jis", "sjis", "windows-31j", "x-sjis"]),
    (
        Encoding::EucKr,
        &["cseuckr", "csksc56011987", "euc-kr", "iso-ir-149", "korean", "ks_c_5601-1987", "ks_c_5601-1989", "ksc5601", "ksc_5601", "windows-949"],
    ),
    (Encoding::Replacement, &["csiso2022kr", "hz-gb-2312", "iso-2022-cn", "iso-2022-cn-ext", "iso-2022-kr", "replacement"]),
    (Encoding::Utf16Be, &["unicodefffe", "utf-16be"]),
    (Encoding::Utf16Le, &["csunicode", "iso-10646-ucs-2", "ucs-2", "unicode", "unicodefeff", "utf-16", "utf-16le"]),
    (Encoding::XUserDefined, &["x-user-defined"]),
];

const WINDOWS_1252: Encoding = Encoding::SingleByte(20);

impl Encoding {
    pub const WINDOWS_1252: Encoding = WINDOWS_1252;

    /// The encoding a label names ("get an encoding"): ASCII whitespace
    /// around it is ignored and case does not matter.
    pub fn for_label(label: &str) -> Option<Encoding> {
        let label = label.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')).to_ascii_lowercase();
        if let Some(i) = SINGLE_BYTE.iter().position(|s| s.labels.contains(&label.as_str())) {
            return Some(Encoding::SingleByte(i as u8));
        }
        OTHER_LABELS.iter().find(|(_, labels)| labels.contains(&label.as_str())).map(|(e, _)| *e)
    }

    /// The canonical name, e.g. `"UTF-8"`, `"windows-1252"`, `"Shift_JIS"`.
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16LE",
            Encoding::Utf16Be => "UTF-16BE",
            Encoding::SingleByte(i) => SINGLE_BYTE[i as usize].name,
            Encoding::ShiftJis => "Shift_JIS",
            Encoding::EucJp => "EUC-JP",
            Encoding::Iso2022Jp => "ISO-2022-JP",
            Encoding::EucKr => "EUC-KR",
            Encoding::Gbk => "GBK",
            Encoding::Gb18030 => "gb18030",
            Encoding::Big5 => "Big5",
            Encoding::Replacement => "replacement",
            Encoding::XUserDefined => "x-user-defined",
        }
    }

    /// Decode `bytes` ("decode"): a byte order mark, if there is one, wins
    /// over `self` and is removed.
    pub fn decode(self, bytes: &[u8]) -> String {
        match sniff_bom(bytes) {
            Some((encoding, len)) => encoding.decode_without_bom(&bytes[len..]),
            None => self.decode_without_bom(bytes),
        }
    }

    /// Decode `bytes` in exactly this encoding. Malformed input becomes U+FFFD.
    pub fn decode_without_bom(self, bytes: &[u8]) -> String {
        match self {
            Encoding::Utf8 => match String::from_utf8_lossy(bytes) {
                Cow::Borrowed(s) => s.to_string(),
                Cow::Owned(s) => s,
            },
            Encoding::Utf16Le => utf16(bytes, u16::from_le_bytes),
            Encoding::Utf16Be => utf16(bytes, u16::from_be_bytes),
            _ => {
                let mut out = String::with_capacity(bytes.len());
                let _ = Decoder::new(self).decode(bytes, true, false, &mut out);
                out
            }
        }
    }

    /// Decode `bytes` in exactly this encoding, returning `Err(())` if any
    /// byte sequence is malformed (for `TextDecoder(..., { fatal: true })`).
    pub fn decode_checked(self, bytes: &[u8]) -> Result<String, ()> {
        match self {
            Encoding::Utf8 => std::str::from_utf8(bytes).map(str::to_string).map_err(|_| ()),
            Encoding::Utf16Le => utf16_checked(bytes, u16::from_le_bytes),
            Encoding::Utf16Be => utf16_checked(bytes, u16::from_be_bytes),
            _ => {
                let mut out = String::with_capacity(bytes.len());
                Decoder::new(self).decode(bytes, true, true, &mut out)?;
                Ok(out)
            }
        }
    }

    /// "Get an output encoding": what forms and URLs encode text in when
    /// this is the document's encoding. replacement and UTF-16 give UTF-8.
    pub fn output_encoding(self) -> Encoding {
        match self {
            Encoding::Replacement | Encoding::Utf16Be | Encoding::Utf16Le => Encoding::Utf8,
            e => e,
        }
    }

    /// Run this encoding's encoder (of its [`Encoding::output_encoding`])
    /// over `input`: `sink` gets the bytes, and each code point the encoding
    /// cannot represent.
    pub fn encode_with(self, input: &str, sink: &mut dyn FnMut(Encoded)) {
        codec::encode_with(self.output_encoding(), input, sink)
    }

    /// "Encode" with the `html` error mode, as forms do: a code point the
    /// encoding lacks becomes a decimal character reference, `&#8364;`.
    pub fn encode(self, input: &str) -> Vec<u8> {
        if self.output_encoding() == Encoding::Utf8 {
            return input.as_bytes().to_vec();
        }
        let mut out = Vec::with_capacity(input.len());
        self.encode_with(input, &mut |e| match e {
            Encoded::Bytes(b) => out.extend_from_slice(b),
            Encoded::Unmappable(c) => out.extend_from_slice(format!("&#{};", c as u32).as_bytes()),
        });
        out
    }

    /// Is this an ASCII-compatible encoding (the ones `<meta charset>` can
    /// declare)? Everything except UTF-16, ISO-2022-JP and replacement.
    pub fn is_ascii_compatible(self) -> bool {
        !matches!(self, Encoding::Utf16Le | Encoding::Utf16Be | Encoding::Iso2022Jp | Encoding::Replacement)
    }
}

/// A UTF-8 or UTF-16 byte order mark at the start of `bytes`, and its length.
pub fn sniff_bom(bytes: &[u8]) -> Option<(Encoding, usize)> {
    if bytes.starts_with(b"\xEF\xBB\xBF") {
        Some((Encoding::Utf8, 3))
    } else if bytes.starts_with(b"\xFE\xFF") {
        Some((Encoding::Utf16Be, 2))
    } else if bytes.starts_with(b"\xFF\xFE") {
        Some((Encoding::Utf16Le, 2))
    } else {
        None
    }
}

fn is_http_whitespace(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\r' | b' ')
}

fn is_http_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn is_http_quoted_string_token_char(c: char) -> bool {
    c == '\t' || (c >= ' ' && c != '\x7F' && (c as u32) <= 0xFF)
}

fn trim_http_whitespace(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\r' | ' '))
}

fn trim_end_http_whitespace(s: &str) -> &str {
    s.trim_end_matches(|c: char| matches!(c, '\t' | '\n' | '\r' | ' '))
}

/// Extract the first valid `charset` parameter from a MIME type per WHATWG MIME Sniffing §4.4.
fn parse_mime_charset(content_type: &str) -> Option<String> {
    let s = trim_http_whitespace(content_type);
    let slash = s.find('/')?;
    let raw_type = &s[..slash];
    if raw_type.is_empty() || !raw_type.bytes().all(is_http_token_byte) {
        return None;
    }
    let after_slash = &s[slash + 1..];
    let (raw_subtype_part, rest) = match after_slash.find(';') {
        Some(i) => (&after_slash[..i], &after_slash[i..]),
        None => (after_slash, ""),
    };
    let raw_subtype = trim_end_http_whitespace(raw_subtype_part);
    if raw_subtype.is_empty() || !raw_subtype.bytes().all(is_http_token_byte) {
        return None;
    }

    let bytes = rest.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        pos += 1; // skip ';'
        while pos < bytes.len() && is_http_whitespace(bytes[pos]) {
            pos += 1;
        }
        let name_start = pos;
        while pos < bytes.len() && bytes[pos] != b';' && bytes[pos] != b'=' {
            pos += 1;
        }
        let param_name = &rest[name_start..pos];
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b';' {
            continue;
        }
        pos += 1; // skip '='
        let param_value = if pos < bytes.len() && bytes[pos] == b'"' {
            pos += 1; // skip opening '"'
            let mut val = String::new();
            let mut closed = false;
            let mut chars = rest[pos..].char_indices();
            while let Some((off, ch)) = chars.next() {
                if ch == '"' {
                    pos += off + 1;
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    if let Some((_, esc_ch)) = chars.next() {
                        val.push(esc_ch);
                    } else {
                        val.push('\\');
                        break;
                    }
                } else {
                    val.push(ch);
                }
            }
            if !closed {
                pos = bytes.len();
            }
            while pos < bytes.len() && bytes[pos] != b';' {
                pos += 1;
            }
            val
        } else {
            let val_start = pos;
            while pos < bytes.len() && bytes[pos] != b';' {
                pos += 1;
            }
            let trimmed = trim_end_http_whitespace(&rest[val_start..pos]);
            if trimmed.is_empty() {
                continue;
            }
            trimmed.to_string()
        };
        if param_name.is_empty() || !param_name.bytes().all(is_http_token_byte) {
            continue;
        }
        if !param_value.chars().all(is_http_quoted_string_token_char) {
            continue;
        }
        if param_name.eq_ignore_ascii_case("charset") {
            return Some(param_value);
        }
    }
    None
}

/// The `charset` parameter of a `Content-Type` value, if it names an encoding.
pub fn charset_from_content_type(content_type: &str) -> Option<Encoding> {
    parse_mime_charset(content_type).and_then(|label| Encoding::for_label(&label))
}

/// The encoding of an HTML document ("encoding sniffing algorithm"): a byte
/// order mark, then the transport's `charset`, then `<meta>` in the first
/// 1024 bytes. Without any of those, a body that is valid UTF-8 is taken as
/// UTF-8 (as browsers' detectors do) and anything else as windows-1252.
pub fn sniff_html(bytes: &[u8], content_type: Option<&str>) -> Encoding {
    sniff_html_in(bytes, content_type, None)
}

/// [`sniff_html`] for a document in a frame: when nothing in the document
/// names its encoding, the encoding of its same-origin `parent` document
/// is taken (unless that is UTF-16), before any guess (HTML 13.2.3.2,
/// step 7).
pub fn sniff_html_in(bytes: &[u8], content_type: Option<&str>, parent: Option<Encoding>) -> Encoding {
    if let Some((encoding, _)) = sniff_bom(bytes) {
        return encoding;
    }
    if let Some(encoding) = content_type.and_then(charset_from_content_type) {
        return encoding;
    }
    if let Some(encoding) = prescan(bytes) {
        return encoding;
    }
    if let Some(parent) = parent.filter(|p| !matches!(p, Encoding::Utf16Le | Encoding::Utf16Be)) {
        return parent;
    }
    if std::str::from_utf8(bytes).is_ok() {
        Encoding::Utf8
    } else {
        WINDOWS_1252
    }
}

/// Decode an HTML document: [`sniff_html`] and then decode.
/// A style sheet's encoding (CSS Syntax 3 §3.2): a byte order mark, the
/// `charset` of its Content-Type, an `@charset "…";` at its very start
/// (UTF-16 there means UTF-8), the referring document's (`fallback`), or
/// UTF-8.
pub fn css_encoding(bytes: &[u8], content_type: Option<&str>, fallback: Option<Encoding>) -> Encoding {
    if let Some((enc, _)) = sniff_bom(bytes) {
        return enc;
    }
    if let Some(enc) = content_type.and_then(charset_from_content_type) {
        return enc;
    }
    if let Some(rest) = bytes.strip_prefix(b"@charset \"") {
        if let Some(end) = rest.iter().take(1024).position(|&b| b == b'"') {
            if rest.get(end + 1) == Some(&b';') {
                if let Some(enc) = std::str::from_utf8(&rest[..end]).ok().and_then(Encoding::for_label) {
                    return if matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be) { Encoding::Utf8 } else { enc };
                }
            }
        }
    }
    fallback.unwrap_or(Encoding::Utf8)
}

/// A style sheet as text, decoded by [`css_encoding`].
pub fn decode_css(bytes: &[u8], content_type: Option<&str>, fallback: Option<Encoding>) -> String {
    css_encoding(bytes, content_type, fallback).decode(bytes)
}

pub fn decode_html(bytes: &[u8], content_type: Option<&str>) -> (String, Encoding) {
    decode_html_in(bytes, content_type, None)
}

/// [`decode_html`] for a frame's document, with its parent's encoding.
pub fn decode_html_in(bytes: &[u8], content_type: Option<&str>, parent: Option<Encoding>) -> (String, Encoding) {
    let encoding = sniff_html_in(bytes, content_type, parent);
    let used = sniff_bom(bytes).map_or(encoding, |(e, _)| e);
    (encoding.decode(bytes), used)
}

// ---------------------------------------------------------------------------
// The HTML Standard's "prescan a byte stream to determine its encoding".

/// Look for a `<meta>` that declares the encoding in the first 1024 bytes.
pub fn prescan(bytes: &[u8]) -> Option<Encoding> {
    let input = &bytes[..bytes.len().min(1024)];
    let mut pos = 0;
    while pos < input.len() {
        let rest = &input[pos..];
        if rest.starts_with(b"<!--") {
            // A comment: skip to the "-->" (which may share the leading dashes).
            pos = match find(&input[pos + 2..], b"-->") {
                Some(end) => pos + 2 + end + 3,
                None => return None,
            };
        } else if rest.len() >= 6 && rest[..5].eq_ignore_ascii_case(b"<meta") && is_space_or_slash(rest[5]) {
            pos += 6;
            if let Some(encoding) = meta_tag(input, &mut pos) {
                return Some(encoding);
            }
        } else if rest.len() >= 3 && rest[0] == b'<' && (rest[1].is_ascii_alphabetic() || (rest[1] == b'/' && rest[2].is_ascii_alphabetic())) {
            // Some other tag: skip its name and attributes.
            pos += if rest[1] == b'/' { 2 } else { 1 };
            while pos < input.len() && !is_space_or_slash(input[pos]) && input[pos] != b'>' {
                pos += 1;
            }
            while get_attribute(input, &mut pos).is_some() {}
        } else if rest.starts_with(b"<!") || rest.starts_with(b"</") || rest.starts_with(b"<?") {
            pos = pos + find(rest, b">")? + 1;
        } else {
            pos += 1;
        }
    }
    None
}

fn is_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' ')
}

fn is_space_or_slash(b: u8) -> bool {
    is_space(b) || b == b'/'
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The attributes of a `<meta>` whose name has been read.
fn meta_tag(input: &[u8], pos: &mut usize) -> Option<Encoding> {
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let mut got_pragma = false;
    let mut need_pragma: Option<bool> = None;
    let mut charset: Option<Encoding> = None;
    while let Some((name, value)) = get_attribute(input, pos) {
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        match name.as_slice() {
            b"http-equiv" => got_pragma |= value == b"content-type",
            b"content" => {
                if charset.is_none() {
                    if let Some(encoding) = charset_from_meta_content(&value) {
                        charset = Some(encoding);
                        need_pragma = Some(true);
                    }
                }
            }
            b"charset" => {
                charset = Encoding::for_label(&String::from_utf8_lossy(&value));
                need_pragma = Some(false);
            }
            _ => {}
        }
    }
    let need_pragma = need_pragma?;
    if need_pragma && !got_pragma {
        return None;
    }
    match charset? {
        Encoding::Utf16Le | Encoding::Utf16Be => Some(Encoding::Utf8),
        Encoding::XUserDefined => Some(WINDOWS_1252),
        encoding => Some(encoding),
    }
}

/// "Algorithm for extracting a character encoding from a meta element":
/// the `charset=` inside a `content` attribute.
fn charset_from_meta_content(value: &[u8]) -> Option<Encoding> {
    let lower = value.to_ascii_lowercase();
    let mut from = 0;
    loop {
        let at = from + find(&lower[from..], b"charset")?;
        let mut i = at + 7;
        while i < lower.len() && is_space(lower[i]) {
            i += 1;
        }
        if i >= lower.len() || lower[i] != b'=' {
            from = at + 7;
            continue;
        }
        i += 1;
        while i < lower.len() && is_space(lower[i]) {
            i += 1;
        }
        let rest = &value[i..];
        let label = match rest.first() {
            Some(&q @ (b'"' | b'\'')) => {
                let end = rest[1..].iter().position(|&b| b == q)?;
                &rest[1..1 + end]
            }
            Some(_) => {
                let end = rest.iter().position(|&b| is_space(b) || b == b';').unwrap_or(rest.len());
                &rest[..end]
            }
            None => return None,
        };
        return Encoding::for_label(&String::from_utf8_lossy(label));
    }
}

/// "Get an attribute": the next attribute of a tag, with its name and value
/// lower-cased, or `None` at the end of the tag (`pos` is then past the `>`).
fn get_attribute(input: &[u8], pos: &mut usize) -> Option<(Vec<u8>, Vec<u8>)> {
    let at = |p: usize| input.get(p).copied();
    while at(*pos).is_some_and(|b| is_space_or_slash(b)) {
        *pos += 1;
    }
    match at(*pos) {
        None => return None,
        Some(b'>') => {
            *pos += 1;
            return None;
        }
        _ => {}
    }
    let mut name = Vec::new();
    let mut value = Vec::new();
    // The name.
    loop {
        match at(*pos)? {
            b'=' if !name.is_empty() => {
                *pos += 1;
                break;
            }
            b if is_space(b) => {
                while at(*pos).is_some_and(is_space) {
                    *pos += 1;
                }
                if at(*pos)? != b'=' {
                    return Some((name, value));
                }
                *pos += 1;
                break;
            }
            b'/' | b'>' => return Some((name, value)),
            b => name.push(b.to_ascii_lowercase()),
        }
        *pos += 1;
    }
    while at(*pos).is_some_and(is_space) {
        *pos += 1;
    }
    // The value.
    match at(*pos)? {
        q @ (b'"' | b'\'') => {
            *pos += 1;
            loop {
                let b = at(*pos)?;
                *pos += 1;
                if b == q {
                    return Some((name, value));
                }
                value.push(b.to_ascii_lowercase());
            }
        }
        b'>' => Some((name, value)),
        _ => {
            loop {
                match at(*pos) {
                    None => return Some((name, value)),
                    Some(b) if is_space(b) || b == b'>' => return Some((name, value)),
                    Some(b) => value.push(b.to_ascii_lowercase()),
                }
                *pos += 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// UTF-16.

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units = bytes.chunks_exact(2).map(|c| unit([c[0], c[1]]));
    let mut out: String = char::decode_utf16(units).map(|r| r.unwrap_or('\u{FFFD}')).collect();
    if bytes.len() % 2 == 1 {
        out.push('\u{FFFD}');
    }
    out
}

fn utf16_checked(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, ()> {
    if bytes.len() % 2 == 1 {
        return Err(());
    }
    let units = bytes.chunks_exact(2).map(|c| unit([c[0], c[1]]));
    char::decode_utf16(units).collect::<Result<String, _>>().map_err(|_| ())
}

#[cfg(test)]
mod tests {

    #[test]
    fn css_sheets_pick_their_encoding() {
        let sjis = b"@charset \"shift_jis\";\n.\x93\xfa{}";
        assert_eq!(css_encoding(sjis, None, None), Encoding::for_label("shift_jis").unwrap());
        // HTTP wins over @charset; UTF-16 in @charset means UTF-8.
        assert_eq!(css_encoding(sjis, Some("text/css; charset=windows-1252"), None), Encoding::for_label("windows-1252").unwrap());
        assert_eq!(css_encoding(b"@charset \"utf-16\";a{}", None, None), Encoding::Utf8);
        // Not exactly at the start, or with single quotes: ignored.
        assert_eq!(css_encoding(b" @charset \"shift_jis\";", None, None), Encoding::Utf8);
        assert_eq!(css_encoding(b"@charset 'shift_jis';", None, Some(Encoding::Utf16Le)), Encoding::Utf16Le);
        assert_eq!(decode_css(b"\xef\xbb\xbfa{}", Some("text/css; charset=windows-1252"), None), "a{}");
    }

    use super::*;

    fn enc(label: &str) -> Encoding {
        Encoding::for_label(label).unwrap_or_else(|| panic!("no encoding for {label}"))
    }

    #[test]
    fn labels() {
        assert_eq!(enc(" Latin1\n").name(), "windows-1252");
        assert_eq!(enc("US-ASCII").name(), "windows-1252");
        assert_eq!(enc("utf8"), Encoding::Utf8);
        assert_eq!(enc("sjis"), Encoding::ShiftJis);
        assert_eq!(enc("Windows-31J"), Encoding::ShiftJis);
        assert_eq!(enc("gb2312"), Encoding::Gbk);
        assert_eq!(enc("ks_c_5601-1987"), Encoding::EucKr);
        assert_eq!(enc("iso-8859-9").name(), "windows-1254");
        assert_eq!(enc("koi8-r").name(), "KOI8-R");
        assert_eq!(enc("iso-2022-kr"), Encoding::Replacement);
        assert_eq!(enc("utf-16"), Encoding::Utf16Le);
        assert_eq!(Encoding::for_label("utf-7"), None);
        assert_eq!(Encoding::for_label("bogus"), None);
    }

    #[test]
    fn single_byte_decoders() {
        assert_eq!(enc("windows-1252").decode(b"r\xe4ka \x80\x81\x9f"), "räka €\u{81}Ÿ");
        assert_eq!(enc("iso-8859-2").decode(b"\xb1\xe6"), "ąć");
        assert_eq!(enc("iso-8859-15").decode(b"\xa4"), "€");
        assert_eq!(enc("windows-1251").decode(b"\xcf\xf0\xe8\xe2\xe5\xf2"), "Привет");
        assert_eq!(enc("koi8-r").decode(b"\xf0\xd2\xc9\xd7\xc5\xd4"), "Привет");
        assert_eq!(enc("koi8-u").decode(b"\xae"), "ў");
        assert_eq!(enc("iso-8859-7").decode(b"\xe1\xe2\xe3"), "αβγ");
        assert_eq!(enc("iso-8859-3").decode(b"\xa5"), "\u{FFFD}");
        assert_eq!(enc("x-user-defined").decode(b"a\x80\xff"), "a\u{F780}\u{F7FF}");
    }

    #[test]
    fn bom_wins() {
        assert_eq!(WINDOWS_1252.decode(b"\xEF\xBB\xBFr\xC3\xA4ka"), "räka");
        assert_eq!(Encoding::Utf8.decode(b"\xFF\xFEa\x00=\xD8\x00\xDE"), "a😀");
        assert_eq!(Encoding::Utf8.decode(b"\xFE\xFF\x00a\x00b"), "ab");
        assert_eq!(Encoding::Utf16Le.decode_without_bom(b"a\x00b"), "a\u{FFFD}");
        assert_eq!(Encoding::Utf16Le.decode_without_bom(b"\x00\xD8a\x00"), "\u{FFFD}a");
    }

    #[test]
    fn utf8_replacement() {
        assert_eq!(Encoding::Utf8.decode(b"a\xC3"), "a\u{FFFD}");
        assert_eq!(Encoding::Utf8.decode(b"\xF0\x9F\x98x"), "\u{FFFD}x");
    }

    #[test]
    fn japanese() {
        // "日本語" and half-width katakana "ｱ".
        assert_eq!(Encoding::ShiftJis.decode(b"\x93\xfa\x96\x7b\x8c\xea \xb1"), "日本語 ｱ");
        assert_eq!(Encoding::ShiftJis.decode(b"\x82\xa0\x5c\x7e"), "あ\\~");
        // A bad trail byte that is ASCII is reprocessed.
        assert_eq!(Encoding::ShiftJis.decode(b"\x82A"), "\u{FFFD}A");
        assert_eq!(Encoding::ShiftJis.decode(b"\xf0\x40"), "\u{E000}");
        assert_eq!(Encoding::ShiftJis.decode(b"\x82"), "\u{FFFD}");
        assert_eq!(Encoding::EucJp.decode(b"\xc6\xfc\xcb\xdc\xb8\xec \x8e\xb1"), "日本語 ｱ");
        assert_eq!(Encoding::Iso2022Jp.decode(b"a\x1b$BF|K\\8l\x1b(Bb"), "a日本語b");
        assert_eq!(Encoding::Iso2022Jp.decode(b"\x1b(J\\\x1b(I1"), "¥ｱ");
    }

    #[test]
    fn chinese_and_korean() {
        assert_eq!(Encoding::Gbk.decode(b"\xc4\xe3\xba\xc3"), "你好");
        assert_eq!(Encoding::Gb18030.decode(b"\x80"), "€");
        // Four-byte sequences: U+00E5 via the ranges, U+1F600 linearly.
        assert_eq!(Encoding::Gb18030.decode(b"\x81\x30\x8a\x32"), "\u{E5}");
        assert_eq!(Encoding::Gb18030.decode(b"\x94\x39\xfc\x36"), "😀");
        assert_eq!(Encoding::Big5.decode(b"\xa7\x41\xa6\x6e"), "你好");
        assert_eq!(Encoding::Big5.decode(b"\x88\x62"), "\u{CA}\u{304}");
        assert_eq!(Encoding::EucKr.decode(b"\xbe\xc8\xb3\xe7"), "안녕");
        assert_eq!(Encoding::EucKr.decode(b"\xbe!"), "\u{FFFD}!");
    }

    fn stream(enc: Encoding, chunks: &[&[u8]]) -> String {
        let mut out = String::new();
        let mut state = 0;
        for (i, c) in chunks.iter().enumerate() {
            let mut d = Decoder::with_state(enc, state);
            d.decode(c, i + 1 == chunks.len(), false, &mut out).unwrap();
            state = d.state();
        }
        out
    }

    #[test]
    fn decoders_follow_the_handlers() {
        // JIS X 0212 in EUC-JP; an unfinished sequence at the end is one error.
        assert_eq!(Encoding::EucJp.decode(b"\x8f\xb0\xa1"), "\u{4E02}");
        assert_eq!(Encoding::EucJp.decode(b"\x8f\xb0"), "\u{FFFD}");
        assert_eq!(Encoding::Gb18030.decode(b"\x81\x30"), "\u{FFFD}");
        assert_eq!(Encoding::Gb18030.decode(b"\x81\x30\x81"), "\u{FFFD}");
        // A bad fourth byte: the second and third are decoded again.
        assert_eq!(Encoding::Gb18030.decode(b"\x81\x30\x81a"), "\u{FFFD}0\u{4E64}");
        // GB18030-2022: 0xA6 0xD9 is U+FE10 now, 0xA3 0xA0 U+3000.
        assert_eq!(Encoding::Gb18030.decode(b"\xa6\xd9\xa3\xa0"), "\u{FE10}\u{3000}");
        // ISO-2022-JP: an escape right after another is an error, as is a lone ESC.
        assert_eq!(Encoding::Iso2022Jp.decode(b"\x1b(B\x1b(Ja"), "\u{FFFD}a");
        assert_eq!(Encoding::Iso2022Jp.decode(b"a\x1b"), "a\u{FFFD}");
        assert_eq!(Encoding::Iso2022Jp.decode(b"\x1b$BF"), "\u{FFFD}");
        assert_eq!(Encoding::Iso2022Jp.decode(b"\x1b$X"), "\u{FFFD}$X");
        // Big5 beyond the BMP (HKSCS).
        assert_eq!(Encoding::Big5.decode(b"\x87\x45"), "\u{27267}");
        assert_eq!(Encoding::decode_checked(Encoding::ShiftJis, b"\x82"), Err(()));
        assert_eq!(Encoding::decode_checked(Encoding::ShiftJis, b"\x93\xfa"), Ok("日".into()));
    }

    #[test]
    fn streaming_keeps_the_state() {
        assert_eq!(stream(Encoding::ShiftJis, &[b"a\x93", b"\xfab"]), "a日b");
        assert_eq!(stream(Encoding::Gb18030, &[b"\x94", b"\x39\xfc", b"\x36"]), "😀");
        assert_eq!(stream(Encoding::Iso2022Jp, &[b"\x1b$", b"BF", b"|\x1b(", b"Bx"]), "日x");
        assert_eq!(stream(Encoding::EucJp, &[b"\x8f", b"\xb0", b"\xa1"]), "\u{4E02}");
        assert_eq!(stream(Encoding::Big5, &[b"\x88", b""]), "\u{FFFD}");
    }

    fn html(enc: Encoding, s: &str) -> Vec<u8> {
        enc.encode(s)
    }

    #[test]
    fn encoders() {
        assert_eq!(html(Encoding::ShiftJis, "日本語 ｱ¥\u{80}"), b"\x93\xfa\x96\x7b\x8c\xea \xb1\x5c\x80");
        assert_eq!(html(Encoding::EucJp, "日本語 ｱ"), b"\xc6\xfc\xcb\xdc\xb8\xec \x8e\xb1");
        assert_eq!(html(Encoding::Iso2022Jp, "a日¥b"), b"a\x1b$BF|\x1b(J\\b\x1b(B");
        assert_eq!(html(Encoding::Iso2022Jp, "日"), b"\x1b$BF|\x1b(B");
        assert_eq!(html(Encoding::Iso2022Jp, "ｱ"), b"\x1b$B%\x22\x1b(B");
        assert_eq!(html(Encoding::Iso2022Jp, "\x1b"), b"&#65533;");
        assert_eq!(html(Encoding::EucKr, "안녕"), b"\xbe\xc8\xb3\xe7");
        assert_eq!(html(Encoding::Gbk, "你好€"), b"\xc4\xe3\xba\xc3\x80");
        assert_eq!(html(Encoding::Gb18030, "\u{E5}😀"), b"\x81\x30\x8a\x32\x94\x39\xfc\x36");
        assert_eq!(html(Encoding::Gbk, "😀"), b"&#128512;");
        assert_eq!(html(Encoding::Gb18030, "\u{E5E5}"), b"&#58853;");
        assert_eq!(html(Encoding::Gb18030, "\u{E78D}"), b"\xa6\xd9");
        assert_eq!(html(Encoding::Big5, "你好"), b"\xa7\x41\xa6\x6e");
        assert_eq!(html(enc("windows-1252"), "é€☃"), b"\xe9\x80&#9731;");
        assert_eq!(html(enc("koi8-r"), "Привет"), b"\xf0\xd2\xc9\xd7\xc5\xd4");
        assert_eq!(html(Encoding::XUserDefined, "a\u{F780}"), b"a\x80");
        assert_eq!(html(Encoding::Utf16Le, "é"), "é".as_bytes());
        // Big5: the last pointer for U+2550, the first otherwise; no HKSCS.
        assert_eq!(html(Encoding::Big5, "\u{2550}"), b"\xf9\xf9");
        // Everything each index maps round-trips through its decoder, bar
        // the duplicates and the code points the encoders skip.
        for (e, sample) in [
            (Encoding::ShiftJis, "あア漢字－\u{3000}"),
            (Encoding::EucJp, "あア漢字－\u{3000}"),
            (Encoding::Iso2022Jp, "あア漢字－\u{3000}"),
            (Encoding::EucKr, "한국어漢字"),
            (Encoding::Gb18030, "中文\u{3000}\u{E5}😀"),
            (Encoding::Big5, "繁體中文"),
        ] {
            assert_eq!(e.decode(&e.encode(sample)), sample, "{e:?}");
        }
        let mut errors = Vec::new();
        Encoding::EucKr.encode_with("a☃", &mut |x| if let Encoded::Unmappable(c) = x { errors.push(c) });
        assert_eq!(errors, ['☃']);
    }

    #[test]
    fn content_type_charset() {
        assert_eq!(charset_from_content_type("text/html; charset=\"Shift_JIS\""), Some(Encoding::ShiftJis));
        assert_eq!(charset_from_content_type("text/html;charset=utf-8;foo=bar"), Some(Encoding::Utf8));
        assert_eq!(charset_from_content_type("text/html; charset=nonsense"), None);
        assert_eq!(charset_from_content_type("text/html"), None);
        // WHATWG MIME Sniffing §4.4 edge cases:
        assert_eq!(charset_from_content_type("text/html;charset=();charset=GBK"), None);
        assert_eq!(charset_from_content_type("text/html;charset =gbk"), None);
        assert_eq!(charset_from_content_type("text/html;charset='gbk'"), None);
        assert_eq!(charset_from_content_type("text/html;charset= \"gbk\""), None);
        assert_eq!(charset_from_content_type("text/html;charset= gbk"), Some(Encoding::Gbk));
        assert_eq!(charset_from_content_type("text/html;charset=\"\\g\\b\\k\""), Some(Encoding::Gbk));
        assert_eq!(charset_from_content_type("text/html;x=\";\";charset=gbk"), Some(Encoding::Gbk));
        assert_eq!(charset_from_content_type("text/html;charset=\x0Bgbk"), None);
        assert_eq!(charset_from_content_type("text/html;charset=\"\x7F;charset=foo\";charset=GBK"), Some(Encoding::Gbk));
    }

    #[test]
    fn meta_prescan() {
        assert_eq!(prescan(b"<!doctype html><html><head><meta charset=\"euc-kr\">"), Some(Encoding::EucKr));
        assert_eq!(prescan(b"<META CHARSET=Shift_JIS>"), Some(Encoding::ShiftJis));
        assert_eq!(
            prescan(b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1251\">"),
            Some(enc("windows-1251"))
        );
        assert_eq!(
            prescan(b"<meta content='text/html; charset=\"koi8-r\"' http-equiv=content-type>"),
            Some(enc("koi8-r"))
        );
        // `content` without the pragma does not count.
        assert_eq!(prescan(b"<meta content=\"text/html; charset=koi8-r\">"), None);
        // Comments, other tags' attributes and scripts are skipped.
        assert_eq!(prescan(b"<!-- <meta charset=big5> --><meta charset=gbk>"), Some(Encoding::Gbk));
        assert_eq!(prescan(b"<div title='<meta charset=big5>'><meta charset=gbk>"), Some(Encoding::Gbk));
        // A UTF-16 declaration means UTF-8.
        assert_eq!(prescan(b"<meta charset=utf-16le>"), Some(Encoding::Utf8));
        assert_eq!(prescan(b"<meta name=viewport><p>charset=koi8-r"), None);
        let mut late = vec![b' '; 1100];
        late.extend_from_slice(b"<meta charset=gbk>");
        assert_eq!(prescan(&late), None);
    }

    #[test]
    fn html_sniffing() {
        let sjis = b"<meta charset=shift_jis>\x93\xfa";
        assert_eq!(decode_html(sjis, Some("text/html")).0, "<meta charset=shift_jis>日");
        // The transport wins over the meta.
        assert_eq!(sniff_html(sjis, Some("text/html; charset=euc-jp")), Encoding::EucJp);
        // A BOM wins over both.
        assert_eq!(sniff_html(b"\xEF\xBB\xBF<meta charset=gbk>", Some("text/html; charset=big5")), Encoding::Utf8);
        assert_eq!(sniff_html("räka".as_bytes(), None), Encoding::Utf8);
        assert_eq!(sniff_html(b"r\xe4ka", None), WINDOWS_1252);
        // A frame without a declaration takes its parent's encoding.
        assert_eq!(sniff_html_in(b"\x00\x00\xfe\xff", None, Some(Encoding::Utf8)), Encoding::Utf8);
        assert_eq!(sniff_html_in(b"r\xe4ka", None, Some(Encoding::Utf16Le)), WINDOWS_1252);
    }
}
