//! OS-crypto QUIC without WinHTTP: `MsQuic` (C; its `SChannel` TLS backend + `BCrypt`
//! packet protection) driven through `msquic-async`, with the `h3` crate for HTTP/3.
//! `msquic.dll` is loaded at runtime (`vendor/msquic`): the copy .NET ships, or
//! `MSQUIC_DLL`. One cached connection; `handshake` asks for `?close` (server GOAWAY),
//! then reconnects. Reports `proto` 3. (`SChannel` has no 0-RTT, so `MsQuic` on
//! Windows never sends early data.)

use std::future::poll_fn;
use std::time::Instant;

use bench::Header;
use bytes::{Buf as _, Bytes};
use h3_msquic_async::{msquic, msquic_async};

type Sender = h3::client::SendRequest<h3_msquic_async::OpenStreams, Bytes>;

struct Client {
    registration: msquic::Registration,
    configuration: msquic::Configuration,
    host: String,
    port: u16,
    conn: tokio::sync::Mutex<Option<Sender>>,
}

// SAFETY: MsQuic registration / configuration handles are thread-safe (the C API is
// free-threaded); the wrappers only hold the handles.
unsafe impl Send for Client {}
// SAFETY: as above.
unsafe impl Sync for Client {}

impl Client {
    fn new(base: &str) -> Self {
        let authority = base.split_once("://").expect("base url").1;
        let (host, port) = authority.rsplit_once(':').expect("host:port");
        let registration = msquic::Registration::new(&msquic::RegistrationConfig::default())
            .expect("MsQuic registration");
        let alpn = [msquic::BufferRef::from("h3")];
        let configuration = msquic::Configuration::open(
            &registration,
            &alpn,
            Some(
                &msquic::Settings::new()
                    .set_IdleTimeoutMs(10_000)
                    .set_PeerBidiStreamCount(1024)
                    .set_PeerUnidiStreamCount(16),
            ),
        )
        .expect("MsQuic configuration");
        let cred = msquic::CredentialConfig::new_client()
            .set_credential_flags(msquic::CredentialFlags::NO_CERTIFICATE_VALIDATION);
        configuration.load_credential(&cred).expect("credential");
        Self {
            registration,
            configuration,
            host: host.to_owned(),
            port: port.parse().expect("port"),
            conn: tokio::sync::Mutex::new(None),
        }
    }

    async fn sender(&self) -> Sender {
        let mut g = self.conn.lock().await;
        if let Some(s) = g.as_ref() {
            return s.clone();
        }
        let conn = msquic_async::Connection::new(&self.registration).expect("connection");
        conn.start(&self.configuration, &self.host, self.port)
            .await
            .expect("handshake");
        let (mut driver, send) = h3::client::new(h3_msquic_async::Connection::new(conn))
            .await
            .expect("h3 client");
        tokio::spawn(async move {
            let _ = poll_fn(|cx| driver.poll_close(cx)).await;
        });
        *g = Some(send.clone());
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
        while let Some(mut chunk) = stream.recv_data().await.expect("body") {
            while chunk.has_remaining() {
                let n = {
                    let c = chunk.chunk();
                    sink(c);
                    c.len()
                };
                chunk.advance(n);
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
    let client = std::sync::Arc::new(Client::new(&args.arg));
    let c = std::sync::Arc::clone(&client);
    bench::asynch::run(t0, &args, &*client, async move |url, per| {
        let joins: Vec<_> = (0..bench::CONC_CLIENTS)
            .map(|_| {
                let (c, u) = (std::sync::Arc::clone(&c), url.clone());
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
    }
    // The h3 driver task still owns the cached connection, and dropping the
    // `Registration` waits for every connection to close: exit instead.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    std::process::exit(0);
}
