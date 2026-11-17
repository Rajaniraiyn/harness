//! System under test: ureq (blocking, rustls); concurrency = OS threads sharing one `Agent`.

use std::io::Read;
use std::time::Instant;

use bench::{CONC_CLIENTS, Probe, Sizes, SseCounter, ns_since, percentiles, report};

/// GET `url`, drain the body into `buf`; returns (time to headers ns, body bytes).
fn get(agent: &ureq::Agent, url: &str, buf: &mut [u8]) -> (u64, usize) {
    let t = Instant::now();
    let mut res = agent.get(url).call().expect("send");
    let ttfb = ns_since(t);
    let mut reader = res.body_mut().as_reader();
    let mut n = 0;
    loop {
        match reader.read(buf).expect("body") {
            0 => return (ttfb, n),
            k => n += k,
        }
    }
}

fn main() {
    let args = bench::Args::parse();
    let sizes = Sizes::from_env();
    let base = args.arg;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_idle_connections(bench::CONC_CLIENTS)
        .max_idle_connections_per_host(bench::CONC_CLIENTS)
        .build()
        .into();
    let mut buf = vec![0; 64 * 1024];
    match args.scenario.as_str() {
        "noop" => {}
        "seq" => {
            let url = format!("{base}/small");
            get(&agent, &url, &mut buf);
            let mut lat = Vec::with_capacity(sizes.seq);
            let p = Probe::start();
            for _ in 0..sizes.seq {
                let t = Instant::now();
                get(&agent, &url, &mut buf);
                lat.push(ns_since(t) / 1000);
            }
            p.finish(sizes.seq);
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
            let p = Probe::start();
            let mut res = agent.get(format!("{base}/sse")).call().expect("send");
            let mut reader = res.body_mut().as_reader();
            let mut counter = SseCounter::default();
            loop {
                match reader.read(&mut buf).expect("body") {
                    0 => break,
                    k => counter.feed(&buf[..k]),
                }
            }
            assert_eq!(counter.events, bench::SSE_EVENTS, "event count");
            p.finish(counter.events);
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
