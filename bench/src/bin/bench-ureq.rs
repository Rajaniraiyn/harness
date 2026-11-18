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
    run(t0, &args, &Ureq(agent));
}
