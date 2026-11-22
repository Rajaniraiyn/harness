//! POSIX tty: termios raw mode; readiness from rt's reactor on duplicates of
//! stdin and of a self-pipe that SIGWINCH / SIGCONT write to (`poll(2)` only
//! as a zero-timeout probe); async-signal-safe restore on SIGTERM, SIGHUP,
//! SIGINT and SIGQUIT left at their default; Ctrl+Z job control.
//!
//! Syscalls go through `rustix` (raw syscalls on Linux, libc elsewhere);
//! only signal dispositions use `libc`, which rustix has no stable API for.
//! Everything a signal handler touches is a plain syscall: `write`,
//! `tcsetattr`, atomics.

use std::cell::UnsafeCell;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::task::{Context, Poll};
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::stdio::{stdin, stdout};
use rustix::termios::{
    InputModes, LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcgetwinsize,
    tcsetattr,
};

use super::Event;
use crate::vt::{Decoded, Pending};

/// Bracketed paste on.
const ENTER_SEQ: &[u8] = b"\x1b[?2004h";
/// Paste off, close any synchronized update, cursor visible.
const EXIT_SEQ: &[u8] = b"\x1b[?2004l\x1b[?2026l\x1b[?25h";

const WAKE_SIGNALS: [libc::c_int; 2] = [libc::SIGWINCH, libc::SIGCONT];
const FATAL_SIGNALS: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT];

/// Cooked termios, readable from signal handlers.
struct Saved(UnsafeCell<MaybeUninit<Termios>>);
// SAFETY: written only by the lease holder in `CLAIMED`; read only by whoever
// moved the lease from `RAW` to `RESTORING`, or from `RAW`/`RESTORING` to
// `FATAL`. The lease returns to `FREE` (letting another editor rewrite it)
// only from `CLAIMED`, and `FATAL` never leaves.
unsafe impl Sync for Saved {}

static SAVED: Saved = Saved(UnsafeCell::new(MaybeUninit::uninit()));

/// Terminal lease, one editor per process, plus the emergency-restore handoff:
/// `FREE` → `CLAIMED` → `RAW` → `RESTORING` → `CLAIMED` → `FREE`, and from
/// `RAW` or `RESTORING` to `FATAL` for good.
static STATE: AtomicU8 = AtomicU8::new(FREE);
/// No editor holds the terminal.
const FREE: u8 = 0;
/// Held by an editor; `SAVED` is not being read (being written, or restored).
const CLAIMED: u8 = 1;
/// Tty may be raw and `SAVED` holds the modes to restore.
const RAW: u8 = 2;
/// A restore is reading `SAVED`.
const RESTORING: u8 = 3;
/// A fatal signal took the lease to restore the tty on the way out. The
/// process is ending, so nothing releases it (a `leave_raw` waiting on
/// another thread spins until the process is gone).
const FATAL: u8 = 4;

/// Self-pipe `(read, write)`, created once per process and never closed.
static WAKE: OnceLock<(OwnedFd, OwnedFd)> = OnceLock::new();
/// Its write end for signal handlers (which cannot touch the `OnceLock`);
/// `-1` until the pipe exists.
static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);
static WINCH: AtomicBool = AtomicBool::new(false);
static CONT: AtomicBool = AtomicBool::new(false);

/// Restore the cooked tty. Async-signal-safe (atomics, `write`, `tcsetattr`),
/// idempotent.
fn restore_tty() {
    if STATE
        .compare_exchange(RAW, RESTORING, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        // Modes first: the escape write can block on a stalled pty, and a
        // fatal signal arriving meanwhile must not leave the tty raw.
        set_saved_modes();
        // Best effort: nothing useful to do on failure while restoring.
        let _ = rustix::io::write(stdout(), EXIT_SEQ);
        // Unless a fatal signal took the lease meanwhile: `FATAL` stays.
        let _ = STATE.compare_exchange(RESTORING, CLAIMED, Ordering::Release, Ordering::Relaxed);
    }
}

/// Take the lease for a fatal signal's restore: from `RAW` (`Some(true)`:
/// the escapes still need writing) or from a restore in progress on another
/// thread or under this handler (`Some(false)`: that restore writes them).
/// `None` when no tty is raw. Async-signal-safe.
fn take_for_fatal(state: &AtomicU8) -> Option<bool> {
    let mut seen = state.load(Ordering::Acquire);
    loop {
        if !matches!(seen, RAW | RESTORING) {
            return None;
        }
        match state.compare_exchange_weak(seen, FATAL, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(seen == RAW),
            Err(now) => seen = now,
        }
    }
}

/// Put back the modes in `SAVED`. Only while holding `RESTORING` or
/// `FATAL`, when they are the cooked modes and nothing rewrites them.
fn set_saved_modes() {
    // SAFETY: callers hold `RESTORING` or `FATAL`; neither returns to `FREE`
    // while this reference lives, so nothing writes `SAVED`.
    let saved: &MaybeUninit<Termios> = unsafe { &*SAVED.0.get() };
    // SAFETY: both states are entered only from `RAW`, so `SAVED` holds the
    // termios from `enter_raw`.
    let saved = unsafe { saved.assume_init_ref() };
    let _ = tcsetattr(stdin(), OptionalActions::Now, saved);
}

extern "C" fn on_wake(sig: libc::c_int) {
    // A failed write (full pipe) sets errno on libc backends: the interrupted
    // code must still see its own.
    let saved_errno = errno::errno();
    let flag = if sig == libc::SIGWINCH { &WINCH } else { &CONT };
    flag.store(true, Ordering::Relaxed);
    let fd = WAKE_WRITE.load(Ordering::Acquire);
    if fd >= 0 {
        // SAFETY: the published write end lives in `WAKE` for the whole process.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        // A full pipe (EAGAIN) is fine: a wake is already pending.
        let _ = rustix::io::write(fd, &[0]);
    }
    errno::set_errno(saved_errno);
}

extern "C" fn on_fatal(sig: libc::c_int) {
    // Also while another thread (panic hook) or the interrupted code
    // (`leave_raw`) is mid-restore: the process ends now, so put the modes
    // back ourselves, holding the lease so no new session rewrites `SAVED`.
    if let Some(raw) = take_for_fatal(&STATE) {
        set_saved_modes();
        if raw {
            let _ = rustix::io::write(stdout(), EXIT_SEQ);
        }
    }
    // SAFETY: async-signal-safe; with the default disposition back in place the
    // re-raised signal (blocked until this handler returns) terminates as usual.
    unsafe { libc::signal(sig, libc::SIG_DFL) };
    // SAFETY: as above.
    unsafe { libc::raise(sig) };
}

/// A non-blocking, close-on-exec pipe.
fn new_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(not(target_vendor = "apple"))]
    {
        use rustix::pipe::{PipeFlags, pipe_with};
        Ok(pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)?)
    }
    #[cfg(target_vendor = "apple")]
    {
        use rustix::fs::{OFlags, fcntl_setfl};
        use rustix::io::{FdFlags, fcntl_setfd};
        let (r, w) = rustix::pipe::pipe()?;
        for fd in [&r, &w] {
            fcntl_setfl(fd, OFlags::NONBLOCK)?;
            fcntl_setfd(fd, FdFlags::CLOEXEC)?;
        }
        Ok((r, w))
    }
}

/// The self-pipe's read end, creating the pipe on first use. A pipe made by a
/// losing racer is simply dropped (closed).
fn wake_pipe() -> io::Result<BorrowedFd<'static>> {
    if WAKE.get().is_none() {
        let _ = WAKE.set(new_pipe()?);
    }
    let pair = WAKE
        .get()
        .ok_or_else(|| io::Error::other("self-pipe unavailable"))?;
    WAKE_WRITE.store(pair.1.as_raw_fd(), Ordering::Release);
    Ok(pair.0.as_fd())
}

fn drain(fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    while rustix::io::read(fd, &mut buf).is_ok_and(|n| n > 0) {}
}

/// Poll `fds`; `None` waits forever, `Some(&Timespec::default())` is non-blocking.
fn poll_fds(fds: &mut [PollFd<'_>], timeout: Option<&Timespec>) -> io::Result<bool> {
    loop {
        match poll(fds, timeout) {
            Ok(n) => return Ok(n > 0),
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Whether stdin and the self-pipe have something to read.
#[derive(Clone, Copy, Debug)]
struct Readable {
    input: bool,
    woke: bool,
}

impl Readable {
    const NOTHING: Self = Self {
        input: false,
        woke: false,
    };
}

/// One zero-timeout `poll(2)` of stdin and the self-pipe.
fn readable(wake: BorrowedFd<'_>) -> io::Result<Readable> {
    let mut fds = [
        PollFd::from_borrowed_fd(stdin(), PollFlags::IN),
        PollFd::from_borrowed_fd(wake, PollFlags::IN),
    ];
    if !poll_fds(&mut fds, Some(&Timespec::default()))? {
        return Ok(Readable::NOTHING);
    }
    Ok(Readable {
        input: !fds[0].revents().is_empty(),
        woke: !fds[1].revents().is_empty(),
    })
}

/// When a signal handler is installed.
#[derive(Clone, Copy)]
enum Replace {
    Always,
    /// Only over the default disposition.
    IfDefault,
}

/// The tty, opened once per editor; buffered input survives between lines.
pub(crate) struct Term {
    /// Modes found when the current raw session started (read under the lease).
    cooked: Termios,
    raw: Termios,
    /// Raw stdin not yet decoded. Lives as long as the editor, so type-ahead
    /// read past the end of one line starts the next.
    input: Pending,
    /// The self-pipe's read end.
    wake: BorrowedFd<'static>,
    /// Readiness of stdin and the self-pipe from the async runtime's reactor
    /// (duplicates of both, registered on the first wait).
    ready: Option<[rt::Registration; 2]>,
    /// What the last `poll(2)` or `read(2)` already told about stdin and the
    /// self-pipe, not yet acted on: the next decode that needs bytes uses it
    /// instead of polling again.
    known: Option<Readable>,
    /// Dispositions replaced for the current raw session.
    replaced: Vec<(libc::c_int, libc::sigaction)>,
}

impl std::fmt::Debug for Term {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Term")
            .field("input", &self.input)
            .finish_non_exhaustive()
    }
}

impl Term {
    /// `None` when stdin is not a tty.
    pub(crate) fn open() -> io::Result<Option<Self>> {
        // Only a tty probe: another editor may hold the terminal raw right
        // now, so `enter_raw` reads the modes again once it owns the lease.
        let Ok(cooked) = tcgetattr(stdin()) else {
            return Ok(None);
        };
        // macOS `poll` does not support device fds such as `/dev/tty`
        // (POLLNVAL at once): read such input cooked instead of hanging.
        let mut probe = [PollFd::from_borrowed_fd(stdin(), PollFlags::IN)];
        if poll(&mut probe, Some(&Timespec::default())).is_err()
            || probe[0].revents().contains(PollFlags::NVAL)
        {
            return Ok(None);
        }
        let wake = wake_pipe()?;
        super::install_panic_hook(restore_tty);
        Ok(Some(Self {
            raw: cooked.clone(),
            cooked,
            input: Pending::default(),
            wake,
            ready: None,
            known: None,
            replaced: Vec::new(),
        }))
    }

    pub(super) fn enter_raw(&mut self) -> io::Result<()> {
        if STATE
            .compare_exchange(FREE, CLAIMED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "terminal is already in use by another editor",
            ));
        }
        // Original modes, read while we own the terminal (never another
        // editor's raw mode).
        self.cooked = match tcgetattr(stdin()) {
            Ok(t) => t,
            Err(e) => {
                STATE.store(FREE, Ordering::Release);
                return Err(e.into());
            }
        };
        self.raw = raw_mode(&self.cooked);
        // SAFETY: we hold `CLAIMED`: no restore reads `SAVED` until we publish `RAW`.
        unsafe { (*SAVED.0.get()).write(self.cooked.clone()) };
        WINCH.store(false, Ordering::Relaxed);
        CONT.store(false, Ordering::Relaxed);
        STATE.store(RAW, Ordering::Release);
        let r = self.install_handlers().and_then(|()| self.apply());
        if r.is_err() {
            self.leave_raw();
        }
        r
    }

    pub(super) fn leave_raw(&mut self) {
        restore_tty();
        for (sig, old) in self.replaced.drain(..) {
            // SAFETY: putting back the disposition we replaced.
            unsafe { libc::sigaction(sig, &raw const old, std::ptr::null_mut()) };
        }
        // Release only once no restore (panic hook or fatal signal on another
        // thread, a few syscalls long) still reads `SAVED`. A handler on this
        // thread has already run to completion.
        while STATE
            .compare_exchange_weak(CLAIMED, FREE, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            std::thread::yield_now();
        }
    }

    fn install_handlers(&mut self) -> io::Result<()> {
        let wake: extern "C" fn(libc::c_int) = on_wake;
        let fatal: extern "C" fn(libc::c_int) = on_fatal;
        let wakes = WAKE_SIGNALS.map(|s| (s, wake as libc::sighandler_t, Replace::Always));
        let fatals = FATAL_SIGNALS.map(|s| (s, fatal as libc::sighandler_t, Replace::IfDefault));
        for (sig, handler, replace) in wakes.into_iter().chain(fatals) {
            // SAFETY: an all-zero `sigaction` is a valid value (no flags, empty mask).
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: query only (null new action).
            if unsafe { libc::sigaction(sig, std::ptr::null(), &raw mut old) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // Respect an application's own handler or SIG_IGN for fatal signals.
            if matches!(replace, Replace::IfDefault) && old.sa_sigaction != libc::SIG_DFL {
                continue;
            }
            // SAFETY: as above.
            let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
            sa.sa_sigaction = handler;
            // Don't break blocking syscalls on other threads that get the signal.
            sa.sa_flags = libc::SA_RESTART;
            // SAFETY: valid out-pointer to our local mask.
            unsafe { libc::sigemptyset(&raw mut sa.sa_mask) };
            // SAFETY: installing a handler that only touches atomics and
            // async-signal-safe calls.
            if unsafe { libc::sigaction(sig, &raw const sa, std::ptr::null_mut()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.replaced.push((sig, old));
        }
        Ok(())
    }

    /// (Re-)enter raw mode and host features (after start or resume).
    fn apply(&mut self) -> io::Result<()> {
        // Others may have read the terminal while it was cooked.
        self.known = None;
        tcsetattr(stdin(), OptionalActions::Now, &self.raw)?;
        write_all(ENTER_SEQ)
    }

    /// Input (or a signal wake) is there to read without blocking.
    fn input_ready(&mut self) -> io::Result<bool> {
        if self.input.ready() || WINCH.load(Ordering::Relaxed) || CONT.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let now = readable(self.wake)?;
        self.known = Some(now);
        Ok(now.input || now.woke)
    }

    /// `Ready` once [`try_read`](Self::try_read) has something; otherwise the
    /// runtime's reactor (epoll / kqueue / GCD) wakes `cx` when stdin or the
    /// signal pipe becomes readable. No thread of ours blocks.
    pub(crate) fn poll_input(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.ready.is_none() {
            let watch = |fd: BorrowedFd<'_>| -> io::Result<rt::Registration> {
                let fd = rustix::io::fcntl_dupfd_cloexec(fd, 0)?;
                rt::Registration::new(fd, rt::Interest::READABLE)
            };
            self.ready = Some([watch(stdin())?, watch(self.wake)?]);
        }
        loop {
            let Some(ready) = &self.ready else {
                return Poll::Ready(Ok(()));
            };
            let mut events = [None, None];
            for (reg, ev) in ready.iter().zip(&mut events) {
                match reg.poll_ready(cx, rt::Interest::READABLE) {
                    Poll::Ready(Ok(e)) => *ev = Some(e),
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => {}
                }
            }
            // Neither reported: both wait for their next edge (data that
            // came after the last check was an edge of its own).
            if events.iter().all(Option::is_none) {
                return Poll::Pending;
            }
            // One check for both: readiness is sticky, so it may be old.
            if self.input_ready()? {
                return Poll::Ready(Ok(()));
            }
            // Stale: clear it (the reactor reports the next edge) and
            // register again.
            if let Some(ready) = &self.ready {
                for (reg, ev) in ready.iter().zip(events) {
                    if let Some(ev) = ev {
                        reg.clear_ready(ev);
                    }
                }
            }
        }
    }

    /// Next event if input is already available. A lone `Esc` still waits out
    /// its short disambiguation gap.
    pub(crate) fn try_read(&mut self) -> io::Result<Option<Event>> {
        self.next_event()
    }

    /// The next event if one is available now (waiting only out a lone `Esc`
    /// or a split sequence); waiting for input is [`poll_input`](Self::poll_input).
    fn next_event(&mut self) -> io::Result<Option<Event>> {
        loop {
            if WINCH.swap(false, Ordering::Relaxed) {
                return Ok(Some(Event::Resize));
            }
            if CONT.swap(false, Ordering::Relaxed) {
                // Resumed after an external stop: the shell may have reset the tty.
                self.apply()?;
                return Ok(Some(Event::Redraw));
            }
            match self.input.next_key()? {
                Decoded::Key(key) => return Ok(Some(Event::Key(key))),
                // Records and query replies are Windows console forms.
                Decoded::Nothing | Decoded::Win32(_) | Decoded::Report(_) => continue,
                Decoded::NeedMore => {}
            }
            let now = match self.known.take() {
                Some(known) => known,
                None => readable(self.wake)?,
            };
            if now.woke {
                drain(self.wake);
            }
            if !now.input {
                return Ok(None);
            }
            if !self.fill()? {
                return Ok(Some(Event::Eof));
            }
        }
    }

    /// One `read(2)` into the pending bytes. `Ok(false)` = end of input (EOF,
    /// or the controlling terminal is gone: EIO).
    fn fill(&mut self) -> io::Result<bool> {
        const CHUNK: usize = 4096;
        let r = rustix::io::read(stdin(), self.input.spare(CHUNK));
        self.input.commit(*r.as_ref().unwrap_or(&0), CHUNK);
        match r {
            Ok(0) | Err(Errno::IO) => Ok(false),
            Ok(n) => {
                // A short read took all there was: the burst ends here
                // without another poll. Bytes that came since are a new
                // edge, which the next wait sees.
                if n < CHUNK {
                    self.known = Some(Readable::NOTHING);
                }
                Ok(true)
            }
            Err(Errno::INTR | Errno::AGAIN) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    /// When an unfinished key (lone `Esc`, split sequence) stops waiting.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.input.deadline()
    }

    /// A deadline passed with no more input: time out what was waiting.
    pub(crate) fn expire(&mut self, now: Instant) {
        self.input.expire(now);
    }

    /// (columns, rows); 80×24 when unknown.
    #[expect(clippy::unused_self, reason = "same contract as the Windows backend")]
    pub(crate) fn size(&self) -> (usize, usize) {
        [stdout(), stdin()]
            .into_iter()
            .find_map(|fd| tcgetwinsize(fd).ok().filter(|ws| ws.ws_col > 0))
            .map_or((80, 24), |ws| {
                (ws.ws_col.into(), usize::from(ws.ws_row).max(1))
            })
    }

    /// One frame, one `write(2)` (more only on a short write).
    #[expect(clippy::unused_self, reason = "same contract as the Windows backend")]
    pub(crate) fn write(&mut self, s: &str) -> io::Result<()> {
        write_all(s.as_bytes())
    }

    /// Ctrl+Z: cooked mode, stop the process group's job, raw again on `fg`.
    pub(crate) fn suspend(&mut self) -> io::Result<()> {
        write_all(EXIT_SEQ)?;
        // Best effort: stopping matters more than the modes.
        let _ = tcsetattr(stdin(), OptionalActions::Now, &self.cooked);
        // SAFETY: raising a signal at ourselves. Default SIGTSTP stops us here; the
        // SIGCONT handler has run by the time `raise` returns.
        unsafe { libc::raise(libc::SIGTSTP) };
        CONT.store(false, Ordering::Relaxed);
        self.apply()
    }
}

/// Raw mode derived from the original modes.
fn raw_mode(cooked: &Termios) -> Termios {
    let mut raw = cooked.clone();
    // ISIG off: Ctrl+C / Ctrl+Z / Ctrl+\ are keys; the bindings implement them.
    raw.local_modes -=
        LocalModes::ECHO | LocalModes::ICANON | LocalModes::IEXTEN | LocalModes::ISIG;
    // As cfmakeraw, minus OPOST: no flow control, CR/NL translation, 8th-bit
    // stripping (corrupts UTF-8), parity marks, or SIGINT on a break.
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

fn write_all(mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match rustix::io::write(stdout(), bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                poll_fds(
                    &mut [PollFd::from_borrowed_fd(stdout(), PollFlags::OUT)],
                    None,
                )?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fatal signal takes the lease from a raw tty or from a restore in
    /// progress and keeps it: the interrupted restore cannot hand it back.
    #[test]
    fn fatal_restore_keeps_the_lease() {
        for (from, writes) in [(RAW, Some(true)), (RESTORING, Some(false))] {
            let state = AtomicU8::new(from);
            assert_eq!(take_for_fatal(&state), writes, "from {from}");
            assert_eq!(state.load(Ordering::Relaxed), FATAL, "from {from}");
            let back =
                state.compare_exchange(RESTORING, CLAIMED, Ordering::Release, Ordering::Relaxed);
            assert!(back.is_err(), "FATAL stays");
            assert_eq!(take_for_fatal(&state), None, "taken once");
        }
        for idle in [FREE, CLAIMED] {
            let state = AtomicU8::new(idle);
            assert_eq!(take_for_fatal(&state), None, "nothing raw in {idle}");
            assert_eq!(state.load(Ordering::Relaxed), idle, "untouched");
        }
    }
}
