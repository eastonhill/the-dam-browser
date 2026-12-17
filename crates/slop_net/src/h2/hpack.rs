//! HPACK, header compression for HTTP/2 (RFC 7541).
//!
//! Both decoder and stateful [`Encoder`] support the static and dynamic
//! tables, dynamic table size updates, all literal forms and Huffman-coded
//! strings. A stateless [`encode`] helper is also provided.

use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HpackError(pub &'static str);

/// RFC 7541 Appendix A.
static STATIC_TABLE: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// A decoded field: name and value as raw bytes.
pub type Field = (Vec<u8>, Vec<u8>);

/// The receiving side's state: the dynamic table.
pub struct Decoder {
    table: VecDeque<Field>,
    size: usize,
    /// The size the table currently may use (changed by size updates).
    max_size: usize,
    /// The most a size update may ask for: our SETTINGS_HEADER_TABLE_SIZE.
    limit: usize,
    /// Refuse header lists bigger than this (RFC 7541 §4.1 sizes).
    pub max_list_size: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new(4096)
    }
}

fn entry_size(name: &[u8], value: &[u8]) -> usize {
    name.len() + value.len() + 32
}

impl Decoder {
    pub fn new(limit: usize) -> Self {
        Decoder { table: VecDeque::new(), size: 0, max_size: limit, limit, max_list_size: 256 * 1024 }
    }

    #[cfg(test)]
    pub fn table_size(&self) -> usize {
        self.size
    }

    fn evict(&mut self) {
        while self.size > self.max_size {
            let (n, v) = self.table.pop_back().expect("size accounts for entries");
            self.size -= entry_size(&n, &v);
        }
    }

    fn insert(&mut self, name: Vec<u8>, value: Vec<u8>) {
        let size = entry_size(&name, &value);
        if size > self.max_size {
            // An entry larger than the table empties it (§4.4).
            self.table.clear();
            self.size = 0;
            return;
        }
        self.size += size;
        self.table.push_front((name, value));
        self.evict();
    }

    fn get(&self, index: usize) -> Result<Field, HpackError> {
        match index {
            0 => Err(HpackError("index 0")),
            1..=61 => {
                let (n, v) = STATIC_TABLE[index - 1];
                Ok((n.as_bytes().to_vec(), v.as_bytes().to_vec()))
            }
            _ => self.table.get(index - 62).cloned().ok_or(HpackError("index past the dynamic table")),
        }
    }

    /// Decode one complete header block.
    pub fn decode(&mut self, block: &[u8]) -> Result<Vec<Field>, HpackError> {
        let mut out = Vec::new();
        let mut list_size = 0;
        let mut pos = 0;
        let mut fields_seen = false;
        while pos < block.len() {
            let b = block[pos];
            let field = if b & 0x80 != 0 {
                let index = decode_int(block, &mut pos, 7)?;
                self.get(index)?
            } else if b & 0x40 != 0 {
                let (name, value) = self.literal(block, &mut pos, 6)?;
                self.insert(name.clone(), value.clone());
                (name, value)
            } else if b & 0x20 != 0 {
                // Size updates must come first in a block (§4.2).
                if fields_seen {
                    return Err(HpackError("table size update after a field"));
                }
                let size = decode_int(block, &mut pos, 5)?;
                if size > self.limit {
                    return Err(HpackError("table size update above the limit"));
                }
                self.max_size = size;
                self.evict();
                continue;
            } else {
                // Without indexing (0000) or never indexed (0001): same shape.
                self.literal(block, &mut pos, 4)?
            };
            fields_seen = true;
            list_size += entry_size(&field.0, &field.1);
            if list_size > self.max_list_size {
                return Err(HpackError("header list too large"));
            }
            out.push(field);
        }
        Ok(out)
    }

    fn literal(&self, block: &[u8], pos: &mut usize, prefix: u8) -> Result<Field, HpackError> {
        let index = decode_int(block, pos, prefix)?;
        let name = if index == 0 { decode_string(block, pos)? } else { self.get(index)?.0 };
        let value = decode_string(block, pos)?;
        Ok((name, value))
    }
}

/// An integer with an N-bit prefix (§5.1). `pos` points at the first byte.
pub fn decode_int(data: &[u8], pos: &mut usize, prefix: u8) -> Result<usize, HpackError> {
    let mask = (1u16 << prefix) as usize - 1;
    let first = *data.get(*pos).ok_or(HpackError("truncated integer"))? as usize & mask;
    *pos += 1;
    if first < mask {
        return Ok(first);
    }
    let mut value = mask;
    let mut shift = 0;
    loop {
        let b = *data.get(*pos).ok_or(HpackError("truncated integer"))?;
        *pos += 1;
        if shift > 28 {
            return Err(HpackError("integer overflow"));
        }
        value += ((b & 0x7F) as usize) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(value);
        }
    }
}

/// Append an integer with an N-bit prefix; `flags` fills the bits above it.
pub fn encode_int(out: &mut Vec<u8>, flags: u8, prefix: u8, value: usize) {
    let mask = (1usize << prefix) - 1;
    if value < mask {
        out.push(flags | value as u8);
        return;
    }
    out.push(flags | mask as u8);
    let mut rest = value - mask;
    while rest >= 0x80 {
        out.push((rest & 0x7F) as u8 | 0x80);
        rest >>= 7;
    }
    out.push(rest as u8);
}

fn decode_string(data: &[u8], pos: &mut usize) -> Result<Vec<u8>, HpackError> {
    let huffman = data.get(*pos).ok_or(HpackError("truncated string"))? & 0x80 != 0;
    let len = decode_int(data, pos, 7)?;
    let end = pos.checked_add(len).filter(|&e| e <= data.len()).ok_or(HpackError("truncated string"))?;
    let raw = &data[*pos..end];
    *pos = end;
    if huffman {
        huffman_decode(raw)
    } else {
        Ok(raw.to_vec())
    }
}

fn encode_string(out: &mut Vec<u8>, s: &[u8]) {
    let bits: usize = s.iter().map(|&b| HUFFMAN[b as usize].1 as usize).sum();
    let huffman_len = bits.div_ceil(8);
    if huffman_len < s.len() {
        encode_int(out, 0x80, 7, huffman_len);
        huffman_encode(out, s);
    } else {
        encode_int(out, 0, 7, s.len());
        out.extend_from_slice(s);
    }
}

/// Encode a header list as one block. Fields are sent as indexed static
/// entries when the whole field is in the static table, and otherwise as
/// literals without indexing (never indexed for credentials).
pub fn encode(fields: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(name, value) in fields {
        if let Some(i) = STATIC_TABLE.iter().position(|&(n, v)| n == name && v.as_bytes() == value) {
            encode_int(&mut out, 0x80, 7, i + 1);
            continue;
        }
        let sensitive = matches!(name, "authorization" | "proxy-authorization") || (name == "cookie" && value.len() < 20);
        let flags = if sensitive { 0x10 } else { 0x00 };
        match STATIC_TABLE.iter().position(|&(n, _)| n == name) {
            Some(i) => encode_int(&mut out, flags, 4, i + 1),
            None => {
                encode_int(&mut out, flags, 4, 0);
                encode_string(&mut out, name.as_bytes());
            }
        }
        encode_string(&mut out, value);
    }
    out
}

/// Stateful HPACK encoder with RFC 7541 dynamic table compression,
/// respecting `SETTINGS_HEADER_TABLE_SIZE`.
pub struct Encoder {
    table: VecDeque<Field>,
    size: usize,
    max_size: usize,
    /// Pending dynamic table size updates `(min_seen, final_size)` to emit
    /// at the start of the next header block (RFC 7541 §4.2).
    pending_size_update: Option<(usize, usize)>,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl Encoder {
    pub fn new(max_size: usize) -> Self {
        Encoder { table: VecDeque::new(), size: 0, max_size, pending_size_update: None }
    }

    #[cfg(test)]
    pub fn table_size(&self) -> usize {
        self.size
    }

    #[cfg(test)]
    pub fn max_table_size(&self) -> usize {
        self.max_size
    }

    /// Update the maximum dynamic table size (e.g. from the peer's
    /// `SETTINGS_HEADER_TABLE_SIZE`). Emits RFC 7541 §4.2 dynamic table size
    /// update(s) at the start of the next encoded header block.
    pub fn set_max_table_size(&mut self, new_max: usize) {
        if self.pending_size_update.is_none() && new_max == self.max_size {
            return;
        }
        self.max_size = new_max;
        self.evict();
        self.pending_size_update = Some(match self.pending_size_update {
            Some((min_seen, _)) => (min_seen.min(new_max), new_max),
            None => (new_max, new_max),
        });
    }

    fn evict(&mut self) {
        while self.size > self.max_size {
            let (n, v) = self.table.pop_back().expect("size accounts for entries");
            self.size -= entry_size(&n, &v);
        }
    }

    fn insert(&mut self, name: Vec<u8>, value: Vec<u8>) {
        let size = entry_size(&name, &value);
        if size > self.max_size {
            self.table.clear();
            self.size = 0;
            return;
        }
        self.size += size;
        self.table.push_front((name, value));
        self.evict();
    }

    fn find_exact(&self, name: &[u8], value: &[u8]) -> Option<usize> {
        if let Some(i) = STATIC_TABLE.iter().position(|&(n, v)| n.as_bytes() == name && v.as_bytes() == value) {
            return Some(i + 1);
        }
        if let Some(i) = self.table.iter().position(|(n, v)| n.as_slice() == name && v.as_slice() == value) {
            return Some(62 + i);
        }
        None
    }

    fn find_name(&self, name: &[u8]) -> Option<usize> {
        if let Some(i) = STATIC_TABLE.iter().position(|&(n, _)| n.as_bytes() == name) {
            return Some(i + 1);
        }
        if let Some(i) = self.table.iter().position(|(n, _)| n.as_slice() == name) {
            return Some(62 + i);
        }
        None
    }

    /// Encode a header list as one HPACK header block using static and dynamic tables.
    pub fn encode(&mut self, fields: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some((min_seen, final_size)) = self.pending_size_update.take() {
            if min_seen < final_size {
                encode_int(&mut out, 0x20, 5, min_seen);
            }
            encode_int(&mut out, 0x20, 5, final_size);
        }
        for &(name, value) in fields {
            let name_bytes = name.as_bytes();
            if let Some(idx) = self.find_exact(name_bytes, value) {
                encode_int(&mut out, 0x80, 7, idx);
                continue;
            }
            let sensitive = matches!(name, "authorization" | "proxy-authorization" | "set-cookie")
                || (name == "cookie" && value.len() < 20);
            let can_index = !sensitive && entry_size(name_bytes, value) <= self.max_size;
            let (flags, prefix) = if sensitive {
                (0x10u8, 4u8)
            } else if can_index {
                (0x40u8, 6u8)
            } else {
                (0x00u8, 4u8)
            };
            match self.find_name(name_bytes) {
                Some(idx) => encode_int(&mut out, flags, prefix, idx),
                None => {
                    encode_int(&mut out, flags, prefix, 0);
                    encode_string(&mut out, name_bytes);
                }
            }
            encode_string(&mut out, value);
            if can_index {
                self.insert(name_bytes.to_vec(), value.to_vec());
            }
        }
        out
    }
}

fn huffman_encode(out: &mut Vec<u8>, s: &[u8]) {
    let mut acc: u64 = 0;
    let mut nbits = 0u32;
    for &b in s {
        let (code, len) = HUFFMAN[b as usize];
        acc = (acc << len) | code as u64;
        nbits += len as u32;
        while nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
        acc &= (1u64 << nbits) - 1;
    }
    if nbits > 0 {
        // Pad with the most significant bits of EOS (all ones).
        out.push(((acc << (8 - nbits)) as u8) | (0xFF >> nbits));
    }
}

/// Canonical decoding tables built from `HUFFMAN`: for each code length,
/// the first code and where its symbols start in `symbols`.
struct Canonical {
    first: [u32; 31],
    count: [u32; 31],
    offset: [u32; 31],
    symbols: Vec<u16>,
}

fn canonical() -> &'static Canonical {
    static TABLES: std::sync::OnceLock<Canonical> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        let mut symbols: Vec<u16> = (0..257).collect();
        symbols.sort_by_key(|&s| (HUFFMAN[s as usize].1, s));
        let mut c = Canonical { first: [0; 31], count: [0; 31], offset: [0; 31], symbols };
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

pub fn huffman_decode(data: &[u8]) -> Result<Vec<u8>, HpackError> {
    let t = canonical();
    let mut out = Vec::with_capacity(data.len() * 8 / 5);
    let mut code: u32 = 0;
    let mut len = 0usize;
    for &byte in data {
        for bit in (0..8).rev() {
            code = (code << 1) | ((byte >> bit) & 1) as u32;
            len += 1;
            if len > 30 {
                return Err(HpackError("bad Huffman code"));
            }
            if t.count[len] > 0 && code >= t.first[len] && code - t.first[len] < t.count[len] {
                let symbol = t.symbols[(t.offset[len] + code - t.first[len]) as usize];
                if symbol == 256 {
                    return Err(HpackError("EOS in a Huffman string"));
                }
                out.push(symbol as u8);
                code = 0;
                len = 0;
            }
        }
    }
    // Padding: fewer than 8 bits, all ones (§5.2).
    if len > 7 || code != (1u32 << len) - 1 {
        return Err(HpackError("bad Huffman padding"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn fields(list: &[Field]) -> Vec<(String, String)> {
        list.iter().map(|(n, v)| (String::from_utf8_lossy(n).into_owned(), String::from_utf8_lossy(v).into_owned())).collect()
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    #[test]
    fn integers() {
        // C.1: 10 with a 5-bit prefix, 1337 with a 5-bit prefix, 42 at an octet boundary.
        for (value, prefix, bytes) in [(10, 5, vec![0x0A]), (1337, 5, vec![0x1F, 0x9A, 0x0A]), (42, 8, vec![0x2A])] {
            let mut out = Vec::new();
            encode_int(&mut out, 0, prefix, value);
            assert_eq!(out, bytes);
            assert_eq!(decode_int(&bytes, &mut 0, prefix), Ok(value));
        }
        assert!(decode_int(&[0x1F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], &mut 0, 5).is_err());
        assert!(decode_int(&[0x1F, 0x9A], &mut 0, 5).is_err());
    }

    #[test]
    fn huffman_strings() {
        // C.4.1 and C.4.2.
        assert_eq!(huffman_decode(&hex("f1e3 c2e5 f23a 6ba0 ab90 f4ff")).unwrap(), b"www.example.com");
        assert_eq!(huffman_decode(&hex("a8eb 1064 9cbf")).unwrap(), b"no-cache");
        let mut out = Vec::new();
        huffman_encode(&mut out, b"custom-value");
        assert_eq!(out, hex("25a8 49e9 5bb8 e8b4 bf"));
        // Every byte survives a round trip.
        let all: Vec<u8> = (0..=255).collect();
        let mut out = Vec::new();
        huffman_encode(&mut out, &all);
        assert_eq!(huffman_decode(&out).unwrap(), all);
        // Padding longer than 7 bits, or not all ones, is an error.
        assert!(huffman_decode(&hex("a8eb 1064 9cbf ff")).is_err());
        assert!(huffman_decode(&[0x00]).is_err()); // "0" then 000 padding
    }

    #[test]
    fn requests_without_huffman() {
        // C.3: three requests on one connection share the dynamic table.
        let mut d = Decoder::default();
        let first = d.decode(&hex("8286 8441 0f77 7777 2e65 7861 6d70 6c65 2e63 6f6d")).unwrap();
        assert_eq!(fields(&first), pairs(&[(":method", "GET"), (":scheme", "http"), (":path", "/"), (":authority", "www.example.com")]));
        assert_eq!(d.table_size(), 57);
        let second = d.decode(&hex("8286 84be 5808 6e6f 2d63 6163 6865")).unwrap();
        assert_eq!(fields(&second)[3..], pairs(&[(":authority", "www.example.com"), ("cache-control", "no-cache")])[..]);
        assert_eq!(d.table_size(), 110);
        let third = d.decode(&hex("8287 85bf 400a 6375 7374 6f6d 2d6b 6579 0c63 7573 746f 6d2d 7661 6c75 65")).unwrap();
        assert_eq!(
            fields(&third),
            pairs(&[(":method", "GET"), (":scheme", "https"), (":path", "/index.html"), (":authority", "www.example.com"), ("custom-key", "custom-value")])
        );
        assert_eq!(d.table_size(), 164);
    }

    #[test]
    fn requests_with_huffman() {
        // C.4.
        let mut d = Decoder::default();
        d.decode(&hex("8286 8441 8cf1 e3c2 e5f2 3a6b a0ab 90f4 ff")).unwrap();
        d.decode(&hex("8286 84be 5886 a8eb 1064 9cbf")).unwrap();
        let third = d.decode(&hex("8287 85bf 4088 25a8 49e9 5ba9 7d7f 8925 a849 e95b b8e8 b4bf")).unwrap();
        assert_eq!(fields(&third)[4], ("custom-key".to_string(), "custom-value".to_string()));
        assert_eq!(d.table_size(), 164);
    }

    #[test]
    fn responses_with_eviction() {
        // C.5 and C.6: a 256-byte table, so entries are evicted.
        let expected_last = pairs(&[
            (":status", "200"),
            ("cache-control", "private"),
            ("date", "Mon, 21 Oct 2013 20:13:22 GMT"),
            ("location", "https://www.example.com"),
            ("content-encoding", "gzip"),
            ("set-cookie", "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1"),
        ]);
        let plain = [
            "4803 3330 3258 0770 7269 7661 7465 611d 4d6f 6e2c 2032 3120 4f63 7420 3230 3133 2032 303a 3133 3a32 3120 474d 546e 1768 7474 7073 3a2f 2f77 7777 2e65 7861 6d70 6c65 2e63 6f6d",
            "4803 3330 37c1 c0bf",
            "88c1 611d 4d6f 6e2c 2032 3120 4f63 7420 3230 3133 2032 303a 3133 3a32 3220 474d 54c0 5a04 677a 6970 7738 666f 6f3d 4153 444a 4b48 514b 425a 584f 5157 454f 5049 5541 5851 5745 4f49 553b 206d 6178 2d61 6765 3d33 3630 303b 2076 6572 7369 6f6e 3d31",
        ];
        let huffman = [
            "4882 6402 5885 aec3 771a 4b61 96d0 7abe 9410 54d4 44a8 2005 9504 0b81 66e0 82a6 2d1b ff6e 919d 29ad 1718 63c7 8f0b 97c8 e9ae 82ae 43d3",
            "4883 640e ffc1 c0bf",
            "88c1 6196 d07a be94 1054 d444 a820 0595 040b 8166 e084 a62d 1bff c05a 839b d9ab 77ad 94e7 821d d7f2 e6c7 b335 dfdf cd5b 3960 d5af 2708 7f36 72c1 ab27 0fb5 291f 9587 3160 65c0 03ed 4ee5 b106 3d50 07",
        ];
        for blocks in [plain, huffman] {
            let mut d = Decoder::new(256);
            let first = d.decode(&hex(blocks[0])).unwrap();
            assert_eq!(fields(&first)[0], (":status".to_string(), "302".to_string()));
            assert_eq!(d.table_size(), 222);
            let second = d.decode(&hex(blocks[1])).unwrap();
            assert_eq!(fields(&second)[0], (":status".to_string(), "307".to_string()));
            assert_eq!(fields(&second)[3], ("location".to_string(), "https://www.example.com".to_string()));
            assert_eq!(d.table_size(), 222);
            let third = d.decode(&hex(blocks[2])).unwrap();
            assert_eq!(fields(&third), expected_last);
            assert_eq!(d.table_size(), 215);
        }
    }

    #[test]
    fn size_updates_and_errors() {
        let mut d = Decoder::new(4096);
        d.decode(&hex("4003 6162 6303 7879 7a")).unwrap(); // abc: xyz, indexed
        assert_eq!(d.table_size(), 38);
        // Size update to 0 empties the table; index 62 is then gone.
        assert_eq!(d.decode(&hex("20")).unwrap(), vec![]);
        assert_eq!(d.table_size(), 0);
        assert!(d.decode(&hex("be")).is_err());
        // Above our limit, or after a field: errors.
        assert!(d.decode(&hex("3fe2 1f")).is_err()); // 4097
        assert!(d.decode(&hex("8220")).is_err());
        assert!(d.decode(&hex("80")).is_err());
    }

    #[test]
    fn encoder_round_trip() {
        let list: [(&str, &[u8]); 6] = [
            (":method", b"GET"),
            (":scheme", b"https"),
            (":path", b"/a/b?c=d"),
            (":authority", b"example.com"),
            ("x-custom", b"value with spaces"),
            ("authorization", b"Bearer abc"),
        ];
        let block = encode(&list);
        assert_eq!(&block[..2], &[0x82, 0x87]);
        let decoded = Decoder::default().decode(&block).unwrap();
        let got: Vec<(String, Vec<u8>)> = decoded.into_iter().map(|(n, v)| (String::from_utf8(n).unwrap(), v)).collect();
        let want: Vec<(String, Vec<u8>)> = list.iter().map(|(n, v)| (n.to_string(), v.to_vec())).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn dynamic_encoder_compresses_repeated_headers_and_respects_table_size() {
        let mut enc = Encoder::default();
        let mut dec = Decoder::default();
        let req1: [(&str, &[u8]); 5] = [
            (":method", b"GET"),
            (":scheme", b"https"),
            (":authority", b"cdn.example.com"),
            (":path", b"/assets/app.js"),
            ("x-custom-header", b"reusable-value-12345"),
        ];
        let b1 = enc.encode(&req1);
        assert_eq!(fields(&dec.decode(&b1).unwrap()), pairs(&[
            (":method", "GET"),
            (":scheme", "https"),
            (":authority", "cdn.example.com"),
            (":path", "/assets/app.js"),
            ("x-custom-header", "reusable-value-12345"),
        ]));
        assert_eq!(enc.table_size(), dec.table_size());
        assert!(enc.table_size() > 0);

        // Second identical request should compress dramatically via dynamic table indices.
        let b2 = enc.encode(&req1);
        assert!(b2.len() < b1.len() / 2, "expected dynamic compression: b1={} b2={}", b1.len(), b2.len());
        assert_eq!(fields(&dec.decode(&b2).unwrap()), pairs(&[
            (":method", "GET"),
            (":scheme", "https"),
            (":authority", "cdn.example.com"),
            (":path", "/assets/app.js"),
            ("x-custom-header", "reusable-value-12345"),
        ]));

        // Sensitive headers must never enter the dynamic table.
        let before = enc.table_size();
        let b3 = enc.encode(&[("authorization", b"Bearer secret-token"), ("cookie", b"sid=1")]);
        assert_eq!(enc.table_size(), before);
        assert_eq!(fields(&dec.decode(&b3).unwrap()), pairs(&[("authorization", "Bearer secret-token"), ("cookie", "sid=1")]));

        // Shrinking then growing between blocks signals both min and final sizes (RFC 7541 §4.2).
        enc.set_max_table_size(64);
        enc.set_max_table_size(256);
        assert_eq!(enc.max_table_size(), 256);
        let b4 = enc.encode(&[("x-small", b"val")]);
        assert_eq!(fields(&dec.decode(&b4).unwrap()), pairs(&[("x-small", "val")]));
        assert_eq!(enc.table_size(), dec.table_size());

        // Setting SETTINGS_HEADER_TABLE_SIZE=0 empties the table and stops indexing.
        enc.set_max_table_size(0);
        let b5 = enc.encode(&[("x-never", b"stored")]);
        assert_eq!(enc.table_size(), 0);
        assert_eq!(fields(&dec.decode(&b5).unwrap()), pairs(&[("x-never", "stored")]));
        assert_eq!(dec.table_size(), 0);
    }
}

/// RFC 7541 Appendix B: (code, length in bits) for each byte and EOS (256).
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
