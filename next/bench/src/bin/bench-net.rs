//! System under test: the SDK HTTP, SSE and WebSocket client.

use std::time::Instant;

use bench::{CONC_CLIENTS, Probe, Sizes, ns_since, percentiles, report};
use futures_executor::ThreadPool;
use futures_util::task::SpawnExt;
use harness::next;

/// Send `req`, drain the body; returns (time to headers ns, body bytes).
async fn send(client: &net::Client, req: net::Request) -> (u64, usize, net::Version) {
    let t = Instant::now();
    let res = client.send(req).await.expect("send");
    assert!(res.status.is_success(), "status {}", res.status);
    let ttfb = ns_since(t);
    let mut body = res.body;
    let mut n = 0;
    while let Some(chunk) = next(&mut body).await {
        n += chunk.expect("body").len();
    }
    (ttfb, n, res.version)
}

fn protocol(version: net::Version) -> f64 {
    match version {
        net::Version::Http1 => 1.0,
        net::Version::Http2 => 2.0,
        net::Version::Http3 => 3.0,
        _ => 0.0,
    }
}

async fn get(client: &net::Client, url: &str) -> (u64, usize, net::Version) {
    send(client, net::Request::get(url).expect("url")).await
}

async fn sse(client: &net::Client, url: &str) -> usize {
    let res = client
        .send(net::Request::get(url).expect("url"))
        .await
        .expect("send");
    let mut events = net::sse::events(res).expect("SSE head");
    let mut n = 0;
    while let Some(ev) = next(&mut events).await {
        std::hint::black_box(ev.expect("event"));
        n += 1;
    }
    n
}

/// `n` WebSocket echo round trips of [`bench::WS_MSG`].
async fn ws(client: &net::Client, url: &str, n: usize) {
    let mut ws = client
        .websocket(net::Request::get(url).expect("url"))
        .await
        .expect("websocket");
    let msg = net::ws::Message::Binary(net::Bytes::from_static(bench::WS_MSG)); // static: clones never allocate
    bench::ws_rounds(n, async || {
        ws.send(msg.clone()).await.expect("ws send");
        assert_eq!(
            next(&mut ws).await.expect("message").expect("ws recv"),
            msg,
            "echo"
        );
    })
    .await;
}

/// The `agent` scenarios' adapter.
struct Agent<'a>(&'a net::Client);

impl bench::agent::Client for Agent<'_> {
    async fn stream(
        &self,
        url: String,
        mut turn: bench::agent::Turn,
    ) -> Result<bench::agent::Turn, String> {
        let req = net::Request::post(url.as_str(), bench::agent::body())
            .expect("url")
            .header("content-type", "application/json")
            .expect("valid header")
            .header("accept", "text/event-stream")
            .expect("valid header");
        let res = self.0.send(req).await.map_err(|e| e.to_string())?;
        if !res.status.is_success() {
            return Err(format!("status {}", res.status));
        }
        let mut events = net::sse::events(res).map_err(|e| e.to_string())?;
        while let Some(ev) = next(&mut events).await {
            turn.on_event(ev.map_err(|e| e.to_string())?.data.as_bytes());
        }
        Ok(turn)
    }

    async fn get(&self, url: String) -> Result<usize, String> {
        let res = self
            .0
            .send(net::Request::get(url.as_str()).expect("url"))
            .await
            .map_err(|e| e.to_string())?;
        let mut body = res.body;
        let mut n = 0;
        while let Some(chunk) = next(&mut body).await {
            n += chunk.map_err(|e| e.to_string())?.len();
        }
        Ok(n)
    }

    async fn ws_cycle(&self, url: String) -> Option<Result<(), String>> {
        let run = async {
            let url = url
                .replacen("wss://", "https://", 1)
                .replacen("ws://", "http://", 1);
            let mut ws = self
                .0
                .websocket(net::Request::get(url.as_str()).expect("url"))
                .await
                .map_err(|e| e.to_string())?;
            let msg = net::ws::Message::Binary(net::Bytes::from_static(bench::WS_MSG));
            for _ in 0..bench::agent::WS_ROUNDS {
                ws.send(msg.clone()).await.map_err(|e| e.to_string())?;
                if next(&mut ws)
                    .await
                    .ok_or("WebSocket ended")?
                    .map_err(|e| e.to_string())?
                    != msg
                {
                    return Err("bad echo".to_owned());
                }
            }
            ws.send(net::ws::Message::Close(None))
                .await
                .map_err(|e| e.to_string())
        };
        Some(run.await)
    }
}

async fn stale_resend(client: &net::Client, base: &str, n: usize) {
    let stale = format!("{base}/stale");
    let small = format!("{base}/small");
    let mut ok = 0;
    let p = Probe::start();
    for _ in 0..n {
        get(client, &stale).await;
        let req = net::Request::get(small.as_str()).expect("url");
        if let Ok(mut response) = client.send(req).await
            && let Some(Ok(chunk)) = next(&mut response.body).await
        {
            ok += usize::from(chunk.as_ref() == bench::SMALL_BODY);
            while next(&mut response.body).await.is_some() {}
        }
    }
    p.finish(n);
    report("resend_ok", ok as f64 / n as f64);
}

#[expect(
    clippy::too_many_lines,
    reason = "one scenario table, split by scenario name"
)]
fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let sizes = Sizes::from_args();
    let base = args.arg;
    rt::block_on(async {
        if args.scenario == "noop" {
            return;
        }
        let mut config = net::Config::default();
        config.proxy = net::Proxy::None;
        if args.flavor == "high" {
            config.qos = rt::Qos::Interactive;
        }
        #[cfg(net_test_tls)]
        {
            config.insecure_tls = base.starts_with("https://127.0.0.1:");
        }
        let client = net::Client::new(config).expect("client");
        if matches!(
            args.scenario.as_str(),
            "agent" | "agent_soak" | "agent_stale" | "agent_idle"
        ) {
            let agent = Agent(&client);
            bench::agent::run(t0, &args.scenario, &base, &agent, rt::sleep).await;
            return;
        }
        let scenario = args
            .scenario
            .strip_prefix("h3_")
            .or_else(|| args.scenario.strip_prefix("loss_"))
            .or_else(|| args.scenario.strip_prefix("rebind_"))
            .or_else(|| args.scenario.strip_prefix("h2_"))
            .unwrap_or(&args.scenario);
        match scenario {
            "cold" => {
                let (head, bytes, version) = get(&client, &format!("{base}/small")).await;
                bench::report_cold(t0, bytes);
                report("ttfb_ms", head as f64 / 1e6);
                report("proto", protocol(version));
            }
            "seq" | "handshake" => {
                let closing = args.scenario == "handshake";
                let query = if closing { "?close=1" } else { "" };
                let url = format!("{base}/small{query}");
                let req = || net::Request::get(url.as_str()).expect("url");
                let n = if closing { sizes.handshake } else { sizes.seq };
                let mut lat = Vec::with_capacity(n);
                let p = Probe::start();
                let mut h3 = 0;
                for _ in 0..n {
                    let t = Instant::now();
                    h3 += usize::from(send(&client, req()).await.2 == net::Version::Http3);
                    lat.push(ns_since(t) / 1000);
                }
                p.finish(n);
                percentiles("lat_us", &mut lat);
                report("h3_requests", h3 as f64);
            }
            "conc" => {
                let url = format!("{base}/small");
                let per = (sizes.conc / CONC_CLIENTS).max(1);
                // The SDK has no runtime and spawns nothing: the embedder's multi-thread
                // executor is the counterpart of old main's runtime (one worker per core),
                // which old main also creates before its probe.
                let pool = ThreadPool::new().expect("thread pool");
                let p = Probe::start();
                let batches = bench::agent::join_all(
                    (0..CONC_CLIENTS)
                        .map(|_| {
                            let (client, url) = (client.clone(), url.clone());
                            pool.spawn_with_handle(async move {
                                let mut latencies = Vec::with_capacity(per);
                                for _ in 0..per {
                                    let start = Instant::now();
                                    get(&client, &url).await;
                                    latencies.push(ns_since(start) / 1000);
                                }
                                latencies
                            })
                            .expect("spawn")
                        })
                        .collect(),
                )
                .await;
                p.finish(per * CONC_CLIENTS);
                let mut latencies: Vec<_> = batches.into_iter().flatten().collect();
                percentiles("lat_us", &mut latencies);
                bench::settled_memory();
            }
            "big" => {
                let impaired = matches!(args.scenario.as_str(), "loss_big" | "rebind_big");
                if impaired {
                    establish_h3(&client, &format!("{base}/small")).await;
                }
                let url = format!("{base}/big");
                let p = Probe::start();
                let mut bytes = 0;
                let mut h3 = 0;
                for _ in 0..sizes.big {
                    let (_, len, version) = get(&client, &url).await;
                    assert_eq!(len, bench::BIG_LEN, "short body");
                    assert!(
                        !impaired || version == net::Version::Http3,
                        "{} fell back to {version:?}",
                        args.scenario
                    );
                    bytes += len;
                    h3 += usize::from(version == net::Version::Http3);
                }
                report("mb_s", bytes as f64 / 1e6 / p.elapsed().as_secs_f64());
                p.finish(sizes.big);
                report("h3_requests", h3 as f64);
            }
            "sse" | "sse_large" => {
                get(&client, &format!("{base}/small")).await; // warm-up: cold has its own row
                let p = Probe::start();
                let n = sse(&client, &format!("{base}/{}", args.scenario)).await;
                assert_eq!(
                    n,
                    if args.scenario == "sse" {
                        bench::SSE_EVENTS
                    } else {
                        1024
                    },
                    "event count"
                );
                p.finish(n);
            }
            "ws" => ws(&client, &format!("{base}/ws"), sizes.ws).await,
            "stale_resend" => {
                stale_resend(&client, &base, sizes.handshake).await;
            }
            "ttfb" => {
                let (cold, _, _) = get(&client, &base).await;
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

async fn establish_h3(client: &net::Client, url: &str) {
    // The first request learns Alt-Svc. Allow the public client's race to
    // settle on a later request, and start measuring only once h3 is observed.
    let mut last = None;
    for _ in 0..10 {
        let (_, len, version) = get(client, url).await;
        assert_eq!(len, bench::SMALL_BODY.len(), "short Alt-Svc response");
        if version == net::Version::Http3 {
            return;
        }
        last = Some(version);
    }
    panic!("HTTP/3 unavailable after 10 Alt-Svc requests (last response: {last:?})");
}
