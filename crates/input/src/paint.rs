//! Frame painter. Every repaint is one `String` the platform layer writes with a
//! single syscall; [`Painter`] tracks only where the terminal cursor is relative to
//! the top of the region it owns.
//!
//! Layout follows terminal soft-wrap exactly: a grapheme that does not fit the
//! remaining columns moves to the next screen row (wide chars leave a gap), and a
//! row that ends exactly at the right margin gets an explicit line break so the
//! cursor never sits in the terminal's pending-wrap state.
//!
//! When the buffer needs more screen rows than the budget (`max_rows`, capped by
//! the terminal height), a window of whole buffer rows is painted; `↑`/`↓`/`↕` in
//! the continuation gutter mark hidden content.
//!
//! Host integration: OSC 133 semantic prompt marks (`A`/`B` per row, `k=s` for
//! continuation rows, `C`/`D` around commands) and synchronized output (`?2026`).

use std::fmt::Write as _;

use unicode_segmentation::UnicodeSegmentation;

use super::buffer::{self, LineBuf};
use super::display;
use crate::Helper;

/// Default screen-row budget.
pub(crate) const DEFAULT_MAX_ROWS: usize = 8;

const DIM: &str = "\x1b[2m";
const PLACEHOLDER: &str = "\x1b[2;3m";
const RESET: &str = "\x1b[0m";

/// Optional escape families. Basic cursor motion / erase (VT100) is always assumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Caps {
    pub(crate) osc133: bool,
    pub(crate) sync: bool,
}

impl Caps {
    /// The Linux VT prints unknown OSC payloads, so it gets neither.
    pub(crate) fn from_env() -> Self {
        let linux_vt = std::env::var_os("TERM").is_some_and(|t| t == "linux");
        Self {
            osc133: !linux_vt,
            sync: !linux_vt,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pos {
    row: usize,
    col: usize,
}

/// Soft-wrap layout of one buffer row: (screen rows, end position, cursor position),
/// where `cursor` is a byte offset into `body`.
fn measure(prefix: usize, body: &str, width: usize, cursor: usize) -> (usize, Pos, Pos) {
    let w = width.max(1);
    let at = |x: usize| Pos {
        row: x / w,
        col: x % w,
    };
    if body.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        let end = at(prefix + body.len());
        return (end.row + 1, end, at(prefix + cursor.min(body.len())));
    }
    let mut p = at(prefix);
    let mut cur = None;
    for (i, g) in body.grapheme_indices(true) {
        if cur.is_none() && i >= cursor {
            cur = Some(p);
        }
        let gw = display::grapheme_cols(g);
        if p.col > 0 && p.col + gw > w {
            p = Pos {
                row: p.row + 1,
                col: 0,
            };
        }
        p.col += gw;
        if p.col >= w {
            p = Pos {
                row: p.row + 1,
                col: 0,
            };
        }
    }
    (p.row + 1, p, cur.unwrap_or(p))
}

/// Same-width gutter for continuation rows: prompt graphemes → `.`, whitespace kept.
fn continuation(prompt: &str) -> String {
    let mut out = String::new();
    for g in display::strip_escapes(prompt).graphemes(true) {
        let fill = if g.chars().all(char::is_whitespace) {
            ' '
        } else {
            '.'
        };
        out.extend(std::iter::repeat_n(fill, display::grapheme_cols(g)));
    }
    out
}

/// Longest grapheme prefix of `s` that fits in `cols`.
fn fit(s: &str, cols: usize) -> &str {
    let mut used = 0;
    for (i, g) in s.grapheme_indices(true) {
        used += display::grapheme_cols(g);
        if used > cols {
            return &s[..i];
        }
    }
    s
}

pub(crate) struct Painter {
    prompt: String,
    cont: String,
    prompt_cols: usize,
    placeholder: Option<String>,
    max_rows: usize,
    caps: Caps,
    width: usize,
    height: usize,
    /// Visible buffer rows `top..end` of the last full frame.
    top: usize,
    end: usize,
    /// Terminal cursor, relative to the region's top-left.
    cursor: Pos,
    /// End of the last painted row.
    last: Pos,
    /// Final frame: no placeholder.
    done: bool,
    /// (screen rows, end) per buffer row — scratch reused across frames.
    rows: Vec<(usize, Pos)>,
    scratch: String,
    frame: String,
}

impl Painter {
    pub(crate) fn new(
        prompt: &str,
        placeholder: Option<&str>,
        max_rows: usize,
        caps: Caps,
        (width, height): (usize, usize),
    ) -> Self {
        Self {
            prompt: prompt.to_owned(),
            cont: continuation(prompt),
            prompt_cols: display::prompt_cols(prompt),
            placeholder: placeholder.filter(|p| !p.is_empty()).map(str::to_owned),
            max_rows: max_rows.max(1),
            caps,
            width: width.max(1),
            height: height.max(1),
            top: 0,
            end: usize::MAX,
            cursor: Pos::default(),
            last: Pos::default(),
            done: false,
            rows: Vec::new(),
            scratch: String::new(),
            frame: String::with_capacity(256),
        }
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

    fn budget(&self) -> usize {
        self.max_rows.min(self.height).max(1)
    }

    fn prefix_cols(&self, row: usize) -> usize {
        if row == 0 {
            self.prompt_cols
        } else {
            self.cont.len()
        }
    }

    /// Measure all rows; returns the cursor's (buffer row, position in that row).
    fn measure_all(&mut self, line: &LineBuf) -> (usize, Pos) {
        let crow = line.cursor_row();
        let offset = line.cursor - buffer::line_start(&line.text, line.cursor);
        let mut cpos = Pos::default();
        self.rows.clear();
        for (i, body) in line.text.split('\n').enumerate() {
            let off = if i == crow { offset } else { 0 };
            let (rows, end, cur) = measure(self.prefix_cols(i), body, self.width, off);
            if i == crow {
                cpos = cur;
            }
            self.rows.push((rows, end));
        }
        (crow, cpos)
    }

    /// Visible window of buffer rows around `crow`, stable across calls.
    fn window(&self, crow: usize) -> (usize, usize) {
        let budget = self.budget();
        let rows = |r: std::ops::Range<usize>| self.rows[r].iter().map(|r| r.0).sum::<usize>();
        let total = self.rows.len();
        let mut top = self.top.min(crow);
        let mut used = rows(top..crow + 1);
        while used > budget && top < crow {
            used -= self.rows[top].0;
            top += 1;
        }
        let mut end = crow + 1;
        while end < total && used + self.rows[end].0 <= budget {
            used += self.rows[end].0;
            end += 1;
        }
        while top > 0 && used + self.rows[top - 1].0 <= budget {
            top -= 1;
            used += self.rows[top].0;
        }
        (top, end)
    }

    /// Repaint. `full = false` only moves the cursor when the window is unchanged.
    pub(crate) fn render(&mut self, line: &LineBuf, helper: &impl Helper, full: bool) {
        let (crow, cpos) = self.measure_all(line);
        let (top, end) = self.window(crow);
        let target = Pos {
            row: self.rows[top..crow].iter().map(|r| r.0).sum::<usize>() + cpos.row,
            col: cpos.col,
        };
        if !full && (top, end) == (self.top, self.end) {
            self.move_to(target);
            return;
        }

        let total = self.rows.len();
        let empty = line.text.is_empty();
        let f = &mut self.frame;
        if self.caps.sync {
            f.push_str("\x1b[?2026h");
        }
        f.push_str("\x1b[?25l");
        if self.cursor.row > 0 {
            let _ = write!(f, "\x1b[{}A", self.cursor.row);
        }
        f.push_str("\r\x1b[J");

        let mut srow = 0usize;
        for (i, body) in line.text.split('\n').enumerate().take(end).skip(top) {
            if i > top {
                f.push_str("\r\n");
            }
            if i == 0 {
                if self.caps.osc133 {
                    let cl = if total > 1 { "w" } else { "line" };
                    let _ = write!(f, "\x1b]133;A;cl={cl}\x07");
                }
                f.push_str(&self.prompt);
                if let Some(ph) = self.placeholder.as_deref().filter(|_| empty && !self.done) {
                    let room = self.width - 1 - self.prompt_cols % self.width;
                    let ph = fit(ph, room);
                    if !ph.is_empty() {
                        let _ = write!(f, "{PLACEHOLDER}{ph}{RESET}");
                    }
                }
            } else {
                if self.caps.osc133 {
                    f.push_str("\x1b]133;A;k=s\x07");
                }
                let above = i == top && top > 0;
                let below = i + 1 == end && end < total;
                let mark = match (above, below) {
                    (true, true) => Some('↕'),
                    (true, false) => Some('↑'),
                    (false, true) => Some('↓'),
                    (false, false) => None,
                };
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
            self.scratch.clear();
            display::visible(body, &mut self.scratch);
            helper.highlight(&self.scratch, f);

            let (rows, row_end) = self.rows[i];
            if rows > 1 && row_end.col == 0 {
                // Ended exactly at the margin: leave pending-wrap for a real row.
                f.push_str("\r\n");
            }
            self.last = Pos {
                row: srow + rows - 1,
                col: row_end.col,
            };
            srow += rows;
        }
        self.cursor = self.last;
        self.top = top;
        self.end = end;
        self.move_to(target);
        self.frame.push_str("\x1b[?25h");
        if self.caps.sync {
            self.frame.push_str("\x1b[?2026l");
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
    pub(crate) fn finish(&mut self, line: &LineBuf, helper: &impl Helper, suffix: &str) {
        self.done = true;
        self.render(line, helper, true);
        self.leave(suffix);
    }

    /// Move below the region (e.g. before suspending); the next frame starts fresh there.
    pub(crate) fn leave(&mut self, suffix: &str) {
        self.move_to(self.last);
        self.frame.push_str(suffix);
        self.frame.push_str("\r\n");
        self.forget();
    }

    /// Forget the drawn region: the next frame starts at the cursor's row.
    pub(crate) fn forget(&mut self) {
        self.cursor = Pos::default();
        self.end = usize::MAX;
    }

    pub(crate) fn clear_screen(&mut self) {
        self.frame.push_str("\x1b[H\x1b[2J");
        self.forget();
    }

    /// Terminal resized. Hosts reflow soft-wrapped rows, so re-derive where the
    /// cursor now is under the new width before the next full frame.
    pub(crate) fn resize(&mut self, line: &LineBuf, (width, height): (usize, usize)) {
        self.width = width.max(1);
        self.height = height.max(1);
        let (crow, cpos) = self.measure_all(line);
        let top = self.top.min(crow);
        self.cursor = Pos {
            row: self.rows[top..crow].iter().map(|r| r.0).sum::<usize>() + cpos.row,
            col: cpos.col,
        };
        self.end = usize::MAX;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: Caps = Caps {
        osc133: false,
        sync: false,
    };

    fn painter(prompt: &str, width: usize) -> Painter {
        Painter::new(prompt, None, DEFAULT_MAX_ROWS, PLAIN, (width, 24))
    }

    fn buf(text: &str, cursor: usize) -> LineBuf {
        LineBuf {
            text: text.into(),
            cursor,
        }
    }

    fn frame(p: &mut Painter, line: &LineBuf, full: bool) -> String {
        p.render(line, &(), full);
        let f = p.frame().to_owned();
        p.clear_frame();
        f
    }

    #[test]
    fn continuation_gutter() {
        assert_eq!(continuation("> "), ". ");
        assert_eq!(continuation("\x1b[1m>>\x1b[0m "), ".. ");
        assert_eq!(continuation("你 "), ".. ");
    }

    #[test]
    fn measure_ascii_wrap() {
        // 2 + 12 = 14 cols at width 10 → 2 rows, end (1,4).
        let (rows, end, cur) = measure(2, "abcdefghijkl", 10, 3);
        assert_eq!(
            (rows, end, cur),
            (2, Pos { row: 1, col: 4 }, Pos { row: 0, col: 5 })
        );
        // Exact fill → cursor/end on a fresh row.
        let (rows, end, _) = measure(2, "abcdefgh", 10, 8);
        assert_eq!((rows, end), (2, Pos { row: 1, col: 0 }));
        let (rows, _, _) = measure(0, "", 10, 0);
        assert_eq!(rows, 1);
    }

    #[test]
    fn measure_wide_char_wraps_early() {
        // "> ab" fills 4 of 5 cols; '你' (2 cols) cannot fit → next row.
        let (rows, end, cur) = measure(2, "ab你", 5, 2);
        assert_eq!(rows, 2);
        assert_eq!(end, Pos { row: 1, col: 2 });
        assert_eq!(cur, Pos { row: 0, col: 4 });
        // Tabs count TAB_COLS.
        let (_, end, _) = measure(0, "\tx", 80, 0);
        assert_eq!(end.col, display::TAB_COLS + 1);
    }

    #[test]
    fn wrapped_line_frame_and_cursor_moves() {
        let mut p = painter("> ", 10);
        let mut line = buf("abcdefghijkl", 12);
        assert_eq!(
            frame(&mut p, &line, true),
            "\x1b[?25l\r\x1b[J> abcdefghijkl\x1b[5G\x1b[?25h"
        );
        // Cursor-only motion back onto the first screen row.
        line.cursor = 2;
        assert_eq!(frame(&mut p, &line, false), "\x1b[1A\x1b[5G");
        // Full repaint starts from the region top (cursor is on row 0 now).
        line.cursor = 12;
        assert_eq!(
            frame(&mut p, &line, true),
            "\x1b[?25l\r\x1b[J> abcdefghijkl\x1b[5G\x1b[?25h"
        );
        // Next full repaint must climb one row first.
        assert!(frame(&mut p, &line, true).starts_with("\x1b[?25l\x1b[1A\r\x1b[J"));
    }

    #[test]
    fn exact_fill_breaks_line_explicitly() {
        let mut p = painter("> ", 10);
        let line = buf("abcdefgh", 8);
        assert_eq!(
            frame(&mut p, &line, true),
            "\x1b[?25l\r\x1b[J> abcdefgh\r\n\x1b[1G\x1b[?25h"
        );
        assert!(frame(&mut p, &line, true).starts_with("\x1b[?25l\x1b[1A\r"));
    }

    #[test]
    fn multiline_rows_and_osc133() {
        let caps = Caps {
            osc133: true,
            sync: true,
        };
        let mut p = Painter::new("> ", None, 8, caps, (80, 24));
        let line = buf("ab\ncd", 5);
        assert_eq!(
            frame(&mut p, &line, true),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\
             \x1b]133;A;cl=w\x07> \x1b]133;B\x07ab\r\n\
             \x1b]133;A;k=s\x07. \x1b]133;B\x07cd\
             \x1b[5G\x1b[?25h\x1b[?2026l"
        );
        p.finish(&line, &(), "");
        p.mark_executed();
        assert!(p.frame().ends_with("\r\n\x1b]133;C\x07"));
    }

    #[test]
    fn placeholder_fits_and_cursor_stays_at_prompt() {
        let mut p = Painter::new("> ", Some("message"), 8, PLAIN, (6, 24));
        let line = LineBuf::default();
        // 6 cols - 2 prompt - 1 spare = 3 visible placeholder cols.
        assert_eq!(
            frame(&mut p, &line, true),
            "\x1b[?25l\r\x1b[J> \x1b[2;3mmes\x1b[0m\x1b[3G\x1b[?25h"
        );
        p.finish(&line, &(), "");
        assert!(!p.frame().contains("mes"));
    }

    #[test]
    fn window_scrolls_by_screen_rows() {
        let mut p = Painter::new("> ", None, 3, PLAIN, (80, 24));
        let text = "0\n1\n2\n3\n4\n5\n6\n7\n8\n9";
        let line = buf(text, text.find('7').unwrap());
        let f = frame(&mut p, &line, true);
        assert_eq!((p.top, p.end), (5, 8));
        assert!(
            f.contains("\x1b[2m↑\x1b[0m 5") && f.contains("\x1b[2m↓\x1b[0m 7"),
            "{f:?}"
        );
        // Cursor up inside the window: no scroll, cursor-only frame.
        let line = buf(text, text.find('6').unwrap());
        assert_eq!(frame(&mut p, &line, false), "\x1b[1A\x1b[3G");
        // Above the window: scrolls up by one.
        let line = buf(text, text.find('4').unwrap());
        frame(&mut p, &line, false);
        assert_eq!((p.top, p.end), (4, 7));
        // A wrapped row eats budget: at width 4 the long row needs 4 screen rows.
        let text = "0\n1234567890\n2";
        let mut p = Painter::new("> ", None, 3, PLAIN, (4, 24));
        let line = buf(text, text.len());
        frame(&mut p, &line, true);
        assert_eq!((p.top, p.end), (2, 3));
    }

    #[test]
    fn resize_rederives_cursor_row() {
        let mut p = painter("> ", 80);
        let line = buf("abcdefghijkl", 12);
        frame(&mut p, &line, true);
        p.resize(&line, (10, 24));
        assert!(frame(&mut p, &line, true).starts_with("\x1b[?25l\x1b[1A\r\x1b[J"));
    }

    #[test]
    fn control_chars_never_reach_the_terminal() {
        let mut p = painter("> ", 80);
        let line = buf("a\x1b[2Jb\tc", 0);
        let f = frame(&mut p, &line, true);
        assert!(f.contains("> a?[2Jb    c"), "{f:?}");
    }
}
