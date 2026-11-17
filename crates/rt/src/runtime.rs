//! Intent-oriented [`Runtime`] / [`Handle`] / [`Builder`].

use std::cell::Cell;
use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use qos::Qos;

use crate::platform;
use crate::task::JoinHandle;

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
    pub qos: Qos,
    pub(crate) platform: platform::PlatformRuntime,
}

impl Runtime {
    /// Build with smart OS defaults.
    pub fn new() -> Self {
        Builder::new().build()
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// Drive `future` on this thread with this runtime as [`Handle::current`].
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let _enter = self.handle.enter_guard();
        crate::run(future)
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(future)
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.handle.spawn_blocking(f)
    }

    /// Scheduling class of this runtime's workers.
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
        self.handle.inner.platform.shutdown();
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

/// Run `f` with the entered handle, or the process default runtime.
pub(crate) fn with_current<R>(f: impl FnOnce(&Handle) -> R) -> R {
    let p = CURRENT.get();
    // SAFETY: a non-null pointer is borrowed from a live `EnterGuard` on this
    // thread, which outlives this call.
    match unsafe { p.as_ref() } {
        Some(h) => f(h),
        None => f(default_handle()),
    }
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
        let p = CURRENT.get();
        // SAFETY: see `with_current`.
        unsafe { p.as_ref() }.cloned()
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let _enter = self.enter_guard();
        self.inner.platform.spawn(future)
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let _enter = self.enter_guard();
        self.inner.platform.spawn_blocking(f)
    }

    /// Make this the current handle for the duration of `f` (restored on unwind).
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        let _enter = self.enter_guard();
        f()
    }

    pub(crate) fn enter_guard(&self) -> EnterGuard<'_> {
        EnterGuard {
            prev: CURRENT.replace(self),
            _handle: PhantomData,
        }
    }
}

/// Intent-oriented builder. OS-only knobs live under [`Builder::os`].
pub struct Builder {
    pub(crate) qos: Qos,
    pub(crate) concurrency_hint: Option<NonZeroUsize>,
    pub(crate) blocking_concurrency: Option<NonZeroUsize>,
    pub(crate) worker_floor: Option<NonZeroUsize>,
    pub(crate) worker_ceiling: Option<NonZeroUsize>,
    pub(crate) idle_timeout: Option<Duration>,
    pub(crate) poll_budget: u32,
    pub(crate) platform: platform::PlatformBuilder,
}

impl Builder {
    pub fn new() -> Self {
        Self {
            qos: Qos::default(),
            concurrency_hint: None,
            blocking_concurrency: None,
            worker_floor: None,
            worker_ceiling: None,
            idle_timeout: None,
            poll_budget: crate::util::DEFAULT_POLL_BUDGET,
            platform: platform::PlatformBuilder::default(),
        }
    }

    /// Scheduling class (`qos` crate), applied once per worker / queue.
    pub fn qos(mut self, qos: Qos) -> Self {
        self.qos = qos;
        self
    }

    /// Soft expected parallelism; OS sizes workers (GCD target / TP max / pool width).
    pub fn concurrency_hint(mut self, n: NonZeroUsize) -> Self {
        self.concurrency_hint = Some(n);
        self
    }

    /// Bound for long-running / blocking callbacks.
    pub fn blocking_concurrency(mut self, n: NonZeroUsize) -> Self {
        self.blocking_concurrency = Some(n);
        self
    }

    /// Workers kept alive while idle (Windows / Linux). Default 0: start lazily.
    pub fn worker_floor(mut self, n: NonZeroUsize) -> Self {
        self.worker_floor = Some(n);
        self
    }

    /// Ceiling for async workers where the OS exposes max pool size.
    pub fn worker_ceiling(mut self, n: NonZeroUsize) -> Self {
        self.worker_ceiling = Some(n);
        self
    }

    /// How long an idle worker above the floor lingers before exiting.
    pub fn idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = Some(d);
        self
    }

    /// Polls in a row a self-waking task gets before yielding its worker.
    pub fn poll_budget(mut self, n: u32) -> Self {
        self.poll_budget = n.max(1);
        self
    }

    /// Per-OS knobs ([`crate::os::OsBuilder`]).
    pub fn os(mut self, f: impl FnOnce(crate::os::OsBuilder) -> crate::os::OsBuilder) -> Self {
        self.platform = f(self.platform);
        self
    }

    pub fn build(self) -> Runtime {
        Runtime {
            handle: self.build_handle(),
        }
    }

    fn build_handle(self) -> Handle {
        let platform = platform::PlatformRuntime::build(&self);
        Handle {
            inner: Arc::new(RuntimeInner {
                qos: self.qos,
                platform,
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

    /// Bug 6: the fallback runtime is one process-global instance.
    #[test]
    fn current_falls_back_to_single_default() {
        let a = Handle::current();
        let b = Handle::current();
        assert!(Arc::ptr_eq(&a.inner, &b.inner));
        assert!(Handle::try_current().is_none());
    }

    /// Bug 5: enter restores TLS on unwind.
    #[test]
    fn enter_is_panic_safe() {
        let rt = Builder::new().build();
        let h = rt.handle();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.enter(|| panic!("x"))));
        assert!(r.is_err());
        assert!(Handle::try_current().is_none());
    }

    /// Bug 7: tasks see their own runtime, so nested spawns stay on it.
    #[test]
    #[cfg_attr(miri, ignore = "OS thread pool")]
    fn nested_spawn_stays_on_runtime() {
        let rt = Builder::new().build();
        let inner = Arc::clone(&rt.handle().inner);
        let same = rt.block_on(rt.spawn(async {
            // Nested spawn from inside a task on `rt`.
            crate::spawn(async { Handle::current() }).await
        }));
        assert!(Arc::ptr_eq(&same.inner, &inner));
    }
}
