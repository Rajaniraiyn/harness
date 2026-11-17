//! Readiness-based I/O registration → platform reactors.
//!
//! Readiness is edge-style and sticky: once observed it stays set until the
//! caller reports `WouldBlock` via [`Registration::clear_ready`] (or uses
//! [`Registration::poll_io`], which does it for you).

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};

use atomic_waker::AtomicWaker;

/// Readiness interest bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interest(u8);

impl Interest {
    pub const READABLE: Self = Self(0b01);
    pub const WRITABLE: Self = Self(0b10);
    pub const READ_WRITE: Self = Self(0b11);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }
}

/// Observed readiness. Errors / hang-ups report both readable and writable so
/// the next I/O call surfaces them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready(pub(crate) u8);

impl Ready {
    pub const EMPTY: Self = Self(0);
    pub const READABLE: Self = Self(0b01);
    pub const WRITABLE: Self = Self(0b10);

    #[inline]
    pub const fn is_readable(self) -> bool {
        self.0 & Self::READABLE.0 != 0
    }

    #[inline]
    pub const fn is_writable(self) -> bool {
        self.0 & Self::WRITABLE.0 != 0
    }

    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }
}

/// Readiness snapshot from [`Registration::poll_ready`]; pass back to
/// [`Registration::clear_ready`] after the I/O call returned `WouldBlock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadyEvent {
    ready: Ready,
    tick: u32,
}

impl ReadyEvent {
    #[inline]
    pub const fn ready(self) -> Ready {
        self.ready
    }
}

const BITS: u32 = 0xff;

/// Shared readiness cell for platform reactors: `AtomicWaker` + `tick << 8 | bits`.
///
/// The tick bumps on every [`mark`](Self::mark) so a [`clear`](Self::clear)
/// never discards readiness that arrived after the caller's snapshot.
pub(crate) struct RegReady {
    waker: AtomicWaker,
    state: AtomicU32,
}

impl RegReady {
    #[inline]
    pub fn new() -> Self {
        Self {
            waker: AtomicWaker::new(),
            state: AtomicU32::new(0),
        }
    }

    #[inline]
    pub fn mark(&self, bits: u8) {
        let _ = self
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
                Some((s & !BITS).wrapping_add(1 << 8) | (s & BITS) | u32::from(bits))
            });
        self.waker.wake();
    }

    #[inline]
    fn snapshot(&self, interest: Interest) -> Option<ReadyEvent> {
        let s = self.state.load(Ordering::Acquire);
        let got = (s & BITS) as u8 & interest.bits();
        (got != 0).then_some(ReadyEvent {
            ready: Ready(got),
            tick: s >> 8,
        })
    }

    /// Readiness matching `interest`; does **not** consume it.
    pub fn poll(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<ReadyEvent>> {
        if let Some(ev) = self.snapshot(interest) {
            return Poll::Ready(Ok(ev));
        }
        self.waker.register(cx.waker());
        match self.snapshot(interest) {
            Some(ev) => Poll::Ready(Ok(ev)),
            None => Poll::Pending,
        }
    }

    /// Clear `ev`'s bits unless new readiness arrived since `ev` was taken.
    pub fn clear(&self, ev: ReadyEvent) {
        let _ = self
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
                (s >> 8 == ev.tick).then_some(s & !u32::from(ev.ready.0))
            });
    }
}

/// A file descriptor (POSIX) / handle (Windows) registered with the process reactor.
///
/// The fd must stay open until the `Registration` is dropped.
pub struct Registration {
    inner: crate::platform::IoRegistration,
}

/// Raw OS I/O object: `RawFd` on POSIX, `HANDLE` on Windows.
pub type RawIo = crate::platform::RawIo;

impl Registration {
    pub fn new(io: RawIo, interest: Interest) -> io::Result<Self> {
        Ok(Self {
            inner: crate::platform::IoRegistration::new(io, interest)?,
        })
    }

    /// Wait until any of `interest` is ready. Readiness stays set until cleared.
    pub fn poll_ready(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
    ) -> Poll<io::Result<ReadyEvent>> {
        self.inner.poll_ready(cx, interest)
    }

    /// Report that I/O for `ev` hit `WouldBlock`.
    pub fn clear_ready(&self, ev: ReadyEvent) {
        self.inner.clear_ready(ev);
    }

    /// Run `op` when ready; on `WouldBlock`, clear readiness and wait again.
    pub fn poll_io<R>(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
        mut op: impl FnMut(Ready) -> io::Result<R>,
    ) -> Poll<io::Result<R>> {
        loop {
            let ev = match self.poll_ready(cx, interest) {
                Poll::Ready(Ok(ev)) => ev,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            };
            match op(ev.ready) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.clear_ready(ev),
                r => return Poll::Ready(r),
            }
        }
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;
    use std::task::Waker;

    fn ready(p: &Poll<io::Result<ReadyEvent>>) -> Option<ReadyEvent> {
        match p {
            Poll::Ready(Ok(ev)) => Some(*ev),
            _ => None,
        }
    }

    pub fn reg_ready_sticky_until_clear() {
        let cell = RegReady::new();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(cell.poll(&mut cx, Interest::READABLE).is_pending());
        cell.mark(Ready::READABLE.bits() | Ready::WRITABLE.bits());
        let r = ready(&cell.poll(&mut cx, Interest::READABLE)).unwrap();
        assert!(r.ready().is_readable() && !r.ready().is_writable());
        // Partial read: readiness persists across polls until cleared.
        assert!(ready(&cell.poll(&mut cx, Interest::READABLE)).is_some());
        cell.clear(r);
        assert!(cell.poll(&mut cx, Interest::READABLE).is_pending());
        assert!(ready(&cell.poll(&mut cx, Interest::WRITABLE)).is_some());
    }

    pub fn clear_keeps_newer_readiness() {
        let cell = RegReady::new();
        let mut cx = Context::from_waker(Waker::noop());
        cell.mark(Ready::READABLE.bits());
        let old = ready(&cell.poll(&mut cx, Interest::READABLE)).unwrap();
        cell.mark(Ready::READABLE.bits());
        cell.clear(old);
        assert!(ready(&cell.poll(&mut cx, Interest::READABLE)).is_some());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reg_ready_sticky_until_clear() {
        super::checks::reg_ready_sticky_until_clear();
    }

    #[test]
    fn clear_keeps_newer_readiness() {
        super::checks::clear_keeps_newer_readiness();
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn reg_ready_sticky_until_clear() {
        super::checks::reg_ready_sticky_until_clear();
    }

    #[kani::proof]
    fn clear_keeps_newer_readiness() {
        super::checks::clear_keeps_newer_readiness();
    }
}
