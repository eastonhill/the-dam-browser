//! Rendering CSS gradients to pixels (CSS Images 3, section 3).

use slop_image::Image;
use slop_style::color::{HueMethod, Rich, Space};
use slop_style::{Color, ColorInterpolation, ColorStop, Gradient, GradientAngle, Length, RadialSize};

#[derive(Clone, Copy)]
struct ResolvedStop {
    pos: f32,
    color: Color,
    rich: Option<Rich>,
    hint: Option<f32>,
}

/// Stops with resolved positions along a gradient line `length` CSS px long
/// (CSS Images 3, 3.5.3 "Color stop fixup").
fn fix_stops(stops: &[ColorStop], length: f32) -> Vec<ResolvedStop> {
    let n = stops.len();
    let mut pos: Vec<Option<f32>> = stops.iter().map(|s| s.position.as_ref().map(|p| p.resolve(length))).collect();
    if pos[0].is_none() {
        pos[0] = Some(0.0);
    }
    if pos[n - 1].is_none() {
        pos[n - 1] = Some(length);
    }
    // Never move backwards.
    let mut max = f32::NEG_INFINITY;
    for p in pos.iter_mut().flatten() {
        max = max.max(*p);
        *p = max;
    }
    // Missing positions are spread evenly between their neighbours.
    let mut i = 0;
    while i < n {
        if pos[i].is_some() {
            i += 1;
            continue;
        }
        let start = i - 1;
        let mut end = i;
        while pos[end].is_none() {
            end += 1;
        }
        let (a, b) = (pos[start].unwrap(), pos[end].unwrap());
        for (k, p) in pos.iter_mut().enumerate().take(end).skip(i) {
            *p = Some(a + (b - a) * (k - start) as f32 / (end - start) as f32);
        }
        i = end;
    }
    pos.into_iter()
        .zip(stops)
        .map(|(p, s)| ResolvedStop {
            pos: p.unwrap_or(0.0),
            color: s.color,
            rich: s.rich,
            hint: s.hint.as_ref().map(|h| h.resolve(length)),
        })
        .collect()
}

#[inline]
fn rich_needs_color4(r: &Rich) -> bool {
    r.space != Space::Srgb || r.c.iter().any(|v| v.is_nan() || *v < 0.0 || *v > 1.0) || r.alpha.is_nan()
}

/// Unpremultiplied RGBA8 colour at distance `t` along the line, interpolated
/// either in sRGB (premultiplied) or in `interp`'s CSS Color 4 color space.
fn color_at_rgba(stops: &[ResolvedStop], t: f32, repeating: bool, interp: Option<ColorInterpolation>) -> [u8; 4] {
    let to_rgba = |c: Color| [c.r, c.g, c.b, c.a];
    let premul = |c: Color| {
        let a = c.a as f32 / 255.0;
        [c.r as f32 * a, c.g as f32 * a, c.b as f32 * a, a]
    };
    let (first, last) = (stops[0].pos, stops[stops.len() - 1].pos);
    let mut t = t;
    if repeating {
        if last - first <= 0.01 {
            // CSS Images 4 §3.4: a degenerate repeating gradient with zero span
            // renders as a solid color equal to its last color stop.
            return to_rgba(stops[stops.len() - 1].color);
        }
        t = first + (t - first).rem_euclid(last - first);
    }
    if t <= first {
        if stops[0].rich.as_ref().is_some_and(rich_needs_color4) && stops.len() >= 2 {
            let (space, hue) = match interp {
                Some(ci) => (ci.space, ci.hue),
                None => (Space::Srgb, HueMethod::Shorter),
            };
            let ra = stops[0].rich.unwrap_or_else(|| Rich::from_color(stops[0].color));
            let rb = stops[1].rich.unwrap_or_else(|| Rich::from_color(stops[1].color));
            return to_rgba(slop_style::color::mix_rich(space, hue, ra, rb, 0.0));
        }
        return to_rgba(stops[0].color);
    }
    if t >= last {
        let n = stops.len();
        if stops[n - 1].rich.as_ref().is_some_and(rich_needs_color4) && n >= 2 {
            let (space, hue) = match interp {
                Some(ci) => (ci.space, ci.hue),
                None => (Space::Srgb, HueMethod::Shorter),
            };
            let ra = stops[n - 2].rich.unwrap_or_else(|| Rich::from_color(stops[n - 2].color));
            let rb = stops[n - 1].rich.unwrap_or_else(|| Rich::from_color(stops[n - 1].color));
            return to_rgba(slop_style::color::mix_rich(space, hue, ra, rb, 1.0));
        }
        return to_rgba(stops[n - 1].color);
    }
    let i = stops.windows(2).position(|w| t >= w[0].pos && t <= w[1].pos).unwrap_or(0);
    let (a, b) = (stops[i], stops[i + 1]);
    let span = b.pos - a.pos;
    let mut f = if span > 1e-6 { (t - a.pos) / span } else { 1.0 };
    if let Some(h) = b.hint {
        if span > 1e-6 {
            let c = (h - a.pos) / span;
            if c <= 0.0 {
                f = 1.0;
            } else if c >= 1.0 {
                f = 0.0;
            } else if (c - 0.5).abs() > 1e-6 {
                f = f.clamp(0.0, 1.0).powf(0.5f32.ln() / c.ln());
            }
        }
    }
    let needs_rich = interp.is_some()
        || a.rich.as_ref().is_some_and(rich_needs_color4)
        || b.rich.as_ref().is_some_and(rich_needs_color4);
    if needs_rich {
        let (space, hue) = match interp {
            Some(ci) => (ci.space, ci.hue),
            None => (Space::Srgb, HueMethod::Shorter),
        };
        let ra = a.rich.unwrap_or_else(|| Rich::from_color(a.color));
        let rb = b.rich.unwrap_or_else(|| Rich::from_color(b.color));
        return to_rgba(slop_style::color::mix_rich(space, hue, ra, rb, f as f64));
    }
    let (ca, cb) = (premul(a.color), premul(b.color));
    premul_to_rgba([0, 1, 2, 3].map(|k| ca[k] + (cb[k] - ca[k]) * f))
}

/// Convert premultiplied `[r*a, g*a, b*a, a]` to unpremultiplied RGBA8.
#[inline]
fn premul_to_rgba([r, g, b, a]: [f32; 4]) -> [u8; 4] {
    if a > 0.0 {
        let inv_a = 1.0 / a;
        [
            (r * inv_a).round().clamp(0.0, 255.0) as u8,
            (g * inv_a).round().clamp(0.0, 255.0) as u8,
            (b * inv_a).round().clamp(0.0, 255.0) as u8,
            (a * 255.0).round().clamp(0.0, 255.0) as u8,
        ]
    } else {
        [0, 0, 0, 0]
    }
}

const LUT_LEN: usize = 1024;

enum StopSampler<'a> {
    Lut {
        first: f32,
        last: f32,
        span: f32,
        inv_span: f32,
        repeating: bool,
        first_px: [u8; 4],
        last_px: [u8; 4],
        lut: Box<[[u8; 4]; LUT_LEN]>,
    },
    /// Piecewise-constant stops (e.g. `repeating-linear-gradient(45deg, c1 0 14px, c2 14px 28px)`),
    /// avoiding per-pixel stop scans and premultiplied float interpolation.
    Step {
        first: f32,
        last: f32,
        span: f32,
        repeating: bool,
        first_px: [u8; 4],
        last_px: [u8; 4],
        /// `(end_pos, rgba)` for each non-zero flat band in order.
        bands: Vec<(f32, [u8; 4])>,
    },
    Exact {
        stops: &'a [ResolvedStop],
        repeating: bool,
        interp: Option<ColorInterpolation>,
    },
}

impl<'a> StopSampler<'a> {
    fn new(stops: &'a [ResolvedStop], repeating: bool, interp: Option<ColorInterpolation>) -> Self {
        let (first, last) = (stops[0].pos, stops[stops.len() - 1].pos);
        let span = last - first;
        let has_rich = interp.is_some() || stops.iter().any(|s| s.rich.as_ref().is_some_and(rich_needs_color4));
        if !has_rich && span > 0.01 {
            // Check for purely flat bands (hard-stop stripes).
            let mut is_step = true;
            let mut bands = Vec::new();
            for w in stops.windows(2) {
                let s = w[1].pos - w[0].pos;
                if s > 1e-6 {
                    if w[0].color != w[1].color {
                        is_step = false;
                        break;
                    }
                    bands.push((w[1].pos, [w[0].color.r, w[0].color.g, w[0].color.b, w[0].color.a]));
                }
            }
            if is_step && !bands.is_empty() {
                let c0 = stops[0].color;
                let cn = stops[stops.len() - 1].color;
                return StopSampler::Step {
                    first,
                    last,
                    span,
                    repeating,
                    first_px: [c0.r, c0.g, c0.b, c0.a],
                    last_px: [cn.r, cn.g, cn.b, cn.a],
                    bands,
                };
            }
        }
        let can_lut = span > 0.01 && stops.windows(2).all(|w| w[1].pos - w[0].pos >= span / 256.0);
        if can_lut {
            let mut lut = Box::new([[0u8; 4]; LUT_LEN]);
            let step = span / (LUT_LEN - 1) as f32;
            for (i, slot) in lut.iter_mut().enumerate() {
                *slot = color_at_rgba(stops, first + i as f32 * step, false, interp);
            }
            let first_px = lut[0];
            let last_px = lut[LUT_LEN - 1];
            StopSampler::Lut { first, last, span, inv_span: (LUT_LEN - 1) as f32 / span, repeating, first_px, last_px, lut }
        } else {
            StopSampler::Exact { stops, repeating, interp }
        }
    }

    #[inline(always)]
    fn sample(&self, mut t: f32) -> [u8; 4] {
        match self {
            StopSampler::Lut { first, last, span, inv_span, repeating, first_px, last_px, lut } => {
                if *repeating {
                    t = *first + (t - *first).rem_euclid(*span);
                }
                if t <= *first {
                    return *first_px;
                }
                if t >= *last {
                    return *last_px;
                }
                let idx = ((t - *first) * *inv_span + 0.5) as usize;
                lut[idx.min(LUT_LEN - 1)]
            }
            StopSampler::Step { first, last, span, repeating, first_px, last_px, bands } => {
                if *repeating {
                    t = *first + (t - *first).rem_euclid(*span);
                }
                if t <= *first {
                    return *first_px;
                }
                if t >= *last {
                    return *last_px;
                }
                for &(end, rgba) in bands {
                    if t <= end {
                        return rgba;
                    }
                }
                *last_px
            }
            StopSampler::Exact { stops, repeating, interp } => color_at_rgba(stops, t, *repeating, *interp),
        }
    }
}

/// Render `g` into an image of `w` x `h` device pixels; CSS lengths are
/// multiplied by `scale`.
pub fn render(g: &Gradient, w: u32, h: u32, scale: f32) -> Image {
    render_region(g, w, h, 0, 0, w, h, scale)
}

/// Render only the sub-rectangle `(ox, oy, rw, rh)` (in device pixels relative
/// to the gradient's full `full_w x full_h` box) into an `rw x rh` image.
/// Bit-identical to cropping `render(g, full_w, full_h, scale)` to that region,
/// without allocating or rasterizing offscreen pixels on tall pages.
#[allow(clippy::too_many_arguments)]
pub fn render_region(g: &Gradient, full_w: u32, full_h: u32, ox: i32, oy: i32, rw: u32, rh: u32, scale: f32) -> Image {
    let (cw, ch) = (full_w as f32 / scale, full_h as f32 / scale);
    let (wu, hu) = (rw as usize, rh as usize);
    let mut rgba = vec![0u8; wu * hu * 4];
    if wu == 0 || hu == 0 {
        return Image { width: rw, height: rh, rgba };
    }
    let inv_scale = 1.0 / scale;
    let ox_f = ox as f32;
    let oy_f = oy as f32;
    match g {
        Gradient::Linear { angle, stops, repeating, interp } => {
            let a = match angle {
                GradientAngle::Deg(d) => d.to_radians(),
                GradientAngle::Corner(dx, dy) => (dx * ch).atan2(-dy * cw),
            };
            let (dx, dy) = (a.sin(), -a.cos());
            let length = (cw * dx).abs() + (ch * dy).abs();
            let (cx, cy) = (cw * 0.5, ch * 0.5);
            let stops = fix_stops(stops, length.max(0.01));
            let sampler = StopSampler::new(&stops, *repeating, *interp);
            let half_len = length * 0.5;
            if dx.abs() < 1e-6 {
                for py in 0..hu {
                    let y = (oy_f + py as f32 + 0.5) * inv_scale;
                    let px_color = sampler.sample((y - cy) * dy + half_len);
                    let row = &mut rgba[py * wu * 4..(py + 1) * wu * 4];
                    for chunk in row.chunks_exact_mut(4) {
                        chunk.copy_from_slice(&px_color);
                    }
                }
            } else if dy.abs() < 1e-6 {
                let mut t = ((ox_f + 0.5) * inv_scale - cx) * dx + half_len;
                let step_x = dx * inv_scale;
                for px in 0..wu {
                    let px_color = sampler.sample(t);
                    rgba[px * 4..px * 4 + 4].copy_from_slice(&px_color);
                    t += step_x;
                }
                let row_bytes = wu * 4;
                for py in 1..hu {
                    let (src, dst) = rgba.split_at_mut(py * row_bytes);
                    dst[..row_bytes].copy_from_slice(&src[..row_bytes]);
                }
            } else {
                let x0_term = ((ox_f + 0.5) * inv_scale - cx) * dx + half_len;
                let step_x = dx * inv_scale;
                for py in 0..hu {
                    let y = (oy_f + py as f32 + 0.5) * inv_scale;
                    let mut t = x0_term + (y - cy) * dy;
                    let row = &mut rgba[py * wu * 4..(py + 1) * wu * 4];
                    for chunk in row.chunks_exact_mut(4) {
                        chunk.copy_from_slice(&sampler.sample(t));
                        t += step_x;
                    }
                }
            }
        }
        Gradient::Radial { circle, size, center, stops, repeating, interp } => {
            let (cx, cy) = (center[0].resolve(cw), center[1].resolve(ch));
            let sides = |far: bool| {
                let pick = |a: f32, b: f32| if far { a.max(b) } else { a.min(b) };
                (pick(cx.abs(), (cw - cx).abs()), pick(cy.abs(), (ch - cy).abs()))
            };
            let (mut rx, mut ry) = match size {
                RadialSize::ClosestSide | RadialSize::FarthestSide => {
                    let far = matches!(size, RadialSize::FarthestSide);
                    let (sx, sy) = sides(far);
                    if *circle {
                        let r = if far { sx.max(sy) } else { sx.min(sy) };
                        (r, r)
                    } else {
                        (sx, sy)
                    }
                }
                RadialSize::ClosestCorner | RadialSize::FarthestCorner => {
                    let far = matches!(size, RadialSize::FarthestCorner);
                    let (sx, sy) = sides(far);
                    if *circle {
                        let r = sx.hypot(sy);
                        (r, r)
                    } else {
                        (sx * std::f32::consts::SQRT_2, sy * std::f32::consts::SQRT_2)
                    }
                }
                RadialSize::Explicit(a, b) => {
                    let r = |l: &Length, basis: f32| l.resolve(basis).max(0.0);
                    if *circle { (r(a, cw), r(a, cw)) } else { (r(a, cw), r(b, ch)) }
                }
            };
            rx = rx.max(0.01);
            ry = ry.max(0.01);
            let stops = fix_stops(stops, rx);
            let sampler = StopSampler::new(&stops, *repeating, *interp);
            let inv_rx = 1.0 / rx;
            let inv_ry = 1.0 / ry;
            let nx0 = ((ox_f + 0.5) * inv_scale - cx) * inv_rx;
            let step_x = inv_scale * inv_rx;
            for py in 0..hu {
                let ny = ((oy_f + py as f32 + 0.5) * inv_scale - cy) * inv_ry;
                let ny2 = ny * ny;
                let mut nx = nx0;
                let row = &mut rgba[py * wu * 4..(py + 1) * wu * 4];
                for chunk in row.chunks_exact_mut(4) {
                    let t = (nx * nx + ny2).sqrt() * rx;
                    chunk.copy_from_slice(&sampler.sample(t));
                    nx += step_x;
                }
            }
        }
        Gradient::Conic { from_deg, center, stops, repeating, interp } => {
            let (cx, cy) = (center[0].resolve(cw), center[1].resolve(ch));
            let start = *from_deg;
            let stops = fix_stops(stops, 360.0);
            let sampler = StopSampler::new(&stops, *repeating, *interp);
            for py in 0..hu {
                let dy = -((oy_f + py as f32 + 0.5) * inv_scale - cy);
                let row = &mut rgba[py * wu * 4..(py + 1) * wu * 4];
                for (px, chunk) in row.chunks_exact_mut(4).enumerate() {
                    let dx = (ox_f + px as f32 + 0.5) * inv_scale - cx;
                    let deg = (dx.atan2(dy).to_degrees() - start).rem_euclid(360.0);
                    chunk.copy_from_slice(&sampler.sample(deg));
                }
            }
        }
    }
    Image { width: rw, height: rh, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slop_style::Lin;

    fn stop(c: Color, p: Option<f32>) -> ColorStop {
        ColorStop { color: c, rich: None, position: p.map(Length::percent), hint: None }
    }

    fn pixel(img: &Image, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * img.width + x) * 4) as usize;
        [img.rgba[i], img.rgba[i + 1], img.rgba[i + 2], img.rgba[i + 3]]
    }

    #[test]
    fn linear_top_to_bottom() {
        let red = Color::rgb(255, 0, 0);
        let blue = Color::rgb(0, 0, 255);
        let g = Gradient::Linear { angle: GradientAngle::Deg(180.0), stops: vec![stop(red, None), stop(blue, None)], repeating: false, interp: None };
        let img = render(&g, 10, 100, 1.0);
        // Pixel centres sit half a pixel into the line.
        let (top, bottom) = (pixel(&img, 5, 0), pixel(&img, 5, 99));
        assert!(top[0] >= 253 && top[2] <= 2 && top[3] == 255, "{top:?}");
        assert!(bottom[2] >= 253 && bottom[0] <= 2, "{bottom:?}");
        let mid = pixel(&img, 5, 50);
        assert!((mid[0] as i32 - 126).abs() <= 2 && (mid[2] as i32 - 128).abs() <= 2, "{mid:?}");
    }

    #[test]
    fn stops_fixup_and_radial() {
        let c = Color::BLACK;
        let s = fix_stops(&[stop(c, Some(10.0)), stop(c, None), stop(c, None), stop(c, Some(5.0))], 100.0);
        let p: Vec<f32> = s.iter().map(|s| s.pos).collect();
        assert_eq!(p, vec![10.0, 10.0, 10.0, 10.0]);
        let s = fix_stops(&[stop(c, None), stop(c, None), stop(c, None)], 100.0);
        assert_eq!(s.iter().map(|s| s.pos).collect::<Vec<_>>(), vec![0.0, 50.0, 100.0]);
        let white = Color::WHITE;
        let clear = Color::TRANSPARENT;
        let center = [Length::percent(50.0), Length::percent(50.0)];
        let g = Gradient::Radial { circle: true, size: RadialSize::ClosestSide, center, stops: vec![stop(white, None), stop(clear, None)], repeating: false, interp: None };
        let img = render(&g, 21, 21, 1.0);
        assert!(pixel(&img, 10, 10)[3] > 240);
        assert_eq!(pixel(&img, 0, 0)[3], 0);
    }

    #[test]
    fn color_space_interpolation_hsl_longer_and_oklab() {
        let red = Color::rgb(255, 0, 0);
        let green = Color::rgb(0, 255, 0);
        // Red (0deg) to green (120deg) in hsl shorter hue passes through yellow (~60deg).
        let g_short = Gradient::Linear {
            angle: GradientAngle::Deg(90.0),
            stops: vec![stop(red, None), stop(green, None)],
            repeating: false,
            interp: Some(ColorInterpolation { space: slop_style::color::Space::Hsl, hue: slop_style::color::HueMethod::Shorter }),
        };
        let img_short = render(&g_short, 101, 1, 1.0);
        let mid_short = pixel(&img_short, 50, 0);
        assert!(mid_short[0] > 200 && mid_short[1] > 200 && mid_short[2] < 30, "shorter hue mid should be yellow: {mid_short:?}");

        // Red (0deg) to green (120deg) in hsl longer hue goes the other way through blue (~240deg).
        let g_long = Gradient::Linear {
            angle: GradientAngle::Deg(90.0),
            stops: vec![stop(red, None), stop(green, None)],
            repeating: false,
            interp: Some(ColorInterpolation { space: slop_style::color::Space::Hsl, hue: slop_style::color::HueMethod::Longer }),
        };
        let img_long = render(&g_long, 101, 1, 1.0);
        let mid_long = pixel(&img_long, 50, 0);
        assert!(mid_long[2] > 200 && mid_long[0] < 30 && mid_long[1] < 30, "longer hue mid should be blue: {mid_long:?}");
    }

    #[test]
    fn render_region_matches_full_render_crop_and_repeating_stripes() {
        let c1 = Color { r: 58, g: 134, b: 255, a: 36 };
        let c2 = Color { r: 247, g: 37, b: 133, a: 36 };
        let stripes = Gradient::Linear {
            angle: GradientAngle::Deg(45.0),
            stops: vec![
                ColorStop { color: c1, rich: None, position: Some(Length::px(0.0)), hint: None },
                ColorStop { color: c1, rich: None, position: Some(Length::px(14.0)), hint: None },
                ColorStop { color: c2, rich: None, position: Some(Length::px(14.0)), hint: None },
                ColorStop { color: c2, rich: None, position: Some(Length::px(28.0)), hint: None },
            ],
            repeating: true,
            interp: None,
        };
        let radial = Gradient::Radial {
            circle: true,
            size: RadialSize::FarthestCorner,
            center: [Length::percent(20.0), Length::percent(20.0)],
            stops: vec![stop(Color::rgb(29, 53, 87), None), stop(Color::rgb(11, 16, 32), None)],
            repeating: false,
            interp: None,
        };
        let conic = Gradient::Conic {
            from_deg: 30.0,
            center: [Length::percent(50.0), Length::percent(50.0)],
            stops: vec![stop(Color::rgb(255, 0, 0), None), stop(Color::rgb(0, 255, 0), None)],
            repeating: false,
            interp: None,
        };
        for g in [&stripes, &radial, &conic] {
            let full = render(g, 120, 200, 1.5);
            let sub = render_region(g, 120, 200, 17, 43, 60, 80, 1.5);
            for y in 0..80u32 {
                for x in 0..60u32 {
                    assert_eq!(pixel(&sub, x, y), pixel(&full, x + 17, y + 43), "mismatch at ({x},{y})");
                }
            }
        }
    }
}
