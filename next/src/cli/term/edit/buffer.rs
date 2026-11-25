//! The draft: text, a cursor, a selection and atoms.
//!
//! Atoms are indivisible: each stands in the text for one [`ATOM`] character and owns an
//! attachment (the k-th placeholder is the k-th atom). So motion, deletion and the cursor
//! treat an atom as one unit with no extra bookkeeping: a *unit* is a grapheme, a line
//! break or an atom, and the cursor always sits between units. Line breaks are `\n` only
//! (a `\r` never gets in), so no unit is a `\r\n` pair.
//!
//! A selection is the span between an anchor and the cursor, both unit boundaries, so it never
//! splits an atom or a grapheme. Any text change drops it; typing and deletion act on it first.

use std::borrow::Cow;
use std::ops::Range;

use super::{Attachment, graphemes};

/// Stands for an atom in the text. Never typed or pasted: input drops it.
pub(super) const ATOM: char = '\u{FFFC}';

/// How far back a backward step looks for a place to start segmenting.
const LOOK_BACK: usize = 256;

/// The character that opens a mention.
pub(super) const TRIGGER: char = '@';

/// An attachment in the draft, and the character that opened its mention.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Atom {
    pub(super) attachment: Attachment,
    pub(super) trigger: char,
}

impl Atom {
    /// The atom as text: `@path`, quoted when the path has whitespace.
    fn write_to(&self, out: &mut String) {
        let value = &*self.attachment.value;
        let quote = if value.contains(char::is_whitespace) {
            "\""
        } else {
            ""
        };
        out.push(self.trigger);
        out.push_str(quote);
        out.push_str(value);
        out.push_str(quote);
    }
}

/// One cursor step: what the layout draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unit<'a> {
    /// A grapheme cluster, never a line break.
    Text(&'a str),
    /// An atom.
    Atom(&'a Atom),
    /// A hard line break.
    Newline,
}

/// An open mention: the trigger, and the query typed after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mention<'a> {
    /// Byte offset of the trigger.
    pub(super) start: usize,
    /// The query (without the opening quote).
    pub(super) text: &'a str,
    /// Whether the query is quoted (`@"my dir/a b`), so it may hold spaces.
    pub(super) quoted: bool,
}

/// How a word motion sees a unit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Word,
    Atom,
    Other,
}

/// Editable text plus a cursor. Every text change goes through [`Buffer::replace`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Buffer {
    text: String,
    /// Byte offset, always between two units.
    cursor: usize,
    /// Where a selection started, a unit boundary; the selection runs to the cursor. Equal to
    /// the cursor, it selects nothing.
    anchor: Option<usize>,
    atoms: Vec<Atom>,
}

/// `s` with every line end as `\n` and without the atom character.
fn clean(s: &str) -> Cow<'_, str> {
    if !s.contains(['\r', ATOM]) {
        return s.into();
    }
    unix_lines(&s.split(ATOM).collect::<String>()).into()
}

/// `s` with every line end, `\r\n` or a lone `\r`, as `\n`.
pub(super) fn unix_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('\r') {
        out.push_str(&rest[..at]);
        out.push('\n');
        rest = &rest[at + 1..];
        rest = rest.strip_prefix('\n').unwrap_or(rest);
    }
    out.push_str(rest);
    out
}

impl Buffer {
    /// A buffer holding `text`, the cursor at its end.
    pub(super) fn from_text(text: &str) -> Self {
        let mut buf = Buffer::default();
        buf.insert(text);
        buf
    }

    /// The text, an atom as its placeholder.
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The selected byte range, if any.
    pub(super) fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor.filter(|&a| a != self.cursor)?;
        Some(anchor.min(self.cursor)..anchor.max(self.cursor))
    }

    /// Drops the selection, leaving the cursor where it is.
    pub(super) fn collapse(&mut self) {
        self.anchor = None;
    }

    /// The selection's fixed end: its anchor, or the cursor when nothing is selected.
    pub(super) fn fixed_end(&self) -> usize {
        self.anchor.unwrap_or(self.cursor)
    }

    /// Selects from `anchor`, a unit boundary, to the cursor.
    pub(super) fn select_from(&mut self, anchor: usize) {
        self.anchor = Some(anchor);
    }

    /// Puts the cursor at `pos`, a unit boundary.
    pub(super) fn set_cursor(&mut self, pos: usize) {
        self.cursor = self.snap(pos);
    }

    /// Iterates the units with their byte offsets. Each run of text between line breaks and
    /// atoms is segmented once, so a long line costs linear time.
    pub(super) fn units(&self) -> impl Iterator<Item = (usize, Unit<'_>)> {
        let (mut at, mut atoms) = (0, self.atoms.iter());
        self.text
            .split_inclusive(['\n', ATOM])
            .flat_map(move |piece| {
                let start = at;
                at += piece.len();
                let (body, stop) = match piece.chars().next_back() {
                    Some(c @ ('\n' | ATOM)) => (&piece[..piece.len() - c.len_utf8()], Some(c)),
                    _ => (piece, None),
                };
                let end = start + body.len();
                let stop = stop
                    .and_then(|c| match c {
                        ATOM => atoms.next().map(Unit::Atom),
                        _ => Some(Unit::Newline),
                    })
                    .map(|unit| (end, unit));
                let mut at = start;
                graphemes(body)
                    .map(move |g| {
                        let unit = (at, Unit::Text(g));
                        at += g.len();
                        unit
                    })
                    .chain(stop)
            })
    }

    /// The text with each atom as its mention, and the attachments in order; empties the buffer.
    pub(super) fn take(&mut self) -> (String, Vec<Attachment>) {
        let mut parts = self.text.split(ATOM);
        let mut text = parts.next().unwrap_or_default().to_owned();
        for (part, atom) in parts.zip(&self.atoms) {
            atom.write_to(&mut text);
            text.push_str(part);
        }
        let attachments = self.atoms.drain(..).map(|a| a.attachment).collect();
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
        (text, attachments)
    }

    /// Inserts `text` at the cursor, which lands after it, in place of the selection if there
    /// is one; `false` when nothing was left to insert.
    pub(super) fn insert(&mut self, text: &str) -> bool {
        let text = clean(text);
        let any = !text.is_empty();
        if any {
            let span = self.selection().unwrap_or(self.cursor..self.cursor);
            self.replace(span, &text, None);
        }
        any
    }

    /// Replaces `range` (unit boundaries) with `text`; the cursor lands after it.
    pub(super) fn splice(&mut self, range: Range<usize>, text: &str) {
        self.replace(range, &clean(text), None);
    }

    /// Replaces `range` with `atom` and a space after it; the cursor lands after the space.
    pub(super) fn attach(&mut self, range: Range<usize>, atom: Atom) {
        let mut mark = [0; 4];
        self.replace(range, ATOM.encode_utf8(&mut mark), Some(atom));
        if self.text[self.cursor..].starts_with(' ') {
            // Over the whole cluster: a mark may follow the space.
            self.cursor = self.next_unit(self.cursor);
        } else {
            self.insert(" ");
        }
    }

    /// Shell idiom: a trailing unescaped `\` turns Enter into a line break.
    pub(super) fn continue_line(&mut self) -> bool {
        let slashes = self.text.bytes().rev().take_while(|&b| b == b'\\').count();
        if slashes % 2 == 0 {
            return false;
        }
        let end = self.text.len();
        self.replace(end - 1..end, "\n", None);
        true
    }

    fn replace(&mut self, range: Range<usize>, with: &str, atom: Option<Atom>) {
        let first = self.text[..range.start].matches(ATOM).count();
        let gone = self.text[range.clone()].matches(ATOM).count();
        self.atoms.splice(first..first + gone, atom);
        self.text.replace_range(range.clone(), with);
        self.anchor = None;
        // A mark typed before a cluster joins it: the cursor goes after the joined cluster.
        self.cursor = self.snap(range.start + with.len());
    }

    fn delete(&mut self, range: Range<usize>) -> bool {
        let any = !range.is_empty();
        if any {
            self.replace(range, "", None);
        }
        any
    }

    pub(super) fn move_left(&mut self) {
        self.cursor = self.prev_unit(self.cursor);
    }

    pub(super) fn move_right(&mut self) {
        self.cursor = self.next_unit(self.cursor);
    }

    pub(super) fn move_word_left(&mut self) {
        self.cursor = self.prev_word(self.cursor);
    }

    pub(super) fn move_word_right(&mut self) {
        self.cursor = self.next_word(self.cursor);
    }

    pub(super) fn move_line_start(&mut self) {
        self.cursor = self.line_start();
    }

    pub(super) fn move_line_end(&mut self) {
        self.cursor = self.line_end();
    }

    pub(super) fn move_start(&mut self) {
        self.cursor = 0;
    }

    pub(super) fn move_end(&mut self) {
        self.cursor = self.text.len();
    }

    /// Deletes the selection, else the range `unit` finds from the cursor.
    fn cut(&mut self, unit: impl FnOnce(&Self) -> Range<usize>) -> bool {
        let range = self.selection().unwrap_or_else(|| unit(self));
        self.delete(range)
    }

    pub(super) fn delete_left(&mut self) -> bool {
        self.cut(|b| b.prev_unit(b.cursor)..b.cursor)
    }

    pub(super) fn delete_right(&mut self) -> bool {
        self.cut(|b| b.cursor..b.next_unit(b.cursor))
    }

    pub(super) fn delete_word_left(&mut self) -> bool {
        self.cut(|b| b.prev_word(b.cursor)..b.cursor)
    }

    pub(super) fn delete_word_right(&mut self) -> bool {
        self.cut(|b| b.cursor..b.next_word(b.cursor))
    }

    pub(super) fn delete_to_line_start(&mut self) -> bool {
        self.cut(|b| b.line_start()..b.cursor)
    }

    pub(super) fn delete_to_line_end(&mut self) -> bool {
        self.cut(|b| b.cursor..b.line_end())
    }

    /// The mention the cursor is in: where it starts, the query typed so far and whether it is
    /// quoted. `@path` runs to whitespace; `@"a b/c` (not yet closed) may hold spaces and
    /// `@`s. The `@` must start a word (`a@b` is not one); an atom ends one. None while a
    /// selection is active.
    pub(super) fn mention(&self) -> Option<Mention<'_>> {
        // A selection is not a typing context: no mention opens until it collapses.
        if self.selection().is_some() {
            return None;
        }
        let before = &self.text[..self.cursor];
        let breaks = |c: char| c.is_whitespace() || c == ATOM;
        let mut last = None;
        for (at, _) in before.match_indices(TRIGGER) {
            let opens_word = before[..at]
                .chars()
                .next_back()
                .is_none_or(|c| breaks(c) || matches!(c, '(' | '[' | '{' | '\''));
            if !opens_word {
                continue;
            }
            // The first open quote runs to the cursor, whatever it holds.
            if let Some(q) = before[at + TRIGGER.len_utf8()..].strip_prefix('"')
                && !q.contains(['"', '\n', ATOM])
            {
                return Some(Mention {
                    start: at,
                    text: q,
                    quoted: true,
                });
            }
            last = Some(at);
        }
        let start = last?;
        let text = &before[start + TRIGGER.len_utf8()..];
        (!text.starts_with('"') && !text.contains(breaks)).then_some(Mention {
            start,
            text,
            quoted: false,
        })
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    /// A unit boundary at or before `pos` to start segmenting from, found within a bounded
    /// look-back: between two ASCII bytes there is always one.
    fn anchor(&self, pos: usize) -> usize {
        let bytes = self.text.as_bytes();
        let lo = pos.saturating_sub(LOOK_BACK);
        (lo.max(1)..pos)
            .find(|&i| bytes[i - 1].is_ascii() && bytes[i].is_ascii())
            .unwrap_or_else(|| self.text.ceil_char_boundary(lo))
    }

    /// The unit boundary after the unit starting at `pos`.
    fn next_unit(&self, pos: usize) -> usize {
        let rest = &self.text[pos..];
        let Some(c) = rest.chars().next() else {
            return pos;
        };
        let cluster = graphemes(rest).next().unwrap_or(&rest[..c.len_utf8()]);
        // A cluster never spans a line break or an atom.
        let end = match c {
            '\n' | ATOM => c.len_utf8(),
            _ => cluster.find(['\n', ATOM]).unwrap_or(cluster.len()),
        };
        pos + end
    }

    /// The unit boundary before the unit ending at `pos`.
    fn prev_unit(&self, pos: usize) -> usize {
        let Some(c) = self.text[..pos].chars().next_back() else {
            return 0;
        };
        if c == '\n' || c == ATOM {
            return pos - c.len_utf8();
        }
        let cluster = graphemes(&self.text[self.anchor(pos)..pos]).last();
        let cluster = cluster.unwrap_or(&self.text[pos - c.len_utf8()..pos]);
        let after_break = cluster.rfind(['\n', ATOM]).map_or(0, |i| {
            i + cluster[i..].chars().next().map_or(1, char::len_utf8)
        });
        pos - cluster.len() + after_break
    }

    /// The first unit boundary at or after `pos`.
    fn snap(&self, pos: usize) -> usize {
        let mut at = self.anchor(pos);
        while at < pos {
            at = self.next_unit(at);
        }
        at
    }

    fn class(&self, unit_start: usize) -> Class {
        match self.text[unit_start..].chars().next() {
            Some(ATOM) => Class::Atom,
            Some(c) if c.is_alphanumeric() || c == '_' => Class::Word,
            _ => Class::Other,
        }
    }

    /// Back over separators, then over one word or one atom.
    fn prev_word(&self, mut pos: usize) -> usize {
        while pos > 0 && self.class(self.prev_unit(pos)) == Class::Other {
            pos = self.prev_unit(pos);
        }
        let Some(class @ (Class::Word | Class::Atom)) =
            (pos > 0).then(|| self.class(self.prev_unit(pos)))
        else {
            return pos;
        };
        while pos > 0 && self.class(self.prev_unit(pos)) == class {
            pos = self.prev_unit(pos);
            if class == Class::Atom {
                break;
            }
        }
        pos
    }

    /// On over separators, then over one word or one atom.
    fn next_word(&self, mut pos: usize) -> usize {
        while pos < self.text.len() && self.class(pos) == Class::Other {
            pos = self.next_unit(pos);
        }
        let class = self.class(pos);
        while pos < self.text.len() && class != Class::Other && self.class(pos) == class {
            pos = self.next_unit(pos);
            if class == Class::Atom {
                break;
            }
        }
        pos
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(text: &str, cursor: usize) -> Buffer {
        let mut b = Buffer::from_text(text);
        b.cursor = cursor;
        b
    }

    fn atom(value: &str, display: &str) -> Atom {
        Atom {
            attachment: Attachment {
                id: 1,
                value: value.into(),
                display: display.into(),
            },
            trigger: '@',
        }
    }

    /// `a @x/y.rs b` with the mention as an atom: `a ￼ b`, the cursor after the atom.
    fn with_atom() -> Buffer {
        let mut b = buf("a @x/y.rs", 9);
        b.attach(2..9, atom("x/y.rs", "y.rs"));
        b.insert("b");
        b
    }

    const A: usize = ATOM.len_utf8();

    #[test]
    fn atoms_are_atomic_for_motion_and_delete() {
        let mut b = with_atom();
        assert_eq!(b.text(), "a \u{FFFC} b");
        b.cursor = 2 + A;
        b.move_left();
        assert_eq!(b.cursor, 2, "left jumps over the atom");
        b.move_right();
        assert_eq!(b.cursor, 2 + A, "right jumps over it");
        b.cursor = 2;
        assert!(b.delete_right(), "delete takes the whole atom");
        assert_eq!((b.text(), b.cursor), ("a  b", 2));
        let (_, attachments) = b.take();
        assert!(attachments.is_empty(), "the attachment went with it");

        let mut b = with_atom();
        b.cursor = 2 + A;
        assert!(b.delete_left(), "backspace deletes it as a unit too");
        assert_eq!((b.text(), b.cursor), ("a  b", 2));

        // A word delete that reaches the atom removes all of it.
        let mut b = with_atom();
        b.cursor = 2 + A + 1;
        assert!(b.delete_word_left());
        assert_eq!((b.text(), b.cursor), ("a b", 2));
        assert!(b.delete_word_left());
        assert_eq!((b.text(), b.cursor), ("b", 0));
    }

    #[test]
    fn atoms_follow_edits_and_flatten_in_order() {
        let mut b = buf("x", 1);
        b.insert(" @a/b.rs");
        b.attach(2..b.cursor(), atom("a/b.rs", "b.rs"));
        b.insert("then @\"my dir/c d.txt");
        let start = b.text().rfind('@').expect("opened");
        let end = b.cursor();
        b.attach(start..end, atom("my dir/c d.txt", "c d.txt"));
        b.move_start();
        b.insert("zz");
        let (text, attachments) = b.take();
        assert_eq!(text, "zzx @a/b.rs then @\"my dir/c d.txt\" ");
        let values: Vec<_> = attachments.iter().map(|a| &*a.value).collect();
        assert_eq!(values, ["a/b.rs", "my dir/c d.txt"]);
        assert!(b.is_empty() && b.cursor() == 0, "taken");
    }

    #[test]
    fn input_cannot_forge_an_atom() {
        let mut b = Buffer::default();
        b.insert("a\u{FFFC}b");
        assert_eq!(b.text(), "ab");
        assert_eq!(b.take().1, []);
    }

    #[test]
    fn word_hops() {
        let b = buf("hello, world_x", 14);
        assert_eq!(b.prev_word(14), 7, "back over `world_x`");
        assert_eq!(b.prev_word(7), 0, "back over `, ` then `hello`");
        assert_eq!(b.prev_word(6), 0, "from inside the gap");
        assert_eq!(b.next_word(0), 5, "forward over `hello`");
        assert_eq!(b.next_word(5), 14, "forward over `, world_x`");
    }

    #[test]
    fn word_hops_treat_an_atom_as_one_word() {
        let b = with_atom();
        assert_eq!(b.prev_word(4 + A), 3 + A, "`b`");
        assert_eq!(b.prev_word(3 + A), 2, "back over the space and the atom");
        assert_eq!(b.next_word(1), 2 + A, "forward over the atom, not past it");
    }

    #[test]
    fn continuation_and_line_kills() {
        let mut b = buf("foo\\", 4);
        assert!(b.continue_line(), "trailing backslash is taken");
        assert_eq!((b.text(), b.cursor), ("foo\n", 4), "a break, cursor after");
        for (text, yes) in [("echo \\\\", false), ("echo \\\\\\", true), ("echo", false)] {
            assert_eq!(buf(text, 0).continue_line(), yes, "{text:?}");
        }
        let mut b = buf("ab\ncd", 5);
        assert!(b.delete_to_line_start(), "kills `cd`");
        assert_eq!(b.text(), "ab\n");
        b.cursor = 1;
        assert!(b.delete_to_line_end());
        assert_eq!(b.text(), "a\n");
        assert!(!b.delete_to_line_end(), "nothing left on the line");
    }

    #[test]
    fn emoji_delete() {
        let mut b = buf("a👍b", "a👍".len());
        assert!(b.delete_left(), "deletes the emoji");
        assert_eq!((b.text(), b.cursor), ("ab", 1));
    }

    /// A lone combining acute (after a line break here) is its own cluster; typing `e`
    /// before it joins them: the cursor goes after the joined cluster, and Backspace
    /// removes all of it.
    #[test]
    fn insert_joining_combining_mark() {
        let mut b = buf("a\n\u{301}", 2);
        b.insert("e");
        assert_eq!(b.text(), "a\ne\u{301}");
        assert_eq!(b.cursor, b.text().len(), "after the joined cluster");
        assert!(b.delete_left());
        assert_eq!((b.text(), b.cursor), ("a\n", 2), "whole cluster deleted");
    }

    #[test]
    fn replace_joining_combining_mark() {
        let mut b = buf("\u{301}", 0);
        b.splice(0..0, "cafe");
        assert_eq!(b.text(), "cafe\u{301}");
        assert_eq!(b.cursor, b.text().len(), "after `e\u{301}`, not inside it");
        assert!(b.delete_left());
        assert_eq!(b.text(), "caf");
    }

    #[test]
    fn delete_joins_clusters() {
        // Removing the line break joins `a` with the mark after it.
        let mut b = buf("a\n\u{301}", 2);
        assert!(b.delete_left());
        assert_eq!((b.text(), b.cursor), ("a\u{301}", "a\u{301}".len()));
    }

    /// A `\r` never gets into the text: pasted line ends become `\n`.
    #[test]
    fn carriage_returns_become_line_breaks() {
        let mut b = buf("a\nb", 1);
        b.insert("\r");
        assert_eq!((b.text(), b.cursor), ("a\n\nb", 2));
        let b = Buffer::from_text("x\r\ny\rz");
        assert_eq!(b.text(), "x\ny\nz");
    }

    /// An atom is a unit even next to marks that would extend a cluster.
    #[test]
    fn marks_do_not_join_atoms() {
        let mut b = with_atom();
        b.cursor = 2 + A;
        b.insert("\u{301}");
        assert_eq!(b.text(), "a \u{FFFC}\u{301} b");
        assert_eq!(b.prev_unit(b.cursor), 2 + A, "the mark is its own unit");
        b.move_left();
        b.move_left();
        assert_eq!(b.cursor, 2, "and the atom still moves whole");
    }

    /// Every motion and delete, from every cursor position, on a draft with atoms and
    /// clusters: the cursor stays between units.
    #[test]
    fn cursor_stays_between_units() {
        let text = "aé 👍\nx_y, \u{FFFC}z\n\n你好e\u{301}\n\u{301}";
        let ops: [fn(&mut Buffer); 10] = [
            Buffer::move_left,
            Buffer::move_right,
            Buffer::move_word_left,
            Buffer::move_word_right,
            Buffer::move_line_start,
            Buffer::move_line_end,
            |b| _ = b.delete_left(),
            |b| _ = b.delete_right(),
            |b| _ = b.delete_word_left(),
            |b| _ = b.delete_to_line_end(),
        ];
        for cur in (0..=text.len()).filter(|&i| text.is_char_boundary(i)) {
            for op in ops {
                let mut b = Buffer {
                    text: text.to_owned(),
                    atoms: vec![atom("p", "p")],
                    cursor: 0,
                    anchor: None,
                };
                b.cursor = b.snap(cur);
                op(&mut b);
                assert!(b.cursor <= b.text.len(), "past the end");
                assert_eq!(b.snap(b.cursor), b.cursor, "inside a unit");
                assert_eq!(
                    b.text.matches(ATOM).count(),
                    b.atoms.len(),
                    "atoms follow their placeholders"
                );
            }
        }
    }

    #[test]
    fn units_walk_the_draft() {
        let b = with_atom();
        let kinds: Vec<_> = b
            .units()
            .map(|(at, u)| (at, matches!(u, Unit::Atom(_))))
            .collect();
        assert_eq!(
            kinds,
            [
                (0, false),
                (1, false),
                (2, true),
                (2 + A, false),
                (3 + A, false)
            ]
        );
        let b = Buffer::from_text("e\u{301}\nx");
        let units: Vec<_> = b.units().collect();
        assert_eq!(
            units,
            [
                (0, Unit::Text("e\u{301}")),
                (3, Unit::Newline),
                (4, Unit::Text("x"))
            ]
        );
    }

    #[test]
    fn mentions_start_words_and_quotes_hold_spaces() {
        let at = |text: &str| {
            let b = Buffer::from_text(text);
            b.mention().map(|m| (m.start, m.text.to_owned(), m.quoted))
        };
        let some = |s, t: &str, q| Some((s, t.to_owned(), q));
        assert_eq!(at("see @src/ma"), some(4, "src/ma", false));
        assert_eq!(at("@"), some(0, "", false));
        assert_eq!(at("(@a"), some(1, "a", false), "after a bracket");
        assert_eq!(at("mail a@b.c"), None, "not at a word start");
        assert_eq!(at("@src/a.rs done"), None, "the cursor left it");
        assert_eq!(at("@\"my dir/a b"), some(0, "my dir/a b", true));
        assert_eq!(at("@\"my dir/a.rs\" x"), None, "closed quote");
        assert_eq!(at("@\"x a@b"), some(0, "x a@b", true), "inner @ is text");
        assert_eq!(at("é @ü"), some(3, "ü", false), "non-ASCII");
        assert_eq!(at("a @b\n@c"), some(5, "c", false), "a later line");
        assert_eq!(at("@\"a\nb"), None, "a quote does not span lines");
        let mut b = with_atom();
        b.cursor = 2 + A;
        assert_eq!(b.mention(), None, "right after an atom");
        let mut b = Buffer::from_text("@a");
        b.cursor = 1;
        assert_eq!(b.mention().map(|m| m.text), Some(""), "up to the cursor");
    }
}
