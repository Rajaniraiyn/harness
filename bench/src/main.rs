//! Driver: hosts the local HTTP + HTTPS server, builds `reqwest-native/`, runs every
//! (system, scenario) in a fresh process `BENCH_RUNS` times (interleaved), and prints /
//! writes the median table.
//!
//! Env: `BENCH_RUNS` (5), `BENCH_SCALE` (1.0), `BENCH_IDLE_SECS` (10),
//! `BENCH_INTERNET=1` adds a real-internet TTFB against `https://example.com`,
//! `BENCH_ONLY=a,b,...` keeps what any token names: whole groups (`rt`, `net`, `startup`),
//! scenarios (`tls_seq`) and / or systems (`winhttp-raw`); a trailing `*` matches a prefix.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "driver CLI output"
)]

mod server;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// One column: a binary plus an optional flavor argument.
struct System {
    label: &'static str,
    bin: &'static str,
    flavor: &'static str,
}

const fn sys(label: &'static str, bin: &'static str, flavor: &'static str) -> System {
    System { label, bin, flavor }
}

struct Group {
    name: &'static str,
    systems: Vec<System>,
    /// (scenario, systems that skip it, runs override).
    scenarios: Vec<(&'static str, &'static [&'static str], Option<usize>)>,
}

/// `metric → per-run values` for one (system, scenario).
type Samples = BTreeMap<String, Vec<f64>>;

/// Baselines with no WebSocket client (`ws` rows are ours only).
const NO_WS: &[&str] = &["reqwest", "reqwest-native", "ureq", "winhttp-raw"];

fn main() {
    let runs = env_num("BENCH_RUNS", 5);
    let only: Vec<String> = std::env::var("BENCH_ONLY")
        .unwrap_or_default()
        .split(',')
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect();
    // Group names select groups only, so `net` keeps every net system.
    let group = |name: &str| only.iter().any(|t| t == name);
    let hit = |name: &str| {
        only.iter()
            .filter(|t| !["rt", "net", "startup"].contains(&t.as_str()))
            .any(|t| {
                t.strip_suffix('*')
                    .map_or(t == name, |p| name.starts_with(p))
            })
    };
    let dir = std::env::current_exe()
        .expect("current exe")
        .parent()
        .expect("exe dir")
        .to_path_buf();
    build_reqwest_native(&dir);
    let (base, tls_base) = server::start();
    let groups = groups(runs);

    let mut md = header(runs);
    for mut g in groups {
        // Tokens naming this group's scenarios / systems narrow it; a group nothing names is skipped.
        let names_scenario = g.scenarios.iter().any(|s| hit(s.0));
        let names_system = g.systems.iter().any(|s| hit(s.label));
        if !only.is_empty() && !group(g.name) && !names_scenario && !names_system {
            continue;
        }
        g.scenarios.retain(|s| !names_scenario || hit(s.0));
        g.systems.retain(|s| !names_system || hit(s.label));
        let _ = writeln!(md, "\n## {}\n", g.name);
        table_head(&mut md, &g.systems);
        for &(scenario, skip, runs_override) in &g.scenarios {
            let arg = |s: &System| match (g.name, scenario) {
                ("net", "ttfb") => "https://example.com".to_owned(),
                ("net", _) if scenario.starts_with("tls_") => tls_base.clone(),
                ("net", _) => base.clone(),
                _ => s.flavor.to_owned(),
            };
            let mut cols: Vec<Option<Samples>> = g
                .systems
                .iter()
                .map(|s| (!skip.contains(&s.label)).then(Samples::new))
                .collect();
            for _ in 0..runs_override.unwrap_or(runs) {
                for (s, col) in g.systems.iter().zip(&mut cols) {
                    let Some(samples) = col else { continue };
                    eprintln!("{} {scenario}", s.label);
                    match run_child(&dir, s.bin, scenario, &arg(s)) {
                        Ok((out, wall_ms)) => {
                            if scenario.ends_with("cold") {
                                samples
                                    .entry("process_ms".into())
                                    .or_default()
                                    .push(wall_ms);
                            }
                            for (k, v) in out {
                                samples.entry(k).or_default().push(v);
                            }
                        }
                        Err(e) => {
                            eprintln!("  FAILED: {e}");
                            *col = None;
                        }
                    }
                }
            }
            table_rows(&mut md, scenario, &g.systems, &cols);
        }
    }
    if only.is_empty() || group("startup") {
        startup(&mut md, &dir, &base);
    }
    md.push_str(LEGEND);
    print!("{md}");
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("RESULTS.md");
    std::fs::write(&out, &md).expect("write RESULTS.md");
    eprintln!("wrote {}", out.display());
}

/// The `rt` and `net` groups (`net` scenarios depend on `BENCH_INTERNET` and the OS).
fn groups(runs: usize) -> [Group; 2] {
    let internet = std::env::var("BENCH_INTERNET").is_ok_and(|v| v == "1");

    // Cold rows are one-request processes: cheap but noisy, so 4× the runs.
    let mut net_scenarios = vec![
        ("cold", &[][..], Some(4 * runs)),
        ("seq", &[][..], None),
        ("conc", &[][..], None),
        ("big", &[][..], None),
        ("sse", &[][..], None),
        ("ws", NO_WS, None),
        ("tls_cold", &[][..], Some(4 * runs)),
        ("tls_seq", &[][..], None),
        ("tls_conc", &[][..], None),
        ("tls_big", &[][..], None),
        ("tls_handshake", &[][..], None),
        ("tls_sse", &[][..], None),
        ("tls_ws", NO_WS, None),
    ];
    if internet {
        net_scenarios.push(("ttfb", &["winhttp-raw"][..], None));
    }
    let mut net_systems = vec![
        sys("net", "bench-net", ""),
        sys("reqwest", "bench-reqwest", ""),
        sys("reqwest-native", "bench-reqwest-native", ""),
        sys("ureq", "bench-ureq", ""),
    ];
    if cfg!(windows) {
        net_systems.push(sys("winhttp-raw", "bench-winhttp", ""));
    }
    [
        Group {
            name: "rt",
            systems: vec![
                sys("rt", "bench-rt", ""),
                sys("tokio-mt", "bench-tokio", ""),
                sys("tokio-ct", "bench-tokio", "ct"),
            ],
            scenarios: vec![
                ("spawn", &[], None),
                ("fanout", &[], None),
                ("pingpong", &[], None),
                ("timers", &[], None),
                ("blocking", &[], None),
                // Single-threaded by design: nothing to learn about core usage.
                ("cpu", &["tokio-ct"], None),
                ("idle", &[], Some(1)),
            ],
        },
        Group {
            name: "net",
            systems: net_systems,
            scenarios: net_scenarios,
        },
    ]
}

const LEGEND: &str = "
Legend: medians over runs, each run a fresh process. `ops_s`/`mb_s`/`speedup` higher is
better, everything else lower. **winner** compares ours (first column) against the best
other column: `ours ×k` = ours better by k, `<name> ×k` = that system better by k.
`cpu_ns_op` = process CPU (all threads, user+kernel) per op; `p50/p99_*` are per-op
latencies (`rtt_ns` = two wakes, `join_ns` = spawn→complete→join, `late_us` = timer
lateness past its deadline). ureq gets 64 idle connections per host to match the 64 clients.

net stacks: `net` = hybrid (OS HTTP — WinHTTP async — on rt); `reqwest` = fully Rust (hyper
+ rustls, tokio); `reqwest-native` = partly Rust (hyper over native-tls, i.e. SChannel on
Windows, tokio); `ureq` = fully Rust, blocking (rustls); `winhttp-raw` = fully OS
(synchronous WinHTTP, no runtime; `conc` = 64 threads). `tls_*` rows hit a local rustls
server with a self-signed cert and every client skips verification, so certificate-chain
validation cost is excluded. `cold` = a fresh process doing one GET: `main_ms` from `main`
to body done (runtime + client + session + connect [+ handshake]), `process_ms` from spawn
to exit (adds image / DLL loading and teardown). `tls_handshake` = a new connection per GET
(`Connection: close`); session resumption is allowed where the client does it. SSE: every
baseline parses fields (data/event/id, multi-line join) with the shared `bench::SseParser`,
and a warm-up GET precedes the measured stream for every system (cold cost has its own rows).
";

/// Build `reqwest-native/` (own workspace: native-tls only) and copy it next to the others.
fn build_reqwest_native(dir: &Path) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("reqwest-native");
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let built = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args([
            "build",
            "--quiet",
            "--profile",
            if cfg!(debug_assertions) {
                "dev"
            } else {
                "release"
            },
        ])
        .current_dir(&root)
        .status()
        .is_ok_and(|s| s.success());
    let bin = "bench-reqwest-native";
    let copied =
        built && std::fs::copy(exe(&root.join("target").join(profile), bin), exe(dir, bin)).is_ok();
    if !copied {
        eprintln!("reqwest-native build failed: its column will fail");
    }
}

fn env_num(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn exe(dir: &Path, bin: &str) -> PathBuf {
    dir.join(bin)
        .with_extension(std::env::consts::EXE_EXTENSION)
}

/// Run one child to completion (120 s cap); returns its `metric value` lines and the
/// spawn-to-exit wall time in ms (1 ms poll granularity).
fn run_child(
    dir: &Path,
    bin: &str,
    scenario: &str,
    arg: &str,
) -> Result<(Vec<(String, f64)>, f64), String> {
    let t = Instant::now();
    let mut child = Command::new(exe(dir, bin))
        .args([scenario, arg])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {bin}: {e}"))?;
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if t.elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            return Err("timed out after 120 s".into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let wall_ms = t.elapsed().as_secs_f64() * 1e3;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "{}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let metrics = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(' ')?;
            Some((k.to_owned(), v.parse().ok()?))
        })
        .collect();
    Ok((metrics, wall_ms))
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn higher_is_better(metric: &str) -> bool {
    matches!(metric, "ops_s" | "mb_s" | "speedup")
}

fn fmt(v: f64) -> String {
    if v >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

fn table_head(md: &mut String, systems: &[System]) {
    md.push_str("| scenario | metric |");
    for s in systems {
        let _ = write!(md, " {} |", s.label);
    }
    md.push_str(" winner |\n|---|---|");
    md.push_str(&"---:|".repeat(systems.len()));
    md.push_str("---|\n");
}

/// One row per metric; `winner` compares column 0 (ours) with the best other.
fn table_rows(md: &mut String, scenario: &str, systems: &[System], cols: &[Option<Samples>]) {
    let mut cols: Vec<Option<Samples>> = cols.to_vec();
    let Some(metrics) = cols
        .iter()
        .flatten()
        .next()
        .map(|s| s.keys().cloned().collect::<Vec<_>>())
    else {
        let _ = writeln!(md, "| {scenario} | (all failed) |");
        return;
    };
    for m in metrics {
        let vals: Vec<Option<f64>> = cols
            .iter_mut()
            .map(|c| c.as_mut()?.get_mut(&m).map(|v| median(v)))
            .collect();
        let _ = write!(md, "| {scenario} | {m} |");
        for v in &vals {
            let _ = write!(md, " {} |", v.map_or("–".into(), fmt));
        }
        let _ = writeln!(md, " {} |", winner(&m, &vals, systems));
    }
}

fn winner(metric: &str, vals: &[Option<f64>], systems: &[System]) -> String {
    // Informational metrics: no winner.
    if matches!(metric, "cores" | "wall_ms") {
        return String::new();
    }
    let better = |a: f64, b: f64| {
        if higher_is_better(metric) {
            a > b
        } else {
            a < b
        }
    };
    let (Some(&Some(ours)), Some((i, best))) = (
        vals.first(),
        vals.iter()
            .enumerate()
            .skip(1)
            .filter_map(|(i, v)| Some((i, (*v)?)))
            .reduce(|a, b| if better(b.1, a.1) { b } else { a }),
    ) else {
        return String::new();
    };
    let (hi, lo) = if ours > best {
        (ours, best)
    } else {
        (best, ours)
    };
    let ratio = if lo > 0.0 { hi / lo } else { f64::INFINITY };
    if hi == 0.0 || (ratio - 1.0).abs() < 0.03 {
        "tie".into()
    } else if better(ours, best) {
        format!("**ours ×{ratio:.2}**")
    } else {
        format!("{} ×{ratio:.2}", systems[i].label)
    }
}

/// Startup (median of 20 `noop` process runs) and stripped binary size.
fn startup(md: &mut String, dir: &Path, base: &str) {
    md.push_str("\n## startup & size\n\n| binary | startup_ms (noop, median of 20) | size_kb |\n|---|---:|---:|\n");
    for (bin, flavor) in [
        ("bench-std", ""),
        ("bench-rt", ""),
        ("bench-tokio", ""),
        ("bench-tokio", "ct"),
        ("bench-net", base),
        ("bench-reqwest", base),
        ("bench-reqwest-native", base),
        ("bench-ureq", base),
        ("bench-winhttp", base),
    ] {
        let path = exe(dir, bin);
        let mut times: Vec<f64> = (0..21)
            .filter_map(|_| {
                let t = Instant::now();
                let ok = Command::new(&path)
                    .args(["noop", flavor])
                    .stdout(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                ok.then(|| t.elapsed().as_secs_f64() * 1e3)
            })
            .skip(1)
            .collect();
        let size = std::fs::metadata(&path).map_or(0, |m| m.len() / 1024);
        let label = if flavor == "ct" {
            "bench-tokio (ct)"
        } else {
            bin
        };
        let ms = if times.is_empty() {
            "fail".into()
        } else {
            fmt(median(&mut times))
        };
        let _ = writeln!(md, "| {label} | {ms} | {size} |");
    }
}

fn header(runs: usize) -> String {
    let commit = git(&["rev-parse", "--short", "HEAD"]);
    let dirty = if git(&["status", "--porcelain", "--untracked-files=no"]).is_empty() {
        ""
    } else {
        "-dirty"
    };
    let cpu = std::env::var("PROCESSOR_IDENTIFIER")
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/proc/cpuinfo")
                .ok()?
                .lines()
                .find_map(|l| {
                    l.strip_prefix("model name")?
                        .split_once(':')
                        .map(|(_, v)| v.trim().to_owned())
                })
        })
        .unwrap_or_else(|| "unknown".into());
    format!(
        "# bench results\n\n- date (UTC): {}\n- commit: {commit}{dirty}\n- os/arch: {}/{}\n- cpu: {cpu} ({} logical)\n- runs: {runs} (median), scale {}\n",
        utc_date(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        bench::cores(),
        std::env::var("BENCH_SCALE").unwrap_or_else(|_| "1".into()),
    )
}

fn git(args: &[&str]) -> String {
    Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .map_or_else(
            |_| String::new(),
            |o| String::from_utf8_lossy(&o.stdout).trim().to_owned(),
        )
}

/// `YYYY-MM-DD` from the system clock (civil-from-days, H. Hinnant).
fn utc_date() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let z = i64::try_from(secs / 86_400).unwrap_or(0) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}
