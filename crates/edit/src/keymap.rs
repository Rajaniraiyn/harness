//! Key events → editor actions (OS defaults plus emacs/readline muscle memory).
//!
//! Custom bindings: match the keys you care about and fall back to
//! [`default_action`].
//!
//! Additions over the reference keymap (all emacs/readline-like):
//!
//! | Key | Action |
//! |---|---|
//! | Ctrl+_ , Ctrl+/ , Ctrl+7 (terminals send `0x1f` for all three), Super+Z | [`Action::Undo`] |
//! | Ctrl+Shift+Z, Ctrl+Alt+_ / Ctrl+Alt+/ (emacs `C-M-_`), Super+Shift+Z | [`Action::Redo`] |
//! | Ctrl+W, Alt+Backspace, Ctrl+Backspace | [`Action::KillWordLeft`] |
//! | Alt+D, Alt+Delete, Ctrl+Delete | [`Action::KillWordRight`] |
//! | Ctrl+U, Super+Backspace / Ctrl+K, Super+Delete | [`Action::KillToLineStart`] / [`Action::KillToLineEnd`] |
//! | Ctrl+Y / Alt+Y | [`Action::Yank`] / [`Action::YankPop`] |
//! | Ctrl+T | [`Action::Transpose`] |
//! | Ctrl+R | [`Action::HistorySearch`] |
//! | Ctrl+G | [`Action::Dismiss`] (emacs abort: leaves search, hides the menu) |
//!
//! Ctrl+Z stays job control ([`Action::Suspend`]); Ctrl+Y is yank, not redo.

use alloc::string::String;
use vt::{KeyCode, KeyEvent, Mods};

/// What the editor does in response to a key.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Insert one character at the cursor.
    Insert(char),
    /// Insert text verbatim (paste).
    InsertText(String),
    /// Insert a line break.
    Newline,
    /// Submit the buffer (a trailing unescaped `\` continues onto a new line instead).
    Accept,
    /// Abandon the line (Ctrl+C).
    Interrupt,
    /// End of input on an empty buffer, else delete forward (Ctrl+D).
    Eof,
    /// Job control (Ctrl+Z); the app decides what it means on its platform.
    Suspend,
    /// Clear the screen and repaint at the top.
    ClearScreen,
    /// One grapheme left.
    MoveLeft,
    /// One grapheme right.
    MoveRight,
    /// To the start of the previous word.
    MoveWordLeft,
    /// To the end of the next word.
    MoveWordRight,
    /// To the start of the current row.
    MoveLineStart,
    /// To the end of the current row.
    MoveLineEnd,
    /// Up a row; on the first row, the previous history entry.
    MoveUp,
    /// Down a row; on the last row, the next history entry.
    MoveDown,
    /// Up by a page of rows.
    PageUp,
    /// Down by a page of rows.
    PageDown,
    /// To the start of the buffer.
    MoveBufStart,
    /// To the end of the buffer.
    MoveBufEnd,
    /// Delete the grapheme before the cursor (right after a token: un-token it).
    DeleteLeft,
    /// Delete the grapheme (or token) at the cursor.
    DeleteRight,
    /// Kill back to the start of the previous word.
    KillWordLeft,
    /// Kill forward to the end of the next word.
    KillWordRight,
    /// Kill back to the start of the row.
    KillToLineStart,
    /// Kill forward to the end of the row.
    KillToLineEnd,
    /// Insert the newest kill.
    Yank,
    /// Right after a yank: replace the yanked text with the next older kill.
    YankPop,
    /// Revert the last edit group.
    Undo,
    /// Re-apply the last undone group.
    Redo,
    /// Swap the graphemes around the cursor.
    Transpose,
    /// Previous history entry.
    HistoryPrev,
    /// Next history entry (or the draft being edited).
    HistoryNext,
    /// Reverse incremental history search; again: next older match.
    HistorySearch,
    /// Accept the selected suggestion (Tab); the bell when none is showing.
    Complete,
    /// Previous suggestion (Shift+Tab).
    CompletePrev,
    /// Hide the suggestion list until the next edit, or leave search (Esc).
    Dismiss,
    /// Do nothing.
    Ignore,
}

impl Action {
    /// Acts on an open suggestion list: ask for fresh suggestions before
    /// applying it (see [`Editor::wants_suggestions`](crate::Editor::wants_suggestions)).
    pub fn uses_menu(&self) -> bool {
        matches!(
            self,
            Action::MoveUp
                | Action::MoveDown
                | Action::HistoryPrev
                | Action::HistoryNext
                | Action::Complete
                | Action::CompletePrev
                | Action::Accept
                | Action::Dismiss
        )
    }
}

/// macOS chat/form idiom: Cmd+Enter submits.
const SUPER_ENTER_ACCEPTS: bool = cfg!(target_os = "macos");
/// Windows: Ctrl+Up/Down → buffer ends. Elsewhere → history.
const CTRL_VERTICAL_IS_HISTORY: bool = !cfg!(windows);

/// The built-in key map. A paste arrives as `vt::Input::Paste`, which the
/// app maps to [`Action::InsertText`].
pub fn default_action(key: KeyEvent) -> Action {
    let m = key.mods;
    if m.contains(Mods::CTRL)
        && !m.contains(Mods::ALT)
        && let Some(a) = emacs(key.code, m)
    {
        return a;
    }
    if m.contains(Mods::SUPER) {
        return super_chord(key.code, m);
    }
    if m.contains(Mods::CTRL) {
        return ctrl_chord(key.code, m);
    }
    if m.contains(Mods::ALT) {
        return alt_chord(key.code);
    }
    if m.contains(Mods::SHIFT) {
        return shift_chord(key.code);
    }
    plain(key.code)
}

fn emacs(code: KeyCode, m: Mods) -> Option<Action> {
    let KeyCode::Char(c) = code else { return None };
    let shift = m.contains(Mods::SHIFT);
    Some(match c {
        'a' => Action::MoveLineStart,
        'e' => Action::MoveLineEnd,
        'b' => Action::MoveLeft,
        'f' => Action::MoveRight,
        'p' => Action::MoveUp,
        'n' => Action::MoveDown,
        'd' => Action::Eof,
        'h' => Action::DeleteLeft,
        'j' => Action::Newline,
        'm' => Action::Accept,
        'w' => Action::KillWordLeft,
        'u' => Action::KillToLineStart,
        'k' => Action::KillToLineEnd,
        'y' => Action::Yank,
        't' => Action::Transpose,
        'r' => Action::HistorySearch,
        'g' => Action::Dismiss,
        'l' => Action::ClearScreen,
        'c' => Action::Interrupt,
        'z' if shift => Action::Redo,
        'Z' => Action::Redo,
        'z' => Action::Suspend,
        'i' => Action::Complete,
        '_' | '/' | '7' => Action::Undo,
        '-' if shift => Action::Undo,
        _ => return None,
    })
}

fn super_chord(code: KeyCode, m: Mods) -> Action {
    match code {
        KeyCode::Left => Action::MoveLineStart,
        KeyCode::Right => Action::MoveLineEnd,
        KeyCode::Up => Action::MoveBufStart,
        KeyCode::Down => Action::MoveBufEnd,
        KeyCode::Backspace => Action::KillToLineStart,
        KeyCode::Delete => Action::KillToLineEnd,
        KeyCode::Char('z') if m.contains(Mods::SHIFT) => Action::Redo,
        KeyCode::Char('Z') => Action::Redo,
        KeyCode::Char('z') => Action::Undo,
        KeyCode::Enter if SUPER_ENTER_ACCEPTS => Action::Accept,
        KeyCode::Enter => Action::Newline,
        _ => Action::Ignore,
    }
}

fn ctrl_chord(code: KeyCode, m: Mods) -> Action {
    match code {
        KeyCode::Char('_' | '/' | '7') if m.contains(Mods::ALT) => Action::Redo,
        KeyCode::Left => Action::MoveWordLeft,
        KeyCode::Right => Action::MoveWordRight,
        KeyCode::Enter => Action::Newline,
        KeyCode::Backspace => Action::KillWordLeft,
        KeyCode::Delete => Action::KillWordRight,
        KeyCode::Up if CTRL_VERTICAL_IS_HISTORY => Action::HistoryPrev,
        KeyCode::Down if CTRL_VERTICAL_IS_HISTORY => Action::HistoryNext,
        KeyCode::Home | KeyCode::Up => Action::MoveBufStart,
        KeyCode::End | KeyCode::Down => Action::MoveBufEnd,
        _ => Action::Ignore,
    }
}

fn alt_chord(code: KeyCode) -> Action {
    match code {
        KeyCode::Left | KeyCode::Char('b') => Action::MoveWordLeft,
        KeyCode::Right | KeyCode::Char('f') => Action::MoveWordRight,
        KeyCode::Up => Action::MoveUp,
        KeyCode::Down => Action::MoveDown,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::Enter => Action::Newline,
        KeyCode::Backspace => Action::KillWordLeft,
        KeyCode::Delete | KeyCode::Char('d') => Action::KillWordRight,
        KeyCode::Char('y') => Action::YankPop,
        KeyCode::Char('<') => Action::MoveBufStart,
        KeyCode::Char('>') => Action::MoveBufEnd,
        _ => Action::Ignore,
    }
}

fn shift_chord(code: KeyCode) -> Action {
    match code {
        KeyCode::Enter => Action::Newline,
        KeyCode::Tab => Action::CompletePrev,
        other => plain(other),
    }
}

fn plain(code: KeyCode) -> Action {
    match code {
        KeyCode::Enter => Action::Accept,
        KeyCode::Tab => Action::Complete,
        KeyCode::Esc => Action::Dismiss,
        KeyCode::Backspace => Action::DeleteLeft,
        KeyCode::Delete => Action::DeleteRight,
        KeyCode::Left => Action::MoveLeft,
        KeyCode::Right => Action::MoveRight,
        KeyCode::Up => Action::MoveUp,
        KeyCode::Down => Action::MoveDown,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::Home => Action::MoveLineStart,
        KeyCode::End => Action::MoveLineEnd,
        KeyCode::Char(c) if !c.is_control() => Action::Insert(c),
        _ => Action::Ignore,
    }
}
