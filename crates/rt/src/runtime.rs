//! Intent-oriented [`Runtime`] / [`Builder`], and the shared handle that
//! tasks, timers and wake batches use to reach their runtime.

use std::cell::Cell;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use qos::Qos;

use crate::platform::{self, Scheduler};
#[cfg(windows)]
use crate::task::WorkerPool;
use crate::task::{self, Blocking, JoinHandle, Runnable, Schedule};

/// Polls in a row a self-waking task gets before yielding its worker.
const POLL_BUDGET: u32 = 64;
/// Wakes one [`batch_wakes`] batch holds before queueing them under one lock.
const WAKE_BATCH: usize = 64;

/// Owned async runtime. Dropping it closes the runtime: queued tasks are
/// cancelled, and so is every other task the next time it is woken (its
/// future drops, its [`JoinHandle`] resolves as cancelled). A task of the
/// closed runtime that spawns gets a cancelled task back.
///
/// A task pending with no wake to come keeps its future until its wakers
/// drop, and its `JoinHandle` stays pending: cancel such tasks with
/// [`JoinHandle::abort`]. (Tracking every pending task so shutdown could
/// reach it costs a shared lock per sleep-and-finish task.)
pub struct Runtime {
    handle: Handle,
}

/// Cheap cloneable reference to a runtime: what each task carries, so a
/// spawn from inside a task stays on the task's runtime.
#[derive(Clone)]
pub(crate) struct Handle {
    pub(crate) inner: Arc<RuntimeInner>,
}

pub(crate) struct RuntimeInner {
    pub(crate) qos: Qos,
    closed: AtomicBool,
    pub(crate) sched: platform::OsScheduler,
}

impl Runtime {
    /// Build with smart OS defaults.
    pub fn new() -> Self {
        Builder::new().build()
    }

    #[cfg(test)]
    pub(crate) fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Drive `future` on this thread; [`crate::spawn`] and
    /// [`crate::spawn_blocking`] called from it target this runtime.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let _enter = self.handle.enter_guard();
        crate::run(future)
    }

    /// Spawn `future` onto this runtime's async lane.
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(future)
    }

    /// Run blocking `f` on this runtime's blocking lane.
    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.handle.spawn_blocking(f)
    }

    /// Scheduling class of this runtime's workers.
    #[must_use]
    pub fn qos(&self) -> Qos {
        self.handle.inner.qos
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.handle.inner.closed.store(true, Ordering::Release);
        self.handle.inner.sched.shutdown();
    }
}

impl fmt::Debug for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runtime").field("qos", &self.qos()).finish()
    }
}

thread_local! {
    /// Borrowed pointer to the entered handle; owned by a live [`EnterGuard`].
    static CURRENT: Cell<*const Handle> = const { Cell::new(ptr::null()) };
}

/// Restores the previous current handle on drop (panic-safe, `!Send`).
pub(crate) struct EnterGuard<'a> {
    prev: *const Handle,
    _handle: PhantomData<&'a Handle>,
}

impl Drop for EnterGuard<'_> {
    fn drop(&mut self) {
        CURRENT.set(self.prev);
    }
}

/// The entered handle, if any.
fn entered<'a>() -> Option<&'a Handle> {
    // SAFETY: a non-null pointer is borrowed from a live `EnterGuard` on this
    // thread, which outlives every caller's use (callers never hold it across
    // a guard drop).
    unsafe { CURRENT.get().as_ref() }
}

/// Run `f` with the entered handle, or the process default runtime.
pub(crate) fn with_current<R>(f: impl FnOnce(&Handle) -> R) -> R {
    f(entered().unwrap_or_else(default_handle))
}

/// Wakes deferred by [`batch_wakes`] on this thread, all for one runtime.
struct WakeBatch {
    handle: Option<Handle>,
    tasks: [Option<Runnable>; WAKE_BATCH],
    len: usize,
}

thread_local! {
    /// The open batch of this thread's [`batch_wakes`] call, if any.
    static BATCH: Cell<*mut WakeBatch> = const { Cell::new(ptr::null_mut()) };
}

/// Run `f`, an OS callback that may wake many tasks at once (a timer expiry,
/// an I/O completion batch), queueing its wakes onto each runtime in batches
/// of up to [`WAKE_BATCH`] under one lane lock instead of one lock per wake.
/// The batch adapts to the burst: a lone wake is queued when `f` returns, a
/// burst of thousands costs one lock per 64. Wakes from inside a worker turn
/// keep using the LIFO slot. A nested call (timer expiries inside an epoll
/// batch) joins the open batch. Flushed on unwind too. Alarms left
/// without sleeps are disarmed once, when `f` returns
/// ([`crate::time::defer_disarm`]).
pub(crate) fn batch_wakes<R>(f: impl FnOnce() -> R) -> R {
    let f = || crate::time::defer_disarm(f);
    if !BATCH.get().is_null() {
        return f();
    }
    let mut batch = WakeBatch::new();
    // Every access goes through this one pointer (the TLS copy included).
    let b = &raw mut batch;
    let _close = Close(b, BATCH.replace(b));
    f()
}

/// Flushes the open batch (also on unwind) and restores the previous batch
/// pointer.
struct Close(*mut WakeBatch, *mut WakeBatch);

impl Drop for Close {
    fn drop(&mut self) {
        // SAFETY: the batch outlives this guard (declared before it).
        unsafe { flush(self.0) };
        BATCH.set(self.1);
    }
}

impl WakeBatch {
    const fn new() -> Self {
        Self {
            handle: None,
            tasks: [const { None }; WAKE_BATCH],
            len: 0,
        }
    }
}

/// The threads waiting on an OS queue (an I/O completion port) that may run
/// a task they woke themselves, as long as one of them stays waiting.
#[cfg(windows)]
pub(crate) trait Waiters: WorkerPool + Sync {
    /// Whether this thread may run a task now: it leaves the waiters, and
    /// another one is (or starts) waiting in its place. `false`: queue it.
    fn admit(&self) -> bool;
    /// The task [`admit`](Self::admit) let this thread run returned.
    fn release(&self);
}

/// [`batch_wakes`] for a thread of `waiters` (an I/O completion port's): the
/// first task of the batch still open when `f` returns (a burst of more than
/// one batch's worth has queued the earlier ones) is not queued but, once the
/// rest are, run here as one worker turn if [`Waiters::admit`] lets it. A lone
/// readiness wake then costs no thread hand-off; a burst still fans out to
/// the async lane, so no task waits behind another's poll. If `f` unwinds,
/// every task is queued and none runs here.
#[cfg(windows)]
pub(crate) fn run_first<R>(waiters: &'static dyn Waiters, f: impl FnOnce() -> R) -> R {
    let f = || crate::time::defer_disarm(f);
    if !BATCH.get().is_null() {
        return f();
    }
    let mut batch = WakeBatch::new();
    // Every access goes through this one pointer (the TLS copy included).
    let b = &raw mut batch;
    let close = Close(b, BATCH.replace(b));
    let out = f();
    // SAFETY: the open batch; no other reference to it is live here.
    let first = unsafe {
        let b = &mut *b;
        let task = b.tasks[0].take();
        // A lone wake moves the batch's handle out: no lane lock, no count.
        let handle = if b.len == 1 {
            b.len = 0;
            b.handle.take()
        } else {
            b.handle.clone()
        };
        handle.zip(task)
    };
    drop(close);
    if let Some((handle, task)) = first {
        run_here(waiters, &handle, task);
    }
    out
}

/// Run `task` (of `handle`'s runtime) as a worker turn of `waiters` on this
/// thread if they admit it and the runtime runs at this thread's class
/// (`Default`); else queue it on its lane, whose threads carry the class
/// (switching per turn would cost two syscalls, the hop saved).
#[cfg(windows)]
fn run_here(waiters: &'static dyn Waiters, handle: &Handle, task: Runnable) {
    /// Releases the admission, also on unwind.
    struct Release(&'static dyn Waiters);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    if handle.inner.qos != Qos::Default || !waiters.admit() {
        return handle.inner.sched.schedule(task);
    }
    let _release = Release(waiters);
    task::run_turn(task, waiters);
}

/// Queue `b`'s tasks on their runtime, leaving `b` empty. Wakes the scheduler
/// triggers meanwhile (a cancelled task's drop waking another) bypass it.
///
/// # Safety
/// `b` is this thread's open batch.
unsafe fn flush(b: *mut WakeBatch) {
    let open = BATCH.replace(ptr::null_mut());
    // SAFETY: per the contract; with `BATCH` cleared nothing else reaches `b`.
    let b = unsafe { &mut *b };
    if let Some(h) = b.handle.take() {
        let len = std::mem::take(&mut b.len);
        h.inner
            .sched
            .schedule_batch(b.tasks[..len].iter_mut().filter_map(Option::take));
    }
    BATCH.set(open);
}

/// Queue `task` in this thread's open wake batch; returns it if there is none.
fn defer(handle: &Handle, task: Runnable) -> Option<Runnable> {
    let b = BATCH.get();
    if b.is_null() {
        return Some(task);
    }
    loop {
        // SAFETY: `b` is this thread's open batch; the borrow ends before `flush`.
        unsafe {
            let b = &mut *b;
            let other = b
                .handle
                .as_ref()
                .is_some_and(|h| !Arc::ptr_eq(&h.inner, &handle.inner));
            if !other && b.len < WAKE_BATCH {
                b.handle.get_or_insert_with(|| handle.clone());
                b.tasks[b.len] = Some(task);
                b.len += 1;
                return None;
            }
        }
        // Full, or another runtime's: make room.
        // SAFETY: as above.
        unsafe { flush(b) };
    }
}

/// [`Qos`] of the entered runtime (timers and I/O sources inherit it).
pub(crate) fn current_qos() -> Qos {
    entered().map_or(Qos::Default, |h| h.inner.qos)
}

/// Process-wide default runtime: built once on first use, workers start lazily.
fn default_handle() -> &'static Handle {
    static DEFAULT: OnceLock<Handle> = OnceLock::new();
    DEFAULT.get_or_init(|| Builder::new().build_handle())
}

impl Handle {
    /// Spawn `future` onto this runtime's async lane.
    pub(crate) fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (task, join) = task::new(future, self.clone());
        if let Some(task) = self.offer(task) {
            self.inner.sched.spawn(task);
        }
        join
    }

    /// Run blocking `f` on this runtime's blocking lane.
    pub(crate) fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (task, join) = task::new(Blocking::new(f), self.clone());
        self.inner.sched.schedule_blocking(task);
        join
    }

    /// From a task of this runtime inside a worker turn: the LIFO slot.
    /// Returns what still needs queueing.
    fn offer(&self, task: Runnable) -> Option<Runnable> {
        if entered().is_some_and(|h| Arc::ptr_eq(&h.inner, &self.inner)) {
            task::offer(task, Arc::as_ptr(&self.inner).cast())
        } else {
            Some(task)
        }
    }

    pub(crate) fn enter_guard(&self) -> EnterGuard<'_> {
        EnterGuard {
            prev: CURRENT.replace(self),
            _handle: PhantomData,
        }
    }
}

impl Schedule for Handle {
    fn schedule(&self, task: Runnable) {
        if let Some(task) = self.offer(task).and_then(|t| defer(self, t)) {
            self.inner.sched.schedule(task);
        }
    }

    fn requeue(&self, task: Runnable) {
        self.inner.sched.schedule(task);
    }

    fn budget(&self) -> u32 {
        POLL_BUDGET
    }

    fn handle(&self) -> Option<&Handle> {
        Some(self)
    }

    fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Handle")
            .field("qos", &self.inner.qos)
            .finish()
    }
}

/// Intent-oriented builder. Each knob names the OSes that honor it; OS-only
/// knobs are `cfg`-gated (GCD sizes its own blocking pool, so Apple targets
/// omit `blocking_concurrency`).
#[derive(Debug, Clone)]
pub struct Builder {
    pub(crate) qos: Qos,
    #[cfg(not(target_vendor = "apple"))]
    pub(crate) blocking_concurrency: Option<NonZeroUsize>,
    pub(crate) worker_ceiling: Option<NonZeroUsize>,
}

impl Builder {
    /// Smart OS defaults: [`Qos::Default`], lazily started workers.
    pub fn new() -> Self {
        Self {
            qos: Qos::default(),
            #[cfg(not(target_vendor = "apple"))]
            blocking_concurrency: None,
            worker_ceiling: None,
        }
    }

    /// Scheduling class of workers, timers and I/O sources (all OSes).
    #[must_use]
    pub fn qos(mut self, qos: Qos) -> Self {
        self.qos = qos;
        self
    }

    /// Max concurrent blocking jobs (Windows, Linux, Android; GCD autoscales).
    #[cfg(not(target_vendor = "apple"))]
    #[must_use]
    pub fn blocking_concurrency(mut self, n: NonZeroUsize) -> Self {
        self.blocking_concurrency = Some(n);
        self
    }

    /// Max async workers (all OSes). Default: available parallelism. A worker
    /// blocked inside a task ([`crate::run`], [`Runtime::block_on`]) does not
    /// count while it waits, so a stand-in can run the tasks it waits for.
    #[must_use]
    pub fn worker_ceiling(mut self, n: NonZeroUsize) -> Self {
        self.worker_ceiling = Some(n);
        self
    }

    /// The async lane's worker cap: [`Self::worker_ceiling`], else the
    /// available parallelism.
    pub(crate) fn workers(&self) -> usize {
        self.worker_ceiling.map_or_else(
            || std::thread::available_parallelism().map_or(4, NonZeroUsize::get),
            NonZeroUsize::get,
        )
    }

    /// Start the runtime.
    pub fn build(self) -> Runtime {
        Runtime {
            handle: self.build_handle(),
        }
    }

    fn build_handle(self) -> Handle {
        Handle {
            inner: Arc::new(RuntimeInner {
                qos: self.qos,
                closed: AtomicBool::new(false),
                sched: platform::OsScheduler::new(&self),
            }),
        }
    }
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fallback runtime is one process-global instance.
    #[test]
    fn current_falls_back_to_single_default() {
        let a = with_current(Handle::clone);
        let b = with_current(Handle::clone);
        assert!(Arc::ptr_eq(&a.inner, &b.inner), "one default runtime");
        assert!(entered().is_none(), "nothing entered");
    }

    /// Entering restores TLS on unwind.
    #[test]
    fn enter_is_panic_safe() {
        let rt = Builder::new().build();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.block_on(async { panic!("x") })
        }));
        assert!(r.is_err(), "panic propagates");
        assert!(entered().is_none(), "TLS restored");
    }

    /// Wakes deferred by `batch_wakes` all run: across a batch overflow and
    /// alternating runtimes (each switch flushes).
    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn batch_wakes_queues_every_wake() {
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;
        use std::task::{Poll, Waker};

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
        for j in joins {
            crate::run(j);
        }
        assert_eq!(
            done.load(Ordering::Relaxed),
            TASKS,
            "every deferred wake ran"
        );
        assert!(BATCH.get().is_null(), "batch closed");
    }

    /// An unwinding port batch queues its wakes and runs none of them on the
    /// unwinding thread.
    #[test]
    #[cfg(windows)]
    fn run_first_runs_nothing_while_unwinding() {
        use std::sync::Mutex;
        use std::task::{Poll, Waker};

        struct Refuse;
        impl WorkerPool for Refuse {
            fn block(&self) {}
            fn unblock(&self) {}
        }
        impl Waiters for Refuse {
            fn admit(&self) -> bool {
                panic!("a task ran while its batch unwound");
            }
            fn release(&self) {}
        }
        static REFUSE: Refuse = Refuse;

        let rt = Runtime::new();
        let go = Arc::new(AtomicBool::new(false));
        let parked = Arc::new(Mutex::new(None::<Waker>));
        let (g, p) = (Arc::clone(&go), Arc::clone(&parked));
        let join = rt.spawn(std::future::poll_fn(move |cx| {
            if g.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            *p.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }));
        let waker = loop {
            if let Some(w) = parked.lock().unwrap().take() {
                break w;
            }
            std::thread::yield_now();
        };
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_first(&REFUSE, || {
                go.store(true, Ordering::Release);
                waker.wake();
                panic!("batch failed (expected by this test)");
            });
        }));
        assert!(unwound.is_err(), "the batch's panic propagates");
        crate::run(join);
        assert!(BATCH.get().is_null(), "batch closed");
    }

    /// A task of a dropped runtime that spawns gets a cancelled task back.
    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn spawn_after_shutdown_is_cancelled() {
        let rt = Runtime::new();
        let h = rt.handle().clone();
        drop(rt);
        assert!(h.spawn(async { 1 }).is_finished(), "cancelled at once");
    }

    /// `block_on` of another runtime inside a task: what its future spawns
    /// runs on that runtime's workers, not in the interrupted turn's slot.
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

    /// Tasks see their own runtime, so nested spawns stay on it.
    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn nested_spawn_stays_on_runtime() {
        let rt = Builder::new().build();
        let inner = Arc::clone(&rt.handle().inner);
        let same = rt.block_on(
            rt.spawn(async { crate::spawn(async { with_current(Handle::clone) }).await }),
        );
        assert!(
            Arc::ptr_eq(&same.inner, &inner),
            "nested spawn on the same runtime"
        );
    }
}
