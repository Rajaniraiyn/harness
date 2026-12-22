//! Scenario names, single runs, determinism checks and the regression file.

use std::fmt::Write as _;
use std::path::PathBuf;

use crate::scenario::{Shrink, generate_with};
use crate::suites;
use crate::world::{self, Report, Target};

/// Every scenario, in sweep order.
pub const SCENARIOS: &[&str] = &["app", "search", "mini", "net", "paint"];

/// Run scenario `name` for `seed`; `None` for an unknown name.
pub fn run(name: &str, seed: u64, record: bool) -> Option<Report> {
    run_shrunk(name, seed, Shrink::default(), record)
}

/// [`run`] without what `shrink` leaves out; `None` also for a scenario
/// without sessions, which has nothing to leave out.
pub fn run_shrunk(name: &str, seed: u64, shrink: Shrink, record: bool) -> Option<Report> {
    let session =
        |target, search| world::run_session(target, &generate_with(seed, search, shrink), record);
    Some(match name {
        "app" => session(Target::App, false),
        "search" => session(Target::App, true),
        "mini" => session(Target::Mini, false),
        "net" if shrink == Shrink::default() => suites::net(seed),
        "paint" if shrink == Shrink::default() => suites::paint(seed),
        _ => return None,
    })
}

/// The smallest session of `seed` that still fails the way `failure` reads
/// (up to its first number or quote); `None` if nothing can be left out.
pub fn shrink(name: &str, seed: u64, failure: &str) -> Option<Shrink> {
    fn kind(f: &str) -> &str {
        f.split(|c: char| c.is_ascii_digit() || c == '"')
            .next()
            .unwrap_or(f)
    }
    let min = Shrink::minimize(|s| {
        run_shrunk(name, seed, s, false)
            .is_some_and(|r| r.failures.iter().any(|f| kind(f) == kind(failure)))
    });
    (min != Shrink::default()).then_some(min)
}

/// Run twice and compare: failures of the first run, plus any difference
/// in trace hash, step count, virtual time or transcript.
pub fn run_checked(name: &str, seed: u64) -> Option<Report> {
    let mut a = run(name, seed, false)?;
    let b = run(name, seed, false)?;
    if a.trace_hash != b.trace_hash || a.steps != b.steps {
        a.failures.push(format!(
            "nondeterministic: trace {:016x}/{} vs {:016x}/{}",
            a.trace_hash, a.steps, b.trace_hash, b.steps
        ));
    }
    if a.virtual_time != b.virtual_time {
        a.failures.push(format!(
            "nondeterministic: virtual time {:?} vs {:?}",
            a.virtual_time, b.virtual_time
        ));
    }
    if a.transcript != b.transcript {
        a.failures
            .push("nondeterministic: transcripts differ".into());
    }
    if a.failures.len() != b.failures.len() {
        a.failures.push(format!(
            "nondeterministic: second run failures {:?}",
            b.failures
        ));
    }
    Some(a)
}

/// The regression file (`tests/regressions/dst-seeds.txt` at the workspace root).
pub fn regressions_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/regressions/dst-seeds.txt")
}

/// `(scenario, seed)` pairs listed in the regression file.
pub fn regressions() -> Vec<(String, u64)> {
    let Ok(text) = std::fs::read_to_string(regressions_path()) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let l = l.split('#').next()?.trim();
            let mut it = l.split_whitespace();
            let name = it.next()?.to_owned();
            let seed = it.next()?.parse().ok()?;
            Some((name, seed))
        })
        .collect()
}

/// Add a failing `(scenario, seed)` to the regression file (once).
///
/// # Errors
/// The file could not be written.
pub fn record_regression(name: &str, seed: u64, why: &str) -> std::io::Result<()> {
    if regressions().iter().any(|(n, s)| n == name && *s == seed) {
        return Ok(());
    }
    let path = regressions_path();
    let mut text = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        "# Failing DST seeds, replayed by `cargo test -p sim`: <scenario> <seed>  # first failure\n".to_owned()
    });
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let why: String = why.chars().filter(|c| !c.is_control()).take(160).collect();
    let _ = writeln!(text, "{name} {seed}  # {why}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, text)
}

/// The command that replays one seed.
pub fn replay_command(name: &str, seed: u64) -> String {
    format!("mise run dst --scenario {name} --seed {seed}")
}
