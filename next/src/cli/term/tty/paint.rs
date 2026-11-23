//! The paint diff: a [`Frame`] against the one on screen, as VT bytes.
//!
//! [`Painter`] owns no I/O. It appends to a caller-owned byte buffer ([`Painter::staged`])
//! that `Term::poll_flush` writes with one call, so every draw, print and mark staged
//! between two flushes reaches the terminal together. Each paint is wrapped in synchronized
//! output (`CSI ? 2026 h` / `l`); adjacent blocks merge into one.
//!
//! # The model
//!
//! The painter tracks the *region*: the rows of the live frame, whose top is where the
//! terminal cursor stood when the frame was first painted, and where inside it the cursor
//! is now. Rows are screen rows, already wrapped by the editor, so a frame row is never
//! wider than the terminal. A row is rewritten when its bytes differ from the painted
//! row's; the rows below a shrunken frame are erased; drawing the painted frame again
//! stages nothing.
//!
//! # Pending wrap
//!
//! A row that fills the last column leaves the terminal's cursor *pending*: the next
//! printable character goes on the next row, any cursor motion cancels. The painter keeps
//! that state (`Cursor::col == cols`) and relies on it in one place only: a soft-wrapped
//! full row followed by a non-empty row is left to wrap by itself, so the host knows the
//! two are one line (copy and reflow keep them joined). Every other break is an explicit
//! `CR LF`. The editor puts a cursor at the end of a full row at the start of the next, so
//! the painter never has to place the cursor in the pending column.
//!
//! # Marks
//!
//! OSC 133 semantic marks: [`Painter::mark_prompt`] makes the live frame's first row a
//! prompt (`A`, then `B` after its leading prompt-styled run) and each row after a hard
//! line break a continuation prompt (`A;k=s`); [`Painter::mark_command`] stages `C`
//! (input accepted, output starts) and [`Painter::mark_end`] stages `D` with the exit
//! status at the turn boundary.

use std::{cmp::Ordering, io::Write, ops::Range};

use crate::cli::term::edit::{Frame, Row, Style, width};

/// Opens a synchronized update and hides the cursor.
const BEGIN: &[u8] = b"\x1b[?2026h\x1b[?25l";
/// Shows the cursor and closes the synchronized update.
const END: &[u8] = b"\x1b[?25h\x1b[?2026l";
const RESET: &str = "\x1b[0m";

/// Where the terminal cursor is in the region: `col == cols` is the pending-wrap column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cursor {
    row: u16,
    col: u16,
}

/// The OSC 133 mark a row starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    None,
    /// The first row of a prompt.
    Prompt,
    /// A row after a hard line break inside the draft.
    Continuation,
}

/// What the painter remembers of one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line {
    /// End offset of the row's bytes in [`Shape::image`].
    end: usize,
    /// Display columns the row's text covers.
    width: u16,
    /// The row ends because the line wrapped.
    soft: bool,
}

/// A frame as the bytes that paint each row, with the row boundaries inside them.
#[derive(Debug, Default)]
struct Shape {
    image: Vec<u8>,
    lines: Vec<Line>,
}

impl Shape {
    fn clear(&mut self) {
        self.image.clear();
        self.lines.clear();
    }

    fn range(&self, row: usize) -> Range<usize> {
        let start = row.checked_sub(1).map_or(0, |prev| self.lines[prev].end);
        start..self.lines[row].end
    }

    fn bytes(&self, row: usize) -> &[u8] {
        &self.image[self.range(row)]
    }

    /// Appends `row`: marks, text and the SGR that styles it, reset at the end if left set.
    fn push(&mut self, row: &Row, mark: Mark) {
        let out = &mut self.image;
        match mark {
            Mark::None => {}
            Mark::Prompt => out.extend_from_slice(b"\x1b]133;A;cl=w\x07"),
            Mark::Continuation => out.extend_from_slice(b"\x1b]133;A;k=s\x07"),
        }
        let mut open = mark != Mark::None;
        let mut current = Style::TEXT;
        let mut columns = 0;
        for (text, style) in row.runs() {
            if style != current {
                out.extend_from_slice(sgr(style).as_bytes());
                current = style;
            }
            if open && style != Style::PROMPT {
                out.extend_from_slice(b"\x1b]133;B\x07");
                open = false;
            }
            let start = out.len();
            escape_into(out, text);
            columns += std::str::from_utf8(&out[start..]).map_or(0, width);
        }
        if current != Style::TEXT {
            out.extend_from_slice(RESET.as_bytes());
        }
        if open {
            out.extend_from_slice(b"\x1b]133;B\x07");
        }
        self.lines.push(Line {
            end: out.len(),
            width: u16::try_from(columns).unwrap_or(u16::MAX),
            soft: row.soft_wrapped(),
        });
    }
}

/// What the terminal can show, decided once when the terminal opens (`TERM`, `NO_COLOR`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Caps {
    /// OSC 133 semantic marks.
    pub(super) marks: bool,
    /// Synchronized output (`CSI ? 2026 h` / `l`).
    pub(super) sync: bool,
    /// SGR colors; off under `NO_COLOR` (attributes such as reverse video stay).
    pub(super) color: bool,
}

impl Caps {
    /// A terminal that shows everything.
    pub(super) const ALL: Self = Self {
        marks: true,
        sync: true,
        color: true,
    };
}

/// The live frame on screen and the VT bytes staged to change it.
///
/// Committed output ([`print`](Painter::print)) goes above the live frame and is never
/// repainted. All buffers are reused between draws: a steady-state draw allocates nothing.
/// A frame taller than the terminal cannot be diffed (rows scrolled off are out of reach):
/// the caller clips it.
#[derive(Debug)]
pub(super) struct Painter {
    out: Vec<u8>,
    cols: u16,
    /// The viewport's height: a taller frame is clipped to it.
    rows: u16,
    caps: Caps,
    painted: Shape,
    next: Shape,
    at: Cursor,
    prompt: bool,
    /// A region is on screen but its rows are forgotten (after a resize): the next draw or
    /// print erases it first.
    stale: bool,
}

impl Painter {
    /// A painter for a terminal `cols` columns wide that shows `caps`, with nothing painted.
    pub(super) fn new(cols: u16, caps: Caps) -> Self {
        Self {
            out: Vec::new(),
            cols: cols.max(1),
            rows: u16::MAX,
            caps,
            painted: Shape::default(),
            next: Shape::default(),
            at: Cursor::default(),
            prompt: false,
            stale: false,
        }
    }

    /// The viewport is `rows` tall: [`draw`](Painter::draw) clips a taller frame to it.
    pub(super) fn set_rows(&mut self, rows: u16) {
        self.rows = rows.max(1);
    }

    /// The staged bytes, for the caller to write and clear.
    pub(super) fn staged(&mut self) -> &mut Vec<u8> {
        &mut self.out
    }

    /// The terminal is now `cols` wide.
    ///
    /// The host reflows what is on screen. The painter estimates where its cursor landed
    /// (soft-wrapped full rows reflow as one line, other rows by themselves) and forgets
    /// the painted rows: the next [`draw`](Painter::draw) erases from the estimated top of
    /// the region and paints the frame again. Call it before drawing a frame laid out for
    /// the new width.
    pub(super) fn resize(&mut self, cols: u16) {
        let cols = cols.max(1);
        if cols == self.cols {
            return;
        }
        let new = usize::from(cols);
        let (mut screen, mut run, mut cursor_row) = (0, 0, 0);
        for (i, line) in self.painted.lines.iter().enumerate() {
            if i == usize::from(self.at.row) {
                cursor_row = screen + (run + usize::from(self.at.col)) / new;
            }
            run += usize::from(line.width);
            if !(line.soft && line.width >= self.cols) {
                screen += run.div_ceil(new).max(1);
                run = 0;
            }
        }
        self.stale |= !self.painted.lines.is_empty();
        self.painted.clear();
        self.at = Cursor {
            row: u16::try_from(cursor_row).unwrap_or(u16::MAX),
            // Unknown: any column but the one the next draw wants, so it moves.
            col: cols,
        };
        self.cols = cols;
    }

    /// Stages `text` above the live frame, as committed output the frame never repaints.
    ///
    /// Control characters other than `\n` and `\t` are shown visibly (`^X` for C0 and DEL,
    /// U+FFFD for C1), and a final line end is added when missing. The live frame is
    /// erased; [`draw`](Painter::draw) shows it again, in the same synchronized block.
    pub(super) fn print(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let live = self.live();
        if live {
            self.begin();
            self.erase();
        }
        escape_into(&mut self.out, text);
        if !text.ends_with('\n') {
            self.out.extend_from_slice(b"\r\n");
        }
        if live {
            self.end();
        }
    }

    /// Stages what turns the painted frame into `frame`.
    ///
    /// Changed rows are rewritten (an erase to the row's end first when it got shorter),
    /// rows below a shorter frame are erased, new rows are appended, and the cursor ends
    /// at [`Frame::cursor`], clamped into the frame. Stages nothing when `frame` is what
    /// is painted. At most 65,535 rows are painted: `Term` passes a frame already clipped
    /// to the viewport around the caret, so a taller one is ignored past that.
    pub(super) fn draw(&mut self, frame: &Frame) {
        self.next.clear();
        for row in frame.rows().take(usize::from(self.rows)) {
            let marks = self.prompt && self.caps.marks;
            let mark = match self.next.lines.last() {
                None if marks => Mark::Prompt,
                Some(prev) if marks && !prev.soft => Mark::Continuation,
                _ => Mark::None,
            };
            self.next.push(row, mark);
        }
        let (old, new) = (self.painted.lines.len(), self.next.lines.len());
        let (row, col) = frame.cursor();
        let target = if new == 0 {
            Cursor::default()
        } else {
            Cursor {
                row: row.min(u16::try_from(new - 1).unwrap_or(u16::MAX)),
                col: col.min(self.cols - 1),
            }
        };
        let stale = self.stale;
        if !stale && old == new && (0..new).all(|i| !self.differs(i)) {
            self.goto(target);
            return;
        }
        self.begin();
        if stale {
            self.erase();
        }
        for i in 0..old.min(new) {
            if self.differs(i) {
                self.rewrite(i);
            }
        }
        for i in old..new {
            if i > 0 {
                self.break_after(i - 1);
            }
            self.write(i);
        }
        if new < old {
            self.goto(Cursor {
                row: u16::try_from(new).unwrap_or(u16::MAX),
                col: 0,
            });
            self.out.extend_from_slice(b"\x1b[J");
        }
        self.goto(target);
        self.end();
        std::mem::swap(&mut self.painted, &mut self.next);
    }

    /// Leaves the frame in place, the cursor on a fresh line below it, attributes reset and
    /// the cursor shown. The next draw paints a new region there.
    pub(super) fn finish(&mut self) {
        if let Some(last) = self.painted.lines.len().checked_sub(1) {
            self.vertical(u16::try_from(last).unwrap_or(u16::MAX));
            self.out.extend_from_slice(b"\r\n");
        }
        self.painted.clear();
        self.stale = false;
        self.at = Cursor::default();
        self.out.extend_from_slice(b"\x1b[0m\x1b[?25h");
    }

    /// The next frames drawn are prompts: OSC 133 `A` on the first row, `B` after its
    /// leading prompt-styled run, `A;k=s` on rows after a hard line break. Until
    /// [`mark_command`](Painter::mark_command).
    pub(super) fn mark_prompt(&mut self) {
        self.prompt = true;
    }

    /// OSC 133 `C`: the input was accepted and the command's output starts here. Frames
    /// drawn after this carry no prompt marks.
    pub(super) fn mark_command(&mut self) {
        self.prompt = false;
        self.out.extend_from_slice(b"\x1b]133;C\x07");
    }

    /// OSC 133 `D`: the command ended, with its exit `status` when it has one.
    pub(super) fn mark_end(&mut self, status: Option<i32>) {
        match status {
            Some(status) => {
                let _ = write!(self.out, "\x1b]133;D;{status}\x07");
            }
            None => self.out.extend_from_slice(b"\x1b]133;D\x07"),
        }
    }

    /// Whether a region is on screen (painted, or estimated after a resize).
    fn live(&self) -> bool {
        !self.painted.lines.is_empty() || self.stale
    }

    fn differs(&self, row: usize) -> bool {
        self.painted.lines[row].soft != self.next.lines[row].soft
            || self.painted.bytes(row) != self.next.bytes(row)
    }

    /// Opens a synchronized block, or reopens the one the last stage closed.
    fn begin(&mut self) {
        if self.out.ends_with(END) {
            self.out.truncate(self.out.len() - END.len());
        } else {
            self.out.extend_from_slice(BEGIN);
        }
    }

    fn end(&mut self) {
        self.out.extend_from_slice(END);
    }

    /// Erases the region: the cursor ends at its top-left, nothing painted.
    fn erase(&mut self) {
        self.goto(Cursor::default());
        self.out.extend_from_slice(b"\x1b[J");
        self.painted.clear();
        self.stale = false;
    }

    fn vertical(&mut self, row: u16) {
        let _ = match row.cmp(&self.at.row) {
            Ordering::Less => write!(self.out, "\x1b[{}A", self.at.row - row),
            Ordering::Greater => write!(self.out, "\x1b[{}B", row - self.at.row),
            Ordering::Equal => Ok(()),
        };
        self.at.row = row;
    }

    fn goto(&mut self, to: Cursor) {
        self.vertical(to.row);
        if to.col != self.at.col {
            match to.col {
                0 => self.out.push(b'\r'),
                col => {
                    let _ = write!(self.out, "\x1b[{}G", col + 1);
                }
            }
            self.at.col = to.col;
        }
    }

    /// Rewrites painted row `i` in place.
    fn rewrite(&mut self, i: usize) {
        let row = u16::try_from(i).unwrap_or(u16::MAX);
        self.goto(Cursor { row, col: 0 });
        if self.painted.lines[i].width > self.next.lines[i].width {
            self.out.extend_from_slice(b"\x1b[K");
        }
        self.write(i);
    }

    /// Writes row `i`'s bytes at the cursor; the cursor ends after them, pending if full.
    fn write(&mut self, i: usize) {
        self.out.extend_from_slice(self.next.bytes(i));
        self.at.row = u16::try_from(i).unwrap_or(u16::MAX);
        self.at.col = self.next.lines[i].width.min(self.cols);
    }

    /// Moves to the start of the row after row `i`, creating it (scrolling at the bottom).
    fn break_after(&mut self, i: usize) {
        let row = u16::try_from(i).unwrap_or(u16::MAX);
        let pending = Cursor {
            row,
            col: self.cols,
        };
        let joins = self.next.lines[i].soft
            && self.at == pending
            && self
                .next
                .lines
                .get(i + 1)
                .is_some_and(|next| next.width > 0);
        if !joins {
            self.vertical(row);
            self.out.extend_from_slice(b"\r\n");
        }
        self.at = Cursor {
            row: row + 1,
            col: 0,
        };
    }
}

/// The SGR that sets exactly `style`'s attributes.
fn sgr(style: Style) -> &'static str {
    match style {
        Style::PROMPT | Style::MATCH => "\x1b[0;1m",
        Style::DIM | Style::PLACEHOLDER => "\x1b[0;2m",
        Style::ATOM => "\x1b[0;4m",
        Style::MENU_SEL => "\x1b[0;7m",
        _ => RESET,
    }
}

/// Appends `text` as terminal bytes: newlines become CR LF, tabs stay, other control
/// characters are shown as `^X` (DEL as `^?`) and C1 controls as U+FFFD. A CR before an LF
/// is dropped: the CR LF the LF becomes already returns the carriage.
fn escape_into(out: &mut Vec<u8>, text: &str) {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' => out.extend_from_slice(b"\r\n"),
            '\t' => out.push(b'\t'),
            '\x7f' => out.extend_from_slice(b"^?"),
            '\0'..='\x1f' => {
                out.push(b'^');
                out.push(b'@' + u8::try_from(c).unwrap_or(0));
            }
            '\u{80}'..='\u{9f}' => out.extend_from_slice("\u{fffd}".as_bytes()),
            _ => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;
    use crate::cli::term::edit::Editor;

    /// Takes the staged bytes as text.
    fn take(p: &mut Painter) -> String {
        String::from_utf8(std::mem::take(&mut p.out)).expect("staged output is UTF-8")
    }

    /// A frame of `(text, soft)` rows, each text one run in `Style::TEXT`.
    fn plain(rows: &[(&str, bool)], cursor: (u16, u16)) -> Frame {
        let mut frame = Frame::default();
        for &(text, soft) in rows {
            let row = frame.push_row();
            row.push(text, Style::TEXT);
            if soft {
                row.set_soft_wrapped();
            }
        }
        frame.set_cursor(cursor.0, cursor.1);
        frame
    }

    /// `> ` in the prompt style, then `draft`.
    fn prompted(draft: &str) -> Frame {
        let mut frame = Frame::default();
        let row = frame.push_row();
        row.push("> ", Style::PROMPT);
        row.push(draft, Style::TEXT);
        frame.set_cursor(0, 2 + u16::try_from(width(draft)).expect("small"));
        frame
    }

    #[test]
    fn first_paint_is_one_synchronized_write() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&prompted("hi"));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\x1b[0;1m> \x1b[0mhi\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn styles_reset_at_the_end_of_a_run_that_needs_it() {
        let mut p = Painter::new(40, Caps::ALL);
        let mut frame = Frame::default();
        let row = frame.push_row();
        row.push("a", Style::DIM);
        row.push("b", Style::MENU_SEL);
        row.push("c", Style::ATOM);
        frame.set_cursor(0, 3);
        p.draw(&frame);
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\x1b[0;2ma\x1b[0;7mb\x1b[0;4mc\x1b[0m\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn identical_redraw_stages_nothing() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&prompted("hi"));
        p.staged().clear();
        let capacity = p.staged().capacity();
        p.draw(&prompted("hi"));
        assert!(p.staged().is_empty(), "nothing staged");
        assert_eq!(p.staged().capacity(), capacity);
    }

    #[test]
    fn a_one_character_edit_rewrites_only_its_row() {
        let mut p = Painter::new(40, Caps::ALL);
        let two = plain(&[("keep", false), ("ab", false)], (1, 2));
        p.draw(&two);
        p.staged().clear();
        p.draw(&plain(&[("keep", false), ("ac", false)], (1, 2)));
        assert_eq!(take(&mut p), "\x1b[?2026h\x1b[?25l\rac\x1b[?25h\x1b[?2026l");
    }

    #[test]
    fn cursor_only_change_is_a_bare_move() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&plain(&[("abc", false)], (0, 3)));
        p.staged().clear();
        p.draw(&plain(&[("abc", false)], (0, 1)));
        assert_eq!(take(&mut p), "\x1b[2G");
        p.draw(&plain(&[("abc", false)], (0, 0)));
        assert_eq!(take(&mut p), "\r");
    }

    #[test]
    fn a_shorter_row_is_erased_to_its_end_first() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&plain(&[("abcdef", false)], (0, 6)));
        p.staged().clear();
        p.draw(&plain(&[("ab", false)], (0, 2)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[Kab\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn full_soft_wrapped_rows_wrap_by_themselves() {
        let mut p = Painter::new(4, Caps::ALL);
        p.draw(&plain(&[("abcd", true), ("ef", false)], (1, 2)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25labcdef\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn a_cursor_at_a_full_rows_end_pends_onto_an_explicit_next_row() {
        let mut p = Painter::new(4, Caps::ALL);
        p.draw(&plain(&[("abcd", true), ("", false)], (1, 0)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25labcd\r\n\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn a_wide_character_that_does_not_fit_starts_the_next_row() {
        let mut p = Painter::new(4, Caps::ALL);
        p.draw(&plain(&[("a日", true), ("本", false)], (1, 2)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25la日\r\n本\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn a_full_row_of_wide_characters_wraps_by_itself() {
        let mut p = Painter::new(4, Caps::ALL);
        p.draw(&plain(&[("日日", true), ("本", false)], (1, 2)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l日日本\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn growing_appends_rows_below_the_painted_ones() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&plain(&[("a", false)], (0, 1)));
        p.staged().clear();
        p.draw(&plain(&[("a", false), ("b", false)], (1, 1)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\nb\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn shrinking_erases_the_rows_below() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&plain(&[("a", false), ("b", false), ("c", false)], (2, 1)));
        p.staged().clear();
        p.draw(&plain(&[("a", false)], (0, 1)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\x1b[1A\r\x1b[J\x1b[1A\x1b[2G\x1b[?25h\x1b[?2026l"
        );
        // An empty frame erases everything.
        p.draw(&Frame::default());
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn print_erases_the_frame_and_the_next_draw_shares_its_block() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&prompted("hi"));
        p.staged().clear();
        p.print("log");
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[Jlog\r\n\x1b[?25h\x1b[?2026l"
        );
        p.draw(&prompted("hi"));
        p.staged().clear();

        p.print("log");
        p.draw(&prompted("hi"));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[Jlog\r\n\x1b[0;1m> \x1b[0mhi\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn print_without_a_frame_is_plain_lines() {
        let mut p = Painter::new(40, Caps::ALL);
        p.print("");
        assert_eq!(take(&mut p), "");
        p.print("hi");
        p.print("ho\n");
        assert_eq!(take(&mut p), "hi\r\nho\r\n");
    }

    #[test]
    fn print_escapes_control_characters_but_not_newline_or_tab() {
        let mut p = Painter::new(40, Caps::ALL);
        p.print("a\tb\nc\x1b[31m\r\x7f\u{85}\u{e9}");
        assert_eq!(take(&mut p), "a\tb\r\nc^[[31m^M^?\u{fffd}\u{e9}\r\n");
    }

    #[test]
    fn control_characters_never_reach_the_terminal_from_a_row() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&plain(&[("a\x1b[2Jb", false)], (0, 0)));
        assert!(take(&mut p).contains("a^[[2Jb"));
    }

    #[test]
    fn resize_erases_from_the_estimated_top_and_repaints() {
        let mut p = Painter::new(10, Caps::ALL);
        p.draw(&plain(&[("abcdefghij", true), ("kl", false)], (1, 2)));
        p.staged().clear();
        // 12 columns of one line become three rows of 5; the cursor is on the third.
        p.resize(5);
        assert_eq!(take(&mut p), "");
        p.draw(&plain(
            &[("abcde", true), ("fghij", true), ("kl", false)],
            (2, 2),
        ));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\x1b[2A\r\x1b[J\
             abcdefghijkl\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn resize_wider_counts_rows_back_down() {
        let mut p = Painter::new(5, Caps::ALL);
        p.draw(&plain(
            &[
                ("abcde", true),
                ("fghij", true),
                ("kl", false),
                ("m", false),
            ],
            (3, 1),
        ));
        p.staged().clear();
        // One line of 12 columns fits two rows of 10, then `m`: the cursor is on row 2.
        p.resize(10);
        p.draw(&plain(
            &[("abcdefghij", true), ("kl", false), ("m", false)],
            (2, 1),
        ));
        assert!(take(&mut p).starts_with("\x1b[?2026h\x1b[?25l\x1b[2A\r\x1b[J"));
    }

    #[test]
    fn resize_with_the_cursor_on_the_first_row_still_erases() {
        let mut p = Painter::new(10, Caps::ALL);
        p.draw(&prompted("hi"));
        p.staged().clear();
        p.resize(8);
        p.draw(&prompted("hi"));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\x1b[0;1m> \x1b[0mhi\x1b[?25h\x1b[?2026l"
        );
        // Shrinking with the cursor at column 0 of a long row.
        let mut p = Painter::new(10, Caps::ALL);
        p.draw(&plain(&[("abcdefgh", false)], (0, 0)));
        p.staged().clear();
        p.resize(4);
        p.draw(&plain(&[("abc", false)], (0, 3)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[Jabc\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn print_after_resize_erases_the_forgotten_region() {
        let mut p = Painter::new(10, Caps::ALL);
        p.draw(&prompted("hi"));
        p.staged().clear();
        p.resize(8);
        p.print("log");
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[Jlog\r\n\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn escaped_controls_count_their_visible_width() {
        let mut p = Painter::new(10, Caps::ALL);
        p.draw(&plain(&[("a\x1b", false)], (0, 3)));
        assert_eq!(p.painted.lines[0].width, 3);
    }

    #[test]
    fn a_cr_before_a_lf_is_not_shown() {
        let mut p = Painter::new(10, Caps::ALL);
        p.print("a\r\nb\rc");
        assert_eq!(take(&mut p), "a\r\nb^Mc\r\n");
    }

    #[test]
    fn same_width_resize_changes_nothing() {
        let mut p = Painter::new(10, Caps::ALL);
        p.draw(&prompted("x"));
        p.staged().clear();
        p.resize(10);
        p.draw(&prompted("x"));
        assert_eq!(take(&mut p), "");
    }

    #[test]
    fn finish_moves_below_the_frame_and_resets() {
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&plain(&[("a", false), ("b", false), ("c", false)], (0, 1)));
        p.staged().clear();
        p.finish();
        assert_eq!(take(&mut p), "\x1b[2B\r\n\x1b[0m\x1b[?25h");
        // Nothing is painted afterwards: a draw starts a region on the fresh line.
        p.draw(&plain(&[("z", false)], (0, 1)));
        assert_eq!(take(&mut p), "\x1b[?2026h\x1b[?25lz\x1b[?25h\x1b[?2026l");
    }

    #[test]
    fn finish_with_nothing_painted_only_resets() {
        let mut p = Painter::new(40, Caps::ALL);
        p.finish();
        assert_eq!(take(&mut p), "\x1b[0m\x1b[?25h");
    }

    #[test]
    fn osc_133_marks_prompt_rows_and_the_turn_boundary() {
        let mut p = Painter::new(40, Caps::ALL);
        p.mark_prompt();
        let mut frame = Frame::default();
        let row = frame.push_row();
        row.push("> ", Style::PROMPT);
        row.push("ab", Style::TEXT);
        frame.push_row().push("cd", Style::TEXT);
        let soft = frame.push_row();
        soft.push("ef", Style::TEXT);
        soft.set_soft_wrapped();
        frame.push_row().push("gh", Style::TEXT);
        frame.set_cursor(1, 2);
        p.draw(&frame);
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\
             \x1b]133;A;cl=w\x07\x1b[0;1m> \x1b[0m\x1b]133;B\x07ab\r\n\
             \x1b]133;A;k=s\x07\x1b]133;B\x07cd\r\n\
             \x1b]133;A;k=s\x07\x1b]133;B\x07ef\r\n\
             gh\x1b[2A\x1b[?25h\x1b[?2026l"
        );
        p.finish();
        p.staged().clear();
        p.mark_command();
        assert_eq!(take(&mut p), "\x1b]133;C\x07");
        p.mark_end(Some(130));
        assert_eq!(take(&mut p), "\x1b]133;D;130\x07");
        p.mark_end(None);
        assert_eq!(take(&mut p), "\x1b]133;D\x07");
        // After `C` frames are plain again.
        p.draw(&prompted("x"));
        assert!(!take(&mut p).contains("133;A"));
    }

    #[test]
    fn an_all_prompt_row_closes_the_prompt_mark_at_its_end() {
        let mut p = Painter::new(40, Caps::ALL);
        p.mark_prompt();
        let mut frame = Frame::default();
        frame.push_row().push("> ", Style::PROMPT);
        frame.set_cursor(0, 2);
        p.draw(&frame);
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\x1b]133;A;cl=w\x07\x1b[0;1m> \x1b[0m\x1b]133;B\x07\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn the_editors_frames_paint_and_repaint() {
        let mut editor = Editor::new();
        editor.set_prompt("> ");
        let mut frame = Frame::default();
        editor.render(NonZeroU16::new(40).expect("nonzero"), &mut frame);
        let mut p = Painter::new(40, Caps::ALL);
        p.draw(&frame);
        let painted = take(&mut p);
        assert!(painted.starts_with("\x1b[?2026h") && painted.ends_with("\x1b[?2026l"));
        p.print("done");
        assert!(take(&mut p).ends_with("done\r\n\x1b[?25h\x1b[?2026l"));
    }

    /// A terminal as far as the painter drives it: printing with soft wrap (pending wrap
    /// at the margin; a wide character that does not fit wraps first), CR, LF, CUU, CUD,
    /// CHA, EL, ED; SGR, OSC and DEC modes are ignored. Moving above `floor` is a bug.
    struct Screen {
        w: usize,
        cells: Vec<Vec<char>>,
        row: usize,
        col: usize,
        wrap: bool,
        floor: usize,
        above: bool,
    }

    impl Screen {
        fn new(w: usize) -> Self {
            Self {
                w,
                cells: vec![Vec::new()],
                row: 0,
                col: 0,
                wrap: false,
                floor: 0,
                above: false,
            }
        }

        fn row_mut(&mut self) -> &mut Vec<char> {
            while self.cells.len() <= self.row {
                self.cells.push(Vec::new());
            }
            &mut self.cells[self.row]
        }

        fn put(&mut self, c: char) {
            let cw = width(c.encode_utf8(&mut [0; 4]));
            if cw == 0 {
                return;
            }
            if self.wrap || self.col + cw > self.w {
                (self.row, self.col, self.wrap) = (self.row + 1, 0, false);
            }
            let (col, w) = (self.col, self.w);
            let row = self.row_mut();
            if row.len() < col + cw {
                row.resize(col + cw, ' ');
            }
            row[col] = c;
            if cw == 2 {
                row[col + 1] = '\0';
            }
            self.col += cw;
            if self.col >= w {
                (self.col, self.wrap) = (w - 1, true);
            }
        }

        fn feed(&mut self, bytes: &str) {
            let mut it = bytes.chars();
            while let Some(c) = it.next() {
                match c {
                    '\r' => (self.col, self.wrap) = (0, false),
                    '\n' => (self.row, self.wrap) = (self.row + 1, false),
                    '\x1b' => match it.next() {
                        Some('[') => {
                            let mut params = String::new();
                            let fin = loop {
                                match it.next() {
                                    Some(c @ '\x40'..='\x7e') => break c,
                                    Some(c) => params.push(c),
                                    None => return,
                                }
                            };
                            let n = params.parse::<usize>().unwrap_or(1);
                            match fin {
                                'A' => {
                                    self.above |= n > self.row - self.floor;
                                    self.row = self.row.saturating_sub(n);
                                    self.wrap = false;
                                }
                                'B' => (self.row, self.wrap) = (self.row + n, false),
                                'G' => (self.col, self.wrap) = ((n - 1).min(self.w - 1), false),
                                'K' => {
                                    let col = self.col;
                                    self.row_mut().truncate(col);
                                }
                                'J' => {
                                    let col = self.col;
                                    self.row_mut().truncate(col);
                                    self.cells.truncate(self.row + 1);
                                }
                                _ => {}
                            }
                        }
                        Some(']') => {
                            for c in it.by_ref() {
                                if c == '\x07' {
                                    break;
                                }
                            }
                        }
                        _ => {}
                    },
                    c => self.put(c),
                }
            }
        }

        /// The painted region's rows, without the wide-character placeholders and trailing
        /// blanks.
        fn region(&self) -> Vec<String> {
            self.cells
                .get(self.floor..)
                .unwrap_or_default()
                .iter()
                .map(|row| {
                    let text: String = row.iter().filter(|&&c| c != '\0').collect();
                    text.trim_end().to_owned()
                })
                .collect()
        }
    }

    /// Random frames, prints and finishes replayed through the painter into [`Screen`]:
    /// after every draw the terminal shows exactly the frame's rows with the cursor where
    /// the frame wants it, and nothing ever moves above the region. Covers soft wrap,
    /// wide characters, shrinking, growing and pending wrap.
    #[test]
    fn draws_match_a_terminal_model() {
        const PIECES: &[&str] = &["a", "bc", " ", "日", "x", "yz"];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for session in 0..if cfg!(miri) { 4 } else { 300 } {
            let cols = 2 + rand(8);
            let mut p = Painter::new(u16::try_from(cols).expect("small"), Caps::ALL);
            let mut screen = Screen::new(cols);
            for step in 0..30 {
                match rand(10) {
                    0 => {
                        p.print(&format!("log{step}"));
                        screen.feed(&take(&mut p));
                        screen.floor = screen.row;
                        continue;
                    }
                    1 => {
                        p.finish();
                        screen.feed(&take(&mut p));
                        screen.floor = screen.row;
                        continue;
                    }
                    _ => {}
                }
                let mut frame = Frame::default();
                for _ in 0..rand(5) {
                    let target = rand(cols + 1);
                    let (mut text, mut used) = (String::new(), 0);
                    for _ in 0..8 {
                        let piece = PIECES[rand(PIECES.len())];
                        if used + width(piece) <= target {
                            text.push_str(piece);
                            used += width(piece);
                        }
                    }
                    let row = frame.push_row();
                    row.push(&text, Style::TEXT);
                    if rand(2) == 0 {
                        row.set_soft_wrapped();
                    }
                }
                let rows = frame.rows().len();
                let want = (rand(rows.max(1)), rand(cols));
                frame.set_cursor(
                    u16::try_from(want.0).expect("small"),
                    u16::try_from(want.1).expect("small"),
                );
                let expected: Vec<String> = frame
                    .rows()
                    .map(|r| {
                        r.runs()
                            .map(|(t, _)| t)
                            .collect::<String>()
                            .trim_end()
                            .to_owned()
                    })
                    .collect();
                p.draw(&frame);
                screen.feed(&take(&mut p));
                let ctx = format!("session {session} step {step}, width {cols}: {expected:?}");
                assert!(!screen.above, "above the region: {ctx}");
                let (mut region, mut expected) = (screen.region(), expected);
                for rows in [&mut region, &mut expected] {
                    while rows.last().is_some_and(String::is_empty) {
                        rows.pop();
                    }
                }
                assert_eq!(region, expected, "rows: {ctx}");
                if rows > 0 {
                    assert_eq!(
                        (screen.row - screen.floor, screen.col),
                        want,
                        "cursor: {ctx}"
                    );
                }
            }
        }
    }
}
