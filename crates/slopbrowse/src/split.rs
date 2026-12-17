//! Split View / Tab Tiling: display two tabs side-by-side in the same window
//! with independent scrolling, a visible divider, swap, and one-click exit.

use crate::chrome::Rect;
use crate::theme::Theme;
use slop_gfx::{Canvas, FontLibrary};

/// Active Split View state referencing a secondary background tab.
#[derive(Clone, Copy, Debug)]
pub struct SplitView {
    pub secondary_tab: usize,
    /// Fraction of window width given to the primary (left) pane (`0.25..=0.75`).
    pub ratio: f32,
}

impl SplitView {
    pub fn new(secondary_tab: usize) -> Self {
        Self { secondary_tab, ratio: 0.5 }
    }

    #[allow(dead_code)]
    pub fn set_ratio(&mut self, r: f32) {
        self.ratio = r.clamp(0.25, 0.75);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SplitGeometry {
    #[allow(dead_code)]
    pub left_pane: Rect,
    pub divider: Rect,
    pub right_pane: Rect,
    pub header: Rect,
    pub swap_btn: Rect,
    pub close_btn: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitHit {
    LeftPane,
    Divider,
    Swap,
    Close,
    RightPane,
}

impl SplitGeometry {
    pub fn compute(width: f32, height: f32, top_px: f32, ratio: f32, scale: f32) -> Self {
        let ratio = ratio.clamp(0.25, 0.75);
        let div_w = (4.0 * scale).round().max(3.0);
        let pane_h = (height - top_px).max(0.0);
        let left_w = ((width - div_w) * ratio).round().max(120.0 * scale);
        let right_x = left_w + div_w;
        let right_w = (width - right_x).max(120.0 * scale);

        let left_pane = Rect::new(0.0, top_px, left_w, pane_h);
        let divider = Rect::new(left_w, top_px, div_w, pane_h);
        let right_pane = Rect::new(right_x, top_px, right_w, pane_h);

        let header_h = 30.0 * scale;
        let header = Rect::new(right_x, top_px, right_w, header_h);
        let btn_h = 22.0 * scale;
        let btn_y = top_px + (header_h - btn_h) * 0.5;
        let close_w = 26.0 * scale;
        let swap_w = 48.0 * scale;
        let close_btn = Rect::new(right_x + right_w - 6.0 * scale - close_w, btn_y, close_w, btn_h);
        let swap_btn = Rect::new(close_btn.x - 6.0 * scale - swap_w, btn_y, swap_w, btn_h);

        Self { left_pane, divider, right_pane, header, swap_btn, close_btn }
    }

    pub fn hit(&self, x: f32, y: f32) -> SplitHit {
        if self.close_btn.contains(x, y) {
            SplitHit::Close
        } else if self.swap_btn.contains(x, y) {
            SplitHit::Swap
        } else if self.divider.contains(x, y) {
            SplitHit::Divider
        } else if self.right_pane.contains(x, y) {
            SplitHit::RightPane
        } else {
            SplitHit::LeftPane
        }
    }
}

/// Snapshot of the secondary tab rendered into the right-hand Split View pane.
pub struct SecondaryPaneData<'a> {
    pub title: &'a str,
    pub url: &'a str,
    pub scroll_y: f32,
    pub paragraphs: Vec<String>,
}

/// Paint the divider + secondary Split View pane onto `canvas`.
pub fn paint_split_pane(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    data: &SecondaryPaneData<'_>,
    geo: SplitGeometry,
    theme: &Theme,
    scale: f32,
) {
    // Divider bar.
    canvas.fill_rect(geo.divider.x as i32, geo.divider.y as i32, geo.divider.w as i32, geo.divider.h as i32, theme.popup_border);

    // Right pane background.
    let rp = geo.right_pane;
    canvas.fill_rect(rp.x as i32, rp.y as i32, rp.w as i32, rp.h as i32, theme.popup_bg);

    // Compact header bar for secondary tab.
    let h = geo.header;
    canvas.fill_rect(h.x as i32, h.y as i32, h.w as i32, h.h as i32, theme.toolbar_bg);
    canvas.fill_rect(h.x as i32, (h.y + h.h) as i32, h.w as i32, 1, theme.toolbar_line);

    let ui = crate::view::ui_font(fonts);
    let pad = 10.0 * scale;
    let title_size = 12.0 * scale;
    let max_tw = (geo.swap_btn.x - h.x - pad * 1.5).max(40.0 * scale);
    let mut header_label = format!("{} — {}", data.title, data.url);
    while header_label.len() > 4 && fonts.get(ui).measure(&header_label, title_size) > max_tw {
        header_label.pop();
    }
    fonts.get(ui).draw(canvas, &header_label, h.x + pad, h.y + h.h * 0.68, title_size, theme.text);

    // Swap & close buttons.
    let sb = geo.swap_btn;
    canvas.fill_rect(sb.x as i32, sb.y as i32, sb.w as i32, sb.h as i32, theme.popup_hover);
    canvas.stroke_rect(sb.x as i32, sb.y as i32, sb.w as i32, sb.h as i32, theme.popup_border);
    let sw = fonts.get(ui).measure("Byt", 11.0 * scale);
    fonts.get(ui).draw(canvas, "Byt", sb.x + (sb.w - sw) * 0.5, sb.y + sb.h * 0.72, 11.0 * scale, theme.text);

    let cb = geo.close_btn;
    canvas.fill_rect(cb.x as i32, cb.y as i32, cb.w as i32, cb.h as i32, theme.popup_hover);
    canvas.stroke_rect(cb.x as i32, cb.y as i32, cb.w as i32, cb.h as i32, theme.popup_border);
    let cw = fonts.get(ui).measure("×", 13.0 * scale);
    fonts.get(ui).draw(canvas, "×", cb.x + (cb.w - cw) * 0.5, cb.y + cb.h * 0.74, 13.0 * scale, theme.text);

    // Secondary tab readable content with independent scroll_y.
    let body_top = h.y + h.h + 10.0 * scale;
    let body_bottom = rp.y + rp.h - 10.0 * scale;
    let body_w = (rp.w - pad * 2.0).max(80.0 * scale);
    let body_size = 13.5 * scale;
    let line_h = 20.0 * scale;
    let mut y = body_top - data.scroll_y;

    for para in &data.paragraphs {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if !cur.is_empty() && fonts.get(ui).measure(&cand, body_size) > body_w {
                y += line_h;
                if y >= body_top && y <= body_bottom {
                    fonts.get(ui).draw(canvas, &cur, rp.x + pad, y, body_size, theme.text);
                }
                cur = word.to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() {
            y += line_h;
            if y >= body_top && y <= body_bottom {
                fonts.get(ui).draw(canvas, &cur, rp.x + pad, y, body_size, theme.text);
            }
        }
        y += line_h * 0.45;
        if y > body_bottom + line_h * 2.0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_balanced_panes_and_clamps_ratio() {
        let mut sv = SplitView::new(1);
        sv.set_ratio(0.95);
        assert_eq!(sv.ratio, 0.75);
        sv.set_ratio(0.05);
        assert_eq!(sv.ratio, 0.25);

        let geo = SplitGeometry::compute(1200.0, 800.0, 74.0, 0.5, 1.0);
        assert!((geo.left_pane.w - 598.0).abs() <= 2.0);
        assert!((geo.right_pane.w - 598.0).abs() <= 2.0);
        assert_eq!(geo.left_pane.y, 74.0);
        assert_eq!(geo.right_pane.y, 74.0);
    }

    #[test]
    fn hit_tests_divider_buttons_and_panes() {
        let geo = SplitGeometry::compute(1200.0, 800.0, 74.0, 0.5, 1.0);
        assert_eq!(geo.hit(geo.close_btn.x + 2.0, geo.close_btn.y + 2.0), SplitHit::Close);
        assert_eq!(geo.hit(geo.swap_btn.x + 2.0, geo.swap_btn.y + 2.0), SplitHit::Swap);
        assert_eq!(geo.hit(geo.divider.x + 1.0, 200.0), SplitHit::Divider);
        assert_eq!(geo.hit(geo.right_pane.x + 20.0, 200.0), SplitHit::RightPane);
        assert_eq!(geo.hit(50.0, 200.0), SplitHit::LeftPane);
    }
}
