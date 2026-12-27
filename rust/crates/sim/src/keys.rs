//! What a terminal sends for a key: legacy xterm bytes, or kitty's
//! "disambiguate" encoding (`CSI > 1 u`) once the program pushed it.
//!
//! Each encoding is a list of *pieces*: the typist may put a gap between
//! pieces (a split escape sequence) shorter than the decoder's deadline for
//! that position, so the bytes still mean the same key.

use std::time::Duration;

use vt::{KeyCode, KeyEvent, Mods};

/// The longest gap allowed right after an `ESC` that starts a sequence.
pub const AFTER_ESC_MAX: Duration = Duration::from_millis(29);
/// The longest gap allowed inside a sequence or a UTF-8 character.
pub const INSIDE_SEQ_MAX: Duration = Duration::from_millis(99);

/// Bytes for `key`, or `None` when this terminal cannot send it.
pub fn encode(key: KeyEvent, kitty: bool) -> Option<Vec<u8>> {
    let m = key.mods;
    let p = mod_param(m);
    let csi = |body: &str| format!("\x1b[{body}").into_bytes();
    Some(match key.code {
        KeyCode::Char(c) => {
            if m.is_empty() || m == Mods::SHIFT {
                return Some(c.to_string().into_bytes());
            }
            if kitty {
                let base = c.to_ascii_lowercase();
                csi(&format!("{};{p}u", u32::from(base)))
            } else if m == Mods::CTRL {
                vec![ctrl_byte(c)?]
            } else if m == Mods::ALT {
                let mut v = vec![0x1b];
                v.extend(c.to_string().bytes());
                v
            } else {
                return None;
            }
        }
        KeyCode::Enter => match (m.is_empty(), kitty) {
            (true, _) => b"\r".to_vec(),
            (false, true) => csi(&format!("13;{p}u")),
            (false, false) if m == Mods::ALT => b"\x1b\r".to_vec(),
            _ => return None,
        },
        KeyCode::Tab => match m {
            Mods::NONE => b"\t".to_vec(),
            Mods::SHIFT => csi("Z"),
            _ if kitty => csi(&format!("9;{p}u")),
            _ => return None,
        },
        KeyCode::Backspace => match (m.is_empty(), kitty) {
            (true, _) => vec![0x7f],
            (false, true) => csi(&format!("127;{p}u")),
            (false, false) if m == Mods::ALT => vec![0x1b, 0x7f],
            _ => return None,
        },
        KeyCode::Esc => match (m.is_empty(), kitty) {
            (true, true) => csi("27u"),
            (true, false) => vec![0x1b],
            (false, true) => csi(&format!("27;{p}u")),
            _ => return None,
        },
        KeyCode::Up => cursor(b'A', p),
        KeyCode::Down => cursor(b'B', p),
        KeyCode::Right => cursor(b'C', p),
        KeyCode::Left => cursor(b'D', p),
        KeyCode::Home => cursor(b'H', p),
        KeyCode::End => cursor(b'F', p),
        KeyCode::Delete => tilde(3, p),
        KeyCode::Insert => tilde(2, p),
        KeyCode::PageUp => tilde(5, p),
        KeyCode::PageDown => tilde(6, p),
        KeyCode::F(n @ 1..=4) if p == 1 => vec![0x1b, b'O', b"PQRS"[usize::from(n - 1)]],
        _ => return None,
    })
}

fn mod_param(m: Mods) -> u32 {
    1 + u32::from(m.0 & 0x0f)
}

fn cursor(fin: u8, p: u32) -> Vec<u8> {
    if p == 1 {
        vec![0x1b, b'[', fin]
    } else {
        let mut v = format!("\x1b[1;{p}").into_bytes();
        v.push(fin);
        v
    }
}

fn tilde(n: u32, p: u32) -> Vec<u8> {
    if p == 1 {
        format!("\x1b[{n}~").into_bytes()
    } else {
        format!("\x1b[{n};{p}~").into_bytes()
    }
}

fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' => c as u8 - b'a' + 1,
        ' ' | '@' => 0,
        '[' => 0x1b,
        '\\' => 0x1c,
        ']' => 0x1d,
        '^' => 0x1e,
        '_' | '/' | '7' => 0x1f,
        _ => return None,
    })
}

/// Where `bytes` may be split and the longest gap allowed at each split
/// (so the decoder still reads the same item): inside an escape sequence
/// and inside a UTF-8 character. A lone `ESC` has no split points.
pub fn split_points(bytes: &[u8]) -> Vec<(usize, Duration)> {
    let mut out = Vec::new();
    if bytes.first() == Some(&0x1b) {
        for i in 1..bytes.len() {
            let max = if i == 1 {
                AFTER_ESC_MAX
            } else {
                INSIDE_SEQ_MAX
            };
            out.push((i, max));
        }
        return out;
    }
    for (i, &b) in bytes.iter().enumerate().skip(1) {
        if b & 0xc0 == 0x80 {
            out.push((i, INSIDE_SEQ_MAX));
        }
    }
    out
}

/// A key event with no modifiers.
pub const fn plain(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, Mods::NONE)
}

/// `Ctrl+c`.
pub const fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), Mods::CTRL)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(bytes: &[u8]) -> Vec<vt::Input> {
        let mut d = vt::Decoder::new();
        d.extend(bytes);
        let mut out = Vec::new();
        loop {
            match d.next(Duration::ZERO) {
                vt::Step::Input(i) => out.push(i),
                vt::Step::NeedMore { deadline: Some(_) } => d.time_out(),
                _ => return out,
            }
        }
    }

    /// Every key we send decodes back to the action-equivalent key.
    #[test]
    fn encodings_round_trip_through_vt() {
        let keys = [
            plain(KeyCode::Enter),
            plain(KeyCode::Tab),
            plain(KeyCode::Backspace),
            plain(KeyCode::Esc),
            plain(KeyCode::Up),
            plain(KeyCode::Down),
            plain(KeyCode::Left),
            plain(KeyCode::Right),
            plain(KeyCode::Home),
            plain(KeyCode::End),
            plain(KeyCode::Delete),
            KeyEvent::new(KeyCode::End, Mods::CTRL),
            KeyEvent::new(KeyCode::Tab, Mods::SHIFT),
            ctrl('a'),
            ctrl('e'),
            ctrl('w'),
            ctrl('u'),
            ctrl('y'),
            ctrl('d'),
            ctrl('j'),
            ctrl('c'),
            ctrl('z'),
            plain(KeyCode::Char('x')),
            plain(KeyCode::Char('é')),
        ];
        for kitty in [false, true] {
            for k in keys {
                let bytes = encode(k, kitty).expect("encodable");
                let got = decode_all(&bytes);
                assert_eq!(got.len(), 1, "{k:?} kitty={kitty}: {got:?}");
                let vt::Input::Key(g) = &got[0] else {
                    panic!("{k:?}: {got:?}")
                };
                assert_eq!(
                    edit::default_action(*g),
                    edit::default_action(k),
                    "{k:?} kitty={kitty} decoded as {g:?}"
                );
            }
        }
        let se = KeyEvent::new(KeyCode::Enter, Mods::SHIFT);
        let got = decode_all(&encode(se, true).expect("kitty shift+enter"));
        assert_eq!(got, vec![vt::Input::Key(se)]);
        let undo = ctrl('_');
        let got = decode_all(&encode(undo, false).expect("legacy undo"));
        let vt::Input::Key(g) = &got[0] else { panic!() };
        assert_eq!(edit::default_action(*g), edit::Action::Undo);
    }
}
