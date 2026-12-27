//! Grapheme segmentation and terminal display width (pure).
//!
//! Offsets are byte offsets into `&str`. Every function is total: offsets past
//! the end clamp to `s.len()`, offsets inside a code point round to the
//! enclosing boundary rules documented per function.
//!
//! Display rules match what a terminal does with the text we paint:
//! a tab is [`TAB_COLS`] wide (we expand tabs ourselves), a control character
//! is painted as `?` (one column) so pasted escapes never reach the terminal,
//! everything else uses East Asian Width, and pictures are as wide as terminals
//! draw them.
#![forbid(unsafe_code)]
#![cfg_attr(not(any(test, kani)), no_std)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::iter;

mod seg;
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
    let (before, after) = s.split_at(at);
    after.chars().next().is_some_and(|c| !seg::joins(before, c))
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
    let mut ends = s[at..].char_indices().skip(1).map(|(i, _)| at + i);
    ends.find(|&i| is_boundary(s, i)).unwrap_or(s.len())
}

/// The last boundary strictly before `at` (or 0).
pub fn prev_boundary(s: &str, at: usize) -> usize {
    let at = s.floor_char_boundary(at);
    if at == 0 {
        return 0;
    }
    let mut starts = s[..at].char_indices().rev().map(|(i, _)| i);
    starts.find(|&i| is_boundary(s, i)).unwrap_or(0)
}

/// How long the cluster is that `s` starts with.
fn first_len(s: &str) -> usize {
    if ascii_pair_boundary(s.as_bytes(), 1) == Some(true) {
        return 1;
    }
    let mut rest = s.char_indices().skip(1);
    let end = rest.find(|&(i, c)| !seg::joins(&s[..i], c));
    end.map_or(s.len(), |(i, _)| i)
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
pub fn graphemes(s: &str) -> impl Iterator<Item = &str> {
    grapheme_indices(s).map(|(_, g)| g)
}

/// Iterate `(byte offset, cluster)` pairs.
pub fn grapheme_indices(s: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    iter::from_fn(move || {
        let start = at;
        // (Each begins at a boundary, so what is before it does not matter.)
        at += first_len(s.get(start..).filter(|s| !s.is_empty())?);
        Some((start, &s[start..at]))
    })
}

/// Display columns of one grapheme cluster as we paint it.
pub fn grapheme_cols(g: &str) -> usize {
    match g.as_bytes() {
        [b'\t'] => TAB_COLS,
        [b] if b.is_ascii_control() => 1,
        [b] => usize::from(b.is_ascii()),
        _ if g.chars().next().is_some_and(char::is_control) => 1,
        _ => seg::cluster_cols(g),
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
#[optimize(speed)]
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
    // Controls are clusters of their own, except in `\r\n`, which is one.
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\t' => out.extend(iter::repeat_n(' ', TAB_COLS)),
            '\r' => {
                chars.next_if_eq(&'\n');
                out.push('?');
            }
            c if c.is_control() => out.push('?'),
            c => out.push(c),
        }
    }
}

/// What an escape sequence does, as far as a prompt may use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Escape {
    /// `CSI … m`: colors and attributes.
    Style,
    /// `OSC … (BEL | ESC \)`: a title, a link, a mark.
    Osc,
    /// Anything else, unfinished ones too.
    Other,
}

/// The escape sequence `s` starts with (its first byte is `ESC`): its
/// length and kind. `CSI … final`, `OSC … (BEL | ESC \)`, `ESC` +
/// intermediates + final, and any other `ESC x` pair.
pub fn escape(s: &[u8]) -> (usize, Escape) {
    let find = |from: usize, end: fn(&u8) -> bool| {
        let rest = s.get(from..).unwrap_or_default();
        rest.iter().position(end).map(|i| from + i)
    };
    match s.get(1) {
        Some(b'[') => match find(2, |b| (0x40..=0x7e).contains(b)) {
            Some(end) if s[end] == b'm' => (end + 1, Escape::Style),
            Some(end) => (end + 1, Escape::Other),
            None => (s.len(), Escape::Other),
        },
        Some(b']') => {
            let mut from = 2;
            while let Some(end) = find(from, |&b| b == 0x07 || b == 0x1b) {
                match (s[end], s.get(end + 1)) {
                    (0x07, _) => return (end + 1, Escape::Osc),
                    (_, Some(b'\\')) => return (end + 2, Escape::Osc),
                    _ => from = end + 1,
                }
            }
            (s.len(), Escape::Other)
        }
        _ => {
            let last = find(1, |b| !(0x20..=0x2f).contains(b));
            (last.map_or(s.len(), |end| end + 1), Escape::Other)
        }
    }
}

/// Remove [`escape`] sequences (they take no columns).
pub fn strip_escapes(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s.as_bytes();
    while let Some(at) = rest.iter().position(|&b| b == 0x1b) {
        out.extend_from_slice(&rest[..at]);
        rest = &rest[at..];
        rest = &rest[escape(rest).0..];
    }
    out.extend_from_slice(rest);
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
