//! Keys to editor actions: Emacs-style chords plus the multiline muscle memory of
//! chat boxes (Shift/Alt/Ctrl+Enter inserts a line break).

use super::{Key, KeyCode, Mods};

/// Where a selection's moving end goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Motion {
    /// One grapheme left.
    Left,
    /// One grapheme right.
    Right,
    /// To the start of the previous word.
    WordLeft,
    /// To the end of the next word.
    WordRight,
    /// Up a display row; on the first one, the start of the draft.
    Up,
    /// Down a display row; on the last one, the end of the draft.
    Down,
    /// To the first position of the display row.
    RowStart,
    /// To the last position of the display row.
    RowEnd,
}

/// What the editor does in response to a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    /// Insert one character at the cursor.
    Insert(char),
    /// Insert a line break.
    Newline,
    /// Submit the draft (a trailing unescaped `\` continues onto a new line instead).
    Accept,
    /// Ctrl+C: end the turn on an empty draft, else clear it.
    Interrupt,
    /// Ctrl+D: end of input on an empty draft, else delete forward.
    Eof,
    /// One grapheme left.
    MoveLeft,
    /// One grapheme right.
    MoveRight,
    /// To the start of the previous word.
    MoveWordLeft,
    /// To the end of the next word.
    MoveWordRight,
    /// To the start of the line (up to a hard break).
    MoveLineStart,
    /// To the end of the line (up to a hard break).
    MoveLineEnd,
    /// To the first position of the display row.
    MoveRowStart,
    /// To the last position of the display row.
    MoveRowEnd,
    /// Up a display row; on the first one, the previous history entry.
    MoveUp,
    /// Down a display row; on the last one, the next history entry.
    MoveDown,
    /// Up by a screenful of rows.
    PageUp,
    /// Down by a screenful of rows.
    PageDown,
    /// To the start of the draft.
    MoveStart,
    /// To the end of the draft.
    MoveEnd,
    /// Delete the grapheme before the cursor.
    DeleteLeft,
    /// Delete the grapheme at the cursor.
    DeleteRight,
    /// Delete back to the start of the previous word.
    DeleteWordLeft,
    /// Delete forward to the end of the next word.
    DeleteWordRight,
    /// Delete back to the start of the line.
    DeleteToLineStart,
    /// Delete forward to the end of the line.
    DeleteToLineEnd,
    /// Previous history entry.
    HistoryPrev,
    /// Next history entry (or the draft being edited).
    HistoryNext,
    /// Accept the selected menu item, or open it when it is a folder (Tab).
    Complete,
    /// The previous menu item (Shift+Tab).
    CompletePrev,
    /// Close the open mention (Esc).
    Dismiss,
    /// Move the cursor, keeping the selection's other end where it is (Shift+motion).
    Extend(Motion),
    /// Do nothing.
    Ignore,
}

impl Action {
    /// Whether the action only moves the cursor (and so collapses a selection).
    pub(super) fn moves(self) -> bool {
        matches!(
            self,
            Action::MoveLeft
                | Action::MoveRight
                | Action::MoveWordLeft
                | Action::MoveWordRight
                | Action::MoveLineStart
                | Action::MoveLineEnd
                | Action::MoveRowStart
                | Action::MoveRowEnd
                | Action::MoveUp
                | Action::MoveDown
                | Action::PageUp
                | Action::PageDown
                | Action::MoveStart
                | Action::MoveEnd
        )
    }
}

/// macOS chat idiom: Cmd+Enter submits.
const SUPER_ENTER_ACCEPTS: bool = cfg!(target_os = "macos");
/// Windows: Ctrl+Up/Down jump to the draft's ends. Elsewhere they recall history.
const CTRL_VERTICAL_IS_HISTORY: bool = !cfg!(windows);

/// The key map.
pub(super) fn action(key: Key) -> Action {
    let m = key.mods;
    if m.contains(Mods::CTRL)
        && !m.contains(Mods::ALT)
        && let Some(a) = emacs(key.code)
    {
        return a;
    }
    if m.contains(Mods::SHIFT)
        && !m.contains(Mods::SUPER)
        && let Some(motion) = select(key.code, m)
    {
        return Action::Extend(motion);
    }
    if m.contains(Mods::SUPER) {
        return super_chord(key.code);
    }
    if m.contains(Mods::CTRL) {
        return ctrl_chord(key.code);
    }
    if m.contains(Mods::ALT) {
        return alt_chord(key.code);
    }
    if m.contains(Mods::SHIFT) {
        return shift_chord(key.code);
    }
    plain(key.code)
}

/// Shift+arrows and Home / End select; with Ctrl (or Alt+B / F) by words.
fn select(code: KeyCode, m: Mods) -> Option<Motion> {
    let by_word = m.contains(Mods::CTRL) || m.contains(Mods::ALT);
    Some(match code {
        KeyCode::Left if by_word => Motion::WordLeft,
        KeyCode::Right if by_word => Motion::WordRight,
        KeyCode::Char('b' | 'B') if m.contains(Mods::ALT) => Motion::WordLeft,
        KeyCode::Char('f' | 'F') if m.contains(Mods::ALT) => Motion::WordRight,
        _ if by_word => return None,
        KeyCode::Left => Motion::Left,
        KeyCode::Right => Motion::Right,
        KeyCode::Up => Motion::Up,
        KeyCode::Down => Motion::Down,
        KeyCode::Home => Motion::RowStart,
        KeyCode::End => Motion::RowEnd,
        _ => return None,
    })
}

fn emacs(code: KeyCode) -> Option<Action> {
    let KeyCode::Char(c) = code else {
        return None;
    };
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
        'w' => Action::DeleteWordLeft,
        'u' => Action::DeleteToLineStart,
        'k' => Action::DeleteToLineEnd,
        'c' => Action::Interrupt,
        'i' => Action::Complete,
        // Ctrl+L and Ctrl+Z need the host (screen, job control); the editor has no outcome for them.
        _ => Action::Ignore,
    })
}

fn super_chord(code: KeyCode) -> Action {
    match code {
        KeyCode::Left => Action::MoveRowStart,
        KeyCode::Right => Action::MoveRowEnd,
        KeyCode::Up => Action::MoveStart,
        KeyCode::Down => Action::MoveEnd,
        KeyCode::Backspace => Action::DeleteToLineStart,
        KeyCode::Delete => Action::DeleteToLineEnd,
        KeyCode::Enter if SUPER_ENTER_ACCEPTS => Action::Accept,
        KeyCode::Enter => Action::Newline,
        _ => Action::Ignore,
    }
}

fn ctrl_chord(code: KeyCode) -> Action {
    match code {
        KeyCode::Left => Action::MoveWordLeft,
        KeyCode::Right => Action::MoveWordRight,
        KeyCode::Enter => Action::Newline,
        KeyCode::Backspace => Action::DeleteWordLeft,
        KeyCode::Delete => Action::DeleteWordRight,
        KeyCode::Up if CTRL_VERTICAL_IS_HISTORY => Action::HistoryPrev,
        KeyCode::Down if CTRL_VERTICAL_IS_HISTORY => Action::HistoryNext,
        KeyCode::Home | KeyCode::Up => Action::MoveStart,
        KeyCode::End | KeyCode::Down => Action::MoveEnd,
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
        KeyCode::Backspace => Action::DeleteWordLeft,
        KeyCode::Delete | KeyCode::Char('d') => Action::DeleteWordRight,
        KeyCode::Char('<') => Action::MoveStart,
        KeyCode::Char('>') => Action::MoveEnd,
        _ => Action::Ignore,
    }
}

fn shift_chord(code: KeyCode) -> Action {
    match code {
        KeyCode::Enter => Action::Newline,
        KeyCode::Tab | KeyCode::BackTab => Action::CompletePrev,
        other => plain(other),
    }
}

fn plain(code: KeyCode) -> Action {
    match code {
        KeyCode::Enter => Action::Accept,
        KeyCode::Tab => Action::Complete,
        KeyCode::BackTab => Action::CompletePrev,
        KeyCode::Esc => Action::Dismiss,
        KeyCode::Backspace => Action::DeleteLeft,
        KeyCode::Delete => Action::DeleteRight,
        KeyCode::Left => Action::MoveLeft,
        KeyCode::Right => Action::MoveRight,
        KeyCode::Up => Action::MoveUp,
        KeyCode::Down => Action::MoveDown,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::Home => Action::MoveRowStart,
        KeyCode::End => Action::MoveRowEnd,
        KeyCode::Char(c) if !c.is_control() => Action::Insert(c),
        _ => Action::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn act(code: KeyCode, mods: Mods) -> Action {
        action(Key::new(code, mods))
    }

    #[test]
    fn enter_arrows_and_emacs() {
        assert_eq!(act(KeyCode::Enter, Mods::NONE), Action::Accept);
        assert_eq!(act(KeyCode::Enter, Mods::SHIFT), Action::Newline);
        assert_eq!(act(KeyCode::Enter, Mods::ALT), Action::Newline);
        assert_eq!(act(KeyCode::Enter, Mods::CTRL), Action::Newline);
        assert_eq!(act(KeyCode::Left, Mods::ALT), Action::MoveWordLeft);
        assert_eq!(act(KeyCode::Up, Mods::ALT), Action::MoveUp);
        assert_eq!(act(KeyCode::PageUp, Mods::NONE), Action::PageUp);
        assert_eq!(act(KeyCode::Up, Mods::SUPER), Action::MoveStart);
        assert_eq!(act(KeyCode::Char('a'), Mods::CTRL), Action::MoveLineStart);
        assert_eq!(act(KeyCode::Char('w'), Mods::CTRL), Action::DeleteWordLeft);
        assert_eq!(act(KeyCode::Char('c'), Mods::CTRL), Action::Interrupt);
        assert_eq!(act(KeyCode::Char('d'), Mods::CTRL), Action::Eof);
        assert_eq!(act(KeyCode::Char('z'), Mods::CTRL), Action::Ignore);
        assert_eq!(act(KeyCode::Char('h'), Mods::CTRL), Action::DeleteLeft);
        assert_eq!(act(KeyCode::Backspace, Mods::CTRL), Action::DeleteWordLeft);
        assert_eq!(act(KeyCode::Char('A'), Mods::SHIFT), Action::Insert('A'));
        assert_eq!(act(KeyCode::Esc, Mods::NONE), Action::Dismiss);
        assert_eq!(act(KeyCode::Tab, Mods::SHIFT), Action::CompletePrev);
        assert_eq!(act(KeyCode::BackTab, Mods::NONE), Action::CompletePrev);
        assert_eq!(act(KeyCode::Home, Mods::NONE), Action::MoveRowStart);
        assert_eq!(act(KeyCode::Char('x'), Mods::ALT), Action::Ignore);
        let super_enter = if cfg!(target_os = "macos") {
            Action::Accept
        } else {
            Action::Newline
        };
        assert_eq!(act(KeyCode::Enter, Mods::SUPER), super_enter);
    }

    #[test]
    fn shift_motions_select_and_the_rest_keep_their_meaning() {
        let shift = |code| act(code, Mods::SHIFT);
        assert_eq!(shift(KeyCode::Left), Action::Extend(Motion::Left));
        assert_eq!(shift(KeyCode::Right), Action::Extend(Motion::Right));
        assert_eq!(shift(KeyCode::Up), Action::Extend(Motion::Up));
        assert_eq!(shift(KeyCode::Down), Action::Extend(Motion::Down));
        assert_eq!(shift(KeyCode::Home), Action::Extend(Motion::RowStart));
        assert_eq!(shift(KeyCode::End), Action::Extend(Motion::RowEnd));
        let cs = Mods::CTRL | Mods::SHIFT;
        assert_eq!(act(KeyCode::Left, cs), Action::Extend(Motion::WordLeft));
        assert_eq!(act(KeyCode::Right, cs), Action::Extend(Motion::WordRight));
        let asft = Mods::ALT | Mods::SHIFT;
        assert_eq!(
            act(KeyCode::Char('B'), asft),
            Action::Extend(Motion::WordLeft)
        );
        assert_eq!(
            act(KeyCode::Char('f'), asft),
            Action::Extend(Motion::WordRight)
        );
        // Unchanged: Shift+Enter / Tab, Ctrl+A, and the unshifted motions.
        assert_eq!(shift(KeyCode::Enter), Action::Newline);
        assert_eq!(shift(KeyCode::Tab), Action::CompletePrev);
        assert_eq!(shift(KeyCode::Char('A')), Action::Insert('A'));
        assert_eq!(act(KeyCode::Char('a'), Mods::CTRL), Action::MoveLineStart);
        assert_eq!(act(KeyCode::Left, Mods::CTRL), Action::MoveWordLeft);
    }
}
