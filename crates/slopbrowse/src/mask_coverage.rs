//! The coverage of a box's mask layers (CSS Masking 1, 7): each layer's
//! tiles inside its `mask-clip`, read as alpha or luminance (`mask-mode`),
//! then composited onto the layers below it (`mask-composite`). The software
//! painter (`view.rs`) and the GPU painter (`gpu_view.rs`) both build their
//! masks here, so the two draw the same.

use slop_layout::{DisplayItem, MaskFill, MaskGroup};

/// A mask tile drawn at device position (x, y): straight (not
/// premultiplied) RGBA, `w` by `h`.
pub struct Tile<'a> {
    pub x: i32,
    pub y: i32,
    pub rgba: &'a [u8],
    pub w: usize,
    pub h: usize,
}

/// The coverage (0..=255) of `m` over the device rectangle at (x0, y0),
/// `w` by `h`. `to_device` maps CSS to device pixels; `tile` draws one
/// `Picture` or `Gradient` item and hands it to the callback.
pub fn coverage(
    m: &MaskFill,
    (x0, y0, w, h): (i32, i32, usize, usize),
    to_device: impl Fn(f32, f32) -> (f32, f32),
    mut tile: impl FnMut(&DisplayItem, &mut dyn FnMut(Tile)),
) -> Vec<u8> {
    let Some(total) = w.checked_mul(h) else {
        return Vec::new();
    };
    if total == 0 {
        return Vec::new();
    }
    let whole = [MaskGroup { end: m.items.len(), composite: 0, mode: 0 }];
    let groups: &[MaskGroup] = if m.groups.is_empty() { &whole } else { &m.groups };
    let mut acc: Vec<u8> = Vec::new();
    let mut start = 0;
    let clamp_i32 = |v: f32| -> i32 {
        if v.is_finite() { v.clamp(-1e6, 1e6).round() as i32 } else if v.is_sign_negative() { -1_000_000 } else { 1_000_000 }
    };
    struct RoundedMaskClip {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rx: [f32; 4],
        ry: [f32; 4],
        corner_shape: [f32; 4],
    }
    for g in groups {
        let items = &m.items[start.min(g.end)..g.end.min(m.items.len())];
        start = g.end;
        let mut layer = vec![0u8; total];
        // Device clip rectangles (`mask-clip`), as [x0, y0, x1, y1].
        let mut clips: Vec<[i32; 4]> = vec![[x0, y0, x0.saturating_add(w as i32), y0.saturating_add(h as i32)]];
        let mut rounded_clips: Vec<Option<RoundedMaskClip>> = Vec::new();
        for item in items {
            match item {
                DisplayItem::PushClip { x, y, w: cw, h: ch, radii, corner_shape, .. } => {
                    let (ax, ay) = to_device(*x, *y);
                    let (bx, by) = to_device(*x + *cw, *y + *ch);
                    let c = *clips.last().unwrap_or(&[x0, y0, x0, y0]);
                    clips.push([c[0].max(clamp_i32(ax)), c[1].max(clamp_i32(ay)), c[2].min(clamp_i32(bx)), c[3].min(clamp_i32(by))]);
                    let dw = (bx - ax).max(0.0);
                    let dh = (by - ay).max(0.0);
                    let rc = if dw > 0.0 && dh > 0.0 && (radii[0] < 0.0 || radii.iter().any(|&r| r > 0.0)) {
                        let (rx, ry) = if radii[0] < 0.0 {
                            ([dw * 0.5; 4], [dh * 0.5; 4])
                        } else {
                            let sx = if *cw > 0.0 { dw / *cw } else { 1.0 };
                            let sy = if *ch > 0.0 { dh / *ch } else { 1.0 };
                            (
                                fit_radii_f32(dw, dh, radii.map(|r| (r * sx).max(0.0))),
                                fit_radii_f32(dw, dh, radii.map(|r| (r * sy).max(0.0))),
                            )
                        };
                        Some(RoundedMaskClip { x: ax, y: ay, w: dw, h: dh, rx, ry, corner_shape: *corner_shape })
                    } else {
                        None
                    };
                    rounded_clips.push(rc);
                }
                DisplayItem::PopClip => {
                    if clips.len() > 1 {
                        clips.pop();
                        rounded_clips.pop();
                    }
                }
                DisplayItem::Picture { .. } | DisplayItem::Gradient { .. } => {
                    let c = *clips.last().unwrap_or(&[x0, y0, x0, y0]);
                    let luminance = g.mode == 2;
                    let has_rounded = rounded_clips.iter().any(|r| r.is_some());
                    tile(item, &mut |t: Tile| {
                        let (iw, ih) = (t.w.min(i32::MAX as usize) as i32, t.h.min(i32::MAX as usize) as i32);
                        for yy in t.y.max(c[1])..t.y.saturating_add(ih).min(c[3]) {
                            if yy < y0 {
                                continue;
                            }
                            let sy = (yy - t.y) as usize;
                            let dy = (yy - y0) as usize;
                            if dy >= h {
                                continue;
                            }
                            for xx in t.x.max(c[0])..t.x.saturating_add(iw).min(c[2]) {
                                if xx < x0 {
                                    continue;
                                }
                                let dx = (xx - x0) as usize;
                                if dx >= w {
                                    continue;
                                }
                                if has_rounded {
                                    let px_c = xx as f32 + 0.5;
                                    let py_c = yy as f32 + 0.5;
                                    let inside = rounded_clips.iter().flatten().all(|rc| {
                                        superellipse_rect_inside_elliptical(
                                            px_c - rc.x,
                                            py_c - rc.y,
                                            rc.w,
                                            rc.h,
                                            rc.rx,
                                            rc.ry,
                                            rc.corner_shape,
                                        )
                                    });
                                    if !inside {
                                        continue;
                                    }
                                }
                                let p = (sy * t.w + (xx - t.x) as usize) * 4;
                                let Some(px) = t.rgba.get(p..p + 4) else { continue };
                                let mut a = px[3] as u32;
                                if luminance {
                                    // sRGB luminance (CSS Masking 1, 7.2, `luminance`).
                                    let l = 0.2125 * px[0] as f32 + 0.7154 * px[1] as f32 + 0.0721 * px[2] as f32;
                                    a = (l * a as f32 / 255.0).round().clamp(0.0, 255.0) as u32;
                                }
                                if a == 0 {
                                    continue;
                                }
                                let c = &mut layer[dy * w + dx];
                                let old = *c as u32;
                                let add = a * (255 - old) + 128;
                                *c = (old + ((add + (add >> 8)) >> 8)).min(255) as u8;
                            }
                        }
                    });
                }
                _ => {}
            }
        }
        if acc.is_empty() {
            acc = layer;
            continue;
        }
        // Porter-Duff of this layer (source) over those below (destination).
        for (d, &s) in acc.iter_mut().zip(&layer) {
            let (sf, df) = (s as f32 / 255.0, *d as f32 / 255.0);
            let v = match g.composite {
                1 => sf * (1.0 - df),
                2 => sf * df,
                3 => sf * (1.0 - df) + df * (1.0 - sf),
                _ => sf + df * (1.0 - sf),
            };
            *d = (v * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    if acc.is_empty() {
        acc = vec![0; total];
    }
    acc
}

/// Rasterize an inline SVG `<mask>` referenced via the internal
/// `__slop_svg_mask__:<node>:<bw>:<bh>:<rx>:<ry>:<rw>:<rh>` sentinel emitted
/// by `slop_layout` for same-document `mask-image: url(#maskId)`.
pub(crate) fn render_inline_svg_mask(
    url: &str,
    w: u32,
    h: u32,
    images: &crate::view::PageImages<'_>,
) -> Option<slop_image::Image> {
    let rest = url.strip_prefix("__slop_svg_mask__:")?;
    let mut parts = rest.split(':');
    let node_id: slop_html::NodeId = parts.next()?.parse().ok()?;
    let bw: f32 = parts.next()?.parse().ok()?;
    let bh: f32 = parts.next()?.parse().ok()?;
    let rx: f32 = parts.next()?.parse().ok()?;
    let ry: f32 = parts.next()?.parse().ok()?;
    let rw: f32 = parts.next()?.parse().ok()?;
    let rh: f32 = parts.next()?.parse().ok()?;
    if w == 0 || h == 0 || w > 4096 || h > 4096 || bw <= 0.0 || bh <= 0.0 || rw <= 0.0 || rh <= 0.0 {
        return None;
    }
    let dom = images.dom?;
    let mask_el = dom.element(node_id)?;
    let obb_content = mask_el
        .attrs
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("maskContentUnits"))
        .is_some_and(|a| a.value.trim().eq_ignore_ascii_case("objectBoundingBox"));

    fn push_escaped_attr(out: &mut String, s: &str) {
        for ch in s.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '"' => out.push_str("&quot;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(ch),
            }
        }
    }
    fn push_escaped_text(out: &mut String, s: &str) {
        for ch in s.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(ch),
            }
        }
    }
    fn write_node(doc: &slop_html::Document, node: slop_html::NodeId, out: &mut String, depth: usize) {
        if depth > 64 {
            return;
        }
        if let slop_html::NodeData::Text(t) = &doc.node(node).data {
            push_escaped_text(out, t);
        } else if let Some(el) = doc.element(node) {
            out.push('<');
            out.push_str(&el.name);
            for a in &el.attrs {
                out.push(' ');
                out.push_str(&a.name);
                out.push_str("=\"");
                push_escaped_attr(out, &a.value);
                out.push('"');
            }
            let children = doc.children(node);
            if children.is_empty() {
                out.push_str("/>");
            } else {
                out.push('>');
                for &c in children {
                    write_node(doc, c, out, depth + 1);
                }
                out.push_str("</");
                out.push_str(&el.name);
                out.push('>');
            }
        }
    }

    // Carry over `<defs>` (gradients, patterns, etc.) from the enclosing `<svg>`.
    let mut defs = String::new();
    let mut anc = dom.parent(node_id);
    while let Some(p) = anc {
        if dom.element(p).is_some_and(|e| e.name.eq_ignore_ascii_case("svg")) {
            for &ch in dom.children(p) {
                if dom.element(ch).is_some_and(|e| e.name.eq_ignore_ascii_case("defs")) {
                    write_node(dom, ch, &mut defs, 0);
                }
            }
            break;
        }
        anc = dom.parent(p);
    }

    let mut inner = String::new();
    for &ch in dom.children(node_id) {
        write_node(dom, ch, &mut inner, 0);
    }

    let xml = if obb_content {
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{rw}\" height=\"{rh}\" viewBox=\"{rx} {ry} {rw} {rh}\">{defs}<g transform=\"scale({bw} {bh})\">{inner}</g></svg>"
        )
    } else {
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{rw}\" height=\"{rh}\" viewBox=\"{rx} {ry} {rw} {rh}\">{defs}<svg x=\"0\" y=\"0\" width=\"{bw}\" height=\"{bh}\" overflow=\"visible\">{inner}</svg></svg>"
        )
    };
    let svg_doc = slop_html::parse(&xml);
    let root = svg_doc
        .descendants(slop_html::Document::ROOT)
        .find(|&n| svg_doc.element(n).is_some_and(|e| e.name.eq_ignore_ascii_case("svg")))?;
    let options = slop_svg::Options {
        page: Some(images.svg_rules.get_or_init(|| slop_svg::PageRules::new(&images.sheets))),
        ..Default::default()
    };
    Some(slop_svg::render(&svg_doc, root, w, h, &options))
}

/// Whether all four corners use the default `round` (`K = 1.0`) curvature.
pub(crate) fn is_default_round(corner_shape: [f32; 4]) -> bool {
    corner_shape.iter().all(|&k| (k - 1.0).abs() < 1e-5)
}

/// Normalize four corner radii so adjacent corners never overlap (CSS Backgrounds 3 §5.5).
pub(crate) fn fit_radii_f32(w: f32, h: f32, radii: [f32; 4]) -> [f32; 4] {
    let mut r = radii.map(|v| v.max(0.0));
    let mut f = 1.0_f32;
    let pairs = [
        (r[0] + r[1], w),
        (r[2] + r[3], w),
        (r[0] + r[3], h),
        (r[1] + r[2], h),
    ];
    for (sum, span) in pairs {
        if sum > span && sum > 0.0 {
            f = f.min(span / sum);
        }
    }
    if f < 1.0 {
        for v in &mut r {
            *v *= f;
        }
    }
    r
}

/// Point-in-corner test per CSS Borders 4 §4:
/// `(u, v)` are measured inward from the outer corner `(0, 0)` toward `(rx, ry)`.
#[inline]
pub(crate) fn superellipse_point_inside(u: f32, v: f32, rx: f32, ry: f32, k: f32) -> bool {
    if u < 0.0 || v < 0.0 {
        return false;
    }
    if rx <= 0.0 || ry <= 0.0 || u >= rx || v >= ry {
        return true;
    }
    if k.is_infinite() {
        return k.is_sign_positive();
    }
    if k >= 64.0 {
        return true;
    }
    if k <= -64.0 {
        return false;
    }
    let nx = (u / rx).clamp(0.0, 1.0);
    let ny = (v / ry).clamp(0.0, 1.0);
    if k.abs() < 1e-6 {
        // Bevel: diagonal line from (rx, 0) to (0, ry).
        return nx + ny >= 1.0;
    }
    if k > 0.0 {
        // Convex superellipse: (1 - nx)^(2^K) + (1 - ny)^(2^K) <= 1.
        let p = 2.0_f32.powf(k);
        (1.0 - nx).powf(p) + (1.0 - ny).powf(p) <= 1.0
    } else {
        // Concave superellipse: nx^(2^-K) + ny^(2^-K) >= 1.
        let p = 2.0_f32.powf(-k);
        nx.powf(p) + ny.powf(p) >= 1.0
    }
}

/// Point-in-rect test for a rectangle `[0, w] x [0, h]` with elliptical corner
/// radii `rx, ry` and CSS Borders 4 curvature `corner_shape` `[tl, tr, br, bl]`.
#[inline]
pub(crate) fn superellipse_rect_inside_elliptical(
    px: f32,
    py: f32,
    w: f32,
    h: f32,
    rx: [f32; 4],
    ry: [f32; 4],
    corner_shape: [f32; 4],
) -> bool {
    if px < 0.0 || py < 0.0 || px > w || py > h {
        return false;
    }
    if px < rx[0] && py < ry[0] && !superellipse_point_inside(px, py, rx[0], ry[0], corner_shape[0]) {
        return false;
    }
    if px > w - rx[1] && py < ry[1] && !superellipse_point_inside(w - px, py, rx[1], ry[1], corner_shape[1]) {
        return false;
    }
    if px > w - rx[2] && py > h - ry[2] && !superellipse_point_inside(w - px, h - py, rx[2], ry[2], corner_shape[2]) {
        return false;
    }
    if px < rx[3] && py > h - ry[3] && !superellipse_point_inside(px, h - py, rx[3], ry[3], corner_shape[3]) {
        return false;
    }
    true
}

/// Point-in-rect test for a rectangle `[0, w] x [0, h]` with circular corner
/// radii `radii` and curvature `corner_shape` `[tl, tr, br, bl]`.
#[inline]
pub(crate) fn superellipse_rect_inside(px: f32, py: f32, w: f32, h: f32, radii: [f32; 4], corner_shape: [f32; 4]) -> bool {
    superellipse_rect_inside_elliptical(px, py, w, h, radii, radii, corner_shape)
}

/// 4×4 supersampled alpha coverage (`0..=255`) for a superellipse-rounded rectangle.
pub(crate) fn superellipse_rect_coverage(w: usize, h: usize, radii: [f32; 4], corner_shape: [f32; 4]) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let (wf, hf) = (w as f32, h as f32);
    let r = fit_radii_f32(wf, hf, radii);
    let [tl, tr, br, bl] = r;
    let mut out = vec![255u8; w * h];
    const SUB: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    for y in 0..h {
        let yf = y as f32;
        let in_top = yf < tl.max(tr);
        let in_bot = yf + 1.0 > hf - bl.max(br);
        if !in_top && !in_bot {
            continue;
        }
        let row = &mut out[y * w..(y + 1) * w];
        for x in 0..w {
            let xf = x as f32;
            let near_corner = (xf < tl && yf < tl)
                || (xf + 1.0 > wf - tr && yf < tr)
                || (xf + 1.0 > wf - br && yf + 1.0 > hf - br)
                || (xf < bl && yf + 1.0 > hf - bl);
            if !near_corner {
                continue;
            }
            let mut hits = 0u32;
            for &sy in &SUB {
                let py = yf + sy;
                for &sx in &SUB {
                    if superellipse_rect_inside(xf + sx, py, wf, hf, r, corner_shape) {
                        hits += 1;
                    }
                }
            }
            row[x] = ((hits * 255 + 8) / 16) as u8;
        }
    }
    out
}

/// 4×4 supersampled alpha coverage (`0..=255`) for a superellipse-rounded border ring.
pub(crate) fn superellipse_border_coverage(
    w: usize,
    h: usize,
    radii: [f32; 4],
    widths: [f32; 4],
    corner_shape: [f32; 4],
) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let (wf, hf) = (w as f32, h as f32);
    let r = fit_radii_f32(wf, hf, radii);
    let [bt, br_w, bb, bl_w] = widths.map(|v| v.max(0.0));
    let iw = (wf - bl_w - br_w).max(0.0);
    let ih = (hf - bt - bb).max(0.0);
    let irx = [(r[0] - bl_w).max(0.0), (r[1] - br_w).max(0.0), (r[2] - br_w).max(0.0), (r[3] - bl_w).max(0.0)];
    let iry = [(r[0] - bt).max(0.0), (r[1] - bt).max(0.0), (r[2] - bb).max(0.0), (r[3] - bb).max(0.0)];
    let mut out = vec![0u8; w * h];
    const SUB: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    let left_band = bl_w.max(r[0]).max(r[3]);
    let right_band = br_w.max(r[1]).max(r[2]);
    let top_band = bt.max(r[0]).max(r[1]);
    let bot_band = bb.max(r[2]).max(r[3]);
    for y in 0..h {
        let yf = y as f32;
        let row = &mut out[y * w..(y + 1) * w];
        let in_v_band = yf < top_band || yf + 1.0 > hf - bot_band;
        for x in 0..w {
            let xf = x as f32;
            if !in_v_band && xf >= left_band && xf + 1.0 <= wf - right_band {
                continue;
            }
            let mut hits = 0u32;
            for &sy in &SUB {
                let py = yf + sy;
                for &sx in &SUB {
                    let px = xf + sx;
                    let in_outer = superellipse_rect_inside(px, py, wf, hf, r, corner_shape);
                    let in_inner = iw > 0.0
                        && ih > 0.0
                        && superellipse_rect_inside_elliptical(px - bl_w, py - bt, iw, ih, irx, iry, corner_shape);
                    if in_outer && !in_inner {
                        hits += 1;
                    }
                }
            }
            row[x] = ((hits * 255 + 8) / 16) as u8;
        }
    }
    out
}

/// Rasterize a superellipse-rounded border (supporting per-side colors) to straight RGBA8.
pub(crate) fn superellipse_border_rgba(
    w: usize,
    h: usize,
    radii: [f32; 4],
    widths: [f32; 4],
    colors: [(u32, u8); 4],
    corner_shape: [f32; 4],
) -> Vec<u8> {
    let mut rgba = vec![0u8; w * h * 4];
    if w == 0 || h == 0 {
        return rgba;
    }
    let (wf, hf) = (w as f32, h as f32);
    let r = fit_radii_f32(wf, hf, radii);
    let [bt, br_w, bb, bl_w] = widths.map(|v| v.max(0.0));
    let iw = (wf - bl_w - br_w).max(0.0);
    let ih = (hf - bt - bb).max(0.0);
    let irx = [(r[0] - bl_w).max(0.0), (r[1] - br_w).max(0.0), (r[2] - br_w).max(0.0), (r[3] - bl_w).max(0.0)];
    let iry = [(r[0] - bt).max(0.0), (r[1] - bt).max(0.0), (r[2] - bb).max(0.0), (r[3] - bb).max(0.0)];
    let side_at = |px: f32, py: f32| -> usize {
        let dt = if bt > 0.0 { py / bt } else { f32::INFINITY };
        let dr = if br_w > 0.0 { (wf - px) / br_w } else { f32::INFINITY };
        let db = if bb > 0.0 { (hf - py) / bb } else { f32::INFINITY };
        let dl = if bl_w > 0.0 { px / bl_w } else { f32::INFINITY };
        let mut best = 0;
        let mut best_d = dt;
        if dr < best_d {
            best = 1;
            best_d = dr;
        }
        if db < best_d {
            best = 2;
            best_d = db;
        }
        if dl < best_d {
            best = 3;
        }
        best
    };
    const SUB: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    let left_band = bl_w.max(r[0]).max(r[3]);
    let right_band = br_w.max(r[1]).max(r[2]);
    let top_band = bt.max(r[0]).max(r[1]);
    let bot_band = bb.max(r[2]).max(r[3]);
    for y in 0..h {
        let yf = y as f32;
        let in_v_band = yf < top_band || yf + 1.0 > hf - bot_band;
        for x in 0..w {
            let xf = x as f32;
            if !in_v_band && xf >= left_band && xf + 1.0 <= wf - right_band {
                continue;
            }
            let mut sum_r = 0u32;
            let mut sum_g = 0u32;
            let mut sum_b = 0u32;
            let mut sum_a = 0u32;
            for &sy in &SUB {
                let py = yf + sy;
                for &sx in &SUB {
                    let px = xf + sx;
                    let in_outer = superellipse_rect_inside(px, py, wf, hf, r, corner_shape);
                    let in_inner = iw > 0.0
                        && ih > 0.0
                        && superellipse_rect_inside_elliptical(px - bl_w, py - bt, iw, ih, irx, iry, corner_shape);
                    if in_outer && !in_inner {
                        let (rgb, a) = colors[side_at(px, py)];
                        let a32 = a as u32;
                        sum_r += ((rgb >> 16) & 0xff) * a32;
                        sum_g += ((rgb >> 8) & 0xff) * a32;
                        sum_b += (rgb & 0xff) * a32;
                        sum_a += a32;
                    }
                }
            }
            if sum_a > 0 {
                let p = (y * w + x) * 4;
                rgba[p] = (sum_r / sum_a).min(255) as u8;
                rgba[p + 1] = (sum_g / sum_a).min(255) as u8;
                rgba[p + 2] = (sum_b / sum_a).min(255) as u8;
                rgba[p + 3] = ((sum_a + 8) / 16).min(255) as u8;
            }
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;
    use slop_layout::DisplayItem;
    use std::sync::Arc;

    #[test]
    fn superellipse_corner_shapes_match_spec() {
        assert!(superellipse_point_inside(1.0, 1.0, 20.0, 20.0, f32::INFINITY));
        assert!(!superellipse_point_inside(19.0, 19.0, 20.0, 20.0, f32::NEG_INFINITY));
        assert!(superellipse_point_inside(20.0, 5.0, 20.0, 20.0, f32::NEG_INFINITY));
        assert!(!superellipse_point_inside(5.0, 5.0, 20.0, 20.0, 0.0));
        assert!(superellipse_point_inside(10.0, 10.0, 20.0, 20.0, 0.0));
        assert!(!superellipse_point_inside(5.0, 5.0, 20.0, 20.0, 1.0));
        assert!(superellipse_point_inside(10.0, 10.0, 20.0, 20.0, 1.0));
        assert!(superellipse_point_inside(5.0, 5.0, 20.0, 20.0, 2.0));
        assert!(!superellipse_point_inside(10.0, 10.0, 20.0, 20.0, -1.0));
        assert!(superellipse_point_inside(15.0, 15.0, 20.0, 20.0, -1.0));
    }

    #[test]
    fn superellipse_rect_coverage_corners() {
        let cov_notch = superellipse_rect_coverage(40, 40, [10.0; 4], [f32::NEG_INFINITY; 4]);
        assert_eq!(cov_notch[5 * 40 + 5], 0);
        assert_eq!(cov_notch[20 * 40 + 20], 255);
        let cov_sq = superellipse_rect_coverage(40, 40, [10.0; 4], [f32::INFINITY; 4]);
        assert_eq!(cov_sq[0], 255);
    }

    /// Two half-covering layers (top half, left half) under each
    /// `mask-composite` operator, and a luminance layer.
    #[test]
    fn layers_composite_and_luminance() {
        let pic = |x: f32| DisplayItem::Picture { x, y: 0.0, w: 4.0, h: 4.0, url: std::rc::Rc::from(if x == 0.0 { "top" } else { "left" }), alpha: 255 };
        let cover = |composite: u8, mode: u8| {
            let m = MaskFill {
                layers: Arc::new(Vec::new()),
                color: 0,
                alpha: 255,
                items: vec![pic(0.0), pic(1.0)],
                groups: vec![MaskGroup { end: 1, composite: 0, mode }, MaskGroup { end: 2, composite, mode }],
            };
            coverage(&m, (0, 0, 4, 4), |x, y| (x, y), |item, draw| {
                let DisplayItem::Picture { url, .. } = item else { return };
                // "top": the upper two rows white and opaque; "left": the left two columns.
                let rgba: Vec<u8> = (0..16).flat_map(|i| {
                    let on = if &**url == "top" { i / 4 < 2 } else { i % 4 < 2 };
                    if on { [255, 255, 255, 255] } else { [0, 0, 0, 0] }
                }).collect();
                draw(Tile { x: 0, y: 0, rgba: &rgba, w: 4, h: 4 });
            })
        };
        let at = |c: &[u8], x: usize, y: usize| c[y * 4 + x];
        // (0,0) both, (3,0) top only, (0,3) left only, (3,3) neither.
        let corners = |c: Vec<u8>| [at(&c, 0, 0), at(&c, 3, 0), at(&c, 0, 3), at(&c, 3, 3)];
        assert_eq!(corners(cover(0, 1)), [255, 255, 255, 0], "add");
        assert_eq!(corners(cover(1, 1)), [0, 0, 255, 0], "subtract: the left layer minus the top one");
        assert_eq!(corners(cover(2, 1)), [255, 0, 0, 0], "intersect");
        assert_eq!(corners(cover(3, 1)), [0, 255, 255, 0], "exclude");
        // White at full alpha has luminance 1: the same as alpha here.
        assert_eq!(corners(cover(0, 2)), [255, 255, 255, 0]);
    }
}
