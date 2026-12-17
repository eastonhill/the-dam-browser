//! The two checksums used by the zlib and gzip containers.

/// Slicing-by-16 tables for the reflected CRC-32 polynomial 0xedb88320.
const CRC_TABLES: [[u32; 256]; 16] = {
    let mut t = [[0u32; 256]; 16];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut k = 1;
        while k < 16 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            k += 1;
        }
        i += 1;
    }
    t
};

/// CRC-32 as used by gzip and PNG (RFC 1952 section 8).
pub fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// Continue a CRC-32 over more data: `crc32_update(crc32(a), b) == crc32(a ++ b)`.
pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut crc = !crc;
    let (chunks, rest) = data.as_chunks::<16>();
    for c in chunks {
        let w0 = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let w1 = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        let w2 = u32::from_le_bytes([c[8], c[9], c[10], c[11]]);
        let w3 = u32::from_le_bytes([c[12], c[13], c[14], c[15]]);
        let byte = |w: u32, i: u32| (w >> (8 * i) & 0xff) as usize;
        crc = t[15][byte(w0, 0)]
            ^ t[14][byte(w0, 1)]
            ^ t[13][byte(w0, 2)]
            ^ t[12][byte(w0, 3)]
            ^ t[11][byte(w1, 0)]
            ^ t[10][byte(w1, 1)]
            ^ t[9][byte(w1, 2)]
            ^ t[8][byte(w1, 3)]
            ^ t[7][byte(w2, 0)]
            ^ t[6][byte(w2, 1)]
            ^ t[5][byte(w2, 2)]
            ^ t[4][byte(w2, 3)]
            ^ t[3][byte(w3, 0)]
            ^ t[2][byte(w3, 1)]
            ^ t[1][byte(w3, 2)]
            ^ t[0][byte(w3, 3)];
    }
    for &b in rest {
        crc = (crc >> 8) ^ t[0][((crc ^ u32::from(b)) & 0xff) as usize];
    }
    !crc
}

/// Adler-32 (RFC 1950 section 8.2).
pub fn adler32(data: &[u8]) -> u32 {
    adler32_update(1, data)
}

/// Continue an Adler-32 over more data: `adler32_update(adler32(a), b) == adler32(a ++ b)`.
pub fn adler32_update(adler: u32, data: &[u8]) -> u32 {
    let mut a = adler & 0xffff;
    let mut b = adler >> 16;
    // 5552 is the most bytes that can be summed before `b` could overflow.
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}
