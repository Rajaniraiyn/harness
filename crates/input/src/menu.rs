//! Suggestion list state: candidates from [`Helper::suggest`](crate::Helper::suggest),
//! the selection, and the first visible row.

use super::buffer::Dir;

/// Most suggestion rows shown at once (also capped by the terminal height).
pub(crate) const MAX_ROWS: usize = 6;

#[derive(Debug, Default)]
pub(crate) struct Menu {
    /// Accepting replaces `line[start..cursor]`.
    pub(crate) start: usize,
    pub(crate) items: Vec<String>,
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

    /// The selected candidate, moved out (the list is recomputed after it is
    /// inserted anyway).
    pub(crate) fn take_selected(&mut self) -> String {
        let pick = self
            .items
            .get_mut(self.sel)
            .map_or_else(String::new, std::mem::take);
        self.close();
        pick
    }

    /// Visible `(item, selected)` for a window of `rows`, scrolled only
    /// as far as needed to keep the selection in view.
    pub(crate) fn visible(&mut self, rows: usize) -> impl Iterator<Item = (&str, bool)> {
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
            .map(move |(i, s)| (s.as_str(), i == sel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(n: usize) -> Menu {
        Menu {
            items: (0..n).map(|i| i.to_string()).collect(),
            ..Menu::default()
        }
    }

    fn shown(m: &mut Menu, rows: usize) -> Vec<String> {
        m.visible(rows)
            .map(|(s, sel)| if sel { format!("[{s}]") } else { s.to_owned() })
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
        assert_eq!(m.take_selected(), "3");
        assert!(!m.is_open(), "accepting closes");
    }
}
