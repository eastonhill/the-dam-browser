//! The word transformations of RFC 7932 Appendix B.

/// (prefix, operation, suffix). Operations: 0 identity, 1 uppercase first,
/// 2 uppercase all, 3..=11 omit the first 1..=9 bytes, 12..=20 omit the last 1..=9.
pub static TRANSFORMS: &[(&[u8], u8, &[u8]); 121] = &[
    (b"", 0, b""),
    (b"", 0, b" "),
    (b" ", 0, b" "),
    (b"", 3, b""),
    (b"", 1, b" "),
    (b"", 0, b" the "),
    (b" ", 0, b""),
    (b"s ", 0, b" "),
    (b"", 0, b" of "),
    (b"", 1, b""),
    (b"", 0, b" and "),
    (b"", 4, b""),
    (b"", 12, b""),
    (b", ", 0, b" "),
    (b"", 0, b", "),
    (b" ", 1, b" "),
    (b"", 0, b" in "),
    (b"", 0, b" to "),
    (b"e ", 0, b" "),
    (b"", 0, b"\x22"),
    (b"", 0, b"."),
    (b"", 0, b"\x22>"),
    (b"", 0, b"\x0a"),
    (b"", 14, b""),
    (b"", 0, b"]"),
    (b"", 0, b" for "),
    (b"", 5, b""),
    (b"", 13, b""),
    (b"", 0, b" a "),
    (b"", 0, b" that "),
    (b" ", 1, b""),
    (b"", 0, b". "),
    (b".", 0, b""),
    (b" ", 0, b", "),
    (b"", 6, b""),
    (b"", 0, b" with "),
    (b"", 0, b"'"),
    (b"", 0, b" from "),
    (b"", 0, b" by "),
    (b"", 7, b""),
    (b"", 8, b""),
    (b" the ", 0, b""),
    (b"", 15, b""),
    (b"", 0, b". The "),
    (b"", 2, b""),
    (b"", 0, b" on "),
    (b"", 0, b" as "),
    (b"", 0, b" is "),
    (b"", 18, b""),
    (b"", 12, b"ing "),
    (b"", 0, b"\x0a\x09"),
    (b"", 0, b":"),
    (b" ", 0, b". "),
    (b"", 0, b"ed "),
    (b"", 11, b""),
    (b"", 9, b""),
    (b"", 17, b""),
    (b"", 0, b"("),
    (b"", 1, b", "),
    (b"", 19, b""),
    (b"", 0, b" at "),
    (b"", 0, b"ly "),
    (b" the ", 0, b" of "),
    (b"", 16, b""),
    (b"", 20, b""),
    (b" ", 1, b", "),
    (b"", 1, b"\x22"),
    (b".", 0, b"("),
    (b"", 2, b" "),
    (b"", 1, b"\x22>"),
    (b"", 0, b"=\x22"),
    (b" ", 0, b"."),
    (b".com/", 0, b""),
    (b" the ", 0, b" of the "),
    (b"", 1, b"'"),
    (b"", 0, b". This "),
    (b"", 0, b","),
    (b".", 0, b" "),
    (b"", 1, b"("),
    (b"", 1, b"."),
    (b"", 0, b" not "),
    (b" ", 0, b"=\x22"),
    (b"", 0, b"er "),
    (b" ", 2, b" "),
    (b"", 0, b"al "),
    (b" ", 2, b""),
    (b"", 0, b"='"),
    (b"", 2, b"\x22"),
    (b"", 1, b". "),
    (b" ", 0, b"("),
    (b"", 0, b"ful "),
    (b" ", 1, b". "),
    (b"", 0, b"ive "),
    (b"", 0, b"less "),
    (b"", 2, b"'"),
    (b"", 0, b"est "),
    (b" ", 1, b"."),
    (b"", 2, b"\x22>"),
    (b" ", 0, b"='"),
    (b"", 1, b","),
    (b"", 0, b"ize "),
    (b"", 2, b"."),
    (b"\xc2\xa0", 0, b""),
    (b" ", 0, b","),
    (b"", 1, b"=\x22"),
    (b"", 2, b"=\x22"),
    (b"", 0, b"ous "),
    (b"", 2, b", "),
    (b"", 1, b"='"),
    (b" ", 1, b","),
    (b" ", 2, b"=\x22"),
    (b" ", 2, b", "),
    (b"", 2, b","),
    (b"", 2, b"("),
    (b"", 2, b". "),
    (b" ", 2, b"."),
    (b"", 2, b"='"),
    (b" ", 2, b". "),
    (b" ", 1, b"=\x22"),
    (b" ", 2, b"='"),
    (b" ", 1, b"='"),
];

/// "Ferment": uppercase one UTF-8 character at `word[0]`, returning its length.
fn uppercase(word: &mut [u8]) -> usize {
    if word[0] < 192 {
        if word[0].is_ascii_lowercase() {
            word[0] ^= 32;
        }
        1
    } else if word[0] < 224 {
        if word.len() > 1 {
            word[1] ^= 32;
        }
        2
    } else {
        if word.len() > 2 {
            word[2] ^= 5;
        }
        3
    }
}

/// Append the transformed `word` to `out`. False if there is no such transform.
pub fn apply(transform: usize, word: &[u8], out: &mut Vec<u8>) -> bool {
    let Some(&(prefix, op, suffix)) = TRANSFORMS.get(transform) else { return false };
    out.extend_from_slice(prefix);
    let start = out.len();
    match op {
        3..=11 => out.extend_from_slice(word.get(op as usize - 2..).unwrap_or(&[])),
        12..=20 => out.extend_from_slice(&word[..word.len().saturating_sub(op as usize - 11)]),
        _ => out.extend_from_slice(word),
    }
    let body = &mut out[start..];
    if op == 1 && !body.is_empty() {
        uppercase(body);
    } else if op == 2 {
        let mut i = 0;
        while i < body.len() {
            i += uppercase(&mut body[i..]);
        }
    }
    out.extend_from_slice(suffix);
    true
}
