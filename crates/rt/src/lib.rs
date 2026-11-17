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
//! # Backends
//!
//! | OS | Scheduler | Park / I/O |
//! |----|-----------|------------|
//! | Apple (macOS/iOS/…) | GCD (`dispatch2`) | dispatch semaphore / sources |
//! | Windows | Thread Pool | WaitOnAddress / IOCP |
//! | Linux | lazy thread pool | futex / epoll + timerfd |
//! | Android | lazy thread pool | ALooper / epoll + timerfd |
//!
//! Free functions ([`spawn`], [`spawn_blocking`]) target the current
//! [`Handle`]: the runtime entered via [`Runtime::block_on`] /
//! [`Handle::enter`], the runtime of the running task, or else one
//! process-wide default runtime whose workers start on demand.
//!
//! Scheduling intent: [`qos`]. HTTP stays in `net` (BYOR — drive with any executor).

#![forbid(unsafe_op_in_unsafe_fn)]

mod io;
mod park;
mod platform;
mod runtime;
mod task;
mod time;
mod util;

pub use io::{Interest, RawIo, Ready, ReadyEvent, Registration};
pub use rt_macros::main;
pub use runtime::{Builder, Handle, Runtime};
pub use task::{JoinHandle, LocalSet};
pub use time::{Elapsed, Sleep, Timeout, sleep, sleep_until, timeout};

/// Per-OS extension point: builder knobs and OS-specific helpers.
pub mod os {
    /// OS-specific [`Builder`](crate::Builder) options, set via [`Builder::os`](crate::Builder::os).
    pub use crate::platform::PlatformBuilder as OsBuilder;

    #[cfg(target_vendor = "apple")]
    pub use crate::platform::{main_queue, run_on_main};
}

use std::future::Future;
use std::task::{Context, Poll};

use park::{Park, ParkWaker};

/// Drive `future` to completion on the current thread.
pub fn run<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let (park, waker) = ParkWaker::new(platform::OsPark::new());
    let mut cx = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => park.0.park(),
        }
    }
}

#[doc(hidden)]
#[inline]
pub fn block_on<F: Future>(future: F) -> F::Output {
    run(future)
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
        assert!(r.is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn many_spawns_complete() {
        let rt = Builder::new()
            .worker_ceiling(std::num::NonZeroUsize::new(2).unwrap())
            .build();
        let sum = rt.block_on(async {
            let hs: Vec<_> = (0..1000u64).map(|i| spawn(async move { i })).collect();
            let mut sum = 0;
            for h in hs {
                sum += h.await;
            }
            sum
        });
        assert_eq!(sum, 999 * 1000 / 2);
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn runtime_drop_shuts_down() {
        let rt = Runtime::new();
        assert_eq!(rt.block_on(rt.spawn(async { 1 })), 1);
        drop(rt);
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn timeout_elapsed() {
        assert!(
            run(timeout(Duration::from_millis(1), async {
                sleep(Duration::from_secs(10)).await;
            }))
            .is_err()
        );
    }
}
