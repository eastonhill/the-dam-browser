//! TIFF: TIFF 6.0 (Adobe, 1992), Adobe's TIFF Technical Notes (Deflate,
//! the floating-point predictor, 16- and 24-bit floats, new-style JPEG)
//! and BigTIFF. The first image (IFD) of a file is decoded.
//!
//! - Little- and big-endian files, classic and BigTIFF.
//! - Strips and tiles, PlanarConfiguration 1 (chunky) and 2 (planar).
//! - Compression: none, PackBits, LZW, Deflate (8 and 32946), JPEG (7, with
//!   JPEGTables; 6 when it points at a whole JPEG stream), CCITT modified
//!   Huffman (2), T.4 (3, one- and two-dimensional) and T.6 (4).
//! - Predictors 2 (horizontal differencing) and 3 (floating point).
//! - WhiteIsZero, BlackIsZero, RGB, Palette, CMYK (Separated, InkSet 1),
//!   YCbCr (any subsampling) and CIE L*a*b* (CIELab and ICCLab).
//! - 1 to 32 bits per integer sample, signed or not; 16-, 24-, 32- and
//!   64-bit floats, shown by clamping to 0..1.
//! - ExtraSamples alpha, associated (premultiplied) or not; Orientation;
//!   ICC profiles (tag 34675).

mod fax;
mod lzw;

use crate::colour::{CmykTransform, cmyk_icc_transform, icc_transform};
use crate::exif::orient;
use crate::{Image, ImageError, check_size};

// Tags (TIFF 6.0 appendix A, and the Technical Notes).
const IMAGE_WIDTH: u16 = 256;
const IMAGE_LENGTH: u16 = 257;
const BITS_PER_SAMPLE: u16 = 258;
const COMPRESSION: u16 = 259;
const PHOTOMETRIC: u16 = 262;
const FILL_ORDER: u16 = 266;
const STRIP_OFFSETS: u16 = 273;
const ORIENTATION: u16 = 274;
const SAMPLES_PER_PIXEL: u16 = 277;
const ROWS_PER_STRIP: u16 = 278;
const STRIP_BYTE_COUNTS: u16 = 279;
const PLANAR_CONFIGURATION: u16 = 284;
const T4_OPTIONS: u16 = 292;
const PREDICTOR: u16 = 317;
const COLOR_MAP: u16 = 320;
const TILE_WIDTH: u16 = 322;
const TILE_LENGTH: u16 = 323;
const TILE_OFFSETS: u16 = 324;
const TILE_BYTE_COUNTS: u16 = 325;
const INK_SET: u16 = 332;
const EXTRA_SAMPLES: u16 = 338;
const SAMPLE_FORMAT: u16 = 339;
const JPEG_TABLES: u16 = 347;
const JPEG_INTERCHANGE_FORMAT: u16 = 513;
const JPEG_INTERCHANGE_FORMAT_LENGTH: u16 = 514;
const YCBCR_COEFFICIENTS: u16 = 529;
const YCBCR_SUBSAMPLING: u16 = 530;
const REFERENCE_BLACK_WHITE: u16 = 532;
const ICC_PROFILE: u16 = 34675;

/// Largest strip or tile we are willing to decompress, in bytes.
const MAX_CHUNK: usize = 1 << 30;

/// The byte order and offset size of a file.
struct File<'a> {
    data: &'a [u8],
    big_endian: bool,
    bigtiff: bool,
}

/// A directory entry: its field type, count, and where its values are.
#[derive(Clone, Copy)]
struct Entry {
    tag: u16,
    kind: u16,
    count: usize,
    at: usize,
}

/// Size of a value of each field type (TIFF 6.0 section 2; BigTIFF adds 16 to 18).
fn type_size(kind: u16) -> Option<usize> {
    Some(match kind {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 | 16..=18 => 8,
        _ => return None,
    })
}

impl<'a> File<'a> {
    fn bytes<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
        let mut b: [u8; N] = self.data.get(at..at.checked_add(N)?)?.try_into().ok()?;
        if !self.big_endian {
            b.reverse();
        }
        Some(b)
    }

    fn u16(&self, at: usize) -> Option<u16> {
        self.bytes::<2>(at).map(u16::from_be_bytes)
    }

    fn u32(&self, at: usize) -> Option<u32> {
        self.bytes::<4>(at).map(u32::from_be_bytes)
    }

    fn u64(&self, at: usize) -> Option<u64> {
        self.bytes::<8>(at).map(u64::from_be_bytes)
    }

    fn offset(&self, at: usize) -> Option<usize> {
        let v = if self.bigtiff { self.u64(at)? } else { u64::from(self.u32(at)?) };
        usize::try_from(v).ok()
    }

    /// The entries of the IFD at `at`.
    fn ifd(&self, at: usize) -> Option<Vec<Entry>> {
        let (n, first, size, inline) = if self.bigtiff {
            (usize::try_from(self.u64(at)?).ok()?, at + 8, 20, 8)
        } else {
            (usize::from(self.u16(at)?), at + 2, 12, 4)
        };
        let mut entries = Vec::new();
        for i in 0..n {
            let e = first.checked_add(i.checked_mul(size)?)?;
            let Some(tag) = self.u16(e) else { break };
            let kind = self.u16(e + 2)?;
            let count = if self.bigtiff { usize::try_from(self.u64(e + 4)?).ok()? } else { self.u32(e + 4)? as usize };
            let value = e + if self.bigtiff { 12 } else { 8 };
            let Some(bytes) = type_size(kind).and_then(|s| s.checked_mul(count)) else { continue };
            let at = if bytes <= inline { value } else { self.offset(value)? };
            entries.push(Entry { tag, kind, count, at });
        }
        Some(entries)
    }

    fn raw(&self, e: &Entry) -> Option<&'a [u8]> {
        let len = type_size(e.kind)?.checked_mul(e.count)?;
        self.data.get(e.at..e.at.checked_add(len)?)
    }

    /// Integer values (unsigned; signed types are sign-extended into u64).
    fn ints(&self, e: &Entry) -> Option<Vec<u64>> {
        let raw = self.raw(e)?;
        let size = type_size(e.kind)?;
        let mut out = Vec::with_capacity(e.count);
        for (i, &byte) in raw.iter().step_by(size).enumerate() {
            let at = e.at + i * size;
            out.push(match e.kind {
                1 | 7 => u64::from(byte),
                6 => byte as i8 as u64,
                3 => u64::from(self.u16(at)?),
                8 => self.u16(at)? as i16 as u64,
                4 | 13 => u64::from(self.u32(at)?),
                9 => self.u32(at)? as i32 as u64,
                16..=18 => self.u64(at)?,
                _ => return None,
            });
        }
        Some(out)
    }

    /// Numbers of any type, rationals included.
    fn reals(&self, e: &Entry) -> Option<Vec<f64>> {
        match e.kind {
            5 | 10 | 11 | 12 => {
                self.raw(e)?;
                let size = type_size(e.kind)?;
                (0..e.count)
                    .map(|i| {
                        let at = e.at + i * size;
                        Some(match e.kind {
                            5 => f64::from(self.u32(at)?) / f64::from(self.u32(at + 4)?),
                            10 => f64::from(self.u32(at)? as i32) / f64::from(self.u32(at + 4)? as i32),
                            11 => f64::from(f32::from_bits(self.u32(at)?)),
                            _ => f64::from_bits(self.u64(at)?),
                        })
                    })
                    .collect()
            }
            _ => Some(self.ints(e)?.into_iter().map(|v| v as f64).collect()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SampleFormat {
    Unsigned,
    Signed,
    Float,
}

/// How the colour samples are to be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Colour {
    WhiteIsZero,
    BlackIsZero,
    Rgb,
    Palette,
    Cmyk,
    YCbCr,
    /// CIELab (signed a* and b*) or ICCLab (unsigned, offset by half).
    Lab { signed: bool },
}

impl Colour {
    fn channels(self) -> usize {
        match self {
            Colour::WhiteIsZero | Colour::BlackIsZero | Colour::Palette => 1,
            Colour::Cmyk => 4,
            _ => 3,
        }
    }
}

/// What the first IFD says about the image.
struct Tags<'a> {
    big_endian: bool,
    width: usize,
    height: usize,
    bits: u32,
    spp: usize,
    format: SampleFormat,
    compression: u64,
    colour: Colour,
    fill_order: u64,
    orientation: u8,
    planar: bool,
    predictor: u64,
    rows_per_strip: usize,
    offsets: Vec<u64>,
    counts: Vec<u64>,
    tile: Option<(usize, usize)>,
    t4_options: u64,
    colormap: Vec<u64>,
    /// The alpha sample's index, and whether it is premultiplied.
    alpha: Option<(usize, bool)>,
    jpeg_tables: Option<&'a [u8]>,
    /// Old-style JPEG's pointer to a whole JPEG stream.
    jpeg_interchange: Option<&'a [u8]>,
    luma: [f64; 3],
    subsampling: (usize, usize),
    black_white: [f64; 6],
    icc: Option<&'a [u8]>,
}

fn read_tags<'a>(file: &File<'a>, entries: &[Entry]) -> Result<Tags<'a>, ImageError> {
    let find = |tag: u16| entries.iter().find(|e| e.tag == tag);
    let ints = |tag: u16| find(tag).and_then(|e| file.ints(e));
    let int = |tag: u16, default: u64| ints(tag).and_then(|v| v.first().copied()).unwrap_or(default);
    let width = int(IMAGE_WIDTH, 0);
    let height = int(IMAGE_LENGTH, 0);
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return Err(ImageError::BadDimensions);
    };
    check_size(width, height)?;
    let spp = int(SAMPLES_PER_PIXEL, 1);
    if !(1..=64).contains(&spp) {
        return Err(ImageError::Invalid("TIFF SamplesPerPixel"));
    }
    let spp = spp as usize;
    let bits_all = ints(BITS_PER_SAMPLE).unwrap_or_else(|| vec![1]);
    let bits = bits_all.first().copied().unwrap_or(1);
    if bits_all.iter().take(spp).any(|&b| b != bits) {
        return Err(ImageError::Unsupported("TIFF samples of different sizes"));
    }
    let format = match int(SAMPLE_FORMAT, 1) {
        2 => SampleFormat::Signed,
        3 => SampleFormat::Float,
        // 4 is "undefined": read as unsigned.
        _ => SampleFormat::Unsigned,
    };
    let bits_ok = match format {
        SampleFormat::Float => matches!(bits, 16 | 24 | 32 | 64),
        _ => (1..=32).contains(&bits),
    };
    if !bits_ok {
        return Err(ImageError::Unsupported("TIFF bits per sample"));
    }
    let bits = bits as u32;
    let extra = ints(EXTRA_SAMPLES).unwrap_or_default();
    let photometric = match find(PHOTOMETRIC) {
        Some(e) => file.ints(e).and_then(|v| v.first().copied()).unwrap_or(1),
        // Required, but guess from the sample count.
        None => {
            if spp - extra.len().min(spp) >= 3 {
                2
            } else {
                1
            }
        }
    };
    let colour = match photometric {
        0 => Colour::WhiteIsZero,
        1 => Colour::BlackIsZero,
        2 => Colour::Rgb,
        3 => Colour::Palette,
        5 if int(INK_SET, 1) == 1 => Colour::Cmyk,
        6 => Colour::YCbCr,
        8 => Colour::Lab { signed: true },
        9 => Colour::Lab { signed: false },
        4 => return Err(ImageError::Unsupported("TIFF transparency mask")),
        5 => return Err(ImageError::Unsupported("TIFF separations other than CMYK")),
        _ => return Err(ImageError::Unsupported("TIFF photometric interpretation")),
    };
    if spp < colour.channels() {
        return Err(ImageError::Invalid("TIFF has too few samples per pixel"));
    }
    // The first extra sample that is alpha (1 associated, 2 unassociated).
    let alpha = extra
        .iter()
        .take(spp - colour.channels())
        .position(|&e| e == 1 || e == 2)
        .map(|i| (colour.channels() + i, extra[i] == 1));
    let tile = match (int(TILE_WIDTH, 0), int(TILE_LENGTH, 0)) {
        (0, _) | (_, 0) => None,
        (w, h) if w <= 1 << 15 && h <= 1 << 15 => Some((w as usize, h as usize)),
        _ => return Err(ImageError::Unsupported("TIFF tiles that large")),
    };
    let (offsets, counts) = if tile.is_some() {
        (ints(TILE_OFFSETS).unwrap_or_default(), ints(TILE_BYTE_COUNTS).unwrap_or_default())
    } else {
        (ints(STRIP_OFFSETS).unwrap_or_default(), ints(STRIP_BYTE_COUNTS).unwrap_or_default())
    };
    let rows_per_strip = int(ROWS_PER_STRIP, u64::from(u32::MAX));
    let rows_per_strip = if rows_per_strip == 0 { height as usize } else { rows_per_strip.min(u64::from(height)) as usize };
    let reals = |tag: u16| find(tag).and_then(|e| file.reals(e));
    let luma = match reals(YCBCR_COEFFICIENTS) {
        Some(v) if v.len() >= 3 && v[..3].iter().all(|x| x.is_finite() && *x > 0.0) => [v[0], v[1], v[2]],
        _ => [0.299, 0.587, 0.114],
    };
    let sub = ints(YCBCR_SUBSAMPLING).unwrap_or_default();
    let subsampling = match sub.as_slice() {
        [h, v, ..] if matches!(h, 1 | 2 | 4) && matches!(v, 1 | 2 | 4) => (*h as usize, *v as usize),
        [] => (2, 2),
        _ => return Err(ImageError::Invalid("TIFF YCbCrSubSampling")),
    };
    let max = ((1u64 << bits.min(32)) - 1) as f64;
    let half = (1u64 << (bits.min(32) - 1)) as f64;
    let black_white = match reals(REFERENCE_BLACK_WHITE) {
        Some(v) if v.len() >= 6 && v.iter().all(|x| x.is_finite()) => [v[0], v[1], v[2], v[3], v[4], v[5]],
        _ => [0.0, max, half, max, half, max],
    };
    let jpeg_interchange = match (int(JPEG_INTERCHANGE_FORMAT, 0), int(JPEG_INTERCHANGE_FORMAT_LENGTH, 0)) {
        (0, _) => None,
        (at, len) => {
            let at = at as usize;
            let end = if len == 0 { file.data.len() } else { at.saturating_add(len as usize).min(file.data.len()) };
            file.data.get(at..end)
        }
    };
    Ok(Tags {
        big_endian: file.big_endian,
        width: width as usize,
        height: height as usize,
        bits,
        spp,
        format,
        compression: int(COMPRESSION, 1),
        colour,
        fill_order: int(FILL_ORDER, 1),
        orientation: u8::try_from(int(ORIENTATION, 1)).unwrap_or(1),
        planar: int(PLANAR_CONFIGURATION, 1) == 2 && spp > 1,
        predictor: int(PREDICTOR, 1),
        rows_per_strip,
        offsets,
        counts,
        tile,
        t4_options: int(T4_OPTIONS, 0),
        colormap: ints(COLOR_MAP).unwrap_or_default(),
        alpha,
        jpeg_tables: find(JPEG_TABLES).and_then(|e| file.raw(e)),
        jpeg_interchange,
        luma,
        subsampling,
        black_white,
        icc: find(ICC_PROFILE).and_then(|e| file.raw(e)),
    })
}

pub(crate) fn decode(data: &[u8]) -> Result<Image, ImageError> {
    let big_endian = match data.get(..2) {
        Some(b"II") => false,
        Some(b"MM") => true,
        _ => return Err(ImageError::UnknownFormat),
    };
    let mut file = File { data, big_endian, bigtiff: false };
    let first_ifd = match file.u16(2) {
        Some(42) => file.offset(4),
        Some(43) => {
            // BigTIFF: the offset size (8) and a reserved zero, then the offset.
            if file.u16(4) != Some(8) {
                return Err(ImageError::Unsupported("BigTIFF offset size"));
            }
            file.bigtiff = true;
            file.offset(8)
        }
        Some(_) => return Err(ImageError::UnknownFormat),
        None => None,
    };
    let entries = first_ifd.and_then(|at| file.ifd(at)).ok_or(ImageError::Truncated)?;
    let tags = read_tags(&file, &entries)?;
    let image = match tags.compression {
        6 if tags.jpeg_interchange.is_some() => {
            // Old-style JPEG whose IFD points at a complete JPEG stream:
            // decode that, colours and all.
            crate::jpeg::decode(tags.jpeg_interchange.unwrap_or_default())?
        }
        _ => Decoder::new(&tags)?.run(&tags, data)?,
    };
    Ok(orient(image, tags.orientation))
}

/// Decoding state: the output, and for planar files the samples gathered
/// plane by plane.
struct Decoder {
    width: usize,
    height: usize,
    /// Channels kept per pixel: the colour channels, then alpha if any.
    channels: usize,
    image: Image,
    /// Planar files: every pixel's channels, and how many planes reached it.
    planes: Vec<u16>,
    coverage: Vec<u8>,
    convert: Converter,
    decoded_any: bool,
}

/// A strip or tile: where it is in the image, and its size in pixels
/// (tiles may stick out of the image).
struct Chunk {
    x: usize,
    y: usize,
    width: usize,
    rows: usize,
    /// Planar files: which sample this chunk holds.
    plane: Option<usize>,
}

impl Decoder {
    fn new(t: &Tags) -> Result<Decoder, ImageError> {
        let channels = t.colour.channels() + usize::from(t.alpha.is_some());
        let image = Image::blank(t.width as u32, t.height as u32)?;
        let (planes, coverage) = if t.planar {
            (vec![0u16; t.width * t.height * channels], vec![0u8; t.width * t.height])
        } else {
            (Vec::new(), Vec::new())
        };
        Ok(Decoder {
            width: t.width,
            height: t.height,
            channels,
            image,
            planes,
            coverage,
            convert: Converter::new(t)?,
            decoded_any: false,
        })
    }

    fn run(mut self, t: &Tags, data: &[u8]) -> Result<Image, ImageError> {
        let planes = if t.planar { t.spp } else { 1 };
        let (cw, ch) = t.tile.unwrap_or((t.width, t.rows_per_strip.max(1)));
        let across = t.width.div_ceil(cw);
        let down = t.height.div_ceil(ch);
        for plane in 0..planes {
            // Planes that are neither colour nor alpha need not be read.
            if t.planar && self.convert.channel_of(plane).is_none() {
                continue;
            }
            for cy in 0..down {
                for cx in 0..across {
                    let index = (plane * down + cy) * across + cx;
                    let y = cy * ch;
                    let chunk = Chunk {
                        x: cx * cw,
                        y,
                        width: cw,
                        rows: if t.tile.is_some() { ch } else { ch.min(t.height - y) },
                        plane: t.planar.then_some(plane),
                    };
                    let Some(&offset) = t.offsets.get(index) else { continue };
                    let count = t.counts.get(index).copied();
                    self.chunk(t, data, offset, count, &chunk)?;
                }
            }
        }
        if !self.decoded_any {
            return Err(ImageError::Truncated);
        }
        if t.planar {
            let needed = self.convert.planes_needed();
            for (i, px) in self.image.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if usize::from(self.coverage[i]) >= needed {
                    *px = self.convert.pixel(&self.planes[i * self.channels..][..self.channels]);
                }
            }
        }
        // Colour management for the colour spaces that ICC RGB and grey
        // profiles describe.
        if let Some(icc) = t.icc
            && matches!(t.colour, Colour::Rgb | Colour::BlackIsZero | Colour::WhiteIsZero | Colour::YCbCr)
            && let Some(transform) = icc_transform(icc)
        {
            transform.apply(&mut self.image.rgba);
        }
        Ok(self.image)
    }

    /// Decode one strip or tile. Damage loses only what it touches.
    fn chunk(
        &mut self,
        t: &Tags,
        data: &[u8],
        offset: u64,
        count: Option<u64>,
        chunk: &Chunk,
    ) -> Result<(), ImageError> {
        let Ok(offset) = usize::try_from(offset) else { return Ok(()) };
        if offset >= data.len() {
            return Ok(());
        }
        let samples = if chunk.plane.is_some() { 1 } else { t.spp };
        let subsampled = t.colour == Colour::YCbCr && t.subsampling != (1, 1) && t.compression != 7;
        if subsampled && (t.planar || t.bits != 8) {
            return Err(ImageError::Unsupported("TIFF subsampled YCbCr other than 8-bit chunky"));
        }
        let row_bytes = if subsampled {
            let (h, v) = t.subsampling;
            chunk.width.div_ceil(h) * (h * v + 2)
        } else {
            (chunk.width * samples * t.bits as usize).div_ceil(8)
        };
        let row_count = if subsampled { chunk.rows.div_ceil(t.subsampling.1) } else { chunk.rows };
        let expected = row_bytes.checked_mul(row_count).filter(|&n| n <= MAX_CHUNK);
        let expected = expected.ok_or(ImageError::Unsupported("TIFF strips or tiles that large"))?;
        let end = match count {
            Some(n) if n > 0 => offset.saturating_add(usize::try_from(n).unwrap_or(usize::MAX)),
            // No byte count: as much as there is.
            _ => usize::MAX,
        };
        let mut raw = &data[offset..end.min(data.len())];
        let reversed: Vec<u8>;
        if t.fill_order == 2 && !matches!(t.compression, 6 | 7) {
            reversed = raw.iter().map(|b| b.reverse_bits()).collect();
            raw = &reversed;
        }
        if t.compression == 7 {
            return self.jpeg_chunk(t, raw, chunk);
        }
        let mut bytes = match t.compression {
            1 => raw[..raw.len().min(expected)].to_vec(),
            32773 => packbits(raw, expected),
            5 => lzw::decode(raw, expected),
            8 | 32946 => slop_deflate::zlib_decompress_lossy(raw, expected),
            2..=4 => {
                if t.bits != 1 || samples != 1 {
                    return Err(ImageError::Invalid("TIFF fax image with more than one bit per pixel"));
                }
                let mode = match t.compression {
                    2 => fax::Mode::Rle,
                    3 => fax::Mode::Group3 { two_d: t.t4_options & 1 != 0 },
                    _ => fax::Mode::Group4,
                };
                let (mut rows, done) = fax::decode(raw, mode, chunk.width, chunk.rows);
                rows.truncate(done * row_bytes);
                rows
            }
            6 => return Err(ImageError::Unsupported("old-style TIFF JPEG")),
            _ => return Err(ImageError::Unsupported("TIFF compression")),
        };
        if bytes.is_empty() {
            return Ok(());
        }
        // Whole rows, the last one padded if it was cut short.
        let rows = bytes.len().div_ceil(row_bytes);
        bytes.resize(rows * row_bytes, 0);
        match t.predictor {
            2 if !subsampled => horizontal_predictor(&mut bytes, row_bytes, samples, t.bits, t.big_endian),
            3 if t.format == SampleFormat::Float => {
                float_predictor(&mut bytes, row_bytes, samples, t.bits, t.big_endian)
            }
            1 | 2 => {}
            _ => return Err(ImageError::Unsupported("TIFF predictor")),
        }
        let unpacked = if subsampled {
            unpack_ycbcr(&bytes, chunk, t.subsampling, rows)
        } else {
            self.unpack(t, &bytes, row_bytes, samples, chunk, rows)
        };
        let rows = if subsampled { (rows * t.subsampling.1).min(chunk.rows) } else { rows };
        self.place(chunk, &unpacked, rows);
        Ok(())
    }

    /// A JPEG-compressed strip or tile (TIFF Technical Note 2): a JPEG
    /// stream, perhaps without its tables, which JPEGTables then holds.
    fn jpeg_chunk(&mut self, t: &Tags, raw: &[u8], chunk: &Chunk) -> Result<(), ImageError> {
        let mut stream = Vec::new();
        if let Some(tables) = t.jpeg_tables
            && tables.starts_with(&[0xff, 0xd8])
        {
            // The tables' SOI and segments, without their EOI, then the
            // chunk after its SOI.
            let tables = tables.strip_suffix(&[0xff, 0xd9]).unwrap_or(tables);
            stream.extend_from_slice(tables);
            stream.extend_from_slice(raw.strip_prefix(&[0xff, 0xd8]).unwrap_or(raw));
        } else {
            stream.extend_from_slice(raw);
        }
        let Ok(planes) = crate::jpeg::decode_planes(&stream) else { return Ok(()) };
        let samples = if chunk.plane.is_some() { 1 } else { t.spp };
        if planes.planes.len() != samples {
            return Err(ImageError::Invalid("TIFF JPEG with the wrong number of components"));
        }
        let rows = planes.height.min(chunk.rows);
        let mut unpacked = vec![0u16; chunk.width * rows * self.channels];
        for (s, plane) in planes.planes.iter().enumerate() {
            let Some(ch) = self.convert.channel_of(chunk.plane.unwrap_or(s)) else { continue };
            let ch = if chunk.plane.is_some() { 0 } else { ch };
            let stride = if chunk.plane.is_some() { 1 } else { self.channels };
            for y in 0..rows {
                for x in 0..chunk.width.min(planes.width) {
                    let v = plane[y * planes.width + x];
                    unpacked[(y * chunk.width + x) * stride + ch] = u16::from(v) * 257;
                }
            }
        }
        self.place(chunk, &unpacked, rows);
        Ok(())
    }

    /// Read the samples of `rows` rows into 16-bit values, one per kept
    /// channel (or just the one, for a plane).
    fn unpack(&self, t: &Tags, bytes: &[u8], row_bytes: usize, samples: usize, chunk: &Chunk, rows: usize) -> Vec<u16> {
        let stride = if chunk.plane.is_some() { 1 } else { self.channels };
        let mut out = vec![0u16; chunk.width * rows * stride];
        let mut values = vec![0u16; chunk.width * samples];
        let kinds: Vec<Option<(usize, Kind)>> = (0..samples)
            .map(|s| {
                let sample = chunk.plane.unwrap_or(s);
                let ch = self.convert.channel_of(sample)?;
                Some((if chunk.plane.is_some() { 0 } else { ch }, self.convert.kind(ch)))
            })
            .collect();
        for (y, row) in bytes.chunks_exact(row_bytes).take(rows).enumerate() {
            read_samples(row, t, &kinds, samples, &mut values);
            let dst = &mut out[y * chunk.width * stride..][..chunk.width * stride];
            for (x, px) in values.chunks_exact(samples).enumerate() {
                for (s, kind) in kinds.iter().enumerate() {
                    if let Some((ch, _)) = kind {
                        dst[x * stride + ch] = px[s];
                    }
                }
            }
        }
        out
    }

    /// Put unpacked samples in their place: straight into the image for
    /// chunky files, into the gathered planes for planar ones.
    fn place(&mut self, chunk: &Chunk, unpacked: &[u16], rows: usize) {
        let stride = if chunk.plane.is_some() { 1 } else { self.channels };
        let rows = rows.min(self.height.saturating_sub(chunk.y));
        let cols = chunk.width.min(self.width.saturating_sub(chunk.x));
        if rows == 0 || cols == 0 {
            return;
        }
        self.decoded_any = true;
        for y in 0..rows {
            let src = &unpacked[y * chunk.width * stride..];
            let at = (chunk.y + y) * self.width + chunk.x;
            match chunk.plane {
                None => {
                    let dst = &mut self.image.rgba.as_chunks_mut::<4>().0[at..at + cols];
                    for (px, s) in dst.iter_mut().zip(src.chunks_exact(stride)) {
                        *px = self.convert.pixel(s);
                    }
                }
                Some(plane) => {
                    let Some(ch) = self.convert.channel_of(plane) else { return };
                    for (x, &v) in src[..cols].iter().enumerate() {
                        self.planes[(at + x) * self.channels + ch] = v;
                        self.coverage[at + x] = self.coverage[at + x].saturating_add(1);
                    }
                }
            }
        }
    }
}

/// PackBits (TIFF 6.0 section 9): a count byte n, then n + 1 literal bytes
/// (n >= 0) or one byte repeated 1 - n times (n < 0); -128 is a no-op.
fn packbits(data: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(limit.min(data.len().saturating_mul(4)));
    let mut i = 0;
    while out.len() < limit && i < data.len() {
        let n = data[i] as i8;
        i += 1;
        if n >= 0 {
            let len = (n as usize + 1).min(data.len() - i);
            out.extend_from_slice(&data[i..i + len]);
            i += len;
        } else if n != -128 {
            let Some(&b) = data.get(i) else { break };
            out.extend(std::iter::repeat_n(b, (1 - isize::from(n)) as usize));
            i += 1;
        }
    }
    out.truncate(limit);
    out
}

/// Predictor 2 (TIFF 6.0 section 14): each sample is stored as the
/// difference from the same sample of the pixel to its left.
fn horizontal_predictor(bytes: &mut [u8], row_bytes: usize, samples: usize, bits: u32, big_endian: bool) {
    for row in bytes.chunks_exact_mut(row_bytes) {
        match bits {
            8 => {
                for i in samples..row.len() {
                    row[i] = row[i].wrapping_add(row[i - samples]);
                }
            }
            16 | 32 | 64 => {
                let size = bits as usize / 8;
                let read = |b: &[u8]| {
                    let mut v = 0u64;
                    for i in 0..size {
                        let byte = if big_endian { b[i] } else { b[size - 1 - i] };
                        v = v << 8 | u64::from(byte);
                    }
                    v
                };
                let n = row.len() / size;
                for i in samples..n {
                    let v = read(&row[i * size..]).wrapping_add(read(&row[(i - samples) * size..]));
                    for j in 0..size {
                        let byte = (v >> (8 * (size - 1 - j))) as u8;
                        row[i * size + if big_endian { j } else { size - 1 - j }] = byte;
                    }
                }
            }
            // Other sizes are not defined for this predictor; leave them.
            _ => {}
        }
    }
}

/// Predictor 3 (Adobe Photoshop TIFF Technical Note 3): each row of
/// floating-point samples is stored as its bytes, most significant byte of
/// every sample first, then the next byte of every sample, and so on; and
/// those bytes are differenced like predictor 2.
fn float_predictor(bytes: &mut [u8], row_bytes: usize, samples: usize, bits: u32, big_endian: bool) {
    let size = bits as usize / 8;
    let mut tmp = vec![0u8; row_bytes];
    for row in bytes.chunks_exact_mut(row_bytes) {
        for i in samples..row.len() {
            row[i] = row[i].wrapping_add(row[i - samples]);
        }
        let n = row.len() / size;
        for k in 0..n {
            for j in 0..size {
                // Byte j of the sample, most significant first.
                let b = row[j * n + k];
                tmp[k * size + if big_endian { j } else { size - 1 - j }] = b;
            }
        }
        row[..n * size].copy_from_slice(&tmp[..n * size]);
    }
}

/// How a channel's samples become 16-bit values.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Scaled to 0..=65535.
    Scaled,
    /// Kept as they are (palette indices).
    Raw,
    /// Signed, offset by half the range, then scaled (CIELab's a* and b*).
    Centred,
}

/// Read one row's samples, scaled to 16 bits.
fn read_samples(row: &[u8], t: &Tags, kinds: &[Option<(usize, Kind)>], samples: usize, out: &mut [u16]) {
    let bits = t.bits as usize;
    let mut bitpos = 0usize;
    for (i, v) in out.iter_mut().enumerate() {
        let kind = kinds[i % samples];
        let at = bitpos;
        bitpos += bits;
        let Some((_, kind)) = kind else { continue };
        // The raw sample value, as an unsigned number of `bits` bits.
        let raw: u64 = if bits.is_multiple_of(8) {
            let b = &row[at / 8..at / 8 + bits / 8];
            if t.big_endian { b.iter().fold(0, |v, &x| v << 8 | u64::from(x)) } else { b.iter().rev().fold(0, |v, &x| v << 8 | u64::from(x)) }
        } else {
            let mut v = 0u64;
            for k in at..at + bits {
                v = v << 1 | u64::from(row[k / 8] >> (7 - k % 8) & 1);
            }
            v
        };
        *v = match (t.format, kind) {
            (SampleFormat::Float, _) => {
                let f = match bits {
                    16 => half_to_f32(raw as u16),
                    24 => float24_to_f32(raw as u32),
                    32 => f32::from_bits(raw as u32),
                    _ => f64::from_bits(raw) as f32,
                };
                if f.is_nan() { 0 } else { (f.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16 }
            }
            (_, Kind::Raw) => raw.min(65535) as u16,
            (format, kind) => {
                let max = (1u64 << bits) - 1;
                if format == SampleFormat::Unsigned && kind == Kind::Scaled {
                    ((raw * 65535 + max / 2) / max) as u16
                } else {
                    // Two's complement.
                    let half = 1u64 << (bits - 1);
                    let s = if raw >= half { raw as i64 - (1i64 << bits) } else { raw as i64 };
                    if kind == Kind::Centred {
                        (((s + half as i64) as u64 * 65535 + max / 2) / max) as u16
                    } else if half == 1 {
                        0
                    } else {
                        // Signed samples: negative values are shown as zero.
                        let top = half - 1;
                        ((s.max(0) as u64 * 65535 + top / 2) / top) as u16
                    }
                }
            }
        };
    }
}

/// IEEE 754 binary16.
fn half_to_f32(h: u16) -> f32 {
    let (sign, exp, frac) = (u32::from(h >> 15), u32::from(h >> 10 & 31), u32::from(h & 0x3ff));
    let v = match exp {
        0 => frac as f32 * (2.0f32).powi(-24),
        31 => {
            if frac == 0 {
                f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => f32::from_bits((exp + 112) << 23 | frac << 13),
    };
    if sign == 1 { -v } else { v }
}

/// Adobe's 24-bit float (Photoshop TIFF Technical Note 3): a sign, 7 bits
/// of exponent with a bias of 63, and 16 bits of fraction.
fn float24_to_f32(v: u32) -> f32 {
    let (sign, exp, frac) = (v >> 23 & 1, v >> 16 & 0x7f, v & 0xffff);
    let f = match exp {
        0 => frac as f32 * (2.0f32).powi(-62 - 16),
        0x7f => {
            if frac == 0 {
                f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => f32::from_bits((exp + 64) << 23 | frac << 7),
    };
    if sign == 1 { -f } else { f }
}

/// Subsampled YCbCr (TIFF 6.0 section 21): data units of h x v luma
/// samples followed by one Cb and one Cr; chroma is repeated over the unit.
fn unpack_ycbcr(bytes: &[u8], chunk: &Chunk, (h, v): (usize, usize), unit_rows: usize) -> Vec<u16> {
    let rows = (unit_rows * v).min(chunk.rows);
    let mut out = vec![0u16; chunk.width * rows * 3];
    let units_across = chunk.width.div_ceil(h);
    let unit_size = h * v + 2;
    for uy in 0..unit_rows {
        for ux in 0..units_across {
            let unit = &bytes[(uy * units_across + ux) * unit_size..][..unit_size];
            let (cb, cr) = (u16::from(unit[h * v]) * 257, u16::from(unit[h * v + 1]) * 257);
            for j in 0..v {
                for i in 0..h {
                    let (x, y) = (ux * h + i, uy * v + j);
                    if x < chunk.width && y < rows {
                        let o = (y * chunk.width + x) * 3;
                        out[o] = u16::from(unit[j * h + i]) * 257;
                        out[o + 1] = cb;
                        out[o + 2] = cr;
                    }
                }
            }
        }
    }
    out
}

/// Turns a pixel's 16-bit channels into RGBA.
struct Converter {
    colour: Colour,
    alpha: Option<bool>,
    /// Sample index of the alpha channel.
    alpha_sample: Option<usize>,
    /// RGB of each palette entry.
    palette: Vec<[u8; 3]>,
    /// YCbCr: the luma coefficients, and ReferenceBlackWhite scaled to 0..=65535.
    luma: [f32; 3],
    black_white: [f32; 6],
    /// CMYK: the ICC profile's transform, if there is one.
    cmyk_profile: Option<CmykTransform>,
}

impl Converter {
    fn new(t: &Tags) -> Result<Converter, ImageError> {
        let mut palette = Vec::new();
        if t.colour == Colour::Palette {
            if t.bits > 16 {
                return Err(ImageError::Unsupported("TIFF palette of more than 16 bits"));
            }
            let n = 1usize << t.bits;
            if t.colormap.len() < 3 * n {
                return Err(ImageError::Invalid("TIFF ColorMap missing or short"));
            }
            // Entries are 16-bit; some writers put 8-bit values there.
            let eight = t.colormap[..3 * n].iter().all(|&v| v < 256);
            let c = |v: u64| if eight { v as u8 } else { (v.min(65535) >> 8) as u8 };
            palette = (0..n).map(|i| [c(t.colormap[i]), c(t.colormap[n + i]), c(t.colormap[2 * n + i])]).collect();
        }
        let max = ((1u64 << t.bits.min(32)) - 1) as f64;
        let scale = |v: f64| (v / max * 65535.0) as f32;
        Ok(Converter {
            colour: t.colour,
            alpha: t.alpha.map(|a| a.1),
            alpha_sample: t.alpha.map(|a| a.0),
            palette,
            luma: t.luma.map(|v| v as f32),
            black_white: t.black_white.map(scale),
            cmyk_profile: if t.colour == Colour::Cmyk { t.icc.and_then(cmyk_icc_transform) } else { None },
        })
    }

    /// Which kept channel a sample goes to.
    fn channel_of(&self, sample: usize) -> Option<usize> {
        let n = self.colour.channels();
        if sample < n {
            Some(sample)
        } else if Some(sample) == self.alpha_sample {
            Some(n)
        } else {
            None
        }
    }

    fn planes_needed(&self) -> usize {
        self.colour.channels() + usize::from(self.alpha.is_some())
    }

    fn kind(&self, channel: usize) -> Kind {
        match (self.colour, channel) {
            (Colour::Palette, 0) => Kind::Raw,
            (Colour::Lab { signed: true }, 1 | 2) => Kind::Centred,
            _ => Kind::Scaled,
        }
    }

    fn pixel(&self, s: &[u16]) -> [u8; 4] {
        let n = self.colour.channels();
        let a = if self.alpha.is_some() { s[n] } else { 65535 };
        // Premultiplied colour is divided by alpha first.
        let un = |v: u16| -> u16 {
            if self.alpha != Some(true) || a == 65535 {
                v
            } else if a == 0 {
                0
            } else {
                ((u32::from(v) * 65535 + u32::from(a) / 2) / u32::from(a)).min(65535) as u16
            }
        };
        let rgb = match self.colour {
            Colour::WhiteIsZero => {
                let g = to8(un(65535 - s[0]));
                [g; 3]
            }
            Colour::BlackIsZero => [to8(un(s[0])); 3],
            Colour::Rgb => [to8(un(s[0])), to8(un(s[1])), to8(un(s[2]))],
            Colour::Palette => self.palette.get(usize::from(s[0])).copied().unwrap_or([0; 3]),
            Colour::Cmyk => cmyk_to_rgb(self.cmyk_profile.as_ref(), [un(s[0]), un(s[1]), un(s[2]), un(s[3])]),
            Colour::YCbCr => self.ycbcr([un(s[0]), un(s[1]), un(s[2])]),
            Colour::Lab { .. } => lab_to_rgb(s[0], s[1], s[2]),
        };
        [rgb[0], rgb[1], rgb[2], to8(a)]
    }

    /// TIFF 6.0 section 21: ReferenceBlackWhite gives the codes of black
    /// and white (and of zero and full chroma), the coefficients the matrix.
    fn ycbcr(&self, s: [u16; 3]) -> [u8; 3] {
        let bw = &self.black_white;
        let y = (f32::from(s[0]) - bw[0]) * 255.0 / (bw[1] - bw[0]);
        let cb = (f32::from(s[1]) - bw[2]) * 127.0 / (bw[3] - bw[2]);
        let cr = (f32::from(s[2]) - bw[4]) * 127.0 / (bw[5] - bw[4]);
        let [lr, lg, lb] = self.luma;
        let r = cr * (2.0 - 2.0 * lr) + y;
        let b = cb * (2.0 - 2.0 * lb) + y;
        let g = (y - lb * b - lr * r) / lg;
        [r, g, b].map(|v| if v.is_nan() { 0 } else { (v + 0.5).clamp(0.0, 255.0) as u8 })
    }
}

/// 16 bits to 8, rounded.
fn to8(v: u16) -> u8 {
    ((u32::from(v) * 255 + 32767) / 65535) as u8
}

/// CMYK ink amounts (0 = none, as TIFF and ICC store them), 16-bit, to
/// RGB: through the image's CMYK profile if it has one, else by the naive
/// formula `R = (1 - C)(1 - K)` and so on.
fn cmyk_to_rgb(profile: Option<&CmykTransform>, cmyk: [u16; 4]) -> [u8; 3] {
    if let Some(t) = profile {
        return t.apply_cmyk16(cmyk);
    }
    let [c, m, y, k] = cmyk.map(to8);
    let k = 255 - u32::from(k);
    [c, m, y].map(|v| (((255 - u32::from(v)) * k + 127) / 255) as u8)
}

/// CIE L*a*b* (D50, as TIFF and ICC use it) to sRGB. `l` is scaled to
/// 0..=65535 for 0..100, `a` and `b` are offset so that 32768 or so is zero.
fn lab_to_rgb(l: u16, a: u16, b: u16) -> [u8; 3] {
    let l = f64::from(l) / 65535.0 * 100.0;
    let a = f64::from(a) / 65535.0 * 255.0 - 128.0;
    let b = f64::from(b) / 65535.0 * 255.0 - 128.0;
    let fy = (l + 16.0) / 116.0;
    let (fx, fz) = (fy + a / 500.0, fy - b / 200.0);
    let inv = |t: f64| if t > 6.0 / 29.0 { t * t * t } else { 3.0 * (6.0f64 / 29.0).powi(2) * (t - 4.0 / 29.0) };
    let (x, y, z) = (0.9642 * inv(fx), inv(fy), 0.8249 * inv(fz));
    // XYZ (D50) to linear sRGB, with the Bradford adaptation to D65.
    let lin = [
        3.1338561 * x - 1.6168667 * y - 0.4906146 * z,
        -0.9787684 * x + 1.9161415 * y + 0.0334540 * z,
        0.0719453 * x - 0.2289914 * y + 1.4052427 * z,
    ];
    lin.map(|v| {
        let v = v.clamp(0.0, 1.0);
        let e = if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        (e * 255.0 + 0.5) as u8
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packbits_example_from_the_spec() {
        // TIFF 6.0 section 9's example.
        let packed = [0xfe, 0xaa, 0x02, 0x80, 0x00, 0x2a, 0xfd, 0xaa, 0x03, 0x80, 0x00, 0x2a, 0x22, 0xf7, 0xaa];
        let unpacked = [
            0xaa, 0xaa, 0xaa, 0x80, 0x00, 0x2a, 0xaa, 0xaa, 0xaa, 0xaa, 0x80, 0x00, 0x2a, 0x22, 0xaa, 0xaa, 0xaa, 0xaa,
            0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa,
        ];
        assert_eq!(packbits(&packed, 100), unpacked);
    }

    #[test]
    fn small_floats() {
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0x3800), 0.5);
        assert_eq!(half_to_f32(0xc000), -2.0);
        assert_eq!(half_to_f32(0x0001), 2.0f32.powi(-24));
        // 1.0: exponent 63, no fraction.
        assert_eq!(float24_to_f32(63 << 16), 1.0);
        assert_eq!(float24_to_f32(62 << 16 | 0x8000), 0.75);
    }
}
