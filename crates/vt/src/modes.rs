//! What we ask the terminal for on entering raw mode, and what undoes it.
//!
//! The restore strings are safe to write more than once and from a signal
//! handler or panic hook (static bytes, no allocation).

use ansi::{Mode, Seq, seq};

/// The kitty keyboard flag that tells `Esc` from the start of a sequence.
const DISAMBIGUATE: u8 = 1;

/// Which terminal input protocol the OS layer drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Style {
    /// A Unix tty (also a Windows console reached over SSH/ConPTY as bytes).
    Unix,
    /// A Windows console with `ENABLE_VIRTUAL_TERMINAL_INPUT`.
    WindowsVt,
}

/// Bracketed paste, kitty keyboard "disambiguate" (pushed on the terminal's
/// flag stack), focus reporting.
const UNIX_ENABLE: &[u8] = seq![
    Seq::Set(Mode::Paste),
    Seq::PushKeys(DISAMBIGUATE),
    Seq::Set(Mode::Focus),
];
/// Undo [`UNIX_ENABLE`], end any synchronized update, show the cursor.
const UNIX_RESTORE: &[u8] = seq![
    Seq::Reset(Mode::Focus),
    Seq::PopKeys,
    Seq::Reset(Mode::Paste),
    Seq::Reset(Mode::Sync),
    Seq::Show,
];
/// win32-input-mode, bracketed paste, kitty "disambiguate", xterm
/// modifyOtherKeys 2.
const WINDOWS_VT_ENABLE: &[u8] = seq![
    Seq::Set(Mode::Win32Input),
    Seq::Set(Mode::Paste),
    Seq::PushKeys(DISAMBIGUATE),
    Seq::OtherKeys(2),
];
/// Undo [`WINDOWS_VT_ENABLE`], end any synchronized update, show the cursor.
const WINDOWS_VT_RESTORE: &[u8] = seq![
    Seq::Reset(Mode::Win32Input),
    Seq::Reset(Mode::Paste),
    Seq::PopKeys,
    Seq::OtherKeys(0),
    Seq::Reset(Mode::Sync),
    Seq::Show,
];

/// Windows VT input probe: is win32-input-mode on? Then DA1, so a console
/// that ignores the mode query still answers something.
pub const PROBE_WIN32_INPUT: &[u8] = seq![Seq::AskMode(Mode::Win32Input), Seq::AskDevice];

impl Style {
    /// This OS's.
    pub const NATIVE: Self = if cfg!(windows) {
        Self::WindowsVt
    } else {
        Self::Unix
    };
}

/// Bytes to write after entering raw mode.
pub const fn enable(style: Style) -> &'static [u8] {
    match style {
        Style::Unix => UNIX_ENABLE,
        Style::WindowsVt => WINDOWS_VT_ENABLE,
    }
}

/// Bytes to write before leaving raw mode and on every abnormal exit.
pub const fn restore(style: Style) -> &'static [u8] {
    match style {
        Style::Unix => UNIX_RESTORE,
        Style::WindowsVt => WINDOWS_VT_RESTORE,
    }
}

#[cfg(test)]
mod tests {
    use super::{Style, enable, restore};
    use crate::{Decoder, Input, Report, Step};
    use core::time::Duration;

    #[test]
    fn restore_undoes_every_enable() {
        // Each `h` set in enable is reset in restore; kitty push is popped.
        for style in [Style::Unix, Style::WindowsVt] {
            let (on, off) = (enable(style), restore(style));
            for seq in on.split(|&b| b == 0x1b).filter(|s| !s.is_empty()) {
                let undo: Vec<u8> = match seq {
                    [b'[', b'>', b'1', b'u'] => b"[<u".to_vec(),
                    [rest @ .., b'h'] => [rest, b"l"].concat(),
                    [b'[', b'>', b'4', b';', b'2', b'm'] => b"[>4;0m".to_vec(),
                    other => panic!("unexpected enable sequence {other:?}"),
                };
                assert!(
                    off.windows(undo.len()).any(|w| w == undo.as_slice()),
                    "{style:?}: {undo:?} missing"
                );
            }
            assert!(off.ends_with(b"\x1b[?2026l\x1b[?25h"));
        }
    }

    #[test]
    fn mode_reply() {
        let mut d = Decoder::new();
        d.extend(b"\x1b[?9001;1$y");
        assert_eq!(
            d.next(Duration::ZERO),
            Step::Input(Input::Report(Report::Mode {
                mode: 9001,
                value: 1
            }))
        );
    }
}
