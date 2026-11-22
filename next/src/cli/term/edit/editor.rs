//! The editor: a draft, a cursor, history, and a renderer into [`Frame`].
//!
//! Phase 0 core: one `String` draft with a byte cursor on grapheme boundaries. The mention
//! machinery (`@` queries, menu, atoms), multiline navigation, selection and history
//! recall are U10.

use std::num::NonZeroU16;

use super::{
    Attachment, Event, Frame, Key, KeyCode, MenuItem, Mods, Outcome, Revision, Stale, Style,
    Submission, graphemes, width,
};

/// A line editor. Pure data: feed it [`Event`]s, render it into a [`Frame`].
#[derive(Clone, Debug)]
pub(crate) struct Editor {
    prompt: String,
    placeholder: String,
    draft: String,
    /// Byte offset into `draft`, always on a grapheme boundary.
    cursor: usize,
    history: Vec<String>,
    rev: Revision,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    /// An empty editor with no prompt and no placeholder.
    #[must_use]
    pub(crate) fn new() -> Self {
        Editor {
            prompt: String::new(),
            placeholder: String::new(),
            draft: String::new(),
            cursor: 0,
            history: Vec::new(),
            rev: Revision::zero(),
        }
    }

    /// Sets the prompt drawn before the draft (styled [`Style::PROMPT`]).
    pub(crate) fn set_prompt(&mut self, prompt: &str) {
        self.prompt.clear();
        self.prompt.push_str(prompt);
    }

    /// Sets the text drawn while the draft is empty (styled [`Style::PLACEHOLDER`]).
    pub(crate) fn set_placeholder(&mut self, text: &str) {
        self.placeholder.clear();
        self.placeholder.push_str(text);
    }

    /// Applies one event and says what the host must do about it.
    ///
    /// Every change to the draft bumps the [`Revision`] and returns [`Outcome::Redraw`] (or
    /// a more specific outcome); an event the editor does not handle returns
    /// [`Outcome::None`].
    pub(crate) fn event(&mut self, event: Event) -> Outcome {
        match event {
            Event::Key(key) => self.key(key),
            Event::Paste(text) => self.insert(&text),
            Event::Resize { .. } | Event::Focus(_) => Outcome::Redraw,
        }
    }

    /// Applies `events` lazily, yielding one [`Outcome`] per event as it is consumed.
    pub(crate) fn events<'a, I>(&'a mut self, events: I) -> impl Iterator<Item = Outcome> + 'a
    where
        I: IntoIterator<Item = Event>,
        I::IntoIter: 'a,
    {
        events.into_iter().map(move |event| self.event(event))
    }

    /// Shows `items` as the menu for the query opened at `rev`.
    ///
    /// Ignored (returns `false`) when `rev` is stale.
    ///
    /// # Panics
    ///
    /// Phase 0: panics on a current revision, the menu is U10.
    #[expect(clippy::needless_pass_by_value, reason = "Phase 0 stub (U10)")]
    pub(crate) fn set_menu(
        &mut self,
        rev: Revision,
        items: impl IntoIterator<Item = MenuItem>,
    ) -> bool {
        if rev != self.rev {
            return false;
        }
        todo!("U10: menu state, selection and rendering")
    }

    /// Replaces the open query's range with an indivisible atom.
    ///
    /// # Errors
    ///
    /// [`Stale`] when `rev` is not the current revision.
    ///
    /// # Panics
    ///
    /// Phase 0: panics on a current revision, atoms are U10.
    #[expect(clippy::needless_pass_by_value, reason = "Phase 0 stub (U10)")]
    pub(crate) fn attach(&mut self, rev: Revision, attachment: Attachment) -> Result<(), Stale> {
        if rev != self.rev {
            return Err(Stale);
        }
        todo!("U10: atoms: replace the query range, delete as a unit, render Style::ATOM")
    }

    /// Renders the prompt and draft into `frame`, soft-wrapping at `cols` display columns.
    ///
    /// `frame` is cleared first. The cursor is `(row, column)`; when it sits at the end of
    /// a full row it is placed at the start of the next one (the pending-wrap rule).
    pub(crate) fn render(&self, cols: NonZeroU16, frame: &mut Frame) {
        frame.clear();
        frame.push_row();
        let mut layout = Layout {
            frame,
            cols: usize::from(cols.get()),
            col: 0,
        };
        for g in graphemes(&self.prompt) {
            layout.put(g, Style::PROMPT, false);
        }
        if self.draft.is_empty() {
            layout.cursor_here();
            for g in graphemes(&self.placeholder) {
                layout.put(g, Style::PLACEHOLDER, false);
            }
            return;
        }
        let mut offset = 0;
        for g in graphemes(&self.draft) {
            layout.put(g, Style::TEXT, offset == self.cursor);
            offset += g.len();
        }
        if self.cursor == self.draft.len() {
            layout.cursor_here();
        }
    }

    /// Iterates the history, oldest first.
    pub(crate) fn history(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.history.iter().map(String::as_str)
    }

    /// Appends `entry` to the history, skipping empty entries and repeats of the last one.
    pub(crate) fn push_history(&mut self, entry: &str) {
        if entry.is_empty() || self.history.last().is_some_and(|last| last == entry) {
            return;
        }
        self.history.push(entry.to_owned());
    }

    fn key(&mut self, key: Key) -> Outcome {
        let ctrl = key.mods.contains(Mods::CTRL);
        let plain = !(ctrl || key.mods.contains(Mods::ALT) || key.mods.contains(Mods::SUPER));
        match key.code {
            KeyCode::Char('c') if ctrl => {
                if self.draft.is_empty() {
                    Outcome::Interrupt
                } else {
                    self.draft.clear();
                    self.cursor = 0;
                    self.changed()
                }
            }
            KeyCode::Char('d') if ctrl => {
                if self.draft.is_empty() {
                    Outcome::Eof
                } else {
                    self.delete_forward()
                }
            }
            KeyCode::Char(c) if plain => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Enter => self.submit(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Left => self.move_to(self.prev_boundary()),
            KeyCode::Right => self.move_to(self.next_boundary()),
            KeyCode::Home => self.move_to(0),
            KeyCode::End => self.move_to(self.draft.len()),
            _ => Outcome::None,
        }
    }

    fn changed(&mut self) -> Outcome {
        self.rev.bump();
        Outcome::Redraw
    }

    fn insert(&mut self, text: &str) -> Outcome {
        if text.is_empty() {
            return Outcome::None;
        }
        self.draft.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.changed()
    }

    fn submit(&mut self) -> Outcome {
        let text: Box<str> = std::mem::take(&mut self.draft).into();
        self.cursor = 0;
        self.push_history(&text);
        self.rev.bump();
        Outcome::Submit(Submission {
            text,
            attachments: Box::default(),
        })
    }

    fn backspace(&mut self) -> Outcome {
        let start = self.prev_boundary();
        if start == self.cursor {
            return Outcome::None;
        }
        self.draft.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.changed()
    }

    fn delete_forward(&mut self) -> Outcome {
        let end = self.next_boundary();
        if end == self.cursor {
            return Outcome::None;
        }
        self.draft.replace_range(self.cursor..end, "");
        self.changed()
    }

    fn move_to(&mut self, pos: usize) -> Outcome {
        if pos == self.cursor {
            return Outcome::None;
        }
        self.cursor = pos;
        Outcome::Redraw
    }

    fn prev_boundary(&self) -> usize {
        graphemes(&self.draft[..self.cursor])
            .last()
            .map_or(0, |g| self.cursor - g.len())
    }

    fn next_boundary(&self) -> usize {
        graphemes(&self.draft[self.cursor..])
            .next()
            .map_or(self.cursor, |g| self.cursor + g.len())
    }
}

/// Lays graphemes into a frame, wrapping at a column limit.
struct Layout<'a> {
    frame: &'a mut Frame,
    cols: usize,
    col: usize,
}

impl Layout<'_> {
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "Phase 0 layout; U10 replaces it"
    )]
    fn new_row(&mut self, soft: bool) {
        if soft {
            self.frame.row_mut().set_soft_wrapped();
        }
        self.frame.push_row();
        self.col = 0;
    }

    fn mark_cursor(&mut self) {
        let row = self.frame.rows().len().saturating_sub(1);
        self.frame.set_cursor(
            u16::try_from(row).unwrap_or(u16::MAX),
            u16::try_from(self.col).unwrap_or(u16::MAX),
        );
    }

    /// Puts the cursor at the current position, first wrapping if the row is full.
    fn cursor_here(&mut self) {
        if self.col >= self.cols {
            self.new_row(true);
        }
        self.mark_cursor();
    }

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "Phase 0 layout; U10 replaces it"
    )]
    fn put(&mut self, g: &str, style: Style, at_cursor: bool) {
        if g == "\n" || g == "\r\n" {
            if at_cursor {
                self.mark_cursor();
            }
            self.new_row(false);
            return;
        }
        let w = width(g).min(self.cols);
        if w == 0 {
            if at_cursor {
                self.mark_cursor();
            }
            return;
        }
        if self.col + w > self.cols {
            self.new_row(true);
        }
        if at_cursor {
            self.mark_cursor();
        }
        self.frame.row_mut().push(g, style);
        self.col += w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> Event {
        Event::Key(code.into())
    }

    fn ctrl(c: char) -> Event {
        Event::Key(Key::new(KeyCode::Char(c), Mods::CTRL))
    }

    fn type_str(ed: &mut Editor, s: &str) {
        for c in s.chars() {
            assert_eq!(ed.event(key(KeyCode::Char(c))), Outcome::Redraw);
        }
    }

    /// The frame as `text|soft` rows plus the cursor.
    fn dump(ed: &Editor, cols: u16) -> (Vec<String>, (u16, u16)) {
        let mut frame = Frame::default();
        ed.render(NonZeroU16::new(cols).expect("nonzero"), &mut frame);
        let rows = frame
            .rows()
            .map(|r| {
                let text: String = r.runs().map(|(t, _)| t).collect();
                if r.soft_wrapped() {
                    format!("{text}~")
                } else {
                    text
                }
            })
            .collect();
        (rows, frame.cursor())
    }

    #[test]
    fn typing_and_editing() {
        let mut ed = Editor::new();
        type_str(&mut ed, "helo");
        ed.event(key(KeyCode::Left));
        type_str(&mut ed, "l");
        assert_eq!(ed.draft, "hello");
        assert_eq!(ed.event(key(KeyCode::Backspace)), Outcome::Redraw);
        assert_eq!(ed.event(key(KeyCode::Delete)), Outcome::Redraw);
        assert_eq!(ed.draft, "hel");
        ed.event(key(KeyCode::Home));
        assert_eq!(ed.event(key(KeyCode::Backspace)), Outcome::None);
        assert_eq!(ed.event(key(KeyCode::Left)), Outcome::None);
        ed.event(key(KeyCode::End));
        assert_eq!(ed.event(key(KeyCode::Delete)), Outcome::None);
        assert_eq!(ed.event(key(KeyCode::Up)), Outcome::None);
    }

    #[test]
    fn graphemes_move_and_delete_as_units() {
        let mut ed = Editor::new();
        ed.event(Event::Paste("ae\u{301}".into()));
        assert_eq!(ed.event(key(KeyCode::Backspace)), Outcome::Redraw);
        assert_eq!(ed.draft, "a");
    }

    #[test]
    fn revision_bumps_on_draft_change_only() {
        let mut ed = Editor::new();
        let r0 = ed.rev;
        ed.event(key(KeyCode::Char('a')));
        let r1 = ed.rev;
        assert!(r1 > r0);
        ed.event(key(KeyCode::Left));
        assert_eq!(ed.rev, r1);
    }

    #[test]
    fn submit_clears_and_records_history() {
        let mut ed = Editor::new();
        type_str(&mut ed, "hi");
        let Outcome::Submit(s) = ed.event(key(KeyCode::Enter)) else {
            panic!("not a submit")
        };
        assert_eq!(&*s.text, "hi");
        assert!(s.attachments.is_empty());
        assert_eq!(ed.draft, "");
        assert_eq!(ed.history().collect::<Vec<_>>(), ["hi"]);
    }

    #[test]
    fn interrupt_and_eof() {
        let mut ed = Editor::new();
        assert_eq!(ed.event(ctrl('c')), Outcome::Interrupt);
        assert_eq!(ed.event(ctrl('d')), Outcome::Eof);
        type_str(&mut ed, "x");
        assert_eq!(ed.event(ctrl('c')), Outcome::Redraw);
        assert_eq!(ed.draft, "");
        assert_eq!(
            ed.event(Event::Key(Key::new(KeyCode::Char('x'), Mods::ALT))),
            Outcome::None
        );
    }

    #[test]
    fn paste_keeps_newlines_and_resize_redraws() {
        let mut ed = Editor::new();
        assert_eq!(ed.event(Event::Paste("a\nb".into())), Outcome::Redraw);
        assert_eq!(ed.draft, "a\nb");
        assert_eq!(ed.event(Event::Paste("".into())), Outcome::None);
        assert_eq!(
            ed.event(Event::Resize { cols: 80, rows: 24 }),
            Outcome::Redraw
        );
        assert_eq!(ed.event(Event::Focus(true)), Outcome::Redraw);
    }

    #[test]
    fn events_is_lazy() {
        let mut ed = Editor::new();
        let mut out = ed.events([key(KeyCode::Char('a')), key(KeyCode::Char('b'))]);
        assert_eq!(out.next(), Some(Outcome::Redraw));
        drop(out);
        assert_eq!(ed.draft, "a");
    }

    #[test]
    fn history_skips_empty_and_repeats() {
        let mut ed = Editor::new();
        for e in ["", "a", "a", "b", "a"] {
            ed.push_history(e);
        }
        assert_eq!(ed.history().collect::<Vec<_>>(), ["a", "b", "a"]);
        assert_eq!(ed.history().next_back(), Some("a"));
    }

    #[test]
    fn stale_menu_and_attach_are_rejected_without_panic() {
        let mut ed = Editor::new();
        let stale = ed.rev;
        type_str(&mut ed, "@");
        assert!(!ed.set_menu(stale, []));
        let atom = Attachment {
            id: 1,
            value: "a/b".into(),
            display: "b".into(),
        };
        assert_eq!(ed.attach(stale, atom), Err(Stale));
    }

    #[test]
    fn render_prompt_and_draft() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        type_str(&mut ed, "hi");
        assert_eq!(dump(&ed, 10), (vec!["> hi".to_owned()], (0, 4)));
    }

    #[test]
    fn render_placeholder() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        ed.set_placeholder("ask");
        let mut frame = Frame::default();
        ed.render(NonZeroU16::new(10).expect("nonzero"), &mut frame);
        let runs: Vec<_> = frame.rows().next().expect("a row").runs().collect();
        assert_eq!(runs, [("> ", Style::PROMPT), ("ask", Style::PLACEHOLDER)]);
        assert_eq!(frame.cursor(), (0, 2));
    }

    #[test]
    fn render_soft_wraps_at_narrow_width() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        type_str(&mut ed, "hello world");
        assert_eq!(
            dump(&ed, 10),
            (vec!["> hello wo~".to_owned(), "rld".to_owned()], (1, 3))
        );
    }

    #[test]
    fn render_cursor_at_full_row_pends_onto_next_row() {
        let mut ed = Editor::new();
        type_str(&mut ed, "abcd");
        assert_eq!(
            dump(&ed, 4),
            (vec!["abcd~".to_owned(), String::new()], (1, 0))
        );
    }

    #[test]
    fn render_wide_chars_never_split() {
        let mut ed = Editor::new();
        type_str(&mut ed, "a日本");
        assert_eq!(
            dump(&ed, 4),
            (vec!["a日~".to_owned(), "本".to_owned()], (1, 2))
        );
    }

    #[test]
    fn render_cursor_mid_draft_and_hard_newline() {
        let mut ed = Editor::new();
        ed.event(Event::Paste("ab\ncd".into()));
        ed.event(key(KeyCode::Left));
        ed.event(key(KeyCode::Left));
        ed.event(key(KeyCode::Left));
        assert_eq!(
            dump(&ed, 10),
            (vec!["ab".to_owned(), "cd".to_owned()], (0, 2))
        );
    }
}
