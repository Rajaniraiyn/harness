//! UTF-8 / grapheme-safe cursor motion and deletes on a (possibly multiline) buffer.

use memchr::{memchr, memchr_iter, memrchr};

use super::display::{self, col_to_offset, next_grapheme, prev_grapheme};

#[derive(Debug, Default)]
pub(crate) struct LineBuf {
    pub(crate) text: String,
    /// Byte index; always a grapheme boundary.
    pub(crate) cursor: usize,
}

impl LineBuf {
    pub(crate) fn set(&mut self, s: &str) {
        self.text.clear();
        self.text.push_str(s);
        self.cursor = self.text.len();
    }

    pub(crate) fn insert(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    /// Replace `text[start..cursor]` with `with` (completion); cursor lands after it.
    pub(crate) fn replace_before_cursor(&mut self, start: usize, with: &str) {
        let mut start = start.min(self.cursor);
        while !self.text.is_char_boundary(start) {
            start -= 1;
        }
        self.text.replace_range(start..self.cursor, with);
        self.cursor = start + with.len();
    }

    pub(crate) fn move_left(&mut self) {
        self.cursor = prev_grapheme(&self.text, self.cursor);
    }

    pub(crate) fn move_right(&mut self) {
        self.cursor = next_grapheme(&self.text, self.cursor);
    }

    pub(crate) fn move_line_start(&mut self) {
        self.cursor = line_start(&self.text, self.cursor);
    }

    pub(crate) fn move_line_end(&mut self) {
        self.cursor = line_end(&self.text, self.cursor);
    }

    pub(crate) fn move_word_left(&mut self) {
        self.cursor = prev_word(&self.text, self.cursor);
    }

    pub(crate) fn move_word_right(&mut self) {
        self.cursor = next_word(&self.text, self.cursor);
    }

    pub(crate) fn move_buf_start(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn move_buf_end(&mut self) {
        self.cursor = self.text.len();
    }

    pub(crate) fn move_up(&mut self) -> bool {
        let start = line_start(&self.text, self.cursor);
        if start == 0 {
            return false;
        }
        let col = display::cols(&self.text[start..self.cursor]);
        let prev_end = start - 1;
        let prev_start = line_start(&self.text, prev_end);
        self.cursor = prev_start + col_to_offset(&self.text[prev_start..prev_end], col);
        true
    }

    pub(crate) fn move_down(&mut self) -> bool {
        let end = line_end(&self.text, self.cursor);
        if end >= self.text.len() {
            return false;
        }
        let start = line_start(&self.text, self.cursor);
        let col = display::cols(&self.text[start..self.cursor]);
        let next_start = end + 1;
        let next_end = line_end(&self.text, next_start);
        self.cursor = next_start + col_to_offset(&self.text[next_start..next_end], col);
        true
    }

    /// Move up (`up`) or down by `n` rows, preserving column.
    /// Returns `true` if the cursor moved.
    pub(crate) fn move_rows(&mut self, n: usize, up: bool) -> bool {
        let before = self.cursor;
        for _ in 0..n {
            let moved = if up { self.move_up() } else { self.move_down() };
            if !moved {
                break;
            }
        }
        self.cursor != before
    }

    /// 0-based row containing the cursor.
    #[inline]
    pub(crate) fn cursor_row(&self) -> usize {
        memchr_iter(b'\n', &self.text.as_bytes()[..self.cursor]).count()
    }

    /// Total rows (`\n` count + 1).
    #[cfg(test)]
    pub(crate) fn row_count(&self) -> usize {
        memchr_iter(b'\n', self.text.as_bytes()).count() + 1
    }

    pub(crate) fn delete_left(&mut self) -> bool {
        let start = prev_grapheme(&self.text, self.cursor);
        self.delete(start, self.cursor)
    }

    pub(crate) fn delete_right(&mut self) -> bool {
        let end = next_grapheme(&self.text, self.cursor);
        self.delete(self.cursor, end)
    }

    pub(crate) fn delete_word_left(&mut self) -> bool {
        let start = prev_word(&self.text, self.cursor);
        self.delete(start, self.cursor)
    }

    pub(crate) fn delete_word_right(&mut self) -> bool {
        let end = next_word(&self.text, self.cursor);
        self.delete(self.cursor, end)
    }

    pub(crate) fn delete_to_line_start(&mut self) -> bool {
        let start = line_start(&self.text, self.cursor);
        self.delete(start, self.cursor)
    }

    pub(crate) fn delete_to_line_end(&mut self) -> bool {
        let end = line_end(&self.text, self.cursor);
        self.delete(self.cursor, end)
    }

    /// Remove `start..end` (around or at the cursor); cursor → `start`.
    fn delete(&mut self, start: usize, end: usize) -> bool {
        if start == end {
            return false;
        }
        self.text.replace_range(start..end, "");
        self.cursor = start;
        true
    }

    /// Shell idiom: a trailing unescaped `\` turns Enter into a line break.
    pub(crate) fn take_shell_continuation(&mut self) -> bool {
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
    let n = s.bytes().rev().take_while(|&b| b == b'\\').count();
    n % 2 == 1
}

/// Start of the row containing `cur`.
pub(crate) fn line_start(s: &str, cur: usize) -> usize {
    memrchr(b'\n', &s.as_bytes()[..cur]).map_or(0, |i| i + 1)
}

fn line_end(s: &str, cur: usize) -> usize {
    memchr(b'\n', &s.as_bytes()[cur..]).map_or(s.len(), |i| cur + i)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn char_before(s: &str, cur: usize) -> Option<char> {
    s[..cur].chars().next_back()
}

fn char_at(s: &str, cur: usize) -> Option<char> {
    s[cur..].chars().next()
}

fn prev_word(s: &str, mut cur: usize) -> usize {
    while cur > 0 && char_before(s, cur).is_some_and(|c| !is_word(c)) {
        cur = prev_grapheme(s, cur);
    }
    while cur > 0 && char_before(s, cur).is_some_and(is_word) {
        cur = prev_grapheme(s, cur);
    }
    cur
}

fn next_word(s: &str, mut cur: usize) -> usize {
    let len = s.len();
    while cur < len && char_at(s, cur).is_some_and(|c| !is_word(c)) {
        cur = next_grapheme(s, cur);
    }
    while cur < len && char_at(s, cur).is_some_and(is_word) {
        cur = next_grapheme(s, cur);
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
        assert_eq!(prev_word(s, 6), 0);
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

    /// Every edit keeps the cursor on a char boundary within the text.
    pub fn edits_keep_cursor_valid(text: &str, cursor: usize, op: u8) {
        let mut b = LineBuf {
            text: text.into(),
            cursor,
        };
        match op % 12 {
            0 => b.move_left(),
            1 => b.move_right(),
            2 => b.move_word_left(),
            3 => b.move_word_right(),
            4 => {
                let _ = b.move_up();
            }
            5 => {
                let _ = b.move_down();
            }
            6 => {
                let _ = b.delete_left();
            }
            7 => {
                let _ = b.delete_right();
            }
            8 => {
                let _ = b.delete_word_left();
            }
            9 => {
                let _ = b.delete_word_right();
            }
            10 => {
                let _ = b.delete_to_line_start();
            }
            _ => {
                let _ = b.delete_to_line_end();
            }
        }
        assert!(b.cursor <= b.text.len());
        assert!(b.text.is_char_boundary(b.cursor));
    }
}

#[cfg(test)]
mod tests {
    use super::{LineBuf, checks};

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
        let mut b = LineBuf {
            text: "a👍b".into(),
            cursor: "a👍".len(),
        };
        assert!(b.delete_left());
        assert_eq!(b.text, "ab");
        assert_eq!(b.cursor, 1);
    }

    #[test]
    fn edits_keep_cursor_valid() {
        let s = "aé 👍\nx_y, z\n\n你好";
        for cur in (0..=s.len()).filter(|&i| s.is_char_boundary(i)) {
            for op in 0..12 {
                checks::edits_keep_cursor_valid(s, cur, op);
            }
        }
    }

    #[test]
    fn completion_replace() {
        let mut b = LineBuf::default();
        b.set("git ch tail");
        b.cursor = 6;
        b.replace_before_cursor(4, "checkout");
        assert_eq!(b.text, "git checkout tail");
        assert_eq!(b.cursor, 12);
    }

    #[test]
    fn rows_and_page_motion() {
        let mut b = LineBuf {
            text: "a\nb\nc\nd\ne".into(),
            cursor: 0,
        };
        assert_eq!(b.row_count(), 5);
        assert!(b.move_rows(3, false));
        assert_eq!(b.cursor_row(), 3);
        assert!(b.move_rows(2, true));
        assert_eq!(b.cursor_row(), 1);
        assert!(b.move_rows(10, true));
        assert_eq!(b.cursor_row(), 0);
        assert!(!b.move_rows(1, true));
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

    /// Nondeterministic ASCII text (incl. `\n`, `\r`, space, word chars), cursor and op.
    /// ASCII keeps the grapheme fast paths (no Unicode tables) so the proof stays tractable.
    #[kani::proof]
    #[kani::unwind(6)]
    fn edits_keep_cursor_valid() {
        const ALPHABET: [u8; 5] = [b'a', b'_', b' ', b'\n', b'\r'];
        let len: usize = kani::any();
        kani::assume(len <= 4);
        let mut bytes = [0u8; 4];
        for b in bytes.iter_mut().take(len) {
            let i: usize = kani::any();
            kani::assume(i < ALPHABET.len());
            *b = ALPHABET[i];
        }
        let text = core::str::from_utf8(&bytes[..len]).unwrap();
        let cursor: usize = kani::any();
        kani::assume(cursor <= len);
        // `\r\n` is one grapheme: never start between the pair.
        kani::assume(
            !(cursor > 0 && cursor < len && bytes[cursor - 1] == b'\r' && bytes[cursor] == b'\n'),
        );
        checks::edits_keep_cursor_valid(text, cursor, kani::any());
    }
}
