//! Async runtime on the OS scheduler, plus a deterministic simulation
//! backend (cargo feature `sim`).
//!
//! ```
//! assert_eq!(rt::run(async { 1 + 1 }), 2);
//! ```
//!
//! # Backends
//!
//! | OS | Scheduler | I/O readiness | Timer alarm |
//! |----|-----------|---------------|-------------|
//! | Linux, Android | lazy thread pool | epoll (`rt-epoll` thread) | timerfd per class |
//! | Apple | GCD global queues | dispatch read/write sources | dispatch timer source per class |
//! | Windows | Thread Pool (private pools) | `ProcessSocketNotifications` + IOCP | TP timer + high-res waitable timer |
//!
//! Core, on every OS: one allocation per task (state word, waker, queue
//! entry and join target in one), a worker-turn LIFO slot (a task woken or
//! spawned from a worker of its runtime runs next on that thread), wake
//! batches in OS callbacks, and one timer driver per [`qos::Qos`] class
//! (ordered sleeps, one OS alarm armed for the earliest latest-acceptable
//! instant, class-dependent leeway).
//!
//! Free functions ([`spawn`], [`spawn_blocking`]) target the current
//! runtime: the running task's, else the one driving [`Runtime::block_on`]
//! on this thread, else one process-wide default runtime whose workers start
//! on demand. [`run`] enters no runtime: it only parks the calling thread.
//!
//! Time comes from [`now`] ([`Instant`]: nanoseconds since the runtime's
//! origin), entropy from [`random_u64`]. Inside
//! [`sim::Sim::block_on`](crate::sim) (feature `sim`) [`now`], [`sleep`],
//! [`timeout`], [`spawn`], [`spawn_blocking`] and [`random_u64`] go to the
//! simulator instead; without the feature there is no dispatch at all.
//!
//! # Panics
//!
//! With unwinding enabled, awaiting a [`JoinHandle`] resumes the task's
//! panic. An OS callback contains a waker panic and continues other wakes.
//! The workspace release profile uses `panic = "abort"`.

mod clock;
mod io;
mod loom;
mod platform;
mod queue;
mod runtime;
#[cfg(feature = "sim")]
pub mod sim;
pub mod sync;
mod task;
mod time;
mod waker;

pub use clock::{Instant, now, random_u64};
pub use io::{Interest, OwnedIo, ReadyEvent, Registration};
pub use runtime::{Builder, Runtime};
pub use task::JoinHandle;
pub use time::{Elapsed, Sleep, Timeout, sleep, sleep_until, timeout};

/// Windows-only API.
#[cfg(windows)]
pub mod windows {
    pub use crate::platform::windows::HandleWait;
}

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

/// Drive `future` to completion on the current thread (parks while pending).
///
/// # Panics
/// Inside a simulation ([`sim::Sim::block_on`](crate::sim)): parking would
/// stall the simulated world; `.await` instead.
pub fn run<F: Future>(future: F) -> F::Output {
    #[cfg(feature = "sim")]
    sim::forbid_blocking("rt::run");
    park_on(future)
}

/// [`run`] without the simulation check (also behind [`Runtime::block_on`]).
pub(crate) fn park_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let notify = task::ThreadWaker::current();
    let waker = Waker::from(std::sync::Arc::clone(&notify));
    let mut cx = Context::from_waker(&waker);
    // Called from a task, this blocks a worker turn: the turn's LIFO slot is
    // not this future's to fill.
    task::off_turn(|| {
        loop {
            // A timeout dropped by this poll leaves the alarm armed until the
            // poll returns, so one re-armed by it costs nothing.
            if let Poll::Ready(out) = time::defer_disarm(|| future.as_mut().poll(&mut cx)) {
                return out;
            }
            notify.wait();
        }
    })
}

/// Spawn onto the current runtime (see the crate docs).
#[track_caller]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(feature = "sim")]
    if let Some(s) = sim::current() {
        return sim::spawn(&s, future, std::panic::Location::caller());
    }
    runtime::with_current(|h| h.spawn(future))
}

/// Run blocking `f` on the current runtime's blocking pool (inside a
/// simulation: as a task on the simulation thread).
#[track_caller]
pub fn spawn_blocking<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    #[cfg(feature = "sim")]
    if let Some(s) = sim::current() {
        return sim::spawn(&s, task::Blocking::new(f), std::panic::Location::caller());
    }
    runtime::with_current(|h| h.spawn_blocking(f))
}

/// Run the body of an OS callback (an `extern "system"` completion routine,
/// a C library hook) that may wake tasks: a panic stops here instead of
/// unwinding into the OS, and the tasks it wakes are queued in batches when
/// it returns instead of one lock per wake. `None` if `f` panicked: the
/// callback then answers the OS with its failure value. Inside a simulation
/// it just calls `f`.
pub fn os_callback<R>(f: impl FnOnce() -> R) -> Option<R> {
    #[cfg(feature = "sim")]
    if sim::current().is_some() {
        return Some(f());
    }
    runtime::batch_wakes(|| task::contain(f))
}

#[cfg(all(test, not(loom)))]
mod tests;
