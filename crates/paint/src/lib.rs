//! Inline painter: prompt region frames and transcript printed into scrollback (pure).
//!
//! The painter owns a *region* of the terminal: the rows from where the
//! prompt starts down to the input, the suggestion menu and a footer hint.
//! Every call appends the bytes to write (one write per call) to a caller's
//! `Vec<u8>`; nothing here touches the terminal itself.
//!
//! * [`Painter::frame`] repaints the region: inside synchronized output
//!   (`?2026h … ?2026l`), cursor hidden, climb to the region's top, `\r ESC[J`,
//!   then every visible row. When only the cursor moved (same content, same
//!   window, same size) it emits just the cursor motion.
//! * [`Painter::print_above`] queues a transcript line; the next frame puts
//!   it above the region, whole: the terminal soft-wraps it, so it reflows,
//!   copies as one line and goes to its normal scrollback.
//! * [`View::live`] is a line still being written, shown between the
//!   transcript and the input until it is printed.
//! * [`Painter::finish`] paints the whole submitted input (not just the
//!   window) and leaves the cursor on a fresh line below it.
//!
//! Layout follows terminal soft-wrap exactly (a cluster that does not fit the
//! row moves to the next; a row filled to the margin gets an explicit line
//! break so the terminal is never left in pending-wrap state). When the input
//! needs more rows than the budget (8, or less on a short terminal) a window
//! is shown, with `↑` `↓` `↕` in the continuation gutter for hidden rows.
//! All user text, labels, menu items and transcript text pass through
//! [`text::visible`]: no control character reaches the terminal.
//!
//! Resize: the size passed to `frame` may change at any time. The painter
//! keeps the bytes of the region it last painted and, when the width
//! changes, works out where the terminal's reflow put the cursor relative to
//! the region's top ([`Caps::reflow`]; off means the terminal truncates
//! instead), so the next frame climbs exactly to the region's top.
#![forbid(unsafe_code)]

mod layout;
mod uni;
#[cfg(any(test, kani))]
mod verify;

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use ansi::{Mark, Mode, Seq, Sgr, seq};
use text::Escape;

use layout::{Pos, cursor_pos, layout, offset_at, row_start, rows};

pub use ansi::Color;

/// Default input-row budget.
pub const DEFAULT_MAX_ROWS: usize = 8;
/// Suggestion rows shown at most.
pub const MENU_ROWS: usize = 6;

/// Terminal size as reported (0 is treated as 1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
}

impl Size {
    /// `cols × rows`.
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }
}

/// Rendition of a [`Span`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[expect(clippy::struct_excessive_bools, reason = "one flag per SGR attribute")]
pub struct Style {
    /// Foreground (`None`: terminal default).
    pub fg: Option<Color>,
    /// Background (`None`: terminal default).
    pub bg: Option<Color>,
    /// Bold.
    pub bold: bool,
    /// Dim.
    pub dim: bool,
    /// Italic.
    pub italic: bool,
    /// Underline.
    pub underline: bool,
}

impl Style {
    /// No attributes.
    pub const PLAIN: Self = Self {
        fg: None,
        bg: None,
        bold: false,
        dim: false,
        italic: false,
        underline: false,
    };

    /// With a foreground color.
    #[must_use]
    pub const fn fg(mut self, c: Color) -> Self {
        self.fg = Some(c);
        self
    }

    /// With a background color.
    #[must_use]
    pub const fn bg(mut self, c: Color) -> Self {
        self.bg = Some(c);
        self
    }

    /// Bold.
    #[must_use]
    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    /// Dim.
    #[must_use]
    pub const fn dim(mut self) -> Self {
        self.dim = true;
        self
    }

    /// Italic.
    #[must_use]
    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    /// Underline.
    #[must_use]
    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }
}

/// Styled text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span<'a> {
    /// The text (sanitized when painted; a `\n` shows as `?`).
    pub text: &'a str,
    /// Its rendition.
    pub style: Style,
}

impl<'a> Span<'a> {
    /// A span.
    pub const fn new(text: &'a str, style: Style) -> Self {
        Self { text, style }
    }

    /// Unstyled text.
    pub const fn plain(text: &'a str) -> Self {
        Self::new(text, Style::PLAIN)
    }
}

/// Optional escape families (basic cursor motion and erase are assumed).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[expect(clippy::struct_excessive_bools, reason = "independent capabilities")]
pub struct Caps {
    /// OSC 133 semantic prompt marks.
    pub osc133: bool,
    /// Synchronized output (`?2026`).
    pub sync: bool,
    /// SGR styling (off under `NO_COLOR`).
    pub color: bool,
    /// The terminal rewraps soft-wrapped lines on resize (most do; xterm does not).
    pub reflow: bool,
}

impl Caps {
    /// Everything on.
    pub const ALL: Self = Self {
        osc133: true,
        sync: true,
        color: true,
        reflow: true,
    };
    /// No optional escapes, no SGR.
    pub const PLAIN: Self = Self {
        osc133: false,
        sync: false,
        color: false,
        reflow: true,
    };

    /// From `$TERM` and `$NO_COLOR` values the caller read: the Linux console
    /// prints OSC payloads (so no OSC 133 or sync), a non-empty `NO_COLOR`
    /// turns SGR off, xterm proper does not reflow.
    pub fn for_env(term: Option<&str>, no_color: Option<&str>) -> Self {
        let linux = term == Some("linux");
        Self {
            osc133: !linux,
            sync: !linux,
            color: no_color.is_none_or(str::is_empty),
            reflow: !matches!(term, Some("xterm" | "linux")),
        }
    }
}

/// An atomic token in the input (e.g. an attached `@file`), shown as its label.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Token<'a> {
    /// Bytes of the input it covers (on one row; sorted, disjoint).
    pub range: Range<usize>,
    /// What is painted instead.
    pub label: &'a str,
}

/// One suggestion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Item<'a> {
    /// Main text.
    pub label: &'a str,
    /// Dimmed text after it (trimmed from the left when long).
    pub detail: &'a str,
    /// Byte offsets of matched clusters in `label` (painted bold).
    pub label_marks: &'a [usize],
    /// Byte offsets of matched clusters in `detail`.
    pub detail_marks: &'a [usize],
}

/// An open suggestion menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Menu<'a> {
    /// The suggestions.
    pub items: &'a [Item<'a>],
    /// Selected item.
    pub selected: usize,
    /// First item shown (adjusted to keep the selection visible).
    pub top: usize,
    /// Byte offset in the input where the replaced query starts: the menu is
    /// indented under it and `start..cursor` is underlined.
    pub start: usize,
}

/// Rows the buffer did not touch since the last frame: the first `head` and
/// the last `tail` rows are identical (text and tokens), so their layout is
/// reused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Unchanged {
    /// Unchanged rows at the start.
    pub head: usize,
    /// Unchanged rows at the end.
    pub tail: usize,
}

/// What to paint: plain data, borrowed from the editor.
#[derive(Clone, Debug, Default)]
pub struct View<'a> {
    /// The prompt; may contain SGR and OSC sequences (zero width, kept), other
    /// escapes are dropped. One row.
    pub prompt: &'a str,
    /// The input; rows separated by `\n`.
    pub text: &'a str,
    /// Cursor byte offset (clamped to a char boundary, out of tokens).
    pub cursor: usize,
    /// Tokens painted as atomic labels.
    pub tokens: &'a [Token<'a>],
    /// Shown dim italic after the prompt while the input is empty.
    pub placeholder: &'a str,
    /// Suggestions under the input.
    pub menu: Option<Menu<'a>>,
    /// A hint line at the bottom of the region, if not empty (dropped first
    /// when short).
    pub footer: &'a [Span<'a>],
    /// An unfinished line above the input: its last rows, at most half the
    /// screen's.
    pub live: Span<'a>,
    /// Layout cache hint (`None`: lay out every row).
    pub unchanged: Option<Unchanged>,
}

const CYAN: Sgr = Sgr::Fg(Color::Ansi(6));
const RESET: &[u8] = seq![Seq::Style(&[Sgr::Reset])];

/// The painter's own decorations (empty when color is off).
#[derive(Clone, Copy, Debug)]
struct Deco {
    reset: &'static [u8],
    dim: &'static [u8],
    placeholder: &'static [u8],
    token: &'static [u8],
    active: &'static [u8],
    sel: &'static [u8],
    sel_dim: &'static [u8],
    mark: &'static [u8],
}

impl Deco {
    const OFF: Self = Self {
        reset: b"",
        dim: b"",
        placeholder: b"",
        token: b"",
        active: b"",
        sel: b"",
        sel_dim: b"",
        mark: b"",
    };
    const ON: Self = Self {
        reset: RESET,
        dim: seq![Seq::Style(&[Sgr::Dim])],
        placeholder: seq![Seq::Style(&[Sgr::Dim, Sgr::Italic])],
        token: seq![Seq::Style(&[Sgr::Bold, CYAN])],
        active: seq![Seq::Style(&[Sgr::Underline, CYAN])],
        sel: seq![Seq::Style(&[Sgr::Reverse])],
        sel_dim: seq![Seq::Style(&[Sgr::Dim, Sgr::Reverse])],
        mark: seq![Seq::Style(&[Sgr::Bold])],
    };
}

/// Gutter marks for hidden rows (above, below): none, `↓`, `↑`, `↕`.
const HIDDEN: [Option<char>; 4] = [None, Some('↓'), Some('↑'), Some('↕')];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dim {
    w: usize,
    h: usize,
}

impl Dim {
    fn of(s: Size) -> Self {
        Self {
            w: usize::from(s.cols).max(1),
            h: usize::from(s.rows).max(1),
        }
    }
}

/// Rows of each kind a frame shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// Rows of the unfinished line.
    pub live: usize,
    /// Input rows.
    pub input: usize,
    /// Suggestion rows.
    pub menu: usize,
    /// Footer rows.
    pub footer: usize,
}

/// Rows for (input budget, menu, footer) at height `h`.
pub(crate) fn budget(
    h: usize,
    max_rows: usize,
    items: usize,
    footer: bool,
) -> (usize, usize, usize) {
    let h = h.max(1);
    let menu = items.min(MENU_ROWS).min(h - 1);
    let footer = usize::from(footer && h - menu >= 2);
    let input = max_rows.min(h - menu - footer).max(1);
    (input, menu, footer)
}

/// Visible screen rows `top..end` of `total` around row `cur`: scrolls only
/// as far as needed and leaves no budget unused while rows above are hidden.
pub(crate) fn window(wtop: usize, cur: usize, total: usize, budget: usize) -> (usize, usize) {
    let budget = budget.max(1);
    let mut top = wtop.min(cur);
    if cur >= top + budget {
        top = cur + 1 - budget;
    }
    top = top.min(total.saturating_sub(budget));
    (top, (top + budget).min(total))
}

/// A segment of a painted row: plain text or a token label.
#[derive(Clone, Debug, Default)]
struct Seg {
    buf: Range<usize>,
    painted: Range<usize>,
    token: bool,
}

/// A buffer row as painted, with offset mapping. Reused across frames.
#[derive(Clone, Debug, Default)]
struct RowPaint {
    s: String,
    segs: Vec<Seg>,
    scratch: String,
}

impl RowPaint {
    /// Build row `r` of `text` with the tokens `toks` (validated, sorted,
    /// inside `r`), each `(start, end, index into tokens)`.
    fn build(
        &mut self,
        text: &str,
        r: Range<usize>,
        toks: &[(usize, usize, usize)],
        tokens: &[Token<'_>],
    ) {
        self.s.clear();
        self.segs.clear();
        let mut at = r.start;
        for &(s, e, k) in toks {
            if s > at {
                self.plain(text, at..s);
            }
            let p0 = self.s.len();
            uni::visible(tokens[k].label, &mut self.s);
            self.segs.push(Seg {
                buf: s..e,
                painted: p0..self.s.len(),
                token: true,
            });
            at = e;
        }
        if at < r.end || self.segs.is_empty() {
            self.plain(text, at..r.end);
        }
    }

    fn plain(&mut self, text: &str, r: Range<usize>) {
        let p0 = self.s.len();
        uni::visible(&text[r.clone()], &mut self.s);
        self.segs.push(Seg {
            buf: r,
            painted: p0..self.s.len(),
            token: false,
        });
    }

    /// Painted length of `s`.
    fn vis_len(scratch: &mut String, s: &str) -> usize {
        if uni::plain_ascii(s) {
            return s.len();
        }
        scratch.clear();
        uni::visible(s, scratch);
        scratch.len()
    }

    /// Painted offset of buffer offset `pos` (inside a token: its start).
    fn painted_at(&mut self, text: &str, pos: usize) -> usize {
        for seg in &self.segs {
            if pos < seg.buf.end || (pos == seg.buf.end && !seg.token && seg.buf.start <= pos) {
                if seg.token || pos <= seg.buf.start {
                    return seg.painted.start;
                }
                return seg.painted.start
                    + Self::vis_len(&mut self.scratch, &text[seg.buf.start..pos]);
            }
        }
        self.s.len()
    }

    /// Buffer offset of painted offset `d` (inside a label: the token's start;
    /// inside a sanitized cluster: the cluster's start).
    fn buffer_at(&mut self, text: &str, d: usize) -> usize {
        for seg in &self.segs {
            if d >= seg.painted.end {
                continue;
            }
            if seg.token || d <= seg.painted.start {
                return seg.buf.start;
            }
            let mut acc = seg.painted.start;
            for (i, g) in uni::grapheme_indices(&text[seg.buf.clone()]) {
                let n = Self::vis_len(&mut self.scratch, g);
                if acc + n > d {
                    return seg.buf.start + i;
                }
                acc += n;
            }
            return seg.buf.end;
        }
        self.segs.last().map_or(0, |s| s.buf.end)
    }
}

/// FNV-1a over words, for "did anything but the cursor change".
#[derive(Debug)]
struct Fnv(u64);

impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        // (The turn brings the high bits, where a product mixes best, down.)
        let mut mix = |w: u64| {
            self.0 = (self.0 ^ w).wrapping_mul(0x0100_0000_01b3).rotate_left(23);
        };
        let (words, rest) = bytes.as_chunks::<8>();
        for &w in words {
            mix(u64::from_ne_bytes(w));
        }
        for &b in rest {
            mix(u64::from(b));
        }
    }
}

/// Buffer bytes kept for the next frame: more than one needs, less than a
/// flood of output or a huge paste leaves behind.
const KEEP: usize = 16 << 10;

/// The last rows of the unfinished line.
#[derive(Clone, Copy, Debug, Default)]
struct Tail {
    /// How many are shown.
    rows: usize,
    /// How many there are.
    all: usize,
    /// Where in the line they start.
    from: usize,
    /// The column behind the line (0: its last row is full).
    col: usize,
    /// Where in [`Painter::body`] it ends.
    end: usize,
}

impl Tail {
    /// Sanitize `text` into `s`; its last rows that fit in `room` at width
    /// `w`.
    fn of(text: &str, s: &mut String, w: usize, room: usize) -> Self {
        uni::visible(text, s);
        let end = layout(Pos::ORIGIN, s, w);
        // The line break after a row filled to the margin is not one more row.
        let all = end.row + usize::from(end.col > 0);
        let from = if all <= room {
            0
        } else {
            row_start(Pos::ORIGIN, s, w, all - room).0
        };
        Self {
            rows: all.min(room),
            all,
            from,
            col: end.col,
            end: 0,
        }
    }
}

/// Paints one prompt region at a time; reuse it across prompts so its
/// buffers keep their capacity.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent pieces of terminal state"
)]
pub struct Painter {
    caps: Caps,
    max_rows: usize,
    prompt: String,
    /// The prompt as written: kept SGR/OSC escapes and sanitized text.
    prompt_out: String,
    /// Its visible text.
    prompt_text: String,
    /// Continuation gutter: one ASCII byte per prompt column.
    gutter: String,
    /// Whether a region is on screen (the cursor is inside it).
    region: bool,
    dim: Dim,
    /// Terminal cursor relative to the region's top-left.
    cursor: Pos,
    /// First visible input screen row.
    wtop: usize,
    last: Shown,
    fp: u64,
    force: bool,
    /// Bytes of the region as last painted (for replay and resize).
    body: Vec<u8>,
    /// Terminal row after `body` (relative to the region top).
    body_end: usize,
    /// Layout cache: where each buffer row ends.
    rows: Vec<Pos>,
    cache_w: usize,
    toks: Vec<(usize, usize, usize)>,
    rp: RowPaint,
    /// The unfinished line, sanitized.
    live: String,
    /// What of it is on screen.
    tail: Tail,
    goal: Option<(usize, usize)>,
    /// OSC 133 C sent, D not yet.
    running: bool,
    /// Transcript bytes the next frame puts above the region.
    above: Vec<u8>,
    /// After a resize the region did not survive: start below the cursor.
    fresh: bool,
    restarts: u64,
}

impl Default for Painter {
    fn default() -> Self {
        Self::new(Caps::PLAIN)
    }
}

impl Painter {
    /// A painter for a terminal with `caps`.
    pub fn new(caps: Caps) -> Self {
        Self {
            caps,
            max_rows: DEFAULT_MAX_ROWS,
            prompt: String::new(),
            prompt_out: String::new(),
            prompt_text: String::new(),
            gutter: String::new(),
            region: false,
            dim: Dim { w: 80, h: 24 },
            cursor: Pos::ORIGIN,
            wtop: 0,
            last: Shown::default(),
            fp: 0,
            force: true,
            body: Vec::new(),
            body_end: 0,
            rows: Vec::new(),
            cache_w: 0,
            toks: Vec::new(),
            rp: RowPaint::default(),
            live: String::new(),
            tail: Tail::default(),
            goal: None,
            running: false,
            above: Vec::new(),
            fresh: false,
            restarts: 0,
        }
    }

    /// Input rows at most (default [`DEFAULT_MAX_ROWS`], at least 1).
    pub fn set_max_rows(&mut self, n: usize) {
        self.max_rows = n.max(1);
        self.force = true;
    }

    /// The terminal cursor relative to the region's top-left `(row, col)`.
    pub fn cursor(&self) -> (usize, usize) {
        (self.cursor.row, self.cursor.col)
    }

    /// Whether a region is on screen.
    pub fn has_region(&self) -> bool {
        self.region
    }

    /// How many times a region that did not survive a resize (taller than
    /// the new screen) was abandoned and painted afresh below the cursor,
    /// leaving its remains above.
    pub fn restarts(&self) -> u64 {
        self.restarts
    }

    /// Rows of each kind the last full frame showed.
    pub fn shown(&self) -> Shown {
        self.last
    }

    /// Rows a page motion moves at `size`.
    pub fn page_rows(&self, size: Size) -> usize {
        let (input, _, _) = budget(Dim::of(size).h, self.max_rows, 0, false);
        input.saturating_sub(1).max(1)
    }

    /// Forget the layout cache and make the next frame a full one (after a
    /// resize or resume; the size passed to [`Painter::frame`] drives the
    /// resize logic itself).
    pub fn invalidate(&mut self) {
        self.force = true;
        self.rows.clear();
    }

    /// The previous command ended: OSC 133 `D` (with `status` if given)
    /// follows what was printed so far. Only after a [`Painter::finish`] sent `C`.
    pub fn command_done(&mut self, status: Option<i32>) {
        if self.running {
            self.running = false;
            self.force = true;
            if self.caps.osc133 {
                Seq::Mark(Mark::Done(status)).write(&mut self.above);
            }
        }
    }

    /// Paint the region for `view` at `size`.
    pub fn frame(&mut self, view: &View<'_>, size: Size, out: &mut Vec<u8>) {
        self.paint(view, Dim::of(size), out, false);
    }

    /// Final frame: the whole input (no window, menu, placeholder or footer),
    /// then the cursor on a fresh line below it. OSC 133 `C` follows.
    pub fn finish(&mut self, view: &View<'_>, size: Size, out: &mut Vec<u8>) {
        self.paint(view, Dim::of(size), out, true);
    }

    /// Leave the region as it is (minus menu and footer) and put the cursor
    /// on a fresh line below the input (before suspending, on Ctrl+C, …).
    /// Paint it without a live line first, or that stays too.
    pub fn leave(&mut self, out: &mut Vec<u8>) {
        if !self.region {
            return;
        }
        if !self.fresh {
            move_rows(out, self.cursor.row, self.body_end);
        }
        out.extend_from_slice(seq![Seq::NewLine, Seq::EraseBelow]);
        self.flush_above(out);
        self.forget();
    }

    /// Leave the region, then an empty screen: the next frame starts at its
    /// top.
    pub fn clear_screen(&mut self, out: &mut Vec<u8>) {
        self.leave(out);
        out.extend_from_slice(seq![Seq::Home, Seq::EraseScreen]);
        self.invalidate();
    }

    /// Queue a line for the transcript: the next frame prints it above the
    /// region.
    pub fn print_above(&mut self, line: &[Span<'_>]) {
        let mut above = std::mem::take(&mut self.above);
        let mut scratch = std::mem::take(&mut self.rp.scratch);
        for span in line {
            scratch.clear();
            uni::visible(span.text, &mut scratch);
            self.styled(&mut above, span.style, &scratch);
        }
        above.extend_from_slice(b"\r\n");
        self.above = above;
        self.rp.scratch = scratch;
    }

    /// Vertical motion by `n` screen rows (negative: up), following soft wrap,
    /// aiming for a sticky goal column. Returns the new cursor byte offset
    /// (a token edge, never inside one), or `None` on the first / last row.
    pub fn vertical(&mut self, view: &View<'_>, size: Size, n: isize) -> Option<usize> {
        let d = Dim::of(size);
        let (cursor, crow, cpos) = self.prepare(view, d.w);
        let col = match self.goal {
            Some((at, col)) if at == cursor => col,
            _ => cpos.col,
        };
        let (mut row, mut srow) = (crow, cpos.row);
        let mut moved = false;
        for _ in 0..n.unsigned_abs() {
            if n < 0 {
                if srow > 0 {
                    srow -= 1;
                } else if row > 0 {
                    row -= 1;
                    srow = self.rows[row].row;
                } else {
                    break;
                }
            } else if srow < self.rows[row].row {
                srow += 1;
            } else if row + 1 < self.rows.len() {
                row += 1;
                srow = 0;
            } else {
                break;
            }
            moved = true;
        }
        if !moved {
            return None;
        }
        let r = row_range(view.text, row);
        let toks = self.toks_in(r.clone());
        let mut rp = std::mem::take(&mut self.rp);
        rp.build(view.text, r, &self.toks[toks], view.tokens);
        let at = offset_at(self.start_of(row, d.w), &rp.s, d.w, Pos { row: srow, col });
        let pos = rp.buffer_at(view.text, at);
        self.rp = rp;
        self.goal = Some((pos, col));
        Some(pos)
    }

    /// Assert the painter's invariants (tests and the simulator call this).
    ///
    /// # Panics
    /// If an invariant does not hold.
    pub fn check(&self) {
        let d = self.dim;
        if self.region {
            assert!(
                self.cursor.row < d.h && self.cursor.col < d.w,
                "cursor {:?} inside {d:?}",
                self.cursor
            );
            let s = self.last;
            assert!(
                s.input >= 1 && s.input <= self.max_rows,
                "input rows within the budget: {s:?}"
            );
            assert!(s.menu <= MENU_ROWS.min(d.h - 1), "menu rows: {s:?}");
            assert!(
                s.live + s.input + s.menu + s.footer <= d.h,
                "frame fits the height: {s:?} in {d:?}"
            );
            assert!(s.live <= d.h / 2, "live rows: {s:?} in {d:?}");
            let input = s.live..s.live + s.input;
            assert!(input.contains(&self.body_end), "body ends on an input row");
            assert!(input.contains(&self.cursor.row), "cursor on an input row");
        }
        assert!(self.gutter.is_ascii(), "gutter is ASCII");
    }

    // ── internals ───────────────────────────────────────────────────────

    fn forget(&mut self) {
        self.region = false;
        self.fresh = false;
        self.cursor = Pos::ORIGIN;
        self.force = true;
    }

    fn begin(&self, out: &mut Vec<u8>) {
        if self.caps.sync {
            out.extend_from_slice(seq![Seq::Set(Mode::Sync)]);
        }
        out.extend_from_slice(seq![Seq::Hide]);
    }

    fn end(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(seq![Seq::Show]);
        if self.caps.sync {
            out.extend_from_slice(seq![Seq::Reset(Mode::Sync)]);
        }
    }

    fn flush_above(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.above);
        self.above.shrink_to(KEEP);
    }

    fn deco(&self) -> Deco {
        if self.caps.color { Deco::ON } else { Deco::OFF }
    }

    /// Recompute the prompt's pieces when it changed.
    fn sync_prompt(&mut self, prompt: &str) {
        if self.prompt == prompt {
            return;
        }
        self.prompt.clear();
        self.prompt.push_str(prompt);
        self.prompt_out.clear();
        self.prompt_text.clear();
        split_prompt(prompt, &mut self.prompt_out, &mut self.prompt_text);
        self.gutter.clear();
        for (_, g) in uni::grapheme_indices(&self.prompt_text) {
            let fill = if g.chars().all(char::is_whitespace) {
                ' '
            } else {
                '.'
            };
            self.gutter
                .extend(std::iter::repeat_n(fill, uni::grapheme_cols(g)));
        }
        self.rows.clear();
        self.force = true;
    }

    /// Where buffer row `i` starts: after the prompt (row 0) or the gutter.
    fn start_of(&self, i: usize, w: usize) -> Pos {
        if i == 0 {
            layout(Pos::ORIGIN, &self.prompt_text, w)
        } else {
            Pos::at(self.gutter.len(), w)
        }
    }

    /// Keep the well-formed tokens: in bounds, on char boundaries, non-empty,
    /// sorted and disjoint, no line break inside.
    fn validate(&mut self, view: &View<'_>) {
        self.toks.clear();
        let text = view.text;
        let mut end = 0;
        for (k, t) in view.tokens.iter().enumerate() {
            let (s, e) = (t.range.start, t.range.end);
            let ok = s < e
                && e <= text.len()
                && s >= end
                && text.is_char_boundary(s)
                && text.is_char_boundary(e)
                && !text.as_bytes()[s..e].contains(&b'\n');
            if ok {
                self.toks.push((s, e, k));
                end = e;
            }
        }
    }

    /// The cursor on a char boundary, out of any token (to its start).
    fn clamp_cursor(&self, view: &View<'_>) -> usize {
        let text = view.text;
        let mut c = text.floor_char_boundary(view.cursor);
        if let Some(&(s, _, _)) = self.toks.iter().find(|&&(s, e, _)| s < c && c < e) {
            c = s;
        }
        c
    }

    /// Validated tokens inside `r` (as an index range into `self.toks`).
    fn toks_in(&self, r: Range<usize>) -> Range<usize> {
        let a = self.toks.partition_point(|t| t.0 < r.start);
        let b = self.toks.partition_point(|t| t.1 <= r.end);
        a..b.max(a)
    }

    /// Lay out `view` at width `w`: the cursor, its buffer row and its
    /// position within that row.
    fn prepare(&mut self, view: &View<'_>, w: usize) -> (usize, usize, Pos) {
        if w != self.cache_w {
            self.rows.clear();
            self.cache_w = w;
        }
        self.sync_prompt(view.prompt);
        self.validate(view);
        let cursor = self.clamp_cursor(view);
        let (row, pos) = self.measure(view, cursor, w);
        (cursor, row, pos)
    }

    /// Bring the layout cache up to date; returns the cursor's buffer row and
    /// its position within that row.
    fn measure(&mut self, view: &View<'_>, cursor: usize, w: usize) -> (usize, Pos) {
        let text = view.text;
        let total = text.bytes().filter(|&b| b == b'\n').count() + 1;
        let cached = self.rows.len();
        let (head, tail) = match view.unchanged {
            Some(u) if cached > 0 => {
                let head = u.head.min(cached).min(total);
                (head, u.tail.min(cached - head).min(total - head))
            }
            _ => (0, 0),
        };
        let edited = total - head - tail;
        self.rows.splice(
            head..cached - tail,
            std::iter::repeat_n(Pos::ORIGIN, edited),
        );
        let mut rp = std::mem::take(&mut self.rp);
        let mut at = row_offset(text, head);
        for i in head..head + edited {
            let r = at..text[at..].find('\n').map_or(text.len(), |k| at + k);
            at = r.end + 1;
            let toks = self.toks_in(r.clone());
            rp.build(text, r, &self.toks[toks], view.tokens);
            self.rows[i] = layout(self.start_of(i, w), &rp.s, w);
        }
        let crow = text[..cursor].matches('\n').count();
        let r = row_range(text, crow);
        let toks = self.toks_in(r.clone());
        rp.build(text, r, &self.toks[toks], view.tokens);
        let pc = rp.painted_at(text, cursor);
        let pos = cursor_pos(self.start_of(crow, w), &rp.s, pc, w);
        self.rp = rp;
        (crow, pos)
    }

    fn row_top(&self, i: usize) -> usize {
        self.rows[..i].iter().map(|&p| rows(p)).sum()
    }

    fn fingerprint(&self, view: &View<'_>, cursor: usize) -> u64 {
        let mut h = Fnv(0xcbf2_9ce4_8422_2325);
        view.prompt.hash(&mut h);
        view.text.hash(&mut h);
        for &(s, e, k) in &self.toks {
            (s, e, view.tokens[k].label).hash(&mut h);
        }
        if view.text.is_empty() {
            view.placeholder.hash(&mut h);
        }
        if let Some(m) = &view.menu {
            (m, cursor).hash(&mut h);
        }
        (view.footer, view.live.style).hash(&mut h);
        (self.max_rows, self.caps).hash(&mut h);
        h.finish()
    }

    /// The terminal changed size since the last paint: work out where the
    /// cursor is relative to the region's top now.
    fn resize_to(&mut self, d: Dim) {
        let old = self.dim;
        let nw = if self.caps.reflow { d.w } else { old.w };
        let (rel, total) = self.reflowed(old.w, nw);
        // The region no longer fits: the terminal pushed its top off the
        // screen (or will have), so the row a climb would land on may be the
        // soft-wrapped tail of stale rows above. Start afresh below instead
        // of climbing: never risk the transcript.
        self.fresh = rel >= d.h || total > d.h;
        self.cursor = Pos {
            row: rel.min(d.h - 1),
            col: self.cursor.col.min(d.w - 1),
        };
        self.dim = d;
        self.force = true;
    }

    /// The cursor's row after the terminal rewraps the region (as last
    /// painted, in `self.body`) from width `ow` to `nw`.
    fn reflowed(&self, ow: usize, nw: usize) -> (usize, usize) {
        let body = String::from_utf8_lossy(&self.body);
        let mut widths: Vec<u8> = Vec::new();
        let (mut top_old, mut top_new) = (0, 0);
        let mut rel = None;
        for seg in body.split("\r\n") {
            widths.clear();
            for (_, g) in uni::grapheme_indices(&uni::strip_escapes(seg)) {
                let gw = layout::cols_at(g, ow);
                if gw > 0 {
                    widths.push(gw as u8);
                }
            }
            let n_old = layout::line_rows(&widths, ow);
            if rel.is_none() && self.cursor.row < top_old + n_old {
                let t = Pos {
                    row: self.cursor.row - top_old,
                    col: self.cursor.col,
                };
                let idx = layout::line_index_at(&widths, t, ow);
                rel = Some(top_new + layout::line_row_of(&widths, idx, nw));
            }
            top_old += n_old;
            top_new += layout::line_rows(&widths, nw);
        }
        let rel = rel.unwrap_or(top_new + self.cursor.row.saturating_sub(top_old));
        (rel, top_new.max(rel + 1))
    }

    /// Go to the region's top-left, ready to paint (`\r ESC[J` included).
    fn climb(&mut self, out: &mut Vec<u8>) {
        if self.region && self.fresh {
            self.restarts += 1;
            out.extend_from_slice(seq![Seq::EraseLine, Seq::NewLine]);
        } else if self.region {
            move_rows(out, self.cursor.row, 0);
        }
        self.fresh = false;
        out.extend_from_slice(seq![Seq::Return, Seq::EraseBelow]);
    }

    fn paint(&mut self, view: &View<'_>, d: Dim, out: &mut Vec<u8>, finish: bool) {
        if self.region && d != self.dim {
            self.resize_to(d);
        }
        self.dim = d;
        let (cursor, crow, cpos) = self.prepare(view, d.w);
        let items = if finish {
            0
        } else {
            view.menu.map_or(0, |m| m.items.len())
        };
        let (input, menu_rows, footer_rows) = budget(
            d.h,
            if finish { usize::MAX } else { self.max_rows },
            items,
            !finish && !view.footer.is_empty(),
        );
        let cur = self.row_top(crow) + cpos.row;
        let all = self.row_top(self.rows.len());
        let (wtop, mut wend) = if finish {
            (0, all)
        } else {
            window(self.wtop, cur, all, input)
        };
        if menu_rows > 0 {
            wend = (cur + 1).clamp(wtop + 1, wend);
        }
        let room = d.h - (wend - wtop).min(d.h) - menu_rows - footer_rows;
        let was = std::mem::take(&mut self.live);
        let tail = if finish {
            Tail::default()
        } else {
            Tail::of(view.live.text, &mut self.live, d.w, room.min(d.h / 2))
        };
        let live_rows = tail.rows;
        let target = Pos {
            row: live_rows + cur - wtop,
            col: cpos.col,
        };
        let fp = self.fingerprint(view, cursor);
        if !finish
            && self.region
            && !self.force
            && self.above.is_empty()
            && fp == self.fp
            && (wtop, wend - wtop) == (self.wtop, self.last.input)
            && self.extend_live(&was, tail, view.live.style, out)
        {
            if target != self.cursor {
                move_rows(out, self.cursor.row, target.row);
                Seq::Column(target.col + 1).write(out);
                self.cursor = target;
            }
            return;
        }

        self.begin(out);
        self.climb(out);
        self.flush_above(out);
        let mut body = std::mem::take(&mut self.body);
        body.clear();
        self.tail = tail;
        if live_rows > 0 {
            self.tail.end = self.paint_live(&mut body, view.live.style, tail.from);
        }
        let end = live_rows + self.body(view, cursor, &mut body, (wtop, wend, all), finish);
        if menu_rows > 0
            && let Some(m) = &view.menu
        {
            self.paint_menu(&mut body, view, m, menu_rows);
        }
        if footer_rows > 0 {
            body.extend_from_slice(b"\r\n");
            self.paint_footer(&mut body, view.footer);
        }
        out.extend_from_slice(&body);
        self.body = body;
        if finish {
            self.finished(out);
            return;
        }
        move_rows(out, end + menu_rows + footer_rows, target.row);
        Seq::Column(target.col + 1).write(out);
        self.end(out);
        self.region = true;
        self.cursor = target;
        self.body_end = end;
        self.wtop = wtop;
        self.fp = fp;
        self.force = false;
        self.last = Shown {
            live: live_rows,
            input: wend - wtop,
            menu: menu_rows,
            footer: footer_rows,
        };
    }

    /// Bring the unfinished line on screen, `was`, up to date by writing
    /// only what it grew by, and leave the cursor behind that. `false`: it
    /// takes a frame (and nothing was written).
    fn extend_live(&mut self, was: &str, new: Tail, style: Style, out: &mut Vec<u8>) -> bool {
        let old = self.tail;
        let Some(more) = self.live.strip_prefix(was) else {
            return false;
        };
        if more.is_empty() {
            return new.rows == old.rows;
        }
        // Behind a full row the terminal's cursor has nowhere to be; and a
        // cluster that goes on has to be written whole.
        if old.rows == 0
            || old.col == 0
            || (new.rows, new.all, new.from) != (old.rows, old.all, old.from)
            || !uni::is_boundary(&self.live, was.len())
        {
            return false;
        }
        move_rows(out, self.cursor.row, old.rows - 1);
        Seq::Column(old.col + 1).write(out);
        self.styled(out, style, more);
        self.body.splice(old.end..old.end, more.bytes());
        self.tail = Tail {
            end: old.end + more.len(),
            ..new
        };
        self.cursor.row = old.rows - 1;
        // (Where in that row does not matter: the caller goes elsewhere.)
        self.cursor.col = usize::MAX;
        true
    }

    /// Go below the final frame; what follows is the command's output.
    fn finished(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"\r\n");
        self.end(out);
        if self.caps.osc133 {
            out.extend_from_slice(seq![Seq::Mark(Mark::Output)]);
            self.running = true;
        }
        self.forget();
        self.wtop = 0;
        self.goal = None;
        self.rows.clear();
        self.last = Shown::default();
        // (The whole input may have been long.)
        self.body.shrink_to(KEEP);
        self.rp.s.shrink_to(KEEP);
    }

    /// The input rows `wtop..wend` of `all`; returns the terminal row after them.
    #[expect(
        clippy::many_single_char_names,
        reason = "layout math: rows, widths, frames"
    )]
    fn body(
        &mut self,
        view: &View<'_>,
        cursor: usize,
        f: &mut Vec<u8>,
        win: (usize, usize, usize),
        finish: bool,
    ) -> usize {
        let (wtop, wend, all) = win;
        let text = view.text;
        let w = self.dim.w;
        let deco = self.deco();
        let active = view.menu.filter(|_| !finish).and_then(|m| {
            let start = m.start.min(cursor);
            (start < cursor && text.is_char_boundary(start)).then_some(start..cursor)
        });
        let mut rp = std::mem::take(&mut self.rp);
        let mut gutter_shown = false;
        let (mut from, mut after, mut at) = (0, 0, 0);
        let nrows = self.rows.len();
        for i in 0..nrows {
            let r = at..text[at..].find('\n').map_or(text.len(), |k| at + k);
            at = r.end + 1;
            let end = self.rows[i];
            let n = rows(end);
            let to = from + n;
            if to <= wtop {
                from = to;
                continue;
            }
            if from >= wend {
                break;
            }
            let toks = self.toks_in(r.clone());
            rp.build(text, r.clone(), &self.toks[toks], view.tokens);
            let start = self.start_of(i, w);
            let k0 = wtop.saturating_sub(from);
            let k1 = (wend - from).min(n);
            if from > wtop {
                f.extend_from_slice(b"\r\n");
            }
            let a = if k0 == 0 {
                let above = wtop > 0 && !gutter_shown;
                let below = wend < all && to >= wend;
                self.lead(
                    f,
                    i,
                    text.is_empty() && !finish,
                    HIDDEN[usize::from(above) << 1 | usize::from(below)],
                    deco,
                    view,
                );
                gutter_shown = true;
                0
            } else {
                // Clipped at the top: start mid-row at the right column.
                let (a, p) = row_start(start, &rp.s, w, k0);
                for _ in k0..p.row.min(k1 - 1) {
                    f.extend_from_slice(b"\r\n");
                }
                if p.row < k1 {
                    f.extend(std::iter::repeat_n(b' ', p.col));
                }
                a
            };
            let b = if k1 == n {
                rp.s.len()
            } else {
                row_start(start, &rp.s, w, k1).0
            };
            let query = active.as_ref().and_then(|q| {
                let (lo, hi) = (q.start.max(r.start), q.end.min(r.end));
                (lo < hi).then(|| rp.painted_at(text, lo)..rp.painted_at(text, hi))
            });
            paint_run(f, &rp, a..b, query.as_ref(), deco);
            let last_row = i + 1 == nrows;
            let exact = k1 == n && end.col == 0 && end.row > k0;
            if exact && !(finish && last_row) {
                f.extend_from_slice(b"\r\n");
            }
            let last = if k1 < n {
                k1 - 1
            } else if exact && finish && last_row {
                end.row - 1
            } else {
                end.row
            };
            after = from + last - wtop;
            from = to;
        }
        self.rp = rp;
        after
    }

    /// What precedes buffer row `i`: the prompt (and placeholder) or the
    /// gutter (first cell replaced by `mark`), with OSC 133 A/B around it.
    fn lead(
        &self,
        f: &mut Vec<u8>,
        i: usize,
        hint: bool,
        mark: Option<char>,
        s: Deco,
        view: &View<'_>,
    ) {
        let osc = self.caps.osc133 && !self.running;
        if i == 0 {
            if osc {
                f.extend_from_slice(if self.rows.len() > 1 {
                    seq![Seq::Mark(Mark::PromptRows)]
                } else {
                    seq![Seq::Mark(Mark::Prompt)]
                });
            }
            f.extend_from_slice(self.prompt_out.as_bytes());
            let w = self.dim.w;
            let pe = layout(Pos::ORIGIN, &self.prompt_text, w);
            if hint && !view.placeholder.is_empty() && pe.col > 0 {
                let room = w - 1 - pe.col;
                let mut ph = String::new();
                uni::visible(view.placeholder, &mut ph);
                let cut = fit(&ph, room);
                if cut > 0 {
                    f.extend_from_slice(s.placeholder);
                    f.extend_from_slice(&ph.as_bytes()[..cut]);
                    f.extend_from_slice(s.reset);
                }
            }
        } else {
            if osc {
                f.extend_from_slice(seq![Seq::Mark(Mark::Continuation)]);
            }
            match mark.filter(|_| !self.gutter.is_empty()) {
                Some(m) => {
                    f.extend_from_slice(s.dim);
                    push_char(f, m);
                    f.extend_from_slice(s.reset);
                    f.extend_from_slice(&self.gutter.as_bytes()[1..]);
                }
                None => f.extend_from_slice(self.gutter.as_bytes()),
            }
        }
        if osc {
            f.extend_from_slice(seq![Seq::Mark(Mark::Input)]);
        }
    }

    /// Suggestion rows under the input, indented under the query start; every
    /// row stays short of the last column so none wraps.
    #[expect(
        clippy::many_single_char_names,
        reason = "layout math: rows, widths, frames"
    )]
    fn paint_menu(&mut self, f: &mut Vec<u8>, view: &View<'_>, m: &Menu<'_>, rows: usize) {
        let s = self.deco();
        let w = self.dim.w;
        let text = view.text;
        let start = text.floor_char_boundary(m.start);
        let row = text[..start].matches('\n').count();
        let r = row_range(text, row);
        let toks = self.toks_in(r.clone());
        let mut rp = std::mem::take(&mut self.rp);
        rp.build(text, r, &self.toks[toks], view.tokens);
        let pc = rp.painted_at(text, start);
        let anchor = cursor_pos(self.start_of(row, w), &rp.s, pc, w).col;
        let mut scratch = std::mem::take(&mut rp.scratch);
        self.rp = rp;
        let indent = anchor.min(w / 2);
        let room0 = w.saturating_sub(indent + 1);
        let total = m.items.len();
        let sel = m.selected.min(total - 1);
        let mut top = m.top.min(sel);
        if sel >= top + rows {
            top = sel + 1 - rows;
        }
        top = top.min(total - rows);
        let hint = if total > rows {
            format!(" {}/{total}", sel + 1)
        } else {
            String::new()
        };
        let hint = if hint.len() > room0 { "" } else { &hint };
        for (k, item) in m.items[top..top + rows].iter().enumerate() {
            let selected = top + k == sel;
            let last = k + 1 == rows;
            let mut room = room0.saturating_sub(if last { hint.len() } else { 0 });
            let (row_style, detail_style) = if selected {
                (s.sel, s.sel_dim)
            } else {
                (&b""[..], s.dim)
            };
            f.extend_from_slice(b"\r\n");
            f.extend(std::iter::repeat_n(b' ', indent));
            f.extend_from_slice(row_style);
            if room > 0 {
                push_char(f, if selected { '›' } else { ' ' });
                room -= 1;
            }
            if room > 0 {
                f.push(b' ');
                room -= 1;
            }
            room -= push_marked(
                f,
                item.label,
                item.label_marks,
                room,
                s,
                row_style,
                &mut scratch,
            );
            if !item.detail.is_empty() && room > 2 {
                f.extend_from_slice(b"  ");
                f.extend_from_slice(detail_style);
                push_tail(
                    f,
                    item.detail,
                    item.detail_marks,
                    room - 2,
                    s,
                    detail_style,
                    &mut scratch,
                );
                room = 0;
            }
            if selected && room > 0 {
                f.push(b' ');
            }
            f.extend_from_slice(s.reset);
            if last && !hint.is_empty() {
                f.extend_from_slice(s.dim);
                f.extend_from_slice(hint.as_bytes());
                f.extend_from_slice(s.reset);
            }
        }
        self.rp.scratch = scratch;
    }

    /// `text` in `style`, as far as there are colors. Returns where in `f`
    /// it ends.
    fn styled(&self, f: &mut Vec<u8>, style: Style, text: &str) -> usize {
        let styled = self.caps.color && style != Style::PLAIN;
        if styled {
            sgr(f, style);
        }
        f.extend_from_slice(text.as_bytes());
        let end = f.len();
        if styled {
            f.extend_from_slice(RESET);
        }
        end
    }

    /// The unfinished line from `from` on, and the end of its last row.
    /// Returns where in `f` the line ends.
    fn paint_live(&self, f: &mut Vec<u8>, style: Style, from: usize) -> usize {
        let end = self.styled(f, style, &self.live[from..]);
        f.extend_from_slice(b"\r\n");
        end
    }

    /// The footer, cut to stay short of the last column.
    fn paint_footer(&mut self, f: &mut Vec<u8>, line: &[Span<'_>]) {
        let mut room = self.dim.w - 1;
        let mut scratch = std::mem::take(&mut self.rp.scratch);
        for span in line {
            if room == 0 {
                break;
            }
            scratch.clear();
            uni::visible(span.text, &mut scratch);
            let cut = fit(&scratch, room);
            if cut == 0 {
                continue;
            }
            room -= uni::cols(&scratch[..cut]);
            self.styled(f, span.style, &scratch[..cut]);
        }
        self.rp.scratch = scratch;
    }
}

/// Byte offset of `text` row `i` (`text.len()` past the end).
fn row_offset(text: &str, i: usize) -> usize {
    if i == 0 {
        return 0;
    }
    text.match_indices('\n')
        .nth(i - 1)
        .map_or(text.len(), |(k, _)| k + 1)
}

/// Byte range of row `i` (empty at the end past the last row).
fn row_range(text: &str, i: usize) -> Range<usize> {
    let a = row_offset(text, i);
    a..text[a..].find('\n').map_or(text.len(), |k| a + k)
}

/// Split a prompt into what to write (SGR and OSC kept, other escapes
/// dropped, text sanitized) and its visible text.
fn split_prompt(prompt: &str, out: &mut String, plain: &mut String) {
    let mut rest = prompt;
    loop {
        let (text, escape) = rest.split_at(rest.find('\x1b').unwrap_or(rest.len()));
        let p0 = plain.len();
        uni::visible(text, plain);
        out.push_str(&plain[p0..]);
        if escape.is_empty() {
            break;
        }
        // Escapes are ASCII, so `end` is a char boundary unless a sequence
        // swallowed part of a multi-byte char: then drop that too.
        let (end, kind) = uni::escape(escape.as_bytes());
        if kind != Escape::Other && escape.is_char_boundary(end) {
            out.push_str(&escape[..end]);
        }
        rest = &escape[escape.ceil_char_boundary(end)..];
    }
}

/// Bytes of `s` (sanitized) that fit `room` columns, whole clusters.
fn fit(s: &str, room: usize) -> usize {
    let mut used = 0;
    for (i, g) in uni::grapheme_indices(s) {
        let w = uni::grapheme_cols(g);
        if used + w > room {
            return i;
        }
        used += w;
    }
    s.len()
}

/// `body[run]` of a painted row: token labels in the token style, the open
/// query underlined, the rest as is (already sanitized).
fn paint_run(
    f: &mut Vec<u8>,
    rp: &RowPaint,
    run: Range<usize>,
    active: Option<&Range<usize>>,
    s: Deco,
) {
    let body = rp.s.as_bytes();
    for seg in &rp.segs {
        let (lo, hi) = (
            seg.painted.start.max(run.start),
            seg.painted.end.min(run.end),
        );
        if lo >= hi {
            continue;
        }
        if seg.token {
            f.extend_from_slice(s.token);
            f.extend_from_slice(&body[lo..hi]);
            f.extend_from_slice(s.reset);
            continue;
        }
        match active.map(|a| (a.start.max(lo), a.end.min(hi))) {
            Some((alo, ahi)) if alo < ahi => {
                f.extend_from_slice(&body[lo..alo]);
                f.extend_from_slice(s.active);
                f.extend_from_slice(&body[alo..ahi]);
                f.extend_from_slice(s.reset);
                f.extend_from_slice(&body[ahi..hi]);
            }
            _ => f.extend_from_slice(&body[lo..hi]),
        }
    }
}

/// Append `text` sanitized within `room` columns, clusters starting at a byte
/// in `marks` bold (then `restore`). Returns the columns used.
fn push_marked(
    f: &mut Vec<u8>,
    text: &str,
    marks: &[usize],
    room: usize,
    s: Deco,
    restore: &[u8],
    scratch: &mut String,
) -> usize {
    let mut used = 0;
    let mut marks = marks.iter().copied().peekable();
    for (i, g) in uni::grapheme_indices(text) {
        let w = uni::grapheme_cols(g);
        if used + w > room {
            break;
        }
        while marks.next_if(|&m| m < i).is_some() {}
        let hit = marks.next_if(|&m| m < i + g.len()).is_some();
        if hit {
            f.extend_from_slice(s.mark);
        }
        scratch.clear();
        uni::visible(g, scratch);
        f.extend_from_slice(scratch.as_bytes());
        if hit {
            f.extend_from_slice(s.reset);
            f.extend_from_slice(restore);
        }
        used += w;
    }
    used
}

/// [`push_marked`] keeping the end: when too long, the start is dropped for
/// a leading `…`.
fn push_tail(
    f: &mut Vec<u8>,
    text: &str,
    marks: &[usize],
    room: usize,
    s: Deco,
    restore: &[u8],
    scratch: &mut String,
) -> usize {
    let cols = uni::cols(text);
    if cols <= room {
        return push_marked(f, text, marks, room, s, restore, scratch);
    }
    if room == 0 {
        return 0;
    }
    let cut = cols + 1 - room;
    let mut dropped = 0;
    let mut skip = text.len();
    for (i, g) in uni::grapheme_indices(text) {
        dropped += uni::grapheme_cols(g);
        if dropped >= cut {
            skip = i + g.len();
            break;
        }
    }
    push_char(f, '…');
    let shifted: Vec<usize> = marks
        .iter()
        .filter(|&&m| m >= skip)
        .map(|m| m - skip)
        .collect();
    1 + push_marked(f, &text[skip..], &shifted, room - 1, s, restore, scratch)
}

fn push_char(f: &mut Vec<u8>, c: char) {
    let mut b = [0; 4];
    f.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
}

/// Vertical motion from row `from` to row `to` (relative rows, no scrolling).
fn move_rows(f: &mut Vec<u8>, from: usize, to: usize) {
    match to.cmp(&from) {
        Ordering::Less => Seq::Up(from - to).write(f),
        Ordering::Equal => {}
        Ordering::Greater => Seq::Down(to - from).write(f),
    }
}

fn sgr(f: &mut Vec<u8>, s: Style) {
    let attributes = [
        s.bold.then_some(Sgr::Bold),
        s.dim.then_some(Sgr::Dim),
        s.italic.then_some(Sgr::Italic),
        s.underline.then_some(Sgr::Underline),
        s.fg.map(Sgr::Fg),
        s.bg.map(Sgr::Bg),
    ];
    let mut on = [Sgr::Reset; 6];
    let mut n = 0;
    for attribute in attributes.into_iter().flatten() {
        on[n] = attribute;
        n += 1;
    }
    Seq::Style(&on[..n]).write(f);
}

#[cfg(test)]
pub(crate) fn place_for_tests(p: &mut layout::Pos, gw: usize, w: usize) -> layout::Pos {
    layout::place(p, gw, w)
}

#[cfg(test)]
pub(crate) fn cells_for_tests(s: &str, w: usize) -> Vec<(usize, (usize, usize))> {
    layout::cells(Pos::ORIGIN, s, w)
        .map(|(i, p)| (i, (p.row, p.col)))
        .collect()
}
