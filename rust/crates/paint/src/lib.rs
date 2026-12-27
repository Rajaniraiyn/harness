//! Inline painter: prompt region frames and transcript printed into scrollback (pure).
//!
//! The painter owns a *region* of the terminal: the rows from where the
//! prompt starts down to the input and the suggestion menu.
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
#![cfg_attr(not(any(test, kani)), no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
mod layout;
mod style;
mod uni;
#[cfg(any(test, kani))]
mod verify;

use core::cmp::Ordering;
use core::hash::{Hash, Hasher};
use core::num::NonZeroUsize;
use core::ops::Range;

use ansi::{Mark, Mode, Seq, Sgr, seq};
use layout::{Pos, cursor_pos, layout, offset_at, row_start, rows};

pub use ansi::{Color, Size};
pub use style::{Span, Style};

/// Default input-row budget.
pub const DEFAULT_MAX_ROWS: usize = 8;
/// Suggestion rows shown at most.
pub const MENU_ROWS: usize = 6;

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
    /// The prompt. One row.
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
    /// Lines above the input, under the live one, each cut to one row (the
    /// last are dropped when short).
    pub notes: &'a [[Span<'a>; 2]],
    /// An unfinished line above the input: its last rows, at most half the
    /// screen's.
    pub live: Span<'a>,
    /// Layout cache hint (`None`: lay out every row).
    pub unchanged: Option<Unchanged>,
}

const PLAIN: Style = Style::PLAIN;
const DIM: Style = PLAIN.dim();
/// An attached file and the like.
const TOKEN: Style = PLAIN.bold().fg(Color(6));
/// What the menu is about.
const ACTIVE: Style = PLAIN.underline().fg(Color(6));

/// Gutter marks for hidden rows (above, below): none, `↓`, `↑`, `↕`.
const HIDDEN: [&str; 4] = ["", "↓", "↑", "↕"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dim {
    w: NonZeroUsize,
    h: NonZeroUsize,
}

impl Dim {
    fn of(s: Size) -> Self {
        Self {
            w: s.cols.into(),
            h: s.rows.into(),
        }
    }
}

/// Rows of each kind a frame shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// Rows of the unfinished line.
    pub live: usize,
    /// Rows of the lines above the input.
    pub notes: usize,
    /// Input rows.
    pub input: usize,
    /// Suggestion rows.
    pub menu: usize,
}

/// Rows for (input budget, menu, lines above the input) at height `h`. The
/// menu goes first; the lines above get half of the rest at most.
pub(crate) fn budget(
    h: NonZeroUsize,
    max_rows: usize,
    items: usize,
    above: usize,
) -> (usize, usize, usize) {
    let h = h.get();
    let menu = items.min(MENU_ROWS).min(h - 1);
    let above = above.min((h - menu) / 2);
    let input = max_rows.min(h - menu - above).max(1);
    (input, menu, above)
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
    /// The last rows of `s`, which is sanitized, that fit in `room` at width
    /// `w`.
    fn of(s: &str, w: NonZeroUsize, room: usize) -> Self {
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
    /// As painted.
    prompt_text: String,
    /// Its columns, which dots fill ahead of further rows of the input.
    gutter: usize,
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
    /// Bytes of the region as last painted (what a resize rewraps).
    body: Vec<u8>,
    /// Terminal row after `body` (relative to the region top).
    body_end: usize,
    /// Layout cache: where each buffer row ends.
    rows: Vec<Pos>,
    cache_w: Option<NonZeroUsize>,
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
            prompt_text: String::new(),
            gutter: 0,
            region: false,
            dim: Dim::of(Size::FALLBACK),
            cursor: Pos::ORIGIN,
            wtop: 0,
            last: Shown::default(),
            fp: 0,
            force: true,
            body: Vec::new(),
            body_end: 0,
            rows: Vec::new(),
            cache_w: None,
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
        let (input, ..) = budget(Dim::of(size).h, self.max_rows, 0, 0);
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

    /// Final frame: the whole input (no window, menu or placeholder),
    /// then the cursor on a fresh line below it. OSC 133 `C` follows.
    pub fn finish(&mut self, view: &View<'_>, size: Size, out: &mut Vec<u8>) {
        let view = View {
            placeholder: "",
            menu: None,
            notes: &[],
            live: Span::default(),
            ..view.clone()
        };
        self.paint(&view, Dim::of(size), out, true);
    }

    /// Leave the region as it is (minus the menu) and put the cursor
    /// on a fresh line below the input (before suspending, on Ctrl+C, …).
    /// Paint it without a live or status line first, or those stay too.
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
        let mut above = core::mem::take(&mut self.above);
        for &span in line {
            self.put(&mut above, span);
        }
        above.extend_from_slice(b"\r\n");
        self.above = above;
    }

    /// Vertical motion by `n` screen rows, following soft wrap,
    /// aiming for a sticky goal column. Returns the new cursor byte offset
    /// (a token edge, never inside one), or `None` on the first / last row.
    pub fn vertical(&mut self, view: &View<'_>, size: Size, n: usize, up: bool) -> Option<usize> {
        let d = Dim::of(size);
        let (cursor, crow, cpos) = self.prepare(view, d.w);
        let col = match self.goal {
            Some((at, col)) if at == cursor => col,
            _ => cpos.col,
        };
        let (mut row, mut srow) = (crow, cpos.row);
        let mut moved = false;
        for _ in 0..n {
            if up {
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
        self.build(view, row_range(view.text, row));
        let to = Pos { row: srow, col };
        let at = offset_at(self.start_of(row, d.w), &self.rp.s, d.w, to);
        let pos = self.rp.buffer_at(view.text, at);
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
                self.cursor.row < d.h.get() && self.cursor.col < d.w.get(),
                "cursor {:?} inside {d:?}",
                self.cursor
            );
            let s = self.last;
            assert!(
                s.input >= 1 && s.input <= self.max_rows,
                "input rows within the budget: {s:?}"
            );
            assert!(s.menu <= MENU_ROWS.min(d.h.get() - 1), "menu rows: {s:?}");
            assert!(
                s.live + s.notes + s.input + s.menu <= d.h.get(),
                "frame fits the height: {s:?} in {d:?}"
            );
            assert!(s.live <= d.h.get() / 2, "live rows: {s:?} in {d:?}");
            let top = s.live + s.notes;
            let input = top..top + s.input;
            assert!(input.contains(&self.body_end), "body ends on an input row");
            assert!(input.contains(&self.cursor.row), "cursor on an input row");
        }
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

    /// Recompute the prompt's pieces when it changed.
    fn sync_prompt(&mut self, prompt: &str) {
        if self.prompt == prompt {
            return;
        }
        self.prompt.clear();
        self.prompt.push_str(prompt);
        self.prompt_text.clear();
        uni::visible(prompt, &mut self.prompt_text);
        self.gutter = uni::cols(&self.prompt_text);
        self.rows.clear();
        self.force = true;
    }

    /// Where buffer row `i` starts: after the prompt (row 0) or the gutter.
    fn start_of(&self, i: usize, w: NonZeroUsize) -> Pos {
        if i == 0 {
            layout(Pos::ORIGIN, &self.prompt_text, w)
        } else {
            Pos::at(self.gutter, w)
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
    fn prepare(&mut self, view: &View<'_>, w: NonZeroUsize) -> (usize, usize, Pos) {
        if self.cache_w != Some(w) {
            self.rows.clear();
            self.cache_w = Some(w);
        }
        self.sync_prompt(view.prompt);
        self.validate(view);
        self.measure(view, w);
        let cursor = self.clamp_cursor(view);
        let (row, pos) = self.locate(view, cursor, w);
        (cursor, row, pos)
    }

    /// Make `self.rp` the row `r`.
    fn build(&mut self, view: &View<'_>, r: Range<usize>) {
        let toks = self.toks_in(r.clone());
        self.rp.build(view.text, r, &self.toks[toks], view.tokens);
    }

    /// The buffer row of offset `at` and the position within that row.
    fn locate(&mut self, view: &View<'_>, at: usize, w: NonZeroUsize) -> (usize, Pos) {
        let row = view.text[..at].matches('\n').count();
        self.build(view, row_range(view.text, row));
        let at = self.rp.painted_at(view.text, at);
        (row, cursor_pos(self.start_of(row, w), &self.rp.s, at, w))
    }

    /// Bring the layout cache up to date.
    fn measure(&mut self, view: &View<'_>, w: NonZeroUsize) {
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
            core::iter::repeat_n(Pos::ORIGIN, edited),
        );
        let mut at = row_offset(text, head);
        for i in head..head + edited {
            let r = at..text[at..].find('\n').map_or(text.len(), |k| at + k);
            at = r.end + 1;
            self.build(view, r);
            self.rows[i] = layout(self.start_of(i, w), &self.rp.s, w);
        }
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
        (view.notes, view.live.1).hash(&mut h);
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
        self.fresh = rel >= d.h.get() || total > d.h.get();
        self.cursor = Pos {
            row: rel.min(d.h.get() - 1),
            col: self.cursor.col.min(d.w.get() - 1),
        };
        self.dim = d;
        self.force = true;
    }

    /// The cursor's row after the terminal rewraps the region (as last
    /// painted, in `self.body`) from width `ow` to `nw`.
    fn reflowed(&self, ow: NonZeroUsize, nw: NonZeroUsize) -> (usize, usize) {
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
        let (input, menu_rows, notes) = budget(
            d.h,
            self.max_rows,
            view.menu.map_or(0, |m| m.items.len()),
            view.notes.len(),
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
        let room = d.h.get() - (wend - wtop).min(d.h.get()) - notes - menu_rows;
        let was = core::mem::take(&mut self.live);
        uni::visible(view.live.0, &mut self.live);
        let tail = Tail::of(&self.live, d.w, room.min(d.h.get() / 2));
        let live_rows = tail.rows;
        let top = live_rows + notes;
        let target = Pos {
            row: top + cur - wtop,
            col: cpos.col,
        };
        let fp = self.fingerprint(view, cursor);
        if !finish
            && self.region
            && !self.force
            && self.above.is_empty()
            && fp == self.fp
            && (wtop, wend - wtop) == (self.wtop, self.last.input)
            && self.extend_live(&was, tail, view.live.1, out)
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
        let mut body = core::mem::take(&mut self.body);
        body.clear();
        self.tail = tail;
        if live_rows > 0 {
            self.tail.end = self.styled(&mut body, view.live.1, &self.live[tail.from..]);
            body.extend_from_slice(b"\r\n");
        }
        for note in &view.notes[..notes] {
            let mut room = d.w.get() - 1;
            for &(text, style) in note {
                room -= self.put_marked(&mut body, (text, style), &[], room);
            }
            body.extend_from_slice(b"\r\n");
        }
        let end = top + self.body(view, cursor, &mut body, (wtop, wend, all), finish);
        if menu_rows > 0
            && let Some(menu) = &view.menu
        {
            self.paint_menu(&mut body, view, menu, menu_rows);
        }
        out.extend_from_slice(&body);
        self.body = body;
        if finish {
            self.finished(out);
            return;
        }
        move_rows(out, end + menu_rows, target.row);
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
            notes,
            input: wend - wtop,
            menu: menu_rows,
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
        let active = view.menu.and_then(|m| {
            let start = m.start.min(cursor);
            (start < cursor && text.is_char_boundary(start)).then_some(start..cursor)
        });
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
            self.build(view, r.clone());
            let start = self.start_of(i, w);
            let k0 = wtop.saturating_sub(from);
            let k1 = (wend - from).min(n);
            if from > wtop {
                f.extend_from_slice(b"\r\n");
            }
            let a = if k0 == 0 {
                let above = wtop > 0 && !gutter_shown;
                let below = wend < all && to >= wend;
                let mark = HIDDEN[usize::from(above) << 1 | usize::from(below)];
                self.lead(f, i, mark, view);
                gutter_shown = true;
                0
            } else {
                // Clipped at the top: start mid-row at the right column.
                let (a, p) = row_start(start, &self.rp.s, w, k0);
                for _ in k0..p.row.min(k1 - 1) {
                    f.extend_from_slice(b"\r\n");
                }
                if p.row < k1 {
                    f.extend(core::iter::repeat_n(b' ', p.col));
                }
                a
            };
            let b = if k1 == n {
                self.rp.s.len()
            } else {
                row_start(start, &self.rp.s, w, k1).0
            };
            let query = active.as_ref().and_then(|q| {
                let (lo, hi) = (q.start.max(r.start), q.end.min(r.end));
                (lo < hi).then(|| self.rp.painted_at(text, lo)..self.rp.painted_at(text, hi))
            });
            self.paint_run(f, a..b, query.unwrap_or_default());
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
        after
    }

    /// What precedes buffer row `i`: the prompt (and placeholder) or the
    /// gutter (first cell replaced by `mark`), with OSC 133 A/B around it.
    fn lead(&self, f: &mut Vec<u8>, i: usize, mark: &str, view: &View<'_>) {
        let osc = self.caps.osc133 && !self.running;
        if i == 0 {
            if osc {
                f.extend_from_slice(if self.rows.len() > 1 {
                    seq![Seq::Mark(Mark::PromptRows)]
                } else {
                    seq![Seq::Mark(Mark::Prompt)]
                });
            }
            f.extend_from_slice(self.prompt_text.as_bytes());
            let w = self.dim.w;
            let pe = layout(Pos::ORIGIN, &self.prompt_text, w);
            if view.text.is_empty() && pe.col > 0 {
                let room = w.get() - 1 - pe.col;
                let mut ph = String::new();
                uni::visible(view.placeholder, &mut ph);
                let cut = uni::col_to_offset(&ph, room);
                self.styled(f, DIM.italic(), &ph[..cut]);
            }
        } else {
            if osc {
                f.extend_from_slice(seq![Seq::Mark(Mark::Continuation)]);
            }
            let mut dots = self.gutter.saturating_sub(1);
            if dots > 0 && !mark.is_empty() {
                self.styled(f, DIM, mark);
                dots -= 1;
            }
            f.extend(core::iter::repeat_n(b'.', dots));
            f.extend_from_slice(if self.gutter > 0 { b" " } else { b"" });
        }
        if osc {
            f.extend_from_slice(seq![Seq::Mark(Mark::Input)]);
        }
    }

    /// Suggestion rows under the input, indented under the query start; every
    /// row stays short of the last column so none wraps.
    fn paint_menu(&mut self, f: &mut Vec<u8>, view: &View<'_>, m: &Menu<'_>, rows: usize) {
        let w = self.dim.w;
        let anchor = self
            .locate(view, view.text.floor_char_boundary(m.start), w)
            .1;
        let indent = anchor.col.min(w.get() / 2);
        let room = w.get().saturating_sub(indent + 1);
        let total = m.items.len();
        let sel = m.selected.min(total - 1);
        let (top, _) = window(m.top, sel, total, rows);
        let mut hint = String::new();
        if total > rows {
            hint = format!(" {}/{total}", sel + 1);
        }
        if hint.len() > room {
            hint.clear();
        }
        for (k, item) in (top..top + rows).zip(&m.items[top..]) {
            let hint = if k + 1 == top + rows { &*hint } else { "" };
            let mut room = room - hint.len();
            let (sign, row, detail) = if k == sel {
                ("› ", PLAIN.reverse(), DIM.reverse())
            } else {
                ("  ", PLAIN, DIM)
            };
            f.extend_from_slice(b"\r\n");
            f.extend(core::iter::repeat_n(b' ', indent));
            room -= self.put_marked(f, (sign, row), &[], room);
            room -= self.put_marked(f, (item.label, row), item.label_marks, room);
            if !item.detail.is_empty() && room > 2 {
                self.put(f, ("  ", row));
                self.put_tail(f, (item.detail, detail), item.detail_marks, room - 2);
            } else if k == sel && room > 0 {
                self.put(f, (" ", row));
            }
            self.put(f, (hint, DIM));
        }
    }

    /// Write `text`, sanitized, in `style`.
    fn put(&mut self, f: &mut Vec<u8>, (text, style): Span<'_>) {
        let mut scratch = core::mem::take(&mut self.rp.scratch);
        scratch.clear();
        uni::visible(text, &mut scratch);
        self.styled(f, style, &scratch);
        self.rp.scratch = scratch;
    }

    /// [`put`](Self::put) what fits in `room` columns, clusters starting at a
    /// byte in `marks` bold. Returns the columns used.
    fn put_marked(
        &mut self,
        f: &mut Vec<u8>,
        (text, style): Span<'_>,
        marks: &[usize],
        room: usize,
    ) -> usize {
        let styles = [style, style.bold()];
        let (mut from, mut end, mut used, mut marked) = (0, 0, 0, false);
        for (i, g) in uni::grapheme_indices(text) {
            let w = uni::grapheme_cols(g);
            if used + w > room {
                break;
            }
            let here = i..i + g.len();
            let hit = marks.iter().any(|m| here.contains(m));
            if hit != marked {
                self.put(f, (&text[from..i], styles[usize::from(marked)]));
                (from, marked) = (i, hit);
            }
            (end, used) = (here.end, used + w);
        }
        self.put(f, (&text[from..end], styles[usize::from(marked)]));
        used
    }

    /// The same keeping the end: when too long, the start is dropped for a
    /// leading `…`.
    fn put_tail(&mut self, f: &mut Vec<u8>, (text, style): Span<'_>, marks: &[usize], room: usize) {
        let cols = uni::cols(text);
        let mut skip = 0;
        if cols > room {
            self.put(f, ("…", style));
            let mut dropped = 0;
            for (i, g) in uni::grapheme_indices(text) {
                if dropped + room > cols {
                    break;
                }
                dropped += uni::grapheme_cols(g);
                skip = i + g.len();
            }
        }
        let marks: Vec<usize> = marks.iter().filter_map(|m| m.checked_sub(skip)).collect();
        self.put_marked(f, (&text[skip..], style), &marks, room);
    }

    /// `rp.s[run]` of a painted row: token labels marked, the query at
    /// `active` underlined, the rest as is (already sanitized).
    fn paint_run(&self, f: &mut Vec<u8>, run: Range<usize>, active: Range<usize>) {
        for seg in &self.rp.segs {
            let lo = seg.painted.start.max(run.start);
            let hi = seg.painted.end.min(run.end).max(lo);
            let (a, b) = (active.start.clamp(lo, hi), active.end.clamp(lo, hi));
            let (style, within) = if seg.token {
                (TOKEN, TOKEN)
            } else {
                (PLAIN, ACTIVE)
            };
            for (part, style) in [(lo..a, style), (a..b, within), (b..hi, style)] {
                self.styled(f, style, &self.rp.s[part]);
            }
        }
    }

    /// `text` in `style`, as far as there are colors. Returns where in `f`
    /// it ends.
    fn styled(&self, f: &mut Vec<u8>, style: Style, text: &str) -> usize {
        let styled = self.caps.color && style != PLAIN && !text.is_empty();
        if styled {
            style.write(f);
        }
        f.extend_from_slice(text.as_bytes());
        let end = f.len();
        if styled {
            f.extend_from_slice(seq![Seq::Style(&[Sgr::Reset])]);
        }
        end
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

/// Vertical motion from row `from` to row `to` (relative rows, no scrolling).
fn move_rows(f: &mut Vec<u8>, from: usize, to: usize) {
    match to.cmp(&from) {
        Ordering::Less => Seq::Up(from - to).write(f),
        Ordering::Equal => {}
        Ordering::Greater => Seq::Down(to - from).write(f),
    }
}

#[cfg(test)]
pub(crate) fn place_for_tests(p: &mut layout::Pos, gw: usize, w: NonZeroUsize) -> layout::Pos {
    layout::place(p, gw, w)
}

#[cfg(test)]
pub(crate) fn cells_for_tests(s: &str, w: NonZeroUsize) -> Vec<(usize, (usize, usize))> {
    layout::cells(Pos::ORIGIN, s, w)
        .map(|(i, p)| (i, (p.row, p.col)))
        .collect()
}
