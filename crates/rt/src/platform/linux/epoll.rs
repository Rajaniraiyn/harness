//! epoll reactor (Linux / Android): one lazily started `rt-epoll` thread.
//!
//! Edge-triggered registrations never disarm, so [`IoSource::arm`] is a no-op.
//! Registrations are keyed by a slab token (`generation << 32 | index`) in
//! `epoll_event.u64`, never by fd, so a stale event for a closed / reused fd
//! can't reach another registration. The timer drivers' timerfds share the
//! epoll set under reserved tokens at the top of the token space, as does an
//! eventfd for [`launch`] (thread creation in the epoll thread's class).
//!
//! Every waker call is [`contain`]ed: one panicking waker neither stops this
//! thread (every registration's only event source) nor costs other wakes.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};
use std::thread;

use qos::Qos;

use crate::io::Ready;
use crate::platform::{Interest, IoSource, RegReady};
use crate::task::contain;

/// POSIX file descriptor.
pub(crate) type RawIo = RawFd;
/// The descriptor a registration owns.
pub(crate) type OwnedIo = OwnedFd;

/// The reactor drains events, calls wakers and creates threads.
const REACTOR_STACK: usize = 64 << 10;
/// epoll token of the [`launch`] eventfd (below the timer tokens; slab tokens
/// never get there).
const LAUNCH_TOKEN: u64 = u64::MAX - 8;

/// A thread-creating job for the epoll thread.
pub(super) type Launch = Box<dyn FnOnce() + Send>;

/// One owned fd in the process epoll set (closed after its `EPOLL_CTL_DEL`).
#[derive(Debug)]
pub(crate) struct OsIo {
    fd: OwnedFd,
    token: u64,
}

impl IoSource for OsIo {
    fn new(fd: OwnedIo, interest: Interest, ready: &Arc<RegReady>, _qos: Qos) -> io::Result<Self> {
        let r = reactor()?;
        let token = r.slab().insert(Arc::clone(ready));
        let events = interest_to_events(interest);
        if let Err(e) = r.ctl(libc::EPOLL_CTL_ADD, fd.as_raw_fd(), events, token) {
            r.slab().remove(token);
            return Err(e);
        }
        Ok(Self { fd, token })
    }

    fn raw(&self) -> RawIo {
        self.fd.as_raw_fd()
    }

    fn arm(&self, _interest: Interest) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for OsIo {
    fn drop(&mut self) {
        if let Ok(r) = reactor() {
            // DEL before freeing the token; the fd closes after this body.
            let _ = r.ctl(libc::EPOLL_CTL_DEL, self.fd.as_raw_fd(), 0, 0);
            r.slab().remove(self.token);
        }
    }
}

pub(super) struct Reactor {
    epfd: OwnedFd,
    slab: Mutex<Slab>,
    /// Signals queued [`launch`] jobs.
    launch_fd: OwnedFd,
    launches: Mutex<Vec<Launch>>,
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
    // Inherits the class of the first caller: one this crate never moved
    // (pool workers start it before changing theirs; see `pool`).
    START.call_once(|| {
        thread::Builder::new()
            .name("rt-epoll".into())
            .stack_size(REACTOR_STACK)
            .spawn(move || r.run())
            .expect("rt: failed to spawn rt-epoll thread");
    });
    Ok(r)
}

/// Run `job` (which creates a thread) on the epoll thread, so the new thread
/// starts in its class rather than the caller's. Returns `job` if there is
/// no epoll thread to run it.
pub(super) fn launch(job: Launch) -> Result<(), Launch> {
    let Ok(r) = reactor() else {
        return Err(job);
    };
    r.launches
        .lock()
        .expect("rt: epoll launch lock poisoned")
        .push(job);
    let one = 1u64.to_ne_bytes();
    // SAFETY: writes 8 bytes from a local to our eventfd. It only fails when
    // the counter is about to overflow, i.e. when a wake is pending anyway.
    let _ = unsafe { libc::write(r.launch_fd.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    Ok(())
}

impl Reactor {
    fn new() -> Result<Self, i32> {
        let last_err = || {
            io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO)
        };
        // SAFETY: plain syscall; result checked.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(last_err());
        }
        // SAFETY: fresh fd we own.
        let epfd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: plain syscall; result checked.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(last_err());
        }
        let r = Self {
            epfd,
            slab: Mutex::new(Slab::default()),
            // SAFETY: fresh fd we own.
            launch_fd: unsafe { OwnedFd::from_raw_fd(fd) },
            launches: Mutex::new(Vec::new()),
        };
        let events = (libc::EPOLLIN | libc::EPOLLET) as u32;
        r.ctl(libc::EPOLL_CTL_ADD, fd, events, LAUNCH_TOKEN)
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))?;
        Ok(r)
    }

    /// Run the queued [`launch`] jobs.
    fn run_launches(&self) {
        let mut buf = [0u8; 8];
        // SAFETY: drain the counter of our nonblocking eventfd into a local buffer.
        let _ = unsafe {
            libc::read(
                self.launch_fd.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        let jobs = std::mem::take(
            &mut *self
                .launches
                .lock()
                .expect("rt: epoll launch lock poisoned"),
        );
        for job in jobs {
            contain(job);
        }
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
        let mut launches = false;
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
                    if token == LAUNCH_TOKEN {
                        launches = true;
                    } else if let Some(i) = super::timerfd::driver_index(token) {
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
                    contain(|| super::timerfd::expired(i));
                }
                for (r, bits) in fire.drain(..) {
                    contain(|| r.mark(bits, 0));
                }
            });
            if std::mem::take(&mut launches) {
                self.run_launches();
            }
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
