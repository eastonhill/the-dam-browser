//! One frame (ISO/IEC 18181-1 annex C/G): its sections (LF global, LF
//! groups, HF global, pass groups) and the reconstruction of its pixels.

use super::Result;
use super::bits::BitReader;
use super::features::{Noise, Patches, Splines};
use super::header::{
    FLAG_NOISE, FLAG_PATCHES, FLAG_SPLINES, FLAG_USE_LF_FRAME, FrameHeader, FrameType, ImageHeader, Toc,
};
use super::modular::{self, Channel, Extent, Tree};
use super::vardct::{self, VarDct};
use crate::ImageError;

/// Planes of float samples: 3 colour planes then one per extra channel.
#[derive(Clone, Debug)]
pub(crate) struct Planes {
    pub w: usize,
    pub h: usize,
    pub planes: Vec<Vec<f32>>,
}

impl Planes {
    pub(crate) fn new(w: usize, h: usize, n: usize) -> Planes {
        Planes { w, h, planes: vec![vec![0.0; w * h]; n] }
    }
}

/// LF dequantisation weights and other things the LF global section sets.
pub(crate) struct LfGlobal {
    pub lf_dequant: [f32; 3],
    pub patches: Option<Patches>,
    pub splines: Option<Splines>,
    pub noise: Option<Noise>,
    pub vardct: Option<vardct::Global>,
    pub tree: Option<Tree>,
}

/// Where a frame's sections are.
pub(crate) struct Sections<'a> {
    data: &'a [u8],
    toc: Toc,
}

impl<'a> Sections<'a> {
    pub(crate) fn new(data: &'a [u8], toc: Toc) -> Sections<'a> {
        Sections { data, toc }
    }

    /// The bytes of a section, if they are all there.
    fn get(&self, i: usize) -> Option<&'a [u8]> {
        let (off, len) = *self.toc.sections.get(i)?;
        self.data.get(off..off.checked_add(len)?)
    }

    /// The available prefix of a section (for truncated single-section frames).
    fn get_prefix(&self, i: usize) -> Option<&'a [u8]> {
        let (off, len) = *self.toc.sections.get(i)?;
        if off >= self.data.len() {
            return None;
        }
        let end = off.saturating_add(len).min(self.data.len());
        Some(&self.data[off..end])
    }

    /// Total bytes the frame takes.
    pub(crate) fn len(&self) -> usize {
        self.toc.sections.iter().map(|&(o, l)| o.saturating_add(l)).max().unwrap_or(0)
    }
}

/// Decoded reference material other frames may use.
pub(crate) struct Refs {
    /// Saved frames (image-sized planes).
    pub frames: [Option<Planes>; 4],
    /// LF frames, by level - 1 (XYB planes before colour transform).
    pub lf: [Option<Planes>; 4],
}

/// A decoded frame: its pixels after the colour transform, and (if it is
/// to be saved that way) before it.
pub(crate) struct Decoded {
    pub planes: Planes,
    pub before_ct: Option<Planes>,
    /// Some sections were missing: only part of the frame is there.
    pub partial: bool,
}

/// Run `f` on each section, in turn from one reader (single-section frames)
/// or from its own reader. Returns false when a section is missing.
fn with_section<T>(
    secs: &Sections,
    shared: &mut Option<BitReader>,
    i: usize,
    f: impl FnOnce(&mut BitReader) -> Result<T>,
) -> Result<Option<T>> {
    if let Some(br) = shared.as_mut() {
        if br.overrun() {
            return Ok(None);
        }
        return match f(br) {
            Ok(v) => Ok(Some(v)),
            Err(ImageError::Truncated) => Ok(None),
            Err(e) => Err(e),
        };
    }
    let Some(bytes) = secs.get(i) else { return Ok(None) };
    let mut br = BitReader::new(bytes);
    match f(&mut br) {
        Ok(v) => Ok(Some(v)),
        Err(ImageError::Truncated) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The modular channels of a frame, and how far the global stream got.
struct ModularState {
    img: modular::Image,
    /// Channels decoded by the global stream.
    global_end: usize,
}

/// A group's HF coefficients and its reader, positioned after them.
type GroupResult<'a> = Result<(vardct::GroupCoeffs, BitReader<'a>)>;

fn ceil_log2(x: u32) -> i32 {
    if x <= 1 { 0 } else { (32 - (x - 1).leading_zeros()) as i32 }
}

pub(crate) fn decode_frame(img: &ImageHeader, f: &FrameHeader, secs: &Sections, refs: &Refs) -> Result<Decoded> {
    let mut clock = std::time::Instant::now();
    let (w, h) = f.coded_size();
    let (w, h) = (w as usize, h as usize);
    let (gx, gy) = f.groups();
    let (lx, ly) = f.lf_groups();
    let num_groups = (gx * gy) as usize;
    let num_lf = (lx * ly) as usize;
    let gdim = f.group_dim as usize;
    let mut shared = if secs.toc.single {
        Some(BitReader::new(secs.get_prefix(0).unwrap_or(&[])))
    } else {
        None
    };
    let mut partial = false;
    let max_nodes = (1usize << 22).min(1024 + w * h * (img.extra.len() + 3) / 16);

    // LF global.
    let nb_colour = if f.modular { img.colour_channels() } else { 0 };
    let mut channels = Vec::new();
    for _ in 0..nb_colour {
        channels.push(Channel::new(w, h, 0, 0));
    }
    for (i, _) in img.extra.iter().enumerate() {
        let ups = f.ec_upsampling[i];
        let shift = ceil_log2(ups) - ceil_log2(f.upsampling);
        channels.push(Channel::new(f.width.div_ceil(ups) as usize, f.height.div_ceil(ups) as usize, shift, shift));
    }
    let mut ms = ModularState { img: modular::Image::new(channels, img.bit_depth.bits), global_end: 0 };
    let lf_global = with_section(secs, &mut shared, 0, |br| {
        let mut g = read_lf_global(br, img, f, max_nodes)?;
        ms.global_end = modular::read_stream(br, &mut ms.img, 0, g.tree.as_ref(), Extent::UpToGroupSize(gdim), max_nodes)?;
        if let Some(v) = g.vardct.as_mut() {
            v.lf_dequant = g.lf_dequant;
        }
        Ok(g)
    })?;
    let Some(lf_global) = lf_global else { return Err(ImageError::Truncated) };
    let mut vd = if f.modular {
        None
    } else {
        let lf_frame = if f.flags & FLAG_USE_LF_FRAME != 0 {
            Some(refs.lf[0].as_ref().ok_or(ImageError::Invalid("JPEG XL: missing LF frame"))?)
        } else {
            None
        };
        Some(VarDct::new(img, f, lf_global.vardct.as_ref().ok_or(ImageError::Invalid("JPEG XL: VarDCT"))?, lf_frame)?)
    };

    // LF groups.
    for lg in 0..num_lf {
        let ok = with_section(secs, &mut shared, 1 + lg, |br| {
            if let Some(vd) = vd.as_mut() {
                vd.read_lf_group(br, lg, lf_global.tree.as_ref(), max_nodes)?;
            }
            let (lgx, lgy) = (lg % lx as usize, lg / lx as usize);
            decode_modular_group(br, &mut ms, gdim * 8, lgx, lgy, (3, i32::MAX), 1 + num_lf as u32 + lg as u32, lf_global.tree.as_ref(), max_nodes)?;
            if let Some(vd) = vd.as_mut() {
                vd.read_hf_metadata(br, lg, lf_global.tree.as_ref(), max_nodes)?;
            }
            Ok(())
        })?;
        if ok.is_none() {
            partial = true;
            if let Some(vd) = vd.as_mut() {
                vd.lf_group_missing(lg);
            }
        }
    }
    if let Some(vd) = vd.as_mut() {
        vd.finish_lf();
    }

    // HF global.
    let hf_ok = with_section(secs, &mut shared, 1 + num_lf, |br| {
        if let Some(vd) = vd.as_mut() {
            vd.read_hf_global(br, img, f, lf_global.tree.as_ref(), max_nodes)?;
        }
        Ok(())
    })?;
    if hf_ok.is_none() {
        partial = true;
    }

    super::lap("lf and hf global", &mut clock);
    // Pass groups.
    let passes = f.passes.num_passes as usize;
    if hf_ok.is_some() {
        for p in 0..passes {
            let bracket = f.passes.shift_bracket(p as u32);
            // With a section per group, the HF coefficients of the groups are
            // decoded in parallel; the readers then go on with the modular
            // data of each group in order.
            let mut pre: Vec<Option<GroupResult>> = Vec::new();
            if shared.is_none()
                && let Some(vd) = vd.as_ref()
            {
                let slots: Vec<std::sync::Mutex<Option<GroupResult>>> =
                    (0..num_groups).map(|_| std::sync::Mutex::new(None)).collect();
                super::parallel((0..num_groups).collect(), |g| {
                    let Some(bytes) = secs.get(2 + num_lf + p * num_groups + g) else { return };
                    let mut br = BitReader::new(bytes);
                    let r = vd.decode_pass_group(&mut br, p, g).map(|c| (c, br));
                    if let Ok(mut slot) = slots[g].lock() {
                        *slot = Some(r);
                    }
                });
                pre = slots.into_iter().map(|m| m.into_inner().ok().flatten()).collect();
            }
            for g in 0..num_groups {
                let idx = 2 + num_lf + p * num_groups + g;
                let stream = 1 + 3 * num_lf as u32 + 17 + (p * num_groups + g) as u32;
                if let Some(slot) = pre.get_mut(g) {
                    let ok = match slot.take() {
                        Some(Ok((coeffs, mut br))) => {
                            if let Some(vd) = vd.as_mut() {
                                vd.add_pass_group(p, &coeffs);
                            }
                            let (ggx, ggy) = (g % gx as usize, g / gx as usize);
                            match decode_modular_group(&mut br, &mut ms, gdim, ggx, ggy, bracket, stream, lf_global.tree.as_ref(), max_nodes) {
                                Ok(()) => true,
                                Err(ImageError::Truncated) => false,
                                Err(e) => return Err(e),
                            }
                        }
                        Some(Err(ImageError::Truncated)) | None => false,
                        Some(Err(e)) => return Err(e),
                    };
                    if !ok {
                        partial = true;
                    }
                    continue;
                }
                let ok = with_section(secs, &mut shared, idx, |br| {
                    if let Some(vd) = vd.as_mut() {
                        vd.read_pass_group(br, p, g)?;
                    }
                    let (ggx, ggy) = (g % gx as usize, g / gx as usize);
                    decode_modular_group(br, &mut ms, gdim, ggx, ggy, bracket, stream, lf_global.tree.as_ref(), max_nodes)?;
                    Ok(())
                })?;
                if ok.is_none() {
                    partial = true;
                }
            }
        }
    }

    super::lap("pass groups", &mut clock);
    // On truncated modular frames, ensure missing group channels are zero-allocated.
    if partial {
        for ch in &mut ms.img.channels {
            if ch.data.is_empty() && ch.w > 0 && ch.h > 0 {
                ch.alloc()?;
            }
        }
    }
    // Reconstruct.
    ms.img.undo_transforms()?;
    super::lap("  undo transforms", &mut clock);
    let mut planes = Planes::new(w, h, 3 + img.extra.len());
    if let Some(vd) = vd.as_mut() {
        vd.reconstruct(&mut planes)?;
    } else {
        modular_to_planes(img, f, &ms.img, &lf_global, &mut planes)?;
    }
    // Extra channels.
    let first_ec = nb_colour;
    for (i, ec) in img.extra.iter().enumerate() {
        let Some(ch) = ms.img.channels.get(first_ec + i) else { continue };
        let plane = int_to_float(&ch.data, ec.bit_depth);
        let ups = (f.ec_upsampling[i] / f.upsampling).max(1);
        planes.planes[3 + i] = if ups > 1 {
            super::filters::upsample(&plane, ch.w, ch.h, ups, img, w, h)
        } else {
            let mut p = vec![0.0; w * h];
            for y in 0..h.min(ch.h) {
                p[y * w..y * w + w.min(ch.w)].copy_from_slice(&plane[y * ch.w..y * ch.w + w.min(ch.w)]);
            }
            p
        };
    }
    super::lap("reconstruct", &mut clock);
    super::render::finish(img, f, &lf_global, vd.as_ref(), planes, refs, partial)
}

#[allow(clippy::too_many_arguments)]
fn decode_modular_group(
    br: &mut BitReader,
    ms: &mut ModularState,
    dim: usize,
    gx: usize,
    gy: usize,
    (min_shift, max_shift): (i32, i32),
    stream: u32,
    tree: Option<&Tree>,
    max_nodes: usize,
) -> Result<()> {
    let mut subs = Vec::new();
    let mut idx = Vec::new();
    for (i, ch) in ms.img.channels.iter().enumerate().skip(ms.global_end) {
        if ch.hshift < 0 || ch.vshift < 0 || ch.w == 0 || ch.h == 0 {
            continue;
        }
        let shift = ch.hshift.min(ch.vshift);
        if shift < min_shift || shift > max_shift {
            continue;
        }
        let (gw, gh) = (dim >> ch.hshift.min(30), dim >> ch.vshift.min(30));
        let (gw, gh) = (gw.max(1), gh.max(1));
        let (x0, y0) = (gx * gw, gy * gh);
        if x0 >= ch.w || y0 >= ch.h {
            continue;
        }
        subs.push(Channel::new(gw.min(ch.w - x0), gh.min(ch.h - y0), ch.hshift, ch.vshift));
        idx.push((i, x0, y0));
    }
    if subs.is_empty() {
        return Ok(());
    }
    let mut sub = modular::Image::new(subs, ms.img.bit_depth);
    modular::read_stream(br, &mut sub, stream, tree, Extent::All, max_nodes)?;
    sub.undo_transforms()?;
    for (s, &(i, x0, y0)) in sub.channels.iter().zip(&idx) {
        let ch = &mut ms.img.channels[i];
        ch.alloc()?;
        if s.data.len() != s.w * s.h || x0 + s.w > ch.w || y0 + s.h > ch.h {
            return Err(ImageError::Invalid("JPEG XL: group channel changed size"));
        }
        for y in 0..s.h {
            let dst = (y0 + y) * ch.w + x0;
            ch.data[dst..dst + s.w].copy_from_slice(&s.data[y * s.w..(y + 1) * s.w]);
        }
    }
    Ok(())
}

fn read_lf_global(br: &mut BitReader, img: &ImageHeader, f: &FrameHeader, max_nodes: usize) -> Result<LfGlobal> {
    let patches = if f.flags & FLAG_PATCHES != 0 { Some(Patches::read(br, img)?) } else { None };
    let splines = if f.flags & FLAG_SPLINES != 0 { Some(Splines::read(br, f)?) } else { None };
    let noise = if f.flags & FLAG_NOISE != 0 { Some(Noise::read(br)) } else { None };
    let mut lf_dequant = [1.0 / 4096.0, 1.0 / 512.0, 1.0 / 256.0];
    if !br.bit() {
        for v in lf_dequant.iter_mut() {
            *v = br.f16()? / 128.0;
            if *v < 1e-8 {
                return Err(ImageError::Invalid("JPEG XL: bad LF dequantisation"));
            }
        }
    }
    let vardct = if f.modular { None } else { Some(vardct::Global::read(br, f)?) };
    let tree = if br.bit() { Some(Tree::read(br, max_nodes)?) } else { None };
    br.check()?;
    Ok(LfGlobal { lf_dequant, patches, splines, noise, vardct, tree })
}

/// Integer samples to float: [0, 1] for integers, the value itself for
/// floating-point samples.
pub(crate) fn int_to_float(data: &[i32], bd: super::header::BitDepth) -> Vec<f32> {
    if !bd.float {
        let scale = 1.0 / ((1u64 << bd.bits) - 1) as f32;
        return data.iter().map(|&v| v as f32 * scale).collect();
    }
    let mant_bits = bd.bits - bd.exp_bits - 1;
    let bias = (1i32 << (bd.exp_bits - 1)) - 1;
    data.iter()
        .map(|&v| {
            let v = v as u32;
            if bd.bits == 32 && bd.exp_bits == 8 {
                return f32::from_bits(v);
            }
            let sign = if (v >> (bd.bits - 1)) & 1 == 1 { -1.0 } else { 1.0 };
            let exp = ((v >> mant_bits) & ((1 << bd.exp_bits) - 1)) as i32;
            let mant = (v & ((1u32 << mant_bits) - 1)) as f32 / (1u64 << mant_bits) as f32;
            let mag = if exp == 0 {
                mant * (2.0f32).powi(1 - bias)
            } else if exp == (1 << bd.exp_bits) - 1 {
                f32::INFINITY
            } else {
                (1.0 + mant) * (2.0f32).powi(exp - bias)
            };
            sign * mag
        })
        .collect()
}

fn modular_to_planes(img: &ImageHeader, f: &FrameHeader, m: &modular::Image, g: &LfGlobal, planes: &mut Planes) -> Result<()> {
    let (w, h) = (planes.w, planes.h);
    let get = |c: usize| -> Result<&Channel> {
        let ch = m.channels.get(c).ok_or(ImageError::Invalid("JPEG XL: colour channel missing"))?;
        if ch.w != w || ch.h != h || ch.data.len() != w * h {
            return Err(ImageError::Invalid("JPEG XL: colour channel has the wrong size"));
        }
        Ok(ch)
    };
    if img.xyb {
        let (y, x, b) = (get(0)?, get(1)?, get(2)?);
        let s = g.lf_dequant;
        for i in 0..w * h {
            planes.planes[0][i] = x.data[i] as f32 * s[0];
            planes.planes[1][i] = y.data[i] as f32 * s[1];
            planes.planes[2][i] = (b.data[i] as f32 + y.data[i] as f32) * s[2];
        }
    } else if img.colour_channels() == 1 {
        let v = int_to_float(&get(0)?.data, img.bit_depth);
        planes.planes[0] = v.clone();
        planes.planes[1] = v.clone();
        planes.planes[2] = v;
    } else {
        for c in 0..3 {
            planes.planes[c] = int_to_float(&get(c)?.data, img.bit_depth);
        }
        if f.ycbcr {
            // Cb, Y, Cr to R, G, B.
            for i in 0..w * h {
                let (cb, y, cr) = (planes.planes[0][i] - 0.5, planes.planes[1][i], planes.planes[2][i] - 0.5);
                planes.planes[0][i] = y + 1.402 * cr;
                planes.planes[1][i] = y - 0.344136 * cb - 0.714136 * cr;
                planes.planes[2][i] = y + 1.772 * cb;
            }
        }
    }
    let _ = FrameType::Regular;
    Ok(())
}
