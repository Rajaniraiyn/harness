//! The timer driver's alarm on the Thread Pool.
//!
//! - Coarse (`CreateThreadpoolTimer`): rounds up to the system tick (~15.6 ms)
//!   and coalesces within the core leeway. Used for delays of a tick or more,
//!   and always for `Utility` / `Background`.
//! - Precise (high-resolution waitable timer + `CreateThreadpoolWait`, Windows
//!   10 1803+): short delays on interactive classes — and every delay on
//!   `UserInteractive`, whose leeway (≤ 1 ms) a tick-rounded timer cannot
//!   honor — fire within ~1 ms instead of a full tick, without raising the
//!   global timer resolution. Absent where unsupported (coarse then serves
//!   every delay).
//!
//! Callbacks run at high priority on the default pool (they only wake
//! tasks); the class picks coarse vs precise. Each `arm` sets one of the two
//! (coarse if arming the precise timer fails) and, when that switches
//! source, cancels the other, so no stale expiry fires; `disarm` cancels the
//! one in use. Both live as long as the (static) driver.

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use qos::Qos;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CreateThreadpoolTimer,
    CreateThreadpoolWait, CreateWaitableTimerExW, PTP_CALLBACK_INSTANCE, PTP_TIMER, PTP_WAIT,
    SetThreadpoolTimerEx, SetThreadpoolWait, SetWaitableTimerEx, TIMER_ALL_ACCESS,
};

use super::tpool::callback_env;
use crate::platform::{Arm, Driver, Timer};
use crate::task::contain;

/// Delays below one system tick use the precise path.
const TICK: Duration = Duration::from_micros(15_625);

/// Thread Pool alarm of one timer driver.
#[derive(Debug)]
pub(crate) struct OsTimer {
    coarse: PTP_TIMER,
    precise: Option<(PTP_WAIT, OwnedHandle)>,
    qos: Qos,
    /// The last `arm` used `precise` (the coarse timer is then cancelled).
    on_precise: AtomicBool,
}

/// Whether `delay` takes the precise path on a `qos` driver that has one.
pub(super) const fn wants_precise(qos: Qos, delay: Duration) -> bool {
    matches!(qos, Qos::UserInteractive) || delay.as_nanos() < TICK.as_nanos()
}

#[cfg(test)]
impl OsTimer {
    /// Whether this alarm has the high-resolution path.
    pub(super) fn has_precise(&self) -> bool {
        self.precise.is_some()
    }
}

impl Timer for OsTimer {
    fn new(driver: &'static Driver, qos: Qos) -> Self {
        let ctx = std::ptr::from_ref(driver).cast_mut().cast::<c_void>();
        // Expiries only wake tasks: run them ahead of task callbacks, or a busy
        // pool delays every sleep by its whole backlog.
        let env = callback_env(0, Qos::UserInteractive);
        // SAFETY: `ctx` is a static driver; `env` is copied.
        let coarse = unsafe { CreateThreadpoolTimer(Some(on_timer), ctx, &raw const env) };
        // Only fails on resource exhaustion; there is no meaningful fallback.
        assert!(
            coarse != 0,
            "rt: CreateThreadpoolTimer failed: {}",
            std::io::Error::last_os_error()
        );
        let precise = (!matches!(qos, Qos::Utility | Qos::Background))
            .then(|| {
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
                // SAFETY: as for `coarse`.
                let wait = unsafe { CreateThreadpoolWait(Some(on_wait), ctx, &raw const env) };
                (wait != 0).then_some((wait, timer))
            })
            .flatten();
        Self {
            coarse,
            precise,
            qos,
            on_precise: AtomicBool::new(false),
        }
    }

    fn arm(&self, arm: Arm) {
        // Relative due time in 100 ns units (negative), rounded up so we never undershoot.
        let due = -(arm
            .delay
            .as_nanos()
            .div_ceil(100)
            .clamp(1, i64::MAX as u128) as i64);
        if let Some((wait, timer)) = &self.precise
            && wants_precise(self.qos, arm.delay)
        {
            // No tolerable delay: high-resolution timers reject one, and
            // precision is this path's point.
            // SAFETY: live timer handle; no completion routine.
            let set = unsafe {
                SetWaitableTimerEx(
                    timer.as_raw_handle(),
                    &raw const due,
                    0,
                    None,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                )
            };
            if set != 0 {
                // SAFETY: live wait object and handle; replaces any pending wait.
                unsafe { SetThreadpoolWait(*wait, timer.as_raw_handle(), std::ptr::null()) };
                // Calls are serialized by the driver: `Relaxed` suffices.
                if !self.on_precise.swap(true, Ordering::Relaxed) {
                    self.cancel_coarse();
                }
                return;
            }
            // Not expected on a live timer, but a sleep must never be left
            // without an alarm: the coarse timer still fires, a tick late.
        }
        let ft = FILETIME {
            dwLowDateTime: due as u32,
            dwHighDateTime: (due >> 32) as u32,
        };
        let window_ms = arm.leeway.as_millis() as u32;
        // SAFETY: live timer; one-shot (period 0). The return value only
        // reports whether an expiry was pending.
        unsafe { SetThreadpoolTimerEx(self.coarse, &raw const ft, 0, window_ms) };
        if self.on_precise.swap(false, Ordering::Relaxed) {
            self.cancel_precise();
        }
    }

    fn disarm(&self) {
        if self.on_precise.load(Ordering::Relaxed) {
            self.cancel_precise();
        } else {
            self.cancel_coarse();
        }
    }
}

impl OsTimer {
    fn cancel_coarse(&self) {
        // SAFETY: live timer; a null due time cancels a pending expiry.
        unsafe { SetThreadpoolTimerEx(self.coarse, std::ptr::null(), 0, 0) };
    }

    fn cancel_precise(&self) {
        if let Some((wait, timer)) = &self.precise {
            // SAFETY: live wait object; a null handle stops queueing callbacks.
            unsafe { SetThreadpoolWait(*wait, std::ptr::null_mut(), std::ptr::null()) };
            // SAFETY: live timer handle; no kernel expiry is left to signal.
            unsafe { CancelWaitableTimer(timer.as_raw_handle()) };
        }
    }
}

/// # Safety
/// `ctx` is a static [`Driver`].
unsafe extern "system" fn on_timer(_: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_TIMER) {
    // SAFETY: per the contract above.
    let driver = unsafe { &*ctx.cast_const().cast::<Driver>() };
    contain(|| driver.fire());
}

/// # Safety
/// As [`on_timer`].
unsafe extern "system" fn on_wait(_: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_WAIT, _: u32) {
    // SAFETY: per the contract above.
    let driver = unsafe { &*ctx.cast_const().cast::<Driver>() };
    contain(|| driver.fire());
}
