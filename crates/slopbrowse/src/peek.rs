//! Link Preview (Peek / Glance) overlay: Shift+Click or context menu previews
//! a link's readable content in a lightweight floating modal without opening a
//! new tab. Press Enter (or click "Öppna som flik") to promote it to a full tab,
//! or Esc / click outside to dismiss.

use crate::chrome::{ChromeCache, Rect};
use crate::theme::Theme;
use slop_gfx::{Canvas, FontLibrary};
use slop_html::NodeData;
use slop_url::Url;

/// Active Peek overlay state.
#[derive(Clone, Debug)]
pub struct PeekState {
    pub url: Url,
    pub title: String,
    pub loading: bool,
    pub paragraphs: Vec<String>,
    pub error: Option<String>,
    pub scroll_y: f32,
}

impl PeekState {
    pub fn loading(url: Url) -> Self {
        let title = url.host().unwrap_or("Förhandsvisning").to_string();
        Self {
            url,
            title,
            loading: true,
            paragraphs: Vec::new(),
            error: None,
            scroll_y: 0.0,
        }
    }
}

/// Geometry of the painted Peek card (in physical window pixels) for hit-testing.
#[derive(Clone, Copy, Debug)]
pub struct PeekGeometry {
    pub card: Rect,
    pub promote_btn: Rect,
    pub close_btn: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeekHit {
    Promote,
    Close,
    Card,
    Backdrop,
}

impl PeekGeometry {
    pub fn compute(width: f32, height: f32, top_px: f32, scale: f32) -> Self {
        let avail_h = (height - top_px).max(120.0);
        let card_w = (width * 0.72).clamp(320.0 * scale, 820.0 * scale).min(width - 32.0 * scale);
        let card_h = (avail_h * 0.78).clamp(240.0 * scale, 680.0 * scale).min(avail_h - 24.0 * scale);
        let x = ((width - card_w) * 0.5).max(8.0 * scale);
        let y = top_px + ((avail_h - card_h) * 0.5).max(8.0 * scale);
        let card = Rect::new(x, y, card_w, card_h);

        let pad = 12.0 * scale;
        let btn_h = 28.0 * scale;
        let close_w = 68.0 * scale;
        let promote_w = 132.0 * scale;
        let btn_y = y + 10.0 * scale;
        let close_btn = Rect::new(x + card_w - pad - close_w, btn_y, close_w, btn_h);
        let promote_btn = Rect::new(close_btn.x - 8.0 * scale - promote_w, btn_y, promote_w, btn_h);
        Self { card, promote_btn, close_btn }
    }

    pub fn hit(&self, x: f32, y: f32) -> PeekHit {
        if self.promote_btn.contains(x, y) {
            PeekHit::Promote
        } else if self.close_btn.contains(x, y) {
            PeekHit::Close
        } else if self.card.contains(x, y) {
            PeekHit::Card
        } else {
            PeekHit::Backdrop
        }
    }
}

/// Extract a clean title and readable text paragraphs from fetched HTML for Peek.
pub fn extract_preview(url: &Url, html: &str) -> (String, Vec<String>) {
    let dom = slop_html::parse(html);
    let mut title = String::new();
    let mut paragraphs = Vec::new();
    let mut total_chars = 0usize;

    for id in 0..dom.nodes.len() {
        let Some(el) = dom.element(id) else { continue };
        let tag = el.name.as_str();
        if tag == "title" && title.is_empty() {
            title = collect_text(&dom, id);
        } else if matches!(tag, "h1" | "h2" | "h3" | "p" | "li" | "blockquote") && total_chars < 6000 && paragraphs.len() < 45 {
            let txt = collect_text(&dom, id);
            if txt.len() >= 18 {
                total_chars += txt.len();
                paragraphs.push(txt);
            }
        }
    }

    if title.is_empty() {
        title = url.host().unwrap_or("Förhandsvisning").to_string();
    }
    if paragraphs.is_empty() {
        paragraphs.push("(Ingen läsbar text hittades — tryck Enter för att öppna sidan som en fullständig flik.)".into());
    }
    (title, paragraphs)
}

fn collect_text(dom: &slop_html::Document, root: slop_html::NodeId) -> String {
    let mut out = String::new();
    fn walk(dom: &slop_html::Document, id: slop_html::NodeId, out: &mut String) {
        if let Some(el) = dom.element(id) {
            if matches!(el.name.as_str(), "script" | "style" | "noscript" | "svg") {
                return;
            }
        }
        match &dom.nodes[id].data {
            NodeData::Text(t) => {
                out.push_str(t);
                out.push(' ');
            }
            _ => {
                for &c in &dom.nodes[id].children {
                    walk(dom, c, out);
                }
            }
        }
    }
    walk(dom, root, &mut out);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Paint the Peek / Glance modal overlay onto `canvas`.
pub fn paint_peek(
    canvas: &mut Canvas,
    fonts: &mut FontLibrary,
    _cache: &mut ChromeCache,
    peek: &PeekState,
    top_px: f32,
    theme: &Theme,
    scale: f32,
) -> PeekGeometry {
    let w = canvas.width as f32;
    let h = canvas.height as f32;
    // Dimmed backdrop below toolbar.
    canvas.blend_rect(0, top_px as i32, canvas.width as i32, (h - top_px).max(0.0) as i32, 0x000000, 140);

    let geo = PeekGeometry::compute(w, h, top_px, scale);
    let c = geo.card;
    let bg = theme.popup_bg;
    let border = theme.popup_border;
    let header_h = 52.0 * scale;

    // Card background & border.
    canvas.fill_rect(c.x as i32, c.y as i32, c.w as i32, c.h as i32, bg);
    canvas.stroke_rect(c.x as i32, c.y as i32, c.w as i32, c.h as i32, border);

    // Header divider.
    let hy = (c.y + header_h) as i32;
    canvas.fill_rect(c.x as i32, hy, c.w as i32, 1, border);

    // Buttons: Promote ("Öppna som flik") & Close ("Stäng").
    let pb = geo.promote_btn;
    canvas.fill_rect(pb.x as i32, pb.y as i32, pb.w as i32, pb.h as i32, theme.accent);
    let cb = geo.close_btn;
    canvas.fill_rect(cb.x as i32, cb.y as i32, cb.w as i32, cb.h as i32, theme.popup_hover);
    canvas.stroke_rect(cb.x as i32, cb.y as i32, cb.w as i32, cb.h as i32, border);

    let ui = crate::view::ui_font(fonts);
    let title_size = 14.0 * scale;
    let sub_size = 11.0 * scale;
    let btn_size = 12.0 * scale;
    let pad = 16.0 * scale;

    // Truncate title/url so it doesn't overlap buttons.
    let max_title_w = (pb.x - c.x - pad * 1.5).max(80.0 * scale);
    let title_str = truncate_to_width(fonts, &peek.title, title_size, max_title_w);
    let url_str = truncate_to_width(fonts, &peek.url.to_string(), sub_size, max_title_w);

    fonts.get(ui).draw(canvas, &title_str, c.x + pad, c.y + 22.0 * scale, title_size, theme.text);
    fonts.get(ui).draw(canvas, &url_str, c.x + pad, c.y + 40.0 * scale, sub_size, theme.muted);

    let p_lbl = "Öppna som flik";
    let pw = fonts.get(ui).measure(p_lbl, btn_size);
    fonts.get(ui).draw(canvas, p_lbl, pb.x + (pb.w - pw) * 0.5, pb.y + pb.h * 0.68, btn_size, 0xFFFFFF);

    let c_lbl = "Stäng";
    let cw = fonts.get(ui).measure(c_lbl, btn_size);
    fonts.get(ui).draw(canvas, c_lbl, cb.x + (cb.w - cw) * 0.5, cb.y + cb.h * 0.68, btn_size, theme.text);

    // Body content (clipped to card body).
    let body_top = c.y + header_h + 12.0 * scale;
    let body_bottom = c.y + c.h - 14.0 * scale;
    let body_w = (c.w - pad * 2.0).max(100.0 * scale);
    let body_size = 14.0 * scale;
    let line_h = 21.0 * scale;
    let mut y = body_top - peek.scroll_y;

    if peek.loading {
        fonts.get(ui).draw(canvas, "Laddar förhandsvisning…", c.x + pad, body_top + line_h, body_size, theme.muted);
    } else if let Some(err) = &peek.error {
        fonts.get(ui).draw(canvas, &format!("Kunde inte förhandsvisa: {err}"), c.x + pad, body_top + line_h, body_size, theme.danger);
    } else {
        for para in &peek.paragraphs {
            for line in wrap_text(fonts, para, body_size, body_w) {
                y += line_h;
                if y >= body_top && y <= body_bottom {
                    fonts.get(ui).draw(canvas, &line, c.x + pad, y, body_size, theme.text);
                }
            }
            y += line_h * 0.5;
            if y > body_bottom + line_h * 2.0 {
                break;
            }
        }
    }

    geo
}

fn truncate_to_width(fonts: &mut FontLibrary, s: &str, size: f32, max_w: f32) -> String {
    let ui = crate::view::ui_font(fonts);
    let font = fonts.get(ui);
    if font.measure(s, size) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    for ch in s.chars() {
        out.push(ch);
        if font.measure(&out, size) + font.measure("…", size) > max_w {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}

fn wrap_text(fonts: &mut FontLibrary, text: &str, size: f32, max_w: f32) -> Vec<String> {
    let ui = crate::view::ui_font(fonts);
    let font = fonts.get(ui);
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && font.measure(&cand, size) > max_w {
            lines.push(cur);
            cur = word.to_string();
        } else {
            cur = cand;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_title_and_readable_paragraphs() {
        let url = Url::parse("https://example.org/post").unwrap();
        let html = "<html><head><title>Peek Test Article</title><style>body{color:red}</style></head>\
            <body><p>First readable paragraph with enough text to preview cleanly.</p>\
            <p>Second paragraph explaining how Peek avoids tab clutter.</p></body></html>";
        let (title, paras) = extract_preview(&url, html);
        assert_eq!(title, "Peek Test Article");
        assert_eq!(paras.len(), 2);
        assert!(paras[0].contains("First readable paragraph"));
        assert!(paras[1].contains("avoids tab clutter"));
    }

    #[test]
    fn hit_tests_promote_close_and_backdrop() {
        let geo = PeekGeometry::compute(1200.0, 800.0, 74.0, 1.0);
        assert_eq!(geo.hit(geo.promote_btn.x + 5.0, geo.promote_btn.y + 5.0), PeekHit::Promote);
        assert_eq!(geo.hit(geo.close_btn.x + 5.0, geo.close_btn.y + 5.0), PeekHit::Close);
        assert_eq!(geo.hit(geo.card.x + 20.0, geo.card.y + 100.0), PeekHit::Card);
        assert_eq!(geo.hit(4.0, 100.0), PeekHit::Backdrop);
    }
}
