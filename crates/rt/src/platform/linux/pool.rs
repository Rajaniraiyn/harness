//! Lazy thread pools for Linux / Android (the kernel has no GCD / TP for futures).
//!
//! Algorithm: one shared injector per lane (a [`LaneState`]: woken tasks
//! before new ones), guarded by the same mutex as the sleep bookkeeping.
//! Threads ([`Threads`]) start on demand up to a ceiling and exit after idling
//! [`IDLE`]. Pushes and pops wake (or start) a worker only when the queue
//! asks for one (async workers chain, blocking ones get one per job), and a
//! wake makes a syscall only when a worker is actually parked. Async workers
//! take paced batches and run each task as a worker turn (LIFO handoff, see
//! `task`). Async tasks and blocking jobs use separate lanes so blocking work
//! never starves futures.
//!
//! Power: an idle worker waits at most [`IDLE`] once, then exits — no
//! periodic wakeups when idle, no spinning. The default ceiling is
//! `available_parallelism` (cgroup CPU quota and affinity aware); a worker
//! blocked inside a task (`rt::run` in a task) does not count against it
//! while it waits, so a stand-in can run what it waits for. Workers apply the runtime `Qos` once at start (timer slack /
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
use std::sync::{Arc, Condvar};
use std::thread;
use std::time::Duration;

use qos::Qos;

use crate::platform::{Builder, Runnable, Scheduler};
use crate::queue::lane::{self, LaneState, Submit};
use crate::queue::{Kind, Origin, Pace};

/// How long an idle worker lingers before it exits.
const IDLE: Duration = Duration::from_secs(10);
const DEFAULT_BLOCKING_MAX: usize = 512;
/// Async workers poll arbitrary futures: 1 MiB reserve (Windows' default;
/// only touched pages cost RSS). Blocking jobs run arbitrary user code: same.
const WORKER_STACK: usize = 1 << 20;

/// Async lane + blocking lane.
pub(crate) struct OsScheduler {
    pool: Arc<Threads>,
    blocking: Arc<Threads>,
}

impl Scheduler for OsScheduler {
    fn new(b: &Builder) -> Self {
        let max = b.worker_ceiling.map_or_else(
            || thread::available_parallelism().map_or(4, NonZeroUsize::get),
            NonZeroUsize::get,
        );
        let blocking = b
            .blocking_concurrency
            .map_or(DEFAULT_BLOCKING_MAX, NonZeroUsize::get);
        Self {
            pool: Threads::lane("rt-worker", IDLE, b.qos, Kind::Async, max),
            blocking: Threads::lane("rt-blocking", IDLE, b.qos, Kind::Blocking, blocking),
        }
    }

    fn schedule(&self, task: Runnable) {
        LaneState::push(&self.pool, Origin::Woken, [task]);
    }

    fn spawn(&self, task: Runnable) {
        LaneState::push(&self.pool, Origin::Spawned, [task]);
    }

    fn schedule_batch(&self, tasks: impl Iterator<Item = Runnable>) {
        LaneState::push(&self.pool, Origin::Woken, tasks);
    }

    fn schedule_blocking(&self, task: Runnable) {
        LaneState::push(&self.blocking, Origin::Spawned, [task]);
    }

    fn shutdown(&self) {
        for lane in [&self.pool, &self.blocking] {
            lane.state.close();
            lane.cvar.notify_all();
        }
    }
}

/// A lane's threads: started on demand, parked on the lane lock when idle.
struct Threads {
    state: LaneState,
    name: &'static str,
    /// How long a parked thread lingers before it exits.
    idle: Duration,
    qos: Qos,
    /// Parked threads wait here, on the lane lock.
    cvar: Condvar,
}

impl Threads {
    fn lane(name: &'static str, idle: Duration, qos: Qos, kind: Kind, max: usize) -> Arc<Self> {
        Arc::new(Self {
            state: LaneState::new(kind, max),
            name,
            idle,
            qos,
            cvar: Condvar::new(),
        })
    }

    fn start_thread(lane: &Arc<Self>) {
        let worker = Arc::clone(lane);
        let spawned = thread::Builder::new()
            .name(lane.name.into())
            .stack_size(WORKER_STACK)
            .spawn(move || {
                // Threads inherit the creator's class; Default needs no syscall.
                if worker.qos != Qos::Default {
                    let _ = qos::set_current(worker.qos);
                }
                Self::work(&worker);
            });
        if let Err(e) = spawned {
            // With no worker at all the queued task could never run.
            assert!(
                lane.state.unclaim() > 0,
                "rt: failed to spawn worker thread: {e}"
            );
        }
    }

    fn work(lane: &Arc<Self>) {
        let mut pace = Pace::new();
        let (live, mut q) = lane.state.arrive();
        loop {
            let Some(drained) = LaneState::consume(lane, q, &mut pace) else {
                unreachable!("rt: thread lanes never yield");
            };
            q = drained;
            if q.is_closed() {
                break;
            }
            let timed_out;
            (q, timed_out) = lane::park(q, |q| {
                let (q, t) = lane
                    .cvar
                    .wait_timeout(q, lane.idle)
                    .expect("rt: pool lock poisoned");
                (q, t.timed_out())
            });
            if timed_out && q.is_empty() {
                break;
            }
        }
        live.retire(&mut q);
    }
}

impl Submit for Threads {
    const YIELD_AFTER: Option<Duration> = None;

    fn state(&self) -> &LaneState {
        &self.state
    }

    /// Start a counted thread whose class this crate left alone (see the
    /// module docs).
    fn submit(self: &Arc<Self>) {
        let qos = self.qos;
        if qos != Qos::Default {
            // Before any worker leaves the creator's class.
            let _ = super::epoll::reactor();
        }
        let lane = Arc::clone(self);
        let start = move || Self::start_thread(&lane);
        match qos::current() {
            Some(here) if here != Qos::Default && here != qos => {
                if let Err(start) = super::epoll::launch(Box::new(start)) {
                    start();
                }
            }
            _ => start(),
        }
    }

    fn unpark(&self) {
        // Same lock as the parked thread's queue check: no lost wakeup.
        self.cvar.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{self, JoinHandle, Schedule};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Sched(Arc<Threads>);

    impl Schedule for Sched {
        fn schedule(&self, task: Runnable) {
            LaneState::push(&self.0, Origin::Woken, [task]);
        }
    }

    fn pool(max: usize, idle: Duration) -> Arc<Threads> {
        Threads::lane("rt-test", idle, Qos::default(), Kind::Async, max)
    }

    fn spawn<F>(p: &Arc<Threads>, f: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (r, h) = task::new(f, Sched(Arc::clone(p)));
        LaneState::push(p, Origin::Spawned, [r]);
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
        assert_eq!(p.state.lock().live(), 0, "lazy");
        crate::run(spawn(&p, async {}));
        assert!(p.state.lock().live() >= 1, "started on demand");
        let start = std::time::Instant::now();
        while p.state.lock().live() > 0 {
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
        // Linux nice is per thread: `getpriority(PRIO_PROCESS, 0)` reads the caller's.
        let nice = || rustix::process::getpriority_process(None).expect("getpriority");
        let base = thread::spawn(nice).join().expect("baseline thread");
        let background = Threads::lane(
            "rt-test-bg",
            Duration::from_secs(1),
            Qos::Background,
            Kind::Async,
            1,
        );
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
        p.state.close();
        let h = spawn(&p, async { 1 });
        assert!(h.is_finished(), "cancelled immediately");
    }
}
