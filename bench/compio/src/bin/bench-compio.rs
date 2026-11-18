//! System under test: compio (completion-based: IOCP / `io_uring`; thread-per-core, so one
//! runtime on the driving thread; `spawn_blocking` uses its thread pool).

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bench::Local;
use bench::runtime::{Exec, run};

struct Compio(compio::runtime::Runtime);

/// `JoinHandle` with panics propagated, like `rt::JoinHandle`.
struct Join<T>(compio::runtime::JoinHandle<T>);

impl<T> Future for Join<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|r| r.expect("compio task failed"))
    }
}

impl Exec for Compio {
    type Join<T: Send + 'static> = Join<T>;

    fn spawn<F>(f: F) -> Self::Join<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        Join(compio::runtime::spawn(f))
    }

    fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        Join(compio::runtime::spawn_blocking(f))
    }

    fn sleep(d: Duration) -> impl Future<Output = ()> + Send {
        Local(compio::time::sleep(d))
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.0.block_on(f)
    }
}

fn main() {
    run(&bench::Args::parse().scenario, || {
        Compio(compio::runtime::Runtime::new().expect("compio runtime"))
    });
}
