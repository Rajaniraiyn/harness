//! Readiness-based I/O registration with the OS reactors.
//!
//! Readiness is sticky: once observed it stays set until the caller reports
//! `WouldBlock` via [`Registration::clear_ready`] (or uses
//! [`Registration::poll_io`], which does it for you).

use std::io;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, ready};

use crate::loom::AtomicU64;
use crate::platform::{self, IoSource as _};
use crate::task::contain;
use crate::waker::AtomicWaker;

/// Readiness interest bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Interest(u8);

impl Interest {
    /// Read readiness.
    pub const READABLE: Self = Self(0b01);
    /// Write readiness.
    pub const WRITABLE: Self = Self(0b10);
    /// Both directions.
    pub const READ_WRITE: Self = Self(0b11);

    /// `true` if every direction of `other` is in `self`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Raw bits (`READABLE = 1`, `WRITABLE = 2`).
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }
}

/// Observed readiness bits (backends). Errors / hang-ups report both.
pub(crate) mod ready_bits {
    /// Readable (or error / hang-up).
    pub(crate) const READABLE: u8 = 0b01;
    /// Writable (or error / hang-up).
    pub(crate) const WRITABLE: u8 = 0b10;
    /// Both directions.
    #[cfg(any(test, target_os = "linux", windows))]
    pub(crate) const BOTH: u8 = READABLE | WRITABLE;
}

/// Readiness snapshot from [`Registration::poll_ready`], bound to that
/// registration; hand it back to [`Registration::clear_ready`] after the I/O
/// call returned `WouldBlock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadyEvent {
    /// The address of the cell it was taken from: an identity, never read through.
    cell: usize,
    /// The state word when taken, its ready bits narrowed to the interest.
    state: u64,
}

impl ReadyEvent {
    /// Readable, or an error / hang-up (which report both directions).
    #[must_use]
    #[inline]
    pub const fn is_readable(self) -> bool {
        self.state & ready_bits::READABLE as u64 != 0
    }

    /// Writable, or an error / hang-up (which report both directions).
    #[must_use]
    #[inline]
    pub const fn is_writable(self) -> bool {
        self.state & ready_bits::WRITABLE as u64 != 0
    }
}

/// State word: ready bits (low 2), armed bits (next 2), then a 30-bit tick
/// per direction (read, then write).
pub(crate) const READY: u64 = 0b0011;
pub(crate) const ARMED_SHIFT: u32 = 2;
const TICK_BITS: u32 = 30;
pub(crate) const TICK: u64 = (1 << TICK_BITS) - 1;

/// Where direction `d`'s tick (`d` = 0 read, 1 write) starts.
pub(crate) const fn tick_shift(d: u32) -> u32 {
    4 + d * TICK_BITS
}

const _: () = assert!(tick_shift(2) == u64::BITS, "rt: readiness word layout");

/// Shared readiness cell: one waker per direction + a state word of ready
/// and armed bits and a tick per direction.
///
/// Backends call [`mark`](Self::mark). A direction's tick bumps on every
/// mark that reports it ready, so a [`clear`](Self::clear) never discards
/// readiness that arrived after the caller's snapshot, while marks of the
/// other direction leave the clear alone. The armed bits record which
/// directions the OS will report without a re-arm, so spurious pending polls
/// cost no syscall.
#[derive(Debug)]
pub(crate) struct RegReady {
    read: AtomicWaker,
    write: AtomicWaker,
    state: AtomicU64,
}

impl RegReady {
    fn update(&self, f: impl FnMut(u64) -> Option<u64>) -> Result<u64, u64> {
        let (set, fetch) = (Ordering::AcqRel, Ordering::Acquire);
        self.state.try_update(set, fetch, f)
    }

    pub(crate) fn new(armed: Interest) -> Self {
        Self {
            read: AtomicWaker::new(),
            write: AtomicWaker::new(),
            state: AtomicU64::new(u64::from(armed.0) << ARMED_SHIFT),
        }
    }

    /// OS event: `ready` bits observed; `disarmed` directions need a re-arm.
    pub(crate) fn mark(&self, ready: u8, disarmed: u8) {
        let _ = self.update(|s| Some(mark_state(s, ready, disarmed)));
        // A direction that became ready, or was disarmed (its waiter must
        // re-arm through a fresh poll), wakes that direction's waiter. Each
        // wake is contained on its own.
        let wake = ready | disarmed;
        if wake & ready_bits::READABLE != 0 {
            contain(|| self.read.wake());
        }
        if wake & ready_bits::WRITABLE != 0 {
            contain(|| self.write.wake());
        }
    }

    fn snapshot(&self, interest: Interest) -> Option<ReadyEvent> {
        let state = snapshot_state(self.state.load(Ordering::Acquire), interest)?;
        Some(ReadyEvent {
            cell: ptr::from_ref(self).addr(),
            state,
        })
    }

    /// Readiness matching `interest`; does **not** consume it.
    pub(crate) fn poll(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<ReadyEvent> {
        if let Some(ev) = self.snapshot(interest) {
            return Poll::Ready(ev);
        }
        if interest.contains(Interest::READABLE) {
            self.read.register(cx.waker());
        }
        if interest.contains(Interest::WRITABLE) {
            self.write.register(cx.waker());
        }
        self.snapshot(interest).map_or(Poll::Pending, Poll::Ready)
    }

    /// Mark `interest` armed; returns every armed direction if any was new.
    pub(crate) fn arm(&self, interest: Interest) -> Option<Interest> {
        let prev = self.update(|s| arm_state(s, interest)).ok()?;
        let armed = (prev >> ARMED_SHIFT) as u8 | interest.0;
        Some(Interest(armed & Interest::READ_WRITE.0))
    }

    /// The directions currently armed.
    #[cfg(windows)]
    pub(crate) fn armed(&self) -> Interest {
        Interest((self.state.load(Ordering::Acquire) >> ARMED_SHIFT) as u8 & Interest::READ_WRITE.0)
    }

    pub(crate) fn disarm(&self, interest: Interest) {
        let _ = self.update(|s| Some(s & !(u64::from(interest.0) << ARMED_SHIFT)));
    }

    /// Clear each direction of `ev` unless readiness of that direction
    /// arrived since `ev` was taken. An event of another cell clears nothing.
    pub(crate) fn clear(&self, ev: ReadyEvent) {
        if ev.cell == ptr::from_ref(self).addr() {
            let _ = self.update(|s| clear_state(s, ev.state));
        }
    }
}

/// Direction `d`'s tick in `s`.
pub(crate) const fn tick(s: u64, d: u32) -> u64 {
    s >> tick_shift(d) & TICK
}

pub(crate) const fn mark_state(mut s: u64, ready: u8, disarmed: u8) -> u64 {
    s &= !(((disarmed & 0b11) as u64) << ARMED_SHIFT);
    let mut d = 0;
    while d < 2 {
        if ready & (1 << d) != 0 {
            let at = tick_shift(d);
            s = (s & !(TICK << at)) | (tick(s, d).wrapping_add(1) & TICK) << at;
        }
        d += 1;
    }
    s | (ready as u64 & READY)
}

/// `s` with its ready bits narrowed to `interest`, if any is left.
pub(crate) fn snapshot_state(s: u64, interest: Interest) -> Option<u64> {
    let got = s & READY & u64::from(interest.0);
    (got != 0).then_some(s & !READY | got)
}

pub(crate) const fn arm_state(s: u64, interest: Interest) -> Option<u64> {
    let want = (interest.0 as u64) << ARMED_SHIFT;
    if s & want == want {
        None
    } else {
        Some(s | want)
    }
}

/// Clear the ready bit of each direction of snapshot `ev` whose tick is
/// still the one `ev` saw.
pub(crate) fn clear_state(s: u64, ev: u64) -> Option<u64> {
    let stale = (0..2)
        .filter(|&d| ev & (1 << d) != 0 && tick(s, d) == tick(ev, d))
        .fold(0, |m, d| m | 1 << d);
    (s & stale != 0).then_some(s & !stale)
}

/// A file descriptor (POSIX) / socket (Windows) registered with the OS
/// reactor, which it owns.
///
/// Drop deregisters without blocking; the object closes once the OS is done
/// with it. Access it through `AsFd` / `AsRawFd` on POSIX and `AsSocket` /
/// `AsRawSocket` on Windows. Each direction has its own waiter, so separate
/// tasks can wait for [`Interest::READABLE`] and [`Interest::WRITABLE`];
/// one waiter per direction (a second replaces the first's waker).
///
/// Under [`Sim::block_on`](crate::sim::Sim::block_on) registration fails
/// with [`io::ErrorKind::Unsupported`]: simulated worlds use channels.
#[derive(Debug)]
pub struct Registration {
    ready: Arc<RegReady>,
    source: platform::OsIo,
    /// Directions the OS source was installed for.
    interest: Interest,
}

/// Owned OS I/O object: `OwnedFd` on POSIX, `OwnedSocket` on Windows.
pub type OwnedIo = platform::OwnedIo;

impl Registration {
    /// Take ownership of `io` and register it for `interest`.
    ///
    /// # Errors
    /// The OS rejected the registration (unsupported object or OS version),
    /// or this runs inside a simulation ([`io::ErrorKind::Unsupported`]);
    /// `io` is closed.
    pub fn new(io: impl Into<OwnedIo>, interest: Interest) -> io::Result<Self> {
        let io = io.into();
        #[cfg(feature = "sim")]
        if crate::sim::current().is_some() {
            drop(io);
            return Err(io::ErrorKind::Unsupported.into());
        }
        let ready = Arc::new(RegReady::new(interest));
        let source = platform::OsIo::new(io, interest, &ready)?;
        Ok(Self {
            ready,
            source,
            interest,
        })
    }

    /// Wait until any of `interest` is ready. Readiness stays set until cleared.
    ///
    /// # Errors
    /// Re-arming the OS registration failed, or `interest` names a direction
    /// the registration was not created for ([`io::ErrorKind::InvalidInput`]).
    pub fn poll_ready(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
    ) -> Poll<io::Result<ReadyEvent>> {
        if !self.interest.contains(interest) {
            return Poll::Ready(Err(io::ErrorKind::InvalidInput.into()));
        }
        if let Poll::Ready(ev) = self.ready.poll(cx, interest) {
            return Poll::Ready(Ok(ev));
        }
        if let Some(armed) = self.ready.arm(interest)
            && let Err(e) = self.source.arm(armed)
        {
            self.ready.disarm(interest);
            return Poll::Ready(Err(e));
        }
        Poll::Pending
    }

    /// Report that I/O for `ev` hit `WouldBlock`: each of its directions
    /// stays set only if it turned ready again since `ev` was taken.
    pub fn clear_ready(&self, ev: ReadyEvent) {
        self.ready.clear(ev);
    }

    /// Run `op` when ready; on `WouldBlock`, clear readiness and wait again.
    ///
    /// `op` must not block (the object is nonblocking), and `interest`
    /// should be the one direction `op` performs.
    ///
    /// # Errors
    /// `op`'s error, or a failed re-arm.
    pub fn poll_io<R>(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
        mut op: impl FnMut() -> io::Result<R>,
    ) -> Poll<io::Result<R>> {
        loop {
            let ev = ready!(self.poll_ready(cx, interest))?;
            match op() {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.clear_ready(ev),
                r => return Poll::Ready(r),
            }
        }
    }
}

#[cfg(unix)]
impl std::os::fd::AsRawFd for Registration {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.source.raw()
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for Registration {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        // SAFETY: the source owns the fd and keeps it open while `self` lives.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(self.source.raw()) }
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawSocket for Registration {
    fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
        self.source.raw()
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsSocket for Registration {
    fn as_socket(&self) -> std::os::windows::io::BorrowedSocket<'_> {
        // SAFETY: the source owns the socket and keeps it open while `self` lives.
        unsafe { std::os::windows::io::BorrowedSocket::borrow_raw(self.source.raw()) }
    }
}

#[cfg(all(test, not(loom)))]
mod tests;

#[cfg(all(test, loom))]
mod loom_tests;
