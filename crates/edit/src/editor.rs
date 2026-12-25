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

use crate::buffer::{Buffer, Motion, Token, Unchanged, line_end, line_start};
use crate::history::{History, Search};
use crate::keymap::Action;
use crate::kill::KillRing;
use crate::menu::{MAX_ROWS, Menu, Suggestion};
use crate::seg;
use crate::undo::Undo;
use alloc::borrow::ToOwned as _;
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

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

impl SuggestKey {
    /// What suggestions for `buf` are for right now.
    fn of(buf: &Buffer) -> Self {
        Self {
            rev: buf.rev(),
            cursor: buf.cursor(),
        }
    }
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
    },
}

/// The line editor model.
#[derive(Clone, Debug)]
pub struct Editor {
    buf: Buffer,
    history: History,
    undo: Undo,
    kills: KillRing,
    menu: Option<Menu>,
    /// Rows there are for it.
    menu_rows: usize,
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
        let mut ed = Self {
            buf: Buffer::new(),
            history,
            undo: Undo::default(),
            kills: KillRing::default(),
            menu: None,
            menu_rows: MAX_ROWS,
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
        self.menu.as_ref()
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
        self.menu_rows = rows.clamp(1, MAX_ROWS);
        if let Some(menu) = &mut self.menu {
            menu.follow(self.menu_rows);
        }
    }

    /// Select suggestion `nth` of those showing.
    pub fn select(&mut self, nth: usize) {
        if let Some(menu) = &mut self.menu {
            menu.select(nth, self.menu_rows);
        }
    }

    /// Start a new line: empty buffer, recall from the newest entry, fresh
    /// undo, menu and search state. The kill ring is kept.
    pub fn new_line(&mut self) {
        self.buf.clear();
        self.history.rewind();
        self.undo = Undo::default();
        self.menu = None;
        self.dismissed = None;
        self.asked = None;
        self.search = None;
        self.last = Last::Other;
    }

    // ── suggestions ────────────────────────────────────────────────────────

    /// Whether the app should compute suggestions now, and for which key.
    /// `None` when nothing changed since the last call, while the list is
    /// dismissed (until the text changes), during search, or right after a
    /// token (a finished mention is not a query).
    pub fn wants_suggestions(&mut self) -> Option<SuggestKey> {
        let key = SuggestKey::of(&self.buf);
        if self.asked == Some(key) {
            return None;
        }
        self.asked = Some(key);
        if self.search.is_some() || self.is_dismissed() || self.buf.token_ends_at(key.cursor) {
            self.menu = None;
            return None;
        }
        Some(key)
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
        if key != SuggestKey::of(&self.buf) {
            return false;
        }
        let ok = self.search.is_none()
            && !self.is_dismissed()
            && start <= key.cursor
            && self.buf.is_edit_point(start)
            && !self.buf.token_ends_at(key.cursor);
        self.menu = if ok {
            Menu::new(key, start, items)
        } else {
            None
        };
        self.menu.is_some()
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
        let word = matches!(action, Action::Insert(c) if seg::is_word(c));
        if !word {
            self.undo.seal();
        }
        let cursor = self.buf.cursor();
        let searched = self.search.is_some() && action != Action::Ignore;
        let had_menu = self.menu.is_some();
        let last = core::mem::take(&mut self.last);
        let out = match self.search_key(action) {
            Some(action) => self.act(action, rows, last),
            None => Outcome::Nothing,
        };
        let changed = self.settle(word);
        self.menu.take_if(|m| m.key != SuggestKey::of(&self.buf));
        match out {
            Outcome::Nothing if changed || searched || had_menu && self.menu.is_none() => {
                Outcome::Changed
            }
            Outcome::Nothing if self.buf.cursor() != cursor => Outcome::Moved,
            out => out,
        }
    }

    /// What changed since the last call can be undone. Whether anything did.
    fn settle(&mut self, word: bool) -> bool {
        let change = self.buf.take_change();
        change
            .map(|change| self.undo.record(word, change, &self.buf))
            .is_some()
    }

    /// While searching, most keys are for the search. What is left to do.
    fn search_key(&mut self, action: Action) -> Option<Action> {
        let Some(s) = &mut self.search else {
            return Some(action);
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
            Action::Ignore => {}
            Action::Interrupt | Action::Undo | Action::Redo => {
                self.end_search(false);
                return Some(action);
            }
            _ => {
                self.end_search(true);
                return Some(action);
            }
        }
        None
    }

    /// Leave search; with `load`, the hit replaces the buffer (undoable)
    /// and recall continues from it.
    fn end_search(&mut self, load: bool) {
        let Some(s) = self.search.take() else { return };
        if load
            && let Some((i, _)) = s.hit()
            && let Some(e) = self.history.recall(i, self.buf.text())
        {
            self.buf.set(e);
            self.settle(false);
        }
        if !s.query().is_empty() {
            self.last_query = s.into_query();
        }
    }

    /// `Nothing` if the text and the cursor tell what came of it.
    fn act(&mut self, action: Action, rows: &mut dyn Rows, last: Last) -> Outcome {
        if action.uses_menu() && self.menu.is_some() {
            return self.menu_action(&action);
        }
        match action {
            Action::Insert(c) => self.buf.insert(c),
            Action::InsertText(s) => self.buf.insert_str(&s),
            Action::Newline => self.buf.insert('\n'),
            Action::Accept => {
                if !self.buf.take_shell_continuation() {
                    self.history.push(self.buf.text());
                    return Outcome::Submit(self.buf.text().to_owned());
                }
            }
            Action::Interrupt => return Outcome::Interrupt,
            Action::Eof if self.buf.text().is_empty() => return Outcome::Eof,
            Action::Eof | Action::DeleteRight => _ = self.buf.delete(Motion::Right),
            Action::Suspend => return Outcome::Suspend,
            Action::ClearScreen => return Outcome::ClearScreen,
            Action::Move(motion) => self.buf.go(motion),
            Action::MoveUp => self.vertical(rows, false, true),
            Action::MoveDown => self.vertical(rows, false, false),
            Action::PageUp => self.vertical(rows, true, true),
            Action::PageDown => self.vertical(rows, true, false),
            Action::HistoryPrev => self.history_step(true),
            Action::HistoryNext => self.history_step(false),
            Action::DeleteLeft => self.buf.delete_left(),
            Action::Kill(motion) => {
                let cursor = self.buf.cursor();
                if let Some(text) = self.buf.delete(motion) {
                    let before = self.buf.cursor() < cursor;
                    self.kills.kill(text, before, last == Last::Kill);
                    self.last = Last::Kill;
                }
            }
            Action::Yank => {
                let at = self.buf.cursor();
                return self.yank(at..at, 0);
            }
            Action::YankPop => {
                let Last::Yank { start, end, idx } = last else {
                    return Outcome::Bell;
                };
                if self.kills.len() < 2 {
                    self.last = last;
                    return Outcome::Bell;
                }
                return self.yank(start..end, idx + 1);
            }
            Action::Undo if self.undo.undo(&mut self.buf) => return Outcome::Changed,
            Action::Redo if self.undo.redo(&mut self.buf) => return Outcome::Changed,
            Action::Transpose if self.buf.transpose() => {}
            Action::Undo | Action::Redo | Action::Transpose | Action::Complete => {
                return Outcome::Bell;
            }
            Action::HistorySearch => {
                self.menu = None;
                self.search = Some(Search::default());
                return Outcome::Changed;
            }
            // Suggestions still on their way are not wanted either.
            Action::Dismiss => self.dismissed = Some(self.buf.rev()),
            Action::CompletePrev | Action::Ignore => {}
        }
        Outcome::Nothing
    }

    /// Keys acting on the showing list: ↑/↓/Shift+Tab move the selection,
    /// Tab descends into a folder (or attaches a file), Enter attaches the
    /// selection as a token, Esc hides. Enter never submits here.
    fn menu_action(&mut self, action: &Action) -> Outcome {
        let Some(mut menu) = self.menu.take() else {
            return Outcome::Nothing;
        };
        match action {
            Action::Dismiss => self.dismissed = Some(self.buf.rev()),
            Action::Complete | Action::Accept => {
                let start = menu.start();
                let mut pick = menu.into_selected();
                let mut token = pick.token.take();
                let mut insert = pick.insert.clone();
                if pick.is_folder() {
                    if *action == Action::Complete {
                        token = None;
                    } else {
                        insert.truncate(insert.trim_end().len());
                        insert.push(' ');
                    }
                }
                self.buf.replace(start..self.buf.cursor(), &insert, token);
                return Outcome::Completed(pick);
            }
            _ => {
                let up = !matches!(action, Action::MoveDown | Action::HistoryNext);
                menu.step(up, self.menu_rows);
                self.menu = Some(menu);
            }
        }
        Outcome::Changed
    }

    /// A screen row, or a `page` of them, up or down. No row further is
    /// history, but not for a page.
    fn vertical(&mut self, rows: &mut dyn Rows, page: bool, up: bool) {
        let n = if page { rows.page_rows().max(1) } else { 1 };
        let (text, tokens, cursor) = (self.buf.text(), self.buf.tokens(), self.buf.cursor());
        match rows.move_rows(text, tokens, cursor, n, up) {
            Some(to) => self.buf.set_cursor(to),
            None if !page => self.history_step(up),
            None => {}
        }
    }

    fn history_step(&mut self, up: bool) {
        if let Some(entry) = self.history.step(up, self.buf.text()) {
            self.buf.set(entry);
        }
    }

    /// Put kill `idx` (the newest is 0) in place of `range`.
    fn yank(&mut self, range: Range<usize>, idx: usize) -> Outcome {
        let start = range.start;
        let Some(text) = self.kills.get(idx) else {
            return Outcome::Bell;
        };
        if !self.buf.replace(range, text, None) {
            return Outcome::Bell;
        }
        let end = start + text.len();
        self.last = Last::Yank { start, end, idx };
        Outcome::Changed
    }

    /// Assert every invariant of every part (§8: 9–12, 17's structure, 18,
    /// undo / kill ring bounds, menu consistent with the buffer, search hit valid).
    ///
    /// # Panics
    /// When an invariant is broken (a bug).
    pub fn check(&self) {
        self.buf.check();
        self.history.check();
        self.undo.check();
        self.kills.check();
        if let Some(menu) = &self.menu {
            menu.check(self.menu_rows);
            let (start, cursor) = (menu.start(), self.buf.cursor());
            assert_eq!(
                menu.key,
                SuggestKey::of(&self.buf),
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
