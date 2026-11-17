//! Timers via a cancellable GCD timer source (`DISPATCH_SOURCE_TYPE_TIMER`).

use std::ffi::c_void;
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use atomic_waker::AtomicWaker;
use dispatch2::{
    _dispatch_source_type_timer, DispatchObject, DispatchQueue, DispatchRetained, DispatchSource,
    DispatchTime, GlobalQueueIdentifier,
};
use lease::ArcCtx;

pub struct Timer {
    source: DispatchRetained<DispatchSource>,
    waker: Arc<AtomicWaker>,
}

impl Timer {
    pub fn new(after: Duration) -> Self {
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            dispatch2::DispatchQoS::Default,
        ));
        let ty = (&raw const _dispatch_source_type_timer).cast_mut();
        // SAFETY: timer source type with handle/mask 0; starts suspended.
        let source = unsafe { DispatchSource::new(ty, 0, 0, Some(&queue)) };
        let waker = Arc::new(AtomicWaker::new());
        let ctx = ArcCtx::leak(Arc::clone(&waker)).cast::<c_void>();
        // SAFETY: ArcCtx lease reclaimed by the cancel handler.
        unsafe { source.set_context(ctx) };
        source.set_event_handler_f(fired);
        source.set_cancel_handler_f(canceled);
        let t = Self { source, waker };
        t.arm(after);
        t.source.resume();
        t
    }

    pub fn register(&self, waker: &Waker) {
        self.waker.register(waker);
    }

    pub fn reset(&mut self, after: Duration) {
        self.arm(after);
    }

    fn arm(&self, after: Duration) {
        let start = DispatchTime::try_from(after).unwrap_or(DispatchTime::FOREVER);
        // One-shot; leeway ≤ 1 ms lets the kernel coalesce wakeups.
        let leeway = (after.as_nanos() / 16).min(1_000_000) as u64;
        self.source
            .set_timer(start, DispatchTime::FOREVER.0, leeway);
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // Cancel handler reclaims the lease after any running event handler.
        self.source.cancel();
    }
}

extern "C" fn fired(ctx: *mut c_void) {
    // SAFETY: live lease until the cancel handler runs, which GCD orders after this.
    unsafe { ArcCtx::as_ref(ctx.cast_const().cast::<AtomicWaker>()) }.wake();
}

extern "C" fn canceled(ctx: *mut c_void) {
    // SAFETY: matching ArcCtx::leak; runs once.
    drop(unsafe { ArcCtx::from_raw(ctx.cast::<AtomicWaker>()) }.reclaim());
}
