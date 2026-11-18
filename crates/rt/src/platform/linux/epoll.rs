//! epoll reactor (Linux / Android): one lazily started `rt-epoll` thread.
//!
//! Edge-triggered registrations never disarm, so [`IoSource::arm`] is a no-op.
//! Registrations are keyed by a slab token (`generation << 32 | index`) in
//! `epoll_event.u64`, never by fd, so a stale event for a closed / reused fd
//! can't reach another registration. The timer drivers' timerfds share the
//! epoll set under reserved tokens at the top of the token space.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};
use std::thread;

use qos::Qos;

use crate::io::Ready;
use crate::platform::{Interest, IoSource, RegReady};

/// POSIX file descriptor.
pub(crate) type RawIo = RawFd;

/// The reactor only drains events and calls wakers.
const REACTOR_STACK: usize = 64 << 10;

/// One fd in the process epoll set.
#[derive(Debug)]
pub(crate) struct OsIo {
    fd: RawFd,
    token: u64,
}

impl IoSource for OsIo {
    fn new(fd: RawIo, interest: Interest, ready: &Arc<RegReady>, _qos: Qos) -> io::Result<Self> {
        if fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        let r = reactor()?;
        let token = r.slab().insert(Arc::clone(ready));
        if let Err(e) = r.ctl(libc::EPOLL_CTL_ADD, fd, interest_to_events(interest), token) {
            r.slab().remove(token);
            return Err(e);
        }
        Ok(Self { fd, token })
    }

    fn arm(&self, _interest: Interest) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for OsIo {
    fn drop(&mut self) {
        if let Ok(r) = reactor() {
            // fd is still open by contract; DEL before freeing the token.
            let _ = r.ctl(libc::EPOLL_CTL_DEL, self.fd, 0, 0);
            r.slab().remove(self.token);
        }
    }
}

pub(super) struct Reactor {
    epfd: OwnedFd,
    slab: Mutex<Slab>,
}

#[derive(Default)]
struct Slab {
    entries: Vec<(u32, Option<Arc<RegReady>>)>,
    free: Vec<u32>,
}

impl Slab {
    fn insert(&mut self, ready: Arc<RegReady>) -> u64 {
        let idx = self.free.pop().unwrap_or_else(|| {
            self.entries.push((0, None));
            (self.entries.len() - 1) as u32
        });
        let entry = &mut self.entries[idx as usize];
        entry.1 = Some(ready);
        (u64::from(entry.0) << 32) | u64::from(idx)
    }

    fn get(&self, token: u64) -> Option<&Arc<RegReady>> {
        let (gen_, ready) = self.entries.get((token as u32) as usize)?;
        if *gen_ == (token >> 32) as u32 {
            ready.as_ref()
        } else {
            None
        }
    }

    fn remove(&mut self, token: u64) {
        let idx = token as u32;
        if let Some(entry) = self.entries.get_mut(idx as usize)
            && entry.0 == (token >> 32) as u32
            && entry.1.take().is_some()
        {
            entry.0 = entry.0.wrapping_add(1);
            self.free.push(idx);
        }
    }
}

/// Process reactor; the epoll thread starts with the first registration.
pub(super) fn reactor() -> io::Result<&'static Reactor> {
    static R: OnceLock<Result<Reactor, i32>> = OnceLock::new();
    static START: Once = Once::new();
    let r = R
        .get_or_init(Reactor::new)
        .as_ref()
        .map_err(|&e| io::Error::from_raw_os_error(e))?;
    START.call_once(|| {
        thread::Builder::new()
            .name("rt-epoll".into())
            .stack_size(REACTOR_STACK)
            .spawn(move || r.run())
            .expect("rt: failed to spawn rt-epoll thread");
    });
    Ok(r)
}

impl Reactor {
    fn new() -> Result<Self, i32> {
        // SAFETY: plain syscall; result checked.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(Self {
            // SAFETY: fresh fd we own.
            epfd: unsafe { OwnedFd::from_raw_fd(fd) },
            slab: Mutex::new(Slab::default()),
        })
    }

    fn slab(&self) -> MutexGuard<'_, Slab> {
        self.slab.lock().expect("rt: epoll slab lock poisoned")
    }

    pub(super) fn ctl(&self, op: i32, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut ev = libc::epoll_event { events, u64: token };
        // SAFETY: valid epfd; `ev` outlives the call (ignored for DEL).
        let rc = unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), op, fd, &raw mut ev) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn run(&self) -> ! {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
        let mut fire: Vec<(Arc<RegReady>, u8)> = Vec::new();
        let mut timers: Vec<usize> = Vec::new();
        loop {
            // SAFETY: valid epfd; buffer length matches `maxevents`.
            let n = unsafe {
                libc::epoll_wait(
                    self.epfd.as_raw_fd(),
                    events.as_mut_ptr(),
                    events.len() as i32,
                    -1,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                assert!(
                    e.kind() == io::ErrorKind::Interrupted,
                    "rt: epoll_wait failed: {e}"
                );
                continue;
            }
            {
                let slab = self.slab();
                for ev in &events[..n as usize] {
                    let (token, bits) = (ev.u64, ev.events);
                    if let Some(i) = super::timerfd::driver_index(token) {
                        timers.push(i);
                    } else if let Some(r) = slab.get(token) {
                        fire.push((Arc::clone(r), events_to_ready(bits)));
                    }
                }
            }
            // Wake outside the slab lock: wakers may (de)register. One lane
            // lock per batch of woken tasks, not per event.
            crate::runtime::batch_wakes(|| {
                for i in timers.drain(..) {
                    super::timerfd::expired(i);
                }
                for (r, bits) in fire.drain(..) {
                    r.mark(bits, 0);
                }
            });
        }
    }
}

fn interest_to_events(interest: Interest) -> u32 {
    let mut e = (libc::EPOLLET | libc::EPOLLRDHUP) as u32;
    if interest.contains(Interest::READABLE) {
        e |= libc::EPOLLIN as u32;
    }
    if interest.contains(Interest::WRITABLE) {
        e |= libc::EPOLLOUT as u32;
    }
    e
}

fn events_to_ready(events: u32) -> u8 {
    let both = Ready::READABLE.bits() | Ready::WRITABLE.bits();
    let mut bits = 0u8;
    if events & (libc::EPOLLIN | libc::EPOLLRDHUP) as u32 != 0 {
        bits |= Ready::READABLE.bits();
    }
    if events & libc::EPOLLOUT as u32 != 0 {
        bits |= Ready::WRITABLE.bits();
    }
    if events & (libc::EPOLLERR | libc::EPOLLHUP) as u32 != 0 {
        bits |= both;
    }
    bits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slab_tokens_are_generational() {
        let mut s = Slab::default();
        let cell = || Arc::new(RegReady::for_test());
        let a = s.insert(cell());
        s.remove(a);
        let b = s.insert(cell());
        assert_ne!(a, b, "reused slot must get a new token");
        assert!(s.get(a).is_none(), "stale token");
        assert!(s.get(b).is_some(), "live token");
    }

    #[test]
    fn err_hup_wake_both() {
        let both = Ready::READABLE.bits() | Ready::WRITABLE.bits();
        assert_eq!(events_to_ready(libc::EPOLLHUP as u32), both, "hup");
        assert_eq!(events_to_ready(libc::EPOLLERR as u32), both, "err");
        assert_eq!(
            events_to_ready(libc::EPOLLRDHUP as u32),
            Ready::READABLE.bits(),
            "rdhup"
        );
    }
}
