//! System under test (Windows): the naive OS-pool executor: async-task runnables
//! submitted to the Windows Thread Pool (`windows-threading`, one `TrySubmitThreadpoolCallback`
//! per wake), which also runs blocking work; timers from async-io.

#[cfg(windows)]
mod wtp {
    use std::future::Future;
    use std::time::Duration;

    use async_task::{Runnable, Task};
    use bench::runtime::Exec;

    pub(crate) struct Wtp;

    fn schedule(r: Runnable) {
        windows_threading::submit(move || {
            r.run();
        });
    }

    impl Exec for Wtp {
        type Join<T: Send + 'static> = Task<T>;

        fn spawn<F>(f: F) -> Self::Join<F::Output>
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static,
        {
            let (runnable, task) = async_task::spawn(f, schedule);
            runnable.schedule();
            task
        }

        fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            Self::spawn(async move { f() })
        }

        async fn sleep(d: Duration) {
            async_io::Timer::after(d).await;
        }

        fn block_on<F: Future>(&self, f: F) -> F::Output {
            futures_lite::future::block_on(f)
        }
    }
}

fn main() {
    let scenario = bench::Args::parse().scenario;
    #[cfg(windows)]
    bench::runtime::run(&scenario, || wtp::Wtp);
    #[cfg(not(windows))]
    bench::unsupported(&scenario);
}
