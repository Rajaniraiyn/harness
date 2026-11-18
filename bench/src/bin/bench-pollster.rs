//! Floor: pollster's single-thread `block_on` with no scheduler. "Spawn" boxes the
//! future and polls it inline when awaited, so only `spawn` / `fanout` make sense.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bench::runtime::{Exec, run};

struct Pollster;

impl Exec for Pollster {
    type Join<T: Send + 'static> = Pin<Box<dyn Future<Output = T> + Send>>;

    fn spawn<F>(f: F) -> Self::Join<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        Box::pin(f)
    }

    fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        Box::pin(async move { f() })
    }

    async fn sleep(d: Duration) {
        std::thread::sleep(d);
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        pollster::block_on(f)
    }
}

fn main() {
    let scenario = bench::Args::parse().scenario;
    if !["noop", "spawn", "fanout"].contains(&scenario.as_str()) {
        bench::unsupported(&scenario);
    }
    run(&scenario, || Pollster);
}
