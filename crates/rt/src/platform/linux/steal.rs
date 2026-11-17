//! Thin work-stealing executor — kernel has no GCD/PTP for Rust futures.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use qos::{Qos, ThreadExt};

use crate::runtime::Builder;
use crate::task::{self, JoinHandle};
use crate::util::{lock, DEFAULT_POLL_BUDGET};

#[derive(Clone, Debug, Default)]
pub struct PlatformBuilder {
    pub affinity_cpu: Option<usize>,
    pub nice: Option<i32>,
}

impl PlatformBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn affinity_cpu(mut self, cpu: usize) -> Self {
        self.affinity_cpu = Some(cpu);
        self
    }

    pub fn nice(mut self, n: i32) -> Self {
        self.nice = Some(n);
        self
    }
}

pub struct PlatformRuntime {
    pub pool: Arc<StealPool>,
    pub poll_budget: u32,
    pub qos: Qos,
}

impl PlatformRuntime {
    pub fn build(builder: &Builder) -> Self {
        let n = builder
            .concurrency_hint
            .or(builder.worker_ceiling)
            .map(|n| n.get())
            .unwrap_or_else(|| {
                thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
            });
        let floor = builder.worker_floor.map(|n| n.get()).unwrap_or(1);
        let pool = StealPool::new(StealConfig {
            workers: n.max(floor),
            floor,
            idle_timeout: builder.idle_timeout.unwrap_or(Duration::from_secs(60)),
            qos: builder.qos,
            affinity_cpu: builder.platform.affinity_cpu,
            nice: builder.platform.nice,
            poll_budget: builder.poll_budget.max(1),
        });
        Self {
            pool,
            poll_budget: builder.poll_budget.max(1),
            qos: builder.qos,
        }
    }
}

pub struct StealConfig {
    pub workers: usize,
    pub floor: usize,
    pub idle_timeout: Duration,
    pub qos: Qos,
    pub affinity_cpu: Option<usize>,
    pub nice: Option<i32>,
    pub poll_budget: u32,
}

type Job = Box<dyn FnOnce() + Send + 'static>;

pub struct StealPool {
    queues: Vec<Mutex<VecDeque<Job>>>,
    cvar: Condvar,
    meta: Mutex<()>,
    alive: AtomicBool,
    queued: AtomicUsize,
    workers: usize,
    poll_budget: u32,
}

pub fn pool_stats(pool: &StealPool) -> (usize, usize) {
    (pool.workers, pool.queued.load(Ordering::Relaxed))
}

impl StealPool {
    pub fn new(cfg: StealConfig) -> Arc<Self> {
        let workers = cfg.workers.max(1);
        let pool = Arc::new(Self {
            queues: (0..workers)
                .map(|_| Mutex::new(VecDeque::new()))
                .collect(),
            cvar: Condvar::new(),
            meta: Mutex::new(()),
            alive: AtomicBool::new(true),
            queued: AtomicUsize::new(0),
            workers,
            poll_budget: cfg.poll_budget.max(1),
        });
        for i in 0..workers {
            let p = Arc::clone(&pool);
            let qos = cfg.qos;
            let affinity = cfg.affinity_cpu;
            let nice = cfg.nice;
            let _ = thread::Builder::new()
                .name(format!("rt-worker-{i}"))
                .spawn(move || {
                    ThreadExt::set_qos(&thread::current(), qos);
                    if let Some(n) = nice {
                        // SAFETY: best-effort nice(2).
                        unsafe {
                            libc::nice(n);
                        }
                    }
                    if let Some(cpu) = affinity {
                        set_affinity(cpu);
                    }
                    p.worker_loop(i);
                });
        }
        let _ = cfg.floor;
        let _ = cfg.idle_timeout;
        pool
    }

    fn worker_loop(self: &Arc<Self>, id: usize) {
        while self.alive.load(Ordering::Acquire) {
            if let Some(job) = self.pop(id) {
                job();
                continue;
            }
            let guard = lock(&self.meta);
            let _ = self
                .cvar
                .wait_timeout(guard, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn pop(&self, id: usize) -> Option<Job> {
        if let Some(job) = lock(&self.queues[id]).pop_front() {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return Some(job);
        }
        for (i, q) in self.queues.iter().enumerate() {
            if i == id {
                continue;
            }
            if let Some(job) = lock(q).pop_back() {
                self.queued.fetch_sub(1, Ordering::Relaxed);
                return Some(job);
            }
        }
        None
    }

    pub fn inject(&self, job: Job) {
        let id = self.queued.load(Ordering::Relaxed) % self.workers;
        lock(&self.queues[id]).push_back(job);
        self.queued.fetch_add(1, Ordering::Relaxed);
        self.cvar.notify_one();
    }
}

fn set_affinity(cpu: usize) {
    // SAFETY: sched_setaffinity for current thread.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set);
    }
}

fn global_pool() -> Arc<StealPool> {
    use std::sync::OnceLock;
    static POOL: OnceLock<Arc<StealPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        StealPool::new(StealConfig {
            workers: thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
            floor: 1,
            idle_timeout: Duration::from_secs(60),
            qos: Qos::default(),
            affinity_cpu: None,
            nice: None,
            poll_budget: DEFAULT_POLL_BUDGET,
        })
    })
    .clone()
}

pub fn spawn_os<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let pool = global_pool();
    let budget = pool.poll_budget;
    task::spawn_with(future, budget, move |job| {
        pool.inject(job);
    })
}

pub fn spawn_blocking_os<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let (handle, sender) = JoinHandle::pending();
    let pool = global_pool();
    pool.inject(Box::new(move || sender.complete(f())));
    handle
}
