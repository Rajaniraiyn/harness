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

/// The open suggestion list. It is never empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Menu {
    /// What the items were computed for.
    pub(crate) key: SuggestKey,
    start: usize,
    items: Vec<Suggestion>,
    sel: usize,
    top: usize,
}

impl Menu {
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

    pub(crate) fn new(key: SuggestKey, start: usize, items: Vec<Suggestion>) -> Option<Self> {
        (!items.is_empty()).then_some(Self {
            key,
            start,
            items,
            sel: 0,
            top: 0,
        })
    }

    /// Select item `sel` (clamped).
    pub(crate) fn select(&mut self, sel: usize, rows: usize) {
        self.sel = sel.min(self.items.len() - 1);
        self.follow(rows);
    }

    /// Selection one step up or down, wrapping at the ends.
    pub(crate) fn step(&mut self, up: bool, rows: usize) {
        self.select(step_sel(self.sel, self.items.len(), up), rows);
    }

    /// Scroll a window of `rows` only as far as needed to show the selection.
    pub(crate) fn follow(&mut self, rows: usize) {
        self.top = follow_top(self.sel, self.top, rows);
    }

    /// The selected item.
    pub(crate) fn into_selected(mut self) -> Suggestion {
        self.items.swap_remove(self.sel)
    }

    /// Assert invariant 18: `sel < len`, `top ≤ sel < top + rows`.
    ///
    /// # Panics
    /// When an invariant is broken (a bug).
    pub(crate) fn check(&self, rows: usize) {
        let (sel, top, n) = (self.sel, self.top, self.items.len());
        assert!((1..=MAX_ROWS).contains(&rows), "menu rows {rows}");
        assert!(sel < n, "menu selection {sel} of {n}");
        assert!(
            top <= sel && sel < top + rows,
            "menu window {top}..+{rows} misses {sel}"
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
