//! Portable async I/O interest façade → platform reactors.

use std::io;
use std::sync::atomic::{AtomicU8, Ordering};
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

/// Observed readiness.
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

    #[inline]
    pub(crate) const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }
}

/// Shared readiness cell for platform reactors (`AtomicWaker` + ready bits).
pub(crate) struct RegReady {
    pub waker: AtomicWaker,
    ready: AtomicU8,
}

impl RegReady {
    #[inline]
    pub fn new() -> Self {
        Self {
            waker: AtomicWaker::new(),
            ready: AtomicU8::new(0),
        }
    }

    #[inline]
    pub fn mark(&self, bits: u8) {
        self.ready.fetch_or(bits, Ordering::Release);
        self.waker.wake();
    }

    /// Consume readiness matching `interest`; leave sibling bits set (edge-trigger safe).
    pub fn poll(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<Ready>> {
        self.waker.register(cx.waker());
        let mask = interest.bits();
        loop {
            let cur = self.ready.load(Ordering::Acquire);
            let got = cur & mask;
            if got == 0 {
                return Poll::Pending;
            }
            if self
                .ready
                .compare_exchange(cur, cur & !got, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Poll::Ready(Ok(Ready::from_bits(got)));
            }
        }
    }
}

/// Register a file descriptor / handle for readiness notifications.
///
/// On Apple this maps to `dispatch_source`; Windows to IOCP; Linux to
/// io_uring/epoll. The portable type never pretends IOCP is “epoll with
/// another name” — raw handles live under [`crate::platform`].
pub trait AsyncInterest {
    /// Poll for readiness matching `interest`.
    fn poll_ready(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<Ready>>;
}

/// Opaque registration owned by the platform reactor.
pub struct Registration {
    inner: crate::platform::IoRegistration,
}

impl Registration {
    /// Register `fd` (POSIX) or a socket/handle (Windows) with the process reactor.
    pub fn new(fd: crate::platform::RawIo, interest: Interest) -> io::Result<Self> {
        Ok(Self {
            inner: crate::platform::IoRegistration::new(fd, interest)?,
        })
    }

    pub fn poll_ready(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<Ready>> {
        self.inner.poll_ready(cx, interest)
    }
}

impl AsyncInterest for Registration {
    fn poll_ready(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<Ready>> {
        Registration::poll_ready(self, cx, interest)
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    struct Flag(std::sync::atomic::AtomicBool);
    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn reg_ready_masks_interest() {
        let cell = RegReady::new();
        let flag = Arc::new(Flag(std::sync::atomic::AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        let mut cx = Context::from_waker(&waker);
        assert!(cell.poll(&mut cx, Interest::READABLE).is_pending());
        cell.mark(Ready::READABLE.bits() | Ready::WRITABLE.bits());
        assert!(flag.0.load(std::sync::atomic::Ordering::SeqCst));
        match cell.poll(&mut cx, Interest::READABLE) {
            Poll::Ready(Ok(r)) => {
                assert!(r.is_readable());
                assert!(!r.is_writable());
            }
            _ => panic!("expected readable"),
        }
        match cell.poll(&mut cx, Interest::WRITABLE) {
            Poll::Ready(Ok(r)) => {
                assert!(r.is_writable());
            }
            _ => panic!("expected writable"),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reg_ready_masks_interest() {
        super::checks::reg_ready_masks_interest();
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn reg_ready_masks_interest() {
        super::checks::reg_ready_masks_interest();
    }
}
