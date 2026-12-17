//! QUIC Variable-Length Integer Encoding (RFC 9000 §16).
//!
//! Two most significant bits of the first byte encode the length:
//! - `00`: 1 byte  (6 bits,  max `63`)
//! - `01`: 2 bytes (14 bits, max `16_383`)
//! - `10`: 4 bytes (30 bits, max `1_073_741_823`)
//! - `11`: 8 bytes (62 bits, max `4_611_686_018_427_387_903`)

use crate::QuicError;

pub const MAX_VARINT: u64 = (1u64 << 62) - 1;

/// Encoded byte length of `v` as a QUIC varint.
#[inline]
pub fn varint_len(v: u64) -> usize {
    if v < (1 << 6) {
        1
    } else if v < (1 << 14) {
        2
    } else if v < (1 << 30) {
        4
    } else {
        8
    }
}

/// Append `v` as a QUIC variable-length integer to `out`.
pub fn encode_varint(v: u64, out: &mut Vec<u8>) {
    debug_assert!(v <= MAX_VARINT, "varint overflow: {v}");
    let v = v.min(MAX_VARINT);
    if v < (1 << 6) {
        out.push(v as u8);
    } else if v < (1 << 14) {
        let b = (v as u16) | (0b01 << 14);
        out.extend_from_slice(&b.to_be_bytes());
    } else if v < (1 << 30) {
        let b = (v as u32) | (0b10 << 30);
        out.extend_from_slice(&b.to_be_bytes());
    } else {
        let b = v | (0b11 << 62);
        out.extend_from_slice(&b.to_be_bytes());
    }
}

/// Encode `v` using a fixed 2-byte varint (for patching Length fields).
pub fn encode_varint_2(v: u16) -> [u8; 2] {
    debug_assert!(v < (1 << 14));
    (v | (0b01 << 14)).to_be_bytes()
}

/// Decode a QUIC variable-length integer from `buf`, returning `(value, bytes_consumed)`.
pub fn decode_varint(buf: &[u8]) -> Result<(u64, usize), QuicError> {
    let first = *buf.first().ok_or(QuicError::UnexpectedEof)?;
    let prefix = first >> 6;
    let len = 1usize << prefix;
    if buf.len() < len {
        return Err(QuicError::UnexpectedEof);
    }
    let mut v = (first & 0x3f) as u64;
    for &b in &buf[1..len] {
        v = (v << 8) | (b as u64);
    }
    Ok((v, len))
}

/// Cursor helper for parsing QUIC and HTTP/3 wire formats.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    pub fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    #[inline]
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    pub fn read_u8(&mut self) -> Result<u8, QuicError> {
        let b = *self.buf.get(self.pos).ok_or(QuicError::UnexpectedEof)?;
        self.pos += 1;
        Ok(b)
    }

    pub fn read_u16(&mut self) -> Result<u16, QuicError> {
        let s = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }

    pub fn read_u32(&mut self) -> Result<u32, QuicError> {
        let s = self.read_bytes(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }

    pub fn read_varint(&mut self) -> Result<u64, QuicError> {
        let (v, n) = decode_varint(&self.buf[self.pos..])?;
        self.pos += n;
        Ok(v)
    }

    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], QuicError> {
        let end = self.pos.checked_add(len).ok_or(QuicError::UnexpectedEof)?;
        if end > self.buf.len() {
            return Err(QuicError::UnexpectedEof);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub fn read_varint_bytes(&mut self) -> Result<&'a [u8], QuicError> {
        let len = self.read_varint()? as usize;
        self.read_bytes(len)
    }

    pub fn skip(&mut self, len: usize) -> Result<(), QuicError> {
        let _ = self.read_bytes(len)?;
        Ok(())
    }
}
