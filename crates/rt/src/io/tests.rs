//! Sticky readiness word, and real registrations on the Linux reactor.

use super::{
    ARMED_SHIFT, Interest, READY, RegReady, TICK, arm_state, clear_state, mark_state, ready_bits,
    tick, tick_shift,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};

fn ready(cell: &RegReady, interest: Interest) -> Option<super::ReadyEvent> {
    match cell.poll(&mut Context::from_waker(Waker::noop()), interest) {
        Poll::Ready(ev) => Some(ev),
        Poll::Pending => None,
    }
}

#[test]
fn sticky_until_clear() {
    let cell = RegReady::new(Interest::READ_WRITE);
    assert!(
        ready(&cell, Interest::READABLE).is_none(),
        "fresh: nothing ready"
    );
    cell.mark(ready_bits::BOTH, 0);
    let r = ready(&cell, Interest::READABLE).expect("readable");
    assert!(r.is_readable() && !r.is_writable(), "masked by interest");
    assert!(ready(&cell, Interest::READABLE).is_some(), "sticky");
    cell.clear(r);
    assert!(ready(&cell, Interest::READABLE).is_none(), "cleared");
    assert!(
        ready(&cell, Interest::WRITABLE).is_some(),
        "other side kept"
    );
}

#[test]
fn clear_keeps_newer_readiness() {
    let cell = RegReady::new(Interest::READ_WRITE);
    cell.mark(ready_bits::READABLE, 0);
    let old = ready(&cell, Interest::READABLE).expect("readable");
    cell.mark(ready_bits::READABLE, 0);
    cell.clear(old);
    assert!(
        ready(&cell, Interest::READABLE).is_some(),
        "newer mark survives"
    );
}

#[test]
fn clear_ignores_the_other_direction() {
    let cell = RegReady::new(Interest::READ_WRITE);
    cell.mark(ready_bits::READABLE, 0);
    let read = ready(&cell, Interest::READABLE).expect("readable");
    cell.mark(ready_bits::WRITABLE, 0);
    cell.clear(read);
    assert!(ready(&cell, Interest::READABLE).is_none(), "read cleared");
    assert!(ready(&cell, Interest::WRITABLE).is_some(), "write kept");
}

#[test]
fn a_foreign_event_clears_nothing() {
    let (a, b) = (
        RegReady::new(Interest::READ_WRITE),
        RegReady::new(Interest::READ_WRITE),
    );
    a.mark(ready_bits::READABLE, 0);
    b.mark(ready_bits::READABLE, 0);
    let ev = ready(&a, Interest::READABLE).expect("readable");
    b.clear(ev);
    assert!(
        ready(&b, Interest::READABLE).is_some(),
        "the other registration keeps its readiness"
    );
    assert!(
        ready(&a, Interest::READABLE).is_some(),
        "and the event's own was not touched"
    );
}

#[test]
fn arm_reports_new_directions_only() {
    let cell = RegReady::new(Interest::READABLE);
    assert_eq!(
        cell.arm(Interest::READABLE),
        None,
        "already armed: no syscall"
    );
    assert_eq!(
        cell.arm(Interest::WRITABLE),
        Some(Interest::READ_WRITE),
        "new: all armed"
    );
    cell.mark(0, ready_bits::WRITABLE);
    assert_eq!(
        cell.arm(Interest::WRITABLE),
        Some(Interest::READ_WRITE),
        "disarmed by the OS: re-arm"
    );
}

struct Count(AtomicUsize);
impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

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
            .is_pending(),
        "reader waits"
    );
    assert!(
        cell.poll(&mut Context::from_waker(&ww), Interest::WRITABLE)
            .is_pending(),
        "writer waits"
    );
    cell.mark(ready_bits::READABLE, 0);
    assert_eq!(
        (r.0.load(Ordering::SeqCst), w.0.load(Ordering::SeqCst)),
        (1, 0),
        "reader only"
    );
    cell.mark(ready_bits::WRITABLE, 0);
    assert_eq!(w.0.load(Ordering::SeqCst), 1, "writer woken");
}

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
            .is_pending(),
        "reader waits"
    );
    assert!(
        cell.poll(&mut Context::from_waker(&ww), Interest::WRITABLE)
            .is_pending(),
        "writer waits"
    );
    cell.mark(ready_bits::BOTH, 0);
    assert_eq!(w.0.load(Ordering::SeqCst), 1, "writer woken");
}

/// Bit model: armed bits change only via arm (set) and mark's `disarmed`
/// (clear); ready bits only via mark (set) and clear (unset); a direction's
/// tick only via a mark that reports it. Ops: 0 mark, 1 arm, 2 clear of a
/// snapshot of `s`, 3 / 4 the same with a stale read / write tick.
fn bit_model(s: u64, op: u8, bits: u8) {
    let i = Interest(bits & 0b11);
    let ev = |stale: Option<u32>| {
        let s = stale.map_or(s, |d| {
            let at = tick_shift(d);
            (s & !(TICK << at)) | (tick(s, d).wrapping_sub(1) & TICK) << at
        });
        s & !READY | u64::from(bits & 0b11)
    };
    let next = match op {
        0 => mark_state(s, bits & 0b11, bits >> 2),
        1 => arm_state(s, i).unwrap_or(s),
        _ => clear_state(s, ev(u32::from(op).checked_sub(3))).unwrap_or(s),
    };
    let armed = |x: u64| (x >> ARMED_SHIFT) & 0b11;
    let (a0, a1, r0, r1) = (armed(s), armed(next), s & READY, next & READY);
    for d in 0..2 {
        let bumped = op == 0 && bits & (1 << d) != 0;
        let want = if bumped {
            tick(s, d).wrapping_add(1) & TICK
        } else {
            tick(s, d)
        };
        assert_eq!(tick(next, d), want, "tick {d}: only its own marks");
    }
    match op {
        0 => {
            assert_eq!(r1, r0 | u64::from(bits & 0b11), "mark sets ready");
            assert_eq!(
                a1,
                a0 & !u64::from((bits >> 2) & 0b11),
                "mark clears disarmed"
            );
        }
        1 => {
            assert_eq!(r1, r0, "arm keeps ready");
            assert_eq!(a1, a0 | u64::from(i.0), "arm sets armed");
        }
        _ => {
            assert_eq!(a1, a0, "clear keeps armed");
            let kept = match op {
                3 => 0b01,
                4 => 0b10,
                _ => 0,
            };
            let cleared = u64::from(bits & 0b11 & !kept);
            assert_eq!(r1, r0 & !cleared, "clears its fresh directions only");
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive model: slow under Miri")]
fn bit_model_exhaustive() {
    let ticks = [0, 1, TICK - 1, TICK];
    for low in 0..16u64 {
        for r in ticks {
            for w in ticks {
                let s = low | r << tick_shift(0) | w << tick_shift(1);
                for op in 0..5 {
                    for bits in 0..16 {
                        bit_model(s, op, bits);
                    }
                }
            }
        }
    }
}

/// A real socket pair: readiness stays set across a partial read, clears on
/// `WouldBlock`, and comes back with new data.
#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "epoll")]
fn socket_readiness_partial_read() {
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    let (a, mut b) = UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    let reg = super::Registration::new(OwnedFd::from(a), Interest::READABLE).unwrap();
    let fd = reg.as_raw_fd();
    let read = |buf: &mut [u8]| {
        // SAFETY: test-only borrow of the registration's open fd; not closed here.
        let mut s = std::mem::ManuallyDrop::new(unsafe {
            <UnixStream as std::os::fd::FromRawFd>::from_raw_fd(fd)
        });
        s.read(buf)
    };
    b.write_all(b"hello").unwrap();
    let got = crate::run(async {
        let mut buf = [0u8; 2];
        let n = std::future::poll_fn(|cx| reg.poll_io(cx, Interest::READABLE, || read(&mut buf)))
            .await
            .unwrap();
        let first = buf[..n].to_vec();
        // Still readable (sticky): the rest comes without a new edge.
        let mut rest = [0u8; 8];
        let m = std::future::poll_fn(|cx| reg.poll_io(cx, Interest::READABLE, || read(&mut rest)))
            .await
            .unwrap();
        (first, rest[..m].to_vec())
    });
    assert_eq!([got.0, got.1].concat(), b"hello", "all bytes");
    // Drained: the next read waits until more arrives from another thread.
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        b.write_all(b"!").unwrap();
        b
    });
    let mut one = [0u8; 4];
    let n = crate::run(std::future::poll_fn(|cx| {
        reg.poll_io(cx, Interest::READABLE, || read(&mut one))
    }))
    .unwrap();
    assert_eq!(&one[..n], b"!", "woken by the new edge");
    drop(t.join().unwrap());
    let bad = crate::run(std::future::poll_fn(|cx| {
        reg.poll_ready(cx, Interest::WRITABLE)
    }));
    assert_eq!(
        bad.unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput,
        "not registered for writes"
    );
}

/// A registration dropped on the reactor thread (inside a waker) neither
/// deadlocks nor leaks the slot.
#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "epoll")]
fn registration_dropped_inside_a_wake() {
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let (a, mut b) = UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    let reg = super::Registration::new(OwnedFd::from(a), Interest::READABLE).unwrap();
    let h = crate::spawn(async move {
        std::future::poll_fn(|cx| reg.poll_ready(cx, Interest::READABLE))
            .await
            .unwrap();
        drop(reg);
        1
    });
    b.write_all(b"x").unwrap();
    assert_eq!(
        crate::run(crate::timeout(std::time::Duration::from_secs(5), h)),
        Ok(1),
        "woken and dropped"
    );
}
