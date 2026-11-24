//! Shared nyquest adapter: the blocking API over whichever backend `main` registers.

use std::time::Instant;

use bench::blocking::{Client, drain, run};
use bench::{Header, ns_since};

struct Nyquest(nyquest::BlockingClient);

impl Client for Nyquest {
    fn get(&self, url: &str, header: Option<Header>, sink: &mut dyn FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let mut req = nyquest::Request::get(url.to_owned());
        if let Some((k, v)) = header {
            req = req.with_header(k, v);
        }
        let res = self
            .0
            .request(req)
            .expect("send")
            .with_successful_status()
            .expect("status");
        let ttfb = ns_since(t);
        drain(res.into_read(), sink);
        ttfb
    }
}

/// Register the backend, then run the scenario.
pub(crate) fn main(register: fn()) {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    register();
    let client = nyquest::ClientBuilder::default()
        .no_proxy()
        .no_caching()
        .no_cookies()
        .dangerously_ignore_certificate_errors()
        .build_blocking()
        .expect("client");
    run(t0, &args, &Nyquest(client));
}
