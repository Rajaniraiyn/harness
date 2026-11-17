//! Tasks, join handles, and the `!Send` [`LocalSet`].
//!
//! A spawned task is one `Arc<Task>` holding the future in place; the `Arc`
//! itself is the waker and the queue entry ([`Runnable`]), so waking never
//! allocates. Poll ownership is a phase machine:
//!
//! `IDLE → SCHEDULED → RUNNING ⇄ NOTIFIED → … → COMPLETE`
//!
//! Only the thread that moves `SCHEDULED → RUNNING` touches the future. Wakes
//! while `SCHEDULED`/`NOTIFIED`/`COMPLETE` are no-ops, so N wakes queue at most
//! one job.

use std::any::Any;
use std::cell::{RefCell, UnsafeCell};
use std::future::Future;
use std::mem;
use std::panic::{self, AssertUnwindSafe};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use crate::park::Park;
use crate::platform::OsPark;
use crate::runtime::Handle;
use crate::util::lock;

type Panic = Box<dyn Any + Send + 'static>;
/// `Err(None)` = cancelled, `Err(Some(p))` = panicked.
type Outcome<T> = Result<T, Option<Panic>>;

/// Awaitable output of a spawned task. Dropping it detaches the task.
///
/// `.await` yields the task's output. If the task panicked, the panic is
/// resumed in the awaiting task; if it was cancelled (its runtime shut down or
/// it became unreachable before finishing), awaiting panics. Polling again
/// after `Ready` panics.
#[must_use = "dropping a JoinHandle detaches the task; `.await` it for the output"]
pub struct JoinHandle<T> {
    inner: Arc<Mutex<JoinState<T>>>,
}

enum JoinState<T> {
    Pending(Option<Waker>),
    Done(Outcome<T>),
    Taken,
}

impl<T> JoinHandle<T> {
    pub(crate) fn pending() -> (Self, JoinSender<T>) {
        let inner = Arc::new(Mutex::new(JoinState::Pending(None)));
        let sender = JoinSender {
            inner: Arc::clone(&inner),
        };
        (Self { inner }, sender)
    }

    /// `true` once the task finished (completed, panicked, or was cancelled).
    pub fn is_finished(&self) -> bool {
        !matches!(*lock(&self.inner), JoinState::Pending(_))
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut g = lock(&self.inner);
        match mem::replace(&mut *g, JoinState::Taken) {
            JoinState::Pending(w) => {
                let w = match w {
                    Some(w) if w.will_wake(cx.waker()) => w,
                    _ => cx.waker().clone(),
                };
                *g = JoinState::Pending(Some(w));
                Poll::Pending
            }
            JoinState::Done(Ok(v)) => Poll::Ready(v),
            JoinState::Done(Err(Some(p))) => {
                drop(g);
                panic::resume_unwind(p)
            }
            JoinState::Done(Err(None)) => {
                drop(g);
                panic!("rt: task was cancelled before completion")
            }
            JoinState::Taken => {
                drop(g);
                panic!("rt: JoinHandle polled after completion")
            }
        }
    }
}

/// Completion side of a [`JoinHandle`]. Dropping it unfinished cancels.
pub(crate) struct JoinSender<T> {
    inner: Arc<Mutex<JoinState<T>>>,
}

impl<T> JoinSender<T> {
    fn finish(self, out: Outcome<T>) {
        self.set(out);
    }

    fn set(&self, out: Outcome<T>) {
        let mut g = lock(&self.inner);
        if let JoinState::Pending(w) = &mut *g {
            let w = w.take();
            *g = JoinState::Done(out);
            drop(g);
            if let Some(w) = w {
                w.wake();
            }
        }
    }
}

impl<T> Drop for JoinSender<T> {
    fn drop(&mut self) {
        self.set(Err(None));
    }
}

/// Type-erased scheduled task. Dropping it without [`run`](Self::run) cancels the task.
pub(crate) struct Runnable(Option<Arc<dyn Run>>);

trait Run: Send + Sync {
    fn run(self: Arc<Self>);
    fn cancel(&self);
}

impl Runnable {
    #[inline]
    pub(crate) fn run(mut self) {
        if let Some(task) = self.0.take() {
            task.run();
        }
    }
}

impl Drop for Runnable {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.cancel();
        }
    }
}

const IDLE: u8 = 0;
const SCHEDULED: u8 = 1;
const RUNNING: u8 = 2;
const NOTIFIED: u8 = 3;
const COMPLETE: u8 = 4;

struct Task<F: Future, S> {
    state: AtomicU8,
    budget: u32,
    /// Future + join sender; `None` once complete. Owned by the `RUNNING` holder.
    stage: UnsafeCell<Option<(F, JoinSender<F::Output>)>>,
    schedule: S,
    /// Runtime exposed as [`Handle::try_current`] while polling.
    handle: Option<Handle>,
}

// SAFETY: `stage` is only accessed by the thread that won the
// `SCHEDULED → RUNNING` transition (or by `Drop`, which has `&mut`), so shared
// references never touch it concurrently. Its contents must be `Send` to move
// between those threads.
unsafe impl<F, S> Sync for Task<F, S>
where
    F: Future + Send,
    F::Output: Send,
    S: Sync,
{
}

/// Spawn `future`; `schedule` queues the task each time it becomes runnable.
///
/// `budget` = polls in a row after self-wakes before yielding to the queue.
/// The task inherits [`Handle::try_current`] for nested spawns.
pub(crate) fn spawn_with<F, S>(future: F, budget: u32, schedule: S) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    S: Fn(Runnable) + Send + Sync + 'static,
{
    let (handle, sender) = JoinHandle::pending();
    let task = Arc::new(Task {
        state: AtomicU8::new(SCHEDULED),
        budget: budget.max(1),
        stage: UnsafeCell::new(Some((future, sender))),
        schedule,
        handle: Handle::try_current(),
    });
    (task.schedule)(Runnable(Some(Arc::clone(&task) as Arc<dyn Run>)));
    handle
}

/// Run blocking `f` as a single-poll task scheduled by `schedule`.
pub(crate) fn spawn_blocking_with<F, R, S>(f: F, schedule: S) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
    S: Fn(Runnable) + Send + Sync + 'static,
{
    spawn_with(Blocking(Some(f)), 1, schedule)
}

struct Blocking<F>(Option<F>);

impl<F> Unpin for Blocking<F> {}

impl<F: FnOnce() -> R, R> Future for Blocking<F> {
    type Output = R;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<R> {
        let f = self
            .0
            .take()
            .expect("blocking task polled after completion");
        Poll::Ready(f())
    }
}

impl<F, S> Task<F, S>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    S: Fn(Runnable) + Send + Sync + 'static,
{
    /// `true` if the caller must schedule (IDLE → SCHEDULED).
    fn transition_wake(&self) -> bool {
        let mut cur = self.state.load(Ordering::Acquire);
        loop {
            let next = match cur {
                IDLE => SCHEDULED,
                RUNNING => NOTIFIED,
                _ => return false,
            };
            match self
                .state
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return cur == IDLE,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Drop the future and publish the outcome (caller owns `RUNNING`).
    fn finish(&self, out: Outcome<F::Output>) {
        // SAFETY: caller holds the RUNNING phase → exclusive access to `stage`.
        let stage = unsafe { (*self.stage.get()).take() };
        self.state.store(COMPLETE, Ordering::Release);
        if let Some((future, sender)) = stage {
            let _ = panic::catch_unwind(AssertUnwindSafe(move || drop(future)));
            sender.finish(out);
        }
    }
}

impl<F, S> Run for Task<F, S>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    S: Fn(Runnable) + Send + Sync + 'static,
{
    fn run(self: Arc<Self>) {
        if self
            .state
            .compare_exchange(SCHEDULED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let _enter = self.handle.as_ref().map(Handle::enter_guard);
        let waker = Waker::from(Arc::clone(&self));
        let mut cx = Context::from_waker(&waker);
        let mut budget = self.budget;
        loop {
            // SAFETY: RUNNING → exclusive access to `stage` (see `Sync` impl).
            let Some((future, _)) = (unsafe { &mut *self.stage.get() }) else {
                self.state.store(COMPLETE, Ordering::Release);
                return;
            };
            // SAFETY: the future lives inside the `Arc` allocation and is only
            // ever dropped in place, never moved.
            let future = unsafe { Pin::new_unchecked(future) };
            match panic::catch_unwind(AssertUnwindSafe(|| future.poll(&mut cx))) {
                Ok(Poll::Pending) => {}
                Ok(Poll::Ready(v)) => return self.finish(Ok(v)),
                Err(p) => return self.finish(Err(Some(p))),
            }
            if self
                .state
                .compare_exchange(RUNNING, IDLE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
            // NOTIFIED: woken during poll. Wakes are no-ops in this phase.
            budget -= 1;
            if budget == 0 {
                self.state.store(SCHEDULED, Ordering::Release);
                (self.schedule)(Runnable(Some(Arc::clone(&self) as Arc<dyn Run>)));
                return;
            }
            self.state.store(RUNNING, Ordering::Release);
        }
    }

    fn cancel(&self) {
        if self
            .state
            .compare_exchange(SCHEDULED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // SAFETY: we now hold RUNNING → exclusive access to `stage`.
            let stage = unsafe { (*self.stage.get()).take() };
            self.state.store(COMPLETE, Ordering::Release);
            if let Some((future, sender)) = stage {
                let _ = panic::catch_unwind(AssertUnwindSafe(move || drop(future)));
                drop(sender);
            }
        }
    }
}

impl<F, S> Wake for Task<F, S>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    S: Fn(Runnable) + Send + Sync + 'static,
{
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if self.transition_wake() {
            (self.schedule)(Runnable(Some(Arc::clone(self) as Arc<dyn Run>)));
        }
    }
}

// ---------------------------------------------------------------------------
// LocalSet
// ---------------------------------------------------------------------------

const MAIN: usize = usize::MAX;

/// Cross-thread part of a [`LocalSet`]: ready ids + the owner's park.
struct LocalShared {
    ready: Mutex<Vec<usize>>,
    park: OsPark,
}

struct LocalWaker {
    shared: Arc<LocalShared>,
    id: usize,
    queued: AtomicBool,
}

impl Wake for LocalWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.queued.swap(true, Ordering::AcqRel) {
            lock(&self.shared.ready).push(self.id);
            self.shared.park.unpark();
        }
    }
}

trait LocalRun {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()>;
}

struct LocalJob<F: Future> {
    future: F,
    sender: Option<JoinSender<F::Output>>,
}

impl<F: Future> LocalRun for LocalJob<F> {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: every `LocalJob` lives in a `Box` that is never moved out of.
        let future = unsafe { Pin::new_unchecked(&mut self.future) };
        let out = match panic::catch_unwind(AssertUnwindSafe(|| future.poll(cx))) {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(v)) => Ok(v),
            Err(p) => Err(Some(p)),
        };
        if let Some(sender) = self.sender.take() {
            sender.finish(out);
        }
        Poll::Ready(())
    }
}

struct LocalTask {
    job: Box<dyn LocalRun>,
    waker: Arc<LocalWaker>,
}

struct LocalState {
    shared: Arc<LocalShared>,
    tasks: RefCell<Vec<Option<LocalTask>>>,
    free: RefCell<Vec<usize>>,
}

impl LocalState {
    fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let (handle, sender) = JoinHandle::pending();
        let job = Box::new(LocalJob {
            future,
            sender: Some(sender),
        });
        let mut tasks = self.tasks.borrow_mut();
        let id = self.free.borrow_mut().pop().unwrap_or(tasks.len());
        let waker = Arc::new(LocalWaker {
            shared: Arc::clone(&self.shared),
            id,
            queued: AtomicBool::new(false),
        });
        waker.wake_by_ref();
        let task = Some(LocalTask { job, waker });
        if id == tasks.len() {
            tasks.push(task);
        } else {
            tasks[id] = task;
        }
        handle
    }

    fn poll_task(&self, id: usize) {
        // Take the task out so `spawn_local` from inside its poll can borrow `tasks`.
        let Some(mut task) = self.tasks.borrow_mut().get_mut(id).and_then(Option::take) else {
            return;
        };
        task.waker.queued.store(false, Ordering::Release);
        let waker = Waker::from(Arc::clone(&task.waker));
        match task.job.poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(()) => self.free.borrow_mut().push(id),
            Poll::Pending => self.tasks.borrow_mut()[id] = Some(task),
        }
    }
}

thread_local! {
    static LOCAL: RefCell<Option<Rc<LocalState>>> = const { RefCell::new(None) };
}

/// Runs `!Send` tasks on the current thread.
pub struct LocalSet {
    state: Rc<LocalState>,
}

struct LocalEnter(Option<Rc<LocalState>>);

impl Drop for LocalEnter {
    fn drop(&mut self) {
        let prev = self.0.take();
        LOCAL.with(|slot| *slot.borrow_mut() = prev);
    }
}

impl LocalSet {
    pub fn new() -> Self {
        Self {
            state: Rc::new(LocalState {
                shared: Arc::new(LocalShared {
                    ready: Mutex::new(Vec::new()),
                    park: OsPark::new(),
                }),
                tasks: RefCell::new(Vec::new()),
                free: RefCell::new(Vec::new()),
            }),
        }
    }

    /// Spawn a `!Send` future onto this set; it runs inside [`block_on`](Self::block_on).
    pub fn spawn_local<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.state.spawn(future)
    }

    fn enter_guard(&self) -> LocalEnter {
        LocalEnter(LOCAL.with(|slot| slot.replace(Some(Rc::clone(&self.state)))))
    }

    /// Make this set the target of [`crate::spawn_local`] for the duration of `f`.
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self.enter_guard();
        f()
    }

    /// Drive `future` to completion on this thread, interleaving local tasks.
    ///
    /// Local tasks still pending when `future` completes stay in the set.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let _guard = self.enter_guard();
        let mut future = pin!(future);
        let shared = &self.state.shared;
        let main = Arc::new(LocalWaker {
            shared: Arc::clone(shared),
            id: MAIN,
            queued: AtomicBool::new(false),
        });
        let main_waker = Waker::from(Arc::clone(&main));
        main.wake_by_ref();
        let mut batch = Vec::new();
        loop {
            mem::swap(&mut *lock(&shared.ready), &mut batch);
            if batch.is_empty() {
                shared.park.park();
                continue;
            }
            let mut ids = batch.drain(..);
            while let Some(id) = ids.next() {
                if id != MAIN {
                    self.state.poll_task(id);
                    continue;
                }
                main.queued.store(false, Ordering::Release);
                if let Poll::Ready(out) =
                    future.as_mut().poll(&mut Context::from_waker(&main_waker))
                {
                    // Keep unprocessed wakes for the next `block_on`.
                    lock(&shared.ready).extend(ids);
                    return out;
                }
            }
        }
    }
}

impl Default for LocalSet {
    fn default() -> Self {
        Self::new()
    }
}

/// [`LocalSet::spawn_local`] on the set entered on this thread.
pub(crate) fn spawn_local<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    LOCAL.with(|slot| {
        let state = slot.borrow().clone();
        state
            .expect("rt::spawn_local called outside LocalSet::block_on / enter")
            .spawn(future)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Inline scheduler for deterministic tests: queue, run on demand.
    #[derive(Clone, Default)]
    struct Queue(Arc<Mutex<Vec<Runnable>>>, Arc<AtomicUsize>);

    impl Queue {
        fn sched(&self) -> impl Fn(Runnable) + Send + Sync + 'static {
            let q = self.clone();
            move |r| {
                q.1.fetch_add(1, Ordering::SeqCst);
                lock(&q.0).push(r);
            }
        }
        fn run_all(&self) -> usize {
            let mut n = 0;
            loop {
                let batch = mem::take(&mut *lock(&self.0));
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
            self.1.load(Ordering::SeqCst)
        }
    }

    fn poll_now<T>(h: &mut JoinHandle<T>) -> Poll<T> {
        Pin::new(h).poll(&mut Context::from_waker(Waker::noop()))
    }

    /// Future that stores its waker and returns Pending until `go` is set.
    struct Gate(Arc<(AtomicBool, Mutex<Option<Waker>>)>);
    impl Future for Gate {
        type Output = ();
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            *lock(&self.0.1) = Some(cx.waker().clone());
            if self.0.0.load(Ordering::SeqCst) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    #[test]
    fn join_complete_wakes() {
        struct FlagWake(AtomicBool);
        impl Wake for FlagWake {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let (mut handle, sender) = JoinHandle::<u32>::pending();
        let flag = Arc::new(FlagWake(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut handle).poll(&mut cx).is_pending());
        sender.finish(Ok(42));
        assert!(flag.0.load(Ordering::SeqCst));
        assert_eq!(Pin::new(&mut handle).poll(&mut cx), Poll::Ready(42));
    }

    /// Bug 3: sender dropped without completing → cancelled, not hang.
    #[test]
    fn sender_drop_cancels() {
        let (mut handle, sender) = JoinHandle::<u32>::pending();
        drop(sender);
        assert!(handle.is_finished());
        assert!(panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut handle))).is_err());
    }

    #[test]
    fn spawn_runs_to_completion() {
        let q = Queue::default();
        let mut h = spawn_with(async { 3 + 4 }, 8, q.sched());
        assert_eq!(q.run_all(), 1);
        assert_eq!(poll_now(&mut h), Poll::Ready(7));
    }

    /// Bug 2: Pending without a self-wake must not reschedule, even with budget 1.
    #[test]
    fn budget_one_pending_does_not_spin() {
        let q = Queue::default();
        let gate = Arc::new((AtomicBool::new(false), Mutex::new(None)));
        let mut h = spawn_with(Gate(Arc::clone(&gate)), 1, q.sched());
        assert_eq!(q.run_all(), 1);
        assert_eq!(q.run_all(), 0, "idle task must not be rescheduled");
        gate.0.store(true, Ordering::SeqCst);
        lock(&gate.1).take().unwrap().wake();
        assert_eq!(q.run_all(), 1);
        assert_eq!(poll_now(&mut h), Poll::Ready(()));
    }

    /// Bug 2: waking an idle task N times queues one job; wakes after completion are no-ops.
    #[test]
    fn wakes_coalesce_and_complete_is_terminal() {
        let q = Queue::default();
        let gate = Arc::new((AtomicBool::new(false), Mutex::new(None)));
        let _h = spawn_with(Gate(Arc::clone(&gate)), 4, q.sched());
        q.run_all();
        let w = lock(&gate.1).clone().unwrap();
        let before = q.scheduled();
        for _ in 0..10 {
            w.wake_by_ref();
        }
        assert_eq!(q.scheduled(), before + 1);
        gate.0.store(true, Ordering::SeqCst);
        q.run_all();
        w.wake_by_ref();
        assert_eq!(
            q.scheduled(),
            before + 1,
            "wake after completion is a no-op"
        );
    }

    /// Self-waking task yields to the queue once the budget is spent.
    #[test]
    fn budget_yields_self_waking_task() {
        let q = Queue::default();
        let polls = Arc::new(AtomicUsize::new(0));
        let p = Arc::clone(&polls);
        let mut h = spawn_with(
            std::future::poll_fn(move |cx| {
                if p.fetch_add(1, Ordering::SeqCst) == 9 {
                    return Poll::Ready(());
                }
                cx.waker().wake_by_ref();
                Poll::Pending
            }),
            3,
            q.sched(),
        );
        // 10 polls at 3 per run → 4 runs.
        assert_eq!(q.run_all(), 4);
        assert_eq!(poll_now(&mut h), Poll::Ready(()));
    }

    /// Bug 3: a panicking task resolves its JoinHandle by resuming the panic.
    #[test]
    fn panic_propagates_to_join() {
        let q = Queue::default();
        let mut h = spawn_with(async { panic!("boom") }, 4, q.sched());
        q.run_all();
        assert!(h.is_finished());
        let err = panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).unwrap_err();
        assert_eq!(err.downcast_ref::<&str>(), Some(&"boom"));
    }

    /// Bug 3: a dropped (never run) task resolves as cancelled, not hang.
    #[test]
    fn dropped_runnable_cancels() {
        let mut h = spawn_with(async { 1 }, 4, drop);
        assert!(h.is_finished());
        assert!(panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).is_err());
    }

    #[test]
    fn poll_after_ready_panics() {
        let q = Queue::default();
        let mut h = spawn_with(async { 1 }, 4, q.sched());
        q.run_all();
        assert_eq!(poll_now(&mut h), Poll::Ready(1));
        assert!(panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).is_err());
    }

    /// Bug 4: ≥3 pending local tasks woken in any order all make progress.
    #[test]
    #[cfg_attr(miri, ignore = "OS park FFI")]
    fn local_set_many_pending_tasks() {
        let set = LocalSet::new();
        let gates: Vec<_> = (0..4)
            .map(|_| Arc::new((AtomicBool::new(false), Mutex::new(None))))
            .collect();
        let handles: Vec<_> = gates
            .iter()
            .map(|g| set.spawn_local(Gate(Arc::clone(g))))
            .collect();
        let opener = gates;
        let out = set.block_on(async move {
            // Let every task register, then open gates last-to-first from another thread.
            crate::task::tests::yield_now().await;
            std::thread::spawn(move || {
                for g in opener.iter().rev() {
                    g.0.store(true, Ordering::SeqCst);
                    if let Some(w) = lock(&g.1).take() {
                        w.wake();
                    }
                }
            });
            let mut sum = 0;
            for h in handles {
                h.await;
                sum += 1;
            }
            sum
        });
        assert_eq!(out, 4);
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS park FFI")]
    fn local_enter_restores_on_panic() {
        let set = LocalSet::new();
        let r = panic::catch_unwind(AssertUnwindSafe(|| set.enter(|| panic!("x"))));
        assert!(r.is_err());
        assert!(LOCAL.with(|l| l.borrow().is_none()));
    }

    pub(super) async fn yield_now() {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }
}
