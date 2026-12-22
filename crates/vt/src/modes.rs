//! What we ask the terminal for on entering raw mode, what undoes it, and
//! the queries whose replies the [`Decoder`](crate::Decoder) reports as
//! [`Report`](crate::Report)s.
//!
//! The restore strings are safe to write more than once and from a signal
//! handler or panic hook (static bytes, no allocation).

/// Which terminal input protocol the OS layer drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Style {
    /// A Unix tty (also a Windows console reached over SSH/ConPTY as bytes).
    Unix,
    /// A Windows console with `ENABLE_VIRTUAL_TERMINAL_INPUT`.
    WindowsVt,
}

/// Unix: bracketed paste, kitty keyboard "disambiguate" (pushed on the
/// terminal's flag stack), focus reporting.
pub const UNIX_ENABLE: &[u8] = b"\x1b[?2004h\x1b[>1u\x1b[?1004h";
/// Unix: undo [`UNIX_ENABLE`] (pop the kitty flags), end any synchronized
/// update, show the cursor.
pub const UNIX_RESTORE: &[u8] = b"\x1b[?1004l\x1b[<u\x1b[?2004l\x1b[?2026l\x1b[?25h";
/// Windows VT input: win32-input-mode, bracketed paste, kitty
/// "disambiguate", xterm modifyOtherKeys 2.
pub const WINDOWS_VT_ENABLE: &[u8] = b"\x1b[?9001h\x1b[?2004h\x1b[>1u\x1b[>4;2m";
/// Windows VT input: undo [`WINDOWS_VT_ENABLE`], end any synchronized
/// update, show the cursor.
pub const WINDOWS_VT_RESTORE: &[u8] =
    b"\x1b[?9001l\x1b[?2004l\x1b[<u\x1b[>4;0m\x1b[?2026l\x1b[?25h";

/// Kitty keyboard flags query `CSI ? u` (reply: [`Report::KittyFlags`](crate::Report::KittyFlags)).
pub const QUERY_KITTY_FLAGS: &[u8] = b"\x1b[?u";
/// Primary device attributes `CSI c` (reply: [`Report::Attributes`](crate::Report::Attributes)).
/// Every terminal answers it, so it also marks the end of earlier replies.
pub const QUERY_DA1: &[u8] = b"\x1b[c";
/// Cursor position `CSI 6 n` (reply: [`Report::CursorPosition`](crate::Report::CursorPosition)).
pub const QUERY_CURSOR: &[u8] = b"\x1b[6n";
/// Windows VT input probe: is win32-input-mode (9001) on? Then DA1, so a
/// console that ignores the mode query still answers something.
pub const PROBE_WIN32_INPUT: &[u8] = b"\x1b[?9001$p\x1b[c";
/// The win32-input-mode private mode number.
pub const WIN32_INPUT_MODE: u32 = 9001;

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

/// Append DECRQM `CSI ? mode $ p` (reply: [`Report::Mode`](crate::Report::Mode)).
pub fn query_mode(mode: u32, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?");
    push_decimal(mode, out);
    out.extend_from_slice(b"$p");
}

fn push_decimal(mut n: u32, out: &mut Vec<u8>) {
    let mut digits = [0u8; 10];
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[i..]);
}

#[cfg(test)]
mod tests {
    use super::{Style, enable, query_mode, restore};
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
    fn mode_query_and_its_reply() {
        let mut out = Vec::new();
        query_mode(9001, &mut out);
        query_mode(0, &mut out);
        assert_eq!(out, b"\x1b[?9001$p\x1b[?0$p");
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
