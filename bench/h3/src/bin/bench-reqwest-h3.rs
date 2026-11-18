//! reqwest (hyper + rustls / quinn + h3, tokio) with the HTTP version chosen by
//! flavor: `h1` = `http1_only`, `h2` = default (ALPN picks h2), `h3` =
//! `http3_prior_knowledge` + `Request::version(HTTP_3)` (`--cfg reqwest_unstable`, set in `.cargo/config.toml`).
//! Reports `proto` from the last `Response::version`. `handshake` asks for `?close`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use bench::Header;

static PROTO: AtomicU32 = AtomicU32::new(0);

/// The client plus the request version to ask for (`HTTP_3` routes reqwest to its h3 pool).
struct Client(reqwest::Client, Option<reqwest::Version>);

impl bench::asynch::Client for Client {
    async fn get(&self, url: &str, header: Option<Header>, mut sink: impl FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let url = if header.is_some() {
            format!("{url}?close")
        } else {
            url.to_owned()
        };
        let mut req = self.0.get(url);
        if let Some(v) = self.1 {
            req = req.version(v);
        }
        let mut res = req.send().await.expect("send");
        assert!(res.status().is_success(), "status {}", res.status());
        let ttfb = bench::ns_since(t);
        let proto = match res.version() {
            reqwest::Version::HTTP_3 => 3,
            reqwest::Version::HTTP_2 => 2,
            _ => 1,
        };
        PROTO.store(proto, Ordering::Relaxed);
        while let Some(chunk) = res.chunk().await.expect("body") {
            sink(&chunk);
        }
        ttfb
    }
}

#[tokio::main]
async fn main() {
    let t0 = Instant::now();
    let mut args = bench::Args::parse();
    args.scenario = args
        .scenario
        .trim_start_matches("loss_")
        .trim_start_matches("rebind_")
        .to_owned();
    let mut b = reqwest::Client::builder()
        .no_proxy()
        .tls_danger_accept_invalid_certs(true);
    b = match args.flavor.as_str() {
        "h1" => b.http1_only(),
        "h3" => b.http3_prior_knowledge(),
        _ => b,
    };
    let version = (args.flavor == "h3").then_some(reqwest::Version::HTTP_3);
    let client = Client(b.build().expect("client"), version);
    let inner = client.0.clone();
    bench::asynch::run(t0, &args, &client, async move |url, per| {
        let joins: Vec<_> = (0..bench::CONC_CLIENTS)
            .map(|_| {
                let (c, u) = (Client(inner.clone(), version), url.clone());
                tokio::spawn(async move {
                    for _ in 0..per {
                        bench::asynch::Client::get(&c, &u, None, |_| {}).await;
                    }
                })
            })
            .collect();
        for j in joins {
            j.await.expect("task");
        }
    })
    .await;
    if args.scenario != "noop" {
        bench::report("proto", f64::from(PROTO.load(Ordering::Relaxed)));
    }
}
