//! VT byte stream → [`KeyEvent`] (Unix ttys; Windows consoles behind SSH).
//!
//! Pull-based over a [`ByteSource`] whose reads may time out, so a lone `Esc` is
//! told apart from an escape sequence by a short inter-byte gap ([`ESC_TIMEOUT`])
//! instead of blocking until the next keypress. Terminals feed bytes through
//! [`Pending`], which never waits: an unfinished key reports its deadline and
//! the editor waits for input or that deadline asynchronously.

use std::time::Duration;

use super::keys::{KeyCode, KeyEvent, Mods};

/// `k` with Alt held too.
fn alt(mut k: KeyEvent) -> KeyEvent {
    k.mods |= Mods::ALT;
    k
}

/// Gap after `ESC` that makes it a standalone key rather than a sequence prefix.
pub(crate) const ESC_TIMEOUT: Duration = Duration::from_millis(30);
/// Gap that abandons a started-but-unfinished sequence.
const SEQ_TIMEOUT: Duration = Duration::from_millis(100);

/// Byte input with optional read timeout.
pub(crate) trait ByteSource {
    /// Next byte. `timeout: None` waits indefinitely. `Ok(None)` = timed out or end of input.
    fn next_byte(&mut self, timeout: Option<Duration>) -> std::io::Result<Option<u8>>;
    /// Give back the byte the last `next_byte` returned, to start the next key.
    fn unread(&mut self);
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
        .map(alt),
        b => decode_alt_byte(b, src)?,
    })
}

fn decode_alt_byte(b: u8, src: &mut impl ByteSource) -> std::io::Result<Option<KeyEvent>> {
    let key = match b {
        0x7f | 0x08 => Some(KeyEvent::plain(KeyCode::Backspace)),
        0x1b => Some(KeyEvent::plain(KeyCode::Esc)),
        b => decode(b, src)?,
    };
    Ok(key.map(alt))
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
    Mods::from_flags(
        bits,
        [
            (1, Mods::SHIFT),
            (2, Mods::ALT),
            (4, Mods::CTRL),
            (8, Mods::SUPER),
        ],
    )
}

/// Bracketed paste end marker.
const PASTE_END: &[u8] = b"\x1b[201~";
/// Most bytes of one paste kept; the rest, up to its end marker, is dropped
/// as it arrives (a host that never ends a paste cannot grow the buffer).
/// The same budget as the whole history's.
const MAX_PASTE: usize = 1 << 20;

/// Body of a bracketed paste, up to `CSI 201 ~`. Blocks: the host has promised the
/// end marker, and splitting a paste back into keys could submit half of it.
fn read_paste(src: &mut impl ByteSource) -> std::io::Result<String> {
    let mut data = Vec::with_capacity(256);
    while let Some(b) = src.next_byte(None)? {
        data.push(b);
        if data.ends_with(PASTE_END) {
            data.truncate(data.len() - PASTE_END.len());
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
            Some(b) if b & 0xc0 == 0x80 => *slot = b,
            // Not a continuation (an 8-bit Meta key, a stray byte): drop the
            // lead alone, the byte starts the next key.
            Some(_) => {
                src.unread();
                return Ok(None);
            }
            None => return Ok(None),
        }
    }
    Ok(std::str::from_utf8(&buf[..width])
        .ok()
        .and_then(|s| s.chars().next())
        .map(|c| KeyEvent::plain(KeyCode::Char(c))))
}

/// Terminal bytes decoded without ever waiting: a key whose bytes are all
/// here decodes now; an unfinished one (a lone `Esc`, a split sequence, a
/// paste in progress) stalls with the deadline the decoder would have waited
/// for, and the caller waits — asynchronously — for more bytes or that
/// deadline, then calls [`expire`](Self::expire). Re-decoding from the
/// stalled key's first byte gives exactly what a blocking read would have.
#[derive(Debug, Default)]
pub(crate) struct Pending {
    buf: Vec<u8>,
    /// Start of the next undecoded key.
    pos: usize,
    stall: Option<Stall>,
    /// The stall's deadline passed: decode with its timeout expired.
    expired: bool,
}

#[derive(Debug)]
struct Stall {
    /// Buffer length when the decode stalled (no new bytes: still stalled).
    len: usize,
    /// When the wait would have timed out; `None` waits for more input only.
    deadline: Option<std::time::Instant>,
}

/// Replays buffered bytes; past the end it either times out (an expired
/// stall) or stops the decode (`WouldBlock`), noting the wait it wanted.
struct Replay<'a> {
    bytes: &'a [u8],
    used: usize,
    expired: bool,
    /// The decode ran out of bytes; `wanted` is the wait it asked for.
    stalled: bool,
    wanted: Option<Duration>,
}

/// One step of [`Pending::next_key`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decoded {
    Key(KeyEvent),
    /// Bytes consumed with no key meaning (mouse report, focus event).
    Nothing,
    /// An unfinished key needs more input (or its deadline).
    NeedMore,
    /// A key record from a console in win32-input-mode.
    Win32(Win32Key),
    /// A reply to a query.
    Report(Report),
}

impl ByteSource for Replay<'_> {
    fn next_byte(&mut self, timeout: Option<Duration>) -> std::io::Result<Option<u8>> {
        if let Some(&b) = self.bytes.get(self.used) {
            self.used += 1;
            return Ok(Some(b));
        }
        if self.expired && timeout.is_some() {
            return Ok(None);
        }
        (self.stalled, self.wanted) = (true, timeout);
        Err(std::io::ErrorKind::WouldBlock.into())
    }

    fn unread(&mut self) {
        self.used -= 1;
    }
}

impl Pending {
    /// Room for `n` more bytes: read into the returned slice, then
    /// [`commit`](Self::commit) how many arrived.
    pub(crate) fn spare(&mut self, n: usize) -> &mut [u8] {
        if self.pos > 0 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            if let Some(s) = &mut self.stall {
                s.len -= self.pos;
            }
            self.pos = 0;
        }
        let len = self.buf.len();
        self.buf.resize(len + n, 0);
        &mut self.buf[len..]
    }

    /// Keep `read` of the `n` bytes [`spare`](Self::spare) made room for.
    #[cfg(unix)]
    pub(crate) fn commit(&mut self, read: usize, n: usize) {
        let len = self.buf.len() - n + read;
        self.buf.truncate(len);
    }

    /// Append bytes that arrived.
    #[cfg(any(windows, test, fuzzing))]
    pub(crate) fn extend(&mut self, bytes: &[u8]) {
        let dst = self.spare(bytes.len());
        dst.copy_from_slice(bytes);
    }

    /// [`next_key`](Self::next_key) can make progress without new input.
    pub(crate) fn ready(&self) -> bool {
        self.pos < self.buf.len()
            && self
                .stall
                .as_ref()
                .is_none_or(|s| self.expired || s.len != self.buf.len())
    }

    /// When an unfinished key stops waiting for more bytes.
    pub(crate) fn deadline(&self) -> Option<std::time::Instant> {
        self.stall.as_ref().and_then(|s| s.deadline)
    }

    /// Time out where the decode stalled, if its deadline is past at `now`
    /// (another decoder's earlier deadline must not cut this one short).
    pub(crate) fn expire(&mut self, now: std::time::Instant) {
        if self.deadline().is_some_and(|at| at <= now) {
            self.expired = true;
        }
    }

    /// No more bytes will come for this stream: the next decode times out
    /// where it stalled, whatever its deadline.
    #[cfg(windows)]
    pub(crate) fn time_out(&mut self) {
        if self.deadline().is_some() {
            self.expired = true;
        }
    }

    /// Decode the next key from the bytes that are here.
    pub(crate) fn next_key(&mut self) -> std::io::Result<Decoded> {
        if !self.ready() {
            return Ok(Decoded::NeedMore);
        }
        // A paste in progress (the only untimed stall) waits for its end
        // marker: new bytes without it cannot finish it, so only they are
        // scanned, not the whole paste again (colored logs have ESC in every
        // read).
        if let Some(s) = &mut self.stall
            && s.deadline.is_none()
        {
            // The marker may straddle reads: look back over all but its last byte.
            let tail = PASTE_END.len() - 1;
            let from = s.len.saturating_sub(tail).max(self.pos);
            // Past the budget, what the paste keeps ends (its start `CSI 200 ~` included).
            let keep = memchr::memchr(b'~', &self.buf[self.pos..])
                .map_or(self.buf.len(), |i| self.pos + i + 1 + MAX_PASTE);
            match paste_end(&self.buf[from..]) {
                None => {
                    if self.buf.len() > keep + tail {
                        let len = self.buf.len();
                        cut(&mut self.buf, keep..len - tail);
                    }
                    s.len = self.buf.len();
                    return Ok(Decoded::NeedMore);
                }
                Some(at) if from + at > keep => cut(&mut self.buf, keep..from + at),
                Some(_) => {}
            }
        }
        let expired = std::mem::take(&mut self.expired);
        match csi(&self.buf[self.pos..]) {
            Csi::Win32(key, len) => {
                self.pos += len;
                self.stall = None;
                return Ok(Decoded::Win32(key));
            }
            Csi::Report(report, len) => {
                self.pos += len;
                self.stall = None;
                return Ok(Decoded::Report(report));
            }
            Csi::Incomplete if !expired => {
                self.stall = Some(Stall {
                    len: self.buf.len(),
                    deadline: Some(std::time::Instant::now() + SEQ_TIMEOUT),
                });
                return Ok(Decoded::NeedMore);
            }
            // Expired mid-sequence: `decode` drops the truncated sequence.
            Csi::Incomplete | Csi::Other => {}
        }
        let (first, rest) = (self.buf[self.pos], &self.buf[self.pos + 1..]);
        let mut src = Replay {
            bytes: rest,
            used: 0,
            expired,
            stalled: false,
            wanted: None,
        };
        match decode(first, &mut src) {
            Ok(key) => {
                self.pos += 1 + src.used;
                self.stall = None;
                Ok(key.map_or(Decoded::Nothing, Decoded::Key))
            }
            Err(_) if src.stalled => {
                self.stall = Some(Stall {
                    len: self.buf.len(),
                    deadline: src.wanted.map(|t| std::time::Instant::now() + t),
                });
                Ok(Decoded::NeedMore)
            }
            Err(e) => Err(e),
        }
    }
}

/// Remove `r` from `buf`, moving what follows down.
fn cut(buf: &mut Vec<u8>, r: std::ops::Range<usize>) {
    buf.copy_within(r.end.., r.start);
    buf.truncate(buf.len() - r.len());
}

/// Where the paste end marker starts in `bytes`, if they hold all of it.
fn paste_end(bytes: &[u8]) -> Option<usize> {
    memchr::memchr_iter(0x1b, bytes).find(|&i| bytes[i..].starts_with(PASTE_END))
}

/// A key record serialized by the console host in win32-input-mode
/// (`CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`): exact virtual key, scan code,
/// UTF-16 unit, key-down, control-key state and repeat count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Win32Key {
    pub(crate) vk: u16,
    pub(crate) unit: u16,
    pub(crate) down: bool,
    pub(crate) state: u32,
    pub(crate) repeat: u16,
}

/// A terminal's answer to a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Report {
    /// DECRPM `CSI ? mode ; value $ y`: 1 set, 2 reset, 3/4 permanent, 0 unknown.
    Mode { mode: u32, value: u32 },
    /// Primary device attributes `CSI ? … c`: answered by every terminal, so
    /// it marks the end of the replies to queries sent before it.
    Attributes,
}

/// What a CSI sequence at the start of `b` is, if it is one of ours.
enum Csi {
    Win32(Win32Key, usize),
    Report(Report, usize),
    /// Not ours (or not CSI): leave it to [`decode`].
    Other,
    /// A prefix of one of ours: needs more bytes.
    Incomplete,
}

/// Recognize the CSI forms that carry records and query replies, which
/// [`decode`] ignores: `ESC [ [?] params [$] final`, params at most 6.
fn csi(bytes: &[u8]) -> Csi {
    const MAX: usize = 48;
    if bytes.first() != Some(&0x1b) {
        return Csi::Other;
    }
    // A lone `ESC` keeps `decode`'s short Esc gap.
    if bytes.get(1) != Some(&b'[') {
        return Csi::Other;
    }
    let mut at = 2;
    let private = bytes.get(at) == Some(&b'?');
    if private {
        at += 1;
    }
    let mut params = [0u32; 6];
    let mut count = 0;
    let mut any = false;
    loop {
        let Some(&byte) = bytes.get(at) else {
            // `ESC [` alone is left to `decode` (same wait either way).
            return if at > 2 && at < MAX {
                Csi::Incomplete
            } else {
                Csi::Other
            };
        };
        match byte {
            b'0'..=b'9' if count < params.len() => {
                params[count] = params[count]
                    .saturating_mul(10)
                    .saturating_add(u32::from(byte - b'0'));
                any = true;
            }
            b';' if count + 1 < params.len() => count += 1,
            b'$' if private => {
                return match bytes.get(at + 1) {
                    Some(b'y') => Csi::Report(
                        Report::Mode {
                            mode: params[0],
                            value: params[1],
                        },
                        at + 2,
                    ),
                    Some(_) => Csi::Other,
                    None => Csi::Incomplete,
                };
            }
            b'c' if private => return Csi::Report(Report::Attributes, at + 1),
            b'_' if !private && any => {
                let param = |k: usize| u16::try_from(params[k]).unwrap_or(0);
                let key = Win32Key {
                    vk: param(0),
                    unit: param(2),
                    down: params[3] != 0,
                    state: params[4],
                    // Repeat count defaults to 1.
                    repeat: if count >= 5 { param(5).max(1) } else { 1 },
                };
                return Csi::Win32(key, at + 1);
            }
            _ => return Csi::Other,
        }
        at += 1;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn pending_recognizes_records_and_replies() {
        let key = |p: &mut Pending| p.next_key().expect("decode");
        let mut p = Pending::default();
        // Shift+Enter as conhost serializes it in win32-input-mode.
        p.extend(b"\x1b[13;28;13;1;16;1_");
        assert_eq!(
            key(&mut p),
            Decoded::Win32(Win32Key {
                vk: 13,
                unit: 13,
                down: true,
                state: 16,
                repeat: 1
            })
        );
        // Repeat count defaults to 1 when omitted.
        p.extend(b"\x1b[65;30;97;1;0_");
        assert!(matches!(
            key(&mut p),
            Decoded::Win32(Win32Key { repeat: 1, .. })
        ));
        // DECRPM and DA1 replies.
        p.extend(b"\x1b[?9001;1$y\x1b[?61;1;6c");
        assert_eq!(
            key(&mut p),
            Decoded::Report(Report::Mode {
                mode: 9001,
                value: 1
            })
        );
        assert_eq!(key(&mut p), Decoded::Report(Report::Attributes));
        // A record split across reads waits for the rest.
        p.extend(b"\x1b[88;45;1");
        assert_eq!(key(&mut p), Decoded::NeedMore);
        p.extend(b"20;1;2;1_");
        assert!(matches!(
            key(&mut p),
            Decoded::Win32(Win32Key {
                vk: 88,
                state: 2,
                ..
            })
        ));
        // Other CSI keys still go to the key decoder; a lone Esc keeps its gap.
        p.extend(b"\x1b[13;2u");
        assert_eq!(
            key(&mut p),
            Decoded::Key(KeyEvent::new(KeyCode::Enter, Mods::SHIFT))
        );
        p.extend(b"\x1b");
        assert_eq!(key(&mut p), Decoded::NeedMore);
        let wait = p.deadline().expect("deadline") - std::time::Instant::now();
        assert!(
            wait <= ESC_TIMEOUT,
            "Esc gap, not the sequence timeout: {wait:?}"
        );
    }

    /// `Pending` never waits: unfinished keys report a deadline and finish
    /// when more bytes arrive, or time out once expired — the same keys a
    /// blocking read with timeouts would produce.
    #[test]
    fn pending_decodes_without_waiting() {
        let key = |p: &mut Pending| p.next_key().expect("decode");
        let mut p = Pending::default();

        // A lone Esc waits ESC_TIMEOUT, then is the Esc key.
        p.extend(b"\x1b");
        assert_eq!(key(&mut p), Decoded::NeedMore);
        assert!(p.deadline().is_some(), "Esc waits for its gap");
        assert!(!p.ready(), "nothing new: no busy loop");
        p.expire(later());
        assert_eq!(key(&mut p), Decoded::Key(KeyEvent::plain(KeyCode::Esc)));
        assert_eq!(p.deadline(), None);

        // Esc then the rest of a sequence before the gap: one key.
        p.extend(b"\x1b");
        assert_eq!(key(&mut p), Decoded::NeedMore);
        p.extend(b"[A");
        assert_eq!(key(&mut p), Decoded::Key(KeyEvent::plain(KeyCode::Up)));

        // A UTF-8 character split across reads.
        p.extend(&[0xc3]);
        assert_eq!(key(&mut p), Decoded::NeedMore);
        p.extend(&[0xa9]);
        assert_eq!(
            key(&mut p),
            Decoded::Key(KeyEvent::plain(KeyCode::Char('é')))
        );

        // A mouse report is consumed as nothing.
        p.extend(b"\x1b[<0;10;5M");
        assert_eq!(key(&mut p), Decoded::Nothing);
        assert_eq!(key(&mut p), Decoded::NeedMore, "drained");
    }

    #[test]
    fn pending_paste_spans_reads_and_never_times_out() {
        let key = |p: &mut Pending| p.next_key().expect("decode");
        let mut p = Pending::default();
        p.extend(b"\x1b[200~hel");
        assert_eq!(key(&mut p), Decoded::NeedMore);
        assert_eq!(p.deadline(), None, "a paste waits for its end only");
        p.expire(later());
        p.extend(b"lo");
        assert_eq!(key(&mut p), Decoded::NeedMore, "no ESC: not re-scanned");
        // The end marker straddles two reads.
        p.extend(b"\x1b[20");
        assert_eq!(key(&mut p), Decoded::NeedMore);
        p.extend(b"1~x");
        assert_eq!(
            key(&mut p),
            Decoded::Key(KeyEvent::plain(KeyCode::Paste("hello".into())))
        );
        assert_eq!(
            key(&mut p),
            Decoded::Key(KeyEvent::plain(KeyCode::Char('x')))
        );
        assert!(!p.ready());
    }

    /// A colored paste (ESC in every read) is scanned once, not re-decoded
    /// from its start per read: quadratic before, about a second here.
    #[test]
    fn colored_paste_is_scanned_once() {
        let line = "\x1b[31merror\x1b[0m: x\n";
        let body = line.repeat(1 << 14);
        let mut p = Pending::default();
        p.extend(b"\x1b[200~");
        for chunk in body.as_bytes().chunks(4096) {
            p.extend(chunk);
            assert_eq!(p.next_key().expect("decode"), Decoded::NeedMore);
        }
        p.extend(PASTE_END);
        assert_eq!(
            p.next_key().expect("decode"),
            Decoded::Key(KeyEvent::plain(KeyCode::Paste(body)))
        );
    }

    /// A paste over the budget keeps its first `MAX_PASTE` bytes, drops the
    /// rest as it arrives (the buffer stays bounded), and still ends at its
    /// marker, with the keys after it intact.
    #[test]
    fn paste_over_the_budget_is_cut() {
        let mut p = Pending::default();
        p.extend(b"\x1b[200~");
        let chunk = [b'x'; 4096];
        for _ in 0..(MAX_PASTE / chunk.len()) * 2 {
            p.extend(&chunk);
            assert_eq!(p.next_key().expect("decode"), Decoded::NeedMore);
            assert!(
                p.buf.len() <= MAX_PASTE + 4096 + 16,
                "bounded: {}",
                p.buf.len()
            );
        }
        p.extend(b"yy\x1b[20");
        assert_eq!(p.next_key().expect("decode"), Decoded::NeedMore);
        p.extend(b"1~z");
        let Decoded::Key(KeyEvent {
            code: KeyCode::Paste(text),
            ..
        }) = p.next_key().expect("decode")
        else {
            panic!("a paste");
        };
        assert_eq!(text.len(), MAX_PASTE, "the first MAX_PASTE bytes");
        assert!(
            text.bytes().all(|b| b == b'x'),
            "nothing from the dropped part"
        );
        assert_eq!(
            p.next_key().expect("decode"),
            Decoded::Key(KeyEvent::plain(KeyCode::Char('z')))
        );
    }

    /// `Pending` (never waits; expired at each gap) decodes random input
    /// split into random bursts to the keys a blocking read of the same
    /// bursts gives: its re-decode-on-stall design is exactly that.
    #[test]
    fn pending_matches_blocking_decode() {
        const PIECES: &[&[u8]] = &[
            b"a",
            b"Z",
            b"\r",
            b"\n",
            b"\t",
            b"\x7f",
            b"\x01",
            b"\x1b",
            b"\x1b[",
            b"\x1b[A",
            b"\x1b[1;5C",
            b"\x1bO",
            b"\x1bOP",
            b"\x1b[3~",
            b"\x1b[13;2u",
            b"\x1b[<0;1;2M",
            b"\x1b[200~",
            b"\x1b[201~",
            b"\xc3",
            b"\xa9",
            "é".as_bytes(),
            "👍".as_bytes(),
            b"\xe1",
            b"\x1b\x1b[B",
            b";",
            b"2",
        ];
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..5_000 {
            let bytes: Vec<u8> = (0..next() % 12)
                .flat_map(|_| {
                    PIECES[(next() % PIECES.len() as u64) as usize]
                        .iter()
                        .copied()
                })
                .collect();
            let mut cuts: Vec<usize> = (0..next() % 4)
                .map(|_| (next() as usize) % (bytes.len() + 1))
                .collect();
            cuts.sort_unstable();
            let mut bursts: Vec<&[u8]> = Vec::new();
            let mut at = 0;
            for c in cuts.into_iter().chain([bytes.len()]) {
                bursts.push(&bytes[at..c]);
                at = c;
            }
            // Two gaps with no bytes between are one gap.
            bursts.retain(|b| !b.is_empty());
            // A paste left open waits forever here but ends with the input
            // there: close any, both ways.
            bursts.push(PASTE_END);
            let want = keys_b(&bursts);
            let mut p = Pending::default();
            let mut got = Vec::new();
            let drain = |p: &mut Pending, got: &mut Vec<KeyEvent>| loop {
                match p.next_key().expect("decode") {
                    Decoded::Key(k) => got.push(k),
                    Decoded::NeedMore => break,
                    _ => {}
                }
            };
            for b in &bursts {
                p.extend(b);
                drain(&mut p, &mut got);
                // The gap: a stalled key's wait times out.
                while p.deadline().is_some() {
                    p.expire(later());
                    drain(&mut p, &mut got);
                }
            }
            assert_eq!(got, want, "round {round}: {bursts:?}");
        }
    }

    /// Past every deadline a test sets.
    fn later() -> std::time::Instant {
        std::time::Instant::now() + Duration::from_secs(1)
    }

    #[test]
    fn expire_waits_for_its_own_deadline() {
        let mut p = Pending::default();
        p.extend(b"\x1b[");
        assert_eq!(p.next_key().expect("decode"), Decoded::NeedMore);
        // An earlier deadline elsewhere (a lone Esc's 30 ms) passed, not this one.
        p.expire(std::time::Instant::now());
        assert_eq!(
            p.next_key().expect("decode"),
            Decoded::NeedMore,
            "still waiting"
        );
        p.extend(b"A");
        assert_eq!(
            p.next_key().expect("decode"),
            Decoded::Key(KeyEvent::plain(KeyCode::Up)),
            "the sequence still finishes"
        );
    }

    #[test]
    fn pending_compacts_consumed_bytes() {
        let mut p = Pending::default();
        for _ in 0..10_000 {
            p.extend(b"ab");
            assert!(matches!(p.next_key(), Ok(Decoded::Key(_))));
            assert!(matches!(p.next_key(), Ok(Decoded::Key(_))));
        }
        assert!(
            p.buf.len() < 64,
            "consumed bytes are dropped: {}",
            p.buf.len()
        );
    }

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

        fn unread(&mut self) {
            self.j -= 1;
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
        // A lead byte without its continuation (8-bit Meta: Alt+a is `0xE1`)
        // drops alone; the next keys survive, blocking or not.
        let ab = [
            KeyEvent::plain(KeyCode::Char('a')),
            KeyEvent::plain(KeyCode::Char('b')),
        ];
        assert_eq!(keys(b"\xe1ab"), ab);
        assert_eq!(keys(b"\xe1\x81ab"), ab, "two of three bytes");
        let mut p = Pending::default();
        p.extend(b"\xe1ab");
        assert_eq!(p.next_key().expect("decode"), Decoded::Nothing);
        assert_eq!(p.next_key().expect("decode"), Decoded::Key(ab[0].clone()));
        assert_eq!(p.next_key().expect("decode"), Decoded::Key(ab[1].clone()));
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

        fn unread(&mut self) {
            self.pos -= 1;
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
