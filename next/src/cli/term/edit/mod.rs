//! A pure line editor: events in, [`Outcome`]s and a [`Frame`] out.
//!
//! No OS, no runtime, no `unsafe`: a GUI feeds [`Event`]s to [`Editor::event`] and renders
//! the [`Frame`] data from [`Editor::render`]; `tty::Term` does the same for a terminal.
//! Mentions (`@path`) are a conversation with the host: the editor reports a [`Query`], the
//! host answers with [`Editor::set_menu`] and, on acceptance, [`Editor::attach`]; both are
//! bound to a [`Revision`] so a stale answer is ignored.

mod bind;
mod buffer;
mod editor;
mod frame;
mod grapheme;
mod history;
mod layout;
mod menu;
pub(crate) mod vt;

use std::ops::{BitOr, BitOrAssign};

pub(crate) use editor::Editor;
pub(crate) use frame::{Frame, Row};
pub(crate) use grapheme::{graphemes, width};

/// A key, without modifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub(crate) enum KeyCode {
    /// A character key, already shifted / composed.
    Char(char),
    /// Enter / Return.
    Enter,
    /// Tab.
    Tab,
    /// Shift+Tab.
    BackTab,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// Escape.
    Esc,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Home.
    Home,
    /// End.
    End,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// A function key, `F(1)` is F1.
    F(u8),
}

/// A set of modifier keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Mods(u8);

impl Mods {
    /// No modifiers.
    pub(crate) const NONE: Mods = Mods(0);
    /// Shift.
    pub(crate) const SHIFT: Mods = Mods(1);
    /// Alt / Option.
    pub(crate) const ALT: Mods = Mods(2);
    /// Control.
    pub(crate) const CTRL: Mods = Mods(4);
    /// Super / Command / Windows.
    pub(crate) const SUPER: Mods = Mods(8);

    /// Whether every modifier in `other` is also in `self`.
    #[must_use]
    pub(crate) const fn contains(self, other: Mods) -> bool {
        self.0 & other.0 == other.0
    }

    /// The modifiers in `self` or `other`.
    #[must_use]
    pub(crate) const fn union(self, other: Mods) -> Mods {
        Mods(self.0 | other.0)
    }
}

impl BitOr for Mods {
    type Output = Mods;

    fn bitor(self, rhs: Mods) -> Mods {
        self.union(rhs)
    }
}

impl BitOrAssign for Mods {
    fn bitor_assign(&mut self, rhs: Mods) {
        *self = self.union(rhs);
    }
}

/// A key press: a code and the modifiers held with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    /// The key.
    pub(crate) code: KeyCode,
    /// The modifiers held.
    pub(crate) mods: Mods,
}

impl Key {
    /// A key with modifiers.
    #[must_use]
    pub(crate) const fn new(code: KeyCode, mods: Mods) -> Key {
        Key { code, mods }
    }
}

impl From<KeyCode> for Key {
    fn from(code: KeyCode) -> Key {
        Key::new(code, Mods::NONE)
    }
}

/// An input event for the editor.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Event {
    /// A key press.
    Key(Key),
    /// Bracketed paste: inserted as text, newlines kept.
    Paste(Box<str>),
    /// The viewport changed size.
    Resize {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// The window gained (`true`) or lost focus.
    Focus(bool),
}

/// A draft version; bumps on every draft change.
///
/// Answers to a [`Query`] carry the revision they answer; the editor ignores stale ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Revision(u64);

impl Revision {
    /// The counter value.
    #[must_use]
    pub(crate) const fn get(self) -> u64 {
        self.0
    }

    pub(crate) const fn zero() -> Revision {
        Revision(0)
    }

    pub(crate) fn bump(&mut self) {
        self.0 += 1;
    }
}

/// An open mention: the text typed after a trigger character.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Query {
    /// The draft revision this query was read from.
    pub(crate) rev: Revision,
    /// The trigger character, e.g. `'@'`.
    pub(crate) trigger: char,
    /// The text after the trigger, e.g. `"src/ma"`.
    pub(crate) text: Box<str>,
}

/// One entry of the mention menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuItem {
    /// The host's id for this item; returned in [`Outcome::Accepted`].
    pub(crate) id: u64,
    /// The text shown.
    pub(crate) label: Box<str>,
    /// Secondary text shown dimmed. For a folder (`descends`), the path of its parent,
    /// ending in `/`: Tab continues the query with `detail + label`.
    pub(crate) detail: Box<str>,
    /// Char offsets into `label` that matched the query, ascending.
    pub(crate) marks: Box<[u32]>,
    /// Whether Tab opens this item (a folder) instead of accepting it.
    pub(crate) descends: bool,
}

/// An indivisible atom in the draft: a file reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attachment {
    /// The host's id for the attachment.
    pub(crate) id: u64,
    /// What is submitted: the path.
    pub(crate) value: Box<str>,
    /// What is shown: the file name.
    pub(crate) display: Box<str>,
}

/// A submitted draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Submission {
    /// The draft text.
    pub(crate) text: Box<str>,
    /// The attachments in the draft, in order.
    pub(crate) attachments: Box<[Attachment]>,
}

/// What an event did, for the host to act on.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Outcome {
    /// Nothing to do.
    None,
    /// The frame changed: render again.
    Redraw,
    /// A mention opened or its text changed: answer with [`Editor::set_menu`].
    Query(Query),
    /// The mention closed: drop the menu.
    QueryClosed,
    /// The user accepted menu item `item`: answer with [`Editor::attach`] at `rev`.
    Accepted {
        /// The accepted [`MenuItem::id`].
        item: u64,
        /// The revision to attach at.
        rev: Revision,
    },
    /// The draft was submitted (and cleared).
    Submit(Submission),
    /// Ctrl+C on an empty draft.
    Interrupt,
    /// Ctrl+D on an empty draft.
    Eof,
}

/// A revision no longer current: the draft changed since the host's answer was computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stale;

/// How a run of text is styled; the renderer maps it to colors and attributes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Style(u16);

impl Style {
    /// The prompt.
    pub(crate) const PROMPT: Style = Style(1);
    /// Draft text (the default).
    pub(crate) const TEXT: Style = Style(0);
    /// The placeholder shown while the draft is empty.
    pub(crate) const PLACEHOLDER: Style = Style(2);
    /// An attachment atom.
    pub(crate) const ATOM: Style = Style(3);
    /// Characters of a menu label that matched the query.
    pub(crate) const MATCH: Style = Style(4);
    /// The selected menu row.
    pub(crate) const MENU_SEL: Style = Style(5);
    /// Secondary, dimmed text.
    pub(crate) const DIM: Style = Style(6);
    /// An unselected menu row.
    pub(crate) const MENU: Style = Style(7);
    /// Draft text inside the selection.
    pub(crate) const SELECTION: Style = Style(8);
}

/// A vertical direction: through rows, menu items or history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    Up,
    Down,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mods_combine() {
        let m = Mods::CTRL | Mods::SHIFT;
        assert!(m.contains(Mods::CTRL) && m.contains(Mods::SHIFT) && !m.contains(Mods::ALT));
        assert!(m.contains(Mods::NONE));
        let mut n = Mods::NONE;
        n |= Mods::SUPER;
        assert_eq!(n, Mods::SUPER);
    }

    #[test]
    fn key_from_code() {
        assert_eq!(
            Key::from(KeyCode::Enter),
            Key::new(KeyCode::Enter, Mods::NONE)
        );
    }

    #[test]
    fn default_style_is_text() {
        assert_eq!(Style::default(), Style::TEXT);
    }
}
