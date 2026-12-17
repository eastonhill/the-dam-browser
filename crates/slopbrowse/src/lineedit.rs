//! A one-line text field's contents, caret and selection: the address bar
//! while it is being edited.

/// Text with a caret and an optional selection (from `anchor` to `caret`).
/// Positions are byte offsets on character boundaries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LineEdit {
    text: String,
    caret: usize,
    anchor: Option<usize>,
}

impl LineEdit {
    /// `text` with the caret at its end.
    pub fn new(text: &str) -> LineEdit {
        LineEdit { text: text.to_string(), caret: text.len(), anchor: None }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The selected byte range, if anything is selected.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        (a != self.caret).then(|| (a.min(self.caret), a.max(self.caret)))
    }

    pub fn selected_text(&self) -> &str {
        self.selection().map_or("", |(a, b)| &self.text[a..b])
    }

    /// Inline completion: `typed` followed by `rest`, the rest selected so
    /// that typing on replaces it.
    pub fn complete(&mut self, typed: &str, rest: &str) {
        self.text = format!("{typed}{rest}");
        self.anchor = Some(self.text.len());
        self.caret = typed.len();
    }

    /// Replace everything, caret at the end.
    pub fn set(&mut self, text: &str) {
        *self = LineEdit::new(text);
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.caret = self.text.len();
    }

    /// Put the caret at `at` (rounded to a character boundary); `extend`
    /// keeps the selection's other end where it is.
    pub fn move_to(&mut self, at: usize, extend: bool) {
        let mut at = at.min(self.text.len());
        while !self.text.is_char_boundary(at) {
            at -= 1;
        }
        if extend {
            self.anchor.get_or_insert(self.caret);
        } else {
            self.anchor = None;
        }
        self.caret = at;
    }

    /// Type `s` over the selection. Control characters (newlines from a
    /// paste) become spaces, as one line has no room for them.
    pub fn insert(&mut self, s: &str) {
        let clean: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let (a, b) = self.selection().unwrap_or((self.caret, self.caret));
        self.text.replace_range(a..b, &clean);
        self.caret = a + clean.len();
        self.anchor = None;
    }

    /// Type `s` over the selection, preserving newlines and tabs (for `<textarea>` and `contenteditable`).
    pub fn insert_multiline(&mut self, s: &str) {
        let clean: String = s.chars().filter(|&c| !c.is_control() || c == '\n' || c == '\t').collect();
        let (a, b) = self.selection().unwrap_or((self.caret, self.caret));
        self.text.replace_range(a..b, &clean);
        self.caret = a + clean.len();
        self.anchor = None;
    }

    fn prev_char(&self, at: usize) -> usize {
        self.text[..at].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn next_char(&self, at: usize) -> usize {
        self.text[at..].chars().next().map_or(at, |c| at + c.len_utf8())
    }

    /// Where Ctrl+← goes from `at`: the start of the word before it.
    /// Words are runs of letters and digits; `/`, `.` and the like separate
    /// them, so a URL can be taken apart piece by piece.
    pub fn word_left(&self, at: usize) -> usize {
        let word = |c: char| c.is_alphanumeric();
        let before: Vec<(usize, char)> = self.text[..at].char_indices().collect();
        let mut i = before.len();
        while i > 0 && !word(before[i - 1].1) {
            i -= 1;
        }
        while i > 0 && word(before[i - 1].1) {
            i -= 1;
        }
        before.get(i).map_or(at, |&(p, _)| p)
    }

    /// Where Ctrl+→ goes from `at`: the end of the next word.
    pub fn word_right(&self, at: usize) -> usize {
        let word = |c: char| c.is_alphanumeric();
        let mut chars = self.text[at..].char_indices().peekable();
        while chars.next_if(|&(_, c)| !word(c)).is_some() {}
        while chars.next_if(|&(_, c)| word(c)).is_some() {}
        chars.peek().map_or(self.text.len(), |&(i, _)| at + i)
    }

    /// Delete the selection, or from the caret to `to`.
    fn delete_to(&mut self, to: usize) {
        if let Some((a, b)) = self.selection() {
            self.text.replace_range(a..b, "");
            self.caret = a;
        } else {
            let (a, b) = (to.min(self.caret), to.max(self.caret));
            self.text.replace_range(a..b, "");
            self.caret = a;
        }
        self.anchor = None;
    }

    pub fn backspace(&mut self, word: bool) {
        let to = if word { self.word_left(self.caret) } else { self.prev_char(self.caret) };
        self.delete_to(to);
    }

    pub fn delete(&mut self, word: bool) {
        let to = if word { self.word_right(self.caret) } else { self.next_char(self.caret) };
        self.delete_to(to);
    }

    /// ← and →: a selection collapses to its side first, as in text fields.
    pub fn left(&mut self, word: bool, extend: bool) {
        if let (false, Some((a, _))) = (extend, self.selection()) {
            return self.move_to(a, false);
        }
        let to = if word { self.word_left(self.caret) } else { self.prev_char(self.caret) };
        self.move_to(to, extend);
    }

    pub fn right(&mut self, word: bool, extend: bool) {
        if let (false, Some((_, b))) = (extend, self.selection()) {
            return self.move_to(b, false);
        }
        let to = if word { self.word_right(self.caret) } else { self.next_char(self.caret) };
        self.move_to(to, extend);
    }

    /// The selection's text, removed (Ctrl+X).
    pub fn cut(&mut self) -> String {
        let taken = self.selected_text().to_string();
        if !taken.is_empty() {
            self.delete_to(self.caret);
        }
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_replaces_the_selection() {
        let mut e = LineEdit::new("https://example.com/");
        e.select_all();
        assert_eq!(e.selected_text(), "https://example.com/");
        e.insert("wiki");
        assert_eq!(e.text(), "wiki");
        assert_eq!(e.caret(), 4);
        assert_eq!(e.selection(), None);
        e.insert("pedia.org");
        assert_eq!(e.text(), "wikipedia.org");
    }

    #[test]
    fn caret_moves_and_edits_in_the_middle() {
        let mut e = LineEdit::new("exmple.com");
        e.move_to(0, false);
        e.right(false, false);
        e.right(false, false);
        e.insert("a");
        assert_eq!(e.text(), "example.com");
        e.move_to(usize::MAX, false);
        e.backspace(false);
        assert_eq!(e.text(), "example.co");
        e.move_to(0, false);
        e.delete(false);
        assert_eq!(e.text(), "xample.co");
        // Backspace at the start and Delete at the end do nothing.
        e.move_to(0, false);
        e.backspace(false);
        e.move_to(usize::MAX, false);
        e.delete(false);
        assert_eq!(e.text(), "xample.co");
    }

    #[test]
    fn words_stop_at_url_punctuation() {
        let e = LineEdit::new("https://sv.wikipedia.org/wiki/Rust");
        let end = e.text().len();
        assert_eq!(&e.text()[e.word_left(end)..], "Rust");
        let at = e.word_left(e.word_left(end));
        assert_eq!(&e.text()[at..], "wiki/Rust");
        assert_eq!(e.word_right(0), "https".len());
        assert_eq!(e.word_right(5), "https://sv".len());
        assert_eq!(e.word_left(0), 0);
        assert_eq!(e.word_right(end), end);

        let mut e = LineEdit::new("https://example.com/a/b");
        e.backspace(true);
        assert_eq!(e.text(), "https://example.com/a/");
        e.backspace(true);
        assert_eq!(e.text(), "https://example.com/");
        e.move_to(0, false);
        e.delete(true);
        assert_eq!(e.text(), "://example.com/");
    }

    #[test]
    fn shift_extends_and_arrows_collapse() {
        let mut e = LineEdit::new("abcdef");
        e.move_to(2, false);
        e.right(false, true);
        e.right(false, true);
        assert_eq!(e.selected_text(), "cd");
        // ← without Shift goes to the selection's start.
        e.left(false, false);
        assert_eq!((e.caret(), e.selection()), (2, None));
        e.left(false, true);
        assert_eq!(e.selected_text(), "b");
        e.right(false, false);
        assert_eq!((e.caret(), e.selection()), (2, None));
        e.move_to(6, true);
        assert_eq!(e.cut(), "cdef");
        assert_eq!(e.text(), "ab");
    }

    #[test]
    fn an_inline_completion_is_typed_over_or_accepted() {
        let mut e = LineEdit::new("");
        e.insert("mo");
        e.complete("mo", "ma.org/");
        assert_eq!((e.text(), e.selected_text()), ("moma.org/", "ma.org/"));
        e.insert("z");
        assert_eq!(e.text(), "moz");
        e.complete("moz", "illa.org/");
        e.backspace(false);
        assert_eq!(e.text(), "moz", "Backspace drops only the completion");
        e.complete("moz", "illa.org/");
        e.right(false, false);
        assert_eq!((e.text(), e.caret(), e.selection()), ("mozilla.org/", 12, None));
    }

    #[test]
    fn multibyte_text_and_pasted_newlines() {
        let mut e = LineEdit::new("åäö");
        e.backspace(false);
        assert_eq!(e.text(), "åä");
        e.move_to(1, false); // inside 'å': rounds down to its start
        assert_eq!(e.caret(), 0);
        e.right(false, false);
        assert_eq!(e.caret(), 'å'.len_utf8());
        e.insert("x\ny");
        assert_eq!(e.text(), "åx yä");
    }
}
