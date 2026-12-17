//! Character references: the named table lookup (spec section 13.2.5.78) and
//! the numeric fix-ups (13.2.5.84).
//!
//! All 2,231 names of the spec are known; the table itself lives in the
//! generated `entities_table.rs`.

use crate::entities_table::NAMED;

/// The longest name in the table (`CounterClockwiseContourIntegral;`).
#[cfg(test)]
pub const MAX_NAME_LEN: usize = 32;

/// "Consume the maximum number of characters possible, where the consumed
/// characters are one of the identifiers in the first column of the named
/// character references table."
///
/// `input` starts right after the `&`. Returns the number of bytes
/// matched and the replacement text. `&notit;` matches `not` (3), `&notin;`
/// matches `notin;` (6).
pub fn longest_match(input: &[u8]) -> Option<(usize, &'static str)> {
    // The table is sorted, so the entries sharing the prefix read so far are
    // always one contiguous range, narrowed with each further byte.
    let (mut lo, mut hi) = (0, NAMED.len());
    let mut best = None;
    for (i, &b) in input.iter().enumerate() {
        if !b.is_ascii() {
            break;
        }
        lo += NAMED[lo..hi].partition_point(|(name, _)| name.as_bytes().get(i).is_none_or(|&x| x < b));
        hi = lo + NAMED[lo..hi].partition_point(|(name, _)| name.as_bytes().get(i) == Some(&b));
        if lo == hi {
            break;
        }
        // A name that ends here sorts before every longer one.
        if NAMED[lo].0.len() == i + 1 {
            best = Some((i + 1, NAMED[lo].1));
        }
    }
    best
}

/// The text of the named character reference `name` (without `&` and
/// `;`), for XML documents with an XHTML doctype, which know these names.
pub fn exact(name: &str) -> Option<&'static str> {
    let key = format!("{name};");
    NAMED.binary_search_by(|(n, _)| n.as_bytes().cmp(key.as_bytes())).ok().map(|i| NAMED[i].1)
}

/// The numeric character reference end state: map the number written in the
/// document to the character it produces.
pub fn numeric(code: u32) -> char {
    /// Windows-1252 for the C1 control range, U+0080..=U+009F. Zero means
    /// "not remapped".
    const C1: [u32; 32] = [
        0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0, 0x017D,
        0, 0, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0,
        0x017E, 0x0178,
    ];
    let code = match code {
        // null-character-reference
        0 => 0xFFFD,
        // character-reference-outside-unicode-range
        0x11_0000.. => 0xFFFD,
        // surrogate-character-reference
        0xD800..=0xDFFF => 0xFFFD,
        // control-character-reference, with the Windows-1252 table
        0x80..=0x9F if C1[(code - 0x80) as usize] != 0 => C1[(code - 0x80) as usize],
        // Noncharacters and other controls are errors but stay as they are.
        c => c,
    };
    char::from_u32(code).unwrap_or('\u{FFFD}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(s: &str) -> Option<(usize, &'static str)> {
        longest_match(s.as_bytes())
    }

    #[test]
    fn table_is_sorted_and_complete() {
        assert_eq!(NAMED.len(), 2231);
        assert!(NAMED.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(NAMED.iter().map(|(n, _)| n.len()).max(), Some(MAX_NAME_LEN));
        // Every entry finds itself.
        for (name, value) in NAMED.iter() {
            assert_eq!(lookup(name), Some((name.len(), *value)), "{name}");
        }
    }

    #[test]
    fn longest_match_wins() {
        assert_eq!(lookup("notit;"), Some((3, "\u{AC}")));
        assert_eq!(lookup("notin;"), Some((6, "\u{2209}")));
        assert_eq!(lookup("amp"), Some((3, "&")));
        assert_eq!(lookup("ampx"), Some((3, "&")));
        assert_eq!(lookup("am"), None);
        assert_eq!(lookup(""), None);
        assert_eq!(lookup("zzz;"), None);
        // Two code points.
        assert_eq!(lookup("NotEqualTilde;"), Some((14, "\u{2242}\u{338}")));
        assert_eq!(lookup("CounterClockwiseContourIntegral;").map(|m| m.0), Some(32));
    }

    #[test]
    fn numeric_fixups() {
        assert_eq!(numeric(0x41), 'A');
        assert_eq!(numeric(0), '\u{FFFD}');
        assert_eq!(numeric(0x80), '\u{20AC}');
        assert_eq!(numeric(0x81), '\u{81}');
        assert_eq!(numeric(0x9F), '\u{178}');
        assert_eq!(numeric(0xD800), '\u{FFFD}');
        assert_eq!(numeric(0x110000), '\u{FFFD}');
        assert_eq!(numeric(0x10FFFF), '\u{10FFFF}');
    }
}
