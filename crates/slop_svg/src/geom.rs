//! Geometry: affine transforms, path data (SVG 2, section 9.3), arcs,
//! flattening curves to polylines and stroking polylines into polygons.

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

pub const fn pt(x: f32, y: f32) -> Point {
    Point { x, y }
}

impl std::ops::Add for Point {
    type Output = Point;
    fn add(self, o: Point) -> Point {
        pt(self.x + o.x, self.y + o.y)
    }
}

impl std::ops::Sub for Point {
    type Output = Point;
    fn sub(self, o: Point) -> Point {
        pt(self.x - o.x, self.y - o.y)
    }
}

impl std::ops::Mul<f32> for Point {
    type Output = Point;
    fn mul(self, k: f32) -> Point {
        pt(self.x * k, self.y * k)
    }
}

impl Point {
    pub fn len(self) -> f32 {
        self.x.hypot(self.y)
    }
    pub fn dot(self, o: Point) -> f32 {
        self.x * o.x + self.y * o.y
    }
    pub fn lerp(self, o: Point, t: f32) -> Point {
        self + (o - self) * t
    }
}

/// An affine transform `[a b c d e f]`: x' = a x + c y + e, y' = b x + d y + f.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform(pub [f32; 6]);

impl Default for Transform {
    fn default() -> Self {
        Transform::IDENTITY
    }
}

impl Transform {
    pub const IDENTITY: Transform = Transform([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    pub fn translate(x: f32, y: f32) -> Transform {
        Transform([1.0, 0.0, 0.0, 1.0, x, y])
    }

    pub fn scale(x: f32, y: f32) -> Transform {
        Transform([x, 0.0, 0.0, y, 0.0, 0.0])
    }

    /// `self` applied after `inner`.
    pub fn then(self, inner: Transform) -> Transform {
        let [a, b, c, d, e, f] = self.0;
        let [a2, b2, c2, d2, e2, f2] = inner.0;
        Transform([a * a2 + c * b2, b * a2 + d * b2, a * c2 + c * d2, b * c2 + d * d2, a * e2 + c * f2 + e, b * e2 + d * f2 + f])
    }

    pub fn apply(&self, p: Point) -> Point {
        let [a, b, c, d, e, f] = self.0;
        pt(a * p.x + c * p.y + e, b * p.x + d * p.y + f)
    }

    pub fn invert(&self) -> Option<Transform> {
        let [a, b, c, d, e, f] = self.0;
        let det = a * d - b * c;
        if det.abs() < 1e-12 {
            return None;
        }
        let (ia, ib, ic, id) = (d / det, -b / det, -c / det, a / det);
        Some(Transform([ia, ib, ic, id, -(ia * e + ic * f), -(ib * e + id * f)]))
    }

    /// How much the transform scales lengths, on average.
    pub fn scale_factor(&self) -> f32 {
        let [a, b, c, d, ..] = self.0;
        (a * d - b * c).abs().sqrt().max(1e-6)
    }
}

/// Numbers in a transform list or path: `1.5.5` is 1.5 then .5, `1-2` is 1 then -2.
pub fn numbers(s: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if let Some((n, len)) = number(&b[i..]) {
            out.push(n);
            i += len;
        } else {
            i += 1;
        }
    }
    out
}

/// One number at the start of `b` (after separators), with the bytes used.
fn number(b: &[u8]) -> Option<(f32, usize)> {
    let mut i = 0;
    while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b',') {
        i += 1;
    }
    let start = i;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let mut digits = false;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits = true;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits = true;
        }
    }
    if !digits {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    let n: f32 = std::str::from_utf8(&b[start..i]).ok()?.parse().ok()?;
    n.is_finite().then_some((n, i))
}

/// One SVG path number (SVG 2 §9.3.9): a decimal point must be followed by
/// at least one digit (e.g. `23.` is invalid and stops path parsing).
fn path_number(b: &[u8]) -> Option<(f32, usize)> {
    let mut i = 0;
    while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b',') {
        i += 1;
    }
    let start = i;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let mut digits = false;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits = true;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits = true;
        }
        if i == frac_start {
            return None;
        }
    }
    if !digits {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    let n: f32 = std::str::from_utf8(&b[start..i]).ok()?.parse().ok()?;
    n.is_finite().then_some((n, i))
}

/// `translate(10 20) rotate(45 5 5) scale(2)`, composed left to right.
pub fn parse_transform(s: &str) -> Transform {
    parse_transform_in(s, [0.0, 0.0])
}

/// Like [`parse_transform`], returning `None` for empty, whitespace-only, or
/// invalid transform lists (used for paint-server template inheritance).
pub fn parse_transform_opt(s: &str) -> Option<Transform> {
    parse_transform_in_opt(s, [0.0, 0.0])
}

/// A transform list, also in CSS syntax (`rotate(0.5turn) translateX(50%)`),
/// with percentages of `reference` (the transform box's width and height).
pub fn parse_transform_in(s: &str, reference: [f32; 2]) -> Transform {
    parse_transform_in_opt(s, reference).unwrap_or(Transform::IDENTITY)
}

/// Like [`parse_transform_in`], returning `None` if `s` is empty or invalid.
pub fn parse_transform_in_opt(s: &str, reference: [f32; 2]) -> Option<Transform> {
    let mut t = Transform::IDENTITY;
    let mut rest = s;
    let mut parsed = false;
    while let Some(open) = rest.find('(') {
        let name = rest[..open].trim().trim_start_matches(',').trim().to_ascii_lowercase();
        let close = rest[open..].find(')')?;
        let inner = &rest[open + 1..open + close];
        rest = &rest[open + close + 1..];
        // Arguments with their units (CSS transforms: `10px`, `45deg`, `0.5turn`, `50%`).
        let parts: Vec<&str> = inner.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|p| !p.is_empty()).collect();
        let args = if parts.len() == numbers(inner).len() { parts.iter().map(|p| numbers(p).first().copied().unwrap_or(0.0)).collect() } else { numbers(inner) };
        let units: Vec<String> = if parts.len() == args.len() {
            parts.iter().map(|p| unit_of(p).to_ascii_lowercase()).collect()
        } else {
            vec![String::new(); args.len()]
        };
        // matrix() takes plain numbers: a unit makes the whole list invalid.
        if name == "matrix" && units.iter().any(|u| !u.is_empty()) {
            return None;
        }
        let arg = |i: usize, default: f32| args.get(i).copied().unwrap_or(default);
        // A length; percentages of the reference box.
        let len = |i: usize, axis: usize, default: f32| match units.get(i).map(String::as_str) {
            Some("%") => arg(i, 0.0) / 100.0 * reference[axis],
            Some("em" | "rem") => arg(i, 0.0) * 16.0,
            Some("in") => arg(i, 0.0) * 96.0,
            Some("cm") => arg(i, 0.0) * 96.0 / 2.54,
            Some("mm") => arg(i, 0.0) * 96.0 / 25.4,
            Some("pt") => arg(i, 0.0) * 4.0 / 3.0,
            _ => arg(i, default),
        };
        // An angle in degrees (unitless numbers are degrees, as in SVG).
        let angle = |i: usize| {
            let v = arg(i, 0.0);
            match units.get(i).map(String::as_str) {
                Some("rad") => v.to_degrees(),
                Some("turn") => v * 360.0,
                Some("grad") => v * 0.9,
                _ => v,
            }
        };
        let rotate = |deg: f32| {
            let (sin, cos) = deg.to_radians().sin_cos();
            Transform([cos, sin, -sin, cos, 0.0, 0.0])
        };
        // A scale factor (CSS allows percentages).
        let factor = |i: usize, default: f32| if units.get(i).is_some_and(|u| u == "%") { arg(i, 0.0) / 100.0 } else { arg(i, default) };
        let m = match name.as_str() {
            "matrix" if args.len() == 6 => Transform([args[0], args[1], args[2], args[3], args[4], args[5]]),
            "translate" if !args.is_empty() && args.len() <= 2 => Transform::translate(len(0, 0, 0.0), len(1, 1, 0.0)),
            "translatex" if args.len() == 1 => Transform::translate(len(0, 0, 0.0), 0.0),
            "translatey" if args.len() == 1 => Transform::translate(0.0, len(0, 1, 0.0)),
            "scale" if !args.is_empty() && args.len() <= 2 => Transform::scale(factor(0, 1.0), factor(1, factor(0, 1.0))),
            "scalex" if args.len() == 1 => Transform::scale(factor(0, 1.0), 1.0),
            "scaley" if args.len() == 1 => Transform::scale(1.0, factor(0, 1.0)),
            "rotate" | "rotatez" => {
                // One angle, or an angle and a centre of plain numbers.
                if !(args.len() == 1 || (args.len() == 3 && units[1..].iter().all(|u| u.is_empty()))) || inner.trim_end().ends_with(',') {
                    return None;
                }
                let (cx, cy) = (arg(1, 0.0), arg(2, 0.0));
                Transform::translate(cx, cy).then(rotate(angle(0))).then(Transform::translate(-cx, -cy))
            }
            "skewx" if args.len() == 1 => Transform([1.0, 0.0, angle(0).to_radians().tan(), 1.0, 0.0, 0.0]),
            "skewy" if args.len() == 1 => Transform([1.0, angle(0).to_radians().tan(), 0.0, 1.0, 0.0, 0.0]),
            "skew" if !args.is_empty() && args.len() <= 2 => Transform([1.0, angle(1).to_radians().tan(), angle(0).to_radians().tan(), 1.0, 0.0, 0.0]),
            _ => return None,
        };
        t = t.then(m);
        parsed = true;
    }
    if !parsed || !rest.trim().is_empty() {
        return None;
    }
    Some(t)
}

/// A path segment in absolute user coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seg {
    Move(Point),
    Line(Point),
    Quad(Point, Point),
    Cubic(Point, Point, Point),
    /// Intermediate cubic piece of a subdivided elliptical arc (no marker vertex at its end).
    ArcSub(Point, Point, Point),
    Close,
}

/// Parse SVG path data. Stops at the first error, keeping what came before
/// (SVG 2, 9.5.4 "Error handling in path data").
pub fn parse_path(d: &str) -> Vec<Seg> {
    let b = d.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let (mut cur, mut start) = (pt(0.0, 0.0), pt(0.0, 0.0));
    let mut last_ctrl: Option<(u8, Point)> = None;
    let mut cmd = 0u8;
    let mut bearing: f32 = 0.0;
    let num = |i: &mut usize| -> Option<f32> {
        let (n, len) = path_number(&b[*i..])?;
        *i += len;
        Some(n)
    };
    let rot_rel = |dx: f32, dy: f32, bearing: f32| -> Point {
        if bearing == 0.0 {
            pt(dx, dy)
        } else {
            let (s, c) = bearing.to_radians().sin_cos();
            pt(dx * c - dy * s, dx * s + dy * c)
        }
    };
    // Arc flags may be written without separators: "a1 1 0 011 1".
    let flag = |i: &mut usize| -> Option<f32> {
        while *i < b.len() && (b[*i].is_ascii_whitespace() || b[*i] == b',') {
            *i += 1;
        }
        match b.get(*i) {
            Some(b'0') => {
                *i += 1;
                Some(0.0)
            }
            Some(b'1') => {
                *i += 1;
                Some(1.0)
            }
            _ => None,
        }
    };
    loop {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b',') {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if b[i].is_ascii_alphabetic() {
            cmd = b[i];
            i += 1;
            if out.is_empty() && !matches!(cmd, b'M' | b'm') {
                break;
            }
            if cmd == b'z' || cmd == b'Z' {
                out.push(Seg::Close);
                cur = start;
                last_ctrl = None;
                continue;
            }
        } else if cmd == 0 || cmd == b'z' || cmd == b'Z' {
            break;
        }
        let rel = cmd.is_ascii_lowercase();
        let base = if rel { cur } else { pt(0.0, 0.0) };
        let point = |i: &mut usize, bearing: f32| -> Option<Point> {
            let x = num(i)?;
            let y = num(i)?;
            Some(if rel { base + rot_rel(x, y, bearing) } else { pt(x, y) })
        };
        let ok = (|| -> Option<()> {
            match cmd.to_ascii_uppercase() {
                b'M' => {
                    cur = point(&mut i, bearing)?;
                    start = cur;
                    out.push(Seg::Move(cur));
                    // Further pairs are implicit line-tos.
                    cmd = if rel { b'l' } else { b'L' };
                    last_ctrl = None;
                }
                b'L' => {
                    cur = point(&mut i, bearing)?;
                    out.push(Seg::Line(cur));
                    last_ctrl = None;
                }
                b'H' => {
                    let x = num(&mut i)?;
                    cur = if rel { cur + rot_rel(x, 0.0, bearing) } else { pt(x, cur.y) };
                    out.push(Seg::Line(cur));
                    last_ctrl = None;
                }
                b'V' => {
                    let y = num(&mut i)?;
                    cur = if rel { cur + rot_rel(0.0, y, bearing) } else { pt(cur.x, y) };
                    out.push(Seg::Line(cur));
                    last_ctrl = None;
                }
                b'B' => {
                    let angle = num(&mut i)?;
                    bearing = if rel { bearing + angle } else { angle };
                    last_ctrl = None;
                }
                b'C' => {
                    let (c1, c2, p) = (point(&mut i, bearing)?, point(&mut i, bearing)?, point(&mut i, bearing)?);
                    out.push(Seg::Cubic(c1, c2, p));
                    last_ctrl = Some((b'C', c2));
                    cur = p;
                }
                b'S' => {
                    let c1 = match last_ctrl {
                        Some((b'C', c)) => cur * 2.0 - c,
                        _ => cur,
                    };
                    let (c2, p) = (point(&mut i, bearing)?, point(&mut i, bearing)?);
                    out.push(Seg::Cubic(c1, c2, p));
                    last_ctrl = Some((b'C', c2));
                    cur = p;
                }
                b'Q' => {
                    let (c, p) = (point(&mut i, bearing)?, point(&mut i, bearing)?);
                    out.push(Seg::Quad(c, p));
                    last_ctrl = Some((b'Q', c));
                    cur = p;
                }
                b'T' => {
                    let c = match last_ctrl {
                        Some((b'Q', c)) => cur * 2.0 - c,
                        _ => cur,
                    };
                    let p = point(&mut i, bearing)?;
                    out.push(Seg::Quad(c, p));
                    last_ctrl = Some((b'Q', c));
                    cur = p;
                }
                b'A' => {
                    let (rx, ry, rot) = (num(&mut i)?, num(&mut i)?, num(&mut i)?);
                    let (large, sweep) = (flag(&mut i)?, flag(&mut i)?);
                    let p = point(&mut i, bearing)?;
                    let rot = if rel { rot + bearing } else { rot };
                    arc(&mut out, cur, rx, ry, rot, large != 0.0, sweep != 0.0, p);
                    cur = p;
                    last_ctrl = None;
                }
                _ => return None,
            }
            Some(())
        })();
        if ok.is_none() {
            break;
        }
        if out.len() > 1_000_000 {
            break;
        }
    }
    out
}

/// An elliptical arc as cubic Béziers (SVG 2, appendix B.2.4 "Conversion from
/// endpoint to center parameterization").
#[allow(clippy::too_many_arguments)]
pub fn arc(out: &mut Vec<Seg>, p0: Point, rx: f32, ry: f32, rotation: f32, large: bool, sweep: bool, p1: Point) {
    let (rx0, ry0) = ((rx as f64).abs(), (ry as f64).abs());
    if rx0 == 0.0 || ry0 == 0.0 || !rx0.is_finite() || !ry0.is_finite() {
        out.push(Seg::Line(p1));
        return;
    }
    if (p0 - p1).len() < 1e-9 {
        return;
    }
    let (sin, cos) = (rotation as f64).to_radians().sin_cos();
    let dx = (p0.x as f64 - p1.x as f64) * 0.5;
    let dy = (p0.y as f64 - p1.y as f64) * 0.5;
    let x1 = cos * dx + sin * dy;
    let y1 = -sin * dx + cos * dy;
    // Scale radii in f64 so tiny non-zero radii (e.g. 1e-20) don't underflow.
    let mut rx = rx0;
    let mut ry = ry0;
    let lambda = (x1 / rx).powi(2) + (y1 / ry).powi(2);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let (rx, ry, sin, cos, x1, y1) = (rx as f32, ry as f32, sin as f32, cos as f32, x1 as f32, y1 as f32);
    if rx == 0.0 || ry == 0.0 || !rx.is_finite() || !ry.is_finite() {
        out.push(Seg::Line(p1));
        return;
    }
    let num = (rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1).max(0.0);
    let den = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let mut k = if den > 0.0 { (num / den).sqrt() } else { 0.0 };
    if large == sweep {
        k = -k;
    }
    let (cx1, cy1) = (k * rx * y1 / ry, -k * ry * x1 / rx);
    let mid = (p0 + p1) * 0.5;
    let center = pt(cos * cx1 - sin * cy1 + mid.x, sin * cx1 + cos * cy1 + mid.y);
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| {
        let a = (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
        a
    };
    let theta1 = angle(1.0, 0.0, (x1 - cx1) / rx, (y1 - cy1) / ry);
    let mut delta = angle((x1 - cx1) / rx, (y1 - cy1) / ry, (-x1 - cx1) / rx, (-y1 - cy1) / ry);
    if !sweep && delta > 0.0 {
        delta -= std::f32::consts::TAU;
    } else if sweep && delta < 0.0 {
        delta += std::f32::consts::TAU;
    }
    let n = (delta.abs() / std::f32::consts::FRAC_PI_2).ceil().max(1.0) as usize;
    let step = delta / n as f32;
    let kappa = 4.0 / 3.0 * (step / 4.0).tan();
    let on = |t: f32| {
        let (s, c) = t.sin_cos();
        pt(center.x + rx * c * cos - ry * s * sin, center.y + rx * c * sin + ry * s * cos)
    };
    let deriv = |t: f32| {
        let (s, c) = t.sin_cos();
        pt(-rx * s * cos - ry * c * sin, -rx * s * sin + ry * c * cos)
    };
    let mut t = theta1;
    for i in 0..n {
        let t2 = t + step;
        let (a, b) = (on(t), if i == n - 1 { p1 } else { on(t2) });
        let (c1, c2) = (a + deriv(t) * kappa, b - deriv(t2) * kappa);
        if i + 1 < n {
            out.push(Seg::ArcSub(c1, c2, b));
        } else {
            out.push(Seg::Cubic(c1, c2, b));
        }
        t = t2;
    }
}

/// A flattened subpath.
#[derive(Clone, Debug, Default)]
pub struct Polyline {
    pub points: Vec<Point>,
    pub closed: bool,
}

/// Turn segments into polylines, with curves split finely enough that the
/// error stays under `tolerance` (in the segments' own units).
pub fn flatten(segs: &[Seg], tolerance: f32) -> Vec<Polyline> {
    flatten_within(segs, tolerance, usize::MAX).unwrap_or_default()
}

/// `flatten`, giving up (`None`) once it would make more than `limit`
/// points, so a huge path costs no more than the caller can pay for.
pub fn flatten_within(segs: &[Seg], tolerance: f32, limit: usize) -> Option<Vec<Polyline>> {
    let tolerance = tolerance.max(1e-4);
    let mut out: Vec<Polyline> = Vec::new();
    let mut cur = pt(0.0, 0.0);
    let mut start = cur;
    let pieces = |len: f32| ((len / tolerance).sqrt().ceil() as usize).clamp(1, 200);
    let mut points = 0usize;
    for seg in segs {
        // Each segment adds at most 200 points: stop before going far past.
        if points > limit {
            return None;
        }
        points += match *seg {
            Seg::Quad(c, p) => pieces(((c - cur).len() + (p - c).len()) * 0.25),
            Seg::Cubic(c1, c2, p) | Seg::ArcSub(c1, c2, p) => pieces(((c1 - cur).len() + (c2 - c1).len() + (p - c2).len()) * 0.375),
            _ => 1,
        };
        match *seg {
            Seg::Move(p) => {
                out.push(Polyline { points: vec![p], closed: false });
                cur = p;
                start = p;
            }
            Seg::Close => {
                if let Some(last) = out.last_mut() {
                    last.closed = true;
                }
                cur = start;
                // Drawing after a close starts a new subpath at the start point.
                out.push(Polyline { points: vec![start], closed: false });
            }
            _ => {
                if out.is_empty() {
                    out.push(Polyline { points: vec![cur], closed: false });
                }
                let line = out.last_mut().unwrap();
                match *seg {
                    Seg::Line(p) => {
                        line.points.push(p);
                        cur = p;
                    }
                    Seg::Quad(c, p) => {
                        let n = pieces(((c - cur).len() + (p - c).len()) * 0.25);
                        for k in 1..=n {
                            let t = k as f32 / n as f32;
                            line.points.push(cur.lerp(c, t).lerp(c.lerp(p, t), t));
                        }
                        cur = p;
                    }
                    Seg::Cubic(c1, c2, p) | Seg::ArcSub(c1, c2, p) => {
                        let n = pieces(((c1 - cur).len() + (c2 - c1).len() + (p - c2).len()) * 0.375);
                        for k in 1..=n {
                            let t = k as f32 / n as f32;
                            let (a, b, c) = (cur.lerp(c1, t), c1.lerp(c2, t), c2.lerp(p, t));
                            line.points.push(a.lerp(b, t).lerp(b.lerp(c, t), t));
                        }
                        cur = p;
                    }
                    _ => {}
                }
            }
        }
    }
    if points > limit {
        return None;
    }
    out.retain(|l| l.points.len() > 1 || l.closed);
    Some(out)
}

/// Total length of polylines (closed ones include their closing segment).
pub fn length(lines: &[Polyline]) -> f32 {
    let mut total = 0.0;
    for l in lines {
        for w in l.points.windows(2) {
            total += (w[1] - w[0]).len();
        }
        if l.closed && l.points.len() > 1 {
            total += (l.points[0] - l.points[l.points.len() - 1]).len();
        }
    }
    total
}

/// Split polylines into dashes (SVG 2, 13.5.6 "Dashing"): `array` is the
/// dash/gap pattern (repeated twice when odd-length), `offset` how far into
/// the pattern each subpath starts. Each subpath restarts the pattern.
pub fn dash(lines: &[Polyline], array: &[f32], offset: f32) -> Vec<Polyline> {
    let pattern: Vec<f32> = if array.len() % 2 == 1 { array.iter().chain(array).copied().collect() } else { array.to_vec() };
    let period: f32 = pattern.iter().sum();
    if pattern.is_empty() || period <= 1e-6 || pattern.iter().any(|v| *v < 0.0 || !v.is_finite()) {
        return lines.to_vec();
    }
    let mut out = Vec::new();
    for line in lines {
        let mut pts = line.points.clone();
        if line.closed && pts.len() > 1 {
            pts.push(pts[0]);
        }
        // Where in the pattern the subpath starts.
        let mut pos = offset.rem_euclid(period);
        let mut index = 0;
        // `>` keeps zero-length dashes at the start ("0 10" with round caps draws dots).
        while pos > pattern[index] {
            pos -= pattern[index];
            index = (index + 1) % pattern.len();
        }
        // Distance left in the current dash or gap.
        let mut left = pattern[index] - pos;
        let mut on = index % 2 == 0;
        let mut current: Vec<Point> = if on { vec![pts[0]] } else { Vec::new() };
        let mut pieces = 0usize;
        for w in pts.windows(2) {
            let (mut a, b) = (w[0], w[1]);
            let mut seg = (b - a).len();
            while seg > left {
                let p = a.lerp(b, left / seg);
                if on {
                    current.push(p);
                    out.push(Polyline { points: std::mem::take(&mut current), closed: false });
                } else {
                    current = vec![p];
                }
                seg -= left;
                a = p;
                on = !on;
                index = (index + 1) % pattern.len();
                left = pattern[index];
                pieces += 1;
                if pieces > 100_000 {
                    return out;
                }
            }
            left -= seg;
            if on {
                current.push(b);
            }
        }
        if on && current.len() > 1 {
            out.push(Polyline { points: current, closed: false });
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Join {
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cap {
    Butt,
    Round,
    Square,
}

pub struct StrokeStyle {
    pub width: f32,
    pub join: Join,
    pub cap: Cap,
    pub miter_limit: f32,
}

fn circle(c: Point, r: f32, tolerance: f32) -> Vec<Point> {
    let n = ((std::f32::consts::PI / (1.0 - tolerance / r).clamp(-1.0, 1.0).acos().max(0.01)).ceil() as usize).clamp(8, 128);
    (0..n).map(|i| {
        let a = i as f32 / n as f32 * std::f32::consts::TAU;
        c + pt(a.cos(), a.sin()) * r
    }).collect()
}

/// Make a polygon wind counter-clockwise (in y-up terms), so that the
/// nonzero union of many polygons covers each once.
fn oriented(mut poly: Vec<Point>) -> Vec<Point> {
    let mut area = 0.0;
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
        area += a.x * b.y - b.x * a.y;
    }
    if area < 0.0 {
        poly.reverse();
    }
    poly
}

fn orient_slice(poly: &mut [Point]) {
    let mut area = 0.0;
    let n = poly.len();
    for i in 0..n {
        let (a, b) = (poly[i], poly[if i + 1 < n { i + 1 } else { 0 }]);
        area += a.x * b.y - b.x * a.y;
    }
    if area < 0.0 {
        poly.reverse();
    }
}

/// Append the outline of a stroked polyline into flat `out_pts` / `out_ends`
/// buffers (polygon `k` is `&out_pts[start..out_ends[k]]`), avoiding per-segment
/// heap allocations.
pub fn stroke_into(lines: &[Polyline], style: &StrokeStyle, tolerance: f32, out_pts: &mut Vec<Point>, out_ends: &mut Vec<usize>) {
    out_pts.clear();
    out_ends.clear();
    let hw = style.width / 2.0;
    if hw <= 0.0 {
        return;
    }
    let push_poly = |pts: &mut Vec<Point>, ends: &mut Vec<usize>, poly: &[Point]| {
        let start = pts.len();
        pts.extend_from_slice(poly);
        orient_slice(&mut pts[start..]);
        ends.push(pts.len());
    };
    let push_circle = |pts: &mut Vec<Point>, ends: &mut Vec<usize>, c: Point, r: f32| {
        let n = ((std::f32::consts::PI / (1.0 - tolerance / r).clamp(-1.0, 1.0).acos().max(0.01)).ceil() as usize).clamp(8, 128);
        let start = pts.len();
        for i in 0..n {
            let a = i as f32 / n as f32 * std::f32::consts::TAU;
            pts.push(c + pt(a.cos(), a.sin()) * r);
        }
        orient_slice(&mut pts[start..]);
        ends.push(pts.len());
    };
    let mut pts: Vec<Point> = Vec::new();
    for line in lines {
        pts.clear();
        pts.reserve(line.points.len());
        for &p in &line.points {
            if pts.last().is_none_or(|&q: &Point| (p - q).len() > 1e-5) {
                pts.push(p);
            }
        }
        if line.closed && pts.len() > 2 && (pts[0] - pts[pts.len() - 1]).len() < 1e-5 {
            pts.pop();
        }
        if pts.len() == 1 {
            match style.cap {
                Cap::Round => push_circle(out_pts, out_ends, pts[0], hw),
                Cap::Square => {
                    let p = pts[0];
                    push_poly(out_pts, out_ends, &[p + pt(-hw, -hw), p + pt(hw, -hw), p + pt(hw, hw), p + pt(-hw, hw)]);
                }
                Cap::Butt => {}
            }
            continue;
        }
        let n = pts.len();
        let segs = if line.closed { n } else { n - 1 };
        let normal = |a: Point, b: Point| {
            let d = b - a;
            let l = d.len().max(1e-9);
            pt(-d.y / l, d.x / l) * hw
        };
        for i in 0..segs {
            let (a, b) = (pts[i], pts[(i + 1) % n]);
            let nm = normal(a, b);
            push_poly(out_pts, out_ends, &[a + nm, b + nm, b - nm, a - nm]);
        }
        let join_range = if line.closed { 0..n } else { 1..n.saturating_sub(1) };
        for i in join_range {
            let (prev, v, next) = (pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]);
            let (d0, d1) = (v - prev, next - v);
            let cross = d0.x * d1.y - d0.y * d1.x;
            match style.join {
                Join::Round => {
                    if cross.abs() > 1e-6 || d0.dot(d1) < 0.0 {
                        push_circle(out_pts, out_ends, v, hw);
                    }
                }
                Join::Bevel | Join::Miter => {
                    if cross.abs() <= 1e-6 {
                        continue;
                    }
                    let s = if cross > 0.0 { -1.0f32 } else { 1.0f32 };
                    let (n0, n1) = (normal(prev, v), normal(v, next));
                    let (a, b) = (n0 * s, n1 * s);
                    let denom = hw * hw + a.dot(b);
                    let miter = if style.join == Join::Miter && denom > 1e-6 {
                        let m = (a + b) * (hw * hw / denom);
                        (m.len() / hw <= style.miter_limit).then_some(m)
                    } else {
                        None
                    };
                    match miter {
                        Some(m) => push_poly(out_pts, out_ends, &[v, v + a, v + m, v + b]),
                        None => push_poly(out_pts, out_ends, &[v, v + a, v + b]),
                    }
                }
            }
        }
        if !line.closed {
            for (end, toward) in [(pts[0], pts[1]), (pts[n - 1], pts[n - 2])] {
                match style.cap {
                    Cap::Butt => {}
                    Cap::Round => push_circle(out_pts, out_ends, end, hw),
                    Cap::Square => {
                        let d = end - toward;
                        let d = d * (hw / d.len().max(1e-9));
                        let nm = pt(-d.y, d.x);
                        push_poly(out_pts, out_ends, &[end + nm, end + nm + d, end - nm + d, end - nm]);
                    }
                }
            }
        }
    }
}

/// The outline of a stroked polyline as polygons whose nonzero union is the
/// stroke: one quad per segment, plus joins and caps.
pub fn stroke(lines: &[Polyline], style: &StrokeStyle, tolerance: f32) -> Vec<Vec<Point>> {
    let hw = style.width / 2.0;
    let mut out = Vec::new();
    if hw <= 0.0 {
        return out;
    }
    for line in lines {
        let mut pts: Vec<Point> = Vec::with_capacity(line.points.len());
        for &p in &line.points {
            if pts.last().is_none_or(|&q: &Point| (p - q).len() > 1e-5) {
                pts.push(p);
            }
        }
        if line.closed && pts.len() > 2 && (pts[0] - pts[pts.len() - 1]).len() < 1e-5 {
            pts.pop();
        }
        if pts.len() == 1 {
            // A zero-length subpath shows only round and square caps.
            match style.cap {
                Cap::Round => out.push(oriented(circle(pts[0], hw, tolerance))),
                Cap::Square => {
                    let p = pts[0];
                    out.push(oriented(vec![p + pt(-hw, -hw), p + pt(hw, -hw), p + pt(hw, hw), p + pt(-hw, hw)]));
                }
                Cap::Butt => {}
            }
            continue;
        }
        let n = pts.len();
        let segs = if line.closed { n } else { n - 1 };
        let normal = |a: Point, b: Point| {
            let d = b - a;
            let l = d.len().max(1e-9);
            pt(-d.y / l, d.x / l) * hw
        };
        for i in 0..segs {
            let (a, b) = (pts[i], pts[(i + 1) % n]);
            let nm = normal(a, b);
            out.push(oriented(vec![a + nm, b + nm, b - nm, a - nm]));
        }
        // Joins at every vertex that has a segment on both sides.
        let joins: Vec<usize> = if line.closed { (0..n).collect() } else { (1..n - 1).collect() };
        for i in joins {
            let (prev, v, next) = (pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]);
            let (d0, d1) = (v - prev, next - v);
            let cross = d0.x * d1.y - d0.y * d1.x;
            match style.join {
                Join::Round => {
                    if cross.abs() > 1e-6 || d0.dot(d1) < 0.0 {
                        out.push(oriented(circle(v, hw, tolerance)));
                    }
                }
                Join::Bevel | Join::Miter => {
                    // Only join the outer side of the bend; drawing a miter/bevel on
                    // the inner side shoots spikes across the canvas on wide strokes.
                    if cross.abs() <= 1e-6 {
                        continue;
                    }
                    let s = if cross > 0.0 { -1.0f32 } else { 1.0f32 };
                    let (n0, n1) = (normal(prev, v), normal(v, next));
                    let (a, b) = (n0 * s, n1 * s);
                    let denom = hw * hw + a.dot(b);
                    let miter = if style.join == Join::Miter && denom > 1e-6 {
                        let m = (a + b) * (hw * hw / denom);
                        (m.len() / hw <= style.miter_limit).then_some(m)
                    } else {
                        None
                    };
                    let poly = match miter {
                        Some(m) => vec![v, v + a, v + m, v + b],
                        None => vec![v, v + a, v + b],
                    };
                    out.push(oriented(poly));
                }
            }
        }
        if !line.closed {
            for (end, toward) in [(pts[0], pts[1]), (pts[n - 1], pts[n - 2])] {
                match style.cap {
                    Cap::Butt => {}
                    Cap::Round => out.push(oriented(circle(end, hw, tolerance))),
                    Cap::Square => {
                        let d = end - toward;
                        let d = d * (hw / d.len().max(1e-9));
                        let nm = pt(-d.y, d.x);
                        out.push(oriented(vec![end + nm, end + nm + d, end - nm + d, end - nm]));
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_syntax() {
        let p = parse_path("M10,10 l5-5h10v10 q5 5 10 0 t10 0 c1 1 2 2 3 3 s4 4 5 5 z m1.5.5 L2 2");
        assert_eq!(p[0], Seg::Move(pt(10.0, 10.0)));
        assert_eq!(p[1], Seg::Line(pt(15.0, 5.0)));
        assert_eq!(p[2], Seg::Line(pt(25.0, 5.0)));
        assert_eq!(p[3], Seg::Line(pt(25.0, 15.0)));
        assert!(matches!(p[5], Seg::Quad(c, _) if c == pt(40.0, 10.0)), "{:?}", p[5]);
        assert!(p.contains(&Seg::Close));
        assert_eq!(p[p.len() - 2], Seg::Move(pt(11.5, 10.5)));
        assert_eq!(numbers("1.5.5-2e1,3"), vec![1.5, 0.5, -20.0, 3.0]);
        // Arc flags without separators.
        let a = parse_path("M0 0a5 5 0 1010 0");
        assert!(matches!(a.last(), Some(Seg::Cubic(_, _, p)) if (p.x - 10.0).abs() < 1e-3 && p.y.abs() < 1e-3), "{a:?}");
        // Errors keep what came before.
        assert_eq!(parse_path("M1 1 L2 2 L3 x L4 4").len(), 2);
    }

    #[test]
    fn transforms() {
        let t = parse_transform("translate(10, 20) scale(2)");
        assert_eq!(t.apply(pt(1.0, 1.0)), pt(12.0, 22.0));
        let r = parse_transform("rotate(90 10 10)");
        let p = r.apply(pt(20.0, 10.0));
        assert!((p.x - 10.0).abs() < 1e-4 && (p.y - 20.0).abs() < 1e-4, "{p:?}");
        // CSS syntax with units.
        let c = parse_transform_in("rotate(0.25turn) translateX(50%) scale(200%, 1)", [10.0, 10.0]);
        let p = c.apply(pt(1.0, 0.0));
        assert!((p.x - 0.0).abs() < 1e-4 && (p.y - 7.0).abs() < 1e-4, "{p:?}");
        let p = parse_transform("rotate(45deg) skew(0, 0)").apply(pt(1.0, 0.0));
        assert!((p.x - p.y).abs() < 1e-5);
        let inv = t.invert().unwrap();
        let q = inv.apply(t.apply(pt(3.0, -4.0)));
        assert!((q.x - 3.0).abs() < 1e-4 && (q.y + 4.0).abs() < 1e-4);
    }

    #[test]
    fn dashes() {
        let line = Polyline { points: vec![pt(0.0, 0.0), pt(10.0, 0.0)], closed: false };
        let d = dash(std::slice::from_ref(&line), &[3.0, 2.0], 0.0);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].points, vec![pt(0.0, 0.0), pt(3.0, 0.0)]);
        assert_eq!(d[1].points, vec![pt(5.0, 0.0), pt(8.0, 0.0)]);
        // An offset moves the pattern backwards along the path.
        let d = dash(std::slice::from_ref(&line), &[3.0, 2.0], 1.0);
        assert_eq!(d[0].points, vec![pt(0.0, 0.0), pt(2.0, 0.0)]);
        // Zero-length dashes survive (round caps turn them into dots).
        assert_eq!(dash(std::slice::from_ref(&line), &[0.0, 5.0], 0.0).len(), 2);
        // Odd lists repeat: "2" means 2 on, 2 off.
        assert_eq!(dash(std::slice::from_ref(&line), &[2.0], 0.0).len(), 3);
        // A dash running round a corner keeps the corner.
        let corner = Polyline { points: vec![pt(0.0, 0.0), pt(2.0, 0.0), pt(2.0, 2.0)], closed: false };
        let d = dash(&[corner], &[3.0, 10.0], 0.0);
        assert_eq!(d[0].points, vec![pt(0.0, 0.0), pt(2.0, 0.0), pt(2.0, 1.0)]);
        // All zeros: solid.
        assert_eq!(dash(std::slice::from_ref(&line), &[0.0, 0.0], 0.0).len(), 1);
        let square = Polyline { points: vec![pt(0.0, 0.0), pt(1.0, 0.0), pt(1.0, 1.0), pt(0.0, 1.0)], closed: true };
        assert!((length(&[square]) - 4.0).abs() < 1e-6);
    }

    #[test]
    fn arcs_are_round() {
        let mut segs = vec![Seg::Move(pt(0.0, 0.0))];
        arc(&mut segs, pt(0.0, 0.0), 10.0, 10.0, 0.0, false, true, pt(20.0, 0.0));
        let lines = flatten(&segs, 0.01);
        for p in &lines[0].points {
            assert!(((*p - pt(10.0, 0.0)).len() - 10.0).abs() < 0.05, "{p:?}");
        }
        // Sweep flag 1 runs clockwise on screen: from the left end, over the top.
        assert!(lines[0].points[lines[0].points.len() / 2].y < -5.0);
    }
}

/// What follows the number at the start of `s`: its unit (`px`, `em`, `%`).
/// An `e` is an exponent only when digits follow it, so `1em` is 1 em.
pub fn unit_of(s: &str) -> &str {
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && matches!(b[i], b'+' | b'-') {
        i += 1;
    }
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
        i += 1;
    }
    if i < b.len() && matches!(b[i], b'e' | b'E') {
        let mut j = i + 1;
        if j < b.len() && matches!(b[j], b'+' | b'-') {
            j += 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    &s[i..]
}

#[cfg(test)]
mod unit_tests {
    use super::unit_of;

    #[test]
    fn units_follow_their_numbers() {
        assert_eq!(unit_of("1em"), "em");
        assert_eq!(unit_of("2.5ex"), "ex");
        assert_eq!(unit_of("1e3px"), "px");
        assert_eq!(unit_of("-1.5E-2%"), "%");
        assert_eq!(unit_of("12"), "");
    }
}
