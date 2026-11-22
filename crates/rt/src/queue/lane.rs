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

/// The queue and its consumers, guarded by the lane lock. Its transitions
/// are the methods below, shared with the model test.
#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
pub(crate) struct Queue<T = Runnable> {
    tasks: RunQueue<T>,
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

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self {
            tasks: RunQueue::default(),
            starting: 0,
            live: 0,
            parked: 0,
            unparking: 0,
            blocked: 0,
            closed: false,
        }
    }
}

impl<T> Queue<T> {
    /// Consumers submitted that have not retired.
    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    pub(crate) fn live(&self) -> usize {
        self.live
    }

    /// Whether the queue wants one more consumer of a `kind` lane capped at
    /// `parallel` whose consumers yield after `yield_after`
    /// ([`Submit::YIELD_AFTER`]): a parked one if any is left to unpark
    /// (thread lanes), else a new one under the cap. Counts it.
    fn claim(&mut self, kind: Kind, parallel: usize, yield_after: Option<Duration>) -> Claim {
        if !self
            .tasks
            .wants_consumer(self.starting, self.live - self.parked - self.blocked, kind)
        {
            Claim::None
        } else if yield_after.is_none() && self.unparking < self.parked {
            self.unparking += 1;
            self.starting += 1;
            Claim::Unpark
        } else if self.live - self.blocked < parallel {
            self.starting += 1;
            self.live += 1;
            Claim::Submit
        } else {
            Claim::None
        }
    }

    /// A consumer counted by [`claim`](Self::claim) did not start: see
    /// [`LaneState::unstart`]. Returns the backlog left to no consumer.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    fn unstart(&mut self) -> Option<RunQueue<T>> {
        self.starting -= 1;
        self.live -= 1;
        (self.live == self.blocked).then(|| std::mem::take(&mut self.tasks))
    }

    /// A parked thread consumer woke (unparked, timed out or spuriously),
    /// back under the lock. An unpark claimed for a parked consumer is
    /// consumed by whichever wakes first; one left over beyond the consumers
    /// still parked found nobody to wake.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    fn unparked(&mut self) {
        self.parked -= 1;
        let unparking = self.unparking.saturating_sub(1).min(self.parked);
        self.starting -= self.unparking - unparking;
        self.unparking = unparking;
    }
}

/// What a claim decided; acted on after the lock is released.
#[must_use]
#[derive(Clone, Copy)]
#[cfg_attr(test, derive(PartialEq, Eq, Hash, Debug))]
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

    /// Claim the consumer the queue wants, if any, and start it outside the lock.
    fn ask<S: Submit>(lane: &Arc<S>, mut q: MutexGuard<'_, Queue>) {
        let state = lane.state();
        let claim = q.claim(state.kind, state.parallel, S::YIELD_AFTER);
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
        let stranded = self.lock().unstart();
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
            let spare = q.tasks.spare();
            live.retire(&mut q);
            drop(q);
            drop(spare); // a burst's storage, freed outside the lock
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
            if let Some(spare) = q.tasks.spare() {
                // A burst's storage, freed outside the lock; then look again.
                drop(q);
                drop(spare);
                q = lane.state().lock();
                continue;
            }
            q.parked += 1;
            let timed_out;
            (q, timed_out) = wait(q);
            q.unparked();
            if timed_out && q.tasks.is_empty() {
                break;
            }
            // Time the next batch from now: the park is not task cost, and
            // a stale mark would make the queue look abandoned. The queue's
            // cheap/heavy verdict still sizes that first batch.
            pace = Pace::new();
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

    /// Thread consumers that park, for at most their idle timeout.
    #[derive(Debug)]
    struct Threads(LaneState, Condvar, Duration);

    impl Submit for Threads {
        const YIELD_AFTER: Option<Duration> = None;

        fn state(&self) -> &LaneState {
            &self.0
        }

        fn submit(self: &Arc<Self>) {
            let lane = Arc::clone(self);
            thread::spawn(move || {
                LaneState::run_thread(&lane, |q| {
                    let (q, t) = lane.1.wait_timeout(q, lane.2).expect("wait");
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
            Duration::from_millis(1),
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

    /// A lane whose consumer the test runs itself.
    #[derive(Debug)]
    struct Manual(LaneState);

    impl Submit for Manual {
        const YIELD_AFTER: Option<Duration> = None;

        fn state(&self) -> &LaneState {
            &self.0
        }

        fn submit(self: &Arc<Self>) {}
    }

    /// A thread consumer that parked takes its next batch as of its wake:
    /// the park is neither task cost nor a sign of a stalled drainer (a
    /// batch marked as taken before the park would make producers start
    /// consumers they do not need).
    #[test]
    #[cfg_attr(miri, ignore = "timing")]
    fn a_park_is_not_counted_as_task_cost() {
        const IDLE: Duration = Duration::from_millis(30);
        let lane = Arc::new(Manual(LaneState::new(Kind::Async, 1)));
        let seen = Arc::new(Mutex::new(None::<Duration>));
        let task = |record: bool| {
            let (own, seen) = (Arc::clone(&lane), Arc::clone(&seen));
            let job = async move {
                if record {
                    let took = own.0.lock().tasks.took.expect("a batch was taken");
                    *seen.lock().expect("seen") = Some(took.elapsed());
                }
            };
            task::new(job, Sched(Arc::clone(&lane))).0
        };
        LaneState::push(&lane, Origin::Spawned, [task(false)]);
        let mut waits = 0;
        LaneState::run_thread(&lane, |q| {
            waits += 1;
            drop(q);
            if waits == 1 {
                // Idle for a while; then a task arrives and unparks us.
                thread::sleep(IDLE);
                LaneState::push(&lane, Origin::Spawned, [task(true)]);
            }
            (lane.0.lock(), waits > 1)
        });
        let since = seen.lock().expect("seen").expect("the task ran");
        assert!(
            since < IDLE,
            "the batch was dated before the park: {since:?}"
        );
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

    /// Where one modelled thread consumer is.
    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    enum At {
        Gone,
        /// Submitted, not yet at the queue.
        Starting,
        /// About to lock the queue for its next task.
        Draining,
        /// Popped `task`; starts or unparks what the pop claimed, then runs it.
        Popped(Claim, u8),
        Running(u8),
        /// Its task blocked (counted): starts what that claimed, then waits.
        Blocking(Claim),
        Blocked,
        /// Waiting on the condition variable; `notified` by an unpark.
        Parked {
            notified: bool,
        },
    }

    /// One modelled lane: the real [`Queue`] transitions, its consumers, and
    /// a producer pushing tasks `0..TASKS` (task 0 blocks its consumer until
    /// the others ran: a parent waiting on its children).
    #[derive(Clone, PartialEq, Eq, Hash, Debug)]
    struct World {
        q: Queue<u8>,
        at: [At; 4],
        pushed: u8,
        /// The producer's claim, acted on after its push.
        pending: Option<Claim>,
        ran: u8,
    }

    const TASKS: u8 = 4;
    const PARALLEL: usize = 2;

    impl World {
        fn count(&self, f: impl Fn(At) -> bool) -> usize {
            self.at.iter().filter(|&&a| f(a)).count()
        }

        /// Start or unpark what `claim` asked for (an unpark wakes any one
        /// waiting consumer, or none).
        fn act(mut self, claim: Claim) -> Vec<Self> {
            match claim {
                Claim::None => vec![self],
                Claim::Submit => {
                    let free = self.at.iter().position(|&a| a == At::Gone);
                    self.at[free.expect("model: more consumers than slots")] = At::Starting;
                    vec![self]
                }
                Claim::Unpark => {
                    let waiting = (0..4).filter(|&i| self.at[i] == At::Parked { notified: false });
                    let woken: Vec<_> = waiting
                        .map(|i| {
                            let mut w = self.clone();
                            w.at[i] = At::Parked { notified: true };
                            w
                        })
                        .collect();
                    if woken.is_empty() { vec![self] } else { woken }
                }
            }
        }

        /// Consumer `i` holds the lock at the top of its drain loop: pop a
        /// task (and claim the next consumer, as `consume` asks), or park.
        fn drain(mut self, i: usize) -> Self {
            let popped = self.q.tasks.pop();
            // The pop count only orders woken vs new tasks (every task here
            // is new): left out of the state, or every spurious wake is new.
            self.q.tasks.pops = 0;
            self.at[i] = if let Some(t) = popped {
                At::Popped(self.q.claim(Kind::Async, PARALLEL, None), t)
            } else {
                self.q.parked += 1;
                At::Parked { notified: false }
            };
            self
        }

        fn moves(&self) -> Vec<Self> {
            let mut next = Vec::new();
            if let Some(claim) = self.pending {
                let mut w = self.clone();
                w.pending = None;
                next.extend(w.act(claim));
            } else if self.pushed < TASKS {
                let mut w = self.clone();
                w.q.tasks.push_all([w.pushed], Origin::Spawned);
                w.pending = Some(w.q.claim(Kind::Async, PARALLEL, None));
                w.pushed += 1;
                next.push(w);
            }
            for i in 0..4 {
                let mut w = self.clone();
                match self.at[i] {
                    At::Starting => {
                        w.q.starting -= 1;
                        next.push(w.drain(i));
                    }
                    At::Draining => next.push(w.drain(i)),
                    At::Popped(claim, t) => {
                        w.at[i] = At::Running(t);
                        next.extend(w.act(claim));
                    }
                    At::Running(0) if self.ran < TASKS - 1 => {
                        w.q.blocked += 1;
                        w.at[i] = At::Blocking(w.q.claim(Kind::Async, PARALLEL, None));
                        next.push(w);
                    }
                    At::Running(_) => {
                        w.ran += 1;
                        w.at[i] = At::Draining;
                        next.push(w);
                    }
                    At::Blocking(claim) => {
                        w.at[i] = At::Blocked;
                        next.extend(w.act(claim));
                    }
                    At::Blocked if self.ran == TASKS - 1 => {
                        w.q.blocked -= 1;
                        w.at[i] = At::Running(0);
                        next.push(w);
                    }
                    At::Gone | At::Blocked => {}
                    At::Parked { notified } => {
                        // Woken by the unpark, a timeout, or spuriously.
                        let wakes = [(notified, false), (true, true), (true, false)];
                        for (_, timed_out) in wakes.into_iter().filter(|w| w.0) {
                            let mut w = self.clone();
                            w.q.unparked();
                            if timed_out && w.q.tasks.is_empty() {
                                w.q.live -= 1;
                                w.at[i] = At::Gone;
                                next.push(w);
                            } else {
                                next.push(w.drain(i));
                            }
                        }
                    }
                }
            }
            next
        }

        fn check(&self) {
            let q = &self.q;
            // Claimed starts not yet acted on are already counted.
            let submits = usize::from(self.pending == Some(Claim::Submit))
                + self.count(|a| {
                    matches!(
                        a,
                        At::Popped(Claim::Submit, _) | At::Blocking(Claim::Submit)
                    )
                });
            assert!(q.unparking <= q.parked, "unparks for parked ones: {self:?}");
            assert_eq!(
                q.live,
                self.count(|a| a != At::Gone) + submits,
                "live: {self:?}"
            );
            assert_eq!(
                q.parked,
                self.count(|a| matches!(a, At::Parked { .. })),
                "parked: {self:?}"
            );
            assert_eq!(
                q.blocked,
                self.count(|a| matches!(a, At::Blocking(_) | At::Blocked)),
                "blocked: {self:?}"
            );
            assert_eq!(
                q.starting,
                self.count(|a| a == At::Starting) + q.unparking + submits,
                "starting: {self:?}"
            );
            // Nothing left that moves without a timeout: then nothing may be
            // queued (a task waiting for an idle timeout is a lost wakeup).
            let busy = self.pending.is_some()
                || self.pushed < TASKS
                || self.at.iter().any(|&a| {
                    !matches!(a, At::Gone | At::Blocked | At::Parked { notified: false })
                });
            if !busy {
                assert!(q.tasks.is_empty(), "a task waits for a timeout: {self:?}");
            }
        }
    }

    /// Every interleaving of a thread lane capped at two consumers: a
    /// producer, consumers that park, time out, wake spuriously and block
    /// inside a task (whose stand-in must run its children). The counts
    /// match the consumers at every step, no task ever waits for an idle
    /// timeout, and every run ends with every task run and every count back
    /// at zero.
    #[test]
    #[cfg_attr(miri, ignore = "exhaustive model: minutes under Miri")]
    fn thread_lane_accounting_model() {
        use std::collections::{HashSet, VecDeque};
        let start = World {
            q: Queue::default(),
            at: [At::Gone; 4],
            pushed: 0,
            pending: None,
            ran: 0,
        };
        let mut seen = HashSet::from([start.clone()]);
        let mut todo = VecDeque::from([start]);
        let mut ends = 0;
        while let Some(w) = todo.pop_front() {
            w.check();
            let next = w.moves();
            if next.is_empty() {
                ends += 1;
                assert_eq!(w.ran, TASKS, "every task ran: {w:?}");
                assert_eq!(
                    (
                        w.q.starting,
                        w.q.live,
                        w.q.parked,
                        w.q.unparking,
                        w.q.blocked
                    ),
                    (0, 0, 0, 0, 0),
                    "balanced: {w:?}"
                );
            }
            for n in next {
                if seen.insert(n.clone()) {
                    todo.push_back(n);
                }
            }
        }
        assert!(ends > 0 && seen.len() > 1_000, "explored: {}", seen.len());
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
