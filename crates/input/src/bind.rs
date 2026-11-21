//! Key events → editor actions (OS defaults for multiline muscle memory).
//!
//! Custom bindings: implement [`Helper::action`](crate::Helper::action) and fall back
//! to [`default_action`] for keys you don't handle.

use super::keys::{KeyCode, KeyEvent, Mods};

/// What the editor does in response to a key.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Insert one character at the cursor.
    Insert(char),
    /// Insert text verbatim (paste).
    InsertText(String),
    /// Insert a line break (multiline input).
    Newline,
    /// Submit the buffer (a trailing unescaped `\` continues onto a new line instead).
    Accept,
    /// Abandon the line: `read_line` returns `Err(ErrorKind::Interrupted)`.
    Interrupt,
    /// End of input on an empty buffer, else delete forward (Ctrl+D).
    Eof,
    /// Unix job control (Ctrl+Z): stop the process, repaint on resume.
    /// On Windows: end of input on an empty buffer, else ignored.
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
    /// Up a row; on the first row, previous history entry.
    MoveUp,
    /// Down a row; on the last row, next history entry.
    MoveDown,
    /// Up by a screenful of rows.
    PageUp,
    /// Down by a screenful of rows.
    PageDown,
    /// To the start of the buffer.
    MoveBufStart,
    /// To the end of the buffer.
    MoveBufEnd,
    /// Delete the grapheme before the cursor.
    DeleteLeft,
    /// Delete the grapheme at the cursor.
    DeleteRight,
    /// Delete back to the start of the previous word.
    DeleteWordLeft,
    /// Delete forward to the end of the next word.
    DeleteWordRight,
    /// Delete back to the start of the row.
    DeleteToLineStart,
    /// Delete forward to the end of the row.
    DeleteToLineEnd,
    /// Previous history entry.
    HistoryPrev,
    /// Next history entry (or the draft being edited).
    HistoryNext,
    /// Accept the selected suggestion (Tab); the bell when none is showing.
    Complete,
    /// Hide the suggestion list until the next edit (Esc).
    Dismiss,
    /// Previous suggestion (Shift+Tab).
    CompletePrev,
    /// Do nothing.
    Ignore,
}

/// macOS chat/form idiom: Cmd+Enter submits.
const SUPER_ENTER_ACCEPTS: bool = cfg!(target_os = "macos");
/// Windows: Ctrl+Up/Down → buffer ends. Elsewhere → history.
const CTRL_VERTICAL_IS_HISTORY: bool = !cfg!(windows);

/// The built-in key map.
pub fn default_action(key: KeyEvent) -> Action {
    if let KeyCode::Paste(s) = key.code {
        return Action::InsertText(s);
    }
    let m = key.mods;
    if m.contains(Mods::CTRL)
        && !m.contains(Mods::ALT)
        && let Some(a) = emacs(&key.code)
    {
        return a;
    }
    if m.contains(Mods::SUPER) {
        return super_chord(&key.code);
    }
    if m.contains(Mods::CTRL) {
        return ctrl_chord(&key.code);
    }
    if m.contains(Mods::ALT) {
        return alt_chord(&key.code);
    }
    if m.contains(Mods::SHIFT) {
        return shift_chord(&key.code);
    }
    plain(&key.code)
}

fn emacs(code: &KeyCode) -> Option<Action> {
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
        'l' => Action::ClearScreen,
        'c' => Action::Interrupt,
        'z' => Action::Suspend,
        'i' => Action::Complete,
        _ => return None,
    })
}

fn super_chord(code: &KeyCode) -> Action {
    match code {
        KeyCode::Left => Action::MoveLineStart,
        KeyCode::Right => Action::MoveLineEnd,
        KeyCode::Up => Action::MoveBufStart,
        KeyCode::Down => Action::MoveBufEnd,
        KeyCode::Backspace => Action::DeleteToLineStart,
        KeyCode::Delete => Action::DeleteToLineEnd,
        KeyCode::Enter if SUPER_ENTER_ACCEPTS => Action::Accept,
        KeyCode::Enter => Action::Newline,
        _ => Action::Ignore,
    }
}

fn ctrl_chord(code: &KeyCode) -> Action {
    match code {
        KeyCode::Left => Action::MoveWordLeft,
        KeyCode::Right => Action::MoveWordRight,
        KeyCode::Enter => Action::Newline,
        KeyCode::Backspace => Action::DeleteWordLeft,
        KeyCode::Delete => Action::DeleteWordRight,
        KeyCode::Up if CTRL_VERTICAL_IS_HISTORY => Action::HistoryPrev,
        KeyCode::Down if CTRL_VERTICAL_IS_HISTORY => Action::HistoryNext,
        KeyCode::Home | KeyCode::Up => Action::MoveBufStart,
        KeyCode::End | KeyCode::Down => Action::MoveBufEnd,
        _ => Action::Ignore,
    }
}

fn alt_chord(code: &KeyCode) -> Action {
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
        KeyCode::Char('<') => Action::MoveBufStart,
        KeyCode::Char('>') => Action::MoveBufEnd,
        _ => Action::Ignore,
    }
}

fn shift_chord(code: &KeyCode) -> Action {
    match code {
        KeyCode::Enter => Action::Newline,
        KeyCode::Tab => Action::CompletePrev,
        other => plain(other),
    }
}

fn plain(code: &KeyCode) -> Action {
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
        KeyCode::Char(c) if !c.is_control() => Action::Insert(*c),
        _ => Action::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn act(code: KeyCode, mods: Mods) -> Action {
        default_action(KeyEvent::new(code, mods))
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
        assert_eq!(act(KeyCode::Up, Mods::SUPER), Action::MoveBufStart);
        assert_eq!(act(KeyCode::Char('a'), Mods::CTRL), Action::MoveLineStart);
        assert_eq!(act(KeyCode::Char('w'), Mods::CTRL), Action::DeleteWordLeft);
        assert_eq!(act(KeyCode::Char('c'), Mods::CTRL), Action::Interrupt);
        assert_eq!(act(KeyCode::Char('z'), Mods::CTRL), Action::Suspend);
        assert_eq!(act(KeyCode::Char('h'), Mods::CTRL), Action::DeleteLeft);
        assert_eq!(act(KeyCode::Backspace, Mods::CTRL), Action::DeleteWordLeft);
        assert_eq!(act(KeyCode::Char('A'), Mods::SHIFT), Action::Insert('A'));
        assert_eq!(act(KeyCode::Esc, Mods::NONE), Action::Dismiss);
        assert_eq!(act(KeyCode::Tab, Mods::SHIFT), Action::CompletePrev);
        assert_eq!(
            act(KeyCode::Paste("x\ny".into()), Mods::NONE),
            Action::InsertText("x\ny".into())
        );
        let super_enter = if cfg!(target_os = "macos") {
            Action::Accept
        } else {
            Action::Newline
        };
        assert_eq!(act(KeyCode::Enter, Mods::SUPER), super_enter);
    }
}
