//! Embedding rt in a tokio multi-thread runtime (Linux / Android): the runtime claims rt's
//! epoll set, one task wraps the set's fd in `AsyncFd` and dispatches rt's callbacks
//! when it is readable, and every other task uses rt's primitives as if rt were not there:
//! `rt::sleep`, `rt::Ready` on a pipe, `rt::work`. Their wakers are tokio's; rt calls them
//! straight from `dispatch` or from the OS pool.
//!
//! Run with `cargo run --example tokio_asyncfd`. On other targets this is an empty `main`:
//! there the OS calls rt back itself and nothing needs embedding.

#[cfg(any(target_os = "linux", target_os = "android"))]
mod embedded {
    use std::{
        future::poll_fn,
        io::{self, Read, Write},
        num::NonZeroU32,
        time::{Duration, Instant},
    };

    use tokio::io::{Interest, unix::AsyncFd};

    /// How many callbacks one `dispatch` runs before the driver task yields to the others.
    const BUDGET: NonZeroU32 = NonZeroU32::new(64).expect("64 is not zero");

    /// Dispatches rt's callbacks whenever its epoll fd is readable, for the runtime's life.
    async fn drive(driver: &'static rt::epoll::Driver) -> io::Result<()> {
        // SAFETY: the epoll fd belongs to a `&'static Driver`: it is never closed, so it
        // outlives the `AsyncFd` and its registration.
        let fd = unsafe { AsyncFd::register_with_interest(driver.fd(), Interest::READABLE)? };
        loop {
            let mut readiness = fd.readable().await?;
            if driver.dispatch(BUDGET) < BUDGET.get() {
                // Drained: only now may readiness clear. `AsyncFd` is edge-triggered, so
                // clearing while events stay ready would never wake this task again. (An
                // event arriving between the last look and this call re-arms the
                // readiness itself: tokio keeps it when the tick changed.)
                readiness.clear_ready();
            } else {
                // The budget ran out with events possibly left: give the other tasks a
                // turn, then dispatch again without waiting for a new edge.
                tokio::task::yield_now().await;
            }
        }
    }

    /// Runs the demonstration and returns what its tasks produced.
    fn demonstrate() -> io::Result<(u8, u32, Duration)> {
        // Claim before creating any rt object: without a driver they fail fast.
        let driver = rt::epoll::claim().expect("nobody else drives the set in this process");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            tokio::spawn(drive(driver));
            let start = Instant::now();

            // Timers: wake tokio tasks from the epoll dispatch.
            let sleepers: Vec<_> = (1..=3)
                .map(|i| {
                    tokio::spawn(async move {
                        rt::sleep(Duration::from_millis(30 * i)).await;
                    })
                })
                .collect();

            // Readiness: a pipe becomes readable after a timer fired in another task.
            let (reader, mut writer) = io::pipe()?;
            let echo = tokio::spawn(async move {
                let mut ready = rt::Ready::new(reader, rt::Interest::Read, rt::Qos::Default)?;
                poll_fn(|cx| ready.poll_ready(cx)).await?;
                let mut byte = [0];
                let mut reader = ready.get();
                reader.read_exact(&mut byte)?;
                io::Result::Ok(byte[0])
            });
            tokio::spawn(async move {
                rt::sleep(Duration::from_millis(50)).await;
                writer.write_all(b"!")
            })
            .await??;

            // Work: a blocking job on rt's pool, awaited from a tokio task.
            let job = rt::work(rt::Qos::Utility, || (1..=100u32).sum::<u32>())?;
            let sum = tokio::spawn(job).await?;

            for sleeper in sleepers {
                sleeper.await?;
            }
            Ok((echo.await??, sum, start.elapsed()))
        })
    }

    #[expect(clippy::print_stdout, reason = "an example reports what it did")]
    pub(super) fn run() {
        let (echoed, sum, took) = demonstrate().expect("the demonstration ran");
        assert_eq!(echoed, b'!', "the pipe's byte came back through Ready");
        assert_eq!(sum, 5050, "the work job's result came back");
        assert!(took >= Duration::from_millis(90), "a sleep was early");
        println!("rt on tokio: sleeps, a pipe wait and a work job ran in {took:?}");
    }
}

fn main() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    embedded::run();
}
