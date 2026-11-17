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
//! [`block_on`] aliases [`run`]. Prefer [`run`] or [`main`].
//!
//! # Backends
//!
//! | OS | Scheduler | Park / I/O |
//! |----|-----------|------------|
//! | Apple (macOS/iOS/…) | GCD (`dispatch2`) | dispatch semaphore / sources |
//! | Windows | Thread Pool | WaitOnAddress / IOCP |
//! | Linux | thin steal | futex / epoll |
//! | Android | thin steal | ALooper |
//!
//! Scheduling intent: [`qos`]. HTTP stays in `net` (BYOR — drive with any executor).

#![forbid(unsafe_op_in_unsafe_fn)]

mod io;
mod park;
mod runtime;
mod task;
mod time;
mod util;

pub mod platform;

pub use io::{AsyncInterest, Interest, Ready, Registration};
pub use park::{Park, new_park};
pub use rt_macros::main;
pub use runtime::{Builder, Handle, Runtime};
pub use task::{JoinHandle, LocalSet};
pub use time::{Elapsed, Sleep, Timeout, sleep, sleep_until, timeout};

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll};

use task::ParkWaker;

/// Drive `future` to completion on the current thread.
///
/// Uses a concrete [`platform::OsPark`] (no `dyn` erasure) so the park path
/// stays monomorphized and MIRI-friendly on the safe surface.
#[inline]
pub fn run<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let park = Arc::new(platform::OsPark::new());
    let waker = ParkWaker::waker(Arc::clone(&park));
    let mut cx = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => park.park(),
        }
    }
}

/// Alias of [`run`].
#[inline]
pub fn block_on<F: Future>(future: F) -> F::Output {
    run(future)
}

/// Spawn onto the OS-native executor.
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    platform::spawn_os(future)
}

/// Long / blocking work on the OS pool family.
pub fn spawn_blocking<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    platform::spawn_blocking_os(f)
}

/// Spawn a `!Send` future onto the current [`LocalSet`].
///
/// # Panics
///
/// Outside [`LocalSet::block_on`] / [`LocalSet::enter`].
pub fn spawn_local<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    LocalSet::spawn_local(future)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn run_ready() {
        assert_eq!(run(async { 1 + 1 }), 2);
    }

    // GCD / TP / steal timers & workers — not modeled under MIRI.
    #[test]
    #[cfg_attr(miri, ignore = "OS dispatch / thread-pool FFI")]
    fn sleep_works() {
        run(async {
            sleep(Duration::from_millis(5)).await;
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS dispatch / thread-pool FFI")]
    fn spawn_join() {
        run(async {
            assert_eq!(spawn(async { 7 }).await, 7);
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS dispatch / thread-pool FFI")]
    fn spawn_blocking_join() {
        run(async {
            assert_eq!(spawn_blocking(|| 9).await, 9);
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS dispatch / thread-pool FFI")]
    fn timeout_elapsed() {
        assert!(
            run(timeout(Duration::from_millis(1), async {
                sleep(Duration::from_secs(10)).await;
            }))
            .is_err()
        );
    }
}
