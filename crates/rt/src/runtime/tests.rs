//! Wake batches.

use super::{BATCH, batch_wakes, spawn};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

/// Wakes deferred by `batch_wakes` all run, a nested call's too.
#[test]
#[cfg_attr(miri, ignore = "the runtime outlives the test")]
fn batch_wakes_queues_every_wake() {
    const TASKS: usize = 200;
    let go = Arc::new(AtomicBool::new(false));
    let parked = Arc::new(Mutex::new(Vec::<Waker>::new()));
    let done = Arc::new(AtomicUsize::new(0));
    let joins: Vec<_> = (0..TASKS)
        .map(|_| {
            let (go, parked, done) = (Arc::clone(&go), Arc::clone(&parked), Arc::clone(&done));
            spawn(std::future::poll_fn(move |cx| {
                if go.load(Ordering::Acquire) {
                    done.fetch_add(1, Ordering::Relaxed);
                    return Poll::Ready(());
                }
                parked.lock().unwrap().push(cx.waker().clone());
                Poll::Pending
            }))
        })
        .collect();
    while parked.lock().unwrap().len() < TASKS {
        std::thread::yield_now();
    }
    go.store(true, Ordering::Release);
    let mut wakers = std::mem::take(&mut *parked.lock().unwrap());
    let nested = wakers.split_off(TASKS / 2);
    batch_wakes(|| {
        wakers.into_iter().for_each(Waker::wake);
        batch_wakes(|| nested.into_iter().for_each(Waker::wake));
        let batch = BATCH.take().expect("still open after the nested call");
        // (A task woken before its first poll returned queues itself.)
        assert!(batch.rest.len() > TASKS / 2, "both calls' wakes deferred");
        BATCH.set(Some(batch));
    });
    joins.into_iter().for_each(crate::run);
    assert_eq!(
        done.load(Ordering::Relaxed),
        TASKS,
        "every deferred wake ran"
    );
    assert!(BATCH.take().is_none(), "batch closed");
}

/// What was woken before a panic runs all the same.
#[test]
#[cfg_attr(miri, ignore = "the runtime outlives the test")]
fn a_batch_survives_a_panic() {
    let (tx, rx) = std::sync::mpsc::channel::<Waker>();
    let mut tx = Some(tx);
    let join = spawn(std::future::poll_fn(move |cx| match tx.take() {
        Some(tx) => {
            let _ = tx.send(cx.waker().clone());
            Poll::Pending
        }
        None => Poll::Ready(7),
    }));
    let waker = rx.recv().expect("polled once");
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        batch_wakes(|| {
            waker.wake();
            panic!("callback (expected by this test)");
        });
    }));
    assert!(r.is_err(), "panic propagates");
    assert_eq!(crate::run(join), 7, "woken");
    assert!(BATCH.take().is_none(), "batch closed");
}
