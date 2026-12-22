//! Timer drivers, sleeps and timeouts on the real clock, plus a model of the alarm protocol.
#![expect(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns panic on failure"
)]
use super::{
    Arm, Context, Driver, EMPTIED, Future, Instant, Mutex, Ordering, Pin, Poll, Qos, SCAN, SHARDS,
    Slack, Sleep, Waker, defer_disarm, next_alarm, platform, real_now, sleep, sleep_until, timeout,
};
use std::time::Duration;

mod checks {
    use super::super::{Duration, PRECISE_BELOW, Qos, Slack, next_alarm};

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

#[test]
fn occupied_shards_track_rekeys_removals_and_expiry() {
    static DRIVER: Driver = Driver::new();
    const Q: Qos = Qos::Default;
    let now = real_now();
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
    let now = real_now();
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
    let now = real_now();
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
        self.0.lock().unwrap().push(Some(arm));
    }

    fn disarm(&self) {
        self.0.lock().unwrap().push(None);
    }
}

/// Armed at or past its deadline, an alarm gets only what is left of the
/// sleep's window, not its whole leeway again from now.
#[test]
fn an_alarm_armed_late_gets_only_the_slack_left() {
    static DRIVER: Driver<Recorder> = Driver::new();
    const Q: Qos = Qos::Default;
    let ms = Duration::from_millis;
    let now = real_now();
    // Sized 160 ms ahead of the deadline: a 10 ms leeway (1/16).
    let arm = |deadline: Instant| {
        DRIVER.armed.store(u64::MAX);
        let sized = deadline - ms(160);
        DRIVER.insert(Q, 0, None, deadline, sized, Waker::noop());
        let alarm = DRIVER.alarm().expect("armed");
        let last = *alarm.0.lock().unwrap().last().expect("an arm");
        last.expect("an arm, not a disarm")
    };
    let ahead = arm(now + ms(1000));
    assert!(ahead.delay <= ms(1000), "{ahead:?}");
    assert_eq!(ahead.leeway, ms(10), "a timely arm: the whole window");
    let inside = arm(now - ms(4));
    assert_eq!(inside.delay, Duration::ZERO, "due");
    assert!(inside.leeway <= ms(6), "what is left of it: {inside:?}");
    let after = arm(now - ms(20));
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
    let at = real_now() + Duration::from_millis(20);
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
    let deadline = real_now() + Duration::from_secs(5);
    while !me.take() {
        assert!(real_now() < deadline, "wake lost to a panicking waker");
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
        s.deadline() > real_now() + Duration::from_hours(24 * 365),
        "far future"
    );
    assert!(
        timeout(Duration::MAX, async { 5 })
            .delay
            .is_some_and(|d| d.os_entry().is_none()),
        "lazy timer"
    );
}

#[test]
#[cfg_attr(miri, ignore = "OS timers")]
fn reset_later_still_fires_at_the_new_deadline() {
    crate::run(async {
        let start = real_now();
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
        s.reset(real_now() + Duration::from_millis(5));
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
        let e = s.os_entry().expect("entry");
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
    assert!(s.entry.is_none(), "entry gone");

    // Pushed back by `reset` before the fire: re-inserted for the new deadline.
    let mut s = sleep(Duration::from_secs(3600));
    assert!(
        Pin::new(&mut s)
            .poll(&mut Context::from_waker(a))
            .is_pending()
    );
    s.reset(real_now() + Duration::from_secs(7200));
    fire(&s);
    assert!(
        Pin::new(&mut s)
            .poll(&mut Context::from_waker(&b))
            .is_pending(),
        "pushed back: still pending"
    );
    let e = s.os_entry().expect("entry");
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
            s.os_entry()
                .map(|e| (e.driver, usize::from(e.shard), e.key))
        };
        let (d, shard, old) = at(&s).expect("entry");
        s.reset(real_now() + Duration::from_secs(7200));
        assert_eq!(at(&s).map(|e| e.2), Some(old), "later: entry kept");
        s.reset(real_now() + Duration::from_mins(30));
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
    assert!(t.delay.as_ref().is_some_and(|d| d.os_entry().is_some()));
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
            let start = real_now();
            sleep(d).await;
            assert!(start.elapsed() >= d, "{ms} ms sleep woke early");
        }
    });
}

/// Fires by `deadline + leeway + OS latency` (generous latency for CI noise),
/// never early: concurrent sleeps across one driver.
#[test]
#[cfg_attr(miri, ignore = "OS timers")]
fn lateness_is_bounded_by_leeway() {
    let delays = [1u64, 3, 7, 20, 50, 120];
    let lates = crate::run(async move {
        let hs: Vec<_> = delays
            .iter()
            .map(|&ms| {
                crate::spawn(async move {
                    let d = Duration::from_millis(ms);
                    let start = real_now();
                    sleep(d).await;
                    (d, real_now().saturating_duration_since(start))
                })
            })
            .collect();
        let mut out = Vec::new();
        for h in hs {
            out.push(h.await);
        }
        out
    });
    for (d, took) in lates {
        assert!(took >= d, "{d:?} woke early: {took:?}");
        let bound = d + Slack::of(Qos::Default).leeway(d) + Duration::from_millis(50);
        assert!(took <= bound, "{d:?} late: {took:?} > {bound:?}");
    }
}
