//! Waiting for a kernel object to be signaled, on the Thread Pool: no thread
//! of ours blocks. Used for objects that are not sockets, such as a console
//! input handle (signaled while input is pending).
//!
//! Teardown never waits on user code: a callback takes its own count of the
//! shared state and leaves the pool's callback accounting
//! (`DisassociateCurrentThreadFromCallback`) before it calls the waker, so
//! [`HandleWait`]'s `Drop` waits only for that short prologue, even when the
//! waker itself drops the wait (a closed runtime cancelling the woken task
//! inline) or another thread drops it while holding a lock the waker needs.

use std::ffi::c_void;
use std::fmt;
use std::mem::ManuallyDrop;
use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use windows_sys::Win32::System::Threading::{
    CloseThreadpoolWait, CreateThreadpoolWait, DisassociateCurrentThreadFromCallback,
    PTP_CALLBACK_INSTANCE, PTP_WAIT, SetThreadpoolWait, WaitForThreadpoolWaitCallbacks,
};

use crate::task::contain;
use crate::waker::AtomicWaker;

/// State the Thread Pool callback shares with the waiter.
struct Shared {
    /// The object was seen signaled since the last [`HandleWait::poll_signaled`].
    fired: AtomicBool,
    /// A wait is queued with the pool.
    armed: AtomicBool,
    waker: AtomicWaker,
}

/// Wakes a task when a kernel object (event, process, console input …) is
/// signaled. Each wait is one-shot: [`poll_signaled`](Self::poll_signaled)
/// queues it again when the task waits again, and signals between two polls
/// count as one.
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
    /// The Thread Pool could not create a wait object, or this runs inside a
    /// simulation ([`std::io::ErrorKind::Unsupported`]: simulated worlds use channels).
    pub fn new(handle: BorrowedHandle<'static>) -> std::io::Result<Self> {
        #[cfg(feature = "sim")]
        if crate::sim::current().is_some() {
            return Err(std::io::ErrorKind::Unsupported.into());
        }
        let shared = Arc::new(Shared {
            fired: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        });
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
        // wait out a callback still borrowing the context (callbacks leave
        // the accounting before running the waker, so this never waits on a
        // waker, nor on the callback this drop may be running in), then free
        // it and the context's count.
        unsafe {
            SetThreadpoolWait(self.wait, std::ptr::null_mut(), std::ptr::null());
        }
        // SAFETY: as above.
        unsafe { WaitForThreadpoolWaitCallbacks(self.wait, 1) };
        // SAFETY: no callback borrows the context any more; one that left
        // the accounting holds its own count. Allowed from such a callback:
        // the OS frees the object after it returns.
        unsafe { CloseThreadpoolWait(self.wait) };
        let ctx = Arc::as_ptr(&self.shared);
        // SAFETY: the reference `new` gave the callback context.
        drop(unsafe { Arc::from_raw(ctx) });
    }
}

/// # Safety
/// `ctx` is the `Arc<Shared>` pointer from [`HandleWait::new`], alive while
/// this callback is counted by the pool (`Drop` waits for that).
unsafe extern "system" fn on_signaled(
    instance: PTP_CALLBACK_INSTANCE,
    ctx: *mut c_void,
    _: PTP_WAIT,
    _: u32,
) {
    // SAFETY: per the contract above: borrow the context's count to take one
    // of our own, which keeps `Shared` alive past the disassociation.
    let shared = Arc::clone(&ManuallyDrop::new(unsafe {
        Arc::from_raw(ctx.cast_const().cast::<Shared>())
    }));
    // SAFETY: `instance` is this callback's; from here on `Drop` no longer
    // waits for it, and nothing below touches `ctx`.
    unsafe { DisassociateCurrentThreadFromCallback(instance) };
    contain(move || {
        // In this order: a poll that consumes `fired` must find `armed`
        // already clear, or it would skip the re-arm and lose the next
        // signal. (The other order's cost: at worst one extra callback.)
        shared.armed.store(false, Ordering::Release);
        shared.fired.store(true, Ordering::Release);
        shared.waker.wake();
    });
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::os::windows::io::{AsHandle, FromRawHandle, OwnedHandle};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

    use super::*;

    fn event() -> &'static OwnedHandle {
        // SAFETY: plain manual-reset event, unsignaled; owned below.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        assert!(!raw.is_null(), "event");
        // SAFETY: fresh handle.
        Box::leak(Box::new(unsafe { OwnedHandle::from_raw_handle(raw) }))
    }

    /// A waker that drops the wait it was woken by, inline in the callback
    /// (as a closed runtime cancelling the woken task does): no self-wait.
    #[test]
    fn dropped_by_its_own_waker() {
        use std::sync::Mutex;
        use std::sync::atomic::AtomicBool;
        use std::task::{Wake, Waker};

        struct Owner {
            wait: Mutex<Option<HandleWait>>,
            dropped: AtomicBool,
        }
        impl Wake for Owner {
            fn wake(self: Arc<Self>) {
                drop(self.wait.lock().expect("lock").take());
                self.dropped.store(true, Ordering::Release);
            }
        }
        let event = event();
        let owner = Arc::new(Owner {
            wait: Mutex::new(Some(HandleWait::new(event.as_handle()).expect("wait"))),
            dropped: AtomicBool::new(false),
        });
        let waker = Waker::from(Arc::clone(&owner));
        let pending = owner
            .wait
            .lock()
            .expect("lock")
            .as_ref()
            .expect("wait")
            .poll_signaled(&mut Context::from_waker(&waker));
        assert!(pending.is_pending(), "armed");
        drop(waker);
        // SAFETY: live event handle (leaked above).
        unsafe { SetEvent(event.as_raw_handle()) };
        let start = std::time::Instant::now();
        while !owner.dropped.load(Ordering::Acquire) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "the drop waited for its own callback"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn wakes_when_signaled_and_rearms() {
        let event = event();
        let raw = event.as_raw_handle();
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
