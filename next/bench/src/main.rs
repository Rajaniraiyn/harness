//! Runs loopback workloads in fresh processes. Build the children first in this workspace,
//! with `--cfg net_test_tls` for the self-signed local TLS listeners. On Windows, build
//! `bench-net` and `bench-session` again with `--features winsock` and stage the resulting
//! executables next to the driver as `bench-net-winsock` and `bench-session-winsock`.
//! The optional side workspaces build into the same target directory. Build the
//! isolated reqwest HTTP/3 child with `RUSTFLAGS="--cfg reqwest_unstable"`. The runner uses
//! `--bin DIR` to locate children and only starts executables, never build tools.
//!
//! `bench --only m1,m6 --runs 1 --scale 0.05 --harness PATH --out FILE --raw TSV`
//! is a quick run. Use `--aa --base DIR` for same-binary and old-binary pairs.

use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod metrics;
mod procinfo;
mod server;

use metrics::{Report, Samples};
use procinfo::Snap;

#[derive(Debug)]
struct Options {
    only: Vec<String>,
    systems: Vec<String>,
    cases: Vec<String>,
    loss_pct: u32,
    rebind_every: u64,
    runs: usize,
    scale: f64,
    idle: u64,
    soak: usize,
    bin: PathBuf,
    base: Option<PathBuf>,
    harness: Option<PathBuf>,
    out: PathBuf,
    raw: PathBuf,
    aa: bool,
}

impl Options {
    fn parse() -> Result<Option<Self>, lexopt::Error> {
        use lexopt::{Arg::Long, ValueExt as _};
        let mut parser = lexopt::Parser::from_env();
        let mut options = Self {
            only: Vec::new(),
            systems: Vec::new(),
            cases: Vec::new(),
            loss_pct: 2,
            rebind_every: 400,
            runs: 5,
            scale: 1.0,
            idle: 20,
            soak: 1000,
            bin: std::env::current_exe()
                .map_err(|error| error.to_string())?
                .parent()
                .expect("executable directory")
                .to_owned(),
            base: None,
            harness: None,
            out: "RESULTS.md".into(),
            raw: "RESULTS.tsv".into(),
            aa: false,
        };
        while let Some(arg) = parser.next()? {
            match arg {
                Long("only") => options
                    .only
                    .extend(parser.value()?.string()?.split(',').map(str::to_owned)),
                Long("systems") => options
                    .systems
                    .extend(parser.value()?.string()?.split(',').map(str::to_owned)),
                Long("cases") => options
                    .cases
                    .extend(parser.value()?.string()?.split(',').map(str::to_owned)),
                Long("loss-pct") => options.loss_pct = parser.value()?.parse()?,
                Long("rebind-every") => options.rebind_every = parser.value()?.parse()?,
                Long("runs") => options.runs = parser.value()?.parse()?,
                Long("scale") => options.scale = parser.value()?.parse()?,
                Long("idle-secs") => options.idle = parser.value()?.parse()?,
                Long("soak-turns") => options.soak = parser.value()?.parse()?,
                Long("bin") => options.bin = parser.value()?.into(),
                Long("base") => options.base = Some(parser.value()?.into()),
                Long("harness") => options.harness = Some(parser.value()?.into()),
                Long("out") => options.out = parser.value()?.into(),
                Long("raw") => options.raw = parser.value()?.into(),
                Long("aa") => options.aa = true,
                Long("help") => return Ok(None),
                _ => return Err(arg.unexpected()),
            }
        }
        if options.runs == 0 || !options.scale.is_finite() || options.scale <= 0.0 {
            return Err("runs and scale must be positive and scale must be finite".into());
        }
        if options.loss_pct > 100 || options.rebind_every == 0 {
            return Err("loss must be 0–100 and rebind interval must be positive".into());
        }
        if options.out == options.raw {
            return Err("use separate paths for Markdown and raw output".into());
        }
        Ok(Some(options))
    }
}

#[derive(Clone, Debug)]
struct System {
    label: String,
    bin: &'static str,
    flavor: &'static str,
    twin_of: Option<usize>,
    baseline: bool,
}

fn sys(label: &str, bin: &'static str, flavor: &'static str) -> System {
    System {
        label: label.into(),
        bin,
        flavor,
        twin_of: None,
        baseline: false,
    }
}

#[derive(Debug)]
struct Group {
    name: &'static str,
    question: &'static str,
    systems: Vec<System>,
    cases: &'static [&'static str],
}

#[expect(
    clippy::too_many_lines,
    reason = "measurement groups are one scenario table"
)]
fn groups() -> Vec<Group> {
    let mut net = vec![
        sys("net", "bench-net", ""),
        sys("reqwest", "bench-reqwest", ""),
        sys("ureq", "bench-ureq", ""),
        sys("hyper", "bench-hyper", ""),
        sys("curl-cli", "bench-curl", ""),
        sys("reqwest-native", "bench-reqwest-native", ""),
        sys("cyper", "bench-cyper", ""),
        sys("isahc", "bench-isahc", ""),
        sys("attohttpc", "bench-attohttpc", ""),
        sys("minreq", "bench-minreq", ""),
        sys("nyquest", "bench-nyquest", ""),
        sys("bun", "bun", "fetch"),
    ];
    let mut rt = vec![
        sys("rt", "bench-rt", ""),
        sys("tokio-mt", "bench-tokio", ""),
        sys("tokio-ct", "bench-tokio", "ct"),
        sys("smol", "bench-smol", ""),
        sys("async-executor", "bench-smol", "ae"),
        sys("async-std", "bench-async-std", ""),
        sys("futures-tp", "bench-futures", ""),
        sys("pollster", "bench-pollster", ""),
        sys("compio", "bench-compio", ""),
    ];
    let mut ws = vec![
        net[0].clone(),
        sys("tungstenite", "bench-tungstenite", ""),
        sys("tokio-tungstenite", "bench-tokio-tungstenite", ""),
        sys("async-tungstenite", "bench-async-tungstenite", ""),
    ];
    let cli_stream = sys("cli-openai", "bench-session", "cli-openai");
    let mut agent = vec![
        sys("cli", "bench-session", "cli"),
        sys("echo", "bench-session", "echo"),
        sys("openai", "bench-session", "openai"),
        sys("anthropic", "bench-session", "anthropic"),
        net[0].clone(),
        net[1].clone(),
        net[2].clone(),
        net[3].clone(),
        sys("bun", "bun", "agent"),
        sys("node", "node", "agent"),
        cli_stream.clone(),
    ];
    if cfg!(windows) {
        let native = sys("net-native", "bench-net-winsock", "");
        let winhttp = sys("winhttp-raw", "bench-winhttp", "");
        net.insert(1, native.clone());
        net.push(winhttp.clone());
        ws.insert(1, native.clone());
        ws.push(winhttp);
        agent.insert(5, native);
        rt.push(sys("win-tp", "bench-wtp", ""));
        net.push(sys("nyquest-winhttp", "bench-nyquest-winhttp", ""));
        agent.push(sys("net-native-turn", "bench-session-winsock", "openai"));
        agent.push(sys(
            "net-native-anthropic",
            "bench-session-winsock",
            "anthropic",
        ));
    }
    if cfg!(target_os = "linux") {
        rt.extend([
            sys("monoio", "bench-monoio", ""),
            sys("glommio", "bench-glommio", ""),
        ]);
    }
    let quic = sys("quinn", "bench-quinn", "");
    let mut protocol = vec![
        net[0].clone(),
        quic.clone(),
        sys("reqwest-h3", "bench-reqwest-h3", "h3"),
    ];
    if cfg!(windows) {
        protocol.insert(1, net[1].clone());
        protocol.push(sys("msquic", "bench-msquic", ""));
    }
    let mut loaded = protocol.clone();
    for system in &mut loaded {
        if system.label == "net-native" {
            system.flavor = "high";
        }
    }
    loaded.push(rt[0].clone());
    let measure = |name, question, systems, cases| Group {
        name,
        question,
        systems,
        cases,
    };
    vec![
        measure(
            "rt",
            "How much does waiting and waking cost?",
            rt,
            &[
                "block_on", "timers", "blocking", "ready", "idle", "spawn", "fanout", "pingpong",
                "cpu",
            ],
        ),
        measure(
            "net",
            "How do HTTP and HTTPS clients compare?",
            net.clone(),
            &[
                "cold",
                "seq",
                "conc",
                "big",
                "sse",
                "tls_cold",
                "tls_seq",
                "tls_conc",
                "tls_big",
                "tls_handshake",
                "tls_sse",
            ],
        ),
        measure(
            "ws",
            "How fast are WebSocket echoes?",
            ws,
            &["ws", "tls_ws"],
        ),
        measure(
            "startup",
            "What do fresh process startup and binary size cost?",
            vec![
                net[0].clone(),
                sys("std", "bench-std", ""),
                sys("rt", "bench-rt", ""),
            ],
            &["noop"],
        ),
        measure(
            "agent",
            "How do cold, turn, warm, idle, mixed, stale and soak compare?",
            agent.clone(),
            &["agent", "agent_soak"],
        ),
        measure(
            "m1",
            "What are CLI turn cycles, event lag and loaded keystroke latency?",
            [agent[..4].to_vec(), vec![cli_stream.clone()]].concat(),
            &["agent_loaded"],
        ),
        measure(
            "m2",
            "How does Winsock TP I/O compare on HTTP, TLS, h3, loss and loaded wakes?",
            loaded,
            &[
                "seq",
                "conc",
                "conc_loaded",
                "tls_seq",
                "h3_seq",
                "loss_seq",
                "ready_loaded",
            ],
        ),
        measure(
            "m3",
            "What is loaded console input-to-paint p99?",
            vec![agent[0].clone(), cli_stream.clone()],
            &["console_loaded"],
        ),
        measure(
            "m4",
            "How many cycles per small or large owned SSE event?",
            vec![net[0].clone()],
            &["sse", "sse_large"],
        ),
        measure(
            "m5",
            "How do own JSON and serde_json compare on size and cycles per event?",
            vec![
                sys("own", "bench-json", "own"),
                sys("serde-json", "bench-serde-json", ""),
            ],
            &["json"],
        ),
        measure(
            "m6",
            "What causes WinHTTP wakeups after an idle turn?",
            vec![
                net[0].clone(),
                agent[0].clone(),
                agent[2].clone(),
                agent[3].clone(),
                cli_stream,
            ],
            &["agent_idle"],
        ),
        measure(
            "m7",
            "What is first-request cost at h2-only and h3 origins?",
            [
                protocol.clone(),
                vec![
                    sys("reqwest-h2", "bench-reqwest-h3", "h2"),
                    sys("curl-race", "bench-curl", "race"),
                    sys("curl-alt-svc", "bench-curl", "alt-svc"),
                ],
            ]
            .concat(),
            &["tls_h2_cold", "h3_cold"],
        ),
        measure(
            "m8",
            "What is WinHTTP's stale-connection resend cost?",
            vec![
                net[0].clone(),
                sys("winhttp-retries", "bench-winhttp", "retry"),
            ],
            &["stale_resend"],
        ),
        measure(
            "m9",
            "How do inline and rt::work search compare at 117k and 1M entries?",
            vec![
                sys("inline", "bench-find", ""),
                sys("work", "bench-find", "work"),
            ],
            &["find_117k", "find_1m"],
        ),
        measure(
            "m10",
            "How do concurrent turns scale on a shared Client?",
            agent[1..4].to_vec(),
            &["many"],
        ),
        measure(
            "h3",
            "How do HTTP/3 and QUIC compare under loss?",
            protocol,
            &[
                "h3_cold",
                "h3_seq",
                "h3_conc",
                "loss_seq",
                "loss_big",
                "rebind_big",
            ],
        ),
    ]
}

fn exe(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
        .with_extension(std::env::consts::EXE_EXTENSION)
}

#[derive(Default)]
struct Outcome {
    metrics: Vec<(String, f64)>,
    snaps: Vec<(String, Snap)>,
    spawn_epoch_us: f64,
    stale_closed: Vec<usize>,
}

fn run_child(mut cmd: Command, case: &str) -> Result<Outcome, String> {
    let t = Instant::now();
    let spawn_epoch_us = bench::agent::epoch_us() as f64;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let mut input = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let cap = if case == "agent_soak" { 900 } else { 120 };
    let (done, stop) = mpsc::channel();
    let mut pid = child.id();
    let child = std::sync::Mutex::new(child);
    let mut out = Outcome {
        spawn_epoch_us,
        ..Outcome::default()
    };
    let (status, err, timed_out) = std::thread::scope(|scope| {
        let waiting = &child;
        let watchdog = scope.spawn(move || {
            if matches!(
                stop.recv_timeout(Duration::from_secs(cap)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                let _ = waiting.lock().expect("child").kill();
                true
            } else {
                false
            }
        });
        let error = scope.spawn(move || {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf);
            buf
        });
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            match key {
                "pid" => {
                    if let Ok(process) = value.parse() {
                        pid = process;
                    }
                }
                "mark" | "sync" | "sample" => {
                    if let Some(snap) = procinfo::snap(pid) {
                        out.snaps.push((value.to_owned(), snap));
                    }
                    if value == "stale" {
                        out.stale_closed.push(server::close_idle());
                    }
                    if key == "sync" && input.write_all(b"\n").is_err() {
                        break;
                    }
                }
                _ => {
                    if let Ok(number) = value.parse::<f64>()
                        && number.is_finite()
                    {
                        out.metrics.push((key.to_owned(), number));
                    }
                }
            }
        }
        drop(input);
        let _ = done.send(());
        let timed_out = watchdog.join().expect("watchdog");
        let status = child.lock().expect("child").wait();
        (status, error.join().expect("stderr reader"), timed_out)
    });
    if timed_out {
        return Err(format!("timed out after {cap}s: {}", err.trim()));
    }
    let status = status.map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(if status.code() == Some(2) {
            "unsupported".into()
        } else {
            format!("{status}: {}", err.trim())
        });
    }
    if case.ends_with("cold") || case == "noop" {
        out.metrics
            .push(("process_ms".into(), t.elapsed().as_secs_f64() * 1000.0));
    }
    Ok(out)
}

fn protocol_case(case: &str) -> Option<(&str, &str)> {
    let (prefix, scenario) = case.split_once('_')?;
    match prefix {
        "h3" | "loss" | "rebind" => Some(("h3", scenario)),
        "tls" => Some(("h2", scenario.strip_prefix("h2_")?)),
        _ => None,
    }
}

fn old_protocol_bin(bin: &str) -> Option<&str> {
    match bin {
        "bench-net" => Some("bench-net-proto"),
        "bench-net-winsock" => Some("bench-net-proto-winsock"),
        _ => None,
    }
}

fn command(options: &Options, s: &System, case: &str, url: &str) -> Option<Command> {
    let dir = if s.baseline {
        options.base.as_deref()?
    } else {
        &options.bin
    };
    let proto = protocol_case(case);
    let mut flavor = s.flavor;
    let mut name = s.bin;
    if s.baseline && case == "timers" {
        // The legacy child measured a concurrent batch of timer tasks.
        name = match name {
            "bench-rt" => "bench-rt-matched",
            _ => return None,
        };
        // Old main has no such child: `baseline/rt.rs` is built into the old workspace by the
        // baseline preparation step. A pair without its counterpart must not look measured.
        assert!(
            exe(dir, name).is_file(),
            "the paired timer row needs {} in {}: build old main with baseline/rt.rs as bench-rt-matched",
            name,
            dir.display()
        );
    }
    if let Some((version, _)) = proto
        && s.baseline
        && let Some(old) = old_protocol_bin(name)
        && exe(dir, old).is_file()
    {
        name = old;
        flavor = version;
    }
    let bin = exe(dir, name);
    let js = matches!(s.bin, "bun" | "node");
    let mut cmd = if js {
        let path = std::env::var_os("PATH")?;
        let executable = std::env::split_paths(&path)
            .map(|dir| exe(&dir, s.bin))
            .find(|bin| bin.is_file())?;
        let mut cmd = Command::new(executable);
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("js")
            .join(format!("{}.mjs", s.flavor));
        cmd.arg(script);
        if s.bin == "node" {
            cmd.env("NODE_TLS_REJECT_UNAUTHORIZED", "0");
        }
        cmd
    } else {
        if !bin.is_file() {
            return None;
        }
        Command::new(bin)
    };
    let idle = ((options.idle as f64 * options.scale).ceil() as u64).max(1);
    let soak = bench::scale(options.soak, options.scale);
    let child_case = if matches!(s.bin, "bench-quinn" | "bench-msquic" | "bench-reqwest-h3")
        || (s.baseline && proto.is_some() && name != s.bin)
    {
        let (version, scenario) = proto?;
        if name == s.bin && version != "h3" && s.flavor != version {
            return None;
        }
        scenario
    } else if case == "conc_loaded" {
        "conc"
    } else if s.baseline && case == "agent_idle" {
        "agent"
    } else {
        case
    };
    cmd.args([child_case, url, flavor]);
    if s.baseline {
        // fb6805d binaries read their original environment protocol.
        cmd.env("BENCH_SCALE", options.scale.to_string())
            .env("BENCH_IDLE_SECS", idle.to_string())
            .env("BENCH_AGENT_IDLE_SECS", idle.to_string())
            .env("BENCH_SOAK_TURNS", soak.to_string());
    } else {
        cmd.args([
            options.scale.to_string(),
            idle.to_string(),
            soak.to_string(),
        ]);
        if let Some(path) = &options.harness {
            cmd.arg(path);
        }
    }
    Some(cmd)
}

fn twins(group: &mut Group, options: &Options) {
    let originals = group.systems.len();
    for i in 0..originals {
        let s = &group.systems[i];
        let mut twin = s.clone();
        twin.twin_of = Some(i);
        if options.aa {
            twin.label.push_str("@aa");
            group.systems.push(twin.clone());
            twin.label.truncate(twin.label.len() - 3);
        }
        if options.base.as_ref().is_some_and(|p| {
            exe(p, twin.bin).is_file()
                || (twin.bin == "bench-rt" && exe(p, "bench-rt-matched").is_file())
                || old_protocol_bin(twin.bin).is_some_and(|bin| exe(p, bin).is_file())
        }) {
            twin.baseline = true;
            twin.label.push_str("@base");
            group.systems.push(twin);
        }
    }
}

fn shuffle(order: &mut [usize], seed: &mut u64) {
    for i in (1..order.len()).rev() {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        order.swap(i, *seed as usize % (i + 1));
    }
}

fn rows(out: Outcome, case: &str) -> Vec<(String, String, f64)> {
    if matches!(
        case,
        "agent" | "agent_soak" | "agent_loaded" | "agent_idle" | "agent_stale"
    ) {
        let mut derived = metrics::Rows::new();
        if case == "agent_soak" {
            metrics::soak_rows(&out, &mut derived);
        } else {
            metrics::session_rows(&out, &mut derived);
        }
        let mut rows: Vec<_> = derived
            .into_iter()
            .flat_map(|((row, metric), values)| {
                values
                    .into_iter()
                    .map(move |v| (row.to_owned(), metric.to_owned(), v))
            })
            .collect();
        // Keep per-child metrics and each raw process snapshot alongside the derived rows.
        rows.extend(out.snaps.iter().flat_map(|(name, s)| {
            [
                ("cpu_ms", s.cpu_ms),
                ("cycles", s.cycles),
                ("threads", s.threads),
                ("handles", s.handles),
                ("ws_kb", s.ws_kb),
                ("peak_ws_kb", s.peak_ws_kb),
                ("private_kb", s.private_kb),
                ("private_ws_kb", s.private_ws_kb),
                ("commit_kb", s.commit_kb),
                ("peak_commit_kb", s.peak_commit_kb),
                (
                    "live_thread_cswitch",
                    s.thread_cs.iter().map(|&(_, n)| n).sum::<u64>() as f64,
                ),
            ]
            .map(|(metric, value)| (format!("{case}/{name}"), metric.to_owned(), value))
        }));
        rows.extend(
            out.metrics
                .into_iter()
                .map(|(k, v)| (case.to_owned(), k, v)),
        );
        rows
    } else {
        out.metrics
            .into_iter()
            .map(|(k, v)| (case.to_owned(), k, v))
            .collect()
    }
}

fn paired_order(
    candidates: &[usize],
    systems: &[System],
    run: usize,
) -> impl Iterator<Item = usize> {
    candidates.iter().flat_map(move |&candidate| {
        let mut pair = vec![candidate];
        pair.extend(
            systems
                .iter()
                .enumerate()
                .filter_map(|(i, system)| (system.twin_of == Some(candidate)).then_some(i)),
        );
        if run % 2 == 1 {
            pair.reverse();
        }
        pair
    })
}

fn record_impaired_transfer(
    out: &mut Outcome,
    before: server::h3::TransferCounts,
    case: &str,
    loss_pct: u32,
) -> Result<(), String> {
    let after = server::h3::Origins::transfers();
    let h3 = after.h3 - before.h3;
    let tcp = after.tcp - before.tcp;
    let drops = after.drops - before.drops;
    let rebinds = after.rebinds - before.rebinds;
    let (metric, count, required) = if case == "rebind_big" {
        ("rebinds", rebinds, true)
    } else {
        ("packet_drops", drops, loss_pct != 0)
    };
    if h3 == 0 || tcp != 0 || (required && count == 0) {
        return Err(format!(
            "h3 requests={h3}, TCP requests={tcp}, packet drops={drops}, rebinds={rebinds}"
        ));
    }
    out.metrics.retain(|(key, _)| key != "h3_requests");
    out.metrics.extend([
        ("h3_requests".into(), h3 as f64),
        (metric.into(), count as f64),
    ]);
    Ok(())
}

fn collect(
    report: &mut Report,
    options: &Options,
    group: &Group,
    case: &str,
    url: &str,
    plain: &str,
) -> io::Result<usize> {
    let mut failed = 0;
    let mut tables = std::collections::BTreeMap::<String, Vec<Samples>>::new();
    let mut order: Vec<_> = group
        .systems
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.twin_of.is_none().then_some(i))
        .collect();
    let mut seed = 0x3c6e_f372_fe94_f82b;
    for run in 0..options.runs {
        shuffle(&mut order, &mut seed);
        for i in paired_order(&order, &group.systems, run) {
            let system = &group.systems[i];
            let target = if system.flavor == "cli-openai" {
                plain
            } else {
                url
            };
            let Some(cmd) = command(options, system, case, target) else {
                eprintln!("{} {case}: executable unavailable", system.label);
                continue;
            };
            let multiplexed = protocol_case(case).is_some();
            let before = server::h3::Origins::connections();
            let impaired = matches!(case, "loss_big" | "rebind_big");
            let transfers = impaired.then(server::h3::Origins::transfers);
            let stale = server::stale_drops();
            let load = if case == "conc_loaded" { 16 } else { 0 };
            match bench::with_load(load, || run_child(cmd, case)) {
                Ok(mut out) => {
                    if let Some(before) = transfers
                        && let Err(error) =
                            record_impaired_transfer(&mut out, before, case, options.loss_pct)
                    {
                        eprintln!("{} {case}: {error}", system.label);
                        failed += 1;
                        continue;
                    }
                    if case == "stale_resend" {
                        out.metrics
                            .push(("stale_drops".into(), (server::stale_drops() - stale) as f64));
                    }
                    if multiplexed {
                        let after = server::h3::Origins::connections();
                        out.metrics.extend([
                            ("tcp_conns".into(), (after.0 - before.0) as f64),
                            ("quic_conns".into(), (after.1 - before.1) as f64),
                        ]);
                    }
                    if matches!(case, "noop" | "json") {
                        let dir = if system.baseline {
                            options.base.as_deref().expect("base")
                        } else {
                            &options.bin
                        };
                        if let Ok(file) = exe(dir, system.bin).metadata() {
                            out.metrics.push(("image_bytes".into(), file.len() as f64));
                        }
                    }
                    for (row, metric, value) in
                        rows(out, case).into_iter().filter(|r| r.2.is_finite())
                    {
                        report.record(
                            group.name,
                            &row,
                            &system.label,
                            run + 1,
                            (&metric, value),
                        )?;
                        if row.contains('/') {
                            continue;
                        }
                        tables
                            .entry(row)
                            .or_insert_with(|| vec![Samples::new(); group.systems.len()])[i]
                            .entry(metric)
                            .or_default()
                            .insert(run, value);
                    }
                }
                Err(error) => {
                    eprintln!("{} {case}: {error}", system.label);
                    if error != "unsupported" {
                        failed += 1;
                    }
                }
            }
        }
    }
    if tables.is_empty() {
        report.rows(group.name, case, &group.systems, &[]);
    }
    for (row, samples) in tables {
        report.rows(group.name, &row, &group.systems, &samples);
    }
    Ok(failed)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(options) = Options::parse()? else {
        println!(
            "bench [--only GROUP[,GROUP…]] [--runs N] [--scale F] [--base DIR] [--aa]\n      [--bin DIR] [--harness PATH] [--systems NAME[,NAME…]] [--cases NAME[,NAME…]] [--loss-pct N] [--rebind-every N] [--idle-secs N] [--soak-turns N] [--out PATH] [--raw PATH]\nGroups: rt net ws startup agent h3 m1 m2 m3 m4 m5 m6 m7 m8 m9 m10"
        );
        return Ok(());
    };
    bench::foreground_speed();
    let groups = groups();
    for name in &options.only {
        if !groups.iter().any(|g| g.name == name) {
            return Err(format!("unknown group {name}").into());
        }
    }
    let mut report = Report::new(&options.raw, options.runs, options.scale)?;
    let (http, https) = server::start();
    let mut origins = None;
    let mut failed = 0;
    for mut group in groups
        .into_iter()
        .filter(|g| options.only.is_empty() || options.only.iter().any(|name| name == g.name))
    {
        group
            .systems
            .retain(|s| options.systems.is_empty() || options.systems.contains(&s.label));
        if group.systems.is_empty() {
            continue;
        }
        twins(&mut group, &options);
        report.group(group.name, group.question, &group.systems);
        if group.name == "m6" {
            report.markdown.push_str(concat!(
                "\nG6/M6: in the elevated job, run ",
                "`pwsh -File D:/.cache/claude/elevated/trace.ps1 -Etl idle.etl -Profiles CPU,Network bench.exe --only m6 --systems net --runs 1`. ",
                "Submit the job with `bash D:/.cache/claude/elevated/run.sh JOB.ps1`.\n\n",
                "G8: in the Linux VM, run ",
                "`strace -f -tt -o idle.strace bench --only m6 --systems cli --harness /path/to/harness --runs 1`.\n\n"
            ));
        }
        for case in group.cases {
            if !options.cases.is_empty() && !options.cases.iter().any(|name| name == case) {
                continue;
            }
            let url = if let Some((prefix, _)) = case.split_once('_')
                && (matches!(prefix, "h3" | "loss" | "rebind") || case.starts_with("tls_h2_"))
            {
                let origin = origins.get_or_insert_with(|| {
                    server::h3::Origins::start(options.loss_pct, options.rebind_every)
                });
                match prefix {
                    "loss" => &origin.loss,
                    "rebind" => &origin.rebind,
                    "h3" => &origin.direct,
                    _ => &origin.h2,
                }
            } else if case.starts_with("tls_") || matches!(group.name, "agent" | "m6") {
                &https
            } else {
                &http
            };
            failed += collect(&mut report, &options, &group, case, url, &http)?;
        }
    }
    print!("{}", report.finish(&options.out)?);
    if failed > 0 {
        return Err(format!("{failed} benchmark child run(s) failed").into());
    }
    Ok(())
}
