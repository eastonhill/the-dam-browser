//! CSS Motion Path Level 1 evaluation (`offset-path`, `offset-distance`,
//! `offset-rotate`, `offset-anchor`, `offset-position`).

use std::f32::consts::{FRAC_PI_2, PI, TAU};

use slop_html::Document;
use slop_style::{
    ClipBox, ClipShape, Length, MotionPathStyle, OffsetAnchor, OffsetPath, OffsetPosition,
    RaySize, ShapeRadius,
};

/// Containing block geometry needed to resolve CSS Motion Path `<coord-box>`,
/// `ray()`, `<basic-shape>`, and `offset-position`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MotionCb {
    pub border_box: [f32; 4],
    pub padding_box: [f32; 4],
    pub content_box: [f32; 4],
    pub border_radii: [f32; 4],
    pub border_widths: [f32; 4],
    pub paddings: [f32; 4],
}

impl MotionCb {
    pub(crate) fn from_rect(rect: [f32; 4]) -> Self {
        Self {
            border_box: rect,
            padding_box: rect,
            content_box: rect,
            border_radii: [0.0; 4],
            border_widths: [0.0; 4],
            paddings: [0.0; 4],
        }
    }

    pub(crate) fn coord_box(&self, cbox: ClipBox) -> ([f32; 4], [f32; 4]) {
        match cbox {
            ClipBox::Border | ClipBox::Stroke | ClipBox::View | ClipBox::Margin | ClipBox::HalfBorder => {
                (self.border_box, self.border_radii)
            }
            ClipBox::Padding => {
                let r = inset_radii(self.border_radii, self.border_widths);
                (self.padding_box, r)
            }
            ClipBox::Content | ClipBox::Fill => {
                let r = inset_radii(inset_radii(self.border_radii, self.border_widths), self.paddings);
                (self.content_box, r)
            }
        }
    }
}

fn inset_radii(r: [f32; 4], edge: [f32; 4]) -> [f32; 4] {
    // edge = [top, right, bottom, left]; r = [tl, tr, br, bl]
    [
        (r[0] - edge[0].max(edge[3])).max(0.0),
        (r[1] - edge[0].max(edge[1])).max(0.0),
        (r[2] - edge[2].max(edge[1])).max(0.0),
        (r[3] - edge[2].max(edge[3])).max(0.0),
    ]
}

/// Evaluate the CSS Motion Path 1 4×4 column-major transform matrix in the
/// element's `transform-origin` coordinate frame.
///
/// `box_rect` is `[bx, by, bw, bh]` in layout coordinates (including any
/// `position: relative` offset). `transform_origin` is `[ox, oy]` relative
/// to the element's border box.
pub(crate) fn resolve_motion_matrix(
    motion: &MotionPathStyle,
    box_rect: [f32; 4],
    transform_origin: [f32; 2],
    cb: &MotionCb,
    zoom: f32,
    doc: Option<&Document>,
) -> Option<[f32; 16]> {
    let (px, py, tangent_rad) = evaluate_motion_point(motion, box_rect, cb, zoom, doc)?;
    let [bx, by, bw, bh] = box_rect;
    let [ox, oy] = transform_origin;
    let [ax, ay] = match &motion.anchor {
        OffsetAnchor::Auto => [ox, oy],
        OffsetAnchor::Pos([lx, ly]) => [lx.resolve(bw), ly.resolve(bh)],
    };
    let rot_rad = if motion.rotate.auto {
        tangent_rad + motion.rotate.angle_deg.to_radians()
    } else {
        motion.rotate.angle_deg.to_radians()
    };
    let rel_px = px - bx;
    let rel_py = py - by;
    let (s, c) = rot_rad.sin_cos();
    let dx0 = ox - ax;
    let dy0 = oy - ay;
    let tx = (rel_px - ox) + c * dx0 - s * dy0;
    let ty = (rel_py - oy) + s * dx0 + c * dy0;
    Some([
        c, s, 0.0, 0.0,
        -s, c, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        tx, ty, 0.0, 1.0,
    ])
}

/// Evaluate the target point `(x, y)` in layout coordinates and the path's
/// tangent direction `tangent_rad` (in radians from `+X`, clockwise Y-down).
pub(crate) fn evaluate_motion_point(
    motion: &MotionPathStyle,
    box_rect: [f32; 4],
    cb: &MotionCb,
    zoom: f32,
    doc: Option<&Document>,
) -> Option<(f32, f32, f32)> {
    let [bx, by, bw, bh] = box_rect;
    match &motion.path {
        OffsetPath::None => None,
        OffsetPath::Path(d) => {
            let (ox, oy) = match &motion.position {
                OffsetPosition::Pos([lx, ly]) => {
                    let r = cb.padding_box;
                    (r[0] + lx.resolve(r[2]), r[1] + ly.resolve(r[3]))
                }
                OffsetPosition::Normal | OffsetPosition::Auto => (bx, by),
            };
            let sampler = build_svg_path_sampler(d, ox, oy, zoom);
            Some(sampler.sample(&motion.distance))
        }
        OffsetPath::Ray {
            angle_deg,
            size,
            contain,
            position,
            coord_box,
        } => {
            let ([rx, ry, rw, rh], _) = cb.coord_box(*coord_box);
            let (sx, sy) = if let Some([lx, ly]) = position {
                (rx + lx.resolve(rw), ry + ly.resolve(rh))
            } else {
                match &motion.position {
                    OffsetPosition::Pos([lx, ly]) => (rx + lx.resolve(rw), ry + ly.resolve(rh)),
                    OffsetPosition::Auto => (bx, by),
                    OffsetPosition::Normal => (rx + rw * 0.5, ry + rh * 0.5),
                }
            };
            let a_rad = angle_deg.to_radians();
            let dx = a_rad.sin();
            let dy = -a_rad.cos();
            let tangent_rad = (*angle_deg - 90.0).to_radians();
            let mut ray_len = compute_ray_length(sx, sy, dx, dy, [rx, ry, rw, rh], *size);
            if *contain {
                ray_len = (ray_len - bw.max(bh) * 0.5).max(0.0);
            }
            let dist = motion.distance.resolve(ray_len);
            Some((sx + dx * dist, sy + dy * dist, tangent_rad))
        }
        OffsetPath::CoordBox(cbox) => {
            let (rect, radii) = cb.coord_box(*cbox);
            let sampler = build_rounded_rect_sampler(rect, radii, radii);
            Some(sampler.sample(&motion.distance))
        }
        OffsetPath::Shape(shape, cbox) => {
            let (rect, _) = cb.coord_box(*cbox);
            evaluate_basic_shape(shape, rect, &motion.distance)
        }
        OffsetPath::Url(id) => {
            let (ox, oy) = match &motion.position {
                OffsetPosition::Pos([lx, ly]) => {
                    let r = cb.padding_box;
                    (r[0] + lx.resolve(r[2]), r[1] + ly.resolve(r[3]))
                }
                OffsetPosition::Normal | OffsetPosition::Auto => (bx, by),
            };
            let doc = doc?;
            let sampler = build_svg_url_sampler(doc, id, ox, oy, zoom)?;
            Some(sampler.sample(&motion.distance))
        }
    }
}

fn compute_ray_length(sx: f32, sy: f32, dx: f32, dy: f32, rect: [f32; 4], size: RaySize) -> f32 {
    let [rx, ry, rw, rh] = rect;
    let dl = sx - rx;
    let dr = (rx + rw) - sx;
    let dt = sy - ry;
    let db = (ry + rh) - sy;
    match size {
        RaySize::ClosestSide => dl.min(dr).min(dt).min(db).max(0.0),
        RaySize::FarthestSide => dl.abs().max(dr.abs()).max(dt.abs()).max(db.abs()),
        RaySize::ClosestCorner => {
            let c0 = dl.hypot(dt);
            let c1 = dr.hypot(dt);
            let c2 = dl.hypot(db);
            let c3 = dr.hypot(db);
            c0.min(c1).min(c2).min(c3)
        }
        RaySize::FarthestCorner => {
            let c0 = dl.hypot(dt);
            let c1 = dr.hypot(dt);
            let c2 = dl.hypot(db);
            let c3 = dr.hypot(db);
            c0.max(c1).max(c2).max(c3)
        }
        RaySize::Sides => {
            if sx <= rx || sx >= rx + rw || sy <= ry || sy >= ry + rh {
                return 0.0;
            }
            let tx = if dx > 1e-6 {
                dr / dx
            } else if dx < -1e-6 {
                -dl / dx
            } else {
                f32::INFINITY
            };
            let ty = if dy > 1e-6 {
                db / dy
            } else if dy < -1e-6 {
                -dt / dy
            } else {
                f32::INFINITY
            };
            let t = tx.min(ty);
            if t.is_finite() { t.max(0.0) } else { 0.0 }
        }
    }
}

fn evaluate_basic_shape(shape: &ClipShape, rect: [f32; 4], distance: &Length) -> Option<(f32, f32, f32)> {
    let [rx, ry, rw, rh] = rect;
    match shape {
        ClipShape::Inset { edges, radii, radii_y } => {
            let top = edges[0].resolve(rh);
            let right = edges[1].resolve(rw);
            let bottom = edges[2].resolve(rh);
            let left = edges[3].resolve(rw);
            let iw = (rw - left - right).max(0.0);
            let ih = (rh - top - bottom).max(0.0);
            let rx_arr = [
                radii[0].resolve(rw).max(0.0),
                radii[1].resolve(rw).max(0.0),
                radii[2].resolve(rw).max(0.0),
                radii[3].resolve(rw).max(0.0),
            ];
            let ry_arr = match radii_y {
                Some(ry_l) => [
                    ry_l[0].resolve(rh).max(0.0),
                    ry_l[1].resolve(rh).max(0.0),
                    ry_l[2].resolve(rh).max(0.0),
                    ry_l[3].resolve(rh).max(0.0),
                ],
                None => [
                    radii[0].resolve(rh).max(0.0),
                    radii[1].resolve(rh).max(0.0),
                    radii[2].resolve(rh).max(0.0),
                    radii[3].resolve(rh).max(0.0),
                ],
            };
            let sampler = build_rounded_rect_sampler([rx + left, ry + top, iw, ih], rx_arr, ry_arr);
            Some(sampler.sample(distance))
        }
        ClipShape::Circle { radius, cx, cy } => {
            let cxp = rx + cx.resolve(rw);
            let cyp = ry + cy.resolve(rh);
            let r = resolve_circle_radius(radius, cxp, cyp, rect);
            if r <= 1e-6 {
                return Some((cxp, cyp, FRAC_PI_2));
            }
            let perim = TAU * r;
            let raw = distance.resolve(perim);
            let mut d = raw % perim;
            if d < 0.0 {
                d += perim;
            }
            let theta = d / r;
            let x = cxp + r * theta.cos();
            let y = cyp + r * theta.sin();
            Some((x, y, theta + FRAC_PI_2))
        }
        ClipShape::Ellipse { rx: erx, ry: ery, cx, cy } => {
            let cxp = rx + cx.resolve(rw);
            let cyp = ry + cy.resolve(rh);
            let a = resolve_ellipse_axis(erx, cxp, rx, rw);
            let b = resolve_ellipse_axis(ery, cyp, ry, rh);
            let sampler = build_ellipse_sampler(cxp, cyp, a, b);
            Some(sampler.sample(distance))
        }
        ClipShape::Polygon { points, .. } => {
            if points.is_empty() {
                return None;
            }
            let pts: Vec<[f32; 2]> = points
                .iter()
                .map(|[lx, ly]| [rx + lx.resolve(rw), ry + ly.resolve(rh)])
                .collect();
            let mut b = PathBuilder::new();
            b.move_to(pts[0][0], pts[0][1]);
            for p in &pts[1..] {
                b.line_to(p[0], p[1]);
            }
            b.close();
            Some(b.finish().sample(distance))
        }
        ClipShape::Shape(sp) => {
            let pts = sp.flatten(rect);
            if pts.is_empty() {
                return None;
            }
            let mut b = PathBuilder::new();
            b.move_to(pts[0][0], pts[0][1]);
            for p in &pts[1..] {
                b.line_to(p[0], p[1]);
            }
            let closed = sp.cmds.iter().any(|c| matches!(c, slop_style::shape::ShapeCmd::Close));
            if closed {
                b.close();
            }
            Some(b.finish().sample(distance))
        }
        ClipShape::Box => {
            let sampler = build_rounded_rect_sampler(rect, [0.0; 4], [0.0; 4]);
            Some(sampler.sample(distance))
        }
        ClipShape::Path { d, .. } => {
            let sampler = build_svg_path_sampler(d, rx, ry, 1.0);
            Some(sampler.sample(distance))
        }
        ClipShape::Url(_) => None,
    }
}

fn resolve_circle_radius(r: &ShapeRadius, cx: f32, cy: f32, rect: [f32; 4]) -> f32 {
    let [rx, ry, rw, rh] = rect;
    let dl = (cx - rx).abs();
    let dr = (rx + rw - cx).abs();
    let dt = (cy - ry).abs();
    let db = (ry + rh - cy).abs();
    match r {
        ShapeRadius::Len(l) => {
            let diag = rw.hypot(rh) / std::f32::consts::SQRT_2;
            l.resolve(diag).max(0.0)
        }
        ShapeRadius::ClosestSide => dl.min(dr).min(dt).min(db),
        ShapeRadius::FarthestSide => dl.max(dr).max(dt).max(db),
        ShapeRadius::ClosestCorner => {
            dl.hypot(dt).min(dr.hypot(dt)).min(dl.hypot(db)).min(dr.hypot(db))
        }
        ShapeRadius::FarthestCorner => {
            dl.hypot(dt).max(dr.hypot(dt)).max(dl.hypot(db)).max(dr.hypot(db))
        }
    }
}

fn resolve_ellipse_axis(r: &ShapeRadius, c: f32, start: f32, size: f32) -> f32 {
    let d0 = (c - start).abs();
    let d1 = (start + size - c).abs();
    match r {
        ShapeRadius::Len(l) => l.resolve(size).max(0.0),
        ShapeRadius::ClosestSide | ShapeRadius::ClosestCorner => d0.min(d1),
        ShapeRadius::FarthestSide | ShapeRadius::FarthestCorner => d0.max(d1),
    }
}

// ----- Arc-length path sampler --------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Seg {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    len: f32,
    cum: f32,
    angle: f32,
}

struct PathSampler {
    segs: Vec<Seg>,
    total_len: f32,
    closed: bool,
    first_pt: [f32; 2],
    first_angle: f32,
}

impl PathSampler {
    fn sample(&self, distance: &Length) -> (f32, f32, f32) {
        if self.segs.is_empty() || self.total_len <= 1e-6 {
            return (self.first_pt[0], self.first_pt[1], self.first_angle);
        }
        let raw = distance.resolve(self.total_len);
        let d = if self.closed {
            let mut m = raw % self.total_len;
            if m < 0.0 {
                m += self.total_len;
            }
            if (m - self.total_len).abs() < 1e-6 {
                0.0
            } else {
                m
            }
        } else {
            raw.clamp(0.0, self.total_len)
        };
        // Binary search for the segment whose cumulative end >= d.
        let idx = self
            .segs
            .partition_point(|s| s.cum + s.len < d)
            .min(self.segs.len() - 1);
        let seg = &self.segs[idx];
        let t = if seg.len > 1e-6 {
            ((d - seg.cum) / seg.len).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (
            seg.x0 + (seg.x1 - seg.x0) * t,
            seg.y0 + (seg.y1 - seg.y0) * t,
            seg.angle,
        )
    }
}

struct PathBuilder {
    segs: Vec<Seg>,
    total_len: f32,
    closed: bool,
    has_first: bool,
    first_pt: [f32; 2],
    cur: [f32; 2],
    sub_start: [f32; 2],
}

impl PathBuilder {
    fn new() -> Self {
        Self {
            segs: Vec::new(),
            total_len: 0.0,
            closed: false,
            has_first: false,
            first_pt: [0.0, 0.0],
            cur: [0.0, 0.0],
            sub_start: [0.0, 0.0],
        }
    }

    fn move_to(&mut self, x: f32, y: f32) {
        if !self.has_first {
            self.first_pt = [x, y];
            self.has_first = true;
        }
        self.cur = [x, y];
        self.sub_start = [x, y];
    }

    fn line_to(&mut self, x: f32, y: f32) {
        if !self.has_first {
            self.move_to(x, y);
            return;
        }
        let dx = x - self.cur[0];
        let dy = y - self.cur[1];
        let len = dx.hypot(dy);
        if len > 1e-6 {
            self.segs.push(Seg {
                x0: self.cur[0],
                y0: self.cur[1],
                x1: x,
                y1: y,
                len,
                cum: self.total_len,
                angle: dy.atan2(dx),
            });
            self.total_len += len;
        }
        self.cur = [x, y];
    }

    fn close(&mut self) {
        self.line_to(self.sub_start[0], self.sub_start[1]);
        self.closed = true;
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let [x0, y0] = self.cur;
        let steps = 24;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let mt = 1.0 - t;
            let px = mt * mt * x0 + 2.0 * mt * t * cx + t * t * x;
            let py = mt * mt * y0 + 2.0 * mt * t * cy + t * t * y;
            self.line_to(px, py);
        }
    }

    fn cubic_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        let [x0, y0] = self.cur;
        let steps = 32;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let mt = 1.0 - t;
            let px = mt * mt * mt * x0
                + 3.0 * mt * mt * t * c1x
                + 3.0 * mt * t * t * c2x
                + t * t * t * x;
            let py = mt * mt * mt * y0
                + 3.0 * mt * mt * t * c1y
                + 3.0 * mt * t * t * c2y
                + t * t * t * y;
            self.line_to(px, py);
        }
    }

    fn arc_to(
        &mut self,
        mut rx: f32,
        mut ry: f32,
        x_rot_deg: f32,
        large_arc: bool,
        sweep: bool,
        x: f32,
        y: f32,
    ) {
        let [x1, y1] = self.cur;
        if (x - x1).abs() < 1e-6 && (y - y1).abs() < 1e-6 {
            return;
        }
        rx = rx.abs();
        ry = ry.abs();
        if rx < 1e-6 || ry < 1e-6 {
            self.line_to(x, y);
            return;
        }
        let phi = x_rot_deg.to_radians();
        let (sin_p, cos_p) = phi.sin_cos();
        let dx2 = (x1 - x) * 0.5;
        let dy2 = (y1 - y) * 0.5;
        let x1p = cos_p * dx2 + sin_p * dy2;
        let y1p = -sin_p * dx2 + cos_p * dy2;
        let mut rx2 = rx * rx;
        let mut ry2 = ry * ry;
        let x1p2 = x1p * x1p;
        let y1p2 = y1p * y1p;
        let lambda = x1p2 / rx2 + y1p2 / ry2;
        if lambda > 1.0 {
            let s = lambda.sqrt();
            rx *= s;
            ry *= s;
            rx2 = rx * rx;
            ry2 = ry * ry;
        }
        let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
        let den = rx2 * y1p2 + ry2 * x1p2;
        let coef = if den > 1e-12 {
            let sign = if large_arc == sweep { -1.0 } else { 1.0 };
            sign * (num / den).sqrt()
        } else {
            0.0
        };
        let cxp = coef * (rx * y1p / ry);
        let cyp = coef * (-ry * x1p / rx);
        let cx = cos_p * cxp - sin_p * cyp + (x1 + x) * 0.5;
        let cy = sin_p * cxp + cos_p * cyp + (y1 + y) * 0.5;

        let vec_angle = |ux: f32, uy: f32, vx: f32, vy: f32| -> f32 {
            let dot = ux * vx + uy * vy;
            let det = ux * vy - uy * vx;
            det.atan2(dot)
        };
        let ux = (x1p - cxp) / rx;
        let uy = (y1p - cyp) / ry;
        let vx = (-x1p - cxp) / rx;
        let vy = (-y1p - cyp) / ry;
        let theta1 = vec_angle(1.0, 0.0, ux, uy);
        let mut dtheta = vec_angle(ux, uy, vx, vy);
        if !sweep && dtheta > 0.0 {
            dtheta -= TAU;
        } else if sweep && dtheta < 0.0 {
            dtheta += TAU;
        }
        let steps = ((dtheta.abs() / (PI / 24.0)).ceil() as usize).clamp(8, 128);
        for i in 1..=steps {
            let t = theta1 + dtheta * (i as f32 / steps as f32);
            let (st, ct) = t.sin_cos();
            let px = cos_p * rx * ct - sin_p * ry * st + cx;
            let py = sin_p * rx * ct + cos_p * ry * st + cy;
            self.line_to(px, py);
        }
    }

    fn finish(self) -> PathSampler {
        let first_angle = self.segs.first().map_or(0.0, |s| s.angle);
        PathSampler {
            segs: self.segs,
            total_len: self.total_len,
            closed: self.closed,
            first_pt: self.first_pt,
            first_angle,
        }
    }
}

fn build_rounded_rect_sampler(rect: [f32; 4], mut rx: [f32; 4], mut ry: [f32; 4]) -> PathSampler {
    let [x, y, w, h] = rect;
    // Clamp overlapping corner radii proportionally (CSS Backgrounds 3 §5.5).
    let mut f = 1.0_f32;
    let check = |sum: f32, side: f32, f: &mut f32| {
        if sum > side && sum > 1e-6 {
            *f = f.min(side / sum);
        }
    };
    check(rx[0] + rx[1], w, &mut f);
    check(rx[3] + rx[2], w, &mut f);
    check(ry[0] + ry[3], h, &mut f);
    check(ry[1] + ry[2], h, &mut f);
    for i in 0..4 {
        rx[i] *= f;
        ry[i] *= f;
    }

    let mut b = PathBuilder::new();
    // CSS Shapes 1 §3.1: start at the left end of the top straight edge, go clockwise.
    b.move_to(x + rx[0], y);
    b.line_to(x + w - rx[1], y);
    if rx[1] > 1e-4 && ry[1] > 1e-4 {
        add_quarter_arc(&mut b, x + w - rx[1], y + ry[1], rx[1], ry[1], -FRAC_PI_2, 0.0);
    }
    b.line_to(x + w, y + h - ry[2]);
    if rx[2] > 1e-4 && ry[2] > 1e-4 {
        add_quarter_arc(&mut b, x + w - rx[2], y + h - ry[2], rx[2], ry[2], 0.0, FRAC_PI_2);
    }
    b.line_to(x + rx[3], y + h);
    if rx[3] > 1e-4 && ry[3] > 1e-4 {
        add_quarter_arc(&mut b, x + rx[3], y + h - ry[3], rx[3], ry[3], FRAC_PI_2, PI);
    }
    b.line_to(x, y + ry[0]);
    if rx[0] > 1e-4 && ry[0] > 1e-4 {
        add_quarter_arc(&mut b, x + rx[0], y + ry[0], rx[0], ry[0], PI, PI + FRAC_PI_2);
    }
    b.close();
    b.finish()
}

fn add_quarter_arc(b: &mut PathBuilder, cx: f32, cy: f32, rx: f32, ry: f32, a0: f32, a1: f32) {
    let steps = 24;
    for i in 1..=steps {
        let a = a0 + (a1 - a0) * (i as f32 / steps as f32);
        let (sa, ca) = a.sin_cos();
        b.line_to(cx + rx * ca, cy + ry * sa);
    }
}

fn build_ellipse_sampler(cx: f32, cy: f32, a: f32, b_rad: f32) -> PathSampler {
    let mut pb = PathBuilder::new();
    if a <= 1e-6 && b_rad <= 1e-6 {
        pb.move_to(cx, cy);
        pb.closed = true;
        return pb.finish();
    }
    // Start at 3 o'clock (angle 0) and go clockwise (increasing angle in Y-down).
    pb.move_to(cx + a, cy);
    let steps = 128;
    for i in 1..=steps {
        let t = TAU * (i as f32 / steps as f32);
        let (st, ct) = t.sin_cos();
        pb.line_to(cx + a * ct, cy + b_rad * st);
    }
    pb.closed = true;
    pb.finish()
}

// ----- SVG path data parser -----------------------------------------------------------------

struct SvgPathParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SvgPathParser<'a> {
    fn new(s: &'a str) -> Self {
        Self { bytes: s.as_bytes(), pos: 0 }
    }

    fn skip_ws_comma(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek_cmd(&mut self) -> Option<u8> {
        self.skip_ws_comma();
        let &b = self.bytes.get(self.pos)?;
        if b.is_ascii_alphabetic() { Some(b) } else { None }
    }

    fn has_number(&mut self) -> bool {
        self.skip_ws_comma();
        matches!(self.bytes.get(self.pos), Some(b'0'..=b'9' | b'+' | b'-' | b'.'))
    }

    fn next_number(&mut self) -> Option<f32> {
        self.skip_ws_comma();
        let start = self.pos;
        if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
            self.pos += 1;
        }
        let mut digits = false;
        while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
            digits = true;
            self.pos += 1;
        }
        if matches!(self.bytes.get(self.pos), Some(b'.')) {
            self.pos += 1;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                digits = true;
                self.pos += 1;
            }
        }
        if !digits {
            self.pos = start;
            return None;
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            let exp_start = self.pos;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let mut exp_digits = false;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                exp_digits = true;
                self.pos += 1;
            }
            if !exp_digits {
                self.pos = exp_start;
            }
        }
        std::str::from_utf8(&self.bytes[start..self.pos]).ok()?.parse::<f32>().ok()
    }

    fn next_flag(&mut self) -> Option<bool> {
        self.skip_ws_comma();
        match self.bytes.get(self.pos) {
            Some(b'0') => {
                self.pos += 1;
                Some(false)
            }
            Some(b'1') => {
                self.pos += 1;
                Some(true)
            }
            _ => None,
        }
    }
}

fn build_svg_path_sampler(d: &str, ox: f32, oy: f32, zoom: f32) -> PathSampler {
    let mut p = SvgPathParser::new(d);
    let mut b = PathBuilder::new();
    let mut cx = 0.0_f32;
    let mut cy = 0.0_f32;
    let mut sx = 0.0_f32;
    let mut sy = 0.0_f32;
    let mut last_ctrl_c: Option<(f32, f32)> = None;
    let mut last_ctrl_q: Option<(f32, f32)> = None;
    let mut cmd = 0u8;

    loop {
        if let Some(c) = p.peek_cmd() {
            cmd = c;
            p.pos += 1;
        } else if cmd == 0 || !p.has_number() {
            break;
        }
        let rel = cmd.is_ascii_lowercase();
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let (Some(mut x), Some(mut y)) = (p.next_number(), p.next_number()) else { break };
                if rel {
                    x += cx;
                    y += cy;
                }
                cx = x;
                cy = y;
                sx = x;
                sy = y;
                b.move_to(ox + cx * zoom, oy + cy * zoom);
                last_ctrl_c = None;
                last_ctrl_q = None;
                cmd = if rel { b'l' } else { b'L' };
            }
            b'L' => {
                let (Some(mut x), Some(mut y)) = (p.next_number(), p.next_number()) else { break };
                if rel {
                    x += cx;
                    y += cy;
                }
                cx = x;
                cy = y;
                b.line_to(ox + cx * zoom, oy + cy * zoom);
                last_ctrl_c = None;
                last_ctrl_q = None;
            }
            b'H' => {
                let Some(mut x) = p.next_number() else { break };
                if rel {
                    x += cx;
                }
                cx = x;
                b.line_to(ox + cx * zoom, oy + cy * zoom);
                last_ctrl_c = None;
                last_ctrl_q = None;
            }
            b'V' => {
                let Some(mut y) = p.next_number() else { break };
                if rel {
                    y += cy;
                }
                cy = y;
                b.line_to(ox + cx * zoom, oy + cy * zoom);
                last_ctrl_c = None;
                last_ctrl_q = None;
            }
            b'C' => {
                let (Some(mut x1), Some(mut y1), Some(mut x2), Some(mut y2), Some(mut x), Some(mut y)) = (
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                ) else {
                    break;
                };
                if rel {
                    x1 += cx;
                    y1 += cy;
                    x2 += cx;
                    y2 += cy;
                    x += cx;
                    y += cy;
                }
                b.cubic_to(
                    ox + x1 * zoom,
                    oy + y1 * zoom,
                    ox + x2 * zoom,
                    oy + y2 * zoom,
                    ox + x * zoom,
                    oy + y * zoom,
                );
                last_ctrl_c = Some((x2, y2));
                last_ctrl_q = None;
                cx = x;
                cy = y;
            }
            b'S' => {
                let (Some(mut x2), Some(mut y2), Some(mut x), Some(mut y)) = (
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                ) else {
                    break;
                };
                if rel {
                    x2 += cx;
                    y2 += cy;
                    x += cx;
                    y += cy;
                }
                let (x1, y1) = match last_ctrl_c {
                    Some((lx, ly)) => (2.0 * cx - lx, 2.0 * cy - ly),
                    None => (cx, cy),
                };
                b.cubic_to(
                    ox + x1 * zoom,
                    oy + y1 * zoom,
                    ox + x2 * zoom,
                    oy + y2 * zoom,
                    ox + x * zoom,
                    oy + y * zoom,
                );
                last_ctrl_c = Some((x2, y2));
                last_ctrl_q = None;
                cx = x;
                cy = y;
            }
            b'Q' => {
                let (Some(mut x1), Some(mut y1), Some(mut x), Some(mut y)) = (
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                ) else {
                    break;
                };
                if rel {
                    x1 += cx;
                    y1 += cy;
                    x += cx;
                    y += cy;
                }
                b.quad_to(
                    ox + x1 * zoom,
                    oy + y1 * zoom,
                    ox + x * zoom,
                    oy + y * zoom,
                );
                last_ctrl_q = Some((x1, y1));
                last_ctrl_c = None;
                cx = x;
                cy = y;
            }
            b'T' => {
                let (Some(mut x), Some(mut y)) = (p.next_number(), p.next_number()) else { break };
                if rel {
                    x += cx;
                    y += cy;
                }
                let (x1, y1) = match last_ctrl_q {
                    Some((lx, ly)) => (2.0 * cx - lx, 2.0 * cy - ly),
                    None => (cx, cy),
                };
                b.quad_to(
                    ox + x1 * zoom,
                    oy + y1 * zoom,
                    ox + x * zoom,
                    oy + y * zoom,
                );
                last_ctrl_q = Some((x1, y1));
                last_ctrl_c = None;
                cx = x;
                cy = y;
            }
            b'A' => {
                let (Some(rx), Some(ry), Some(rot), Some(la), Some(sw), Some(mut x), Some(mut y)) = (
                    p.next_number(),
                    p.next_number(),
                    p.next_number(),
                    p.next_flag(),
                    p.next_flag(),
                    p.next_number(),
                    p.next_number(),
                ) else {
                    break;
                };
                if rel {
                    x += cx;
                    y += cy;
                }
                b.arc_to(
                    rx * zoom,
                    ry * zoom,
                    rot,
                    la,
                    sw,
                    ox + x * zoom,
                    oy + y * zoom,
                );
                cx = x;
                cy = y;
                last_ctrl_c = None;
                last_ctrl_q = None;
            }
            b'Z' => {
                b.close();
                cx = sx;
                cy = sy;
                last_ctrl_c = None;
                last_ctrl_q = None;
                cmd = 0;
            }
            _ => break,
        }
    }
    b.finish()
}

fn build_svg_url_sampler(doc: &Document, id: &str, ox: f32, oy: f32, zoom: f32) -> Option<PathSampler> {
    let target = doc.descendants(Document::ROOT).find(|&n| {
        doc.element(n).is_some_and(|el| el.attr("id") == Some(id))
    })?;
    let el = doc.element(target)?;
    let attr_f = |k: &str| el.attr(k).and_then(|s| s.trim().parse::<f32>().ok());
    match el.name.as_str() {
        "path" => Some(build_svg_path_sampler(el.attr("d")?, ox, oy, zoom)),
        "rect" => {
            let x = attr_f("x").unwrap_or(0.0) * zoom;
            let y = attr_f("y").unwrap_or(0.0) * zoom;
            let w = attr_f("width").unwrap_or(0.0).max(0.0) * zoom;
            let h = attr_f("height").unwrap_or(0.0).max(0.0) * zoom;
            let rx = attr_f("rx").or_else(|| attr_f("ry")).unwrap_or(0.0).max(0.0) * zoom;
            let ry = attr_f("ry").or_else(|| attr_f("rx")).unwrap_or(0.0).max(0.0) * zoom;
            Some(build_rounded_rect_sampler([ox + x, oy + y, w, h], [rx; 4], [ry; 4]))
        }
        "circle" => {
            let cx = ox + attr_f("cx").unwrap_or(0.0) * zoom;
            let cy = oy + attr_f("cy").unwrap_or(0.0) * zoom;
            let r = attr_f("r").unwrap_or(0.0).max(0.0) * zoom;
            Some(build_ellipse_sampler(cx, cy, r, r))
        }
        "ellipse" => {
            let cx = ox + attr_f("cx").unwrap_or(0.0) * zoom;
            let cy = oy + attr_f("cy").unwrap_or(0.0) * zoom;
            let rx = attr_f("rx").unwrap_or(0.0).max(0.0) * zoom;
            let ry = attr_f("ry").unwrap_or(0.0).max(0.0) * zoom;
            Some(build_ellipse_sampler(cx, cy, rx, ry))
        }
        "line" => {
            let mut b = PathBuilder::new();
            b.move_to(ox + attr_f("x1").unwrap_or(0.0) * zoom, oy + attr_f("y1").unwrap_or(0.0) * zoom);
            b.line_to(ox + attr_f("x2").unwrap_or(0.0) * zoom, oy + attr_f("y2").unwrap_or(0.0) * zoom);
            Some(b.finish())
        }
        "polygon" | "polyline" => {
            let pts_str = el.attr("points")?;
            let mut p = SvgPathParser::new(pts_str);
            let mut b = PathBuilder::new();
            let mut first = true;
            while let (Some(x), Some(y)) = (p.next_number(), p.next_number()) {
                if first {
                    b.move_to(ox + x * zoom, oy + y * zoom);
                    first = false;
                } else {
                    b.line_to(ox + x * zoom, oy + y * zoom);
                }
            }
            if el.name == "polygon" {
                b.close();
            }
            Some(b.finish())
        }
        _ => None,
    }
}
