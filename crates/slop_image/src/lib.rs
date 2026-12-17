//! Image decoding, written from scratch.
//!
//! [`decode`] looks at the first bytes of a file to tell what it is and
//! turns it into 8-bit RGBA; for animations, the first frame:
//!
//! - PNG: every colour type and bit depth, palettes and `tRNS`, Adam7
//!   interlacing, APNG, `gAMA`, Exif orientation (`eXIf`).
//! - JPEG: baseline and progressive DCT, Huffman or arithmetic coded, 8 or
//!   12 bits per sample, grey / YCbCr / RGB / CMYK / YCCK, any chroma
//!   subsampling, restart intervals, EXIF orientation; lossless JPEG of 2 to
//!   16 bits; hierarchical mode (DHP/EXP, differential frames).
//! - GIF, animated or not.
//! - BMP and ICO/CUR (the largest entry).
//! - WebP: lossy (VP8 key frames) and lossless (VP8L), alpha, animation,
//!   Exif orientation.
//!
//! - TIFF (6.0 and BigTIFF): strips and tiles, none / PackBits / LZW /
//!   Deflate / JPEG / CCITT G3 and G4, predictors 2 and 3, 1 to 32-bit
//!   integer and 16 to 64-bit float samples, grey / RGB / palette / CMYK /
//!   YCbCr / CIELab, alpha, orientation; the first page.
//! - AVIF and HEIC: the HEIF container (grids, alpha items, `irot`, `imir`,
//!   `clap`, `colr`) around an AV1 or HEVC intra picture, both decoded here
//!   (8 to 12 bits, 4:0:0 to 4:4:4); H.273 matrices, PQ and HLG tone-mapped.
//!   Image sequences show their first frame.
//! - JPEG XL: codestream and container, Modular and VarDCT, all transforms,
//!   patches, Gaborish and EPF, recompressed JPEGs, animation.
//!
//! [`decode_animation`] gives every frame of an animated GIF, APNG, WebP or
//! JPEG XL, composited (disposal and blending applied) as browsers show them.
//!
//! Colour is converted to sRGB where the file says it is something else:
//! ICC profiles, matrix/TRC and LUT-based (v2 and v4, RGB, grey and CMYK; PNG
//! `iCCP`, JPEG APP2, WebP `ICCP`, TIFF, HEIF `colr`), PNG `cICP` (Display
//! P3), `cHRM` and `gAMA`. 16-bit PNG samples are rounded, and
//! colour-converted at full precision.
//!
//! Not supported: arithmetic-coded lossless JPEG, old-style TIFF JPEG
//! without its interchange pointer, inter frames of AVIF/HEIC sequences,
//! and ICC `D2Bx` float tags.
//!
//! Damaged files are decoded as far as they go where that makes sense (a
//! truncated download still shows its top half); files that are hopeless give
//! an error. Nothing here panics on malformed input.

mod anim;
mod av1;
mod bmp;
mod colour;
mod exif;
mod gif;
mod heif;
mod hevc;
mod jpeg;
mod jxl;
mod png;
mod resize;
mod tiff;
mod webp;
mod yuv;

pub use anim::{Animation, Frame, MAX_ANIMATION_PIXELS};

/// The VP8 building blocks behind lossy WebP (RFC 6386): boolean decoder,
/// tables, residual tokens, inverse transforms, intra prediction, loop
/// filters and YUV to RGBA. Shared with the VP8 video decoder in
/// `slop_media`, which adds inter frames on top; `decode` is the WebP key
/// frame decoder itself.
pub mod vp8 {
    pub use crate::webp::vp8::*;
}
pub use exif::{sniff_orientation, unorient};
pub use resize::ResizeFilter;

/// Images wider or taller than this are refused.
pub const MAX_DIMENSION: u32 = 16384;
/// Images with more pixels than this are refused (decompression bombs).
pub const MAX_PIXELS: u64 = 100_000_000;

/// A decoded image: 8-bit RGBA with straight (non-premultiplied) alpha, rows
/// from the top, `rgba.len() == width * height * 4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Gif,
    Bmp,
    WebP,
    /// Windows icons and cursors.
    Ico,
    Tiff,
    /// HEIF files whose image is AV1 coded.
    Avif,
    /// HEIF files whose image is HEVC coded (and other HEIF brands).
    Heic,
    JpegXl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    /// The data does not start like any image format we know.
    UnknownFormat,
    /// The file ends before there is anything to show.
    Truncated,
    /// The file breaks its format's rules.
    Invalid(&'static str),
    /// A valid file using a feature (or format) that is not implemented.
    Unsupported(&'static str),
    /// Zero-sized, or larger than [`MAX_DIMENSION`] / [`MAX_PIXELS`].
    BadDimensions,
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImageError::UnknownFormat => f.write_str("unknown image format"),
            ImageError::Truncated => f.write_str("image file is truncated"),
            ImageError::Invalid(what) => write!(f, "invalid image: {what}"),
            ImageError::Unsupported(what) => write!(f, "unsupported image: {what}"),
            ImageError::BadDimensions => f.write_str("image is empty or too large"),
        }
    }
}

impl std::error::Error for ImageError {}

/// Tell the format of an image from its first bytes.
pub fn sniff(data: &[u8]) -> Option<Format> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(Format::Png)
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(Format::Jpeg)
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some(Format::Gif)
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some(Format::WebP)
    } else if data.len() >= 18 && &data[..2] == b"BM" && matches!(data[14], 12 | 40 | 52 | 56 | 64 | 108 | 124) {
        Some(Format::Bmp)
    } else if data.len() >= 22
        && data[0] == 0
        && data[1] == 0
        && matches!(data[2], 1 | 2)
        && data[3] == 0
        && (data[4] != 0 || data[5] != 0)
        && data[9] == 0
    {
        // No magic number: reserved zeros, type 1 (icon) or 2 (cursor), a
        // non-zero image count, and the first entry's reserved byte.
        Some(Format::Ico)
    } else if data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") || data.starts_with(b"II+\0") || data.starts_with(b"MM\0+") {
        Some(Format::Tiff)
    } else if data.starts_with(&[0xff, 0x0a]) || data.starts_with(b"\0\0\0\x0cJXL \r\n\x87\n") {
        Some(Format::JpegXl)
    } else {
        heif_brand(data)
    }
}

/// An ISO base media file (ISO/IEC 14496-12) whose `ftyp` box names an
/// AVIF or HEIF brand as its major or a compatible brand.
fn heif_brand(data: &[u8]) -> Option<Format> {
    if data.len() < 16 || &data[4..8] != b"ftyp" {
        return None;
    }
    let size = (u32be(data, 0)? as usize).clamp(16, data.len().min(4096));
    let brands: Vec<&[u8]> = std::iter::once(&data[8..12]).chain(data[16..size].chunks_exact(4)).collect();
    if brands.iter().any(|b| matches!(*b, b"avif" | b"avis")) {
        Some(Format::Avif)
    } else if brands.iter().any(|b| matches!(*b, b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1")) {
        Some(Format::Heic)
    } else {
        None
    }
}

/// Decode an image of any supported format.
pub fn decode(data: &[u8]) -> Result<Image, ImageError> {
    match sniff(data) {
        Some(Format::Png) => png::decode(data),
        Some(Format::Jpeg) => jpeg::decode(data),
        Some(Format::Gif) => gif::decode(data),
        Some(Format::Bmp) => bmp::decode(data),
        Some(Format::Ico) => bmp::decode_ico(data),
        Some(Format::WebP) => webp::decode(data),
        Some(Format::Tiff) => tiff::decode(data),
        Some(Format::Avif | Format::Heic) => heif::decode(data),
        Some(Format::JpegXl) => jxl::decode(data),
        None => Err(ImageError::UnknownFormat),
    }
}

/// Decode every frame of an animated GIF, PNG (APNG) or WebP, composited
/// onto the canvas in turn. Other images (and still ones) give one frame.
pub fn decode_animation(data: &[u8]) -> Result<Animation, ImageError> {
    match sniff(data) {
        Some(Format::Gif) => gif::decode_animation(data),
        Some(Format::Png) => png::decode_animation(data),
        Some(Format::WebP) => webp::decode_animation(data),
        Some(Format::JpegXl) => jxl::decode_animation(data),
        Some(_) => decode(data).map(Animation::still),
        None => Err(ImageError::UnknownFormat),
    }
}

impl Image {
    /// A fully transparent image. Checks the size limits.
    pub(crate) fn blank(width: u32, height: u32) -> Result<Image, ImageError> {
        let pixels = check_size(width, height)?;
        Ok(Image { width, height, rgba: vec![0; pixels * 4] })
    }
}

/// Validate dimensions read from a file and return the pixel count.
pub(crate) fn check_size(width: u32, height: u32) -> Result<usize, ImageError> {
    let pixels = u64::from(width) * u64::from(height);
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION || pixels > MAX_PIXELS {
        return Err(ImageError::BadDimensions);
    }
    Ok(pixels as usize)
}

pub(crate) fn u16le(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

pub(crate) fn u32le(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

pub(crate) fn u16be(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

pub(crate) fn u32be(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}
