//! The editor: buffer + undo + kill ring + history + search + menu, driven by
//! [`Action`]s. Pure: the app reads keys, maps them with
//! [`default_action`](crate::default_action), applies them here, and paints
//! from the read-only accessors.
//!
//! Suggestions are the app's job. Before each frame (and before applying an
//! action for which [`Action::uses_menu`] holds) the app calls
//! [`Editor::wants_suggestions`]; when it returns a key, the app computes
//! suggestions for [`Editor::text`] / [`Editor::cursor`] and hands them back
//! with [`Editor::set_suggestions`] (results for a stale key are ignored, so
//! a background provider is safe). When the provider's data changes, call
//! [`Editor::refresh_suggestions`].
//!
//! A line ends with [`Outcome::Submit`], [`Outcome::Interrupt`] or
//! [`Outcome::Eof`]; the buffer still holds the text (for the final frame)
//! until the app calls [`Editor::new_line`].

use crate::buffer::{Buffer, Token, Unchanged, line_end, line_start, shell_continuation};
use crate::history::{History, Search};
use crate::keymap::Action;
use crate::kill::{KillRing, Side};
use crate::menu::{Menu, Suggestion};
use crate::seg;
use crate::undo::{Kind, Undo};
use alloc::borrow::ToOwned as _;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// What applying an action did, and so what the app repaints or does.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// Nothing visible changed.
    Nothing,
    /// Only the cursor moved (a cursor-only frame suffices).
    Moved,
    /// Text, tokens, menu or search changed: repaint the region.
    Changed,
    /// Refused (nothing to complete, undo, yank, transpose): ring the bell.
    Bell,
    /// A suggestion was accepted (text changed); tell its provider.
    Completed(Suggestion),
    /// The line was submitted (and pushed to history); call [`Editor::new_line`] next.
    Submit(String),
    /// Ctrl+C: the line is abandoned; call [`Editor::new_line`] next.
    Interrupt,
    /// End of input on an empty buffer.
    Eof,
    /// Job control requested (the app suspends, or on Windows treats an
    /// empty buffer as end of input).
    Suspend,
    /// Clear the screen and repaint at the top.
    ClearScreen,
}

/// Screen-row motion, owned by the painter (it knows soft wrap and widths).
pub trait Rows {
    /// The cursor after moving up to `rows` screen rows up (`up`) or down
    /// from `cursor` in `text` with its `tokens`; `None` when it cannot move at all (first /
    /// last row). The editor snaps the result to a grapheme boundary
    /// outside tokens.
    fn move_rows(
        &mut self,
        text: &str,
        tokens: &[Token],
        cursor: usize,
        rows: usize,
        up: bool,
    ) -> Option<usize>;
    /// Rows per page motion (≥ 1).
    fn page_rows(&self) -> usize;
}

/// [`Rows`] over buffer rows (no soft wrap), keeping the display column.
/// The default for [`Editor::apply`]; tests and non-wrapping uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferRows {
    /// Rows per page.
    pub page: usize,
}

impl Default for BufferRows {
    fn default() -> Self {
        Self { page: 8 }
    }
}

impl Rows for BufferRows {
    fn move_rows(
        &mut self,
        text: &str,
        _: &[Token],
        cursor: usize,
        rows: usize,
        up: bool,
    ) -> Option<usize> {
        let cursor = cursor.min(text.len());
        let ls = line_start(text, cursor);
        let col = seg::cols(text.get(ls..cursor)?);
        let (mut start, mut moved) = (ls, 0);
        while moved < rows {
            if up {
                if start == 0 {
                    break;
                }
                start = line_start(text, start - 1);
            } else {
                let le = line_end(text, start);
                if le == text.len() {
                    break;
                }
                start = le + 1;
            }
            moved += 1;
        }
        if moved == 0 {
            return None;
        }
        let row = &text[start..line_end(text, start)];
        Some(start + seg::col_to_offset(row, col))
    }

    fn page_rows(&self) -> usize {
        self.page.max(1)
    }
}

/// Identifies the `(text revision, cursor)` a suggestion query is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SuggestKey {
    /// [`Buffer::rev`] when asked.
    pub rev: u64,
    /// Cursor when asked.
    pub cursor: usize,
}

/// What the previous action was, for kill appending and yank-pop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Last {
    #[default]
    Other,
    Kill,
    Yank {
        start: usize,
        end: usize,
        idx: usize,
        rev: u64,
    },
}

/// The line editor model.
#[derive(Clone, Debug)]
pub struct Editor {
    buf: Buffer,
    history: History,
    undo: Undo,
    kills: KillRing,
    menu: Menu,
    /// Esc hid the menu: no queries until the text changes.
    dismissed: Option<u64>,
    /// The `(rev, cursor)` last seen by [`Editor::wants_suggestions`].
    asked: Option<SuggestKey>,
    search: Option<Search>,
    last_query: String,
    last: Last,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    /// An empty editor with an empty history.
    pub fn new() -> Self {
        Self::with_history(History::new())
    }

    /// An empty editor recalling from `history`.
    pub fn with_history(history: History) -> Self {
        let mut buf = Buffer::new();
        buf.set_journal(true);
        let mut ed = Self {
            buf,
            history,
            undo: Undo::default(),
            kills: KillRing::default(),
            menu: Menu::default(),
            dismissed: None,
            asked: None,
            search: None,
            last_query: String::new(),
            last: Last::Other,
        };
        ed.history.rewind();
        ed
    }

    // ── read side (for painting) ───────────────────────────────────────────

    /// The buffer (text, cursor, tokens, rows).
    pub fn buffer(&self) -> &Buffer {
        &self.buf
    }

    /// The text.
    pub fn text(&self) -> &str {
        self.buf.text()
    }

    /// The cursor byte offset.
    pub fn cursor(&self) -> usize {
        self.buf.cursor()
    }

    /// The tokens, sorted.
    pub fn tokens(&self) -> &[Token] {
        self.buf.tokens()
    }

    /// Text / token revision.
    pub fn rev(&self) -> u64 {
        self.buf.rev()
    }

    /// Rows unchanged since the previous call (the painter's layout cache key).
    pub fn take_unchanged(&mut self) -> Unchanged {
        self.buf.take_unchanged()
    }

    /// The suggestion list, when showing.
    pub fn menu(&self) -> Option<&Menu> {
        self.menu.is_open().then_some(&self.menu)
    }

    /// The reverse search, while active.
    pub fn search(&self) -> Option<&Search> {
        self.search.as_ref()
    }

    /// The history.
    pub fn history(&self) -> &History {
        &self.history
    }

    /// `(undo, redo)` groups available.
    pub fn undo_depth(&self) -> (usize, usize) {
        self.undo.depth()
    }

    // ── configuration ──────────────────────────────────────────────────────

    /// Replace the history (loaded from disk); ends a search.
    pub fn set_history(&mut self, history: History) {
        self.search = None;
        self.history = history;
        self.history.rewind();
    }

    /// Suggestion rows the painter can show (clamped to 1..=6).
    pub fn set_menu_rows(&mut self, rows: usize) {
        self.menu.set_rows(rows);
    }

    /// Start a new line: empty buffer, recall from the newest entry, fresh
    /// undo, menu and search state. The kill ring is kept.
    pub fn new_line(&mut self) {
        self.buf.take();
        self.history.rewind();
        self.undo.clear();
        self.menu.close();
        self.dismissed = None;
        self.asked = None;
        self.search = None;
        self.last = Last::Other;
    }

    /// Put the cursor at `pos` (a click): snapped to a grapheme boundary
    /// outside tokens. Ends a search.
    pub fn set_cursor(&mut self, pos: usize) -> Outcome {
        self.undo.seal();
        self.last = Last::Other;
        self.end_search(false);
        let moved = self.motion(|b| b.set_cursor(pos));
        if self.menu.is_open() && self.menu.key() != Some(self.key()) {
            self.menu.close();
            return Outcome::Changed;
        }
        moved
    }

    // ── suggestions ────────────────────────────────────────────────────────

    /// Whether the app should compute suggestions now, and for which key.
    /// `None` when nothing changed since the last call, while the list is
    /// dismissed (until the text changes), during search, or right after a
    /// token (a finished mention is not a query).
    pub fn wants_suggestions(&mut self) -> Option<SuggestKey> {
        let key = self.key();
        if self.asked == Some(key) {
            return None;
        }
        self.asked = Some(key);
        if self.search.is_some() || self.is_dismissed() || self.buf.token_ends_at(key.cursor) {
            self.menu.close();
            return None;
        }
        Some(key)
    }

    /// What suggestions are for right now.
    fn key(&self) -> SuggestKey {
        SuggestKey {
            rev: self.buf.rev(),
            cursor: self.buf.cursor(),
        }
    }

    /// The user hid the list for this very text.
    fn is_dismissed(&self) -> bool {
        self.dismissed == Some(self.buf.rev())
    }

    /// Show `items`, accepting which replaces `text[start..cursor]`. Ignored
    /// (false) for a stale key; closes the list when `items` is empty or
    /// `start` is not an edit point at or before the cursor. Returns whether
    /// the list is showing.
    pub fn set_suggestions(
        &mut self,
        key: SuggestKey,
        start: usize,
        items: Vec<Suggestion>,
    ) -> bool {
        if key != self.key() {
            return false;
        }
        let ok = self.search.is_none()
            && !self.is_dismissed()
            && start <= key.cursor
            && self.buf.is_edit_point(start)
            && !self.buf.token_ends_at(key.cursor);
        if ok {
            self.menu.open(key, start, items);
        } else {
            self.menu.close();
        }
        self.menu.is_open()
    }

    /// The provider's data changed (a background load landed): the next
    /// [`wants_suggestions`](Self::wants_suggestions) asks again for the same
    /// text. Does not undo a dismissal.
    pub fn refresh_suggestions(&mut self) {
        self.asked = None;
    }

    // ── actions ────────────────────────────────────────────────────────────

    /// Apply `action` with buffer-row vertical motion ([`BufferRows`]).
    pub fn apply(&mut self, action: Action) -> Outcome {
        self.apply_with(action, &mut BufferRows::default())
    }

    /// Apply `action`; vertical motion asks `rows` (the painter's layout).
    pub fn apply_with(&mut self, action: Action, rows: &mut dyn Rows) -> Outcome {
        if !matches!(action, Action::Insert(c) if seg::is_word(c)) {
            self.undo.seal();
        }
        let was_open = self.menu.is_open();
        let last = core::mem::take(&mut self.last);
        let out = if self.search.is_some() {
            self.search_action(action, rows, last)
        } else {
            self.act(action, rows, last)
        };
        if self.menu.is_open() && self.menu.key() != Some(self.key()) {
            self.menu.close();
        }
        match out {
            Outcome::Nothing | Outcome::Moved if was_open && !self.menu.is_open() => {
                Outcome::Changed
            }
            out => out,
        }
    }

    fn search_action(&mut self, action: Action, rows: &mut dyn Rows, last: Last) -> Outcome {
        let Some(s) = &mut self.search else {
            return self.act(action, rows, last);
        };
        match action {
            Action::Insert(c) => s.push(&self.history, c.encode_utf8(&mut [0; 4])),
            Action::InsertText(t) => s.push(&self.history, &t),
            Action::HistorySearch if s.query().is_empty() && !self.last_query.is_empty() => {
                s.push(&self.history, &self.last_query);
            }
            Action::HistorySearch => s.older(&self.history),
            Action::DeleteLeft => s.pop(&self.history),
            Action::Dismiss => self.end_search(false),
            Action::Accept => self.end_search(true),
            Action::Interrupt => {
                self.end_search(false);
                return Outcome::Interrupt;
            }
            Action::Ignore => return Outcome::Nothing,
            Action::Undo | Action::Redo => {
                self.end_search(false);
                return self.act(action, rows, Last::Other);
            }
            other => {
                self.end_search(true);
                return match self.act(other, rows, Last::Other) {
                    Outcome::Nothing | Outcome::Moved => Outcome::Changed,
                    out => out,
                };
            }
        }
        Outcome::Changed
    }

    /// Leave search; with `load`, the hit replaces the buffer (undoable)
    /// and recall continues from it.
    fn end_search(&mut self, load: bool) {
        let Some(s) = self.search.take() else { return };
        if !s.query().is_empty() {
            self.last_query.clear();
            self.last_query.push_str(s.query());
        }
        if load
            && let Some((i, _)) = s.hit()
            && let Some(e) = self.history.recall(i, self.buf.text()).map(str::to_owned)
        {
            self.edit(Kind::Other, |b| b.set(&e));
        }
    }

    fn act(&mut self, action: Action, rows: &mut dyn Rows, last: Last) -> Outcome {
        if action.uses_menu() && self.menu.is_open() {
            return self.menu_action(&action);
        }
        match action {
            Action::Insert(c) => {
                let kind = if seg::is_word(c) {
                    Kind::InsertWord
                } else {
                    Kind::Other
                };
                self.edit_outcome(kind, |b| b.insert(c))
            }
            Action::InsertText(s) => self.edit_outcome(Kind::Other, |b| b.insert_str(&s)),
            Action::Newline => self.edit_outcome(Kind::Other, |b| b.insert('\n')),
            Action::Accept if shell_continuation(self.buf.text()) => {
                self.edit_outcome(Kind::Other, Buffer::take_shell_continuation)
            }
            Action::Accept => {
                self.history.push(self.buf.text());
                Outcome::Submit(self.buf.text().to_owned())
            }
            Action::Interrupt => Outcome::Interrupt,
            Action::Eof if self.buf.text().is_empty() => Outcome::Eof,
            Action::Eof | Action::DeleteRight => {
                self.edit_outcome(Kind::Other, Buffer::delete_right)
            }
            Action::Suspend => Outcome::Suspend,
            Action::ClearScreen => Outcome::ClearScreen,
            Action::MoveLeft => self.motion(Buffer::move_left),
            Action::MoveRight => self.motion(Buffer::move_right),
            Action::MoveWordLeft => self.motion(Buffer::move_word_left),
            Action::MoveWordRight => self.motion(Buffer::move_word_right),
            Action::MoveLineStart => self.motion(Buffer::move_line_start),
            Action::MoveLineEnd => self.motion(Buffer::move_line_end),
            Action::MoveBufStart => self.motion(Buffer::move_buf_start),
            Action::MoveBufEnd => self.motion(Buffer::move_buf_end),
            Action::MoveUp | Action::MoveDown => {
                let up = action == Action::MoveUp;
                match rows.move_rows(self.buf.text(), self.buf.tokens(), self.buf.cursor(), 1, up) {
                    Some(p) => self.motion(|b| b.set_cursor(p)),
                    None => self.history_step(up),
                }
            }
            Action::PageUp | Action::PageDown => {
                let n = rows.page_rows().max(1);
                match rows.move_rows(
                    self.buf.text(),
                    self.buf.tokens(),
                    self.buf.cursor(),
                    n,
                    action == Action::PageUp,
                ) {
                    Some(p) => self.motion(|b| b.set_cursor(p)),
                    None => Outcome::Nothing,
                }
            }
            Action::HistoryPrev => self.history_step(true),
            Action::HistoryNext => self.history_step(false),
            Action::DeleteLeft => self.edit_outcome(Kind::Other, Buffer::delete_left),
            Action::KillWordLeft => self.kill(Side::Before, Buffer::delete_word_left, last),
            Action::KillWordRight => self.kill(Side::After, Buffer::delete_word_right, last),
            Action::KillToLineStart => self.kill(Side::Before, Buffer::delete_to_line_start, last),
            Action::KillToLineEnd => self.kill(Side::After, Buffer::delete_to_line_end, last),
            Action::Yank => self.yank(),
            Action::YankPop => self.yank_pop(last),
            Action::Undo => {
                if self.undo.undo(&mut self.buf) {
                    Outcome::Changed
                } else {
                    Outcome::Bell
                }
            }
            Action::Redo => {
                if self.undo.redo(&mut self.buf) {
                    Outcome::Changed
                } else {
                    Outcome::Bell
                }
            }
            Action::Transpose => {
                let before = self.buf.cursor();
                match self.edit(Kind::Other, Buffer::transpose) {
                    (false, _) => Outcome::Bell,
                    (true, true) => Outcome::Changed,
                    (true, false) if self.buf.cursor() != before => Outcome::Moved,
                    (true, false) => Outcome::Nothing,
                }
            }
            Action::HistorySearch => {
                self.menu.close();
                self.search = Some(Search::default());
                Outcome::Changed
            }
            Action::Complete => Outcome::Bell,
            Action::Dismiss => {
                // Suggestions still on their way are not wanted either.
                self.dismissed = Some(self.buf.rev());
                Outcome::Nothing
            }
            Action::CompletePrev | Action::Ignore => Outcome::Nothing,
        }
    }

    /// Keys acting on the showing list: ↑/↓/Shift+Tab move the selection,
    /// Tab descends into a folder (or attaches a file), Enter attaches the
    /// selection as a token, Esc hides. Enter never submits here.
    fn menu_action(&mut self, action: &Action) -> Outcome {
        match action {
            Action::MoveUp | Action::HistoryPrev | Action::CompletePrev => self.menu.step(true),
            Action::MoveDown | Action::HistoryNext => self.menu.step(false),
            Action::Dismiss => {
                self.menu.close();
                self.dismissed = Some(self.buf.rev());
            }
            Action::Complete | Action::Accept => {
                let start = self.menu.start();
                let pick = self.menu.take_selected();
                let folder = pick.is_folder();
                let descend = *action == Action::Complete && folder;
                let insert = if folder && !descend {
                    format!("{} ", pick.insert.trim_end())
                } else {
                    pick.insert.clone()
                };
                let token = if descend { None } else { pick.token.clone() };
                let cursor = self.buf.cursor();
                self.edit(Kind::Other, |b| b.replace(start..cursor, &insert, token));
                return Outcome::Completed(pick);
            }
            _ => return Outcome::Nothing,
        }
        Outcome::Changed
    }

    /// Run a buffer edit, recording it for undo when it changed anything.
    /// Returns the op's result and whether the text or tokens changed.
    fn edit<R>(&mut self, kind: Kind, f: impl FnOnce(&mut Buffer) -> R) -> (R, bool) {
        let (rev, cursor) = (self.buf.rev(), self.buf.cursor());
        let tokens = self.buf.tokens().to_vec();
        let r = f(&mut self.buf);
        let splices = self.buf.take_journal();
        let changed = self.buf.rev() != rev;
        if changed {
            self.undo.record(
                kind,
                splices,
                tokens,
                self.buf.tokens(),
                cursor,
                self.buf.cursor(),
            );
        }
        (r, changed)
    }

    fn edit_outcome<R>(&mut self, kind: Kind, f: impl FnOnce(&mut Buffer) -> R) -> Outcome {
        let before = self.buf.cursor();
        match self.edit(kind, f) {
            (_, true) => Outcome::Changed,
            _ if self.buf.cursor() != before => Outcome::Moved,
            _ => Outcome::Nothing,
        }
    }

    fn motion(&mut self, f: impl FnOnce(&mut Buffer) -> bool) -> Outcome {
        if f(&mut self.buf) {
            Outcome::Moved
        } else {
            Outcome::Nothing
        }
    }

    fn history_step(&mut self, up: bool) -> Outcome {
        match self.history.step(up, self.buf.text()).map(str::to_owned) {
            Some(entry) => self.edit_outcome(Kind::Other, |b| b.set(&entry)),
            None => Outcome::Nothing,
        }
    }

    fn kill(&mut self, side: Side, f: fn(&mut Buffer) -> Option<String>, last: Last) -> Outcome {
        match self.edit(Kind::Other, f).0 {
            Some(text) => {
                self.kills.kill(&text, side, last == Last::Kill);
                self.last = Last::Kill;
                Outcome::Changed
            }
            None => Outcome::Nothing,
        }
    }

    fn yank(&mut self) -> Outcome {
        let Some(text) = self.kills.get(0).map(str::to_owned) else {
            return Outcome::Bell;
        };
        let start = self.buf.cursor();
        self.edit(Kind::Other, |b| b.insert_str(&text));
        self.last = Last::Yank {
            start,
            end: start + text.len(),
            idx: 0,
            rev: self.buf.rev(),
        };
        Outcome::Changed
    }

    fn yank_pop(&mut self, last: Last) -> Outcome {
        let Last::Yank {
            start,
            end,
            idx,
            rev,
        } = last
        else {
            return Outcome::Bell;
        };
        if rev != self.buf.rev() || self.kills.len() < 2 {
            self.last = last;
            return Outcome::Bell;
        }
        let idx = (idx + 1) % self.kills.len();
        let Some(text) = self.kills.get(idx).map(str::to_owned) else {
            return Outcome::Bell;
        };
        if !self
            .edit(Kind::Other, |b| b.replace(start..end, &text, None))
            .0
        {
            return Outcome::Bell;
        }
        self.last = Last::Yank {
            start,
            end: start + text.len(),
            idx,
            rev: self.buf.rev(),
        };
        Outcome::Changed
    }

    /// Assert every invariant of every part (§8: 9–12, 17's structure, 18,
    /// undo / kill ring bounds, menu consistent with the buffer, search hit valid).
    ///
    /// # Panics
    /// When an invariant is broken (a bug).
    pub fn check(&self) {
        self.buf.check();
        assert!(self.buf.journal_is_empty(), "undo journal not drained");
        self.history.check();
        self.undo.check();
        self.kills.check();
        self.menu.check();
        if self.menu.is_open() {
            let (start, cursor) = (self.menu.start(), self.buf.cursor());
            assert_eq!(
                self.menu.key(),
                Some(self.key()),
                "menu shown for another text or cursor"
            );
            assert!(
                start <= cursor && self.buf.is_edit_point(start),
                "menu start {start} not an edit point before {cursor}"
            );
            assert!(
                self.search.is_none() && !self.is_dismissed(),
                "menu open while searching or dismissed"
            );
        }
        if let Some(s) = &self.search {
            s.check(&self.history);
        }
    }
}
