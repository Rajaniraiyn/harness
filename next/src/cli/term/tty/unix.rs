//! The Unix tty host (Linux, macOS, iOS, Android): termios raw mode, stdin and a signal
//! self-pipe as `rt` waits, the VT decoder, and every way the terminal is put back.
//!
//! No thread of ours exists here. stdin, the self-pipe and (only when the tty is full)
//! stdout are [`rt::Ready`] waits that wake the polling task straight from the OS; a lone
//! `Esc` waits out its 50 ms on an [`rt::Sleep`] that exists only while the decoder holds
//! bytes.
//!
//! **Restore.** One static holds the cooked termios and the descriptors' original flags;
//! [`LIVE`] says whether they still have to be put back, and one atomic swap decides who
//! does it: `Drop`, the panic hook ([`emergency_restore`]) or a signal handler. The handlers
//! do only async-signal-safe work: `write`, `tcsetattr`, `fcntl`, atomics, `raise`.
//!
//! **`O_NONBLOCK`.** Output must never block the app, so while the terminal is open both
//! descriptors are nonblocking. The flag lives on the open file description, which the
//! shell and sibling processes share, so the original flags are saved and put back by every
//! restore path (a `SIGKILL` cannot, like the raw mode itself).

use std::{
    cell::UnsafeCell,
    collections::VecDeque,
    env,
    ffi::OsStr,
    future::Future,
    io::{self, PipeReader, PipeWriter, Stdin},
    mem::MaybeUninit,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    pin::Pin,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use harness::rt::{Interest, Qos, Ready, Sleep};
use libc::c_int;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::Errno,
    stdio::{stdin, stdout},
    termios::{
        InputModes, LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr,
        tcgetwinsize, tcsetattr,
    },
};

use super::paint::Caps;
use crate::cli::term::edit::{
    Event,
    vt::{Decoder, Input},
};

mod lines;
#[cfg(test)]
mod pty_tests;

pub(super) use lines::Lines;

/// Bracketed paste and focus reports on.
const ENTER: &[u8] = b"\x1b[?2004h\x1b[?1004h";
/// Both off, any synchronized update closed, the cursor visible.
const EXIT: &[u8] = b"\x1b[?2004l\x1b[?1004l\x1b[?2026l\x1b[?25h";
/// How long a lone `Esc` or an unfinished sequence waits for its next byte.
const ESC_DELAY: Duration = Duration::from_millis(50);
/// Most events one poll queues: one byte yields at most one event, so reading at most
/// this many bytes minus the queued events bounds it.
const EVENT_CAP: usize = 256;
/// How long a blocking write waits for a full tty before giving up (restore paths only).
const STALL: Timespec = Timespec {
    tv_sec: 1,
    tv_nsec: 0,
};

/// The cooked termios, readable from signal handlers.
struct Saved(UnsafeCell<MaybeUninit<Termios>>);

// SAFETY: written only by `Sys::open` while `LIVE` is false, read only by whoever swapped
// `LIVE` from true to false, by the stop handler while it is true, and by the thread that
// holds the `Sys` (which no `open` can replace while it lives), so a read never overlaps a
// write unless a handler on another thread is still reading while the next `open` rewrites:
// the process is then already dying from that signal.
unsafe impl Sync for Saved {}

static SAVED: Saved = Saved(UnsafeCell::new(MaybeUninit::uninit()));
/// `SAVED` and the flags below are set and the terminal has to be put back.
static LIVE: AtomicBool = AtomicBool::new(false);
/// The original `fcntl` flags of stdin and stdout.
static IN_FLAGS: AtomicU32 = AtomicU32::new(0);
static OUT_FLAGS: AtomicU32 = AtomicU32::new(0);
/// Signals the self-pipe has to report, one bit each (see [`Pending`]): the byte in the pipe
/// only wakes the reader, so a full pipe cannot lose a signal.
static PENDING: AtomicU32 = AtomicU32::new(0);
/// The self-pipe, made once per process and never closed, so a handler can never write to a
/// reused descriptor number.
static WAKE: OnceLock<(PipeReader, PipeWriter)> = OnceLock::new();
/// Its write end for handlers, which cannot touch the `OnceLock`'s state; -1 until made.
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// The tty host `Term` drives.
pub(super) struct Sys {
    input: Ready<Stdin>,
    signals: Ready<PipeReader>,
    /// Created the first time a write finds the tty full.
    output: Option<Ready<BorrowedFd<'static>>>,
    decoder: Decoder,
    /// Armed while `decoder` holds a lone `Esc` or part of a sequence.
    esc: Option<Pin<Box<Sleep>>>,
    /// The last poll reported stdin (or the pipe) ready and it is not drained yet.
    readable: bool,
    signaled: bool,
    raw: Termios,
    /// Puts the old dispositions back when `Sys` drops, after the terminal is restored.
    _handlers: Handlers,
}

impl Sys {
    /// Enters raw mode, installs the restore signal handlers and registers the waits.
    pub(super) fn open() -> io::Result<Self> {
        let (reader, _) = wake_pipe()?;
        let cooked = tcgetattr(stdin())?;
        let sys = Self {
            input: Ready::new(io::stdin(), Interest::Read, Qos::Interactive)?,
            signals: Ready::new(reader.try_clone()?, Interest::Read, Qos::Interactive)?,
            output: None,
            decoder: Decoder::new(),
            esc: None,
            readable: false,
            signaled: false,
            raw: raw_mode(&cooked),
            _handlers: Handlers::install()?,
        };
        IN_FLAGS.store(fcntl_getfl(stdin())?.bits(), Ordering::Relaxed);
        OUT_FLAGS.store(fcntl_getfl(stdout())?.bits(), Ordering::Relaxed);
        // SAFETY: `LIVE` is false (one `Term` per process, and the last one restored), so no
        // handler reads `SAVED`.
        unsafe { (*SAVED.0.get()).write(cooked) };
        LIVE.store(true, Ordering::Release);
        // On error `sys` drops here and puts back what `enter` changed.
        sys.enter()?;
        Ok(sys)
    }

    /// Raw mode, nonblocking descriptors, bracketed paste and focus reports on. Also the way
    /// back in after the process was continued.
    ///
    /// `LIVE` is the restore owed for these changes. A restore that took it while they were
    /// being made (a fatal signal on another thread) may have run before some of them, so
    /// the terminal is put back again and the entry fails: whoever restored has the last word.
    fn enter(&self) -> io::Result<()> {
        tcsetattr(stdin(), OptionalActions::Now, &self.raw)?;
        fcntl_setfl(stdin(), flags(&IN_FLAGS) | OFlags::NONBLOCK)?;
        fcntl_setfl(stdout(), flags(&OUT_FLAGS) | OFlags::NONBLOCK)?;
        write_best_effort(ENTER);
        if LIVE.load(Ordering::Acquire) {
            return Ok(());
        }
        put_back();
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "the terminal was restored while it was entered",
        ))
    }

    /// What the terminal shows (`NO_COLOR`, `TERM`), read once.
    #[expect(clippy::unused_self, reason = "same interface as the Windows console")]
    pub(super) fn caps(&self) -> Caps {
        caps_from(
            env::var_os("NO_COLOR").as_deref(),
            env::var_os("TERM").as_deref(),
        )
    }

    /// Queues the events of every pending byte (at most 256). `Ready(Ok)` means at least
    /// one event was queued; `Pending` means every wait is armed.
    pub(super) fn poll_input(
        &mut self,
        cx: &mut Context<'_>,
        out: &mut VecDeque<Event>,
    ) -> Poll<io::Result<()>> {
        self.drain_signals(cx, out)?;
        self.read_input(cx, out)?;
        self.poll_esc(cx, out);
        if out.is_empty() {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }

    /// A winch or a continue is one `Resize`; a continue also re-enters raw mode first, since
    /// the shell may have reset the tty while the job was stopped.
    fn drain_signals(&mut self, cx: &mut Context<'_>, out: &mut VecDeque<Event>) -> io::Result<()> {
        let mut bytes = [0u8; 16];
        loop {
            if !self.signaled {
                if self.signals.poll_ready(cx)?.is_pending() {
                    return Ok(());
                }
                self.signaled = true;
            }
            // Empty the pipe first, then take the bits: a handler sets its bit before it
            // writes, so a signal whose byte was dropped (a full pipe) is still in `PENDING`.
            loop {
                match rustix::io::read(self.signals.get(), &mut bytes) {
                    Ok(n) if n > 0 => {}
                    Ok(_) | Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            self.signaled = false;
            let pending = PENDING.swap(0, Ordering::AcqRel);
            let (resized, continued) =
                (pending & Pending::WINCH != 0, pending & Pending::CONT != 0);
            if continued {
                self.enter()?;
            }
            if resized || continued {
                let (cols, rows) = self.size();
                out.push_back(Event::Resize { cols, rows });
            }
        }
    }

    /// Reads and decodes until stdin would block or the cap is reached.
    fn read_input(&mut self, cx: &mut Context<'_>, out: &mut VecDeque<Event>) -> io::Result<()> {
        let mut bytes = [0u8; EVENT_CAP];
        while out.len() < EVENT_CAP {
            if !self.readable {
                if self.input.poll_ready(cx)?.is_pending() {
                    break;
                }
                self.readable = true;
            }
            match rustix::io::read(stdin(), &mut bytes[..EVENT_CAP - out.len()]) {
                // EIO: the terminal went away (a hangup that raced the signal).
                Ok(0) | Err(Errno::IO) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the terminal's input closed",
                    ));
                }
                Ok(n) => {
                    // New bytes restart the wait for the rest of a sequence.
                    self.esc = None;
                    out.extend(
                        self.decoder
                            .feed(&bytes[..n])
                            .filter_map(|input| match input {
                                Input::Event(event) => Some(event),
                                // Console records and probe replies are Windows forms.
                                Input::Win32(_) | Input::Reply(_) => None,
                            }),
                    );
                }
                Err(Errno::AGAIN) => self.readable = false,
                Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Arms the 50 ms wait while the decoder holds bytes, and resolves them when it fires.
    fn poll_esc(&mut self, cx: &mut Context<'_>, out: &mut VecDeque<Event>) {
        if !self.decoder.pending() {
            self.esc = None;
            return;
        }
        let sleep = self
            .esc
            .get_or_insert_with(|| Box::pin(rt::sleep(ESC_DELAY).with_qos(Qos::Interactive)));
        if sleep.as_mut().poll(cx).is_ready() {
            self.esc = None;
            if let Some(Input::Event(event)) = self.decoder.flush() {
                out.push_back(event);
            }
        }
    }

    /// Writes from the front of `out`, removing what was written; `Ready(Ok)` once `out` is
    /// empty. A full tty parks the task on stdout's writability instead of blocking.
    pub(super) fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        out: &mut Vec<u8>,
    ) -> Poll<io::Result<()>> {
        while !out.is_empty() {
            match rustix::io::write(stdout(), out) {
                Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Ok(n) => {
                    out.drain(..n);
                }
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => {
                    let output = match &mut self.output {
                        Some(output) => output,
                        slot @ None => {
                            slot.insert(Ready::new(stdout(), Interest::Write, Qos::Interactive)?)
                        }
                    };
                    ready!(output.poll_ready(cx))?;
                }
                Err(error) => return Poll::Ready(Err(error.into())),
            }
        }
        Poll::Ready(Ok(()))
    }

    /// Writes `bytes` without the task: for `Drop` paths. Best effort, and bounded: a
    /// terminal that stays full for a second is given up on.
    #[expect(clippy::unused_self, reason = "same interface as the Windows console")]
    pub(super) fn write_all_blocking(&mut self, bytes: &[u8]) {
        write_best_effort(bytes);
    }

    /// `(columns, rows)`; 80 by 24 when the tty does not say.
    #[expect(clippy::unused_self, reason = "same interface as the Windows console")]
    pub(super) fn size(&self) -> (u16, u16) {
        [stdout(), stdin()]
            .into_iter()
            .find_map(|fd| tcgetwinsize(fd).ok().filter(|size| size.ws_col > 0))
            .map_or((80, 24), |size| (size.ws_col, size.ws_row.max(1)))
    }
}

impl Drop for Sys {
    fn drop(&mut self) {
        emergency_restore();
    }
}

/// Puts the terminal back if it is not back yet, once: cooked modes, the descriptors' flags,
/// paste and focus reports off. Async-signal-safe and idempotent, so `Drop`, the panic hook
/// and the signal handlers can all call it.
pub(super) fn emergency_restore() {
    if LIVE.swap(false, Ordering::AcqRel) {
        put_back();
    }
}

/// The restore itself: modes first (a stalled pty must not leave the tty raw), then the
/// escapes (one nonblocking write: dropped when the tty is full), then the flags.
fn put_back() {
    // SAFETY: callers hold the right to read: they swapped `LIVE` to false, or are the stop
    // handler (see `Saved`), so nothing writes `SAVED` meanwhile.
    let saved = unsafe { &*SAVED.0.get() };
    // SAFETY: `open` wrote `SAVED` before it set `LIVE`.
    let cooked = unsafe { saved.assume_init_ref() };
    let _ = tcsetattr(stdin(), OptionalActions::Now, cooked);
    let _ = rustix::io::write(stdout(), EXIT);
    let _ = fcntl_setfl(stdin(), flags(&IN_FLAGS));
    let _ = fcntl_setfl(stdout(), flags(&OUT_FLAGS));
}

fn flags(saved: &AtomicU32) -> OFlags {
    OFlags::from_bits_retain(saved.load(Ordering::Relaxed))
}

/// Writes all of `bytes`, waiting up to [`STALL`] whenever the tty is full; gives up on an
/// error or a stall.
fn write_best_effort(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match rustix::io::write(stdout(), bytes) {
            Ok(n) if n > 0 => bytes = &bytes[n..],
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) if writable_within(&STALL) => {}
            _ => return,
        }
    }
}

fn writable_within(limit: &Timespec) -> bool {
    let mut fds = [PollFd::from_borrowed_fd(stdout(), PollFlags::OUT)];
    poll(&mut fds, Some(limit)).is_ok_and(|ready| ready > 0)
}

/// The self-pipe, made on first use: both ends nonblocking and close-on-exec.
fn wake_pipe() -> io::Result<&'static (PipeReader, PipeWriter)> {
    if WAKE.get().is_none() {
        let (reader, writer) = io::pipe()?;
        for fd in [reader.as_fd(), writer.as_fd()] {
            fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK)?;
        }
        WAKE_FD.store(writer.as_raw_fd(), Ordering::Release);
        // Only one `Term` exists at a time, so nothing races this `set`.
        let _ = WAKE.set((reader, writer));
    }
    WAKE.get()
        .ok_or_else(|| io::Error::other("the signal pipe is not available"))
}

/// What the terminal shows: no `marks` or `sync` on the Linux console, no `color` under a
/// non-empty `NO_COLOR` (<https://no-color.org>).
fn caps_from(no_color: Option<&OsStr>, term: Option<&OsStr>) -> Caps {
    let console = term == Some(OsStr::new("linux"));
    Caps {
        marks: !console,
        sync: !console,
        color: no_color.is_none_or(OsStr::is_empty),
    }
}

/// Raw mode derived from the cooked modes: no echo, line editing, signals from keys, flow
/// control or newline translation, and 8 bits clean (UTF-8). Output processing stays on.
fn raw_mode(cooked: &Termios) -> Termios {
    let mut raw = cooked.clone();
    // ISIG off: Ctrl+C, Ctrl+Z and Ctrl+\ are keys; the bindings decide what they do.
    raw.local_modes -=
        LocalModes::ECHO | LocalModes::ICANON | LocalModes::IEXTEN | LocalModes::ISIG;
    raw.input_modes -= InputModes::IXON
        | InputModes::ICRNL
        | InputModes::INLCR
        | InputModes::IGNCR
        | InputModes::ISTRIP
        | InputModes::INPCK
        | InputModes::PARMRK
        | InputModes::BRKINT;
    raw.special_codes[SpecialCodeIndex::VMIN] = 1;
    raw.special_codes[SpecialCodeIndex::VTIME] = 0;
    raw
}

/// A signal this host takes, and how.
struct Hook {
    signal: c_int,
    handler: extern "C" fn(c_int),
    /// Resets to the default disposition on entry: the handler restores the terminal and
    /// re-raises, so the default action (terminate, stop) runs as if it were never caught.
    reset: bool,
    /// Leave an application's own handler (or `SIG_IGN`) alone.
    only_default: bool,
}

impl Hook {
    const WINCH: Self = Self::wake(libc::SIGWINCH);
    const CONT: Self = Self::wake(libc::SIGCONT);
    /// Not reset on entry like the fatal ones: the handler stops the process itself and
    /// takes the signal again when it is continued, so it can never be missed in between.
    const STOP: Self = Self {
        signal: libc::SIGTSTP,
        handler: on_stop,
        reset: false,
        only_default: true,
    };
    const FATAL: [Self; 4] = [
        Self::restoring(libc::SIGINT, on_fatal),
        Self::restoring(libc::SIGTERM, on_fatal),
        Self::restoring(libc::SIGHUP, on_fatal),
        Self::restoring(libc::SIGQUIT, on_fatal),
    ];

    const fn wake(signal: c_int) -> Self {
        Self {
            signal,
            handler: on_wake,
            reset: false,
            only_default: false,
        }
    }

    const fn restoring(signal: c_int, handler: extern "C" fn(c_int)) -> Self {
        Self {
            signal,
            handler,
            reset: true,
            only_default: true,
        }
    }

    /// Installs the handler; the previous disposition, unless an application's own was left.
    fn take(&self) -> io::Result<Option<libc::sigaction>> {
        let old = sigaction(self.signal, None)?;
        if self.only_default && old.sa_sigaction != libc::SIG_DFL {
            return Ok(None);
        }
        // SAFETY: an all-zero `sigaction` is valid: no flags, an empty mask.
        let mut new: libc::sigaction = unsafe { MaybeUninit::zeroed().assume_init() };
        new.sa_sigaction = self.handler as libc::sighandler_t;
        new.sa_flags = if self.reset {
            libc::SA_RESETHAND
        } else {
            // Do not fail blocking syscalls of other threads that get the signal.
            libc::SA_RESTART
        };
        sigaction(self.signal, Some(&new))?;
        Ok(Some(old))
    }
}

/// `sigaction(2)`: installs `new` if given and returns the previous disposition.
fn sigaction(signal: c_int, new: Option<&libc::sigaction>) -> io::Result<libc::sigaction> {
    // SAFETY: an all-zero `sigaction` is valid; the kernel overwrites it.
    let mut old: libc::sigaction = unsafe { MaybeUninit::zeroed().assume_init() };
    let new = new.map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: `new` is null or valid, `old` is a valid out-pointer.
    let status = unsafe { libc::sigaction(signal, new, &raw mut old) };
    if status == 0 {
        Ok(old)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The dispositions replaced while a `Sys` lives, put back when it drops.
struct Handlers(Vec<(c_int, libc::sigaction)>);

impl Handlers {
    fn install() -> io::Result<Self> {
        let mut replaced = Self(Vec::new());
        for hook in [&Hook::WINCH, &Hook::CONT, &Hook::STOP]
            .into_iter()
            .chain(&Hook::FATAL)
        {
            if let Some(old) = hook.take()? {
                replaced.0.push((hook.signal, old));
            }
        }
        Ok(replaced)
    }
}

impl Drop for Handlers {
    fn drop(&mut self) {
        for (signal, old) in self.0.drain(..) {
            // Nothing to do when the kernel refuses to put a disposition back.
            let _ = sigaction(signal, Some(&old));
        }
    }
}

/// Keeps the interrupted code's `errno`: a handler's own syscalls may change it.
struct SavedErrno(c_int);

impl SavedErrno {
    fn new() -> Self {
        // SAFETY: the errno slot of the calling thread is always valid.
        let slot = unsafe { errno_slot() };
        // SAFETY: as above.
        Self(unsafe { *slot })
    }
}

impl Drop for SavedErrno {
    fn drop(&mut self) {
        // SAFETY: the errno slot of the calling thread is always valid.
        let slot = unsafe { errno_slot() };
        // SAFETY: as above.
        unsafe { *slot = self.0 };
    }
}

#[cfg(target_os = "android")]
use libc::__errno as errno_slot;
#[cfg(target_os = "linux")]
use libc::__errno_location as errno_slot;
#[cfg(target_vendor = "apple")]
use libc::__error as errno_slot;

/// The bits of [`PENDING`].
struct Pending;

impl Pending {
    const WINCH: u32 = 1;
    const CONT: u32 = 2;

    fn of(signal: c_int) -> u32 {
        if signal == libc::SIGCONT {
            Self::CONT
        } else {
            Self::WINCH
        }
    }
}

/// SIGWINCH, SIGCONT: the signal's bit in [`PENDING`], then one byte into the self-pipe to
/// wake the reader.
extern "C" fn on_wake(signal: c_int) {
    let _errno = SavedErrno::new();
    PENDING.fetch_or(Pending::of(signal), Ordering::AcqRel);
    let fd = WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        // SAFETY: the pipe's write end lives in `WAKE` for the whole process.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        // A full pipe (EAGAIN) is fine: a wake is already pending, and the bit is set.
        let _ = rustix::io::write(fd, &[signal as u8]);
    }
}

/// SIGTSTP: cooked terminal, then stop as the default action does: default disposition,
/// signal unblocked, `raise`. The process stops inside `raise` and goes on from there when
/// it is continued (SIGCONT makes the reader re-enter raw mode); the handler is installed
/// again before it returns, so the next SIGTSTP is caught too, whenever it comes.
extern "C" fn on_stop(signal: c_int) {
    let _errno = SavedErrno::new();
    if LIVE.load(Ordering::Acquire) {
        put_back();
    }
    // SAFETY: an all-zero `sigaction` is the default disposition with no flags.
    let default: libc::sigaction = unsafe { MaybeUninit::zeroed().assume_init() };
    let _ = sigaction(signal, Some(&default));
    // SAFETY: an all-zero `sigset_t` is valid input for `sigemptyset`.
    let mut set: libc::sigset_t = unsafe { MaybeUninit::zeroed().assume_init() };
    // SAFETY: `set` is a valid, writable signal set.
    unsafe { libc::sigemptyset(&raw mut set) };
    // SAFETY: `set` is a valid signal set and `signal` a valid signal number.
    unsafe { libc::sigaddset(&raw mut set, signal) };
    // SAFETY: `set` is a valid signal set; the null old-set pointer is allowed.
    unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut()) };
    // SAFETY: `raise` is async-signal-safe.
    unsafe { libc::raise(signal) };
    // Continued. Nothing to do when the kernel refuses to install the handler again.
    let _ = Hook::STOP.take();
}

/// SIGINT, SIGTERM, SIGHUP, SIGQUIT: cooked terminal, then die as the default action does.
extern "C" fn on_fatal(signal: c_int) {
    emergency_restore();
    // SAFETY: `raise` is async-signal-safe; the disposition was reset on entry.
    unsafe { libc::raise(signal) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(no_color: Option<&str>, term: Option<&str>) -> Caps {
        caps_from(no_color.map(OsStr::new), term.map(OsStr::new))
    }

    #[test]
    fn caps_follow_term_and_no_color() {
        assert_eq!(caps(None, None), Caps::ALL);
        assert_eq!(caps(None, Some("xterm-256color")), Caps::ALL);
        let console = Caps {
            marks: false,
            sync: false,
            color: true,
        };
        assert_eq!(caps(None, Some("linux")), console);
        assert!(!caps(Some("1"), None).color, "NO_COLOR set");
        assert!(caps(Some(""), None).color, "an empty NO_COLOR is unset");
        let both = caps(Some("1"), Some("linux"));
        assert!(!both.color && !both.marks && !both.sync);
    }
}
