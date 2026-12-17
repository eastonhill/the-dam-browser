//! Cheap font identification: family and style names, weight and coverage,
//! read without parsing the rest of the font. Used to index the fonts
//! installed on a system.

use crate::{rd_u16, rd_u32};

/// What a font file says about one of its faces.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceInfo {
    /// Index within a collection (`.ttc`), 0 otherwise.
    pub index: u32,
    /// The typographic family ("Source Code Pro"), which groups all weights.
    pub family: String,
    /// The legacy four-style family ("Source Code Pro Black") when it differs.
    pub legacy_family: Option<String>,
    /// Style name, e.g. "Bold Italic".
    pub subfamily: String,
    /// OS/2 weight class: 400 is regular, 700 bold.
    pub weight: u16,
    /// OS/2 width class: 5 is normal, lower is condensed.
    pub stretch: u16,
    pub italic: bool,
    pub monospace: bool,
    /// Whether it has outlines this crate can draw (`glyf`, `CFF ` or `CFF2`).
    pub has_outlines: bool,
    /// File offset and length of the `cmap` table, for [`cmap_coverage`].
    pub cmap: (u64, u32),
}

/// List the faces of a font file through a positioned reader, touching only
/// the table directory and the `name`, `OS/2`, `head` and `post` tables.
/// `read_at(offset, len)` must return exactly `len` bytes or `None`.
pub fn scan_faces(read_at: &mut dyn FnMut(u64, usize) -> Option<Vec<u8>>) -> Vec<FaceInfo> {
    let mut faces = Vec::new();
    let Some(start) = read_at(0, 12) else { return faces };
    let mut offsets = vec![0u64];
    if &start[..4] == b"ttcf" {
        let count = (rd_u32(&start, 8).unwrap_or(0) as usize).min(256);
        let Some(table) = read_at(12, 4 * count) else { return faces };
        offsets = (0..count).filter_map(|i| rd_u32(&table, 4 * i)).map(u64::from).collect();
    }
    for (index, &offset) in offsets.iter().enumerate() {
        if let Some(face) = scan_face(read_at, offset, index as u32) {
            faces.push(face);
        }
    }
    faces
}

fn scan_face(read_at: &mut dyn FnMut(u64, usize) -> Option<Vec<u8>>, offset: u64, index: u32) -> Option<FaceInfo> {
    let header = read_at(offset, 12)?;
    let version = rd_u32(&header, 0)?;
    if version != 0x0001_0000 && &header[..4] != b"true" && &header[..4] != b"OTTO" {
        return None;
    }
    let count = (rd_u16(&header, 4)? as usize).min(512);
    let dir = read_at(offset + 12, 16 * count)?;
    let find = |tag: &[u8; 4]| -> Option<(u64, usize)> {
        (0..count).map(|i| &dir[16 * i..16 * i + 16]).find(|rec| &rec[..4] == tag).and_then(|rec| {
            Some((rd_u32(rec, 8)? as u64, rd_u32(rec, 12)? as usize))
        })
    };
    // Tables larger than this are not worth reading just to learn a name.
    let mut table = |tag: &[u8; 4], max: usize| -> Option<Vec<u8>> {
        let (off, len) = find(tag)?;
        read_at(off, len.min(max))
    };

    let names = Names::parse(&table(b"name", 1 << 20)?);
    let family = names.typographic_family.clone().or_else(|| names.family.clone())?;
    let legacy_family = names.family.filter(|f| *f != family);
    let subfamily = names.typographic_subfamily.or(names.subfamily).unwrap_or_default();

    let style = Style::parse(table(b"OS/2", 128).as_deref(), table(b"head", 54).as_deref(), table(b"post", 32).as_deref());
    let cmap = find(b"cmap")?;
    Some(FaceInfo {
        index,
        family,
        legacy_family,
        subfamily,
        weight: style.weight,
        stretch: style.stretch,
        italic: style.italic,
        monospace: style.monospace,
        has_outlines: find(b"glyf").is_some() || find(b"CFF ").is_some() || find(b"CFF2").is_some(),
        cmap: (cmap.0, cmap.1.min(u32::MAX as usize) as u32),
    })
}

/// Weight, slant and pitch from `OS/2`, `head` and `post` (any may be missing).
pub(crate) struct Style {
    pub weight: u16,
    pub stretch: u16,
    pub italic: bool,
    pub monospace: bool,
}

impl Style {
    pub(crate) fn parse(os2: Option<&[u8]>, head: Option<&[u8]>, post: Option<&[u8]>) -> Style {
        let mac_style = head.and_then(|h| rd_u16(h, 44)).unwrap_or(0);
        let mut style = Style {
            weight: if mac_style & 1 != 0 { 700 } else { 400 },
            stretch: 5,
            italic: mac_style & 2 != 0,
            monospace: post.and_then(|p| rd_u32(p, 12)).is_some_and(|fixed| fixed != 0),
        };
        if let Some(os2) = os2 {
            if let Some(w) = rd_u16(os2, 4) {
                // Some old fonts store 1..=9 instead of 100..=900.
                style.weight = if (1..=9).contains(&w) { w * 100 } else { w.clamp(1, 1000) };
            }
            if let Some(s) = rd_u16(os2, 6) {
                style.stretch = s.clamp(1, 9);
            }
            if let Some(selection) = rd_u16(os2, 62) {
                style.italic |= selection & 0x0201 != 0; // italic or oblique
            }
        }
        style
    }
}

/// The interesting strings of a `name` table.
#[derive(Default)]
pub(crate) struct Names {
    pub family: Option<String>,
    pub subfamily: Option<String>,
    pub typographic_family: Option<String>,
    pub typographic_subfamily: Option<String>,
}

impl Names {
    pub(crate) fn parse(t: &[u8]) -> Names {
        let mut names = Names::default();
        let _ = names.read(t);
        names
    }

    fn read(&mut self, t: &[u8]) -> Option<()> {
        let count = rd_u16(t, 2)? as usize;
        let strings = rd_u16(t, 4)? as usize;
        // Best score seen for each of the four names.
        let mut best = [0u8; 4];
        for i in 0..count {
            let rec = 6 + 12 * i;
            let platform = rd_u16(t, rec)?;
            let encoding = rd_u16(t, rec + 2)?;
            let language = rd_u16(t, rec + 4)?;
            let slot = match rd_u16(t, rec + 6)? {
                1 => 0,
                2 => 1,
                16 => 2,
                17 => 3,
                _ => continue,
            };
            // Prefer Windows English, then any Unicode string, then Mac Roman.
            let score = match (platform, encoding) {
                (3, 1 | 10) if language == 0x409 => 4,
                (3, 1 | 10) => 2,
                (0, _) => 3,
                (1, 0) if language == 0 => 1,
                _ => continue,
            };
            if score <= best[slot] {
                continue;
            }
            let len = rd_u16(t, rec + 8)? as usize;
            let off = strings + rd_u16(t, rec + 10)? as usize;
            let Some(bytes) = t.get(off..off + len) else { continue };
            let text: String = if platform == 1 {
                bytes.iter().map(|&b| if b < 0x80 { b as char } else { '?' }).collect()
            } else {
                let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&units)
            };
            let text = text.trim().to_string();
            if text.is_empty() {
                continue;
            }
            best[slot] = score;
            *[&mut self.family, &mut self.subfamily, &mut self.typographic_family, &mut self.typographic_subfamily]
                [slot] = Some(text);
        }
        Some(())
    }
}

/// The code point ranges (inclusive) a `cmap` table maps, sorted and merged.
/// Slightly optimistic: a few code points inside a range may still map to
/// the missing glyph.
pub fn cmap_coverage(cmap: &[u8]) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    let Some(kind) = crate::pick_cmap(cmap, 0) else { return ranges };
    let _ = coverage_ranges(cmap, kind, &mut ranges);
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn coverage_ranges(d: &[u8], kind: crate::CmapKind, out: &mut Vec<(u32, u32)>) -> Option<()> {
    use crate::CmapKind::*;
    match kind {
        Format4(t) => {
            let segments = rd_u16(d, t + 6)? as usize / 2;
            let ends = t + 14;
            let starts = ends + 2 * segments + 2;
            for i in 0..segments {
                let (start, end) = (rd_u16(d, starts + 2 * i)? as u32, rd_u16(d, ends + 2 * i)? as u32);
                if start <= end && start != 0xFFFF {
                    out.push((start, end.min(0xFFFE)));
                }
            }
        }
        Format12(t) | Format13(t) => {
            let groups = (rd_u32(d, t + 12)? as usize).min(d.len() / 12);
            for i in 0..groups {
                let g = t + 16 + 12 * i;
                let (start, end) = (rd_u32(d, g)?, rd_u32(d, g + 4)?);
                if start <= end {
                    out.push((start, end));
                }
            }
        }
        Format6(t) => {
            let (first, count) = (rd_u16(d, t + 6)? as u32, rd_u16(d, t + 8)? as u32);
            if count > 0 {
                out.push((first, first + count - 1));
            }
        }
    }
    Some(())
}
