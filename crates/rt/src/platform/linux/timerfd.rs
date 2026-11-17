//! Timer driver (Linux / Android): one `timerfd` in the epoll set plus an
//! ordered map of deadlines. Arming is a map insert, plus one
//! `timerfd_settime` only when it becomes the earliest latest-acceptable
//! instant (`deadline + leeway`), so nearby timers share one expiry. Cancel is
//! a map remove; a stale expiry just re-arms for the next deadline. With no
//! timers the fd stays disarmed: zero idle wakeups.
//!
//! Clock: `CLOCK_MONOTONIC`, deliberately — it is the clock behind
//! `std::time::Instant`, so the driver and core agree on "elapsed", and time
//! spent suspended does not count (a 5 min sleep across a 1 h suspend fires
//! ~5 min after resume, as with tokio / std). `CLOCK_BOOTTIME` would fire
//! early relative to `Instant` and force re-arm loops.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use qos::Qos;

use super::epoll::{TIMER_TOKEN, reactor};
use crate::platform::{Alarm, Arm, Timer};

type Key = (Instant, u64);

struct Driver {
    fd: OwnedFd,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    timers: BTreeMap<Key, (Arc<Alarm>, Duration)>,
    next_id: u64,
    /// Instant the timerfd is currently set for.
    armed: Option<Instant>,
}

static DRIVER: OnceLock<Driver> = OnceLock::new();

fn driver() -> &'static Driver {
    DRIVER.get_or_init(|| Driver::new().unwrap_or_else(|e| panic!("rt: timer driver: {e}")))
}

impl Driver {
    fn new() -> io::Result<Self> {
        // SAFETY: plain syscall; result checked.
        let raw = unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_CLOEXEC | libc::TFD_NONBLOCK,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fresh fd we own.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let events = (libc::EPOLLIN | libc::EPOLLET) as u32;
        reactor()?.ctl(libc::EPOLL_CTL_ADD, fd.as_raw_fd(), events, TIMER_TOKEN)?;
        Ok(Self {
            fd,
            state: Mutex::new(State::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("rt: timer lock poisoned")
    }

    /// Set the timerfd to fire `after` from now (at `at`).
    fn set(&self, s: &mut State, at: Instant, after: Duration) {
        s.armed = Some(at);
        // Zero would disarm; fire "now" as 1 ns.
        let d = after.max(Duration::from_nanos(1));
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

    fn insert(&self, s: &mut State, id: u64, arm: Arm, alarm: Arc<Alarm>) -> Key {
        let key = (arm.deadline, id);
        s.timers.insert(key, (alarm, arm.leeway));
        let latest = arm.deadline + arm.leeway;
        if s.armed.is_none_or(|a| latest < a) {
            self.set(s, latest, arm.delay + arm.leeway);
        }
        key
    }
}

/// Called by the reactor when the timerfd expires; `due` is a reused buffer.
pub(super) fn fire(due: &mut Vec<Arc<Alarm>>) {
    let Some(d) = DRIVER.get() else { return };
    let mut buf = [0u8; 8];
    // SAFETY: drain the expiry counter of our nonblocking timerfd into a local buffer.
    let _ = unsafe { libc::read(d.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    {
        let mut s = d.lock();
        let now = Instant::now();
        while let Some(e) = s.timers.first_entry() {
            if e.key().0 > now {
                break;
            }
            due.push(e.remove().0);
        }
        s.armed = None;
        if let Some((&(next, _), &(_, leeway))) = s.timers.first_key_value() {
            let at = next + leeway;
            d.set(&mut s, at, at.saturating_duration_since(now));
        }
    }
    for a in due.drain(..) {
        a.fire();
    }
}

/// One sleep's slot in the driver; armed on creation, cancelled on drop.
pub(crate) struct OsTimer {
    key: Key,
    /// Kept so a re-arm after expiry (entry already removed) can re-insert.
    alarm: Arc<Alarm>,
}

impl Timer for OsTimer {
    fn new(arm: Arm, alarm: Arc<Alarm>, _qos: Qos) -> Self {
        let d = driver();
        let mut s = d.lock();
        s.next_id += 1;
        let id = s.next_id;
        Self {
            key: d.insert(&mut s, id, arm, Arc::clone(&alarm)),
            alarm,
        }
    }

    fn reset(&mut self, arm: Arm) {
        let d = driver();
        let mut s = d.lock();
        s.timers.remove(&self.key);
        self.key = d.insert(&mut s, self.key.1, arm, Arc::clone(&self.alarm));
    }
}

impl Drop for OsTimer {
    fn drop(&mut self) {
        driver().lock().timers.remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    #[test]
    fn many_sleeps_share_one_fd_and_cancel() {
        crate::run(async {
            let mut long: Vec<_> = (0..100)
                .map(|_| Box::pin(crate::sleep(Duration::from_secs(3600))))
                .collect();
            for s in &mut long {
                let _ = std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(s.as_mut().poll(cx).is_pending())
                })
                .await;
            }
            crate::sleep(Duration::from_millis(5)).await;
            drop(long);
            // Other tests share the driver; ours must all be gone.
            assert!(driver().lock().timers.len() < 50, "cancelled on drop");
        });
    }
}
