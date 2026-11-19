//! Frame painter. Every repaint is one `String` the platform layer writes with a
//! single syscall; [`Painter`] tracks only where the terminal cursor is relative to
//! the top of the region it owns.
//!
//! Layout follows terminal soft-wrap exactly: a grapheme that does not fit the
//! remaining columns moves to the next screen row (wide chars leave a gap), and a
//! row that ends exactly at the right margin gets an explicit line break so the
//! cursor never sits in the terminal's pending-wrap state. Row layouts are cached
//! and only rows the buffer reports as edited are measured again.
//!
//! When the buffer needs more screen rows than the budget (`max_rows`, capped by
//! the terminal height), a window of screen rows is painted: a wrapped buffer row
//! taller than the budget is clipped rather than left to scroll the terminal.
//! `↑`/`↓`/`↕` in the continuation gutter mark hidden content. Vertical motion
//! ([`Painter::move_rows`]) also walks screen rows, so `↑`/`↓` follow soft wrap.
//!
//! Host integration: OSC 133 semantic prompt marks (`A`/`B` per row, `k=s` for
//! continuation rows, `C`/`D` around commands) and synchronized output (`?2026`).

use std::ffi::OsStr;
use std::fmt::Write as _;

use unicode_segmentation::UnicodeSegmentation;

use super::buffer::{self, Dir, LineBuf};
use super::display;
use super::menu::{self, Menu};
use crate::Helper;

/// Default screen-row budget.
pub(crate) const DEFAULT_MAX_ROWS: usize = 8;

const DIM: &str = "\x1b[2m";
const PLACEHOLDER: &str = "\x1b[2;3m";
const RESET: &str = "\x1b[0m";
const REVERSE: &str = "\x1b[7m";

/// Optional escape families. Basic cursor motion / erase (VT100) is always assumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Caps {
    pub(crate) osc133: bool,
    pub(crate) sync: bool,
}

impl Caps {
    /// Neither family.
    pub(crate) const PLAIN: Self = Self {
        osc133: false,
        sync: false,
    };

    /// From `$TERM`: the Linux VT prints unknown OSC payloads, so it gets neither.
    pub(crate) fn for_term(term: Option<&OsStr>) -> Self {
        if term.is_some_and(|t| t == "linux") {
            return Self::PLAIN;
        }
        Self {
            osc133: true,
            sync: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pos {
    row: usize,
    col: usize,
}

impl Pos {
    const ORIGIN: Self = Self { row: 0, col: 0 };

    /// Screen rows a buffer row ending here occupies.
    fn rows(self) -> usize {
        self.row + 1
    }
}

/// Position of column `x` of a soft-wrapped run at width `w`.
fn at(x: usize, w: usize) -> Pos {
    Pos {
        row: x / w,
        col: x % w,
    }
}

/// The grapheme boundaries of a soft-wrapped row, each with the screen position
/// the cursor shows at there: the start of the grapheme after it, then the
/// row's end (`body.len()`, where the next row would start).
struct Cells<'a> {
    w: usize,
    end: Pos,
    it: unicode_segmentation::GraphemeIndices<'a>,
    /// `body.len()` until the end boundary is yielded.
    len: Option<usize>,
}

impl Iterator for Cells<'_> {
    /// (byte offset, position)
    type Item = (usize, Pos);

    fn next(&mut self) -> Option<Self::Item> {
        let Some((i, g)) = self.it.next() else {
            return self.len.take().map(|len| (len, self.end));
        };
        let gw = display::grapheme_cols(g);
        let p = &mut self.end;
        if p.col > 0 && p.col + gw > self.w {
            // Does not fit the rest of the row: the host wraps it, leaving a gap.
            *p = Pos {
                row: p.row + 1,
                col: 0,
            };
        }
        let start = *p;
        p.col += gw;
        if p.col >= self.w {
            *p = Pos {
                row: p.row + 1,
                col: 0,
            };
        }
        Some((i, start))
    }
}

fn cells(prefix: usize, body: &str, width: usize) -> Cells<'_> {
    let w = width.max(1);
    Cells {
        w,
        end: at(prefix, w),
        it: body.grapheme_indices(true),
        len: Some(body.len()),
    }
}

/// Where soft-wrapped `body` (no `\n`) ends when it starts after `prefix` columns.
fn layout(prefix: usize, body: &str, width: usize) -> Pos {
    cursor_pos(prefix, body, body.len(), width)
}

/// Where the cursor at grapheme boundary `cur` of row `body` shows: on the
/// grapheme after it (so before a wide char that wrapped early it sits at the
/// start of the next screen row, not in the gap), else at the row's end.
/// Runs every frame, so ASCII (no early wraps) takes the arithmetic path.
fn cursor_pos(prefix: usize, body: &str, cur: usize, width: usize) -> Pos {
    if display::plain_ascii(body) {
        return at(prefix + cur, width.max(1));
    }
    cells(prefix, body, width)
        .find(|&(i, _)| i >= cur)
        .map_or(Pos::ORIGIN, |(_, p)| p)
}

/// Byte offset of the first boundary on screen row `k` or later of `body`.
fn row_start(prefix: usize, body: &str, width: usize, k: usize) -> usize {
    cells(prefix, body, width)
        .find(|&(_, p)| p.row >= k)
        .map_or(body.len(), |(i, _)| i)
}

/// The grapheme boundary of `body` shown on screen row `t.row` nearest column
/// `t.col` without passing it (the row's first when `t.col` is before it). The
/// boundary after a row filled to the margin shows on the next row, so the
/// cursor stops before that row's last cell, as hosts' editors do.
fn offset_at(prefix: usize, body: &str, width: usize, t: Pos) -> usize {
    let mut best = None;
    for (i, p) in cells(prefix, body, width) {
        if p.row > t.row {
            return best.unwrap_or(i);
        }
        if p.row == t.row && (best.is_none() || p.col <= t.col) {
            best = Some(i);
        }
    }
    best.unwrap_or(body.len())
}

/// Same-width gutter for continuation rows: prompt graphemes → `.`, whitespace kept.
fn continuation(prompt: &str, out: &mut String) {
    out.clear();
    for g in display::strip_escapes(prompt).graphemes(true) {
        let fill = if g.chars().all(char::is_whitespace) {
            ' '
        } else {
            '.'
        };
        out.extend(std::iter::repeat_n(fill, display::grapheme_cols(g)));
    }
}

/// How much of the frame a change needs repainted. Ordered, so merging pending
/// changes keeps the larger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Repaint {
    Nothing,
    /// Cursor motion: only moves the cursor while the visible window is unchanged.
    Cursor,
    Full,
}

/// Paints one editing session at a time; reused across `readline` calls so its
/// buffers keep their capacity.
#[derive(Debug)]
pub(crate) struct Painter {
    prompt: String,
    /// One ASCII byte per visible prompt column.
    cont: String,
    placeholder: Option<String>,
    max_rows: usize,
    caps: Caps,
    width: usize,
    height: usize,
    /// First visible screen row, counted from the top of buffer row 0.
    wtop: usize,
    /// Visible screen rows of the last full frame; `None` forces a full repaint.
    shown: Option<(usize, usize)>,
    /// `(cursor, column)` left by the last vertical motion: while the cursor is
    /// still there, the next one aims for the same column (so crossing a short
    /// row does not lose it). Any other cursor change ends the run by itself.
    goal: Option<(usize, usize)>,
    /// Terminal cursor, relative to the region's top-left.
    cursor: Pos,
    /// End of the last painted row.
    last: Pos,
    /// Final frame: no placeholder.
    done: bool,
    /// Layout cache: where each buffer row ends. Cleared when the width changes.
    rows: Vec<Pos>,
    /// Suggestions painted under the input (not in the final frame).
    pub(crate) menu: Menu,
    /// The last frame painted suggestion rows below the input.
    menu_shown: bool,
    scratch: String,
    frame: String,
}

impl Painter {
    pub(crate) const fn new() -> Self {
        Self {
            prompt: String::new(),
            cont: String::new(),
            placeholder: None,
            max_rows: DEFAULT_MAX_ROWS,
            caps: Caps::PLAIN,
            width: 80,
            height: 24,
            wtop: 0,
            shown: None,
            goal: None,
            cursor: Pos::ORIGIN,
            last: Pos::ORIGIN,
            done: false,
            rows: Vec::new(),
            menu: Menu::new(),
            menu_shown: false,
            scratch: String::new(),
            frame: String::new(),
        }
    }

    pub(crate) fn set_placeholder(&mut self, text: Option<String>) {
        self.placeholder = text.filter(|p| !p.is_empty());
    }

    pub(crate) fn set_max_rows(&mut self, rows: usize) {
        self.max_rows = rows.max(1);
    }

    /// Start a session at the terminal cursor's row.
    pub(crate) fn begin(&mut self, prompt: &str, caps: Caps, (width, height): (usize, usize)) {
        if self.prompt != prompt {
            self.prompt.clear();
            self.prompt.push_str(prompt);
            continuation(prompt, &mut self.cont);
        }
        self.caps = caps;
        self.width = width.max(1);
        self.height = height.max(1);
        self.wtop = 0;
        self.goal = None;
        self.last = Pos::ORIGIN;
        self.done = false;
        self.menu.close();
        self.rows.clear();
        self.frame.clear();
        self.forget();
    }

    pub(crate) fn frame(&self) -> &str {
        &self.frame
    }

    pub(crate) fn clear_frame(&mut self) {
        self.frame.clear();
    }

    pub(crate) fn push(&mut self, s: &str) {
        self.frame.push_str(s);
    }

    /// OSC 133 `D`: previous command finished (only after an earlier `C`).
    pub(crate) fn mark_finished(&mut self, status: i32) {
        if self.caps.osc133 {
            let _ = write!(self.frame, "\x1b]133;D;{status}\x07");
        }
    }

    /// OSC 133 `C`: input accepted, command output starts.
    pub(crate) fn mark_executed(&mut self) {
        if self.caps.osc133 {
            self.frame.push_str("\x1b]133;C\x07");
        }
    }

    /// Rows a page motion moves.
    pub(crate) fn page_rows(&self) -> usize {
        self.budget().saturating_sub(1).max(1)
    }

    /// Input rows: what the suggestion rows leave of the height, up to `max_rows`.
    fn budget(&self) -> usize {
        let free = self.height.saturating_sub(self.menu_rows());
        self.max_rows.min(free).max(1)
    }

    /// Suggestion rows this frame shows (none in the final frame).
    fn menu_rows(&self) -> usize {
        if self.done {
            return 0;
        }
        let n = self.menu.items.len().min(menu::MAX_ROWS);
        n.min(self.height.saturating_sub(1))
    }

    /// Bring the layout cache up to date; returns the cursor's buffer row and its
    /// position within that row. Unedited rows cost nothing; the cursor costs one
    /// layout of its row up to the cursor (free for ASCII).
    fn measure(&mut self, line: &mut LineBuf) -> (usize, Pos) {
        let unchanged = line.take_unchanged();
        let text = line.text();
        let (width, prefix) = (self.width, self.cont.len());

        let total = memchr::memchr_iter(b'\n', text.as_bytes()).count() + 1;
        let cached = self.rows.len();
        let head = unchanged.head.min(cached).min(total);
        let tail = unchanged.tail.min(cached - head).min(total - head);
        let edited = total - tail - head;
        self.rows.splice(
            head..cached - tail,
            std::iter::repeat_n(Pos::ORIGIN, edited),
        );
        for (i, body) in text.split('\n').enumerate().skip(head).take(edited) {
            self.rows[i] = layout(prefix, body, width);
        }

        let crow = line.cursor_row();
        let start = buffer::line_start(text, line.cursor);
        let body = &text[start..buffer::line_end(text, line.cursor)];
        (crow, cursor_pos(prefix, body, line.cursor - start, width))
    }

    /// Screen row where buffer row `i` starts, counted from buffer row 0.
    fn row_top(&self, i: usize) -> usize {
        self.rows[..i].iter().map(|p| p.rows()).sum()
    }

    /// Visible screen rows around screen row `cur` of `total`, stable across
    /// calls: scrolls only as far as needed to show `cur`, and leaves no budget
    /// unused while content above is hidden.
    fn window(&self, cur: usize, total: usize) -> (usize, usize) {
        let budget = self.budget();
        let mut top = self.wtop.min(cur);
        if cur >= top + budget {
            top = cur + 1 - budget;
        }
        top = top.min(total.saturating_sub(budget));
        (top, (top + budget).min(total))
    }

    /// Move the cursor up to `n` screen rows in `dir`, following soft wrap, to
    /// the run's goal column (see `goal`). `false` when already on the first /
    /// last screen row.
    pub(crate) fn move_rows(&mut self, line: &mut LineBuf, n: usize, dir: Dir) -> bool {
        let (mut crow, cpos) = self.measure(line);
        let col = match self.goal {
            Some((at, col)) if at == line.cursor => col,
            _ => cpos.col,
        };
        let mut srow = cpos.row;
        let mut moved = false;
        for _ in 0..n {
            match dir {
                Dir::Up if srow > 0 => srow -= 1,
                Dir::Up if crow > 0 => {
                    crow -= 1;
                    srow = self.rows[crow].row;
                }
                Dir::Down if srow < self.rows[crow].row => srow += 1,
                Dir::Down if crow + 1 < self.rows.len() => {
                    crow += 1;
                    srow = 0;
                }
                _ => break,
            }
            moved = true;
        }
        if moved {
            let r = buffer::row_range(line.text(), crow);
            let body = &line.text()[r.clone()];
            let t = Pos { row: srow, col };
            line.cursor = r.start + offset_at(self.cont.len(), body, self.width, t);
            self.goal = Some((line.cursor, col));
        }
        moved
    }

    /// Repaint as much as `repaint` asks; a cursor-only repaint becomes a full one
    /// when the visible window has to scroll.
    pub(crate) fn render(&mut self, line: &mut LineBuf, helper: &impl Helper, repaint: Repaint) {
        if repaint == Repaint::Nothing {
            return;
        }
        let (crow, cpos) = self.measure(line);
        let cur = self.row_top(crow) + cpos.row;
        let all = self.row_top(self.rows.len());
        let (wtop, wend) = self.window(cur, all);
        let target = Pos {
            row: cur - wtop,
            col: cpos.col,
        };
        if repaint == Repaint::Cursor && self.shown == Some((wtop, wend)) {
            self.move_to(target);
            return;
        }

        let text = line.text();
        let (width, prefix) = (self.width, self.cont.len());
        let mut f = std::mem::take(&mut self.frame);
        if self.caps.sync {
            f.push_str("\x1b[?2026h");
        }
        f.push_str("\x1b[?25l");
        if self.cursor.row > 0 {
            let _ = write!(f, "\x1b[{}A", self.cursor.row);
        }
        f.push_str("\r\x1b[J");

        let mut gutter_shown = false;
        let mut to = 0usize;
        for (i, body) in text.split('\n').enumerate() {
            let row_end = self.rows[i];
            let n = row_end.rows();
            // This buffer row covers screen rows `from..to`.
            let from = to;
            to += n;
            if to <= wtop {
                continue;
            }
            if from >= wend {
                break;
            }
            // Its screen rows `k0..k1` are inside the window.
            let k0 = wtop.saturating_sub(from);
            let k1 = (wend - from).min(n);
            if from > wtop {
                f.push_str("\r\n");
            }
            let a = if k0 == 0 {
                0
            } else {
                row_start(prefix, body, width, k0)
            };
            // A row clipped at the top continues mid-row, with no gutter.
            if k0 == 0 {
                // First gutter under hidden rows; last gutter above hidden rows.
                let above = wtop > 0 && !gutter_shown;
                let below = wend < all && to >= wend;
                let mark = match (above, below) {
                    (true, true) => Some('↕'),
                    (true, false) => Some('↑'),
                    (false, true) => Some('↓'),
                    (false, false) => None,
                };
                self.lead(&mut f, i, text, mark);
                gutter_shown = true;
            }
            let b = if k1 == n {
                body.len()
            } else {
                row_start(prefix, body, width, k1)
            };
            self.scratch.clear();
            display::visible(&body[a..b], &mut self.scratch);
            helper.highlight(&self.scratch, &mut f);

            if k1 == n && row_end.row > k0 && row_end.col == 0 {
                // Ended exactly at the margin: leave pending-wrap for a real row.
                f.push_str("\r\n");
            }
            self.last = Pos {
                row: from + k1 - 1 - wtop,
                // A row clipped at the bottom ends in (or wrapping from) the last column.
                col: if k1 == n { row_end.col } else { width - 1 },
            };
        }
        // Suggestions: one row each under the input, the selection in reverse
        // video, clipped short of the last column so no row wraps.
        let rows = self.menu_rows();
        let room = width.saturating_sub(3);
        for (item, selected) in self.menu.visible(rows) {
            self.scratch.clear();
            display::visible(item.trim_end(), &mut self.scratch);
            let label = &self.scratch[..display::col_to_offset(&self.scratch, room)];
            let (on, off) = if selected { (REVERSE, RESET) } else { ("", "") };
            let _ = write!(f, "\r\n{on} {label} {off}");
        }
        self.menu_shown = rows > 0;
        self.frame = f;
        self.cursor = Pos {
            row: self.last.row + rows,
            col: self.last.col,
        };
        self.wtop = wtop;
        self.shown = Some((wtop, wend));
        self.move_to(target);
        self.frame.push_str("\x1b[?25h");
        if self.caps.sync {
            self.frame.push_str("\x1b[?2026l");
        }
    }

    /// What precedes buffer row `i` of `text`: the prompt (and placeholder) on
    /// row 0, else the continuation gutter, its first cell replaced by `mark`
    /// for hidden rows. Then the OSC 133 marks around it.
    fn lead(&self, f: &mut String, i: usize, text: &str, mark: Option<char>) {
        if i == 0 {
            if self.caps.osc133 {
                let cl = if self.rows.len() > 1 { "w" } else { "line" };
                let _ = write!(f, "\x1b]133;A;cl={cl}\x07");
            }
            f.push_str(&self.prompt);
            let hint = text.is_empty() && !self.done;
            if let Some(ph) = self.placeholder.as_deref().filter(|_| hint) {
                let room = self.width - 1 - self.cont.len() % self.width;
                let ph = &ph[..display::col_to_offset(ph, room)];
                if !ph.is_empty() {
                    let _ = write!(f, "{PLACEHOLDER}{ph}{RESET}");
                }
            }
        } else {
            if self.caps.osc133 {
                f.push_str("\x1b]133;A;k=s\x07");
            }
            match mark.filter(|_| !self.cont.is_empty()) {
                Some(m) => {
                    let _ = write!(f, "{DIM}{m}{RESET}{}", &self.cont[1..]);
                }
                None => f.push_str(&self.cont),
            }
        }
        if self.caps.osc133 {
            f.push_str("\x1b]133;B\x07");
        }
    }

    fn move_to(&mut self, t: Pos) {
        let f = &mut self.frame;
        if t.row < self.cursor.row {
            let _ = write!(f, "\x1b[{}A", self.cursor.row - t.row);
        } else if t.row > self.cursor.row {
            let _ = write!(f, "\x1b[{}B", t.row - self.cursor.row);
        }
        let _ = write!(f, "\x1b[{}G", t.col + 1);
        self.cursor = t;
    }

    /// Final frame (no placeholder), then park below the region with `suffix`.
    pub(crate) fn finish(&mut self, line: &mut LineBuf, helper: &impl Helper, suffix: &str) {
        self.done = true;
        self.render(line, helper, Repaint::Full);
        self.leave(suffix);
    }

    /// Move below the region (e.g. before suspending); the next frame starts fresh there.
    pub(crate) fn leave(&mut self, suffix: &str) {
        self.move_to(self.last);
        if std::mem::take(&mut self.menu_shown) {
            self.frame.push_str("\x1b[J");
        }
        self.frame.push_str(suffix);
        self.frame.push_str("\r\n");
        self.forget();
    }

    /// Forget the drawn region: the next frame starts at the cursor's row.
    fn forget(&mut self) {
        self.cursor = Pos::ORIGIN;
        self.shown = None;
    }

    pub(crate) fn clear_screen(&mut self) {
        self.frame.push_str("\x1b[H\x1b[2J");
        self.forget();
    }

    /// Hosts reflow soft-wrapped rows on resize. Recompute the cursor
    /// position at the new width using the last painted `line`.
    pub(crate) fn resize(&mut self, line: &mut LineBuf, (width, height): (usize, usize)) {
        // The text drawn at the window's top-left, from the old layout: buffer
        // row `ti`, byte `off` (its last painted frame is still on screen).
        let prefix = self.cont.len();
        let (mut ti, mut from) = (0, 0);
        while ti + 1 < self.rows.len() && from + self.rows[ti].rows() <= self.wtop {
            from += self.rows[ti].rows();
            ti += 1;
        }
        let r = buffer::row_range(line.text(), ti);
        let off = row_start(
            prefix,
            &line.text()[r.clone()],
            self.width,
            self.wtop - from,
        );

        self.width = width.max(1);
        self.height = height.max(1);
        self.rows.clear();
        let (crow, cpos) = self.measure(line);
        let cur = self.row_top(crow) + cpos.row;
        // Where that text lands after the host's reflow.
        let body = &line.text()[r];
        let top = self.row_top(ti) + cursor_pos(prefix, body, off, self.width).row;
        self.wtop = top.min(cur);
        self.cursor = Pos {
            // The region cannot start above the screen.
            row: (cur - self.wtop).min(self.height - 1),
            col: cpos.col,
        };
        self.shown = None;
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::layout;

    /// Layout properties for one ASCII row: the end column is inside the width,
    /// rows grow by whole widths, and appending one column never moves the end back.
    pub(super) fn ascii_layout(prefix: usize, len: usize, width: usize) {
        const ROW: &str = "abcdefghijklmnop";
        let body = &ROW[..len];
        let end = layout(prefix, body, width);
        assert!(end.col < width, "end col {} at width {width}", end.col);
        assert_eq!(
            end.row * width + end.col,
            prefix + len,
            "columns are conserved"
        );
        if len < ROW.len() {
            let next = layout(prefix, &ROW[..=len], width);
            assert!(
                (next.row, next.col) > (end.row, end.col),
                "appending advances: {end:?} → {next:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn painter(prompt: &str, width: usize) -> Painter {
        session(prompt, None, DEFAULT_MAX_ROWS, Caps::PLAIN, width)
    }

    fn session(
        prompt: &str,
        placeholder: Option<&str>,
        max_rows: usize,
        caps: Caps,
        width: usize,
    ) -> Painter {
        let mut p = Painter::new();
        p.set_placeholder(placeholder.map(str::to_owned));
        p.set_max_rows(max_rows);
        p.begin(prompt, caps, (width, 24));
        p
    }

    fn frame(p: &mut Painter, line: &mut LineBuf, repaint: Repaint) -> String {
        p.render(line, &(), repaint);
        let f = p.frame().to_owned();
        p.clear_frame();
        f
    }

    fn gutter(prompt: &str) -> String {
        let mut out = String::from("stale");
        continuation(prompt, &mut out);
        out
    }

    #[test]
    fn continuation_gutter() {
        assert_eq!(gutter("> "), ". ");
        assert_eq!(gutter("\x1b[1m>>\x1b[0m "), ".. ");
        assert_eq!(gutter("\x1b]0;title\x07$ "), ". ");
        assert_eq!(gutter("\x1b]8;;http://x\x1b\\ln\x1b]8;;\x1b\\ "), ".. ");
        assert_eq!(gutter("你 "), ".. ");
    }

    #[test]
    fn layout_ascii_wrap() {
        // 2 + 12 = 14 cols at width 10 → ends at (1,4); cursor after 3 bytes at (0,5).
        assert_eq!(layout(2, "abcdefghijkl", 10), Pos { row: 1, col: 4 });
        assert_eq!(layout(2, "abc", 10), Pos { row: 0, col: 5 });
        // Exact fill → end on a fresh row.
        assert_eq!(layout(2, "abcdefgh", 10), Pos { row: 1, col: 0 });
        assert_eq!(layout(0, "", 10), Pos::ORIGIN);
        for (prefix, len, width) in [(0, 0, 1), (3, 16, 4), (7, 9, 8), (2, 5, 80)] {
            checks::ascii_layout(prefix, len, width);
        }
    }

    #[test]
    fn layout_wide_char_wraps_early() {
        // "> ab" fills 4 of 5 cols; '你' (2 cols) cannot fit → next row.
        assert_eq!(layout(2, "ab你", 5), Pos { row: 1, col: 2 });
        assert_eq!(layout(2, "ab", 5), Pos { row: 0, col: 4 });
        // Tabs count TAB_COLS.
        assert_eq!(layout(0, "\tx", 80).col, display::TAB_COLS + 1);
    }

    #[test]
    fn wrapped_line_frame_and_cursor_moves() {
        let mut p = painter("> ", 10);
        let mut line = LineBuf::new("abcdefghijkl", 12);
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?25l\r\x1b[J> abcdefghijkl\x1b[5G\x1b[?25h"
        );
        // Cursor-only motion back onto the first screen row.
        line.cursor = 2;
        assert_eq!(frame(&mut p, &mut line, Repaint::Cursor), "\x1b[1A\x1b[5G");
        // Full repaint starts from the region top (cursor is on row 0 now).
        line.cursor = 12;
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?25l\r\x1b[J> abcdefghijkl\x1b[5G\x1b[?25h"
        );
        // Next full repaint must climb one row first.
        assert!(frame(&mut p, &mut line, Repaint::Full).starts_with("\x1b[?25l\x1b[1A\r\x1b[J"));
        assert_eq!(frame(&mut p, &mut line, Repaint::Nothing), "");
    }

    #[test]
    fn exact_fill_breaks_line_explicitly() {
        let mut p = painter("> ", 10);
        let mut line = LineBuf::new("abcdefgh", 8);
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?25l\r\x1b[J> abcdefgh\r\n\x1b[1G\x1b[?25h"
        );
        assert!(frame(&mut p, &mut line, Repaint::Full).starts_with("\x1b[?25l\x1b[1A\r"));
    }

    #[test]
    fn multiline_rows_and_osc133() {
        let caps = Caps::for_term(None);
        let mut p = session("> ", None, 8, caps, 80);
        let mut line = LineBuf::new("ab\ncd", 5);
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\
             \x1b]133;A;cl=w\x07> \x1b]133;B\x07ab\r\n\
             \x1b]133;A;k=s\x07. \x1b]133;B\x07cd\
             \x1b[5G\x1b[?25h\x1b[?2026l"
        );
        p.finish(&mut line, &(), "");
        p.mark_executed();
        assert!(p.frame().ends_with("\r\n\x1b]133;C\x07"), "{:?}", p.frame());
        assert_eq!(Caps::for_term(Some(OsStr::new("linux"))), Caps::PLAIN);
    }

    #[test]
    fn suggestions_paint_below_and_clear_on_finish() {
        let mut p = painter("> ", 20);
        let mut line = LineBuf::new("@s", 2);
        p.menu.items = vec!["src/".into(), "src/main.rs ".into()];
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?25l\r\x1b[J> @s\r\n\x1b[7m src/ \x1b[0m\r\n src/main.rs \x1b[2A\x1b[5G\x1b[?25h"
        );
        // The cursor is back on the input row: the next frame climbs nothing.
        assert!(frame(&mut p, &mut line, Repaint::Full).starts_with("\x1b[?25l\r\x1b[J"));
        p.finish(&mut line, &(), "");
        let f = p.frame().to_owned();
        assert!(!f.contains("src/"), "final frame has no suggestions: {f:?}");
        // Short terminal: suggestion rows leave at least one input row.
        let mut p = session("> ", None, 8, Caps::PLAIN, 20);
        p.begin("> ", Caps::PLAIN, (20, 2));
        p.menu.items = vec!["a".into(), "b".into(), "c".into()];
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert_eq!(
            f.matches("\r\n").count(),
            1,
            "one suggestion row fits: {f:?}"
        );
    }

    #[test]
    fn placeholder_fits_and_cursor_stays_at_prompt() {
        let mut p = session("> ", Some("message"), 8, Caps::PLAIN, 6);
        let mut line = LineBuf::default();
        // 6 cols - 2 prompt - 1 spare = 3 visible placeholder cols.
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?25l\r\x1b[J> \x1b[2;3mmes\x1b[0m\x1b[3G\x1b[?25h"
        );
        p.finish(&mut line, &(), "");
        assert!(!p.frame().contains("mes"), "{:?}", p.frame());
    }

    #[test]
    fn window_scrolls_by_screen_rows() {
        let mut p = session("> ", None, 3, Caps::PLAIN, 80);
        let text = "0\n1\n2\n3\n4\n5\n6\n7\n8\n9";
        let at = |c: char| text.find(c).expect("digit in text");
        let mut line = LineBuf::new(text, at('7'));
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert_eq!(p.shown, Some((5, 8)));
        assert!(
            f.contains("\x1b[2m↑\x1b[0m 5") && f.contains("\x1b[2m↓\x1b[0m 7"),
            "{f:?}"
        );
        // Cursor up inside the window: no scroll, cursor-only frame.
        line.cursor = at('6');
        assert_eq!(frame(&mut p, &mut line, Repaint::Cursor), "\x1b[1A\x1b[3G");
        // Above the window: scrolls up by one.
        line.cursor = at('4');
        frame(&mut p, &mut line, Repaint::Cursor);
        assert_eq!(p.shown, Some((4, 7)));
        // A wrapped row eats budget: at width 4 the long row needs 4 screen rows
        // (3 full + the empty one after the margin); only its tail fits.
        let text = "0\n1234567890\n2";
        let mut p = session("> ", None, 3, Caps::PLAIN, 4);
        let mut line = LineBuf::new(text, text.len());
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert_eq!(p.shown, Some((3, 6)));
        assert_eq!(
            f,
            "\x1b[?25l\r\x1b[J7890\r\n\r\n\x1b[2m↑\x1b[0m 2\x1b[4G\x1b[?25h"
        );
    }

    #[test]
    fn row_taller_than_budget_is_clipped() {
        // 2 + 30 cols at width 10 = 4 screen rows; budget 2.
        let body = "abcdefghijklmnopqrstuvwxyz0123";
        let mut p = session("> ", None, 2, Caps::PLAIN, 10);
        let mut line = LineBuf::new(body, body.len());
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert_eq!(p.shown, Some((2, 4)));
        // Only rows 2 and 3 of the wrap (`stuvwxyz01`, `23`), soft-wrapped.
        assert_eq!(f, "\x1b[?25l\r\x1b[Jstuvwxyz0123\x1b[3G\x1b[?25h");
        // Back to the start: the prompt row and the next one.
        line.cursor = 0;
        let f = frame(&mut p, &mut line, Repaint::Cursor);
        assert_eq!(p.shown, Some((0, 2)));
        assert!(f.contains("> abcdefghijklmnopqr\x1b[1A\x1b[3G"), "{f:?}");
    }

    #[test]
    fn vertical_motion_follows_soft_wrap() {
        let mut p = painter("> ", 10);
        // Row 0 wraps into 3 screen rows: `> abcdefgh` / `ijklmnopqr` / `st`.
        let mut line = LineBuf::new("abcdefghijklmnopqrst\nxy", 5);
        frame(&mut p, &mut line, Repaint::Full);
        // Down stays in the same buffer row: column 7 on screen row 1 → `p`.
        assert!(p.move_rows(&mut line, 1, Dir::Down));
        assert_eq!(line.cursor, 15);
        // Down onto the short last screen row: clamps to its end.
        assert!(p.move_rows(&mut line, 1, Dir::Down));
        assert_eq!(line.cursor, 20);
        // Down into the next buffer row, still aiming for column 7 → end of `xy`.
        assert!(p.move_rows(&mut line, 1, Dir::Down));
        assert_eq!(line.cursor, 23);
        assert!(!p.move_rows(&mut line, 1, Dir::Down), "last row");
        // Up again restores the goal column on the full row.
        assert!(p.move_rows(&mut line, 2, Dir::Up));
        assert_eq!(line.cursor, 15);
        assert!(p.move_rows(&mut line, 5, Dir::Up));
        assert_eq!(line.cursor, 5);
        assert!(!p.move_rows(&mut line, 1, Dir::Up), "first row");
    }

    #[test]
    fn vertical_motion_at_margin_and_wide_chars() {
        // `> abcdefgh` fills the row exactly; the end shows on the next row.
        let mut p = painter("> ", 10);
        let mut line = LineBuf::new("abcdefgh", 8);
        frame(&mut p, &mut line, Repaint::Full);
        assert!(p.move_rows(&mut line, 1, Dir::Up));
        assert_eq!(line.cursor, 0, "column 0 is in the prompt → first cell");
        p.goal = Some((line.cursor, 9));
        assert!(p.move_rows(&mut line, 1, Dir::Down));
        assert_eq!(line.cursor, 8, "back to the end");
        assert!(p.move_rows(&mut line, 1, Dir::Up));
        assert_eq!(line.cursor, 7, "before `h`, not after it on the next row");

        // `> ab` then `你` cannot fit the last column: it starts the next row,
        // and the cursor before it is shown there, not in the gap.
        let mut p = painter("> ", 5);
        let mut line = LineBuf::new("ab你c", 2);
        frame(&mut p, &mut line, Repaint::Full);
        assert_eq!(p.cursor, Pos { row: 1, col: 0 });
        assert!(p.move_rows(&mut line, 1, Dir::Up));
        assert_eq!(line.cursor, 0, "column 0 → first cell after the prompt");
        p.goal = Some((line.cursor, 1));
        assert!(p.move_rows(&mut line, 1, Dir::Down));
        assert_eq!(line.cursor, 2, "inside the wide char → its start");
    }

    #[test]
    fn layout_cache_follows_edits() {
        let mut p = painter("> ", 10);
        let mut line = LineBuf::new("abc\nlong row here\nz", 0);
        frame(&mut p, &mut line, Repaint::Full);
        assert_eq!(p.rows.len(), 3);
        // Edit the middle row; a newline insert shifts the rows after it.
        line.cursor = 8;
        line.insert('\n');
        line.cursor = line.text().len();
        line.insert_str("你好你好你好");
        frame(&mut p, &mut line, Repaint::Full);
        // Prompt and gutter are both 2 columns wide.
        let fresh: Vec<Pos> = line.text().split('\n').map(|b| layout(2, b, 10)).collect();
        assert_eq!(p.rows, fresh);
        // Cursor-only frames measure nothing new.
        line.cursor = 0;
        frame(&mut p, &mut line, Repaint::Cursor);
        assert_eq!(p.rows, fresh);
    }

    #[test]
    fn resize_rederives_cursor_row() {
        let mut p = painter("> ", 80);
        let mut line = LineBuf::new("abcdefghijkl", 12);
        frame(&mut p, &mut line, Repaint::Full);
        p.resize(&mut line, (10, 24));
        assert!(frame(&mut p, &mut line, Repaint::Full).starts_with("\x1b[?25l\x1b[1A\r\x1b[J"));
    }

    #[test]
    fn begin_reuses_prompt_state() {
        let mut p = painter("> ", 80);
        let mut line = LineBuf::new("ab\ncd", 0);
        frame(&mut p, &mut line, Repaint::Full);
        p.begin("> ", Caps::PLAIN, (80, 24));
        assert_eq!(p.cont, ". ");
        assert!(p.rows.is_empty(), "rows are per session");
        p.begin("$$$ ", Caps::PLAIN, (80, 24));
        assert_eq!(p.cont, "... ");
    }

    #[test]
    fn control_chars_never_reach_the_terminal() {
        let mut p = painter("> ", 80);
        let mut line = LineBuf::new("a\x1b[2Jb\tc", 0);
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert!(f.contains("> a?[2Jb    c"), "{f:?}");
    }
}

#[cfg(kani)]
mod verify {
    use super::{checks, layout};

    /// ASCII layout properties for every prefix, length and width in range.
    #[kani::proof]
    #[kani::unwind(17)]
    fn ascii_layout() {
        let (prefix, len, width): (usize, usize, usize) = (kani::any(), kani::any(), kani::any());
        kani::assume(prefix <= 64 && len <= 16 && (1..=64).contains(&width));
        checks::ascii_layout(prefix, len, width);
    }

    /// Width 0 is treated as 1 and never divides by zero.
    #[kani::proof]
    fn zero_width_is_safe() {
        let prefix: usize = kani::any();
        kani::assume(prefix <= 1 << 20);
        let p = layout(prefix, "", 0);
        assert_eq!(p.row, prefix, "one column per row");
    }
}
