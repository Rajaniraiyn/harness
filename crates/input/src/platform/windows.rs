//! Windows console: native input records + VT output.
//!
//! Input is read with `ReadConsoleInputW`. On a local console the records are
//! the keys themselves: exact modifiers (Shift/Ctrl+Enter, `AltGr` vs
//! Ctrl+Alt), resizes (`WINDOW_BUFFER_SIZE_EVENT`), every console host back to
//! conhost v1, and no std console reader (which ends input on Ctrl+Z). Without
//! bracketed paste, a burst of text keys read together is a paste
//! ([`coalesce_paste`]).
//!
//! Where the console host supports it, input runs in
//! `ENABLE_VIRTUAL_TERMINAL_INPUT` with win32-input-mode (`?9001h`): the host
//! serializes each key record as `CSI Vk;Sc;Uc;Kd;Cs;Rc _`, so keys stay exact
//! (Shift+Enter, `AltGr`), and anything else it passes on — a remote terminal's
//! own sequences behind SSH or a pseudoconsole, bracketed pastes, characters it
//! synthesized without a virtual key — goes through the same VT decoder as on
//! Unix. Support is asked of the host, not guessed: DECRQM `?9001$p` followed
//! by DA1 (`CSI c`, which every terminal answers). A `?9001;1$y` reply confirms
//! it; DA1 first, no reply in time, or a console refusing VT input means
//! records as above. Either way nothing a record would have told us is lost.
//!
//! Output enables `ENABLE_VIRTUAL_TERMINAL_PROCESSING` and is written as UTF-16
//! with `WriteConsoleW`, so the console code page is never touched. If the
//! console refuses VT (pre-Windows 10), `open` returns `None` and the editor
//! uses cooked input.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering};
use std::task::{Context, Poll};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
    ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    ENABLE_WINDOW_INPUT, ENABLE_WRAP_AT_EOL_OUTPUT, GetConsoleMode, GetConsoleScreenBufferInfo,
    GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD, KEY_EVENT, LEFT_ALT_PRESSED,
    LEFT_CTRL_PRESSED, RIGHT_ALT_PRESSED, RIGHT_CTRL_PRESSED, ReadConsoleInputW, SHIFT_PRESSED,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode,
    WINDOW_BUFFER_SIZE_EVENT, WriteConsoleW,
};
use windows_sys::core::BOOL;

use super::Event;
use crate::keys::{KeyCode, KeyEvent, Mods};
use crate::vt::{Decoded, Pending, Report, Win32Key};

/// Whether console modes are raw (`RAW`: the statics below describe how to
/// undo that) or a restore is reading those statics (`RESTORING`). The lease
/// (`OWNED`) is released only once no restore reads them, so the next
/// session cannot rewrite them under a restore on another thread.
static ACTIVE: AtomicU8 = AtomicU8::new(IDLE);
const IDLE: u8 = 0;
const RAW: u8 = 1;
const RESTORING: u8 = 2;
/// A raw session exists (one per process at a time).
static OWNED: AtomicBool = AtomicBool::new(false);
static IN_H: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static OUT_H: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static IN_MODE: AtomicU32 = AtomicU32::new(0);
static OUT_MODE: AtomicU32 = AtomicU32::new(0);
/// The terminal was asked for VT key reporting (undo it on restore).
static VT_KEYS: AtomicBool = AtomicBool::new(false);

/// UTF-16 of an ASCII literal, at compile time.
const fn wide<const N: usize>(s: &str) -> [u16; N] {
    let b = s.as_bytes();
    assert!(b.len() == N, "length mismatch");
    let mut out = [0u16; N];
    let mut i = 0;
    while i < N {
        assert!(b[i].is_ascii(), "ASCII only");
        out[i] = b[i] as u16;
        i += 1;
    }
    out
}

/// Close any synchronized update, cursor visible.
const EXIT_SEQ: [u16; 14] = wide("\x1b[?2026l\x1b[?25h");
/// VT input: win32-input-mode, bracketed paste, kitty disambiguation,
/// `modifyOtherKeys` 2.
const VT_KEYS_ON: &str = "\x1b[?9001h\x1b[?2004h\x1b[>1u\x1b[>4;2m";
/// Their reverse.
const VT_KEYS_OFF: [u16; 27] = wide("\x1b[?9001l\x1b[?2004l\x1b[<u\x1b[>4;0m");
/// Ask whether win32-input-mode took (DECRQM), then DA1 as the end marker.
const VT_PROBE: &str = "\x1b[?9001$p\x1b[c";
/// How long to wait for the probe's replies before using records.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
/// The win32-input-mode private mode number.
const WIN32_INPUT_MODE: u32 = 9001;

/// What VT input this console gives us, probed once per [`Term`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VtInput {
    /// Not asked yet.
    Unknown,
    /// Asked; waiting for the replies until this instant.
    Probing(std::time::Instant),
    /// win32-input-mode confirmed: exact records over VT.
    Records,
    /// Not available: plain input records.
    Off,
}

/// Restore the original console modes. Idempotent; safe from any thread.
fn restore_console() {
    if ACTIVE
        .compare_exchange(RAW, RESTORING, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let out = OUT_H.load(Ordering::Acquire);
    // Input first: echo and line editing come back even if a write stalls.
    // SAFETY: handles and modes were captured from these same handles in `enter_raw`.
    unsafe {
        SetConsoleMode(
            IN_H.load(Ordering::Acquire),
            IN_MODE.load(Ordering::Acquire),
        )
    };
    // The escapes while output still interprets VT.
    if VT_KEYS.swap(false, Ordering::AcqRel) {
        let _ = write_console(out, &VT_KEYS_OFF);
    }
    let _ = write_console(out, &EXIT_SEQ);
    // SAFETY: as above.
    unsafe { SetConsoleMode(out, OUT_MODE.load(Ordering::Acquire)) };
    ACTIVE.store(IDLE, Ordering::Release);
}

/// Ctrl+Break, console close, logoff, shutdown: restore, then let the next
/// handler (ultimately `ExitProcess`) run.
unsafe extern "system" fn on_ctrl(_kind: u32) -> BOOL {
    restore_console();
    0
}

/// A standard console handle.
#[derive(Clone, Copy, Debug)]
struct Handle(HANDLE);

// SAFETY: standard handles are process-wide kernel handles that the console API
// accepts from any thread; `Handle` never closes them.
unsafe impl Send for Handle {}
// SAFETY: as above; every use is a thread-safe console call.
unsafe impl Sync for Handle {}

impl Handle {
    fn std(which: u32) -> Option<Self> {
        // SAFETY: no preconditions; the handle is borrowed for the process lifetime.
        let h = unsafe { GetStdHandle(which) };
        (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(Self(h))
    }

    /// `None` for handles that are not consoles (e.g. MSYS pty pipes).
    fn mode(self) -> Option<u32> {
        let mut mode = 0;
        // SAFETY: `mode` is a valid out-param; fails cleanly for non-console handles.
        (unsafe { GetConsoleMode(self.0, &raw mut mode) } != 0).then_some(mode)
    }

    fn set_mode(self, mode: u32) -> io::Result<()> {
        // SAFETY: a console handle and a mode mask; failure is reported, not UB.
        if unsafe { SetConsoleMode(self.0, mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn write_console(h: HANDLE, mut wide: &[u16]) -> io::Result<()> {
    // Chunked: old conhost rejects very large single writes. Frames are far smaller.
    const CHUNK: usize = 8192;
    while !wide.is_empty() {
        let mut n = wide.len().min(CHUNK);
        if n < wide.len() && (0xD800..0xDC00).contains(&wide[n - 1]) {
            n -= 1; // don't split a surrogate pair
        }
        let mut written = 0u32;
        // SAFETY: `wide[..n]` is valid for reads; `written` is a valid out-param.
        let ok = unsafe {
            WriteConsoleW(
                h,
                wide.as_ptr(),
                n as u32,
                &raw mut written,
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        wide = &wide[(written as usize).min(n)..];
    }
    Ok(())
}

/// The console, opened once per editor: handles and original modes are cached,
/// and typed-ahead input survives between lines.
pub(crate) struct Term {
    hin: Handle,
    hout: Handle,
    in_mode: u32,
    out_mode: u32,
    queue: VecDeque<Event>,
    /// High surrogate awaiting its pair.
    high: Option<u16>,
    /// UTF-16 output scratch, reused across frames.
    wide: Vec<u16>,
    /// VT input this session: record characters are terminal bytes.
    vt: bool,
    vt_input: VtInput,
    /// Those bytes, not yet decoded.
    bytes: Pending,
    /// Characters of records without a virtual key (text the host synthesized,
    /// such as a remote terminal's sequences), decoded as VT themselves.
    chars: Pending,
    /// Thread Pool wait on the input handle (signaled while input is
    /// pending), created on the first async wait.
    signaled: Option<rt::windows::HandleWait>,
}

impl std::fmt::Debug for Term {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Term")
            .field("in_mode", &self.in_mode)
            .field("out_mode", &self.out_mode)
            .field("queued", &self.queue.len())
            .finish_non_exhaustive()
    }
}

impl Term {
    /// `None` when stdin/stdout are not consoles or the console has no VT support.
    pub(crate) fn open() -> io::Result<Option<Self>> {
        let (Some(hin), Some(hout)) = (
            Handle::std(STD_INPUT_HANDLE),
            Handle::std(STD_OUTPUT_HANDLE),
        ) else {
            return Ok(None);
        };
        let (Some(in_mode), Some(out_mode)) = (hin.mode(), hout.mode()) else {
            return Ok(None);
        };
        // Probe VT output once (`enter_raw` sets it again per line), under
        // the lease: another editor's raw session must not lose its modes.
        // While one holds the console raw, VT output is on already.
        if out_mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING == 0 {
            if OWNED
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(busy());
            }
            let probed = hout.set_mode(vt_out(out_mode));
            let back = hout.set_mode(out_mode);
            OWNED.store(false, Ordering::Release);
            if probed.is_err() {
                return Ok(None);
            }
            back?;
        }
        install_ctrl_handler();
        super::install_panic_hook(restore_console);
        Ok(Some(Self {
            hin,
            hout,
            in_mode,
            out_mode,
            queue: VecDeque::new(),
            high: None,
            wide: Vec::new(),
            vt: false,
            vt_input: VtInput::Unknown,
            bytes: Pending::default(),
            chars: Pending::default(),
            signaled: None,
        }))
    }

    pub(super) fn enter_raw(&mut self) -> io::Result<()> {
        if OWNED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(busy());
        }
        // Original modes, read while we own the console: never another
        // editor's raw modes, and any change the host made since `open`.
        let (Some(in_mode), Some(out_mode)) = (self.hin.mode(), self.hout.mode()) else {
            OWNED.store(false, Ordering::Release);
            return Err(io::Error::last_os_error());
        };
        (self.in_mode, self.out_mode) = (in_mode, out_mode);
        IN_H.store(self.hin.0, Ordering::Release);
        OUT_H.store(self.hout.0, Ordering::Release);
        IN_MODE.store(self.in_mode, Ordering::Release);
        OUT_MODE.store(self.out_mode, Ordering::Release);
        ACTIVE.store(RAW, Ordering::Release);
        let mut r = self.hout.set_mode(vt_out(self.out_mode));
        // Ctrl+C as a key, resize events; VT input unless the host lacks it.
        self.vt = r.is_ok()
            && self.vt_input != VtInput::Off
            && self
                .hin
                .set_mode(self.raw_in() | ENABLE_VIRTUAL_TERMINAL_INPUT)
                .is_ok();
        if r.is_ok() && !self.vt {
            self.vt_input = VtInput::Off;
            r = self.hin.set_mode(self.raw_in());
        }
        if r.is_ok() && self.vt {
            VT_KEYS.store(true, Ordering::Release);
            r = self.write(VT_KEYS_ON);
            if r.is_ok() && self.vt_input == VtInput::Unknown {
                self.vt_input = VtInput::Probing(std::time::Instant::now() + PROBE_TIMEOUT);
                r = self.write(VT_PROBE);
            }
        }
        if r.is_err() {
            self.leave_raw();
        }
        r
    }

    /// Raw input mode without VT input: no echo, no line editing, Ctrl+C as a
    /// key, resize events.
    fn raw_in(&self) -> u32 {
        (self.in_mode
            & !(ENABLE_ECHO_INPUT
                | ENABLE_LINE_INPUT
                | ENABLE_PROCESSED_INPUT
                | ENABLE_VIRTUAL_TERMINAL_INPUT))
            | ENABLE_WINDOW_INPUT
    }

    /// The host cannot serialize records: back to plain records for good.
    fn records_only(&mut self) {
        self.vt_input = VtInput::Off;
        if self.vt {
            self.vt = false;
            if VT_KEYS.swap(false, Ordering::AcqRel) {
                let _ = write_console(self.hout.0, &VT_KEYS_OFF);
            }
            // Best effort: a console that took VT input also takes it back.
            let _ = self.hin.set_mode(self.raw_in());
        }
        // Bytes already here came as VT input (keys typed with the probe's
        // reply, a paste): decode them so, an unfinished key timing out,
        // before records take over.
        self.bytes.time_out();
        self.chars.time_out();
        let _ = self.decode_vt();
        self.bytes = Pending::default();
        self.chars = Pending::default();
    }

    #[expect(clippy::unused_self, reason = "same contract as the Unix backend")]
    pub(super) fn leave_raw(&mut self) {
        restore_console();
        // A restore on another thread (console control handler, panic hook)
        // may still read the statics: release once it is done.
        while ACTIVE.load(Ordering::Acquire) == RESTORING {
            std::thread::yield_now();
        }
        OWNED.store(false, Ordering::Release);
    }

    /// `Ready` once [`try_read`](Self::try_read) has something; otherwise a
    /// Thread Pool wait on the console input handle wakes `cx` when input
    /// arrives. No thread of ours blocks.
    pub(crate) fn poll_input(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.signaled.is_none() {
            // SAFETY: the standard input handle stays open for the process;
            // the wait never closes it.
            let h = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(self.hin.0) };
            self.signaled = Some(rt::windows::HandleWait::new(h)?);
        }
        let Some(signaled) = &self.signaled else {
            return Poll::Ready(Ok(()));
        };
        loop {
            // Key-up and focus records count as pending; `try_read` consumes them.
            if !self.queue.is_empty()
                || self.bytes.ready()
                || self.chars.ready()
                || self.pending()? > 0
            {
                return Poll::Ready(Ok(()));
            }
            if signaled.poll_signaled(cx).is_pending() {
                return Poll::Pending;
            }
        }
    }

    /// Next event if one is already available; never blocks.
    pub(crate) fn try_read(&mut self) -> io::Result<Option<Event>> {
        if self.vt {
            // An expired deadline lets a stalled key finish without new input.
            self.decode_vt()?;
        }
        loop {
            if let Some(ev) = self.queue.pop_front() {
                return Ok(Some(ev));
            }
            // Counts key-up records too; `fill` consumes them without blocking.
            if self.pending()? == 0 {
                return Ok(None);
            }
            self.fill()?;
        }
    }

    /// Input records waiting. A failure is an error, not an empty queue:
    /// the wait after it could never report it.
    fn pending(&self) -> io::Result<u32> {
        let mut n = 0;
        // SAFETY: console input handle; `n` is a valid out-param.
        if unsafe { GetNumberOfConsoleInputEvents(self.hin.0, &raw mut n) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n)
    }

    fn fill(&mut self) -> io::Result<()> {
        let mut recs = [INPUT_RECORD::default(); 64];
        loop {
            let mut n = 0u32;
            // SAFETY: `recs` is valid for `recs.len()` records; blocks until ≥ 1.
            let ok = unsafe {
                ReadConsoleInputW(self.hin.0, recs.as_mut_ptr(), recs.len() as u32, &raw mut n)
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            for rec in &recs[..n as usize] {
                self.ingest(rec);
            }
            if self.vt {
                self.decode_vt()?;
                break;
            }
            // A burst may span reads: an Enter with input already waiting behind it
            // must not be judged (Accept vs pasted newline) until the burst is in.
            if !self.queue.back().is_some_and(is_plain_enter) || self.pending()? == 0 {
                break;
            }
        }
        coalesce_paste(&mut self.queue);
        Ok(())
    }

    /// Decode the pending terminal bytes (VT input): serialized records,
    /// query replies and plain VT keys; then the synthesized characters. An
    /// unfinished key waits for more records or its [`deadline`](Self::deadline).
    fn decode_vt(&mut self) -> io::Result<()> {
        loop {
            match self.bytes.next_key()? {
                Decoded::Key(key) => self.queue.push_back(Event::Key(key)),
                Decoded::Win32(key) => self.record_key(key)?,
                Decoded::Report(report) => self.report(report),
                Decoded::Nothing => {}
                Decoded::NeedMore => break,
            }
        }
        self.decode_chars()
    }

    /// Queue the keys in the synthesized characters so far.
    fn decode_chars(&mut self) -> io::Result<()> {
        loop {
            match self.chars.next_key()? {
                Decoded::Key(key) => self.queue.push_back(Event::Key(key)),
                Decoded::Win32(_) | Decoded::Report(_) | Decoded::Nothing => {}
                Decoded::NeedMore => return Ok(()),
            }
        }
    }

    /// A key record the host serialized (win32-input-mode).
    fn record_key(&mut self, k: Win32Key) -> io::Result<()> {
        let Some((ch, repeat)) = self.typed(k) else {
            return Ok(());
        };
        if k.vk == 0 {
            // No key behind it: text the host synthesized (a remote
            // terminal's bytes, a paste), itself VT.
            push_text(&mut self.chars, ch, repeat);
        } else {
            // Text synthesized before this key goes first: an Enter must
            // see the characters typed ahead of it.
            self.decode_chars()?;
            self.queue_key(k, ch, repeat);
        }
        Ok(())
    }

    /// The character a key record types (joined across surrogate halves)
    /// and how many times; `None` for a record that types nothing: key-ups,
    /// except the Alt key-up that delivers an Alt+Numpad composition.
    fn typed(&mut self, k: Win32Key) -> Option<(Option<char>, usize)> {
        if !(k.down || k.vk == VK_MENU && k.unit != 0) {
            return None;
        }
        let Joined::Unit(ch) = join_utf16(&mut self.high, k.unit) else {
            return None;
        };
        Some((ch, usize::from(k.repeat.clamp(1, 64))))
    }

    /// Queue the key a record stands for, `repeat` times.
    fn queue_key(&mut self, k: Win32Key, ch: Option<char>, repeat: usize) {
        let key = if k.down {
            key_from_record(k.vk, ch, k.state)
        } else {
            // Alt+Numpad: the composed character alone.
            ch.map(|c| KeyEvent::plain(KeyCode::Char(c)))
        };
        if let Some(key) = key {
            self.queue
                .extend(std::iter::repeat_n(key, repeat).map(Event::Key));
        }
    }

    /// A reply to the win32-input-mode probe.
    fn report(&mut self, report: Report) {
        if !matches!(self.vt_input, VtInput::Probing(_)) {
            return;
        }
        match report {
            Report::Mode {
                mode: WIN32_INPUT_MODE,
                value: 1 | 3,
            } => self.vt_input = VtInput::Records,
            // DA1 answered first: the mode query was not understood.
            Report::Attributes
            | Report::Mode {
                mode: WIN32_INPUT_MODE,
                ..
            } => {
                self.records_only();
            }
            Report::Mode { .. } => {}
        }
    }

    /// When an unfinished VT key (lone `Esc`, split sequence) stops waiting,
    /// or the probe gives up.
    pub(crate) fn deadline(&self) -> Option<std::time::Instant> {
        let probe = match self.vt_input {
            VtInput::Probing(at) => Some(at),
            _ => None,
        };
        [self.bytes.deadline(), self.chars.deadline(), probe]
            .into_iter()
            .flatten()
            .min()
    }

    /// A deadline passed with no more input: time out what was waiting.
    pub(crate) fn expire(&mut self, now: std::time::Instant) {
        self.bytes.expire(now);
        self.chars.expire(now);
        if let VtInput::Probing(at) = self.vt_input
            && now >= at
        {
            self.records_only();
        }
    }

    fn ingest(&mut self, rec: &INPUT_RECORD) {
        match u32::from(rec.EventType) {
            KEY_EVENT => {
                // SAFETY: `EventType == KEY_EVENT` selects the `KeyEvent` member.
                let k = unsafe { rec.Event.KeyEvent };
                let k = Win32Key {
                    vk: k.wVirtualKeyCode,
                    // SAFETY: the W API fills the `UnicodeChar` member.
                    unit: unsafe { k.uChar.UnicodeChar },
                    down: k.bKeyDown != 0,
                    state: k.dwControlKeyState,
                    repeat: k.wRepeatCount,
                };
                let Some((ch, repeat)) = self.typed(k) else {
                    return;
                };
                if self.vt {
                    // The remote terminal's bytes; keys without a character
                    // (bare modifiers) carry nothing.
                    push_text(&mut self.bytes, ch, repeat);
                } else {
                    self.queue_key(k, ch, repeat);
                }
            }
            WINDOW_BUFFER_SIZE_EVENT if !matches!(self.queue.back(), Some(Event::Resize)) => {
                self.queue.push_back(Event::Resize);
            }
            _ => {}
        }
    }

    /// (columns, rows). Columns = buffer width (where the console wraps).
    pub(crate) fn size(&self) -> (usize, usize) {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: console output handle; `info` is a valid out-param.
        if unsafe { GetConsoleScreenBufferInfo(self.hout.0, &raw mut info) } == 0
            || info.dwSize.X <= 0
        {
            return (80, 24);
        }
        let rows = i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1;
        (info.dwSize.X as usize, rows.max(1) as usize)
    }

    /// One frame, transcoded into the reused UTF-16 buffer.
    pub(crate) fn write(&mut self, s: &str) -> io::Result<()> {
        self.wide.clear();
        self.wide.extend(s.encode_utf16());
        write_console(self.hout.0, &self.wide)
    }
}

/// Append `ch`, UTF-8, `repeat` times: a record's text as terminal bytes.
fn push_text(to: &mut Pending, ch: Option<char>, repeat: usize) {
    if let Some(c) = ch {
        let mut utf8 = [0; 4];
        let bytes = c.encode_utf8(&mut utf8).as_bytes();
        for _ in 0..repeat {
            to.extend(bytes);
        }
    }
}

fn busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::ResourceBusy,
        "console is already in use by another editor",
    )
}

fn vt_out(mode: u32) -> u32 {
    mode | ENABLE_PROCESSED_OUTPUT | ENABLE_WRAP_AT_EOL_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
}

fn install_ctrl_handler() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: registers a handler that only restores console modes; never removed
    // (it is a no-op while no editor is active).
    ONCE.call_once(|| unsafe {
        SetConsoleCtrlHandler(Some(on_ctrl), 1);
    });
}

/// Result of feeding one UTF-16 unit to [`join_utf16`].
#[derive(Debug, PartialEq, Eq)]
enum Joined {
    /// Skip this record: waiting for the low half, or an unpaired low half.
    Wait,
    /// The record's character, if it has one.
    Unit(Option<char>),
}

/// Pair UTF-16 surrogates across records.
fn join_utf16(high: &mut Option<u16>, unit: u16) -> Joined {
    match unit {
        0 => Joined::Unit(None),
        0xD800..=0xDBFF => {
            *high = Some(unit);
            Joined::Wait
        }
        0xDC00..=0xDFFF => match high.take() {
            Some(h) => Joined::Unit(char::decode_utf16([h, unit]).next().and_then(Result::ok)),
            None => Joined::Wait,
        },
        u => {
            *high = None;
            Joined::Unit(char::from_u32(u.into()))
        }
    }
}

// Virtual-key codes (WinUser.h), local to avoid another windows-sys feature.
const VK_BACK: u16 = 0x08;
const VK_TAB: u16 = 0x09;
const VK_RETURN: u16 = 0x0D;
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_PAUSE: u16 = 0x13;
const VK_CAPITAL: u16 = 0x14;
const VK_ESCAPE: u16 = 0x1B;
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
const VK_NUMLOCK: u16 = 0x90;
const VK_SCROLL: u16 = 0x91;

/// One key-down record → key. Pure: `vk` virtual key, `ch` its (joined) character,
/// `state` the `dwControlKeyState` bits.
fn key_from_record(vk: u16, ch: Option<char>, state: u32) -> Option<KeyEvent> {
    const MODS: [(u32, Mods); 3] = [
        (SHIFT_PRESSED, Mods::SHIFT),
        (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED, Mods::ALT),
        (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED, Mods::CTRL),
    ];
    let mods = Mods::from_flags(state, MODS);
    // Shift is already applied to a character itself.
    let char_mods = Mods::from_flags(state & !SHIFT_PRESSED, MODS);
    let (alt, ctrl) = (mods.contains(Mods::ALT), mods.contains(Mods::CTRL));
    let named = match vk {
        VK_RETURN => Some(KeyCode::Enter),
        VK_TAB => Some(KeyCode::Tab),
        VK_BACK => Some(KeyCode::Backspace),
        VK_ESCAPE => Some(KeyCode::Esc),
        VK_DELETE => Some(KeyCode::Delete),
        VK_LEFT => Some(KeyCode::Left),
        VK_RIGHT => Some(KeyCode::Right),
        VK_UP => Some(KeyCode::Up),
        VK_DOWN => Some(KeyCode::Down),
        VK_PRIOR => Some(KeyCode::PageUp),
        VK_NEXT => Some(KeyCode::PageDown),
        VK_HOME => Some(KeyCode::Home),
        VK_END => Some(KeyCode::End),
        VK_SHIFT | VK_CONTROL | VK_MENU | VK_PAUSE | VK_CAPITAL | VK_LWIN | VK_RWIN | VK_APPS
        | VK_NUMLOCK | VK_SCROLL => return None,
        _ => None,
    };
    if let Some(code) = named {
        return Some(KeyEvent::new(code, mods));
    }
    let printable = ch.filter(|c| !c.is_control());
    // AltGr (reported as Right Alt + Left Ctrl) or Ctrl+Alt producing a character:
    // the character is the key.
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
    // Ctrl+[ \ ] ^ _ etc. arrive as C0 controls with no letter VK.
    match ch {
        Some(c @ '\x00'..='\x1f') if ctrl => {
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

fn is_plain_enter(ev: &Event) -> bool {
    matches!(ev, Event::Key(KeyEvent { code: KeyCode::Enter, mods }) if mods.is_empty())
}

/// The text a plain text key (char, Enter, Tab) contributes to a paste.
fn paste_char(ev: &Event) -> Option<char> {
    let Event::Key(KeyEvent { code, mods }) = ev else {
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

/// Plain text keys (chars, Enter, Tab) that arrived in one burst are a paste: a
/// person cannot land two keys inside one console read, and taking the burst's
/// Enters as Accept would submit half of a multi-line paste. A final Enter that
/// ends the burst stays a key, so typed-ahead `text⏎` still submits. Rewrites
/// `queue` in place.
fn coalesce_paste(queue: &mut VecDeque<Event>) {
    if queue.iter().filter_map(paste_char).nth(1).is_none() {
        return;
    }
    let trailing_enter = if queue.back().is_some_and(is_plain_enter) {
        queue.pop_back()
    } else {
        None
    };
    // A run of text keys; `first` is its first event, kept in case the run is a
    // single key (not a paste).
    let mut run = String::new();
    let mut first = None;
    let flush = |queue: &mut VecDeque<Event>, run: &mut String, first: &mut Option<Event>| {
        let first = first.take();
        if run.chars().nth(1).is_some() {
            let text = std::mem::take(run);
            queue.push_back(Event::Key(KeyEvent::plain(KeyCode::Paste(text))));
        } else {
            run.clear();
            queue.extend(first);
        }
    };
    for _ in 0..queue.len() {
        let Some(ev) = queue.pop_front() else { break };
        if let Some(c) = paste_char(&ev) {
            run.push(c);
            first.get_or_insert(ev);
        } else {
            flush(queue, &mut run, &mut first);
            queue.push_back(ev);
        }
    }
    flush(queue, &mut run, &mut first);
    queue.extend(trailing_enter);
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    /// A console that is never read: VT decoding of already-buffered bytes.
    fn vt_term() -> Term {
        Term {
            hin: Handle(std::ptr::null_mut()),
            hout: Handle(std::ptr::null_mut()),
            in_mode: 0,
            out_mode: 0,
            queue: VecDeque::new(),
            high: None,
            wide: Vec::new(),
            vt: true,
            vt_input: VtInput::Records,
            bytes: Pending::default(),
            chars: Pending::default(),
            signaled: None,
        }
    }

    fn key_down(unit: u16, repeat: u16) -> INPUT_RECORD {
        let mut rec = INPUT_RECORD {
            EventType: KEY_EVENT as u16,
            ..INPUT_RECORD::default()
        };
        rec.Event.KeyEvent = windows_sys::Win32::System::Console::KEY_EVENT_RECORD {
            bKeyDown: 1,
            wRepeatCount: repeat,
            ..Default::default()
        };
        rec.Event.KeyEvent.uChar.UnicodeChar = unit;
        rec
    }

    fn feed(t: &mut Term, s: &str) {
        for u in s.encode_utf16() {
            t.ingest(&key_down(u, 1));
        }
        t.decode_vt().expect("complete input");
    }

    fn keys(t: &mut Term) -> Vec<KeyEvent> {
        t.queue
            .drain(..)
            .filter_map(|e| match e {
                Event::Key(k) => Some(k),
                Event::Resize => None,
            })
            .collect()
    }

    /// Serialized records keep exact modifiers; records without a virtual
    /// key are text decoded as VT (a remote terminal's sequences).
    #[test]
    fn win32_records_and_synthesized_text() {
        let mut t = vt_term();
        feed(
            &mut t,
            "\x1b[13;28;13;1;16;1_\x1b[13;28;13;0;16;1_\x1b[88;45;120;1;2;1_\x1b[37;75;0;1;264;1_\x1b[81;16;64;1;9;1_",
        );
        assert_eq!(
            keys(&mut t),
            [
                KeyEvent::new(KeyCode::Enter, Mods::SHIFT),
                KeyEvent::new(KeyCode::Char('x'), Mods::ALT),
                KeyEvent::new(KeyCode::Left, Mods::CTRL),
                KeyEvent::plain(KeyCode::Char('@')),
            ],
            "key-ups skipped; AltGr is the character"
        );
        // vk 0: ESC [ 1 3 ; 2 u typed as characters by the host.
        let mut text = String::new();
        for c in "\x1b[13;2u".chars() {
            let _ = write!(text, "\x1b[0;0;{};1;0;1_", u32::from(c));
        }
        feed(&mut t, &text);
        assert_eq!(keys(&mut t), [KeyEvent::new(KeyCode::Enter, Mods::SHIFT)]);
    }

    /// A restore takes the raw state once and hands it back idle; a second
    /// one is a no-op (no handles here: the console calls just fail).
    #[test]
    fn restore_runs_once_per_raw_session() {
        ACTIVE.store(RAW, Ordering::Release);
        restore_console();
        assert_eq!(ACTIVE.load(Ordering::Acquire), IDLE);
        ACTIVE.store(RESTORING, Ordering::Release);
        restore_console();
        assert_eq!(
            ACTIVE.load(Ordering::Acquire),
            RESTORING,
            "a restore in progress is left alone"
        );
        ACTIVE.store(IDLE, Ordering::Release);
    }

    /// Synthesized text and physical keys keep their arrival order.
    #[test]
    fn synthesized_text_precedes_a_later_key() {
        let mut t = vt_term();
        // vk 0 'a', then a physical Enter down, in one batch.
        feed(&mut t, "\x1b[0;0;97;1;0;1_\x1b[13;28;13;1;0;1_");
        assert_eq!(
            keys(&mut t),
            [
                KeyEvent::plain(KeyCode::Char('a')),
                KeyEvent::plain(KeyCode::Enter)
            ]
        );
    }

    #[test]
    fn probe_confirms_or_falls_back() {
        let mut t = vt_term();
        t.vt_input = VtInput::Probing(std::time::Instant::now() + PROBE_TIMEOUT);
        feed(&mut t, "\x1b[?9001;1$y\x1b[?61;1c");
        assert_eq!(
            t.vt_input,
            VtInput::Records,
            "confirmed; DA1 after is ignored"
        );

        let mut t = vt_term();
        t.vt_input = VtInput::Probing(std::time::Instant::now() + PROBE_TIMEOUT);
        feed(&mut t, "\x1b[?61;1c");
        assert_eq!(t.vt_input, VtInput::Off, "DA1 first: no win32-input-mode");
        assert!(!t.vt);

        // Keys typed behind the reply that ends the probe still count.
        let mut t = vt_term();
        t.vt_input = VtInput::Probing(std::time::Instant::now() + PROBE_TIMEOUT);
        feed(&mut t, "\x1b[?61;1cab");
        assert_eq!(
            keys(&mut t),
            [
                KeyEvent::plain(KeyCode::Char('a')),
                KeyEvent::plain(KeyCode::Char('b'))
            ]
        );

        let mut t = vt_term();
        t.vt_input = VtInput::Probing(std::time::Instant::now());
        assert!(t.deadline().is_some());
        t.expire(std::time::Instant::now());
        assert_eq!(t.vt_input, VtInput::Off, "no reply in time");
    }

    /// Raw VT from the host (no win32-input-mode): kitty
    /// Shift+Enter and bracketed paste come through the shared VT decoder,
    /// surrogate pairs and repeat counts included.
    #[test]
    fn vt_input_decodes_terminal_sequences() {
        let mut t = vt_term();
        let units: Vec<u16> = "\x1b[13;2u\x1b[200~a\r\nb😀\x1b[201~"
            .encode_utf16()
            .collect();
        for &u in &units {
            t.ingest(&key_down(u, 1));
        }
        t.ingest(&key_down(u16::from(b'x'), 3));
        t.decode_vt()
            .expect("complete sequences need no console read");
        let keys: Vec<KeyEvent> = t
            .queue
            .drain(..)
            .map(|e| match e {
                Event::Key(k) => k,
                Event::Resize => panic!("unexpected resize"),
            })
            .collect();
        assert_eq!(
            keys,
            [
                KeyEvent::new(KeyCode::Enter, Mods::SHIFT),
                KeyEvent::plain(KeyCode::Paste("a\nb😀".into())),
                KeyEvent::plain(KeyCode::Char('x')),
                KeyEvent::plain(KeyCode::Char('x')),
                KeyEvent::plain(KeyCode::Char('x')),
            ]
        );
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "compared with `key_from_record` results"
    )]
    fn k(code: KeyCode, mods: Mods) -> Option<KeyEvent> {
        Some(KeyEvent::new(code, mods))
    }

    #[test]
    fn named_keys_keep_all_modifiers() {
        assert_eq!(
            key_from_record(VK_RETURN, Some('\r'), 0),
            k(KeyCode::Enter, Mods::NONE)
        );
        assert_eq!(
            key_from_record(VK_RETURN, Some('\r'), SHIFT_PRESSED),
            k(KeyCode::Enter, Mods::SHIFT)
        );
        assert_eq!(
            key_from_record(VK_RETURN, Some('\n'), LEFT_CTRL_PRESSED),
            k(KeyCode::Enter, Mods::CTRL)
        );
        assert_eq!(
            key_from_record(VK_LEFT, None, RIGHT_CTRL_PRESSED | SHIFT_PRESSED),
            k(KeyCode::Left, Mods::CTRL | Mods::SHIFT)
        );
        assert_eq!(
            key_from_record(VK_BACK, Some('\x7f'), LEFT_CTRL_PRESSED),
            k(KeyCode::Backspace, Mods::CTRL)
        );
        assert_eq!(
            key_from_record(VK_ESCAPE, Some('\x1b'), 0),
            k(KeyCode::Esc, Mods::NONE)
        );
        assert_eq!(key_from_record(VK_SHIFT, None, SHIFT_PRESSED), None);
        assert_eq!(key_from_record(0x70 /* F1 */, None, 0), None);
    }

    #[test]
    fn characters_and_chords() {
        // Shift folds into the character.
        assert_eq!(
            key_from_record(0x41, Some('A'), SHIFT_PRESSED),
            k(KeyCode::Char('A'), Mods::NONE)
        );
        // Ctrl+C / Ctrl+Z are keys, not signals or EOF.
        assert_eq!(
            key_from_record(0x43, Some('\x03'), LEFT_CTRL_PRESSED),
            k(KeyCode::Char('c'), Mods::CTRL)
        );
        assert_eq!(
            key_from_record(0x5A, Some('\x1a'), LEFT_CTRL_PRESSED),
            k(KeyCode::Char('z'), Mods::CTRL)
        );
        assert_eq!(
            key_from_record(0x46, Some('f'), LEFT_ALT_PRESSED),
            k(KeyCode::Char('f'), Mods::ALT)
        );
        // AltGr+Q on a German layout → '@', no modifiers.
        assert_eq!(
            key_from_record(0x51, Some('@'), RIGHT_ALT_PRESSED | LEFT_CTRL_PRESSED),
            k(KeyCode::Char('@'), Mods::NONE)
        );
        // Ctrl+Alt+letter without a character stays a chord.
        assert_eq!(
            key_from_record(0x42, None, LEFT_ALT_PRESSED | LEFT_CTRL_PRESSED),
            k(KeyCode::Char('b'), Mods::ALT | Mods::CTRL)
        );
        // Ctrl+Space, Ctrl+] (no letter VK).
        assert_eq!(
            key_from_record(0x20, Some(' '), LEFT_CTRL_PRESSED),
            k(KeyCode::Char(' '), Mods::CTRL)
        );
        assert_eq!(
            key_from_record(0xDD, Some('\x1d'), LEFT_CTRL_PRESSED),
            k(KeyCode::Char(']'), Mods::CTRL)
        );
        // Dead key: no character yet.
        assert_eq!(key_from_record(0xDE, None, 0), None);
    }

    #[test]
    fn surrogate_pairs_join() {
        let mut high = None;
        assert_eq!(join_utf16(&mut high, 0xD83D), Joined::Wait);
        assert_eq!(join_utf16(&mut high, 0xDC4D), Joined::Unit(Some('👍')));
        assert_eq!(join_utf16(&mut high, 0xDC4D), Joined::Wait, "unpaired low");
        assert_eq!(
            join_utf16(&mut high, u16::from(b'a')),
            Joined::Unit(Some('a'))
        );
        assert_eq!(join_utf16(&mut high, 0), Joined::Unit(None));
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::plain(code))
    }

    fn summary(q: &VecDeque<Event>) -> Vec<String> {
        q.iter().map(|e| format!("{e:?}")).collect()
    }

    #[test]
    fn bursts_become_pastes() {
        let mut q: VecDeque<Event> = [
            key(KeyCode::Char('a')),
            key(KeyCode::Enter),
            key(KeyCode::Char('b')),
            key(KeyCode::Tab),
            key(KeyCode::Char('c')),
        ]
        .into();
        coalesce_paste(&mut q);
        assert_eq!(
            summary(&q),
            summary(&[key(KeyCode::Paste("a\nb\tc".into()))].into())
        );

        // Trailing Enter submits; a lone key stays a key; non-text splits runs.
        let mut q: VecDeque<Event> = [
            key(KeyCode::Char('x')),
            key(KeyCode::Left),
            key(KeyCode::Char('l')),
            key(KeyCode::Char('s')),
            key(KeyCode::Enter),
        ]
        .into();
        coalesce_paste(&mut q);
        let want: VecDeque<Event> = [
            key(KeyCode::Char('x')),
            key(KeyCode::Left),
            key(KeyCode::Paste("ls".into())),
            key(KeyCode::Enter),
        ]
        .into();
        assert_eq!(summary(&q), summary(&want));

        // A single typed key is untouched.
        let mut q: VecDeque<Event> = [key(KeyCode::Enter)].into();
        coalesce_paste(&mut q);
        assert_eq!(summary(&q), summary(&[key(KeyCode::Enter)].into()));
    }
}
