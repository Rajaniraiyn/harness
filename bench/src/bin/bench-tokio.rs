//! System under test: tokio, multi-thread (default) or `current_thread` (arg `ct`).

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bench::runtime::{Exec, run};

struct Tokio(tokio::runtime::Runtime);

/// `JoinHandle` with panics propagated, like `rt::JoinHandle`.
struct Join<T>(tokio::task::JoinHandle<T>);

impl<T> Future for Join<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|r| r.expect("tokio task failed"))
    }
}

impl Exec for Tokio {
    type Join<T: Send + 'static> = Join<T>;

    fn spawn<F>(f: F) -> Self::Join<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        Join(tokio::spawn(f))
    }

    fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        Join(tokio::task::spawn_blocking(f))
    }

    fn sleep(d: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(d)
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.0.block_on(f)
    }
}

fn main() {
    let args = bench::Args::parse();
    let mut b = if args.flavor == "ct" {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    run(&args.scenario, || {
        Tokio(b.enable_time().build().expect("tokio runtime"))
    });
}
