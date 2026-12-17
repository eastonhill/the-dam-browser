//! Strictly bounds-checked binary wire codec for IPC messages.
//!
//! All messages received from a renderer process are treated as untrusted:
//! every length prefix is validated against [`MAX_FRAME_BYTES`] and
//! [`MAX_COLLECTION_LEN`] before allocating so a malformed frame can never
//! trigger panics or OOM in the browser process.

use std::fmt;

/// Maximum payload size of a single IPC frame (64 MiB).
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of elements in a decoded `Vec` or `String` byte count.
pub const MAX_COLLECTION_LEN: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    UnexpectedEof,
    InvalidUtf8,
    InvalidBool(u8),
    InvalidDiscriminant(u8),
    LimitExceeded { what: &'static str, len: usize, max: usize },
    TrailingBytes(usize),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::UnexpectedEof => f.write_str("unexpected end of IPC frame"),
            CodecError::InvalidUtf8 => f.write_str("invalid UTF-8 in IPC string"),
            CodecError::InvalidBool(b) => write!(f, "invalid bool byte {b} in IPC frame"),
            CodecError::InvalidDiscriminant(d) => write!(f, "invalid enum tag {d} in IPC frame"),
            CodecError::LimitExceeded { what, len, max } => {
                write!(f, "IPC {what} length {len} exceeds limit {max}")
            }
            CodecError::TrailingBytes(n) => write!(f, "{n} unexpected trailing bytes in IPC frame"),
        }
    }
}

impl std::error::Error for CodecError {}

pub struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self { buf: Vec::with_capacity(128) }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self { buf: Vec::with_capacity(cap) }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn put_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn put_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    pub fn put_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_bytes(&mut self, data: &[u8]) {
        let len = u32::try_from(data.len()).expect("IPC byte slice exceeds u32::MAX");
        self.put_u32(len);
        self.buf.extend_from_slice(data);
    }

    pub fn put_str(&mut self, s: &str) {
        self.put_bytes(s.as_bytes());
    }

    pub fn put_value<T: Encode>(&mut self, v: &T) {
        v.encode(self);
    }
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub fn finish(&self) -> Result<(), CodecError> {
        let rem = self.remaining();
        if rem == 0 {
            Ok(())
        } else {
            Err(CodecError::TrailingBytes(rem))
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        let end = self.pos.checked_add(n).ok_or(CodecError::UnexpectedEof)?;
        if end > self.data.len() {
            return Err(CodecError::UnexpectedEof);
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn get_u8(&mut self) -> Result<u8, CodecError> {
        Ok(self.take(1)?[0])
    }

    pub fn get_bool(&mut self) -> Result<bool, CodecError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(CodecError::InvalidBool(b)),
        }
    }

    pub fn get_u16(&mut self) -> Result<u16, CodecError> {
        let b: [u8; 2] = self.take(2)?.try_into().unwrap();
        Ok(u16::from_le_bytes(b))
    }

    pub fn get_u32(&mut self) -> Result<u32, CodecError> {
        let b: [u8; 4] = self.take(4)?.try_into().unwrap();
        Ok(u32::from_le_bytes(b))
    }

    pub fn get_u64(&mut self) -> Result<u64, CodecError> {
        let b: [u8; 8] = self.take(8)?.try_into().unwrap();
        Ok(u64::from_le_bytes(b))
    }

    pub fn get_i32(&mut self) -> Result<i32, CodecError> {
        let b: [u8; 4] = self.take(4)?.try_into().unwrap();
        Ok(i32::from_le_bytes(b))
    }

    pub fn get_i64(&mut self) -> Result<i64, CodecError> {
        let b: [u8; 8] = self.take(8)?.try_into().unwrap();
        Ok(i64::from_le_bytes(b))
    }

    pub fn get_f32(&mut self) -> Result<f32, CodecError> {
        let b: [u8; 4] = self.take(4)?.try_into().unwrap();
        Ok(f32::from_le_bytes(b))
    }

    pub fn get_f64(&mut self) -> Result<f64, CodecError> {
        let b: [u8; 8] = self.take(8)?.try_into().unwrap();
        Ok(f64::from_le_bytes(b))
    }

    pub fn get_bytes(&mut self) -> Result<Vec<u8>, CodecError> {
        let len = self.get_u32()? as usize;
        if len > MAX_FRAME_BYTES {
            return Err(CodecError::LimitExceeded { what: "bytes", len, max: MAX_FRAME_BYTES });
        }
        Ok(self.take(len)?.to_vec())
    }

    pub fn get_str(&mut self) -> Result<String, CodecError> {
        let len = self.get_u32()? as usize;
        if len > MAX_FRAME_BYTES {
            return Err(CodecError::LimitExceeded { what: "string", len, max: MAX_FRAME_BYTES });
        }
        let raw = self.take(len)?;
        std::str::from_utf8(raw).map(str::to_owned).map_err(|_| CodecError::InvalidUtf8)
    }

    pub fn get_value<T: Decode>(&mut self) -> Result<T, CodecError> {
        T::decode(self)
    }
}

pub trait Encode {
    fn encode(&self, enc: &mut Encoder);

    fn to_bytes(&self) -> Vec<u8> {
        let mut enc = Encoder::new();
        self.encode(&mut enc);
        enc.into_bytes()
    }
}

pub trait Decode: Sized {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError>;

    fn from_bytes(data: &[u8]) -> Result<Self, CodecError> {
        let mut dec = Decoder::new(data);
        let value = Self::decode(&mut dec)?;
        dec.finish()?;
        Ok(value)
    }
}

impl Encode for u8 {
    fn encode(&self, enc: &mut Encoder) { enc.put_u8(*self); }
}
impl Decode for u8 {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_u8() }
}

impl Encode for bool {
    fn encode(&self, enc: &mut Encoder) { enc.put_bool(*self); }
}
impl Decode for bool {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_bool() }
}

impl Encode for u16 {
    fn encode(&self, enc: &mut Encoder) { enc.put_u16(*self); }
}
impl Decode for u16 {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_u16() }
}

impl Encode for u32 {
    fn encode(&self, enc: &mut Encoder) { enc.put_u32(*self); }
}
impl Decode for u32 {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_u32() }
}

impl Encode for u64 {
    fn encode(&self, enc: &mut Encoder) { enc.put_u64(*self); }
}
impl Decode for u64 {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_u64() }
}

impl Encode for i32 {
    fn encode(&self, enc: &mut Encoder) { enc.put_i32(*self); }
}
impl Decode for i32 {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_i32() }
}

impl Encode for i64 {
    fn encode(&self, enc: &mut Encoder) { enc.put_i64(*self); }
}
impl Decode for i64 {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_i64() }
}

impl Encode for f32 {
    fn encode(&self, enc: &mut Encoder) { enc.put_f32(*self); }
}
impl Decode for f32 {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_f32() }
}

impl Encode for f64 {
    fn encode(&self, enc: &mut Encoder) { enc.put_f64(*self); }
}
impl Decode for f64 {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_f64() }
}

impl Encode for String {
    fn encode(&self, enc: &mut Encoder) { enc.put_str(self); }
}
impl Decode for String {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_str() }
}

impl Encode for Vec<u8> {
    fn encode(&self, enc: &mut Encoder) { enc.put_bytes(self); }
}
impl Decode for Vec<u8> {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> { dec.get_bytes() }
}

impl<T: Encode> Encode for Option<T> {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            None => enc.put_u8(0),
            Some(v) => {
                enc.put_u8(1);
                v.encode(enc);
            }
        }
    }
}

impl<T: Decode> Decode for Option<T> {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(T::decode(dec)?)),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

impl<T: Encode, E: Encode> Encode for Result<T, E> {
    fn encode(&self, enc: &mut Encoder) {
        match self {
            Ok(v) => {
                enc.put_u8(0);
                v.encode(enc);
            }
            Err(e) => {
                enc.put_u8(1);
                e.encode(enc);
            }
        }
    }
}

impl<T: Decode, E: Decode> Decode for Result<T, E> {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match dec.get_u8()? {
            0 => Ok(Ok(T::decode(dec)?)),
            1 => Ok(Err(E::decode(dec)?)),
            d => Err(CodecError::InvalidDiscriminant(d)),
        }
    }
}

impl<A: Encode, B: Encode> Encode for (A, B) {
    fn encode(&self, enc: &mut Encoder) {
        self.0.encode(enc);
        self.1.encode(enc);
    }
}

impl<A: Decode, B: Decode> Decode for (A, B) {
    fn decode(dec: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok((A::decode(dec)?, B::decode(dec)?))
    }
}

/// Encode a typed slice (cannot overlap with `Vec<u8>` specialization, so
/// callers with `Vec<T>` for non-`u8` use `encode_vec` / `decode_vec`).
pub fn encode_vec<T: Encode>(enc: &mut Encoder, items: &[T]) {
    let len = u32::try_from(items.len()).expect("IPC vec exceeds u32::MAX");
    enc.put_u32(len);
    for item in items {
        item.encode(enc);
    }
}

pub fn decode_vec<T: Decode>(dec: &mut Decoder<'_>) -> Result<Vec<T>, CodecError> {
    let len = dec.get_u32()? as usize;
    if len > MAX_COLLECTION_LEN {
        return Err(CodecError::LimitExceeded { what: "vec", len, max: MAX_COLLECTION_LEN });
    }
    // Cap initial allocation against remaining input bytes so a forged length
    // prefix with empty payload never pre-allocates huge memory.
    let mut out = Vec::with_capacity(len.min(dec.remaining()));
    for _ in 0..len {
        out.push(T::decode(dec)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitives_and_collections_round_trip() {
        let mut enc = Encoder::new();
        enc.put_u8(42);
        enc.put_bool(true);
        enc.put_u16(0x1234);
        enc.put_u32(0xdead_beef);
        enc.put_u64(0x0102_0304_0506_0708);
        enc.put_i32(-12345);
        enc.put_i64(-987_654_321_000);
        enc.put_f32(3.5);
        enc.put_f64(-0.25);
        enc.put_str("Hej världen 🦫");
        enc.put_bytes(&[1, 2, 3, 4, 5]);
        encode_vec(&mut enc, &[("a".to_string(), "1".to_string()), ("b".to_string(), "2".to_string())]);

        let raw = enc.into_bytes();
        let mut dec = Decoder::new(&raw);
        assert_eq!(dec.get_u8().unwrap(), 42);
        assert!(dec.get_bool().unwrap());
        assert_eq!(dec.get_u16().unwrap(), 0x1234);
        assert_eq!(dec.get_u32().unwrap(), 0xdead_beef);
        assert_eq!(dec.get_u64().unwrap(), 0x0102_0304_0506_0708);
        assert_eq!(dec.get_i32().unwrap(), -12345);
        assert_eq!(dec.get_i64().unwrap(), -987_654_321_000);
        assert_eq!(dec.get_f32().unwrap(), 3.5);
        assert_eq!(dec.get_f64().unwrap(), -0.25);
        assert_eq!(dec.get_str().unwrap(), "Hej världen 🦫");
        assert_eq!(dec.get_bytes().unwrap(), vec![1, 2, 3, 4, 5]);
        let pairs: Vec<(String, String)> = decode_vec(&mut dec).unwrap();
        assert_eq!(pairs, vec![("a".into(), "1".into()), ("b".into(), "2".into())]);
        assert!(dec.finish().is_ok());
    }

    #[test]
    fn forged_length_prefix_is_rejected_without_allocating() {
        let mut enc = Encoder::new();
        enc.put_u32(u32::MAX);
        let raw = enc.into_bytes();
        let mut dec = Decoder::new(&raw);
        assert!(matches!(dec.get_bytes(), Err(CodecError::LimitExceeded { .. })));

        let mut dec2 = Decoder::new(&raw);
        assert!(matches!(decode_vec::<u32>(&mut dec2), Err(CodecError::LimitExceeded { .. })));
    }

    #[test]
    fn truncated_and_invalid_frames_return_errors() {
        let mut dec = Decoder::new(&[2]);
        assert_eq!(dec.get_bool(), Err(CodecError::InvalidBool(2)));

        let mut enc = Encoder::new();
        enc.put_bytes(&[0xff, 0xfe]);
        let raw = enc.into_bytes();
        let mut dec = Decoder::new(&raw);
        assert_eq!(dec.get_str(), Err(CodecError::InvalidUtf8));

        let mut dec = Decoder::new(&[1, 2]);
        assert_eq!(dec.get_u32(), Err(CodecError::UnexpectedEof));
    }
}
