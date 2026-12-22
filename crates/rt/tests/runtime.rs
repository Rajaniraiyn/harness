//! The real runtime end to end (Linux backend here; the same tests run on
//! every OS): ceilings, nesting, shutdown, abort, timers, and a bounded
//! stress run.
#![expect(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns panic on failure"
)]

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use rt::{Builder, Runtime, os_callback, run, sleep, spawn, spawn_blocking, timeout};

fn n(x: usize) -> NonZeroUsize {
    NonZeroUsize::new(x).unwrap()
}

#[test]
fn spawn_join_many() {
    let n = if cfg!(miri) { 200 } else { 2000 };
    let rt = Runtime::new();
    let total: u64 = rt.block_on(async {
        let hs: Vec<_> = (0..n).map(|i| rt::spawn(async move { i * 2 })).collect();
        let mut s = 0;
        for h in hs {
            s += h.await;
        }
        s
    });
    assert_eq!(total, (n - 1) * n, "all joined");
}

#[test]
#[cfg_attr(miri, ignore = "the default runtime outlives the test")]
fn spawn_blocking_join() {
    run(async {
        assert_eq!(spawn_blocking(|| 9).await, 9, "output");
    });
}

#[test]
#[cfg_attr(miri, ignore = "the default runtime outlives the test")]
fn spawn_panic_resumes_in_joiner() {
    let r =
        std::panic::catch_unwind(|| run(spawn(async { panic!("task (expected by this test)") })));
    assert!(r.is_err(), "panic resumed");
}

#[test]
fn many_spawns_complete() {
    let tasks = if cfg!(miri) { 100u64 } else { 1000 };
    let rt = Builder::new().worker_ceiling(n(2)).build();
    let sum = rt.block_on(async {
        let hs: Vec<_> = (0..tasks).map(|i| spawn(async move { i })).collect();
        let mut sum = 0;
        for h in hs {
            sum += h.await;
        }
        sum
    });
    assert_eq!(sum, (tasks - 1) * tasks / 2, "all tasks ran");
}

#[test]
fn runtime_drop_shuts_down() {
    let rt = Runtime::new();
    assert_eq!(rt.block_on(rt.spawn(async { 1 })), 1, "ran");
    drop(rt);
}

/// A future pending on its first poll is polled again only once woken.
#[test]
fn run_polls_again_only_when_woken() {
    let mut polls = 0;
    run(std::future::poll_fn(|cx| {
        polls += 1;
        if polls > 1 {
            return Poll::Ready(());
        }
        let waker = cx.waker().clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            waker.wake();
        });
        Poll::Pending
    }));
    assert_eq!(polls, 2, "one poll per wake");
}

#[test]
fn os_callback_contains_panics() {
    assert_eq!(os_callback(|| 7), Some(7), "ran");
    assert_eq!(
        os_callback(|| -> u8 { panic!("callback (expected by this test)") }),
        None,
        "contained"
    );
}

#[test]
fn timeout_unbounded() {
    assert_eq!(run(timeout(None, async { 3 })), Ok(3), "no bound");
}

#[test]
#[cfg_attr(miri, ignore = "OS timers")]
fn timeout_elapsed() {
    let r = run(timeout(Duration::from_millis(1), async {
        sleep(Duration::from_secs(10)).await;
    }));
    assert!(r.is_err(), "timed out");
}

#[test]
#[cfg_attr(miri, ignore = "OS timers")]
fn now_moves_with_sleep() {
    let t = rt::now();
    run(sleep(Duration::from_millis(2)));
    assert!(
        rt::now().saturating_duration_since(t) >= Duration::from_millis(2),
        "clock advanced"
    );
}

/// A task blocking on its own child at a worker ceiling of one does not
/// deadlock: the blocked worker lends a stand-in.
#[test]
fn nested_block_on_at_ceiling_one() {
    let rt = Arc::new(Builder::new().worker_ceiling(n(1)).build());
    let inner = Arc::clone(&rt);
    let v = rt.block_on(rt.spawn(async move {
        let child = rt::spawn(async { 41 });
        inner.block_on(child) + 1
    }));
    assert_eq!(v, 42, "the child ran while its parent blocked");
}

#[test]
fn worker_ceiling_applies() {
    let rt = Builder::new().worker_ceiling(n(2)).build();
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    rt.block_on(async {
        let hs: Vec<_> = (0..16)
            .map(|_| {
                let (r, p) = (Arc::clone(&running), Arc::clone(&peak));
                rt::spawn(async move {
                    let now = r.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5)); // occupy the worker
                    r.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in hs {
            h.await;
        }
    });
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "peak {} > ceiling",
        peak.load(Ordering::SeqCst)
    );
}

#[cfg(not(target_vendor = "apple"))] // Apple: GCD owns blocking concurrency
#[test]
fn spawn_blocking_bounded() {
    let rt = Builder::new().blocking_concurrency(n(3)).build();
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let hs: Vec<_> = (0..12)
        .map(|_| {
            let (r, p) = (Arc::clone(&running), Arc::clone(&peak));
            rt.spawn_blocking(move || {
                let now = r.fetch_add(1, Ordering::SeqCst) + 1;
                p.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(5));
                r.fetch_sub(1, Ordering::SeqCst);
            })
        })
        .collect();
    hs.into_iter().for_each(rt::run);
    assert!(peak.load(Ordering::SeqCst) <= 3, "blocking cap");
}

#[test]
#[cfg_attr(miri, ignore = "thread classes")]
fn nested_spawn_keeps_runtime_qos() {
    let rt = Builder::new().qos(qos::Qos::Utility).build();
    let q = rt.block_on(rt.spawn(async { rt::spawn(async { qos::current() }).await }));
    assert_eq!(
        q,
        Some(qos::Qos::Utility),
        "workers run at the runtime's class"
    );
}

#[test]
fn shutdown_cancels_queued() {
    let rt = Builder::new().worker_ceiling(n(1)).build();
    let gate = Arc::new(std::sync::Barrier::new(2));
    let g = Arc::clone(&gate);
    let busy = rt.spawn(async move {
        g.wait();
        std::thread::sleep(Duration::from_millis(30));
    });
    gate.wait();
    let queued = rt.spawn(async { 1 });
    drop(rt);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt::run(queued)));
    assert!(
        r.is_err(),
        "a queued task of a dropped runtime is cancelled"
    );
    drop(busy);
}

#[test]
fn abort_cancels_idle_task_after_shutdown() {
    let rt = Builder::new().worker_ceiling(n(1)).build();
    let h = rt.spawn(std::future::pending::<()>());
    // The only worker comes to the second task when the first is idle.
    let (idle, seen) = std::sync::mpsc::channel();
    let _second = rt.spawn(async move { idle.send(()) });
    seen.recv().expect("the second task ran");
    drop(rt);
    assert!(!h.is_finished(), "pending tasks survive shutdown");
    h.abort();
    assert!(
        h.is_finished(),
        "abort on a closed runtime drops it right here"
    );
}

#[test]
#[cfg_attr(miri, ignore = "OS timers")]
fn abort_cancels_task_being_polled() {
    let rt = Runtime::new();
    let polls = Arc::new(AtomicUsize::new(0));
    let p = Arc::clone(&polls);
    let h = rt.spawn(async move {
        loop {
            p.fetch_add(1, Ordering::SeqCst);
            rt::sleep(Duration::from_millis(1)).await;
        }
    });
    while polls.load(Ordering::SeqCst) < 3 {
        std::thread::sleep(Duration::from_millis(1));
    }
    h.abort();
    let start = std::time::Instant::now();
    while !h.is_finished() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "abort never landed"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[cfg_attr(miri, ignore = "OS timers")]
fn sleep_never_early_on_runtime() {
    let rt = Runtime::new();
    rt.block_on(async {
        let hs: Vec<_> = [0u64, 1, 2, 5, 16, 30]
            .into_iter()
            .map(|ms| {
                rt::spawn(async move {
                    let d = Duration::from_millis(ms);
                    let t = rt::now();
                    rt::sleep(d).await;
                    assert!(t.elapsed() >= d, "{ms} ms sleep woke early");
                })
            })
            .collect();
        for h in hs {
            h.await;
        }
    });
}

/// Bounded stress: 4 workers, ping-pong over oneshots, timers and
/// blocking jobs interleaved; every task completes exactly once.
#[test]
#[cfg_attr(miri, ignore = "OS timers")]
fn stress_mixed_load() {
    let b = Builder::new().worker_ceiling(n(4));
    #[cfg(not(target_vendor = "apple"))]
    let b = b.blocking_concurrency(n(4));
    let rt = b.build();
    let done = Arc::new(AtomicUsize::new(0));
    let rounds = 200;
    rt.block_on(async {
        let hs: Vec<_> = (0..rounds)
            .map(|i: u64| {
                let d = Arc::clone(&done);
                rt::spawn(async move {
                    let (tx, rx) = rt::sync::oneshot::channel();
                    let echo = rt::spawn(async move {
                        if i.is_multiple_of(3) {
                            rt::sleep(Duration::from_micros(i % 500)).await;
                        }
                        tx.complete(i).unwrap();
                    });
                    let v = rx.await.unwrap();
                    let b = if i.is_multiple_of(5) {
                        rt::spawn_blocking(move || v + 1).await
                    } else {
                        v + 1
                    };
                    echo.await;
                    let r = rt::timeout(Duration::from_secs(5), async { b })
                        .await
                        .unwrap();
                    assert_eq!(r, i + 1, "round trip");
                    d.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in hs {
            h.await;
        }
    });
    assert_eq!(
        done.load(Ordering::SeqCst),
        rounds as usize,
        "every task once"
    );
}

#[test]
fn random_is_os_entropy() {
    assert_ne!(rt::random_u64(), rt::random_u64(), "fresh bits");
}
