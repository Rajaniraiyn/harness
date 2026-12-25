//! POSIX tty: termios raw mode; readiness from rt's reactor on duplicates of
//! the input fd and of a self-pipe that SIGWINCH / SIGCONT write to
//! (`poll(2)` only as a zero-timeout confirmation, since reactor readiness
//! may be stale); async-signal-safe restore on SIGTERM, SIGHUP, SIGINT,
//! SIGQUIT, SIGABRT and SIGTSTP left at their default, and on faults
//! (SIGSEGV, …) before the previous handler sees them; the panic hook
//! restores too. Release builds have no panic messages: there a panic is an
//! illegal instruction, and the fault handler says what can be said. A background process leaves the terminal alone.
//!
//! Signals reach the session on its own thread, so a restore interrupts
//! drawing and never mixes with it: on Linux every other thread
//! is started by `rt::linux::spawn_thread`, which blocks them. (Elsewhere GCD and the OS
//! stacks start theirs, and a signal may land on one: the lease then keeps
//! the restores apart, but not a frame being drawn.)
//!
//! The input fd is never switched to `O_NONBLOCK` (that flag lives on the
//! open file description, shared with the parent shell): a read happens only
//! after `poll(2)` said it will not block.
//!
//! Syscalls go through `rustix`; only signal dispositions use `libc`.
//! Everything a signal handler touches is a plain syscall (`write`,
//! `tcsetattr`, `sigaction`, `raise`) or an atomic.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::task::{Context, Poll};

use os::{Modes, Size, TermEvent};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::termios::{
    InputModes, LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcgetwinsize,
    tcsetattr,
};

use crate::lease::{CLAIMED, FATAL, Lease, Op, Slot};

/// What signal handlers and the panic hook need to give the terminal back.
pub(crate) struct Shared {
    pub(crate) lease: Lease,
    /// The cooked modes found when the raw session started.
    saved: Slot<Option<Termios>>,
    /// `Modes::restore` of the session.
    restore: Slot<&'static [u8]>,
    /// The session's input (termios) and output (restore bytes) fds.
    input: AtomicI32,
    output: AtomicI32,
}

impl Shared {
    pub(crate) const fn new() -> Self {
        Self {
            lease: Lease::new(),
            saved: Slot::new(None),
            restore: Slot::new(&[]),
            input: AtomicI32::new(-1),
            output: AtomicI32::new(-1),
        }
    }
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("lease", &self.lease)
            .finish_non_exhaustive()
    }
}

/// The process's one terminal lease.
static SHARED: Shared = Shared::new();

/// The longest a restore waits for a terminal nobody reads.
const RESTORE_WAIT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 200_000_000,
};

/// Whether another job has the terminal: its modes are not ours to change,
/// and trying would stop us (SIGTTOU), even in a fatal handler. A terminal
/// that is not our controlling one has no jobs. Async-signal-safe.
fn in_background(fd: BorrowedFd<'_>) -> bool {
    rustix::termios::tcgetpgrp(fd).is_ok_and(|front| front != rustix::process::getpgrp())
}

/// Put back the saved modes, then write the restore bytes, unless the
/// terminal is another job's by now. Async-signal-safe.
///
/// # Safety
/// The caller moved `sh.lease` from `RAW` to `RESTORING` or `FATAL`.
unsafe fn put_back(sh: &Shared) -> io::Result<()> {
    // SAFETY: per the contract, no writer exists while we read.
    let saved = unsafe { sh.saved.get() };
    // SAFETY: as above.
    let bytes = unsafe { sh.restore.get() };
    let input = sh.input.load(Ordering::Acquire);
    let output = sh.output.load(Ordering::Acquire);
    // SAFETY: the session keeps its fds open while the lease is not `FREE`.
    if input >= 0 && in_background(unsafe { BorrowedFd::borrow_raw(input) }) {
        return Ok(());
    }
    // Modes first: the escape write can block on a stalled pty, and a fatal
    // signal arriving meanwhile must not leave the tty raw.
    let mut r = Ok(());
    if let Some(t) = saved
        && input >= 0
    {
        // SAFETY: as above.
        let fd = unsafe { BorrowedFd::borrow_raw(input) };
        r = tcsetattr(fd, OptionalActions::Now, t).map_err(io::Error::from);
    }
    if output >= 0 {
        // SAFETY: as above.
        let fd = unsafe { BorrowedFd::borrow_raw(output) };
        r = r.and(write_patiently(fd, bytes));
    }
    r
}

/// Restore if raw; idempotent; async-signal-safe.
pub(crate) fn restore(sh: &Shared) -> io::Result<()> {
    let mut r = Ok(());
    sh.lease.restore(|| {
        // SAFETY: `Lease::restore` runs this holding `RESTORING`.
        r = unsafe { put_back(sh) };
    });
    r
}

/// A fatal exit: take the lease for good and put the terminal back.
/// Async-signal-safe.
pub(crate) fn fatal_restore(sh: &Shared) {
    if sh.lease.fatal() {
        // Also when a restore was in progress (on another thread, or the code
        // this handler interrupted, which never resumes): the modes and bytes
        // are safe to apply twice. SAFETY: we moved the lease to `FATAL`.
        let _ = unsafe { put_back(sh) };
    }
}

/// Self-pipe `(read, write)`, created once per process and never closed.
static WAKE: OnceLock<(OwnedFd, OwnedFd)> = OnceLock::new();
/// Its write end for signal handlers; `-1` until the pipe exists.
static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);
static WINCH: AtomicBool = AtomicBool::new(false);
static CONT: AtomicBool = AtomicBool::new(false);

const WAKE_SIGNALS: [libc::c_int; 2] = [libc::SIGWINCH, libc::SIGCONT];
const FATAL_SIGNALS: [libc::c_int; 5] = [
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGABRT,
];
/// Raised by the faulting instruction itself.
const FAULT_SIGNALS: [libc::c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGFPE,
    libc::SIGILL,
    libc::SIGTRAP,
];
/// What a panic raises under `panic=immediate-abort`: `ud2` on x86, `brk` on
/// Arm.
const PANIC_SIGNALS: [libc::c_int; 2] = [libc::SIGILL, libc::SIGTRAP];
/// What handled [`FAULT_SIGNALS`] before us (std's stack-overflow report).
static FAULT_NEXT: OnceLock<[libc::sigaction; FAULT_SIGNALS.len()]> = OnceLock::new();

extern "C" fn on_wake(sig: libc::c_int) {
    // A failed write sets errno on libc backends: the interrupted code must
    // still see its own.
    let saved_errno = errno::errno();
    let flag = if sig == libc::SIGWINCH { &WINCH } else { &CONT };
    flag.store(true, Ordering::Release);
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
    fatal_restore(&SHARED);
    // SAFETY: async-signal-safe; with the default disposition back, the
    // re-raised signal (blocked until this handler returns) ends the process.
    unsafe { libc::signal(sig, libc::SIG_DFL) };
    // SAFETY: as above.
    unsafe { libc::raise(sig) };
}

/// A crash: give the terminal back, then let the previous handler have it.
extern "C" fn on_fault(sig: libc::c_int, info: *mut libc::siginfo_t, _context: *mut libc::c_void) {
    fatal_restore(&SHARED);
    let stderr = rustix::stdio::stderr();
    if PANIC_SIGNALS.contains(&sig) && !in_background(stderr) {
        let _ = write_patiently(stderr, crate::PANICKED);
    }
    // SAFETY: the kernel passes a valid `siginfo_t` (`SA_SIGINFO`).
    let sent = unsafe { (*info).si_code } <= 0;
    let next = FAULT_SIGNALS
        .iter()
        .position(|&s| s == sig)
        .zip(FAULT_NEXT.get())
        .map(|(i, next)| &next[i]);
    match next {
        // Returning runs the faulting instruction again, now under `next`.
        // SAFETY: putting back the disposition we replaced.
        Some(next) if !sent => unsafe {
            libc::sigaction(sig, next, std::ptr::null_mut());
        },
        // Sent by `kill`: there is no instruction to fault again.
        _ => on_fatal(sig),
    }
}

/// SIGTSTP (only replaced over the default): cooked modes, stop, and on
/// `fg` the SIGCONT handler reports [`TermEvent::Resumed`], whose poll puts
/// raw mode back.
extern "C" fn on_tstp(sig: libc::c_int) {
    let saved_errno = errno::errno();
    let _ = restore(&SHARED);
    // SAFETY: async-signal-safe; the default action of SIGTSTP stops us.
    unsafe { libc::signal(sig, libc::SIG_DFL) };
    // SAFETY: an all-zero sigset is a valid value to initialise.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: valid out-pointer.
    unsafe { libc::sigemptyset(&raw mut set) };
    // SAFETY: valid set pointer.
    unsafe { libc::sigaddset(&raw mut set, sig) };
    // SAFETY: unblock the signal this handler runs under so the raise below
    // takes effect now (the mask is restored when the handler returns).
    unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut()) };
    // SAFETY: stops the process here until SIGCONT.
    unsafe { libc::raise(sig) };
    // Continued: handle the next stop too.
    let _ = set_handler(
        sig,
        on_tstp as extern "C" fn(libc::c_int) as libc::sighandler_t,
    );
    errno::set_errno(saved_errno);
}

/// Install `handler` for `sig` (`SA_RESTART`, empty mask); returns the old action.
fn set_handler(sig: libc::c_int, handler: libc::sighandler_t) -> io::Result<libc::sigaction> {
    // Don't break blocking syscalls on other threads that get the signal.
    set_action(sig, handler, libc::SA_RESTART)
}

fn set_action(
    sig: libc::c_int,
    handler: libc::sighandler_t,
    flags: libc::c_int,
) -> io::Result<libc::sigaction> {
    // SAFETY: an all-zero `sigaction` is a valid value (no flags, empty mask).
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = handler;
    sa.sa_flags = flags;
    // SAFETY: valid out-pointer to our local mask.
    unsafe { libc::sigemptyset(&raw mut sa.sa_mask) };
    // SAFETY: as for `sa`.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers; the handlers only touch atomics and
    // async-signal-safe calls.
    if unsafe { libc::sigaction(sig, &raw const sa, &raw mut old) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(old)
}

fn action(sig: libc::c_int) -> io::Result<libc::sigaction> {
    // SAFETY: as in `set_handler`.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: query only (null new action).
    if unsafe { libc::sigaction(sig, std::ptr::null(), &raw mut old) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(old)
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

/// The self-pipe's read end, creating the pipe on first use.
fn wake_pipe() -> io::Result<BorrowedFd<'static>> {
    if WAKE.get().is_none() {
        // A pipe made by a losing racer is dropped (closed).
        let _ = WAKE.set(new_pipe()?);
    }
    let pair = WAKE
        .get()
        .ok_or_else(|| os::error(io::ErrorKind::Other, "self-pipe unavailable"))?;
    WAKE_WRITE.store(pair.1.as_raw_fd(), Ordering::Release);
    Ok(pair.0.as_fd())
}

fn drain(fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    while rustix::io::read(fd, &mut buf).is_ok_and(|n| n > 0) {}
}

fn poll_fds(fds: &mut [PollFd<'_>], timeout: Option<&Timespec>) -> io::Result<usize> {
    loop {
        match poll(fds, timeout) {
            Ok(n) => return Ok(n),
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Write all of `bytes`, however long the terminal takes.
fn write_all(fd: BorrowedFd<'_>, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match rustix::io::write(fd, bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                poll_fds(&mut [PollFd::from_borrowed_fd(fd, PollFlags::OUT)], None)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Write `bytes`, giving up on a terminal that takes none for
/// [`RESTORE_WAIT`]. The fd may be blocking, and `POLLOUT` only promises
/// room for one byte: more could block for good. Async-signal-safe.
fn write_patiently(fd: BorrowedFd<'_>, bytes: &[u8]) -> io::Result<()> {
    for byte in bytes.chunks(1) {
        let mut room = [PollFd::from_borrowed_fd(fd, PollFlags::OUT)];
        if poll_fds(&mut room, Some(&RESTORE_WAIT))? == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        write_all(fd, byte)?;
    }
    Ok(())
}

/// Raw mode derived from the cooked modes (as `cfmakeraw`, minus `OPOST`, so
/// `\n` output still works).
pub(crate) fn raw_mode(cooked: &Termios) -> Termios {
    let mut raw = cooked.clone();
    // ISIG off: Ctrl+C / Ctrl+Z / Ctrl+\ are keys; the app binds them.
    raw.local_modes -=
        LocalModes::ECHO | LocalModes::ICANON | LocalModes::IEXTEN | LocalModes::ISIG;
    // No flow control, CR/NL translation, 8th-bit stripping (corrupts
    // UTF-8), parity marks, or SIGINT on a break.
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

/// Restore on panic (the release profile aborts, so Drop never runs). Where a
/// panic is a trap no hook runs, [`on_fault`] does it, and `take_hook` alone
/// would put std's own hook in the program.
fn install_panic_hook() {
    #[cfg(not(panic = "immediate-abort"))]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let _ = restore(&SHARED);
                prev(info);
            }));
        });
    }
}

/// [`on_fault`] for the rest of the process, terminal or not.
fn install_fault_handlers() -> io::Result<()> {
    if FAULT_NEXT.get().is_some() {
        return Ok(());
    }
    let mut next = [action(FAULT_SIGNALS[0])?; FAULT_SIGNALS.len()];
    for (next, sig) in next.iter_mut().zip(FAULT_SIGNALS).skip(1) {
        *next = action(sig)?;
    }
    if FAULT_NEXT.set(next).is_ok() {
        let fault = on_fault as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
            as libc::sighandler_t;
        for sig in FAULT_SIGNALS {
            // On the alternate stack: the fault may be a stack overflow.
            set_action(sig, fault, libc::SA_SIGINFO | libc::SA_ONSTACK)?;
        }
    }
    Ok(())
}

/// The two fds of a terminal session.
#[derive(Debug)]
enum Fds {
    /// stdin / stdout (never closed).
    Std,
    /// Opened by the caller (e.g. `/dev/tty`, a pty in tests).
    Owned { input: OwnedFd, output: OwnedFd },
}

impl Fds {
    fn input(&self) -> BorrowedFd<'_> {
        match self {
            Self::Std => rustix::stdio::stdin(),
            Self::Owned { input, .. } => input.as_fd(),
        }
    }

    fn output(&self) -> BorrowedFd<'_> {
        match self {
            Self::Std => rustix::stdio::stdout(),
            Self::Owned { output, .. } => output.as_fd(),
        }
    }
}

/// An interactive tty.
pub(crate) struct Console {
    fds: Fds,
    /// The self-pipe's read end.
    wake: BorrowedFd<'static>,
    /// `Some` during a raw session: the modes to (re)apply.
    raw: Option<Termios>,
    /// `Modes::enable` of the session, written again on resume.
    enable: &'static [u8],
    /// Reactor registrations of duplicates of the input fd and the self-pipe.
    ready: Option<[rt::Registration; 2]>,
    /// Dispositions replaced for the current raw session.
    replaced: Vec<(libc::c_int, libc::sigaction)>,
    /// Back from a stop ([`take_back`](Self::take_back)), not yet reported.
    resumed: bool,
    /// Input ended (EOF / EIO): report `Closed` from now on.
    closed: bool,
}

impl std::fmt::Debug for Console {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Console")
            .field("fds", &self.fds)
            .field("raw", &self.raw.is_some())
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

fn busy() -> io::Error {
    os::error(
        io::ErrorKind::ResourceBusy,
        "the terminal is already in raw mode for another editor",
    )
}

impl Console {
    /// `None` if `fds` are not both a usable tty.
    fn open(fds: Fds) -> io::Result<Result<Self, Fds>> {
        if tcgetattr(fds.input()).is_err() || !rustix::termios::isatty(fds.output()) {
            return Ok(Err(fds));
        }
        // macOS `poll` does not support some device fds such as `/dev/tty`
        // (POLLNVAL at once): treat such input as non-interactive.
        let mut probe = [PollFd::from_borrowed_fd(fds.input(), PollFlags::IN)];
        if poll(&mut probe, Some(&Timespec::default())).is_err()
            || probe[0].revents().contains(PollFlags::NVAL)
        {
            return Ok(Err(fds));
        }
        let wake = wake_pipe()?;
        Ok(Ok(Self {
            fds,
            wake,
            raw: None,
            enable: &[],
            ready: None,
            replaced: Vec::new(),
            resumed: false,
            closed: false,
        }))
    }

    pub(crate) fn size(&self) -> Size {
        [self.fds.output(), self.fds.input()]
            .into_iter()
            .find_map(|fd| tcgetwinsize(fd).ok().filter(|ws| ws.ws_col > 0))
            .map_or(Size::FALLBACK, |ws| Size::new(ws.ws_col, ws.ws_row))
    }

    pub(crate) fn enter_raw(&mut self, modes: Modes) -> io::Result<()> {
        if self.raw.is_some() {
            return Ok(());
        }
        if SHARED.lease.apply(Op::Claim).is_none() {
            return Err(busy());
        }
        // The cooked modes, read while we own the terminal (never another
        // session's raw modes).
        let cooked = match tcgetattr(self.fds.input()) {
            Ok(t) => t,
            Err(e) => {
                SHARED.lease.release();
                return Err(e.into());
            }
        };
        let raw = raw_mode(&cooked);
        // SAFETY: we hold `CLAIMED`: no restore reads the slots until `RAW`.
        unsafe { SHARED.saved.set(Some(cooked)) };
        // SAFETY: as above.
        unsafe { SHARED.restore.set(modes.restore) };
        SHARED
            .input
            .store(self.fds.input().as_raw_fd(), Ordering::Release);
        SHARED
            .output
            .store(self.fds.output().as_raw_fd(), Ordering::Release);
        WINCH.store(false, Ordering::Relaxed);
        CONT.store(false, Ordering::Relaxed);
        install_panic_hook();
        let _ = SHARED.lease.apply(Op::Publish);
        self.raw = Some(raw);
        self.enable = modes.enable;
        let r = self.install_handlers().and_then(|()| self.apply(true));
        if r.is_err() {
            let _ = self.leave_raw();
        }
        r
    }

    pub(crate) fn leave_raw(&mut self) -> io::Result<()> {
        if self.raw.take().is_none() {
            return Ok(());
        }
        let r = restore(&SHARED);
        for (sig, old) in self.replaced.drain(..) {
            // SAFETY: putting back the disposition we replaced.
            unsafe { libc::sigaction(sig, &raw const old, std::ptr::null_mut()) };
        }
        // Release only once no restore on another thread still reads the slots.
        SHARED.lease.release();
        // A terminal that hung up has no modes left to restore.
        if self.closed { Ok(()) } else { r }
    }

    fn install_handlers(&mut self) -> io::Result<()> {
        let wake = on_wake as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let fatal = on_fatal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let tstp = on_tstp as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let always = WAKE_SIGNALS.map(|s| (s, wake, true));
        let fatals = FATAL_SIGNALS.map(|s| (s, fatal, false));
        for (sig, handler, always) in
            always
                .into_iter()
                .chain(fatals)
                .chain([(libc::SIGTSTP, tstp, false)])
        {
            // Respect an application's own handler (or SIG_IGN) for the
            // terminating and stopping signals.
            if !always && action(sig)?.sa_sigaction != libc::SIG_DFL {
                continue;
            }
            let old = set_handler(sig, handler)?;
            self.replaced.push((sig, old));
        }
        Ok(())
    }

    /// (Re-)apply raw mode and the session's enable bytes (start, resume).
    fn apply(&mut self, starting: bool) -> io::Result<()> {
        let Some(raw) = &self.raw else {
            return Ok(());
        };
        // Back from a stop whose handler restored the modes: `RAW` first,
        // so a fatal signal from here on restores again.
        let restored = SHARED.lease.get() == CLAIMED && SHARED.lease.apply(Op::Publish).is_some();
        // In the background this stops us until `fg`.
        tcsetattr(self.fds.input(), OptionalActions::Now, raw)?;
        if !restored && !starting {
            // Continued without a restore (SIGSTOP, a bare SIGCONT): undo the
            // old modes, since some are a stack (kitty's keyboard flags).
            // SAFETY: this session holds the lease; only it writes the slot.
            let undo = unsafe { SHARED.restore.get() };
            write_all(self.fds.output(), undo)?;
        }
        write_all(self.fds.output(), self.enable)
    }

    /// Job-control stop (the app's Ctrl+Z): cooked modes, `SIGTSTP`, and
    /// raw mode again on `fg`, before this returns; the next
    /// [`poll_event`](Self::poll_event) reports `Resumed`.
    pub(crate) fn suspend(&mut self) -> io::Result<()> {
        if self.raw.is_none() {
            return Ok(());
        }
        let r = restore(&SHARED);
        // SAFETY: raising a signal at ourselves; the default action (or our
        // handler, which then finds nothing to restore) stops the process.
        unsafe { libc::raise(libc::SIGTSTP) };
        // Also when SIGTSTP is ignored and no SIGCONT comes. (A handler still
        // to run only applies it again.)
        CONT.store(true, Ordering::Release);
        r.and(self.take_back())
    }

    /// Continued after a stop, whoever asked for it: the shell may have reset
    /// the tty, so raw mode goes back on before anything is drawn or read
    /// (after `bg` that stops us again: the screen is the shell's).
    fn take_back(&mut self) -> io::Result<()> {
        if CONT.swap(false, Ordering::AcqRel) {
            self.resumed = true;
            self.apply(false)?;
        }
        Ok(())
    }

    /// Readiness of the input and the self-pipe, registered on first use.
    fn registrations(&mut self) -> io::Result<&[rt::Registration; 2]> {
        if self.ready.is_none() {
            let watch = |fd: BorrowedFd<'_>| -> io::Result<rt::Registration> {
                let fd = rustix::io::fcntl_dupfd_cloexec(fd, 0)?;
                rt::Registration::new(fd, rt::Interest::READABLE)
            };
            self.ready = Some([watch(self.fds.input())?, watch(self.wake)?]);
        }
        self.ready
            .as_ref()
            .ok_or_else(|| os::error(io::ErrorKind::Other, "unreachable"))
    }

    pub(crate) fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<TermEvent>> {
        loop {
            if WINCH.swap(false, Ordering::AcqRel) {
                return Poll::Ready(Ok(TermEvent::Resize(self.size())));
            }
            if let Err(e) = self.take_back() {
                return Poll::Ready(Err(e));
            }
            if std::mem::take(&mut self.resumed) {
                return Poll::Ready(Ok(TermEvent::Resumed));
            }
            if self.closed {
                return Poll::Ready(Ok(TermEvent::Closed));
            }
            let regs = match self.registrations() {
                Ok(r) => r,
                Err(e) => return Poll::Ready(Err(e)),
            };
            let mut events = [None, None];
            for (reg, ev) in regs.iter().zip(&mut events) {
                match reg.poll_ready(cx, rt::Interest::READABLE) {
                    Poll::Ready(Ok(e)) => *ev = Some(e),
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => {}
                }
            }
            if events.iter().all(Option::is_none) {
                return Poll::Pending;
            }
            // One zero-timeout check of both: readiness is sticky, so it may be old.
            let mut fds = [
                PollFd::from_borrowed_fd(self.fds.input(), PollFlags::IN),
                PollFd::from_borrowed_fd(self.wake, PollFlags::IN),
            ];
            if let Err(e) = poll_fds(&mut fds, Some(&Timespec::default())) {
                return Poll::Ready(Err(e));
            }
            let input = !fds[0].revents().is_empty();
            let woke = !fds[1].revents().is_empty();
            if woke {
                drain(self.wake);
            }
            // The pipe is empty now (or was): its next write is a new edge.
            if let (Some(ev), Some(regs)) = (events[1], &self.ready) {
                regs[1].clear_ready(ev);
            }
            if !input {
                if let (Some(ev), Some(regs)) = (events[0], &self.ready) {
                    regs[0].clear_ready(ev);
                }
                continue;
            }
            match self.read() {
                Ok(Some(ev)) => return Poll::Ready(Ok(ev)),
                Ok(None) => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    /// One `read(2)` (poll said it will not block).
    fn read(&mut self) -> io::Result<Option<TermEvent>> {
        const CHUNK: usize = 4096;
        let mut buf = vec![0u8; CHUNK];
        match rustix::io::read(self.fds.input(), &mut buf) {
            // EIO: the controlling terminal is gone.
            Ok(0) | Err(Errno::IO) => {
                self.closed = true;
                Ok(Some(TermEvent::Closed))
            }
            Ok(n) => {
                buf.truncate(n);
                Ok(Some(TermEvent::Bytes(buf)))
            }
            Err(Errno::INTR | Errno::AGAIN) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        // Another thread crashed and is giving the terminal back: nothing may
        // be drawn into or after that. The process ends in a moment.
        while SHARED.lease.get() == FATAL {
            std::thread::park();
        }
        self.take_back()?;
        write_all(self.fds.output(), bytes)
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.leave_raw();
    }
}

/// The terminal behind stdin/stdout, or the piped fallback.
pub(crate) fn open_std() -> io::Result<crate::Inner> {
    install_fault_handlers()?;
    Ok(match Console::open(Fds::Std)? {
        Ok(c) => crate::Inner::Console(c),
        Err(_) => crate::Inner::Piped(crate::piped::Piped::new(
            std::fs::File::from(rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdin(), 0)?),
            std::fs::File::from(rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdout(), 0)?),
        )),
    })
}

/// The terminal behind caller-owned fds, or the piped fallback over them.
pub(crate) fn open_fds(input: OwnedFd, output: OwnedFd) -> io::Result<crate::Inner> {
    install_fault_handlers()?;
    Ok(match Console::open(Fds::Owned { input, output })? {
        Ok(c) => crate::Inner::Console(c),
        Err(Fds::Owned { input, output }) => {
            crate::Inner::Piped(crate::piped::Piped::new(input.into(), output.into()))
        }
        Err(Fds::Std) => return Err(os::error(io::ErrorKind::Other, "unreachable")),
    })
}

// Miri has no terminals.
#[cfg(test)]
#[cfg(not(miri))]
mod tests;
