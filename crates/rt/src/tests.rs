//! Entry points on the real runtime.

use super::{Builder, Runtime, os_callback, run, sleep, spawn, spawn_blocking, timeout};
use std::task::Poll;
use std::time::Duration;

#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn spawn_blocking_join() {
    run(async {
        assert_eq!(spawn_blocking(|| 9).await, 9, "output");
    });
}

#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn spawn_panic_resumes_in_joiner() {
    let r =
        std::panic::catch_unwind(|| run(spawn(async { panic!("task (expected by this test)") })));
    assert!(r.is_err(), "panic resumed");
}

#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn many_spawns_complete() {
    let rt = Builder::new()
        .worker_ceiling(std::num::NonZeroUsize::MIN.saturating_add(1))
        .build();
    let sum = rt.block_on(async {
        let hs: Vec<_> = (0..1000u64).map(|i| spawn(async move { i })).collect();
        let mut sum = 0;
        for h in hs {
            sum += h.await;
        }
        sum
    });
    assert_eq!(sum, 999 * 1000 / 2, "all tasks ran");
}

#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn runtime_drop_shuts_down() {
    let rt = Runtime::new();
    assert_eq!(rt.block_on(rt.spawn(async { 1 })), 1, "ran");
    drop(rt);
}

/// A future pending on its first poll is polled again only once woken.
#[test]
#[cfg_attr(miri, ignore = "sleeps")]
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
#[cfg_attr(miri, ignore = "OS timers")]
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
#[cfg_attr(miri, ignore = "OS clock")]
fn now_moves_with_sleep() {
    let t = crate::now();
    run(sleep(Duration::from_millis(2)));
    assert!(
        crate::now().saturating_duration_since(t) >= Duration::from_millis(2),
        "clock advanced"
    );
}
