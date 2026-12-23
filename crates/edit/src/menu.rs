//! Suggestions and the list state: selection and first visible row.

use crate::editor::SuggestKey;
use alloc::borrow::ToOwned as _;
use alloc::string::String;
use alloc::vec::Vec;

/// Most suggestion rows shown at once (the painter may show fewer).
pub const MAX_ROWS: usize = 6;

/// One entry of the suggestion list.
///
/// ```
/// let s = edit::Suggestion::new("@src/deep/main.rs ")
///     .label("main.rs")
///     .detail("src/deep/")
///     .token("@main.rs");
/// assert_eq!(s.insert, "@src/deep/main.rs ");
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Suggestion {
    /// Replaces `text[start..cursor]` when accepted.
    pub insert: String,
    /// Main text in the list (a file name, a command).
    pub label: String,
    /// Dimmed text after the label (the folder).
    pub detail: String,
    /// Byte offsets of `label` characters to emphasize.
    pub label_marks: Vec<usize>,
    /// Byte offsets of `detail` characters to emphasize.
    pub detail_marks: Vec<usize>,
    /// Once accepted, the inserted text (minus trailing whitespace) becomes
    /// an atomic token painted as this label.
    pub token: Option<String>,
}

impl Suggestion {
    /// A suggestion inserting `insert`, labelled with it (trailing whitespace trimmed).
    pub fn new(insert: impl Into<String>) -> Self {
        let insert = insert.into();
        let label = insert.trim_end().to_owned();
        Self::labelled(insert, label)
    }

    /// A suggestion inserting `insert`, shown as `label`.
    pub fn labelled(insert: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            insert: insert.into(),
            label: label.into(),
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

    /// A folder (`insert` without trailing whitespace ends in `/`): Tab
    /// descends into it instead of attaching it.
    pub fn is_folder(&self) -> bool {
        self.insert.trim_end().ends_with('/')
    }
}

/// The suggestion list: open while it has items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Menu {
    /// What the items were computed for.
    key: Option<SuggestKey>,
    start: usize,
    items: Vec<Suggestion>,
    sel: usize,
    top: usize,
    rows: usize,
}

impl Default for Menu {
    fn default() -> Self {
        Self {
            key: None,
            start: 0,
            items: Vec::new(),
            sel: 0,
            top: 0,
            rows: MAX_ROWS,
        }
    }
}

impl Menu {
    /// Showing items.
    pub fn is_open(&self) -> bool {
        !self.items.is_empty()
    }

    /// Accepting replaces `text[start..cursor]`.
    pub fn start(&self) -> usize {
        self.start
    }

    /// All items.
    pub fn items(&self) -> &[Suggestion] {
        &self.items
    }

    /// Index of the selected item.
    pub fn selected(&self) -> usize {
        self.sel
    }

    /// Index of the first visible item.
    pub fn top(&self) -> usize {
        self.top
    }

    /// Window height in rows (1..=[`MAX_ROWS`]).
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Visible `(item, selected)` pairs.
    pub fn visible(&self) -> impl Iterator<Item = (&Suggestion, bool)> {
        let sel = self.sel;
        self.items
            .iter()
            .enumerate()
            .skip(self.top)
            .take(self.rows)
            .map(move |(i, s)| (s, i == sel))
    }

    pub(crate) fn key(&self) -> Option<SuggestKey> {
        self.key
    }

    pub(crate) fn open(&mut self, key: SuggestKey, start: usize, items: Vec<Suggestion>) {
        self.close();
        if !items.is_empty() {
            self.key = Some(key);
            self.start = start;
            self.items = items;
        }
    }

    pub(crate) fn close(&mut self) {
        self.key = None;
        self.items.clear();
        self.start = 0;
        self.sel = 0;
        self.top = 0;
    }

    /// Window height (clamped to 1..=[`MAX_ROWS`]); the window follows the selection.
    pub(crate) fn set_rows(&mut self, rows: usize) {
        self.rows = rows.clamp(1, MAX_ROWS);
        self.follow();
    }

    /// Selection one step up or down, wrapping at the ends.
    pub(crate) fn step(&mut self, up: bool) {
        self.sel = step_sel(self.sel, self.items.len(), up);
        self.follow();
    }

    /// Scroll only as far as needed to keep the selection in view.
    fn follow(&mut self) {
        self.top = follow_top(self.sel, self.top, self.rows);
    }

    /// The selected item, moved out; the menu closes.
    pub(crate) fn take_selected(&mut self) -> Suggestion {
        let pick = self.items.get_mut(self.sel).map_or_default(core::mem::take);
        self.close();
        pick
    }

    /// Assert invariant 18: `sel < len` when open, `top ≤ sel < top + rows`.
    ///
    /// # Panics
    /// When an invariant is broken (a bug).
    pub fn check(&self) {
        assert!(
            (1..=MAX_ROWS).contains(&self.rows),
            "menu rows {}",
            self.rows
        );
        if self.is_open() {
            assert!(
                self.sel < self.items.len(),
                "menu selection {} of {}",
                self.sel,
                self.items.len()
            );
            assert!(self.key.is_some(), "open menu without a key");
        } else {
            assert_eq!(
                (self.sel, self.top, self.key),
                (0, 0, None),
                "closed menu keeps state"
            );
        }
        assert!(
            self.top <= self.sel && self.sel < self.top + self.rows,
            "menu window {}..+{} misses {}",
            self.top,
            self.rows,
            self.sel
        );
    }
}

/// The selection one step up or down among `n` items, wrapping.
pub(crate) fn step_sel(sel: usize, n: usize, up: bool) -> usize {
    let n = n.max(1);
    let sel = sel % n;
    match (up, sel) {
        (true, 0) => n - 1,
        (true, s) => s - 1,
        (false, s) if s + 1 >= n => 0,
        (false, s) => s + 1,
    }
}

/// The first visible row after scrolling only as far as needed to show `sel`
/// in a window of `rows` (≥ 1).
pub(crate) fn follow_top(sel: usize, top: usize, rows: usize) -> usize {
    if sel < top {
        sel
    } else if sel - top >= rows {
        sel + 1 - rows
    } else {
        top
    }
}
