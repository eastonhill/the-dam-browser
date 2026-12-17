//! The rest of a frame's pipeline once its samples are decoded: restoration
//! filters, upsampling, image features, colour transform; then blending
//! onto the canvas, and the conversion of the canvas to 8-bit sRGB.

use super::Result;
use super::frame::{Decoded, LfGlobal, Planes, Refs};
use super::header::{BlendMode, Blending, ColourSpace, EcType, FrameHeader, FrameType, ImageHeader, TransferFunction};
use super::vardct::VarDct;
use crate::{Image, ImageError};

pub(crate) fn finish(
    img: &ImageHeader,
    f: &FrameHeader,
    g: &LfGlobal,
    vd: Option<&VarDct>,
    mut planes: Planes,
    refs: &Refs,
    partial: bool,
) -> Result<Decoded> {
    let mut clock = std::time::Instant::now();
    let r = &f.restoration;
    if r.gab {
        super::filters::gaborish(&mut planes, &r.gab_weights);
        super::lap("gaborish", &mut clock);
    }
    if r.epf_iters > 0 {
        super::filters::epf(&mut planes, r, vd);
        super::lap("edge-preserving filter", &mut clock);
    }
    if f.upsampling > 1 {
        let (fw, fh) = (f.width as usize, f.height as usize);
        for p in planes.planes.iter_mut() {
            *p = super::filters::upsample(p, planes.w, planes.h, f.upsampling, img, fw, fh);
        }
        planes.w = fw;
        planes.h = fh;
    }
    if let Some(p) = &g.patches {
        p.apply(&mut planes, refs, img)?;
    }
    if let Some(s) = &g.splines {
        let corr = g.vardct.as_ref().map_or((0.0, 1.0), |v| (v.base_correlation_x, v.base_correlation_b));
        s.draw(&mut planes, corr);
    }
    if let Some(n) = &g.noise {
        let corr = g.vardct.as_ref().map_or((0.0, 1.0), |v| (v.base_correlation_x, v.base_correlation_b));
        n.apply(&mut planes, f, corr);
    }
    let before_ct = (f.save_before_ct || f.frame_type == FrameType::Lf).then(|| planes.clone());
    if f.frame_type != FrameType::Lf {
        if img.xyb {
            xyb_to_linear(&mut planes, img);
            super::lap("xyb to linear", &mut clock);
        } else if f.ycbcr && !f.modular {
            for i in 0..planes.w * planes.h {
                let (cb, y, cr) = (planes.planes[0][i], planes.planes[1][i] + 128.0 / 255.0, planes.planes[2][i]);
                planes.planes[0][i] = y + 1.402 * cr;
                planes.planes[1][i] = y - 0.344136 * cb - 0.714136 * cr;
                planes.planes[2][i] = y + 1.772 * cb;
            }
        }
    }
    Ok(Decoded { planes, before_ct, partial })
}

/// XYB to linear sRGB (L.2): undo the cube-root "gamma" and the opsin
/// absorbance mix.
fn xyb_to_linear(p: &mut Planes, img: &ImageHeader) {
    let o = &img.opsin;
    let cbrt_bias: [f32; 3] = o.bias.map(f32::cbrt);
    let scale = 255.0 / img.intensity_target;
    let m = o.inv_mat.map(|row| row.map(|v| v * scale));
    let [x, y, b] = &mut p.planes[..3] else { return };
    const CHUNK: usize = 1 << 16;
    let jobs: Vec<_> = x.chunks_mut(CHUNK).zip(y.chunks_mut(CHUNK)).zip(b.chunks_mut(CHUNK)).collect();
    super::parallel(jobs, |((x, y), b)| {
        for ((x, y), b) in x.iter_mut().zip(y.iter_mut()).zip(b.iter_mut()) {
            let gr = *y + *x - cbrt_bias[0];
            let gg = *y - *x - cbrt_bias[1];
            let gb = *b - cbrt_bias[2];
            let mr = gr * gr * gr + o.bias[0];
            let mg = gg * gg * gg + o.bias[1];
            let mb = gb * gb * gb + o.bias[2];
            *x = m[0][0] * mr + m[0][1] * mg + m[0][2] * mb;
            *y = m[1][0] * mr + m[1][1] * mg + m[1][2] * mb;
            *b = m[2][0] * mr + m[2][1] * mg + m[2][2] * mb;
        }
    });
}

/// Blend a frame onto the canvas (or onto the referenced source buffers), as
/// its blending info says. Returns the new canvas.
pub(crate) fn blend(
    img: &ImageHeader,
    f: &FrameHeader,
    frame: &Planes,
    refs: &Refs,
    iw: usize,
    ih: usize,
    n: usize,
) -> Planes {
    let mut canvas = Planes::new(iw, ih, n);
    for c in 0..n {
        let b = if c < 3 { &f.blending } else { &f.ec_blending[c - 3] };
        if let Some(s) = &refs.frames[b.source as usize & 3]
            && let Some(src) = s.planes.get(c)
        {
            let dst = &mut canvas.planes[c];
            let k = iw.min(s.w);
            for y in 0..ih.min(s.h) {
                dst[y * iw..y * iw + k].copy_from_slice(&src[y * s.w..y * s.w + k]);
            }
        }
    }
    // The part of the frame on the canvas.
    let x_start = (-i64::from(f.x0)).max(0) as usize;
    let y_start = (-i64::from(f.y0)).max(0) as usize;
    let x_end = (iw as i64 - i64::from(f.x0)).clamp(0, frame.w as i64) as usize;
    let y_end = (ih as i64 - i64::from(f.y0)).clamp(0, frame.h as i64) as usize;
    if x_start >= x_end || y_start >= y_end {
        return canvas;
    }
    let nec = img.extra.len();
    let alpha_of = |b: &Blending| -> Option<usize> { (nec > 0).then(|| 3 + (b.alpha_channel as usize).min(nec - 1)) };
    let mut fg_alpha = vec![0.0f32; nec];
    for y in y_start..y_end {
        let cy = (y as i64 + i64::from(f.y0)) as usize;
        for x in x_start..x_end {
            let cx = (x as i64 + i64::from(f.x0)) as usize;
            let fi = y * frame.w + x;
            let ci = cy * iw + cx;
            for e in 0..nec {
                fg_alpha[e] = frame.planes[3 + e][fi];
            }
            for c in 0..n {
                let b = if c < 3 { &f.blending } else { &f.ec_blending[c - 3] };
                let fg = frame.planes[c][fi];
                let bg = canvas.planes[c][ci];
                let out = match b.mode {
                    BlendMode::Replace => fg,
                    BlendMode::Add => bg + fg,
                    BlendMode::Mul => {
                        let fg = if b.clamp { fg.clamp(0.0, 1.0) } else { fg };
                        bg * fg
                    }
                    BlendMode::Blend | BlendMode::AlphaWeightedAdd => {
                        let Some(a) = alpha_of(b) else {
                            canvas.planes[c][ci] = if b.mode == BlendMode::Blend { fg } else { bg + fg };
                            continue;
                        };
                        let mut fa = fg_alpha[a - 3];
                        let ba = refs.frames[b.source as usize & 3]
                            .as_ref()
                            .and_then(|s| (cx < s.w && cy < s.h).then(|| s.planes.get(a).map(|p| p[cy * s.w + cx])).flatten())
                            .unwrap_or(0.0);
                        if b.clamp {
                            fa = fa.clamp(0.0, 1.0);
                        }
                        if b.mode == BlendMode::AlphaWeightedAdd {
                            bg + fg * fa
                        } else if c == a {
                            fa + ba * (1.0 - fa)
                        } else if img.extra[a - 3].alpha_associated {
                            fg + bg * (1.0 - fa)
                        } else {
                            let na = fa + ba * (1.0 - fa);
                            if na > 0.0 { (fg * fa + bg * ba * (1.0 - fa)) / na } else { 0.0 }
                        }
                    }
                };
                canvas.planes[c][ci] = out;
            }
        }
    }
    canvas
}

fn srgb_encode(v: f32) -> f32 {
    if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

/// A table from linear light (0..=1 in 65536 steps) to 8-bit sRGB.
fn encode_table() -> &'static [u8] {
    use std::sync::OnceLock;
    static T: OnceLock<Vec<u8>> = OnceLock::new();
    T.get_or_init(|| (0..=65535u32).map(|i| (srgb_encode(i as f32 / 65535.0) * 255.0 + 0.5) as u8).collect())
}

fn to_linear(tf: TransferFunction, v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    match tf {
        TransferFunction::Srgb | TransferFunction::Unknown => {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        }
        TransferFunction::Linear => v,
        TransferFunction::Gamma(g) => v.powf(1.0 / g as f32),
        TransferFunction::Bt709 => {
            if v < 0.081 {
                v / 4.5
            } else {
                ((v + 0.099) / 1.099).powf(1.0 / 0.45)
            }
        }
        TransferFunction::Dci => v.powf(2.6),
        TransferFunction::Pq => {
            let (m1, m2, c1, c2, c3) = (0.1593017578125f32, 78.84375f32, 0.8359375f32, 18.8515625f32, 18.6875f32);
            let p = v.powf(1.0 / m2);
            let nits = 10000.0 * ((p - c1).max(0.0) / (c2 - c3 * p)).powf(1.0 / m1);
            // SDR reference white at 203 nits.
            nits / 203.0
        }
        TransferFunction::Hlg => {
            let (a, b, c) = (0.17883277f32, 0.28466892f32, 0.55991073f32);
            let lin = if v <= 0.5 { v * v / 3.0 } else { (((v - c) / a).exp() + b) / 12.0 };
            lin.powf(1.2)
        }
    }
}

type M3 = [[f64; 3]; 3];

fn mul3(a: &M3, b: &M3) -> M3 {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

fn inv3(m: &M3) -> Option<M3> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let c = |r1: usize, c1: usize, r2: usize, c2: usize| m[r1][c1] * m[r2][c2] - m[r1][c2] * m[r2][c1];
    Some([
        [c(1, 1, 2, 2) / det, -c(0, 1, 2, 2) / det, c(0, 1, 1, 2) / det],
        [-c(1, 0, 2, 2) / det, c(0, 0, 2, 2) / det, -c(0, 0, 1, 2) / det],
        [c(1, 0, 2, 1) / det, -c(0, 0, 2, 1) / det, c(0, 0, 1, 1) / det],
    ])
}

/// RGB to XYZ, adapted (Bradford) to D65.
fn rgb_to_xyz_d65(white: (f64, f64), prim: [(f64, f64); 3]) -> Option<M3> {
    let xyz = |(x, y): (f64, f64)| -> Option<[f64; 3]> {
        if y <= 0.0 { None } else { Some([x / y, 1.0, (1.0 - x - y) / y]) }
    };
    let w = xyz(white)?;
    let (r, g, b) = (xyz(prim[0])?, xyz(prim[1])?, xyz(prim[2])?);
    let p: M3 = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
    let pi = inv3(&p)?;
    let s: [f64; 3] = std::array::from_fn(|i| pi[i][0] * w[0] + pi[i][1] * w[1] + pi[i][2] * w[2]);
    let m: M3 = std::array::from_fn(|i| std::array::from_fn(|j| p[i][j] * s[j]));
    const BR: M3 = [[0.8951, 0.2664, -0.1614], [-0.7502, 1.7135, 0.0367], [0.0389, -0.0685, 1.0296]];
    let d65 = xyz(super::header::D65)?;
    let lms = |v: [f64; 3]| -> [f64; 3] { std::array::from_fn(|i| BR[i][0] * v[0] + BR[i][1] * v[1] + BR[i][2] * v[2]) };
    let (src, dst) = (lms(w), lms(d65));
    if src.iter().any(|v| v.abs() < 1e-9) {
        return None;
    }
    let scale: M3 = std::array::from_fn(|i| std::array::from_fn(|j| if i == j { dst[i] / src[i] } else { 0.0 }));
    let adapt = mul3(&inv3(&BR)?, &mul3(&scale, &BR));
    Some(mul3(&adapt, &m))
}

/// The canvas as 8-bit sRGB RGBA, oriented.
pub(crate) fn to_rgba8(img: &ImageHeader, icc: Option<&[u8]>, canvas: &Planes) -> Result<Image> {
    if let Some(path) = std::env::var_os("SLOP_DEBUG_JXL_FLOAT") {
        let mut bytes = Vec::new();
        for i in 0..canvas.w * canvas.h {
            for p in &canvas.planes[..3] {
                bytes.extend_from_slice(&p[i].to_le_bytes());
            }
        }
        let _ = std::fs::write(path, bytes);
    }
    let (w, h) = (canvas.w, canvas.h);
    let n = w * h;
    let mut rgba = vec![255u8; n * 4];
    let q = |v: f32| -> u8 { (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8 };
    let [r, g, b] = &canvas.planes[..3] else { return Err(ImageError::Invalid("JPEG XL: no colour")) };
    let ce = &img.colour;
    let native_srgb = !ce.want_icc
        && matches!(ce.tf, TransferFunction::Srgb)
        && (ce.space == ColourSpace::Grey
            || ((ce.white.0 - 0.3127).abs() < 1e-3
                && (ce.white.1 - 0.329).abs() < 1e-3
                && ce.primaries.iter().zip(super::header::SRGB_PRIMARIES).all(|(a, b)| (a.0 - b.0).abs() < 1e-3 && (a.1 - b.1).abs() < 1e-3)));
    let alpha_info = img
        .extra
        .iter()
        .position(|e| e.kind == EcType::Alpha)
        .and_then(|a| canvas.planes.get(3 + a).map(|ap| (ap.as_slice(), img.extra[a].alpha_associated)));
    let assoc_alpha = alpha_info.and_then(|(ap, assoc)| assoc.then_some(ap));
    let black_plane =
        img.extra.iter().position(|e| e.kind == EcType::Black).and_then(|k| canvas.planes.get(3 + k).map(|kp| kp.as_slice()));
    if let Some(kp) = black_plane
        && !img.xyb
    {
        // CMYK: JPEG XL stores additive (inverted) C, M, Y, K in [0, 1] where 1.0 = no ink.
        if let Some(t) = icc.and_then(crate::colour::cmyk_icc_transform) {
            let q16 = |v: f32| -> u16 { ((1.0 - v).clamp(0.0, 1.0) * 65535.0 + 0.5) as u16 };
            for i in 0..n {
                let rgb = t.apply_cmyk16([q16(r[i]), q16(g[i]), q16(b[i]), q16(kp[i])]);
                rgba[i * 4..i * 4 + 3].copy_from_slice(&rgb);
            }
        } else {
            for i in 0..n {
                let rgb = crate::colour::adobe_cmyk(None, [q(r[i]), q(g[i]), q(b[i]), q(kp[i])]);
                rgba[i * 4..i * 4 + 3].copy_from_slice(&rgb);
            }
        }
    } else if img.xyb {
        let t = encode_table();
        let e = |v: f32| -> u8 { t[(v.clamp(0.0, 1.0) * 65535.0 + 0.5) as usize] };
        const CHUNK: usize = 1 << 16;
        if let Some(ap) = assoc_alpha {
            // Unpremultiply in linear light before sRGB encoding.
            let jobs: Vec<_> = rgba
                .chunks_mut(CHUNK * 4)
                .zip(r.chunks(CHUNK))
                .zip(g.chunks(CHUNK))
                .zip(b.chunks(CHUNK))
                .zip(ap.chunks(CHUNK))
                .collect();
            super::parallel(jobs, |((((out, r), g), b), ap)| {
                for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let av = ap[i].clamp(0.0, 1.0);
                    let inv = if av > 0.0 { 1.0 / av } else { 0.0 };
                    px[0] = e(r[i] * inv);
                    px[1] = e(g[i] * inv);
                    px[2] = e(b[i] * inv);
                }
            });
        } else {
            let jobs: Vec<_> =
                rgba.chunks_mut(CHUNK * 4).zip(r.chunks(CHUNK)).zip(g.chunks(CHUNK)).zip(b.chunks(CHUNK)).collect();
            super::parallel(jobs, |(((out, r), g), b)| {
                for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    px[0] = e(r[i]);
                    px[1] = e(g[i]);
                    px[2] = e(b[i]);
                }
            });
        }
    } else if native_srgb || ce.want_icc {
        if let Some(ap) = assoc_alpha {
            for i in 0..n {
                let av = ap[i].clamp(0.0, 1.0);
                let inv = if av > 0.0 { 1.0 / av } else { 0.0 };
                rgba[i * 4] = q(r[i] * inv);
                rgba[i * 4 + 1] = q(g[i] * inv);
                rgba[i * 4 + 2] = q(b[i] * inv);
            }
        } else {
            for i in 0..n {
                rgba[i * 4] = q(r[i]);
                rgba[i * 4 + 1] = q(g[i]);
                rgba[i * 4 + 2] = q(b[i]);
            }
        }
        if let Some(t) = icc.and_then(crate::colour::icc_transform) {
            t.apply(&mut rgba);
        }
    } else {
        // An enumerated colour space other than sRGB.
        let to_srgb = if ce.space == ColourSpace::Grey {
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        } else {
            let src = rgb_to_xyz_d65(ce.white, ce.primaries);
            let srgb = rgb_to_xyz_d65(super::header::D65, super::header::SRGB_PRIMARIES);
            match (src, srgb.and_then(|m| inv3(&m))) {
                (Some(s), Some(d)) => mul3(&d, &s),
                _ => [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            }
        };
        let m = to_srgb.map(|row| row.map(|v| v as f32));
        let t = encode_table();
        let e = |v: f32| -> u8 { t[(v.clamp(0.0, 1.0) * 65535.0 + 0.5) as usize] };
        for i in 0..n {
            let inv = match assoc_alpha {
                Some(ap) => {
                    let av = ap[i].clamp(0.0, 1.0);
                    if av > 0.0 { 1.0 / av } else { 0.0 }
                }
                None => 1.0,
            };
            let l = [to_linear(ce.tf, r[i] * inv), to_linear(ce.tf, g[i] * inv), to_linear(ce.tf, b[i] * inv)];
            for c in 0..3 {
                rgba[i * 4 + c] = e(m[c][0] * l[0] + m[c][1] * l[1] + m[c][2] * l[2]);
            }
        }
    }
    if let Some((ap, _)) = alpha_info {
        for i in 0..n {
            rgba[i * 4 + 3] = q(ap[i]);
        }
    }
    Ok(orient(Image { width: w as u32, height: h as u32, rgba }, img.orientation))
}

/// Apply the orientation (as in Exif: 1 is as stored).
fn orient(image: Image, orientation: u32) -> Image {
    if orientation <= 1 || orientation > 8 {
        return image;
    }
    let (w, h) = (image.width as usize, image.height as usize);
    let swap = orientation >= 5;
    let (ow, oh) = if swap { (h, w) } else { (w, h) };
    let mut out = vec![0u8; w * h * 4];
    for y in 0..oh {
        for x in 0..ow {
            let (sx, sy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                _ => (w - 1 - y, x),
            };
            let s = (sy * w + sx) * 4;
            out[(y * ow + x) * 4..][..4].copy_from_slice(&image.rgba[s..s + 4]);
        }
    }
    Image { width: ow as u32, height: oh as u32, rgba: out }
}
