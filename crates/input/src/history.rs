//! Recall of accepted lines: Up / Down step through them, and the line that
//! was being edited when recall began comes back past the newest one.

use super::buffer::Dir;

/// Entries kept: a long-lived agent session must not grow without bound.
const MAX_ENTRIES: usize = 1000;
/// Bytes kept across entries (the newest is always kept, whatever its size).
const MAX_BYTES: usize = 1 << 20;

/// Accepted lines, oldest first, and where recall stands.
#[derive(Debug, Default)]
pub(crate) struct History {
    entries: Vec<String>,
    /// Total length of `entries`.
    bytes: usize,
    /// The entry shown; `entries.len()` is the draft.
    at: usize,
    /// The line being edited when recall began.
    draft: String,
}

impl History {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// A new line: recall starts again from the newest entry.
    pub(crate) fn rewind(&mut self) {
        self.at = self.entries.len();
        self.draft.clear();
    }

    /// Remember an accepted line, unless empty or a repeat of the newest;
    /// the oldest go once over [`MAX_ENTRIES`] or [`MAX_BYTES`].
    pub(crate) fn push(&mut self, line: &str) {
        if line.is_empty() || self.entries.last().is_some_and(|last| last == line) {
            return;
        }
        self.entries.push(line.to_owned());
        self.bytes += line.len();
        let mut drop = 0;
        while drop + 1 < self.entries.len()
            && (self.entries.len() - drop > MAX_ENTRIES || self.bytes > MAX_BYTES)
        {
            self.bytes -= self.entries[drop].len();
            drop += 1;
        }
        self.entries.drain(..drop);
        self.at = self.at.saturating_sub(drop);
    }

    /// The line one step in `dir` from the one shown (`None` past either
    /// end). `editing` is what the buffer holds now: kept as the draft when
    /// recall leaves it.
    pub(crate) fn step(&mut self, dir: Dir, editing: &str) -> Option<&str> {
        match dir {
            Dir::Up => {
                if self.at == 0 {
                    return None;
                }
                if self.at == self.entries.len() {
                    self.draft.clear();
                    self.draft.push_str(editing);
                }
                self.at -= 1;
            }
            Dir::Down => {
                if self.at >= self.entries.len() {
                    return None;
                }
                self.at += 1;
            }
        }
        Some(self.entries.get(self.at).unwrap_or(&self.draft))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_through_entries_and_back_to_the_draft() {
        let mut h = History::default();
        for line in ["a", "", "b", "b"] {
            h.push(line);
        }
        assert_eq!(h.len(), 2, "no empty lines, no repeats");
        h.rewind();
        assert_eq!(h.step(Dir::Down, "typing"), None, "nothing newer");
        assert_eq!(h.step(Dir::Up, "typing"), Some("b"), "newest first");
        assert_eq!(h.step(Dir::Up, "b"), Some("a"), "then older");
        assert_eq!(h.step(Dir::Up, "a"), None, "oldest reached");
        assert_eq!(h.step(Dir::Down, "a"), Some("b"), "newer again");
        assert_eq!(h.step(Dir::Down, "b"), Some("typing"), "the draft is back");
        assert_eq!(h.step(Dir::Down, "typing"), None, "past the draft");
        h.rewind();
        assert_eq!(
            h.step(Dir::Up, "next"),
            Some("b"),
            "a new line recalls from the newest"
        );
        assert_eq!(h.step(Dir::Down, "b"), Some("next"), "with its own draft");
    }

    #[test]
    fn oldest_entries_go_past_the_budget() {
        let mut h = History::default();
        for i in 0..MAX_ENTRIES + 5 {
            h.push(&i.to_string());
        }
        assert_eq!(h.len(), MAX_ENTRIES);
        assert_eq!(h.entries[0], "5", "oldest dropped");
        let big = "x".repeat(MAX_BYTES / 2 + 1);
        h.push(&big);
        h.push(&format!("{big}y"));
        assert_eq!(h.len(), 1, "bytes bound: only the newest fits");
        h.push(&"z".repeat(2 * MAX_BYTES));
        assert_eq!(h.len(), 1, "the newest stays, however long");
        assert_eq!(h.bytes, 2 * MAX_BYTES);
    }
}
