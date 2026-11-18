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
