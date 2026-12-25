//! The real runtime end to end (Linux backend here; the same tests run on
//! every OS): joins, nesting, abort, timers, and a bounded stress run.
#![cfg(not(miri))] // the runtime outlives the tests; its lanes have their own

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use rt::{os_callback, run, sleep, spawn, spawn_blocking, timeout};

#[test]
fn spawn_join_many() {
    let total: u64 = run(async {
        let hs: Vec<_> = (0..2000).map(|i| spawn(async move { i * 2 })).collect();
        let mut s = 0;
        for h in hs {
            s += h.await;
        }
        s
    });
    assert_eq!(total, 1999 * 2000, "all joined");
}

#[test]
fn spawn_blocking_join() {
    run(async {
        assert_eq!(spawn_blocking(|| 9).await, 9, "output");
    });
}

#[test]
fn spawn_panic_resumes_in_joiner() {
    let r =
        std::panic::catch_unwind(|| run(spawn(async { panic!("task (expected by this test)") })));
    assert!(r.is_err(), "panic resumed");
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
fn timeout_elapsed() {
    let r = run(timeout(Duration::from_millis(1), async {
        sleep(Duration::from_secs(10)).await;
    }));
    assert!(r.is_err(), "timed out");
}

#[test]
fn now_moves_with_sleep() {
    let t = rt::now();
    run(sleep(Duration::from_millis(2)));
    assert!(
        rt::now().saturating_duration_since(t) >= Duration::from_millis(2),
        "clock advanced"
    );
}

/// Every worker blocks on a child of its own task: stand-ins run them.
#[test]
fn nested_run_in_every_worker() {
    let parents: Vec<_> = (0..64)
        .map(|i| spawn(async move { run(spawn(async move { i })) + 1 }))
        .collect();
    let sum: u32 = parents.into_iter().map(run).sum();
    assert_eq!(sum, 63 * 64 / 2 + 64, "each child ran");
}

#[test]
fn abort_cancels_an_idle_task() {
    let h = spawn(std::future::pending::<()>());
    h.abort();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(h)));
    assert!(r.is_err(), "cancelled");
}

#[test]
fn abort_cancels_task_being_polled() {
    let polls = Arc::new(AtomicUsize::new(0));
    let p = Arc::clone(&polls);
    let h = spawn(async move {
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
fn sleep_never_early_on_runtime() {
    run(async {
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

/// Bounded stress: child tasks, timers and blocking jobs interleaved; every
/// task completes exactly once.
#[test]
fn stress_mixed_load() {
    let done = Arc::new(AtomicUsize::new(0));
    let rounds = 200;
    run(async {
        let hs: Vec<_> = (0..rounds)
            .map(|i: u64| {
                let d = Arc::clone(&done);
                rt::spawn(async move {
                    let echo = rt::spawn(async move {
                        if i.is_multiple_of(3) {
                            rt::sleep(Duration::from_micros(i % 500)).await;
                        }
                        i
                    });
                    let v = echo.await;
                    let b = if i.is_multiple_of(5) {
                        rt::spawn_blocking(move || v + 1).await
                    } else {
                        v + 1
                    };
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
