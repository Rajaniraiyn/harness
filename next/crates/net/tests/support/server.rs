//! The one loopback test server (SPEC §10.2 step 2): HTTP/1.1 over plaintext and TLS, plus a
//! second plaintext origin so "cross-origin" is testable without TLS. Std threads and sockets
//! only; one server per test process ([`start`]), shared by tests running in parallel.
//!
//! **U4 adds h2**: a further `Origin` whose acceptor wraps the TLS stream with ALPN `h2` and
//! hands it to an h2 framer; routes stay as they are. Today ALPN advertises `http/1.1` only.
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
//! | `/bytes` | `n` (1024), `chunked` (0) | `n` bytes, byte `i` = `i % 251`; chunked in 4 KiB chunks if `chunked=1` |
//! | `/echo` | | echoes the request body and `Content-Type`; `x-seen-authorization` mirrors `Authorization` |
//! | `/sse` | `n` (3), `gap_ms` (0), `size` (0) | chunked `text/event-stream`; event `i` is `data: <i> <size x 'x'>` (no space when `size=0`); `gap_ms` between events |
//! | `/stall` | `head` (0) | never answers; `head=1` first sends a head with `Content-Length: 10` and no body |
//! | `/short` | `declared` (100), `sent` (10) | declares `declared` bytes, sends `sent` (fewer), closes |
//! | `/long` | `declared` (10), `sent` (100) | declares `declared` bytes, sends `sent` (more), closes |
//! | `/redirect` | `to` (`/small`), `status` (302), `hops` (1), `cross` (0) | `hops > 1` redirects to itself with `hops - 1`; the last hop goes to `to` (percent-decoded), or with `cross=1` to the same path on the other plaintext origin (the TLS origin goes to the plain one) |
//! | `/close` | | 200 with `Connection: close`, then closes |
//! | `/ws` | | RFC 6455 echo: text and binary (fragments reassembled), ping to pong, close echoed then TCP close; unmasked client frames are a protocol error |
//! | anything else | | 404 |
//!
//! A request with `Connection: close` gets the header back and the connection closes after the
//! reply. Request bodies may be `Content-Length` or chunked; heads are capped at 64 KiB.

use std::fmt::{self, Write as _};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
#[cfg(net_test_tls)]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

#[cfg(net_test_tls)]
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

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
    /// Header fields in order, names as sent.
    pub(crate) headers: Vec<(String, String)>,
    /// Length of the (decoded) request body.
    pub(crate) body_len: usize,
    /// Serial number of the connection; equal serials mean keep-alive reuse.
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
    Tls,
}

/// The loopback server: plaintext, a second plaintext origin, and TLS, all HTTP/1.1.
pub(crate) struct Server {
    /// Indexed by `Origin as usize`.
    addrs: [SocketAddr; 3],
    #[cfg(net_test_tls)]
    cert: Vec<u8>,
    #[cfg(net_test_tls)]
    config: Arc<rustls::ServerConfig>,
    log: Mutex<Vec<Seen>>,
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
        let listeners = [(); 3].map(|()| TcpListener::bind("127.0.0.1:0").expect("bind loopback"));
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
            serial: AtomicU64::new(0),
        }));
        for (listener, origin) in
            listeners
                .into_iter()
                .zip([Origin::Plain, Origin::Alt, Origin::Tls])
        {
            // Without `--cfg net_test_tls` the TLS origin refuses connections (no TLS stack).
            if cfg!(net_test_tls) || origin != Origin::Tls {
                std::thread::spawn(move || accept(server, origin, &listener));
            }
        }
        server
    })
}

/// The self-signed certificate (DER) and the TLS server config, HTTP/1.1 by ALPN.
#[cfg(net_test_tls)]
fn tls() -> (Vec<u8>, Arc<rustls::ServerConfig>) {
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
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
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

    fn origin_url(&self, origin: Origin, path: &str) -> String {
        let scheme = if origin == Origin::Tls {
            "https"
        } else {
            "http"
        };
        format!("{scheme}://{}{path}", self.addrs[origin as usize])
    }
}

/// Accept loop: one thread per connection, each stamped with a serial number.
fn accept(server: &'static Server, origin: Origin, listener: &TcpListener) {
    for stream in listener.incoming().flatten() {
        let id = server.serial.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || {
            // A client hang-up ends the connection; there is nothing to report.
            let _ = stream.set_nodelay(true).and_then(|()| {
                #[cfg(net_test_tls)]
                if origin == Origin::Tls {
                    let tls = rustls::ServerConnection::new(Arc::clone(&server.config))
                        .map_err(io::Error::other)?;
                    return serve(server, origin, id, rustls::StreamOwned::new(tls, stream));
                }
                serve(server, origin, id, stream)
            });
        });
    }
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
    body: Vec<u8>,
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
struct Conn<'a, S> {
    reader: BufReader<S>,
    server: &'a Server,
    origin: Origin,
    close: bool,
}

impl<S: Read + Write> Conn<'_, S> {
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
            body,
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

    fn reply(&mut self, status: u16, headers: &[(&str, &str)], body: &[u8]) -> io::Result<()> {
        let len = body.len().to_string();
        let mut all = headers.to_vec();
        all.push(("Content-Length", &len));
        self.head(status, &all)?;
        self.out().write_all(body)?;
        self.out().flush()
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
        server,
        origin,
        close: false,
    };
    while !conn.close {
        let Some(head) = conn.read_head()? else {
            return Ok(());
        };
        let seen = Seen {
            method: head.method.clone(),
            path: head.target.clone(),
            headers: head.headers.clone(),
            body_len: head.body.len(),
            conn: id,
        };
        server
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
        route(&head, &mut conn)?;
    }
    Ok(())
}

/// The route table.
fn route<S: Read + Write>(h: &Head, c: &mut Conn<'_, S>) -> io::Result<()> {
    match h.path() {
        "/small" => c.reply(200, &[("Content-Type", "text/plain")], b"hello, world\n"),
        "/bytes" => bytes(h, c),
        "/echo" => echo(h, c),
        "/sse" => sse(h, c),
        "/stall" => stall(h, c),
        "/short" => mismatch(h, c, 100, 10),
        "/long" => mismatch(h, c, 10, 100),
        "/redirect" => redirect(h, c),
        "/close" => {
            c.close = true;
            c.reply(200, &[("Content-Type", "text/plain")], b"closing\n")
        }
        "/ws" => ws(h, c),
        _ => c.reply(404, &[], b""),
    }
}

/// The deterministic body pattern: byte `i` is `i % 251`.
fn pattern(n: usize) -> Vec<u8> {
    (0..251u8).cycle().take(n).collect()
}

fn bytes<S: Read + Write>(h: &Head, c: &mut Conn<'_, S>) -> io::Result<()> {
    let body = pattern(h.num("n", 1024));
    let ty = ("Content-Type", "application/octet-stream");
    if h.num("chunked", 0) == 0 {
        return c.reply(200, &[ty], &body);
    }
    c.head(200, &[ty, ("Transfer-Encoding", "chunked")])?;
    for part in body.chunks(4096) {
        c.chunk(part)?;
    }
    c.end_chunks()
}

fn echo<S: Read + Write>(h: &Head, c: &mut Conn<'_, S>) -> io::Result<()> {
    let mut headers = Vec::new();
    if let Some(v) = h.header("authorization") {
        headers.push(("x-seen-authorization", v));
    }
    if let Some(v) = h.header("content-type") {
        headers.push(("Content-Type", v));
    }
    c.reply(200, &headers, &h.body)
}

fn sse<S: Read + Write>(h: &Head, c: &mut Conn<'_, S>) -> io::Result<()> {
    let (n, gap, size) = (h.num("n", 3), h.num("gap_ms", 0), h.num("size", 0));
    let filler = if size == 0 {
        String::new()
    } else {
        format!(" {}", "x".repeat(size))
    };
    let headers = [
        ("Content-Type", "text/event-stream"),
        ("Cache-Control", "no-cache"),
        ("Transfer-Encoding", "chunked"),
    ];
    c.head(200, &headers)?;
    for i in 0..n {
        if i > 0 && gap > 0 {
            std::thread::sleep(Duration::from_millis(
                u64::try_from(gap).unwrap_or(u64::MAX),
            ));
        }
        c.chunk(format!("data: {i}{filler}\n\n").as_bytes())?;
    }
    c.end_chunks()
}

/// Hold the socket (optionally after a body-less head) until the client hangs up.
fn stall<S: Read + Write>(h: &Head, c: &mut Conn<'_, S>) -> io::Result<()> {
    if h.num("head", 0) == 1 {
        c.head(200, &[("Content-Length", "10")])?;
        c.out().flush()?;
    }
    c.close = true;
    let mut sink = [0u8; 256];
    while c.reader.read(&mut sink)? > 0 {}
    Ok(())
}

/// Declare `declared` bytes, send `sent`, close: truncated (`sent < declared`) or overlong.
fn mismatch<S: Read + Write>(
    h: &Head,
    c: &mut Conn<'_, S>,
    declared: usize,
    sent: usize,
) -> io::Result<()> {
    let declared = h.num("declared", declared).to_string();
    c.close = true;
    c.head(200, &[("Content-Length", &declared)])?;
    c.out().write_all(&pattern(h.num("sent", sent)))?;
    c.out().flush()
}

fn redirect<S: Read + Write>(h: &Head, c: &mut Conn<'_, S>) -> io::Result<()> {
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
        let other = if c.origin == Origin::Alt {
            Origin::Plain
        } else {
            Origin::Alt
        };
        c.server.origin_url(other, &pct_decode(to))
    } else {
        pct_decode(to)
    };
    c.reply(status, &[("Location", &location)], b"")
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

fn ws<S: Read + Write>(h: &Head, c: &mut Conn<'_, S>) -> io::Result<()> {
    let Some(key) = h.header("sec-websocket-key") else {
        return c.reply(400, &[], b"");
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
fn read_frame(r: &mut impl Read) -> io::Result<(bool, u8, Vec<u8>)> {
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
