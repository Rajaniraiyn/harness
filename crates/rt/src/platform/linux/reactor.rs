//! epoll reactor (Linux / Android): one lazily started `rt-epoll` thread.
//!
//! Registrations are keyed by a slab token (`generation << 32 | index`) in
//! `epoll_event.u64`, never by fd, so a stale event for a closed / reused fd
//! can't reach another registration.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::task::{Context, Poll};
use std::thread;

use crate::io::{Interest, Ready, ReadyEvent, RegReady};
use crate::util::lock;

pub type RawIo = RawFd;

/// epoll token reserved for the timer driver's timerfd.
pub(super) const TIMER_TOKEN: u64 = u64::MAX;

pub struct IoRegistration {
    fd: RawFd,
    token: u64,
    ready: Arc<RegReady>,
}

impl IoRegistration {
    pub fn new(fd: RawIo, interest: Interest) -> io::Result<Self> {
        if fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        let r = reactor()?;
        let ready = Arc::new(RegReady::new());
        let token = lock(&r.slab).insert(Arc::clone(&ready));
        if let Err(e) = r.ctl(libc::EPOLL_CTL_ADD, fd, interest_to_events(interest), token) {
            lock(&r.slab).remove(token);
            return Err(e);
        }
        Ok(Self { fd, token, ready })
    }

    pub fn poll_ready(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
    ) -> Poll<io::Result<ReadyEvent>> {
        self.ready.poll(cx, interest)
    }

    pub fn clear_ready(&self, ev: ReadyEvent) {
        self.ready.clear(ev);
    }
}

impl Drop for IoRegistration {
    fn drop(&mut self) {
        if let Ok(r) = reactor() {
            // fd is still open by contract; DEL before freeing the token.
            let _ = r.ctl(libc::EPOLL_CTL_DEL, self.fd, 0, 0);
            lock(&r.slab).remove(self.token);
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

    pub(super) fn ctl(&self, op: i32, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut ev = libc::epoll_event { events, u64: token };
        // SAFETY: valid epfd; `ev` outlives the call (ignored for DEL).
        let rc = unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), op, fd, &mut ev) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn run(&self) -> ! {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
        let mut fire: Vec<(Arc<RegReady>, u8)> = Vec::new();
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
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("rt: epoll_wait failed: {e}");
            }
            let mut timer = false;
            {
                let slab = lock(&self.slab);
                for ev in &events[..n as usize] {
                    let (token, bits) = (ev.u64, ev.events);
                    if token == TIMER_TOKEN {
                        timer = true;
                    } else if let Some(r) = slab.get(token) {
                        fire.push((Arc::clone(r), events_to_ready(bits)));
                    }
                }
            }
            if timer {
                super::timer::fire();
            }
            // Wake outside the slab lock: wakers may (de)register.
            for (r, bits) in fire.drain(..) {
                r.mark(bits);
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
        let a = s.insert(Arc::new(RegReady::new()));
        s.remove(a);
        let b = s.insert(Arc::new(RegReady::new()));
        assert_ne!(a, b, "reused slot must get a new token");
        assert!(s.get(a).is_none());
        assert!(s.get(b).is_some());
    }

    #[test]
    fn err_hup_wake_both() {
        let both = Ready::READABLE.bits() | Ready::WRITABLE.bits();
        assert_eq!(events_to_ready(libc::EPOLLHUP as u32), both);
        assert_eq!(events_to_ready(libc::EPOLLERR as u32), both);
        assert_eq!(
            events_to_ready(libc::EPOLLRDHUP as u32),
            Ready::READABLE.bits()
        );
    }

    /// Bug 13: a partial read keeps readiness; only WouldBlock clears it.
    #[test]
    fn pipe_readiness_survives_partial_read() {
        let mut fds = [0; 2];
        // SAFETY: plain syscall into a local array.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
        assert_eq!(rc, 0);
        // SAFETY: fresh fd we own.
        let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: fresh fd we own.
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let reg = crate::Registration::new(rd.as_raw_fd(), Interest::READABLE).unwrap();
        // SAFETY: writes 2 bytes from a static buffer.
        let n = unsafe { libc::write(wr.as_raw_fd(), b"ab".as_ptr().cast(), 2) };
        assert_eq!(n, 2);
        let read1 = |_: Ready| {
            let mut b = [0u8; 1];
            // SAFETY: reads at most 1 byte into a local buffer.
            match unsafe { libc::read(rd.as_raw_fd(), b.as_mut_ptr().cast(), 1) } {
                1 => Ok(b[0]),
                _ => Err(io::Error::last_os_error()),
            }
        };
        crate::run(async {
            let a = std::future::poll_fn(|cx| reg.poll_io(cx, Interest::READABLE, read1)).await;
            let b = std::future::poll_fn(|cx| reg.poll_io(cx, Interest::READABLE, read1)).await;
            assert_eq!((a.unwrap(), b.unwrap()), (b'a', b'b'));
        });
        drop(reg);
    }
}
