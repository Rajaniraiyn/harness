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
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};
use std::thread;

use qos::Qos;
use rustix::buffer::spare_capacity;
use rustix::event::epoll::{self, EventData, EventFlags};
use rustix::event::{EventfdFlags, eventfd};
use rustix::io::Errno;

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
        if let Err(e) = r.add(fd.as_fd(), interest.into(), token) {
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
            let _ = epoll::delete(&r.epfd, &self.fd);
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
        let (_, ready) = self
            .entries
            .get((token as u32) as usize)
            .filter(|(gen_, _)| *gen_ == (token >> 32) as u32)?;
        ready.as_ref()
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
    static R: OnceLock<Result<Reactor, Errno>> = OnceLock::new();
    static START: Once = Once::new();
    let r = R
        .get_or_init(Reactor::new)
        .as_ref()
        .map_err(|&e| io::Error::from(e))?;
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
    // Fails only when the counter is about to overflow, i.e. when a wake is
    // pending anyway.
    let _ = rustix::io::write(&r.launch_fd, &1u64.to_ne_bytes());
    Ok(())
}

impl Reactor {
    fn new() -> Result<Self, Errno> {
        let r = Self {
            epfd: epoll::create(epoll::CreateFlags::CLOEXEC)?,
            slab: Mutex::new(Slab::default()),
            launch_fd: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?,
            launches: Mutex::new(Vec::new()),
        };
        let flags = EventFlags::IN | EventFlags::ET;
        epoll::add(
            &r.epfd,
            &r.launch_fd,
            EventData::new_u64(LAUNCH_TOKEN),
            flags,
        )?;
        Ok(r)
    }

    /// Run the queued [`launch`] jobs.
    fn run_launches(&self) {
        // Drain the counter of our nonblocking eventfd.
        let _ = rustix::io::read(&self.launch_fd, &mut [0u8; 8]);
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

    /// Add `fd` to the epoll set under `token`.
    pub(super) fn add(&self, fd: BorrowedFd<'_>, flags: EventFlags, token: u64) -> io::Result<()> {
        Ok(epoll::add(
            &self.epfd,
            fd,
            EventData::new_u64(token),
            flags,
        )?)
    }

    fn run(&self) -> ! {
        let mut events: Vec<epoll::Event> = Vec::with_capacity(64);
        let mut fire: Vec<(Arc<RegReady>, Ready)> = Vec::new();
        loop {
            events.clear();
            match epoll::wait(&self.epfd, spare_capacity(&mut events), None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(e) => panic!("rt: epoll_wait failed: {e}"),
            }
            // A bit per expired timer driver.
            let mut timers = 0u16;
            let mut launches = false;
            {
                let slab = self.slab();
                for ev in &events {
                    let (token, bits) = (ev.data.u64(), ev.flags);
                    if token == LAUNCH_TOKEN {
                        launches = true;
                    } else if let Some(i) = super::timerfd::driver_index(token) {
                        timers |= 1 << i;
                    } else if let Some(r) = slab.get(token) {
                        fire.push((Arc::clone(r), Ready::from(bits)));
                    }
                }
            }
            // Wake outside the slab lock: wakers may (de)register. One lane
            // lock per batch of woken tasks, not per event.
            crate::runtime::batch_wakes(|| {
                for i in crate::time::ones(timers) {
                    contain(|| super::timerfd::expired(i));
                }
                for (r, ready) in fire.drain(..) {
                    contain(|| r.mark(ready, 0));
                }
            });
            if launches {
                self.run_launches();
            }
        }
    }
}


impl From<Interest> for EventFlags {
    #[inline]
    fn from(interest: Interest) -> Self {
        let mut e = Self::ET | Self::RDHUP;
        if interest.contains(Interest::READABLE) {
            e |= Self::IN;
        }
        if interest.contains(Interest::WRITABLE) {
            e |= Self::OUT;
        }
        e
    }
}

impl From<EventFlags> for Ready {
    #[inline]
    fn from(events: EventFlags) -> Self {
        let both = Self::READABLE.bits() | Self::WRITABLE.bits();
        let mut bits = 0u8;
        if events.intersects(EventFlags::IN | EventFlags::RDHUP) {
            bits |= Self::READABLE.bits();
        }
        if events.contains(EventFlags::OUT) {
            bits |= Self::WRITABLE.bits();
        }
        if events.intersects(EventFlags::ERR | EventFlags::HUP) {
            bits |= both;
        }
        Self::from(bits)
    }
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
        assert_eq!(Ready::from(EventFlags::HUP).bits(), both, "hup");
        assert_eq!(Ready::from(EventFlags::ERR).bits(), both, "err");
        assert_eq!(
            Ready::from(EventFlags::RDHUP).bits(),
            Ready::READABLE.bits(),
            "rdhup"
        );
    }
}
