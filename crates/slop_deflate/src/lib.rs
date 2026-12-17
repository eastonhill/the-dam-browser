//! DEFLATE (RFC 1951), zlib (RFC 1950) and gzip (RFC 1952), written from scratch.
//!
//! [`inflate`] decodes a raw DEFLATE stream; [`zlib_decompress`] and
//! [`gunzip`] unwrap the two common containers and verify their checksums.
//! [`zlib_compress`] / [`deflate_compress_level`] / [`gzip_compress`] are an
//! LZ77 (lazy matching) + dynamic Huffman compressor, e.g. for writing PNGs.
//!
//! Decoding is table-driven: a Huffman code is resolved with one lookup of
//! the next few input bits, plus a second lookup for the rare long codes.

mod checksum;
mod compress;
mod inflate;
mod stream;

pub use checksum::{adler32, adler32_update, crc32, crc32_update};
pub use compress::{
    deflate_compress, deflate_compress_level, gzip_compress, zlib_compress, zlib_compress_level, DEFAULT_LEVEL,
};
pub use stream::{CompressStream, DecompressStatus, DecompressStream, Format};

/// Decompressed output larger than this is refused (decompression bombs).
pub const MAX_OUTPUT: usize = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InflateError {
    /// The input ended in the middle of the stream.
    Truncated,
    /// Block type 3 is reserved.
    InvalidBlockType,
    /// A stored block whose LEN and NLEN fields disagree.
    InvalidStoredLength,
    /// A dynamic block header describing an impossible Huffman code.
    InvalidCodeLengths,
    /// Bits that are not a code word, or a reserved length/distance symbol.
    InvalidSymbol,
    /// A match reaching back before the start of the output.
    InvalidDistance,
    /// The output would exceed [`MAX_OUTPUT`].
    TooLarge,
    /// A malformed zlib or gzip wrapper.
    BadHeader(&'static str),
    /// The Adler-32, CRC-32 or length trailer does not match the data.
    ChecksumMismatch,
}

impl std::fmt::Display for InflateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InflateError::Truncated => f.write_str("compressed data is truncated"),
            InflateError::InvalidBlockType => f.write_str("invalid deflate block type"),
            InflateError::InvalidStoredLength => f.write_str("stored block length check failed"),
            InflateError::InvalidCodeLengths => f.write_str("invalid Huffman code lengths"),
            InflateError::InvalidSymbol => f.write_str("invalid Huffman code or symbol"),
            InflateError::InvalidDistance => f.write_str("match distance reaches before start of data"),
            InflateError::TooLarge => f.write_str("decompressed data is too large"),
            InflateError::BadHeader(what) => write!(f, "bad header: {what}"),
            InflateError::ChecksumMismatch => f.write_str("checksum mismatch"),
        }
    }
}

impl std::error::Error for InflateError {}

/// Decompress a raw DEFLATE stream (RFC 1951), returning both the decoded
/// bytes and how many input bytes were consumed.
pub fn inflate_exact(data: &[u8]) -> Result<(Vec<u8>, usize), InflateError> {
    let mut out = Vec::with_capacity(initial_capacity(data.len()));
    let used = inflate::inflate_into(data, &mut out, MAX_OUTPUT)?;
    Ok((out, used))
}

/// Decompress a raw DEFLATE stream (RFC 1951). Bytes after the final block
/// are ignored.
pub fn inflate(data: &[u8]) -> Result<Vec<u8>, InflateError> {
    inflate_exact(data).map(|(out, _)| out)
}

/// Decompress a zlib stream (RFC 1950), returning both the decoded bytes and
/// how many input bytes were consumed (including header and Adler-32 trailer).
pub fn zlib_decompress_exact(data: &[u8]) -> Result<(Vec<u8>, usize), InflateError> {
    let body = zlib_body(data)?;
    let mut out = Vec::with_capacity(initial_capacity(data.len()));
    let used = inflate::inflate_into(body, &mut out, MAX_OUTPUT)?;
    let trailer = body.get(used..used + 4).ok_or(InflateError::Truncated)?;
    if u32::from_be_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]) != adler32(&out) {
        return Err(InflateError::ChecksumMismatch);
    }
    Ok((out, 2 + used + 4))
}

/// Decompress a zlib stream (RFC 1950): a two-byte header, DEFLATE data and
/// the Adler-32 of the uncompressed data.
pub fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>, InflateError> {
    zlib_decompress_exact(data).map(|(out, _)| out)
}

/// Like [`zlib_decompress`], but returns whatever could be decoded when the
/// stream is damaged or cut short, and does not check the Adler-32. For
/// showing the top half of a truncated PNG. Stops quietly at `limit` bytes.
pub fn zlib_decompress_lossy(data: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    if let Ok(body) = zlib_body(data) {
        out.reserve(initial_capacity(data.len()).min(limit));
        let _ = inflate::inflate_into(body, &mut out, limit);
        out.truncate(limit);
    }
    out
}

/// Check the zlib header (RFC 1950 section 2.2) and return what follows it.
fn zlib_body(data: &[u8]) -> Result<&[u8], InflateError> {
    let (&cmf, &flg) = match data {
        [cmf, flg, ..] => (cmf, flg),
        _ => return Err(InflateError::Truncated),
    };
    if cmf & 0x0f != 8 || cmf >> 4 > 7 {
        return Err(InflateError::BadHeader("not a zlib stream"));
    }
    if !(u16::from(cmf) << 8 | u16::from(flg)).is_multiple_of(31) {
        return Err(InflateError::BadHeader("zlib header check failed"));
    }
    if flg & 0x20 != 0 {
        return Err(InflateError::BadHeader("zlib preset dictionary"));
    }
    Ok(&data[2..])
}

/// Decompress a gzip file (RFC 1952), returning decoded bytes and exact
/// input bytes consumed. Stops before trailing bytes that do not begin
/// another gzip member.
pub fn gunzip_exact(data: &[u8]) -> Result<(Vec<u8>, usize), InflateError> {
    let mut out = Vec::with_capacity(initial_capacity(data.len()));
    let mut rest = data;
    loop {
        let body = gzip_body(rest)?;
        let start = out.len();
        let used = inflate::inflate_into(body, &mut out, MAX_OUTPUT)?;
        let trailer = body.get(used..used + 8).ok_or(InflateError::Truncated)?;
        let crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
        let size = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
        let member = &out[start..];
        if crc != crc32(member) || size != member.len() as u32 {
            return Err(InflateError::ChecksumMismatch);
        }
        rest = &body[used + 8..];
        if !rest.starts_with(&[0x1f, 0x8b]) {
            return Ok((out, data.len() - rest.len()));
        }
    }
}

/// Decompress a gzip file (RFC 1952). A file may hold several members, whose
/// contents are concatenated; each one's CRC-32 and length are verified.
/// Trailing bytes that are not another member (padding) are ignored.
pub fn gunzip(data: &[u8]) -> Result<Vec<u8>, InflateError> {
    gunzip_exact(data).map(|(out, _)| out)
}

/// Skip a gzip member header (RFC 1952 section 2.3) with its optional fields.
fn gzip_body(data: &[u8]) -> Result<&[u8], InflateError> {
    if data.len() < 2 {
        return Err(InflateError::Truncated);
    }
    if data[0] != 0x1f || data[1] != 0x8b {
        return Err(InflateError::BadHeader("not a gzip file"));
    }
    if data.len() < 10 {
        return Err(InflateError::Truncated);
    }
    if data[2] != 8 {
        return Err(InflateError::BadHeader("unknown gzip compression method"));
    }
    let flags = data[3];
    if flags & 0xe0 != 0 {
        return Err(InflateError::BadHeader("reserved gzip flags set"));
    }
    let mut pos = 10;
    if flags & 0x04 != 0 {
        // FEXTRA: two-byte length, then that many bytes.
        let len = data.get(pos..pos + 2).ok_or(InflateError::Truncated)?;
        pos += 2 + usize::from(u16::from_le_bytes([len[0], len[1]]));
    }
    for flag in [0x08, 0x10] {
        // FNAME, FCOMMENT: zero-terminated strings.
        if flags & flag != 0 {
            let s = data.get(pos..).ok_or(InflateError::Truncated)?;
            pos += s.iter().position(|&b| b == 0).ok_or(InflateError::Truncated)? + 1;
        }
    }
    if flags & 0x02 != 0 {
        // FHCRC: the low 16 bits of the CRC-32 of the header so far.
        let stored = data.get(pos..pos + 2).ok_or(InflateError::Truncated)?;
        let header = data.get(..pos).ok_or(InflateError::Truncated)?;
        if u16::from_le_bytes([stored[0], stored[1]]) != crc32(header) as u16 {
            return Err(InflateError::BadHeader("gzip header CRC mismatch"));
        }
        pos += 2;
    }
    data.get(pos..).ok_or(InflateError::Truncated)
}

/// A guess at the output size, bounded so that a tiny hostile input cannot
/// make us reserve much.
fn initial_capacity(compressed: usize) -> usize {
    compressed.saturating_mul(3).clamp(256, 1 << 24)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zlib_decompress_lossy_flushes_truncated_blocks() {
        // Truncated stored block (e.g. progressive Adam7 PNG truncated after pass 1).
        let stored = [0x08u8, 0x99, 0x01, 55, 0, !55u8, 0xff, 0x00, 0x3c, 0xfd, 0xe6, 0x00, 0x33, 0x5f];
        assert_eq!(zlib_decompress_lossy(&stored, 55), &[0x00, 0x3c, 0xfd, 0xe6, 0x00, 0x33, 0x5f]);

        // Truncated compressed block keeps prefix bytes decoded before EOF.
        let payload: Vec<u8> = (0..512u32).map(|i| ((i * 37) & 0xff) as u8).collect();
        let compressed = zlib_compress(&payload);
        let partial = zlib_decompress_lossy(&compressed[..compressed.len() / 2], payload.len());
        assert!(!partial.is_empty() && partial.len() < payload.len());
        assert_eq!(partial.as_slice(), &payload[..partial.len()]);
    }
}
