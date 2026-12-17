//! Browser UI integrity & anti-spoofing helpers (Steg 4 M4.2).
//!
//! Protects browser chrome (address bar, modal dialogs, certificate warnings)
//! against untrusted web content tricks:
//! - Strips Unicode BiDi overrides (`RLO`/`LRO`/`LRI`/`RLI`/`FSI`/`PDI`) and
//!   invisible/control characters that can visually reverse or disguise URLs
//!   and dialog headers.
//! - Detects IDN homograph attacks (mixed-script domains, Cyrillic/Greek
//!   confusables, Punycode `xn--` labels whose decoded form looks like Latin)
//!   and keeps suspicious labels in explicit ASCII Punycode (`xn--...`).
//! - Strips `userinfo@` credentials from displayed URLs so
//!   `https://bank.se@evil.example` cannot spoof the visible domain.

use slop_url::Url;

/// Returns `true` if `c` is a BiDi control, invisible format char, or C0/C1
/// control character that must never appear in trusted browser UI chrome.
pub fn is_unsafe_ui_char(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// Sanitize an untrusted string for single-line browser chrome (origin labels,
/// window titles, address bar). Strips BiDi overrides and control characters
/// and caps length to `max_chars`.
pub fn sanitize_ui_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    for c in raw.chars() {
        if out.chars().count() >= max_chars {
            out.push('…');
            break;
        }
        if is_unsafe_ui_char(c) {
            continue;
        }
        out.push(c);
    }
    out
}

/// Sanitize a multi-line message (such as JS `alert`/`confirm`/`prompt` body):
/// preserves `\n` while stripping BiDi overrides, invisible characters, and
/// other control characters, and caps total length.
pub fn sanitize_dialog_message(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut count = 0usize;
    for c in raw.chars() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        if c == '\n' {
            out.push('\n');
            count += 1;
        } else if !is_unsafe_ui_char(c) {
            out.push(c);
            count += 1;
        }
    }
    out
}

/// Coarse Unicode script classification for IDN homograph detection.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Common,
    Latin,
    Cyrillic,
    Greek,
    Other,
}

fn char_script(c: char) -> Script {
    match c as u32 {
        0x0000..=0x0040 | 0x005B..=0x0060 | 0x007B..=0x007F => Script::Common,
        0x0041..=0x005A | 0x0061..=0x007A | 0x00C0..=0x024F | 0x1E00..=0x1EFF => Script::Latin,
        0x0400..=0x052F => Script::Cyrillic,
        0x0370..=0x03FF | 0x1F00..=0x1FFF => Script::Greek,
        _ => Script::Other,
    }
}

/// Minimal RFC 3492 Punycode decoder for a single DNS label (without `xn--`).
fn punycode_decode(input: &str) -> Option<String> {
    const BASE: u32 = 36;
    const TMIN: u32 = 1;
    const TMAX: u32 = 26;
    const SKEW: u32 = 38;
    const DAMP: u32 = 700;
    const INITIAL_BIAS: u32 = 72;
    const INITIAL_N: u32 = 128;

    let mut output: Vec<char> = Vec::new();
    let (basic, rest) = match input.rfind('-') {
        Some(pos) => (&input[..pos], &input[pos + 1..]),
        None => ("", input),
    };
    for c in basic.chars() {
        if !c.is_ascii() {
            return None;
        }
        output.push(c);
    }
    let mut n = INITIAL_N;
    let mut i: u32 = 0;
    let mut bias = INITIAL_BIAS;
    let bytes = rest.as_bytes();
    let mut idx = 0usize;

    while idx < bytes.len() {
        let oldi = i;
        let mut w: u32 = 1;
        let mut k: u32 = BASE;
        loop {
            if idx >= bytes.len() {
                return None;
            }
            let b = bytes[idx];
            idx += 1;
            let digit = match b {
                b'a'..=b'z' => (b - b'a') as u32,
                b'A'..=b'Z' => (b - b'A') as u32,
                b'0'..=b'9' => (b - b'0') as u32 + 26,
                _ => return None,
            };
            i = i.checked_add(digit.checked_mul(w)?)?;
            let t = if k <= bias {
                TMIN
            } else if k >= bias + TMAX {
                TMAX
            } else {
                k - bias
            };
            if digit < t {
                break;
            }
            w = w.checked_mul(BASE - t)?;
            k += BASE;
        }
        let out_len = (output.len() as u32) + 1;
        let mut delta = if oldi == 0 { i / DAMP } else { (i - oldi) / 2 };
        delta += delta / out_len;
        let mut adapt_k = 0u32;
        while delta > ((BASE - TMIN) * TMAX) / 2 {
            delta /= BASE - TMIN;
            adapt_k += BASE;
        }
        bias = adapt_k + ((BASE - TMIN + 1) * delta) / (delta + SKEW);
        n = n.checked_add(i / out_len)?;
        i %= out_len;
        let ch = char::from_u32(n)?;
        output.insert(i as usize, ch);
        i += 1;
    }
    Some(output.into_iter().collect())
}

/// Whether a Unicode DNS label looks like a potential IDN homograph spoof:
/// - contains unsafe BiDi/invisible characters
/// - mixes Latin with Cyrillic, Greek, or Other scripts (e.g. IPA `ɡ` U+0261
///   in `ɡoogle.com`, Armenian, Cherokee, Mathematical/Fullwidth lookalikes)
/// - uses non-Latin (`Cyrillic`, `Greek`, `Other`) characters on a Latin ASCII
///   TLD (e.g. `.com`/`.se`/`.org`/`.net`)
fn label_is_homograph_risk(decoded: &str, tld_is_latin: bool) -> bool {
    let mut has_latin = false;
    let mut has_cyrillic = false;
    let mut has_greek = false;
    let mut has_other = false;
    for c in decoded.chars() {
        if is_unsafe_ui_char(c) {
            return true;
        }
        match char_script(c) {
            Script::Latin => has_latin = true,
            Script::Cyrillic => has_cyrillic = true,
            Script::Greek => has_greek = true,
            Script::Other => has_other = true,
            Script::Common => {}
        }
    }
    if has_latin && (has_cyrillic || has_greek || has_other) {
        return true;
    }
    if tld_is_latin && (has_cyrillic || has_greek || has_other) {
        return true;
    }
    false
}

/// Returns `true` if `host` contains a suspicious IDN homograph or unsafe
/// Unicode control characters.
pub fn is_suspicious_idn_host(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    let tld = labels.last().copied().unwrap_or("");
    let tld_is_latin = !tld.is_empty() && tld.bytes().all(|b| b.is_ascii_alphabetic());

    for label in labels {
        if let Some(puny) = label.to_ascii_lowercase().strip_prefix("xn--") {
            match punycode_decode(puny) {
                Some(decoded) => {
                    if label_is_homograph_risk(&decoded, tld_is_latin) {
                        return true;
                    }
                }
                None => return true,
            }
        } else if !label.is_ascii() && label_is_homograph_risk(label, tld_is_latin) {
            return true;
        }
    }
    false
}

/// Format a host safely for address-bar / dialog display:
/// - Legitimate ASCII or non-confusable Latin IDNs (e.g. `räksmörgås.se`) display nicely.
/// - Mixed-script / Cyrillic-on-Latin-TLD homographs (`xn--pple-43d.com`,
///   `xn--80ak6aa92e.com`) remain in explicit Punycode (`xn--...`).
/// - BiDi and control characters are always stripped.
pub fn safe_display_host(host: &str) -> String {
    if host.is_ascii() && !host.to_ascii_lowercase().contains("xn--") && !is_suspicious_idn_host(host) {
        return sanitize_ui_line(host, 256);
    }
    let labels: Vec<&str> = host.split('.').collect();
    let tld = labels.last().copied().unwrap_or("");
    let tld_is_latin = !tld.is_empty() && tld.bytes().all(|b| b.is_ascii_alphabetic());

    labels
        .into_iter()
        .map(|label| {
            let lower = label.to_ascii_lowercase();
            if let Some(puny) = lower.strip_prefix("xn--") {
                match punycode_decode(puny) {
                    Some(decoded) if !label_is_homograph_risk(&decoded, tld_is_latin) => sanitize_ui_line(&decoded, 256),
                    _ => sanitize_ui_line(label, 256),
                }
            } else {
                sanitize_ui_line(label, 256)
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Format a URL safely for the address bar: strips `user:pass@` phishing
/// credentials, applies [`safe_display_host`], and strips BiDi/control chars.
#[allow(dead_code)]
pub fn safe_display_url(url: &Url) -> String {
    if !matches!(url.scheme(), "http" | "https") {
        return sanitize_ui_line(&url.to_string(), 2048);
    }
    let host = url.host().map(safe_display_host).unwrap_or_default();
    let mut out = format!("{}://{host}", url.scheme());
    if let Some(port) = url.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(&sanitize_ui_line(&url.request_target(), 1536));
    if let Some(frag) = url.fragment() {
        out.push('#');
        out.push_str(&sanitize_ui_line(frag, 256));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idn_homograph_stays_punycode_while_swedish_idn_decodes() {
        // Classic Cyrillic "аррӏе.com" -> xn--80ak6aa92e.com MUST stay Punycode!
        assert!(is_suspicious_idn_host("xn--80ak6aa92e.com"));
        assert_eq!(safe_display_host("xn--80ak6aa92e.com"), "xn--80ak6aa92e.com");

        // Mixed Latin + Cyrillic label ("bаnk.se" with Cyrillic 'а') -> suspicious!
        assert!(is_suspicious_idn_host("b\u{0430}nk.se"));

        // Legitimate Swedish Latin IDN: "räksmörgås.se" -> xn--rksmrgs-5wao1o.se
        assert!(!is_suspicious_idn_host("xn--rksmrgs-5wao1o.se"));
        assert_eq!(safe_display_host("xn--rksmrgs-5wao1o.se"), "räksmörgås.se");

        // IPA confusable "ɡoogle.com" (U+0261 Latin Small Letter Script G -> xn--oogle-qmc.com) MUST stay Punycode!
        assert_eq!(punycode_decode("oogle-qmc").as_deref(), Some("\u{0261}oogle"));
        assert!(is_suspicious_idn_host("xn--oogle-qmc.com"));
        assert_eq!(safe_display_host("xn--oogle-qmc.com"), "xn--oogle-qmc.com");
        assert!(is_suspicious_idn_host("\u{0261}oogle.com"));

        // Armenian / Cherokee / Mathematical lookalikes on Latin TLD -> suspicious!
        assert!(is_suspicious_idn_host("\u{0570}oogle.com")); // Armenian 'հ'
        assert!(is_suspicious_idn_host("\u{13A0}pple.com")); // Cherokee 'Ꭰ'
        assert!(is_suspicious_idn_host("\u{FF47}oogle.com")); // Fullwidth 'ｇ'
    }

    #[test]
    fn bidi_overrides_and_userinfo_credentials_are_stripped() {
        let spoof = "https://bank.se\u{202E}moc.live@evil.example/login";
        let u = Url::parse(spoof).unwrap();
        let shown = safe_display_url(&u);
        assert!(!shown.contains("bank.se"), "userinfo@ must never appear in display URL: {shown}");
        assert!(!shown.contains('\u{202E}'), "BiDi RLO must be stripped: {shown}");
        assert!(shown.starts_with("https://evil.example/login"));

        let cleaned = sanitize_ui_line("bank.se\u{202E}evil\u{0000}\r\n", 64);
        assert_eq!(cleaned, "bank.seevil");
    }
}
