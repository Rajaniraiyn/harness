//! Fully-Rust HTTP/3: quinn + h3 + rustls (aws-lc-rs) on tokio, one cached connection.
//! New connections try 0-RTT when a session ticket is cached (flavor `1rtt` turns that
//! off). Flavor `migrate`: during each body read, `Endpoint::rebind` moves the client
//! to a fresh UDP socket every 2 MiB — active client migration (new local port) —
//! and reports `migrations`. Reports `proto` 3 and `zero_rtt` (connections that
//! sent 0-RTT). `handshake` asks for `?close` (server GOAWAY), then reconnects.

use std::future::poll_fn;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use bench::Header;
use bytes::{Buf as _, Bytes};

type Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;

static ZERO_RTT: AtomicU64 = AtomicU64::new(0);
static MIGRATIONS: AtomicU64 = AtomicU64::new(0);

struct Client {
    endpoint: quinn::Endpoint,
    server: SocketAddr,
    zero_rtt: bool,
    migrate: bool,
    conn: tokio::sync::Mutex<Option<(quinn::Connection, Sender)>>,
}

impl Client {
    fn new(base: &str, flavor: &str) -> Self {
        let authority = base.split_once("://").expect("base url").1;
        let server: SocketAddr = authority.parse().expect("ip:port");
        let mut tls = (*bench::tls::insecure()).clone();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        tls.enable_early_data = true;
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quic tls");
        let mut endpoint =
            quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).expect("endpoint");
        endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        Self {
            endpoint,
            server,
            zero_rtt: flavor != "1rtt",
            migrate: flavor == "migrate",
            conn: tokio::sync::Mutex::new(None),
        }
    }

    /// The cached connection's sender, connecting (0-RTT if possible) when there is none.
    async fn sender(&self) -> Sender {
        let mut g = self.conn.lock().await;
        if let Some((c, s)) = g.as_ref()
            && c.close_reason().is_none()
        {
            return s.clone();
        }
        let connecting = self
            .endpoint
            .connect(self.server, "localhost")
            .expect("connect");
        let conn = if self.zero_rtt {
            match connecting.into_0rtt() {
                Ok((c, _accepted)) => {
                    ZERO_RTT.fetch_add(1, Ordering::Relaxed);
                    c
                }
                Err(connecting) => connecting.await.expect("handshake"),
            }
        } else {
            connecting.await.expect("handshake")
        };
        let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(conn.clone()))
            .await
            .expect("h3 client");
        tokio::spawn(async move {
            let _ = poll_fn(|cx| driver.poll_close(cx)).await;
        });
        *g = Some((conn, send.clone()));
        send
    }

    async fn forget(&self) {
        *self.conn.lock().await = None;
    }
}

impl bench::asynch::Client for Client {
    async fn get(&self, url: &str, header: Option<Header>, mut sink: impl FnMut(&[u8])) -> u64 {
        let t = Instant::now();
        let close = header.is_some();
        let url = if close {
            format!("{url}?close")
        } else {
            url.to_owned()
        };
        let req = http::Request::get(&url).body(()).expect("request");
        let first = self.sender().await.send_request(req.clone()).await;
        // GOAWAY / closed under us: one reconnect.
        let mut stream = if let Ok(s) = first {
            s
        } else {
            self.forget().await;
            self.sender().await.send_request(req).await.expect("send")
        };
        stream.finish().await.expect("finish");
        let resp = stream.recv_response().await.expect("response");
        assert!(resp.status().is_success(), "status {}", resp.status());
        let ttfb = bench::ns_since(t);
        let (mut read, mut next_move) = (0usize, 2 << 20);
        while let Some(mut chunk) = stream.recv_data().await.expect("body") {
            while chunk.has_remaining() {
                let c = chunk.chunk();
                sink(c);
                read += c.len();
                let n = c.len();
                chunk.advance(n);
            }
            if self.migrate && read >= next_move {
                next_move += 2 << 20;
                let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
                self.endpoint.rebind(socket).expect("rebind");
                MIGRATIONS.fetch_add(1, Ordering::Relaxed);
            }
        }
        if close {
            self.forget().await;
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
    let client = Arc::new(Client::new(&args.arg, &args.flavor));
    let c = Arc::clone(&client);
    bench::asynch::run(t0, &args, &*client, async move |url, per| {
        let joins: Vec<_> = (0..bench::CONC_CLIENTS)
            .map(|_| {
                let (c, u) = (Arc::clone(&c), url.clone());
                tokio::spawn(async move {
                    for _ in 0..per {
                        bench::asynch::Client::get(&*c, &u, None, |_| {}).await;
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
        bench::report("proto", 3.0);
        bench::report("zero_rtt", ZERO_RTT.load(Ordering::Relaxed) as f64);
        if client.migrate {
            bench::report("migrations", MIGRATIONS.load(Ordering::Relaxed) as f64);
        }
    }
}
