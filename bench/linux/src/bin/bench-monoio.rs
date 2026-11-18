//! System under test (Linux): monoio (`io_uring` with epoll fallback, thread-per-core), one
//! runtime on the driving thread; `spawn_blocking` on an attached pool of one thread per core.

#[cfg(target_os = "linux")]
mod imp {
    use std::cell::RefCell;
    use std::future::Future;
    use std::time::Duration;

    use bench::Local;
    use bench::runtime::Exec;
    use monoio::time::TimeDriver;
    use monoio::{FusionDriver, FusionRuntime, RuntimeBuilder};

    type Rt = FusionRuntime<TimeDriver<monoio::IoUringDriver>, TimeDriver<monoio::LegacyDriver>>;

    pub(crate) struct Monoio(RefCell<Rt>);

    impl Exec for Monoio {
        type Join<T: Send + 'static> = Local<monoio::task::JoinHandle<T>>;

        fn spawn<F>(f: F) -> Self::Join<F::Output>
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static,
        {
            Local(monoio::spawn(f))
        }

        fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            Self::spawn(async move {
                Local(monoio::spawn_blocking(f))
                    .await
                    .expect("blocking task failed")
            })
        }

        fn sleep(d: Duration) -> impl Future<Output = ()> + Send {
            Local(monoio::time::sleep(d))
        }

        fn block_on<F: Future>(&self, f: F) -> F::Output {
            self.0.borrow_mut().block_on(f)
        }
    }

    pub(crate) fn make() -> Monoio {
        let pool = monoio::blocking::DefaultThreadPool::new(bench::cores());
        let rt = RuntimeBuilder::<FusionDriver>::new()
            .enable_timer()
            .attach_thread_pool(Box::new(pool))
            .build()
            .expect("monoio runtime");
        Monoio(RefCell::new(rt))
    }
}

fn main() {
    let scenario = bench::Args::parse().scenario;
    #[cfg(target_os = "linux")]
    bench::runtime::run(&scenario, imp::make);
    #[cfg(not(target_os = "linux"))]
    bench::unsupported(&scenario);
}
