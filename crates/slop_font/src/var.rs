//! Font variations (OpenType font variations): the `fvar` axes, `avar`
//! coordinate mapping, `gvar` glyph deltas (with interpolation of untouched
//! points), and item variation stores as used by `HVAR` and `CFF2`.
//!
//! Coordinates are kept normalised: -1.0 at an axis minimum, 0.0 at its
//! default and 1.0 at its maximum.

use crate::{rd_i16, rd_u16, rd_u32};

/// One axis of a variable font, in user units (`wght` 100..900 and so on).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VariationAxis {
    pub tag: [u8; 4],
    pub min: f32,
    pub default: f32,
    pub max: f32,
}

/// Font-wide metrics in font units, evaluated at a variation instance with
/// `MVAR` deltas applied when present.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VarMetrics {
    pub ascender: f32,
    pub descender: f32,
    pub line_gap: f32,
    pub x_height: Option<f32>,
    pub cap_height: Option<f32>,
    pub underline_offset: Option<f32>,
    pub underline_size: Option<f32>,
    pub strikeout_offset: Option<f32>,
    pub strikeout_size: Option<f32>,
}

fn fixed(d: &[u8], o: usize) -> Option<f32> {
    Some(rd_u32(d, o)? as i32 as f32 / 65536.0)
}

fn f2dot14(d: &[u8], o: usize) -> Option<f32> {
    Some(rd_i16(d, o)? as f32 / 16384.0)
}

/// The axes of the `fvar` table at `t`.
pub(crate) fn axes(d: &[u8], t: usize) -> Vec<VariationAxis> {
    let parse = || -> Option<Vec<VariationAxis>> {
        let start = t + rd_u16(d, t + 4)? as usize;
        let count = rd_u16(d, t + 8)? as usize;
        let size = rd_u16(d, t + 10)? as usize;
        if size < 20 {
            return None;
        }
        let mut axes = Vec::with_capacity(count.min(64));
        for i in 0..count.min(64) {
            let a = start + i * size;
            let tag = d.get(a..a + 4)?.try_into().ok()?;
            let (min, default, max) = (fixed(d, a + 4)?, fixed(d, a + 8)?, fixed(d, a + 12)?);
            if !(min <= default && default <= max) {
                return None;
            }
            axes.push(VariationAxis { tag, min, default, max });
        }
        Some(axes)
    };
    parse().unwrap_or_default()
}

/// Normalise a user-space value on `axis`, then map it through the axis'
/// `avar` segment map (`avar` at `avar`, axis number `index`).
pub(crate) fn normalize(d: &[u8], axis: &VariationAxis, value: f32, avar: Option<usize>, index: usize) -> f32 {
    let v = value.clamp(axis.min, axis.max);
    let mut n = if v < axis.default {
        (v - axis.default) / (axis.default - axis.min)
    } else if v > axis.default {
        (v - axis.default) / (axis.max - axis.default)
    } else {
        0.0
    };
    if let Some(mapped) = avar.and_then(|t| avar_map(d, t, index, n)) {
        n = mapped;
    }
    // Coordinates are F2Dot14 numbers.
    (n.clamp(-1.0, 1.0) * 16384.0).round() / 16384.0
}

fn avar_map(d: &[u8], t: usize, index: usize, n: f32) -> Option<f32> {
    let axis_count = rd_u16(d, t + 6)? as usize;
    if index >= axis_count {
        return None;
    }
    let mut p = t + 8;
    for _ in 0..index {
        p += 2 + 4 * rd_u16(d, p)? as usize;
    }
    let count = rd_u16(d, p)? as usize;
    let map: Vec<(f32, f32)> =
        (0..count).map(|i| Some((f2dot14(d, p + 2 + 4 * i)?, f2dot14(d, p + 4 + 4 * i)?))).collect::<Option<_>>()?;
    if map.len() < 2 {
        return None;
    }
    let k = map.iter().position(|&(from, _)| from >= n)?;
    if k == 0 || map[k].0 == n {
        return Some(map[k].1);
    }
    let (a, b) = (map[k - 1], map[k]);
    Some(a.1 + (b.1 - a.1) * (n - a.0) / (b.0 - a.0))
}

/// Apply OpenType `avar` version 2.0 multi-axis coordinate warping
/// (`axisIndexMap` + `varStore`) after v1 segment mapping.
pub(crate) fn avar_v2_apply(d: &[u8], t: usize, coords: &mut [f32]) {
    let Some(major) = rd_u16(d, t) else { return };
    if major < 2 {
        return;
    }
    let Some(axis_count) = rd_u16(d, t + 6).map(|n| n as usize) else { return };
    let mut p = t + 8;
    for _ in 0..axis_count {
        let Some(cnt) = rd_u16(d, p) else { return };
        p += 2 + 4 * cnt as usize;
    }
    let Some(index_map_off) = rd_u32(d, p).map(|o| o as usize) else { return };
    let Some(var_store_off) = rd_u32(d, p + 4).map(|o| o as usize) else { return };
    if var_store_off == 0 {
        return;
    }
    let store = t + var_store_off;
    let orig = coords.to_vec();
    for (i, out) in coords.iter_mut().enumerate().take(axis_count) {
        let (outer, inner) = if index_map_off != 0 {
            match delta_set_index(d, t + index_map_off, i as u32) {
                Some(pair) => pair,
                None => continue,
            }
        } else {
            (0, i as u16)
        };
        if let Some(delta) = item_delta(d, store, outer, inner, &orig) {
            let warped = (orig[i] + delta / 16384.0).clamp(-1.0, 1.0);
            *out = (warped * 16384.0).round() / 16384.0;
        }
    }
}

/// How much a region (per axis: start, peak, end) applies at `coords`.
fn region_scalar(coords: &[f32], axes: usize, region: impl Fn(usize) -> Option<(f32, f32, f32)>) -> f32 {
    let mut scalar = 1.0;
    for i in 0..axes {
        let Some((start, peak, end)) = region(i) else { return 0.0 };
        let v = coords.get(i).copied().unwrap_or(0.0);
        if peak == 0.0 || v == peak || start > peak || peak > end || (start < 0.0 && end > 0.0) {
            continue;
        }
        if v < start || v > end {
            return 0.0;
        }
        scalar *= if v < peak { (v - start) / (peak - start) } else { (end - v) / (end - peak) };
    }
    scalar
}

/// An ItemVariationStore at `t`: the delta of item (`outer`, `inner`).
pub(crate) fn item_delta(d: &[u8], t: usize, outer: u16, inner: u16, coords: &[f32]) -> Option<f32> {
    let regions = t + rd_u32(d, t + 2)? as usize;
    if outer >= rd_u16(d, t + 6)? {
        return None;
    }
    let data = t + rd_u32(d, t + 8 + 4 * outer as usize)? as usize;
    let scalars = region_scalars(d, regions, data, coords)?;
    item_delta_with(d, data, inner, &scalars)
}

/// The scalar of each region an ItemVariationData at `data` refers to.
pub(crate) fn region_scalars(d: &[u8], regions: usize, data: usize, coords: &[f32]) -> Option<Vec<f32>> {
    let axes = rd_u16(d, regions)? as usize;
    let region_count = rd_u16(d, regions + 2)?;
    let index_count = rd_u16(d, data + 4)? as usize;
    let mut scalars = Vec::with_capacity(index_count);
    for k in 0..index_count {
        let region = rd_u16(d, data + 6 + 2 * k)?;
        if region >= region_count {
            scalars.push(0.0);
            continue;
        }
        let at = regions + 4 + region as usize * axes * 6;
        scalars.push(region_scalar(coords, axes, |i| {
            let r = at + 6 * i;
            Some((f2dot14(d, r)?, f2dot14(d, r + 2)?, f2dot14(d, r + 4)?))
        }));
    }
    Some(scalars)
}

/// The delta of row `inner` of the ItemVariationData at `data`, given the
/// scalars of its regions.
pub(crate) fn item_delta_with(d: &[u8], data: usize, inner: u16, scalars: &[f32]) -> Option<f32> {
    let items = rd_u16(d, data)?;
    if inner >= items {
        return None;
    }
    let word_count = rd_u16(d, data + 2)?;
    let long = word_count & 0x8000 != 0;
    let words = (word_count & 0x7FFF) as usize;
    let index_count = rd_u16(d, data + 4)? as usize;
    let (big, small) = if long { (4, 2) } else { (2, 1) };
    let row_size = words * big + index_count.saturating_sub(words) * small;
    let row = data + 6 + 2 * index_count + inner as usize * row_size;
    let mut delta = 0.0;
    let mut p = row;
    for (k, &scalar) in scalars.iter().enumerate().take(index_count) {
        let value = if k < words {
            p += big;
            if long { rd_u32(d, p - 4)? as i32 } else { rd_i16(d, p - 2)? as i32 }
        } else {
            p += small;
            if long { rd_i16(d, p - 2)? as i32 } else { *d.get(p - 1)? as i8 as i32 }
        };
        delta += scalar * value as f32;
    }
    Some(delta)
}

/// Map `index` through the DeltaSetIndexMap at `t` to (outer, inner).
pub(crate) fn delta_set_index(d: &[u8], t: usize, index: u32) -> Option<(u16, u16)> {
    let format = *d.get(t)?;
    let entry_format = *d.get(t + 1)?;
    let (count, data) = match format {
        0 => (rd_u16(d, t + 2)? as u32, t + 4),
        1 => (rd_u32(d, t + 2)?, t + 6),
        _ => return None,
    };
    if count == 0 {
        return None;
    }
    let index = index.min(count - 1) as usize;
    let size = ((entry_format >> 4) & 3) as usize + 1;
    let inner_bits = (entry_format & 0x0F) as u32 + 1;
    let bytes = d.get(data + index * size..data + (index + 1) * size)?;
    let value = bytes.iter().fold(0u32, |v, &b| (v << 8) | b as u32);
    Some(((value >> inner_bits) as u16, (value & ((1 << inner_bits) - 1)) as u16))
}

/// The advance width delta of `glyph` from the `HVAR` table at `t`.
pub(crate) fn hvar_advance(d: &[u8], t: usize, glyph: u16, coords: &[f32]) -> Option<f32> {
    let store = t + rd_u32(d, t + 4)? as usize;
    let mapping = rd_u32(d, t + 8)? as usize;
    let (outer, inner) = if mapping != 0 { delta_set_index(d, t + mapping, glyph as u32)? } else { (0, glyph) };
    item_delta(d, store, outer, inner, coords)
}

/// Evaluate one mapping field of the `VVAR` table at `t`.
/// `VVAR` header layout (version 1.0):
/// +0: majorVersion (u16), +2: minorVersion (u16),
/// +4: itemVariationStoreOffset (Offset32),
/// +8: advanceHeightMappingOffset (Offset32, NULL -> direct `(0, glyph)`),
/// +12: tsbMappingOffset (Offset32, may be NULL),
/// +16: bsbMappingOffset (Offset32, may be NULL),
/// +20: vOrgMappingOffset (Offset32, may be NULL).
fn vvar_delta(d: &[u8], t: usize, mapping_field: usize, direct_if_null: bool, glyph: u16, coords: &[f32]) -> Option<f32> {
    if rd_u16(d, t)? != 1 {
        return None;
    }
    let store_off = rd_u32(d, t + 4)? as usize;
    if store_off == 0 {
        return None;
    }
    let store = t + store_off;
    let mapping = rd_u32(d, t + mapping_field)? as usize;
    let (outer, inner) = if mapping != 0 {
        delta_set_index(d, t + mapping, glyph as u32)?
    } else if direct_if_null {
        (0, glyph)
    } else {
        return None;
    };
    item_delta(d, store, outer, inner, coords)
}

/// Vertical advance height delta of `glyph` from the `VVAR` table at `t`.
pub(crate) fn vvar_advance_height(d: &[u8], t: usize, glyph: u16, coords: &[f32]) -> Option<f32> {
    vvar_delta(d, t, 8, true, glyph, coords)
}

/// Top side bearing delta of `glyph` from the `VVAR` table at `t`.
pub(crate) fn vvar_tsb(d: &[u8], t: usize, glyph: u16, coords: &[f32]) -> Option<f32> {
    vvar_delta(d, t, 12, false, glyph, coords)
}

/// Bottom side bearing delta of `glyph` from the `VVAR` table at `t`.
pub(crate) fn vvar_bsb(d: &[u8], t: usize, glyph: u16, coords: &[f32]) -> Option<f32> {
    vvar_delta(d, t, 16, false, glyph, coords)
}

/// Vertical origin Y-coordinate delta of `glyph` from the `VVAR` table at `t`.
pub(crate) fn vvar_vorg(d: &[u8], t: usize, glyph: u16, coords: &[f32]) -> Option<f32> {
    vvar_delta(d, t, 20, false, glyph, coords)
}

/// The delta of the font-wide metric `tag` (such as `hasc`) from the
/// `MVAR` table at `t`.
pub(crate) fn mvar_delta(d: &[u8], t: usize, tag: &[u8; 4], coords: &[f32]) -> Option<f32> {
    if rd_u16(d, t)? != 1 {
        return None;
    }
    let size = rd_u16(d, t + 6)? as usize;
    let count = rd_u16(d, t + 8)? as usize;
    let store = rd_u16(d, t + 10)? as usize;
    if size < 8 || store == 0 {
        return None;
    }
    let key = u32::from_be_bytes(*tag);
    let (mut lo, mut hi) = (0, count);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let rec = t + 12 + size * mid;
        let found = rd_u32(d, rec)?;
        if found < key {
            lo = mid + 1;
        } else if found > key {
            hi = mid;
        } else {
            return item_delta(d, t + store, rd_u16(d, rec + 4)?, rd_u16(d, rec + 6)?, coords);
        }
    }
    None
}

/// Read packed point numbers at `*p`. `None` in the result means "all points".
fn packed_points(d: &[u8], p: &mut usize) -> Option<Option<Vec<u16>>> {
    let first = *d.get(*p)? as usize;
    *p += 1;
    if first == 0 {
        return Some(None);
    }
    let count = if first & 0x80 != 0 {
        let second = *d.get(*p)? as usize;
        *p += 1;
        ((first & 0x7F) << 8) | second
    } else {
        first
    };
    let mut points = Vec::with_capacity(count);
    let mut last = 0u16;
    while points.len() < count {
        let control = *d.get(*p)?;
        *p += 1;
        let run = (control & 0x7F) as usize + 1;
        for _ in 0..run.min(count - points.len()) {
            let step = if control & 0x80 != 0 {
                *p += 2;
                rd_u16(d, *p - 2)?
            } else {
                *p += 1;
                *d.get(*p - 1)? as u16
            };
            last = last.wrapping_add(step);
            points.push(last);
        }
    }
    Some(Some(points))
}

/// Read `count` packed deltas at `*p`.
fn packed_deltas(d: &[u8], p: &mut usize, count: usize) -> Option<Vec<f32>> {
    let mut deltas = Vec::with_capacity(count);
    while deltas.len() < count {
        let control = *d.get(*p)?;
        *p += 1;
        let run = ((control & 0x3F) as usize + 1).min(count - deltas.len());
        match control & 0xC0 {
            0x80 => deltas.extend(std::iter::repeat_n(0.0, run)),
            0x40 => {
                for _ in 0..run {
                    deltas.push(rd_i16(d, *p)? as f32);
                    *p += 2;
                }
            }
            0xC0 => {
                for _ in 0..run {
                    deltas.push(rd_u32(d, *p)? as i32 as f32);
                    *p += 4;
                }
            }
            _ => {
                for _ in 0..run {
                    deltas.push(*d.get(*p)? as i8 as f32);
                    *p += 1;
                }
            }
        }
    }
    Some(deltas)
}

/// The `gvar` deltas of `glyph` at `coords`, one per point of `original`
/// (which includes the four phantom points). Points that a tuple leaves out
/// are interpolated within the contours ending at `ends`; for composite
/// glyphs `ends` is empty and they keep a zero delta.
pub(crate) fn glyph_deltas(
    d: &[u8],
    gvar: usize,
    glyph: u16,
    coords: &[f32],
    original: &[(f32, f32)],
    ends: &[usize],
) -> Option<Vec<(f32, f32)>> {
    let axes = rd_u16(d, gvar + 4)? as usize;
    let shared_count = rd_u16(d, gvar + 6)? as usize;
    let shared = gvar + rd_u32(d, gvar + 8)? as usize;
    let glyph_count = rd_u16(d, gvar + 12)?;
    let long_offsets = rd_u16(d, gvar + 14)? & 1 != 0;
    let array = gvar + rd_u32(d, gvar + 16)? as usize;
    if glyph >= glyph_count {
        return None;
    }
    let offset = |i: usize| -> Option<usize> {
        if long_offsets { rd_u32(d, gvar + 20 + 4 * i).map(|v| v as usize) } else { rd_u16(d, gvar + 20 + 2 * i).map(|v| 2 * v as usize) }
    };
    let (start, end) = (offset(glyph as usize)?, offset(glyph as usize + 1)?);
    if end <= start {
        return None;
    }
    let data = array + start;
    let data_end = array + end;
    let d = d.get(..data_end)?;

    let n = original.len();
    let mut total = vec![(0.0f32, 0.0f32); n];
    let header = rd_u16(d, data)?;
    let tuple_count = (header & 0x0FFF) as usize;
    let mut serialized = data + rd_u16(d, data + 2)? as usize;
    let shared_points = if header & 0x8000 != 0 { packed_points(d, &mut serialized)? } else { None };
    let mut h = data + 4;
    for _ in 0..tuple_count {
        let size = rd_u16(d, h)? as usize;
        let index = rd_u16(d, h + 2)?;
        h += 4;
        let peak_at = if index & 0x8000 != 0 {
            h += 2 * axes;
            h - 2 * axes
        } else {
            let i = (index & 0x0FFF) as usize;
            if i >= shared_count {
                return None;
            }
            shared + 2 * axes * i
        };
        let intermediate = if index & 0x4000 != 0 {
            h += 4 * axes;
            Some(h - 4 * axes)
        } else {
            None
        };
        let tuple_data = serialized;
        serialized += size;
        let scalar = region_scalar(coords, axes, |i| {
            let peak = f2dot14(d, peak_at + 2 * i)?;
            Some(match intermediate {
                Some(m) => (f2dot14(d, m + 2 * i)?, peak, f2dot14(d, m + 2 * (axes + i))?),
                // Without an explicit region, a tuple spans from 0 to its peak.
                None => (peak.min(0.0), peak, peak.max(0.0)),
            })
        });
        if scalar == 0.0 {
            continue;
        }
        let mut p = tuple_data;
        let points = if index & 0x2000 != 0 { packed_points(d, &mut p)? } else { shared_points.clone() };
        let count = points.as_ref().map_or(n, |pts| pts.len());
        let xs = packed_deltas(d, &mut p, count)?;
        let ys = packed_deltas(d, &mut p, count)?;
        match points {
            None => {
                for (k, t) in total.iter_mut().enumerate() {
                    t.0 += scalar * xs[k];
                    t.1 += scalar * ys[k];
                }
            }
            Some(points) => {
                let mut deltas = vec![(0.0f32, 0.0f32); n];
                let mut touched = vec![false; n];
                for (k, &pt) in points.iter().enumerate() {
                    if let Some(slot) = deltas.get_mut(pt as usize) {
                        *slot = (xs[k], ys[k]);
                        touched[pt as usize] = true;
                    }
                }
                interpolate_untouched(original, ends, &mut deltas, &touched);
                for (t, delta) in total.iter_mut().zip(&deltas) {
                    t.0 += scalar * delta.0;
                    t.1 += scalar * delta.1;
                }
            }
        }
    }
    Some(total)
}

/// Infer deltas of untouched points of each contour from the nearest
/// touched points before and after them ("IUP").
fn interpolate_untouched(original: &[(f32, f32)], ends: &[usize], deltas: &mut [(f32, f32)], touched: &[bool]) {
    let mut start = 0;
    for &end in ends {
        if end < start || end >= deltas.len() {
            break;
        }
        let contour: Vec<usize> = (start..=end).filter(|&i| touched[i]).collect();
        match contour.len() {
            0 => {}
            1 => {
                let delta = deltas[contour[0]];
                deltas[start..=end].fill(delta);
            }
            count => {
                for k in 0..count {
                    let (a, b) = (contour[k], contour[(k + 1) % count]);
                    // The untouched points strictly between a and b, going round.
                    let mut i = if a == end { start } else { a + 1 };
                    while i != b {
                        deltas[i] = (
                            interpolate(original[a].0, original[b].0, deltas[a].0, deltas[b].0, original[i].0),
                            interpolate(original[a].1, original[b].1, deltas[a].1, deltas[b].1, original[i].1),
                        );
                        i = if i == end { start } else { i + 1 };
                    }
                }
            }
        }
        start = end + 1;
    }
}

fn interpolate(o1: f32, o2: f32, d1: f32, d2: f32, o: f32) -> f32 {
    if o1 == o2 {
        return if d1 == d2 { d1 } else { 0.0 };
    }
    let ((lo, dlo), (hi, dhi)) = if o1 < o2 { ((o1, d1), (o2, d2)) } else { ((o2, d2), (o1, d1)) };
    if o <= lo {
        dlo
    } else if o >= hi {
        dhi
    } else {
        dlo + (o - lo) * (dhi - dlo) / (hi - lo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untouched_points_are_interpolated() {
        // A contour of four points along x; points 0 and 3 move by 10 and 20.
        let original = [(0.0, 0.0), (10.0, 0.0), (20.0, 0.0), (30.0, 0.0)];
        let mut deltas = [(10.0, 0.0), (0.0, 0.0), (0.0, 0.0), (20.0, 4.0)];
        let touched = [true, false, false, true];
        interpolate_untouched(&original, &[3], &mut deltas, &touched);
        assert!((deltas[1].0 - 13.333).abs() < 0.01 && (deltas[2].0 - 16.667).abs() < 0.01);
        // y: both reference points have y = 0, with different deltas, so 0.
        assert_eq!(deltas[1].1, 0.0);
    }

    #[test]
    fn packed_numbers() {
        // Points: count 3, one run of 3 bytes: 1, +2, +3 -> 1, 3, 6.
        let d = [3, 2, 1, 2, 3];
        let mut p = 0;
        assert_eq!(packed_points(&d, &mut p), Some(Some(vec![1, 3, 6])));
        assert_eq!(p, 5);
        // Deltas: two zeros, then one word -300, then two bytes -1, 5.
        let d = [0x81, 0x40, 0xFE, 0xD4, 0x01, 0xFF, 0x05];
        let mut p = 0;
        assert_eq!(packed_deltas(&d, &mut p, 5), Some(vec![0.0, 0.0, -300.0, -1.0, 5.0]));
    }

    #[test]
    fn mvar_and_item_variation_store() {
        let words = |v: &[u16]| -> Vec<u8> { v.iter().flat_map(|w| w.to_be_bytes()).collect() };
        // MVAR: one record, `hasc` -> item (0, 0).
        let mut d = words(&[1, 0, 0, 8, 1, 20]);
        d.extend(b"hasc");
        d.extend(words(&[0, 0]));
        // ItemVariationStore at 20: one region peaking at 1.0 on one axis,
        // one data set with a byte delta of 50, then a second item of -20.
        d.extend(words(&[1, 0, 12, 1, 0, 22]));
        d.extend(words(&[1, 1, 0, 0x4000, 0x4000]));
        d.extend(words(&[2, 0, 1, 0]));
        d.extend([50, (-20i8) as u8]);
        assert_eq!(mvar_delta(&d, 0, b"hasc", &[1.0]), Some(50.0));
        assert_eq!(mvar_delta(&d, 0, b"hasc", &[0.5]), Some(25.0));
        assert_eq!(mvar_delta(&d, 0, b"hdsc", &[1.0]), None);
        assert_eq!(item_delta(&d, 20, 0, 1, &[1.0]), Some(-20.0));
        assert_eq!(item_delta(&d, 20, 0, 2, &[1.0]), None);
        assert_eq!(item_delta(&d, 20, 1, 0, &[1.0]), None);
    }

    #[test]
    fn regions_and_normalisation() {
        let axis = VariationAxis { tag: *b"wght", min: 100.0, default: 400.0, max: 900.0 };
        assert_eq!(normalize(&[], &axis, 650.0, None, 0), 0.5);
        assert_eq!(normalize(&[], &axis, 100.0, None, 0), -1.0);
        assert_eq!(normalize(&[], &axis, 2000.0, None, 0), 1.0);
        let scalar = |v: f32| region_scalar(&[v], 1, |_| Some((0.0, 1.0, 1.0)));
        assert_eq!((scalar(0.5), scalar(1.0), scalar(-0.5)), (0.5, 1.0, 0.0));
        // avar: one axis, map 0.5 -> 0.8 (with -1, 0, 1 fixed).
        let avar: Vec<u8> = [1u16, 0, 0, 1, 4, 0xC000, 0xC000, 0, 0, 0x2000, 0x3333, 0x4000, 0x4000]
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        let mapped = normalize(&avar, &axis, 650.0, Some(0), 0);
        assert!((mapped - 0.8).abs() < 0.001, "{mapped}");
    }

    #[test]
    fn vvar_mappings_and_deltas() {
        let mut d = Vec::new();
        // VVAR header (24 bytes): major=1, minor=0, store=24, adv=0 (direct),
        // tsb=58, bsb=64, vOrg=69.
        d.extend(1u16.to_be_bytes());
        d.extend(0u16.to_be_bytes());
        d.extend(24u32.to_be_bytes());
        d.extend(0u32.to_be_bytes());
        d.extend(58u32.to_be_bytes());
        d.extend(64u32.to_be_bytes());
        d.extend(69u32.to_be_bytes());
        assert_eq!(d.len(), 24);
        // ItemVariationStore at 24: 1 axis, 1 region (0..1..1), 4 items: 40, -10, 15, -30.
        for w in [1u16, 0, 12, 1, 0, 22, 1, 1, 0, 0x4000, 0x4000, 4, 0, 1, 0] {
            d.extend(w.to_be_bytes());
        }
        d.extend([40u8, (-10i8) as u8, 15u8, (-30i8) as u8]);
        assert_eq!(d.len(), 58);
        // tsbMapping at 58: format 0, 1-byte entries, 4 inner bits, count 2 -> (0, 1), (0, 1).
        d.extend([0, 0x03, 0, 2, 1, 1]);
        assert_eq!(d.len(), 64);
        // bsbMapping at 64: count 1 -> (0, 2).
        d.extend([0, 0x03, 0, 1, 2]);
        assert_eq!(d.len(), 69);
        // vOrgMapping at 69: count 2 -> glyph 0: (0, 3), glyph 1: (0, 0).
        d.extend([0, 0x03, 0, 2, 3, 0]);

        assert_eq!(vvar_advance_height(&d, 0, 0, &[1.0]), Some(40.0));
        assert_eq!(vvar_advance_height(&d, 0, 1, &[0.5]), Some(-5.0));
        assert_eq!(vvar_tsb(&d, 0, 0, &[1.0]), Some(-10.0));
        assert_eq!(vvar_bsb(&d, 0, 1, &[1.0]), Some(15.0));
        assert_eq!(vvar_vorg(&d, 0, 0, &[1.0]), Some(-30.0));
        assert_eq!(vvar_vorg(&d, 0, 1, &[0.5]), Some(20.0));
    }

    #[test]
    fn mvar_multiple_metric_tags() {
        let words = |v: &[u16]| -> Vec<u8> { v.iter().flat_map(|w| w.to_be_bytes()).collect() };
        // Sorted tags: cpht, hasc, undo, xhgt -> items (0, 0..4).
        let tags: [&[u8; 4]; 4] = [b"cpht", b"hasc", b"undo", b"xhgt"];
        let store_off = 12 + 8 * tags.len() as u16;
        let mut d = words(&[1, 0, 0, 8, tags.len() as u16, store_off]);
        for (i, tag) in tags.iter().enumerate() {
            d.extend(*tag);
            d.extend(words(&[0, i as u16]));
        }
        // ItemVariationStore at store_off: 1 axis, 1 region (0..1..1), 4 i8 deltas.
        d.extend(words(&[1, 0, 12, 1, 0, 22, 1, 1, 0, 0x4000, 0x4000, 4, 0, 1, 0]));
        d.extend([60u8, 80u8, (-16i8) as u8, 30u8]);
        assert_eq!(mvar_delta(&d, 0, b"cpht", &[1.0]), Some(60.0));
        assert_eq!(mvar_delta(&d, 0, b"hasc", &[0.5]), Some(40.0));
        assert_eq!(mvar_delta(&d, 0, b"undo", &[1.0]), Some(-16.0));
        assert_eq!(mvar_delta(&d, 0, b"xhgt", &[1.0]), Some(30.0));
        assert_eq!(mvar_delta(&d, 0, b"strs", &[1.0]), None);
    }

    #[test]
    fn avar_v2_multi_axis_warp() {
        let words = |v: &[u16]| -> Vec<u8> { v.iter().flat_map(|w| w.to_be_bytes()).collect() };
        // avar v2.0 with 2 axes (empty segment maps), axisIndexMapOffset=0, varStoreOffset=20.
        // Header: major=2, minor=0, reserved=0, axisCount=2 (8 bytes)
        // Segment maps: count=0, count=0 (4 bytes)
        // axisIndexMapOffset=0 (4 bytes), varStoreOffset=20 (4 bytes) -> total 20 bytes.
        let mut d = words(&[2, 0, 0, 2, 0, 0]);
        d.extend(0u32.to_be_bytes());
        d.extend(20u32.to_be_bytes());
        assert_eq!(d.len(), 20);
        // ItemVariationStore at 20:
        // format=1, regionListOff=12, dataCount=1, dataOff[0]=28 (12 bytes)
        // RegionList at +12: axisCount=2, regionCount=1, region0: axis0=(0, 1, 1), axis1=(0, 0, 0) (16 bytes)
        // ItemVariationData at +28: itemCount=2, wordDeltaCount=1, regionIndexCount=1, regionIndices=[0],
        //   row0 (axis0 delta): 0, row1 (axis1 delta): 8192 (+0.5 in F2Dot14).
        d.extend(words(&[1, 0, 12, 1, 0, 28]));
        d.extend(words(&[2, 1, 0, 0x4000, 0x4000, 0, 0, 0]));
        d.extend(words(&[2, 1, 1, 0, 0, 8192]));
        let mut coords = [1.0, 0.0];
        avar_v2_apply(&d, 0, &mut coords);
        assert!((coords[0] - 1.0).abs() < 1e-4);
        assert!((coords[1] - 0.5).abs() < 1e-4);
    }
}
