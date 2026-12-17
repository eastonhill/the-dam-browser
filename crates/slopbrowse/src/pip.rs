//! Picture-in-Picture (PiP) floating mini-player for `<video>` elements.
//! Stays visible while scrolling or switching to other tabs, with controls to
//! return to the source tab, mute/unmute, or close.

use crate::chrome::Rect;
use crate::theme::Theme;
use slop_gfx::{Canvas, FontLibrary};
use slop_html::NodeId;
use slop_image::Image;

#[derive(Clone, Debug)]
pub struct PipState {
    pub tab: usize,
    pub node: NodeId,
}

#[derive(Clone, Copy, Debug)]
pub struct PipGeometry {
    pub card: Rect,
    pub header: Rect,
    pub video: Rect,
    pub return_btn: Rect,
    pub mute_btn: Rect,
    pub close_btn: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipHit {
    ReturnToTab,
    ToggleMute,
    Close,
    Body,
    Outside,
}

impl PipGeometry {
    pub fn compute(width: f32, height: f32, scale: f32) -> Self {
        let margin = 16.0 * scale;
        let header_h = 26.0 * scale;
        let card_w = (340.0 * scale).min((width - margin * 2.0).max(160.0 * scale));
        let video_h = (card_w * 9.0 / 16.0).round();
        let card_h = header_h + video_h;
        let x = (width - card_w - margin).max(margin);
        let y = (height - card_h - margin).max(margin);

        let card = Rect::new(x, y, card_w, card_h);
        let header = Rect::new(x, y, card_w, header_h);
        let video = Rect::new(x, y + header_h, card_w, video_h);

        let btn_h = 20.0 * scale;
        let btn_y = y + (header_h - btn_h) * 0.5;
        let close_w = 22.0 * scale;
        let mute_w = 42.0 * scale;
        let ret_w = 42.0 * scale;
        let close_btn = Rect::new(x + card_w - 4.0 * scale - close_w, btn_y, close_w, btn_h);
        let mute_btn = Rect::new(close_btn.x - 4.0 * scale - mute_w, btn_y, mute_w, btn_h);
        let return_btn = Rect::new(mute_btn.x - 4.0 * scale - ret_w, btn_y, ret_w, btn_h);

        Self { card, header, video, return_btn, mute_btn, close_btn }
    }

    pub fn hit(&self, x: f32, y: f32) -> PipHit {
        if self.close_btn.contains(x, y) {
            PipHit::Close
        } else if self.mute_btn.contains(x, y) {
            PipHit::ToggleMute
        } else if self.return_btn.contains(x, y) {
            PipHit::ReturnToTab
        } else if self.card.contains(x, y) {
            PipHit::Body
        } else {
            PipHit::Outside
        }
    }
}

/// Compute aspect-ratio-preserving destination rect for `src_w × src_h` inside `box_rect`.
pub fn aspect_fit(src_w: u32, src_h: u32, box_rect: Rect) -> Rect {
    if src_w == 0 || src_h == 0 || box_rect.w <= 0.0 || box_rect.h <= 0.0 {
        return box_rect;
    }
    let scale = (box_rect.w / src_w as f32).min(box_rect.h / src_h as f32);
    let dw = (src_w as f32 * scale).round().max(1.0);
    let dh = (src_h as f32 * scale).round().max(1.0);
    let dx = box_rect.x + (box_rect.w - dw) * 0.5;
    let dy = box_rect.y + (box_rect.h - dh) * 0.5;
    Rect::new(dx, dy, dw, dh)
}

/// Paint the floating Picture-in-Picture player onto `canvas`.
pub fn paint_pip(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    frame: Option<&Image>,
    title: &str,
    muted: bool,
    geo: PipGeometry,
    theme: &Theme,
    scale: f32,
) {
    let c = geo.card;
    canvas.fill_rect(c.x as i32, c.y as i32, c.w as i32, c.h as i32, 0x0E1014);
    canvas.fill_rect(geo.header.x as i32, geo.header.y as i32, geo.header.w as i32, geo.header.h as i32, theme.toolbar_bg);

    // Draw scaled video frame preserving aspect ratio.
    if let Some(img) = frame {
        if img.width > 0 && img.height > 0 && !img.rgba.is_empty() {
            let dst = aspect_fit(img.width, img.height, geo.video);
            blit_scaled(canvas, img, dst);
        }
    }

    let ui = crate::view::ui_font(fonts);
    let pad = 8.0 * scale;
    let title_size = 11.0 * scale;
    let max_tw = (geo.return_btn.x - geo.header.x - pad * 1.5).max(30.0 * scale);
    let mut lbl = format!("PiP · {title}");
    while lbl.len() > 4 && fonts.get(ui).measure(&lbl, title_size) > max_tw {
        lbl.pop();
    }
    fonts.get(ui).draw(canvas, &lbl, geo.header.x + pad, geo.header.y + geo.header.h * 0.7, title_size, theme.text);

    // Control buttons.
    for (btn, text) in [
        (geo.return_btn, "Flik"),
        (geo.mute_btn, if muted { "Tyst" } else { "Ljud" }),
        (geo.close_btn, "×"),
    ] {
        canvas.fill_rect(btn.x as i32, btn.y as i32, btn.w as i32, btn.h as i32, theme.popup_hover);
        let tw = fonts.get(ui).measure(text, 10.5 * scale);
        fonts.get(ui).draw(canvas, text, btn.x + (btn.w - tw) * 0.5, btn.y + btn.h * 0.72, 10.5 * scale, theme.text);
    }

    canvas.stroke_rect(c.x as i32, c.y as i32, c.w as i32, c.h as i32, theme.accent);
}

fn blit_scaled(canvas: &mut Canvas, img: &Image, dst: Rect) {
    let dw = dst.w.round().max(1.0) as i32;
    let dh = dst.h.round().max(1.0) as i32;
    let x0 = dst.x.round() as i32;
    let y0 = dst.y.round() as i32;
    let cw = canvas.width as i32;
    let ch = canvas.height as i32;
    for py in 0..dh {
        let cy = y0 + py;
        if cy < 0 || cy >= ch {
            continue;
        }
        let sy = ((py as u64 * img.height as u64) / dh as u64).min(img.height as u64 - 1) as usize;
        for px in 0..dw {
            let cx = x0 + px;
            if cx < 0 || cx >= cw {
                continue;
            }
            let sx = ((px as u64 * img.width as u64) / dw as u64).min(img.width as u64 - 1) as usize;
            let off = (sy * img.width as usize + sx) * 4;
            if off + 3 < img.rgba.len() {
                let r = img.rgba[off] as u32;
                let g = img.rgba[off + 1] as u32;
                let b = img.rgba[off + 2] as u32;
                let idx = cy as usize * canvas.width + cx as usize;
                if idx < canvas.pixels.len() {
                    canvas.pixels[idx] = (r << 16) | (g << 8) | b;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_bottom_right_card_and_hit_tests_controls() {
        let geo = PipGeometry::compute(1200.0, 800.0, 1.0);
        assert!(geo.card.x > 800.0 && geo.card.y > 500.0);
        assert_eq!(geo.hit(geo.close_btn.x + 2.0, geo.close_btn.y + 2.0), PipHit::Close);
        assert_eq!(geo.hit(geo.mute_btn.x + 2.0, geo.mute_btn.y + 2.0), PipHit::ToggleMute);
        assert_eq!(geo.hit(geo.return_btn.x + 2.0, geo.return_btn.y + 2.0), PipHit::ReturnToTab);
        assert_eq!(geo.hit(geo.video.x + 10.0, geo.video.y + 10.0), PipHit::Body);
        assert_eq!(geo.hit(10.0, 10.0), PipHit::Outside);
    }

    #[test]
    fn aspect_fit_preserves_video_ratio() {
        let box_r = Rect::new(0.0, 0.0, 320.0, 180.0);
        let fit = aspect_fit(1080, 1920, box_r);
        assert!((fit.h - 180.0).abs() <= 1.0);
        assert!((fit.w - 101.0).abs() <= 1.0);
        assert!(fit.x > 100.0);
    }
}
