//! Timer driver alarm: a `timerfd` in the epoll set. timerfd
//! has no native slack, so `arm` sets it for the latest acceptable instant
//! (`delay + leeway`) and the driver batches every sleep due by then.
//!
//! Clock: `CLOCK_MONOTONIC`, the clock behind the runtime's `Instant`, so
//! alarm and core agree on "elapsed" and suspend time does not count.

use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use rustix::event::epoll::EventFlags;
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};

use super::epoll::{TIMER_TOKEN, reactor};
use crate::platform::{Arm, Driver, Timer};

/// The driver's timerfd.
#[derive(Debug)]
pub(crate) struct OsTimer {
    fd: OwnedFd,
}

impl Timer for OsTimer {
    /// # Panics
    /// If the kernel refuses a timerfd or the epoll thread cannot start.
    fn new(_driver: &'static Driver) -> Self {
        let fd = timerfd_create(
            TimerfdClockId::Monotonic,
            TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
        )
        .unwrap_or_else(|e| panic!("rt: timerfd_create failed: {e}"));
        reactor()
            .and_then(|r| r.add(fd.as_fd(), EventFlags::IN | EventFlags::ET, TIMER_TOKEN))
            .unwrap_or_else(|e| panic!("rt: timer driver: {e}"));
        Self { fd }
    }

    fn arm(&self, arm: Arm) {
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // Zero would disarm; "now" is 1 ns.
        let after = (arm.delay + arm.leeway).max(Duration::from_nanos(1));
        let spec = Itimerspec {
            it_interval: zero,
            it_value: Timespec::try_from(after).unwrap_or(Timespec {
                tv_sec: i64::MAX,
                tv_nsec: 0,
            }),
        };
        // Cannot fail for our own timerfd and a valid value.
        let _ = timerfd_settime(&self.fd, TimerfdTimerFlags::empty(), &spec);
    }
}
