//! Unicode normalization (UAX #15) for `String.prototype.normalize`.

use crate::normalize_tables::{CCC, COMPOSE, DECOMP, DECOMP_DATA};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Form {
    Nfc,
    Nfd,
    Nfkc,
    Nfkd,
}

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = L_COUNT * N_COUNT;

fn ccc(c: u32) -> u8 {
    if c < 0x300 {
        return 0;
    }
    match CCC.binary_search_by(|&(lo, hi, _)| {
        if c < lo {
            std::cmp::Ordering::Greater
        } else if c > hi {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    }) {
        Ok(i) => CCC[i].2,
        Err(_) => 0,
    }
}

fn decompose(c: u32, compat: bool, out: &mut Vec<u32>) {
    if (S_BASE..S_BASE + S_COUNT).contains(&c) {
        let s = c - S_BASE;
        out.push(L_BASE + s / N_COUNT);
        out.push(V_BASE + (s % N_COUNT) / T_COUNT);
        if s % T_COUNT != 0 {
            out.push(T_BASE + s % T_COUNT);
        }
        return;
    }
    if c >= 0xA0 {
        if let Ok(i) = DECOMP.binary_search_by_key(&c, |e| e.0) {
            let (_, off, meta) = DECOMP[i];
            let is_compat = meta & 0x80 != 0;
            if compat || !is_compat {
                let (off, len) = (off as usize, (meta & 0x7F) as usize);
                for &p in &DECOMP_DATA[off..off + len] {
                    decompose(p, compat, out);
                }
                return;
            }
        }
    }
    out.push(c);
}

fn compose_pair(a: u32, b: u32) -> Option<u32> {
    if (L_BASE..L_BASE + L_COUNT).contains(&a) && (V_BASE..V_BASE + V_COUNT).contains(&b) {
        return Some(S_BASE + ((a - L_BASE) * V_COUNT + (b - V_BASE)) * T_COUNT);
    }
    if (S_BASE..S_BASE + S_COUNT).contains(&a) && (a - S_BASE) % T_COUNT == 0 && (T_BASE + 1..T_BASE + T_COUNT).contains(&b) {
        return Some(a + (b - T_BASE));
    }
    COMPOSE.binary_search_by_key(&(a, b), |e| (e.0, e.1)).ok().map(|i| COMPOSE[i].2)
}

/// Normalizes UTF-16 text (lone surrogates are kept as they are).
pub fn normalize(s: &[u16], form: Form) -> Vec<u16> {
    // Nothing below U+00A0 decomposes, composes or reorders.
    if s.iter().all(|&u| u < 0xA0) {
        return s.to_vec();
    }
    let compat = matches!(form, Form::Nfkc | Form::Nfkd);
    let mut buf: Vec<u32> = Vec::with_capacity(s.len() + 8);
    for r in char::decode_utf16(s.iter().copied()) {
        let c = r.map_or_else(|e| e.unpaired_surrogate() as u32, |c| c as u32);
        decompose(c, compat, &mut buf);
    }
    // Canonical ordering: stable sort of each run of non-starters by class.
    let mut i = 0;
    while i < buf.len() {
        if ccc(buf[i]) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < buf.len() && ccc(buf[i]) != 0 {
            i += 1;
        }
        buf[start..i].sort_by_key(|&c| ccc(c));
    }
    if matches!(form, Form::Nfc | Form::Nfkc) {
        let mut out: Vec<u32> = Vec::with_capacity(buf.len());
        let mut starter: Option<usize> = None;
        // Class of the last character kept since the starter (-1: none).
        let mut last: i32 = -1;
        for c in buf {
            let cc = ccc(c) as i32;
            if let Some(sp) = starter {
                let unblocked = last == -1 || (last != 0 && last < cc);
                if unblocked {
                    if let Some(x) = compose_pair(out[sp], c) {
                        out[sp] = x;
                        continue;
                    }
                }
            }
            if cc == 0 {
                starter = Some(out.len());
                last = -1;
            } else {
                last = cc;
            }
            out.push(c);
        }
        buf = out;
    }
    let mut out = Vec::with_capacity(buf.len());
    for c in buf {
        if c >= 0x10000 {
            let v = c - 0x10000;
            out.push(0xD800 + (v >> 10) as u16);
            out.push(0xDC00 + (v & 0x3FF) as u16);
        } else {
            out.push(c as u16);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str, f: Form) -> String {
        String::from_utf16_lossy(&normalize(&s.encode_utf16().collect::<Vec<_>>(), f))
    }

    #[test]
    fn forms() {
        assert_eq!(n("caf\u{e9}", Form::Nfd), "cafe\u{301}");
        assert_eq!(n("cafe\u{301}", Form::Nfc), "caf\u{e9}");
        assert_eq!(n("\u{1e69}", Form::Nfd), "s\u{323}\u{307}");
        assert_eq!(n("s\u{307}\u{323}", Form::Nfc), "\u{1e69}");
        assert_eq!(n("\u{fb01}", Form::Nfkd), "fi");
        assert_eq!(n("\u{fb01}", Form::Nfc), "\u{fb01}");
        assert_eq!(n("\u{d55c}\u{ae00}", Form::Nfd), "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}");
        assert_eq!(n("\u{1112}\u{1161}\u{11ab}", Form::Nfc), "\u{d55c}");
        assert_eq!(n("\u{2126}", Form::Nfc), "\u{3a9}");
        assert_eq!(n("x\u{2075}", Form::Nfkc), "x5");
        assert_eq!(n("a\u{300}\u{301}", Form::Nfc), "\u{e0}\u{301}");
        assert_eq!(n("\u{1d15e}", Form::Nfc), "\u{1d157}\u{1d165}");
        assert_eq!(n("plain", Form::Nfkc), "plain");
    }
}
