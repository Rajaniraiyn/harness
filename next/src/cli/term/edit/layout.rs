//! Soft-wrap layout: the prompt, the draft and the placeholder placed into a [`Frame`],
//! and the cursor *stops*: every place the cursor can show.
//!
//! The layout is the single truth for what is drawn and where the cursor goes, so motion
//! by display row (Up, Down, Home, End) runs on the very stops the frame is built from.
//!
//! Rules (the terminal's own, kept so what the editor shows is what a terminal does):
//! - a cell that does not fit the rest of the row moves to the next row, leaving a gap (wide
//!   characters wrap early; a tab's spaces wrap one by one);
//! - writing exactly `cols` cells leaves a terminal's cursor *pending* on the last column, and
//!   a following line break moves on from there: before a hard break the stop of a full row is
//!   `(row, cols)` and no row is added; at the end of the draft there is no next row to wrap
//!   into, so the stop shows at the start of a row of its own;
//! - a line after a hard break starts under a same-width gutter of dots; wrapped rows start
//!   at column 0.

use std::ops::Range;

use super::buffer::{Buffer, Unit};
use super::{Frame, Style, graphemes, width};

/// A place the cursor can show: a byte offset of the draft and where it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stop {
    pub(super) at: usize,
    pub(super) row: usize,
    pub(super) col: usize,
}

/// What is drawn for one grapheme: its cells as `(text, display columns)`. Tabs are four
/// spaces and other control characters `?`, so pasted text cannot emit terminal escapes.
pub(super) fn cells(g: &str) -> impl Iterator<Item = (&str, usize)> {
    let (cell, n) = match g.chars().next() {
        Some('\t') => ((" ", 1), 4),
        Some(c) if c.is_control() => (("?", 1), 1),
        _ => ((g, width(g)), 1),
    };
    std::iter::repeat_n(cell, n)
}

struct Lay<'a> {
    frame: &'a mut Frame,
    cols: usize,
    col: usize,
    stops: Vec<Stop>,
    /// The selected byte range: the units starting in it are drawn `Style::SELECTION`.
    selected: Range<usize>,
}

impl Lay<'_> {
    fn row(&self) -> usize {
        self.frame.rows().len() - 1
    }

    /// Starts the next row because the line does not fit this one.
    fn wrap(&mut self) {
        self.frame.row_mut().set_soft_wrapped();
        self.newline();
    }

    /// Starts the next row because the draft has a line break.
    fn newline(&mut self) {
        self.frame.push_row();
        self.col = 0;
    }

    /// Wraps when `w` columns do not fit the rest of the row.
    fn fit(&mut self, w: usize) {
        if self.col + w > self.cols {
            self.wrap();
        }
    }

    fn put(&mut self, text: &str, w: usize, style: Style) {
        let w = w.min(self.cols);
        self.fit(w);
        self.frame.row_mut().push(text, style);
        self.col += w;
    }

    fn put_all(&mut self, text: &str, style: Style) {
        for (cell, w) in graphemes(text).flat_map(cells) {
            self.put(cell, w, style);
        }
    }

    /// Records a stop here, first wrapping off a full row (the end of the draft).
    fn here(&mut self, at: usize) {
        if self.col >= self.cols {
            self.wrap();
        }
        self.pend(at);
    }

    /// Records a stop here, where a terminal's cursor would be: on a full row, pending past
    /// its last cell.
    fn pend(&mut self, at: usize) {
        let stop = Stop {
            at,
            row: self.row(),
            col: self.col,
        };
        self.stops.push(stop);
    }

    /// Draws a unit's cells in `style`; its stop is where the first of them lands.
    fn unit<'a>(&mut self, at: usize, cells: impl Iterator<Item = (&'a str, usize)>, style: Style) {
        let style = if self.selected.contains(&at) {
            Style::SELECTION
        } else {
            style
        };
        let mut cells = cells.peekable();
        match cells.peek().map(|&(_, w)| w.min(self.cols)) {
            Some(w @ 1..) => {
                self.fit(w);
                self.pend(at);
            }
            _ => self.here(at),
        }
        for (cell, w) in cells {
            self.put(cell, w, style);
        }
    }

    /// The gutter of a line after a hard break: dots as wide as the prompt.
    fn gutter(&mut self, prompt: &str) {
        for g in graphemes(prompt) {
            let fill = if g.chars().all(char::is_whitespace) {
                " "
            } else {
                "."
            };
            for (_, w) in cells(g) {
                for _ in 0..w {
                    self.put(fill, 1, Style::DIM);
                }
            }
        }
    }
}

/// Lays `prompt`, the draft and, while it is empty, `placeholder` out at `cols` columns.
///
/// `frame` is cleared first; the cursor is left for the caller to place from the stops. The
/// buffer's selection is drawn `Style::SELECTION`.
pub(super) fn layout(
    buf: &Buffer,
    prompt: &str,
    placeholder: &str,
    cols: usize,
    frame: &mut Frame,
) -> Vec<Stop> {
    frame.clear();
    frame.push_row();
    let mut lay = Lay {
        frame,
        cols: cols.max(1),
        col: 0,
        stops: Vec::new(),
        selected: buf.selection().unwrap_or_default(),
    };
    lay.put_all(prompt, Style::PROMPT);
    if buf.is_empty() {
        lay.here(0);
        lay.put_all(placeholder, Style::PLACEHOLDER);
        return lay.stops;
    }
    for (at, unit) in buf.units() {
        match unit {
            Unit::Text(g) => lay.unit(at, cells(g), Style::TEXT),
            Unit::Atom(atom) => lay.unit(
                at,
                graphemes(&atom.attachment.display).flat_map(cells),
                Style::ATOM,
            ),
            Unit::Newline => {
                lay.pend(at);
                lay.newline();
                lay.gutter(prompt);
            }
        }
    }
    lay.here(buf.text().len());
    lay.stops
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lay(text: &str, prompt: &str, cols: usize) -> (Vec<String>, Vec<(usize, usize, usize)>) {
        let mut frame = Frame::default();
        let stops = layout(&Buffer::from_text(text), prompt, "", cols, &mut frame);
        let rows = frame
            .rows()
            .map(|r| {
                let t: String = r.runs().map(|(t, _)| t).collect();
                if r.soft_wrapped() { format!("{t}~") } else { t }
            })
            .collect();
        (rows, stops.iter().map(|s| (s.at, s.row, s.col)).collect())
    }

    #[test]
    fn cells_are_safe_to_print() {
        let all: Vec<_> = cells("\t").collect();
        assert_eq!(all, [(" ", 1); 4]);
        assert_eq!(cells("\u{1b}").collect::<Vec<_>>(), [("?", 1)]);
        assert_eq!(cells("你").collect::<Vec<_>>(), [("你", 2)]);
    }

    #[test]
    fn stops_follow_the_cells() {
        let (rows, stops) = lay("abc", "> ", 10);
        assert_eq!(rows, ["> abc"]);
        assert_eq!(stops, [(0, 0, 2), (1, 0, 3), (2, 0, 4), (3, 0, 5)]);
    }

    #[test]
    fn a_full_row_wraps_the_end_stop_onto_a_row_of_its_own() {
        let (rows, stops) = lay("abcdefgh", "> ", 10);
        assert_eq!(rows, ["> abcdefgh~", ""]);
        assert_eq!(stops.last(), Some(&(8, 1, 0)));
        // The stop after the last full cell is the row's end, shown on the next row.
        let (rows, stops) = lay("abcdefghi", "> ", 10);
        assert_eq!(rows, ["> abcdefgh~", "i"]);
        assert_eq!(stops[8], (8, 1, 0));
    }

    #[test]
    fn wide_chars_wrap_early_and_the_stop_before_one_shows_on_the_next_row() {
        let (rows, stops) = lay("ab你c", "> ", 5);
        assert_eq!(rows, ["> ab~", "你c"]);
        assert_eq!(
            stops,
            [(0, 0, 2), (1, 0, 3), (2, 1, 0), (5, 1, 2), (6, 1, 3)]
        );
    }

    #[test]
    fn hard_breaks_start_under_a_gutter_and_soft_rows_at_column_zero() {
        let (rows, stops) = lay("ab\ncd", "> ", 10);
        assert_eq!(rows, ["> ab", ". cd"]);
        assert_eq!(
            stops,
            [
                (0, 0, 2),
                (1, 0, 3),
                (2, 0, 4),
                (3, 1, 2),
                (4, 1, 3),
                (5, 1, 4)
            ]
        );
        let (rows, _) = lay("你", "你 ", 10);
        assert_eq!(rows, ["你 你"]);
        let (rows, _) = lay("a\nb", "你 ", 10);
        assert_eq!(rows, ["你 a", ".. b"]);
    }

    #[test]
    fn tabs_and_controls_are_drawn_safely() {
        let (rows, _) = lay("a\tb\u{1b}[2J", "", 80);
        assert_eq!(rows, ["a    b?[2J"]);
        let (rows, _) = lay("\tx", "", 3);
        assert_eq!(rows, ["   ~", " x"], "a tab wraps space by space");
    }

    #[test]
    fn a_full_row_before_a_hard_break_adds_no_row() {
        let (rows, stops) = lay("abcd\ne", "", 4);
        assert_eq!(rows, ["abcd", "e"]);
        assert_eq!(
            stops,
            [
                (0, 0, 0),
                (1, 0, 1),
                (2, 0, 2),
                (3, 0, 3),
                (4, 0, 4),
                (5, 1, 0),
                (6, 1, 1)
            ],
            "the stop before the break is pending after the last cell"
        );
        let (rows, stops) = lay("abcd\ne", "> ", 6);
        assert_eq!(rows, ["> abcd", ". e"]);
        assert_eq!(stops[4], (4, 0, 6));
        assert_eq!(stops[5], (5, 1, 2), "under its gutter");
        let (rows, stops) = lay("abcd\n", "", 4);
        assert_eq!(rows, ["abcd", ""]);
        assert_eq!(stops.last(), Some(&(5, 1, 0)));
        let (rows, stops) = lay("abcdefgh\nij", "", 4);
        assert_eq!(rows, ["abcd~", "efgh", "ij"]);
        assert_eq!(stops[8], (8, 1, 4));
    }

    #[test]
    fn a_soft_wrap_has_one_stop_at_the_next_row_start() {
        let (rows, stops) = lay("abcde", "", 4);
        assert_eq!(rows, ["abcd~", "e"]);
        assert_eq!(stops[3], (3, 0, 3));
        assert_eq!(stops[4], (4, 1, 0));
    }

    #[test]
    fn the_selected_span_is_styled_and_the_rest_is_not() {
        let mut buf = Buffer::from_text("abcd");
        buf.set_cursor(1);
        buf.select_from(3);
        let mut frame = Frame::default();
        layout(&buf, "> ", "", 10, &mut frame);
        let runs: Vec<_> = frame
            .rows()
            .flat_map(|r| r.runs().collect::<Vec<_>>())
            .collect();
        assert_eq!(
            runs,
            [
                ("> ", Style::PROMPT),
                ("a", Style::TEXT),
                ("bc", Style::SELECTION),
                ("d", Style::TEXT)
            ]
        );
    }

    #[test]
    fn cells_wider_than_the_row_are_clamped() {
        let (rows, stops) = lay("你a", "", 1);
        assert_eq!(rows, ["你~", "a~", ""]);
        assert_eq!(stops.len(), 3);
    }
}
