//! System under test: attohttpc (blocking, native-tls = `SChannel` on Windows). It sends
//! `Connection: close` on every request (no pooling).

use std::time::Instant;

use bench::blocking::{Client, drain, run};
use bench::{Header, ns_since};

struct Atto(attohttpc::Session);

impl Client for Atto {
    const POOLED: bool = false;

    fn get(&self, url: &str, _: Option<Header>, sink: &mut dyn FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let res = self.0.get(url).send().expect("send");
        assert!(res.is_success(), "status {}", res.status());
        let ttfb = ns_since(t);
        drain(res.split().2, sink);
        ttfb
    }
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    let mut session = attohttpc::Session::new();
    session.proxy_settings(attohttpc::ProxySettings::builder().build());
    session.danger_accept_invalid_certs(true);
    run(t0, &args, &Atto(session));
}
