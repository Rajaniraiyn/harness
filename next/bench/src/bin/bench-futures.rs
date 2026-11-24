//! System under test: futures-executor's `ThreadPool` (one thread per core), with
//! futures-timer for sleeps and the `blocking` crate's pool for `spawn_blocking`.

use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use bench::runtime::{Exec, run};
use futures_executor::ThreadPool;
use futures_util::future::RemoteHandle;
use futures_util::task::SpawnExt;

static POOL: LazyLock<ThreadPool> = LazyLock::new(|| ThreadPool::new().expect("thread pool"));

struct Futures;

impl Exec for Futures {
    type Join<T: Send + 'static> = RemoteHandle<T>;

    fn spawn<F>(f: F) -> Self::Join<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        POOL.spawn_with_handle(f).expect("spawn")
    }

    fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        Self::spawn(blocking::unblock(f))
    }

    fn sleep(d: Duration) -> impl Future<Output = ()> + Send {
        futures_timer::Delay::new(d)
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        futures_executor::block_on(f)
    }
}

fn main() {
    run(&bench::Args::parse().scenario, || {
        LazyLock::force(&POOL);
        Futures
    });
}
