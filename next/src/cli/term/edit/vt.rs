//! The VT input decoder: terminal bytes in, [`Input`]s out. Pure: no OS, no clock, no runtime.
//!
//! One byte at a time through an explicit state machine ([`State`]), so a sequence split
//! across reads decodes exactly like one that arrives whole: [`Decoder::feed`] with any
//! chunking of the same bytes yields the same inputs. Memory is bounded whatever arrives:
//! the state is a fixed-size value, and only a bracketed paste buffers, up to [`MAX_PASTE`].
//!
//! The decoder owns no timer. A lone `Esc` or an unfinished sequence is resolved by the
//! caller: when [`Decoder::pending`] is true and no byte arrived for 50 ms, it calls
//! [`Decoder::flush`] (the Esc key, or the unfinished sequence dropped).
//!
//! Windows consoles in win32-input-mode send key *records* as `CSI ... _`, and the async probe
//! (SPEC A17) reads replies to its queries: both come out as their own [`Input`] variants so
//! `tty` sees them; everything else is an [`Event`].
//!
//! Only OSC strings are swallowed; DCS / SOS / PM / APC (`ESC P X ^ _`) stay Alt+Shift keys
//! because no terminal sends them unasked: a query that gets one (XTVERSION, XTGETTCAP) must
//! enable swallowing explicitly.

use super::{Event, Key, KeyCode, Mods};

/// Bracketed paste end marker.
const PASTE_END: &[u8] = b"\x1b[201~";
/// Most bytes of one paste kept; the rest, up to its end marker, is dropped as it arrives, so
/// a host that never ends a paste cannot grow the buffer. The same budget as the history's.
const MAX_PASTE: usize = 1 << 20;

/// What the decoder found in the bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Input {
    /// A key, a paste, a focus change or a resize: for the editor.
    Event(Event),
    /// A key record from a console in win32-input-mode: for `tty`, which knows surrogate pairs
    /// and `AltGr`.
    Win32(Win32Key),
    /// A terminal's answer to a query `tty` sent: for the probe.
    Reply(Reply),
}

/// A key record serialized by the console host in win32-input-mode
/// (`CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`): exact virtual key, UTF-16 unit, key-down, control-key
/// state and repeat count (the scan code is dropped).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Win32Key {
    /// Virtual-key code.
    pub(crate) vk: u16,
    /// The UTF-16 code unit, 0 for none.
    pub(crate) unit: u16,
    /// Pressed (`true`) or released.
    pub(crate) down: bool,
    /// `dwControlKeyState` bits.
    pub(crate) state: u32,
    /// Repeat count, at least 1.
    pub(crate) repeat: u16,
}

/// A terminal's answer to a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    /// DECRPM `CSI ? mode ; value $ y`: 1 set, 2 reset, 3 / 4 permanent, 0 unknown.
    Mode {
        /// The queried mode.
        mode: u32,
        /// Its state.
        value: u32,
    },
    /// Primary device attributes `CSI ? ... c`: every terminal answers it, so it marks the end
    /// of the replies to queries sent before it.
    Attributes,
}

/// Up to six `;` fields, the private marker and the intermediate of a CSI sequence.
#[derive(Clone, Copy, Debug, Default)]
struct Params {
    fields: [Option<u32>; 6],
    /// Index of the field being read.
    at: u8,
    /// In a `:` sub-parameter (kitty): digits are skipped, the first one is kept, except
    /// the event type of the modifier field (`mods:event`).
    sub: bool,
    /// Kitty's event type: 1 press, 2 repeat, 3 release.
    event: Option<u32>,
    /// Any parameter byte seen (the marker must come first).
    seen: bool,
    /// `<`, `=`, `>` or `?` leading the parameters, else 0.
    marker: u8,
    /// An intermediate byte (`$`), else 0.
    inter: u8,
    /// Overlong or misplaced: the sequence has no meaning.
    bad: bool,
}

impl Params {
    /// Take a parameter or intermediate byte (`0x20..=0x3f`).
    fn push(&mut self, b: u8) {
        match b {
            b'0'..=b'9' if self.inter != 0 => self.bad = true,
            b'0'..=b'9' => {
                if self.sub && self.at == 1 {
                    let digit = u32::from(b - b'0');
                    let event = self.event.unwrap_or(0);
                    self.event = Some(event.saturating_mul(10).saturating_add(digit));
                } else if !self.sub {
                    let field = &mut self.fields[usize::from(self.at)];
                    let digit = u32::from(b - b'0');
                    *field = Some(field.unwrap_or(0).saturating_mul(10).saturating_add(digit));
                }
            }
            b';' if self.at < 5 && self.inter == 0 => (self.at, self.sub) = (self.at + 1, false),
            b':' if self.inter == 0 => self.sub = true,
            b'<'..=b'?' if !self.seen => self.marker = b,
            0x20..=0x2f if self.inter == 0 => self.inter = b,
            _ => self.bad = true,
        }
        self.seen = true;
    }

    fn get(&self, i: usize) -> Option<u32> {
        self.fields[i]
    }

    /// The xterm modifier field (`1 + bits`), none by default.
    fn mods(&self) -> Mods {
        mods_from_param(self.get(1).unwrap_or(1))
    }
}

/// Where the decoder is in a sequence.
#[derive(Clone, Copy, Debug, Default)]
enum State {
    #[default]
    Ground,
    /// After `ESC`; `alt` after a second one (`ESC ESC ...` is Alt + what follows).
    Esc { alt: Mods },
    /// After `ESC O`; `mods` is the rxvt / old-xterm digit that precedes the final byte.
    Ss3 { alt: Mods, mods: Option<u8> },
    /// After `ESC [`.
    Csi { alt: Mods, params: Params },
    /// After `ESC [ [` (the Linux console's F1 to F5 are `ESC [ [ A` to `E`).
    Linux { alt: Mods },
    /// After `ESC ]`: swallowed up to `BEL` or `ESC \`. `seen`: a body byte arrived;
    /// `esc`: the last byte was `ESC`.
    Osc { seen: bool, esc: bool },
    /// A UTF-8 character of `want` bytes, `len` so far.
    Utf8 {
        alt: Mods,
        bytes: [u8; 4],
        len: u8,
        want: u8,
    },
    /// Inside a bracketed paste; `matched` bytes of [`PASTE_END`] held back.
    Paste { matched: u8 },
}

/// The VT decoder. See the [module docs](self) for the contract.
#[derive(Default)]
pub(crate) struct Decoder {
    state: State,
    /// The body of the paste in progress, at most [`MAX_PASTE`] bytes.
    paste: Vec<u8>,
}

impl std::fmt::Debug for Decoder {
    /// Never prints what was typed or pasted.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("pending", &self.pending())
            .field("paste_len", &self.paste.len())
            .finish_non_exhaustive()
    }
}

impl Decoder {
    /// A decoder at the start of the stream.
    #[must_use]
    pub(crate) fn new() -> Decoder {
        Decoder::default()
    }

    /// Decode `bytes`, lazily: each `next()` consumes only as many bytes as it needs.
    ///
    /// Drain the iterator: bytes it did not reach are lost when it is dropped. (A lazy
    /// iterator over the caller's read buffer allocates nothing, which a collected `Vec`
    /// would.)
    pub(crate) fn feed<'a>(&'a mut self, bytes: &'a [u8]) -> impl Iterator<Item = Input> + 'a {
        bytes.iter().filter_map(|&b| self.step(b))
    }

    /// Whether a lone `Esc` or an unfinished sequence waits for its next byte. When it does and
    /// nothing arrives for 50 ms, call [`flush`](Self::flush). A bracketed paste is not
    /// pending: it waits for its end marker however long that takes.
    #[must_use]
    pub(crate) fn pending(&self) -> bool {
        !matches!(self.state, State::Ground | State::Paste { .. })
    }

    /// Resolve what [`pending`](Self::pending) reported after the silence: a lone `Esc` is the
    /// Esc key, `ESC O` is Alt+Shift+O, `ESC ]` is Alt+`]` (unless an OSC body began), and any
    /// other unfinished sequence is dropped. Nothing when not pending.
    pub(crate) fn flush(&mut self) -> Option<Input> {
        if !self.pending() {
            return None;
        }
        match std::mem::take(&mut self.state) {
            State::Esc { alt } => Some(key(KeyCode::Esc, Mods::NONE, alt)),
            State::Ss3 { mods: None, .. } => Some(key(KeyCode::Char('O'), Mods::NONE, Mods::ALT)),
            State::Osc { seen: false, .. } => Some(key(KeyCode::Char(']'), Mods::NONE, Mods::ALT)),
            _ => None,
        }
    }

    fn step(&mut self, b: u8) -> Option<Input> {
        match self.state {
            State::Ground => self.ground(b, Mods::NONE),
            State::Esc { alt } => {
                self.state = State::Ground;
                match b {
                    b'[' => {
                        self.state = State::Csi {
                            alt,
                            params: Params::default(),
                        }
                    }
                    b'O' => self.state = State::Ss3 { alt, mods: None },
                    b']' => {
                        self.state = State::Osc {
                            seen: false,
                            esc: false,
                        }
                    }
                    0x1b if alt != Mods::NONE => {
                        return Some(key(KeyCode::Esc, Mods::NONE, Mods::ALT));
                    }
                    0x1b => self.state = State::Esc { alt: Mods::ALT },
                    // Terminals with `stty erase ^H` send 0x08 for Backspace.
                    0x7f | 0x08 => return Some(key(KeyCode::Backspace, Mods::NONE, Mods::ALT)),
                    b => return self.ground(b, Mods::ALT),
                }
                None
            }
            State::Ss3 { alt, mods: None } if b.is_ascii_digit() => {
                self.state = State::Ss3 {
                    alt,
                    mods: Some(b - b'0'),
                };
                None
            }
            State::Ss3 { alt, mods } => {
                self.state = State::Ground;
                let mods = mods_from_param(u32::from(mods.unwrap_or(1)));
                ss3_key(b).map(|code| key(code, mods, alt))
            }
            State::Csi { alt, mut params } => match b {
                0x40..=0x7e => {
                    self.state = State::Ground;
                    self.csi(&params, b, alt)
                }
                0x20..=0x3f => {
                    params.push(b);
                    self.state = State::Csi { alt, params };
                    None
                }
                // A new sequence interrupts this one; other controls abort it.
                0x1b => {
                    self.state = State::Esc { alt: Mods::NONE };
                    None
                }
                _ => {
                    self.state = State::Ground;
                    None
                }
            },
            State::Linux { alt } => {
                self.state = State::Ground;
                matches!(b, b'A'..=b'E').then(|| key(KeyCode::F(b - b'A' + 1), Mods::NONE, alt))
            }
            State::Osc { esc: false, .. } => self.osc(b),
            State::Osc { esc: true, .. } => self.osc_esc(b),
            State::Utf8 {
                alt,
                bytes,
                len,
                want,
            } => self.utf8(b, alt, bytes, len, want),
            State::Paste { matched } => self.paste(b, matched),
        }
    }

    /// A byte inside an OSC string.
    fn osc(&mut self, b: u8) -> Option<Input> {
        self.state = match b {
            // BEL, CAN, SUB end it.
            0x07 | 0x18 | 0x1a => State::Ground,
            _ => State::Osc {
                seen: true,
                esc: b == 0x1b,
            },
        };
        None
    }

    /// The byte after an `ESC` inside an OSC string: `\` completes ST, the terminators and
    /// `ESC` act as in [`Decoder::osc`]; any other byte ends the string, and the `ESC`
    /// starts a new sequence with it.
    fn osc_esc(&mut self, b: u8) -> Option<Input> {
        match b {
            b'\\' => {
                self.state = State::Ground;
                None
            }
            0x07 | 0x18 | 0x1a | 0x1b => self.osc(b),
            _ => {
                self.state = State::Esc { alt: Mods::NONE };
                self.step(b)
            }
        }
    }

    /// A byte of a UTF-8 character: `len` of `want` bytes are in `bytes`.
    fn utf8(&mut self, b: u8, alt: Mods, mut bytes: [u8; 4], len: u8, want: u8) -> Option<Input> {
        if b & 0xc0 != 0x80 {
            // Not a continuation (an 8-bit Meta key, a stray byte): the lead is dropped
            // alone and the byte starts the next key.
            self.state = State::Ground;
            return self.step(b);
        }
        bytes[usize::from(len)] = b;
        if len + 1 < want {
            self.state = State::Utf8 {
                alt,
                bytes,
                len: len + 1,
                want,
            };
            return None;
        }
        self.state = State::Ground;
        let text = std::str::from_utf8(&bytes[..usize::from(want)]).ok()?;
        Some(key(KeyCode::Char(text.chars().next()?), Mods::NONE, alt))
    }

    /// A byte from the start of a key; `alt` after an `ESC` prefix.
    fn ground(&mut self, b: u8, alt: Mods) -> Option<Input> {
        let (code, mods) = match b {
            0x1b => {
                self.state = State::Esc { alt: Mods::NONE };
                return None;
            }
            // CR = Enter (ICRNL is off); LF = Ctrl+J.
            b'\r' => (KeyCode::Enter, Mods::NONE),
            b'\n' => (KeyCode::Char('j'), Mods::CTRL),
            b'\t' => (KeyCode::Tab, Mods::NONE),
            0x7f => (KeyCode::Backspace, Mods::NONE),
            // 0x08 is Ctrl+H, not a guess at Ctrl+Backspace.
            0 => (KeyCode::Char(' '), Mods::CTRL),
            0x01..=0x1a => (KeyCode::Char(char::from(b + 0x60)), Mods::CTRL),
            0x1c..=0x1f => (KeyCode::Char(char::from(b | 0x40)), Mods::CTRL),
            0x20..=0x7e => (KeyCode::Char(char::from(b)), Mods::NONE),
            0xc2..=0xf4 => {
                let want = match b {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => return None,
                };
                self.state = State::Utf8 {
                    alt,
                    bytes: [b, 0, 0, 0],
                    len: 1,
                    want,
                };
                return None;
            }
            // A stray continuation or an invalid lead.
            _ => return None,
        };
        Some(key(code, mods, alt))
    }

    /// A finished CSI sequence: `ESC [ params intermediate final`.
    fn csi(&mut self, p: &Params, fin: u8, alt: Mods) -> Option<Input> {
        if p.bad {
            return None;
        }
        match (p.marker, p.inter, fin) {
            (b'?', b'$', b'y') => {
                return Some(Input::Reply(Reply::Mode {
                    mode: p.get(0).unwrap_or(0),
                    value: p.get(1).unwrap_or(0),
                }));
            }
            (b'?', 0, b'c') => return Some(Input::Reply(Reply::Attributes)),
            // Mouse reports, other replies, cursor styles: not ours.
            (0, 0, _) => {}
            _ => return None,
        }
        let mods = p.mods();
        // Kitty key releases are no input; a repeat is a press.
        if p.event == Some(3) {
            return None;
        }
        match fin {
            b'[' if !p.seen => {
                self.state = State::Linux { alt };
                None
            }
            b'A'..=b'D' | b'H' | b'F' => Some(key(cursor_key(fin)?, mods, alt)),
            b'P'..=b'S' if p.get(0).is_none_or(|n| n == 1) => Some(key(ss3_key(fin)?, mods, alt)),
            b'Z' => Some(key(KeyCode::BackTab, mods, alt)),
            b'I' | b'O' if !p.seen => Some(Input::Event(Event::Focus(fin == b'I'))),
            b'u' => codepoint_key(p.get(0)?, mods, alt),
            b'~' => match p.get(0)? {
                1 | 7 => Some(key(KeyCode::Home, mods, alt)),
                3 => Some(key(KeyCode::Delete, mods, alt)),
                4 | 8 => Some(key(KeyCode::End, mods, alt)),
                5 => Some(key(KeyCode::PageUp, mods, alt)),
                6 => Some(key(KeyCode::PageDown, mods, alt)),
                n @ 11..=15 => Some(key(KeyCode::F(n as u8 - 10), mods, alt)),
                n @ 17..=21 => Some(key(KeyCode::F(n as u8 - 11), mods, alt)),
                n @ 23..=24 => Some(key(KeyCode::F(n as u8 - 12), mods, alt)),
                // xterm modifyOtherKeys: `CSI 27 ; mods ; code ~`.
                27 => codepoint_key(p.get(2)?, mods, alt),
                200 => {
                    self.paste.clear();
                    self.state = State::Paste { matched: 0 };
                    None
                }
                _ => None,
            },
            // Window size in cells: a reply to `CSI 18 t`, or in-band resize (`?2048`).
            b't' if matches!(p.get(0), Some(8 | 48)) => Some(Input::Event(Event::Resize {
                rows: u16::try_from(p.get(1)?).ok()?,
                cols: u16::try_from(p.get(2)?).ok()?,
            })),
            b'_' if p.fields.iter().any(Option::is_some) => {
                let field = |i: usize| u16::try_from(p.get(i).unwrap_or(0)).unwrap_or(0);
                Some(Input::Win32(Win32Key {
                    vk: field(0),
                    unit: field(2),
                    down: field(3) != 0,
                    state: p.get(4).unwrap_or(0),
                    repeat: field(5).max(1),
                }))
            }
            _ => None,
        }
    }

    /// A paste body byte; `matched` bytes of the end marker were held back.
    fn paste(&mut self, b: u8, matched: u8) -> Option<Input> {
        let held = usize::from(matched);
        if b == PASTE_END[held] {
            if held + 1 < PASTE_END.len() {
                self.state = State::Paste {
                    matched: matched + 1,
                };
                return None;
            }
            self.state = State::Ground;
            let body = String::from_utf8_lossy(&std::mem::take(&mut self.paste))
                .replace("\r\n", "\n")
                .replace('\r', "\n");
            return Some(Input::Event(Event::Paste(body.into())));
        }
        // The held bytes were body after all; `b` may start the marker again (the marker
        // is a prefix of itself only at its `ESC`).
        self.keep(&PASTE_END[..held]);
        if b == PASTE_END[0] {
            self.state = State::Paste { matched: 1 };
        } else {
            self.keep(&[b]);
            self.state = State::Paste { matched: 0 };
        }
        None
    }

    /// Append to the paste body, within the budget.
    fn keep(&mut self, bytes: &[u8]) {
        let room = MAX_PASTE.saturating_sub(self.paste.len());
        self.paste
            .extend_from_slice(&bytes[..bytes.len().min(room)]);
    }
}

/// A key event; `alt` adds Alt (an `ESC` prefix).
fn key(code: KeyCode, mods: Mods, alt: Mods) -> Input {
    Input::Event(Event::Key(Key::new(code, mods | alt)))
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

/// The final byte of `ESC O <final>`; `CSI 1 ; mods <final>` reuses the function keys.
fn ss3_key(final_byte: u8) -> Option<KeyCode> {
    Some(match final_byte {
        b'P'..=b'S' => KeyCode::F(final_byte - b'P' + 1),
        b'M' => KeyCode::Enter,
        _ => return cursor_key(final_byte),
    })
}

/// fixterms / kitty `CSI code ; mods u` and xterm `CSI 27 ; mods ; code ~`.
fn codepoint_key(cp: u32, mods: Mods, alt: Mods) -> Option<Input> {
    match cp {
        13 | 57414 => Some(key(KeyCode::Enter, mods, alt)),
        9 if mods == Mods::SHIFT => Some(key(KeyCode::BackTab, Mods::NONE, alt)),
        9 => Some(key(KeyCode::Tab, mods, alt)),
        8 | 127 => Some(key(KeyCode::Backspace, mods, alt)),
        27 => Some(key(KeyCode::Esc, mods, alt)),
        // Kitty's functional keys live in the private-use block: F13 to F35 and the keypad
        // map to ours; lock, media and modifier keys have no meaning here.
        57376..=57398 => Some(key(KeyCode::F((cp - 57363) as u8), mods, alt)),
        57399..=57408 => Some(key(
            KeyCode::Char(char::from(b'0' + (cp - 57399) as u8)),
            mods,
            alt,
        )),
        57409..=57413 | 57415 | 57416 => {
            let ch = [b'.', b'/', b'*', b'-', b'+', 0, b'=', b','][(cp - 57409) as usize];
            Some(key(KeyCode::Char(char::from(ch)), mods, alt))
        }
        57417..=57424 | 57426 => {
            let code = match cp {
                57417 => KeyCode::Left,
                57418 => KeyCode::Right,
                57419 => KeyCode::Up,
                57420 => KeyCode::Down,
                57421 => KeyCode::PageUp,
                57422 => KeyCode::PageDown,
                57423 => KeyCode::Home,
                57424 => KeyCode::End,
                _ => KeyCode::Delete,
            };
            Some(key(code, mods, alt))
        }
        0xe000..=0xf8ff => None,
        cp => Some(key(
            KeyCode::Char(char::from_u32(cp).filter(|c| !c.is_control())?),
            mods,
            alt,
        )),
    }
}

/// xterm modifier parameter: `1 + bits` (Shift=1, Alt=2, Ctrl=4, Super=8).
fn mods_from_param(param: u32) -> Mods {
    let bits = param.saturating_sub(1);
    [
        (1, Mods::SHIFT),
        (2, Mods::ALT),
        (4, Mods::CTRL),
        (8, Mods::SUPER),
    ]
    .into_iter()
    .filter(|&(bit, _)| bits & bit != 0)
    .fold(Mods::NONE, |all, (_, m)| all | m)
}

/// Totality checks for the exhaustive tests.
#[cfg(test)]
mod checks {
    use super::Decoder;

    /// Decode all of `bytes` and flush. Never panics; every byte yields at most one input.
    pub(super) fn decode_all(bytes: &[u8]) -> usize {
        let mut d = Decoder::new();
        let inputs = d.feed(bytes).count() + usize::from(d.flush().is_some());
        assert!(
            inputs <= bytes.len() + 1,
            "{inputs} inputs from {} bytes",
            bytes.len()
        );
        inputs
    }
}

#[cfg(test)]
mod tests {
    use super::checks::decode_all;
    use super::*;

    fn k(code: KeyCode, mods: Mods) -> Event {
        Event::Key(Key::new(code, mods))
    }

    fn plain(code: KeyCode) -> Event {
        k(code, Mods::NONE)
    }

    fn ch(c: char) -> Event {
        plain(KeyCode::Char(c))
    }

    /// Feed bursts with a silent gap (the caller's 50 ms, so a flush) after each.
    fn inputs(bursts: &[&[u8]]) -> Vec<Input> {
        let mut d = Decoder::new();
        let mut out = Vec::new();
        for burst in bursts {
            out.extend(d.feed(burst));
            out.extend(d.flush());
        }
        out
    }

    /// The events of `inputs`.
    fn events(bursts: &[&[u8]]) -> Vec<Event> {
        inputs(bursts)
            .into_iter()
            .map(|i| match i {
                Input::Event(e) => e,
                other => panic!("not an event: {other:?}"),
            })
            .collect()
    }

    fn keys(bytes: &[u8]) -> Vec<Event> {
        events(&[bytes])
    }

    /// Decode with no gaps at all, cutting after each of `cuts`.
    fn no_gaps(bytes: &[u8], cuts: &[usize]) -> Vec<Input> {
        let mut d = Decoder::new();
        let mut out = Vec::new();
        let mut at = 0;
        for &c in cuts.iter().chain([&bytes.len()]) {
            out.extend(d.feed(&bytes[at..c]));
            at = c;
        }
        out
    }

    #[test]
    fn records_and_replies() {
        // Shift+Enter as conhost serializes it in win32-input-mode.
        assert_eq!(
            raw(b"\x1b[13;28;13;1;16;1_"),
            [Input::Win32(Win32Key {
                vk: 13,
                unit: 13,
                down: true,
                state: 16,
                repeat: 1
            })]
        );
        // The repeat count defaults to 1.
        assert_eq!(
            raw(b"\x1b[65;30;97;1;0_"),
            [Input::Win32(Win32Key {
                vk: 65,
                unit: 97,
                down: true,
                state: 0,
                repeat: 1
            })]
        );
        // DECRPM and DA1 replies.
        assert_eq!(
            raw(b"\x1b[?9001;1$y\x1b[?61;1;6c"),
            [
                Input::Reply(Reply::Mode {
                    mode: 9001,
                    value: 1
                }),
                Input::Reply(Reply::Attributes)
            ]
        );
        // A record split across reads waits for the rest.
        let mut d = Decoder::new();
        assert_eq!(d.feed(b"\x1b[88;45;1").count(), 0);
        assert!(d.pending());
        assert!(matches!(
            d.feed(b"20;1;2;1_").next(),
            Some(Input::Win32(Win32Key {
                vk: 88,
                state: 2,
                ..
            }))
        ));
        assert!(!d.pending());
        // Other CSI keys are events.
        assert_eq!(keys(b"\x1b[13;2u"), [k(KeyCode::Enter, Mods::SHIFT)]);
    }

    fn raw(bytes: &[u8]) -> Vec<Input> {
        inputs(&[bytes])
    }

    #[test]
    fn pending_and_flush() {
        let mut d = Decoder::new();
        assert!(!d.pending() && d.flush().is_none());
        // A lone Esc waits, then is the Esc key.
        assert_eq!(d.feed(b"\x1b").count(), 0);
        assert!(d.pending());
        assert_eq!(d.flush(), Some(Input::Event(plain(KeyCode::Esc))));
        assert!(!d.pending() && d.flush().is_none());
        // Esc then the rest of a sequence before the gap: one key.
        assert_eq!(d.feed(b"\x1b").count(), 0);
        assert_eq!(
            d.feed(b"[A").collect::<Vec<_>>(),
            [Input::Event(plain(KeyCode::Up))]
        );
        // A UTF-8 character split across reads; a gap mid-character drops it.
        assert_eq!(d.feed(&[0xc3]).count(), 0);
        assert!(d.pending());
        assert_eq!(d.feed(&[0xa9]).collect::<Vec<_>>(), [Input::Event(ch('é'))]);
        assert_eq!(d.feed(&[0xc3]).count(), 0);
        assert_eq!(d.flush(), None);
        assert!(!d.pending());
        // An OSC (a reply we do not use) is swallowed whole.
        assert_eq!(
            d.feed(b"\x1b]11;rgb:0/0/0\x07a").collect::<Vec<_>>(),
            [Input::Event(ch('a'))]
        );
        assert_eq!(
            d.feed(b"\x1b]0;t\x1b\\b").collect::<Vec<_>>(),
            [Input::Event(ch('b'))]
        );
        assert_eq!(
            d.feed(b"\x1b]0;t\x1bc").collect::<Vec<_>>(),
            [Input::Event(k(KeyCode::Char('c'), Mods::ALT))]
        );
    }

    #[test]
    fn osc_gap_is_alt_bracket() {
        // Alt+] is `ESC ]`: with silence after, it is the key, not an OSC.
        assert_eq!(keys(b"\x1b]"), [k(KeyCode::Char(']'), Mods::ALT)]);
        // An OSC whose terminator never comes is dropped, and decoding goes on.
        assert_eq!(events(&[b"\x1b]0;ti", b"x"]), [ch('x')]);
    }

    #[test]
    fn kitty_releases_are_dropped_and_repeats_are_presses() {
        assert_eq!(
            keys(b"\x1b[13;1:3u\x1b[13;1:1u\x1b[13;1:2u\x1b[97;5:3u\x1b[1;5:3A\x1b[1;5:2A\x1b[3;1:3~"),
            [
                plain(KeyCode::Enter),
                plain(KeyCode::Enter),
                k(KeyCode::Up, Mods::CTRL),
            ]
        );
    }

    #[test]
    fn kitty_functional_codes_map_or_drop() {
        assert_eq!(
            keys(b"\x1b[57376u\x1b[57398;2u\x1b[57399u\x1b[57408u\x1b[57409u\x1b[57414u\x1b[57417u\x1b[57423;5u\x1b[57426u\x1b[57421u"),
            [
                plain(KeyCode::F(13)),
                k(KeyCode::F(35), Mods::SHIFT),
                ch('0'),
                ch('9'),
                ch('.'),
                plain(KeyCode::Enter),
                plain(KeyCode::Left),
                k(KeyCode::Home, Mods::CTRL),
                plain(KeyCode::Delete),
                plain(KeyCode::PageUp),
            ]
        );
        // Lock, insert, begin, media and modifier keys: nothing is inserted.
        assert_eq!(
            keys(b"\x1b[57358u\x1b[57425u\x1b[57427u\x1b[57428u\x1b[57441u\x1b[63743uq"),
            [ch('q')]
        );
    }

    #[test]
    fn linux_console_function_keys() {
        assert_eq!(
            keys(b"\x1b[[A\x1b[[E\x1b\x1b[[B"),
            [
                plain(KeyCode::F(1)),
                plain(KeyCode::F(5)),
                k(KeyCode::F(2), Mods::ALT)
            ]
        );
        // Not F keys: dropped whole, the next bytes are their own keys.
        assert_eq!(keys(b"\x1b[[Zq"), [ch('q')]);
        assert_eq!(events(&[b"\x1b[[", b"q"]), [ch('q')]);
    }

    #[test]
    fn dcs_apc_pm_sos_are_not_strings() {
        // No terminal sends them unasked, and `ESC P` and friends are Alt+Shift+letter:
        // swallowing would lose the keys typed after them.
        assert_eq!(keys(b"\x1bPa"), [k(KeyCode::Char('P'), Mods::ALT), ch('a')]);
        for lead in *b"PX^_" {
            assert_eq!(
                keys(&[0x1b, lead]),
                [k(KeyCode::Char(char::from(lead)), Mods::ALT)]
            );
        }
    }

    #[test]
    fn paste_spans_reads_and_is_never_pending() {
        let mut d = Decoder::new();
        assert_eq!(d.feed(b"\x1b[200~hel").count(), 0);
        assert!(!d.pending(), "a paste waits for its end only");
        assert_eq!(d.flush(), None);
        assert_eq!(d.feed(b"lo\x1b[20").count(), 0);
        let rest: Vec<_> = d.feed(b"1~x").collect();
        assert_eq!(
            rest,
            [
                Input::Event(Event::Paste("hello".into())),
                Input::Event(ch('x'))
            ]
        );
        assert!(!d.pending());
    }

    /// A colored paste (ESC in every read) is fine: no re-scan, the escapes are body.
    #[test]
    fn colored_paste() {
        let body = "\x1b[31merror\x1b[0m: x\r\n".repeat(1 << 12);
        let mut d = Decoder::new();
        assert_eq!(d.feed(b"\x1b[200~").count(), 0);
        for chunk in body.as_bytes().chunks(4096) {
            assert_eq!(d.feed(chunk).count(), 0);
        }
        assert_eq!(
            d.feed(PASTE_END).collect::<Vec<_>>(),
            [Input::Event(Event::Paste(
                body.replace("\r\n", "\n").into()
            ))]
        );
    }

    /// A paste over the budget keeps its first `MAX_PASTE` bytes, drops the rest as it
    /// arrives (the buffer stays bounded) and still ends at its marker, keys after it intact.
    #[test]
    #[cfg_attr(miri, ignore = "2 MiB of byte steps")]
    fn paste_over_the_budget_is_cut() {
        let mut d = Decoder::new();
        assert_eq!(d.feed(b"\x1b[200~").count(), 0);
        let chunk = [b'x'; 4096];
        for _ in 0..(MAX_PASTE / chunk.len()) * 2 {
            assert_eq!(d.feed(&chunk).count(), 0);
            assert!(d.paste.len() <= MAX_PASTE, "bounded: {}", d.paste.len());
        }
        assert_eq!(d.feed(b"yy\x1b[20").count(), 0);
        let got: Vec<_> = d.feed(b"1~z").collect();
        let [Input::Event(Event::Paste(text)), Input::Event(last)] = &got[..] else {
            panic!("a paste then a key: {got:?}");
        };
        assert_eq!(text.len(), MAX_PASTE, "the first MAX_PASTE bytes");
        assert!(
            text.bytes().all(|b| b == b'x'),
            "nothing from the dropped part"
        );
        assert_eq!(*last, ch('z'));
    }

    #[test]
    fn arrows_and_modified_csi() {
        assert_eq!(
            keys(b"\x1b[A\x1b[1;5C\x1b[1;3D\x1bOB\x1b[1;9D\x1b[1;9C\x1bO5A\x1bOM"),
            [
                plain(KeyCode::Up),
                k(KeyCode::Right, Mods::CTRL),
                k(KeyCode::Left, Mods::ALT),
                plain(KeyCode::Down),
                k(KeyCode::Left, Mods::SUPER),
                k(KeyCode::Right, Mods::SUPER),
                k(KeyCode::Up, Mods::CTRL),
                plain(KeyCode::Enter),
            ]
        );
    }

    #[test]
    fn function_keys() {
        assert_eq!(
            keys(b"\x1bOP\x1bOS\x1b[1;2Q\x1b[11~\x1b[15~\x1b[17~\x1b[21;5~\x1b[24~"),
            [
                plain(KeyCode::F(1)),
                plain(KeyCode::F(4)),
                k(KeyCode::F(2), Mods::SHIFT),
                plain(KeyCode::F(1)),
                plain(KeyCode::F(5)),
                plain(KeyCode::F(6)),
                k(KeyCode::F(10), Mods::CTRL),
                plain(KeyCode::F(12)),
            ]
        );
    }

    #[test]
    fn lone_esc_is_disambiguated_by_gap() {
        // ESC, pause, 'a' is Esc then plain 'a' (not Alt+a).
        assert_eq!(events(&[b"\x1b", b"a"]), [plain(KeyCode::Esc), ch('a')]);
        // ESC a in one burst is Alt+a.
        assert_eq!(keys(b"\x1ba"), [k(KeyCode::Char('a'), Mods::ALT)]);
        // ESC at the end of the input does not vanish.
        assert_eq!(keys(b"\x1b"), [plain(KeyCode::Esc)]);
        // ESC ESC is Alt+Esc; ESC ESC [ A is Alt+Up; ESC ESC a is Alt+a.
        assert_eq!(keys(b"\x1b\x1b"), [k(KeyCode::Esc, Mods::ALT)]);
        assert_eq!(keys(b"\x1b\x1b\x1b"), [k(KeyCode::Esc, Mods::ALT)]);
        assert_eq!(keys(b"\x1b\x1b[A"), [k(KeyCode::Up, Mods::ALT)]);
        assert_eq!(keys(b"\x1b\x1ba"), [k(KeyCode::Char('a'), Mods::ALT)]);
        // `ESC O`, then a gap, is Alt+Shift+O; the next burst decodes normally.
        assert_eq!(
            events(&[b"\x1bO", b"x"]),
            [k(KeyCode::Char('O'), Mods::ALT), ch('x')]
        );
    }

    #[test]
    fn truncated_csi_is_dropped_not_misread() {
        assert_eq!(events(&[b"\x1b[1;", b"q"]), [ch('q')]);
        // A new ESC interrupts a sequence; a control aborts it.
        assert_eq!(keys(b"\x1b[1;\x1b[A"), [plain(KeyCode::Up)]);
        assert_eq!(keys(b"\x1b[1;\x03a"), [ch('a')]);
    }

    #[test]
    fn ctrl_bytes() {
        assert_eq!(
            keys(b"\x01\x17\x00\x1c\x08\n\x7f"),
            [
                k(KeyCode::Char('a'), Mods::CTRL),
                k(KeyCode::Char('w'), Mods::CTRL),
                k(KeyCode::Char(' '), Mods::CTRL),
                k(KeyCode::Char('\\'), Mods::CTRL),
                k(KeyCode::Char('h'), Mods::CTRL),
                k(KeyCode::Char('j'), Mods::CTRL),
                plain(KeyCode::Backspace),
            ]
        );
        assert_eq!(keys(b"\x1b\x7f"), [k(KeyCode::Backspace, Mods::ALT)]);
        assert_eq!(keys(b"\x1b\r"), [k(KeyCode::Enter, Mods::ALT)]);
        assert_eq!(keys(b"\r\t"), [plain(KeyCode::Enter), plain(KeyCode::Tab)]);
    }

    #[test]
    fn tilde_keys() {
        assert_eq!(
            keys(b"\x1b[3~\x1b[1~\x1b[4~\x1b[5~\x1b[6;5~\x1b[3;3~\x1b[Z\x1b[1;5Z"),
            [
                plain(KeyCode::Delete),
                plain(KeyCode::Home),
                plain(KeyCode::End),
                plain(KeyCode::PageUp),
                k(KeyCode::PageDown, Mods::CTRL),
                k(KeyCode::Delete, Mods::ALT),
                plain(KeyCode::BackTab),
                k(KeyCode::BackTab, Mods::CTRL),
            ]
        );
    }

    #[test]
    fn modified_enter_and_csi_u() {
        assert_eq!(
            keys(
                b"\x1b[27;2;13~\x1b[27;5;13~\x1b[13;3u\x1b[97;5u\x1b[127:127;1u\x1b[9;2u\x1b[9;5u"
            ),
            [
                k(KeyCode::Enter, Mods::SHIFT),
                k(KeyCode::Enter, Mods::CTRL),
                k(KeyCode::Enter, Mods::ALT),
                k(KeyCode::Char('a'), Mods::CTRL),
                plain(KeyCode::Backspace),
                plain(KeyCode::BackTab),
                k(KeyCode::Tab, Mods::CTRL),
            ]
        );
        // Control characters and invalid code points are not keys.
        assert_eq!(keys(b"\x1b[1u\x1b[1114112u\x1b[uq"), [ch('q')]);
    }

    #[test]
    fn focus_resize_and_ignored_reports() {
        assert_eq!(
            keys(b"\x1b[I\x1b[O\x1b[8;24;80t\x1b[48;30;100;0;0t"),
            [
                Event::Focus(true),
                Event::Focus(false),
                Event::Resize { cols: 80, rows: 24 },
                Event::Resize {
                    cols: 100,
                    rows: 30
                },
            ]
        );
        // SGR mouse, a CSI with a marker, an unknown final, Insert, too many fields, a cursor
        // style (intermediate), then a key.
        assert_eq!(
            keys(b"\x1b[<0;10;5M\x1b[>1;2c\x1b[2~\x1b[1;2;3;4;5;6;7;8A\x1b[1 qx"),
            [ch('x')]
        );
    }

    #[test]
    fn bracketed_paste() {
        assert_eq!(
            keys(b"\x1b[200~hello\r\nworld\x1b[201~!"),
            [Event::Paste("hello\nworld".into()), ch('!')]
        );
        // Split across reads, with an ESC inside the body that is not the end marker.
        assert_eq!(
            events(&[b"\x1b[200~a\x1b[2", b"01x\x1b[20", b"1~"]),
            [Event::Paste("a\x1b[201x".into())]
        );
        // Newlines normalize; invalid UTF-8 is replaced; a stray end marker is no key.
        assert_eq!(
            keys(b"\x1b[200~a\rb\r\n\xffc\x1b[201~\x1b[201~"),
            [Event::Paste("a\nb\n\u{fffd}c".into())]
        );
        assert_eq!(keys(b"\x1b[200~\x1b[201~"), [Event::Paste("".into())]);
    }

    #[test]
    fn utf8() {
        assert_eq!(keys("é👍".as_bytes()), [ch('é'), ch('👍')]);
        assert_eq!(keys("\x1bé".as_bytes()), [k(KeyCode::Char('é'), Mods::ALT)]);
        // An invalid lead byte, a stray continuation, an overlong lead: dropped.
        assert_eq!(keys(b"\xffa\x80b\xc0c"), [ch('a'), ch('b'), ch('c')]);
        // A lead byte without its continuation (8-bit Meta: Alt+a is `0xE1`) drops alone;
        // the next keys survive, whatever the chunking.
        assert_eq!(keys(b"\xe1ab"), [ch('a'), ch('b')]);
        assert_eq!(
            keys(b"\xe1\x81ab"),
            [ch('a'), ch('b')],
            "two of three bytes"
        );
        assert_eq!(keys(b"\xe1\x1b[A"), [plain(KeyCode::Up)]);
        // Encoded surrogates and overlong forms are rejected.
        assert_eq!(keys(b"\xed\xa0\x80z"), [ch('z')]);
        assert_eq!(keys(b"\xe0\x80\x80z"), [ch('z')]);
    }

    #[test]
    fn mod_bits() {
        assert_eq!(mods_from_param(1), Mods::NONE);
        assert_eq!(mods_from_param(0), Mods::NONE);
        assert_eq!(mods_from_param(6), Mods::SHIFT | Mods::CTRL);
        assert!(mods_from_param(9).contains(Mods::SUPER));
    }

    const FIXTURES: &[&[u8]] = &[
        b"a\r\n\t\x7f\x01",
        b"\x1b[A\x1b[1;5C\x1b[1;3D\x1bOB",
        b"\x1b[3~\x1b[6;5~\x1b[Z",
        b"\x1b[13;2u\x1b[97;5u\x1b[127:127;1u\x1b[27;5;13~",
        b"\x1bOP\x1b[15~\x1b[1;2Q",
        b"\x1b[200~hello\r\nworld\x1b[201~!",
        b"\x1b[200~a\x1b[201x\x1b[20\x1b[201~",
        b"\x1b[13;28;13;1;16;1_\x1b[65;30;97;1;0_",
        b"\x1b[?9001;1$y\x1b[?61;1;6c",
        b"\x1b[I\x1b[O\x1b[8;24;80t",
        b"\x1b[<0;10;5M\x1b]0;title\x07x\x1b]11;rgb:0/0/0\x1b\\y",
        b"\x1b[13;1:3u\x1b[[A\x1bP1$r\x1b\\z\x1b[57399u",
        "\x1b\u{e9}\u{e9}\u{1f44d}\u{20ac}".as_bytes(),
        b"\xe1ab\xff\x80\x1b\x1b[A\x1b\x1ba",
    ];

    /// Every fixture split at every byte (and into single bytes) decodes like the whole.
    #[test]
    fn every_split_decodes_alike() {
        for &f in FIXTURES {
            let whole = no_gaps(f, &[]);
            assert!(!whole.is_empty(), "{f:?}");
            for at in 0..=f.len() {
                assert_eq!(no_gaps(f, &[at]), whole, "{f:?} split at {at}");
            }
            let each: Vec<usize> = (1..f.len()).collect();
            assert_eq!(no_gaps(f, &each), whole, "{f:?} byte by byte");
        }
    }

    /// Random pieces cut at random places decode like the whole (no clock, so no gap
    /// changes a thing); flushes at the cuts never panic; the paste stays bounded.
    #[test]
    fn random_streams_are_chunking_invariant_and_bounded() {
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
            b"\x1b]",
            b"\x07",
            b"\x1b\\",
            b"\xc3",
            b"\xa9",
            "é".as_bytes(),
            "👍".as_bytes(),
            b"\xe1",
            b"\x1b\x1b[B",
            b";",
            b"2",
            b"$y",
            b"?",
            b"\x1b[?9001;1$y",
            b"\x1b[1;2;3;4;5;6_",
            b"_",
            b":",
        ];
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let rounds = if cfg!(miri) { 30 } else { 5_000 };
        for round in 0..rounds {
            let bytes: Vec<u8> = (0..next() % 16)
                .flat_map(|_| {
                    PIECES[(next() % PIECES.len() as u64) as usize]
                        .iter()
                        .copied()
                })
                .collect();
            let mut cuts: Vec<usize> = (0..next() % 5)
                .map(|_| (next() as usize) % (bytes.len() + 1))
                .collect();
            cuts.sort_unstable();
            let whole = no_gaps(&bytes, &[]);
            assert_eq!(
                no_gaps(&bytes, &cuts),
                whole,
                "round {round}: {bytes:?} at {cuts:?}"
            );
            let mut d = Decoder::new();
            let mut at = 0;
            for &c in cuts.iter().chain([&bytes.len()]) {
                d.feed(&bytes[at..c]).for_each(drop);
                d.flush();
                assert!(d.paste.len() <= MAX_PASTE, "paste bounded");
                at = c;
            }
        }
    }

    /// Arbitrary bytes, in any quantity, never panic.
    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let n = if cfg!(miri) { 2_000 } else { 400_000 };
        let bytes: Vec<u8> = (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 24) as u8
            })
            .collect();
        let mut d = Decoder::new();
        for chunk in bytes.chunks(97) {
            d.feed(chunk).for_each(drop);
            d.flush();
        }
    }

    #[test]
    fn every_short_sequence_decodes() {
        // Escape-sequence structure bytes, every 4-byte arrangement.
        const SEQ: [u8; 16] = [
            0x1b, b'[', b'O', b']', b'1', b';', b'~', b'A', b'2', b'0', 0x7f, b'u', b'<', 0xc3,
            0xa9, b'$',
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
    use super::*;

    fn any_mods() -> Mods {
        Mods(kani::any::<u8>() & 0xf)
    }

    fn any_params() -> Params {
        Params {
            fields: kani::any(),
            at: kani::any(),
            sub: kani::any(),
            event: kani::any(),
            seen: kani::any(),
            marker: kani::any(),
            inter: kani::any(),
            bad: kani::any(),
        }
    }

    /// What every reachable state keeps true: at most six fields, a UTF-8 character
    /// partly read of two to four bytes, and a partial end marker shorter than the marker.
    fn well_formed(state: &State) -> bool {
        match *state {
            State::Csi { params, .. } => params.at <= 5,
            State::Utf8 { len, want, .. } => (2..=4).contains(&want) && (1..want).contains(&len),
            State::Paste { matched } => usize::from(matched) < PASTE_END.len(),
            _ => true,
        }
    }

    /// From `state`, any byte (or the flush after silence) runs without panicking or
    /// overflowing and leaves a well-formed state. From every well-formed state, that is
    /// the decoder total on any input, by induction on its length.
    fn steps_from(state: State) {
        kani::assume(well_formed(&state));
        let mut decoder = Decoder {
            state,
            paste: Vec::new(),
        };
        if kani::any() {
            let _ = decoder.flush();
        } else {
            let _ = decoder.step(kani::any());
        }
        assert!(well_formed(&decoder.state));
    }

    /// The states without a parameter list, a character or a paste.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::solver(cadical)]
    fn decoder_is_total() {
        let alt = any_mods();
        steps_from(match kani::any::<u8>() % 5 {
            0 => State::Ground,
            1 => State::Esc { alt },
            2 => State::Ss3 {
                alt,
                mods: kani::any(),
            },
            3 => State::Linux { alt },
            _ => State::Osc {
                seen: kani::any(),
                esc: kani::any(),
            },
        });
    }

    /// A sequence in its parameters, whatever they hold.
    #[kani::proof]
    #[kani::unwind(8)]
    #[kani::solver(cadical)]
    fn csi_is_total() {
        steps_from(State::Csi {
            alt: any_mods(),
            params: any_params(),
        });
    }

    /// A UTF-8 character part read, whatever its bytes.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::solver(cadical)]
    fn utf8_is_total() {
        steps_from(State::Utf8 {
            alt: any_mods(),
            bytes: kani::any(),
            len: kani::any(),
            want: kani::any(),
        });
    }

    /// A paste part matched against its end marker.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::solver(cadical)]
    fn paste_is_total() {
        steps_from(State::Paste {
            matched: kani::any(),
        });
    }
}
