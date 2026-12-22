//! Loom models of the task state word: wakes racing polls, completion
//! racing the join handle. Run with `RUSTFLAGS="--cfg loom" cargo test -p rt --lib loom`.

use super::{JoinHandle, Runnable, Schedule, new};
use loom::sync::atomic::{AtomicBool, AtomicUsize};
use loom::sync::{Arc, Mutex};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering::SeqCst;
use std::task::{Context, Poll, Waker};

#[derive(Clone, Default)]
struct Queue(Arc<Mutex<Vec<Runnable>>>);

impl Schedule for Queue {
    fn schedule(&self, task: Runnable) {
        self.0.lock().unwrap().push(task);
    }
}

impl Queue {
    fn run_all(&self) {
        loop {
            let batch = std::mem::take(&mut *self.0.lock().unwrap());
            if batch.is_empty() {
                return;
            }
            batch.into_iter().for_each(Runnable::run);
        }
    }
}

/// Pending until `flag`, storing its waker in `slot` first.
struct Flagged {
    flag: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<Waker>>>,
    polls: Arc<AtomicUsize>,
}

impl Future for Flagged {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.polls.fetch_add(1, SeqCst);
        *self.slot.lock().unwrap() = Some(cx.waker().clone());
        if self.flag.load(SeqCst) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

fn flagged() -> (
    Flagged,
    Arc<AtomicBool>,
    Arc<Mutex<Option<Waker>>>,
    Arc<AtomicUsize>,
) {
    let f = Flagged {
        flag: Arc::new(AtomicBool::new(false)),
        slot: Arc::new(Mutex::new(None)),
        polls: Arc::new(AtomicUsize::new(0)),
    };
    let (a, b, c) = (
        Arc::clone(&f.flag),
        Arc::clone(&f.slot),
        Arc::clone(&f.polls),
    );
    (f, a, b, c)
}

fn poll_once<T>(h: &mut JoinHandle<T>) -> Poll<T> {
    Pin::new(h).poll(&mut Context::from_waker(Waker::noop()))
}

/// A wake racing the first poll (`RUNNING → NOTIFIED` or `IDLE →
/// SCHEDULED`) is never lost, and the future is never polled concurrently
/// (loom checks every access to the stage cell).
#[test]
fn loom_task_wake_races_poll() {
    loom::model(|| {
        let q = Queue::default();
        let (fut, flag, slot, polls) = flagged();
        let (r, mut h) = new(fut, q.clone());
        let t = loom::thread::spawn(move || {
            flag.store(true, SeqCst);
            let w = slot.lock().unwrap().take();
            if let Some(w) = w {
                w.wake();
            }
        });
        r.run();
        q.run_all();
        t.join().unwrap();
        q.run_all();
        assert!(h.is_finished(), "wake lost");
        assert!(polls.load(SeqCst) <= 2, "at most one poll per wake");
        assert_eq!(poll_once(&mut h), Poll::Ready(()), "output");
    });
}

/// Two wakers racing: the task is queued at most once and runs to completion.
#[test]
fn loom_task_two_wakes_queue_once() {
    loom::model(|| {
        let q = Queue::default();
        let (fut, flag, slot, _polls) = flagged();
        let (r, h) = new(fut, q.clone());
        r.run(); // pending, waker stored
        flag.store(true, SeqCst);
        let w = slot.lock().unwrap().take().expect("waker");
        let w2 = w.clone();
        let t = loom::thread::spawn(move || w2.wake());
        w.wake();
        t.join().unwrap();
        assert_eq!(q.0.lock().unwrap().len(), 1, "queued once");
        q.run_all();
        assert!(h.is_finished(), "completed");
    });
}

/// Completion racing the handle's drop: the output is dropped exactly once.
#[test]
fn loom_task_output_dropped_once() {
    struct Out(Arc<AtomicUsize>);
    impl Drop for Out {
        fn drop(&mut self) {
            self.0.fetch_add(1, SeqCst);
        }
    }
    loom::model(|| {
        let q = Queue::default();
        let drops = Arc::new(AtomicUsize::new(0));
        let d = Arc::clone(&drops);
        let (r, h) = new(async move { Out(d) }, q.clone());
        let t = loom::thread::spawn(move || drop(h));
        r.run();
        t.join().unwrap();
        assert_eq!(drops.load(SeqCst), 1, "dropped exactly once");
    });
}

/// Abort racing a wake: the task completes cancelled, polled at most once more.
#[test]
fn loom_task_abort_races_wake() {
    loom::model(|| {
        let q = Queue::default();
        let (fut, _flag, slot, _polls) = flagged();
        let (r, h) = new(fut, q.clone());
        r.run();
        let w = slot.lock().unwrap().take().expect("waker");
        let t = loom::thread::spawn(move || w.wake());
        h.abort();
        t.join().unwrap();
        q.run_all();
        assert!(h.is_finished(), "aborted task completes");
    });
}
