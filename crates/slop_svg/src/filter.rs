//! Filter effects (Filter Effects 1): `<filter>` elements with
//! feGaussianBlur, feOffset, feFlood, feComposite, feMerge, feBlend,
//! feColorMatrix, feDropShadow, feComponentTransfer, feMorphology,
//! feConvolveMatrix, feDisplacementMap, feTile, feTurbulence and
//! feDiffuseLighting/feSpecularLighting (distant, point and spot lights),
//! with primitive subregions and `color-interpolation-filters` (linearRGB
//! by default); and the CSS filter functions (blur, drop-shadow, opacity,
//! brightness, contrast, grayscale, sepia, saturate, invert, hue-rotate),
//! which work in sRGB.
//!
//! Primitives we do not know (feImage) pass their input through unchanged.

use crate::geom::{Point, Transform, pt};
use crate::raster::{FillRule, Mask};
use crate::{Renderer, attr, color_of, length, number, opacity, url_id};
use slop_html::NodeId;
use slop_style::Color;
use std::collections::HashMap;

/// What the `filter` property names.
pub(crate) enum Filter {
    Element(NodeId),
    Css(Vec<Op>),
    /// A reference to nothing: the element is not drawn.
    Broken,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Input {
    Source,
    SourceAlpha,
    Previous,
    Named(String),
}

#[derive(Clone, Debug)]
pub(crate) enum Op {
    /// Standard deviations in user units.
    Blur(f32, f32),
    Offset(f32, f32),
    /// A premultiplied sRGB colour.
    Flood([f32; 4]),
    Composite(String, [f32; 4]),
    Merge(Vec<Input>),
    Blend(String),
    /// A 4x5 matrix applied to unpremultiplied RGBA.
    Matrix([f32; 20]),
    DropShadow { dx: f32, dy: f32, sx: f32, sy: f32, color: [f32; 4] },
    /// Transfer functions for R, G, B and A.
    ComponentTransfer(Box<[Transfer; 4]>),
    /// Radii in user units.
    Morphology { dilate: bool, rx: f32, ry: f32 },
    Convolve(Box<Convolve>),
    /// Scale in user units; channel indices (0..4) for x and y.
    Displacement { scale: f32, x: usize, y: usize },
    Tile,
    Turbulence { base: (f32, f32), octaves: u32, seed: i64, fractal: bool, stitch: bool },
    Lighting(Box<Lighting>),
    Pass,
}

/// A `feFuncX` transfer function (Filter Effects 1, 9.10).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Transfer {
    Identity,
    Table(Vec<f32>),
    Discrete(Vec<f32>),
    Linear(f32, f32),
    Gamma(f32, f32, f32),
}

impl Transfer {
    fn apply(&self, c: f32) -> f32 {
        match self {
            Transfer::Identity => c,
            Transfer::Table(v) => {
                let n = v.len() - 1;
                if n == 0 {
                    return v[0];
                }
                let k = ((c * n as f32).floor().max(0.0) as usize).min(n - 1);
                v[k] + (c - k as f32 / n as f32) * n as f32 * (v[k + 1] - v[k])
            }
            Transfer::Discrete(v) => v[((c * v.len() as f32).floor().max(0.0) as usize).min(v.len() - 1)],
            Transfer::Linear(slope, intercept) => slope * c + intercept,
            Transfer::Gamma(amplitude, exponent, offset) => amplitude * c.powf(*exponent) + offset,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Edge {
    Duplicate,
    Wrap,
    None,
}

/// feConvolveMatrix (Filter Effects 1, 9.11).
#[derive(Clone, Debug)]
pub(crate) struct Convolve {
    order: (usize, usize),
    kernel: Vec<f32>,
    divisor: f32,
    bias: f32,
    target: (usize, usize),
    edge: Edge,
    preserve_alpha: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum Light {
    /// Unit vector towards the light.
    Distant([f32; 3]),
    /// Position in user space.
    Point([f32; 3]),
    Spot { at: [f32; 3], towards: [f32; 3], exponent: f32, cone: Option<f32> },
}

/// feDiffuseLighting / feSpecularLighting (Filter Effects 1, 9.9 and 9.20).
#[derive(Clone, Debug)]
pub(crate) struct Lighting {
    specular: bool,
    surface_scale: f32,
    constant: f32,
    exponent: f32,
    /// Unpremultiplied sRGB lighting colour.
    color: [f32; 3],
    light: Light,
}

struct Primitive {
    op: Op,
    in1: Input,
    in2: Input,
    result: Option<String>,
    /// The primitive subregion in user space (x y w h), where given.
    region: [Option<f32>; 4],
    /// `color-interpolation-filters: linearRGB`.
    linear: bool,
}

impl Primitive {
    fn css(op: Op) -> Primitive {
        Primitive { op, in1: Input::Previous, in2: Input::Previous, result: None, region: [None; 4], linear: false }
    }
}

/// A premultiplied image covering the filter region.
#[derive(Clone)]
struct Img {
    w: usize,
    h: usize,
    px: Vec<[f32; 4]>,
}

impl Img {
    fn empty(w: usize, h: usize) -> Img {
        Img { w, h, px: vec![[0.0; 4]; w * h] }
    }
}

fn premultiplied(c: Color, alpha: f32) -> [f32; 4] {
    let a = c.a as f32 / 255.0 * alpha;
    [c.r as f32 / 255.0 * a, c.g as f32 / 255.0 * a, c.b as f32 / 255.0 * a, a]
}

/// Split `a b(c d) e` at top-level spaces and commas.
fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut level = 0;
    for c in s.chars() {
        match c {
            '(' => level += 1,
            ')' => level -= 1,
            _ => {}
        }
        if level == 0 && (c.is_whitespace() || c == ',') {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// An `<number-percentage>` amount.
fn amount(v: Option<&String>, default: f32) -> f32 {
    v.and_then(|v| number(v).map(|n| if v.ends_with('%') { n / 100.0 } else { n })).unwrap_or(default)
}

/// Parse feConvolveMatrix attributes; `None` when in error (a pass-through).
fn convolve<'a>(a: &dyn Fn(&str) -> Option<&'a str>) -> Option<Convolve> {
    let order = a("order").map(crate::geom::numbers).unwrap_or_else(|| vec![3.0]);
    let ox = *order.first()?;
    let oy = order.get(1).copied().unwrap_or(ox);
    if !(ox >= 1.0 && oy >= 1.0 && ox.fract() == 0.0 && oy.fract() == 0.0 && ox * oy <= 1024.0) {
        return None;
    }
    let (ox, oy) = (ox as usize, oy as usize);
    let kernel = a("kernelMatrix").map(crate::geom::numbers).unwrap_or_default();
    if kernel.len() != ox * oy {
        return None;
    }
    let sum: f32 = kernel.iter().sum();
    let divisor = match a("divisor").and_then(number) {
        Some(d) if d == 0.0 => return None,
        Some(d) => d,
        None if sum == 0.0 => 1.0,
        None => sum,
    };
    let target = |n: &str, order: usize| match a(n).and_then(number) {
        Some(t) if t >= 0.0 && (t as usize) < order => Some(t as usize),
        Some(_) => None,
        None => Some(order / 2),
    };
    Some(Convolve {
        order: (ox, oy),
        kernel,
        divisor,
        bias: a("bias").and_then(number).unwrap_or(0.0),
        target: (target("targetX", ox)?, target("targetY", oy)?),
        edge: match a("edgeMode").map(str::trim) {
            Some("wrap") => Edge::Wrap,
            Some("none") => Edge::None,
            _ => Edge::Duplicate,
        },
        preserve_alpha: a("preserveAlpha").map(str::trim) == Some("true"),
    })
}

fn saturate(s: f32) -> [f32; 20] {
    [
        0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s, 0.0, 0.0,
        0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s, 0.0, 0.0,
        0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s, 0.0, 0.0,
        0.0, 0.0, 0.0, 1.0, 0.0,
    ]
}

fn hue_rotate(deg: f32) -> [f32; 20] {
    let (s, c) = deg.to_radians().sin_cos();
    [
        0.213 + c * 0.787 - s * 0.213, 0.715 - c * 0.715 - s * 0.715, 0.072 - c * 0.072 + s * 0.928, 0.0, 0.0,
        0.213 - c * 0.213 + s * 0.143, 0.715 + c * 0.285 + s * 0.140, 0.072 - c * 0.072 - s * 0.283, 0.0, 0.0,
        0.213 - c * 0.213 - s * 0.787, 0.715 - c * 0.715 + s * 0.715, 0.072 + c * 0.928 + s * 0.072, 0.0, 0.0,
        0.0, 0.0, 0.0, 1.0, 0.0,
    ]
}

/// A per-channel linear map `v * slope + intercept` on RGB (and alpha scale).
fn linear(slope: f32, intercept: f32, alpha: f32) -> [f32; 20] {
    [slope, 0.0, 0.0, 0.0, intercept, 0.0, slope, 0.0, 0.0, intercept, 0.0, 0.0, slope, 0.0, intercept, 0.0, 0.0, 0.0, alpha, 0.0]
}

/// CSS filter functions (Filter Effects 1, 12).
fn css_functions(value: &str, current: Color) -> Option<Vec<Op>> {
    let mut ops = Vec::new();
    for f in words(value) {
        let open = f.find('(')?;
        let name = f[..open].trim().to_ascii_lowercase();
        let args = words(f[open + 1..].strip_suffix(')')?);
        let first = args.first();
        let op = match name.as_str() {
            "blur" => {
                let s = first.and_then(|v| length(v, 0.0)).unwrap_or(0.0);
                if s < 0.0 {
                    return None;
                }
                Op::Blur(s, s)
            }
            "drop-shadow" => {
                let is_len = |a: &&String| a.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+' || c == '.');
                let lengths: Vec<f32> = args.iter().filter(is_len).filter_map(|a| length(a, 0.0)).collect();
                let color = args.iter().find(|a| !is_len(a)).and_then(|c| color_of(c, current)).unwrap_or(current);
                let blur_raw = lengths.get(2).copied().unwrap_or(0.0);
                if blur_raw < 0.0 {
                    return None;
                }
                let blur = blur_raw / 2.0;
                Op::DropShadow { dx: *lengths.first()?, dy: *lengths.get(1)?, sx: blur, sy: blur, color: premultiplied(color, 1.0) }
            }
            "opacity" => {
                let a = amount(first, 1.0);
                if a < 0.0 { return None; }
                Op::Matrix(linear(1.0, 0.0, a.clamp(0.0, 1.0)))
            }
            "brightness" => {
                let a = amount(first, 1.0);
                if a < 0.0 { return None; }
                Op::Matrix(linear(a, 0.0, 1.0))
            }
            "contrast" => {
                let c = amount(first, 1.0);
                if c < 0.0 { return None; }
                Op::Matrix(linear(c, 0.5 - 0.5 * c, 1.0))
            }
            "invert" => {
                let a = amount(first, 1.0);
                if a < 0.0 { return None; }
                let a = a.clamp(0.0, 1.0);
                Op::Matrix(linear(1.0 - 2.0 * a, a, 1.0))
            }
            "grayscale" => {
                let a = amount(first, 1.0);
                if a < 0.0 { return None; }
                Op::Matrix(saturate(1.0 - a.clamp(0.0, 1.0)))
            }
            "saturate" => {
                let a = amount(first, 1.0);
                if a < 0.0 { return None; }
                Op::Matrix(saturate(a))
            }
            "sepia" => {
                let raw = amount(first, 1.0);
                if raw < 0.0 { return None; }
                let a = 1.0 - raw.clamp(0.0, 1.0);
                Op::Matrix([
                    0.393 + 0.607 * a, 0.769 - 0.769 * a, 0.189 - 0.189 * a, 0.0, 0.0,
                    0.349 - 0.349 * a, 0.686 + 0.314 * a, 0.168 - 0.168 * a, 0.0, 0.0,
                    0.272 - 0.272 * a, 0.534 - 0.534 * a, 0.131 + 0.869 * a, 0.0, 0.0,
                    0.0, 0.0, 0.0, 1.0, 0.0,
                ])
            }
            "hue-rotate" => {
                let v = first.map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| "0".into());
                let n = number(&v).unwrap_or(0.0);
                Op::Matrix(hue_rotate(if v.ends_with("grad") {
                    n * 0.9
                } else if v.ends_with("rad") {
                    n.to_degrees()
                } else if v.ends_with("turn") {
                    n * 360.0
                } else {
                    n
                }))
            }
            _ => return None,
        };
        ops.push(op);
    }
    Some(ops)
}

impl Renderer<'_> {
    /// Resolve a `filter` value.
    pub(crate) fn filter_of(&self, value: &str, current: Color) -> Option<Filter> {
        let v = value.trim();
        if v.is_empty() || v.eq_ignore_ascii_case("none") {
            return None;
        }
        if v.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("url(")) {
            return Some(match url_id(v).and_then(|id| self.ids.get(&id).copied()) {
                Some(n) if self.doc.element(n).is_some_and(|e| e.name.eq_ignore_ascii_case("filter")) => Filter::Element(n),
                _ => Filter::Broken,
            });
        }
        // An invalid value is ignored.
        css_functions(v, current).filter(|ops| !ops.is_empty()).map(Filter::Css)
    }

    /// The primitives of a `<filter>`.
    /// Filter Effects 1: `<filter>` has no `href`/`xlink:href` attribute; an
    /// empty `<filter>` produces an empty primitive tree and renders nothing.
    fn primitives(&self, filter: NodeId, current: Color, bbox: [f32; 4], bbox_units: bool) -> Vec<Primitive> {
        let holder = filter;
        let (bw, bh) = (bbox[2] - bbox[0], bbox[3] - bbox[1]);
        let (vw, vh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        // Lengths in primitiveUnits.
        let unit = |v: f32, horizontal: bool| if bbox_units { v * if horizontal { bw } else { bh } } else { v };
        let input = |v: Option<&str>| match v.map(str::trim) {
            None | Some("") => Input::Previous,
            Some("SourceGraphic") => Input::Source,
            Some("SourceAlpha") => Input::SourceAlpha,
            Some(name) => Input::Named(name.to_string()),
        };
        let space = |n: NodeId, inherited: bool| match self.specified(n).get("color-interpolation-filters").map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("srgb" | "auto") => false,
            Some("linearrgb") => true,
            _ => inherited,
        };
        let filter_linear = space(filter, true);
        let mut out = Vec::new();
        for &c in self.doc.children(holder) {
            let Some(e) = self.doc.element(c) else { continue };
            let a = |n: &str| attr(self.doc, c, n);
            let num = |n: &str, d: f32| a(n).and_then(number).unwrap_or(d);
            let pair = |n: &str| {
                let v = a(n).map(crate::geom::numbers).unwrap_or_default();
                let x = v.first().copied().unwrap_or(0.0);
                (x, v.get(1).copied().unwrap_or(x))
            };
            let flood = || {
                let spec = self.specified(c);
                let color = spec.get("flood-color").and_then(|v| color_of(v, current)).unwrap_or(Color::BLACK);
                premultiplied(color, spec.get("flood-opacity").and_then(|v| opacity(v)).unwrap_or(1.0))
            };
            let op = match e.name.as_str() {
                "feGaussianBlur" => {
                    let (sx, sy) = pair("stdDeviation");
                    Op::Blur(unit(sx, true), unit(sy, false))
                }
                "feOffset" => Op::Offset(unit(num("dx", 0.0), true), unit(num("dy", 0.0), false)),
                "feFlood" => Op::Flood(flood()),
                "feComposite" => Op::Composite(a("operator").unwrap_or("over").to_string(), [num("k1", 0.0), num("k2", 0.0), num("k3", 0.0), num("k4", 0.0)]),
                "feMerge" => Op::Merge(
                    self.doc.children(c).iter().filter(|&&n| self.doc.element(n).is_some_and(|e| e.name == "feMergeNode")).map(|&n| input(attr(self.doc, n, "in"))).collect(),
                ),
                "feBlend" => Op::Blend(a("mode").unwrap_or("normal").to_string()),
                "feColorMatrix" => {
                    let values = a("values").map(crate::geom::numbers).unwrap_or_default();
                    match a("type").unwrap_or("matrix") {
                        "saturate" => Op::Matrix(saturate(values.first().copied().unwrap_or(1.0))),
                        "hueRotate" => Op::Matrix(hue_rotate(values.first().copied().unwrap_or(0.0))),
                        "luminanceToAlpha" => Op::Matrix([
                            0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.2125, 0.7154, 0.0721, 0.0, 0.0,
                        ]),
                        _ if values.len() == 20 => Op::Matrix(values.try_into().unwrap()),
                        _ => Op::Pass,
                    }
                }
                "feDropShadow" => {
                    let (sx, sy) = a("stdDeviation").map(|_| pair("stdDeviation")).unwrap_or((2.0, 2.0));
                    Op::DropShadow { dx: unit(num("dx", 2.0), true), dy: unit(num("dy", 2.0), false), sx: unit(sx, true), sy: unit(sy, false), color: flood() }
                }
                "feComponentTransfer" => {
                    let mut funcs = [Transfer::Identity, Transfer::Identity, Transfer::Identity, Transfer::Identity];
                    for &f in self.doc.children(c) {
                        let Some(fe) = self.doc.element(f) else { continue };
                        let k = match fe.name.as_str() {
                            "feFuncR" => 0,
                            "feFuncG" => 1,
                            "feFuncB" => 2,
                            "feFuncA" => 3,
                            _ => continue,
                        };
                        let fa = |n: &str| attr(self.doc, f, n);
                        let fnum = |n: &str, d: f32| fa(n).and_then(number).unwrap_or(d);
                        let table = fa("tableValues").map(crate::geom::numbers).unwrap_or_default();
                        // The last function for a channel wins; an empty table is the identity.
                        funcs[k] = match fa("type").map(str::trim) {
                            Some("table") if !table.is_empty() => Transfer::Table(table),
                            Some("discrete") if !table.is_empty() => Transfer::Discrete(table),
                            Some("linear") => Transfer::Linear(fnum("slope", 1.0), fnum("intercept", 0.0)),
                            Some("gamma") => Transfer::Gamma(fnum("amplitude", 1.0), fnum("exponent", 1.0), fnum("offset", 0.0)),
                            _ => Transfer::Identity,
                        };
                    }
                    Op::ComponentTransfer(Box::new(funcs))
                }
                "feMorphology" => {
                    let (rx, ry) = a("radius").map(|_| pair("radius")).unwrap_or((0.0, 0.0));
                    Op::Morphology { dilate: a("operator").map(str::trim) == Some("dilate"), rx: unit(rx, true), ry: unit(ry, false) }
                }
                "feConvolveMatrix" => convolve(&a).map(|c| Op::Convolve(Box::new(c))).unwrap_or(Op::Pass),
                "feDisplacementMap" => {
                    let channel = |n: &str| match a(n).map(str::trim) {
                        Some("R") => 0,
                        Some("G") => 1,
                        Some("B") => 2,
                        _ => 3,
                    };
                    Op::Displacement { scale: unit(num("scale", 0.0), true), x: channel("xChannelSelector"), y: channel("yChannelSelector") }
                }
                "feTile" => Op::Tile,
                "feTurbulence" => {
                    let (fx, fy) = pair("baseFrequency");
                    let octaves = num("numOctaves", 1.0);
                    if fx < 0.0 || fy < 0.0 {
                        // Negative frequencies are an error: transparent black.
                        Op::Flood([0.0; 4])
                    } else {
                        Op::Turbulence {
                            base: (fx, fy),
                            octaves: if octaves.is_finite() { octaves.clamp(0.0, 10.0) as u32 } else { 1 },
                            seed: num("seed", 0.0).trunc() as i64,
                            fractal: a("type").map(str::trim) == Some("fractalNoise"),
                            stitch: a("stitchTiles").map(str::trim) == Some("stitch"),
                        }
                    }
                }
                "feDiffuseLighting" | "feSpecularLighting" => {
                    let specular = e.name == "feSpecularLighting";
                    let spec = self.specified(c);
                    let color = spec.get("lighting-color").and_then(|v| color_of(v, current)).unwrap_or(Color::WHITE);
                    let light = self.doc.children(c).iter().find_map(|&l| {
                        let le = self.doc.element(l)?;
                        let ln = |n: &str, d: f32| attr(self.doc, l, n).and_then(number).unwrap_or(d);
                        let user = |n: &str, horizontal: bool| {
                            let v = ln(n, 0.0);
                            if bbox_units { if horizontal { bbox[0] + v * bw } else { bbox[1] + v * bh } } else { v }
                        };
                        let z = |n: &str| {
                            let v = ln(n, 0.0);
                            if bbox_units { v * ((bw * bw + bh * bh) / 2.0).sqrt() } else { v }
                        };
                        Some(match le.name.as_str() {
                            "feDistantLight" => {
                                let (az, el) = (ln("azimuth", 0.0).to_radians(), ln("elevation", 0.0).to_radians());
                                Light::Distant([az.cos() * el.cos(), az.sin() * el.cos(), el.sin()])
                            }
                            "fePointLight" => Light::Point([user("x", true), user("y", false), z("z")]),
                            "feSpotLight" => Light::Spot {
                                at: [user("x", true), user("y", false), z("z")],
                                towards: [user("pointsAtX", true), user("pointsAtY", false), z("pointsAtZ")],
                                exponent: ln("specularExponent", 1.0),
                                cone: attr(self.doc, l, "limitingConeAngle").and_then(number),
                            },
                            _ => return None,
                        })
                    });
                    match light {
                        Some(light) => Op::Lighting(Box::new(Lighting {
                            specular,
                            surface_scale: num("surfaceScale", 1.0),
                            constant: if specular { num("specularConstant", 1.0) } else { num("diffuseConstant", 1.0) },
                            exponent: num("specularExponent", 1.0).clamp(1.0, 128.0),
                            color: [color.r, color.g, color.b].map(|v| v as f32 / 255.0),
                            light,
                        })),
                        // No light source: transparent black.
                        None => Op::Flood([0.0; 4]),
                    }
                }
                n if n.starts_with("fe") => Op::Pass,
                _ => continue,
            };
            // The primitive subregion, in user space.
            let region = [("x", true, false), ("y", false, false), ("width", true, true), ("height", false, true)].map(|(n, horizontal, size)| {
                let v = a(n)?;
                if bbox_units {
                    let f = number(v).map(|n| if v.trim_end().ends_with('%') { n / 100.0 } else { n })?;
                    let (origin, extent) = if horizontal { (bbox[0], bw) } else { (bbox[1], bh) };
                    Some(if size { f * extent } else { origin + f * extent })
                } else {
                    length(v, if horizontal { vw } else { vh })
                }
            });
            out.push(Primitive { op, in1: input(a("in")), in2: input(a("in2")), result: a("result").map(str::to_string), region, linear: space(c, filter_linear) });
        }
        out
    }

    /// Filter `layer` in place (the element drawn with `ctm`, bounding box
    /// `bbox`, into the pixels `dirty`); returns the pixels now drawn.
    pub(crate) fn apply_filter(&self, filter: &Filter, layer: &mut [[f32; 4]], dirty: [usize; 4], ctm: Transform, bbox: Option<[f32; 4]>, current: Color) -> [usize; 4] {
        let (width, height) = (self.width, self.height);
        let clear = |layer: &mut [[f32; 4]]| {
            for y in dirty[1]..dirty[3] {
                layer[y * width + dirty[0]..y * width + dirty[2]].fill([0.0; 4]);
            }
        };
        macro_rules! empty {
            () => {{
                clear(layer);
                return crate::CLEAN;
            }};
        }
        let [a, b, c, d, ..] = ctm.0;
        let (scale_x, scale_y) = (a.hypot(b), c.hypot(d));
        let device = |dx: f32, dy: f32| pt(a * dx + c * dy, b * dx + d * dy);
        let (prims, region, user_region) = match filter {
            Filter::Broken => empty!(),
            Filter::Css(ops) => (ops.iter().map(|op| Primitive::css(op.clone())).collect::<Vec<_>>(), None, None),
            &Filter::Element(node) => {
                let user = attr(self.doc, node, "filterUnits") == Some("userSpaceOnUse");
                let prim_bbox = attr(self.doc, node, "primitiveUnits") == Some("objectBoundingBox");
                // Bounding-box units on an element with no box: nothing to draw.
                if (!user || prim_bbox) && bbox.is_none() {
                    empty!();
                }
                let b = bbox.unwrap_or([0.0; 4]);
                let (bw, bh) = (b[2] - b[0], b[3] - b[1]);
                let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
                let region = |name: &str, default: f32, horizontal: bool| -> f32 {
                    let v = attr(self.doc, node, name);
                    if user {
                        let r = if horizontal { rw } else { rh };
                        v.and_then(|v| length(v, r)).unwrap_or(default * r)
                    } else {
                        let f = v.and_then(|v| number(v).map(|n| if v.trim_end().ends_with('%') { n / 100.0 } else { n })).unwrap_or(default);
                        if horizontal { b[0] + f * bw } else { b[1] + f * bh }
                    }
                };
                let (x, y) = (region("x", -0.1, true), region("y", -0.1, false));
                let (mut w, mut h) = (region("width", 1.2, true), region("height", 1.2, false));
                if !user {
                    (w, h) = (w - b[0], h - b[1]);
                }
                if !(w > 0.0 && h > 0.0) {
                    empty!();
                }
                let ps = self.primitives(node, current, b, prim_bbox);
                if ps.is_empty() {
                    empty!();
                }
                (ps, Some([pt(x, y), pt(x + w, y), pt(x + w, y + h), pt(x, y + h)].map(|p| ctm.apply(p))), Some([x, y, w, h]))
            }
        };
        // Work on the region's device bounds (for CSS filters, what was drawn
        // and as far as blurs and shadows can spread it).
        let bounds = |corners: &[Point; 4]| {
            let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
            for p in corners {
                (x0, y0, x1, y1) = (x0.min(p.x), y0.min(p.y), x1.max(p.x), y1.max(p.y));
            }
            (x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()).then_some([x0, y0, x1, y1])
        };
        let (mut left, mut top, mut right, mut bottom) = match &region {
            Some(corners) => {
                let Some([x0, y0, x1, y1]) = bounds(corners) else { empty!() };
                (
                    (x0.floor().max(0.0) as usize).min(width),
                    (y0.floor().max(0.0) as usize).min(height),
                    (x1.ceil().max(0.0) as usize).min(width),
                    (y1.ceil().max(0.0) as usize).min(height),
                )
            }
            None => {
                if dirty[0] >= dirty[2] || dirty[1] >= dirty[3] {
                    return crate::CLEAN;
                }
                let mut margin = 2.0f32;
                for p in &prims {
                    margin += match &p.op {
                        Op::Blur(sx, sy) => 3.0 * (sx * scale_x).max(sy * scale_y),
                        Op::DropShadow { dx, dy, sx, sy, .. } => device(*dx, *dy).len() + 3.0 * (sx * scale_x).max(sy * scale_y),
                        _ => 0.0,
                    };
                }
                let m = if margin.is_finite() { margin.min((width + height) as f32) as usize } else { width + height };
                (dirty[0].saturating_sub(m), dirty[1].saturating_sub(m), (dirty[2] + m).min(width), (dirty[3] + m).min(height))
            }
        };
        // If every primitive maps transparent black to transparent black, we
        // can intersect the work region with `dirty` expanded by the maximum
        // spatial spread of the primitives (exact, zero visual difference).
        if region.is_some() {
            let mut preserves_zero = true;
            let (mut mx, mut my) = (0usize, 0usize);
            for p in &prims {
                match &p.op {
                    Op::Pass | Op::Blend(_) | Op::Merge(_) => {}
                    Op::Blur(sx, sy) => {
                        let bx = blur_box_size(sx.max(0.0) * scale_x);
                        let by = blur_box_size(sy.max(0.0) * scale_y);
                        mx = mx.saturating_add(if bx >= 2 { 2 * bx + 1 } else { 0 });
                        my = my.saturating_add(if by >= 2 { 2 * by + 1 } else { 0 });
                    }
                    Op::Offset(dx, dy) => {
                        let d = device(*dx, *dy);
                        if d.x.is_finite() && d.y.is_finite() {
                            mx = mx.saturating_add(d.x.abs().ceil().min((width + height) as f32) as usize + 1);
                            my = my.saturating_add(d.y.abs().ceil().min((width + height) as f32) as usize + 1);
                        } else {
                            preserves_zero = false;
                        }
                    }
                    Op::DropShadow { dx, dy, sx, sy, .. } => {
                        let d = device(*dx, *dy);
                        if d.x.is_finite() && d.y.is_finite() {
                            let bx = blur_box_size(sx.max(0.0) * scale_x);
                            let by = blur_box_size(sy.max(0.0) * scale_y);
                            mx = mx.saturating_add(d.x.abs().ceil().min((width + height) as f32) as usize + if bx >= 2 { 2 * bx + 1 } else { 1 });
                            my = my.saturating_add(d.y.abs().ceil().min((width + height) as f32) as usize + if by >= 2 { 2 * by + 1 } else { 1 });
                        } else {
                            preserves_zero = false;
                        }
                    }
                    Op::Composite(op, k) if op != "arithmetic" || k[3] == 0.0 => {}
                    Op::Matrix(m) if m[19] == 0.0 => {}
                    _ => {
                        preserves_zero = false;
                        break;
                    }
                }
            }
            if preserves_zero {
                if dirty[0] >= dirty[2] || dirty[1] >= dirty[3] {
                    empty!();
                }
                left = left.max(dirty[0].saturating_sub(mx));
                top = top.max(dirty[1].saturating_sub(my));
                right = right.min(dirty[2].saturating_add(mx).min(width));
                bottom = bottom.min(dirty[3].saturating_add(my).min(height));
            }
        }
        if right <= left || bottom <= top {
            empty!();
        }
        let (w, h) = (right - left, bottom - top);
        let mut px = self.spare_filter.borrow_mut().take().unwrap_or_default();
        px.resize(w * h, [0.0; 4]);
        let mut source_img = Img { w, h, px };
        for y in 0..h {
            let src_row = &layer[(top + y) * width + left..(top + y) * width + right];
            source_img.px[y * w..(y + 1) * w].copy_from_slice(src_row);
        }
        let origin = pt(left as f32, top as f32);
        let inverse = ctm.invert().unwrap_or(Transform::IDENTITY);
        let full = [0, 0, w, h];
        // A user-space rectangle to pixels of the work image.
        let device_rect = |r: [f32; 4]| -> [usize; 4] {
            let corners = [pt(r[0], r[1]), pt(r[0] + r[2], r[1]), pt(r[0] + r[2], r[1] + r[3]), pt(r[0], r[1] + r[3])].map(|p| ctm.apply(p) - origin);
            match bounds(&corners) {
                Some([x0, y0, x1, y1]) if r[2] > 0.0 && r[3] > 0.0 => {
                    let clamp = |v: f32, max: usize| (v.max(0.0) as usize).min(max);
                    [clamp(x0.round(), w), clamp(y0.round(), h), clamp(x1.round(), w), clamp(y1.round(), h)]
                }
                _ => [0; 4],
            }
        };
        let alpha_of = |img: &Img| Img { w: img.w, h: img.h, px: img.px.iter().map(|p| [0.0, 0.0, 0.0, p[3]]).collect() };
        // The last primitive reading each named result: a result is kept
        // only until then, and only so many at once (each is a whole image).
        let mut last_use: HashMap<&str, usize> = HashMap::new();
        let mut needs_source = false;
        for (i, p) in prims.iter().enumerate() {
            let merged: &[Input] = if let Op::Merge(list) = &p.op { list } else { &[] };
            for input in [&p.in1, &p.in2].into_iter().chain(merged) {
                match input {
                    Input::Named(n) => {
                        last_use.insert(n, i);
                    }
                    Input::Source | Input::SourceAlpha => needs_source = true,
                    Input::Previous => {}
                }
            }
        }
        let mut results: HashMap<String, Res> = HashMap::new();
        let (source, mut previous) = if needs_source {
            let prev = Res { img: source_img.clone(), rect: full, linear: false };
            (Some(source_img), prev)
        } else {
            (None, Res { img: source_img, rect: full, linear: false })
        };
        for (i, p) in prims.iter().enumerate() {
            // Each primitive is paid for by its area and per-pixel cost.
            if !self.spend((w * h) as u64 * cost(&p.op) / crate::PIXELS_PER_UNIT) {
                empty!();
            }
            // The subregion: the union of the inputs' by default, the filter
            // region for primitives without inputs, else what is given.
            let inputs: Vec<&Input> = match &p.op {
                // feTile is special: it fills the filter region by default.
                Op::Flood(_) | Op::Turbulence { .. } | Op::Tile => Vec::new(),
                Op::Merge(list) => list.iter().collect(),
                Op::Composite(..) | Op::Blend(_) | Op::Displacement { .. } => vec![&p.in1, &p.in2],
                _ => vec![&p.in1],
            };
            let rect_of = |inp: &Input| match inp {
                Input::Source | Input::SourceAlpha => full,
                Input::Previous => previous.rect,
                Input::Named(n) => results.get(n).unwrap_or(&previous).rect,
            };
            let rect = match (p.region.iter().any(Option::is_some), user_region) {
                (true, Some(r)) => device_rect([p.region[0].unwrap_or(r[0]), p.region[1].unwrap_or(r[1]), p.region[2].unwrap_or(r[2]), p.region[3].unwrap_or(r[3])]),
                _ if inputs.is_empty() => full,
                _ => inputs.iter().map(|inp| rect_of(inp)).fold([w, h, 0, 0], |a, r| [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[2]), a[3].max(r[3])]),
            };
            // An input in this primitive's colour space, and its subregion.
            // For single-input primitives taking `Input::Previous`, move the
            // buffer instead of cloning the full image.
            let take_single = |prev: &mut Res, inp: &Input| -> (Img, [usize; 4]) {
                match inp {
                    Input::Source => {
                        let s = source.as_ref().unwrap();
                        (if p.linear { convert(s.clone(), true) } else { s.clone() }, full)
                    }
                    Input::SourceAlpha => (alpha_of(source.as_ref().unwrap()), full),
                    Input::Previous => {
                        let img = std::mem::replace(&mut prev.img, Img { w: 0, h: 0, px: Vec::new() });
                        (if prev.linear == p.linear { img } else { convert(img, p.linear) }, prev.rect)
                    }
                    Input::Named(n) => {
                        let res = results.get(n).unwrap_or(prev);
                        (if res.linear == p.linear { res.img.clone() } else { convert(res.img.clone(), p.linear) }, res.rect)
                    }
                }
            };
            let get = |prev: &Res, inp: &Input| -> (Img, [usize; 4]) {
                let res = match inp {
                    Input::Source => {
                        let s = source.as_ref().unwrap();
                        return (if p.linear { convert(s.clone(), true) } else { s.clone() }, full);
                    }
                    Input::SourceAlpha => return (alpha_of(source.as_ref().unwrap()), full),
                    Input::Previous => prev,
                    Input::Named(n) => results.get(n).unwrap_or(prev),
                };
                (if res.linear == p.linear { res.img.clone() } else { convert(res.img.clone(), p.linear) }, res.rect)
            };
            let in_space = |color: [f32; 4]| if p.linear { premultiplied_linear(color) } else { color };
            let mut out = match &p.op {
                Op::Pass => take_single(&mut previous, &p.in1).0,
                Op::Blur(sx, sy) => blur(take_single(&mut previous, &p.in1).0, sx * scale_x, sy * scale_y),
                Op::Offset(dx, dy) => offset(&get(&previous, &p.in1).0, device(*dx, *dy)),
                Op::Flood(color) => Img { w, h, px: vec![in_space(*color); w * h] },
                Op::Composite(operator, k) => composite(&get(&previous, &p.in1).0, &get(&previous, &p.in2).0, operator, *k),
                Op::Merge(inputs) => {
                    let mut acc = Img::empty(w, h);
                    for inp in inputs {
                        acc = composite(&get(&previous, inp).0, &acc, "over", [0.0; 4]);
                    }
                    acc
                }
                Op::Blend(mode) => blend(&get(&previous, &p.in1).0, &get(&previous, &p.in2).0, mode),
                Op::Matrix(m) => matrix(take_single(&mut previous, &p.in1).0, m),
                Op::DropShadow { dx, dy, sx, sy, color } => {
                    let input = take_single(&mut previous, &p.in1).0;
                    let shadow = blur(alpha_of(&input), sx * scale_x, sy * scale_y);
                    let mut shadow = offset(&shadow, device(*dx, *dy));
                    let color = in_space(*color);
                    for px in &mut shadow.px {
                        *px = color.map(|v| v * px[3]);
                    }
                    composite(&input, &shadow, "over", [0.0; 4])
                }
                Op::ComponentTransfer(funcs) => component_transfer(take_single(&mut previous, &p.in1).0, funcs),
                Op::Morphology { dilate, rx, ry } => {
                    let input = take_single(&mut previous, &p.in1).0;
                    let (rx, ry) = (rx * scale_x, ry * scale_y);
                    // Negative radii, or none at all, disable the primitive.
                    if !(rx >= 0.0 && ry >= 0.0) || (rx == 0.0 && ry == 0.0) {
                        input
                    } else {
                        morphology(input, *dilate, rx.round() as usize, ry.round() as usize)
                    }
                }
                Op::Convolve(cm) => convolve_matrix(&get(&previous, &p.in1).0, cm),
                Op::Displacement { scale, x, y } => {
                    let (input, map) = (get(&previous, &p.in1).0, get(&previous, &p.in2).0);
                    displace(&input, &map, scale * scale_x, scale * scale_y, *x, *y)
                }
                Op::Tile => {
                    let (input, from) = get(&previous, &p.in1);
                    tile(&input, from)
                }
                Op::Turbulence { base, octaves, seed, fractal, stitch } => {
                    let noise = Turbulence::new(*seed);
                    let tile = user_region.map(|r| {
                        [p.region[0].unwrap_or(r[0]), p.region[1].unwrap_or(r[1]), p.region[2].unwrap_or(r[2]), p.region[3].unwrap_or(r[3])]
                    });
                    let mut img = Img::empty(w, h);
                    for y in rect[1]..rect[3] {
                        for x in rect[0]..rect[2] {
                            let q = inverse.apply(pt(x as f32 + 0.5, y as f32 + 0.5) + origin);
                            let v = [0, 1, 2, 3].map(|ch| {
                                let n = noise.turbulence(ch, [q.x as f64, q.y as f64], *base, *octaves, *fractal, if *stitch { tile } else { None });
                                (if *fractal { (n + 1.0) / 2.0 } else { n }).clamp(0.0, 1.0) as f32
                            });
                            img.px[y * w + x] = [v[0] * v[3], v[1] * v[3], v[2] * v[3], v[3]];
                        }
                    }
                    img
                }
                Op::Lighting(l) => {
                    let input = get(&previous, &p.in1).0;
                    let color = if p.linear { l.color.map(to_linear) } else { l.color };
                    let z_scale = ((scale_x * scale_x + scale_y * scale_y) / 2.0).sqrt();
                    let place = |q: [f32; 3]| {
                        let d = ctm.apply(pt(q[0], q[1])) - origin;
                        [d.x, d.y, q[2] * z_scale]
                    };
                    let light = match &l.light {
                        Light::Distant(v) => Light::Distant(*v),
                        Light::Point(at) => Light::Point(place(*at)),
                        Light::Spot { at, towards, exponent, cone } => Light::Spot { at: place(*at), towards: place(*towards), exponent: *exponent, cone: *cone },
                    };
                    lighting(&input, l, &light, color)
                }
            };
            // Only the subregion shows.
            if rect != full {
                for y in 0..h {
                    if y < rect[1] || y >= rect[3] {
                        out.px[y * w..(y + 1) * w].fill([0.0; 4]);
                    } else {
                        out.px[y * w..y * w + rect[0]].fill([0.0; 4]);
                        out.px[y * w + rect[2]..(y + 1) * w].fill([0.0; 4]);
                    }
                }
            }
            let res = Res { img: out, rect, linear: p.linear };
            results.retain(|n, _| last_use.get(n.as_str()).is_some_and(|&u| u > i));
            // Kept if read later, while there is room (a reference to one not
            // kept falls back to the previous result).
            if let Some(name) = p.result.as_ref().filter(|n| last_use.get(n.as_str()).is_some_and(|&u| u > i)) {
                if results.len() < MAX_RESULTS || results.contains_key(name) {
                    results.insert(name.clone(), res.clone());
                }
            }
            self.peak_results.set(self.peak_results.get().max(results.len()));
            previous = res;
        }
        let result = if previous.linear { convert(previous.img, false) } else { previous.img };
        // Back into a full layer, clipped to the filter region.
        clear(layer);
        let aligned = b == 0.0 && c == 0.0;
        match region {
            None => {
                for y in 0..h {
                    layer[(top + y) * width + left..(top + y) * width + right].copy_from_slice(&result.px[y * w..(y + 1) * w]);
                }
            }
            Some(corners) if aligned => {
                let rel = corners.map(|q| q - origin);
                let rx0 = rel[0].x.min(rel[2].x);
                let rx1 = rel[0].x.max(rel[2].x);
                let ry0 = rel[0].y.min(rel[2].y);
                let ry1 = rel[0].y.max(rel[2].y);
                let full_x0 = (rx0.ceil().max(0.0) as usize).min(w);
                let full_x1 = (rx1.floor().max(0.0) as usize).min(w);
                for y in 0..h {
                    let ky = ((y as f32 + 1.0).min(ry1) - (y as f32).max(ry0)).clamp(0.0, 1.0);
                    if ky <= 0.0 {
                        continue;
                    }
                    let dst_row = &mut layer[(top + y) * width + left..(top + y) * width + right];
                    let src_row = &result.px[y * w..(y + 1) * w];
                    if ky >= 1.0 && full_x0 < full_x1 {
                        for x in 0..full_x0 {
                            let kx = ((x as f32 + 1.0).min(rx1) - (x as f32).max(rx0)).clamp(0.0, 1.0);
                            if kx > 0.0 {
                                dst_row[x] = src_row[x].map(|v| v * kx);
                            }
                        }
                        dst_row[full_x0..full_x1].copy_from_slice(&src_row[full_x0..full_x1]);
                        for x in full_x1..w {
                            let kx = ((x as f32 + 1.0).min(rx1) - (x as f32).max(rx0)).clamp(0.0, 1.0);
                            if kx > 0.0 {
                                dst_row[x] = src_row[x].map(|v| v * kx);
                            }
                        }
                    } else {
                        for x in 0..w {
                            let kx = ((x as f32 + 1.0).min(rx1) - (x as f32).max(rx0)).clamp(0.0, 1.0);
                            let k = kx * ky;
                            if k > 0.0 {
                                dst_row[x] = src_row[x].map(|v| v * k);
                            }
                        }
                    }
                }
            }
            Some(corners) => {
                let mut m = Mask::new(w, h);
                m.polygon(&corners.map(|q| q - origin));
                let cover = m.finish(FillRule::NonZero).data;
                for y in 0..h {
                    for x in 0..w {
                        let k = cover[y * w + x];
                        if k > 0.0 {
                            layer[(top + y) * width + left + x] = result.px[y * w + x].map(|v| v * k);
                        }
                    }
                }
            }
        }
        *self.spare_filter.borrow_mut() = Some(result.px);
        [left, top, right, bottom]
    }
}

/// Named results kept at once.
const MAX_RESULTS: usize = 16;

/// Rough work per pixel of a primitive, in pixel visits (copying inputs
/// included): a filter pays for what its primitives really do.
fn cost(op: &Op) -> u64 {
    match op {
        Op::Pass | Op::Flood(_) => 1,
        Op::Offset(..) | Op::Matrix(_) | Op::ComponentTransfer(_) | Op::Tile => 2,
        Op::Composite(..) | Op::Blend(_) | Op::Displacement { .. } => 3,
        Op::Merge(list) => 1 + 2 * list.len() as u64,
        Op::Blur(..) => 8,
        Op::DropShadow { .. } => 12,
        Op::Morphology { .. } | Op::Lighting(_) => 16,
        Op::Convolve(cm) => 2 + (cm.order.0 * cm.order.1) as u64,
        Op::Turbulence { octaves, .. } => 1 + 16 * u64::from((*octaves).max(1)),
    }
}

/// A primitive's result: its image, subregion (x0 y0 x1 y1 in pixels) and
/// colour space.
#[derive(Clone)]
struct Res {
    img: Img,
    rect: [usize; 4],
    linear: bool,
}

pub(crate) fn to_linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

pub(crate) fn to_srgb(c: f32) -> f32 {
    if c <= 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
}

/// A premultiplied sRGB colour in linearRGB.
fn premultiplied_linear(p: [f32; 4]) -> [f32; 4] {
    let a = p[3];
    if a <= 0.0 {
        return [0.0; 4];
    }
    [to_linear(p[0] / a) * a, to_linear(p[1] / a) * a, to_linear(p[2] / a) * a, a]
}

/// Convert a premultiplied image between sRGB and linearRGB.
fn convert(mut img: Img, linear: bool) -> Img {
    let f = if linear { to_linear } else { to_srgb };
    for p in &mut img.px {
        let a = p[3];
        if a > 0.0 {
            for c in &mut p[..3] {
                *c = f((*c / a).clamp(0.0, 1.0)) * a;
            }
        }
    }
    img
}

fn unpremultiply(p: [f32; 4]) -> [f32; 4] {
    let a = p[3];
    if a > 0.0 { [(p[0] / a).min(1.0), (p[1] / a).min(1.0), (p[2] / a).min(1.0), a] } else { [0.0; 4] }
}

fn premultiply(c: [f32; 4]) -> [f32; 4] {
    let c = c.map(|v| v.clamp(0.0, 1.0));
    [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]]
}

fn component_transfer(mut img: Img, funcs: &[Transfer; 4]) -> Img {
    for p in &mut img.px {
        let c = unpremultiply(*p);
        *p = premultiply([0, 1, 2, 3].map(|k| funcs[k].apply(c[k])));
    }
    img
}

/// Erode (minimum) or dilate (maximum) over a (2rx+1) x (2ry+1) window,
/// per premultiplied channel; pixels outside the image are ignored. Uses
/// the van Herk/Gil-Werman algorithm: O(1) per pixel for any radius.
fn morphology(mut img: Img, dilate: bool, rx: usize, ry: usize) -> Img {
    let (op, neutral): (fn(f32, f32) -> f32, f32) = if dilate { (f32::max, f32::NEG_INFINITY) } else { (f32::min, f32::INFINITY) };
    for (r, horizontal) in [(rx, true), (ry, false)] {
        if r == 0 {
            continue;
        }
        let (n, lines) = if horizontal { (img.w, img.h) } else { (img.h, img.w) };
        let r = r.min(n);
        let k = 2 * r + 1;
        let len = n + 2 * r;
        let (mut pad, mut g, mut hh) = (vec![neutral; len], vec![0.0f32; len], vec![0.0f32; len]);
        for line in 0..lines {
            let index = |i: usize| if horizontal { line * img.w + i } else { i * img.w + line };
            for ch in 0..4 {
                for i in 0..n {
                    pad[r + i] = img.px[index(i)][ch];
                }
                for j in 0..len {
                    g[j] = if j % k == 0 { pad[j] } else { op(g[j - 1], pad[j]) };
                }
                for j in (0..len).rev() {
                    hh[j] = if j == len - 1 || (j + 1) % k == 0 { pad[j] } else { op(hh[j + 1], pad[j]) };
                }
                for i in 0..n {
                    let v = op(hh[i], g[(i + k - 1).min(len - 1)]);
                    img.px[index(i)][ch] = if v.is_finite() { v } else { 0.0 };
                }
            }
        }
    }
    img
}

fn convolve_matrix(img: &Img, cm: &Convolve) -> Img {
    let (w, h) = (img.w as isize, img.h as isize);
    let (ox, oy) = cm.order;
    let at = |x: isize, y: isize| -> [f32; 4] {
        let (x, y) = match cm.edge {
            Edge::Duplicate => (x.clamp(0, w - 1), y.clamp(0, h - 1)),
            Edge::Wrap => (x.rem_euclid(w), y.rem_euclid(h)),
            Edge::None if x < 0 || y < 0 || x >= w || y >= h => return [0.0; 4],
            Edge::None => (x, y),
        };
        let p = img.px[(y * w + x) as usize];
        if cm.preserve_alpha { unpremultiply(p) } else { p }
    };
    let mut out = Img::empty(img.w, img.h);
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0.0f32; 4];
            for i in 0..oy {
                for j in 0..ox {
                    let k = cm.kernel[(oy - 1 - i) * ox + (ox - 1 - j)];
                    if k != 0.0 {
                        let s = at(x - cm.target.0 as isize + j as isize, y - cm.target.1 as isize + i as isize);
                        for c in 0..4 {
                            sum[c] += s[c] * k;
                        }
                    }
                }
            }
            let i = (y * w + x) as usize;
            out.px[i] = if cm.preserve_alpha {
                let a = img.px[i][3];
                premultiply([sum[0] / cm.divisor + cm.bias, sum[1] / cm.divisor + cm.bias, sum[2] / cm.divisor + cm.bias, a])
            } else {
                let a = (sum[3] / cm.divisor + cm.bias).clamp(0.0, 1.0);
                let c = |v: f32| (v / cm.divisor + cm.bias * a).clamp(0.0, a);
                [c(sum[0]), c(sum[1]), c(sum[2]), a]
            };
        }
    }
    out
}

/// feDisplacementMap: `P'(x,y) = P(x + sx (XC(x,y) - 0.5), y + sy (YC(x,y) - 0.5))`
/// with the map's unpremultiplied channels.
fn displace(input: &Img, map: &Img, sx: f32, sy: f32, cx: usize, cy: usize) -> Img {
    let mut out = Img::empty(input.w, input.h);
    for y in 0..input.h {
        for x in 0..input.w {
            let m = unpremultiply(map.px[y * input.w + x]);
            let px = (x as f32 + sx * (m[cx] - 0.5)).floor();
            let py = (y as f32 + sy * (m[cy] - 0.5)).floor();
            if px >= 0.0 && py >= 0.0 && (px as usize) < input.w && (py as usize) < input.h {
                out.px[y * input.w + x] = input.px[py as usize * input.w + px as usize];
            }
        }
    }
    out
}

/// feTile: repeat the input's subregion `from` over the plane.
fn tile(input: &Img, from: [usize; 4]) -> Img {
    let (tw, th) = (from[2].saturating_sub(from[0]), from[3].saturating_sub(from[1]));
    if tw == 0 || th == 0 {
        return Img::empty(input.w, input.h);
    }
    let mut out = Img::empty(input.w, input.h);
    for y in 0..input.h {
        let sy = from[1] + (y as isize - from[1] as isize).rem_euclid(th as isize) as usize;
        for x in 0..input.w {
            let sx = from[0] + (x as isize - from[0] as isize).rem_euclid(tw as isize) as usize;
            out.px[y * input.w + x] = input.px[sy * input.w + sx];
        }
    }
    out
}

/// Diffuse or specular lighting of the input's alpha as a height map, with
/// the light in work-image pixels (Filter Effects 1, 9.9, 9.20 and 9.19).
fn lighting(input: &Img, l: &Lighting, light: &Light, color: [f32; 3]) -> Img {
    let (w, h) = (input.w as isize, input.h as isize);
    let alpha = |x: isize, y: isize| input.px[(y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize][3];
    let normalize = |v: [f32; 3]| {
        let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        if n > 0.0 { v.map(|c| c / n) } else { [0.0, 0.0, 1.0] }
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let spot_axis = match light {
        Light::Spot { at, towards, .. } => normalize([towards[0] - at[0], towards[1] - at[1], towards[2] - at[2]]),
        _ => [0.0; 3],
    };
    let mut out = Img::empty(input.w, input.h);
    for y in 0..h {
        for x in 0..w {
            // Sobel normal (edges repeat the outermost pixels).
            let i = |dx: isize, dy: isize| alpha(x + dx, y + dy);
            let nx = -l.surface_scale / 4.0 * ((i(1, -1) + 2.0 * i(1, 0) + i(1, 1)) - (i(-1, -1) + 2.0 * i(-1, 0) + i(-1, 1)));
            let ny = -l.surface_scale / 4.0 * ((i(-1, 1) + 2.0 * i(0, 1) + i(1, 1)) - (i(-1, -1) + 2.0 * i(0, -1) + i(1, -1)));
            let n = normalize([nx, ny, 1.0]);
            let surface = [x as f32 + 0.5, y as f32 + 0.5, l.surface_scale * i(0, 0)];
            let (lv, lc) = match light {
                Light::Distant(v) => (*v, color),
                Light::Point(at) => (normalize([at[0] - surface[0], at[1] - surface[1], at[2] - surface[2]]), color),
                Light::Spot { at, exponent, cone, .. } => {
                    let lv = normalize([at[0] - surface[0], at[1] - surface[1], at[2] - surface[2]]);
                    let minus_l_dot_s = -dot(lv, spot_axis);
                    let lit = minus_l_dot_s > 0.0 && cone.is_none_or(|c| minus_l_dot_s >= c.abs().min(90.0).to_radians().cos());
                    let k = if lit { minus_l_dot_s.powf(*exponent) } else { 0.0 };
                    (lv, color.map(|c| c * k))
                }
            };
            out.px[(y * w + x) as usize] = if l.specular {
                let hv = normalize([lv[0], lv[1], lv[2] + 1.0]);
                let k = l.constant * dot(n, hv).max(0.0).powf(l.exponent);
                let c = lc.map(|c| (c * k).clamp(0.0, 1.0));
                // As in browsers, the colour is used as premultiplied by its maximum.
                [c[0], c[1], c[2], c[0].max(c[1]).max(c[2])]
            } else {
                let k = l.constant * dot(n, lv).max(0.0);
                let c = lc.map(|c| (c * k).clamp(0.0, 1.0));
                [c[0], c[1], c[2], 1.0]
            };
        }
    }
    out
}

/// The feTurbulence reference implementation (Filter Effects 1, 9.21).
struct Turbulence {
    lattice: [usize; 2 * 256 + 2],
    gradient: Vec<[[f64; 2]; 2 * 256 + 2]>,
}

impl Turbulence {
    const B: usize = 0x100;
    const BM: i64 = 0xff;
    const PERLIN_N: f64 = 4096.0;

    fn new(seed: i64) -> Turbulence {
        const M: i64 = 2147483647;
        let random = |s: i64| {
            let r = 16807 * (s % 127773) - 2836 * (s / 127773);
            if r <= 0 { r + M } else { r }
        };
        let mut seed = if seed <= 0 { -(seed % (M - 1)) + 1 } else { seed };
        if seed > M - 1 {
            seed = M - 1;
        }
        let b = Self::B;
        let mut lattice = [0usize; 2 * 256 + 2];
        let mut gradient = vec![[[0.0f64; 2]; 2 * 256 + 2]; 4];
        for g in gradient.iter_mut() {
            for (i, cell) in g.iter_mut().enumerate().take(b) {
                lattice[i] = i;
                for v in cell.iter_mut() {
                    seed = random(seed);
                    *v = ((seed % (2 * b as i64)) - b as i64) as f64 / b as f64;
                }
                let s = (cell[0] * cell[0] + cell[1] * cell[1]).sqrt();
                if s > 0.0 {
                    cell[0] /= s;
                    cell[1] /= s;
                }
            }
        }
        for i in (1..b).rev() {
            seed = random(seed);
            let j = (seed % b as i64) as usize;
            lattice.swap(i, j);
        }
        for i in 0..b + 2 {
            lattice[b + i] = lattice[i];
            for g in gradient.iter_mut() {
                g[b + i] = g[i];
            }
        }
        Turbulence { lattice, gradient }
    }

    fn noise2(&self, channel: usize, vec: [f64; 2], stitch: Option<&[i64; 4]>) -> f64 {
        let t = vec[0] + Self::PERLIN_N;
        let mut bx0 = (t as i64) & Self::BM;
        let mut bx1 = (bx0 + 1) & Self::BM;
        let rx0 = t - (t as i64) as f64;
        let rx1 = rx0 - 1.0;
        let t = vec[1] + Self::PERLIN_N;
        let mut by0 = (t as i64) & Self::BM;
        let mut by1 = (by0 + 1) & Self::BM;
        let ry0 = t - (t as i64) as f64;
        let ry1 = ry0 - 1.0;
        // Stitching: [width, height, wrap x, wrap y].
        if let Some(&[sw, sh, wx, wy]) = stitch {
            if bx0 >= wx {
                bx0 = bx0.wrapping_sub(sw);
            }
            if bx1 >= wx {
                bx1 = bx1.wrapping_sub(sw);
            }
            if by0 >= wy {
                by0 = by0.wrapping_sub(sh);
            }
            if by1 >= wy {
                by1 = by1.wrapping_sub(sh);
            }
        }
        let (bx0, bx1, by0, by1) = ((bx0 & Self::BM) as usize, (bx1 & Self::BM) as usize, (by0 & Self::BM) as usize, (by1 & Self::BM) as usize);
        let i = self.lattice[bx0];
        let j = self.lattice[bx1];
        let (b00, b10, b01, b11) = (self.lattice[i + by0], self.lattice[j + by0], self.lattice[i + by1], self.lattice[j + by1]);
        let curve = |t: f64| t * t * (3.0 - 2.0 * t);
        let lerp = |t: f64, a: f64, b: f64| a + t * (b - a);
        let (sx, sy) = (curve(rx0), curve(ry0));
        let g = &self.gradient[channel];
        let u = rx0 * g[b00][0] + ry0 * g[b00][1];
        let v = rx1 * g[b10][0] + ry0 * g[b10][1];
        let a = lerp(sx, u, v);
        let u = rx0 * g[b01][0] + ry1 * g[b01][1];
        let v = rx1 * g[b11][0] + ry1 * g[b11][1];
        let b = lerp(sx, u, v);
        lerp(sy, a, b)
    }

    /// The summed noise at `point` (user space); `tile` (x y w h) enables stitching.
    fn turbulence(&self, channel: usize, point: [f64; 2], base: (f32, f32), octaves: u32, fractal: bool, tile: Option<[f32; 4]>) -> f64 {
        let (mut fx, mut fy) = (base.0 as f64, base.1 as f64);
        let mut stitch = None;
        if let Some([tx, ty, tw, th]) = tile.map(|t| t.map(f64::from)) {
            let adjust = |f: f64, size: f64| {
                if f == 0.0 || size <= 0.0 {
                    return f;
                }
                let (lo, hi) = ((size * f).floor() / size, (size * f).ceil() / size);
                if lo > 0.0 && f / lo < hi / f { lo } else { hi }
            };
            fx = adjust(fx, tw);
            fy = adjust(fy, th);
            let sw = (tw * fx + 0.5) as i64;
            let sh = (th * fy + 0.5) as i64;
            stitch = Some([sw, sh, ((tx * fx + Self::PERLIN_N) as i64).wrapping_add(sw), ((ty * fy + Self::PERLIN_N) as i64).wrapping_add(sh)]);
        }
        let mut sum = 0.0;
        let mut vec = [point[0] * fx, point[1] * fy];
        let mut ratio = 1.0;
        for _ in 0..octaves {
            let n = self.noise2(channel, vec, stitch.as_ref());
            sum += if fractal { n } else { n.abs() } / ratio;
            vec = [vec[0] * 2.0, vec[1] * 2.0];
            ratio *= 2.0;
            if let Some(s) = &mut stitch {
                let p = Self::PERLIN_N as i64;
                *s = [s[0].wrapping_mul(2), s[1].wrapping_mul(2), s[2].wrapping_mul(2).wrapping_sub(p), s[3].wrapping_mul(2).wrapping_sub(p)];
            }
        }
        sum
    }
}

#[inline]
fn blur_box_size(s: f32) -> usize {
    ((s * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0 + 0.5).floor() as usize).min(500)
}

#[inline]
fn is_nonzero_px(p: &[f32; 4]) -> bool {
    p[3] != 0.0 || p[0] != 0.0 || p[1] != 0.0 || p[2] != 0.0
}

/// Three box blurs approximating a Gaussian (Filter Effects 1, 9.7).
fn blur(mut img: Img, sx: f32, sy: f32) -> Img {
    let dx = blur_box_size(sx.max(0.0));
    let dy = blur_box_size(sy.max(0.0));
    if (dx < 2 && dy < 2) || img.w == 0 || img.h == 0 {
        return img;
    }
    let (w, h) = (img.w, img.h);
    // Find per-row non-zero x-bounds once so empty rows and margins are skipped.
    let mut row_bounds = vec![(w, 0usize); h];
    let mut any = false;
    for y in 0..h {
        let row = &img.px[y * w..(y + 1) * w];
        if let Some(first) = row.iter().position(is_nonzero_px) {
            let last = row.iter().rposition(is_nonzero_px).unwrap() + 1;
            row_bounds[y] = (first, last);
            any = true;
        }
    }
    if !any {
        return img;
    }
    if dx >= 2 {
        let passes = if dx % 2 == 1 {
            [(dx, dx / 2), (dx, dx / 2), (dx, dx / 2)]
        } else {
            [(dx, dx / 2), (dx, dx / 2 - 1), (dx + 1, dx / 2)]
        };
        let mut buf = vec![[0.0f32; 4]; w];
        for (d, r) in passes {
            box_pass_h(&mut img, &mut row_bounds, &mut buf, d, r);
        }
    }
    if dy >= 2 {
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (w, 0usize, h, 0usize);
        for (y, &(x0, x1)) in row_bounds.iter().enumerate() {
            if x0 < x1 {
                min_x = min_x.min(x0);
                max_x = max_x.max(x1);
                min_y = min_y.min(y);
                max_y = max_y.max(y + 1);
            }
        }
        if min_x < max_x && min_y < max_y {
            let passes = if dy % 2 == 1 {
                [(dy, dy / 2), (dy, dy / 2), (dy, dy / 2)]
            } else {
                [(dy, dy / 2), (dy, dy / 2 - 1), (dy + 1, dy / 2)]
            };
            let span = max_x - min_x;
            let active_px: usize = row_bounds.iter().map(|&(a, b)| b.saturating_sub(a)).sum();
            let max_ring = (dy / 2 + 1) * span;
            let mut ring = vec![[0.0f32; 4]; max_ring];
            if dy <= 15 && active_px.saturating_mul(dy) < span.saturating_mul(max_y - min_y) {
                let mut new_bounds = vec![(w, 0usize); h];
                for (d, r) in passes {
                    box_pass_v_sparse(&mut img, &mut row_bounds, &mut new_bounds, &mut ring, min_x, max_x, d, r);
                    std::mem::swap(&mut row_bounds, &mut new_bounds);
                }
            } else {
                let mut sum = vec![[0.0f32; 4]; span];
                let mut y_range = (min_y, max_y);
                for (d, r) in passes {
                    y_range = box_pass_v(&mut img, &mut ring, &mut sum, min_x, max_x, y_range, d, r);
                }
            }
        }
    }
    img
}

/// Horizontal box pass over `[i - r, i - r + d)`, skipping empty rows and margins.
fn box_pass_h(img: &mut Img, row_bounds: &mut [(usize, usize)], buf: &mut [[f32; 4]], d: usize, r: usize) {
    let (w, h) = (img.w, img.h);
    let inv = 1.0 / d as f32;
    let d_isize = d as isize;
    let r_isize = r as isize;
    let w_isize = w as isize;
    for y in 0..h {
        let (x0, x1) = row_bounds[y];
        if x0 >= x1 {
            continue;
        }
        let start = (x0 + r).saturating_sub(d - 1);
        let end = (x1 + r).min(w);
        let row = &mut img.px[y * w..(y + 1) * w];
        let mut sum = [0.0f32; 4];
        let init_lo = (start as isize - r_isize).max(0) as usize;
        let init_hi = (start as isize - r_isize + d_isize).clamp(0, w_isize) as usize;
        for px in &row[init_lo..init_hi] {
            sum[0] += px[0];
            sum[1] += px[1];
            sum[2] += px[2];
            sum[3] += px[3];
        }
        for i in start..end {
            buf[i] = [sum[0] * inv, sum[1] * inv, sum[2] * inv, sum[3] * inv];
            let out_i = i as isize - r_isize;
            let in_i = out_i + d_isize;
            if out_i >= 0 && out_i < w_isize {
                let p = row[out_i as usize];
                sum[0] -= p[0];
                sum[1] -= p[1];
                sum[2] -= p[2];
                sum[3] -= p[3];
            }
            if in_i >= 0 && in_i < w_isize {
                let p = row[in_i as usize];
                sum[0] += p[0];
                sum[1] += p[1];
                sum[2] += p[2];
                sum[3] += p[3];
            }
        }
        row[start..end].copy_from_slice(&buf[start..end]);
        row_bounds[y] = (start, end);
    }
}

/// Sparse vertical box pass for small `d` when active pixels occupy only a
/// small fraction of the bounding box (e.g. diagonal curves/strokes).
#[allow(clippy::too_many_arguments)]
fn box_pass_v_sparse(
    img: &mut Img,
    row_bounds: &[(usize, usize)],
    new_bounds: &mut [(usize, usize)],
    ring: &mut [[f32; 4]],
    min_x: usize,
    max_x: usize,
    d: usize,
    r: usize,
) {
    let (w, h) = (img.w, img.h);
    let span = max_x - min_x;
    let inv = 1.0 / d as f32;
    let ring_len = r + 1;
    let d_isize = d as isize;
    let r_isize = r as isize;
    let h_isize = h as isize;
    for y in 0..h {
        let lo = (y as isize - r_isize).max(0) as usize;
        let hi = (y as isize - r_isize + d_isize).clamp(0, h_isize) as usize;
        let (mut rx0, mut rx1) = (w, 0usize);
        for &(a, b) in &row_bounds[lo..hi] {
            if a < b {
                rx0 = rx0.min(a);
                rx1 = rx1.max(b);
            }
        }
        new_bounds[y] = (rx0, rx1);
        if rx0 < rx1 {
            let slot = y % ring_len;
            let dst = &mut ring[slot * span + (rx0 - min_x)..slot * span + (rx1 - min_x)];
            dst.fill([0.0; 4]);
            for sy in lo..hi {
                let (a, b) = row_bounds[sy];
                if a < b {
                    let src = &img.px[sy * w + a..sy * w + b];
                    let off = a - rx0;
                    for (acc, p) in dst[off..off + (b - a)].iter_mut().zip(src) {
                        acc[0] += p[0];
                        acc[1] += p[1];
                        acc[2] += p[2];
                        acc[3] += p[3];
                    }
                }
            }
            for p in dst.iter_mut() {
                p[0] *= inv;
                p[1] *= inv;
                p[2] *= inv;
                p[3] *= inv;
            }
        }
        if y >= r {
            let fy = y - r;
            let (fx0, fx1) = new_bounds[fy];
            if fx0 < fx1 {
                let fslot = fy % ring_len;
                img.px[fy * w + fx0..fy * w + fx1].copy_from_slice(&ring[fslot * span + (fx0 - min_x)..fslot * span + (fx1 - min_x)]);
            }
        }
    }
    let flush_from = h.saturating_sub(r);
    for fy in flush_from..h {
        let (fx0, fx1) = new_bounds[fy];
        if fx0 < fx1 {
            let fslot = fy % ring_len;
            img.px[fy * w + fx0..fy * w + fx1].copy_from_slice(&ring[fslot * span + (fx0 - min_x)..fslot * span + (fx1 - min_x)]);
        }
    }
}

/// In-place row-major vertical box pass over `[y - r, y - r + d)` for
/// `x in min_x..max_x`, using a small `(r + 1)`-row ring buffer instead of a
/// full-image temporary buffer. Returns the new active `(y0, y1)` range.
#[allow(clippy::too_many_arguments)]
fn box_pass_v(
    img: &mut Img,
    ring: &mut [[f32; 4]],
    sum: &mut [[f32; 4]],
    min_x: usize,
    max_x: usize,
    y_range: (usize, usize),
    d: usize,
    r: usize,
) -> (usize, usize) {
    let (w, h) = (img.w, img.h);
    let span = max_x - min_x;
    let inv = 1.0 / d as f32;
    let d_isize = d as isize;
    let r_isize = r as isize;
    let h_isize = h as isize;
    let y_start = (y_range.0 + r).saturating_sub(d - 1);
    let y_end = (y_range.1 + r).min(h);
    if y_start >= y_end || span == 0 {
        return (y_start, y_end);
    }
    let ring_len = r + 1;
    sum.fill([0.0; 4]);
    let init_lo = (y_start as isize - r_isize).max(0) as usize;
    let init_hi = (y_start as isize - r_isize + d_isize).clamp(0, h_isize) as usize;
    for sy in init_lo..init_hi {
        let src = &img.px[sy * w + min_x..sy * w + max_x];
        for (s, p) in sum.iter_mut().zip(src) {
            s[0] += p[0];
            s[1] += p[1];
            s[2] += p[2];
            s[3] += p[3];
        }
    }
    for y in y_start..y_end {
        let slot = (y - y_start) % ring_len;
        let ring_row = &mut ring[slot * span..(slot + 1) * span];
        for (d_px, s) in ring_row.iter_mut().zip(sum.iter()) {
            *d_px = [s[0] * inv, s[1] * inv, s[2] * inv, s[3] * inv];
        }
        let out_y = y as isize - r_isize;
        let in_y = out_y + d_isize;
        if out_y >= 0 && out_y < h_isize {
            let src = &img.px[out_y as usize * w + min_x..out_y as usize * w + max_x];
            for (s, p) in sum.iter_mut().zip(src) {
                s[0] -= p[0];
                s[1] -= p[1];
                s[2] -= p[2];
                s[3] -= p[3];
            }
        }
        if in_y >= 0 && in_y < h_isize {
            let src = &img.px[in_y as usize * w + min_x..in_y as usize * w + max_x];
            for (s, p) in sum.iter_mut().zip(src) {
                s[0] += p[0];
                s[1] += p[1];
                s[2] += p[2];
                s[3] += p[3];
            }
        }
        if y >= y_start + r {
            let fy = y - r;
            let fslot = (fy - y_start) % ring_len;
            img.px[fy * w + min_x..fy * w + max_x].copy_from_slice(&ring[fslot * span..(fslot + 1) * span]);
        }
    }
    let flush_from = y_end.saturating_sub(r).max(y_start);
    for fy in flush_from..y_end {
        let fslot = (fy - y_start) % ring_len;
        img.px[fy * w + min_x..fy * w + max_x].copy_from_slice(&ring[fslot * span..(fslot + 1) * span]);
    }
    (y_start, y_end)
}

fn offset(img: &Img, by: Point) -> Img {
    // Anything beyond the image moves it out entirely.
    let limit = (img.w + img.h) as f32;
    let (dx, dy) = (by.x.clamp(-limit, limit).round() as isize, by.y.clamp(-limit, limit).round() as isize);
    if !(by.x.is_finite() && by.y.is_finite()) {
        return Img::empty(img.w, img.h);
    }
    let mut out = Img::empty(img.w, img.h);
    for y in 0..img.h as isize {
        for x in 0..img.w as isize {
            let (sx, sy) = (x - dx, y - dy);
            if sx >= 0 && sy >= 0 && (sx as usize) < img.w && (sy as usize) < img.h {
                out.px[y as usize * img.w + x as usize] = img.px[sy as usize * img.w + sx as usize];
            }
        }
    }
    out
}

fn composite(a: &Img, b: &Img, operator: &str, k: [f32; 4]) -> Img {
    let px = a
        .px
        .iter()
        .zip(&b.px)
        .map(|(a, b)| {
            let (aa, ab) = (a[3], b[3]);
            let mix = |fa: f32, fb: f32| [0, 1, 2, 3].map(|c| a[c] * fa + b[c] * fb);
            match operator {
                "in" => mix(ab, 0.0),
                "out" => mix(1.0 - ab, 0.0),
                "atop" => mix(ab, 1.0 - aa),
                "xor" => mix(1.0 - ab, 1.0 - aa),
                "arithmetic" => {
                    let v = [0, 1, 2, 3].map(|c| (k[0] * a[c] * b[c] + k[1] * a[c] + k[2] * b[c] + k[3]).clamp(0.0, 1.0));
                    [v[0].min(v[3]), v[1].min(v[3]), v[2].min(v[3]), v[3]]
                }
                "lighter" => [0, 1, 2, 3].map(|c| (a[c] + b[c]).min(1.0)),
                _ => mix(1.0, 1.0 - aa),
            }
        })
        .collect();
    Img { w: a.w, h: a.h, px }
}

fn blend(a: &Img, b: &Img, mode: &str) -> Img {
    let px = a
        .px
        .iter()
        .zip(&b.px)
        .map(|(a, b)| {
            let (aa, ab) = (a[3], b[3]);
            let rgb = |c: usize| {
                let (ca, cb) = (a[c], b[c]);
                match mode {
                    "multiply" => (1.0 - ab) * ca + (1.0 - aa) * cb + ca * cb,
                    "screen" => ca + cb - ca * cb,
                    "darken" => (ca * ab).min(cb * aa) + ca * (1.0 - ab) + cb * (1.0 - aa),
                    "lighten" => (ca * ab).max(cb * aa) + ca * (1.0 - ab) + cb * (1.0 - aa),
                    _ => ca + cb * (1.0 - aa),
                }
            };
            [rgb(0), rgb(1), rgb(2), aa + ab - aa * ab]
        })
        .collect();
    Img { w: a.w, h: a.h, px }
}

fn matrix(mut img: Img, m: &[f32; 20]) -> Img {
    for p in &mut img.px {
        let a = p[3];
        let c = if a > 0.0 { [p[0] / a, p[1] / a, p[2] / a, a] } else { [0.0; 4] };
        let row = |r: usize| (m[r * 5] * c[0] + m[r * 5 + 1] * c[1] + m[r * 5 + 2] * c[2] + m[r * 5 + 3] * c[3] + m[r * 5 + 4]).clamp(0.0, 1.0);
        let na = row(3);
        *p = [row(0) * na, row(1) * na, row(2) * na, na];
    }
    img
}
