//! Byte-stream → [`KeyEvent`]. Terminal-agnostic; OS muscle memory lives in `bind`.

use std::io::{self, Read};

/// Modifier bits from CSI / ESC-meta.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods(u8);

impl Mods {
    pub const SHIFT: Self = Self(1 << 0);
    /// Option on macOS, Alt elsewhere.
    pub const ALT: Self = Self(1 << 1);
    pub const CTRL: Self = Self(1 << 2);
    /// Cmd / Win — only when the terminal forwards it.
    pub const SUPER: Self = Self(1 << 3);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOr for Mods {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl std::ops::BitOrAssign for Mods {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Esc,
    /// Bracketed paste (`CSI 200 ~` … `CSI 201 ~`).
    Paste(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub mods: Mods,
}

impl KeyEvent {
    pub fn new(code: KeyCode, mods: Mods) -> Self {
        Self { code, mods }
    }

    pub fn plain(code: KeyCode) -> Self {
        Self::new(code, Mods::empty())
    }
}

/// Read one key from a raw stdin byte stream.
pub fn read_key(stdin: &mut impl Read) -> io::Result<Option<KeyEvent>> {
    let mut b = [0u8; 1];
    let n = stdin.read(&mut b)?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(decode(b[0], stdin)?))
}

fn decode(first: u8, stdin: &mut impl Read) -> io::Result<KeyEvent> {
    match first {
        // CR = Accept; LF (Ctrl+J) = newline in the binding table.
        b'\r' => Ok(KeyEvent::plain(KeyCode::Enter)),
        b'\n' => Ok(KeyEvent::new(KeyCode::Enter, Mods::CTRL)),
        b'\t' => Ok(KeyEvent::plain(KeyCode::Tab)),
        0x7f => Ok(KeyEvent::plain(KeyCode::Backspace)),
        0x08 => Ok(KeyEvent::new(KeyCode::Backspace, Mods::CTRL)), // Ctrl+H / Ctrl+BS
        0x1b => decode_esc(stdin),
        b if b < 0x20 => Ok(decode_ctrl(b)),
        b if b < 0x80 => Ok(KeyEvent::plain(KeyCode::Char(b as char))),
        b => decode_utf8(b, stdin),
    }
}

fn decode_ctrl(b: u8) -> KeyEvent {
    let ch = char::from(b.wrapping_add(b'a' - 1));
    KeyEvent::new(KeyCode::Char(ch), Mods::CTRL)
}

fn decode_esc(stdin: &mut impl Read) -> io::Result<KeyEvent> {
    let mut b = [0u8; 1];
    if !read_one(stdin, &mut b)? {
        return Ok(KeyEvent::plain(KeyCode::Esc));
    }

    match b[0] {
        b'[' => decode_csi(stdin),
        b'O' => decode_ss3(stdin),
        // ESC ESC … — some macOS Option bindings double-escape.
        0x1b => {
            let inner = decode_esc(stdin)?;
            Ok(KeyEvent {
                code: inner.code,
                mods: inner.mods.union(Mods::ALT),
            })
        }
        0x7f | 0x08 => Ok(KeyEvent::new(KeyCode::Backspace, Mods::ALT)),
        b'\r' | b'\n' => Ok(KeyEvent::new(KeyCode::Enter, Mods::ALT)),
        ch if ch < 0x80 => Ok(KeyEvent::new(KeyCode::Char(ch as char), Mods::ALT)),
        ch => {
            let KeyEvent { code, mods } = decode_utf8(ch, stdin)?;
            Ok(KeyEvent {
                code,
                mods: mods.union(Mods::ALT),
            })
        }
    }
}

fn decode_ss3(stdin: &mut impl Read) -> io::Result<KeyEvent> {
    let mut b = [0u8; 1];
    if !read_one(stdin, &mut b)? {
        return Ok(KeyEvent::plain(KeyCode::Esc));
    }
    Ok(KeyEvent::plain(match b[0] {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        _ => KeyCode::Esc,
    }))
}

/// CSI: `ESC [ [params] final`.
fn decode_csi(stdin: &mut impl Read) -> io::Result<KeyEvent> {
    let mut b = [0u8; 1];
    if !read_one(stdin, &mut b)? {
        return Ok(KeyEvent::plain(KeyCode::Esc));
    }
    // SGR mouse (`CSI < … M/m`) — drain; Alt-click is handled by the host via OSC 133.
    if b[0] == b'<' {
        while read_one(stdin, &mut b)? && b[0] != b'M' && b[0] != b'm' {}
        return Ok(KeyEvent::plain(KeyCode::Esc));
    }

    let mut params = String::new();
    let final_byte = if matches!(b[0], b'0'..=b'9' | b';') {
        params.push(b[0] as char);
        loop {
            if !read_one(stdin, &mut b)? {
                return Ok(KeyEvent::plain(KeyCode::Esc));
            }
            match b[0] {
                b'0'..=b'9' | b';' => {
                    params.push(b[0] as char);
                    if params.len() > 32 {
                        return Ok(KeyEvent::plain(KeyCode::Esc));
                    }
                }
                f => break f,
            }
        }
    } else {
        b[0]
    };

    let mods = mods_from_csi(&params);
    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'Z' => {
            return Ok(KeyEvent::new(KeyCode::Tab, Mods::SHIFT.union(mods)));
        }
        b'~' => match first_param(&params) {
            1 | 7 => KeyCode::Home,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            3 => KeyCode::Delete,
            // xterm modifyOtherKeys: Shift/Ctrl/Alt+Enter → `CSI 13 ; mods ~`
            13 => return Ok(KeyEvent::new(KeyCode::Enter, mods)),
            // `CSI 27 ; mods ; 13 ~` (also used by several hosts for modified Enter)
            27 if nth_param(&params, 2) == Some(13) => {
                let m = nth_param(&params, 1)
                    .map(|p| mods_from_param(p as u8))
                    .unwrap_or(mods);
                return Ok(KeyEvent::new(KeyCode::Enter, m));
            }
            // Bracketed paste — host marks the block; we take it whole.
            200 => return Ok(KeyEvent::plain(KeyCode::Paste(read_paste(stdin)?))),
            201 => return Ok(KeyEvent::plain(KeyCode::Esc)), // stray end marker
            _ => return Ok(KeyEvent::plain(KeyCode::Esc)),
        },
        b'u' => {
            let codepoint = first_param(&params);
            // Kitty: Enter is codepoint 13.
            if codepoint == 13 {
                return Ok(KeyEvent::new(KeyCode::Enter, mods));
            }
            if codepoint == 127 {
                return Ok(KeyEvent::new(KeyCode::Backspace, mods));
            }
            let ch = char::from_u32(codepoint).unwrap_or('\0');
            return Ok(KeyEvent::new(KeyCode::Char(ch), mods));
        }
        // Mouse / focus / other CSI — terminal owns Alt-click via OSC 133; ignore.
        b'M' | b'm' | b'<' => return Ok(KeyEvent::plain(KeyCode::Esc)),
        _ => return Ok(KeyEvent::plain(KeyCode::Esc)),
    };
    Ok(KeyEvent::new(code, mods))
}

/// Read until `CSI 201 ~`, keeping a sliding window so the end marker never lands in text.
fn read_paste(stdin: &mut impl Read) -> io::Result<String> {
    const END: &[u8] = b"\x1b[201~";
    let mut data = Vec::with_capacity(64);
    let mut win = [0u8; 6];
    let mut wlen = 0usize;
    let mut b = [0u8; 1];
    while read_one(stdin, &mut b)? {
        if wlen == END.len() {
            data.push(win[0]);
            win.copy_within(1.., 0);
            wlen -= 1;
        }
        win[wlen] = b[0];
        wlen += 1;
        if wlen == END.len() && win[..] == END[..] {
            wlen = 0;
            break;
        }
        while wlen > 0 && !END.starts_with(&win[..wlen]) {
            data.push(win[0]);
            win.copy_within(1..wlen, 0);
            wlen -= 1;
        }
    }
    data.extend_from_slice(&win[..wlen]);
    Ok(normalize_paste(&data))
}

/// Single-pass `\r\n` / `\r` → `\n` (no intermediate `String::replace` allocs).
fn normalize_paste(data: &[u8]) -> String {
    use super::byte_search::{contains_byte, find_byte};

    if !contains_byte(data, b'\r') {
        return String::from_utf8_lossy(data).into_owned();
    }

    let mut out = Vec::with_capacity(data.len());
    let mut i = 0usize;
    while i < data.len() {
        if data[i] == b'\r' {
            out.push(b'\n');
            i += 1;
            if i < data.len() && data[i] == b'\n' {
                i += 1;
            }
            continue;
        }
        // Copy a run until the next `\r` (`memchr` on the remainder).
        let rest = &data[i..];
        match find_byte(rest, b'\r') {
            Some(rel) => {
                debug_assert!(rel > 0);
                out.extend_from_slice(&rest[..rel]);
                i += rel;
            }
            None => {
                out.extend_from_slice(rest);
                break;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn first_param(params: &str) -> u32 {
    nth_param(params, 0).unwrap_or(1)
}

fn nth_param(params: &str, idx: usize) -> Option<u32> {
    params.split(';').nth(idx).and_then(|s| s.parse().ok())
}

fn mods_from_csi(params: &str) -> Mods {
    let mut parts = params.split(';');
    let _ = parts.next();
    let mod_param = parts.next().and_then(|s| s.parse::<u8>().ok()).unwrap_or(1);
    mods_from_param(mod_param)
}

pub(crate) fn mods_from_param(param: u8) -> Mods {
    // xterm: 1 = none, then bitmask: 1=Shift, 2=Alt, 4=Ctrl, 8=Meta/Super
    let bits = param.saturating_sub(1);
    let mut m = Mods::empty();
    if bits & 1 != 0 {
        m |= Mods::SHIFT;
    }
    if bits & 2 != 0 {
        m |= Mods::ALT;
    }
    if bits & 4 != 0 {
        m |= Mods::CTRL;
    }
    if bits & 8 != 0 {
        m |= Mods::SUPER;
    }
    m
}

fn decode_utf8(first: u8, stdin: &mut impl Read) -> io::Result<KeyEvent> {
    let width = match first {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => return Ok(KeyEvent::plain(KeyCode::Esc)),
    };
    let mut buf = [0u8; 4];
    buf[0] = first;
    stdin.read_exact(&mut buf[1..width])?;
    let ch = std::str::from_utf8(&buf[..width])
        .ok()
        .and_then(|s| s.chars().next())
        .unwrap_or('\u{FFFD}');
    Ok(KeyEvent::plain(KeyCode::Char(ch)))
}

fn read_one(stdin: &mut impl Read, b: &mut [u8; 1]) -> io::Result<bool> {
    Ok(stdin.read(b)? != 0)
}

#[cfg(test)]
mod paste_tests {
    use super::normalize_paste;

    #[test]
    fn normalize_crlf_and_cr() {
        assert_eq!(normalize_paste(b"a\r\nb\rc"), "a\nb\nc");
        assert_eq!(normalize_paste(b"plain"), "plain");
        assert_eq!(normalize_paste(b"\r\n"), "\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn keys(bytes: &[u8]) -> Vec<KeyEvent> {
        let mut cur = Cursor::new(bytes);
        let mut out = Vec::new();
        while let Some(k) = read_key(&mut cur).unwrap() {
            out.push(k);
        }
        out
    }

    #[test]
    fn arrows_and_modified_csi() {
        assert_eq!(
            keys(b"\x1b[A\x1b[1;5C\x1b[1;3D"),
            vec![
                KeyEvent::plain(KeyCode::Up),
                KeyEvent::new(KeyCode::Right, Mods::CTRL),
                KeyEvent::new(KeyCode::Left, Mods::ALT),
            ]
        );
    }

    #[test]
    fn meta_esc_prefix_and_ctrl_chords() {
        assert_eq!(
            keys(b"\x1bf\x01\x17"),
            vec![
                KeyEvent::new(KeyCode::Char('f'), Mods::ALT),
                KeyEvent::new(KeyCode::Char('a'), Mods::CTRL),
                KeyEvent::new(KeyCode::Char('w'), Mods::CTRL),
            ]
        );
    }

    #[test]
    fn delete_home_end_tilde() {
        assert_eq!(
            keys(b"\x1b[3~\x1b[1~\x1b[4~"),
            vec![
                KeyEvent::plain(KeyCode::Delete),
                KeyEvent::plain(KeyCode::Home),
                KeyEvent::plain(KeyCode::End),
            ]
        );
    }

    #[test]
    fn page_up_down() {
        assert_eq!(
            keys(b"\x1b[5~\x1b[6~"),
            vec![
                KeyEvent::plain(KeyCode::PageUp),
                KeyEvent::plain(KeyCode::PageDown),
            ]
        );
    }

    #[test]
    fn super_arrow_csi() {
        // iTerm / kitty often report Cmd as Meta (bit 8 → param 9).
        assert_eq!(
            keys(b"\x1b[1;9D\x1b[1;9C"),
            vec![
                KeyEvent::new(KeyCode::Left, Mods::SUPER),
                KeyEvent::new(KeyCode::Right, Mods::SUPER),
            ]
        );
    }

    #[test]
    fn bracketed_paste() {
        assert_eq!(
            keys(b"\x1b[200~hello\nworld\x1b[201~"),
            vec![KeyEvent::plain(KeyCode::Paste("hello\nworld".into()))]
        );
    }

    #[test]
    fn modified_enter() {
        assert_eq!(
            keys(b"\x1b[13;2~\x1b[27;5;13~\x1b[13;3u"),
            vec![
                KeyEvent::new(KeyCode::Enter, Mods::SHIFT),
                KeyEvent::new(KeyCode::Enter, Mods::CTRL),
                KeyEvent::new(KeyCode::Enter, Mods::ALT),
            ]
        );
    }

    #[test]
    fn ss3_utf8_and_mod_bits() {
        assert_eq!(keys(b"\x1bOA"), vec![KeyEvent::plain(KeyCode::Up)]);
        assert_eq!(
            keys("é".as_bytes()),
            vec![KeyEvent::plain(KeyCode::Char('é'))]
        );
        assert_eq!(mods_from_param(1), Mods::empty());
        assert!(mods_from_param(5).contains(Mods::CTRL));
        assert!(mods_from_param(9).contains(Mods::SUPER));
    }
}
