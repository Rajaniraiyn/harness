//! System under test: smol's `Executor` run by one std thread per core (smol's
//! multi-thread pattern), `Timer`, and `unblock`. Flavor `ae` = async-executor alone:
//! workers park on the thread instead of in the async-io reactor (timers then run on
//! async-io's fallback thread).

use std::future::Future;
use std::time::Duration;

use bench::runtime::{Exec, run};
use smol::{Executor, Task, future};

static EX: Executor<'static> = Executor::new();

struct Smol {
    reactor: bool,
}

impl Exec for Smol {
    type Join<T: Send + 'static> = Task<T>;

    fn spawn<F>(f: F) -> Self::Join<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        EX.spawn(f)
    }

    fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        smol::unblock(f)
    }

    async fn sleep(d: Duration) {
        smol::Timer::after(d).await;
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        if self.reactor {
            smol::block_on(f)
        } else {
            future::block_on(f)
        }
    }
}

fn main() {
    let args = bench::Args::parse();
    let reactor = args.flavor != "ae";
    run(&args.scenario, || {
        for _ in 0..bench::cores() {
            std::thread::spawn(move || {
                let work = EX.run(future::pending::<()>());
                if reactor {
                    smol::block_on(work);
                } else {
                    future::block_on(work);
                }
            });
        }
        Smol { reactor }
    });
}
