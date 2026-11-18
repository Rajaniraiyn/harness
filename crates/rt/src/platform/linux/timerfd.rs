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

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use qos::Qos;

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
        // SAFETY: plain syscall; result checked.
        let raw = unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_CLOEXEC | libc::TFD_NONBLOCK,
            )
        };
        assert!(
            raw >= 0,
            "rt: timerfd_create failed: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: fresh fd we own.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let events = (libc::EPOLLIN | libc::EPOLLET) as u32;
        reactor()
            .and_then(|r| r.ctl(libc::EPOLL_CTL_ADD, fd.as_raw_fd(), events, token(qos)))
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
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: libc::time_t::try_from(d.as_secs()).unwrap_or(libc::time_t::MAX),
                tv_nsec: libc::c_long::from(d.subsec_nanos()),
            },
        };
        // SAFETY: our timerfd; `spec` outlives the call. Cannot fail for valid args.
        unsafe {
            libc::timerfd_settime(
                self.fd.as_raw_fd(),
                0,
                &raw const spec,
                std::ptr::null_mut(),
            )
        };
    }
}

/// Called by the reactor when driver `i`'s timerfd expired.
pub(super) fn expired(i: usize) {
    let d = &DRIVERS[i];
    if let Some(t) = d.alarm() {
        let mut buf = [0u8; 8];
        // SAFETY: drain the expiry counter of our nonblocking timerfd into a local buffer.
        let _ = unsafe { libc::read(t.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    }
    d.fire();
}
