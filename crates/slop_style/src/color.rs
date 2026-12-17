//! CSS Color 4 and 5 colour functions: rgb(), hsl(), hwb(), lab(), lch(),
//! oklab(), oklch(), color() with its predefined spaces, color-mix() in any
//! space with hue interpolation, and relative colours (`rgb(from x r g b)`).
//!
//! Colours are converted through CIE XYZ (D65) with the matrices of the
//! CSS Color 4 sample code; results are clipped to sRGB.

use crate::values::{Color, Scalar, non_ws, scalar};
use slop_css::{ComponentValue as CV, Token};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Space {
    Srgb,
    SrgbLinear,
    DisplayP3,
    DisplayP3Linear,
    A98,
    ProPhoto,
    Rec2020,
    XyzD65,
    XyzD50,
    Lab,
    Lch,
    Oklab,
    Oklch,
    /// h (degrees), s and l (0..100)
    Hsl,
    /// h (degrees), w and b (0..100)
    Hwb,
}

impl Space {
    pub fn from_name(name: &str) -> Option<Space> {
        Some(match name.to_ascii_lowercase().as_str() {
            "srgb" => Space::Srgb,
            "srgb-linear" => Space::SrgbLinear,
            "display-p3" => Space::DisplayP3,
            "display-p3-linear" => Space::DisplayP3Linear,
            "a98-rgb" => Space::A98,
            "prophoto-rgb" => Space::ProPhoto,
            "rec2020" => Space::Rec2020,
            "xyz" | "xyz-d65" => Space::XyzD65,
            "xyz-d50" => Space::XyzD50,
            "lab" => Space::Lab,
            "lch" => Space::Lch,
            "oklab" => Space::Oklab,
            "oklch" => Space::Oklch,
            "hsl" => Space::Hsl,
            "hwb" => Space::Hwb,
            _ => return None,
        })
    }

    /// Which channel is a hue, for polar spaces.
    pub fn hue_index(self) -> Option<usize> {
        match self {
            Space::Hsl | Space::Hwb => Some(0),
            Space::Lch | Space::Oklch => Some(2),
            _ => None,
        }
    }
}

type M = [[f64; 3]; 3];

fn mul(m: &M, v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

const SRGB_TO_XYZ: M = [
    [0.41239079926595934, 0.357584339383878, 0.1804807884018343],
    [0.21263900587151027, 0.715168678767756, 0.07219231536073371],
    [0.01933081871559182, 0.11919477979462598, 0.9505321522496607],
];
const XYZ_TO_SRGB: M = [
    [3.2409699419045226, -1.537383177570094, -0.4986107602930034],
    [-0.9692436362808796, 1.8759675015077202, 0.04155505740717559],
    [0.05563007969699366, -0.20397695888897652, 1.0569715142428786],
];
const P3_TO_XYZ: M = [
    [0.4865709486482162, 0.26566769316909306, 0.1982172852343625],
    [0.2289745640697488, 0.6917385218365064, 0.079286914093745],
    [0.0, 0.04511338185890264, 1.043944368900976],
];
const XYZ_TO_P3: M = [
    [2.493496911941425, -0.9313836179191239, -0.40271078445071684],
    [-0.8294889695615747, 1.7626640603183463, 0.023624685841943577],
    [0.03584583024378447, -0.07617238926804182, 0.9568845240076872],
];
const A98_TO_XYZ: M = [
    [0.5766690429101305, 0.1855582379065463, 0.1882286462349947],
    [0.29734497525053605, 0.6273635662554661, 0.07529145849399788],
    [0.02703136138641234, 0.07068885253582723, 0.9913375368376388],
];
const XYZ_TO_A98: M = [
    [2.0415879038107465, -0.5650069742788596, -0.34473135077832956],
    [-0.9692436362808795, 1.8759675015077202, 0.04155505740717557],
    [0.013444280632031142, -0.11836239223101838, 1.0151749943912054],
];
const REC2020_TO_XYZ: M = [
    [0.6369580483012914, 0.14461690358620832, 0.1688809751641721],
    [0.2627002120112671, 0.6779980715188708, 0.05930171646986196],
    [0.0, 0.028072693049087428, 1.060985057710791],
];
const XYZ_TO_REC2020: M = [
    [1.7166511879712674, -0.35567078377639233, -0.25336628137365974],
    [-0.6666843518324892, 1.6164812366349395, 0.01576854581391113],
    [0.017639857445310783, -0.042770613257808524, 0.9421031212354738],
];
const PROPHOTO_TO_XYZ_D50: M = [
    [0.7977666449006423, 0.13518129740053308, 0.0313477341283922],
    [0.2880748288194013, 0.711835234241873, 0.00008993693872564],
    [0.0, 0.0, 0.8251046025104602],
];
const XYZ_D50_TO_PROPHOTO: M = [
    [1.3457868816471583, -0.25557208737979464, -0.05110186497554526],
    [-0.5446307051249019, 1.5082477428451468, 0.02052744743642139],
    [0.0, 0.0, 1.2119675456389452],
];
const D65_TO_D50: M = [
    [1.0479298208405488, 0.022946793341019088, -0.05019222954313557],
    [0.029627815688159344, 0.990434484573249, -0.01707382502938514],
    [-0.009243058152591178, 0.015055144896577895, 0.7518742899580008],
];
const D50_TO_D65: M = [
    [0.9554734527042182, -0.023098536874261423, 0.0632593086610217],
    [-0.028369706963208136, 1.0099954580058226, 0.021041398966943008],
    [0.012314001688319899, -0.020507696433477912, 1.3303659366080753],
];
const XYZ_TO_LMS: M = [
    [0.8190224432164317, 0.3619062562801222, -0.1288737826121641],
    [0.0329836671980270, 0.9292868468965546, 0.0361446681699984],
    [0.0481771995660462, 0.2642395249442277, 0.6335478258136936],
];
const LMS_TO_OKLAB: M = [
    [0.2104542683093140, 0.7936177747023054, -0.0040720430116193],
    [1.9779985324311686, -2.4285922420485800, 0.4505937096174110],
    [0.0259040424655477, 0.7827717124575296, -0.8086757549230774],
];
const OKLAB_TO_LMS: M = [
    [1.0, 0.3963377773761749, 0.2158037573099136],
    [1.0, -0.1055613458156586, -0.0638541728258133],
    [1.0, -0.0894841775298119, -1.2914855480194092],
];
const LMS_TO_XYZ: M = [
    [1.2268798733741562, -0.5578149965554817, 0.2813910501772160],
    [-0.0405757626243136, 1.1122868293970596, -0.0717110666615170],
    [-0.0763729497467214, -0.4214933239627916, 1.5869240244272422],
];
const D50_WHITE: [f64; 3] = [0.3457 / 0.3585, 1.0, (1.0 - 0.3457 - 0.3585) / 0.3585];

fn each(v: [f64; 3], f: impl Fn(f64) -> f64) -> [f64; 3] {
    [f(v[0]), f(v[1]), f(v[2])]
}

fn srgb_to_lin(c: f64) -> f64 {
    let a = c.abs();
    if a <= 0.04045 { c / 12.92 } else { c.signum() * ((a + 0.055) / 1.055).powf(2.4) }
}

fn lin_to_srgb(c: f64) -> f64 {
    let a = c.abs();
    if a <= 0.0031308 { c * 12.92 } else { c.signum() * (1.055 * a.powf(1.0 / 2.4) - 0.055) }
}


/// Missing lightness and chroma as 0; the hue is handled by `polar_to_rect`.
fn each_keep_hue(c: [f64; 3]) -> [f64; 3] {
    [nz(c[0]), nz(c[1]), c[2]]
}

fn polar_to_rect(c: [f64; 3]) -> [f64; 3] {
    let h = nz(c[2]).to_radians();
    [c[0], c[1] * h.cos(), c[1] * h.sin()]
}

fn rect_to_polar(c: [f64; 3], epsilon: f64) -> [f64; 3] {
    let chroma = (c[1] * c[1] + c[2] * c[2]).sqrt();
    // An achromatic colour has a powerless (missing) hue.
    let h = if chroma <= epsilon { f64::NAN } else { c[2].atan2(c[1]).to_degrees().rem_euclid(360.0) };
    let chroma = if chroma <= epsilon { 0.0 } else { chroma };
    [c[0], chroma, h]
}

/// A missing (`none`) channel is NaN; it counts as zero in conversions.
fn nz(v: f64) -> f64 {
    if v.is_nan() { 0.0 } else { v }
}

fn hsl_to_srgb(c: [f64; 3]) -> [f64; 3] {
    let (h, s, l) = (nz(c[0]).rem_euclid(360.0), nz(c[1]) / 100.0, nz(c[2]) / 100.0);
    let f = |n: f64| {
        let k = (n + h / 30.0).rem_euclid(12.0);
        let a = s * l.min(1.0 - l);
        l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    };
    [f(0.0), f(8.0), f(4.0)]
}

fn srgb_to_hsl(c: [f64; 3]) -> [f64; 3] {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    let l = (max + min) / 2.0;
    let d = max - min;
    let (mut h, mut s) = (f64::NAN, 0.0);
    // Conversions leave noise around 1e-8 on a gray; its hue is powerless.
    if d.abs() > 1e-6 {
        s = if l.abs() < 1e-12 || (l - 1.0).abs() < 1e-12 { 0.0 } else { (max - l) / l.min(1.0 - l) };
        h = if max == c[0] {
            (c[1] - c[2]) / d + if c[1] < c[2] { 6.0 } else { 0.0 }
        } else if max == c[1] {
            (c[2] - c[0]) / d + 2.0
        } else {
            (c[0] - c[1]) / d + 4.0
        } * 60.0;
    }
    if s < 0.0 {
        h += 180.0;
        s = s.abs();
    }
    if s.abs() <= 1e-5 {
        h = f64::NAN;
        s = 0.0;
    }
    [h.rem_euclid(360.0), s * 100.0, l * 100.0]
}

fn hwb_to_srgb(c: [f64; 3]) -> [f64; 3] {
    let (w, b) = (nz(c[1]) / 100.0, nz(c[2]) / 100.0);
    if w + b >= 1.0 - 1e-5 {
        let gray = w / (w + b);
        return [gray; 3];
    }
    each(hsl_to_srgb([c[0], 100.0, 50.0]), |v| v * (1.0 - w - b) + w)
}

fn srgb_to_hwb(c: [f64; 3]) -> [f64; 3] {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    let d = max - min;
    let w = min;
    let b = 1.0 - max;
    // HWB hue does NOT flip by 180° for out-of-gamut colors (unlike HSL's
    // negative saturation sign flip).
    let h = if d.abs() <= 1e-6 || w + b >= 1.0 - 1e-5 {
        f64::NAN
    } else {
        let raw = if max == c[0] {
            (c[1] - c[2]) / d + if c[1] < c[2] { 6.0 } else { 0.0 }
        } else if max == c[1] {
            (c[2] - c[0]) / d + 2.0
        } else {
            (c[0] - c[1]) / d + 4.0
        } * 60.0;
        raw.rem_euclid(360.0)
    };
    [h, w * 100.0, b * 100.0]
}

fn lab_to_xyz_d50(c: [f64; 3]) -> [f64; 3] {
    let (k, e) = (24389.0 / 27.0, 216.0 / 24389.0);
    let f1 = (nz(c[0]) + 16.0) / 116.0;
    let f0 = nz(c[1]) / 500.0 + f1;
    let f2 = f1 - nz(c[2]) / 200.0;
    let x = if f0.powi(3) > e { f0.powi(3) } else { (116.0 * f0 - 16.0) / k };
    let y = if nz(c[0]) > k * e { f1.powi(3) } else { nz(c[0]) / k };
    let z = if f2.powi(3) > e { f2.powi(3) } else { (116.0 * f2 - 16.0) / k };
    [x * D50_WHITE[0], y * D50_WHITE[1], z * D50_WHITE[2]]
}

fn xyz_d50_to_lab(c: [f64; 3]) -> [f64; 3] {
    let (k, e) = (24389.0 / 27.0, 216.0 / 24389.0);
    let f = |v: f64| if v > e { v.cbrt() } else { (k * v + 16.0) / 116.0 };
    let (f0, f1, f2) = (f(c[0] / D50_WHITE[0]), f(c[1] / D50_WHITE[1]), f(c[2] / D50_WHITE[2]));
    [116.0 * f1 - 16.0, 500.0 * (f0 - f1), 200.0 * (f1 - f2)]
}

/// Channels of `space` to CIE XYZ (D65).
pub fn to_xyz(space: Space, c: [f64; 3]) -> [f64; 3] {
    let c0 = each(c, nz);
    match space {
        Space::Srgb => mul(&SRGB_TO_XYZ, each(c0, srgb_to_lin)),
        Space::SrgbLinear => mul(&SRGB_TO_XYZ, c0),
        Space::DisplayP3 => mul(&P3_TO_XYZ, each(c0, srgb_to_lin)),
        Space::DisplayP3Linear => mul(&P3_TO_XYZ, c0),
        Space::A98 => mul(&A98_TO_XYZ, each(c0, |v| v.signum() * v.abs().powf(563.0 / 256.0))),
        Space::Rec2020 => mul(
            &REC2020_TO_XYZ,
            // A pure 2.4 gamma (CSS Color 4, as revised).
            each(c0, |v| v.signum() * v.abs().powf(2.4)),
        ),
        Space::ProPhoto => {
            let lin = each(c0, |v| {
                let a = v.abs();
                v.signum() * if a <= 16.0 / 512.0 { a / 16.0 } else { a.powf(1.8) }
            });
            mul(&D50_TO_D65, mul(&PROPHOTO_TO_XYZ_D50, lin))
        }
        Space::XyzD65 => c0,
        Space::XyzD50 => mul(&D50_TO_D65, c0),
        Space::Lab => mul(&D50_TO_D65, lab_to_xyz_d50(c0)),
        Space::Lch => to_xyz(Space::Lab, polar_to_rect(c)),
        Space::Oklab => mul(&LMS_TO_XYZ, each(mul(&OKLAB_TO_LMS, c0), |v| v * v * v)),
        Space::Oklch => to_xyz(Space::Oklab, polar_to_rect(c)),
        Space::Hsl => to_xyz(Space::Srgb, hsl_to_srgb(c)),
        Space::Hwb => to_xyz(Space::Srgb, hwb_to_srgb(c)),
    }
}

/// CIE XYZ (D65) to channels of `space`.
pub fn from_xyz(space: Space, xyz: [f64; 3]) -> [f64; 3] {
    match space {
        Space::Srgb => each(mul(&XYZ_TO_SRGB, xyz), lin_to_srgb),
        Space::SrgbLinear => mul(&XYZ_TO_SRGB, xyz),
        Space::DisplayP3 => each(mul(&XYZ_TO_P3, xyz), lin_to_srgb),
        Space::DisplayP3Linear => mul(&XYZ_TO_P3, xyz),
        Space::A98 => each(mul(&XYZ_TO_A98, xyz), |v| v.signum() * v.abs().powf(256.0 / 563.0)),
        Space::Rec2020 => each(mul(&XYZ_TO_REC2020, xyz), |v| v.signum() * v.abs().powf(1.0 / 2.4)),
        Space::ProPhoto => each(mul(&XYZ_D50_TO_PROPHOTO, mul(&D65_TO_D50, xyz)), |v| {
            let a = v.abs();
            v.signum() * if a >= 1.0 / 512.0 { a.powf(1.0 / 1.8) } else { 16.0 * a }
        }),
        Space::XyzD65 => xyz,
        Space::XyzD50 => mul(&D65_TO_D50, xyz),
        Space::Lab => xyz_d50_to_lab(mul(&D65_TO_D50, xyz)),
        Space::Lch => rect_to_polar(from_xyz(Space::Lab, xyz), 0.0015),
        Space::Oklab => mul(&LMS_TO_OKLAB, each(mul(&XYZ_TO_LMS, xyz), f64::cbrt)),
        Space::Oklch => rect_to_polar(from_xyz(Space::Oklab, xyz), 0.000004),
        Space::Hsl => srgb_to_hsl(from_xyz(Space::Srgb, xyz)),
        Space::Hwb => srgb_to_hwb(from_xyz(Space::Srgb, xyz)),
    }
}

pub fn convert(from: Space, to: Space, c: [f64; 3]) -> [f64; 3] {
    if from == to {
        return c;
    }
    // Direct paths that avoid XYZ round-off for the common cases.
    match (from, to) {
        (Space::Srgb, Space::Hsl) => srgb_to_hsl(each(c, nz)),
        (Space::Srgb, Space::Hwb) => srgb_to_hwb(each(c, nz)),
        (Space::Hsl, Space::Srgb) => hsl_to_srgb(c),
        (Space::Hwb, Space::Srgb) => hwb_to_srgb(c),
        // Rectangular and polar forms of one space, without the trip
        // through XYZ that loses colours far out of gamut.
        (Space::Lab, Space::Lch) => rect_to_polar(each(c, nz), 0.0015),
        (Space::Oklab, Space::Oklch) => rect_to_polar(each(c, nz), 0.000004),
        (Space::Lch, Space::Lab) | (Space::Oklch, Space::Oklab) => polar_to_rect(each_keep_hue(c)),
        _ => from_xyz(to, to_xyz(from, c)),
    }
}

fn to_u8(v: f64) -> u8 {
    // A hair of slack so that 0.5 * 255 computed as 127.49999... rounds up.
    (v * 255.0 + 1e-9).round().clamp(0.0, 255.0) as u8
}

/// Map an out-of-gamut OKLab colour into sRGB by reducing OKLCH chroma at
/// constant lightness and hue (CSS Color 4 §13.2).
fn gamut_map_srgb(oklab: [f64; 3]) -> [f64; 3] {
    let [l, a, b] = oklab;
    if l >= 1.0 {
        return [1.0, 1.0, 1.0];
    }
    if l <= 0.0 {
        return [0.0, 0.0, 0.0];
    }
    let oklab_to_lin = |lab: [f64; 3]| mul(&XYZ_TO_SRGB, mul(&LMS_TO_XYZ, each(mul(&OKLAB_TO_LMS, lab), |v| v * v * v)));
    let in_gamut_lin = |lin: [f64; 3]| {
        lin[0] >= -1e-6 && lin[0] <= 1.0 + 1e-6
            && lin[1] >= -1e-6 && lin[1] <= 1.0 + 1e-6
            && lin[2] >= -1e-6 && lin[2] <= 1.0 + 1e-6
    };
    let lin0 = oklab_to_lin(oklab);
    if in_gamut_lin(lin0) {
        return each(lin0, |v| lin_to_srgb(v.clamp(0.0, 1.0)));
    }
    let chroma = a.hypot(b);
    if chroma <= 1e-9 {
        return each(lin0, |v| lin_to_srgb(v.clamp(0.0, 1.0)));
    }
    let (cos_h, sin_h) = (a / chroma, b / chroma);
    let (mut lo, mut hi) = (0.0, chroma);
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        if in_gamut_lin(oklab_to_lin([l, mid * cos_h, mid * sin_h])) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    each(oklab_to_lin([l, lo * cos_h, lo * sin_h]), |v| lin_to_srgb(v.clamp(0.0, 1.0)))
}

fn finish(space: Space, c: [f64; 3], alpha: f64) -> Color {
    let rgb = convert(space, Space::Srgb, c).map(nz);
    let mapped = if rgb[0] >= -1e-6 && rgb[0] <= 1.0 + 1e-6
        && rgb[1] >= -1e-6 && rgb[1] <= 1.0 + 1e-6
        && rgb[2] >= -1e-6 && rgb[2] <= 1.0 + 1e-6
    {
        rgb
    } else {
        gamut_map_srgb(convert(space, Space::Oklab, c).map(nz))
    };
    Color { r: to_u8(mapped[0]), g: to_u8(mapped[1]), b: to_u8(mapped[2]), a: to_u8(nz(alpha).clamp(0.0, 1.0)) }
}

fn color_to_srgb(c: Color) -> [f64; 3] {
    [c.r as f64 / 255.0, c.g as f64 / 255.0, c.b as f64 / 255.0]
}

/// A colour in its own space, at full precision: what CSS Color 4 §15
/// serializes. A missing (`none`) channel or alpha is NaN.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rich {
    pub space: Space,
    pub c: [f64; 3],
    pub alpha: f64,
}

impl Rich {
    pub fn from_color(c: Color) -> Rich {
        Rich { space: Space::Srgb, c: color_to_srgb(c), alpha: c.a as f64 / 255.0 }
    }

    pub fn to_color(self) -> Color {
        finish(self.space, self.c, self.alpha)
    }

    /// The colour in another space. Powerless components become missing before
    /// conversion, and missing channels stay missing in analogous channels of
    /// the new space (CSS Color 4 §4.4 / §4.4.1 / §12.2).
    pub fn to_space(self, to: Space) -> Rich {
        if self.space == to {
            return self;
        }
        let mut src = self.c;
        // Apply CSS Color 4 §4.4 powerless thresholds in the source space
        // before conversion so near-achromatic colors convert as exact gray.
        // Use f32-widened thresholds because CSS numeric tokens are f32.
        const HSL_EPS: f64 = 0.001_f32 as f64 + 1e-12;
        const LCH_EPS: f64 = 0.0015_f32 as f64 + 1e-12;
        const OKLCH_EPS: f64 = 0.000004_f32 as f64 + 1e-12;
        match self.space {
            Space::Hsl => {
                if src[1].is_nan() || src[1].abs() <= HSL_EPS {
                    src[0] = f64::NAN;
                    if !src[1].is_nan() {
                        src[1] = 0.0;
                    }
                }
            }
            Space::Hwb => {
                if nz(src[1]) + nz(src[2]) >= 100.0 - HSL_EPS {
                    src[0] = f64::NAN;
                }
            }
            Space::Lch => {
                if src[1].is_nan() || src[1] <= LCH_EPS {
                    src[2] = f64::NAN;
                    if !src[1].is_nan() {
                        src[1] = 0.0;
                    }
                }
            }
            Space::Oklch => {
                if src[1].is_nan() || src[1] <= OKLCH_EPS {
                    src[2] = f64::NAN;
                    if !src[1].is_nan() {
                        src[1] = 0.0;
                    }
                }
            }
            Space::Lab => {
                if !src[1].is_nan() && !src[2].is_nan() && src[1].hypot(src[2]) <= LCH_EPS {
                    src[1] = 0.0;
                    src[2] = 0.0;
                }
            }
            Space::Oklab => {
                if !src[1].is_nan() && !src[2].is_nan() && src[1].hypot(src[2]) <= OKLCH_EPS {
                    src[1] = 0.0;
                    src[2] = 0.0;
                }
            }
            _ => {}
        }
        let mut c = convert(self.space, to, src);
        // Carry forward analogous missing components.
        if src.iter().all(|v| v.is_nan()) {
            c = [f64::NAN; 3];
        } else {
            for i in 0..3 {
                if src[i].is_nan() {
                    if let Some(j) = (0..3).find(|&j| category(to, j).is_some() && category(to, j) == category(self.space, i)) {
                        c[j] = f64::NAN;
                    }
                }
            }
            // Both opponent channels missing in Lab/Oklab carries forward as
            // missing colorfulness (C/S) and powerless hue in polar spaces.
            if matches!(self.space, Space::Lab | Space::Oklab) && src[1].is_nan() && src[2].is_nan() {
                if let Some(j) = (0..3).find(|&j| category(to, j) == Some(Cat::Colorful)) {
                    c[j] = f64::NAN;
                }
                if let Some(h) = to.hue_index() {
                    c[h] = f64::NAN;
                }
            }
            // Both C and H missing in Lch/Oklch carries forward as missing (a, b) in Lab/Oklab.
            if matches!(self.space, Space::Lch | Space::Oklch) && src[1].is_nan() && src[2].is_nan()
                && matches!(to, Space::Lab | Space::Oklab)
            {
                c[1] = f64::NAN;
                c[2] = f64::NAN;
            }
            // Both w and b missing in HWB carries forward to (s, l) in HSL and (l, c) in LCH/OKLCH, and vice versa.
            if self.space == Space::Hwb && src[1].is_nan() && src[2].is_nan() {
                if to == Space::Hsl {
                    c[1] = f64::NAN;
                    c[2] = f64::NAN;
                } else if matches!(to, Space::Lch | Space::Oklch) {
                    c[0] = f64::NAN;
                    c[1] = f64::NAN;
                }
            }
            if self.space == Space::Hsl && to == Space::Hwb && src[1].is_nan() && src[2].is_nan() {
                c[1] = f64::NAN;
                c[2] = f64::NAN;
            }
        }
        Rich { space: to, c, alpha: self.alpha }
    }
}

/// The analogous-component groups of CSS Color 4 §4.4.1.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cat {
    Red,
    Green,
    Blue,
    Light,
    Colorful,
    Hue,
    OppA,
    OppB,
}

fn category(s: Space, i: usize) -> Option<Cat> {
    use Cat::*;
    let list: [Option<Cat>; 3] = match s {
        Space::Lab | Space::Oklab => [Some(Light), Some(OppA), Some(OppB)],
        Space::Lch | Space::Oklch => [Some(Light), Some(Colorful), Some(Hue)],
        Space::Hsl => [Some(Hue), Some(Colorful), Some(Light)],
        Space::Hwb => [Some(Hue), None, None],
        _ => [Some(Red), Some(Green), Some(Blue)],
    };
    list[i]
}

/// The name a space has in `color()` or `color-mix(in …)`.
pub fn space_name(s: Space) -> &'static str {
    match s {
        Space::Srgb => "srgb",
        Space::SrgbLinear => "srgb-linear",
        Space::DisplayP3 => "display-p3",
        Space::DisplayP3Linear => "display-p3-linear",
        Space::A98 => "a98-rgb",
        Space::ProPhoto => "prophoto-rgb",
        Space::Rec2020 => "rec2020",
        Space::XyzD65 => "xyz-d65",
        Space::XyzD50 => "xyz-d50",
        Space::Lab => "lab",
        Space::Lch => "lch",
        Space::Oklab => "oklab",
        Space::Oklch => "oklch",
        Space::Hsl => "hsl",
        Space::Hwb => "hwb",
    }
}

/// A channel value as CSS Color 4 §15 writes it: up to six decimals,
/// `none` for a missing one.
pub fn fmt_channel(n: f64) -> String {
    if n.is_nan() {
        return "none".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "calc(infinity)".into() } else { "calc(-infinity)".into() };
    }
    // Six significant digits (at most six decimals): what a value read
    // back through a 32-bit float keeps, so serializations round-trip.
    let digits = if n.abs() >= 1.0 { n.abs().log10().floor() as i32 + 1 } else { 0 };
    let scale = 10f64.powi((6 - digits).clamp(0, 6));
    let r = (n * scale).round() / scale;
    let r = if r == 0.0 { 0.0 } else { r };
    if r == r.trunc() && r.abs() < 1e15 {
        format!("{}", r as i64)
    } else {
        let s = format!("{r:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// The serialization of a colour in its own space (CSS Color 4 §15.2-15.5):
/// `lab()`, `lch()`, `oklab()`, `oklch()`, `color()`, or `hsl()`/`hwb()`
/// (used only while a channel is missing).
pub fn to_css(r: Rich) -> String {
    let mut c = r.c;
    if let Some(h) = r.space.hue_index() {
        if !c[h].is_nan() && c[h].is_finite() {
            c[h] = c[h].rem_euclid(360.0);
            if fmt_channel(c[h]) == "360" {
                c[h] = 0.0;
            }
        }
    }
    let alpha = if r.alpha.is_nan() {
        " / none".to_string()
    } else if r.alpha >= 1.0 {
        String::new()
    } else {
        format!(" / {}", fmt_channel(r.alpha.max(0.0)))
    };
    let [a, b, d] = c.map(fmt_channel);
    match r.space {
        Space::Lab | Space::Lch | Space::Oklab | Space::Oklch => format!("{}({a} {b} {d}{alpha})", space_name(r.space)),
        Space::Hsl | Space::Hwb => {
            let pct = |v: f64, s: String| if v.is_nan() { s } else { format!("{s}%") };
            format!("{}({a} {} {}{alpha})", space_name(r.space), pct(c[1], b), pct(c[2], d))
        }
        _ => format!("color({} {a} {b} {d}{alpha})", space_name(r.space)),
    }
}

/// Computed serialization of a `Rich` colour: `hsl()`/`hwb()` keep their form
/// only while a channel or alpha is missing; otherwise they serialize as
/// `color(srgb …)` (CSS Color 4 §15).
pub fn to_css_computed(r: Rich) -> String {
    match r.space {
        Space::Hsl | Space::Hwb if r.alpha.is_nan() || r.c.iter().any(|c| c.is_nan()) => to_css(r),
        Space::Hsl | Space::Hwb => to_css(r.to_space(Space::Srgb)),
        _ => to_css(r),
    }
}

/// Resolution context for parsing CSS Color 4/5 colours (length/container
/// context, full-precision `currentcolor`, and light/dark colour scheme).
pub struct ColorCtx<'a> {
    pub ctx: &'a crate::values::Ctx,
    pub current: Rich,
    pub dark: bool,
    pub accent: Option<Rich>,
}

/// Any colour as a `Rich` one; `currentcolor` is `current`.
pub fn parse_rich(v: &CV, current: Color) -> Option<Rich> {
    let cctx = ColorCtx { ctx: &crate::values::NO_CTX, current: Rich::from_color(current), dark: false, accent: None };
    parse_rich_ctx(v, &cctx)
}

/// Any colour as a `Rich` one using full resolution context.
pub fn parse_rich_ctx(v: &CV, cctx: &ColorCtx<'_>) -> Option<Rich> {
    match v {
        CV::Token(Token::Ident(name)) => {
            let name = name.to_ascii_lowercase();
            match name.as_str() {
                "currentcolor" => Some(cctx.current),
                "transparent" => Some(Rich::from_color(Color::TRANSPARENT)),
                "accentcolor" => Some(cctx.accent.unwrap_or_else(|| {
                    Rich::from_color(crate::values::named_color_for_scheme("accentcolor", cctx.dark).unwrap_or(Color::rgb(0x00, 0x60, 0xdf)))
                })),
                "accentcolortext" => Some(match cctx.accent {
                    Some(acc) => contrast(acc),
                    None => Rich::from_color(crate::values::named_color_for_scheme("accentcolortext", cctx.dark).unwrap_or(Color::WHITE)),
                }),
                _ => crate::values::named_color_for_scheme(&name, cctx.dark).map(Rich::from_color),
            }
        }
        CV::Token(Token::Hash(hex, _)) => crate::values::parse_hex(hex).map(Rich::from_color),
        CV::Function { name, values } => match name.to_ascii_lowercase().as_str() {
            "light-dark" => {
                let mut parts = values.split(|v| *v == CV::Token(Token::Comma));
                let first = parts.next()?;
                let second = parts.next()?;
                if parts.next().is_some() {
                    return None;
                }
                let a = match non_ws(first).as_slice() {
                    [one] => parse_rich_ctx(one, cctx)?,
                    _ => return None,
                };
                let b = match non_ws(second).as_slice() {
                    [one] => parse_rich_ctx(one, cctx)?,
                    _ => return None,
                };
                Some(if cctx.dark { b } else { a })
            }
            "color-mix" => rich_mix_ctx(values, cctx),
            "color-layers" => rich_color_layers_ctx(values, cctx),
            "contrast-color" => match non_ws(values).as_slice() {
                [one] => parse_rich_ctx(one, cctx).map(contrast),
                _ => None,
            },
            "alpha" => rich_alpha_ctx(values, cctx),
            n => rich_function_ctx(n, values, cctx),
        },
        _ => None,
    }
}

/// Blend modes for `color-layers()` (CSS Color 6 / Compositing & Blending 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "normal" => Self::Normal,
            "multiply" => Self::Multiply,
            "screen" => Self::Screen,
            "overlay" => Self::Overlay,
            "darken" => Self::Darken,
            "lighten" => Self::Lighten,
            "color-dodge" => Self::ColorDodge,
            "color-burn" => Self::ColorBurn,
            "hard-light" => Self::HardLight,
            "soft-light" => Self::SoftLight,
            "difference" => Self::Difference,
            "exclusion" => Self::Exclusion,
            "hue" => Self::Hue,
            "saturation" => Self::Saturation,
            "color" => Self::Color,
            "luminosity" => Self::Luminosity,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Multiply => "multiply",
            Self::Screen => "screen",
            Self::Overlay => "overlay",
            Self::Darken => "darken",
            Self::Lighten => "lighten",
            Self::ColorDodge => "color-dodge",
            Self::ColorBurn => "color-burn",
            Self::HardLight => "hard-light",
            Self::SoftLight => "soft-light",
            Self::Difference => "difference",
            Self::Exclusion => "exclusion",
            Self::Hue => "hue",
            Self::Saturation => "saturation",
            Self::Color => "color",
            Self::Luminosity => "luminosity",
        }
    }
}

/// Parsed structure of `color-layers([<blend-mode>,]? <color>#)`.
pub struct ColorLayersParts<'a> {
    pub blend_mode: BlendMode,
    pub layers: Vec<&'a CV>,
}

/// Split `color-layers([<blend-mode>,]? <color>#)` into blend mode and layer items.
pub fn color_layers_parts(values: &[CV]) -> Option<ColorLayersParts<'_>> {
    let mut layers: Vec<&CV> = Vec::new();
    for seg in values.split(|v| *v == CV::Token(Token::Comma)) {
        let items = non_ws(seg);
        if items.len() != 1 {
            return None;
        }
        layers.push(items[0]);
    }
    if layers.is_empty() {
        return None;
    }
    let blend_mode = if let Some(mode) = layers[0].ident().and_then(BlendMode::from_name) {
        layers.remove(0);
        if layers.is_empty() {
            return None;
        }
        mode
    } else {
        BlendMode::Normal
    };
    Some(ColorLayersParts { blend_mode, layers })
}

fn blend_channel(mode: BlendMode, cb: f64, cs: f64) -> f64 {
    match mode {
        BlendMode::Normal => cs,
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => cb + cs - cb * cs,
        BlendMode::Overlay => blend_channel(BlendMode::HardLight, cs, cb),
        BlendMode::Darken => cb.min(cs),
        BlendMode::Lighten => cb.max(cs),
        BlendMode::ColorDodge => {
            if cb <= 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        BlendMode::HardLight => {
            if cs <= 0.5 {
                cb * (2.0 * cs)
            } else {
                let s = 2.0 * cs - 1.0;
                cb + s - cb * s
            }
        }
        BlendMode::SoftLight => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 {
                    ((16.0 * cb - 12.0) * cb + 4.0) * cb
                } else {
                    cb.sqrt()
                };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        BlendMode::Difference => (cb - cs).abs(),
        BlendMode::Exclusion => cb + cs - 2.0 * cb * cs,
        _ => cs,
    }
}

fn blend_lum(c: [f64; 3]) -> f64 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn blend_clip(mut c: [f64; 3]) -> [f64; 3] {
    let l = blend_lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    if n < 0.0 && (l - n).abs() > 1e-12 {
        for v in &mut c {
            *v = l + ((*v - l) * l) / (l - n);
        }
    }
    if x > 1.0 && (x - l).abs() > 1e-12 {
        for v in &mut c {
            *v = l + ((*v - l) * (1.0 - l)) / (x - l);
        }
    }
    c
}

fn blend_set_lum(c: [f64; 3], l: f64) -> [f64; 3] {
    let d = l - blend_lum(c);
    blend_clip([c[0] + d, c[1] + d, c[2] + d])
}

fn blend_sat(c: [f64; 3]) -> f64 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn blend_set_sat(c: [f64; 3], s: f64) -> [f64; 3] {
    let mut idx = [0usize, 1, 2];
    idx.sort_by(|&a, &b| c[a].total_cmp(&c[b]));
    let (lo, mid, hi) = (idx[0], idx[1], idx[2]);
    let mut out = [0.0; 3];
    if c[hi] > c[lo] {
        out[mid] = ((c[mid] - c[lo]) * s) / (c[hi] - c[lo]);
        out[hi] = s;
    }
    out
}

fn blend_rgb(mode: BlendMode, cb: [f64; 3], cs: [f64; 3]) -> [f64; 3] {
    match mode {
        BlendMode::Hue => blend_set_lum(blend_set_sat(cs, blend_sat(cb)), blend_lum(cb)),
        BlendMode::Saturation => blend_set_lum(blend_set_sat(cb, blend_sat(cs)), blend_lum(cb)),
        BlendMode::Color => blend_set_lum(cs, blend_lum(cb)),
        BlendMode::Luminosity => blend_set_lum(cb, blend_lum(cs)),
        _ => [
            blend_channel(mode, cb[0], cs[0]),
            blend_channel(mode, cb[1], cs[1]),
            blend_channel(mode, cb[2], cs[2]),
        ],
    }
}

/// `color-layers([<blend-mode>,]? <color>#)` (CSS Color 6): composites layers
/// top-to-bottom (first layer on top, last layer on bottom).
fn rich_color_layers_ctx(values: &[CV], cctx: &ColorCtx<'_>) -> Option<Rich> {
    let parts = color_layers_parts(values)?;
    let mut parsed = Vec::with_capacity(parts.layers.len());
    for layer in parts.layers {
        parsed.push(parse_rich_ctx(layer, cctx)?);
    }
    if parsed.len() == 1 {
        return Some(parsed[0]);
    }
    let bottom = parsed[parsed.len() - 1].to_space(Space::Srgb);
    let mut cb = bottom.c.map(nz);
    let mut ab = nz(bottom.alpha).clamp(0.0, 1.0);
    for layer in parsed[..parsed.len() - 1].iter().rev() {
        let s = layer.to_space(Space::Srgb);
        let cs = s.c.map(nz);
        let a_s = nz(s.alpha).clamp(0.0, 1.0);
        let a_o = a_s + ab * (1.0 - a_s);
        if a_o <= 0.0 {
            cb = [0.0; 3];
            ab = 0.0;
        } else {
            let b = blend_rgb(parts.blend_mode, cb, cs);
            for i in 0..3 {
                cb[i] = ((1.0 - ab) * a_s * cs[i] + (1.0 - a_s) * ab * cb[i] + a_s * ab * b[i]) / a_o;
            }
            ab = a_o;
        }
    }
    Some(Rich { space: Space::Srgb, c: cb, alpha: ab })
}

/// `alpha(from <color> / <alpha-value>)` (CSS Color 5 §4.x).
fn rich_alpha_ctx(values: &[CV], cctx: &ColorCtx<'_>) -> Option<Rich> {
    if values.iter().any(|v| *v == CV::Token(Token::Comma)) {
        return None;
    }
    let items: Vec<&CV> = non_ws(values);
    if items.len() != 4 {
        return None;
    }
    if !items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("from")) {
        return None;
    }
    if *items[2] != CV::Token(Token::Delim('/')) {
        return None;
    }
    let origin = parse_rich_ctx(items[1], cctx)?;
    let keywords = [("alpha", origin.alpha)];
    let a = alpha_ctx(Some(items[3]), &keywords, origin.alpha, cctx.ctx)?;
    Some(Rich { space: origin.space, c: origin.c, alpha: a })
}

/// `contrast-color()` (CSS Color 5 §5): white or black, whichever has
/// the greater contrast with `c` by the WCAG 2.1 contrast ratio, the
/// colour's alpha ignored and its channels clipped to sRGB; white on a tie.
fn contrast(c: Rich) -> Rich {
    let rgb = convert(c.space, Space::SrgbLinear, c.c.map(nz));
    let y = 0.2126 * rgb[0].clamp(0.0, 1.0) + 0.7152 * rgb[1].clamp(0.0, 1.0) + 0.0722 * rgb[2].clamp(0.0, 1.0);
    let with_white = 1.05 / (y + 0.05);
    let with_black = (y + 0.05) / 0.05;
    Rich::from_color(if with_white >= with_black { Color::WHITE } else { Color::BLACK })
}

// ----- Function syntax ----------------------------------------------------------------------

/// What a channel's percentages are of, and whether it is a hue.
#[derive(Clone, Copy)]
pub enum Ch {
    Pct(f64),
    Hue,
}

/// The space, channel kinds, relative-colour keywords and keyword scale
/// of a colour function.
pub fn function_space(name: &str, first: Option<&str>) -> Option<(Space, [Ch; 3], [&'static str; 3], f64)> {
    Some(match name {
        "rgb" | "rgba" => (Space::Srgb, [Ch::Pct(255.0); 3], ["r", "g", "b"], 255.0),
        "hsl" | "hsla" => (Space::Hsl, [Ch::Hue, Ch::Pct(100.0), Ch::Pct(100.0)], ["h", "s", "l"], 1.0),
        "hwb" => (Space::Hwb, [Ch::Hue, Ch::Pct(100.0), Ch::Pct(100.0)], ["h", "w", "b"], 1.0),
        "lab" => (Space::Lab, [Ch::Pct(100.0), Ch::Pct(125.0), Ch::Pct(125.0)], ["l", "a", "b"], 1.0),
        "lch" => (Space::Lch, [Ch::Pct(100.0), Ch::Pct(150.0), Ch::Hue], ["l", "c", "h"], 1.0),
        "oklab" => (Space::Oklab, [Ch::Pct(1.0), Ch::Pct(0.4), Ch::Pct(0.4)], ["l", "a", "b"], 1.0),
        "oklch" => (Space::Oklch, [Ch::Pct(1.0), Ch::Pct(0.4), Ch::Hue], ["l", "c", "h"], 1.0),
        "color" => {
            let space = Space::from_name(first?).filter(|s| s.hue_index().is_none() && !matches!(s, Space::Lab | Space::Oklab | Space::Hsl | Space::Hwb))?;
            let names = if matches!(space, Space::XyzD50 | Space::XyzD65) { ["x", "y", "z"] } else { ["r", "g", "b"] };
            (space, [Ch::Pct(1.0); 3], names, 1.0)
        }
        _ => return None,
    })
}

/// The channels and alpha of a colour function: space- or comma-separated
/// values with an optional `/ alpha` (or a fourth comma-separated value).
/// With `from <color>`, also the origin colour.
struct Args<'a> {
    origin: Option<Rich>,
    items: Vec<&'a CV>,
    alpha: Option<&'a CV>,
    commas: bool,
}

fn split_args_ctx<'a>(values: &'a [CV], cctx: &ColorCtx<'_>) -> Option<Args<'a>> {
    let commas = values.iter().any(|v| *v == CV::Token(Token::Comma));
    if commas {
        // Legacy comma syntax: every comma-separated segment must contain
        // exactly one non-whitespace item, and `/` or `from` is never allowed.
        let mut items = Vec::new();
        for seg in values.split(|v| *v == CV::Token(Token::Comma)) {
            let seg_items = non_ws(seg);
            if seg_items.len() != 1 {
                return None;
            }
            if *seg_items[0] == CV::Token(Token::Delim('/')) {
                return None;
            }
            items.push(seg_items[0]);
        }
        let alpha = if items.len() == 4 { items.pop() } else { None };
        return Some(Args { origin: None, items, alpha, commas: true });
    }
    let mut items: Vec<&CV> = non_ws(values);
    let mut origin = None;
    if items.first().and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("from")) {
        origin = Some(parse_rich_ctx(items.get(1)?, cctx)?);
        items.drain(..2);
    }
    let alpha = match items.iter().position(|v| **v == CV::Token(Token::Delim('/'))) {
        Some(slash) => {
            if items.len() != slash + 2 {
                return None;
            }
            let a = items[slash + 1];
            items.truncate(slash);
            Some(a)
        }
        None => None,
    };
    Some(Args { origin, items, alpha, commas: false })
}

/// Replace channel keywords (`r`, `l`, `h`, `alpha`, ...) with their
/// values; a missing one counts as 0 inside math.
fn substitute(v: &CV, keywords: &[(&str, f64)]) -> CV {
    match v {
        CV::Token(Token::Ident(w)) => match keywords.iter().find(|(k, _)| w.eq_ignore_ascii_case(k)) {
            Some((_, n)) => CV::Token(Token::Number(nz(*n) as f32, false)),
            None => v.clone(),
        },
        CV::Function { name, values } => CV::Function { name: name.clone(), values: values.iter().map(|x| substitute(x, keywords)).collect() },
        CV::Block { open, values } => CV::Block { open: *open, values: values.iter().map(|x| substitute(x, keywords)).collect() },
        other => other.clone(),
    }
}

/// One channel's value; `none` (or a keyword for a missing channel) is
/// NaN. `calc(NaN)` is 0.
fn channel_ctx(v: &CV, kind: Ch, keywords: &[(&str, f64)], ctx: &crate::values::Ctx) -> Option<f64> {
    if let Some(w) = v.ident() {
        if w.eq_ignore_ascii_case("none") {
            return Some(f64::NAN);
        }
        if let Some((_, n)) = keywords.iter().find(|(k, _)| w.eq_ignore_ascii_case(k)) {
            if n.is_nan() {
                return Some(f64::NAN);
            }
        }
    }
    let v = if keywords.is_empty() { v.clone() } else { substitute(v, keywords) };
    let n = match (crate::values::scalar_ctx(&v, ctx)?, kind) {
        (Scalar::Num(n), _) => n as f64,
        (Scalar::Pct(p), Ch::Pct(of)) => p as f64 / 100.0 * of,
        (Scalar::Deg(d), Ch::Hue) => d as f64,
        _ => return None,
    };
    // An infinite hue is 0 as well (it has no angle; WPT expects red for
    // `hsl(calc(infinity) 100% 50%)`).
    Some(if n.is_nan() || (n.is_infinite() && matches!(kind, Ch::Hue)) { 0.0 } else { n })
}

/// The alpha value (0..1), the origin's when absent, NaN for `none`.
fn alpha_ctx(v: Option<&CV>, keywords: &[(&str, f64)], origin_alpha: f64, ctx: &crate::values::Ctx) -> Option<f64> {
    match v {
        None => Some(origin_alpha),
        Some(v) => channel_ctx(v, Ch::Pct(1.0), keywords, ctx).map(|a| if a.is_nan() { a } else { a.clamp(0.0, 1.0) }),
    }
}

/// `v` with a NaN (missing) value left alone.
fn keep(v: f64, f: impl Fn(f64) -> f64) -> f64 {
    if v.is_nan() { v } else { f(v) }
}

/// `rgb()`, `hsl()`, `hwb()`, `lab()`, `lch()`, `oklab()`, `oklch()`, `color()`.
pub fn color_function(name: &str, values: &[CV]) -> Option<Color> {
    let cctx = ColorCtx { ctx: &crate::values::NO_CTX, current: Rich::from_color(Color::BLACK), dark: false, accent: None };
    rich_function_ctx(&name.to_ascii_lowercase(), values, &cctx).map(Rich::to_color)
}

fn rich_function_ctx(name: &str, values: &[CV], cctx: &ColorCtx<'_>) -> Option<Rich> {
    let args = split_args_ctx(values, cctx)?;
    let mut items = args.items;
    let first = if name == "color" { items.first().and_then(|v| v.ident()) } else { None };
    let (space, kinds, names, scale) = function_space(name, first)?;
    if name == "color" {
        items.remove(0);
    }
    // Only legacy rgb/rgba/hsl/hsla accept commas; hwb/lab/lch/oklab/oklch/color
    // and relative colors are modern syntax only (CSS Color 4/5).
    if items.len() != 3 || (args.commas && (args.origin.is_some() || !matches!(name, "rgb" | "rgba" | "hsl" | "hsla"))) {
        return None;
    }
    // Legacy comma-separated syntax forbids `none` in any channel or alpha.
    if args.commas {
        let is_none = |v: &CV| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("none"));
        if items.iter().any(|v| is_none(v)) || args.alpha.is_some_and(is_none) {
            return None;
        }
        // Legacy comma-separated rgb()/rgba() cannot mix numbers and percentages.
        if matches!(name, "rgb" | "rgba") {
            let mut has_num = false;
            let mut has_pct = false;
            for item in &items {
                match crate::values::scalar_ctx(item, cctx.ctx)? {
                    Scalar::Num(_) => has_num = true,
                    Scalar::Pct(_) => has_pct = true,
                    Scalar::Deg(_) => return None,
                }
            }
            if has_num && has_pct {
                return None;
            }
        }
        // Legacy comma-separated hsl()/hsla() requires percentages for S and L.
        if space == Space::Hsl {
            if !matches!(crate::values::scalar_ctx(items[1], cctx.ctx), Some(Scalar::Pct(_)))
                || !matches!(crate::values::scalar_ctx(items[2], cctx.ctx), Some(Scalar::Pct(_)))
            {
                return None;
            }
        }
    }
    // Relative colour: the origin's channels in this space are keywords.
    let (keywords, origin_alpha): (Vec<(&str, f64)>, f64) = match args.origin {
        Some(o) => {
            let o = o.to_space(space);
            let c = o.c;
            (vec![(names[0], c[0] * scale), (names[1], c[1] * scale), (names[2], c[2] * scale), ("alpha", o.alpha)], o.alpha)
        }
        None => (Vec::new(), 1.0),
    };
    let mut c = [0.0; 3];
    for i in 0..3 {
        c[i] = channel_ctx(items[i], kinds[i], &keywords, cctx.ctx)? / scale;
    }
    // rgb() clamps its channels; color(srgb ...) keeps colours out of gamut.
    if space == Space::Srgb && args.origin.is_none() && name != "color" {
        c = each(c, |v| keep(v, |v| v.clamp(0.0, 1.0)));
    }
    if space == Space::Hsl && args.origin.is_none() {
        // Legacy behaviour: saturation is clamped to >= 0 (HWB does not clamp w/b).
        c[1] = keep(c[1], |v| v.max(0.0));
    }
    if matches!(space, Space::Lab | Space::Lch) {
        c[0] = keep(c[0], |v| v.clamp(0.0, 100.0));
    }
    if matches!(space, Space::Oklab | Space::Oklch) {
        c[0] = keep(c[0], |v| v.clamp(0.0, 1.0));
    }
    if matches!(space, Space::Lch | Space::Oklch) {
        c[1] = keep(c[1], |v| v.max(0.0));
    }
    let a = alpha_ctx(args.alpha, &keywords, origin_alpha, cctx.ctx)?;
    Some(Rich { space, c, alpha: a })
}

// ----- color-mix() --------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HueMethod {
    #[default]
    Shorter,
    Longer,
    Increasing,
    Decreasing,
}

impl HueMethod {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "shorter" => Some(Self::Shorter),
            "longer" => Some(Self::Longer),
            "increasing" => Some(Self::Increasing),
            "decreasing" => Some(Self::Decreasing),
            _ => None,
        }
    }
}

/// Mix `a` and `b` at fraction `t` (`0.0` = `a`, `1.0` = `b`) in `space`
/// with hue interpolation `method` (CSS Color 4 §12).
pub fn mix_colors(space: Space, method: HueMethod, a: Color, b: Color, t: f64) -> Color {
    mix(space, method, Rich::from_color(a), Rich::from_color(b), t, 1.0).to_color()
}

/// Interpolate two full-precision CSS Color 4 [`Rich`] colors in `space` with
/// hue interpolation `method`, preserving out-of-gamut channels and missing
/// (`none`) / powerless components (CSS Color 4 §12).
pub fn mix_rich(space: Space, method: HueMethod, a: Rich, b: Rich, t: f64) -> Color {
    mix(space, method, a, b, t, 1.0).to_color()
}

/// A mixer for `in <space> [<method> hue]` (gradients' interpolation):
/// the colour `t` of the way from `a` to `b`.
pub fn mixer(space: &str, method: Option<&str>) -> Option<impl Fn(Color, Color, f64) -> Color> {
    let space = Space::from_name(space)?;
    let method = match method.map(str::to_ascii_lowercase).as_deref() {
        None | Some("shorter") => HueMethod::Shorter,
        Some("longer") => HueMethod::Longer,
        Some("increasing") => HueMethod::Increasing,
        Some("decreasing") => HueMethod::Decreasing,
        _ => return None,
    };
    Some(move |a: Color, b: Color, t: f64| mix(space, method, Rich::from_color(a), Rich::from_color(b), t, 1.0).to_color())
}

/// The parts of `color-mix()`: the space, the hue method (if written),
/// and each colour with its percentage (if written). Supports variadic
/// CSS Color 5 `color-mix()` (1 or more items).
pub struct MixParts<'a> {
    pub space: Option<Space>,
    pub method: Option<&'static str>,
    pub sides: Vec<(&'a CV, Option<&'a CV>)>,
}

/// `color-mix([in <space> [<hue> hue]]?, <color> [<pct>]?, ...)`, split up.
pub fn mix_parts(values: &[CV]) -> Option<MixParts<'_>> {
    let mut parts: Vec<&[CV]> = values.split(|v| *v == CV::Token(Token::Comma)).collect();
    let (mut space, mut method) = (None, None);
    let head = non_ws(parts.first()?);
    if head.first().and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("in")) {
        let s = Space::from_name(head.get(1)?.ident()?)?;
        space = Some(s);
        match head.len() {
            2 => {}
            4 if head[3].ident().is_some_and(|w| w.eq_ignore_ascii_case("hue")) && s.hue_index().is_some() => {
                method = Some(match head[2].ident()?.to_ascii_lowercase().as_str() {
                    "shorter" => "shorter",
                    "longer" => "longer",
                    "increasing" => "increasing",
                    "decreasing" => "decreasing",
                    _ => return None,
                });
            }
            _ => return None,
        }
        parts.remove(0);
    }
    if parts.is_empty() {
        return None;
    }
    fn side(part: &[CV]) -> Option<(&CV, Option<&CV>)> {
        let items = non_ws(part);
        let mut pct = None;
        let mut color = None;
        for v in items {
            match v {
                CV::Token(Token::Percentage(_)) if pct.is_none() => pct = Some(v),
                CV::Function { name, .. } if crate::syntax::is_math_name(name) && pct.is_none() => pct = Some(v),
                _ if color.is_none() => color = Some(v),
                _ => return None,
            }
        }
        Some((color?, pct))
    }
    let mut sides = Vec::with_capacity(parts.len());
    for part in parts {
        sides.push(side(part)?);
    }
    Some(MixParts { space, method, sides })
}

/// A percentage of `color-mix()` as a fraction, if it can be known now.
pub fn mix_percentage(v: &CV) -> Option<f64> {
    match scalar(v)? {
        Scalar::Pct(p) => Some(p as f64 / 100.0),
        _ => None,
    }
}

pub fn color_mix(values: &[CV]) -> Option<Color> {
    let cctx = ColorCtx { ctx: &crate::values::NO_CTX, current: Rich::from_color(Color::BLACK), dark: false, accent: None };
    rich_mix_ctx(values, &cctx).map(Rich::to_color)
}

fn rich_mix_ctx(values: &[CV], cctx: &ColorCtx<'_>) -> Option<Rich> {
    let parts = mix_parts(values)?;
    let space = parts.space.unwrap_or(Space::Oklab);
    let method = match parts.method {
        Some("longer") => HueMethod::Longer,
        Some("increasing") => HueMethod::Increasing,
        Some("decreasing") => HueMethod::Decreasing,
        _ => HueMethod::Shorter,
    };
    let mut parsed: Vec<(Rich, Option<f64>)> = Vec::with_capacity(parts.sides.len());
    for &(c, p) in &parts.sides {
        let color = parse_rich_ctx(c, cctx)?;
        let pct = match p {
            Some(p) => {
                let is_math = matches!(p, CV::Function { .. });
                match crate::values::scalar_ctx(p, cctx.ctx) {
                    Some(Scalar::Pct(x)) => {
                        let frac = x as f64 / 100.0;
                        if is_math {
                            Some(frac.clamp(0.0, 1.0))
                        } else if (0.0..=1.0).contains(&frac) {
                            Some(frac)
                        } else {
                            return None;
                        }
                    }
                    Some(_) => return None,
                    None => Some(0.5),
                }
            }
            None => None,
        };
        parsed.push((color, pct));
    }
    let spec_sum: f64 = parsed.iter().filter_map(|(_, p)| *p).sum();
    let unspec_count = parsed.iter().filter(|(_, p)| p.is_none()).count();
    let fill = if unspec_count > 0 { ((1.0 - spec_sum) / unspec_count as f64).max(0.0) } else { 0.0 };
    let weights: Vec<f64> = parsed.iter().map(|(_, p)| p.unwrap_or(fill)).collect();
    let sum: f64 = weights.iter().sum();
    let alpha_scale = sum.min(1.0);
    if parsed.len() == 1 {
        let mut r = parsed[0].0.to_space(space);
        if !r.alpha.is_nan() {
            r.alpha *= alpha_scale;
        } else if alpha_scale < 1.0 {
            r.alpha = alpha_scale;
        }
        return Some(r);
    }
    if parsed.len() == 2 {
        let t = if sum > 0.0 { weights[1] / sum } else { 0.5 };
        return Some(mix(space, method, parsed[0].0, parsed[1].0, t, alpha_scale));
    }
    // Variadic N >= 3 color-mix (CSS Color 5).
    if sum <= 0.0 {
        // When all percentages sum to 0%, fold pairwise with t = 0.5 and alpha = 0.
        let mut acc = parsed[0].0.to_space(space);
        for (next, _) in &parsed[1..] {
            acc = mix(space, method, acc, *next, 0.5, 1.0);
        }
        acc.alpha = if parsed.iter().all(|(r, _)| r.alpha.is_nan()) { f64::NAN } else { 0.0 };
        return Some(acc);
    }
    let norm: Vec<f64> = weights.iter().map(|w| w / sum).collect();
    let converted: Vec<Rich> = parsed.iter().map(|(r, _)| r.to_space(space)).collect();
    let all_alpha_missing = converted.iter().all(|r| r.alpha.is_nan());
    let mut alpha_w_sum = 0.0;
    let mut alpha_num = 0.0;
    for (r, &w) in converted.iter().zip(&norm) {
        if !r.alpha.is_nan() {
            alpha_w_sum += w;
            alpha_num += w * r.alpha;
        }
    }
    let eff_alpha = if all_alpha_missing { 1.0 } else if alpha_w_sum > 0.0 { alpha_num / alpha_w_sum } else { 0.0 };
    let hue = space.hue_index();
    let mut out = [0.0; 3];
    for ch in 0..3 {
        if converted.iter().all(|r| r.c[ch].is_nan()) {
            out[ch] = f64::NAN;
        } else if Some(ch) == hue {
            let mut ws = 0.0;
            let mut acc = 0.0;
            for (r, &w) in converted.iter().zip(&norm) {
                if !r.c[ch].is_nan() {
                    ws += w;
                    acc += w * r.c[ch].rem_euclid(360.0);
                }
            }
            out[ch] = if ws > 0.0 { acc / ws } else { f64::NAN };
        } else {
            let mut premul_sum = 0.0;
            let mut denom = 0.0;
            for (r, &w) in converted.iter().zip(&norm) {
                if !r.c[ch].is_nan() {
                    let a = if r.alpha.is_nan() { eff_alpha } else { r.alpha };
                    premul_sum += w * a * r.c[ch];
                    denom += w * a;
                }
            }
            out[ch] = if denom > 0.0 { premul_sum / denom } else { 0.0 };
        }
    }
    let final_alpha = if all_alpha_missing { f64::NAN } else { eff_alpha * alpha_scale };
    Some(Rich { space, c: out, alpha: final_alpha })
}

fn mix(space: Space, method: HueMethod, a: Rich, b: Rich, t: f64, alpha_scale: f64) -> Rich {
    let (a, b) = (a.to_space(space), b.to_space(space));
    let (mut ca, mut cb) = (a.c, b.c);
    let (mut aa, mut ab) = (a.alpha, b.alpha);
    if aa.is_nan() {
        aa = ab;
    }
    if ab.is_nan() {
        ab = aa;
    }
    // A missing channel takes the other colour's value.
    for i in 0..3 {
        if ca[i].is_nan() {
            ca[i] = cb[i];
        }
        if cb[i].is_nan() {
            cb[i] = ca[i];
        }
    }
    let hue = space.hue_index();
    if let Some(h) = hue {
        if !ca[h].is_nan() && !cb[h].is_nan() {
            let (h1, mut h2) = (ca[h].rem_euclid(360.0), cb[h].rem_euclid(360.0));
            let d = h2 - h1;
            match method {
                HueMethod::Shorter if d > 180.0 => h2 -= 360.0,
                HueMethod::Shorter if d < -180.0 => h2 += 360.0,
                HueMethod::Longer if (0.0..180.0).contains(&d) && d != 0.0 => h2 -= 360.0,
                HueMethod::Longer if d > -180.0 && d <= 0.0 => h2 += 360.0,
                HueMethod::Increasing if d < 0.0 => h2 += 360.0,
                HueMethod::Decreasing if d > 0.0 => h2 -= 360.0,
                _ => {}
            }
            ca[h] = h1;
            cb[h] = h2;
        }
    }
    // Premultiplied by alpha; a missing alpha on both sides counts as 1.
    let (pa, pb) = (if aa.is_nan() { 1.0 } else { aa }, if ab.is_nan() { 1.0 } else { ab });
    let alpha = pa * (1.0 - t) + pb * t;
    let mut out = [0.0; 3];
    for i in 0..3 {
        if ca[i].is_nan() && cb[i].is_nan() {
            out[i] = f64::NAN;
        } else if Some(i) == hue {
            // Hues are not premultiplied.
            out[i] = ca[i] * (1.0 - t) + cb[i] * t;
        } else if alpha > 0.0 {
            out[i] = (nz(ca[i]) * pa * (1.0 - t) + nz(cb[i]) * pb * t) / alpha;
        } else {
            // Nothing to un-premultiply: the premultiplied value, 0
            // (CSS Color 4 §12.3).
            out[i] = 0.0;
        }
    }
    let alpha = if aa.is_nan() { f64::NAN } else { alpha * alpha_scale };
    Rich { space, c: out, alpha }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::values::{ColorValue, parse_color};

    fn vals(s: &str) -> Vec<CV> {
        slop_css::parse_declarations(&format!("x: {s}")).remove(0).value
    }

    fn c(s: &str) -> Color {
        match parse_color(&vals(s)) {
            Some(ColorValue::Color(c)) => c,
            other => panic!("{s}: {other:?}"),
        }
    }

    fn near(a: Color, b: Color) -> bool {
        (a.r as i32 - b.r as i32).abs() <= 1 && (a.g as i32 - b.g as i32).abs() <= 1 && (a.b as i32 - b.b as i32).abs() <= 1 && (a.a as i32 - b.a as i32).abs() <= 1
    }

    #[track_caller]
    fn same(s: &str, want: Color) {
        let got = c(s);
        assert!(near(got, want), "{s}: got {got:?}, want {want:?}");
    }

    #[test]
    fn round_trips() {
        let all = [
            Space::Srgb, Space::SrgbLinear, Space::DisplayP3, Space::DisplayP3Linear, Space::A98, Space::ProPhoto, Space::Rec2020, Space::XyzD65,
            Space::XyzD50, Space::Lab, Space::Lch, Space::Oklab, Space::Oklch, Space::Hsl, Space::Hwb,
        ];
        let rgb = [0.8, 0.3, 0.1];
        for s in all {
            let back = convert(s, Space::Srgb, convert(Space::Srgb, s, rgb));
            for i in 0..3 {
                assert!((back[i] - rgb[i]).abs() < 5e-4, "{s:?}: {back:?}");
            }
        }
    }

    #[test]
    fn predefined_spaces() {
        // display-p3(1 0 0) is outside sRGB and gamut-maps via OKLCH chroma reduction.
        same("color(display-p3 1 0 0)", Color::rgb(255, 52, 40));
        same("color(display-p3 0.5 0.5 0.5)", Color::rgb(128, 128, 128));
        same("color(srgb 1 0.5 0 / 50%)", Color { r: 255, g: 128, b: 0, a: 128 });
        same("color(xyz-d65 0.4124 0.2126 0.0193)", Color::rgb(255, 0, 0));
        same("color(rec2020 0 0 0)", Color::rgb(0, 0, 0));
        same("color(prophoto-rgb 1 1 1)", Color::rgb(255, 255, 255));
        same("color(a98-rgb 1 1 1)", Color::rgb(255, 255, 255));
        same("oklch(62.8% 0.2577 29.23)", Color::rgb(255, 0, 0));
        same("lch(54.29 106.84 40.85)", Color::rgb(255, 0, 0));
        same("hsl(120 100 25)", Color::rgb(0, 128, 0));
        same("rgb(calc(255 / 2) 0 0)", Color::rgb(128, 0, 0));
        same("oklch(0.7 none 120)", c("oklch(0.7 0 0)"));
    }

    #[test]
    fn mixing() {
        same("color-mix(in srgb, #ff0000 25%, #0000ff)", Color::rgb(64, 0, 191));
        same("color-mix(in srgb, red, blue)", Color::rgb(128, 0, 128));
        same("color-mix(in srgb-linear, red, blue)", Color::rgb(188, 0, 188));
        // Mixing in OKLab: the midpoint of black and white is lighter than in sRGB.
        same("color-mix(in oklab, black, white)", Color::rgb(99, 99, 99));
        // Hue interpolation: red (0) and green (120) in hsl meet at yellow-ish 60.
        same("color-mix(in hsl, red, lime)", Color::rgb(255, 255, 0));
        same("color-mix(in hsl longer hue, red, lime)", Color::rgb(0, 0, 255));
        // A transparent side does not shift the colour, only alpha.
        assert_eq!(c("color-mix(in oklab, red 50%, transparent)").a, 128);
        same("color-mix(in oklch, red 50%, transparent)", Color { r: 255, g: 0, b: 0, a: 128 });
        // Percentages under 100% scale alpha.
        assert_eq!(c("color-mix(in srgb, red 30%, blue 20%)").a, 128);
        // The space is optional (oklab).
        same("color-mix(red, red)", Color::rgb(255, 0, 0));
        assert!(parse_color(&vals("color-mix(in nowhere, red, blue)")).is_none());
    }

    #[test]
    fn relative_colors() {
        same("rgb(from red r g b / 50%)", Color { r: 255, g: 0, b: 0, a: 128 });
        same("rgb(from #336699 b g r)", Color::rgb(0x99, 0x66, 0x33));
        same("rgb(from rgb(10 20 30) calc(r * 2) calc(g + 10) b)", Color::rgb(20, 30, 30));
        same("hsl(from red calc(h + 120) s l)", Color::rgb(0, 255, 0));
        same("hsl(from rgb(0 128 0) h s calc(l * 2))", Color::rgb(0, 255, 0));
        same("oklch(from red l c h)", Color::rgb(255, 0, 0));
        same("oklch(from red l 0 h)", c("oklch(0.628 0 0)"));
        same("rgb(from rgb(0 0 0 / 40%) r g b / calc(alpha / 2))", Color { r: 0, g: 0, b: 0, a: 51 });
        same("hwb(from blue h w b / 0.5)", Color { r: 0, g: 0, b: 255, a: 128 });
        same("color(from red srgb r g b)", Color::rgb(255, 0, 0));
        same("lab(from white l 0 0)", Color::rgb(255, 255, 255));
    }

    #[test]
    fn gamut_mapping_oklch() {
        // Out-of-gamut OKLCH colours map smoothly at constant L and h (CSS Color 4 §13.2).
        let pink = c("oklch(90% 0.35 0)");
        assert!((pink.r as i32 - 255).abs() <= 2 && (pink.g as i32 - 207).abs() <= 4 && (pink.b as i32 - 220).abs() <= 4, "got {pink:?}");
        let near_white = c("oklch(0.9999999999990905 0.4 105.5)");
        assert_eq!(near_white, Color::rgb(255, 255, 255));
        let near_black = c("oklch(0.0001220703125 0.4 19.75)");
        assert_eq!(near_black, Color::rgb(0, 0, 0));
    }

    #[test]
    fn color_layers_compositing() {
        // Opaque top layer wins.
        same("color-layers(red, blue)", Color::rgb(255, 0, 0));
        // Semi-transparent top layer over opaque bottom layer.
        same("color-layers(rgba(255, 0, 0, 0.5), blue)", Color::rgb(128, 0, 128));
        // Explicit normal blend mode matches omitted blend mode.
        same("color-layers(normal, rgba(255, 0, 0, 0.5), blue)", Color::rgb(128, 0, 128));
        // Multiply blend mode.
        same("color-layers(multiply, red, blue)", Color::rgb(0, 0, 0));
        // Screen blend mode.
        same("color-layers(screen, red, blue)", Color::rgb(255, 0, 255));
        // Single layer and nested layers.
        same("color-layers(lime)", Color::rgb(0, 255, 0));
        same("color-layers(color-layers(red, blue), green)", Color::rgb(255, 0, 0));
        // Invalid forms rejected.
        assert!(parse_color(&vals("color-layers()")).is_none());
        assert!(parse_color(&vals("color-layers(normal)")).is_none());
        assert!(parse_color(&vals("color-layers(red blue)")).is_none());
        assert!(parse_color(&vals("color-layers(red, blue, )")).is_none());
        assert!(parse_color(&vals("color-layers(plus-lighter, red, blue)")).is_none());
    }
}
