//! Timers via `CreateThreadpoolTimer` + `SetThreadpoolTimerEx`.
//!
//! - Coalescing: a tolerance window of ~1/16 of the delay (≤ 15 ms, 0 below
//!   16 ms) lets the kernel batch idle wakeups. Timers never fire early by
//!   design — but Windows waits can expire up to a tick before the requested
//!   time as measured by `Instant` (QPC), so the callback re-checks the
//!   deadline and re-arms itself for the remainder instead of waking early.
//! - [`Timer::reset`] re-arms in place; no reallocation.
//! - `Drop` disarms, cancels pending callbacks and waits for running ones, so
//!   the context can be freed. (A `Waker` that polls inline and drops its
//!   `Sleep` from inside `wake()` would deadlock here — wakers must schedule.)

use std::ffi::c_void;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::Waker;
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolTimer, CreateThreadpoolTimer, PTP_CALLBACK_INSTANCE, PTP_TIMER,
    SetThreadpoolTimerEx, WaitForThreadpoolTimerCallbacks,
};

/// `deadline` value meaning "not armed".
const NEVER: u64 = u64::MAX;

struct Inner {
    waker: AtomicWaker,
    /// Nanoseconds since [`BASE`], or [`NEVER`].
    deadline: AtomicU64,
    /// Set by `Drop`: callbacks must stop re-arming.
    closed: AtomicBool,
}

pub struct Timer {
    /// Boxed: its address is the callback context and must not move.
    inner: Box<Inner>,
    timer: PTP_TIMER,
}

static BASE: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_ns() -> u64 {
    BASE.elapsed().as_nanos() as u64
}

fn to_ns(deadline: Instant) -> u64 {
    u64::try_from(deadline.saturating_duration_since(*BASE).as_nanos()).unwrap_or(NEVER - 1)
}

impl Timer {
    /// Armed to fire after `duration`.
    pub fn new(duration: Duration) -> Self {
        LazyLock::force(&BASE);
        let inner = Box::new(Inner {
            waker: AtomicWaker::new(),
            deadline: AtomicU64::new(NEVER),
            closed: AtomicBool::new(false),
        });
        let ctx = std::ptr::from_ref::<Inner>(&inner)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: `ctx` points into the Box, which outlives the timer (see Drop).
        let timer = unsafe { CreateThreadpoolTimer(Some(on_timer), ctx, std::ptr::null()) };
        if timer == 0 {
            // Only fails on resource exhaustion; there is no meaningful fallback.
            panic!(
                "rt: CreateThreadpoolTimer failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let mut t = Self { inner, timer };
        t.reset(duration);
        t
    }

    /// Re-arm to fire after `duration` from now (replaces any pending expiry).
    /// Overflowing durations disarm.
    pub fn reset(&mut self, duration: Duration) {
        let ns = Instant::now().checked_add(duration).map_or(NEVER, to_ns);
        self.inner.deadline.store(ns, Ordering::Release);
        if ns == NEVER {
            // SAFETY: live timer; null due time stops new expiries.
            unsafe { SetThreadpoolTimerEx(self.timer, std::ptr::null(), 0, 0) };
        } else {
            arm(self.timer, ns.saturating_sub(now_ns()));
        }
    }

    pub fn register(&self, waker: &Waker) {
        self.inner.waker.register(waker);
    }
}

/// Arm `timer` to fire in `remaining_ns`, with a proportional coalescing window.
fn arm(timer: PTP_TIMER, remaining_ns: u64) {
    // Negative FILETIME = relative, in 100 ns units; round up so we never undershoot.
    let rel = -(remaining_ns.div_ceil(100).clamp(1, i64::MAX as u64) as i64);
    let due = FILETIME {
        dwLowDateTime: rel as u32,
        dwHighDateTime: (rel >> 32) as u32,
    };
    let window_ms = (remaining_ns / 16 / 1_000_000).min(15) as u32;
    // SAFETY: live timer; one-shot (period 0). Return value only reports whether
    // a previous expiry was pending.
    unsafe { SetThreadpoolTimerEx(timer, &due, 0, window_ms) };
}

unsafe extern "system" fn on_timer(_: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, timer: PTP_TIMER) {
    // SAFETY: `ctx` is the boxed Inner; Drop waits for callbacks before freeing it.
    let inner = unsafe { &*ctx.cast::<Inner>() };
    loop {
        let deadline = inner.deadline.load(Ordering::Acquire);
        if deadline == NEVER {
            return;
        }
        let now = now_ns();
        if now >= deadline {
            inner.waker.wake();
            return;
        }
        // Fired early (tick rounding vs QPC): re-arm for the remainder.
        if inner.closed.load(Ordering::Acquire) {
            return;
        }
        arm(timer, deadline - now);
        // A concurrent `reset` may have stored a new deadline before our arm
        // replaced its expiry; re-arm for the latest value.
        if inner.deadline.load(Ordering::Acquire) == deadline {
            return;
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.inner.closed.store(true, Ordering::Release);
        // SAFETY: timer owned exclusively. Disarm + cancel/wait twice: a callback
        // that started before `closed` was set may have re-armed during the first
        // wait; later callbacks see `closed` and never re-arm. CloseThreadpoolTimer
        // alone does not wait, so this ordering is what makes freeing `inner` safe.
        #[allow(clippy::multiple_unsafe_ops_per_block)]
        unsafe {
            for _ in 0..2 {
                SetThreadpoolTimerEx(self.timer, std::ptr::null(), 0, 0);
                WaitForThreadpoolTimerCallbacks(self.timer, 1);
            }
            CloseThreadpoolTimer(self.timer);
        }
    }
}
