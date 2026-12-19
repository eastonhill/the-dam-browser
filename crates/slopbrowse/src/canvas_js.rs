//! `__canvas`: the native half of `CanvasRenderingContext2D` (the other half
//! is in `prelude.js`). Bitmaps are kept by `<canvas>` node id and sized from
//! its `width` and `height` attributes; a changed size starts a fresh bitmap.

use super::{FETCH_TIMEOUT, State, node, text};
use crate::canvas::{
    Brush, Canvas2D, CanvasFilterOp, Composite, EdgeMode, Font, FontVariantCaps, LineStyle, Paint, ParsedCanvasFont,
    Rgba, TextLayout, TextStyleOpts, TransferFunc,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use slop_html::NodeId;
use slop_image::Image;
use slop_js::{Runtime, Value};
use slop_net::RequestOptions;
use slop_svg::path::{Cap, FillRule, Join, Transform, pt};
use std::rc::Rc;

/// Parse a non-negative integer prefix after ASCII whitespace, returning
/// `default` when there are no leading digits (HTML 4.12.5). Zero-alloc.
#[inline]
fn parse_canvas_dim(v: &str, default: u32) -> u32 {
    let bytes = v.as_bytes();
    let mut i = 0;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | 0x0C | b'\r') {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'+' {
        i += 1;
    }
    let start = i;
    let mut n: u64 = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        n = n.saturating_mul(10).saturating_add((bytes[i] - b'0') as u64).min(u32::MAX as u64);
        i += 1;
    }
    if i == start { default } else { n as u32 }
}

/// The bitmap size a `<canvas>` asks for: its `width` and `height`
/// attributes as non-negative integers, else 300 x 150 (HTML 4.12.5).
pub(super) fn canvas_size(dom: &slop_html::Document, id: NodeId) -> (u32, u32) {
    let Some(el) = dom.element(id) else {
        return (300, 150);
    };
    let mut w = 300u32;
    let mut h = 150u32;
    let mut got_w = false;
    let mut got_h = false;
    for a in &el.attrs {
        if !got_w && a.name == "width" {
            w = parse_canvas_dim(&a.value, 300);
            got_w = true;
            if got_h {
                break;
            }
        } else if !got_h && a.name == "height" {
            h = parse_canvas_dim(&a.value, 150);
            got_h = true;
            if got_w {
                break;
            }
        }
    }
    (w, h)
}

/// Run `f` on the bitmap of canvas `id`, made (or made again, cleared) to
/// the size its attributes give. Skips DOM attribute scanning when `st.version`
/// has not changed since the last draw call on this canvas.
fn with_canvas<T>(st: &State, id: NodeId, f: impl FnOnce(&mut Canvas2D) -> T) -> T {
    let ver = st.version.get();
    let mut canvases = st.canvases.borrow_mut();
    if let Some(c) = canvases.get_mut(&id) {
        if c.dom_version == ver {
            return f(c);
        }
        let (w, h) = canvas_size(&st.dom.borrow(), id);
        if (c.image.width, c.image.height) != (w, h) && !(c.image.width == 0 && u64::from(w) * u64::from(h) > crate::canvas::MAX_PIXELS) {
            *c = Canvas2D::new(w, h);
        }
        c.dom_version = ver;
        return f(c);
    }
    let (w, h) = canvas_size(&st.dom.borrow(), id);
    let mut c = Canvas2D::new(w, h);
    c.dom_version = ver;
    let c = canvases.entry(id).or_insert(c);
    f(c)
}

#[inline(always)]
fn num(rt: &mut Runtime, args: &[Value], i: usize) -> f32 {
    match args.get(i) {
        Some(Value::Number(n)) => *n as f32,
        Some(v) => rt.to_number(v) as f32,
        None => f32::NAN,
    }
}

#[inline(always)]
fn num_f64(rt: &mut Runtime, args: &[Value], i: usize) -> f64 {
    match args.get(i) {
        Some(Value::Number(n)) => *n,
        Some(v) => rt.to_number(v),
        None => 0.0,
    }
}

/// Pass `v` as a `&str` to `f`, avoiding heap allocation for short ASCII `JsStr`s.
#[inline]
fn with_js_str<T>(rt: &mut Runtime, v: &Value, f: impl FnOnce(&str) -> T) -> T {
    if let Value::String(js) = v {
        let units = js.as_slice();
        if units.len() <= 256 && units.iter().all(|&u| u < 128) {
            let mut buf = [0u8; 256];
            for (dst, &u) in buf.iter_mut().zip(units) {
                *dst = u as u8;
            }
            if let Ok(s) = std::str::from_utf8(&buf[..units.len()]) {
                return f(s);
            }
        }
        return f(&js.to_rust_string());
    }
    let owned = rt.to_string(v);
    f(&owned)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
fn trim_css_ws(b: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = b.len();
    while s < e && matches!(b[s], b' ' | b'\t' | b'\n' | 0x0C | b'\r') {
        s += 1;
    }
    while e > s && matches!(b[e - 1], b' ' | b'\t' | b'\n' | 0x0C | b'\r') {
        e -= 1;
    }
    &b[s..e]
}

/// Fast path for `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb(r,g,b)`,
/// `rgba(r,g,b,a)`, and common CSS named colors without invoking `slop_css`.
fn parse_color_fast(s: &str) -> Option<Rgba> {
    const INV255: f32 = 1.0 / 255.0;
    let b = trim_css_ws(s.as_bytes());
    if b.is_empty() {
        return None;
    }
    if b[0] == b'#' {
        return match b.len() {
            7 => {
                let r = (hex_nibble(b[1])? << 4) | hex_nibble(b[2])?;
                let g = (hex_nibble(b[3])? << 4) | hex_nibble(b[4])?;
                let bl = (hex_nibble(b[5])? << 4) | hex_nibble(b[6])?;
                Some([r as f32 * INV255, g as f32 * INV255, bl as f32 * INV255, 1.0])
            }
            4 => {
                let r = hex_nibble(b[1])? * 17;
                let g = hex_nibble(b[2])? * 17;
                let bl = hex_nibble(b[3])? * 17;
                Some([r as f32 * INV255, g as f32 * INV255, bl as f32 * INV255, 1.0])
            }
            9 => {
                let r = (hex_nibble(b[1])? << 4) | hex_nibble(b[2])?;
                let g = (hex_nibble(b[3])? << 4) | hex_nibble(b[4])?;
                let bl = (hex_nibble(b[5])? << 4) | hex_nibble(b[6])?;
                let a = (hex_nibble(b[7])? << 4) | hex_nibble(b[8])?;
                Some([r as f32 * INV255, g as f32 * INV255, bl as f32 * INV255, a as f32 * INV255])
            }
            5 => {
                let r = hex_nibble(b[1])? * 17;
                let g = hex_nibble(b[2])? * 17;
                let bl = hex_nibble(b[3])? * 17;
                let a = hex_nibble(b[4])? * 17;
                Some([r as f32 * INV255, g as f32 * INV255, bl as f32 * INV255, a as f32 * INV255])
            }
            _ => None,
        };
    }
    if b.len() >= 10 && b[b.len() - 1] == b')' {
        let is_hsl = if b.len() > 4 && b[..4].eq_ignore_ascii_case(b"hsl(") {
            Some(&b[4..b.len() - 1])
        } else if b.len() > 5 && b[..5].eq_ignore_ascii_case(b"hsla(") {
            Some(&b[5..b.len() - 1])
        } else {
            None
        };
        if let Some(inner) = is_hsl {
            let mut parts = inner.split(|&c| c == b',');
            let p0 = trim_css_ws(parts.next()?);
            let p1 = trim_css_ws(parts.next()?);
            let p2 = trim_css_ws(parts.next()?);
            let p3 = parts.next().map(trim_css_ws);
            if parts.next().is_some() || !p1.ends_with(b"%") || !p2.ends_with(b"%") {
                return None;
            }
            let h_deg: f32 = if p0.ends_with(b".") { return None } else { std::str::from_utf8(p0).ok()?.parse().ok()? };
            let s_num = &p1[..p1.len() - 1];
            let l_num = &p2[..p2.len() - 1];
            if s_num.ends_with(b".") || l_num.ends_with(b".") {
                return None;
            }
            let s_pct: f32 = std::str::from_utf8(s_num).ok()?.parse().ok()?;
            let l_pct: f32 = std::str::from_utf8(l_num).ok()?.parse().ok()?;
            if !h_deg.is_finite() || !s_pct.is_finite() || !l_pct.is_finite() {
                return None;
            }
            let a = match p3 {
                None => 1.0f32,
                Some(pa) => {
                    if let Some(pct) = pa.strip_suffix(b"%") {
                        if pct.ends_with(b".") { return None; }
                        let v: f32 = std::str::from_utf8(pct).ok()?.parse().ok()?;
                        if !v.is_finite() { return None; }
                        (v * 0.01).clamp(0.0, 1.0)
                    } else {
                        if pa.ends_with(b".") { return None; }
                        let v: f32 = std::str::from_utf8(pa).ok()?.parse().ok()?;
                        if !v.is_finite() { return None; }
                        v.clamp(0.0, 1.0)
                    }
                }
            };
            let h = h_deg.rem_euclid(360.0) / 360.0;
            let s = (s_pct * 0.01).clamp(0.0, 1.0);
            let l = (l_pct * 0.01).clamp(0.0, 1.0);
            let (r, g, bl) = if s == 0.0 {
                (l, l, l)
            } else {
                let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
                let p = 2.0 * l - q;
                let hue2rgb = |mut t: f32| {
                    if t < 0.0 { t += 1.0; }
                    if t > 1.0 { t -= 1.0; }
                    if t < 1.0 / 6.0 { p + (q - p) * 6.0 * t }
                    else if t < 0.5 { q }
                    else if t < 2.0 / 3.0 { p + (q - p) * (2.0 / 3.0 - t) * 6.0 }
                    else { p }
                };
                (hue2rgb(h + 1.0 / 3.0), hue2rgb(h), hue2rgb(h - 1.0 / 3.0))
            };
            let q8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() * INV255;
            return Some([q8(r), q8(g), q8(bl), q8(a)]);
        }
        let inner = if b.len() > 4 && b[..4].eq_ignore_ascii_case(b"rgb(") {
            Some(&b[4..b.len() - 1])
        } else if b.len() > 5 && b[..5].eq_ignore_ascii_case(b"rgba(") {
            Some(&b[5..b.len() - 1])
        } else {
            None
        };
        if let Some(inner) = inner {
            let mut parts = inner.split(|&c| c == b',');
            let p0 = trim_css_ws(parts.next()?);
            let p1 = trim_css_ws(parts.next()?);
            let p2 = trim_css_ws(parts.next()?);
            let p3 = parts.next().map(trim_css_ws);
            if parts.next().is_some() {
                return None;
            }
            let parse_u8_clamped = |bs: &[u8]| -> Option<u8> {
                if bs.is_empty() {
                    return None;
                }
                let mut v: u32 = 0;
                for &c in bs {
                    if !c.is_ascii_digit() {
                        return None;
                    }
                    v = v.saturating_mul(10).saturating_add((c - b'0') as u32).min(255);
                }
                Some(v as u8)
            };
            let r = parse_u8_clamped(p0)?;
            let g = parse_u8_clamped(p1)?;
            let bl = parse_u8_clamped(p2)?;
            let a_u8 = match p3 {
                None => 255u8,
                Some(pa) => {
                    if pa.is_empty() || pa.ends_with(b".") {
                        return None;
                    }
                    // Fast integer decimal parser for common 0..1 alphas (e.g. `0`, `1`, `0.5`, `0.72`, `.5`).
                    let mut fast_alpha: Option<f32> = None;
                    if pa.len() <= 8 {
                        let mut dot = None;
                        let mut valid = true;
                        for (idx, &c) in pa.iter().enumerate() {
                            if c == b'.' {
                                if dot.is_some() {
                                    valid = false;
                                    break;
                                }
                                dot = Some(idx);
                            } else if !c.is_ascii_digit() {
                                valid = false;
                                break;
                            }
                        }
                        if valid {
                            let (int_b, frac_b) = match dot {
                                Some(d) => (&pa[..d], &pa[d + 1..]),
                                None => (pa, &[][..]),
                            };
                            if !int_b.is_empty() || !frac_b.is_empty() {
                                let mut iv: u32 = 0;
                                for &c in int_b {
                                    iv = iv.saturating_mul(10).saturating_add((c - b'0') as u32);
                                }
                                let mut fv: u32 = 0;
                                let mut scale: f32 = 1.0;
                                for &c in frac_b {
                                    fv = fv.saturating_mul(10).saturating_add((c - b'0') as u32);
                                    scale *= 10.0;
                                }
                                fast_alpha = Some(iv as f32 + fv as f32 / scale);
                            }
                        }
                    }
                    let af: f32 = match fast_alpha {
                        Some(v) => v,
                        None => {
                            if !pa.iter().all(|&c| c.is_ascii_digit() || c == b'.') {
                                return None;
                            }
                            std::str::from_utf8(pa).ok()?.parse().ok()?
                        }
                    };
                    if !af.is_finite() {
                        return None;
                    }
                    (af.clamp(0.0, 1.0) * 255.0).round() as u8
                }
            };
            return Some([r as f32 * INV255, g as f32 * INV255, bl as f32 * INV255, a_u8 as f32 * INV255]);
        }
    }
    // Common named CSS colors (exact CSS Color 4 values).
    if b.len() <= 11 && b.iter().all(|c| c.is_ascii_alphabetic()) {
        let mut lower = [0u8; 11];
        for (dst, &c) in lower.iter_mut().zip(b) {
            *dst = c.to_ascii_lowercase();
        }
        let rgb: [u8; 4] = match &lower[..b.len()] {
            b"black" => [0, 0, 0, 255],
            b"white" => [255, 255, 255, 255],
            b"red" => [255, 0, 0, 255],
            b"green" => [0, 128, 0, 255],
            b"blue" => [0, 0, 255, 255],
            b"transparent" => [0, 0, 0, 0],
            b"yellow" => [255, 255, 0, 255],
            b"cyan" | b"aqua" => [0, 255, 255, 255],
            b"magenta" | b"fuchsia" => [255, 0, 255, 255],
            b"gray" | b"grey" => [128, 128, 128, 255],
            b"silver" => [192, 192, 192, 255],
            b"orange" => [255, 165, 0, 255],
            b"lime" => [0, 255, 0, 255],
            b"navy" => [0, 0, 128, 255],
            b"teal" => [0, 128, 128, 255],
            b"purple" => [128, 0, 128, 255],
            b"maroon" => [128, 0, 0, 255],
            b"olive" => [128, 128, 0, 255],
            _ => return None,
        };
        return Some([rgb[0] as f32 * INV255, rgb[1] as f32 * INV255, rgb[2] as f32 * INV255, rgb[3] as f32 * INV255]);
    }
    None
}

/// Strict CSS Color 4 syntax guard for canvas colors before falling back to
/// `slop_style::values::parse_color`: rejects CSS-invalid trailing decimal
/// points (`1.`, `100.%`), unmatched `)`, trailing commas, mixing comma and
/// space/`/` syntax, and mixing `%` with `<number>` in legacy comma `rgb()`.
/// Note: CSS Syntax 3 §5.4.7 auto-closes open `(` at EOF, so `rgb(0, 255, 0`
/// is valid while `rgba(255, 0, 0, ` is rejected by the empty trailing part.
fn css_color_syntax_ok(s: &str) -> bool {
    let b = trim_css_ws(s.as_bytes());
    if b.is_empty() {
        return false;
    }
    let mut depth = 0i32;
    for (i, &c) in b.iter().enumerate() {
        if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
            if depth < 0 {
                return false;
            }
        } else if c == b'.' && i > 0 && b[i - 1].is_ascii_digit() {
            let next = b.get(i + 1).copied();
            if !next.is_some_and(|n| n.is_ascii_digit()) {
                return false;
            }
        }
    }
    // Validate top-level rgb()/rgba()/hsl()/hsla() separator & unit rules
    // (including EOF-auto-closed functions without a trailing `)`).
    let end = if b.last() == Some(&b')') { b.len() - 1 } else { b.len() };
    let (is_rgb, inner) = if b.len() > 4 && b[..4].eq_ignore_ascii_case(b"rgb(") {
        (true, Some(&b[4..end]))
    } else if b.len() > 5 && b[..5].eq_ignore_ascii_case(b"rgba(") {
        (true, Some(&b[5..end]))
    } else if b.len() > 4 && b[..4].eq_ignore_ascii_case(b"hsl(") {
        (false, Some(&b[4..end]))
    } else if b.len() > 5 && b[..5].eq_ignore_ascii_case(b"hsla(") {
        (false, Some(&b[5..end]))
    } else {
        (false, None)
    };
    if let Some(inner) = inner {
        let inner = trim_css_ws(inner);
        if inner.is_empty() {
            return false;
        }
        // Skip relative color syntax (`from ...`) and nested functions (`calc(...)`).
        if inner.len() >= 5 && inner[..4].eq_ignore_ascii_case(b"from") && inner[4].is_ascii_whitespace() {
            return true;
        }
        if inner.contains(&b'(') {
            return true;
        }
        let has_comma = inner.contains(&b',');
        let has_slash = inner.contains(&b'/');
        if has_comma {
            // Legacy comma syntax cannot mix with `/` or space-separated components.
            if has_slash {
                return false;
            }
            let parts: Vec<&[u8]> = inner.split(|&c| c == b',').map(trim_css_ws).collect();
            if parts.len() != 3 && parts.len() != 4 {
                return false;
            }
            for &p in &parts {
                if p.is_empty() || p.iter().any(|c| c.is_ascii_whitespace()) {
                    return false;
                }
                if !matches!(p[0], b'0'..=b'9' | b'+' | b'-' | b'.') {
                    return false;
                }
            }
            if is_rgb {
                let p0 = parts[0].ends_with(b"%");
                let p1 = parts[1].ends_with(b"%");
                let p2 = parts[2].ends_with(b"%");
                if !(p0 == p1 && p1 == p2) {
                    return false;
                }
            }
        } else {
            for tok in inner.split(|c: &u8| c.is_ascii_whitespace() || *c == b'/') {
                if tok.eq_ignore_ascii_case(b"nan")
                    || tok.eq_ignore_ascii_case(b"infinity")
                    || tok.eq_ignore_ascii_case(b"-infinity")
                    || tok.eq_ignore_ascii_case(b"+infinity")
                {
                    return false;
                }
            }
        }
    }
    true
}

/// A CSS colour as straight RGBA.
pub(super) fn parse_color(s: &str) -> Option<Rgba> {
    if let Some(c) = parse_color_fast(s) {
        return Some(c);
    }
    if !css_color_syntax_ok(s) {
        return None;
    }
    let decl = slop_css::parse_declarations(&format!("x: {s}")).pop()?;
    let c = match slop_style::values::parse_color(&decl.value)? {
        slop_style::values::ColorValue::Color(c) => c,
        slop_style::values::ColorValue::CurrentColor => slop_style::Color::rgb(0, 0, 0),
    };
    Some([c.r as f32 / 255.0, c.g as f32 / 255.0, c.b as f32 / 255.0, c.a as f32 / 255.0])
}

/// Precomputed shortest decimal alpha strings for every byte `0..=255`,
/// matching HTML Canvas 2D color serialization without per-call float formatting.
static ALPHA_STR: std::sync::LazyLock<[String; 256]> = std::sync::LazyLock::new(|| {
    std::array::from_fn(|a| {
        let a_u8 = a as u8;
        let alpha = (1..=4)
            .map(|d| format!("{:.*}", d, a_u8 as f32 / 255.0))
            .find(|s| s.parse::<f32>().is_ok_and(|v| (v * 255.0).round() as u8 == a_u8))
            .unwrap_or_default();
        if alpha.contains('.') {
            alpha.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            alpha
        }
    })
});

#[inline]
fn push_u8_ascii(buf: &mut [u8], pos: &mut usize, v: u8) {
    if v >= 100 {
        buf[*pos] = b'0' + (v / 100);
        *pos += 1;
        buf[*pos] = b'0' + ((v / 10) % 10);
        *pos += 1;
        buf[*pos] = b'0' + (v % 10);
        *pos += 1;
    } else if v >= 10 {
        buf[*pos] = b'0' + (v / 10);
        *pos += 1;
        buf[*pos] = b'0' + (v % 10);
        *pos += 1;
    } else {
        buf[*pos] = b'0' + v;
        *pos += 1;
    }
}

/// Format a colour directly into a stack buffer as `#rrggbb` when opaque,
/// else `rgba(r, g, b, a)`.
fn serialize_color_buf(c: Rgba, buf: &mut [u8; 32]) -> &str {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let [r, g, b, a] = c.map(|v| (v * 255.0).round() as u8);
    if a == 255 {
        buf[0] = b'#';
        buf[1] = HEX[(r >> 4) as usize];
        buf[2] = HEX[(r & 15) as usize];
        buf[3] = HEX[(g >> 4) as usize];
        buf[4] = HEX[(g & 15) as usize];
        buf[5] = HEX[(b >> 4) as usize];
        buf[6] = HEX[(b & 15) as usize];
        return std::str::from_utf8(&buf[..7]).unwrap();
    }
    let mut pos = 0usize;
    buf[..5].copy_from_slice(b"rgba(");
    pos += 5;
    push_u8_ascii(buf, &mut pos, r);
    buf[pos..pos + 2].copy_from_slice(b", ");
    pos += 2;
    push_u8_ascii(buf, &mut pos, g);
    buf[pos..pos + 2].copy_from_slice(b", ");
    pos += 2;
    push_u8_ascii(buf, &mut pos, b);
    buf[pos..pos + 2].copy_from_slice(b", ");
    pos += 2;
    let ab = ALPHA_STR[a as usize].as_bytes();
    buf[pos..pos + ab.len()].copy_from_slice(ab);
    pos += ab.len();
    buf[pos] = b')';
    pos += 1;
    std::str::from_utf8(&buf[..pos]).unwrap()
}

/// A colour serialized as canvas style getters return it: `#rrggbb` when
/// opaque, else `rgba(r, g, b, a)`.
#[cfg(test)]
fn serialize_color(c: Rgba) -> String {
    let mut buf = [0u8; 32];
    serialize_color_buf(c, &mut buf).to_owned()
}

#[inline]
fn pack_rgba(c: Rgba) -> u32 {
    let r = (c[0] * 255.0).round() as u32;
    let g = (c[1] * 255.0).round() as u32;
    let b = (c[2] * 255.0).round() as u32;
    let a = (c[3] * 255.0).round() as u32;
    (r << 24) | (g << 16) | (b << 8) | a
}

#[inline]
fn unpack_rgba(packed: u32) -> Rgba {
    const INV255: f32 = 1.0 / 255.0;
    [
        ((packed >> 24) & 0xFF) as f32 * INV255,
        ((packed >> 16) & 0xFF) as f32 * INV255,
        ((packed >> 8) & 0xFF) as f32 * INV255,
        (packed & 0xFF) as f32 * INV255,
    ]
}

/// Serialize color directly into a JS `Value::String`, avoiding any
/// intermediate `String` allocation for both `#rrggbb` and `rgba(...)`.
fn serialize_color_value(c: Rgba) -> Value {
    let mut buf = [0u8; 32];
    Value::str(serialize_color_buf(c, &mut buf))
}

thread_local! {
    static LAST_COLORS: std::cell::RefCell<([Option<(slop_js::JsStr, Option<Rgba>)>; 8], usize)> =
        const { std::cell::RefCell::new(([const { None }; 8], 0)) };
}

#[inline]
fn last_color_lookup(js: &slop_js::JsStr) -> Option<Option<Rgba>> {
    LAST_COLORS.with(|c| {
        let b = c.borrow();
        // Check from most-recently-inserted slot backwards so `fillStyle = ...; fillRect(...)`
        // hits on the very first pointer comparison.
        let head = b.1;
        for step in 1..=8 {
            let idx = head.wrapping_sub(step) & 7;
            if let Some((prev, col)) = &b.0[idx] {
                if prev.ptr_eq(js) {
                    return Some(*col);
                }
            }
        }
        None
    })
}

#[inline]
fn last_color_insert(js: slop_js::JsStr, col: Option<Rgba>) {
    LAST_COLORS.with(|c| {
        let mut b = c.borrow_mut();
        let slot = b.1 & 7;
        b.0[slot] = Some((js, col));
        b.1 = b.1.wrapping_add(1);
    });
}

thread_local! {
    static FONT_PARSE_CACHE: std::cell::RefCell<Vec<(String, Option<ParsedCanvasFont>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn parse_font_cached(s: &str) -> Option<ParsedCanvasFont> {
    FONT_PARSE_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if let Some(pos) = cache.iter().position(|(k, _)| k == s) {
            let res = cache[pos].1.clone();
            if pos > 0 {
                let entry = cache.remove(pos);
                cache.insert(0, entry);
            }
            return res;
        }
        let parsed = ParsedCanvasFont::parse(s);
        if cache.len() >= 16 {
            cache.pop();
        }
        cache.insert(0, (s.to_owned(), parsed.clone()));
        parsed
    })
}

fn parse_composite(rt: &mut Runtime, args: &[Value], i: usize) -> Composite {
    match args.get(i) {
        Some(v) => {
            if let Value::String(js) = v
                && js.eq_str("source-over")
            {
                return Composite::SourceOver;
            }
            with_js_str(rt, v, |s| Composite::parse(s).unwrap_or(Composite::SourceOver))
        }
        None => Composite::SourceOver,
    }
}

/// Fetch and decode an image for the page at `page`, returning the decoded
/// `Picture` and whether its server allowed the page to read it (CORS) when
/// it is cross-origin.
pub(super) fn fetch_picture_cors(client: &slop_net::Client, page: &slop_url::Url, url: &slop_url::Url) -> (Option<crate::view::Picture>, bool) {
    let mut options = RequestOptions::default().with_referrer(page).with_destination(slop_net::Destination::Image);
    options.timeout = Some(FETCH_TIMEOUT);
    // Cross-origin, ask as CORS does, so the answer says whether the
    // page may read the pixels.
    let origin = page.origin();
    let cross = url.origin() != origin && url.scheme() != "data";
    let request = slop_net::Request::new("GET", url);
    let request = if cross { request.with_header("Origin", &origin) } else { request };
    let response = client.request(&request.with_options(options)).ok();
    let final_cross = response.as_ref().is_some_and(|r| r.url.origin() != origin && r.url.scheme() != "data");
    let cors = (cross || final_cross) && response.as_ref().and_then(|r| r.headers.get("access-control-allow-origin")).map(str::trim).is_some_and(|a| a == "*" || a == origin);
    if final_cross && !cors {
        CROSS_ORIGIN_IMAGES.lock().unwrap().insert((origin, url.to_string()));
    }
    let pic = response
        .filter(|r| r.is_success() && r.body.len() <= 32 * 1024 * 1024)
        .and_then(|r| crate::view::Picture::decode(&r.body));
    (pic, cors)
}

/// Fetch and decode an image for the page at `page`, and whether its
/// server allowed the page to read it (CORS) when it is cross-origin.
pub(super) fn fetch_image(client: &slop_net::Client, page: &slop_url::Url, url: &slop_url::Url) -> (Option<Image>, bool) {
    let (pic, cors) = fetch_picture_cors(client, page, url);
    (pic.map(|p| std::sync::Arc::unwrap_or_clone(p.image)), cors)
}

static CROSS_ORIGIN_IMAGES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<(String, String)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
static SNAP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl State {
    /// An image to draw, from a canvas node id or an image URL (fetched and
    /// decoded once per page).
    pub(super) fn canvas_source(&self, rt: &mut Runtime, v: &Value) -> Option<Rc<Image>> {
        if let Some(id) = v.as_number() {
            let id = id as NodeId;
            if id >= self.dom.borrow().nodes.len() {
                return None;
            }
            if let Some(img) = super::webgl_js::snapshot_webgl(self, id) {
                return Some(Rc::new(img));
            }
            return Some(with_canvas(self, id, |c| c.snapshot_rc()));
        }
        let raw = rt.to_string(v);
        if raw.starts_with("canvas-snap://") {
            return self.canvas_images.borrow().get(&raw).cloned().flatten();
        }
        let url = self.resolve(&raw)?;
        let key = url.to_string();
        if let Some(cached) = self.canvas_images.borrow().get(&key) {
            return cached.clone();
        }
        let page = self.url.borrow().clone();
        let (pic, cors) = self.timed(&format_args!("image {url}"), || fetch_picture_cors(&self.client, &page, &url));
        if let Some(anim) = pic.as_ref().and_then(|p| p.animation.clone()) {
            self.canvas_animations.borrow_mut().insert(key.clone(), anim);
        }
        let image = pic.map(|p| Rc::new((*p.image).clone()));
        self.keep_image(key, image, cors)
    }

    /// Remember a decoded image (or that it failed) for `drawImage` and the
    /// `<img>` properties; `cors`: a cross-origin server allowed the page.
    pub(super) fn keep_image(&self, key: String, image: Option<Rc<Image>>, cors: bool) -> Option<Rc<Image>> {
        if cors {
            self.canvas_cors.borrow_mut().insert(key.clone());
        }
        let mut cache = self.canvas_images.borrow_mut();
        const MAX_CANVAS_IMAGE_BYTES: usize = 32 * 1024 * 1024;
        let incoming = image.as_ref().map_or(0, |img| img.rgba.len());
        let mut total: usize = cache.values().filter_map(|v| v.as_ref()).map(|img| img.rgba.len()).sum();
        if incoming <= MAX_CANVAS_IMAGE_BYTES {
            while (cache.len() >= 128 || total + incoming > MAX_CANVAS_IMAGE_BYTES) && !cache.is_empty() {
                let Some(evict_key) = cache.keys().next().cloned() else { break };
                self.canvas_animations.borrow_mut().remove(&evict_key);
                if let Some(Some(old)) = cache.remove(&evict_key) {
                    total = total.saturating_sub(old.rgba.len());
                }
            }
            cache.insert(key, image.clone());
        }
        image
    }

    /// A `fillStyle`/`strokeStyle` value: a packed RGBA number, a colour string, or a gradient or
    /// pattern object from the prelude (`_kind`, `_args`, `_stops`, `_source`, `_repeat`).
    fn canvas_paint(&self, rt: &mut Runtime, v: &Value) -> Option<Paint> {
        if let Value::Number(n) = v {
            return Some(Paint::Color(unpack_rgba(*n as u32)));
        }
        if !matches!(v, Value::Object(_)) {
            if let Value::String(js) = v {
                if let Some(col) = last_color_lookup(js) {
                    return col.map(Paint::Color);
                }
                let parsed = with_js_str(rt, v, parse_color);
                last_color_insert(js.clone(), parsed);
                return parsed.map(Paint::Color);
            }
            return with_js_str(rt, v, parse_color).map(Paint::Color);
        }
        let kind = rt.get(v, "_kind").ok().map(|k| rt.to_string(&k)).unwrap_or_default();
        if kind == "pattern" {
            let source = rt.get(v, "_source").ok()?;
            let image = self.canvas_source(rt, &source)?;
            let repeat = rt.get(v, "_repeat").ok().map(|r| rt.to_string(&r)).unwrap_or_default();
            let repeat = match repeat.as_str() {
                "repeat-x" => (true, false),
                "repeat-y" => (false, true),
                "no-repeat" => (false, false),
                _ => (true, true),
            };
            let to_image = match rt.get(v, "_transform") {
                Ok(t) if !t.is_nullish() => {
                    let mut m = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
                    let mut ok = true;
                    for (i, slot) in m.iter_mut().enumerate() {
                        match rt.get(&t, &i.to_string()).ok().and_then(|x| x.as_number()) {
                            Some(n) if n.is_finite() => *slot = n as f32,
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        let Some(inv) = Transform(m).invert() else {
                            // Non-invertible pattern transform paints nothing (HTML Canvas 2D).
                            return Some(Paint::Color([0.0, 0.0, 0.0, 0.0]));
                        };
                        inv
                    } else {
                        Transform::IDENTITY
                    }
                }
                _ => Transform::IDENTITY,
            };
            return Some(Paint::Image { image, to_image, repeat, smooth: false, clamp: None });
        }
        let args = rt.get(v, "_args").ok()?;
        let args: Vec<f32> = rt.array_to_vec(&args).ok()?.iter().map(|a| rt.to_number(a) as f32).collect();
        let stops = rt.get(v, "_stops").ok()?;
        let stops = rt.array_to_vec(&stops).ok()?;
        let mut parsed: Vec<(f32, Rgba)> = stops.chunks(2).filter_map(|s| Some((rt.to_number(&s[0]) as f32, parse_color(&rt.to_string(s.get(1)?))?))).collect();
        parsed.sort_by(|a, b| a.0.total_cmp(&b.0));
        let a = |i: usize| args.get(i).copied().unwrap_or(0.0);
        Some(match kind.as_str() {
            "linear" => Paint::Linear { from: pt(a(0), a(1)), to: pt(a(2), a(3)), stops: parsed },
            "radial" => Paint::Radial { c0: pt(a(0), a(1)), r0: a(2), c1: pt(a(3), a(4)), r1: a(5), stops: parsed },
            "conic" => Paint::Conic { center: pt(a(1), a(2)), angle: a(0), stops: parsed },
            _ => return None,
        })
    }

    /// paint, globalAlpha, globalCompositeOperation at `args[i..]`.
    fn canvas_brush(&self, rt: &mut Runtime, args: &[Value], i: usize) -> Option<Brush> {
        let paint = self.canvas_paint(rt, args.get(i)?)?;
        let alpha = num(rt, args, i + 1);
        let op = parse_composite(rt, args, i + 2);
        Some(Brush { paint, alpha: if alpha.is_finite() { alpha.clamp(0.0, 1.0) } else { 1.0 }, op })
    }
}

/// [lineWidth, lineCap, lineJoin, miterLimit, dash array, lineDashOffset] or bare lineWidth number.
fn line_style(rt: &mut Runtime, v: Option<&Value>) -> LineStyle {
    if let Some(Value::Number(w)) = v {
        let width = *w as f32;
        return LineStyle {
            width: if width > 0.0 && width.is_finite() { width } else { 1.0 },
            ..LineStyle::default()
        };
    }
    let Some(v) = v.filter(|v| matches!(v, Value::Object(_))) else { return LineStyle::default() };
    let val_num = |rt: &mut Runtime, val: Option<Value>| -> f32 {
        match val {
            Some(Value::Number(n)) => n as f32,
            Some(v) => rt.to_number(&v) as f32,
            None => f32::NAN,
        }
    };
    let (v0, v1, v2, v3, v4, v5) = if let (Some(a0), Some(a1), Some(a2), Some(a3), Some(a4), Some(a5)) = (
        rt.fast_array_get(v, 0),
        rt.fast_array_get(v, 1),
        rt.fast_array_get(v, 2),
        rt.fast_array_get(v, 3),
        rt.fast_array_get(v, 4),
        rt.fast_array_get(v, 5),
    ) {
        (Some(a0), Some(a1), Some(a2), Some(a3), Some(a4), Some(a5))
    } else {
        let items = rt.array_to_vec(v).unwrap_or_default();
        (items.first().cloned(), items.get(1).cloned(), items.get(2).cloned(), items.get(3).cloned(), items.get(4).cloned(), items.get(5).cloned())
    };
    let width = val_num(rt, v0);
    let cap = match v1 {
        Some(Value::String(ref js)) => {
            if js.eq_str("butt") {
                Cap::Butt
            } else if js.eq_str("round") {
                Cap::Round
            } else if js.eq_str("square") {
                Cap::Square
            } else {
                Cap::Butt
            }
        }
        Some(ref v) => match rt.to_string(v).as_str() {
            "round" => Cap::Round,
            "square" => Cap::Square,
            _ => Cap::Butt,
        },
        None => Cap::Butt,
    };
    let join = match v2 {
        Some(Value::String(ref js)) => {
            if js.eq_str("miter") {
                Join::Miter
            } else if js.eq_str("round") {
                Join::Round
            } else if js.eq_str("bevel") {
                Join::Bevel
            } else {
                Join::Miter
            }
        }
        Some(ref v) => match rt.to_string(v).as_str() {
            "round" => Join::Round,
            "bevel" => Join::Bevel,
            _ => Join::Miter,
        },
        None => Join::Miter,
    };
    let miter = val_num(rt, v3);
    let dash = match v4 {
        Some(ref d) => {
            if rt.fast_array_get(d, 0).is_none()
                && rt.get(d, "length").ok().and_then(|v| v.as_number()).unwrap_or(0.0) == 0.0
            {
                Vec::new()
            } else {
                let mut out = Vec::new();
                let mut idx = 0;
                while let Some(el) = rt.fast_array_get(d, idx) {
                    let n = match el {
                        Value::Number(n) => n as f32,
                        other => rt.to_number(&other) as f32,
                    };
                    out.push(n);
                    idx += 1;
                }
                if out.is_empty() {
                    rt.array_to_vec(d).unwrap_or_default().iter().map(|x| rt.to_number(x) as f32).collect()
                } else {
                    out
                }
            }
        }
        None => Vec::new(),
    };
    let offset = val_num(rt, v5);
    LineStyle {
        width: if width > 0.0 && width.is_finite() { width } else { 1.0 },
        cap,
        join,
        miter_limit: if miter > 0.0 && miter.is_finite() { miter } else { 10.0 },
        dash,
        dash_offset: if offset.is_finite() { offset } else { 0.0 },
    }
}

fn fill_rule(rt: &mut Runtime, args: &[Value], i: usize) -> FillRule {
    match args.get(i) {
        Some(Value::String(js)) => {
            if js.eq_str("evenodd") { FillRule::EvenOdd } else { FillRule::NonZero }
        }
        Some(v) => {
            if rt.to_string(v) == "evenodd" { FillRule::EvenOdd } else { FillRule::NonZero }
        }
        None => FillRule::NonZero,
    }
}

type FilterRegistry = Rc<RefCell<HashMap<u64, Vec<CanvasFilterOp>>>>;

fn to_finite_f32(rt: &mut Runtime, v: &Value, msg: &str) -> Result<f32, Value> {
    if matches!(v, Value::Undefined) {
        return Err(rt.throw_type_error(msg));
    }
    let n = rt.to_number(v) as f32;
    if !n.is_finite() {
        return Err(rt.throw_type_error(msg));
    }
    Ok(n)
}

fn parse_std_deviation_strict(rt: &mut Runtime, v: &Value) -> Result<(f32, f32), Value> {
    if matches!(v, Value::Undefined) {
        return Err(rt.throw_type_error("Invalid stdDeviation value"));
    }
    if rt.is_array_value(v) {
        let arr = rt.array_to_vec(v).map_err(|e| e.value)?;
        match arr.len() {
            1 => {
                let s = to_finite_f32(rt, &arr[0], "Invalid stdDeviation value")?;
                if s < 0.0 {
                    return Err(rt.throw_type_error("Invalid stdDeviation value"));
                }
                Ok((s, s))
            }
            2 => {
                let sx = to_finite_f32(rt, &arr[0], "Invalid stdDeviation value")?;
                let sy = to_finite_f32(rt, &arr[1], "Invalid stdDeviation value")?;
                if sx < 0.0 || sy < 0.0 {
                    return Err(rt.throw_type_error("Invalid stdDeviation value"));
                }
                Ok((sx, sy))
            }
            _ => Err(rt.throw_type_error("stdDeviation array must have 1 or 2 elements")),
        }
    } else {
        let s = to_finite_f32(rt, v, "Invalid stdDeviation value")?;
        if s < 0.0 {
            return Err(rt.throw_type_error("Invalid stdDeviation value"));
        }
        Ok((s, s))
    }
}

fn parse_std_deviation_drop_shadow(rt: &mut Runtime, v: &Value) -> Result<(f32, f32), Value> {
    if matches!(v, Value::Undefined) {
        return Err(rt.throw_type_error("Invalid stdDeviation value"));
    }
    if rt.is_array_value(v) {
        let arr = rt.array_to_vec(v).map_err(|e| e.value)?;
        match arr.len() {
            0 => Ok((0.0, 0.0)),
            1 => {
                let s = to_finite_f32(rt, &arr[0], "Invalid stdDeviation value")?;
                let s = s.max(0.0);
                Ok((s, s))
            }
            2 => {
                let sx = to_finite_f32(rt, &arr[0], "Invalid stdDeviation value")?.max(0.0);
                let sy = to_finite_f32(rt, &arr[1], "Invalid stdDeviation value")?.max(0.0);
                Ok((sx, sy))
            }
            _ => Err(rt.throw_type_error("stdDeviation array must have 1 or 2 elements")),
        }
    } else {
        let s = to_finite_f32(rt, v, "Invalid stdDeviation value")?.max(0.0);
        Ok((s, s))
    }
}

fn parse_transfer_func(rt: &mut Runtime, obj: &Value, key: &str) -> Result<TransferFunc, Value> {
    if !rt.has(obj, key) {
        return Ok(TransferFunc::Identity);
    }
    let fv = rt.get(obj, key).map_err(|e| e.value)?;
    if matches!(fv, Value::Undefined) {
        return Ok(TransferFunc::Identity);
    }
    if !matches!(fv, Value::Object(_)) {
        return Err(rt.throw_type_error("componentTransfer function must be an object"));
    }
    let kind = if rt.has(&fv, "type") {
        let tv = rt.get(&fv, "type").map_err(|e| e.value)?;
        if matches!(tv, Value::Undefined) {
            "identity".to_owned()
        } else {
            rt.to_string(&tv)
        }
    } else {
        "identity".to_owned()
    };
    match kind.as_str() {
        "identity" => Ok(TransferFunc::Identity),
        "table" | "discrete" => {
            let mut vals = Vec::new();
            if rt.has(&fv, "tableValues") {
                let tv = rt.get(&fv, "tableValues").map_err(|e| e.value)?;
                if !matches!(tv, Value::Undefined) {
                    if !matches!(tv, Value::Object(_)) {
                        return Err(rt.throw_type_error("tableValues must be a sequence of numbers"));
                    }
                    let arr = rt.array_to_vec(&tv).map_err(|e| e.value)?;
                    vals.reserve(arr.len());
                    for item in &arr {
                        vals.push(to_finite_f32(rt, item, "tableValues must contain finite numbers")?);
                    }
                }
            }
            Ok(if kind == "table" { TransferFunc::Table(vals) } else { TransferFunc::Discrete(vals) })
        }
        "linear" => {
            let slope = if rt.has(&fv, "slope") {
                let v = rt.get(&fv, "slope").map_err(|e| e.value)?;
                if matches!(v, Value::Undefined) { 1.0 } else { to_finite_f32(rt, &v, "Invalid slope")? }
            } else {
                1.0
            };
            let intercept = if rt.has(&fv, "intercept") {
                let v = rt.get(&fv, "intercept").map_err(|e| e.value)?;
                if matches!(v, Value::Undefined) { 0.0 } else { to_finite_f32(rt, &v, "Invalid intercept")? }
            } else {
                0.0
            };
            Ok(TransferFunc::Linear { slope, intercept })
        }
        "gamma" => {
            let amplitude = if rt.has(&fv, "amplitude") {
                let v = rt.get(&fv, "amplitude").map_err(|e| e.value)?;
                if matches!(v, Value::Undefined) { 1.0 } else { to_finite_f32(rt, &v, "Invalid amplitude")? }
            } else {
                1.0
            };
            let exponent = if rt.has(&fv, "exponent") {
                let v = rt.get(&fv, "exponent").map_err(|e| e.value)?;
                if matches!(v, Value::Undefined) { 1.0 } else { to_finite_f32(rt, &v, "Invalid exponent")? }
            } else {
                1.0
            };
            let offset = if rt.has(&fv, "offset") {
                let v = rt.get(&fv, "offset").map_err(|e| e.value)?;
                if matches!(v, Value::Undefined) { 0.0 } else { to_finite_f32(rt, &v, "Invalid offset")? }
            } else {
                0.0
            };
            Ok(TransferFunc::Gamma { amplitude, exponent, offset })
        }
        _ => Err(rt.throw_type_error("Invalid componentTransfer function type")),
    }
}

fn parse_filter_dict(rt: &mut Runtime, obj: &Value) -> Result<Option<CanvasFilterOp>, Value> {
    if !matches!(obj, Value::Object(_)) {
        return Err(rt.throw_type_error("Filter primitive must be an object"));
    }
    let name_val = rt.get(obj, "name").map_err(|e| e.value)?;
    if name_val.is_nullish() {
        return Ok(None);
    }
    let name = rt.to_string(&name_val);
    match name.as_str() {
        "gaussianBlur" => {
            if !rt.has(obj, "stdDeviation") {
                return Err(rt.throw_type_error("gaussianBlur requires stdDeviation"));
            }
            let sd = rt.get(obj, "stdDeviation").map_err(|e| e.value)?;
            let (sx, sy) = parse_std_deviation_strict(rt, &sd)?;
            Ok(Some(CanvasFilterOp::BlurXY(sx, sy)))
        }
        "dropShadow" => {
            let dx = if rt.has(obj, "dx") {
                let v = rt.get(obj, "dx").map_err(|e| e.value)?;
                to_finite_f32(rt, &v, "Invalid dropShadow dx")?
            } else {
                2.0
            };
            let dy = if rt.has(obj, "dy") {
                let v = rt.get(obj, "dy").map_err(|e| e.value)?;
                to_finite_f32(rt, &v, "Invalid dropShadow dy")?
            } else {
                2.0
            };
            let (sx, sy) = if rt.has(obj, "stdDeviation") {
                let sd_v = rt.get(obj, "stdDeviation").map_err(|e| e.value)?;
                parse_std_deviation_drop_shadow(rt, &sd_v)?
            } else {
                (2.0, 2.0)
            };
            let mut col = if rt.has(obj, "floodColor") {
                let fc_v = rt.get(obj, "floodColor").map_err(|e| e.value)?;
                if !matches!(fc_v, Value::String(_)) {
                    return Err(rt.throw_type_error("Invalid dropShadow floodColor"));
                }
                let s = rt.to_string(&fc_v);
                parse_color(&s).ok_or_else(|| rt.throw_type_error("Invalid dropShadow floodColor"))?
            } else {
                [0.0, 0.0, 0.0, 1.0]
            };
            if rt.has(obj, "floodOpacity") {
                let fo_v = rt.get(obj, "floodOpacity").map_err(|e| e.value)?;
                let fo = to_finite_f32(rt, &fo_v, "Invalid floodOpacity")?;
                col[3] *= fo.clamp(0.0, 1.0);
            }
            Ok(Some(CanvasFilterOp::DropShadow { dx, dy, blur_x: sx, blur_y: sy, color: Some(col) }))
        }
        "colorMatrix" => {
            let kind = if rt.has(obj, "type") {
                let tv = rt.get(obj, "type").map_err(|e| e.value)?;
                if matches!(tv, Value::Undefined) { "matrix".to_owned() } else { rt.to_string(&tv) }
            } else {
                "matrix".to_owned()
            };
            match kind.as_str() {
                "luminanceToAlpha" => Ok(Some(CanvasFilterOp::ColorMatrix([
                    0.0, 0.0, 0.0, 0.0, 0.0,
                    0.0, 0.0, 0.0, 0.0, 0.0,
                    0.0, 0.0, 0.0, 0.0, 0.0,
                    0.2125, 0.7154, 0.0721, 0.0, 0.0,
                ]))),
                "saturate" => {
                    let s = if rt.has(obj, "values") {
                        let v = rt.get(obj, "values").map_err(|e| e.value)?;
                        to_finite_f32(rt, &v, "Invalid colorMatrix saturate value")?
                    } else {
                        1.0
                    };
                    Ok(Some(CanvasFilterOp::Saturate(s)))
                }
                "hueRotate" => {
                    let deg = if rt.has(obj, "values") {
                        let v = rt.get(obj, "values").map_err(|e| e.value)?;
                        to_finite_f32(rt, &v, "Invalid colorMatrix hueRotate value")?
                    } else {
                        0.0
                    };
                    Ok(Some(CanvasFilterOp::HueRotate(deg)))
                }
                "matrix" => {
                    let values_v = rt.get(obj, "values").map_err(|e| e.value)?;
                    if !matches!(values_v, Value::Object(_)) {
                        return Err(rt.throw_type_error("colorMatrix values must be a sequence of 20 numbers"));
                    }
                    let arr = rt.array_to_vec(&values_v).map_err(|e| e.value)?;
                    if arr.len() != 20 {
                        return Err(rt.throw_type_error("colorMatrix values must contain exactly 20 numbers"));
                    }
                    let mut m = [0.0f32; 20];
                    for (i, v) in arr.iter().enumerate() {
                        m[i] = to_finite_f32(rt, v, "colorMatrix values must be finite numbers")?;
                    }
                    Ok(Some(CanvasFilterOp::ColorMatrix(m)))
                }
                _ => Err(rt.throw_type_error("Invalid colorMatrix type")),
            }
        }
        "componentTransfer" => {
            let r = parse_transfer_func(rt, obj, "funcR")?;
            let g = parse_transfer_func(rt, obj, "funcG")?;
            let b = parse_transfer_func(rt, obj, "funcB")?;
            let a = parse_transfer_func(rt, obj, "funcA")?;
            Ok(Some(CanvasFilterOp::ComponentTransfer { r, g, b, a }))
        }
        "convolveMatrix" => {
            if !rt.has(obj, "kernelMatrix") {
                return Err(rt.throw_type_error("convolveMatrix requires kernelMatrix"));
            }
            let km_v = rt.get(obj, "kernelMatrix").map_err(|e| e.value)?;
            if !rt.is_array_value(&km_v) {
                return Err(rt.throw_type_error("kernelMatrix must be a 2D array of numbers"));
            }
            let rows = rt.array_to_vec(&km_v).map_err(|e| e.value)?;
            if rows.is_empty() {
                return Err(rt.throw_type_error("kernelMatrix must not be empty"));
            }
            let mut width: Option<usize> = None;
            let mut kernel = Vec::new();
            for row_v in &rows {
                if !rt.is_array_value(row_v) {
                    return Err(rt.throw_type_error("kernelMatrix rows must be arrays"));
                }
                let row = rt.array_to_vec(row_v).map_err(|e| e.value)?;
                match width {
                    None => width = Some(row.len()),
                    Some(w) if w != row.len() => {
                        return Err(rt.throw_type_error("kernelMatrix rows must have equal length"));
                    }
                    _ => {}
                }
                for item in &row {
                    kernel.push(to_finite_f32(rt, item, "kernelMatrix entries must be finite numbers")?);
                }
            }
            let kw = width.unwrap_or(0);
            let kh = rows.len();
            if kw == 0 && kh > 1 {
                return Err(rt.throw_type_error("kernelMatrix rows must not be empty"));
            }
            let divisor = if rt.has(obj, "divisor") {
                let dv = rt.get(obj, "divisor").map_err(|e| e.value)?;
                let d = to_finite_f32(rt, &dv, "Invalid convolveMatrix divisor")?;
                if d == 0.0 {
                    return Err(rt.throw_type_error("convolveMatrix divisor must be non-zero"));
                }
                d
            } else {
                let sum: f32 = kernel.iter().sum();
                if sum == 0.0 { 1.0 } else { sum }
            };
            let bias = if rt.has(obj, "bias") {
                let bv = rt.get(obj, "bias").map_err(|e| e.value)?;
                to_finite_f32(rt, &bv, "Invalid convolveMatrix bias")?
            } else {
                0.0
            };
            let target_x = if rt.has(obj, "targetX") {
                let tv = rt.get(obj, "targetX").map_err(|e| e.value)?;
                let n = to_finite_f32(rt, &tv, "Invalid convolveMatrix targetX")? as i64;
                if n < 0 || (n as usize) >= kw.max(1) {
                    return Err(rt.throw_type_error("convolveMatrix targetX out of range"));
                }
                n as usize
            } else {
                kw / 2
            };
            let target_y = if rt.has(obj, "targetY") {
                let tv = rt.get(obj, "targetY").map_err(|e| e.value)?;
                let n = to_finite_f32(rt, &tv, "Invalid convolveMatrix targetY")? as i64;
                if n < 0 || (n as usize) >= kh.max(1) {
                    return Err(rt.throw_type_error("convolveMatrix targetY out of range"));
                }
                n as usize
            } else {
                kh / 2
            };
            let edge_mode = if rt.has(obj, "edgeMode") {
                let ev = rt.get(obj, "edgeMode").map_err(|e| e.value)?;
                if !matches!(ev, Value::String(_)) {
                    return Err(rt.throw_type_error("Invalid convolveMatrix edgeMode"));
                }
                match rt.to_string(&ev).as_str() {
                    "duplicate" => EdgeMode::Duplicate,
                    "wrap" => EdgeMode::Wrap,
                    "none" => EdgeMode::None,
                    _ => return Err(rt.throw_type_error("Invalid convolveMatrix edgeMode")),
                }
            } else {
                EdgeMode::Duplicate
            };
            let preserve_alpha = if rt.has(obj, "preserveAlpha") {
                let pv = rt.get(obj, "preserveAlpha").map_err(|e| e.value)?;
                rt.to_bool(&pv)
            } else {
                false
            };
            Ok(Some(CanvasFilterOp::ConvolveMatrix {
                kernel,
                width: kw,
                height: kh,
                divisor,
                bias,
                target_x,
                target_y,
                edge_mode,
                preserve_alpha,
            }))
        }
        "turbulence" => {
            let (base_freq_x, base_freq_y) = if rt.has(obj, "baseFrequency") {
                let bv = rt.get(obj, "baseFrequency").map_err(|e| e.value)?;
                if matches!(bv, Value::Undefined) {
                    return Err(rt.throw_type_error("Invalid turbulence baseFrequency"));
                }
                if rt.is_array_value(&bv) {
                    let arr = rt.array_to_vec(&bv).map_err(|e| e.value)?;
                    match arr.len() {
                        0 => (0.0, 0.0),
                        1 => {
                            let f = to_finite_f32(rt, &arr[0], "Invalid turbulence baseFrequency")?;
                            if f < 0.0 {
                                return Err(rt.throw_type_error("Invalid turbulence baseFrequency"));
                            }
                            (f, f)
                        }
                        2 => {
                            let fx = to_finite_f32(rt, &arr[0], "Invalid turbulence baseFrequency")?;
                            let fy = to_finite_f32(rt, &arr[1], "Invalid turbulence baseFrequency")?;
                            if fx < 0.0 || fy < 0.0 {
                                return Err(rt.throw_type_error("Invalid turbulence baseFrequency"));
                            }
                            (fx, fy)
                        }
                        _ => return Err(rt.throw_type_error("Invalid turbulence baseFrequency")),
                    }
                } else {
                    let f = to_finite_f32(rt, &bv, "Invalid turbulence baseFrequency")?;
                    if f < 0.0 {
                        return Err(rt.throw_type_error("Invalid turbulence baseFrequency"));
                    }
                    (f, f)
                }
            } else {
                (0.0, 0.0)
            };
            let num_octaves = if rt.has(obj, "numOctaves") {
                let nv = rt.get(obj, "numOctaves").map_err(|e| e.value)?;
                let n = to_finite_f32(rt, &nv, "Invalid turbulence numOctaves")?;
                if n < 0.0 {
                    return Err(rt.throw_type_error("Invalid turbulence numOctaves"));
                }
                n as i32
            } else {
                1
            };
            let seed = if rt.has(obj, "seed") {
                let sv = rt.get(obj, "seed").map_err(|e| e.value)?;
                to_finite_f32(rt, &sv, "Invalid turbulence seed")?
            } else {
                0.0
            };
            let stitch_tiles = if rt.has(obj, "stitchTiles") {
                let st_v = rt.get(obj, "stitchTiles").map_err(|e| e.value)?;
                if !matches!(st_v, Value::String(_)) {
                    return Err(rt.throw_type_error("Invalid turbulence stitchTiles"));
                }
                match rt.to_string(&st_v).as_str() {
                    "stitch" => true,
                    "noStitch" => false,
                    _ => return Err(rt.throw_type_error("Invalid turbulence stitchTiles")),
                }
            } else {
                false
            };
            let fractal_noise = if rt.has(obj, "type") {
                let tv = rt.get(obj, "type").map_err(|e| e.value)?;
                if !matches!(tv, Value::String(_)) {
                    return Err(rt.throw_type_error("Invalid turbulence type"));
                }
                match rt.to_string(&tv).as_str() {
                    "fractalNoise" => true,
                    "turbulence" => false,
                    _ => return Err(rt.throw_type_error("Invalid turbulence type")),
                }
            } else {
                false
            };
            Ok(Some(CanvasFilterOp::Turbulence {
                base_freq_x,
                base_freq_y,
                num_octaves,
                seed,
                stitch_tiles,
                fractal_noise,
            }))
        }
        _ => Ok(None),
    }
}

fn lookup_canvas_filter_obj(rt: &mut Runtime, v: &Value, registry: &FilterRegistry) -> Option<Vec<CanvasFilterOp>> {
    if !matches!(v, Value::Object(_)) {
        return None;
    }
    let id = rt.get(v, "_filterId").ok()?.as_number()? as u64;
    registry.borrow().get(&id).cloned()
}

fn parse_filter_input(rt: &mut Runtime, v: &Value, registry: &FilterRegistry) -> Result<Vec<CanvasFilterOp>, Value> {
    if v.is_nullish() {
        return Ok(Vec::new());
    }
    if let Some(ops) = lookup_canvas_filter_obj(rt, v, registry) {
        return Ok(ops);
    }
    if matches!(v, Value::Object(_)) {
        if rt.is_array_value(v) {
            let items = rt.array_to_vec(v).map_err(|e| e.value)?;
            let mut ops = Vec::with_capacity(items.len());
            for item in &items {
                if let Some(sub) = lookup_canvas_filter_obj(rt, item, registry) {
                    ops.extend(sub);
                } else if matches!(item, Value::Object(_)) {
                    if let Some(op) = parse_filter_dict(rt, item)? {
                        ops.push(op);
                    }
                } else {
                    let s = rt.to_string(item);
                    if let Some(parsed) = crate::canvas::parse_canvas_filter(&s, parse_color) {
                        ops.extend(parsed);
                    }
                }
            }
            return Ok(ops);
        }
        if let Some(op) = parse_filter_dict(rt, v)? {
            return Ok(vec![op]);
        }
        return Ok(Vec::new());
    }
    Ok(with_js_str(rt, v, |s| crate::canvas::parse_canvas_filter(s, parse_color)).unwrap_or_default())
}

/// Parse `beginLayer(options)` per WebIDL dictionary conversion and Canvas 2D
/// Filter primitives / CSS filter strings.
fn parse_layer_options(rt: &mut Runtime, options: Option<&Value>, registry: &FilterRegistry) -> Result<Vec<CanvasFilterOp>, Value> {
    let Some(opt) = options else { return Ok(Vec::new()) };
    if opt.is_nullish() {
        return Ok(Vec::new());
    }
    if !matches!(opt, Value::Object(_)) {
        return Err(rt.throw_type_error("Failed to execute 'beginLayer': parameter 1 is not of type 'BeginLayerOptions'."));
    }
    let filter = rt.get(opt, "filter").map_err(|e| e.value)?;
    parse_filter_input(rt, &filter, registry)
}

fn lang_disables_fi_ligature(lang: &str) -> bool {
    let primary = lang.trim().split(|c| c == '-' || c == '_').next().unwrap_or("");
    primary.eq_ignore_ascii_case("tr") || primary.eq_ignore_ascii_case("az")
}

const CANVAS_PROTO_PATCH_JS: &str = r#"(function(canvasNative) {
  if (typeof CanvasRenderingContext2D !== 'function') return;
  const proto = CanvasRenderingContext2D.prototype;
  if (proto.__slopCanvasPatched) return;
  proto.__slopCanvasPatched = true;

  // 1. globalCompositeOperation: include 'clear' alongside all 26 standard modes.
  const gcoOps = new Set([
    'clear', 'source-over', 'source-in', 'source-out', 'source-atop',
    'destination-over', 'destination-in', 'destination-out', 'destination-atop',
    'lighter', 'copy', 'xor', 'multiply', 'screen', 'overlay', 'darken', 'lighten',
    'color-dodge', 'color-burn', 'hard-light', 'soft-light', 'difference', 'exclusion',
    'hue', 'saturation', 'color', 'luminosity'
  ]);
  Object.defineProperty(proto, 'globalCompositeOperation', {
    get() { return this._s.globalCompositeOperation; },
    set(v) {
      const s = String(v);
      if (gcoOps.has(s)) this._s.globalCompositeOperation = s;
    },
    configurable: true, enumerable: true,
  });

  // 2. lang property + DOM inheritance.
  Object.defineProperty(proto, 'lang', {
    get() { return this._s.lang; },
    set(v) { this._s.lang = String(v); },
    configurable: true, enumerable: true,
  });
  proto._resolvedLang = function _resolvedLang() {
    const l = this._s.lang;
    if (l !== 'inherit') return l || '';
    const v = canvasNative.domVersion();
    if (this._langVer === v) return this._langVal;
    const el = this._canvasEl || this.canvas;
    let res = '';
    if (el && el.closest) {
      const langEl = el.closest('[lang]');
      if (langEl) res = langEl.getAttribute('lang') || '';
    }
    this._langVer = v;
    this._langVal = res;
    return res;
  };

  // 3. filter property (CanvasFilter object + CSS filter string).
  Object.defineProperty(proto, 'filter', {
    get() { return this._s.filter; },
    set(v) {
      if (typeof CanvasFilter === 'function' && v instanceof CanvasFilter) {
        this._s.filter = v;
        this._filterKey = true;
        return;
      }
      if (v === null || v === undefined) return;
      const s = String(v);
      if (canvasNative.validateFilter(s)) {
        if (this._s.filter !== s) this._filterKey = true;
        this._s.filter = s;
      }
    },
    configurable: true, enumerable: true,
  });

  // 4. font property syncing small-caps.
  const SMALL_CAPS_RE = /\bsmall-caps\b/i;
  const fontDesc = Object.getOwnPropertyDescriptor(proto, 'font');
  if (fontDesc && fontDesc.set) {
    const origFontSet = fontDesc.set;
    Object.defineProperty(proto, 'font', {
      get: fontDesc.get,
      set(v) {
        const before = this._s.font;
        origFontSet.call(this, v);
        const cur = this._s.font;
        if (cur !== before || String(v).trim() === before) {
          this._s.fontVariantCaps = (cur.indexOf('small') >= 0 || cur.indexOf('SMALL') >= 0) && SMALL_CAPS_RE.test(cur) ? 'small-caps' : 'normal';
        }
      },
      configurable: true, enumerable: true,
    });
  }

  // 5. direction inheritance + text/measureText/shapeText.
  proto._resolvedDir = function _resolvedDir() {
    let dir = this._s.direction;
    if (dir === 'inherit') {
      const v = canvasNative.domVersion();
      if (this._dirVer === v) return this._dirVal;
      const el = this._canvasEl || this.canvas;
      let res = '';
      const dirEl = el && el.closest ? el.closest('[dir]') : null;
      if (dirEl) {
        const attr = (dirEl.getAttribute('dir') || '').toLowerCase();
        if (attr === 'rtl' || attr === 'ltr') res = attr;
      }
      if (!res && el && el.isConnected && typeof getComputedStyle === 'function') {
        const cd = getComputedStyle(el).direction;
        if (cd === 'rtl' || cd === 'ltr') res = cd;
      }
      if (!res) res = 'ltr';
      this._dirVer = v;
      this._dirVal = res;
      return res;
    }
    return dir;
  };
  proto._text = function _text(text, x, y, maxWidth, style, line) {
    const s = this._s;
    const dir = this._resolvedDir();
    const lang = this._resolvedLang();
    if (this._shadowKey) this._syncShadow();
    if (this._filterKey) this._syncFilter();
    canvasNative.text(this._id, typeof text === 'string' ? text : String(text), x, y, maxWidth === undefined ? null : maxWidth, s.font, s.textAlign, s.textBaseline, dir, style, s.globalAlpha, s.globalCompositeOperation, line, s.letterSpacing, s.wordSpacing, s.fontKerning, s.fontVariantCaps, lang);
  };

  function makeRect(x, y, width, height) {
    if (typeof DOMRect === 'function') return new DOMRect(x, y, width, height);
    return { x, y, width, height, top: y, left: x, right: x + width, bottom: y + height };
  }
  function alignToFactor(align, rtl) {
    if (align === 'left') return 0;
    if (align === 'center') return 0.5;
    if (align === 'right') return 1;
    if (align === 'end') return rtl ? 0 : 1;
    return rtl ? 1 : 0; // 'start'
  }
  function baselineShiftFor(baseline, emAscent, emDescent, hangY, ideoY) {
    switch (baseline) {
      case 'top': return emAscent;
      case 'hanging': return hangY;
      case 'middle': return (emAscent - emDescent) * 0.5;
      case 'ideographic': return ideoY;
      case 'bottom': return -emDescent;
      default: return 0;
    }
  }
  function checkUnsignedIndex(v, name) {
    const n = Number(v);
    if (!Number.isFinite(n) || n < 0 || n > 0xFFFFFFFF) {
      throw new TypeError(`Invalid ${name} index: ${v}`);
    }
    return Math.trunc(n);
  }
  function assignMetrics(target, m) {
    target.width = m[0];
    target.actualBoundingBoxLeft = m[1];
    target.actualBoundingBoxRight = m[2];
    target.actualBoundingBoxAscent = m[3];
    target.actualBoundingBoxDescent = m[4];
    target.fontBoundingBoxAscent = m[5];
    target.fontBoundingBoxDescent = m[6];
    target.emHeightAscent = m[7];
    target.emHeightDescent = m[8];
    target.hangingBaseline = m[9];
    target.alphabeticBaseline = m[10];
    target.ideographicBaseline = m[11];
    return target;
  }

  function ensureShapedData(obj) {
    if (obj._shaped) return obj._shaped;
    const a = obj._shapeArgs;
    const raw = canvasNative.shapeText(a.text, a.font, a.textAlign, a.textBaseline, a.dir, a.letterSpacing, a.wordSpacing, a.fontKerning, a.fontVariantCaps, a.lang);
    obj._shaped = {
      metrics: raw[0],
      baselineShift: raw[1],
      emAscent: raw[2],
      emDescent: raw[3],
      hangY: raw[4],
      ideoY: raw[5],
      alignFactor: raw[6],
      clusters: raw[7].map(c => ({
        start: c[0], end: c[1], text: c[2], x: c[3], width: c[4], rtl: c[5],
        hasInk: c[6], minX: c[7], minY: c[8], maxX: c[9], maxY: c[10],
      })),
      runs: raw[8].map(r => ({
        start: r[0], end: r[1], text: r[2], x: r[3], width: r[4], rtl: r[5],
      })),
    };
    return obj._shaped;
  }

  function computeIndexFromOffset(obj, offset) {
    const sd = ensureShapedData(obj);
    const totalWidth = sd.metrics[0];
    const localX = Number(offset) + sd.alignFactor * totalWidth;
    const clusters = sd.clusters;
    if (clusters.length === 0) return 0;
    if (localX <= 0) return clusters[0].rtl ? clusters[0].end : clusters[0].start;
    for (let i = 0; i < clusters.length; i++) {
      const c = clusters[i];
      if (localX <= c.x + c.width * 0.5) {
        return c.rtl ? c.end : c.start;
      }
    }
    const last = clusters[clusters.length - 1];
    return last.rtl ? last.start : last.end;
  }

  function computeSelectionRects(obj, startArg, endArg) {
    const text = obj._shapeArgs.text;
    const start = checkUnsignedIndex(startArg, 'start');
    const end = checkUnsignedIndex(endArg, 'end');
    if (start > text.length || end > text.length) {
      throw new DOMException('Index out of bounds.', 'IndexSizeError');
    }
    const sd = ensureShapedData(obj);
    const totalWidth = sd.metrics[0];
    const originShift = sd.alignFactor * totalWidth;
    const top = -sd.metrics[5]; // -fontBoundingBoxAscent
    const height = sd.metrics[5] + sd.metrics[6];
    if (start >= end) {
      return [makeRect(-originShift, top, 0, height)];
    }
    const rects = [];
    let curStart = null, curEnd = null;
    for (const c of sd.clusters) {
      const inRange = c.end > start && c.start < end;
      if (inRange) {
        if (curStart === null) {
          curStart = c.x;
          curEnd = c.x + c.width;
        } else {
          curEnd = c.x + c.width;
        }
      } else if (curStart !== null) {
        rects.push(makeRect(curStart - originShift, top, curEnd - curStart, height));
        curStart = null;
        curEnd = null;
      }
    }
    if (curStart !== null) {
      rects.push(makeRect(curStart - originShift, top, curEnd - curStart, height));
    }
    if (rects.length === 0) {
      rects.push(makeRect(-originShift, top, 0, height));
    }
    return rects;
  }

  function computeActualBoundingBox(obj, startArg, endArg) {
    const text = obj._shapeArgs.text;
    const start = startArg === undefined ? 0 : checkUnsignedIndex(startArg, 'start');
    const end = endArg === undefined ? text.length : checkUnsignedIndex(endArg, 'end');
    if (start >= text.length || end > text.length) {
      throw new DOMException('Index out of bounds.', 'IndexSizeError');
    }
    const sd = ensureShapedData(obj);
    const originShift = sd.alignFactor * sd.metrics[0];
    if (start >= end) return makeRect(0, 0, 0, 0);
    let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity;
    for (const c of sd.clusters) {
      if (c.end > start && c.start < end && c.hasInk) {
        if (c.minX < minX) minX = c.minX;
        if (c.minY < minY) minY = c.minY;
        if (c.maxX > maxX) maxX = c.maxX;
        if (c.maxY > maxY) maxY = c.maxY;
      }
    }
    if (!(minX <= maxX && minY <= maxY)) return makeRect(0, 0, 0, 0);
    return makeRect(minX - originShift, minY + sd.baselineShift, maxX - minX, maxY - minY);
  }

  class GlyphRun {
    constructor(start, end, text, x, y, width, rtl, shapeArgs) {
      this.start = start;
      this.end = end;
      this.x = x;
      this.y = y;
      this.width = width;
      this._text = text;
      this._rtl = rtl;
      this._shapeArgs = shapeArgs;
    }
    textMetrics() {
      const a = this._shapeArgs;
      const m = canvasNative.measure(this._text, a.font, 'left', a.textBaseline, this._rtl ? 'rtl' : 'ltr', a.letterSpacing, a.wordSpacing, a.fontKerning, a.fontVariantCaps, a.lang);
      const tm = assignMetrics(new TextMetrics(), m);
      tm._shapeArgs = Object.assign({}, a, { text: this._text, textAlign: 'left', dir: this._rtl ? 'rtl' : 'ltr' });
      return tm;
    }
  }

  class ShapedText {
    constructor(shapeArgs) {
      this._shapeArgs = shapeArgs;
      const sd = ensureShapedData(this);
      assignMetrics(this, sd.metrics);
    }
    glyphClusters(startArg, endArg) {
      const text = this._shapeArgs.text;
      let start = 0, end = text.length;
      if (startArg !== undefined || endArg !== undefined) {
        start = checkUnsignedIndex(startArg, 'start');
        end = endArg === undefined ? text.length : checkUnsignedIndex(endArg, 'end');
        if (start >= text.length || end > text.length) {
          throw new DOMException('Index out of bounds.', 'IndexSizeError');
        }
      }
      const sd = ensureShapedData(this);
      const originShift = sd.alignFactor * sd.metrics[0];
      const out = [];
      for (const c of sd.clusters) {
        if (c.end > start && c.start < end) {
          out.push(new GlyphRun(c.start, c.end, c.text, c.x - originShift, 0, c.width, c.rtl, this._shapeArgs));
        }
      }
      return out;
    }
    glyphRuns(startArg, endArg) {
      const text = this._shapeArgs.text;
      let start = 0, end = text.length;
      if (startArg !== undefined || endArg !== undefined) {
        start = checkUnsignedIndex(startArg, 'start');
        end = endArg === undefined ? text.length : checkUnsignedIndex(endArg, 'end');
        if (start >= text.length || end > text.length) {
          throw new DOMException('Index out of bounds.', 'IndexSizeError');
        }
      }
      const sd = ensureShapedData(this);
      const originShift = sd.alignFactor * sd.metrics[0];
      if (start === 0 && end === text.length) {
        return sd.runs.map(r => new GlyphRun(r.start, r.end, r.text, r.x - originShift, 0, r.width, r.rtl, this._shapeArgs));
      }
      // Sub-range: group contiguous same-direction clusters in [start, end).
      const out = [];
      let i = 0;
      const cs = sd.clusters;
      while (i < cs.length) {
        if (!(cs[i].end > start && cs[i].start < end)) { i++; continue; }
        const runRtl = cs[i].rtl;
        const rx = cs[i].x;
        let rw = 0, minU = cs[i].start, maxU = cs[i].end;
        const parts = [];
        while (i < cs.length && cs[i].end > start && cs[i].start < end && cs[i].rtl === runRtl) {
          rw += cs[i].width;
          if (cs[i].start < minU) minU = cs[i].start;
          if (cs[i].end > maxU) maxU = cs[i].end;
          parts.push(cs[i].text);
          i++;
        }
        const runText = runRtl ? parts.reverse().join('') : parts.join('');
        out.push(new GlyphRun(minU, maxU, runText, rx - originShift, 0, rw, runRtl, this._shapeArgs));
      }
      return out;
    }
    actualBoundingBox(startArg, endArg) {
      return computeActualBoundingBox(this, startArg, endArg);
    }
    selectionRects(startArg, endArg) {
      return computeSelectionRects(this, startArg, endArg);
    }
    advanceToPosition(offset) {
      return computeIndexFromOffset(this, offset);
    }
    positionToAdvance(indexArg) {
      const text = this._shapeArgs.text;
      const idx = checkUnsignedIndex(indexArg, 'index');
      if (idx > text.length) {
        throw new DOMException('Index out of bounds.', 'IndexSizeError');
      }
      const sd = ensureShapedData(this);
      const originShift = sd.alignFactor * sd.metrics[0];
      if (idx === 0) return -originShift;
      if (idx === text.length) return sd.metrics[0] - originShift;
      for (const c of sd.clusters) {
        if (idx <= c.start) return c.x - originShift;
        if (idx < c.end) return c.x - originShift;
      }
      return sd.metrics[0] - originShift;
    }
  }
  globalThis.ShapedText = ShapedText;
  globalThis.GlyphRun = GlyphRun;

  if (typeof TextMetrics === 'function') {
    const tmProto = TextMetrics.prototype;
    tmProto.getTextClusters = function getTextClusters(a, b, c) {
      const text = this._shapeArgs ? this._shapeArgs.text : '';
      let start = 0, end = text.length, options = {};
      if (typeof a === 'object' && a !== null) {
        options = a;
      } else if (a !== undefined || b !== undefined) {
        start = checkUnsignedIndex(a, 'start');
        end = b === undefined ? text.length : checkUnsignedIndex(b, 'end');
        if (start >= text.length || end > text.length) {
          throw new DOMException('Index out of bounds.', 'IndexSizeError');
        }
        if (typeof c === 'object' && c !== null) options = c;
      }
      const sd = ensureShapedData(this);
      const rtl = this._shapeArgs.dir === 'rtl';
      const targetAlign = options.align || this._shapeArgs.textAlign || 'start';
      const targetBaseline = options.baseline || this._shapeArgs.textBaseline || 'alphabetic';
      const targetAlignFactor = alignToFactor(targetAlign, rtl);
      const targetShift = baselineShiftFor(targetBaseline, sd.emAscent, sd.emDescent, sd.hangY, sd.ideoY);
      const originShift = sd.alignFactor * sd.metrics[0];
      const yOff = sd.baselineShift - targetShift;
      const out = [];
      for (const cl of sd.clusters) {
        if (cl.end > start && cl.start < end) {
          out.push({
            start: cl.start,
            end: cl.end,
            x: (cl.x - originShift) + targetAlignFactor * cl.width,
            y: yOff,
            align: targetAlign,
            baseline: targetBaseline,
            _text: cl.text,
            _rtl: cl.rtl,
            _width: cl.width,
            _left: cl.x - originShift,
            _shapeArgs: this._shapeArgs,
          });
        }
      }
      return out;
    };
    tmProto.getIndexFromOffset = function getIndexFromOffset(offset) {
      return computeIndexFromOffset(this, offset);
    };
    tmProto.getSelectionRects = function getSelectionRects(start, end) {
      return computeSelectionRects(this, start, end);
    };
    tmProto.getActualBoundingBox = function getActualBoundingBox(start, end) {
      return computeActualBoundingBox(this, start, end);
    };
  }

  proto.measureText = function measureText(text) {
    const s = this._s;
    const dir = this._resolvedDir();
    const lang = this._resolvedLang();
    const str = String(text);
    const m = canvasNative.measure(str, s.font, s.textAlign, s.textBaseline, dir, s.letterSpacing, s.wordSpacing, s.fontKerning, s.fontVariantCaps, lang);
    const tm = assignMetrics(new TextMetrics(), m);
    tm._shapeArgs = {
      text: str, font: s.font, textAlign: s.textAlign, textBaseline: s.textBaseline,
      dir, lang, letterSpacing: s.letterSpacing, wordSpacing: s.wordSpacing,
      fontKerning: s.fontKerning, fontVariantCaps: s.fontVariantCaps,
    };
    return tm;
  };

  proto.shapeText = function shapeText(text) {
    const s = this._s;
    const dir = this._resolvedDir();
    const lang = this._resolvedLang();
    return new ShapedText({
      text: String(text), font: s.font, textAlign: s.textAlign, textBaseline: s.textBaseline,
      dir, lang, letterSpacing: s.letterSpacing, wordSpacing: s.wordSpacing,
      fontKerning: s.fontKerning, fontVariantCaps: s.fontVariantCaps,
    });
  };

  proto._drawGlyphRun = function _drawGlyphRun(run, x, y, style, line) {
    if (!run || !run._shapeArgs) return;
    const a = run._shapeArgs;
    const s = this._s;
    if (this._shadowKey) this._syncShadow();
    if (this._filterKey) this._syncFilter();
    canvasNative.text(
      this._id, run._text, Number(x) + run.x, Number(y) + (run.y || 0), null,
      a.font, 'left', a.textBaseline, run._rtl ? 'rtl' : 'ltr',
      style, s.globalAlpha, s.globalCompositeOperation, line,
      a.letterSpacing, a.wordSpacing, a.fontKerning, a.fontVariantCaps, a.lang
    );
  };
  proto.fillGlyphRun = function fillGlyphRun(run, x, y) {
    this._drawGlyphRun(run, x, y, this._s.fillStyle, null);
  };
  proto.strokeGlyphRun = function strokeGlyphRun(run, x, y) {
    this._drawGlyphRun(run, x, y, this._s.strokeStyle, this._line());
  };
  proto.fillGlyphRuns = function fillGlyphRuns(runs, x, y) {
    if (!runs) return;
    for (const run of runs) this._drawGlyphRun(run, x, y, this._s.fillStyle, null);
  };
  proto.strokeGlyphRuns = function strokeGlyphRuns(runs, x, y) {
    if (!runs) return;
    const line = this._line();
    for (const run of runs) this._drawGlyphRun(run, x, y, this._s.strokeStyle, line);
  };
  proto._drawTextCluster = function _drawTextCluster(cluster, x, y, options, style, line) {
    if (!cluster || !cluster._shapeArgs) return;
    const a = cluster._shapeArgs;
    const s = this._s;
    const dx = (options && options.x !== undefined) ? Number(options.x) : 0;
    const dy = (options && options.y !== undefined) ? Number(options.y) : 0;
    if (this._shadowKey) this._syncShadow();
    if (this._filterKey) this._syncFilter();
    canvasNative.text(
      this._id, cluster._text, Number(x) + cluster._left + dx, Number(y) + dy, null,
      a.font, 'left', a.textBaseline, cluster._rtl ? 'rtl' : 'ltr',
      style, s.globalAlpha, s.globalCompositeOperation, line,
      a.letterSpacing, a.wordSpacing, a.fontKerning, a.fontVariantCaps, a.lang
    );
  };
  proto.fillTextCluster = function fillTextCluster(cluster, x, y, options) {
    this._drawTextCluster(cluster, x, y, options, this._s.fillStyle, null);
  };
  proto.strokeTextCluster = function strokeTextCluster(cluster, x, y, options) {
    this._drawTextCluster(cluster, x, y, options, this._s.strokeStyle, this._line());
  };

  // 6. roundRect preserving elliptical {x, y} DOMPointInit radii & spec validation.
  function parseRoundRectXY(args) {
    const x = Number(args[0]), y = Number(args[1]), w = Number(args[2]), h = Number(args[3]);
    if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(w) || !Number.isFinite(h)) {
      return null;
    }
    const rawRadii = args[4];
    let list;
    if (rawRadii === undefined) {
      list = [0];
    } else if (typeof rawRadii === 'object' && rawRadii !== null && typeof rawRadii[Symbol.iterator] === 'function') {
      list = Array.from(rawRadii);
    } else {
      list = [rawRadii];
    }
    if (list.length < 1 || list.length > 4) {
      throw new RangeError('Failed to execute \'roundRect\': radii must have between 1 and 4 elements.');
    }
    const pts = [];
    for (const item of list) {
      let rx, ry;
      if (typeof item === 'object' && item !== null) {
        rx = item.x === undefined ? 0 : Number(item.x);
        ry = item.y === undefined ? 0 : Number(item.y);
      } else {
        rx = Number(item);
        ry = rx;
      }
      if (!Number.isFinite(rx) || !Number.isFinite(ry)) return null;
      if (rx < 0 || ry < 0) {
        throw new RangeError('Failed to execute \'roundRect\': radii must not be negative.');
      }
      pts.push([rx, ry]);
    }
    let tl, tr, br, bl;
    if (pts.length === 1) { tl = tr = br = bl = pts[0]; }
    else if (pts.length === 2) { [tl, tr] = pts; br = tl; bl = tr; }
    else if (pts.length === 3) { [tl, tr, br] = pts; bl = tr; }
    else { [tl, tr, br, bl] = pts; }
    return [x, y, w, h, tl[0], tl[1], tr[0], tr[1], br[0], br[1], bl[0], bl[1]];
  }
  proto.roundRect = function roundRect(x, y, w, h, rawRadii) {
    x = Number(x); y = Number(y); w = Number(w); h = Number(h);
    if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(w) || !Number.isFinite(h)) return;
    if (rawRadii === undefined) {
      canvasNative.roundRectXY(this._id, x, y, w, h, 0, 0, 0, 0, 0, 0, 0, 0);
      return;
    }
    if (typeof rawRadii === 'number') {
      if (!Number.isFinite(rawRadii)) return;
      if (rawRadii < 0) throw new RangeError("Failed to execute 'roundRect': radii must not be negative.");
      canvasNative.roundRectXY(this._id, x, y, w, h, rawRadii, rawRadii, rawRadii, rawRadii, rawRadii, rawRadii, rawRadii, rawRadii);
      return;
    }
    if (Array.isArray(rawRadii)) {
      const n = rawRadii.length;
      if (n < 1 || n > 4) throw new RangeError("Failed to execute 'roundRect': radii must have between 1 and 4 elements.");
      let allNum = true;
      for (let i = 0; i < n; i++) {
        if (typeof rawRadii[i] !== 'number') { allNum = false; break; }
      }
      if (allNum) {
        let r0 = rawRadii[0], r1, r2, r3;
        if (n === 1) { r1 = r2 = r3 = r0; }
        else if (n === 2) { r1 = rawRadii[1]; r2 = r0; r3 = r1; }
        else if (n === 3) { r1 = rawRadii[1]; r2 = rawRadii[2]; r3 = r1; }
        else { r1 = rawRadii[1]; r2 = rawRadii[2]; r3 = rawRadii[3]; }
        if (!Number.isFinite(r0) || !Number.isFinite(r1) || !Number.isFinite(r2) || !Number.isFinite(r3)) return;
        if (r0 < 0 || r1 < 0 || r2 < 0 || r3 < 0) throw new RangeError("Failed to execute 'roundRect': radii must not be negative.");
        canvasNative.roundRectXY(this._id, x, y, w, h, r0, r0, r1, r1, r2, r2, r3, r3);
        return;
      }
    }
    const p = parseRoundRectXY([x, y, w, h, rawRadii]);
    if (p) canvasNative.roundRectXY(this._id, p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7], p[8], p[9], p[10], p[11]);
  };

  // 7. Harden arc / ellipse / arcTo: non-finite args silently return BEFORE negative-radius IndexSizeError.
  // Fast-path numeric arguments (`typeof === 'number'` + `x - x !== 0`) to avoid 10–14 builtin calls per arc.
  proto.arc = function arc(x, y, r, a0, a1, ccw) {
    if (typeof x !== 'number' || typeof y !== 'number' || typeof r !== 'number' || typeof a0 !== 'number' || typeof a1 !== 'number') {
      x = Number(x); y = Number(y); r = Number(r); a0 = Number(a0); a1 = Number(a1);
    }
    if (x - x !== 0 || y - y !== 0 || r - r !== 0 || a0 - a0 !== 0 || a1 - a1 !== 0) return;
    if (r < 0) throw new DOMException('The radius provided is negative.', 'IndexSizeError');
    canvasNative.arc(this._id, x, y, r, a0, a1, ccw ? 1 : 0);
  };
  proto.ellipse = function ellipse(x, y, rx, ry, rot, a0, a1, ccw) {
    if (typeof x !== 'number' || typeof y !== 'number' || typeof rx !== 'number' || typeof ry !== 'number' || typeof rot !== 'number' || typeof a0 !== 'number' || typeof a1 !== 'number') {
      x = Number(x); y = Number(y); rx = Number(rx); ry = Number(ry); rot = Number(rot); a0 = Number(a0); a1 = Number(a1);
    }
    if (x - x !== 0 || y - y !== 0 || rx - rx !== 0 || ry - ry !== 0 || rot - rot !== 0 || a0 - a0 !== 0 || a1 - a1 !== 0) return;
    if (rx < 0 || ry < 0) throw new DOMException('The radius provided is negative.', 'IndexSizeError');
    canvasNative.ellipse(this._id, x, y, rx, ry, rot, a0, a1, ccw ? 1 : 0);
  };
  proto.arcTo = function arcTo(x1, y1, x2, y2, r) {
    if (typeof x1 !== 'number' || typeof y1 !== 'number' || typeof x2 !== 'number' || typeof y2 !== 'number' || typeof r !== 'number') {
      x1 = Number(x1); y1 = Number(y1); x2 = Number(x2); y2 = Number(y2); r = Number(r);
    }
    if (x1 - x1 !== 0 || y1 - y1 !== 0 || x2 - x2 !== 0 || y2 - y2 !== 0 || r - r !== 0) return;
    if (r < 0) throw new DOMException('The radius provided is negative.', 'IndexSizeError');
    canvasNative.arcTo(this._id, x1, y1, x2, y2, r);
  };

  // 8. Path2D.prototype.addPath(path, transform), roundRect, arc, ellipse, arcTo + _withPath transform replay.
  function parseMatrix2DInit(m) {
    if (m === undefined || m === null) return [1, 0, 0, 1, 0, 0];
    if (typeof m !== 'object') throw new TypeError("Failed to execute 'addPath': parameter 2 is not an object.");
    const pick = (k1, k2, def) => {
      const has1 = m[k1] !== undefined;
      const has2 = m[k2] !== undefined;
      const v1 = has1 ? Number(m[k1]) : undefined;
      const v2 = has2 ? Number(m[k2]) : undefined;
      if (has1 && has2 && v1 !== v2 && !(Number.isNaN(v1) && Number.isNaN(v2))) {
        throw new TypeError(`DOMMatrix2DInit mismatch between '${k1}' and '${k2}'.`);
      }
      return has1 ? v1 : has2 ? v2 : def;
    };
    const a = pick('a', 'm11', 1);
    const b = pick('b', 'm12', 0);
    const c = pick('c', 'm21', 0);
    const d = pick('d', 'm22', 1);
    const e = pick('e', 'm41', 0);
    const f = pick('f', 'm42', 0);
    if (!Number.isFinite(a) || !Number.isFinite(b) || !Number.isFinite(c) ||
        !Number.isFinite(d) || !Number.isFinite(e) || !Number.isFinite(f)) {
      return null;
    }
    return [a, b, c, d, e, f];
  }
  if (typeof Path2D === 'function') {
    const p2 = Path2D.prototype;
    p2.addPath = function addPath(path, transform) {
      if (!(path instanceof Path2D)) {
        throw new TypeError("Failed to execute 'addPath' on 'Path2D': parameter 1 is not of type 'Path2D'.");
      }
      const mat = parseMatrix2DInit(transform);
      if (!mat) return;
      const copy = path._ops.slice();
      if (mat[0] === 1 && mat[1] === 0 && mat[2] === 0 && mat[3] === 1 && mat[4] === 0 && mat[5] === 0) {
        this._ops.push(...copy);
      } else {
        this._ops.push(['_addPath', copy, mat]);
      }
    };
    p2.roundRect = function roundRect(...args) {
      const p = parseRoundRectXY(args);
      if (p) this._ops.push(['roundRectXY', ...p]);
    };
    p2.arc = function arc(x, y, r, a0, a1, ccw) {
      if (typeof x !== 'number' || typeof y !== 'number' || typeof r !== 'number' || typeof a0 !== 'number' || typeof a1 !== 'number') {
        x = Number(x); y = Number(y); r = Number(r); a0 = Number(a0); a1 = Number(a1);
      }
      if (x - x !== 0 || y - y !== 0 || r - r !== 0 || a0 - a0 !== 0 || a1 - a1 !== 0) return;
      if (r < 0) throw new DOMException('The radius provided is negative.', 'IndexSizeError');
      this._ops.push(['arc', x, y, r, a0, a1, ccw ? 1 : 0]);
    };
    p2.ellipse = function ellipse(x, y, rx, ry, rot, a0, a1, ccw) {
      if (typeof x !== 'number' || typeof y !== 'number' || typeof rx !== 'number' || typeof ry !== 'number' || typeof rot !== 'number' || typeof a0 !== 'number' || typeof a1 !== 'number') {
        x = Number(x); y = Number(y); rx = Number(rx); ry = Number(ry); rot = Number(rot); a0 = Number(a0); a1 = Number(a1);
      }
      if (x - x !== 0 || y - y !== 0 || rx - rx !== 0 || ry - ry !== 0 || rot - rot !== 0 || a0 - a0 !== 0 || a1 - a1 !== 0) return;
      if (rx < 0 || ry < 0) throw new DOMException('The radius provided is negative.', 'IndexSizeError');
      this._ops.push(['ellipse', x, y, rx, ry, rot, a0, a1, ccw ? 1 : 0]);
    };
    p2.arcTo = function arcTo(x1, y1, x2, y2, r) {
      if (typeof x1 !== 'number' || typeof y1 !== 'number' || typeof x2 !== 'number' || typeof y2 !== 'number' || typeof r !== 'number') {
        x1 = Number(x1); y1 = Number(y1); x2 = Number(x2); y2 = Number(y2); r = Number(r);
      }
      if (x1 - x1 !== 0 || y1 - y1 !== 0 || x2 - x2 !== 0 || y2 - y2 !== 0 || r - r !== 0) return;
      if (r < 0) throw new DOMException('The radius provided is negative.', 'IndexSizeError');
      this._ops.push(['arcTo', x1, y1, x2, y2, r]);
    };
  }
  proto._withPath = function _withPath(path, draw) {
    if (!(path instanceof Path2D)) return draw();
    const id = this._id;
    canvasNative.pushPath(id);
    const replay = (ops) => {
      for (const op of ops) {
        if (op[0] === '_addPath') {
          const saved = canvasNative.getTransform(id);
          const m = op[2];
          canvasNative.transform(id, m[0], m[1], m[2], m[3], m[4], m[5]);
          replay(op[1]);
          canvasNative.setTransform(id, saved[0], saved[1], saved[2], saved[3], saved[4], saved[5]);
        } else {
          canvasNative[op[0]](id, ...op.slice(1));
        }
      }
    };
    replay(path._ops);
    try { return draw(); } finally { canvasNative.popPath(id); }
  };

  // 9. Harden drawImage & createPattern CanvasImageSource validation.
  function isCanvasImageSource(image) {
    if (image === null || image === undefined || typeof image !== 'object') return false;
    if (typeof ImageBitmap === 'function' && image instanceof ImageBitmap) return true;
    if (typeof OffscreenCanvas === 'function' && image instanceof OffscreenCanvas) return true;
    if (typeof Element === 'function' && image instanceof Element) {
      const ln = image.localName;
      return ln === 'img' || ln === 'image' || ln === 'video' || ln === 'canvas';
    }
    return false;
  }
  const origDrawImage = proto.drawImage;
  if (origDrawImage) {
    proto.drawImage = function drawImage(image, ...a) {
      if (a.length !== 2 && a.length !== 4 && a.length !== 8) {
        throw new TypeError("Failed to execute 'drawImage': 3, 5, or 9 arguments required.");
      }
      if (!isCanvasImageSource(image)) {
        throw new TypeError("Failed to execute 'drawImage': parameter 1 is not of type 'CanvasImageSource'.");
      }
      if (image.localName === 'img') {
        if (image.complete === false) return;
        const attrSrc = image.getAttribute('src');
        if (attrSrc === '' || (attrSrc === null && !image.currentSrc)) return;
      }
      return origDrawImage.call(this, image, ...a);
    };
  }
  const origCreatePattern = proto.createPattern;
  if (origCreatePattern) {
    proto.createPattern = function createPattern(image, repetition) {
      if (!isCanvasImageSource(image)) {
        throw new TypeError("Failed to execute 'createPattern': parameter 1 is not of type 'CanvasImageSource'.");
      }
      if (image.localName === 'img') {
        if (image.complete === false) return null;
        const attrSrc = image.getAttribute('src');
        if (attrSrc === '' || (attrSrc === null && !image.currentSrc)) return null;
      }
      return origCreatePattern.call(this, image, repetition);
    };
  }
})"#;

const EAGER_PATCH_HOOK_JS: &str = r#"(function(canvasNative, patchFn) {
  let _done = false;
  Object.defineProperty(globalThis, 'Path2D', {
    configurable: true,
    enumerable: false,
    get() { return undefined; },
    set(v) {
      delete globalThis.Path2D;
      Object.defineProperty(globalThis, 'Path2D', {
        value: v, writable: true, enumerable: true, configurable: true,
      });
      if (!_done && typeof CanvasRenderingContext2D === 'function') {
        _done = true;
        patchFn(canvasNative);
      }
    },
  });
})"#;

fn ensure_canvas_proto_patched(rt: &mut Runtime, canvas_obj: &Value, patched: &Cell<bool>) {
    if patched.get() {
        return;
    }
    let global = rt.global();
    if rt.get(&global, "CanvasRenderingContext2D").ok().is_some_and(|v| !v.is_undefined()) {
        patched.set(true);
        if let Ok(patch_fn) = rt.eval(CANVAS_PROTO_PATCH_JS, "slopbrowse:canvas_patch") {
            let _ = rt.call(&patch_fn, &Value::Undefined, std::slice::from_ref(canvas_obj));
        }
    }
}

pub(super) fn patch_canvas_prototypes(rt: &mut Runtime, canvas_obj: &Value) {
    let global = rt.global();
    if rt.get(&global, "CanvasRenderingContext2D").ok().is_some_and(|v| !v.is_undefined()) {
        if let Ok(patch_fn) = rt.eval(CANVAS_PROTO_PATCH_JS, "slopbrowse:canvas_patch") {
            let _ = rt.call(&patch_fn, &Value::Undefined, std::slice::from_ref(canvas_obj));
        }
    }
}

pub(super) fn install_canvas(rt: &mut Runtime, o: &Value, state: &Rc<State>) {
    let filter_registry: FilterRegistry = Rc::new(RefCell::new(HashMap::new()));
    let next_filter_id: Rc<Cell<u64>> = Rc::new(Cell::new(1));
    let proto_patched: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let canvas_obj = o.clone();

    // Expose `globalThis.CanvasFilter` constructor + prototype.toString().
    {
        let reg = filter_registry.clone();
        let next_id = next_filter_id.clone();
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        let ctor = rt.new_constructor("CanvasFilter", 1, move |rt, this, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            if !rt.is_constructing() {
                return Err(rt.throw_type_error("Failed to construct 'CanvasFilter': Please use the 'new' operator."));
            }
            let ops = match args.first() {
                None | Some(Value::Undefined) => Vec::new(),
                Some(v) => {
                    if !matches!(v, Value::Object(_)) {
                        return Err(rt.throw_type_error("Failed to construct 'CanvasFilter': parameter 1 is not an object."));
                    }
                    parse_filter_input(rt, v, &reg)?
                }
            };
            let id = next_id.get();
            next_id.set(id + 1);
            reg.borrow_mut().insert(id, ops);
            rt.define_property(&this, "_filterId", Value::Number(id as f64), false, false, false);
            Ok(this)
        });
        if let Ok(proto) = rt.get(&ctor, "prototype") {
            rt.define_method(&proto, "toString", 0, |_rt, _this, _args| Ok(Value::str("[object CanvasFilter]")));
        }
        let global = rt.global();
        rt.define_property(&global, "CanvasFilter", ctor, true, false, true);
    }

    macro_rules! native {
        ($name:literal, $arity:literal, |$rt:ident, $st:ident, $args:ident| $body:expr) => {{
            let $st = state.clone();
            rt.define_method(o, $name, $arity, move |$rt, _this, $args| $body);
        }};
    }
    // Methods on canvas `args[0]` taking numbers only.
    macro_rules! numeric {
        ($name:literal, $count:literal, |$c:ident, $n:ident| $body:expr) => {{
            native!($name, $count, |rt, st, args| {
                let id = node(rt, &st, args, 0)?;
                let $n: [f32; $count] = std::array::from_fn(|i| num(rt, args, i + 1));
                with_canvas(&st, id, |$c| $body);
                Ok(Value::Undefined)
            });
        }};
    }
    numeric!("reset", 0, |c, _n| c.reset());
    numeric!("save", 0, |c, _n| c.save());
    native!("restore", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let ok = with_canvas(&st, id, |c| c.restore());
        if !ok {
            return Err(rt.throw_dom_exception(
                "InvalidStateError",
                "Failed to execute 'restore': cannot restore across a beginLayer() boundary.",
            ));
        }
        Ok(Value::Undefined)
    });
    // beginLayer(id, options, alpha, op)
    {
        let reg = filter_registry.clone();
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        native!("beginLayer", 4, |rt, st, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            let id = node(rt, &st, args, 0)?;
            let layer_filter = parse_layer_options(rt, args.get(1), &reg)?;
            let alpha_raw = num(rt, args, 2);
            let alpha = if alpha_raw.is_finite() { alpha_raw.clamp(0.0, 1.0) } else { 1.0 };
            let op = parse_composite(rt, args, 3);
            with_canvas(&st, id, |c| c.begin_layer(layer_filter, alpha, op));
            Ok(Value::Undefined)
        });
    }
    native!("endLayer", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let ok = with_canvas(&st, id, |c| c.end_layer());
        if !ok {
            return Err(rt.throw_dom_exception(
                "InvalidStateError",
                "Failed to execute 'endLayer': no matching beginLayer() call.",
            ));
        }
        Ok(Value::Undefined)
    });
    native!("hasOpenLayers", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        Ok(Value::Bool(st.canvases.borrow().get(&id).is_some_and(|c| c.has_open_layers())))
    });
    native!("domVersion", 0, |_rt, st, _args| Ok(Value::Number(st.version.get() as f64)));
    numeric!("transform", 6, |c, n| c.apply_transform(Transform([n[0], n[1], n[2], n[3], n[4], n[5]])));
    numeric!("setTransform", 6, |c, n| c.set_transform(Transform([n[0], n[1], n[2], n[3], n[4], n[5]])));
    numeric!("beginPath", 0, |c, _n| c.begin_path());
    numeric!("closePath", 0, |c, _n| c.close_path());
    numeric!("pushPath", 0, |c, _n| c.push_path());
    numeric!("popPath", 0, |c, _n| c.pop_path());
    numeric!("moveTo", 2, |c, n| c.move_to(n[0], n[1]));
    numeric!("lineTo", 2, |c, n| c.line_to(n[0], n[1]));
    numeric!("quadraticCurveTo", 4, |c, n| c.quadratic_curve_to(n[0], n[1], n[2], n[3]));
    numeric!("bezierCurveTo", 6, |c, n| c.bezier_curve_to(n[0], n[1], n[2], n[3], n[4], n[5]));
    native!("arc", 6, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (x, y, r) = (num(rt, args, 1), num(rt, args, 2), num(rt, args, 3));
        let (start, end) = (num_f64(rt, args, 4), num_f64(rt, args, 5));
        let ccw = num(rt, args, 6);
        with_canvas(&st, id, |c| c.arc(x, y, r, start, end, ccw != 0.0 && !ccw.is_nan()));
        Ok(Value::Undefined)
    });
    native!("ellipse", 8, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (x, y, rx, ry, rot) = (num(rt, args, 1), num(rt, args, 2), num(rt, args, 3), num(rt, args, 4), num(rt, args, 5));
        let (start, end) = (num_f64(rt, args, 6), num_f64(rt, args, 7));
        let ccw = num(rt, args, 8);
        with_canvas(&st, id, |c| {
            c.ellipse(x, y, rx, ry, rot, start, end, ccw != 0.0 && !ccw.is_nan());
        });
        Ok(Value::Undefined)
    });
    numeric!("arcTo", 5, |c, n| c.arc_to(n[0], n[1], n[2], n[3], n[4]));
    numeric!("rect", 4, |c, n| c.rect(n[0], n[1], n[2], n[3]));
    numeric!("roundRect", 8, |c, n| c.round_rect(n[0], n[1], n[2], n[3], [n[4], n[5], n[6], n[7]]));
    numeric!("roundRectXY", 12, |c, n| {
        c.round_rect_xy(n[0], n[1], n[2], n[3], [n[4], n[6], n[8], n[10]], [n[5], n[7], n[9], n[11]])
    });
    numeric!("clearRect", 4, |c, n| c.clear_rect(n[0], n[1], n[2], n[3]));
    native!("svgPath", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let d = text(rt, args, 1);
        with_canvas(&st, id, |c| c.svg_path(&d));
        Ok(Value::Undefined)
    });
    native!("getTransform", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let t = with_canvas(&st, id, |c| c.transform());
        Ok(rt.new_array(t.0.iter().map(|&v| Value::Number(v as f64)).collect()))
    });
    // fill(id, paint, alpha, op, rule)
    native!("fill", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let rule = fill_rule(rt, args, 4);
        if let Some(brush) = st.canvas_brush(rt, args, 1) {
            with_canvas(&st, id, |c| c.fill(&brush, rule));
        }
        Ok(Value::Undefined)
    });
    // stroke(id, paint, alpha, op, line)
    native!("stroke", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let line = line_style(rt, args.get(4));
        if let Some(brush) = st.canvas_brush(rt, args, 1) {
            with_canvas(&st, id, |c| c.stroke(&brush, &line));
        }
        Ok(Value::Undefined)
    });
    native!("clip", 2, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let rule = fill_rule(rt, args, 1);
        with_canvas(&st, id, |c| c.clip(rule));
        Ok(Value::Undefined)
    });
    native!("isPointInPath", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (x, y) = (num(rt, args, 1), num(rt, args, 2));
        let rule = fill_rule(rt, args, 3);
        Ok(Value::Bool(x.is_finite() && y.is_finite() && with_canvas(&st, id, |c| c.is_point_in_path(x, y, rule))))
    });
    // isPointInStroke(id, x, y, line)
    native!("isPointInStroke", 4, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let (x, y) = (num(rt, args, 1), num(rt, args, 2));
        let line = line_style(rt, args.get(3));
        Ok(Value::Bool(x.is_finite() && y.is_finite() && with_canvas(&st, id, |c| c.is_point_in_stroke(x, y, &line))))
    });
    // fillRect(id, x, y, w, h, paint, alpha, op)
    native!("fillRect", 8, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let x = num(rt, args, 1);
        let y = num(rt, args, 2);
        let w = num(rt, args, 3);
        let h = num(rt, args, 4);
        if let Some(brush) = st.canvas_brush(rt, args, 5) {
            with_canvas(&st, id, |c| c.fill_rect(x, y, w, h, &brush));
        }
        Ok(Value::Undefined)
    });
    // strokeRect(id, x, y, w, h, paint, alpha, op, line)
    native!("strokeRect", 9, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let x = num(rt, args, 1);
        let y = num(rt, args, 2);
        let w = num(rt, args, 3);
        let h = num(rt, args, 4);
        let line = line_style(rt, args.get(8));
        if let Some(brush) = st.canvas_brush(rt, args, 5) {
            with_canvas(&st, id, |c| c.stroke_rect(x, y, w, h, &brush, &line));
        }
        Ok(Value::Undefined)
    });
    // text(id, text, x, y, maxWidth, font, align, baseline, direction, paint, alpha, op, line or null, letterSpacing, wordSpacing, fontKerning, fontVariantCaps)
    {
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        native!("text", 13, |rt, st, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            let id = node(rt, &st, args, 0)?;
            let (x, y) = (num(rt, args, 2), num(rt, args, 3));
            let max_width = args.get(4).filter(|v| !v.is_nullish()).map(|v| match v {
                Value::Number(n) => *n as f32,
                other => rt.to_number(other) as f32,
            });
            let parsed_font = args.get(5).and_then(|v| with_js_str(rt, v, parse_font_cached));
            let font = parsed_font.as_ref().map_or(Font { size: 10.0, bold: false, mono: false }, |p| p.font);
            let rtl = match args.get(8) {
                Some(Value::String(js)) => js.eq_str("rtl"),
                Some(v) => rt.to_string(v) == "rtl",
                None => false,
            };
            let align_val = match args.get(6) {
                Some(Value::String(js)) => {
                    if js.eq_str("start") {
                        if rtl { 1.0 } else { 0.0 }
                    } else if js.eq_str("left") {
                        0.0
                    } else if js.eq_str("center") {
                        0.5
                    } else if js.eq_str("right") || (js.eq_str("end") && !rtl) {
                        1.0
                    } else {
                        0.0
                    }
                }
                Some(v) => TextLayout::parse(&rt.to_string(v), "alphabetic", rtl).align,
                None => 0.0,
            };
            let baseline = match args.get(7) {
                Some(Value::String(js)) => {
                    if js.eq_str("alphabetic") {
                        crate::canvas::Baseline::Alphabetic
                    } else if js.eq_str("top") {
                        crate::canvas::Baseline::Top
                    } else if js.eq_str("middle") {
                        crate::canvas::Baseline::Middle
                    } else if js.eq_str("bottom") {
                        crate::canvas::Baseline::Bottom
                    } else if js.eq_str("hanging") {
                        crate::canvas::Baseline::Hanging
                    } else if js.eq_str("ideographic") {
                        crate::canvas::Baseline::Ideographic
                    } else {
                        crate::canvas::Baseline::Alphabetic
                    }
                }
                Some(v) => TextLayout::parse("start", &rt.to_string(v), false).baseline,
                None => crate::canvas::Baseline::Alphabetic,
            };
            let layout = TextLayout { align: align_val, baseline };
            let line = args.get(12).filter(|v| !v.is_nullish()).map(|v| line_style(rt, Some(v)));
            let letter_sp = args.get(13).map_or(0.0, |v| with_js_str(rt, v, |s| crate::canvas::parse_spacing(s, font.size, 16.0).map_or(0.0, |(_, px)| px)));
            let word_sp = args.get(14).map_or(0.0, |v| with_js_str(rt, v, |s| crate::canvas::parse_spacing(s, font.size, 16.0).map_or(0.0, |(_, px)| px)));
            let kerning = !args.get(15).is_some_and(|v| with_js_str(rt, v, |s| s == "none"));
            let explicit_caps = args.get(16).map_or(FontVariantCaps::Normal, |v| with_js_str(rt, v, FontVariantCaps::parse));
            let variant_caps = if explicit_caps != FontVariantCaps::Normal {
                explicit_caps
            } else if parsed_font.as_ref().is_some_and(|pf| pf.small_caps) {
                FontVariantCaps::SmallCaps
            } else {
                FontVariantCaps::Normal
            };
            let no_fi_ligature = args.get(17).is_some_and(|v| with_js_str(rt, v, lang_disables_fi_ligature));
            let opts = TextStyleOpts { rtl, kerning, variant_caps, no_fi_ligature };
            if let Some(brush) = st.canvas_brush(rt, args, 9) {
                let fonts_guard = st.fonts.borrow();
                let web_font = parsed_font
                    .as_ref()
                    .and_then(|pf| fonts_guard.as_ref().and_then(|lib| lib.web_font(&pf.families, pf.font.bold, pf.italic)));
                match args.get(1) {
                    Some(v) => with_js_str(rt, v, |s| {
                        with_canvas(&st, id, |c| c.text_with_font_styled(s, x, y, max_width, &font, web_font, layout, letter_sp, word_sp, opts, &brush, line.as_ref()));
                    }),
                    None => with_canvas(&st, id, |c| c.text_with_font_styled("", x, y, max_width, &font, web_font, layout, letter_sp, word_sp, opts, &brush, line.as_ref())),
                }
            }
            Ok(Value::Undefined)
        });
    }
    // measure(text, font, align, baseline, direction, letterSpacing, wordSpacing, fontKerning, fontVariantCaps)
    {
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        native!("measure", 7, |rt, st, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            let parsed_font = args.get(1).and_then(|v| with_js_str(rt, v, parse_font_cached));
            let font = parsed_font.as_ref().map_or(Font { size: 10.0, bold: false, mono: false }, |p| p.font);
            let rtl = args.get(4).is_some_and(|v| with_js_str(rt, v, |s| s == "rtl"));
            let align_s = args.get(2).map(|v| rt.to_string(v)).unwrap_or_else(|| "start".to_owned());
            let base_s = args.get(3).map(|v| rt.to_string(v)).unwrap_or_else(|| "alphabetic".to_owned());
            let layout = TextLayout::parse(&align_s, &base_s, rtl);
            let letter_sp = args.get(5).map_or(0.0, |v| with_js_str(rt, v, |s| crate::canvas::parse_spacing(s, font.size, 16.0).map_or(0.0, |(_, px)| px)));
            let word_sp = args.get(6).map_or(0.0, |v| with_js_str(rt, v, |s| crate::canvas::parse_spacing(s, font.size, 16.0).map_or(0.0, |(_, px)| px)));
            let kerning = !args.get(7).is_some_and(|v| with_js_str(rt, v, |s| s == "none"));
            let explicit_caps = args.get(8).map_or(FontVariantCaps::Normal, |v| with_js_str(rt, v, FontVariantCaps::parse));
            let variant_caps = if explicit_caps != FontVariantCaps::Normal {
                explicit_caps
            } else if parsed_font.as_ref().is_some_and(|pf| pf.small_caps) {
                FontVariantCaps::SmallCaps
            } else {
                FontVariantCaps::Normal
            };
            let no_fi_ligature = args.get(9).is_some_and(|v| with_js_str(rt, v, lang_disables_fi_ligature));
            let opts = TextStyleOpts { rtl, kerning, variant_caps, no_fi_ligature };
            let fonts_guard = st.fonts.borrow();
            let web_font = parsed_font
                .as_ref()
                .and_then(|pf| fonts_guard.as_ref().and_then(|lib| lib.web_font(&pf.families, pf.font.bold, pf.italic)));
            let m = match args.get(0) {
                Some(v) => with_js_str(rt, v, |s| crate::canvas::measure_text_styled(s, &font, web_font, layout, letter_sp, word_sp, opts)),
                None => crate::canvas::measure_text_styled("", &font, web_font, layout, letter_sp, word_sp, opts),
            };
            Ok(rt.new_array(vec![
                Value::Number(m.width as f64),
                Value::Number(m.actual_left as f64),
                Value::Number(m.actual_right as f64),
                Value::Number(m.actual_ascent as f64),
                Value::Number(m.actual_descent as f64),
                Value::Number(m.font_ascent as f64),
                Value::Number(m.font_descent as f64),
                Value::Number(m.em_ascent as f64),
                Value::Number(m.em_descent as f64),
                Value::Number(m.hanging_baseline as f64),
                Value::Number(m.alphabetic_baseline as f64),
                Value::Number(m.ideographic_baseline as f64),
            ]))
        });
    }
    // shapeText(text, font, align, baseline, direction, letterSpacing, wordSpacing, fontKerning, fontVariantCaps, lang)
    {
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        native!("shapeText", 10, |rt, st, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            let parsed_font = args.get(1).and_then(|v| with_js_str(rt, v, parse_font_cached));
            let font = parsed_font.as_ref().map_or(Font { size: 10.0, bold: false, mono: false }, |p| p.font);
            let rtl = args.get(4).is_some_and(|v| with_js_str(rt, v, |s| s == "rtl"));
            let align_s = args.get(2).map(|v| rt.to_string(v)).unwrap_or_else(|| "start".to_owned());
            let base_s = args.get(3).map(|v| rt.to_string(v)).unwrap_or_else(|| "alphabetic".to_owned());
            let layout = TextLayout::parse(&align_s, &base_s, rtl);
            let letter_sp = args.get(5).map_or(0.0, |v| with_js_str(rt, v, |s| crate::canvas::parse_spacing(s, font.size, 16.0).map_or(0.0, |(_, px)| px)));
            let word_sp = args.get(6).map_or(0.0, |v| with_js_str(rt, v, |s| crate::canvas::parse_spacing(s, font.size, 16.0).map_or(0.0, |(_, px)| px)));
            let kerning = !args.get(7).is_some_and(|v| with_js_str(rt, v, |s| s == "none"));
            let explicit_caps = args.get(8).map_or(FontVariantCaps::Normal, |v| with_js_str(rt, v, FontVariantCaps::parse));
            let variant_caps = if explicit_caps != FontVariantCaps::Normal {
                explicit_caps
            } else if parsed_font.as_ref().is_some_and(|pf| pf.small_caps) {
                FontVariantCaps::SmallCaps
            } else {
                FontVariantCaps::Normal
            };
            let no_fi_ligature = args.get(9).is_some_and(|v| with_js_str(rt, v, lang_disables_fi_ligature));
            let opts = TextStyleOpts { rtl, kerning, variant_caps, no_fi_ligature };
            let fonts_guard = st.fonts.borrow();
            let web_font = parsed_font
                .as_ref()
                .and_then(|pf| fonts_guard.as_ref().and_then(|lib| lib.web_font(&pf.families, pf.font.bold, pf.italic)));
            let sd = match args.get(0) {
                Some(v) => with_js_str(rt, v, |s| crate::canvas::shape_text_clusters(s, &font, web_font, layout, letter_sp, word_sp, opts)),
                None => crate::canvas::shape_text_clusters("", &font, web_font, layout, letter_sp, word_sp, opts),
            };
            let m = &sd.metrics;
            let metrics_arr = rt.new_array(vec![
                Value::Number(m.width as f64),
                Value::Number(m.actual_left as f64),
                Value::Number(m.actual_right as f64),
                Value::Number(m.actual_ascent as f64),
                Value::Number(m.actual_descent as f64),
                Value::Number(m.font_ascent as f64),
                Value::Number(m.font_descent as f64),
                Value::Number(m.em_ascent as f64),
                Value::Number(m.em_descent as f64),
                Value::Number(m.hanging_baseline as f64),
                Value::Number(m.alphabetic_baseline as f64),
                Value::Number(m.ideographic_baseline as f64),
            ]);
            let cluster_vals: Vec<Value> = sd
                .clusters
                .into_iter()
                .map(|c| {
                    rt.new_array(vec![
                        Value::Number(c.start_utf16 as f64),
                        Value::Number(c.end_utf16 as f64),
                        Value::str(&c.text),
                        Value::Number(c.x as f64),
                        Value::Number(c.width as f64),
                        Value::Bool(c.rtl),
                        Value::Bool(c.has_ink),
                        Value::Number(c.min_x as f64),
                        Value::Number(c.min_y as f64),
                        Value::Number(c.max_x as f64),
                        Value::Number(c.max_y as f64),
                    ])
                })
                .collect();
            let clusters_arr = rt.new_array(cluster_vals);
            let run_vals: Vec<Value> = sd
                .runs
                .into_iter()
                .map(|r| {
                    rt.new_array(vec![
                        Value::Number(r.start_utf16 as f64),
                        Value::Number(r.end_utf16 as f64),
                        Value::str(&r.text),
                        Value::Number(r.x as f64),
                        Value::Number(r.width as f64),
                        Value::Bool(r.rtl),
                    ])
                })
                .collect();
            let runs_arr = rt.new_array(run_vals);
            Ok(rt.new_array(vec![
                metrics_arr,
                Value::Number(sd.baseline_shift as f64),
                Value::Number(sd.em_ascent as f64),
                Value::Number(sd.em_descent as f64),
                Value::Number(sd.hang_y as f64),
                Value::Number(sd.ideo_y as f64),
                Value::Number(sd.align_factor as f64),
                clusters_arr,
                runs_arr,
            ]))
        });
    }
    {
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        native!("font", 3, |rt, _st, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            let Some(v) = args.first() else { return Ok(Value::Null) };
            let base_px = args.get(1).and_then(|b| b.as_number()).map(|n| n as f32).filter(|n| n.is_finite() && *n > 0.0).unwrap_or(10.0);
            let base_lh = args.get(2).and_then(|b| b.as_number()).map(|n| n as f32).filter(|n| n.is_finite() && *n > 0.0).unwrap_or(base_px * 1.2);
            Ok(with_js_str(rt, v, |s| {
                let parsed = if (base_px - 10.0).abs() < 1e-4 && (base_lh - 12.0).abs() < 1e-4 {
                    parse_font_cached(s)
                } else {
                    ParsedCanvasFont::parse_with_base(s, base_px, base_lh)
                };
                match parsed {
                    Some(pf) => Value::str(&pf.canonical),
                    None => Value::Null,
                }
            }))
        });
    }
    {
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        native!("spacing", 1, |rt, _st, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            let Some(v) = args.first() else { return Ok(Value::Null) };
            Ok(with_js_str(rt, v, |s| match crate::canvas::parse_spacing(s, 10.0, 16.0) {
                Some((canon, _)) => Value::str(&canon),
                None => Value::Null,
            }))
        });
    }
    {
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        native!("validateFilter", 1, |rt, _st, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            let Some(v) = args.first() else { return Ok(Value::Bool(false)) };
            Ok(Value::Bool(with_js_str(rt, v, |s| crate::canvas::parse_canvas_filter(s, parse_color).is_some())))
        });
    }
    {
        let reg = filter_registry.clone();
        let patched = proto_patched.clone();
        let cobj = canvas_obj.clone();
        native!("filter", 2, |rt, st, args| {
            ensure_canvas_proto_patched(rt, &cobj, &patched);
            let id = node(rt, &st, args, 0)?;
            let ops = match args.get(1) {
                Some(v) => {
                    if let Some(cached) = lookup_canvas_filter_obj(rt, v, &reg) {
                        cached
                    } else {
                        with_js_str(rt, v, |s| crate::canvas::parse_canvas_filter(s, parse_color)).unwrap_or_default()
                    }
                }
                None => Vec::new(),
            };
            with_canvas(&st, id, |c| c.filters = ops);
            Ok(Value::Undefined)
        });
    }
    native!("snapshotCanvas", 1, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let img = if let Some(img) = super::webgl_js::snapshot_webgl(&st, id) {
            Rc::new(img)
        } else {
            if with_canvas(&st, id, |c| c.has_open_layers()) {
                return Err(rt.throw_dom_exception(
                    "InvalidStateError",
                    "Failed to execute 'createPattern': cannot snapshot a canvas with open layers.",
                ));
            }
            with_canvas(&st, id, |c| {
                c.ensure_cpu();
                Rc::new(c.image.clone())
            })
        };
        let n = SNAP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let key = format!("canvas-snap://{n}");
        st.keep_image(key.clone(), Some(img), false);
        Ok(Value::str(&key))
    });
    native!("isCrossOriginRedirect", 1, |rt, st, args| {
        let url = text(rt, args, 0);
        let key = st.resolve(&url).map(|u| u.to_string()).unwrap_or(url);
        let origin = st.url.borrow().origin();
        Ok(Value::Bool(CROSS_ORIGIN_IMAGES.lock().unwrap().contains(&(origin, key))))
    });
    native!("color", 1, |rt, _st, args| {
        let Some(v) = args.first() else { return Ok(Value::Null) };
        let Some(rgba) = with_js_str(rt, v, parse_color) else {
            return Ok(Value::Null);
        };
        let out = serialize_color_value(rgba);
        if let Value::String(ref js) = out {
            last_color_insert(js.clone(), Some(rgba));
        }
        Ok(out)
    });
    native!("colorPack", 1, |rt, _st, args| {
        let Some(v) = args.first() else { return Ok(Value::Number(-1.0)) };
        let Some(rgba) = with_js_str(rt, v, parse_color) else {
            return Ok(Value::Number(-1.0));
        };
        Ok(Value::Number(pack_rgba(rgba) as f64))
    });
    native!("formatColor", 1, |rt, _st, args| {
        let packed = match args.first() {
            Some(Value::Number(n)) => *n as u32,
            Some(v) => rt.to_number(v) as u32,
            None => return Ok(Value::str("#000000")),
        };
        Ok(serialize_color_value(unpack_rgba(packed)))
    });
    // imageSize(source): [w, h] of a canvas id or image URL, or null if it cannot be decoded.
    native!("imageSize", 1, |rt, st, args| {
        let Some(source) = args.first() else { return Ok(Value::Null) };
        Ok(match st.canvas_source(rt, source) {
            Some(i) => rt.new_array(vec![Value::Number(i.width as f64), Value::Number(i.height as f64)]),
            None => Value::Null,
        })
    });
    // shadow(id, color, blur, offsetX, offsetY): the shadow later calls cast; no color, none.
    native!("shadow", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let color = args.get(1).filter(|v| !v.is_nullish()).and_then(|v| parse_color(&rt.to_string(v)));
        let (blur, ox, oy) = (num(rt, args, 2), num(rt, args, 3), num(rt, args, 4));
        let shadow = color.and_then(|c| crate::canvas::Shadow::new(c, blur, (ox, oy)));
        with_canvas(&st, id, |c| c.shadow = shadow);
        Ok(Value::Undefined)
    });
    // corsAllowed(url): the server of this (loaded) cross-origin image allowed the page.
    native!("corsAllowed", 1, |rt, st, args| {
        let url = text(rt, args, 0);
        let key = st.resolve(&url).map(|u| u.to_string()).unwrap_or(url);
        Ok(Value::Bool(st.canvas_cors.borrow().contains(&key)))
    });
    // loadImage(url): an <img>'s picture, fetched and decoded in the
    // background. true or false when it is already known to decode or not;
    // null when it is on its way: `__imageDone(url, ok)` follows.
    native!("loadImage", 1, |rt, st, args| {
        let Some(url) = st.resolve(&text(rt, args, 0)) else { return Ok(Value::Bool(false)) };
        let key = url.to_string();
        if let Some(cached) = st.canvas_images.borrow().get(&key) {
            return Ok(Value::Bool(cached.is_some()));
        }
        if !matches!(url.scheme(), "http" | "https" | "data" | "file") || !st.images_loading.borrow_mut().insert(key.clone()) {
            return Ok(if st.images_loading.borrow().contains(&key) { Value::Null } else { Value::Bool(false) });
        }
        let (client, page, done) = (st.client.clone(), st.url.borrow().clone(), st.images_done.clone());
        let inflight = crate::begin_inflight_picture(&key);
        st.fetches_pending.set(st.fetches_pending.get() + 1);
        super::spawn_fetch(move || {
            let (pic, cors) = fetch_picture_cors(&client, &page, &url);
            inflight.finish(pic.clone());
            done.lock().unwrap_or_else(|e| e.into_inner()).push((key, pic, cors));
            crate::multiprocess::notify_script_wake();
        });
        Ok(Value::Null)
    });
    // cacheImageBytes(url, bytes): decode a blob: URL's bytes (one char
    // per byte) as its picture.
    native!("cacheImageBytes", 2, |rt, st, args| {
        let url = text(rt, args, 0);
        let bytes: Vec<u8> = text(rt, args, 1).chars().map(|c| c as u32 as u8).collect();
        let pic = crate::view::Picture::decode(&bytes);
        if let Some(anim) = pic.as_ref().and_then(|p| p.animation.clone()) {
            st.canvas_animations.borrow_mut().insert(url.clone(), anim);
        }
        let image = pic.map(|p| Rc::new((*p.image).clone()));
        Ok(Value::Bool(st.keep_image(url, image, false).is_some()))
    });
    // cachedImageSize(url): like imageSize, but only for an image already decoded.
    native!("cachedImageSize", 1, |rt, st, args| {
        let url = text(rt, args, 0);
        let key = st.resolve(&url).map(|u| u.to_string()).unwrap_or(url);
        let size = st.canvas_images.borrow().get(&key).and_then(|i| i.as_ref().map(|i| (i.width, i.height)));
        Ok(match size {
            Some((w, h)) => rt.new_array(vec![Value::Number(w as f64), Value::Number(h as f64)]),
            None => Value::Null,
        })
    });
    // drawImage(id, source, sx, sy, sw, sh, dx, dy, dw, dh, alpha, op, smooth)
    native!("drawImage", 13, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        if let Some(Value::Number(src_n)) = args.get(1) {
            let src_id = *src_n as NodeId;
            if st.canvases.borrow().get(&src_id).is_some_and(|c| c.has_open_layers()) {
                return Err(rt.throw_dom_exception(
                    "InvalidStateError",
                    "Failed to execute 'drawImage': cannot draw from a canvas with open layers.",
                ));
            }
        }
        let Some(image) = args.get(1).and_then(|s| st.canvas_source(rt, s)) else { return Ok(Value::Undefined) };
        let n: [f32; 9] = std::array::from_fn(|i| num(rt, args, i + 2));
        let op = parse_composite(rt, args, 11);
        let smooth = args.get(12).is_none_or(|v| rt.to_bool(v));
        let alpha = if n[8].is_finite() { n[8].clamp(0.0, 1.0) } else { 1.0 };
        with_canvas(&st, id, |c| c.draw_image(image, [n[0], n[1], n[2], n[3]], [n[4], n[5], n[6], n[7]], alpha, op, smooth));
        Ok(Value::Undefined)
    });
    // getImageData(id, x, y, w, h): the bytes as a Uint8Array (zero-copy into ImageData).
    native!("getImageData", 5, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        if with_canvas(&st, id, |c| c.has_open_layers()) {
            return Err(rt.throw_dom_exception(
                "InvalidStateError",
                "Failed to execute 'getImageData': cannot read pixels while layers are open.",
            ));
        }
        let n: [f64; 4] = std::array::from_fn(|i| num_f64(rt, args, i + 1));
        let (w, h) = (n[2].max(0.0) as usize, n[3].max(0.0) as usize);
        if (w as u64) * (h as u64) > crate::canvas::MAX_PIXELS {
            return Err(rt.throw_range_error("image data too large"));
        }
        let bytes = with_canvas(&st, id, |c| c.get_image_data(n[0] as i64, n[1] as i64, w, h));
        rt.new_uint8_array(bytes)
    });
    // putImageData(id, data, w, h, dx, dy, dirtyX, dirtyY, dirtyW, dirtyH)
    native!("putImageData", 10, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        if with_canvas(&st, id, |c| c.has_open_layers()) {
            return Err(rt.throw_dom_exception(
                "InvalidStateError",
                "Failed to execute 'putImageData': cannot write pixels while layers are open.",
            ));
        }
        let n: [f64; 8] = std::array::from_fn(|i| num_f64(rt, args, i + 2));
        let (w, h) = (n[0].max(0.0) as usize, n[1].max(0.0) as usize);
        if (w as u64) * (h as u64) > crate::canvas::MAX_PIXELS {
            return Ok(Value::Undefined);
        }
        let Some(data) = args.get(1) else { return Ok(Value::Undefined) };
        let expected = w * h * 4;
        let bytes = if let Some(mut raw) = rt.buffer_source_bytes(data) {
            raw.resize(expected, 0);
            raw
        } else {
            let mut bytes = Vec::with_capacity(expected);
            for i in 0..expected as u32 {
                let v = rt.get_index(data, i).map_or(0.0, |v| v.as_number().unwrap_or(0.0));
                bytes.push(v.clamp(0.0, 255.0) as u8);
            }
            bytes
        };
        let i = |v: f64| if v.is_finite() { v as i64 } else { 0 };
        with_canvas(&st, id, |c| c.put_image_data(&bytes, w, h, i(n[2]), i(n[3]), [i(n[4]), i(n[5]), i(n[6]), i(n[7])]));
        Ok(Value::Undefined)
    });
    native!("toDataURL", 3, |rt, st, args| {
        let id = node(rt, &st, args, 0)?;
        let mime = args.get(1).filter(|v| !v.is_nullish()).map(|v| rt.to_string(v)).unwrap_or_default();
        let want_jpeg = mime.eq_ignore_ascii_case("image/jpeg");
        let quality = args.get(2).and_then(|v| v.as_number()).map(|n| n as f32).unwrap_or(0.92);
        if let Some(img) = super::webgl_js::snapshot_webgl(&st, id) {
            if img.width == 0 || img.height == 0 {
                return Ok(Value::str("data:,"));
            }
            if want_jpeg {
                let jpg = crate::canvas::encode_jpeg(&img, quality);
                return Ok(Value::str(&format!("data:image/jpeg;base64,{}", base64(&jpg))));
            }
            let png = crate::canvas::encode_png(&img);
            return Ok(Value::str(&format!("data:image/png;base64,{}", base64(&png))));
        }
        if with_canvas(&st, id, |c| c.has_open_layers()) {
            return Err(rt.throw_dom_exception(
                "InvalidStateError",
                "Failed to execute 'toDataURL': cannot read canvas while layers are open.",
            ));
        }
        let (w, h) = with_canvas(&st, id, |c| (c.width(), c.height()));
        if w == 0 || h == 0 {
            return Ok(Value::str("data:,"));
        }
        if want_jpeg {
            let jpg = with_canvas(&st, id, |c| c.to_jpeg(quality));
            return Ok(Value::str(&format!("data:image/jpeg;base64,{}", base64(&jpg))));
        }
        let png = with_canvas(&st, id, |c| c.to_png());
        Ok(Value::str(&format!("data:image/png;base64,{}", base64(&png))))
    });
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for k in 0..4 {
            if k <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * k)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_serialize_like_browsers() {
        assert_eq!(serialize_color(parse_color("red").unwrap()), "#ff0000");
        assert_eq!(serialize_color(parse_color("rgba(0, 0, 255, 0.5)").unwrap()), "rgba(0, 0, 255, 0.5)");
        assert_eq!(serialize_color(parse_color("transparent").unwrap()), "rgba(0, 0, 0, 0)");
        assert!(parse_color("nonsense").is_none());
        assert_eq!(base64(b"hi!?"), "aGkhPw==");
    }
}
