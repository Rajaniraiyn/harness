//! Timers via timerfd on the shared epoll reactor (no thread-per-timer).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::task::Waker;
use std::time::Duration;

use crate::io::Interest;
use crate::platform::timerfd::make_timerfd;

use super::reactor::IoRegistration;

pub struct Timer {
    _fd: OwnedFd,
    reg: IoRegistration,
}

impl Timer {
    pub fn new(duration: Duration) -> Self {
        make_timerfd(duration)
            .and_then(|fd| {
                let raw = fd.as_raw_fd();
                let reg = IoRegistration::new(raw, Interest::READABLE)?;
                Ok(Self { _fd: fd, reg })
            })
            .unwrap_or_else(|_| fallback_pipe_timer(duration))
    }

    pub fn register(&self, waker: &Waker) {
        self.reg.set_waker(waker);
    }
}

fn fallback_pipe_timer(duration: Duration) -> Timer {
    let mut fds = [0i32; 2];
    // SAFETY: pipe2 wake channel when timerfd is unavailable.
    unsafe {
        assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC), 0);
    }
    let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write = fds[1];
    let reg = IoRegistration::new(read.as_raw_fd(), Interest::READABLE).expect("pipe registration");
    std::thread::spawn(move || {
        std::thread::sleep(duration);
        let b = [1u8];
        unsafe {
            let _ = libc::write(write, b.as_ptr().cast(), 1);
            libc::close(write);
        }
    });
    Timer { _fd: read, reg }
}
