//! Readiness-based I/O registration → OS reactors.
//!
//! Readiness is edge-style and sticky: once observed it stays set until the
//! caller reports `WouldBlock` via [`Registration::clear_ready`] (or uses
//! [`Registration::poll_io`], which does it for you).

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll, ready};

use atomic_waker::AtomicWaker;

use crate::platform::{self, IoSource as _};
use crate::task::contain;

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
pub(crate) struct Ready(pub(crate) u8);

impl Ready {
    /// Readable (or error / hang-up).
    pub(crate) const READABLE: Self = Self(0b01);
    /// Writable (or error / hang-up).
    pub(crate) const WRITABLE: Self = Self(0b10);

    /// Raw bits (`READABLE = 1`, `WRITABLE = 2`).
    #[inline]
    pub(crate) const fn bits(self) -> u8 {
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
    /// Readable, or an error / hang-up (which report both directions).
    #[must_use]
    #[inline]
    pub const fn is_readable(self) -> bool {
        self.ready.0 & Ready::READABLE.0 != 0
    }
}

/// Ready bits (low 2) and armed bits (next 2) of the state word; tick above.
const READY: u32 = 0b0011;
const ARMED_SHIFT: u32 = 2;
const LOW: u32 = 0xff;

/// Shared readiness cell: one `AtomicWaker` per direction +
/// `tick << 8 | armed << 2 | ready`.
///
/// Separate wakers let one task wait for reads while another waits for
/// writes on the same socket (full-duplex protocols) without stealing each
/// other's wakeups.
///
/// Backends call [`mark`](Self::mark). The tick bumps on every mark so a
/// [`clear`](Self::clear) never discards readiness that arrived after the
/// caller's snapshot. The armed bits record which directions the OS will
/// report without a re-arm, so spurious pending polls cost no syscall.
#[derive(Debug)]
pub(crate) struct RegReady {
    read: AtomicWaker,
    write: AtomicWaker,
    state: AtomicU32,
}

impl RegReady {
    fn new(armed: Interest) -> Self {
        Self {
            read: AtomicWaker::new(),
            write: AtomicWaker::new(),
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
        // A direction that became ready, or was disarmed (its waiter must
        // re-arm through a fresh poll), wakes that direction's waiter. Each
        // wake is contained on its own: a panicking reader's waker must not
        // cost the writer its wake (its readiness is already published).
        let wake = ready | disarmed;
        if wake & Ready::READABLE.0 != 0 {
            contain(|| self.read.wake());
        }
        if wake & Ready::WRITABLE.0 != 0 {
            contain(|| self.write.wake());
        }
    }

    fn snapshot(&self, interest: Interest) -> Option<ReadyEvent> {
        snapshot_state(self.state.load(Ordering::Acquire), interest)
    }

    /// Readiness matching `interest`; does **not** consume it.
    fn poll(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<ReadyEvent> {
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
    fn arm(&self, interest: Interest) -> Option<Interest> {
        let prev = self.update(|s| arm_state(s, interest)).ok()?;
        let armed = (prev >> ARMED_SHIFT) as u8 | interest.0;
        Some(Interest(armed & Interest::READ_WRITE.0))
    }

    /// The directions currently armed.
    #[cfg(windows)]
    pub(crate) fn armed(&self) -> Interest {
        Interest((self.state.load(Ordering::Acquire) >> ARMED_SHIFT) as u8 & Interest::READ_WRITE.0)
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

/// A file descriptor (POSIX) / socket (Windows) registered with the OS
/// reactor, which it owns.
///
/// Drop deregisters the object without blocking. The object closes once
/// the OS is done with it. Access it through `AsFd` or `AsRawFd` on POSIX
/// and `AsSocket` or `AsRawSocket` on Windows. Each direction has its own
/// waiter, so separate tasks can wait for [`Interest::READABLE`] and
/// [`Interest::WRITABLE`]; one waiter per direction (a second one replaces
/// the first's waker, and a waiter for both occupies both).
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
    /// Take ownership of `io` and register it for `interest`, using the
    /// current runtime's [`qos::Qos`].
    ///
    /// # Errors
    /// The OS rejected the registration (unsupported object or OS version);
    /// `io` is closed.
    pub fn new(io: impl Into<OwnedIo>, interest: Interest) -> io::Result<Self> {
        let ready = Arc::new(RegReady::new(interest));
        let source =
            platform::OsIo::new(io.into(), interest, &ready, crate::runtime::current_qos())?;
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
    /// the registration was not created for (no OS source would ever report
    /// it): [`io::ErrorKind::InvalidInput`].
    pub fn poll_ready(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
    ) -> Poll<io::Result<ReadyEvent>> {
        if !self.interest.contains(interest) {
            // A caller bug, reported without allocating a message.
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

    /// Report that I/O for `ev` hit `WouldBlock`.
    pub fn clear_ready(&self, ev: ReadyEvent) {
        self.ready.clear(ev);
    }

    /// Run `op` when ready; on `WouldBlock`, clear readiness and wait again.
    ///
    /// `op` must not block (the object is nonblocking), and `interest` should
    /// be the one direction `op` performs: a `WouldBlock` clears every
    /// direction of the snapshot, and an edge-triggered backend reports a
    /// cleared one again only on its next edge.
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
        assert_eq!(r.ready, Ready::READABLE, "masked by interest");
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
    use super::{Interest, Ready, RegReady};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A panicking read waker does not cost the writer its wake.
    #[test]
    fn a_panicking_reader_spares_the_writer() {
        struct Boom;
        impl Wake for Boom {
            fn wake(self: Arc<Self>) {
                panic!("read waker panicked (expected by this test)");
            }
        }
        let cell = RegReady::new(Interest::READ_WRITE);
        let (r, w) = (
            Waker::from(Arc::new(Boom)),
            Arc::new(Count(AtomicUsize::new(0))),
        );
        let ww = Waker::from(Arc::clone(&w));
        assert!(
            cell.poll(&mut Context::from_waker(&r), Interest::READABLE)
                .is_pending()
        );
        assert!(
            cell.poll(&mut Context::from_waker(&ww), Interest::WRITABLE)
                .is_pending()
        );
        cell.mark(Ready::READABLE.0 | Ready::WRITABLE.0, 0);
        assert_eq!(w.0.load(Ordering::SeqCst), 1, "writer woken");
    }

    /// A reader and a writer on different tasks keep their own wakeups.
    #[test]
    fn per_direction_wakers() {
        let cell = RegReady::new(Interest::READ_WRITE);
        let (r, w) = (
            Arc::new(Count(AtomicUsize::new(0))),
            Arc::new(Count(AtomicUsize::new(0))),
        );
        let (rw, ww) = (Waker::from(Arc::clone(&r)), Waker::from(Arc::clone(&w)));
        assert!(
            cell.poll(&mut Context::from_waker(&rw), Interest::READABLE)
                .is_pending()
        );
        assert!(
            cell.poll(&mut Context::from_waker(&ww), Interest::WRITABLE)
                .is_pending()
        );
        cell.mark(Ready::READABLE.0, 0);
        assert_eq!(
            (r.0.load(Ordering::SeqCst), w.0.load(Ordering::SeqCst)),
            (1, 0),
            "reader only"
        );
        cell.mark(Ready::WRITABLE.0, 0);
        assert_eq!(w.0.load(Ordering::SeqCst), 1, "writer woken");
    }

    /// A reader's re-arm that computed its mask before a writer's, but
    /// reaches the OS after it, keeps the writer's direction armed.
    #[test]
    #[cfg(windows)]
    fn a_late_narrow_rearm_keeps_the_other_direction() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::os::windows::io::OwnedSocket;
        use std::time::Duration;

        use super::Registration;
        use crate::platform::IoSource as _;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (mut server, _) = listener.accept().expect("accept");
        client.set_nonblocking(true).expect("nonblocking");
        // Fill the send buffer: not writable until the server reads.
        let chunk = vec![0u8; 1 << 16];
        let mut sent = 0;
        while let Ok(n) = client.write(&chunk) {
            sent += n;
        }
        // Registered for reads only: nothing is queued for writes yet.
        let mut reg =
            Registration::new(OwnedSocket::from(client), Interest::READABLE).expect("register");
        reg.interest = Interest::READ_WRITE;
        // The reader arms READABLE first, the writer WRITABLE and enables
        // both; the reader's read-only ENABLE reaches the OS last.
        let stale = reg.ready.arm(Interest::READABLE);
        let both = reg.ready.arm(Interest::WRITABLE).expect("newly armed");
        reg.source.arm(both).expect("enable");
        reg.source
            .arm(stale.unwrap_or(Interest::READABLE))
            .expect("enable");
        let drain = std::thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 16];
            let mut got = 0;
            while got < sent {
                got += server.read(&mut buf).expect("read");
            }
            server
        });
        let writable = crate::run(crate::timeout(
            Duration::from_secs(5),
            std::future::poll_fn(|cx| reg.ready.poll(cx, Interest::WRITABLE)),
        ));
        assert!(writable.is_ok(), "write readiness lost to a stale re-arm");
        drop(drain.join().expect("server"));
    }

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
