//! Editable text, cursor and atomic tokens (the reference's `LineBuf`).
//!
//! Every text edit goes through one `splice`, which records the rows it may
//! have touched (for the painter's layout cache), bumps [`Buffer::rev`], and
//! keeps tokens in step: those before the edit stay, those after shift, those
//! it cuts into (or whose edge it joins into a cluster) become plain text.

use alloc::borrow::ToOwned as _;
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

use crate::seg;

/// Buffer rows whose text is unchanged since the painter last took this: the
/// first `head` rows and the last `tail` rows. Rows in between are re-measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unchanged {
    /// Rows unchanged at the top.
    pub head: usize,
    /// Rows unchanged at the bottom.
    pub tail: usize,
}

impl Unchanged {
    /// Nothing edited since the last take.
    pub const ALL: Self = Self {
        head: usize::MAX,
        tail: usize::MAX,
    };
    /// Re-measure every row (the state of a fresh buffer).
    pub const NONE: Self = Self { head: 0, tail: 0 };
}

/// An atomic run of the text painted as its label: an accepted mention shows
/// `@main.rs` while the text keeps `@src/deep/main.rs`. Never empty, never
/// contains a line break, both edges are grapheme boundaries, and the cursor
/// is never strictly inside one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub(crate) range: Range<usize>,
    pub(crate) label: String,
}

impl Token {
    /// Byte range of the token in the text.
    pub fn range(&self) -> Range<usize> {
        self.range.clone()
    }
    /// What the painter shows instead of the text.
    pub fn label(&self) -> &str {
        &self.label
    }
}

/// What is not the rest of the text, on one side of a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Side {
    /// What the change replaces, or replaces it with.
    pub(crate) text: String,
    /// All of them.
    pub(crate) tokens: Vec<Token>,
    pub(crate) cursor: usize,
}

/// The latest change, for undo: `was.text` at `at` became `inserted`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub(crate) at: usize,
    pub(crate) was: Side,
    pub(crate) inserted: String,
}

/// Where the cursor goes, or how far from it a deletion reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "a keymap may name any")]
pub enum Motion {
    /// One grapheme (or token) left.
    Left,
    /// One right.
    Right,
    /// To the start of the previous word.
    WordLeft,
    /// To the end of the next word.
    WordRight,
    /// To the start of the row.
    LineStart,
    /// To the end of the row.
    LineEnd,
    /// To the start of the buffer.
    BufStart,
    /// To the end of the buffer.
    BufEnd,
}

/// Editable (multi-line) text plus cursor and atomic tokens.
#[derive(Clone, Debug, Default)]
pub struct Buffer {
    /// Line breaks are `\n` only: a `\r` never gets in.
    text: String,
    /// Byte offset; a grapheme boundary outside every token.
    cursor: usize,
    /// Starts as "nothing unchanged": the first layout measures every row.
    unchanged: Unchanged,
    /// Bumped by every text or token change.
    rev: u64,
    /// Sorted, disjoint.
    tokens: Vec<Token>,
    /// The change since the last [`Buffer::take_change`].
    change: Option<Change>,
}

fn has_cr(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r')
}

/// `s` with `\r\n` and lone `\r` as `\n`: the buffer's only line break.
pub(crate) fn one_break(s: &str) -> alloc::borrow::Cow<'_, str> {
    if !has_cr(s) {
        return s.into();
    }
    // `\r` is ASCII, so every byte position next to one is a char boundary:
    // copy the runs between them (no char decoding).
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let (mut from, mut i) = (0, 0);
    while i < b.len() {
        if b[i] == b'\r' {
            out.push_str(&s[from..i]);
            out.push('\n');
            i += if b.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
            from = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&s[from..]);
    out.into()
}

/// Where a token at `t` goes when `edit` is replaced by `grow` bytes:
/// kept (wholly before), shifted (wholly after) or dropped (`None`: the edit
/// cuts into it, or an insertion lands strictly inside it).
pub(crate) fn shift_range(
    t: &Range<usize>,
    edit: &Range<usize>,
    grow: usize,
) -> Option<Range<usize>> {
    if t.end <= edit.start {
        Some(t.clone())
    } else if t.start >= edit.end {
        let cut = edit.len();
        Some(t.start - cut + grow..t.end - cut + grow)
    } else {
        None
    }
}

/// Index of the token (of sorted, disjoint `tokens`) strictly containing `pos`.
pub(crate) fn inside_at(tokens: &[Token], pos: usize) -> Option<usize> {
    let i = tokens.partition_point(|t| t.range.end <= pos);
    tokens
        .get(i)
        .is_some_and(|t| t.range.start < pos)
        .then_some(i)
}

#[expect(
    clippy::naive_bytecount,
    reason = "vectorizes well; no extra dependency, Kani-friendly"
)]
pub(crate) fn count_nl(b: &[u8]) -> usize {
    b.iter().filter(|&&c| c == b'\n').count()
}

/// Shell idiom: an odd number of trailing `\` (an unescaped one) continues
/// the input on a new line instead of submitting it.
pub fn shell_continuation(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Start of the row containing `cur` (after the previous `\n`).
pub fn line_start(s: &str, cur: usize) -> usize {
    let cur = cur.min(s.len());
    s.as_bytes()[..cur]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1)
}

/// End of the row containing `cur` (before the next `\n`).
pub fn line_end(s: &str, cur: usize) -> usize {
    let cur = cur.min(s.len());
    s.as_bytes()[cur..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(s.len(), |i| cur + i)
}

/// Byte ranges of the rows of `s`, without their `\n` (always at least one).
pub fn row_ranges(s: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    s.split('\n').scan(0, |start, row| {
        let r = *start..*start + row.len();
        *start = r.end + 1;
        Some(r)
    })
}

fn char_before(s: &str, cur: usize) -> Option<char> {
    s[..cur].chars().next_back()
}

fn char_at(s: &str, cur: usize) -> Option<char> {
    s[cur..].chars().next()
}

/// Back from `cur` over graphemes whose last char is (`word`) / is not a word char.
fn back_over(s: &str, mut cur: usize, word: bool) -> usize {
    while char_before(s, cur).is_some_and(|c| seg::is_word(c) == word) {
        cur = seg::prev_boundary(s, cur);
    }
    cur
}

/// On from `cur` over graphemes whose first char is (`word`) / is not a word char.
fn on_over(s: &str, mut cur: usize, word: bool) -> usize {
    while char_at(s, cur).is_some_and(|c| seg::is_word(c) == word) {
        cur = seg::next_boundary(s, cur);
    }
    cur
}

/// Start of the previous word: back over non-word graphemes, then word ones.
pub fn prev_word(s: &str, cur: usize) -> usize {
    back_over(s, back_over(s, cur, false), true)
}

/// End of the next word: forward over non-word graphemes, then word ones.
pub fn next_word(s: &str, cur: usize) -> usize {
    on_over(s, on_over(s, cur, false), true)
}

impl Buffer {
    /// An empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// A buffer holding `text` (line ends normalized), cursor at the end.
    pub fn with_text(text: &str) -> Self {
        let text = one_break(text).into_owned();
        Self {
            cursor: text.len(),
            text,
            ..Self::default()
        }
    }

    /// The text (`\n` line breaks only).
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Cursor byte offset.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Changes exactly when the text or the tokens change (not on cursor motion).
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// All tokens, sorted by position.
    pub fn tokens(&self) -> &[Token] {
        &self.tokens
    }

    /// A token ends exactly at `pos`.
    pub fn token_ends_at(&self, pos: usize) -> bool {
        self.token_ending_at(pos).is_some()
    }

    fn token_ending_at(&self, pos: usize) -> Option<usize> {
        let i = self.tokens.partition_point(|t| t.range.end < pos);
        (self.tokens.get(i)?.range.end == pos).then_some(i)
    }

    /// The token strictly containing `pos`.
    fn inside(&self, pos: usize) -> Option<&Token> {
        inside_at(&self.tokens, pos).map(|i| &self.tokens[i])
    }

    /// Some token overlaps `range` (for an empty range: strictly contains it).
    /// Exactly the tokens a splice of `range` drops.
    fn overlaps(&self, range: &Range<usize>) -> bool {
        let i = self.tokens.partition_point(|t| t.range.end <= range.start);
        self.tokens
            .get(i)
            .is_some_and(|t| t.range.start < range.end)
    }

    /// `pos` is a grapheme boundary of the text (0 and `len` included).
    pub fn is_boundary(&self, pos: usize) -> bool {
        pos <= self.text.len() && seg::is_boundary(&self.text, pos)
    }

    /// An edit may start or end at `pos`: a grapheme boundary outside any token.
    pub fn is_edit_point(&self, pos: usize) -> bool {
        self.is_boundary(pos) && self.inside(pos).is_none()
    }

    fn snap_end(&self, pos: usize) -> usize {
        self.inside(pos).map_or(pos, |t| t.range.end)
    }

    /// Rows unchanged since the previous call (the painter's layout cache
    /// key); resets to [`Unchanged::ALL`].
    pub fn take_unchanged(&mut self) -> Unchanged {
        core::mem::replace(&mut self.unchanged, Unchanged::ALL)
    }

    /// Rows unchanged since the last [`take_unchanged`](Self::take_unchanged), without resetting.
    pub fn unchanged(&self) -> Unchanged {
        self.unchanged
    }

    /// Record that rows overlapping `range` (of the current text) change.
    fn touch(&mut self, range: Range<usize>) {
        let b = self.text.as_bytes();
        if self.unchanged.head > 0 {
            self.unchanged.head = self.unchanged.head.min(count_nl(&b[..range.start]));
        }
        if self.unchanged.tail > 0 {
            self.unchanged.tail = self.unchanged.tail.min(count_nl(&b[range.end..]));
        }
    }

    fn bump(&mut self) {
        self.rev = self.rev.wrapping_add(1);
    }

    /// Move the cursor to `pos` (clamped to a grapheme boundary), outside
    /// any token: to the nearer edge (ties to the start).
    pub fn set_cursor(&mut self, pos: usize) {
        let pos = seg::grapheme_start(&self.text, pos.min(self.text.len()));
        self.cursor = match self.inside(pos) {
            Some(t) if pos - t.range.start > t.range.end - pos => t.range.end,
            Some(t) => t.range.start,
            None => pos,
        };
    }

    /// Paint `range` as `label`. Refused (returns false) unless non-empty,
    /// in bounds, on grapheme boundaries, without `\n`, overlapping no token.
    pub fn add_token(&mut self, range: Range<usize>, label: String) -> bool {
        let ok = range.start < range.end
            && range.end <= self.text.len()
            && self.is_boundary(range.start)
            && self.is_boundary(range.end)
            && !self.text.as_bytes()[range.clone()].contains(&b'\n')
            && !self.overlaps(&range);
        if !ok {
            return false;
        }
        self.note(range.start..range.start, "");
        self.touch(range.clone());
        self.bump();
        let at = self.tokens.partition_point(|t| t.range.start < range.start);
        self.tokens.insert(at, Token { range, label });
        // The cursor may now be strictly inside it.
        self.cursor = self.snap_end(self.cursor);
        true
    }

    /// Before `range` becomes `with`, or the tokens change next to it: keep
    /// what undoes that. (Of one operation only the first is noted, as a
    /// token is made of what was just inserted.)
    fn note(&mut self, range: Range<usize>, with: &str) {
        if self.change.is_none() {
            self.change = Some(Change {
                at: range.start,
                was: Side {
                    text: self.text[range].to_owned(),
                    tokens: self.tokens.clone(),
                    cursor: self.cursor,
                },
                inserted: with.to_owned(),
            });
        }
    }

    /// Replace `range` with `with`. The cursor lands after `with` (moved on
    /// to the end of the grapheme when the edit joined clusters at its edge).
    fn splice(&mut self, range: Range<usize>, with: &str) {
        let with = one_break(with);
        let end = range.start + with.len();
        if self.text[range.clone()] == *with && !self.overlaps(&range) {
            self.cursor = self.snap_end(seg::grapheme_end(&self.text, end));
            return;
        }
        self.note(range.clone(), &with);
        self.touch(range.clone());
        self.bump();
        let grow = with.len();
        self.tokens
            .retain_mut(|t| match shift_range(&t.range, &range, grow) {
                Some(r) => {
                    t.range = r;
                    true
                }
                None => false,
            });
        self.text.replace_range(range.clone(), &with);
        // A token edge the edit joined into a cluster is no edge any more.
        let edges = [range.start, end];
        let text = &self.text;
        self.tokens.retain(|t| {
            [t.range.start, t.range.end]
                .iter()
                .all(|e| !edges.contains(e) || seg::is_boundary(text, *e))
        });
        self.cursor = self.snap_end(seg::grapheme_end(&self.text, end));
    }

    /// Insert one character at the cursor (`\r` becomes `\n`).
    pub fn insert(&mut self, ch: char) {
        self.insert_str(ch.encode_utf8(&mut [0; 4]));
    }

    /// Insert text at the cursor (line ends normalized).
    pub fn insert_str(&mut self, s: &str) {
        self.splice(self.cursor..self.cursor, s);
    }

    /// Completion replace: `range` (both ends edit points) becomes `with`,
    /// the cursor lands after it, and with `token` set the inserted text
    /// minus trailing whitespace becomes an atomic token with that label.
    /// Returns false (nothing changed) when the range is unusable.
    pub fn replace(&mut self, range: Range<usize>, with: &str, token: Option<String>) -> bool {
        if range.start > range.end
            || !self.is_edit_point(range.start)
            || !self.is_edit_point(range.end)
        {
            return false;
        }
        let start = range.start;
        let with = one_break(with);
        // Re-inserting the same text (and token) changes nothing: keep `rev`.
        let same = (self.text[range.clone()] == *with).then(|| (self.rev, self.tokens.clone()));
        self.splice(range, &with);
        if let Some(label) = token {
            self.add_token(start..start + with.trim_end().len(), label);
        }
        if let Some((rev, tokens)) = same
            && tokens == self.tokens
        {
            self.rev = rev;
            self.change = None;
        }
        true
    }

    /// Replace everything (history recall): tokens cleared, cursor at the end.
    pub fn set(&mut self, s: &str) {
        self.splice(0..self.text.len(), s);
        self.cursor = self.text.len();
    }

    /// Empty again (a new line starts).
    pub fn clear(&mut self) {
        let changed = !self.text.is_empty() || !self.tokens.is_empty();
        *self = Self {
            rev: self.rev + u64::from(changed),
            ..Self::default()
        };
    }

    /// Where `motion` ends: outside of any token.
    fn target(&self, motion: Motion) -> usize {
        let (s, at) = (&*self.text, self.cursor);
        let to = match motion {
            Motion::Left => seg::prev_boundary(s, at),
            Motion::Right => seg::next_boundary(s, at),
            Motion::WordLeft => prev_word(s, at),
            Motion::WordRight => next_word(s, at),
            Motion::LineStart => line_start(s, at),
            Motion::LineEnd => line_end(s, at),
            Motion::BufStart => 0,
            Motion::BufEnd => s.len(),
        };
        match self.inside(to) {
            Some(t) if to < at => t.range.start,
            Some(t) => t.range.end,
            None => to,
        }
    }

    /// Move the cursor.
    pub fn go(&mut self, motion: Motion) {
        self.cursor = self.target(motion);
    }

    /// Delete from the cursor to where `motion` ends (a token there goes as a
    /// whole); the removed text, if there is any.
    pub fn delete(&mut self, motion: Motion) -> Option<String> {
        let to = self.target(motion);
        let range = to.min(self.cursor)..to.max(self.cursor);
        let removed = self.text[range.clone()].to_owned();
        self.splice(range, "");
        (!removed.is_empty()).then_some(removed)
    }

    /// Backspace. Right after a token it removes only the token (the text
    /// stays and becomes editable); else the previous grapheme.
    pub fn delete_left(&mut self) {
        let Some(i) = self.token_ending_at(self.cursor) else {
            self.delete(Motion::Left);
            return;
        };
        self.note(self.cursor..self.cursor, "");
        let t = self.tokens.remove(i);
        self.touch(t.range);
        self.bump();
    }

    /// Emacs `transpose-chars` on graphemes: swap the grapheme before the
    /// cursor with the one at it and move past both; at the end of a row,
    /// swap the two before the cursor. Refused (false) at the buffer start,
    /// with fewer than two graphemes, or when a token is involved.
    pub fn transpose(&mut self) -> bool {
        let (c, len) = (self.cursor, self.text.len());
        let end = c == len || self.text.as_bytes()[c] == b'\n';
        let (mid, b) = if end {
            (seg::prev_boundary(&self.text, c), c)
        } else {
            (c, seg::next_boundary(&self.text, c))
        };
        if mid == 0 {
            return false;
        }
        let a = seg::prev_boundary(&self.text, mid);
        if self.overlaps(&(a..b)) {
            return false;
        }
        let swapped = [&self.text[mid..b], &self.text[a..mid]].concat();
        self.splice(a..b, &swapped);
        true
    }

    /// Enter on a trailing unescaped `\`: the backslash becomes a line break.
    pub fn take_shell_continuation(&mut self) -> bool {
        if !shell_continuation(&self.text) {
            return false;
        }
        let len = self.text.len();
        self.splice(len - 1..len, "\n");
        true
    }

    // ── undo support ───────────────────────────────────────────────────────

    /// The change since the last call. One operation makes one at most.
    pub(crate) fn take_change(&mut self) -> Option<Change> {
        self.change.take()
    }

    /// Undo or redo: what differs at `at` is `from`, and becomes `to`.
    pub(crate) fn turn(&mut self, at: usize, from: &Side, to: &Side) {
        self.touch_tokens();
        let range = at..at + from.text.len();
        self.touch(range.clone());
        self.text.replace_range(range, &to.text);
        self.tokens.clone_from(&to.tokens);
        self.touch_tokens();
        self.cursor = to.cursor;
        self.bump();
    }

    /// Mark the rows spanned by the tokens as changed.
    fn touch_tokens(&mut self) {
        if let (Some(f), Some(l)) = (self.tokens.first(), self.tokens.last()) {
            let span = f.range.start..l.range.end;
            self.touch(span);
        }
    }

    /// Assert every structural invariant (§8: 9–12).
    ///
    /// # Panics
    /// When an invariant is broken (a bug).
    pub fn check(&self) {
        let (t, c) = (&self.text, self.cursor);
        ck!(!has_cr(t), "text contains \\r: {t:?}");
        ck!(c <= t.len(), "cursor {c} past end {}", t.len());
        ck!(t.is_char_boundary(c), "cursor {c} splits a char in {t:?}");
        ck!(
            seg::is_boundary(t, c),
            "cursor {c} splits a grapheme in {t:?}"
        );
        ck!(
            self.inside(c).is_none(),
            "cursor {c} inside a token {:?}",
            self.tokens
        );
        let mut prev_end = 0;
        for tok in &self.tokens {
            let r = &tok.range;
            ck!(r.start < r.end, "empty token {r:?}");
            ck!(r.end <= t.len(), "token {r:?} past end");
            ck!(
                r.start >= prev_end,
                "tokens unsorted or overlapping: {:?}",
                self.tokens
            );
            ck!(
                seg::is_boundary(t, r.start) && seg::is_boundary(t, r.end),
                "token {r:?} edge splits a grapheme in {t:?}"
            );
            ck!(
                !t.as_bytes()[r.clone()].contains(&b'\n'),
                "token {r:?} spans a line break"
            );
            prev_end = r.end;
        }
    }
}
