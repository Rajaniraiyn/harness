//! Recall of submitted drafts: Up / Down step through them, and the draft that was being
//! edited when recall began comes back past the newest one.

use super::Dir;
use super::buffer::Buffer;

/// Entries kept: a long-lived session must not grow without bound.
const MAX_ENTRIES: usize = 1000;
/// Bytes kept across entries (the newest is always kept, whatever its size).
const MAX_BYTES: usize = 1 << 20;

/// Submitted drafts, oldest first, and where recall stands.
#[derive(Clone, Debug, Default)]
pub(super) struct History {
    entries: Vec<String>,
    /// Total length of `entries`.
    bytes: usize,
    /// The entry shown; `entries.len()` is the draft.
    at: usize,
    /// The draft being edited when recall began.
    draft: Option<Buffer>,
}

impl History {
    /// The entries, oldest first.
    #[cfg(test)]
    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.entries.iter().map(String::as_str)
    }

    /// Ends a recall: the next Up starts again from the newest entry.
    pub(super) fn reset(&mut self) {
        self.draft = None;
        self.at = self.entries.len();
    }

    /// Remembers a submitted draft, unless empty or a repeat of the newest; the oldest go
    /// once over [`MAX_ENTRIES`] or [`MAX_BYTES`]. Recall starts again from the newest.
    pub(super) fn push(&mut self, entry: &str) {
        self.draft = None;
        if !entry.is_empty() && self.entries.last().is_none_or(|last| last != entry) {
            self.entries.push(entry.to_owned());
            self.bytes += entry.len();
        }
        let mut drop = 0;
        while drop + 1 < self.entries.len()
            && (self.entries.len() - drop > MAX_ENTRIES || self.bytes > MAX_BYTES)
        {
            self.bytes -= self.entries[drop].len();
            drop += 1;
        }
        self.entries.drain(..drop);
        self.at = self.entries.len();
    }

    /// The draft one step in `dir` from the one shown (`None` past either end). `editing` is
    /// what the editor holds now: kept when recall leaves it.
    pub(super) fn step(&mut self, dir: Dir, editing: &Buffer) -> Option<Buffer> {
        match dir {
            Dir::Up if self.at > 0 => {
                if self.at == self.entries.len() {
                    self.draft = Some(editing.clone());
                }
                self.at -= 1;
            }
            Dir::Down if self.at < self.entries.len() => self.at += 1,
            _ => return None,
        }
        Some(self.entries.get(self.at).map_or_else(
            || self.draft.take().unwrap_or_default(),
            |e| Buffer::from_text(e),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(b: Option<Buffer>) -> Option<String> {
        b.map(|mut b| b.take().0)
    }

    #[test]
    fn steps_through_entries_and_back_to_the_draft() {
        let mut h = History::default();
        for line in ["a", "", "b", "b"] {
            h.push(line);
        }
        assert_eq!(
            h.iter().collect::<Vec<_>>(),
            ["a", "b"],
            "no empty lines, no repeats"
        );
        let typing = Buffer::from_text("typing");
        assert_eq!(text(h.step(Dir::Down, &typing)), None, "nothing newer");
        assert_eq!(
            text(h.step(Dir::Up, &typing)),
            Some("b".into()),
            "newest first"
        );
        let b = Buffer::from_text("b");
        assert_eq!(text(h.step(Dir::Up, &b)), Some("a".into()), "then older");
        let a = Buffer::from_text("a");
        assert_eq!(text(h.step(Dir::Up, &a)), None, "oldest reached");
        assert_eq!(text(h.step(Dir::Down, &a)), Some("b".into()), "newer again");
        assert_eq!(
            text(h.step(Dir::Down, &b)),
            Some("typing".into()),
            "the draft is back"
        );
        assert_eq!(text(h.step(Dir::Down, &typing)), None, "past the draft");
        h.push("");
        let next = Buffer::from_text("next");
        assert_eq!(
            text(h.step(Dir::Up, &next)),
            Some("b".into()),
            "a new line recalls from the newest"
        );
        assert_eq!(
            text(h.step(Dir::Down, &b)),
            Some("next".into()),
            "with its own draft"
        );
    }

    #[test]
    fn oldest_entries_go_past_the_budget() {
        let mut h = History::default();
        for i in 0..MAX_ENTRIES + 5 {
            h.push(&i.to_string());
        }
        assert_eq!(h.entries.len(), MAX_ENTRIES);
        assert_eq!(h.entries[0], "5", "oldest dropped");
        let big = "x".repeat(MAX_BYTES / 2 + 1);
        h.push(&big);
        h.push(&format!("{big}y"));
        assert_eq!(h.entries.len(), 1, "bytes bound: only the newest fits");
        h.push(&"z".repeat(2 * MAX_BYTES));
        assert_eq!(h.entries.len(), 1, "the newest stays, however long");
        assert_eq!(h.bytes, 2 * MAX_BYTES);
    }
}
