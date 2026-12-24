//! How things look: the terminal's own colours, few signs, one voice.
//!
//! A colour only ever repeats what a sign or a word says already. Without
//! colours Markdown stays as it was written, as its marks are all there is
//! then to tell.

use md::Tone;
use paint::{Color, Style};

pub(crate) const PLAIN: Style = Style::PLAIN;
pub(crate) const BOLD: Style = PLAIN.bold();
pub(crate) const DIM: Style = PLAIN.dim();
pub(crate) const BAD: Style = PLAIN.fg(Color::Ansi(1));
pub(crate) const GOOD: Style = PLAIN.fg(Color::Ansi(2));
pub(crate) const WARN: Style = PLAIN.fg(Color::Ansi(3));
pub(crate) const ACCENT: Style = PLAIN.fg(Color::Ansi(6));

/// What stands in front of a line, each two columns.
#[derive(Debug)]
pub(crate) struct Signs {
    /// What the user says.
    pub(crate) prompt: &'static str,
    /// It is under way,
    pub(crate) runs: &'static str,
    /// went well,
    pub(crate) done: &'static str,
    /// or did not.
    pub(crate) failed: &'static str,
}

const SIGNS: Signs = Signs {
    prompt: "\u{203a} ",
    runs: "\u{25cf} ",
    done: "\u{2713} ",
    failed: "\u{2717} ",
};

/// In the font of the Linux console.
const CONSOLE: Signs = Signs {
    prompt: "> ",
    runs: "* ",
    done: "\u{221a} ",
    failed: "x ",
};

/// What the terminal can show.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Look {
    pub(crate) signs: &'static Signs,
    pub(crate) color: bool,
}

impl Look {
    pub(crate) fn new(term: Option<&str>, color: bool) -> Self {
        let signs = if term == Some("linux") {
            &CONSOLE
        } else {
            &SIGNS
        };
        Self { signs, color }
    }
}

/// `look`, over text that is in `base`.
pub(crate) fn style(look: md::Look, base: Style) -> Style {
    let mut style = match look.tone {
        Tone::Plain => base,
        Tone::Quiet => DIM,
        Tone::Code | Tone::Number => ACCENT,
        Tone::Link => base.underline(),
        Tone::String | Tone::Added => GOOD,
        Tone::Removed => BAD,
    };
    style.bold |= look.strong;
    style.italic |= look.emph;
    style
}
