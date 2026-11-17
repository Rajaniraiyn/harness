//! GCD scheduler via [`dispatch2`] (objc2-ecosystem) — OS already steals.

use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained, GlobalQueueIdentifier};
use qos::Qos;
use std::future::Future;

use crate::runtime::Builder;
use crate::task::{self, JoinHandle};
use crate::util::DEFAULT_POLL_BUDGET;

/// Process-global concurrent queue for the given QoS.
#[inline]
pub fn global_queue(qos: Qos) -> DispatchRetained<DispatchQueue> {
    DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(qos.to_dispatch()))
}

/// Thin alias kept for `platform::raw` escape hatches.
pub type ConcurrentQueue = DispatchRetained<DispatchQueue>;

/// OS-only Darwin builder knobs.
#[derive(Clone, Debug, Default)]
pub struct PlatformBuilder {
    pub private_queue: bool,
    pub affinity_cpu: Option<usize>,
}

impl PlatformBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn private_queue(mut self, yes: bool) -> Self {
        self.private_queue = yes;
        self
    }

    pub fn affinity_cpu(mut self, cpu: usize) -> Self {
        self.affinity_cpu = Some(cpu);
        self
    }
}

pub struct PlatformRuntime {
    pub queue: DispatchRetained<DispatchQueue>,
    pub blocking_queue: DispatchRetained<DispatchQueue>,
    pub poll_budget: u32,
    pub qos: Qos,
    pub affinity_cpu: Option<usize>,
}

impl PlatformRuntime {
    pub fn build(builder: &Builder) -> Self {
        let qos = builder.qos;
        let queue = if builder.platform.private_queue {
            let target = global_queue(qos);
            DispatchQueue::new_with_target(
                "rt.private",
                DispatchQueueAttr::concurrent(),
                Some(&target),
            )
        } else {
            global_queue(qos)
        };
        Self {
            queue,
            blocking_queue: global_queue(Qos::Utility),
            poll_budget: builder.poll_budget.max(1),
            qos,
            affinity_cpu: builder.platform.affinity_cpu,
        }
    }
}

/// Best-effort THREAD_AFFINITY_POLICY on the current thread.
pub fn apply_affinity_cpu(cpu: usize) {
    #[repr(C)]
    struct AffinityTag {
        affinity_tag: i32,
    }
    const THREAD_AFFINITY_POLICY: u32 = 4;
    type KernReturn = i32;
    type ThreadAct = u32;
    #[link(name = "System", kind = "dylib")]
    unsafe extern "C" {
        fn mach_thread_self() -> ThreadAct;
        fn thread_policy_set(
            thread: ThreadAct,
            flavor: u32,
            policy_info: *mut i32,
            count: u32,
        ) -> KernReturn;
        fn mach_port_deallocate(task: ThreadAct, name: ThreadAct) -> KernReturn;
        fn mach_task_self() -> ThreadAct;
    }
    let mut tag = AffinityTag {
        affinity_tag: (cpu as i32).saturating_add(1),
    };
    #[allow(clippy::multiple_unsafe_ops_per_block)] // one affinity transaction
    // SAFETY: Mach affinity for current thread; best-effort port get/set/dealloc.
    unsafe {
        let thread = mach_thread_self();
        let _ = thread_policy_set(
            thread,
            THREAD_AFFINITY_POLICY,
            (&raw mut tag.affinity_tag).cast(),
            1,
        );
        let _ = mach_port_deallocate(mach_task_self(), thread);
    }
}

fn submit(queue: &DispatchQueue, f: impl FnOnce() + Send + 'static) {
    queue.exec_async(f);
}

impl PlatformRuntime {
    /// Spawn onto this runtime’s GCD queue (handle-scoped).
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let queue = self.queue.clone();
        let budget = self.poll_budget;
        task::spawn_with(future, budget, move |job| {
            submit(&queue, job);
        })
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (handle, sender) = JoinHandle::pending();
        let queue = self.blocking_queue.clone();
        submit(&queue, move || sender.complete(f()));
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
    let budget = DEFAULT_POLL_BUDGET;
    let queue = global_queue(Qos::default());
    task::spawn_with(future, budget, move |job| {
        submit(&queue, job);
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
    let queue = global_queue(Qos::Utility);
    submit(&queue, move || sender.complete(f()));
    handle
}
