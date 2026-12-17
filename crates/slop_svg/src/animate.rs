//! Animations, settled. We render a single still image, so an animation is
//! shown in the state it leaves behind once it has finished, and ignored
//! when it never finishes:
//!
//! - CSS animations (CSS Animations 1) that run a finite number of times
//!   with `animation-fill-mode: forwards` or `both` keep the values of
//!   their final keyframe (by `animation-direction`, nearest keyframe for
//!   fractional counts). Infinite or non-filling animations leave the
//!   element as styled.
//! - SMIL (SVG Animations 2) on presentation properties: `<set>` without a
//!   duration stays in effect; `<set>`, `<animate>`, `<animateColor>` and
//!   `<animateTransform>` with `fill="freeze"`, a finite `dur` and a finite
//!   `repeatCount` keep their final value (`to`, or the last of `values`).
//!   Animations that only begin on an event or `indefinite` never start.
//!   Geometry attributes (`x`, `d`, ...) are not animated.
//!
//! Both sit above normal declarations and below `!important` ones.

use crate::{PROPERTIES, attr, geom};
use slop_css::Declaration;
use slop_html::{Document, NodeId};
use slop_style::values::{ColorValue, parse_color};
use std::collections::HashMap;

/// `@keyframes` by name: each keyframe's offsets (0..=1) and the SVG
/// properties it sets.
pub(crate) type Keyframes = HashMap<String, Vec<(Vec<f32>, Vec<(&'static str, String)>)>>;

pub(crate) fn add_keyframes(out: &mut Keyframes, name: &str, frames: &[(Vec<f32>, Vec<Declaration>)]) {
    let frames = frames
        .iter()
        .map(|(offsets, decls)| {
            let props = decls.iter().filter_map(|d| PROPERTIES.iter().find(|p| **p == d.name && !p.starts_with("animation")).map(|&p| (p, crate::value_text(&d.value)))).collect();
            (offsets.clone(), props)
        })
        .collect();
    // A later @keyframes rule of the same name replaces an earlier one.
    out.insert(name.to_string(), frames);
}

#[derive(Clone, Copy, PartialEq)]
enum Direction {
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

#[derive(Clone)]
struct Animation {
    name: Option<String>,
    count: f32,
    forwards: bool,
    direction: Direction,
}

impl Default for Animation {
    fn default() -> Self {
        Animation { name: None, count: 1.0, forwards: false, direction: Direction::Normal }
    }
}

/// Split at commas outside parentheses.
fn commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut level, mut start) = (0i32, 0);
    for (i, c) in s.char_indices() {
        match c {
            '(' => level += 1,
            ')' => level -= 1,
            ',' if level == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out
}

/// Split at whitespace outside parentheses.
fn words(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut level, mut start) = (0i32, None);
    for (i, c) in s.char_indices() {
        match c {
            '(' => level += 1,
            ')' => level -= 1,
            _ => {}
        }
        if c.is_whitespace() && level == 0 {
            if let Some(s0) = start.take() {
                out.push(&s[s0..i]);
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s0) = start {
        out.push(&s[s0..]);
    }
    out
}

fn is_time(w: &str) -> bool {
    let w = w.to_ascii_lowercase();
    let n = w.strip_suffix("ms").or_else(|| w.strip_suffix('s'));
    n.is_some_and(|n| n.parse::<f32>().is_ok())
}

fn count(w: &str) -> Option<f32> {
    if w.eq_ignore_ascii_case("infinite") {
        return Some(f32::INFINITY);
    }
    w.parse::<f32>().ok().filter(|n| *n >= 0.0)
}

fn direction(w: &str) -> Option<Direction> {
    Some(match w {
        "normal" => Direction::Normal,
        "reverse" => Direction::Reverse,
        "alternate" => Direction::Alternate,
        "alternate-reverse" => Direction::AlternateReverse,
        _ => return None,
    })
}

/// One item of the `animation` shorthand.
fn shorthand(item: &str) -> Animation {
    let mut a = Animation::default();
    for w in words(item) {
        let lower = w.to_ascii_lowercase();
        if let Some(c) = count(&lower) {
            a.count = c;
        } else if let Some(d) = direction(&lower) {
            a.direction = d;
        } else if matches!(lower.as_str(), "forwards" | "both") {
            a.forwards = true;
        } else if is_time(&lower)
            || lower.contains('(')
            || matches!(lower.as_str(), "none" | "backwards" | "running" | "paused" | "ease" | "ease-in" | "ease-out" | "ease-in-out" | "linear" | "step-start" | "step-end")
        {
        } else if a.name.is_none() {
            a.name = Some(w.trim_matches(|c| c == '"' || c == '\'').to_string());
        }
    }
    a
}

/// The properties finished CSS animations leave on an element, from its
/// specified `animation*` values.
pub(crate) fn css_end_values(spec: &HashMap<&'static str, String>, keyframes: &Keyframes) -> Vec<(&'static str, String)> {
    if keyframes.is_empty() || !spec.keys().any(|k| k.starts_with("animation")) {
        return Vec::new();
    }
    let mut list: Vec<Animation> = spec.get("animation").map(|v| commas(v).into_iter().map(shorthand).collect()).unwrap_or_default();
    // Longhands override the shorthand's parts (lists repeat to fit the names).
    if let Some(names) = spec.get("animation-name") {
        let names = commas(names);
        list.resize(names.len(), Animation::default());
        for (a, n) in list.iter_mut().zip(names) {
            a.name = (!n.eq_ignore_ascii_case("none")).then(|| n.trim_matches(|c| c == '"' || c == '\'').to_string());
        }
    }
    let longhand = |name: &str| spec.get(name).map(|v| commas(v).into_iter().map(str::to_ascii_lowercase).collect::<Vec<_>>());
    if let Some(v) = longhand("animation-fill-mode").filter(|v| !v.is_empty()) {
        for (i, a) in list.iter_mut().enumerate() {
            a.forwards = matches!(v[i % v.len()].as_str(), "forwards" | "both");
        }
    }
    if let Some(v) = longhand("animation-iteration-count").filter(|v| !v.is_empty()) {
        for (i, a) in list.iter_mut().enumerate() {
            a.count = count(&v[i % v.len()]).unwrap_or(1.0);
        }
    }
    if let Some(v) = longhand("animation-direction").filter(|v| !v.is_empty()) {
        for (i, a) in list.iter_mut().enumerate() {
            a.direction = direction(&v[i % v.len()]).unwrap_or(Direction::Normal);
        }
    }
    let mut out = Vec::new();
    for a in list {
        let Some(frames) = a.name.as_ref().and_then(|n| keyframes.get(n)) else { continue };
        if !a.forwards || !a.count.is_finite() || a.count <= 0.0 {
            continue;
        }
        // Where the last iteration stops.
        let iterations = a.count.ceil();
        let progress = a.count - (iterations - 1.0);
        let odd_last = (iterations as u64 - 1) % 2 == 1;
        let reversed = match a.direction {
            Direction::Normal => false,
            Direction::Reverse => true,
            Direction::Alternate => odd_last,
            Direction::AlternateReverse => !odd_last,
        };
        let at = if reversed { 1.0 - progress } else { progress };
        // Each property from the keyframe nearest `at`; at an end without an
        // explicit keyframe the property keeps its own value.
        let mut best: Vec<(&'static str, f32, &String)> = Vec::new();
        for (offsets, props) in frames {
            for &o in offsets {
                for (p, v) in props {
                    let d = (o - at).abs();
                    match best.iter_mut().find(|b| b.0 == *p) {
                        Some(b) if d <= b.1 => *b = (p, d, v),
                        Some(_) => {}
                        None => best.push((p, d, v)),
                    }
                }
            }
        }
        let at_end = at <= 0.0 || at >= 1.0;
        out.extend(best.into_iter().filter(|b| !at_end || b.1 < 1e-4).map(|(p, _, v)| (p, v.clone())));
    }
    out
}

/// Parse a SMIL clock value in seconds (`hh:mm:ss.fff`, `mm:ss`, `Xh`/`Xmin`/`Xs`/`Xms`, unitless, `indefinite`).
pub(crate) fn parse_clock_value(raw: &str, allow_signed: bool) -> Option<f32> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s == "indefinite" {
        return Some(f32::INFINITY);
    }
    let mut sign = 1.0f32;
    if allow_signed {
        if let Some(rest) = s.strip_prefix('+') {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix('-') {
            sign = -1.0;
            s = rest.trim_start();
        }
    }
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() == 3 {
            let hh: f32 = parts[0].parse().ok()?;
            let mm: f32 = parts[1].parse().ok()?;
            let ss: f32 = parts[2].parse().ok()?;
            if mm >= 60.0 || ss >= 60.0 || hh < 0.0 || mm < 0.0 || ss < 0.0 {
                return None;
            }
            return Some(sign * (hh * 3600.0 + mm * 60.0 + ss));
        } else if parts.len() == 2 {
            let mm: f32 = parts[0].parse().ok()?;
            let ss: f32 = parts[1].parse().ok()?;
            if mm >= 60.0 || ss >= 60.0 || mm < 0.0 || ss < 0.0 {
                return None;
            }
            return Some(sign * (mm * 60.0 + ss));
        }
        return None;
    }
    let (num_str, mult) = if let Some(n) = s.strip_suffix("ms") {
        (n, 0.001)
    } else if let Some(n) = s.strip_suffix("min") {
        (n, 60.0)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600.0)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1.0)
    } else {
        (s, 1.0)
    };
    let n: f32 = num_str.parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(sign * n * mult)
}

#[derive(Clone, Debug)]
enum TimeSpec {
    Offset(f32),
    Syncbase { id: String, is_end: bool, offset: f32 },
    Indefinite,
    Event,
}

fn parse_time_list(raw: &str) -> Vec<TimeSpec> {
    let mut out = Vec::new();
    for part in raw.split(';') {
        let s = part.trim();
        if s.is_empty() {
            continue;
        }
        if s == "indefinite" {
            out.push(TimeSpec::Indefinite);
            continue;
        }
        if let Some(t) = parse_clock_value(s, true) {
            out.push(TimeSpec::Offset(t));
            continue;
        }
        // Syncbase: id.begin[+/-offset] or id.end[+/-offset]
        let (base, offset) = if let Some(pos) = s.rfind(['+', '-']) {
            if pos > 0 {
                if let Some(off) = parse_clock_value(&s[pos..], true) {
                    (s[..pos].trim(), off)
                } else {
                    (s, 0.0)
                }
            } else {
                (s, 0.0)
            }
        } else {
            (s, 0.0)
        };
        if let Some(id) = base.strip_suffix(".begin") {
            out.push(TimeSpec::Syncbase { id: id.replace("\\.", "."), is_end: false, offset });
        } else if let Some(id) = base.strip_suffix(".end") {
            out.push(TimeSpec::Syncbase { id: id.replace("\\.", "."), is_end: true, offset });
        } else {
            out.push(TimeSpec::Event);
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
struct Interval {
    begin: f32,
    end: f32,
    simple_dur: f32,
}

fn simple_duration(doc: &Document, node: NodeId) -> f32 {
    let Some(raw) = attr(doc, node, "dur") else { return f32::INFINITY };
    let s = raw.trim();
    if s.is_empty() || s == "indefinite" || s == "media" {
        return f32::INFINITY;
    }
    parse_clock_value(s, false).filter(|&v| v > 0.0).unwrap_or(f32::INFINITY)
}

fn active_duration(doc: &Document, node: NodeId, simple_dur: f32) -> f32 {
    let rc = attr(doc, node, "repeatCount").and_then(|s| {
        let s = s.trim();
        if s == "indefinite" {
            Some(f32::INFINITY)
        } else {
            s.parse::<f32>().ok().filter(|&n| n > 0.0)
        }
    });
    let rd = attr(doc, node, "repeatDur").and_then(|s| parse_clock_value(s, false)).filter(|&v| v > 0.0);
    let pad = match (rc, rd) {
        (None, None) => simple_dur,
        (Some(c), None) => if simple_dur.is_infinite() { f32::INFINITY } else { simple_dur * c },
        (None, Some(d)) => d,
        (Some(c), Some(d)) => (if simple_dur.is_infinite() { f32::INFINITY } else { simple_dur * c }).min(d),
    };
    let mut min_d = attr(doc, node, "min").and_then(|s| parse_clock_value(s, false)).filter(|&v| v >= 0.0 && v.is_finite()).unwrap_or(0.0);
    let mut max_d = attr(doc, node, "max").and_then(|s| parse_clock_value(s, false)).filter(|&v| v > 0.0).unwrap_or(f32::INFINITY);
    if max_d < min_d {
        min_d = 0.0;
        max_d = f32::INFINITY;
    }
    pad.clamp(min_d, max_d)
}

fn build_intervals(doc: &Document, node: NodeId, mut begins: Vec<f32>, mut ends: Vec<f32>, has_end: bool) -> Vec<Interval> {
    let simple_dur = simple_duration(doc, node);
    let active_dur = active_duration(doc, node, simple_dur);
    let restart = attr(doc, node, "restart").map(str::trim).unwrap_or("always");
    begins.retain(|v| v.is_finite());
    begins.sort_by(|a, b| a.total_cmp(b));
    ends.retain(|v| v.is_finite());
    ends.sort_by(|a, b| a.total_cmp(b));
    let mut intervals: Vec<Interval> = Vec::new();
    let mut prev_end = f32::NEG_INFINITY;
    for b in begins {
        if !intervals.is_empty() {
            if restart == "never" {
                break;
            }
            if restart == "whenNotActive" && b < prev_end {
                continue;
            }
            if restart == "always" && b < prev_end {
                let last = intervals.last_mut().unwrap();
                if (b - last.begin).abs() < 1e-7 {
                    continue;
                }
                last.end = b;
                prev_end = b;
            }
        }
        let mut e = b + active_dur;
        if has_end {
            if let Some(&found) = ends.iter().find(|&&ev| ev >= b) {
                e = e.min(found);
            }
        }
        if e < b {
            continue;
        }
        intervals.push(Interval { begin: b, end: e, simple_dur });
        prev_end = e;
        if intervals.len() >= 64 {
            break;
        }
    }
    intervals
}

fn cubic_bezier_y(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let sx = |u: f32| ((1.0 - 3.0 * x2 + 3.0 * x1) * u + (3.0 * x2 - 6.0 * x1)) * u * u + 3.0 * x1 * u;
    let sy = |u: f32| ((1.0 - 3.0 * y2 + 3.0 * y1) * u + (3.0 * y2 - 6.0 * y1)) * u * u + 3.0 * y1 * u;
    let sdx = |u: f32| (3.0 * (1.0 - 3.0 * x2 + 3.0 * x1) * u + 2.0 * (3.0 * x2 - 6.0 * x1)) * u + 3.0 * x1;
    let mut u = x;
    for _ in 0..8 {
        let err = sx(u) - x;
        if err.abs() < 1e-6 {
            return sy(u);
        }
        let dx = sdx(u);
        if dx.abs() < 1e-6 {
            break;
        }
        u -= err / dx;
    }
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    u = x;
    for _ in 0..20 {
        let v = sx(u);
        if (v - x).abs() < 1e-6 {
            break;
        }
        if v < x { lo = u; } else { hi = u; }
        u = 0.5 * (lo + hi);
    }
    sy(u)
}

fn parse_key_times(raw: Option<&str>) -> Option<Vec<f32>> {
    let mut s = raw?.trim();
    if let Some(stripped) = s.strip_suffix(';') {
        s = stripped.trim();
    }
    if s.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for p in s.split(';') {
        let n: f32 = p.trim().parse().ok()?;
        if !(0.0..=1.0).contains(&n) || out.last().is_some_and(|&prev| n < prev) {
            return None;
        }
        out.push(n);
    }
    Some(out)
}

fn parse_key_points(raw: Option<&str>) -> Option<Vec<f32>> {
    let mut s = raw?.trim();
    if let Some(stripped) = s.strip_suffix(';') {
        s = stripped.trim();
    }
    if s.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for p in s.split(';') {
        let n: f32 = p.trim().parse().ok()?;
        if !(0.0..=1.0).contains(&n) {
            return None;
        }
        out.push(n);
    }
    Some(out)
}

fn parse_key_splines(raw: Option<&str>) -> Option<Vec<[f32; 4]>> {
    let mut s = raw?.trim();
    if let Some(stripped) = s.strip_suffix(';') {
        s = stripped.trim();
    }
    if s.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for p in s.split(';') {
        let nums = geom::numbers(p);
        if nums.len() != 4 || nums.iter().any(|&v| !(0.0..=1.0).contains(&v)) {
            return None;
        }
        out.push([nums[0], nums[1], nums[2], nums[3]]);
    }
    Some(out)
}

fn split_values(raw: &str) -> Vec<&str> {
    let mut s = raw.trim();
    if let Some(stripped) = s.strip_suffix(';') {
        s = stripped;
    }
    s.split(';').map(str::trim).collect()
}

fn parse_rgba(s: &str) -> Option<[f32; 4]> {
    let decls = slop_css::parse_declarations(&format!("color:{}", s.trim()));
    let decl = decls.first()?;
    match parse_color(&decl.value)? {
        ColorValue::Color(c) => Some([c.r as f32, c.g as f32, c.b as f32, c.a as f32 / 255.0]),
        _ => None,
    }
}

fn format_rgba(c: [f32; 4]) -> String {
    let r = c[0].round().clamp(0.0, 255.0) as u8;
    let g = c[1].round().clamp(0.0, 255.0) as u8;
    let b = c[2].round().clamp(0.0, 255.0) as u8;
    let a = c[3].clamp(0.0, 1.0);
    if a >= 0.999 {
        format!("rgb({r}, {g}, {b})")
    } else {
        format!("rgba({r}, {g}, {b}, {:.3})", a)
    }
}

fn parse_num_unit(s: &str) -> Option<(f32, &str)> {
    let s = s.trim();
    let idx = s.find(|c: char| !matches!(c, '0'..='9' | '.' | '+' | '-' | 'e' | 'E')).unwrap_or(s.len());
    let n: f32 = s[..idx].parse().ok()?;
    Some((n, &s[idx..]))
}

fn sample_segment_idx(n: usize, f: f32, calc_mode: &str, kt: Option<&[f32]>, ks: Option<&[[f32; 4]]>, dists: Option<&[f32]>) -> (usize, usize, f32) {
    if n <= 1 {
        return (0, 0, 0.0);
    }
    if calc_mode == "discrete" {
        if let Some(kt) = kt.filter(|k| k.len() == n && k[0] == 0.0) {
            let mut idx = 0;
            for (i, &k) in kt.iter().enumerate() {
                if k <= f + 1e-6 {
                    idx = i;
                }
            }
            return (idx, idx, 0.0);
        }
        let idx = if f >= 1.0 { n - 1 } else { ((f * n as f32).floor() as usize).min(n - 1) };
        return (idx, idx, 0.0);
    }
    if calc_mode == "paced" {
        if let Some(dists) = dists.filter(|d| d.len() == n) {
            let total = dists[n - 1];
            if total <= 0.0 {
                return (n - 1, n - 1, 0.0);
            }
            let target = f * total;
            let mut seg = n - 2;
            for i in 0..n - 1 {
                if target <= dists[i + 1] || i == n - 2 {
                    seg = i;
                    break;
                }
            }
            let span = dists[seg + 1] - dists[seg];
            let lt = if span > 0.0 { ((target - dists[seg]) / span).clamp(0.0, 1.0) } else { 1.0 };
            return (seg, seg + 1, lt);
        }
    }
    let valid_kt = kt.filter(|k| k.len() == n && k[0] == 0.0 && (k[n - 1] - 1.0).abs() < 1e-6);
    let (seg, mut lt) = if let Some(kt) = valid_kt {
        let mut s = n - 2;
        for i in 0..n - 1 {
            if f < kt[i + 1] || i == n - 2 {
                s = i;
                break;
            }
        }
        let span = kt[s + 1] - kt[s];
        (s, if span > 0.0 { ((f - kt[s]) / span).clamp(0.0, 1.0) } else { 1.0 })
    } else {
        let scaled = f * (n - 1) as f32;
        let s = (scaled.floor() as usize).min(n - 2);
        (s, (scaled - s as f32).clamp(0.0, 1.0))
    };
    if calc_mode == "spline" {
        if let Some(ks) = ks.filter(|k| k.len() == n - 1) {
            let sp = ks[seg];
            lt = cubic_bezier_y(sp[0], sp[1], sp[2], sp[3], lt);
        }
    }
    (seg, seg + 1, lt)
}

fn eval_timing_at(intervals: &[Interval], fill: &str, t: f32) -> Option<(f32, f32, u32)> {
    let mut best: Option<(f32, f32, u32)> = None; // (begin, f, iter)
    for &iv in intervals {
        if t >= iv.begin && t < iv.end {
            let elapsed = t - iv.begin;
            if !iv.simple_dur.is_finite() || iv.simple_dur <= 0.0 {
                best = Some((iv.begin, 0.0, 0));
            } else {
                let iter = (elapsed / iv.simple_dur).floor() as u32;
                let f = ((elapsed - iter as f32 * iv.simple_dur) / iv.simple_dur).clamp(0.0, 1.0);
                best = Some((iv.begin, f, iter));
            }
        } else if t >= iv.end && fill == "freeze" {
            let elapsed = iv.end - iv.begin;
            if !iv.simple_dur.is_finite() || iv.simple_dur <= 0.0 || elapsed <= 0.0 {
                best = Some((iv.begin, 0.0, 0));
            } else {
                let ratio = elapsed / iv.simple_dur;
                let rounded = ratio.round();
                if rounded >= 1.0 && (ratio - rounded).abs() < 1e-5 {
                    best = Some((iv.begin, 1.0, (rounded as u32).saturating_sub(1)));
                } else {
                    let iter = ratio.floor() as u32;
                    best = Some((iv.begin, (ratio - iter as f32).clamp(0.0, 1.0), iter));
                }
            }
        }
    }
    best
}

fn is_color_prop(name: &str) -> bool {
    matches!(name, "fill" | "stroke" | "color" | "stop-color" | "flood-color" | "lighting-color")
}

fn is_numeric_attr(name: &str) -> bool {
    matches!(
        name,
        "x" | "y" | "width" | "height" | "cx" | "cy" | "r" | "rx" | "ry" | "x1" | "y1" | "x2" | "y2"
            | "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity"
            | "stroke-width" | "stroke-dashoffset" | "stroke-miterlimit" | "font-size" | "offset" | "pathLength"
    )
}

fn eval_motion_transform(doc: &Document, anim: NodeId, ids: &HashMap<String, NodeId>, f: f32, iter: u32) -> Option<String> {
    let mut segs: Vec<geom::Seg> = Vec::new();
    // 1. <mpath> child
    for &c in doc.children(anim) {
        if doc.element(c).is_some_and(|e| e.name == "mpath") {
            if let Some(href) = attr(doc, c, "href").or(attr(doc, c, "xlink:href")) {
                if let Some(&target) = href.strip_prefix('#').and_then(|id| ids.get(id)) {
                    if let Some(d) = attr(doc, target, "d") {
                        segs = geom::parse_path(d);
                    } else if doc.element(target).is_some_and(|e| e.name == "line") {
                        let n = |k: &str| attr(doc, target, k).and_then(|v| v.trim().parse::<f32>().ok()).unwrap_or(0.0);
                        segs = vec![geom::Seg::Move(geom::pt(n("x1"), n("y1"))), geom::Seg::Line(geom::pt(n("x2"), n("y2")))];
                    }
                }
            }
            break;
        }
    }
    // 2. path attribute
    if segs.is_empty() {
        if let Some(p) = attr(doc, anim, "path") {
            segs = geom::parse_path(p);
        }
    }
    // 3. values / from / to / by
    if segs.is_empty() {
        let parse_pt = |s: &str| {
            let v = geom::numbers(s);
            (v.len() >= 2).then(|| geom::pt(v[0], v[1]))
        };
        let pts: Vec<geom::Point> = if let Some(v) = attr(doc, anim, "values") {
            split_values(v).into_iter().filter_map(parse_pt).collect()
        } else if let (Some(fr), Some(to)) = (attr(doc, anim, "from"), attr(doc, anim, "to")) {
            [parse_pt(fr), parse_pt(to)].into_iter().flatten().collect()
        } else if let (Some(fr), Some(by)) = (attr(doc, anim, "from"), attr(doc, anim, "by")) {
            if let (Some(a), Some(b)) = (parse_pt(fr), parse_pt(by)) {
                vec![a, geom::pt(a.x + b.x, a.y + b.y)]
            } else {
                Vec::new()
            }
        } else if let Some(to) = attr(doc, anim, "to").or(attr(doc, anim, "by")) {
            parse_pt(to).map(|b| vec![geom::pt(0.0, 0.0), b]).unwrap_or_default()
        } else {
            Vec::new()
        };
        for (i, p) in pts.into_iter().enumerate() {
            segs.push(if i == 0 { geom::Seg::Move(p) } else { geom::Seg::Line(p) });
        }
    }
    if segs.is_empty() {
        return None;
    }
    let lines = geom::flatten(&segs, 0.25);
    let mut pts: Vec<geom::Point> = Vec::new();
    for line in &lines {
        pts.extend_from_slice(&line.points);
    }
    if pts.is_empty() {
        return None;
    }
    let mut dists = vec![0.0f32];
    for w in pts.windows(2) {
        let d = (w[1].x - w[0].x).hypot(w[1].y - w[0].y);
        dists.push(*dists.last().unwrap() + d);
    }
    let total = *dists.last().unwrap();
    let sample_at = |target_d: f32| -> (f32, f32, f32) {
        if pts.len() == 1 || total <= 0.0 {
            return (pts[0].x, pts[0].y, 0.0);
        }
        let d = target_d.clamp(0.0, total);
        for i in 0..pts.len() - 1 {
            if d <= dists[i + 1] || i == pts.len() - 2 {
                let span = dists[i + 1] - dists[i];
                let t = if span > 0.0 { (d - dists[i]) / span } else { 0.0 };
                let x = pts[i].x + (pts[i + 1].x - pts[i].x) * t;
                let y = pts[i].y + (pts[i + 1].y - pts[i].y) * t;
                let ang = (pts[i + 1].y - pts[i].y).atan2(pts[i + 1].x - pts[i].x).to_degrees();
                return (x, y, ang);
            }
        }
        let last = *pts.last().unwrap();
        (last.x, last.y, 0.0)
    };
    let calc_mode = attr(doc, anim, "calcMode").map(str::trim).unwrap_or("paced");
    let kp = parse_key_points(attr(doc, anim, "keyPoints"));
    let kt = parse_key_times(attr(doc, anim, "keyTimes"));
    let ks = parse_key_splines(attr(doc, anim, "keySplines"));
    let dist_frac = if let Some(ref kp) = kp {
        if kp.len() >= 2 {
            let (i0, i1, t) = sample_segment_idx(kp.len(), f, calc_mode, kt.as_deref(), ks.as_deref(), None);
            kp[i0] + (kp[i1] - kp[i0]) * t
        } else {
            f
        }
    } else {
        f
    };
    let (mut tx, mut ty, tang) = sample_at(dist_frac * total);
    if attr(doc, anim, "accumulate").map(str::trim) == Some("sum") && iter > 0 {
        let last = *pts.last().unwrap();
        tx += last.x * iter as f32;
        ty += last.y * iter as f32;
    }
    let rot_attr = attr(doc, anim, "rotate").map(str::trim).unwrap_or("0");
    let rot = if rot_attr == "auto" {
        tang
    } else if rot_attr == "auto-reverse" {
        tang + 180.0
    } else {
        rot_attr.parse::<f32>().unwrap_or(0.0)
    };
    if rot.abs() > 1e-4 {
        Some(format!("translate({tx} {ty}) rotate({rot})"))
    } else {
        Some(format!("translate({tx} {ty})"))
    }
}

/// Does a SMIL `begin` list start at a time (not only on an event)?
fn begins(v: Option<&str>) -> bool {
    let Some(v) = v else { return true };
    v.split(';').map(str::trim).any(|item| {
        let item = item.trim_start_matches(['+', '-']);
        let n = item.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        !item.is_empty() && n.parse::<f32>().is_ok() && matches!(&item[n.len()..], "" | "s" | "ms" | "min" | "h")
    })
}

fn finite_duration(v: Option<&str>) -> bool {
    v.map(str::trim).is_some_and(|d| d != "indefinite" && d.trim_end_matches(|c: char| c.is_ascii_alphabetic()).parse::<f32>().is_ok_and(|n| n > 0.0) || d.contains(':'))
}

/// The presentation properties and geometry attributes SMIL animations leave
/// on each element. When `time` is `None`, computes the settled end state
/// (for static SVG rendering). When `time` is `Some(t)`, evaluates the SMIL
/// timing and interpolation model at exact document time `t` seconds.
pub(crate) fn smil_values_at(
    doc: &Document,
    root: NodeId,
    ids: &HashMap<String, NodeId>,
    time: Option<f32>,
) -> (HashMap<NodeId, Vec<(&'static str, String)>>, HashMap<NodeId, HashMap<String, String>>) {
    let Some(t) = time else {
        return (smil_settled(doc, root, ids), HashMap::new());
    };
    // Collect all SMIL animation elements under root
    let mut anims: Vec<NodeId> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for n in doc.descendants(root) {
        let Some(e) = doc.element(n) else { continue };
        if matches!(e.name.as_str(), "set" | "animate" | "animateColor" | "animateTransform" | "animateMotion") {
            let idx = anims.len();
            anims.push(n);
            if let Some(id) = attr(doc, n, "id") {
                by_id.entry(id.to_string()).or_insert(idx);
            }
        }
    }
    if anims.is_empty() {
        return (HashMap::new(), HashMap::new());
    }
    let begin_specs: Vec<Vec<TimeSpec>> = anims
        .iter()
        .map(|&n| match attr(doc, n, "begin") {
            Some(b) => parse_time_list(b),
            None => vec![TimeSpec::Offset(0.0)],
        })
        .collect();
    let end_specs: Vec<Option<Vec<TimeSpec>>> = anims.iter().map(|&n| attr(doc, n, "end").map(parse_time_list)).collect();
    let mut all_intervals: Vec<Vec<Interval>> = vec![Vec::new(); anims.len()];
    for _ in 0..10 {
        let mut changed = false;
        for i in 0..anims.len() {
            let mut b_times = Vec::new();
            for sp in &begin_specs[i] {
                match sp {
                    TimeSpec::Offset(v) => b_times.push(*v),
                    TimeSpec::Syncbase { id, is_end, offset } => {
                        if let Some(&ri) = by_id.get(id) {
                            for iv in &all_intervals[ri] {
                                let base = if *is_end { iv.end } else { iv.begin };
                                if base.is_finite() {
                                    b_times.push(base + offset);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            let mut e_times = Vec::new();
            if let Some(es) = &end_specs[i] {
                for sp in es {
                    match sp {
                        TimeSpec::Offset(v) => e_times.push(*v),
                        TimeSpec::Syncbase { id, is_end, offset } => {
                            if let Some(&ri) = by_id.get(id) {
                                for iv in &all_intervals[ri] {
                                    let base = if *is_end { iv.end } else { iv.begin };
                                    if base.is_finite() {
                                        e_times.push(base + offset);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            let next = build_intervals(doc, anims[i], b_times, e_times, end_specs[i].is_some());
            if next.len() != all_intervals[i].len()
                || next.iter().zip(&all_intervals[i]).any(|(a, b)| (a.begin - b.begin).abs() > 1e-6 || (a.end - b.end).abs() > 1e-6)
            {
                all_intervals[i] = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // Group active/frozen animations by (target, attributeName)
    let mut props_out: HashMap<NodeId, Vec<(&'static str, String)>> = HashMap::new();
    let mut attrs_out: HashMap<NodeId, HashMap<String, String>> = HashMap::new();
    let mut grouped: HashMap<(NodeId, String), Vec<(f32, usize, NodeId, f32, u32)>> = HashMap::new();

    for (i, &n) in anims.iter().enumerate() {
        let kind = doc.element(n).unwrap().name.as_str();
        let target = match attr(doc, n, "href").or(attr(doc, n, "xlink:href")) {
            Some(h) => h.strip_prefix('#').and_then(|id| ids.get(id)).copied(),
            None => doc.parent(n),
        };
        let Some(target) = target else { continue };
        let fill = attr(doc, n, "fill").map(str::trim).unwrap_or("remove");
        let Some((begin, f, iter)) = eval_timing_at(&all_intervals[i], fill, t) else { continue };
        let attr_name = match kind {
            "animateTransform" => attr(doc, n, "attributeName").map(str::trim).unwrap_or("transform").to_string(),
            "animateMotion" => "transform".to_string(),
            _ => match attr(doc, n, "attributeName").map(str::trim) {
                Some(s) if !s.is_empty() => s.to_string(),
                _ => continue,
            },
        };
        grouped.entry((target, attr_name)).or_default().push((begin, i, n, f, iter));
    }

    for ((target, attr_name), mut items) in grouped {
        items.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut current: Option<String> = attr(doc, target, &attr_name).map(|s| s.to_string());
        let mut applied = false;

        for (_, _, n, f, iter) in items {
            let kind = doc.element(n).unwrap().name.as_str();
            if kind == "animateMotion" {
                if let Some(tf) = eval_motion_transform(doc, n, ids, f, iter) {
                    current = Some(match current {
                        Some(base) if !base.is_empty() => format!("{base} {tf}"),
                        _ => tf,
                    });
                    applied = true;
                }
                continue;
            }
            if kind == "set" {
                if let Some(to) = attr(doc, n, "to") {
                    current = Some(to.trim().to_string());
                    applied = true;
                }
                continue;
            }
            let calc_mode = attr(doc, n, "calcMode").map(str::trim).unwrap_or("linear");
            let kt = parse_key_times(attr(doc, n, "keyTimes"));
            let ks = parse_key_splines(attr(doc, n, "keySplines"));
            let accumulate = attr(doc, n, "accumulate").map(str::trim) == Some("sum");
            let additive_attr = attr(doc, n, "additive").map(str::trim) == Some("sum");

            if kind == "animateTransform" {
                let tf_type = attr(doc, n, "type").map(str::trim).unwrap_or("translate");
                let parse_tf = |s: &str| -> Option<Vec<f32>> {
                    let v = geom::numbers(s);
                    if v.is_empty() {
                        return None;
                    }
                    Some(match tf_type {
                        "translate" => vec![v[0], v.get(1).copied().unwrap_or(0.0)],
                        "scale" => vec![v[0], v.get(1).copied().unwrap_or(v[0])],
                        "rotate" => vec![v[0], v.get(1).copied().unwrap_or(0.0), v.get(2).copied().unwrap_or(0.0)],
                        _ => vec![v[0]],
                    })
                };
                let (vals, is_by, is_to): (Vec<Vec<f32>>, bool, bool) = if let Some(v) = attr(doc, n, "values") {
                    (split_values(v).into_iter().filter_map(parse_tf).collect(), false, false)
                } else if let (Some(fr), Some(to)) = (attr(doc, n, "from"), attr(doc, n, "to")) {
                    ([parse_tf(fr), parse_tf(to)].into_iter().flatten().collect(), false, false)
                } else if let (Some(fr), Some(by)) = (attr(doc, n, "from"), attr(doc, n, "by")) {
                    if let (Some(a), Some(b)) = (parse_tf(fr), parse_tf(by)) {
                        let sum: Vec<f32> = a.iter().enumerate().map(|(k, &v)| v + b.get(k).copied().unwrap_or(0.0)).collect();
                        (vec![a, sum], false, false)
                    } else {
                        (Vec::new(), false, false)
                    }
                } else if let Some(to) = attr(doc, n, "to") {
                    if let Some(b) = parse_tf(to) {
                        let zero = if tf_type == "scale" { vec![1.0, 1.0] } else { vec![0.0; b.len()] };
                        (vec![zero, b], false, true)
                    } else {
                        (Vec::new(), false, true)
                    }
                } else if let Some(by) = attr(doc, n, "by") {
                    if let Some(b) = parse_tf(by) {
                        (vec![vec![0.0; b.len()], b], true, false)
                    } else {
                        (Vec::new(), true, false)
                    }
                } else {
                    (Vec::new(), false, false)
                };
                if vals.is_empty() {
                    continue;
                }
                let (i0, i1, lt) = sample_segment_idx(vals.len(), f, calc_mode, kt.as_deref(), ks.as_deref(), None);
                let mut res: Vec<f32> = vals[i0].iter().zip(&vals[i1]).map(|(&a, &b)| a + (b - a) * lt).collect();
                if accumulate && !is_to && iter > 0 {
                    let last = vals.last().unwrap();
                    for (v, &l) in res.iter_mut().zip(last) {
                        *v += l * iter as f32;
                    }
                }
                let args_str = res.iter().map(|v| format!("{v}")).collect::<Vec<_>>().join(" ");
                let tf_str = format!("{tf_type}({args_str})");
                if is_by || (!is_to && additive_attr) {
                    current = Some(match current {
                        Some(base) if !base.is_empty() => format!("{base} {tf_str}"),
                        _ => tf_str,
                    });
                } else {
                    current = Some(tf_str);
                }
                applied = true;
                continue;
            }

            // <animate> / <animateColor>
            if is_color_prop(&attr_name) {
                let base_c = current.as_deref().and_then(parse_rgba).unwrap_or([0.0, 0.0, 0.0, 1.0]);
                let (vals, is_by, is_to): (Vec<[f32; 4]>, bool, bool) = if let Some(v) = attr(doc, n, "values") {
                    (split_values(v).into_iter().filter_map(parse_rgba).collect(), false, false)
                } else if let (Some(fr), Some(to)) = (attr(doc, n, "from"), attr(doc, n, "to")) {
                    ([parse_rgba(fr), parse_rgba(to)].into_iter().flatten().collect(), false, false)
                } else if let (Some(fr), Some(by)) = (attr(doc, n, "from"), attr(doc, n, "by")) {
                    if let (Some(a), Some(b)) = (parse_rgba(fr), parse_rgba(by)) {
                        (vec![a, [a[0] + b[0], a[1] + b[1], a[2] + b[2], (a[3] + b[3]).min(1.0)]], false, false)
                    } else {
                        (Vec::new(), false, false)
                    }
                } else if let Some(to) = attr(doc, n, "to") {
                    parse_rgba(to).map(|b| (vec![base_c, b], false, true)).unwrap_or((Vec::new(), false, true))
                } else if let Some(by) = attr(doc, n, "by") {
                    parse_rgba(by).map(|b| (vec![[0.0, 0.0, 0.0, 0.0], b], true, false)).unwrap_or((Vec::new(), true, false))
                } else {
                    (Vec::new(), false, false)
                };
                if vals.is_empty() {
                    continue;
                }
                let dists: Vec<f32> = if calc_mode == "paced" {
                    let mut d = vec![0.0f32];
                    for w in vals.windows(2) {
                        let dist = ((w[1][0] - w[0][0]).powi(2) + (w[1][1] - w[0][1]).powi(2) + (w[1][2] - w[0][2]).powi(2)).sqrt();
                        d.push(*d.last().unwrap() + dist);
                    }
                    d
                } else {
                    Vec::new()
                };
                let (i0, i1, lt) = sample_segment_idx(vals.len(), f, calc_mode, kt.as_deref(), ks.as_deref(), (!dists.is_empty()).then_some(&dists));
                let mut c = [0.0f32; 4];
                for k in 0..4 {
                    c[k] = vals[i0][k] + (vals[i1][k] - vals[i0][k]) * lt;
                }
                if accumulate && !is_to && iter > 0 {
                    let last = vals.last().unwrap();
                    for k in 0..3 {
                        c[k] += last[k] * iter as f32;
                    }
                }
                if is_by || (!is_to && additive_attr) {
                    for k in 0..3 {
                        c[k] += base_c[k];
                    }
                    c[3] = (c[3] + base_c[3]).min(1.0);
                }
                current = Some(format_rgba(c));
                applied = true;
            } else if is_numeric_attr(&attr_name) {
                let base_n = current.as_deref().and_then(parse_num_unit).map(|(v, _)| v).unwrap_or(0.0);
                let mut unit = String::new();
                let parse_n = |s: &str, u: &mut String| -> Option<f32> {
                    let (v, un) = parse_num_unit(s)?;
                    if u.is_empty() && !un.is_empty() {
                        *u = un.to_string();
                    }
                    Some(v)
                };
                let (vals, is_by, is_to): (Vec<f32>, bool, bool) = if let Some(v) = attr(doc, n, "values") {
                    (split_values(v).into_iter().filter_map(|s| parse_n(s, &mut unit)).collect(), false, false)
                } else if let (Some(fr), Some(to)) = (attr(doc, n, "from"), attr(doc, n, "to")) {
                    ([parse_n(fr, &mut unit), parse_n(to, &mut unit)].into_iter().flatten().collect(), false, false)
                } else if let (Some(fr), Some(by)) = (attr(doc, n, "from"), attr(doc, n, "by")) {
                    if let (Some(a), Some(b)) = (parse_n(fr, &mut unit), parse_n(by, &mut unit)) {
                        (vec![a, a + b], false, false)
                    } else {
                        (Vec::new(), false, false)
                    }
                } else if let Some(to) = attr(doc, n, "to") {
                    parse_n(to, &mut unit).map(|b| (vec![base_n, b], false, true)).unwrap_or((Vec::new(), false, true))
                } else if let Some(by) = attr(doc, n, "by") {
                    parse_n(by, &mut unit).map(|b| (vec![0.0, b], true, false)).unwrap_or((Vec::new(), true, false))
                } else {
                    (Vec::new(), false, false)
                };
                if vals.is_empty() {
                    continue;
                }
                let dists: Vec<f32> = if calc_mode == "paced" {
                    let mut d = vec![0.0f32];
                    for w in vals.windows(2) {
                        d.push(*d.last().unwrap() + (w[1] - w[0]).abs());
                    }
                    d
                } else {
                    Vec::new()
                };
                let (i0, i1, lt) = sample_segment_idx(vals.len(), f, calc_mode, kt.as_deref(), ks.as_deref(), (!dists.is_empty()).then_some(&dists));
                let mut val = vals[i0] + (vals[i1] - vals[i0]) * lt;
                if accumulate && !is_to && iter > 0 {
                    val += vals.last().unwrap() * iter as f32;
                }
                if is_by || (!is_to && additive_attr) {
                    val += base_n;
                }
                current = Some(format!("{val}{unit}"));
                applied = true;
            } else if matches!(attr_name.as_str(), "viewBox" | "points") {
                let base_v = current.as_deref().map(geom::numbers).unwrap_or_default();
                let (vals, is_by, is_to): (Vec<Vec<f32>>, bool, bool) = if let Some(v) = attr(doc, n, "values") {
                    (split_values(v).into_iter().map(geom::numbers).collect(), false, false)
                } else if let (Some(fr), Some(to)) = (attr(doc, n, "from"), attr(doc, n, "to")) {
                    (vec![geom::numbers(fr), geom::numbers(to)], false, false)
                } else if let (Some(fr), Some(by)) = (attr(doc, n, "from"), attr(doc, n, "by")) {
                    let (a, b) = (geom::numbers(fr), geom::numbers(by));
                    let sum: Vec<f32> = a.iter().zip(&b).map(|(&x, &y)| x + y).collect();
                    (vec![a, sum], false, false)
                } else if let Some(to) = attr(doc, n, "to") {
                    (vec![base_v.clone(), geom::numbers(to)], false, true)
                } else if let Some(by) = attr(doc, n, "by") {
                    let b = geom::numbers(by);
                    (vec![vec![0.0; b.len()], b], true, false)
                } else {
                    (Vec::new(), false, false)
                };
                if vals.is_empty() || vals[0].is_empty() {
                    continue;
                }
                let (i0, i1, lt) = sample_segment_idx(vals.len(), f, calc_mode, kt.as_deref(), ks.as_deref(), None);
                let mut res: Vec<f32> = if vals[i0].len() == vals[i1].len() {
                    vals[i0].iter().zip(&vals[i1]).map(|(&a, &b)| a + (b - a) * lt).collect()
                } else if lt < 0.5 {
                    vals[i0].clone()
                } else {
                    vals[i1].clone()
                };
                if accumulate && !is_to && iter > 0 && res.len() == vals.last().unwrap().len() {
                    for (v, &l) in res.iter_mut().zip(vals.last().unwrap()) {
                        *v += l * iter as f32;
                    }
                }
                if (is_by || (!is_to && additive_attr)) && res.len() == base_v.len() {
                    for (v, &b) in res.iter_mut().zip(&base_v) {
                        *v += b;
                    }
                }
                current = Some(res.iter().map(|v| format!("{v}")).collect::<Vec<_>>().join(" "));
                applied = true;
            } else {
                // Discrete / string property (display, visibility, d fallback, etc.)
                let raw_vals: Vec<&str> = if let Some(v) = attr(doc, n, "values") {
                    split_values(v)
                } else if let (Some(fr), Some(to)) = (attr(doc, n, "from"), attr(doc, n, "to")) {
                    vec![fr.trim(), to.trim()]
                } else if let Some(to) = attr(doc, n, "to") {
                    vec![current.as_deref().unwrap_or(""), to.trim()]
                } else {
                    Vec::new()
                };
                if raw_vals.is_empty() {
                    continue;
                }
                let (i0, _, _) = sample_segment_idx(raw_vals.len(), f, "discrete", kt.as_deref(), None, None);
                current = Some(raw_vals[i0].to_string());
                applied = true;
            }
        }

        if applied {
            if let Some(val) = current {
                if let Some(&prop) = PROPERTIES.iter().find(|p| **p == attr_name && !p.starts_with("animation")) {
                    props_out.entry(target).or_default().push((prop, val.clone()));
                }
                attrs_out.entry(target).or_default().insert(attr_name, val);
            }
        }
    }
    (props_out, attrs_out)
}

/// Settled `viewBox` from a SMIL `<set>`/`<animate>` targeting `root` (e.g.
/// `<set attributeName="viewBox" to="50 0 50 100" begin="0.2s" fill="freeze"/>`).
pub(crate) fn settled_view_box(doc: &Document, root: NodeId) -> Option<[f32; 4]> {
    let mut result = None;
    for n in doc.descendants(root) {
        let Some(e) = doc.element(n) else { continue };
        let kind = e.name.as_str();
        if !matches!(kind, "set" | "animate") {
            continue;
        }
        let a = |name: &str| attr(doc, n, name);
        if a("attributeName").map(str::trim) != Some("viewBox") {
            continue;
        }
        // Must target `root` (either direct child with no href, or matching #id).
        let targets_root = match a("href").or(a("xlink:href")) {
            Some(h) => h.strip_prefix('#').is_some_and(|id| attr(doc, root, "id").map(str::trim) == Some(id)),
            None => doc.parent(n) == Some(root),
        };
        if !targets_root || !begins(a("begin")) {
            continue;
        }
        let finite = finite_duration(a("dur")) && a("repeatCount").is_none_or(|r| r.trim() != "indefinite") && a("repeatDur").is_none_or(|r| r.trim() != "indefinite");
        let frozen = a("fill").map(str::trim) == Some("freeze");
        let holds = match kind {
            "set" => !finite_duration(a("dur")) && a("end").is_none() || (frozen && finite),
            _ => frozen && finite,
        };
        if !holds {
            continue;
        }
        let value = match a("values") {
            Some(list) => list.split(';').map(str::trim).rfind(|v| !v.is_empty()),
            None => a("to").map(str::trim),
        };
        if let Some(v) = value {
            let nums = geom::numbers(v);
            if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                result = Some([nums[0], nums[1], nums[2], nums[3]]);
            }
        }
    }
    result
}

/// Settled end-state SMIL values when rendering a static SVG without a document time.
fn smil_settled(doc: &Document, root: NodeId, ids: &HashMap<String, NodeId>) -> HashMap<NodeId, Vec<(&'static str, String)>> {
    let mut out: HashMap<NodeId, Vec<(&'static str, String)>> = HashMap::new();
    for n in doc.descendants(root) {
        let Some(e) = doc.element(n) else { continue };
        let kind = e.name.as_str();
        if !matches!(kind, "set" | "animate" | "animateColor" | "animateTransform") {
            continue;
        }
        let a = |name: &str| attr(doc, n, name);
        let target = match a("href").or(a("xlink:href")) {
            Some(h) => h.strip_prefix('#').and_then(|id| ids.get(id)).copied(),
            None => doc.parent(n),
        };
        let Some(target) = target else { continue };
        let name = if kind == "animateTransform" { Some("transform") } else { a("attributeName").and_then(|n| PROPERTIES.iter().copied().find(|p| *p == n.trim() && !p.starts_with("animation"))) };
        let Some(property) = name else { continue };
        if !begins(a("begin")) {
            continue;
        }
        let finite = finite_duration(a("dur")) && a("repeatCount").is_none_or(|r| r.trim() != "indefinite") && a("repeatDur").is_none_or(|r| r.trim() != "indefinite");
        let frozen = a("fill").map(str::trim) == Some("freeze");
        let holds = match kind {
            // Without a duration a <set> stays in effect.
            "set" => !finite_duration(a("dur")) && a("end").is_none() || (frozen && finite),
            _ => frozen && finite,
        };
        if !holds {
            continue;
        }
        let value = match a("values") {
            Some(list) => list.split(';').map(str::trim).rfind(|v| !v.is_empty()),
            None => a("to").map(str::trim),
        };
        let Some(value) = value else { continue };
        let value = if kind == "animateTransform" {
            let t = format!("{}({value})", a("type").map(str::trim).unwrap_or("translate"));
            if a("additive").map(str::trim) == Some("sum") {
                match attr(doc, target, "transform") {
                    Some(base) => format!("{base} {t}"),
                    None => t,
                }
            } else {
                t
            }
        } else {
            value.to_string()
        };
        out.entry(target).or_default().push((property, value));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Svg;

    #[test]
    fn clock_value_parsing() {
        assert_eq!(parse_clock_value("2.5s", false), Some(2.5));
        assert_eq!(parse_clock_value("500ms", false), Some(0.5));
        assert_eq!(parse_clock_value("1.5min", false), Some(90.0));
        assert_eq!(parse_clock_value("1h", false), Some(3600.0));
        assert_eq!(parse_clock_value("01:30", false), Some(90.0));
        assert_eq!(parse_clock_value("01:02:03.5", false), Some(3723.5));
        assert_eq!(parse_clock_value("indefinite", false), Some(f32::INFINITY));
        assert_eq!(parse_clock_value("-1s", true), Some(-1.0));
        assert_eq!(parse_clock_value("-1s", false), None);
    }

    #[test]
    fn smil_time_sampled_animate_and_transform() {
        let svg = Svg::parse(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="20">
              <rect id="r1" x="0" y="0" width="20" height="20" fill="#ff0000">
                <animate attributeName="x" from="0" to="80" begin="0s" dur="4s" fill="freeze"/>
                <animate attributeName="fill" from="#ff0000" to="#0000ff" begin="0s" dur="4s" fill="freeze"/>
              </rect>
            </svg>"##,
        )
        .unwrap();
        // At t = 2s: x = 40..60, fill = rgb(128, 0, 128)
        let img = svg.render_at(100, 20, 2.0);
        let px = |x: u32, y: u32| {
            let i = (y * img.width + x) as usize * 4;
            [img.rgba[i], img.rgba[i + 1], img.rgba[i + 2], img.rgba[i + 3]]
        };
        assert_eq!(px(10, 10)[3], 0, "rect has moved past x=10 at t=2s");
        let mid = px(50, 10);
        assert!((mid[0] as i32 - 128).abs() <= 2 && mid[1] == 0 && (mid[2] as i32 - 128).abs() <= 2 && mid[3] == 255);
        // At t = 5s (frozen): x = 80..100, fill = blue
        let img_end = svg.render_at(100, 20, 5.0);
        let i = (10 * img_end.width + 90) as usize * 4;
        assert_eq!([img_end.rgba[i], img_end.rgba[i + 1], img_end.rgba[i + 2], img_end.rgba[i + 3]], [0, 0, 255, 255]);
    }

    #[test]
    fn smil_calc_mode_spline_and_accumulate() {
        let doc = slop_html::parse(
            r##"<svg xmlns="http://www.w3.org/2000/svg">
              <rect id="r" width="20" height="10">
                <animate attributeName="width" dur="2s" values="0; 30; 20" accumulate="sum" repeatCount="5" fill="freeze"/>
              </rect>
              <rect id="s" x="100" width="10" height="10">
                <animate attributeName="x" from="100" to="0" begin="0s" dur="4s" keyTimes="0;1" keySplines="0.25 .5 .25 0.85" calcMode="spline"/>
              </rect>
            </svg>"##,
        );
        let root = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        let mut ids = HashMap::new();
        for n in doc.descendants(Document::ROOT) {
            if let Some(id) = attr(&doc, n, "id") {
                ids.insert(id.to_string(), n);
            }
        }
        let (_, attrs_mid) = smil_values_at(&doc, root, &ids, Some(2.0));
        let s_x: f32 = attrs_mid[&ids["s"]]["x"].parse().unwrap();
        assert!((s_x - 18.8).abs() < 1.0, "spline x at t=2s expected ~18.8, got {s_x}");
        let (_, attrs_end) = smil_values_at(&doc, root, &ids, Some(10.5));
        let r_w: f32 = attrs_end[&ids["r"]]["width"].parse().unwrap();
        assert!((r_w - 100.0).abs() < 0.5, "accumulated width at t=10.5s expected 100, got {r_w}");
    }

    #[test]
    fn smil_syncbase_escaped_dots_keypoints_and_settled_viewbox() {
        // Escaped dots in syncbase IDs
        let specs = parse_time_list(r"my\.anim.begin; a\.b\.c.end+1s");
        assert_eq!(specs.len(), 2);
        match &specs[0] {
            TimeSpec::Syncbase { id, is_end, offset } => {
                assert_eq!(id, "my.anim");
                assert!(!is_end);
                assert_eq!(*offset, 0.0);
            }
            other => panic!("expected Syncbase, got {other:?}"),
        }
        match &specs[1] {
            TimeSpec::Syncbase { id, is_end, offset } => {
                assert_eq!(id, "a.b.c");
                assert!(*is_end);
                assert_eq!(*offset, 1.0);
            }
            other => panic!("expected Syncbase, got {other:?}"),
        }

        // Non-monotonic keyPoints and trailing semicolon
        assert_eq!(parse_key_points(Some("1; 0.25; 0;")), Some(vec![1.0, 0.25, 0.0]));
        assert_eq!(parse_key_points(Some("1.5; 0")), None);

        // keySplines rejects y outside [0, 1]
        assert!(parse_key_splines(Some("0 -1 1 1")).is_none());
        assert!(parse_key_splines(Some("0 0 1 2")).is_none());
        assert!(parse_key_splines(Some("0.25 0.5 0.75 1")).is_some());

        // Settled viewBox from <set>
        let doc = slop_html::parse(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
              <set attributeName="viewBox" to="50 0 50 100" begin="0.2s" fill="freeze"/>
            </svg>"##,
        );
        let root = doc.descendants(Document::ROOT).find(|&n| doc.element(n).is_some_and(|e| e.name == "svg")).unwrap();
        assert_eq!(settled_view_box(&doc, root), Some([50.0, 0.0, 50.0, 100.0]));
    }
}
