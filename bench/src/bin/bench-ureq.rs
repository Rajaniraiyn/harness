//! System under test: ureq (blocking, rustls); concurrency = OS threads sharing one `Agent`.

use std::io::Read;
use std::time::Instant;

use bench::{CLOSE, CONC_CLIENTS, Probe, Sizes, SseParser, ns_since, percentiles, report};

/// GET `url` with an optional extra `header`, feed the body to `sink`; returns
/// (time to headers ns, body bytes).
fn get_with(
    agent: &ureq::Agent,
    url: &str,
    header: Option<(&str, &str)>,
    buf: &mut [u8],
    mut sink: impl FnMut(&[u8]),
) -> (u64, usize) {
    let t = Instant::now();
    let mut req = agent.get(url);
    if let Some((k, v)) = header {
        req = req.header(k, v);
    }
    let mut res = req.call().expect("send");
    let ttfb = ns_since(t);
    let mut reader = res.body_mut().as_reader();
    let mut n = 0;
    loop {
        match reader.read(buf).expect("body") {
            0 => return (ttfb, n),
            k => {
                sink(&buf[..k]);
                n += k;
            }
        }
    }
}

fn get(agent: &ureq::Agent, url: &str, buf: &mut [u8]) -> (u64, usize) {
    get_with(agent, url, None, buf, |_| {})
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let sizes = Sizes::from_env();
    let base = args.arg;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_idle_connections(CONC_CLIENTS)
        .max_idle_connections_per_host(CONC_CLIENTS)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .disable_verification(true)
                .build(),
        )
        .build()
        .into();
    let mut buf = vec![0; 64 * 1024];
    match args.scenario.as_str() {
        "noop" => {}
        "cold" => bench::report_cold(t0, get(&agent, &format!("{base}/small"), &mut buf).1),
        "seq" | "handshake" => {
            let close = (args.scenario == "handshake").then_some(CLOSE);
            let n = if close.is_some() {
                sizes.handshake
            } else {
                sizes.seq
            };
            let url = format!("{base}/small");
            get_with(&agent, &url, close, &mut buf, |_| {});
            let mut lat = Vec::with_capacity(n);
            let p = Probe::start();
            for _ in 0..n {
                let t = Instant::now();
                get_with(&agent, &url, close, &mut buf, |_| {});
                lat.push(ns_since(t) / 1000);
            }
            p.finish(n);
            percentiles("lat_us", &mut lat);
        }
        "conc" => {
            let url = format!("{base}/small");
            let per = sizes.conc / CONC_CLIENTS;
            let p = Probe::start();
            std::thread::scope(|s| {
                for _ in 0..CONC_CLIENTS {
                    s.spawn(|| {
                        let mut buf = [0; 4096];
                        for _ in 0..per {
                            get(&agent, &url, &mut buf);
                        }
                    });
                }
            });
            p.finish(per * CONC_CLIENTS);
        }
        "big" => {
            let url = format!("{base}/big");
            let p = Probe::start();
            let mut bytes = 0;
            for _ in 0..sizes.big {
                bytes += get(&agent, &url, &mut buf).1;
            }
            assert_eq!(bytes, sizes.big * bench::BIG_LEN, "short body");
            report("mb_s", bytes as f64 / 1e6 / p.elapsed().as_secs_f64());
            p.finish(sizes.big);
        }
        "sse" => {
            get(&agent, &format!("{base}/small"), &mut buf); // warm-up: cold has its own row
            let p = Probe::start();
            let mut parser = SseParser::default();
            get_with(&agent, &format!("{base}/sse"), None, &mut buf, |c| {
                parser.feed(c);
            });
            assert_eq!(parser.events, bench::SSE_EVENTS, "event count");
            p.finish(parser.events);
        }
        "ttfb" => {
            let (cold, _) = get(&agent, &base, &mut buf);
            report("cold_ms", cold as f64 / 1e6);
            let mut warm = Vec::new();
            for _ in 0..10 {
                warm.push(get(&agent, &base, &mut buf).0 / 1000);
            }
            percentiles("warm_us", &mut warm);
        }
        other => bench::unsupported(other),
    }
}
