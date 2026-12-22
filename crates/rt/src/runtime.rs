//! [`Runtime`] / [`Builder`], and the shared [`Handle`] that tasks, timers
//! and wake batches use to reach their runtime.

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
pub(crate) const WAKE_BATCH: usize = 64;

/// An owned runtime on the OS scheduler. Dropping it closes the runtime:
/// queued tasks are cancelled, and so is every other task the next time it
/// is woken (its future drops, its [`JoinHandle`] resolves as cancelled). A
/// task of a closed runtime that spawns gets a cancelled task back.
///
/// A task pending with no wake to come keeps its future until its wakers
/// drop, and its `JoinHandle` stays pending: cancel such tasks with
/// [`JoinHandle::abort`]. (Tracking every task so shutdown could reach it
/// would cost a shared lock per task.)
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
    /// Build with the OS defaults ([`Builder::new`]).
    pub fn new() -> Self {
        Builder::new().build()
    }

    #[cfg(test)]
    pub(crate) fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Drive `future` on this thread; [`crate::spawn`] and
    /// [`crate::spawn_blocking`] called from it target this runtime.
    ///
    /// # Panics
    /// Inside a simulation ([`crate::sim`]): parking would stall it.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        #[cfg(feature = "sim")]
        crate::sim::forbid_blocking("Runtime::block_on");
        let _enter = self.handle.enter_guard();
        crate::park_on(future)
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

    /// Scheduling class of this runtime's workers, timers and I/O.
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

/// [`Qos`] of the entered runtime (timers and I/O sources inherit it).
pub(crate) fn current_qos() -> Qos {
    entered().map_or(Qos::Default, |h| h.inner.qos)
}

/// Process-wide default runtime: built once on first use, workers start lazily.
fn default_handle() -> &'static Handle {
    static DEFAULT: OnceLock<Handle> = OnceLock::new();
    DEFAULT.get_or_init(|| Builder::new().build_handle())
}

// ---------------------------------------------------------------------------
// Wake batches
// ---------------------------------------------------------------------------

/// Wakes deferred by [`batch_wakes`] on this thread, all for one runtime.
struct WakeBatch {
    handle: Option<Handle>,
    tasks: [Option<Runnable>; WAKE_BATCH],
    len: usize,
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

thread_local! {
    /// The open batch of this thread's [`batch_wakes`] call, if any.
    static BATCH: Cell<*mut WakeBatch> = const { Cell::new(ptr::null_mut()) };
}

/// Run `f`, an OS callback that may wake many tasks at once (a timer expiry,
/// an I/O event batch), queueing its wakes onto each runtime in batches of
/// up to [`WAKE_BATCH`] under one lane lock instead of one lock per wake. A
/// lone wake is queued when `f` returns; a burst of thousands costs one lock
/// per 64. Wakes from inside a worker turn keep using the LIFO slot. A
/// nested call joins the open batch. Flushed on unwind too.
pub(crate) fn batch_wakes<R>(f: impl FnOnce() -> R) -> R {
    if !BATCH.get().is_null() {
        return f();
    }
    let mut batch = WakeBatch::new();
    // Every access goes through this one pointer (the TLS copy included).
    let b = &raw mut batch;
    let _close = Close(b, BATCH.replace(b));
    f()
}

/// Flushes the open batch (also on unwind) and restores the previous pointer.
struct Close(*mut WakeBatch, *mut WakeBatch);

impl Drop for Close {
    fn drop(&mut self) {
        // SAFETY: the batch outlives this guard (declared before it).
        unsafe { flush(self.0) };
        BATCH.set(self.1);
    }
}

/// Queue `b`'s tasks on their runtime, leaving `b` empty. Wakes the
/// scheduler triggers meanwhile (a cancelled task's drop waking another)
/// bypass the batch.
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
        {
            // SAFETY: `b` is this thread's open batch; the borrow ends before `flush`.
            let batch = unsafe { &mut *b };
            let other = batch
                .handle
                .as_ref()
                .is_some_and(|h| !Arc::ptr_eq(&h.inner, &handle.inner));
            if !other && batch.len < WAKE_BATCH {
                batch.handle.get_or_insert_with(|| handle.clone());
                batch.tasks[batch.len] = Some(task);
                batch.len += 1;
                return None;
            }
        }
        // Full, or another runtime's: make room.
        // SAFETY: as above.
        unsafe { flush(b) };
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
/// first task of the batch still open when `f` returns is not queued but,
/// once the rest are, run here as one worker turn if [`Waiters::admit`]
/// lets it. A lone readiness wake then costs no thread hand-off; a burst
/// still fans out to the async lane. If `f` unwinds, every task is queued
/// and none runs here.
#[cfg(windows)]
pub(crate) fn run_first<R>(waiters: &'static dyn Waiters, f: impl FnOnce() -> R) -> R {
    if !BATCH.get().is_null() {
        return f();
    }
    let mut batch = WakeBatch::new();
    let b = &raw mut batch;
    let close = Close(b, BATCH.replace(b));
    let out = f();
    let first = {
        // SAFETY: the open batch; no other reference to it is live here.
        let b = unsafe { &mut *b };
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
/// (`Default`); else queue it on its lane, whose threads carry the class.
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

/// Runtime builder. Each knob names the OSes that honour it; OS-only knobs
/// are `cfg`-gated (GCD sizes its own blocking pool, so Apple targets omit
/// `blocking_concurrency`).
#[derive(Debug, Clone)]
pub struct Builder {
    pub(crate) qos: Qos,
    #[cfg(not(target_vendor = "apple"))]
    pub(crate) blocking_concurrency: Option<NonZeroUsize>,
    pub(crate) worker_ceiling: Option<NonZeroUsize>,
}

impl Builder {
    /// OS defaults: [`Qos::Default`], lazily started workers.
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
    /// Default: 512 on Linux, the OS pool's own limit on Windows.
    #[cfg(not(target_vendor = "apple"))]
    #[must_use]
    pub fn blocking_concurrency(mut self, n: NonZeroUsize) -> Self {
        self.blocking_concurrency = Some(n);
        self
    }

    /// Max async workers (all OSes). Default: the CPUs this process may run
    /// on (on Linux its affinity mask; a cgroup quota does not lower it). A worker
    /// blocked inside a task ([`crate::run`], [`Runtime::block_on`]) does not
    /// count while it waits, so a stand-in can run the tasks it waits for.
    #[must_use]
    pub fn worker_ceiling(mut self, n: NonZeroUsize) -> Self {
        self.worker_ceiling = Some(n);
        self
    }

    /// The async lane's worker cap.
    pub(crate) fn workers(&self) -> usize {
        self.worker_ceiling
            .map_or_else(|| cpus().unwrap_or(4), NonZeroUsize::get)
    }

    /// Start the runtime (no threads start until work arrives).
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

/// The CPUs this process may run on. On Linux one syscall: std's
/// `available_parallelism` also reads and parses the cgroup files, which is
/// work (and code) before the first frame.
fn cpus() -> Option<usize> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let set = rustix::thread::sched_getaffinity(None).ok()?;
        usize::try_from(set.count()).ok().filter(|&n| n > 0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        std::thread::available_parallelism()
            .ok()
            .map(NonZeroUsize::get)
    }
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
