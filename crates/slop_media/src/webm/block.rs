//! The Block and SimpleBlock payload: a small header followed by one or
//! more frames, possibly packed together with lacing.
//!
//! Layout (RFC 9559 Section 10, "Block Structure"):
//!
//! ```text
//! track number   EBML variable-size integer (marker stripped)
//! timestamp      16-bit signed big-endian, relative to the Cluster Timestamp
//! flags          1 byte
//! [lacing head]  only when the lacing bits in flags are non-zero
//! frame data
//! ```
//!
//! Flags (RFC 9559 Sections 10.1 and 10.2): bit 0x80 keyframe (SimpleBlock
//! only), 0x08 invisible, 0x06 lacing (00 none, 01 Xiph, 11 EBML, 10 fixed
//! size), 0x01 discardable (SimpleBlock only). In a plain Block the
//! keyframe and discardable bits are reserved; keyframes are signalled by the
//! absence of ReferenceBlock in the BlockGroup instead.

use super::WebmError;
use super::ebml::read_vint;

/// Keyframe flag, SimpleBlock only.
pub(crate) const FLAG_KEYFRAME: u8 = 0x80;
/// Invisible flag: the frame is decoded but not displayed.
pub(crate) const FLAG_INVISIBLE: u8 = 0x08;
/// Discardable flag, SimpleBlock only.
pub(crate) const FLAG_DISCARDABLE: u8 = 0x01;

/// A parsed Block or SimpleBlock, borrowing its frames from the payload.
#[derive(Debug)]
pub(crate) struct RawBlock<'a> {
    pub track: u64,
    pub timestamp: i16,
    pub flags: u8,
    pub frames: Vec<&'a [u8]>,
}

/// Parses the payload of a Block (inside a BlockGroup) or SimpleBlock.
pub(crate) fn parse_block(data: &[u8]) -> Result<RawBlock<'_>, WebmError> {
    let track = read_vint(data)
        .map_err(|_| WebmError::BadBlock("invalid track number"))?
        .ok_or(WebmError::BadBlock("truncated track number"))?;
    if track.value == 0 {
        return Err(WebmError::BadBlock("track number 0"));
    }
    let rest = &data[track.len..];
    if rest.len() < 3 {
        return Err(WebmError::BadBlock("truncated block header"));
    }
    let timestamp = i16::from_be_bytes([rest[0], rest[1]]);
    let flags = rest[2];
    let body = &rest[3..];
    let frames = match (flags >> 1) & 0x03 {
        0b00 => vec![body],
        0b01 => xiph_lacing(body)?,
        0b10 => fixed_lacing(body)?,
        _ => ebml_lacing(body)?,
    };
    Ok(RawBlock {
        track: track.value,
        timestamp,
        flags,
        frames,
    })
}

/// Reads the lace count byte and returns (number of frames, rest).
/// The count is one byte holding "number of frames minus one", so a block
/// never holds more than 256 laced frames (RFC 9559 Section 10.4).
fn lace_count(body: &[u8]) -> Result<(usize, &[u8]), WebmError> {
    let (&count_minus_one, rest) = body
        .split_first()
        .ok_or(WebmError::BadLacing("missing frame count"))?;
    Ok((usize::from(count_minus_one) + 1, rest))
}

/// Splits `data` into frames of the given sizes, the last frame taking
/// whatever remains (every lacing scheme stores all sizes but the last).
fn split_frames<'a>(data: &'a [u8], sizes: &[u64]) -> Result<Vec<&'a [u8]>, WebmError> {
    let total: u64 = sizes
        .iter()
        .try_fold(0u64, |acc, &s| acc.checked_add(s))
        .ok_or(WebmError::BadLacing("frame sizes overflow"))?;
    if total > data.len() as u64 {
        return Err(WebmError::BadLacing("frame sizes exceed block size"));
    }
    let mut frames = Vec::with_capacity(sizes.len() + 1);
    let mut pos = 0usize;
    for &s in sizes {
        // Fits: the total was checked against data.len() above.
        let end = pos + s as usize;
        frames.push(&data[pos..end]);
        pos = end;
    }
    frames.push(&data[pos..]);
    Ok(frames)
}

/// Xiph lacing (RFC 9559 Section 10.4.2): each size except the last is
/// written as a run of bytes that are summed, the run ending at the first
/// byte that is not 255 (the same scheme as Ogg page segment tables).
fn xiph_lacing(body: &[u8]) -> Result<Vec<&[u8]>, WebmError> {
    let (count, mut rest) = lace_count(body)?;
    let mut sizes = Vec::with_capacity(count - 1);
    for _ in 0..count - 1 {
        let mut size = 0u64;
        loop {
            let (&b, tail) = rest
                .split_first()
                .ok_or(WebmError::BadLacing("truncated Xiph lace sizes"))?;
            rest = tail;
            size += u64::from(b);
            if b != 255 {
                break;
            }
        }
        sizes.push(size);
    }
    split_frames(rest, &sizes)
}

/// Fixed-size lacing (RFC 9559 Section 10.4.4): only the count is stored;
/// the frames share the remaining bytes evenly.
fn fixed_lacing(body: &[u8]) -> Result<Vec<&[u8]>, WebmError> {
    let (count, rest) = lace_count(body)?;
    if rest.len() % count != 0 {
        return Err(WebmError::BadLacing(
            "fixed-size lacing does not divide the block evenly",
        ));
    }
    let size = rest.len() / count;
    Ok((0..count)
        .map(|i| &rest[i * size..(i + 1) * size])
        .collect())
}

/// EBML lacing (RFC 9559 Section 10.4.3): the first size is an unsigned
/// EBML variable-size integer; each following size (except the implicit
/// last one) is stored as a signed difference from the previous size. A
/// signed VINT of length `n` is the unsigned value minus `2^(7n-1) - 1`.
fn ebml_lacing(body: &[u8]) -> Result<Vec<&[u8]>, WebmError> {
    let (count, mut rest) = lace_count(body)?;
    let mut sizes = Vec::with_capacity(count - 1);
    if count > 1 {
        let first = read_vint(rest)
            .map_err(|_| WebmError::BadLacing("invalid EBML lace size"))?
            .ok_or(WebmError::BadLacing("truncated EBML lace sizes"))?;
        rest = &rest[first.len..];
        sizes.push(first.value);
        let mut prev = i128::from(first.value);
        for _ in 1..count - 1 {
            let v = read_vint(rest)
                .map_err(|_| WebmError::BadLacing("invalid EBML lace size"))?
                .ok_or(WebmError::BadLacing("truncated EBML lace sizes"))?;
            rest = &rest[v.len..];
            let bias = (1i128 << (7 * v.len - 1)) - 1;
            let size = prev + i128::from(v.value) - bias;
            if size < 0 || size > i128::from(u64::MAX) {
                return Err(WebmError::BadLacing("negative EBML lace size"));
            }
            sizes.push(size as u64);
            prev = size;
        }
    }
    split_frames(rest, &sizes)
}
