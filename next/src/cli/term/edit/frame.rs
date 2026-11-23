//! The editor's output as data: rows of styled runs plus a cursor.

use super::Style;

/// One display row: text split into styled runs.
///
/// All text lives in one `String`; runs are `(end offset, style)` boundaries into it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    text: String,
    ends: Vec<(usize, Style)>,
    soft_wrapped: bool,
}

impl Row {
    /// Iterates the row's `(text, style)` runs in order; adjacent runs differ in style.
    pub(crate) fn runs(&self) -> impl Iterator<Item = (&str, Style)> {
        let mut start = 0;
        self.ends.iter().map(move |&(end, style)| {
            let run = &self.text[start..end];
            start = end;
            (run, style)
        })
    }

    /// Whether this row ends because the line wrapped, not because the draft has a newline.
    #[must_use]
    pub(crate) fn soft_wrapped(&self) -> bool {
        self.soft_wrapped
    }

    /// Appends `text`, merging into the last run when the style matches.
    pub(crate) fn push(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        self.text.push_str(text);
        match self.ends.last_mut() {
            Some((end, last)) if *last == style => *end = self.text.len(),
            _ => self.ends.push((self.text.len(), style)),
        }
    }

    pub(crate) fn set_soft_wrapped(&mut self) {
        self.soft_wrapped = true;
    }
}

/// What a GUI or `tty::Term` renders: rows and the cursor.
///
/// The leading rows are the draft (the prompt and the input); any rows after
/// [`draft_rows`](Frame::draft_rows) are the menu below it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Frame {
    rows: Vec<Row>,
    cursor: (usize, u16),
    /// Rows that are the draft, once [`end_draft`](Frame::end_draft) marked its end.
    draft: Option<usize>,
}

impl Frame {
    /// Iterates the rows, top to bottom.
    pub(crate) fn rows(&self) -> impl ExactSizeIterator<Item = &Row> {
        self.rows.iter()
    }

    /// The cursor as `(row, column)`, zero-based, in display columns. The row is a `usize`: a
    /// draft may have more rows than a `u16` holds.
    ///
    /// A column equal to the row's width (`cols`) means *pending*: the cursor sits after the
    /// row's last cell, as a terminal leaves it once it wrote exactly `cols` cells. That is
    /// the caret before a hard line break on a full row.
    #[must_use]
    pub(crate) fn cursor(&self) -> (usize, u16) {
        self.cursor
    }

    /// How many leading rows are the draft; the rest are the menu. Every row is the draft
    /// until [`end_draft`](Frame::end_draft) is called.
    #[must_use]
    pub(crate) fn draft_rows(&self) -> usize {
        self.draft.unwrap_or(self.rows.len()).min(self.rows.len())
    }

    /// Ends the draft: the rows pushed from now on are the menu.
    pub(crate) fn end_draft(&mut self) {
        self.draft = Some(self.rows.len());
    }

    /// Empties the frame, keeping its allocations for the next render.
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.cursor = (0, 0);
        self.draft = None;
    }

    /// Starts a new, empty row and returns it.
    pub(crate) fn push_row(&mut self) -> &mut Row {
        self.rows.push(Row::default());
        let last = self.rows.len() - 1;
        &mut self.rows[last]
    }

    /// The row being built, starting the first one if there is none.
    pub(crate) fn row_mut(&mut self) -> &mut Row {
        if self.rows.is_empty() {
            self.push_row()
        } else {
            let last = self.rows.len() - 1;
            &mut self.rows[last]
        }
    }

    pub(crate) fn set_cursor(&mut self, row: usize, col: u16) {
        self.cursor = (row, col);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_merge_and_split_by_style() {
        let mut row = Row::default();
        row.push("a", Style::TEXT);
        row.push("b", Style::TEXT);
        row.push("", Style::DIM);
        row.push("c", Style::DIM);
        let runs: Vec<_> = row.runs().collect();
        assert_eq!(runs, [("ab", Style::TEXT), ("c", Style::DIM)]);
    }

    #[test]
    fn clear_resets() {
        let mut f = Frame::default();
        f.push_row().push("x", Style::TEXT);
        f.set_cursor(1, 2);
        f.clear();
        assert_eq!(f.rows().len(), 0);
        assert_eq!(f.cursor(), (0, 0));
    }
}
