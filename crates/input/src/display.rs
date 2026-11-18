//! Terminal display columns and grapheme boundaries.
//!
//! Width matches modern hosts (East Asian + emoji ≈ 2 cells). Motion deletes
//! whole grapheme clusters (ZWJ emoji, combining marks). Buffer text is painted
//! through [`visible`]: a tab is [`TAB_COLS`] spaces and any other control
//! character is `?`, so pasted bytes can never act as terminal escapes and
//! [`cols`] always equals what is painted.

use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

/// Columns a tab occupies (fixed, not tab stops — the column math must not depend
/// on where a row starts on screen).
pub(crate) const TAB_COLS: usize = 4;

#[inline]
pub(crate) fn plain_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// Painted width of one grapheme cluster.
#[inline]
pub(crate) fn grapheme_cols(g: &str) -> usize {
    match g.chars().next() {
        Some('\t') => TAB_COLS,
        Some(c) if c.is_control() => 1,
        _ => UnicodeWidthStr::width(g),
    }
}

/// Painted columns for `s` (no newlines).
#[inline]
pub(crate) fn cols(s: &str) -> usize {
    if plain_ascii(s) {
        return s.len();
    }
    s.graphemes(true).map(grapheme_cols).sum()
}

/// Append `s` as painted: tabs expanded, control characters (C0, DEL, C1) → `?`.
pub(crate) fn visible(s: &str, out: &mut String) {
    if plain_ascii(s) {
        out.push_str(s);
        return;
    }
    for c in s.chars() {
        match c {
            '\t' => out.extend(std::iter::repeat_n(' ', TAB_COLS)),
            c if c.is_control() => out.push('?'),
            c => out.push(c),
        }
    }
}

/// Columns of a prompt that may carry SGR/CSI or OSC escapes (zero-width).
pub(crate) fn prompt_cols(s: &str) -> usize {
    cols(&strip_escapes(s))
}

/// `s` without `ESC [ … final` and `ESC ] … (BEL | ESC \)` sequences.
pub(crate) fn strip_escapes(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('\x1b') {
        return s.into();
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                for c in it.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = it.next() {
                    if c == '\x07' || (c == '\x1b' && it.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out.into()
}

/// Byte index of the grapheme before `cur` (or 0).
#[inline]
pub(crate) fn prev_grapheme(s: &str, cur: usize) -> usize {
    if cur == 0 {
        return 0;
    }
    let prefix = &s[..cur];
    if prefix.is_ascii() {
        // Extended graphemes: only `\r\n` is multi-byte in ASCII.
        let b = s.as_bytes();
        if cur >= 2 && b[cur - 1] == b'\n' && b[cur - 2] == b'\r' {
            return cur - 2;
        }
        return cur - 1;
    }
    prefix
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(i, _)| i)
}

/// Byte index after the grapheme at `cur` (or `s.len()`).
#[inline]
pub(crate) fn next_grapheme(s: &str, cur: usize) -> usize {
    if cur >= s.len() {
        return s.len();
    }
    // Whole-string check: a leading ASCII byte may still start a cluster with a
    // following combining mark.
    if s.is_ascii() {
        let b = s.as_bytes();
        if b[cur] == b'\r' && b.get(cur + 1) == Some(&b'\n') {
            return cur + 2;
        }
        return cur + 1;
    }
    s[cur..]
        .graphemes(true)
        .next()
        .map_or(s.len(), |g| cur + g.len())
}

/// `cur` if it is a grapheme boundary, else the end of the grapheme containing
/// it: after a splice that joined clusters (e.g. `e` typed before U+0301) the
/// joined cluster is one unit and the cursor goes after it.
pub(crate) fn grapheme_end(s: &str, cur: usize) -> usize {
    let b = s.as_bytes();
    if cur == 0 || cur >= s.len() {
        return cur.min(s.len());
    }
    // Between two ASCII bytes only `\r\n` is a single cluster.
    if b[cur - 1].is_ascii() && b[cur].is_ascii() {
        return if b[cur - 1] == b'\r' && b[cur] == b'\n' {
            cur + 1
        } else {
            cur
        };
    }
    let mut gc = GraphemeCursor::new(cur, s.len(), true);
    // The whole string is the chunk, so no pre-context is ever requested.
    match gc.is_boundary(s, 0) {
        Ok(false) => gc.next_boundary(s, 0).ok().flatten().unwrap_or(s.len()),
        _ => cur,
    }
}

/// Map a display column on one row to a byte offset (grapheme boundary).
pub(crate) fn col_to_offset(line: &str, target_col: usize) -> usize {
    if plain_ascii(line) {
        return target_col.min(line.len());
    }
    let mut col = 0usize;
    for (i, g) in line.grapheme_indices(true) {
        let w = grapheme_cols(g);
        if col + w > target_col {
            return i;
        }
        col += w;
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_and_cjk_width() {
        assert_eq!(cols("hi"), 2);
        assert_eq!(cols("你好"), 4);
        assert_eq!(cols("a\tb"), 2 + TAB_COLS);
        assert_eq!(cols("a\u{1b}b"), 3);
    }

    #[test]
    fn visible_matches_cols() {
        for s in ["a\tb", "x\u{1b}[31my", "é\u{9b}z", "你\t好", "plain"] {
            let mut v = String::new();
            visible(s, &mut v);
            assert!(!v.chars().any(char::is_control), "{v:?}");
            assert_eq!(cols(&v), cols(s), "{s:?}");
        }
    }

    #[test]
    fn prompt_escapes_are_zero_width() {
        assert_eq!(prompt_cols("\x1b[1;32m> \x1b[0m"), 2);
        assert_eq!(prompt_cols("\x1b]0;title\x07$ "), 2);
        assert_eq!(prompt_cols("\x1b]8;;http://x\x1b\\ln\x1b]8;;\x1b\\ "), 3);
    }

    #[test]
    fn emoji_grapheme_and_col() {
        let s = "a👍b";
        let after_a = next_grapheme(s, 0);
        assert_eq!(after_a, 1);
        let after_emoji = next_grapheme(s, after_a);
        assert_eq!(&s[after_emoji..], "b");
        assert_eq!(prev_grapheme(s, after_emoji), after_a);
        assert_eq!(cols("👍"), 2);
        assert_eq!(col_to_offset(s, 0), 0);
        assert_eq!(col_to_offset(s, 1), 1);
        // Inside the wide emoji → snaps to its start.
        assert_eq!(col_to_offset(s, 2), 1);
        assert_eq!(col_to_offset(s, 3), after_emoji);
    }

    #[test]
    fn crlf_is_one_extended_grapheme() {
        let s = "a\r\nb";
        assert_eq!(next_grapheme(s, 1), 3);
        assert_eq!(prev_grapheme(s, 3), 1);
    }
}
