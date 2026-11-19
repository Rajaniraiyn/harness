//! VT byte stream → [`KeyEvent`] (Unix ttys).
//!
//! Pull-based over a [`ByteSource`] whose reads may time out, so a lone `Esc` is
//! told apart from an escape sequence by a short inter-byte gap ([`ESC_TIMEOUT`])
//! instead of blocking until the next keypress.

use std::time::Duration;

use super::keys::{KeyCode, KeyEvent, Mods};

trait WithMods {
    fn with(self, mods: Mods) -> Self;
}

impl WithMods for KeyEvent {
    fn with(mut self, mods: Mods) -> Self {
        self.mods |= mods;
        self
    }
}

/// Gap after `ESC` that makes it a standalone key rather than a sequence prefix.
pub(crate) const ESC_TIMEOUT: Duration = Duration::from_millis(30);
/// Gap that abandons a started-but-unfinished sequence.
const SEQ_TIMEOUT: Duration = Duration::from_millis(100);

/// Byte input with optional read timeout.
pub(crate) trait ByteSource {
    /// Next byte. `timeout: None` waits indefinitely. `Ok(None)` = timed out or end of input.
    fn next_byte(&mut self, timeout: Option<Duration>) -> std::io::Result<Option<u8>>;
}

/// Decode one key starting with `first`. `Ok(None)`: a recognized sequence with no
/// key meaning (mouse report, focus event, truncated sequence) — ignore it.
pub(crate) fn decode(first: u8, src: &mut impl ByteSource) -> std::io::Result<Option<KeyEvent>> {
    Ok(Some(match first {
        // CR = Enter (ICRNL is off); LF = Ctrl+J.
        b'\r' => KeyEvent::plain(KeyCode::Enter),
        b'\n' => KeyEvent::new(KeyCode::Char('j'), Mods::CTRL),
        b'\t' => KeyEvent::plain(KeyCode::Tab),
        0x7f => KeyEvent::plain(KeyCode::Backspace),
        0x1b => return decode_esc(src),
        b if b < 0x20 => ctrl_byte(b),
        b if b < 0x80 => KeyEvent::plain(KeyCode::Char(b as char)),
        b => return decode_utf8(b, src),
    }))
}

/// C0 control byte → `Ctrl+<key>` (`0x08` is Ctrl+H, not a guess at Ctrl+Backspace:
/// terminals with `stty erase ^H` send it for plain Backspace).
fn ctrl_byte(b: u8) -> KeyEvent {
    let ch = match b {
        0 => ' ',
        0x01..=0x1a => (b + 0x60) as char,
        _ => (b | 0x40) as char, // 0x1c..=0x1f → \ ] ^ _
    };
    KeyEvent::new(KeyCode::Char(ch), Mods::CTRL)
}

fn decode_esc(src: &mut impl ByteSource) -> std::io::Result<Option<KeyEvent>> {
    let Some(b) = src.next_byte(Some(ESC_TIMEOUT))? else {
        return Ok(Some(KeyEvent::plain(KeyCode::Esc)));
    };
    Ok(match b {
        b'[' => decode_csi(src)?,
        b'O' => decode_ss3(src)?,
        // ESC ESC … — Alt+Esc, or Alt+<sequence> (some macOS Option mappings).
        0x1b => match src.next_byte(Some(ESC_TIMEOUT))? {
            None => Some(KeyEvent::plain(KeyCode::Esc)),
            Some(b'[') => decode_csi(src)?,
            Some(b'O') => decode_ss3(src)?,
            Some(b) => decode_alt_byte(b, src)?,
        }
        .map(|k| k.with(Mods::ALT)),
        b => decode_alt_byte(b, src)?,
    })
}

fn decode_alt_byte(b: u8, src: &mut impl ByteSource) -> std::io::Result<Option<KeyEvent>> {
    let key = match b {
        0x7f | 0x08 => Some(KeyEvent::plain(KeyCode::Backspace)),
        0x1b => Some(KeyEvent::plain(KeyCode::Esc)),
        b => decode(b, src)?,
    };
    Ok(key.map(|k| k.with(Mods::ALT)))
}

fn decode_ss3(src: &mut impl ByteSource) -> std::io::Result<Option<KeyEvent>> {
    let Some(b) = src.next_byte(Some(SEQ_TIMEOUT))? else {
        // `ESC O` then silence: Alt+Shift+O.
        return Ok(Some(KeyEvent::new(KeyCode::Char('O'), Mods::ALT)));
    };
    // `ESC O <mod> <final>` (rxvt, old xterm): the modifier comes first.
    if let Some(m) = char::from(b).to_digit(10) {
        let Some(f) = src.next_byte(Some(SEQ_TIMEOUT))? else {
            return Ok(None);
        };
        return Ok(cursor_key(f).map(|k| KeyEvent::new(k, mods_from_param(m))));
    }
    Ok(cursor_key(b)
        .or_else(|| (b == b'M').then_some(KeyCode::Enter))
        .map(KeyEvent::plain))
}

fn cursor_key(final_byte: u8) -> Option<KeyCode> {
    Some(match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        _ => return None,
    })
}

/// CSI: `ESC [ params intermediates final` (ECMA-48 byte classes).
fn decode_csi(src: &mut impl ByteSource) -> std::io::Result<Option<KeyEvent>> {
    let mut params = [0u8; 32];
    let mut len = 0usize;
    let mut unsupported = false;
    let final_byte = loop {
        let Some(b) = src.next_byte(Some(SEQ_TIMEOUT))? else {
            return Ok(None);
        };
        match b {
            0x30..=0x3f if len < params.len() => {
                params[len] = b;
                len += 1;
            }
            0x20..=0x3f => unsupported = true, // intermediates / overlong params
            0x40..=0x7e => break b,
            _ => return Ok(None), // C0/DEL inside CSI: malformed
        }
    };
    let params = &params[..len];
    // Private markers (`<` SGR mouse, `?` mode reports, `>`/`=` DA): not keys.
    if unsupported || params.first().is_some_and(|b| (b'<'..=b'?').contains(b)) {
        return Ok(None);
    }
    let p = |i: usize| param(params, i);
    let mods = mods_from_param(p(1).unwrap_or(1));

    if let Some(code) = cursor_key(final_byte) {
        return Ok(Some(KeyEvent::new(code, mods)));
    }
    Ok(match final_byte {
        b'Z' => Some(KeyEvent::new(KeyCode::Tab, Mods::SHIFT | mods)),
        b'~' => match p(0).unwrap_or(0) {
            1 | 7 => Some(KeyEvent::new(KeyCode::Home, mods)),
            3 => Some(KeyEvent::new(KeyCode::Delete, mods)),
            4 | 8 => Some(KeyEvent::new(KeyCode::End, mods)),
            5 => Some(KeyEvent::new(KeyCode::PageUp, mods)),
            6 => Some(KeyEvent::new(KeyCode::PageDown, mods)),
            // xterm modifyOtherKeys: `CSI 27 ; mods ; code ~`.
            27 => p(2).and_then(|cp| codepoint_key(cp, mods)),
            200 => Some(KeyEvent::plain(KeyCode::Paste(read_paste(src)?))),
            _ => None,
        },
        // fixterms / kitty: `CSI code ; mods u`.
        b'u' => p(0).and_then(|cp| codepoint_key(cp, mods)),
        _ => None,
    })
}

/// `i`-th `;` field; `:` sub-parameters (kitty) keep only the first.
fn param(params: &[u8], i: usize) -> Option<u32> {
    let field = params.split(|&b| b == b';').nth(i)?;
    let head = field.split(|&b| b == b':').next()?;
    std::str::from_utf8(head).ok()?.parse().ok()
}

fn codepoint_key(cp: u32, mods: Mods) -> Option<KeyEvent> {
    let code = match cp {
        13 => KeyCode::Enter,
        9 => KeyCode::Tab,
        8 | 127 => KeyCode::Backspace,
        27 => KeyCode::Esc,
        cp => KeyCode::Char(char::from_u32(cp).filter(|c| !c.is_control())?),
    };
    Some(KeyEvent::new(code, mods))
}

/// xterm modifier parameter: `1 + bits` (Shift=1, Alt=2, Ctrl=4, Meta/Super=8).
pub(crate) fn mods_from_param(param: u32) -> Mods {
    let bits = param.saturating_sub(1);
    let mut m = Mods::NONE;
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

/// Body of a bracketed paste, up to `CSI 201 ~`. Blocks: the host has promised the
/// end marker, and splitting a paste back into keys could submit half of it.
fn read_paste(src: &mut impl ByteSource) -> std::io::Result<String> {
    const END: &[u8] = b"\x1b[201~";
    let mut data = Vec::with_capacity(256);
    while let Some(b) = src.next_byte(None)? {
        data.push(b);
        if data.ends_with(END) {
            data.truncate(data.len() - END.len());
            break;
        }
    }
    Ok(normalize_newlines(&data))
}

/// `\r\n` / `\r` → `\n`, lossy UTF-8.
pub(crate) fn normalize_newlines(data: &[u8]) -> String {
    if memchr::memchr(b'\r', data).is_none() {
        return String::from_utf8_lossy(data).into_owned();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some(i) = memchr::memchr(b'\r', rest) {
        out.extend_from_slice(&rest[..i]);
        out.push(b'\n');
        rest = &rest[i + 1..];
        if let [b'\n', tail @ ..] = rest {
            rest = tail;
        }
    }
    out.extend_from_slice(rest);
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_utf8(first: u8, src: &mut impl ByteSource) -> std::io::Result<Option<KeyEvent>> {
    let width = match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Ok(None),
    };
    let mut buf = [first, 0, 0, 0];
    for slot in &mut buf[1..width] {
        match src.next_byte(Some(SEQ_TIMEOUT))? {
            Some(b) => *slot = b,
            None => return Ok(None),
        }
    }
    Ok(std::str::from_utf8(&buf[..width])
        .ok()
        .and_then(|s| s.chars().next())
        .map(|c| KeyEvent::plain(KeyCode::Char(c))))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Bytes in bursts: inside a burst bytes are immediate; at a burst boundary a
    /// timed read times out, an untimed read continues with the next burst.
    pub(crate) struct Bursts<'a> {
        chunks: &'a [&'a [u8]],
        i: usize,
        j: usize,
    }

    impl<'a> Bursts<'a> {
        pub(crate) fn new(bursts: &'a [&'a [u8]]) -> Self {
            Self {
                chunks: bursts,
                i: 0,
                j: 0,
            }
        }
    }

    impl ByteSource for Bursts<'_> {
        fn next_byte(&mut self, timeout: Option<Duration>) -> std::io::Result<Option<u8>> {
            loop {
                let Some(burst) = self.chunks.get(self.i) else {
                    return Ok(None);
                };
                if let Some(&b) = burst.get(self.j) {
                    self.j += 1;
                    return Ok(Some(b));
                }
                if timeout.is_some() {
                    // Consume the gap so the next read starts the next burst.
                    self.i += 1;
                    self.j = 0;
                    return Ok(None);
                }
                self.i += 1;
                self.j = 0;
            }
        }
    }

    fn keys_b(bursts: &[&[u8]]) -> Vec<KeyEvent> {
        let mut src = Bursts::new(bursts);
        let mut out = Vec::new();
        while let Some(first) = src.next_byte(None).unwrap() {
            if let Some(k) = decode(first, &mut src).unwrap() {
                out.push(k);
            }
        }
        out
    }

    fn keys(bytes: &[u8]) -> Vec<KeyEvent> {
        keys_b(&[bytes])
    }

    fn k(code: KeyCode, mods: Mods) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn arrows_and_modified_csi() {
        assert_eq!(
            keys(b"\x1b[A\x1b[1;5C\x1b[1;3D\x1bOB"),
            vec![
                KeyEvent::plain(KeyCode::Up),
                k(KeyCode::Right, Mods::CTRL),
                k(KeyCode::Left, Mods::ALT),
                KeyEvent::plain(KeyCode::Down),
            ]
        );
    }

    #[test]
    fn lone_esc_is_disambiguated_by_gap() {
        // ESC, pause, 'a' → Esc then plain 'a' (not Alt+a).
        assert_eq!(
            keys_b(&[b"\x1b", b"a"]),
            vec![
                KeyEvent::plain(KeyCode::Esc),
                KeyEvent::plain(KeyCode::Char('a'))
            ]
        );
        // ESC a in one burst → Alt+a.
        assert_eq!(keys(b"\x1ba"), vec![k(KeyCode::Char('a'), Mods::ALT)]);
        // ESC at end of input does not block or vanish.
        assert_eq!(keys(b"\x1b"), vec![KeyEvent::plain(KeyCode::Esc)]);
        // ESC ESC → Alt+Esc; ESC ESC [ A → Alt+Up.
        assert_eq!(keys_b(&[b"\x1b\x1b"]), vec![k(KeyCode::Esc, Mods::ALT)]);
        assert_eq!(keys(b"\x1b\x1b[A"), vec![k(KeyCode::Up, Mods::ALT)]);
        // `ESC O` then gap → Alt+Shift+O, and the next burst decodes normally.
        assert_eq!(
            keys_b(&[b"\x1bO", b"x"]),
            vec![
                k(KeyCode::Char('O'), Mods::ALT),
                KeyEvent::plain(KeyCode::Char('x'))
            ]
        );
    }

    #[test]
    fn truncated_csi_is_dropped_not_misread() {
        assert_eq!(
            keys_b(&[b"\x1b[1;", b"q"]),
            vec![KeyEvent::plain(KeyCode::Char('q'))]
        );
    }

    #[test]
    fn ctrl_bytes() {
        assert_eq!(
            keys(b"\x01\x17\x00\x1c\x08\n\x7f"),
            vec![
                k(KeyCode::Char('a'), Mods::CTRL),
                k(KeyCode::Char('w'), Mods::CTRL),
                k(KeyCode::Char(' '), Mods::CTRL),
                k(KeyCode::Char('\\'), Mods::CTRL),
                k(KeyCode::Char('h'), Mods::CTRL),
                k(KeyCode::Char('j'), Mods::CTRL),
                KeyEvent::plain(KeyCode::Backspace),
            ]
        );
        assert_eq!(keys(b"\x1b\x7f"), vec![k(KeyCode::Backspace, Mods::ALT)]);
        assert_eq!(keys(b"\x1b\r"), vec![k(KeyCode::Enter, Mods::ALT)]);
    }

    #[test]
    fn tilde_keys() {
        assert_eq!(
            keys(b"\x1b[3~\x1b[1~\x1b[4~\x1b[5~\x1b[6;5~\x1b[3;3~\x1b[Z"),
            vec![
                KeyEvent::plain(KeyCode::Delete),
                KeyEvent::plain(KeyCode::Home),
                KeyEvent::plain(KeyCode::End),
                KeyEvent::plain(KeyCode::PageUp),
                k(KeyCode::PageDown, Mods::CTRL),
                k(KeyCode::Delete, Mods::ALT),
                k(KeyCode::Tab, Mods::SHIFT),
            ]
        );
    }

    #[test]
    fn super_arrow_csi() {
        assert_eq!(
            keys(b"\x1b[1;9D\x1b[1;9C"),
            vec![
                k(KeyCode::Left, Mods::SUPER),
                k(KeyCode::Right, Mods::SUPER)
            ]
        );
    }

    #[test]
    fn modified_enter_and_csi_u() {
        assert_eq!(
            keys(b"\x1b[27;2;13~\x1b[27;5;13~\x1b[13;3u\x1b[97;5u\x1b[127:127;1u"),
            vec![
                k(KeyCode::Enter, Mods::SHIFT),
                k(KeyCode::Enter, Mods::CTRL),
                k(KeyCode::Enter, Mods::ALT),
                k(KeyCode::Char('a'), Mods::CTRL),
                KeyEvent::plain(KeyCode::Backspace),
            ]
        );
    }

    #[test]
    fn non_key_reports_are_ignored() {
        // SGR mouse, focus in, DA response, unknown final, then a real key.
        assert_eq!(
            keys(b"\x1b[<0;10;5M\x1b[I\x1b[?62;22c\x1b[2~x"),
            vec![KeyEvent::plain(KeyCode::Char('x'))]
        );
    }

    #[test]
    fn bracketed_paste() {
        assert_eq!(
            keys(b"\x1b[200~hello\r\nworld\x1b[201~!"),
            vec![
                KeyEvent::plain(KeyCode::Paste("hello\nworld".into())),
                KeyEvent::plain(KeyCode::Char('!')),
            ]
        );
        // Split across reads, with an ESC inside the body that is not the end marker.
        assert_eq!(
            keys_b(&[b"\x1b[200~a\x1b[2", b"01x\x1b[20", b"1~"]),
            vec![KeyEvent::plain(KeyCode::Paste("a\x1b[201x".into()))]
        );
    }

    #[test]
    fn utf8() {
        assert_eq!(
            keys("é👍".as_bytes()),
            vec![
                KeyEvent::plain(KeyCode::Char('é')),
                KeyEvent::plain(KeyCode::Char('👍')),
            ]
        );
        assert_eq!(
            keys("\x1bé".as_bytes()),
            vec![k(KeyCode::Char('é'), Mods::ALT)]
        );
        // Invalid lead byte dropped.
        assert_eq!(keys(b"\xffa"), vec![KeyEvent::plain(KeyCode::Char('a'))]);
    }

    #[test]
    fn newline_normalization() {
        assert_eq!(normalize_newlines(b"a\r\nb\rc\r"), "a\nb\nc\n");
        assert_eq!(normalize_newlines(b"plain"), "plain");
        assert_eq!(normalize_newlines(b"\r\n\r\n"), "\n\n");
    }

    #[test]
    fn mod_bits() {
        assert_eq!(mods_from_param(1), Mods::NONE);
        assert_eq!(mods_from_param(0), Mods::NONE);
        assert_eq!(mods_from_param(6), Mods::SHIFT | Mods::CTRL);
        assert!(mods_from_param(9).contains(Mods::SUPER));
    }
}

#[cfg(any(test, kani))]
mod checks {
    use std::io;
    use std::time::Duration;

    use super::{ByteSource, decode};

    /// All input at once; reads past the end time out.
    struct Slice<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl ByteSource for Slice<'_> {
        fn next_byte(&mut self, _: Option<Duration>) -> io::Result<Option<u8>> {
            let b = self.bytes.get(self.pos).copied();
            self.pos += usize::from(b.is_some());
            Ok(b)
        }
    }

    /// Decode `bytes` to the end. Never panics or fails, every step consumes at
    /// least one byte (so decoding terminates), and yields at most one key per byte.
    pub(super) fn decode_all(bytes: &[u8]) -> usize {
        let mut src = Slice { bytes, pos: 0 };
        let mut keys = 0;
        while let Some(first) = src.next_byte(None).expect("slice reads never fail") {
            let start = src.pos;
            let key = decode(first, &mut src).expect("slice reads never fail");
            assert!(
                (start..=bytes.len()).contains(&src.pos),
                "read position {}",
                src.pos
            );
            keys += usize::from(key.is_some());
        }
        assert!(
            keys <= bytes.len(),
            "{keys} keys from {} bytes",
            bytes.len()
        );
        keys
    }

    #[test]
    fn every_short_sequence_decodes() {
        // Escape-sequence structure bytes, every 4-byte arrangement.
        const SEQ: [u8; 14] = [
            0x1b, b'[', b'O', b'1', b';', b'~', b'A', b'2', b'0', 0x7f, b'u', b'<', 0xc3, 0xa9,
        ];
        // Sampled under Miri, exhaustive natively.
        let step = if cfg!(miri) { 37 } else { 1 };
        for a in (0..=u8::MAX).step_by(step) {
            decode_all(&[a]);
            for b in (0..=u8::MAX).step_by(step) {
                decode_all(&[a, b]);
            }
        }
        for i in (0..SEQ.len().pow(4)).step_by(step) {
            let pick = |k: u32| SEQ[i / SEQ.len().pow(k) % SEQ.len()];
            decode_all(&[pick(0), pick(1), pick(2), pick(3)]);
        }
    }
}

#[cfg(kani)]
mod verify {
    /// Any byte sequence of up to 5 bytes decodes without panicking and terminates.
    #[kani::proof]
    #[kani::unwind(8)]
    fn decoder_total_and_progressing() {
        let bytes: [u8; 5] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        super::checks::decode_all(&bytes[..len]);
    }
}
