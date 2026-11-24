//! System under test: cyper (hyper on compio; native-tls = `SChannel` on Windows), one
//! thread-per-core runtime: the 64 `conc` clients are tasks on the driving thread.

use std::time::Instant;

use bench::asynch::{Client, run};
use bench::{CONC_CLIENTS, Header, ns_since};
use futures_util::StreamExt;

#[derive(Clone)]
struct Cyper(cyper::Client);

impl Client for Cyper {
    async fn get(&self, url: &str, header: Option<Header>, mut sink: impl FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let mut req = self.0.get(url).expect("url");
        if let Some((k, v)) = header {
            req = req.header(k, v).expect("header");
        }
        let res = req.send().await.expect("send");
        assert!(res.status().is_success(), "status {}", res.status());
        let ttfb = ns_since(t);
        let mut body = std::pin::pin!(res.bytes_stream());
        while let Some(chunk) = body.next().await {
            sink(&chunk.expect("body"));
        }
        ttfb
    }
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let runtime = compio::runtime::Runtime::new().expect("compio runtime");
    let client = Cyper(
        cyper::Client::builder()
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .build()
            .expect("client"),
    );
    runtime.block_on(run(t0, &args, &client, async |url, per| {
        let joins: Vec<_> = (0..CONC_CLIENTS)
            .map(|_| {
                let (c, u) = (client.clone(), url.clone());
                compio::runtime::spawn(async move {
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
