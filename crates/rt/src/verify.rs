//! Properties of the pure parts (docs/VERIFICATION.md): the task state
//! word, the lane's consumer counts, batch sizes and the alarm window. Each
//! `prop_*` is the single source of truth; the harnesses choose inputs.
//! What several threads do to them is loom's and the exhaustive lane
//! model's job.

use std::time::Duration;

use qos::Qos;

use crate::queue::lane::Claim;
use crate::queue::{BATCH, Crew, fair_share};
use crate::task::state::{
    ABORT, COMPLETE, IDLE, JOIN, NOTIFIED, RUNNING, SCHEDULED, claim, claim_cancel, complete,
    pending, phase, wake,
};
use crate::time::{PRECISE_BELOW, Slack, next_alarm};

/// Number of distinct ops for [`prop_task_step`].
pub(crate) const TASK_OPS: u8 = 7;

/// Apply `op` (0 wake, 1 claim, 2 claim-cancel, 3 pending, 4
/// pending/spent, 5 complete, 6 abort) and check the phase invariants.
/// Returns the next state (`s` if the op is not allowed in this phase).
pub(crate) fn prop_task_step(s: u32, op: u8) -> u32 {
    let owned = matches!(phase(s), RUNNING | NOTIFIED);
    let next = match op {
        0 => {
            let n = wake(s);
            assert_eq!(n.is_none(), phase(s) == COMPLETE, "wake writes iff live");
            let n = n.unwrap_or(s);
            let want = match phase(s) {
                IDLE => SCHEDULED,
                RUNNING => NOTIFIED,
                p => p,
            };
            assert_eq!(phase(n), want, "wake transition");
            n
        }
        1 | 2 => {
            let n = if op == 1 { claim(s) } else { claim_cancel(s) };
            if let Some(n) = n {
                assert_eq!(phase(n), RUNNING, "claim yields RUNNING");
                assert!(!owned, "never claim an owned task");
            }
            n.unwrap_or(s)
        }
        3 | 4 if owned => {
            let n = pending(s, if op == 3 { RUNNING } else { SCHEDULED });
            let want = match (phase(s), op) {
                (RUNNING, _) => IDLE,
                (_, 3) => RUNNING,
                _ => SCHEDULED,
            };
            assert_eq!(phase(n), want, "pending transition");
            n
        }
        5 if owned => complete(s),
        6 => s | ABORT,
        _ => s,
    };
    assert_eq!(next & JOIN, s & JOIN, "transitions keep JOIN");
    assert_eq!(next & s & ABORT, s & ABORT, "ABORT is sticky");
    assert!(phase(next) <= COMPLETE, "valid phase");
    if phase(s) == COMPLETE {
        assert_eq!(next & !ABORT, s & !ABORT, "COMPLETE is terminal");
    }
    next
}

/// [`next_alarm`] over `(deadline, leeway)` entries sorted by deadline: a
/// window ending no later than any entry's latest instant, exactly at
/// the earliest one when `budget` covers the entries.
pub(crate) fn prop_next_alarm(entries: &[(u8, u8)], budget: usize) {
    let mut all: Vec<(u16, u16)> = entries
        .iter()
        .map(|&(d, l)| (u16::from(d), u16::from(d) + u16::from(l)))
        .collect();
    all.sort_unstable();
    prop_alarm_window(&all, budget);
}

/// [`prop_next_alarm`] over sorted `(deadline, latest)` pairs.
pub(crate) fn prop_alarm_window(all: &[(u16, u16)], budget: usize) {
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
    if budget >= all.len() {
        assert_eq!(by, want_by, "exact within budget");
    }
}

pub(crate) fn prop_leeway(qos: Qos, delay: Duration) {
    let slack = Slack::of(qos);
    let l = slack.leeway(delay);
    assert!(l <= slack.cap(), "bounded slack");
    assert!(l <= delay / 4, "proportional slack");
    if delay < PRECISE_BELOW {
        assert_eq!(l, Duration::ZERO, "short timers are precise");
    }
    // Higher classes never get more slack than lower ones.
    if let Some(&up) = Qos::ALL.iter().find(|&&c| c > qos) {
        assert!(Slack::of(up).leeway(delay) <= l, "monotone in class");
    }
}

/// A share is never empty, never above [`BATCH`], never more than the
/// backlog (plus the one asked for), and split among consumers.
pub(crate) fn prop_fair_share(len: usize, consumers: usize) {
    let n = fair_share(len, consumers);
    assert!((1..=BATCH).contains(&n), "bounded share");
    assert!(n - 1 <= len, "no more than the backlog");
    if consumers > 1 {
        assert!(n - 1 <= len / 2, "split among consumers");
    }
}

/// Number of distinct ops for [`prop_crew_step`].
pub(crate) const CREW_OPS: u8 = 9;

/// Apply `op`, if some consumer is in the place it starts from, to any
/// valid crew: it stays valid (so no count ever wraps), and a claim is
/// refused only when nobody wants one or the cap is reached.
pub(crate) fn prop_crew_step(mut c: Crew, op: u8, wants: bool, parks: bool, cap: usize) -> Crew {
    assert!(c.valid(), "starts valid");
    let was = c;
    match op {
        0 if c.live() < usize::MAX => match c.claim(wants, parks, cap) {
            Claim::None => {
                assert_eq!(c, was, "counts nothing");
                assert!(
                    !wants || c.live() - c.blocked() >= cap,
                    "work waits at the cap only"
                );
            }
            Claim::Unpark => assert!(wants && parks, "asked for"),
            Claim::Submit => {
                assert!(wants, "asked for");
                assert!(c.live() - c.blocked() <= cap, "within the cap");
            }
        },
        1 if c.submitted() > 0 => c.arrive(),
        2 if c.submitted() > 0 => {
            let stranded = c.unstart();
            assert_eq!(stranded, c.live() == c.blocked(), "nobody left to drain");
        }
        3 if c.draining() > 0 => c.retire(),
        4 if c.draining() > 0 => c.succeed(),
        5 if c.draining() > 0 => c.block(),
        6 if c.blocked() > 0 => c.unblock(),
        7 if c.draining() > 0 => c.park(),
        8 if c.parked() > 0 => {
            c.unpark();
            assert_eq!(
                c.submitted(),
                was.submitted(),
                "submits are not consumed by a wake"
            );
        }
        _ => {}
    }
    assert!(c.valid(), "{was:?} -{op}-> {c:?}");
    c
}

/// Random op sequences from an empty lane.
#[cfg(all(test, not(loom)))]
#[test]
fn crew_sequences() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..if cfg!(miri) { 20 } else { 2_000 } {
        let mut c = Crew::default();
        for _ in 0..64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let op = (x % u64::from(CREW_OPS)) as u8;
            c = prop_crew_step(c, op, x & 256 != 0, x & 512 != 0, 1 + (x >> 60) as usize);
        }
    }
}

/// Any state word, any op: one step of the task machine.
#[cfg(kani)]
#[kani::proof]
fn task_step_total() {
    let s: u32 = kani::any();
    kani::assume(phase(s) <= COMPLETE);
    let op: u8 = kani::any();
    kani::assume(op < TASK_OPS);
    prop_task_step(s, op);
}

/// N wakes queue at most one job: a second wake finds nothing to queue.
#[cfg(kani)]
#[kani::proof]
fn wake_is_idempotent() {
    let s: u32 = kani::any();
    if let Some(once) = wake(s) {
        assert_ne!(phase(once), IDLE, "queued or noted");
        assert_eq!(wake(once), Some(once), "nothing more to do");
    }
}

/// The inductive step for any number of consumers: with the empty crew
/// valid, every reachable crew is. One proof per op keeps each formula small.
#[cfg(kani)]
mod crew_stays_valid {
    use super::{Crew, prop_crew_step};

    macro_rules! ops {
        ($($name:ident = $op:literal),* $(,)?) => {$(
            #[kani::proof]
            fn $name() {
                let c: Crew = kani::any();
                kani::assume(c.valid());
                prop_crew_step(c, $op, kani::any(), kani::any(), kani::any());
            }
        )*};
    }

    ops! {
        claim = 0,
        arrive = 1,
        unstart = 2,
        retire = 3,
        succeed = 4,
        block = 5,
        unblock = 6,
        park = 7,
        unpark = 8,
    }

    #[kani::proof]
    fn empty() {
        assert!(Crew::default().valid());
    }
}

#[cfg(kani)]
#[kani::proof]
fn fair_share_total() {
    // Narrow counts: a 64-bit symbolic division is out of the solver's reach.
    prop_fair_share(kani::any::<u16>().into(), kani::any::<u8>().into());
}

/// Any four sorted sleeps and any scan budget.
#[cfg(kani)]
#[kani::proof]
#[kani::unwind(6)]
fn next_alarm_bounded() {
    let e: [(u8, u8); 4] = kani::any();
    let budget: usize = kani::any();
    let all = e.map(|(d, l)| (u16::from(d), u16::from(d) + u16::from(l)));
    kani::assume(all[0].0 <= all[1].0 && all[1].0 <= all[2].0 && all[2].0 <= all[3].0);
    prop_alarm_window(&all, budget);
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(6)]
fn leeway_total() {
    let i: usize = kani::any();
    kani::assume(i < Qos::ALL.len());
    // Whole milliseconds and a remainder, up to about a minute.
    let ms: u16 = kani::any();
    let ns: u32 = kani::any();
    kani::assume(ns < 1_000_000);
    prop_leeway(
        Qos::ALL[i],
        Duration::from_millis(ms.into()) + Duration::from_nanos(ns.into()),
    );
}
