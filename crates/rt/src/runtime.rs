//! Intent-oriented [`Runtime`] / [`Handle`] / [`Builder`].

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use qos::Qos;

use crate::block_on;
use crate::platform;
use crate::task::JoinHandle;

/// Process-scoped (or handle-scoped) async driver.
#[derive(Clone)]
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
    pub concurrency_hint: Option<NonZeroUsize>,
    pub blocking_concurrency: Option<NonZeroUsize>,
    pub worker_floor: Option<NonZeroUsize>,
    pub worker_ceiling: Option<NonZeroUsize>,
    pub idle_timeout: Option<Duration>,
    pub poll_budget: u32,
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

    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.handle.enter(|| block_on(future))
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        // Routes through the handle’s PlatformRuntime (not the process global).
        self.handle.spawn(future)
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.handle.spawn_blocking(f)
    }

    /// Scheduling class applied when submitting work.
    pub fn qos(&self) -> Qos {
        self.handle.inner.qos
    }

    /// Soft parallelism hint forwarded to the OS pool where supported.
    pub fn concurrency_hint(&self) -> Option<NonZeroUsize> {
        self.handle.inner.concurrency_hint
    }

    /// Bound for long-running / blocking callbacks.
    pub fn blocking_concurrency(&self) -> Option<NonZeroUsize> {
        self.handle.inner.blocking_concurrency
    }

    /// Warm worker floor (Windows / Linux).
    pub fn worker_floor(&self) -> Option<NonZeroUsize> {
        self.handle.inner.worker_floor
    }

    /// Soft worker ceiling.
    pub fn worker_ceiling(&self) -> Option<NonZeroUsize> {
        self.handle.inner.worker_ceiling
    }

    /// Idle shrink grace where the pool supports it.
    pub fn idle_timeout(&self) -> Option<Duration> {
        self.handle.inner.idle_timeout
    }

    /// Cooperative poll budget before yielding to the OS scheduler.
    pub fn poll_budget(&self) -> u32 {
        self.handle.inner.poll_budget
    }

    /// Platform-specific runtime state (queues, pools, affinity).
    pub fn platform(&self) -> &platform::PlatformRuntime {
        &self.handle.inner.platform
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Handle {
    pub fn current() -> Self {
        try_current().unwrap_or_else(|| Runtime::new().handle())
    }

    /// Active handle from [`Handle::enter`] / [`Runtime::block_on`], if any.
    pub fn try_current() -> Option<Self> {
        try_current()
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.enter(|| self.inner.platform.spawn(future))
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.enter(|| self.inner.platform.spawn_blocking(f))
    }

    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        CURRENT.with(|c| {
            let prev = c.replace(Some(self.clone()));
            let out = f();
            c.replace(prev);
            out
        })
    }
}

fn try_current() -> Option<Handle> {
    CURRENT.with(|c| c.borrow().clone())
}

std::thread_local! {
    static CURRENT: std::cell::RefCell<Option<Handle>> = const { std::cell::RefCell::new(None) };
}

/// Intent-oriented builder. OS-only knobs live under [`Builder::platform`].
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
            platform: platform::PlatformBuilder::new(),
        }
    }

    /// Scheduling class (`qos` crate) mapped onto GCD / TP / nice.
    pub fn qos(mut self, qos: Qos) -> Self {
        self.qos = qos;
        self
    }

    /// Soft expected parallelism; OS sizes workers (GCD target / TP max / steal width).
    pub fn concurrency_hint(mut self, n: NonZeroUsize) -> Self {
        self.concurrency_hint = Some(n);
        self
    }

    /// Bound for long-running / blocking callbacks.
    pub fn blocking_concurrency(mut self, n: NonZeroUsize) -> Self {
        self.blocking_concurrency = Some(n);
        self
    }

    /// Warm worker floor where the OS exposes min pool size (Windows / Linux).
    pub fn worker_floor(mut self, n: NonZeroUsize) -> Self {
        self.worker_floor = Some(n);
        self
    }

    /// Soft ceiling for workers where the OS exposes max pool size.
    pub fn worker_ceiling(mut self, n: NonZeroUsize) -> Self {
        self.worker_ceiling = Some(n);
        self
    }

    /// Idle shrink grace where the pool supports it.
    pub fn idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = Some(d);
        self
    }

    /// Cooperative poll steps before yielding back to the OS scheduler.
    pub fn poll_budget(mut self, n: u32) -> Self {
        self.poll_budget = n.max(1);
        self
    }

    /// Raw / OS-only options (affinity, private queues, uring flags, …).
    pub fn platform(
        mut self,
        f: impl FnOnce(platform::PlatformBuilder) -> platform::PlatformBuilder,
    ) -> Self {
        self.platform = f(self.platform);
        self
    }

    pub fn build(self) -> Runtime {
        let platform = platform::PlatformRuntime::build(&self);
        let inner = Arc::new(RuntimeInner {
            qos: self.qos,
            concurrency_hint: self.concurrency_hint,
            blocking_concurrency: self.blocking_concurrency,
            worker_floor: self.worker_floor,
            worker_ceiling: self.worker_ceiling,
            idle_timeout: self.idle_timeout,
            poll_budget: self.poll_budget,
            platform,
        });
        Runtime {
            handle: Handle { inner },
        }
    }
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}
