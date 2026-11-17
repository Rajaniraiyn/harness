//! Windows Thread Pool as scheduler (OS steal / autoscale).

use lease::BoxCtx;
use qos::Qos;
use std::ffi::c_void;
use std::future::Future;

use windows_sys::Win32::System::Threading::{
    CloseThreadpool, CloseThreadpoolWork, CreateThreadpoolWork, DestroyThreadpoolEnvironment,
    PTP_CALLBACK_INSTANCE, PTP_POOL, PTP_WORK, SetThreadpoolThreadMaximum,
    SetThreadpoolThreadMinimum, SubmitThreadpoolWork, TP_CALLBACK_ENVIRON_V3,
};

use crate::runtime::Builder;
use crate::task::{self, JoinHandle};
use crate::util::DEFAULT_POLL_BUDGET;

#[derive(Clone, Debug, Default)]
pub struct PlatformBuilder {
    pub min_threads: Option<u32>,
    pub max_threads: Option<u32>,
}

impl PlatformBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn min_threads(mut self, n: u32) -> Self {
        self.min_threads = Some(n);
        self
    }

    pub fn max_threads(mut self, n: u32) -> Self {
        self.max_threads = Some(n);
        self
    }
}

pub struct PlatformRuntime {
    pub pool: ThreadPool,
    pub poll_budget: u32,
    pub qos: Qos,
}

impl PlatformRuntime {
    pub fn build(builder: &Builder) -> Self {
        let mut pool = ThreadPool::default_process();
        let min = builder
            .worker_floor
            .map(|n| n.get() as u32)
            .or(builder.platform.min_threads);
        let max = builder
            .worker_ceiling
            .or(builder.concurrency_hint)
            .map(|n| n.get() as u32)
            .or(builder.platform.max_threads);
        if let Some(min) = min {
            pool.set_min(min);
        }
        if let Some(max) = max {
            pool.set_max(max);
        }
        Self {
            pool,
            poll_budget: builder.poll_budget.max(1),
            qos: builder.qos,
        }
    }
}

pub struct ThreadPool {
    pool: Option<PTP_POOL>,
    env: Option<TP_CALLBACK_ENVIRON_V3>,
}

impl ThreadPool {
    pub fn default_process() -> Self {
        Self {
            pool: None,
            env: None,
        }
    }

    pub fn set_min(&mut self, n: u32) {
        if let Some(p) = self.pool {
            unsafe {
                let _ = SetThreadpoolThreadMinimum(p, n);
            }
        }
    }

    pub fn set_max(&mut self, n: u32) {
        if let Some(p) = self.pool {
            unsafe {
                SetThreadpoolThreadMaximum(p, n);
            }
        }
    }

    pub fn as_raw(&self) -> Option<PTP_POOL> {
        self.pool
    }
}

impl Drop for ThreadPool {
    fn drop(&mut self) {
        // SAFETY: env/pool were created by this type; exclusive ownership.
        unsafe {
            if let Some(mut env) = self.env.take() {
                DestroyThreadpoolEnvironment(&mut env);
            }
            if let Some(p) = self.pool.take() {
                CloseThreadpool(p);
            }
        }
    }
}

// SAFETY: pool handles are process-wide OS objects; API is thread-safe.
unsafe impl Send for ThreadPool {}
unsafe impl Sync for ThreadPool {}

pub fn submit_work<F: FnOnce() + Send + 'static>(f: F) {
    let qos = crate::runtime::Handle::try_current()
        .map(|h| h.inner.qos)
        .unwrap_or_default();
    let boxed = BoxCtx::leak(Box::new(Job { qos, f: Some(f) }));
    // SAFETY: CreateThreadpoolWork + Submit; callback reclaims BoxCtx.
    unsafe {
        let work =
            CreateThreadpoolWork(Some(work_callback::<F>), boxed.cast(), std::ptr::null_mut());
        if work == 0 {
            drop(BoxCtx::from_raw(boxed).reclaim());
            return;
        }
        SubmitThreadpoolWork(work);
        CloseThreadpoolWork(work);
    }
}

struct Job<F> {
    qos: Qos,
    f: Option<F>,
}

/// # Safety
/// `ctx` must be the `BoxCtx::leak` pointer from [`submit_work`].
unsafe extern "system" fn work_callback<F: FnOnce()>(
    _instance: PTP_CALLBACK_INSTANCE,
    ctx: *mut c_void,
    _work: PTP_WORK,
) {
    // SAFETY: matching BoxCtx::leak; TP invokes this once per Submit.
    let mut job = unsafe { BoxCtx::from_raw(ctx.cast::<Job<F>>()) }.reclaim();
    let _ = qos::apply(job.qos);
    if let Some(f) = job.f.take() {
        f();
    }
}

impl PlatformRuntime {
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let budget = self.poll_budget;
        task::spawn_with(future, budget, |job| {
            submit_work(job);
        })
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (handle, sender) = JoinHandle::pending();
        submit_work(move || sender.complete(f()));
        handle
    }
}

pub fn spawn_os<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    if let Some(h) = crate::runtime::Handle::try_current() {
        return h.inner.platform.spawn(future);
    }
    task::spawn_with(future, DEFAULT_POLL_BUDGET, |job| {
        submit_work(job);
    })
}

pub fn spawn_blocking_os<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    if let Some(h) = crate::runtime::Handle::try_current() {
        return h.inner.platform.spawn_blocking(f);
    }
    let (handle, sender) = JoinHandle::pending();
    submit_work(move || sender.complete(f()));
    handle
}
