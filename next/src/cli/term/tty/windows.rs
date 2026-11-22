//! The Windows console: raw mode, input records decoded to events, VT output through an
//! inline `WriteConsoleW`.
//!
//! Input readiness is a thread-pool wait on the console input handle (`rt::Ready` over
//! `Stdin`). Draining never blocks: `ReadConsoleInputW` is only called for records the
//! console has already counted.

use std::{
    collections::VecDeque,
    io::{self, Stdin},
    task::{Context, Poll, ready},
};

use harness::rt::{Interest, Qos, Ready};
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_EXTENDED_FLAGS,
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WINDOW_INPUT,
        FOCUS_EVENT, GetConsoleMode, GetConsoleScreenBufferInfo, GetNumberOfConsoleInputEvents,
        GetStdHandle, INPUT_RECORD, KEY_EVENT, KEY_EVENT_RECORD, LEFT_ALT_PRESSED,
        LEFT_CTRL_PRESSED, RIGHT_ALT_PRESSED, RIGHT_CTRL_PRESSED, ReadConsoleInputW, SHIFT_PRESSED,
        STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode, WINDOW_BUFFER_SIZE_EVENT,
        WriteConsoleW,
    },
};

use crate::cli::term::edit::{Event, Key, KeyCode, Mods};

/// Records read per `ReadConsoleInputW` call.
const RECORDS: usize = 64;
/// Records drained per poll.
const BUDGET: u32 = 256;
/// UTF-16 units per `WriteConsoleW` call (the console rejects very large writes).
const CHUNK: usize = 8192;

const VK_BACK: u16 = 0x08;
const VK_TAB: u16 = 0x09;
const VK_RETURN: u16 = 0x0D;
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_PAUSE: u16 = 0x13;
const VK_CAPITAL: u16 = 0x14;
const VK_ESCAPE: u16 = 0x1B;
const VK_SPACE: u16 = 0x20;
const VK_PRIOR: u16 = 0x21;
const VK_NEXT: u16 = 0x22;
const VK_END: u16 = 0x23;
const VK_HOME: u16 = 0x24;
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_DELETE: u16 = 0x2E;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;
const VK_APPS: u16 = 0x5D;
const VK_F1: u16 = 0x70;
const VK_F12: u16 = 0x7B;
const VK_NUMLOCK: u16 = 0x90;
const VK_SCROLL: u16 = 0x91;

/// The console as `open` found it: the standard handles and their original modes, put back
/// on drop. Handles are kept as integers so the state is `Send` without an `unsafe impl`.
struct Console {
    input: isize,
    output: isize,
    input_mode: u32,
    output_mode: u32,
}

impl Console {
    fn input(&self) -> HANDLE {
        self.input as HANDLE
    }

    fn output(&self) -> HANDLE {
        self.output as HANDLE
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        // Input first: echo and line editing return even if the output write stalls.
        let _ = set_mode(self.input(), self.input_mode);
        let _ = set_mode(self.output(), self.output_mode);
    }
}

fn std_handle(which: STD_HANDLE) -> io::Result<HANDLE> {
    // SAFETY: GetStdHandle has no preconditions.
    let handle = unsafe { GetStdHandle(which) };
    if handle.is_null() {
        Err(io::ErrorKind::Unsupported.into())
    } else if handle as isize == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(handle)
    }
}

fn get_mode(handle: HANDLE) -> io::Result<u32> {
    let mut mode = 0;
    // SAFETY: `handle` is a standard handle; `mode` is a valid out-parameter.
    if unsafe { GetConsoleMode(handle, &raw mut mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mode)
}

fn set_mode(handle: HANDLE, mode: u32) -> io::Result<()> {
    // SAFETY: `handle` is a standard handle; any mode value is accepted or rejected.
    if unsafe { SetConsoleMode(handle, mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The state of a UTF-16 unit stream that carries surrogate pairs across key records.
enum Text {
    /// The record carries no character.
    None,
    /// A high surrogate: the character completes in a later record.
    Pending,
    Char(char),
}

fn join_utf16(high: &mut Option<u16>, unit: u16) -> Text {
    if unit == 0 {
        return Text::None;
    }
    let pending = high.take();
    match unit {
        0xD800..=0xDBFF => {
            *high = Some(unit);
            Text::Pending
        }
        0xDC00..=0xDFFF => Text::Char(match pending {
            Some(high) => char::decode_utf16([high, unit])
                .next()
                .and_then(Result::ok)
                .unwrap_or(char::REPLACEMENT_CHARACTER),
            None => char::REPLACEMENT_CHARACTER,
        }),
        _ => Text::Char(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER)),
    }
}

/// The modifiers in a control-key state.
fn mods(state: u32) -> Mods {
    let mut mods = Mods::NONE;
    for (mask, flag) in [
        (SHIFT_PRESSED, Mods::SHIFT),
        (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED, Mods::ALT),
        (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED, Mods::CTRL),
    ] {
        if state & mask != 0 {
            mods = mods.union(flag);
        }
    }
    mods
}

/// One key-down record as a key: `vk` the virtual key, `ch` its character (a surrogate
/// pair already joined), `state` the control-key state. `None` for bare modifiers.
fn key_of(vk: u16, ch: Option<char>, state: u32) -> Option<Key> {
    let code = match vk {
        VK_RETURN => KeyCode::Enter,
        VK_BACK => KeyCode::Backspace,
        VK_TAB if state & SHIFT_PRESSED != 0 => {
            return Some(Key::new(KeyCode::BackTab, mods(state & !SHIFT_PRESSED)));
        }
        VK_TAB => KeyCode::Tab,
        VK_ESCAPE => KeyCode::Esc,
        VK_DELETE => KeyCode::Delete,
        VK_LEFT => KeyCode::Left,
        VK_RIGHT => KeyCode::Right,
        VK_UP => KeyCode::Up,
        VK_DOWN => KeyCode::Down,
        VK_PRIOR => KeyCode::PageUp,
        VK_NEXT => KeyCode::PageDown,
        VK_HOME => KeyCode::Home,
        VK_END => KeyCode::End,
        VK_F1..=VK_F12 => KeyCode::F(u8::try_from(vk - VK_F1 + 1).ok()?),
        VK_SHIFT | VK_CONTROL | VK_MENU | VK_PAUSE | VK_CAPITAL | VK_LWIN | VK_RWIN | VK_APPS
        | VK_NUMLOCK | VK_SCROLL => return None,
        _ => return char_key(vk, ch, state),
    };
    Some(Key::new(code, mods(state)))
}

fn char_key(vk: u16, ch: Option<char>, state: u32) -> Option<Key> {
    let held = mods(state);
    if let Some(c) = ch.filter(|c| !c.is_control()) {
        // Shift is already applied to the character. AltGr arrives as Right Alt + Left
        // Ctrl: the character it produced is the key, not a chord.
        let chord = held.contains(Mods::CTRL.union(Mods::ALT));
        let mods = if chord {
            Mods::NONE
        } else {
            mods(state & !SHIFT_PRESSED)
        };
        return Some(Key::new(KeyCode::Char(c), mods));
    }
    if !held.contains(Mods::CTRL) {
        return None;
    }
    // Ctrl+letter arrives as a C0 control (or no character at all).
    let c = match ch {
        Some(c @ '\x01'..='\x1a') => char::from(b'a' - 1 + u8::try_from(c).ok()?),
        Some(c @ '\x1b'..='\x1f') => {
            char::from((u8::try_from(c).ok()? | 0x40).to_ascii_lowercase())
        }
        Some('\0') | None if vk == VK_SPACE => ' ',
        None if (u16::from(b'A')..=u16::from(b'Z')).contains(&vk) => {
            char::from(u8::try_from(vk).ok()?.to_ascii_lowercase())
        }
        _ => return None,
    };
    Some(Key::new(KeyCode::Char(c), held))
}

/// The console host `Term` drives.
pub(super) struct Sys {
    ready: Ready<Stdin>,
    /// A high surrogate waiting for its low half.
    high: Option<u16>,
    wide: Vec<u16>,
    console: Console,
}

impl Sys {
    /// Enters raw mode: window events on; line, echo, processed input and `QuickEdit` off;
    /// VT output on with LF not implying CR.
    pub(super) fn open() -> io::Result<Self> {
        let input = std_handle(STD_INPUT_HANDLE)?;
        let output = std_handle(STD_OUTPUT_HANDLE)?;
        // From here on, dropping `console` puts the original modes back.
        let console = Console {
            input: input as isize,
            output: output as isize,
            input_mode: get_mode(input)?,
            output_mode: get_mode(output)?,
        };
        set_mode(input, ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS)?;
        set_mode(
            output,
            ENABLE_PROCESSED_OUTPUT
                | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                | DISABLE_NEWLINE_AUTO_RETURN,
        )?;
        // U11: the async VT probe (win32-input-mode, ?9001) upgrades the input to VT bytes;
        // records only for now.
        // U11: restore from the panic hook and on CTRL_CLOSE / LOGOFF / SHUTDOWN.
        Ok(Self {
            ready: Ready::new(io::stdin(), Interest::Read, Qos::Interactive)?,
            high: None,
            wide: Vec::new(),
            console,
        })
    }

    /// Queues the events of every pending record (at most `BUDGET` records). `Ready(Ok)`
    /// means at least one event was queued; `Pending` means the wait is armed.
    pub(super) fn poll_input(
        &mut self,
        cx: &mut Context<'_>,
        out: &mut VecDeque<Event>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.drain(out)? {
                return Poll::Ready(Ok(()));
            }
            ready!(self.ready.poll_ready(cx))?;
        }
    }

    fn drain(&mut self, out: &mut VecDeque<Event>) -> io::Result<bool> {
        let start = out.len();
        let mut budget = BUDGET;
        // SAFETY: INPUT_RECORD is plain data; all-zero is a valid value.
        let mut buf: [INPUT_RECORD; RECORDS] = unsafe { std::mem::zeroed() };
        while budget > 0 {
            let mut pending = 0;
            // SAFETY: console input handle; `pending` is a valid out-parameter.
            if unsafe { GetNumberOfConsoleInputEvents(self.console.input(), &raw mut pending) } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let want = pending
                .min(budget)
                .min(u32::try_from(RECORDS).unwrap_or(u32::MAX));
            if want == 0 {
                break;
            }
            let mut read = 0;
            // SAFETY: `buf` has room for `want <= RECORDS` records; the console holds at
            // least `want` pending records, so the call returns without blocking.
            if unsafe {
                ReadConsoleInputW(self.console.input(), buf.as_mut_ptr(), want, &raw mut read)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if read == 0 {
                break;
            }
            for record in &buf[..usize::try_from(read).unwrap_or(RECORDS).min(RECORDS)] {
                self.record(record, out);
            }
            budget = budget.saturating_sub(read);
        }
        Ok(out.len() > start)
    }

    fn record(&mut self, record: &INPUT_RECORD, out: &mut VecDeque<Event>) {
        match u32::from(record.EventType) {
            KEY_EVENT => {
                // SAFETY: EventType says the KeyEvent member is the active one.
                let key = unsafe { record.Event.KeyEvent };
                self.key(&key, out);
            }
            WINDOW_BUFFER_SIZE_EVENT => {
                // A drag produces many; only the last size matters.
                if matches!(out.back(), Some(Event::Resize { .. })) {
                    out.pop_back();
                }
                let (cols, rows) = self.size();
                out.push_back(Event::Resize { cols, rows });
            }
            FOCUS_EVENT => {
                // SAFETY: EventType says the FocusEvent member is the active one.
                let focus = unsafe { record.Event.FocusEvent };
                out.push_back(Event::Focus(focus.bSetFocus != 0));
            }
            _ => {}
        }
    }

    fn key(&mut self, record: &KEY_EVENT_RECORD, out: &mut VecDeque<Event>) {
        // SAFETY: both union members are plain integers; every bit pattern is valid.
        let unit = unsafe { record.uChar.UnicodeChar };
        let vk = record.wVirtualKeyCode;
        // Alt+numpad delivers its character on the Alt key-up.
        if record.bKeyDown == 0 && !(vk == VK_MENU && unit != 0) {
            return;
        }
        let ch = match join_utf16(&mut self.high, unit) {
            Text::Pending => return,
            Text::None => None,
            Text::Char(c) => Some(c),
        };
        let Some(key) = key_of(vk, ch, record.dwControlKeyState) else {
            return;
        };
        for _ in 0..record.wRepeatCount.max(1) {
            out.push_back(Event::Key(key));
        }
    }

    /// `(columns, rows)`: the buffer width (where the console wraps) and the window height.
    pub(super) fn size(&self) -> (u16, u16) {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: console output handle; `info` is a valid out-parameter.
        if unsafe { GetConsoleScreenBufferInfo(self.console.output(), &raw mut info) } == 0 {
            return (80, 24);
        }
        let cols = u16::try_from(info.dwSize.X)
            .ok()
            .filter(|&c| c > 0)
            .unwrap_or(80);
        let rows = i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1;
        (
            cols,
            u16::try_from(rows).ok().filter(|&r| r > 0).unwrap_or(24),
        )
    }

    /// Writes UTF-8 VT `bytes` to the console, transcoded to UTF-16 and chunked. The
    /// console buffers the data itself: this does not wait on the reader of the screen.
    pub(super) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.wide.clear();
        self.wide
            .extend(String::from_utf8_lossy(bytes).encode_utf16());
        let mut rest = self.wide.as_slice();
        while !rest.is_empty() {
            let mut n = rest.len().min(CHUNK);
            // Never split a surrogate pair across calls.
            if n < rest.len() && (0xD800..0xDC00).contains(&rest[n - 1]) {
                n -= 1;
            }
            let mut written = 0;
            // SAFETY: `rest[..n]` is initialised UTF-16; `written` is a valid out-parameter.
            if unsafe {
                WriteConsoleW(
                    self.console.output(),
                    rest.as_ptr().cast(),
                    u32::try_from(n).unwrap_or(u32::MAX),
                    &raw mut written,
                    std::ptr::null(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let written = usize::try_from(written).unwrap_or(n).min(n);
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            rest = &rest[written..];
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "compares with key_of, which returns Option"
    )]
    fn key(code: KeyCode, mods: Mods) -> Option<Key> {
        Some(Key::new(code, mods))
    }

    #[test]
    fn named_keys_keep_their_modifiers() {
        assert_eq!(
            key_of(VK_RETURN, Some('\r'), 0),
            key(KeyCode::Enter, Mods::NONE)
        );
        assert_eq!(
            key_of(VK_RETURN, Some('\r'), SHIFT_PRESSED),
            key(KeyCode::Enter, Mods::SHIFT)
        );
        assert_eq!(
            key_of(VK_LEFT, None, RIGHT_CTRL_PRESSED | SHIFT_PRESSED),
            key(KeyCode::Left, Mods::SHIFT.union(Mods::CTRL))
        );
        assert_eq!(
            key_of(VK_TAB, Some('\t'), SHIFT_PRESSED),
            key(KeyCode::BackTab, Mods::NONE)
        );
        assert_eq!(key_of(VK_F1 + 4, None, 0), key(KeyCode::F(5), Mods::NONE));
        assert_eq!(key_of(VK_SHIFT, None, SHIFT_PRESSED), None);
    }

    #[test]
    fn characters_and_chords() {
        assert_eq!(
            key_of(0x41, Some('A'), SHIFT_PRESSED),
            key(KeyCode::Char('A'), Mods::NONE)
        );
        assert_eq!(
            key_of(0x41, Some('a'), LEFT_ALT_PRESSED),
            key(KeyCode::Char('a'), Mods::ALT)
        );
        // Ctrl+C arrives as 0x03.
        assert_eq!(
            key_of(0x43, Some('\x03'), LEFT_CTRL_PRESSED),
            key(KeyCode::Char('c'), Mods::CTRL)
        );
        // Ctrl+Space has no character; Ctrl+] is 0x1d.
        assert_eq!(
            key_of(VK_SPACE, None, LEFT_CTRL_PRESSED),
            key(KeyCode::Char(' '), Mods::CTRL)
        );
        assert_eq!(
            key_of(0xDD, Some('\x1d'), LEFT_CTRL_PRESSED),
            key(KeyCode::Char(']'), Mods::CTRL)
        );
        // AltGr + Q = '@' on a German layout.
        assert_eq!(
            key_of(0x51, Some('@'), RIGHT_ALT_PRESSED | LEFT_CTRL_PRESSED),
            key(KeyCode::Char('@'), Mods::NONE)
        );
        // A control character without Ctrl is not a key.
        assert_eq!(key_of(0x41, Some('\x01'), 0), None);
    }

    #[test]
    fn surrogate_pairs_join_across_records() {
        let mut high = None;
        assert!(matches!(join_utf16(&mut high, 0xD83D), Text::Pending));
        assert!(matches!(
            join_utf16(&mut high, 0xDE00),
            Text::Char('\u{1F600}')
        ));
        assert!(high.is_none());
        assert!(matches!(
            join_utf16(&mut high, 0xDE00),
            Text::Char(char::REPLACEMENT_CHARACTER)
        ));
        assert!(matches!(join_utf16(&mut high, 0), Text::None));
        assert!(matches!(
            join_utf16(&mut high, 0x00E9),
            Text::Char('\u{e9}')
        ));
    }
}
