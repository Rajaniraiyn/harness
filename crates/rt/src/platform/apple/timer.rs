//! One-shot timers on a GCD timer source targeting the runtime's `QoS` queue,
//! with the core leeway so the kernel can coalesce wakeups.

use std::ffi::c_void;
use std::sync::Arc;

use dispatch2::{
    _dispatch_source_type_timer, DispatchObject, DispatchRetained, DispatchSource, DispatchTime,
};
use qos::Qos;

use super::global_queue;
use crate::platform::{Alarm, Arm, Timer};

/// GCD timer source that fires an [`Alarm`].
#[derive(Debug)]
pub(crate) struct OsTimer {
    source: DispatchRetained<DispatchSource>,
}

impl Timer for OsTimer {
    fn new(arm: Arm, alarm: Arc<Alarm>, qos: Qos) -> Self {
        let ty = (&raw const _dispatch_source_type_timer).cast_mut();
        // SAFETY: timer source type with handle/mask 0; starts suspended.
        let source = unsafe { DispatchSource::new(ty, 0, 0, Some(&global_queue(qos))) };
        let ctx = Arc::into_raw(alarm).cast_mut().cast::<c_void>();
        // SAFETY: one strong count, reclaimed by the cancel handler.
        unsafe { source.set_context(ctx) };
        source.set_event_handler_f(fired);
        source.set_cancel_handler_f(canceled);
        let mut t = Self { source };
        t.reset(arm);
        t.source.resume();
        t
    }

    fn reset(&mut self, arm: Arm) {
        let start = DispatchTime::try_from(arm.delay).unwrap_or(DispatchTime::FOREVER);
        let leeway = u64::try_from(arm.leeway.as_nanos()).unwrap_or(u64::MAX);
        // One-shot: no repeat interval.
        self.source
            .set_timer(start, DispatchTime::FOREVER.0, leeway);
    }
}

impl Drop for OsTimer {
    fn drop(&mut self) {
        // Asynchronous: a handler already running may still fire the (kept
        // alive) alarm, which only wakes a stale waker; none starts afterwards.
        self.source.cancel();
    }
}

extern "C" fn fired(ctx: *mut c_void) {
    // SAFETY: the strong count lives until the cancel handler, which GCD runs
    // after every event handler.
    unsafe { &*ctx.cast_const().cast::<Alarm>() }.fire();
}

extern "C" fn canceled(ctx: *mut c_void) {
    // SAFETY: matching `Arc::into_raw` in `new`; GCD runs this once.
    drop(unsafe { Arc::from_raw(ctx.cast_const().cast::<Alarm>()) });
}
