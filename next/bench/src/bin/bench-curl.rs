//! Control: the curl CLI as an external process (Windows: in-box
//! `System32\curl.exe`, `SChannel` over its own sockets, HTTP/1.1). One invocation per run:
//! `seq` / `handshake` / `big` glob one URL into N sequential transfers on one process,
//! `conc` adds `--parallel --parallel-max 64`. Metrics are the curl process's (CPU, peak
//! RSS: Windows only) and its `-w` timings: `connect_us` = TCP, `tls_us` = TLS handshake
//! (`time_appconnect - time_connect`). Flavor `norevoke` adds `--ssl-no-revoke`.

use std::process::{Command, Stdio};
use std::time::Instant;

use bench::{BIG_LEN, CONC_CLIENTS, Sizes, percentiles, report};

const CURL: &str = if cfg!(windows) {
    r"C:\Windows\System32\curl.exe"
} else {
    "curl"
};

/// Run curl over `n` transfers of `url` (globbed when `n > 1`); returns per-transfer
/// `(connect, appconnect, total)` seconds. Reports process-level metrics for `ops`.
fn curl(url: &str, n: usize, extra: &[&str], flavor: &str) -> Vec<[f64; 3]> {
    let url = if n > 1 {
        format!("{url}?[1-{n}]")
    } else {
        url.to_owned()
    };
    let mut cmd = Command::new(CURL);
    cmd.args(["-s", "-S", "-k", "--fail", "--out-null"])
        .args(["-w", "%{time_connect} %{time_appconnect} %{time_total}\\n"])
        .args(extra)
        .arg(&url)
        .stdout(Stdio::piped());
    if flavor == "norevoke" {
        cmd.arg("--ssl-no-revoke");
    }
    let t = Instant::now();
    let mut child = cmd.spawn().expect("spawn curl");
    let out = std::io::read_to_string(child.stdout.take().expect("stdout")).expect("stdout");
    let status = child.wait().expect("wait");
    let wall = t.elapsed();
    assert!(status.success(), "curl: {status}");
    let rows: Vec<[f64; 3]> = out
        .lines()
        .map(|l| {
            let mut v = l.split(' ').map(|x| x.parse().expect("timing"));
            [0; 3].map(|_| v.next().expect("3 timings"))
        })
        .collect();
    assert_eq!(rows.len(), n, "transfers");
    report("wall_ms", wall.as_secs_f64() * 1e3);
    report("ops_s", n as f64 / wall.as_secs_f64());
    #[cfg(windows)]
    {
        let (cpu, peak) = bench::sys::child_usage(&child);
        report("cpu_ms", cpu.as_secs_f64() * 1e3);
        report("cpu_ns_op", cpu.as_nanos() as f64 / n as f64);
        report("peak_rss_kb", (peak / 1024) as f64);
    }
    rows
}

/// Report p50/p99 total latency, TCP connect and TLS handshake (µs) over `rows`.
fn timings(rows: &[[f64; 3]]) {
    let us = |i: usize| -> Vec<u64> { rows.iter().map(|r| (r[i] * 1e6) as u64).collect() };
    percentiles("lat_us", &mut us(2));
    // `time_connect` is cumulative from the start of the transfer; 0 = reused connection.
    let mut connect: Vec<u64> = us(0).into_iter().filter(|&c| c > 0).collect();
    percentiles("connect_us", &mut connect);
    let mut tls: Vec<u64> = rows
        .iter()
        .filter(|r| r[1] > 0.0)
        .map(|r| ((r[1] - r[0]) * 1e6) as u64)
        .collect();
    percentiles("tls_us", &mut tls);
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let sizes = Sizes::from_args();
    let (base, flavor) = (&args.arg, args.flavor.as_str());
    let small = format!("{base}/small");
    let parallel = CONC_CLIENTS.to_string();
    match args.scenario.as_str() {
        "noop" => {
            let ok = Command::new(CURL).arg("-V").stdout(Stdio::null()).status();
            assert!(ok.is_ok_and(|s| s.success()), "curl -V");
        }
        "h2_cold" | "h3_cold" if matches!(flavor, "race" | "alt-svc") => {
            alternate_protocol(&small, flavor);
        }
        "cold" => {
            let rows = curl(&small, 1, &[], flavor);
            report("main_ms", t0.elapsed().as_secs_f64() * 1e3);
            timings(&rows);
        }
        "seq" => timings(&curl(&small, sizes.seq, &[], flavor)),
        "handshake" => timings(&curl(
            &small,
            sizes.handshake,
            &["-H", "Connection: close"],
            flavor,
        )),
        "conc" => timings(&curl(
            &small,
            sizes.conc,
            &["-Z", "--parallel-immediate", "--parallel-max", &parallel],
            flavor,
        )),
        "big" => {
            let t = Instant::now();
            curl(&format!("{base}/big"), sizes.big, &[], flavor);
            let mb = (sizes.big * BIG_LEN) as f64 / 1e6;
            report("mb_s", mb / t.elapsed().as_secs_f64());
        }
        other => bench::unsupported(other),
    }
}

fn alternate_protocol(url: &str, flavor: &str) {
    let flag = if flavor == "race" {
        "--http3"
    } else {
        "--http2"
    };
    let mut command = Command::new(CURL);
    command.args([
        "--silent",
        "--show-error",
        "--insecure",
        "--fail",
        "--max-time",
        "20",
        "--out-null",
        flag,
    ]);
    if flavor == "alt-svc" {
        command.args(["--alt-svc", ""]);
    }
    let output = command
        .args([
            "--write-out",
            "%{http_version} %{time_starttransfer} %{time_total}",
            url,
        ])
        .output()
        .expect("run curl");
    if output.status.code() == Some(2) || output.status.code() == Some(4) {
        bench::unsupported("curl build lacks the requested protocol");
    }
    assert!(
        output.status.success(),
        "curl: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = String::from_utf8(output.stdout).expect("curl timings");
    let mut fields = output.split_ascii_whitespace();
    let mut field = || {
        fields
            .next()
            .expect("curl field")
            .parse::<f64>()
            .expect("curl number")
    };
    report("proto", field().floor());
    report("ttfb_ms", field() * 1000.0);
    report("wall_ms", field() * 1000.0);
}
