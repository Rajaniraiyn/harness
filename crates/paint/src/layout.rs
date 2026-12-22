//! Soft-wrap layout, exactly as a terminal with autowrap places clusters:
//! a cluster that does not fit the rest of the row goes to the next row
//! (a wide char leaves a gap), a row filled to the margin continues on the
//! next. Positions are relative to the start of a buffer row's first screen
//! row. Rows are laid out *as painted* (sanitized, tokens shown as labels),
//! so tabs are already spaces and no control reaches here.

use crate::uni;

/// A screen position: row and column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Pos {
    pub(crate) row: usize,
    pub(crate) col: usize,
}

impl Pos {
    pub(crate) const ORIGIN: Self = Self { row: 0, col: 0 };

    /// Column `x` of a run of single-column cells from the origin at width `w`.
    pub(crate) fn at(x: usize, w: usize) -> Self {
        let w = w.max(1);
        Self {
            row: x / w,
            col: x % w,
        }
    }
}

/// Place a cluster of `gw` columns (already at most `w`) at `p`: returns where
/// it starts and moves `p` past it (to the next row's start at the margin).
pub(crate) fn place(p: &mut Pos, gw: usize, w: usize) -> Pos {
    if p.col > 0 && p.col + gw > w {
        *p = Pos {
            row: p.row + 1,
            col: 0,
        };
    }
    let start = *p;
    p.col += gw;
    if p.col >= w {
        *p = Pos {
            row: p.row + 1,
            col: p.col - w,
        };
    }
    start
}

/// Columns a cluster takes at width `w` (a cluster wider than the screen is
/// clamped, as the screen model clamps it).
pub(crate) fn cols_at(g: &str, w: usize) -> usize {
    uni::grapheme_cols(g).min(w.max(1))
}

/// The cluster boundaries of `body` laid out from `start` at width `w`,
/// each with where its cluster starts, then `(body.len(), end)`.
pub(crate) struct Cells<'a, I> {
    w: usize,
    p: Pos,
    it: I,
    len: Option<usize>,
    _body: std::marker::PhantomData<&'a str>,
}

impl<'a, I: Iterator<Item = (usize, &'a str)>> Iterator for Cells<'a, I> {
    type Item = (usize, Pos);

    fn next(&mut self) -> Option<Self::Item> {
        let Some((i, g)) = self.it.next() else {
            return self.len.take().map(|len| (len, self.p));
        };
        let gw = cols_at(g, self.w);
        Some((i, place(&mut self.p, gw, self.w)))
    }
}

pub(crate) fn cells(
    start: Pos,
    body: &str,
    w: usize,
) -> Cells<'_, impl Iterator<Item = (usize, &str)>> {
    Cells {
        w: w.max(1),
        p: start,
        it: uni::grapheme_indices(body),
        len: Some(body.len()),
        _body: std::marker::PhantomData,
    }
}

/// Linear advance over `n` single-column cells from `start`.
fn linear(start: Pos, n: usize, w: usize) -> Pos {
    let w = w.max(1);
    let x = start.col + n;
    Pos {
        row: start.row + x / w,
        col: x % w,
    }
}

/// Where `body` ends when laid out from `start`.
pub(crate) fn layout(start: Pos, body: &str, w: usize) -> Pos {
    cursor_pos(start, body, body.len(), w)
}

/// Where the cursor at byte `cur` of `body` shows: on the cluster starting at
/// the first boundary at or after `cur` (so before a wide char that wrapped
/// early it sits at the next row's start, not in the gap), else at the end.
pub(crate) fn cursor_pos(start: Pos, body: &str, cur: usize, w: usize) -> Pos {
    if uni::plain_ascii(body) {
        return linear(start, cur.min(body.len()), w);
    }
    cells(start, body, w)
        .find(|&(i, _)| i >= cur)
        .map_or(start, |(_, p)| p)
}

/// The first boundary of `body` whose cluster starts on screen row `k` or
/// later, and that position (`(body.len(), end)` if none).
pub(crate) fn row_start(start: Pos, body: &str, w: usize, k: usize) -> (usize, Pos) {
    cells(start, body, w)
        .find(|&(_, p)| p.row >= k)
        .unwrap_or((body.len(), start))
}

/// The boundary on screen row `t.row` nearest column `t.col` without passing
/// it (the row's first when `t.col` is before it).
pub(crate) fn offset_at(start: Pos, body: &str, w: usize, t: Pos) -> usize {
    let mut from_row = cells(start, body, w).skip_while(|&(_, p)| p.row < t.row);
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

/// Screen rows a buffer row ending at `end` occupies.
pub(crate) fn rows(end: Pos) -> usize {
    end.row + 1
}

// ── what the terminal holds: hard lines of cluster widths ─────────────────

/// Rows a hard line of cluster `widths` occupies at width `w` (a line that
/// ends exactly at the margin takes no extra row: the terminal is left in
/// the pending-wrap state).
pub(crate) fn line_rows(widths: &[u8], w: usize) -> usize {
    let (mut p, mut last) = (Pos::ORIGIN, None);
    for &gw in widths {
        last = Some(place(&mut p, usize::from(gw).min(w.max(1)), w.max(1)));
    }
    match last {
        Some(l) => l.row + 1,
        None => 1,
    }
}

/// Row (within its hard line) where a cursor on cluster `idx` shows at width
/// `w`; `idx == len` is just after the line (on its last row if it ends at
/// the margin).
pub(crate) fn line_row_of(widths: &[u8], idx: usize, w: usize) -> usize {
    let w = w.max(1);
    let mut p = Pos::ORIGIN;
    for (i, &gw) in widths.iter().enumerate() {
        let start = place(&mut p, usize::from(gw).min(w), w);
        if i == idx {
            return start.row;
        }
    }
    if widths.is_empty() {
        0
    } else if p.col == 0 {
        p.row - 1
    } else {
        p.row
    }
}

/// Index of the first cluster of a hard line starting at or after `t` at
/// width `w` (`len` if none).
pub(crate) fn line_index_at(widths: &[u8], t: Pos, w: usize) -> usize {
    let w = w.max(1);
    let mut p = Pos::ORIGIN;
    for (i, &gw) in widths.iter().enumerate() {
        if place(&mut p, usize::from(gw).min(w), w) >= t {
            return i;
        }
    }
    widths.len()
}
