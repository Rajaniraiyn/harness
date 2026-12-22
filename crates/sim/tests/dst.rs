//! L0 replay of saved DST seeds, plus a short sweep and determinism check.

use sim::runner::{self, SCENARIOS};

/// Every seed in `tests/regressions/dst-seeds.txt` passes.
#[test]
fn regressions_replay() {
    let mut bad = Vec::new();
    for (name, seed) in runner::regressions() {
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
