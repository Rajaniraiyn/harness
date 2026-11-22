//! Driver: hosts the local HTTP + HTTPS server, builds the side workspaces (own feature
//! resolution, so heavy or conflicting deps stay isolated), runs every (system, scenario)
//! in a fresh process `BENCH_RUNS` times (interleaved), and prints / writes the median table.
//! Run: `cargo build --release --bins && target/release/bench` (`cargo run` builds only
//! the driver, not the systems under test).
//!
//! Env: `BENCH_RUNS` (5), `BENCH_SCALE` (1.0), `BENCH_IDLE_SECS` (10),
//! `BENCH_INTERNET=1` adds a real-internet TTFB against `https://example.com`,
//! `BENCH_ONLY=a,b,...` keeps what any token names: whole groups (`rt`, `net`, `ws`,
//! `startup`), scenarios (`tls_seq`) and / or systems (`winhttp-raw`); a trailing `*`
//! matches a prefix; with a group token, other groups never run (`h3,cold,net-h3` = the
//! h3 group's `cold` row for `net-h3` only). `BENCH_OUT=file.md` writes the table there instead of `RESULTS.md`.
//! `BENCH_ONLY=agent` runs only the agent-workload group (`agent_group`), written to
//! `AGENT_RESULTS.md`; it is never part of a default run. `BENCH_NETVAR=1` adds the
//! `netvar/` builds (`nv-<opt>-<stack>`) to the `net` / `ws` groups (`BENCH_PREBUILT=1`
//! runs the binaries already next to the driver without rebuilding them); `BENCH_RAW=file`
//! appends every per-run value (TSV) so runs can be paired across systems.
//! `BENCH_BASE=dir` pairs a change against a baseline: every selected system whose binary
//! is also in `dir` gets a twin column `<label>@base` run from there, interleaved run by
//! run, and a closing `pairs` table gives cand / base per metric with the spread of the
//! per-run ratios (`cycles_op` first: `cpu_ns_op` moves in 15.6 ms ticks on Windows) and
//! the smallest change the runs resolve. Children run on the fastest core class of a hybrid
//! CPU (`BENCH_ALL_CORES=1`: wherever the OS puts them; see `bench::foreground_speed`), and
//! the rt scenarios repeat their measured round for at least a second.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "driver CLI output"
)]

mod agent_group;
mod agent_server;
mod h3;
mod procinfo;
mod server;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// One column: a binary plus an optional flavor argument.
struct System {
    label: &'static str,
    /// Binary next to the driver, or `bun` (runs `js/fetch.mjs`).
    bin: &'static str,
    flavor: &'static str,
    /// A floor or non-Rust reference: shown (marked `*`), never the "best other".
    control: bool,
    /// A `BENCH_BASE` twin: the same binary from the baseline directory.
    base: bool,
}

const fn sys(label: &'static str, bin: &'static str, flavor: &'static str) -> System {
    System {
        label,
        bin,
        flavor,
        control: false,
        base: false,
    }
}

const fn control(label: &'static str, bin: &'static str, flavor: &'static str) -> System {
    System {
        control: true,
        ..sys(label, bin, flavor)
    }
}

struct Group {
    name: &'static str,
    systems: Vec<System>,
    /// (scenario, systems that skip it, runs override).
    scenarios: Vec<(&'static str, &'static [&'static str], Option<usize>)>,
}

/// `metric → per-run values` for one (system, scenario).
type Samples = BTreeMap<String, Vec<f64>>;

/// `BENCH_ONLY` tokens that select whole groups.
const GROUPS: &[&str] = &["rt", "net", "ws", "h3", "startup", "agent"];

/// Side workspaces (dir under `bench/`, binaries) built and copied next to the driver.
const SIDE: &[(&str, &[&str])] = &[
    ("reqwest-native", &["bench-reqwest-native"]),
    ("compio", &["bench-compio", "bench-cyper"]),
    ("isahc", &["bench-isahc"]),
    ("nyquest", &["bench-nyquest", "bench-nyquest-winhttp"]),
    (
        "h3",
        &["bench-h3-server", "bench-quinn", "bench-reqwest-h3"],
    ),
    // MsQuic via the SChannel `msquic.dll` .NET ships (loaded at runtime; see msquic/vendor).
    #[cfg(windows)]
    ("msquic", &["bench-msquic"]),
    #[cfg(target_os = "linux")]
    ("linux", &["bench-monoio", "bench-glommio"]),
];

/// Child exit code for "scenario not supported" (`bench::unsupported`).
const UNSUPPORTED: i32 = 2;

/// Single-threaded runtimes: `cpu` (core usage) says nothing about them.
const SINGLE_THREADED: &[&str] = &["tokio-ct", "compio", "pollster", "monoio", "glommio"];

fn main() {
    bench::foreground_speed();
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
            .filter(|t| !GROUPS.contains(&t.as_str()))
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
    // `BENCH_PREBUILT=1`: run the binaries already next to the driver (e.g. variants built
    // with other compiler flags by a script) instead of rebuilding them.
    if std::env::var("BENCH_PREBUILT").as_deref() != Ok("1") {
        build_side(&dir);
        agent_group::build_variants(&dir);
    }
    // `agent` (only when named): its own report, `AGENT_RESULTS.md` / `BENCH_AGENT_OUT`.
    if group("agent") {
        agent_report(&dir, runs);
        if only.iter().all(|t| t == "agent") {
            return;
        }
    }
    let baseline = std::env::var_os("BENCH_BASE").map(PathBuf::from);
    let mut pairs = String::new();
    let (base, tls_base) = server::start();
    // Started for the first `h3` group that runs (a run without one needs no server).
    let mut h3: Option<h3::Bases> = None;
    let t_all = Instant::now();

    let mut md = header(runs);
    for mut g in groups(runs) {
        // Tokens naming this group's scenarios / systems narrow it; a group nothing names is skipped.
        let names_scenario = g.scenarios.iter().any(|s| hit(s.0));
        let names_system = g.systems.iter().any(|s| hit(s.label));
        // A group token confines the run to the named groups (`h3,cold` = h3's cold only).
        let groups_named = only.iter().any(|t| GROUPS.contains(&t.as_str()));
        if !only.is_empty()
            && !group(g.name)
            && (groups_named || (!names_scenario && !names_system))
        {
            continue;
        }
        g.scenarios.retain(|s| !names_scenario || hit(s.0));
        g.systems.retain(|s| !names_system || hit(s.label));
        if let Some(b) = &baseline {
            g.systems = twin(g.systems, b);
        }
        if g.name == "h3" && h3.is_none() {
            h3 = Some(h3::Bases::start(&dir));
        }
        let _ = writeln!(md, "\n## {}\n", g.name);
        table_head(&mut md, &g.systems);
        for &(scenario, skip, runs_override) in &g.scenarios {
            let arg = match (g.name, scenario) {
                ("rt", _) => "",
                ("h3", _) => h3.as_ref().map_or("", |h| h.arg(scenario)),
                (_, "ttfb") => "https://example.com",
                _ if scenario.starts_with("tls_") => &tls_base,
                _ => &base,
            };
            let runs = runs_override.unwrap_or(runs);
            let cols = collect(
                &dir,
                baseline.as_deref(),
                (g.name, h3.as_ref().filter(|_| g.name == "h3")),
                &g.systems,
                (scenario, skip),
                arg,
                runs,
            );
            table_rows(&mut md, scenario, &g.systems, &cols);
            pair_rows(&mut pairs, scenario, &g.systems, &cols);
        }
    }
    if !pairs.is_empty() {
        md.push_str(PAIRS_HEAD);
        md.push_str(&pairs);
    }
    if only.is_empty() || group("startup") {
        startup(&mut md, &dir, &base);
    }
    let _ = writeln!(
        md,
        "\nTotal bench time: {:.1} min.",
        t_all.elapsed().as_secs_f64() / 60.0
    );
    md.push_str(LEGEND);
    md.push_str(h3::LEGEND);
    print!("{md}");
    // `BENCH_OUT` (relative to `bench/`): keep a partial run from replacing RESULTS.md.
    let out = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(std::env::var_os("BENCH_OUT").unwrap_or_else(|| "RESULTS.md".into()));
    std::fs::write(&out, &md).expect("write RESULTS.md");
    eprintln!("wrote {}", out.display());
}

/// The `rt`, `net`, `ws` and `h3` groups (`net` scenarios depend on `BENCH_INTERNET` and the OS).
#[expect(clippy::too_many_lines, reason = "one table of systems and scenarios")]
fn groups(runs: usize) -> [Group; 4] {
    let internet = std::env::var("BENCH_INTERNET").is_ok_and(|v| v == "1");
    let mut rt_systems = vec![
        sys("rt", "bench-rt", ""),
        sys("tokio-mt", "bench-tokio", ""),
        sys("tokio-ct", "bench-tokio", "ct"),
        sys("smol", "bench-smol", ""),
        sys("async-executor", "bench-smol", "ae"),
        sys("async-std", "bench-async-std", ""),
        sys("futures-tp", "bench-futures", ""),
        sys("compio", "bench-compio", ""),
        control("pollster", "bench-pollster", ""),
    ];
    if cfg!(windows) {
        rt_systems.push(sys("win-tp", "bench-wtp", ""));
    }
    if cfg!(target_os = "linux") {
        rt_systems.push(sys("monoio", "bench-monoio", ""));
        rt_systems.push(sys("glommio", "bench-glommio", ""));
    }

    // Cold rows are one-request processes: cheap but noisy, so 4× the runs.
    let mut net_scenarios = vec![
        ("cold", &[][..], Some(4 * runs)),
        ("seq", &[][..], None),
        ("conc", &[][..], None),
        ("big", &[][..], None),
        ("sse", &[][..], None),
        ("tls_cold", &[][..], Some(4 * runs)),
        ("tls_seq", &[][..], None),
        ("tls_conc", &[][..], None),
        ("tls_big", &[][..], None),
        ("tls_handshake", &[][..], None),
        ("tls_sse", &[][..], None),
    ];
    if internet {
        net_scenarios.push(("ttfb", &[][..], None));
    }
    let mut net_systems = vec![
        sys("net", "bench-net", ""),
        sys("reqwest", "bench-reqwest", ""),
        sys("reqwest-native", "bench-reqwest-native", ""),
        sys("hyper", "bench-hyper", ""),
        sys("cyper", "bench-cyper", ""),
        sys("ureq", "bench-ureq", ""),
        sys("isahc", "bench-isahc", ""),
        sys("attohttpc", "bench-attohttpc", ""),
        sys("minreq", "bench-minreq", ""),
        sys("nyquest", "bench-nyquest", ""),
    ];
    if cfg!(windows) {
        net_systems.insert(1, sys("net-native", "bench-net-winsock", ""));
        net_systems.extend([
            sys("nyquest-winhttp", "bench-nyquest-winhttp", ""),
            sys("winhttp-raw", "bench-winhttp", ""),
            control("sspi", "bench-sspi", ""),
            control("sspi-fresh", "bench-sspi", "fresh"),
            control("bcrypt-rec", "bench-record", ""),
            control("sspi-rec", "bench-record", "sspi"),
        ]);
    }
    net_systems.extend(netvar_systems());
    net_systems.extend([
        control("curl-cli", "bench-curl", ""),
        control("curl-norevoke", "bench-curl", "norevoke"),
        control("bun", "bun", ""),
    ]);
    [
        Group {
            name: "rt",
            systems: rt_systems,
            scenarios: vec![
                ("spawn", &[], None),
                ("fanout", &[], None),
                ("pingpong", &[], None),
                ("timers", &[], None),
                ("blocking", &[], None),
                ("cpu", SINGLE_THREADED, None),
                ("idle", &[], Some(1)),
            ],
        },
        Group {
            name: "net",
            systems: net_systems,
            scenarios: net_scenarios,
        },
        Group {
            name: "ws",
            systems: [
                sys("net", "bench-net", ""),
                #[cfg(windows)]
                sys("net-native", "bench-net-winsock", ""),
                sys("tokio-tungstenite", "bench-tokio-tungstenite", ""),
                sys("tungstenite", "bench-tungstenite", ""),
                sys("async-tungstenite", "bench-async-tungstenite", ""),
                #[cfg(windows)]
                control("winhttp-raw", "bench-winhttp", ""),
            ]
            .into_iter()
            .chain(netvar_systems())
            .collect(),
            scenarios: vec![("ws", &[], None), ("tls_ws", &[], None)],
        },
        h3::group(),
    ]
}

/// `BENCH_NETVAR=1` (Windows): the `netvar/` builds as extra `net` / `ws` columns
/// (`nv-<opt>-<stack>`, built by [`agent_group::build_variants`]), for paired opt-level
/// comparisons (`BENCH_ONLY=nv-*,tls_seq,...` + `BENCH_RAW`).
fn netvar_systems() -> Vec<System> {
    const NV: &[(&str, &str)] = &[
        ("nv-3-winhttp", "bench-net-winhttp"),
        ("nv-s-winhttp", "bench-net-s-winhttp"),
        ("nv-z-winhttp", "bench-net-z-winhttp"),
        ("nv-3-winsock", "bench-net-winsock"),
        ("nv-s-winsock", "bench-net-s-winsock"),
        ("nv-z-winsock", "bench-net-z-winsock"),
    ];
    if !cfg!(windows) || std::env::var("BENCH_NETVAR").as_deref() != Ok("1") {
        return Vec::new();
    }
    NV.iter().map(|&(label, bin)| sys(label, bin, "")).collect()
}

/// Every run of one scenario, systems interleaved per run (`BENCH_BASE` twins from
/// `baseline`); a system that fails or is unsupported drops out (`None`). With the h3
/// server (`server`), each run also reports `tcp_conns` / `quic_conns`: the connections
/// the server accepted while that child ran.
fn collect(
    dir: &Path,
    baseline: Option<&Path>,
    (group, server): (&str, Option<&h3::Bases>),
    systems: &[System],
    (scenario, skip): (&str, &[&str]),
    arg: &str,
    runs: usize,
) -> Vec<Option<Samples>> {
    let mut cols: Vec<Option<Samples>> = systems
        .iter()
        .map(|s| (!skip.contains(&s.label)).then(Samples::new))
        .collect();
    for run in 0..runs {
        // Odd runs go in reverse: a twin pair still runs back to back, each side first
        // half the time (in a same-binary control the second process ran ~10% slower on
        // `blocking`, every run).
        let mut order: Vec<_> = systems.iter().zip(&mut cols).collect();
        if run % 2 == 1 {
            order.reverse();
        }
        for (s, col) in order {
            let Some(samples) = col else { continue };
            eprintln!("{} {scenario}", s.label);
            let from = if s.base { baseline.unwrap_or(dir) } else { dir };
            let before = server.and_then(h3::Bases::conns);
            match run_child(from, s, scenario, arg) {
                Ok((mut out, wall_ms)) => {
                    if let (Some(a), Some(b)) = (before, server.and_then(h3::Bases::conns)) {
                        out.push(("tcp_conns".into(), b.0 - a.0));
                        out.push(("quic_conns".into(), b.1 - a.1));
                    }
                    if scenario.ends_with("cold") {
                        samples
                            .entry("process_ms".into())
                            .or_default()
                            .push(wall_ms);
                    }
                    for (k, v) in out {
                        raw(group, scenario, s.label, run, &k, v);
                        samples.entry(k).or_default().push(v);
                    }
                }
                Err(e) => {
                    eprintln!("  {e}");
                    *col = None;
                }
            }
        }
    }
    cols
}

/// Each system whose binary is also in `baseline` followed by its `@base` twin (a control,
/// so never the winner).
fn twin(systems: Vec<System>, baseline: &Path) -> Vec<System> {
    let mut out = Vec::with_capacity(2 * systems.len());
    for s in systems {
        let t = exe(baseline, s.bin).is_file().then(|| System {
            label: Box::leak(format!("{}@base", s.label).into_boxed_str()),
            control: true,
            base: true,
            ..sys(s.label, s.bin, s.flavor)
        });
        out.push(s);
        out.extend(t);
    }
    out
}

const PAIRS_HEAD: &str = "
## pairs (cand / base)

Ratio of medians; `runs` = min..max of the per-run ratios (run i of each side ran back to back, alternating which went first); `resolves` = the smallest change these runs resolve (two standard errors of the median ratio, from the spread of the per-run ratios: more runs resolve less). `better` / `worse` = every run agrees and the medians differ by 3% and by `resolves` or more, `~` = less than that, `±` = the runs disagree.

| scenario | metric | system | base | cand | ratio | runs | resolves | verdict |
|---|---|---|---:|---:|---:|---|---:|---|
";

/// The `pairs` rows of one scenario: every metric both a system and its `@base` twin report.
fn pair_rows(md: &mut String, scenario: &str, systems: &[System], cols: &[Option<Samples>]) {
    for (i, s) in systems.iter().enumerate() {
        let (Some(Some(cand)), Some(Some(base))) = (cols.get(i), cols.get(i + 1)) else {
            continue;
        };
        if s.base || !systems[i + 1].base {
            continue;
        }
        // Headline first: cycles, then the rest alphabetically.
        let mut metrics: Vec<&String> = cand.keys().filter(|m| base.contains_key(*m)).collect();
        metrics.sort_by_key(|m| (!m.starts_with("cycles"), *m));
        for m in metrics {
            let (c, b) = (&cand[m], &base[m]);
            let ratios: Vec<f64> = c
                .iter()
                .zip(b)
                .filter(|(_, b)| **b != 0.0)
                .map(|(c, b)| c / b)
                .collect();
            let (mc, mb) = (median(&mut c.clone()), median(&mut b.clone()));
            if ratios.is_empty() || mb == 0.0 {
                continue;
            }
            let lo = ratios.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = ratios.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            // The smallest change these runs resolve: two standard errors of the median
            // ratio, from the ratios' median absolute deviation (normal approximation:
            // SE = 1.253 * 1.4826 * MAD / sqrt(n)).
            let mr = median(&mut ratios.clone());
            let mad = median(&mut ratios.iter().map(|r| (r - mr).abs()).collect::<Vec<_>>());
            let resolves = 3.72 * mad / mr / (ratios.len() as f64).sqrt();
            let up = higher_is_better(m);
            // Under 3% is inside the machine's drift even when every run agrees.
            let verdict = if (mc / mb - 1.0).abs() < resolves.max(0.03) {
                "~"
            } else if lo > 1.0 {
                if up { "better" } else { "worse" }
            } else if hi < 1.0 {
                if up { "worse" } else { "better" }
            } else {
                "±"
            };
            let _ = writeln!(
                md,
                "| {scenario} | {m} | {} | {} | {} | {:.3} | {lo:.3}..{hi:.3} | ±{:.1}% | {verdict} |",
                s.label,
                fmt(mb),
                fmt(mc),
                mc / mb,
                resolves * 100.0
            );
        }
    }
}

/// `BENCH_RAW=file`: append every per-run value as `group scenario system run metric value`
/// (tab-separated), so runs can be paired across systems.
pub(crate) fn raw(group: &str, scenario: &str, system: &str, run: usize, metric: &str, v: f64) {
    use std::io::Write as _;
    let Some(path) = std::env::var_os("BENCH_RAW") else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{group}	{scenario}	{system}	{run}	{metric}	{v}");
    }
}

const LEGEND: &str = r#"
Legend: medians over runs, each run a fresh process. `ops_s`/`mb_s`/`speedup` higher is
better, everything else lower. **winner** compares ours (first column) against the best
other non-control column: `ours ×k` = ours better by k, `<name> ×k` = that system better
by k. `*` = control (a floor or non-Rust reference, never the winner). `–` = not run
(unsupported by that system, or failed). `cpu_ns_op` = process CPU (all threads,
user+kernel) per op; `p50/p99_*` are per-op latencies (`rtt_ns` = two wakes, `join_ns` =
spawn→complete→join, `late_us` = timer lateness past its deadline).

rt: `smol` = smol `Executor` on one std thread per core, parked in the async-io reactor;
`async-executor` = the same executor with workers parked on the thread (timers on
async-io's fallback thread); `async-std` is deprecated (2025-03) but builds; `futures-tp` =
futures-executor `ThreadPool` + futures-timer + `blocking`; `compio` = one thread-per-core
IOCP runtime on the driving thread; `win-tp` = async-task runnables submitted to the
Windows Thread Pool (`windows-threading`) + async-io timers; `pollster`* = `block_on` with
no scheduler ("spawn" = box + inline poll; only `spawn` / `fanout`).

net: `net` = hybrid (OS HTTP — WinHTTP async — on rt); `reqwest` = hyper + rustls on tokio;
`reqwest-native` = hyper + native-tls (SChannel); `hyper` = hyper-util pooled client +
hyper-rustls, no reqwest layer; `cyper` = hyper on compio + native-tls, one thread; `ureq`
= blocking, rustls; `isahc` = static libcurl (SChannel), blocking API; `attohttpc`
(native-tls) and `minreq` (plain HTTP only: no way to skip verification) never reuse
connections, so their `seq` / `conc` run the `handshake` count (200) of new connections;
`nyquest` = WinRT `Windows.Web.Http.HttpClient` (its preset backend), `nyquest-winhttp` =
its WinHTTP backend, both blocking; `winhttp-raw` = synchronous WinHTTP, no runtime.
Blocking clients run `conc` as 64 threads. Controls: `sspi`* = raw SChannel via SSPI over
std sockets + minimal HTTP/1.1 (`sspi-fresh` = new credential handle per connection, so no
session resumption; `hs_us` = TCP + handshake; `enc_mb_s` = EncryptMessage on 16 KiB
records in memory); `curl-cli`* = in-box `System32\curl.exe` (SChannel, own sockets), one
process per run with URL-globbed transfers (`-Z` for `conc`), process CPU / peak RSS,
`connect_us` = TCP, `tls_us` = TLS handshake; `curl-norevoke`* adds `--ssl-no-revoke`;
`bun`* = Bun `fetch` (its `main_ms` counts from process start). `tls_*` rows hit a local
rustls server with a self-signed cert and every client skips verification, so
certificate-chain validation cost is excluded. `cold` = a fresh process doing one GET:
`main_ms` from `main` to body done (runtime + client + session + connect [+ handshake]),
`process_ms` from spawn to exit (adds image / DLL loading and teardown). `tls_handshake` =
a new connection per GET (`Connection: close`); session resumption is allowed where the
client does it. SSE: every baseline parses fields (data/event/id, multi-line join) with the
shared `bench::SseParser`, and a warm-up GET precedes the measured stream for every system.

ws: echo round trips of 32 B binary messages; `tokio-tungstenite` (tokio + tokio-rustls),
`tungstenite` (blocking, rustls `StreamOwned`), `async-tungstenite` (smol + futures-rustls);
`winhttp-raw`* = synchronous `WinHttpWebSocketSend` / `Receive` on one thread, no runtime
(the floor under `net`'s WinHTTP backend).
"#;

/// Run the `agent` group and write its report.
fn agent_report(dir: &Path, runs: usize) {
    let mut md = header(runs).replacen("# bench results", "# agent bench results", 1);
    md.push('\n');
    md.push_str(&agent_group::run(dir, runs));
    md.push_str(AGENT_LEGEND);
    print!("{md}");
    let out = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(std::env::var_os("BENCH_AGENT_OUT").unwrap_or_else(|| "AGENT_RESULTS.md".into()));
    std::fs::write(&out, &md).expect("write AGENT_RESULTS.md");
    eprintln!("wrote {}", out.display());
}

const AGENT_LEGEND: &str = r#"
Legend (agent group): one process per run (`agent` session: cold turn, turn, 2 warm
turns, 20 s idle, mixed, stale; `agent_soak`: many fast turns), systems shuffled per run.
Server: local rustls HTTPS on `localhost` (127.0.0.1 + ::1), HTTP/1.1, self-signed (every
client skips verification). A turn = POST of a 100 KB JSON body, 200 ms server TTFT, then
1000 ~60 B SSE events in bursts of 6 every 15 ms (~2.6 s), each stamped with its send time.
`cold_ms` = process spawn → first event (no TTFT); `main_ms` the same from `main` / script
start. `added_ms` = request start → first event − TTFT (client overhead incl. body upload,
and any reconnect). `lag_*_us` = per-event client receive − server send stamp;
`jit_*_us` = lag minus the turn's smallest lag (no shared clock needed).
`cpu_ms` / `mcycles` / `cswitch` = process user+kernel CPU, CPU cycles and context switches
(per thread: switches of threads that exit between two marks, e.g. ureq's per-call
threads, are not counted) between the child's marks, read from outside (`NtQuerySystemInformation`);
`wakeups_s` = context switches per second while idle. `private_kb` = private committed
bytes ("Private Bytes" / "Commit size"), `private_ws_kb` = private working set, `ws_kb` =
working set. `agent_stale`: the server shut down every idle kept-alive connection (FIN, no
close_notify) 1 s before the turn; `ok` = that turn succeeded without the app retrying,
`conns_closed` = server connections closed (0 = the client had already dropped its pool).
`agent_soak`: 200-event turns, 4 tool GETs every 25 turns, a WebSocket open / 10 echoes /
close every 40 (where supported), stale close every 50, 2 s idle every 100; sampled every 10
turns; slopes are least-squares over turns >= 100 (`rising_frac` 1.0 = rose every interval).
"#;

/// Build the side workspaces in parallel and copy their binaries next to the driver; a
/// failed build only fails its columns.
fn build_side(dir: &Path) {
    let (profile, out) = if cfg!(debug_assertions) {
        ("dev", "debug")
    } else {
        ("release", "release")
    };
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    std::thread::scope(|s| {
        for &(name, bins) in SIDE {
            let cargo = &cargo;
            s.spawn(move || {
                let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
                let built = Command::new(cargo)
                    .args(["build", "--quiet", "--profile", profile])
                    .current_dir(&root)
                    .status()
                    .is_ok_and(|s| s.success());
                let target = root.join("target").join(out);
                let copied = built
                    && bins
                        .iter()
                        .all(|b| std::fs::copy(exe(&target, b), exe(dir, b)).is_ok());
                if !copied {
                    eprintln!("{name} build failed: its columns will fail");
                }
            });
        }
    });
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

/// The process for `bin`: a sibling binary, or `bun js/fetch.mjs`.
fn command(dir: &Path, bin: &str) -> Command {
    if bin == "bun" {
        let mut c = Command::new("bun");
        c.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("js/fetch.mjs"));
        c
    } else {
        Command::new(exe(dir, bin))
    }
}

/// The file whose size the startup table reports for `bin`.
fn image(dir: &Path, bin: &str) -> Option<PathBuf> {
    match bin {
        "bun" => std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|p| exe(&p, "bun"))
            .find(|p| p.is_file()),
        "bench-curl" if cfg!(windows) => Some(r"C:\Windows\System32\curl.exe".into()),
        _ => Some(exe(dir, bin)),
    }
}

/// Run one child to completion (120 s cap); returns its `metric value` lines and the
/// spawn-to-exit wall time in ms (1 ms poll granularity).
fn run_child(
    dir: &Path,
    s: &System,
    scenario: &str,
    arg: &str,
) -> Result<(Vec<(String, f64)>, f64), String> {
    let t = Instant::now();
    let mut child = command(dir, s.bin)
        .args([scenario, arg, s.flavor])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("FAILED: spawn {}: {e}", s.bin))?;
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if t.elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            return Err("FAILED: timed out after 120 s".into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let wall_ms = t.elapsed().as_secs_f64() * 1e3;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.code() == Some(UNSUPPORTED) {
        return Err("unsupported".into());
    }
    if !out.status.success() {
        return Err(format!(
            "FAILED: {}: {}",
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
    matches!(metric, "ops_s" | "mb_s" | "enc_mb_s" | "speedup")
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
        let mark = if s.control { "*" } else { "" };
        let _ = write!(md, " {}{mark} |", s.label);
    }
    md.push_str(" winner |\n|---|---|");
    md.push_str(&"---:|".repeat(systems.len()));
    md.push_str("---|\n");
}

/// One row per metric; `winner` compares column 0 (ours) with the best other.
fn table_rows(md: &mut String, scenario: &str, systems: &[System], cols: &[Option<Samples>]) {
    let mut cols: Vec<Option<Samples>> = cols.to_vec();
    // Union of metrics: systems report different extras (`hs_us`, `tls_us`, ...).
    let metrics: std::collections::BTreeSet<String> = cols
        .iter()
        .flatten()
        .flat_map(|s| s.keys().cloned())
        .collect();
    if metrics.is_empty() {
        let _ = writeln!(md, "| {scenario} | (none ran) |");
        return;
    }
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
    // Informational metrics (`cpu_ms` is a total over different op counts): no winner.
    if matches!(metric, "cores" | "wall_ms" | "cpu_ms") {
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
            .zip(systems)
            .enumerate()
            .skip(1)
            .filter(|(_, (_, s))| !s.control)
            .filter_map(|(i, (v, _))| Some((i, (*v)?)))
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

/// Startup (median of 20 `noop` process runs) and on-disk size of every system's binary
/// (`bench-std` = empty std floor).
fn startup(md: &mut String, dir: &Path, base: &str) {
    md.push_str(
        "\n## startup & size\n\n| system | binary | startup_ms (noop, median of 20) | size_kb |\n|---|---|---:|---:|\n",
    );
    let floor = sys("std (empty)", "bench-std", "");
    let mut seen = Vec::new();
    for s in std::iter::once(&floor).chain(groups(1).iter().flat_map(|g| &g.systems)) {
        if seen.contains(&(s.bin, s.flavor)) {
            continue;
        }
        seen.push((s.bin, s.flavor));
        let mut times: Vec<f64> = (0..21)
            .filter_map(|_| {
                let t = Instant::now();
                let ok = command(dir, s.bin)
                    .args(["noop", base, s.flavor])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                ok.then(|| t.elapsed().as_secs_f64() * 1e3)
            })
            .skip(1)
            .collect();
        let path = image(dir, s.bin);
        let size = path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len() / 1024);
        let file = path
            .as_ref()
            .and_then(|p| p.file_name())
            .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
        let ms = if times.is_empty() {
            "fail".into()
        } else {
            fmt(median(&mut times))
        };
        let mark = if s.control { "*" } else { "" };
        let _ = writeln!(md, "| {}{mark} | {file} | {ms} | {size} |", s.label);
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
