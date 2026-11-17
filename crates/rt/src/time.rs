//! Timers — portable façade over OS timer sources.
//!
//! The stored [`Instant`] is the single source of truth for "has the deadline
//! passed?"; the OS timer is only the nudge. The OS timer is armed on first
//! poll, re-armed in place by [`Sleep::reset`], and cancelled on drop.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::platform;

/// ~30 years: stands in for "never" when `now + duration` overflows.
const FAR_FUTURE: Duration = Duration::from_secs(86_400 * 365 * 30);

fn deadline_after(duration: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(duration)
        .or_else(|| now.checked_add(FAR_FUTURE))
        .unwrap_or(now)
}

/// Wait for `duration`. Overflowing durations (e.g. `Duration::MAX`) never elapse in practice.
pub fn sleep(duration: Duration) -> Sleep {
    sleep_until(deadline_after(duration))
}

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
    timer: Option<platform::Timer>,
}

impl Sleep {
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn is_elapsed(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Move the deadline, re-arming the existing OS timer in place.
    pub fn reset(&mut self, deadline: Instant) {
        self.deadline = deadline;
        if let Some(t) = &mut self.timer {
            t.reset(deadline.saturating_duration_since(Instant::now()));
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
        this.timer
            .get_or_insert_with(|| platform::Timer::new(this.deadline - now))
            .register(cx.waker());
        // Re-check: the timer may have fired before the waker was registered.
        if Instant::now() >= this.deadline {
            this.timer = None;
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl std::fmt::Display for Elapsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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

#[must_use = "futures do nothing unless you `.await` or poll them"]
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug 16: `Duration::MAX` must not panic and must not elapse.
    #[test]
    fn sleep_duration_max_is_never() {
        let s = sleep(Duration::MAX);
        assert!(!s.is_elapsed());
        assert!(s.deadline() > Instant::now() + Duration::from_secs(86_400 * 365));
        assert!(timeout(Duration::MAX, async { 5 }).delay.timer.is_none());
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
                    .is_pending()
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
}
