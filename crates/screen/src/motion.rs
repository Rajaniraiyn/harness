//! Cursor arithmetic, kept apart from the grid so it can be proved for every
//! operation and parameter (the grid itself is too large a model for Kani).
//! `Screen` routes every cursor change through these methods.

use crate::TAB_STOP;

/// The screen's shape as the cursor sees it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bounds {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    pub(crate) autowrap: bool,
}

/// Cursor position and the pending-wrap flag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cur {
    pub(crate) row: usize,
    pub(crate) col: usize,
    /// The last column was printed; the next printable wraps first.
    pub(crate) pending: bool,
}

impl Cur {
    /// Before printing a cluster of `w` columns (`1..=cols`): whether the
    /// row must wrap first (the caller marks it soft-wrapped, then calls
    /// [`Cur::index`] and sets the column to 0). Without autowrap a cluster
    /// that does not fit overwrites the end of the row.
    pub(crate) fn print_wraps(&mut self, w: usize, b: Bounds) -> bool {
        let wrap = self.pending || (b.autowrap && self.col + w > b.cols);
        self.pending = false;
        if !wrap && self.col + w > b.cols {
            self.col = b.cols - w;
        }
        wrap
    }

    /// After printing `w` columns at the cursor.
    pub(crate) fn after_print(&mut self, w: usize, b: Bounds) {
        self.col += w;
        if self.col >= b.cols {
            self.col = b.cols - 1;
            self.pending = b.autowrap;
        }
    }

    /// Down one row; `true` when at the bottom (the caller scrolls).
    pub(crate) fn index(&mut self, b: Bounds) -> bool {
        if self.row + 1 >= b.rows {
            return true;
        }
        self.row += 1;
        false
    }

    /// Up one row; `true` when at the top (the caller scrolls down).
    pub(crate) fn reverse_index(&mut self) -> bool {
        if self.row == 0 {
            return true;
        }
        self.row -= 1;
        false
    }

    /// Up `n` rows, stopping at the top; `true` if it had to stop.
    pub(crate) fn up(&mut self, n: usize) -> bool {
        let clamped = n > self.row;
        self.row = self.row.saturating_sub(n);
        self.pending = false;
        clamped
    }

    pub(crate) fn down(&mut self, n: usize, b: Bounds) {
        self.row = self.row.saturating_add(n).min(b.rows - 1);
        self.pending = false;
    }

    pub(crate) fn left(&mut self, n: usize) {
        self.col = self.col.saturating_sub(n);
        self.pending = false;
    }

    pub(crate) fn right(&mut self, n: usize, b: Bounds) {
        self.col = self.col.saturating_add(n).min(b.cols - 1);
        self.pending = false;
    }

    pub(crate) fn goto(&mut self, row: usize, col: usize, b: Bounds) {
        self.row = row.min(b.rows - 1);
        self.col = col.min(b.cols - 1);
        self.pending = false;
    }

    pub(crate) fn tab(&mut self, b: Bounds) {
        let next = (self.col / TAB_STOP + 1) * TAB_STOP;
        self.col = next.min(b.cols - 1);
        self.pending = false;
    }

    /// In bounds; pending wrap only at the margin with autowrap on.
    pub(crate) fn check(&self, b: Bounds) {
        assert!(
            self.row < b.rows && self.col < b.cols,
            "cursor {self:?} outside {b:?}"
        );
        assert!(
            !self.pending || (b.autowrap && self.col == b.cols - 1),
            "pending wrap only at the margin"
        );
    }
}
