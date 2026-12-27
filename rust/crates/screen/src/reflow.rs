//! Resize with reflow: soft-wrapped rows are joined into logical lines and
//! rewrapped at the new width (wide clusters that do not fit wrap early, as
//! when printing). The cursor keeps its place in its line; a cursor right
//! after a line that now ends exactly at the margin is left in the
//! pending-wrap state on that line's last row. Empty lines below both the
//! content and the cursor are dropped. The screen then shows the last rows
//! (the cursor's row at most at the top), the rest is scrollback.

use crate::{Cell, Row, Screen};
use alloc::vec::Vec;

impl Screen {
    pub(crate) fn rewrap(&mut self, cols: usize, rows: usize) {
        let cursor_abs = self.cursor_abs_row();
        let mut all = core::mem::take(&mut self.scrollback);
        all.append(&mut self.grid);

        // Logical lines, and the cursor as (line, cell offset).
        let mut lines: Vec<Vec<Cell>> = Vec::new();
        let mut line: Vec<Cell> = Vec::new();
        let mut cursor = (0, 0);
        let mut open = false;
        for (i, mut r) in all.into_iter().enumerate() {
            if i == cursor_abs {
                cursor = (
                    lines.len(),
                    line.len() + self.cur.col + usize::from(self.cur.pending),
                );
            }
            let keep = r.content_len();
            r.cells.truncate(keep);
            line.append(&mut r.cells);
            open = r.wrapped;
            if !r.wrapped {
                lines.push(core::mem::take(&mut line));
            }
        }
        if open {
            lines.push(line);
        }
        let keep = lines
            .iter()
            .rposition(|l| !l.is_empty())
            .map_or(0, |i| i + 1)
            .max(cursor.0 + 1);
        lines.truncate(keep);
        while lines.len() < keep {
            lines.push(Vec::new());
        }

        // Rewrap.
        let mut out: Vec<Row> = Vec::new();
        let (mut crow, mut cursor_col, mut cpending) = (0, 0, false);
        for (li, cells) in lines.into_iter().enumerate() {
            let (target, mut found) = if li == cursor.0 {
                (cursor.1, false)
            } else {
                (usize::MAX, true)
            };
            let len = cells.len();
            let mut row = Row::blank(cols);
            let mut col = 0;
            let mut idx = 0;
            let mut it = cells.into_iter();
            while let Some(head) = it.next() {
                let w0 = head.width().max(1);
                // Skip the continuation cells; the head carries the cluster.
                for _ in 1..w0 {
                    it.next();
                }
                let w = w0.min(cols);
                if col > 0 && col + w > cols {
                    row.wrapped = true;
                    out.push(core::mem::replace(&mut row, Row::blank(cols)));
                    col = 0;
                }
                if !found && target < idx + w0 {
                    (crow, cursor_col, cpending, found) = (out.len(), col, false, true);
                }
                let mut head = head;
                head.set_width(w as u8);
                let style = head.style();
                row.cells[col] = head;
                for c in &mut row.cells[col + 1..col + w] {
                    *c = Cell::continuation(style);
                }
                col += w;
                idx += w0;
            }
            if !found {
                // At or past the end of the line.
                let extra = target - len;
                if extra == 0 && col >= cols {
                    (crow, cursor_col, cpending) = (out.len(), cols - 1, self.modes.autowrap);
                } else {
                    (crow, cursor_col, cpending) = (out.len(), (col + extra).min(cols - 1), false);
                }
            }
            out.push(row);
        }

        let top = out.len().saturating_sub(rows).min(crow);
        let mut grid = out.split_off(top);
        grid.truncate(rows);
        while grid.len() < rows {
            grid.push(Row::blank(cols));
        }
        self.scrollback = out;
        self.grid = grid;
        self.cols = cols;
        self.rows = rows;
        self.cur.row = crow - top;
        self.cur.col = cursor_col;
        self.cur.pending = cpending;
    }
}
