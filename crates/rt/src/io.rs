//! Readiness-based I/O registration → OS reactors.
//!
//! Readiness is edge-style and sticky: once observed it stays set until the
//! caller reports `WouldBlock` via [`Registration::clear_ready`] (or uses
//! [`Registration::poll_io`], which does it for you).

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};

use atomic_waker::AtomicWaker;

use crate::platform::{self, IoSource as _};

/// Readiness interest bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// Observed readiness. Errors / hang-ups report both readable and writable so
/// the next I/O call surfaces them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready(pub(crate) u8);

impl Ready {
    /// Nothing ready.
    pub const EMPTY: Self = Self(0);
    /// Readable (or error / hang-up).
    pub const READABLE: Self = Self(0b01);
    /// Writable (or error / hang-up).
    pub const WRITABLE: Self = Self(0b10);

    /// Read side ready.
    #[inline]
    pub const fn is_readable(self) -> bool {
        self.0 & Self::READABLE.0 != 0
    }

    /// Write side ready.
    #[inline]
    pub const fn is_writable(self) -> bool {
        self.0 & Self::WRITABLE.0 != 0
    }

    /// Raw bits (`READABLE = 1`, `WRITABLE = 2`).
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
    /// The ready directions.
    #[inline]
    pub const fn ready(self) -> Ready {
        self.ready
    }
}

/// Ready bits (low 2) and armed bits (next 2) of the state word; tick above.
const READY: u32 = 0b0011;
const ARMED_SHIFT: u32 = 2;
const LOW: u32 = 0xff;

/// Shared readiness cell: `AtomicWaker` + `tick << 8 | armed << 2 | ready`.
///
/// Backends call [`mark`](Self::mark). The tick bumps on every mark so a
/// [`clear`](Self::clear) never discards readiness that arrived after the
/// caller's snapshot. The armed bits record which directions the OS will
/// report without a re-arm, so spurious pending polls cost no syscall.
#[derive(Debug)]
pub(crate) struct RegReady {
    waker: AtomicWaker,
    state: AtomicU32,
}

impl RegReady {
    fn new(armed: Interest) -> Self {
        Self {
            waker: AtomicWaker::new(),
            state: AtomicU32::new(u32::from(armed.0) << ARMED_SHIFT),
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    pub(crate) fn for_test() -> Self {
        Self::new(Interest::READ_WRITE)
    }

    fn update(&self, f: impl FnMut(u32) -> Option<u32>) -> Result<u32, u32> {
        self.state
            .try_update(Ordering::AcqRel, Ordering::Acquire, f)
    }

    /// OS event: `ready` bits observed; `disarmed` directions need a re-arm.
    pub(crate) fn mark(&self, ready: u8, disarmed: u8) {
        let _ = self.update(|s| Some(mark_state(s, ready, disarmed)));
        self.waker.wake();
    }

    fn snapshot(&self, interest: Interest) -> Option<ReadyEvent> {
        snapshot_state(self.state.load(Ordering::Acquire), interest)
    }

    /// Readiness matching `interest`; does **not** consume it.
    fn poll(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<ReadyEvent> {
        if let Some(ev) = self.snapshot(interest) {
            return Poll::Ready(ev);
        }
        self.waker.register(cx.waker());
        self.snapshot(interest).map_or(Poll::Pending, Poll::Ready)
    }

    /// Mark `interest` armed; returns every armed direction if any was new.
    fn arm(&self, interest: Interest) -> Option<Interest> {
        let prev = self.update(|s| arm_state(s, interest)).ok()?;
        let armed = (prev >> ARMED_SHIFT) as u8 | interest.0;
        Some(Interest(armed & Interest::READ_WRITE.0))
    }

    fn disarm(&self, interest: Interest) {
        let _ = self.update(|s| Some(s & !(u32::from(interest.0) << ARMED_SHIFT)));
    }

    /// Clear `ev`'s bits unless new readiness arrived since `ev` was taken.
    fn clear(&self, ev: ReadyEvent) {
        let _ = self.update(|s| clear_state(s, ev));
    }
}

const fn mark_state(s: u32, ready: u8, disarmed: u8) -> u32 {
    let low = (s & LOW & !(((disarmed & 0b11) as u32) << ARMED_SHIFT)) | (ready as u32 & READY);
    (s & !LOW).wrapping_add(1 << 8) | low
}

fn snapshot_state(s: u32, interest: Interest) -> Option<ReadyEvent> {
    let got = (s & READY) as u8 & interest.0;
    (got != 0).then_some(ReadyEvent {
        ready: Ready(got),
        tick: s >> 8,
    })
}

const fn arm_state(s: u32, interest: Interest) -> Option<u32> {
    let want = (interest.0 as u32) << ARMED_SHIFT;
    if s & want == want {
        None
    } else {
        Some(s | want)
    }
}

fn clear_state(s: u32, ev: ReadyEvent) -> Option<u32> {
    (s >> 8 == ev.tick).then_some(s & !u32::from(ev.ready.0))
}

/// A file descriptor (POSIX) / socket (Windows) registered with the OS reactor.
///
/// The fd must stay open until the `Registration` is dropped.
#[derive(Debug)]
pub struct Registration {
    ready: Arc<RegReady>,
    source: platform::OsIo,
}

/// Raw OS I/O object: `RawFd` on POSIX, `RawSocket` on Windows.
pub type RawIo = platform::RawIo;

impl Registration {
    /// Register `io` for `interest`, using the current runtime's [`qos::Qos`].
    ///
    /// # Errors
    /// The OS rejected the registration (bad fd, unsupported object or OS version).
    pub fn new(io: RawIo, interest: Interest) -> io::Result<Self> {
        let ready = Arc::new(RegReady::new(interest));
        let source = platform::OsIo::new(io, interest, &ready, crate::runtime::current_qos())?;
        Ok(Self { ready, source })
    }

    /// Wait until any of `interest` is ready. Readiness stays set until cleared.
    ///
    /// # Errors
    /// Re-arming the OS registration failed.
    pub fn poll_ready(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
    ) -> Poll<io::Result<ReadyEvent>> {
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

    /// Report that I/O for `ev` hit `WouldBlock`.
    pub fn clear_ready(&self, ev: ReadyEvent) {
        self.ready.clear(ev);
    }

    /// Run `op` when ready; on `WouldBlock`, clear readiness and wait again.
    ///
    /// # Errors
    /// `op`'s error, or a failed re-arm.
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

    fn ready(cell: &RegReady, interest: Interest) -> Option<ReadyEvent> {
        match cell.poll(&mut Context::from_waker(Waker::noop()), interest) {
            Poll::Ready(ev) => Some(ev),
            Poll::Pending => None,
        }
    }

    pub(super) fn sticky_until_clear() {
        let cell = RegReady::new(Interest::READ_WRITE);
        assert!(
            ready(&cell, Interest::READABLE).is_none(),
            "fresh: nothing ready"
        );
        cell.mark(Ready::READABLE.0 | Ready::WRITABLE.0, 0);
        let r = ready(&cell, Interest::READABLE).expect("readable");
        assert!(
            r.ready().is_readable() && !r.ready().is_writable(),
            "masked by interest"
        );
        assert!(ready(&cell, Interest::READABLE).is_some(), "sticky");
        cell.clear(r);
        assert!(ready(&cell, Interest::READABLE).is_none(), "cleared");
        assert!(
            ready(&cell, Interest::WRITABLE).is_some(),
            "other side kept"
        );
    }

    pub(super) fn clear_keeps_newer_readiness() {
        let cell = RegReady::new(Interest::READ_WRITE);
        cell.mark(Ready::READABLE.0, 0);
        let old = ready(&cell, Interest::READABLE).expect("readable");
        cell.mark(Ready::READABLE.0, 0);
        cell.clear(old);
        assert!(
            ready(&cell, Interest::READABLE).is_some(),
            "newer mark survives"
        );
    }

    /// Armed bits change only via arm (set) and mark's `disarmed` (clear);
    /// ready bits only via mark (set) and clear (unset).
    pub(super) fn bit_model(s: u32, op: u8, bits: u8) {
        let i = Interest(bits & 0b11);
        let next = match op {
            0 => mark_state(s, bits & 0b11, bits >> 2),
            1 => arm_state(s, i).unwrap_or(s),
            _ => {
                let ev = ReadyEvent {
                    ready: Ready(bits & 0b11),
                    tick: s >> 8,
                };
                clear_state(s, ev).unwrap_or(s)
            }
        };
        let armed = |x: u32| (x >> ARMED_SHIFT) & 0b11;
        let (a0, a1, r0, r1) = (armed(s), armed(next), s & READY, next & READY);
        assert_eq!(next & 0xf0, s & 0xf0, "spare bits untouched");
        match op {
            0 => {
                assert_eq!(r1, r0 | u32::from(bits & 0b11), "mark sets ready");
                assert_eq!(
                    a1,
                    a0 & !u32::from((bits >> 2) & 0b11),
                    "mark clears disarmed"
                );
                assert_eq!(
                    next >> 8,
                    (s >> 8).wrapping_add(1) & 0x00ff_ffff,
                    "mark bumps tick"
                );
            }
            1 => {
                assert_eq!(r1, r0, "arm keeps ready");
                assert_eq!(a1, a0 | u32::from(i.0), "arm sets armed");
            }
            _ => {
                assert_eq!(a1, a0, "clear keeps armed");
                assert_eq!(r1 & !r0, 0, "clear never sets ready");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sticky_until_clear() {
        super::checks::sticky_until_clear();
    }

    #[test]
    fn clear_keeps_newer_readiness() {
        super::checks::clear_keeps_newer_readiness();
    }

    #[test]
    fn bit_model_exhaustive() {
        for s in (0..(1u32 << 10)).chain([u32::MAX - 0xff, u32::MAX]) {
            for op in 0..3 {
                for bits in 0..16 {
                    super::checks::bit_model(s, op, bits);
                }
            }
        }
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn sticky_until_clear() {
        super::checks::sticky_until_clear();
    }

    #[kani::proof]
    fn clear_keeps_newer_readiness() {
        super::checks::clear_keeps_newer_readiness();
    }

    #[kani::proof]
    fn bit_model() {
        super::checks::bit_model(kani::any(), kani::any::<u8>() % 3, kani::any::<u8>() % 16);
    }
}
