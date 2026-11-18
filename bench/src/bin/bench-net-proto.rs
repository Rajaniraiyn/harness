//! `net` with the HTTP version chosen by flavor, for the `h3` group: `h1` =
//! `HttpVersionPref::Http1`, `h2` = default `Auto` (ALPN picks h2), `h3` = `Auto`
//! plus `h3_hint(base)` (how an app tells `net` an origin speaks QUIC). Reports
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
        let proto = match res.version {
            Some(net::Version::HTTP_3) => 3,
            Some(net::Version::HTTP_2) => 2,
            Some(_) => 1,
            None => 0,
        };
        PROTO.store(proto, Ordering::Relaxed);
        let mut body = res.body;
        while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
            sink(&chunk.expect("body"));
        }
        ttfb
    }
}

fn main() {
    let t0 = Instant::now();
    let mut args = bench::Args::parse();
    args.scenario = args
        .scenario
        .trim_start_matches("loss_")
        .trim_start_matches("rebind_")
        .to_owned();
    let runtime = rt::Runtime::new();
    let mut builder = net::Client::builder()
        .proxy(net::ProxyOptions::None)
        .insecure_skip_verify(true);
    // `native-h1` / `native-h2` (Windows): the same over `net::Transport::Native`.
    // `nativeb-*`: plus the BCrypt record layer (option B).
    let bcrypt = args.flavor.starts_with("nativeb-");
    let flavor = args
        .flavor
        .strip_prefix("native-")
        .or_else(|| args.flavor.strip_prefix("nativeb-"));
    #[cfg(windows)]
    if flavor.is_some() {
        builder = builder.windows_transport(net::Transport::Native);
        if bcrypt {
            builder = builder.windows_tls_records(net::TlsRecords::Bcrypt);
        }
    }
    #[cfg(not(windows))]
    let _ = bcrypt;
    builder = match flavor.unwrap_or(&args.flavor) {
        "h1" => builder.http_version(net::HttpVersionPref::Http1),
        "h3" => builder.h3_hint(args.arg.clone()),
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
