//! OS-native async runtime.
//!
//! # Entry
//!
//! ```
//! assert_eq!(rt::run(async { 1 + 1 }), 2);
//! ```
//!
//! # Panics
//!
//! With unwinding enabled, awaiting a [`JoinHandle`] resumes the task's
//! panic: its poll's, else one its future's destructor raised. An OS
//! callback contains a waker panic and continues other wakes.
//! The workspace release profile uses `panic = "abort"`.
//!
//! # Backends
//!
//! | OS | Scheduler | I/O + timer alarm |
//! |----|-----------|-------------------|
//! | Apple (macOS/iOS/...) | GCD (`dispatch2`) | dispatch sources |
//! | Windows | Thread Pool | `ProcessSocketNotifications` / TP timer + high-res wait |
//! | Linux, Android | lazy pool (shared injector) | epoll + timerfd |
//!
//! Core, on every OS: a worker-turn LIFO slot (a task woken or spawned from a
//! worker of its runtime runs next on that thread, without an OS queue round
//! trip) and one timer driver per [`qos::Qos`] class (ordered sleeps, one OS
//! alarm armed for the earliest deadline).
//!
//! The blocking entry point ([`run`]) parks with `std::thread` (futex /
//! `WaitOnAddress` / ulock under the hood).
//!
//! Free functions ([`spawn`], [`spawn_blocking`]) target the current
//! runtime: the running task's, or the one driving [`Runtime::block_on`]
//! on this thread, or else one process-wide default runtime whose workers
//! start on demand. [`run`] enters no runtime: it only parks the calling
//! thread, so spawns from its future follow the same rule.
//!
//! Use [`qos`] for scheduling intent.

mod io;
mod platform;
mod queue;
mod runtime;
pub mod sync;
mod task;
mod time;

pub use io::{Interest, OwnedIo, ReadyEvent, Registration};
/// Windows-only API.
#[cfg(windows)]
pub mod windows {
    pub use crate::platform::windows::HandleWait;
}
pub use runtime::{Builder, Runtime};
pub use task::JoinHandle;
pub use time::{Elapsed, Sleep, Timeout, sleep, sleep_until, timeout};

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

/// Drive `future` to completion on the current thread (parks while pending).
pub fn run<F: Future>(future: F) -> F::Output {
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

/// Spawn onto the current runtime (see crate docs).
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime::with_current(|h| h.spawn(future))
}

/// Run blocking `f` on the current runtime's blocking pool.
pub fn spawn_blocking<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    runtime::with_current(|h| h.spawn_blocking(f))
}

/// Run the body of an OS callback (an `extern "system"` completion
/// routine, a C library hook) that may wake tasks: a panic stops here
/// instead of unwinding into the OS, and the tasks it wakes are queued in
/// batches when it returns instead of one lock per wake. `None` if `f`
/// panicked: the callback then answers the OS with its failure value.
pub fn os_callback<R>(f: impl FnOnce() -> R) -> Option<R> {
    runtime::batch_wakes(|| task::contain(f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn spawn_blocking_join() {
        run(async {
            assert_eq!(spawn_blocking(|| 9).await, 9);
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn spawn_panic_resumes_in_joiner() {
        let r = std::panic::catch_unwind(|| run(spawn(async { panic!("task") })));
        assert!(r.is_err(), "panic resumed");
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn many_spawns_complete() {
        let rt = Builder::new()
            .worker_ceiling(std::num::NonZeroUsize::MIN.saturating_add(1))
            .build();
        let sum = rt.block_on(async {
            let hs: Vec<_> = (0..1000u64).map(|i| spawn(async move { i })).collect();
            let mut sum = 0;
            for h in hs {
                sum += h.await;
            }
            sum
        });
        assert_eq!(sum, 999 * 1000 / 2, "all tasks ran");
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn runtime_drop_shuts_down() {
        let rt = Runtime::new();
        assert_eq!(rt.block_on(rt.spawn(async { 1 })), 1);
        drop(rt);
    }

    /// A future pending on its first poll is polled again only once woken.
    #[test]
    #[cfg_attr(miri, ignore = "sleeps")]
    fn run_polls_again_only_when_woken() {
        let mut polls = 0;
        run(std::future::poll_fn(|cx| {
            polls += 1;
            if polls > 1 {
                return Poll::Ready(());
            }
            let waker = cx.waker().clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                waker.wake();
            });
            Poll::Pending
        }));
        assert_eq!(polls, 2, "one poll per wake");
    }

    #[test]
    fn os_callback_contains_panics() {
        assert_eq!(os_callback(|| 7), Some(7), "ran");
        assert_eq!(
            os_callback(|| -> u8 { panic!("callback") }),
            None,
            "contained"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn timeout_unbounded() {
        assert_eq!(run(timeout(None, async { 3 })), Ok(3));
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn timeout_elapsed() {
        assert!(
            run(timeout(Duration::from_millis(1), async {
                sleep(Duration::from_secs(10)).await;
            }))
            .is_err(),
            "timed out"
        );
    }
}
