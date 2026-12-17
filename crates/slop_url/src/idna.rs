//! Domain to ASCII (<https://url.spec.whatwg.org/#concept-domain-to-ascii>):
//! full UTS #46 processing (mapping, NFC normalization, validity criteria,
//! RFC 5892 CONTEXTJ joiner checks, RFC 5893 Bidi rule) followed by Punycode
//! (RFC 3492).

use crate::idna_tables::{
    self, BidiClass, Uts46Status, JT_D, JT_L, JT_R, JT_T,
};

/// WHATWG URL §3.3 `domain to ASCII(domain, beStrict = false)`.
pub fn domain_to_ascii(domain: &str) -> Option<String> {
    domain_to_ascii_impl(domain, false)
}

/// WHATWG URL §3.3 `domain to ASCII(domain, beStrict = true)`.
#[allow(dead_code)]
pub fn domain_to_ascii_strict(domain: &str) -> Option<String> {
    domain_to_ascii_impl(domain, true)
}

fn domain_to_ascii_impl(domain: &str, be_strict: bool) -> Option<String> {
    // WHATWG URL §3.3 fast path: when beStrict is false, a pure-ASCII domain
    // bypasses UTS #46 and is simply ASCII-lowercased (forbidden domain code
    // points are checked afterwards by the host parser).
    if !be_strict && domain.is_ascii() {
        return if domain.is_empty() { None } else { Some(domain.to_ascii_lowercase()) };
    }

    // Step 1: Map.
    let mapped = map_uts46(domain)?;

    // Step 2: Normalize to NFC.
    let normalized = nfc(&mapped);

    // Step 3 & 4: Split on '.' and Punycode-decode any "xn--" labels.
    let mut decoded_labels: Vec<(String, bool)> = Vec::new();
    for label in normalized.split('.') {
        if let Some(rest) = label.strip_prefix("xn--") {
            if !label.is_ascii() {
                return None;
            }
            let decoded = punycode_decode(rest)?;
            if decoded.is_empty() || decoded.is_ascii() {
                return None;
            }
            decoded_labels.push((decoded, true));
        } else {
            decoded_labels.push((label.to_string(), false));
        }
    }

    // Determine whether this is a Bidi domain (RFC 5893): any label contains
    // a code point with Bidi_Class R, AL, or AN.
    let is_bidi_domain = decoded_labels.iter().any(|(lbl, _)| {
        lbl.chars().any(|c| matches!(idna_tables::bidi_class(c), BidiClass::R | BidiClass::AL | BidiClass::AN))
    });

    // Validate each label and encode non-ASCII labels to Punycode.
    let mut out_labels: Vec<String> = Vec::with_capacity(decoded_labels.len());
    for (lbl, was_puny) in decoded_labels {
        check_label_validity(&lbl, is_bidi_domain, be_strict)?;
        if !was_puny && lbl.is_ascii() {
            out_labels.push(lbl);
        } else {
            out_labels.push(format!("xn--{}", punycode_encode(&lbl)?));
        }
    }

    if be_strict {
        // VerifyDnsLength: each label 1..=63 bytes (allowing a single trailing
        // empty root label), total domain (excluding trailing '.') 1..=253 bytes.
        let check_slice = if out_labels.len() > 1 && out_labels.last().is_some_and(String::is_empty) {
            &out_labels[..out_labels.len() - 1]
        } else {
            &out_labels[..]
        };
        if check_slice.is_empty() || check_slice.iter().any(|l| l.is_empty() || l.len() > 63) {
            return None;
        }
    }

    let out = out_labels.join(".");
    if be_strict {
        let trimmed = out.strip_suffix('.').unwrap_or(&out);
        if trimmed.is_empty() || trimmed.len() > 253 {
            return None;
        }
        Some(out)
    } else if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Converts `xn--` labels back to Unicode for display. Labels that do not
/// decode are left as they are.
pub fn domain_to_unicode(domain: &str) -> String {
    domain
        .split('.')
        .map(|label| match label.strip_prefix("xn--").and_then(punycode_decode) {
            Some(d) if !d.is_empty() => d,
            _ => label.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// UTS #46 Step 1 (Map, non-transitional). Returns `None` on disallowed code points.
fn map_uts46(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match idna_tables::uts46_status(ch) {
            Uts46Status::Valid => out.push(ch),
            Uts46Status::Ignored => {}
            Uts46Status::Disallowed => return None,
            Uts46Status::MappedChar(m) => out.push(m),
            Uts46Status::MappedStr(ms) => out.push_str(ms),
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Unicode NFC Normalization (Canonical Decomposition + Ordering + Composition)

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = L_COUNT * N_COUNT;

fn decompose_char(c: char, out: &mut Vec<char>) {
    let cp = c as u32;
    if (S_BASE..S_BASE + S_COUNT).contains(&cp) {
        let s_idx = cp - S_BASE;
        let l = L_BASE + s_idx / N_COUNT;
        let v = V_BASE + (s_idx % N_COUNT) / T_COUNT;
        let t = T_BASE + s_idx % T_COUNT;
        out.push(char::from_u32(l).unwrap());
        out.push(char::from_u32(v).unwrap());
        if t != T_BASE {
            out.push(char::from_u32(t).unwrap());
        }
        return;
    }
    match idna_tables::canon_decomp(c) {
        Some((a, b)) => {
            decompose_char(a, out);
            if let Some(b) = b {
                decompose_char(b, out);
            }
        }
        None => out.push(c),
    }
}

fn compose_pair(starter: char, ch: char) -> Option<char> {
    let s = starter as u32;
    let c = ch as u32;
    // Hangul L + V -> LV
    if (L_BASE..L_BASE + L_COUNT).contains(&s) && (V_BASE..V_BASE + V_COUNT).contains(&c) {
        let lv = S_BASE + ((s - L_BASE) * V_COUNT + (c - V_BASE)) * T_COUNT;
        return char::from_u32(lv);
    }
    // Hangul LV + T -> LVT
    if (S_BASE..S_BASE + S_COUNT).contains(&s)
        && (s - S_BASE) % T_COUNT == 0
        && (T_BASE + 1..T_BASE + T_COUNT).contains(&c)
    {
        return char::from_u32(s + (c - T_BASE));
    }
    idna_tables::canon_comp(starter, ch)
}

pub(crate) fn nfc(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    // 1. Canonical decomposition (NFD).
    let mut buf: Vec<char> = Vec::with_capacity(s.len());
    for c in s.chars() {
        decompose_char(c, &mut buf);
    }

    // 2. Canonical ordering: stable insertion sort on each non-zero CCC run.
    let n = buf.len();
    let mut i = 0;
    while i < n {
        if idna_tables::ccc(buf[i]) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && idna_tables::ccc(buf[i]) != 0 {
            i += 1;
        }
        for j in (start + 1)..i {
            let key = buf[j];
            let key_ccc = idna_tables::ccc(key);
            let mut k = j;
            while k > start && idna_tables::ccc(buf[k - 1]) > key_ccc {
                buf[k] = buf[k - 1];
                k -= 1;
            }
            buf[k] = key;
        }
    }

    // 3. Canonical composition.
    let mut out: Vec<char> = Vec::with_capacity(buf.len());
    let mut starter_idx: Option<usize> = None;
    let mut last_ccc: u8 = 0;
    for c in buf {
        let c_ccc = idna_tables::ccc(c);
        if let Some(si) = starter_idx
            && (last_ccc < c_ccc || last_ccc == 0)
            && let Some(composed) = compose_pair(out[si], c)
        {
            out[si] = composed;
            continue;
        }
        if c_ccc == 0 {
            starter_idx = Some(out.len());
            last_ccc = 0;
        } else {
            last_ccc = c_ccc;
        }
        out.push(c);
    }
    out.into_iter().collect()
}

// ---------------------------------------------------------------------------
// UTS #46 Section 4.1 Validity Criteria + CONTEXTJ + RFC 5893 Bidi Rule

fn check_label_validity(label: &str, is_bidi_domain: bool, be_strict: bool) -> Option<()> {
    // V1: Label must be in NFC.
    if nfc(label) != label {
        return None;
    }

    let chars: Vec<char> = label.chars().collect();

    // V2 & V3: Hyphen checks (only when CheckHyphens = be_strict).
    if be_strict {
        if chars.first() == Some(&'-') || chars.last() == Some(&'-') {
            return None;
        }
        if chars.len() >= 4 && chars[2] == '-' && chars[3] == '-' {
            return None;
        }
    } else {
        // V4 (UTS #46 Rev 33): When CheckHyphens is false, label must not start with "xn--".
        if label.starts_with("xn--") {
            return None;
        }
    }

    // V5: Label must not contain U+002E ('.').
    if chars.contains(&'.') {
        return None;
    }

    // V6: Label must not begin with a combining mark (General_Category=M).
    if chars.first().is_some_and(|&c| idna_tables::is_combining_mark(c)) {
        return None;
    }

    // V7: Every code point must be valid (or deviation, merged into Valid for
    // non-transitional processing). With UseSTD3ASCIIRules (= be_strict),
    // ASCII code points are restricted to a-z, 0-9, and '-'.
    for &c in &chars {
        if idna_tables::uts46_status(c) != Uts46Status::Valid {
            return None;
        }
        if be_strict && c.is_ascii() && !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
            return None;
        }
    }

    // CheckJoiners (RFC 5892 CONTEXTJ).
    check_joiners(&chars)?;

    // CheckBidi (RFC 5893).
    if is_bidi_domain && !chars.is_empty() {
        check_bidi(&chars)?;
    }

    Some(())
}

/// RFC 5892 Appendix A.1 (ZWNJ U+200C) and A.2 (ZWJ U+200D).
fn check_joiners(chars: &[char]) -> Option<()> {
    for (i, &c) in chars.iter().enumerate() {
        if c == '\u{200C}' {
            // Rule 1: Preceded by Virama (Canonical_Combining_Class == 9).
            if i > 0 && idna_tables::ccc(chars[i - 1]) == 9 {
                continue;
            }
            // Rule 2: ((Joining_Type:{L,D})(Joining_Type:T)*\u200C(Joining_Type:T)*(Joining_Type:{R,D}))
            let mut j = i;
            let mut left_ok = false;
            while j > 0 {
                j -= 1;
                let jt = idna_tables::joining_type(chars[j]);
                if jt == JT_T {
                    continue;
                }
                left_ok = jt == JT_L || jt == JT_D;
                break;
            }
            if !left_ok {
                return None;
            }
            let mut k = i + 1;
            let mut right_ok = false;
            while k < chars.len() {
                let jt = idna_tables::joining_type(chars[k]);
                if jt == JT_T {
                    k += 1;
                    continue;
                }
                right_ok = jt == JT_R || jt == JT_D;
                break;
            }
            if !right_ok {
                return None;
            }
        } else if c == '\u{200D}' {
            // Preceded by Virama (Canonical_Combining_Class == 9).
            if !(i > 0 && idna_tables::ccc(chars[i - 1]) == 9) {
                return None;
            }
        }
    }
    Some(())
}

/// RFC 5893 Section 2 Bidi Rule (conditions 1 through 6).
fn check_bidi(chars: &[char]) -> Option<()> {
    let first = idna_tables::bidi_class(chars[0]);
    match first {
        // RTL label (conditions 1, 2, 3, 4).
        BidiClass::R | BidiClass::AL => {
            let mut has_en = false;
            let mut has_an = false;
            for &c in chars {
                let bc = idna_tables::bidi_class(c);
                match bc {
                    BidiClass::R | BidiClass::AL | BidiClass::ES | BidiClass::CS | BidiClass::ET
                    | BidiClass::ON | BidiClass::BN | BidiClass::NSM => {}
                    BidiClass::EN => has_en = true,
                    BidiClass::AN => has_an = true,
                    BidiClass::L | BidiClass::Other => return None,
                }
            }
            // Condition 4: EN and AN must not both be present in an RTL label.
            if has_en && has_an {
                return None;
            }
            // Condition 3: last non-NSM character must be R, AL, EN, or AN.
            let last = chars
                .iter()
                .rev()
                .map(|&c| idna_tables::bidi_class(c))
                .find(|&bc| bc != BidiClass::NSM)?;
            if !matches!(last, BidiClass::R | BidiClass::AL | BidiClass::EN | BidiClass::AN) {
                return None;
            }
            Some(())
        }
        // LTR label (conditions 1, 5, 6).
        BidiClass::L => {
            for &c in chars {
                let bc = idna_tables::bidi_class(c);
                if !matches!(
                    bc,
                    BidiClass::L
                        | BidiClass::EN
                        | BidiClass::ES
                        | BidiClass::CS
                        | BidiClass::ET
                        | BidiClass::ON
                        | BidiClass::BN
                        | BidiClass::NSM
                ) {
                    return None;
                }
            }
            // Condition 6: last non-NSM character must be L or EN.
            let last = chars
                .iter()
                .rev()
                .map(|&c| idna_tables::bidi_class(c))
                .find(|&bc| bc != BidiClass::NSM)?;
            if !matches!(last, BidiClass::L | BidiClass::EN) {
                return None;
            }
            Some(())
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Punycode (RFC 3492)

const BASE: u32 = 36;
const T_MIN: u32 = 1;
const T_MAX: u32 = 26;
const SKEW: u32 = 38;
const DAMP: u32 = 700;
const INITIAL_BIAS: u32 = 72;
const INITIAL_N: u32 = 128;

pub fn punycode_encode(input: &str) -> Option<String> {
    let code_points: Vec<u32> = input.chars().map(|c| c as u32).collect();
    let mut output: String = input.chars().filter(char::is_ascii).collect();
    let basic_len = output.len() as u32;
    let mut handled = basic_len;
    if basic_len > 0 {
        output.push('-');
    }

    let mut n = INITIAL_N;
    let mut delta: u32 = 0;
    let mut bias = INITIAL_BIAS;
    while (handled as usize) < code_points.len() {
        let m = *code_points.iter().filter(|&&c| c >= n).min()?;
        delta = delta.checked_add((m - n).checked_mul(handled + 1)?)?;
        n = m;
        for &c in &code_points {
            if c < n {
                delta = delta.checked_add(1)?;
            }
            if c == n {
                let mut q = delta;
                let mut k = BASE;
                loop {
                    let t = threshold(k, bias);
                    if q < t {
                        break;
                    }
                    output.push(digit(t + (q - t) % (BASE - t)));
                    q = (q - t) / (BASE - t);
                    k += BASE;
                }
                output.push(digit(q));
                bias = adapt(delta, handled + 1, handled == basic_len);
                delta = 0;
                handled += 1;
            }
        }
        delta = delta.checked_add(1)?;
        n = n.checked_add(1)?;
    }
    Some(output)
}

/// RFC 3492 section 6.2. Returns `None` for malformed input or overflow.
pub fn punycode_decode(input: &str) -> Option<String> {
    if !input.is_ascii() {
        return None;
    }
    let (basic, rest) = match input.rfind('-') {
        Some(i) => (&input[..i], &input[i + 1..]),
        None => ("", input),
    };
    let mut output: Vec<char> = basic.chars().collect();
    let mut n = INITIAL_N;
    let mut i: u32 = 0;
    let mut bias = INITIAL_BIAS;
    let mut digits = rest.bytes().peekable();
    while digits.peek().is_some() {
        let old_i = i;
        let mut w: u32 = 1;
        let mut k = BASE;
        loop {
            let d = decode_digit(digits.next()?)?;
            i = i.checked_add(d.checked_mul(w)?)?;
            let t = threshold(k, bias);
            if d < t {
                break;
            }
            w = w.checked_mul(BASE - t)?;
            k += BASE;
        }
        let len = (output.len() as u32).checked_add(1)?;
        bias = adapt(i - old_i, len, old_i == 0);
        n = n.checked_add(i / len)?;
        i %= len;
        let c = char::from_u32(n)?;
        if c.is_ascii() {
            return None;
        }
        output.insert(i as usize, c);
        i = i.checked_add(1)?;
    }
    Some(output.into_iter().collect())
}

fn threshold(k: u32, bias: u32) -> u32 {
    if k <= bias {
        T_MIN
    } else if k >= bias + T_MAX {
        T_MAX
    } else {
        k - bias
    }
}

fn adapt(mut delta: u32, num_points: u32, first: bool) -> u32 {
    delta = if first { delta / DAMP } else { delta / 2 };
    delta += delta / num_points;
    let mut k = 0;
    while delta > ((BASE - T_MIN) * T_MAX) / 2 {
        delta /= BASE - T_MIN;
        k += BASE;
    }
    k + ((BASE - T_MIN + 1) * delta) / (delta + SKEW)
}

fn digit(d: u32) -> char {
    if d < 26 { (b'a' + d as u8) as char } else { (b'0' + (d - 26) as u8) as char }
}

fn decode_digit(b: u8) -> Option<u32> {
    match b {
        b'a'..=b'z' => Some(u32::from(b - b'a')),
        b'A'..=b'Z' => Some(u32::from(b - b'A')),
        b'0'..=b'9' => Some(u32::from(b - b'0') + 26),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_examples() {
        assert_eq!(punycode_encode("bücher").unwrap(), "bcher-kva");
        assert_eq!(punycode_encode("münchen").unwrap(), "mnchen-3ya");
        assert_eq!(domain_to_ascii("Example.COM").unwrap(), "example.com");
    }

    #[test]
    fn decode_round_trips() {
        for s in ["bücher", "münchen", "räksmörgås", "他们为什么不说中文", "ليهمابتكلموشعربي؟", "Pročprostěnemluvíčesky"] {
            let enc = punycode_encode(s).unwrap();
            assert_eq!(punycode_decode(&enc).as_deref(), Some(s), "{enc}");
        }
        assert_eq!(punycode_decode("bcher-kva").as_deref(), Some("bücher"));
        assert_eq!(punycode_decode("99999999999"), None);
        assert_eq!(punycode_decode("a-!"), None);
        assert_eq!(domain_to_unicode("xn--bcher-kva.example"), "bücher.example");
        assert_eq!(domain_to_unicode("xn--!!.a"), "xn--!!.a");
    }

    #[test]
    fn uts46_mapping_and_nfc() {
        assert_eq!(domain_to_ascii("Ｇｏ.com").as_deref(), Some("go.com"));
        assert_eq!(domain_to_ascii("www.foo。bar.com").as_deref(), Some("www.foo.bar.com"));
        assert_eq!(domain_to_ascii("a\u{AD}b").as_deref(), Some("ab"));
        assert_eq!(domain_to_ascii("\u{AD}"), None);
        assert_eq!(domain_to_ascii("\u{FFFD}"), None);
        assert_eq!(domain_to_ascii("xn--bcher-kva.example").as_deref(), Some("xn--bcher-kva.example"));
        assert_eq!(domain_to_ascii("xn--ls8h").as_deref(), Some("xn--ls8h"));
        // Pure-ASCII fast path (beStrict = false) keeps invalid xn-- labels as-is per WHATWG URL §3.3.
        assert_eq!(domain_to_ascii("xn--a.example").as_deref(), Some("xn--a.example"));
        // Non-ASCII domain containing an invalid xn-- label goes through full UTS #46 and fails.
        assert_eq!(domain_to_ascii("xn--a.ß"), None);
        assert_eq!(domain_to_ascii("xn--tešla"), None);
        // Strict mode validates pure-ASCII xn-- labels as well.
        assert_eq!(domain_to_ascii_strict("xn--a.example"), None);
        assert_eq!(domain_to_ascii_strict("-bad.example"), None);
        assert_eq!(domain_to_ascii_strict("ab--cd.example"), None);
        assert_eq!(domain_to_ascii_strict("a_b.example"), None);
        assert_eq!(domain_to_ascii_strict(&"a".repeat(64)), None);
        assert_eq!(domain_to_ascii_strict("example.com").as_deref(), Some("example.com"));

        // NFC normalization: decomposed u + combining diaeresis == precomposed ü.
        assert_eq!(nfc("u\u{0308}"), "ü");
        assert_eq!(domain_to_ascii("u\u{0308}.example").as_deref(), Some("xn--tda.example"));
        assert_eq!(domain_to_ascii("U\u{0308}.XN--TDA").as_deref(), Some("xn--tda.xn--tda"));
        // Hangul Jamo composition to Hangul syllable.
        assert_eq!(nfc("\u{1100}\u{1161}\u{11A8}"), "\u{AC01}");
        // Deviation characters (ß, ς) are preserved in non-transitional processing.
        assert_eq!(domain_to_ascii("faß.example").as_deref(), Some("xn--fa-hia.example"));
        assert_eq!(domain_to_ascii("βόλος.com").as_deref(), Some("xn--nxasmm1c.com"));
        // Leading combining mark (V6) is rejected.
        assert_eq!(domain_to_ascii("\u{0301}a"), None);
        assert_eq!(domain_to_ascii("a.\u{0308}b"), None);
    }

    #[test]
    fn contextj_and_bidi() {
        // ZWJ without preceding virama fails; with Devanagari virama (U+094D) succeeds.
        assert_eq!(domain_to_ascii("a\u{200D}b"), None);
        assert_eq!(domain_to_ascii("\u{0915}\u{094D}\u{200D}\u{0937}").as_deref(), Some("xn--11b2ezcw70k"));
        // ZWNJ between Arabic dual-joining letters (U+0628 beh + ZWNJ + U+0628 beh) succeeds.
        assert!(domain_to_ascii("\u{0628}\u{200C}\u{0628}").is_some());
        // ZWNJ between ASCII letters fails CONTEXTJ.
        assert_eq!(domain_to_ascii("a\u{200C}b"), None);
        // Bidi rule: RTL label mixing Arabic-Indic digits (AN) and European digits (EN) fails.
        assert_eq!(domain_to_ascii("\u{0627}\u{0660}0"), None);
        // Bidi rule: RTL label starting with a digit (EN) fails.
        assert_eq!(domain_to_ascii("0\u{0627}"), None);
        // Valid RTL domain passes.
        assert!(domain_to_ascii("\u{0627}\u{0644}\u{0639}\u{0631}\u{0628}\u{064A}\u{0629}.com").is_some());
    }

    #[test]
    fn unicode_17_18_plane3_blocks() {
        // Unicode 17.0 CJK Unified Ideographs Extension J (U+323B0..=U+33479)
        // and Unicode 18.0 Small Seal (U+3D000..=U+3FC3F).
        assert_eq!(domain_to_ascii("ⴍ\u{3F8CD}ꡨ֮.ⴞ").as_deref(), Some("xn--5cb172r175fug38a.xn--mlj"));
        assert_eq!(domain_to_ascii("Ⴍ\u{3F8CD}ꡨ֮.Ⴞ").as_deref(), Some("xn--5cb172r175fug38a.xn--mlj"));
        assert_eq!(domain_to_ascii("Ⴍ\u{3F8CD}ꡨ֮.ⴞ").as_deref(), Some("xn--5cb172r175fug38a.xn--mlj"));
        assert_eq!(domain_to_ascii("\u{32931}20.音.ꡦ1.").as_deref(), Some("xn--20-9802c.xn--0w5a.xn--1-eg4e."));
        assert_eq!(domain_to_ascii("\u{32B9A}9ꍩ៓.ss").as_deref(), Some("xn--9-i0j5967eg3qz.ss"));
        assert_eq!(domain_to_ascii("\u{32B9A}9ꍩ៓.SS").as_deref(), Some("xn--9-i0j5967eg3qz.ss"));
        assert_eq!(domain_to_ascii("\u{3E8AC}。ܩ。쯙5").as_deref(), Some("xn--t92s.xn--znb.xn--5-y88f"));
        assert_eq!(domain_to_ascii("\u{3E8AC}。ܩ。쯙5").as_deref(), Some("xn--t92s.xn--znb.xn--5-y88f"));
        assert_eq!(domain_to_ascii("\u{3E8AC}.ܩ.쯙5").as_deref(), Some("xn--t92s.xn--znb.xn--5-y88f"));
        assert_eq!(domain_to_ascii("\u{3E8AC}.ܩ.쯙5").as_deref(), Some("xn--t92s.xn--znb.xn--5-y88f"));
        // Unassigned gaps around Extension J and Small Seal remain disallowed.
        assert_eq!(domain_to_ascii("\u{3347A}"), None);
        assert_eq!(domain_to_ascii("\u{3B68F}"), None);
        assert_eq!(domain_to_ascii("\u{3FC40}"), None);
    }
}
