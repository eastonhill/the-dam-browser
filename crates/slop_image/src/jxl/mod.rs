//! JPEG XL (ISO/IEC 18181-1 codestream, ISO/IEC 18181-2 file format).
//!
//! The codestream is decoded to float planes (XYB images through linear
//! sRGB), frames are blended onto the canvas as the frame headers say, and
//! the result is converted to 8-bit sRGB with straight alpha.
//!
//! Modules: `bits` (field encodings), `entropy` (prefix/ANS, LZ77, context
//! maps), `header` (image and frame headers, TOC), `modular` (MA trees,
//! predictors, transforms), `vardct` (LF/HF coefficients, dequantisation,
//! chroma from luma), `dct` (all the transforms), `quant` (dequantisation
//! matrices), `filters` (Gaborish, edge-preserving filter, upsampling),
//! `features` (patches, splines, noise), `render` (per-frame pipeline and
//! colour), `icc` (the compressed ICC profile).

// The constant tables are kept with the digits they were given in.
#![allow(clippy::excessive_precision, clippy::needless_range_loop)]

mod bits;

/// Run `f` on every job, spread over the machine's threads (on this thread
/// when there is one job or one thread).
pub(crate) fn parallel<T: Send>(jobs: Vec<T>, f: impl Fn(T) + Sync) {
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let threads = *THREADS.get_or_init(|| {
        // SLOP_JXL_THREADS limits the threads (for measurements).
        let max = std::thread::available_parallelism().map_or(1, |n| n.get());
        std::env::var("SLOP_JXL_THREADS").ok().and_then(|v| v.parse().ok()).map_or(max, |n: usize| n.clamp(1, max))
    });
    let threads = threads.min(jobs.len());
    if threads <= 1 {
        jobs.into_iter().for_each(f);
        return;
    }
    let queue = std::sync::Mutex::new(jobs.into_iter());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let Some(job) = queue.lock().ok().and_then(|mut q| q.next()) else { break };
                    f(job);
                }
            });
        }
    });
}

/// With `SLOP_TIMING` set, print how long a stage took and restart the clock.
pub(crate) fn lap(what: &str, t: &mut std::time::Instant) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("SLOP_TIMING").is_some()) {
        eprintln!("jxl: {what} {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    }
    *t = std::time::Instant::now();
}
mod dct;
mod entropy;
mod features;
mod filters;
mod frame;
mod header;
mod icc;
mod modular;
mod quant;
mod render;
mod vardct;

use crate::anim::{Animation, Frame, MAX_ANIMATION_PIXELS};
use crate::{Image, ImageError};
use bits::BitReader;
use frame::{Planes, Refs, Sections};
use header::{FrameHeader, FrameType, ImageHeader};
use std::borrow::Cow;

pub(crate) type Result<T> = std::result::Result<T, ImageError>;

/// The codestream: the file itself, or the payload of the `jxlc` box or the
/// `jxlp` boxes of the container (ISO/IEC 18181-2).
fn codestream(data: &[u8]) -> Result<Cow<'_, [u8]>> {
    if data.starts_with(&[0xff, 0x0a]) {
        return Ok(Cow::Borrowed(data));
    }
    if !data.starts_with(b"\0\0\0\x0cJXL \r\n\x87\n") {
        return Err(ImageError::UnknownFormat);
    }
    let mut pos = 0usize;
    let mut out: Option<Vec<u8>> = None;
    while pos + 8 <= data.len() {
        let size32 = crate::u32be(data, pos).unwrap_or(0) as u64;
        let kind = &data[pos + 4..pos + 8];
        let (header, size) = match size32 {
            1 => {
                let hi = crate::u32be(data, pos + 8).ok_or(ImageError::Truncated)? as u64;
                let lo = crate::u32be(data, pos + 12).ok_or(ImageError::Truncated)? as u64;
                (16usize, hi << 32 | lo)
            }
            0 => (8, (data.len() - pos) as u64),
            n => (8, n),
        };
        if size < header as u64 {
            return Err(ImageError::Invalid("JPEG XL: bad box size"));
        }
        let end = pos.saturating_add(size.min(usize::MAX as u64) as usize).min(data.len());
        let payload = &data[(pos + header).min(end)..end];
        match kind {
            b"jxlc" => return Ok(Cow::Borrowed(payload)),
            b"jxlp" => {
                let part = payload.get(4..).unwrap_or(&[]);
                out.get_or_insert_with(Vec::new).extend_from_slice(part);
            }
            _ => {}
        }
        if size32 == 0 {
            break;
        }
        pos = end;
    }
    out.map(Cow::Owned).ok_or(ImageError::Truncated)
}

/// A frame as shown: the canvas after it, and for how long.
struct Shown {
    canvas: Planes,
    #[allow(dead_code)]
    duration: u32,
}

/// Decode frames until `want` displayed frames have been produced (or the
/// file ends); `f` gets each one.
fn decode_frames(data: &[u8], mut f: impl FnMut(&ImageHeader, &Option<Vec<u8>>, Shown) -> bool) -> Result<ImageHeader> {
    let cs = codestream(data)?;
    let cs: &[u8] = &cs;
    let mut br = BitReader::new(cs);
    if br.read(16) != 0x0aff {
        return Err(ImageError::Invalid("JPEG XL: no codestream signature"));
    }
    let header = ImageHeader::read(&mut br)?;
    crate::check_size(header.width, header.height)?;
    let icc = if header.colour.want_icc { Some(icc::read(&mut br)?) } else { None };
    br.zero_pad_to_byte();
    br.check()?;
    let mut pos = br.position() / 8;
    let mut refs = Refs { frames: [None, None, None, None], lf: [None, None, None, None] };
    let animated = header.animation.is_some();
    let (iw, ih) = (header.width as usize, header.height as usize);
    let nplanes = 3 + header.extra.len();
    let mut shown_any = false;
    if header.preview.is_some() {
        // Skip the preview frame.
        let mut br = BitReader::new(cs.get(pos..).unwrap_or(&[]));
        let mut ph = header.clone();
        let (pw, phh) = header.preview.unwrap_or((1, 1));
        ph.width = pw;
        ph.height = phh;
        ph.animation = None;
        let fh = FrameHeader::read(&mut br, &ph)?;
        let toc = header::read_toc(&mut br, &fh)?;
        let base = pos + br.position() / 8;
        pos = base + Sections::new(&[], toc).len();
    }
    let mut frames = 0usize;
    while let Some(rest) = cs.get(pos..).filter(|r| !r.is_empty()) {
        let mut br = BitReader::new(rest);
        if std::env::var_os("SLOP_DEBUG_JXL").is_some() {
            eprintln!("jxl: frame at byte {pos}");
        }
        let fh = match FrameHeader::read(&mut br, &header) {
            Ok(fh) => fh,
            Err(_) if shown_any => break,
            Err(e) => return Err(e),
        };
        let toc = match header::read_toc(&mut br, &fh) {
            Ok(t) => t,
            Err(_) if shown_any => break,
            Err(e) => return Err(e),
        };
        let base = pos + br.position() / 8;
        let secs = Sections::new(cs.get(base..).unwrap_or(&[]), toc);
        let frame_len = secs.len();
        frames += 1;
        if frames > 1 << 16 {
            break;
        }
        let mut decoded = match frame::decode_frame(&header, &fh, &secs, &refs) {
            Ok(d) => d,
            Err(_) if shown_any => break,
            Err(e) => return Err(e),
        };
        let truncated = base.saturating_add(frame_len) > cs.len();
        match fh.frame_type {
            FrameType::Lf => {
                let level = (fh.lf_level as usize).clamp(1, 4) - 1;
                refs.lf[level] = Some(decoded.before_ct.unwrap_or(decoded.planes));
            }
            _ => {
                let can_reference =
                    !fh.is_last && fh.frame_type != FrameType::Lf && (fh.duration == 0 || fh.save_as_reference != 0);
                // A frame that replaces the whole canvas is the canvas.
                let whole = fh.blending.mode == header::BlendMode::Replace
                    && fh.x0 == 0
                    && fh.y0 == 0
                    && (decoded.planes.w, decoded.planes.h) == (iw, ih)
                    && decoded.planes.planes.len() == nplanes
                    && fh.ec_blending.iter().all(|b| b.mode == header::BlendMode::Replace);
                let canvas = if fh.frame_type == FrameType::ReferenceOnly {
                    None
                } else if whole && !can_reference {
                    Some(std::mem::replace(&mut decoded.planes, Planes::new(0, 0, 0)))
                } else {
                    Some(render::blend(&header, &fh, &decoded.planes, &refs, iw, ih, nplanes))
                };
                if can_reference {
                    let saved = if fh.save_before_ct {
                        decoded.before_ct.clone().unwrap_or_else(|| decoded.planes.clone())
                    } else {
                        canvas.clone().unwrap_or_else(|| decoded.planes.clone())
                    };
                    refs.frames[fh.save_as_reference as usize & 3] = Some(saved);
                }
                if let Some(canvas) = canvas
                    && (fh.is_displayed(animated) || truncated)
                {
                    shown_any = true;
                    if !f(&header, &icc, Shown { canvas, duration: fh.duration }) {
                        return Ok(header);
                    }
                }
            }
        }
        if fh.is_last || truncated || decoded.partial {
            break;
        }
        pos = base + frame_len;
    }
    if !shown_any {
        return Err(ImageError::Truncated);
    }
    Ok(header)
}

pub(crate) fn decode(data: &[u8]) -> Result<Image> {
    let mut out = None;
    decode_frames(data, |header, icc, shown| {
        let mut clock = std::time::Instant::now();
        out = Some(render::to_rgba8(header, icc.as_deref(), &shown.canvas));
        lap("to 8-bit sRGB", &mut clock);
        false
    })?;
    out.ok_or(ImageError::Truncated)?
}

/// Every frame of an animated file (a still image gives one frame).
/// `lib.rs` is to dispatch `Format::JpegXl` here from `decode_animation`.
#[allow(dead_code)]
pub(crate) fn decode_animation(data: &[u8]) -> Result<Animation> {
    let mut frames: Vec<Frame> = Vec::new();
    let mut err = None;
    let mut pixels = 0u64;
    let header = decode_frames(data, |header, icc, shown| {
        let image = match render::to_rgba8(header, icc.as_deref(), &shown.canvas) {
            Ok(i) => i,
            Err(e) => {
                err = Some(e);
                return false;
            }
        };
        let (num, den) = header.animation.as_ref().map_or((1000, 1), |a| (a.tps_num.max(1), a.tps_den));
        let ms = (u64::from(shown.duration) * 1000 * u64::from(den) / u64::from(num)).min(u64::from(u32::MAX)) as u32;
        let delay_ms = if ms <= 10 { 100 } else { ms };
        pixels += u64::from(image.width) * u64::from(image.height);
        frames.push(Frame { image, delay_ms });
        header.animation.is_some() && pixels < MAX_ANIMATION_PIXELS
    })?;
    if let Some(e) = err
        && frames.is_empty()
    {
        return Err(e);
    }
    if frames.len() == 1 {
        let image = frames.pop().unwrap().image;
        return Ok(Animation::still(image));
    }
    let (width, height) = frames.first().map_or((0, 0), |f| (f.image.width, f.image.height));
    let loop_count = header.animation.as_ref().map_or(1, |a| a.num_loops);
    Ok(Animation { width, height, frames, loop_count })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join(name)).unwrap()
    }

    /// Every frame of the animation matches libjxl's decode of it.
    #[test]
    fn animation_frames() {
        let anim = super::decode_animation(&fixture("data/jxl_ll_anim.jxl")).unwrap();
        assert_eq!(anim.frames.len(), 3);
        assert_eq!((anim.width, anim.height), (32, 24));
        for (i, f) in anim.frames.iter().enumerate() {
            let want = crate::decode(&fixture(&format!("jxl_ref/jxl_ll_anim.{i}.png"))).unwrap();
            assert_eq!(f.image.rgba, want.rgba, "frame {i}");
        }
    }

    /// The floating-point output of lossy files (linear sRGB) matches
    /// libjxl's 16-bit output, which shows the restoration filters exactly.
    #[test]
    fn float_output() {
        for name in ["f16_d1", "f16_d4", "f16_epf0", "f16_epf1", "f16_epf2", "f16_epf3"] {
            let data = fixture(&format!("data/jxl_{name}.jxl"));
            let want: Vec<f32> = fixture(&format!("jxl_ref/jxl_{name}.u16"))
                .chunks(2)
                .map(|b| f32::from(u16::from_le_bytes([b[0], b[1]])))
                .collect();
            let mut canvas = None;
            super::decode_frames(&data, |_, _, shown| {
                canvas = Some(shown.canvas);
                false
            })
            .unwrap();
            let canvas = canvas.unwrap();
            assert_eq!(want.len(), canvas.w * canvas.h * 3, "{name}");
            let mut max = 0f32;
            for (i, &v) in want.iter().enumerate() {
                let got = canvas.planes[i % 3][i / 3].clamp(0.0, 1.0) * 65535.0;
                max = max.max((got - v).abs());
            }
            println!("{name}: max difference {max:.2} / 65535");
            assert!(max <= 1.0, "{name}: max difference {max} / 65535");
        }
    }

    #[test]
    fn icc_lz77_bomb_rejected_quickly() {
        // 38-byte codestream found by fuzz_image (timeout-8e3ec2a66a3380fc871cf67cf7ab187584c251b1):
        // declares a huge compressed ICC size and loops through LZ77/0-bit ANS symbols.
        const BOMB: &[u8] = &[
            0xff, 0x0a, 0x13, 0x11, 0x0a, 0xff, 0xc4, 0x00, 0xff, 0xc4, 0x00, 0x13, 0x11, 0x0a, 0xff, 0xc4, 0xc4, 0x00,
            0x00, 0x13, 0x11, 0x0a, 0xff, 0x00, 0x13, 0xff, 0xff, 0x00, 0x13, 0xff, 0x0a, 0x0a, 0x11, 0xff, 0xff, 0x00,
            0x00, 0x0c,
        ];
        let t0 = std::time::Instant::now();
        assert!(crate::decode(BOMB).is_err());
        assert!(crate::decode_animation(BOMB).is_err());
        assert!(t0.elapsed() < std::time::Duration::from_secs(1), "took {:?}", t0.elapsed());
    }
}
