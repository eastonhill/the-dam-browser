//! Where a line may break inside a run of text with no spaces: a small
//! part of Unicode's line breaking algorithm (UAX #14) that matters most —
//! between ideographs, kana and hangul, never after opening or before
//! closing punctuation — plus `word-break` and `line-break: anywhere`.

/// The classes of UAX #14 that tell breaks apart here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Class {
    /// Ideographs, kana, hangul, fullwidth letters and emoji: a line may
    /// break before and after each.
    Ideographic,
    /// Opening punctuation: never a break after it.
    Open,
    /// Closing punctuation, `!` and `?`, small kana, iteration marks and
    /// the like: never a break before it.
    Close,
    /// A hyphen or dash: a break may follow it between letters.
    Hyphen,
    /// A combining mark: stays with its base character even under `line-break: anywhere`.
    Mark,
    /// A joiner or non-breaking glue character (`GL`, `WJ`, `ZWJ`): keeps
    /// adjacent characters together unless overridden by `line-break: anywhere`.
    Glue,
    /// A space other than U+0020 (ideographic, en, em, ...): a break may
    /// follow it (UAX #14 BA).
    SpaceAfter,
    /// Everything else: letters and digits, which keep together.
    Other,
    /// Small kana and the prolonged sound mark (UAX #14 CJ): no break
    /// before them only with `line-break: strict`.
    SmallKana,
    /// Iteration marks: a break before them only with `line-break: loose`.
    IterationMark,
    /// Centred punctuation: a break before it only with `line-break:
    /// loose` in Japanese or Chinese.
    CentredPunctuation,
    /// The CJK hyphens U+301C and U+30A0: no break before them only with
    /// `line-break: strict`.
    CjkHyphen,
    /// Wide or ambiguous prefixes (PR): no break before them in Japanese
    /// or Chinese, unless `line-break: loose`.
    Prefix,
    /// Wide or ambiguous postfixes (PO): a break before them only with
    /// `line-break: loose` in Japanese or Chinese.
    Postfix,
    /// Inseparables (IN): a break before them only with `line-break: loose`.
    Inseparable,
}

/// `line-break`, apart from `anywhere` (CSS Text 3 §5.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Strictness {
    Normal,
    Loose,
    Strict,
    /// `normal` and `loose` for content in Japanese or Chinese, which
    /// allow more breaks.
    CjkNormal,
    CjkLoose,
    CjkStrict,
}

pub(crate) fn class(c: char) -> Class {
    let u = c as u32;
    match u {
        0x3041 | 0x3043 | 0x3045 | 0x3047 | 0x3049 | 0x3063 | 0x3083 | 0x3085 | 0x3087 | 0x308E | 0x3095 | 0x3096 | 0x30A1 | 0x30A3
        | 0x30A5 | 0x30A7 | 0x30A9 | 0x30C3 | 0x30E3 | 0x30E5 | 0x30E7 | 0x30EE | 0x30F5 | 0x30F6 | 0x30FC | 0x31F0..=0x31FF | 0xFF67..=0xFF70
        | 0x1B132 | 0x1B150..=0x1B152 | 0x1B155 | 0x1B164..=0x1B167 => return Class::SmallKana,
        0x3005 | 0x303B | 0x309D | 0x309E | 0x30FD | 0x30FE => return Class::IterationMark,
        0x30FB | 0xFF1A | 0xFF1B | 0xFF65 | 0x203C | 0x2047..=0x2049 | 0xFF01 | 0xFF1F => return Class::CentredPunctuation,
        0x301C | 0x30A0 => return Class::CjkHyphen,
        // PR and PO with East Asian Width A, F or W.
        0xB1 | 0x20AC | 0x2116 | 0xFE69 | 0xFF04 | 0xFFE1 | 0xFFE5 | 0xFFE6 => return Class::Prefix,
        0xB0 | 0x2030 | 0x2032 | 0x2033 | 0x2035 | 0x2103 | 0x2109 | 0xFE6A | 0xFF05 | 0xFFE0 => return Class::Postfix,
        // IN.
        0x2024..=0x2026 | 0x22EF | 0xFE19 => return Class::Inseparable,
        _ => {}
    }
    match c {
        _ if is_open(u) => Class::Open,
        _ if is_close(u) => Class::Close,
        // Exclamation and question marks, separators: never first on a line (EX, IS).
        '!' | '?' | ',' | '.' | ':' | ';' | '\u{37e}' | '\u{589}' | '\u{60c}' | '\u{60d}' | '\u{61b}' | '\u{61d}'..='\u{61f}' | '\u{6d4}' | '\u{7f8}' | '\u{7f9}'
        | '\u{f0d}'..='\u{f11}' | '\u{f14}' | '\u{1802}' | '\u{1803}' | '\u{1808}' | '\u{1809}' | '\u{1944}' | '\u{1945}' | '\u{2044}' | '\u{2762}' | '\u{2763}'
        | '\u{2cf9}' | '\u{2cfe}' | '\u{2e2e}' | '\u{fe10}' | '\u{fe13}'..='\u{fe16}' | '\u{fe56}' | '\u{fe57}' | '\u{ff01}' | '\u{ff1f}' => Class::Close,
        _ if is_nonstarter(u) => Class::Close,
        '-' | '\u{2010}' | '\u{2012}' | '\u{2013}' | '\u{2014}' => Class::Hyphen,
        '\u{3000}' | '\u{1680}' | '\u{2000}'..='\u{2006}' | '\u{2008}'..='\u{200a}' | '\u{205f}' => Class::SpaceAfter,
        _ if is_break_after(u) => Class::SpaceAfter,
        '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}' | '\u{a0}' | '\u{202f}' | '\u{2007}' | '\u{2011}' => Class::Glue,
        _ if is_mark(u) => Class::Mark,
        _ if is_ideographic(u) => Class::Ideographic,
        _ => Class::Other,
    }
}

/// Characters that keep an adjacent atomic inline on their line: the GL,
/// WJ and ZWJ classes and joiners, but not U+00A0 (CSS Text 3 §5.1: for
/// Web compatibility a line may break between a no-break space and an
/// atomic inline).
pub(crate) fn glues_atomic(c: char) -> bool {
    matches!(c, '\u{202f}' | '\u{2060}' | '\u{200d}' | '\u{feff}' | '\u{180e}' | '\u{34f}' | '\u{2007}' | '\u{2011}' | '\u{f08}' | '\u{f0c}' | '\u{f12}' | '\u{35c}'..='\u{362}')
}

/// East Asian Wide, Fullwidth or Halfwidth, and not Hangul: the
/// characters around a newline that make it go (CSS Text 3 §4.1.3).
pub(crate) fn is_east_asian_wide(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x303E | 0x3041..=0x312F | 0x3190..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F | 0xFF00..=0xFF9F | 0xFFE0..=0xFFEF | 0x20000..=0x3FFFD
    )
}

/// Unicode's space separators (Zs) other than U+0020 and the no-break ones.
pub(crate) fn is_space_separator(c: char) -> bool {
    matches!(c, '\u{1680}' | '\u{2000}'..='\u{2006}' | '\u{2008}'..='\u{200a}' | '\u{205f}' | '\u{3000}')
}

/// UAX #14 OP: opening punctuation (LineBreak.txt).
fn is_open(u: u32) -> bool {
    matches!(u,
        0x28 | 0x5B | 0x7B | 0xA1 | 0xBF | 0xF3A | 0xF3C | 0x169B | 0x201A | 0x201E | 0x2018 | 0x201C | 0xAB | 0x2045 | 0x207D | 0x208D
        | 0x2308 | 0x230A | 0x2329 | 0x2768 | 0x276A | 0x276C | 0x276E | 0x2770 | 0x2772 | 0x2774 | 0x27C5 | 0x27E6 | 0x27E8 | 0x27EA
        | 0x27EC | 0x27EE | 0x2983 | 0x2985 | 0x2987 | 0x2989 | 0x298B | 0x298D | 0x298F | 0x2991 | 0x2993 | 0x2995 | 0x2997 | 0x29D8
        | 0x29DA | 0x29FC | 0x2E18 | 0x2E22 | 0x2E24 | 0x2E26 | 0x2E28 | 0x2E42 | 0x2E55 | 0x2E57 | 0x2E59 | 0x2E5B | 0x3008 | 0x300A
        | 0x300C | 0x300E | 0x3010 | 0x3014 | 0x3016 | 0x3018 | 0x301A | 0x301D | 0xFD3F | 0xFE17 | 0xFE35 | 0xFE37 | 0xFE39 | 0xFE3B
        | 0xFE3D | 0xFE3F | 0xFE41 | 0xFE43 | 0xFE47 | 0xFE59 | 0xFE5B | 0xFE5D | 0xFF08 | 0xFF3B | 0xFF5B | 0xFF5F | 0xFF62
        | 0x13258..=0x1325A | 0x13286 | 0x13288 | 0x13379 | 0x145CE | 0x1E95E | 0x1E95F
    )
}

/// UAX #14 CL and CP: closing punctuation (LineBreak.txt), with the
/// closing quotation marks.
fn is_close(u: u32) -> bool {
    matches!(u,
        0x29 | 0x5D | 0x7D | 0xBB | 0x2019 | 0x201D | 0xF3B | 0xF3D | 0x169C | 0x2046 | 0x207E | 0x208E | 0x2309 | 0x230B | 0x232A
        | 0x2769 | 0x276B | 0x276D | 0x276F | 0x2771 | 0x2773 | 0x2775 | 0x27C6 | 0x27E7 | 0x27E9 | 0x27EB | 0x27ED | 0x27EF | 0x2984
        | 0x2986 | 0x2988 | 0x298A | 0x298C | 0x298E | 0x2990 | 0x2992 | 0x2994 | 0x2996 | 0x2998 | 0x29D9 | 0x29DB | 0x29FD | 0x2E23
        | 0x2E25 | 0x2E27 | 0x2E29 | 0x2E56 | 0x2E58 | 0x2E5A | 0x2E5C | 0x3001 | 0x3002 | 0x3009 | 0x300B | 0x300D | 0x300F | 0x3011
        | 0x3015 | 0x3017 | 0x3019 | 0x301B | 0x301E | 0x301F | 0xFD3E | 0xFE11 | 0xFE12 | 0xFE18 | 0xFE36 | 0xFE38 | 0xFE3A | 0xFE3C
        | 0xFE3E | 0xFE40 | 0xFE42 | 0xFE44 | 0xFE48 | 0xFE50 | 0xFE52 | 0xFE5A | 0xFE5C | 0xFE5E | 0xFF09 | 0xFF0C | 0xFF0E | 0xFF3D
        | 0xFF5D | 0xFF60 | 0xFF61 | 0xFF63 | 0xFF64 | 0x1325B..=0x1325D | 0x13282 | 0x13287 | 0x13289 | 0x1337A | 0x1337B | 0x145CF
    )
}

/// UAX #14 NS and CJ: non-starters (small kana, iteration marks, the
/// prolonged sound mark and the like), which CSS `line-break: normal`
/// keeps from starting a line.
fn is_nonstarter(u: u32) -> bool {
    matches!(u,
        0x17D6 | 0x203C | 0x203D | 0x2047..=0x2049 | 0x3005 | 0x301C | 0x303B | 0x303C | 0x309B..=0x309E | 0x30A0 | 0x30FB | 0x30FD | 0x30FE
        | 0xA015 | 0xFE54 | 0xFE55 | 0xFF1A | 0xFF1B | 0xFF65 | 0xFF9E | 0xFF9F | 0x16FE0..=0x16FE3 | 0x1F679..=0x1F67B
        // CJ: small kana and the prolonged sound mark.
        | 0x3041 | 0x3043 | 0x3045 | 0x3047 | 0x3049 | 0x3063 | 0x3083 | 0x3085 | 0x3087 | 0x308E | 0x3095 | 0x3096 | 0x30A1 | 0x30A3
        | 0x30A5 | 0x30A7 | 0x30A9 | 0x30C3 | 0x30E3 | 0x30E5 | 0x30E7 | 0x30EE | 0x30F5 | 0x30F6 | 0x30FC | 0x31F0..=0x31FF | 0xFF67..=0xFF70
        | 0x1B132 | 0x1B150..=0x1B152 | 0x1B155 | 0x1B164..=0x1B167
    )
}

/// The rest of UAX #14's BA class (break after): dandas, word separators
/// and other punctuation that ends a word.
fn is_break_after(u: u32) -> bool {
    matches!(u,
        0x007C | 0x058A | 0x05BE | 0x0964..=0x0965 | 0x0E5A..=0x0E5B | 0x0F0B | 0x0F34 | 0x0F7F | 0x0F85 | 0x0FBE..=0x0FBF | 0x0FD2
        | 0x104A..=0x104B | 0x1361 | 0x1400 | 0x16EB..=0x16ED | 0x1735..=0x1736 | 0x17D4..=0x17D5 | 0x17D8 | 0x17DA | 0x1804..=0x1805
        | 0x1B5A..=0x1B5B | 0x1B5D..=0x1B60 | 0x1C3B..=0x1C3F | 0x1C7E..=0x1C7F | 0x2027 | 0x2056 | 0x2058..=0x205B | 0x205D..=0x205E
        | 0x2CFA..=0x2CFC | 0x2CFF | 0x2D70 | 0x2E0E..=0x2E15 | 0x2E17 | 0x2E19 | 0x2E2A..=0x2E2D | 0x2E30..=0x2E31 | 0x2E33..=0x2E34
        | 0x2E3C..=0x2E3E | 0x2E40..=0x2E41 | 0x2E43..=0x2E4A | 0x2E4C | 0x2E4E..=0x2E4F | 0xA4FE..=0xA4FF | 0xA60D | 0xA60F
        | 0xA6F3..=0xA6F7 | 0xA8CE..=0xA8CF | 0xA92E..=0xA92F | 0xA9C7..=0xA9C9 | 0xAA5D..=0xAA5F | 0xAAF0..=0xAAF1 | 0xABEB
        | 0x10100..=0x10102 | 0x1039F | 0x103D0 | 0x1056F | 0x10857 | 0x1091F | 0x10A50..=0x10A57 | 0x10AF0..=0x10AF5
        | 0x10B39..=0x10B3F | 0x11047..=0x11048 | 0x110BE..=0x110C1 | 0x11140..=0x11143 | 0x111C5..=0x111C6 | 0x111C8
        | 0x111DD..=0x111DF | 0x11238..=0x11239 | 0x1123B..=0x1123C | 0x112A9 | 0x1144B..=0x1144E | 0x1145A..=0x1145B
        | 0x115C2..=0x115C3 | 0x115C9..=0x115D7 | 0x11641..=0x11642 | 0x1173C..=0x1173E | 0x11C41..=0x11C45 | 0x12470..=0x12474
        | 0x16A6E..=0x16A6F | 0x16AF5 | 0x16B37..=0x16B39 | 0x16B44 | 0x1BC9F | 0x1DA87..=0x1DA8A
    )
}

fn is_mark(u: u32) -> bool {
    matches!(u, 0x300..=0x36f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff | 0xfe00..=0xfe0f | 0xfe20..=0xfe2f | 0x3099..=0x309a | 0xe0100..=0xe01ef | 0x1f3fb..=0x1f3ff)
}

fn is_ideographic(u: u32) -> bool {
    matches!(u,
        0x2e80..=0x2fff       // radicals, ideographic description
        | 0x3003..=0x3004
        | 0x3006..=0x3007
        | 0x3012..=0x3013
        | 0x3020..=0x3029
        | 0x3030..=0x303a
        | 0x303c..=0x303f
        | 0x3040..=0x309f     // hiragana (small ones are caught before)
        | 0x30a0..=0x30ff     // katakana
        | 0x3100..=0x31ff     // bopomofo, kanbun, katakana extensions
        | 0x3200..=0x33ff     // enclosed CJK, compatibility
        | 0x3400..=0x4dbf     // extension A
        | 0x4e00..=0x9fff     // unified ideographs
        | 0xa000..=0xa4cf     // yi
        | 0xac00..=0xd7af     // hangul syllables
        | 0xf900..=0xfaff     // compatibility ideographs
        | 0xfe30..=0xfe4f     // vertical forms
        | 0xff02..=0xff07
        | 0xff0a..=0xff0b
        | 0xff0d
        | 0xff0f..=0xff19
        | 0xff1c..=0xff1e
        | 0xff20..=0xff3a
        | 0xff3c
        | 0xff3e..=0xff5a
        | 0xff5c
        | 0xff5e
        | 0xffe0..=0xffe6
        | 0x1f000..=0x1faff   // mahjong, cards, emoji
        | 0x20000..=0x3fffd   // supplementary ideographs
    )
}

/// How `word-break` and `line-break` let lines break.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Normal,
    /// `word-break: break-all`: also between letters.
    BreakAll,
    /// `word-break: keep-all`: not between ideographs either.
    KeepAll,
    /// `line-break: anywhere`: between any two characters.
    Anywhere,
}

/// May a line break between `before` and `after` (neither a space)?
#[cfg(test)]
pub(crate) fn may_break(before: char, after: char, mode: Mode) -> bool {
    may_break_in(before, after, mode, Strictness::Normal)
}

/// The same, under a `line-break` value.
pub(crate) fn may_break_in(before: char, after: char, mode: Mode, strictness: Strictness) -> bool {
    use Strictness::*;
    let (a, b) = (class(before), class(after));
    // What the classes that depend on `line-break` act as (CSS Text 3 §5.3).
    let a = match a {
        Class::SmallKana | Class::IterationMark | Class::CentredPunctuation | Class::CjkHyphen => Class::Ideographic,
        Class::Prefix | Class::Postfix | Class::Inseparable => Class::Other,
        a => a,
    };
    let b = match (b, strictness) {
        (Class::SmallKana, Strict | CjkStrict) => Class::Close,
        (Class::SmallKana, _) => Class::Ideographic,
        (Class::IterationMark, Loose | CjkLoose) | (Class::CentredPunctuation, CjkLoose) | (Class::CjkHyphen, CjkNormal | CjkLoose) => Class::Ideographic,
        (Class::IterationMark | Class::CentredPunctuation | Class::CjkHyphen, _) => Class::Close,
        // UAX #14: ID ÷ PR, but not in Japanese or Chinese text.
        (Class::Prefix, CjkNormal | CjkStrict) => Class::Close,
        (Class::Prefix, _) => Class::Other,
        (Class::Postfix, CjkLoose) | (Class::Inseparable, Loose | CjkLoose) => Class::Other,
        (Class::Postfix | Class::Inseparable, _) => Class::Close,
        (b, _) => b,
    };
    // Combining marks stay with their base character even under `line-break: anywhere`.
    if b == Class::Mark {
        return false;
    }
    if mode == Mode::Anywhere {
        return true;
    }
    if b == Class::Glue || a == Class::Glue {
        return false;
    }
    if b == Class::Close || a == Class::Open {
        return false;
    }
    // LB21: no break before BA (dandas, Thai and Khmer signs, ...).
    if b == Class::SpaceAfter {
        return false;
    }
    if a == Class::SpaceAfter {
        return true;
    }
    match mode {
        // Not between letters or ideographs, but still after hyphens.
        Mode::KeepAll => a == Class::Hyphen && (before != '-' || after.is_alphabetic()),
        Mode::BreakAll => !matches!(b, Class::Hyphen),
        _ => {
            a == Class::Ideographic
                || b == Class::Ideographic
                // A hyphen between letters: break after it ("well-known").
                || a == Class::Hyphen && before != '-' || a == Class::Hyphen && after.is_alphabetic()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaks_between_ideographs_but_not_around_punctuation() {
        assert!(may_break('中', '文', Mode::Normal));
        assert!(may_break('中', '(', Mode::Normal));
        assert!(!may_break('(', '文', Mode::Normal));
        assert!(!may_break('中', '。', Mode::Normal));
        assert!(may_break('中', 'ー', Mode::Normal));
        assert!(!may_break_in('中', 'ー', Mode::Normal, Strictness::Strict));
        assert!(may_break('。', '中', Mode::Normal));
        assert!(!may_break('a', 'b', Mode::Normal));
        assert!(may_break('a', 'b', Mode::BreakAll));
        assert!(!may_break('中', '文', Mode::KeepAll));
        assert!(may_break('a', '.', Mode::Anywhere));
        assert!(may_break('-', 'k', Mode::Normal));
        assert!(!may_break('-', '1', Mode::Normal));
        assert!(!may_break('e', '\u{301}', Mode::Normal));
        // `line-break: anywhere` overrides GL/WJ/ZWJ but still keeps combining marks attached.
        assert!(!may_break('X', '\u{2060}', Mode::Normal));
        assert!(may_break('X', '\u{2060}', Mode::Anywhere));
        assert!(!may_break('X', '\u{202f}', Mode::Normal));
        assert!(may_break('X', '\u{202f}', Mode::Anywhere));
        assert!(!may_break('X', '\u{00a0}', Mode::Normal));
        assert!(may_break('X', '\u{00a0}', Mode::Anywhere));
        assert!(!may_break('e', '\u{301}', Mode::Anywhere));
    }
}
