//! Timers: one process driver per [`Qos`] class, nudged by one OS alarm
//! (and, under the `sim` feature, the simulator's virtual timers).
//!
//! A [`Sleep`] is an entry in its driver's list, sorted by `(deadline, id)`
//! with the earliest last: inserted on the first pending poll, re-keyed on
//! [`Sleep::reset`] and removed on drop, each a binary search and a short
//! `memmove` under one lock (a program has tens of sleeps, not a hundred
//! thousand), no OS object per sleep. The driver keeps its OS alarm
//! ([`Timer`](platform::Timer)) armed for the entry with the earliest
//! latest-acceptable instant (`deadline + leeway`), so a new sleep makes a
//! syscall only when it moves that instant earlier, and nearby sleeps share
//! one expiry. On expiry the driver wakes every entry whose deadline passed
//! and re-arms for the next ([`next_alarm`]); an early OS fire just re-arms.
//! Dropping a sleep never touches the alarm: the timeout pattern (arm, drop,
//! arm the next) costs no syscall, and an idle process sees at most one
//! callback that finds nothing.
//!
//! Wakers are cloned, dropped and woken outside the lock (their code may
//! touch the driver), and each wake is [`contain`]ed.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use qos::Qos;

use crate::clock::{Instant, real_now};
use crate::platform;
use crate::task::contain;

/// ~30 years: stands in for "never" when `now + duration` would overflow.
pub(crate) const FAR_FUTURE: Duration = Duration::from_hours(24 * 365 * 30);
/// Below this, timers get no slack.
pub(crate) const PRECISE_BELOW: Duration = Duration::from_millis(1);

/// How late a timer may fire so the OS can batch wakeups, per [`Qos`]: the
/// share of the delay (`delay >> shift`) and a cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slack {
    shift: u32,
    cap: Duration,
}

impl Slack {
    /// `Background` 1/4 ≤ 100 ms, `Utility` 1/8 ≤ 50 ms, `Default` /
    /// `UserInitiated` 1/16 ≤ 15 ms (one Windows tick), `UserInteractive`
    /// 1/32 ≤ 1 ms (frame pacing, input).
    pub(crate) const fn of(qos: Qos) -> Self {
        let (shift, cap_ms) = match qos {
            Qos::Background => (2, 100),
            Qos::Utility => (3, 50),
            Qos::Default | Qos::UserInitiated => (4, 15),
            Qos::UserInteractive => (5, 1),
        };
        Self {
            shift,
            cap: Duration::from_millis(cap_ms),
        }
    }

    /// The most any delay gets.
    #[cfg(any(test, kani))]
    pub(crate) const fn cap(self) -> Duration {
        self.cap
    }

    /// Allowed lateness for `delay`; none below 1 ms.
    pub(crate) fn leeway(self, delay: Duration) -> Duration {
        if delay < PRECISE_BELOW {
            Duration::ZERO
        } else {
            (delay / (1 << self.shift)).min(self.cap)
        }
    }
}

/// `now + duration`, capped at [`FAR_FUTURE`] ahead.
pub(crate) fn deadline_after(now: Instant, duration: Duration) -> Instant {
    now + duration.min(FAR_FUTURE)
}

/// What the OS alarm is armed with (one clock read per arm).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Arm {
    /// Fire at or after `now + delay`.
    pub(crate) delay: Duration,
    /// Allowed lateness.
    pub(crate) leeway: Duration,
}

type Key = (Instant, u64);

/// Entries one [`next_alarm`] scan visits.
const SCAN: usize = 16;

/// The alarm window `(start, by)` for `entries` (`(deadline, latest)` pairs
/// in deadline order, `latest >= deadline`): `by` is no later than any
/// entry's latest acceptable instant, `start` the deadline of the entry that
/// sets it. Stops at the first deadline at or past `by`. After `budget`
/// entries it settles for the next entry's deadline (which bounds every
/// unvisited entry's latest instant from below): a dense cluster then fires
/// a little early instead of costing a long scan per expiry.
pub(crate) fn next_alarm<T: Ord + Copy>(
    entries: impl IntoIterator<Item = (T, T)>,
    budget: usize,
) -> Option<(T, T)> {
    let mut window: Option<(T, T)> = None;
    for (i, (deadline, latest)) in entries.into_iter().enumerate() {
        if window.is_some_and(|(_, by)| deadline >= by) {
            break;
        }
        let spent = i == budget;
        let latest = if spent { deadline } else { latest };
        if window.is_none_or(|(_, by)| latest < by) {
            window = Some((deadline, latest));
        }
        if spent {
            break;
        }
    }
    window
}

/// Ordered sleeps of one [`Qos`] class plus their OS alarm, under one lock.
///
/// Invariant between critical sections: if there are sleeps, the alarm is
/// pending and will fire by `armed`, which is no later than any sleep's
/// latest acceptable instant. (Without sleeps an alarm may be left pending:
/// its one callback finds nothing due and arms nothing.)
pub(crate) struct Driver<A = platform::OsTimer> {
    qos: Qos,
    sleeps: Mutex<Sleeps<A>>,
}

/// One pending [`Sleep`].
struct Entry {
    key: Key,
    waker: Waker,
    leeway: Duration,
}

struct Sleeps<A> {
    /// Latest key first: the next to fire pops off the end.
    timers: Vec<Entry>,
    next_id: u64,
    /// The latest instant the pending alarm fires by.
    armed: Option<Instant>,
    /// Created by the first sleep.
    alarm: Option<A>,
}

impl<A> Sleeps<A> {
    /// Where `key` is, or belongs.
    fn find(&self, key: Key) -> Result<usize, usize> {
        self.timers.binary_search_by(|e| key.cmp(&e.key))
    }

    fn take(&mut self, key: Key) -> Option<Entry> {
        self.find(key).ok().map(|i| self.timers.remove(i))
    }

    /// `(deadline, latest acceptable instant)`, earliest deadline first.
    fn windows(&self) -> impl Iterator<Item = (Instant, Instant)> {
        self.timers
            .iter()
            .rev()
            .map(|e| (e.key.0, e.key.0 + e.leeway))
    }
}

/// [`Qos`] classes: one driver each.
pub(crate) const CLASSES: usize = 5;

/// One driver per class, indexed by `Qos::index()`.
pub(crate) static DRIVERS: [Driver; CLASSES] = [
    Driver::new(Qos::ALL[0]),
    Driver::new(Qos::ALL[1]),
    Driver::new(Qos::ALL[2]),
    Driver::new(Qos::ALL[3]),
    Driver::new(Qos::ALL[4]),
];

impl<A> Driver<A> {
    const fn new(qos: Qos) -> Self {
        Self {
            qos,
            sleeps: Mutex::new(Sleeps {
                timers: Vec::new(),
                next_id: 0,
                armed: None,
                alarm: None,
            }),
        }
    }

    /// No user code runs under the lock, so a poisoned one is still consistent.
    fn lock(&self) -> MutexGuard<'_, Sleeps<A>> {
        self.sleeps.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `f` on this driver's alarm, if a sleep created it.
    #[cfg(test)]
    pub(crate) fn with_alarm<R>(&self, f: impl FnOnce(&A) -> R) -> Option<R> {
        self.lock().alarm.as_ref().map(f)
    }
}

impl<A: platform::Timer> Driver<A> {
    /// Make the alarm fire by `by` (no-op if it already will), and at or
    /// after `start` if it has to be set.
    fn arm_by(&'static self, s: &mut Sleeps<A>, start: Instant, by: Instant) {
        if s.armed.is_some_and(|armed| armed <= by) {
            return;
        }
        s.armed = Some(by);
        let alarm = s.alarm.get_or_insert_with(|| A::new(self, self.qos));
        // Read the clock last: waiting for the lock must not push the expiry
        // back. Past the deadline, the window shrinks to what is left of it.
        let now = real_now();
        let start = start.max(now);
        alarm.arm(Arm {
            delay: start.saturating_duration_since(now),
            leeway: by.saturating_duration_since(start),
        });
    }

    /// Insert `deadline` (in place of `old` if given); `now` sizes the leeway.
    fn insert(
        &'static self,
        old: Option<Key>,
        deadline: Instant,
        now: Instant,
        waker: &Waker,
    ) -> Key {
        let leeway = Slack::of(self.qos).leeway(deadline.saturating_duration_since(now));
        let waker = waker.clone();
        let mut s = self.lock();
        let replaced = old.and_then(|k| s.take(k));
        let id = old.map_or_else(
            || {
                s.next_id += 1;
                s.next_id
            },
            |k| k.1,
        );
        let key = (deadline, id);
        let (Ok(at) | Err(at)) = s.find(key);
        s.timers.insert(at, Entry { key, waker, leeway });
        self.arm_by(&mut s, deadline, deadline + leeway);
        drop(s);
        drop(replaced); // outside the lock: a waker's drop may touch the driver
        key
    }

    /// Point a pending entry at a new waker. `false` if [`fire`](Self::fire)
    /// already took the entry (its deadline passed).
    #[must_use]
    fn set_waker(&self, key: Key, mut waker: Waker) -> bool {
        let found = {
            let mut s = self.lock();
            let at = s.find(key);
            if let Ok(i) = at {
                std::mem::swap(&mut s.timers[i].waker, &mut waker);
            }
            at.is_ok()
        };
        drop(waker); // outside the lock
        found
    }

    #[cfg(test)]
    fn contains(&self, key: Key) -> bool {
        self.lock().find(key).is_ok()
    }

    fn remove(&self, key: Key) {
        let removed = self.lock().take(key);
        drop(removed); // outside the lock
    }

    /// The OS alarm expired (or a stale callback of it ran): re-arm for the
    /// next deadline (before waking, so the next expiry can run
    /// concurrently) and wake every passed one.
    pub(crate) fn fire(&'static self) {
        let mut due = Vec::new();
        {
            let mut s = self.lock();
            let now = real_now();
            while let Some(e) = s.timers.pop_if(|e| e.key.0 <= now) {
                due.push(e.waker);
            }
            s.armed = None;
            if let Some((start, by)) = next_alarm(s.windows(), SCAN) {
                self.arm_by(&mut s, start, by);
            }
        }
        crate::runtime::batch_wakes(|| {
            for waker in due {
                contain(|| waker.wake());
            }
        });
    }
}

/// Wait for `duration` on the current runtime's clock. Overflowing
/// durations (e.g. `Duration::MAX`) never elapse in practice.
pub fn sleep(duration: Duration) -> Sleep {
    sleep_until(deadline_after(crate::now(), duration))
}

/// Wait until `deadline` on the current runtime's clock.
pub fn sleep_until(deadline: Instant) -> Sleep {
    Sleep {
        deadline,
        entry: None,
    }
}

/// A [`Sleep`]'s place in its driver.
struct OsEntry {
    driver: &'static Driver,
    key: Key,
    /// The waker the driver holds (for `will_wake` checks without the lock).
    waker: Waker,
}

enum Place {
    Os(OsEntry),
    #[cfg(feature = "sim")]
    Sim(crate::sim::Timer),
}

/// Future returned by [`sleep`] / [`sleep_until`].
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Sleep {
    deadline: Instant,
    /// Inserted on the first pending poll (in the entered runtime's class, or
    /// the simulator's timers). Removed on drop; once elapsed it is left to
    /// the driver, whose alarm fires by then anyway (saves a lock).
    entry: Option<Place>,
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some(Place::Os(e)) = &self.entry {
            e.driver.remove(e.key);
        }
    }
}

impl fmt::Debug for Sleep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sleep")
            .field("deadline", &self.deadline)
            .field("armed", &self.entry.is_some())
            .finish()
    }
}

impl Sleep {
    /// When this sleep completes.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// `true` once the deadline passed on the current runtime's clock.
    pub fn is_elapsed(&self) -> bool {
        crate::now() >= self.deadline
    }

    /// Move the deadline. Earlier: the entry is re-keyed now. Later (an idle
    /// timeout pushed back on every read): only the deadline is stored; the
    /// entry fires at its old deadline and that poll re-inserts it, so a
    /// reset costs a store, not a map op.
    pub fn reset(&mut self, deadline: Instant) {
        self.deadline = deadline;
        match &mut self.entry {
            Some(Place::Os(e)) if deadline < e.key.0 => {
                e.key = e.driver.insert(Some(e.key), deadline, real_now(), &e.waker);
            }
            #[cfg(feature = "sim")]
            Some(Place::Sim(t)) if deadline < t.deadline() => t.rekey(deadline),
            _ => {}
        }
    }

    /// Poll on the real drivers.
    fn poll_os(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let now = real_now();
        if now >= self.deadline {
            self.entry = None;
            return Poll::Ready(());
        }
        match &mut self.entry {
            Some(Place::Os(e)) => {
                let new_waker = !e.waker.will_wake(cx.waker());
                if new_waker {
                    e.waker.clone_from(cx.waker());
                }
                if now >= e.key.0 {
                    // Fired at the old deadline; pushed back by `reset`.
                    e.key = e.driver.insert(Some(e.key), self.deadline, now, &e.waker);
                } else if new_waker && !e.driver.set_waker(e.key, e.waker.clone()) {
                    // Fired after `now` was read, waking the old waker.
                    if self.deadline <= e.key.0 {
                        self.entry = None;
                        return Poll::Ready(());
                    }
                    e.key = e.driver.insert(Some(e.key), self.deadline, now, &e.waker);
                }
            }
            #[cfg(feature = "sim")]
            Some(Place::Sim(_)) => {
                unreachable!("rt: a simulated sleep polled outside its simulation")
            }
            None => {
                let driver = &DRIVERS[crate::runtime::current_qos().index()];
                let waker = cx.waker().clone();
                let key = driver.insert(None, self.deadline, now, &waker);
                self.entry = Some(Place::Os(OsEntry { driver, key, waker }));
            }
        }
        Poll::Pending
    }

    /// Poll on the simulator's timers, if this sleep belongs to one (its
    /// entry, or the simulation running on this thread).
    #[cfg(feature = "sim")]
    fn poll_sim(&mut self, cx: &mut Context<'_>) -> Option<Poll<()>> {
        let sim = match &self.entry {
            Some(Place::Os(_)) => return None,
            Some(Place::Sim(t)) => t.sim(),
            None => crate::sim::current()?,
        };
        if sim.now() >= self.deadline {
            self.entry = None;
            return Some(Poll::Ready(()));
        }
        if let Some(Place::Sim(t)) = &mut self.entry
            && t.set_waker(cx.waker())
        {
            if t.deadline() != self.deadline {
                // Pushed back by `reset` (later): re-key now, while virtual
                // time stands still it costs nothing.
                t.rekey(self.deadline);
            }
            return Some(Poll::Pending);
        }
        self.entry = Some(Place::Sim(crate::sim::Timer::insert(
            sim,
            self.deadline,
            cx.waker(),
        )));
        Some(Poll::Pending)
    }
}

#[cfg(test)]
impl Sleep {
    /// The real-driver entry, if inserted there.
    fn os_entry(&self) -> Option<&OsEntry> {
        match &self.entry {
            Some(Place::Os(e)) => Some(e),
            _ => None,
        }
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        #[cfg(feature = "sim")]
        if let Some(p) = this.poll_sim(cx) {
            return p;
        }
        this.poll_os(cx)
    }
}

/// Error from [`timeout`]: the deadline passed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed;

impl fmt::Display for Elapsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("deadline has elapsed")
    }
}

impl std::error::Error for Elapsed {}

/// Bound `future` by `limit` (a [`Duration`], or `None` for no bound: one
/// future type either way). No timer exists until the first pending poll.
pub fn timeout<F: Future>(limit: impl Into<Option<Duration>>, future: F) -> Timeout<F> {
    Timeout {
        future,
        delay: limit.into().map(sleep),
    }
}

/// Future returned by [`timeout`].
#[must_use = "futures do nothing unless you `.await` or poll them"]
#[derive(Debug)]
pub struct Timeout<F> {
    future: F,
    delay: Option<Sleep>,
}

impl<F> Timeout<F> {
    /// Structural pin projection for `future`; `delay` is `Unpin`.
    #[inline]
    fn project(self: Pin<&mut Self>) -> (Pin<&mut F>, &mut Option<Sleep>) {
        // SAFETY: `future` is structurally pinned and never moved out of a
        // pinned `Timeout`; `delay` is `Unpin`.
        let this = unsafe { self.get_unchecked_mut() };
        // SAFETY: as above; `this.future` stays in place for the pin's lifetime.
        let future = unsafe { Pin::new_unchecked(&mut this.future) };
        (future, &mut this.delay)
    }
}

impl<F: Future> Future for Timeout<F> {
    type Output = Result<F::Output, Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (fut, delay) = self.project();
        if let Poll::Ready(v) = fut.poll(cx) {
            // Done with the timer: its entry and waker go now.
            *delay = None;
            return Poll::Ready(Ok(v));
        }
        match delay {
            Some(d) => Pin::new(d).poll(cx).map(|()| Err(Elapsed)),
            None => Poll::Pending,
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
