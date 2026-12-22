//! Timer drivers, sleeps and timeouts on the real clock, plus a model of the alarm protocol.
#![expect(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns panic on failure"
)]
use super::{
    Arm, Context, Driver, Future, Instant, Mutex, Pin, Poll, Qos, SCAN, Slack, Sleep, Waker,
    next_alarm, platform, real_now, sleep, sleep_until, timeout,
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

    /// [`next_alarm`] over `(deadline, leeway)` entries sorted by deadline: a
    /// window ending no later than any entry's latest instant, exactly at
    /// the earliest one when `budget` covers the entries.
    pub(super) fn next_alarm_exact(entries: &[(u8, u8)], budget: usize) {
        let mut all: Vec<(u16, u16)> = entries
            .iter()
            .map(|&(d, l)| (u16::from(d), u16::from(d) + u16::from(l)))
            .collect();
        all.sort_unstable();
        let got = next_alarm(all.iter().copied(), budget);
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

/// An alarm that records what its driver asks of it.
#[derive(Debug, Default)]
struct Recorder(Mutex<Vec<Arm>>);

impl platform::Timer for Recorder {
    fn new(_: &'static Driver<Self>, _: Qos) -> Self {
        Self::default()
    }

    fn arm(&self, arm: Arm) {
        self.0.lock().unwrap().push(arm);
    }
}

/// How often the driver armed its alarm, and the last time it did.
fn arms(driver: &'static Driver<Recorder>) -> (usize, Option<Arm>) {
    driver
        .with_alarm(|a| {
            let arms = a.0.lock().unwrap();
            (arms.len(), arms.last().copied())
        })
        .unwrap_or_default()
}

/// The timeout pattern (arm, drop, arm the next one later) makes one
/// syscall, not one per timeout; an earlier deadline makes one more.
#[test]
fn only_an_earlier_deadline_arms_the_alarm() {
    static DRIVER: Driver<Recorder> = Driver::new(Qos::Background);
    let now = real_now();
    let at = |s| now + Duration::from_secs(s);
    for s in 60..70 {
        let key = DRIVER.insert(None, at(s), now, Waker::noop());
        DRIVER.remove(key);
    }
    assert_eq!(arms(&DRIVER).0, 1, "later deadlines are covered");
    DRIVER.insert(None, at(30), now, Waker::noop());
    assert_eq!(arms(&DRIVER).0, 2, "an earlier one is not");
}

/// Armed at or past its deadline, an alarm gets only what is left of the
/// sleep's window, not its whole leeway again from now.
#[test]
fn an_alarm_armed_late_gets_only_the_slack_left() {
    static DRIVER: Driver<Recorder> = Driver::new(Qos::Default);
    let ms = Duration::from_millis;
    let now = real_now();
    // Sized 160 ms ahead of the deadline: a 10 ms leeway (1/16).
    let arm = |deadline: Instant| {
        DRIVER.lock().armed = None;
        DRIVER.insert(None, deadline, deadline - ms(160), Waker::noop());
        arms(&DRIVER).1.expect("armed")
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

/// The driver's invariant under any operation sequence (its lock makes
/// every interleaving one of these): a sleep is never left without an alarm
/// that fires by its latest acceptable instant.
#[test]
fn sleeps_always_have_their_alarm() {
    static DRIVER: Driver<Recorder> = Driver::new(Qos::Utility);
    let now = real_now();
    let check = |ops: &[u8]| {
        let mut keys = Vec::new();
        for &op in ops {
            // Deadlines from 2 s ago to 13 s ahead.
            let at = now + Duration::from_secs(u64::from(op >> 4)) - Duration::from_secs(2);
            match op & 3 {
                0 => DRIVER.fire(),
                1 if !keys.is_empty() => {
                    DRIVER.remove(keys.swap_remove(usize::from(op >> 4) % keys.len()));
                }
                2 if !keys.is_empty() => {
                    let old = keys.pop();
                    keys.push(DRIVER.insert(old, at, now, Waker::noop()));
                }
                _ => keys.push(DRIVER.insert(None, at, now, Waker::noop())),
            }
            let s = DRIVER.lock();
            let latest = s.timers.iter().map(|(&(d, _), &(_, l))| d + l).min();
            assert!(
                latest.is_none_or(|l| s.armed.is_some_and(|by| by <= l)),
                "{ops:?}: due by {latest:?}, armed for {:?}",
                s.armed
            );
        }
        for k in keys {
            DRIVER.remove(k);
        }
    };
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..if cfg!(miri) { 20 } else { 5_000 } {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        check(&x.to_le_bytes());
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
        next_alarm([(10, 110), (20, 20), (200, 200)], SCAN),
        Some((20, 20)),
        "tighter later entry"
    );
    assert_eq!(next_alarm::<u8>([], SCAN), None, "empty");
    assert_eq!(
        next_alarm([(10, 110), (20, 90), (30, 30)], 1),
        Some((20, 20)),
        "budget spent: settle for the next deadline"
    );
    let vals = [0u8, 1, 5, 9];
    for a in vals {
        for b in vals {
            for c in vals {
                for d in vals {
                    for budget in 0..=4 {
                        let es = [(a, b), (c, d), (b, a), (d, c)];
                        checks::next_alarm_exact(&es, budget);
                    }
                }
            }
        }
    }
}

/// A waker whose drop polls another sleep on the same driver: dropped
/// outside the lock, so this neither deadlocks nor poisons it.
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
        e.driver.remove(e.key);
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
    assert!(e.driver.contains(e.key), "re-inserted");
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
        let at = |s: &Sleep| s.os_entry().map(|e| (e.driver, e.key));
        let (d, old) = at(&s).expect("entry");
        s.reset(real_now() + Duration::from_secs(7200));
        assert_eq!(at(&s).map(|e| e.1), Some(old), "later: entry kept");
        s.reset(real_now() + Duration::from_mins(30));
        let (_, new) = at(&s).expect("entry");
        assert!(!d.contains(old) && d.contains(new), "earlier: re-keyed");
        drop(s);
        assert!(!d.contains(new), "removed on drop");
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
