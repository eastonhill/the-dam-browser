//! CSS Shapes 2 `shape()` and SVG `path()` parsing and polygon flattening
//! for `clip-path` (CSS Shapes 2 §3, CSS Masking 1 §8.1).

use slop_css::{ComponentValue as CV, Token};

use crate::values::{Ctx, Length, parse_angle, parse_length};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeOrigin {
    Start,
    End,
    Origin,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ShapeCmd {
    Move {
        by: bool,
        pt: [Length; 2],
    },
    Line {
        by: bool,
        pt: [Length; 2],
    },
    HLine {
        by: bool,
        x: Length,
    },
    VLine {
        by: bool,
        y: Length,
    },
    Curve {
        by: bool,
        pt: [Length; 2],
        c1: ([Length; 2], ShapeOrigin),
        c2: Option<([Length; 2], ShapeOrigin)>,
    },
    Smooth {
        by: bool,
        pt: [Length; 2],
        c2: Option<([Length; 2], ShapeOrigin)>,
    },
    Arc {
        by: bool,
        pt: [Length; 2],
        rx: Length,
        ry: Option<Length>,
        cw: bool,
        large: bool,
        rotate_deg: f32,
    },
    Close,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShapePath {
    pub even_odd: bool,
    pub start: [Length; 2],
    pub cmds: Vec<ShapeCmd>,
}

fn non_ws(v: &[CV]) -> Vec<&CV> {
    v.iter().filter(|x| !x.is_whitespace()).collect()
}

fn parse_len(v: &CV, ctx: &Ctx) -> Option<Length> {
    parse_length(std::slice::from_ref(v), ctx)
}

fn parse_pos_coord_x(v: &CV, ctx: &Ctx) -> Option<Length> {
    if let Some(w) = v.ident() {
        return match w.to_ascii_lowercase().as_str() {
            "left" | "x-start" => Some(Length::percent(0.0)),
            "center" => Some(Length::percent(50.0)),
            "right" | "x-end" => Some(Length::percent(100.0)),
            _ => None,
        };
    }
    parse_len(v, ctx)
}

fn parse_pos_coord_y(v: &CV, ctx: &Ctx) -> Option<Length> {
    if let Some(w) = v.ident() {
        return match w.to_ascii_lowercase().as_str() {
            "top" | "y-start" => Some(Length::percent(0.0)),
            "center" => Some(Length::percent(50.0)),
            "bottom" | "y-end" => Some(Length::percent(100.0)),
            _ => None,
        };
    }
    parse_len(v, ctx)
}

fn is_horiz_kw(w: &str) -> bool {
    matches!(w.to_ascii_lowercase().as_str(), "left" | "right" | "x-start" | "x-end")
}

fn is_vert_kw(w: &str) -> bool {
    matches!(w.to_ascii_lowercase().as_str(), "top" | "bottom" | "y-start" | "y-end")
}

fn edge_offset(edge: &str, offset: &Length) -> Length {
    match edge.to_ascii_lowercase().as_str() {
        "left" | "top" | "x-start" | "y-start" => offset.clone(),
        "right" | "bottom" | "x-end" | "y-end" => match offset {
            Length::Lin(l) => Length::Lin(crate::values::Lin {
                px: -l.px,
                pct: 100.0 - l.pct,
                has_pct: true,
            }),
            _ => offset.clone(),
        },
        _ => offset.clone(),
    }
}

/// Parse a CSS `<position>` (1..=4 tokens) into `[x, y]` `Length`s.
pub fn parse_position(toks: &[&CV], ctx: &Ctx) -> Option<[Length; 2]> {
    match toks {
        [a] => {
            if let Some(w) = a.ident() {
                let low = w.to_ascii_lowercase();
                if is_vert_kw(&low) {
                    return Some([Length::percent(50.0), parse_pos_coord_y(a, ctx)?]);
                }
                return Some([parse_pos_coord_x(a, ctx)?, Length::percent(50.0)]);
            }
            Some([parse_len(a, ctx)?, Length::percent(50.0)])
        }
        [a, b] => {
            let a_vert = a.ident().is_some_and(is_vert_kw);
            let b_horiz = b.ident().is_some_and(is_horiz_kw);
            if a_vert || b_horiz {
                Some([parse_pos_coord_x(b, ctx)?, parse_pos_coord_y(a, ctx)?])
            } else {
                Some([parse_pos_coord_x(a, ctx)?, parse_pos_coord_y(b, ctx)?])
            }
        }
        [a, b, c] => {
            // e.g. `right 10px center`, `center top 10px`, `left 10px top`, `top 10px left`
            if let Some(aw) = a.ident() {
                if let Some(off) = parse_len(b, ctx) {
                    if is_horiz_kw(aw) {
                        return Some([edge_offset(aw, &off), parse_pos_coord_y(c, ctx)?]);
                    }
                    if is_vert_kw(aw) {
                        return Some([parse_pos_coord_x(c, ctx)?, edge_offset(aw, &off)]);
                    }
                }
                if let (Some(bw), Some(off)) = (b.ident(), parse_len(c, ctx)) {
                    if is_horiz_kw(bw) {
                        return Some([edge_offset(bw, &off), parse_pos_coord_y(a, ctx)?]);
                    }
                    if is_vert_kw(bw) {
                        return Some([parse_pos_coord_x(a, ctx)?, edge_offset(bw, &off)]);
                    }
                }
            }
            None
        }
        [a, b, c, d] => {
            let (Some(aw), Some(cw)) = (a.ident(), c.ident()) else {
                return None;
            };
            let (Some(bo), Some(doff)) = (parse_len(b, ctx), parse_len(d, ctx)) else {
                return None;
            };
            if is_horiz_kw(aw) && is_vert_kw(cw) {
                Some([edge_offset(aw, &bo), edge_offset(cw, &doff)])
            } else if is_vert_kw(aw) && is_horiz_kw(cw) {
                Some([edge_offset(cw, &doff), edge_offset(aw, &bo)])
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_coord_pair(toks: &[&CV], ctx: &Ctx) -> Option<[Length; 2]> {
    if toks.len() != 2 {
        return None;
    }
    Some([parse_len(toks[0], ctx)?, parse_len(toks[1], ctx)?])
}

fn parse_control_point(toks: &[&CV], by: bool, ctx: &Ctx) -> Option<([Length; 2], ShapeOrigin)> {
    let default_origin = if by { ShapeOrigin::Start } else { ShapeOrigin::Origin };
    if toks.len() >= 3
        && toks[toks.len() - 2].ident().is_some_and(|w| w.eq_ignore_ascii_case("from"))
    {
        let origin = match toks.last()?.ident()?.to_ascii_lowercase().as_str() {
            "start" => ShapeOrigin::Start,
            "end" => ShapeOrigin::End,
            "origin" => ShapeOrigin::Origin,
            _ => return None,
        };
        let pt = parse_coord_pair(&toks[..toks.len() - 2], ctx)?;
        return Some((pt, origin));
    }
    if by {
        Some((parse_coord_pair(toks, ctx)?, default_origin))
    } else {
        Some((parse_position(toks, ctx)?, default_origin))
    }
}

/// Parse the argument list of `shape(...)`.
pub fn parse_shape_fn(values: &[CV], ctx: &Ctx) -> Option<ShapePath> {
    let mut segs = values.split(|v| *v == CV::Token(Token::Comma));
    let first = non_ws(segs.next()?);
    let mut even_odd = false;
    let mut idx = 0;
    if let Some(w) = first.first().and_then(|v| v.ident()) {
        if w.eq_ignore_ascii_case("evenodd") {
            even_odd = true;
            idx = 1;
        } else if w.eq_ignore_ascii_case("nonzero") {
            idx = 1;
        }
    }
    if !first.get(idx).and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("from")) {
        return None;
    }
    let start = parse_position(&first[idx + 1..], ctx)?;
    let mut cmds = Vec::new();
    for seg_raw in segs {
        let toks = non_ws(seg_raw);
        if toks.is_empty() {
            return None;
        }
        let cmd_kw = toks[0].ident()?.to_ascii_lowercase();
        match cmd_kw.as_str() {
            "close" => {
                if toks.len() != 1 {
                    return None;
                }
                cmds.push(ShapeCmd::Close);
            }
            "move" | "line" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                let pt = if by {
                    parse_coord_pair(&toks[2..], ctx)?
                } else {
                    parse_position(&toks[2..], ctx)?
                };
                if cmd_kw == "move" {
                    cmds.push(ShapeCmd::Move { by, pt });
                } else {
                    cmds.push(ShapeCmd::Line { by, pt });
                }
            }
            "hline" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                if toks.len() != 3 {
                    return None;
                }
                let x = if by { parse_len(toks[2], ctx)? } else { parse_pos_coord_x(toks[2], ctx)? };
                cmds.push(ShapeCmd::HLine { by, x });
            }
            "vline" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                if toks.len() != 3 {
                    return None;
                }
                let y = if by { parse_len(toks[2], ctx)? } else { parse_pos_coord_y(toks[2], ctx)? };
                cmds.push(ShapeCmd::VLine { by, y });
            }
            "curve" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                let with_pos = toks.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("with")))?;
                let pt = if by {
                    parse_coord_pair(&toks[2..with_pos], ctx)?
                } else {
                    parse_position(&toks[2..with_pos], ctx)?
                };
                let cp_toks = &toks[with_pos + 1..];
                let (c1, c2) = if let Some(slash) = cp_toks.iter().position(|v| **v == CV::Token(Token::Delim('/'))) {
                    (
                        parse_control_point(&cp_toks[..slash], by, ctx)?,
                        Some(parse_control_point(&cp_toks[slash + 1..], by, ctx)?),
                    )
                } else {
                    (parse_control_point(cp_toks, by, ctx)?, None)
                };
                cmds.push(ShapeCmd::Curve { by, pt, c1, c2 });
            }
            "smooth" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                let with_pos = toks.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("with")));
                let pt_end = with_pos.unwrap_or(toks.len());
                let pt = if by {
                    parse_coord_pair(&toks[2..pt_end], ctx)?
                } else {
                    parse_position(&toks[2..pt_end], ctx)?
                };
                let c2 = match with_pos {
                    Some(wp) => Some(parse_control_point(&toks[wp + 1..], by, ctx)?),
                    None => None,
                };
                cmds.push(ShapeCmd::Smooth { by, pt, c2 });
            }
            "arc" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                let of_pos = toks.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("of")))?;
                let pt = if by {
                    parse_coord_pair(&toks[2..of_pos], ctx)?
                } else {
                    parse_position(&toks[2..of_pos], ctx)?
                };
                let rest = &toks[of_pos + 1..];
                let mut r_idx = 0;
                let rx = parse_len(rest.get(r_idx)?, ctx)?;
                r_idx += 1;
                let ry = if let Some(v) = rest.get(r_idx) {
                    if let Some(l) = parse_len(v, ctx) {
                        r_idx += 1;
                        Some(l)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut cw = false;
                let mut large = false;
                let mut rotate_deg = 0.0f32;
                let mut j = r_idx;
                while j < rest.len() {
                    match rest[j].ident()?.to_ascii_lowercase().as_str() {
                        "cw" => {
                            cw = true;
                            j += 1;
                        }
                        "ccw" => {
                            cw = false;
                            j += 1;
                        }
                        "large" => {
                            large = true;
                            j += 1;
                        }
                        "small" => {
                            large = false;
                            j += 1;
                        }
                        "rotate" => {
                            let ang = rest.get(j + 1)?;
                            rotate_deg = parse_angle(ang)?;
                            j += 2;
                        }
                        _ => return None,
                    }
                }
                cmds.push(ShapeCmd::Arc { by, pt, rx, ry, cw, large, rotate_deg });
            }
            _ => return None,
        }
    }
    if cmds.is_empty() {
        return None;
    }
    Some(ShapePath { even_odd, start, cmds })
}

// ----- Geometry flattening (Beziers, arcs, multi-contour bridging) ------------------------------

fn push_quad(contour: &mut Vec<[f32; 2]>, p0: [f32; 2], c: [f32; 2], p1: [f32; 2]) {
    const N: usize = 24;
    for i in 1..=N {
        let t = i as f32 / N as f32;
        let mt = 1.0 - t;
        let x = mt * mt * p0[0] + 2.0 * mt * t * c[0] + t * t * p1[0];
        let y = mt * mt * p0[1] + 2.0 * mt * t * c[1] + t * t * p1[1];
        contour.push([x, y]);
    }
}

fn push_cubic(contour: &mut Vec<[f32; 2]>, p0: [f32; 2], c1: [f32; 2], c2: [f32; 2], p1: [f32; 2]) {
    const N: usize = 28;
    for i in 1..=N {
        let t = i as f32 / N as f32;
        let mt = 1.0 - t;
        let mt2 = mt * mt;
        let t2 = t * t;
        let x = mt2 * mt * p0[0] + 3.0 * mt2 * t * c1[0] + 3.0 * mt * t2 * c2[0] + t2 * t * p1[0];
        let y = mt2 * mt * p0[1] + 3.0 * mt2 * t * c1[1] + 3.0 * mt * t2 * c2[1] + t2 * t * p1[1];
        contour.push([x, y]);
    }
}

/// SVG 1.1 / CSS Shapes 2 elliptical arc endpoint-to-center parametrization (Appendix F.6).
#[allow(clippy::too_many_arguments)]
fn push_arc(
    contour: &mut Vec<[f32; 2]>,
    p0: [f32; 2],
    p1: [f32; 2],
    rx_in: f32,
    ry_in: f32,
    phi_deg: f32,
    large: bool,
    sweep: bool,
) {
    let (x1, y1) = (p0[0] as f64, p0[1] as f64);
    let (x2, y2) = (p1[0] as f64, p1[1] as f64);
    if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite()
        || !rx_in.is_finite() || !ry_in.is_finite() || !phi_deg.is_finite()
    {
        return;
    }
    if (x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6 {
        return;
    }
    let mut rx = (rx_in as f64).abs();
    let mut ry = (ry_in as f64).abs();
    if rx < 1e-6 || ry < 1e-6 {
        contour.push(p1);
        return;
    }
    let phi = (phi_deg as f64).to_radians();
    let (sin_p, cos_p) = phi.sin_cos();
    let dx = (x1 - x2) * 0.5;
    let dy = (y1 - y2) * 0.5;
    let x1p = cos_p * dx + sin_p * dy;
    let y1p = -sin_p * dx + cos_p * dy;

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let lam = x1p2 / rx2 + y1p2 / ry2;
    if lam > 1.0 {
        let s = lam.sqrt();
        rx *= s;
        ry *= s;
    }
    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = (rx2 * y1p2 + ry2 * x1p2).max(1e-12);
    let coef = (num / den).sqrt() * if large == sweep { -1.0 } else { 1.0 };
    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * -(ry * x1p / rx);
    let cx = cos_p * cxp - sin_p * cyp + (x1 + x2) * 0.5;
    let cy = sin_p * cxp + cos_p * cyp + (y1 + y2) * 0.5;

    let angle = |ux: f64, uy: f64, vx: f64, vy: f64| -> f64 {
        let dot = ux * vx + uy * vy;
        let len = ((ux * ux + uy * uy) * (vx * vx + vy * vy)).sqrt().max(1e-12);
        let a = (dot / len).clamp(-1.0, 1.0).acos();
        if ux * vy - uy * vx < 0.0 { -a } else { a }
    };
    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;
    let theta1 = angle(1.0, 0.0, ux, uy);
    let mut dtheta = angle(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= std::f64::consts::TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += std::f64::consts::TAU;
    }

    let steps = ((dtheta.abs() / (std::f64::consts::PI / 24.0)).ceil() as usize).clamp(16, 128);
    for i in 1..=steps {
        let t = theta1 + dtheta * (i as f64 / steps as f64);
        let (st, ct) = t.sin_cos();
        let ex = cx + cos_p * rx * ct - sin_p * ry * st;
        let ey = cy + sin_p * rx * ct + cos_p * ry * st;
        contour.push([ex as f32, ey as f32]);
    }
}

/// Join multiple closed contours into a single polygon vertex list using
/// cancelling zero-width bridges (identical coverage for both NonZero and EvenOdd).
pub fn join_contours(contours: Vec<Vec<[f32; 2]>>) -> Vec<[f32; 2]> {
    let valid: Vec<Vec<[f32; 2]>> = contours.into_iter().filter(|c| c.len() >= 3).collect();
    if valid.is_empty() {
        return Vec::new();
    }
    if valid.len() == 1 {
        return valid.into_iter().next().unwrap();
    }
    let anchor = valid[0][0];
    let mut out = Vec::new();
    for (i, c) in valid.into_iter().enumerate() {
        let start = c[0];
        if i > 0 {
            out.push(anchor);
        }
        out.extend(c);
        out.push(start);
    }
    out
}

impl ShapePath {
    /// Flatten this `shape()` into polygon vertices inside reference box `[x, y, w, h]`.
    pub fn flatten(&self, rect: [f32; 4]) -> Vec<[f32; 2]> {
        let [ox, oy, w, h] = rect;
        let diag = ((w * w + h * h) * 0.5).sqrt();
        let mut contours: Vec<Vec<[f32; 2]>> = Vec::new();
        let mut cur = [ox + self.start[0].resolve(w), oy + self.start[1].resolve(h)];
        let mut subpath_start = cur;
        let mut contour = vec![cur];
        // Last control point for `smooth` reflection: `(point, is_cubic)`.
        let mut prev_cp: Option<([f32; 2], bool)> = None;

        let resolve_cp = |cp: &([Length; 2], ShapeOrigin), start: [f32; 2], end: [f32; 2]| -> [f32; 2] {
            let dx = cp.0[0].resolve(w);
            let dy = cp.0[1].resolve(h);
            match cp.1 {
                ShapeOrigin::Origin => [ox + dx, oy + dy],
                ShapeOrigin::Start => [start[0] + dx, start[1] + dy],
                ShapeOrigin::End => [end[0] + dx, end[1] + dy],
            }
        };

        for cmd in &self.cmds {
            match cmd {
                ShapeCmd::Move { by, pt } => {
                    if contour.len() >= 3 {
                        contours.push(std::mem::take(&mut contour));
                    } else {
                        contour.clear();
                    }
                    cur = if *by {
                        [cur[0] + pt[0].resolve(w), cur[1] + pt[1].resolve(h)]
                    } else {
                        [ox + pt[0].resolve(w), oy + pt[1].resolve(h)]
                    };
                    subpath_start = cur;
                    contour.push(cur);
                    prev_cp = None;
                }
                ShapeCmd::Line { by, pt } => {
                    cur = if *by {
                        [cur[0] + pt[0].resolve(w), cur[1] + pt[1].resolve(h)]
                    } else {
                        [ox + pt[0].resolve(w), oy + pt[1].resolve(h)]
                    };
                    contour.push(cur);
                    prev_cp = None;
                }
                ShapeCmd::HLine { by, x } => {
                    cur[0] = if *by { cur[0] + x.resolve(w) } else { ox + x.resolve(w) };
                    contour.push(cur);
                    prev_cp = None;
                }
                ShapeCmd::VLine { by, y } => {
                    cur[1] = if *by { cur[1] + y.resolve(h) } else { oy + y.resolve(h) };
                    contour.push(cur);
                    prev_cp = None;
                }
                ShapeCmd::Curve { by, pt, c1, c2 } => {
                    let start = cur;
                    let end = if *by {
                        [cur[0] + pt[0].resolve(w), cur[1] + pt[1].resolve(h)]
                    } else {
                        [ox + pt[0].resolve(w), oy + pt[1].resolve(h)]
                    };
                    let p1 = resolve_cp(c1, start, end);
                    if let Some(c2) = c2 {
                        let p2 = resolve_cp(c2, start, end);
                        push_cubic(&mut contour, start, p1, p2, end);
                        prev_cp = Some((p2, true));
                    } else {
                        push_quad(&mut contour, start, p1, end);
                        prev_cp = Some((p1, false));
                    }
                    cur = end;
                }
                ShapeCmd::Smooth { by, pt, c2 } => {
                    let start = cur;
                    let end = if *by {
                        [cur[0] + pt[0].resolve(w), cur[1] + pt[1].resolve(h)]
                    } else {
                        [ox + pt[0].resolve(w), oy + pt[1].resolve(h)]
                    };
                    if let Some(c2) = c2 {
                        let p1 = match prev_cp {
                            Some((p, true)) => [2.0 * start[0] - p[0], 2.0 * start[1] - p[1]],
                            _ => start,
                        };
                        let p2 = resolve_cp(c2, start, end);
                        push_cubic(&mut contour, start, p1, p2, end);
                        prev_cp = Some((p2, true));
                    } else {
                        let p1 = match prev_cp {
                            Some((p, false)) => [2.0 * start[0] - p[0], 2.0 * start[1] - p[1]],
                            _ => start,
                        };
                        push_quad(&mut contour, start, p1, end);
                        prev_cp = Some((p1, false));
                    }
                    cur = end;
                }
                ShapeCmd::Arc { by, pt, rx, ry, cw, large, rotate_deg } => {
                    let start = cur;
                    let end = if *by {
                        [cur[0] + pt[0].resolve(w), cur[1] + pt[1].resolve(h)]
                    } else {
                        [ox + pt[0].resolve(w), oy + pt[1].resolve(h)]
                    };
                    let (r_x, r_y) = match ry {
                        Some(ry) => (rx.resolve(w), ry.resolve(h)),
                        None => {
                            let r = rx.resolve(diag);
                            (r, r)
                        }
                    };
                    push_arc(&mut contour, start, end, r_x, r_y, *rotate_deg, *large, *cw);
                    cur = end;
                    prev_cp = None;
                }
                ShapeCmd::Close => {
                    if contour.len() >= 3 {
                        contours.push(std::mem::take(&mut contour));
                    } else {
                        contour.clear();
                    }
                    cur = subpath_start;
                    contour.push(cur);
                    prev_cp = None;
                }
            }
        }
        if contour.len() >= 3 {
            contours.push(contour);
        }
        join_contours(contours)
    }
}

/// Flatten an SVG path `d` string into polygon vertices, applying `(ox, oy)`
/// translation and `(sx, sy)` scale (for `path(...)` and SVG `<clipPath>`).
pub fn flatten_svg_path(d: &str, ox: f32, oy: f32, sx: f32, sy: f32) -> Vec<[f32; 2]> {
    let bytes = d.as_bytes();
    let mut i = 0;
    let skip_ws_comma = |i: &mut usize| {
        while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t' | b'\n' | b'\r' | b',') {
            *i += 1;
        }
    };
    let read_num = |i: &mut usize| -> Option<f32> {
        skip_ws_comma(i);
        if *i >= bytes.len() {
            return None;
        }
        let start = *i;
        if matches!(bytes[*i], b'+' | b'-') {
            *i += 1;
        }
        let mut digits = false;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
            digits = true;
        }
        if *i < bytes.len() && bytes[*i] == b'.' {
            *i += 1;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                *i += 1;
                digits = true;
            }
        }
        if !digits {
            *i = start;
            return None;
        }
        if *i < bytes.len() && matches!(bytes[*i], b'e' | b'E') {
            let exp_start = *i;
            *i += 1;
            if *i < bytes.len() && matches!(bytes[*i], b'+' | b'-') {
                *i += 1;
            }
            let mut ed = false;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                *i += 1;
                ed = true;
            }
            if !ed {
                *i = exp_start;
            }
        }
        d[start..*i].parse::<f32>().ok()
    };
    let read_flag = |i: &mut usize| -> Option<bool> {
        skip_ws_comma(i);
        match bytes.get(*i) {
            Some(b'0') => {
                *i += 1;
                Some(false)
            }
            Some(b'1') => {
                *i += 1;
                Some(true)
            }
            _ => None,
        }
    };

    let mut contours: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut contour: Vec<[f32; 2]> = Vec::new();
    let mut cur = [ox, oy];
    let mut subpath_start = cur;
    let mut prev_cp: Option<([f32; 2], bool)> = None;
    let mut cmd = b'\0';

    loop {
        skip_ws_comma(&mut i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
        } else if cmd == b'\0' {
            break;
        }
        let rel = cmd.is_ascii_lowercase();
        let pt = |x: f32, y: f32, cur: [f32; 2]| -> [f32; 2] {
            if rel {
                [cur[0] + x * sx, cur[1] + y * sy]
            } else {
                [ox + x * sx, oy + y * sy]
            }
        };
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let (Some(x), Some(y)) = (read_num(&mut i), read_num(&mut i)) else { break };
                if contour.len() >= 3 {
                    contours.push(std::mem::take(&mut contour));
                } else {
                    contour.clear();
                }
                cur = pt(x, y, cur);
                subpath_start = cur;
                contour.push(cur);
                prev_cp = None;
                cmd = if rel { b'l' } else { b'L' };
            }
            b'L' => {
                let (Some(x), Some(y)) = (read_num(&mut i), read_num(&mut i)) else { break };
                cur = pt(x, y, cur);
                contour.push(cur);
                prev_cp = None;
            }
            b'H' => {
                let Some(x) = read_num(&mut i) else { break };
                cur[0] = if rel { cur[0] + x * sx } else { ox + x * sx };
                contour.push(cur);
                prev_cp = None;
            }
            b'V' => {
                let Some(y) = read_num(&mut i) else { break };
                cur[1] = if rel { cur[1] + y * sy } else { oy + y * sy };
                contour.push(cur);
                prev_cp = None;
            }
            b'C' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                ) else {
                    break;
                };
                let p1 = pt(x1, y1, cur);
                let p2 = pt(x2, y2, cur);
                let end = pt(x, y, cur);
                push_cubic(&mut contour, cur, p1, p2, end);
                cur = end;
                prev_cp = Some((p2, true));
            }
            b'S' => {
                let (Some(x2), Some(y2), Some(x), Some(y)) =
                    (read_num(&mut i), read_num(&mut i), read_num(&mut i), read_num(&mut i))
                else {
                    break;
                };
                let p1 = match prev_cp {
                    Some((p, true)) => [2.0 * cur[0] - p[0], 2.0 * cur[1] - p[1]],
                    _ => cur,
                };
                let p2 = pt(x2, y2, cur);
                let end = pt(x, y, cur);
                push_cubic(&mut contour, cur, p1, p2, end);
                cur = end;
                prev_cp = Some((p2, true));
            }
            b'Q' => {
                let (Some(x1), Some(y1), Some(x), Some(y)) =
                    (read_num(&mut i), read_num(&mut i), read_num(&mut i), read_num(&mut i))
                else {
                    break;
                };
                let p1 = pt(x1, y1, cur);
                let end = pt(x, y, cur);
                push_quad(&mut contour, cur, p1, end);
                cur = end;
                prev_cp = Some((p1, false));
            }
            b'T' => {
                let (Some(x), Some(y)) = (read_num(&mut i), read_num(&mut i)) else { break };
                let p1 = match prev_cp {
                    Some((p, false)) => [2.0 * cur[0] - p[0], 2.0 * cur[1] - p[1]],
                    _ => cur,
                };
                let end = pt(x, y, cur);
                push_quad(&mut contour, cur, p1, end);
                cur = end;
                prev_cp = Some((p1, false));
            }
            b'A' => {
                let (Some(rx), Some(ry), Some(rot), Some(large), Some(sweep), Some(x), Some(y)) = (
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_flag(&mut i),
                    read_flag(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                ) else {
                    break;
                };
                let end = pt(x, y, cur);
                push_arc(&mut contour, cur, end, rx * sx, ry * sy, rot, large, sweep);
                cur = end;
                prev_cp = None;
            }
            b'Z' => {
                if contour.len() >= 3 {
                    contours.push(std::mem::take(&mut contour));
                } else {
                    contour.clear();
                }
                cur = subpath_start;
                contour.push(cur);
                prev_cp = None;
                cmd = b'\0';
            }
            _ => break,
        }
    }
    if contour.len() >= 3 {
        contours.push(contour);
    }
    join_contours(contours)
}

/// Convert a CSS `path([<fill-rule>,] "<svg-path>")` function's argument list
/// into an equivalent `shape(...)` `ComponentValue` for `shape()` ↔ `path()`
/// interpolation (CSS Shapes 2 §2.3).
pub fn path_fn_to_shape_cv(values: &[CV]) -> Option<CV> {
    let items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
    let (even_odd, d) = match items.as_slice() {
        [CV::Token(Token::Str(s))] => (false, s.as_str()),
        [CV::Token(Token::Ident(rule)), CV::Token(Token::Comma), CV::Token(Token::Str(s))] => {
            if rule.eq_ignore_ascii_case("evenodd") {
                (true, s.as_str())
            } else if rule.eq_ignore_ascii_case("nonzero") {
                (false, s.as_str())
            } else {
                return None;
            }
        }
        _ => return None,
    };

    let bytes = d.as_bytes();
    let mut i = 0;
    let skip_ws_comma = |i: &mut usize| {
        while *i < bytes.len() && (bytes[*i].is_ascii_whitespace() || bytes[*i] == b',') {
            *i += 1;
        }
    };
    let read_num = |i: &mut usize| -> Option<f64> {
        skip_ws_comma(i);
        let start = *i;
        if *i < bytes.len() && (bytes[*i] == b'+' || bytes[*i] == b'-') {
            *i += 1;
        }
        let mut digits = false;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
            digits = true;
        }
        if *i < bytes.len() && bytes[*i] == b'.' {
            *i += 1;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                *i += 1;
                digits = true;
            }
        }
        if !digits {
            *i = start;
            return None;
        }
        if *i < bytes.len() && (bytes[*i] == b'e' || bytes[*i] == b'E') {
            let e = *i;
            *i += 1;
            if *i < bytes.len() && (bytes[*i] == b'+' || bytes[*i] == b'-') {
                *i += 1;
            }
            let mut ed = false;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                *i += 1;
                ed = true;
            }
            if !ed {
                *i = e;
            }
        }
        d[start..*i].parse::<f64>().ok()
    };
    let read_flag = |i: &mut usize| -> Option<bool> {
        skip_ws_comma(i);
        if *i < bytes.len() && (bytes[*i] == b'0' || bytes[*i] == b'1') {
            let v = bytes[*i] == b'1';
            *i += 1;
            Some(v)
        } else {
            None
        }
    };

    let mut out: Vec<CV> = Vec::new();
    let push_ws = |out: &mut Vec<CV>| {
        if !out.is_empty() && !matches!(out.last(), Some(CV::Token(Token::Whitespace))) {
            out.push(CV::Token(Token::Whitespace));
        }
    };
    let push_ident = |out: &mut Vec<CV>, s: &str| {
        push_ws(out);
        out.push(CV::Token(Token::Ident(s.into())));
    };
    let push_px = |out: &mut Vec<CV>, v: f64| {
        push_ws(out);
        out.push(CV::Token(Token::Dimension(v as f32, "px".into())));
    };
    let push_comma = |out: &mut Vec<CV>| {
        out.push(CV::Token(Token::Comma));
        out.push(CV::Token(Token::Whitespace));
    };

    if even_odd {
        push_ident(&mut out, "evenodd");
    }

    let mut started = false;
    let mut cmd = b'\0';
    loop {
        skip_ws_comma(&mut i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
        } else if cmd == b'\0' {
            return None;
        }
        let rel = cmd.is_ascii_lowercase();
        let dir = if rel { "by" } else { "to" };
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let (Some(x), Some(y)) = (read_num(&mut i), read_num(&mut i)) else { return None };
                if !started {
                    push_ident(&mut out, "from");
                    push_px(&mut out, x);
                    push_px(&mut out, y);
                    started = true;
                } else {
                    push_comma(&mut out);
                    push_ident(&mut out, "move");
                    push_ident(&mut out, dir);
                    push_px(&mut out, x);
                    push_px(&mut out, y);
                }
                cmd = if rel { b'l' } else { b'L' };
            }
            b'L' => {
                if !started { return None; }
                let (Some(x), Some(y)) = (read_num(&mut i), read_num(&mut i)) else { return None };
                push_comma(&mut out);
                push_ident(&mut out, "line");
                push_ident(&mut out, dir);
                push_px(&mut out, x);
                push_px(&mut out, y);
            }
            b'H' => {
                if !started { return None; }
                let Some(x) = read_num(&mut i) else { return None };
                push_comma(&mut out);
                push_ident(&mut out, "hline");
                push_ident(&mut out, dir);
                push_px(&mut out, x);
            }
            b'V' => {
                if !started { return None; }
                let Some(y) = read_num(&mut i) else { return None };
                push_comma(&mut out);
                push_ident(&mut out, "vline");
                push_ident(&mut out, dir);
                push_px(&mut out, y);
            }
            b'C' => {
                if !started { return None; }
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_num(&mut i), read_num(&mut i),
                    read_num(&mut i), read_num(&mut i),
                    read_num(&mut i), read_num(&mut i),
                ) else { return None };
                push_comma(&mut out);
                push_ident(&mut out, "curve");
                push_ident(&mut out, dir);
                push_px(&mut out, x);
                push_px(&mut out, y);
                push_ident(&mut out, "with");
                push_px(&mut out, x1);
                push_px(&mut out, y1);
                push_ws(&mut out);
                out.push(CV::Token(Token::Delim('/')));
                push_px(&mut out, x2);
                push_px(&mut out, y2);
            }
            b'S' => {
                if !started { return None; }
                let (Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_num(&mut i), read_num(&mut i),
                    read_num(&mut i), read_num(&mut i),
                ) else { return None };
                push_comma(&mut out);
                push_ident(&mut out, "smooth");
                push_ident(&mut out, dir);
                push_px(&mut out, x);
                push_px(&mut out, y);
                push_ident(&mut out, "with");
                push_px(&mut out, x2);
                push_px(&mut out, y2);
            }
            b'Q' => {
                if !started { return None; }
                let (Some(x1), Some(y1), Some(x), Some(y)) = (
                    read_num(&mut i), read_num(&mut i),
                    read_num(&mut i), read_num(&mut i),
                ) else { return None };
                push_comma(&mut out);
                push_ident(&mut out, "curve");
                push_ident(&mut out, dir);
                push_px(&mut out, x);
                push_px(&mut out, y);
                push_ident(&mut out, "with");
                push_px(&mut out, x1);
                push_px(&mut out, y1);
            }
            b'T' => {
                if !started { return None; }
                let (Some(x), Some(y)) = (read_num(&mut i), read_num(&mut i)) else { return None };
                push_comma(&mut out);
                push_ident(&mut out, "smooth");
                push_ident(&mut out, dir);
                push_px(&mut out, x);
                push_px(&mut out, y);
            }
            b'A' => {
                if !started { return None; }
                let (Some(rx), Some(ry), Some(rot), Some(large), Some(sweep), Some(x), Some(y)) = (
                    read_num(&mut i), read_num(&mut i), read_num(&mut i),
                    read_flag(&mut i), read_flag(&mut i),
                    read_num(&mut i), read_num(&mut i),
                ) else { return None };
                push_comma(&mut out);
                push_ident(&mut out, "arc");
                push_ident(&mut out, dir);
                push_px(&mut out, x);
                push_px(&mut out, y);
                push_ident(&mut out, "of");
                push_px(&mut out, rx);
                push_px(&mut out, ry);
                push_ident(&mut out, if sweep { "cw" } else { "ccw" });
                push_ident(&mut out, if large { "large" } else { "small" });
                if rot != 0.0 {
                    push_ident(&mut out, "rotate");
                    push_ws(&mut out);
                    out.push(CV::Token(Token::Dimension(rot as f32, "deg".into())));
                }
            }
            b'Z' => {
                if !started { return None; }
                push_comma(&mut out);
                push_ident(&mut out, "close");
                cmd = b'\0';
            }
            _ => return None,
        }
    }
    if !started {
        return None;
    }
    Some(CV::Function { name: "shape".into(), values: out })
}

/// Strip an explicit leading `nonzero` fill-rule from `shape(nonzero from ...)`
/// so it matches `shape(from ...)` during interpolation.
pub fn normalize_shape_fill_rule(values: &[CV]) -> Vec<CV> {
    let mut i = 0;
    while i < values.len() && values[i].is_whitespace() {
        i += 1;
    }
    if let Some(CV::Token(Token::Ident(s))) = values.get(i) {
        if s.eq_ignore_ascii_case("nonzero") {
            let mut rest = i + 1;
            while rest < values.len() && values[rest].is_whitespace() {
                rest += 1;
            }
            return values[rest..].to_vec();
        }
    }
    values.to_vec()
}

#[derive(Debug, Clone)]
struct SvgPathSeg {
    cmd: u8,
    args: Vec<f64>,
}

fn parse_svg_path_segs(d: &str) -> Option<Vec<SvgPathSeg>> {
    let bytes = d.as_bytes();
    let mut i = 0;
    let skip_ws_comma = |i: &mut usize| {
        while *i < bytes.len() && (bytes[*i].is_ascii_whitespace() || bytes[*i] == b',') {
            *i += 1;
        }
    };
    let read_num = |i: &mut usize| -> Option<f64> {
        skip_ws_comma(i);
        let start = *i;
        if *i < bytes.len() && (bytes[*i] == b'+' || bytes[*i] == b'-') {
            *i += 1;
        }
        let mut digits = false;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
            digits = true;
        }
        if *i < bytes.len() && bytes[*i] == b'.' {
            *i += 1;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                *i += 1;
                digits = true;
            }
        }
        if !digits {
            *i = start;
            return None;
        }
        if *i < bytes.len() && (bytes[*i] == b'e' || bytes[*i] == b'E') {
            let e = *i;
            *i += 1;
            if *i < bytes.len() && (bytes[*i] == b'+' || bytes[*i] == b'-') {
                *i += 1;
            }
            let mut ed = false;
            while *i < bytes.len() && bytes[*i].is_ascii_digit() {
                *i += 1;
                ed = true;
            }
            if !ed {
                *i = e;
            }
        }
        d[start..*i].parse::<f64>().ok()
    };
    let read_flag = |i: &mut usize| -> Option<f64> {
        skip_ws_comma(i);
        if *i < bytes.len() && (bytes[*i] == b'0' || bytes[*i] == b'1') {
            let v = if bytes[*i] == b'1' { 1.0 } else { 0.0 };
            *i += 1;
            Some(v)
        } else {
            None
        }
    };

    let mut segs = Vec::new();
    let mut cmd = b'\0';
    loop {
        skip_ws_comma(&mut i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
        } else if cmd == b'\0' {
            return None;
        }
        match cmd.to_ascii_uppercase() {
            b'Z' => {
                segs.push(SvgPathSeg { cmd: b'Z', args: Vec::new() });
                cmd = b'\0';
            }
            b'H' | b'V' => {
                let a = read_num(&mut i)?;
                segs.push(SvgPathSeg { cmd, args: vec![a] });
            }
            b'M' => {
                let (x, y) = (read_num(&mut i)?, read_num(&mut i)?);
                segs.push(SvgPathSeg { cmd, args: vec![x, y] });
                cmd = if cmd.is_ascii_lowercase() { b'l' } else { b'L' };
            }
            b'L' | b'T' => {
                let (x, y) = (read_num(&mut i)?, read_num(&mut i)?);
                segs.push(SvgPathSeg { cmd, args: vec![x, y] });
            }
            b'S' | b'Q' => {
                let (a, b, c, d_) = (read_num(&mut i)?, read_num(&mut i)?, read_num(&mut i)?, read_num(&mut i)?);
                segs.push(SvgPathSeg { cmd, args: vec![a, b, c, d_] });
            }
            b'C' => {
                let (a, b, c, d_, e, f) = (
                    read_num(&mut i)?, read_num(&mut i)?, read_num(&mut i)?,
                    read_num(&mut i)?, read_num(&mut i)?, read_num(&mut i)?,
                );
                segs.push(SvgPathSeg { cmd, args: vec![a, b, c, d_, e, f] });
            }
            b'A' => {
                let (rx, ry, rot, large, sweep, x, y) = (
                    read_num(&mut i)?, read_num(&mut i)?, read_num(&mut i)?,
                    read_flag(&mut i)?, read_flag(&mut i)?,
                    read_num(&mut i)?, read_num(&mut i)?,
                );
                segs.push(SvgPathSeg { cmd, args: vec![rx, ry, rot, large, sweep, x, y] });
            }
            _ => return None,
        }
    }
    if segs.is_empty() { None } else { Some(segs) }
}

fn format_svg_num(v: f64) -> String {
    let r = (v * 1e4).round() / 1e4;
    let r = if r == 0.0 { 0.0 } else { r };
    if r == r.trunc() {
        format!("{}", r as i64)
    } else {
        format!("{r}")
    }
}

fn format_svg_segs(segs: &[SvgPathSeg]) -> String {
    let mut out = String::new();
    for (idx, seg) in segs.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push(seg.cmd as char);
        for &a in &seg.args {
            out.push(' ');
            out.push_str(&format_svg_num(a));
        }
    }
    out
}

fn extract_path_fn(values: &[CV]) -> Option<(bool, &str)> {
    let items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
    match items.as_slice() {
        [CV::Token(Token::Str(s))] => Some((false, s.as_str())),
        [CV::Token(Token::Ident(r)), CV::Token(Token::Comma), CV::Token(Token::Str(s))] => {
            if r.eq_ignore_ascii_case("evenodd") {
                Some((true, s.as_str()))
            } else if r.eq_ignore_ascii_case("nonzero") {
                Some((false, s.as_str()))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn make_path_cv(even_odd: bool, d: String) -> CV {
    let mut vals = Vec::new();
    if even_odd {
        vals.push(CV::Token(Token::Ident("evenodd".into())));
        vals.push(CV::Token(Token::Comma));
        vals.push(CV::Token(Token::Whitespace));
    }
    vals.push(CV::Token(Token::Str(d)));
    CV::Function { name: "path".into(), values: vals }
}

fn svg_segs_to_abs(segs: &[SvgPathSeg]) -> Vec<SvgPathSeg> {
    let mut out = Vec::with_capacity(segs.len());
    let mut cx = 0.0f64;
    let mut cy = 0.0f64;
    let mut sx = 0.0f64;
    let mut sy = 0.0f64;
    for seg in segs {
        let rel = seg.cmd.is_ascii_lowercase();
        let up = seg.cmd.to_ascii_uppercase();
        let a = &seg.args;
        match up {
            b'M' => {
                let x = if rel { cx + a[0] } else { a[0] };
                let y = if rel { cy + a[1] } else { a[1] };
                cx = x;
                cy = y;
                sx = x;
                sy = y;
                out.push(SvgPathSeg { cmd: b'M', args: vec![x, y] });
            }
            b'L' => {
                let x = if rel { cx + a[0] } else { a[0] };
                let y = if rel { cy + a[1] } else { a[1] };
                cx = x;
                cy = y;
                out.push(SvgPathSeg { cmd: b'L', args: vec![x, y] });
            }
            b'H' => {
                let x = if rel { cx + a[0] } else { a[0] };
                cx = x;
                out.push(SvgPathSeg { cmd: b'H', args: vec![x] });
            }
            b'V' => {
                let y = if rel { cy + a[0] } else { a[0] };
                cy = y;
                out.push(SvgPathSeg { cmd: b'V', args: vec![y] });
            }
            b'C' => {
                let (x1, y1, x2, y2, x, y) = if rel {
                    (cx + a[0], cy + a[1], cx + a[2], cy + a[3], cx + a[4], cy + a[5])
                } else {
                    (a[0], a[1], a[2], a[3], a[4], a[5])
                };
                cx = x;
                cy = y;
                out.push(SvgPathSeg { cmd: b'C', args: vec![x1, y1, x2, y2, x, y] });
            }
            b'S' => {
                let (x2, y2, x, y) = if rel {
                    (cx + a[0], cy + a[1], cx + a[2], cy + a[3])
                } else {
                    (a[0], a[1], a[2], a[3])
                };
                cx = x;
                cy = y;
                out.push(SvgPathSeg { cmd: b'S', args: vec![x2, y2, x, y] });
            }
            b'Q' => {
                let (x1, y1, x, y) = if rel {
                    (cx + a[0], cy + a[1], cx + a[2], cy + a[3])
                } else {
                    (a[0], a[1], a[2], a[3])
                };
                cx = x;
                cy = y;
                out.push(SvgPathSeg { cmd: b'Q', args: vec![x1, y1, x, y] });
            }
            b'T' => {
                let (x, y) = if rel { (cx + a[0], cy + a[1]) } else { (a[0], a[1]) };
                cx = x;
                cy = y;
                out.push(SvgPathSeg { cmd: b'T', args: vec![x, y] });
            }
            b'A' => {
                let (x, y) = if rel { (cx + a[5], cy + a[6]) } else { (a[5], a[6]) };
                cx = x;
                cy = y;
                out.push(SvgPathSeg { cmd: b'A', args: vec![a[0], a[1], a[2], a[3], a[4], x, y] });
            }
            b'Z' => {
                cx = sx;
                cy = sy;
                out.push(SvgPathSeg { cmd: b'Z', args: Vec::new() });
            }
            _ => out.push(seg.clone()),
        }
    }
    out
}

/// Normalize an SVG path string so all commands are absolute (CSS Shapes 1 `shape-outside: path()`).
pub fn normalize_svg_path_to_abs(d: &str) -> Option<String> {
    let segs = parse_svg_path_segs(d)?;
    let abs = svg_segs_to_abs(&segs);
    Some(format_svg_segs(&abs))
}

fn interpolate_svg_path_fn_inner(a_vals: &[CV], b_vals: &[CV], t: f64, to_abs: bool) -> Option<CV> {
    let (eo_a, da) = extract_path_fn(a_vals)?;
    let (eo_b, db) = extract_path_fn(b_vals)?;
    if eo_a != eo_b {
        return None;
    }
    let mut sa = parse_svg_path_segs(da)?;
    let mut sb = parse_svg_path_segs(db)?;
    if to_abs {
        sa = svg_segs_to_abs(&sa);
        sb = svg_segs_to_abs(&sb);
    }
    if sa.len() != sb.len() {
        return None;
    }
    let mut out = Vec::with_capacity(sa.len());
    for (x, y) in sa.iter().zip(&sb) {
        if x.cmd != y.cmd || x.args.len() != y.args.len() {
            return None;
        }
        let is_arc = x.cmd.eq_ignore_ascii_case(&b'A');
        let args: Vec<f64> = x.args.iter().zip(&y.args).enumerate().map(|(k, (&av, &bv))| {
            let v = av + (bv - av) * t;
            if is_arc && (k == 3 || k == 4) {
                if v >= 0.5 { 1.0 } else { 0.0 }
            } else {
                v
            }
        }).collect();
        out.push(SvgPathSeg { cmd: x.cmd, args });
    }
    Some(make_path_cv(eo_a, format_svg_segs(&out)))
}

/// Interpolate two CSS `path(...)` functions when their SVG command lists match.
pub fn interpolate_svg_path_fn(a_vals: &[CV], b_vals: &[CV], t: f64) -> Option<CV> {
    interpolate_svg_path_fn_inner(a_vals, b_vals, t, false)
}

/// Interpolate two CSS `path(...)` functions after normalizing relative commands to absolute.
pub fn interpolate_svg_path_fn_abs(a_vals: &[CV], b_vals: &[CV], t: f64) -> Option<CV> {
    interpolate_svg_path_fn_inner(a_vals, b_vals, t, true)
}

/// Add two CSS `path(...)` functions for `animation-composition: add | accumulate`.
pub fn compose_svg_path_fn(base_vals: &[CV], val_vals: &[CV]) -> Option<CV> {
    let (eo_a, da) = extract_path_fn(base_vals)?;
    let (eo_b, db) = extract_path_fn(val_vals)?;
    if eo_a != eo_b {
        return None;
    }
    let sa = parse_svg_path_segs(da)?;
    let sb = parse_svg_path_segs(db)?;
    if sa.len() != sb.len() {
        return None;
    }
    let mut out = Vec::with_capacity(sa.len());
    for (x, y) in sa.iter().zip(&sb) {
        if x.cmd != y.cmd || x.args.len() != y.args.len() {
            return None;
        }
        let is_arc = x.cmd.eq_ignore_ascii_case(&b'A');
        let args: Vec<f64> = x.args.iter().zip(&y.args).enumerate().map(|(k, (&av, &bv))| {
            if is_arc && (k == 3 || k == 4) {
                if (av + bv) >= 0.5 { 1.0 } else { 0.0 }
            } else {
                av + bv
            }
        }).collect();
        out.push(SvgPathSeg { cmd: x.cmd, args });
    }
    Some(make_path_cv(eo_a, format_svg_segs(&out)))
}

// ----- Structured `shape()` interpolation (CSS Shapes 2 §2.3) -----------------------------------

#[derive(Clone, Debug)]
enum ShapeCmdCV {
    Move { by: bool, pt: [CV; 2] },
    Line { by: bool, pt: [CV; 2] },
    HLine { by: bool, x: CV },
    VLine { by: bool, y: CV },
    Curve { by: bool, pt: [CV; 2], c1: ([CV; 2], ShapeOrigin), c2: Option<([CV; 2], ShapeOrigin)> },
    Smooth { by: bool, pt: [CV; 2], c2: Option<([CV; 2], ShapeOrigin)> },
    Arc { by: bool, pt: [CV; 2], rx: CV, ry: Option<CV>, cw: bool, large: bool, rotate: CV },
    Close,
}

#[derive(Clone, Debug)]
struct ShapePathCV {
    even_odd: bool,
    start: [CV; 2],
    cmds: Vec<ShapeCmdCV>,
}

fn sub_from_100pct_cv(v: &CV) -> CV {
    match v {
        CV::Token(Token::Percentage(p)) => CV::Token(Token::Percentage(100.0 - *p)),
        CV::Token(Token::Number(n, _)) if *n == 0.0 => CV::Token(Token::Percentage(100.0)),
        _ => CV::Function {
            name: "calc".into(),
            values: vec![
                CV::Token(Token::Percentage(100.0)),
                CV::Token(Token::Whitespace),
                CV::Token(Token::Delim('-')),
                CV::Token(Token::Whitespace),
                v.clone(),
            ],
        },
    }
}

fn pos_coord_cv_x(v: &CV) -> Option<CV> {
    if let Some(w) = v.ident() {
        return match w.to_ascii_lowercase().as_str() {
            "left" | "x-start" => Some(CV::Token(Token::Percentage(0.0))),
            "center" => Some(CV::Token(Token::Percentage(50.0))),
            "right" | "x-end" => Some(CV::Token(Token::Percentage(100.0))),
            _ => None,
        };
    }
    Some(v.clone())
}

fn pos_coord_cv_y(v: &CV) -> Option<CV> {
    if let Some(w) = v.ident() {
        return match w.to_ascii_lowercase().as_str() {
            "top" | "y-start" => Some(CV::Token(Token::Percentage(0.0))),
            "center" => Some(CV::Token(Token::Percentage(50.0))),
            "bottom" | "y-end" => Some(CV::Token(Token::Percentage(100.0))),
            _ => None,
        };
    }
    Some(v.clone())
}

fn edge_offset_cv(edge: &str, off: &CV) -> CV {
    match edge.to_ascii_lowercase().as_str() {
        "right" | "bottom" | "x-end" | "y-end" => sub_from_100pct_cv(off),
        _ => off.clone(),
    }
}

fn parse_pos_cv(toks: &[&CV]) -> Option<[CV; 2]> {
    match toks {
        [a] => {
            if let Some(w) = a.ident() {
                if is_vert_kw(w) {
                    return Some([CV::Token(Token::Percentage(50.0)), pos_coord_cv_y(a)?]);
                }
                return Some([pos_coord_cv_x(a)?, CV::Token(Token::Percentage(50.0))]);
            }
            Some([(**a).clone(), CV::Token(Token::Percentage(50.0))])
        }
        [a, b] => {
            let a_vert = a.ident().is_some_and(is_vert_kw);
            let b_horiz = b.ident().is_some_and(is_horiz_kw);
            if a_vert || b_horiz {
                Some([pos_coord_cv_x(b)?, pos_coord_cv_y(a)?])
            } else {
                Some([pos_coord_cv_x(a)?, pos_coord_cv_y(b)?])
            }
        }
        [a, b, c] => {
            if let Some(aw) = a.ident() {
                if b.ident().is_none() {
                    if is_horiz_kw(aw) {
                        return Some([edge_offset_cv(aw, b), pos_coord_cv_y(c)?]);
                    }
                    if is_vert_kw(aw) {
                        return Some([pos_coord_cv_x(c)?, edge_offset_cv(aw, b)]);
                    }
                }
                if let Some(bw) = b.ident() {
                    if is_horiz_kw(bw) {
                        return Some([edge_offset_cv(bw, c), pos_coord_cv_y(a)?]);
                    }
                    if is_vert_kw(bw) {
                        return Some([pos_coord_cv_x(a)?, edge_offset_cv(bw, c)]);
                    }
                }
            }
            None
        }
        [a, b, c, d] => {
            let (Some(aw), Some(cw)) = (a.ident(), c.ident()) else { return None };
            if is_horiz_kw(aw) && is_vert_kw(cw) {
                Some([edge_offset_cv(aw, b), edge_offset_cv(cw, d)])
            } else if is_vert_kw(aw) && is_horiz_kw(cw) {
                Some([edge_offset_cv(cw, d), edge_offset_cv(aw, b)])
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_cp_cv(toks: &[&CV], by: bool) -> Option<([CV; 2], ShapeOrigin)> {
    let default_origin = if by { ShapeOrigin::Start } else { ShapeOrigin::Origin };
    if toks.len() >= 3 && toks[toks.len() - 2].ident().is_some_and(|w| w.eq_ignore_ascii_case("from")) {
        let origin = match toks.last()?.ident()?.to_ascii_lowercase().as_str() {
            "start" => ShapeOrigin::Start,
            "end" => ShapeOrigin::End,
            "origin" => ShapeOrigin::Origin,
            _ => return None,
        };
        let rest = &toks[..toks.len() - 2];
        if rest.len() != 2 {
            return None;
        }
        return Some(([(*rest[0]).clone(), (*rest[1]).clone()], origin));
    }
    if by {
        if toks.len() != 2 {
            return None;
        }
        Some(([(*toks[0]).clone(), (*toks[1]).clone()], default_origin))
    } else {
        Some((parse_pos_cv(toks)?, default_origin))
    }
}

fn parse_shape_path_cv(values: &[CV]) -> Option<ShapePathCV> {
    let mut segs = values.split(|v| *v == CV::Token(Token::Comma));
    let first = non_ws(segs.next()?);
    let mut even_odd = false;
    let mut idx = 0;
    if let Some(w) = first.first().and_then(|v| v.ident()) {
        if w.eq_ignore_ascii_case("evenodd") {
            even_odd = true;
            idx = 1;
        } else if w.eq_ignore_ascii_case("nonzero") {
            idx = 1;
        }
    }
    if !first.get(idx).and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("from")) {
        return None;
    }
    let start = parse_pos_cv(&first[idx + 1..])?;
    let mut cmds = Vec::new();
    for seg_raw in segs {
        let toks = non_ws(seg_raw);
        if toks.is_empty() {
            return None;
        }
        let kw = toks[0].ident()?.to_ascii_lowercase();
        match kw.as_str() {
            "close" => {
                if toks.len() != 1 {
                    return None;
                }
                cmds.push(ShapeCmdCV::Close);
            }
            "move" | "line" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                let pt = if by {
                    if toks.len() != 4 { return None; }
                    [(*toks[2]).clone(), (*toks[3]).clone()]
                } else {
                    parse_pos_cv(&toks[2..])?
                };
                if kw == "move" {
                    cmds.push(ShapeCmdCV::Move { by, pt });
                } else {
                    cmds.push(ShapeCmdCV::Line { by, pt });
                }
            }
            "hline" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                if toks.len() != 3 { return None; }
                let x = if by { (*toks[2]).clone() } else { pos_coord_cv_x(toks[2])? };
                cmds.push(ShapeCmdCV::HLine { by, x });
            }
            "vline" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                if toks.len() != 3 { return None; }
                let y = if by { (*toks[2]).clone() } else { pos_coord_cv_y(toks[2])? };
                cmds.push(ShapeCmdCV::VLine { by, y });
            }
            "curve" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                let with_pos = toks.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("with")))?;
                let pt = if by {
                    if with_pos != 4 { return None; }
                    [(*toks[2]).clone(), (*toks[3]).clone()]
                } else {
                    parse_pos_cv(&toks[2..with_pos])?
                };
                let cp_toks = &toks[with_pos + 1..];
                let (c1, c2) = if let Some(slash) = cp_toks.iter().position(|v| **v == CV::Token(Token::Delim('/'))) {
                    (parse_cp_cv(&cp_toks[..slash], by)?, Some(parse_cp_cv(&cp_toks[slash + 1..], by)?))
                } else {
                    (parse_cp_cv(cp_toks, by)?, None)
                };
                cmds.push(ShapeCmdCV::Curve { by, pt, c1, c2 });
            }
            "smooth" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                let with_pos = toks.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("with")));
                let pt_end = with_pos.unwrap_or(toks.len());
                let pt = if by {
                    if pt_end != 4 { return None; }
                    [(*toks[2]).clone(), (*toks[3]).clone()]
                } else {
                    parse_pos_cv(&toks[2..pt_end])?
                };
                let c2 = match with_pos {
                    Some(wp) => Some(parse_cp_cv(&toks[wp + 1..], by)?),
                    None => None,
                };
                cmds.push(ShapeCmdCV::Smooth { by, pt, c2 });
            }
            "arc" => {
                let by = match toks.get(1)?.ident()?.to_ascii_lowercase().as_str() {
                    "to" => false,
                    "by" => true,
                    _ => return None,
                };
                let of_pos = toks.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("of")))?;
                let pt = if by {
                    if of_pos != 4 { return None; }
                    [(*toks[2]).clone(), (*toks[3]).clone()]
                } else {
                    parse_pos_cv(&toks[2..of_pos])?
                };
                let rest = &toks[of_pos + 1..];
                let rx = (**rest.first()?).clone();
                let mut j = 1;
                let ry = if let Some(v) = rest.get(j) {
                    if v.ident().is_none() {
                        j += 1;
                        Some((**v).clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut cw = false;
                let mut large = false;
                let mut rotate = CV::Token(Token::Dimension(0.0, "deg".into()));
                while j < rest.len() {
                    match rest[j].ident()?.to_ascii_lowercase().as_str() {
                        "cw" => { cw = true; j += 1; }
                        "ccw" => { cw = false; j += 1; }
                        "large" => { large = true; j += 1; }
                        "small" => { large = false; j += 1; }
                        "rotate" => {
                            rotate = (**rest.get(j + 1)?).clone();
                            j += 2;
                        }
                        _ => return None,
                    }
                }
                cmds.push(ShapeCmdCV::Arc { by, pt, rx, ry, cw, large, rotate });
            }
            _ => return None,
        }
    }
    if cmds.is_empty() { None } else { Some(ShapePathCV { even_odd, start, cmds }) }
}

fn emit_shape_path_cv(sp: &ShapePathCV) -> CV {
    let mut out: Vec<CV> = Vec::new();
    let push_ws = |out: &mut Vec<CV>| {
        if !out.is_empty() && !matches!(out.last(), Some(CV::Token(Token::Whitespace))) {
            out.push(CV::Token(Token::Whitespace));
        }
    };
    let push_ident = |out: &mut Vec<CV>, s: &str| {
        push_ws(out);
        out.push(CV::Token(Token::Ident(s.into())));
    };
    let push_cv = |out: &mut Vec<CV>, v: &CV| {
        push_ws(out);
        out.push(v.clone());
    };
    let push_comma = |out: &mut Vec<CV>| {
        out.push(CV::Token(Token::Comma));
        out.push(CV::Token(Token::Whitespace));
    };
    let push_cp = |out: &mut Vec<CV>, cp: &([CV; 2], ShapeOrigin), by: bool| {
        push_cv(out, &cp.0[0]);
        push_cv(out, &cp.0[1]);
        let default_origin = if by { ShapeOrigin::Start } else { ShapeOrigin::Origin };
        if cp.1 != default_origin {
            push_ident(out, "from");
            push_ident(out, match cp.1 {
                ShapeOrigin::Start => "start",
                ShapeOrigin::End => "end",
                ShapeOrigin::Origin => "origin",
            });
        }
    };
    if sp.even_odd {
        push_ident(&mut out, "evenodd");
    }
    push_ident(&mut out, "from");
    push_cv(&mut out, &sp.start[0]);
    push_cv(&mut out, &sp.start[1]);
    for cmd in &sp.cmds {
        push_comma(&mut out);
        match cmd {
            ShapeCmdCV::Close => push_ident(&mut out, "close"),
            ShapeCmdCV::Move { by, pt } => {
                push_ident(&mut out, "move");
                push_ident(&mut out, if *by { "by" } else { "to" });
                push_cv(&mut out, &pt[0]);
                push_cv(&mut out, &pt[1]);
            }
            ShapeCmdCV::Line { by, pt } => {
                push_ident(&mut out, "line");
                push_ident(&mut out, if *by { "by" } else { "to" });
                push_cv(&mut out, &pt[0]);
                push_cv(&mut out, &pt[1]);
            }
            ShapeCmdCV::HLine { by, x } => {
                push_ident(&mut out, "hline");
                push_ident(&mut out, if *by { "by" } else { "to" });
                push_cv(&mut out, x);
            }
            ShapeCmdCV::VLine { by, y } => {
                push_ident(&mut out, "vline");
                push_ident(&mut out, if *by { "by" } else { "to" });
                push_cv(&mut out, y);
            }
            ShapeCmdCV::Curve { by, pt, c1, c2 } => {
                push_ident(&mut out, "curve");
                push_ident(&mut out, if *by { "by" } else { "to" });
                push_cv(&mut out, &pt[0]);
                push_cv(&mut out, &pt[1]);
                push_ident(&mut out, "with");
                push_cp(&mut out, c1, *by);
                if let Some(c2) = c2 {
                    push_ws(&mut out);
                    out.push(CV::Token(Token::Delim('/')));
                    push_cp(&mut out, c2, *by);
                }
            }
            ShapeCmdCV::Smooth { by, pt, c2 } => {
                push_ident(&mut out, "smooth");
                push_ident(&mut out, if *by { "by" } else { "to" });
                push_cv(&mut out, &pt[0]);
                push_cv(&mut out, &pt[1]);
                if let Some(c2) = c2 {
                    push_ident(&mut out, "with");
                    push_cp(&mut out, c2, *by);
                }
            }
            ShapeCmdCV::Arc { by, pt, rx, ry, cw, large, rotate } => {
                push_ident(&mut out, "arc");
                push_ident(&mut out, if *by { "by" } else { "to" });
                push_cv(&mut out, &pt[0]);
                push_cv(&mut out, &pt[1]);
                push_ident(&mut out, "of");
                push_cv(&mut out, rx);
                if let Some(ry) = ry {
                    push_cv(&mut out, ry);
                }
                if *cw {
                    push_ident(&mut out, "cw");
                }
                if *large {
                    push_ident(&mut out, "large");
                }
                let is_zero_rot = matches!(rotate, CV::Token(Token::Dimension(n, _)) if n.abs() < 1e-6);
                if !is_zero_rot {
                    push_ident(&mut out, "rotate");
                    push_cv(&mut out, rotate);
                }
            }
        }
    }
    CV::Function { name: "shape".into(), values: out }
}

/// Interpolate two CSS `shape(...)` functions command-by-command (CSS Shapes 2 §2.3).
pub fn interpolate_shape_fn(a_vals: &[CV], b_vals: &[CV], t: f64) -> Option<CV> {
    let a = parse_shape_path_cv(a_vals)?;
    let b = parse_shape_path_cv(b_vals)?;
    if a.even_odd != b.even_odd || a.cmds.len() != b.cmds.len() {
        return None;
    }
    let mix = |x: &CV, y: &CV| crate::animation::mix_item(x, y, t, false);
    let mix_pt = |x: &[CV; 2], y: &[CV; 2]| -> Option<[CV; 2]> { Some([mix(&x[0], &y[0])?, mix(&x[1], &y[1])?]) };
    let mix_cp = |x: &([CV; 2], ShapeOrigin), y: &([CV; 2], ShapeOrigin)| -> Option<([CV; 2], ShapeOrigin)> {
        if x.1 != y.1 {
            return None;
        }
        Some((mix_pt(&x.0, &y.0)?, x.1))
    };
    let start = mix_pt(&a.start, &b.start)?;
    let mut cmds = Vec::with_capacity(a.cmds.len());
    for (ca, cb) in a.cmds.iter().zip(&b.cmds) {
        let c = match (ca, cb) {
            (ShapeCmdCV::Close, ShapeCmdCV::Close) => ShapeCmdCV::Close,
            (ShapeCmdCV::Move { by: ba, pt: pa }, ShapeCmdCV::Move { by: bb, pt: pb }) if ba == bb => {
                ShapeCmdCV::Move { by: *ba, pt: mix_pt(pa, pb)? }
            }
            (ShapeCmdCV::Line { by: ba, pt: pa }, ShapeCmdCV::Line { by: bb, pt: pb }) if ba == bb => {
                ShapeCmdCV::Line { by: *ba, pt: mix_pt(pa, pb)? }
            }
            (ShapeCmdCV::HLine { by: ba, x: xa }, ShapeCmdCV::HLine { by: bb, x: xb }) if ba == bb => {
                ShapeCmdCV::HLine { by: *ba, x: mix(xa, xb)? }
            }
            (ShapeCmdCV::VLine { by: ba, y: ya }, ShapeCmdCV::VLine { by: bb, y: yb }) if ba == bb => {
                ShapeCmdCV::VLine { by: *ba, y: mix(ya, yb)? }
            }
            (
                ShapeCmdCV::Curve { by: ba, pt: pa, c1: c1a, c2: c2a },
                ShapeCmdCV::Curve { by: bb, pt: pb, c1: c1b, c2: c2b },
            ) if ba == bb => {
                let c2 = match (c2a, c2b) {
                    (Some(x), Some(y)) => Some(mix_cp(x, y)?),
                    (None, None) => None,
                    _ => return None,
                };
                ShapeCmdCV::Curve { by: *ba, pt: mix_pt(pa, pb)?, c1: mix_cp(c1a, c1b)?, c2 }
            }
            (
                ShapeCmdCV::Smooth { by: ba, pt: pa, c2: c2a },
                ShapeCmdCV::Smooth { by: bb, pt: pb, c2: c2b },
            ) if ba == bb => {
                let c2 = match (c2a, c2b) {
                    (Some(x), Some(y)) => Some(mix_cp(x, y)?),
                    (None, None) => None,
                    _ => return None,
                };
                ShapeCmdCV::Smooth { by: *ba, pt: mix_pt(pa, pb)?, c2 }
            }
            (
                ShapeCmdCV::Arc { by: ba, pt: pa, rx: rxa, ry: rya, cw: cwa, large: la, rotate: rota },
                ShapeCmdCV::Arc { by: bb, pt: pb, rx: rxb, ry: ryb, cw: cwb, large: lb, rotate: rotb },
            ) if ba == bb => {
                let mix_flag = |fa: bool, fb: bool| -> bool {
                    let v = (if fa { 1.0 } else { 0.0 }) * (1.0 - t) + (if fb { 1.0 } else { 0.0 }) * t;
                    v >= 0.5
                };
                let ry = match (rya, ryb) {
                    (None, None) => None,
                    (Some(a), Some(b)) => Some(mix(a, b)?),
                    (Some(a), None) => Some(mix(a, rxb)?),
                    (None, Some(b)) => Some(mix(rxa, b)?),
                };
                ShapeCmdCV::Arc {
                    by: *ba,
                    pt: mix_pt(pa, pb)?,
                    rx: mix(rxa, rxb)?,
                    ry,
                    cw: mix_flag(*cwa, *cwb),
                    large: mix_flag(*la, *lb),
                    rotate: mix(rota, rotb)?,
                }
            }
            _ => return None,
        };
        cmds.push(c);
    }
    Some(emit_shape_path_cv(&ShapePathCV { even_odd: a.even_odd, start, cmds }))
}

/// Additive composition of two CSS `shape(...)` functions command-by-command.
pub fn compose_shape_fn(base_vals: &[CV], val_vals: &[CV]) -> Option<CV> {
    let a = parse_shape_path_cv(base_vals)?;
    let b = parse_shape_path_cv(val_vals)?;
    if a.even_odd != b.even_odd || a.cmds.len() != b.cmds.len() {
        return None;
    }
    let add = |x: &CV, y: &CV| crate::animation::compose_add_item(x, y);
    let add_pt = |x: &[CV; 2], y: &[CV; 2]| -> Option<[CV; 2]> { Some([add(&x[0], &y[0])?, add(&x[1], &y[1])?]) };
    let add_cp = |x: &([CV; 2], ShapeOrigin), y: &([CV; 2], ShapeOrigin)| -> Option<([CV; 2], ShapeOrigin)> {
        if x.1 != y.1 {
            return None;
        }
        Some((add_pt(&x.0, &y.0)?, x.1))
    };
    let start = add_pt(&a.start, &b.start)?;
    let mut cmds = Vec::with_capacity(a.cmds.len());
    for (ca, cb) in a.cmds.iter().zip(&b.cmds) {
        let c = match (ca, cb) {
            (ShapeCmdCV::Close, ShapeCmdCV::Close) => ShapeCmdCV::Close,
            (ShapeCmdCV::Move { by: ba, pt: pa }, ShapeCmdCV::Move { by: bb, pt: pb }) if ba == bb => {
                ShapeCmdCV::Move { by: *ba, pt: add_pt(pa, pb)? }
            }
            (ShapeCmdCV::Line { by: ba, pt: pa }, ShapeCmdCV::Line { by: bb, pt: pb }) if ba == bb => {
                ShapeCmdCV::Line { by: *ba, pt: add_pt(pa, pb)? }
            }
            (ShapeCmdCV::HLine { by: ba, x: xa }, ShapeCmdCV::HLine { by: bb, x: xb }) if ba == bb => {
                ShapeCmdCV::HLine { by: *ba, x: add(xa, xb)? }
            }
            (ShapeCmdCV::VLine { by: ba, y: ya }, ShapeCmdCV::VLine { by: bb, y: yb }) if ba == bb => {
                ShapeCmdCV::VLine { by: *ba, y: add(ya, yb)? }
            }
            (
                ShapeCmdCV::Curve { by: ba, pt: pa, c1: c1a, c2: c2a },
                ShapeCmdCV::Curve { by: bb, pt: pb, c1: c1b, c2: c2b },
            ) if ba == bb => {
                let c2 = match (c2a, c2b) {
                    (Some(x), Some(y)) => Some(add_cp(x, y)?),
                    (None, None) => None,
                    _ => return None,
                };
                ShapeCmdCV::Curve { by: *ba, pt: add_pt(pa, pb)?, c1: add_cp(c1a, c1b)?, c2 }
            }
            (
                ShapeCmdCV::Smooth { by: ba, pt: pa, c2: c2a },
                ShapeCmdCV::Smooth { by: bb, pt: pb, c2: c2b },
            ) if ba == bb => {
                let c2 = match (c2a, c2b) {
                    (Some(x), Some(y)) => Some(add_cp(x, y)?),
                    (None, None) => None,
                    _ => return None,
                };
                ShapeCmdCV::Smooth { by: *ba, pt: add_pt(pa, pb)?, c2 }
            }
            (
                ShapeCmdCV::Arc { by: ba, pt: pa, rx: rxa, ry: rya, cw: cwa, large: la, rotate: rota },
                ShapeCmdCV::Arc { by: bb, pt: pb, rx: rxb, ry: ryb, cw: cwb, large: lb, rotate: rotb },
            ) if ba == bb => {
                let ry = match (rya, ryb) {
                    (None, None) => None,
                    (Some(a), Some(b)) => Some(add(a, b)?),
                    (Some(a), None) => Some(add(a, rxb)?),
                    (None, Some(b)) => Some(add(rxa, b)?),
                };
                ShapeCmdCV::Arc {
                    by: *ba,
                    pt: add_pt(pa, pb)?,
                    rx: add(rxa, rxb)?,
                    ry,
                    cw: *cwa || *cwb,
                    large: *la || *lb,
                    rotate: add(rota, rotb)?,
                }
            }
            _ => return None,
        };
        cmds.push(c);
    }
    Some(emit_shape_path_cv(&ShapePathCV { even_odd: a.even_odd, start, cmds }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_svg_path_relative_to_absolute() {
        assert_eq!(
            normalize_svg_path_to_abs("M 10 10 h 80 v 80 h -80 Z").as_deref(),
            Some("M 10 10 H 90 V 90 H 10 Z")
        );
        assert_eq!(
            normalize_svg_path_to_abs("m 50 60 h 20").as_deref(),
            Some("M 50 60 H 70")
        );
    }
}
