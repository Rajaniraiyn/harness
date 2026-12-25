//! Windows console: console input/output modes, VT output, input as
//! `ReadConsoleInputExW` records.
//!
//! Records mode: key records are decoded with [`vt::win32::Records`] and a
//! burst of text keys read together becomes a paste
//! ([`vt::win32::coalesce_paste`]) → [`TermEvent::Inputs`].
//!
//! VT input mode (`ENABLE_VIRTUAL_TERMINAL_INPUT`): record characters are
//! terminal bytes → [`TermEvent::Bytes`] for the app's `vt::Decoder` (which
//! also decodes win32-input-mode records and host-synthesized text). Whether
//! the host serializes key records (`?9001`) is asked, not guessed: on the
//! first raw entry `CSI ? 9001 $ p CSI c` is written; `?9001;1$y`/`;3$y`
//! keeps VT input, DA1 first, another value or no answer within 500 ms
//! switches to records for good (bytes read meanwhile are decoded here with
//! a time-out and delivered as inputs).
//!
//! The thread that runs the program waits for the console input handle itself
//! ([`rt::windows::poll_signaled`]). Each call to the
//! console asks another process, which is most of what a key costs: so one
//! read tells too that nothing is left, and that the size is what it was.
//! Output is UTF-16 through `WriteConsoleW` (the code page is never touched).
//! `SetConsoleCtrlHandler` restores on Ctrl+Break, close, logoff and
//! shutdown; an exception nobody handles restores too. Release builds have no
//! panic messages: there a panic is an illegal instruction, and the filter
//! says what can be said.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::File;
use std::future::Future as _;
use std::io::{self, Write as _};
use std::mem::ManuallyDrop;
use std::os::windows::io::FromRawHandle as _;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use os::{Modes, Size, TermEvent, Terminal};
use vt::Input;
use vt::win32::{KeyRecord, Records, coalesce_paste, wants_more};
use windows_sys::Win32::Foundation::{
    EXCEPTION_BREAKPOINT, EXCEPTION_ILLEGAL_INSTRUCTION, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Globalization::{CP_UTF8, MultiByteToWideChar};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_PROCESSED_OUTPUT,
    ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WINDOW_INPUT,
    ENABLE_WRAP_AT_EOL_OUTPUT, GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle,
    INPUT_RECORD, KEY_EVENT, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleCtrlHandler, SetConsoleMode, WINDOW_BUFFER_SIZE_EVENT, WriteConsoleW,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
};
use windows_sys::core::BOOL;

use crate::lease::{Lease, Op, Slot};
use crate::piped::Piped;
use crate::probe;

/// How long the probe waits for the host's replies.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// win32-input-mode off, written when the probe falls back to records.
const WIN32_INPUT_OFF: &[u8] = ansi::seq![ansi::Seq::Reset(ansi::Mode::Win32Input)];
/// Units per `WriteConsoleW` (old conhost rejects very large writes).
const CHUNK: usize = 8192;

/// How long the size counts as known after a read that would have told of
/// another.
const FRESH: Duration = Duration::from_millis(1);
/// Records per read.
const RECORDS: usize = 64;

/// `ReadConsoleInputExW`: return at once if nothing is there.
const CONSOLE_READ_NOWAIT: u16 = 2;

// (In every Windows there is, but not in the metadata of `windows-sys`.)
#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    fn ReadConsoleInputExW(
        input: HANDLE,
        records: *mut INPUT_RECORD,
        len: u32,
        read: *mut u32,
        flags: u16,
    ) -> BOOL;
}

/// What the control handler, the exception filter and the panic hook need to give the console back.
struct Shared {
    lease: Lease,
    in_h: AtomicPtr<c_void>,
    out_h: AtomicPtr<c_void>,
    in_mode: AtomicU32,
    out_mode: AtomicU32,
    /// `Modes::restore`, as UTF-16.
    restore: Slot<Vec<u16>>,
}

static SHARED: Shared = Shared {
    lease: Lease::new(),
    in_h: AtomicPtr::new(std::ptr::null_mut()),
    out_h: AtomicPtr::new(std::ptr::null_mut()),
    in_mode: AtomicU32::new(0),
    out_mode: AtomicU32::new(0),
    restore: Slot::new(Vec::new()),
};

/// Input mode first (echo and line editing come back even if a write
/// stalls), the restore bytes while output still interprets VT, then the
/// output mode.
///
/// # Safety
/// The caller moved the lease from `RAW` to `RESTORING` or `FATAL`.
unsafe fn put_back(sh: &Shared) -> io::Result<()> {
    let input = Handle(sh.in_h.load(Ordering::Acquire));
    let out = Handle(sh.out_h.load(Ordering::Acquire));
    let input = input.set_mode(sh.in_mode.load(Ordering::Acquire));
    // SAFETY: per the contract, no writer exists while we read.
    let bytes = write_console(out.0, unsafe { sh.restore.get() });
    let output = out.set_mode(sh.out_mode.load(Ordering::Acquire));
    input.and(bytes).and(output)
}

/// Restore if raw; idempotent; safe from any thread.
fn restore() -> io::Result<()> {
    let mut r = Ok(());
    // SAFETY: `Lease::restore` runs this holding `RESTORING`.
    SHARED.lease.restore(|| r = unsafe { put_back(&SHARED) });
    r
}

/// The process ends: take the lease for good and put the console back.
fn fatal_restore() {
    if SHARED.lease.fatal() {
        // SAFETY: we moved the lease to `FATAL`.
        let _ = unsafe { put_back(&SHARED) };
    }
}

/// A crash: give the console back, then let the system have it.
unsafe extern "system" fn on_fault(info: *const EXCEPTION_POINTERS) -> i32 {
    fatal_restore();
    // SAFETY: the system passes a valid pointer.
    let record = unsafe { (*info).ExceptionRecord };
    // SAFETY: and there is one in it.
    let code = unsafe { (*record).ExceptionCode };
    // What a panic raises under `panic=immediate-abort`, on x86 and Arm.
    if matches!(code, EXCEPTION_ILLEGAL_INSTRUCTION | EXCEPTION_BREAKPOINT)
        && let Some(stderr) = Handle::std(STD_ERROR_HANDLE)
    {
        // SAFETY: open, and not closed here. (Not `std::io::stderr`, whose
        // lock this thread may hold.)
        let mut stderr = ManuallyDrop::new(unsafe { File::from_raw_handle(stderr.0) });
        let _ = stderr.write_all(crate::PANICKED);
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// Close, logoff, shutdown end the process after the handlers: take the
/// lease for good. Ctrl+C / Ctrl+Break may be handled by someone else and the
/// process may go on: a plain restore.
unsafe extern "system" fn on_ctrl(kind: u32) -> BOOL {
    if matches!(
        kind,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        fatal_restore();
    } else {
        let _ = restore();
    }
    // Let the next handler (ultimately `ExitProcess`) run.
    0
}

fn install_handlers() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: registers a handler that only restores console modes; never
        // removed (a no-op while no session is raw).
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
        // (Where a panic is a trap no hook runs, and `take_hook` alone would
        // put std's own in the program.)
        #[cfg(not(panic = "immediate-abort"))]
        {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let _ = restore();
                prev(info);
            }));
        }
    });
}

/// A standard console handle (never closed).
#[derive(Clone, Copy, Debug)]
struct Handle(HANDLE);

// SAFETY: standard handles are process-wide kernel handles the console API
// accepts from any thread; `Handle` never closes them.
unsafe impl Send for Handle {}
// SAFETY: as above.
unsafe impl Sync for Handle {}

impl Handle {
    fn std(which: u32) -> Option<Self> {
        // SAFETY: no preconditions; the handle is borrowed for the process lifetime.
        let h = unsafe { GetStdHandle(which) };
        (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(Self(h))
    }

    /// `None` for handles that are not consoles (pipes, files, MSYS ptys).
    fn mode(self) -> Option<u32> {
        let mut mode = 0;
        // SAFETY: valid out-param; fails cleanly for non-console handles.
        (unsafe { GetConsoleMode(self.0, &raw mut mode) } != 0).then_some(mode)
    }

    fn set_mode(self, mode: u32) -> io::Result<()> {
        // SAFETY: a console handle and a mode mask; failure is reported.
        let done = unsafe { SetConsoleMode(self.0, mode) };
        (done != 0).ok_or_else(io::Error::last_os_error)
    }
}

/// `bytes`, which are UTF-8, as the console takes them; U+FFFD for what is not.
/// (By the system: `encode_utf16`, a unit at a time, was a third of what a
/// streamed reply costs its terminal.)
fn widen(bytes: &[u8], wide: &mut Vec<u16>) {
    wide.clear();
    // No byte makes more than one unit.
    wide.reserve(bytes.len());
    let room = bytes.len() as i32;
    // SAFETY: valid for `room` bytes, and for `room` units.
    let n =
        unsafe { MultiByteToWideChar(CP_UTF8, 0, bytes.as_ptr(), room, wide.as_mut_ptr(), room) };
    // SAFETY: so many were written.
    unsafe { wide.set_len(n as usize) };
}

fn write_console(h: HANDLE, mut wide: &[u16]) -> io::Result<()> {
    while !wide.is_empty() {
        let n = probe::chunk_end(wide, CHUNK);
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
        (ok != 0).ok_or_else(io::Error::last_os_error)?;
        (written != 0).ok_or(io::ErrorKind::WriteZero)?;
        wide = &wide[(written as usize).min(n)..];
    }
    Ok(())
}

fn vt_out(mode: u32) -> u32 {
    mode | ENABLE_PROCESSED_OUTPUT | ENABLE_WRAP_AT_EOL_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
}

/// Raw input without VT input: no echo, no line editing, Ctrl+C as a key,
/// resize events.
fn raw_in(mode: u32) -> u32 {
    (mode
        & !(ENABLE_ECHO_INPUT
            | ENABLE_LINE_INPUT
            | ENABLE_PROCESSED_INPUT
            | ENABLE_VIRTUAL_TERMINAL_INPUT))
        | ENABLE_WINDOW_INPUT
}

fn busy() -> io::Error {
    os::error(
        io::ErrorKind::ResourceBusy,
        "the console is already in raw mode for another editor",
    )
}

/// What VT input this console gives us.
#[derive(Debug)]
enum Probe {
    /// Not asked yet.
    Unknown,
    /// Asked: bytes read since, and the deadline.
    Probing { bytes: Vec<u8>, deadline: rt::Sleep },
    /// win32-input-mode confirmed: VT input.
    Confirmed,
    /// Not available: plain records.
    Off,
}

pub(crate) struct Console {
    hin: Handle,
    hout: Handle,
    raw: bool,
    /// VT input this session.
    vt: bool,
    probe: Probe,
    records: Records,
    /// Events read but not yet returned.
    queue: VecDeque<TermEvent>,
    /// UTF-16 output scratch, reused across frames.
    wide: Vec<u16>,
    /// The size last reported (resize events are deduplicated).
    size: Size,
    /// The window shows the whole buffer: no change of its size without an
    /// event. (Not with a buffer to scroll in: that keeps its height.)
    whole: bool,
    /// When all events were read that could tell of another size.
    sized: Option<rt::Instant>,
}

impl std::fmt::Debug for Console {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Console")
            .field("raw", &self.raw)
            .field("vt", &self.vt)
            .field("probe", &self.probe)
            .field("queued", &self.queue.len())
            .finish_non_exhaustive()
    }
}

/// stdin/stdout: the console if both are one, else the non-interactive
/// fallback.
///
/// # Errors
/// Another session holds the console, or it refuses its own mode.
pub fn open() -> io::Result<Box<dyn Terminal>> {
    // SAFETY: a filter that is safe from any thread.
    unsafe { SetUnhandledExceptionFilter(Some(on_fault)) };
    Ok(match Console::open()? {
        Some(console) => Box::new(console),
        None => Box::new(Piped::new(std::io::stdin(), std::io::stdout())),
    })
}

impl Console {
    /// The one behind the standard handles, if they are one that can show an
    /// editor.
    fn open() -> io::Result<Option<Self>> {
        let (Some(hin), Some(hout)) = (
            Handle::std(STD_INPUT_HANDLE),
            Handle::std(STD_OUTPUT_HANDLE),
        ) else {
            return Ok(None);
        };
        let (Some(_), Some(out_mode)) = (hin.mode(), hout.mode()) else {
            return Ok(None);
        };
        // Probe VT output once, under the lease (a raw session elsewhere must not
        // lose its modes; while one is raw, VT output is on already).
        if out_mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING == 0 {
            if SHARED.lease.apply(Op::Claim).is_none() {
                return Err(busy());
            }
            let probed = hout.set_mode(vt_out(out_mode));
            let back = hout.set_mode(out_mode);
            SHARED.lease.release();
            if probed.is_err() {
                // Pre-Windows 10 console: no VT output, so no editor.
                return Ok(None);
            }
            back?;
        }
        Ok(Some(Self {
            hin,
            hout,
            raw: false,
            vt: false,
            probe: Probe::Unknown,
            records: Records::new(),
            queue: VecDeque::new(),
            wide: Vec::new(),
            size: Size::FALLBACK,
            whole: false,
            sized: None,
        }))
    }

    /// Columns = buffer width (where the console wraps), rows = window
    /// height; and whether that is all of the buffer.
    fn ask_size(&self) -> (Size, bool) {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: console output handle; `info` is a valid out-param.
        if unsafe { GetConsoleScreenBufferInfo(self.hout.0, &raw mut info) } == 0
            || info.dwSize.X <= 0
        {
            return (Size::FALLBACK, false);
        }
        let rows = i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1;
        let size = Size::new(info.dwSize.X as u16, u16::try_from(rows).unwrap_or(0));
        (size, rows == i32::from(info.dwSize.Y))
    }

    fn apply(&mut self, in_mode: u32, out_mode: u32, enable: &[u8]) -> io::Result<()> {
        self.hout.set_mode(vt_out(out_mode))?;
        // Ctrl+C as a key, resize events; VT input unless known absent.
        self.vt = !matches!(self.probe, Probe::Off)
            && self
                .hin
                .set_mode(raw_in(in_mode) | ENABLE_VIRTUAL_TERMINAL_INPUT)
                .is_ok();
        if !self.vt {
            self.probe = Probe::Off;
            self.hin.set_mode(raw_in(in_mode))?;
        }
        self.write(enable)?;
        if self.vt && matches!(self.probe, Probe::Unknown) {
            self.probe = Probe::Probing {
                bytes: Vec::new(),
                deadline: rt::sleep(PROBE_TIMEOUT),
            };
            self.write(vt::modes::PROBE_WIN32_INPUT)?;
        }
        Ok(())
    }

    /// The host cannot serialize records: plain records for good. Bytes
    /// already here came as VT input (keys typed with the probe's reply):
    /// decode them, timing out an unfinished key.
    fn records_only(&mut self, bytes: &[u8]) {
        self.probe = Probe::Off;
        if self.vt {
            self.vt = false;
            let _ = self.write(WIN32_INPUT_OFF);
            // Best effort: a console that took VT input also takes it back.
            if let Some(mode) = self.hin.mode() {
                let _ = self.hin.set_mode(raw_in(mode));
            }
        }
        let mut d = vt::Decoder::new();
        d.extend(bytes);
        d.time_out();
        let mut inputs = Vec::new();
        while let vt::Step::Input(i) = d.next(Duration::ZERO) {
            if !matches!(i, Input::Report(_)) {
                inputs.push(i);
            }
        }
        if !inputs.is_empty() {
            self.queue.push_back(TermEvent::Inputs(inputs));
        }
    }

    /// Read what there is, if anything (never blocks).
    fn fill(&mut self) -> io::Result<()> {
        let mut recs = [INPUT_RECORD::default(); RECORDS];
        let mut inputs = Vec::new();
        let mut bytes = Vec::new();
        let mut drained;
        loop {
            let mut n = 0u32;
            // SAFETY: `recs` is valid for `RECORDS` records, `n` a valid
            // out-param; returns at once.
            let ok = unsafe {
                ReadConsoleInputExW(
                    self.hin.0,
                    recs.as_mut_ptr(),
                    RECORDS as u32,
                    &raw mut n,
                    CONSOLE_READ_NOWAIT,
                )
            };
            (ok != 0).ok_or_else(io::Error::last_os_error)?;
            drained = (n as usize) < RECORDS;
            for rec in &recs[..(n as usize).min(RECORDS)] {
                match u32::from(rec.EventType) {
                    KEY_EVENT => {
                        // SAFETY: `EventType == KEY_EVENT` selects the `KeyEvent` member.
                        let k = unsafe { rec.Event.KeyEvent };
                        let k = KeyRecord {
                            key_down: k.bKeyDown != 0,
                            repeat: k.wRepeatCount,
                            virtual_key: k.wVirtualKeyCode,
                            scan_code: k.wVirtualScanCode,
                            // SAFETY: the W API fills the `UnicodeChar` member.
                            unit: unsafe { k.uChar.UnicodeChar },
                            control_state: k.dwControlKeyState,
                        };
                        if self.vt {
                            if let Some((c, repeat)) = self.records.text(&k) {
                                let mut utf8 = [0; 4];
                                let s = c.encode_utf8(&mut utf8).as_bytes();
                                for _ in 0..repeat {
                                    bytes.extend_from_slice(s);
                                }
                            }
                        } else {
                            self.records.push(&k, &mut inputs);
                        }
                    }
                    WINDOW_BUFFER_SIZE_EVENT => {
                        self.flush(&mut inputs, &mut bytes);
                        let size;
                        (size, self.whole) = self.ask_size();
                        if size != self.size {
                            self.size = size;
                            self.queue.push_back(TermEvent::Resize(size));
                        }
                    }
                    _ => {}
                }
            }
            // A burst may span reads: an Enter with input behind it must not
            // be judged (Accept vs pasted newline) until the burst is in.
            if self.vt || !wants_more(&inputs, n > 0) {
                break;
            }
        }
        self.sized = (self.whole && drained).then(rt::now);
        self.flush(&mut inputs, &mut bytes);
        Ok(())
    }

    /// Queue what one read produced, in order.
    fn flush(&mut self, inputs: &mut Vec<Input>, bytes: &mut Vec<u8>) {
        if !inputs.is_empty() {
            let mut batch = std::mem::take(inputs);
            coalesce_paste(&mut batch);
            self.queue.push_back(TermEvent::Inputs(batch));
        }
        if bytes.is_empty() {
            return;
        }
        let bytes = std::mem::take(bytes);
        let Probe::Probing { bytes: seen, .. } = &mut self.probe else {
            self.queue.push_back(TermEvent::Bytes(bytes));
            return;
        };
        seen.extend_from_slice(&bytes);
        let Some(confirmed) = probe::answer(seen) else {
            return;
        };
        let seen = std::mem::take(seen);
        if confirmed {
            // The replies go to the app's decoder too (as reports).
            self.probe = Probe::Confirmed;
            self.queue.push_back(TermEvent::Bytes(seen));
        } else {
            self.records_only(&seen);
        }
    }
}

impl Terminal for Console {
    fn is_interactive(&self) -> bool {
        true
    }

    fn size(&self) -> Size {
        match self.sized {
            Some(at) if rt::now() < at + FRESH => self.size,
            _ => self.ask_size().0,
        }
    }

    fn enter_raw(&mut self, modes: Modes) -> io::Result<()> {
        if self.raw {
            return Ok(());
        }
        if SHARED.lease.apply(Op::Claim).is_none() {
            return Err(busy());
        }
        // Modes read while we own the console: never another session's raw modes.
        let (Some(in_mode), Some(out_mode)) = (self.hin.mode(), self.hout.mode()) else {
            let e = io::Error::last_os_error();
            SHARED.lease.release();
            return Err(e);
        };
        SHARED.in_h.store(self.hin.0, Ordering::Release);
        SHARED.out_h.store(self.hout.0, Ordering::Release);
        SHARED.in_mode.store(in_mode, Ordering::Release);
        SHARED.out_mode.store(out_mode, Ordering::Release);
        let mut restore = Vec::new();
        widen(modes.restore, &mut restore);
        // SAFETY: we hold `CLAIMED`: no restore reads the slot until `RAW`.
        unsafe { SHARED.restore.set(restore) };
        install_handlers();
        let _ = SHARED.lease.apply(Op::Publish);
        self.raw = true;
        (self.size, self.whole) = self.ask_size();
        let r = self.apply(in_mode, out_mode, modes.enable);
        if r.is_err() {
            let _ = self.leave_raw();
        }
        r
    }

    fn leave_raw(&mut self) -> io::Result<()> {
        if !self.raw {
            return Ok(());
        }
        self.raw = false;
        // An unanswered probe is asked again next session.
        if matches!(self.probe, Probe::Probing { .. }) {
            self.probe = Probe::Unknown;
        }
        let r = restore();
        SHARED.lease.release();
        r
    }

    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<TermEvent>> {
        loop {
            if let Some(ev) = self.queue.pop_front() {
                return Poll::Ready(Ok(ev));
            }
            if let Probe::Probing { bytes, deadline } = &mut self.probe
                && std::pin::Pin::new(deadline).poll(cx).is_ready()
            {
                let bytes = std::mem::take(bytes);
                self.records_only(&bytes);
                continue;
            }
            // SAFETY: the standard input handle stays open for the process.
            let hin = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(self.hin.0) };
            ready!(rt::windows::poll_signaled(hin, cx));
            // (Of key-ups and focus records nothing comes.)
            if let Err(e) = self.fill() {
                return Poll::Ready(Err(e));
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        widen(bytes, &mut self.wide);
        let written = write_console(self.hout.0, &self.wide);
        // (A long session is painted at once when it is opened.)
        self.wide.clear();
        self.wide.shrink_to(CHUNK);
        written
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.leave_raw();
    }
}

#[cfg(test)]
mod tests {
    /// The system reads UTF-8, broken or not, as std does, but for how many
    /// U+FFFD stand for one broken place.
    #[test]
    fn widens_as_std_does() {
        let mut wide = vec![7; 3];
        // Whole, cut short, a lone byte, a surrogate, too long a form.
        for text in [
            &b""[..],
            "a\u{e9}\u{20ac}\u{1f600}\r\n\u{1b}[0m".as_bytes(),
            b"a\xf0\x9f\x98",
            b"\xe2\x82b\x80",
            b"\xed\xa0\x80",
            b"\xc0\xaf\xf5",
        ] {
            super::widen(text, &mut wide);
            let mut std: Vec<u16> = String::from_utf8_lossy(text).encode_utf16().collect();
            for units in [&mut wide, &mut std] {
                units.dedup_by(|a, b| (*a, *b) == (0xfffd, 0xfffd));
            }
            assert_eq!(wide, std, "{text:x?}");
        }
    }

    /// Run by the test below in a process of its own.
    #[test]
    #[ignore = "crashes"]
    fn crash_child() {
        let _ = super::open();
        crate::trap();
    }

    /// A panic of a release build (`panic=immediate-abort`).
    #[test]
    fn a_trap_is_told() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "windows::tests::crash_child", "--ignored"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(out.stderr.ends_with(crate::PANICKED), "{out:?}");
    }
}
