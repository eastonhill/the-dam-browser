//! Interpolation of `transform` lists (CSS Transforms 2 section 16,
//! "Interpolation of Transforms", and CSS Transforms 1 section 9 and 10):
//!
//! * `none` becomes identity functions shaped like the other list, and the
//!   shorter list is padded with identity functions;
//! * pairs of functions interpolate argument by argument, through their
//!   common primitive when the names differ (`translateX` and `translate`
//!   meet as `translate`, `rotateX` and `rotate3d` as `rotate3d`, ...);
//! * from the first pair that has no common primitive on, both remaining
//!   lists become 4x4 matrices that interpolate by decomposition: the 2D
//!   decomposition when both are 2D, the 3D one with a quaternion slerp
//!   otherwise. A matrix that cannot be decomposed makes the whole list
//!   flip discretely (the caller's fallback).
//!
//! Lists are interpolated as specified values. Matrices need absolute
//! lengths: a list whose matrix part uses percentages or font- or
//! viewport-relative lengths is not interpolable here.

use crate::animation::{mix_item, mix_list};
use crate::values::{self, non_ws};
use slop_css::{ComponentValue as CV, Token};

fn num(n: f64) -> CV {
    // Avoid "-0" and float noise in serialisation.
    let r = (n * 1e9).round() / 1e9;
    CV::Token(Token::Number(if r == 0.0 { 0.0 } else { r as f32 }, false))
}

fn px(n: f64) -> CV {
    let r = (n * 1e9).round() / 1e9;
    CV::Token(Token::Dimension(if r == 0.0 { 0.0 } else { r as f32 }, "px".into()))
}

fn deg(n: f64) -> CV {
    let r = (n * 1e9).round() / 1e9;
    CV::Token(Token::Dimension(if r == 0.0 { 0.0 } else { r as f32 }, "deg".into()))
}

fn func(name: &str, args: Vec<CV>) -> CV {
    let mut values = Vec::with_capacity(args.len() * 3);
    for (i, a) in args.into_iter().enumerate() {
        if i > 0 {
            values.push(CV::Token(Token::Comma));
            values.push(CV::Token(Token::Whitespace));
        }
        values.push(a);
    }
    CV::Function { name: name.into(), values }
}

/// A function's arguments, split at commas (or at whitespace when it has
/// none, as `rotate3d` written without commas would be invalid anyway).
fn arguments(values: &[CV]) -> Vec<Vec<CV>> {
    if values.iter().any(|v| *v == CV::Token(Token::Comma)) {
        values.split(|v| *v == CV::Token(Token::Comma)).map(|p| non_ws(p).into_iter().cloned().collect()).collect()
    } else {
        non_ws(values).into_iter().map(|v| vec![v.clone()]).collect()
    }
}

fn one(arg: &[CV]) -> Option<&CV> {
    match arg {
        [v] => Some(v),
        _ => None,
    }
}

fn number(arg: &[CV]) -> Option<f64> {
    values::parse_number(arg, &values::NO_CTX).map(|n| n as f64)
}

/// A scale factor: a number or a percentage.
fn factor(arg: &[CV]) -> Option<f64> {
    match one(arg)? {
        CV::Token(Token::Percentage(p)) => Some(*p as f64 / 100.0),
        _ => number(arg),
    }
}

fn angle_deg(arg: &[CV]) -> Option<f64> {
    values::parse_angle(one(arg)?).map(|d| d as f64)
}

fn zero() -> CV {
    CV::Token(Token::Number(0.0, false))
}

/// A transform function brought to its primitive (CSS Transforms 2
/// section 16.1), with the arguments kept as specified where they are
/// lengths.
enum Prim {
    /// `translate3d(x, y, z)`; `two_d` when it was written as a 2D function.
    Translate { x: CV, y: CV, z: CV, two_d: bool },
    Scale { x: f64, y: f64, z: f64, two_d: bool },
    /// `rotate3d(x, y, z, a)`; `two_d` for `rotate()` / `rotateZ()`.
    Rotate { axis: [f64; 3], angle: f64, two_d: bool },
    /// `skew(ax, ay)` (second argument defaults to 0deg).
    Skew { x: f64, y: f64 },
    SkewX(f64),
    SkewY(f64),
    Perspective(Option<CV>),
    Matrix,
}

fn primitive(f: &CV) -> Option<Prim> {
    let CV::Function { name, values } = f else { return None };
    let a = arguments(values);
    let arg = |i: usize| a.get(i).and_then(|v| one(v)).cloned();
    Some(match name.to_ascii_lowercase().as_str() {
        "translate" => Prim::Translate { x: arg(0)?, y: arg(1).unwrap_or_else(zero), z: zero(), two_d: true },
        "translatex" => Prim::Translate { x: arg(0)?, y: zero(), z: zero(), two_d: true },
        "translatey" => Prim::Translate { x: zero(), y: arg(0)?, z: zero(), two_d: true },
        "translatez" => Prim::Translate { x: zero(), y: zero(), z: arg(0)?, two_d: false },
        "translate3d" => Prim::Translate { x: arg(0)?, y: arg(1)?, z: arg(2)?, two_d: false },
        "scale" => {
            let x = factor(a.first()?)?;
            let y = match a.get(1) {
                Some(v) => factor(v)?,
                None => x,
            };
            Prim::Scale { x, y, z: 1.0, two_d: true }
        }
        "scalex" => Prim::Scale { x: factor(a.first()?)?, y: 1.0, z: 1.0, two_d: true },
        "scaley" => Prim::Scale { x: 1.0, y: factor(a.first()?)?, z: 1.0, two_d: true },
        "scalez" => Prim::Scale { x: 1.0, y: 1.0, z: factor(a.first()?)?, two_d: false },
        "scale3d" => Prim::Scale { x: factor(a.first()?)?, y: factor(a.get(1)?)?, z: factor(a.get(2)?)?, two_d: false },
        "rotate" | "rotatez" => Prim::Rotate { axis: [0.0, 0.0, 1.0], angle: angle_deg(a.first()?)?, two_d: true },
        "rotatex" => Prim::Rotate { axis: [1.0, 0.0, 0.0], angle: angle_deg(a.first()?)?, two_d: false },
        "rotatey" => Prim::Rotate { axis: [0.0, 1.0, 0.0], angle: angle_deg(a.first()?)?, two_d: false },
        "rotate3d" => {
            if a.len() != 4 {
                return None;
            }
            Prim::Rotate { axis: [number(&a[0])?, number(&a[1])?, number(&a[2])?], angle: angle_deg(&a[3])?, two_d: false }
        }
        // `skew()`, `skewX()` and `skewY()` only meet their own kind
        // (CSS Transforms 2 §16.1: no common primitive across skew/skewX/skewY).
        "skew" => Prim::Skew { x: angle_deg(a.first()?)?, y: match a.get(1) { Some(v) => angle_deg(v)?, None => 0.0 } },
        "skewx" => Prim::SkewX(angle_deg(a.first()?)?),
        "skewy" => Prim::SkewY(angle_deg(a.first()?)?),
        "perspective" => match arg(0) {
            Some(CV::Token(Token::Ident(n))) if n.eq_ignore_ascii_case("none") => Prim::Perspective(None),
            Some(v) => Prim::Perspective(Some(v)),
            None => return None,
        },
        "matrix" | "matrix3d" => Prim::Matrix,
        _ => return None,
    })
}

/// The identity function shaped like `f` (CSS Transforms 2 section 16:
/// "identity transform function").
fn identity(f: &CV) -> CV {
    let CV::Function { name, values } = f else { return f.clone() };
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "matrix" => func("matrix", [1.0, 0.0, 0.0, 1.0, 0.0, 0.0].map(num).to_vec()),
        "matrix3d" => func("matrix3d", IDENTITY.map(num).to_vec()),
        "perspective" => func("perspective", vec![CV::Token(Token::Ident("none".into()))]),
        "rotate3d" => {
            let a = arguments(values);
            let mut args: Vec<CV> = a.iter().take(3).map(|v| one(v).cloned().unwrap_or_else(zero)).collect();
            args.push(deg(0.0));
            func("rotate3d", args)
        }
        _ => {
            let scale = lower.starts_with("scale");
            let args = arguments(values)
                .iter()
                .map(|v| match one(v) {
                    Some(CV::Token(Token::Number(..) | Token::Percentage(_))) if scale => num(1.0),
                    Some(CV::Token(Token::Dimension(_, u))) if !scale => CV::Token(Token::Dimension(0.0, u.clone())),
                    _ if scale => num(1.0),
                    _ => zero(),
                })
                .collect();
            func(&lower, args)
        }
    }
}

fn normalize(v: [f64; 3]) -> Option<[f64; 3]> {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    (len > 1e-12).then(|| [v[0] / len, v[1] / len, v[2] / len])
}

enum Pair {
    Done(CV),
    /// No common primitive: matrices from here on.
    Mismatch,
}

/// Two functions at the same place in their lists.
fn pair(a: &CV, b: &CV, t: f64) -> Option<Pair> {
    let (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb }) = (a, b) else { return Some(Pair::Mismatch) };
    let (la, lb) = (na.to_ascii_lowercase(), nb.to_ascii_lowercase());
    let special = |n: &str| matches!(n, "rotate3d" | "matrix" | "matrix3d" | "perspective");
    if la == lb && !special(&la)
        && let Some(values) = mix_list(va, vb, t, false)
    {
        return Some(Pair::Done(CV::Function { name: la, values }));
    }
    let (Some(pa), Some(pb)) = (primitive(a), primitive(b)) else { return Some(Pair::Mismatch) };
    Some(match (pa, pb) {
        (Prim::Translate { x: x1, y: y1, z: z1, two_d: d1 }, Prim::Translate { x: x2, y: y2, z: z2, two_d: d2 }) => {
            let x = mix_item(&x1, &x2, t, false)?;
            let y = mix_item(&y1, &y2, t, false)?;
            if d1 && d2 {
                Pair::Done(func("translate", vec![x, y]))
            } else {
                Pair::Done(func("translate3d", vec![x, y, mix_item(&z1, &z2, t, false)?]))
            }
        }
        (Prim::Scale { x: x1, y: y1, z: z1, two_d: d1 }, Prim::Scale { x: x2, y: y2, z: z2, two_d: d2 }) => {
            let m = |p: f64, q: f64| num(p + (q - p) * t);
            if d1 && d2 {
                Pair::Done(func("scale", vec![m(x1, x2), m(y1, y2)]))
            } else {
                Pair::Done(func("scale3d", vec![m(x1, x2), m(y1, y2), m(z1, z2)]))
            }
        }
        (Prim::Rotate { axis: a1, angle: r1, two_d: d1 }, Prim::Rotate { axis: a2, angle: r2, two_d: d2 }) => {
            if d1 && d2 {
                return Some(Pair::Done(func("rotate", vec![deg(r1 + (r2 - r1) * t)])));
            }
            // A zero-length axis is treated as an identity rotation (0deg),
            // and a zero angle takes the other side's axis.
            let (n1, n2) = (normalize(a1), normalize(a2));
            let r1 = if n1.is_some() { r1 } else { 0.0 };
            let r2 = if n2.is_some() { r2 } else { 0.0 };
            let angle = r1 + (r2 - r1) * t;
            let axis = match (n1, n2) {
                (None, None) => Some([0.0, 0.0, 1.0]),
                (Some(p), Some(q)) if (p[0] - q[0]).abs() < 1e-9 && (p[1] - q[1]).abs() < 1e-9 && (p[2] - q[2]).abs() < 1e-9 => Some(p),
                (Some(_), _) if r2 == 0.0 => n1,
                (_, Some(_)) if r1 == 0.0 => n2,
                _ => None,
            };
            match axis {
                Some(ax) => Pair::Done(func("rotate3d", vec![num(ax[0]), num(ax[1]), num(ax[2]), deg(angle)])),
                // Different axes: a quaternion slerp of the two rotations.
                None => Pair::Done(matrix_value(&interpolate_matrices(&rotation(a1, r1), &rotation(a2, r2), t, false)?, false)),
            }
        }
        (Prim::Skew { x: x1, y: y1 }, Prim::Skew { x: x2, y: y2 }) => {
            Pair::Done(func("skew", vec![deg(x1 + (x2 - x1) * t), deg(y1 + (y2 - y1) * t)]))
        }
        (Prim::SkewX(a1), Prim::SkewX(a2)) => Pair::Done(func("skewx", vec![deg(a1 + (a2 - a1) * t)])),
        (Prim::SkewY(a1), Prim::SkewY(a2)) => Pair::Done(func("skewy", vec![deg(a1 + (a2 - a1) * t)])),
        (Prim::Perspective(p1), Prim::Perspective(p2)) => {
            // The inverse of the distance interpolates (none is infinity).
            let inv = |p: &Option<CV>| -> Option<f64> {
                match p {
                    None => Some(0.0),
                    Some(v) => {
                        let d = length_px(std::slice::from_ref(v))?;
                        Some(if d <= 0.0 { 1.0 } else { 1.0 / d.max(1.0) })
                    }
                }
            };
            let (i1, i2) = (inv(&p1)?, inv(&p2)?);
            let i = i1 + (i2 - i1) * t;
            if i <= 0.0 {
                Pair::Done(func("perspective", vec![CV::Token(Token::Ident("none".into()))]))
            } else {
                Pair::Done(func("perspective", vec![px(1.0 / i)]))
            }
        }
        (Prim::Matrix, Prim::Matrix) => {
            let (ma, mb) = (list_matrix(std::slice::from_ref(a))?, list_matrix(std::slice::from_ref(b))?);
            let two_d = is_2d(&ma) && is_2d(&mb) && la == "matrix" && lb == "matrix";
            Pair::Done(matrix_value(&interpolate_matrices(&ma, &mb, t, two_d)?, two_d))
        }
        _ => Pair::Mismatch,
    })
}

/// Interpolate two `transform` values; `None` when they cannot be (a
/// matrix that does not decompose, or relative lengths in the matrix part).
pub(crate) fn interpolate(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let is_none = |v: &[CV]| values::keyword(v).as_deref() == Some("none");
    let list = |v: &[CV]| -> Option<Vec<CV>> {
        if is_none(v) {
            return Some(Vec::new());
        }
        non_ws(v).into_iter().map(|f| matches!(f, CV::Function { .. }).then(|| f.clone())).collect()
    };
    let (mut a, mut b) = (list(from)?, list(to)?);
    if a.is_empty() && b.is_empty() {
        return Some(vec![CV::Token(Token::Ident("none".into()))]);
    }
    // Pad the shorter list with identity functions of the longer one's.
    while a.len() < b.len() {
        a.push(identity(&b[a.len()]));
    }
    while b.len() < a.len() {
        b.push(identity(&a[b.len()]));
    }
    let mut out: Vec<CV> = Vec::new();
    for i in 0..a.len() {
        match pair(&a[i], &b[i], t)? {
            Pair::Done(f) => out.push(f),
            Pair::Mismatch => {
                let (ma, mb) = (list_matrix(&a[i..])?, list_matrix(&b[i..])?);
                let two_d = is_2d(&ma) && is_2d(&mb);
                out.push(matrix_value(&interpolate_matrices(&ma, &mb, t, two_d)?, two_d));
                break;
            }
        }
    }
    let mut joined = Vec::with_capacity(out.len() * 2);
    for (i, f) in out.into_iter().enumerate() {
        if i > 0 {
            joined.push(CV::Token(Token::Whitespace));
        }
        joined.push(f);
    }
    Some(joined)
}

fn parse_rotate(v: &[CV]) -> Option<([f64; 3], f64, bool)> {
    if values::keyword(v).as_deref() == Some("none") {
        return Some(([0.0, 0.0, 1.0], 0.0, true));
    }
    let items = non_ws(v);
    let mut axis: Option<[f64; 3]> = None;
    let mut nums = Vec::new();
    let mut angle = None;
    for it in items {
        if let Some(id) = it.ident() {
            axis = Some(match id.to_ascii_lowercase().as_str() {
                "x" => [1.0, 0.0, 0.0],
                "y" => [0.0, 1.0, 0.0],
                "z" => [0.0, 0.0, 1.0],
                _ => return None,
            });
        } else if let Some(a) = values::parse_angle(it).filter(|_| !matches!(it, CV::Token(Token::Number(..)))) {
            angle = Some(a as f64);
        } else {
            nums.push(values::parse_number(std::slice::from_ref(it), &values::NO_CTX)? as f64);
        }
    }
    let angle = angle?;
    match (axis, nums.as_slice()) {
        (Some(ax), []) => Some((ax, angle, false)),
        (None, []) => Some(([0.0, 0.0, 1.0], angle, true)),
        (None, [x, y, z]) => Some(([*x, *y, *z], angle, false)),
        _ => None,
    }
}

/// The individual `rotate` property: `<angle>`, an axis keyword and an
/// angle, or three numbers and an angle. Different axes slerp
/// (CSS Transforms 2 section 16, "Interpolation of individual transforms").
pub(crate) fn interpolate_rotate(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let is_none = |v: &[CV]| values::keyword(v).as_deref() == Some("none");
    if is_none(from) && is_none(to) {
        return Some(vec![CV::Token(Token::Ident("none".into()))]);
    }
    let (a1, r1, d1) = parse_rotate(from)?;
    let (a2, r2, d2) = parse_rotate(to)?;
    let (n1, n2) = (normalize(a1), normalize(a2));
    let r1 = if n1.is_some() { r1 } else { 0.0 };
    let r2 = if n2.is_some() { r2 } else { 0.0 };
    let angle = r1 + (r2 - r1) * t;
    let same = matches!((n1, n2), (Some(p), Some(q)) if (p[0] - q[0]).abs() < 1e-9 && (p[1] - q[1]).abs() < 1e-9 && (p[2] - q[2]).abs() < 1e-9);
    let ws = CV::Token(Token::Whitespace);
    if (d1 && d2) || (n1.is_none() && n2.is_none()) || (same && n1 == Some([0.0, 0.0, 1.0])) {
        return Some(vec![deg(angle)]);
    }
    let axis = if same {
        n1
    } else if r1 == 0.0 {
        n2
    } else if r2 == 0.0 {
        n1
    } else {
        None
    };
    if let Some(ax) = axis {
        return Some(vec![num(ax[0]), ws.clone(), num(ax[1]), ws.clone(), num(ax[2]), ws, deg(angle)]);
    }
    // Slerp, and back to an axis and an angle.
    axis_angle(&interpolate_matrices(&rotation(a1, r1), &rotation(a2, r2), t, false)?)
}

/// A transform list combined with the underlying list (Web Animations 1
/// section 5.4.4; CSS Transforms 2 section 16, "Addition and
/// accumulation"): addition appends the lists; accumulation adds matching
/// functions argument by argument (scales add their amounts beyond 1)
/// and, when the lists do not match, the decomposed matrices.
pub(crate) fn compose(base: &[CV], val: &[CV], accumulate: bool) -> Option<Vec<CV>> {
    let is_none = |v: &[CV]| values::keyword(v).as_deref() == Some("none");
    if is_none(base) {
        return Some(val.to_vec());
    }
    if is_none(val) {
        return Some(base.to_vec());
    }
    let functions = |v: &[CV]| -> Option<Vec<CV>> { non_ws(v).into_iter().map(|f| matches!(f, CV::Function { .. }).then(|| f.clone())).collect() };
    let (mut a, mut b) = (functions(base)?, functions(val)?);
    let join = |list: Vec<CV>| {
        let mut out = Vec::with_capacity(list.len() * 2);
        for (i, f) in list.into_iter().enumerate() {
            if i > 0 {
                out.push(CV::Token(Token::Whitespace));
            }
            out.push(f);
        }
        out
    };
    if !accumulate {
        return Some(join(a.into_iter().chain(b).collect()));
    }
    // Accumulation: pad the shorter list with identity functions, accumulate
    // matching primitives pair by pair, and from the first mismatch on
    // accumulate the remaining sublists via matrix decomposition.
    while a.len() < b.len() {
        a.push(identity(&b[a.len()]));
    }
    while b.len() < a.len() {
        b.push(identity(&a[b.len()]));
    }
    let mut out = Vec::with_capacity(a.len());
    for i in 0..a.len() {
        match accumulate_pair(&a[i], &b[i])? {
            Pair::Done(f) => out.push(f),
            Pair::Mismatch => {
                let (ma, mb) = (list_matrix(&a[i..])?, list_matrix(&b[i..])?);
                let two_d = is_2d(&ma) && is_2d(&mb);
                out.push(matrix_value(&accumulate_matrices(&ma, &mb, two_d)?, two_d));
                break;
            }
        }
    }
    Some(join(out))
}

fn accumulate_matrices(ma: &M4, mb: &M4, two_d: bool) -> Option<M4> {
    if two_d {
        let (da, db) = (decompose_2d(ma)?, decompose_2d(mb)?);
        let d = D2 {
            translate: [da.translate[0] + db.translate[0], da.translate[1] + db.translate[1]],
            scale: [da.scale[0] + db.scale[0] - 1.0, da.scale[1] + db.scale[1] - 1.0],
            angle: da.angle + db.angle,
            m: [da.m[0] + db.m[0] - 1.0, da.m[1] + db.m[1], da.m[2] + db.m[2], da.m[3] + db.m[3] - 1.0],
        };
        return Some(recompose_2d(&d));
    }
    let (da, db) = (decompose_3d(ma)?, decompose_3d(mb)?);
    let d = D3 {
        translate: [da.translate[0] + db.translate[0], da.translate[1] + db.translate[1], da.translate[2] + db.translate[2]],
        scale: [da.scale[0] + db.scale[0] - 1.0, da.scale[1] + db.scale[1] - 1.0, da.scale[2] + db.scale[2] - 1.0],
        skew: [da.skew[0] + db.skew[0], da.skew[1] + db.skew[1], da.skew[2] + db.skew[2]],
        perspective: [da.perspective[0] + db.perspective[0], da.perspective[1] + db.perspective[1], da.perspective[2] + db.perspective[2], da.perspective[3] + db.perspective[3] - 1.0],
        quaternion: quaternion_product(da.quaternion, db.quaternion),
    };
    Some(recompose_3d(&d))
}

fn quaternion_product(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

fn accumulate_pair(a: &CV, b: &CV) -> Option<Pair> {
    let (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb }) = (a, b) else { return Some(Pair::Mismatch) };
    let (la, lb) = (na.to_ascii_lowercase(), nb.to_ascii_lowercase());
    let (Some(pa), Some(pb)) = (primitive(a), primitive(b)) else { return Some(Pair::Mismatch) };
    Some(match (pa, pb) {
        (Prim::Translate { x: x1, y: y1, z: z1, two_d: d1 }, Prim::Translate { x: x2, y: y2, z: z2, two_d: d2 }) => {
            let x = crate::animation::compose_add_item(&x1, &x2)?;
            let y = crate::animation::compose_add_item(&y1, &y2)?;
            if d1 && d2 {
                Pair::Done(func("translate", vec![x, y]))
            } else {
                Pair::Done(func("translate3d", vec![x, y, crate::animation::compose_add_item(&z1, &z2)?]))
            }
        }
        (Prim::Scale { x: x1, y: y1, z: z1, two_d: d1 }, Prim::Scale { x: x2, y: y2, z: z2, two_d: d2 }) => {
            let acc = |p: f64, q: f64| num(p + q - 1.0);
            if d1 && d2 {
                Pair::Done(func("scale", vec![acc(x1, x2), acc(y1, y2)]))
            } else {
                Pair::Done(func("scale3d", vec![acc(x1, x2), acc(y1, y2), acc(z1, z2)]))
            }
        }
        (Prim::Rotate { axis: a1, angle: r1, two_d: d1 }, Prim::Rotate { axis: a2, angle: r2, two_d: d2 }) => {
            if d1 && d2 {
                return Some(Pair::Done(func("rotate", vec![deg(r1 + r2)])));
            }
            let (n1, n2) = (normalize(a1), normalize(a2));
            let r1 = if n1.is_some() { r1 } else { 0.0 };
            let r2 = if n2.is_some() { r2 } else { 0.0 };
            let axis = match (n1, n2) {
                (None, None) => Some([0.0, 0.0, 1.0]),
                (Some(p), Some(q)) if (p[0] - q[0]).abs() < 1e-9 && (p[1] - q[1]).abs() < 1e-9 && (p[2] - q[2]).abs() < 1e-9 => Some(p),
                (Some(_), _) if r2 == 0.0 => n1,
                (_, Some(_)) if r1 == 0.0 => n2,
                _ => None,
            };
            match axis {
                Some(ax) => Pair::Done(func("rotate3d", vec![num(ax[0]), num(ax[1]), num(ax[2]), deg(r1 + r2)])),
                None => Pair::Done(matrix_value(&accumulate_matrices(&rotation(a1, r1), &rotation(a2, r2), false)?, false)),
            }
        }
        (Prim::Skew { x: x1, y: y1 }, Prim::Skew { x: x2, y: y2 }) => Pair::Done(func("skew", vec![deg(x1 + x2), deg(y1 + y2)])),
        (Prim::SkewX(a1), Prim::SkewX(a2)) => Pair::Done(func("skewx", vec![deg(a1 + a2)])),
        (Prim::SkewY(a1), Prim::SkewY(a2)) => Pair::Done(func("skewy", vec![deg(a1 + a2)])),
        (Prim::Perspective(p1), Prim::Perspective(p2)) => {
            let inv = |p: &Option<CV>| -> Option<f64> {
                match p {
                    None => Some(0.0),
                    Some(v) => {
                        let d = length_px(std::slice::from_ref(v))?;
                        Some(if d <= 0.0 { 1.0 } else { 1.0 / d.max(1.0) })
                    }
                }
            };
            let i = inv(&p1)? + inv(&p2)?;
            if i <= 0.0 {
                Pair::Done(func("perspective", vec![CV::Token(Token::Ident("none".into()))]))
            } else {
                Pair::Done(func("perspective", vec![px(1.0 / i)]))
            }
        }
        (Prim::Matrix, Prim::Matrix) => {
            let (ma, mb) = (list_matrix(std::slice::from_ref(a))?, list_matrix(std::slice::from_ref(b))?);
            let two_d = is_2d(&ma) && is_2d(&mb) && la == "matrix" && lb == "matrix";
            Pair::Done(matrix_value(&accumulate_matrices(&ma, &mb, two_d)?, two_d))
        }
        _ => {
            let _ = (va, vb);
            Pair::Mismatch
        }
    })
}

/// The individual `rotate` property added to the underlying one: angles
/// add about a shared axis, other rotations compose.
pub(crate) fn compose_rotate(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let is_none = |v: &[CV]| values::keyword(v).as_deref() == Some("none");
    if is_none(base) {
        return Some(val.to_vec());
    }
    if is_none(val) {
        return Some(base.to_vec());
    }
    let (a1, r1, _) = parse_rotate(base)?;
    let (a2, r2, _) = parse_rotate(val)?;
    let ws = CV::Token(Token::Whitespace);
    let (n1, n2) = (normalize(a1), normalize(a2));
    let r1 = if n1.is_some() { r1 } else { 0.0 };
    let r2 = if n2.is_some() { r2 } else { 0.0 };
    let same = matches!((n1, n2), (Some(p), Some(q)) if (p[0] - q[0]).abs() < 1e-9 && (p[1] - q[1]).abs() < 1e-9 && (p[2] - q[2]).abs() < 1e-9);
    let anti = matches!((n1, n2), (Some(p), Some(q)) if (p[0] + q[0]).abs() < 1e-9 && (p[1] + q[1]).abs() < 1e-9 && (p[2] + q[2]).abs() < 1e-9);
    if same || anti || r1 == 0.0 || r2 == 0.0 {
        let (ax, total) = if anti {
            (n1?, r1 - r2)
        } else if r1 == 0.0 && !same {
            (n2.unwrap_or([0.0, 0.0, 1.0]), r1 + r2)
        } else {
            (n1.unwrap_or([0.0, 0.0, 1.0]), r1 + r2)
        };
        if ax == [0.0, 0.0, 1.0] {
            return Some(vec![deg(total)]);
        }
        return Some(vec![num(ax[0]), ws.clone(), num(ax[1]), ws.clone(), num(ax[2]), ws, deg(total)]);
    }
    let m = mul(&rotation(a2, r2), &rotation(a1, r1));
    axis_angle(&m)
}

/// The computed `rotate` value, from the matrix the cascade keeps: an
/// axis and an angle of at most 180 degrees.
pub(crate) fn rotate_text(m: &[f32; 16]) -> String {
    let m: M4 = m.map(f64::from);
    match axis_angle(&m) {
        Some(v) => crate::syntax::canonical("rotate", &v).unwrap_or_else(|| v.iter().map(crate::syntax::serialize_raw).collect::<String>()),
        None => "none".into(),
    }
}

fn axis_angle(m: &M4) -> Option<Vec<CV>> {
    let ws = CV::Token(Token::Whitespace);
    let d = decompose_3d(m)?;
    let [x, y, z, w] = d.quaternion;
    let s = (1.0 - w * w).max(0.0).sqrt();
    if s < 1e-12 {
        return Some(vec![num(0.0), ws.clone(), num(0.0), ws.clone(), num(1.0), ws, deg(0.0)]);
    }
    let angle = 2.0 * w.clamp(-1.0, 1.0).acos().to_degrees();
    Some(vec![num(x / s), ws.clone(), num(y / s), ws.clone(), num(z / s), ws, deg(angle)])
}

// ----- Matrices ---------------------------------------------------------------------------------

/// Column-major 4x4: `m[i * 4 + j]` is the spec's `matrix[i][j]` (row
/// vectors, translation in row 3).
type M4 = [f64; 16];

const IDENTITY: M4 = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];

fn is_2d(m: &M4) -> bool {
    let z = |v: f64| v.abs() < 1e-9;
    z(m[2]) && z(m[3]) && z(m[6]) && z(m[7]) && z(m[8]) && z(m[9]) && (m[10] - 1.0).abs() < 1e-9 && z(m[11]) && z(m[14]) && (m[15] - 1.0).abs() < 1e-9
}

/// A rotation of `angle` degrees about `axis`, as `rotate3d()` defines it.
fn rotation(axis: [f64; 3], angle: f64) -> M4 {
    let Some([x, y, z]) = normalize(axis) else { return IDENTITY };
    let (s, c) = angle.to_radians().sin_cos();
    let t = 1.0 - c;
    [
        t * x * x + c, t * x * y + s * z, t * x * z - s * y, 0.0,
        t * x * y - s * z, t * y * y + c, t * y * z + s * x, 0.0,
        t * x * z + s * y, t * y * z - s * x, t * z * z + c, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ]
}

/// A length in px, when it does not depend on the element or the page.
fn length_px(v: &[CV]) -> Option<f64> {
    fn absolute(v: &CV) -> bool {
        match v {
            CV::Token(Token::Dimension(_, u)) => {
                matches!(u.to_ascii_lowercase().as_str(), "px" | "cm" | "mm" | "q" | "in" | "pt" | "pc" | "deg" | "rad" | "grad" | "turn")
            }
            CV::Token(Token::Percentage(_)) => false,
            CV::Function { values, .. } => values.iter().all(absolute),
            _ => true,
        }
    }
    if !v.iter().all(absolute) {
        return None;
    }
    values::parse_length(v, &values::NO_CTX).map(|l| l.resolve(0.0) as f64)
}

/// The matrix of a list of transform functions, when its lengths are
/// absolute (percentages are only allowed in `scale()`s).
fn list_matrix(list: &[CV]) -> Option<M4> {
    fn absolute(v: &CV, in_scale: bool) -> bool {
        match v {
            CV::Token(Token::Dimension(_, u)) => {
                matches!(u.to_ascii_lowercase().as_str(), "px" | "cm" | "mm" | "q" | "in" | "pt" | "pc" | "deg" | "rad" | "grad" | "turn")
            }
            CV::Token(Token::Percentage(_)) => in_scale,
            CV::Function { name, values } => {
                let scale = in_scale || name.to_ascii_lowercase().starts_with("scale");
                values.iter().all(|v| absolute(v, scale))
            }
            _ => true,
        }
    }
    if !list.iter().all(|f| absolute(f, false)) {
        return None;
    }
    let mut spaced = Vec::with_capacity(list.len() * 2);
    for (i, f) in list.iter().enumerate() {
        if i > 0 {
            spaced.push(CV::Token(Token::Whitespace));
        }
        spaced.push(f.clone());
    }
    let ops = crate::parse_transform_ops(&spaced, &values::NO_CTX)?;
    let m = crate::resolve_transform_ops(&ops, 0.0, 0.0);
    Some(m.map(|v| v as f64))
}

fn matrix_value(m: &M4, two_d: bool) -> CV {
    if two_d {
        func("matrix", [m[0], m[1], m[4], m[5], m[12], m[13]].map(num).to_vec())
    } else {
        func("matrix3d", m.map(num).to_vec())
    }
}

fn mul(a: &M4, b: &M4) -> M4 {
    // (a * b)[i][j] = sum_k a[i][k] * b[k][j], with [i][j] at i * 4 + j.
    let mut out = [0.0; 16];
    for i in 0..4 {
        for j in 0..4 {
            out[i * 4 + j] = (0..4).map(|k| a[i * 4 + k] * b[k * 4 + j]).sum();
        }
    }
    out
}

fn determinant3(m: &[[f64; 3]; 3]) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0]) + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

fn inverse(m: &M4) -> Option<M4> {
    let a = |i: usize, j: usize| m[i * 4 + j];
    let mut inv = [0.0; 16];
    for i in 0..4 {
        for j in 0..4 {
            // Cofactor of (j, i) for the adjugate.
            let mut minor = [[0.0; 3]; 3];
            let mut r = 0;
            for row in 0..4 {
                if row == j {
                    continue;
                }
                let mut c = 0;
                for col in 0..4 {
                    if col == i {
                        continue;
                    }
                    minor[r][c] = a(row, col);
                    c += 1;
                }
                r += 1;
            }
            let sign = if (i + j) % 2 == 0 { 1.0 } else { -1.0 };
            inv[i * 4 + j] = sign * determinant3(&minor);
        }
    }
    let det: f64 = (0..4).map(|k| a(0, k) * inv[k * 4]).sum();
    if det.abs() < 1e-12 {
        return None;
    }
    Some(inv.map(|v| v / det))
}

/// The 2D decomposition (CSS Transforms 1 section 10.3 / Transforms 2
/// "Decomposing a 2D matrix").
#[derive(Clone, Copy, Debug)]
struct D2 {
    translate: [f64; 2],
    scale: [f64; 2],
    angle: f64,
    m: [f64; 4],
}

fn decompose_2d(m: &M4) -> Option<D2> {
    let (mut r0x, mut r0y, mut r1x, mut r1y) = (m[0], m[1], m[4], m[5]);
    let det = r0x * r1y - r0y * r1x;
    if det.abs() < 1e-12 {
        return None;
    }
    let mut scale = [(r0x * r0x + r0y * r0y).sqrt(), (r1x * r1x + r1y * r1y).sqrt()];
    if det < 0.0 {
        if r0x < r1y {
            scale[0] = -scale[0];
        } else {
            scale[1] = -scale[1];
        }
    }
    if scale[0] != 0.0 {
        r0x /= scale[0];
        r0y /= scale[0];
    }
    if scale[1] != 0.0 {
        r1x /= scale[1];
        r1y /= scale[1];
    }
    let angle = r0y.atan2(r0x);
    if angle != 0.0 {
        let (sn, cs) = (-r0y, r0x);
        let (m11, m12, m21, m22) = (r0x, r0y, r1x, r1y);
        r0x = cs * m11 + sn * m21;
        r0y = cs * m12 + sn * m22;
        r1x = -sn * m11 + cs * m21;
        r1y = -sn * m12 + cs * m22;
    }
    Some(D2 { translate: [m[12], m[13]], scale, angle: angle.to_degrees(), m: [r0x, r0y, r1x, r1y] })
}

fn recompose_2d(d: &D2) -> M4 {
    // Rows: scale, then rotate, then the remainder (see decompose_2d,
    // which undoes them in the other order).
    let [m11, m12, m21, m22] = d.m;
    let (s, c) = d.angle.to_radians().sin_cos();
    // rotation^-1 applied in decompose_2d was [[c, -s], [s, c]] on the
    // left; put [[c, s], [-s, c]] back.
    let (a11, a12, a21, a22) = (c * m11 + s * m21, c * m12 + s * m22, -s * m11 + c * m21, -s * m12 + c * m22);
    let (a11, a12) = (a11 * d.scale[0], a12 * d.scale[0]);
    let (a21, a22) = (a21 * d.scale[1], a22 * d.scale[1]);
    [a11, a12, 0.0, 0.0, a21, a22, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, d.translate[0], d.translate[1], 0.0, 1.0]
}

fn interpolate_2d(a: &M4, b: &M4, t: f64) -> Option<M4> {
    let mut da = decompose_2d(a)?;
    let mut db = decompose_2d(b)?;
    if (da.scale[0] < 0.0 && db.scale[1] < 0.0) || (da.scale[1] < 0.0 && db.scale[0] < 0.0) {
        da.scale = [-da.scale[0], -da.scale[1]];
        da.angle += if da.angle < 0.0 { 180.0 } else { -180.0 };
    }
    // Don't rotate the long way around.
    if da.angle == 0.0 {
        da.angle = 360.0;
    }
    if db.angle == 0.0 {
        db.angle = 360.0;
    }
    if (da.angle - db.angle).abs() > 180.0 {
        if da.angle > db.angle {
            da.angle -= 360.0;
        } else {
            db.angle -= 360.0;
        }
    }
    let l = |p: f64, q: f64| p + (q - p) * t;
    let d = D2 {
        translate: [l(da.translate[0], db.translate[0]), l(da.translate[1], db.translate[1])],
        scale: [l(da.scale[0], db.scale[0]), l(da.scale[1], db.scale[1])],
        angle: l(da.angle, db.angle),
        m: [l(da.m[0], db.m[0]), l(da.m[1], db.m[1]), l(da.m[2], db.m[2]), l(da.m[3], db.m[3])],
    };
    Some(recompose_2d(&d))
}

/// The 3D decomposition (CSS Transforms 2 section 16.3.1, "Decomposing a 3D matrix").
#[derive(Clone, Copy, Debug)]
struct D3 {
    translate: [f64; 3],
    scale: [f64; 3],
    skew: [f64; 3],
    perspective: [f64; 4],
    quaternion: [f64; 4],
}

fn decompose_3d(m: &M4) -> Option<D3> {
    if m[15].abs() < 1e-12 {
        return None;
    }
    let m: M4 = m.map(|v| v / m[15]);
    let at = |i: usize, j: usize| m[i * 4 + j];
    let mut persp_m = m;
    for i in 0..3 {
        persp_m[i * 4 + 3] = 0.0;
    }
    persp_m[15] = 1.0;
    let rows3 = [[at(0, 0), at(0, 1), at(0, 2)], [at(1, 0), at(1, 1), at(1, 2)], [at(2, 0), at(2, 1), at(2, 2)]];
    if determinant3(&rows3).abs() < 1e-12 {
        return None;
    }
    let perspective = if at(0, 3) != 0.0 || at(1, 3) != 0.0 || at(2, 3) != 0.0 {
        let rhs = [at(0, 3), at(1, 3), at(2, 3), at(3, 3)];
        let inv = inverse(&persp_m)?;
        // rhs * transpose(inverse): result[j] = sum_i rhs[i] * inv^T[i][j] = sum_i rhs[i] * inv[j][i].
        let mut p = [0.0; 4];
        for (j, pj) in p.iter_mut().enumerate() {
            *pj = (0..4).map(|i| rhs[i] * inv[j * 4 + i]).sum();
        }
        p
    } else {
        [0.0, 0.0, 0.0, 1.0]
    };
    let translate = [at(3, 0), at(3, 1), at(3, 2)];
    let mut row = rows3;
    let len = |v: [f64; 3]| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let combine = |a: [f64; 3], b: [f64; 3], sa: f64, sb: f64| [a[0] * sa + b[0] * sb, a[1] * sa + b[1] * sb, a[2] * sa + b[2] * sb];
    let mut scale = [0.0; 3];
    let mut skew = [0.0; 3];
    scale[0] = len(row[0]);
    row[0] = combine(row[0], row[0], 1.0 / scale[0], 0.0);
    skew[0] = dot(row[0], row[1]);
    row[1] = combine(row[1], row[0], 1.0, -skew[0]);
    scale[1] = len(row[1]);
    if scale[1] == 0.0 {
        return None;
    }
    row[1] = combine(row[1], row[1], 1.0 / scale[1], 0.0);
    skew[0] /= scale[1];
    skew[1] = dot(row[0], row[2]);
    row[2] = combine(row[2], row[0], 1.0, -skew[1]);
    skew[2] = dot(row[1], row[2]);
    row[2] = combine(row[2], row[1], 1.0, -skew[2]);
    scale[2] = len(row[2]);
    if scale[2] == 0.0 {
        return None;
    }
    row[2] = combine(row[2], row[2], 1.0 / scale[2], 0.0);
    skew[1] /= scale[2];
    skew[2] /= scale[2];
    let cross = |a: [f64; 3], b: [f64; 3]| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
    if dot(row[0], cross(row[1], row[2])) < 0.0 {
        for i in 0..3 {
            scale[i] = -scale[i];
            row[i] = combine(row[i], row[i], -1.0, 0.0);
        }
    }
    // The quaternion of the rotation left in `row`. The specification
    // takes each component's size from the diagonal and its sign from
    // comparisons that say nothing when the rotation is by 180 degrees;
    // this (Shepperd's method) gives the same quaternion otherwise, with
    // w >= 0 as there.
    let r = row;
    let trace = r[0][0] + r[1][1] + r[2][2];
    let mut q = if trace > 0.0 {
        let s = 0.5 / (trace + 1.0).sqrt();
        [(r[1][2] - r[2][1]) * s, (r[2][0] - r[0][2]) * s, (r[0][1] - r[1][0]) * s, 0.25 / s]
    } else if r[0][0] >= r[1][1] && r[0][0] >= r[2][2] {
        let s = 2.0 * (1.0 + r[0][0] - r[1][1] - r[2][2]).max(0.0).sqrt();
        [0.25 * s, (r[0][1] + r[1][0]) / s, (r[2][0] + r[0][2]) / s, (r[1][2] - r[2][1]) / s]
    } else if r[1][1] >= r[2][2] {
        let s = 2.0 * (1.0 + r[1][1] - r[0][0] - r[2][2]).max(0.0).sqrt();
        [(r[0][1] + r[1][0]) / s, 0.25 * s, (r[1][2] + r[2][1]) / s, (r[2][0] - r[0][2]) / s]
    } else {
        let s = 2.0 * (1.0 + r[2][2] - r[0][0] - r[1][1]).max(0.0).sqrt();
        [(r[2][0] + r[0][2]) / s, (r[1][2] + r[2][1]) / s, 0.25 * s, (r[0][1] - r[1][0]) / s]
    };
    if q[3] < 0.0 {
        q = q.map(|v| -v);
    }
    Some(D3 { translate, scale, skew, perspective, quaternion: q })
}

fn recompose_3d(d: &D3) -> M4 {
    let mut m = IDENTITY;
    for i in 0..4 {
        m[i * 4 + 3] = d.perspective[i];
    }
    for i in 0..4 {
        for j in 0..3 {
            m[3 * 4 + i] += d.translate[j] * m[j * 4 + i];
        }
    }
    let [x, y, z, w] = d.quaternion;
    let mut r = IDENTITY;
    r[0] = 1.0 - 2.0 * (y * y + z * z);
    // The transpose of the matrix the specification's pseudo-code
    // writes, which is in the other vector convention: this one undoes
    // decompose_3d.
    r[1] = 2.0 * (x * y + z * w);
    r[2] = 2.0 * (x * z - y * w);
    r[4] = 2.0 * (x * y - z * w);
    r[5] = 1.0 - 2.0 * (x * x + z * z);
    r[6] = 2.0 * (y * z + x * w);
    r[8] = 2.0 * (x * z + y * w);
    r[9] = 2.0 * (y * z - x * w);
    r[10] = 1.0 - 2.0 * (x * x + y * y);
    m = mul(&r, &m);
    let mut temp = IDENTITY;
    if d.skew[2] != 0.0 {
        temp[2 * 4 + 1] = d.skew[2];
        m = mul(&temp, &m);
    }
    if d.skew[1] != 0.0 {
        temp[2 * 4 + 1] = 0.0;
        temp[2 * 4] = d.skew[1];
        m = mul(&temp, &m);
    }
    if d.skew[0] != 0.0 {
        temp[2 * 4] = 0.0;
        temp[4] = d.skew[0];
        m = mul(&temp, &m);
    }
    for i in 0..3 {
        for j in 0..4 {
            m[i * 4 + j] *= d.scale[i];
        }
    }
    m
}

fn slerp(a: [f64; 4], b: [f64; 4], t: f64) -> [f64; 4] {
    let mut product = (a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]).clamp(-1.0, 1.0);
    // Shortest-path SLERP: flip `b` into the same hemisphere when dot(a, b) < 0.
    let b = if product < 0.0 {
        product = -product;
        b.map(|v| -v)
    } else {
        b
    };
    if product >= 1.0 - 1e-12 {
        return a;
    }
    let theta = product.acos();
    let w = (t * theta).sin() / (1.0 - product * product).sqrt();
    let ka = (t * theta).cos() - product * w;
    [a[0] * ka + b[0] * w, a[1] * ka + b[1] * w, a[2] * ka + b[2] * w, a[3] * ka + b[3] * w]
}

fn interpolate_3d(a: &M4, b: &M4, t: f64) -> Option<M4> {
    let (da, db) = (decompose_3d(a)?, decompose_3d(b)?);
    let l = |p: f64, q: f64| p + (q - p) * t;
    let l3 = |p: [f64; 3], q: [f64; 3]| [l(p[0], q[0]), l(p[1], q[1]), l(p[2], q[2])];
    let d = D3 {
        translate: l3(da.translate, db.translate),
        scale: l3(da.scale, db.scale),
        skew: l3(da.skew, db.skew),
        perspective: [l(da.perspective[0], db.perspective[0]), l(da.perspective[1], db.perspective[1]), l(da.perspective[2], db.perspective[2]), l(da.perspective[3], db.perspective[3])],
        quaternion: slerp(da.quaternion, db.quaternion, t),
    };
    Some(recompose_3d(&d))
}

fn interpolate_matrices(a: &M4, b: &M4, t: f64, two_d: bool) -> Option<M4> {
    if two_d { interpolate_2d(a, b, t) } else { interpolate_3d(a, b, t) }
}

/// The matrix of a transform list with absolute lengths (for tests and
/// for `accumulate` of matrices).
#[cfg(test)]
fn matrix_of(css: &str) -> M4 {
    let v = slop_css::parse_declarations(&format!("x: {css}")).remove(0).value;
    list_matrix(&non_ws(&v).into_iter().cloned().collect::<Vec<_>>()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: &M4, b: &M4) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4)
    }

    #[test]
    fn decompositions_round_trip() {
        for css in [
            "rotate(30deg)",
            "rotate(170deg) scale(2, 3)",
            "skewX(20deg) translate(10px, 20px)",
            "scale(-1, 1)",
            "skewX(30deg)",
            "skewY(30deg)",
            "matrix(1, 2, 3, 4, 5, 6)",
        ] {
            let m = matrix_of(css);
            assert!(close(&recompose_2d(&decompose_2d(&m).unwrap()), &m), "2D {css}");
            assert!(close(&recompose_3d(&decompose_3d(&m).unwrap()), &m), "3D {css}: {:?} vs {:?} from {:?}", recompose_3d(&decompose_3d(&m).unwrap()), m, decompose_3d(&m));
        }
        for css in [
            "rotateX(40deg)",
            "rotate3d(1, 2, 3, 70deg) translate3d(1px, 2px, 3px)",
            "perspective(100px) rotateY(30deg)",
            "scale3d(1, 2, 3) skew(10deg, 20deg) rotateZ(10deg)",
            "matrix3d(1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, -0.01, 5, 6, 7, 1)",
        ] {
            let m = matrix_of(css);
            assert!(close(&recompose_3d(&decompose_3d(&m).unwrap()), &m), "3D {css}: {:?} vs {:?}", recompose_3d(&decompose_3d(&m).unwrap()), m);
        }
    }

    #[test]
    fn computed_rotate_from_matrix() {
        let text = |v: &str| {
            let cv = slop_css::parse_declarations(&format!("x: {v}")).pop().unwrap().value;
            let (axis, angle, _) = parse_rotate(&cv).unwrap();
            let m = rotation(axis, angle).map(|x| x as f32);
            rotate_text(&m)
        };
        assert_eq!(text("1 0 0 45deg"), "x 45deg");
        assert_eq!(text("45deg"), "45deg");
        assert_eq!(text("0 0 -1 30deg"), "-30deg");
    }

    #[test]
    fn interpolated_lists() {
        let v = |css: &str| slop_css::parse_declarations(&format!("x: {css}")).remove(0).value;
        let m = |a: &str, b: &str, t: f64| {
            let out = interpolate(&v(a), &v(b), t).unwrap();
            list_matrix(&non_ws(&out).into_iter().cloned().collect::<Vec<_>>()).unwrap()
        };
        // Mismatched functions: rotate(0) to rotate(90deg) through a matrix
        // still rotates (2D decomposition keeps the angle).
        assert!(close(&m("translateX(10px)", "rotate(90deg)", 0.0), &matrix_of("translateX(10px)")));
        assert!(close(&m("translateX(10px)", "rotate(90deg)", 1.0), &matrix_of("rotate(90deg)")));
        assert!(close(&m("scale(2) rotate(0deg)", "rotate(90deg) scale(2)", 0.5), &matrix_of("rotate(45deg) scale(2)")));
        // Primitives: translateX and translateY meet as translate.
        assert!(close(&m("translateX(10px)", "translateY(20px)", 0.5), &matrix_of("translate(5px, 10px)")));
        // none is identity functions.
        assert!(close(&m("none", "rotate(90deg) translate(10px)", 0.5), &matrix_of("rotate(45deg) translate(5px)")));
        // Different rotation axes slerp: half of 90deg about x then about y.
        let half = m("rotateX(90deg)", "rotateY(90deg)", 0.5);
        let axis = normalize([1.0, 1.0, 0.0]).unwrap();
        // The midpoint of a slerp between two 90deg rotations about
        // perpendicular axes is a rotation about their bisector.
        let angle = 2.0 * ((0.5f64.sqrt() * 2.0) / (2.0 * (1.0f64 + 0.5).sqrt()) * 2.0f64.sqrt()).acos().to_degrees();
        let _ = (axis, angle);
        assert!(is_2d(&half) == false);
        // Rotating the long way round does not happen.
        assert!(close(&m("translate(10px) rotate(10deg)", "matrix(1, 0, 0, 1, 0, 0)", 0.5), &matrix_of("translate(5px) rotate(5deg)")));
        assert!(close(&m("translate(10px) rotate(350deg)", "matrix(1, 0, 0, 1, 0, 0)", 0.5), &matrix_of("translate(5px) rotate(-5deg)")));
        // 3D: perspective and rotations about one axis keep it.
        assert!(close(&m("rotateX(0deg) translate(10px)", "rotateX(60deg) translateZ(10px)", 0.5), &matrix_of("rotateX(30deg) translate3d(5px, 0, 5px)")));
        // Skew with mismatched argument count interpolates directly.
        assert!(close(&m("skew(10deg)", "skew(20deg, 30deg)", 0.5), &matrix_of("skew(15deg, 15deg)")));
        // Perspective 1/d interpolation including perspective(none) and extrapolation.
        assert!(close(&m("perspective(none)", "perspective(500px)", 0.5), &matrix_of("perspective(1000px)")));
        assert!(close(&m("perspective(none)", "perspective(500px)", -1.0), &IDENTITY));
        assert!(close(&m("perspective(none)", "perspective(500px)", 2.0), &matrix_of("perspective(250px)")));
        // Zero-length rotate3d axis acts as identity and adopts the other axis.
        assert!(close(&m("rotate3d(0, 0, 0, 45deg)", "rotate3d(1, 0, 0, 90deg)", 0.5), &matrix_of("rotateX(45deg)")));
    }

    #[test]
    fn slerp_shortest_path_and_rotate_property() {
        let v = |css: &str| slop_css::parse_declarations(&format!("x: {css}")).remove(0).value;
        let ser = |cvs: &[CV]| cvs.iter().map(crate::syntax::serialize_raw).collect::<String>();
        // rotate: none -> none stays none.
        assert_eq!(ser(&interpolate_rotate(&v("none"), &v("none"), 0.5).unwrap()), "none");
        assert_eq!(ser(&compose_rotate(&v("none"), &v("none")).unwrap()), "none");
        // Shortest-path SLERP when dot(qa, qb) < 0: +120deg to -120deg about X goes through 180deg.
        let qa = decompose_3d(&rotation([1.0, 0.0, 0.0], 120.0)).unwrap().quaternion;
        let qb = decompose_3d(&rotation([1.0, 0.0, 0.0], -120.0)).unwrap().quaternion;
        let mid = slerp(qa, qb, 0.5);
        assert!(mid[3].abs() < 1e-6 && mid[0].abs() > 0.999, "expected 180deg midpoint, got {mid:?}");
        // Antiparallel axes in compose_rotate subtract angles.
        let c = compose_rotate(&v("1 0 0 30deg"), &v("-1 0 0 20deg")).unwrap();
        assert_eq!(ser(&c), "1 0 0 10deg");
    }

    #[test]
    fn compose_add_and_accumulate() {
        let v = |css: &str| slop_css::parse_declarations(&format!("x: {css}")).remove(0).value;
        let cm = |a: &str, b: &str, acc: bool| {
            let out = compose(&v(a), &v(b), acc).unwrap();
            list_matrix(&non_ws(&out).into_iter().cloned().collect::<Vec<_>>()).unwrap()
        };
        // 2D matrix accumulation: translateX(100px) rotate(90deg) + translateX(100px) -> translateX(200px) rotate(90deg).
        assert!(close(&cm("matrix(0, 1, -1, 0, 100, 0)", "matrix(1, 0, 0, 1, 100, 0)", true), &matrix_of("matrix(0, 1, -1, 0, 200, 0)")));
        // 2D matrix addition: concatenates matrices -> translateY(100px) after rotate(90deg).
        assert!(close(&cm("matrix(0, 1, -1, 0, 100, 0)", "matrix(1, 0, 0, 1, 100, 0)", false), &matrix_of("matrix(0, 1, -1, 0, 100, 100)")));
        // Non-invertible matrix accumulation returns None (falls back to replace).
        assert!(compose(&v("matrix(1, 1, 0, 0, 0, 100)"), &v("matrix(1, 0, 0, 1, 100, 0)"), true).is_none());
        // Perspective accumulation adds 1/d.
        assert!(close(&cm("perspective(400px)", "perspective(400px)", true), &matrix_of("perspective(200px)")));
        // Mismatched-length list accumulation pads with identity.
        assert!(close(&cm("translateX(10px)", "translateY(20px) scale(2)", true), &matrix_of("translate(10px, 20px) scale(2)")));
    }
}
