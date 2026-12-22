//! Timer driver alarm: one `timerfd` per driver in the epoll set. timerfd
//! has no native slack, so `arm` sets it for the latest acceptable instant
//! (`delay + leeway`) and the driver batches every sleep due by then.
//!
//! Clock: `CLOCK_MONOTONIC`, the clock behind the runtime's `Instant`, so
//! alarm and core agree on "elapsed" and suspend time does not count.

use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use qos::Qos;
use rustix::event::epoll::EventFlags;
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};

use super::epoll::reactor;
use crate::platform::{Arm, Driver, Timer};
use crate::time::DRIVERS;

/// epoll token of the driver for `qos` (the top of the token space).
fn token(qos: Qos) -> u64 {
    u64::MAX - qos.index() as u64
}

/// The driver index behind an epoll token, if it is a timer token.
pub(super) fn driver_index(token: u64) -> Option<usize> {
    usize::try_from(u64::MAX - token)
        .ok()
        .filter(|&i| i < DRIVERS.len())
}

/// A driver's timerfd.
#[derive(Debug)]
pub(crate) struct OsTimer {
    fd: OwnedFd,
}

impl Timer for OsTimer {
    /// # Panics
    /// If the kernel refuses a timerfd or the epoll thread cannot start.
    fn new(_driver: &'static Driver, qos: Qos) -> Self {
        let fd = timerfd_create(
            TimerfdClockId::Monotonic,
            TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
        )
        .unwrap_or_else(|e| panic!("rt: timerfd_create failed: {e}"));
        reactor()
            .and_then(|r| r.add(fd.as_fd(), EventFlags::IN | EventFlags::ET, token(qos)))
            .unwrap_or_else(|e| panic!("rt: timer driver: {e}"));
        Self { fd }
    }

    fn arm(&self, arm: Arm) {
        // Zero would disarm; "now" is 1 ns.
        self.set((arm.delay + arm.leeway).max(Duration::from_nanos(1)));
    }

    fn disarm(&self) {
        self.set(Duration::ZERO);
    }
}

impl OsTimer {
    /// One-shot expiry after `d`; zero disarms.
    fn set(&self, d: Duration) {
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let spec = Itimerspec {
            it_interval: zero,
            it_value: Timespec::try_from(d).unwrap_or(Timespec {
                tv_sec: i64::MAX,
                tv_nsec: 0,
            }),
        };
        // Cannot fail for our own timerfd and a valid value.
        let _ = timerfd_settime(&self.fd, TimerfdTimerFlags::empty(), &spec);
    }
}

/// Called by the reactor when driver `i`'s timerfd expired.
pub(super) fn expired(i: usize) {
    let d = &DRIVERS[i];
    if let Some(t) = d.alarm() {
        // Drain the expiry counter of our nonblocking timerfd.
        let _ = rustix::io::read(&t.fd, &mut [0u8; 8]);
    }
    d.fire();
}
