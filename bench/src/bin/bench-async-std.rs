//! System under test: async-std (deprecated since 2025-03 in favor of smol; still builds).

use std::future::Future;
use std::time::Duration;

use bench::runtime::{Exec, run};

struct AsyncStd;

impl Exec for AsyncStd {
    type Join<T: Send + 'static> = async_std::task::JoinHandle<T>;

    fn spawn<F>(f: F) -> Self::Join<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        async_std::task::spawn(f)
    }

    fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        async_std::task::spawn_blocking(f)
    }

    fn sleep(d: Duration) -> impl Future<Output = ()> + Send {
        async_std::task::sleep(d)
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        async_std::task::block_on(f)
    }
}

fn main() {
    run(&bench::Args::parse().scenario, || AsyncStd);
}
