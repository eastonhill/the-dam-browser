//! Uint8Array to/from base64 and hex (ES2026, proposal-arraybuffer-base64):
//! `Uint8Array.fromBase64`, `fromHex`, and `toBase64`, `toHex`,
//! `setFromBase64`, `setFromHex` on `Uint8Array.prototype`.

use super::R;
use crate::heap::*;
use crate::interp::Runtime;
use crate::ops::arg;
use crate::value::{JsStr, ObjId, Value};

const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub(crate) fn init(rt: &mut Runtime, ctor: ObjId, proto: ObjId) {
    rt.def_fn(ctor, "fromBase64", 1, from_base64);
    rt.def_fn(ctor, "fromHex", 1, from_hex);
    rt.def_fn(proto, "toBase64", 0, to_base64);
    rt.def_fn(proto, "toHex", 0, to_hex);
    rt.def_fn(proto, "setFromBase64", 1, set_from_base64);
    rt.def_fn(proto, "setFromHex", 1, set_from_hex);
}

#[derive(Clone, Copy, PartialEq)]
enum LastChunk {
    Loose,
    Strict,
    StopBeforePartial,
}

/// The outcome of decoding: characters consumed, bytes produced, and whether
/// decoding stopped at a syntax error.
struct Decoded {
    read: usize,
    bytes: Vec<u8>,
    error: bool,
}

fn input_string(rt: &mut Runtime, v: &Value) -> Result<JsStr, Value> {
    match v {
        Value::String(s) => Ok(s.clone()),
        _ => Err(rt.type_error("input must be a string")),
    }
}

/// GetOptionsObject plus the `alphabet` option.
fn read_options(rt: &mut Runtime, opts: &Value) -> Result<Option<ObjId>, Value> {
    match opts {
        Value::Undefined => Ok(None),
        Value::Object(o) => Ok(Some(*o)),
        _ => Err(rt.type_error("options must be an object")),
    }
}

fn string_option(rt: &mut Runtime, o: Option<ObjId>, name: &str, allowed: &[&str]) -> Result<usize, Value> {
    let o = match o {
        Some(o) => o,
        None => return Ok(0),
    };
    let v = rt.get_str(o, name)?;
    match &v {
        Value::Undefined => Ok(0),
        Value::String(s) => {
            let s = s.to_rust_string();
            match allowed.iter().position(|a| *a == s) {
                Some(i) => Ok(i),
                None => Err(rt.type_error(&format!("invalid {} option", name))),
            }
        }
        _ => Err(rt.type_error(&format!("{} option must be a string", name))),
    }
}

fn base64_options(rt: &mut Runtime, opts: &Value) -> Result<(bool, LastChunk), Value> {
    let o = read_options(rt, opts)?;
    let url = string_option(rt, o, "alphabet", &["base64", "base64url"])? == 1;
    let last = match string_option(rt, o, "lastChunkHandling", &["loose", "strict", "stop-before-partial"])? {
        0 => LastChunk::Loose,
        1 => LastChunk::Strict,
        _ => LastChunk::StopBeforePartial,
    };
    Ok((url, last))
}

/// The receiver as a Uint8Array (not Uint8ClampedArray), not detached or out of bounds.
fn this_u8(rt: &mut Runtime, this: &Value) -> Result<ObjId, Value> {
    if let Value::Object(o) = this {
        if let Kind::TypedArray(t) = &rt.heap.get(*o).kind {
            if t.kind == TaKind::U8 {
                return Ok(*o);
            }
        }
    }
    Err(rt.type_error("this is not a Uint8Array"))
}

fn is_ws(c: u16) -> bool {
    matches!(c, 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

fn skip_ws(s: &[u16], mut i: usize) -> usize {
    while i < s.len() && is_ws(s[i]) {
        i += 1;
    }
    i
}

fn sextet(c: u16) -> Option<u32> {
    let c = u8::try_from(c).ok()?;
    STD.iter().position(|&x| x == c).map(|p| p as u32)
}

/// DecodeBase64Chunk: `None` when strict and the padding bits are not zero.
fn decode_chunk(chunk: &[u32], strict: bool, out: &mut Vec<u8>) -> bool {
    let mut n = 0u32;
    for (i, c) in chunk.iter().enumerate() {
        n |= c << (18 - 6 * i);
    }
    let b = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
    match chunk.len() {
        2 => {
            if strict && b[1] != 0 {
                return false;
            }
            out.push(b[0]);
        }
        3 => {
            if strict && b[2] != 0 {
                return false;
            }
            out.extend_from_slice(&b[..2]);
        }
        _ => out.extend_from_slice(&b),
    }
    true
}

/// FromBase64 (proposal §10.3).
fn decode_base64(s: &[u16], url: bool, last: LastChunk, max: usize) -> Decoded {
    let mut d = Decoded { read: 0, bytes: Vec::new(), error: false };
    if max == 0 {
        return d;
    }
    let mut chunk: Vec<u32> = Vec::with_capacity(4);
    let len = s.len();
    let mut index = 0;
    loop {
        index = skip_ws(s, index);
        if index == len {
            if !chunk.is_empty() {
                match last {
                    LastChunk::StopBeforePartial => return d,
                    LastChunk::Loose => {
                        if chunk.len() == 1 {
                            d.error = true;
                            return d;
                        }
                        decode_chunk(&chunk, false, &mut d.bytes);
                    }
                    LastChunk::Strict => {
                        d.error = true;
                        return d;
                    }
                }
            }
            d.read = len;
            return d;
        }
        let mut c = s[index];
        index += 1;
        if c == b'=' as u16 {
            if chunk.len() < 2 {
                d.error = true;
                return d;
            }
            index = skip_ws(s, index);
            if chunk.len() == 2 {
                if index == len {
                    if last != LastChunk::StopBeforePartial {
                        d.error = true;
                    }
                    return d;
                }
                if s[index] == b'=' as u16 {
                    index = skip_ws(s, index + 1);
                }
            }
            if index < len {
                d.error = true;
                return d;
            }
            if !decode_chunk(&chunk, last == LastChunk::Strict, &mut d.bytes) {
                d.error = true;
                return d;
            }
            d.read = len;
            return d;
        }
        if url {
            if c == b'+' as u16 || c == b'/' as u16 {
                d.error = true;
                return d;
            }
            if c == b'-' as u16 {
                c = b'+' as u16;
            } else if c == b'_' as u16 {
                c = b'/' as u16;
            }
        }
        let v = match sextet(c) {
            Some(v) => v,
            None => {
                d.error = true;
                return d;
            }
        };
        let remaining = max - d.bytes.len();
        if (remaining == 1 && chunk.len() == 2) || (remaining == 2 && chunk.len() == 3) {
            return d;
        }
        chunk.push(v);
        if chunk.len() == 4 {
            decode_chunk(&chunk, false, &mut d.bytes);
            chunk.clear();
            d.read = index;
            if d.bytes.len() == max {
                return d;
            }
        }
    }
}

fn hex_digit(c: u16) -> Option<u8> {
    match c {
        0x30..=0x39 => Some((c - 0x30) as u8),
        0x41..=0x46 => Some((c - 0x41 + 10) as u8),
        0x61..=0x66 => Some((c - 0x61 + 10) as u8),
        _ => None,
    }
}

/// FromHex (proposal §10.5).
fn decode_hex(s: &[u16], max: usize) -> Decoded {
    let mut d = Decoded { read: 0, bytes: Vec::new(), error: false };
    if s.len() % 2 != 0 {
        d.error = true;
        return d;
    }
    while d.read < s.len() && d.bytes.len() < max {
        match (hex_digit(s[d.read]), hex_digit(s[d.read + 1])) {
            (Some(a), Some(b)) => d.bytes.push(a << 4 | b),
            _ => {
                d.error = true;
                return d;
            }
        }
        d.read += 2;
    }
    d
}

fn new_u8(rt: &mut Runtime, bytes: &[u8]) -> R {
    let t = rt.new_typed(TaKind::U8, bytes.len())?;
    rt.typed_write_bytes(t, 0, bytes);
    Ok(Value::Object(t))
}

fn from_base64(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = input_string(rt, &arg(args, 0))?;
    let (url, last) = base64_options(rt, &arg(args, 1))?;
    let d = decode_base64(s.as_slice(), url, last, usize::MAX);
    if d.error {
        return Err(rt.syntax_error("invalid base64 string"));
    }
    new_u8(rt, &d.bytes)
}

fn from_hex(rt: &mut Runtime, _this: &Value, args: &[Value]) -> R {
    let s = input_string(rt, &arg(args, 0))?;
    let d = decode_hex(s.as_slice(), usize::MAX);
    if d.error {
        return Err(rt.syntax_error("invalid hex string"));
    }
    new_u8(rt, &d.bytes)
}

/// `{read, written}` after writing the decoded bytes into `into`; a decoding
/// error is thrown only after the bytes before it have been written.
fn finish_set(rt: &mut Runtime, into: ObjId, d: Decoded, what: &str) -> R {
    rt.typed_write_bytes(into, 0, &d.bytes);
    if d.error {
        return Err(rt.syntax_error(&format!("invalid {} string", what)));
    }
    let o = rt.new_plain_object();
    rt.def_val(o, "read", Value::Number(d.read as f64), WEC);
    rt.def_val(o, "written", Value::Number(d.bytes.len() as f64), WEC);
    Ok(Value::Object(o))
}

fn set_from_base64(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let into = this_u8(rt, this)?;
    let s = input_string(rt, &arg(args, 0))?;
    let (url, last) = base64_options(rt, &arg(args, 1))?;
    let max = match rt.typed_view_len(into) {
        Some(n) => n,
        None => return Err(rt.type_error("typed array is detached or out of bounds")),
    };
    let d = decode_base64(s.as_slice(), url, last, max);
    finish_set(rt, into, d, "base64")
}

fn set_from_hex(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let into = this_u8(rt, this)?;
    let s = input_string(rt, &arg(args, 0))?;
    let max = match rt.typed_view_len(into) {
        Some(n) => n,
        None => return Err(rt.type_error("typed array is detached or out of bounds")),
    };
    let d = decode_hex(s.as_slice(), max);
    finish_set(rt, into, d, "hex")
}

fn to_base64(rt: &mut Runtime, this: &Value, args: &[Value]) -> R {
    let o = this_u8(rt, this)?;
    let opts = read_options(rt, &arg(args, 0))?;
    let url = string_option(rt, opts, "alphabet", &["base64", "base64url"])? == 1;
    let omit = match opts {
        Some(op) => {
            let v = rt.get_str(op, "omitPadding")?;
            rt.to_boolean(&v)
        }
        None => false,
    };
    let bytes = match rt.typed_read_bytes(o) {
        Some(b) => b,
        None => return Err(rt.type_error("typed array is detached or out of bounds")),
    };
    let table = if url { URL } else { STD };
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        let k = c.len() + 1;
        for i in 0..4 {
            if i < k {
                out.push(table[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else if !omit {
                out.push('=');
            }
        }
    }
    Ok(Value::str(&out))
}

fn to_hex(rt: &mut Runtime, this: &Value, _args: &[Value]) -> R {
    let o = this_u8(rt, this)?;
    let bytes = match rt.typed_read_bytes(o) {
        Some(b) => b,
        None => return Err(rt.type_error("typed array is detached or out of bounds")),
    };
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    Ok(Value::str(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn base64_last_chunk_handling() {
        let d = decode_base64(&units("Zm9vYg"), false, LastChunk::Loose, usize::MAX);
        assert_eq!((d.read, d.bytes.as_slice(), d.error), (6, &b"foob"[..], false));
        let d = decode_base64(&units("Zm9vYg"), false, LastChunk::Strict, usize::MAX);
        assert!(d.error);
        let d = decode_base64(&units("Zm9vYg"), false, LastChunk::StopBeforePartial, usize::MAX);
        assert_eq!((d.read, d.bytes.as_slice(), d.error), (4, &b"foo"[..], false));
        // Non-zero padding bits are only an error in strict mode.
        assert!(decode_base64(&units("Zm9vYh=="), false, LastChunk::Strict, usize::MAX).error);
        assert!(!decode_base64(&units("Zm9vYh=="), false, LastChunk::Loose, usize::MAX).error);
    }

    #[test]
    fn base64_max_length_stops_on_chunk_boundary() {
        let d = decode_base64(&units("Zm9vYmFy"), false, LastChunk::Loose, 4);
        assert_eq!((d.read, d.bytes.as_slice()), (4, &b"foo"[..]));
        let d = decode_hex(&units("0aff10"), 2);
        assert_eq!((d.read, d.bytes.as_slice(), d.error), (4, &[0x0a, 0xff][..], false));
    }
}
