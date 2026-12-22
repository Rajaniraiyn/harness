//! Runtime handles, entering, wake batches.

use super::{BATCH, Builder, Handle, Runtime, WAKE_BATCH, batch_wakes, entered, with_current};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn current_falls_back_to_single_default() {
    let a = with_current(Handle::clone);
    let b = with_current(Handle::clone);
    assert!(Arc::ptr_eq(&a.inner, &b.inner), "one default runtime");
    assert!(entered().is_none(), "nothing entered");
}

#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn enter_is_panic_safe() {
    let rt = Builder::new().build();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async { panic!("x (expected)") })
    }));
    assert!(r.is_err(), "panic propagates");
    assert!(entered().is_none(), "TLS restored");
}

/// Wakes deferred by `batch_wakes` all run: across a batch overflow and
/// alternating runtimes (each switch flushes).
#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn batch_wakes_queues_every_wake() {
    const TASKS: usize = 3 * WAKE_BATCH + 5;
    let rts = [Runtime::new(), Runtime::new()];
    let go = Arc::new(AtomicBool::new(false));
    let parked = Arc::new(Mutex::new(Vec::<Waker>::new()));
    let done = Arc::new(AtomicUsize::new(0));
    let joins: Vec<_> = (0..TASKS)
        .map(|i| {
            let (go, parked, done) = (Arc::clone(&go), Arc::clone(&parked), Arc::clone(&done));
            rts[i % 2].spawn(std::future::poll_fn(move |cx| {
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
    let wakers = std::mem::take(&mut *parked.lock().unwrap());
    batch_wakes(|| wakers.into_iter().for_each(Waker::wake));
    joins.into_iter().for_each(crate::run);
    assert_eq!(
        done.load(Ordering::Relaxed),
        TASKS,
        "every deferred wake ran"
    );
    assert!(BATCH.get().is_null(), "batch closed");
}

#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn spawn_after_shutdown_is_cancelled() {
    let rt = Runtime::new();
    let h = rt.handle().clone();
    drop(rt);
    assert!(h.spawn(async { 1 }).is_finished(), "cancelled at once");
}

/// `block_on` of another runtime inside a task: what its future spawns runs
/// on that runtime's workers, not in the interrupted turn's slot.
#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn nested_block_on_keeps_tasks_on_their_runtime() {
    let (a, b) = (Arc::new(Runtime::new()), Arc::new(Runtime::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let inner = Arc::clone(&b);
    let outer = a.spawn(async move {
        let here = std::thread::current().id();
        inner.block_on(async {
            drop(crate::spawn(async move {
                let _ = tx.send(std::thread::current().id());
            }));
        });
        here
    });
    let a_thread = crate::run(outer);
    let b_thread = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the inner runtime's task ran");
    assert_ne!(a_thread, b_thread, "not on the outer runtime's worker");
}

#[test]
#[cfg_attr(miri, ignore = "OS thread pool")]
fn nested_spawn_stays_on_runtime() {
    let rt = Builder::new().build();
    let inner = Arc::clone(&rt.handle().inner);
    let same =
        rt.block_on(rt.spawn(async { crate::spawn(async { with_current(Handle::clone) }).await }));
    assert!(
        Arc::ptr_eq(&same.inner, &inner),
        "nested spawn on the same runtime"
    );
}
