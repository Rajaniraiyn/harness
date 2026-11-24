//! System under test (Linux): glommio (`io_uring`, thread-per-core), one `LocalExecutor` on
//! the driving thread with an unbound blocking pool of one thread per core.

#[cfg(target_os = "linux")]
mod imp {
    use std::future::Future;
    use std::time::Duration;

    use bench::Local;
    use bench::runtime::Exec;
    use glommio::{LocalExecutor, LocalExecutorBuilder, PoolPlacement};

    pub(crate) struct Glommio(LocalExecutor);

    impl Exec for Glommio {
        type Join<T: Send + 'static> = Local<glommio::Task<T>>;

        fn spawn<F>(f: F) -> Self::Join<F::Output>
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static,
        {
            Local(glommio::spawn_local(f))
        }

        fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            Self::spawn(Local(glommio::executor().spawn_blocking(f)))
        }

        fn sleep(d: Duration) -> impl Future<Output = ()> + Send {
            Local(glommio::timer::sleep(d))
        }

        fn block_on<F: Future>(&self, f: F) -> F::Output {
            self.0.run(f)
        }
    }

    pub(crate) fn make() -> Glommio {
        let ex = LocalExecutorBuilder::default()
            .blocking_thread_pool_placement(PoolPlacement::Unbound(bench::cores()))
            .make()
            .expect("glommio executor");
        Glommio(ex)
    }
}

fn main() {
    let scenario = bench::Args::parse().scenario;
    #[cfg(target_os = "linux")]
    bench::runtime::run(&scenario, imp::make);
    #[cfg(not(target_os = "linux"))]
    bench::unsupported(&scenario);
}
