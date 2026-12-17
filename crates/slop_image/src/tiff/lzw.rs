//! TIFF's LZW (TIFF 6.0 section 13): codes of 9 to 12 bits, most
//! significant bit first, code 256 clears the table and 257 ends the data.
//! Unlike GIF's, the code width grows one code early: the decoder switches
//! to 10 bits once table entry 510 has been added, and so on.

const CLEAR: usize = 256;
const END: usize = 257;
const FIRST: usize = 258;
const MAX_CODES: usize = 4096;

/// Decompress `data` into at most `limit` bytes. A damaged or truncated
/// stream gives what was decoded before the damage.
pub(super) fn decode(data: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(limit.min(data.len().saturating_mul(4)));
    // The table holds each string as its last byte and the code of the
    // string without it; `first` is the string's first byte, `len` its length.
    let mut prefix = vec![0u16; MAX_CODES];
    let mut suffix = vec![0u8; MAX_CODES];
    let mut first = vec![0u8; MAX_CODES];
    let mut len = vec![0u32; MAX_CODES];
    for i in 0..256 {
        suffix[i] = i as u8;
        first[i] = i as u8;
        len[i] = 1;
    }
    let mut next = FIRST;
    let mut width = 9u32;
    let mut old: Option<usize> = None;
    let (mut acc, mut nbits, mut pos) = (0u32, 0u32, 0usize);
    while out.len() < limit {
        while nbits < width {
            let Some(&b) = data.get(pos) else { return out };
            acc = acc << 8 | u32::from(b);
            nbits += 8;
            pos += 1;
        }
        nbits -= width;
        let code = ((acc >> nbits) & ((1 << width) - 1)) as usize;
        acc &= (1 << nbits) - 1;
        if code == CLEAR {
            next = FIRST;
            width = 9;
            old = None;
            continue;
        }
        if code == END {
            break;
        }
        let Some(prev) = old else {
            // The first code after a clear is a literal.
            if code >= 256 {
                break;
            }
            out.push(code as u8);
            old = Some(code);
            continue;
        };
        let start = out.len();
        let (string, first_byte) = if code < next {
            (code, first[code])
        } else if code == next {
            // The string being defined: the previous one plus its own first byte.
            (prev, first[prev])
        } else {
            break;
        };
        // Write the string backwards into place.
        let n = len[string] as usize;
        out.resize(start + n, 0);
        let mut c = string;
        for i in (0..n).rev() {
            out[start + i] = suffix[c];
            c = usize::from(prefix[c]);
        }
        if code == next {
            out.push(first_byte);
        }
        if next < MAX_CODES {
            prefix[next] = prev as u16;
            suffix[next] = first_byte;
            first[next] = first[prev];
            len[next] = len[prev] + 1;
            next += 1;
            if next + 1 >= 1 << width && width < 12 {
                width += 1;
            }
        }
        old = Some(code);
    }
    out.truncate(limit);
    out
}
