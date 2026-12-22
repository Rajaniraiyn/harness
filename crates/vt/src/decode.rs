//! One input item from the front of a byte stream: first-byte rules, `ESC`
//! prefixes, SS3, CSI (keys, kitty `CSI u`, modifyOtherKeys, replies,
//! win32-input-mode records), UTF-8.
//!
//! Written against a [`Source`] whose reads may time out, so the same code is
//! the non-blocking [`Decoder`](crate::Decoder)'s core (reads past the
//! buffered bytes *stall*) and the blocking reference model the properties
//! compare it with (reads at a burst boundary *time out*).

use core::time::Duration;

use crate::keys::{Input, KeyCode, KeyEvent, Mods, Report};
use crate::win32::KeyRecord;

/// Gap after `ESC` that makes it a lone Esc rather than a sequence prefix.
pub const ESC_TIMEOUT: Duration = Duration::from_millis(30);
/// Gap that abandons a started-but-unfinished sequence or UTF-8 character.
pub const SEQ_TIMEOUT: Duration = Duration::from_millis(100);
/// Bracketed paste end marker `CSI 201 ~`.
pub const PASTE_END: &[u8] = b"\x1b[201~";
/// Default bound on the bytes one paste keeps; the rest, up to its end
/// marker, is dropped as it arrives.
pub const MAX_PASTE: usize = if cfg!(miri) { 1 << 16 } else { 1 << 20 };
/// CSI parameter bytes accepted; a longer sequence is consumed and dropped.
pub(crate) const CSI_PARAMS: usize = 64;
/// `;` fields whose values are kept (DA1 lists more are cut here); under
/// Kani 3, all a ≤ 5-byte input can hold.
const FIELDS: usize = if cfg!(kani) { 3 } else { 16 };
/// `:` sub-parameters kept per field (kitty: key, shifted key, base key).
const SUBS: usize = 3;

/// The read would have to wait: no byte yet, and its wait has not elapsed.
#[derive(Debug)]
pub(crate) struct Stalled;

/// Bytes whose reads may time out.
pub(crate) trait Source {
    /// The next byte; `Ok(None)` when the `timeout` gap elapsed first.
    fn next(&mut self, timeout: Duration) -> Result<Option<u8>, Stalled>;
    /// Give back the byte the last read returned (it starts the next item).
    fn unread(&mut self);
}

/// What one decode step found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Item {
    /// Something for the caller.
    Input(Input),
    /// Consumed, no meaning (mouse, release events, unknown or truncated sequences).
    Nothing,
    /// `CSI 200 ~`: a bracketed paste body follows (read untimed by the caller).
    PasteStart,
    /// A console key record serialized in win32-input-mode.
    Record(KeyRecord),
}

const fn key(code: KeyCode, mods: Mods) -> Item {
    Item::Input(Input::Key(KeyEvent::new(code, mods)))
}

const fn plain(code: KeyCode) -> Item {
    key(code, Mods::NONE)
}

/// `item` with Alt held too (keys only).
fn alt(item: Item) -> Item {
    match item {
        Item::Input(Input::Key(mut k)) => {
            k.mods |= Mods::ALT;
            Item::Input(Input::Key(k))
        }
        other => other,
    }
}

/// Decode one item that starts with `first`.
pub(crate) fn decode(first: u8, src: &mut impl Source) -> Result<Item, Stalled> {
    if first == 0x1b {
        decode_esc(src)
    } else {
        decode_plain(first, src)
    }
}

/// An item that does not start with `ESC` (no recursion: the Alt prefix
/// path calls this, so proofs need no recursion unwinding).
fn decode_plain(first: u8, src: &mut impl Source) -> Result<Item, Stalled> {
    Ok(match first {
        // CR = Enter (ICRNL is off); LF = Ctrl+J.
        b'\r' => plain(KeyCode::Enter),
        b'\n' => key(KeyCode::Char('j'), Mods::CTRL),
        b'\t' => plain(KeyCode::Tab),
        0x7f => plain(KeyCode::Backspace),
        b if b < 0x20 => ctrl_byte(b),
        b if b < 0x80 => plain(KeyCode::Char(b as char)),
        b => return decode_utf8(b, src),
    })
}

/// C0 byte → `Ctrl+<key>` (`0x08` is Ctrl+H: with `stty erase ^H` it is
/// plain Backspace, so it is not guessed to be Ctrl+Backspace).
fn ctrl_byte(b: u8) -> Item {
    let ch = match b {
        0 => ' ',
        0x01..=0x1a => (b + 0x60) as char,
        _ => (b | 0x40) as char, // 0x1c..=0x1f → \ ] ^ _
    };
    key(KeyCode::Char(ch), Mods::CTRL)
}

fn decode_esc(src: &mut impl Source) -> Result<Item, Stalled> {
    let Some(b) = src.next(ESC_TIMEOUT)? else {
        return Ok(plain(KeyCode::Esc));
    };
    Ok(match b {
        b'[' => decode_csi(src)?,
        b'O' => decode_ss3(src)?,
        // ESC ESC …: Alt+Esc, or Alt+<sequence> (macOS Option mappings).
        0x1b => alt(match src.next(ESC_TIMEOUT)? {
            None => plain(KeyCode::Esc),
            Some(b'[') => decode_csi(src)?,
            Some(b'O') => decode_ss3(src)?,
            Some(b) => decode_alt_byte(b, src)?,
        }),
        b => decode_alt_byte(b, src)?,
    })
}

fn decode_alt_byte(b: u8, src: &mut impl Source) -> Result<Item, Stalled> {
    Ok(alt(match b {
        0x7f | 0x08 => plain(KeyCode::Backspace),
        0x1b => plain(KeyCode::Esc),
        b => decode_plain(b, src)?,
    }))
}

/// SS3 finals: cursor keys, keypad Enter, F1–F4.
fn ss3_key(b: u8) -> Option<KeyCode> {
    cursor_key(b).or(match b {
        b'M' => Some(KeyCode::Enter),
        b'P' => Some(KeyCode::F(1)),
        b'Q' => Some(KeyCode::F(2)),
        b'R' => Some(KeyCode::F(3)),
        b'S' => Some(KeyCode::F(4)),
        _ => None,
    })
}

fn decode_ss3(src: &mut impl Source) -> Result<Item, Stalled> {
    let Some(b) = src.next(SEQ_TIMEOUT)? else {
        // `ESC O` then silence: Alt+Shift+O.
        return Ok(key(KeyCode::Char('O'), Mods::ALT));
    };
    // `ESC O <mod> <final>` (rxvt, old xterm): the modifier comes first.
    if b.is_ascii_digit() {
        let Some(f) = src.next(SEQ_TIMEOUT)? else {
            return Ok(Item::Nothing);
        };
        let mods = Mods::from_param(u32::from(b - b'0'));
        return Ok(ss3_key(f).map_or(Item::Nothing, |k| key(k, mods)));
    }
    Ok(ss3_key(b).map_or(Item::Nothing, plain))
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

/// A parsed `ESC [ private? params intermediate? final`, its parameters
/// read once into a small table as they arrive.
struct Csi {
    /// `vals[f][s]`: field `f`, sub-parameter `s` (`None` when empty).
    vals: [[Option<u32>; SUBS]; FIELDS],
    /// Parameter bytes seen.
    len: usize,
    /// `;` fields (0 when there are no parameter bytes).
    fields: usize,
    /// Current field and sub-parameter while reading.
    f: usize,
    s: usize,
    colon: bool,
    digit: bool,
    /// `<`, `=`, `>` or `?` as the first byte, else 0.
    private: u8,
    /// The intermediate byte (0x20–0x2F), else 0.
    inter: u8,
    /// Overlong, a second intermediate, or bytes out of ECMA-48 order.
    bad: bool,
    fin: u8,
}

impl Csi {
    /// One parameter byte (`0`–`9`, `:`, `;`).
    fn param(&mut self, b: u8) {
        self.len += 1;
        self.fields = self.fields.max(1);
        match b {
            b';' => {
                self.f += 1;
                self.s = 0;
                self.fields += 1;
            }
            b':' => {
                self.s += 1;
                self.colon = true;
            }
            _ => {
                self.digit = true;
                if self.f < FIELDS && self.s < SUBS {
                    let v = &mut self.vals[self.f][self.s];
                    *v = Some(
                        v.unwrap_or(0)
                            .saturating_mul(10)
                            .saturating_add(u32::from(b - b'0')),
                    );
                }
            }
        }
    }

    /// Field `f` (`;`-separated), sub-parameter `s` (`:`-separated); `None`
    /// when absent or empty. Values saturate.
    fn sub(&self, f: usize, s: usize) -> Option<u32> {
        *self.vals.get(f)?.get(s)?
    }

    fn field(&self, f: usize) -> Option<u32> {
        self.sub(f, 0)
    }

    /// The xterm/kitty modifier field (field 1, default 1).
    fn mods(&self) -> Mods {
        Mods::from_param(self.field(1).unwrap_or(1))
    }

    /// Kitty event type (field 1, sub 1): 3 is a key release.
    fn is_release(&self) -> bool {
        self.sub(1, 1) == Some(3)
    }

    /// The kept `;` fields, sub-parameter 0 each (empty → 0).
    fn all_fields(&self) -> Vec<u32> {
        self.vals[..self.fields.min(FIELDS)]
            .iter()
            .map(|v| v[0].unwrap_or(0))
            .collect()
    }
}

/// Read a CSI after `ESC [`. `None`: timed out or malformed (C0, DEL or a
/// non-ASCII byte inside it; that byte is consumed with it).
fn read_csi(src: &mut impl Source) -> Result<Option<Csi>, Stalled> {
    let mut csi = Csi {
        vals: [[None; SUBS]; FIELDS],
        len: 0,
        fields: 0,
        f: 0,
        s: 0,
        colon: false,
        digit: false,
        private: 0,
        inter: 0,
        bad: false,
        fin: 0,
    };
    let mut first = true;
    loop {
        let Some(b) = src.next(SEQ_TIMEOUT)? else {
            return Ok(None);
        };
        match b {
            b'<'..=b'?' if first => csi.private = b,
            0x30..=0x3f => {
                // Private markers only lead; parameters never follow an intermediate.
                if b >= b'<' || csi.inter != 0 || csi.len == CSI_PARAMS {
                    csi.bad = true;
                } else {
                    csi.param(b);
                }
            }
            0x20..=0x2f => {
                csi.bad |= csi.inter != 0;
                csi.inter = b;
            }
            0x40..=0x7e => {
                csi.fin = b;
                return Ok(Some(csi));
            }
            _ => return Ok(None),
        }
        first = false;
    }
}

fn decode_csi(src: &mut impl Source) -> Result<Item, Stalled> {
    let Some(csi) = read_csi(src)? else {
        return Ok(Item::Nothing);
    };
    if csi.bad {
        return Ok(Item::Nothing);
    }
    Ok(match (csi.private, csi.inter) {
        (0, 0) => csi_key(&csi, src)?,
        (b'?', 0) => csi_private_reply(&csi),
        (b'?', b'$') if csi.fin == b'y' => Item::Input(Input::Report(Report::Mode {
            mode: csi.field(0).unwrap_or(0),
            value: csi.field(1).unwrap_or(0).min(255) as u8,
        })),
        // SGR mouse (`<`), DA2/XTVERSION/modifyOtherKeys replies (`>`), …
        _ => Item::Nothing,
    })
}

/// `CSI ? … final` replies.
fn csi_private_reply(csi: &Csi) -> Item {
    let report = match csi.fin {
        b'c' => Report::Attributes(csi.all_fields()),
        b'u' => Report::KittyFlags(csi.field(0).unwrap_or(0)),
        // DECXCPR `CSI ? row ; col [; page] R`.
        b'R' if (2..=3).contains(&csi.fields) => Report::CursorPosition {
            row: csi.field(0).unwrap_or(1),
            col: csi.field(1).unwrap_or(1),
        },
        _ => return Item::Nothing,
    };
    Item::Input(Input::Report(report))
}

/// Non-private CSI with no intermediate: keys, focus, CPR, records, mouse.
fn csi_key(csi: &Csi, src: &mut impl Source) -> Result<Item, Stalled> {
    if csi.is_release() {
        return Ok(Item::Nothing);
    }
    let mods = csi.mods();
    if let Some(code) = cursor_key(csi.fin) {
        return Ok(key(code, mods));
    }
    Ok(match csi.fin {
        // F1, F2, F4 with modifiers (`CSI 1;5P`); `R` is the CPR below.
        b'P' => key(KeyCode::F(1), mods),
        b'Q' => key(KeyCode::F(2), mods),
        b'S' => key(KeyCode::F(4), mods),
        b'Z' => key(KeyCode::Tab, Mods::SHIFT | mods),
        b'~' => tilde(csi, mods),
        b'u' => csi
            .field(0)
            .map_or(Item::Nothing, |cp| kitty_key(cp, csi.sub(0, 1), mods)),
        b'I' if csi.len == 0 => Item::Input(Input::Focus(true)),
        b'O' if csi.len == 0 => Item::Input(Input::Focus(false)),
        // Cursor position report. (Legacy xterm Shift+F3 `CSI 1;2R` reads as one.)
        b'R' if csi.fields == 2 => Item::Input(Input::Report(Report::CursorPosition {
            row: csi.field(0).unwrap_or(1),
            col: csi.field(1).unwrap_or(1),
        })),
        b'_' => record(csi),
        // X10 mouse `CSI M Cb Cx Cy`: three raw bytes follow; consumed.
        b'M' if csi.len == 0 => {
            for _ in 0..3 {
                if src.next(SEQ_TIMEOUT)?.is_none() {
                    break;
                }
            }
            Item::Nothing
        }
        _ => Item::Nothing,
    })
}

/// `CSI n [; mods] ~`.
fn tilde(csi: &Csi, mods: Mods) -> Item {
    let code = match csi.field(0).unwrap_or(0) {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        n @ 11..=15 => KeyCode::F((n - 10) as u8),
        n @ 17..=21 => KeyCode::F((n - 11) as u8),
        n @ 23..=26 => KeyCode::F((n - 12) as u8),
        n @ 28..=29 => KeyCode::F((n - 13) as u8),
        n @ 31..=34 => KeyCode::F((n - 14) as u8),
        // xterm modifyOtherKeys: `CSI 27 ; mods ; code ~`.
        27 => {
            return csi
                .field(2)
                .map_or(Item::Nothing, |cp| kitty_key(cp, None, mods));
        }
        200 if csi.fields == 1 => return Item::PasteStart,
        _ => return Item::Nothing,
    };
    key(code, mods)
}

/// A key given by code point (kitty `CSI u`, modifyOtherKeys), with the
/// shifted key when the terminal reported it.
///
/// Shift rule (one rule for every encoding): a character key types its
/// character. Without Ctrl or Super, Shift is folded into the character when
/// the shifted character is known — the reported alternate key, or an ASCII
/// letter — so Shift+a is `Char('A')` without `SHIFT`, exactly as legacy
/// bytes and Windows records give it. With Ctrl or Super the key is the
/// base (ASCII-lowercased) character and `SHIFT` stays (`Ctrl+Shift+a` =
/// `Char('a')` + `CTRL|SHIFT`, distinct from `Ctrl+a`). Named keys (Enter,
/// Tab, Backspace, Esc, F-keys, …) always keep `SHIFT`.
pub(crate) fn kitty_key(cp: u32, shifted: Option<u32>, mods: Mods) -> Item {
    let code = match cp {
        13 | 57414 => KeyCode::Enter,
        9 => KeyCode::Tab,
        8 | 127 => KeyCode::Backspace,
        27 => KeyCode::Esc,
        // Kitty functional keys in the private use area.
        57376..=57387 => KeyCode::F((cp - 57376 + 13) as u8),
        57399..=57408 => return char_key((b'0' + (cp - 57399) as u8) as char, None, mods),
        57409..=57413 | 57415 | 57416 => {
            let c = match cp {
                57409 => '.',
                57410 => '/',
                57411 => '*',
                57412 => '-',
                57413 => '+',
                57415 => '=',
                _ => ',',
            };
            return char_key(c, None, mods);
        }
        57417 => KeyCode::Left,
        57418 => KeyCode::Right,
        57419 => KeyCode::Up,
        57420 => KeyCode::Down,
        57421 => KeyCode::PageUp,
        57422 => KeyCode::PageDown,
        57423 => KeyCode::Home,
        57424 => KeyCode::End,
        57425 => KeyCode::Insert,
        57426 => KeyCode::Delete,
        // Other functional keys (media, lone modifiers, …) and the rest of the PUA.
        0xE000..=0xF8FF => return Item::Nothing,
        cp => {
            let Some(c) = char::from_u32(cp).filter(|c| !c.is_control()) else {
                return Item::Nothing;
            };
            let shifted = shifted.and_then(char::from_u32).filter(|c| !c.is_control());
            return char_key(c, shifted, mods);
        }
    };
    key(code, mods)
}

/// See [`kitty_key`] for the Shift rule.
fn char_key(base: char, shifted: Option<char>, mods: Mods) -> Item {
    if mods.contains(Mods::CTRL) || mods.contains(Mods::SUPER) {
        return key(KeyCode::Char(base.to_ascii_lowercase()), mods);
    }
    if mods.contains(Mods::SHIFT) {
        let folded = shifted.or_else(|| {
            base.is_ascii_alphabetic()
                .then(|| base.to_ascii_uppercase())
        });
        if let Some(c) = folded {
            return key(KeyCode::Char(c), mods.without(Mods::SHIFT));
        }
    }
    key(KeyCode::Char(base), mods)
}

/// win32-input-mode `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _` (≥ 1 digit, ≤ 6
/// fields, no sub-parameters). u16 fields that overflow read as 0; the
/// repeat count defaults to 1 and is at least 1.
fn record(csi: &Csi) -> Item {
    if !csi.digit || csi.fields > 6 || csi.colon {
        return Item::Nothing;
    }
    let p = |f: usize| u16::try_from(csi.field(f).unwrap_or(0)).unwrap_or(0);
    Item::Record(KeyRecord {
        key_down: csi.field(3).unwrap_or(0) != 0,
        repeat: if csi.fields == 6 { p(5).max(1) } else { 1 },
        virtual_key: p(0),
        scan_code: p(1),
        unit: p(2),
        control_state: csi.field(4).unwrap_or(0),
    })
}

fn decode_utf8(first: u8, src: &mut impl Source) -> Result<Item, Stalled> {
    let width = match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Ok(Item::Nothing),
    };
    let mut buf = [first, 0, 0, 0];
    for slot in &mut buf[1..width] {
        match src.next(SEQ_TIMEOUT)? {
            Some(b) if b & 0xc0 == 0x80 => *slot = b,
            // Not a continuation (8-bit Meta, a stray byte): the lead drops
            // alone and the byte starts the next item.
            Some(_) => {
                src.unread();
                return Ok(Item::Nothing);
            }
            None => return Ok(Item::Nothing),
        }
    }
    // Overlong forms, surrogates and code points past U+10FFFF are dropped whole.
    let mut cp = u32::from(first) & (0x7f >> width);
    for &b in &buf[1..width] {
        cp = (cp << 6) | u32::from(b & 0x3f);
    }
    let min = [0, 0, 0x80, 0x800, 0x1_0000][width];
    Ok(char::from_u32(cp)
        .filter(|_| cp >= min)
        .map_or(Item::Nothing, |c| plain(KeyCode::Char(c))))
}

/// First index of `needle` in `hay`.
pub(crate) fn find_byte(needle: u8, hay: &[u8]) -> Option<usize> {
    #[cfg(not(kani))]
    {
        memchr::memchr(needle, hay)
    }
    #[cfg(kani)]
    {
        hay.iter().position(|&b| b == needle)
    }
}

/// Where the paste end marker starts in `bytes`, if all of it is there.
pub(crate) fn paste_end(bytes: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = find_byte(0x1b, &bytes[from..]) {
        let at = from + i;
        if bytes[at..].starts_with(PASTE_END) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// Paste text: `\r\n` and lone `\r` → `\n`, then lossy UTF-8.
pub fn normalize_newlines(data: &[u8]) -> String {
    if find_byte(b'\r', data).is_none() {
        return String::from_utf8_lossy(data).into_owned();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some(i) = find_byte(b'\r', rest) {
        out.extend_from_slice(&rest[..i]);
        out.push(b'\n');
        rest = &rest[i + 1..];
        if let [b'\n', tail @ ..] = rest {
            rest = tail;
        }
    }
    out.extend_from_slice(rest);
    match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}
