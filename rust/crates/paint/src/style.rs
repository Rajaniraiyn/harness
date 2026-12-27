//! How text looks.

use alloc::vec::Vec;

use ansi::{Seq, Sgr};

use crate::Color;

/// Rendition of a [`Span`].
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
    /// Foreground and background swapped.
    pub reverse: bool,
}

impl Style {
    /// No attributes.
    pub const PLAIN: Self = Self {
        fg: None,
        bold: false,
        dim: false,
        italic: false,
        underline: false,
        reverse: false,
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

    /// Foreground and background swapped.
    #[must_use]
    pub const fn reverse(mut self) -> Self {
        self.reverse = true;
        self
    }

    /// Turn it on.
    pub(crate) fn write(self, f: &mut Vec<u8>) {
        let attributes = [
            self.bold.then_some(Sgr::Bold),
            self.dim.then_some(Sgr::Dim),
            self.italic.then_some(Sgr::Italic),
            self.underline.then_some(Sgr::Underline),
            self.reverse.then_some(Sgr::Reverse),
            self.fg.map(Sgr::Fg),
        ];
        let mut on = [Sgr::Reset; 6];
        let mut n = 0;
        for attribute in attributes.into_iter().flatten() {
            on[n] = attribute;
            n += 1;
        }
        Seq::Style(&on[..n]).write(f);
    }
}

/// Styled text (sanitized when painted; a `\n` shows as `?`).
pub type Span<'a> = (&'a str, Style);
