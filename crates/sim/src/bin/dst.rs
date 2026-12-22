//! `dst`: the deterministic simulation seed runner.
//!
//! ```text
//! dst [--scenario NAME]... [--seeds N] [--base B] [--check-determinism]
//! dst --scenario NAME --seed S [--shrink HEX] [--full-trace] [--output]
//! ```
//!
//! A sweep runs every scenario (or the named ones) for seeds `B..B+N`, on
//! up to eight threads (each run stays on one, on virtual time; few runs at
//! once keep memory flat). A failing seed is printed with one-line replay commands
//! (also for the smallest session that still fails the same way: `--shrink`)
//! and appended to `tests/regressions/dst-seeds.txt`, which `cargo test -p
//! sim` replays. `--seed` replays one seed: its session, the server's view,
//! the trace (tail, or all with `--full-trace`), the output writes with
//! `--output`, and a dump of the final screen.

use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use sim::runner::{self, SCENARIOS};
use sim::scenario::Shrink;

#[derive(Debug)]
struct Args {
    scenarios: Vec<String>,
    seeds: u64,
    base: u64,
    seed: Option<u64>,
    shrink: Shrink,
    determinism: bool,
    full_trace: bool,
    output: bool,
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
        let Some(r) = runner::run_shrunk(name, seed, a.shrink, true) else {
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

/// What a sweep keeps of its runs.
#[derive(Default)]
struct Tally {
    steps: u64,
    virtual_time: Duration,
    stale: u64,
    /// Failing seeds, and what they said.
    failed: Vec<(u64, Vec<String>)>,
}

/// Run the seeds of one scenario, as many at a time as there is room for.
fn runs(name: &str, a: &Args) -> Tally {
    let (next, tally) = (AtomicU64::new(0), Mutex::new(Tally::default()));
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2).min(8));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let nth = next.fetch_add(1, Ordering::Relaxed);
                    if nth >= a.seeds {
                        break;
                    }
                    let seed = a.base + nth;
                    let r = if a.determinism {
                        runner::run_checked(name, seed)
                    } else {
                        runner::run(name, seed, false)
                    }
                    .unwrap_or_else(|| unreachable!("checked"));
                    let mut t = tally.lock().unwrap_or_else(PoisonError::into_inner);
                    t.steps += r.steps;
                    t.virtual_time += r.virtual_time;
                    t.stale += u64::from(r.stale);
                    if !r.failures.is_empty() {
                        t.failed.push((seed, r.failures));
                    }
                }
            });
        }
    });
    let mut tally = tally.into_inner().unwrap_or_else(PoisonError::into_inner);
    tally.failed.sort_unstable();
    tally
}

fn sweep(names: &[String], a: &Args) -> ExitCode {
    let mut out = io::stdout().lock();
    let start = Instant::now();
    let mut failed = 0;
    for name in names {
        let began = Instant::now();
        let t = runs(name, a);
        let secs = began.elapsed().as_secs_f64().max(1e-9);
        failed += t.failed.len();
        for (seed, failures) in &t.failed {
            let replay = runner::replay_command(name, *seed);
            let _ = writeln!(out, "FAIL {name} seed {seed}: {}", failures.join(" | "));
            let _ = writeln!(out, "  replay: {replay}");
            if let Some(s) = runner::shrink(name, *seed, &failures[0]) {
                let _ = writeln!(out, "  shrunk: {replay} --shrink {:x}", s.0);
            }
            if let Err(e) = runner::record_regression(name, *seed, &failures[0]) {
                let _ = writeln!(out, "  (could not record the seed: {e})");
            }
        }
        let _ = writeln!(
            out,
            "{name}: {} seeds, {} failed, {} with stale frames, {:.1} seeds/s ({} runs each), {} steps, {:?} virtual",
            a.seeds,
            t.failed.len(),
            t.stale,
            f64::from(u32::try_from(a.seeds).unwrap_or(u32::MAX)) / secs,
            if a.determinism { 2 } else { 1 },
            t.steps,
            t.virtual_time,
        );
    }
    let _ = writeln!(
        out,
        "dst: {} runs, {failed} failed, {:.1}s",
        a.seeds * names.len() as u64,
        start.elapsed().as_secs_f64()
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
