//! The compressed ICC profile (ISO/IEC 18181-1 annex B): entropy-coded
//! bytes, then a stream of commands and data that predicts the header, the
//! tag table and common tag contents.

use super::Result;
use super::bits::BitReader;
use super::entropy::Histograms;
use crate::ImageError;

fn invalid() -> ImageError {
    ImageError::Invalid("JPEG XL: bad ICC profile")
}

fn kind1(b: u8) -> usize {
    match b {
        b'a'..=b'z' | b'A'..=b'Z' => 0,
        b'0'..=b'9' | b'.' | b',' => 1,
        0 => 2,
        1 => 3,
        2..=15 => 4,
        255 => 6,
        241..=254 => 5,
        _ => 7,
    }
}

fn kind2(b: u8) -> usize {
    match b {
        b'a'..=b'z' | b'A'..=b'Z' => 0,
        b'0'..=b'9' | b'.' | b',' => 1,
        0..=15 => 2,
        241..=255 => 3,
        _ => 4,
    }
}

/// Cap on encoded/decoded ICC profile bytes (16 MiB covers real RGB/CMYK
/// 3D-CLUT profiles while blocking multi-hundred-MB allocation/CPU bombs).
const MAX_ICC_SIZE: usize = 16 * 1024 * 1024;

/// Read the encoded profile and reconstruct it.
pub(crate) fn read(br: &mut BitReader) -> Result<Vec<u8>> {
    let size = br.u64();
    if size > MAX_ICC_SIZE as u64 {
        return Err(ImageError::Unsupported("JPEG XL: ICC profile too large"));
    }
    let size = size as usize;
    // Bound expansion relative to the remaining compressed stream so a tiny
    // file cannot use LZ77 or 0-bit single-symbol codes to spin for millions
    // of iterations (e.g., 38 bytes decoding 256 MiB).
    let max_from_input = br.remaining_bytes().saturating_mul(256).max(65_536).min(MAX_ICC_SIZE);
    if size > max_from_input {
        return Err(ImageError::Unsupported("JPEG XL: ICC profile too large for input"));
    }
    let h = Histograms::read(br, 41)?;
    let mut dec = h.decoder(br)?;
    let mut enc = Vec::with_capacity(size.min(65_536));
    for i in 0..size {
        let ctx = if i <= 128 {
            0
        } else {
            let b1 = enc[i - 1];
            let b2 = enc[i - 2];
            1 + kind1(b1) + kind2(b2) * 8
        };
        let v = dec.read(br, ctx);
        if v > 255 {
            return Err(invalid());
        }
        enc.push(v as u8);
        if i % 4096 == 0 && br.overrun() {
            return Err(ImageError::Truncated);
        }
    }
    br.check()?;
    dec.check_final()?;
    unpredict(&enc)
}

fn varint(data: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let b = *data.get(*pos).ok_or_else(invalid)?;
        *pos += 1;
        v |= u64::from(b & 127) << shift;
        if b & 128 == 0 {
            return Ok(v);
        }
        shift += 7;
        if shift >= 63 {
            return Err(invalid());
        }
    }
}

const TAGS: [&[u8; 4]; 17] = [
    b"cprt", b"wtpt", b"bkpt", b"rXYZ", b"gXYZ", b"bXYZ", b"kXYZ", b"rTRC", b"gTRC", b"bTRC", b"kTRC", b"chad", b"desc", b"chrm",
    b"dmnd", b"dmdd", b"lumi",
];
const TYPES: [&[u8; 4]; 8] = [b"XYZ ", b"desc", b"text", b"mluc", b"para", b"curv", b"sf32", b"gbd "];

fn shuffle(data: &mut [u8], width: usize) {
    let size = data.len();
    let height = size.div_ceil(width);
    let mut out = vec![0u8; size];
    let (mut s, mut j) = (0, 0);
    for o in out.iter_mut() {
        *o = data[j];
        j += height;
        if j >= size {
            s += 1;
            j = s;
        }
    }
    data.copy_from_slice(&out);
}

fn be(data: &[u8], at: usize, width: usize) -> u64 {
    data[at..at + width].iter().fold(0u64, |a, &b| a << 8 | u64::from(b))
}

fn unpredict(enc: &[u8]) -> Result<Vec<u8>> {
    let mut pos = 0;
    let osize = varint(enc, &mut pos)?;
    let csize = varint(enc, &mut pos)?;
    if osize > MAX_ICC_SIZE as u64 {
        return Err(invalid());
    }
    let osize = osize as usize;
    let csize = usize::try_from(csize).map_err(|_| invalid())?;
    let mut cpos = pos;
    let cend = cpos.checked_add(csize).filter(|&e| e <= enc.len()).ok_or_else(invalid)?;
    let mut dpos = cend;
    let mut out: Vec<u8> = Vec::with_capacity(osize.min(65_536));
    // Header.
    let mut header = [0u8; 128];
    header[0..4].copy_from_slice(&(osize as u32).to_be_bytes());
    header[8] = 4;
    header[12..16].copy_from_slice(b"mntr");
    header[16..20].copy_from_slice(b"RGB ");
    header[20..24].copy_from_slice(b"XYZ ");
    header[36..40].copy_from_slice(b"acsp");
    header[68..80].copy_from_slice(&[0, 0, 246, 214, 0, 1, 0, 0, 0, 0, 211, 45]);
    for i in 0..=128 {
        if out.len() == osize {
            return if cpos == cend && dpos == enc.len() { Ok(out) } else { Err(invalid()) };
        }
        if i == 128 {
            break;
        }
        if i == 8 && out.len() >= 8 {
            header[80..84].copy_from_slice(&out[4..8]);
        }
        if i == 41 && out.len() >= 41 {
            if out[40] == b'A' {
                header[41..44].copy_from_slice(b"PPL");
            }
            if out[40] == b'M' {
                header[41..44].copy_from_slice(b"SFT");
            }
        }
        if i == 42 && out.len() >= 42 {
            if out[40] == b'S' && out[41] == b'G' {
                header[42..44].copy_from_slice(b"I ");
            }
            if out[40] == b'S' && out[41] == b'U' {
                header[42..44].copy_from_slice(b"NW");
            }
        }
        let e = *enc.get(dpos).ok_or_else(invalid)?;
        dpos += 1;
        out.push(e.wrapping_add(header[i]));
    }
    if cpos >= cend {
        return Err(invalid());
    }
    // Tag table.
    let numtags = varint(enc, &mut cpos)?;
    if numtags != 0 {
        let numtags = numtags - 1;
        if numtags > 1 << 20 {
            return Err(invalid());
        }
        out.extend_from_slice(&(numtags as u32).to_be_bytes());
        let mut prev_start = 128 + numtags * 12;
        let mut prev_size = 0u64;
        loop {
            if out.len() > osize || cpos > cend {
                return Err(invalid());
            }
            if cpos == cend {
                break;
            }
            let command = enc[cpos];
            cpos += 1;
            let code = command & 63;
            let tag: [u8; 4] = match code {
                0 => break,
                1 => {
                    let t = enc.get(dpos..dpos + 4).ok_or_else(invalid)?;
                    dpos += 4;
                    t.try_into().unwrap()
                }
                2 => *b"rTRC",
                3 => *b"rXYZ",
                c if (4..4 + TAGS.len() as u8).contains(&c) => *TAGS[(c - 4) as usize],
                _ => return Err(invalid()),
            };
            out.extend_from_slice(&tag);
            let mut size = prev_size;
            if matches!(&tag, b"rXYZ" | b"gXYZ" | b"bXYZ" | b"kXYZ" | b"wtpt" | b"bkpt" | b"lumi") {
                size = 20;
            }
            let start = if command & 64 != 0 { varint(enc, &mut cpos)? } else { prev_start + prev_size };
            if command & 128 != 0 {
                size = varint(enc, &mut cpos)?;
            }
            if start > u32::MAX as u64 || size > u32::MAX as u64 {
                return Err(invalid());
            }
            out.extend_from_slice(&(start as u32).to_be_bytes());
            out.extend_from_slice(&(size as u32).to_be_bytes());
            prev_start = start;
            prev_size = size;
            if code == 2 {
                for t in [b"gTRC", b"bTRC"] {
                    out.extend_from_slice(t);
                    out.extend_from_slice(&(start as u32).to_be_bytes());
                    out.extend_from_slice(&(size as u32).to_be_bytes());
                }
            }
            if code == 3 {
                if start + 2 * size > u32::MAX as u64 {
                    return Err(invalid());
                }
                for (k, t) in [b"gXYZ", b"bXYZ"].iter().enumerate() {
                    out.extend_from_slice(*t);
                    out.extend_from_slice(&((start + size * (k as u64 + 1)) as u32).to_be_bytes());
                    out.extend_from_slice(&(size as u32).to_be_bytes());
                }
            }
        }
    }
    // Main content.
    loop {
        if out.len() > osize || cpos > cend {
            return Err(invalid());
        }
        if cpos == cend {
            break;
        }
        let command = enc[cpos];
        cpos += 1;
        match command {
            1 => {
                let num = varint(enc, &mut cpos)? as usize;
                let d = enc.get(dpos..dpos.checked_add(num).ok_or_else(invalid)?).ok_or_else(invalid)?;
                out.extend_from_slice(d);
                dpos += num;
            }
            2 | 3 => {
                let num = varint(enc, &mut cpos)? as usize;
                let mut d = enc.get(dpos..dpos.checked_add(num).ok_or_else(invalid)?).ok_or_else(invalid)?.to_vec();
                shuffle(&mut d, if command == 2 { 2 } else { 4 });
                out.extend_from_slice(&d);
                dpos += num;
            }
            4 => {
                let flags = *enc.get(cpos).ok_or_else(invalid)?;
                cpos += 1;
                let width = (flags & 3) as usize + 1;
                let order = (flags >> 2) & 3;
                if width == 3 || order == 3 {
                    return Err(invalid());
                }
                let mut stride = width as u64;
                if flags & 16 != 0 {
                    stride = varint(enc, &mut cpos)?;
                    if stride < width as u64 {
                        return Err(invalid());
                    }
                }
                if out.is_empty() || ((out.len() as u64 - 1) >> 2) < stride {
                    return Err(invalid());
                }
                let stride = stride as usize;
                let num = varint(enc, &mut cpos)? as usize;
                let mut d = enc.get(dpos..dpos.checked_add(num).ok_or_else(invalid)?).ok_or_else(invalid)?.to_vec();
                if width > 1 {
                    shuffle(&mut d, width);
                }
                let start = out.len();
                for (i, &v) in d.iter().enumerate() {
                    let p = start + i;
                    let base = start + (i & !(width - 1));
                    let pred = if width == 1 {
                        let p1 = u64::from(out[p - stride]);
                        let p2 = u64::from(out[p - stride * 2]);
                        let p3 = u64::from(out[p - stride * 3]);
                        let pr = match order {
                            0 => p1,
                            1 => (2 * p1).wrapping_sub(p2),
                            _ => (3 * p1).wrapping_sub(3 * p2).wrapping_add(p3),
                        };
                        pr as u8
                    } else {
                        let p1 = be(&out, base - stride, width);
                        let p2 = be(&out, base - stride * 2, width);
                        let p3 = be(&out, base - stride * 3, width);
                        let pr = match order {
                            0 => p1,
                            1 => (2 * p1).wrapping_sub(p2),
                            _ => (3 * p1).wrapping_sub(3 * p2).wrapping_add(p3),
                        };
                        let shift = 8 * (width - 1 - (i & (width - 1)));
                        (pr >> shift) as u8
                    };
                    out.push(pred.wrapping_add(v));
                }
                dpos += num;
            }
            10 => {
                out.extend_from_slice(b"XYZ \0\0\0\0");
                let d = enc.get(dpos..dpos + 12).ok_or_else(invalid)?;
                out.extend_from_slice(d);
                dpos += 12;
            }
            c if (16..16 + TYPES.len() as u8).contains(&c) => {
                out.extend_from_slice(TYPES[(c - 16) as usize]);
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
            _ => return Err(invalid()),
        }
    }
    if dpos != enc.len() || out.len() != osize {
        return Err(invalid());
    }
    Ok(out)
}
