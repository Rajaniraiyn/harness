//! The editor: a draft, history and the mention menu behind one event-in, outcome-out
//! step function, rendered into a [`Frame`].
//!
//! Every draft change bumps the [`Revision`]. After each event the editor looks at the
//! mention under the cursor: when it differs from the open one it reports a [`Query`] (or
//! [`Outcome::QueryClosed`]) and drops the menu, which the host re-fills with
//! [`Editor::set_menu`] for that revision.

use std::cell::Cell;
use std::num::NonZeroU16;
use std::ops::Range;

use super::bind::{Action, Motion, action};
use super::buffer::{Atom, Buffer, TRIGGER};
use super::history::History;
use super::layout::{Stop, layout};
use super::menu::Menu;
use super::{Attachment, Dir, Event, Frame, MenuItem, Outcome, Query, Revision, Stale, Submission};

/// Rows a page key moves.
const PAGE_ROWS: usize = 8;

/// The width assumed until the first render or resize says otherwise.
const DEFAULT_COLS: NonZeroU16 = NonZeroU16::MIN.saturating_add(79);

/// The mention the host was asked about.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Open {
    query: Query,
    /// Byte offset of the trigger in the draft.
    start: usize,
    /// Whether the query began with a quote, so it may hold spaces.
    quoted: bool,
}

/// An end of a display row.
#[derive(Clone, Copy)]
enum Edge {
    Start,
    End,
}

/// What an action did.
enum Step {
    /// Nothing changed.
    Idle,
    /// The cursor or the menu selection moved.
    Moved,
    /// The draft changed.
    Edited,
    /// The host must act.
    Done(Outcome),
}

/// A line editor. Pure data: feed it [`Event`]s, render it into a [`Frame`].
#[derive(Clone, Debug)]
pub(crate) struct Editor {
    prompt: String,
    placeholder: String,
    buf: Buffer,
    history: History,
    rev: Revision,
    /// The revision at the last [`Editor::sync_query`].
    synced: Revision,
    menu: Menu,
    open: Option<Open>,
    /// Esc closed the mention of this revision; the next draft change may open one again.
    dismissed: Option<Revision>,
    /// `(cursor, column)` a vertical motion left: while the cursor is still there, the next one
    /// aims for the same column, so crossing a short row loses nothing.
    goal: Option<(usize, usize)>,
    /// The width of the last render or resize: vertical motion follows the rows drawn.
    cols: Cell<NonZeroU16>,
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
            buf: Buffer::default(),
            history: History::default(),
            rev: Revision::zero(),
            synced: Revision::zero(),
            menu: Menu::default(),
            open: None,
            dismissed: None,
            goal: None,
            cols: Cell::new(DEFAULT_COLS),
        }
    }

    /// Sets the prompt drawn before the draft (styled `Style::PROMPT`).
    pub(crate) fn set_prompt(&mut self, prompt: &str) {
        prompt.clone_into(&mut self.prompt);
    }

    /// Sets the text drawn while the draft is empty (styled `Style::PLACEHOLDER`).
    pub(crate) fn set_placeholder(&mut self, text: &str) {
        text.clone_into(&mut self.placeholder);
    }

    /// Applies one event and says what the host must do about it.
    ///
    /// Every change to the draft bumps the [`Revision`] and returns [`Outcome::Redraw`] (or
    /// a more specific outcome); an event the editor does not handle returns
    /// [`Outcome::None`].
    pub(crate) fn event(&mut self, event: Event) -> Outcome {
        let step = match event {
            Event::Key(key) => self.act(action(key)),
            Event::Paste(text) => self.insert(&text),
            Event::Resize { cols, .. } => {
                if let Some(cols) = NonZeroU16::new(cols) {
                    self.cols.set(cols);
                }
                return Outcome::Redraw;
            }
            Event::Focus(_) => return Outcome::Redraw,
        };
        match step {
            Step::Idle => Outcome::None,
            Step::Done(outcome) => outcome,
            Step::Moved | Step::Edited => {
                if matches!(step, Step::Edited) {
                    self.rev.bump();
                }
                self.sync_query().unwrap_or(Outcome::Redraw)
            }
        }
    }

    /// Applies `events` lazily, yielding one [`Outcome`] per event as it is consumed.
    #[cfg(test)]
    pub(crate) fn events<'a, I>(&'a mut self, events: I) -> impl Iterator<Item = Outcome> + 'a
    where
        I: IntoIterator<Item = Event>,
        I::IntoIter: 'a,
    {
        events.into_iter().map(move |event| self.event(event))
    }

    /// Shows `items` as the menu for the query opened at `rev`.
    ///
    /// Ignored (returns `false`) when `rev` is stale or no query is open.
    pub(crate) fn set_menu(
        &mut self,
        rev: Revision,
        items: impl IntoIterator<Item = MenuItem>,
    ) -> bool {
        let current = rev == self.rev && self.open.is_some();
        if current {
            self.menu.set(items);
        }
        current
    }

    /// Replaces the open query's range with an indivisible atom, and a space after it.
    ///
    /// # Errors
    ///
    /// [`Stale`] when `rev` is not the current revision or no query is open.
    pub(crate) fn attach(&mut self, rev: Revision, attachment: Attachment) -> Result<(), Stale> {
        if rev != self.rev {
            return Err(Stale);
        }
        let open = self.open.take().ok_or(Stale)?;
        let trigger = open.query.trigger;
        let range = open.start..self.buf.cursor();
        self.buf.attach(
            range,
            Atom {
                attachment,
                trigger,
            },
        );
        self.rev.bump();
        self.menu.close();
        Ok(())
    }

    /// Renders the prompt, draft and menu into `frame`, soft-wrapping at `cols` display columns.
    ///
    /// `frame` is cleared first. The cursor is `(row, column)`; when it sits at the end of
    /// a full row it is placed at the start of the next one (the pending-wrap rule). The menu
    /// rows follow the draft's.
    pub(crate) fn render(&self, cols: NonZeroU16, frame: &mut Frame) {
        self.cols.set(cols);
        let width = usize::from(cols.get());
        let stops = layout(&self.buf, &self.prompt, &self.placeholder, width, frame);
        if let Some(stop) = stops.iter().find(|s| s.at == self.buf.cursor()) {
            frame.set_cursor(stop.row, u16::try_from(stop.col).unwrap_or(u16::MAX));
        }
        frame.end_draft();
        self.menu.render(width, frame);
    }

    /// Iterates the history, oldest first.
    #[cfg(test)]
    pub(crate) fn history(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.history.iter()
    }

    /// Appends `entry` to the history, skipping empty entries and repeats of the last one.
    #[cfg(test)]
    pub(crate) fn push_history(&mut self, entry: &str) {
        self.history.push(entry);
    }

    fn act(&mut self, action: Action) -> Step {
        if !matches!(
            action,
            Action::MoveUp
                | Action::MoveDown
                | Action::PageUp
                | Action::PageDown
                | Action::Extend(Motion::Up | Motion::Down)
        ) {
            self.goal = None;
        }
        if let Some(step) = self.menu_act(action) {
            return step;
        }
        if let Action::Extend(motion) = action {
            return self.extend(motion);
        }
        let selection = self.buf.selection();
        let step = self.run(action, selection.clone());
        // A motion that collapses a selection changed what is drawn, even where the cursor stayed.
        match (step, action.moves()) {
            (Step::Idle, true) if selection.is_some() => Step::Moved,
            (step, _) => step,
        }
    }

    /// Runs a motion or an edit. A plain motion collapses `selection` first: Left to its start,
    /// Right to its end, any other from the cursor.
    fn run(&mut self, action: Action, selection: Option<Range<usize>>) -> Step {
        if action.moves() {
            self.buf.collapse();
        }
        match (action, selection) {
            (Action::MoveLeft, Some(sel)) => return self.go(sel.start),
            (Action::MoveRight, Some(sel)) => return self.go(sel.end),
            _ => {}
        }
        match action {
            Action::Insert(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            Action::Newline => self.insert("\n"),
            Action::Accept if self.buf.continue_line() => Step::Edited,
            Action::Accept => self.submit(),
            Action::Interrupt if self.buf.is_empty() => Step::Done(Outcome::Interrupt),
            Action::Interrupt => {
                self.buf = Buffer::default();
                self.history.reset();
                Step::Edited
            }
            Action::Eof if self.buf.is_empty() => Step::Done(Outcome::Eof),
            Action::Eof | Action::DeleteRight => self.edit(Buffer::delete_right),
            Action::MoveLeft => self.motion(Buffer::move_left),
            Action::MoveRight => self.motion(Buffer::move_right),
            Action::MoveWordLeft => self.motion(Buffer::move_word_left),
            Action::MoveWordRight => self.motion(Buffer::move_word_right),
            Action::MoveLineStart => self.motion(Buffer::move_line_start),
            Action::MoveLineEnd => self.motion(Buffer::move_line_end),
            Action::MoveStart => self.motion(Buffer::move_start),
            Action::MoveEnd => self.motion(Buffer::move_end),
            Action::MoveRowStart => self.row_edge(Edge::Start),
            Action::MoveRowEnd => self.row_edge(Edge::End),
            // Display rows (soft wrap included); past the first / last one, history.
            Action::MoveUp => self
                .vertical(Dir::Up, 1)
                .unwrap_or_else(|| self.recall(Dir::Up)),
            Action::MoveDown => self
                .vertical(Dir::Down, 1)
                .unwrap_or_else(|| self.recall(Dir::Down)),
            Action::PageUp => self.vertical(Dir::Up, PAGE_ROWS).unwrap_or(Step::Idle),
            Action::PageDown => self.vertical(Dir::Down, PAGE_ROWS).unwrap_or(Step::Idle),
            Action::HistoryPrev => self.recall(Dir::Up),
            Action::HistoryNext => self.recall(Dir::Down),
            Action::DeleteLeft => self.edit(Buffer::delete_left),
            Action::DeleteWordLeft => self.edit(Buffer::delete_word_left),
            Action::DeleteWordRight => self.edit(Buffer::delete_word_right),
            Action::DeleteToLineStart => self.edit(Buffer::delete_to_line_start),
            Action::DeleteToLineEnd => self.edit(Buffer::delete_to_line_end),
            Action::Dismiss => self.dismiss(),
            // With no menu showing there is nothing to complete.
            Action::Complete | Action::CompletePrev | Action::Extend(_) | Action::Ignore => {
                Step::Idle
            }
        }
    }

    /// Shift+motion: the cursor moves, the selection's other end stays. Past the first / last
    /// row the selection runs to the draft's start / end.
    fn extend(&mut self, motion: Motion) -> Step {
        let before = self.buf.selection();
        let anchor = self.buf.fixed_end();
        match motion {
            Motion::Left => self.motion(Buffer::move_left),
            Motion::Right => self.motion(Buffer::move_right),
            Motion::WordLeft => self.motion(Buffer::move_word_left),
            Motion::WordRight => self.motion(Buffer::move_word_right),
            Motion::Up => self
                .vertical(Dir::Up, 1)
                .unwrap_or_else(|| self.motion(Buffer::move_start)),
            Motion::Down => self
                .vertical(Dir::Down, 1)
                .unwrap_or_else(|| self.motion(Buffer::move_end)),
            Motion::RowStart => self.row_edge(Edge::Start),
            Motion::RowEnd => self.row_edge(Edge::End),
        };
        self.buf.select_from(anchor);
        if self.buf.selection() == before {
            Step::Idle
        } else {
            Step::Moved
        }
    }

    /// The keys that act on a showing menu: Up / Down / Shift+Tab select, Tab opens a folder
    /// or accepts, Enter accepts. `None` passes the action on.
    fn menu_act(&mut self, action: Action) -> Option<Step> {
        if !self.menu.is_open() {
            return None;
        }
        Some(match action {
            Action::MoveUp | Action::HistoryPrev | Action::CompletePrev => {
                self.menu.step(Dir::Up);
                Step::Moved
            }
            Action::MoveDown | Action::HistoryNext => {
                self.menu.step(Dir::Down);
                Step::Moved
            }
            Action::Complete | Action::Accept => {
                let item = self.menu.selected()?;
                if item.descends && action == Action::Complete {
                    let item = item.clone();
                    self.descend(&item)
                } else {
                    Step::Done(Outcome::Accepted {
                        item: item.id,
                        rev: self.rev,
                    })
                }
            }
            _ => return None,
        })
    }

    /// Tab on a folder: the query continues inside it, from the same trigger.
    fn descend(&mut self, folder: &MenuItem) -> Step {
        let Some(open) = &self.open else {
            return Step::Idle;
        };
        let parent = &*folder.detail;
        let sep = if parent.is_empty() || parent.ends_with('/') {
            ""
        } else {
            "/"
        };
        let path = format!("{parent}{sep}{}", folder.label);
        let quote = if open.quoted || path.contains(char::is_whitespace) {
            "\""
        } else {
            ""
        };
        let text = format!("{}{quote}{path}", open.query.trigger);
        self.buf.splice(open.start..self.buf.cursor(), &text);
        Step::Edited
    }

    /// Esc: collapses the selection, else closes the open mention until the draft changes.
    fn dismiss(&mut self) -> Step {
        if self.buf.selection().is_some() {
            self.buf.collapse();
            return Step::Moved;
        }
        if self.open.take().is_none() {
            return Step::Idle;
        }
        self.dismissed = Some(self.rev);
        self.menu.close();
        Step::Done(Outcome::QueryClosed)
    }

    fn submit(&mut self) -> Step {
        let (text, attachments) = self.buf.take();
        self.history.push(&text);
        self.rev.bump();
        self.open = None;
        self.menu.close();
        Step::Done(Outcome::Submit(Submission {
            text: text.into(),
            attachments: attachments.into(),
        }))
    }

    fn insert(&mut self, text: &str) -> Step {
        if self.buf.insert(text) {
            Step::Edited
        } else {
            Step::Idle
        }
    }

    fn edit(&mut self, edit: fn(&mut Buffer) -> bool) -> Step {
        if edit(&mut self.buf) {
            Step::Edited
        } else {
            Step::Idle
        }
    }

    fn motion(&mut self, motion: fn(&mut Buffer)) -> Step {
        let at = self.buf.cursor();
        motion(&mut self.buf);
        if self.buf.cursor() == at {
            Step::Idle
        } else {
            Step::Moved
        }
    }

    fn go(&mut self, pos: usize) -> Step {
        if pos == self.buf.cursor() {
            return Step::Idle;
        }
        self.buf.set_cursor(pos);
        Step::Moved
    }

    /// The previous / next submitted draft; the one being edited comes back past the newest.
    fn recall(&mut self, dir: Dir) -> Step {
        match self.history.step(dir, &self.buf) {
            Some(draft) => {
                self.buf = draft;
                Step::Edited
            }
            None => Step::Idle,
        }
    }

    /// Every place the cursor can show at the width of the last render.
    fn stops(&self) -> Vec<Stop> {
        let mut scratch = Frame::default();
        let cols = usize::from(self.cols.get().get());
        layout(&self.buf, &self.prompt, "", cols, &mut scratch)
    }

    /// Moves up to `n` display rows in `dir`, to the goal column; `None` when already on the
    /// first / last row. Rows an atom spans have no stop and are stepped over.
    fn vertical(&mut self, dir: Dir, n: usize) -> Option<Step> {
        let stops = self.stops();
        let here = *stops.iter().find(|s| s.at == self.buf.cursor())?;
        let goal = match self.goal {
            Some((at, col)) if at == here.at => col,
            _ => here.col,
        };
        let mut row = here.row;
        let mut target = None;
        for _ in 0..n {
            // Stops are sorted by row: a row has one when the first at or past it is on it.
            let has_stop = |&r: &usize| {
                stops
                    .get(stops.partition_point(|s| s.row < r))
                    .is_some_and(|s| s.row == r)
            };
            let next = match dir {
                Dir::Up => (0..row).rev().find(has_stop),
                Dir::Down => (row + 1..=stops.last()?.row).find(has_stop),
            };
            let Some(next) = next else { break };
            (row, target) = (next, Some(next));
        }
        let target = target?;
        let on_row = &stops[stops.partition_point(|s| s.row < target)..];
        let on_row = &on_row[..on_row.partition_point(|s| s.row == target)];
        // The last stop not past the goal column, else the row's first.
        let stop = *on_row.iter().rfind(|s| s.col <= goal).or(on_row.first())?;
        self.goal = Some((stop.at, goal));
        Some(self.go(stop.at))
    }

    /// Home / End: the first / last stop of the cursor's display row.
    fn row_edge(&mut self, edge: Edge) -> Step {
        let stops = self.stops();
        let Some(here) = stops.iter().find(|s| s.at == self.buf.cursor()) else {
            return Step::Idle;
        };
        let mut row = stops.iter().filter(|s| s.row == here.row);
        let stop = match edge {
            Edge::Start => row.next(),
            Edge::End => row.next_back(),
        };
        match stop {
            Some(stop) => self.go(stop.at),
            None => Step::Idle,
        }
    }

    /// The mention under the cursor, as the host should see it.
    fn mention(&self) -> Option<Open> {
        if self.dismissed == Some(self.rev) {
            return None;
        }
        let mention = self.buf.mention()?;
        Some(Open {
            query: Query {
                rev: self.rev,
                trigger: TRIGGER,
                text: mention.text.into(),
            },
            start: mention.start,
            quoted: mention.quoted,
        })
    }

    /// Compares the mention under the cursor with the open one: when it differs, drops the
    /// menu and reports the new query (or that there is none). A moved cursor changes the
    /// question without touching the draft: the revision bumps then too (unless it moved
    /// since the last call), so answers to the old question are stale.
    fn sync_query(&mut self) -> Option<Outcome> {
        let mut now = self.mention();
        if now == self.open {
            self.synced = self.rev;
            return None;
        }
        if self.synced == self.rev {
            self.rev.bump();
            if let Some(open) = &mut now {
                open.query.rev = self.rev;
            }
        }
        self.synced = self.rev;
        self.menu.close();
        self.open = now;
        Some(match &self.open {
            Some(open) => Outcome::Query(open.query.clone()),
            None => Outcome::QueryClosed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::term::edit::{Key, KeyCode, Mods, Style};

    fn key(code: KeyCode) -> Event {
        Event::Key(code.into())
    }

    fn ctrl(c: char) -> Event {
        Event::Key(Key::new(KeyCode::Char(c), Mods::CTRL))
    }

    /// Types `s`, returning the outcome of its last character.
    fn type_str(ed: &mut Editor, s: &str) -> Outcome {
        let mut last = Outcome::None;
        for c in s.chars() {
            last = ed.event(key(KeyCode::Char(c)));
        }
        last
    }

    fn cols(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).expect("nonzero")
    }

    /// The frame as rows (`~` marks a soft wrap) plus the cursor.
    fn dump(ed: &Editor, width: u16) -> (Vec<String>, (usize, u16)) {
        let mut frame = Frame::default();
        ed.render(cols(width), &mut frame);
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

    fn runs(ed: &Editor, width: u16, row: usize) -> Vec<(String, Style)> {
        let mut frame = Frame::default();
        ed.render(cols(width), &mut frame);
        let row = frame.rows().nth(row).expect("a row");
        row.runs().map(|(t, s)| (t.to_owned(), s)).collect()
    }

    fn rows(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|&s| s.to_owned()).collect()
    }

    fn run(text: &str, style: Style) -> (String, Style) {
        (text.to_owned(), style)
    }

    fn query(outcome: Outcome) -> Query {
        let Outcome::Query(q) = outcome else {
            panic!("not a query: {outcome:?}")
        };
        q
    }

    fn item(id: u64, label: &str, detail: &str) -> MenuItem {
        MenuItem {
            id,
            label: label.into(),
            detail: detail.into(),
            marks: Box::default(),
            descends: false,
        }
    }

    /// A folder: Tab opens it.
    fn folder(id: u64, label: &str, detail: &str) -> MenuItem {
        MenuItem {
            descends: true,
            ..item(id, label, detail)
        }
    }

    fn file(id: u64, value: &str, display: &str) -> Attachment {
        Attachment {
            id,
            value: value.into(),
            display: display.into(),
        }
    }

    fn submitted(ed: &mut Editor) -> Submission {
        let Outcome::Submit(s) = ed.event(key(KeyCode::Enter)) else {
            panic!("not a submit")
        };
        s
    }

    // Ported from the old input tree and the Phase 0 editor.

    #[test]
    fn typing_and_editing() {
        let mut ed = Editor::new();
        type_str(&mut ed, "helo");
        ed.event(key(KeyCode::Left));
        type_str(&mut ed, "l");
        assert_eq!(ed.buf.text(), "hello");
        assert_eq!(ed.event(key(KeyCode::Backspace)), Outcome::Redraw);
        assert_eq!(ed.event(key(KeyCode::Delete)), Outcome::Redraw);
        assert_eq!(ed.buf.text(), "hel");
        ed.event(key(KeyCode::Home));
        assert_eq!(ed.event(key(KeyCode::Backspace)), Outcome::None);
        assert_eq!(ed.event(key(KeyCode::Left)), Outcome::None);
        ed.event(key(KeyCode::End));
        assert_eq!(ed.event(key(KeyCode::Delete)), Outcome::None);
        assert_eq!(ed.event(key(KeyCode::Up)), Outcome::None, "no history");
    }

    #[test]
    fn emacs_chords_and_words() {
        let mut ed = Editor::new();
        type_str(&mut ed, "git commit -m");
        ed.event(ctrl('a'));
        ed.event(Event::Key(Key::new(KeyCode::Char('f'), Mods::ALT)));
        assert_eq!(ed.buf.cursor(), 3, "alt+f: end of the word");
        ed.event(ctrl('k'));
        assert_eq!(ed.buf.text(), "git");
        ed.event(ctrl('e'));
        type_str(&mut ed, " x");
        ed.event(ctrl('w'));
        assert_eq!(ed.buf.text(), "git ");
        ed.event(ctrl('u'));
        assert_eq!(ed.buf.text(), "");
        type_str(&mut ed, "ab");
        ed.event(ctrl('b'));
        ed.event(ctrl('d'));
        assert_eq!(ed.buf.text(), "a", "ctrl+d on a draft deletes forward");
        ed.event(ctrl('h'));
        assert_eq!(ed.buf.text(), "");
        ed.event(Event::Key(Key::new(KeyCode::Enter, Mods::SHIFT)));
        assert_eq!(ed.buf.text(), "\n", "shift+enter is a line break");
    }

    #[test]
    fn graphemes_move_and_delete_as_units() {
        let mut ed = Editor::new();
        ed.event(Event::Paste("ae\u{301}".into()));
        assert_eq!(ed.event(key(KeyCode::Backspace)), Outcome::Redraw);
        assert_eq!(ed.buf.text(), "a");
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
        let s = submitted(&mut ed);
        assert_eq!(&*s.text, "hi");
        assert!(s.attachments.is_empty());
        assert_eq!(ed.buf.text(), "");
        assert_eq!(ed.history().collect::<Vec<_>>(), ["hi"]);
    }

    #[test]
    fn a_trailing_backslash_continues_the_line() {
        let mut ed = Editor::new();
        type_str(&mut ed, "echo \\");
        assert_eq!(ed.event(key(KeyCode::Enter)), Outcome::Redraw);
        assert_eq!(ed.buf.text(), "echo \n");
        type_str(&mut ed, "x");
        assert_eq!(&*submitted(&mut ed).text, "echo \nx");
    }

    #[test]
    fn interrupt_and_eof() {
        let mut ed = Editor::new();
        assert_eq!(ed.event(ctrl('c')), Outcome::Interrupt);
        assert_eq!(ed.event(ctrl('d')), Outcome::Eof);
        type_str(&mut ed, "x");
        assert_eq!(ed.event(ctrl('c')), Outcome::Redraw);
        assert_eq!(ed.buf.text(), "");
        assert_eq!(
            ed.event(Event::Key(Key::new(KeyCode::Char('x'), Mods::ALT))),
            Outcome::None
        );
    }

    #[test]
    fn paste_keeps_newlines_and_resize_redraws() {
        let mut ed = Editor::new();
        assert_eq!(ed.event(Event::Paste("a\r\nb\rc".into())), Outcome::Redraw);
        assert_eq!(ed.buf.text(), "a\nb\nc", "line ends are normalized");
        assert_eq!(ed.event(Event::Paste("".into())), Outcome::None);
        assert_eq!(
            ed.event(Event::Paste("\u{FFFC}".into())),
            Outcome::None,
            "no forged atoms"
        );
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
        assert_eq!(ed.buf.text(), "a");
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

    // History recall.

    #[test]
    fn up_and_down_recall_history_and_bring_the_draft_back() {
        let mut ed = Editor::new();
        ed.push_history("one");
        ed.push_history("two");
        type_str(&mut ed, "dr");
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.text(), "two");
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.text(), "one");
        assert_eq!(ed.event(key(KeyCode::Up)), Outcome::None, "the oldest");
        ed.event(key(KeyCode::Down));
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.text(), "dr", "the draft is back");
        assert_eq!(ed.event(key(KeyCode::Down)), Outcome::None);
        // A submitted draft is recalled next.
        type_str(&mut ed, "!");
        submitted(&mut ed);
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.text(), "dr!");
    }

    #[test]
    fn up_in_a_multiline_draft_moves_rows_before_it_recalls() {
        let mut ed = Editor::new();
        ed.push_history("one");
        ed.event(Event::Paste("a\nb".into()));
        ed.event(key(KeyCode::Up));
        assert_eq!((ed.buf.text(), ed.buf.cursor()), ("a\nb", 1), "row 0");
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.text(), "one", "then history");
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.text(), "a\nb", "the multiline draft returns whole");
    }

    // Frame golden tests.

    #[test]
    fn render_prompt_and_draft() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        type_str(&mut ed, "hi");
        assert_eq!(dump(&ed, 10), (rows(&["> hi"]), (0, 4)));
        assert_eq!(
            runs(&ed, 10, 0),
            [run("> ", Style::PROMPT), run("hi", Style::TEXT)]
        );
    }

    #[test]
    fn render_placeholder() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        ed.set_placeholder("ask");
        assert_eq!(
            runs(&ed, 10, 0),
            [run("> ", Style::PROMPT), run("ask", Style::PLACEHOLDER)]
        );
        assert_eq!(dump(&ed, 10).1, (0, 2), "the cursor stays before it");
        type_str(&mut ed, "x");
        assert_eq!(dump(&ed, 10), (rows(&["> x"]), (0, 3)), "gone once typing");
    }

    #[test]
    fn render_multiline_under_a_gutter() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        ed.event(Event::Paste("ab\ncd".into()));
        assert_eq!(dump(&ed, 10), (rows(&["> ab", ". cd"]), (1, 4)));
        assert_eq!(runs(&ed, 10, 1)[0], run(". ", Style::DIM));
        for _ in 0..3 {
            ed.event(key(KeyCode::Left));
        }
        assert_eq!(dump(&ed, 10).1, (0, 4), "the end of the first line");
        let mut ed = Editor::new();
        ed.event(Event::Paste("ab\ncd".into()));
        assert_eq!(
            dump(&ed, 10),
            (rows(&["ab", "cd"]), (1, 2)),
            "no prompt, no gutter"
        );
    }

    #[test]
    fn render_soft_wraps_at_narrow_width() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        type_str(&mut ed, "hello world");
        assert_eq!(dump(&ed, 10), (rows(&["> hello wo~", "rld"]), (1, 3)));
        assert_eq!(
            dump(&ed, 4),
            (rows(&["> he~", "llo ~", "worl~", "d"]), (3, 1))
        );
    }

    #[test]
    fn render_cursor_at_full_row_pends_onto_next_row() {
        let mut ed = Editor::new();
        type_str(&mut ed, "abcd");
        assert_eq!(dump(&ed, 4), (rows(&["abcd~", ""]), (1, 0)));
        ed.event(key(KeyCode::Left));
        assert_eq!(
            dump(&ed, 4),
            (rows(&["abcd~", ""]), (0, 3)),
            "rows stay put"
        );
    }

    #[test]
    fn render_wide_chars_never_split() {
        let mut ed = Editor::new();
        type_str(&mut ed, "a日本");
        assert_eq!(dump(&ed, 4), (rows(&["a日~", "本"]), (1, 2)));
        assert_eq!(dump(&ed, 5), (rows(&["a日本~", ""]), (1, 0)), "exact fit");
        assert_eq!(
            dump(&ed, 1),
            (rows(&["a~", "日~", "本~", ""]), (3, 0)),
            "one column"
        );
    }

    // Navigation by display row.

    #[test]
    fn up_and_down_follow_soft_wrap_and_keep_the_goal_column() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        ed.event(Event::Paste("abcdefghijklmnopqrst\nxy".into()));
        // `> abcdefgh` / `ijklmnopqr` / `st` / `. xy`
        dump(&ed, 10);
        ed.buf.set_cursor(5);
        let at = |ed: &mut Editor, code| {
            ed.event(key(code));
            ed.buf.cursor()
        };
        assert_eq!(
            at(&mut ed, KeyCode::Down),
            15,
            "column 7 of the next display row"
        );
        assert_eq!(
            at(&mut ed, KeyCode::Down),
            20,
            "the short row clamps to its end"
        );
        assert_eq!(
            at(&mut ed, KeyCode::Down),
            23,
            "across the hard newline, still aiming at 7"
        );
        assert_eq!(
            at(&mut ed, KeyCode::Down),
            23,
            "the last row: no history, no move"
        );
        assert_eq!(at(&mut ed, KeyCode::Up), 20);
        assert_eq!(at(&mut ed, KeyCode::Up), 15, "the goal column is back");
        assert_eq!(at(&mut ed, KeyCode::Up), 5);
        assert_eq!(at(&mut ed, KeyCode::Up), 5, "the first row");
    }

    #[test]
    fn the_goal_column_survives_a_short_hard_line() {
        let mut ed = Editor::new();
        ed.event(Event::Paste("abcdef\n\nxyz".into()));
        dump(&ed, 20);
        ed.buf.set_cursor(5);
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.cursor(), 7, "the empty line");
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.cursor(), 11, "clamped to the end of `xyz`");
        ed.event(key(KeyCode::Up));
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.cursor(), 5);
        // Another motion ends the run: the goal is the column the cursor is at.
        ed.event(key(KeyCode::Left));
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.cursor(), 7);
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.cursor(), 11);
    }

    #[test]
    fn vertical_motion_at_the_margin_and_across_wide_chars() {
        // `> abcdefgh` fills the row exactly; the end shows on the row below.
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        type_str(&mut ed, "abcdefgh");
        assert_eq!(dump(&ed, 10).1, (1, 0));
        ed.event(key(KeyCode::Up));
        assert_eq!(
            ed.buf.cursor(),
            0,
            "column 0 is in the prompt: the first cell"
        );
        ed.goal = Some((0, 9));
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.cursor(), 8, "back to the end");
        ed.event(key(KeyCode::Up));
        assert_eq!(
            ed.buf.cursor(),
            7,
            "before `h`, not after it on the next row"
        );

        // `> ab` then `你` cannot fit the last column: it starts the next row, and the
        // cursor before it shows there, not in the gap.
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        ed.event(Event::Paste("ab你c".into()));
        assert_eq!(dump(&ed, 5).0, rows(&["> ab~", "你c"]));
        ed.buf.set_cursor(2);
        assert_eq!(dump(&ed, 5).1, (1, 0));
        ed.event(key(KeyCode::Up));
        assert_eq!(
            ed.buf.cursor(),
            0,
            "column 0: the first cell after the prompt"
        );
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.cursor(), 2, "the first cell of the wrapped row");
    }

    #[test]
    fn home_and_end_go_by_display_row() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        type_str(&mut ed, "abcdefghijkl");
        // `> abcdefgh` / `ijkl`
        assert_eq!(dump(&ed, 10).1, (1, 4));
        ed.event(key(KeyCode::Home));
        assert_eq!(ed.buf.cursor(), 8, "the wrapped row's first cell");
        ed.event(key(KeyCode::End));
        assert_eq!(ed.buf.cursor(), 12);
        ed.buf.set_cursor(3);
        ed.event(key(KeyCode::Home));
        assert_eq!(ed.buf.cursor(), 0);
        ed.event(key(KeyCode::End));
        assert_eq!(ed.buf.cursor(), 7, "before the last cell of the row");
        // Ctrl+A / Ctrl+E go by hard line.
        ed.event(ctrl('e'));
        assert_eq!(ed.buf.cursor(), 12);
    }

    #[test]
    fn page_keys_move_by_rows_without_history() {
        let mut ed = Editor::new();
        ed.push_history("old");
        ed.event(Event::Paste("a\nb\nc".into()));
        dump(&ed, 10);
        ed.event(key(KeyCode::PageUp));
        assert_eq!(ed.buf.cursor(), 1, "the first row, at the goal column");
        assert_eq!(ed.event(key(KeyCode::PageUp)), Outcome::None, "no history");
        ed.event(key(KeyCode::PageDown));
        assert_eq!(ed.buf.cursor(), 5);
    }

    // Mentions.

    #[test]
    fn a_mention_opens_a_query_and_the_menu_answers_it() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        assert_eq!(type_str(&mut ed, "see "), Outcome::Redraw);
        let q = query(type_str(&mut ed, "@"));
        assert_eq!((q.trigger, &*q.text, q.rev), ('@', "", ed.rev));
        let q = query(type_str(&mut ed, "s"));
        assert_eq!(
            (&*q.text, q.rev),
            ("s", ed.rev),
            "every change re-issues it"
        );
        assert!(ed.set_menu(q.rev, [folder(1, "src/", "")]));
        assert_eq!(dump(&ed, 20), (rows(&["> see @s", " src/"]), (0, 8)));
        assert_eq!(runs(&ed, 20, 1), [run(" src/", Style::MENU_SEL)]);

        // Tab opens the folder: the query goes on inside it, from the same trigger.
        let q2 = query(ed.event(key(KeyCode::Tab)));
        assert_eq!((&*q2.text, ed.buf.text()), ("src/", "see @src/"));
        assert!(
            !ed.set_menu(q.rev, [item(9, "late", "")]),
            "the answer to `s` is stale"
        );
        assert_eq!(dump(&ed, 20).0.len(), 1, "and the old menu is gone");
        let inside = [item(2, "lib.rs", "src/"), item(3, "main.rs", "src/")];
        assert!(ed.set_menu(q2.rev, inside));
        assert_eq!(ed.event(key(KeyCode::Down)), Outcome::Redraw);
        assert_eq!(ed.rev, q2.rev, "choosing is not a draft change");
        assert_eq!(
            runs(&ed, 20, 1),
            [run(" lib.rs", Style::MENU), run("  src/", Style::DIM)]
        );
        assert_eq!(
            ed.event(key(KeyCode::Enter)),
            Outcome::Accepted {
                item: 3,
                rev: q2.rev
            }
        );

        // The host attaches: the mention becomes an atom showing the file name.
        assert_eq!(ed.attach(q2.rev, file(3, "src/main.rs", "main.rs")), Ok(()));
        assert_eq!(dump(&ed, 30), (rows(&["> see main.rs "]), (0, 14)));
        assert_eq!(
            runs(&ed, 30, 0),
            [
                run("> ", Style::PROMPT),
                run("see ", Style::TEXT),
                run("main.rs", Style::ATOM),
                run(" ", Style::TEXT)
            ]
        );
        assert_eq!(
            ed.attach(q2.rev, file(3, "x", "x")),
            Err(Stale),
            "a second answer"
        );
        let s = submitted(&mut ed);
        assert_eq!(&*s.text, "see @src/main.rs ");
        assert_eq!(&*s.attachments, [file(3, "src/main.rs", "main.rs")]);
    }

    #[test]
    fn the_menu_renders_below_the_draft_with_marks() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        let q = query(type_str(&mut ed, "@sr"));
        let mut src = folder(1, "src/", "");
        src.marks = [0, 1].into();
        let lib = item(2, "lib.rs", "src/");
        ed.set_menu(q.rev, [src, lib]);
        assert_eq!(
            dump(&ed, 20),
            (rows(&["> @sr", " src/", " lib.rs  src/"]), (0, 5))
        );
        assert_eq!(
            runs(&ed, 20, 1),
            [
                run(" ", Style::MENU_SEL),
                run("sr", Style::MATCH),
                run("c/", Style::MENU_SEL)
            ]
        );
        assert_eq!(
            runs(&ed, 20, 2),
            [run(" lib.rs", Style::MENU), run("  src/", Style::DIM)]
        );
        let mut frame = Frame::default();
        ed.render(cols(20), &mut frame);
        assert_eq!(frame.rows().len(), 3);
    }

    #[test]
    fn up_and_down_choose_in_the_menu_instead_of_recalling() {
        let mut ed = Editor::new();
        ed.push_history("old");
        let q = query(type_str(&mut ed, "@"));
        ed.set_menu(q.rev, [item(1, "a", ""), item(2, "b", "")]);
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.text(), "@", "the draft is not recalled over");
        assert_eq!(
            ed.event(key(KeyCode::Enter)),
            Outcome::Accepted {
                item: 2,
                rev: q.rev
            },
            "Up wrapped to the last item"
        );
        ed.event(Event::Key(Key::new(KeyCode::Tab, Mods::SHIFT)));
        assert_eq!(
            ed.event(key(KeyCode::Tab)),
            Outcome::Accepted {
                item: 1,
                rev: q.rev
            },
            "Shift+Tab went back; Tab accepts a file"
        );
    }

    #[test]
    fn enter_on_a_folder_accepts_it_and_tab_descends() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "@s"));
        ed.set_menu(q.rev, [folder(1, "src/", "")]);
        assert_eq!(
            ed.event(key(KeyCode::Enter)),
            Outcome::Accepted {
                item: 1,
                rev: q.rev
            }
        );
        assert_eq!(ed.attach(q.rev, file(1, "src/", "src/")), Ok(()));
        assert_eq!(&*submitted(&mut ed).text, "@src/ ");
    }

    #[test]
    fn descending_replaces_the_query_range_only() {
        let mut ed = Editor::new();
        type_str(&mut ed, "see  tail");
        ed.event(key(KeyCode::Home));
        for _ in 0..4 {
            ed.event(key(KeyCode::Right));
        }
        let q = query(type_str(&mut ed, "@sr"));
        assert_eq!(ed.buf.text(), "see @sr tail");
        ed.set_menu(q.rev, [folder(1, "deep/", "src")]);
        let q = query(ed.event(key(KeyCode::Tab)));
        assert_eq!(
            (&*q.text, ed.buf.text()),
            ("src/deep/", "see @src/deep/ tail")
        );
        ed.set_menu(q.rev, [item(2, "a.rs", "src/deep/")]);
        ed.event(key(KeyCode::Enter));
        assert_eq!(ed.attach(q.rev, file(2, "src/deep/a.rs", "a.rs")), Ok(()));
        assert_eq!(
            ed.buf.text(),
            "see \u{FFFC} tail",
            "the tail's own space is kept"
        );
        assert_eq!(&*submitted(&mut ed).text, "see @src/deep/a.rs tail");
    }

    #[test]
    fn paths_with_spaces_are_quoted() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "@m"));
        ed.set_menu(q.rev, [folder(1, "my dir/", "")]);
        let q = query(ed.event(key(KeyCode::Tab)));
        assert_eq!((&*q.text, ed.buf.text()), ("my dir/", "@\"my dir/"));
        // Typing on inside the quote keeps the query open across spaces.
        let q = query(type_str(&mut ed, "a b"));
        assert_eq!(&*q.text, "my dir/a b");
        ed.set_menu(q.rev, [item(2, "a b.txt", "my dir/")]);
        ed.event(key(KeyCode::Enter));
        assert_eq!(
            ed.attach(q.rev, file(2, "my dir/a b.txt", "a b.txt")),
            Ok(())
        );
        assert_eq!(dump(&ed, 30).0, rows(&["a b.txt "]));
        let s = submitted(&mut ed);
        assert_eq!(&*s.text, "@\"my dir/a b.txt\" ");
        assert_eq!(&*s.attachments[0].value, "my dir/a b.txt");
    }

    #[test]
    fn display_forms_may_be_lossy() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "@b"));
        ed.set_menu(q.rev, [item(1, "b\u{FFFD}d.txt", "")]);
        assert_eq!(dump(&ed, 30).0, rows(&["@b", " b\u{FFFD}d.txt"]));
        assert_eq!(
            ed.attach(q.rev, file(1, "b\u{FFFD}d.txt", "b\u{FFFD}d.txt")),
            Ok(())
        );
        assert_eq!(dump(&ed, 30), (rows(&["b\u{FFFD}d.txt "]), (0, 8)));
    }

    #[test]
    fn esc_closes_the_mention_until_the_next_edit() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "@"));
        ed.set_menu(q.rev, [item(1, "a", "")]);
        assert_eq!(ed.event(key(KeyCode::Esc)), Outcome::QueryClosed);
        assert_eq!(dump(&ed, 10).0.len(), 1, "the menu is gone");
        assert_eq!(ed.event(key(KeyCode::Esc)), Outcome::None);
        ed.event(key(KeyCode::Left));
        ed.event(key(KeyCode::Right));
        assert_eq!(
            ed.event(key(KeyCode::Enter)),
            submitted_event("@"),
            "Enter submits"
        );
        let mut ed = Editor::new();
        type_str(&mut ed, "@");
        ed.event(key(KeyCode::Esc));
        assert_eq!(
            &*query(type_str(&mut ed, "a")).text,
            "a",
            "an edit brings it back"
        );
    }

    fn submitted_event(text: &str) -> Outcome {
        Outcome::Submit(Submission {
            text: text.into(),
            attachments: Box::default(),
        })
    }

    #[test]
    fn deleting_back_into_a_mention_reopens_it() {
        let mut ed = Editor::new();
        query(type_str(&mut ed, "@ab"));
        assert_eq!(
            type_str(&mut ed, " "),
            Outcome::QueryClosed,
            "the space ends it"
        );
        let q = query(ed.event(key(KeyCode::Backspace)));
        assert_eq!((&*q.text, q.rev), ("ab", ed.rev));
        assert_eq!(&*query(ed.event(key(KeyCode::Backspace))).text, "a");
        assert_eq!(&*query(ed.event(key(KeyCode::Backspace))).text, "");
        assert_eq!(
            ed.event(key(KeyCode::Backspace)),
            Outcome::QueryClosed,
            "no `@` left"
        );
    }

    #[test]
    fn typing_past_a_stale_menu_drops_it() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "@a"));
        ed.set_menu(q.rev, [item(1, "ab", "")]);
        assert_eq!(dump(&ed, 10).0.len(), 2);
        let q2 = query(type_str(&mut ed, "b"));
        assert_eq!(
            dump(&ed, 10).0.len(),
            1,
            "no stale rows while the host answers"
        );
        assert!(!ed.set_menu(q.rev, [item(1, "ab", "")]));
        assert!(ed.set_menu(q2.rev, [item(1, "ab", "")]));
        assert_eq!(type_str(&mut ed, " "), Outcome::QueryClosed);
        assert_eq!(dump(&ed, 10).0.len(), 1);
        assert_eq!(
            ed.event(key(KeyCode::Enter)),
            submitted_event("@ab "),
            "with no menu, Enter submits"
        );
    }

    #[test]
    fn moving_the_cursor_in_a_mention_asks_again_under_a_new_revision() {
        let mut ed = Editor::new();
        type_str(&mut ed, "@abc");
        let rev = ed.rev;
        let q = query(ed.event(key(KeyCode::Left)));
        assert_eq!(&*q.text, "ab", "the query is what is before the cursor");
        assert!(
            q.rev > rev && q.rev == ed.rev,
            "a new question is a new revision"
        );
        assert!(
            !ed.set_menu(rev, [item(1, "stale", "")]),
            "the old answer is stale"
        );
        assert_eq!(
            ed.attach(rev, file(1, "x", "x")),
            Err(Stale),
            "so is an attach for it"
        );
        let rev = ed.rev;
        assert_eq!(ed.event(key(KeyCode::Home)), Outcome::QueryClosed);
        assert_eq!(
            ed.attach(rev, file(1, "x", "x")),
            Err(Stale),
            "no query is open"
        );
        assert_eq!(
            &*query(ed.event(key(KeyCode::Right))).text,
            "",
            "back in it"
        );
    }

    #[test]
    fn stale_menu_and_attach_are_rejected_without_panic() {
        let mut ed = Editor::new();
        let stale = ed.rev;
        type_str(&mut ed, "@");
        assert!(!ed.set_menu(stale, []));
        assert_eq!(ed.attach(stale, file(1, "a/b", "b")), Err(Stale));
        let mut plain = Editor::new();
        assert!(!plain.set_menu(plain.rev, []), "no query is open");
        assert_eq!(plain.attach(plain.rev, file(1, "a/b", "b")), Err(Stale));
    }

    #[test]
    fn a_mention_must_start_a_word() {
        let mut ed = Editor::new();
        assert_eq!(type_str(&mut ed, "mail a@b"), Outcome::Redraw);
        assert_eq!(
            &*query(type_str(&mut ed, " (@x")).text,
            "x",
            "a bracket may precede it"
        );
    }

    // Atoms.

    #[test]
    fn atoms_delete_as_units_and_take_their_attachment_along() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "@a"));
        assert_eq!(ed.attach(q.rev, file(1, "a.rs", "a.rs")), Ok(()));
        assert_eq!(
            ed.event(key(KeyCode::Backspace)),
            Outcome::Redraw,
            "the space"
        );
        assert_eq!(
            ed.event(key(KeyCode::Backspace)),
            Outcome::Redraw,
            "the whole atom"
        );
        assert_eq!(dump(&ed, 10).0, rows(&[""]));
        let s = submitted(&mut ed);
        assert_eq!((&*s.text, s.attachments.len()), ("", 0));
    }

    #[test]
    fn the_cursor_never_lands_inside_an_atom() {
        let mut ed = Editor::new();
        type_str(&mut ed, "x ");
        let q = query(type_str(&mut ed, "@l"));
        let name = "longname.rs";
        assert_eq!(ed.attach(q.rev, file(1, "long/longname.rs", name)), Ok(()));
        // `x longna` / `me.rs `: the atom wraps inside, its stops are only at its edges.
        assert_eq!(dump(&ed, 8), (rows(&["x longna~", "me.rs "]), (1, 6)));
        ed.event(key(KeyCode::Up));
        assert_eq!(
            ed.buf.cursor(),
            2,
            "before the atom, not inside the wrapped part"
        );
        ed.event(key(KeyCode::Right));
        assert_eq!(ed.buf.cursor(), 2 + buffer_atom_len(), "past it");
        ed.event(key(KeyCode::Left));
        ed.event(key(KeyCode::Delete));
        assert_eq!(ed.buf.text(), "x  ", "Delete removes it whole");
    }

    fn buffer_atom_len() -> usize {
        super::super::buffer::ATOM.len_utf8()
    }

    #[test]
    fn history_recalls_the_mention_as_text() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "@a"));
        ed.attach(q.rev, file(1, "dir/a.rs", "a.rs"))
            .expect("current");
        submitted(&mut ed);
        ed.event(key(KeyCode::Up));
        assert_eq!(
            ed.buf.text(),
            "@dir/a.rs ",
            "plain text, the attachment is gone"
        );
    }

    #[test]
    fn ctrl_c_ends_a_history_recall() {
        let mut ed = Editor::new();
        ed.push_history("one");
        ed.push_history("two");
        ed.event(key(KeyCode::Up));
        ed.event(ctrl('c'));
        assert_eq!(ed.buf.text(), "");
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.text(), "two", "recall starts from the newest again");
    }

    #[test]
    fn an_existing_space_after_an_atom_is_taken_whole() {
        let mut ed = Editor::new();
        ed.event(Event::Paste("x  \u{301}".into()));
        ed.event(key(KeyCode::Left));
        let q = query(type_str(&mut ed, "@a"));
        ed.attach(q.rev, file(1, "a", "a")).expect("current");
        assert_eq!(ed.buf.text(), "x \u{FFFC} \u{301}");
        assert_eq!(
            ed.buf.cursor(),
            ed.buf.text().len(),
            "after the whole cluster"
        );
    }

    // Draft selection.

    fn shift(code: KeyCode) -> Event {
        Event::Key(Key::new(code, Mods::SHIFT))
    }

    fn mods(code: KeyCode, mods: Mods) -> Event {
        Event::Key(Key::new(code, mods))
    }

    /// The frame's rows with the selected runs in brackets.
    fn marked(ed: &Editor, width: u16) -> Vec<String> {
        let mut frame = Frame::default();
        ed.render(cols(width), &mut frame);
        frame
            .rows()
            .map(|r| {
                let text: String = r
                    .runs()
                    .map(|(t, s)| {
                        if s == Style::SELECTION {
                            format!("[{t}]")
                        } else {
                            t.to_owned()
                        }
                    })
                    .collect();
                if r.soft_wrapped() {
                    format!("{text}~")
                } else {
                    text
                }
            })
            .collect()
    }

    #[test]
    fn shift_motions_select_and_plain_motions_collapse() {
        let mut ed = Editor::new();
        type_str(&mut ed, "hello world");
        assert_eq!(ed.event(shift(KeyCode::Left)), Outcome::Redraw);
        ed.event(shift(KeyCode::Left));
        assert_eq!(ed.buf.selection(), Some(9..11));
        assert_eq!(marked(&ed, 20), ["hello wor[ld]"]);
        ed.event(key(KeyCode::Left));
        assert_eq!(
            (ed.buf.cursor(), ed.buf.selection()),
            (9, None),
            "its start"
        );
        ed.event(shift(KeyCode::Right));
        ed.event(shift(KeyCode::Right));
        assert_eq!(ed.buf.selection(), Some(9..11));
        ed.event(key(KeyCode::Right));
        assert_eq!((ed.buf.cursor(), ed.buf.selection()), (11, None), "its end");
        ed.event(shift(KeyCode::Home));
        assert_eq!(ed.buf.selection(), Some(0..11));
        assert_eq!(marked(&ed, 20), ["[hello world]"]);
        ed.event(key(KeyCode::End));
        assert_eq!((ed.buf.cursor(), ed.buf.selection()), (11, None));
        ed.event(shift(KeyCode::Home));
        ed.event(ctrl('a'));
        assert_eq!((ed.buf.cursor(), ed.buf.selection()), (0, None), "emacs");
        ed.event(shift(KeyCode::End));
        assert_eq!(ed.buf.selection(), Some(0..11));
    }

    #[test]
    fn a_collapse_redraws_even_where_the_cursor_stays() {
        let mut ed = Editor::new();
        type_str(&mut ed, "ab");
        ed.event(shift(KeyCode::Left));
        assert_eq!(ed.event(key(KeyCode::Left)), Outcome::Redraw);
        assert_eq!((ed.buf.cursor(), ed.buf.selection()), (1, None));
        ed.event(shift(KeyCode::Right));
        assert_eq!(ed.event(key(KeyCode::Right)), Outcome::Redraw);
        assert_eq!(ed.buf.cursor(), 2);
        assert_eq!(
            ed.event(key(KeyCode::Right)),
            Outcome::None,
            "nothing selected"
        );
        ed.event(shift(KeyCode::Left));
        ed.event(key(KeyCode::Home));
        assert_eq!(
            (ed.buf.cursor(), ed.buf.selection()),
            (0, None),
            "any motion"
        );
        assert_eq!(ed.event(shift(KeyCode::Left)), Outcome::None, "no room");
    }

    #[test]
    fn words_select_by_ctrl_shift_and_alt_shift() {
        let mut ed = Editor::new();
        type_str(&mut ed, "one two three");
        let cs = Mods::CTRL | Mods::SHIFT;
        ed.event(mods(KeyCode::Left, cs));
        assert_eq!(ed.buf.selection(), Some(8..13));
        ed.event(mods(KeyCode::Left, cs));
        assert_eq!(ed.buf.selection(), Some(4..13));
        ed.event(key(KeyCode::Home));
        let alt = Mods::ALT | Mods::SHIFT;
        ed.event(mods(KeyCode::Char('F'), alt));
        assert_eq!(ed.buf.selection(), Some(0..3));
        ed.event(mods(KeyCode::Right, cs));
        assert_eq!(ed.buf.selection(), Some(0..7));
        ed.event(mods(KeyCode::Char('B'), alt));
        assert_eq!(ed.buf.selection(), Some(0..4));
    }

    #[test]
    fn typing_and_pasting_replace_the_selection() {
        let mut ed = Editor::new();
        type_str(&mut ed, "abc def");
        for _ in 0..3 {
            ed.event(shift(KeyCode::Left));
        }
        let rev = ed.rev;
        assert_eq!(ed.event(key(KeyCode::Char('X'))), Outcome::Redraw);
        assert_eq!((ed.buf.text(), ed.buf.selection()), ("abc X", None));
        assert!(ed.rev > rev);
        ed.event(shift(KeyCode::Left));
        ed.event(Event::Paste("Q\r\nR".into()));
        assert_eq!(ed.buf.text(), "abc Q\nR");
        assert_eq!(ed.buf.cursor(), ed.buf.text().len());
        for _ in 0..3 {
            ed.event(shift(KeyCode::Left));
        }
        ed.event(Event::Key(Key::new(KeyCode::Enter, Mods::SHIFT)));
        assert_eq!(ed.buf.text(), "abc \n", "a line break replaces it too");
    }

    #[test]
    fn deleting_keys_remove_only_the_selection() {
        for (name, event) in [
            ("backspace", key(KeyCode::Backspace)),
            ("delete", key(KeyCode::Delete)),
            ("ctrl+w", ctrl('w')),
            ("ctrl+k", ctrl('k')),
            ("ctrl+u", ctrl('u')),
            ("ctrl+d", ctrl('d')),
            ("alt+d", mods(KeyCode::Char('d'), Mods::ALT)),
        ] {
            let mut ed = Editor::new();
            type_str(&mut ed, "abc def");
            ed.event(key(KeyCode::Home));
            ed.event(shift(KeyCode::Right));
            ed.event(shift(KeyCode::Right));
            let rev = ed.rev;
            assert_eq!(ed.event(event), Outcome::Redraw, "{name}");
            assert_eq!(
                (ed.buf.text(), ed.buf.selection()),
                ("c def", None),
                "{name}"
            );
            assert_eq!(ed.buf.cursor(), 0, "{name}");
            assert!(ed.rev > rev, "{name}");
        }
    }

    #[test]
    fn selecting_is_not_a_draft_change() {
        let mut ed = Editor::new();
        type_str(&mut ed, "abc");
        let rev = ed.rev;
        ed.event(shift(KeyCode::Left));
        ed.event(shift(KeyCode::Home));
        ed.event(key(KeyCode::Right));
        assert_eq!(ed.rev, rev);
    }

    #[test]
    fn the_selection_crosses_soft_wraps_and_hard_breaks() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        type_str(&mut ed, "abcdefgh");
        for _ in 0..5 {
            ed.event(shift(KeyCode::Left));
        }
        assert_eq!(marked(&ed, 6), ["> abc[d]~", "[efgh]"]);

        let mut ed = Editor::new();
        ed.set_prompt("> ");
        ed.event(Event::Paste("ab\ncd".into()));
        ed.event(key(KeyCode::Up));
        ed.event(ctrl('a'));
        ed.event(key(KeyCode::Right));
        for _ in 0..3 {
            ed.event(shift(KeyCode::Right));
        }
        assert_eq!(ed.buf.selection(), Some(1..4));
        assert_eq!(
            marked(&ed, 10),
            ["> a[b]", ". [c]d"],
            "the break has no cell"
        );
    }

    #[test]
    fn a_selection_never_splits_an_atom_or_a_grapheme() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "x @a"));
        assert_eq!(ed.attach(q.rev, file(1, "a.rs", "a.rs")), Ok(()));
        let atom = "\u{FFFC}".len();
        ed.event(shift(KeyCode::Left));
        assert_eq!(ed.buf.selection(), Some(2 + atom..3 + atom), "the space");
        ed.event(shift(KeyCode::Left));
        assert_eq!(ed.buf.selection(), Some(2..3 + atom), "the whole atom");
        assert_eq!(marked(&ed, 20), ["x [a.rs ]"]);

        let mut ed = Editor::new();
        ed.event(Event::Paste("ae\u{301}b".into()));
        ed.event(shift(KeyCode::Left));
        ed.event(shift(KeyCode::Left));
        assert_eq!(ed.buf.selection(), Some(1..5), "the cluster, not its mark");
    }

    #[test]
    fn shift_up_and_down_extend_by_rows_and_then_to_the_ends() {
        let mut ed = Editor::new();
        ed.event(Event::Paste("ab\ncdef".into()));
        ed.event(shift(KeyCode::Up));
        assert_eq!(ed.buf.selection(), Some(2..7), "the goal column, clamped");
        ed.event(shift(KeyCode::Up));
        assert_eq!(ed.buf.selection(), Some(0..7), "the draft's start");
        ed.event(shift(KeyCode::Down));
        assert_eq!(ed.buf.selection(), Some(3..7));
        ed.event(shift(KeyCode::Down));
        assert_eq!(ed.buf.selection(), None, "the draft's end");
        assert_eq!(ed.buf.cursor(), 7);
    }

    #[test]
    fn esc_collapses_the_selection_before_it_closes_a_menu() {
        let mut ed = Editor::new();
        type_str(&mut ed, "abc");
        ed.event(shift(KeyCode::Left));
        assert_eq!(ed.event(key(KeyCode::Esc)), Outcome::Redraw);
        assert_eq!((ed.buf.cursor(), ed.buf.selection()), (2, None));
        assert_eq!(ed.event(key(KeyCode::Esc)), Outcome::None);
    }

    #[test]
    fn a_selection_closes_the_mention_and_collapsing_asks_again() {
        let mut ed = Editor::new();
        let q = query(type_str(&mut ed, "see @sr"));
        assert!(ed.set_menu(q.rev, [item(1, "src/", "")]));
        assert_eq!(dump(&ed, 20).0.len(), 2);
        assert_eq!(ed.event(shift(KeyCode::Left)), Outcome::QueryClosed);
        assert_eq!(dump(&ed, 20).0.len(), 1, "no menu while selecting");
        assert!(
            !ed.set_menu(q.rev, [item(1, "src/", "")]),
            "no answer lands"
        );
        let again = query(ed.event(key(KeyCode::Right)));
        assert_eq!(&*again.text, "sr");
        // Typing over a selection is an ordinary edit.
        ed.event(shift(KeyCode::Left));
        ed.event(shift(KeyCode::Left));
        let q = query(ed.event(key(KeyCode::Char('x'))));
        assert_eq!(ed.buf.text(), "see @x");
        assert_eq!(&*q.text, "x");
    }

    // Narrow-width navigation over a full row before a hard break.

    #[test]
    fn a_full_row_before_a_break_has_a_pending_caret_and_no_extra_row() {
        let mut ed = Editor::new();
        ed.event(Event::Paste("abcd\nef".into()));
        assert_eq!(dump(&ed, 4), (rows(&["abcd", "ef"]), (1, 2)));
        ed.event(key(KeyCode::Up));
        ed.event(key(KeyCode::End));
        assert_eq!(ed.buf.cursor(), 4);
        assert_eq!(dump(&ed, 4).1, (0, 4), "pending after the last cell");
        ed.event(key(KeyCode::Right));
        assert_eq!(dump(&ed, 4).1, (1, 0), "then the next line");
        ed.event(key(KeyCode::Left));
        ed.event(key(KeyCode::Left));
        assert_eq!(ed.buf.cursor(), 3);
    }

    #[test]
    fn vertical_motion_and_home_end_over_a_pending_row() {
        let mut ed = Editor::new();
        ed.event(Event::Paste("abcd\nef".into()));
        dump(&ed, 4);
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.cursor(), 2, "column 2 of the full row");
        ed.event(key(KeyCode::End));
        assert_eq!(ed.buf.cursor(), 4, "End: the pending stop");
        ed.event(key(KeyCode::Home));
        assert_eq!(ed.buf.cursor(), 0);
        ed.event(key(KeyCode::End));
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.cursor(), 7, "column 4 is past `ef`: its end");
        ed.event(key(KeyCode::Home));
        assert_eq!(ed.buf.cursor(), 5);
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.cursor(), 0, "column 0");

        // A soft wrap on top: `abcdefgh` then a break.
        let mut ed = Editor::new();
        ed.event(Event::Paste("abcdefgh\nij".into()));
        assert_eq!(dump(&ed, 4).0, rows(&["abcd~", "efgh", "ij"]));
        ed.event(key(KeyCode::Up));
        assert_eq!(ed.buf.cursor(), 6);
        ed.event(key(KeyCode::End));
        assert_eq!(ed.buf.cursor(), 8, "the pending stop after `h`");
        assert_eq!(dump(&ed, 4).1, (1, 4));
        ed.event(key(KeyCode::Up));
        assert_eq!(
            ed.buf.cursor(),
            3,
            "column 4 is the next row's: the last stop of this row is `d`"
        );
        ed.event(key(KeyCode::Down));
        assert_eq!(ed.buf.cursor(), 8);
    }

    // The draft / menu boundary of the frame.

    #[test]
    fn draft_rows_count_the_draft_and_not_the_menu() {
        let mut ed = Editor::new();
        ed.set_prompt("> ");
        let q = query(type_str(&mut ed, "see @sr"));
        ed.set_menu(q.rev, [item(1, "src/", ""), item(2, "srv.rs", "")]);
        let mut frame = Frame::default();
        ed.render(cols(6), &mut frame);
        assert_eq!(frame.draft_rows(), 2, "`> see ` and `@sr`");
        assert_eq!(frame.rows().len(), 4, "two menu rows follow");
        ed.render(cols(40), &mut frame);
        assert_eq!(frame.draft_rows(), 1);
        assert_eq!(frame.rows().len(), 3);
    }

    #[test]
    fn draft_rows_of_an_empty_draft_and_a_placeholder() {
        let mut ed = Editor::new();
        let mut frame = Frame::default();
        ed.render(cols(10), &mut frame);
        assert_eq!((frame.draft_rows(), frame.rows().len()), (1, 1), "empty");
        ed.set_prompt("> ");
        ed.set_placeholder("ask me anything");
        ed.render(cols(8), &mut frame);
        assert!(frame.rows().len() > 1, "the placeholder wraps");
        assert_eq!(frame.draft_rows(), frame.rows().len());
        ed.render(cols(30), &mut frame);
        assert_eq!((frame.draft_rows(), frame.rows().len()), (1, 1));
    }

    /// A huge single line must stay interactive: layout and motion are linear in its
    /// length. At 256 KiB a linear pass is well under a second even unoptimized, while the
    /// quadratic one this guards against (a rescan to the line end per grapheme) is about
    /// 3·10¹⁰ steps, minutes: the bound sits between the two with a wide margin either way.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn a_huge_line_renders_and_moves_in_linear_time() {
        for unit in ["abc def ", "\u{4f60}\u{597d} "] {
            let start = std::time::Instant::now();
            let mut ed = Editor::new();
            ed.set_prompt("> ");
            ed.event(Event::Paste(unit.repeat((256 << 10) / unit.len()).into()));
            let (rows, _) = dump(&ed, 80);
            assert!(rows.len() > 1_000, "the line wraps");
            for code in [KeyCode::Left, KeyCode::Up, KeyCode::End] {
                ed.event(key(code));
            }
            ed.event(Event::Key(Key::new(KeyCode::Left, Mods::ALT)));
            ed.event(key(KeyCode::Backspace));
            let took = start.elapsed();
            assert!(took.as_secs() < 30, "{unit:?}: {took:?}");
        }
    }
}
