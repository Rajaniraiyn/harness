//! The Windows console: raw mode, input records (or VT bytes) decoded to events, VT output
//! through an inline `WriteConsoleW`.
//!
//! Input readiness is a thread-pool wait on the console input handle (`rt::Ready` over
//! `Stdin`). Draining never blocks: `ReadConsoleInputW` is only called while the input handle
//! is signaled, that is while records are pending.
//!
//! The console starts in VT input with win32-input-mode (`?9001h`) and asks whether the host
//! took it: DECRQM `?9001$p`, then DA1 as the end marker. The replies arrive in the input
//! stream and resolve the probe without blocking; an `rt::Sleep` bounds it. Confirmed: the
//! host serializes each key record as `CSI Vk;Sc;Uc;Kd;Cs;Rc _` and passes anything else (a
//! remote terminal's sequences behind SSH or `ConPTY`, bracketed paste) as VT bytes for the
//! shared decoder. Refused (the host answered that it does not take the mode): plain input
//! records, as if VT input had never been asked. No answer in time: VT input stays on and
//! the decoder reads whatever comes, so a reply that arrives late is swallowed by it, never
//! typed into the draft.

use std::{
    collections::VecDeque,
    ffi::OsStr,
    fmt,
    io::{self, Read, Stdin},
    mem,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
    task::{Context, Poll, ready},
    time::Duration,
};

use harness::rt::{Interest, Qos, Ready, Sleep, Work, sleep, work};
use windows_sys::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Console::{
            CONSOLE_SCREEN_BUFFER_INFO, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_EXTENDED_FLAGS,
            ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
            ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WINDOW_INPUT, ENABLE_WRAP_AT_EOL_OUTPUT,
            FOCUS_EVENT, GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, INPUT_RECORD,
            KEY_EVENT, LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED, RIGHT_ALT_PRESSED, RIGHT_CTRL_PRESSED,
            ReadConsoleInputW, SHIFT_PRESSED, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            SetConsoleCtrlHandler, SetConsoleMode, WINDOW_BUFFER_SIZE_EVENT, WriteConsoleW,
        },
        System::Threading::WaitForSingleObject,
    },
    core::BOOL,
};

use super::{paint::Caps, split::Splitter};
use crate::cli::term::edit::{
    Event, Key, KeyCode, Mods,
    vt::{Decoder, Input, Reply, Win32Key},
};

/// Records read per `ReadConsoleInputW` call.
const RECORDS: usize = 64;
/// Records drained per poll.
const BUDGET: u32 = 256;
/// Events one poll queues, at most (a repeat count is expanded only as far as this allows).
const EVENTS: usize = 256;
/// UTF-16 units per `WriteConsoleW` call (the console rejects very large writes).
const CHUNK: usize = 8192;
/// How long the host has to answer the probe before its silence is taken as no answer.
const PROBE_WAIT: Duration = Duration::from_millis(500);
/// How long a lone `Esc` or an unfinished sequence waits for its next byte.
const ESC_WAIT: Duration = Duration::from_millis(50);
/// The win32-input-mode private mode number.
const WIN32_INPUT_MODE: u32 = 9001;
/// Bytes read per job of [`Lines`].
const LINE_READ: usize = 8192;

/// VT input: win32-input-mode, bracketed paste, kitty disambiguation, `modifyOtherKeys` 2;
/// then the probe: DECRQM for win32-input-mode, and DA1 as the end marker.
const VT_KEYS_ON: &str = concat!(
    "\x1b[?9001h\x1b[?2004h\x1b[>1u\x1b[>4;2m",
    "\x1b[?9001$p\x1b[c"
);
/// Their reverse.
const VT_KEYS_OFF: [u16; 27] = wide("\x1b[?9001l\x1b[?2004l\x1b[<u\x1b[>4;0m");
/// Close any synchronized update, cursor visible.
const EXIT: [u16; 14] = wide("\x1b[?2026l\x1b[?25h");

/// UTF-16 of an ASCII literal, at compile time.
const fn wide<const N: usize>(s: &str) -> [u16; N] {
    let bytes = s.as_bytes();
    assert!(bytes.len() == N, "length mismatch");
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        assert!(bytes[i].is_ascii(), "ASCII only");
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

/// The console as `open` found it, for a restore that runs where no `Sys` is reachable (a
/// panic hook, the console-control thread). Handles are integers so the statics are plain
/// atomics.
static LIVE: AtomicBool = AtomicBool::new(false);
static INPUT: AtomicIsize = AtomicIsize::new(0);
static OUTPUT: AtomicIsize = AtomicIsize::new(0);
static INPUT_MODE: AtomicU32 = AtomicU32::new(0);
static OUTPUT_MODE: AtomicU32 = AtomicU32::new(0);
/// The host was asked for VT key reporting: undo it on restore.
static VT_KEYS: AtomicBool = AtomicBool::new(false);

fn input() -> HANDLE {
    INPUT.load(Ordering::Acquire) as HANDLE
}

fn output() -> HANDLE {
    OUTPUT.load(Ordering::Acquire) as HANDLE
}

/// Puts the console back as `open` found it. Safe from a panic hook and from the
/// console-control thread; idempotent (one atomic swap), so Drop, the hook and the handler
/// restore exactly once.
pub(super) fn emergency_restore() {
    if LIVE.swap(false, Ordering::AcqRel) {
        put_back();
    }
}

/// The restore itself, for whoever holds the right to it.
fn put_back() {
    // Input first: echo and line editing return even if the output write stalls.
    let _ = set_mode(input(), INPUT_MODE.load(Ordering::Acquire));
    // The escapes while output still interprets VT.
    if VT_KEYS.swap(false, Ordering::AcqRel) {
        let _ = write_console(output(), &VT_KEYS_OFF);
    }
    let _ = write_console(output(), &EXIT);
    let _ = set_mode(output(), OUTPUT_MODE.load(Ordering::Acquire));
}

/// Console close, logoff, shutdown (and Ctrl+Break): restore, then let the default
/// handler (ultimately `ExitProcess`) run.
unsafe extern "system" fn on_ctrl(_kind: u32) -> BOOL {
    emergency_restore();
    0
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

/// Writes UTF-16 `wide` to the console, chunked.
fn write_console(handle: HANDLE, mut wide: &[u16]) -> io::Result<()> {
    while !wide.is_empty() {
        let mut n = wide.len().min(CHUNK);
        // Never split a surrogate pair across calls.
        if n < wide.len() && (0xD800..0xDC00).contains(&wide[n - 1]) {
            n -= 1;
        }
        let mut written = 0;
        // SAFETY: `wide[..n]` is initialised UTF-16; `written` is a valid out-parameter.
        if unsafe {
            WriteConsoleW(
                handle,
                wide.as_ptr().cast(),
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
        wide = &wide[written..];
    }
    Ok(())
}

/// The input mode while raw: window events on; line, echo, processed input and `QuickEdit`
/// off (a stray click must not freeze output; Ctrl+C is a key).
const RAW_INPUT: u32 = ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS;

/// What a reply to the probe says: `Some(true)` the host serializes records (win32-input-mode
/// is set), `Some(false)` it does not (DA1 answered first, or the mode is unknown), `None`
/// not an answer to this probe.
fn verdict(reply: Reply) -> Option<bool> {
    match reply {
        Reply::Mode {
            mode: WIN32_INPUT_MODE,
            value: 1 | 3,
        } => Some(true),
        Reply::Mode {
            mode: WIN32_INPUT_MODE,
            ..
        }
        | Reply::Attributes => Some(false),
        Reply::Mode { .. } => None,
    }
}

/// What the input handle delivers.
enum Keys {
    /// Plain input records.
    Records,
    /// VT input is on, and the host's answer is awaited until the sleep ends.
    Probing(Sleep),
    /// VT input with win32-input-mode confirmed.
    Vt,
}

/// The decoder's event, if it is one.
fn event(input: Input) -> Option<Event> {
    match input {
        Input::Event(event) => Some(event),
        Input::Win32(_) | Input::Reply(_) => None,
    }
}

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

/// The state of a UTF-16 unit stream that carries surrogate pairs across key records.
enum Text {
    /// The record carries no character.
    None,
    /// Nothing yet: a key release, or a high surrogate whose character completes in a later
    /// record.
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

/// What a record types, joined across surrogate halves. A key release types nothing, except
/// the Alt release that delivers an Alt+numpad composition.
fn typed(high: &mut Option<u16>, key: &Win32Key) -> Text {
    if key.down || (key.vk == VK_MENU && key.unit != 0) {
        join_utf16(high, key.unit)
    } else {
        Text::Pending
    }
}

/// What the terminal shows, read once at open from the environment (`NO_COLOR`, `TERM`).
///
/// `NO_COLOR` set and non-empty turns colors off; `TERM=linux` (the Linux console, reached
/// over SSH) shows neither OSC 133 marks nor synchronized output. The console host itself
/// shows everything.
fn caps_of(no_color: Option<&OsStr>, term: Option<&OsStr>) -> Caps {
    let linux = term == Some(OsStr::new("linux"));
    Caps {
        marks: !linux,
        sync: !linux,
        color: no_color.is_none_or(OsStr::is_empty),
    }
}

/// The console host `Term` drives.
pub(super) struct Sys {
    ready: Ready<Stdin>,
    keys: Keys,
    /// The terminal bytes that key records carry in VT input.
    bytes: Decoder,
    /// The text of key records without a key behind them (a remote terminal's bytes), decoded
    /// as VT of their own so it cannot interleave with a sequence in `bytes`.
    chars: Decoder,
    /// Armed while a decoder holds a lone `Esc` or an unfinished sequence.
    esc: Option<Sleep>,
    /// A high surrogate waiting for its low half.
    high: Option<u16>,
    wide: Vec<u16>,
    /// Records read from the console and not processed yet: a poll queues at most
    /// [`EVENTS`] events, so the rest wait here, in order.
    backlog: VecDeque<INPUT_RECORD>,
    /// What is left of a repeat count that did not fit the event budget.
    carry: Option<(Repeat, u16)>,
}

/// What a repeat count repeats.
#[derive(Clone, Copy)]
enum Repeat {
    /// A key event.
    Key(Key),
    /// A character of the host's VT stream, for the decoder of [`Sys::bytes`].
    Vt(char),
    /// A character of text without a key behind it, for the decoder of [`Sys::chars`].
    Chars(char),
}

impl Sys {
    /// Enters raw mode: window events on; line, echo, processed input and `QuickEdit` off;
    /// VT output on with LF not implying CR. Then asks for VT input and starts the probe.
    pub(super) fn open() -> io::Result<Self> {
        let input = std_handle(STD_INPUT_HANDLE)?;
        let output = std_handle(STD_OUTPUT_HANDLE)?;
        let (input_mode, output_mode) = (get_mode(input)?, get_mode(output)?);
        let ready = Ready::new(io::stdin(), Interest::Read, Qos::Interactive)?;
        INPUT.store(input as isize, Ordering::Release);
        OUTPUT.store(output as isize, Ordering::Release);
        INPUT_MODE.store(input_mode, Ordering::Release);
        OUTPUT_MODE.store(output_mode, Ordering::Release);
        LIVE.store(true, Ordering::Release);
        // From here on, dropping `sys` puts the original modes back.
        let mut sys = Self {
            ready,
            keys: Keys::Records,
            bytes: Decoder::new(),
            chars: Decoder::new(),
            esc: None,
            high: None,
            wide: Vec::new(),
            backlog: VecDeque::new(),
            carry: None,
        };
        // SAFETY: registers a handler that only restores the console modes; Drop removes it.
        if unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        set_mode(
            output,
            output_mode
                | ENABLE_PROCESSED_OUTPUT
                | ENABLE_WRAP_AT_EOL_OUTPUT
                | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                | DISABLE_NEWLINE_AUTO_RETURN,
        )?;
        if set_mode(input, RAW_INPUT | ENABLE_VIRTUAL_TERMINAL_INPUT).is_ok() {
            VT_KEYS.store(true, Ordering::Release);
            sys.write(VT_KEYS_ON.as_bytes())?;
            sys.keys = Keys::Probing(sleep(PROBE_WAIT));
        } else {
            // A console without VT input: records.
            set_mode(input, RAW_INPUT)?;
        }
        // `LIVE` is the restore owed for the changes above. One that took it meanwhile (a
        // panic hook on another thread) may have run before some of them: it has the last
        // word, so put the console back again and fail.
        if !LIVE.load(Ordering::Acquire) {
            put_back();
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "the console was restored while it was entered",
            ));
        }
        Ok(sys)
    }

    /// What the terminal shows: [`caps_of`] over the environment.
    #[expect(clippy::unused_self, reason = "same contract as the Unix host")]
    pub(super) fn caps(&self) -> Caps {
        caps_of(
            std::env::var_os("NO_COLOR").as_deref(),
            std::env::var_os("TERM").as_deref(),
        )
    }

    /// Queues the events of every pending record (at most `BUDGET` records). `Ready(Ok)`
    /// means at least one event was queued; `Pending` means the waits are armed.
    pub(super) fn poll_input(
        &mut self,
        cx: &mut Context<'_>,
        out: &mut VecDeque<Event>,
    ) -> Poll<io::Result<()>> {
        loop {
            let start = out.len();
            if self.drain(out)? {
                return Poll::Ready(Ok(()));
            }
            self.expire(cx, out);
            if out.len() > start {
                return Poll::Ready(Ok(()));
            }
            ready!(self.ready.poll_ready(cx))?;
        }
    }

    /// Resolves what ran out of time: an unanswered probe (VT bytes from now on, whatever
    /// the host makes of them) and a lone `Esc` or unfinished sequence (the Esc key, or
    /// dropped).
    fn expire(&mut self, cx: &mut Context<'_>, out: &mut VecDeque<Event>) {
        if let Keys::Probing(wait) = &mut self.keys
            && Pin::new(wait).poll(cx).is_ready()
        {
            self.keys = Keys::Vt;
        }
        if let Some(wait) = &mut self.esc
            && Pin::new(wait).poll(cx).is_ready()
        {
            self.esc = None;
            self.flush(out);
        }
    }

    /// Resolves what the decoders hold, as if no more bytes were coming.
    fn flush(&mut self, out: &mut VecDeque<Event>) {
        out.extend(self.bytes.flush().and_then(event));
        out.extend(self.chars.flush().and_then(event));
    }

    /// The host does not serialize records: plain input records from now on.
    fn records_only(&mut self, out: &mut VecDeque<Event>) {
        self.keys = Keys::Records;
        self.esc = None;
        // Best effort: a console that took VT input also takes it back.
        let _ = set_mode(input(), RAW_INPUT);
        if VT_KEYS.swap(false, Ordering::AcqRel) {
            let _ = write_console(output(), &VT_KEYS_OFF);
        }
        // What the decoders hold came as VT input: resolve it before records take over.
        self.flush(out);
    }

    /// Queues events for the backlog and the console's pending records until [`EVENTS`] are
    /// queued or the console has none (at most `BUDGET` records read). `true` if any were.
    fn drain(&mut self, out: &mut VecDeque<Event>) -> io::Result<bool> {
        let start = out.len();
        let mut budget = BUDGET;
        let mut any = false;
        loop {
            // What a repeat count left over from the last poll still owes comes first.
            if let Some((what, left)) = self.carry.take() {
                self.repeat(what, left, out);
            }
            if self.carry.is_some() || out.len() >= EVENTS {
                break;
            }
            let Some(record) = self.backlog.pop_front() else {
                let read = self.read_records(budget)?;
                if read == 0 {
                    break;
                }
                budget -= read;
                any = true;
                continue;
            };
            self.record(&record, out);
        }
        // New bytes restart the wait of a lone Esc.
        if any && !matches!(self.keys, Keys::Records) {
            self.esc = (self.bytes.pending() || self.chars.pending()).then(|| sleep(ESC_WAIT));
        }
        Ok(out.len() > start)
    }

    /// Moves up to `budget` of the console's pending records into the backlog; how many.
    ///
    /// Whether any are pending is the signal state of the input handle, a zero-timeout wait
    /// the kernel answers by itself: counting them (`GetNumberOfConsoleInputEvents`) is a
    /// round trip to the console host, and a poll asks several times.
    fn read_records(&mut self, budget: u32) -> io::Result<u32> {
        let want = budget.min(u32::try_from(RECORDS).unwrap_or(u32::MAX));
        if want == 0 {
            return Ok(0);
        }
        // SAFETY: console input handle; a zero timeout never blocks.
        match unsafe { WaitForSingleObject(input(), 0) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(0),
            _ => return Err(io::Error::last_os_error()),
        }
        // SAFETY: INPUT_RECORD is plain data; all-zero is a valid value.
        let mut buf: [INPUT_RECORD; RECORDS] = unsafe { mem::zeroed() };
        let mut read = 0;
        // SAFETY: `buf` has room for `want <= RECORDS` records; the handle is signaled, so
        // at least one record is pending and the call returns what is there without blocking.
        if unsafe { ReadConsoleInputW(input(), buf.as_mut_ptr(), want, &raw mut read) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let read = read.min(want);
        self.backlog
            .extend(&buf[..usize::try_from(read).unwrap_or(RECORDS).min(RECORDS)]);
        Ok(read)
    }

    /// Queues `what` up to `count` times, as far as [`EVENTS`] allows; the rest is carried
    /// to the next poll, ahead of every record after this one. (A repeat inside a repeat,
    /// which no console produces, keeps only the inner remainder.)
    fn repeat(&mut self, what: Repeat, mut count: u16, out: &mut VecDeque<Event>) {
        while count > 0 && out.len() < EVENTS && self.carry.is_none() {
            count -= 1;
            let mut utf8 = [0; 4];
            match what {
                Repeat::Key(key) => out.push_back(Event::Key(key)),
                Repeat::Vt(c) => self.decode(c.encode_utf8(&mut utf8).as_bytes(), out),
                Repeat::Chars(c) => out.extend(
                    self.chars
                        .feed(c.encode_utf8(&mut utf8).as_bytes())
                        .filter_map(event),
                ),
            }
        }
        if count > 0 && self.carry.is_none() {
            self.carry = Some((what, count));
        }
    }

    fn record(&mut self, record: &INPUT_RECORD, out: &mut VecDeque<Event>) {
        match u32::from(record.EventType) {
            KEY_EVENT => {
                // SAFETY: EventType says the KeyEvent member is the active one.
                let key = unsafe { record.Event.KeyEvent };
                let key = Win32Key {
                    vk: key.wVirtualKeyCode,
                    // SAFETY: both union members are plain integers; every bit pattern is valid.
                    unit: unsafe { key.uChar.UnicodeChar },
                    down: key.bKeyDown != 0,
                    state: key.dwControlKeyState,
                    repeat: key.wRepeatCount.max(1),
                };
                if matches!(self.keys, Keys::Records) {
                    self.key(key, out);
                } else {
                    self.vt_record(key, out);
                }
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

    /// A key record in VT input: its character is a byte of the host's VT stream.
    fn vt_record(&mut self, record: Win32Key, out: &mut VecDeque<Event>) {
        if let Text::Char(c) = typed(&mut self.high, &record) {
            self.repeat(Repeat::Vt(c), record.repeat, out);
        }
    }

    /// Decodes VT bytes: keys and pastes are events, serialized key records are keys, replies
    /// settle the probe.
    fn decode(&mut self, bytes: &[u8], out: &mut VecDeque<Event>) {
        let mut decoder = mem::take(&mut self.bytes);
        let mut settled = None;
        for input in decoder.feed(bytes) {
            match input {
                Input::Event(event) => out.push_back(event),
                Input::Win32(key) => self.win32(key, out),
                Input::Reply(reply) if matches!(self.keys, Keys::Probing(_)) => {
                    settled = settled.or(verdict(reply));
                }
                Input::Reply(_) => {}
            }
        }
        self.bytes = decoder;
        match settled {
            Some(true) => self.keys = Keys::Vt,
            Some(false) => self.records_only(out),
            None => {}
        }
    }

    /// A key record the host serialized (win32-input-mode).
    fn win32(&mut self, record: Win32Key, out: &mut VecDeque<Event>) {
        if record.vk != 0 {
            return self.key(record, out);
        }
        // No key behind it: text the host synthesized (a remote terminal's bytes, a paste),
        // itself VT.
        if let Text::Char(c) = typed(&mut self.high, &record) {
            self.repeat(Repeat::Chars(c), record.repeat, out);
        }
    }

    /// The key a record stands for, `repeat` times.
    fn key(&mut self, record: Win32Key, out: &mut VecDeque<Event>) {
        let ch = match typed(&mut self.high, &record) {
            Text::Pending => return,
            Text::None => None,
            Text::Char(c) => Some(c),
        };
        let key = if record.down {
            key_of(record.vk, ch, record.state)
        } else {
            // Alt+numpad: the composed character alone.
            ch.map(|c| Key::from(KeyCode::Char(c)))
        };
        if let Some(key) = key {
            self.repeat(Repeat::Key(key), record.repeat, out);
        }
    }

    /// `(columns, rows)`: the buffer width (where the console wraps) and the window height.
    #[expect(clippy::unused_self, reason = "same contract as the Unix host")]
    pub(super) fn size(&self) -> (u16, u16) {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: console output handle; `info` is a valid out-parameter.
        if unsafe { GetConsoleScreenBufferInfo(output(), &raw mut info) } == 0 {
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

    /// Writes all of `out` (UTF-8 VT, transcoded to UTF-16 and chunked) and empties it. The
    /// console buffers the data itself: this never waits on the reader of the screen, so it
    /// is always `Ready`.
    pub(super) fn poll_write(
        &mut self,
        _cx: &mut Context<'_>,
        out: &mut Vec<u8>,
    ) -> Poll<io::Result<()>> {
        let result = self.write(out);
        out.clear();
        Poll::Ready(result)
    }

    /// Writes `bytes` for the Drop path, best effort. Nothing after a restore: the console
    /// no longer interprets VT, so the bytes would show as text.
    pub(super) fn write_all_blocking(&mut self, bytes: &[u8]) {
        if LIVE.load(Ordering::Acquire) {
            let _ = self.write(bytes);
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.wide.clear();
        self.wide
            .extend(String::from_utf8_lossy(bytes).encode_utf16());
        write_console(output(), &self.wide)
    }
}

impl Drop for Sys {
    fn drop(&mut self) {
        emergency_restore();
        // SAFETY: removes the handler `open` added; one that is not there is not an error.
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 0) };
    }
}

/// What one read job hands back: the reader, its buffer and the read's result.
type Read1<R> = (R, Vec<u8>, io::Result<usize>);

/// Where the next bytes come from.
enum Source<R> {
    /// No read in flight.
    Idle(R, Vec<u8>),
    /// One blocking read on the OS pool.
    Reading(Work<Read1<R>>),
    /// End of input, or an error was reported.
    Done,
}

/// Piped or redirected stdin as lines. Anonymous pipes and files are not waitable on Windows,
/// so one blocking read at a time runs on the OS pool (`rt::work`) and its result is polled.
pub(super) struct Lines<R = Stdin> {
    source: Source<R>,
    split: Splitter,
}

impl<R> fmt::Debug for Lines<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lines").finish_non_exhaustive()
    }
}

impl Lines {
    /// Reads the process's stdin.
    ///
    /// # Errors
    ///
    /// `Unsupported` when the process has no stdin.
    pub(super) fn new() -> io::Result<Self> {
        std_handle(STD_INPUT_HANDLE)?;
        Ok(Self::over(io::stdin()))
    }
}

impl<R: Read + Send + 'static> Lines<R> {
    fn over(reader: R) -> Self {
        Self {
            source: Source::Idle(reader, vec![0; LINE_READ]),
            split: Splitter::default(),
        }
    }

    /// The next line; `Ready(None)` at the end of the input.
    pub(super) fn poll_line(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Result<String>>> {
        let Self { source, split } = self;
        split.poll_line(cx, |cx, buf| source.poll_fill(cx, buf))
    }
}

impl<R: Read + Send + 'static> Source<R> {
    /// Appends what one read returned to `buf`: `Ready(Ok(0))` at the end of the input.
    fn poll_fill(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>> {
        loop {
            match mem::replace(self, Self::Done) {
                Self::Idle(mut reader, mut bytes) => {
                    let job = work(Qos::Interactive, move || {
                        let read = reader.read(&mut bytes);
                        (reader, bytes, read)
                    });
                    *self = Self::Reading(job?);
                }
                Self::Reading(mut job) => match Pin::new(&mut job).poll(cx) {
                    Poll::Pending => {
                        *self = Self::Reading(job);
                        return Poll::Pending;
                    }
                    Poll::Ready((reader, bytes, Ok(n))) if n > 0 => {
                        buf.extend_from_slice(&bytes[..n]);
                        *self = Self::Idle(reader, bytes);
                        return Poll::Ready(Ok(n));
                    }
                    Poll::Ready((reader, bytes, Err(error)))
                        if error.kind() == io::ErrorKind::Interrupted =>
                    {
                        *self = Self::Idle(reader, bytes);
                    }
                    Poll::Ready((_, _, Err(error))) => return Poll::Ready(Err(error)),
                    Poll::Ready((_, _, Ok(_))) => return Poll::Ready(Ok(0)),
                },
                Self::Done => return Poll::Ready(Ok(0)),
            }
        }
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

    /// The first verdict the decoder reaches over `chunks`, as the console would deliver them.
    fn first_verdict(chunks: &[&[u8]]) -> Option<bool> {
        let mut decoder = Decoder::new();
        chunks.iter().find_map(|chunk| {
            decoder.feed(chunk).find_map(|input| match input {
                Input::Reply(reply) => verdict(reply),
                _ => None,
            })
        })
    }

    /// Every split of `bytes` in two gives the verdict of the whole.
    fn in_every_split(bytes: &[u8], want: Option<bool>) {
        for at in 0..=bytes.len() {
            let (head, tail) = bytes.split_at(at);
            assert_eq!(first_verdict(&[head, tail]), want, "split at {at}");
        }
        // And byte by byte.
        let singles: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(first_verdict(&singles), want);
    }

    #[test]
    fn the_probe_is_confirmed_by_the_mode_report() {
        in_every_split(b"\x1b[?9001;1$y\x1b[?61;4c", Some(true));
        in_every_split(b"\x1b[?9001;3$y", Some(true));
    }

    #[test]
    fn the_probe_is_refused_by_an_unknown_mode_or_by_da1_first() {
        in_every_split(b"\x1b[?9001;0$y\x1b[?61;4c", Some(false));
        in_every_split(b"\x1b[?9001;2$y", Some(false));
        in_every_split(b"\x1b[?61;4c\x1b[?9001;1$y", Some(false));
    }

    #[test]
    fn other_replies_are_not_the_answer() {
        in_every_split(b"\x1b[?2004;2$y", None);
        in_every_split(b"abc\x1b[A", None);
    }

    #[test]
    fn caps_follow_no_color_and_term() {
        let all = Caps::ALL;
        assert_eq!(caps_of(None, None), all);
        assert_eq!(caps_of(None, Some(OsStr::new("xterm-256color"))), all);
        // An empty NO_COLOR does not count.
        assert_eq!(caps_of(Some(OsStr::new("")), None), all);
        assert!(!caps_of(Some(OsStr::new("1")), None).color);
        let linux = caps_of(None, Some(OsStr::new("linux")));
        assert_eq!((linux.marks, linux.sync, linux.color), (false, false, true));
    }

    #[test]
    fn lines_read_an_anonymous_pipe() {
        use std::io::Write;

        let (reader, mut writer) = io::pipe().expect("pipe");
        let mut lines = Lines::over(reader);
        let collected = harness::rt::block_on(async {
            writer.write_all(b"alpha\r\nbe").expect("write");
            let mut got = Vec::new();
            got.push(std::future::poll_fn(|cx| lines.poll_line(cx)).await);
            writer.write_all(b"ta\n\ngamma").expect("write");
            drop(writer);
            while let Some(line) = std::future::poll_fn(|cx| lines.poll_line(cx)).await {
                got.push(Some(line));
            }
            got
        });
        let got: Vec<String> = collected
            .into_iter()
            .map(|line| line.expect("a line").expect("no error"))
            .collect();
        assert_eq!(got, ["alpha", "beta", "", "gamma"]);
    }

    #[test]
    fn a_bad_line_fails_that_line_only_as_on_unix() {
        let mut lines = Lines::over(io::Cursor::new(b"ok\r\n\xff\xfe\nafter".to_vec()));
        let got = harness::rt::block_on(async {
            let mut got = Vec::new();
            while let Some(line) = std::future::poll_fn(|cx| lines.poll_line(cx)).await {
                got.push(line.map_err(|error| error.kind()));
            }
            got
        });
        let bad = Err(io::ErrorKind::InvalidData);
        assert_eq!(got, [Ok("ok".to_owned()), bad, Ok("after".to_owned())]);
    }

    /// A host with no console behind it: only what `repeat` touches is real.
    fn sys() -> Sys {
        Sys {
            ready: Ready::new(io::stdin(), Interest::Read, Qos::Interactive).expect("a wait"),
            keys: Keys::Records,
            bytes: Decoder::new(),
            chars: Decoder::new(),
            esc: None,
            high: None,
            wide: Vec::new(),
            backlog: VecDeque::new(),
            carry: None,
        }
    }

    #[test]
    fn a_repeat_count_is_expanded_only_as_far_as_the_budget_allows() {
        let mut sys = sys();
        let mut out = VecDeque::new();
        let key = Key::from(KeyCode::Char('a'));
        sys.repeat(Repeat::Key(key), u16::MAX, &mut out);
        assert_eq!(out.len(), EVENTS, "one record, one poll's budget");
        let mut total = 0;
        loop {
            total += out.len();
            out.clear();
            let Some((what, left)) = sys.carry.take() else {
                break;
            };
            sys.repeat(what, left, &mut out);
            assert!(out.len() <= EVENTS);
        }
        assert_eq!(
            total,
            usize::from(u16::MAX),
            "nothing lost, in order, in pieces"
        );
    }
}
