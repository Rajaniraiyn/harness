//! System under test: ureq (blocking, rustls); concurrency = OS threads sharing one `Agent`.

use std::time::Instant;

use bench::blocking::{Client, drain, run};
use bench::{CONC_CLIENTS, Header, ns_since};

struct Ureq(ureq::Agent);

impl Client for Ureq {
    fn get(&self, url: &str, header: Option<Header>, sink: &mut dyn FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let mut req = self.0.get(url);
        if let Some((k, v)) = header {
            req = req.header(k, v);
        }
        let mut res = req.call().expect("send");
        let ttfb = ns_since(t);
        drain(res.body_mut().as_reader(), sink);
        ttfb
    }
}

/// The `agent` scenarios: every call on its own thread (see `bench::agent::off_thread`).
struct UreqAgent(ureq::Agent);

impl bench::agent::Client for UreqAgent {
    fn stream(
        &self,
        url: String,
        mut turn: bench::agent::Turn,
    ) -> impl Future<Output = Result<bench::agent::Turn, String>> {
        let agent = self.0.clone();
        bench::agent::off_thread(move || {
            let mut res = agent
                .post(url)
                .header("content-type", "application/json")
                .header("accept", "text/event-stream")
                .send(bench::agent::body())
                .map_err(|e| e.to_string())?;
            let mut parser = bench::SseParser::default();
            let mut reader = res.body_mut().as_reader();
            let mut buf = [0; 16 * 1024];
            loop {
                match std::io::Read::read(&mut reader, &mut buf).map_err(|e| e.to_string())? {
                    0 => return Ok(turn),
                    k => parser.feed_with(&buf[..k], |d| turn.on_event(d)),
                }
            }
        })
    }

    fn get(&self, url: String) -> impl Future<Output = Result<usize, String>> {
        let agent = self.0.clone();
        bench::agent::off_thread(move || {
            let mut res = agent.get(url).call().map_err(|e| e.to_string())?;
            let mut n = 0;
            drain(res.body_mut().as_reader(), &mut |b| n += b.len());
            Ok(n)
        })
    }
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let agent = ureq::Agent::config_builder()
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
    if args.scenario.starts_with("agent") {
        let client = UreqAgent(agent);
        // Nothing else runs on this thread while it sleeps (calls are on their own threads).
        let sleep = |d| async move { std::thread::sleep(d) };
        return bench::agent::block_on(bench::agent::run(
            t0,
            &args.scenario,
            &args.arg,
            &client,
            sleep,
        ));
    }
    run(t0, &args, &Ureq(agent));
}
