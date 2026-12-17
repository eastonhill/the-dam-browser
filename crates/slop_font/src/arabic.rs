//! Cursive joining for Arabic, Syriac and N'Ko (The Unicode Standard,
//! chapter 9.2, "Arabic Cursive Joining", and the OpenType "Developing
//! fonts for the Arabic script" shaping model): each letter's joining type
//! from `ArabicShaping.txt`, the positional form (isolated, initial, medial
//! or final) it takes among its neighbours, and the Unicode presentation
//! forms used when a font has no `GSUB` forms of its own.

/// Joining_Type (ArabicShaping.txt).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Joining {
    /// Non-joining.
    U,
    /// Right-joining: joins the letter before it only.
    R,
    /// Dual-joining.
    D,
    /// Join-causing (tatweel, ZWJ): joins both sides, takes no form.
    C,
    /// Left-joining: joins the letter after it only (none in the blocks
    /// covered here; Phags-pa, Manichaean and others have them).
    #[allow(dead_code)]
    L,
    /// Transparent (marks): skipped when looking for neighbours.
    T,
}
use Joining::*;

/// Positional forms as glyph mask bits; the `GSUB` features of the same
/// names apply only to glyphs carrying their bit.
pub(crate) const ISOL: u8 = 1;
pub(crate) const FINA: u8 = 2;
pub(crate) const MEDI: u8 = 4;
pub(crate) const INIT: u8 = 8;

// Joining types of the Arabic (0600-06FF), Syriac (0700-074F), Arabic
// Supplement (0750-077F), Thaana marks, N'Ko (07C0-07FF), Syriac
// Supplement (0860-086F) and Arabic Extended-A/B (0870-08FF) blocks, from
// ArabicShaping.txt with Mn/Me/Cf characters as T. Unlisted characters in
// these blocks (digits, punctuation, hamza 0621, the number signs) are U.
const JOINING: [(u32, u32, Joining); 94] = [
    (0x0610, 0x061A, T), (0x061C, 0x061C, T), (0x0620, 0x0620, D), (0x0622, 0x0625, R), (0x0626, 0x0626, D),
    (0x0627, 0x0627, R), (0x0628, 0x0628, D), (0x0629, 0x0629, R), (0x062A, 0x062E, D), (0x062F, 0x0632, R),
    (0x0633, 0x063F, D), (0x0640, 0x0640, C), (0x0641, 0x0647, D), (0x0648, 0x0648, R), (0x0649, 0x064A, D),
    (0x064B, 0x065F, T), (0x066E, 0x066F, D), (0x0670, 0x0670, T), (0x0671, 0x0673, R), (0x0675, 0x0677, R),
    (0x0678, 0x0687, D), (0x0688, 0x0699, R), (0x069A, 0x06BF, D), (0x06C0, 0x06C0, R), (0x06C1, 0x06C2, D),
    (0x06C3, 0x06CB, R), (0x06CC, 0x06CC, D), (0x06CD, 0x06CD, R), (0x06CE, 0x06CE, D), (0x06CF, 0x06CF, R),
    (0x06D0, 0x06D1, D), (0x06D2, 0x06D3, R), (0x06D5, 0x06D5, R), (0x06D6, 0x06DC, T), (0x06DF, 0x06E4, T),
    (0x06E7, 0x06E8, T), (0x06EA, 0x06ED, T), (0x06EE, 0x06EF, R), (0x06FA, 0x06FC, D), (0x06FF, 0x06FF, D),
    (0x070F, 0x070F, T), (0x0710, 0x0710, R), (0x0711, 0x0711, T), (0x0712, 0x0714, D), (0x0715, 0x0719, R),
    (0x071A, 0x071D, D), (0x071E, 0x071E, R), (0x071F, 0x0727, D), (0x0728, 0x0728, R), (0x0729, 0x0729, D),
    (0x072A, 0x072A, R), (0x072B, 0x072B, D), (0x072C, 0x072C, R), (0x072D, 0x072E, D), (0x072F, 0x072F, R),
    (0x0730, 0x074A, T), (0x074D, 0x074D, R), (0x074E, 0x0758, D), (0x0759, 0x075B, R), (0x075C, 0x076A, D),
    (0x076B, 0x076C, R), (0x076D, 0x0770, D), (0x0771, 0x0771, R), (0x0772, 0x0772, D), (0x0773, 0x0774, R),
    (0x0775, 0x0777, D), (0x0778, 0x0779, R), (0x077A, 0x077F, D), (0x07A6, 0x07B0, T), (0x07CA, 0x07EA, D),
    (0x07EB, 0x07F3, T), (0x07FA, 0x07FA, C), (0x07FD, 0x07FD, T), (0x0860, 0x0860, D), (0x0862, 0x0865, D),
    (0x0867, 0x0867, R), (0x0868, 0x0868, D), (0x0869, 0x086A, R), (0x0870, 0x0882, R), (0x0883, 0x0885, C),
    (0x0886, 0x0886, D), (0x0889, 0x088D, D), (0x088E, 0x088E, R), (0x0897, 0x089F, T), (0x08A0, 0x08A9, D),
    (0x08AA, 0x08AC, R), (0x08AE, 0x08AE, R), (0x08AF, 0x08B0, D), (0x08B1, 0x08B2, R), (0x08B3, 0x08B8, D),
    (0x08B9, 0x08B9, R), (0x08BA, 0x08C8, D), (0x08CA, 0x08E1, T), (0x08E3, 0x08FF, T),
];

/// The presentation forms (Arabic Presentation Forms-A and -B, from the
/// `<isolated>`, `<final>`, `<initial>` and `<medial>` decompositions in
/// UnicodeData.txt): letter, then its isolated, final, initial and medial
/// forms, 0 where there is none.
const PRESENTATION: [(u16, u16, u16, u16, u16); 76] = [
    (0x0621, 0xFE80, 0x0000, 0x0000, 0x0000), (0x0622, 0xFE81, 0xFE82, 0x0000, 0x0000),
    (0x0623, 0xFE83, 0xFE84, 0x0000, 0x0000), (0x0624, 0xFE85, 0xFE86, 0x0000, 0x0000),
    (0x0625, 0xFE87, 0xFE88, 0x0000, 0x0000), (0x0626, 0xFE89, 0xFE8A, 0xFE8B, 0xFE8C),
    (0x0627, 0xFE8D, 0xFE8E, 0x0000, 0x0000), (0x0628, 0xFE8F, 0xFE90, 0xFE91, 0xFE92),
    (0x0629, 0xFE93, 0xFE94, 0x0000, 0x0000), (0x062A, 0xFE95, 0xFE96, 0xFE97, 0xFE98),
    (0x062B, 0xFE99, 0xFE9A, 0xFE9B, 0xFE9C), (0x062C, 0xFE9D, 0xFE9E, 0xFE9F, 0xFEA0),
    (0x062D, 0xFEA1, 0xFEA2, 0xFEA3, 0xFEA4), (0x062E, 0xFEA5, 0xFEA6, 0xFEA7, 0xFEA8),
    (0x062F, 0xFEA9, 0xFEAA, 0x0000, 0x0000), (0x0630, 0xFEAB, 0xFEAC, 0x0000, 0x0000),
    (0x0631, 0xFEAD, 0xFEAE, 0x0000, 0x0000), (0x0632, 0xFEAF, 0xFEB0, 0x0000, 0x0000),
    (0x0633, 0xFEB1, 0xFEB2, 0xFEB3, 0xFEB4), (0x0634, 0xFEB5, 0xFEB6, 0xFEB7, 0xFEB8),
    (0x0635, 0xFEB9, 0xFEBA, 0xFEBB, 0xFEBC), (0x0636, 0xFEBD, 0xFEBE, 0xFEBF, 0xFEC0),
    (0x0637, 0xFEC1, 0xFEC2, 0xFEC3, 0xFEC4), (0x0638, 0xFEC5, 0xFEC6, 0xFEC7, 0xFEC8),
    (0x0639, 0xFEC9, 0xFECA, 0xFECB, 0xFECC), (0x063A, 0xFECD, 0xFECE, 0xFECF, 0xFED0),
    (0x0641, 0xFED1, 0xFED2, 0xFED3, 0xFED4), (0x0642, 0xFED5, 0xFED6, 0xFED7, 0xFED8),
    (0x0643, 0xFED9, 0xFEDA, 0xFEDB, 0xFEDC), (0x0644, 0xFEDD, 0xFEDE, 0xFEDF, 0xFEE0),
    (0x0645, 0xFEE1, 0xFEE2, 0xFEE3, 0xFEE4), (0x0646, 0xFEE5, 0xFEE6, 0xFEE7, 0xFEE8),
    (0x0647, 0xFEE9, 0xFEEA, 0xFEEB, 0xFEEC), (0x0648, 0xFEED, 0xFEEE, 0x0000, 0x0000),
    (0x0649, 0xFEEF, 0xFEF0, 0xFBE8, 0xFBE9), (0x064A, 0xFEF1, 0xFEF2, 0xFEF3, 0xFEF4),
    (0x0671, 0xFB50, 0xFB51, 0x0000, 0x0000), (0x0677, 0xFBDD, 0x0000, 0x0000, 0x0000),
    (0x0679, 0xFB66, 0xFB67, 0xFB68, 0xFB69), (0x067A, 0xFB5E, 0xFB5F, 0xFB60, 0xFB61),
    (0x067B, 0xFB52, 0xFB53, 0xFB54, 0xFB55), (0x067E, 0xFB56, 0xFB57, 0xFB58, 0xFB59),
    (0x067F, 0xFB62, 0xFB63, 0xFB64, 0xFB65), (0x0680, 0xFB5A, 0xFB5B, 0xFB5C, 0xFB5D),
    (0x0683, 0xFB76, 0xFB77, 0xFB78, 0xFB79), (0x0684, 0xFB72, 0xFB73, 0xFB74, 0xFB75),
    (0x0686, 0xFB7A, 0xFB7B, 0xFB7C, 0xFB7D), (0x0687, 0xFB7E, 0xFB7F, 0xFB80, 0xFB81),
    (0x0688, 0xFB88, 0xFB89, 0x0000, 0x0000), (0x068C, 0xFB84, 0xFB85, 0x0000, 0x0000),
    (0x068D, 0xFB82, 0xFB83, 0x0000, 0x0000), (0x068E, 0xFB86, 0xFB87, 0x0000, 0x0000),
    (0x0691, 0xFB8C, 0xFB8D, 0x0000, 0x0000), (0x0698, 0xFB8A, 0xFB8B, 0x0000, 0x0000),
    (0x06A4, 0xFB6A, 0xFB6B, 0xFB6C, 0xFB6D), (0x06A6, 0xFB6E, 0xFB6F, 0xFB70, 0xFB71),
    (0x06A9, 0xFB8E, 0xFB8F, 0xFB90, 0xFB91), (0x06AD, 0xFBD3, 0xFBD4, 0xFBD5, 0xFBD6),
    (0x06AF, 0xFB92, 0xFB93, 0xFB94, 0xFB95), (0x06B1, 0xFB9A, 0xFB9B, 0xFB9C, 0xFB9D),
    (0x06B3, 0xFB96, 0xFB97, 0xFB98, 0xFB99), (0x06BA, 0xFB9E, 0xFB9F, 0x0000, 0x0000),
    (0x06BB, 0xFBA0, 0xFBA1, 0xFBA2, 0xFBA3), (0x06BE, 0xFBAA, 0xFBAB, 0xFBAC, 0xFBAD),
    (0x06C0, 0xFBA4, 0xFBA5, 0x0000, 0x0000), (0x06C1, 0xFBA6, 0xFBA7, 0xFBA8, 0xFBA9),
    (0x06C5, 0xFBE0, 0xFBE1, 0x0000, 0x0000), (0x06C6, 0xFBD9, 0xFBDA, 0x0000, 0x0000),
    (0x06C7, 0xFBD7, 0xFBD8, 0x0000, 0x0000), (0x06C8, 0xFBDB, 0xFBDC, 0x0000, 0x0000),
    (0x06C9, 0xFBE2, 0xFBE3, 0x0000, 0x0000), (0x06CB, 0xFBDE, 0xFBDF, 0x0000, 0x0000),
    (0x06CC, 0xFBFC, 0xFBFD, 0xFBFE, 0xFBFF), (0x06D0, 0xFBE4, 0xFBE5, 0xFBE6, 0xFBE7),
    (0x06D2, 0xFBAE, 0xFBAF, 0x0000, 0x0000), (0x06D3, 0xFBB0, 0xFBB1, 0x0000, 0x0000),
];

/// The joining type of `c`.
pub(crate) fn joining(c: char) -> Joining {
    let u = c as u32;
    match u {
        0x200D => return C,
        0x200C => return U,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F => {
            return T;
        }
        0x00AD | 0x200B | 0x200E | 0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0xFEFF | 0xE0100..=0xE01EF => return T,
        0x0600..=0x08FF => {}
        _ => return U,
    }
    match JOINING.binary_search_by(|&(start, end, _)| {
        if end < u {
            std::cmp::Ordering::Less
        } else if start > u {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    }) {
        Ok(i) => JOINING[i].2,
        Err(_) => U,
    }
}

/// The OpenType script tag of a cursively joined script `c` belongs to.
pub(crate) fn script(c: char) -> Option<&'static [u8; 4]> {
    match c as u32 {
        0x0600..=0x06FF | 0x0750..=0x077F | 0x0870..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => Some(b"arab"),
        0x0700..=0x074F | 0x0860..=0x086F => Some(b"syrc"),
        0x07C0..=0x07FF => Some(b"nko "),
        _ => None,
    }
}

/// The positional form of each character of `chars` (0 for characters that
/// take none: non-joining, transparent and join-causing ones), by the rules
/// of chapter 9.2: transparent characters are skipped (R1), a character
/// joins on its right (the side of the preceding letter) when it is R, D or
/// C and the preceding one is D, L or C, and on its left when it is D, L or
/// C and the following one is D, R or C.
pub(crate) fn forms(chars: &[char]) -> Vec<u8> {
    let types: Vec<Joining> = chars.iter().map(|&c| joining(c)).collect();
    let mut out = vec![0u8; chars.len()];
    let mut prev: Option<Joining> = None;
    for i in 0..chars.len() {
        let t = types[i];
        if t == T {
            continue;
        }
        let next = types[i + 1..].iter().copied().find(|&n| n != T);
        let right = matches!(t, R | D | C) && matches!(prev, Some(D | L | C));
        let left = matches!(t, D | L | C) && matches!(next, Some(D | R | C));
        if matches!(t, R | D | L) {
            out[i] = match (right, left) {
                (true, true) => MEDI,
                (true, false) => FINA,
                (false, true) => INIT,
                (false, false) => ISOL,
            };
        }
        prev = Some(t);
    }
    out
}

/// The presentation form of `c` in the positional `form`, if Unicode has one.
pub(crate) fn presentation(c: char, form: u8) -> Option<char> {
    let u = u16::try_from(c as u32).ok()?;
    let i = PRESENTATION.binary_search_by_key(&u, |p| p.0).ok()?;
    let p = PRESENTATION[i];
    let f = match form {
        ISOL => p.1,
        FINA => p.2,
        INIT => p.3,
        MEDI => p.4,
        _ => 0,
    };
    (f != 0).then(|| char::from_u32(f as u32)).flatten()
}

/// The lam-alef ligature (U+FEF5..U+FEFC) for lam followed by `alef`, with
/// lam in `lam_form`: an initial lam gives the isolated ligature, a medial
/// one the final ligature.
pub(crate) fn lam_alef(alef: char, lam_form: u8) -> Option<char> {
    let base = match alef as u32 {
        0x0622 => 0xFEF5,
        0x0623 => 0xFEF7,
        0x0625 => 0xFEF9,
        0x0627 => 0xFEFB,
        _ => return None,
    };
    match lam_form {
        INIT => char::from_u32(base),
        MEDI => char::from_u32(base + 1),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joining_types() {
        assert_eq!(joining('\u{0628}'), D); // beh
        assert_eq!(joining('\u{0627}'), R); // alef
        assert_eq!(joining('\u{0621}'), U); // hamza
        assert_eq!(joining('\u{0640}'), C); // tatweel
        assert_eq!(joining('\u{064E}'), T); // fatha
        assert_eq!(joining('\u{200D}'), C);
        assert_eq!(joining('\u{200C}'), U);
        assert_eq!(joining('\u{0712}'), D); // Syriac beth
        assert_eq!(joining('\u{07CA}'), D); // N'Ko a
        assert_eq!(joining('a'), U);
        assert_eq!(joining('\u{0661}'), U); // Arabic-Indic one
    }

    #[test]
    fn positional_forms() {
        // مرحبا: meem init, reh fina, hah init, beh medi, alef fina.
        let chars: Vec<char> = "مرحبا".chars().collect();
        assert_eq!(forms(&chars), [INIT, FINA, INIT, MEDI, FINA]);
        // A mark between letters does not break the join.
        let chars: Vec<char> = "بَب".chars().collect();
        assert_eq!(forms(&chars), [INIT, 0, FINA]);
        // ZWNJ breaks it, ZWJ forces it.
        let chars: Vec<char> = "ب\u{200C}ب".chars().collect();
        assert_eq!(forms(&chars), [ISOL, 0, ISOL]);
        let chars: Vec<char> = "ب\u{200D}".chars().collect();
        assert_eq!(forms(&chars), [INIT, 0]);
        // Tatweel joins both sides.
        let chars: Vec<char> = "بـب".chars().collect();
        assert_eq!(forms(&chars), [INIT, 0, FINA]);
        let chars: Vec<char> = "ء ب".chars().collect();
        assert_eq!(forms(&chars), [0, 0, ISOL]);
    }

    #[test]
    fn presentation_forms() {
        assert_eq!(presentation('\u{0628}', INIT), Some('\u{FE91}'));
        assert_eq!(presentation('\u{0627}', FINA), Some('\u{FE8E}'));
        assert_eq!(presentation('\u{0627}', INIT), None);
        assert_eq!(presentation('\u{06CC}', MEDI), Some('\u{FBFF}'));
        assert_eq!(lam_alef('\u{0627}', MEDI), Some('\u{FEFC}'));
    }
}
