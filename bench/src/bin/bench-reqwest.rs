//! System under test: reqwest (hyper) on tokio multi-thread. Built twice from this file:
//! `bench-reqwest` (default features: rustls) and `bench-reqwest-native`
//! (`reqwest-native/`: native-tls only, i.e. `SChannel` on Windows).

use std::time::Instant;

use bench::asynch::{Client, run};
use bench::{CONC_CLIENTS, Header, ns_since};

#[derive(Clone)]
struct Reqwest(reqwest::Client);

impl Client for Reqwest {
    async fn get(&self, url: &str, header: Option<Header>, mut sink: impl FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let mut req = self.0.get(url);
        if let Some((k, v)) = header {
            req = req.header(k, v);
        }
        let mut res = req.send().await.expect("send");
        assert!(res.status().is_success(), "status {}", res.status());
        let ttfb = ns_since(t);
        while let Some(chunk) = res.chunk().await.expect("body") {
            sink(&chunk);
        }
        ttfb
    }
}

impl bench::agent::Client for Reqwest {
    async fn stream(
        &self,
        url: String,
        mut turn: bench::agent::Turn,
    ) -> Result<bench::agent::Turn, String> {
        let mut res = self
            .0
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .body(bench::agent::body())
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("status {}", res.status()));
        }
        let mut parser = bench::SseParser::default();
        while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
            parser.feed_with(&chunk, |d| turn.on_event(d));
        }
        Ok(turn)
    }

    async fn get(&self, url: String) -> Result<usize, String> {
        let res = self.0.get(url).send().await.map_err(|e| e.to_string())?;
        Ok(res.bytes().await.map_err(|e| e.to_string())?.len())
    }
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let client = Reqwest(
        reqwest::Client::builder()
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .build()
            .expect("client"),
    );
    if args.scenario.starts_with("agent") {
        let run = bench::agent::run(t0, &args.scenario, &args.arg, &client, tokio::time::sleep);
        return runtime.block_on(run);
    }
    runtime.block_on(run(t0, &args, &client, async |url, per| {
        let joins: Vec<_> = (0..CONC_CLIENTS)
            .map(|_| {
                let (c, u) = (client.clone(), url.clone());
                tokio::spawn(async move {
                    for _ in 0..per {
                        c.get(&u, None, |_| {}).await;
                    }
                })
            })
            .collect();
        for j in joins {
            j.await.expect("task");
        }
    }));
}
