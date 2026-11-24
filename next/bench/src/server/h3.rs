//! Multiplexed loopback listeners and controlled UDP loss/rebinding.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bench::{BIG_LEN, SMALL_BODY, SSE_EVENTS};
use bytes::{Buf as _, Bytes};
use http_body_util::{BodyExt as _, Full, StreamBody, combinators::BoxBody};
use hyper::body::Frame;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, mpsc};

type Body = BoxBody<Bytes, Infallible>;

static DROPPED: AtomicU64 = AtomicU64::new(0);
static RELAYED: AtomicU64 = AtomicU64::new(0);
static REBINDS: AtomicU64 = AtomicU64::new(0);
static TCP_CUTS: AtomicU64 = AtomicU64::new(0);
static TCP_CONNS: AtomicU64 = AtomicU64::new(0);
static QUIC_CONNS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
enum Mode {
    Loss { pct: u32 },
    Rebind { every: u64 },
}

pub(crate) struct Origins {
    pub(crate) h2: String,
    pub(crate) direct: String,
    pub(crate) loss: String,
    pub(crate) rebind: String,
    _runtime: tokio::runtime::Runtime,
}

impl Origins {
    pub(crate) fn start(loss_pct: u32, rebind_every: u64) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("benchmark server runtime");
        let (h2, direct, loss, rebind) = runtime.block_on(async {
            let (certs, key) = cert();
            let (port, udp, tcp) = bind_pair().await;
            quic_server(udp, certs.clone(), key.clone_key());
            tokio::spawn(tcp_server(
                tcp,
                tls_config(certs.clone(), key.clone_key(), &[b"h2", b"http/1.1"]),
                Some(port),
            ));
            let h2 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("h2 listener");
            let h2_port = h2.local_addr().expect("h2 address").port();
            tokio::spawn(tcp_server(h2, tls_config(certs, key, &[b"h2"]), None));
            let upstream = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let loss = front(upstream, Mode::Loss { pct: loss_pct }).await;
            let rebind = front(
                upstream,
                Mode::Rebind {
                    every: rebind_every,
                },
            )
            .await;
            let url = |port| format!("https://127.0.0.1:{port}");
            (url(h2_port), url(port), url(loss), url(rebind))
        });
        Self {
            h2,
            direct,
            loss,
            rebind,
            _runtime: runtime,
        }
    }

    pub(crate) fn connections() -> (u64, u64) {
        (
            TCP_CONNS.load(Ordering::SeqCst),
            QUIC_CONNS.load(Ordering::SeqCst),
        )
    }
}

/// UDP receive buffer of every socket here, as a production QUIC server sets it
/// (quic-go asks for 7 MiB, `MsQuic`'s server several MiB). The Windows default,
/// 64 KiB, drops datagrams whenever a client sends faster than one tokio task
/// drains them: WinHTTP's kernel-mode QUIC (http.sys + msquic.sys, send offload)
/// lost 181 of 7,537 packets on ten 1 MiB uploads and took 1.18 s for them
/// (0 lost, 99 ms at 8 MiB); a real path paces and its server buffers.
const UDP_RCVBUF: usize = 8 << 20;

fn udp_rcvbuf<'a, S>(socket: &'a S)
where
    &'a S: Into<quinn::udp::UdpSockRef<'a>>,
{
    if let Ok(state) = quinn::udp::UdpSocketState::new(socket.into()) {
        let _ = state.set_recv_buffer_size(socket.into(), UDP_RCVBUF);
    }
}

/// A UDP socket and a TCP listener on the same `127.0.0.1` port.
async fn bind_pair() -> (u16, std::net::UdpSocket, TcpListener) {
    loop {
        let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind udp");
        udp_rcvbuf(&udp);
        let port = udp.local_addr().expect("udp addr").port();
        if let Ok(tcp) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            return (port, udp, tcp);
        }
    }
}

fn cert() -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let ck = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned(), "localhost".to_owned()])
        .expect("self-signed cert");
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
    (vec![ck.cert.der().clone()], key)
}

fn tls_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    alpn: &[&[u8]],
) -> rustls::ServerConfig {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server cert");
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    config
}

fn small() -> Bytes {
    Bytes::from_static(SMALL_BODY)
}

fn big() -> Bytes {
    static B: OnceLock<Bytes> = OnceLock::new();
    B.get_or_init(|| Bytes::from(vec![b'x'; BIG_LEN])).clone()
}

/// The `/sse` stream (100k events) in 64 KiB chunks, as the main server sends it.
fn sse_chunks() -> &'static [Bytes] {
    static C: OnceLock<Vec<Bytes>> = OnceLock::new();
    C.get_or_init(|| {
        let mut events = Vec::new();
        for i in 0..SSE_EVENTS {
            events.extend_from_slice(format!("id: {i}\ndata: event {i}\n\n").as_bytes());
        }
        events
            .chunks(64 * 1024)
            .map(Bytes::copy_from_slice)
            .collect()
    })
}

enum Route {
    Small,
    Big,
    Sse,
    /// `/upload`: the request body's length (filled in once it is read).
    Upload(usize),
    NotFound,
}

fn route(uri: &http::Uri) -> (Route, bool) {
    let r = match uri.path() {
        "/small" => Route::Small,
        "/big" => Route::Big,
        "/sse" => Route::Sse,
        "/upload" => Route::Upload(0),
        _ => Route::NotFound,
    };
    (r, uri.query().is_some_and(|q| q.contains("close")))
}

// ---------------------------------------------------------------- HTTP/3

fn quic_server(
    udp: std::net::UdpSocket,
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) {
    let mut tls = tls_config(certs, key, &[b"h3"]);
    tls.max_early_data_size = u32::MAX; // 0-RTT for resuming clients
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).expect("quic tls");
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(1024u32.into())
        // Multi-MB windows as production servers use, so the `delay` front's
        // bottleneck (2 MB BDP), not flow control, limits an upload.
        .stream_receive_window((16u32 << 20).into())
        .receive_window((32u32 << 20).into())
        .max_idle_timeout(Some(Duration::from_secs(10).try_into().expect("idle")));
    server.transport_config(Arc::new(transport));
    server.migration(true);
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(server),
        udp,
        Arc::new(quinn::TokioRuntime),
    )
    .expect("quic endpoint");
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            QUIC_CONNS.fetch_add(1, Ordering::SeqCst);

            tokio::spawn(async move {
                if let Ok(conn) = incoming.await {
                    let _ = h3_conn(conn).await;
                }
            });
        }
    });
}

async fn h3_conn(conn: quinn::Connection) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let quic = conn.clone();
    let mut h3c: h3::server::Connection<h3_quinn::Connection, Bytes> = h3::server::builder()
        .send_grease(false)
        .build(h3_quinn::Connection::new(conn))
        .await?;
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<()>();
    loop {
        tokio::select! {
            r = h3c.accept() => match r {
                Ok(Some(resolver)) => {

                    let tx = close_tx.clone();
                    tokio::spawn(async move {
                        let Ok((req, mut stream)) = resolver.resolve_request().await else {
                            return;
                        };
                        // Read the (empty, FIN-terminated) request side to the end: an
                        // unread receive side is STOP_SENDING'd (code 0) on drop, and
                        // WinHTTP answers that by closing the whole connection with
                        // H3_REQUEST_CANCELLED.
                        let mut received = 0;
                        {
                            while let Ok(Some(b)) = stream.recv_data().await {
                                received += b.remaining();
                            }
                        }
                        let (mut route, close) = route(req.uri());
                        if let Route::Upload(n) = &mut route {
                            *n = received;
                        }
                        match h3_respond(&mut stream, route).await {
                            Ok(()) if close => {
                                let _ = tx.send(());
                            }
                            _ => {}
                        }
                    });
                }
                Ok(None) => break,
                Err(_e) => {
                    break;
                }
            },
            Some(()) = close_rx.recv() => {
                // GOAWAY: the client opens a new connection for its next request.
                let _ = h3c.shutdown(0).await;
            }
        }
    }
    // Let the client close (its last response may still be unacknowledged).
    let _ = tokio::time::timeout(Duration::from_secs(3), quic.closed()).await;

    Ok(())
}

async fn h3_respond<S: h3::quic::BidiStream<Bytes>>(
    stream: &mut h3::server::RequestStream<S, Bytes>,
    route: Route,
) -> Result<(), h3::error::StreamError> {
    let resp = |ct: &str, len: Option<usize>| {
        let mut b = http::Response::builder()
            .status(200)
            .header("content-type", ct);
        if let Some(len) = len {
            b = b.header("content-length", len);
        }
        b.body(()).expect("response")
    };
    match route {
        Route::Small => {
            stream
                .send_response(resp("text/plain", Some(SMALL_BODY.len())))
                .await?;
            stream.send_data(small()).await?;
        }
        Route::Big => {
            stream
                .send_response(resp("application/octet-stream", Some(BIG_LEN)))
                .await?;
            let body = big();
            for i in (0..BIG_LEN).step_by(256 * 1024) {
                stream
                    .send_data(body.slice(i..BIG_LEN.min(i + 256 * 1024)))
                    .await?;
            }
        }
        Route::Sse => {
            stream
                .send_response(resp("text/event-stream", None))
                .await?;
            for c in sse_chunks() {
                stream.send_data(c.clone()).await?;
            }
        }
        Route::Upload(n) => {
            let count = Bytes::from(n.to_string());
            stream
                .send_response(resp("text/plain", Some(count.len())))
                .await?;
            stream.send_data(count).await?;
        }
        Route::NotFound => {
            let r = http::Response::builder().status(404).body(()).expect("404");
            stream.send_response(r).await?;
        }
    }
    stream.finish().await
}

// ---------------------------------------------------------------- HTTP/1.1 + HTTP/2

async fn tcp_server(listener: TcpListener, tls: rustls::ServerConfig, quic_port: Option<u16>) {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    loop {
        let Ok((tcp, _)) = listener.accept().await else {
            continue;
        };
        TCP_CONNS.fetch_add(1, Ordering::SeqCst);
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let _ = tcp.set_nodelay(true);
            let Ok(tls) = acceptor.accept(tcp).await else {
                return;
            };
            if quic_port.is_none() && tls.get_ref().1.alpn_protocol() != Some(b"h2") {
                return;
            }
            let close = Arc::new(Notify::new());
            let svc_close = Arc::clone(&close);
            let svc =
                hyper::service::service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let close = Arc::clone(&svc_close);
                    async move {
                        let (parts, mut body) = req.into_parts();
                        let mut received = 0;
                        while let Some(Ok(f)) = body.frame().await {
                            received += f.data_ref().map_or(0, Bytes::len);
                        }
                        Ok::<_, Infallible>(tcp_respond(&parts.uri, &close, received, quic_port))
                    }
                });
            let mut builder =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
            builder
                .http2()
                .adaptive_window(true)
                .max_concurrent_streams(1024);
            let conn = builder.serve_connection(hyper_util::rt::TokioIo::new(tls), svc);
            tokio::pin!(conn);
            tokio::select! {
                _ = conn.as_mut() => {}
                () = close.notified() => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        });
    }
}

fn tcp_respond(
    uri: &http::Uri,
    close: &Notify,
    received: usize,
    quic_port: Option<u16>,
) -> http::Response<Body> {
    let (route, closing) = route(uri);
    let mut b = http::Response::builder().status(200);
    if let Some(port) = quic_port {
        b = b.header("alt-svc", format!(r#"h3=":{port}"; ma=3600"#));
    }
    if closing {
        b = b.header("connection", "close");
        close.notify_one();
    }
    let body: Body = match route {
        Route::Small => {
            b = b.header("content-type", "text/plain");
            Full::new(small()).boxed()
        }
        Route::Big => {
            b = b.header("content-type", "application/octet-stream");
            Full::new(big()).boxed()
        }
        Route::Sse => {
            b = b.header("content-type", "text/event-stream");
            let frames = sse_chunks()
                .iter()
                .map(|c| Ok::<_, Infallible>(Frame::data(c.clone())));
            StreamBody::new(futures_util::stream::iter(frames)).boxed()
        }
        Route::Upload(_) => {
            b = b.header("content-type", "text/plain");
            Full::new(Bytes::from(received.to_string())).boxed()
        }
        Route::NotFound => {
            b = b.status(404);
            Full::new(Bytes::new()).boxed()
        }
    };
    b.body(body).expect("response")
}

// ---------------------------------------------------------------- relay fronts

/// A TCP + UDP port pair relaying to `upstream` under `mode`; returns the port.
async fn front(upstream: SocketAddr, mode: Mode) -> u16 {
    let (port, udp, tcp) = bind_pair().await;
    udp.set_nonblocking(true).expect("nonblocking");
    let udp = Arc::new(UdpSocket::from_std(udp).expect("tokio udp"));
    tokio::spawn(udp_front(udp, upstream, mode));
    tokio::spawn(async move {
        while let Ok((mut down, _)) = tcp.accept().await {
            tokio::spawn(async move {
                let _ = down.set_nodelay(true);
                let Ok(mut up) = TcpStream::connect(upstream).await else {
                    return;
                };
                let _ = up.set_nodelay(true);
                match mode {
                    Mode::Loss { .. } => {
                        let _ = tokio::io::copy_bidirectional(&mut down, &mut up).await;
                    }
                    Mode::Rebind { .. } => tcp_cut_after(down, up, 1 << 20).await,
                }
            });
        }
    });
    port
}

/// Relay until `limit` bytes went downstream, then drop both sides (a rebinding
/// NAT forgets the mapping; TCP cannot follow).
async fn tcp_cut_after(down: TcpStream, up: TcpStream, limit: u64) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (mut dr, mut dw) = down.into_split();
    let (mut ur, mut uw) = up.into_split();
    let c2s = tokio::spawn(async move { tokio::io::copy(&mut dr, &mut uw).await });
    let mut buf = vec![0; 64 * 1024];
    let mut sent = 0u64;
    loop {
        match ur.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if dw.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                sent += n as u64;
                if sent >= limit {
                    TCP_CUTS.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
    }
    c2s.abort();
}

/// Per-client UDP session: an upstream socket (replaced on rebind) and its reader.
struct Session {
    up: Arc<UdpSocket>,
    reader: tokio::task::JoinHandle<()>,
    datagrams: u64,
}

/// xorshift64: deterministic loss pattern.
struct Rng(u64);

impl Rng {
    fn chance(&mut self, pct: u32) -> bool {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % 100) < u64::from(pct)
    }
}

async fn udp_front(front: Arc<UdpSocket>, upstream: SocketAddr, mode: Mode) {
    let pct = match mode {
        Mode::Loss { pct } => pct,
        Mode::Rebind { .. } => 0,
    };
    let mut sessions: HashMap<SocketAddr, Session> = HashMap::new();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut buf = vec![0; 65_536];
    loop {
        let Ok((n, client)) = front.recv_from(&mut buf).await else {
            continue;
        };
        let s = match sessions.entry(client) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let Ok(s) = session(&front, upstream, client, pct).await else {
                    continue;
                };
                e.insert(s)
            }
        };
        s.datagrams += 1;
        if let Mode::Rebind { every } = mode
            && s.datagrams % every == 0
            && let Ok(new) = session(&front, upstream, client, 0).await
        {
            s.reader.abort();
            *s = Session {
                datagrams: s.datagrams,
                ..new
            };
            REBINDS.fetch_add(1, Ordering::Relaxed);
        }
        if rng.chance(pct) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        RELAYED.fetch_add(1, Ordering::Relaxed);
        let _ = s.up.send(&buf[..n]).await;
    }
}

/// A fresh upstream socket for `client` (new source port) and its downstream reader.
async fn session(
    front: &Arc<UdpSocket>,
    upstream: SocketAddr,
    client: SocketAddr,
    pct: u32,
) -> std::io::Result<Session> {
    let up = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    udp_rcvbuf(&*up);
    up.connect(upstream).await?;
    let (r, f) = (Arc::clone(&up), Arc::clone(front));
    let mut rng = Rng(0xD1B5_4A32_D192_ED03 ^ u64::from(client.port()));
    let reader = tokio::spawn(async move {
        let mut buf = vec![0; 65_536];
        while let Ok(n) = r.recv(&mut buf).await {
            if rng.chance(pct) {
                DROPPED.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            RELAYED.fetch_add(1, Ordering::Relaxed);
            let _ = f.send_to(&buf[..n], client).await;
        }
    });
    Ok(Session {
        up,
        reader,
        datagrams: 0,
    })
}
