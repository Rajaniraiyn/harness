//! Linux / Android: registrations in the one epoll set, timerfd timers, a thread per job,
//! `block_on` led from the set, and the per-thread QoS knobs.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd, RawFd},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use rustix::{
    event::epoll::{self, EventFlags},
    io::Errno,
    time::{
        ClockId, Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec,
        clock_gettime,
    },
};

use super::Callback;
use crate::{
    Interest, Qos,
    epoll::{Driver, Entry},
};

mod block_on;
mod qos;
mod work;
pub(crate) use {block_on::block_on, qos::set_qos, work::submit};

pub(crate) type Raw = RawFd;

/// A one-shot registration of one fd: added (disabled) at creation, enabled per arm.
pub(crate) struct WaitReg {
    driver: &'static Driver,
    fd: RawFd,
    flags: EventFlags,
    entry: Option<Box<Entry>>,
}

impl WaitReg {
    pub(crate) fn new(
        fd: RawFd,
        interest: Interest,
        _qos: Qos,
        callback: Callback,
    ) -> io::Result<Self> {
        let driver = crate::epoll::driven()?;
        let flags = match interest {
            Interest::Read => EventFlags::IN | EventFlags::RDHUP,
            Interest::Write => EventFlags::OUT,
            Interest::ReadWrite => EventFlags::IN | EventFlags::RDHUP | EventFlags::OUT,
        } | EventFlags::ONESHOT;
        let entry = Entry::new(callback, None);
        // Disabled until the first arm; errors surface here, not as readiness. The
        // registration object exists only once the add succeeded: a failed add (a second
        // registration of the same fd is `EEXIST`) must not unregister the first one on drop.
        match epoll::add(
            driver.epoll(),
            source(fd),
            entry.data(),
            EventFlags::ONESHOT,
        ) {
            Ok(()) => Ok(WaitReg {
                driver,
                fd,
                flags,
                entry: Some(entry),
            }),
            Err(Errno::PERM) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "rt: epoll cannot poll this fd (a regular file? use rt::work)",
            )),
            Err(errno) => Err(errno.into()),
        }
    }

    fn entry(&self) -> &Entry {
        self.entry.as_deref().expect("the entry lives until drop")
    }

    fn source(&self) -> BorrowedFd<'_> {
        source(self.fd)
    }

    pub(crate) fn arm(&self) -> io::Result<()> {
        let entry = self.entry();
        entry.armed.store(true, Ordering::Release);
        epoll::modify(self.driver.epoll(), self.source(), entry.data(), self.flags)
            .map_err(Into::into)
    }
}

/// The fd a registration watches. It is owned by the `Wait` next to the registration and
/// outlives it (fields drop in order: the registration first).
fn source<'a>(fd: RawFd) -> BorrowedFd<'a> {
    // SAFETY: see above: the owner keeps the fd open while the registration exists.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

impl Drop for WaitReg {
    fn drop(&mut self) {
        // Already gone with its fd only if the owner closed it early: nothing to remove.
        let _ = epoll::delete(self.driver.epoll(), self.source());
        if let Some(entry) = self.entry.take() {
            self.driver.retire(entry);
        }
    }
}

/// A timerfd, level-triggered in the set; `dispatch` drains it before the callback.
pub(crate) struct TimerReg {
    driver: &'static Driver,
    qos: Qos,
    entry: Option<Box<Entry>>,
}

impl TimerReg {
    pub(crate) fn new(qos: Qos, callback: Callback) -> io::Result<Self> {
        let driver = crate::epoll::driven()?;
        let fd = rustix::time::timerfd_create(
            TimerfdClockId::Monotonic,
            TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
        )?;
        let reg = TimerReg {
            driver,
            qos,
            entry: Some(Entry::new(callback, Some(fd))),
        };
        epoll::add(driver.epoll(), reg.fd(), reg.entry().data(), EventFlags::IN)?;
        Ok(reg)
    }

    fn entry(&self) -> &Entry {
        self.entry.as_deref().expect("the entry lives until drop")
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.entry()
            .timer
            .as_ref()
            .map(AsFd::as_fd)
            .expect("a timer entry owns its timerfd")
    }

    fn arm(&self, flags: TimerfdTimerFlags, value: Timespec) {
        let spec = Itimerspec {
            it_interval: ZERO,
            it_value: value,
        };
        rustix::time::timerfd_settime(self.fd(), flags, &spec)
            .expect("timerfd_settime on our own timerfd with a normalized time cannot fail");
    }

    pub(crate) fn set(&self, at: Instant) {
        // `Instant` first: the clock read after it can only make the deadline later.
        let delay = at.saturating_duration_since(Instant::now());
        let now = clock_gettime(ClockId::Monotonic);
        let now = (now.tv_sec as u128) * NANOS + now.tv_nsec as u128;
        let due = due(now, delay, self.qos);
        self.arm(
            TimerfdTimerFlags::ABSTIME,
            Timespec {
                tv_sec: i64::try_from(due / NANOS).unwrap_or(i64::MAX),
                tv_nsec: (due % NANOS) as _,
            },
        );
    }

    pub(crate) fn cancel(&self) {
        self.arm(TimerfdTimerFlags::empty(), ZERO);
    }
}

const ZERO: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 0,
};
const NANOS: u128 = 1_000_000_000;

/// The `CLOCK_MONOTONIC` nanosecond a timer set `delay` after `now` fires at: the deadline
/// rounded up to a multiple of the largest power of two within the class's leeway. timerfd
/// has no slack of its own, and an absolute grid is what lets timers set at different
/// times land on one wakeup: never early, late by less than the leeway.
fn due(now: u128, delay: Duration, qos: Qos) -> u128 {
    let grid = qos
        .leeway(delay)
        .as_nanos()
        .checked_ilog2()
        .map_or(1, |bits| 1 << bits);
    (now + delay.as_nanos()).next_multiple_of(grid)
}

impl Drop for TimerReg {
    fn drop(&mut self) {
        let _ = epoll::delete(self.driver.epoll(), self.fd());
        if let Some(entry) = self.entry.take() {
            self.driver.retire(entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Qos, due};

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn due_is_never_early_and_within_the_leeway() {
        for qos in [Qos::Background, Qos::Default, Qos::Interactive] {
            for now in [0, 1, 999_999_937, 123_456_789_012_345] {
                for delay in [Duration::ZERO, MS / 2, MS, 33 * MS, 160 * MS, 10_000 * MS] {
                    let exact = now + delay.as_nanos();
                    let due = due(now, delay, qos);
                    let leeway = qos.leeway(delay).as_nanos();
                    assert!(due >= exact, "{qos:?} {delay:?}: early");
                    assert!(
                        due - exact <= leeway,
                        "{qos:?} {delay:?}: later than leeway"
                    );
                }
            }
        }
    }

    #[test]
    fn due_lands_timers_set_at_different_times_on_one_instant() {
        let (a, b) = (
            due(1_000, 160 * MS, Qos::Default),
            due(900, 160 * MS, Qos::Default),
        );
        assert_eq!(a, b, "same grid cell");
        let exact = |now| due(now, 160 * MS, Qos::Interactive);
        assert_eq!(exact(1_000), 1_000 + 160_000_000, "interactive is exact");
    }
}
