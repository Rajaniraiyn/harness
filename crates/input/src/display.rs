//! Terminal display columns and grapheme boundaries.
//!
//! Width matches modern hosts (East Asian + emoji ≈ 2 cells). Motion deletes
//! whole grapheme clusters (ZWJ emoji, combining marks).

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Display columns for `s` (no newlines).
#[inline]
pub(crate) fn cols(s: &str) -> usize {
    if s.is_ascii() {
        return s.len();
    }
    UnicodeWidthStr::width(s)
}

/// Byte index of the grapheme before `cur` (or 0).
#[inline]
pub(crate) fn prev_grapheme(s: &str, cur: usize) -> usize {
    if cur == 0 {
        return 0;
    }
    let prefix = &s[..cur];
    // ASCII (extended graphemes: only `\r\n` is multi-byte).
    if prefix.is_ascii() {
        let b = s.as_bytes();
        if cur >= 2 && b[cur - 1] == b'\n' && b[cur - 2] == b'\r' {
            return cur - 2;
        }
        return cur - 1;
    }
    prefix
        .grapheme_indices(true)
        .next_back()
        .map(|(i, _)| i)
        .unwrap_or(0)
}

/// Byte index after the grapheme at `cur` (or `s.len()`).
#[inline]
pub(crate) fn next_grapheme(s: &str, cur: usize) -> usize {
    if cur >= s.len() {
        return s.len();
    }
    // Whole-string ASCII only — a leading ASCII byte may still start a
    // grapheme with following combining marks when the string is mixed.
    if s.is_ascii() {
        let b = s.as_bytes();
        if b[cur] == b'\r' && cur + 1 < s.len() && b[cur + 1] == b'\n' {
            return cur + 2;
        }
        return cur + 1;
    }
    let mut it = s[cur..].grapheme_indices(true);
    let Some((_, g)) = it.next() else {
        return s.len();
    };
    cur + g.len()
}

/// Map a display column on one physical line to a byte offset.
pub(crate) fn col_to_offset(line: &str, target_col: usize) -> usize {
    if line.is_ascii() {
        return target_col.min(line.len());
    }
    let mut col = 0usize;
    for (i, g) in line.grapheme_indices(true) {
        let w = cols(g);
        if col + w > target_col {
            return i;
        }
        col += w;
        if col == target_col {
            return i + g.len();
        }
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
    }

    #[test]
    fn emoji_grapheme_and_col() {
        let s = "a👍b";
        let after_a = next_grapheme(s, 0);
        assert_eq!(after_a, 1);
        let after_emoji = next_grapheme(s, after_a);
        assert_eq!(&s[after_emoji..], "b");
        assert_eq!(prev_grapheme(s, after_emoji), after_a);
        assert!(cols("👍") >= 1);
        assert_eq!(col_to_offset(s, 0), 0);
        assert_eq!(col_to_offset(s, 1), 1);
    }

    #[test]
    fn crlf_is_one_extended_grapheme() {
        let s = "a\r\nb";
        assert_eq!(next_grapheme(s, 1), 3);
        assert_eq!(prev_grapheme(s, 3), 1);
    }
}
