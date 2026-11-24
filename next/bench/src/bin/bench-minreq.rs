//! System under test: minreq (blocking, plain HTTP: it has no option to skip certificate
//! verification, so the `tls_*` rows are absent). No pooling: each GET is a new connection.

use std::time::Instant;

use bench::blocking::{Client, drain, run};
use bench::{CLOSE, Header, ns_since};

struct Minreq;

impl Client for Minreq {
    const POOLED: bool = false;

    fn get(&self, url: &str, _: Option<Header>, sink: &mut dyn FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        // It never reuses the connection: say so, so the server closes first.
        let res = minreq::get(url)
            .with_header(CLOSE.0, CLOSE.1)
            .send_lazy()
            .expect("send");
        assert!(
            (200..300).contains(&res.status_code),
            "status {}",
            res.status_code
        );
        let ttfb = ns_since(t);
        drain(res, sink);
        ttfb
    }
}

fn main() {
    let t0 = Instant::now();
    let args = bench::Args::parse();
    if args.arg.starts_with("https") {
        bench::unsupported("https");
    }
    run(t0, &args, &Minreq);
}
