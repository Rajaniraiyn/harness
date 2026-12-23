//! The kill ring: killed text, newest first, for yank / yank-pop.

use alloc::borrow::ToOwned as _;
use alloc::collections::VecDeque;
use alloc::string::String;

/// Entries kept.
pub const MAX_KILLS: usize = 32;
/// Bytes kept across entries (the newest is always kept).
pub const MAX_KILL_BYTES: usize = 1 << 20;

/// Which side of the newest entry a consecutive kill joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    /// Killed backwards: goes before the newest entry.
    Before,
    /// Killed forwards: goes after it.
    After,
}

/// Killed text, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct KillRing {
    entries: VecDeque<String>,
    bytes: usize,
}

impl KillRing {
    /// Remember `text`; `join` (the previous action was a kill too) extends
    /// the newest entry on `side` instead of starting a new one.
    pub(crate) fn kill(&mut self, text: &str, side: Side, join: bool) {
        if text.is_empty() {
            return;
        }
        match self.entries.front_mut() {
            Some(top) if join => match side {
                Side::Before => top.insert_str(0, text),
                Side::After => top.push_str(text),
            },
            _ => self.entries.push_front(text.to_owned()),
        }
        self.bytes += text.len();
        while self.entries.len() > 1
            && (self.entries.len() > MAX_KILLS || self.bytes > MAX_KILL_BYTES)
        {
            if let Some(old) = self.entries.pop_back() {
                self.bytes -= old.len();
            }
        }
    }

    /// Entry `i` counting from the newest (wrapping), if any.
    pub(crate) fn get(&self, i: usize) -> Option<&str> {
        let n = self.entries.len();
        (n > 0).then(|| self.entries[i % n].as_str())
    }

    /// Number of entries.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Assert bounds and accounting.
    pub(crate) fn check(&self) {
        assert_eq!(
            self.entries.iter().map(String::len).sum::<usize>(),
            self.bytes,
            "kill ring bytes"
        );
        assert!(self.entries.len() <= MAX_KILLS, "kill ring entries");
        assert!(
            self.bytes <= MAX_KILL_BYTES || self.entries.len() == 1,
            "kill ring bytes bound"
        );
        assert!(
            self.entries
                .iter()
                .all(|e| !e.is_empty() && !e.contains('\r')),
            "kill ring entry empty or has \\r"
        );
    }
}
