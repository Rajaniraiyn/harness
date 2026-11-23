//! Linux / Android: a tokio multi-thread runtime claims rt's epoll set and drives it through
//! `AsyncFd` (the pattern of `examples/tokio_asyncfd.rs`), and tasks on that runtime use
//! `rt::sleep`, `rt::Ready` and `rt::work`. One test: a process's set is claimed once.

#![cfg(any(target_os = "linux", target_os = "android"))]

use std::{
    future::poll_fn,
    io::{self, Read, Write},
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    io::{Interest, unix::AsyncFd},
    time::timeout,
};

/// Small on purpose: hundreds of due timers take several dispatches, so the re-arm path
/// (dispatch again, do not clear readiness) runs.
const BUDGET: NonZeroU32 = NonZeroU32::new(8).expect("8 is not zero");
const LIMIT: Duration = Duration::from_secs(30);

async fn drive(driver: &'static rt::epoll::Driver, dispatches: Arc<AtomicU32>) -> io::Result<()> {
    // SAFETY: the epoll fd belongs to a `&'static Driver`: it is never closed, so it
    // outlives the `AsyncFd` and its registration.
    let fd = unsafe { AsyncFd::register_with_interest(driver.fd(), Interest::READABLE)? };
    loop {
        let mut readiness = fd.readable().await?;
        dispatches.fetch_add(1, Ordering::Relaxed);
        if driver.dispatch(BUDGET) < BUDGET.get() {
            readiness.clear_ready();
        } else {
            tokio::task::yield_now().await;
        }
    }
}

#[test]
fn tokio_drives_the_epoll_set_through_asyncfd() {
    let driver = rt::epoll::claim().expect("the first claim drives the set");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let dispatches = Arc::new(AtomicU32::new(0));
    let looped = Arc::clone(&dispatches);
    runtime
        .block_on(async move {
            // Built inside the runtime: a timeout needs its timer driver.
            timeout(LIMIT, async move {
                tokio::spawn(drive(driver, looped));

                // Sleeps, never early; far more due at once than one dispatch's budget.
                let start = Instant::now();
                let sleepers: Vec<_> = (0..300)
                    .map(|i| {
                        tokio::spawn(async move {
                            let delay = Duration::from_millis(20 + i % 7);
                            let began = Instant::now();
                            rt::sleep(delay).await;
                            assert!(
                                began.elapsed() >= delay,
                                "a sleep must never complete early"
                            );
                        })
                    })
                    .collect();

                // A pipe wait wakes after the timers did, then again after a second write.
                let (reader, mut writer) = io::pipe().expect("pipe");
                let reading = tokio::spawn(async move {
                    let mut ready = rt::Ready::new(reader, rt::Interest::Read, rt::Qos::Default)?;
                    let mut got = Vec::new();
                    while got.len() < 2 {
                        poll_fn(|cx| ready.poll_ready(cx)).await?;
                        let mut byte = [0];
                        let mut reader = ready.get();
                        reader.read_exact(&mut byte)?;
                        got.push(byte[0]);
                    }
                    io::Result::Ok(got)
                });
                let writing = tokio::spawn(async move {
                    for byte in *b"ab" {
                        rt::sleep(Duration::from_millis(60)).await;
                        writer.write_all(&[byte])?;
                    }
                    io::Result::Ok(())
                });

                // Work, concurrently: results come back through the OS pool's wake.
                let jobs: Vec<_> = (0..16u32)
                    .map(|i| {
                        tokio::spawn(async move {
                            rt::work(rt::Qos::Background, move || i * 2)
                                .expect("submit")
                                .await
                        })
                    })
                    .collect();

                for sleeper in sleepers {
                    sleeper.await.expect("sleeper");
                }
                writing.await.expect("writer task").expect("write");
                assert_eq!(reading.await.expect("reader task").expect("read"), b"ab");
                for (i, job) in jobs.into_iter().enumerate() {
                    assert_eq!(job.await.expect("job"), i as u32 * 2);
                }
                assert!(start.elapsed() >= Duration::from_millis(120));
            })
            .await
        })
        .expect("every task finished in time: a lost wake would hang here");
    assert!(
        dispatches.load(Ordering::Relaxed) > 0,
        "the AsyncFd task did the dispatching"
    );
}
