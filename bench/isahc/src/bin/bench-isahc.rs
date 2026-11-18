//! System under test: isahc (libcurl multi on its agent thread, static curl with
//! `SChannel` on Windows), blocking API; concurrency = OS threads sharing one client.

use std::time::Instant;

use bench::blocking::{Client, drain, run};
use bench::{Header, ns_since};
use isahc::config::Configurable;
use isahc::tls::TlsConfig;

struct Isahc(isahc::HttpClient);

impl Client for Isahc {
    fn get(&self, url: &str, header: Option<Header>, sink: &mut dyn FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let mut req = isahc::Request::get(url);
        if let Some((k, v)) = header {
            req = req.header(k, v);
        }
        let mut res = self.0.send(req.body(()).expect("request")).expect("send");
        assert!(res.status().is_success(), "status {}", res.status());
        let ttfb = ns_since(t);
        drain(res.body_mut(), sink);
        ttfb
    }
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let client = isahc::HttpClient::builder()
        .proxy(None)
        .tls_config(
            TlsConfig::builder()
                .danger_accept_invalid_certs(true)
                .danger_accept_revoked_certs(true)
                .build(),
        )
        .build()
        .expect("client");
    run(t0, &args, &Isahc(client));
}
