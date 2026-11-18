//! OS-native async runtime.
//!
//! # Entry
//!
//! ```
//! assert_eq!(rt::run(async { 1 + 1 }), 2);
//! ```
//!
//! ```ignore
//! #[rt::main]
//! async fn main() {
//!     rt::sleep(std::time::Duration::from_millis(1)).await;
//! }
//! ```
//!
//! Signature parts the entry cannot honor are compile errors, not dropped:
//!
//! ```compile_fail
//! #[rt::main]
//! async unsafe fn main() {}
//! ```
//!
//! ```compile_fail
//! #[rt::main]
//! async fn main<T>() {}
//! ```
//!
//! # Panics
//!
//! A task's panic resumes in whoever awaits its [`JoinHandle`]; a panicking
//! waker inside an OS callback is contained there (reported by the panic
//! hook; other wakes still run). Both need unwinding: built with
//! `panic = "abort"` (this workspace's release profile), any panic aborts.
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
//! Blocking entry points ([`run`], [`LocalSet::block_on`]) park with
//! `std::thread` (futex / `WaitOnAddress` / ulock under the hood).
//!
//! Free functions ([`spawn`], [`spawn_blocking`]) target the current
//! [`Handle`]: the runtime entered via [`Runtime::block_on`] /
//! [`Handle::enter`], the runtime of the running task, or else one
//! process-wide default runtime whose workers start on demand.
//!
//! Scheduling intent: [`qos`]. HTTP stays in `net` (BYOR — drive with any executor).

mod io;
mod platform;
// GCD queues its own work.
#[cfg(not(target_vendor = "apple"))]
mod queue;
mod runtime;
pub mod sync;
mod task;
mod time;

pub use io::{Interest, OwnedIo, Ready, ReadyEvent, Registration};
#[cfg(target_vendor = "apple")]
pub use platform::apple::{main_queue, run_on_main};
pub use rt_macros::main;
pub use runtime::{Builder, Handle, Runtime};
pub use task::{JoinHandle, LocalSet};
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
    loop {
        // A timeout dropped by this poll leaves the alarm armed until the
        // poll returns, so one re-armed by it costs nothing.
        if let Poll::Ready(out) = time::defer_disarm(|| future.as_mut().poll(&mut cx)) {
            return out;
        }
        notify.wait();
    }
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
/// batches when it returns instead of one lock per wake. Returns `false` if
/// `f` panicked.
pub fn os_callback(f: impl FnOnce()) -> bool {
    let mut ok = false;
    runtime::batch_wakes(|| {
        task::contain(|| {
            f();
            ok = true;
        });
    });
    ok
}

/// Spawn a `!Send` future onto the entered [`LocalSet`].
///
/// # Panics
///
/// Outside [`LocalSet::block_on`] / [`LocalSet::enter`].
pub fn spawn_local<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    task::spawn_local(future)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn run_ready() {
        assert_eq!(run(async { 1 + 1 }), 2);
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn sleep_works() {
        run(async {
            sleep(Duration::from_millis(5)).await;
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn spawn_join() {
        run(async {
            assert_eq!(spawn(async { 7 }).await, 7);
        });
    }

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
        let rt = Builder::new();
        #[cfg(not(target_vendor = "apple"))]
        let rt = rt.worker_ceiling(std::num::NonZeroUsize::MIN.saturating_add(1));
        let rt = rt.build();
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

    #[test]
    fn os_callback_contains_panics() {
        assert!(os_callback(|| {}), "ran");
        assert!(!os_callback(|| panic!("callback")), "contained");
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
