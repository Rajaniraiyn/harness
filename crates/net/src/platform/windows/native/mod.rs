//! Native Windows transport ([`Transport::Native`]): our own HTTP/1.1,
//! HTTP/2 and WebSocket framing over non-blocking Winsock driven by `rt`'s
//! reactor, with TLS from `SChannel` through SSPI. Everything runs as `rt`
//! tasks on the caller's runtime (the reactor's one drain thread included),
//! so `rt`'s QoS and wake batching apply end to end.
//!
//! - [`tcp`] — resolve (`GetAddrInfoExW`), Happy Eyeballs connect, socket I/O.
//! - [`tls`] — `SChannel` handshake + the [`tls::Record`] seam.
//! - [`stream`] — plain / TLS byte stream with an in-place receive buffer.
//! - [`h1`] — HTTP/1.1 framing; [`pool`] — keep-alive pool.
//!
//! Requests the native stack does not serve go to `WinHTTP` unchanged:
//! HTTP/3 (`Prepared::h3`), an explicit proxy, a system proxy that resolves
//! to one, and `Negotiate` / `NTLM` challenges (default credentials).
//! Policies are the core's (`policy.rs`): redirects follow
//! [`policy::redirect`] (RFC 9110 method rewrite, credentials stripped
//! cross-origin), timeouts map onto `rt` timers (`connect` = resolve + TCP +
//! TLS, `idle` = longest gap between received bytes), errors onto
//! [`NetError`].
//!
//! [`Transport::Native`]: crate::Transport::Native

mod h1;
mod h2;
mod hpack;
mod inflate;
mod pool;
#[expect(
    dead_code,
    reason = "option B's full API; the Record seam uses a subset"
)]
mod record_bcrypt;
mod stream;
mod tcp;
mod tls;
mod ws;

use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;
use bytes::Buf;
use http::{HeaderMap, StatusCode, Uri, Version, header};

use self::h1::{BodyDecoder, Framing, Step};
use self::h2::H2Conn;
use self::inflate::{Coding, Decoder};
use self::pool::{H2Lookup, Pool};
use self::stream::Conn;
use self::tls::{Alpn, Credential};
use super::proxy::Hop;
use super::{Origin, WinHttp};
use crate::error::{NetError, TimeoutPhase};
use crate::options::{Autologon, ClientOptions, HttpVersionPref, TlsRecords};
use crate::platform::Prepared;
use crate::policy::{self, CREDENTIAL_HEADERS, ProxyOptions, Redirect};
use crate::reactor::{BodyControl, ChunkSender, HeadInfo};
use crate::response::Head;
use crate::util::within;

/// The native transport of one client.
#[derive(Debug)]
pub(super) struct Native {
    shared: Arc<Shared>,
}

#[derive(Debug)]
pub(super) struct Shared {
    options: Arc<ClientOptions>,
    /// Fallback for what the native stack does not serve.
    winhttp: Arc<WinHttp>,
    /// One credential per client: `SChannel`'s session cache hangs off it.
    cred: OnceLock<Result<Arc<Credential>, NetError>>,
    pool: Arc<Pool>,
    /// [`TlsRecords::Bcrypt`]: origins that could not do it (TLS 1.2).
    no_bcrypt: Mutex<Vec<Origin>>,
}

impl Native {
    pub(super) fn new(options: Arc<ClientOptions>, winhttp: Arc<WinHttp>) -> Self {
        Self {
            shared: Arc::new(Shared {
                options,
                winhttp,
                cred: OnceLock::new(),
                pool: Arc::default(),
                no_bcrypt: Mutex::default(),
            }),
        }
    }

    /// Serve `req` natively when possible, else hand it to `WinHTTP`.
    pub(super) fn start(&self, req: Prepared, body: ChunkSender) -> Result<(), NetError> {
        let shared = &self.shared;
        if req.h3 || matches!(shared.options.proxy, ProxyOptions::Custom(_)) {
            return shared.winhttp.start(req, body);
        }
        let origin = Origin::require(&req)?;
        if !matches!(shared.options.proxy, ProxyOptions::System) || is_loopback(&origin.host) {
            spawn(Arc::clone(shared), req, body);
            return Ok(());
        }
        // System proxy: the session's per-origin route cache decides.
        let session = shared.winhttp.session()?;
        let Some(proxies) = &session.proxies else {
            return shared.winhttp.start(req, body);
        };
        let s = Arc::clone(shared);
        let cache = Arc::clone(session);
        proxies.route(session, &origin, move |route| {
            let proxies = cache.proxies.as_ref().expect("per-origin proxy cache");
            let hop = proxies
                .pick(&route, 0)
                .map_or(&Hop::Direct, |i| route.hop(i));
            if *hop == Hop::Direct {
                spawn(s, req, body);
            } else if let Err(e) = s.winhttp.start(req, body.clone()) {
                body.fail(e);
            }
        });
        Ok(())
    }
}

impl Native {
    /// Open a WebSocket natively when the route is direct, else via `WinHTTP`.
    pub(super) async fn connect_ws(
        &self,
        req: Prepared,
    ) -> Result<super::PlatformWebSocket, NetError> {
        let shared = &self.shared;
        let origin = Origin::require(&req)?;
        let direct = shared.direct(&origin).await?;
        if direct {
            ws::connect(shared, req)
                .await
                .map(|w| super::PlatformWebSocket::Native(Box::new(w)))
        } else {
            shared.winhttp.connect_ws(req).await
        }
    }
}

pub(super) use self::ws::NativeWebSocket;

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Shared {
    /// `origin` is reached without a proxy (resolving the system proxy
    /// route once per origin).
    async fn direct(&self, origin: &Origin) -> Result<bool, NetError> {
        match &self.options.proxy {
            ProxyOptions::None => Ok(true),
            ProxyOptions::Custom(_) => Ok(false),
            _ if is_loopback(&origin.host) => Ok(true),
            _ => {
                let session = self.winhttp.session()?;
                let Some(proxies) = &session.proxies else {
                    return Ok(false);
                };
                let (tx, rx) = rt::sync::oneshot::channel();
                proxies.route(session, origin, move |r| {
                    let _ = tx.complete(r);
                });
                let route = rx.await.map_err(|_| NetError::Cancelled)?;
                let hop = proxies
                    .pick(&route, 0)
                    .map_or(&Hop::Direct, |i| route.hop(i));
                Ok(*hop == Hop::Direct)
            }
        }
    }

    fn cred(&self) -> Result<&Arc<Credential>, NetError> {
        self.cred
            .get_or_init(|| {
                Credential::new(if self.options.insecure_skip_verify {
                    tls::Verify::Skip
                } else {
                    tls::Verify::Os
                })
                .map(Arc::new)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The origin's HTTP/2 connection, a pooled HTTP/1.1 one (`true` =
    /// reused) or a fresh one (h2 when ALPN picks it).
    async fn link(&self, origin: &Origin, req: &Prepared, flow: &Flow) -> Result<Link, NetError> {
        let offer = if origin.secure && self.options.http_version != HttpVersionPref::Http1 {
            Alpn::H2
        } else {
            Alpn::Http1
        };
        let claim = if offer == Alpn::H2 {
            match cancellable(flow, poll_fn(|cx| self.pool.poll_h2(origin, cx))).await? {
                H2Lookup::Conn(c) => return Ok(Link::H2(c)),
                H2Lookup::Claimed(c) => Some(c),
                H2Lookup::Unknown => None,
            }
        } else {
            None
        };
        if claim.is_none()
            && let Some(c) = self.pool.take(origin)
        {
            return Ok(Link::H1(c, true));
        }
        let (conn, _) = outline(self.connect(origin, req, flow, offer)).await?;
        if conn.alpn() == Alpn::H2 {
            let h2 = H2Conn::start(conn);
            self.pool.put_h2(origin, &h2);
            return Ok(Link::H2(h2));
        }
        drop(claim);
        Ok(Link::H1(conn, false))
    }

    /// A new HTTP/1.1-only connection (WebSocket upgrades).
    async fn connect_new(
        &self,
        origin: &Origin,
        req: &Prepared,
        flow: &Flow,
    ) -> Result<(Conn, bool), NetError> {
        outline(self.connect(origin, req, flow, Alpn::Http1)).await
    }

    /// A new connection, within the connect timeout (`offer`: the best ALPN
    /// protocol to offer).
    async fn connect(
        &self,
        origin: &Origin,
        req: &Prepared,
        flow: &Flow,
        offer: Alpn,
    ) -> Result<(Conn, bool), NetError> {
        let cred = if origin.secure {
            Some(self.cred()?)
        } else {
            None
        };
        let records = if cred.is_some() && !self.lock_no_bcrypt().contains(origin) {
            self.options.windows_tls_records
        } else {
            TlsRecords::Sspi
        };
        let connect = Conn::connect(&origin.host, origin.port, cred, offer, records);
        let (conn, fell_back) = cancellable(flow, within(req.timeouts.connect, connect))
            .await?
            .map_err(|_| NetError::timeout(TimeoutPhase::Connect))??;
        if fell_back {
            let mut no = self.lock_no_bcrypt();
            if !no.contains(origin) {
                no.push(origin.clone());
            }
        }
        Ok((conn, false))
    }

    fn lock_no_bcrypt(&self) -> std::sync::MutexGuard<'_, Vec<Origin>> {
        self.no_bcrypt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn spawn(shared: Arc<Shared>, req: Prepared, body: ChunkSender) {
    drop(rt::spawn(run(shared, req, body)));
}

/// A connection for one request.
#[expect(
    clippy::large_enum_variant,
    reason = "lives on the stack for one request; boxing would allocate per request"
)]
enum Link {
    H1(Conn, bool),
    H2(Arc<H2Conn>),
}

/// Why an exchange stopped early.
enum Exit {
    Fail(NetError),
    /// Replay on `WinHTTP` (e.g. a `Negotiate` challenge).
    Fallback(Box<Prepared>),
}

impl From<NetError> for Exit {
    fn from(e: NetError) -> Self {
        Self::Fail(e)
    }
}

impl From<std::io::Error> for Exit {
    fn from(e: std::io::Error) -> Self {
        Self::Fail(e.into())
    }
}

async fn run(shared: Arc<Shared>, req: Prepared, tx: ChunkSender) {
    let flow = Arc::new(Flow::default());
    tx.set_control(Arc::clone(&flow) as Arc<dyn BodyControl>);
    match exchange(&shared, req, &tx, &flow).await {
        Ok(true) => tx.close(),
        Ok(false) => {}
        Err(Exit::Fail(e)) => tx.fail(e),
        Err(Exit::Fallback(req)) => {
            if let Err(e) = shared.winhttp.start(*req, tx.clone()) {
                tx.fail(e);
            }
        }
    }
}

/// Consumer-side flow control + cancellation ([`BodyControl`]): atomics
/// plus one waker of the exchange task.
#[derive(Debug, Default)]
pub(super) struct Flow {
    paused: AtomicBool,
    cancelled: AtomicBool,
    waker: AtomicWaker,
}

impl BodyControl for Flow {
    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        if !paused {
            self.waker.wake();
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.waker.wake();
    }
}

impl Flow {
    fn check(&self, cx: &Context<'_>) -> Result<(), NetError> {
        self.waker.register(cx.waker());
        if self.cancelled.load(Ordering::Acquire) {
            Err(NetError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Resolve once the consumer is below the low-water mark.
    async fn unpaused(&self) -> Result<(), NetError> {
        poll_fn(|cx| {
            self.check(cx)?;
            if self.paused.load(Ordering::Acquire) {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
        .await
    }
}

/// `fut` behind a pointer the optimizer cannot see through, so its state
/// machine is emitted once instead of inside every awaiting one (one
/// allocation per call: for connection setup and other once-per-exchange
/// steps, not per-chunk paths).
#[inline(never)]
fn outline<'a, T>(
    fut: impl Future<Output = T> + Send + 'a,
) -> Pin<Box<dyn Future<Output = T> + Send + 'a>> {
    Box::pin(fut)
}

/// `fut`, failing with [`NetError::Cancelled`] once the consumer is gone.
async fn cancellable<F: Future>(flow: &Flow, fut: F) -> Result<F::Output, NetError> {
    let mut fut = pin!(fut);
    poll_fn(|cx| {
        if let Err(e) = flow.check(cx) {
            return Poll::Ready(Err(e));
        }
        fut.as_mut().poll(cx).map(Ok)
    })
    .await
}

/// [`crate::Timeouts::idle`]: one `rt` timer per exchange, re-armed on each read.
pub(super) struct IdleTimer {
    idle: Option<Duration>,
    sleep: Option<Pin<Box<rt::Sleep>>>,
}

impl IdleTimer {
    pub(super) fn new(idle: Option<Duration>) -> Self {
        Self { idle, sleep: None }
    }

    fn arm(&mut self) {
        let Some(d) = self.idle else { return };
        let at = Instant::now() + d;
        match &mut self.sleep {
            Some(s) => s.as_mut().reset(at),
            None => self.sleep = Some(Box::pin(rt::sleep_until(at))),
        }
    }

    fn poll_expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.sleep
            .as_mut()
            .is_some_and(|s| s.as_mut().poll(cx).is_ready())
    }
}

/// Receive more bytes into `conn.rx`, bounded by the idle timeout and
/// cancellation. `Ok(0)` = end of stream.
async fn fill(conn: &mut Conn, flow: &Flow, timer: &mut IdleTimer) -> Result<usize, NetError> {
    timer.arm();
    poll_fn(|cx| {
        flow.check(cx)?;
        match conn.poll_fill(cx) {
            Poll::Ready(r) => Poll::Ready(r.map_err(NetError::from)),
            Poll::Pending if timer.poll_expired(cx) => {
                Poll::Ready(Err(NetError::timeout(TimeoutPhase::Idle)))
            }
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

/// A request failure and whether replaying it on a new connection is safe
/// (a reused connection failed before any response byte arrived).
pub(super) struct Failed {
    pub(super) err: NetError,
    retry: bool,
}

impl From<NetError> for Failed {
    fn from(err: NetError) -> Self {
        Self { err, retry: false }
    }
}

/// Write `req` and read the final (non-1xx) response head.
pub(super) async fn send_and_read_head(
    conn: &mut Conn,
    req: &Prepared,
    origin: &Origin,
    flow: &Flow,
    timer: &mut IdleTimer,
) -> Result<h1::ResponseHead, Failed> {
    let target = req
        .uri
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    let host = h1::host_header(&origin.host, origin.port, origin.default_port());
    let mut head = Vec::with_capacity(256);
    let body = req.body.as_ref();
    h1::encode_request(
        &mut head,
        &req.method,
        target,
        &host,
        &req.headers,
        body.map(bytes::Bytes::len),
        req.decompress.then_some("gzip, deflate"),
    );
    let lost = |e: NetError| Failed {
        err: e,
        retry: true,
    };
    conn.queue(&head)?;
    // A small body rides with the head; a large one follows it.
    let (small, large) = match body {
        Some(b) if b.len() > 16 * 1024 => (None, Some(b)),
        b => (b, None),
    };
    if let Some(b) = small {
        conn.queue(b)?;
    }
    cancellable(flow, conn.flush())
        .await?
        .map_err(|e| lost(e.into()))?;
    if let Some(b) = large {
        cancellable(flow, conn.write_all(b)).await?.map_err(lost)?;
    }
    let mut received = false;
    loop {
        if let Some(n) = h1::head_len(&conn.rx)? {
            let bytes = conn.rx.split_to(n).freeze();
            let head = h1::parse_head(&bytes)?;
            // Interim responses (100 Continue, 103 Early Hints) are skipped.
            if (100..200).contains(&head.status) && head.status != 101 {
                received = true;
                continue;
            }
            return Ok(head);
        }
        match fill(conn, flow, timer).await {
            Ok(0) => {
                return Err(Failed {
                    err: NetError::Protocol("connection closed before a response".into()),
                    retry: !received && conn.rx.is_empty(),
                });
            }
            Ok(_) => received = true,
            Err(e @ (NetError::Cancelled | NetError::Timeout { .. })) => return Err(e.into()),
            Err(e) => {
                return Err(Failed {
                    retry: !received,
                    err: e,
                });
            }
        }
    }
}

/// Stream the body into `tx`: zero-copy splits of the receive buffer, or
/// through `inflate` when the core asked for decoding.
async fn stream_body(
    conn: &mut Conn,
    dec: &mut BodyDecoder,
    mut inflate: Option<&mut Decoder>,
    tx: &ChunkSender,
    flow: &Flow,
    timer: &mut IdleTimer,
) -> Result<(), NetError> {
    loop {
        match dec.step(&conn.rx)? {
            Step::Data(n) => match inflate.as_deref_mut() {
                Some(z) => {
                    z.feed(&conn.rx[..n], |b| tx.push_slice(b))?;
                    conn.rx.advance(n);
                }
                None => tx.push(conn.rx.split_to(n).freeze()),
            },
            Step::Skip(n) => conn.rx.advance(n),
            Step::Done(n) => {
                conn.rx.advance(n);
                return inflate.map_or(Ok(()), |z| z.finish());
            }
            Step::Need => {
                flow.unpaused().await?;
                if fill(conn, flow, timer).await? == 0 {
                    dec.eof()?;
                    return inflate.map_or(Ok(()), |z| z.finish());
                }
            }
        }
    }
}

/// Read and discard a redirect's body when that is cheaper than a new
/// connection; `true` when `conn` is reusable afterwards.
async fn discard_body(
    conn: &mut Conn,
    framing: Framing,
    flow: &Flow,
    timer: &mut IdleTimer,
) -> Result<bool, NetError> {
    const MAX_DRAIN: u64 = 64 * 1024;
    match framing {
        Framing::Empty => return Ok(true),
        Framing::Length(n) if n <= MAX_DRAIN => {}
        Framing::Chunked => {}
        _ => return Ok(false),
    }
    let mut dec = BodyDecoder::new(framing);
    let mut drained = 0u64;
    loop {
        match dec.step(&conn.rx)? {
            Step::Data(n) | Step::Skip(n) => {
                drained += n as u64;
                if drained > MAX_DRAIN {
                    return Ok(false);
                }
                conn.rx.advance(n);
            }
            Step::Done(n) => {
                conn.rx.advance(n);
                return Ok(true);
            }
            Step::Need => {
                if fill(conn, flow, timer).await? == 0 {
                    return Ok(false);
                }
            }
        }
    }
}

/// A `Negotiate` / `NTLM` challenge `WinHTTP` answers with default
/// credentials (per the autologon policy).
fn windows_auth_challenge(status: u16, headers: &HeaderMap) -> bool {
    let name = match status {
        401 => header::WWW_AUTHENTICATE,
        407 => header::PROXY_AUTHENTICATE,
        _ => return false,
    };
    headers.get_all(name).iter().any(|v| {
        let v = v.as_bytes();
        let scheme = v.split(|&b| b == b' ' || b == b',').next().unwrap_or(v);
        scheme.eq_ignore_ascii_case(b"negotiate") || scheme.eq_ignore_ascii_case(b"ntlm")
    })
}

/// Headers describing a request body (dropped with it on a GET rewrite).
const BODY_HEADERS: [header::HeaderName; 4] = [
    header::CONTENT_TYPE,
    header::CONTENT_ENCODING,
    header::CONTENT_LANGUAGE,
    header::CONTENT_LOCATION,
];

/// How a final response head arrived.
#[expect(
    clippy::large_enum_variant,
    reason = "lives on the stack for one request; boxing would allocate per request"
)]
enum Got {
    H1 {
        conn: Conn,
        framing: Framing,
        keep: bool,
        version: Version,
    },
    H2(h2::StreamRef),
}

/// Send `req` once (one retry on a fresh connection when that is safe)
/// and return the final head.
async fn request_once(
    shared: &Arc<Shared>,
    req: &Prepared,
    origin: &Origin,
    flow: &Arc<Flow>,
    timer: &mut IdleTimer,
) -> Result<(u16, HeaderMap, Got), NetError> {
    let close_requested = h1::has_token(&req.headers, &header::CONNECTION, b"close");
    let mut retried = false;
    loop {
        match shared.link(origin, req, flow).await? {
            Link::H2(conn) => {
                let authority = h1::host_header(&origin.host, origin.port, origin.default_port());
                let stream = match conn.open(req, &authority, flow) {
                    Ok(s) => s,
                    Err(e) if e.retry && !retried => {
                        retried = true;
                        continue;
                    }
                    Err(e) => return Err(e.err),
                };
                timer.arm();
                let head = poll_fn(|cx| {
                    if let Err(e) = flow.check(cx) {
                        return Poll::Ready(Err(h2::StreamError {
                            err: e,
                            retry: false,
                        }));
                    }
                    match stream.poll_head(cx) {
                        Poll::Pending if timer.poll_expired(cx) => {
                            Poll::Ready(Err(h2::StreamError {
                                err: NetError::timeout(TimeoutPhase::Idle),
                                retry: false,
                            }))
                        }
                        r => r,
                    }
                })
                .await;
                match head {
                    Ok(b) => {
                        let status = b.status.unwrap_or(0);
                        return Ok((status, b.headers, Got::H2(stream)));
                    }
                    Err(e) if e.retry && !retried => retried = true,
                    Err(e) => return Err(e.err),
                }
            }
            Link::H1(mut conn, reused) => {
                match outline(send_and_read_head(&mut conn, req, origin, flow, timer)).await {
                    Ok(head) => {
                        let framing = h1::framing(&req.method, head.status, &head.headers)?;
                        let keep = !close_requested
                            && framing != Framing::Close
                            && h1::keep_alive(head.version, &head.headers);
                        let got = Got::H1 {
                            conn,
                            framing,
                            keep,
                            version: head.version,
                        };
                        return Ok((head.status, head.headers, got));
                    }
                    // The server closed a kept-alive connection meanwhile: once more, fresh.
                    Err(f) if f.retry && reused && !retried => retried = true,
                    Err(f) => return Err(f.err),
                }
            }
        }
    }
}

/// Run the exchange; `Ok(true)` = body complete (close the stream), `Ok(false)`
/// = an HTTP/2 driver now owns the body.
async fn exchange(
    shared: &Arc<Shared>,
    mut req: Prepared,
    tx: &ChunkSender,
    flow: &Arc<Flow>,
) -> Result<bool, Exit> {
    let mut hops = 0u32;
    let mut timer = IdleTimer::new(req.timeouts.idle);
    loop {
        let origin = Origin::require(&req)?;
        let (status, headers, got) = request_once(shared, &req, &origin, flow, &mut timer).await?;

        if let Some(next) = redirect_target(&req, status, &headers) {
            match policy::redirect(req.redirects, hops, status, &req.method, &req.uri, &next) {
                Redirect::TooMany => return Err(NetError::TooManyRedirects.into()),
                Redirect::Stop => {}
                Redirect::Follow {
                    method,
                    drop_body,
                    strip_credentials,
                } => {
                    if let Got::H1 {
                        mut conn,
                        framing,
                        keep: true,
                        ..
                    } = got
                        && discard_body(&mut conn, framing, flow, &mut timer).await?
                    {
                        shared.pool.put(&origin, conn);
                    }
                    if drop_body {
                        req.body = None;
                        for h in &BODY_HEADERS {
                            req.headers.remove(h);
                        }
                    }
                    if strip_credentials {
                        for h in &CREDENTIAL_HEADERS {
                            req.headers.remove(h);
                        }
                    }
                    req.method = method;
                    req.url = next.to_string();
                    req.uri = next;
                    hops += 1;
                    // A hop to an origin the system proxy routes elsewhere
                    // continues on WinHTTP.
                    let next_origin = Origin::require(&req)?;
                    if next_origin != origin && !shared.direct(&next_origin).await? {
                        return Err(Exit::Fallback(Box::new(req)));
                    }
                    continue;
                }
            }
        }

        if shared.options.autologon != Autologon::Never && windows_auth_challenge(status, &headers)
        {
            drop(got);
            return Err(Exit::Fallback(Box::new(req)));
        }

        let code = StatusCode::from_u16(status)
            .map_err(|_| NetError::Protocol(format!("invalid status {status}")))?;
        let mut inflate = req
            .decompress
            .then(|| headers.get(header::CONTENT_ENCODING))
            .flatten()
            .and_then(|v| Coding::parse(v.as_bytes()))
            .map(Decoder::new);
        let version = match &got {
            Got::H1 { version, .. } => *version,
            Got::H2(_) => Version::HTTP_2,
        };
        tx.respond_with(
            Head {
                status: code,
                headers,
                version: Some(version),
            },
            HeadInfo {
                url: (hops > 0).then(|| req.uri.clone()),
                // Decoded here, or delivered as received (headers describe it).
                decoded: Some(inflate.is_some()),
            },
        );
        return match got {
            Got::H2(stream) => {
                stream.attach(tx, inflate);
                Ok(false)
            }
            Got::H1 {
                mut conn,
                framing,
                keep,
                ..
            } => {
                let mut dec = BodyDecoder::new(framing);
                stream_body(&mut conn, &mut dec, inflate.as_mut(), tx, flow, &mut timer).await?;
                if keep && dec.is_done() && conn.rx.is_empty() {
                    shared.pool.put(&origin, conn);
                }
                Ok(true)
            }
        };
    }
}

/// [`redirect_target`] for a WebSocket upgrade: `http(s)` maps to `ws(s)`.
fn redirect_target_ws(req: &Prepared, status: u16, headers: &HeaderMap) -> Option<Uri> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) || !req.redirects.follows() {
        return None;
    }
    let loc = headers.get(header::LOCATION)?.to_str().ok()?;
    let next = resolve_reference(&req.uri, loc.trim())?.to_string();
    let next = match next.split_once("://") {
        Some(("http", rest)) => format!("ws://{rest}"),
        Some(("https", rest)) => format!("wss://{rest}"),
        Some(("ws" | "wss", _)) => next,
        _ => return None,
    };
    next.parse().ok()
}

/// The absolute URL a 3xx points to, when it is one we can follow.
fn redirect_target(req: &Prepared, status: u16, headers: &HeaderMap) -> Option<Uri> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) || !req.redirects.follows() {
        return None;
    }
    let loc = headers.get(header::LOCATION)?.to_str().ok()?;
    let next = resolve_reference(&req.uri, loc.trim())?;
    matches!(next.scheme_str(), Some("http" | "https")).then_some(next)
}

/// RFC 3986 §5.2 reference resolution of `reference` against `base`.
fn resolve_reference(base: &Uri, reference: &str) -> Option<Uri> {
    if crate::has_scheme(reference) {
        return reference.parse().ok();
    }
    let scheme = base.scheme_str()?;
    let authority = base.authority()?.as_str();
    let reference = reference.split('#').next().unwrap_or("");
    let out = if let Some(rest) = reference.strip_prefix("//") {
        format!("{scheme}://{rest}")
    } else {
        let base_path = base.path();
        let (path, query) = match reference.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (reference, None),
        };
        let merged = if path.is_empty() {
            base_path.to_owned()
        } else if path.starts_with('/') {
            path.to_owned()
        } else {
            let dir = base_path.rfind('/').map_or("/", |i| &base_path[..=i]);
            format!("{dir}{path}")
        };
        let mut s = format!("{scheme}://{authority}{}", remove_dot_segments(&merged));
        match (query, path.is_empty()) {
            (Some(q), _) => {
                s.push('?');
                s.push_str(q);
            }
            (None, true) => {
                if let Some(q) = base.query() {
                    s.push('?');
                    s.push_str(q);
                }
            }
            (None, false) => {}
        }
        s
    };
    out.parse().ok()
}

/// RFC 3986 §5.2.4.
fn remove_dot_segments(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = path.split('/').collect();
    let last = segments.len().saturating_sub(1);
    for (i, seg) in segments.iter().enumerate() {
        match *seg {
            "." => {
                if i == last {
                    out.push("");
                }
            }
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
                if i == last {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    let joined = out.join("/");
    if joined.starts_with('/') {
        joined
    } else {
        format!("/{joined}")
    }
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<Native>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_references() {
        let base: Uri = "https://a.example/b/c/d?q".parse().expect("uri");
        let r = |s: &str| resolve_reference(&base, s).map(|u| u.to_string());
        assert_eq!(r("g").as_deref(), Some("https://a.example/b/c/g"));
        assert_eq!(r("/g?x=1").as_deref(), Some("https://a.example/g?x=1"));
        assert_eq!(
            r("//other.example/p").as_deref(),
            Some("https://other.example/p")
        );
        assert_eq!(r("../g").as_deref(), Some("https://a.example/b/g"));
        assert_eq!(r("./").as_deref(), Some("https://a.example/b/c/"));
        assert_eq!(r("?y").as_deref(), Some("https://a.example/b/c/d?y"));
        assert_eq!(r("").as_deref(), Some("https://a.example/b/c/d?q"));
        assert_eq!(r("http://x.example/").as_deref(), Some("http://x.example/"));
        assert_eq!(r("../../../g").as_deref(), Some("https://a.example/g"));
    }

    #[test]
    fn detects_windows_auth() {
        let mut h = HeaderMap::new();
        h.append(
            header::WWW_AUTHENTICATE,
            "Basic realm=x".parse().expect("v"),
        );
        assert!(!windows_auth_challenge(401, &h));
        h.append(header::WWW_AUTHENTICATE, "Negotiate".parse().expect("v"));
        assert!(windows_auth_challenge(401, &h));
        assert!(!windows_auth_challenge(407, &h));
    }
}

#[cfg(test)]
mod loopback;
