//! The kill ring: killed text, newest first, for yank / yank-pop.

use alloc::collections::VecDeque;
use alloc::string::String;

/// Entries kept.
pub const MAX_KILLS: usize = 32;
/// Bytes kept across entries (the newest is always kept).
pub const MAX_KILL_BYTES: usize = 1 << 20;

/// Killed text, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct KillRing {
    entries: VecDeque<String>,
    bytes: usize,
}

impl KillRing {
    /// Remember `text`; `join` (the previous action was a kill too) extends
    /// the newest entry, at its start if `text` was killed backwards, instead
    /// of starting a new one.
    pub(crate) fn kill(&mut self, text: String, before: bool, join: bool) {
        self.bytes += text.len();
        match self.entries.front_mut() {
            Some(top) if join && before => top.insert_str(0, &text),
            Some(top) if join => top.push_str(&text),
            _ => self.entries.push_front(text),
        }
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
