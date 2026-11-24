//! System under test: hyper 1 + hyper-util's pooled client on tokio multi-thread (no
//! reqwest layer); TLS via hyper-rustls (aws-lc-rs).

use std::time::Instant;

use bench::asynch::{Client, run};
use bench::{CONC_CLIENTS, Header, ns_since};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;

#[derive(Clone)]
struct Hyper(hyper_util::client::legacy::Client<HttpsConnector<HttpConnector>, Empty<Bytes>>);

impl Client for Hyper {
    async fn get(&self, url: &str, header: Option<Header>, mut sink: impl FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let mut req = hyper::Request::get(url);
        if let Some((k, v)) = header {
            req = req.header(k, v);
        }
        let res = self
            .0
            .request(req.body(Empty::new()).expect("request"))
            .await
            .expect("send");
        assert!(res.status().is_success(), "status {}", res.status());
        let ttfb = ns_since(t);
        let mut body = res.into_body();
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.expect("body").into_data() {
                sink(&data);
            }
        }
        ttfb
    }
}

/// The `agent` scenarios need request bodies.
struct HyperAgent(hyper_util::client::legacy::Client<HttpsConnector<HttpConnector>, Full<Bytes>>);

impl bench::agent::Client for HyperAgent {
    async fn stream(
        &self,
        url: String,
        mut turn: bench::agent::Turn,
    ) -> Result<bench::agent::Turn, String> {
        let req = hyper::Request::post(url)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .body(Full::new(Bytes::from_static(bench::agent::body())))
            .map_err(|e| e.to_string())?;
        let res = self.0.request(req).await.map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("status {}", res.status()));
        }
        let mut parser = bench::SseParser::default();
        let mut body = res.into_body();
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.map_err(|e| e.to_string())?.into_data() {
                parser.feed_with(&data, |d| turn.on_event(d));
            }
        }
        Ok(turn)
    }

    async fn get(&self, url: String) -> Result<usize, String> {
        let req = hyper::Request::get(url)
            .body(Full::new(Bytes::new()))
            .map_err(|e| e.to_string())?;
        let res = self.0.request(req).await.map_err(|e| e.to_string())?;
        let body = res.into_body().collect().await.map_err(|e| e.to_string())?;
        Ok(body.to_bytes().len())
    }
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config((*bench::tls::insecure()).clone())
        .https_or_http()
        .enable_http1()
        .build();
    if args.scenario.starts_with("agent") {
        let client = HyperAgent(
            hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(https),
        );
        let run = bench::agent::run(t0, &args.scenario, &args.arg, &client, tokio::time::sleep);
        return runtime.block_on(run);
    }
    let client =
        Hyper(hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(https));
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
