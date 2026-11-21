//! Terminal display columns and grapheme boundaries.
//!
//! [`visible`] expands tabs to [`TAB_COLS`] spaces and replaces other
//! control characters with `?` so pasted text cannot emit terminal escapes.
//! [`cols`] measures the same representation.

use crate::grapheme;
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
pub(crate) fn cols(s: &str) -> usize {
    if plain_ascii(s) {
        return s.len();
    }
    grapheme::graphemes(s).map(grapheme_cols).sum()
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

/// `s` without `ESC [ … final`, `ESC ] … (BEL | ESC \)` and other escape
/// sequences (`ESC ( B`: intermediates, then one final character).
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
            // nF: intermediates (`(`, `#`, …), then the final character.
            Some('\x20'..='\x2f') => {
                while it.next_if(|c| ('\x20'..='\x2f').contains(c)).is_some() {}
                it.next();
            }
            _ => {}
        }
    }
    out.into()
}

/// Byte index of the grapheme before `cur` (or 0).
#[inline]
pub(crate) fn prev_grapheme(s: &str, cur: usize) -> usize {
    let b = s.as_bytes();
    // Two ASCII bytes before `cur`: no ASCII character extends a cluster or
    // is a Prepend, so only `\r\n` joins. Decided from the neighbours, not
    // the whole prefix: word motion steps this per character.
    match cur {
        0 => 0,
        1 if b[0].is_ascii() => 0,
        _ if b[cur - 1].is_ascii() && b[cur - 2].is_ascii() => {
            if b[cur - 2] == b'\r' && b[cur - 1] == b'\n' {
                cur - 2
            } else {
                cur - 1
            }
        }
        _ => grapheme::prev_boundary(s, cur),
    }
}

/// Byte index after the grapheme at `cur` (or `s.len()`).
#[inline]
pub(crate) fn next_grapheme(s: &str, cur: usize) -> usize {
    let b = s.as_bytes();
    if cur >= s.len() {
        return s.len();
    }
    // An ASCII byte followed by another (or the end) is a cluster of its
    // own, but for `\r\n`; a following non-ASCII mark may extend it.
    if b[cur].is_ascii() && b.get(cur + 1).is_none_or(u8::is_ascii) {
        return if b[cur] == b'\r' && b.get(cur + 1) == Some(&b'\n') {
            cur + 2
        } else {
            cur + 1
        };
    }
    cur + grapheme::next_boundary(&s[cur..], 0)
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
    if grapheme::is_boundary(s, cur) {
        cur
    } else {
        grapheme::next_boundary(s, grapheme::prev_boundary(s, cur))
    }
}

/// Map a display column on one row to a byte offset (grapheme boundary).
pub(crate) fn col_to_offset(line: &str, target_col: usize) -> usize {
    if plain_ascii(line) {
        return target_col.min(line.len());
    }
    // The first grapheme that ends past the column.
    grapheme::indices(line)
        .scan(0, |col, (i, g)| {
            *col += grapheme_cols(g);
            Some((i, *col))
        })
        .find(|&(_, end)| end > target_col)
        .map_or(line.len(), |(i, _)| i)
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
    fn escapes_strip_whole() {
        for (s, plain) in [
            ("\x1b[1m> \x1b[0m", "> "),
            ("\x1b]0;t\x07> ", "> "),
            ("\x1b(B> ", "> "),
            ("\x1b#8\x1b7> ", "> "),
        ] {
            assert_eq!(strip_escapes(s), plain, "{s:?}");
        }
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

    /// The neighbour-only fast paths agree with the full segmentation at
    /// every boundary of mixed text.
    #[test]
    fn steps_match_full_segmentation() {
        for s in [
            "a\r\nb",
            "ab\u{301}c",
            "\u{600}a\r\n",
            "e\u{301}\r\n\u{1F1E6}\u{1F1E8}x",
            "x\u{200d}y",
        ] {
            let bounds: Vec<usize> = grapheme::indices(s)
                .map(|(i, _)| i)
                .chain([s.len()])
                .collect();
            for w in bounds.windows(2) {
                assert_eq!(next_grapheme(s, w[0]), w[1], "next at {} in {s:?}", w[0]);
                assert_eq!(prev_grapheme(s, w[1]), w[0], "prev at {} in {s:?}", w[1]);
            }
        }
    }

    /// Steps over a long ASCII line touch only their neighbours (each step
    /// used to check the whole string: seconds for this).
    #[test]
    fn long_ascii_steps_are_local() {
        let s = "x".repeat(1 << 20);
        let (mut at, mut steps) = (s.len(), 0);
        while at > 0 {
            at = prev_grapheme(&s, at);
            steps += 1;
        }
        while at < s.len() {
            at = next_grapheme(&s, at);
            steps += 1;
        }
        assert_eq!(steps, 2 << 20);
    }

    #[test]
    fn crlf_is_one_extended_grapheme() {
        let s = "a\r\nb";
        assert_eq!(next_grapheme(s, 1), 3);
        assert_eq!(prev_grapheme(s, 3), 1);
    }
}
