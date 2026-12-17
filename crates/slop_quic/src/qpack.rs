//! QPACK Header Compression for HTTP/3 (RFC 9204).
//!
//! Implements the full 99-entry QPACK Static Table (Appendix A), RFC 7541 Appendix B
//! Huffman encoding/decoding, prefix integers, and static + literal field section
//! encoding/decoding (`SETTINGS_QPACK_MAX_TABLE_CAPACITY = 0` avoids dynamic-table
//! stream head-of-line blocking, while dynamic table decoding is also supported if
//! an encoder stream feeds entries).

use crate::QuicError;
use std::collections::VecDeque;
use std::sync::OnceLock;

pub type Header = (Vec<u8>, Vec<u8>);

/// RFC 9204 Appendix A — Complete 99-entry QPACK Static Table (indices 0..=98).
pub static STATIC_TABLE: [(&str, &str); 99] = [
    (":authority", ""),                                      // 0
    (":path", "/"),                                          // 1
    ("age", "0"),                                            // 2
    ("content-disposition", ""),                             // 3
    ("content-length", "0"),                                 // 4
    ("cookie", ""),                                          // 5
    ("date", ""),                                            // 6
    ("etag", ""),                                            // 7
    ("if-modified-since", ""),                               // 8
    ("if-none-match", ""),                                   // 9
    ("last-modified", ""),                                   // 10
    ("link", ""),                                            // 11
    ("location", ""),                                        // 12
    ("referer", ""),                                         // 13
    ("set-cookie", ""),                                      // 14
    (":method", "CONNECT"),                                  // 15
    (":method", "DELETE"),                                   // 16
    (":method", "GET"),                                      // 17
    (":method", "HEAD"),                                     // 18
    (":method", "OPTIONS"),                                  // 19
    (":method", "POST"),                                     // 20
    (":method", "PUT"),                                      // 21
    (":scheme", "http"),                                     // 22
    (":scheme", "https"),                                    // 23
    (":status", "103"),                                      // 24
    (":status", "200"),                                      // 25
    (":status", "304"),                                      // 26
    (":status", "404"),                                      // 27
    (":status", "503"),                                      // 28
    ("accept", "*/*"),                                       // 29
    ("accept", "application/dns-message"),                   // 30
    ("accept-encoding", "gzip, deflate, br"),                // 31
    ("accept-ranges", "bytes"),                              // 32
    ("access-control-allow-headers", "cache-control"),       // 33
    ("access-control-allow-headers", "content-type"),        // 34
    ("access-control-allow-origin", "*"),                    // 35
    ("cache-control", "max-age=0"),                          // 36
    ("cache-control", "max-age=2592000"),                    // 37
    ("cache-control", "max-age=604800"),                     // 38
    ("cache-control", "no-cache"),                           // 39
    ("cache-control", "no-store"),                           // 40
    ("cache-control", "public, max-age=31536000"),           // 41
    ("content-encoding", "br"),                              // 42
    ("content-encoding", "gzip"),                            // 43
    ("content-type", "application/dns-message"),             // 44
    ("content-type", "application/javascript"),              // 45
    ("content-type", "application/json"),                    // 46
    ("content-type", "application/x-www-form-urlencoded"),   // 47
    ("content-type", "image/gif"),                           // 48
    ("content-type", "image/jpeg"),                          // 49
    ("content-type", "image/png"),                           // 50
    ("content-type", "text/css"),                            // 51
    ("content-type", "text/html; charset=utf-8"),            // 52
    ("content-type", "text/plain"),                          // 53
    ("content-type", "text/plain;charset=utf-8"),            // 54
    ("range", "bytes=0-"),                                   // 55
    ("strict-transport-security", "max-age=31536000"),       // 56
    ("strict-transport-security", "max-age=31536000; includesubdomains"), // 57
    ("strict-transport-security", "max-age=31536000; includesubdomains; preload"), // 58
    ("vary", "accept-encoding"),                             // 59
    ("vary", "origin"),                                      // 60
    ("x-content-type-options", "nosniff"),                   // 61
    ("x-xss-protection", "1; mode=block"),                   // 62
    (":status", "100"),                                      // 63
    (":status", "204"),                                      // 64
    (":status", "206"),                                      // 65
    (":status", "302"),                                      // 66
    (":status", "400"),                                      // 67
    (":status", "403"),                                      // 68
    (":status", "421"),                                      // 69
    (":status", "425"),                                      // 70
    (":status", "500"),                                      // 71
    ("accept-language", ""),                                 // 72
    ("access-control-allow-credentials", "FALSE"),           // 73
    ("access-control-allow-credentials", "TRUE"),            // 74
    ("access-control-allow-headers", "*"),                   // 75
    ("access-control-allow-methods", "get"),                 // 76
    ("access-control-allow-methods", "get, post, options"),  // 77
    ("access-control-allow-methods", "options"),             // 78
    ("access-control-expose-headers", "content-length"),     // 79
    ("access-control-request-headers", "content-type"),      // 80
    ("access-control-request-method", "get"),                // 81
    ("access-control-request-method", "post"),               // 82
    ("alt-svc", "clear"),                                    // 83
    ("authorization", ""),                                   // 84
    ("content-security-policy", "script-src 'none'; object-src 'none'; base-uri 'none'"), // 85
    ("early-data", "1"),                                     // 86
    ("expect-ct", ""),                                       // 87
    ("forwarded", ""),                                       // 88
    ("if-range", ""),                                        // 89
    ("origin", ""),                                          // 90
    ("purpose", "prefetch"),                                 // 91
    ("server", ""),                                          // 92
    ("timing-allow-origin", "*"),                            // 93
    ("upgrade-insecure-requests", "1"),                      // 94
    ("user-agent", ""),                                      // 95
    ("x-forwarded-for", ""),                                 // 96
    ("x-frame-options", "deny"),                             // 97
    ("x-frame-options", "sameorigin"),                       // 98
];

/// Encode a QPACK/HPACK prefix integer (RFC 7541 §5.1).
pub fn encode_int(out: &mut Vec<u8>, first_bits: u8, prefix: u8, value: usize) {
    let mask = ((1usize << prefix) - 1) as usize;
    if value < mask {
        out.push(first_bits | (value as u8));
        return;
    }
    out.push(first_bits | (mask as u8));
    let mut rem = value - mask;
    while rem >= 128 {
        out.push(((rem & 0x7f) as u8) | 0x80);
        rem >>= 7;
    }
    out.push(rem as u8);
}

/// Decode a QPACK/HPACK prefix integer from `buf` at `*pos`.
pub fn decode_int(buf: &[u8], pos: &mut usize, prefix: u8) -> Result<usize, QuicError> {
    let first = *buf.get(*pos).ok_or(QuicError::UnexpectedEof)?;
    *pos += 1;
    let mask = (1usize << prefix) - 1;
    let mut val = (first as usize) & mask;
    if val < mask {
        return Ok(val);
    }
    let mut shift = 0u32;
    loop {
        let b = *buf.get(*pos).ok_or(QuicError::UnexpectedEof)?;
        *pos += 1;
        if shift > 28 {
            return Err(QuicError::H3("QPACK integer overflow".into()));
        }
        val = val
            .checked_add(((b & 0x7f) as usize) << shift)
            .ok_or_else(|| QuicError::H3("QPACK integer overflow".into()))?;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
    }
}

fn encode_string(out: &mut Vec<u8>, first_bits: u8, prefix: u8, s: &[u8]) {
    let mut huff = Vec::new();
    huffman_encode(&mut huff, s);
    let h_bit = 1u8 << prefix;
    if huff.len() < s.len() {
        encode_int(out, first_bits | h_bit, prefix, huff.len());
        out.extend_from_slice(&huff);
    } else {
        encode_int(out, first_bits, prefix, s.len());
        out.extend_from_slice(s);
    }
}

fn decode_string(buf: &[u8], pos: &mut usize, prefix: u8) -> Result<Vec<u8>, QuicError> {
    let first = *buf.get(*pos).ok_or(QuicError::UnexpectedEof)?;
    let huffman = (first & (1u8 << prefix)) != 0;
    let len = decode_int(buf, pos, prefix)?;
    let end = pos.checked_add(len).ok_or(QuicError::UnexpectedEof)?;
    if end > buf.len() {
        return Err(QuicError::UnexpectedEof);
    }
    let raw = &buf[*pos..end];
    *pos = end;
    if huffman {
        huffman_decode(raw)
    } else {
        Ok(raw.to_vec())
    }
}

/// Encode an HTTP/3 header block using QPACK Static Table + Literal representations (RIC=0).
pub fn encode_headers(headers: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    // Field Section Prefix (RFC 9204 §4.5.1): Required Insert Count = 0, S = 0, Delta Base = 0.
    out.push(0x00);
    out.push(0x00);

    for &(name, value) in headers {
        let name_b = name.as_bytes();
        // 1. Exact static match -> Indexed Field Line (1 1 Index(6+))
        if let Some(idx) = STATIC_TABLE
            .iter()
            .position(|&(n, v)| n.as_bytes() == name_b && v.as_bytes() == value)
        {
            encode_int(&mut out, 0xc0, 6, idx);
            continue;
        }
        // 2. Name-only static match -> Literal Field Line With Name Reference (0 1 N=0 T=1 Index(4+))
        if let Some(idx) = STATIC_TABLE.iter().position(|&(n, _)| n.as_bytes() == name_b) {
            encode_int(&mut out, 0x50, 4, idx);
            encode_string(&mut out, 0x00, 7, value);
            continue;
        }
        // 3. Literal Field Line With Literal Name (0 0 1 N=0 H Name(3+), H Value(7+))
        encode_string(&mut out, 0x20, 3, name_b);
        encode_string(&mut out, 0x00, 7, value);
    }
    out
}

/// Stateful QPACK decoder (supports both Static Table and optional Dynamic Table).
#[derive(Default)]
pub struct QpackDecoder {
    dynamic: VecDeque<Header>,
    dynamic_size: usize,
    max_capacity: usize,
    insert_count: usize,
}

impl QpackDecoder {
    pub fn new(max_capacity: usize) -> Self {
        Self {
            dynamic: VecDeque::new(),
            dynamic_size: 0,
            max_capacity,
            insert_count: 0,
        }
    }

    /// Decode an HTTP/3 HEADERS frame payload into a list of `(name, value)` pairs.
    pub fn decode(&self, buf: &[u8]) -> Result<Vec<Header>, QuicError> {
        let mut pos = 0usize;
        let enc_ric = decode_int(buf, &mut pos, 8)?;
        let ric = if enc_ric == 0 {
            0
        } else {
            // Decode Required Insert Count (RFC 9204 §4.5.1.1).
            if self.max_capacity == 0 {
                return Err(QuicError::H3("QPACK non-zero RIC with 0 capacity".into()));
            }
            let max_entries = self.max_capacity / 32;
            let full_range = 2 * max_entries;
            if enc_ric > full_range {
                return Err(QuicError::H3("QPACK invalid encoded RIC".into()));
            }
            let max_val = self.insert_count + max_entries;
            let max_wrapped = (max_val / full_range) * full_range;
            let mut req = max_wrapped + enc_ric - 1;
            if req > max_val {
                if req <= full_range {
                    return Err(QuicError::H3("QPACK RIC underflow".into()));
                }
                req -= full_range;
            }
            if req == 0 {
                return Err(QuicError::H3("QPACK decoded RIC is 0".into()));
            }
            req
        };

        let sign_byte = *buf.get(pos).ok_or(QuicError::UnexpectedEof)?;
        let sign = (sign_byte & 0x80) != 0;
        let delta_base = decode_int(buf, &mut pos, 7)?;
        let base = if !sign {
            ric.checked_add(delta_base)
                .ok_or_else(|| QuicError::H3("QPACK base overflow".into()))?
        } else {
            ric.checked_sub(delta_base + 1)
                .ok_or_else(|| QuicError::H3("QPACK base underflow".into()))?
        };

        let mut headers = Vec::new();
        while pos < buf.len() {
            let b = buf[pos];
            if (b & 0x80) != 0 {
                // Indexed Field Line (1 T Index(6+))
                let is_static = (b & 0x40) != 0;
                let idx = decode_int(buf, &mut pos, 6)?;
                if is_static {
                    let &(n, v) = STATIC_TABLE
                        .get(idx)
                        .ok_or_else(|| QuicError::H3(format!("QPACK bad static idx {idx}")))?;
                    headers.push((n.as_bytes().to_vec(), v.as_bytes().to_vec()));
                } else {
                    let abs = base
                        .checked_sub(idx + 1)
                        .ok_or_else(|| QuicError::H3("QPACK bad relative idx".into()))?;
                    headers.push(self.get_dynamic(abs)?);
                }
            } else if (b & 0xc0) == 0x40 {
                // Literal Field Line With Name Reference (0 1 N T Index(4+))
                let is_static = (b & 0x10) != 0;
                let idx = decode_int(buf, &mut pos, 4)?;
                let name = if is_static {
                    STATIC_TABLE
                        .get(idx)
                        .ok_or_else(|| QuicError::H3(format!("QPACK bad static name idx {idx}")))?
                        .0
                        .as_bytes()
                        .to_vec()
                } else {
                    let abs = base
                        .checked_sub(idx + 1)
                        .ok_or_else(|| QuicError::H3("QPACK bad relative name idx".into()))?;
                    self.get_dynamic(abs)?.0
                };
                let value = decode_string(buf, &mut pos, 7)?;
                headers.push((name, value));
            } else if (b & 0xe0) == 0x20 {
                // Literal Field Line With Literal Name (0 0 1 N H Name(3+), H Value(7+))
                let name = decode_string(buf, &mut pos, 3)?;
                let value = decode_string(buf, &mut pos, 7)?;
                headers.push((name, value));
            } else if (b & 0xf0) == 0x10 {
                // Indexed Field Line With Post-Base Index (0 0 0 1 Index(4+))
                let idx = decode_int(buf, &mut pos, 4)?;
                let abs = base
                    .checked_add(idx)
                    .ok_or_else(|| QuicError::H3("QPACK post-base overflow".into()))?;
                headers.push(self.get_dynamic(abs)?);
            } else {
                // Literal Field Line With Post-Base Name Reference (0 0 0 0 N Index(3+))
                let idx = decode_int(buf, &mut pos, 3)?;
                let abs = base
                    .checked_add(idx)
                    .ok_or_else(|| QuicError::H3("QPACK post-base name overflow".into()))?;
                let name = self.get_dynamic(abs)?.0;
                let value = decode_string(buf, &mut pos, 7)?;
                headers.push((name, value));
            }
        }
        Ok(headers)
    }

    fn get_dynamic(&self, abs_idx: usize) -> Result<Header, QuicError> {
        let dropped = self.insert_count.saturating_sub(self.dynamic.len());
        if abs_idx < dropped || abs_idx >= self.insert_count {
            return Err(QuicError::H3(format!("QPACK missing dynamic entry {abs_idx}")));
        }
        let offset = self.insert_count - 1 - abs_idx;
        self.dynamic
            .get(offset)
            .cloned()
            .ok_or_else(|| QuicError::H3("QPACK dynamic index out of bounds".into()))
    }

    /// Process bytes received on the QPACK encoder unidirectional stream (type `0x02`).
    pub fn process_encoder_stream(&mut self, buf: &[u8]) -> Result<usize, QuicError> {
        let mut pos = 0usize;
        while pos < buf.len() {
            let start = pos;
            let b = buf[pos];
            let res: Result<(), QuicError> = if (b & 0x80) != 0 {
                // Insert With Name Reference (1 T Index(6+))
                let is_static = (b & 0x40) != 0;
                decode_int(buf, &mut pos, 6).and_then(|idx| {
                    let name = if is_static {
                        STATIC_TABLE
                            .get(idx)
                            .ok_or_else(|| QuicError::H3("QPACK bad enc static idx".into()))?
                            .0
                            .as_bytes()
                            .to_vec()
                    } else {
                        let abs = self
                            .insert_count
                            .checked_sub(idx + 1)
                            .ok_or_else(|| QuicError::H3("QPACK bad enc dyn idx".into()))?;
                        self.get_dynamic(abs)?.0
                    };
                    let val = decode_string(buf, &mut pos, 7)?;
                    self.insert_dynamic(name, val);
                    Ok(())
                })
            } else if (b & 0xc0) == 0x40 {
                // Insert With Literal Name (0 1 H Name(5+), H Value(7+))
                decode_string(buf, &mut pos, 5).and_then(|name| {
                    let val = decode_string(buf, &mut pos, 7)?;
                    self.insert_dynamic(name, val);
                    Ok(())
                })
            } else if (b & 0xe0) == 0x20 {
                // Set Dynamic Table Capacity (0 0 1 Cap(5+))
                decode_int(buf, &mut pos, 5).map(|cap| {
                    self.max_capacity = cap;
                    self.evict();
                })
            } else {
                // Duplicate (0 0 0 Index(5+))
                decode_int(buf, &mut pos, 5).and_then(|idx| {
                    let abs = self
                        .insert_count
                        .checked_sub(idx + 1)
                        .ok_or_else(|| QuicError::H3("QPACK bad duplicate idx".into()))?;
                    let (n, v) = self.get_dynamic(abs)?;
                    self.insert_dynamic(n, v);
                    Ok(())
                })
            };
            match res {
                Ok(()) => {}
                Err(QuicError::UnexpectedEof) => {
                    pos = start;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(pos)
    }

    fn insert_dynamic(&mut self, name: Vec<u8>, val: Vec<u8>) {
        let entry_sz = name.len() + val.len() + 32;
        self.insert_count += 1;
        if entry_sz > self.max_capacity {
            self.dynamic.clear();
            self.dynamic_size = 0;
            return;
        }
        self.dynamic_size += entry_sz;
        self.dynamic.push_front((name, val));
        self.evict();
    }

    fn evict(&mut self) {
        while self.dynamic_size > self.max_capacity {
            if let Some((n, v)) = self.dynamic.pop_back() {
                self.dynamic_size = self.dynamic_size.saturating_sub(n.len() + v.len() + 32);
            } else {
                break;
            }
        }
    }
}

pub fn huffman_encode(out: &mut Vec<u8>, s: &[u8]) {
    let mut acc: u64 = 0;
    let mut nbits = 0u32;
    for &b in s {
        let (code, len) = HUFFMAN[b as usize];
        acc = (acc << len) | (code as u64);
        nbits += len as u32;
        while nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
        acc &= (1u64 << nbits) - 1;
    }
    if nbits > 0 {
        out.push(((acc << (8 - nbits)) as u8) | (0xFF >> nbits));
    }
}

struct Canonical {
    first: [u32; 31],
    count: [u32; 31],
    offset: [u32; 31],
    symbols: Vec<u16>,
}

fn canonical() -> &'static Canonical {
    static TABLES: OnceLock<Canonical> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut symbols: Vec<u16> = (0..257).collect();
        symbols.sort_by_key(|&s| (HUFFMAN[s as usize].1, s));
        let mut c = Canonical {
            first: [0; 31],
            count: [0; 31],
            offset: [0; 31],
            symbols,
        };
        for (i, &s) in c.symbols.iter().enumerate() {
            let (code, len) = HUFFMAN[s as usize];
            let len = len as usize;
            if c.count[len] == 0 {
                c.first[len] = code;
                c.offset[len] = i as u32;
            }
            c.count[len] += 1;
        }
        c
    })
}

pub fn huffman_decode(data: &[u8]) -> Result<Vec<u8>, QuicError> {
    let t = canonical();
    let mut out = Vec::with_capacity(data.len() * 8 / 5);
    let mut code: u32 = 0;
    let mut len = 0usize;
    for &byte in data {
        for bit in (0..8).rev() {
            code = (code << 1) | (((byte >> bit) & 1) as u32);
            len += 1;
            if len > 30 {
                return Err(QuicError::H3("bad QPACK Huffman code".into()));
            }
            if t.count[len] > 0 && code >= t.first[len] && code - t.first[len] < t.count[len] {
                let symbol = t.symbols[(t.offset[len] + code - t.first[len]) as usize];
                if symbol == 256 {
                    return Err(QuicError::H3("EOS in QPACK Huffman string".into()));
                }
                out.push(symbol as u8);
                code = 0;
                len = 0;
            }
        }
    }
    if len > 7 || code != (1u32 << len) - 1 {
        return Err(QuicError::H3("bad QPACK Huffman padding".into()));
    }
    Ok(out)
}

/// RFC 7541 Appendix B Huffman code table (also used by QPACK RFC 9204 §4.1.2).
static HUFFMAN: [(u32, u8); 257] = [
    (0x1ff8, 13), (0x7fffd8, 23), (0xfffffe2, 28), (0xfffffe3, 28), (0xfffffe4, 28), (0xfffffe5, 28),
    (0xfffffe6, 28), (0xfffffe7, 28), (0xfffffe8, 28), (0xffffea, 24), (0x3ffffffc, 30), (0xfffffe9, 28),
    (0xfffffea, 28), (0x3ffffffd, 30), (0xfffffeb, 28), (0xfffffec, 28), (0xfffffed, 28), (0xfffffee, 28),
    (0xfffffef, 28), (0xffffff0, 28), (0xffffff1, 28), (0xffffff2, 28), (0x3ffffffe, 30), (0xffffff3, 28),
    (0xffffff4, 28), (0xffffff5, 28), (0xffffff6, 28), (0xffffff7, 28), (0xffffff8, 28), (0xffffff9, 28),
    (0xffffffa, 28), (0xffffffb, 28), (0x14, 6), (0x3f8, 10), (0x3f9, 10), (0xffa, 12),
    (0x1ff9, 13), (0x15, 6), (0xf8, 8), (0x7fa, 11), (0x3fa, 10), (0x3fb, 10),
    (0xf9, 8), (0x7fb, 11), (0xfa, 8), (0x16, 6), (0x17, 6), (0x18, 6),
    (0x0, 5), (0x1, 5), (0x2, 5), (0x19, 6), (0x1a, 6), (0x1b, 6),
    (0x1c, 6), (0x1d, 6), (0x1e, 6), (0x1f, 6), (0x5c, 7), (0xfb, 8),
    (0x7ffc, 15), (0x20, 6), (0xffb, 12), (0x3fc, 10), (0x1ffa, 13), (0x21, 6),
    (0x5d, 7), (0x5e, 7), (0x5f, 7), (0x60, 7), (0x61, 7), (0x62, 7),
    (0x63, 7), (0x64, 7), (0x65, 7), (0x66, 7), (0x67, 7), (0x68, 7),
    (0x69, 7), (0x6a, 7), (0x6b, 7), (0x6c, 7), (0x6d, 7), (0x6e, 7),
    (0x6f, 7), (0x70, 7), (0x71, 7), (0x72, 7), (0xfc, 8), (0x73, 7),
    (0xfd, 8), (0x1ffb, 13), (0x7fff0, 19), (0x1ffc, 13), (0x3ffc, 14), (0x22, 6),
    (0x7ffd, 15), (0x3, 5), (0x23, 6), (0x4, 5), (0x24, 6), (0x5, 5),
    (0x25, 6), (0x26, 6), (0x27, 6), (0x6, 5), (0x74, 7), (0x75, 7),
    (0x28, 6), (0x29, 6), (0x2a, 6), (0x7, 5), (0x2b, 6), (0x76, 7),
    (0x2c, 6), (0x8, 5), (0x9, 5), (0x2d, 6), (0x77, 7), (0x78, 7),
    (0x79, 7), (0x7a, 7), (0x7b, 7), (0x7ffe, 15), (0x7fc, 11), (0x3ffd, 14),
    (0x1ffd, 13), (0xffffffc, 28), (0xfffe6, 20), (0x3fffd2, 22), (0xfffe7, 20), (0xfffe8, 20),
    (0x3fffd3, 22), (0x3fffd4, 22), (0x3fffd5, 22), (0x7fffd9, 23), (0x3fffd6, 22), (0x7fffda, 23),
    (0x7fffdb, 23), (0x7fffdc, 23), (0x7fffdd, 23), (0x7fffde, 23), (0xffffeb, 24), (0x7fffdf, 23),
    (0xffffec, 24), (0xffffed, 24), (0x3fffd7, 22), (0x7fffe0, 23), (0xffffee, 24), (0x7fffe1, 23),
    (0x7fffe2, 23), (0x7fffe3, 23), (0x7fffe4, 23), (0x1fffdc, 21), (0x3fffd8, 22), (0x7fffe5, 23),
    (0x3fffd9, 22), (0x7fffe6, 23), (0x7fffe7, 23), (0xffffef, 24), (0x3fffda, 22), (0x1fffdd, 21),
    (0xfffe9, 20), (0x3fffdb, 22), (0x3fffdc, 22), (0x7fffe8, 23), (0x7fffe9, 23), (0x1fffde, 21),
    (0x7fffea, 23), (0x3fffdd, 22), (0x3fffde, 22), (0xfffff0, 24), (0x1fffdf, 21), (0x3fffdf, 22),
    (0x7fffeb, 23), (0x7fffec, 23), (0x1fffe0, 21), (0x1fffe1, 21), (0x3fffe0, 22), (0x1fffe2, 21),
    (0x7fffed, 23), (0x3fffe1, 22), (0x7fffee, 23), (0x7fffef, 23), (0xfffea, 20), (0x3fffe2, 22),
    (0x3fffe3, 22), (0x3fffe4, 22), (0x7ffff0, 23), (0x3fffe5, 22), (0x3fffe6, 22), (0x7ffff1, 23),
    (0x3ffffe0, 26), (0x3ffffe1, 26), (0xfffeb, 20), (0x7fff1, 19), (0x3fffe7, 22), (0x7ffff2, 23),
    (0x3fffe8, 22), (0x1ffffec, 25), (0x3ffffe2, 26), (0x3ffffe3, 26), (0x3ffffe4, 26), (0x7ffffde, 27),
    (0x7ffffdf, 27), (0x3ffffe5, 26), (0xfffff1, 24), (0x1ffffed, 25), (0x7fff2, 19), (0x1fffe3, 21),
    (0x3ffffe6, 26), (0x7ffffe0, 27), (0x7ffffe1, 27), (0x3ffffe7, 26), (0x7ffffe2, 27), (0xfffff2, 24),
    (0x1fffe4, 21), (0x1fffe5, 21), (0x3ffffe8, 26), (0x3ffffe9, 26), (0xffffffd, 28), (0x7ffffe3, 27),
    (0x7ffffe4, 27), (0x7ffffe5, 27), (0xfffec, 20), (0xfffff3, 24), (0xfffed, 20), (0x1fffe6, 21),
    (0x3fffe9, 22), (0x1fffe7, 21), (0x1fffe8, 21), (0x7ffff3, 23), (0x3fffea, 22), (0x3fffeb, 22),
    (0x1ffffee, 25), (0x1ffffef, 25), (0xfffff4, 24), (0xfffff5, 24), (0x3ffffea, 26), (0x7ffff4, 23),
    (0x3ffffeb, 26), (0x7ffffe6, 27), (0x3ffffec, 26), (0x3ffffed, 26), (0x7ffffe7, 27), (0x7ffffe8, 27),
    (0x7ffffe9, 27), (0x7ffffea, 27), (0x7ffffeb, 27), (0xffffffe, 28), (0x7ffffec, 27), (0x7ffffed, 27),
    (0x7ffffee, 27), (0x7ffffef, 27), (0x7fffff0, 27), (0x3ffffee, 26), (0x3fffffff, 30),
];
