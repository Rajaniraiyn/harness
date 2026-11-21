//! HTTP/3 loopback server for the `h3` group, run by the driver as a child.
//!
//! One port serves all three protocols: TCP (rustls, ALPN `h2` + `http/1.1`, hyper)
//! and UDP (quinn + h3) bound to the same number, so a client that tries QUIC on the
//! URL's port (WinHTTP, `h3_hints`) finds it. Same routes and bodies as the main
//! server (`/small`, `/big`, `/sse`); `?close` ends the connection after the
//! response (h1 `Connection: close`, h2 / h3 GOAWAY), which is how `handshake`
//! forces a new connection per GET on every protocol.
//!
//! Two fronts relay to it on their own TCP + UDP port pair:
//! - `loss`: drops `BENCH_LOSS_PCT` (2) % of datagrams each way (TCP relayed losslessly:
//!   userspace cannot drop TCP segments);
//! - `rebind`: moves its upstream UDP socket to a new source port every
//!   `BENCH_REBIND_EVERY` (400) client datagrams — a NAT rebinding as the server sees
//!   it — and cuts relayed TCP connections after 1 MiB (what a rebinding does to TCP);
//! - `delay`: a bottleneck path for UDP: 10 ms each way, 100 MB/s, a 10 ms tail-drop
//!   queue (see [`delay_front`]), so congestion control meets a real BDP and queue.
//!
//! `POST /upload` reads the request body and answers its length in bytes (text).
//!
//! Prints `direct <port>`, `loss <port>`, `rebind <port>`, `delay <port>` on stdout,
//! then serves until
//! stdin closes (the driver exiting). A `stats` line on stdin answers
//! `stats <tcp> <quic>`: connections accepted so far (TCP, QUIC incoming), so the
//! driver counts the connections each client run opened. Relay counters go to stderr
//! every second.

#![expect(clippy::print_stdout, clippy::print_stderr, reason = "child protocol")]

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Write as _;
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

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[tokio::main]
async fn main() {
    if let Ok(filter) = std::env::var("BENCH_H3_TRACE") {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::io::stderr)
            .init();
    }
    let (certs, key) = cert();
    let (port, udp, tcp) = bind_pair().await;
    quic_server(udp, certs.clone(), key.clone_key());
    tokio::spawn(tcp_server(
        tcp,
        tls_config(certs, key, &[b"h2", b"http/1.1"]),
    ));
    let upstream = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let loss = front(
        upstream,
        Mode::Loss {
            pct: env_u64("BENCH_LOSS_PCT", 2) as u32,
        },
    )
    .await;
    let rebind = front(
        upstream,
        Mode::Rebind {
            every: env_u64("BENCH_REBIND_EVERY", 400).max(1),
        },
    )
    .await;
    let delay = delay_front(upstream).await;
    println!("direct {port}\nloss {loss}\nrebind {rebind}\ndelay {delay}");
    let _ = std::io::stdout().flush();
    std::thread::spawn(|| {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if line.trim() == "stats" {
                println!(
                    "stats {} {}",
                    TCP_CONNS.load(Ordering::SeqCst),
                    QUIC_CONNS.load(Ordering::SeqCst)
                );
                let _ = std::io::stdout().flush();
            }
        }
        std::process::exit(0);
    });
    let mut last = (0, 0, 0, 0);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = (
            RELAYED.load(Ordering::Relaxed),
            DROPPED.load(Ordering::Relaxed),
            REBINDS.load(Ordering::Relaxed),
            TCP_CUTS.load(Ordering::Relaxed),
        );
        if now != last {
            eprintln!(
                "  [h3-server fronts] relayed {} dropped {} rebinds {} tcp_cuts {}",
                now.0, now.1, now.2, now.3
            );
            last = now;
        }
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

/// `BENCH_H3_DEBUG=1`: log h3 connection / stream errors to stderr.
fn debug() -> bool {
    static D: OnceLock<bool> = OnceLock::new();
    *D.get_or_init(|| std::env::var_os("BENCH_H3_DEBUG").is_some())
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
    let state = quinn::udp::UdpSocketState::new((&udp).into()).expect("udp state");
    if debug() {
        eprintln!(
            "  [h3-server] udp rcvbuf {:?}",
            state.recv_buffer_size((&udp).into())
        );
    }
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
            if debug() {
                eprintln!("  [h3-server] incoming from {}", incoming.remote_address());
            }
            tokio::spawn(async move {
                if let Ok(conn) = incoming.await
                    && let Err(e) = h3_conn(conn).await
                    && debug()
                {
                    eprintln!("  [h3-server] connection: {e}");
                }
            });
        }
    });
}

async fn h3_conn(conn: quinn::Connection) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let quic = conn.clone();
    let mut h3c: h3::server::Connection<h3_quinn::Connection, Bytes> = h3::server::builder()
        .send_grease(std::env::var_os("BENCH_H3_GREASE").is_some())
        .build(h3_quinn::Connection::new(conn))
        .await?;
    let (close_tx, mut close_rx) = mpsc::unbounded_channel::<()>();
    loop {
        tokio::select! {
            r = h3c.accept() => match r {
                Ok(Some(resolver)) => {
                    if debug() {
                        eprintln!("  [h3-server] request on {}", quic.stable_id());
                    }
                    let tx = close_tx.clone();
                    tokio::spawn(async move {
                        let (req, mut stream) = match resolver.resolve_request().await {
                            Ok(r) => r,
                            Err(e) => {
                                if debug() {
                                    eprintln!("  [h3-server] request: {e}");
                                }
                                return;
                            }
                        };
                        // Read the (empty, FIN-terminated) request side to the end: an
                        // unread receive side is STOP_SENDING'd (code 0) on drop, and
                        // WinHTTP answers that by closing the whole connection with
                        // H3_REQUEST_CANCELLED (BENCH_H3_STOP_SENDING=1 keeps it).
                        let mut received = 0;
                        if std::env::var_os("BENCH_H3_STOP_SENDING").is_none() {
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
                            Err(e) if debug() => eprintln!("  [h3-server] respond: {e}"),
                            _ => {}
                        }
                    });
                }
                Ok(None) => break,
                Err(e) => {
                    if debug() {
                        eprintln!("  [h3-server] accept: {e} ({:?}) stats {:?}", quic.close_reason(), quic.stats().frame_rx);
                    }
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
    if debug() {
        let st = quic.stats();
        eprintln!(
            "  [h3-server] closed: rx {} datagrams / {} B, tx {}, lost {} ({} B), congestion events {}",
            st.udp_rx.datagrams,
            st.udp_rx.bytes,
            st.udp_tx.datagrams,
            st.path.lost_packets,
            st.path.lost_bytes,
            st.path.congestion_events
        );
    }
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

async fn tcp_server(listener: TcpListener, tls: rustls::ServerConfig) {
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
                        Ok::<_, Infallible>(tcp_respond(&parts.uri, &close, received))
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

fn tcp_respond(uri: &http::Uri, close: &Notify, received: usize) -> http::Response<Body> {
    let (route, closing) = route(uri);
    let mut b = http::Response::builder().status(200);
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

// ---------------------------------------------------------------- delay front

/// A bottleneck link one way: datagrams leave at `rate` bytes/s after a fixed
/// `delay`; one that would wait in the queue longer than `queue` is dropped (a
/// tail-drop router buffer), so a sender overshooting the path sees loss the way it
/// would on a real one.
struct Link {
    q: std::sync::Mutex<LinkQueue>,
    cv: std::sync::Condvar,
    rate: f64,
    delay: Duration,
    queue: Duration,
}

struct LinkQueue {
    /// (due, datagram, destination): `None` = upstream (the session's socket).
    items: std::collections::VecDeque<(std::time::Instant, Vec<u8>, Dest)>,
    /// When the bottleneck finishes serializing what is queued.
    busy_until: std::time::Instant,
}

#[derive(Clone)]
enum Dest {
    Up(Arc<std::net::UdpSocket>),
    Down(Arc<std::net::UdpSocket>, SocketAddr),
}

impl Link {
    fn new(rate: f64, delay: Duration, queue: Duration) -> Arc<Self> {
        let link = Arc::new(Self {
            q: std::sync::Mutex::new(LinkQueue {
                items: std::collections::VecDeque::new(),
                busy_until: std::time::Instant::now(),
            }),
            cv: std::sync::Condvar::new(),
            rate,
            delay,
            queue,
        });
        let l = Arc::clone(&link);
        std::thread::spawn(move || l.run());
        link
    }

    fn push(&self, d: &[u8], dest: Dest) {
        let now = std::time::Instant::now();
        let mut q = self.q.lock().expect("link");
        let start = q.busy_until.max(now);
        if start - now > self.queue {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let done = start + Duration::from_secs_f64(d.len() as f64 / self.rate);
        q.busy_until = done;
        q.items.push_back((done + self.delay, d.to_vec(), dest));
        drop(q);
        self.cv.notify_one();
    }

    /// Deliver each datagram at its due time (`thread::sleep` is a
    /// high-resolution wait on Windows).
    fn run(&self) {
        loop {
            let mut q = self.q.lock().expect("link");
            let Some(&(due, ..)) = q.items.front() else {
                drop(self.cv.wait(q).expect("link"));
                continue;
            };
            let now = std::time::Instant::now();
            if due > now {
                drop(q);
                std::thread::sleep(due - now);
                continue;
            }
            let (_, d, dest) = q.items.pop_front().expect("front");
            drop(q);
            RELAYED.fetch_add(1, Ordering::Relaxed);
            let _ = match dest {
                Dest::Up(s) => s.send(&d),
                Dest::Down(s, to) => s.send_to(&d, to),
            };
        }
    }
}

/// The `delay` front: UDP through a [`Link`] each way (`BENCH_DELAY_MS` one-way, 10;
/// `BENCH_DELAY_MBPS` megabytes/s, 100; `BENCH_DELAY_QUEUE_MS` of queue, 10); TCP is
/// relayed without delay (h2 rows over it are no reference). Returns the port.
async fn delay_front(upstream: SocketAddr) -> u16 {
    let (port, udp, tcp) = bind_pair().await;
    let rate = env_u64("BENCH_DELAY_MBPS", 100) as f64 * 1e6;
    let delay = Duration::from_millis(env_u64("BENCH_DELAY_MS", 10));
    let queue = Duration::from_millis(env_u64("BENCH_DELAY_QUEUE_MS", 10));
    let (c2s, s2c) = (Link::new(rate, delay, queue), Link::new(rate, delay, queue));
    // Relay threads block (`udp_rcvbuf` leaves sockets non-blocking for tokio).
    udp.set_nonblocking(false).expect("blocking");
    let front = Arc::new(udp);
    std::thread::spawn(move || {
        let mut sessions: HashMap<SocketAddr, Arc<std::net::UdpSocket>> = HashMap::new();
        let mut buf = vec![0; 65_536];
        loop {
            let Ok((n, client)) = front.recv_from(&mut buf) else {
                continue;
            };
            let up = sessions.entry(client).or_insert_with(|| {
                let up = Arc::new(std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind"));
                up.connect(upstream).expect("connect");
                udp_rcvbuf(&*up);
                up.set_nonblocking(false).expect("blocking");
                let (r, f, back) = (Arc::clone(&up), Arc::clone(&front), Arc::clone(&s2c));
                std::thread::spawn(move || {
                    let mut buf = vec![0; 65_536];
                    while let Ok(n) = r.recv(&mut buf) {
                        back.push(&buf[..n], Dest::Down(Arc::clone(&f), client));
                    }
                });
                up
            });
            c2s.push(&buf[..n], Dest::Up(Arc::clone(up)));
        }
    });
    tokio::spawn(async move {
        while let Ok((mut down, _)) = tcp.accept().await {
            tokio::spawn(async move {
                if let Ok(mut up) = TcpStream::connect(upstream).await {
                    let _ = tokio::io::copy_bidirectional(&mut down, &mut up).await;
                }
            });
        }
    });
    port
}
