//! Grouped undo / redo over the buffer's splice journal.
//!
//! A group is what one Undo reverts: consecutive inserts of word characters
//! at the cursor coalesce into one group; every other edit is its own group.
//! Each group restores the text, the tokens (when the edit changed them) and
//! the cursor from before it. Memory is bounded by [`MAX_GROUPS`] and
//! [`MAX_BYTES`] (the newest group is always kept, however large).

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::buffer::{Buffer, Splice, Token};

/// Undo groups kept.
pub const MAX_GROUPS: usize = 1000;
/// Bytes kept across groups (approximate: text plus a fixed overhead each).
pub const MAX_BYTES: usize = 2 << 20;
const GROUP_OVERHEAD: usize = 64;
const TOKEN_OVERHEAD: usize = 32;

/// How an edit groups with the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A word character typed at the cursor: joins a preceding run of them.
    InsertWord,
    /// Anything else: a group of its own.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Group {
    kind: Kind,
    splices: Vec<Splice>,
    /// Tokens before and after, when the group changed them.
    tokens: Option<Box<(Vec<Token>, Vec<Token>)>>,
    before: usize,
    after: usize,
    bytes: usize,
}

impl Group {
    fn measure(&mut self) {
        let text: usize = self
            .splices
            .iter()
            .map(|s| s.removed.len() + s.inserted.len())
            .sum();
        let toks = |v: &[Token]| {
            v.iter()
                .map(|t| t.label().len() + TOKEN_OVERHEAD)
                .sum::<usize>()
        };
        let tokens = self.tokens.as_deref().map_or(0, |(a, b)| toks(a) + toks(b));
        self.bytes = GROUP_OVERHEAD + text + tokens;
    }
}

/// The undo and redo stacks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Undo {
    done: VecDeque<Group>,
    undone: Vec<Group>,
    /// The newest group may still absorb a word-character insert.
    open: bool,
    bytes: usize,
}

impl Undo {
    /// No further edit joins the newest group.
    pub(crate) fn seal(&mut self) {
        self.open = false;
    }

    /// Forget everything (a new line starts).
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Record one edit that changed the buffer: its splices, the tokens and
    /// cursor before, and the tokens and cursor after.
    pub(crate) fn record(
        &mut self,
        kind: Kind,
        splices: Vec<Splice>,
        before_tokens: Vec<Token>,
        after_tokens: &[Token],
        before: usize,
        after: usize,
    ) {
        self.bytes -= self.undone.iter().map(|g| g.bytes).sum::<usize>();
        self.undone.clear();
        let join = self.open && kind == Kind::InsertWord;
        if let Some(g) = self
            .done
            .back_mut()
            .filter(|g| join && g.kind == Kind::InsertWord && g.after == before)
        {
            self.bytes -= g.bytes;
            for s in splices {
                match g.splices.last_mut() {
                    Some(last) if s.removed.is_empty() && last.at + last.inserted.len() == s.at => {
                        last.inserted.push_str(&s.inserted);
                    }
                    _ => g.splices.push(s),
                }
            }
            let first = match g.tokens.take() {
                Some(t) => t.0,
                None => before_tokens,
            };
            g.tokens = (first.as_slice() != after_tokens)
                .then(|| Box::new((first, after_tokens.to_vec())));
            g.after = after;
            g.measure();
            self.bytes += g.bytes;
        } else {
            let tokens = (before_tokens.as_slice() != after_tokens)
                .then(|| Box::new((before_tokens, after_tokens.to_vec())));
            let mut g = Group {
                kind,
                splices,
                tokens,
                before,
                after,
                bytes: 0,
            };
            g.measure();
            self.bytes += g.bytes;
            self.done.push_back(g);
        }
        self.open = kind == Kind::InsertWord;
        while self.done.len() > 1 && (self.done.len() > MAX_GROUPS || self.bytes > MAX_BYTES) {
            if let Some(g) = self.done.pop_front() {
                self.bytes -= g.bytes;
            }
        }
    }

    /// Revert the newest group; false when there is none.
    pub(crate) fn undo(&mut self, buf: &mut Buffer) -> bool {
        self.open = false;
        let Some(g) = self.done.pop_back() else {
            return false;
        };
        buf.rewind(
            &g.splices,
            false,
            g.tokens.as_deref().map(|t| t.0.as_slice()),
            g.before,
        );
        self.undone.push(g);
        true
    }

    /// Re-apply the last undone group; false when there is none.
    pub(crate) fn redo(&mut self, buf: &mut Buffer) -> bool {
        self.open = false;
        let Some(g) = self.undone.pop() else {
            return false;
        };
        buf.rewind(
            &g.splices,
            true,
            g.tokens.as_deref().map(|t| t.1.as_slice()),
            g.after,
        );
        self.done.push_back(g);
        true
    }

    /// Groups that can be undone / redone.
    pub(crate) fn depth(&self) -> (usize, usize) {
        (self.done.len(), self.undone.len())
    }

    /// Assert the bounds and the byte accounting.
    pub(crate) fn check(&self) {
        let sum: usize = self.done.iter().chain(&self.undone).map(|g| g.bytes).sum();
        assert_eq!(sum, self.bytes, "undo byte accounting");
        assert!(
            self.done.len() + self.undone.len() <= MAX_GROUPS || self.done.len() <= 1,
            "undo groups unbounded"
        );
        assert!(
            self.bytes <= MAX_BYTES || self.done.len() + self.undone.len() <= 1,
            "undo bytes unbounded: {}",
            self.bytes
        );
        for g in self.done.iter().chain(&self.undone) {
            let mut m = g.clone();
            m.measure();
            assert_eq!(m.bytes, g.bytes, "group bytes");
        }
    }
}
