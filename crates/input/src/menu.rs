//! Suggestions from [`Helper::suggest`](crate::Helper::suggest) and the list
//! state: selection and first visible row.

use super::buffer::Dir;

/// Most suggestion rows shown at once (also capped by the terminal height).
pub(crate) const MAX_ROWS: usize = 6;

/// One entry of the suggestion list.
///
/// ```
/// let s = input::Suggestion::new("@src/deep/main.rs ")
///     .label("main.rs")
///     .detail("src/deep/")
///     .token("@main.rs");
/// assert_eq!(s.insert, "@src/deep/main.rs ");
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Suggestion {
    /// Replaces `line[start..cursor]` when accepted.
    pub insert: String,
    /// Main text in the list (a file name, a command).
    pub label: String,
    /// Dimmed text after the label (the folder); trimmed from the left with
    /// `…` when the row is too narrow.
    pub detail: String,
    /// Byte offsets of `label` characters to emphasize (matched characters).
    pub label_marks: Vec<usize>,
    /// Byte offsets of `detail` characters to emphasize.
    pub detail_marks: Vec<usize>,
    /// Once accepted, paint the inserted text (without trailing whitespace) as
    /// this atomic token: `@main.rs` for `@src/deep/main.rs`. The line keeps
    /// the full text.
    pub token: Option<String>,
}

impl Suggestion {
    /// A suggestion inserting `insert`, labelled with it (trailing whitespace
    /// trimmed).
    pub fn new(insert: impl Into<String>) -> Self {
        let insert = insert.into();
        Self {
            label: insert.trim_end().to_owned(),
            insert,
            ..Self::default()
        }
    }

    /// Set [`Suggestion::label`].
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// Set [`Suggestion::detail`].
    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    /// Set [`Suggestion::label_marks`] and [`Suggestion::detail_marks`].
    #[must_use]
    pub fn marks(mut self, label: Vec<usize>, detail: Vec<usize>) -> Self {
        self.label_marks = label;
        self.detail_marks = detail;
        self
    }

    /// Set [`Suggestion::token`].
    #[must_use]
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }
}

#[derive(Debug, Default)]
pub(crate) struct Menu {
    /// Accepting replaces `line[start..cursor]`.
    pub(crate) start: usize,
    pub(crate) items: Vec<Suggestion>,
    sel: usize,
    top: usize,
}

impl Menu {
    pub(crate) const fn new() -> Self {
        Self {
            start: 0,
            items: Vec::new(),
            sel: 0,
            top: 0,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        !self.items.is_empty()
    }

    pub(crate) fn close(&mut self) {
        self.items.clear();
        self.sel = 0;
        self.top = 0;
    }

    /// Selection one step in `dir`, wrapping at the ends.
    pub(crate) fn step(&mut self, dir: Dir) {
        let n = self.items.len().max(1);
        self.sel = match dir {
            Dir::Up => (self.sel + n - 1) % n,
            Dir::Down => (self.sel + 1) % n,
        };
    }

    /// `(selected index, count)` for a position hint.
    pub(crate) fn position(&self) -> (usize, usize) {
        (self.sel, self.items.len())
    }

    /// The selected suggestion, moved out (the list is recomputed after it is
    /// inserted anyway).
    pub(crate) fn take_selected(&mut self) -> Suggestion {
        let pick = self
            .items
            .get_mut(self.sel)
            .map_or_else(Suggestion::default, std::mem::take);
        self.close();
        pick
    }

    /// Visible `(suggestion, selected)` for a window of `rows`, scrolled only
    /// as far as needed to keep the selection in view.
    pub(crate) fn visible(&mut self, rows: usize) -> impl Iterator<Item = (&Suggestion, bool)> {
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + rows {
            self.top = self.sel + 1 - rows;
        }
        let sel = self.sel;
        self.items
            .iter()
            .enumerate()
            .skip(self.top)
            .take(rows)
            .map(move |(i, s)| (s, i == sel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(n: usize) -> Menu {
        Menu {
            items: (0..n).map(|i| Suggestion::new(i.to_string())).collect(),
            ..Menu::default()
        }
    }

    fn shown(m: &mut Menu, rows: usize) -> Vec<String> {
        m.visible(rows)
            .map(|(s, sel)| {
                if sel {
                    format!("[{}]", s.label)
                } else {
                    s.label.clone()
                }
            })
            .collect()
    }

    #[test]
    fn selection_wraps_and_window_follows() {
        let mut m = menu(5);
        assert_eq!(shown(&mut m, 3), ["[0]", "1", "2"]);
        m.step(Dir::Up);
        assert_eq!(shown(&mut m, 3), ["2", "3", "[4]"], "wrapped to the last");
        m.step(Dir::Down);
        assert_eq!(shown(&mut m, 3), ["[0]", "1", "2"], "wrapped to the first");
        m.step(Dir::Down);
        m.step(Dir::Down);
        m.step(Dir::Down);
        assert_eq!(shown(&mut m, 3), ["1", "2", "[3]"], "scrolls one at a time");
        assert_eq!(m.position(), (3, 5));
        assert_eq!(m.take_selected().insert, "3");
        assert!(!m.is_open(), "accepting closes");
    }

    #[test]
    fn new_labels_without_trailing_space() {
        let s = Suggestion::new("@a.rs ");
        assert_eq!((s.insert.as_str(), s.label.as_str()), ("@a.rs ", "@a.rs"));
        assert_eq!(s.token, None);
    }
}
