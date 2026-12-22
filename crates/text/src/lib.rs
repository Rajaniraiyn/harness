//! Grapheme segmentation and terminal display width (pure).
//!
//! Offsets are byte offsets into `&str`. Every function is total: offsets past
//! the end clamp to `s.len()`, offsets inside a code point round to the
//! enclosing boundary rules documented per function.
//!
//! Display rules match what a terminal does with the text we paint:
//! a tab is [`TAB_COLS`] wide (we expand tabs ourselves), a control character
//! is painted as `?` (one column) so pasted escapes never reach the terminal,
//! everything else uses East Asian Width (`unicode-width`).
#![forbid(unsafe_code)]

use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

#[cfg(any(test, kani))]
mod verify;

/// Columns a tab occupies (fixed, not tab stops: input is painted, not printed).
pub const TAB_COLS: usize = 4;

/// Two adjacent ASCII bytes are a grapheme boundary unless they are `\r\n`.
fn ascii_pair_boundary(s: &[u8], at: usize) -> Option<bool> {
    let (a, b) = (*s.get(at.checked_sub(1)?)?, *s.get(at)?);
    (a.is_ascii() && b.is_ascii()).then_some(!(a == b'\r' && b == b'\n'))
}

/// Whether `at` is an extended grapheme cluster boundary (0 and `len` are).
pub fn is_boundary(s: &str, at: usize) -> bool {
    if at == 0 || at == s.len() {
        return true;
    }
    if at > s.len() || !s.is_char_boundary(at) {
        return false;
    }
    if let Some(b) = ascii_pair_boundary(s.as_bytes(), at) {
        return b;
    }
    GraphemeCursor::new(at, s.len(), true)
        .is_boundary(s, 0)
        .unwrap_or(false)
}

/// The first boundary strictly after `at` (or `s.len()`).
pub fn next_boundary(s: &str, at: usize) -> usize {
    let at = s.floor_char_boundary(at);
    if at >= s.len() {
        return s.len();
    }
    let bytes = s.as_bytes();
    if ascii_pair_boundary(bytes, at + 1) == Some(true) {
        return at + 1;
    }
    GraphemeCursor::new(at, s.len(), true)
        .next_boundary(s, 0)
        .ok()
        .flatten()
        .unwrap_or(s.len())
}

/// The last boundary strictly before `at` (or 0).
pub fn prev_boundary(s: &str, at: usize) -> usize {
    let at = s.floor_char_boundary(at);
    if at == 0 {
        return 0;
    }
    let bytes = s.as_bytes();
    if at >= 2 && ascii_pair_boundary(bytes, at - 1) == Some(true) && bytes[at - 1].is_ascii() {
        // `at - 1` is a boundary between two ASCII bytes and `at` closes an
        // ASCII byte, so the cluster ending at `at` is that single byte.
        if at == s.len() || is_boundary(s, at) {
            return at - 1;
        }
    }
    GraphemeCursor::new(at, s.len(), true)
        .prev_boundary(s, 0)
        .ok()
        .flatten()
        .unwrap_or(0)
}

/// `at` if it is a boundary, else the end of the cluster containing it.
pub fn grapheme_end(s: &str, at: usize) -> usize {
    if is_boundary(s, at) {
        at.min(s.len())
    } else {
        next_boundary(s, at)
    }
}

/// `at` if it is a boundary, else the start of the cluster containing it.
pub fn grapheme_start(s: &str, at: usize) -> usize {
    if is_boundary(s, at) {
        at.min(s.len())
    } else {
        prev_boundary(s, at)
    }
}

/// Iterate the extended grapheme clusters of `s`.
pub fn graphemes(s: &str) -> impl DoubleEndedIterator<Item = &str> {
    s.graphemes(true)
}

/// Iterate `(byte offset, cluster)` pairs.
pub fn grapheme_indices(s: &str) -> impl DoubleEndedIterator<Item = (usize, &str)> {
    s.grapheme_indices(true)
}

/// Display columns of one grapheme cluster as we paint it.
pub fn grapheme_cols(g: &str) -> usize {
    match g.as_bytes() {
        [b'\t'] => TAB_COLS,
        [b] if b.is_ascii_control() => 1,
        [b] => usize::from(b.is_ascii()),
        _ if g.chars().next().is_some_and(char::is_control) => 1,
        _ => g.width(),
    }
}

/// Display columns of `s` as we paint it (sum of [`grapheme_cols`]).
pub fn cols(s: &str) -> usize {
    if plain_ascii(s) {
        return s.len();
    }
    graphemes(s).map(grapheme_cols).sum()
}

/// All bytes are printable ASCII (`0x20..=0x7E`): one column per byte.
pub fn plain_ascii(s: &str) -> bool {
    let (words, rest) = s.as_bytes().as_chunks::<8>();
    words.iter().all(|&w| plain_word(w)) && rest.iter().all(|b| (0x20..=0x7e).contains(b))
}

/// [`plain_ascii`] for eight bytes at once, in a few instructions. Adding 1
/// takes DEL past `0x7F`, taking `0x20` away takes controls below zero, and
/// carries only start at such a byte.
fn plain_word(word: [u8; 8]) -> bool {
    const ONES: u64 = u64::MAX / 255;
    let w = u64::from_ne_bytes(word);
    (w | w.wrapping_add(ONES) | w.wrapping_sub(ONES * 0x20)) & (ONES * 0x80) == 0
}

/// Append `s` to `out` as it is safe to paint: tabs become [`TAB_COLS`]
/// spaces and every control character (C0, DEL, C1) becomes `?`.
/// Invariant: `cols(out_added) == cols(s)` and `out_added` has no controls.
pub fn visible(s: &str, out: &mut String) {
    if plain_ascii(s) {
        out.push_str(s);
        return;
    }
    for g in graphemes(s) {
        let mut chars = g.chars();
        match chars.next() {
            Some('\t') if g.len() == 1 => out.extend(std::iter::repeat_n(' ', TAB_COLS)),
            Some(c) if c.is_control() => out.push('?'),
            _ => {
                // A cluster can still carry a control after its first char
                // (e.g. `\r\n` is one cluster): replace any embedded control.
                for c in g.chars() {
                    out.push(if c.is_control() { '?' } else { c });
                }
            }
        }
    }
}

/// Remove terminal escape sequences from a prompt (they take no columns):
/// `CSI … final`, `OSC … (BEL | ESC \)`, `ESC` + intermediates + final, and
/// any other `ESC x` pair.
pub fn strip_escapes(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != 0x1b {
            out.push(b[i]);
            i += 1;
            continue;
        }
        i += 1;
        match b.get(i) {
            Some(b'[') => {
                i += 1;
                while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                    i += 1;
                }
                i += 1;
            }
            Some(b']') => {
                i += 1;
                while i < b.len() {
                    if b[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if b[i] == 0x1b && b.get(i + 1) == Some(&b'\\') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            Some(_) => {
                while i < b.len() && (0x20..=0x2f).contains(&b[i]) {
                    i += 1;
                }
                i += 1;
            }
            None => {}
        }
    }
    // Only whole ASCII escape bytes were removed, so this stays valid UTF-8
    // unless an escape swallowed part of a multi-byte char; repair lossily.
    String::from_utf8_lossy_owned(out)
}

/// Byte offset of the first grapheme whose end column exceeds `col`
/// (`line.len()` if the line is narrower).
pub fn col_to_offset(line: &str, col: usize) -> usize {
    let mut at = 0;
    for (i, g) in grapheme_indices(line) {
        at += grapheme_cols(g);
        if at > col {
            return i;
        }
    }
    line.len()
}
