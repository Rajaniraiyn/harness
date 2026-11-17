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
//! the terminal height), a window of whole buffer rows is painted; `↑`/`↓`/`↕` in
//! the continuation gutter mark hidden content.
//!
//! Host integration: OSC 133 semantic prompt marks (`A`/`B` per row, `k=s` for
//! continuation rows, `C`/`D` around commands) and synchronized output (`?2026`).

use std::ffi::OsStr;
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

/// Where soft-wrapped `body` (no `\n`) ends when it starts after `prefix` columns.
/// Laying out `body[..cursor]` gives the cursor's position, since the cursor is
/// always on a grapheme boundary.
fn layout(prefix: usize, body: &str, width: usize) -> Pos {
    let w = width.max(1);
    let at = |x: usize| Pos {
        row: x / w,
        col: x % w,
    };
    if display::plain_ascii(body) {
        return at(prefix + body.len());
    }
    let mut p = at(prefix);
    for g in body.graphemes(true) {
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
    p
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
    /// Layout cache: where each buffer row ends. Cleared when the width changes.
    rows: Vec<Pos>,
    scratch: String,
    frame: String,
}

impl Painter {
    pub(crate) const fn new() -> Self {
        Self {
            prompt: String::new(),
            cont: String::new(),
            prompt_cols: 0,
            placeholder: None,
            max_rows: DEFAULT_MAX_ROWS,
            caps: Caps::PLAIN,
            width: 80,
            height: 24,
            top: 0,
            end: usize::MAX,
            cursor: Pos::ORIGIN,
            last: Pos::ORIGIN,
            done: false,
            rows: Vec::new(),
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

    /// Start a session at the terminal cursor's row. The prompt's gutter and width
    /// are only recomputed when the prompt changes.
    pub(crate) fn begin(&mut self, prompt: &str, caps: Caps, (width, height): (usize, usize)) {
        if self.prompt != prompt {
            self.prompt.clear();
            self.prompt.push_str(prompt);
            continuation(prompt, &mut self.cont);
            self.prompt_cols = display::prompt_cols(prompt);
        }
        self.caps = caps;
        self.width = width.max(1);
        self.height = height.max(1);
        self.top = 0;
        self.last = Pos::ORIGIN;
        self.done = false;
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

    fn budget(&self) -> usize {
        self.max_rows.min(self.height).max(1)
    }

    /// Bring the layout cache up to date; returns the cursor's buffer row and its
    /// position within that row. Unedited rows cost nothing; the cursor costs one
    /// layout of its row up to the cursor (free for ASCII).
    fn measure(&mut self, line: &mut LineBuf) -> (usize, Pos) {
        let unchanged = line.take_unchanged();
        let text = line.text();
        let (width, prompt_cols, cont_cols) = (self.width, self.prompt_cols, self.cont.len());
        let prefix = |row: usize| if row == 0 { prompt_cols } else { cont_cols };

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
            self.rows[i] = layout(prefix(i), body, width);
        }

        let crow = line.cursor_row();
        let start = buffer::line_start(text, line.cursor);
        (crow, layout(prefix(crow), &text[start..line.cursor], width))
    }

    /// Screen rows taken by buffer rows `from..to`.
    fn screen_rows(&self, from: usize, to: usize) -> usize {
        self.rows[from..to].iter().map(|p| p.rows()).sum()
    }

    /// Visible window of buffer rows around `crow`, stable across calls.
    fn window(&self, crow: usize) -> (usize, usize) {
        let budget = self.budget();
        let total = self.rows.len();
        let mut top = self.top.min(crow);
        let mut used = self.screen_rows(top, crow + 1);
        while used > budget && top < crow {
            used -= self.rows[top].rows();
            top += 1;
        }
        let mut end = crow + 1;
        while end < total && used + self.rows[end].rows() <= budget {
            used += self.rows[end].rows();
            end += 1;
        }
        while top > 0 && used + self.rows[top - 1].rows() <= budget {
            top -= 1;
            used += self.rows[top].rows();
        }
        (top, end)
    }

    /// Repaint as much as `repaint` asks; a cursor-only repaint becomes a full one
    /// when the visible window has to scroll.
    pub(crate) fn render(&mut self, line: &mut LineBuf, helper: &impl Helper, repaint: Repaint) {
        if repaint == Repaint::Nothing {
            return;
        }
        let (crow, cpos) = self.measure(line);
        let (top, end) = self.window(crow);
        let target = Pos {
            row: self.screen_rows(top, crow) + cpos.row,
            col: cpos.col,
        };
        if repaint == Repaint::Cursor && (top, end) == (self.top, self.end) {
            self.move_to(target);
            return;
        }

        let text = line.text();
        let total = self.rows.len();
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
        for (i, body) in text.split('\n').enumerate().take(end).skip(top) {
            if i > top {
                f.push_str("\r\n");
            }
            if i == 0 {
                if self.caps.osc133 {
                    let cl = if total > 1 { "w" } else { "line" };
                    let _ = write!(f, "\x1b]133;A;cl={cl}\x07");
                }
                f.push_str(&self.prompt);
                let hint = text.is_empty() && !self.done;
                if let Some(ph) = self.placeholder.as_deref().filter(|_| hint) {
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

            let row_end = self.rows[i];
            if row_end.row > 0 && row_end.col == 0 {
                // Ended exactly at the margin: leave pending-wrap for a real row.
                f.push_str("\r\n");
            }
            self.last = Pos {
                row: srow + row_end.row,
                col: row_end.col,
            };
            srow += row_end.rows();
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
    pub(crate) fn finish(&mut self, line: &mut LineBuf, helper: &impl Helper, suffix: &str) {
        self.done = true;
        self.render(line, helper, Repaint::Full);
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
    fn forget(&mut self) {
        self.cursor = Pos::ORIGIN;
        self.end = usize::MAX;
    }

    pub(crate) fn clear_screen(&mut self) {
        self.frame.push_str("\x1b[H\x1b[2J");
        self.forget();
    }

    /// Terminal resized. Hosts reflow soft-wrapped rows, so re-derive where the
    /// cursor now is under the new width before the next full frame. `line` must
    /// be what was last painted.
    pub(crate) fn resize(&mut self, line: &mut LineBuf, (width, height): (usize, usize)) {
        self.width = width.max(1);
        self.height = height.max(1);
        self.rows.clear();
        let (crow, cpos) = self.measure(line);
        let top = self.top.min(crow);
        self.cursor = Pos {
            row: self.screen_rows(top, crow) + cpos.row,
            col: cpos.col,
        };
        self.end = usize::MAX;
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
        assert_eq!((p.top, p.end), (5, 8));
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
        assert_eq!((p.top, p.end), (4, 7));
        // A wrapped row eats budget: at width 4 the long row needs 4 screen rows.
        let text = "0\n1234567890\n2";
        let mut p = session("> ", None, 3, Caps::PLAIN, 4);
        let mut line = LineBuf::new(text, text.len());
        frame(&mut p, &mut line, Repaint::Full);
        assert_eq!((p.top, p.end), (2, 3));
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
        assert_eq!((p.cont.as_str(), p.prompt_cols), (". ", 2));
        assert!(p.rows.is_empty(), "rows are per session");
        p.begin("$$$ ", Caps::PLAIN, (80, 24));
        assert_eq!((p.cont.as_str(), p.prompt_cols), ("... ", 4));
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
