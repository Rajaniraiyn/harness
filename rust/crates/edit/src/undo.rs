//! Grouped undo / redo over the buffer's changes.
//!
//! A group is what one Undo reverts: consecutive inserts of word characters
//! at the cursor coalesce into one group; every other edit is its own group.
//! Each group restores the text, the tokens and the cursor from before it.
//! Memory is bounded by [`MAX_GROUPS`] and [`MAX_BYTES`] (the newest group is
//! always kept, however large).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::buffer::{Buffer, Change, Side};

/// Undo groups kept.
pub const MAX_GROUPS: usize = 1000;
/// Bytes kept across groups (approximate: text plus a fixed overhead each).
pub const MAX_BYTES: usize = 2 << 20;
const GROUP_OVERHEAD: usize = 64;
const TOKEN_OVERHEAD: usize = 32;

/// What differs before and after it, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Group {
    at: usize,
    was: Side,
    now: Side,
}

impl Group {
    fn bytes(&self) -> usize {
        let side = |s: &Side| {
            let labels = s.tokens.iter().map(|t| t.label.len() + TOKEN_OVERHEAD);
            s.text.len() + labels.sum::<usize>()
        };
        GROUP_OVERHEAD + side(&self.was) + side(&self.now)
    }
}

/// The undo and redo stacks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Undo {
    done: VecDeque<Group>,
    undone: Vec<Group>,
    /// The newest group is a run of word characters that goes on.
    open: bool,
    /// Of all groups.
    bytes: usize,
}

impl Undo {
    /// No further edit joins the newest group.
    pub(crate) fn seal(&mut self) {
        self.open = false;
    }

    /// Record `change`, which made `buf` what it is. `word`: a word character
    /// was typed.
    pub(crate) fn record(&mut self, word: bool, change: Change, buf: &Buffer) {
        let gone = self.undone.drain(..).map(|g| g.bytes());
        self.bytes -= gone.sum::<usize>();
        let mut group = Group {
            at: change.at,
            was: change.was,
            now: Side {
                text: change.inserted,
                tokens: buf.tokens().to_vec(),
                cursor: buf.cursor(),
            },
        };
        // (Not behind a character that the last one became a part of.)
        if core::mem::replace(&mut self.open, word)
            && word
            && let Some(mut run) = self
                .done
                .pop_back_if(|g| g.at + g.now.text.len() == group.at)
        {
            self.bytes -= run.bytes();
            run.now.text.push_str(&group.now.text);
            group.now.text = run.now.text;
            (group.at, group.was) = (run.at, run.was);
        }
        self.bytes += group.bytes();
        self.done.push_back(group);
        while self.done.len() > 1 && (self.done.len() > MAX_GROUPS || self.bytes > MAX_BYTES) {
            if let Some(g) = self.done.pop_front() {
                self.bytes -= g.bytes();
            }
        }
    }

    /// Revert the newest group; false when there is none.
    pub(crate) fn undo(&mut self, buf: &mut Buffer) -> bool {
        let Some(g) = self.done.pop_back() else {
            return false;
        };
        buf.turn(g.at, &g.now, &g.was);
        self.undone.push(g);
        true
    }

    /// Re-apply the last undone group; false when there is none.
    pub(crate) fn redo(&mut self, buf: &mut Buffer) -> bool {
        let Some(g) = self.undone.pop() else {
            return false;
        };
        buf.turn(g.at, &g.was, &g.now);
        self.done.push_back(g);
        true
    }

    /// Groups that can be undone / redone.
    pub(crate) fn depth(&self) -> (usize, usize) {
        (self.done.len(), self.undone.len())
    }

    /// Assert the bounds and the byte accounting.
    pub(crate) fn check(&self) {
        let sum: usize = self.done.iter().chain(&self.undone).map(Group::bytes).sum();
        assert_eq!(sum, self.bytes, "undo byte accounting");
        let n = self.done.len() + self.undone.len();
        assert!(
            n <= MAX_GROUPS || self.done.len() <= 1,
            "undo groups unbounded"
        );
        assert!(
            self.bytes <= MAX_BYTES || n <= 1,
            "undo bytes unbounded: {}",
            self.bytes
        );
    }
}
