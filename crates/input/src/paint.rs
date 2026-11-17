//! Per-`readline` draw session with a capped vertical viewport.
//!
//! When the buffer has more rows than [`DEFAULT_MAX_HEIGHT`], only a window is
//! painted. Gutter markers (`↑` / `↓`) show that more content is navigable
//! above/below; cursor motion auto-scrolls the window.

use std::io::{self, Write};

use anstyle::Style;

use super::buffer::{self, LineBuf};
use super::byte_search::{contains_byte, count_byte, rfind_byte};
use super::display;
use super::host::{PaintGuard, PromptMarks};

/// Default visible rows before scrolling. Clamped by [`MAX_HEIGHT_LIMIT`].
pub const DEFAULT_MAX_HEIGHT: usize = 8;
/// Hard cap so stack tables and OSC geometry stay bounded.
pub const MAX_HEIGHT_LIMIT: usize = 32;

const SCROLL_MARK: Style = Style::new().dimmed();

/// Why we’re painting — drives OSC secondary marks and dirty-region eligibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaintMode {
    /// Content edit; same viewport → dirty-row update when possible.
    Edit,
    /// Geometry / secondary prompts may change (newline, paste, history, scroll, …).
    Restructure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct View {
    scroll_top: usize,
    /// Visible row count (`min(max_height, total)`).
    height: usize,
    total: usize,
}

impl View {
    fn more_above(self) -> bool {
        self.scroll_top > 0
    }

    fn more_below(self) -> bool {
        self.scroll_top + self.height < self.total
    }

    fn screen_row(self, buffer_row: usize) -> Option<usize> {
        if buffer_row < self.scroll_top {
            return None;
        }
        let i = buffer_row - self.scroll_top;
        (i < self.height).then_some(i)
    }
}

/// Ephemeral paint state for one prompt cycle.
pub(crate) struct PaintSession {
    prompt: String,
    cont: String,
    prompt_cols: usize,
    cont_cols: usize,
    placeholder: Option<String>,
    /// Visible row bodies only (length ≤ max_height).
    drawn: Vec<String>,
    /// Screen row of the cursor (0..drawn.len()).
    cursor_row: usize,
    marked_cont: usize,
    max_height: usize,
    scroll_top: usize,
}

impl PaintSession {
    pub(crate) fn with_max_height(
        prompt: &str,
        placeholder: Option<&str>,
        max_height: usize,
    ) -> Self {
        let cont = continuation_prompt(prompt);
        Self {
            prompt_cols: display::cols(prompt),
            cont_cols: display::cols(&cont),
            prompt: prompt.to_string(),
            cont,
            placeholder: placeholder.map(str::to_string),
            drawn: vec![String::new()],
            cursor_row: 0,
            marked_cont: 0,
            max_height: max_height.clamp(1, MAX_HEIGHT_LIMIT),
            scroll_top: 0,
        }
    }

    #[inline]
    pub(crate) fn max_height(&self) -> usize {
        self.max_height
    }

    pub(crate) fn open(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.drawn.clear();
        self.drawn.push(String::new());
        self.cursor_row = 0;
        self.marked_cont = 0;
        self.scroll_top = 0;
        PromptMarks::begin(out, &self.prompt, false, self.placeholder.as_deref())?;
        self.park_cursor(out, &LineBuf::default(), View {
            scroll_top: 0,
            height: 1,
            total: 1,
        })?;
        out.flush()
    }

    pub(crate) fn dismiss(&mut self, out: &mut impl Write) -> io::Result<()> {
        let rows = self.drawn.len().max(1);
        let down = rows.saturating_sub(1).saturating_sub(self.cursor_row);
        if down > 0 {
            write!(out, "\x1b[{down}B")?;
        }
        write!(out, "\r")?;
        self.cursor_row = rows.saturating_sub(1);
        Ok(())
    }

    pub(crate) fn paint(
        &mut self,
        out: &mut impl Write,
        line: &LineBuf,
        mode: PaintMode,
    ) -> io::Result<()> {
        let total = line.row_count();
        let crow = line.cursor_row();
        let view = self.layout(crow, total);
        let scroll_changed = view.scroll_top != self.scroll_top;
        self.scroll_top = view.scroll_top;

        let multiline = contains_byte(line.text.as_bytes(), b'\n');

        // Fast dirty path: same scroll + same visible height + Edit.
        if mode == PaintMode::Edit
            && !scroll_changed
            && view.height == self.drawn.len()
            && view.height <= MAX_HEIGHT_LIMIT
        {
            let mut dirty = [false; MAX_HEIGHT_LIMIT];
            let mut dirty_count = 0usize;
            for i in 0..view.height {
                let body = buffer::nth_row(&line.text, view.scroll_top + i);
                let changed = self.drawn.get(i).map(String::as_str) != Some(body);
                if changed {
                    dirty[i] = true;
                    dirty_count += 1;
                }
            }
            if dirty_count == 0 {
                return self.place_cursor(out, line);
            }
            if dirty_count <= 4 {
                {
                    let mut frame = PaintGuard::enter(out)?;
                    let out = frame.out();
                    let empty_buf = line.text.is_empty();
                    for i in 0..view.height {
                        if !dirty[i] {
                            continue;
                        }
                        let br = view.scroll_top + i;
                        let body = buffer::nth_row(&line.text, br);
                        self.write_screen_row(out, i, br, body, view, multiline, empty_buf, mode)?;
                    }
                    self.park_cursor(out, line, view)?;
                }
                return out.flush();
            }
        }

        self.paint_viewport(out, line, view, mode, multiline)
    }

    /// Keep the cursor visible — repaint when the window must scroll, else park.
    pub(crate) fn follow_cursor(
        &mut self,
        out: &mut impl Write,
        line: &LineBuf,
    ) -> io::Result<()> {
        let total = line.row_count();
        let crow = line.cursor_row();
        let view = self.layout(crow, total);
        if view.scroll_top != self.scroll_top || view.height != self.drawn.len() {
            return self.paint(out, line, PaintMode::Restructure);
        }
        self.place_cursor(out, line)
    }

    fn layout(&self, cursor_row: usize, total: usize) -> View {
        let height = total.min(self.max_height).max(1);
        let mut scroll_top = self.scroll_top;
        if cursor_row < scroll_top {
            scroll_top = cursor_row;
        } else if cursor_row >= scroll_top + height {
            scroll_top = cursor_row + 1 - height;
        }
        let max_scroll = total.saturating_sub(height);
        scroll_top = scroll_top.min(max_scroll);
        View {
            scroll_top,
            height,
            total,
        }
    }

    fn paint_viewport(
        &mut self,
        out: &mut impl Write,
        line: &LineBuf,
        view: View,
        mode: PaintMode,
        multiline: bool,
    ) -> io::Result<()> {
        let old_rows = self.drawn.len().max(1);
        let new_rows = view.height;
        let span = old_rows.max(new_rows);
        let empty_buf = line.text.is_empty();

        {
            let mut frame = PaintGuard::enter(out)?;
            let out = frame.out();
            go_home(out, self.cursor_row)?;

            for i in 0..span {
                if i > 0 {
                    write!(out, "\r\n")?;
                }
                write!(out, "\x1b[2K")?;
                if i < view.height {
                    let br = view.scroll_top + i;
                    let body = buffer::nth_row(&line.text, br);
                    self.render_row(out, i, br, body, view, multiline, empty_buf, mode)?;
                    if i < self.drawn.len() {
                        self.drawn[i].clear();
                        self.drawn[i].push_str(body);
                    } else {
                        self.drawn.push(body.to_string());
                    }
                }
            }

            while self.drawn.len() > view.height {
                self.drawn.pop();
            }
            if self.drawn.is_empty() {
                self.drawn.push(String::new());
            }

            self.cursor_row = span.saturating_sub(1);
            if span > new_rows {
                write!(out, "\x1b[{}A", span - new_rows)?;
                self.cursor_row = new_rows.saturating_sub(1);
            }
            if mode == PaintMode::Restructure {
                let last_buf = view.scroll_top + view.height.saturating_sub(1);
                self.marked_cont = self.marked_cont.max(last_buf);
            }
            self.park_cursor(out, line, view)?;
        }
        out.flush()
    }

    fn write_screen_row(
        &mut self,
        out: &mut impl Write,
        screen: usize,
        buffer_row: usize,
        body: &str,
        view: View,
        multiline: bool,
        empty_buf: bool,
        mode: PaintMode,
    ) -> io::Result<()> {
        go_to_row(out, self.cursor_row, screen)?;
        write!(out, "\r\x1b[2K")?;
        self.render_row(out, screen, buffer_row, body, view, multiline, empty_buf, mode)?;
        self.cursor_row = screen;
        if screen < self.drawn.len() {
            self.drawn[screen].clear();
            self.drawn[screen].push_str(body);
        }
        Ok(())
    }

    fn render_row(
        &self,
        out: &mut impl Write,
        screen: usize,
        buffer_row: usize,
        body: &str,
        view: View,
        multiline: bool,
        empty_buf: bool,
        mode: PaintMode,
    ) -> io::Result<()> {
        let mark_above = screen == 0 && view.more_above();
        let mark_below = screen + 1 == view.height && view.more_below();

        if buffer_row == 0 {
            let hint = if empty_buf {
                self.placeholder.as_deref()
            } else {
                None
            };
            PromptMarks::begin(out, &self.prompt, multiline, hint)?;
            write!(out, "{body}")?;
            if mark_below {
                write_scroll_hint(out, '↓')?;
            }
            return Ok(());
        }

        let gutter = scroll_gutter(&self.cont, mark_above, mark_below);
        if mode == PaintMode::Restructure && buffer_row > self.marked_cont {
            // OSC secondary uses the plain gutter; dim marks are visual-only on Edit.
            PromptMarks::begin_secondary(out, &gutter)?;
            write!(out, "{body}")?;
        } else {
            write_gutter(out, &self.cont, mark_above, mark_below)?;
            write!(out, "{body}")?;
        }
        Ok(())
    }

    /// Append at end of a single-line buffer (editor guarantees that).
    pub(crate) fn echo_append(&mut self, out: &mut impl Write, ch: char) -> io::Result<()> {
        if self.drawn.first().is_some_and(String::is_empty) {
            write!(out, "\r\x1b[2K")?;
            PromptMarks::begin(out, &self.prompt, false, None)?;
            self.drawn[0].clear();
            self.cursor_row = 0;
            self.scroll_top = 0;
        }
        if ch.is_ascii() {
            out.write_all(&[ch as u8])?;
        } else {
            write!(out, "{ch}")?;
        }
        self.drawn[0].push(ch);
        out.flush()
    }

    pub(crate) fn place_cursor(&mut self, out: &mut impl Write, line: &LineBuf) -> io::Result<()> {
        let view = self.layout(line.cursor_row(), line.row_count());
        // Scroll should already match; if not, fall back to full paint.
        if view.scroll_top != self.scroll_top {
            return self.paint(out, line, PaintMode::Restructure);
        }
        self.park_cursor(out, line, view)?;
        out.flush()
    }

    fn park_cursor(&mut self, out: &mut impl Write, line: &LineBuf, view: View) -> io::Result<()> {
        let (buffer_row, col) = self.cursor_buffer_row_col(line);
        let screen = view.screen_row(buffer_row).unwrap_or(0);
        go_to_row(out, self.cursor_row, screen)?;
        write!(out, "\x1b[{}G", col.saturating_add(1))?;
        self.cursor_row = screen;
        Ok(())
    }

    fn cursor_buffer_row_col(&self, line: &LineBuf) -> (usize, usize) {
        let before = line.text[..line.cursor].as_bytes();
        let row = count_byte(before, b'\n');
        let start = rfind_byte(before, b'\n').map(|i| i + 1).unwrap_or(0);
        let prefix = if row == 0 {
            self.prompt_cols
        } else {
            self.cont_cols
        };
        (
            row,
            prefix + display::cols(&line.text[start..line.cursor]),
        )
    }

    /// Exposed for tests.
    #[cfg(test)]
    fn cursor_row_col(&self, line: &LineBuf) -> (usize, usize) {
        let (br, col) = self.cursor_buffer_row_col(line);
        let view = self.layout(br, line.row_count());
        (view.screen_row(br).unwrap_or(0), col)
    }
}

/// Same-width continuation gutter with ↑/↓/↕ when the window can scroll.
fn scroll_gutter(cont: &str, more_above: bool, more_below: bool) -> String {
    if !more_above && !more_below {
        return cont.to_string();
    }
    let mark = if more_above && more_below {
        '↕'
    } else if more_above {
        '↑'
    } else {
        '↓'
    };
    let mut out = String::new();
    out.push(mark);
    let target = display::cols(cont).max(1);
    while display::cols(&out) < target {
        out.push(' ');
    }
    out
}

fn write_scroll_hint(out: &mut impl Write, mark: char) -> io::Result<()> {
    write!(out, " {SCROLL_MARK}{mark}{SCROLL_MARK:#}")
}

fn write_gutter(
    out: &mut impl Write,
    cont: &str,
    more_above: bool,
    more_below: bool,
) -> io::Result<()> {
    if !more_above && !more_below {
        return write!(out, "{cont}");
    }
    let g = scroll_gutter(cont, more_above, more_below);
    let mut chars = g.chars();
    if let Some(m) = chars.next() {
        write!(out, "{SCROLL_MARK}{m}{SCROLL_MARK:#}")?;
    }
    for c in chars {
        write!(out, "{c}")?;
    }
    Ok(())
}

fn continuation_prompt(prompt: &str) -> String {
    if prompt.is_ascii() {
        let mut out = String::with_capacity(prompt.len());
        for &b in prompt.as_bytes() {
            out.push(if b == b' ' || b == b'\t' {
                b as char
            } else {
                '.'
            });
        }
        return out;
    }
    prompt
        .chars()
        .map(|c| if c.is_whitespace() { c } else { '.' })
        .collect()
}

fn go_home(out: &mut impl Write, cursor_row: usize) -> io::Result<()> {
    if cursor_row > 0 {
        write!(out, "\x1b[{cursor_row}A")?;
    }
    write!(out, "\r")
}

fn go_to_row(out: &mut impl Write, from: usize, to: usize) -> io::Result<()> {
    if from > to {
        write!(out, "\x1b[{}A", from - to)?;
    } else if to > from {
        write!(out, "\x1b[{}B", to - from)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_dots() {
        assert_eq!(continuation_prompt("> "), ". ");
        assert_eq!(continuation_prompt(">> "), ".. ");
        assert_eq!(continuation_prompt("$"), ".");
    }

    #[test]
    fn empty_buffer_keeps_placeholder_policy() {
        let s = PaintSession::with_max_height("> ", Some("msg"), DEFAULT_MAX_HEIGHT);
        assert!(s.placeholder.is_some());
        let line = LineBuf::default();
        assert!(line.text.is_empty());
        assert_eq!(s.placeholder.as_deref(), Some("msg"));
    }

    #[test]
    fn empty_cursor_parks_at_prompt_not_past_hint() {
        let s = PaintSession::with_max_height("> ", Some("message"), DEFAULT_MAX_HEIGHT);
        let line = LineBuf::default();
        let (row, col) = s.cursor_row_col(&line);
        assert_eq!(row, 0);
        assert_eq!(col, 2);
    }

    #[test]
    fn layout_scrolls_to_keep_cursor_visible() {
        let mut s = PaintSession::with_max_height("> ", None, 3);
        // 10 rows, cursor on row 7 → scroll so row 7 is last visible.
        let v = s.layout(7, 10);
        assert_eq!(v.height, 3);
        assert_eq!(v.scroll_top, 5);
        assert!(v.more_above());
        assert!(v.more_below());

        s.scroll_top = 5;
        let v = s.layout(4, 10);
        assert_eq!(v.scroll_top, 4); // cursor above window → scroll up

        let v = s.layout(9, 10);
        assert_eq!(v.scroll_top, 7);
        assert!(!v.more_below());
        assert!(v.more_above());
    }

    #[test]
    fn scroll_gutter_marks() {
        assert_eq!(scroll_gutter(". ", false, false), ". ");
        let up = scroll_gutter(". ", true, false);
        assert!(up.starts_with('↑'));
        assert_eq!(display::cols(&up), display::cols(". "));
        let down = scroll_gutter(". ", false, true);
        assert!(down.starts_with('↓'));
        let both = scroll_gutter(". ", true, true);
        assert!(both.starts_with('↕'));
    }

    #[test]
    fn max_height_clamped() {
        let s = PaintSession::with_max_height("> ", None, 0);
        assert_eq!(s.max_height(), 1);
        let s = PaintSession::with_max_height("> ", None, 999);
        assert_eq!(s.max_height(), MAX_HEIGHT_LIMIT);
    }
}
