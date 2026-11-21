//! Recall of accepted lines: Up / Down step through them, and the line that
//! was being edited when recall began comes back past the newest one.

use super::buffer::Dir;

/// Accepted lines, oldest first, and where recall stands.
#[derive(Debug, Default)]
pub(crate) struct History {
    entries: Vec<String>,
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

    /// Remember an accepted line, unless empty or a repeat of the newest.
    pub(crate) fn push(&mut self, line: impl AsRef<str>) {
        let line = line.as_ref();
        if !line.is_empty() && self.entries.last().is_none_or(|last| last != line) {
            self.entries.push(line.to_owned());
        }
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
}
