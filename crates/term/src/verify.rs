//! Properties of the terminal lease (input-and-repl.md §8, invariant 28: the
//! lease never returns from `FATAL`; restore is idempotent). Each `prop_*`
//! is the single source of truth; the harnesses below only choose inputs.

use crate::lease::{CLAIMED, FATAL, FREE, Op, RAW, RESTORING, step};

const OPS: [Op; 6] = [
    Op::Claim,
    Op::Publish,
    Op::BeginRestore,
    Op::EndRestore,
    Op::Fatal,
    Op::Release,
];

/// A restore as `Lease::restore` performs it (the two steps, or nothing).
fn restore(s: u8) -> u8 {
    match step(s, Op::BeginRestore) {
        Some(r) => step(r, Op::EndRestore).unwrap_or(r),
        None => s,
    }
}

/// `FATAL` is absorbing; every transition stays inside the five states.
pub(crate) fn prop_transition(state: u8, op: Op) {
    if let Some(next) = step(state, op) {
        assert!(state <= FATAL, "only real states move");
        assert!(next <= FATAL, "transition leaves the state space");
    }
    if state == FATAL {
        assert_eq!(step(state, op), None, "FATAL is never left");
    }
}

/// Restore is idempotent, never raw afterwards, and a no-op unless raw.
pub(crate) fn prop_restore(state: u8) {
    let once = restore(state);
    assert_eq!(restore(once), once, "restore twice = restore once");
    assert_ne!(once, RAW, "restored means not raw");
    if state != RAW {
        assert_eq!(once, state, "restore outside RAW changes nothing");
    }
}

/// Any sequence of operations from `FREE`: the slots are read
/// (`RESTORING`/`FATAL`) only after a `RAW` that followed their last write
/// (`CLAIMED`), a fatal exit is permanent, and claiming needs `FREE`.
pub(crate) fn prop_sequence(ops: &[Op]) {
    let mut s = FREE;
    // The slots hold what the current session published.
    let mut published = false;
    let mut fatal = false;
    for &op in ops {
        let Some(next) = step(s, op) else {
            continue;
        };
        match op {
            Op::Claim => {
                assert_eq!(s, FREE, "one holder at a time");
                published = false;
            }
            Op::Publish => published = true,
            Op::BeginRestore | Op::Fatal => {
                assert!(published, "slots read before they were written");
            }
            Op::EndRestore | Op::Release => {}
        }
        if next == CLAIMED && s == FREE {
            assert!(!fatal, "nothing after FATAL");
        }
        if matches!(next, RESTORING | FATAL) {
            assert!(
                matches!(s, RAW | RESTORING),
                "readers enter from RAW (or a restore)"
            );
        }
        fatal |= next == FATAL;
        assert!(!fatal || next == FATAL, "FATAL is permanent");
        s = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::Lease;

    #[test]
    fn transitions_exhaustive() {
        for state in 0..=u8::MAX {
            for op in OPS {
                prop_transition(state, op);
            }
            prop_restore(state);
        }
    }

    /// Every sequence of up to 6 operations (Miri: 3).
    #[test]
    fn sequences_exhaustive() {
        let mut ops = Vec::new();
        for len in 0..=if cfg!(miri) { 3 } else { 6u32 } {
            for mut k in 0..6usize.pow(len) {
                ops.clear();
                for _ in 0..len {
                    ops.push(OPS[k % 6]);
                    k /= 6;
                }
                prop_sequence(&ops);
            }
        }
    }

    #[test]
    fn lease_methods() {
        let l = Lease::new();
        assert!(!l.restore(|| panic!("nothing raw")));
        assert_eq!(l.apply(Op::Claim), Some(FREE));
        assert_eq!(l.apply(Op::Claim), None, "busy");
        assert_eq!(l.apply(Op::Publish), Some(CLAIMED));
        let mut n = 0;
        assert!(l.restore(|| n += 1));
        assert!(!l.restore(|| n += 1), "idempotent");
        assert_eq!(n, 1);
        assert_eq!(l.get(), CLAIMED);
        let _ = l.apply(Op::Publish);
        assert!(l.fatal());
        assert!(!l.fatal(), "taken once");
        assert!(!l.restore(|| panic!("FATAL stays")));
        assert_eq!(l.get(), FATAL);
    }

    /// A fatal exit during a restore keeps the lease: the interrupted restore
    /// cannot hand it back.
    #[test]
    fn fatal_during_restore() {
        let l = Lease::new();
        let _ = l.apply(Op::Claim);
        let _ = l.apply(Op::Publish);
        assert!(l.restore(|| assert!(l.fatal())));
        assert_eq!(l.get(), FATAL);
    }

    /// What a session leaves in its slot, whoever restores reads whole: the
    /// lease alone keeps the plain writes and reads apart (Miri: no race).
    #[test]
    fn a_slot_is_read_as_it_was_written() {
        use crate::lease::Slot;
        let (l, slot) = (Lease::new(), Slot::new([0u32; 2]));
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    for _ in 0..50 {
                        l.restore(|| {
                            // SAFETY: `restore` runs this under `RESTORING`.
                            let [a, b] = unsafe { slot.get() };
                            assert_eq!(a, b, "torn");
                        });
                        std::thread::yield_now();
                    }
                });
            }
            let _ = l.apply(Op::Claim);
            for n in 0..50 {
                // SAFETY: this thread holds the lease in `CLAIMED`.
                unsafe { slot.set([n; 2]) };
                let _ = l.apply(Op::Publish);
                while l.get() != CLAIMED {
                    l.restore(|| {});
                    std::thread::yield_now();
                }
            }
        });
    }

    /// Threads restoring concurrently with a session that re-enters raw
    /// mode: every restore runs alone (the slots have one reader at a time).
    #[test]
    fn concurrent_restores_exclusive() {
        use std::sync::atomic::{AtomicU32, Ordering};
        const ROUNDS: usize = if cfg!(miri) { 50 } else { 2000 };
        let l = Lease::new();
        let inside = AtomicU32::new(0);
        let _ = l.apply(Op::Claim);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..ROUNDS {
                        l.restore(|| {
                            assert_eq!(inside.fetch_add(1, Ordering::AcqRel), 0, "one reader");
                            inside.fetch_sub(1, Ordering::AcqRel);
                        });
                    }
                });
            }
            for _ in 0..ROUNDS {
                let _ = l.apply(Op::Publish);
                std::hint::spin_loop();
            }
        });
        let _ = l.restore(|| {});
        l.release();
        assert_eq!(l.get(), FREE);
    }
}

#[cfg(kani)]
#[kani::proof]
fn transition_bounded() {
    let state: u8 = kani::any();
    let op: Op = kani::any();
    prop_transition(state, op);
    prop_restore(state);
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(9)]
fn sequence_bounded() {
    let ops: [Op; 8] = kani::any();
    prop_sequence(&ops);
}

/// The atomic wrapper agrees with `step` (single-threaded under Kani).
#[cfg(kani)]
#[kani::proof]
#[kani::unwind(4)]
fn lease_apply_matches_step() {
    let start: u8 = kani::any();
    kani::assume(start <= FATAL);
    let op: Op = kani::any();
    let l = crate::lease::Lease::new();
    // Drive the lease to `start` through legal steps.
    let path: &[Op] = match start {
        FREE => &[],
        CLAIMED => &[Op::Claim],
        RAW => &[Op::Claim, Op::Publish],
        RESTORING => &[Op::Claim, Op::Publish, Op::BeginRestore],
        _ => &[Op::Claim, Op::Publish, Op::Fatal],
    };
    for &p in path {
        assert!(l.apply(p).is_some());
    }
    assert_eq!(l.get(), start);
    let r = l.apply(op);
    assert_eq!(r.is_some(), step(start, op).is_some());
    assert_eq!(l.get(), step(start, op).unwrap_or(start));
    if start == FATAL {
        assert_eq!(l.get(), FATAL, "never leaves FATAL");
    }
}
