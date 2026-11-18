//! Lane run queue (Windows and Linux lanes): woken tasks run before newly
//! spawned ones, so in-flight work (timer / I/O wakes) is not stuck behind a
//! spawn backlog; every [`FRESH_INTERVAL`]th pop prefers a new task so a
//! stream of wakes cannot starve spawns. [`RunQueue::wants_consumer`] paces
//! how many consumers a backlog wakes and [`Pace`] sizes a consumer's
//! batches. Pure data structures (plus one clock read per batch).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Pops per forced fresh-first pop.
const FRESH_INTERVAL: u32 = 61;
/// Most tasks one [`RunQueue::pop_batch`] takes.
pub(crate) const BATCH: usize = 32;
/// Per-task cost below which batching pays (a lock round trip is ~0.1 µs).
const CHEAP: Duration = Duration::from_micros(2);

/// Why a task is being queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Already ran; woken again.
    Woken,
    /// Newly spawned.
    Spawned,
}

/// How a backlog wakes consumers ([`RunQueue::wants_consumer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ramp {
    /// Async lanes: one consumer on its way at a time, and each one that pops
    /// with a backlog left asks again, so the pool grows only while a backlog
    /// persists (a burst of tiny tasks doesn't wake every thread to contend).
    Chain,
    /// Blocking lanes: one per queued job, since each may block.
    PerJob,
}

/// One consumer's take of a `len` backlog that `consumers` drain right now:
/// `len / consumers + 1`, at most [`BATCH`] (tokio's inject pull, but split by
/// the consumers actually running instead of the pool's ceiling, so a backlog
/// two threads drain costs two locks per share, not sixteen).
pub(crate) const fn fair_share(len: usize, consumers: usize) -> usize {
    let n = len / if consumers == 0 { 1 } else { consumers };
    if n < BATCH { n + 1 } else { BATCH }
}

/// Two FIFOs: woken tasks, then new ones.
#[derive(Debug)]
pub(crate) struct RunQueue<T> {
    woken: VecDeque<T>,
    fresh: VecDeque<T>,
    pops: u32,
}

impl<T> Default for RunQueue<T> {
    fn default() -> Self {
        Self {
            woken: VecDeque::new(),
            fresh: VecDeque::new(),
            pops: 0,
        }
    }
}

impl<T> RunQueue<T> {
    pub(crate) fn push(&mut self, task: T, origin: Origin) {
        match origin {
            Origin::Woken => self.woken.push_back(task),
            Origin::Spawned => self.fresh.push_back(task),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.woken.len() + self.fresh.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.woken.is_empty() && self.fresh.is_empty()
    }

    pub(crate) fn pop(&mut self) -> Option<T> {
        self.pops = self.pops.wrapping_add(1);
        if self.pops.is_multiple_of(FRESH_INTERVAL) {
            self.fresh.pop_front().or_else(|| self.woken.pop_front())
        } else {
            self.woken.pop_front().or_else(|| self.fresh.pop_front())
        }
    }

    /// Whether to wake one more consumer, given `coming` already woken but not
    /// yet popping, under `ramp`.
    pub(crate) fn wants_consumer(&self, coming: usize, ramp: Ramp) -> bool {
        let spread = match ramp {
            Ramp::Chain => 1,
            Ramp::PerJob => usize::MAX,
        };
        coming < self.len().min(spread)
    }

    /// A fair share for one of `consumers` draining now: see [`fair_share`].
    pub(crate) fn share(&self, consumers: usize) -> usize {
        fair_share(self.len(), consumers)
    }

    /// Up to `n` (≤ [`BATCH`]) tasks under one lock.
    pub(crate) fn pop_batch(&mut self, n: usize) -> [Option<T>; BATCH] {
        let n = n.min(BATCH);
        let mut batch = [const { None }; BATCH];
        for slot in &mut batch[..n] {
            *slot = self.pop();
        }
        batch
    }
}

/// Paces one consumer's drain loop: it takes one task at a time until tasks
/// prove cheap, then fair-share batches, so heavy tasks stay spread across
/// threads (no static partitioning onto a slow core) while tiny ones pay one
/// lock per batch.
#[derive(Debug)]
pub(crate) struct Pace {
    start: Instant,
    mark: Instant,
    cheap: bool,
}

impl Pace {
    pub(crate) fn new() -> Self {
        let now = Instant::now();
        Self {
            start: now,
            mark: now,
            cheap: false,
        }
    }

    /// Next batch for one of `consumers` draining `q` now.
    pub(crate) fn take<T>(&self, q: &mut RunQueue<T>, consumers: usize) -> [Option<T>; BATCH] {
        q.pop_batch(if self.cheap { q.share(consumers) } else { 1 })
    }

    /// Record that the last batch ran `n` tasks; returns the time since [`new`](Self::new).
    pub(crate) fn ran(&mut self, n: usize) -> Duration {
        self.ran_at(n, Instant::now())
    }

    fn ran_at(&mut self, n: usize, now: Instant) -> Duration {
        self.cheap = now - self.mark < CHEAP * n as u32;
        self.mark = now;
        now - self.start
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    /// With `fresh` non-empty, a fresh task is popped within `FRESH_INTERVAL`
    /// pops however many wakes arrive meanwhile.
    pub(super) fn fresh_not_starved(start: u32) {
        let mut q = RunQueue {
            pops: start,
            ..RunQueue::default()
        };
        q.push(1u8, Origin::Spawned);
        for _ in 0..FRESH_INTERVAL {
            q.push(0, Origin::Woken);
            if q.pop() == Some(1) {
                return;
            }
        }
        panic!("fresh task starved");
    }

    /// A share is never empty, never above [`BATCH`], and never more than a
    /// backlog holds (plus the one being asked for).
    pub(super) fn share_bounds(len: usize, consumers: usize) {
        let n = fair_share(len, consumers);
        assert!((1..=BATCH).contains(&n), "bounded share");
        assert!(n - 1 <= len, "no more than the backlog");
        if consumers > 1 {
            assert!(n - 1 <= len / 2, "split among consumers");
        }
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    #[kani::unwind(63)]
    fn fresh_not_starved() {
        super::checks::fresh_not_starved(kani::any());
    }

    #[kani::proof]
    fn share_bounds() {
        super::checks::share_bounds(kani::any(), kani::any());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn woken_first_fifo() {
        let mut q = RunQueue::default();
        q.push(1, Origin::Spawned);
        q.push(2, Origin::Woken);
        q.push(3, Origin::Woken);
        q.push(4, Origin::Spawned);
        let order: Vec<_> = std::iter::from_fn(|| q.pop()).collect();
        assert_eq!(order, [2, 3, 1, 4], "woken FIFO, then fresh FIFO");
    }

    #[test]
    fn fresh_not_starved() {
        for start in [0, 1, 59, 60, 61, u32::MAX] {
            checks::fresh_not_starved(start);
        }
    }

    #[test]
    fn wake_ramp() {
        let mut q = RunQueue::default();
        assert!(!q.wants_consumer(0, Ramp::Chain), "empty");
        for i in 0..3 {
            q.push(i, Origin::Spawned);
        }
        assert!(q.wants_consumer(0, Ramp::Chain), "chain: one");
        assert!(
            !q.wants_consumer(1, Ramp::Chain),
            "chain: one on its way at a time"
        );
        assert!(q.wants_consumer(2, Ramp::PerJob), "per job");
        assert!(!q.wants_consumer(3, Ramp::PerJob), "capped by jobs");
    }

    #[test]
    fn batch_is_fair_share() {
        let mut q = RunQueue::default();
        for i in 0..100 {
            q.push(i, Origin::Woken);
        }
        let n = |b: [Option<i32>; BATCH]| b.iter().flatten().count();
        assert_eq!(q.share(16), 100 / 16 + 1, "share of the backlog");
        assert_eq!(q.share(1), BATCH, "capped");
        assert_eq!(q.share(0), BATCH, "no consumers counted yet: one");
        for (len, consumers) in [
            (0, 0),
            (0, 4),
            (7, 2),
            (100, 3),
            (usize::MAX, 1),
            (5, usize::MAX),
        ] {
            checks::share_bounds(len, consumers);
        }
        assert_eq!(n(q.pop_batch(usize::MAX)), BATCH, "capped pop");
        assert_eq!(n(RunQueue::<i32>::default().pop_batch(4)), 0, "empty");
    }

    #[test]
    fn pace_batches_only_cheap_tasks() {
        let mut q = RunQueue::default();
        for i in 0..100 {
            q.push(i, Origin::Spawned);
        }
        let mut pace = Pace::new();
        let n = |b: [Option<i32>; BATCH]| b.iter().flatten().count();
        assert_eq!(n(pace.take(&mut q, 4)), 1, "one until proven cheap");
        let t0 = pace.mark;
        pace.ran_at(1, t0 + CHEAP / 2);
        assert!(n(pace.take(&mut q, 4)) > 1, "cheap: batch");
        pace.ran_at(1, t0 + CHEAP * 4);
        assert_eq!(n(pace.take(&mut q, 4)), 1, "heavy: one");
    }
}
