//! One-shot timers on the Thread Pool.
//!
//! - Coarse (`CreateThreadpoolTimer`): rounds up to the system tick (~15.6 ms)
//!   and coalesces within the core leeway. Used for delays of a tick or more,
//!   and always for `Utility` / `Background`.
//! - Precise (high-resolution waitable timer + `CreateThreadpoolWait`, Windows
//!   10 1803+): short delays on interactive classes fire within ~1 ms instead
//!   of a full tick, without raising the global timer resolution. Falls back
//!   to coarse where unsupported.
//!
//! The timer kind is chosen at creation; `reset` re-arms in place. `Drop`
//! cancels, waits for a running callback and closes, so no `fire` follows it.
//! (A waker that polls inline and drops its `Sleep` from inside `wake()` would
//! deadlock there — wakers must schedule.)

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::time::Duration;

use qos::Qos;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CloseThreadpoolTimer, CloseThreadpoolWait,
    CreateThreadpoolTimer, CreateThreadpoolWait, CreateWaitableTimerExW, PTP_CALLBACK_INSTANCE,
    PTP_TIMER, PTP_WAIT, SetThreadpoolTimerEx, SetThreadpoolWait, SetWaitableTimerEx,
    TIMER_ALL_ACCESS, TP_CALLBACK_ENVIRON_V3, WaitForThreadpoolTimerCallbacks,
    WaitForThreadpoolWaitCallbacks,
};

use super::tpool::callback_env;
use crate::platform::{Alarm, Arm, Timer};

/// Delays below one system tick use the precise path.
const TICK: Duration = Duration::from_micros(15_625);

/// Thread Pool timer that fires an [`Alarm`].
#[derive(Debug)]
pub(crate) struct OsTimer {
    kind: Kind,
    /// Callback context (`Arc::as_ptr`); outlives every callback (see `Drop`).
    _alarm: Arc<Alarm>,
}

#[derive(Debug)]
enum Kind {
    Coarse(PTP_TIMER),
    Precise { wait: PTP_WAIT, timer: OwnedHandle },
}

impl Timer for OsTimer {
    fn new(arm: Arm, alarm: Arc<Alarm>, qos: Qos) -> Self {
        let ctx = Arc::as_ptr(&alarm).cast_mut().cast::<c_void>();
        let env = callback_env(0, qos);
        let precise = arm.delay < TICK && !matches!(qos, Qos::Utility | Qos::Background);
        let kind = precise
            .then(|| precise_kind(ctx, &env))
            .flatten()
            .unwrap_or_else(|| {
                // SAFETY: `ctx` outlives the timer (see `Drop`); `env` is copied.
                let timer = unsafe { CreateThreadpoolTimer(Some(on_timer), ctx, &raw const env) };
                // Only fails on resource exhaustion; there is no meaningful fallback.
                assert!(
                    timer != 0,
                    "rt: CreateThreadpoolTimer failed: {}",
                    std::io::Error::last_os_error()
                );
                Kind::Coarse(timer)
            });
        let mut t = Self {
            kind,
            _alarm: alarm,
        };
        t.reset(arm);
        t
    }

    fn reset(&mut self, arm: Arm) {
        // Relative due time in 100 ns units (negative), rounded up so we never undershoot.
        let due = -(arm
            .delay
            .as_nanos()
            .div_ceil(100)
            .clamp(1, i64::MAX as u128) as i64);
        let window_ms = arm.leeway.as_millis() as u32;
        match &self.kind {
            Kind::Coarse(timer) => {
                let ft = FILETIME {
                    dwLowDateTime: due as u32,
                    dwHighDateTime: (due >> 32) as u32,
                };
                // SAFETY: live timer; one-shot (period 0). The return value only
                // reports whether an expiry was pending.
                unsafe { SetThreadpoolTimerEx(*timer, &raw const ft, 0, window_ms) };
            }
            Kind::Precise { wait, timer } => {
                // SAFETY: live timer handle; no completion routine.
                let set = unsafe {
                    SetWaitableTimerEx(
                        timer.as_raw_handle(),
                        &raw const due,
                        0,
                        None,
                        std::ptr::null(),
                        std::ptr::null(),
                        window_ms,
                    )
                };
                debug_assert!(set != 0, "SetWaitableTimerEx on a live timer");
                // SAFETY: live wait object and handle; replaces any pending wait.
                unsafe { SetThreadpoolWait(*wait, timer.as_raw_handle(), std::ptr::null()) };
            }
        }
    }
}

/// High-resolution waitable timer + TP wait, or `None` where unsupported.
fn precise_kind(ctx: *mut c_void, env: &TP_CALLBACK_ENVIRON_V3) -> Option<Kind> {
    // SAFETY: no name or security attributes; fails cleanly before Windows 10 1803.
    let raw = unsafe {
        CreateWaitableTimerExW(
            std::ptr::null(),
            std::ptr::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS,
        )
    };
    if raw.is_null() {
        return None;
    }
    // SAFETY: fresh handle, owned from here on.
    let timer = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: `ctx` outlives the wait (see `Drop`); `env` is copied.
    let wait = unsafe { CreateThreadpoolWait(Some(on_wait), ctx, env) };
    (wait != 0).then_some(Kind::Precise { wait, timer })
}

/// # Safety
/// `ctx` is the timer's `Alarm`, alive until `Drop` has waited for callbacks.
unsafe extern "system" fn on_timer(_: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_TIMER) {
    // SAFETY: per the contract above.
    unsafe { &*ctx.cast::<Alarm>() }.fire();
}

/// # Safety
/// As [`on_timer`].
unsafe extern "system" fn on_wait(_: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_WAIT, _: u32) {
    // SAFETY: per the contract above.
    unsafe { &*ctx.cast::<Alarm>() }.fire();
}

impl Drop for OsTimer {
    fn drop(&mut self) {
        // Stop new expiries, cancel queued callbacks, wait for a running one; then
        // nothing references `alarm` (callbacks never re-arm). Close alone does not wait.
        match &self.kind {
            Kind::Coarse(timer) => {
                // SAFETY: live timer owned exclusively; null due time disarms.
                unsafe { SetThreadpoolTimerEx(*timer, std::ptr::null(), 0, 0) };
                // SAFETY: as above.
                unsafe { WaitForThreadpoolTimerCallbacks(*timer, 1) };
                // SAFETY: as above; not used again.
                unsafe { CloseThreadpoolTimer(*timer) };
            }
            Kind::Precise { wait, .. } => {
                // SAFETY: live wait owned exclusively; null handle disarms.
                unsafe { SetThreadpoolWait(*wait, std::ptr::null_mut(), std::ptr::null()) };
                // SAFETY: as above.
                unsafe { WaitForThreadpoolWaitCallbacks(*wait, 1) };
                // SAFETY: as above; not used again. The timer handle closes after this.
                unsafe { CloseThreadpoolWait(*wait) };
            }
        }
    }
}
