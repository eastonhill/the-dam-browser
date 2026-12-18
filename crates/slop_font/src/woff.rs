//! Web font containers: WOFF 1.0 (zlib-compressed tables) and WOFF2
//! (Brotli, with the `glyf`/`loca` and `hmtx` transforms). Both are
//! unpacked into a plain sfnt that the rest of the crate parses.

use crate::FontError::{self, *};
use crate::{rd_u16, rd_u32};

/// Unpacked fonts larger than this are refused.
const MAX_FONT_SIZE: usize = 64 * 1024 * 1024;

/// If `data` is a WOFF or WOFF2 file, the sfnt it contains.
pub(crate) fn decode(data: &[u8]) -> Result<Option<Vec<u8>>, FontError> {
    match data.get(..4) {
        Some(b"wOFF") => woff1(data).map(Some),
        Some(b"wOF2") => woff2(data).map(Some),
        _ => Ok(None),
    }
}

/// Assemble an sfnt from its tables.
fn build_sfnt(flavor: u32, mut tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    tables.sort_by_key(|t| t.0);
    let count = u16::try_from(tables.len()).unwrap_or(u16::MAX);
    let entry_selector = 15u16.saturating_sub(count.max(1).leading_zeros() as u16);
    let search_range = 16u16.wrapping_shl(u32::from(entry_selector));
    let mut out = Vec::with_capacity(12 + tables.iter().map(|t| 16 + t.1.len() + 3).sum::<usize>());
    out.extend_from_slice(&flavor.to_be_bytes());
    for v in [count, search_range, entry_selector, count.wrapping_mul(16).wrapping_sub(search_range)] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    let mut offset = 12 + 16 * tables.len();
    for (tag, table) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&[0; 4]); // checksum, which nothing here verifies
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(table.len() as u32).to_be_bytes());
        offset += table.len().next_multiple_of(4);
    }
    for (_, table) in &tables {
        out.extend_from_slice(table);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

fn woff1(d: &[u8]) -> Result<Vec<u8>, FontError> {
    let flavor = rd_u32(d, 4).ok_or(Truncated)?;
    let count = rd_u16(d, 12).ok_or(Truncated)? as usize;
    if count > 4095 {
        return Err(Malformed("too many WOFF tables"));
    }
    let mut tables = Vec::with_capacity(count);
    let mut total = 0usize;
    for i in 0..count {
        let rec = 44 + 20 * i;
        let tag: [u8; 4] = d.get(rec..rec + 4).ok_or(Truncated)?.try_into().unwrap_or_default();
        let offset = rd_u32(d, rec + 4).ok_or(Truncated)? as usize;
        let compressed_len = rd_u32(d, rec + 8).ok_or(Truncated)? as usize;
        let len = rd_u32(d, rec + 12).ok_or(Truncated)? as usize;
        total = total.saturating_add(len);
        if total > MAX_FONT_SIZE {
            return Err(Unsupported("web font is too large"));
        }
        // A table stored as it is has compLength == origLength; a longer
        // one would be copied without counting against the size limit
        // (and every entry may point at the whole file).
        if compressed_len > len {
            return Err(Malformed("WOFF table is stored longer than it is"));
        }
        let stored = offset.checked_add(compressed_len).and_then(|end| d.get(offset..end)).ok_or(Truncated)?;
        let table = if compressed_len < len {
            let table = slop_deflate::zlib_decompress_lossy(stored, len);
            if table.len() != len {
                return Err(Malformed("WOFF table does not decompress to its stated size"));
            }
            table
        } else {
            stored.to_vec()
        };
        tables.push((tag, table));
    }
    Ok(build_sfnt(flavor, tables))
}

const KNOWN_TAGS: [&[u8; 4]; 63] = [
    b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm", b"glyf", b"loca",
    b"prep", b"CFF ", b"VORG", b"EBDT", b"EBLC", b"gasp", b"hdmx", b"kern", b"LTSH", b"PCLT", b"VDMX", b"vhea",
    b"vmtx", b"BASE", b"GDEF", b"GPOS", b"GSUB", b"EBSC", b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL",
    b"SVG ", b"sbix", b"acnt", b"avar", b"bdat", b"bloc", b"bsln", b"cvar", b"fdsc", b"feat", b"fmtx", b"fvar",
    b"gvar", b"hsty", b"just", b"lcar", b"mort", b"morx", b"opbd", b"prop", b"trak", b"Zapf", b"Silf", b"Glat",
    b"Gloc", b"Feat", b"Sill",
];

/// A forward-only reader over one of the WOFF2 byte streams.
struct Stream<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Stream<'a> {
    fn new(d: &'a [u8]) -> Self {
        Stream { d, pos: 0 }
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], FontError> {
        let end = self.pos.checked_add(n).ok_or(Truncated)?;
        let b = self.d.get(self.pos..end).ok_or(Truncated)?;
        self.pos = end;
        Ok(b)
    }

    fn u8(&mut self) -> Result<u8, FontError> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, FontError> {
        let b = self.bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn i16(&mut self) -> Result<i16, FontError> {
        Ok(self.u16()? as i16)
    }

    fn u32(&mut self) -> Result<u32, FontError> {
        let b = self.bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// The variable-length `255UInt16`.
    fn u16_255(&mut self) -> Result<u16, FontError> {
        Ok(match self.u8()? {
            253 => self.u16()?,
            255 => self.u8()? as u16 + 253,
            254 => self.u8()? as u16 + 506,
            code => code as u16,
        })
    }

    /// The variable-length `UIntBase128`.
    fn base128(&mut self) -> Result<u32, FontError> {
        let mut value = 0u32;
        for i in 0..5 {
            let b = self.u8()?;
            if (i == 0 && b == 0x80) || value & 0xFE00_0000 != 0 {
                return Err(Malformed("bad UIntBase128"));
            }
            value = (value << 7) | (b & 0x7f) as u32;
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(Malformed("bad UIntBase128"))
    }
}

fn woff2(d: &[u8]) -> Result<Vec<u8>, FontError> {
    let flavor = rd_u32(d, 4).ok_or(Truncated)?;
    if flavor == u32::from_be_bytes(*b"ttcf") {
        return Err(Unsupported("WOFF2 font collections"));
    }
    let count = rd_u16(d, 12).ok_or(Truncated)? as usize;
    if count > 4095 {
        return Err(Malformed("too many WOFF tables"));
    }
    let compressed_size = rd_u32(d, 20).ok_or(Truncated)? as usize;

    struct Entry {
        tag: [u8; 4],
        transformed: bool,
        /// Length in the decompressed stream.
        len: usize,
    }
    let mut dir = Stream { d, pos: 48 };
    let mut entries = Vec::with_capacity(count);
    let mut total = 0usize;
    for _ in 0..count {
        let flags = dir.u8()?;
        let tag: [u8; 4] = match flags & 0x3f {
            63 => dir.bytes(4)?.try_into().unwrap_or_default(),
            known => *KNOWN_TAGS[known as usize],
        };
        let version = flags >> 6;
        let orig_len = dir.base128()? as usize;
        // glyf and loca are transformed unless marked 3; other tables only when marked.
        let transformed = if &tag == b"glyf" || &tag == b"loca" { version != 3 } else { version != 0 };
        let len = if transformed { dir.base128()? as usize } else { orig_len };
        total = total.saturating_add(len);
        entries.push(Entry { tag, transformed, len });
    }
    if total > MAX_FONT_SIZE {
        return Err(Unsupported("web font is too large"));
    }
    let compressed = dir.pos.checked_add(compressed_size).and_then(|end| d.get(dir.pos..end)).ok_or(Truncated)?;
    let stream = slop_brotli::decompress_limited(compressed, total).map_err(|e| match e {
        slop_brotli::BrotliError::Truncated => Truncated,
        _ => Malformed("WOFF2 data does not decompress"),
    })?;

    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(count);
    let mut transformed_glyf = None;
    let mut transformed_hmtx = None;
    let mut pos = 0usize;
    for entry in &entries {
        let data = stream.get(pos..pos + entry.len).ok_or(Truncated)?;
        pos += entry.len;
        match (&entry.tag, entry.transformed) {
            (_, false) => tables.push((entry.tag, data.to_vec())),
            (b"glyf", true) => transformed_glyf = Some(data),
            (b"loca", true) => {} // rebuilt along with glyf
            (b"hmtx", true) => transformed_hmtx = Some(data),
            _ => return Err(Unsupported("unknown WOFF2 table transform")),
        }
    }

    let mut x_mins = Vec::new();
    if let Some(data) = transformed_glyf {
        let (glyf, loca) = rebuild_glyf(data, &mut x_mins)?;
        tables.push((*b"glyf", glyf));
        tables.push((*b"loca", loca));
        // We always write 32-bit loca offsets.
        if let Some(head) = tables.iter_mut().find(|t| &t.0 == b"head") {
            if let Some(format) = head.1.get_mut(50..52) {
                format.copy_from_slice(&[0, 1]);
            }
        }
    }
    if let Some(data) = transformed_hmtx {
        let table = |tag: &[u8; 4]| tables.iter().find(|t| &t.0 == tag).map(|t| &t.1[..]);
        let num_glyphs = table(b"maxp").and_then(|t| rd_u16(t, 4)).ok_or(MissingTable("maxp"))? as usize;
        let num_hmetrics = table(b"hhea").and_then(|t| rd_u16(t, 34)).ok_or(MissingTable("hhea"))? as usize;
        let hmtx = rebuild_hmtx(data, num_glyphs, num_hmetrics, &x_mins)?;
        tables.push((*b"hmtx", hmtx));
    }
    Ok(build_sfnt(flavor, tables))
}

/// Undo the WOFF2 `glyf` transform. Returns the `glyf` table and a long
/// `loca`, and stores every glyph's xMin (needed by the `hmtx` transform).
fn rebuild_glyf(d: &[u8], x_mins: &mut Vec<i16>) -> Result<(Vec<u8>, Vec<u8>), FontError> {
    let mut header = Stream::new(d);
    let _version = header.u16()?;
    let _options = header.u16()?;
    let num_glyphs = header.u16()? as usize;
    let _index_format = header.u16()?;
    let mut sizes = [0usize; 7];
    for size in &mut sizes {
        *size = header.u32()? as usize;
    }
    let mut start = header.pos;
    let mut next_stream = |size: usize| -> Result<Stream, FontError> {
        let end = start.checked_add(size).ok_or(Truncated)?;
        let s = Stream::new(d.get(start..end).ok_or(Truncated)?);
        start = end;
        Ok(s)
    };
    let mut contours = next_stream(sizes[0])?;
    let mut points = next_stream(sizes[1])?;
    let mut flags = next_stream(sizes[2])?;
    let mut glyphs = next_stream(sizes[3])?;
    let mut composites = next_stream(sizes[4])?;
    let mut bboxes = next_stream(sizes[5])?;
    let mut instructions = next_stream(sizes[6])?;
    let bbox_bitmap = bboxes.bytes(num_glyphs.div_ceil(32) * 4)?;

    let mut glyf: Vec<u8> = Vec::with_capacity(d.len() * 2);
    let mut loca: Vec<u8> = Vec::with_capacity(4 * (num_glyphs + 1));
    x_mins.clear();
    for glyph in 0..num_glyphs {
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        if glyf.len() > MAX_FONT_SIZE {
            return Err(Unsupported("web font is too large"));
        }
        let has_bbox = bbox_bitmap[glyph / 8] & (0x80 >> (glyph % 8)) != 0;
        let contour_count = contours.i16()?;
        if contour_count == 0 {
            x_mins.push(0);
            continue;
        }
        let glyph_start = glyf.len();
        glyf.extend_from_slice(&contour_count.to_be_bytes());
        glyf.extend_from_slice(&[0; 8]); // bounding box, filled in below
        let mut bbox = [0i16; 4];

        if contour_count < 0 {
            // Composite: the component records are stored as they are.
            let mut has_instructions = false;
            loop {
                let flag = composites.u16()?;
                let mut size = 2 + if flag & 0x0001 != 0 { 4 } else { 2 };
                if flag & 0x0008 != 0 {
                    size += 2;
                } else if flag & 0x0040 != 0 {
                    size += 4;
                } else if flag & 0x0080 != 0 {
                    size += 8;
                }
                glyf.extend_from_slice(&flag.to_be_bytes());
                glyf.extend_from_slice(composites.bytes(size)?);
                has_instructions |= flag & 0x0100 != 0;
                if flag & 0x0020 == 0 {
                    break;
                }
            }
            if has_instructions {
                let len = glyphs.u16_255()?;
                glyf.extend_from_slice(&len.to_be_bytes());
                glyf.extend_from_slice(instructions.bytes(len as usize)?);
            }
            if !has_bbox {
                return Err(Malformed("composite glyph without a bounding box"));
            }
        } else {
            let mut total_points = 0usize;
            for _ in 0..contour_count {
                total_points += points.u16_255()? as usize;
                if total_points > 0xFFFF {
                    return Err(Malformed("too many points in a glyph"));
                }
                glyf.extend_from_slice(&((total_points as u16).wrapping_sub(1)).to_be_bytes());
            }
            let point_flags = flags.bytes(total_points)?;
            let (mut x, mut y) = (0i32, 0i32);
            let mut coords = Vec::with_capacity(total_points);
            let (mut min, mut max) = ((i32::MAX, i32::MAX), (i32::MIN, i32::MIN));
            for &flag in point_flags {
                let (dx, dy) = read_triplet(flag, &mut glyphs)?;
                x += dx;
                y += dy;
                min = (min.0.min(x), min.1.min(y));
                max = (max.0.max(x), max.1.max(y));
                coords.push((dx, dy));
            }
            if total_points > 0 {
                bbox = [min.0 as i16, min.1 as i16, max.0 as i16, max.1 as i16];
            }
            let instruction_len = glyphs.u16_255()?;
            glyf.extend_from_slice(&instruction_len.to_be_bytes());
            glyf.extend_from_slice(instructions.bytes(instruction_len as usize)?);
            // Plain encoding: one flag per point, all deltas as 16-bit words.
            glyf.extend(point_flags.iter().map(|&f| u8::from(f & 0x80 == 0)));
            for &(dx, _) in &coords {
                glyf.extend_from_slice(&(dx as i16).to_be_bytes());
            }
            for &(_, dy) in &coords {
                glyf.extend_from_slice(&(dy as i16).to_be_bytes());
            }
        }
        if has_bbox {
            for v in &mut bbox {
                *v = bboxes.i16()?;
            }
        }
        for (i, v) in bbox.iter().enumerate() {
            glyf[glyph_start + 2 + 2 * i..glyph_start + 4 + 2 * i].copy_from_slice(&v.to_be_bytes());
        }
        x_mins.push(bbox[0]);
        glyf.resize(glyf.len().next_multiple_of(4), 0);
    }
    loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
    Ok((glyf, loca))
}

/// Decode one point's coordinate deltas from the glyph stream.
fn read_triplet(flag: u8, s: &mut Stream) -> Result<(i32, i32), FontError> {
    let sign = |bit: u8, v: i32| if bit & 1 != 0 { v } else { -v };
    let b = (flag & 0x7f) as i32;
    Ok(if b < 10 {
        (0, sign(flag, ((b & 14) << 7) + s.u8()? as i32))
    } else if b < 20 {
        (sign(flag, (((b - 10) & 14) << 7) + s.u8()? as i32), 0)
    } else if b < 84 {
        let b0 = b - 20;
        let b1 = s.u8()? as i32;
        (sign(flag, 1 + (b0 & 0x30) + (b1 >> 4)), sign(flag >> 1, 1 + ((b0 & 0x0c) << 2) + (b1 & 0x0f)))
    } else if b < 120 {
        let b0 = b - 84;
        let d = s.bytes(2)?;
        (sign(flag, 1 + ((b0 / 12) << 8) + d[0] as i32), sign(flag >> 1, 1 + (((b0 % 12) >> 2) << 8) + d[1] as i32))
    } else if b < 124 {
        let d = s.bytes(3)?;
        (
            sign(flag, ((d[0] as i32) << 4) + (d[1] as i32 >> 4)),
            sign(flag >> 1, ((d[1] as i32 & 0x0f) << 8) + d[2] as i32),
        )
    } else {
        let d = s.bytes(4)?;
        (sign(flag, ((d[0] as i32) << 8) + d[1] as i32), sign(flag >> 1, ((d[2] as i32) << 8) + d[3] as i32))
    })
}

/// Undo the WOFF2 `hmtx` transform, which drops side bearings equal to xMin.
fn rebuild_hmtx(d: &[u8], num_glyphs: usize, num_hmetrics: usize, x_mins: &[i16]) -> Result<Vec<u8>, FontError> {
    if num_hmetrics > num_glyphs || num_hmetrics == 0 {
        return Err(Malformed("bad metrics count"));
    }
    let mut s = Stream::new(d);
    let flags = s.u8()?;
    let advances = s.bytes(2 * num_hmetrics)?;
    let x_min = |glyph: usize| x_mins.get(glyph).copied().unwrap_or(0);
    let mut out = Vec::with_capacity(4 * num_hmetrics + 2 * (num_glyphs - num_hmetrics));
    for glyph in 0..num_glyphs {
        let explicit = if glyph < num_hmetrics { flags & 1 == 0 } else { flags & 2 == 0 };
        let bearing = if explicit { s.i16()? } else { x_min(glyph) };
        if glyph < num_hmetrics {
            out.extend_from_slice(&advances[2 * glyph..2 * glyph + 2]);
        }
        out.extend_from_slice(&bearing.to_be_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WOFF 1.0 file whose tables (tag, compLength, origLength) all
    /// point at the same `data`, right after the directory.
    fn woff(tables: &[(&[u8; 4], u32, u32)], data: &[u8]) -> Vec<u8> {
        let mut d = b"wOFF\0\x01\0\0".to_vec();
        d.extend([0; 4]);
        d.extend((tables.len() as u16).to_be_bytes());
        d.resize(44, 0);
        let offset = 44 + 20 * tables.len() as u32;
        for &(tag, comp_len, orig_len) in tables {
            d.extend(tag);
            for v in [offset, comp_len, orig_len, 0] {
                d.extend(v.to_be_bytes());
            }
        }
        d.extend(data);
        d
    }

    #[test]
    fn woff1_stored_tables_must_match_their_length() {
        let data = [1, 2, 3, 4, 5, 6, 7, 8];
        let sfnt = woff1(&woff(&[(b"test", 8, 8)], &data)).unwrap();
        assert_eq!(rd_u16(&sfnt, 4), Some(1));
        assert_eq!(&sfnt[28..36], &data);
        // Empty tables that each claim to store the whole file are refused,
        // not copied once per directory entry.
        let entries = vec![(b"test", 8, 0); 1000];
        assert!(matches!(woff1(&woff(&entries, &data)), Err(Malformed(_))));
    }

    #[test]
    fn woff_rejects_excessive_table_count_without_overflow() {
        // count = 4096 would overflow u16 searchRange/rangeShift in build_sfnt.
        let mut hdr = b"wOFF\0\x01\0\0".to_vec();
        hdr.extend([0; 4]);
        hdr.extend(4096u16.to_be_bytes());
        hdr.resize(44, 0);
        assert!(matches!(woff1(&hdr), Err(Malformed(_))));
        hdr[..4].copy_from_slice(b"wOF2");
        hdr.resize(48, 0);
        assert!(matches!(woff2(&hdr), Err(Malformed(_))));
    }
}
