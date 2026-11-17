//! Timers — portable façade over OS timer sources.
//!
//! [`Sleep`] is readiness-driven by the OS timer; the stored [`Instant`] is the
//! single source of truth for “has the deadline passed?” (timer wake is the
//! nudge). Pin projection for [`Timeout`] is centralized so unsafe stays in one
//! audited place.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::platform;

pub fn sleep(duration: Duration) -> Sleep {
    let deadline = Instant::now() + duration;
    Sleep {
        deadline,
        inner: platform::Timer::new(duration),
    }
}

pub fn sleep_until(deadline: Instant) -> Sleep {
    let duration = deadline.saturating_duration_since(Instant::now());
    Sleep {
        deadline,
        inner: platform::Timer::new(duration),
    }
}

pub struct Sleep {
    deadline: Instant,
    inner: platform::Timer,
}

impl Sleep {
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn reset(&mut self, deadline: Instant) {
        self.deadline = deadline;
        self.inner = platform::Timer::new(deadline.saturating_duration_since(Instant::now()));
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if Instant::now() >= this.deadline {
            return Poll::Ready(());
        }
        this.inner.register(cx.waker());
        // Re-check after register: timer may have fired between the load and wake registration.
        if Instant::now() >= this.deadline {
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
    /// Structural pin projection — fields are never moved out while pinned.
    #[inline]
    #[allow(clippy::multiple_unsafe_ops_per_block)] // one pin-projection transaction
    fn project(self: Pin<&mut Self>) -> (Pin<&mut F>, Pin<&mut Sleep>) {
        // SAFETY: `future` and `delay` are structurally pinned; we never
        // `mem::replace` / move them out of a `Pin<&mut Timeout>`.
        unsafe {
            let this = self.get_unchecked_mut();
            (
                Pin::new_unchecked(&mut this.future),
                Pin::new_unchecked(&mut this.delay),
            )
        }
    }
}

impl<F: Future> Future for Timeout<F> {
    type Output = Result<F::Output, Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (fut, delay) = self.project();
        if let Poll::Ready(v) = fut.poll(cx) {
            return Poll::Ready(Ok(v));
        }
        match delay.poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(Elapsed)),
            Poll::Pending => Poll::Pending,
        }
    }
}
