//! HEIF (ISO/IEC 23008-12) and AVIF (AV1 Image File Format): the item
//! container around an AV1 (`av01`) or HEVC (`hvc1`) coded image.
//!
//! Boxes follow ISO/IEC 14496-12 (ISOBMFF). Understood:
//! - `ftyp`; `meta` with `hdlr` (`pict`), `pitm`, `iloc` (versions 0 to 2,
//!   construction methods 0 = file and 1 = `idat`), `iinf`/`infe` (versions
//!   2 and 3), `iref` (`auxl`, `dimg`, `prem`; `thmb` and `cdsc` items are
//!   never shown), `idat`, `iprp`/`ipco`/`ipma`.
//! - Properties: `ispe`, `pixi`, `av1C`, `hvcC`, `colr` (`nclx`, and
//!   `rICC`/`prof` ICC profiles), `irot`, `imir`, `clap`, `auxC` (alpha);
//!   `lsel`, `a1op`, `a1lx` and unknown non-essential properties are
//!   ignored. An item with an unknown essential property is not shown.
//! - Derived images: `grid` (tiles joined as planes), `iden`, `iovl`.
//! - Alpha planes (`auxl` items whose `auxC` is the MPEG-B or HEVC alpha
//!   URN), premultiplied when the colour item has a `prem` reference.
//! - Image sequences (`avis`) without a primary item: the first sample of
//!   the first `av01` track.
//!
//! Transformative properties (`clap`, `irot`, `imir`) are applied in the
//! order `ipma` lists them (23008-12 section 6.5.1). Exif orientation in a
//! HEIF file is not applied: MIAF says `irot`/`imir` are authoritative.

use crate::yuv::{self, ColourInfo, Planes};
use crate::{Image, ImageError, check_size, u16be, u32be};

const MAX_DEPTH: u32 = 4;
const MAX_ITEMS: usize = 65_536;
const ALPHA_URNS: [&[u8]; 2] = [b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha", b"urn:mpeg:hevc:2015:auxid:1"];

/// One box: its type and body (after the header).
struct Bx<'a> {
    kind: [u8; 4],
    body: &'a [u8],
}

/// The boxes in `data`, stopping at the first damaged one. A box whose size
/// runs past the end is cut short (a truncated file).
fn boxes(data: &[u8]) -> Vec<Bx<'_>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 8 <= data.len() && out.len() < MAX_ITEMS {
        let size = u32be(data, at).unwrap_or(0) as u64;
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap_or([0; 4]);
        let (hdr, size) = match size {
            0 => (8u64, (data.len() - at) as u64),
            1 => match data.get(at + 8..at + 16) {
                Some(b) => (16, u64::from_be_bytes(b.try_into().unwrap_or([0; 8]))),
                None => break,
            },
            s => (8, s),
        };
        if size < hdr {
            break;
        }
        let end = (at as u64).saturating_add(size).min(data.len() as u64) as usize;
        let start = at + hdr as usize;
        if start > end {
            break;
        }
        out.push(Bx { kind, body: &data[start..end] });
        at = end;
        if (end as u64) < (at as u64) {
            break;
        }
    }
    out
}

fn find<'a, 'l>(list: &'l [Bx<'a>], kind: &[u8; 4]) -> Option<&'l Bx<'a>> {
    list.iter().find(|b| &b.kind == kind)
}

/// A reader over big-endian fields; reads past the end give None.
struct Rd<'a> {
    d: &'a [u8],
    at: usize,
}

impl<'a> Rd<'a> {
    fn new(d: &'a [u8]) -> Self {
        Rd { d, at: 0 }
    }

    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.d.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        let v = u16be(self.d, self.at)?;
        self.at += 2;
        Some(v)
    }

    fn u32(&mut self) -> Option<u32> {
        let v = u32be(self.d, self.at)?;
        self.at += 4;
        Some(v)
    }

    /// An unsigned field of 0, 1, 2, 4 or 8 bytes.
    fn uint(&mut self, n: usize) -> Option<u64> {
        let b = self.bytes(n)?;
        if n > 8 {
            return None;
        }
        Some(b.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x)))
    }

    /// A full box's version and flags.
    fn full(&mut self) -> Option<(u8, u32)> {
        let v = self.u32()?;
        Some(((v >> 24) as u8, v & 0xFF_FFFF))
    }

    fn rest(&self) -> &'a [u8] {
        self.d.get(self.at..).unwrap_or(&[])
    }
}

#[derive(Clone, Debug)]
enum Prop<'a> {
    Ispe(u32, u32),
    Av1c(&'a [u8]),
    Hvcc(&'a [u8]),
    Nclx(u16, u16, u16, bool),
    Icc(&'a [u8]),
    /// Anticlockwise quarter turns.
    Irot(u8),
    /// 0: mirror about the vertical axis (left-right), 1: the horizontal axis.
    Imir(u8),
    /// Crop rectangle as rationals: width, height, horizontal and vertical
    /// offsets of the centre (n, d pairs).
    Clap([(i64, i64); 4]),
    AuxC(&'a [u8]),
    /// Understood or harmless properties with no effect here.
    Ignored,
    Unknown,
}

fn parse_prop<'a>(b: &Bx<'a>) -> Prop<'a> {
    let mut r = Rd::new(b.body);
    let p = match &b.kind {
        b"ispe" => (|| {
            r.full()?;
            Some(Prop::Ispe(r.u32()?, r.u32()?))
        })(),
        b"av1C" => Some(Prop::Av1c(b.body)),
        b"hvcC" => Some(Prop::Hvcc(b.body)),
        b"colr" => (|| match r.bytes(4)? {
            b"nclx" => {
                let (p, t, m) = (r.u16()?, r.u16()?, r.u16()?);
                Some(Prop::Nclx(p, t, m, r.u8()? & 0x80 != 0))
            }
            b"rICC" | b"prof" => Some(Prop::Icc(r.rest())),
            _ => Some(Prop::Ignored),
        })(),
        b"irot" => r.u8().map(|v| Prop::Irot(v & 3)),
        b"imir" => r.u8().map(|v| Prop::Imir(v & 1)),
        b"clap" => (|| {
            let mut v = [(0i64, 1i64); 4];
            for (i, x) in v.iter_mut().enumerate() {
                let n = r.u32()?;
                let d = r.u32()?;
                // Widths and heights are unsigned, offsets signed.
                let n = if i < 2 { i64::from(n) } else { i64::from(n as i32) };
                *x = (n, i64::from(d));
            }
            Some(Prop::Clap(v))
        })(),
        b"auxC" => (|| {
            r.full()?;
            let rest = r.rest();
            let end = rest.iter().position(|&c| c == 0).unwrap_or(rest.len());
            Some(Prop::AuxC(&rest[..end]))
        })(),
        b"pixi" | b"lsel" | b"a1op" | b"a1lx" | b"pasp" | b"clli" | b"mdcv" | b"cclv" | b"amve" | b"rloc" => {
            Some(Prop::Ignored)
        }
        _ => Some(Prop::Unknown),
    };
    p.unwrap_or(Prop::Unknown)
}

/// An `iloc` extent: (index, offset, length).
type Extent = (u64, u64, u64);

#[derive(Default, Clone)]
struct Item {
    id: u32,
    kind: [u8; 4],
    hidden: bool,
    /// (construction method, extents as (index, offset, length)), from
    /// `iloc`; the index is 0 when the box has none.
    loc: Option<(u8, Vec<Extent>)>,
    /// Property indices (0-based into `ipco`) and their essential flag.
    props: Vec<(usize, bool)>,
}

struct Heif<'a> {
    data: &'a [u8],
    idat: &'a [u8],
    items: Vec<Item>,
    props: Vec<Prop<'a>>,
    /// (type, from, to list)
    refs: Vec<([u8; 4], u32, Vec<u32>)>,
    primary: Option<u32>,
}

pub(crate) fn decode(data: &[u8]) -> Result<Image, ImageError> {
    let top = boxes(data);
    let Some(meta) = find(&top, b"meta") else {
        return decode_sequence(data, &top);
    };
    let heif = Heif::parse(data, meta.body)?;
    let Some(primary) = heif.primary.or_else(|| heif.items.iter().find(|i| !i.hidden).map(|i| i.id)) else {
        return decode_sequence(data, &top);
    };
    heif.image(primary, 0)
}

/// The configuration and data of the primary item, if it is a coded one
/// (for tests that compare decoded planes).
#[cfg(test)]
pub(crate) fn primary_coded_item(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let top = boxes(data);
    let heif = Heif::parse(data, find(&top, b"meta")?.body).ok()?;
    let item = heif.item(heif.primary?).ok()?;
    let config = heif.props(item).find_map(|(p, _)| match p {
        Prop::Av1c(c) | Prop::Hvcc(c) => Some(c.to_vec()),
        _ => None,
    })?;
    Some((config, heif.data(item).ok()?))
}

impl<'a> Heif<'a> {
    fn parse(data: &'a [u8], meta: &'a [u8]) -> Result<Heif<'a>, ImageError> {
        let mut r = Rd::new(meta);
        r.full().ok_or(ImageError::Truncated)?;
        let list = boxes(r.rest());
        if let Some(h) = find(&list, b"hdlr")
            && h.body.get(8..12).is_some_and(|t| t != b"pict")
        {
            return Err(ImageError::Unsupported("HEIF handler other than pict"));
        }
        let mut heif = Heif { data, idat: &[], items: Vec::new(), props: Vec::new(), refs: Vec::new(), primary: None };
        if let Some(b) = find(&list, b"idat") {
            heif.idat = b.body;
        }
        if let Some(b) = find(&list, b"pitm") {
            let mut r = Rd::new(b.body);
            if let Some((v, _)) = r.full() {
                heif.primary = if v == 0 { r.u16().map(u32::from) } else { r.u32() };
            }
        }
        if let Some(b) = find(&list, b"iinf") {
            let mut r = Rd::new(b.body);
            let (v, _) = r.full().ok_or(ImageError::Truncated)?;
            let _count = if v == 0 { r.u16().map(u32::from) } else { r.u32() };
            for infe in boxes(r.rest()).iter().filter(|b| &b.kind == b"infe") {
                let mut r = Rd::new(infe.body);
                let Some((v, flags)) = r.full() else { continue };
                if v < 2 {
                    continue;
                }
                let id = if v == 2 { r.u16().map(u32::from) } else { r.u32() };
                let (Some(id), Some(_prot), Some(kind)) = (id, r.u16(), r.bytes(4)) else { continue };
                if heif.items.len() >= MAX_ITEMS {
                    break;
                }
                heif.items.push(Item {
                    id,
                    kind: kind.try_into().unwrap_or([0; 4]),
                    hidden: flags & 1 != 0,
                    ..Item::default()
                });
            }
        }
        if let Some(b) = find(&list, b"iloc") {
            heif.parse_iloc(b.body);
        }
        if let Some(b) = find(&list, b"iref") {
            let mut r = Rd::new(b.body);
            if let Some((v, _)) = r.full() {
                for rb in boxes(r.rest()) {
                    let mut r = Rd::new(rb.body);
                    let id = |r: &mut Rd| if v == 0 { r.u16().map(u32::from) } else { r.u32() };
                    let Some(from) = id(&mut r) else { continue };
                    let Some(n) = r.u16() else { continue };
                    let to: Vec<u32> = (0..n).map_while(|_| id(&mut r)).collect();
                    heif.refs.push((rb.kind, from, to));
                }
            }
        }
        if let Some(b) = find(&list, b"iprp") {
            let inner = boxes(b.body);
            if let Some(ipco) = find(&inner, b"ipco") {
                heif.props = boxes(ipco.body).iter().map(parse_prop).collect();
            }
            for ipma in inner.iter().filter(|b| &b.kind == b"ipma") {
                heif.parse_ipma(ipma.body);
            }
        }
        Ok(heif)
    }

    fn parse_iloc(&mut self, body: &[u8]) -> Option<()> {
        let mut r = Rd::new(body);
        let (v, _) = r.full()?;
        let a = r.u8()?;
        let b = r.u8()?;
        let (off_size, len_size, base_size) = (usize::from(a >> 4), usize::from(a & 15), usize::from(b >> 4));
        let idx_size = if v == 1 || v == 2 { usize::from(b & 15) } else { 0 };
        let count = if v < 2 { u32::from(r.u16()?) } else { r.u32()? };
        for _ in 0..count {
            let id = if v < 2 { u32::from(r.u16()?) } else { r.u32()? };
            let method = if v == 1 || v == 2 { (r.u16()? & 15) as u8 } else { 0 };
            let _dref = r.u16()?;
            let base = r.uint(base_size)?;
            let n = r.u16()?;
            let mut ext = Vec::new();
            for _ in 0..n {
                let index = if idx_size > 0 { r.uint(idx_size)? } else { 0 };
                let off = r.uint(off_size)?;
                let len = r.uint(len_size)?;
                ext.push((index, base.saturating_add(off), len));
            }
            if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
                item.loc = Some((method, ext));
            } else if self.items.len() < MAX_ITEMS {
                // An item without an `infe`: keep its location anyway.
                self.items.push(Item { id, loc: Some((method, ext)), ..Item::default() });
            }
        }
        Some(())
    }

    fn parse_ipma(&mut self, body: &[u8]) -> Option<()> {
        let mut r = Rd::new(body);
        let (v, flags) = r.full()?;
        let count = r.u32()?;
        for _ in 0..count {
            let id = if v < 1 { u32::from(r.u16()?) } else { r.u32()? };
            let n = r.u8()?;
            let mut list = Vec::new();
            for _ in 0..n {
                let (essential, idx) = if flags & 1 != 0 {
                    let x = r.u16()?;
                    (x & 0x8000 != 0, usize::from(x & 0x7FFF))
                } else {
                    let x = r.u8()?;
                    (x & 0x80 != 0, usize::from(x & 0x7F))
                };
                if idx > 0 {
                    list.push((idx - 1, essential));
                }
            }
            if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
                item.props.extend(list);
            }
        }
        Some(())
    }

    fn item(&self, id: u32) -> Result<&Item, ImageError> {
        self.items.iter().find(|i| i.id == id).ok_or(ImageError::Invalid("HEIF item missing"))
    }

    fn props(&self, item: &Item) -> impl Iterator<Item = (&Prop<'a>, bool)> {
        item.props.iter().filter_map(|&(i, e)| self.props.get(i).map(|p| (p, e)))
    }

    /// The items `from` refers to with references of type `kind`, in order.
    fn refs_from(&self, kind: &[u8; 4], from: u32) -> Vec<u32> {
        self.refs.iter().filter(|r| &r.0 == kind && r.1 == from).flat_map(|r| r.2.iter().copied()).collect()
    }

    /// The items that refer to `to` with a reference of type `kind`.
    fn refs_to(&self, kind: &[u8; 4], to: u32) -> Vec<u32> {
        self.refs.iter().filter(|r| &r.0 == kind && r.2.contains(&to)).map(|r| r.1).collect()
    }

    /// The item's data: its extents joined.
    fn data(&self, item: &Item) -> Result<Vec<u8>, ImageError> {
        self.data_at(item, 0)
    }

    /// An item's data. Construction method 2 (ISO/IEC 14496-12 section
    /// 8.11.3, "item_offset") takes each extent from the data of an item
    /// this one refers to with an `iloc` reference: the extent's index
    /// (1-based; 1 when the box has no indices) picks the reference.
    fn data_at(&self, item: &Item, depth: u32) -> Result<Vec<u8>, ImageError> {
        if depth > MAX_DEPTH {
            return Err(ImageError::Invalid("HEIF item locations nest too deeply"));
        }
        let (method, ext) = item.loc.as_ref().ok_or(ImageError::Invalid("HEIF item without location"))?;
        // Items made of other items could repeat data without end.
        let limit = self.data.len().saturating_mul(2).saturating_add(1 << 16);
        let referenced = if *method == 2 { self.refs_from(b"iloc", item.id) } else { Vec::new() };
        let mut out = Vec::new();
        for &(index, off, len) in ext {
            let owned;
            let src: &[u8] = match method {
                0 => self.data,
                1 => self.idat,
                2 => {
                    let i = if index == 0 { 0 } else { usize::try_from(index - 1).unwrap_or(usize::MAX) };
                    let id = *referenced.get(i).ok_or(ImageError::Invalid("HEIF iloc reference missing"))?;
                    if id == item.id {
                        return Err(ImageError::Invalid("HEIF item made of itself"));
                    }
                    owned = self.data_at(self.item(id)?, depth + 1)?;
                    &owned
                }
                _ => return Err(ImageError::Unsupported("HEIF item construction method")),
            };
            let off = usize::try_from(off).map_err(|_| ImageError::Truncated)?;
            let start = off.min(src.len());
            // Length 0: to the end of the source.
            let end = if len == 0 { src.len() } else { usize::try_from((off as u64).saturating_add(len)).unwrap_or(usize::MAX).min(src.len()) };
            if start >= end {
                return Err(ImageError::Truncated);
            }
            if out.len() + (end - start) > limit {
                return Err(ImageError::Invalid("HEIF item too large"));
            }
            out.extend_from_slice(&src[start..end]);
        }
        if out.is_empty() {
            return Err(ImageError::Truncated);
        }
        Ok(out)
    }

    fn check_essential(&self, item: &Item) -> Result<(), ImageError> {
        if self.props(item).any(|(p, e)| e && matches!(p, Prop::Unknown)) {
            return Err(ImageError::Unsupported("HEIF essential property"));
        }
        Ok(())
    }

    /// The colour description of an item: `colr` nclx and ICC properties,
    /// else the bitstream's, else sRGB primaries with BT.601.
    fn colour(&self, item: &Item, planes: &Planes) -> ColourInfo<'a> {
        let mut c = match planes.colour {
            Some((p, t, m, f)) => ColourInfo { primaries: p.into(), transfer: t.into(), matrix: m.into(), full_range: f, icc: None },
            None => ColourInfo { primaries: 1, transfer: 13, matrix: 6, full_range: true, icc: None },
        };
        for (p, _) in self.props(item) {
            match *p {
                Prop::Nclx(p, t, m, f) => {
                    c.primaries = p;
                    c.transfer = t;
                    c.matrix = m;
                    c.full_range = f;
                }
                Prop::Icc(icc) => c.icc = Some(icc),
                _ => {}
            }
        }
        c
    }

    /// Decode a coded (`av01`, `hvc1`) or `grid` item to planes.
    fn planes(&self, id: u32, depth: u32) -> Result<(Planes, ColourInfo<'a>), ImageError> {
        if depth > MAX_DEPTH {
            return Err(ImageError::Invalid("HEIF references nest too deeply"));
        }
        let item = self.item(id)?;
        self.check_essential(item)?;
        if let Some((Prop::Ispe(w, h), _)) = self.props(item).find(|(p, _)| matches!(p, Prop::Ispe(..))) {
            check_size(*w, *h)?;
        }
        let planes = match &item.kind {
            b"av01" => {
                let config = self.props(item).find_map(|(p, _)| if let Prop::Av1c(c) = p { Some(*c) } else { None });
                crate::av1::decode_image(config.unwrap_or(&[]), &self.data(item)?)?
            }
            b"hvc1" => {
                let config = self.props(item).find_map(|(p, _)| if let Prop::Hvcc(c) = p { Some(*c) } else { None });
                let config = config.ok_or(ImageError::Invalid("HEVC item without hvcC"))?;
                crate::hevc::decode_image(config, &self.data(item)?)?
            }
            b"grid" => self.grid(item, depth)?,
            _ => return Err(ImageError::Unsupported("HEIF item type")),
        };
        if !planes.is_consistent() {
            return Err(ImageError::Invalid("decoder returned inconsistent planes"));
        }
        let colour = self.colour(item, &planes);
        // A grid's own colr wins; otherwise the tiles' (passed up in the
        // planes' colour field) already applies.
        Ok((planes, colour))
    }

    fn grid(&self, item: &Item, depth: u32) -> Result<Planes, ImageError> {
        let body = self.data(item)?;
        let mut r = Rd::new(&body);
        let _version = r.u8().ok_or(ImageError::Truncated)?;
        let flags = r.u8().ok_or(ImageError::Truncated)?;
        let rows = usize::from(r.u8().ok_or(ImageError::Truncated)?) + 1;
        let cols = usize::from(r.u8().ok_or(ImageError::Truncated)?) + 1;
        let (w, h) = if flags & 1 != 0 { (r.u32(), r.u32()) } else { (r.u16().map(u32::from), r.u16().map(u32::from)) };
        let (w, h) = (w.ok_or(ImageError::Truncated)?, h.ok_or(ImageError::Truncated)?);
        check_size(w, h)?;
        let tiles = self.refs_from(b"dimg", item.id);
        if tiles.len() < rows * cols {
            return Err(ImageError::Invalid("HEIF grid with too few tiles"));
        }
        let tiles = &tiles[..rows * cols];
        let decoded = self.decode_tiles(tiles, depth + 1);
        let mut out: Option<Planes> = None;
        let (mut tw, mut th) = (0usize, 0usize);
        for (n, result) in decoded.into_iter().enumerate() {
            let (p, colour) = match result {
                Ok(p) => p,
                // A broken tile leaves a hole rather than losing the image.
                Err(_) if out.is_some() => continue,
                Err(e) => return Err(e),
            };
            let o = out.get_or_insert_with(|| {
                tw = p.width as usize;
                th = p.height as usize;
                let mut o = Planes {
                    width: w,
                    height: h,
                    bit_depth: p.bit_depth,
                    chroma: p.chroma,
                    y: Vec::new(),
                    u: Vec::new(),
                    v: Vec::new(),
                    colour: Some((
                        colour.primaries as u8,
                        colour.transfer as u8,
                        colour.matrix as u8,
                        colour.full_range,
                    )),
                };
                let (cw, ch) = o.chroma_size();
                let mid = 1u16 << (p.bit_depth.clamp(1, 16) - 1);
                o.y = vec![0; w as usize * h as usize];
                o.u = vec![mid; cw * ch];
                o.v = vec![mid; cw * ch];
                o
            });
            if p.chroma != o.chroma || p.bit_depth != o.bit_depth || p.width as usize != tw || p.height as usize != th {
                return Err(ImageError::Invalid("HEIF grid tiles differ"));
            }
            if (tw as u64) * (cols as u64) < u64::from(w) || (th as u64) * (rows as u64) < u64::from(h) {
                return Err(ImageError::Invalid("HEIF grid tiles too small"));
            }
            let (x0, y0) = ((n % cols) * tw, (n / cols) * th);
            blit(&p.y, tw, th, &mut o.y, w as usize, h as usize, x0, y0);
            let (sx, sy) = o.chroma.shifts();
            if o.chroma != yuv::Chroma::Mono && x0 % (1 << sx) == 0 && y0 % (1 << sy) == 0 {
                let (ocw, och) = o.chroma_size();
                let (tcw, tch) = p.chroma_size();
                blit(&p.u, tcw, tch, &mut o.u, ocw, och, x0 >> sx, y0 >> sy);
                blit(&p.v, tcw, tch, &mut o.v, ocw, och, x0 >> sx, y0 >> sy);
            }
        }
        out.ok_or(ImageError::Invalid("HEIF grid without tiles"))
    }

    /// Decode the tiles of a grid, on several threads when there are
    /// several tiles; results in tile order.
    #[allow(clippy::type_complexity)]
    fn decode_tiles(&self, tiles: &[u32], depth: u32) -> Vec<Result<(Planes, ColourInfo<'a>), ImageError>> {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8).min(tiles.len());
        if threads <= 1 {
            return tiles.iter().map(|&t| self.planes(t, depth)).collect();
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let mut results: Vec<Option<Result<(Planes, ColourInfo<'a>), ImageError>>> = (0..tiles.len()).map(|_| None).collect();
        let done: Vec<Vec<(usize, Result<(Planes, ColourInfo<'a>), ImageError>)>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        let mut mine = Vec::new();
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&tile) = tiles.get(i) else { break };
                            mine.push((i, self.planes(tile, depth)));
                        }
                        mine
                    })
                })
                .collect();
            // A panicking worker (a decoder bug) costs its tiles only.
            workers.into_iter().map(|w| w.join().unwrap_or_default()).collect()
        });
        for (i, r) in done.into_iter().flatten() {
            results[i] = Some(r);
        }
        results.into_iter().map(|r| r.unwrap_or(Err(ImageError::Invalid("HEIF tile not decoded")))).collect()
    }

    /// Decode an item to RGBA, with its alpha and transformations.
    fn image(&self, id: u32, depth: u32) -> Result<Image, ImageError> {
        if depth > MAX_DEPTH {
            return Err(ImageError::Invalid("HEIF references nest too deeply"));
        }
        let item = self.item(id)?;
        self.check_essential(item)?;
        let mut img = match &item.kind {
            b"iden" => {
                let src = *self.refs_from(b"dimg", id).first().ok_or(ImageError::Invalid("iden without input"))?;
                self.image(src, depth + 1)?
            }
            b"iovl" => self.overlay(item, depth)?,
            _ => {
                let (planes, colour) = self.planes(id, depth)?;
                let mut img = yuv::to_rgba(&planes, &colour)?;
                self.add_alpha(id, &mut img, depth);
                img
            }
        };
        for (p, _) in self.props(item) {
            img = match *p {
                Prop::Clap(c) => clap(img, c),
                Prop::Irot(n) => rotate(img, n),
                Prop::Imir(axis) => mirror(img, axis),
                _ => img,
            };
        }
        Ok(img)
    }

    fn add_alpha(&self, id: u32, img: &mut Image, depth: u32) {
        for aux in self.refs_to(b"auxl", id) {
            let Ok(item) = self.item(aux) else { continue };
            let is_alpha = self.props(item).any(|(p, _)| matches!(p, Prop::AuxC(urn) if ALPHA_URNS.contains(urn)));
            if !is_alpha {
                continue;
            }
            let Ok((planes, colour)) = self.planes(aux, depth + 1) else { continue };
            let prem = self.refs_from(b"prem", id).contains(&aux);
            yuv::apply_alpha(img, &planes, colour.full_range, prem);
            return;
        }
    }

    fn overlay(&self, item: &Item, depth: u32) -> Result<Image, ImageError> {
        let body = self.data(item)?;
        let mut r = Rd::new(&body);
        let _version = r.u8().ok_or(ImageError::Truncated)?;
        let flags = r.u8().ok_or(ImageError::Truncated)?;
        let fill: Vec<u8> = (0..4).map(|_| r.u16().map(|v| (v >> 8) as u8)).collect::<Option<_>>().ok_or(ImageError::Truncated)?;
        let wide = flags & 1 != 0;
        let field = |r: &mut Rd| if wide { r.u32() } else { r.u16().map(u32::from) };
        let w = field(&mut r).ok_or(ImageError::Truncated)?;
        let h = field(&mut r).ok_or(ImageError::Truncated)?;
        let pixels = check_size(w, h)?;
        let mut canvas = Image { width: w, height: h, rgba: fill.iter().copied().cycle().take(pixels * 4).collect() };
        for src in self.refs_from(b"dimg", item.id) {
            let x = field(&mut r).ok_or(ImageError::Truncated)?;
            let y = field(&mut r).ok_or(ImageError::Truncated)?;
            let (x, y) = if wide { (i64::from(x as i32), i64::from(y as i32)) } else { (i64::from(x as u16 as i16), i64::from(y as u16 as i16)) };
            let Ok(layer) = self.image(src, depth + 1) else { continue };
            over(&mut canvas, &layer, x, y);
        }
        Ok(canvas)
    }
}

#[allow(clippy::too_many_arguments)]
fn blit(src: &[u16], sw: usize, sh: usize, dst: &mut [u16], dw: usize, dh: usize, x0: usize, y0: usize) {
    if x0 >= dw || y0 >= dh {
        return;
    }
    let cw = sw.min(dw - x0);
    for y in 0..sh.min(dh - y0) {
        dst[(y0 + y) * dw + x0..(y0 + y) * dw + x0 + cw].copy_from_slice(&src[y * sw..y * sw + cw]);
    }
}

/// Source-over composition of `layer` onto `canvas` at (x, y).
fn over(canvas: &mut Image, layer: &Image, x: i64, y: i64) {
    let (cw, ch) = (i64::from(canvas.width), i64::from(canvas.height));
    for ly in 0..i64::from(layer.height) {
        let cy = y + ly;
        if cy < 0 || cy >= ch {
            continue;
        }
        for lx in 0..i64::from(layer.width) {
            let cx = x + lx;
            if cx < 0 || cx >= cw {
                continue;
            }
            let s = &layer.rgba[((ly * i64::from(layer.width) + lx) * 4) as usize..][..4];
            let d = &mut canvas.rgba[((cy * cw + cx) * 4) as usize..][..4];
            let sa = u32::from(s[3]);
            if sa == 255 {
                d.copy_from_slice(s);
                continue;
            }
            let da = u32::from(d[3]);
            let oa = sa * 255 + da * (255 - sa);
            if oa == 0 {
                d.copy_from_slice(&[0; 4]);
                continue;
            }
            for c in 0..3 {
                let v = u32::from(s[c]) * sa * 255 + u32::from(d[c]) * da * (255 - sa);
                d[c] = ((v + oa / 2) / oa) as u8;
            }
            d[3] = ((oa + 127) / 255) as u8;
        }
    }
}

/// Crop to the clean aperture (ISO/IEC 14496-12 section 12.1.4): a
/// rectangle of the given size centred at the offset from the image centre.
fn clap(img: Image, c: [(i64, i64); 4]) -> Image {
    let (w, h) = (i64::from(img.width), i64::from(img.height));
    if c.iter().any(|&(_, d)| d <= 0) {
        return img;
    }
    // Left edge: (w - 1)/2 + hoff - (cw - 1)/2, worked in rationals.
    let [(cwn, cwd), (chn, chd), (hon, hod), (von, vod)] = c;
    let edge = |size: i64, cn: i64, cd: i64, on: i64, od: i64| -> (i64, i64) {
        let (size, cn, cd, on, od) = (i128::from(size), i128::from(cn), i128::from(cd), i128::from(on), i128::from(od));
        // 2 * left = (size - 1) + 2 * off - (cn / cd - 1), times cd * od.
        let num = (size - 1) * cd * od + 2 * on * cd - (cn - cd) * od;
        let left = num.div_euclid(2 * cd * od);
        let len = cn / cd;
        (left.clamp(-1, i128::from(i64::MAX)) as i64, len.clamp(0, i128::from(i64::MAX)) as i64)
    };
    let ((x0, cw), (y0, ch)) = (edge(w, cwn, cwd, hon, hod), edge(h, chn, chd, von, vod));
    if x0 < 0 || y0 < 0 || cw <= 0 || ch <= 0 || x0.saturating_add(cw) > w || y0.saturating_add(ch) > h {
        return img;
    }
    let (x0, y0, cw, ch) = (x0 as usize, y0 as usize, cw as usize, ch as usize);
    let mut rgba = Vec::with_capacity(cw * ch * 4);
    for y in y0..y0 + ch {
        let row = (y * w as usize + x0) * 4;
        rgba.extend_from_slice(&img.rgba[row..row + cw * 4]);
    }
    Image { width: cw as u32, height: ch as u32, rgba }
}

/// Rotate anticlockwise by `n` quarter turns.
fn rotate(img: Image, n: u8) -> Image {
    let (w, h) = (img.width as usize, img.height as usize);
    match n & 3 {
        0 => img,
        2 => {
            let mut rgba = img.rgba;
            let px = rgba.as_chunks_mut::<4>().0;
            px.reverse();
            Image { width: img.width, height: img.height, rgba }
        }
        q => {
            let mut rgba = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    // Anticlockwise: (x, y) goes to (y, w-1-x); clockwise to (h-1-y, x).
                    let (nx, ny) = if q == 1 { (y, w - 1 - x) } else { (h - 1 - y, x) };
                    let d = (ny * h + nx) * 4;
                    let s = (y * w + x) * 4;
                    rgba[d..d + 4].copy_from_slice(&img.rgba[s..s + 4]);
                }
            }
            Image { width: img.height, height: img.width, rgba }
        }
    }
}

fn mirror(mut img: Image, axis: u8) -> Image {
    let (w, h) = (img.width as usize, img.height as usize);
    if axis == 0 {
        for row in img.rgba.chunks_exact_mut(w * 4) {
            row.as_chunks_mut::<4>().0.reverse();
        }
    } else {
        for y in 0..h / 2 {
            let (a, b) = img.rgba.split_at_mut((h - 1 - y) * w * 4);
            a[y * w * 4..(y + 1) * w * 4].swap_with_slice(&mut b[..w * 4]);
        }
    }
    img
}

/// An image sequence (`avis`) without a usable primary item: the first
/// sample of the first `av01` track.
fn decode_sequence(data: &[u8], top: &[Bx]) -> Result<Image, ImageError> {
    let moov = find(top, b"moov").ok_or(ImageError::Invalid("HEIF without meta or moov"))?;
    for trak in boxes(moov.body).iter().filter(|b| &b.kind == b"trak") {
        let Some(stbl) = path(trak.body, &[b"mdia", b"minf", b"stbl"]) else { continue };
        let stbl = boxes(stbl);
        let Some(stsd) = find(&stbl, b"stsd") else { continue };
        // stsd: full box, entry count, then sample entries.
        let entries = boxes(stsd.body.get(8..).unwrap_or(&[]));
        let Some(entry) = entries.first().filter(|e| &e.kind == b"av01") else { continue };
        // A visual sample entry has 78 bytes of fields before its boxes.
        let av1c = boxes(entry.body.get(78..).unwrap_or(&[])).into_iter().find(|b| &b.kind == b"av1C").map(|b| b.body);
        let first_chunk = if let Some(b) = find(&stbl, b"stco") {
            u32be(b.body, 8).map(u64::from)
        } else if let Some(b) = find(&stbl, b"co64") {
            b.body.get(8..16).map(|s| u64::from_be_bytes(s.try_into().unwrap_or([0; 8])))
        } else {
            None
        };
        let size = find(&stbl, b"stsz").and_then(|b| {
            let fixed = u32be(b.body, 4)?;
            if fixed != 0 { Some(fixed) } else { u32be(b.body, 12) }
        });
        let (Some(off), Some(size)) = (first_chunk, size) else { continue };
        let off = usize::try_from(off).map_err(|_| ImageError::Truncated)?;
        let end = off.saturating_add(size as usize).min(data.len());
        if off >= end {
            return Err(ImageError::Truncated);
        }
        let planes = crate::av1::decode_image(av1c.unwrap_or(&[]), &data[off..end])?;
        let colour = match planes.colour {
            Some((p, t, m, f)) => ColourInfo { primaries: p.into(), transfer: t.into(), matrix: m.into(), full_range: f, icc: None },
            None => ColourInfo { primaries: 1, transfer: 13, matrix: 6, full_range: true, icc: None },
        };
        return yuv::to_rgba(&planes, &colour);
    }
    Err(ImageError::Unsupported("HEIF sequence without an AV1 track"))
}

fn path<'a>(data: &'a [u8], names: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let mut cur = data;
    for n in names {
        cur = boxes(cur).into_iter().find(|b| &b.kind == *n)?.body;
    }
    Some(cur)
}

#[cfg(test)]
mod tests;
