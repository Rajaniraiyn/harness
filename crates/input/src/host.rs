//! Terminal-host integration: OSC 133 marks + bracketed paste + synced paint.

use std::io::{self, Write};

use anstyle::Style;

const BEL: char = '\u{0007}';
/// Placeholder / ghost-text chrome (dim + italic). Emitted via [`anstyle`].
const PLACEHOLDER: Style = Style::new().dimmed().italic();

pub(crate) struct HostFeatures {
    _paste: BracketedPaste,
}

impl HostFeatures {
    pub(crate) fn enter(out: &mut impl Write) -> io::Result<Self> {
        Ok(Self {
            _paste: BracketedPaste::enter(out)?,
        })
    }
}

struct BracketedPaste;

impl BracketedPaste {
    fn enter(out: &mut impl Write) -> io::Result<Self> {
        write!(out, "\x1b[?2004h")?;
        out.flush()?;
        Ok(Self)
    }
}

impl Drop for BracketedPaste {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = write!(out, "\x1b[?2004l");
        let _ = out.flush();
    }
}

/// Hide cursor + Kitty/Ghostty synchronized update; restore on drop.
pub(crate) struct PaintGuard<'a, W: Write> {
    out: &'a mut W,
}

impl<'a, W: Write> PaintGuard<'a, W> {
    pub(crate) fn enter(out: &'a mut W) -> io::Result<Self> {
        write!(out, "\x1b[?25l\x1b[?2026h")?;
        Ok(Self { out })
    }

    pub(crate) fn out(&mut self) -> &mut W {
        self.out
    }
}

impl<W: Write> Drop for PaintGuard<'_, W> {
    fn drop(&mut self) {
        let _ = write!(self.out, "\x1b[?2026l\x1b[?25h");
    }
}

pub(crate) struct PromptMarks;

impl PromptMarks {
    /// Primary prompt + start of input (`B`).
    ///
    /// `cl=line` — single-line click-to-move (left/right).  
    /// `cl=w` — multiline smart vertical click-to-move.
    ///
    /// Optional `hint` is painted **before** `B` so it is prompt chrome, not input
    /// (otherwise hosts count it as typed text and Alt/click breaks).
    pub(crate) fn begin(
        out: &mut impl Write,
        prompt: &str,
        multiline: bool,
        hint: Option<&str>,
    ) -> io::Result<()> {
        let cl = if multiline { "w" } else { "line" };
        write!(out, "\x1b]133;A;cl={cl}{BEL}{prompt}")?;
        if let Some(h) = hint.filter(|s| !s.is_empty()) {
            // `{style}…{style:#}` → open SGR + content + reset (zero alloc).
            write!(out, "{PLACEHOLDER}{h}{PLACEHOLDER:#}")?;
        }
        write!(out, "\x1b]133;B{BEL}")
    }

    /// Continuation row (`k=s`). Does not flush.
    pub(crate) fn begin_secondary(out: &mut impl Write, cont: &str) -> io::Result<()> {
        write!(out, "\x1b]133;A;k=s{BEL}{cont}\x1b]133;B{BEL}")
    }

    pub(crate) fn executed(out: &mut impl Write) -> io::Result<()> {
        write!(out, "\x1b]133;C{BEL}")?;
        out.flush()
    }

    pub(crate) fn finished(out: &mut impl Write, status: i32) -> io::Result<()> {
        write!(out, "\x1b]133;D;{status}{BEL}")?;
        out.flush()
    }
}
