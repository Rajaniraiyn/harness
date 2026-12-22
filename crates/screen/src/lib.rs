//! A small VT screen model used as a test oracle and by the simulator (pure).
//!
//! Feed it bytes ([`Screen::feed`], any chunking), then query what a user
//! would see: the cursor, row text, per-cell style, the scrollback, and the
//! modes the program set. Semantics follow xterm for what the harness emits:
//!
//! * printing with autowrap and the pending-wrap state (DECAWM): after the
//!   last column the cursor stays on it and the next printable wraps; a wide
//!   cluster that does not fit the rest of the row wraps first, leaving a gap;
//!   zero-width / combining chars join the previous cluster (grapheme
//!   clustering as in `text`);
//! * CR, LF (scrolling the top row into the scrollback at the bottom), BS,
//!   TAB (stops every 8 columns), BEL (counted);
//! * CSI CUU/CUD/CUF/CUB/CNL/CPL/CHA/CUP/HVP/VPA, EL, ED (0/1/2/3), ECH,
//!   SU/SD, SGR (16/256/truecolor, bold, dim, italic, underline, inverse),
//!   DECSC/DECRC (`ESC 7/8`, `CSI s/u`), IND/NEL/RI, RIS;
//! * DECSET/DECRST tracking (25, 7, 1004, 2004, 2026, others recorded), kitty
//!   keyboard flags (`CSI > n u` push, `CSI < n u` pop, `CSI = f ; m u` set);
//! * OSC 133 marks recorded with their row; other OSC, DCS, SOS, PM, APC
//!   swallowed;
//! * replies a terminal would send (DSR 5/6, DA1/DA2, DECRQM, kitty `CSI ? u`)
//!   queued for [`Screen::take_replies`];
//! * anything else is recorded in [`Screen::unknown`]. Nothing panics.
//!
//! Erased cells take the default rendition (no background-color erase).
//!
//! Resize keeps content without reflow by default (rows truncated or padded;
//! a shorter screen first drops blank rows below the cursor, then scrolls the
//! top into the scrollback). [`Screen::set_reflow`] turns on rewrapping of
//! soft-wrapped lines, as most modern terminals do.
#![forbid(unsafe_code)]

mod cell;
mod motion;
mod parse;
mod reflow;
mod uni;
#[cfg(any(test, kani))]
mod verify;

pub use cell::{Cell, Color, Row, Style};

/// Columns between tab stops.
pub const TAB_STOP: usize = 8;
/// Entries kept in the unknown-sequence log (the count keeps going).
pub const UNKNOWN_LOG: usize = 256;
/// Bytes kept of each unknown sequence.
pub const UNKNOWN_BYTES: usize = 64;
/// Distinct other private modes tracked.
pub const OTHER_MODES: usize = 64;
/// Depth of the kitty keyboard flag stack (oldest entries are dropped).
pub const KITTY_STACK: usize = 64;

/// The cursor as a user sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    /// Screen row (0 = top).
    pub row: usize,
    /// Column (0 = left); in the pending-wrap state it stays on the last column.
    pub col: usize,
    /// DECTCEM (`?25`).
    pub visible: bool,
}

/// Terminal modes the program set.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "one flag per DEC mode")]
pub struct Modes {
    /// `?25` (default on).
    pub cursor_visible: bool,
    /// `?7` autowrap (default on).
    pub autowrap: bool,
    /// `?1004` focus reporting.
    pub focus: bool,
    /// `?2004` bracketed paste.
    pub bracketed_paste: bool,
    /// `?2026` synchronized output.
    pub sync: bool,
    /// Kitty keyboard flag stack (`CSI > n u` pushes, `CSI < n u` pops).
    pub kitty: Vec<u32>,
    /// Every other private mode set or reset, by number, in first-seen
    /// order (at most [`OTHER_MODES`] distinct modes are tracked).
    pub other: Vec<(u16, bool)>,
}

impl Default for Modes {
    fn default() -> Self {
        Self {
            cursor_visible: true,
            autowrap: true,
            focus: false,
            bracketed_paste: false,
            sync: false,
            kitty: Vec::new(),
            other: Vec::new(),
        }
    }
}

impl Modes {
    /// What a private mode tracked in [`Modes::other`] was last set to.
    pub fn other_mode(&self, mode: u16) -> Option<bool> {
        self.other
            .iter()
            .find(|&&(m, _)| m == mode)
            .map(|&(_, on)| on)
    }

    /// Current kitty keyboard flags (top of the stack, 0 when empty).
    pub fn kitty_flags(&self) -> u32 {
        self.kitty.last().copied().unwrap_or(0)
    }
}

/// An OSC 133 semantic mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    /// `A`, `B`, `C`, `D`, … (the first byte after `133;`).
    pub kind: char,
    /// What followed the kind and its `;` (e.g. `cl=w`, `0`).
    pub params: String,
    /// Transcript row (scrollback length + screen row) when it arrived.
    pub row: usize,
    /// Column when it arrived.
    pub col: usize,
}

/// One line of the transcript with soft wraps joined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalLine {
    /// The text: trailing blanks of each soft-wrapped row (gaps left by wide
    /// clusters) dropped, trailing spaces of the line trimmed.
    pub text: String,
    /// Transcript row of its first row.
    pub first_row: usize,
    /// Rows it spans.
    pub rows: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct Saved {
    row: usize,
    col: usize,
    pending: bool,
    pen: Style,
}

/// A VT screen: grid, scrollback, cursor, pen, modes and logs.
#[derive(Clone, Debug)]
pub struct Screen {
    cols: usize,
    rows: usize,
    grid: Vec<Row>,
    scrollback: Vec<Row>,
    cur: motion::Cur,
    pen: Style,
    saved: Saved,
    modes: Modes,
    bells: u64,
    marks: Vec<Mark>,
    unknown: Vec<Vec<u8>>,
    unknown_count: u64,
    replies: Vec<u8>,
    reflow: bool,
    /// Head cell of the last printed cluster, while the cursor still follows it.
    last: Option<(usize, usize)>,
    visited_top: usize,
    clamped: u64,
    p: parse::Parser,
    cluster: String,
    scratch: String,
}

impl Screen {
    /// A blank screen; sizes below 1 are treated as 1.
    pub fn new(cols: usize, rows: usize) -> Self {
        let (cols, rows) = (cols.max(1), rows.max(1));
        Self {
            cols,
            rows,
            grid: vec![Row::blank(cols); rows],
            scrollback: Vec::new(),
            cur: motion::Cur::default(),
            pen: Style::default(),
            saved: Saved::default(),
            modes: Modes::default(),
            bells: 0,
            marks: Vec::new(),
            unknown: Vec::new(),
            unknown_count: 0,
            replies: Vec::new(),
            reflow: false,
            last: None,
            visited_top: 0,
            clamped: 0,
            p: parse::Parser::default(),
            cluster: String::new(),
            scratch: String::new(),
        }
    }

    /// Rewrap soft-wrapped lines on resize (off by default).
    pub fn set_reflow(&mut self, on: bool) {
        self.reflow = on;
    }

    /// Whether resize rewraps soft-wrapped lines.
    pub fn reflow(&self) -> bool {
        self.reflow
    }

    /// Process bytes. Sequences may be split across calls at any byte.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.byte(b);
        }
    }

    /// Change the size (each at least 1). See the crate docs for what happens
    /// to the content.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        if self.reflow {
            self.rewrap(cols, rows);
        } else {
            self.resize_keep(cols, rows);
        }
        self.last = None;
        self.saved.row = self.saved.row.min(rows - 1);
        self.saved.col = self.saved.col.min(cols - 1);
        self.visited_top = self.visited_top.min(self.cursor_abs_row());
    }

    /// `(cols, rows)`.
    pub fn size(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    /// The cursor.
    pub fn cursor(&self) -> Cursor {
        Cursor {
            row: self.cur.row,
            col: self.cur.col,
            visible: self.modes.cursor_visible,
        }
    }

    /// Whether the next printable wraps first (the last column was just printed).
    pub fn pending_wrap(&self) -> bool {
        self.cur.pending
    }

    /// The cursor's transcript row (scrollback length + screen row).
    pub fn cursor_abs_row(&self) -> usize {
        self.scrollback.len() + self.cur.row
    }

    /// Screen row `row` (`None` past the bottom).
    pub fn row(&self, row: usize) -> Option<&Row> {
        self.grid.get(row)
    }

    /// Text of screen row `row`, trailing blanks trimmed (empty past the bottom).
    pub fn row_text(&self, row: usize) -> String {
        self.grid.get(row).map_or_default(Row::text)
    }

    /// Text of screen row `row` padded to the width.
    pub fn row_text_raw(&self, row: usize) -> String {
        self.grid.get(row).map_or_default(Row::raw_text)
    }

    /// The cell at `(row, col)`.
    pub fn cell(&self, row: usize, col: usize) -> Option<&Cell> {
        self.grid.get(row)?.cells.get(col)
    }

    /// Rows scrolled off the top, oldest first.
    pub fn scrollback(&self) -> &[Row] {
        &self.scrollback
    }

    /// Scrollback rows' text, oldest first.
    pub fn scrollback_lines(&self) -> Vec<String> {
        self.scrollback.iter().map(Row::text).collect()
    }

    /// Scrollback then screen rows, trimmed, without trailing empty screen rows.
    pub fn transcript(&self) -> Vec<String> {
        let mut out: Vec<String> = self.all_rows().map(Row::text).collect();
        let keep = out.iter().rposition(|l| !l.is_empty()).map_or(0, |i| i + 1);
        out.truncate(keep);
        out
    }

    /// The transcript as logical lines (soft-wrapped rows joined), covering
    /// every scrollback and screen row.
    pub fn lines(&self) -> Vec<LogicalLine> {
        let mut out = Vec::new();
        let mut cur: Option<LogicalLine> = None;
        for (i, r) in self.all_rows().enumerate() {
            let line = cur.get_or_insert_with(|| LogicalLine {
                text: String::new(),
                first_row: i,
                rows: 0,
            });
            line.rows += 1;
            let n = if r.wrapped {
                r.content_len()
            } else {
                r.cells.len()
            };
            for c in &r.cells[..n] {
                if c.is_blank() {
                    line.text.push(' ');
                } else {
                    c.push_text(&mut line.text);
                }
            }
            if !r.wrapped {
                let mut done = cur.take().unwrap_or_else(|| unreachable!("inserted above"));
                done.text.truncate(done.text.trim_end_matches(' ').len());
                out.push(done);
            }
        }
        if let Some(mut done) = cur {
            done.text.truncate(done.text.trim_end_matches(' ').len());
            out.push(done);
        }
        out
    }

    /// Modes the program set.
    pub fn modes(&self) -> &Modes {
        &self.modes
    }

    /// BEL count.
    pub fn bells(&self) -> u64 {
        self.bells
    }

    /// OSC 133 marks, in arrival order.
    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }

    /// The first [`UNKNOWN_LOG`] unrecognized sequences (each cut to
    /// [`UNKNOWN_BYTES`]).
    pub fn unknown(&self) -> &[Vec<u8>] {
        &self.unknown
    }

    /// How many unrecognized sequences arrived.
    pub fn unknown_count(&self) -> u64 {
        self.unknown_count
    }

    /// Bytes the terminal would have answered with (CPR, DA, DECRPM, kitty flags).
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    /// Upward cursor motions that were stopped by the top of the screen.
    pub fn clamped_moves(&self) -> u64 {
        self.clamped
    }

    /// The highest transcript row the cursor visited since the last call
    /// (or since creation), then start tracking afresh from the cursor.
    pub fn take_visited_top(&mut self) -> usize {
        let top = self.visited_top.min(self.cursor_abs_row());
        self.visited_top = self.cursor_abs_row();
        top
    }

    /// Assert every structural invariant (tests and the simulator call this).
    ///
    /// # Panics
    /// If an invariant does not hold.
    pub fn check(&self) {
        assert!(self.cols >= 1 && self.rows >= 1, "size at least 1x1");
        assert_eq!(self.grid.len(), self.rows, "grid has `rows` rows");
        self.cur.check(self.bounds());
        assert!(
            self.saved.row < self.rows && self.saved.col < self.cols,
            "saved cursor in bounds"
        );
        if let Some((r, c)) = self.last {
            assert!(r < self.rows && c < self.cols, "last cluster in bounds");
            assert!(
                self.grid[r].cells[c].width() >= 1,
                "last cluster is a head cell"
            );
        }
        assert!(self.unknown.len() <= UNKNOWN_LOG, "unknown log bounded");
        assert!(self.modes.kitty.len() <= KITTY_STACK, "kitty stack bounded");
        assert!(self.modes.other.len() <= OTHER_MODES, "mode list bounded");
        for (i, r) in self.grid.iter().enumerate() {
            assert_eq!(r.cells.len(), self.cols, "row {i} is `cols` wide");
            check_cells(&r.cells, i);
        }
        for r in &self.scrollback {
            check_cells(&r.cells, usize::MAX);
        }
        self.p.check();
    }

    // ── grid operations ──────────────────────────────────────────────────

    fn all_rows(&self) -> impl Iterator<Item = &Row> {
        self.scrollback.iter().chain(self.grid.iter())
    }

    fn moved(&mut self) {
        self.cur.pending = false;
        self.last = None;
        self.visited_top = self.visited_top.min(self.cursor_abs_row());
    }

    fn print(&mut self, c: char) {
        if let Some((r, cc)) = self.last {
            let mut prev = std::mem::take(&mut self.cluster);
            prev.clear();
            self.grid[r].cells[cc].push_text(&mut prev);
            let joins = uni::joins(&prev, c, &mut self.scratch);
            if joins {
                prev.push(c);
                let w = uni::cluster_cols(&prev).min(self.cols);
                self.grid[r].cells[cc].join(c);
                self.widen(r, cc, w);
            }
            self.cluster = prev;
            if joins {
                return;
            }
        }
        let w = uni::char_cols(c).min(self.cols);
        if w == 0 {
            return;
        }
        if self.cur.print_wraps(w, self.bounds()) {
            self.wrap_line();
        }
        let (row, col) = (self.cur.row, self.cur.col);
        self.clear_overlap(row, col, col + w);
        let cells = &mut self.grid[row].cells;
        cells[col] = Cell::printed(c, w as u8, self.pen);
        for cell in &mut cells[col + 1..col + w] {
            *cell = Cell::continuation(self.pen);
        }
        self.last = Some((row, col));
        self.cur.after_print(w, self.bounds());
    }

    fn bounds(&self) -> motion::Bounds {
        motion::Bounds {
            rows: self.rows,
            cols: self.cols,
            autowrap: self.modes.autowrap,
        }
    }

    /// A joined cluster got wider (e.g. VS16): take the next cells if the
    /// cursor is right after it and the row has room.
    fn widen(&mut self, r: usize, cc: usize, w: usize) {
        let old = self.grid[r].cells[cc].width();
        if w <= old
            || self.cur.pending
            || self.cur.row != r
            || self.cur.col != cc + old
            || cc + w > self.cols
        {
            return;
        }
        self.clear_overlap(r, cc + old, cc + w);
        let style = self.grid[r].cells[cc].style();
        for cell in &mut self.grid[r].cells[cc + old..cc + w] {
            *cell = Cell::continuation(style);
        }
        self.grid[r].cells[cc].set_width(w as u8);
        self.cur.col = cc;
        self.cur.after_print(w, self.bounds());
    }

    /// Autowrap: this row continues on the next.
    fn wrap_line(&mut self) {
        self.grid[self.cur.row].wrapped = true;
        self.index();
        self.cur.col = 0;
    }

    /// Down one row, scrolling at the bottom.
    fn index(&mut self) {
        if self.cur.index(self.bounds()) {
            self.scroll_up(1);
        }
    }

    fn reverse_index(&mut self) {
        if self.cur.reverse_index() {
            self.scroll_down(1);
        }
    }

    fn scroll_up(&mut self, n: usize) {
        for _ in 0..n.min(self.rows) {
            let top = self.grid.remove(0);
            self.scrollback.push(top);
            self.grid.push(Row::blank(self.cols));
        }
        self.last = None;
    }

    fn scroll_down(&mut self, n: usize) {
        for _ in 0..n.min(self.rows) {
            self.grid.pop();
            self.grid.insert(0, Row::blank(self.cols));
        }
        self.last = None;
    }

    /// Blank the parts of wide clusters that `a..b` cuts through.
    fn clear_overlap(&mut self, row: usize, a: usize, b: usize) {
        let cells = &mut self.grid[row].cells;
        if a < cells.len() && cells[a].is_continuation() {
            let mut h = a;
            while h > 0 && cells[h].is_continuation() {
                h -= 1;
            }
            for c in &mut cells[h..a] {
                *c = Cell::BLANK;
            }
        }
        let mut i = b;
        while i < cells.len() && cells[i].is_continuation() {
            cells[i] = Cell::BLANK;
            i += 1;
        }
    }

    fn erase(&mut self, row: usize, a: usize, b: usize) {
        let b = b.min(self.cols);
        if a >= b {
            return;
        }
        self.clear_overlap(row, a, b);
        for c in &mut self.grid[row].cells[a..b] {
            *c = Cell::BLANK;
        }
        if b == self.cols {
            self.grid[row].wrapped = false;
        }
        if self
            .last
            .is_some_and(|(r, c)| r == row && (a..b).contains(&c))
        {
            self.last = None;
        }
    }

    fn erase_line(&mut self, mode: u16) {
        let (row, col) = (self.cur.row, self.cur.col);
        match mode {
            0 => self.erase(row, col, self.cols),
            1 => self.erase(row, 0, col + 1),
            2 => self.erase(row, 0, self.cols),
            _ => return,
        }
        self.cur.pending = false;
    }

    fn erase_display(&mut self, mode: u16) {
        let (row, col) = (self.cur.row, self.cur.col);
        match mode {
            0 => {
                self.erase(row, col, self.cols);
                for r in row + 1..self.rows {
                    self.erase(r, 0, self.cols);
                }
            }
            1 => {
                for r in 0..row {
                    self.erase(r, 0, self.cols);
                }
                self.erase(row, 0, col + 1);
            }
            2 => {
                for r in 0..self.rows {
                    self.erase(r, 0, self.cols);
                }
            }
            3 => self.scrollback.clear(),
            _ => return,
        }
        self.cur.pending = false;
        self.last = None;
    }

    fn up(&mut self, n: usize) {
        if self.cur.up(n) {
            self.clamped += 1;
        }
        self.moved();
    }

    fn down(&mut self, n: usize) {
        self.cur.down(n, self.bounds());
        self.moved();
    }

    fn goto(&mut self, row: usize, col: usize) {
        self.cur.goto(row, col, self.bounds());
        self.moved();
    }

    fn tab(&mut self) {
        self.cur.tab(self.bounds());
        self.moved();
    }

    fn save(&mut self) {
        self.saved = Saved {
            row: self.cur.row,
            col: self.cur.col,
            pending: self.cur.pending,
            pen: self.pen,
        };
    }

    fn restore(&mut self) {
        let s = self.saved;
        self.goto(s.row, s.col);
        self.cur.pending = s.pending && self.modes.autowrap && self.cur.col == self.cols - 1;
        self.pen = s.pen;
    }

    fn reset(&mut self) {
        self.grid = vec![Row::blank(self.cols); self.rows];
        self.pen = Style::default();
        self.saved = Saved::default();
        self.modes = Modes::default();
        self.goto(0, 0);
    }

    fn record_unknown(&mut self, seq: &[u8]) {
        self.unknown_count += 1;
        if self.unknown.len() < UNKNOWN_LOG {
            self.unknown
                .push(seq[..seq.len().min(UNKNOWN_BYTES)].to_vec());
        }
    }

    /// Resize without reflow.
    fn resize_keep(&mut self, cols: usize, rows: usize) {
        if cols != self.cols {
            for r in &mut self.grid {
                if cols < r.cells.len() {
                    // A wide cluster cut by the new margin is blanked.
                    if r.cells[cols].is_continuation() {
                        let mut h = cols;
                        while h > 0 && r.cells[h].is_continuation() {
                            h -= 1;
                        }
                        for c in &mut r.cells[h..cols] {
                            *c = Cell::BLANK;
                        }
                    }
                    r.cells.truncate(cols);
                } else {
                    r.cells.resize(cols, Cell::BLANK);
                }
            }
            self.cols = cols;
        }
        while self.grid.len() > rows
            && self.grid.len() - 1 > self.cur.row
            && self.grid.last().is_some_and(Row::is_empty)
        {
            self.grid.pop();
        }
        while self.grid.len() > rows {
            let top = self.grid.remove(0);
            self.scrollback.push(top);
            self.cur.row = self.cur.row.saturating_sub(1);
        }
        while self.grid.len() < rows {
            self.grid.push(Row::blank(cols));
        }
        self.rows = rows;
        self.cur.col = self.cur.col.min(cols - 1);
        self.cur.pending = false;
    }
}

fn check_cells(cells: &[Cell], row: usize) {
    let mut i = 0;
    while i < cells.len() {
        let w = cells[i].width();
        assert!(w >= 1, "row {row} col {i}: continuation without a head");
        assert!(
            i + w <= cells.len(),
            "row {row} col {i}: cluster past the margin"
        );
        for k in 1..w {
            assert!(
                cells[i + k].is_continuation(),
                "row {row} col {}: head without its continuation",
                i + k
            );
        }
        i += w;
    }
}
