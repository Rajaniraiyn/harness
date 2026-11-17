//! Key events → editor actions (OS defaults for multiline muscle memory).

use super::keys::{KeyCode, KeyEvent, Mods};
use super::platform;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Insert(char),
    Paste(String),
    Newline,
    Accept,
    Cancel,
    Eof,
    MoveLeft,
    MoveRight,
    MoveWordLeft,
    MoveWordRight,
    MoveLineStart,
    MoveLineEnd,
    MoveUp,
    MoveDown,
    PageUp,
    PageDown,
    MoveBufStart,
    MoveBufEnd,
    DeleteLeft,
    DeleteRight,
    DeleteWordLeft,
    DeleteWordRight,
    DeleteToLineStart,
    DeleteToLineEnd,
    HistoryPrev,
    HistoryNext,
    Complete,
    Ignore,
}

pub fn action_for(key: KeyEvent) -> Action {
    if let KeyCode::Paste(s) = key.code {
        return Action::Paste(s);
    }
    if let Some(a) = emacs(&key) {
        return a;
    }
    if key.mods.contains(Mods::SUPER) {
        return super_chord(&key);
    }
    if key.mods.contains(Mods::CTRL) {
        return ctrl_chord(&key);
    }
    if key.mods.contains(Mods::ALT) {
        return alt_chord(&key);
    }
    if key.mods.contains(Mods::SHIFT) {
        return shift_chord(&key);
    }
    plain(&key)
}

fn emacs(key: &KeyEvent) -> Option<Action> {
    if !key.mods.contains(Mods::CTRL) || key.mods.contains(Mods::ALT) {
        return None;
    }
    Some(match &key.code {
        KeyCode::Char('a') => Action::MoveLineStart,
        KeyCode::Char('e') => Action::MoveLineEnd,
        KeyCode::Char('b') => Action::MoveLeft,
        KeyCode::Char('f') => Action::MoveRight,
        KeyCode::Char('p') => Action::MoveUp,
        KeyCode::Char('n') => Action::MoveDown,
        KeyCode::Char('d') => Action::Eof,
        KeyCode::Char('h') => Action::DeleteLeft,
        KeyCode::Char('j') => Action::Newline,
        KeyCode::Char('m') => Action::Accept,
        KeyCode::Char('w') => Action::DeleteWordLeft,
        KeyCode::Char('u') => Action::DeleteToLineStart,
        KeyCode::Char('k') => Action::DeleteToLineEnd,
        KeyCode::Char('c') => Action::Cancel,
        KeyCode::Backspace => Action::DeleteWordLeft,
        _ => return None,
    })
}

fn super_chord(key: &KeyEvent) -> Action {
    match &key.code {
        KeyCode::Left => Action::MoveLineStart,
        KeyCode::Right => Action::MoveLineEnd,
        KeyCode::Up => Action::MoveBufStart,
        KeyCode::Down => Action::MoveBufEnd,
        KeyCode::Backspace => Action::DeleteToLineStart,
        KeyCode::Delete => Action::DeleteToLineEnd,
        KeyCode::Enter | KeyCode::Char('m') if platform::super_enter_accepts() => Action::Accept,
        KeyCode::Enter => Action::Newline,
        KeyCode::Char('a') if platform::super_enter_accepts() => Action::MoveBufStart,
        KeyCode::Char('e') if platform::super_enter_accepts() => Action::MoveBufEnd,
        _ => Action::Ignore,
    }
}

fn ctrl_chord(key: &KeyEvent) -> Action {
    match &key.code {
        KeyCode::Left => Action::MoveWordLeft,
        KeyCode::Right => Action::MoveWordRight,
        KeyCode::Enter => Action::Newline,
        KeyCode::Backspace => Action::DeleteWordLeft,
        KeyCode::Delete => Action::DeleteWordRight,
        KeyCode::Home => Action::MoveBufStart,
        KeyCode::End => Action::MoveBufEnd,
        KeyCode::Up if platform::ctrl_vertical_is_history() => Action::HistoryPrev,
        KeyCode::Down if platform::ctrl_vertical_is_history() => Action::HistoryNext,
        KeyCode::Up => Action::MoveBufStart,
        KeyCode::Down => Action::MoveBufEnd,
        _ => Action::Ignore,
    }
}

fn alt_chord(key: &KeyEvent) -> Action {
    match &key.code {
        KeyCode::Left | KeyCode::Char('b') => Action::MoveWordLeft,
        KeyCode::Right | KeyCode::Char('f') => Action::MoveWordRight,
        KeyCode::Up => Action::MoveUp,
        KeyCode::Down => Action::MoveDown,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::Enter => Action::Newline,
        KeyCode::Backspace => Action::DeleteWordLeft,
        KeyCode::Delete | KeyCode::Char('d') => Action::DeleteWordRight,
        _ => Action::Ignore,
    }
}

fn shift_chord(key: &KeyEvent) -> Action {
    match &key.code {
        KeyCode::Enter => Action::Newline,
        KeyCode::Left => Action::MoveLeft,
        KeyCode::Right => Action::MoveRight,
        KeyCode::Up => Action::MoveUp,
        KeyCode::Down => Action::MoveDown,
        other => plain(&KeyEvent::new(other.clone(), Mods::empty())),
    }
}

fn plain(key: &KeyEvent) -> Action {
    match &key.code {
        KeyCode::Enter => Action::Accept,
        KeyCode::Tab => Action::Complete,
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
        KeyCode::Paste(s) => Action::Paste(s.clone()),
        _ => Action::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode, mods: Mods) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn enter_arrows_and_emacs() {
        assert_eq!(action_for(k(KeyCode::Enter, Mods::empty())), Action::Accept);
        assert_eq!(action_for(k(KeyCode::Enter, Mods::SHIFT)), Action::Newline);
        assert_eq!(action_for(k(KeyCode::Enter, Mods::ALT)), Action::Newline);
        assert_eq!(
            action_for(k(KeyCode::Left, Mods::ALT)),
            Action::MoveWordLeft
        );
        assert_eq!(action_for(k(KeyCode::Up, Mods::ALT)), Action::MoveUp);
        assert_eq!(
            action_for(k(KeyCode::PageUp, Mods::empty())),
            Action::PageUp
        );
        assert_eq!(
            action_for(k(KeyCode::PageDown, Mods::ALT)),
            Action::PageDown
        );
        assert_eq!(
            action_for(k(KeyCode::Up, Mods::SUPER)),
            Action::MoveBufStart
        );
        assert_eq!(
            action_for(k(KeyCode::Down, Mods::SUPER)),
            Action::MoveBufEnd
        );
        assert_eq!(
            action_for(k(KeyCode::Char('a'), Mods::CTRL)),
            Action::MoveLineStart
        );
        assert_eq!(
            action_for(k(KeyCode::Char('w'), Mods::CTRL)),
            Action::DeleteWordLeft
        );
        assert_eq!(
            action_for(k(KeyCode::Char('k'), Mods::CTRL)),
            Action::DeleteToLineEnd
        );
        if cfg!(target_os = "macos") {
            assert_eq!(action_for(k(KeyCode::Enter, Mods::SUPER)), Action::Accept);
        } else {
            assert_eq!(action_for(k(KeyCode::Enter, Mods::SUPER)), Action::Newline);
        }
    }
}
