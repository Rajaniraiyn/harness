//! Timer driver alarm (Linux / Android): one `timerfd` per driver in the epoll
//! set. timerfd has no native slack, so `arm` sets it for the latest
//! acceptable instant (`delay + leeway`) and the core driver batches every
//! sleep due by then into that one expiry.
//!
//! Clock: `CLOCK_MONOTONIC`, deliberately — it is the clock behind
//! `std::time::Instant`, so the alarm and core agree on "elapsed", and time
//! spent suspended does not count (a 5 min sleep across a 1 h suspend fires
//! ~5 min after resume, as with tokio / std). `CLOCK_BOOTTIME` would fire
//! early relative to `Instant` and force re-arm loops.

use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use qos::Qos;
use rustix::event::Timespec;
use rustix::event::epoll::EventFlags;
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, timerfd_create, timerfd_settime,
};

use super::epoll::reactor;
use crate::platform::{Arm, Driver, Timer};
use crate::time::DRIVERS;

/// epoll token of the driver for `qos` (the top of the token space; slab
/// tokens never get there).
fn token(qos: Qos) -> u64 {
    u64::MAX - qos as u64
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
    fn new(_driver: &'static Driver, qos: Qos) -> Self {
        let flags = TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK;
        let fd = timerfd_create(TimerfdClockId::Monotonic, flags)
            .unwrap_or_else(|e| panic!("rt: timerfd_create failed: {e}"));
        reactor()
            .and_then(|r| r.add(fd.as_fd(), EventFlags::IN | EventFlags::ET, token(qos)))
            .unwrap_or_else(|e| panic!("rt: timer driver: {e}"));
        Self { fd }
    }

    fn arm(&self, arm: Arm) {
        // Zero would disarm; fire "now" as 1 ns.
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
