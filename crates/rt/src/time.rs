//! Timers — portable façade over OS timer sources.
//!
//! The stored [`Instant`] is the single source of truth for "has the deadline
//! passed?"; the OS timer is only a one-shot nudge ([`Alarm`]). Core arms it on
//! the first pending poll, re-arms it when it fired early, re-arms it in place
//! on [`Sleep::reset`], and cancels it on drop.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;

use crate::platform::{self, Timer as _};

/// ~30 years: stands in for "never" when `now + duration` overflows.
const FAR_FUTURE: Duration = Duration::from_hours(24 * 365 * 30);
/// Below this, timers get no slack.
const PRECISE_BELOW: Duration = Duration::from_millis(1);
/// Upper bound on coalescing slack (one Windows tick).
const MAX_LEEWAY: Duration = Duration::from_millis(15);

/// `now + duration`, saturating to [`FAR_FUTURE`].
fn deadline_after(now: Instant, duration: Duration) -> Instant {
    now.checked_add(duration.min(FAR_FUTURE))
        .or_else(|| now.checked_add(FAR_FUTURE))
        .unwrap_or(now)
}

/// How late a timer of `delay` may fire so the OS can batch wakeups:
/// 1/16 of the delay, at most 15 ms, none below 1 ms.
pub(crate) fn leeway(delay: Duration) -> Duration {
    if delay < PRECISE_BELOW {
        Duration::ZERO
    } else {
        (delay / 16).min(MAX_LEEWAY)
    }
}

/// What a backend timer is armed with (one clock read per poll).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Arm {
    /// Fire at or after this instant.
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "android")),
        expect(
            dead_code,
            reason = "only the Linux driver keys timers by absolute deadline"
        )
    )]
    pub(crate) deadline: Instant,
    /// `deadline - now` at arm time (for relative OS timers).
    pub(crate) delay: Duration,
    /// Allowed lateness.
    pub(crate) leeway: Duration,
}

impl Arm {
    fn new(deadline: Instant, now: Instant) -> Self {
        let delay = deadline.saturating_duration_since(now);
        Self {
            deadline,
            delay,
            leeway: leeway(delay),
        }
    }
}

/// Shared between a [`Sleep`] and its OS timer: the timer calls [`fire`](Self::fire).
#[derive(Debug, Default)]
pub(crate) struct Alarm {
    waker: AtomicWaker,
    fired: AtomicBool,
}

impl Alarm {
    /// Timer expired: wake the sleeper (which re-arms if it was early).
    pub(crate) fn fire(&self) {
        self.fired.store(true, Ordering::Release);
        self.waker.wake();
    }
}

/// Wait for `duration`. Overflowing durations (e.g. `Duration::MAX`) never elapse in practice.
pub fn sleep(duration: Duration) -> Sleep {
    sleep_until(deadline_after(Instant::now(), duration))
}

/// Wait until `deadline`.
pub fn sleep_until(deadline: Instant) -> Sleep {
    Sleep {
        deadline,
        timer: None,
    }
}

/// Future returned by [`sleep`] / [`sleep_until`].
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Sleep {
    deadline: Instant,
    /// Armed lazily on first pending poll.
    timer: Option<(platform::OsTimer, Arc<Alarm>)>,
}

impl fmt::Debug for Sleep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sleep")
            .field("deadline", &self.deadline)
            .field("armed", &self.timer.is_some())
            .finish()
    }
}

impl Sleep {
    /// When this sleep completes.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// `true` once the deadline passed.
    pub fn is_elapsed(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Move the deadline, re-arming the existing OS timer in place.
    pub fn reset(&mut self, deadline: Instant) {
        self.deadline = deadline;
        if let Some((t, alarm)) = &mut self.timer {
            alarm.fired.store(false, Ordering::Relaxed);
            t.reset(Arm::new(deadline, Instant::now()));
        }
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let now = Instant::now();
        if now >= this.deadline {
            this.timer = None;
            return Poll::Ready(());
        }
        if let Some((t, alarm)) = &mut this.timer {
            alarm.waker.register(cx.waker());
            // Fired before the deadline (tick rounding / clock skew): re-arm.
            if alarm.fired.swap(false, Ordering::AcqRel) {
                t.reset(Arm::new(this.deadline, now));
            }
        } else {
            let alarm = Arc::new(Alarm::default());
            // Register before arming: an immediate fire still wakes us.
            alarm.waker.register(cx.waker());
            let arm = Arm::new(this.deadline, now);
            let t = platform::OsTimer::new(arm, Arc::clone(&alarm), crate::runtime::current_qos());
            this.timer = Some((t, alarm));
        }
        Poll::Pending
    }
}

/// Error from [`timeout`]: the deadline passed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl fmt::Display for Elapsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("deadline has elapsed")
    }
}

impl std::error::Error for Elapsed {}

/// Bound `future` by `duration`. No OS timer exists until the first pending poll.
pub fn timeout<F: Future>(duration: Duration, future: F) -> Timeout<F> {
    Timeout {
        future,
        delay: sleep(duration),
    }
}

/// Future returned by [`timeout`].
#[must_use = "futures do nothing unless you `.await` or poll them"]
#[derive(Debug)]
pub struct Timeout<F> {
    future: F,
    delay: Sleep,
}

impl<F> Timeout<F> {
    /// Structural pin projection for `future`; `delay` is `Unpin`.
    #[inline]
    fn project(self: Pin<&mut Self>) -> (Pin<&mut F>, &mut Sleep) {
        // SAFETY: `future` is structurally pinned and never moved out of a
        // pinned `Timeout`; `delay` is `Unpin`, so handing out `&mut` is fine.
        let this = unsafe { self.get_unchecked_mut() };
        // SAFETY: as above; `this.future` stays in place for the pin's lifetime.
        let future = unsafe { Pin::new_unchecked(&mut this.future) };
        (future, &mut this.delay)
    }
}

impl<F: Future> Future for Timeout<F> {
    type Output = Result<F::Output, Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (fut, delay) = self.project();
        if let Poll::Ready(v) = fut.poll(cx) {
            return Poll::Ready(Ok(v));
        }
        Pin::new(delay).poll(cx).map(|()| Err(Elapsed))
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    pub(super) fn leeway_bounds(delay: Duration) {
        let l = leeway(delay);
        assert!(l <= MAX_LEEWAY, "bounded slack");
        assert!(l <= delay / 16, "proportional slack");
        if delay < PRECISE_BELOW {
            assert_eq!(l, Duration::ZERO, "short timers are precise");
        }
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

    #[kani::proof]
    fn leeway_bounds() {
        let delay = Duration::new(
            kani::any::<u64>() % (1 << 40),
            kani::any::<u32>() % 1_000_000_000,
        );
        checks::leeway_bounds(delay);
    }

    #[kani::proof]
    fn deadline_never_before_now() {
        let now = Instant::now();
        let d = Duration::new(kani::any(), kani::any::<u32>() % 1_000_000_000);
        assert!(deadline_after(now, d) >= now, "no past deadlines");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leeway_bounds() {
        for ms in [0, 1, 2, 15, 16, 100, 240, 241, 10_000] {
            checks::leeway_bounds(Duration::from_millis(ms));
        }
        assert_eq!(
            leeway(Duration::from_micros(999)),
            Duration::ZERO,
            "precise"
        );
        assert_eq!(leeway(Duration::from_secs(10)), MAX_LEEWAY, "capped");
    }

    /// `Duration::MAX` must not panic and must not elapse.
    #[test]
    fn sleep_duration_max_is_never() {
        let s = sleep(Duration::MAX);
        assert!(!s.is_elapsed(), "never elapses");
        assert!(
            s.deadline() > Instant::now() + Duration::from_hours(24 * 365),
            "far future"
        );
        assert!(
            timeout(Duration::MAX, async { 5 }).delay.timer.is_none(),
            "lazy timer"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn reset_rearms_in_place() {
        crate::run(async {
            let mut s = sleep(Duration::from_secs(60));
            let mut s = Pin::new(&mut s);
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(s.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "armed"
            );
            s.reset(Instant::now() + Duration::from_millis(5));
            s.await;
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn timeout_ready_future_arms_nothing() {
        assert_eq!(
            crate::run(timeout(Duration::from_secs(1), async { 3 })),
            Ok(3)
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn never_wakes_early() {
        crate::run(async {
            for ms in [0, 1, 2, 5, 16, 20] {
                let d = Duration::from_millis(ms);
                let start = Instant::now();
                sleep(d).await;
                assert!(start.elapsed() >= d, "{ms} ms sleep woke early");
            }
        });
    }
}
