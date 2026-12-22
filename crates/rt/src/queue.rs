//! Lane run queue: woken tasks run before newly spawned ones, so in-flight
//! work (timer / I/O wakes) is not stuck behind a spawn backlog; every
//! [`FRESH_INTERVAL`]th pop prefers a new task so a stream of wakes cannot
//! starve spawns. [`RunQueue::wants_consumer`] paces how many consumers a
//! backlog wakes (by lane [`Kind`]) and [`Pace`] sizes a consumer's batches.
//! Pure data structures (plus one clock read per batch).

use std::collections::VecDeque;
use std::mem;
use std::time::{Duration, Instant};

/// Pops per forced fresh-first pop.
pub(crate) const FRESH_INTERVAL: u32 = 61;
/// Most tasks one [`RunQueue::pop_batch`] takes.
pub(crate) const BATCH: usize = 32;
/// Per-task cost below which batching pays (a lock round trip is ~0.1 µs).
const CHEAP: Duration = Duration::from_micros(2);
/// Longest a draining consumer takes to come back for cheap tasks: one full
/// batch of them. Past it, it may be stuck in a task that turned out heavy.
const BACK_WITHIN: Duration = Duration::from_micros(2 * BATCH as u64);
/// Queue slots an emptied queue keeps; storage a burst grew past this is
/// released ([`RunQueue::spare`]).
const KEEP: usize = 1024;

/// Why a task is being queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Already ran; woken again.
    Woken,
    /// Newly spawned.
    Spawned,
}

/// What a lane runs: how a backlog wakes consumers and how they split it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Futures, run as worker turns. One consumer on its way at a time, and
    /// each one that pops with a backlog left asks again, so the pool grows
    /// only while a backlog persists.
    Async,
    /// Jobs that may block: one consumer per queued job, one job per pop.
    #[cfg_attr(
        all(target_vendor = "apple", not(test)),
        expect(dead_code, reason = "Apple submits blocking jobs directly to GCD")
    )]
    Blocking,
}

impl Kind {
    /// How many consumers a [`fair_share`] splits a backlog among, given
    /// `running` now (blocking lanes: a share of one).
    pub(crate) const fn consumers(self, running: usize) -> usize {
        match self {
            Self::Async => running,
            Self::Blocking => usize::MAX,
        }
    }
}

/// One consumer's take of a `len` backlog that `consumers` drain right now:
/// `len / consumers + 1`, at most [`BATCH`] (split by the consumers actually
/// running, not the pool's ceiling).
pub(crate) const fn fair_share(len: usize, consumers: usize) -> usize {
    let n = len / if consumers == 0 { 1 } else { consumers };
    if n < BATCH { n + 1 } else { BATCH }
}

/// Two FIFOs: woken tasks, then new ones.
#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
pub(crate) struct RunQueue<T> {
    woken: VecDeque<T>,
    fresh: VecDeque<T>,
    pub(crate) pops: u32,
    /// The latest consumer's verdict on task cost ([`Pace`]).
    cheap: bool,
    /// When the latest consumer batch was taken.
    pub(crate) took: Option<Instant>,
}

impl<T> Default for RunQueue<T> {
    fn default() -> Self {
        Self {
            woken: VecDeque::new(),
            fresh: VecDeque::new(),
            pops: 0,
            cheap: false,
            took: None,
        }
    }
}

impl<T> RunQueue<T> {
    /// Queue every task of `tasks` as `origin`.
    pub(crate) fn push_all(&mut self, tasks: impl IntoIterator<Item = T>, origin: Origin) {
        let fifo = match origin {
            Origin::Woken => &mut self.woken,
            Origin::Spawned => &mut self.fresh,
        };
        // One `push_back` per task: `extend` would add a reserving copy of
        // the loop per iterator type for queues rarely short of room.
        tasks.into_iter().for_each(|t| fifo.push_back(t));
    }

    pub(crate) fn len(&self) -> usize {
        self.woken.len() + self.fresh.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.woken.is_empty() && self.fresh.is_empty()
    }

    /// The storage of an emptied queue that a burst grew past [`KEEP`]
    /// slots, for the caller to free outside the lock.
    pub(crate) fn spare(&mut self) -> Option<[VecDeque<T>; 2]> {
        (self.is_empty() && self.woken.capacity() + self.fresh.capacity() > KEEP)
            .then(|| [mem::take(&mut self.woken), mem::take(&mut self.fresh)])
    }

    pub(crate) fn pop(&mut self) -> Option<T> {
        self.pops = self.pops.wrapping_add(1);
        if self.pops.is_multiple_of(FRESH_INTERVAL) {
            self.fresh.pop_front().or_else(|| self.woken.pop_front())
        } else {
            self.woken.pop_front().or_else(|| self.fresh.pop_front())
        }
    }

    /// Whether to wake one more consumer of a `kind` lane, given `coming`
    /// already woken but not yet popping and `draining` popping now.
    ///
    /// An async backlog of cheap new tasks that the draining consumers take
    /// in their next batch gets no extra consumer, as long as a batch was
    /// taken within [`BACK_WITHIN`] (a woken consumer would arrive after they
    /// emptied the queue, only to contend for the lock). Woken tasks (I/O,
    /// timers: someone waits on them) always ask.
    pub(crate) fn wants_consumer(&self, coming: usize, draining: usize, kind: Kind) -> bool {
        match kind {
            Kind::Async => {
                coming == 0
                    && !self.is_empty()
                    && !(self.cheap
                        && self.woken.is_empty()
                        && self.fresh.len() <= draining.saturating_mul(BATCH)
                        && self.took.is_some_and(|t| t.elapsed() < BACK_WITHIN))
            }
            Kind::Blocking => coming < self.len(),
        }
    }

    /// A fair share for one of `consumers` draining now.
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

/// Paces one consumer's drain loop: one task at a time until tasks prove
/// cheap, then fair-share batches, so heavy tasks stay spread across
/// threads while tiny ones pay one lock per batch.
#[derive(Debug)]
pub(crate) struct Pace {
    start: Instant,
    mark: Instant,
    /// `None` until this consumer timed a batch: the queue's verdict then.
    cheap: Option<bool>,
}

impl Pace {
    pub(crate) fn new() -> Self {
        let now = Instant::now();
        Self {
            start: now,
            mark: now,
            cheap: None,
        }
    }

    /// Next batch for one of `consumers` draining `q` now.
    pub(crate) fn take<T>(&self, q: &mut RunQueue<T>, consumers: usize) -> [Option<T>; BATCH] {
        if let Some(cheap) = self.cheap {
            q.cheap = cheap;
        }
        q.took = Some(self.mark);
        q.pop_batch(if q.cheap { q.share(consumers) } else { 1 })
    }

    /// Run `batch` with `run`, timing it to size the next one; returns the
    /// time since [`new`](Self::new).
    pub(crate) fn run<T>(&mut self, batch: [Option<T>; BATCH], mut run: impl FnMut(T)) -> Duration {
        let n = batch.into_iter().flatten().fold(0, |n, task| {
            run(task);
            n + 1
        });
        self.ran_at(n, Instant::now())
    }

    fn ran_at(&mut self, n: usize, now: Instant) -> Duration {
        self.cheap = Some(now - self.mark < CHEAP * n as u32);
        self.mark = now;
        now - self.start
    }
}

pub(crate) mod lane;

#[cfg(all(test, not(loom)))]
mod tests {
    use super::{
        BACK_WITHIN, BATCH, CHEAP, FRESH_INTERVAL, Instant, KEEP, Kind, Origin, Pace, RunQueue,
        fair_share,
    };

    /// With `fresh` non-empty, a fresh task is popped within `FRESH_INTERVAL`
    /// pops however many wakes arrive meanwhile.
    fn fresh_not_starved_from(start: u32) {
        let mut q = RunQueue {
            pops: start,
            ..RunQueue::default()
        };
        q.push_all([1u8], Origin::Spawned);
        for _ in 0..FRESH_INTERVAL {
            q.push_all([0], Origin::Woken);
            if q.pop() == Some(1) {
                return;
            }
        }
        panic!("fresh task starved (start {start})");
    }

    /// A share is never empty, never above [`BATCH`], never more than the
    /// backlog (plus the one asked for), and split among consumers.
    fn share_bounds(len: usize, consumers: usize) {
        let n = fair_share(len, consumers);
        assert!((1..=BATCH).contains(&n), "bounded share");
        assert!(n - 1 <= len, "no more than the backlog");
        if consumers > 1 {
            assert!(n - 1 <= len / 2, "split among consumers");
        }
    }

    #[test]
    fn fresh_not_starved() {
        let starts: &[u32] = if cfg!(miri) {
            &[0, 60, u32::MAX]
        } else {
            &[0, 1, 59, 60, 61, 1000, u32::MAX - 1, u32::MAX]
        };
        for &s in starts {
            fresh_not_starved_from(s);
        }
        if !cfg!(miri) {
            (0..FRESH_INTERVAL * 2).for_each(fresh_not_starved_from);
        }
    }

    #[test]
    fn share_bounds_sampled() {
        for len in [0, 1, 2, 7, 31, 32, 33, 100, 1000, usize::MAX] {
            for consumers in [0, 1, 2, 3, 16, usize::MAX] {
                share_bounds(len, consumers);
            }
        }
    }

    #[test]
    fn a_burst_does_not_stay_resident() {
        let mut q = RunQueue::default();
        q.push_all(0..10, Origin::Spawned);
        q.pop_batch(BATCH);
        assert!(q.spare().is_none(), "small: kept");
        q.push_all(0..KEEP as i32 * 4, Origin::Spawned);
        assert!(q.spare().is_none(), "not while tasks are queued");
        while q.pop().is_some() {}
        let spare = q.spare().expect("released");
        assert!(spare[1].capacity() >= KEEP * 4, "the burst's storage");
        assert_eq!(q.fresh.capacity(), 0, "starts small again");
    }

    #[test]
    fn woken_first_fifo() {
        let mut q = RunQueue::default();
        q.push_all([1], Origin::Spawned);
        q.push_all([2, 3], Origin::Woken);
        q.push_all([4], Origin::Spawned);
        let order: Vec<_> = std::iter::from_fn(|| q.pop()).collect();
        assert_eq!(order, [2, 3, 1, 4], "woken FIFO, then fresh FIFO");
    }

    #[test]
    fn wake_ramp() {
        let mut q = RunQueue::default();
        assert!(!q.wants_consumer(0, 0, Kind::Async), "empty");
        q.push_all(0..3, Origin::Spawned);
        assert!(q.wants_consumer(0, 0, Kind::Async), "chain: one");
        assert!(
            !q.wants_consumer(1, 0, Kind::Async),
            "one on its way at a time"
        );
        assert!(q.wants_consumer(2, 0, Kind::Blocking), "per job");
        assert!(!q.wants_consumer(3, 0, Kind::Blocking), "capped by jobs");
    }

    #[test]
    #[cfg_attr(miri, ignore = "timing")]
    fn cheap_backlog_waits_for_the_draining_consumer() {
        let mut q = RunQueue::default();
        q.push_all(0..BATCH as i32, Origin::Spawned);
        assert!(q.wants_consumer(0, 1, Kind::Async), "not proven cheap yet");
        q.cheap = true;
        let took = |q: &mut RunQueue<i32>| q.took = Some(Instant::now());
        took(&mut q);
        assert!(!q.wants_consumer(0, 1, Kind::Async), "the drainer takes it");
        assert!(q.wants_consumer(0, 0, Kind::Async), "nobody draining");
        q.push_all([0], Origin::Spawned);
        assert!(q.wants_consumer(0, 1, Kind::Async), "more than one batch");
        took(&mut q);
        assert!(!q.wants_consumer(0, 2, Kind::Async), "two drainers take it");
        q.took = Instant::now().checked_sub(BACK_WITHIN);
        assert!(q.wants_consumer(0, 2, Kind::Async), "drainers stalled");
        took(&mut q);
        q.push_all([0], Origin::Woken);
        assert!(q.wants_consumer(0, 2, Kind::Async), "a woken task waits");
    }

    #[test]
    fn pace_batches_only_cheap_tasks() {
        let mut q = RunQueue::default();
        q.push_all(0..100, Origin::Spawned);
        let mut pace = Pace::new();
        let n = |b: [Option<i32>; BATCH]| b.iter().flatten().count();
        assert_eq!(n(pace.take(&mut q, 4)), 1, "one until proven cheap");
        let t0 = pace.mark;
        pace.ran_at(1, t0 + CHEAP / 2);
        assert!(n(pace.take(&mut q, 4)) > 1, "cheap: batch");
        assert!(
            n(Pace::new().take(&mut q, 4)) > 1,
            "a new consumer inherits the verdict"
        );
        pace.ran_at(1, t0 + CHEAP * 4);
        assert_eq!(n(pace.take(&mut q, 4)), 1, "heavy: one");
    }

    #[test]
    fn batch_is_fair_share() {
        let mut q = RunQueue::default();
        q.push_all(0..100, Origin::Woken);
        let n = |b: [Option<i32>; BATCH]| b.iter().flatten().count();
        assert_eq!(q.share(16), 100 / 16 + 1, "share of the backlog");
        assert_eq!(q.share(1), BATCH, "capped");
        assert_eq!(n(q.pop_batch(usize::MAX)), BATCH, "capped pop");
        assert_eq!(n(RunQueue::<i32>::default().pop_batch(4)), 0, "empty");
    }
}
