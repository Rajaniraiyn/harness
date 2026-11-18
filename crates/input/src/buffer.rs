//! UTF-8 / grapheme-safe cursor motion and deletes on a (possibly multiline) buffer.

use std::ops::Range;

use memchr::{memchr, memchr_iter, memrchr};

use super::display::{self, col_to_offset, grapheme_end, next_grapheme, prev_grapheme};

/// Vertical direction of a row motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dir {
    Up,
    Down,
}

/// Buffer rows whose text is unchanged since the painter last laid them out: the
/// first `head` rows and the last `tail` rows. Rows in between are re-measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Unchanged {
    pub(crate) head: usize,
    pub(crate) tail: usize,
}

impl Unchanged {
    /// Nothing edited since the last layout.
    pub(crate) const ALL: Self = Self {
        head: usize::MAX,
        tail: usize::MAX,
    };
}

/// Editable text plus cursor. Every text edit goes through [`LineBuf::splice`],
/// which records which rows it may have touched.
#[derive(Debug, Default)]
pub(crate) struct LineBuf {
    text: String,
    /// Byte index; always a grapheme boundary.
    pub(crate) cursor: usize,
    /// Starts as "nothing unchanged": the first layout measures every row.
    unchanged: Unchanged,
}

impl LineBuf {
    #[cfg(any(test, kani))]
    pub(crate) fn new(text: &str, cursor: usize) -> Self {
        Self {
            text: text.into(),
            cursor,
            unchanged: Unchanged::default(),
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Move the text out, leaving an empty buffer.
    pub(crate) fn take(&mut self) -> String {
        self.cursor = 0;
        self.unchanged = Unchanged::default();
        std::mem::take(&mut self.text)
    }

    /// Rows unchanged since the previous call (the painter's layout cache key).
    pub(crate) fn take_unchanged(&mut self) -> Unchanged {
        std::mem::replace(&mut self.unchanged, Unchanged::ALL)
    }

    pub(crate) fn set(&mut self, s: &str) {
        self.text.clear();
        self.text.push_str(s);
        self.cursor = self.text.len();
        self.unchanged = Unchanged::default();
    }

    /// Replace `range` with `with`, narrowing the unchanged rows to those wholly
    /// before or after it. The cursor lands after `with`, moved on to the end
    /// of the grapheme when the edit joined clusters across its edges.
    fn splice(&mut self, range: Range<usize>, with: &str) {
        let bytes = self.text.as_bytes();
        let head = memchr_iter(b'\n', &bytes[..range.start]).count();
        let tail = memchr_iter(b'\n', &bytes[range.end..]).count();
        self.unchanged.head = self.unchanged.head.min(head);
        self.unchanged.tail = self.unchanged.tail.min(tail);
        let end = range.start + with.len();
        self.text.replace_range(range, with);
        self.cursor = grapheme_end(&self.text, end);
    }

    pub(crate) fn insert(&mut self, ch: char) {
        self.insert_str(ch.encode_utf8(&mut [0; 4]));
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        self.splice(self.cursor..self.cursor, s);
    }

    /// Replace `text[start..cursor]` with `with` (completion); cursor lands after it.
    pub(crate) fn replace_before_cursor(&mut self, start: usize, with: &str) {
        let mut start = start.min(self.cursor);
        while !self.text.is_char_boundary(start) {
            start -= 1;
        }
        self.splice(start..self.cursor, with);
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

    /// One row in `dir`, keeping the display column. `false` at the first / last row.
    pub(crate) fn move_row(&mut self, dir: Dir) -> bool {
        let start = line_start(&self.text, self.cursor);
        let end = line_end(&self.text, self.cursor);
        let (row_start, row_end) = match dir {
            Dir::Up if start > 0 => (line_start(&self.text, start - 1), start - 1),
            Dir::Down if end < self.text.len() => (end + 1, line_end(&self.text, end + 1)),
            _ => return false,
        };
        let col = display::cols(&self.text[start..self.cursor]);
        self.cursor = row_start + col_to_offset(&self.text[row_start..row_end], col);
        true
    }

    /// Up to `n` rows in `dir`, keeping the display column.
    pub(crate) fn move_rows(&mut self, n: usize, dir: Dir) {
        for _ in 0..n {
            if !self.move_row(dir) {
                break;
            }
        }
    }

    /// 0-based row containing the cursor.
    #[inline]
    pub(crate) fn cursor_row(&self) -> usize {
        memchr_iter(b'\n', &self.text.as_bytes()[..self.cursor]).count()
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

    /// Remove `start..end` (around or at the cursor); cursor → `start` (or the
    /// end of the cluster it joined).
    fn delete(&mut self, start: usize, end: usize) -> bool {
        if start == end {
            return false;
        }
        self.splice(start..end, "");
        true
    }

    /// Shell idiom: a trailing unescaped `\` turns Enter into a line break.
    pub(crate) fn take_shell_continuation(&mut self) -> bool {
        if !shell_continuation(&self.text) {
            return false;
        }
        let len = self.text.len();
        self.splice(len - 1..len, "\n");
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
    use super::{Dir, LineBuf, Unchanged, grapheme_end, next_word, prev_word, shell_continuation};

    pub(super) fn word_hops() {
        let s = "hello, world_x";
        assert_eq!(prev_word(s, s.len()), 7, "back over `world_x`");
        assert_eq!(prev_word(s, 7), 0, "back over `, ` then `hello`");
        assert_eq!(prev_word(s, 6), 0, "from inside the gap");
        assert_eq!(next_word(s, 0), 5, "forward over `hello`");
        assert_eq!(next_word(s, 5), s.len(), "forward over `, world_x`");
    }

    pub(super) fn shell_cont_parity() {
        assert!(shell_continuation(r"echo \"), "one backslash continues");
        assert!(
            !shell_continuation(r"echo \\"),
            "escaped backslash does not"
        );
        assert!(shell_continuation(r"echo \\\"), "odd count continues");
        assert!(!shell_continuation("echo"), "no backslash");
    }

    pub(super) fn take_continuation() {
        let mut b = LineBuf::new(r"foo\", 4);
        assert!(b.take_shell_continuation(), "trailing backslash is taken");
        assert_eq!(b.text(), "foo\n", "backslash became a line break");
        assert_eq!(b.cursor, 4, "cursor after the break");
    }

    pub(super) fn vertical_and_line_kill() {
        let mut b = LineBuf::new("ab\ncd", 3);
        assert!(b.move_row(Dir::Up), "row 1 → row 0");
        assert_eq!(b.cursor, 0, "column 0 kept");
        b.cursor = 1;
        assert!(b.move_row(Dir::Down), "row 0 → row 1");
        assert_eq!(b.cursor, 4, "column 1 kept");
        assert!(!b.move_row(Dir::Down), "last row");
        b.cursor = b.text().len();
        assert!(b.delete_to_line_start(), "kills `cd`");
        assert_eq!(b.text(), "ab\n", "row 1 emptied");
    }

    /// Apply edit/motion `op` (any value) to `b`.
    pub(super) fn apply(b: &mut LineBuf, op: u8) {
        match op % 12 {
            0 => b.move_left(),
            1 => b.move_right(),
            2 => b.move_word_left(),
            3 => b.move_word_right(),
            4 => _ = b.move_row(Dir::Up),
            5 => _ = b.move_row(Dir::Down),
            6 => _ = b.delete_left(),
            7 => _ = b.delete_right(),
            8 => _ = b.delete_word_left(),
            9 => _ = b.delete_word_right(),
            10 => _ = b.delete_to_line_start(),
            _ => _ = b.delete_to_line_end(),
        }
    }

    /// Every edit keeps the cursor on a char boundary within the text, and the
    /// rows it reports unchanged really are unchanged.
    pub(super) fn edit_invariants(text: &str, cursor: usize, op: u8) {
        let mut b = LineBuf::new(text, cursor);
        b.take_unchanged();
        apply(&mut b, op);
        assert!(b.cursor <= b.text().len(), "cursor {} past end", b.cursor);
        assert!(
            b.text().is_char_boundary(b.cursor),
            "cursor {} splits a char",
            b.cursor
        );
        assert_eq!(
            grapheme_end(b.text(), b.cursor),
            b.cursor,
            "cursor splits a grapheme"
        );

        let Unchanged { head, tail } = b.take_unchanged();
        assert_eq!(b.take_unchanged(), Unchanged::ALL, "take resets to clean");
        let old: Vec<&str> = text.split('\n').collect();
        let new: Vec<&str> = b.text().split('\n').collect();
        if (head, tail) == (usize::MAX, usize::MAX) {
            assert_eq!(text, b.text(), "text changed without being recorded");
            return;
        }
        assert!(
            head + tail < old.len().min(new.len()),
            "{head}+{tail} rows overlap the edit"
        );
        assert_eq!(old[..head], new[..head], "head rows");
        assert_eq!(
            old[old.len() - tail..],
            new[new.len() - tail..],
            "tail rows"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{Dir, LineBuf, checks, grapheme_end};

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
        let mut b = LineBuf::new("a👍b", "a👍".len());
        assert!(b.delete_left(), "deletes the emoji");
        assert_eq!(b.text(), "ab");
        assert_eq!(b.cursor, 1);
    }

    /// A lone combining acute (after a line break here) is its own cluster;
    /// typing `e` before it joins them: the cursor goes after the joined
    /// cluster, and Backspace removes all of it.
    #[test]
    fn insert_joining_combining_mark() {
        let mut b = LineBuf::new("a\n\u{301}", 2);
        b.insert('e');
        assert_eq!(b.text(), "a\ne\u{301}");
        assert_eq!(b.cursor, b.text().len(), "after the joined cluster");
        assert!(b.delete_left());
        assert_eq!((b.text(), b.cursor), ("a\n", 2), "whole cluster deleted");
    }

    #[test]
    fn completion_replace_joining_combining_mark() {
        let mut b = LineBuf::new("\u{301}", 0);
        b.replace_before_cursor(0, "cafe");
        assert_eq!(b.text(), "cafe\u{301}");
        assert_eq!(b.cursor, b.text().len(), "after `e\u{301}`, not inside it");
        assert!(b.delete_left());
        assert_eq!(b.text(), "caf");
    }

    #[test]
    fn delete_and_crlf_joins() {
        // Removing the line break joins `a` with the mark after it.
        let mut b = LineBuf::new("a\n\u{301}", 2);
        assert!(b.delete_left());
        assert_eq!((b.text(), b.cursor), ("a\u{301}", "a\u{301}".len()));
        // `\r` typed before `\n` forms one `\r\n` cluster.
        let mut b = LineBuf::new("a\nb", 1);
        b.insert('\r');
        assert_eq!(b.cursor, 3);
    }

    #[test]
    fn edit_invariants() {
        let s = "aé 👍\nx_y, z\n\n你好e\u{301}\n\u{301}";
        // Every valid starting cursor (a grapheme boundary).
        let valid = |&i: &usize| s.is_char_boundary(i) && grapheme_end(s, i) == i;
        for cur in (0..=s.len()).filter(valid) {
            for op in 0..12 {
                checks::edit_invariants(s, cur, op);
            }
        }
    }

    #[test]
    fn unchanged_rows_accumulate_across_edits() {
        let mut b = LineBuf::new("r0\nr1\nr2\nr3\nr4", 0);
        b.take_unchanged();
        b.cursor = 4; // in r1
        b.insert('x');
        b.cursor = 11; // in r3 (after the insert)
        b.insert('\n');
        let u = b.take_unchanged();
        assert_eq!((u.head, u.tail), (1, 1), "r0 and r4 untouched");
    }

    #[test]
    fn completion_replace() {
        let mut b = LineBuf::default();
        b.set("git ch tail");
        b.cursor = 6;
        b.replace_before_cursor(4, "checkout");
        assert_eq!(b.text(), "git checkout tail");
        assert_eq!(b.cursor, 12);
    }

    #[test]
    fn rows_and_page_motion() {
        let mut b = LineBuf::new("a\nb\nc\nd\ne", 0);
        b.move_rows(3, Dir::Down);
        assert_eq!(b.cursor_row(), 3);
        b.move_rows(2, Dir::Up);
        assert_eq!(b.cursor_row(), 1);
        b.move_rows(10, Dir::Up);
        assert_eq!(b.cursor_row(), 0);
    }
}

#[cfg(kani)]
mod verify {
    use super::{LineBuf, checks, shell_continuation};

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
        assert_eq!(shell_continuation(&s), n % 2 == 1, "parity of {n}");
    }

    /// Nondeterministic ASCII text of up to 4 bytes over `a _ ␠ \n \r`.
    /// ASCII keeps the grapheme fast paths (no Unicode tables), so proofs stay tractable.
    fn any_text(bytes: &mut [u8; 4]) -> (&str, usize) {
        const ALPHABET: [u8; 5] = [b'a', b'_', b' ', b'\n', b'\r'];
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        for b in bytes.iter_mut().take(len) {
            let i: usize = kani::any();
            kani::assume(i < ALPHABET.len());
            *b = ALPHABET[i];
        }
        let cursor: usize = kani::any();
        kani::assume(cursor <= len);
        // `\r\n` is one grapheme: never start between the pair.
        kani::assume(
            !(cursor > 0 && cursor < len && bytes[cursor - 1] == b'\r' && bytes[cursor] == b'\n'),
        );
        let text = core::str::from_utf8(&bytes[..len]).expect("ASCII is UTF-8");
        (text, cursor)
    }

    /// One nondeterministic edit: cursor stays valid, unchanged rows are exact.
    #[kani::proof]
    #[kani::unwind(6)]
    fn one_edit_invariants() {
        let mut bytes = [0u8; 4];
        let (text, cursor) = any_text(&mut bytes);
        checks::edit_invariants(text, cursor, kani::any());
    }

    /// Two nondeterministic edits in a row keep the cursor valid.
    #[kani::proof]
    #[kani::unwind(6)]
    fn two_edits_keep_cursor_valid() {
        let mut bytes = [0u8; 4];
        let (text, cursor) = any_text(&mut bytes);
        let mut b = LineBuf::new(text, cursor);
        checks::apply(&mut b, kani::any());
        checks::apply(&mut b, kani::any());
        assert!(b.text().is_char_boundary(b.cursor), "cursor splits a char");
    }
}
