//! The timer driver's alarm: one GCD timer source per driver, targeting the
//! driver's `QoS` queue, with the core leeway so the kernel can coalesce
//! wakeups. Disarmed by an expiry at `FOREVER`; never cancelled (drivers
//! are static).

use std::ffi::c_void;

use dispatch2::{
    _dispatch_source_type_timer, DispatchObject, DispatchRetained, DispatchSource, DispatchTime,
};
use qos::Qos;

use super::global_queue;
use crate::platform::{Arm, Driver, Timer};

/// GCD timer source of one driver.
#[derive(Debug)]
pub(crate) struct OsTimer {
    source: DispatchRetained<DispatchSource>,
}

impl Timer for OsTimer {
    fn new(driver: &'static Driver, qos: Qos) -> Self {
        let ty = (&raw const _dispatch_source_type_timer).cast_mut();
        // SAFETY: timer source type with handle/mask 0; starts suspended.
        let source = unsafe { DispatchSource::new(ty, 0, 0, Some(&global_queue(qos))) };
        // SAFETY: the context is a static driver (no ownership to release).
        unsafe { source.set_context(std::ptr::from_ref(driver).cast_mut().cast()) };
        source.set_event_handler_f(fired);
        // Disarmed until the first `arm`.
        source.set_timer(DispatchTime::FOREVER, DispatchTime::FOREVER.0, 0);
        source.resume();
        Self { source }
    }

    fn arm(&self, arm: Arm) {
        let start = DispatchTime::try_from(arm.delay).unwrap_or(DispatchTime::FOREVER);
        let leeway = u64::try_from(arm.leeway.as_nanos()).unwrap_or(u64::MAX);
        // One-shot: no repeat interval.
        self.source
            .set_timer(start, DispatchTime::FOREVER.0, leeway);
    }

    fn disarm(&self) {
        self.source
            .set_timer(DispatchTime::FOREVER, DispatchTime::FOREVER.0, 0);
    }
}

extern "C" fn fired(ctx: *mut c_void) {
    // SAFETY: the context is a static driver.
    let driver = unsafe { &*ctx.cast_const().cast::<Driver>() };
    // A non-unwinding C callback.
    crate::task::contain(|| driver.fire());
}
