//! The `h3` group: h1 vs h2 vs h3 per client against one loopback origin, plus the
//! lossy / rebinding UDP fronts. The server is `bench-h3-server` (side workspace
//! `h3/`: quinn + h3 on UDP, hyper h1 + h2 on TCP, same port), run as a child for the
//! driver's lifetime; it exits when its stdin (held here) closes.

use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use super::{Group, System, control, exe, sys};

/// Base URLs of the running `bench-h3-server` (empty when it could not start, so
/// every `h3` column fails instead of the whole driver).
pub(crate) struct Bases {
    direct: String,
    loss: String,
    rebind: String,
    _child: Option<Child>,
}

impl Bases {
    pub(crate) fn start(dir: &Path) -> Self {
        let none = || Self {
            direct: String::new(),
            loss: String::new(),
            rebind: String::new(),
            _child: None,
        };
        let Ok(mut child) = Command::new(exe(dir, "bench-h3-server"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
        else {
            eprintln!("bench-h3-server did not start: h3 columns will fail");
            return none();
        };
        let mut ports = std::collections::HashMap::new();
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines().map_while(Result::ok).take(3) {
                if let Some((k, v)) = line.split_once(' ') {
                    ports.insert(k.to_owned(), format!("https://127.0.0.1:{v}"));
                }
            }
        }
        let mut get = |k: &str| ports.remove(k).unwrap_or_default();
        Self {
            direct: get("direct"),
            loss: get("loss"),
            rebind: get("rebind"),
            _child: Some(child),
        }
    }

    /// The base URL for an `h3` scenario (`loss_*` / `rebind_*` go through a front).
    pub(crate) fn arg(&self, scenario: &str) -> &str {
        if scenario.starts_with("loss_") {
            &self.loss
        } else if scenario.starts_with("rebind_") {
            &self.rebind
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
            sys("native-h2", net, "native-h2"),
            sys("nativeb-h2", net, "nativeb-h2"),
            sys("native-h1", net, "native-h1"),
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
            ("sse", plain, None),
            ("handshake", skip(true, true, false), None),
            ("loss_conc", skip(false, false, false), None),
            ("loss_big", skip(false, false, false), None),
            ("rebind_big", skip(false, false, true), None),
        ],
    }
}

pub(crate) const LEGEND: &str = r"
h3: one origin (`bench-h3-server`: quinn + h3 on UDP, hyper h1 / h2 on TCP, rustls,
self-signed cert, same port) and one client per column with the protocol forced: `net-*`
= `net` (WinHTTP) with `HttpVersionPref::Http1` / default `Auto` (ALPN h2) / `h3_hint(origin)`;
`native-*` = `net` with `Transport::Native` (own h1 / h2 framing, SChannel; Windows),
`nativeb-h2` = plus `TlsRecords::Bcrypt`;
`winhttp-*` = raw synchronous WinHTTP with `ENABLE_HTTP_PROTOCOL` = 0 / HTTP2 / HTTP2|HTTP3;
`msquic-h3` = MsQuic (SChannel + BCrypt, built from source) + `h3` crate via `h3-msquic-async`;
`quinn-h3` = quinn + h3 + rustls, 0-RTT on reconnect; `reqwest-*` = reqwest 0.13 `http1_only` /
default / `http3_prior_knowledge` (`reqwest_unstable`); `quinn-1rtt`* = no 0-RTT (handshake
only); `quinn-migrate`* = `Endpoint::rebind` to a new UDP socket every 2 MiB of body (active
client migration; `big` / `rebind_big` only, `migrations` = count). `proto` = protocol of the
last response (1 / 2 / 3: verifies nothing fell back). `handshake` = `?close` on every GET
(h1 `Connection: close`, h2 / h3 server GOAWAY), so each GET is a new connection (session
resumption / 0-RTT where the client does it; `zero_rtt` = connections that sent early data).
`loss_*` = through a UDP relay dropping `BENCH_LOSS_PCT` (2) % of datagrams each way; its TCP
relay is lossless (userspace cannot drop TCP segments), so h2 rows there are a no-loss
reference, not a HoL comparison. `rebind_big` = through a relay that moves its upstream UDP
socket to a new source port every `BENCH_REBIND_EVERY` (400) client datagrams (NAT rebinding
as the server sees it) and cuts TCP connections after 1 MiB (what a rebinding does to TCP):
h2 columns are expected to fail there.
";
