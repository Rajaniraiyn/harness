//! The `h3` group: h1 vs h2 vs h3 per client against one loopback origin, plus the
//! lossy / rebinding UDP fronts. The server is `bench-h3-server` (side workspace
//! `h3/`: quinn + h3 on UDP, hyper h1 + h2 on TCP, same port), run as a child for the
//! driver's lifetime; it exits when its stdin (held here) closes.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::{Group, System, control, exe, sys};

/// The fronts the server announces at startup, one `<name> <port>` line each.
const FRONTS: [&str; 4] = ["direct", "loss", "rebind", "delay"];
/// How long the server gets to announce them all.
const STARTUP: Duration = Duration::from_secs(5);
/// How long a `stats` answer may take.
const STATS: Duration = Duration::from_secs(2);

/// Base URLs of the running `bench-h3-server`. Started only when an `h3`
/// group runs; a server that does not start or announce every front ends
/// the driver with the reason (a stale or broken setup must not produce
/// numbers, nor hang).
pub(crate) struct Bases {
    direct: String,
    loss: String,
    rebind: String,
    delay: String,
    /// The server's stdin, and its stdout lines (read by a thread: std has
    /// no pipe read with a deadline): `stats` → `stats <tcp> <quic>`.
    stats: Mutex<(ChildStdin, Receiver<String>)>,
    _child: Child,
}

/// End the driver: the h3 server cannot serve this run.
fn fail(child: Option<&mut Child>, why: &str) -> ! {
    if let Some(c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }
    eprintln!("bench-h3-server: {why} (a stale or broken build? rebuild bench/h3)");
    std::process::exit(1);
}

impl Bases {
    pub(crate) fn start(dir: &Path) -> Self {
        let mut child = Command::new(exe(dir, "bench-h3-server"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|e| fail(None, &format!("did not start: {e}")));
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            fail(Some(&mut child), "no stdin / stdout pipe");
        };
        // The thread owns stdout for the server's lifetime; it ends at EOF
        // (the server exits when its stdin, held here, closes).
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        let deadline = Instant::now() + STARTUP;
        let mut ports: [Option<String>; 4] = Default::default();
        while ports.iter().any(Option::is_none) {
            let missing = || {
                let names: Vec<&str> = FRONTS
                    .iter()
                    .zip(&ports)
                    .filter(|(_, p)| p.is_none())
                    .map(|(n, _)| *n)
                    .collect();
                names.join(", ")
            };
            let line = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => {
                    fail(Some(&mut child), &format!("no {} front within {STARTUP:?}", missing()));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    fail(Some(&mut child), &format!("exited before announcing {}", missing()));
                }
            };
            let front = line.trim().split_once(' ').and_then(|(k, v)| {
                let i = FRONTS.iter().position(|f| *f == k)?;
                v.parse::<u16>().ok().filter(|&p| p != 0).map(|p| (i, p))
            });
            let Some((i, port)) = front.filter(|&(i, _)| ports[i].is_none()) else {
                fail(Some(&mut child), &format!("unexpected startup line {line:?}"));
            };
            ports[i] = Some(format!("https://127.0.0.1:{port}"));
        }
        let [direct, loss, rebind, delay] = ports.map(Option::unwrap_or_default);
        Self {
            direct,
            loss,
            rebind,
            delay,
            stats: Mutex::new((stdin, rx)),
            _child: child,
        }
    }

    /// Connections the server has accepted so far: (TCP, QUIC).
    pub(crate) fn conns(&self) -> Option<(f64, f64)> {
        let mut g = self.stats.lock().ok()?;
        let (stdin, lines) = &mut *g;
        stdin.write_all(b"stats\n").ok()?;
        stdin.flush().ok()?;
        let line = lines.recv_timeout(STATS).ok()?;
        let mut it = line.trim().strip_prefix("stats ")?.split(' ');
        Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
    }

    /// The base URL for an `h3` scenario (`loss_*` / `rebind_*` go through a front).
    pub(crate) fn arg(&self, scenario: &str) -> &str {
        if scenario.starts_with("loss_") {
            &self.loss
        } else if scenario.starts_with("rebind_") {
            &self.rebind
        } else if scenario.starts_with("delay_") {
            &self.delay
        } else {
            &self.direct
        }
    }
}

/// Single-protocol columns that only make sense on some rows.
const H1: &[&str] = &["net-h1", "native-h1", "winhttp-h1", "reqwest-h1"];
const ONLY_HANDSHAKE: &str = "quinn-1rtt";
const ONLY_BIG: &str = "quinn-migrate";

pub(crate) fn group() -> Group {
    // `BENCH_H3_NET_BIN`: a `bench-net-proto` built elsewhere (e.g. against a pinned `net`).
    let net: &'static str =
        std::env::var("BENCH_H3_NET_BIN").map_or("bench-net-proto", |s| String::leak(s));
    let mut systems: Vec<System> = vec![sys("net-h3", net, "h3")];
    systems.extend([sys("net-h2", net, "h2"), sys("net-h1", net, "h1")]);
    if cfg!(windows) {
        systems.extend([
            sys("native-h3", "bench-net-proto-winsock", "h3"),
            sys("native-h2", "bench-net-proto-winsock", "h2"),
            sys("native-h1", "bench-net-proto-winsock", "h1"),
            sys("winhttp-h3", "bench-winhttp-proto", "h3"),
            sys("winhttp-h2", "bench-winhttp-proto", "h2"),
            sys("winhttp-h1", "bench-winhttp-proto", "h1"),
            sys("msquic-h3", "bench-msquic", ""),
        ]);
    }
    systems.extend([
        sys("quinn-h3", "bench-quinn", ""),
        sys("reqwest-h3", "bench-reqwest-h3", "h3"),
        sys("reqwest-h2", "bench-reqwest-h3", "h2"),
        sys("reqwest-h1", "bench-reqwest-h3", "h1"),
        control("quinn-1rtt", "bench-quinn", "1rtt"),
        control("quinn-migrate", "bench-quinn", "migrate"),
    ]);
    // Leaked once per driver run: `Group` wants `&'static [&'static str]` skip lists.
    let skip = |keep_h1: bool, keep_handshake: bool, keep_big: bool| -> &'static [&'static str] {
        let mut v: Vec<&'static str> = Vec::new();
        if !keep_h1 {
            v.extend(H1);
        }
        if !keep_handshake {
            v.push(ONLY_HANDSHAKE);
        }
        if !keep_big {
            v.push(ONLY_BIG);
        }
        Vec::leak(v)
    };
    let plain = skip(true, false, false);
    Group {
        name: "h3",
        systems,
        scenarios: vec![
            ("cold", plain, Some(12)),
            ("seq", plain, None),
            ("conc", plain, None),
            ("big", skip(true, false, true), None),
            ("burst", plain, None),
            ("up1m", plain, None),
            ("up10m", plain, None),
            ("sse", plain, None),
            ("handshake", skip(true, true, false), None),
            ("loss_conc", skip(false, false, false), None),
            ("loss_big", skip(false, false, false), None),
            ("rebind_big", skip(false, false, true), None),
            ("delay_big", skip(false, false, true), None),
            ("delay_up10m", skip(false, false, true), None),
        ],
    }
}

pub(crate) const LEGEND: &str = r"
h3: one origin (`bench-h3-server`: quinn + h3 on UDP, hyper h1 / h2 on TCP, rustls,
self-signed cert, same port) and one client per column with the protocol forced: `net-*`
= `net` (WinHTTP) with `HttpVersionPref::Http1` / default `Auto` (ALPN h2) / `h3_hint(origin)`;
`native-*` = `net` built with `winsock-transport` (own h1 / h2 framing, SChannel;
own QUIC + HTTP/3 over Winsock UDP with SChannel's QUIC TLS; Windows);
`winhttp-*` = raw synchronous WinHTTP with `ENABLE_HTTP_PROTOCOL` = 0 / HTTP2 / HTTP2|HTTP3;
`msquic-h3` = MsQuic (SChannel + BCrypt, built from source) + `h3` crate via `h3-msquic-async`;
`quinn-h3` = quinn + h3 + rustls, 0-RTT on reconnect; `reqwest-*` = reqwest 0.13 `http1_only` /
default / `http3_prior_knowledge` (`reqwest_unstable`); `quinn-1rtt`* = no 0-RTT (handshake
only); `quinn-migrate`* = `Endpoint::rebind` to a new UDP socket every 2 MiB of body (active
client migration; `big` / `rebind_big` only, `migrations` = count). `proto` = protocol of the
last response (1 / 2 / 3: verifies nothing fell back). `handshake` = `?close` on every GET
(h1 `Connection: close`, h2 / h3 server GOAWAY), so each GET is a new connection (session
resumption / 0-RTT where the client does it; `zero_rtt` = connections that sent early data).
`burst` = 40 rounds of 64 concurrent GETs, 50 ms idle between rounds (`p50/p99_lat_us` =
one round, first request to last response; ops = requests); `up1m` / `up10m` = sequential
POSTs of 1 MiB (50) / 10 MiB (10) to `/upload`, which answers the byte count it read (one
warm-up POST first; `lat_us` per POST). `tcp_conns` / `quic_conns` = connections the server
accepted while that run's process lived (counted by the server, warm-up included).
`peak_commit_kb` = peak private commit (Windows `PeakPagefileUsage`).
`loss_*` = through a UDP relay dropping `BENCH_LOSS_PCT` (2) % of datagrams each way; its TCP
relay is lossless (userspace cannot drop TCP segments), so h2 rows there are a no-loss
reference, not a HoL comparison (docs/DECISIONS.md §7). `rebind_big` = through a relay
that moves its upstream UDP socket to a new source port every `BENCH_REBIND_EVERY` (400)
client datagrams (NAT rebinding as the server sees it) and cuts TCP connections after 1 MiB (what a rebinding does to TCP):
h2 columns are expected to fail there.
";
