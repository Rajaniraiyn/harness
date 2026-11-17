//! Timers via `CreateThreadpoolTimer`.
//!
//! Timer handle lives in [`OnceLock`]; the FFI context is an [`ArcCtx`] lease
//! reclaimed in `Drop` after the timer is closed — no `Arc::as_ptr` mut cast.

use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use std::task::Waker;
use std::time::Duration;

use atomic_waker::AtomicWaker;
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolTimer, CreateThreadpoolTimer, FILETIME, PTP_CALLBACK_INSTANCE, PTP_TIMER,
    SetThreadpoolTimer,
};

use crate::ffi::ArcCtx;

struct Inner {
    waker: AtomicWaker,
    timer: OnceLock<PTP_TIMER>,
    /// Leased FFI context; reclaimed in `Timer::Drop` after close.
    ctx: OnceLock<*mut Inner>,
}

pub struct Timer {
    inner: Arc<Inner>,
}

impl Timer {
    pub fn new(duration: Duration) -> Self {
        let inner = Arc::new(Inner {
            waker: AtomicWaker::new(),
            timer: OnceLock::new(),
            ctx: OnceLock::new(),
        });
        let ctx = ArcCtx::leak(Arc::clone(&inner)) as *mut c_void;
        // SAFETY: threadpool timer; context is ArcCtx lease of Inner.
        let timer =
            unsafe { CreateThreadpoolTimer(Some(timer_callback), ctx, std::ptr::null_mut()) };
        if timer.is_null() {
            // SAFETY: reclaim — callback never runs.
            drop(unsafe { ArcCtx::from_raw(ctx as *mut Inner) }.reclaim());
            let wait = Arc::clone(&inner);
            std::thread::spawn(move || {
                std::thread::sleep(duration);
                wait.waker.wake();
            });
            return Self { inner };
        }
        let _ = inner.timer.set(timer);
        let _ = inner.ctx.set(ctx as *mut Inner);
        // SAFETY: relative FILETIME; timer owned until Drop.
        unsafe {
            let due = duration_to_filetime(duration);
            SetThreadpoolTimer(timer, &due, 0, 0);
        }
        Self { inner }
    }

    pub fn register(&self, waker: &Waker) {
        self.inner.waker.register(waker);
    }
}

unsafe extern "system" fn timer_callback(
    _instance: PTP_CALLBACK_INSTANCE,
    ctx: *mut c_void,
    _timer: PTP_TIMER,
) {
    // SAFETY: ctx from ArcCtx::leak; re-lease so Drop can reclaim later.
    unsafe {
        ArcCtx::borrow_fire(ctx as *mut Inner, |inner| {
            inner.waker.wake();
        });
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(&timer) = self.inner.timer.get() {
            // SAFETY: created in new; close cancels outstanding callbacks.
            unsafe {
                CloseThreadpoolTimer(timer);
            }
        }
        if let Some(&ctx) = self.inner.ctx.get() {
            // SAFETY: lease from new; timer closed so callback will not re-enter.
            drop(unsafe { ArcCtx::from_raw(ctx) }.reclaim());
        }
    }
}

fn duration_to_filetime(d: Duration) -> FILETIME {
    let intervals = (d.as_nanos() / 100) as i64;
    let rel = -intervals;
    FILETIME {
        dwLowDateTime: rel as u32,
        dwHighDateTime: (rel >> 32) as u32,
    }
}
