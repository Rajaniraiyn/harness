//! System under test: `net` (OS-native HTTP: `WinHTTP` / `NSURLSession` / libcurl / `HttpEngine`) on `rt`.

use std::future::poll_fn;
use std::pin::Pin;
use std::time::Instant;

use bench::{CONC_CLIENTS, Probe, Sizes, ns_since, percentiles, report};
use futures_core::Stream;

/// GET `url`, drain the body; returns (time to headers ns, body bytes).
async fn get(client: &net::Client, url: &str) -> (u64, usize) {
    let t = Instant::now();
    let res = client.send(net::Request::get(url)).await.expect("send");
    assert!(res.status.is_success(), "status {}", res.status);
    let ttfb = ns_since(t);
    let mut body = res.body;
    let mut n = 0;
    while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
        n += chunk.expect("body").len();
    }
    (ttfb, n)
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

fn main() {
    let args = bench::Args::parse();
    let sizes = Sizes::from_env();
    let base = args.arg;
    let runtime = rt::Runtime::new();
    let client = net::Client::new().expect("client");
    runtime.block_on(async {
        match args.scenario.as_str() {
            "noop" => {}
            "seq" => {
                let url = format!("{base}/small");
                get(&client, &url).await; // connect
                let mut lat = Vec::with_capacity(sizes.seq);
                let p = Probe::start();
                for _ in 0..sizes.seq {
                    let t = Instant::now();
                    get(&client, &url).await;
                    lat.push(ns_since(t) / 1000);
                }
                p.finish(sizes.seq);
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
                let p = Probe::start();
                let n = sse(&client, &format!("{base}/sse")).await;
                assert_eq!(n, bench::SSE_EVENTS, "event count");
                p.finish(n);
            }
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
