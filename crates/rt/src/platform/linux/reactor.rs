//! I/O interest via epoll (io_uring-ready seam).

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::thread;

use crate::io::{Interest, Ready, RegReady};
use crate::util::lock;

pub type RawIo = RawFd;

pub struct IoRegistration {
    fd: RawFd,
    state: Arc<RegReady>,
    reactor: Arc<Reactor>,
}

impl IoRegistration {
    pub fn new(fd: RawIo, interest: Interest) -> io::Result<Self> {
        if fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        let reactor = global_reactor();
        let state = Arc::new(RegReady::new());
        reactor.register(fd, interest, Arc::clone(&state))?;
        Ok(Self { fd, state, reactor })
    }

    pub fn set_waker(&self, waker: &std::task::Waker) {
        self.state.waker.register(waker);
    }

    pub fn poll_ready(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<Ready>> {
        self.state.poll(cx, interest)
    }
}

impl Drop for IoRegistration {
    fn drop(&mut self) {
        let _ = self.reactor.unregister(self.fd);
    }
}

struct Reactor {
    epfd: OwnedFd,
    regs: Mutex<HashMap<RawFd, Arc<RegReady>>>,
}

pub(super) fn global_reactor() -> Arc<Reactor> {
    static R: OnceLock<Arc<Reactor>> = OnceLock::new();
    R.get_or_init(|| {
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        assert!(fd >= 0, "epoll_create1 failed");
        let epfd = unsafe { OwnedFd::from_raw_fd(fd) };
        let r = Arc::new(Reactor {
            epfd,
            regs: Mutex::new(HashMap::new()),
        });
        let run = Arc::clone(&r);
        thread::Builder::new()
            .name("rt-epoll".into())
            .spawn(move || run.epoll_loop())
            .expect("rt-epoll thread");
        r
    })
    .clone()
}

impl Reactor {
    fn register(&self, fd: RawFd, interest: Interest, state: Arc<RegReady>) -> io::Result<()> {
        let mut ev = libc::epoll_event {
            events: interest_to_events(interest),
            u64: fd as u64,
        };
        let rc =
            unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        lock(&self.regs).insert(fd, state);
        Ok(())
    }

    fn unregister(&self, fd: RawFd) -> io::Result<()> {
        let rc = unsafe {
            libc::epoll_ctl(
                self.epfd.as_raw_fd(),
                libc::EPOLL_CTL_DEL,
                fd,
                std::ptr::null_mut(),
            )
        };
        lock(&self.regs).remove(&fd);
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn epoll_loop(self: &Arc<Self>) {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
        loop {
            let n = unsafe {
                libc::epoll_wait(
                    self.epfd.as_raw_fd(),
                    events.as_mut_ptr(),
                    events.len() as i32,
                    -1,
                )
            };
            if n < 0 {
                continue;
            }
            for ev in events.iter().take(n as usize) {
                let fd = ev.u64 as RawFd;
                let mut bits = 0u8;
                if ev.events & libc::EPOLLIN as u32 != 0 {
                    bits |= Ready::READABLE.bits();
                }
                if ev.events & libc::EPOLLOUT as u32 != 0 {
                    bits |= Ready::WRITABLE.bits();
                }
                let state = lock(&self.regs).get(&fd).cloned();
                if let Some(state) = state {
                    state.mark(bits);
                }
            }
        }
    }
}

fn interest_to_events(interest: Interest) -> u32 {
    let mut e = libc::EPOLLET as u32;
    if interest.contains(Interest::READABLE) {
        e |= libc::EPOLLIN as u32;
    }
    if interest.contains(Interest::WRITABLE) {
        e |= libc::EPOLLOUT as u32;
    }
    e
}
