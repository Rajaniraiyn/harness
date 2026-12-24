//! Styled text: what every part of the screen but the input is made of.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{Color, uni};

/// Rendition of a piece of a [`Line`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[expect(clippy::struct_excessive_bools, reason = "independent attributes")]
pub struct Style {
    /// Foreground (`None`: terminal default).
    pub fg: Option<Color>,
    /// Bold.
    pub bold: bool,
    /// Dim.
    pub dim: bool,
    /// Italic.
    pub italic: bool,
    /// Underlined.
    pub underline: bool,
}

impl Style {
    /// No attributes.
    pub const PLAIN: Self = Self {
        fg: None,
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

    /// Underlined.
    #[must_use]
    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }
}

/// One line of styled text (sanitized when painted; a `\n` shows as `?`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Line {
    text: String,
    /// Where each run of one style ends, and the style. None is empty.
    runs: Vec<(usize, Style)>,
}

impl Line {
    /// A line of one style.
    pub fn new(text: &str, style: Style) -> Self {
        Self::default().with(text, style)
    }

    /// With this behind it.
    #[must_use]
    pub fn with(mut self, text: &str, style: Style) -> Self {
        self.push(text, style);
        self
    }

    /// Append `text`.
    pub fn push(&mut self, text: &str, style: Style) {
        self.text.push_str(text);
        self.close(style);
    }

    /// Append `text` as it may be written to a terminal.
    pub(crate) fn push_visible(&mut self, text: &str, style: Style) {
        uni::visible(text, &mut self.text);
        self.close(style);
    }

    /// What was appended is in `style`.
    fn close(&mut self, style: Style) {
        let end = self.text.len();
        match self.runs.last_mut() {
            Some((at, last)) if *last == style || *at == end => *at = end,
            _ if end == 0 => {}
            _ => self.runs.push((end, style)),
        }
    }

    /// Nothing again.
    pub fn clear(&mut self) {
        self.text.clear();
        self.runs.clear();
    }

    /// The text alone.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The runs of one style, from byte `from` on.
    pub(crate) fn runs(&self, from: usize) -> impl Iterator<Item = (&str, Style)> {
        let mut at = from;
        self.runs.iter().filter_map(move |&(end, style)| {
            let text = self.text.get(at..end).filter(|t| !t.is_empty())?;
            at = end;
            Some((text, style))
        })
    }

    /// What is behind `was`, if this only continues it.
    pub(crate) fn since(&self, was: &Self) -> Option<usize> {
        let Some((&(end, style), before)) = was.runs.split_last() else {
            return Some(0);
        };
        let same = self.runs.get(before.len());
        let goes_on = same.is_some_and(|&(e, s)| e >= end && s == style)
            && self.runs.starts_with(before)
            && self.text.starts_with(&*was.text);
        goes_on.then_some(end)
    }

    /// Give back what a flood took, but for `room`.
    pub(crate) fn shrink_to(&mut self, room: usize) {
        self.text.shrink_to(room);
        self.runs.shrink_to(room / size_of::<(usize, Style)>());
    }
}
