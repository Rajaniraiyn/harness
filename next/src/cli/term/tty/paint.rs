//! The paint diff: a [`Frame`] against the one on screen, as VT bytes.
//!
//! [`Painter`] owns no I/O. It appends to a caller-owned byte buffer ([`Painter::staged`])
//! that `Term::poll_flush` writes with one call, so every draw, print and mark staged
//! between two flushes reaches the terminal together. Each paint is wrapped in synchronized
//! output (`CSI ? 2026 h` / `l`, when the terminal shows it); adjacent blocks merge into one.
//!
//! # The model
//!
//! The painter tracks the *region*: the rows of the live frame, whose top is where the
//! terminal cursor stood when the frame was first painted, and where inside it the cursor
//! is now. Rows are screen rows, already wrapped by the editor, so a frame row is never
//! wider than the terminal. A row is rewritten when its bytes differ from the painted
//! row's; the rows below a shrunken frame are erased; drawing the painted frame again
//! stages nothing. A frame taller than the viewport is clipped to a window of rows that
//! holds the caret.
//!
//! # Open lines
//!
//! [`Painter::print`] adds no line end: a model's tokens arrive mid-line. The line it
//! leaves *open* stays open. The region is painted on the rows below it; the next print
//! erases the region, goes back up to the end of the open line (its column is tracked across
//! the line's wraps) and continues it. [`Painter::finish`] ends it.
//!
//! # Pending wrap
//!
//! A row that fills the last column leaves the terminal's cursor *pending*: the next
//! printable character goes on the next row, any cursor motion cancels. The painter keeps
//! that state (`Cursor::col == cols`) and uses it in two places. A soft-wrapped full row
//! followed by a non-empty row is left to wrap by itself, so the host knows the two are one
//! line (copy and reflow keep them joined); every other break is an explicit `CR LF`. And a
//! caret "after the last cell of a full row" ([`Frame::cursor`] with `col == cols`), like
//! the end of an open line that fills its row, is placed the way a terminal gets there: go to
//! the last cell and write it again, with its own style. A wide last cell is written again
//! whole, from its first column.
//!
//! # Marks
//!
//! OSC 133 semantic marks, only on the draft (the rows before [`Frame::draft_rows`]; menu
//! rows carry none) and only when the terminal shows them: [`Painter::mark_prompt`] makes the
//! live frame's first row a prompt (`A`, then `B` after its leading prompt-styled run) and
//! each draft row after a hard line break a continuation prompt (`A;k=s`);
//! [`Painter::mark_command`] stages `C` (input accepted, output starts) and
//! [`Painter::mark_end`] stages `D` with the exit status at the turn boundary.

use std::{cmp::Ordering, io::Write, ops::Range};

use crate::cli::term::edit::{Frame, Row, Style, graphemes, width};

/// Hides the cursor; the start of every paint.
const HIDE: &[u8] = b"\x1b[?25l";
/// Shows the cursor; the end of every paint.
const SHOW: &[u8] = b"\x1b[?25h";
/// Opens a synchronized update and hides the cursor.
const BEGIN_SYNC: &[u8] = b"\x1b[?2026h\x1b[?25l";
/// Shows the cursor and closes the synchronized update.
const END_SYNC: &[u8] = b"\x1b[?25h\x1b[?2026l";
const RESET: &str = "\x1b[0m";
/// Tab stops are every eight columns.
const TAB: u16 = 8;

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
#[derive(Clone, Debug, PartialEq, Eq)]
struct Line {
    /// End offset of the row's bytes in [`Shape::image`].
    end: usize,
    /// Display columns the row's text covers.
    width: u16,
    /// The row ends because the line wrapped.
    soft: bool,
    /// The row's last cell: where its bytes are in [`Shape::image`], the column it starts
    /// at and its style. What puts the cursor in the pending column.
    cell: Range<usize>,
    cell_col: u16,
    cell_style: Style,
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
    fn push(&mut self, row: &Row, mark: Mark, caps: Caps) {
        let out = &mut self.image;
        let start = out.len();
        match mark {
            Mark::None => {}
            Mark::Prompt => out.extend_from_slice(b"\x1b]133;A;cl=w\x07"),
            Mark::Continuation => out.extend_from_slice(b"\x1b]133;A;k=s\x07"),
        }
        let mut open = mark != Mark::None;
        let mut current = RESET;
        let mut columns = 0;
        let (mut cell, mut cell_col, mut cell_style) = (start..start, 0, Style::TEXT);
        for (text, style) in row.runs() {
            let want = sgr(style, caps);
            if want != current {
                out.extend_from_slice(want.as_bytes());
                current = want;
            }
            if open && style != Style::PROMPT {
                out.extend_from_slice(b"\x1b]133;B\x07");
                open = false;
            }
            let from = out.len();
            escape_into(out, text);
            let run = std::str::from_utf8(&out[from..]).unwrap_or_default();
            if let Some(last) = graphemes(run).last() {
                let before = columns + width(&run[..run.len() - last.len()]);
                cell = out.len() - last.len()..out.len();
                cell_col = u16::try_from(before).unwrap_or(u16::MAX);
                cell_style = style;
            }
            columns += width(run);
        }
        if current != RESET {
            out.extend_from_slice(RESET.as_bytes());
        }
        if open {
            out.extend_from_slice(b"\x1b]133;B\x07");
        }
        self.lines.push(Line {
            end: out.len(),
            width: u16::try_from(columns).unwrap_or(u16::MAX),
            soft: row.soft_wrapped(),
            cell,
            cell_col,
            cell_style,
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
    #[cfg(test)]
    pub(super) const ALL: Self = Self {
        marks: true,
        sync: true,
        color: true,
    };
}

/// The line [`Painter::print`] left unterminated, and where its end is.
#[derive(Clone, Debug, Default)]
struct Open {
    /// The cursor's column on the line's last row; `cols` is the pending column.
    col: u16,
    /// Display columns of the whole line: where a resize puts its end.
    total: usize,
    /// The last cell written, to write it again where the line ends pending.
    tail: String,
}

impl Open {
    /// Moves the end over `text`, as the terminal shows it on a screen `cols` wide: the
    /// escaped bytes the painter emitted, without a line end.
    ///
    /// The last cell of what came before may still grow: a variation selector or a joiner in
    /// `text` can join it into one wider cluster. So that cell is taken back and measured
    /// again together with `text`, which makes the end the same however a stream is cut
    /// into prints.
    fn advance(&mut self, text: &str, cols: u16) {
        let joined;
        let text = if self.tail.is_empty() {
            text
        } else {
            let back = u16::try_from(width(&self.tail)).unwrap_or(u16::MAX);
            self.col = self.col.saturating_sub(back);
            self.total = self.total.saturating_sub(usize::from(back));
            joined = [std::mem::take(&mut self.tail).as_str(), text].concat();
            &joined
        };
        for cell in graphemes(text) {
            if cell == "\t" {
                // A tab never wraps; it also cancels a pending wrap.
                self.col = (self.col / TAB * TAB + TAB).min(cols - 1);
                self.total += usize::from(TAB);
                self.tail.clear();
                continue;
            }
            let w = u16::try_from(width(cell)).unwrap_or(u16::MAX);
            if w == 0 {
                self.tail.push_str(cell);
                continue;
            }
            if self.col.saturating_add(w) > cols {
                self.col = 0;
            }
            self.col = self.col.saturating_add(w).min(cols);
            self.total += usize::from(w);
            self.tail.clear();
            self.tail.push_str(cell);
        }
    }
}

/// The live frame on screen and the VT bytes staged to change it.
///
/// Committed output ([`print`](Painter::print)) goes above the live frame and is never
/// repainted. All buffers are reused between draws: a steady-state draw allocates nothing.
/// A frame taller than the viewport cannot be diffed (rows scrolled off are out of reach):
/// [`draw`](Painter::draw) shows a window of it.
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
    /// The frame row the window of a clipped frame starts at.
    top: usize,
    prompt: bool,
    /// The line the last print left open; the region is painted on the row below it.
    open: Option<Open>,
    /// A region is on screen but its rows are forgotten (after a resize): the next draw or
    /// print erases it first.
    stale: bool,
    /// The last print ended in a CR that is not staged yet: the next print decides whether
    /// it was half of a CR LF.
    cr: bool,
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
            top: 0,
            prompt: false,
            open: None,
            stale: false,
            cr: false,
        }
    }

    /// The `(columns, rows)` the painter lays out for.
    pub(super) fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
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
    /// (soft-wrapped full rows reflow as one line, other rows by themselves; an open line
    /// as one line) and forgets the painted rows: the next [`draw`](Painter::draw) erases
    /// from the estimated top of the region and paints the frame again. Call it before
    /// drawing a frame laid out for the new width.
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
        if let Some(open) = &mut self.open {
            open.col = match open.total % new {
                0 => cols,
                rest => u16::try_from(rest).unwrap_or(cols),
            };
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
    /// The text goes out as given: no line end is added, so a line left unterminated stays
    /// open and the next print continues it (the frame is drawn on the rows below it).
    /// Control characters other than `\n` and `\t` are shown visibly (`^X` for C0 and DEL,
    /// U+FFFD for C1). The live frame is erased; [`draw`](Painter::draw) shows it again, in
    /// the same synchronized block.
    pub(super) fn print(&mut self, text: &str) {
        self.print_styled(text, None);
    }

    /// [`print`](Painter::print) in `style`, reset after the text, for the host's secondary
    /// output (a tool's, the model's reasoning).
    pub(super) fn print_dim(&mut self, text: &str) {
        self.print_styled(text, Some(Style::DIM));
    }

    fn print_styled(&mut self, text: &str, style: Option<Style>) {
        // A CR that ended the last print waits for what follows: before an LF it is half of
        // a line end.
        let joined;
        let mut text = text;
        if self.cr {
            self.cr = false;
            joined = format!("\r{text}");
            text = &joined;
        }
        if let Some(rest) = text.strip_suffix('\r') {
            self.cr = true;
            text = rest;
        }
        if text.is_empty() {
            return;
        }
        let live = self.live();
        if live {
            self.begin();
            self.erase();
        }
        if let Some(style) = style {
            self.out.extend_from_slice(sgr(style, self.caps).as_bytes());
        }
        let from = self.out.len();
        escape_into(&mut self.out, text);
        let staged = std::str::from_utf8(&self.out[from..]).unwrap_or_default();
        let mut open = self.open.take().unwrap_or_default();
        let mut lines = staged.split('\n');
        open.advance(
            lines.next().unwrap_or_default().trim_end_matches('\r'),
            self.cols,
        );
        for line in lines {
            open = Open::default();
            open.advance(line.trim_end_matches('\r'), self.cols);
        }
        self.open = (open.total > 0).then_some(open);
        if style.is_some() {
            self.out.extend_from_slice(RESET.as_bytes());
        }
        if live {
            self.end();
        }
    }

    /// Stages what turns the painted frame into `frame`.
    ///
    /// Changed rows are rewritten (an erase to the row's end first when it got shorter),
    /// rows below a shorter frame are erased, new rows are appended, and the cursor ends
    /// at [`Frame::cursor`], clamped into the frame. A frame taller than the viewport
    /// ([`set_rows`](Painter::set_rows)) shows a window of the viewport's height that holds
    /// the caret, and keeps it where it is while the caret moves inside it. Stages nothing
    /// when `frame` is what is painted.
    pub(super) fn draw(&mut self, frame: &Frame) {
        let total = frame.rows().len();
        let (caret_row, caret_col) = frame.cursor();
        let caret = caret_row.min(total.saturating_sub(1));
        let rows = self.viewport();
        self.top = window(self.top, caret, rows, total);
        self.next.clear();
        let marks = self.prompt && self.caps.marks;
        let draft = frame.draft_rows();
        let mut soft = self
            .top
            .checked_sub(1)
            .and_then(|above| frame.rows().nth(above))
            .is_some_and(Row::soft_wrapped);
        for (i, row) in frame.rows().enumerate().skip(self.top).take(rows) {
            let mark = if !marks || i >= draft {
                Mark::None
            } else if i == 0 {
                Mark::Prompt
            } else if soft {
                Mark::None
            } else {
                Mark::Continuation
            };
            self.next.push(row, mark, self.caps);
            soft = row.soft_wrapped();
        }
        let (old, new) = (self.painted.lines.len(), self.next.lines.len());
        let target = match self.next.lines.get(caret - self.top) {
            None => Cursor::default(),
            Some(line) => Cursor {
                row: u16::try_from(caret - self.top).unwrap_or(u16::MAX),
                col: if caret_col >= self.cols && line.width >= self.cols {
                    self.cols
                } else {
                    caret_col.min(self.cols - 1)
                },
            },
        };
        let stale = self.stale;
        if !stale && old == new && (0..new).all(|i| !self.differs(i)) {
            self.goto(target);
            return;
        }
        self.begin();
        if stale || new == 0 {
            self.erase();
        }
        let old = self.painted.lines.len();
        for i in 0..old.min(new) {
            if self.differs(i) {
                self.rewrite(i);
            }
        }
        for i in old..new {
            if i > 0 {
                self.break_after(i - 1);
            } else if self.open.is_some() {
                // The region starts on the row below the open line.
                self.out.extend_from_slice(b"\r\n");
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

    /// Leaves the frame in place, the cursor on a fresh line below it (below an open line
    /// too), attributes reset and the cursor shown. The next draw paints a new region there.
    pub(super) fn finish(&mut self) {
        if let Some(last) = self.painted.lines.len().checked_sub(1) {
            self.vertical(u16::try_from(last).unwrap_or(u16::MAX));
            self.out.extend_from_slice(b"\r\n");
        } else if self.open.is_some() {
            self.out.extend_from_slice(b"\r\n");
        }
        self.painted.clear();
        self.stale = false;
        self.open = None;
        // A CR held back is dropped: the line end written above is the other half.
        self.cr = false;
        self.top = 0;
        self.at = Cursor::default();
        self.out.extend_from_slice(b"\x1b[0m");
        self.out.extend_from_slice(SHOW);
    }

    /// The next frames drawn are prompts: OSC 133 `A` on the first row, `B` after its
    /// leading prompt-styled run, `A;k=s` on draft rows after a hard line break. Until
    /// [`mark_command`](Painter::mark_command). Nothing is marked on a terminal without
    /// marks.
    pub(super) fn mark_prompt(&mut self) {
        self.prompt = true;
    }

    /// OSC 133 `C`: the input was accepted and the command's output starts here. Frames
    /// drawn after this carry no prompt marks.
    pub(super) fn mark_command(&mut self) {
        self.prompt = false;
        if self.caps.marks {
            self.out.extend_from_slice(b"\x1b]133;C\x07");
        }
    }

    /// OSC 133 `D`: the command ended, with its exit `status` when it has one.
    pub(super) fn mark_end(&mut self, status: Option<i32>) {
        match status {
            _ if !self.caps.marks => {}
            Some(status) => {
                let _ = write!(self.out, "\x1b]133;D;{status}\x07");
            }
            None => self.out.extend_from_slice(b"\x1b]133;D\x07"),
        }
    }

    /// The rows a frame may take: the viewport, less the row of an open line, which must stay
    /// on screen above the frame for the next print to continue it.
    fn viewport(&self) -> usize {
        let rows = usize::from(self.rows);
        if self.open.is_some() {
            rows.saturating_sub(1).max(1)
        } else {
            rows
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

    /// Opens a synchronized block (or just hides the cursor), or reopens the block the last
    /// stage closed.
    fn begin(&mut self) {
        if !self.caps.sync {
            self.out.extend_from_slice(HIDE);
        } else if self.out.ends_with(END_SYNC) {
            self.out.truncate(self.out.len() - END_SYNC.len());
        } else {
            self.out.extend_from_slice(BEGIN_SYNC);
        }
    }

    fn end(&mut self) {
        let end = if self.caps.sync { END_SYNC } else { SHOW };
        self.out.extend_from_slice(end);
    }

    /// Erases the region and puts the cursor where painting starts: the top-left of the
    /// region, or the end of the open line above it. Nothing is painted afterwards.
    fn erase(&mut self) {
        self.goto(Cursor::default());
        self.out.extend_from_slice(b"\x1b[J");
        self.painted.clear();
        self.stale = false;
        if let Some(open) = &self.open {
            self.out.extend_from_slice(b"\x1b[A");
            match open.col {
                col if col >= self.cols => {
                    let start = self
                        .cols
                        .saturating_sub(u16::try_from(width(&open.tail)).unwrap_or(1));
                    let _ = write!(self.out, "\x1b[{}G{}", start + 1, open.tail);
                }
                0 => self.out.push(b'\r'),
                col => {
                    let _ = write!(self.out, "\x1b[{}G", col + 1);
                }
            }
        }
    }

    fn vertical(&mut self, row: u16) {
        let _ = match row.cmp(&self.at.row) {
            Ordering::Less => write!(self.out, "\x1b[{}A", self.at.row - row),
            Ordering::Greater => write!(self.out, "\x1b[{}B", row - self.at.row),
            Ordering::Equal => return,
        };
        self.at.row = row;
        // Moving cancels a pending wrap: the cursor is on the last column.
        self.at.col = self.at.col.min(self.cols - 1);
    }

    /// Moves to `to`; the pending column writes the row's last cell again.
    fn goto(&mut self, to: Cursor) {
        self.vertical(to.row);
        if to.col == self.at.col {
            return;
        }
        if to.col >= self.cols {
            let line = &self.next.lines[usize::from(to.row)];
            let _ = write!(self.out, "\x1b[{}G", line.cell_col + 1);
            let style = sgr(line.cell_style, self.caps);
            let styled = style != RESET;
            if styled {
                self.out.extend_from_slice(style.as_bytes());
            }
            self.out
                .extend_from_slice(&self.next.image[line.cell.clone()]);
            if styled {
                self.out.extend_from_slice(RESET.as_bytes());
            }
        } else if to.col == 0 {
            self.out.push(b'\r');
        } else {
            let _ = write!(self.out, "\x1b[{}G", to.col + 1);
        }
        self.at.col = to.col;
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

/// Where the window of `rows` rows over a frame of `total` rows starts, given where it
/// started (`top`) and the caret's row: where it was, unless the caret left it.
fn window(top: usize, caret: usize, rows: usize, total: usize) -> usize {
    let top = top.min(total.saturating_sub(rows));
    if caret < top {
        caret
    } else if caret >= top + rows {
        caret + 1 - rows
    } else {
        top
    }
}

/// The SGR that sets exactly `style`'s attributes, with its color or without. A style the
/// table does not know is plain text.
fn sgr(style: Style, caps: Caps) -> &'static str {
    let (colored, plain) = match style {
        Style::PROMPT => ("\x1b[0;1m", "\x1b[0;1m"),
        Style::MATCH => ("\x1b[0;1;36m", "\x1b[0;1m"),
        Style::DIM | Style::PLACEHOLDER => ("\x1b[0;2m", "\x1b[0;2m"),
        Style::ATOM => ("\x1b[0;4m", "\x1b[0;4m"),
        Style::MENU_SEL | Style::SELECTION => ("\x1b[0;7m", "\x1b[0;7m"),
        _ => (RESET, RESET),
    };
    if caps.color { colored } else { plain }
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
    fn plain(rows: &[(&str, bool)], cursor: (usize, u16)) -> Frame {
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
    fn the_size_is_what_the_painter_was_told() {
        let mut p = Painter::new(40, Caps::ALL);
        p.set_rows(10);
        assert_eq!(p.size(), (40, 10));
        p.resize(60);
        p.set_rows(0);
        assert_eq!(p.size(), (60, 1), "never zero");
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
    fn dim_print_resets_before_the_frame_returns() {
        let mut p = Painter::new(40, Caps::ALL);
        p.print_dim("a\nb");
        assert_eq!(take(&mut p), "\x1b[0;2ma\r\nb\x1b[0m");
        p.print("c");
        assert_eq!(
            take(&mut p),
            "c",
            "an open dim line continues in the plain style"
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
        p.print("log\n");
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[Jlog\r\n\x1b[?25h\x1b[?2026l"
        );
        p.draw(&prompted("hi"));
        p.staged().clear();

        p.print("log\n");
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
        assert_eq!(take(&mut p), "hiho\r\n");
    }

    #[test]
    fn print_escapes_control_characters_but_not_newline_or_tab() {
        let mut p = Painter::new(40, Caps::ALL);
        p.print("a\tb\nc\x1b[31m\r\x7f\u{85}\u{e9}");
        assert_eq!(take(&mut p), "a\tb\r\nc^[[31m^M^?\u{fffd}\u{e9}");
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
        p.print("log\n");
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
        assert_eq!(take(&mut p), "a\r\nb^Mc");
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
        assert!(take(&mut p).ends_with("done\x1b[?25h\x1b[?2026l"));
    }

    /// `rows` without the empty rows at the end.
    fn trim(mut rows: Vec<String>) -> Vec<String> {
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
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
        /// The first row of the painted region.
        base: usize,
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
                base: 0,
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

        /// The rows from `from` down, without the wide-character placeholders and trailing
        /// blanks.
        fn text(&self, from: usize) -> Vec<String> {
            self.cells
                .get(from..)
                .unwrap_or_default()
                .iter()
                .map(|row| {
                    let text: String = row.iter().filter(|&&c| c != '\0').collect();
                    text.trim_end().to_owned()
                })
                .collect()
        }
    }

    const PIECES: &[&str] = &["a", "bc", " ", "日", "x", "yz"];

    /// Up to four rows of random text no wider than `cols`, hard or soft wrapped.
    fn random_rows(rand: &mut impl FnMut(usize) -> usize, cols: usize) -> Frame {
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
        frame
    }

    /// Up to four random pieces, now and then followed by a line end.
    fn random_text(rand: &mut impl FnMut(usize) -> usize) -> String {
        let mut text = String::new();
        for _ in 0..=rand(4) {
            text.push_str(PIECES[rand(PIECES.len())]);
            if rand(4) == 0 {
                text.push('\n');
            }
        }
        text
    }

    /// Random frames, prints and finishes replayed through the painter into [`Screen`]:
    /// after every draw the terminal shows exactly the frame's rows with the cursor where
    /// the frame wants it (pending after a full row's last cell when it asks), and nothing
    /// ever moves above the region. After every print the terminal shows what the same
    /// prints show with no frame ever drawn, the cursor at the end of the open line.
    /// Covers soft wrap, wide characters, shrinking, growing, pending wrap and open lines.
    #[test]
    fn draws_match_a_terminal_model() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for session in 0..if cfg!(miri) { 4 } else { 300 } {
            let cols = 2 + rand(8);
            let narrow = u16::try_from(cols).expect("small");
            let mut p = Painter::new(narrow, Caps::ALL);
            let mut screen = Screen::new(cols);
            // The prints alone, on a terminal that never sees a frame.
            let (mut alone, mut reference) = (Painter::new(narrow, Caps::ALL), Screen::new(cols));
            let (mut origin, mut open) = (0, false);
            for step in 0..30 {
                let ctx = format!("session {session} step {step}, width {cols}");
                match rand(10) {
                    0 | 1 => {
                        let text = random_text(&mut rand);
                        p.print(&text);
                        screen.feed(&take(&mut p));
                        alone.print(&text);
                        reference.feed(&take(&mut alone));
                        open = !text.ends_with('\n');
                        screen.floor = screen.row;
                        screen.base = screen.row + usize::from(open);
                        assert!(!screen.above, "above the region: {ctx}");
                        assert_eq!(
                            (screen.row - origin, screen.col, screen.wrap),
                            (reference.row, reference.col, reference.wrap),
                            "open line end: {ctx}"
                        );
                        assert_eq!(
                            trim(screen.text(origin)),
                            trim(reference.text(0)),
                            "committed text: {ctx}"
                        );
                        continue;
                    }
                    2 => {
                        p.finish();
                        screen.feed(&take(&mut p));
                        screen.floor = screen.row;
                        screen.base = screen.row;
                        (origin, open) = (screen.row, false);
                        (alone, reference) = (Painter::new(narrow, Caps::ALL), Screen::new(cols));
                        continue;
                    }
                    _ => {}
                }
                let mut frame = random_rows(&mut rand, cols);
                let widths: Vec<usize> = frame
                    .rows()
                    .map(|r| r.runs().map(|(t, _)| width(t)).sum())
                    .collect();
                let mut want = (rand(widths.len().max(1)), rand(cols));
                if widths.get(want.0) == Some(&cols) && rand(2) == 0 {
                    want.1 = cols;
                }
                frame.set_cursor(want.0, u16::try_from(want.1).expect("small"));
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
                let ctx = format!("{ctx}: {expected:?}");
                assert!(!screen.above, "above the region: {ctx}");
                let (mut region, mut expected) = (screen.text(screen.base), expected);
                for rows in [&mut region, &mut expected] {
                    while rows.last().is_some_and(String::is_empty) {
                        rows.pop();
                    }
                }
                assert_eq!(region, expected, "rows: {ctx}");
                if !widths.is_empty() {
                    assert_eq!(
                        (screen.row - screen.base, screen.col, screen.wrap),
                        (want.0, want.1.min(cols - 1), want.1 == cols),
                        "cursor: {ctx}"
                    );
                }
                // A frame below an open line leaves the line's text alone.
                if open {
                    assert_eq!(
                        screen.text(origin)[..=screen.floor - origin],
                        reference.text(0)[..=reference.row],
                        "open line: {ctx}"
                    );
                }
            }
        }
    }

    /// A frame of `rows` rows `r0`, `r1`, ..., the caret at `(caret, 0)`.
    fn numbered(rows: usize, caret: usize) -> Frame {
        let mut frame = Frame::default();
        for i in 0..rows {
            frame.push_row().push(&format!("r{i}"), Style::TEXT);
        }
        frame.set_cursor(caret, 0);
        frame
    }

    #[test]
    fn osc_133_marks_only_the_draft() {
        let mut p = Painter::new(40, Caps::ALL);
        p.mark_prompt();
        let mut frame = Frame::default();
        let row = frame.push_row();
        row.push("> ", Style::PROMPT);
        row.push("ab", Style::TEXT);
        frame.push_row().push("cd", Style::TEXT);
        frame.end_draft();
        frame.push_row().push("menu one", Style::MENU);
        frame.push_row().push("menu two", Style::MENU_SEL);
        frame.set_cursor(1, 2);
        p.draw(&frame);
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\
             \x1b]133;A;cl=w\x07\x1b[0;1m> \x1b[0m\x1b]133;B\x07ab\r\n\
             \x1b]133;A;k=s\x07\x1b]133;B\x07cd\r\n\
             menu one\r\n\
             \x1b[0;7mmenu two\x1b[0m\x1b[2A\x1b[3G\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn a_terminal_without_marks_gets_none() {
        let no_marks = Caps {
            marks: false,
            ..Caps::ALL
        };
        let mut p = Painter::new(40, no_marks);
        p.mark_prompt();
        p.draw(&prompted("hi"));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\x1b[0;1m> \x1b[0mhi\x1b[?25h\x1b[?2026l"
        );
        p.mark_command();
        p.mark_end(Some(0));
        p.mark_end(None);
        assert_eq!(take(&mut p), "");
    }

    #[test]
    fn a_terminal_without_synchronized_output_gets_the_cursor_fences_only() {
        let no_sync = Caps {
            sync: false,
            ..Caps::ALL
        };
        let mut p = Painter::new(40, no_sync);
        p.draw(&prompted("hi"));
        assert_eq!(take(&mut p), "\x1b[?25l\x1b[0;1m> \x1b[0mhi\x1b[?25h");
        p.print("log\n");
        p.draw(&prompted("hi"));
        assert_eq!(
            take(&mut p),
            "\x1b[?25l\r\x1b[Jlog\r\n\x1b[?25h\x1b[?25l\x1b[0;1m> \x1b[0mhi\x1b[?25h"
        );
    }

    #[test]
    fn a_terminal_without_color_keeps_the_attributes() {
        let mut frame = Frame::default();
        let row = frame.push_row();
        row.push("a", Style::MATCH);
        row.push("b", Style::MENU_SEL);
        row.push("c", Style::DIM);
        frame.set_cursor(0, 3);
        let mut colored = Painter::new(40, Caps::ALL);
        colored.draw(&frame);
        assert!(take(&mut colored).contains("\x1b[0;1;36ma"));
        let plain = Caps {
            color: false,
            ..Caps::ALL
        };
        let mut p = Painter::new(40, plain);
        p.draw(&frame);
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\x1b[0;1ma\x1b[0;7mb\x1b[0;2mc\x1b[0m\x1b[?25h\x1b[?2026l"
        );
        for color in [true, false] {
            let caps = Caps { color, ..Caps::ALL };
            for style in [Style::PROMPT, Style::MATCH, Style::DIM, Style::PLACEHOLDER] {
                assert!(
                    !sgr(style, caps).contains('7'),
                    "no reverse video on {style:?}"
                );
            }
            assert_eq!(sgr(Style::MENU_SEL, caps), "\x1b[0;7m");
            assert_eq!(sgr(Style::SELECTION, caps), sgr(Style::MENU_SEL, caps));
            assert_eq!(sgr(Style::ATOM, caps), "\x1b[0;4m");
            assert_eq!(sgr(Style::TEXT, caps), RESET);
        }
    }

    #[test]
    fn a_partial_line_stays_open() {
        let mut p = Painter::new(40, Caps::ALL);
        p.print("ab");
        p.print("cd");
        assert_eq!(take(&mut p), "abcd");
        p.print("ef\ngh");
        assert_eq!(take(&mut p), "ef\r\ngh");
        p.finish();
        assert_eq!(take(&mut p), "\r\n\x1b[0m\x1b[?25h");
        p.print("ij\n");
        p.finish();
        assert_eq!(take(&mut p), "ij\r\n\x1b[0m\x1b[?25h");
    }

    #[test]
    fn the_frame_is_drawn_below_an_open_line_and_print_continues_the_line() {
        let mut p = Painter::new(40, Caps::ALL);
        p.print("ab");
        p.staged().clear();
        p.draw(&prompted("x"));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\n\x1b[0;1m> \x1b[0mx\x1b[?25h\x1b[?2026l"
        );
        p.print("cd");
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\x1b[A\x1b[3Gcd\x1b[?25h\x1b[?2026l"
        );
        // The frame comes back below the continued line.
        p.draw(&prompted("x"));
        assert!(take(&mut p).contains("\r\n\x1b[0;1m> "));
    }

    #[test]
    fn an_empty_frame_leaves_the_cursor_at_the_end_of_the_open_line() {
        let mut p = Painter::new(40, Caps::ALL);
        p.print("ab");
        p.draw(&Frame::default());
        p.staged().clear();
        p.draw(&prompted("x"));
        p.staged().clear();
        p.draw(&Frame::default());
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\x1b[A\x1b[3G\x1b[?25h\x1b[?2026l"
        );
        p.print("c");
        assert_eq!(take(&mut p), "c");
    }

    #[test]
    fn an_open_line_that_fills_its_row_is_continued_pending() {
        let mut p = Painter::new(4, Caps::ALL);
        p.print("abcd");
        p.draw(&plain(&[("x", false)], (0, 1)));
        p.staged().clear();
        p.print("e");
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\x1b[A\x1b[4Gde\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn open_line_columns_follow_wraps_wide_cells_and_escapes() {
        let mut p = Painter::new(4, Caps::ALL);
        // "ab" + wide (4) + "c" wraps once: the end is column 1 of the second row.
        p.print("ab日c");
        p.draw(&plain(&[("x", false)], (0, 1)));
        p.print("");
        p.staged().clear();
        p.print("d");
        assert!(take(&mut p).contains("\x1b[A\x1b[2Gd"));
        // An escape paints `^[`: two cells, not one.
        let mut p = Painter::new(4, Caps::ALL);
        p.print("a\x1b");
        p.draw(&plain(&[("x", false)], (0, 1)));
        p.staged().clear();
        p.print("z");
        assert!(take(&mut p).contains("\x1b[A\x1b[4Gz"));
    }

    #[test]
    fn a_resize_moves_the_end_of_the_open_line() {
        let mut p = Painter::new(10, Caps::ALL);
        p.print("abcdefgh");
        p.draw(&prompted(""));
        p.staged().clear();
        // Eight columns of one line at width 4: two full rows, the end pending after `h`.
        p.resize(4);
        p.print("ij");
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\x1b[A\x1b[4Ghij\x1b[?25h\x1b[?2026l"
        );
        // Widening again: ten columns of one line, the end on its first row.
        p.draw(&prompted(""));
        p.staged().clear();
        p.resize(12);
        p.print("k");
        assert!(take(&mut p).contains("\x1b[A\x1b[11Gk"));
    }

    #[test]
    fn finish_ends_an_open_line_and_the_frame_below_it_once() {
        let mut p = Painter::new(40, Caps::ALL);
        p.print("ab");
        p.draw(&plain(&[("x", false), ("y", false)], (0, 1)));
        p.staged().clear();
        p.finish();
        assert_eq!(take(&mut p), "\x1b[1B\r\n\x1b[0m\x1b[?25h");
        p.draw(&prompted(""));
        assert!(!take(&mut p).starts_with("\x1b[?2026h\x1b[?25l\r\n"));
    }

    #[test]
    fn print_measures_the_escaped_text() {
        let mut p = Painter::new(4, Caps::ALL);
        p.print("\x1b\x1b");
        p.draw(&plain(&[("x", false)], (0, 1)));
        p.staged().clear();
        p.print("a");
        // `^[^[` fills one row exactly: pending after the second `[`.
        assert!(take(&mut p).contains("\x1b[A\x1b[4G[a"));
    }

    #[test]
    fn a_caret_after_a_full_rows_last_cell_pends_there() {
        let mut p = Painter::new(4, Caps::ALL);
        p.draw(&plain(&[("abcd", false), ("e", false)], (1, 1)));
        p.staged().clear();
        p.draw(&plain(&[("abcd", false), ("e", false)], (0, 4)));
        assert_eq!(take(&mut p), "\x1b[1A\x1b[4Gd");
        // Already pending: nothing to do.
        p.draw(&plain(&[("abcd", false), ("e", false)], (0, 4)));
        assert_eq!(take(&mut p), "");
        // A motion cancels it, and a later pending caret is placed again.
        p.draw(&plain(&[("abcd", false), ("e", false)], (0, 3)));
        assert_eq!(take(&mut p), "\x1b[4G");
        p.draw(&plain(&[("abcd", false), ("e", false)], (0, 4)));
        assert_eq!(take(&mut p), "\x1b[4Gd");
    }

    #[test]
    fn a_pending_caret_rewrites_the_last_cell_in_its_style_and_whole_when_wide() {
        let mut p = Painter::new(4, Caps::ALL);
        let mut frame = Frame::default();
        let row = frame.push_row();
        row.push("ab", Style::TEXT);
        row.push("cd", Style::DIM);
        frame.set_cursor(0, 4);
        p.draw(&frame);
        p.staged().clear();
        frame.set_cursor(0, 0);
        p.draw(&frame);
        p.staged().clear();
        frame.set_cursor(0, 4);
        p.draw(&frame);
        assert_eq!(take(&mut p), "\x1b[4G\x1b[0;2md\x1b[0m");
        // A wide last cell is written again from its first column.
        let mut p = Painter::new(4, Caps::ALL);
        p.draw(&plain(&[("日日", false)], (0, 0)));
        p.staged().clear();
        p.draw(&plain(&[("日日", false)], (0, 4)));
        assert_eq!(take(&mut p), "\x1b[3G日");
    }

    #[test]
    fn a_pending_caret_on_a_short_row_is_clamped() {
        let mut p = Painter::new(4, Caps::ALL);
        p.draw(&plain(&[("ab", false)], (0, 4)));
        assert_eq!(
            take(&mut p),
            "\x1b[?2026h\x1b[?25lab\x1b[4G\x1b[?25h\x1b[?2026l"
        );
    }

    #[test]
    fn a_tall_frame_shows_the_window_that_holds_the_caret() {
        let mut p = Painter::new(40, Caps::ALL);
        let mut screen = Screen::new(40);
        p.set_rows(3);
        for (frame, window, caret) in [
            (numbered(6, 5), &["r3", "r4", "r5"][..], 2),
            // Inside the window: it stays.
            (numbered(6, 4), &["r3", "r4", "r5"], 1),
            // Above it: the window moves up to the caret.
            (numbered(6, 1), &["r1", "r2", "r3"], 0),
            (numbered(6, 0), &["r0", "r1", "r2"], 0),
            (numbered(6, 2), &["r0", "r1", "r2"], 2),
            // Below it: the caret is the last row.
            (numbered(6, 3), &["r1", "r2", "r3"], 2),
            // The frame shrinks under the window.
            (numbered(4, 3), &["r1", "r2", "r3"], 2),
            (numbered(2, 1), &["r0", "r1"], 1),
        ] {
            p.draw(&frame);
            screen.feed(&take(&mut p));
            assert!(!screen.above);
            assert_eq!(trim(screen.text(0)), window, "caret {caret}");
            assert_eq!(screen.row, caret);
        }
    }

    #[test]
    fn a_clipped_frame_marks_the_window_not_the_frame() {
        let mut p = Painter::new(40, Caps::ALL);
        p.set_rows(2);
        p.mark_prompt();
        p.draw(&numbered(4, 3));
        // The window is r2, r3 after a hard break: continuation prompts, no first-row mark.
        let out = take(&mut p);
        assert!(!out.contains("133;A;cl=w"));
        assert_eq!(out.matches("133;A;k=s").count(), 2);
    }

    #[cfg_attr(miri, ignore = "70,000 rows are too slow under Miri")]
    #[test]
    fn a_frame_taller_than_a_u16_is_clipped_not_overflowed() {
        let mut p = Painter::new(8, Caps::ALL);
        p.draw(&numbered(70_000, 65_535));
        assert_eq!(p.painted.lines.len(), usize::from(u16::MAX));
        assert_eq!(p.top, 1);
        assert_eq!(p.at.row, u16::MAX - 1);
        // The caret row moves the window back.
        p.draw(&numbered(70_000, 0));
        assert_eq!(p.top, 0);
        p.draw(&numbered(70_000, 65_535));
        assert_eq!(p.top, 1);
    }

    #[cfg_attr(miri, ignore = "70,000 rows are too slow under Miri")]
    #[test]
    fn a_caret_past_row_65535_is_not_pinned_there() {
        let mut p = Painter::new(8, Caps::ALL);
        p.draw(&numbered(70_000, 69_999));
        assert_eq!(p.top, 69_999 + 1 - usize::from(u16::MAX));
        assert_eq!(p.at.row, u16::MAX - 1, "the caret is the window's last row");
    }

    #[test]
    fn a_frame_as_tall_as_the_viewport_leaves_the_open_line_its_row() {
        let mut p = Painter::new(40, Caps::ALL);
        p.set_rows(4);
        p.print("partial");
        p.draw(&numbered(6, 5));
        assert_eq!(
            p.painted.lines.len(),
            3,
            "the open line keeps one of the 4 rows"
        );
        assert_eq!(p.top, 3);
        // Without an open line the whole viewport is the frame's.
        p.print("\n");
        p.draw(&numbered(6, 5));
        assert_eq!(p.painted.lines.len(), 4);
    }

    #[test]
    fn a_cluster_split_across_prints_ends_where_the_whole_does() {
        for cols in [3, 4, 10] {
            for (head, tail) in [
                ("ab\u{2764}", "\u{fe0f}c"),
                ("ab\u{1f468}", "\u{200d}\u{1f469}"),
                ("a", "\u{301}b"),
                ("a\t", "\u{301}"),
            ] {
                let mut split = Painter::new(cols, Caps::ALL);
                split.print(head);
                split.print(tail);
                let mut whole = Painter::new(cols, Caps::ALL);
                whole.print(&format!("{head}{tail}"));
                let (split, whole) = (split.open.expect("open"), whole.open.expect("open"));
                assert_eq!(
                    (split.col, split.total, &split.tail),
                    (whole.col, whole.total, &whole.tail),
                    "{head:?} + {tail:?} on {cols} columns"
                );
            }
        }
    }

    #[test]
    fn a_crlf_split_across_prints_is_one_line_end() {
        let mut p = Painter::new(10, Caps::ALL);
        p.print("a\r");
        assert_eq!(take(&mut p), "a", "the CR waits");
        p.print("\nb");
        assert_eq!(take(&mut p), "\r\nb");
        p.print("c\r");
        p.print("d");
        assert_eq!(take(&mut p), "c^Md", "a CR alone is shown");
        p.print("\r");
        p.print("\r");
        assert_eq!(take(&mut p), "^M");
    }
}
