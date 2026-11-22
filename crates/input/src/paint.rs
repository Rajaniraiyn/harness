//! Frame painter. Every repaint is one `String` the platform layer writes with a
//! single syscall; [`Painter`] tracks only where the terminal cursor is relative to
//! the top of the region it owns.
//!
//! Layout follows terminal soft-wrap exactly: a grapheme that does not fit the
//! remaining columns moves to the next screen row (wide chars leave a gap), but
//! a tab, painted as spaces, wraps space by space as the host wraps them; a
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
use std::ops::Range;

use super::buffer::{self, Dir, LineBuf};
use super::menu::{self, Menu};
use super::{display, grapheme};

/// Default screen-row budget.
pub(crate) const DEFAULT_MAX_ROWS: usize = 8;

/// Gutter marks for rows hidden (above, below): none, `↓`, `↑`, `↕`.
const HIDDEN_MARKS: [Option<char>; 4] = [None, Some('↓'), Some('↑'), Some('↕')];

/// SGR that follows the host palette (16-color indexes + attributes). Strings
/// are empty when color is off so paint sites stay branch-free and frames stay
/// small under `NO_COLOR`.
#[derive(Clone, Copy, Debug)]
struct Style {
    reset: &'static str,
    dim: &'static str,
    placeholder: &'static str,
    /// Attached `@` mention: bold theme cyan (solid chip).
    token: &'static str,
    /// Open `@` query while suggesting: underline + cyan (incomplete; reverse
    /// is reserved for the selected menu row so the two never compete).
    active: &'static str,
    /// Selected suggestion row: reverse video (theme fg/bg swap).
    sel: &'static str,
    /// Detail on the selected row: dim + reverse.
    sel_dim: &'static str,
    /// Matched characters in a suggestion: bold.
    mark: &'static str,
}

impl Style {
    const OFF: Self = Self {
        reset: "",
        dim: "",
        placeholder: "",
        token: "",
        active: "",
        sel: "",
        sel_dim: "",
        mark: "",
    };

    /// Semantic ANSI — palette indexes + attributes only, so themes map them.
    /// Same vocabulary terminals already use: underline = incomplete, bold =
    /// committed, reverse = selection (menu only).
    const ON: Self = Self {
        reset: "\x1b[0m",
        dim: "\x1b[2m",
        placeholder: "\x1b[2;3m",
        token: "\x1b[1;36m",
        active: "\x1b[4;36m",
        sel: "\x1b[7m",
        sel_dim: "\x1b[2;7m",
        mark: "\x1b[1m",
    };
}

/// Optional escape families. Basic cursor motion / erase (VT100) is always assumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Caps {
    pub(crate) osc133: bool,
    pub(crate) sync: bool,
    /// Emit SGR; off when `NO_COLOR` is set.
    pub(crate) color: bool,
}

impl Caps {
    /// No optional families and no SGR.
    pub(crate) const PLAIN: Self = Self {
        osc133: false,
        sync: false,
        color: false,
    };

    /// From `$TERM` and `$NO_COLOR`: Linux VT skips OSC (it prints payloads);
    /// `NO_COLOR` skips SGR; otherwise OSC 133 + sync + palette SGR.
    /// `TERM=dumb` never reaches here — [`crate::Editor`] rejects it up front.
    pub(crate) fn for_term(term: Option<&OsStr>) -> Self {
        Self::for_env(term, std::env::var_os("NO_COLOR"))
    }

    /// `for_term` with an injectable `NO_COLOR` value (tests).
    pub(crate) fn for_env(term: Option<&OsStr>, no_color: Option<std::ffi::OsString>) -> Self {
        let linux = term.is_some_and(|t| t == "linux");
        let color = no_color.is_none_or(|v| v.is_empty());
        Self {
            osc133: !linux,
            sync: !linux,
            color,
        }
    }

    fn style(self) -> Style {
        if self.color { Style::ON } else { Style::OFF }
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
    it: grapheme::Indices<'a>,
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
        // Does not fit the rest of the row: the host wraps it, leaving a gap.
        // A tab's spaces wrap one by one instead.
        if p.col > 0 && p.col + gw > self.w && g != "\t" {
            *p = Pos {
                row: p.row + 1,
                col: 0,
            };
        }
        let start = *p;
        p.col += gw;
        if p.col >= self.w {
            *p = Pos {
                row: p.row + p.col / self.w,
                col: p.col % self.w,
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
        it: grapheme::indices(body),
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

/// Byte offset of the first boundary on screen row `k` or later of `body`,
/// and how many columns from the start of row `k` come before it: none, but
/// for the spaces a tab wrapped onto row `k`.
fn row_start(prefix: usize, body: &str, width: usize, k: usize) -> (usize, usize) {
    let w = width.max(1);
    cells(prefix, body, width)
        .find(|&(_, p)| p.row >= k)
        .map_or((body.len(), 0), |(i, p)| (i, (p.row - k) * w + p.col))
}

/// The grapheme boundary of `body` shown on screen row `t.row` nearest column
/// `t.col` without passing it (the row's first when `t.col` is before it). The
/// boundary after a row filled to the margin shows on the next row, so the
/// cursor stops before that row's last cell, as hosts' editors do.
fn offset_at(prefix: usize, body: &str, width: usize, t: Pos) -> usize {
    let mut from_row = cells(prefix, body, width).skip_while(|&(_, p)| p.row < t.row);
    let Some((first, p)) = from_row.next() else {
        return body.len();
    };
    if p.row > t.row {
        return first;
    }
    from_row
        .take_while(|&(_, p)| p.row == t.row && p.col <= t.col)
        .last()
        .map_or(first, |(i, _)| i)
}

/// Same-width gutter for continuation rows: prompt graphemes → `.`, whitespace kept.
fn continuation(prompt: &str, out: &mut String) {
    out.clear();
    for g in grapheme::graphemes(&display::strip_escapes(prompt)) {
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

/// Paints one editing session at a time; reused across `read_line` calls so its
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
    /// A row as painted, when its tokens make it differ from the text.
    row_buf: String,
    /// Suggestions painted under the input (not in the final frame).
    pub(crate) menu: Menu,
    /// The last frame painted suggestion rows below the input.
    menu_shown: bool,
    frame: String,
}

impl Painter {
    pub(crate) fn new() -> Self {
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
            row_buf: String::new(),
            menu: Menu::default(),
            menu_shown: false,
            frame: String::new(),
        }
    }

    pub(crate) fn set_placeholder(&mut self, text: Option<String>) {
        self.placeholder = text.filter(|p| !p.is_empty());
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

    /// OSC 133 `D`: previous command finished (only after an earlier `C`),
    /// with its exit status when the caller reported one.
    pub(crate) fn mark_finished(&mut self, status: Option<i32>) {
        if self.caps.osc133 {
            match status {
                Some(status) => {
                    let _ = write!(self.frame, "\x1b]133;D;{status}\x07");
                }
                None => self.frame.push_str("\x1b]133;D\x07"),
            }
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
        let line = &*line;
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
        let mut buf = std::mem::take(&mut self.row_buf);
        let rows = &mut self.rows[head..head + edited];
        for (end, r) in rows.iter_mut().zip(buffer::row_ranges(text).skip(head)) {
            *end = layout(prefix, painted(line, r, &mut buf), width);
        }
        let r = buffer::line_start(text, line.cursor)..buffer::line_end(text, line.cursor);
        let at = to_painted(line, r.clone(), line.cursor);
        let pos = cursor_pos(prefix, painted(line, r, &mut buf), at, width);
        self.row_buf = buf;
        (line.cursor_row(), pos)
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
        let (crow, cpos) = self.measure(line);
        let col = match self.goal {
            Some((at, col)) if at == line.cursor => col,
            _ => cpos.col,
        };
        // One screen row on in `dir`, as (buffer row, screen row within it).
        let rows = &self.rows;
        let step = |&(crow, srow): &(usize, usize)| match dir {
            Dir::Up if srow > 0 => Some((crow, srow - 1)),
            Dir::Up if crow > 0 => Some((crow - 1, rows[crow - 1].row)),
            Dir::Down if srow < rows[crow].row => Some((crow, srow + 1)),
            Dir::Down if crow + 1 < rows.len() => Some((crow + 1, 0)),
            _ => None,
        };
        let steps = std::iter::successors(Some((crow, cpos.row)), step);
        let Some((crow, srow)) = steps.skip(1).take(n).last() else {
            return false;
        };
        let r = buffer::row_range(line.text(), crow);
        let mut buf = std::mem::take(&mut self.row_buf);
        let body = painted(line, r.clone(), &mut buf);
        let t = Pos { row: srow, col };
        let at = offset_at(self.cont.len(), body, self.width, t);
        let pos = to_buffer(line, r, at);
        self.row_buf = buf;
        line.set_cursor(pos);
        self.goal = Some((line.cursor, col));
        true
    }

    /// Repaint as much as `repaint` asks; a cursor-only repaint becomes a full one
    /// when the visible window has to scroll.
    pub(crate) fn render(&mut self, line: &mut LineBuf, repaint: Repaint) {
        if repaint == Repaint::Nothing {
            return;
        }
        let (wtop, wend, all, target) = self.visible_rows(line);
        if repaint == Repaint::Cursor && self.shown == Some((wtop, wend)) {
            self.move_to(target);
            return;
        }

        let line = &*line;
        let text = line.text();
        let (width, prefix) = (self.width, self.cont.len());
        let style = self.caps.style();
        let active = self.active_mention(line);
        let mut f = std::mem::take(&mut self.frame);
        let mut buf = std::mem::take(&mut self.row_buf);
        if self.caps.sync {
            f.push_str("\x1b[?2026h");
        }
        f.push_str("\x1b[?25l");
        if self.cursor.row > 0 {
            let _ = write!(f, "\x1b[{}A", self.cursor.row);
        }
        f.push_str("\r\x1b[J");

        let mut gutter_shown = false;
        // The buffer rows in the window, each covering screen rows `from..to`.
        let shown = buffer::row_ranges(text)
            .zip(spans(&self.rows))
            .enumerate()
            .skip_while(|(_, (_, s))| s.end <= wtop)
            .take_while(|(_, (_, s))| s.start < wend);
        for (i, (r, span)) in shown {
            let (from, to) = (span.start, span.end);
            let row_end = self.rows[i];
            let n = row_end.rows();
            let body = painted(line, r.clone(), &mut buf);
            // Its screen rows `k0..k1` are inside the window.
            let k0 = wtop.saturating_sub(from);
            let k1 = (wend - from).min(n);
            if from > wtop {
                f.push_str("\r\n");
            }
            let (a, spilled) = if k0 == 0 {
                (0, 0)
            } else {
                row_start(prefix, body, width, k0)
            };
            // A row clipped at the top continues mid-row, with no gutter.
            if k0 == 0 {
                // First gutter under hidden rows; last gutter above hidden rows.
                let above = wtop > 0 && !gutter_shown;
                let below = wend < all && to >= wend;
                let mark = HIDDEN_MARKS[usize::from(above) << 1 | usize::from(below)];
                self.lead(&mut f, i, text, mark, style);
                gutter_shown = true;
            }
            // The spaces of a tab begun on a hidden row above.
            f.extend(std::iter::repeat_n(' ', spilled));
            let (b, spills) = if k1 == n {
                (body.len(), 0)
            } else {
                row_start(prefix, body, width, k1)
            };
            let query = active_in_painted(line, r.clone(), active.as_ref());
            paint_run(
                &mut f,
                body,
                a..b,
                token_spans(line, r),
                query.as_ref(),
                style,
            );

            if k1 == n && row_end.row > k0 && row_end.col == 0 {
                // Ended exactly at the margin: leave pending-wrap for a real row.
                f.push_str("\r\n");
            }
            self.last = if k1 == n {
                Pos {
                    row: from + k1 - 1 - wtop,
                    col: row_end.col,
                }
            } else {
                clipped_end(from + k1 - wtop, spills, width)
            };
        }
        let rows = self.menu_rows();
        if rows > 0 {
            self.paint_menu(&mut f, line, &mut buf, rows, style);
        }
        self.menu_shown = rows > 0;
        self.row_buf = buf;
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

    /// The screen rows of the input to show (`wtop..wend` of `all`) and where the
    /// cursor lands inside them.
    fn visible_rows(&mut self, line: &mut LineBuf) -> (usize, usize, usize, Pos) {
        let (crow, cpos) = self.measure(line);
        let cur = self.row_top(crow) + cpos.row;
        let all = self.row_top(self.rows.len());
        let (wtop, wend) = self.window(cur, all);
        // With suggestions open, end the input window on the cursor's screen row
        // so the list sits directly under the active `@` instead of under later
        // multiline rows (those reappear when the list closes).
        let wend = if self.menu_rows() > 0 {
            (cur + 1).clamp(wtop + 1, wend)
        } else {
            wend
        };
        let target = Pos {
            row: cur - wtop,
            col: cpos.col,
        };
        (wtop, wend, all, target)
    }

    /// Buffer range of the open `@` query (`menu.start..cursor`), if any.
    fn active_mention(&self, line: &LineBuf) -> Option<Range<usize>> {
        if self.menu_rows() == 0 {
            return None;
        }
        let start = self.menu.start;
        let end = line.cursor;
        (start < end && end <= line.text().len() && line.text().is_char_boundary(start))
            .then_some(start..end)
    }

    /// Suggestion rows under the input, starting under the replaced text: the
    /// label with matched characters bold, the detail dimmed and trimmed from
    /// the left, the selection in reverse with a `›` marker, and `n/total` on
    /// the last row when the list scrolls. Every row stays short of the last
    /// column, so none wraps.
    fn paint_menu(
        &mut self,
        f: &mut String,
        line: &LineBuf,
        buf: &mut String,
        rows: usize,
        s: Style,
    ) {
        let text = line.text();
        let start = self.menu.start.min(text.len());
        let r = buffer::line_start(text, start)..buffer::line_end(text, start);
        let at = to_painted(line, r.clone(), start);
        let anchor = cursor_pos(self.cont.len(), painted(line, r, buf), at, self.width).col;
        let indent = anchor.min(self.width / 2);
        let room = self.width.saturating_sub(indent + 1);
        let (sel, total) = self.menu.position();
        // Only where it fits whole: a clipped or wrapping hint would move
        // the cursor off the row the painter counts.
        let hint = (total > rows)
            .then(|| format!(" {}/{total}", sel + 1))
            .filter(|h| h.len() <= room);
        let hint_cols = hint.as_deref().map_or(0, str::len);
        for (k, (item, selected)) in self.menu.visible(rows).enumerate() {
            let last = k + 1 == rows;
            let mut room = room.saturating_sub(if last { hint_cols } else { 0 });
            let (row, detail) = if selected {
                (s.sel, s.sel_dim)
            } else {
                ("", s.dim)
            };
            f.push_str("\r\n");
            f.extend(std::iter::repeat_n(' ', indent));
            f.push_str(row);
            if room > 0 {
                f.push(if selected { '›' } else { ' ' });
                room -= 1;
            }
            if room > 0 {
                f.push(' ');
                room -= 1;
            }
            room -= push_marked(
                f,
                &item.label,
                item.label_marks.iter().copied(),
                room,
                s,
                row,
            );
            if !item.detail.is_empty() && room > 2 {
                f.push_str("  ");
                f.push_str(detail);
                push_tail(f, &item.detail, &item.detail_marks, room - 2, s, detail);
                room = 0;
            }
            if selected && room > 0 {
                f.push(' ');
            }
            f.push_str(s.reset);
            if let Some(h) = hint.as_deref().filter(|_| last) {
                let _ = write!(f, "{}{h}{}", s.dim, s.reset);
            }
        }
    }

    /// What precedes buffer row `i` of `text`: the prompt (and placeholder) on
    /// row 0, else the continuation gutter, its first cell replaced by `mark`
    /// for hidden rows. Then the OSC 133 marks around it.
    fn lead(&self, f: &mut String, i: usize, text: &str, mark: Option<char>, s: Style) {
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
                    let _ = write!(f, "{}{ph}{}", s.placeholder, s.reset);
                }
            }
        } else {
            if self.caps.osc133 {
                f.push_str("\x1b]133;A;k=s\x07");
            }
            match mark.filter(|_| !self.cont.is_empty()) {
                Some(m) => {
                    let _ = write!(f, "{}{m}{}{}", s.dim, s.reset, &self.cont[1..]);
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
    pub(crate) fn finish(&mut self, line: &mut LineBuf, suffix: &str) {
        self.done = true;
        self.render(line, Repaint::Full);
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
        let last = self.rows.len().saturating_sub(1);
        let (ti, from) = spans(&self.rows)
            .enumerate()
            .find(|(i, s)| s.end > self.wtop || *i == last)
            .map_or((0, 0), |(i, s)| (i, s.start));
        let r = buffer::row_range(line.text(), ti);
        let mut buf = std::mem::take(&mut self.row_buf);
        let (off, _) = row_start(
            prefix,
            painted(line, r.clone(), &mut buf),
            self.width,
            self.wtop - from,
        );

        self.width = width.max(1);
        self.height = height.max(1);
        self.rows.clear();
        let (crow, cpos) = self.measure(line);
        let cur = self.row_top(crow) + cpos.row;
        // Where that text lands after the host's reflow.
        let body = painted(line, r, &mut buf);
        let top = self.row_top(ti) + cursor_pos(prefix, body, off, self.width).row;
        self.row_buf = buf;
        self.wtop = top.min(cur);
        self.cursor = Pos {
            // The region cannot start above the screen.
            row: (cur - self.wtop).min(self.height - 1),
            col: cpos.col,
        };
        self.shown = None;
    }
}

/// Where the host's cursor is after a buffer row clipped at the bottom of the
/// window (`row` is the first screen row below it): in (or wrapping from)
/// the last column, or where the spaces of its last tab ran on to (`spills`
/// columns from the start of `row`).
fn clipped_end(row: usize, spills: usize, width: usize) -> Pos {
    if spills.is_multiple_of(width) {
        Pos {
            row: row - 1 + spills / width,
            col: width - 1,
        }
    } else {
        Pos {
            row: row + spills / width,
            col: spills % width,
        }
    }
}

/// Screen rows each buffer row covers, given where each ends (`rows`),
/// counted from the top of buffer row 0.
fn spans(rows: &[Pos]) -> impl Iterator<Item = Range<usize>> + '_ {
    rows.iter().scan(0, |top, end| {
        let r = *top..*top + end.rows();
        *top = r.end;
        Some(r)
    })
}

/// Row `r` of `line` as painted: tokens shown as their labels. Borrows the
/// text when the row has none.
fn painted<'a>(line: &'a LineBuf, r: Range<usize>, buf: &'a mut String) -> &'a str {
    let text = line.text();
    let tokens = line.tokens_in(r.clone());
    if tokens.is_empty() {
        return &text[r];
    }
    buf.clear();
    let mut at = r.start;
    for t in tokens {
        buf.push_str(&text[at..t.range.start]);
        buf.push_str(&t.label);
        at = t.range.end;
    }
    buf.push_str(&text[at..r.end]);
    buf
}

/// Offset in the painted row `r` of buffer offset `pos` (never inside a token).
fn to_painted(line: &LineBuf, r: Range<usize>, pos: usize) -> usize {
    line.tokens_in(r.clone())
        .iter()
        .take_while(|t| t.range.end <= pos)
        .fold(pos - r.start, |d, t| d - t.range.len() + t.label.len())
}

/// Buffer offset of offset `d` in the painted row `r`; inside a label, the
/// token's start.
fn to_buffer(line: &LineBuf, r: Range<usize>, d: usize) -> usize {
    let (mut raw, mut shown) = (r.start, 0);
    for t in line.tokens_in(r) {
        let plain = t.range.start - raw;
        if d < shown + plain {
            break;
        }
        shown += plain;
        if d < shown + t.label.len() {
            return t.range.start;
        }
        shown += t.label.len();
        raw = t.range.end;
    }
    raw + (d - shown)
}

/// Painted ranges of the tokens in row `r`.
fn token_spans(line: &LineBuf, r: Range<usize>) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut shift = 0isize;
    let start = r.start;
    line.tokens_in(r).iter().map(move |t| {
        let from = (t.range.start - start).cast_signed() + shift;
        shift += t.label.len().cast_signed() - t.range.len().cast_signed();
        let from = from.cast_unsigned();
        from..from + t.label.len()
    })
}

/// Open `@` query clipped to row `r`, in painted-body offsets.
fn active_in_painted(
    line: &LineBuf,
    r: Range<usize>,
    active: Option<&Range<usize>>,
) -> Option<Range<usize>> {
    let active = active?;
    let lo = active.start.max(r.start);
    let hi = active.end.min(r.end);
    (lo < hi).then(|| to_painted(line, r.clone(), lo)..to_painted(line, r, hi))
}

/// Append `body[run]` made display-safe: token labels in theme cyan, the open
/// `@` query underlined, the text between them as is.
fn paint_run(
    f: &mut String,
    body: &str,
    run: Range<usize>,
    tokens: impl Iterator<Item = Range<usize>>,
    active: Option<&Range<usize>>,
    s: Style,
) {
    let mut at = run.start;
    for t in tokens {
        let (lo, hi) = (t.start.max(run.start), t.end.min(run.end));
        if lo >= hi {
            continue;
        }
        paint_plain(f, body, at..lo, active, s);
        f.push_str(s.token);
        display::visible(&body[lo..hi], f);
        f.push_str(s.reset);
        at = hi;
    }
    paint_plain(f, body, at..run.end, active, s);
}

/// Plain run of `body[span]`, with `active` (painted offsets) in the query style.
fn paint_plain(
    f: &mut String,
    body: &str,
    span: Range<usize>,
    active: Option<&Range<usize>>,
    s: Style,
) {
    if span.start >= span.end {
        return;
    }
    let Some(a) = active else {
        display::visible(&body[span], f);
        return;
    };
    let lo = a.start.max(span.start);
    let hi = a.end.min(span.end);
    if lo >= hi {
        display::visible(&body[span], f);
        return;
    }
    display::visible(&body[span.start..lo], f);
    f.push_str(s.active);
    display::visible(&body[lo..hi], f);
    f.push_str(s.reset);
    display::visible(&body[hi..span.end], f);
}

/// Append `text`, display-safe, within `room` columns, graphemes starting at a
/// byte in `marks` bold (then `restore` after a full reset). Returns columns used.
fn push_marked(
    f: &mut String,
    text: &str,
    marks: impl IntoIterator<Item = usize>,
    room: usize,
    s: Style,
    restore: &str,
) -> usize {
    let mut used = 0;
    let mut marks = marks.into_iter().peekable();
    for (i, g) in grapheme::indices(text) {
        let w = display::grapheme_cols(g);
        if used + w > room {
            break;
        }
        while marks.next_if(|&m| m < i).is_some() {}
        let hit = marks.next_if(|&m| m < i + g.len()).is_some();
        if hit {
            f.push_str(s.mark);
        }
        display::visible(g, f);
        if hit {
            f.push_str(s.reset);
            f.push_str(restore);
        }
        used += w;
    }
    used
}

/// [`push_marked`] for a folder: when too long, its start is dropped for a
/// leading `…`, keeping the folders nearest the file. `restore` is the row
/// style re-applied after each match (dim, or dim+reverse when selected).
fn push_tail(
    f: &mut String,
    text: &str,
    marks: &[usize],
    room: usize,
    s: Style,
    restore: &str,
) -> usize {
    let cols = display::cols(text);
    if cols <= room {
        return push_marked(f, text, marks.iter().copied(), room, s, restore);
    }
    if room == 0 {
        return 0;
    }
    // Whole graphemes off the start until the rest fits after the `…`.
    let cut = cols + 1 - room;
    let skip = grapheme::indices(text)
        .scan(0, |dropped, (i, g)| {
            *dropped += display::grapheme_cols(g);
            Some((*dropped, i + g.len()))
        })
        .find(|&(dropped, _)| dropped >= cut)
        .map_or(text.len(), |(_, end)| end);
    f.push('…');
    let shifted = marks.iter().filter(|&&m| m >= skip).map(|m| m - skip);
    1 + push_marked(f, &text[skip..], shifted, room - 1, s, restore)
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
    use crate::Suggestion;

    /// Palette SGR on; no OSC/sync — style asserts without host probes.
    const STYLED: Caps = Caps {
        osc133: false,
        sync: false,
        color: true,
    };

    fn painter(prompt: &str, width: usize) -> Painter {
        session(prompt, None, DEFAULT_MAX_ROWS, STYLED, width)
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
        p.max_rows = max_rows;
        p.begin(prompt, caps, (width, 24));
        p
    }

    fn frame(p: &mut Painter, line: &mut LineBuf, repaint: Repaint) -> String {
        p.render(line, repaint);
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
        let caps = Caps::for_env(None, None);
        let mut p = session("> ", None, 8, caps, 80);
        let mut line = LineBuf::new("ab\ncd", 5);
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\
             \x1b]133;A;cl=w\x07> \x1b]133;B\x07ab\r\n\
             \x1b]133;A;k=s\x07. \x1b]133;B\x07cd\
             \x1b[5G\x1b[?25h\x1b[?2026l"
        );
        p.finish(&mut line, "");
        p.mark_executed();
        assert!(p.frame().ends_with("\r\n\x1b]133;C\x07"), "{:?}", p.frame());
        p.clear_frame();
        p.mark_finished(Some(130));
        assert_eq!(p.frame(), "\x1b]133;D;130\x07");
        p.clear_frame();
        p.mark_finished(None);
        assert_eq!(p.frame(), "\x1b]133;D\x07");
        assert_eq!(
            Caps::for_env(Some(OsStr::new("linux")), None),
            Caps {
                osc133: false,
                sync: false,
                color: true,
            }
        );
        assert!(
            !Caps::for_env(None, Some("1".into())).color,
            "NO_COLOR disables SGR"
        );
    }

    /// A terminal as far as frames drive it: printing with soft wrap
    /// (pending wrap at the margin; a wide character that does not fit wraps
    /// first), CR, LF, CUU/CUD/CHA, ED, and SGR, OSC and DEC modes ignored.
    /// Row 0 is the top of the painter's region; moving above it is a bug.
    struct Screen {
        w: usize,
        cells: Vec<Vec<char>>,
        row: usize,
        col: usize,
        /// At the margin: the next character goes on the next row.
        wrap: bool,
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
            let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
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

        fn feed(&mut self, frame: &str) {
            let mut it = frame.chars().peekable();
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
                                    self.above |= n > self.row;
                                    self.row = self.row.saturating_sub(n);
                                    self.wrap = false;
                                }
                                'B' => (self.row, self.wrap) = (self.row + n, false),
                                'G' => (self.col, self.wrap) = ((n - 1).min(self.w - 1), false),
                                'J' => {
                                    let col = self.col;
                                    self.row_mut().truncate(col);
                                    self.cells.truncate(self.row + 1);
                                }
                                _ => {}
                            }
                        }
                        Some(']') => {
                            while let Some(c) = it.next() {
                                if c == '\x07' || (c == '\x1b' && it.next_if_eq(&'\\').is_some()) {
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

        fn at_cursor(&self) -> Option<char> {
            self.cells.get(self.row)?.get(self.col).copied()
        }
    }

    /// Random editing sessions replayed through the painter into [`Screen`]:
    /// after every frame the terminal's cursor is where the painter believes
    /// it is, shows the character after the buffer's cursor, and no frame
    /// touches a row above the region. Covers soft wrap, wide characters,
    /// combining marks, tabs across the margin, multiline windows clipped at
    /// either end, tokens and the suggestion list.
    #[test]
    fn frames_match_a_terminal_model() {
        const PIECES: &[&str] = &["a", "bc", " ", "\t", "中", "e\u{301}", "\n", "wxyz"];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for session_no in 0..300 {
            let width = 2 + rand(11);
            let mut p = session("> ", None, 1 + rand(5), Caps::PLAIN, width);
            let mut line = LineBuf::default();
            let mut screen = Screen::new(width);
            for step in 0..40 {
                let repaint = match rand(10) {
                    0..=3 => {
                        line.insert_str(PIECES[rand(PIECES.len())]);
                        Repaint::Full
                    }
                    4 => {
                        line.delete_left();
                        Repaint::Full
                    }
                    5 => {
                        line.move_left();
                        Repaint::Cursor
                    }
                    6 => {
                        line.move_right();
                        Repaint::Cursor
                    }
                    7 => {
                        let dir = if rand(2) == 0 { Dir::Up } else { Dir::Down };
                        p.move_rows(&mut line, 1, dir);
                        Repaint::Cursor
                    }
                    8 => {
                        let c = line.cursor;
                        let word = line.text()[..c].len()
                            - line.text()[..c]
                                .trim_end_matches(|c: char| c.is_ascii_lowercase())
                                .len();
                        if word >= 2 {
                            line.add_token(c - word..c, "@t".into());
                        }
                        Repaint::Full
                    }
                    _ => {
                        if p.menu.is_open() {
                            p.menu.close();
                        } else {
                            p.menu.start = line.cursor;
                            p.menu.items = ["one", "two", "three"].map(Suggestion::new).to_vec();
                        }
                        Repaint::Full
                    }
                };
                let f = frame(&mut p, &mut line, repaint);
                screen.feed(&f);
                let ctx = format!(
                    "session {session_no} step {step}, width {width}: {:?}",
                    line.text()
                );
                assert!(!screen.above, "above the region: {ctx}");
                assert_eq!(
                    (screen.row, screen.col),
                    (p.cursor.row, p.cursor.col),
                    "cursor: {ctx}"
                );
                let after = line.text()[line.cursor..].chars().next();
                let in_token = line
                    .tokens_in(0..line.text().len())
                    .iter()
                    .any(|t| t.range.start == line.cursor);
                if let Some(c) = after.filter(|c| c.is_ascii_graphic() || *c == '中')
                    && !in_token
                {
                    assert_eq!(screen.at_cursor(), Some(c), "under the cursor: {ctx}");
                }
            }
            p.finish(&mut line, "");
            screen.feed(p.frame());
            p.clear_frame();
            assert!(!screen.above, "final frame above the region");
        }
    }

    #[test]
    fn suggestions_paint_below_and_clear_on_finish() {
        let mut p = painter("> ", 20);
        let mut line = LineBuf::new("@s", 2);
        p.menu.start = 0;
        p.menu.items = vec![
            Suggestion::new("@src/")
                .label("src/")
                .marks(vec![0], vec![]),
            Suggestion::new("@src/main.rs ")
                .label("main.rs")
                .detail("src/"),
        ];
        // Under the `@` (column 2): open query underlined cyan, selection
        // reverse with `›` and matched `s` bold, next row's folder dimmed.
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?25l\r\x1b[J> \x1b[4;36m@s\x1b[0m\
             \r\n  \x1b[7m› \x1b[1ms\x1b[0m\x1b[7mrc/ \x1b[0m\
             \r\n    main.rs  \x1b[2msrc/\x1b[0m\
             \x1b[2A\x1b[5G\x1b[?25h"
        );
        // The cursor is back on the input row: the next frame climbs nothing.
        assert!(frame(&mut p, &mut line, Repaint::Full).starts_with("\x1b[?25l\r\x1b[J"));
        p.finish(&mut line, "");
        let f = p.frame().to_owned();
        assert!(!f.contains("src/"), "final frame has no suggestions: {f:?}");
        // Short terminal: suggestion rows leave at least one input row, and a
        // scrolling list shows where the selection is.
        let mut p = session("> ", None, 8, STYLED, 20);
        p.begin("> ", STYLED, (20, 2));
        p.menu.items = ["a", "b", "c"].map(Suggestion::new).to_vec();
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert_eq!(
            f.matches("\r\n").count(),
            1,
            "one suggestion row fits: {f:?}"
        );
        assert!(f.contains("\x1b[2m 1/3\x1b[0m"), "{f:?}");
        // Too narrow for the hint (` 1/3` past the last column): left out.
        let mut p = session("> ", None, 8, STYLED, 4);
        p.begin("> ", STYLED, (4, 2));
        p.menu.items = ["a", "b", "c"].map(Suggestion::new).to_vec();
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert!(!f.contains("1/3"), "{f:?}");
    }

    #[test]
    fn suggestions_sit_under_cursor_mid_multiline() {
        // Mentions on a middle row hide later rows while the list is open, so
        // the popup stays under the `@` instead of under the last line.
        let mut p = painter("> ", 40);
        let text = "alpha\nsee @s\nomega";
        let at = text.find('@').unwrap();
        let mut line = LineBuf::new(text, at + 2);
        p.menu.start = at;
        p.menu.items = vec![
            Suggestion::new("@src/")
                .label("src/")
                .marks(vec![0], vec![]),
        ];
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert!(
            f.contains("see \x1b[4;36m@s\x1b[0m"),
            "active query underlined: {f:?}"
        );
        assert!(
            f.contains("\x1b[2m↓\x1b[0m"),
            "rows below the mention stay hidden: {f:?}"
        );
        assert!(
            !f.contains("omega"),
            "later multiline rows wait until the list closes: {f:?}"
        );
        assert!(
            f.contains("› \x1b[1ms\x1b[0m"),
            "suggestion under the mention row: {f:?}"
        );
        p.menu.close();
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert!(f.contains("omega"), "full buffer returns: {f:?}");
        assert!(!f.contains('›'), "list gone: {f:?}");
    }

    #[test]
    fn tokens_paint_as_labels_and_map_offsets() {
        let text = "see @src/deep/main.rs ok";
        let mut line = LineBuf::new(text, text.len());
        line.add_token(4..21, "@main.rs".into());
        let mut p = painter("> ", 80);
        let f = frame(&mut p, &mut line, Repaint::Full);
        assert!(
            f.contains("see \x1b[1;36m@main.rs\x1b[0m ok\x1b[18G"),
            "{f:?}"
        );
        assert_eq!(
            p.rows[0],
            layout(2, "see @main.rs ok", 80),
            "laid out as painted"
        );
        let r = 0..text.len();
        assert_eq!(to_painted(&line, r.clone(), 21), 12, "after the token");
        assert_eq!(to_painted(&line, r.clone(), 24), 15);
        assert_eq!(to_buffer(&line, r.clone(), 15), 24);
        assert_eq!(
            to_buffer(&line, r.clone(), 6),
            4,
            "inside the label: its start"
        );
        assert_eq!(to_buffer(&line, r.clone(), 2), 2, "before it");
        let spans: Vec<_> = token_spans(&line, r).map(|s| (s.start, s.end)).collect();
        assert_eq!(spans, [(4, 12)]);
    }

    #[test]
    fn vertical_motion_never_lands_inside_a_token() {
        // Two rows; the second's token covers the column the cursor aims for.
        let text = "abcdefghij\nxy@a/b/c/d.rs";
        let mut line = LineBuf::new(text, 9);
        line.add_token(13..24, "@d.rs".into());
        let mut p = painter("> ", 80);
        frame(&mut p, &mut line, Repaint::Full);
        assert!(p.move_rows(&mut line, 1, Dir::Down));
        assert!(
            [13, 24].contains(&line.cursor),
            "at a token edge, not inside: {}",
            line.cursor
        );
    }

    #[test]
    fn marked_text_trims_and_bolds() {
        let s = Style::ON;
        let mut f = String::new();
        assert_eq!(push_tail(&mut f, "very/long/folder/", &[], 8, s, s.dim), 8);
        assert_eq!(f, "…folder/", "the nearest folders kept");
        f.clear();
        assert_eq!(push_marked(&mut f, "main.rs", [0, 3], 4, s, ""), 4);
        assert_eq!(f, "\x1b[1mm\x1b[0mai\x1b[1mn\x1b[0m", "clipped at the room");
        f.clear();
        assert_eq!(
            push_marked(&mut f, "a\tb", [], 10, s, ""),
            6,
            "tab shown as spaces"
        );
        f.clear();
        assert_eq!(
            push_tail(&mut f, "ab/", &[], 8, s, s.dim),
            3,
            "short folders untouched"
        );
        assert_eq!(f, "ab/");
    }

    #[test]
    fn placeholder_fits_and_cursor_stays_at_prompt() {
        let mut p = session("> ", Some("message"), 8, STYLED, 6);
        let mut line = LineBuf::default();
        // 6 cols - 2 prompt - 1 spare = 3 visible placeholder cols.
        assert_eq!(
            frame(&mut p, &mut line, Repaint::Full),
            "\x1b[?25l\r\x1b[J> \x1b[2;3mmes\x1b[0m\x1b[3G\x1b[?25h"
        );
        p.finish(&mut line, "");
        assert!(!p.frame().contains("mes"), "{:?}", p.frame());
    }

    #[test]
    fn window_scrolls_by_screen_rows() {
        let mut p = session("> ", None, 3, STYLED, 80);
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
        let mut p = session("> ", None, 3, STYLED, 4);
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
        let mut p = session("> ", None, 2, STYLED, 10);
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
