//! Waiting for a kernel object to be signaled, on the Thread Pool: no thread
//! of ours blocks. Used for objects that are not sockets, such as a console
//! input handle (signaled while input is pending).

use std::ffi::c_void;
use std::fmt;
use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use atomic_waker::AtomicWaker;
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolWait, CreateThreadpoolWait, PTP_CALLBACK_INSTANCE, PTP_WAIT, SetThreadpoolWait,
    WaitForThreadpoolWaitCallbacks,
};

use crate::task::contain;

/// State the Thread Pool callback shares with the waiter.
#[derive(Default)]
struct Shared {
    /// The object was seen signaled since the last [`HandleWait::poll_signaled`].
    fired: AtomicBool,
    /// A wait is queued with the pool.
    armed: AtomicBool,
    waker: AtomicWaker,
}

/// Wakes a task when a kernel object (event, process, console input …) is
/// signaled. Each wait is one-shot: [`poll_signaled`](Self::poll_signaled)
/// queues it again when the task waits again.
pub struct HandleWait {
    wait: PTP_WAIT,
    handle: BorrowedHandle<'static>,
    /// Shares ownership with the callback's context pointer.
    shared: Arc<Shared>,
}

// SAFETY: `PTP_WAIT` is a Thread Pool object, usable from any thread; the
// handle is a borrowed kernel handle; `Shared` is atomics only.
unsafe impl Send for HandleWait {}
// SAFETY: as above; `poll_signaled` only touches atomics and Thread Pool calls
// that may race (re-arming a queued wait replaces it).
unsafe impl Sync for HandleWait {}

impl fmt::Debug for HandleWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandleWait")
            .field("handle", &self.handle)
            .field("armed", &self.shared.armed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl HandleWait {
    /// A waiter for `handle`, which must stay open for the life of the process
    /// (standard handles, or ones never closed).
    ///
    /// # Errors
    /// The Thread Pool could not create a wait object.
    pub fn new(handle: BorrowedHandle<'static>) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let ctx = Arc::into_raw(Arc::clone(&shared))
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: `on_signaled` matches the callback signature; `ctx` is an
        // `Arc<Shared>` reclaimed in `Drop` after the last callback.
        let wait = unsafe { CreateThreadpoolWait(Some(on_signaled), ctx, std::ptr::null()) };
        if wait == 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: no wait object took the context; reclaim it.
            drop(unsafe { Arc::from_raw(ctx.cast_const().cast::<Shared>()) });
            return Err(err);
        }
        Ok(Self {
            wait,
            handle,
            shared,
        })
    }

    /// `Ready` once the object has been signaled since the last `Ready`;
    /// otherwise queue a wait (if none is) and wake `cx` when it fires.
    pub fn poll_signaled(&self, cx: &mut Context<'_>) -> Poll<()> {
        if self.shared.fired.swap(false, Ordering::Acquire) {
            return Poll::Ready(());
        }
        self.shared.waker.register(cx.waker());
        if !self.shared.armed.swap(true, Ordering::AcqRel) {
            // SAFETY: live wait object and handle; no timeout.
            unsafe { SetThreadpoolWait(self.wait, self.handle.as_raw_handle(), std::ptr::null()) };
        }
        // Signaled between the first check and registering the waker.
        if self.shared.fired.swap(false, Ordering::Acquire) {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

impl Drop for HandleWait {
    fn drop(&mut self) {
        // SAFETY: live wait object: stop queueing, cancel what is pending,
        // wait out a running callback, then free it and its context.
        unsafe {
            SetThreadpoolWait(self.wait, std::ptr::null_mut(), std::ptr::null());
        }
        // SAFETY: as above.
        unsafe { WaitForThreadpoolWaitCallbacks(self.wait, 1) };
        // SAFETY: no callback runs or will run.
        unsafe { CloseThreadpoolWait(self.wait) };
        let ctx = Arc::as_ptr(&self.shared);
        // SAFETY: the reference `new` gave the callback context.
        drop(unsafe { Arc::from_raw(ctx) });
    }
}

/// # Safety
/// `ctx` is the `Arc<Shared>` pointer from [`HandleWait::new`], alive until
/// the wait object is closed.
unsafe extern "system" fn on_signaled(
    _: PTP_CALLBACK_INSTANCE,
    ctx: *mut c_void,
    _: PTP_WAIT,
    _: u32,
) {
    // SAFETY: per the contract above.
    let shared = unsafe { &*ctx.cast_const().cast::<Shared>() };
    contain(|| {
        shared.armed.store(false, Ordering::Release);
        shared.fired.store(true, Ordering::Release);
        shared.waker.wake();
    });
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::{AsHandle, FromRawHandle, OwnedHandle};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

    use super::*;

    #[test]
    fn wakes_when_signaled_and_rearms() {
        // SAFETY: plain manual-reset event, unsignaled; owned below.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        assert!(!raw.is_null(), "event");
        // SAFETY: fresh handle.
        let event: &'static OwnedHandle =
            Box::leak(Box::new(unsafe { OwnedHandle::from_raw_handle(raw) }));
        let wait = HandleWait::new(event.as_handle()).expect("wait");
        let poll = |w: &HandleWait| crate::run(std::future::poll_fn(|cx| w.poll_signaled(cx)));
        let addr = raw as usize;
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: live event handle (leaked above).
            unsafe { SetEvent(addr as HANDLE) };
        });
        poll(&wait);
        setter.join().expect("setter");
        // Still signaled (manual reset): the next wait fires again at once.
        poll(&wait);
    }
}
