//! UTF-8 / grapheme-safe cursor motion and deletes on a (possibly multiline) buffer.

use super::byte_search::{contains_byte, find_byte, rfind_byte};
use super::display::{self, col_to_offset, next_grapheme, prev_grapheme};

#[derive(Debug, Default)]
pub struct LineBuf {
    pub text: String,
    /// Byte index; always a grapheme boundary.
    pub cursor: usize,
}

impl LineBuf {
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn set(&mut self, s: impl Into<String>) {
        self.text = s.into();
        self.cursor = self.text.len();
    }

    pub fn insert(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub fn insert_str(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    pub fn move_left(&mut self) {
        self.cursor = prev_grapheme(&self.text, self.cursor);
    }

    pub fn move_right(&mut self) {
        self.cursor = next_grapheme(&self.text, self.cursor);
    }

    pub fn move_line_start(&mut self) {
        self.cursor = line_start(&self.text, self.cursor);
    }

    pub fn move_line_end(&mut self) {
        self.cursor = line_end(&self.text, self.cursor);
    }

    pub fn move_word_left(&mut self) {
        self.cursor = prev_word(&self.text, self.cursor);
    }

    pub fn move_word_right(&mut self) {
        self.cursor = next_word(&self.text, self.cursor);
    }

    pub fn move_up(&mut self) -> bool {
        let (start, _) = line_span(&self.text, self.cursor);
        if start == 0 {
            return false;
        }
        let col = display::cols(&self.text[start..self.cursor]);
        let prev_end = start - 1;
        let prev_start = line_start(&self.text, prev_end);
        self.cursor = col_to_offset(&self.text[prev_start..prev_end], col) + prev_start;
        true
    }

    pub fn move_down(&mut self) -> bool {
        let (_, end) = line_span(&self.text, self.cursor);
        if end >= self.text.len() {
            return false;
        }
        let start = line_start(&self.text, self.cursor);
        let col = display::cols(&self.text[start..self.cursor]);
        let next_start = end + 1;
        let next_end = line_end(&self.text, next_start);
        self.cursor = col_to_offset(&self.text[next_start..next_end], col) + next_start;
        true
    }

    pub fn move_buf_start(&mut self) {
        self.cursor = 0;
    }

    pub fn move_buf_end(&mut self) {
        self.cursor = self.text.len();
    }

    /// Move vertically by `delta` rows (negative = up), preserving column.
    /// Returns `true` if the cursor row changed.
    pub fn move_rows(&mut self, delta: i32) -> bool {
        if delta == 0 {
            return false;
        }
        let before = self.cursor;
        if delta < 0 {
            for _ in 0..(-delta as u32) {
                if !self.move_up() {
                    break;
                }
            }
        } else {
            for _ in 0..(delta as u32) {
                if !self.move_down() {
                    break;
                }
            }
        }
        self.cursor != before
    }

    /// 0-based row containing the cursor.
    #[inline]
    pub fn cursor_row(&self) -> usize {
        row_of(&self.text, self.cursor)
    }

    /// Total physical rows (`\\n` count + 1).
    #[inline]
    pub fn row_count(&self) -> usize {
        row_count(&self.text)
    }

    pub fn delete_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let start = prev_grapheme(&self.text, self.cursor);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        true
    }

    pub fn delete_right(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        let end = next_grapheme(&self.text, self.cursor);
        self.text.replace_range(self.cursor..end, "");
        true
    }

    pub fn delete_word_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let start = prev_word(&self.text, self.cursor);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        true
    }

    pub fn delete_word_right(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        let end = next_word(&self.text, self.cursor);
        self.text.replace_range(self.cursor..end, "");
        true
    }

    pub fn delete_to_line_start(&mut self) -> bool {
        let start = line_start(&self.text, self.cursor);
        if start == self.cursor {
            return false;
        }
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        true
    }

    pub fn delete_to_line_end(&mut self) -> bool {
        let end = line_end(&self.text, self.cursor);
        if end == self.cursor {
            return false;
        }
        self.text.replace_range(self.cursor..end, "");
        true
    }

    pub fn take_shell_continuation(&mut self) -> bool {
        if !shell_continuation(&self.text) {
            return false;
        }
        self.text.pop();
        self.cursor = self.text.len();
        self.insert('\n');
        true
    }
}

pub(crate) fn shell_continuation(s: &str) -> bool {
    let mut n = 0usize;
    for b in s.as_bytes().iter().rev() {
        if *b == b'\\' {
            n += 1;
        } else {
            break;
        }
    }
    n % 2 == 1
}

fn line_start(s: &str, cur: usize) -> usize {
    rfind_byte(s[..cur].as_bytes(), b'\n').map(|i| i + 1).unwrap_or(0)
}

fn line_end(s: &str, cur: usize) -> usize {
    find_byte(s[cur..].as_bytes(), b'\n')
        .map(|i| cur + i)
        .unwrap_or(s.len())
}

/// Fast check used by the echo-append fast path.
#[inline]
pub(crate) fn is_single_line(s: &str) -> bool {
    !contains_byte(s.as_bytes(), b'\n')
}

#[inline]
pub(crate) fn row_count(s: &str) -> usize {
    super::byte_search::count_byte(s.as_bytes(), b'\n') + 1
}

#[inline]
pub(crate) fn row_of(s: &str, cur: usize) -> usize {
    super::byte_search::count_byte(s[..cur].as_bytes(), b'\n')
}

/// Body of 0-based row `n` (without the trailing newline).
pub(crate) fn nth_row(s: &str, n: usize) -> &str {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut row = 0usize;
    loop {
        let end = find_byte(&bytes[start..], b'\n')
            .map(|i| start + i)
            .unwrap_or(s.len());
        if row == n {
            return &s[start..end];
        }
        if end >= s.len() {
            return "";
        }
        start = end + 1;
        row += 1;
    }
}

fn line_span(s: &str, cur: usize) -> (usize, usize) {
    (line_start(s, cur), line_end(s, cur))
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn char_before(s: &str, cur: usize) -> Option<char> {
    if cur == 0 {
        return None;
    }
    let i = prev_grapheme(s, cur);
    s[i..cur].chars().next()
}

fn char_at(s: &str, cur: usize) -> Option<char> {
    s[cur..].chars().next()
}

fn prev_word(s: &str, mut cur: usize) -> usize {
    if cur == 0 {
        return 0;
    }
    cur = prev_grapheme(s, cur);
    while cur > 0 && char_at(s, cur).is_some_and(|c| !is_word(c)) {
        cur = prev_grapheme(s, cur);
    }
    while cur > 0 && char_before(s, cur).is_some_and(is_word) {
        cur = prev_grapheme(s, cur);
    }
    cur
}

fn next_word(s: &str, mut cur: usize) -> usize {
    let len = s.len();
    if cur >= len {
        return len;
    }
    if char_at(s, cur).is_some_and(is_word) {
        while cur < len && char_at(s, cur).is_some_and(is_word) {
            cur = next_grapheme(s, cur);
        }
    } else {
        while cur < len && char_at(s, cur).is_some_and(|c| !is_word(c)) {
            cur = next_grapheme(s, cur);
        }
        while cur < len && char_at(s, cur).is_some_and(is_word) {
            cur = next_grapheme(s, cur);
        }
    }
    cur
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    pub fn word_hops() {
        let s = "hello, world_x";
        assert_eq!(prev_word(s, s.len()), 7);
        assert_eq!(prev_word(s, 7), 0);
        assert_eq!(next_word(s, 0), 5);
        assert_eq!(next_word(s, 5), s.len());
    }

    pub fn shell_cont_parity() {
        assert!(shell_continuation(r"echo \"));
        assert!(!shell_continuation(r"echo \\"));
        assert!(shell_continuation(r"echo \\\"));
        assert!(!shell_continuation("echo"));
    }

    pub fn take_continuation() {
        let mut b = LineBuf {
            text: r"foo\".into(),
            cursor: 4,
        };
        assert!(b.take_shell_continuation());
        assert_eq!(b.text, "foo\n");
        assert_eq!(b.cursor, 4);
    }

    pub fn vertical_and_line_kill() {
        let mut b = LineBuf {
            text: "ab\ncd".into(),
            cursor: 3,
        };
        assert!(b.move_up());
        assert_eq!(b.cursor, 0);
        b.cursor = 1;
        assert!(b.move_down());
        assert_eq!(b.cursor, 4);
        b.cursor = b.text.len();
        assert!(b.delete_to_line_start());
        assert_eq!(b.text, "ab\n");
    }

    pub fn emoji_delete() {
        let mut b = LineBuf {
            text: "a👍b".into(),
            cursor: "a👍".len(),
        };
        assert!(b.delete_left());
        assert_eq!(b.text, "ab");
        assert_eq!(b.cursor, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::{checks, nth_row, LineBuf};

    #[test]
    fn word_hops() {
        checks::word_hops();
    }

    #[test]
    fn shell_cont_and_edits() {
        checks::shell_cont_parity();
        checks::take_continuation();
        checks::vertical_and_line_kill();
    }

    #[test]
    fn emoji_delete() {
        checks::emoji_delete();
    }

    #[test]
    fn rows_and_page_motion() {
        let mut b = LineBuf {
            text: "a\nb\nc\nd\ne".into(),
            cursor: 0,
        };
        assert_eq!(b.row_count(), 5);
        assert_eq!(nth_row(&b.text, 0), "a");
        assert_eq!(nth_row(&b.text, 2), "c");
        assert_eq!(nth_row(&b.text, 4), "e");
        assert!(b.move_rows(3));
        assert_eq!(b.cursor_row(), 3);
        assert!(b.move_rows(-2));
        assert_eq!(b.cursor_row(), 1);
        assert!(b.move_rows(-10));
        assert_eq!(b.cursor_row(), 0);
        assert!(!b.move_rows(-1));
    }
}

#[cfg(kani)]
mod verify {
    use super::{checks, shell_continuation};

    #[kani::proof]
    fn shell_cont_parity() {
        checks::shell_cont_parity();
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn trailing_backslash_parity() {
        let n: u8 = kani::any();
        kani::assume(n <= 6);
        let mut s = String::from("x");
        for _ in 0..n {
            s.push('\\');
        }
        assert_eq!(shell_continuation(&s), n % 2 == 1);
    }
}
