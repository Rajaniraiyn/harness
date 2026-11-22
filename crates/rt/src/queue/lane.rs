//! A lane: one [`RunQueue`] of tasks plus the count of the consumers draining
//! it, shared by every backend that queues tasks itself (the Windows thread
//! pool's work objects, a GCD queue, Linux's own threads). A backend's lane
//! type owns a [`LaneState`] and says only how a consumer starts
//! ([`Submit`]); the accounting and the drain loop are here, once.
//!
//! A push asks for a consumer only while the queue holds more tasks than
//! consumers on their way (`starting`; one at a time for async lanes, see
//! [`Kind`]) and fewer than `parallel` are live, not counting those blocked
//! inside a task ([`WorkerPool`]), so a spawn storm costs a handful of starts
//! and a burst still fans out. A consumer that pops with a backlog left asks
//! for the next one. Neither asks while the backlog is cheap new tasks the
//! draining consumers take in their next batch ([`RunQueue::wants_consumer`]).
//! Every decision is made under the lane lock; the start or unpark it decides
//! on runs after the lock is released.
//!
//! Two kinds of consumer ([`Submit::YIELD_AFTER`]):
//! - **callbacks** (Windows, Apple): an OS callback per submit runs
//!   [`LaneState::drain`]: it drains until the queue is empty and returns, or
//!   hands its thread back to the OS after a time slice with a backlog left,
//!   resubmitting itself.
//! - **threads** (Linux): a started thread drains ([`LaneState::consume`]),
//!   then parks on the lane lock ([`park`]) until a push unparks it or it
//!   times out.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::{Kind, Origin, Pace, RunQueue};
use crate::platform::Runnable;
use crate::task::WorkerPool;

/// How long a draining callback runs before yielding its worker back to the OS pool.
const SLICE: Duration = Duration::from_millis(1);

/// A backend's lane: its [`LaneState`] and how one more consumer starts.
pub(crate) trait Submit: Sized + Send + Sync + 'static {
    /// `Some(slice)`: consumers are OS callbacks that return once the queue
    /// is empty, and after `slice` with a backlog left. `None`: consumers are
    /// threads that park when the queue is empty ([`park`], [`Submit::unpark`]).
    const YIELD_AFTER: Option<Duration> = Some(SLICE);

    fn state(&self) -> &LaneState;

    /// Start one more consumer, already counted, owning a count of `self`
    /// until it retires.
    fn submit(self: &Arc<Self>);

    /// Pass our own count on to the successor of a callback whose slice ran
    /// out (already counted).
    #[cfg(any(windows, target_vendor = "apple", test))]
    fn resubmit(self: Arc<Self>) {
        self.submit();
    }

    /// Wake one parked consumer (thread lanes only).
    fn unpark(&self) {}
}

/// The queue and its consumers, guarded by the lane lock.
#[derive(Debug, Default)]
pub(crate) struct Queue {
    tasks: RunQueue<Runnable>,
    /// Consumers submitted or unparked that have not reached the queue yet.
    starting: usize,
    /// Consumers submitted that have not retired.
    live: usize,
    /// Of `live`, parked in [`park`].
    parked: usize,
    /// Of `starting`, unparks not yet consumed (`<= parked`).
    unparking: usize,
    /// Of `live`, blocked inside a task (not counted against `parallel`).
    blocked: usize,
    closed: bool,
}

impl Queue {
    /// Consumers submitted that have not retired.
    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    pub(crate) fn live(&self) -> usize {
        self.live
    }
}

/// What a claim decided; acted on after the lock is released.
#[must_use]
#[derive(Clone, Copy)]
enum Claim {
    None,
    Unpark,
    Submit,
}

/// Mutex-guarded run queue + consumer accounting, owned by a backend's lane.
#[derive(Debug)]
pub(crate) struct LaneState {
    queue: Mutex<Queue>,
    parallel: usize,
    kind: Kind,
}

/// One live consumer, from [`LaneState::arrive`] until it retires. Dropped
/// without [`retire`](Self::retire) or [`hand_off`](Self::hand_off) (a task's
/// panic unwinding out of its drain, caught by `contain` at a C callback
/// boundary or ending a thread), it retires itself, so `live` never leaks.
#[must_use]
pub(crate) struct Live<'a>(Option<&'a LaneState>);

impl Live<'_> {
    /// Leave the lane, under the lock the caller holds.
    pub(crate) fn retire(mut self, q: &mut Queue) {
        q.live -= 1;
        self.0 = None;
    }

    /// Stay live as the successor this consumer resubmitted.
    #[cfg(any(windows, target_vendor = "apple", test))]
    fn hand_off(mut self) {
        self.0 = None;
    }
}

impl Drop for Live<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.0 {
            state.lock().live -= 1;
        }
    }
}

impl LaneState {
    pub(crate) fn new(kind: Kind, parallel: usize) -> Self {
        Self {
            queue: Mutex::default(),
            parallel: parallel.max(1),
            kind,
        }
    }

    #[cfg(windows)]
    pub(crate) const fn kind(&self) -> Kind {
        self.kind
    }

    #[cfg(all(windows, test))]
    pub(crate) const fn parallel(&self) -> usize {
        self.parallel
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().expect("rt: lane lock poisoned")
    }

    /// Whether the queue wants one more consumer: a parked one if any is
    /// left to unpark, else a new one under the cap. Counts it.
    fn claim<S: Submit>(&self, q: &mut Queue) -> Claim {
        if !q
            .tasks
            .wants_consumer(q.starting, q.live - q.parked - q.blocked, self.kind)
        {
            Claim::None
        } else if S::YIELD_AFTER.is_none() && q.unparking < q.parked {
            q.unparking += 1;
            q.starting += 1;
            Claim::Unpark
        } else if q.live - q.blocked < self.parallel {
            q.starting += 1;
            q.live += 1;
            Claim::Submit
        } else {
            Claim::None
        }
    }

    /// Claim the consumer the queue wants, if any, and start it outside the lock.
    fn ask<S: Submit>(lane: &Arc<S>, mut q: MutexGuard<'_, Queue>) {
        let claim = lane.state().claim::<S>(&mut q);
        drop(q);
        match claim {
            Claim::None => {}
            Claim::Unpark => lane.unpark(),
            Claim::Submit => lane.submit(),
        }
    }

    /// Queue `tasks` under one lock (cancelled instead once shut down).
    pub(crate) fn push<S: Submit>(
        lane: &Arc<S>,
        origin: Origin,
        tasks: impl IntoIterator<Item = Runnable>,
    ) {
        let state = lane.state();
        let mut q = state.lock();
        if q.closed {
            drop(q);
            tasks.into_iter().for_each(drop); // cancels the tasks, outside the lock
            return;
        }
        q.tasks.push_all(tasks, origin);
        Self::ask(lane, q);
    }

    pub(crate) fn close(&self) {
        let queued = {
            let mut q = self.lock();
            q.closed = true;
            std::mem::take(&mut q.tasks)
        };
        drop(queued); // cancel outside the lock: task drops may re-enter `push`
    }

    /// The consumer running this turn blocks: a backlog it would have
    /// drained gets a stand-in.
    pub(crate) fn block<S: Submit>(lane: &Arc<S>) {
        let mut q = lane.state().lock();
        q.blocked += 1;
        Self::ask(lane, q);
    }

    pub(crate) fn unblock(&self) {
        self.lock().blocked -= 1;
    }

    /// A consumer [`Submit::submit`] was counted for could not start (the OS
    /// refused a thread): undo its claim. If that leaves no consumer to drain
    /// the queue (none live but those blocked inside a task), the backlog is
    /// cancelled as a closed lane's would be, instead of waiting for a push
    /// that may never come. The lane stays open: the next push asks again.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn unstart(&self) {
        let stranded = {
            let mut q = self.lock();
            q.starting -= 1;
            q.live -= 1;
            (q.live == q.blocked).then(|| std::mem::take(&mut q.tasks))
        };
        drop(stranded); // cancel outside the lock: task drops may re-enter `push`
    }

    /// A submitted consumer reaches the queue (once per [`Submit::submit`]).
    pub(crate) fn arrive(&self) -> (Live<'_>, MutexGuard<'_, Queue>) {
        let mut q = self.lock();
        q.starting -= 1;
        (Live(Some(self)), q)
    }

    /// Drain the queue in [`Pace`]d batches, asking for the next consumer
    /// whenever a backlog is left. Returns the lock once the queue is empty,
    /// or `None` once a callback's time slice ran out with a backlog left:
    /// its successor is counted, and the caller resubmits.
    pub(crate) fn consume<'a, S: Submit>(
        lane: &'a Arc<S>,
        mut q: MutexGuard<'a, Queue>,
        pace: &mut Pace,
    ) -> Option<MutexGuard<'a, Queue>> {
        let state = lane.state();
        loop {
            // A fair share among the consumers running now (not the cap: a
            // backlog that only two drain is split two ways).
            let consumers = state.kind.consumers(q.live - q.parked - q.blocked);
            let batch = pace.take(&mut q.tasks, consumers);
            if batch[0].is_none() {
                return Some(q);
            }
            Self::ask(lane, q);
            let elapsed = pace.run(batch, |task| match state.kind {
                Kind::Async => crate::task::run_turn(task, lane),
                Kind::Blocking => task.run(),
            });
            q = state.lock();
            if let Some(slice) = S::YIELD_AFTER
                && !q.tasks.is_empty()
                && elapsed >= slice
            {
                // Hand the thread back so the OS interleaves its other
                // callbacks (timers, I/O).
                q.starting += 1;
                return None;
            }
        }
    }

    /// One callback consumer, owning one count of `lane`: drain, then
    /// retire, or pass the count on to the successor of a used-up slice.
    #[cfg(any(windows, target_vendor = "apple", test))]
    pub(crate) fn drain<S: Submit>(lane: Arc<S>) {
        let (live, q) = lane.state().arrive();
        if let Some(mut q) = Self::consume(&lane, q, &mut Pace::new()) {
            live.retire(&mut q);
        } else {
            live.hand_off();
            lane.resubmit();
        }
    }
}

impl LaneState {
    /// One thread consumer, owning one count of `lane`: drain, park with
    /// `wait` (which releases the lock while it waits and returns whether it
    /// timed out) until a push unparks it, and retire once the lane closes or
    /// a wait times out with nothing queued. An unpark consumed by a consumer
    /// that timed out meanwhile is not lost: the woken one finds the queue
    /// under the same lock.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn run_thread<'a, S: Submit>(
        lane: &'a Arc<S>,
        mut wait: impl FnMut(MutexGuard<'a, Queue>) -> (MutexGuard<'a, Queue>, bool),
    ) {
        let mut pace = Pace::new();
        let (live, mut q) = lane.state().arrive();
        loop {
            let Some(drained) = Self::consume(lane, q, &mut pace) else {
                unreachable!("rt: thread lanes never yield");
            };
            q = drained;
            if q.closed {
                break;
            }
            q.parked += 1;
            let timed_out;
            (q, timed_out) = wait(q);
            q.parked -= 1;
            let unparking = q.unparking.saturating_sub(1).min(q.parked);
            q.starting -= q.unparking - unparking;
            q.unparking = unparking;
            if timed_out && q.tasks.is_empty() {
                break;
            }
        }
        live.retire(&mut q);
    }
}

impl<S: Submit> WorkerPool for Arc<S> {
    fn block(&self) {
        LaneState::block(self);
    }

    fn unblock(&self) {
        self.state().unblock();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;
    use crate::task::{self, JoinHandle, Schedule};

    /// Callback consumers: each submit is a fresh thread running one callback.
    #[derive(Debug)]
    struct Callbacks(LaneState);

    impl Submit for Callbacks {
        const YIELD_AFTER: Option<Duration> = Some(Duration::from_micros(50));

        fn state(&self) -> &LaneState {
            &self.0
        }

        fn submit(self: &Arc<Self>) {
            let lane = Arc::clone(self);
            thread::spawn(move || LaneState::drain(lane));
        }
    }

    /// Thread consumers that park with a short idle timeout.
    #[derive(Debug)]
    struct Threads(LaneState, Condvar);

    impl Submit for Threads {
        const YIELD_AFTER: Option<Duration> = None;

        fn state(&self) -> &LaneState {
            &self.0
        }

        fn submit(self: &Arc<Self>) {
            let lane = Arc::clone(self);
            thread::spawn(move || {
                LaneState::run_thread(&lane, |q| {
                    let (q, t) = lane
                        .1
                        .wait_timeout(q, Duration::from_millis(1))
                        .expect("wait");
                    (q, t.timed_out())
                });
            });
        }

        fn unpark(&self) {
            self.1.notify_one();
        }
    }

    fn callbacks(parallel: usize) -> Arc<Callbacks> {
        Arc::new(Callbacks(LaneState::new(Kind::Async, parallel)))
    }

    fn threads(parallel: usize) -> Arc<Threads> {
        Arc::new(Threads(
            LaneState::new(Kind::Async, parallel),
            Condvar::new(),
        ))
    }

    struct Sched<S>(Arc<S>);

    impl<S: Submit> Schedule for Sched<S> {
        fn schedule(&self, task: Runnable) {
            LaneState::push(&self.0, Origin::Woken, [task]);
        }
    }

    fn spawn<S: Submit, F>(lane: &Arc<S>, f: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (r, h) = task::new(f, Sched(Arc::clone(lane)));
        LaneState::push(lane, Origin::Spawned, [r]);
        h
    }

    /// Every task runs, across consumers retiring and parking while tasks
    /// arrive, and all consumers retire once idle with balanced counts.
    fn churn<S: Submit>(lane: &Arc<S>) {
        let done = Arc::new(AtomicUsize::new(0));
        for round in 0..200 {
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    let d = Arc::clone(&done);
                    spawn(lane, async move {
                        d.fetch_add(1, Ordering::SeqCst);
                    })
                })
                .collect();
            for h in hs {
                crate::run(h);
            }
            if round % 50 == 0 {
                thread::sleep(Duration::from_millis(3)); // let consumers retire
            }
        }
        assert_eq!(done.load(Ordering::SeqCst), 1600, "every task ran");
        let start = std::time::Instant::now();
        while lane.state().lock().live > 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "consumers never retired"
            );
            thread::sleep(Duration::from_millis(1));
        }
        let q = lane.state().lock();
        assert_eq!(
            (q.starting, q.parked, q.unparking, q.blocked),
            (0, 0, 0, 0),
            "balanced"
        );
    }

    #[test]
    fn callbacks_never_lose_a_task() {
        churn(&callbacks(4));
    }

    #[test]
    fn threads_never_lose_a_wakeup() {
        churn(&threads(4));
    }

    /// Long tasks hand the thread back with a backlog left, and the
    /// successor drains the rest.
    #[test]
    fn callbacks_yield_with_a_backlog() {
        let lane = callbacks(1);
        let hs: Vec<_> = (0..20)
            .map(|_| spawn(&lane, async { thread::sleep(Duration::from_micros(100)) }))
            .collect();
        hs.into_iter().for_each(crate::run);
        assert!(lane.state().lock().tasks.is_empty(), "drained");
    }

    /// A consumer blocked inside a task gets a stand-in past the cap.
    #[test]
    fn blocked_consumer_gets_a_stand_in() {
        let lane = threads(1);
        let inner = Arc::clone(&lane);
        let v = crate::run(spawn(&lane, async move {
            crate::run(spawn(&inner, async { 7 }))
        }));
        assert_eq!(v, 7, "the nested task ran while its parent blocked");
    }

    /// A lane whose consumers fail to start while `refuse` is set.
    #[derive(Debug)]
    struct Flaky(LaneState, std::sync::atomic::AtomicBool);

    impl Submit for Flaky {
        fn state(&self) -> &LaneState {
            &self.0
        }

        fn submit(self: &Arc<Self>) {
            if self.1.load(Ordering::SeqCst) {
                self.0.unstart();
            } else {
                let lane = Arc::clone(self);
                thread::spawn(move || LaneState::drain(lane));
            }
        }
    }

    /// A consumer that cannot start, with none left to drain, cancels the
    /// backlog instead of stranding it; the next push starts one again.
    #[test]
    fn a_failed_start_with_no_consumer_cancels_the_backlog() {
        let lane = Arc::new(Flaky(
            LaneState::new(Kind::Async, 1),
            std::sync::atomic::AtomicBool::new(true),
        ));
        let h = spawn(&lane, async { 1 });
        assert!(h.is_finished(), "cancelled, not stranded");
        {
            let q = lane.state().lock();
            assert_eq!((q.starting, q.live, q.tasks.len()), (0, 0, 0), "balanced");
        }
        lane.1.store(false, Ordering::SeqCst);
        assert_eq!(crate::run(spawn(&lane, async { 2 })), 2, "started again");
    }

    #[test]
    fn close_cancels_pending() {
        let lane = callbacks(1);
        lane.state().close();
        assert!(
            spawn(&lane, async { 1 }).is_finished(),
            "cancelled immediately"
        );
    }
}
