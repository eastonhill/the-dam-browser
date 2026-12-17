//! The Unicode Bidirectional Algorithm (UAX #9, revision 46): embedding
//! levels for a paragraph of mixed left-to-right and right-to-left text
//! (rules P2-P3, X1-X10, W1-W7, N0-N2, I1-I2 and the paragraph part of L1),
//! and the visual reordering of a line (L2) with mirrored glyphs (L4).
//!
//! The character classes come from a compact table of ranges rather than
//! the full UnicodeData file: exact for Latin, Hebrew, Arabic, digits,
//! punctuation and the bidi controls, approximate elsewhere (letters are
//! `L`, other symbols `ON`).

/// Bidi_Class values (UAX #9, table 4).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Class {
    L,
    R,
    AL,
    EN,
    ES,
    ET,
    AN,
    CS,
    NSM,
    BN,
    B,
    S,
    WS,
    ON,
    LRE,
    LRO,
    RLE,
    RLO,
    PDF,
    LRI,
    RLI,
    FSI,
    PDI,
}
use Class::*;

/// The deepest explicit embedding level (BD2).
const MAX_DEPTH: u8 = 125;

/// The bidi class of a character.
pub(crate) fn class(c: char) -> Class {
    let u = c as u32;
    if u < 0x80 {
        return match c {
            '0'..='9' => EN,
            '+' | '-' => ES,
            '#' | '$' | '%' => ET,
            ',' | '.' | '/' | ':' => CS,
            '\n' | '\r' | '\x1c'..='\x1e' => B,
            '\t' | '\x0b' | '\x1f' => S,
            '\x0c' | ' ' => WS,
            '\0'..='\x08' | '\x0e'..='\x1b' | '\x7f' => BN,
            'a'..='z' | 'A'..='Z' => L,
            _ => ON,
        };
    }
    match u {
        0x85 => B,
        0x80..=0x9F | 0xAD => BN,
        0xA0 => CS,
        0xA2..=0xA5 | 0xB0 | 0xB1 => ET,
        0xB2 | 0xB3 | 0xB9 => EN,
        0xA1 | 0xA6..=0xA9 | 0xAB | 0xAC | 0xAE | 0xAF | 0xB4 | 0xB6..=0xB8 | 0xBB..=0xBF | 0xD7 | 0xF7 => ON,
        0x0300..=0x036F | 0x0483..=0x0489 => NSM,
        0x058F => ET,
        // Hebrew
        0x0591..=0x05BD | 0x05BF | 0x05C1 | 0x05C2 | 0x05C4 | 0x05C5 | 0x05C7 => NSM,
        0x0590..=0x05FF => R,
        // Arabic
        0x0600..=0x0605 | 0x0660..=0x0669 | 0x066B | 0x066C | 0x06DD | 0x0890 | 0x0891 | 0x08E2 => AN,
        0x0606 | 0x0607 | 0x060E | 0x060F | 0x06DE | 0x06E9 | 0x07F6..=0x07F9 => ON,
        0x0609 | 0x060A | 0x066A => ET,
        0x060C => CS,
        0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7 | 0x06E8 | 0x06EA..=0x06ED => NSM,
        0x06F0..=0x06F9 => EN,
        // Syriac, Thaana, NKo, Samaritan, Mandaic, Arabic extended
        0x0711 | 0x0730..=0x074A | 0x07A6..=0x07B0 | 0x07EB..=0x07F3 | 0x07FD | 0x0816..=0x082D | 0x0859..=0x085B => NSM,
        0x0898..=0x089F | 0x08CA..=0x08E1 | 0x08E3..=0x08FF => NSM,
        0x0600..=0x07BF | 0x0860..=0x08FF => AL,
        0x07C0..=0x085F => R,
        0x1680 | 0x2000..=0x200A | 0x2028 | 0x205F | 0x3000 => WS,
        0x180E | 0x200B..=0x200D | 0x2060..=0x2064 | 0x206A..=0x206F | 0xFEFF | 0xE0001 | 0xE0020..=0xE007F => BN,
        0x200E => L,
        0x200F => R,
        0x2029 => B,
        0x202A => LRE,
        0x202B => RLE,
        0x202C => PDF,
        0x202D => LRO,
        0x202E => RLO,
        0x2066 => LRI,
        0x2067 => RLI,
        0x2068 => FSI,
        0x2069 => PDI,
        0x202F | 0x2044 | 0xFE50 | 0xFE52 | 0xFE55 | 0xFF0C | 0xFF0E | 0xFF0F | 0xFF1A => CS,
        0x2030..=0x2034 | 0x20A0..=0x20CF | 0x2213 | 0xFE5F | 0xFE69 | 0xFE6A | 0xFF03..=0xFF05 | 0xFFE0 | 0xFFE1 | 0xFFE5 | 0xFFE6 => ET,
        0x2070 | 0x2074..=0x2079 | 0x2080..=0x2089 | 0xFF10..=0xFF19 | 0x1D7CE..=0x1D7FF | 0x1F100..=0x1F10A => EN,
        0x207A | 0x207B | 0x208A | 0x208B | 0x2212 | 0xFB29 | 0xFE62 | 0xFE63 | 0xFF0B | 0xFF0D => ES,
        0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0xFB1E => NSM,
        0xFB1D..=0xFB4F => R,
        0xFD3E | 0xFD3F => ON,
        0xFB50..=0xFDFF | 0xFE70..=0xFEFE => AL,
        0x10D30..=0x10D39 | 0x10E60..=0x10E7E => AN,
        0x1EE00..=0x1EEFF => AL,
        0x10800..=0x10FFF | 0x1E800..=0x1EFFF => R,
        _ if c.is_alphabetic() || c.is_numeric() => L,
        _ => ON,
    }
}

/// Whether any character in `text` could make a left-to-right paragraph
/// need the algorithm at all.
pub(crate) fn needs_bidi(text: impl IntoIterator<Item = char>) -> bool {
    text.into_iter().any(|c| c as u32 >= 0x0590 && matches!(class(c), R | AL | AN | RLE | RLO | RLI | FSI | LRE | LRO | LRI))
}

fn is_isolate_initiator(c: Class) -> bool {
    matches!(c, LRI | RLI | FSI)
}

/// The least level above `level` of the wanted parity (X2-X5).
fn next_level(level: u8, rtl: bool) -> u8 {
    if rtl { (level + 1) | 1 } else { (level + 2) & !1 }
}

/// BD9: for each isolate initiator the index of its matching PDI, and for
/// each matched PDI the index of its initiator.
fn match_isolates(classes: &[Class]) -> Vec<Option<usize>> {
    let mut matched = vec![None; classes.len()];
    let mut open = Vec::new();
    for (i, c) in classes.iter().enumerate() {
        match c {
            LRI | RLI | FSI => open.push(i),
            PDI => {
                if let Some(o) = open.pop() {
                    matched[o] = Some(i);
                    matched[i] = Some(o);
                }
            }
            _ => {}
        }
    }
    matched
}

/// P2-P3: whether the first strong character in `from..to`, skipping
/// isolates, is right-to-left; `None` when there is none.
fn first_strong(classes: &[Class], from: usize, to: usize, matched: &[Option<usize>]) -> Option<bool> {
    let mut i = from;
    while i < to {
        match classes[i] {
            L => return Some(false),
            R | AL => return Some(true),
            LRI | RLI | FSI => match matched[i] {
                Some(end) => i = end,
                None => return None,
            },
            _ => {}
        }
        i += 1;
    }
    None
}

/// Resolved embedding levels, one per character. `base` is the paragraph
/// level (0 for `ltr`, 1 for `rtl`), or `None` to take it from the first
/// strong character of each paragraph. Paragraph separators (class B) split
/// the text into paragraphs.
pub(crate) fn levels(text: &[char], base: Option<u8>) -> Vec<u8> {
    let classes: Vec<Class> = text.iter().map(|&c| class(c)).collect();
    let mut out = vec![0; text.len()];
    let mut start = 0;
    for i in 0..text.len() {
        if classes[i] == B {
            paragraph(&text[start..=i], &classes[start..=i], base, &mut out[start..=i]);
            start = i + 1;
        }
    }
    if start < text.len() {
        paragraph(&text[start..], &classes[start..], base, &mut out[start..]);
    }
    out
}

/// The levels of one paragraph.
fn paragraph(text: &[char], initial: &[Class], base: Option<u8>, levels: &mut [u8]) {
    let n = text.len();
    let matched = match_isolates(initial);
    let para = base.unwrap_or_else(|| first_strong(initial, 0, n, &matched).map_or(0, u8::from));
    let mut types = initial.to_vec();
    let mut removed = vec![false; n];

    // X1-X8: explicit embeddings, overrides and isolates.
    #[derive(Clone, Copy)]
    struct Entry {
        level: u8,
        over: Option<Class>,
        isolate: bool,
    }
    let mut stack = vec![Entry { level: para, over: None, isolate: false }];
    let (mut overflow_isolates, mut overflow_embeddings, mut valid_isolates) = (0usize, 0usize, 0usize);
    for i in 0..n {
        let top = *stack.last().unwrap();
        match initial[i] {
            RLE | LRE | RLO | LRO => {
                let level = next_level(top.level, matches!(initial[i], RLE | RLO));
                if level <= MAX_DEPTH && overflow_isolates == 0 && overflow_embeddings == 0 {
                    let over = match initial[i] {
                        RLO => Some(R),
                        LRO => Some(L),
                        _ => None,
                    };
                    stack.push(Entry { level, over, isolate: false });
                } else if overflow_isolates == 0 {
                    overflow_embeddings += 1;
                }
                levels[i] = top.level;
                removed[i] = true;
            }
            RLI | LRI | FSI => {
                levels[i] = top.level;
                if let Some(o) = top.over {
                    types[i] = o;
                }
                let rtl = match initial[i] {
                    RLI => true,
                    LRI => false,
                    _ => first_strong(initial, i + 1, matched[i].unwrap_or(n), &matched) == Some(true),
                };
                let level = next_level(top.level, rtl);
                if level <= MAX_DEPTH && overflow_isolates == 0 && overflow_embeddings == 0 {
                    valid_isolates += 1;
                    stack.push(Entry { level, over: None, isolate: true });
                } else {
                    overflow_isolates += 1;
                }
            }
            PDI => {
                if overflow_isolates > 0 {
                    overflow_isolates -= 1;
                } else if valid_isolates > 0 {
                    overflow_embeddings = 0;
                    while !stack.last().unwrap().isolate {
                        stack.pop();
                    }
                    stack.pop();
                    valid_isolates -= 1;
                }
                let top = *stack.last().unwrap();
                levels[i] = top.level;
                if let Some(o) = top.over {
                    types[i] = o;
                }
            }
            PDF => {
                if overflow_isolates > 0 {
                } else if overflow_embeddings > 0 {
                    overflow_embeddings -= 1;
                } else if !top.isolate && stack.len() >= 2 {
                    stack.pop();
                }
                levels[i] = top.level;
                removed[i] = true;
            }
            B => levels[i] = para,
            BN => {
                levels[i] = top.level;
                removed[i] = true;
            }
            _ => {
                levels[i] = top.level;
                if let Some(o) = top.over {
                    types[i] = o;
                }
            }
        }
    }

    // X9-X10: level runs of the remaining characters, chained across
    // isolates into isolating run sequences (BD13).
    let kept: Vec<usize> = (0..n).filter(|&i| !removed[i]).collect();
    let mut runs: Vec<Vec<usize>> = Vec::new();
    let mut run_of = vec![usize::MAX; n];
    for &i in &kept {
        match runs.last_mut() {
            Some(run) if levels[*run.last().unwrap()] == levels[i] => run.push(i),
            _ => runs.push(vec![i]),
        }
        run_of[i] = runs.len() - 1;
    }
    let mut sequences: Vec<Vec<usize>> = Vec::new();
    for r in 0..runs.len() {
        let first = runs[r][0];
        if initial[first] == PDI && matched[first].is_some() {
            continue; // continues the sequence of its initiator
        }
        let mut seq = runs[r].clone();
        loop {
            let last = *seq.last().unwrap();
            match matched[last].filter(|_| is_isolate_initiator(initial[last])) {
                Some(pdi) if run_of[pdi] != usize::MAX => seq.extend_from_slice(&runs[run_of[pdi]]),
                _ => break,
            }
        }
        sequences.push(seq);
    }
    let position: Vec<usize> = {
        let mut p = vec![usize::MAX; n];
        for (k, &i) in kept.iter().enumerate() {
            p[i] = k;
        }
        p
    };
    let direction = |level: u8| if level % 2 == 1 { R } else { L };
    for seq in &sequences {
        let level = levels[seq[0]];
        let before = position[seq[0]].checked_sub(1).map_or(para, |k| levels[kept[k]]);
        let last = *seq.last().unwrap();
        let after = if is_isolate_initiator(initial[last]) { para } else { kept.get(position[last] + 1).map_or(para, |&i| levels[i]) };
        let sos = direction(level.max(before));
        let eos = direction(level.max(after));
        let mut t: Vec<Class> = seq.iter().map(|&i| types[i]).collect();
        resolve_weak(&mut t, sos);
        let chars: Vec<char> = seq.iter().map(|&i| text[i]).collect();
        let original: Vec<Class> = seq.iter().map(|&i| initial[i]).collect();
        resolve_brackets(&mut t, &chars, &original, sos, direction(level));
        resolve_neutral(&mut t, sos, eos, direction(level));
        // I1-I2: implicit levels.
        for (k, &i) in seq.iter().enumerate() {
            let l = levels[i];
            levels[i] = match (l % 2 == 1, t[k]) {
                (false, R) => l + 1,
                (false, AN | EN) => l + 2,
                (true, L | EN | AN) => l + 1,
                _ => l,
            };
        }
    }

    // Removed characters take the level of what precedes them.
    let mut prev = para;
    for i in 0..n {
        if removed[i] {
            levels[i] = prev;
        }
        prev = levels[i];
    }
    // L1: separators, and whitespace before them or at the paragraph's
    // end, go back to the paragraph level.
    let mut trailing = true;
    for i in (0..n).rev() {
        match initial[i] {
            B | S => {
                levels[i] = para;
                trailing = true;
            }
            WS | LRI | RLI | FSI | PDI | BN | LRE | RLE | LRO | RLO | PDF if trailing => levels[i] = para,
            _ => trailing = false,
        }
    }
}

/// W1-W7 on one isolating run sequence.
fn resolve_weak(t: &mut [Class], sos: Class) {
    let n = t.len();
    // W1: non-spacing marks take the type of what precedes them.
    for k in 0..n {
        if t[k] == NSM {
            t[k] = match k.checked_sub(1).map(|p| t[p]) {
                None => sos,
                Some(LRI | RLI | FSI | PDI) => ON,
                Some(p) => p,
            };
        }
    }
    // W2-W3: European digits after Arabic letters are Arabic digits.
    let mut strong = sos;
    for c in t.iter_mut() {
        match *c {
            L | R | AL => strong = *c,
            EN if strong == AL => *c = AN,
            _ => {}
        }
    }
    for c in t.iter_mut() {
        if *c == AL {
            *c = R;
        }
    }
    // W4: a single separator between two numbers of the same kind.
    for k in 1..n.saturating_sub(1) {
        let (p, q) = (t[k - 1], t[k + 1]);
        if (t[k] == ES && p == EN && q == EN) || (t[k] == CS && p == q && matches!(p, EN | AN)) {
            t[k] = p;
        }
    }
    // W5: terminators next to European digits.
    let mut k = 0;
    while k < n {
        if t[k] == ET {
            let mut j = k;
            while j < n && t[j] == ET {
                j += 1;
            }
            if (k > 0 && t[k - 1] == EN) || (j < n && t[j] == EN) {
                t[k..j].fill(EN);
            }
            k = j;
        } else {
            k += 1;
        }
    }
    // W6: what is left of separators and terminators is neutral.
    for c in t.iter_mut() {
        if matches!(*c, ES | ET | CS) {
            *c = ON;
        }
    }
    // W7: European digits in left-to-right context are left-to-right.
    let mut strong = sos;
    for c in t.iter_mut() {
        match *c {
            L | R => strong = *c,
            EN if strong == L => *c = L,
            _ => {}
        }
    }
}

/// The closing bracket for an opening one (Bidi_Paired_Bracket).
fn closing_bracket(c: char) -> Option<char> {
    Some(match c {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '\u{2045}' => '\u{2046}',
        '\u{207D}' => '\u{207E}',
        '\u{208D}' => '\u{208E}',
        '\u{2329}' | '\u{3008}' => '\u{3009}',
        '\u{300A}' => '\u{300B}',
        '\u{300C}' => '\u{300D}',
        '\u{300E}' => '\u{300F}',
        '\u{3010}' => '\u{3011}',
        '\u{3014}' => '\u{3015}',
        '\u{FF08}' => '\u{FF09}',
        '\u{FF3B}' => '\u{FF3D}',
        '\u{FF5B}' => '\u{FF5D}',
        _ => return None,
    })
}

fn strong_of(c: Class) -> Option<Class> {
    match c {
        L => Some(L),
        R | AL | EN | AN => Some(R),
        _ => None,
    }
}

/// N0: paired brackets take the direction of their content or context.
fn resolve_brackets(t: &mut [Class], chars: &[char], original: &[Class], sos: Class, embedding: Class) {
    let mut open: Vec<(char, usize)> = Vec::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (k, &c) in chars.iter().enumerate() {
        if t[k] != ON {
            continue;
        }
        if let Some(close) = closing_bracket(c) {
            if open.len() == 63 {
                break;
            }
            open.push((close, k));
        } else {
            let c = if c == '\u{232A}' { '\u{3009}' } else { c };
            if let Some(pos) = open.iter().rposition(|o| o.0 == c) {
                pairs.push((open[pos].1, k));
                open.truncate(pos);
            }
        }
    }
    if pairs.is_empty() {
        return;
    }
    pairs.sort_unstable();
    let opposite = if embedding == L { R } else { L };
    for (o, c) in pairs {
        let (mut same, mut other) = (false, false);
        for &x in &t[o + 1..c] {
            match strong_of(x) {
                Some(s) if s == embedding => same = true,
                Some(_) => other = true,
                None => {}
            }
        }
        let resolved = if same {
            embedding
        } else if other {
            let context = t[..o].iter().rev().find_map(|&x| strong_of(x)).unwrap_or(sos);
            if context == opposite { opposite } else { embedding }
        } else {
            continue;
        };
        for at in [o, c] {
            t[at] = resolved;
            let mut k = at + 1;
            while k < t.len() && original[k] == NSM {
                t[k] = resolved;
                k += 1;
            }
        }
    }
}

/// N1-N2: neutrals take the direction of matching neighbours, else the
/// embedding direction.
fn resolve_neutral(t: &mut [Class], sos: Class, eos: Class, embedding: Class) {
    let n = t.len();
    let neutral = |c: Class| matches!(c, B | S | WS | ON | LRI | RLI | FSI | PDI);
    let mut k = 0;
    while k < n {
        if !neutral(t[k]) {
            k += 1;
            continue;
        }
        let mut j = k;
        while j < n && neutral(t[j]) {
            j += 1;
        }
        let before = if k == 0 { sos } else { strong_of(t[k - 1]).unwrap_or(embedding) };
        let after = if j == n { eos } else { strong_of(t[j]).unwrap_or(embedding) };
        let resolved = if before == after { before } else { embedding };
        t[k..j].fill(resolved);
        k = j;
    }
}

/// L2: the visual order of items with the given levels, as indices into
/// `levels`, left to right.
pub(crate) fn visual_order(levels: &[u8]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..levels.len()).collect();
    let Some(&max) = levels.iter().max() else { return order };
    let Some(min_odd) = levels.iter().copied().filter(|l| l % 2 == 1).min() else { return order };
    for level in (min_odd..=max).rev() {
        let mut i = 0;
        while i < order.len() {
            if levels[order[i]] >= level {
                let mut j = i;
                while j < order.len() && levels[order[j]] >= level {
                    j += 1;
                }
                order[i..j].reverse();
                i = j;
            } else {
                i += 1;
            }
        }
    }
    order
}

/// L4: the mirrored glyph for a character shown right-to-left.
pub(crate) fn mirror(c: char) -> char {
    match c {
        '(' => ')',
        ')' => '(',
        '<' => '>',
        '>' => '<',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '«' => '»',
        '»' => '«',
        '\u{2039}' => '\u{203A}',
        '\u{203A}' => '\u{2039}',
        '\u{2045}' => '\u{2046}',
        '\u{2046}' => '\u{2045}',
        '\u{207D}' => '\u{207E}',
        '\u{207E}' => '\u{207D}',
        '\u{208D}' => '\u{208E}',
        '\u{208E}' => '\u{208D}',
        '\u{2264}' => '\u{2265}',
        '\u{2265}' => '\u{2264}',
        '\u{3008}' => '\u{3009}',
        '\u{3009}' => '\u{3008}',
        '\u{300A}' => '\u{300B}',
        '\u{300B}' => '\u{300A}',
        '\u{300C}' => '\u{300D}',
        '\u{300D}' => '\u{300C}',
        '\u{300E}' => '\u{300F}',
        '\u{300F}' => '\u{300E}',
        '\u{3010}' => '\u{3011}',
        '\u{3011}' => '\u{3010}',
        '\u{3014}' => '\u{3015}',
        '\u{3015}' => '\u{3014}',
        '\u{FF08}' => '\u{FF09}',
        '\u{FF09}' => '\u{FF08}',
        '\u{FF1C}' => '\u{FF1E}',
        '\u{FF1E}' => '\u{FF1C}',
        '\u{FF3B}' => '\u{FF3D}',
        '\u{FF3D}' => '\u{FF3B}',
        '\u{FF5B}' => '\u{FF5D}',
        '\u{FF5D}' => '\u{FF5B}',
        c => c,
    }
}

/// A run of text at one right-to-left level as it is drawn left to right:
/// characters reversed (keeping combining marks after their base) and
/// mirrored.
pub(crate) fn reverse_rtl(text: &str) -> String {
    let mut clusters: Vec<String> = Vec::new();
    for c in text.chars() {
        let joins = matches!(class(c), NSM) || matches!(c as u32, 0x200C | 0x200D | 0xFE00..=0xFE0F);
        match clusters.last_mut() {
            Some(last) if joins => last.push(c),
            _ => clusters.push(mirror(c).to_string()),
        }
    }
    clusters.iter().rev().map(String::as_str).collect()
}

/// A short single-line string (a list marker) in display order, in a
/// paragraph of the given direction.
pub(crate) fn visual(text: &str, rtl: bool) -> String {
    if !rtl && !needs_bidi(text.chars()) {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let levels = levels(&chars, Some(u8::from(rtl)));
    visual_order(&levels).into_iter().map(|i| if levels[i] % 2 == 1 { mirror(chars[i]) } else { chars[i] }).collect()
}

/// Text drawn in display order turned back into reading order, for text
/// extraction: reordering a line's simple runs again undoes it.
pub(crate) fn reading_order(text: &str) -> String {
    if !needs_bidi(text.chars()) {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let levels = levels(&chars, None);
    visual_order(&levels).into_iter().map(|i| if levels[i] % 2 == 1 { mirror(chars[i]) } else { chars[i] }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lv(s: &str, base: Option<u8>) -> Vec<u8> {
        levels(&s.chars().collect::<Vec<_>>(), base)
    }

    /// The text in display order, as a renderer drawing left to right sees it.
    fn display(s: &str, base: Option<u8>) -> String {
        let chars: Vec<char> = s.chars().collect();
        let levels = levels(&chars, base);
        visual_order(&levels).into_iter().map(|i| if levels[i] % 2 == 1 { mirror(chars[i]) } else { chars[i] }).collect()
    }

    #[test]
    fn classes() {
        assert_eq!(class('a'), L);
        assert_eq!(class('א'), R);
        assert_eq!(class('ب'), AL);
        assert_eq!(class('٣'), AN);
        assert_eq!(class('7'), EN);
        assert_eq!(class('\u{05B8}'), NSM);
        assert_eq!(class('é'), L);
        assert_eq!(class('中'), L);
        assert_eq!(class('!'), ON);
        assert_eq!(class('\u{2067}'), RLI);
        assert!(needs_bidi("abc שלום".chars()));
        assert!(!needs_bidi("abc déf 中文 1-2".chars()));
    }

    #[test]
    fn simple_levels() {
        // Hebrew in a left-to-right paragraph.
        assert_eq!(lv("ab אב", Some(0)), vec![0, 0, 0, 1, 1]);
        // Latin in a right-to-left paragraph rises to level 2.
        assert_eq!(lv("אב ab", Some(1)), vec![1, 1, 1, 2, 2]);
        // Auto direction: the first strong character decides.
        assert_eq!(lv("123 אב", None), vec![2, 2, 2, 1, 1, 1]);
        assert_eq!(lv("x אב", None), vec![0, 0, 1, 1]);
        // Digits after Arabic letters are Arabic numbers (W2) and sit at level 2.
        assert_eq!(lv("ب 12", Some(0)), vec![1, 1, 2, 2]);
    }

    #[test]
    fn reorders_mixed_text() {
        assert_eq!(display("abc אבג def", Some(0)), "abc גבא def");
        assert_eq!(display("אבג abc דהו", Some(1)), "והד abc גבא");
        // Numbers keep their order inside right-to-left text.
        assert_eq!(display("אב 123 גד", Some(1)), "דג 123 בא");
        // Trailing punctuation goes to the paragraph's start side.
        assert_eq!(display("hello!", Some(1)), "!hello");
        assert_eq!(display("שלום!", Some(0)), "םולש!");
        // Brackets pair up (N0) and are mirrored.
        assert_eq!(display("אב (cd) גד", Some(1)), "דג (cd) בא");
        assert_eq!(display("אב (גד)", Some(1)), "(דג) בא");
        // Number separators and terminators (W4, W5).
        assert_eq!(display("אב 1,000.50$ גד", Some(1)), "דג 1,000.50$ בא");
    }

    #[test]
    fn explicit_controls() {
        // An override forces Latin letters to be shown right to left.
        assert_eq!(display("a\u{202E}bcd\u{202C}e", Some(0)).replace(['\u{202E}', '\u{202C}'], ""), "adcbe");
        // An isolate keeps its neutral surroundings out of its direction:
        // the "!" after the isolated Hebrew stays left-to-right.
        let levels = lv("a \u{2067}אב\u{2069}!", Some(0));
        assert_eq!(levels, vec![0, 0, 0, 1, 1, 0, 0]);
        // FSI takes the direction of its first strong character.
        assert_eq!(lv("\u{2068}אב\u{2069}", Some(0))[1], 1);
        assert_eq!(lv("\u{2068}ab\u{2069}", Some(1))[1], 2);
    }

    #[test]
    fn paragraphs_and_order() {
        // Each paragraph finds its own direction.
        assert_eq!(lv("אב\nab", None), vec![1, 1, 1, 0, 0]);
        assert_eq!(visual_order(&[0, 0, 1, 1, 2, 2, 1, 0]), vec![0, 1, 6, 4, 5, 3, 2, 7]);
        assert_eq!(reading_order(&display("abc שלום (x) def", Some(0))), "abc שלום (x) def");
        assert_eq!(reading_order(&display("שלום abc עולם", Some(1))), "שלום abc עולם");
        assert_eq!(visual("3.", true), ".3");
        assert_eq!(reverse_rtl("\u{05E9}\u{05B8}\u{05C1}\u{05DC}\u{05D5}\u{05B9}\u{05DD} (x)"), "(x) \u{05DD}\u{05D5}\u{05B9}\u{05DC}\u{05E9}\u{05B8}\u{05C1}");
    }
}
