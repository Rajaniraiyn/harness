//! Lazy thread pools for Linux / Android (the kernel has no GCD / TP for futures).
//!
//! Algorithm: one shared injector per lane (a [`RunQueue`]: woken tasks
//! before new ones), guarded by the same mutex as the sleep bookkeeping.
//! Threads start on demand up to a ceiling and exit after `idle_timeout`
//! above the floor. Pushes and pops wake (or start) a worker only when the
//! queue asks for one ([`Ramp`]: async workers chain, blocking ones get one
//! per job), and a wake makes a syscall only when a worker
//! is actually asleep (`wakeups < idle`). Async workers take [`Pace`]d
//! batches and run each task as a worker turn (LIFO handoff, see `task`).
//! Async tasks and blocking jobs use separate pools so blocking work never
//! starves futures.
//!
//! Power: workers at the floor block untimed; workers above it wait at most
//! `idle_timeout` once, then exit — no periodic wakeups when idle, no
//! spinning. The default ceiling is `available_parallelism` (cgroup CPU quota
//! and affinity aware); a worker blocked inside a task (`rt::run` in a task)
//! does not count against it while it waits, so a stand-in can run what it
//! waits for. Workers apply the runtime `Qos` once at start (timer slack /
//! nice / `SCHED_IDLE` mapping lives in `qos`).
//!
//! Class inheritance: a new thread inherits its creator's nice value, policy
//! and timer slack, and an unprivileged thread cannot raise them back. So the
//! shared epoll thread starts before any worker changes its class, and a
//! worker this crate moved to another class (a `Background` task waking a
//! `Default` runtime, say) has the epoll thread create the new worker
//! instead of creating it in its own class. Threads the application lowered
//! itself still pass their class on to threads they create.
//!
//! Why not work stealing: the task state machine already coalesces wakes (a
//! task is queued at most once), the LIFO slot keeps handoffs on-thread, and
//! batched pops amortize the injector lock; per-worker queues would add
//! stealing for little gain on I/O-bound tasks.

use std::num::NonZeroUsize;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use qos::Qos;

use crate::platform::{Builder, Runnable, Scheduler};
use crate::queue::{Origin, Pace, Ramp, RunQueue};
use crate::task::WorkerPool;

const DEFAULT_IDLE: Duration = Duration::from_secs(10);
const DEFAULT_BLOCKING_MAX: usize = 512;
/// Async workers poll arbitrary futures: 1 MiB reserve (Windows' default;
/// only touched pages cost RSS). Blocking jobs run arbitrary user code: same.
const WORKER_STACK: usize = 1 << 20;

/// Async lane + blocking lane.
pub(crate) struct OsScheduler {
    pool: Arc<Pool>,
    blocking: Arc<Pool>,
}

impl Scheduler for OsScheduler {
    fn new(b: &Builder) -> Self {
        let max = b.worker_ceiling.map_or_else(
            || thread::available_parallelism().map_or(4, NonZeroUsize::get),
            NonZeroUsize::get,
        );
        let idle = b.idle_timeout.unwrap_or(DEFAULT_IDLE);
        Self {
            pool: Pool::new(Config {
                name: "rt-worker",
                floor: b.worker_floor.map_or(0, NonZeroUsize::get).min(max),
                max,
                idle,
                qos: b.qos,
                kind: Kind::Async,
            }),
            blocking: Pool::new(Config {
                name: "rt-blocking",
                floor: 0,
                max: b
                    .blocking_concurrency
                    .map_or(DEFAULT_BLOCKING_MAX, NonZeroUsize::get),
                idle,
                qos: b.qos,
                kind: Kind::Blocking,
            }),
        }
    }

    fn schedule(&self, task: Runnable) {
        self.pool.push(task, Origin::Woken);
    }

    fn spawn(&self, task: Runnable) {
        self.pool.push(task, Origin::Spawned);
    }

    fn schedule_batch(&self, tasks: impl Iterator<Item = Runnable>) {
        self.pool.push_batch(tasks);
    }

    fn schedule_blocking(&self, task: Runnable) {
        self.blocking.push(task, Origin::Spawned);
    }

    fn shutdown(&self) {
        self.pool.shutdown();
        self.blocking.shutdown();
    }
}

#[derive(Clone, Copy)]
struct Config {
    name: &'static str,
    floor: usize,
    max: usize,
    idle: Duration,
    qos: Qos,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Batched pops, worker turns.
    Async,
    /// One job per pop (each may block).
    Blocking,
}

struct Pool {
    cfg: Config,
    state: Mutex<State>,
    cvar: Condvar,
}

#[derive(Default)]
struct State {
    queue: RunQueue<Runnable>,
    threads: usize,
    /// Workers blocked in `cvar`.
    idle: usize,
    /// Workers blocked inside a task (not counted against the ceiling).
    blocked: usize,
    /// Notifies sent but not yet consumed (`<= idle`).
    wakeups: usize,
    /// Threads started that have not reached the queue yet.
    spawning: usize,
    shutdown: bool,
}

impl Pool {
    fn new(cfg: Config) -> Arc<Self> {
        Arc::new(Self {
            cfg: Config {
                max: cfg.max.max(1),
                ..cfg
            },
            state: Mutex::new(State::default()),
            cvar: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("rt: pool lock poisoned")
    }

    fn push(self: &Arc<Self>, task: Runnable, origin: Origin) {
        let mut s = self.lock();
        if s.shutdown {
            drop(s);
            drop(task); // cancels the task
            return;
        }
        s.queue.push(task, origin);
        self.signal(s);
    }

    /// [`push`](Self::push) woken tasks under one lock.
    fn push_batch(self: &Arc<Self>, tasks: impl Iterator<Item = Runnable>) {
        let mut s = self.lock();
        if s.shutdown {
            drop(s);
            tasks.for_each(drop); // cancels the tasks, outside the lock
            return;
        }
        tasks.for_each(|t| s.queue.push(t, Origin::Woken));
        self.signal(s);
    }

    /// Wake a sleeper, else start a thread, if the queue wants one more
    /// worker; releases the lock first.
    fn signal(self: &Arc<Self>, mut s: MutexGuard<'_, State>) {
        let ramp = match self.cfg.kind {
            Kind::Async => Ramp::Chain,
            Kind::Blocking => Ramp::PerJob,
        };
        if !s.queue.wants_consumer(s.wakeups + s.spawning, ramp) {
            return;
        }
        if s.wakeups < s.idle {
            // Same lock as the sleeper's queue check → no lost wakeup.
            s.wakeups += 1;
            drop(s);
            self.cvar.notify_one();
        } else if s.threads - s.blocked < self.cfg.max {
            s.threads += 1;
            s.spawning += 1;
            drop(s);
            self.spawn_worker();
        }
    }

    /// Start a worker counted by [`signal`](Self::signal), in a thread whose
    /// class this crate left alone (see the module docs).
    fn spawn_worker(self: &Arc<Self>) {
        let qos = self.cfg.qos;
        if qos != Qos::Default {
            // Before any worker leaves the creator's class.
            let _ = super::epoll::reactor();
        }
        let pool = Arc::clone(self);
        let start = move || pool.start_worker();
        match qos::current() {
            Some(here) if here != Qos::Default && here != qos => {
                if let Err(start) = super::epoll::launch(Box::new(start)) {
                    start();
                }
            }
            _ => start(),
        }
    }

    fn start_worker(self: Arc<Self>) {
        let pool = Arc::clone(&self);
        let spawned = thread::Builder::new()
            .name(self.cfg.name.into())
            .stack_size(WORKER_STACK)
            .spawn(move || {
                // Threads inherit the creator's class; Default needs no syscall.
                if pool.cfg.qos != Qos::Default {
                    let _ = qos::set_current(pool.cfg.qos);
                }
                pool.work();
            });
        if let Err(e) = spawned {
            let mut s = self.lock();
            s.threads -= 1;
            s.spawning -= 1;
            // With no worker at all the queued task could never run.
            assert!(s.threads > 0, "rt: failed to spawn worker thread: {e}");
        }
    }

    fn work(self: &Arc<Self>) {
        let mut pace = Pace::new();
        let mut s = self.lock();
        s.spawning -= 1;
        loop {
            // A fair share among the workers running now (not the ceiling).
            let workers = match self.cfg.kind {
                Kind::Async => s.threads - s.idle - s.blocked,
                Kind::Blocking => usize::MAX, // a share of one
            };
            let batch = pace.take(&mut s.queue, workers);
            if batch[0].is_some() {
                // Backlog left: chain the next worker.
                self.signal(s);
                let mut n = 0;
                for task in batch.into_iter().flatten() {
                    n += 1;
                    match self.cfg.kind {
                        Kind::Async => crate::task::run_turn(task, Some(self)),
                        Kind::Blocking => task.run(),
                    }
                }
                pace.ran(n);
                s = self.lock();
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
                    .expect("rt: pool lock poisoned");
                s = g;
                t.timed_out()
            } else {
                s = self.cvar.wait(s).expect("rt: pool lock poisoned");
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
            let mut s = self.lock();
            s.shutdown = true;
            std::mem::take(&mut s.queue)
        };
        self.cvar.notify_all();
        drop(queued); // cancel outside the lock: task drops may re-enter `push`
    }
}

impl WorkerPool for Arc<Pool> {
    fn block(&self) {
        let mut s = self.lock();
        s.blocked += 1;
        // A backlog this worker would have drained gets a stand-in.
        self.signal(s);
    }

    fn unblock(&self) {
        self.lock().blocked -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{self, JoinHandle, Schedule};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Sched(Arc<Pool>);

    impl Schedule for Sched {
        fn schedule(&self, task: Runnable) {
            self.0.push(task, Origin::Woken);
        }
    }

    fn pool(max: usize, idle: Duration) -> Arc<Pool> {
        Pool::new(Config {
            name: "rt-test",
            floor: 0,
            max,
            idle,
            qos: Qos::default(),
            kind: Kind::Async,
        })
    }

    fn spawn<F>(p: &Arc<Pool>, f: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (r, h) = task::new(f, Sched(Arc::clone(p)));
        p.push(r, Origin::Spawned);
        h
    }

    /// Pushes racing with workers going to sleep are never lost.
    #[test]
    fn no_lost_wakeup_under_churn() {
        let p = pool(4, Duration::from_millis(1));
        let done = Arc::new(AtomicUsize::new(0));
        for round in 0..200 {
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    let d = Arc::clone(&done);
                    spawn(&p, async move {
                        d.fetch_add(1, Ordering::SeqCst);
                    })
                })
                .collect();
            for h in hs {
                crate::run(h);
            }
            if round % 50 == 0 {
                thread::sleep(Duration::from_millis(3)); // let workers time out
            }
        }
        assert_eq!(done.load(Ordering::SeqCst), 1600, "every task ran");
    }

    #[test]
    fn lazy_start_and_idle_shrink() {
        let p = pool(2, Duration::from_millis(20));
        assert_eq!(p.lock().threads, 0, "lazy");
        crate::run(spawn(&p, async {}));
        assert!(p.lock().threads >= 1, "started on demand");
        let start = std::time::Instant::now();
        while p.lock().threads > 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "workers never shrank"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// A `Background` worker waking work onto a `Default` pool does not pass
    /// its class to the worker that starts for it (an unprivileged thread
    /// could never raise it back).
    #[test]
    fn workers_do_not_inherit_a_lowered_creator() {
        // SAFETY: plain syscall on the calling thread (Linux nice is per thread).
        let nice = || unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        let base = thread::spawn(nice).join().expect("baseline thread");
        let background = Pool::new(Config {
            name: "rt-test-bg",
            floor: 0,
            max: 1,
            idle: Duration::from_secs(1),
            qos: Qos::Background,
            kind: Kind::Async,
        });
        let default = pool(1, Duration::from_secs(1));
        let (lowered, started) = crate::run(spawn(&background, async move {
            let started = crate::run(spawn(&default, async move { nice() }));
            (nice(), started)
        }));
        assert_ne!(lowered, base, "background worker lowered");
        assert_eq!(started, base, "default worker kept the neutral class");
    }

    #[test]
    fn shutdown_cancels_pending() {
        let p = pool(1, Duration::from_secs(1));
        p.shutdown();
        let h = spawn(&p, async { 1 });
        assert!(h.is_finished(), "cancelled immediately");
    }
}
