//! Timers: one process driver per [`Qos`] class, nudged by one OS alarm.
//!
//! A [`Sleep`] is an entry in one of its driver's ordered maps (`(deadline,
//! id)` → waker, sharded by inserting thread), inserted on the first pending
//! poll, re-keyed on [`Sleep::reset`] and removed on drop: an O(log n) map op
//! under one short, rarely contended lock, no OS object per sleep. The
//! driver keeps its OS alarm ([`Timer`](platform::Timer)) armed for the
//! entry with the earliest latest-acceptable instant (`deadline + leeway`),
//! so a new sleep makes a syscall only when it moves that instant earlier,
//! and nearby sleeps share one expiry. On expiry the driver wakes
//! every entry whose deadline passed and re-arms for the next ([`next_alarm`]:
//! the earliest latest-acceptable instant, which a later deadline with less
//! leeway can hold); an early OS fire just re-arms. With no entries the driver
//! stops rearming, and dropping the last sleep disarms the alarm, so an idle
//! process gets no stray callback. That disarm is deferred to the end of the
//! current worker turn, [`crate::run`] poll or OS callback batch
//! ([`defer_disarm`]): a timeout
//! replaced by the next one in the same turn costs no syscall. The stored
//! [`Instant`] is the single source of truth for "has the deadline passed?".
//!
//! Wakers are cloned, dropped and woken outside the shard locks (their code
//! may touch the driver), and each wake is [`contain`]ed: a panicking waker
//! costs only its own wake, never the rest of an expiry or the OS callback.

use std::cell::{Cell, UnsafeCell};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::iter;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use qos::Qos;

use crate::platform;
use crate::task::contain;

/// ~30 years: stands in for "never" when `now + duration` overflows.
const FAR_FUTURE: Duration = Duration::from_hours(24 * 365 * 30);
/// Below this, timers get no slack.
const PRECISE_BELOW: Duration = Duration::from_millis(1);

/// How late a timer may fire so the OS can batch wakeups, per [`Qos`]: the
/// class is the caller's latency-vs-energy intent, so it sets both the share
/// of the delay (`delay >> shift`) and the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slack {
    shift: u32,
    cap: Duration,
}

impl Slack {
    /// `Background` 1/4 ≤ 100 ms and `Utility` 1/8 ≤ 50 ms (deferrable work:
    /// fewer wakeups), `Default` / `UserInitiated` 1/16 ≤ 15 ms (one Windows
    /// tick), `UserInteractive` 1/32 ≤ 1 ms (frame pacing, input).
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

    /// Allowed lateness for `delay`; none below 1 ms.
    pub(crate) fn leeway(self, delay: Duration) -> Duration {
        if delay < PRECISE_BELOW {
            Duration::ZERO
        } else {
            (delay / (1 << self.shift)).min(self.cap)
        }
    }
}

/// Add at most [`FAR_FUTURE`], falling back to `now` if the instant overflows.
fn deadline_after(now: Instant, duration: Duration) -> Instant {
    now.checked_add(duration.min(FAR_FUTURE)).unwrap_or(now)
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

/// Entries one shard's [`next_alarm`] scan visits per expiry.
const SCAN: usize = 16;

/// Fold `entries` (`(deadline, latest)` pairs in deadline order, `latest >=
/// deadline`) into `acc`, the alarm window `(start, by)`: `by` is no later
/// than any entry's latest acceptable instant, `start` the deadline of the
/// entry that sets it (firing no earlier lets earlier entries share the
/// expiry, each still within its own leeway). Stops at the first deadline at
/// or past `by` (no later entry can beat it). After `budget` entries it stops
/// early and settles for the next entry's deadline, which bounds every
/// unvisited entry's latest instant from below: a dense cluster then fires a
/// little earlier instead of costing a long scan per expiry.
pub(crate) fn next_alarm<T: Ord + Copy>(
    mut acc: Option<(T, T)>,
    entries: impl IntoIterator<Item = (T, T)>,
    budget: usize,
) -> Option<(T, T)> {
    for (i, (deadline, latest)) in entries.into_iter().enumerate() {
        if acc.is_some_and(|(_, by)| deadline >= by) {
            break;
        }
        let spent = i == budget;
        let latest = if spent { deadline } else { latest };
        if acc.is_none_or(|(_, by)| latest < by) {
            acc = Some((deadline, latest));
        }
        if spent {
            break;
        }
    }
    acc
}

/// Lock shards per driver: inserts from different threads rarely contend.
const SHARDS: usize = 16;

/// Ordered sleeps of one [`Qos`] class plus their shared OS alarm.
///
/// Sleeps live in [`SHARDS`] ordered maps (the inserting thread picks one).
/// `armed` (ns since [`epoch`], `u64::MAX` = disarmed) is the latest instant
/// the alarm will fire by; an insert takes `arming` only to move it earlier.
/// `fire` resets `armed` before scanning the shards and an insert checks it
/// after its shard insert (both `SeqCst`), so every entry is either seen by
/// the scan or arms the alarm itself.
///
/// `A` is the alarm: the platform's in the process drivers, a recording one
/// in tests (a deferred disarm, [`defer_disarm`], always reaches the process
/// driver of the class).
///
/// All zero until used, so the [`DRIVERS`] statics take no file space
/// (`.bss`): the class is the caller's (a [`Sleep`] keeps it), `armed` is
/// stored complemented, and the alarm is not a `OnceLock` (whose unset state
/// is not zero).
pub(crate) struct Driver<A = platform::OsTimer> {
    shards: [Mutex<Shard>; SHARDS],
    /// A bit per non-empty shard, updated while holding that shard's lock.
    occupied: AtomicU16,
    armed: Bound,
    /// Serializes alarm calls.
    arming: Mutex<()>,
    /// Created by the first sleep.
    alarm: Alarm<A>,
}

/// [`Driver::armed`]: stored complemented, so "disarmed" is zero.
struct Bound(AtomicU64);

impl Bound {
    fn load(&self) -> u64 {
        !self.0.load(Ordering::SeqCst)
    }

    fn store(&self, latest: u64) {
        self.0.store(!latest, Ordering::SeqCst);
    }
}

/// A driver's OS alarm: created once, under `arming`, and never dropped
/// (drivers are statics).
struct Alarm<A> {
    made: AtomicBool,
    alarm: UnsafeCell<MaybeUninit<A>>,
}

// SAFETY: written once, under `arming`, before `made` publishes it; shared
// (`A: Sync`) after that, and sent nowhere else (`A: Send` for the thread
// that created it).
unsafe impl<A: Send + Sync> Sync for Alarm<A> {}

impl<A> Alarm<A> {
    fn get(&self) -> Option<&A> {
        if !self.made.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: never written again once `made` is set.
        let alarm = unsafe { &*self.alarm.get() };
        // SAFETY: initialized before `made` was set.
        Some(unsafe { alarm.assume_init_ref() })
    }

    /// The alarm, created by `new` if none is. `_arming`: the driver's
    /// `arming` lock, which serializes creation.
    fn get_or_init(&self, _arming: &MutexGuard<'_, ()>, new: impl FnOnce() -> A) -> &A {
        if let Some(alarm) = self.get() {
            return alarm;
        }
        // SAFETY: unset, and no one else writes: creators hold `arming`.
        let alarm = unsafe { (*self.alarm.get()).write(new()) };
        self.made.store(true, Ordering::Release);
        alarm
    }
}

struct Shard {
    timers: BTreeMap<Key, (Waker, Duration)>,
    next_id: u64,
}

/// [`Qos`] classes: one driver each.
pub(crate) const CLASSES: usize = 5;
// `EMPTIED` holds a bit per class below `OPEN`; `occupied` one per shard.
const _: () = assert!(
    CLASSES <= 7 && SHARDS <= 16,
    "rt: timer bit sets too narrow"
);

/// One driver per class, indexed by `Qos as usize`.
pub(crate) static DRIVERS: [Driver; CLASSES] = [const { Driver::new() }; CLASSES];

thread_local! {
    /// [`OPEN`] while a [`defer_disarm`] scope runs on this thread, plus a bit
    /// per driver (`Qos as usize`) whose last sleep was dropped in it.
    static EMPTIED: Cell<u8> = const { Cell::new(0) };
}

/// [`EMPTIED`]: a scope is open.
const OPEN: u8 = 1 << 7;

/// Run `f` (a worker turn, a [`crate::run`] poll, an OS callback), disarming the alarm of
/// every driver whose last sleep `f` dropped once it returns (or unwinds),
/// if no sleep came back meanwhile. Outside any scope a drop disarms at once.
pub(crate) fn defer_disarm<R>(f: impl FnOnce() -> R) -> R {
    /// Restores the outer scope's bits and disarms this one's.
    struct Close(u8);
    impl Drop for Close {
        #[inline]
        fn drop(&mut self) {
            let emptied = EMPTIED.replace(self.0) & !OPEN;
            if emptied != 0 {
                disarm_emptied(emptied);
            }
        }
    }
    /// Out of line: every callback site inlines the scope, rarely this.
    #[cold]
    #[inline(never)]
    fn disarm_emptied(emptied: u8) {
        ones(emptied.into()).for_each(|i| DRIVERS[i].disarm_if_idle());
    }
    let _close = Close(EMPTIED.replace(OPEN));
    f()
}

/// Indices of the set bits of `mask`, lowest first.
pub(crate) fn ones(mut mask: u16) -> impl Iterator<Item = usize> {
    iter::from_fn(move || {
        (mask != 0).then(|| {
            let i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            i
        })
    })
}

/// Origin of the drivers' nanosecond clock. (A `OnceLock`: `LazyLock` adds a
/// poisoning panic path `Instant::now` can never take.)
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn nanos(t: Instant) -> u64 {
    u64::try_from(t.saturating_duration_since(epoch()).as_nanos()).unwrap_or(u64::MAX - 1)
}

/// Shard indices handed out so far (one per inserting thread, round robin).
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

/// This thread's shard.
fn shard_index() -> u8 {
    thread_local! {
        static SHARD: u8 = (NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % SHARDS) as u8;
    }
    SHARD.with(|s| *s)
}

impl<A> Driver<A> {
    const fn new() -> Self {
        Self {
            shards: [const {
                Mutex::new(Shard {
                    timers: BTreeMap::new(),
                    next_id: 0,
                })
            }; SHARDS],
            occupied: AtomicU16::new(0),
            armed: Bound(AtomicU64::new(0)),
            arming: Mutex::new(()),
            alarm: Alarm {
                made: AtomicBool::new(false),
                alarm: UnsafeCell::new(MaybeUninit::uninit()),
            },
        }
    }
}

impl<A: platform::Timer> Driver<A> {
    fn shard(&self, i: usize) -> MutexGuard<'_, Shard> {
        self.shards[i].lock().expect("rt: timer lock poisoned")
    }

    /// This driver's OS alarm, if a sleep created it.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn alarm(&self) -> Option<&A> {
        self.alarm.get()
    }

    /// Make the alarm fire by `deadline + leeway` (no-op if it already will),
    /// creating it with `new` if there is none yet.
    fn arm_by(&'static self, deadline: Instant, leeway: Duration, new: impl FnOnce() -> A) {
        let by = deadline.checked_add(leeway).unwrap_or(deadline);
        let latest = nanos(by);
        if latest >= self.armed.load() {
            return;
        }
        let arming = self.arming.lock().expect("rt: timer lock poisoned");
        if latest < self.armed.load() {
            self.armed.store(latest);
            let alarm = self.alarm.get_or_init(&arming, new);
            // Read the clock last: waiting for the lock or scanning shards
            // must not push the expiry back. Past the deadline, the window
            // shrinks to what is left of it: elapsed slack is not granted
            // again from now.
            let now = Instant::now();
            let start = deadline.max(now);
            alarm.arm(Arm {
                delay: start - now,
                leeway: by.saturating_duration_since(start),
            });
        }
    }

    /// Insert `deadline` into `shard` (re-keying `old` in place if given), a
    /// sleep of class `qos` (this driver's). Use the poll or reset timestamp
    /// to size the leeway.
    fn insert(
        &'static self,
        qos: Qos,
        shard: usize,
        old: Option<Key>,
        deadline: Instant,
        now: Instant,
        waker: &Waker,
    ) -> Key {
        let leeway = Slack::of(qos).leeway(deadline.saturating_duration_since(now));
        let waker = waker.clone();
        let (key, replaced) = {
            let mut s = self.shard(shard);
            let was_empty = s.timers.is_empty();
            let (id, replaced) = if let Some(k) = old {
                (k.1, s.timers.remove(&k))
            } else {
                s.next_id += 1;
                (s.next_id, None)
            };
            let key = (deadline, id);
            s.timers.insert(key, (waker, leeway));
            if was_empty {
                self.occupied.fetch_or(1 << shard, Ordering::SeqCst);
            }
            (key, replaced)
        };
        // Outside the lock: a waker's drop may touch the driver.
        drop(replaced);
        self.arm_by(deadline, leeway, || A::new(self, qos));
        key
    }

    /// Point a pending entry at a new waker. `false` if [`fire`](Self::fire)
    /// already took the entry (its deadline passed), so `waker` was not stored.
    #[must_use]
    fn set_waker(&self, shard: usize, key: Key, mut waker: Waker) -> bool {
        let found = if let Some(e) = self.shard(shard).timers.get_mut(&key) {
            std::mem::swap(&mut e.0, &mut waker);
            true
        } else {
            false
        };
        // The old (or unstored) waker drops here, outside the lock.
        drop(waker);
        found
    }

    #[cfg(test)]
    fn contains(&self, shard: usize, key: Key) -> bool {
        self.shard(shard).timers.contains_key(&key)
    }

    /// Remove `shard`'s `key`, a sleep of class `qos` (this driver's).
    fn remove(&self, qos: Qos, shard: usize, key: Key) {
        let (removed, last) = {
            let mut s = self.shard(shard);
            let removed = s.timers.remove(&key);
            let last = removed.is_some()
                && s.timers.is_empty()
                && self.occupied.fetch_and(!(1 << shard), Ordering::SeqCst) == 1 << shard;
            (removed, last)
        };
        // Outside the lock: a waker's drop may touch the driver.
        drop(removed);
        if last {
            let emptied = EMPTIED.get();
            if emptied & OPEN == 0 {
                self.disarm_if_idle();
            } else {
                // Deferred by class: drivers are the `DRIVERS` statics.
                EMPTIED.set(emptied | 1 << qos as u8);
            }
        }
    }

    /// Cancel the alarm if no sleep is left (the last one was dropped).
    fn disarm_if_idle(&self) {
        if self.occupied.load(Ordering::SeqCst) == 0 {
            self.disarm();
        }
    }

    /// [`disarm_if_idle`](Self::disarm_if_idle) past its first check.
    ///
    /// Races: an insert sets its shard bit before reading `armed` (both
    /// `SeqCst`). If this check sees no bit after storing `u64::MAX`, any
    /// later insert sees `u64::MAX` and arms after the disarm (`arming`
    /// serializes them). If it sees one, the alarm stays pending, and so
    /// does its bound: that insert may have read the old bound and rightly
    /// skipped arming, and a later one that saw `u64::MAX` would replace the
    /// pending alarm with its own, later expiry. `fire` resets `armed` under
    /// `arming` too, so the restored bound is still the pending alarm's.
    fn disarm(&self) {
        let _arming = self.arming.lock().expect("rt: timer lock poisoned");
        let bound = self.armed.load();
        if bound == u64::MAX {
            return; // never armed, already fired, or already disarmed
        }
        self.armed.store(u64::MAX);
        if self.occupied.load(Ordering::SeqCst) != 0 {
            self.armed.store(bound);
        } else if let Some(alarm) = self.alarm.get() {
            alarm.disarm();
        }
    }

    /// The OS alarm expired: wake every passed deadline, re-arm for the next.
    ///
    /// Re-arms before waking, so the next expiry can fire on another thread
    /// while this one still wakes a big batch. Only occupied shards are
    /// scanned. An insert sets the bit before checking `armed` (`SeqCst`),
    /// so if this scan misses the insert it can arm the alarm itself.
    pub(crate) fn fire(&'static self) {
        // Under `arming`: a disarm that restores the bound it found must
        // not resurrect this expired one.
        {
            let _arming = self.arming.lock().expect("rt: timer lock poisoned");
            self.armed.store(u64::MAX);
        }
        let now = Instant::now();
        let mut first = None;
        let mut due = Vec::new();
        let mut next: Option<(Instant, Instant)> = None;
        for i in ones(self.occupied.load(Ordering::SeqCst)) {
            let mut s = self.shard(i);
            while let Some(e) = s.timers.first_entry().filter(|e| e.key().0 <= now) {
                let waker = e.remove().0;
                if first.is_none() {
                    first = Some(waker);
                } else {
                    due.push(waker);
                }
            }
            if s.timers.is_empty() {
                self.occupied.fetch_and(!(1 << i), Ordering::SeqCst);
                continue;
            }
            let entries = s
                .timers
                .iter()
                .map(|(&(d, _), &(_, l))| (d, d.checked_add(l).unwrap_or(d)));
            next = next_alarm(next, entries, SCAN);
        }
        if let Some((start, by)) = next {
            // The alarm that called this exists.
            self.arm_by(start, by.saturating_duration_since(start), || {
                unreachable!("rt: a timer fired without its alarm")
            });
        }
        // Outside the locks: wakers may poll inline and touch the driver.
        crate::runtime::batch_wakes(|| {
            for waker in first.into_iter().chain(due) {
                contain(|| waker.wake());
            }
        });
    }
}

/// Wait for `duration`. Overflowing durations (e.g. `Duration::MAX`) never elapse in practice.
pub fn sleep(duration: Duration) -> Sleep {
    sleep_until(deadline_after(Instant::now(), duration))
}

/// Wait until `deadline`.
pub fn sleep_until(deadline: Instant) -> Sleep {
    Sleep {
        deadline,
        entry: None,
    }
}

/// A [`Sleep`]'s place in its driver.
struct Entry {
    driver: &'static Driver,
    /// The driver's class.
    qos: Qos,
    shard: u8,
    key: Key,
    /// The waker the driver holds (for `will_wake` checks without the lock).
    waker: Waker,
}

/// Future returned by [`sleep`] / [`sleep_until`].
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Sleep {
    deadline: Instant,
    /// Inserted on the first pending poll, in the entered runtime's class.
    /// Removed on drop; once elapsed it is left to the driver, whose alarm is
    /// armed to fire by then anyway (saves a lock per completed sleep).
    entry: Option<Entry>,
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some(e) = &self.entry {
            e.driver.remove(e.qos, e.shard.into(), e.key);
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

    /// `true` once the deadline passed.
    pub fn is_elapsed(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Move the deadline. Earlier: the entry is re-keyed now. Later (an idle
    /// timeout pushed back on every read): only the deadline is stored; the
    /// entry fires at its old deadline and that poll re-inserts it, so a
    /// reset costs a store, not a map op, and a busy stream one extra wake
    /// per timeout period.
    pub fn reset(&mut self, deadline: Instant) {
        self.deadline = deadline;
        if let Some(e) = &mut self.entry
            && deadline < e.key.0
        {
            e.key = e.driver.insert(
                e.qos,
                e.shard.into(),
                Some(e.key),
                deadline,
                Instant::now(),
                &e.waker,
            );
        }
    }
}

impl Future for Sleep {
    type Output = ();

    /// A fired entry implies its deadline passed on the same monotonic clock,
    /// so a pending `Sleep` whose entry deadline is still ahead has a live
    /// entry; one already due was pushed back by [`Sleep::reset`] and is
    /// re-inserted for the new deadline.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let now = Instant::now();
        if now >= this.deadline {
            this.entry = None;
            return Poll::Ready(());
        }
        if let Some(e) = &mut this.entry {
            let new_waker = !e.waker.will_wake(cx.waker());
            if new_waker {
                e.waker.clone_from(cx.waker());
            }
            let shard = e.shard.into();
            if now >= e.key.0 {
                e.key = e
                    .driver
                    .insert(e.qos, shard, Some(e.key), this.deadline, now, &e.waker);
            } else if new_waker && !e.driver.set_waker(shard, e.key, e.waker.clone()) {
                // Fired after `now` was read, waking the old waker: the
                // entry's deadline passed. Done, unless pushed back by `reset`.
                if this.deadline <= e.key.0 {
                    this.entry = None;
                    return Poll::Ready(());
                }
                e.key = e
                    .driver
                    .insert(e.qos, shard, Some(e.key), this.deadline, now, &e.waker);
            }
        } else {
            let qos = crate::runtime::current_qos();
            let driver = &DRIVERS[qos as usize];
            let shard = shard_index();
            let waker = cx.waker().clone();
            let key = driver.insert(qos, shard.into(), None, this.deadline, now, &waker);
            this.entry = Some(Entry {
                driver,
                qos,
                shard,
                key,
                waker,
            });
        }
        Poll::Pending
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
/// future type and poll site either way). No OS timer exists until the
/// first pending poll.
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
        // pinned `Timeout`; `delay` is `Unpin`, so handing out `&mut` is fine.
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
            // Done with the timer: its entry and waker go now, not with the
            // `Timeout` (which a caller may keep).
            *delay = None;
            return Poll::Ready(Ok(v));
        }
        match delay {
            Some(d) => Pin::new(d).poll(cx).map(|()| Err(Elapsed)),
            None => Poll::Pending,
        }
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    pub(super) const CLASSES: [Qos; 5] = [
        Qos::Background,
        Qos::Utility,
        Qos::Default,
        Qos::UserInitiated,
        Qos::UserInteractive,
    ];

    /// [`next_alarm`] over `(deadline, leeway)` entries sorted by deadline,
    /// split into two shards at `split`: a window ending no later than any
    /// entry's latest instant, exactly at the earliest one when `budget`
    /// covers the entries.
    pub(super) fn next_alarm_exact(entries: &[(u8, u8)], split: usize, budget: usize) {
        let pairs = |es: &[(u8, u8)]| {
            es.iter()
                .map(|&(d, l)| (u16::from(d), u16::from(d) + u16::from(l)))
                .collect::<Vec<_>>()
        };
        let (a, b) = entries.split_at(split.min(entries.len()));
        let mut a = pairs(a);
        let mut b = pairs(b);
        a.sort_unstable();
        b.sort_unstable();
        let got = next_alarm(
            next_alarm(None, a.iter().copied(), budget),
            b.iter().copied(),
            budget,
        );
        let all = pairs(entries);
        let want = all
            .iter()
            .map(|e| e.0)
            .min()
            .zip(all.iter().map(|e| e.1).min());
        let (Some((start, by)), Some((first, want_by))) = (got, want) else {
            assert_eq!(got, want, "empty iff no entries");
            return;
        };
        assert!(
            first <= start && start <= by,
            "window after the first deadline"
        );
        assert!(by <= want_by, "never later than any entry allows");
        if budget >= entries.len() {
            assert_eq!(by, want_by, "exact within budget");
        }
    }

    pub(super) fn leeway_bounds(qos: Qos, delay: Duration) {
        let slack = Slack::of(qos);
        let l = slack.leeway(delay);
        assert!(l <= slack.cap, "bounded slack");
        assert!(l <= delay / 4, "proportional slack");
        if delay < PRECISE_BELOW {
            assert_eq!(l, Duration::ZERO, "short timers are precise");
        }
        // Higher classes never get more slack than lower ones.
        if let Some(&up) = CLASSES.iter().find(|&&c| c > qos) {
            assert!(Slack::of(up).leeway(delay) <= l, "monotone in class");
        }
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

    #[kani::proof]
    fn leeway_bounds() {
        let delay = Duration::new(
            kani::any::<u64>() % (1 << 40),
            kani::any::<u32>() % 1_000_000_000,
        );
        let qos = checks::CLASSES[kani::any::<usize>() % checks::CLASSES.len()];
        checks::leeway_bounds(qos, delay);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn next_alarm_exact() {
        let entries: [(u8, u8); 4] = kani::any();
        let n = kani::any::<usize>() % 5;
        checks::next_alarm_exact(&entries[..n], kani::any(), kani::any::<usize>() % 5);
    }

    #[kani::proof]
    fn deadline_never_before_now() {
        let now = Instant::now();
        let d = Duration::new(kani::any(), kani::any::<u32>() % 1_000_000_000);
        assert!(deadline_after(now, d) >= now, "no past deadlines");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupied_shards_track_rekeys_removals_and_expiry() {
        static DRIVER: Driver = Driver::new();
        const Q: Qos = Qos::Default;
        let now = Instant::now();
        // Keep the test independent of the OS alarm while populating the maps.
        DRIVER.armed.store(0);
        let first = DRIVER.insert(Q, 0, None, now, now, Waker::noop());
        let last = DRIVER.insert(Q, SHARDS - 1, None, now, now, Waker::noop());
        assert_eq!(
            DRIVER.occupied.load(Ordering::SeqCst),
            1 | (1 << (SHARDS - 1))
        );

        DRIVER.remove(Q, 0, first);
        assert_eq!(DRIVER.occupied.load(Ordering::SeqCst), 1 << (SHARDS - 1));
        DRIVER.fire();
        assert_eq!(DRIVER.occupied.load(Ordering::SeqCst), 0);

        // Resetting a sleep whose old key already expired must publish its shard.
        DRIVER.armed.store(0);
        let reset = DRIVER.insert(Q, SHARDS - 1, Some(last), now, now, Waker::noop());
        assert_eq!(DRIVER.occupied.load(Ordering::SeqCst), 1 << (SHARDS - 1));
        DRIVER.remove(Q, SHARDS - 1, reset);
        assert_eq!(DRIVER.occupied.load(Ordering::SeqCst), 0);
    }

    /// Dropping the last sleep cancels the alarm (no stray callback), at once
    /// outside a scope; inside one a sleep re-inserted meanwhile keeps it.
    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn last_drop_disarms() {
        static DRIVER: Driver = Driver::new();
        const Q: Qos = Qos::Background;
        let armed = || DRIVER.armed.load() != u64::MAX;
        let now = Instant::now();
        let far = now + Duration::from_secs(60);
        let key = DRIVER.insert(Q, 0, None, far, now, Waker::noop());
        assert!(armed(), "first sleep arms");
        DRIVER.remove(Q, 0, key);
        assert!(!armed(), "last drop disarms");
        defer_disarm(|| {
            let key = DRIVER.insert(Q, 0, None, far, now, Waker::noop());
            DRIVER.remove(Q, 0, key);
            assert!(armed(), "deferred to the end of the scope");
            let key = DRIVER.insert(Q, 0, None, far, now, Waker::noop());
            assert!(armed(), "the next sleep reuses the alarm");
            DRIVER.remove(Q, 0, key);
        });
        assert_eq!(EMPTIED.get(), 0, "scope closed");
    }

    /// A disarm that finds an insert came back keeps the pending alarm's
    /// bound: a later insert must not replace that alarm with its own,
    /// later expiry (postponing the insert that relied on the bound).
    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn a_raced_disarm_keeps_the_pending_bound() {
        static DRIVER: Driver = Driver::new();
        const Q: Qos = Qos::Background;
        let now = Instant::now();
        let at = |s| now + Duration::from_secs(s);
        let a = DRIVER.insert(Q, 0, None, at(60), now, Waker::noop());
        let bound = DRIVER.armed.load();
        // The last sleep goes, and one at a later bound comes back before
        // the (deferred) disarm runs: it skipped arming.
        defer_disarm(|| DRIVER.remove(Q, 0, a));
        let b = DRIVER.insert(Q, 0, None, at(61), now, Waker::noop());
        DRIVER.disarm();
        assert_eq!(DRIVER.armed.load(), bound, "bound kept");
        let c = DRIVER.insert(Q, 0, None, at(120), now, Waker::noop());
        assert_eq!(DRIVER.armed.load(), bound, "a later sleep does not re-arm");
        DRIVER.remove(Q, 0, b);
        DRIVER.remove(Q, 0, c);
        assert_eq!(DRIVER.armed.load(), u64::MAX, "disarmed");
    }

    /// An alarm that records what its driver asks of it (`None`: a disarm).
    #[derive(Debug, Default)]
    struct Recorder(Mutex<Vec<Option<Arm>>>);

    impl platform::Timer for Recorder {
        fn new(_: &'static Driver<Self>, _: Qos) -> Self {
            Self::default()
        }

        fn arm(&self, arm: Arm) {
            self.0.lock().expect("recorder").push(Some(arm));
        }

        fn disarm(&self) {
            self.0.lock().expect("recorder").push(None);
        }
    }

    /// Armed at or past its deadline, an alarm gets only what is left of the
    /// sleep's window, not its whole leeway again from now.
    #[test]
    fn an_alarm_armed_late_gets_only_the_slack_left() {
        static DRIVER: Driver<Recorder> = Driver::new();
        const Q: Qos = Qos::Default;
        let ms = Duration::from_millis;
        let now = Instant::now();
        // Sized 160 ms ahead of the deadline: a 10 ms leeway (1/16).
        let arm = |deadline: Instant| {
            DRIVER.armed.store(u64::MAX);
            let sized = deadline.checked_sub(ms(160)).expect("clock");
            DRIVER.insert(Q, 0, None, deadline, sized, Waker::noop());
            let alarm = DRIVER.alarm().expect("armed");
            let last = *alarm.0.lock().expect("recorder").last().expect("an arm");
            last.expect("an arm, not a disarm")
        };
        let ahead = arm(now + ms(1000));
        assert!(ahead.delay <= ms(1000), "{ahead:?}");
        assert_eq!(ahead.leeway, ms(10), "a timely arm: the whole window");
        let inside = arm(now.checked_sub(ms(4)).expect("clock"));
        assert_eq!(inside.delay, Duration::ZERO, "due");
        assert!(inside.leeway <= ms(6), "what is left of it: {inside:?}");
        let after = arm(now.checked_sub(ms(20)).expect("clock"));
        assert_eq!(after.delay, Duration::ZERO, "due");
        assert_eq!(after.leeway, Duration::ZERO, "the window is gone");
    }

    /// Every interleaving of the alarm protocol, step for step as
    /// [`Driver::insert`], [`Driver::remove`] (with its disarm) and
    /// [`Driver::fire`] take them: a shard's locked section is one step, and
    /// a section under `arming` one step per read of a value others write
    /// meanwhile. Deadlines are their own latest instants; an expiry at `t`
    /// takes the sleeps due by `t`, a stale callback (no alarm pending) none.
    /// Once every thread is done: each sleep left has the alarm pending by
    /// its latest instant, `armed` never promises an alarm that is not
    /// pending (a later insert would skip arming on it). (An alarm can be
    /// left without sleeps: armed for a sleep an expiry took meanwhile, or
    /// hidden from the disarm by a stale callback's reset. Its one callback
    /// finds nothing and arms nothing.) Change it with the protocol.
    #[test]
    #[cfg_attr(miri, ignore = "exhaustive model: minutes under Miri")]
    fn the_alarm_protocol_never_loses_a_sleep() {
        use model::{Op, explore};
        let insert = |shard, latest| Op::Insert { shard, latest };
        let worlds = explore(&[
            &[insert(0, 2), Op::Remove],
            &[insert(1, 3), Op::Remove],
            &[insert(0, 1)],
            &[Op::Fire, Op::Fire],
        ]);
        assert!(worlds > 1_000, "explored the interleavings: {worlds}");
    }

    /// The alarm protocol as a state machine, for
    /// [`the_alarm_protocol_never_loses_a_sleep`].
    mod model {
        use std::collections::{HashSet, VecDeque};

        /// `armed` / `next` with nothing in them.
        const NONE: u8 = u8::MAX;

        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub(super) enum Op {
            /// A sleep in `shard` due by `latest` (its first pending poll).
            Insert { shard: u8, latest: u8 },
            /// This thread's last sleep dropped.
            Remove,
            /// The alarm's callback.
            Fire,
        }

        /// Where a thread is inside its current op.
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        enum Pc {
            Op,
            /// `arm_by`: the unlocked check, then the section under `arming`.
            ArmCheck(u8),
            ArmLock(u8),
            /// The last sleep went: `disarm_if_idle`'s check, then `disarm`.
            DisarmCheck,
            DisarmLock,
            /// `disarm` holds `arming` and set `armed` to none: the bound it found.
            DisarmReload(u8),
            /// `fire` triggered at `now`.
            FireLock(u8),
            FireLoad(u8),
            /// Shards left to scan, and the earliest latest instant left.
            FireShard {
                now: u8,
                mask: u8,
                next: u8,
            },
            Done,
        }

        #[derive(Clone, PartialEq, Eq, Hash, Debug)]
        struct World {
            /// `(latest, owner)` per shard.
            shards: [Vec<(u8, u8)>; 2],
            occupied: u8,
            armed: u8,
            /// Whether a thread holds `arming`.
            arming: bool,
            /// The pending OS alarm.
            alarm: Option<u8>,
            /// Per thread: its current op and where in it.
            at: Vec<(usize, Pc)>,
            /// Per thread: its last sleep's `(shard, latest)`.
            mine: Vec<Option<(u8, u8)>>,
        }

        /// The next state if thread `t` (running `program`) can move.
        #[expect(clippy::too_many_lines, reason = "one arm per protocol step")]
        fn step(w: &World, t: usize, program: &[Op]) -> Option<World> {
            let mut w = w.clone();
            let (op, pc) = w.at[t];
            let owner = t as u8;
            let next = match pc {
                Pc::Done => return None,
                Pc::Op => match program.get(op) {
                    None => Pc::Done,
                    Some(&Op::Insert { shard, latest }) => {
                        let s = &mut w.shards[usize::from(shard)];
                        if s.is_empty() {
                            w.occupied |= 1 << shard;
                        }
                        s.push((latest, owner));
                        s.sort_unstable();
                        w.mine[t] = Some((shard, latest));
                        Pc::ArmCheck(latest)
                    }
                    Some(Op::Remove) => {
                        let (shard, latest) = w.mine[t].expect("inserted first");
                        let s = &mut w.shards[usize::from(shard)];
                        let found = s.iter().position(|&e| e == (latest, owner));
                        let removed = found.map(|i| s.remove(i)).is_some();
                        let mut last = false;
                        if removed && s.is_empty() {
                            let prev = w.occupied;
                            w.occupied &= !(1 << shard);
                            last = prev == 1 << shard;
                        }
                        if last { Pc::DisarmCheck } else { Pc::Op }
                    }
                    // An expiry, or a stale callback that finds nothing due.
                    Some(Op::Fire) => Pc::FireLock(w.alarm.take().unwrap_or(0)),
                },
                Pc::ArmCheck(latest) if latest >= w.armed => Pc::Op,
                Pc::ArmCheck(latest) => Pc::ArmLock(latest),
                Pc::ArmLock(latest) => {
                    if w.arming {
                        return None;
                    }
                    if latest < w.armed {
                        w.armed = latest;
                        w.alarm = Some(latest);
                    }
                    Pc::Op
                }
                Pc::DisarmCheck if w.occupied == 0 => Pc::DisarmLock,
                Pc::DisarmCheck => Pc::Op,
                Pc::DisarmLock => {
                    if w.arming {
                        return None;
                    }
                    if w.armed == NONE {
                        Pc::Op
                    } else {
                        w.arming = true;
                        Pc::DisarmReload(std::mem::replace(&mut w.armed, NONE))
                    }
                }
                Pc::DisarmReload(bound) => {
                    if w.occupied == 0 {
                        w.alarm = None;
                    } else {
                        w.armed = bound;
                    }
                    w.arming = false;
                    Pc::Op
                }
                Pc::FireLock(now) => {
                    if w.arming {
                        return None;
                    }
                    w.armed = NONE;
                    Pc::FireLoad(now)
                }
                Pc::FireLoad(now) => Pc::FireShard {
                    now,
                    mask: w.occupied,
                    next: NONE,
                },
                Pc::FireShard { next, mask: 0, .. } if next == NONE => Pc::Op,
                Pc::FireShard { next, mask: 0, .. } => Pc::ArmCheck(next),
                Pc::FireShard { now, mask, next } => {
                    let i = mask.trailing_zeros() as usize;
                    let s = &mut w.shards[i];
                    s.retain(|&(latest, _)| latest > now);
                    let next = if let Some(&(first, _)) = s.first() {
                        next.min(first)
                    } else {
                        w.occupied &= !(1 << i);
                        next
                    };
                    Pc::FireShard {
                        now,
                        mask: mask & !(1 << i),
                        next,
                    }
                }
            };
            w.at[t] = match next {
                Pc::Done => (op, Pc::Done),
                // The op's last step: on to the next one.
                Pc::Op => (op + 1, Pc::Op),
                _ => (op, next),
            };
            Some(w)
        }

        /// Every interleaving of `programs` (one per thread), checking each
        /// end state; returns how many states it reached.
        pub(super) fn explore(programs: &[&[Op]]) -> usize {
            let start = World {
                shards: [Vec::new(), Vec::new()],
                occupied: 0,
                armed: NONE,
                arming: false,
                alarm: None,
                at: vec![(0, Pc::Op); programs.len()],
                mine: vec![None; programs.len()],
            };
            let mut seen = HashSet::from([start.clone()]);
            let mut todo = VecDeque::from([start]);
            while let Some(w) = todo.pop_front() {
                let mut moved = false;
                for (t, program) in programs.iter().enumerate() {
                    if let Some(n) = step(&w, t, program) {
                        moved = true;
                        if seen.insert(n.clone()) {
                            todo.push_back(n);
                        }
                    }
                }
                if !moved {
                    check_end(&w);
                }
            }
            seen.len()
        }

        fn check_end(w: &World) {
            assert!(
                w.at.iter().all(|&(_, pc)| pc == Pc::Done),
                "deadlock: {w:?}"
            );
            for &(latest, _) in w.shards.iter().flatten() {
                assert!(
                    w.alarm.is_some_and(|t| t <= latest),
                    "a sleep due by {latest} without its alarm: {w:?}"
                );
            }
            assert!(
                w.armed == NONE || w.alarm.is_some_and(|t| t <= w.armed),
                "`armed` promises an alarm that is not pending: {w:?}"
            );
        }
    }

    #[test]
    fn leeway_bounds() {
        for qos in checks::CLASSES {
            for ms in [0, 1, 2, 15, 16, 32, 100, 240, 241, 400, 10_000] {
                checks::leeway_bounds(qos, Duration::from_millis(ms));
            }
        }
        let default = Slack::of(Qos::Default);
        assert_eq!(
            default.leeway(Duration::from_micros(999)),
            Duration::ZERO,
            "precise"
        );
        assert_eq!(
            default.leeway(Duration::from_millis(160)),
            Duration::from_millis(10),
            "1/16"
        );
        assert_eq!(
            default.leeway(Duration::from_secs(10)),
            Duration::from_millis(15),
            "capped at a tick"
        );
        assert_eq!(
            Slack::of(Qos::Background).leeway(Duration::from_secs(10)),
            Duration::from_millis(100),
            "deferrable"
        );
        assert_eq!(
            Slack::of(Qos::UserInteractive).leeway(Duration::from_millis(16)),
            Duration::from_millis(1) / 2,
            "frame-paced"
        );
    }

    #[test]
    fn next_alarm_exact() {
        // An earlier deadline with more leeway must not hide a later, tighter one.
        assert_eq!(
            next_alarm(None, [(10, 110), (20, 20), (200, 200)], SCAN),
            Some((20, 20)),
            "tighter later entry"
        );
        assert_eq!(next_alarm::<u8>(None, [], SCAN), None, "empty");
        assert_eq!(
            next_alarm(None, [(10, 110), (20, 90), (30, 30)], 1),
            Some((20, 20)),
            "budget spent: settle for the next deadline"
        );
        let vals = [0u8, 1, 5, 9];
        for a in vals {
            for b in vals {
                for c in vals {
                    for d in vals {
                        for split in 0..=4 {
                            for budget in 0..=4 {
                                let es = [(a, b), (c, d), (b, a), (d, c)];
                                checks::next_alarm_exact(&es, split, budget);
                            }
                        }
                    }
                }
            }
        }
    }

    /// A waker whose drop polls another sleep on the same shard: dropped
    /// outside the shard lock, so this neither deadlocks nor poisons it.
    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn reentrant_waker_drop() {
        struct Reenter;
        #[expect(clippy::manual_noop_waker, reason = "its drop is the point")]
        impl std::task::Wake for Reenter {
            fn wake(self: std::sync::Arc<Self>) {}
        }
        impl Drop for Reenter {
            fn drop(&mut self) {
                let mut s = sleep(Duration::from_secs(3600));
                let _ = Pin::new(&mut s).poll(&mut Context::from_waker(Waker::noop()));
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut s = sleep(Duration::from_secs(3600));
            let reenter = Waker::from(std::sync::Arc::new(Reenter));
            assert!(
                Pin::new(&mut s)
                    .poll(&mut Context::from_waker(&reenter))
                    .is_pending(),
                "armed"
            );
            drop(reenter);
            // Replaces (drops) the driver's copy: the last `Reenter` reference.
            assert!(
                Pin::new(&mut s)
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending(),
                "still armed"
            );
            drop(s);
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("waker drop re-entering the driver deadlocked");
    }

    /// A panicking waker costs only its own wake: the rest of the expiry is
    /// delivered and the alarm keeps working.
    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn panicking_waker_spares_the_rest() {
        struct Boom;
        impl std::task::Wake for Boom {
            fn wake(self: std::sync::Arc<Self>) {
                panic!("waker panicked (expected by this test)");
            }
        }
        let at = Instant::now() + Duration::from_millis(20);
        let (mut a, mut b, mut c) = (sleep_until(at), sleep_until(at), sleep_until(at));
        let boom = Waker::from(std::sync::Arc::new(Boom));
        let me = crate::task::ThreadWaker::current();
        let ok = Waker::from(std::sync::Arc::clone(&me));
        assert!(
            Pin::new(&mut a)
                .poll(&mut Context::from_waker(&boom))
                .is_pending(),
            "a"
        );
        assert!(
            Pin::new(&mut b)
                .poll(&mut Context::from_waker(&ok))
                .is_pending(),
            "b"
        );
        assert!(
            Pin::new(&mut c)
                .poll(&mut Context::from_waker(&boom))
                .is_pending(),
            "c"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !me.take() {
            assert!(Instant::now() < deadline, "wake lost to a panicking waker");
            std::thread::park_timeout(Duration::from_millis(10));
        }
        crate::run(sleep(Duration::from_millis(2)));
    }

    /// `Duration::MAX` must not panic and must not elapse.
    #[test]
    fn sleep_duration_max_is_never() {
        let s = sleep(Duration::MAX);
        assert!(!s.is_elapsed(), "never elapses");
        assert!(
            s.deadline() > Instant::now() + Duration::from_hours(24 * 365),
            "far future"
        );
        assert!(
            timeout(Duration::MAX, async { 5 })
                .delay
                .is_some_and(|d| d.entry.is_none()),
            "lazy timer"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn reset_later_still_fires_at_the_new_deadline() {
        crate::run(async {
            let start = Instant::now();
            let mut s = sleep(Duration::from_millis(5));
            let mut s = Pin::new(&mut s);
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(s.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "armed"
            );
            s.reset(start + Duration::from_millis(40));
            s.await;
            assert!(start.elapsed() >= Duration::from_millis(40), "not early");
        });
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn reset_rearms_in_place() {
        crate::run(async {
            let mut s = sleep(Duration::from_secs(60));
            let mut s = Pin::new(&mut s);
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(s.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "armed"
            );
            s.reset(Instant::now() + Duration::from_millis(5));
            s.await;
        });
    }

    /// After an earlier sleep fires, the alarm re-arms for a later one whose
    /// leeway was sized for its full delay (15 ms) but whose remaining delay
    /// is short (Windows: the precise path, which rejects a tolerable delay).
    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn rearm_after_fire_with_long_leeway() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            crate::run(async {
                let mut long = sleep(Duration::from_millis(300));
                let mut short = sleep(Duration::from_millis(285));
                std::future::poll_fn(|cx| {
                    let l = Pin::new(&mut long).poll(cx);
                    let s = Pin::new(&mut short).poll(cx);
                    if l.is_ready() && s.is_ready() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            });
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("re-armed alarm never fired");
    }

    /// The driver fires an entry between a poll's clock read and its waker
    /// swap (simulated by removing the entry, as `fire` does): the new waker
    /// is not stored, so the poll must not return `Pending` on a dead entry.
    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn new_waker_after_fire_is_not_lost() {
        let fire = |s: &Sleep| {
            let e = s.entry.as_ref().expect("entry");
            e.driver.remove(e.qos, e.shard.into(), e.key);
        };
        let a = Waker::noop();
        let b = Waker::from(crate::task::ThreadWaker::current());
        let mut s = sleep(Duration::from_secs(3600));
        assert!(
            Pin::new(&mut s)
                .poll(&mut Context::from_waker(a))
                .is_pending()
        );
        fire(&s);
        assert!(
            Pin::new(&mut s)
                .poll(&mut Context::from_waker(&b))
                .is_ready(),
            "fired entry: done"
        );
        assert!(s.entry.is_none());

        // Pushed back by `reset` before the fire: re-inserted for the new deadline.
        let mut s = sleep(Duration::from_secs(3600));
        assert!(
            Pin::new(&mut s)
                .poll(&mut Context::from_waker(a))
                .is_pending()
        );
        s.reset(Instant::now() + Duration::from_secs(7200));
        fire(&s);
        assert!(
            Pin::new(&mut s)
                .poll(&mut Context::from_waker(&b))
                .is_pending(),
            "pushed back: still pending"
        );
        let e = s.entry.as_ref().expect("entry");
        assert_eq!(e.key.0, s.deadline, "re-keyed to the new deadline");
        assert!(e.driver.contains(e.shard.into(), e.key), "re-inserted");
        assert!(e.waker.will_wake(&b), "with the new waker");
    }

    /// One driver entry per sleep: re-keyed by an earlier `reset`, kept by a
    /// later one, removed on drop.
    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn entry_rekeyed_and_removed() {
        crate::run(async {
            let mut s = sleep(Duration::from_secs(3600));
            let pending = std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut s).poll(cx))).await;
            assert!(pending.is_pending(), "armed");
            let at = |s: &Sleep| {
                s.entry
                    .as_ref()
                    .map(|e| (e.driver, usize::from(e.shard), e.key))
            };
            let (d, shard, old) = at(&s).expect("entry");
            s.reset(Instant::now() + Duration::from_secs(7200));
            assert_eq!(at(&s).map(|e| e.2), Some(old), "later: entry kept");
            s.reset(Instant::now() + Duration::from_mins(30));
            let (_, _, new) = at(&s).expect("entry");
            assert!(
                !d.contains(shard, old) && d.contains(shard, new),
                "earlier: re-keyed"
            );
            drop(s);
            assert!(!d.contains(shard, new), "removed on drop");
        });
    }

    /// A timeout whose future wins after a pending poll removes its sleep.
    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn completed_timeout_releases_its_sleep() {
        let mut first = true;
        let mut t = timeout(
            Duration::from_secs(60),
            std::future::poll_fn(move |_| {
                if std::mem::take(&mut first) {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            }),
        );
        let mut cx = Context::from_waker(Waker::noop());
        let mut t = Pin::new(&mut t);
        assert!(t.as_mut().poll(&mut cx).is_pending(), "armed");
        assert!(t.delay.as_ref().is_some_and(|d| d.entry.is_some()));
        assert_eq!(t.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        assert!(t.delay.is_none(), "sleep removed on completion");
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn timeout_ready_future_arms_nothing() {
        assert_eq!(
            crate::run(timeout(Duration::from_secs(1), async { 3 })),
            Ok(3)
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS timers")]
    fn never_wakes_early() {
        crate::run(async {
            for ms in [0, 1, 2, 5, 16, 20] {
                let d = Duration::from_millis(ms);
                let start = Instant::now();
                sleep(d).await;
                assert!(start.elapsed() >= d, "{ms} ms sleep woke early");
            }
        });
    }
}
