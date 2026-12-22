//! Task state machine and join protocol, on an inline test scheduler.
#![expect(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns panic on failure"
)]

use super::{
    JoinHandle, POOL, Runnable, SLOT, Schedule, Slot, TURN_BUDGET, ThreadWaker, WorkerPool,
    contain, new, offer, run_turn,
};
use std::future::Future;
use std::mem;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

#[test]
#[cfg_attr(miri, ignore = "exhaustive model: minutes under Miri")]
fn state_machine_sequences() {
    use super::state::{JOIN, SCHEDULED};
    use crate::verify::{TASK_OPS, prop_task_step};
    // Every length-6 op sequence, with and without a JoinHandle.
    let n = u32::from(TASK_OPS);
    for join in [0, JOIN] {
        for seq in 0..n.pow(6) {
            let mut s = SCHEDULED | join;
            let mut x = seq;
            for _ in 0..6 {
                s = prop_task_step(s, (x % n) as u8);
                x /= n;
            }
        }
    }
}

/// Inline scheduler for deterministic tests: queue, run on demand.
#[derive(Clone, Default)]
struct Queue(Arc<(Mutex<Vec<Runnable>>, AtomicUsize)>, u32);

impl Schedule for Queue {
    fn schedule(&self, task: Runnable) {
        self.0.1.fetch_add(1, Ordering::SeqCst);
        self.0.0.lock().unwrap().push(task);
    }
    fn budget(&self) -> u32 {
        self.1
    }
}

impl Queue {
    fn with_budget(budget: u32) -> Self {
        Self(Arc::default(), budget)
    }
    fn spawn<F>(&self, f: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (r, h) = new(f, self.clone());
        self.schedule(r);
        h
    }
    fn run_all(&self) -> usize {
        let mut n = 0;
        loop {
            let batch = mem::take(&mut *self.0.0.lock().unwrap());
            if batch.is_empty() {
                return n;
            }
            for r in batch {
                n += 1;
                r.run();
            }
        }
    }
    fn scheduled(&self) -> usize {
        self.0.1.load(Ordering::SeqCst)
    }
}

fn poll_now<T>(h: &mut JoinHandle<T>) -> Poll<T> {
    Pin::new(h).poll(&mut Context::from_waker(Waker::noop()))
}

type GateState = Arc<(AtomicBool, Mutex<Option<Waker>>)>;

/// Stores its waker and is pending until opened.
struct Gate(GateState);
impl Future for Gate {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        *self.0.1.lock().unwrap() = Some(cx.waker().clone());
        if self.0.0.load(Ordering::SeqCst) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

fn gate() -> GateState {
    Arc::new((AtomicBool::new(false), Mutex::new(None)))
}

fn open(g: &GateState) {
    g.0.store(true, Ordering::SeqCst);
    if let Some(w) = g.1.lock().unwrap().take() {
        w.wake();
    }
}

#[test]
fn spawn_runs_to_completion() {
    let q = Queue::with_budget(8);
    let mut h = q.spawn(async { 3 + 4 });
    assert_eq!(q.run_all(), 1, "one poll");
    assert_eq!(poll_now(&mut h), Poll::Ready(7), "output");
}

#[test]
fn completed_future_is_dropped_in_place() {
    struct Address {
        polled_at: AtomicUsize,
        dropped_in_place: Arc<AtomicBool>,
        panic_in_drop: bool,
        _pinned: std::marker::PhantomPinned,
    }
    impl Future for Address {
        type Output = ();
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            let at = std::ptr::from_ref(&*self).addr();
            self.polled_at.store(at, Ordering::Relaxed);
            Poll::Ready(())
        }
    }
    impl Drop for Address {
        fn drop(&mut self) {
            let here = std::ptr::from_ref(self).addr();
            let in_place = self.polled_at.load(Ordering::Relaxed) == here;
            self.dropped_in_place.store(in_place, Ordering::Relaxed);
            assert!(!self.panic_in_drop, "future destructor panicked");
        }
    }
    let q = Queue::with_budget(1);
    for panic_in_drop in [false, true] {
        let dropped_in_place = Arc::new(AtomicBool::new(false));
        let mut join = q.spawn(Address {
            polled_at: AtomicUsize::new(0),
            dropped_in_place: Arc::clone(&dropped_in_place),
            panic_in_drop,
            _pinned: std::marker::PhantomPinned,
        });
        q.run_all();
        assert!(
            dropped_in_place.load(Ordering::Relaxed),
            "dropped where it was polled"
        );
        let joined = panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut join)));
        if panic_in_drop {
            let p = joined.expect_err("the destructor's panic reaches the joiner");
            assert_eq!(
                p.downcast_ref::<&str>(),
                Some(&"future destructor panicked")
            );
        } else {
            assert_eq!(joined.ok(), Some(Poll::Ready(())), "ready");
        }
    }
}

/// A destructor panic fails a cancelled task too, but a poll's own panic
/// stays the one the joiner sees.
#[test]
fn a_poll_panic_outranks_its_destructor_panic() {
    struct Bomb(&'static str);
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("{}", self.0);
        }
    }
    struct Twice {
        _bomb: Bomb,
    }
    impl Future for Twice {
        type Output = ();
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            panic!("poll");
        }
    }
    let q = Queue::with_budget(1);
    let mut polled = q.spawn(Twice {
        _bomb: Bomb("destructor"),
    });
    let (r, mut cancelled) = new(
        Twice {
            _bomb: Bomb("cancelled destructor"),
        },
        q.clone(),
    );
    drop(r);
    q.run_all();
    let joined = |h: &mut JoinHandle<()>| {
        let p = panic::catch_unwind(AssertUnwindSafe(|| poll_now(h))).expect_err("panics");
        p.downcast_ref::<String>()
            .cloned()
            .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
    };
    assert_eq!(joined(&mut polled).as_deref(), Some("poll"), "poll first");
    assert_eq!(
        joined(&mut cancelled).as_deref(),
        Some("cancelled destructor"),
        "not a bare cancel"
    );
}

#[test]
fn join_wakes_on_complete() {
    let q = Queue::with_budget(1);
    let g = gate();
    let mut h = q.spawn(Gate(Arc::clone(&g)));
    q.run_all();
    let me = ThreadWaker::current();
    let w = Waker::from(Arc::clone(&me));
    assert!(
        Pin::new(&mut h)
            .poll(&mut Context::from_waker(&w))
            .is_pending(),
        "pending"
    );
    open(&g);
    q.run_all();
    assert!(me.take(), "join waker fired");
    assert_eq!(poll_now(&mut h), Poll::Ready(()), "ready");
}

/// Pending without a self-wake must not reschedule, even with budget 1.
#[test]
fn budget_one_pending_does_not_spin() {
    let q = Queue::with_budget(1);
    let g = gate();
    let mut h = q.spawn(Gate(Arc::clone(&g)));
    assert_eq!(q.run_all(), 1, "first poll");
    assert_eq!(q.run_all(), 0, "an idle task is not rescheduled");
    open(&g);
    assert_eq!(q.run_all(), 1, "woken once");
    assert_eq!(poll_now(&mut h), Poll::Ready(()), "ready");
}

/// Waking an idle task N times queues one job; wakes after completion are no-ops.
#[test]
fn wakes_coalesce_and_complete_is_terminal() {
    let q = Queue::with_budget(4);
    let g = gate();
    let _h = q.spawn(Gate(Arc::clone(&g)));
    q.run_all();
    let w = g.1.lock().unwrap().clone().expect("waker");
    let before = q.scheduled();
    for _ in 0..10 {
        w.wake_by_ref();
    }
    assert_eq!(q.scheduled(), before + 1, "ten wakes, one job");
    g.0.store(true, Ordering::SeqCst);
    q.run_all();
    w.wake_by_ref();
    assert_eq!(
        q.scheduled(),
        before + 1,
        "wake after completion is a no-op"
    );
}

/// A self-waking task yields to the queue once the budget is spent.
#[test]
fn budget_yields_self_waking_task() {
    let q = Queue::with_budget(3);
    let polls = Arc::new(AtomicUsize::new(0));
    let p = Arc::clone(&polls);
    let mut h = q.spawn(std::future::poll_fn(move |cx| {
        if p.fetch_add(1, Ordering::SeqCst) == 9 {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }));
    assert_eq!(q.run_all(), 4, "10 polls at 3 per run");
    assert_eq!(poll_now(&mut h), Poll::Ready(()), "ready");
}

/// Hands off through the LIFO slot like a runtime `Handle`.
#[derive(Clone)]
struct Lifo(Queue);

impl Schedule for Lifo {
    fn schedule(&self, task: Runnable) {
        if let Some(t) = offer(task, Arc::as_ptr(&self.0.0).cast()) {
            self.0.schedule(t);
        }
    }
    fn requeue(&self, task: Runnable) {
        self.0.schedule(task);
    }
}

/// A pool that lends no stand-ins.
struct Pool;
impl WorkerPool for Pool {
    fn block(&self) {}
    fn unblock(&self) {}
}

type Link = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Each link spawns the next onto `q`, `left` more times.
fn link(q: Lifo, left: u32, ran: Arc<AtomicUsize>) -> Link {
    Box::pin(async move {
        ran.fetch_add(1, Ordering::SeqCst);
        if left > 0 {
            let (r, _detached) = new(link(q.clone(), left - 1, ran), q.clone());
            q.schedule(r);
        }
    })
}

/// A turn runs slot handoffs inline, up to its budget, then requeues the rest.
#[test]
fn turn_runs_handoffs_then_requeues() {
    let q = Lifo(Queue::with_budget(1));
    let ran = Arc::new(AtomicUsize::new(0));
    let total = TURN_BUDGET + 10;
    let (r, _h) = new(link(q.clone(), total - 1, Arc::clone(&ran)), q.clone());
    run_turn(r, &Pool);
    assert_eq!(
        ran.load(Ordering::SeqCst),
        TURN_BUDGET as usize,
        "inline handoffs"
    );
    assert_eq!(q.0.scheduled(), 1, "leftover requeued");
    q.0.run_all();
    assert_eq!(
        ran.load(Ordering::SeqCst),
        total as usize,
        "rest ran from the queue"
    );
}

/// At most one task sits in the slot: a newer offer displaces the older one.
#[test]
fn slot_holds_one_task() {
    let q = Lifo(Queue::with_budget(1));
    let ran = Arc::new(AtomicUsize::new(0));
    let (q2, ran2) = (q.clone(), Arc::clone(&ran));
    let (r, _h) = new(
        async move {
            for _ in 0..3 {
                let (r, _d) = new(link(q2.clone(), 0, Arc::clone(&ran2)), q2.clone());
                q2.schedule(r);
            }
        },
        q.clone(),
    );
    run_turn(r, &Pool);
    assert_eq!(q.0.scheduled(), 2, "two displaced to the queue");
    assert_eq!(ran.load(Ordering::SeqCst), 1, "the newest ran in the turn");
    assert!(matches!(SLOT.get(), Slot::Off), "slot off after the turn");
    q.0.run_all();
}

/// A scheduler panic inside a turn still closes the turn: no dangling pool
/// pointer, slot off, a slotted task handed back.
#[test]
fn turn_cleans_up_on_unwind() {
    #[derive(Clone)]
    struct Boom(Lifo);
    impl Schedule for Boom {
        fn schedule(&self, task: Runnable) {
            self.0.schedule(task);
        }
        fn requeue(&self, _task: Runnable) {
            panic!("requeue failed (expected by this test)");
        }
    }
    let q = Lifo(Queue::with_budget(1));
    let boom = Boom(q.clone());
    let ran = Arc::new(AtomicUsize::new(0));
    let fut = {
        let (q, ran) = (q.clone(), Arc::clone(&ran));
        let mut child = Some(link(q.clone(), 0, ran));
        std::future::poll_fn(move |cx| {
            if let Some(c) = child.take() {
                let (r, _detached) = new(c, q.clone());
                q.schedule(r);
            }
            cx.waker().wake_by_ref();
            Poll::<()>::Pending
        })
    };
    let (r, _h) = new(fut, boom);
    let res = panic::catch_unwind(AssertUnwindSafe(|| run_turn(r, &Pool)));
    assert!(res.is_err(), "scheduler panic propagates");
    assert!(POOL.get().is_none(), "pool pointer cleared");
    assert!(matches!(SLOT.get(), Slot::Off), "slot off");
    assert_eq!(q.0.scheduled(), 1, "slotted task handed back");
    q.0.run_all();
    assert_eq!(ran.load(Ordering::SeqCst), 1, "and it still runs");
}

#[test]
fn join_drop_releases_on_output_panic() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("output destructor panicked (expected by this test)");
        }
    }
    let q = Queue::with_budget(1);
    let h = q.spawn(async { PanicOnDrop });
    q.run_all();
    assert!(h.is_finished(), "finished");
    assert!(
        panic::catch_unwind(AssertUnwindSafe(|| drop(h))).is_err(),
        "output panic"
    );
    assert_eq!(
        Arc::strong_count(&q.0),
        1,
        "task freed (its scheduler dropped)"
    );
}

/// A handle dropped while its task is pending releases its waker at once.
#[test]
fn detached_join_releases_its_waker() {
    struct Count;
    #[expect(clippy::manual_noop_waker, reason = "its strong count is the point")]
    impl Wake for Count {
        fn wake(self: Arc<Self>) {}
    }
    let q = Queue::with_budget(1);
    let g = gate();
    let mut h = q.spawn(Gate(Arc::clone(&g)));
    q.run_all();
    let joiner = Arc::new(Count);
    let w = Waker::from(Arc::clone(&joiner));
    assert!(
        Pin::new(&mut h)
            .poll(&mut Context::from_waker(&w))
            .is_pending(),
        "pending"
    );
    drop(w);
    assert_eq!(Arc::strong_count(&joiner), 2, "the task holds the waker");
    drop(h);
    assert_eq!(Arc::strong_count(&joiner), 1, "released with the handle");
    open(&g);
    q.run_all();
}

#[test]
#[cfg_attr(miri, ignore = "leaks the second payload, by design")]
fn contain_survives_a_panicking_payload() {
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("payload destructor panicked (expected by this test)");
        }
    }
    assert!(contain(|| panic::panic_any(Bomb)).is_none(), "contained");
}

#[test]
fn panic_propagates_to_join() {
    let q = Queue::with_budget(4);
    let mut h = q.spawn(async { panic!("boom") });
    q.run_all();
    assert!(h.is_finished(), "finished");
    let err = panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).unwrap_err();
    assert_eq!(err.downcast_ref::<&str>(), Some(&"boom"), "payload");
}

#[test]
fn dropped_runnable_cancels() {
    let (r, mut h) = new(async { 1 }, Queue::with_budget(1));
    drop(r);
    assert!(h.is_finished(), "cancelled");
    assert!(
        panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).is_err(),
        "await panics"
    );
}

#[test]
fn poll_after_ready_panics() {
    let q = Queue::with_budget(4);
    let mut h = q.spawn(async { 1 });
    q.run_all();
    assert_eq!(poll_now(&mut h), Poll::Ready(1), "ready");
    assert!(
        panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).is_err(),
        "again panics"
    );
}

/// Output is dropped exactly once, by whoever finishes last.
#[test]
fn detached_output_dropped() {
    let q = Queue::with_budget(1);
    let out = Arc::new(());
    let o = Arc::clone(&out);
    drop(q.spawn(async move { o }));
    q.run_all();
    assert_eq!(Arc::strong_count(&out), 1, "output dropped on completion");
    let o = Arc::clone(&out);
    let h = q.spawn(async move { o });
    q.run_all();
    drop(h);
    assert_eq!(Arc::strong_count(&out), 1, "output dropped with the handle");
}

/// Abort of an idle task: woken through its scheduler, dropped there.
#[test]
fn abort_drops_the_future_on_its_scheduler() {
    struct Flag(Arc<AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let q = Queue::with_budget(1);
    let g = gate();
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Flag(Arc::clone(&dropped));
    let gs = Arc::clone(&g);
    let mut h = q.spawn(async move {
        let _f = flag;
        Gate(gs).await;
    });
    q.run_all();
    h.abort();
    assert!(
        !dropped.load(Ordering::SeqCst),
        "not dropped by the aborting thread"
    );
    assert_eq!(q.run_all(), 1, "queued once");
    assert!(dropped.load(Ordering::SeqCst), "dropped by the scheduler");
    assert!(h.is_finished(), "finished");
    assert!(
        panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).is_err(),
        "cancelled"
    );
}
