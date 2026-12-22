//! Editable text, cursor and atomic tokens (the reference's `LineBuf`).
//!
//! Every text edit goes through one `splice`, which records the rows it may
//! have touched (for the painter's layout cache), bumps [`Buffer::rev`], and
//! keeps tokens in step: those before the edit stay, those after shift, those
//! it cuts into (or whose edge it joins into a cluster) become plain text.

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

/// One recorded text replacement (for undo): `removed` at `at` became `inserted`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Splice {
    pub(crate) at: usize,
    pub(crate) removed: String,
    pub(crate) inserted: String,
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
    /// Splices since the last [`Buffer::take_journal`], when recording.
    journal: Option<Vec<Splice>>,
}

fn has_cr(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r')
}

/// `s` with `\r\n` and lone `\r` as `\n`: the buffer's only line break.
pub(crate) fn one_break(s: &str) -> std::borrow::Cow<'_, str> {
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

/// `text[range] = with`.
fn replace_text(text: &mut String, range: Range<usize>, with: &str) {
    text.replace_range(range, with);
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

    /// Tokens starting in `range` (typically a row), in order.
    pub fn tokens_in(&self, range: Range<usize>) -> &[Token] {
        let lo = self.tokens.partition_point(|t| t.range.start < range.start);
        let hi = self
            .tokens
            .partition_point(|t| t.range.start < range.end)
            .max(lo);
        &self.tokens[lo..hi]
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

    fn snap_start(&self, pos: usize) -> usize {
        self.inside(pos).map_or(pos, |t| t.range.start)
    }

    fn snap_end(&self, pos: usize) -> usize {
        self.inside(pos).map_or(pos, |t| t.range.end)
    }

    /// 0-based row (`\n`-separated) of the cursor.
    pub fn cursor_row(&self) -> usize {
        count_nl(&self.text.as_bytes()[..self.cursor])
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
    /// any token: to the nearer edge (ties to the start). Returns whether it moved.
    pub fn set_cursor(&mut self, pos: usize) -> bool {
        let pos = seg::grapheme_start(&self.text, pos.min(self.text.len()));
        let to = match self.inside(pos) {
            Some(t) if pos - t.range.start > t.range.end - pos => t.range.end,
            Some(t) => t.range.start,
            None => pos,
        };
        core::mem::replace(&mut self.cursor, to) != to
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
        self.touch(range.clone());
        self.bump();
        let at = self.tokens.partition_point(|t| t.range.start < range.start);
        self.tokens.insert(at, Token { range, label });
        // The cursor may now be strictly inside it.
        self.cursor = self.snap_end(self.cursor);
        true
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
        self.touch(range.clone());
        self.bump();
        if let Some(j) = &mut self.journal {
            j.push(Splice {
                at: range.start,
                removed: self.text[range.clone()].to_owned(),
                inserted: with.to_string(),
            });
        }
        let grow = with.len();
        self.tokens
            .retain_mut(|t| match shift_range(&t.range, &range, grow) {
                Some(r) => {
                    t.range = r;
                    true
                }
                None => false,
            });
        replace_text(&mut self.text, range.clone(), &with);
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
        }
        true
    }

    /// Replace everything (history recall): tokens cleared, cursor at the end.
    pub fn set(&mut self, s: &str) {
        self.splice(0..self.text.len(), s);
        self.cursor = self.text.len();
    }

    /// Move the text out, leaving an empty buffer (a new line starts).
    pub fn take(&mut self) -> String {
        if !self.text.is_empty() || !self.tokens.is_empty() {
            self.bump();
        }
        self.cursor = 0;
        self.tokens.clear();
        self.unchanged = Unchanged::NONE;
        if let Some(j) = &mut self.journal {
            j.clear();
        }
        core::mem::take(&mut self.text)
    }

    fn move_to(&mut self, to: usize) -> bool {
        core::mem::replace(&mut self.cursor, to) != to
    }

    /// One grapheme (or token) left. Returns whether the cursor moved.
    pub fn move_left(&mut self) -> bool {
        let to = self.snap_start(seg::prev_boundary(&self.text, self.cursor));
        self.move_to(to)
    }

    /// One grapheme (or token) right.
    pub fn move_right(&mut self) -> bool {
        let to = self.snap_end(seg::next_boundary(&self.text, self.cursor));
        self.move_to(to)
    }

    /// To the start of the previous word.
    pub fn move_word_left(&mut self) -> bool {
        let to = self.snap_start(prev_word(&self.text, self.cursor));
        self.move_to(to)
    }

    /// To the end of the next word.
    pub fn move_word_right(&mut self) -> bool {
        let to = self.snap_end(next_word(&self.text, self.cursor));
        self.move_to(to)
    }

    /// To the start of the current row.
    pub fn move_line_start(&mut self) -> bool {
        self.move_to(line_start(&self.text, self.cursor))
    }

    /// To the end of the current row.
    pub fn move_line_end(&mut self) -> bool {
        self.move_to(line_end(&self.text, self.cursor))
    }

    /// To the start of the buffer.
    pub fn move_buf_start(&mut self) -> bool {
        self.move_to(0)
    }

    /// To the end of the buffer.
    pub fn move_buf_end(&mut self) -> bool {
        self.move_to(self.text.len())
    }

    /// Remove `start..end`; the removed text, or `None` when empty.
    fn delete(&mut self, start: usize, end: usize) -> Option<String> {
        if start >= end {
            return None;
        }
        let removed = self.text[start..end].to_owned();
        self.splice(start..end, "");
        Some(removed)
    }

    /// Backspace. Right after a token it removes only the token (the text
    /// stays and becomes editable); else the previous grapheme. Returns
    /// whether anything changed.
    pub fn delete_left(&mut self) -> bool {
        if let Some(i) = self.token_ending_at(self.cursor) {
            let t = self.tokens.remove(i);
            self.touch(t.range);
            self.bump();
            return true;
        }
        let start = seg::prev_boundary(&self.text, self.cursor);
        self.delete(start, self.cursor).is_some()
    }

    /// Delete forward; a token at the cursor goes as a whole.
    pub fn delete_right(&mut self) -> bool {
        let end = self.snap_end(seg::next_boundary(&self.text, self.cursor));
        self.delete(self.cursor, end).is_some()
    }

    /// Delete back to the start of the previous word; the removed text.
    pub fn delete_word_left(&mut self) -> Option<String> {
        let start = self.snap_start(prev_word(&self.text, self.cursor));
        self.delete(start, self.cursor)
    }

    /// Delete forward to the end of the next word; the removed text.
    pub fn delete_word_right(&mut self) -> Option<String> {
        let end = self.snap_end(next_word(&self.text, self.cursor));
        self.delete(self.cursor, end)
    }

    /// Delete back to the start of the row; the removed text.
    pub fn delete_to_line_start(&mut self) -> Option<String> {
        self.delete(line_start(&self.text, self.cursor), self.cursor)
    }

    /// Delete forward to the end of the row; the removed text.
    pub fn delete_to_line_end(&mut self) -> Option<String> {
        self.delete(self.cursor, line_end(&self.text, self.cursor))
    }

    /// Emacs `transpose-chars` on graphemes: swap the grapheme before the
    /// cursor with the one at it and move past both; at the end of a row,
    /// swap the two before the cursor. Refused (false) at the buffer start,
    /// with fewer than two graphemes, or when a token is involved.
    pub fn transpose(&mut self) -> bool {
        let (c, len) = (self.cursor, self.text.len());
        if c == 0 {
            return false;
        }
        let (a, mid, b) = if c == len || self.text.as_bytes()[c] == b'\n' {
            let mid = seg::prev_boundary(&self.text, c);
            if mid == 0 {
                return false;
            }
            (seg::prev_boundary(&self.text, mid), mid, c)
        } else {
            (
                seg::prev_boundary(&self.text, c),
                c,
                seg::next_boundary(&self.text, c),
            )
        };
        let i = self.tokens.partition_point(|t| t.range.end <= a);
        if self.tokens.get(i).is_some_and(|t| t.range.start < b) {
            return false;
        }
        let mut swapped = String::with_capacity(b - a);
        swapped.push_str(&self.text[mid..b]);
        swapped.push_str(&self.text[a..mid]);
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

    /// Start (or stop) recording splices for undo.
    pub(crate) fn set_journal(&mut self, on: bool) {
        self.journal = on.then(Vec::new);
    }

    /// Splices since the last call (empty when not recording).
    pub(crate) fn take_journal(&mut self) -> Vec<Splice> {
        self.journal.as_mut().map_or_default(core::mem::take)
    }

    /// No recorded splices are waiting.
    pub(crate) fn journal_is_empty(&self) -> bool {
        self.journal.as_ref().is_none_or(Vec::is_empty)
    }

    /// Replay `splices` backwards (undo) or forwards (redo), then set the
    /// tokens (when `tokens` is given) and the cursor. The caller guarantees
    /// the buffer is in the state the splices lead from.
    pub(crate) fn rewind(
        &mut self,
        splices: &[Splice],
        forward: bool,
        tokens: Option<&[Token]>,
        cursor: usize,
    ) {
        if tokens.is_some() {
            self.touch_tokens();
        }
        let mut apply = |s: &Splice| {
            let (old, new) = if forward {
                (&s.removed, &s.inserted)
            } else {
                (&s.inserted, &s.removed)
            };
            let range = s.at..s.at + old.len();
            self.touch(range.clone());
            replace_text(&mut self.text, range, new);
        };
        if forward {
            splices.iter().for_each(&mut apply);
        } else {
            splices.iter().rev().for_each(&mut apply);
        }
        if let Some(t) = tokens {
            self.tokens.clear();
            self.tokens.extend_from_slice(t);
            self.touch_tokens();
        }
        self.cursor = cursor.min(self.text.len());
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
        if let Some(j) = &self.journal {
            for s in j {
                ck!(!has_cr(&s.inserted), "journal holds \\r");
            }
        }
    }
}
