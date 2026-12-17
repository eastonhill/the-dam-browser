//! Modal page dialogs for JavaScript `alert()`, `confirm()`, and `prompt()`.
//!
//! Shown as an overlay in the browser window above the page, with an option to
//! suppress further dialogs from the page once it has shown more than one
//! (preventing `while (true) alert(...)` traps).

use crate::chrome::ChromeCache;
use crate::lineedit::LineEdit;
use crate::theme::Theme;
use crate::view;
use slop_gfx::{Canvas, FontLibrary};
use winit::keyboard::{Key, NamedKey};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt { default: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogReply {
    AlertDone,
    Confirm(bool),
    Prompt(Option<String>),
}

/// Request sent from a tab's script thread to the window UI.
pub struct DialogRequest {
    pub origin: String,
    pub kind: DialogKind,
    pub message: String,
    /// Show the "Blockera fler dialoger från den här sidan" checkbox.
    pub can_suppress: bool,
    pub reply: std::sync::mpsc::Sender<(DialogReply, bool)>,
}

/// Active modal dialog state owned by `App`.
pub struct ModalDialog {
    pub navigation: u64,
    pub origin: String,
    pub kind: DialogKind,
    pub message: String,
    pub can_suppress: bool,
    pub suppress: bool,
    pub input: LineEdit,
    title_override: Option<String>,
    ok_label: &'static str,
    cancel_label: &'static str,
    reply: Option<std::sync::mpsc::Sender<(DialogReply, bool)>>,
    // Hit rectangles updated during paint (in physical window pixels).
    ok_rect: (f32, f32, f32, f32),
    cancel_rect: Option<(f32, f32, f32, f32)>,
    suppress_rect: Option<(f32, f32, f32, f32)>,
}

impl ModalDialog {
    pub fn new(navigation: u64, req: DialogRequest) -> Self {
        let input = match &req.kind {
            DialogKind::Prompt { default } => {
                let mut e = LineEdit::new(default);
                e.select_all();
                e
            }
            _ => LineEdit::default(),
        };
        ModalDialog {
            navigation,
            origin: crate::security_ui::safe_display_host(&crate::security_ui::sanitize_ui_line(&req.origin, 256)),
            kind: req.kind,
            message: crate::security_ui::sanitize_dialog_message(&req.message, 4096),
            can_suppress: req.can_suppress,
            suppress: false,
            input,
            title_override: None,
            ok_label: "OK",
            cancel_label: "Avbryt",
            reply: Some(req.reply),
            ok_rect: (0.0, 0.0, 0.0, 0.0),
            cancel_rect: None,
            suppress_rect: None,
        }
    }

    /// Create a browser-owned confirmation dialog (e.g. executable download warning).
    pub fn browser_confirm(
        title: impl Into<String>,
        message: impl Into<String>,
        ok_label: &'static str,
        cancel_label: &'static str,
    ) -> (Self, std::sync::mpsc::Receiver<(DialogReply, bool)>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let dlg = ModalDialog {
            navigation: 0,
            origin: String::new(),
            kind: DialogKind::Confirm,
            message: crate::security_ui::sanitize_dialog_message(&message.into(), 4096),
            can_suppress: false,
            suppress: false,
            input: LineEdit::default(),
            title_override: Some(crate::security_ui::sanitize_ui_line(&title.into(), 256)),
            ok_label,
            cancel_label,
            reply: Some(tx),
            ok_rect: (0.0, 0.0, 0.0, 0.0),
            cancel_rect: None,
            suppress_rect: None,
        };
        (dlg, rx)
    }

    pub fn finish(&mut self, accepted: bool) {
        let Some(tx) = self.reply.take() else { return };
        let answer = match &self.kind {
            DialogKind::Alert => DialogReply::AlertDone,
            DialogKind::Confirm => DialogReply::Confirm(accepted),
            DialogKind::Prompt { .. } => DialogReply::Prompt(if accepted { Some(self.input.text().to_string()) } else { None }),
        };
        let _ = tx.send((answer, self.suppress));
    }

    /// Handle a key press; returns `true` when the dialog closed.
    pub fn on_key(&mut self, key: &Key, text: Option<&str>, ctrl: bool, shift: bool) -> bool {
        let is_prompt = matches!(self.kind, DialogKind::Prompt { .. });
        match key {
            Key::Named(NamedKey::Escape) => {
                self.finish(false);
                return true;
            }
            Key::Named(NamedKey::Enter) => {
                self.finish(true);
                return true;
            }
            Key::Named(NamedKey::Space) if !is_prompt && self.title_override.is_none() => {
                self.finish(true);
                return true;
            }
            Key::Named(NamedKey::Backspace) if is_prompt => self.input.backspace(ctrl),
            Key::Named(NamedKey::Delete) if is_prompt => self.input.delete(ctrl),
            Key::Named(NamedKey::ArrowLeft) if is_prompt => self.input.left(ctrl, shift),
            Key::Named(NamedKey::ArrowRight) if is_prompt => self.input.right(ctrl, shift),
            Key::Named(NamedKey::Home) if is_prompt => self.input.move_to(0, shift),
            Key::Named(NamedKey::End) if is_prompt => {
                let end = self.input.text().len();
                self.input.move_to(end, shift);
            }
            Key::Character(c) if is_prompt && ctrl && c.eq_ignore_ascii_case("a") => self.input.select_all(),
            Key::Character(c) if is_prompt && ctrl && c.eq_ignore_ascii_case("c") => {
                let sel = self.input.selected_text().to_string();
                if !sel.is_empty() {
                    let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(sel));
                }
            }
            Key::Character(c) if is_prompt && ctrl && c.eq_ignore_ascii_case("x") => {
                let cut = self.input.cut();
                if !cut.is_empty() {
                    let _ = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(cut));
                }
            }
            Key::Character(c) if is_prompt && ctrl && c.eq_ignore_ascii_case("v") => {
                if let Ok(pasted) = arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
                    self.input.insert(&pasted);
                }
            }
            _ if is_prompt && !ctrl => {
                if let Some(t) = text.filter(|t| !t.is_empty() && t.chars().all(|c| !c.is_control())) {
                    self.input.insert(t);
                }
            }
            _ => {}
        }
        false
    }

    pub fn on_ime(&mut self, text: &str) {
        if matches!(self.kind, DialogKind::Prompt { .. }) {
            self.input.insert(text);
        }
    }

    /// Handle a left mouse click at `pos` (physical px). Returns `true` if closed.
    pub fn on_click(&mut self, pos: (f32, f32)) -> bool {
        let hit = |r: (f32, f32, f32, f32)| pos.0 >= r.0 && pos.0 <= r.0 + r.2 && pos.1 >= r.1 && pos.1 <= r.1 + r.3;
        if hit(self.ok_rect) {
            self.finish(true);
            return true;
        }
        if self.cancel_rect.is_some_and(hit) {
            self.finish(false);
            return true;
        }
        if self.suppress_rect.is_some_and(hit) {
            self.suppress = !self.suppress;
        }
        false
    }

    pub fn paint_themed(&mut self, canvas: &mut Canvas, fonts: &mut FontLibrary, cache: &mut ChromeCache, theme: &Theme, cursor: (f32, f32), scale: f32) {
        let s = scale.max(1.0);
        let px = |v: f32| (v * s).round() as i32;
        let (cw, ch) = (canvas.width as i32, canvas.height as i32);
        canvas.set_clip(None);
        canvas.blend_rect(0, 0, cw, ch, 0x000000, if theme.is_dark { 140 } else { 95 });

        let pad = px(20.0);
        let box_w = px(460.0).min(cw - px(32.0)).max(px(260.0));
        let title_size = 15.0 * s;
        let body_size = 13.5 * s;
        let small_size = 12.0 * s;

        let key = view::ui_font(fonts);
        let bold = view::ui_font_bold(fonts);
        let line_h = (body_size * 1.45).round();
        let inner_w = (box_w - 2 * pad) as f32;
        let wrapped = wrap_lines(fonts, key, &self.message, body_size, inner_w, 8);
        let is_prompt = matches!(self.kind, DialogKind::Prompt { .. });
        let has_cancel = !matches!(self.kind, DialogKind::Alert);

        let mut box_h = pad + px(30.0) + (wrapped.len().max(1) as i32) * (line_h as i32) + px(14.0);
        if is_prompt {
            box_h += px(44.0);
        }
        if self.can_suppress {
            box_h += px(28.0);
        }
        box_h += px(38.0) + pad;

        let x = (cw - box_w) / 2;
        let y = ((ch - box_h) * 36 / 100).max(px(24.0));
        let rad = [px(12.0); 4];

        view::paint_shadow(canvas, &mut cache.masks, x, y, box_w, box_h, rad, 0, px(8.0), px(24.0), 0, theme.shadow_color, theme.shadow_alpha.saturating_add(24));
        view::paint_round_rect(canvas, &mut cache.masks, x, y, box_w, box_h, rad, theme.popup_bg, 255);
        view::paint_round_border(canvas, &mut cache.masks, x, y, box_w, box_h, rad, [px(1.0).max(1); 4], theme.popup_border, 255);

        let title = if let Some(custom) = &self.title_override {
            custom.clone()
        } else if self.origin.is_empty() {
            "Sidan säger".to_string()
        } else {
            format!("{} säger", self.origin)
        };
        let mut cy = y + pad;
        fonts.get(bold).draw_clipped(canvas, &title, (x + pad) as f32, cy as f32 + title_size * 0.85, title_size, theme.text, (x + box_w - pad) as f32);
        cy += px(30.0);

        for line in &wrapped {
            fonts.get(key).draw_clipped(canvas, line, (x + pad) as f32, cy as f32 + body_size * 0.85, body_size, theme.muted, (x + box_w - pad) as f32);
            cy += line_h as i32;
        }
        cy += px(12.0);

        if is_prompt {
            let (ix, iy, iw, ih) = (x + pad, cy, box_w - 2 * pad, px(34.0));
            let frad = [px(8.0); 4];
            view::paint_round_rect(canvas, &mut cache.masks, ix, iy, iw, ih, frad, theme.field_focus_bg, 255);
            view::paint_round_border(canvas, &mut cache.masks, ix, iy, iw, ih, frad, [px(2.0).max(2); 4], theme.field_focus, 255);
            let font = fonts.get(key);
            let txt = self.input.text();
            let tx = ix as f32 + 10.0 * s;
            let ty = iy as f32 + (ih as f32 + body_size * 0.7) / 2.0;
            if let Some((a, b)) = self.input.selection() {
                let x0 = (tx + font.measure(&txt[..a], body_size)) as i32;
                let x1 = (tx + font.measure(&txt[..b], body_size)) as i32;
                canvas.blend_rect(x0, iy + px(5.0), (x1 - x0).max(1), ih - px(10.0), theme.accent, 80);
            }
            font.draw_clipped(canvas, txt, tx, ty, body_size, theme.text, (ix + iw - px(8.0)) as f32);
            let caret_x = (tx + font.measure(&txt[..self.input.caret()], body_size)) as i32;
            if caret_x < ix + iw - px(6.0) {
                canvas.fill_rect(caret_x, iy + px(6.0), px(1.5).max(1), ih - px(12.0), theme.accent);
            }
            cy += px(44.0);
        }

        if self.can_suppress {
            let cb = px(16.0);
            let cby = cy + px(2.0);
            let cr = [px(4.0); 4];
            view::paint_round_rect(canvas, &mut cache.masks, x + pad, cby, cb, cb, cr, if self.suppress { theme.accent } else { theme.field_focus_bg }, 255);
            view::paint_round_border(canvas, &mut cache.masks, x + pad, cby, cb, cb, cr, [px(1.0).max(1); 4], if self.suppress { theme.accent } else { theme.popup_border }, 255);
            let font = fonts.get(key);
            if self.suppress {
                font.draw_clipped(canvas, "✓", (x + pad + px(3.0)) as f32, (cby + px(13.0)) as f32, small_size, 0xffffff, (x + pad + cb) as f32);
            }
            font.draw_clipped(canvas, "Blockera fler dialoger från den här sidan", (x + pad + cb + px(8.0)) as f32, (cy + px(14.0)) as f32, small_size, theme.muted, (x + box_w - pad) as f32);
            self.suppress_rect = Some(((x + pad) as f32, cy as f32, (box_w - 2 * pad) as f32, px(22.0) as f32));
            cy += px(28.0);
        } else {
            self.suppress_rect = None;
        }

        let bf = fonts.get(bold);
        let ok_tw = bf.measure(self.ok_label, body_size);
        let c_tw = bf.measure(self.cancel_label, body_size);
        let btn_h = px(34.0);
        let ok_w = px(92.0).max((ok_tw + 28.0 * s).ceil() as i32);
        let ok_x = x + box_w - pad - ok_w;
        let ok_y = cy + px(4.0);
        let brad = [px(8.0); 4];
        let hit = |r: (f32, f32, f32, f32)| cursor.0 >= r.0 && cursor.0 <= r.0 + r.2 && cursor.1 >= r.1 && cursor.1 <= r.1 + r.3;
        self.ok_rect = (ok_x as f32, ok_y as f32, ok_w as f32, btn_h as f32);
        view::paint_round_rect(canvas, &mut cache.masks, ok_x, ok_y, ok_w, btn_h, brad, theme.accent, 255);
        let bf = fonts.get(bold);
        bf.draw(canvas, self.ok_label, ok_x as f32 + (ok_w as f32 - ok_tw) * 0.5, ok_y as f32 + (btn_h as f32 + body_size * 0.7) * 0.5, body_size, 0xffffff);

        if has_cancel {
            let cancel_w = px(98.0).max((c_tw + 28.0 * s).ceil() as i32);
            let cancel_x = ok_x - px(10.0) - cancel_w;
            let cr = (cancel_x as f32, ok_y as f32, cancel_w as f32, btn_h as f32);
            self.cancel_rect = Some(cr);
            let bg = if hit(cr) { theme.btn_hover } else { theme.popup_hover };
            view::paint_round_rect(canvas, &mut cache.masks, cancel_x, ok_y, cancel_w, btn_h, brad, bg, 255);
            view::paint_round_border(canvas, &mut cache.masks, cancel_x, ok_y, cancel_w, btn_h, brad, [px(1.0).max(1); 4], theme.popup_border, 255);
            let bf = fonts.get(bold);
            bf.draw(canvas, self.cancel_label, cancel_x as f32 + (cancel_w as f32 - c_tw) * 0.5, ok_y as f32 + (btn_h as f32 + body_size * 0.7) * 0.5, body_size, theme.text);
        } else {
            self.cancel_rect = None;
        }
    }
}

impl Drop for ModalDialog {
    fn drop(&mut self) {
        // Never leave a script thread blocked if the dialog or tab is dropped.
        self.finish(false);
    }
}

fn wrap_lines(fonts: &mut FontLibrary, font_id: slop_gfx::FontKey, text: &str, size: f32, max_w: f32, max_lines: usize) -> Vec<String> {
    let renderer = fonts.get(font_id);
    let mut lines = Vec::new();
    for para in text.lines() {
        if para.is_empty() {
            lines.push(String::new());
            if lines.len() >= max_lines {
                break;
            }
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if !cur.is_empty() && renderer.measure(&cand, size) > max_w {
                lines.push(cur);
                if lines.len() >= max_lines {
                    return lines;
                }
                cur = word.to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
            if lines.len() >= max_lines {
                break;
            }
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_dialog_edits_and_replies_with_suppress_flag() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut dlg = ModalDialog::new(
            1,
            DialogRequest {
                origin: "example.test".into(),
                kind: DialogKind::Prompt { default: "old".into() },
                message: "Skriv namn:".into(),
                can_suppress: true,
                reply: tx,
            },
        );
        // Default text is pre-selected, so typing replaces it.
        assert!(!dlg.on_key(&Key::Character("n".into()), Some("nytt"), false, false));
        dlg.suppress = true;
        assert!(dlg.on_key(&Key::Named(NamedKey::Enter), None, false, false));
        assert_eq!(rx.recv().unwrap(), (DialogReply::Prompt(Some("nytt".into())), true));
    }

    #[test]
    fn confirm_dialog_escape_cancels() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut dlg = ModalDialog::new(
            2,
            DialogRequest {
                origin: "example.test".into(),
                kind: DialogKind::Confirm,
                message: "Ta bort?".into(),
                can_suppress: false,
                reply: tx,
            },
        );
        assert!(dlg.on_key(&Key::Named(NamedKey::Escape), None, false, false));
        assert_eq!(rx.recv().unwrap(), (DialogReply::Confirm(false), false));
    }
}
