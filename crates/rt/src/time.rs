//! Timers: one process driver per [`Qos`] class, nudged by one OS alarm
//! (and, under the `sim` feature, the simulator's virtual timers).
//!
//! A [`Sleep`] is an entry in one of its driver's ordered maps (`(deadline,
//! id)` → waker, sharded by inserting thread), inserted on the first pending
//! poll, re-keyed on [`Sleep::reset`] and removed on drop: an O(log n) map op
//! under one short, rarely contended lock, no OS object per sleep. The
//! driver keeps its OS alarm ([`Timer`](platform::Timer)) armed for the
//! entry with the earliest latest-acceptable instant (`deadline + leeway`),
//! so a new sleep makes a syscall only when it moves that instant earlier,
//! and nearby sleeps share one expiry. On expiry the driver wakes every
//! entry whose deadline passed and re-arms for the next ([`next_alarm`]); an
//! early OS fire just re-arms. Dropping the last sleep disarms the alarm, so
//! an idle process gets no stray callback; that disarm is deferred to the
//! end of the current worker turn, [`crate::run`] poll or OS callback batch
//! ([`defer_disarm`]), so a timeout replaced by the next one in the same
//! turn costs no syscall.
//!
//! Wakers are cloned, dropped and woken outside the shard locks (their code
//! may touch the driver), and each wake is [`contain`]ed.

use std::cell::{Cell, UnsafeCell};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::iter;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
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
const PRECISE_BELOW: Duration = Duration::from_millis(1);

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

/// Entries one shard's [`next_alarm`] scan visits per expiry.
const SCAN: usize = 16;

/// Fold `entries` (`(deadline, latest)` pairs in deadline order, `latest >=
/// deadline`) into `acc`, the alarm window `(start, by)`: `by` is no later
/// than any entry's latest acceptable instant, `start` the deadline of the
/// entry that sets it. Stops at the first deadline at or past `by`. After
/// `budget` entries it settles for the next entry's deadline (which bounds
/// every unvisited entry's latest instant from below): a dense cluster then
/// fires a little early instead of costing a long scan per expiry.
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
/// `armed` (ns on the real clock, `u64::MAX` = disarmed) is the latest
/// instant the alarm will fire by; an insert takes `arming` only to move it
/// earlier. `fire` resets `armed` before scanning the shards and an insert
/// checks it after its shard insert (both `SeqCst`), so every entry is
/// either seen by the scan or arms the alarm itself.
///
/// All zero until used, so the [`DRIVERS`] statics live in `.bss`.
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

/// A driver's OS alarm: created once, under `arming`, never dropped.
struct Alarm<A> {
    made: AtomicBool,
    alarm: UnsafeCell<MaybeUninit<A>>,
}

// SAFETY: written once, under `arming`, before `made` publishes it (Release /
// Acquire); only shared (`A: Sync`) after that.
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

    /// The alarm, created by `new` if none is. `_arming` serializes creation.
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
const _: () = assert!(
    CLASSES <= 7 && SHARDS <= 16,
    "rt: timer bit sets too narrow"
);

/// One driver per class, indexed by `Qos::index()`.
pub(crate) static DRIVERS: [Driver; CLASSES] = [const { Driver::new() }; CLASSES];

thread_local! {
    /// [`OPEN`] while a [`defer_disarm`] scope runs on this thread, plus a
    /// bit per driver whose last sleep was dropped in it.
    static EMPTIED: Cell<u8> = const { Cell::new(0) };
}

/// [`EMPTIED`]: a scope is open.
const OPEN: u8 = 1 << 7;

/// Run `f` (a worker turn, a [`crate::run`] poll, an OS callback),
/// disarming the alarm of every driver whose last sleep `f` dropped once it
/// returns (or unwinds), if no sleep came back meanwhile.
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

/// The driver clock in ns (`u64::MAX` is reserved for "disarmed").
fn nanos(t: Instant) -> u64 {
    t.nanos().min(u64::MAX - 1)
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

/// No user code runs under these locks, so a poisoned one is still consistent.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<A: platform::Timer> Driver<A> {
    fn shard(&self, i: usize) -> MutexGuard<'_, Shard> {
        lock(&self.shards[i])
    }

    /// This driver's OS alarm, if a sleep created it.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn alarm(&self) -> Option<&A> {
        self.alarm.get()
    }

    /// Make the alarm fire by `deadline + leeway` (no-op if it already
    /// will), creating it with `new` if there is none yet.
    fn arm_by(&'static self, deadline: Instant, leeway: Duration, new: impl FnOnce() -> A) {
        let by = deadline + leeway;
        let latest = nanos(by);
        if latest >= self.armed.load() {
            return;
        }
        let arming = lock(&self.arming);
        if latest < self.armed.load() {
            self.armed.store(latest);
            let alarm = self.alarm.get_or_init(&arming, new);
            // Read the clock last: waiting for the lock must not push the
            // expiry back. Past the deadline, the window shrinks to what is
            // left of it.
            let now = real_now();
            let start = deadline.max(now);
            alarm.arm(Arm {
                delay: start.saturating_duration_since(now),
                leeway: by.saturating_duration_since(start),
            });
        }
    }

    /// Insert `deadline` into `shard` (re-keying `old` in place if given), a
    /// sleep of class `qos` (this driver's); `now` sizes the leeway.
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
        drop(replaced); // outside the lock: a waker's drop may touch the driver
        self.arm_by(deadline, leeway, || A::new(self, qos));
        key
    }

    /// Point a pending entry at a new waker. `false` if [`fire`](Self::fire)
    /// already took the entry (its deadline passed).
    #[must_use]
    fn set_waker(&self, shard: usize, key: Key, mut waker: Waker) -> bool {
        let found = if let Some(e) = self.shard(shard).timers.get_mut(&key) {
            std::mem::swap(&mut e.0, &mut waker);
            true
        } else {
            false
        };
        drop(waker); // outside the lock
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
        drop(removed); // outside the lock
        if last {
            let emptied = EMPTIED.get();
            if emptied & OPEN == 0 {
                self.disarm_if_idle();
            } else {
                EMPTIED.set(emptied | 1 << qos.index());
            }
        }
    }

    /// Cancel the alarm if no sleep is left.
    fn disarm_if_idle(&self) {
        if self.occupied.load(Ordering::SeqCst) == 0 {
            self.disarm();
        }
    }

    /// Races: an insert sets its shard bit before reading `armed` (both
    /// `SeqCst`). If this check sees no bit after storing `u64::MAX`, any
    /// later insert sees `u64::MAX` and arms after the disarm (`arming`
    /// serializes them). If it sees one, the alarm stays pending, and so does
    /// its bound: that insert may have read the old bound and rightly skipped
    /// arming.
    fn disarm(&self) {
        let _arming = lock(&self.arming);
        let bound = self.armed.load();
        if bound == u64::MAX {
            return;
        }
        self.armed.store(u64::MAX);
        if self.occupied.load(Ordering::SeqCst) != 0 {
            self.armed.store(bound);
        } else if let Some(alarm) = self.alarm.get() {
            alarm.disarm();
        }
    }

    /// The OS alarm expired: wake every passed deadline, re-arm for the next
    /// (before waking, so the next expiry can run concurrently).
    pub(crate) fn fire(&'static self) {
        {
            let _arming = lock(&self.arming);
            self.armed.store(u64::MAX);
        }
        let now = real_now();
        let mut due = Vec::new();
        let mut next: Option<(Instant, Instant)> = None;
        for i in ones(self.occupied.load(Ordering::SeqCst)) {
            let mut s = self.shard(i);
            while let Some(e) = s.timers.first_entry().filter(|e| e.key().0 <= now) {
                due.push(e.remove().0);
            }
            if s.timers.is_empty() {
                self.occupied.fetch_and(!(1 << i), Ordering::SeqCst);
                continue;
            }
            let entries = s.timers.iter().map(|(&(d, _), &(_, l))| (d, d + l));
            next = next_alarm(next, entries, SCAN);
        }
        if let Some((start, by)) = next {
            self.arm_by(start, by.saturating_duration_since(start), || {
                unreachable!("rt: a timer fired without its alarm")
            });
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
    qos: Qos,
    shard: u8,
    key: Key,
    /// The waker the driver holds (for `will_wake` checks without the lock).
    waker: Waker,
}

enum Entry {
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
    entry: Option<Entry>,
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some(Entry::Os(e)) = &self.entry {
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
            Some(Entry::Os(e)) if deadline < e.key.0 => {
                e.key = e.driver.insert(
                    e.qos,
                    e.shard.into(),
                    Some(e.key),
                    deadline,
                    real_now(),
                    &e.waker,
                );
            }
            #[cfg(feature = "sim")]
            Some(Entry::Sim(t)) if deadline < t.deadline() => t.rekey(deadline),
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
            Some(Entry::Os(e)) => {
                let new_waker = !e.waker.will_wake(cx.waker());
                if new_waker {
                    e.waker.clone_from(cx.waker());
                }
                let shard = e.shard.into();
                if now >= e.key.0 {
                    // Fired at the old deadline; pushed back by `reset`.
                    e.key =
                        e.driver
                            .insert(e.qos, shard, Some(e.key), self.deadline, now, &e.waker);
                } else if new_waker && !e.driver.set_waker(shard, e.key, e.waker.clone()) {
                    // Fired after `now` was read, waking the old waker.
                    if self.deadline <= e.key.0 {
                        self.entry = None;
                        return Poll::Ready(());
                    }
                    e.key =
                        e.driver
                            .insert(e.qos, shard, Some(e.key), self.deadline, now, &e.waker);
                }
            }
            #[cfg(feature = "sim")]
            Some(Entry::Sim(_)) => {
                unreachable!("rt: a simulated sleep polled outside its simulation")
            }
            None => {
                let qos = crate::runtime::current_qos();
                let driver = &DRIVERS[qos.index()];
                let shard = shard_index();
                let waker = cx.waker().clone();
                let key = driver.insert(qos, shard.into(), None, self.deadline, now, &waker);
                self.entry = Some(Entry::Os(OsEntry {
                    driver,
                    qos,
                    shard,
                    key,
                    waker,
                }));
            }
        }
        Poll::Pending
    }

    /// Poll on the simulator's timers, if this sleep belongs to one (its
    /// entry, or the simulation running on this thread).
    #[cfg(feature = "sim")]
    fn poll_sim(&mut self, cx: &mut Context<'_>) -> Option<Poll<()>> {
        let sim = match &self.entry {
            Some(Entry::Os(_)) => return None,
            Some(Entry::Sim(t)) => t.sim(),
            None => crate::sim::current()?,
        };
        if sim.now() >= self.deadline {
            self.entry = None;
            return Some(Poll::Ready(()));
        }
        if let Some(Entry::Sim(t)) = &mut self.entry
            && t.set_waker(cx.waker())
        {
            if t.deadline() != self.deadline {
                // Pushed back by `reset` (later): re-key now, while virtual
                // time stands still it costs nothing.
                t.rekey(self.deadline);
            }
            return Some(Poll::Pending);
        }
        self.entry = Some(Entry::Sim(crate::sim::Timer::insert(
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
            Some(Entry::Os(e)) => Some(e),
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
