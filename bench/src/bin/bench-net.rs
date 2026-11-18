//! System under test: `net` (OS-native HTTP: `WinHTTP` / `NSURLSession` / libcurl / `HttpEngine`) on `rt`.
//! Flavor `native` (Windows): `net::Transport::Native`; `native-bcrypt` adds
//! `TlsRecords::Bcrypt` (option B record layer).

use std::future::poll_fn;
use std::pin::Pin;
use std::time::Instant;

use bench::{CLOSE, CONC_CLIENTS, Probe, Sizes, ns_since, percentiles, report};
use futures_core::Stream;

/// Send `req`, drain the body; returns (time to headers ns, body bytes).
async fn send(client: &net::Client, req: net::Request) -> (u64, usize) {
    let t = Instant::now();
    let res = client.send(req).await.expect("send");
    assert!(res.status.is_success(), "status {}", res.status);
    let ttfb = ns_since(t);
    let mut body = res.body;
    let mut n = 0;
    while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
        n += chunk.expect("body").len();
    }
    (ttfb, n)
}

async fn get(client: &net::Client, url: &str) -> (u64, usize) {
    send(client, net::Request::get(url)).await
}

async fn sse(client: &net::Client, url: &str) -> usize {
    let res = client.send(net::Request::get(url)).await.expect("send");
    let mut events = res.events();
    let mut n = 0;
    while let Some(ev) = poll_fn(|cx| Pin::new(&mut events).poll_next(cx)).await {
        std::hint::black_box(ev.expect("event"));
        n += 1;
    }
    n
}

/// `n` WebSocket echo round trips of [`bench::WS_MSG`].
async fn ws(client: &net::Client, url: &str, n: usize) {
    let ws = client
        .connect_ws(net::Request::get(url))
        .await
        .expect("connect_ws");
    let msg = net::WsMessage::binary(bench::WS_MSG); // static: clones never allocate
    bench::ws_rounds(n, async || {
        ws.send(msg.clone()).await.expect("ws send");
        assert_eq!(ws.recv().await.expect("ws recv"), msg, "echo");
    })
    .await;
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let sizes = Sizes::from_env();
    let base = args.arg;
    let runtime = rt::Runtime::new();
    // Direct connections, like the baselines (`no_proxy()` / `proxy(None)`):
    // system proxy resolution (WPAD / PAC) is a per-request OS cost they skip.
    // Self-signed loopback cert: verification skipped by every system.
    let builder = net::Client::builder()
        .proxy(net::ProxyOptions::None)
        .insecure_skip_verify(true);
    // Flavor `native` (Windows): net's own HTTP/1.1 / HTTP/2 / WebSocket
    // framing over Winsock + SChannel instead of WinHTTP.
    #[cfg(windows)]
    let builder = match args.flavor.as_str() {
        "native" => builder.windows_transport(net::Transport::Native),
        "native-bcrypt" => builder
            .windows_transport(net::Transport::Native)
            .windows_tls_records(net::TlsRecords::Bcrypt),
        _ => builder,
    };
    let client = builder.build().expect("client");
    runtime.block_on(async {
        match args.scenario.as_str() {
            "noop" => {}
            "cold" => bench::report_cold(t0, get(&client, &format!("{base}/small")).await.1),
            "seq" | "handshake" => {
                let mut req = net::Request::get(format!("{base}/small"));
                let mut n = sizes.seq;
                if args.scenario == "handshake" {
                    req = req.header(CLOSE.0, CLOSE.1);
                    n = sizes.handshake;
                }
                send(&client, req.clone()).await; // connect
                let mut lat = Vec::with_capacity(n);
                let p = Probe::start();
                for _ in 0..n {
                    let t = Instant::now();
                    send(&client, req.clone()).await;
                    lat.push(ns_since(t) / 1000);
                }
                p.finish(n);
                percentiles("lat_us", &mut lat);
            }
            "conc" => {
                let url = format!("{base}/small");
                let per = sizes.conc / CONC_CLIENTS;
                let p = Probe::start();
                let joins: Vec<_> = (0..CONC_CLIENTS)
                    .map(|_| {
                        let (c, u) = (client.clone(), url.clone());
                        rt::spawn(async move {
                            for _ in 0..per {
                                get(&c, &u).await;
                            }
                        })
                    })
                    .collect();
                for j in joins {
                    j.await;
                }
                p.finish(per * CONC_CLIENTS);
            }
            "big" => {
                let url = format!("{base}/big");
                let p = Probe::start();
                let mut bytes = 0;
                for _ in 0..sizes.big {
                    bytes += get(&client, &url).await.1;
                }
                assert_eq!(bytes, sizes.big * bench::BIG_LEN, "short body");
                report("mb_s", bytes as f64 / 1e6 / p.elapsed().as_secs_f64());
                p.finish(sizes.big);
            }
            "sse" => {
                get(&client, &format!("{base}/small")).await; // warm-up: cold has its own row
                let p = Probe::start();
                let n = sse(&client, &format!("{base}/sse")).await;
                assert_eq!(n, bench::SSE_EVENTS, "event count");
                p.finish(n);
            }
            "ws" => ws(&client, &format!("{base}/ws"), sizes.ws).await,
            "ttfb" => {
                let (cold, _) = get(&client, &base).await;
                report("cold_ms", cold as f64 / 1e6);
                let mut warm = Vec::new();
                for _ in 0..10 {
                    warm.push(get(&client, &base).await.0 / 1000);
                }
                percentiles("warm_us", &mut warm);
            }
            other => bench::unsupported(other),
        }
    });
}
