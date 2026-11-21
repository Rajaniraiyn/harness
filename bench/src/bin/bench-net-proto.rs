//! `net` with the HTTP version chosen by flavor, for the `h3` group: `h1` =
//! `HttpVersionPref::Http1`, `h2` = default `Auto` (ALPN picks h2), `h3` =
//! `HttpVersionPref::Http3` (how an app tells `net` its server speaks QUIC). Reports
//! `proto` (1 / 2 / 3) from the last `Response::version`. `handshake` asks the server
//! to end the connection (`?close`: h1 `Connection: close`, h2 / h3 GOAWAY).

use std::future::poll_fn;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use bench::Header;
use futures_core::Stream;

static PROTO: AtomicU32 = AtomicU32::new(0);

struct Client(net::Client);

fn record_proto(res: &net::Response) {
    let proto = match res.version() {
        Some(net::Version::HTTP_3) => 3,
        Some(net::Version::HTTP_2) => 2,
        Some(_) => 1,
        None => 0,
    };
    PROTO.store(proto, Ordering::Relaxed);
}

impl bench::asynch::Client for Client {
    async fn get(&self, url: &str, header: Option<Header>, mut sink: impl FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let url = if header.is_some() {
            format!("{url}?close")
        } else {
            url.to_owned()
        };
        let res = self.0.send(net::Request::get(url)).await.expect("send");
        assert!(res.status.is_success(), "status {}", res.status);
        let ttfb = bench::ns_since(t);
        record_proto(&res);
        let mut body = res.body;
        while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
            sink(&chunk.expect("body"));
        }
        ttfb
    }

    async fn post(&self, url: &str, body: &'static [u8]) -> usize {
        let res = self
            .0
            .send(net::Request::post(url).body(body))
            .await
            .expect("send");
        assert!(res.status.is_success(), "status {}", res.status);
        record_proto(&res);
        let mut count = Vec::new();
        let mut body = res.body;
        while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
            count.extend_from_slice(&chunk.expect("body"));
        }
        std::str::from_utf8(&count)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .expect("upload count")
    }
}

fn main() {
    let t0 = Instant::now();
    let mut args = bench::Args::parse();
    args.scenario = args
        .scenario
        .trim_start_matches("loss_")
        .trim_start_matches("rebind_")
        .trim_start_matches("delay_")
        .to_owned();
    let runtime = rt::Runtime::new();
    let mut builder = net::Client::builder()
        .proxy(net::ProxyOptions::None)
        .accept_invalid_certs(true);
    // The Windows stack is net's `winsock-transport` cargo feature: `bench-net-proto` is
    // WinHTTP, `netvar/`'s `bench-net-proto-winsock` the Winsock transport.
    builder = match args.flavor.as_str() {
        "h1" => builder.http_version(net::HttpVersionPref::Http1),
        "h3" => builder.http_version(net::HttpVersionPref::Http3),
        _ => builder,
    };
    let client = Client(builder.build().expect("client"));
    runtime.block_on(async {
        bench::asynch::run(t0, &args, &client, async |url, per| {
            let joins: Vec<_> = (0..bench::CONC_CLIENTS)
                .map(|_| {
                    let (c, u) = (client.0.clone(), url.clone());
                    rt::spawn(async move {
                        let c = Client(c);
                        for _ in 0..per {
                            bench::asynch::Client::get(&c, &u, None, |_| {}).await;
                        }
                    })
                })
                .collect();
            for j in joins {
                j.await;
            }
        })
        .await;
    });
    if args.scenario != "noop" {
        bench::report("proto", f64::from(PROTO.load(Ordering::Relaxed)));
    }
}
