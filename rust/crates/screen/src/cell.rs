//! Cells, rows and the graphic rendition tracked per cell.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// A color as the terminal was asked to show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Color {
    /// One of the 16 palette colors (`0..=7` from SGR 30–37/40–47, `8..=15`
    /// from 90–97/100–107).
    Ansi(u8),
    /// 256-color palette index (SGR `38;5;n` / `48;5;n`).
    Indexed(u8),
    /// Truecolor (SGR `38;2;r;g;b` / `48;2;r;g;b`).
    Rgb(u8, u8, u8),
}

/// Graphic rendition of a cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[expect(clippy::struct_excessive_bools, reason = "one flag per SGR attribute")]
pub struct Style {
    /// Foreground; `None` is the terminal default.
    pub fg: Option<Color>,
    /// Background; `None` is the terminal default.
    pub bg: Option<Color>,
    /// SGR 1.
    pub bold: bool,
    /// SGR 2.
    pub dim: bool,
    /// SGR 3.
    pub italic: bool,
    /// SGR 4.
    pub underline: bool,
    /// SGR 7.
    pub inverse: bool,
}

/// One cell of the grid.
///
/// A wide cluster occupies a head cell (its `width`) followed by
/// continuation cells of width 0. A blank cell (never printed, or erased)
/// has no text and width 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    /// First char of the cluster; `'\0'` when blank or a continuation.
    ch: char,
    /// The rest of a multi-char cluster (combining marks, ZWJ sequences).
    rest: Option<Box<str>>,
    width: u8,
    style: Style,
}

impl Cell {
    /// A never-printed cell.
    pub(crate) const BLANK: Self = Self {
        ch: '\0',
        rest: None,
        width: 1,
        style: STYLE_NONE,
    };

    pub(crate) fn printed(ch: char, width: u8, style: Style) -> Self {
        Self {
            ch,
            rest: None,
            width,
            style,
        }
    }

    pub(crate) fn continuation(style: Style) -> Self {
        Self {
            ch: '\0',
            rest: None,
            width: 0,
            style,
        }
    }

    /// Never printed (or erased since).
    pub fn is_blank(&self) -> bool {
        self.ch == '\0' && self.width == 1
    }

    /// The right part of a wide cluster (its text is on the head cell).
    pub fn is_continuation(&self) -> bool {
        self.width == 0
    }

    /// Columns this cell's cluster occupies (0 for a continuation cell).
    pub fn width(&self) -> usize {
        usize::from(self.width)
    }

    /// The rendition the cell was printed (or erased) with.
    pub fn style(&self) -> Style {
        self.style
    }

    /// The cluster shown here (empty for blank and continuation cells).
    pub fn text(&self) -> String {
        let mut s = String::new();
        self.push_text(&mut s);
        s
    }

    /// Append the cluster shown here to `out`.
    pub fn push_text(&self, out: &mut String) {
        if self.ch != '\0' {
            out.push(self.ch);
        }
        if let Some(rest) = &self.rest {
            out.push_str(rest);
        }
    }

    /// Append a char to the cluster (it joined the previous grapheme).
    pub(crate) fn join(&mut self, c: char) {
        let mut s = self.rest.take().map_or_default(String::from);
        s.push(c);
        self.rest = Some(s.into_boxed_str());
    }

    pub(crate) fn set_width(&mut self, w: u8) {
        self.width = w;
    }
}

const STYLE_NONE: Style = Style {
    fg: None,
    bg: None,
    bold: false,
    dim: false,
    italic: false,
    underline: false,
    inverse: false,
};

/// A screen or scrollback row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub(crate) cells: Vec<Cell>,
    /// Soft wrap: the text continues on the next row (autowrap happened here).
    pub(crate) wrapped: bool,
}

impl Row {
    pub(crate) fn blank(width: usize) -> Self {
        Self {
            cells: vec![Cell::BLANK; width],
            wrapped: false,
        }
    }

    /// The cells (as many as the screen was wide when the row was last laid out).
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    /// Whether autowrap continued this row onto the next one (soft wrap) rather
    /// than the row ending with a line feed or cursor motion (hard end).
    pub fn wrapped(&self) -> bool {
        self.wrapped
    }

    /// Text with trailing blanks and spaces removed.
    pub fn text(&self) -> String {
        let mut s = self.raw_text();
        s.truncate(s.trim_end_matches(' ').len());
        s
    }

    /// Text padded to the row width: blank cells are spaces, continuation
    /// cells add nothing (their head already holds the cluster).
    pub fn raw_text(&self) -> String {
        let mut s = String::new();
        for c in &self.cells {
            if c.is_blank() {
                s.push(' ');
            } else {
                c.push_text(&mut s);
            }
        }
        s
    }

    /// Cells up to the last non-blank one.
    pub(crate) fn content_len(&self) -> usize {
        self.cells
            .iter()
            .rposition(|c| !c.is_blank())
            .map_or(0, |i| i + 1)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.content_len() == 0
    }
}
