//! Determining the character encoding of an HTML byte stream, as pure
//! functions over bytes: the encoding sniffing algorithm of the HTML Standard
//! (section 13.2.3.2, <https://html.spec.whatwg.org/multipage/parsing.html#determining-the-character-encoding>)
//! with the labels of the WHATWG Encoding Standard
//! (<https://encoding.spec.whatwg.org/#names-and-labels>), plus decoders for
//! the encodings that need no tables (UTF-8, UTF-16, windows-1252,
//! x-user-defined, replacement).
//!
//! ```
//! use slop_html::encoding::{sniff, Confidence, Encoding};
//! let page = b"<!doctype html><meta charset=\"shift_jis\"><p>...";
//! assert_eq!(sniff(page, None), (Encoding::ShiftJis, Confidence::Tentative));
//! assert_eq!(sniff(page, Some("utf-8")), (Encoding::Utf8, Confidence::Certain));
//! ```

use crate::dom::is_ascii_whitespace;

/// The encodings of the Encoding Standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    Utf8,
    Ibm866,
    Iso8859_2,
    Iso8859_3,
    Iso8859_4,
    Iso8859_5,
    Iso8859_6,
    Iso8859_7,
    Iso8859_8,
    Iso8859_8I,
    Iso8859_10,
    Iso8859_13,
    Iso8859_14,
    Iso8859_15,
    Iso8859_16,
    Koi8R,
    Koi8U,
    Macintosh,
    Windows874,
    Windows1250,
    Windows1251,
    Windows1252,
    Windows1253,
    Windows1254,
    Windows1255,
    Windows1256,
    Windows1257,
    Windows1258,
    XMacCyrillic,
    Gbk,
    Gb18030,
    Big5,
    EucJp,
    Iso2022Jp,
    ShiftJis,
    EucKr,
    Replacement,
    Utf16Be,
    Utf16Le,
    XUserDefined,
}

/// Every label of the Encoding Standard with its encoding, sorted by label
/// so that [`Encoding::for_label`] can binary-search it.
const LABELS: &[(&str, Encoding)] = {
    use Encoding::*;
    &[
        ("866", Ibm866),
        ("ansi_x3.4-1968", Windows1252),
        ("arabic", Iso8859_6),
        ("ascii", Windows1252),
        ("asmo-708", Iso8859_6),
        ("big5", Big5),
        ("big5-hkscs", Big5),
        ("chinese", Gbk),
        ("cn-big5", Big5),
        ("cp1250", Windows1250),
        ("cp1251", Windows1251),
        ("cp1252", Windows1252),
        ("cp1253", Windows1253),
        ("cp1254", Windows1254),
        ("cp1255", Windows1255),
        ("cp1256", Windows1256),
        ("cp1257", Windows1257),
        ("cp1258", Windows1258),
        ("cp819", Windows1252),
        ("cp866", Ibm866),
        ("csbig5", Big5),
        ("cseuckr", EucKr),
        ("cseucpkdfmtjapanese", EucJp),
        ("csgb2312", Gbk),
        ("csibm866", Ibm866),
        ("csiso2022jp", Iso2022Jp),
        ("csiso2022kr", Replacement),
        ("csiso58gb231280", Gbk),
        ("csiso88596e", Iso8859_6),
        ("csiso88596i", Iso8859_6),
        ("csiso88598e", Iso8859_8),
        ("csiso88598i", Iso8859_8I),
        ("csisolatin1", Windows1252),
        ("csisolatin2", Iso8859_2),
        ("csisolatin3", Iso8859_3),
        ("csisolatin4", Iso8859_4),
        ("csisolatin5", Windows1254),
        ("csisolatin6", Iso8859_10),
        ("csisolatin9", Iso8859_15),
        ("csisolatinarabic", Iso8859_6),
        ("csisolatincyrillic", Iso8859_5),
        ("csisolatingreek", Iso8859_7),
        ("csisolatinhebrew", Iso8859_8),
        ("cskoi8r", Koi8R),
        ("csksc56011987", EucKr),
        ("csmacintosh", Macintosh),
        ("csshiftjis", ShiftJis),
        ("csunicode", Utf16Le),
        ("cyrillic", Iso8859_5),
        ("dos-874", Windows874),
        ("ecma-114", Iso8859_6),
        ("ecma-118", Iso8859_7),
        ("elot_928", Iso8859_7),
        ("euc-jp", EucJp),
        ("euc-kr", EucKr),
        ("gb18030", Gb18030),
        ("gb2312", Gbk),
        ("gb_2312", Gbk),
        ("gb_2312-80", Gbk),
        ("gbk", Gbk),
        ("greek", Iso8859_7),
        ("greek8", Iso8859_7),
        ("hebrew", Iso8859_8),
        ("hz-gb-2312", Replacement),
        ("ibm819", Windows1252),
        ("ibm866", Ibm866),
        ("iso-10646-ucs-2", Utf16Le),
        ("iso-2022-cn", Replacement),
        ("iso-2022-cn-ext", Replacement),
        ("iso-2022-jp", Iso2022Jp),
        ("iso-2022-kr", Replacement),
        ("iso-8859-1", Windows1252),
        ("iso-8859-10", Iso8859_10),
        ("iso-8859-11", Windows874),
        ("iso-8859-13", Iso8859_13),
        ("iso-8859-14", Iso8859_14),
        ("iso-8859-15", Iso8859_15),
        ("iso-8859-16", Iso8859_16),
        ("iso-8859-2", Iso8859_2),
        ("iso-8859-3", Iso8859_3),
        ("iso-8859-4", Iso8859_4),
        ("iso-8859-5", Iso8859_5),
        ("iso-8859-6", Iso8859_6),
        ("iso-8859-6-e", Iso8859_6),
        ("iso-8859-6-i", Iso8859_6),
        ("iso-8859-7", Iso8859_7),
        ("iso-8859-8", Iso8859_8),
        ("iso-8859-8-e", Iso8859_8),
        ("iso-8859-8-i", Iso8859_8I),
        ("iso-8859-9", Windows1254),
        ("iso-ir-100", Windows1252),
        ("iso-ir-101", Iso8859_2),
        ("iso-ir-109", Iso8859_3),
        ("iso-ir-110", Iso8859_4),
        ("iso-ir-126", Iso8859_7),
        ("iso-ir-127", Iso8859_6),
        ("iso-ir-138", Iso8859_8),
        ("iso-ir-144", Iso8859_5),
        ("iso-ir-148", Windows1254),
        ("iso-ir-149", EucKr),
        ("iso-ir-157", Iso8859_10),
        ("iso-ir-58", Gbk),
        ("iso8859-1", Windows1252),
        ("iso8859-10", Iso8859_10),
        ("iso8859-11", Windows874),
        ("iso8859-13", Iso8859_13),
        ("iso8859-14", Iso8859_14),
        ("iso8859-15", Iso8859_15),
        ("iso8859-2", Iso8859_2),
        ("iso8859-3", Iso8859_3),
        ("iso8859-4", Iso8859_4),
        ("iso8859-5", Iso8859_5),
        ("iso8859-6", Iso8859_6),
        ("iso8859-7", Iso8859_7),
        ("iso8859-8", Iso8859_8),
        ("iso8859-9", Windows1254),
        ("iso88591", Windows1252),
        ("iso885910", Iso8859_10),
        ("iso885911", Windows874),
        ("iso885913", Iso8859_13),
        ("iso885914", Iso8859_14),
        ("iso885915", Iso8859_15),
        ("iso88592", Iso8859_2),
        ("iso88593", Iso8859_3),
        ("iso88594", Iso8859_4),
        ("iso88595", Iso8859_5),
        ("iso88596", Iso8859_6),
        ("iso88597", Iso8859_7),
        ("iso88598", Iso8859_8),
        ("iso88599", Windows1254),
        ("iso_8859-1", Windows1252),
        ("iso_8859-15", Iso8859_15),
        ("iso_8859-1:1987", Windows1252),
        ("iso_8859-2", Iso8859_2),
        ("iso_8859-2:1987", Iso8859_2),
        ("iso_8859-3", Iso8859_3),
        ("iso_8859-3:1988", Iso8859_3),
        ("iso_8859-4", Iso8859_4),
        ("iso_8859-4:1988", Iso8859_4),
        ("iso_8859-5", Iso8859_5),
        ("iso_8859-5:1988", Iso8859_5),
        ("iso_8859-6", Iso8859_6),
        ("iso_8859-6:1987", Iso8859_6),
        ("iso_8859-7", Iso8859_7),
        ("iso_8859-7:1987", Iso8859_7),
        ("iso_8859-8", Iso8859_8),
        ("iso_8859-8:1988", Iso8859_8),
        ("iso_8859-9", Windows1254),
        ("iso_8859-9:1989", Windows1254),
        ("koi", Koi8R),
        ("koi8", Koi8R),
        ("koi8-r", Koi8R),
        ("koi8-ru", Koi8U),
        ("koi8-u", Koi8U),
        ("koi8_r", Koi8R),
        ("korean", EucKr),
        ("ks_c_5601-1987", EucKr),
        ("ks_c_5601-1989", EucKr),
        ("ksc5601", EucKr),
        ("ksc_5601", EucKr),
        ("l1", Windows1252),
        ("l2", Iso8859_2),
        ("l3", Iso8859_3),
        ("l4", Iso8859_4),
        ("l5", Windows1254),
        ("l6", Iso8859_10),
        ("l9", Iso8859_15),
        ("latin1", Windows1252),
        ("latin2", Iso8859_2),
        ("latin3", Iso8859_3),
        ("latin4", Iso8859_4),
        ("latin5", Windows1254),
        ("latin6", Iso8859_10),
        ("logical", Iso8859_8I),
        ("mac", Macintosh),
        ("macintosh", Macintosh),
        ("ms932", ShiftJis),
        ("ms_kanji", ShiftJis),
        ("replacement", Replacement),
        ("shift-jis", ShiftJis),
        ("shift_jis", ShiftJis),
        ("sjis", ShiftJis),
        ("sun_eu_greek", Iso8859_7),
        ("tis-620", Windows874),
        ("ucs-2", Utf16Le),
        ("unicode", Utf16Le),
        ("unicode-1-1-utf-8", Utf8),
        ("unicode11utf8", Utf8),
        ("unicode20utf8", Utf8),
        ("unicodefeff", Utf16Le),
        ("unicodefffe", Utf16Be),
        ("us-ascii", Windows1252),
        ("utf-16", Utf16Le),
        ("utf-16be", Utf16Be),
        ("utf-16le", Utf16Le),
        ("utf-8", Utf8),
        ("utf8", Utf8),
        ("visual", Iso8859_8),
        ("windows-1250", Windows1250),
        ("windows-1251", Windows1251),
        ("windows-1252", Windows1252),
        ("windows-1253", Windows1253),
        ("windows-1254", Windows1254),
        ("windows-1255", Windows1255),
        ("windows-1256", Windows1256),
        ("windows-1257", Windows1257),
        ("windows-1258", Windows1258),
        ("windows-31j", ShiftJis),
        ("windows-874", Windows874),
        ("windows-949", EucKr),
        ("x-cp1250", Windows1250),
        ("x-cp1251", Windows1251),
        ("x-cp1252", Windows1252),
        ("x-cp1253", Windows1253),
        ("x-cp1254", Windows1254),
        ("x-cp1255", Windows1255),
        ("x-cp1256", Windows1256),
        ("x-cp1257", Windows1257),
        ("x-cp1258", Windows1258),
        ("x-euc-jp", EucJp),
        ("x-gbk", Gbk),
        ("x-mac-cyrillic", XMacCyrillic),
        ("x-mac-roman", Macintosh),
        ("x-mac-ukrainian", XMacCyrillic),
        ("x-sjis", ShiftJis),
        ("x-unicode20utf8", Utf8),
        ("x-user-defined", XUserDefined),
        ("x-x-big5", Big5),
    ]
};

impl Encoding {
    /// "Get an encoding": the encoding a label names, after trimming ASCII
    /// whitespace and ignoring ASCII case. None for an unknown label.
    pub fn for_label(label: &str) -> Option<Encoding> {
        let label = label.trim_matches(is_ascii_whitespace);
        if label.len() > 19 {
            return None; // longer than every label ("cseucpkdfmtjapanese")
        }
        let label = label.to_ascii_lowercase();
        LABELS.binary_search_by(|(l, _)| (*l).cmp(label.as_str())).ok().map(|i| LABELS[i].1)
    }

    /// [`Encoding::for_label`] over bytes (as found by the prescan).
    pub fn for_label_bytes(label: &[u8]) -> Option<Encoding> {
        std::str::from_utf8(label).ok().and_then(Self::for_label)
    }

    /// The encoding's name, as `document.characterSet` reports it.
    pub fn name(self) -> &'static str {
        use Encoding::*;
        match self {
            Utf8 => "UTF-8",
            Ibm866 => "IBM866",
            Iso8859_2 => "ISO-8859-2",
            Iso8859_3 => "ISO-8859-3",
            Iso8859_4 => "ISO-8859-4",
            Iso8859_5 => "ISO-8859-5",
            Iso8859_6 => "ISO-8859-6",
            Iso8859_7 => "ISO-8859-7",
            Iso8859_8 => "ISO-8859-8",
            Iso8859_8I => "ISO-8859-8-I",
            Iso8859_10 => "ISO-8859-10",
            Iso8859_13 => "ISO-8859-13",
            Iso8859_14 => "ISO-8859-14",
            Iso8859_15 => "ISO-8859-15",
            Iso8859_16 => "ISO-8859-16",
            Koi8R => "KOI8-R",
            Koi8U => "KOI8-U",
            Macintosh => "macintosh",
            Windows874 => "windows-874",
            Windows1250 => "windows-1250",
            Windows1251 => "windows-1251",
            Windows1252 => "windows-1252",
            Windows1253 => "windows-1253",
            Windows1254 => "windows-1254",
            Windows1255 => "windows-1255",
            Windows1256 => "windows-1256",
            Windows1257 => "windows-1257",
            Windows1258 => "windows-1258",
            XMacCyrillic => "x-mac-cyrillic",
            Gbk => "GBK",
            Gb18030 => "gb18030",
            Big5 => "Big5",
            EucJp => "EUC-JP",
            Iso2022Jp => "ISO-2022-JP",
            ShiftJis => "Shift_JIS",
            EucKr => "EUC-KR",
            Replacement => "replacement",
            Utf16Be => "UTF-16BE",
            Utf16Le => "UTF-16LE",
            XUserDefined => "x-user-defined",
        }
    }

    /// Whether ASCII bytes always mean ASCII characters in this encoding,
    /// which the prescan relies on. False for UTF-16, ISO-2022-JP and
    /// replacement.
    pub fn is_ascii_compatible(self) -> bool {
        !matches!(self, Encoding::Utf16Be | Encoding::Utf16Le | Encoding::Iso2022Jp | Encoding::Replacement)
    }
}

/// How sure the parser is of the encoding (13.2.3.1). A tentative encoding
/// may still be changed by a `<meta charset>` found later while parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    Tentative,
    Certain,
}

/// "BOM sniff": the encoding a byte order mark at the start of `bytes`
/// names, and the length of the BOM.
pub fn bom_sniff(bytes: &[u8]) -> Option<(Encoding, usize)> {
    match bytes {
        [0xEF, 0xBB, 0xBF, ..] => Some((Encoding::Utf8, 3)),
        [0xFE, 0xFF, ..] => Some((Encoding::Utf16Be, 2)),
        [0xFF, 0xFE, ..] => Some((Encoding::Utf16Le, 2)),
        _ => None,
    }
}

/// How many bytes the prescan looks at, as the spec recommends (and as
/// browsers do).
pub const PRESCAN_LIMIT: usize = 1024;

/// The encoding sniffing algorithm, for a document whose bytes start with
/// `bytes` and whose `Content-Type` charset parameter (if any) is
/// `transport_charset`:
///
/// 1. a byte order mark wins, with certainty;
/// 2. then a known transport-layer charset, with certainty;
/// 3. then the prescan of the first [`PRESCAN_LIMIT`] bytes (`<meta
///    charset>`, `<meta http-equiv=content-type content="...charset=...">`,
///    an XML declaration), tentatively;
/// 4. then, as the spec's optional frequency analysis, UTF-8 if the bytes
///    contain non-ASCII and are valid UTF-8 (a truncated final sequence is
///    allowed), tentatively;
/// 5. else windows-1252, the default for an unknown locale, tentatively.
pub fn sniff(bytes: &[u8], transport_charset: Option<&str>) -> (Encoding, Confidence) {
    if let Some((encoding, _)) = bom_sniff(bytes) {
        return (encoding, Confidence::Certain);
    }
    if let Some(encoding) = transport_charset.and_then(Encoding::for_label) {
        return (encoding, Confidence::Certain);
    }
    if let Some(encoding) = prescan(&bytes[..bytes.len().min(PRESCAN_LIMIT)]) {
        return (encoding, Confidence::Tentative);
    }
    if looks_like_utf8(bytes) {
        return (Encoding::Utf8, Confidence::Tentative);
    }
    (Encoding::Windows1252, Confidence::Tentative)
}

/// Non-ASCII bytes that all form valid UTF-8; a multi-byte sequence cut off
/// by the end of `bytes` does not count against it.
fn looks_like_utf8(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(s) => !s.is_ascii(),
        // `error_len() == None` means the input ended mid-sequence.
        Err(e) => e.error_len().is_none() && e.valid_up_to() > 0 && !bytes[..e.valid_up_to()].is_ascii(),
    }
}

fn is_space_byte(b: u8) -> bool {
    matches!(b, 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

/// One attribute found by the prescan's "get an attribute".
struct Attr {
    name: Vec<u8>,
    value: Vec<u8>,
}

/// "Prescan a byte stream to determine its encoding" (13.2.3.2). Looks at
/// all of `bytes`; [`sniff`] passes the first [`PRESCAN_LIMIT`].
pub fn prescan(bytes: &[u8]) -> Option<Encoding> {
    // Prescan for UTF-16 XML declarations ('<?x' in UTF-16): these become
    // UTF-16, the only way the prescan can say so.
    if bytes.starts_with(&[0x3C, 0, 0x3F, 0, 0x78, 0]) {
        return Some(Encoding::Utf16Le);
    }
    if bytes.starts_with(&[0, 0x3C, 0, 0x3F, 0, 0x78]) {
        return Some(Encoding::Utf16Be);
    }
    let mut pos = 0;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        if rest.starts_with(b"<!--") {
            // To the '>' of the first "-->", whose dashes may be those of
            // "<!--" itself.
            let after = pos + 2;
            match bytes[after..].windows(3).position(|w| w == b"-->") {
                Some(i) => pos = after + i + 2,
                None => return None,
            }
        } else if rest.len() >= 6 && rest[..5].eq_ignore_ascii_case(b"<meta") && (is_space_byte(rest[5]) || rest[5] == b'/') {
            pos += 5;
            match meta_charset(bytes, &mut pos) {
                MetaResult::Found(encoding) => return Some(encoding),
                MetaResult::Nothing => {}
                MetaResult::Eof => return None,
            }
        } else if rest.len() >= 2
            && rest[0] == b'<'
            && (rest[1].is_ascii_alphabetic() || (rest[1] == b'/' && rest.get(2).is_some_and(u8::is_ascii_alphabetic)))
        {
            // Some other tag: skip its name and attributes.
            match rest.iter().position(|&b| is_space_byte(b) || b == b'>') {
                Some(i) => pos += i,
                None => return None,
            }
            loop {
                match get_attribute(bytes, &mut pos) {
                    Some(Some(_)) => {}
                    Some(None) => break,
                    None => return None,
                }
            }
        } else if rest.starts_with(b"<!") || rest.starts_with(b"</") || rest.starts_with(b"<?") {
            // An XML declaration at the very start may name the encoding
            // ("get an XML encoding"); otherwise skip to the next '>'.
            if pos == 0
                && rest.starts_with(b"<?xml")
                && let Some(encoding) = xml_encoding(rest)
            {
                return Some(encoding);
            }
            match rest.iter().position(|&b| b == b'>') {
                Some(i) => pos += i,
                None => return None,
            }
        }
        pos += 1;
    }
    None
}

enum MetaResult {
    Found(Encoding),
    Nothing,
    Eof,
}

/// The `<meta` branch of the prescan, with `pos` just past "<meta".
fn meta_charset(bytes: &[u8], pos: &mut usize) -> MetaResult {
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let mut got_pragma = false;
    // None = "null"; Some(true/false) = need pragma.
    let mut need_pragma: Option<bool> = None;
    // None = null; Some(None) = failure; Some(Some(e)) = an encoding.
    let mut charset: Option<Option<Encoding>> = None;
    loop {
        let attr = match get_attribute(bytes, pos) {
            None => return MetaResult::Eof,
            Some(None) => break,
            Some(Some(a)) => a,
        };
        if seen.contains(&attr.name) {
            continue;
        }
        match attr.name.as_slice() {
            b"http-equiv" => got_pragma |= attr.value == b"content-type",
            b"content" => {
                if charset.is_none()
                    && let Some(encoding) = charset_from_content(&attr.value)
                {
                    charset = Some(Some(encoding));
                    need_pragma = Some(true);
                }
            }
            b"charset" => {
                charset = Some(Encoding::for_label_bytes(&attr.value));
                need_pragma = Some(false);
            }
            _ => {}
        }
        seen.push(attr.name);
    }
    let (Some(need_pragma), Some(Some(encoding))) = (need_pragma, charset) else { return MetaResult::Nothing };
    if need_pragma && !got_pragma {
        return MetaResult::Nothing;
    }
    MetaResult::Found(match encoding {
        Encoding::Utf16Be | Encoding::Utf16Le => Encoding::Utf8,
        Encoding::XUserDefined => Encoding::Windows1252,
        e => e,
    })
}

/// The prescan's "get an attribute". `None`: the input ran out (the prescan
/// aborts); `Some(None)`: no more attributes (at a '>'); otherwise the
/// attribute, with name and value lowercased.
fn get_attribute(bytes: &[u8], pos: &mut usize) -> Option<Option<Attr>> {
    let at = |p: usize| bytes.get(p).copied();
    while is_space_byte(at(*pos)?) || at(*pos)? == b'/' {
        *pos += 1;
    }
    if at(*pos)? == b'>' {
        return Some(None);
    }
    let mut name = Vec::new();
    let mut value = Vec::new();
    // The name.
    loop {
        let b = at(*pos)?;
        match b {
            b'=' if !name.is_empty() => {
                *pos += 1;
                break;
            }
            b if is_space_byte(b) => {
                // Spaces, then maybe '='.
                while is_space_byte(at(*pos)?) {
                    *pos += 1;
                }
                if at(*pos)? != b'=' {
                    return Some(Some(Attr { name, value }));
                }
                *pos += 1;
                break;
            }
            b'/' | b'>' => return Some(Some(Attr { name, value })),
            b => name.push(b.to_ascii_lowercase()),
        }
        *pos += 1;
    }
    // The value.
    while is_space_byte(at(*pos)?) {
        *pos += 1;
    }
    match at(*pos)? {
        quote @ (b'"' | b'\'') => loop {
            *pos += 1;
            let b = at(*pos)?;
            if b == quote {
                *pos += 1;
                return Some(Some(Attr { name, value }));
            }
            value.push(b.to_ascii_lowercase());
        },
        b'>' => return Some(Some(Attr { name, value })),
        b => {
            value.push(b.to_ascii_lowercase());
            *pos += 1;
        }
    }
    loop {
        let b = at(*pos)?;
        if is_space_byte(b) || b == b'>' {
            return Some(Some(Attr { name, value }));
        }
        value.push(b.to_ascii_lowercase());
        *pos += 1;
    }
}

/// "Extract a character encoding from a meta element", applied to the
/// value of a `content` attribute: `text/html; charset=...`. None when there
/// is no charset or it names no known encoding (the prescan treats both
/// alike).
pub fn charset_from_content(content: &[u8]) -> Option<Encoding> {
    let mut pos = 0;
    loop {
        // The next "charset", in any ASCII case.
        let i = content[pos..].windows(7).position(|w| w.eq_ignore_ascii_case(b"charset"))?;
        pos += i + 7;
        while content.get(pos).is_some_and(|&b| is_space_byte(b)) {
            pos += 1;
        }
        if content.get(pos) == Some(&b'=') {
            pos += 1;
            break;
        }
        // Not followed by '=': look for the next one.
    }
    while content.get(pos).is_some_and(|&b| is_space_byte(b)) {
        pos += 1;
    }
    let rest = &content[pos..];
    match rest.first()? {
        &quote @ (b'"' | b'\'') => {
            let end = rest[1..].iter().position(|&b| b == quote)?;
            Encoding::for_label_bytes(&rest[1..1 + end])
        }
        _ => {
            let end = rest.iter().position(|&b| is_space_byte(b) || b == b';').unwrap_or(rest.len());
            Encoding::for_label_bytes(&rest[..end])
        }
    }
}

/// "Get an XML encoding": the `encoding` pseudo-attribute of an XML
/// declaration at the start of `bytes` (which starts with "<?xml").
fn xml_encoding(bytes: &[u8]) -> Option<Encoding> {
    let end = bytes.iter().position(|&b| b == b'>')?;
    let decl = &bytes[..end];
    let mut pos = decl.windows(8).position(|w| w == b"encoding")? + 8;
    while decl.get(pos).is_some_and(|&b| b <= 0x20) {
        pos += 1;
    }
    if decl.get(pos) != Some(&b'=') {
        return None;
    }
    pos += 1;
    while decl.get(pos).is_some_and(|&b| b <= 0x20) {
        pos += 1;
    }
    let quote = *decl.get(pos).filter(|&&b| b == b'"' || b == b'\'')?;
    pos += 1;
    let len = decl[pos..].iter().position(|&b| b == quote)?;
    let label = &decl[pos..pos + len];
    if label.iter().any(|&b| b <= 0x20) {
        return None;
    }
    match Encoding::for_label_bytes(label)? {
        Encoding::Utf16Be | Encoding::Utf16Le => Some(Encoding::Utf8),
        e => Some(e),
    }
}

/// windows-1252's characters for the bytes 0x80..=0x9F (the rest map to
/// the code point of the same value).
const WINDOWS_1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D,
    0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A,
    0x0153, 0x009D, 0x017E, 0x0178,
];

/// Decode `bytes` in `encoding` the way the Encoding Standard's "decode"
/// does: a byte order mark overrides `encoding` and is removed, and errors
/// become U+FFFD. None for the encodings that need index tables (the legacy
/// single-byte ones other than windows-1252, and the CJK ones), which this
/// crate does not carry.
pub fn decode(bytes: &[u8], encoding: Encoding) -> Option<String> {
    let (encoding, bytes) = match bom_sniff(bytes) {
        Some((bom, len)) => (bom, &bytes[len..]),
        None => (encoding, bytes),
    };
    Some(match encoding {
        Encoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let le = encoding == Encoding::Utf16Le;
            let units = bytes.chunks_exact(2).map(|p| if le { u16::from_le_bytes([p[0], p[1]]) } else { u16::from_be_bytes([p[0], p[1]]) });
            let mut out: String =
                char::decode_utf16(units).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
            if bytes.len() % 2 == 1 {
                out.push(char::REPLACEMENT_CHARACTER);
            }
            out
        }
        Encoding::Windows1252 => bytes
            .iter()
            .map(|&b| match b {
                0x80..=0x9F => char::from_u32(WINDOWS_1252_HIGH[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}'),
                b => b as char,
            })
            .collect(),
        Encoding::XUserDefined => bytes
            .iter()
            .map(|&b| if b < 0x80 { b as char } else { char::from_u32(0xF780 + (b as u32 - 0x80)).unwrap_or('\u{FFFD}') })
            .collect(),
        // The replacement encoding turns any input into one U+FFFD.
        Encoding::Replacement => {
            if bytes.is_empty() {
                String::new()
            } else {
                "\u{FFFD}".to_string()
            }
        }
        _ => return None,
    })
}

/// Sniff and decode in one go: the text of an HTML document given its bytes
/// and `Content-Type` charset, with the encoding used. When the sniffed
/// encoding cannot be decoded here, the bytes are decoded as UTF-8 (lossy),
/// and that is the encoding returned.
pub fn decode_html(bytes: &[u8], transport_charset: Option<&str>) -> (String, Encoding) {
    let (encoding, _) = sniff(bytes, transport_charset);
    match decode(bytes, encoding) {
        Some(text) => (text, bom_sniff(bytes).map_or(encoding, |(e, _)| e)),
        None => (String::from_utf8_lossy(bytes).into_owned(), Encoding::Utf8),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_table_is_sorted_and_complete() {
        assert!(LABELS.windows(2).all(|w| w[0].0 < w[1].0), "labels must be sorted and unique");
        assert_eq!(LABELS.len(), 228);
        assert!(LABELS.iter().all(|(l, _)| l.len() <= 19 && *l == l.to_ascii_lowercase()));
        assert_eq!(Encoding::for_label(" \tUTF-8\n"), Some(Encoding::Utf8));
        assert_eq!(Encoding::for_label("Latin1"), Some(Encoding::Windows1252));
        assert_eq!(Encoding::for_label("ISO-8859-1"), Some(Encoding::Windows1252));
        assert_eq!(Encoding::for_label("ascii"), Some(Encoding::Windows1252));
        assert_eq!(Encoding::for_label("utf-16"), Some(Encoding::Utf16Le));
        assert_eq!(Encoding::for_label("x-sjis"), Some(Encoding::ShiftJis));
        assert_eq!(Encoding::for_label("iso-2022-kr"), Some(Encoding::Replacement));
        assert_eq!(Encoding::for_label("utf-7"), None);
        assert_eq!(Encoding::for_label("utf\u{a0}8"), None);
        assert_eq!(Encoding::for_label("\u{a0}utf-8"), None); // only ASCII whitespace is trimmed
        assert_eq!(Encoding::Gbk.name(), "GBK");
        // Every encoding's name is also one of its labels.
        for &(_, e) in LABELS {
            assert_eq!(Encoding::for_label(e.name()), Some(e), "{}", e.name());
        }
    }

    #[test]
    fn bom_and_transport() {
        assert_eq!(bom_sniff(b"\xEF\xBB\xBFx"), Some((Encoding::Utf8, 3)));
        assert_eq!(bom_sniff(b"\xFE\xFF"), Some((Encoding::Utf16Be, 2)));
        assert_eq!(bom_sniff(b"\xFF\xFE\0\0"), Some((Encoding::Utf16Le, 2)));
        assert_eq!(bom_sniff(b"\xEF\xBB"), None);
        // The BOM beats the transport layer, which beats <meta>.
        let doc = b"\xFF\xFE<\0m\0";
        assert_eq!(sniff(doc, Some("utf-8")), (Encoding::Utf16Le, Confidence::Certain));
        let meta = b"<meta charset=koi8-r>";
        assert_eq!(sniff(meta, Some(" ISO-8859-2 ")), (Encoding::Iso8859_2, Confidence::Certain));
        // An unknown transport label is ignored.
        assert_eq!(sniff(meta, Some("bogus")), (Encoding::Koi8R, Confidence::Tentative));
        assert_eq!(sniff(b"<p>plain", None), (Encoding::Windows1252, Confidence::Tentative));
        assert_eq!(sniff("<p>h\u{e4}j".as_bytes(), None), (Encoding::Utf8, Confidence::Tentative));
        // A UTF-8 sequence cut off at the end still looks like UTF-8.
        assert_eq!(sniff(b"<p>\xC3\xA4\xE2\x82", None).0, Encoding::Utf8);
        assert_eq!(sniff(b"<p>h\xE4j", None).0, Encoding::Windows1252);
    }

    #[test]
    fn prescan_meta() {
        let p = |s: &str| prescan(s.as_bytes());
        assert_eq!(p("<meta charset=utf-8>"), Some(Encoding::Utf8));
        assert_eq!(p("<META CHARSET='Shift_JIS'>"), Some(Encoding::ShiftJis));
        assert_eq!(p("<meta/charset=\"euc-kr\"/>"), Some(Encoding::EucKr));
        assert_eq!(p("<meta http-equiv=Content-Type content=\"text/html; charset=windows-1251\">"), Some(Encoding::Windows1251));
        assert_eq!(p("<meta content='text/html;charset=\"koi8-u\"' http-equiv='content-type'>"), Some(Encoding::Koi8U));
        // content= without the pragma does nothing.
        assert_eq!(p("<meta content=\"text/html; charset=windows-1251\">"), None);
        // UTF-16 and x-user-defined are not believed.
        assert_eq!(p("<meta charset=utf-16le>"), Some(Encoding::Utf8));
        assert_eq!(p("<meta charset=x-user-defined>"), Some(Encoding::Windows1252));
        // An unknown charset makes this meta useless, and the scan goes on.
        assert_eq!(p("<meta charset=bogus><meta charset=big5>"), Some(Encoding::Big5));
        // The first charset attribute counts; duplicates are ignored.
        assert_eq!(p("<meta charset=gbk charset=big5>"), Some(Encoding::Gbk));
        // Spaces around '='.
        assert_eq!(p("<meta charset = \"iso-8859-15\" >"), Some(Encoding::Iso8859_15));
        // Comments and attribute values of other tags are skipped.
        assert_eq!(p("<!-- <meta charset=big5> --><meta charset=utf-8>"), Some(Encoding::Utf8));
        assert_eq!(p("<!--><meta charset=big5>"), Some(Encoding::Big5)); // "<!-->" is a whole comment
        assert_eq!(p("<div title='<meta charset=big5>'><meta charset=gbk>"), Some(Encoding::Gbk));
        assert_eq!(p("<!doctype html><title>x</title><meta charset=gbk>"), Some(Encoding::Gbk));
        // "<metadata" is not a meta.
        assert_eq!(p("<metadata charset=gbk>"), None);
        // Cut off mid-tag: failure.
        assert_eq!(p("<meta charset=\"gbk"), None);
        assert_eq!(p("<!-- unterminated <meta charset=gbk>"), None);
        // Only the first 1024 bytes are scanned by sniff().
        let late = format!("{}<meta charset=gbk>", " ".repeat(1100));
        assert_eq!(sniff(late.as_bytes(), None).0, Encoding::Windows1252);
        assert_eq!(prescan(late.as_bytes()), Some(Encoding::Gbk));
    }

    #[test]
    fn content_attribute_and_xml_declarations() {
        let c = |s: &str| charset_from_content(s.as_bytes());
        assert_eq!(c("text/html; charset=utf-8"), Some(Encoding::Utf8));
        assert_eq!(c("text/html; CHARSET = 'big5' ; x"), Some(Encoding::Big5));
        assert_eq!(c("charsetx; charset=gbk"), Some(Encoding::Gbk));
        assert_eq!(c("charset=\"gbk"), None); // unmatched quote
        assert_eq!(c("text/html"), None);
        assert_eq!(c("charset="), None);

        assert_eq!(prescan(b"<?xml version=\"1.0\" encoding=\"ISO-8859-2\"?><html>"), Some(Encoding::Iso8859_2));
        assert_eq!(prescan(b"<?xml version='1.0' encoding = 'utf-16'?>"), Some(Encoding::Utf8));
        // Without an encoding the scan goes on; only a declaration at the
        // start counts.
        assert_eq!(prescan(b"<?xml version=\"1.0\"?><meta charset=gbk>"), Some(Encoding::Gbk));
        assert_eq!(prescan(b" <?xml encoding=\"big5\"?>"), None);
        assert_eq!(prescan(b"<?xml version=\"1.0\"?><p encoding=\"big5\">"), None);
        assert_eq!(prescan(b"<\0?\0x\0m\0l\0"), Some(Encoding::Utf16Le));
        assert_eq!(prescan(b"\0<\0?\0x\0m\0l"), Some(Encoding::Utf16Be));
    }

    #[test]
    fn decoding() {
        assert_eq!(decode(b"\xEF\xBB\xBFa\xC3\xA4", Encoding::Windows1252).as_deref(), Some("a\u{e4}"));
        assert_eq!(decode(b"a\xFFb", Encoding::Utf8).as_deref(), Some("a\u{FFFD}b"));
        assert_eq!(decode(b"\x80\x9F\xE4 \x81", Encoding::Windows1252).as_deref(), Some("\u{20AC}\u{178}\u{e4} \u{81}"));
        assert_eq!(decode(b"a\0\x3D\xD8\0\xDE", Encoding::Utf16Le).as_deref(), Some("a\u{1F600}"));
        assert_eq!(decode(b"\0a\xD8\x3D", Encoding::Utf16Be).as_deref(), Some("a\u{FFFD}"));
        assert_eq!(decode(b"\0a\0", Encoding::Utf16Be).as_deref(), Some("a\u{FFFD}"));
        assert_eq!(decode(b"\xFE\xFF\0a", Encoding::Utf8).as_deref(), Some("a"));
        assert_eq!(decode(b"a\x80\xFF", Encoding::XUserDefined).as_deref(), Some("a\u{F780}\u{F7FF}"));
        assert_eq!(decode(b"abc", Encoding::Replacement).as_deref(), Some("\u{FFFD}"));
        assert_eq!(decode(b"", Encoding::Replacement).as_deref(), Some(""));
        assert_eq!(decode(b"abc", Encoding::ShiftJis), None);

        let (text, enc) = decode_html(b"<meta charset=windows-1252><p>\x93hi\x94", None);
        assert_eq!((text.as_str(), enc), ("<meta charset=windows-1252><p>\u{201C}hi\u{201D}", Encoding::Windows1252));
        let (text, enc) = decode_html(b"<meta charset=shift_jis><p>x", None);
        assert_eq!((text.as_str(), enc), ("<meta charset=shift_jis><p>x", Encoding::Utf8));
        let (text, enc) = decode_html(b"\xFF\xFEh\0i\0", Some("utf-8"));
        assert_eq!((text.as_str(), enc), ("hi", Encoding::Utf16Le));
    }
}
