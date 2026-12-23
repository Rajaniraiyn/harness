//! Lazy thread pools (the kernel has no GCD / thread pool for futures).
//!
//! One shared injector per lane (a [`LaneState`]: woken tasks before new
//! ones), guarded by the same mutex the parked threads wait on. Threads
//! ([`Threads`]) start on demand up to a ceiling and exit after idling
//! [`IDLE`]; a wake makes a syscall only when a worker is actually parked.
//! Async tasks and blocking jobs use separate lanes so blocking work never
//! starves futures. No periodic wakeups when idle, no spinning.
//!
//! No work stealing: the task state word coalesces wakes, the LIFO slot
//! keeps handoffs on-thread and batched pops amortize the injector lock.

use std::num::NonZeroUsize;
use std::sync::{Arc, Condvar, PoisonError};
use std::time::Duration;

use crate::platform::{Builder, Runnable, Scheduler};
use crate::queue::lane::{LaneState, Submit};
use crate::queue::{Kind, Origin};

/// How long an idle worker lingers before it exits.
const IDLE: Duration = Duration::from_secs(10);
/// Default blocking-lane cap.
const DEFAULT_BLOCKING_MAX: usize = 512;
/// Workers run arbitrary futures / user code: 1 MiB reserve (only touched
/// pages cost RSS).
const WORKER_STACK: usize = 1 << 20;

/// Async lane + blocking lane.
pub(crate) struct OsScheduler {
    pool: Arc<Threads>,
    blocking: Arc<Threads>,
}

impl Scheduler for OsScheduler {
    type Work = Threads;

    fn new(b: &Builder) -> Self {
        let blocking = b
            .blocking_concurrency
            .map_or(DEFAULT_BLOCKING_MAX, NonZeroUsize::get);
        Self {
            pool: Threads::lane("rt-worker", IDLE, Kind::Async, b.workers()),
            blocking: Threads::lane("rt-blocking", IDLE, Kind::Blocking, blocking),
        }
    }

    fn work(&self) -> &Arc<Threads> {
        &self.pool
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
pub(crate) struct Threads {
    pub(super) state: LaneState,
    name: &'static str,
    /// How long a parked thread lingers before it exits.
    idle: Duration,
    /// Parked threads wait here, on the lane lock.
    cvar: Condvar,
}

impl Threads {
    pub(super) fn lane(name: &'static str, idle: Duration, kind: Kind, max: usize) -> Arc<Self> {
        Arc::new(Self {
            state: LaneState::new(kind, max),
            name,
            idle,
            cvar: Condvar::new(),
        })
    }

    fn work(lane: &Arc<Self>) {
        LaneState::run_thread(lane, |q| {
            let (q, t) = lane
                .cvar
                .wait_timeout(q, lane.idle)
                .unwrap_or_else(PoisonError::into_inner);
            (q, t.timed_out())
        });
    }
}

impl Submit for Threads {
    const YIELD_AFTER: Option<Duration> = None;

    fn state(&self) -> &LaneState {
        &self.state
    }

    fn submit(self: &Arc<Self>) {
        let lane = Arc::clone(self);
        let started = super::spawn_thread(self.name, WORKER_STACK, move || Self::work(&lane));
        if started.is_err() {
            self.state.unstart();
        }
    }

    fn unpark(&self) {
        // Same lock as the parked thread's queue check: no lost wakeup.
        self.cvar.notify_one();
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::{Arc, Duration, Kind, LaneState, Origin, Runnable, Threads};
    use crate::task::{self, JoinHandle, Schedule};
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    struct Sched(Arc<Threads>);

    impl Schedule for Sched {
        fn schedule(&self, task: Runnable) {
            LaneState::push(&self.0, Origin::Woken, [task]);
        }
    }

    fn pool(max: usize, idle: Duration) -> Arc<Threads> {
        Threads::lane("rt-test", idle, Kind::Async, max)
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

    #[test]
    fn no_lost_wakeup_under_churn() {
        let p = pool(4, Duration::from_millis(1));
        let done = Arc::new(AtomicUsize::new(0));
        let rounds = if cfg!(miri) { 20 } else { 200 };
        for round in 0..rounds {
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    let d = Arc::clone(&done);
                    spawn(&p, async move {
                        d.fetch_add(1, Ordering::SeqCst);
                    })
                })
                .collect();
            hs.into_iter().for_each(crate::run);
            if round % (rounds / 4) == 0 {
                thread::sleep(Duration::from_millis(3)); // let workers time out
            }
        }
        assert_eq!(done.load(Ordering::SeqCst), 8 * rounds, "every task ran");
    }

    #[test]
    fn lazy_start_and_idle_shrink() {
        let p = pool(2, Duration::from_millis(20));
        assert_eq!(p.state.lock().crew.live(), 0, "lazy");
        crate::run(spawn(&p, async {}));
        assert!(p.state.lock().crew.live() >= 1, "started on demand");
        let start = std::time::Instant::now();
        while p.state.lock().crew.live() > 0 {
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
        p.state.close();
        assert!(
            spawn(&p, async { 1 }).is_finished(),
            "cancelled immediately"
        );
    }
}
