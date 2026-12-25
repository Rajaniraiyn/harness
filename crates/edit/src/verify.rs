//! Properties of the editor model (input-and-repl.md §8, invariants 9–18,
//! plus undo / redo identities and history persistence). Each `prop_*` is
//! the single source of truth; the harnesses below only choose inputs.

use crate::buffer::{Buffer, Motion, Token, Unchanged, shell_continuation};
use crate::editor::{Editor, Outcome, Rows, SuggestKey};
use crate::history::History;
use crate::keymap::Action;
use crate::menu::{MAX_ROWS, Menu, Suggestion};
use crate::seg;

// ── buffer ──────────────────────────────────────────────────────────────────

/// Number of distinct [`buffer_op`]s.
pub(crate) const BUFFER_OPS: u8 = 22;

/// Characters the generated edits insert (ASCII first: Kani uses `..4`).
pub(crate) const ALPHABET: [char; 18] = [
    'a', '_', ' ', '\n', '\\', '@', '/', 'b', 'é', 'e', '\u{301}', '👍', '你', '\r', '\t',
    '\u{200d}', '🇦', '🇧',
];

/// Apply buffer edit / motion `op` (any value) with parameter `arg`.
pub(crate) fn buffer_op(b: &mut Buffer, op: u8, arg: u8, alphabet: &[char]) {
    let ch = alphabet[usize::from(arg) % alphabet.len()];
    match op % BUFFER_OPS {
        0 => b.go(Motion::Left),
        1 => b.go(Motion::Right),
        2 => b.go(Motion::WordLeft),
        3 => b.go(Motion::WordRight),
        4 => b.go(Motion::LineStart),
        5 => b.go(Motion::LineEnd),
        6 => b.go(Motion::BufStart),
        7 => b.go(Motion::BufEnd),
        8 => b.delete_left(),
        9 => _ = b.delete(Motion::Right),
        10 => _ = b.delete(Motion::WordLeft),
        11 => _ = b.delete(Motion::WordRight),
        12 => _ = b.delete(Motion::LineStart),
        13 => _ = b.delete(Motion::LineEnd),
        14 => _ = b.transpose(),
        15 => b.insert(ch),
        16 => {
            let mut s = String::new();
            s.push(ch);
            s.push(alphabet[usize::from(arg / 7) % alphabet.len()]);
            b.insert_str(&s);
        }
        17 => _ = b.take_shell_continuation(),
        18 => b.set_cursor(usize::from(arg)),
        19 => {
            let start = usize::from(arg % 8);
            _ = b.add_token(start..start + 1 + usize::from(arg / 8 % 4), "@t".into());
        }
        20 => {
            let start = usize::from(arg % 8).min(b.cursor());
            let with = if arg & 0x40 == 0 { "@x/y " } else { "z" };
            _ = b.replace(
                start..b.cursor(),
                with,
                (arg & 0x80 != 0).then(|| "@y".into()),
            );
        }
        _ => {
            if arg.is_multiple_of(3) {
                b.set(&ch.to_string());
            }
        }
    }
}

/// Invariant 13: rows reported unchanged are byte-identical, and "all
/// unchanged" means the text did not change.
pub(crate) fn prop_unchanged_exact(old: &str, new: &str, u: Unchanged) {
    if u == Unchanged::ALL {
        ck!(old == new, "text changed without being recorded");
        return;
    }
    let (o, n): (Vec<&str>, Vec<&str>) = (old.split('\n').collect(), new.split('\n').collect());
    let (head, tail) = (u.head, u.tail);
    ck!(
        head.saturating_add(tail) < o.len().min(n.len()),
        "{head}+{tail} rows overlap the edit ({old:?} → {new:?})"
    );
    ck!(o[..head] == n[..head], "head rows ({old:?} → {new:?})");
    ck!(
        o[o.len() - tail..] == n[n.len() - tail..],
        "tail rows ({old:?} → {new:?})"
    );
}

/// Invariant 14: `rev` changes iff the text or the tokens changed.
pub(crate) fn prop_rev(old: (&str, &[Token], u64), b: &Buffer, what: &dyn core::fmt::Debug) {
    let changed = old.0 != b.text() || old.1 != b.tokens();
    ck!(
        (b.rev() != old.2) == changed,
        "rev vs change after {what:?}: {:?} {:?} → {:?} {:?}",
        old.0,
        old.1,
        b.text(),
        b.tokens()
    );
}

/// Invariant 14 for composite editor actions (leaving search loads the hit,
/// then the action runs: A → B → A is possible): an unchanged `rev` means
/// unchanged text and tokens, which is what caches keyed on it rely on.
pub(crate) fn prop_rev_sound(old: (&str, &[Token], u64), b: &Buffer, what: &dyn core::fmt::Debug) {
    if b.rev() == old.2 {
        ck!(
            old.0 == b.text() && old.1 == b.tokens(),
            "state changed without rev after {what:?}: {:?} → {:?}",
            old.0,
            b.text()
        );
    }
}

/// One op from a given state: invariants 9–14.
pub(crate) fn prop_buffer_step(b: &mut Buffer, op: u8, arg: u8, alphabet: &[char]) {
    b.take_unchanged();
    let (text, tokens, rev) = (b.text().to_owned(), b.tokens().to_vec(), b.rev());
    buffer_op(b, op, arg, alphabet);
    b.check();
    let u = b.take_unchanged();
    prop_unchanged_exact(&text, b.text(), u);
    prop_rev((&text, &tokens, rev), b, &(op % BUFFER_OPS, arg));
}

/// Invariant 15: Backspace right after a token removes only the token.
pub(crate) fn prop_backspace_untokens(b: &mut Buffer) {
    if !b.token_ends_at(b.cursor()) {
        return;
    }
    let (text, n) = (b.text().to_owned(), b.tokens().len());
    b.delete_left();
    ck!(b.text() == text, "backspace after a token keeps the text");
    ck!(b.tokens().len() + 1 == n, "exactly the token goes");
    b.check();
}

/// Invariant 16: continuation iff the trailing backslash count is odd, and
/// taking it turns exactly the last `\` into `\n`.
pub(crate) fn prop_continuation(s: &str) {
    let n = s.bytes().rev().take_while(|&b| b == b'\\').count();
    ck!(
        shell_continuation(s) == (n % 2 == 1),
        "parity of {n} in {s:?}"
    );
    let mut b = Buffer::with_text(s);
    let before = b.text().to_owned();
    if b.take_shell_continuation() {
        ck!(b.text().len() == before.len(), "one byte for one byte");
        ck!(
            b.text().ends_with('\n') && before.ends_with('\\'),
            "backslash became a break"
        );
        ck!(
            b.text()[..before.len() - 1] == before[..before.len() - 1],
            "rest kept"
        );
    } else {
        ck!(b.text() == before, "no continuation: unchanged");
    }
}

fn boundaries(s: &str) -> Vec<usize> {
    (0..=s.len())
        .filter(|&i| s.is_char_boundary(i) && seg::is_boundary(s, i))
        .collect()
}

// ── history ─────────────────────────────────────────────────────────────────

/// Invariant 17: pushes keep the bounds; Up×k then Down×k returns the draft.
pub(crate) fn prop_history(pushes: &[String], draft: &str, k: usize) {
    let mut h = History::new();
    for p in pushes {
        h.push(p);
        h.check();
    }
    h.rewind();
    let k = k % (h.len() + 2);
    let mut shown = draft.to_owned();
    let mut ups = 0;
    for _ in 0..k {
        match h.step(true, &shown) {
            Some(e) => {
                shown = e.to_owned();
                ups += 1;
            }
            None => break,
        }
    }
    for _ in 0..ups {
        shown = h.step(false, &shown).expect("down after up").to_owned();
    }
    assert_eq!(shown, draft, "Up×{ups} Down×{ups} returns the draft");
    assert_eq!(h.step(false, &shown), None, "nothing newer than the draft");
    h.check();
}

/// Persistence round-trips every valid history.
pub(crate) fn prop_history_roundtrip(pushes: &[String]) {
    let mut h = History::new();
    for p in pushes {
        h.push(p);
    }
    let back = History::from_bytes(&h.to_bytes());
    back.check();
    assert!(
        back.entries().eq(h.entries()),
        "round trip: {:?} vs {:?}",
        h.entries().collect::<Vec<_>>(),
        back.entries().collect::<Vec<_>>()
    );
}

/// `from_bytes` is total and yields a valid history.
pub(crate) fn prop_history_from_bytes(bytes: &[u8]) {
    let h = History::from_bytes(bytes);
    h.check();
    let again = History::from_bytes(&h.to_bytes());
    assert!(
        again.entries().eq(h.entries()),
        "decode∘encode∘decode = decode"
    );
}

// ── menu ────────────────────────────────────────────────────────────────────

/// Invariant 18 under any step / resize sequence.
pub(crate) fn prop_menu(n: usize, ops: &[u8]) {
    let key = SuggestKey { rev: 0, cursor: 0 };
    let items = (0..n).map(|_| Suggestion::default()).collect();
    let Some(mut m) = Menu::new(key, 0, items) else {
        assert_eq!(n, 0, "open while it has items");
        return;
    };
    let mut rows = MAX_ROWS;
    m.check(rows);
    for &op in ops {
        match op % 4 {
            0 => m.step(true, rows),
            1 => m.step(false, rows),
            2 => m.select(usize::from(op / 4), rows),
            _ => {
                rows = usize::from(op / 4).clamp(1, MAX_ROWS);
                m.follow(rows);
            }
        }
        m.check(rows);
    }
}

// ── editor ──────────────────────────────────────────────────────────────────

/// Map a generated pair to an action (or an app call, `None`).
fn action(code: u8, arg: u8) -> Option<Action> {
    let ch = ALPHABET[usize::from(arg) % ALPHABET.len()];
    Some(match code % 44 {
        0..=7 => Action::Insert(ch),
        8 => Action::InsertText(format!(
            "{ch}{}",
            ALPHABET[usize::from(arg / 5) % ALPHABET.len()]
        )),
        9 => Action::Newline,
        10 => Action::Accept,
        11 => Action::Interrupt,
        12 => Action::Eof,
        13 => Action::Move(Motion::Left),
        14 => Action::Move(Motion::Right),
        15 => Action::Move(Motion::WordLeft),
        16 => Action::Move(Motion::WordRight),
        17 => Action::Move(Motion::LineStart),
        18 => Action::Move(Motion::LineEnd),
        19 => Action::MoveUp,
        20 => Action::MoveDown,
        21 => Action::PageUp,
        22 => Action::Move(Motion::BufStart),
        23 => Action::Move(Motion::BufEnd),
        24 => Action::DeleteLeft,
        25 => Action::DeleteRight,
        26 => Action::Kill(Motion::WordLeft),
        27 => Action::Kill(Motion::WordRight),
        28 => Action::Kill(Motion::LineStart),
        29 => Action::Kill(Motion::LineEnd),
        30 => Action::Yank,
        31 => Action::YankPop,
        32 => Action::Undo,
        33 => Action::Redo,
        34 => Action::Transpose,
        35 => Action::HistoryPrev,
        36 => Action::HistoryNext,
        37 => Action::HistorySearch,
        38 => Action::Complete,
        39 => Action::CompletePrev,
        40 => Action::Dismiss,
        41 => Action::Suspend,
        _ => return None,
    })
}

/// A provider like mentions: an `@word` before the cursor on its row gets
/// up to three suggestions (a folder, a file, one with a space), all tokens.
pub(crate) fn provide(ed: &mut Editor, key: SuggestKey, arg: u8) {
    let text = ed.text();
    let row = crate::line_start(text, key.cursor);
    let Some(at) = text[row..key.cursor].rfind('@') else {
        ed.set_suggestions(key, 0, Vec::new());
        return;
    };
    let all = [
        Suggestion::new("@src/").token("@src/"),
        Suggestion::new("@src/lib.rs ")
            .label("lib.rs")
            .token("@lib.rs"),
        Suggestion::new("@a b "),
    ];
    let items = all.into_iter().take(usize::from(arg % 4)).collect();
    ed.set_suggestions(key, row + at, items);
}

/// A row above that has the cursor here.
struct At(usize);

impl Rows for At {
    fn move_rows(&mut self, _: &str, _: &[Token], _: usize, _: usize, _: bool) -> Option<usize> {
        Some(self.0)
    }
    fn page_rows(&self) -> usize {
        1
    }
}

type State = (String, Vec<Token>);

fn state(ed: &Editor) -> State {
    (ed.text().to_owned(), ed.tokens().to_vec())
}

/// Undo then redo is the identity on text and tokens (and leaves a valid
/// cursor); redo then undo likewise.
pub(crate) fn prop_undo_redo_identity(ed: &Editor) {
    let s = state(ed);
    let mut e = ed.clone();
    if e.apply(Action::Undo) == Outcome::Changed {
        e.check();
        assert_eq!(e.apply(Action::Redo), Outcome::Changed, "redo after undo");
        e.check();
        assert_eq!(state(&e), s, "undo∘redo = id");
    }
    let mut e = ed.clone();
    if e.apply(Action::Redo) == Outcome::Changed {
        e.check();
        assert_eq!(e.apply(Action::Undo), Outcome::Changed, "undo after redo");
        e.check();
        assert_eq!(state(&e), s, "redo∘undo = id");
    }
}

/// Undo everything reaches the empty line; redo everything returns to the
/// newest state.
pub(crate) fn prop_undo_all(ed: &Editor) {
    let mut e = ed.clone();
    while e.apply(Action::Redo) == Outcome::Changed {}
    let top = state(&e);
    while e.apply(Action::Undo) == Outcome::Changed {
        e.check();
    }
    assert_eq!(
        state(&e),
        (String::new(), Vec::new()),
        "undo all → the empty line"
    );
    while e.apply(Action::Redo) == Outcome::Changed {
        e.check();
    }
    assert_eq!(state(&e), top, "redo all → the newest state");
}

/// Any action sequence (plus suggestion rounds and new lines): every
/// invariant after every step, dirty rows exact, rev exact, undo / redo
/// identities.
pub(crate) fn prop_session(ops: &[(u8, u8)]) {
    let mut ed = Editor::new();
    for &(code, arg) in ops.iter().take(200) {
        ed.take_unchanged();
        let (text, tokens, rev) = (ed.text().to_owned(), ed.tokens().to_vec(), ed.rev());
        match action(code, arg) {
            Some(a) => {
                if a.uses_menu()
                    && let Some(k) = ed.wants_suggestions()
                {
                    provide(&mut ed, k, arg);
                }
                let out = ed.apply(a);
                if matches!(out, Outcome::Submit(_) | Outcome::Interrupt | Outcome::Eof)
                    && arg % 2 == 0
                {
                    ed.new_line();
                }
            }
            None => match arg % 3 {
                0 => ed.set_menu_rows(usize::from(arg / 3 % 8)),
                1 => ed.refresh_suggestions(),
                _ => {}
            },
        }
        ed.check();
        let u = ed.take_unchanged();
        prop_unchanged_exact(&text, ed.text(), u);
        prop_rev_sound((&text, &tokens, rev), ed.buffer(), &(code, arg));
        if let Some(k) = ed.wants_suggestions() {
            provide(&mut ed, k, arg.rotate_left(3));
            ed.check();
        }
        if code % 5 == 0 {
            prop_undo_redo_identity(&ed);
        }
    }
    prop_undo_all(&ed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Search;
    use crate::keymap::default_action;
    use vt::{KeyCode, KeyEvent, Mods};

    // ── L1 / L2 harnesses ──────────────────────────────────────────────────

    #[test]
    fn session_invariants() {
        bolero::check!()
            .with_type::<Vec<(u8, u8)>>()
            .for_each(|ops| prop_session(ops));
    }

    #[test]
    fn buffer_ops() {
        bolero::check!()
            .with_type::<(String, u16, Vec<(u8, u8)>)>()
            .for_each(|(text, cursor, ops)| {
                let mut b = Buffer::with_text(text);
                b.set_cursor(usize::from(*cursor));
                b.check();
                for &(op, arg) in ops.iter().take(64) {
                    prop_buffer_step(&mut b, op, arg, &ALPHABET);
                    prop_backspace_untokens(&mut b.clone());
                }
            });
    }

    #[test]
    fn continuation_parity() {
        bolero::check!()
            .with_type::<String>()
            .for_each(|s| prop_continuation(s));
    }

    #[test]
    fn history_rules() {
        bolero::check!()
            .with_type::<(Vec<String>, String, u8)>()
            .for_each(|(p, d, k)| prop_history(p, &crate::buffer::one_break(d), usize::from(*k)));
    }

    #[test]
    fn history_roundtrip() {
        bolero::check!()
            .with_type::<Vec<String>>()
            .for_each(|p| prop_history_roundtrip(p));
    }

    #[test]
    fn history_from_bytes_total() {
        bolero::check!()
            .with_type::<Vec<u8>>()
            .for_each(|b| prop_history_from_bytes(b));
    }

    #[test]
    fn menu_window() {
        bolero::check!()
            .with_type::<(u8, Vec<u8>)>()
            .for_each(|(n, ops)| prop_menu(usize::from(*n % 20), ops));
    }

    // ── exhaustive small domains ───────────────────────────────────────────

    /// One test per text, side by side.
    macro_rules! every_cursor {
        ($($name:ident $text:literal)*) => {$(
            mod $name {
                #[test]
                fn every_op() {
                    super::every_cursor_every_op($text);
                }
                #[test]
                fn every_action() {
                    super::every_cursor_every_action($text);
                }
            }
        )*};
    }
    every_cursor! {
        clusters "aé 👍\nx_y, z\n\n你好e\u{301}\n\u{301}"
        empty ""
        backslashes "\\\\\\"
        flags "🇦🇧🇦 a\u{200d}b"
        tokens "x @a/b.rs y\n@c/d.rs z"
        blank_line "a\n\n_"
    }

    /// Every boundary cursor × every op × every alphabet char, with and
    /// without tokens: invariants 9–15.
    fn every_cursor_every_op(text: &str) {
        let step = if cfg!(miri) { 37 } else { 1 };
        for (ci, &cur) in boundaries(text).iter().enumerate() {
            for op in 0..BUFFER_OPS {
                for arg in (0..=255u8).step_by(if op == 18 || op == 19 || op == 20 {
                    1
                } else {
                    7
                }) {
                    if (ci + usize::from(op) + usize::from(arg)) % step != 0 {
                        continue;
                    }
                    let mut b = Buffer::with_text(text);
                    if text.starts_with('x') {
                        assert!(b.add_token(2..9, "@b.rs".into()));
                        assert!(b.add_token(12..19, "@d.rs".into()));
                    }
                    b.set_cursor(cur);
                    b.check();
                    prop_buffer_step(&mut b, op, arg, &ALPHABET);
                    prop_backspace_untokens(&mut b);
                }
            }
        }
    }

    /// Every boundary cursor × every action on the editor, then undo / redo.
    fn every_cursor_every_action(text: &str) {
        let step = if cfg!(miri) { 37 } else { 1 };
        for (ci, &cur) in boundaries(text).iter().enumerate() {
            for code in 0..44u8 {
                for arg in [0u8, 3, 10, 11, 12] {
                    if (ci + usize::from(code) + usize::from(arg)) % step != 0 {
                        continue;
                    }
                    let mut ed = Editor::new();
                    ed.apply(Action::InsertText(text.into()));
                    ed.apply_with(Action::MoveUp, &mut At(cur));
                    ed.take_unchanged();
                    let (t, tok, rev) = (ed.text().to_owned(), ed.tokens().to_vec(), ed.rev());
                    if let Some(a) = action(code, arg) {
                        ed.apply(a);
                    }
                    ed.check();
                    let u = ed.take_unchanged();
                    prop_unchanged_exact(&t, ed.text(), u);
                    prop_rev((&t, &tok, rev), ed.buffer(), &(code, arg));
                    prop_undo_redo_identity(&ed);
                    prop_undo_all(&ed);
                }
            }
        }
    }

    #[test]
    fn short_continuations() {
        for n in 0..8 {
            prop_continuation(&format!("x{}", "\\".repeat(n)));
            prop_continuation(&"\\".repeat(n));
        }
    }

    // ── examples ───────────────────────────────────────────────────────────

    fn tok(b: &Buffer) -> Vec<(usize, usize)> {
        b.tokens()
            .iter()
            .map(|t| (t.range().start, t.range().end))
            .collect()
    }

    #[test]
    fn tokens_are_atomic() {
        let mut b = Buffer::with_text("a @x/y.rs b");
        assert!(b.add_token(2..9, "@y.rs".into()));
        b.set_cursor(9);
        b.go(Motion::Left);
        assert_eq!(b.cursor(), 2, "left jumps over the token");
        b.go(Motion::Right);
        assert_eq!(b.cursor(), 9, "right jumps over it");
        b.delete_left();
        assert_eq!(
            (b.text(), tok(&b).len()),
            ("a @x/y.rs b", 0),
            "backspace un-tokens"
        );
        let mut b = Buffer::with_text("a @x/y.rs b");
        b.add_token(2..9, "@y.rs".into());
        b.set_cursor(2);
        assert!(
            b.delete(Motion::Right).is_some(),
            "delete takes the whole token"
        );
        assert_eq!((b.text(), b.cursor()), ("a  b", 2));
        let mut b = Buffer::with_text("a @x/y.rs b");
        b.add_token(2..9, "@y.rs".into());
        b.set_cursor(10);
        assert_eq!(b.delete(Motion::WordLeft).as_deref(), Some("@x/y.rs "));
        assert_eq!((b.text(), b.cursor()), ("a b", 2));
        assert!(!b.add_token(1..1, "x".into()), "empty refused");
        b.set_cursor(5);
        assert_eq!(b.cursor(), 3, "clamped to the end");
    }

    #[test]
    fn edits_shift_or_drop_tokens_and_join_clusters() {
        let mut b = Buffer::with_text("a @x/y.rs b");
        b.add_token(2..9, "@y.rs".into());
        b.set_cursor(0);
        b.insert_str("zz");
        assert_eq!(tok(&b), [(4, 11)], "shifted");
        b.set_cursor(11);
        b.insert('\u{301}');
        assert!(tok(&b).is_empty(), "a mark joined the token's last char");
        assert_eq!(b.cursor(), "zza @x/y.rs\u{301}".len());
        let mut b = Buffer::with_text("a\n\u{301}");
        b.set_cursor(2);
        b.insert('e');
        assert_eq!(
            (b.text(), b.cursor()),
            ("a\ne\u{301}", 5),
            "after the joined cluster"
        );
        let mut b = Buffer::with_text("x\r\ny\rz");
        assert_eq!(b.text(), "x\ny\nz");
        b.insert('\r');
        assert_eq!(b.text(), "x\ny\nz\n");
    }

    #[test]
    fn unchanged_rows_accumulate() {
        let mut b = Buffer::with_text("r0\nr1\nr2\nr3\nr4");
        b.take_unchanged();
        b.set_cursor(4);
        b.insert('x');
        b.set_cursor(11);
        b.insert('\n');
        assert_eq!(b.take_unchanged(), Unchanged { head: 1, tail: 1 });
        assert_eq!(b.take_unchanged(), Unchanged::ALL);
    }

    #[test]
    fn transpose_like_emacs() {
        let mut b = Buffer::with_text("abc");
        b.set_cursor(1);
        assert!(b.transpose());
        assert_eq!((b.text(), b.cursor()), ("bac", 2));
        b.go(Motion::BufEnd);
        assert!(b.transpose(), "at the end: the two before");
        assert_eq!((b.text(), b.cursor()), ("bca", 3));
        b.set_cursor(0);
        assert!(!b.transpose(), "nothing before");
        let mut b = Buffer::with_text("a👍");
        assert!(b.transpose());
        assert_eq!(b.text(), "👍a", "graphemes, not bytes");
    }

    fn ed_with(text: &str) -> Editor {
        let mut ed = Editor::new();
        ed.apply(Action::InsertText(text.into()));
        ed
    }

    #[test]
    fn undo_groups_words() {
        let mut ed = Editor::new();
        for c in "hello world".chars() {
            ed.apply(Action::Insert(c));
        }
        assert_eq!(ed.undo_depth(), (3, 0), "hello, space, world");
        ed.apply(Action::Undo);
        assert_eq!((ed.text(), ed.cursor()), ("hello ", 6));
        ed.apply(Action::Undo);
        assert_eq!(ed.text(), "hello");
        ed.apply(Action::Redo);
        ed.apply(Action::Redo);
        assert_eq!(ed.text(), "hello world");
        assert_eq!(ed.apply(Action::Redo), Outcome::Bell);
        ed.apply(Action::Move(Motion::Left));
        ed.apply(Action::Insert('x'));
        ed.apply(Action::Insert('y'));
        assert_eq!(ed.text(), "hello worlxyd");
        ed.apply(Action::Undo);
        assert_eq!(
            (ed.text(), ed.cursor()),
            ("hello world", 10),
            "cursor restored"
        );
        assert_eq!(ed.undo_depth().1, 1);
        ed.apply(Action::Insert('q'));
        assert_eq!(ed.undo_depth().1, 0, "a new edit drops redo");
    }

    #[test]
    fn undo_restores_tokens() {
        let mut ed = ed_with("see @s");
        let k = ed.wants_suggestions().expect("query");
        assert!(ed.set_suggestions(k, 4, vec![Suggestion::new("@src/lib.rs ").token("@lib.rs")]));
        assert!(matches!(ed.apply(Action::Accept), Outcome::Completed(_)));
        assert_eq!((ed.text(), ed.tokens().len()), ("see @src/lib.rs ", 1));
        ed.apply(Action::DeleteLeft);
        ed.apply(Action::DeleteLeft);
        assert_eq!(ed.tokens().len(), 0, "un-tokened");
        ed.apply(Action::Undo);
        assert_eq!(ed.tokens().len(), 1, "token back");
        ed.apply(Action::Undo);
        ed.apply(Action::Undo);
        assert_eq!(
            (ed.text(), ed.tokens().len()),
            ("see @s", 0),
            "completion undone"
        );
        ed.check();
    }

    #[test]
    fn kill_ring_and_yank() {
        let mut ed = ed_with("one two three");
        ed.apply(Action::Kill(Motion::WordLeft));
        ed.apply(Action::Kill(Motion::WordLeft));
        assert_eq!(ed.text(), "one ");
        ed.apply(Action::Move(Motion::BufStart));
        ed.apply(Action::Yank);
        assert_eq!(ed.text(), "two threeone ", "consecutive kills joined");
        ed.apply(Action::Kill(Motion::LineEnd));
        ed.apply(Action::Yank);
        ed.apply(Action::YankPop);
        assert_eq!(ed.text(), "two threetwo three", "yank-pop: older kill");
        ed.apply(Action::YankPop);
        assert_eq!(ed.text(), "two threeone ", "wraps");
        ed.apply(Action::Undo);
        assert_eq!(ed.text(), "two threetwo three", "undo the pop");
        ed.apply(Action::Move(Motion::Left));
        assert_eq!(
            ed.apply(Action::YankPop),
            Outcome::Bell,
            "only right after a yank"
        );
        ed.check();
    }

    fn files(ed: &mut Editor) {
        if let Some(k) = ed.wants_suggestions() {
            let text = ed.text();
            let word = text[..k.cursor].rsplit(' ').next().unwrap_or("");
            let Some(q) = word.strip_prefix('@') else {
                ed.set_suggestions(k, 0, vec![]);
                return;
            };
            let start = k.cursor - word.len();
            let items = ["src/", "src/lib.rs", "src/main.rs", "README.md"]
                .into_iter()
                .filter(|p| p.starts_with(q) && *p != q)
                .map(|p| {
                    let leaf = p.trim_end_matches('/').rsplit('/').next().unwrap_or(p);
                    let name = if p.ends_with('/') {
                        format!("{leaf}/")
                    } else {
                        leaf.to_owned()
                    };
                    let insert = if p.ends_with('/') {
                        format!("@{p}")
                    } else {
                        format!("@{p} ")
                    };
                    Suggestion::new(insert)
                        .label(name.clone())
                        .token(format!("@{name}"))
                })
                .collect();
            ed.set_suggestions(k, start, items);
        }
    }

    fn shown(ed: &Editor) -> Vec<&str> {
        ed.menu()
            .map_or_default(|m| m.items().iter().map(|s| s.label.as_str()).collect())
    }

    #[test]
    fn mention_cycle() {
        let mut ed = ed_with("see @");
        files(&mut ed);
        assert_eq!(shown(&ed).len(), 4);
        assert_eq!(ed.wants_suggestions(), None, "same input: no new query");
        ed.apply(Action::Insert('s'));
        files(&mut ed);
        assert_eq!(shown(&ed), ["src/", "lib.rs", "main.rs"]);
        assert!(
            matches!(ed.apply(Action::Complete), Outcome::Completed(_)),
            "Tab descends"
        );
        assert_eq!((ed.text(), ed.tokens().len()), ("see @src/", 0));
        files(&mut ed);
        assert_eq!(shown(&ed), ["lib.rs", "main.rs"]);
        ed.apply(Action::MoveDown);
        assert!(
            matches!(ed.apply(Action::Accept), Outcome::Completed(_)),
            "Enter attaches, never submits"
        );
        assert_eq!((ed.text(), ed.tokens().len()), ("see @src/main.rs ", 1));
        files(&mut ed);
        assert!(ed.menu().is_none(), "closed after the space");
        ed.apply(Action::DeleteLeft);
        files(&mut ed);
        assert!(ed.menu().is_none(), "a whole token is not a query");
        ed.apply(Action::DeleteLeft);
        assert_eq!((ed.text(), ed.tokens().len()), ("see @src/main.rs", 0));
        files(&mut ed);
        ed.apply(Action::DeleteLeft);
        files(&mut ed);
        assert_eq!(
            shown(&ed),
            ["main.rs"],
            "editing the mention suggests again"
        );
        let mut ed = ed_with("@s");
        files(&mut ed);
        ed.apply(Action::Accept);
        assert_eq!(ed.text(), "@src/ ", "Enter on a folder attaches it");
        assert_eq!(ed.tokens()[0].label(), "@src/");
        ed.check();
    }

    #[test]
    fn esc_hides_until_next_edit() {
        let mut ed = ed_with("@");
        files(&mut ed);
        assert!(ed.menu().is_some());
        assert_eq!(ed.apply(Action::Dismiss), Outcome::Changed);
        assert!(ed.menu().is_none());
        ed.apply(Action::Move(Motion::Left));
        ed.apply(Action::Move(Motion::Right));
        files(&mut ed);
        assert!(ed.menu().is_none(), "motion keeps it hidden");
        ed.apply(Action::Insert('s'));
        files(&mut ed);
        assert!(ed.menu().is_some(), "an edit brings it back");
        // Hidden before it shows: what arrives late stays hidden.
        let mut late = ed_with("@");
        assert_eq!(late.apply(Action::Dismiss), Outcome::Nothing);
        late.refresh_suggestions();
        files(&mut late);
        assert!(late.menu().is_none());
        late.apply(Action::Insert('s'));
        files(&mut late);
        assert!(late.menu().is_some());
        let k = SuggestKey { rev: 0, cursor: 0 };
        assert!(
            !ed.set_suggestions(k, 0, vec![Suggestion::new("x")]),
            "stale results ignored"
        );
        assert!(ed.menu().is_some());
    }

    #[test]
    fn history_recall_and_search() {
        let mut ed = Editor::new();
        for line in ["git status", "cargo test", "git commit"] {
            ed.apply(Action::InsertText(line.into()));
            assert_eq!(ed.apply(Action::Accept), Outcome::Submit(line.into()));
            ed.new_line();
        }
        ed.apply(Action::InsertText("dr".into()));
        ed.apply(Action::MoveUp);
        assert_eq!(ed.text(), "git commit");
        ed.apply(Action::MoveUp);
        ed.apply(Action::MoveDown);
        ed.apply(Action::MoveDown);
        assert_eq!(ed.text(), "dr", "draft kept");
        ed.apply(Action::HistorySearch);
        for c in "git".chars() {
            ed.apply(Action::Insert(c));
        }
        assert_eq!(ed.search().and_then(Search::hit), Some((2, 0)));
        ed.apply(Action::HistorySearch);
        assert_eq!(ed.search().and_then(Search::hit), Some((0, 0)), "older");
        ed.apply(Action::HistorySearch);
        assert!(ed.search().is_some_and(Search::failed), "no older match");
        assert_eq!(ed.text(), "dr", "buffer untouched while searching");
        ed.apply(Action::Accept);
        assert_eq!(
            (ed.text(), ed.search().is_none()),
            ("git status", true),
            "Enter loads, does not submit"
        );
        ed.apply(Action::Undo);
        assert_eq!(ed.text(), "dr");
        ed.apply(Action::HistorySearch);
        ed.apply(Action::Insert('x'));
        ed.apply(Action::Dismiss);
        assert_eq!(ed.text(), "dr", "Esc cancels");
        ed.apply(Action::HistorySearch);
        ed.apply(Action::HistorySearch);
        assert_eq!(
            ed.search().map(Search::query),
            Some("x"),
            "Ctrl+R twice: last query"
        );
        ed.check();
    }

    #[test]
    fn continuation_and_eof() {
        let mut ed = ed_with("echo \\");
        assert_eq!(ed.apply(Action::Accept), Outcome::Changed);
        assert_eq!(ed.text(), "echo \n");
        let mut ed = Editor::new();
        assert_eq!(ed.apply(Action::Eof), Outcome::Eof);
        let mut ed = ed_with("ab");
        ed.apply(Action::Move(Motion::Left));
        assert_eq!(ed.apply(Action::Eof), Outcome::Changed);
        assert_eq!(ed.text(), "a");
        assert_eq!(
            ed.apply(Action::Complete),
            Outcome::Bell,
            "nothing to complete"
        );
    }

    #[test]
    fn vertical_motion_keeps_column() {
        let mut ed = ed_with("abcd\nx\nwxyz");
        assert_eq!(ed.apply(Action::MoveUp), Outcome::Moved);
        assert_eq!(ed.cursor(), 6, "short row: its end");
        ed.apply(Action::MoveUp);
        assert_eq!(ed.cursor(), 1);
        ed.apply(Action::Move(Motion::BufEnd));
        ed.apply(Action::PageUp);
        assert_eq!(ed.cursor(), 4, "page: as far as possible, column kept");
    }

    #[test]
    fn history_persistence() {
        let mut h = History::new();
        for e in ["a", "#b", "c\\nd", "multi\nline", "\\#x"] {
            h.push(e);
        }
        let bytes = h.to_bytes();
        assert!(bytes.starts_with(crate::history::HEADER.as_bytes()));
        assert!(History::from_bytes(&bytes).entries().eq(h.entries()));
        let messy = b"# c\r\nx\r\n\n\xff\\q\nx\nx\n";
        let h = History::from_bytes(messy);
        assert_eq!(h.entries().collect::<Vec<_>>(), ["x", "\u{fffd}\\q", "x"]);
        let mut big = Vec::new();
        for i in 0..3000 {
            History::encode_entry(&i.to_string(), &mut big);
        }
        let h = History::from_bytes(&big);
        assert_eq!((h.len(), h.get(0)), (1000, Some("2000")), "newest kept");
    }

    #[test]
    fn keymap() {
        let act = |c, m| default_action(KeyEvent::new(c, m));
        assert_eq!(act(KeyCode::Enter, Mods::NONE), Action::Accept);
        for m in [Mods::SHIFT, Mods::ALT, Mods::CTRL] {
            assert_eq!(act(KeyCode::Enter, m), Action::Newline);
        }
        assert_eq!(act(KeyCode::Char('j'), Mods::CTRL), Action::Newline);
        assert_eq!(
            act(KeyCode::Char('w'), Mods::CTRL),
            Action::Kill(Motion::WordLeft)
        );
        assert_eq!(
            act(KeyCode::Char('k'), Mods::CTRL),
            Action::Kill(Motion::LineEnd)
        );
        assert_eq!(act(KeyCode::Char('y'), Mods::CTRL), Action::Yank);
        assert_eq!(act(KeyCode::Char('y'), Mods::ALT), Action::YankPop);
        assert_eq!(act(KeyCode::Char('t'), Mods::CTRL), Action::Transpose);
        assert_eq!(act(KeyCode::Char('r'), Mods::CTRL), Action::HistorySearch);
        assert_eq!(act(KeyCode::Char('_'), Mods::CTRL), Action::Undo);
        assert_eq!(act(KeyCode::Char('z'), Mods::CTRL), Action::Suspend);
        assert_eq!(
            act(KeyCode::Char('z'), Mods::CTRL | Mods::SHIFT),
            Action::Redo
        );
        assert_eq!(
            act(KeyCode::Char('_'), Mods::CTRL | Mods::ALT),
            Action::Redo
        );
        assert_eq!(act(KeyCode::Char('z'), Mods::SUPER), Action::Undo);
        assert_eq!(
            act(KeyCode::Backspace, Mods::ALT),
            Action::Kill(Motion::WordLeft)
        );
        assert_eq!(act(KeyCode::Char('A'), Mods::SHIFT), Action::Insert('A'));
        assert_eq!(act(KeyCode::Tab, Mods::SHIFT), Action::CompletePrev);
        assert_eq!(act(KeyCode::F(5), Mods::NONE), Action::Ignore);
        assert_eq!(act(KeyCode::Char('\u{1b}'), Mods::NONE), Action::Ignore);
    }
}

// ── L4: bounded proofs ──────────────────────────────────────────────────────
//
// Kani runs out of memory on whole `Buffer` operations (heap `String`
// splices with symbolic sizes), so the proofs cover the allocation-free
// kernels the buffer is built from, for every input up to the bound; the
// exhaustive and bolero tests above cover whole operations.

#[cfg(kani)]
mod proofs {
    use crate::buffer::{
        Token, count_nl, inside_at, line_end, line_start, next_word, prev_word, shell_continuation,
        shift_range,
    };
    use crate::seg;

    /// Exactly `N` bytes over `alphabet`.
    fn any_bytes<const N: usize>(alphabet: &[u8]) -> [u8; N] {
        let mut b = [0u8; N];
        for x in &mut b {
            *x = kani::any();
            kani::assume(alphabet.contains(x));
        }
        b
    }

    fn any_text_cursor(bytes: &[u8; 4]) -> (&str, usize) {
        let s = core::str::from_utf8(bytes).expect("ASCII");
        let c: u8 = kani::any();
        kani::assume(c <= 4);
        (s, c.into())
    }

    /// `char_before` and `char_at` for the ASCII texts of these proofs:
    /// std's UTF-8 decoding is not what they are about.
    fn ascii_before(s: &str, cur: usize) -> Option<char> {
        ascii_at(s, cur.checked_sub(1)?)
    }

    fn ascii_at(s: &str, cur: usize) -> Option<char> {
        assert!(cur <= s.len(), "a cursor in the text");
        let b = *s.as_bytes().get(cur)?;
        assert!(b.is_ascii());
        Some(b.into())
    }

    /// Invariant 9 for word left: from any cursor of any 4-byte text
    /// over `a _ ␠ \n`, the target is in bounds, a char boundary, and on the
    /// right side of the cursor.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(crate::buffer::char_before, ascii_before)]
    fn word_left_lands_on_a_boundary() {
        let bytes: [u8; 4] = any_bytes(b"a_ \n");
        let (s, c) = any_text_cursor(&bytes);
        let p = prev_word(s, c);
        assert!(p <= c && s.is_char_boundary(p), "word left");
    }

    /// The same for word right.
    #[kani::proof]
    #[kani::unwind(6)]
    #[kani::stub(crate::buffer::char_at, ascii_at)]
    fn word_right_lands_on_a_boundary() {
        let bytes: [u8; 4] = any_bytes(b"a_ \n");
        let (s, c) = any_text_cursor(&bytes);
        let p = next_word(s, c);
        assert!(c <= p && p <= 4 && s.is_char_boundary(p), "word right");
    }

    /// Invariant 9 for row and grapheme motions: in bounds, boundaries,
    /// progress, and row motions stop exactly at the row's edges.
    #[kani::proof]
    #[kani::unwind(6)]
    fn row_motions_land_on_boundaries() {
        let bytes: [u8; 4] = any_bytes(b"a_ \n");
        let (s, c) = any_text_cursor(&bytes);
        let ls = line_start(s, c);
        assert!(
            ls <= c && (ls == 0 || bytes[ls - 1] == b'\n'),
            "row start after a break"
        );
        assert!(
            count_nl(&bytes[ls..c]) == 0,
            "row start on the cursor's row"
        );
        let le = line_end(s, c);
        assert!(
            c <= le && (le == 4 || bytes[le] == b'\n'),
            "row end before a break"
        );
        assert!(count_nl(&bytes[c..le]) == 0, "row end on the cursor's row");
        let (l, r) = (seg::prev_boundary(s, c), seg::next_boundary(s, c));
        assert!(
            l <= c && s.is_char_boundary(l) && (c == 0 || l < c),
            "left progresses"
        );
        assert!(
            c <= r && r <= 4 && s.is_char_boundary(r) && (c == 4 || r > c),
            "right progresses"
        );
    }

    /// Invariant 16 over every 5-byte text of `\` and `a`.
    #[kani::proof]
    #[kani::unwind(7)]
    fn continuation_parity() {
        let bytes: [u8; 5] = any_bytes(b"\\a");
        let s = core::str::from_utf8(&bytes).expect("ASCII");
        let mut n = 0;
        while n < 5 && bytes[4 - n] == b'\\' {
            n += 1;
        }
        assert!(shell_continuation(s) == (n % 2 == 1), "parity");
    }

    /// Invariant 11 under splices: two sorted, disjoint, non-empty tokens in
    /// a text of length ≤ 4, any replaced range and any replacement length
    /// ≤ 3: the survivors stay sorted, disjoint, non-empty, inside the new
    /// text, and clear of the inserted bytes.
    #[kani::proof]
    #[kani::unwind(2)]
    fn tokens_survive_splices() {
        let (len, a0, a1, b0, b1): (usize, usize, usize, usize, usize) = kani::any();
        kani::assume(len <= 4 && a0 < a1 && a1 <= b0 && b0 < b1 && b1 <= len);
        let (s, e, grow): (usize, usize, usize) = kani::any();
        kani::assume(s <= e && e <= len && grow <= 3);
        let edit = s..e;
        let new_len = len - (e - s) + grow;
        let (x, y) = (
            shift_range(&(a0..a1), &edit, grow),
            shift_range(&(b0..b1), &edit, grow),
        );
        let ok = |r: &Option<core::ops::Range<usize>>| {
            r.as_ref().is_none_or(|r| {
                r.start < r.end && r.end <= new_len && (r.end <= s || r.start >= s + grow)
            })
        };
        assert!(
            ok(&x) && ok(&y),
            "survivors in bounds, non-empty, clear of the insert"
        );
        if let (Some(x), Some(y)) = (&x, &y) {
            assert!(x.end <= y.start, "order kept");
        }
        // An insertion strictly inside a token drops it; at its edges it stays.
        if s == e && a0 < s && s < a1 {
            assert!(x.is_none(), "insert inside drops");
        }
        if s == e && (s <= a0 || s >= a1) {
            assert!(x.is_some(), "insert at an edge keeps");
        }
    }

    /// Invariant 10's kernel: with two sorted, disjoint tokens, `inside_at`
    /// finds exactly the token strictly containing `pos`, so snapping to its
    /// start or end leaves the cursor outside every token.
    #[kani::proof]
    #[kani::unwind(4)]
    fn snapping_leaves_tokens() {
        let (a0, a1, b0, b1, pos): (usize, usize, usize, usize, usize) = kani::any();
        kani::assume(a0 < a1 && a1 <= b0 && b0 < b1 && b1 <= 6 && pos <= 6);
        let toks = [
            Token {
                range: a0..a1,
                label: String::new(),
            },
            Token {
                range: b0..b1,
                label: String::new(),
            },
        ];
        let strictly = |p: usize| {
            toks.iter()
                .position(|t| t.range.start < p && p < t.range.end)
        };
        assert!(inside_at(&toks, pos) == strictly(pos), "inside_at is exact");
        if let Some(i) = inside_at(&toks, pos) {
            assert!(
                strictly(toks[i].range.start).is_none() && strictly(toks[i].range.end).is_none(),
                "snap targets are outside"
            );
        }
    }

    /// Invariant 13's kernel: replacing `old[s..e]` by `with` keeps the first
    /// `count_nl(old[..s])` and last `count_nl(old[e..])` rows, and they never
    /// cover a whole text (`head + tail < rows` of both texts).
    #[kani::proof]
    #[kani::unwind(8)]
    fn dirty_rows_exact() {
        let old: [u8; 4] = any_bytes(b"a\n");
        let with: [u8; 2] = any_bytes(b"a\n");
        let (s, e, k): (usize, usize, usize) = kani::any();
        kani::assume(s <= e && e <= 4 && k <= 2);
        let mut new = [0u8; 6];
        let n = s + k + (4 - e);
        new[..s].copy_from_slice(&old[..s]);
        new[s..s + k].copy_from_slice(&with[..k]);
        new[s + k..n].copy_from_slice(&old[e..]);
        let new = &new[..n];
        let (head, tail) = (count_nl(&old[..s]), count_nl(&old[e..]));
        let (rows_old, rows_new) = (count_nl(&old) + 1, count_nl(new) + 1);
        assert!(
            head + tail < rows_old && head + tail < rows_new,
            "rows overlap the edit"
        );
        // The head rows lie in `[..s]`, the tail rows in `[e..]` / `[s + k..]`,
        // and those bytes are identical.
        assert!(
            new[..s] == old[..s] && count_nl(&new[..s]) == head,
            "head rows identical"
        );
        assert!(
            new[s + k..] == old[e..] && count_nl(&new[s + k..]) == tail,
            "tail rows identical"
        );
    }

    /// Invariant 18 (the window arithmetic `Menu` runs on): from any valid
    /// state, any step or any new row count keeps `sel < n` and
    /// `top ≤ sel < top + rows`.
    #[kani::proof]
    fn menu_window() {
        use crate::menu::{MAX_ROWS, follow_top, step_sel};
        let (n, sel, top, rows): (usize, usize, usize, usize) = kani::any();
        kani::assume(
            n >= 1 && sel < n && rows >= 1 && rows <= MAX_ROWS && top <= sel && sel - top < rows,
        );
        let (sel, rows) = match kani::any::<u8>() {
            0 => (step_sel(sel, n, true), rows),
            1 => (step_sel(sel, n, false), rows),
            _ => (sel, kani::any::<usize>().clamp(1, MAX_ROWS)),
        };
        let top = follow_top(sel, top, rows);
        assert!(sel < n, "selection in range");
        assert!(top <= sel && sel - top < rows, "window shows the selection");
    }
}
