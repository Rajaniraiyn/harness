//! Timers via timerfd registered on the thread [`ALooper`].
//!
//! Lease model matches Windows TP timers: the event callback only borrows; [`Drop`]
//! removes the fd and reclaims the [`ArcCtx`] exactly once.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use atomic_waker::AtomicWaker;

use crate::platform::timerfd::make_timerfd;
use lease::ArcCtx;

use super::looper::{ALOOPER_EVENT_INPUT, ALooper_addFd, ALooper_removeFd, ALooperPtr, prepare};

enum TimerInner {
    Looper {
        waker: Arc<AtomicWaker>,
        fd: OwnedFd,
        looper: ALooperPtr,
        /// `ArcCtx` lease; reclaimed in [`Drop`] (callback only borrows).
        lease: *mut AtomicWaker,
    },
    Fallback(Arc<AtomicWaker>),
}

pub struct Timer {
    inner: TimerInner,
}

impl Timer {
    pub fn new(duration: Duration) -> Self {
        if let Ok(timer) = try_looper_timer(duration) {
            return timer;
        }
        let waker = Arc::new(AtomicWaker::new());
        let wait = Arc::clone(&waker);
        std::thread::spawn(move || {
            std::thread::sleep(duration);
            wait.wake();
        });
        Self {
            inner: TimerInner::Fallback(waker),
        }
    }

    pub fn register(&self, waker: &Waker) {
        match &self.inner {
            TimerInner::Looper { waker: slot, .. } | TimerInner::Fallback(slot) => {
                slot.register(waker);
            }
        }
    }
}

fn try_looper_timer(duration: Duration) -> std::io::Result<Timer> {
    let fd = make_timerfd(duration)?;
    let looper = prepare().ok_or_else(|| std::io::Error::other("ALooper_prepare failed"))?;
    let waker = Arc::new(AtomicWaker::new());
    let lease = ArcCtx::leak(Arc::clone(&waker));
    let raw = fd.as_raw_fd();
    let rc = unsafe {
        ALooper_addFd(
            looper.as_ptr(),
            raw,
            -1,
            ALOOPER_EVENT_INPUT,
            Some(timer_cb),
            lease.cast(),
        )
    };
    if rc < 0 {
        // SAFETY: reclaim — callback never installed.
        drop(unsafe { ArcCtx::from_raw(lease) }.reclaim());
        return Err(std::io::Error::other("ALooper_addFd failed"));
    }
    Ok(Timer {
        inner: TimerInner::Looper {
            waker,
            fd,
            looper,
            lease,
        },
    })
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let TimerInner::Looper {
            fd, looper, lease, ..
        } = &self.inner
        {
            // SAFETY: unregister then reclaim; callback only uses as_ref.
            unsafe {
                ALooper_removeFd(looper.as_ptr(), fd.as_raw_fd());
                drop(ArcCtx::from_raw(*lease).reclaim());
            }
        }
    }
}

/// # Safety
/// `data` is the live `ArcCtx` lease until [`Timer`] drops.
unsafe extern "C" fn timer_cb(fd: i32, _events: i32, data: *mut std::ffi::c_void) -> i32 {
    let mut buf = [0u8; 8];
    let _ = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    // SAFETY: lease live until Drop; wake then let looper remove fd (return 0).
    unsafe { ArcCtx::as_ref(data as *const AtomicWaker) }.wake();
    0
}
