//! `dst`: the deterministic simulation seed runner.
//!
//! ```text
//! dst [--scenario NAME]... [--seeds N] [--base B] [--check-determinism]
//! dst --scenario NAME --seed S [--shrink HEX] [--full-trace] [--output]
//! ```
//!
//! A sweep runs every scenario (or the named ones) for seeds `B..B+N`,
//! sequentially (each run is single-threaded on virtual time, so memory
//! stays flat). A failing seed is printed with one-line replay commands
//! (also for the smallest session that still fails the same way: `--shrink`)
//! and appended to `tests/regressions/dst-seeds.txt`, which `cargo test -p
//! sim` replays. `--seed` replays one seed: its session, the server's view,
//! the trace (tail, or all with `--full-trace`), the output writes with
//! `--output`, and a dump of the final screen.

use std::io::{self, Write as _};
use std::process::ExitCode;
use std::time::Instant;

use sim::runner::{self, SCENARIOS};
use sim::scenario::Shrink;

#[derive(Debug)]
#[expect(clippy::struct_excessive_bools, reason = "independent flags")]
struct Args {
    scenarios: Vec<String>,
    seeds: u64,
    base: u64,
    seed: Option<u64>,
    shrink: Shrink,
    determinism: bool,
    full_trace: bool,
    output: bool,
    no_record: bool,
}

fn args() -> Result<Args, lexopt::Error> {
    use lexopt::prelude::*;
    let mut a = Args {
        scenarios: Vec::new(),
        seeds: 100,
        base: 0,
        seed: None,
        shrink: Shrink::default(),
        determinism: false,
        full_trace: false,
        output: false,
        no_record: false,
    };
    let mut p = lexopt::Parser::from_env();
    while let Some(arg) = p.next()? {
        match arg {
            Long("seeds") | Short('n') => a.seeds = p.value()?.parse()?,
            Long("base") => a.base = p.value()?.parse()?,
            Long("seed") | Short('s') => a.seed = Some(p.value()?.parse()?),
            Long("shrink") => {
                a.shrink = Shrink(p.value()?.parse_with(|h| u32::from_str_radix(h, 16))?);
            }
            Long("scenario") => a.scenarios.push(p.value()?.string()?),
            Long("check-determinism") => a.determinism = true,
            Long("full-trace") => a.full_trace = true,
            Long("output") => a.output = true,
            Long("no-record") => a.no_record = true,
            Long("help") | Short('h') => {
                let _ = writeln!(
                    io::stdout(),
                    "dst [--scenario {}]... [--seeds N] [--base B] [--check-determinism]\n\
                     dst --scenario NAME --seed S [--shrink HEX] [--full-trace] [--output]",
                    SCENARIOS.join("|")
                );
                std::process::exit(0);
            }
            _ => return Err(arg.unexpected()),
        }
    }
    Ok(a)
}

fn main() -> ExitCode {
    let a = match args() {
        Ok(a) => a,
        Err(e) => {
            let _ = writeln!(io::stderr(), "dst: {e}");
            return ExitCode::from(2);
        }
    };
    let names: Vec<String> = if a.scenarios.is_empty() {
        SCENARIOS.iter().map(|s| (*s).to_owned()).collect()
    } else {
        a.scenarios.clone()
    };
    for n in &names {
        if !SCENARIOS.contains(&n.as_str()) {
            let _ = writeln!(
                io::stderr(),
                "dst: unknown scenario {n:?} (have {})",
                SCENARIOS.join(", ")
            );
            return ExitCode::from(2);
        }
    }
    // Panics inside a run are reported by the oracles; keep stderr short.
    let quiet = a.seed.is_none();
    if quiet {
        std::panic::set_hook(Box::new(|_| {}));
    }
    match a.seed {
        Some(seed) => replay(&names, seed, &a),
        None => sweep(&names, &a),
    }
}

fn replay(names: &[String], seed: u64, a: &Args) -> ExitCode {
    let mut out = io::stdout().lock();
    let mut ok = true;
    for name in names {
        let Some(r) = runner::run_shrunk(name, seed, a.shrink, !a.no_record) else {
            let _ = writeln!(io::stderr(), "dst: {name} has no session to --shrink");
            return ExitCode::from(2);
        };
        let _ = writeln!(out, "═══ {name} seed {seed} ═══");
        if !r.session.is_empty() {
            let _ = writeln!(out, "{}", r.session);
        }
        if !r.exchanges.is_empty() {
            let _ = writeln!(out, "── exchanges ──\n{}", r.exchanges);
        }
        let _ = writeln!(
            out,
            "── trace: {} steps, hash {:016x}, virtual {:?} ──",
            r.steps, r.trace_hash, r.virtual_time
        );
        let skip = if a.full_trace {
            0
        } else {
            r.trace.len().saturating_sub(200)
        };
        if skip > 0 {
            let _ = writeln!(out, "… {skip} earlier events (--full-trace) …");
        }
        for e in &r.trace[skip..] {
            let _ = writeln!(
                out,
                "{:>12?} #{:<4} {:?}",
                e.time.since_origin(),
                e.task,
                e.event
            );
        }
        if a.output {
            let _ = writeln!(out, "── output ──");
            for w in &r.output {
                let _ = writeln!(out, "{w}");
            }
        }
        if !r.dump.is_empty() {
            let _ = writeln!(out, "{}", r.dump);
        }
        if r.failures.is_empty() {
            let _ = writeln!(out, "PASS {name} seed {seed}");
        } else {
            ok = false;
            for f in &r.failures {
                let _ = writeln!(out, "FAIL {name} seed {seed}: {f}");
            }
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn sweep(names: &[String], a: &Args) -> ExitCode {
    let mut out = io::stdout().lock();
    let start = Instant::now();
    let mut runs = 0u64;
    let mut failed = 0u64;
    for name in names {
        let t0 = Instant::now();
        let mut steps = 0u64;
        let mut vt = std::time::Duration::ZERO;
        let mut name_failed = 0;
        let mut stale = 0u64;
        for seed in a.base..a.base + a.seeds {
            let r = if a.determinism {
                runner::run_checked(name, seed)
            } else {
                runner::run(name, seed, false)
            }
            .unwrap_or_else(|| unreachable!("checked"));
            runs += 1;
            steps += r.steps;
            vt += r.virtual_time;
            stale += u64::from(r.stale);
            if !r.failures.is_empty() {
                failed += 1;
                name_failed += 1;
                let _ = writeln!(out, "FAIL {name} seed {seed}: {}", r.failures.join(" | "));
                let _ = writeln!(out, "  replay: {}", runner::replay_command(name, seed));
                if let Some(s) = runner::shrink(name, seed, &r.failures[0]) {
                    let replay = runner::replay_command(name, seed);
                    let _ = writeln!(out, "  shrunk: {replay} --shrink {:x}", s.0);
                }
                if let Err(e) = runner::record_regression(name, seed, &r.failures[0]) {
                    let _ = writeln!(out, "  (could not record the seed: {e})");
                }
            }
        }
        let secs = t0.elapsed().as_secs_f64().max(1e-9);
        let per = if a.determinism { 2 } else { 1 };
        let _ = writeln!(
            out,
            "{name}: {} seeds, {name_failed} failed, {stale} with stale frames, {:.1} seeds/s ({} runs each), {steps} steps, {vt:?} virtual",
            a.seeds,
            f64::from(u32::try_from(a.seeds).unwrap_or(u32::MAX)) / secs,
            per,
        );
    }
    let _ = writeln!(
        out,
        "dst: {runs} runs, {failed} failed, {:.1}s",
        start.elapsed().as_secs_f64()
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
