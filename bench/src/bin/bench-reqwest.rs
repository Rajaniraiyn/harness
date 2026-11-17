//! System under test: reqwest (hyper + rustls, default features) on tokio multi-thread.

use std::time::Instant;

use bench::{CONC_CLIENTS, Probe, Sizes, SseCounter, ns_since, percentiles, report};

/// GET `url`, drain the body; returns (time to headers ns, body bytes).
async fn get(client: &reqwest::Client, url: &str) -> (u64, usize) {
    let t = Instant::now();
    let mut res = client.get(url).send().await.expect("send");
    assert!(res.status().is_success(), "status {}", res.status());
    let ttfb = ns_since(t);
    let mut n = 0;
    while let Some(chunk) = res.chunk().await.expect("body") {
        n += chunk.len();
    }
    (ttfb, n)
}

async fn sse(client: &reqwest::Client, url: &str) -> usize {
    let mut res = client.get(url).send().await.expect("send");
    let mut counter = SseCounter::default();
    while let Some(chunk) = res.chunk().await.expect("body") {
        counter.feed(&chunk);
    }
    counter.events
}

fn main() {
    let args = bench::Args::parse();
    let sizes = Sizes::from_env();
    let base = args.arg;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");
    runtime.block_on(async {
        match args.scenario.as_str() {
            "noop" => {}
            "seq" => {
                let url = format!("{base}/small");
                get(&client, &url).await;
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
                        tokio::spawn(async move {
                            for _ in 0..per {
                                get(&c, &u).await;
                            }
                        })
                    })
                    .collect();
                for j in joins {
                    j.await.expect("task");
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
