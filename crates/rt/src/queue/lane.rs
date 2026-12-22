//! A lane: one [`RunQueue`] of tasks plus the count of the consumers
//! draining it, shared by every backend that queues tasks itself (Windows
//! thread-pool work objects, a GCD queue, Linux's own threads). A backend's
//! lane type owns a [`LaneState`] and says only how a consumer starts
//! ([`Submit`]); the accounting and the drain loop are here, once.
//!
//! A push asks for a consumer only while the queue wants one
//! ([`RunQueue::wants_consumer`]) and fewer than `parallel` are live, not
//! counting those blocked inside a task ([`WorkerPool`]). Every decision is
//! made under the lane lock; the start or unpark it decides on runs after
//! the lock is released.
//!
//! Two kinds of consumer ([`Submit::YIELD_AFTER`]):
//! - **callbacks** (Windows, Apple): an OS callback per submit runs
//!   [`LaneState::drain`]: it drains until the queue is empty and returns, or
//!   hands its thread back after a time slice with a backlog left,
//!   resubmitting itself.
//! - **threads** (Linux): a started thread drains ([`LaneState::consume`]),
//!   then parks on the lane lock until a push unparks it or it times out.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::{Kind, Origin, Pace, RunQueue};
use crate::task::{Runnable, WorkerPool};

/// How long a draining callback runs before yielding its worker to the OS pool.
const SLICE: Duration = Duration::from_millis(1);

/// A backend's lane: its [`LaneState`] and how one more consumer starts.
pub(crate) trait Submit: Sized + Send + Sync + 'static {
    /// `Some(slice)`: consumers are OS callbacks that return once the queue
    /// is empty, and after `slice` with a backlog left. `None`: consumers
    /// are threads that park when the queue is empty.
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
#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
pub(crate) struct Queue<T = Runnable> {
    pub(crate) tasks: RunQueue<T>,
    /// Consumers submitted or unparked that have not reached the queue yet.
    pub(crate) starting: usize,
    /// Consumers submitted that have not retired.
    pub(crate) live: usize,
    /// Of `live`, parked waiting for work.
    pub(crate) parked: usize,
    /// Of `starting`, unparks not yet consumed (`<= parked`).
    pub(crate) unparking: usize,
    /// Of `live`, blocked inside a task (not counted against `parallel`).
    pub(crate) blocked: usize,
    pub(crate) closed: bool,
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
    /// Whether the queue wants one more consumer of a `kind` lane capped at
    /// `parallel`: a parked one if any is left to unpark (thread lanes),
    /// else a new one under the cap. Counts it.
    pub(crate) fn claim(
        &mut self,
        kind: Kind,
        parallel: usize,
        yield_after: Option<Duration>,
    ) -> Claim {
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

    /// A consumer counted by [`claim`](Self::claim) did not start. Returns
    /// the backlog left to no consumer.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn unstart(&mut self) -> Option<RunQueue<T>> {
        self.starting -= 1;
        self.live -= 1;
        (self.live == self.blocked).then(|| std::mem::take(&mut self.tasks))
    }

    /// A parked thread consumer woke (unparked, timed out or spuriously),
    /// back under the lock. An unpark is consumed by whichever wakes first;
    /// one left over beyond the consumers still parked found nobody to wake.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn unparked(&mut self) {
        self.parked -= 1;
        let unparking = self.unparking.saturating_sub(1).min(self.parked);
        self.starting -= self.unparking - unparking;
        self.unparking = unparking;
    }
}

/// What a claim decided; acted on after the lock is released.
#[must_use]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Claim {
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
/// without [`retire`](Self::retire) or [`hand_off`](Self::hand_off) (a
/// task's panic unwinding out of its drain) it retires itself, so `live`
/// never leaks.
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

    #[cfg(windows)]
    #[cfg_attr(not(test), expect(dead_code, reason = "read by the Windows tests"))]
    pub(crate) const fn parallel(&self) -> usize {
        self.parallel
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

    /// Stop accepting tasks; cancel the queued ones (outside the lock: task
    /// drops may re-enter `push`).
    pub(crate) fn close(&self) {
        let queued = {
            let mut q = self.lock();
            q.closed = true;
            std::mem::take(&mut q.tasks)
        };
        drop(queued);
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
    /// refused a thread): undo its claim. If that leaves no consumer to
    /// drain the queue, the backlog is cancelled as a closed lane's would be,
    /// instead of waiting for a push that may never come.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn unstart(&self) {
        let stranded = self.lock().unstart();
        drop(stranded); // cancel outside the lock
    }

    /// A submitted consumer reaches the queue (once per [`Submit::submit`]).
    pub(crate) fn arrive(&self) -> (Live<'_>, MutexGuard<'_, Queue>) {
        let mut q = self.lock();
        q.starting -= 1;
        (Live(Some(self)), q)
    }

    /// Drain the queue in [`Pace`]d batches, asking for the next consumer
    /// whenever a backlog is left. Returns the lock once the queue is empty,
    /// or `None` once a callback's slice ran out with a backlog left: its
    /// successor is counted, and the caller resubmits.
    pub(crate) fn consume<'a, S: Submit>(
        lane: &'a Arc<S>,
        mut q: MutexGuard<'a, Queue>,
        pace: &mut Pace,
    ) -> Option<MutexGuard<'a, Queue>> {
        let state = lane.state();
        loop {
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

    /// One thread consumer, owning one count of `lane`: drain, park with
    /// `wait` (which releases the lock while it waits and returns whether it
    /// timed out) until a push unparks it, and retire once the lane closes
    /// or a wait times out with nothing queued.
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
            // Time the next batch from now: the park is not task cost.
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

#[cfg(all(test, not(loom)))]
mod tests;
