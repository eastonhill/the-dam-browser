//! Values for CSS Grid Layout: track lists, grid lines and named areas
//! (CSS Grid Layout 1, sections 7 and 8).

use crate::values::{Ctx, Length, non_ws, parse_length};
use slop_css::{ComponentValue as CV, Token};

/// One side of a track's sizing function.
#[derive(Clone, Debug, PartialEq)]
pub enum TrackSize {
    Len(Length),
    /// `<flex>`: a share of the leftover space.
    Fr(f32),
    Auto,
    MinContent,
    MaxContent,
    FitContent(Length),
}

impl TrackSize {
    pub fn scale_px(&self, factor: f32) -> Self {
        match self {
            TrackSize::Len(l) => TrackSize::Len(l.scale_px(factor)),
            TrackSize::FitContent(l) => TrackSize::FitContent(l.scale_px(factor)),
            other => other.clone(),
        }
    }
}

/// A track: `minmax(min, max)`; a single size `s` is `minmax(s, s)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub min: TrackSize,
    pub max: TrackSize,
}

impl Track {
    pub const AUTO: Track = Track { min: TrackSize::Auto, max: TrackSize::Auto };

    pub fn scale_px(&self, factor: f32) -> Self {
        Track { min: self.min.scale_px(factor), max: self.max.scale_px(factor) }
    }
}

/// `grid-template-columns` / `grid-template-rows`.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct TrackList {
    pub tracks: Vec<Track>,
    /// `repeat(auto-fill | auto-fit, ...)`: where it goes in `tracks`, the
    /// tracks to repeat, and whether empty repetitions collapse (auto-fit).
    pub auto_repeat: Option<(usize, Vec<Track>, bool)>,
    /// Named lines: `[content-start]` before track `n` is ("content-start", n).
    /// Lines after an auto-repeat count as if it had one repetition.
    pub names: Vec<(String, usize)>,
    /// Named lines within one repetition of the auto-repeat, from 0 (its
    /// start) to its number of tracks (its end).
    pub repeat_names: Vec<(String, usize)>,
    /// `subgrid <line-name-list>?` (CSS Grid 2 §9): the tracks are the
    /// parent grid's. `names` then numbers the subgrid's own lines from 0,
    /// and `subgrid_lines` is how many name lists were given.
    pub subgrid: bool,
    pub subgrid_lines: usize,
    /// `repeat(auto-fill, <line-names>+)` in a subgrid's list: the list
    /// index it stands at, and its names within one repetition.
    pub subgrid_fill: Option<(usize, Vec<Vec<String>>)>,
}

impl TrackList {
    /// `none`: no tracks of its own and not a subgrid's.
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty() && self.auto_repeat.is_none() && !self.subgrid
    }

    pub fn scale_px(&self, factor: f32) -> Self {
        TrackList {
            tracks: self.tracks.iter().map(|t| t.scale_px(factor)).collect(),
            auto_repeat: self.auto_repeat.as_ref().map(|(i, ts, collapse)| (*i, ts.iter().map(|t| t.scale_px(factor)).collect(), *collapse)),
            names: self.names.clone(),
            repeat_names: self.repeat_names.clone(),
            subgrid: self.subgrid,
            subgrid_lines: self.subgrid_lines,
            subgrid_fill: self.subgrid_fill.clone(),
        }
    }
}

/// `grid-row-start` and friends.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum GridLine {
    #[default]
    Auto,
    /// 1-based; negative counts from the end of the explicit grid.
    Line(i32),
    Span(u32),
    /// A named area, or a line of that name (or `name-start` / `name-end`).
    Named(String),
    /// `<name> <integer>`: the nth line with that name (negative: from the end).
    NamedNth(String, i32),
    /// `span <name> <integer>?`: span to the nth line with that name.
    SpanNamed(String, u32),
}

fn clamp_track_len(l: Length) -> Length {
    if !l.has_percentage() {
        Length::px(l.resolve(0.0).max(0.0))
    } else {
        l
    }
}

fn track_size(v: &CV, ctx: &Ctx) -> Option<TrackSize> {
    match v {
        CV::Token(Token::Dimension(n, u)) if u.eq_ignore_ascii_case("fr") => Some(TrackSize::Fr(n.max(0.0))),
        CV::Token(Token::Ident(w)) => match w.to_ascii_lowercase().as_str() {
            "auto" => Some(TrackSize::Auto),
            "min-content" => Some(TrackSize::MinContent),
            "max-content" => Some(TrackSize::MaxContent),
            _ => None,
        },
        CV::Function { name, values } if name == "fit-content" => parse_length(values, ctx).map(clamp_track_len).map(TrackSize::FitContent),
        other => parse_length(std::slice::from_ref(other), ctx).map(clamp_track_len).map(TrackSize::Len),
    }
}

fn track(v: &CV, ctx: &Ctx) -> Option<Track> {
    if let CV::Function { name, values } = v {
        if name == "minmax" {
            let mut parts = values.split(|a| *a == CV::Token(Token::Comma));
            let min = track_size(non_ws(parts.next()?).first()?, ctx)?;
            let max = track_size(non_ws(parts.next()?).first()?, ctx)?;
            // A flexible minimum is invalid; treat it as auto.
            let min = if matches!(min, TrackSize::Fr(_)) { TrackSize::Auto } else { min };
            return Some(Track { min, max });
        }
    }
    let size = track_size(v, ctx)?;
    Some(match size {
        // `1fr` is minmax(auto, 1fr); fit-content() is minmax(auto, max-content) clamped.
        TrackSize::Fr(_) | TrackSize::FitContent(_) => Track { min: TrackSize::Auto, max: size },
        other => Track { min: other.clone(), max: other },
    })
}

/// The most explicit tracks a track list keeps.
const MAX_TRACKS: usize = 10_000;

fn tracks(values: &[CV], ctx: &Ctx, out: &mut TrackList, allow_auto_repeat: bool) -> Option<()> {
    for v in non_ws(values) {
        match v {
            // Line names: `[full-start]`.
            CV::Block { open: '[', values: names } => {
                for n in non_ws(names) {
                    if let Some(name) = n.ident() {
                        let at = out.tracks.len() + out.auto_repeat.as_ref().map_or(0, |a| a.1.len());
                        out.names.push((name.to_string(), at));
                    }
                }
            }
            CV::Function { name, values: args } if name == "repeat" => {
                let comma = args.iter().position(|a| *a == CV::Token(Token::Comma))?;
                let count = non_ws(&args[..comma]);
                let mut inner = TrackList::default();
                tracks(&args[comma + 1..], ctx, &mut inner, false)?;
                if inner.tracks.is_empty() {
                    return None;
                }
                match count.first()? {
                    CV::Token(Token::Number(n, _)) => {
                        let n = (*n as usize).clamp(1, MAX_TRACKS);
                        for _ in 0..n {
                            // Grids are limited in size (CSS Grid 2 §9:
                            // implementations may clamp); the rest is dropped.
                            if out.tracks.len() >= MAX_TRACKS {
                                break;
                            }
                            let base = out.tracks.len() + out.auto_repeat.as_ref().map_or(0, |a| a.1.len());
                            out.names.extend(inner.names.iter().map(|(name, at)| (name.clone(), base + at)));
                            out.tracks.extend(inner.tracks.iter().cloned());
                        }
                    }
                    CV::Token(Token::Ident(w)) if allow_auto_repeat && out.auto_repeat.is_none() => {
                        let fit = match w.to_ascii_lowercase().as_str() {
                            "auto-fill" => false,
                            "auto-fit" => true,
                            _ => return None,
                        };
                        out.auto_repeat = Some((out.tracks.len(), inner.tracks, fit));
                        out.repeat_names = inner.names;
                    }
                    _ => return None,
                }
            }
            other if out.tracks.len() >= MAX_TRACKS => {
                track(other, ctx)?;
            }
            other => out.tracks.push(track(other, ctx)?),
        }
    }
    Some(())
}

/// `subgrid <line-name-list>?`: the name lists, in order, and the
/// auto-fill repetition if there is one.
fn subgrid_lists(values: &[CV], out: &mut TrackList) -> Option<()> {
    let names = |v: &[CV]| -> Option<Vec<String>> { non_ws(v).iter().map(|n| n.ident().map(str::to_string)).collect() };
    let mut lists: Vec<Vec<String>> = Vec::new();
    for v in non_ws(values) {
        match v {
            CV::Block { open: '[', values } => lists.push(names(values)?),
            CV::Function { name, values: args } if name == "repeat" => {
                let comma = args.iter().position(|a| *a == CV::Token(Token::Comma))?;
                let mut inner = Vec::new();
                for b in non_ws(&args[comma + 1..]) {
                    let CV::Block { open: '[', values } = b else { return None };
                    inner.push(names(values)?);
                }
                if inner.is_empty() {
                    return None;
                }
                match non_ws(&args[..comma]).as_slice() {
                    [CV::Token(Token::Number(n, true))] if *n >= 1.0 => {
                        for _ in 0..(*n as usize).min(MAX_TRACKS) {
                            lists.extend(inner.iter().cloned());
                        }
                    }
                    [CV::Token(Token::Ident(w))] if w.eq_ignore_ascii_case("auto-fill") && out.subgrid_fill.is_none() => {
                        out.subgrid_fill = Some((lists.len(), inner));
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    out.subgrid_lines = lists.len();
    out.names = lists.into_iter().enumerate().flat_map(|(i, l)| l.into_iter().map(move |n| (n, i))).collect();
    Some(())
}

/// `none | <track-list> | subgrid <line-name-list>?`; `masonry` is
/// treated as `none`.
pub fn parse_track_list(values: &[CV], ctx: &Ctx) -> Option<TrackList> {
    let mut out = TrackList::default();
    let items = non_ws(values);
    if let [CV::Token(Token::Ident(w))] = items.as_slice() {
        if matches!(w.to_ascii_lowercase().as_str(), "none" | "masonry") {
            return Some(out);
        }
    }
    if let Some(CV::Token(Token::Ident(w))) = items.first() {
        if w.eq_ignore_ascii_case("subgrid") {
            let at = values.iter().position(|v| v.ident().is_some_and(|i| i.eq_ignore_ascii_case("subgrid")))?;
            out.subgrid = true;
            subgrid_lists(&values[at + 1..], &mut out)?;
            return Some(out);
        }
    }
    tracks(values, ctx, &mut out, true)?;
    Some(out)
}

/// `grid-auto-columns` / `grid-auto-rows`: one or more track sizes.
pub fn parse_auto_tracks(values: &[CV], ctx: &Ctx) -> Option<Vec<Track>> {
    let v: Option<Vec<Track>> = non_ws(values).into_iter().map(|v| track(v, ctx)).collect();
    v.filter(|v| !v.is_empty())
}

pub fn parse_grid_line(values: &[CV]) -> Option<GridLine> {
    parse_grid_line_ctx(values, None)
}

pub fn parse_grid_line_ctx(values: &[CV], ctx: Option<&Ctx>) -> Option<GridLine> {
    let items = non_ws(values);
    let mut span = false;
    let mut number = None;
    let mut from_math = false;
    let mut name = None;
    for v in &items {
        match v {
            CV::Token(Token::Ident(w)) if w.eq_ignore_ascii_case("auto") && items.len() == 1 => return Some(GridLine::Auto),
            CV::Token(Token::Ident(w)) if w.eq_ignore_ascii_case("span") => span = true,
            CV::Token(Token::Ident(w)) => name = Some(w.clone()),
            CV::Token(Token::Number(n, true)) => number = Some(*n as i32),
            CV::Function { .. } if ctx.is_some() => {
                let n = crate::values::parse_number(std::slice::from_ref(v), ctx.unwrap())?;
                let rounded = if n.is_finite() { (n + 0.5).floor() as i32 } else { 1 };
                number = Some(rounded);
                from_math = true;
            }
            _ => return None,
        }
    }
    Some(match (span, number, name) {
        (true, n, None) if from_math => GridLine::Span(n.unwrap_or(1).max(1) as u32),
        (true, n, Some(name)) if from_math => GridLine::SpanNamed(name, n.unwrap_or(1).max(1) as u32),
        (true, n, None) if n.unwrap_or(1) > 0 => GridLine::Span(n.unwrap_or(1) as u32),
        (true, n, Some(name)) if n.unwrap_or(1) > 0 => GridLine::SpanNamed(name, n.unwrap_or(1) as u32),
        (false, Some(n), None) if n != 0 => GridLine::Line(n),
        (false, Some(n), Some(name)) if n != 0 => GridLine::NamedNth(name, n),
        (false, None, Some(name)) => GridLine::Named(name),
        _ => return None,
    })
}

/// `grid-template-areas`: one string per row, `.` for an empty cell
/// (CSS Grid Layout 1 §7.3).
pub fn parse_areas(values: &[CV]) -> Option<Vec<Vec<String>>> {
    let items = non_ws(values);
    if let [CV::Token(Token::Ident(w))] = items.as_slice() {
        if w.eq_ignore_ascii_case("none") {
            return Some(Vec::new());
        }
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    for v in items {
        let CV::Token(Token::Str(s)) = v else { return None };
        let mut row = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c') {
                chars.next();
            } else if ch == '.' {
                while chars.peek() == Some(&'.') {
                    chars.next();
                }
                row.push(String::new());
            } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || !ch.is_ascii() {
                let mut name = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' || !c.is_ascii() {
                        name.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                row.push(name);
            } else {
                // Trash token invalidates the declaration (CSS Grid 1 §7.3).
                return None;
            }
        }
        if row.is_empty() {
            return None;
        }
        if let Some(first) = rows.first() {
            if row.len() != first.len() {
                return None;
            }
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return None;
    }
    // Every named area must form a single filled rectangle (CSS Grid 1 §7.3).
    let mut bounds: std::collections::HashMap<&str, (usize, usize, usize, usize, usize)> = std::collections::HashMap::new();
    for (r, row) in rows.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            if cell.is_empty() {
                continue;
            }
            bounds
                .entry(cell.as_str())
                .and_modify(|b| {
                    b.0 = b.0.min(r);
                    b.1 = b.1.max(r);
                    b.2 = b.2.min(c);
                    b.3 = b.3.max(c);
                    b.4 += 1;
                })
                .or_insert((r, r, c, c, 1));
        }
    }
    for (r0, r1, c0, c1, count) in bounds.values() {
        if (r1 - r0 + 1) * (c1 - c0 + 1) != *count {
            return None;
        }
    }
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTX: Ctx = Ctx { font_size: 16.0, root_font_size: 16.0, viewport_width: 1000.0, viewport_height: 800.0, container_width: 1000.0, container_height: 800.0, line_height: 0.0, ch: 0.0, ex: 0.0, zoom: 1.0 };

    fn vals(s: &str) -> Vec<CV> {
        slop_css::parse_declarations(&format!("x: {s}")).remove(0).value
    }

    #[test]
    fn track_lists() {
        let t = parse_track_list(&vals("[a] 100px repeat(2, 1fr) minmax(50px, auto)"), &CTX).unwrap();
        assert_eq!(t.tracks.len(), 4);
        assert_eq!(t.tracks[1].max, TrackSize::Fr(1.0));
        assert_eq!(t.tracks[3].max, TrackSize::Auto);
        let t = parse_track_list(&vals("repeat(auto-fill, minmax(200px, 1fr))"), &CTX).unwrap();
        assert!(matches!(&t.auto_repeat, Some((0, inner, false)) if inner.len() == 1));
        assert!(parse_track_list(&vals("none"), &CTX).unwrap().is_empty());
        let t = parse_track_list(&vals("minmax(0,1fr) [title-start] repeat(2, 60px) [title-end content-start] 1fr [content-end]"), &CTX).unwrap();
        assert_eq!(t.names, vec![("title-start".into(), 1), ("title-end".into(), 3), ("content-start".into(), 3), ("content-end".into(), 4)]);
        let t = parse_track_list(&vals("subgrid [a] repeat(2, [b c]) [] [d]"), &CTX).unwrap();
        assert!(t.subgrid && t.tracks.is_empty());
        assert_eq!(t.subgrid_lines, 5);
        assert_eq!(t.names, vec![("a".into(), 0), ("b".into(), 1), ("c".into(), 1), ("b".into(), 2), ("c".into(), 2), ("d".into(), 4)]);
        let t = parse_track_list(&vals("subgrid repeat(auto-fill, [x])"), &CTX).unwrap();
        assert_eq!(t.subgrid_fill, Some((0, vec![vec!["x".to_string()]])));
        assert!(parse_track_list(&vals("subgrid 10px"), &CTX).is_none());
    }

    #[test]
    fn lines_and_areas() {
        assert_eq!(parse_grid_line(&vals("span 2")), Some(GridLine::Span(2)));
        assert_eq!(parse_grid_line(&vals("-1")), Some(GridLine::Line(-1)));
        assert_eq!(parse_grid_line(&vals("main")), Some(GridLine::Named("main".into())));
        assert_eq!(parse_grid_line(&vals("col 2")), Some(GridLine::NamedNth("col".into(), 2)));
        assert_eq!(parse_grid_line(&vals("span col")), Some(GridLine::SpanNamed("col".into(), 1)));
        assert_eq!(parse_grid_line(&vals("2 span col")), Some(GridLine::SpanNamed("col".into(), 2)));
        assert_eq!(parse_grid_line(&vals("span 0")), None);
        let a = parse_areas(&vals("'head head' 'side .'")).unwrap();
        assert_eq!(a, vec![vec!["head".to_string(), "head".into()], vec!["side".into(), String::new()]]);
        // CSS Grid 1 §7.3: `.` adjacent to area names without whitespace (e.g. Lichess).
        let lichess = parse_areas(&vals("\". .main. .\"")).unwrap();
        assert_eq!(lichess, vec![vec![String::new(), String::new(), "main".to_string(), String::new(), String::new()]]);
        // Non-rectangular areas and ragged rows are invalid.
        assert_eq!(parse_areas(&vals("'a b' 'a'")), None);
        assert_eq!(parse_areas(&vals("'a b' 'b a'")), None);
    }
}
