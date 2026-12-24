//! Windows VT-input probe (pure, compiled everywhere so it is tested on
//! every host): after `CSI ? 9001 $ p CSI c` the console host answers
//! DECRPM `CSI ? 9001 ; v $ y` (if it knows the mode) and DA1 `CSI ? … c`
//! (always). `v` = 1 or 3 confirms win32-input-mode; any other value, or DA1
//! first, refuses it.

use std::time::Duration;

use ansi::Mode;
use vt::{Decoder, Input, Report, Step};

/// Whether win32-input-mode is on, by `bytes` (everything read since the
/// probe was written); `None` as long as there is no answer.
pub(crate) fn answer(bytes: &[u8]) -> Option<bool> {
    const ASKED: u32 = Mode::Win32Input as u32;
    let mut decoder = Decoder::new();
    decoder.extend(bytes);
    while let Step::Input(input) = decoder.next(Duration::ZERO) {
        match input {
            Input::Report(Report::Mode { mode: ASKED, value }) => {
                return Some(matches!(value, 1 | 3));
            }
            Input::Report(Report::Attributes(_)) => return Some(false),
            _ => {}
        }
    }
    None
}

/// How many of `wide`'s units one console write of at most `max` units
/// takes, never splitting a surrogate pair (`max` ≥ 2).
pub(crate) fn chunk_end(wide: &[u16], max: usize) -> usize {
    let n = wide.len().min(max);
    if n < wide.len() && n > 1 && (0xD800..0xDC00).contains(&wide[n - 1]) {
        n - 1
    } else {
        n
    }
}

#[cfg(test)]
mod tests {
    use super::{answer, chunk_end};

    #[test]
    fn chunks_keep_pairs() {
        let s: Vec<u16> = "a😀b😀".encode_utf16().collect();
        assert_eq!(chunk_end(&s, 2), 1, "high half stays with its low half");
        assert_eq!(chunk_end(&s, 3), 3);
        assert_eq!(chunk_end(&s, 100), s.len());
        // Chunking reassembles the same text for every chunk size.
        for max in 2..8 {
            let mut rest = &s[..];
            let mut out = String::new();
            while !rest.is_empty() {
                let n = chunk_end(rest, max);
                assert!(n > 0, "progress");
                out.push_str(&String::from_utf16(&rest[..n]).expect("no split pair"));
                rest = &rest[n..];
            }
            assert_eq!(out, "a😀b😀");
        }
    }

    #[test]
    fn replies() {
        assert_eq!(answer(b""), None);
        assert_eq!(answer(b"ab\x1b[?9001;1$y\x1b[?1;0c"), Some(true));
        assert_eq!(answer(b"\x1b[?9001;3$y"), Some(true));
        assert_eq!(answer(b"\x1b[?9001;2$y"), Some(false));
        assert_eq!(answer(b"\x1b[?9001;0$y"), Some(false));
        assert_eq!(answer(b"\x1b[?61;4c"), Some(false));
        // Another mode's report is skipped.
        assert_eq!(answer(b"\x1b[?2004;1$y"), None);
        assert_eq!(answer(b"\x1b[?2004;1$y\x1b[?9001;1$y"), Some(true));
        // Keys typed before the reply don't matter: records, or an Esc.
        assert_eq!(answer(b"\x1b[65;30;97;1;0;1_\x1b[?9001;1$y"), Some(true));
        assert_eq!(answer(b"\x1b\x1b[?9001;1$y"), Some(true));
        let reply = b"\x1b[?9001;1$y";
        for cut in 0..reply.len() {
            assert_eq!(answer(&reply[..cut]), None, "prefix {cut}");
        }
    }
}
