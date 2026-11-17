//! Timer driver (Linux / Android): one `timerfd` on the epoll reactor plus an
//! ordered map of deadlines. Arming a sleep is a map insert, plus one
//! `timerfd_settime` only when it becomes the earliest deadline. Cancel is a
//! map remove; a stale expiry just re-arms to the next deadline.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Mutex, OnceLock};
use std::task::Waker;
use std::time::{Duration, Instant};

use super::reactor::{TIMER_TOKEN, reactor};
use crate::util::lock;

type Key = (Instant, u64);

struct Driver {
    fd: OwnedFd,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    timers: BTreeMap<Key, Option<Waker>>,
    next_id: u64,
    /// Deadline the timerfd is currently set for.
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

    fn arm(&self, s: &mut State, deadline: Instant) {
        s.armed = Some(deadline);
        // Zero would disarm; fire "now" as 1 ns.
        let d = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_nanos(1));
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: libc::time_t::try_from(d.as_secs()).unwrap_or(libc::time_t::MAX),
                tv_nsec: d.subsec_nanos() as libc::c_long,
            },
        };
        // SAFETY: our timerfd; `spec` outlives the call. Cannot fail for valid args.
        unsafe { libc::timerfd_settime(self.fd.as_raw_fd(), 0, &spec, std::ptr::null_mut()) };
    }
}

/// Called by the reactor when the timerfd expires.
pub(super) fn fire() {
    let Some(d) = DRIVER.get() else { return };
    let mut buf = [0u8; 8];
    // SAFETY: drain the expiry counter of our nonblocking timerfd into a local buffer.
    let _ = unsafe { libc::read(d.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    let mut due = Vec::new();
    {
        let mut s = lock(&d.state);
        let now = Instant::now();
        while let Some(e) = s.timers.first_entry() {
            if e.key().0 > now {
                break;
            }
            due.extend(e.remove());
        }
        s.armed = None;
        if let Some(&(next, _)) = s.timers.keys().next() {
            d.arm(&mut s, next);
        }
    }
    for w in due {
        w.wake();
    }
}

/// One sleep's slot in the driver; armed on creation, cancelled on drop.
pub struct Timer {
    key: Option<Key>,
}

impl Timer {
    pub fn new(after: Duration) -> Self {
        let mut t = Self { key: None };
        t.reset(after);
        t
    }

    pub fn register(&self, waker: &Waker) {
        let Some(key) = self.key else { return };
        let mut s = lock(&driver().state);
        if let Some(slot) = s.timers.get_mut(&key) {
            match slot {
                Some(w) if w.will_wake(waker) => {}
                _ => *slot = Some(waker.clone()),
            }
        }
    }

    pub fn reset(&mut self, after: Duration) {
        let d = driver();
        let mut s = lock(&d.state);
        let (id, waker) = match self.key.take() {
            Some(k) => (k.1, s.timers.remove(&k).flatten()),
            None => {
                s.next_id += 1;
                (s.next_id, None)
            }
        };
        // Overflow ⇒ never fires.
        let Some(deadline) = Instant::now().checked_add(after) else {
            return;
        };
        s.timers.insert((deadline, id), waker);
        self.key = Some((deadline, id));
        if s.armed.is_none_or(|a| deadline < a) {
            d.arm(&mut s, deadline);
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(k) = self.key {
            lock(&driver().state).timers.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    #[test]
    fn many_sleeps_share_one_fd_and_cancel() {
        crate::run(async {
            let long: Vec<_> = (0..100)
                .map(|_| crate::sleep(Duration::from_secs(3600)))
                .collect();
            let mut long: Vec<_> = long.into_iter().map(Box::pin).collect();
            for s in &mut long {
                let _ = std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(s.as_mut().poll(cx).is_pending())
                })
                .await;
            }
            crate::sleep(Duration::from_millis(5)).await;
            drop(long);
            // Other tests share the driver; ours must all be gone.
            assert!(lock(&driver().state).timers.len() < 50);
        });
    }
}
