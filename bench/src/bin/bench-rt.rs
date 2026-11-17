//! System under test: `rt` (OS-native scheduler). Adapter only; scenarios live in `bench::runtime`.

use std::future::Future;
use std::time::Duration;

use bench::runtime::{Exec, run};

struct Rt(rt::Runtime);

impl Exec for Rt {
    type Join<T: Send + 'static> = rt::JoinHandle<T>;

    fn spawn<F>(f: F) -> Self::Join<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        rt::spawn(f)
    }

    fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        rt::spawn_blocking(f)
    }

    fn sleep(d: Duration) -> impl Future<Output = ()> + Send {
        rt::sleep(d)
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.0.block_on(f)
    }
}

fn main() {
    let args = bench::Args::parse();
    run(&args.scenario, || Rt(rt::Runtime::new()));
}
