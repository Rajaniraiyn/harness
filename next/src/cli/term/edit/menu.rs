//! The mention menu: the host's items, the selection, and their rows below the draft.

use super::layout::cells;
use super::{Dir, Frame, MenuItem, Row, Style, graphemes};

/// Most rows shown at once.
const MAX_ROWS: usize = 6;

/// Between the label and its detail.
const GAP: &str = "  ";

/// The items the host answered with, the selected one and the first one shown.
#[derive(Clone, Debug, Default)]
pub(super) struct Menu {
    items: Vec<MenuItem>,
    sel: usize,
    top: usize,
}

impl Menu {
    pub(super) fn is_open(&self) -> bool {
        !self.items.is_empty()
    }

    /// Shows `items`, the first selected.
    pub(super) fn set(&mut self, items: impl IntoIterator<Item = MenuItem>) {
        self.items.clear();
        self.items.extend(items);
        (self.sel, self.top) = (0, 0);
    }

    pub(super) fn close(&mut self) {
        self.set([]);
    }

    pub(super) fn selected(&self) -> Option<&MenuItem> {
        self.items.get(self.sel)
    }

    /// Selects one item in `dir`, wrapping at the ends, and scrolls only as far as needed.
    pub(super) fn step(&mut self, dir: Dir) {
        let n = self.items.len().max(1);
        self.sel = match dir {
            Dir::Up => (self.sel + n - 1) % n,
            Dir::Down => (self.sel + 1) % n,
        };
        self.top = self
            .top
            .clamp((self.sel + 1).saturating_sub(MAX_ROWS), self.sel);
    }

    /// Appends one row per visible item to `frame`, none wider than `cols`.
    pub(super) fn render(&self, cols: usize, frame: &mut Frame) {
        let visible = self.items.iter().enumerate().skip(self.top).take(MAX_ROWS);
        for (i, item) in visible {
            let row = frame.push_row();
            if i == self.sel {
                item.paint(row, cols, Style::MENU_SEL, Style::MENU_SEL);
            } else {
                item.paint(row, cols, Style::MENU, Style::DIM);
            }
        }
    }
}

impl MenuItem {
    /// One row: ` label  detail`, the label's matched characters marked, the detail trimmed
    /// from the left with `…` when the row is too narrow.
    fn paint(&self, row: &mut Row, cols: usize, text: Style, detail: Style) {
        let mut used = push(row, " ", text, cols, &[]);
        used += push(row, &self.label, text, cols - used, &self.marks);
        if !self.detail.is_empty() && cols - used > GAP.len() {
            used += push(row, GAP, detail, cols - used, &[]);
            let shown = trim_left(&self.detail, cols - used);
            push(row, &shown, detail, cols - used, &[]);
        }
    }
}

/// Appends `s` to `row` within `room` columns (control characters made safe, the characters
/// at `marks` styled [`Style::MATCH`]); returns the columns used.
fn push(row: &mut Row, s: &str, style: Style, room: usize, marks: &[u32]) -> usize {
    let (mut used, mut at) = (0, 0);
    for g in graphemes(s) {
        let n = g.chars().count();
        let marked = marks.iter().any(|&m| (at..at + n).contains(&(m as usize)));
        at += n;
        for (cell, w) in cells(g) {
            if used + w > room {
                return used;
            }
            row.push(cell, if marked { Style::MATCH } else { style });
            used += w;
        }
    }
    used
}

/// `s` as it is when it fits `room` columns, else its tail behind a `…`.
fn trim_left(s: &str, room: usize) -> String {
    let columns = |g: &str| cells(g).map(|(_, w)| w).sum::<usize>();
    let kept: Vec<&str> = graphemes(s).collect();
    if kept.iter().map(|g| columns(g)).sum::<usize>() <= room {
        return s.to_owned();
    }
    let mut width = 1;
    let start = kept
        .iter()
        .rposition(|g| {
            width += columns(g);
            width > room
        })
        .map_or(0, |i| i + 1);
    format!("…{}", kept[start..].concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::term::edit::width;

    fn item(label: &str, detail: &str, marks: &[u32]) -> MenuItem {
        MenuItem {
            id: 0,
            label: label.into(),
            detail: detail.into(),
            marks: marks.into(),
            descends: false,
        }
    }

    fn menu(n: usize) -> Menu {
        let mut m = Menu::default();
        m.set((0..n).map(|i| item(&i.to_string(), "", &[])));
        m
    }

    fn texts(m: &Menu, cols: usize) -> Vec<String> {
        let mut frame = Frame::default();
        m.render(cols, &mut frame);
        frame
            .rows()
            .map(|r| r.runs().map(|(t, _)| t).collect())
            .collect()
    }

    fn label(m: &Menu) -> Option<&str> {
        m.selected().map(|i| &*i.label)
    }

    #[test]
    fn selection_wraps_and_window_follows() {
        let mut m = menu(8);
        assert_eq!(texts(&m, 20), [" 0", " 1", " 2", " 3", " 4", " 5"]);
        m.step(Dir::Up);
        assert_eq!(label(&m), Some("7"), "wrapped to the last");
        assert_eq!(texts(&m, 20), [" 2", " 3", " 4", " 5", " 6", " 7"]);
        m.step(Dir::Down);
        assert_eq!(label(&m), Some("0"), "wrapped to the first");
        assert_eq!(texts(&m, 20)[0], " 0");
        for _ in 0..6 {
            m.step(Dir::Down);
        }
        assert_eq!(
            texts(&m, 20),
            [" 1", " 2", " 3", " 4", " 5", " 6"],
            "one at a time"
        );
        m.close();
        assert!(!m.is_open() && texts(&m, 20).is_empty());
        m.step(Dir::Down);
        assert_eq!(label(&m), None, "nothing to select");
    }

    #[test]
    fn rows_style_selection_marks_and_detail() {
        let mut m = Menu::default();
        m.set([
            item("main.rs", "src/deep/", &[0, 1]),
            item("lib.rs", "", &[]),
        ]);
        let runs = |m: &Menu, i: usize| {
            let mut frame = Frame::default();
            m.render(30, &mut frame);
            let row = frame.rows().nth(i).expect("row");
            row.runs()
                .map(|(t, s)| (t.to_owned(), s))
                .collect::<Vec<_>>()
        };
        let run = |t: &str, s| (t.to_owned(), s);
        assert_eq!(
            runs(&m, 0),
            [
                run(" ", Style::MENU_SEL),
                run("ma", Style::MATCH),
                run("in.rs  src/deep/", Style::MENU_SEL)
            ]
        );
        assert_eq!(runs(&m, 1), [run(" lib.rs", Style::MENU)]);
        m.step(Dir::Down);
        assert_eq!(
            runs(&m, 0),
            [
                run(" ", Style::MENU),
                run("ma", Style::MATCH),
                run("in.rs", Style::MENU),
                run("  src/deep/", Style::DIM)
            ]
        );
    }

    #[test]
    fn rows_never_exceed_the_width() {
        let mut m = Menu::default();
        m.set([
            item("a-rather-long-file-name.rs", "some/long/folder/", &[]),
            item("你好你好你好", "x", &[]),
            item("tab\tand\u{1b}esc", "", &[]),
        ]);
        for cols in 0..40 {
            for text in texts(&m, cols) {
                let w: usize = graphemes(&text).map(width).sum();
                assert!(w <= cols, "{w} > {cols}: {text:?}");
                assert!(!text.chars().any(char::is_control), "{text:?}");
            }
        }
        assert_eq!(
            texts(&m, 20)[0],
            " a-rather-long-file-",
            "the label is clipped, no room for a detail"
        );
        m.set([item("main.rs", "some/long/folder/", &[])]);
        assert_eq!(texts(&m, 20)[0], " main.rs  …g/folder/");
    }

    #[test]
    fn detail_trims_from_the_left() {
        assert_eq!(trim_left("src/deep/", 20), "src/deep/");
        assert_eq!(trim_left("src/deep/", 6), "…deep/");
        assert_eq!(trim_left("src/deep/", 1), "…");
    }
}
