//! The `agent` group: an AI coding agent's real workload (few long-lived TLS requests
//! streaming SSE, long idle gaps, parallel tool GETs, stale pooled connections, a
//! WebSocket now and then) instead of request-rate microbenchmarks. Every system runs
//! the same session (`bench::agent`, `js/agent.mjs`) in a fresh process per run, systems
//! shuffled per run; CPU / context switches / memory / handles / threads come from
//! outside-in snapshots ([`crate::procinfo`]) at the child's `mark` / `sample` lines.
//! Writes `AGENT_RESULTS.md` (or `BENCH_AGENT_OUT`).
//!
//! Env: `BENCH_RUNS` (5) sessions per system, `BENCH_SOAK_RUNS` (2), `BENCH_SOAK_TURNS`
//! (1000), `BENCH_AGENT_IDLE_SECS` (20), `BENCH_AGENT_ONLY=a,b` (system labels),
//! `BENCH_AGENT_SKIP_SOAK=1`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::procinfo::{Snap, snap};

/// One column: binary (or `bun` / `node`) + flavor.
struct Sys {
    label: &'static str,
    bin: &'static str,
    flavor: &'static str,
    note: &'static str,
}

const fn sys(
    label: &'static str,
    bin: &'static str,
    flavor: &'static str,
    note: &'static str,
) -> Sys {
    Sys {
        label,
        bin,
        flavor,
        note,
    }
}

fn systems() -> Vec<Sys> {
    let mut v = vec![sys(
        "net",
        "bench-net",
        "",
        "WinHTTP (default build: no `winsock-transport`), opt-level 3",
    )];
    if cfg!(windows) {
        v.extend([
            sys(
                "net-winsock",
                "bench-net-winsock",
                "",
                "`winsock-transport` build (own h1/h2/ws over Winsock + SChannel), opt-level 3",
            ),
            sys(
                "net-s",
                "bench-net-s-winhttp",
                "",
                "WinHTTP, net at opt-level \"s\"",
            ),
            sys(
                "net-z",
                "bench-net-z-winhttp",
                "",
                "WinHTTP, net at opt-level \"z\"",
            ),
            sys(
                "net-s-winsock",
                "bench-net-s-winsock",
                "",
                "Winsock, net at opt-level \"s\"",
            ),
            sys(
                "net-z-winsock",
                "bench-net-z-winsock",
                "",
                "Winsock, net at opt-level \"z\"",
            ),
        ]);
    }
    v.extend([
        sys(
            "reqwest",
            "bench-reqwest",
            "",
            "hyper + rustls (aws-lc-rs) on tokio multi-thread",
        ),
        sys(
            "reqwest-native",
            "bench-reqwest-native",
            "",
            "hyper + native-tls (SChannel) on tokio",
        ),
        sys(
            "hyper",
            "bench-hyper",
            "",
            "hyper-util pooled client + hyper-rustls on tokio",
        ),
        sys(
            "ureq",
            "bench-ureq",
            "",
            "blocking, rustls; a thread per call",
        ),
        sys(
            "bun",
            "bun",
            "",
            "Bun fetch + WebSocket (Zig HTTP, BoringSSL)",
        ),
        sys(
            "node",
            "node",
            "",
            "Node fetch + WebSocket (undici, OpenSSL)",
        ),
    ]);
    v
}

/// `netvar/` builds: (suffix, net opt-level, `winsock-transport`). Copied next to the
/// driver as `bench-net-<suffix>` (and `bench-net-proto-<suffix>`).
const VARIANTS: &[(&str, &str, bool)] = &[
    ("winsock", "3", true),
    ("winhttp", "3", false),
    ("s-winsock", "s", true),
    ("s-winhttp", "s", false),
    ("z-winsock", "z", true),
    ("z-winhttp", "z", false),
];

/// Build the `netvar/` variants (parallel, own target dir each) next to the driver.
pub(crate) fn build_variants(dir: &Path) {
    // The toolchain's own cargo (`rustup which cargo`): a `cargo` wrapper on PATH may
    // pin the target / build dir, and the variants need one each.
    let cargo = Command::new("rustup")
        .args(["which", "cargo"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .filter(|p| p.is_file())
        .map_or_else(
            || std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
            PathBuf::into_os_string,
        );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("netvar");
    // One resolution first: parallel builds would race to write Cargo.lock.
    let _ = Command::new(&cargo)
        .args(["fetch", "--quiet"])
        .current_dir(&root)
        .status();
    std::thread::scope(|s| {
        for &(suffix, opt, winsock) in VARIANTS {
            let (cargo, root) = (&cargo, &root);
            s.spawn(move || {
                let target = root.join("target").join(suffix);
                let mut c = Command::new(cargo);
                c.args(["build", "--quiet", "--release", "--target-dir"])
                    .arg(&target)
                    .arg("--config")
                    .arg(format!(
                        "profile.release.package.net.opt-level={}",
                        opt_value(opt)
                    ))
                    .current_dir(root);
                if winsock {
                    c.args(["--features", "winsock"]);
                }
                let ok = c.status().is_ok_and(|s| s.success())
                    && ["bench-net", "bench-net-proto"].iter().all(|b| {
                        std::fs::copy(
                            crate::exe(&target.join("release"), b),
                            crate::exe(dir, &format!("{b}-{suffix}")),
                        )
                        .is_ok()
                    });
                if !ok {
                    eprintln!("netvar {suffix} build failed: its columns will fail");
                }
            });
        }
    });
}

fn opt_value(opt: &str) -> String {
    if opt.chars().all(|c| c.is_ascii_digit()) {
        opt.to_owned()
    } else {
        format!("\"{opt}\"")
    }
}

/// A JS runtime's real executable on `PATH` (skipping version-manager shims, whose
/// process would be the one measured).
fn js_exe(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|p| !p.to_string_lossy().to_ascii_lowercase().contains("shims"))
        .map(|p| crate::exe(&p, name))
        .find(|p| p.is_file())
}

fn command(dir: &Path, s: &Sys) -> Option<Command> {
    let bin = match s.bin {
        "bun" | "node" => js_exe(s.bin)?,
        b => crate::exe(dir, b),
    };
    let mut c = Command::new(bin);
    if matches!(s.bin, "bun" | "node") {
        c.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("js/agent.mjs"));
        c.env("NODE_TLS_REJECT_UNAUTHORIZED", "0")
            .env("NODE_NO_WARNINGS", "1");
    }
    Some(c)
}

/// What one child run produced.
struct Outcome {
    metrics: Vec<(String, f64)>,
    snaps: Vec<(String, Snap)>,
    spawn_epoch_us: f64,
    stale_closed: Vec<usize>,
}

fn epoch_us() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_micros() as f64)
}

/// Run one child, snapshotting it at each `mark` / `sample` line.
fn run_child(
    dir: &Path,
    s: &Sys,
    scenario: &str,
    base: &str,
    cap: Duration,
) -> Result<Outcome, String> {
    let mut cmd = command(dir, s).ok_or_else(|| format!("{} not found", s.bin))?;
    cmd.args([scenario, base, s.flavor])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let spawn_epoch_us = epoch_us();
    let mut child = cmd.spawn().map_err(|e| format!("spawn {}: {e}", s.bin))?;
    let pid = child.id();
    let stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let err = std::thread::spawn(move || {
        let mut e = String::new();
        let _ = stderr.read_to_string(&mut e);
        e
    });
    let child = Arc::new(Mutex::new(child));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog = {
        let (child, done) = (Arc::clone(&child), Arc::clone(&done));
        std::thread::spawn(move || {
            let t = Instant::now();
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                if t.elapsed() > cap {
                    let _ = child.lock().expect("child").kill();
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        })
    };
    let mut out = Outcome {
        metrics: Vec::new(),
        snaps: Vec::new(),
        spawn_epoch_us,
        stale_closed: Vec::new(),
    };
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Some((k, v)) = line.split_once(' ') else {
            continue;
        };
        match k {
            "mark" | "sample" => {
                if let Some(sn) = snap(pid) {
                    out.snaps.push((v.to_owned(), sn));
                }
                if v == "stale" {
                    out.stale_closed.push(crate::agent_server::close_idle());
                }
            }
            _ => {
                if let Ok(x) = v.trim().parse() {
                    out.metrics.push((k.to_owned(), x));
                }
            }
        }
    }
    let status = child
        .lock()
        .expect("child")
        .wait()
        .map_err(|e| e.to_string())?;
    done.store(true, std::sync::atomic::Ordering::Release);
    let killed = watchdog.join().unwrap_or(false);
    let err = err.join().unwrap_or_default();
    if killed {
        return Err(format!("timed out after {cap:?}: {}", err.trim()));
    }
    if status.code() == Some(crate::UNSUPPORTED) {
        return Err("unsupported".into());
    }
    if !status.success() {
        return Err(format!("{status}: {}", err.trim()));
    }
    if !err.trim().is_empty() {
        eprintln!("  stderr: {}", err.trim());
    }
    Ok(out)
}

/// `(row, metric) → values` for one system.
type Rows = BTreeMap<(&'static str, &'static str), Vec<f64>>;

fn push(rows: &mut Rows, row: &'static str, metric: &'static str, v: f64) {
    if v.is_finite() {
        rows.entry((row, metric)).or_default().push(v);
    }
}

/// Session rows from one `agent` run.
fn session_rows(o: &Outcome, rows: &mut Rows) {
    let m = |k: &str| o.metrics.iter().find(|(n, _)| n == k).map(|x| x.1);
    let sn = |k: &str| o.snaps.iter().find(|(n, _)| n == k).map(|x| x.1.clone());
    let between = |a: &str, b: &str| Some((sn(a)?, sn(b)?));
    if let Some(e) = m("cold_epoch_us") {
        push(rows, "agent_cold", "cold_ms", (e - o.spawn_epoch_us) / 1e3);
    }
    if let Some(v) = m("cold_main_ms") {
        push(rows, "agent_cold", "main_ms", v);
    }
    if let Some(f) = sn("first") {
        push(rows, "agent_cold", "cpu_ms", f.cpu_ms);
    }
    if let Some(c) = sn("cold") {
        push(rows, "agent_cold", "private_kb", c.private_kb);
        push(rows, "agent_cold", "ws_kb", c.ws_kb);
        push(rows, "agent_cold", "threads", c.threads);
    }
    for (row, p) in [
        ("agent_turn", "turn"),
        ("agent_mixed", "mixed"),
        ("agent_stale", "stale"),
    ] {
        for (metric, suffix) in [
            ("added_ms", "_added_ms"),
            ("lag_p50_us", "_lag_p50_us"),
            ("lag_p99_us", "_lag_p99_us"),
            ("lag_max_us", "_lag_max_us"),
            ("jit_p50_us", "_jit_p50_us"),
            ("jit_p99_us", "_jit_p99_us"),
        ] {
            if let Some(v) = m(&format!("{p}{suffix}")) {
                push(rows, row, metric, v);
            }
        }
    }
    if let Some((a, b)) = between("turn_start", "turn_end") {
        push(rows, "agent_turn", "cpu_ms", b.cpu_ms - a.cpu_ms);
        push(rows, "agent_turn", "mcycles", (b.cycles - a.cycles) / 1e6);
        push(rows, "agent_turn", "cswitch", a.cswitch_to(&b));
    }
    if let Some(v) = m("warm_added_ms") {
        push(rows, "agent_warm", "added_ms", v);
    }
    if let Some((a, b)) = between("warm_start", "warm_end") {
        push(
            rows,
            "agent_warm",
            "cpu_ms_turn",
            (b.cpu_ms - a.cpu_ms) / 2.0,
        );
        push(
            rows,
            "agent_warm",
            "mcycles_turn",
            (b.cycles - a.cycles) / 2e6,
        );
        push(rows, "agent_warm", "cswitch_turn", a.cswitch_to(&b) / 2.0);
    }
    if let Some((a, b)) = between("idle_start", "idle_end") {
        let secs = (b.at - a.at).as_secs_f64();
        push(rows, "agent_idle", "cpu_ms", b.cpu_ms - a.cpu_ms);
        push(rows, "agent_idle", "mcycles", (b.cycles - a.cycles) / 1e6);
        push(rows, "agent_idle", "wakeups_s", a.cswitch_to(&b) / secs);
        push(rows, "agent_idle", "threads", b.threads);
        push(rows, "agent_idle", "handles", b.handles);
        push(rows, "agent_idle", "ws_kb", b.ws_kb);
        push(rows, "agent_idle", "private_ws_kb", b.private_ws_kb);
        push(rows, "agent_idle", "private_kb", b.private_kb);
    }
    if let Some((a, b)) = between("mixed_start", "mixed_end") {
        push(rows, "agent_mixed", "cpu_ms", b.cpu_ms - a.cpu_ms);
    }
    for (k, metric) in [
        ("tool_p50_ms", "tool_p50_ms"),
        ("tool_max_ms", "tool_max_ms"),
    ] {
        if let Some(v) = m(k) {
            push(rows, "agent_mixed", metric, v);
        }
    }
    if let Some(v) = m("stale_ok") {
        push(rows, "agent_stale", "ok", v);
    }
    if let Some(v) = m("stale_retry_added_ms") {
        push(rows, "agent_stale", "retry_added_ms", v);
    }
    if let Some(&n) = o.stale_closed.first() {
        push(rows, "agent_stale", "conns_closed", n as f64);
    }
    if let Some(e) = sn("end") {
        push(rows, "agent_mem", "peak_ws_kb", e.peak_ws_kb);
        push(rows, "agent_mem", "end_private_kb", e.private_kb);
        push(rows, "agent_mem", "end_threads", e.threads);
        push(rows, "agent_mem", "end_handles", e.handles);
    }
    let peak_threads = o.snaps.iter().map(|s| s.1.threads).fold(0.0, f64::max);
    push(rows, "agent_mem", "max_threads", peak_threads);
}

/// Least-squares slope of `ys` over `xs`.
fn slope(xs: &[f64], ys: &[f64]) -> f64 {
    let n = xs.len() as f64;
    let (mx, my) = (xs.iter().sum::<f64>() / n, ys.iter().sum::<f64>() / n);
    let (mut num, mut den) = (0.0, 0.0);
    for (x, y) in xs.iter().zip(ys) {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    if den == 0.0 { 0.0 } else { num / den }
}

/// Soak rows: growth after a 100-turn warm-up.
fn soak_rows(o: &Outcome, rows: &mut Rows) {
    let m = |k: &str| o.metrics.iter().find(|(n, _)| n == k).map(|x| x.1);
    let pts: Vec<(f64, Snap)> = o
        .snaps
        .iter()
        .filter_map(|(n, s)| Some((n.strip_prefix("soak_")?.parse().ok()?, s.clone())))
        .collect();
    let warm: Vec<&(f64, Snap)> = pts.iter().filter(|(t, _)| *t >= 100.0).collect();
    if warm.len() >= 3 {
        let xs: Vec<f64> = warm.iter().map(|p| p.0).collect();
        let series = |f: fn(&Snap) -> f64| warm.iter().map(|p| f(&p.1)).collect::<Vec<_>>();
        let private = series(|s| s.private_kb * 1024.0);
        push(rows, "agent_soak", "private_b_turn", slope(&xs, &private));
        push(
            rows,
            "agent_soak",
            "ws_b_turn",
            slope(&xs, &series(|s| s.ws_kb * 1024.0)),
        );
        push(
            rows,
            "agent_soak",
            "handles_100turns",
            100.0 * slope(&xs, &series(|s| s.handles)),
        );
        let (first, last) = (&warm[0].1, &warm[warm.len() - 1].1);
        push(
            rows,
            "agent_soak",
            "private_growth_kb",
            last.private_kb - first.private_kb,
        );
        push(
            rows,
            "agent_soak",
            "handle_growth",
            last.handles - first.handles,
        );
        push(
            rows,
            "agent_soak",
            "thread_growth",
            last.threads - first.threads,
        );
        push(rows, "agent_soak", "end_private_kb", last.private_kb);
        // Share of sample intervals where private bytes rose (1.0 = monotonic growth).
        let ups = private.windows(2).filter(|w| w[1] > w[0]).count();
        push(
            rows,
            "agent_soak",
            "rising_frac",
            ups as f64 / (private.len() - 1) as f64,
        );
        if let (Some(s0), Some(t)) = (pts.first(), m("soak_wall_s")) {
            let turns = warm[warm.len() - 1].0;
            push(
                rows,
                "agent_soak",
                "cpu_ms_turn",
                (last.cpu_ms - s0.1.cpu_ms) / turns,
            );
            push(rows, "agent_soak", "wall_s", t);
        }
    }
    for (k, metric) in [("soak_fail", "failures"), ("soak_ws", "ws_cycles")] {
        if let Some(v) = m(k) {
            push(rows, "agent_soak", metric, v);
        }
    }
}

/// xorshift64* shuffle (seeded per run from the clock).
fn shuffle<T>(v: &mut [T], seed: &mut u64) {
    for i in (1..v.len()).rev() {
        *seed ^= *seed >> 12;
        *seed ^= *seed << 25;
        *seed ^= *seed >> 27;
        let j = (seed.wrapping_mul(0x2545_F491_4F6C_DD1D) % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

fn median_range(v: &[f64]) -> (f64, f64, f64) {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    (s[s.len() / 2], s[0], s[s.len() - 1])
}

fn f(v: f64) -> String {
    if v.abs() >= 100.0 {
        format!("{v:.0}")
    } else if v.abs() >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

/// Run the group; returns the markdown.
pub(crate) fn run(dir: &Path, runs: usize) -> String {
    let base = crate::agent_server::start();
    let only: Vec<String> = std::env::var("BENCH_AGENT_ONLY")
        .unwrap_or_default()
        .split(',')
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect();
    let mut all = systems();
    all.retain(|s| only.is_empty() || only.iter().any(|o| o == s.label));
    let soak_runs = crate::env_num("BENCH_SOAK_RUNS", 2);
    let skip_soak = std::env::var("BENCH_AGENT_SKIP_SOAK").is_ok_and(|v| v == "1");
    let mut seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos() as u64 | 1);
    let mut rows: Vec<Rows> = all.iter().map(|_| Rows::new()).collect();
    let mut failures: Vec<String> = Vec::new();
    let t_all = Instant::now();
    let mut plan: Vec<(&str, usize)> = vec![("agent", runs)];
    if !skip_soak {
        plan.push(("agent_soak", soak_runs));
    }
    for (scenario, n) in plan {
        for r in 0..n {
            let mut order: Vec<usize> = (0..all.len()).collect();
            shuffle(&mut order, &mut seed);
            for i in order {
                let s = &all[i];
                eprintln!(
                    "[{:.1} min] {} {scenario} run {}",
                    t_all.elapsed().as_secs_f64() / 60.0,
                    s.label,
                    r + 1
                );
                match run_child(dir, s, scenario, &base, Duration::from_secs(400)) {
                    Ok(o) => {
                        let mut one = Rows::new();
                        if scenario == "agent" {
                            session_rows(&o, &mut one);
                        } else {
                            soak_rows(&o, &mut one);
                        }
                        for ((row, metric), vs) in one {
                            for v in vs {
                                crate::raw(scenario, row, s.label, r, metric, v);
                                push(&mut rows[i], row, metric, v);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("  FAILED: {e}");
                        failures.push(format!("{} {scenario} run {}: {e}", s.label, r + 1));
                    }
                }
            }
        }
    }
    let mut md = String::new();
    let _ = writeln!(
        md,
        "Total agent-group time: {:.1} min; {runs} session runs, {} soak runs per system ({} turns).\n",
        t_all.elapsed().as_secs_f64() / 60.0,
        if skip_soak { 0 } else { soak_runs },
        bench::agent::soak_turns()
    );
    headline(&mut md, dir, &all, &rows);
    for row in [
        "agent_cold",
        "agent_turn",
        "agent_warm",
        "agent_idle",
        "agent_mixed",
        "agent_stale",
        "agent_mem",
        "agent_soak",
    ] {
        detail(&mut md, row, &all, &rows);
    }
    sizes(&mut md, dir);
    md.push_str("\n## systems\n\n");
    for s in &all {
        let _ = writeln!(md, "- `{}`: {}", s.label, s.note);
    }
    if !failures.is_empty() {
        md.push_str("\n## failed runs\n\n");
        for e in &failures {
            let _ = writeln!(md, "- {e}");
        }
    }
    md
}

fn med(rows: &Rows, row: &str, metric: &str) -> Option<f64> {
    rows.iter()
        .find(|((r, m), _)| *r == row && *m == metric)
        .map(|(_, v)| median_range(v).0)
}

fn headline(md: &mut String, dir: &Path, all: &[Sys], rows: &[Rows]) {
    const COLS: &[(&str, &str, &str)] = &[
        ("agent_cold", "cold_ms", "cold ms"),
        ("agent_warm", "added_ms", "warm +ms"),
        ("agent_warm", "mcycles_turn", "warm Mcycles/turn"),
        ("agent_idle", "mcycles", "idle Mcycles/20 s"),
        ("agent_idle", "wakeups_s", "idle wakeups/s"),
        ("agent_idle", "threads", "idle threads"),
        ("agent_idle", "private_kb", "idle private KB"),
        ("agent_idle", "ws_kb", "idle WS KB"),
        ("agent_mem", "peak_ws_kb", "peak WS KB"),
        ("agent_soak", "private_b_turn", "soak B/turn"),
        ("agent_soak", "handles_100turns", "soak handles/100 turns"),
        ("agent_stale", "ok", "stale ok"),
    ];
    md.push_str("## headline (medians)\n\n| system | size KB |");
    for c in COLS {
        let _ = write!(md, " {} |", c.2);
    }
    md.push_str("\n|---|---:|");
    md.push_str(&"---:|".repeat(COLS.len()));
    md.push('\n');
    for (s, r) in all.iter().zip(rows) {
        let size = image(dir, s.bin)
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or("–".to_owned(), |m| (m.len() / 1024).to_string());
        let _ = write!(md, "| {} | {size} |", s.label);
        for c in COLS {
            let _ = write!(md, " {} |", med(r, c.0, c.1).map_or("–".into(), f));
        }
        md.push('\n');
    }
}

fn detail(md: &mut String, row: &'static str, all: &[Sys], rows: &[Rows]) {
    let metrics: std::collections::BTreeSet<&'static str> = rows
        .iter()
        .flat_map(|r| r.keys().filter(|(rr, _)| *rr == row).map(|(_, m)| *m))
        .collect();
    if metrics.is_empty() {
        return;
    }
    let _ = write!(md, "\n### {row} (median [min–max])\n\n| system |");
    for m in &metrics {
        let _ = write!(md, " {m} |");
    }
    md.push_str("\n|---|");
    md.push_str(&"---:|".repeat(metrics.len()));
    md.push('\n');
    for (s, r) in all.iter().zip(rows) {
        let _ = write!(md, "| {} |", s.label);
        for m in &metrics {
            let cell = r.get(&(row, *m)).map_or("–".into(), |v| {
                let (mid, lo, hi) = median_range(v);
                if v.len() == 1 || lo.total_cmp(&hi).is_eq() {
                    f(mid)
                } else {
                    format!("{} [{}–{}]", f(mid), f(lo), f(hi))
                }
            });
            let _ = write!(md, " {cell} |");
        }
        md.push('\n');
    }
}

fn image(dir: &Path, bin: &str) -> Option<PathBuf> {
    match bin {
        "bun" | "node" => js_exe(bin),
        b => Some(crate::exe(dir, b)),
    }
}

fn sizes(md: &mut String, dir: &Path) {
    md.push_str(
        "\n### binary size of the net build variants (`netvar/`: bench-net alone, rt + net)\n\n| build | net opt-level | winsock-transport | size KB |\n|---|---|---|---:|\n",
    );
    for &(suffix, opt, ws) in VARIANTS {
        let size = std::fs::metadata(crate::exe(dir, &format!("bench-net-{suffix}")))
            .map_or("–".to_owned(), |m| (m.len() / 1024).to_string());
        let _ = writeln!(
            md,
            "| bench-net-{suffix} | {opt} | {} | {size} |",
            if ws { "on" } else { "off" }
        );
    }
}
