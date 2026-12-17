//! EBML primitives: variable-size integers, Element IDs and Element Data
//! Sizes, and the typed payload readers (unsigned/signed integer, float,
//! string). Everything here follows RFC 8794 ("Extensible Binary Meta
//! Language").
//!
//! The readers come in two flavours:
//!
//! * the header readers ([`read_vint`], [`read_id`], [`read_size`]) return
//!   `Ok(None)` when the buffer ends before the value does, so the streaming
//!   demuxer can wait for more bytes instead of failing;
//! * the payload readers ([`uint`], [`sint`], [`float`], [`string`]) work on a
//!   payload that is already complete.

use super::WebmError;

/// A decoded variable-size integer (RFC 8794 Section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Vint {
    /// The value with the VINT_MARKER bit removed (VINT_DATA).
    pub value: u64,
    /// The raw bytes as a big-endian number, marker bit included. Element
    /// IDs are conventionally written this way (e.g. `0x1A45DFA3`).
    pub raw: u64,
    /// Encoded length in bytes (VINT_WIDTH + 1), 1..=8.
    pub len: usize,
}

impl Vint {
    /// True when every VINT_DATA bit is set. For an Element Data Size this
    /// means "unknown size" (RFC 8794 Section 6.2); for an Element ID it is
    /// reserved and invalid (RFC 8794 Section 5).
    pub fn is_all_ones(&self) -> bool {
        self.value == (1u64 << (7 * self.len)) - 1
    }
}

/// Reads one variable-size integer from the start of `buf`
/// (RFC 8794 Section 4.1 to 4.4).
///
/// The number of leading zero bits in the first byte (VINT_WIDTH) gives the
/// total length; the following `1` bit is the VINT_MARKER and the rest is
/// VINT_DATA. A first byte of `0x00` would mean a length above eight bytes,
/// which EBML allows in principle but Matroska never uses
/// (EBMLMaxSizeLength and EBMLMaxIDLength default to 8 and 4), so we reject it.
///
/// Returns `Ok(None)` if `buf` is too short to hold the whole integer.
pub(crate) fn read_vint(buf: &[u8]) -> Result<Option<Vint>, WebmError> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    if first == 0 {
        return Err(WebmError::InvalidVint);
    }
    let len = first.leading_zeros() as usize + 1;
    if buf.len() < len {
        return Ok(None);
    }
    let raw = buf[..len]
        .iter()
        .fold(0u64, |acc, &b| (acc << 8) | u64::from(b));
    let marker = 1u64 << (7 * len);
    Ok(Some(Vint {
        value: raw ^ marker,
        raw,
        len,
    }))
}

/// Reads an Element ID (RFC 8794 Section 5).
///
/// Element IDs keep their marker bit, are at most four bytes long in
/// Matroska (EBMLMaxIDLength = 4), and may not have VINT_DATA that is all
/// zeros or all ones. Returns the ID and its encoded length.
pub(crate) fn read_id(buf: &[u8]) -> Result<Option<(u32, usize)>, WebmError> {
    let Some(v) = read_vint(buf)? else {
        return Ok(None);
    };
    if v.len > 4 || v.value == 0 || v.is_all_ones() {
        return Err(WebmError::InvalidElementId);
    }
    // At most four bytes, so the raw value always fits.
    Ok(Some((v.raw as u32, v.len)))
}

/// Reads an Element Data Size (RFC 8794 Section 6).
///
/// Returns `Some(size)` for a known size and `None` for the reserved
/// "unknown size" value (all VINT_DATA bits set, Section 6.2), which live
/// streams use for Segment and Cluster because the muxer cannot seek back
/// to patch the size in. The second tuple member is the encoded length.
#[allow(clippy::type_complexity)]
pub(crate) fn read_size(buf: &[u8]) -> Result<Option<(Option<u64>, usize)>, WebmError> {
    let Some(v) = read_vint(buf)? else {
        return Ok(None);
    };
    let size = if v.is_all_ones() { None } else { Some(v.value) };
    Ok(Some((size, v.len)))
}

/// Reads an Unsigned Integer Element payload (RFC 8794 Section 7.2):
/// zero to eight big-endian bytes; an empty payload means 0.
pub(crate) fn uint(id: u32, payload: &[u8]) -> Result<u64, WebmError> {
    if payload.len() > 8 {
        return Err(WebmError::BadElement {
            id,
            reason: "unsigned integer longer than 8 bytes",
        });
    }
    Ok(payload
        .iter()
        .fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
}

/// Reads a Signed Integer Element payload (RFC 8794 Section 7.1):
/// zero to eight big-endian two's-complement bytes; empty means 0.
pub(crate) fn sint(id: u32, payload: &[u8]) -> Result<i64, WebmError> {
    if payload.len() > 8 {
        return Err(WebmError::BadElement {
            id,
            reason: "signed integer longer than 8 bytes",
        });
    }
    if payload.is_empty() {
        return Ok(0);
    }
    let unsigned = uint(id, payload)?;
    // Sign-extend from the top bit of the first byte.
    let shift = 64 - 8 * payload.len() as u32;
    Ok(((unsigned << shift) as i64) >> shift)
}

/// Reads a Float Element payload (RFC 8794 Section 7.3): empty (0.0), or a
/// big-endian IEEE 754 binary32 or binary64.
pub(crate) fn float(id: u32, payload: &[u8]) -> Result<f64, WebmError> {
    match payload.len() {
        0 => Ok(0.0),
        4 => {
            let b: [u8; 4] = payload.try_into().map_err(|_| WebmError::InvalidVint)?;
            Ok(f64::from(f32::from_be_bytes(b)))
        }
        8 => {
            let b: [u8; 8] = payload.try_into().map_err(|_| WebmError::InvalidVint)?;
            Ok(f64::from_be_bytes(b))
        }
        _ => Err(WebmError::BadElement {
            id,
            reason: "float must be 0, 4 or 8 bytes",
        }),
    }
}

/// Reads a String or UTF-8 Element payload (RFC 8794 Sections 7.4 and 7.5).
/// The value may be padded with trailing NUL bytes, which are cut off.
/// Invalid UTF-8 is replaced rather than rejected: these strings (codec IDs,
/// names) are informative and a bad byte should not stop playback.
pub(crate) fn string(payload: &[u8]) -> String {
    let end = payload
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(payload.len());
    String::from_utf8_lossy(&payload[..end]).into_owned()
}

/// Iterates over the child elements of a fully buffered Master Element,
/// yielding `(id, payload)` pairs.
///
/// Inside such a buffer every child must have a known size that fits in the
/// parent; anything else is an error and ends the iteration.
pub(crate) struct Children<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Children<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Children { data, pos: 0 }
    }

    fn next_child(&mut self) -> Result<(u32, &'a [u8]), WebmError> {
        let rest = &self.data[self.pos..];
        let (id, id_len) = read_id(rest)?.ok_or(WebmError::UnexpectedEof)?;
        let (size, size_len) = read_size(&rest[id_len..])?.ok_or(WebmError::UnexpectedEof)?;
        let size = size.ok_or(WebmError::UnknownSizeNotAllowed(id))?;
        let start = id_len + size_len;
        let available = (rest.len() - start) as u64;
        if size > available {
            return Err(WebmError::ElementOverflowsParent(id));
        }
        let end = start + size as usize;
        self.pos += end;
        Ok((id, &rest[start..end]))
    }
}

impl<'a> Iterator for Children<'a> {
    type Item = Result<(u32, &'a [u8]), WebmError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.data.len() {
            return None;
        }
        let item = self.next_child();
        if item.is_err() {
            // Stop after the first error: the rest cannot be framed.
            self.pos = self.data.len();
        }
        Some(item)
    }
}
