//! L0 replay of saved DST seeds, plus a short sweep and determinism check.

use sim::runner::{self, SCENARIOS};
use sim::scenario::Shrink;

/// Every seed in `tests/regressions/dst-seeds.txt` passes: the `part`th of
/// each eight here (tests run side by side).
fn replay(part: usize) {
    let mut bad = Vec::new();
    for (name, seed) in runner::regressions().into_iter().skip(part).step_by(8) {
        let Some(r) = runner::run(&name, seed, false) else {
            bad.push(format!("{name} {seed}: unknown scenario"));
            continue;
        };
        for f in r.failures {
            bad.push(format!("{name} {seed}: {f}"));
        }
    }
    assert!(bad.is_empty(), "regressions fail:\n{}", bad.join("\n"));
}

macro_rules! replays {
    ($($name:ident $part:literal)+) => {
        $(#[test]
        fn $name() {
            replay($part);
        })+
    };
}

replays! {
    regressions_0 0
    regressions_1 1
    regressions_2 2
    regressions_3 3
    regressions_4 4
    regressions_5 5
    regressions_6 6
    regressions_7 7
}

/// A few seeds of every scenario, each run twice.
#[test]
fn short_sweep_is_green_and_deterministic() {
    let mut bad = Vec::new();
    for name in SCENARIOS {
        for seed in 0..6 {
            let r = runner::run_checked(name, seed).expect("known scenario");
            for f in r.failures {
                bad.push(format!("{name} {seed}: {f}"));
            }
        }
    }
    assert!(bad.is_empty(), "failures:\n{}", bad.join("\n"));
}

/// Any part of a session is a session: whatever is left out, it passes.
#[test]
fn shrunk_sessions_are_valid() {
    let mut bad = Vec::new();
    for seed in 0..48u64 {
        // Any spread of bits will do.
        let mask = (seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) as u32;
        let shrink = Shrink(mask & ((1 << Shrink::BITS) - 1));
        for name in ["app", "search"] {
            let r = runner::run_shrunk(name, seed, shrink, false).expect("known scenario");
            for f in r.failures {
                bad.push(format!("{name} {seed} --shrink {:x}: {f}", shrink.0));
            }
        }
    }
    assert!(bad.is_empty(), "failures:\n{}", bad.join("\n"));
}
