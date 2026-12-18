//! Image and frame headers (ISO/IEC 18181-1 annex A and C.2).

use super::Result;
use super::bits::{BitReader, Bits, BitsOffset, Val, unpack_signed};
use crate::ImageError;

fn invalid(what: &'static str) -> ImageError {
    ImageError::Invalid(what)
}

pub(crate) fn size_header(br: &mut BitReader) -> Result<(u32, u32)> {
    let small = br.bit();
    let ysize = if small {
        (br.read(5) + 1) * 8
    } else {
        br.u32([BitsOffset(9, 1), BitsOffset(13, 1), BitsOffset(18, 1), BitsOffset(30, 1)])
    };
    let ratio = br.read(3);
    let xsize = if ratio == 0 {
        if small { (br.read(5) + 1) * 8 } else { br.u32([BitsOffset(9, 1), BitsOffset(13, 1), BitsOffset(18, 1), BitsOffset(30, 1)]) }
    } else {
        aspect(ysize, ratio)
    };
    Ok((xsize, ysize))
}

fn aspect(ysize: u32, ratio: u32) -> u32 {
    let (num, den) = match ratio {
        1 => (1, 1),
        2 => (12, 10),
        3 => (4, 3),
        4 => (3, 2),
        5 => (16, 9),
        6 => (5, 4),
        _ => (2, 1),
    };
    (u64::from(ysize) * num / den).min(u64::from(u32::MAX)) as u32
}

fn preview_header(br: &mut BitReader) -> Result<(u32, u32)> {
    let div8 = br.bit();
    let ysize = if div8 {
        br.u32([Val(16), Val(32), BitsOffset(5, 1), BitsOffset(9, 33)]) * 8
    } else {
        br.u32([BitsOffset(6, 1), BitsOffset(8, 65), BitsOffset(10, 321), BitsOffset(12, 1345)])
    };
    let ratio = br.read(3);
    let xsize = if ratio == 0 {
        if div8 {
            br.u32([Val(16), Val(32), BitsOffset(5, 1), BitsOffset(9, 33)]) * 8
        } else {
            br.u32([BitsOffset(6, 1), BitsOffset(8, 65), BitsOffset(10, 321), BitsOffset(12, 1345)])
        }
    } else {
        aspect(ysize, ratio)
    };
    Ok((xsize, ysize))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BitDepth {
    pub float: bool,
    pub bits: u32,
    pub exp_bits: u32,
}

impl BitDepth {
    fn read(br: &mut BitReader) -> Result<BitDepth> {
        let float = br.bit();
        let (bits, exp_bits) = if float {
            let bits = br.u32([Val(32), Val(16), Val(24), BitsOffset(6, 1)]);
            (bits, br.read(4) + 1)
        } else {
            (br.u32([Val(8), Val(10), Val(12), BitsOffset(6, 1)]), 0)
        };
        if bits == 0 || bits > 31 && !(float && bits == 32) || float && (exp_bits >= bits || bits - exp_bits < 2) {
            return Err(invalid("JPEG XL: bad bit depth"));
        }
        Ok(BitDepth { float, bits, exp_bits })
    }

    const EIGHT: BitDepth = BitDepth { float: false, bits: 8, exp_bits: 0 };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EcType {
    Alpha,
    Black,
    Other,
}

#[derive(Clone, Debug)]
pub(crate) struct ExtraChannel {
    pub kind: EcType,
    pub bit_depth: BitDepth,
    pub dim_shift: u32,
    pub alpha_associated: bool,
}

impl ExtraChannel {
    fn read(br: &mut BitReader) -> Result<ExtraChannel> {
        if br.bit() {
            return Ok(ExtraChannel { kind: EcType::Alpha, bit_depth: BitDepth::EIGHT, dim_shift: 0, alpha_associated: false });
        }
        let t = br.enumeration()?;
        let bit_depth = BitDepth::read(br)?;
        let dim_shift = br.u32([Val(0), Val(3), Val(4), BitsOffset(3, 1)]);
        let name_len = br.u32([Val(0), Bits(4), BitsOffset(5, 16), BitsOffset(10, 48)]);
        br.skip(u64::from(name_len) * 8);
        let mut alpha_associated = false;
        match t {
            0 => alpha_associated = br.bit(),
            2 => {
                for _ in 0..4 {
                    br.f16()?;
                }
            }
            5 => {
                br.u32([Val(1), Bits(2), BitsOffset(4, 3), BitsOffset(8, 19)]);
            }
            1 | 3 | 4 | 6 | 15 | 16 => {}
            _ => return Err(invalid("JPEG XL: unknown extra channel type")),
        }
        br.check()?;
        let kind = match t {
            0 => EcType::Alpha,
            4 => EcType::Black,
            _ => EcType::Other,
        };
        Ok(ExtraChannel { kind, bit_depth, dim_shift, alpha_associated })
    }
}

/// `ColourEncoding`: an enumerated colour space, or "see the ICC profile".
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColourEncoding {
    pub want_icc: bool,
    pub space: ColourSpace,
    /// White point x, y.
    pub white: (f64, f64),
    /// Red, green, blue x, y.
    pub primaries: [(f64, f64); 3],
    pub tf: TransferFunction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColourSpace {
    Rgb,
    Grey,
    Xyb,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TransferFunction {
    /// Encoded = linear ^ gamma (gamma below 1).
    Gamma(f64),
    Bt709,
    Unknown,
    Linear,
    Srgb,
    Pq,
    Dci,
    Hlg,
}

pub(crate) const D65: (f64, f64) = (0.3127, 0.3290);
pub(crate) const SRGB_PRIMARIES: [(f64, f64); 3] = [(0.639998686, 0.330010138), (0.300003784, 0.600003357), (0.150002046, 0.059997204)];

impl ColourEncoding {
    pub(crate) fn srgb() -> ColourEncoding {
        ColourEncoding {
            want_icc: false,
            space: ColourSpace::Rgb,
            white: D65,
            primaries: SRGB_PRIMARIES,
            tf: TransferFunction::Srgb,
        }
    }

    fn read(br: &mut BitReader) -> Result<ColourEncoding> {
        let mut c = ColourEncoding::srgb();
        if br.bit() {
            return Ok(c);
        }
        c.want_icc = br.bit();
        c.space = match br.enumeration()? {
            0 => ColourSpace::Rgb,
            1 => ColourSpace::Grey,
            2 => ColourSpace::Xyb,
            3 => ColourSpace::Unknown,
            _ => return Err(invalid("JPEG XL: unknown colour space")),
        };
        let customxy = |br: &mut BitReader| -> (f64, f64) {
            let d = [Bits(19), BitsOffset(19, 524288), BitsOffset(20, 1048576), BitsOffset(21, 2097152)];
            let x = unpack_signed(br.u32(d));
            let y = unpack_signed(br.u32(d));
            (f64::from(x) / 1e6, f64::from(y) / 1e6)
        };
        if !c.want_icc && c.space != ColourSpace::Xyb {
            c.white = match br.enumeration()? {
                1 => D65,
                2 => customxy(br),
                10 => (1.0 / 3.0, 1.0 / 3.0),
                11 => (0.314, 0.351),
                _ => return Err(invalid("JPEG XL: unknown white point")),
            };
            if c.space != ColourSpace::Grey {
                c.primaries = match br.enumeration()? {
                    1 => SRGB_PRIMARIES,
                    2 => [customxy(br), customxy(br), customxy(br)],
                    9 => [(0.708, 0.292), (0.170, 0.797), (0.131, 0.046)],
                    11 => [(0.680, 0.320), (0.265, 0.690), (0.150, 0.060)],
                    _ => return Err(invalid("JPEG XL: unknown primaries")),
                };
            }
        }
        if !c.want_icc {
            if c.space != ColourSpace::Xyb {
                c.tf = if br.bit() {
                    let g = br.read(24);
                    if g == 0 || g > 10_000_000 {
                        return Err(invalid("JPEG XL: bad gamma"));
                    }
                    TransferFunction::Gamma(f64::from(g) / 1e7)
                } else {
                    match br.enumeration()? {
                        1 => TransferFunction::Bt709,
                        2 => TransferFunction::Unknown,
                        8 => TransferFunction::Linear,
                        13 => TransferFunction::Srgb,
                        16 => TransferFunction::Pq,
                        17 => TransferFunction::Dci,
                        18 => TransferFunction::Hlg,
                        _ => return Err(invalid("JPEG XL: unknown transfer function")),
                    }
                };
            }
            if br.enumeration()? > 3 {
                return Err(invalid("JPEG XL: unknown rendering intent"));
            }
        }
        br.check()?;
        Ok(c)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Animation {
    pub tps_num: u32,
    pub tps_den: u32,
    pub num_loops: u32,
    pub have_timecodes: bool,
}

/// The inverse opsin matrix and biases of the XYB transform.
#[derive(Clone, Debug)]
pub(crate) struct Opsin {
    pub inv_mat: [[f32; 3]; 3],
    pub bias: [f32; 3],
    pub quant_bias: [f32; 3],
    pub quant_bias_numerator: f32,
}

impl Default for Opsin {
    fn default() -> Self {
        Opsin {
            inv_mat: [
                [11.031566901960783, -9.866943921568629, -0.16462299647058826],
                [-3.254147380392157, 4.418770392156863, -0.16462299647058826],
                [-3.6588512862745097, 2.7129230470588235, 1.9459282392156863],
            ],
            bias: [-0.0037930732552754493; 3],
            quant_bias: [1.0 - 0.05465007330715401, 1.0 - 0.07005449891748593, 1.0 - 0.049935103337343655],
            quant_bias_numerator: 0.145,
        }
    }
}

/// Everything before the first frame (or the ICC profile).
#[derive(Clone, Debug)]
pub(crate) struct ImageHeader {
    pub width: u32,
    pub height: u32,
    pub orientation: u32,
    pub preview: Option<(u32, u32)>,
    pub animation: Option<Animation>,
    pub bit_depth: BitDepth,
    pub extra: Vec<ExtraChannel>,
    pub xyb: bool,
    pub colour: ColourEncoding,
    pub intensity_target: f32,
    pub opsin: Opsin,
    /// Custom upsampling weights for 2x, 4x and 8x.
    pub up2: Option<Vec<f32>>,
    pub up4: Option<Vec<f32>>,
    pub up8: Option<Vec<f32>>,
}

impl ImageHeader {
    pub(crate) fn read(br: &mut BitReader) -> Result<ImageHeader> {
        let (width, height) = size_header(br)?;
        let mut h = ImageHeader {
            width,
            height,
            orientation: 1,
            preview: None,
            animation: None,
            bit_depth: BitDepth::EIGHT,
            extra: Vec::new(),
            xyb: true,
            colour: ColourEncoding::srgb(),
            intensity_target: 255.0,
            opsin: Opsin::default(),
            up2: None,
            up4: None,
            up8: None,
        };
        let all_default = br.bit();
        if !all_default {
            let extra_fields = br.bit();
            if extra_fields {
                h.orientation = 1 + br.read(3);
                if br.bit() {
                    size_header(br)?;
                }
                if br.bit() {
                    h.preview = Some(preview_header(br)?);
                }
                if br.bit() {
                    let tps_num = br.u32([Val(100), Val(1000), BitsOffset(10, 1), BitsOffset(30, 1)]);
                    let tps_den = br.u32([Val(1), Val(1001), BitsOffset(8, 1), BitsOffset(10, 1)]);
                    let num_loops = br.u32([Val(0), Bits(3), Bits(16), Bits(32)]);
                    let have_timecodes = br.bit();
                    h.animation = Some(Animation { tps_num, tps_den, num_loops, have_timecodes });
                }
            }
            h.bit_depth = BitDepth::read(br)?;
            let _modular_16bit = br.bit();
            let num_extra = br.u32([Val(0), Val(1), BitsOffset(4, 2), BitsOffset(12, 1)]);
            if num_extra > 256 {
                return Err(ImageError::Unsupported("JPEG XL: too many extra channels"));
            }
            for _ in 0..num_extra {
                h.extra.push(ExtraChannel::read(br)?);
            }
            h.xyb = br.bit();
            h.colour = ColourEncoding::read(br)?;
            if extra_fields && !br.bit() {
                h.intensity_target = br.f16()?;
                let _min_nits = br.f16()?;
                let _relative = br.bit();
                let _linear_below = br.f16()?;
                if h.intensity_target.is_nan() || h.intensity_target <= 0.0 {
                    return Err(invalid("JPEG XL: bad intensity target"));
                }
            }
            br.extensions()?;
        }
        // CustomTransformData.
        if !br.bit() {
            if h.xyb && !br.bit() {
                let o = &mut h.opsin;
                for row in o.inv_mat.iter_mut() {
                    for v in row.iter_mut() {
                        *v = br.f16()?;
                    }
                }
                for v in o.bias.iter_mut() {
                    *v = br.f16()?;
                }
                for v in o.quant_bias.iter_mut() {
                    *v = br.f16()?;
                }
                o.quant_bias_numerator = br.f16()?;
            }
            let mask = br.read(3);
            let mut weights = |n: usize| -> Result<Vec<f32>> { (0..n).map(|_| br.f16()).collect() };
            if mask & 1 != 0 {
                h.up2 = Some(weights(15)?);
            }
            if mask & 2 != 0 {
                h.up4 = Some(weights(55)?);
            }
            if mask & 4 != 0 {
                h.up8 = Some(weights(210)?);
            }
        }
        br.check()?;
        if width == 0 || height == 0 {
            return Err(ImageError::BadDimensions);
        }
        Ok(h)
    }

    /// Colour channels of a modular frame.
    pub(crate) fn colour_channels(&self) -> usize {
        if !self.xyb && self.colour.space == ColourSpace::Grey { 1 } else { 3 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameType {
    Regular,
    Lf,
    ReferenceOnly,
    SkipProgressive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlendMode {
    Replace,
    Add,
    Blend,
    AlphaWeightedAdd,
    Mul,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Blending {
    pub mode: BlendMode,
    pub alpha_channel: u32,
    pub clamp: bool,
    pub source: u32,
}

impl Blending {
    fn read(br: &mut BitReader, num_extra: usize, partial: bool) -> Result<Blending> {
        let mode = match br.u32([Val(0), Val(1), Val(2), BitsOffset(2, 3)]) {
            0 => BlendMode::Replace,
            1 => BlendMode::Add,
            2 => BlendMode::Blend,
            3 => BlendMode::AlphaWeightedAdd,
            4 => BlendMode::Mul,
            _ => return Err(invalid("JPEG XL: unknown blend mode")),
        };
        let mut b = Blending { mode, alpha_channel: 0, clamp: false, source: 0 };
        if num_extra > 0 && matches!(mode, BlendMode::Blend | BlendMode::AlphaWeightedAdd) {
            b.alpha_channel = br.u32([Val(0), Val(1), Val(2), BitsOffset(3, 3)]);
        }
        if num_extra > 0 && matches!(mode, BlendMode::Blend | BlendMode::AlphaWeightedAdd | BlendMode::Mul) {
            b.clamp = br.bit();
        }
        if mode != BlendMode::Replace || partial {
            b.source = br.read(2);
        }
        Ok(b)
    }
}

/// `RestorationFilter`: Gaborish and the edge-preserving filter.
#[derive(Clone, Debug)]
pub(crate) struct Restoration {
    pub gab: bool,
    /// Per channel: weight of the 4 sides, of the 4 corners.
    pub gab_weights: [(f32, f32); 3],
    pub epf_iters: u32,
    pub epf_sharp_lut: [f32; 8],
    pub epf_channel_scale: [f32; 3],
    pub epf_quant_mul: f32,
    pub epf_pass0_sigma_scale: f32,
    pub epf_pass2_sigma_scale: f32,
    pub epf_border_sad_mul: f32,
    pub epf_sigma_for_modular: f32,
}

impl Restoration {
    fn read(br: &mut BitReader, modular: bool) -> Result<Restoration> {
        let mut r = Restoration {
            gab: true,
            gab_weights: [(0.115169525, 0.061248592); 3],
            epf_iters: 2,
            epf_sharp_lut: std::array::from_fn(|i| i as f32 / 7.0),
            epf_channel_scale: [40.0, 5.0, 3.5],
            epf_quant_mul: 0.46,
            epf_pass0_sigma_scale: 0.9,
            epf_pass2_sigma_scale: 6.5,
            epf_border_sad_mul: 2.0 / 3.0,
            epf_sigma_for_modular: 1.0,
        };
        if br.bit() {
            return Ok(r);
        }
        r.gab = br.bit();
        if r.gab && br.bit() {
            for w in r.gab_weights.iter_mut() {
                *w = (br.f16()?, br.f16()?);
            }
        }
        r.epf_iters = br.read(2);
        if r.epf_iters > 0 {
            if !modular && br.bit() {
                for v in r.epf_sharp_lut.iter_mut() {
                    *v = br.f16()?;
                }
            }
            if br.bit() {
                for v in r.epf_channel_scale.iter_mut() {
                    *v = br.f16()?;
                }
                let _pass1_zeroflush = br.f16()?;
                let _pass2_zeroflush = br.f16()?;
            }
            if br.bit() {
                if !modular {
                    r.epf_quant_mul = br.f16()?;
                }
                r.epf_pass0_sigma_scale = br.f16()?;
                r.epf_pass2_sigma_scale = br.f16()?;
                r.epf_border_sad_mul = br.f16()?;
            }
            if modular {
                r.epf_sigma_for_modular = br.f16()?;
            }
        }
        br.extensions()?;
        Ok(r)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Passes {
    pub num_passes: u32,
    /// Left shift of the coefficients of each pass (the last is 0).
    pub shift: Vec<u32>,
    pub downsample: Vec<u32>,
    pub last_pass: Vec<u32>,
}

impl Passes {
    /// The range of channel shifts decoded by each pass of a modular image:
    /// (min, max) of `min(hshift, vshift)`.
    pub(crate) fn shift_bracket(&self, pass: u32) -> (i32, i32) {
        let mut max_shift = 2;
        let mut min_shift = 3;
        for i in 0..self.num_passes {
            for (&d, &lp) in self.downsample.iter().zip(&self.last_pass) {
                if i == lp {
                    min_shift = match d {
                        8 => 3,
                        4 => 2,
                        2 => 1,
                        _ => 0,
                    };
                }
            }
            if i == self.num_passes - 1 {
                min_shift = 0;
            }
            if i == pass {
                return (min_shift, max_shift);
            }
            max_shift = min_shift - 1;
        }
        (min_shift, max_shift)
    }
}

pub(crate) const FLAG_NOISE: u64 = 1;
pub(crate) const FLAG_PATCHES: u64 = 2;
pub(crate) const FLAG_SPLINES: u64 = 16;
pub(crate) const FLAG_USE_LF_FRAME: u64 = 32;
pub(crate) const FLAG_SKIP_ADAPTIVE_LF_SMOOTHING: u64 = 128;

#[derive(Clone, Debug)]
pub(crate) struct FrameHeader {
    pub frame_type: FrameType,
    pub modular: bool,
    pub flags: u64,
    pub ycbcr: bool,
    /// Per YCbCr channel (in the order Cb, Y, Cr): horizontal and vertical
    /// subsampling shifts.
    pub chroma_shift: [(u32, u32); 3],
    pub upsampling: u32,
    pub ec_upsampling: Vec<u32>,
    pub group_dim: u32,
    pub x_qm_scale: u32,
    pub b_qm_scale: u32,
    pub passes: Passes,
    pub lf_level: u32,
    pub x0: i32,
    pub y0: i32,
    /// Size of the frame, before upsampling is undone... i.e. in image
    /// pixels.
    pub width: u32,
    pub height: u32,
    pub blending: Blending,
    pub ec_blending: Vec<Blending>,
    pub duration: u32,
    pub is_last: bool,
    pub save_as_reference: u32,
    pub save_before_ct: bool,
    pub restoration: Restoration,
}

impl FrameHeader {
    pub(crate) fn read(br: &mut BitReader, img: &ImageHeader) -> Result<FrameHeader> {
        let num_extra = img.extra.len();
        let mut f = FrameHeader {
            frame_type: FrameType::Regular,
            modular: false,
            flags: 0,
            ycbcr: false,
            chroma_shift: [(0, 0); 3],
            upsampling: 1,
            ec_upsampling: vec![1; num_extra],
            group_dim: 256,
            x_qm_scale: 3,
            b_qm_scale: 2,
            passes: Passes { num_passes: 1, shift: Vec::new(), downsample: Vec::new(), last_pass: Vec::new() },
            lf_level: 0,
            x0: 0,
            y0: 0,
            width: img.width,
            height: img.height,
            blending: Blending { mode: BlendMode::Replace, alpha_channel: 0, clamp: false, source: 0 },
            ec_blending: vec![Blending { mode: BlendMode::Replace, alpha_channel: 0, clamp: false, source: 0 }; num_extra],
            duration: 0,
            is_last: true,
            save_as_reference: 0,
            save_before_ct: false,
            restoration: Restoration::read(&mut BitReader::new(&[1]), false)?,
        };
        let all_default = br.bit();
        if !all_default {
            f.frame_type = match br.read(2) {
                0 => FrameType::Regular,
                1 => FrameType::Lf,
                2 => FrameType::ReferenceOnly,
                _ => FrameType::SkipProgressive,
            };
            f.modular = br.bit();
            f.flags = br.u64();
            if !img.xyb {
                f.ycbcr = br.bit();
            }
            if f.flags & FLAG_USE_LF_FRAME == 0 {
                if f.ycbcr {
                    for c in 0..3 {
                        f.chroma_shift[c] = match br.read(2) {
                            0 => (0, 0),
                            1 => (1, 1),
                            2 => (1, 0),
                            _ => (0, 1),
                        };
                    }
                }
                f.upsampling = br.u32([Val(1), Val(2), Val(4), Val(8)]);
                for (i, u) in f.ec_upsampling.iter_mut().enumerate() {
                    *u = br.u32([Val(1), Val(2), Val(4), Val(8)]) << img.extra[i].dim_shift;
                    if *u > 8 || *u < f.upsampling {
                        return Err(ImageError::Unsupported("JPEG XL: extra channel upsampling"));
                    }
                }
            }
            if f.modular {
                f.group_dim = 128 << br.read(2);
            }
            if !f.modular && img.xyb {
                f.x_qm_scale = br.read(3);
                f.b_qm_scale = br.read(3);
            }
            if f.frame_type != FrameType::ReferenceOnly {
                let n = br.u32([Val(1), Val(2), Val(3), BitsOffset(3, 4)]);
                f.passes.num_passes = n;
                if n != 1 {
                    let num_ds = br.u32([Val(0), Val(1), Val(2), BitsOffset(1, 3)]);
                    if num_ds >= n {
                        return Err(invalid("JPEG XL: too many downsampling levels"));
                    }
                    f.passes.shift = (0..n - 1).map(|_| br.read(2)).collect();
                    f.passes.downsample = (0..num_ds).map(|_| br.u32([Val(1), Val(2), Val(4), Val(8)])).collect();
                    f.passes.last_pass = (0..num_ds).map(|_| br.u32([Val(0), Val(1), Val(2), Bits(3)])).collect();
                    if f.passes.last_pass.iter().any(|&p| p >= n) {
                        return Err(invalid("JPEG XL: bad last pass"));
                    }
                }
                f.passes.shift.push(0);
            }
            if f.frame_type == FrameType::Lf {
                f.lf_level = br.read(2) + 1;
            }
            let mut have_crop = false;
            if f.frame_type != FrameType::Lf {
                have_crop = br.bit();
                if have_crop {
                    let d = [Bits(8), BitsOffset(11, 256), BitsOffset(14, 2304), BitsOffset(30, 18688)];
                    if matches!(f.frame_type, FrameType::Regular | FrameType::SkipProgressive) {
                        f.x0 = unpack_signed(br.u32(d));
                        f.y0 = unpack_signed(br.u32(d));
                    }
                    f.width = br.u32(d);
                    f.height = br.u32(d);
                }
            }
            let covers = !have_crop
                || (f.x0 <= 0
                    && f.y0 <= 0
                    && i64::from(f.x0) + i64::from(f.width) >= i64::from(img.width)
                    && i64::from(f.y0) + i64::from(f.height) >= i64::from(img.height));
            let normal = matches!(f.frame_type, FrameType::Regular | FrameType::SkipProgressive);
            if normal {
                f.blending = Blending::read(br, num_extra, !covers)?;
                for b in f.ec_blending.iter_mut() {
                    *b = Blending::read(br, num_extra, !covers)?;
                }
                if img.animation.is_some() {
                    f.duration = br.u32([Val(0), Val(1), Bits(8), Bits(32)]);
                    if img.animation.as_ref().is_some_and(|a| a.have_timecodes) {
                        br.read(32);
                    }
                }
                f.is_last = br.bit();
            } else {
                f.is_last = false;
            }
            if f.frame_type != FrameType::Lf && !f.is_last {
                f.save_as_reference = br.read(2);
            }
            let can_reference = !f.is_last && f.frame_type != FrameType::Lf && (f.duration == 0 || f.save_as_reference != 0);
            if f.frame_type == FrameType::ReferenceOnly
                || (covers && normal && can_reference && f.blending.mode == BlendMode::Replace)
            {
                f.save_before_ct = br.bit();
            }
            if f.frame_type == FrameType::Lf {
                f.save_before_ct = true;
            }
            let name_len = br.u32([Val(0), Bits(4), BitsOffset(5, 16), BitsOffset(10, 48)]);
            br.skip(u64::from(name_len) * 8);
            f.restoration = Restoration::read(br, f.modular)?;
            br.extensions()?;
        }
        if f.frame_type == FrameType::Lf {
            let scale = 1u32 << (3 * f.lf_level);
            f.width = img.width.div_ceil(scale);
            f.height = img.height.div_ceil(scale);
            f.x0 = 0;
            f.y0 = 0;
        }
        br.check()?;
        crate::check_size(f.width.max(1), f.height.max(1))?;
        if f.width == 0 || f.height == 0 {
            return Err(ImageError::BadDimensions);
        }
        Ok(f)
    }

    /// Frame size in its own (downsampled by `upsampling`) pixels.
    pub(crate) fn coded_size(&self) -> (u32, u32) {
        (self.width.div_ceil(self.upsampling), self.height.div_ceil(self.upsampling))
    }

    pub(crate) fn groups(&self) -> (u32, u32) {
        let (w, h) = self.coded_size();
        (w.div_ceil(self.group_dim), h.div_ceil(self.group_dim))
    }

    pub(crate) fn lf_groups(&self) -> (u32, u32) {
        let (w, h) = self.coded_size();
        (w.div_ceil(self.group_dim * 8), h.div_ceil(self.group_dim * 8))
    }

    /// Whether this frame is shown (or composited into the next one).
    pub(crate) fn is_displayed(&self, animated: bool) -> bool {
        matches!(self.frame_type, FrameType::Regular | FrameType::SkipProgressive) && (self.is_last || (animated && self.duration > 0))
    }
}

/// The table of contents: byte ranges of the frame's sections, in logical
/// order, relative to the end of the TOC.
pub(crate) struct Toc {
    pub sections: Vec<(usize, usize)>,
    /// Single section holding everything.
    pub single: bool,
}

pub(crate) fn read_toc(br: &mut BitReader, f: &FrameHeader) -> Result<Toc> {
    let (gx, gy) = f.groups();
    let (lx, ly) = f.lf_groups();
    let num_groups = u64::from(gx) * u64::from(gy);
    let num_lf = u64::from(lx) * u64::from(ly);
    let single = num_groups == 1 && f.passes.num_passes == 1;
    let entries = if single { 1 } else { 2 + num_lf + num_groups * u64::from(f.passes.num_passes) };
    if entries > 1 << 22 {
        return Err(ImageError::Unsupported("JPEG XL: too many sections"));
    }
    let entries = entries as usize;
    // Each TOC size entry consumes at least 12 bits (2-bit selector + 10-bit
    // size), so reject truncated streams before allocating permutation/TOC vecs.
    if entries.saturating_mul(12) > br.remaining_bits() {
        return Err(ImageError::Truncated);
    }
    let permutation = if br.bit() {
        let h = super::entropy::Histograms::read(br, 8)?;
        let mut dec = h.decoder(br)?;
        let p = read_permutation(br, &mut dec, entries, 0)?;
        dec.check_final()?;
        Some(p)
    } else {
        None
    };
    br.zero_pad_to_byte();
    let mut sizes = Vec::with_capacity(entries);
    for _ in 0..entries {
        sizes.push(br.u32([Bits(10), BitsOffset(14, 1024), BitsOffset(22, 17408), BitsOffset(30, 4211712)]) as usize);
        if br.overrun() {
            return Err(ImageError::Truncated);
        }
    }
    br.zero_pad_to_byte();
    let mut offsets = Vec::with_capacity(entries);
    let mut at = 0usize;
    for &s in &sizes {
        offsets.push((at, s));
        at = at.saturating_add(s);
    }
    let sections = match permutation {
        Some(p) => p.iter().map(|&i| offsets[i as usize]).collect(),
        None => offsets,
    };
    Ok(Toc { sections, single })
}

/// A permutation of `size` elements coded as a Lehmer code (C.3.2), the
/// first `skip` left in place.
pub(crate) fn read_permutation(
    br: &mut BitReader,
    dec: &mut super::entropy::Decoder,
    size: usize,
    skip: usize,
) -> Result<Vec<u32>> {
    let ctx = |x: u32| -> usize { (32 - x.leading_zeros()).min(7) as usize };
    let end = dec.read(br, ctx(size as u32)) as usize;
    if end > size - skip.min(size) {
        return Err(invalid("JPEG XL: bad permutation size"));
    }
    let end = end + skip;
    let mut lehmer = vec![0u32; size];
    let mut last = 0u32;
    for (i, l) in lehmer.iter_mut().enumerate().take(end).skip(skip) {
        let v = dec.read(br, ctx(last));
        if v as usize >= size - i {
            return Err(invalid("JPEG XL: bad Lehmer code"));
        }
        *l = v;
        last = v;
        if br.overrun() {
            return Err(ImageError::Truncated);
        }
    }
    // Decode the Lehmer code with a Fenwick tree over the unused values.
    let mut tree = vec![0i32; size + 1];
    for i in 1..=size {
        tree[i] += 1;
        let j = i + i.isolate_lowest_one();
        if j <= size {
            tree[j] += tree[i];
        }
    }
    let log = usize::BITS - size.leading_zeros();
    let mut out = Vec::with_capacity(size);
    for &l in &lehmer {
        // Find the (l+1)-th unused value.
        let mut k = l as i32 + 1;
        let mut pos = 0usize;
        for b in (0..log).rev() {
            let next = pos + (1 << b);
            if next <= size && tree[next] < k {
                pos = next;
                k -= tree[next];
            }
        }
        out.push(pos as u32);
        let mut i = pos + 1;
        while i <= size {
            tree[i] -= 1;
            i += i.isolate_lowest_one();
        }
    }
    Ok(out)
}
