//! UTF-8 / grapheme-safe cursor motion and deletes on a (possibly multiline) buffer.

use std::borrow::Cow;
use std::ops::Range;

use memchr::{memchr, memchr_iter, memrchr};

use super::display::{grapheme_end, next_grapheme, prev_grapheme};
use super::vt::normalize_newlines;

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

/// An atomic run of the text painted as `label`: an accepted `@` mention shows
/// `@main.rs` while the text keeps `@src/deep/main.rs`. Never contains a line
/// break; both edges are grapheme boundaries; the cursor is never inside one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) range: Range<usize>,
    pub(crate) label: String,
}

/// Editable text plus cursor. Every text edit goes through [`LineBuf::splice`],
/// which records which rows it may have touched and keeps tokens in step: those
/// before the edit stay, those after shift, those it cuts into (or whose edge
/// it joins into a cluster) become plain text.
#[derive(Debug, Default)]
pub(crate) struct LineBuf {
    /// Line breaks are `\n` only: a `\r` never gets in (see [`one_break`]),
    /// so no row ends inside a `\r\n` cluster.
    text: String,
    /// Byte index; always a grapheme boundary.
    pub(crate) cursor: usize,
    /// Starts as "nothing unchanged": the first layout measures every row.
    unchanged: Unchanged,
    /// Bumped by every text or token change.
    rev: u64,
    /// Sorted, non-overlapping.
    tokens: Vec<Token>,
}

impl LineBuf {
    #[cfg(any(test, kani))]
    pub(crate) fn new(text: &str, cursor: usize) -> Self {
        Self {
            text: text.into(),
            cursor,
            unchanged: Unchanged::default(),
            rev: 0,
            tokens: Vec::new(),
        }
    }

    /// Changes whenever the text does (cursor motion leaves it alone).
    pub(crate) fn rev(&self) -> u64 {
        self.rev
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Tokens starting in `range` (a row), in order.
    pub(crate) fn tokens_in(&self, range: Range<usize>) -> &[Token] {
        let lo = self.tokens.partition_point(|t| t.range.start < range.start);
        let hi = self.tokens.partition_point(|t| t.range.start < range.end);
        &self.tokens[lo..hi]
    }

    /// Paint `range` (inside one row, on grapheme boundaries, not overlapping
    /// another token) as `label`. Ignored when the range is unusable.
    pub(crate) fn add_token(&mut self, range: Range<usize>, label: String) {
        let ok = range.start < range.end
            && range.end <= self.text.len()
            && self.is_boundary(range.start)
            && self.is_boundary(range.end)
            && !self.text[range.clone()].contains('\n')
            && !self
                .tokens
                .iter()
                .any(|t| t.range.start < range.end && range.start < t.range.end);
        if !ok {
            return;
        }
        self.touch(range.clone());
        let at = self.tokens.partition_point(|t| t.range.start < range.start);
        self.tokens.insert(at, Token { range, label });
    }

    /// `pos` is a grapheme boundary of the text.
    fn is_boundary(&self, pos: usize) -> bool {
        self.text.is_char_boundary(pos) && grapheme_end(&self.text, pos) == pos
    }

    /// An edit may start at `pos`: a grapheme boundary outside any token (a
    /// completion's replaced range must not cut into one).
    pub(crate) fn is_edit_point(&self, pos: usize) -> bool {
        pos <= self.text.len() && self.is_boundary(pos) && self.inside(pos).is_none()
    }

    /// A token ends exactly at `pos`.
    pub(crate) fn token_ends_at(&self, pos: usize) -> bool {
        self.tokens.iter().any(|t| t.range.end == pos)
    }

    /// The token strictly containing `pos`, if any.
    fn inside(&self, pos: usize) -> Option<&Token> {
        self.tokens
            .iter()
            .find(|t| t.range.start < pos && pos < t.range.end)
    }

    /// `pos` moved back out of any token, to its start.
    fn snap_start(&self, pos: usize) -> usize {
        self.inside(pos).map_or(pos, |t| t.range.start)
    }

    /// `pos` moved on out of any token, to its end.
    fn snap_end(&self, pos: usize) -> usize {
        self.inside(pos).map_or(pos, |t| t.range.end)
    }

    /// Record that rows overlapping `range` must be laid out again.
    fn touch(&mut self, range: Range<usize>) {
        let bytes = self.text.as_bytes();
        let head = memchr_iter(b'\n', &bytes[..range.start]).count();
        let tail = memchr_iter(b'\n', &bytes[range.end..]).count();
        self.unchanged.head = self.unchanged.head.min(head);
        self.unchanged.tail = self.unchanged.tail.min(tail);
        self.rev += 1;
    }

    /// Move the text out, leaving an empty buffer.
    pub(crate) fn take(&mut self) -> String {
        self.cursor = 0;
        self.tokens.clear();
        self.unchanged = Unchanged::default();
        self.rev += 1;
        std::mem::take(&mut self.text)
    }

    /// Rows unchanged since the previous call (the painter's layout cache key).
    pub(crate) fn take_unchanged(&mut self) -> Unchanged {
        std::mem::replace(&mut self.unchanged, Unchanged::ALL)
    }

    pub(crate) fn set(&mut self, s: &str) {
        self.text.clear();
        self.text.push_str(&one_break(s));
        self.tokens.clear();
        self.cursor = self.text.len();
        self.rev += 1;
        self.unchanged = Unchanged::default();
    }

    /// Replace `range` with `with`, narrowing the unchanged rows to those wholly
    /// before or after it. The cursor lands after `with`, moved on to the end
    /// of the grapheme when the edit joined clusters across its edges.
    fn splice(&mut self, range: Range<usize>, with: &str) {
        let with = one_break(with);
        self.touch(range.clone());
        let end = range.start + with.len();
        let (cut, grow) = (range.len(), with.len());
        self.tokens.retain_mut(|t| {
            if t.range.end <= range.start {
                true
            } else if t.range.start >= range.end {
                t.range = t.range.start - cut + grow..t.range.end - cut + grow;
                true
            } else {
                false
            }
        });
        self.text.replace_range(range.clone(), &with);
        // A token edge the edit joined into a cluster (a mark typed after
        // it) is no edge any more: that token becomes plain text.
        let edges = [range.start, end];
        let text = &self.text;
        self.tokens.retain(|t| {
            [t.range.start, t.range.end]
                .iter()
                .all(|e| !edges.contains(e) || grapheme_end(text, *e) == *e)
        });
        self.cursor = grapheme_end(&self.text, end);
        // A splice that joined a cluster across a token edge moves the cursor
        // past it: never leave it inside a token.
        self.cursor = self.snap_end(self.cursor);
    }

    pub(crate) fn insert(&mut self, ch: char) {
        self.insert_str(ch.encode_utf8(&mut [0; 4]));
    }

    pub(crate) fn insert_str(&mut self, s: &str) {
        self.splice(self.cursor..self.cursor, s);
    }

    /// Replace `text[start..cursor]` with `with` (completion); cursor lands after it.
    pub(crate) fn replace_before_cursor(&mut self, start: usize, with: &str) {
        let start = self.text.floor_char_boundary(start.min(self.cursor));
        self.splice(start..self.cursor, with);
    }

    pub(crate) fn move_left(&mut self) {
        let to = prev_grapheme(&self.text, self.cursor);
        self.cursor = self.snap_start(to);
    }

    pub(crate) fn move_right(&mut self) {
        let to = next_grapheme(&self.text, self.cursor);
        self.cursor = self.snap_end(to);
    }

    pub(crate) fn move_line_start(&mut self) {
        self.cursor = line_start(&self.text, self.cursor);
    }

    pub(crate) fn move_line_end(&mut self) {
        self.cursor = line_end(&self.text, self.cursor);
    }

    pub(crate) fn move_word_left(&mut self) {
        let to = prev_word(&self.text, self.cursor);
        self.cursor = self.snap_start(to);
    }

    pub(crate) fn move_word_right(&mut self) {
        let to = next_word(&self.text, self.cursor);
        self.cursor = self.snap_end(to);
    }

    /// Move the cursor to `pos` (a grapheme boundary), outside any token: to
    /// the nearer of its edges.
    pub(crate) fn set_cursor(&mut self, pos: usize) {
        self.cursor = match self.inside(pos) {
            Some(t) if pos - t.range.start > t.range.end - pos => t.range.end,
            Some(t) => t.range.start,
            None => pos,
        };
    }

    pub(crate) fn move_buf_start(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn move_buf_end(&mut self) {
        self.cursor = self.text.len();
    }

    /// 0-based row containing the cursor.
    #[inline]
    pub(crate) fn cursor_row(&self) -> usize {
        memchr_iter(b'\n', &self.text.as_bytes()[..self.cursor]).count()
    }

    /// Backspace. Right after a token it turns the token back into plain text
    /// (to edit it, which brings its suggestions back) instead of deleting.
    pub(crate) fn delete_left(&mut self) -> bool {
        if let Some(i) = self.tokens.iter().position(|t| t.range.end == self.cursor) {
            let t = self.tokens.remove(i);
            self.touch(t.range);
            return true;
        }
        let start = prev_grapheme(&self.text, self.cursor);
        self.delete(start, self.cursor)
    }

    /// Delete forward; a token at the cursor goes as a whole.
    pub(crate) fn delete_right(&mut self) -> bool {
        let end = next_grapheme(&self.text, self.cursor);
        self.delete(self.cursor, self.snap_end(end))
    }

    pub(crate) fn delete_word_left(&mut self) -> bool {
        let start = prev_word(&self.text, self.cursor);
        self.delete(self.snap_start(start), self.cursor)
    }

    pub(crate) fn delete_word_right(&mut self) -> bool {
        let end = next_word(&self.text, self.cursor);
        self.delete(self.cursor, self.snap_end(end))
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

/// `s` with `\r\n` and lone `\r` as `\n`: the buffer's only line break.
fn one_break(s: &str) -> Cow<'_, str> {
    if memchr(b'\r', s.as_bytes()).is_none() {
        return s.into();
    }
    // What pastes go through: valid UTF-8 in, so nothing is lossy.
    normalize_newlines(s.as_bytes()).into()
}

pub(crate) fn shell_continuation(s: &str) -> bool {
    let n = s.bytes().rev().take_while(|&b| b == b'\\').count();
    n % 2 == 1
}

/// Start of the row containing `cur`.
pub(crate) fn line_start(s: &str, cur: usize) -> usize {
    memrchr(b'\n', &s.as_bytes()[..cur]).map_or(0, |i| i + 1)
}

/// End (before the `\n`) of the row containing `cur`.
pub(crate) fn line_end(s: &str, cur: usize) -> usize {
    memchr(b'\n', &s.as_bytes()[cur..]).map_or(s.len(), |i| cur + i)
}

/// Byte ranges of the rows of `s` (without their `\n`).
pub(crate) fn row_ranges(s: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    s.split('\n').scan(0, |start, row| {
        let r = *start..*start + row.len();
        *start = r.end + 1;
        Some(r)
    })
}

/// Byte range of row `i` (without its `\n`); empty at the end past the last row.
pub(crate) fn row_range(s: &str, i: usize) -> Range<usize> {
    row_ranges(s).nth(i).unwrap_or(s.len()..s.len())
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

fn not_word(c: char) -> bool {
    !is_word(c)
}

/// Back from `cur` over the graphemes whose last character is `class`.
fn back_over(s: &str, mut cur: usize, class: fn(char) -> bool) -> usize {
    while char_before(s, cur).is_some_and(class) {
        cur = prev_grapheme(s, cur);
    }
    cur
}

/// On from `cur` over the graphemes whose first character is `class`.
fn on_over(s: &str, mut cur: usize, class: fn(char) -> bool) -> usize {
    while char_at(s, cur).is_some_and(class) {
        cur = next_grapheme(s, cur);
    }
    cur
}

fn prev_word(s: &str, cur: usize) -> usize {
    back_over(s, back_over(s, cur, not_word), is_word)
}

fn next_word(s: &str, cur: usize) -> usize {
    on_over(s, on_over(s, cur, not_word), is_word)
}

#[cfg(any(test, kani))]
mod checks {
    use super::{
        LineBuf, Unchanged, grapheme_end, next_word, prev_word, row_range, shell_continuation,
    };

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

    pub(super) fn rows_and_line_kill() {
        let mut b = LineBuf::new("ab\ncd", 3);
        assert_eq!(row_range(b.text(), 0), 0..2, "row 0");
        assert_eq!(row_range(b.text(), 1), 3..5, "row 1");
        assert_eq!(row_range(b.text(), 2), 5..5, "past the end");
        assert_eq!(b.cursor_row(), 1, "cursor on row 1");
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
            4 => b.move_line_start(),
            5 => b.move_line_end(),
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
    use super::{LineBuf, checks, grapheme_end};

    fn with_token(text: &str, cursor: usize, range: std::ops::Range<usize>) -> LineBuf {
        let mut b = LineBuf::new(text, cursor);
        b.add_token(range, "@y.rs".into());
        b
    }

    fn tokens(b: &LineBuf) -> Vec<(usize, usize)> {
        b.tokens_in(0..b.text().len() + 1)
            .iter()
            .map(|t| (t.range.start, t.range.end))
            .collect()
    }

    #[test]
    fn tokens_are_atomic_for_motion_and_delete() {
        // "a @x/y.rs b": the token is `@x/y.rs` (2..9).
        let mut b = with_token("a @x/y.rs b", 9, 2..9);
        b.move_left();
        assert_eq!(b.cursor, 2, "left jumps over the token");
        b.move_right();
        assert_eq!(b.cursor, 9, "right jumps over it");
        b.cursor = 2;
        assert!(b.delete_right(), "delete takes the whole token");
        assert_eq!((b.text(), b.cursor), ("a  b", 2));
        assert_eq!(tokens(&b).len(), 0);

        // Backspace right after a token turns it back into text.
        let mut b = with_token("a @x/y.rs b", 9, 2..9);
        assert!(b.delete_left());
        assert_eq!(b.text(), "a @x/y.rs b", "text unchanged");
        assert_eq!(tokens(&b).len(), 0, "now plain text");
        assert!(b.delete_left());
        assert_eq!(b.text(), "a @x/y.r b", "then edits as usual");

        // A word delete that reaches into a token removes all of it.
        let mut b = with_token("a @x/y.rs b", 10, 2..9);
        assert!(b.delete_word_left());
        assert_eq!((b.text(), b.cursor), ("a b", 2));
    }

    #[test]
    fn edits_shift_or_drop_tokens() {
        let mut b = with_token("a @x/y.rs b", 0, 2..9);
        b.insert_str("zz");
        assert_eq!(tokens(&b), [(4, 11)], "shifted by an insert before it");
        b.cursor = b.text().len();
        b.insert_str("!");
        assert_eq!(tokens(&b), [(4, 11)], "unmoved by an insert after it");
        assert!(b.delete_to_line_start());
        assert_eq!(tokens(&b).len(), 0, "dropped with the text it covered");
        let mut b = with_token("a @x/y.rs b", 0, 2..9);
        b.set("new");
        assert_eq!(tokens(&b).len(), 0, "history recall starts clean");
    }

    #[test]
    fn add_token_rejects_bad_ranges() {
        let mut b = LineBuf::new("ab\ncd é", 0);
        b.add_token(1..4, "x".into());
        b.add_token(3..3, "x".into());
        b.add_token(6..7, "x".into());
        b.add_token(3..9, "x".into());
        assert!(
            tokens(&b).is_empty(),
            "line break, empty, split char, past end"
        );
        b.add_token(3..5, "x".into());
        b.add_token(4..5, "y".into());
        assert_eq!(tokens(&b), [(3, 5)], "no overlap");
    }

    /// Every edit or motion, from every cursor position, on a buffer with
    /// tokens: the cursor stays outside tokens, and tokens stay sorted,
    /// disjoint, on char boundaries and within one row.
    #[test]
    fn token_invariants_hold_for_every_op() {
        let text = "x @a/b.rs y\n@c/d.rs z";
        for cur in [0, 1, 2, 9, 10, 11, 12, 19, 20, 21] {
            for op in 0..12 {
                let mut b = LineBuf::new(text, cur);
                b.add_token(2..9, "@b.rs".into());
                b.add_token(12..19, "@d.rs".into());
                checks::apply(&mut b, op);
                let t = tokens(&b);
                assert!(
                    b.inside(b.cursor).is_none(),
                    "op {op} from {cur}: cursor {} in a token",
                    b.cursor
                );
                assert!(t.windows(2).all(|w| w[0].1 <= w[1].0), "op {op}: {t:?}");
                for &(lo, hi) in &t {
                    let s = &b.text()[lo..hi];
                    assert!(
                        !s.contains('\n') && s.starts_with('@'),
                        "op {op} from {cur}: {s:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn word_hops() {
        checks::word_hops();
    }

    #[test]
    fn shell_cont_and_edits() {
        checks::shell_cont_parity();
        checks::take_continuation();
        checks::rows_and_line_kill();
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
    }

    /// A `\r` never gets into the text, so no row ends inside a `\r\n`
    /// cluster: inserted or recalled line ends become `\n`, and Ctrl+E
    /// stops where the row's text ends.
    #[test]
    fn carriage_returns_become_line_breaks() {
        let mut b = LineBuf::new("a\nb", 1);
        b.insert('\r');
        assert_eq!((b.text(), b.cursor), ("a\n\nb", 2));
        let mut b = LineBuf::default();
        b.insert_str("x\r\ny\rz");
        assert_eq!(b.text(), "x\ny\nz");
        b.set("p\r\nq");
        assert_eq!(b.text(), "p\nq");
        b.cursor = 0;
        b.move_line_end();
        assert_eq!(b.cursor, 1, "before the break, not inside a cluster");
        assert_eq!(grapheme_end(b.text(), b.cursor), b.cursor);
    }

    /// Token edges stay grapheme boundaries: a range splitting a cluster is
    /// refused, and a mark typed right after a token joins its last
    /// character, so the token turns back into text.
    #[test]
    fn token_edges_are_grapheme_boundaries() {
        let mut b = LineBuf::new("@ae\u{301}x", 0);
        b.add_token(0..3, "@a".into());
        assert!(tokens(&b).is_empty(), "inside `e\u{301}`");
        assert!(!b.is_edit_point(3), "nor may a completion start there");
        let mut b = with_token("@x/y.rs b", 7, 0..7);
        b.insert('\u{301}');
        assert!(tokens(&b).is_empty(), "joined: no longer a token");
        assert_eq!(b.cursor, "@x/y.rs\u{301}".len(), "after the joined cluster");
        let b = with_token("a @x/y.rs b", 0, 2..9);
        assert!(b.is_edit_point(2) && b.is_edit_point(9), "the edges");
        assert!(!b.is_edit_point(4), "inside");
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
