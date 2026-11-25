//! The one loopback test server (SPEC §10.2 step 2), shared by tests running in parallel.
//! Two plaintext HTTP/1.1 origins support cross-origin tests, and a third plaintext origin
//! accepts prior-knowledge HTTP/2 (h2c). With `--cfg net_test_tls`, a TLS origin also
//! advertises `h2` and `http/1.1`. One current-thread Tokio runtime serves all HTTP/2 connections.
//! Both protocols use the same routes and request log.
//!
//! # Isolating parallel tests
//!
//! Every route accepts an arbitrary `tag=<unique>` query parameter. [`Server::seen`] takes a
//! prefix such as `/small?tag=mytest`: the path must start with the prefix's path and every
//! `k=v` pair of the prefix's query must occur among the request's, in any order.
//!
//! # Routes
//!
//! | Route | Query parameters | Behaviour |
//! |---|---|---|
//! | `/small` | | 200, `Content-Length`, body `hello, world\n` |
//! | `/bytes` | `n` (1024), `chunked` (0) | `n` bytes, byte `i` = `i % 251`; streams in 4 KiB pieces without `Content-Length` if `chunked=1` |
//! | `/echo` | | echoes the request body and `Content-Type`; `x-seen-authorization` mirrors `Authorization` |
//! | `/sse` | `n` (3), `gap_ms` (0), `size` (0) | streams `text/event-stream`; event `i` is `data: <i> <size x 'x'>` (no space when `size=0`); `gap_ms` between events |
//! | `/stall` | `head` (0) | waits for disconnect or HTTP/2 stream cancellation; `head=1` first sends a head with `Content-Length: 10` |
//! | `/short` | `declared` (100), `sent` (10) | declares `declared` bytes, sends `sent` (fewer), then closes HTTP/1.1 or ends the HTTP/2 stream with the length mismatch |
//! | `/long` | `declared` (10), `sent` (100) | declares `declared` bytes, sends `sent` (more), then closes HTTP/1.1 or ends the HTTP/2 stream with the length mismatch |
//! | `/redirect` | `to` (`/small`), `status` (302), `hops` (1), `cross` (0) | `hops > 1` redirects to itself with `hops - 1`; the last hop goes to `to` (percent-decoded), or with `cross=1` to the same path on the other plaintext HTTP/1.1 origin (from TLS or h2c it goes to the primary plaintext origin) |
//! | `/close` | | 200 with `closing\n`. HTTP/1.1 sends `Connection: close` and closes. HTTP/2 sends graceful GOAWAY. |
//! | `/ws` | | HTTP/1.1 RFC 6455 echo: text and binary (fragments reassembled), ping to pong, close echoed then TCP close; unmasked frames are a protocol error; HTTP/2 responds with 404 |
//! | anything else | | 404 |
//!
//! HTTP/1.1 echoes `Connection: close` and closes after the reply. Streaming responses
//! use chunked framing on HTTP/1.1 and DATA on HTTP/2. Request heads are capped at 64 KiB.

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::future::poll_fn;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
#[cfg(net_test_tls)]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use bytes::Bytes;
#[cfg(net_test_tls)]
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncWrite};

const MAX_HEAD: usize = 64 * 1024;
const MAX_FRAME: u64 = 16 * 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// One request as the server saw it.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    /// Request method.
    pub(crate) method: String,
    /// Request target: path and query, as sent.
    pub(crate) path: String,
    /// Header fields, with repeated values preserved and HTTP/2 names lowercase.
    pub(crate) headers: Vec<(String, String)>,
    /// Length of the (decoded) request body.
    pub(crate) body_len: usize,
    /// Serial number of the connection, shared by every HTTP/2 stream on it.
    pub(crate) conn: u64,
}

impl Seen {
    /// The first header named `name` (case-insensitive).
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }

    fn matches(&self, prefix: &str) -> bool {
        let (want_path, want) = prefix.split_once('?').unwrap_or((prefix, ""));
        let (path, query) = self.path.split_once('?').unwrap_or((&self.path, ""));
        path.starts_with(want_path) && pairs(want).all(|w| pairs(query).any(|q| q == w))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Origin {
    Plain,
    Alt,
    /// Prior-knowledge plaintext HTTP/2.
    H2c,
    /// A plaintext origin no test shares, for tests that observe connection reuse.
    Solo,
    #[cfg(net_test_tls)]
    Tls,
}

/// How many origins listen.
const ORIGINS: usize = if cfg!(net_test_tls) { 5 } else { 4 };

/// The shared loopback server and request log.
pub(crate) struct Server {
    /// Indexed by `Origin as usize`.
    addrs: [SocketAddr; ORIGINS],
    #[cfg(net_test_tls)]
    cert: Vec<u8>,
    #[cfg(net_test_tls)]
    config: Arc<rustls::ServerConfig>,
    log: Mutex<Vec<Seen>>,
    /// The stalled requests whose client has left, and the signal that one more did.
    closed: (Mutex<Vec<Seen>>, Condvar),
    serial: AtomicU64,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("addrs", &self.addrs)
            .finish_non_exhaustive()
    }
}

/// Start (once per process) and return the shared server.
///
/// # Panics
/// If the loopback listeners or the self-signed certificate cannot be created.
pub(crate) fn start() -> &'static Server {
    static SERVER: OnceLock<&'static Server> = OnceLock::new();
    SERVER.get_or_init(|| {
        let listeners =
            [(); ORIGINS].map(|()| TcpListener::bind("127.0.0.1:0").expect("bind loopback"));
        let addrs = listeners
            .each_ref()
            .map(|l| l.local_addr().expect("local addr"));
        #[cfg(net_test_tls)]
        let (cert, config) = tls();
        let server: &'static Server = Box::leak(Box::new(Server {
            addrs,
            #[cfg(net_test_tls)]
            cert,
            #[cfg(net_test_tls)]
            config,
            log: Mutex::new(Vec::new()),
            closed: (Mutex::new(Vec::new()), Condvar::new()),
            serial: AtomicU64::new(0),
        }));
        #[cfg(net_test_tls)]
        let [plain, alt, h2c, solo, tls] = listeners;
        #[cfg(not(net_test_tls))]
        let [plain, alt, h2c, solo] = listeners;
        for (listener, origin) in [
            (plain, Origin::Plain),
            (alt, Origin::Alt),
            (solo, Origin::Solo),
        ] {
            spawn("loopback-accept", move || accept(server, origin, &listener));
        }
        #[cfg(net_test_tls)]
        std::thread::spawn(move || h2_runtime(server, h2c, tls));
        #[cfg(not(net_test_tls))]
        std::thread::spawn(move || h2_runtime(server, h2c));
        server
    })
}

/// The self-signed certificate (DER) and the TLS server config.
#[cfg(net_test_tls)]
pub(crate) fn tls() -> (Vec<u8>, Arc<rustls::ServerConfig>) {
    let ck = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned(), "localhost".to_owned()])
        .expect("self-signed cert");
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(vec![ck.cert.der().clone()], key)
        .expect("server cert");
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    (ck.cert.der().to_vec(), Arc::new(config))
}

impl Server {
    /// Absolute URL for `path` (with query) on the plaintext origin.
    pub(crate) fn url(&self, path: &str) -> String {
        self.origin_url(Origin::Plain, path)
    }

    /// Absolute URL for `path` on the TLS origin.
    #[cfg(net_test_tls)]
    pub(crate) fn tls_url(&self, path: &str) -> String {
        self.origin_url(Origin::Tls, path)
    }

    /// Absolute URL for `path` on the prior-knowledge plaintext HTTP/2 origin.
    pub(crate) fn h2c_url(&self, path: &str) -> String {
        self.origin_url(Origin::H2c, path)
    }

    /// Absolute URL for `path` on the plaintext origin that only the caller uses. The OS
    /// stack may pool connections across clients, so a test that asserts on which connection
    /// served a request needs an origin no concurrently running test can borrow from.
    pub(crate) fn solo_url(&self, path: &str) -> String {
        self.origin_url(Origin::Solo, path)
    }

    /// Absolute URL for `path` on the second plaintext origin (another port, so cross-origin).
    pub(crate) fn alt_url(&self, path: &str) -> String {
        self.origin_url(Origin::Alt, path)
    }

    /// Socket address of the plaintext origin.
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addrs[Origin::Plain as usize]
    }

    /// Socket address of the TLS origin.
    #[cfg(net_test_tls)]
    pub(crate) fn tls_addr(&self) -> SocketAddr {
        self.addrs[Origin::Tls as usize]
    }

    /// DER of the self-signed certificate (valid for `127.0.0.1` and `localhost`), to trust.
    #[cfg(net_test_tls)]
    pub(crate) fn cert_der(&self) -> &[u8] {
        &self.cert
    }

    /// Every request recorded so far that matches `path_prefix` (see the module docs).
    pub(crate) fn seen(&self, path_prefix: &str) -> Vec<Seen> {
        let log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        log.iter()
            .filter(|s| s.matches(path_prefix))
            .cloned()
            .collect()
    }

    /// Blocks until a stalled request (`/stall`) matching `path_prefix` has seen its client
    /// disconnect, and returns how many have by then; `0` after a generous bound, which only
    /// a failing test reaches.
    pub(crate) fn wait_disconnected(&self, path_prefix: &str) -> usize {
        let (closed, signal) = &self.closed;
        let matching =
            |closed: &Vec<Seen>| closed.iter().filter(|s| s.matches(path_prefix)).count();
        let (closed, _) = signal
            .wait_timeout_while(
                closed.lock().unwrap_or_else(PoisonError::into_inner),
                Duration::from_secs(30),
                |closed| matching(closed) == 0,
            )
            .unwrap_or_else(PoisonError::into_inner);
        matching(&closed)
    }

    fn seen_of(head: &Head, conn: u64) -> Seen {
        Seen {
            method: head.method.clone(),
            path: head.target.clone(),
            headers: head.headers.clone(),
            body_len: head.body.len(),
            conn,
        }
    }

    fn record(&self, head: &Head, conn: u64) {
        let seen = Self::seen_of(head, conn);
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
    }

    /// The client of a stalled request left.
    fn disconnected(&self, head: &Head, conn: u64) {
        let (closed, signal) = &self.closed;
        closed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Self::seen_of(head, conn));
        signal.notify_all();
    }

    fn origin_url(&self, origin: Origin, path: &str) -> String {
        let scheme = "http";
        #[cfg(net_test_tls)]
        let scheme = if origin == Origin::Tls {
            "https"
        } else {
            scheme
        };
        format!("{scheme}://{}{path}", self.addrs[origin as usize])
    }
}

/// A thread named `loopback-*`: the thread census of a client under test sets the server's
/// threads apart by that prefix.
fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(f)
        .expect("spawn a loopback server thread");
}

/// Accept loop: one thread per connection, each stamped with a serial number.
fn accept(server: &'static Server, origin: Origin, listener: &TcpListener) {
    for stream in listener.incoming().flatten() {
        let id = server.serial.fetch_add(1, Ordering::Relaxed);
        spawn("loopback-conn", move || {
            // A client hang-up ends the connection; there is nothing to report.
            let _ = stream
                .set_nodelay(true)
                .and_then(|()| serve(server, origin, id, stream));
        });
    }
}

/// One current-thread runtime serves every HTTP/2 connection (and, with TLS, its HTTP/1.1 ones).
fn h2_runtime(server: &'static Server, h2c: TcpListener, #[cfg(net_test_tls)] tls: TcpListener) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test server runtime");
    runtime.block_on(async {
        let listener = |socket: TcpListener| {
            socket.set_nonblocking(true).expect("nonblocking listener");
            tokio::net::TcpListener::from_std(socket).expect("register listener")
        };
        #[cfg(net_test_tls)]
        tokio::spawn(accept_tls(server, listener(tls)));
        let h2c = listener(h2c);
        loop {
            let Ok((stream, _)) = h2c.accept().await else {
                continue;
            };
            let id = server.serial.fetch_add(1, Ordering::Relaxed);
            let _ = stream.set_nodelay(true);
            tokio::spawn(serve_h2(server, Origin::H2c, id, stream));
        }
    });
}

#[cfg(net_test_tls)]
async fn accept_tls(server: &'static Server, listener: tokio::net::TcpListener) {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(&server.config));
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let id = server.serial.fetch_add(1, Ordering::Relaxed);
        let _ = stream.set_nodelay(true);
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let Ok(tls) = acceptor.accept(stream).await else {
                return;
            };
            if tls.get_ref().1.alpn_protocol() == Some(b"h2") {
                let _ = serve_h2(server, Origin::Tls, id, tls).await;
            } else {
                // HTTP/1.1 uses blocking reads, including for stalled requests.
                let io = tokio_util::io::SyncIoBridge::new(tls);
                tokio::task::spawn_blocking(move || serve(server, Origin::Tls, id, io));
            }
        });
    }
}

async fn serve_h2(
    server: &'static Server,
    origin: Origin,
    id: u64,
    io: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<(), h2::Error> {
    let mut conn = h2::server::Builder::new()
        .max_header_list_size(u32::try_from(MAX_HEAD).expect("64 KiB"))
        .handshake(io)
        .await?;
    let mut streams = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            result = streams.join_next(), if !streams.is_empty() => {
                if matches!(result, Some(Ok(Ok(true)))) {
                    conn.graceful_shutdown();
                }
            }
            request = conn.accept() => {
                let Some(request) = request else {
                    return Ok(());
                };
                let (request, respond) = request?;
                streams.spawn(serve_h2_stream(server, origin, id, request, respond));
            }
        }
    }
}

async fn serve_h2_stream(
    server: &Server,
    origin: Origin,
    id: u64,
    request: http::Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
) -> Result<bool, h2::Error> {
    let (parts, mut recv) = request.into_parts();
    let mut body = Vec::new();
    while let Some(data) = recv.data().await {
        let data = data?;
        recv.flow_control().release_capacity(data.len())?;
        body.extend_from_slice(&data);
    }
    let head = Head {
        method: parts.method.as_str().to_owned(),
        target: parts
            .uri
            .path_and_query()
            .map_or("", http::uri::PathAndQuery::as_str)
            .to_owned(),
        headers: parts
            .headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body: body.into(),
    };
    server.record(&head, id);
    let reply = match route(&head, server, origin) {
        Route::Reply(reply) => reply,
        Route::WebSocket => Reply::new(404, Payload::Fixed(Bytes::new())),
        Route::Silent => {
            poll_fn(|cx| respond.poll_reset(cx)).await?;
            return Ok(false);
        }
    };
    let mut response = http::Response::builder().status(reply.status);
    for (name, value) in reply.headers {
        response = response.header(name, value.as_ref());
    }
    let response = response.body(()).map_err(|_| h2::Reason::INTERNAL_ERROR)?;
    let header_only = parts.method == http::Method::HEAD;
    let mut send = respond.send_response(response, header_only)?;
    let close = matches!(reply.payload, Payload::Close(_));
    if !header_only {
        match reply.payload {
            Payload::Fixed(body)
            | Payload::Close(body)
            | Payload::Lapse(body, _)
            | Payload::Mismatch { body, .. } => {
                send_h2_data(&mut send, body).await?;
            }
            Payload::Pattern { n, .. } => {
                for piece in Pieces::new(n) {
                    send_h2_data(&mut send, piece).await?;
                }
            }
            Payload::Events(events) => {
                for (i, data) in events.data().enumerate() {
                    if i > 0 && !events.gap.is_zero() {
                        tokio::select! {
                            () = tokio::time::sleep(events.gap) => {}
                            reset = poll_fn(|cx| send.poll_reset(cx)) => {
                                return Err(reset?.into());
                            }
                        }
                    }
                    send_h2_data(&mut send, data).await?;
                }
            }
            Payload::Stall => {
                poll_fn(|cx| send.poll_reset(cx)).await?;
                return Ok(false);
            }
        }
        send.send_data(Bytes::new(), true)?;
    }
    Ok(close)
}

async fn send_h2_data(send: &mut h2::SendStream<Bytes>, mut body: Bytes) -> Result<(), h2::Error> {
    while !body.is_empty() {
        send.reserve_capacity(body.len());
        let mut capacity = send.capacity();
        while capacity == 0 {
            capacity = poll_fn(|cx| send.poll_capacity(cx))
                .await
                .ok_or(h2::Reason::STREAM_CLOSED)??;
        }
        let data = body.split_to(capacity.min(body.len()));
        send.send_data(data, false)?;
    }
    Ok(())
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

fn eof() -> io::Error {
    io::ErrorKind::UnexpectedEof.into()
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn pairs(query: &str) -> impl Iterator<Item = (&str, &str)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
}

/// A parsed request head plus its decoded body.
struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Bytes,
}

impl Head {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    /// Raw (still percent-encoded) value of query parameter `name`.
    fn param(&self, name: &str) -> Option<&str> {
        let (_, query) = self.target.split_once('?')?;
        pairs(query).find(|(k, _)| *k == name).map(|(_, v)| v)
    }

    fn num(&self, name: &str, default: usize) -> usize {
        self.param(name)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }
}

/// One connection: buffered reads, reply helpers, and the "close after this reply" flag.
struct Conn<S> {
    reader: BufReader<S>,
    close: bool,
}

impl<S: Read + Write> Conn<S> {
    fn out(&mut self) -> &mut S {
        self.reader.get_mut()
    }

    /// One line without its terminator, or `None` at a clean EOF; spends `budget`.
    fn line(&mut self, budget: &mut usize) -> io::Result<Option<String>> {
        if *budget == 0 {
            return Err(bad("head too large"));
        }
        let mut s = String::new();
        let limit = u64::try_from(*budget).unwrap_or(u64::MAX);
        let n = (&mut self.reader).take(limit).read_line(&mut s)?;
        if n == 0 {
            return Ok(None);
        }
        if !s.ends_with('\n') {
            return Err(bad("head too large or truncated"));
        }
        *budget -= n;
        Ok(Some(s.trim_end_matches(['\r', '\n']).to_owned()))
    }

    fn read_head(&mut self) -> io::Result<Option<Head>> {
        let mut budget = MAX_HEAD;
        let Some(line) = self.line(&mut budget)? else {
            return Ok(None);
        };
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            return Err(bad("request line"));
        };
        let mut headers = Vec::new();
        loop {
            let line = self.line(&mut budget)?.ok_or_else(eof)?;
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').ok_or_else(|| bad("header line"))?;
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
        self.close |= header(&headers, "connection")
            .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close")));
        let body = self.read_body(&headers)?;
        Ok(Some(Head {
            method: method.to_owned(),
            target: target.to_owned(),
            headers,
            body: body.into(),
        }))
    }

    fn read_body(&mut self, headers: &[(String, String)]) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        let chunked = header(headers, "transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        if chunked {
            loop {
                let mut budget = MAX_HEAD;
                let line = self.line(&mut budget)?.ok_or_else(eof)?;
                let size = line.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(size, 16).map_err(|_| bad("chunk size"))?;
                if size == 0 {
                    while !self.line(&mut budget)?.ok_or_else(eof)?.is_empty() {}
                    return Ok(body);
                }
                let start = body.len();
                body.resize(start + size, 0);
                self.reader.read_exact(&mut body[start..])?;
                self.line(&mut budget)?.ok_or_else(eof)?;
            }
        }
        if let Some(len) = header(headers, "content-length") {
            body.resize(len.parse().map_err(|_| bad("content-length"))?, 0);
            self.reader.read_exact(&mut body)?;
        }
        Ok(body)
    }

    /// Write a status line and headers (plus `Connection: close` if this reply ends the connection).
    fn head(&mut self, status: u16, headers: &[(&str, &str)]) -> io::Result<()> {
        let mut s = format!("HTTP/1.1 {status} {}\r\n", reason(status));
        for (k, v) in headers {
            let _ = write!(s, "{k}: {v}\r\n");
        }
        if self.close {
            s.push_str("Connection: close\r\n");
        }
        s.push_str("\r\n");
        self.out().write_all(s.as_bytes())
    }

    /// One chunk of a chunked body, flushed.
    fn chunk(&mut self, data: &[u8]) -> io::Result<()> {
        let mut buf = format!("{:x}\r\n", data.len()).into_bytes();
        buf.extend_from_slice(data);
        buf.extend_from_slice(b"\r\n");
        self.out().write_all(&buf)?;
        self.out().flush()
    }

    /// The terminating chunk of a chunked body.
    fn end_chunks(&mut self) -> io::Result<()> {
        self.out().write_all(b"0\r\n\r\n")?;
        self.out().flush()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        101 => "Switching Protocols",
        200 => "OK",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        404 => "Not Found",
        _ => "Status",
    }
}

/// Keep-alive loop: serve requests in sequence until a close is due or the client leaves.
fn serve<S: Read + Write>(server: &Server, origin: Origin, id: u64, io: S) -> io::Result<()> {
    let mut conn = Conn {
        reader: BufReader::new(io),
        close: false,
    };
    while !conn.close {
        let Some(head) = conn.read_head()? else {
            return Ok(());
        };
        server.record(&head, id);
        let reply = match route(&head, server, origin) {
            Route::Reply(reply) => reply,
            Route::Silent => {
                let left = conn.wait_disconnect();
                server.disconnected(&head, id);
                return left;
            }
            Route::WebSocket => {
                ws(&head, &mut conn)?;
                continue;
            }
        };
        let stalls = matches!(reply.payload, Payload::Stall);
        let replied = conn.respond(reply);
        if stalls {
            server.disconnected(&head, id);
        }
        replied?;
    }
    Ok(())
}

enum Route<'a> {
    Reply(Reply<'a>),
    Silent,
    WebSocket,
}

struct Reply<'a> {
    status: u16,
    headers: Vec<(&'static str, Cow<'a, str>)>,
    payload: Payload,
}

enum Payload {
    Fixed(Bytes),
    Close(Bytes),
    /// A keep-alive reply, then the connection lapses after the delay.
    Lapse(Bytes, Duration),
    /// `n` bytes of the pattern, made piece by piece as they are written (the server never
    /// holds the response, so a process-wide memory measure sees only the client's queue);
    /// `chunked` streams them without a `Content-Length`.
    Pattern {
        n: usize,
        chunked: bool,
    },
    Events(Events),
    Stall,
    Mismatch {
        declared: usize,
        body: Bytes,
    },
}

impl<'a> Reply<'a> {
    fn new(status: u16, payload: Payload) -> Self {
        let len = match &payload {
            Payload::Fixed(body) | Payload::Close(body) | Payload::Lapse(body, _) => {
                Some(body.len())
            }
            Payload::Mismatch { declared, .. } => Some(*declared),
            Payload::Stall => Some(10),
            Payload::Pattern { n, chunked: false } => Some(*n),
            Payload::Pattern { chunked: true, .. } | Payload::Events(_) => None,
        };
        let mut reply = Self {
            status,
            headers: Vec::new(),
            payload,
        };
        if let Some(len) = len {
            reply = reply.header("Content-Length", len.to_string());
        }
        reply
    }

    fn header(mut self, name: &'static str, value: impl Into<Cow<'a, str>>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

struct Events {
    n: usize,
    gap: Duration,
    filler: String,
}

impl Events {
    fn new(h: &Head) -> Self {
        let size = h.num("size", 0);
        Self {
            n: h.num("n", 3),
            gap: Duration::from_millis(u64::try_from(h.num("gap_ms", 0)).unwrap_or(u64::MAX)),
            filler: if size == 0 {
                String::new()
            } else {
                format!(" {}", "x".repeat(size))
            },
        }
    }

    fn data(&self) -> impl Iterator<Item = Bytes> {
        (0..self.n).map(|i| Bytes::from(format!("data: {i}{}\n\n", self.filler)))
    }
}

/// The route table, independent of wire framing.
fn route<'a>(h: &'a Head, server: &Server, origin: Origin) -> Route<'a> {
    let text = |payload| Reply::new(200, payload).header("Content-Type", "text/plain");
    let reply = match h.path() {
        "/small" => text(Payload::Fixed(Bytes::from_static(b"hello, world\n"))),
        "/bytes" => {
            let payload = Payload::Pattern {
                n: h.num("n", 1024),
                chunked: h.num("chunked", 0) != 0,
            };
            Reply::new(200, payload).header("Content-Type", "application/octet-stream")
        }
        "/echo" => {
            let mut reply = Reply::new(200, Payload::Fixed(h.body.clone()));
            for (name, source) in [
                ("x-seen-authorization", "authorization"),
                ("Content-Type", "content-type"),
            ] {
                if let Some(value) = h.header(source) {
                    reply = reply.header(name, value);
                }
            }
            reply
        }
        "/sse" => Reply::new(200, Payload::Events(Events::new(h)))
            .header("Content-Type", "text/event-stream")
            .header("Cache-Control", "no-cache"),
        "/stall" if h.num("head", 0) == 1 => Reply::new(200, Payload::Stall),
        "/stall" => return Route::Silent,
        "/short" => mismatch(h, 100, 10),
        "/long" => mismatch(h, 10, 100),
        "/redirect" => redirect(h, server, origin),
        "/close" => text(Payload::Close(Bytes::from_static(b"closing\n"))),
        "/lapse" => {
            let after = Duration::from_millis(u64::try_from(h.num("ms", 0)).unwrap_or(u64::MAX));
            text(Payload::Lapse(Bytes::from_static(b"ok"), after))
        }
        "/ws" => return Route::WebSocket,
        _ => Reply::new(404, Payload::Fixed(Bytes::new())),
    };
    #[cfg(net_test_tls)]
    let reply = if matches!(origin, Origin::Tls)
        && let Ok(port) = u16::try_from(h.num("h3_port", 0))
        && port != 0
    {
        reply.header("Alt-Svc", format!("h3=\":{port}\""))
    } else {
        reply
    };
    Route::Reply(reply)
}

/// The pattern of `n` bytes in pieces of at most 4 KiB, made as they are asked for.
struct Pieces {
    at: usize,
    end: usize,
}

impl Pieces {
    fn new(n: usize) -> Self {
        Self { at: 0, end: n }
    }
}

impl Iterator for Pieces {
    type Item = Bytes;

    fn next(&mut self) -> Option<Bytes> {
        let len = (self.end - self.at).min(4096);
        if len == 0 {
            return None;
        }
        let piece = (self.at..self.at + len)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        self.at += len;
        Some(Bytes::from(piece))
    }
}

/// The deterministic body pattern: byte `i` is `i % 251`.
fn pattern(n: usize) -> Bytes {
    Bytes::from((0..251u8).cycle().take(n).collect::<Vec<_>>())
}

impl<S: Read + Write> Conn<S> {
    fn respond(&mut self, reply: Reply<'_>) -> io::Result<()> {
        let mut headers: Vec<_> = reply
            .headers
            .iter()
            .map(|(k, v)| (*k, v.as_ref()))
            .collect();
        if matches!(
            reply.payload,
            Payload::Pattern { chunked: true, .. } | Payload::Events(_)
        ) {
            headers.push(("Transfer-Encoding", "chunked"));
        }
        self.close |= matches!(reply.payload, Payload::Close(_) | Payload::Mismatch { .. });
        self.head(reply.status, &headers)?;
        match reply.payload {
            Payload::Fixed(body) | Payload::Close(body) | Payload::Mismatch { body, .. } => {
                self.out().write_all(&body)?;
                self.out().flush()
            }
            Payload::Lapse(body, after) => {
                self.out().write_all(&body)?;
                self.out().flush()?;
                std::thread::sleep(after);
                self.close = true;
                Ok(())
            }
            Payload::Pattern { n, chunked } => {
                for piece in Pieces::new(n) {
                    if chunked {
                        self.chunk(&piece)?;
                    } else {
                        self.out().write_all(&piece)?;
                    }
                }
                if chunked {
                    self.end_chunks()
                } else {
                    self.out().flush()
                }
            }
            Payload::Events(events) => {
                for (i, data) in events.data().enumerate() {
                    if i > 0 && !events.gap.is_zero() {
                        std::thread::sleep(events.gap);
                    }
                    self.chunk(&data)?;
                }
                self.end_chunks()
            }
            Payload::Stall => {
                self.out().flush()?;
                self.wait_disconnect()
            }
        }
    }

    fn wait_disconnect(&mut self) -> io::Result<()> {
        self.close = true;
        let mut sink = [0u8; 256];
        while self.reader.read(&mut sink)? > 0 {}
        Ok(())
    }
}

fn mismatch(h: &Head, declared: usize, sent: usize) -> Reply<'_> {
    Reply::new(
        200,
        Payload::Mismatch {
            declared: h.num("declared", declared),
            body: pattern(h.num("sent", sent)),
        },
    )
}

fn redirect<'a>(h: &'a Head, server: &Server, origin: Origin) -> Reply<'a> {
    let status = h
        .param("status")
        .and_then(|v| v.parse().ok())
        .unwrap_or(302);
    let hops = h.num("hops", 1);
    let to = h.param("to").unwrap_or("/small");
    let cross = h.param("cross") == Some("1");
    let location = if hops > 1 {
        let tag = h
            .param("tag")
            .map_or_else(String::new, |t| format!("tag={t}&"));
        let cross = if cross { "&cross=1" } else { "" };
        format!(
            "/redirect?{tag}to={to}&status={status}&hops={}{cross}",
            hops - 1
        )
    } else if cross {
        let other = if origin == Origin::Plain {
            Origin::Alt
        } else {
            Origin::Plain
        };
        server.origin_url(other, &pct_decode(to))
    } else {
        pct_decode(to)
    };
    Reply::new(status, Payload::Fixed(Bytes::new())).header("Location", location)
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---- WebSocket (RFC 6455) ---------------------------------------------------------------

fn ws<S: Read + Write>(h: &Head, c: &mut Conn<S>) -> io::Result<()> {
    let Some(key) = h.header("sec-websocket-key") else {
        return c.respond(Reply::new(400, Payload::Fixed(Bytes::new())));
    };
    let accept = base64(&sha1(format!("{key}{WS_GUID}").as_bytes()));
    let headers = [
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Accept", &accept),
    ];
    c.head(101, &headers)?;
    c.out().flush()?;
    c.close = true;
    let mut partial: Option<(u8, Vec<u8>)> = None;
    loop {
        let (fin, op, payload) = read_frame(&mut c.reader)?;
        match op {
            0x8 => return write_frame(c.out(), 0x8, &payload),
            0x9 => write_frame(c.out(), 0xA, &payload)?,
            0xA => {}
            0x0..=0x2 => {
                let (kind, mut data) = match (op, partial.take()) {
                    (0, Some(p)) => p,
                    (0, None) | (_, Some(_)) => return Err(bad("unexpected continuation state")),
                    (kind, None) => (kind, Vec::new()),
                };
                data.extend_from_slice(&payload);
                if fin {
                    write_frame(c.out(), kind, &data)?;
                } else {
                    partial = Some((kind, data));
                }
            }
            _ => return Err(bad("reserved opcode")),
        }
    }
}

/// Read one client frame and unmask it; an unmasked client frame is an error.
pub(crate) fn read_frame(r: &mut impl Read) -> io::Result<(bool, u8, Vec<u8>)> {
    let mut h = [0u8; 2];
    r.read_exact(&mut h)?;
    if h[1] & 0x80 == 0 {
        return Err(bad("unmasked client frame"));
    }
    let len = match h[1] & 0x7f {
        126 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            u64::from(u16::from_be_bytes(b))
        }
        127 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            u64::from_be_bytes(b)
        }
        n => u64::from(n),
    };
    if len > MAX_FRAME {
        return Err(bad("frame too large"));
    }
    let mut mask = [0u8; 4];
    r.read_exact(&mut mask)?;
    let mut payload = vec![0; usize::try_from(len).map_err(|_| bad("frame too large"))?];
    r.read_exact(&mut payload)?;
    for (b, m) in payload.iter_mut().zip(mask.iter().cycle()) {
        *b ^= m;
    }
    Ok((h[0] & 0x80 != 0, h[0] & 0x0f, payload))
}

/// Write one unmasked, final frame.
fn write_frame(w: &mut impl Write, op: u8, payload: &[u8]) -> io::Result<()> {
    let mut f = vec![0x80 | op];
    let n = payload.len();
    match n {
        0..=125 => f.push(u8::try_from(n).expect("below 126")),
        126..=0xffff => {
            f.push(126);
            f.extend_from_slice(&u16::try_from(n).expect("below 2^16").to_be_bytes());
        }
        _ => {
            f.push(127);
            f.extend_from_slice(&u64::try_from(n).expect("usize fits u64").to_be_bytes());
        }
    }
    f.extend_from_slice(payload);
    w.write_all(&f)?;
    w.flush()
}

/// SHA-1 (FIPS 180-4), for the handshake only.
#[expect(clippy::many_single_char_names, reason = "FIPS 180-4 names")]
fn sha1(msg: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut data = msg.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&(u64::try_from(msg.len()).expect("usize fits u64") * 8).to_be_bytes());
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (wi, b) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *wi = u32::from_be_bytes(*b);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (o, x) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in bytes.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            s.push(if i <= c.len() {
                char::from(T[usize::try_from((n >> (18 - 6 * i)) & 63).expect("6 bits")])
            } else {
                '='
            });
        }
    }
    s
}

/// Accepts one connection on `listener` and completes the WebSocket upgrade by hand, for tests
/// that must see exactly which frames the client wrote and in which order. Returns the stream
/// and a reader over it.
pub(crate) fn raw_ws_accept(
    listener: &std::net::TcpListener,
) -> (std::net::TcpStream, io::BufReader<std::net::TcpStream>) {
    let (mut stream, _) = listener.accept().expect("accept");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut key = String::new();
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).expect("head"), 0, "EOF in head");
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("sec-websocket-key")
        {
            value.trim().clone_into(&mut key);
        }
    }
    let accept = base64(&sha1(format!("{key}{WS_GUID}").as_bytes()));
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    )
    .expect("101");
    (stream, reader)
}
