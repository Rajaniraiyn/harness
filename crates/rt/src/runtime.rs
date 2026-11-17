//! Intent-oriented [`Runtime`] / [`Handle`] / [`Builder`].

use std::cell::Cell;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use qos::Qos;

use crate::platform::{self, Scheduler};
use crate::task::{self, Blocking, JoinHandle, Runnable, Schedule};

/// Polls in a row a self-waking task gets before yielding its worker.
const DEFAULT_POLL_BUDGET: u32 = 64;

/// Owned async runtime. Dropping it shuts down its workers and cancels queued
/// tasks; outstanding [`Handle`]s then spawn into a closed runtime (tasks are
/// cancelled).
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
        if let Some(task) = self.offer(task) {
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
/// knobs are `cfg`-gated.
#[derive(Debug, Clone)]
pub struct Builder {
    pub(crate) qos: Qos,
    pub(crate) blocking_concurrency: Option<NonZeroUsize>,
    pub(crate) worker_floor: Option<NonZeroUsize>,
    pub(crate) worker_ceiling: Option<NonZeroUsize>,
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
            blocking_concurrency: None,
            worker_floor: None,
            worker_ceiling: None,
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
    #[must_use]
    pub fn blocking_concurrency(mut self, n: NonZeroUsize) -> Self {
        self.blocking_concurrency = Some(n);
        self
    }

    /// Async workers kept alive while idle (Windows, Linux, Android). Default 0: start lazily.
    #[must_use]
    pub fn worker_floor(mut self, n: NonZeroUsize) -> Self {
        self.worker_floor = Some(n);
        self
    }

    /// Max async workers (Windows, Linux, Android). Default: available parallelism.
    #[must_use]
    pub fn worker_ceiling(mut self, n: NonZeroUsize) -> Self {
        self.worker_ceiling = Some(n);
        self
    }

    /// How long an idle worker above the floor lingers (Linux, Android; the
    /// Windows pool and GCD manage this themselves).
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
