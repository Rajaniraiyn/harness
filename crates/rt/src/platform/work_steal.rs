//! Lazy thread pool for Linux / Android — the kernel has no GCD/PTP for Rust futures.
//!
//! One injector queue per pool; threads are spawned on demand up to a ceiling,
//! exit after `idle_timeout` above the floor, and are only woken when a sleeper
//! exists (no syscall on push while all workers are busy). Async tasks and
//! blocking jobs use separate pools so blocking work never starves futures.
//!
//! Note: idle workers wait on a condvar; the epoll reactor runs on its own
//! thread. Folding epoll_wait into idle workers would save a hop per event but
//! needs a different sleep protocol — left as a follow-up.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use qos::{BuilderExt, Qos};

use crate::runtime::Builder;
use crate::task::{self, JoinHandle, Runnable};
use crate::util::lock;

const DEFAULT_IDLE: Duration = Duration::from_secs(10);
const DEFAULT_BLOCKING_MAX: usize = 512;

/// OS-specific builder knobs (none yet on Linux / Android; thread priority
/// comes from [`Builder::qos`]).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct PlatformBuilder {}

pub struct PlatformRuntime {
    pool: Arc<Pool>,
    blocking: Arc<Pool>,
    poll_budget: u32,
}

impl PlatformRuntime {
    pub fn build(builder: &Builder) -> Self {
        let max = builder
            .worker_ceiling
            .or(builder.concurrency_hint)
            .map_or_else(
                || thread::available_parallelism().map_or(4, |n| n.get()),
                |n| n.get(),
            );
        let idle = builder.idle_timeout.unwrap_or(DEFAULT_IDLE);
        let pool = Pool::new(PoolConfig {
            name: "rt-worker",
            floor: builder.worker_floor.map_or(0, |n| n.get()).min(max),
            max,
            idle,
            qos: builder.qos,
        });
        let blocking = Pool::new(PoolConfig {
            name: "rt-blocking",
            floor: 0,
            max: builder
                .blocking_concurrency
                .map_or(DEFAULT_BLOCKING_MAX, |n| n.get()),
            idle,
            qos: builder.qos,
        });
        Self {
            pool,
            blocking,
            poll_budget: builder.poll_budget.max(1),
        }
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let pool = Arc::clone(&self.pool);
        task::spawn_with(future, self.poll_budget, move |r| pool.push(r))
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let pool = Arc::clone(&self.blocking);
        task::spawn_blocking_with(f, move |r| pool.push(r))
    }

    /// Stop workers and cancel queued tasks; later pushes cancel immediately.
    pub fn shutdown(&self) {
        self.pool.shutdown();
        self.blocking.shutdown();
    }
}

#[derive(Clone, Copy)]
struct PoolConfig {
    name: &'static str,
    floor: usize,
    max: usize,
    idle: Duration,
    qos: Qos,
}

struct Pool {
    cfg: PoolConfig,
    state: Mutex<State>,
    cvar: Condvar,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Runnable>,
    threads: usize,
    /// Workers blocked in `cvar`.
    idle: usize,
    /// Notifies sent but not yet consumed (`<= idle`).
    wakeups: usize,
    shutdown: bool,
}

impl Pool {
    fn new(cfg: PoolConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg: PoolConfig {
                max: cfg.max.max(1),
                ..cfg
            },
            state: Mutex::new(State::default()),
            cvar: Condvar::new(),
        })
    }

    fn push(self: &Arc<Self>, r: Runnable) {
        let mut s = lock(&self.state);
        if s.shutdown {
            drop(s);
            drop(r); // cancels the task
            return;
        }
        s.queue.push_back(r);
        if s.wakeups < s.idle {
            // Same lock as the sleeper's queue check → no lost wakeup.
            s.wakeups += 1;
            drop(s);
            self.cvar.notify_one();
        } else if s.threads < self.cfg.max {
            s.threads += 1;
            drop(s);
            self.spawn_worker();
        }
    }

    fn spawn_worker(self: &Arc<Self>) {
        let pool = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(self.cfg.name.into())
            .qos(self.cfg.qos)
            .spawn(move || pool.work());
        if let Err(e) = spawned {
            let mut s = lock(&self.state);
            s.threads -= 1;
            // With no worker at all the queued task could never run.
            assert!(s.threads > 0, "rt: failed to spawn worker thread: {e}");
        }
    }

    fn work(&self) {
        let mut s = lock(&self.state);
        loop {
            if let Some(r) = s.queue.pop_front() {
                drop(s);
                r.run();
                s = lock(&self.state);
                continue;
            }
            if s.shutdown {
                break;
            }
            s.idle += 1;
            let timed_out = if s.threads > self.cfg.floor {
                let (g, t) = self
                    .cvar
                    .wait_timeout(s, self.cfg.idle)
                    .unwrap_or_else(|p| p.into_inner());
                s = g;
                t.timed_out()
            } else {
                s = self.cvar.wait(s).unwrap_or_else(|p| p.into_inner());
                false
            };
            s.idle -= 1;
            s.wakeups = s.wakeups.saturating_sub(1).min(s.idle);
            if timed_out && s.queue.is_empty() && s.threads > self.cfg.floor {
                break;
            }
        }
        s.threads -= 1;
    }

    fn shutdown(&self) {
        let queued = {
            let mut s = lock(&self.state);
            s.shutdown = true;
            std::mem::take(&mut s.queue)
        };
        self.cvar.notify_all();
        drop(queued); // cancel outside the lock: task drops may re-enter `push`
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pool(max: usize, idle: Duration) -> Arc<Pool> {
        Pool::new(PoolConfig {
            name: "rt-test",
            floor: 0,
            max,
            idle,
            qos: Qos::default(),
        })
    }

    /// Bug 1: pushes racing with workers going to sleep are never lost.
    #[test]
    fn no_lost_wakeup_under_churn() {
        let p = pool(4, Duration::from_millis(1));
        let done = Arc::new(AtomicUsize::new(0));
        for round in 0..200 {
            let mut hs = Vec::new();
            for _ in 0..8 {
                let d = Arc::clone(&done);
                let p2 = Arc::clone(&p);
                hs.push(task::spawn_with(
                    async move {
                        d.fetch_add(1, Ordering::SeqCst);
                    },
                    1,
                    move |r| p2.push(r),
                ));
            }
            for h in hs {
                crate::run(h);
            }
            if round % 50 == 0 {
                thread::sleep(Duration::from_millis(3)); // let workers time out
            }
        }
        assert_eq!(done.load(Ordering::SeqCst), 1600);
    }

    #[test]
    fn lazy_start_and_idle_shrink() {
        let p = pool(2, Duration::from_millis(20));
        assert_eq!(lock(&p.state).threads, 0);
        let p2 = Arc::clone(&p);
        crate::run(task::spawn_with(async {}, 1, move |r| p2.push(r)));
        assert!(lock(&p.state).threads >= 1);
        let start = std::time::Instant::now();
        while lock(&p.state).threads > 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "workers never shrank"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn shutdown_cancels_pending() {
        let p = pool(1, Duration::from_secs(1));
        p.shutdown();
        let p2 = Arc::clone(&p);
        let h = task::spawn_with(async { 1 }, 1, move |r| p2.push(r));
        assert!(h.is_finished());
    }
}
