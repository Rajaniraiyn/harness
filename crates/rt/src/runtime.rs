//! Intent-oriented [`Runtime`] / [`Handle`] / [`Builder`].

use std::cell::Cell;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
#[cfg(not(target_vendor = "apple"))]
use std::num::NonZeroUsize;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::time::Duration;

use qos::Qos;

use crate::platform::{self, Scheduler};
use crate::task::{self, Blocking, JoinHandle, Runnable, Schedule};

/// Polls in a row a self-waking task gets before yielding its worker.
const DEFAULT_POLL_BUDGET: u32 = 64;
/// Wakes one [`batch_wakes`] batch holds before queueing them under one lock.
#[cfg(not(target_vendor = "apple"))]
const WAKE_BATCH: usize = 64;

/// Owned async runtime. Dropping it closes the runtime: queued tasks are
/// cancelled, and so is every other task the next time it is woken (its
/// future drops, its [`JoinHandle`] resolves as cancelled). Outstanding
/// [`Handle`]s then spawn into a closed runtime (tasks are cancelled).
///
/// A task pending with no wake to come keeps its future until its wakers
/// drop, and its `JoinHandle` stays pending: cancel such tasks with
/// [`JoinHandle::abort`]. (Tracking every pending task so shutdown could
/// reach it costs a shared lock per sleep-and-finish task.)
pub struct Runtime {
    handle: Handle,
}

/// Cheap cloneable handle into a [`Runtime`].
#[derive(Clone)]
pub struct Handle {
    pub(crate) inner: Arc<RuntimeInner>,
}

pub(crate) struct RuntimeInner {
    pub(crate) qos: Qos,
    poll_budget: u32,
    closed: AtomicBool,
    pub(crate) sched: platform::OsScheduler,
}

impl Runtime {
    /// Build with smart OS defaults.
    pub fn new() -> Self {
        Builder::new().build()
    }

    /// A handle that spawns onto this runtime.
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// Drive `future` on this thread with this runtime as [`Handle::current`].
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let _enter = self.handle.enter_guard();
        crate::run(future)
    }

    /// [`Handle::spawn`] on this runtime.
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(future)
    }

    /// [`Handle::spawn_blocking`] on this runtime.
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
#[cfg(not(target_vendor = "apple"))]
struct WakeBatch {
    handle: Option<Handle>,
    tasks: [Option<Runnable>; WAKE_BATCH],
    len: usize,
}

#[cfg(not(target_vendor = "apple"))]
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
/// batch) joins the open batch. Flushed on unwind too.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn batch_wakes<R>(f: impl FnOnce() -> R) -> R {
    /// Flushes (also on unwind) and restores the previous batch pointer.
    struct Close(*mut WakeBatch, *mut WakeBatch);
    impl Drop for Close {
        fn drop(&mut self) {
            // SAFETY: the batch outlives this guard (declared before it).
            unsafe { flush(self.0) };
            BATCH.set(self.1);
        }
    }
    if !BATCH.get().is_null() {
        return f();
    }
    let mut batch = WakeBatch {
        handle: None,
        tasks: [const { None }; WAKE_BATCH],
        len: 0,
    };
    // Every access goes through this one pointer (the TLS copy included).
    let b = &raw mut batch;
    let _close = Close(b, BATCH.replace(b));
    f()
}

/// GCD takes one function per task whatever the batch, so batching would
/// only delay wakes: run `f` as is.
#[cfg(target_vendor = "apple")]
#[inline]
pub(crate) fn batch_wakes<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// Queue `b`'s tasks on their runtime, leaving `b` empty. Wakes the scheduler
/// triggers meanwhile (a cancelled task's drop waking another) bypass it.
///
/// # Safety
/// `b` is this thread's open batch.
#[cfg(not(target_vendor = "apple"))]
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

/// No wake batches on GCD ([`batch_wakes`]): the task queues now.
#[cfg(target_vendor = "apple")]
#[inline]
#[expect(
    clippy::unnecessary_wraps,
    reason = "same shape as the batching version"
)]
fn defer(_: &Handle, task: Runnable) -> Option<Runnable> {
    Some(task)
}

/// Queue `task` in this thread's open wake batch; returns it if there is none.
#[cfg(not(target_vendor = "apple"))]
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
    /// Entered handle, else the process-wide default runtime.
    pub fn current() -> Self {
        with_current(Handle::clone)
    }

    /// Handle entered via [`Handle::enter`] / [`Runtime::block_on`] or the
    /// running task's runtime, if any.
    pub fn try_current() -> Option<Self> {
        entered().cloned()
    }

    /// Spawn `future` onto this runtime's async lane.
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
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
    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (task, join) = task::new(Blocking::new(f), self.clone());
        self.inner.sched.schedule_blocking(task);
        join
    }

    /// Make this the current handle for the duration of `f` (restored on unwind).
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        let _enter = self.enter_guard();
        f()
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
        self.inner.poll_budget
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
/// knobs are `cfg`-gated (GCD sizes and retires its own workers, so Apple
/// targets have no sizing knobs).
#[derive(Debug, Clone)]
pub struct Builder {
    pub(crate) qos: Qos,
    #[cfg(not(target_vendor = "apple"))]
    pub(crate) blocking_concurrency: Option<NonZeroUsize>,
    #[cfg(not(target_vendor = "apple"))]
    pub(crate) worker_floor: Option<NonZeroUsize>,
    #[cfg(not(target_vendor = "apple"))]
    pub(crate) worker_ceiling: Option<NonZeroUsize>,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) idle_timeout: Option<Duration>,
    poll_budget: u32,
    #[cfg(windows)]
    pub(crate) private_pool: bool,
    #[cfg(target_vendor = "apple")]
    pub(crate) private_queue: bool,
}

impl Builder {
    /// Smart OS defaults: [`Qos::Default`], lazily started workers.
    pub fn new() -> Self {
        Self {
            qos: Qos::default(),
            #[cfg(not(target_vendor = "apple"))]
            blocking_concurrency: None,
            #[cfg(not(target_vendor = "apple"))]
            worker_floor: None,
            #[cfg(not(target_vendor = "apple"))]
            worker_ceiling: None,
            #[cfg(any(target_os = "linux", target_os = "android"))]
            idle_timeout: None,
            poll_budget: DEFAULT_POLL_BUDGET,
            #[cfg(windows)]
            private_pool: false,
            #[cfg(target_vendor = "apple")]
            private_queue: false,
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

    /// Async workers kept alive while idle (Windows, Linux, Android). Default 0: start lazily.
    #[cfg(not(target_vendor = "apple"))]
    #[must_use]
    pub fn worker_floor(mut self, n: NonZeroUsize) -> Self {
        self.worker_floor = Some(n);
        self
    }

    /// Max async workers (Windows, Linux, Android). Default: available
    /// parallelism. A worker blocked inside a task ([`crate::run`],
    /// [`Runtime::block_on`]) does not count while it waits, so a stand-in
    /// can run the tasks it waits for.
    #[cfg(not(target_vendor = "apple"))]
    #[must_use]
    pub fn worker_ceiling(mut self, n: NonZeroUsize) -> Self {
        self.worker_ceiling = Some(n);
        self
    }

    /// How long an idle worker above the floor lingers (Linux, Android; the
    /// Windows pool and GCD retire their own threads).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[must_use]
    pub fn idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = Some(d);
        self
    }

    /// Polls in a row a self-waking task gets before yielding its worker (all OSes; min 1).
    #[must_use]
    pub fn poll_budget(mut self, n: u32) -> Self {
        self.poll_budget = n.max(1);
        self
    }

    /// Private thread pools even with default settings, isolating the runtime
    /// from other default-pool users (`WinHTTP` / COM callbacks).
    #[cfg(windows)]
    #[must_use]
    pub fn private_pool(mut self) -> Self {
        self.private_pool = true;
        self
    }

    /// Run tasks on a private concurrent queue targeting the runtime-[`Qos`] global queue.
    #[cfg(target_vendor = "apple")]
    #[must_use]
    pub fn private_queue(mut self) -> Self {
        self.private_queue = true;
        self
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
                poll_budget: self.poll_budget,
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
        let a = Handle::current();
        let b = Handle::current();
        assert!(Arc::ptr_eq(&a.inner, &b.inner), "one default runtime");
        assert!(Handle::try_current().is_none(), "nothing entered");
    }

    /// `enter` restores TLS on unwind.
    #[test]
    fn enter_is_panic_safe() {
        let rt = Builder::new().build();
        let h = rt.handle();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.enter(|| panic!("x"))));
        assert!(r.is_err(), "panic propagates");
        assert!(Handle::try_current().is_none(), "TLS restored");
    }

    /// Wakes deferred by `batch_wakes` all run: across a batch overflow and
    /// alternating runtimes (each switch flushes).
    #[test]
    #[cfg(not(target_vendor = "apple"))]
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

    /// Tasks see their own runtime, so nested spawns stay on it.
    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn nested_spawn_stays_on_runtime() {
        let rt = Builder::new().build();
        let inner = Arc::clone(&rt.handle().inner);
        let same = rt.block_on(rt.spawn(async { crate::spawn(async { Handle::current() }).await }));
        assert!(
            Arc::ptr_eq(&same.inner, &inner),
            "nested spawn on the same runtime"
        );
    }
}
