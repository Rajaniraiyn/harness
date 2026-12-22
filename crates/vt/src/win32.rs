//! Windows console key records → [`Input`]s (pure: no `windows-sys`).
//!
//! The OS layer copies each `KEY_EVENT_RECORD` into a [`KeyRecord`] and
//! feeds it to [`Records`], which joins UTF-16 surrogate halves across
//! records and applies the console's modifier rules (`AltGr`, Ctrl+letter,
//! dead keys). [`coalesce_paste`] then turns a burst of plain text keys read
//! in one go into a single [`Input::Paste`]. The byte [`Decoder`](crate::Decoder)
//! uses the same translation for records serialized in win32-input-mode
//! (`CSI Vk;Sc;Uc;Kd;Cs;Rc _`).

use crate::keys::{Input, KeyCode, KeyEvent, Mods};

/// `dwControlKeyState` bits (WinCon.h).
pub mod state {
    /// Right Alt (`AltGr` is reported as Right Alt + Left Ctrl).
    pub const RIGHT_ALT_PRESSED: u32 = 0x0001;
    /// Left Alt.
    pub const LEFT_ALT_PRESSED: u32 = 0x0002;
    /// Right Ctrl.
    pub const RIGHT_CTRL_PRESSED: u32 = 0x0004;
    /// Left Ctrl.
    pub const LEFT_CTRL_PRESSED: u32 = 0x0008;
    /// Shift.
    pub const SHIFT_PRESSED: u32 = 0x0010;
    /// Num Lock is on.
    pub const NUMLOCK_ON: u32 = 0x0020;
    /// Scroll Lock is on.
    pub const SCROLLLOCK_ON: u32 = 0x0040;
    /// Caps Lock is on.
    pub const CAPSLOCK_ON: u32 = 0x0080;
    /// An extended (enhanced) key.
    pub const ENHANCED_KEY: u32 = 0x0100;
}

/// Virtual-key codes used here (WinUser.h).
pub mod vk {
    /// Backspace.
    pub const BACK: u16 = 0x08;
    /// Tab.
    pub const TAB: u16 = 0x09;
    /// Enter.
    pub const RETURN: u16 = 0x0D;
    /// Shift.
    pub const SHIFT: u16 = 0x10;
    /// Ctrl.
    pub const CONTROL: u16 = 0x11;
    /// Alt.
    pub const MENU: u16 = 0x12;
    /// Pause.
    pub const PAUSE: u16 = 0x13;
    /// Caps Lock.
    pub const CAPITAL: u16 = 0x14;
    /// Esc.
    pub const ESCAPE: u16 = 0x1B;
    /// Page Up.
    pub const PRIOR: u16 = 0x21;
    /// Page Down.
    pub const NEXT: u16 = 0x22;
    /// End.
    pub const END: u16 = 0x23;
    /// Home.
    pub const HOME: u16 = 0x24;
    /// Left arrow.
    pub const LEFT: u16 = 0x25;
    /// Up arrow.
    pub const UP: u16 = 0x26;
    /// Right arrow.
    pub const RIGHT: u16 = 0x27;
    /// Down arrow.
    pub const DOWN: u16 = 0x28;
    /// Insert.
    pub const INSERT: u16 = 0x2D;
    /// Delete.
    pub const DELETE: u16 = 0x2E;
    /// Left Windows key.
    pub const LWIN: u16 = 0x5B;
    /// Right Windows key.
    pub const RWIN: u16 = 0x5C;
    /// Menu (application) key.
    pub const APPS: u16 = 0x5D;
    /// F1 (F2–F24 follow).
    pub const F1: u16 = 0x70;
    /// F24.
    pub const F24: u16 = 0x87;
    /// Num Lock.
    pub const NUMLOCK: u16 = 0x90;
    /// Scroll Lock.
    pub const SCROLL: u16 = 0x91;
}

/// A plain copy of the fields of a Win32 `KEY_EVENT_RECORD`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct KeyRecord {
    /// `bKeyDown != 0`.
    pub key_down: bool,
    /// `wRepeatCount`.
    pub repeat: u16,
    /// `wVirtualKeyCode` (0 for host-synthesized text).
    pub virtual_key: u16,
    /// `wVirtualScanCode`.
    pub scan_code: u16,
    /// `uChar.UnicodeChar`: one UTF-16 unit (0 for none).
    pub unit: u16,
    /// `dwControlKeyState` (see [`state`]).
    pub control_state: u32,
}

/// Most times one record's key is repeated.
pub const MAX_REPEAT: u16 = 64;

/// Record → key translation state: a pending UTF-16 high surrogate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Records {
    high: Option<u16>,
}

/// Result of feeding one UTF-16 unit to [`Records`].
#[derive(Debug, PartialEq, Eq)]
enum Joined {
    /// Skip this record: waiting for the low half, or an unpaired low half.
    Wait,
    /// The record's character, if it has one.
    Unit(Option<char>),
}

impl Records {
    /// No pending surrogate.
    pub const fn new() -> Self {
        Records { high: None }
    }

    /// Pair UTF-16 surrogates across records: a high half waits, an unpaired
    /// low half is skipped, 0 is no character, a high half not followed by
    /// a low one is dropped.
    fn join(&mut self, unit: u16) -> Joined {
        match unit {
            0 => Joined::Unit(None),
            0xD800..=0xDBFF => {
                self.high = Some(unit);
                Joined::Wait
            }
            0xDC00..=0xDFFF => match self.high.take() {
                Some(h) => Joined::Unit(char::decode_utf16([h, unit]).next().and_then(Result::ok)),
                None => Joined::Wait,
            },
            u => {
                self.high = None;
                Joined::Unit(char::from_u32(u.into()))
            }
        }
    }

    /// The character a record types (joined across surrogate halves) and how
    /// many times; `None` for records that type nothing: key-ups, except the
    /// Alt key-up that delivers an Alt+Numpad composition.
    fn typed(&mut self, rec: &KeyRecord) -> Option<(Option<char>, u16)> {
        if !(rec.key_down || rec.virtual_key == vk::MENU && rec.unit != 0) {
            return None;
        }
        let Joined::Unit(ch) = self.join(rec.unit) else {
            return None;
        };
        Some((ch, rec.repeat.clamp(1, MAX_REPEAT)))
    }

    /// The key a record stands for and its repeat count (1..=64), as read
    /// with `ReadConsoleInputW` in record mode.
    pub fn key(&mut self, rec: &KeyRecord) -> Option<(KeyEvent, u16)> {
        let (ch, repeat) = self.typed(rec)?;
        let key = if rec.key_down {
            key_from_record(rec.virtual_key, ch, rec.control_state)
        } else {
            // Alt+Numpad: the composed character alone.
            ch.map(|c| KeyEvent::plain(KeyCode::Char(c)))
        }?;
        Some((key, repeat))
    }

    /// The text a record carries and its repeat count: with VT input on,
    /// record characters are terminal bytes (decode them with a
    /// [`Decoder`](crate::Decoder)).
    pub fn text(&mut self, rec: &KeyRecord) -> Option<(char, u16)> {
        match self.typed(rec)? {
            (Some(c), n) => Some((c, n)),
            (None, _) => None,
        }
    }

    /// Append the keys `rec` stands for (repeated) to `out`.
    pub fn push(&mut self, rec: &KeyRecord, out: &mut Vec<Input>) {
        if let Some((key, n)) = self.key(rec) {
            out.extend(core::iter::repeat_n(Input::Key(key), usize::from(n)));
        }
    }

    /// Structural invariant: a pending unit is a high surrogate.
    ///
    /// # Panics
    /// If it is not.
    pub fn check(&self) {
        if let Some(h) = self.high {
            assert!(
                (0xD800..=0xDBFF).contains(&h),
                "pending unit {h:#x} is not a high surrogate"
            );
        }
    }
}

/// One key-down record → key. `vk` virtual key, `ch` its (joined)
/// character, `state` the `dwControlKeyState` bits.
///
/// Named keys keep every modifier; bare modifiers, locks and dead keys (no
/// character yet) are `None`; `AltGr` / Ctrl+Alt producing a character is that
/// character; Ctrl+`A`..`Z` is the lowercase letter with the modifiers; any
/// other printable character carries the modifiers minus Shift (Shift is
/// already in the character); a C0 character with Ctrl is `(c | 0x40)`
/// lowercased (`'\0'` → `' '`).
pub fn key_from_record(vk: u16, ch: Option<char>, state: u32) -> Option<KeyEvent> {
    use state::{
        LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED, RIGHT_ALT_PRESSED, RIGHT_CTRL_PRESSED, SHIFT_PRESSED,
    };
    let mut mods = Mods::NONE;
    if state & SHIFT_PRESSED != 0 {
        mods |= Mods::SHIFT;
    }
    if state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0 {
        mods |= Mods::ALT;
    }
    if state & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0 {
        mods |= Mods::CTRL;
    }
    let char_mods = mods.without(Mods::SHIFT);
    let (alt, ctrl) = (mods.contains(Mods::ALT), mods.contains(Mods::CTRL));
    let named = match vk {
        vk::RETURN => KeyCode::Enter,
        vk::TAB => KeyCode::Tab,
        vk::BACK => KeyCode::Backspace,
        vk::ESCAPE => KeyCode::Esc,
        vk::INSERT => KeyCode::Insert,
        vk::DELETE => KeyCode::Delete,
        vk::LEFT => KeyCode::Left,
        vk::RIGHT => KeyCode::Right,
        vk::UP => KeyCode::Up,
        vk::DOWN => KeyCode::Down,
        vk::PRIOR => KeyCode::PageUp,
        vk::NEXT => KeyCode::PageDown,
        vk::HOME => KeyCode::Home,
        vk::END => KeyCode::End,
        vk::F1..=vk::F24 => KeyCode::F((vk - vk::F1 + 1) as u8),
        vk::SHIFT
        | vk::CONTROL
        | vk::MENU
        | vk::PAUSE
        | vk::CAPITAL
        | vk::LWIN
        | vk::RWIN
        | vk::APPS
        | vk::NUMLOCK
        | vk::SCROLL => return None,
        _ => return char_from_record(vk, ch, mods, char_mods, alt, ctrl),
    };
    Some(KeyEvent::new(named, mods))
}

fn char_from_record(
    vk: u16,
    ch: Option<char>,
    mods: Mods,
    char_mods: Mods,
    alt: bool,
    ctrl: bool,
) -> Option<KeyEvent> {
    let printable = ch.filter(|c| !c.is_control());
    // AltGr (Right Alt + Left Ctrl) or Ctrl+Alt producing a character: the
    // character is the key.
    if let (Some(c), true) = (printable, ctrl && alt) {
        return Some(KeyEvent::plain(KeyCode::Char(c)));
    }
    if ctrl && (u16::from(b'A')..=u16::from(b'Z')).contains(&vk) {
        let letter = char::from(vk as u8).to_ascii_lowercase();
        return Some(KeyEvent::new(KeyCode::Char(letter), mods));
    }
    if let Some(c) = printable {
        return Some(KeyEvent::new(KeyCode::Char(c), char_mods));
    }
    // Ctrl+[ \ ] ^ _ and Ctrl+Space arrive as C0 controls with no letter VK.
    match ch {
        Some(c @ '\0'..='\x1f') if ctrl => {
            let c = if c == '\0' {
                ' '
            } else {
                char::from(c as u8 | 0x40)
            };
            Some(KeyEvent::new(
                KeyCode::Char(c.to_ascii_lowercase()),
                char_mods,
            ))
        }
        _ => None,
    }
}

/// An unmodified Enter.
pub fn is_plain_enter(input: &Input) -> bool {
    matches!(input, Input::Key(KeyEvent { code: KeyCode::Enter, mods }) if mods.is_empty())
}

/// The text a plain text key (unmodified char, Enter, Tab) adds to a paste.
pub fn paste_char(input: &Input) -> Option<char> {
    let Input::Key(KeyEvent { code, mods }) = input else {
        return None;
    };
    if !mods.is_empty() {
        return None;
    }
    match code {
        KeyCode::Char(c) => Some(*c),
        KeyCode::Enter => Some('\n'),
        KeyCode::Tab => Some('\t'),
        _ => None,
    }
}

/// Keep reading before judging a batch: its last input is a plain Enter and
/// more records are already waiting (a burst may span reads; an Enter with
/// input behind it must not be taken as Accept before the burst is in).
pub fn wants_more(batch: &[Input], records_pending: bool) -> bool {
    records_pending && batch.last().is_some_and(is_plain_enter)
}

/// Plain text keys that arrived in one burst are a paste: a person cannot
/// land two keys inside one console read, and taking the burst's Enters as
/// Accept would submit half of a multi-line paste.
///
/// If the batch has at least two text keys, each run of ≥ 2 consecutive text
/// keys becomes one [`Input::Paste`] (a 1-key run stays a key), other inputs
/// split runs and keep their place, and a plain Enter that ends the batch
/// stays a key after everything (typed-ahead `ls⏎` still submits).
pub fn coalesce_paste(batch: &mut Vec<Input>) {
    let text: Vec<bool> = batch.iter().map(|i| paste_char(i).is_some()).collect();
    let trailing_enter = batch.last().is_some_and(is_plain_enter);
    let mut join = vec![false; batch.len()];
    if !paste_runs(&text, trailing_enter, &mut join) {
        return;
    }
    let old = core::mem::take(batch);
    let mut run = String::new();
    for (i, input) in old.into_iter().enumerate() {
        if join[i] {
            run.extend(paste_char(&input));
            if join.get(i + 1) != Some(&true) {
                batch.push(Input::Paste(core::mem::take(&mut run)));
            }
        } else {
            batch.push(input);
        }
    }
}

/// The plan behind [`coalesce_paste`]: `join[i]` is set for the inputs that
/// become part of a paste — text inputs in a maximal run of ≥ 2 of them,
/// when the batch has ≥ 2 text inputs, never a trailing plain Enter. Runs of
/// joined inputs are contiguous and each becomes one paste. Returns whether
/// anything joins.
pub(crate) fn paste_runs(text: &[bool], trailing_enter: bool, join: &mut [bool]) -> bool {
    let n = text.len().min(join.len());
    if text.iter().filter(|&&t| t).nth(1).is_none() {
        return false;
    }
    let eligible = |i: usize| i < n && text[i] && !(trailing_enter && i + 1 == n);
    let mut any = false;
    for (i, j) in join.iter_mut().take(n).enumerate() {
        *j = eligible(i) && ((i > 0 && eligible(i - 1)) || eligible(i + 1));
        any |= *j;
    }
    any
}
