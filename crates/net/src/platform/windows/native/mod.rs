//! HTTP/1.1, HTTP/2 and `WebSockets` over non-blocking Winsock, and HTTP/3
//! over our own QUIC v1 ([`quic`]), with `SChannel` TLS and SSPI
//! authentication. The caller's `rt` runtime drives socket I/O and applies
//! QoS and wake batching.
//!
//! WinHTTP only resolves system proxies. The native transport shares the
//! redirect policy and uses `rt` timers for the connect and idle deadlines.

mod auth;
mod h1;
mod h2;
mod hpack;
mod inflate;
mod pool;
mod quic;
mod route;
mod stream;
mod tcp;
mod tls;
mod ws;

use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;
use bytes::Buf;
use http::{HeaderMap, HeaderName, Method, Version, header};

use self::auth::{Answer, Handshake, Scheme};
use self::h1::{BodyDecoder, Framing, Step};
use self::h2::H2Conn;
use self::inflate::{Coding, Decoder};
use self::pool::{Lookup, Pool};
use self::stream::Conn;
use self::tls::{Alpn, Credential};
use super::{Origin, WinHttp, quic_handshake_budget};
use crate::error::{NetError, TimeoutPhase};
use crate::options::{ClientOptions, HttpVersionPref};
use crate::platform::Prepared;
use crate::policy;
use crate::reactor::{BodyControl, ChunkSender, HeadInfo, Pushed};
use crate::response::Head;
use crate::util::{Waiters, has_token, lock};
use crate::windows::Autologon;

/// Decimal Content-Length for the actual body, including zero for methods
/// that send an explicit length even without a body.
fn content_length<'a>(
    method: &Method,
    body_len: Option<usize>,
    buf: &'a mut [u8; 20],
) -> Option<&'a [u8]> {
    let mut n = body_len
        .or_else(|| matches!(*method, Method::POST | Method::PUT | Method::PATCH).then_some(0))?;
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            return Some(&buf[i..]);
        }
    }
}

/// Servers remembered for whether they challenge.
const MAX_CHALLENGERS: usize = 16;
/// How long a first upload waits for `100 Continue` (or a challenge): four
/// of the connection's round trips (the kernel's estimate), at least
/// [`EXPECT_FLOOR`] and at most curl's 1 s (also the wait with no estimate).
/// A server that ignores the expectation gets the body after this, so a
/// silent loopback server costs 100 ms, not 1 s. The floor covers a busy
/// challenger: one that answers later and closes after declining (http.sys)
/// can reset the body racing its challenge.
fn expect_wait(rtt: Option<Duration>) -> Duration {
    rtt.map_or(EXPECT_WAIT, |r| {
        r.saturating_mul(4).clamp(EXPECT_FLOOR, EXPECT_WAIT)
    })
}
const EXPECT_WAIT: Duration = Duration::from_secs(1);
const EXPECT_FLOOR: Duration = Duration::from_millis(100);
/// Silence after which a WebSocket may be dead (a NAT or firewall dropped
/// the flow): its next send carries a ping (Chromium's "connection at risk
/// of loss" interval). HTTP/2 probes only on doubt (see [`h2`]).
const AT_RISK: Duration = Duration::from_secs(10);
/// How long a WebSocket ping may go unanswered; the cap of an h2 probe.
const PING_TIMEOUT: Duration = Duration::from_secs(10);

/// The native transport of one client.
#[derive(Debug)]
pub(super) struct Native {
    shared: Arc<Shared>,
}

#[derive(Debug)]
pub(super) struct Shared {
    options: Arc<ClientOptions>,
    /// The system proxy resolver.
    winhttp: Arc<WinHttp>,
    /// One credential per client: `SChannel`'s session cache hangs off it.
    cred: OnceLock<Result<Arc<Credential>, NetError>>,
    pool: Arc<Pool>,
    /// The QUIC credential (TLS 1.3 only, AES-GCM suites).
    quic_cred: OnceLock<Result<Arc<quic::Credential>, NetError>>,
    /// One HTTP/3 connection per origin.
    h3: Mutex<crate::platform::windows::vecmap::VecMap<Origin, H3Slot>>,
    /// Peers that challenged with `Negotiate` / `NTLM` (newest last), and
    /// whether as a proxy: fresh connections to them answer up front, so a
    /// request body goes out once. `None`: a server that answered without
    /// a challenge. The role is part of the key, as the logon policy
    /// differs: a proxy's challenge never lets an origin be answered.
    challengers: Mutex<Vec<(Origin, bool, Option<Scheme>)>>,
    /// Routes selected so far (tests: one per request).
    #[cfg(test)]
    selects: std::sync::atomic::AtomicUsize,
}

impl Native {
    pub(super) fn new(options: Arc<ClientOptions>, winhttp: Arc<WinHttp>) -> Self {
        Self {
            shared: Arc::new(Shared {
                pool: Arc::new(Pool::new(options.max_connections_per_host)),
                options,
                winhttp,
                cred: OnceLock::new(),
                quic_cred: OnceLock::new(),
                h3: Mutex::default(),
                challengers: Mutex::default(),
                #[cfg(test)]
                selects: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// Serve `req` (HTTP/3 over our QUIC client, falling back to TCP).
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the backend contract: the WinHTTP stack's start can fail"
    )]
    pub(super) fn start(&self, req: Prepared, body: ChunkSender) -> Result<(), NetError> {
        drop(rt::spawn(run(Arc::clone(&self.shared), req, body)));
        Ok(())
    }

    pub(super) async fn connect_ws(
        &self,
        req: Prepared,
    ) -> Result<super::PlatformWebSocket, NetError> {
        ws::connect(&self.shared, req).await
    }
}

pub(crate) use self::ws::NativeWebSocket;

/// [`Autologon::Intranet`]: single-label names (`http://intranet/`) and
/// loopback count as the local intranet.
fn intranet(host: &str) -> bool {
    !host.contains(['.', ':'])
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Shared {
    /// How server certificates are checked (TLS and QUIC alike).
    fn verify(&self) -> tls::Verify {
        if self.options.accepts_invalid_certs() {
            tls::Verify::Skip
        } else {
            tls::Verify::Os
        }
    }

    fn cred(&self) -> Result<&Arc<Credential>, NetError> {
        self.cred
            .get_or_init(|| Credential::new(self.verify()).map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)
    }

    fn quic_cred(&self) -> Result<&Arc<quic::Credential>, NetError> {
        self.quic_cred
            .get_or_init(|| quic::Credential::new(self.verify()).map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The origin's HTTP/3 connection, opened if needed, once usable within
    /// the QUIC handshake budget ([`quic_handshake_budget`]). An error
    /// means: use TCP.
    ///
    /// One dial per origin, outside the pool lock (the socket and the
    /// `ClientHello` take `SChannel` a while; requests to other origins do not
    /// wait for it): the first requester claims the slot, those arriving
    /// meanwhile wait for it. The connection owns its handshake deadline (the
    /// dialer's budget): a requester whose own budget ends first, or that goes
    /// away, falls back alone and leaves the handshake to the others.
    async fn h3_link(
        &self,
        origin: &Origin,
        req: &Prepared,
        flow: &Flow,
    ) -> Result<Arc<quic::H3Conn>, NetError> {
        let budget = quic_handshake_budget(req.timeouts.connect);
        let conn = loop {
            if let Some(c) = cancellable(flow, poll_fn(|cx| self.poll_h3(origin, cx))).await? {
                break c;
            }
            let addrs = cancellable(flow, tcp::resolve(&origin.host, origin.port)).await??;
            let addr = *addrs
                .first()
                .ok_or_else(|| NetError::Dns(format!("{}: no addresses", origin.host)))?;
            if let Some(dial) = Dial::claim(self, origin) {
                break dial.run(&origin.host, addr, Instant::now() + budget)?;
            }
        };
        let ready = rt::timeout(budget, cancellable(flow, poll_fn(|cx| conn.poll_ready(cx)))).await;
        match ready {
            Ok(Ok(Ok(()))) => Ok(conn),
            // This requester's own consumer or budget ended: the handshake
            // goes on for the others waiting on it.
            Ok(Err(e)) => Err(e),
            Err(_) => Err(NetError::timeout(TimeoutPhase::Connect)),
            Ok(Ok(Err(e))) => {
                let mut pool = lock(&self.h3);
                if matches!(pool.get(origin), Some(H3Slot::Open(c)) if Arc::ptr_eq(c, &conn)) {
                    pool.remove(origin);
                }
                Err(e)
            }
        }
    }

    /// The origin's open HTTP/3 connection (`Some`), none to wait for
    /// (`None`: dial one), or `Pending` while another requester dials it.
    fn poll_h3(&self, origin: &Origin, cx: &Context<'_>) -> Poll<Option<Arc<quic::H3Conn>>> {
        match lock(&self.h3).get_mut(origin) {
            Some(H3Slot::Open(c)) if c.is_open() => Poll::Ready(Some(Arc::clone(c))),
            Some(H3Slot::Dialing(waiters)) => {
                waiters.register(cx);
                Poll::Pending
            }
            _ => Poll::Ready(None),
        }
    }

    /// The origin's HTTP/3 connection (`req.h3`, while QUIC works), else
    /// its HTTP/2 connection, a pooled HTTP/1.1 one (`true` = reused) or a
    /// fresh one (h2 when ALPN picks it), within the origin's connection cap.
    async fn link(
        self: &Arc<Self>,
        origin: &Origin,
        req: &Prepared,
        flow: &Flow,
    ) -> Result<Link, NetError> {
        if req.h3 && origin.secure && self.options.http_version != HttpVersionPref::Http1 {
            match self.h3_link(origin, req, flow).await {
                Ok(c) => return Ok(Link::H3(c)),
                // The consumer is gone: nothing to fall back for.
                Err(NetError::Cancelled) => return Err(NetError::Cancelled),
                // QUIC failed on this path: TCP serves it (the core sees
                // the version and penalizes HTTP/3 for the origin).
                Err(_) => {}
            }
        }
        let best = if origin.secure && self.options.http_version != HttpVersionPref::Http1 {
            Alpn::H2
        } else {
            Alpn::Http1
        };
        // A plain-http request through a proxy reuses only connections on
        // the hop selected for it (per-URL PAC); others need no lookup.
        // Selected once: a new connection takes the hop along. HTTPS selects
        // only to dial.
        let (via, selected) = if origin.secure {
            (None, None)
        } else {
            let (hop, selected) = self.forward_hop(origin, req).await?;
            (hop, Some(selected))
        };
        let mut wait = pool::Wait::new(&self.pool, origin, via.as_ref());
        let open = match cancellable(flow, poll_fn(|cx| wait.poll(best, cx))).await? {
            Lookup::H2(c) => return Ok(Link::H2(c)),
            Lookup::Idle(c) => return Ok(Link::H1(c, true)),
            Lookup::Open(o) => o,
        };
        let mut conn = outline(self.connect(origin, req, flow, open.offer, selected.as_ref())).await?;
        conn.lease = Some(open.lease);
        if conn.alpn() == Alpn::H2 {
            let h2 = H2Conn::start(conn);
            self.pool.put_h2(origin, &h2);
            return Ok(Link::H2(h2));
        }
        if let Some(claim) = open.claim {
            claim.speaks_h1();
        }
        Ok(Link::H1(conn, false))
    }

    /// Default credentials may answer `peer`'s `challenge` (header): a
    /// proxy's unless the policy is [`Autologon::Never`], an origin
    /// server's per the policy.
    fn may_logon(&self, peer: &Origin, challenge: &HeaderName) -> bool {
        match self.options.autologon {
            Autologon::Never => false,
            Autologon::Always => true,
            _ => *challenge == header::PROXY_AUTHENTICATE || intranet(&peer.host),
        }
    }

    /// Remember how `peer` answered in the role its `challenge` header
    /// names.
    fn remember(&self, peer: &Origin, challenge: &HeaderName, scheme: Option<Scheme>) {
        let proxy = *challenge == header::PROXY_AUTHENTICATE;
        let mut known = lock(&self.challengers);
        known.retain(|c| (&c.0, c.1) != (peer, proxy));
        if known.len() == MAX_CHALLENGERS {
            known.remove(0);
        }
        known.push((peer.clone(), proxy, scheme));
    }

    /// `origin` may challenge for credentials we would send, and has not
    /// shown whether it does: a large body then waits for its go-ahead.
    fn may_challenge(&self, origin: &Origin) -> bool {
        self.may_logon(origin, &header::WWW_AUTHENTICATE)
            && !lock(&self.challengers)
                .iter()
                .any(|c| (&c.0, c.1) == (origin, false))
    }

    /// The first leg for a fresh connection to a known challenger in the
    /// role `challenge` names, if the policy still lets us answer it.
    fn preauth(
        &self,
        peer: &Origin,
        challenge: &HeaderName,
        hs: &mut Option<Handshake>,
    ) -> Option<Answer> {
        if !self.may_logon(peer, challenge) {
            return None;
        }
        let proxy = *challenge == header::PROXY_AUTHENTICATE;
        let known = lock(&self.challengers);
        let scheme = known.iter().find(|c| (&c.0, c.1) == (peer, proxy))?.2?;
        drop(known);
        hs.insert(Handshake::new(scheme, &peer.host).ok()?)
            .step(Vec::new())
    }

    /// Answer `peer`'s `401` / `407` challenge (`name`: the challenge
    /// header); `None` when it is not ours to answer or the handshake is
    /// over (the response then goes to the caller).
    fn challenged(
        &self,
        peer: &Origin,
        hs: &mut Option<Handshake>,
        headers: &HeaderMap,
        name: &HeaderName,
    ) -> Option<Answer> {
        if !self.may_logon(peer, name) {
            return None;
        }
        let (scheme, token) = auth::challenge(headers, name)?;
        self.remember(peer, name, Some(scheme));
        match hs {
            Some(h) if h.scheme() == scheme => {}
            Some(h) => *hs = Some(h.switch(scheme, &peer.host).ok()?),
            None => *hs = Some(Handshake::new(scheme, &peer.host).ok()?),
        }
        hs.as_mut()?.step(token)
    }
}

/// An origin's HTTP/3 connection, or the requests waiting for its dial.
enum H3Slot {
    Dialing(Waiters),
    Open(Arc<quic::H3Conn>),
}

impl std::fmt::Debug for H3Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dialing(_) => f.write_str("Dialing"),
            Self::Open(c) => c.fmt(f),
        }
    }
}

/// The claim on an origin's HTTP/3 dial. Dropped unpublished (the dial
/// failed, or panicked), it frees the slot; either way the requesters
/// waiting on it are woken.
struct Dial<'a> {
    shared: &'a Shared,
    origin: &'a Origin,
}

impl<'a> Dial<'a> {
    /// Claim the origin's dial; `None` if a connection or another dial got
    /// there first.
    fn claim(shared: &'a Shared, origin: &'a Origin) -> Option<Self> {
        let mut pool = lock(&shared.h3);
        if matches!(pool.get(origin), Some(H3Slot::Dialing(_)))
            || matches!(pool.get(origin), Some(H3Slot::Open(c)) if c.is_open())
        {
            return None;
        }
        // Closed connections of other origins go too: the pool holds live ones.
        pool.retain(|_, s| !matches!(s, H3Slot::Open(c) if !c.is_open()));
        pool.insert(origin.clone(), H3Slot::Dialing(Waiters::default()));
        Some(Self { shared, origin })
    }

    /// Open the connection (handshake due by `deadline`) and publish it.
    fn run(self, host: &str, addr: std::net::SocketAddr, deadline: Instant) -> Result<Arc<quic::H3Conn>, NetError> {
        let cred = Arc::clone(self.shared.quic_cred()?);
        let conn = quic::H3Conn::connect(cred, host, addr, deadline)?;
        self.publish(Some(H3Slot::Open(Arc::clone(&conn))));
        Ok(conn)
    }

    fn publish(&self, slot: Option<H3Slot>) {
        let mut pool = lock(&self.shared.h3);
        let prev = match slot {
            Some(s) => pool.insert(self.origin.clone(), s),
            None => pool.remove(self.origin),
        };
        drop(pool);
        if let Some(H3Slot::Dialing(waiters)) = prev {
            waiters.wake();
        }
    }
}

impl Drop for Dial<'_> {
    fn drop(&mut self) {
        let dialing = matches!(lock(&self.shared.h3).get(self.origin), Some(H3Slot::Dialing(_)));
        if dialing {
            self.publish(None);
        }
    }
}

/// A connection for one request.
#[expect(
    clippy::large_enum_variant,
    reason = "lives on the stack for one request; boxing would allocate per request"
)]
enum Link {
    H1(Conn, bool),
    H2(Arc<H2Conn>),
    H3(Arc<quic::H3Conn>),
}

async fn run(shared: Arc<Shared>, req: Prepared, tx: ChunkSender) {
    #[cfg(test)]
    let _live = super::Live::new(&super::LIVE_TRANSFERS);
    let flow = Arc::new(Flow::default());
    tx.set_control(Arc::clone(&flow) as Arc<dyn BodyControl>);
    match exchange(&shared, req, &tx, &flow).await {
        Ok(true) => tx.close(),
        Ok(false) => {}
        Err(e) => tx.fail(e),
    }
}

/// Consumer-side flow control + cancellation ([`BodyControl`]): atomics
/// plus one waker of the exchange task, and the connection driver's once a
/// multiplexed body is attached to it.
#[derive(Debug, Default)]
pub(super) struct Flow {
    paused: AtomicBool,
    /// Resumes so far: a driver's idle clock restarts after each.
    resumes: AtomicU32,
    cancelled: AtomicBool,
    /// The exchange task, re-registered on each of its polls.
    waker: AtomicWaker,
    /// The HTTP/2 or HTTP/3 driver that owns the body after `attach`. Not
    /// an `AtomicWaker`: a wake consumes that registration and a driver
    /// registers once, so every resume after the first was lost (a paused
    /// h2 body waited for the 30 s stall probe to grant window again).
    driver: OnceLock<Waker>,
}

impl BodyControl for Flow {
    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        if !paused {
            self.resumes.fetch_add(1, Ordering::Release);
            self.wake();
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.wake();
    }
}

impl Flow {
    fn wake(&self) {
        self.waker.wake();
        if let Some(d) = self.driver.get() {
            d.wake_by_ref();
        }
    }

    /// From now on, resume and cancel also wake `driver` (a pause needs no
    /// wake: the driver reads `paused` before it delivers or grants window).
    fn attach_driver(&self, driver: &Waker) {
        let _ = self.driver.set(driver.clone());
    }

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

/// Allocate the sleep on demand and keep just a pointer in the task state.
#[derive(Default)]
struct Timer(Option<Box<rt::Sleep>>);

impl Timer {
    fn reset(&mut self, at: Instant) {
        match &mut self.0 {
            Some(sleep) => sleep.reset(at),
            None => self.0 = Some(Box::new(rt::sleep_until(at))),
        }
    }

    fn poll_expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.0
            .as_deref_mut()
            .is_some_and(|sleep| Pin::new(sleep).poll(cx).is_ready())
    }
}

/// [`crate::Timeouts::idle`]: one timer per exchange, reset on each read.
pub(super) struct IdleTimer {
    idle: Option<Duration>,
    timer: Timer,
}

impl IdleTimer {
    pub(super) fn new(idle: Option<Duration>) -> Self {
        Self {
            idle,
            timer: Timer::default(),
        }
    }

    fn arm(&mut self) {
        if let Some(d) = self.idle {
            self.timer.reset(Instant::now() + d);
        }
    }

    fn poll_expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.timer.poll_expired(cx)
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
/// (HTTP/1.1: a reused connection failed before any response byte arrived;
/// HTTP/2: the request was never written, or the server refused it).
#[derive(Debug)]
pub(super) struct Failed {
    pub(super) err: NetError,
    pub(super) retry: bool,
}

impl From<NetError> for Failed {
    fn from(err: NetError) -> Self {
        Self { err, retry: false }
    }
}

/// `Negotiate` / `NTLM` of one request on one HTTP/1.1 connection: the
/// origin server's handshake and, through a forwarding proxy, the proxy's.
#[derive(Default)]
pub(super) struct Logon {
    server: Option<Handshake>,
    proxy: Option<Handshake>,
    /// The current legs: `Authorization`, `Proxy-Authorization`.
    answers: [Option<Answer>; 2],
    /// First contact with a server that may challenge, with a body larger
    /// than the head's first write: `Expect: 100-continue`, so a challenge
    /// arrives before the body is sent (and it goes out once, with the leg
    /// that authenticates).
    expect: bool,
}

impl Logon {
    const FIELDS: [&str; 2] = ["Authorization", "Proxy-Authorization"];

    /// Answer known challengers up front (a fresh connection).
    fn preauth(&mut self, shared: &Shared, req: &Prepared, origin: &Origin, via: Option<&Origin>) {
        if !req.headers.contains_key(header::AUTHORIZATION) {
            self.answers[0] = shared.preauth(origin, &header::WWW_AUTHENTICATE, &mut self.server);
            self.expect = self.answers[0].is_none()
                && req
                    .body
                    .as_ref()
                    .is_some_and(|b| b.len() > stream::WRITE_WINDOW)
                && !req.headers.contains_key(header::EXPECT)
                && shared.may_challenge(origin);
        }
        if let Some(p) = via
            && !req.headers.contains_key(header::PROXY_AUTHORIZATION)
        {
            self.answers[1] = shared.preauth(p, &header::PROXY_AUTHENTICATE, &mut self.proxy);
        }
    }

    /// The next legs for a `401` (or, through a forwarding proxy, `407`);
    /// `false` when there is nothing to answer.
    fn answer(
        &mut self,
        shared: &Shared,
        req: &Prepared,
        origin: &Origin,
        via: Option<&Origin>,
        head: &h1::ResponseHead,
    ) -> bool {
        let (i, peer, hs, own, name) = match (head.status, via) {
            (401, _) => (
                0,
                origin,
                &mut self.server,
                header::AUTHORIZATION,
                header::WWW_AUTHENTICATE,
            ),
            (407, Some(p)) => (
                1,
                p,
                &mut self.proxy,
                header::PROXY_AUTHORIZATION,
                header::PROXY_AUTHENTICATE,
            ),
            _ => return false,
        };
        // The other challenger accepted its last leg: no need to repeat it.
        self.answers[1 - i] = None;
        self.expect = false;
        if req.headers.contains_key(own) {
            return false; // the caller's own credentials
        }
        self.answers[i] = shared.challenged(peer, hs, &head.headers, &name);
        self.answers[i].is_some()
    }

    /// Credential (and expectation) fields for the head.
    fn fields(&self) -> impl Iterator<Item = (&'static str, &[u8])> {
        Self::FIELDS
            .into_iter()
            .zip(&self.answers)
            .filter_map(|(n, a)| a.as_ref().map(|a| (n, a.value.as_bytes())))
            .chain(self.expect.then_some(("Expect", &b"100-continue"[..])))
    }

    /// The body rides with these legs (no leg is a bare NTLM negotiation).
    fn with_body(&self) -> bool {
        self.answers.iter().flatten().all(|a| a.authenticates)
    }
}

/// Write `req` (with `logon`'s legs) and read the final response head;
/// `false` with it when the server answered an expectation before the body
/// went out (the connection is then done: the body it announced is owed).
/// `retry`: the connection was lost before any response byte (see
/// [`policy::resend`]).
pub(super) async fn send_and_read_head(
    conn: &mut Conn,
    req: &Prepared,
    origin: &Origin,
    flow: &Flow,
    timer: &mut IdleTimer,
    logon: &Logon,
) -> Result<(h1::ResponseHead, bool), Failed> {
    // A forwarding proxy takes the absolute URL.
    let target = if conn.forward.is_some() {
        req.url.as_str()
    } else {
        req.uri
            .path_and_query()
            .map_or("/", http::uri::PathAndQuery::as_str)
    };
    let host = origin.authority();
    let body = req.body.as_ref().filter(|_| logon.with_body());
    let accept = req
        .decompress
        .then_some(("Accept-Encoding", inflate::ACCEPT_ENCODING.as_bytes()));
    let mut head = Vec::with_capacity(256);
    h1::encode_request(
        &mut head,
        &req.method,
        target,
        &host,
        &req.headers,
        accept.into_iter().chain(logon.fields()),
        body.map(bytes::Bytes::len),
    );
    let lost = |err| Failed { err, retry: true };
    conn.queue(&head)?;
    if logon.expect {
        cancellable(flow, conn.flush())
            .await?
            .map_err(|e| lost(e.into()))?;
        // A final answer first (a challenge) means the body stays here; a
        // `100 Continue` or silence sends it.
        let wait = expect_wait(conn.rtt());
        let early = rt::timeout(wait, read_head(conn, flow, timer, true)).await;
        match early {
            Ok(Ok(head)) if head.status != 100 => return Ok((head, false)),
            Ok(Err(f)) => return Err(f),
            _ => {}
        }
    }
    // The head goes out with the body's first write window.
    cancellable(flow, conn.write_all(body.map_or(&[][..], |b| b)))
        .await?
        .map_err(lost)?;
    let head = read_head(conn, flow, timer, false).await?;
    Ok((head, true))
}

/// Read the final (non-1xx) response head, or a `100 Continue` if
/// `continues`; `retry` when nothing arrived.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "one interim status either ends the wait or is skipped"
)]
pub(super) async fn read_head(
    conn: &mut Conn,
    flow: &Flow,
    timer: &mut IdleTimer,
    continues: bool,
) -> Result<h1::ResponseHead, Failed> {
    let mut received = false;
    let mut scanned = 0;
    loop {
        if let Some(n) = h1::head_len(&conn.rx, scanned)? {
            scanned = 0;
            let bytes = conn.rx.split_to(n).freeze();
            let head = h1::parse_head(&bytes)?;
            // Interim responses (100 Continue, 103 Early Hints) are skipped.
            if (100..200).contains(&head.status)
                && head.status != 101
                && !(continues && head.status == 100)
            {
                received = true;
                continue;
            }
            return Ok(head);
        }
        scanned = h1::rescan_from(&conn.rx);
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
                    let mut sink = |b: &[u8]| tx.push(b) == Pushed::Queued;
                    z.feed(&conn.rx[..n], &mut sink)?;
                    conn.rx.advance(n);
                    // Paused mid-read: the rest of it is decoded as the
                    // consumer takes it, before anything more is read.
                    while z.is_held() {
                        flow.unpaused().await?;
                        z.resume(&mut sink)?;
                    }
                }
                None => {
                    tx.push(conn.rx.split_to(n).freeze());
                }
            },
            Step::Skip(n) => conn.rx.advance(n),
            Step::Done(n) => {
                conn.rx.advance(n);
                return inflate.map_or(Ok(()), |z| z.finish());
            }
            Step::Need => {
                flow.unpaused().await?;
                if fill(conn, flow, timer).await? == 0 {
                    dec.eof(conn.end())?;
                    return inflate.map_or(Ok(()), |z| z.finish());
                }
            }
        }
    }
}

/// Read and discard a body (a redirect's, an authentication leg's) when
/// that is cheaper than a new connection; `true` when `conn` is reusable.
async fn discard_body(
    conn: &mut Conn,
    framing: Framing,
    flow: &Flow,
    timer: &mut IdleTimer,
) -> Result<bool, NetError> {
    // No more than we already buffer for a response head.
    const MAX_DRAIN: u64 = h1::MAX_HEAD as u64;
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
    H3(quic::StreamRef),
}

/// A multiplexed stream's response head (`poll_head` of an HTTP/2 or
/// HTTP/3 stream), bounded by the idle timeout.
async fn stream_head(
    flow: &Flow,
    timer: &mut IdleTimer,
    poll_head: impl Fn(&Context<'_>) -> Poll<Result<hpack::Block, Failed>>,
) -> Result<hpack::Block, Failed> {
    timer.arm();
    poll_fn(|cx| {
        if let Err(e) = flow.check(cx) {
            return Poll::Ready(Err(Failed::from(e)));
        }
        match poll_head(cx) {
            Poll::Pending if timer.poll_expired(cx) => {
                Poll::Ready(Err(NetError::timeout(TimeoutPhase::Idle).into()))
            }
            r => r,
        }
    })
    .await
}

impl Origin {
    /// `host[:port]` as `Host` / `:authority` carry it (port only when not
    /// the scheme's default).
    fn authority(&self) -> String {
        h1::host_header(&self.host, self.port, if self.secure { 443 } else { 80 })
    }
}

/// Send `req` once (one retry on a fresh connection when that is safe,
/// `Negotiate` / `NTLM` legs on the same connection) and return the final
/// head.
#[expect(
    clippy::too_many_lines,
    reason = "one arm per protocol, retries inline"
)]
async fn request_once(
    shared: &Arc<Shared>,
    req: &Prepared,
    origin: &Origin,
    flow: &Arc<Flow>,
    timer: &mut IdleTimer,
) -> Result<(u16, HeaderMap, Got), NetError> {
    let close_requested = has_token(&req.headers, &header::CONNECTION, b"close");
    let mut retried = false;
    // Sends lost on a reused connection (`policy::resend`).
    let mut resent = 0u8;
    'link: loop {
        match shared.link(origin, req, flow).await? {
            Link::H3(conn) => {
                let authority = origin.authority();
                let stream = match conn.open(req, &authority, flow) {
                    Ok(s) => s,
                    Err(e) if e.retry && !retried => {
                        retried = true;
                        continue;
                    }
                    Err(e) => return Err(e.err),
                };
                match stream_head(flow, timer, |cx| stream.poll_head(cx)).await {
                    Ok(b) => return Ok((b.status.unwrap_or(0), b.headers, Got::H3(stream))),
                    Err(e) if e.retry && !retried => retried = true,
                    Err(e) => return Err(e.err),
                }
            }
            Link::H2(conn) => {
                let authority = origin.authority();
                let stream = match conn.open(req, &authority, flow) {
                    Ok(s) => s,
                    Err(e) if e.retry && !retried => {
                        retried = true;
                        continue;
                    }
                    Err(e) => return Err(e.err),
                };
                match stream_head(flow, timer, |cx| stream.poll_head(cx)).await {
                    Ok(b) => {
                        let status = b.status.unwrap_or(0);
                        // Connection-bound authentication needs HTTP/1.1.
                        let logon = status == 401
                            && !req.headers.contains_key(header::AUTHORIZATION)
                            && shared.may_logon(origin, &header::WWW_AUTHENTICATE)
                            && auth::challenge(&b.headers, &header::WWW_AUTHENTICATE).is_some();
                        // Replay-safe: a 401 is the server declining the request.
                        if logon && !retried {
                            shared.pool.require_h1(origin);
                            retried = true;
                            continue;
                        }
                        return Ok((status, b.headers, Got::H2(stream)));
                    }
                    Err(e) if e.retry && !retried => {
                        if conn.requires_h1() {
                            shared.pool.require_h1(origin);
                        }
                        retried = true;
                    }
                    Err(e) => return Err(e.err),
                }
            }
            Link::H1(mut conn, reused) => {
                let via = conn.forward.clone();
                let mut logon = Logon::default();
                if !reused {
                    logon.preauth(shared, req, origin, via.as_ref());
                }
                loop {
                    let with_body = logon.with_body();
                    let expected = logon.expect;
                    let sent = outline(send_and_read_head(
                        &mut conn, req, origin, flow, timer, &logon,
                    ));
                    let (head, body_sent) = match sent.await {
                        Ok(sent) => sent,
                        // The server closed a kept-alive connection meanwhile: again.
                        Err(f)
                            if policy::resend(reused, f.retry) && resent < policy::MAX_RESENDS =>
                        {
                            resent += 1;
                            continue 'link;
                        }
                        Err(f) => return Err(f.err),
                    };
                    let framing = h1::framing(&req.method, head.status, &head.headers)?;
                    let keep = body_sent
                        && !close_requested
                        && framing != Framing::Close
                        && h1::keep_alive(head.version, &head.headers);
                    if expected && head.status != 401 {
                        // Answered without a challenge: no more waiting.
                        shared.remember(origin, &header::WWW_AUTHENTICATE, None);
                        if head.status == 417 && !retried {
                            // Expectation refused (RFC 9110 §10.1.1): again,
                            // without; replay-safe even if the bounded wait
                            // had sent the body (the server declined it).
                            retried = true;
                            continue 'link;
                        }
                    }
                    if logon.answer(shared, req, origin, via.as_ref(), &head) {
                        if keep && discard_body(&mut conn, framing, flow, timer).await? {
                            continue; // the next leg, same connection
                        }
                        if !retried {
                            // Closed mid-handshake: start over on another connection.
                            retried = true;
                            continue 'link;
                        }
                    } else if !with_body && req.body.is_some() {
                        return Err(NetError::Protocol(format!(
                            "{} answered an authentication leg with {} (the request body was not sent)",
                            origin.host, head.status
                        )));
                    }
                    let got = Got::H1 {
                        conn,
                        framing,
                        keep,
                        version: head.version,
                    };
                    return Ok((head.status, head.headers, got));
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
) -> Result<bool, NetError> {
    let mut hops = 0u32;
    let mut timer = IdleTimer::new(req.timeouts.idle);
    loop {
        let origin = Origin::require(&req)?;
        let (status, headers, got) = request_once(shared, &req, &origin, flow, &mut timer).await?;

        if policy::follow(&mut req, &mut hops, status, policy::location(&headers))? {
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
            continue;
        }

        let code = policy::status(status)?;
        // A HEAD / 204 / 304 response describes a representation it does
        // not carry: nothing to decode, its fields stay as they are.
        let body = req.method != Method::HEAD && !crate::util::bodyless(status);
        let mut inflate = (req.decompress && body)
            .then(|| headers.get(header::CONTENT_ENCODING))
            .flatten()
            .and_then(|v| Coding::parse(v.as_bytes()))
            .map(Decoder::new);
        let version = match &got {
            Got::H1 { version, .. } => *version,
            Got::H2(_) => Version::HTTP_2,
            Got::H3(_) => Version::HTTP_3,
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
                decoded: inflate.is_some(),
            },
        );
        return match got {
            Got::H2(stream) => {
                stream.attach(tx, inflate);
                Ok(false)
            }
            Got::H3(stream) => {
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

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<Native>();
};

#[cfg(test)]
mod loopback;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    /// The `100 Continue` wait follows the round trip: milliseconds on
    /// loopback, curl's second on slow or unmeasured paths.
    #[test]
    fn expect_wait_follows_the_round_trip() {
        let ms = Duration::from_millis;
        assert_eq!(super::expect_wait(None), super::EXPECT_WAIT);
        assert_eq!(
            super::expect_wait(Some(Duration::from_micros(50))),
            super::EXPECT_FLOOR
        );
        assert_eq!(super::expect_wait(Some(ms(5))), super::EXPECT_FLOOR);
        assert_eq!(super::expect_wait(Some(ms(40))), ms(160));
        assert_eq!(super::expect_wait(Some(ms(600))), super::EXPECT_WAIT);
    }

    /// What a peer's challenge as a proxy taught is never used to answer
    /// it as an origin server, which the default policy keeps credentials
    /// from outside the intranet; as a proxy it still is.
    #[test]
    fn a_proxy_challenge_never_preauthorizes_an_origin() {
        use http::header::{PROXY_AUTHENTICATE, WWW_AUTHENTICATE};

        use crate::platform::windows::PlatformClient;
        let client = PlatformClient::new(std::sync::Arc::default()).expect("client");
        let shared = &client.native.shared;
        let uri = "http://proxy.example.com:8080/".parse().expect("uri");
        let peer = super::Origin::of(&uri).expect("origin");
        shared.remember(&peer, &PROXY_AUTHENTICATE, Some(super::Scheme::Ntlm));
        let origin = shared.preauth(&peer, &WWW_AUTHENTICATE, &mut None);
        assert!(origin.is_none(), "origin role");
        let proxy = shared.preauth(&peer, &PROXY_AUTHENTICATE, &mut None);
        assert!(proxy.is_some(), "proxy role");
    }

    /// An HTTPS request to `port` attempting HTTP/3 within `connect`.
    fn h3_request(port: u16, connect: Duration) -> crate::platform::Prepared {
        let url = format!("https://127.0.0.1:{port}/");
        crate::platform::Prepared {
            method: http::Method::GET,
            uri: url.parse().expect("uri"),
            url,
            headers: http::HeaderMap::new(),
            body: None,
            redirects: crate::Redirects::default(),
            timeouts: crate::Timeouts {
                connect: Some(connect),
                ..Default::default()
            }
            .into(),
            use_cookies: false,
            decompress: false,
            h3: true,
        }
    }

    /// A plain-http request through a proxy selects its route once: the
    /// pool lookup keys by its hop and the new connection takes it along
    /// (a PAC route would otherwise be resolved twice).
    #[test]
    fn a_plain_http_request_selects_its_route_once() {
        use std::sync::Arc;
        use std::sync::atomic::Ordering;

        use crate::platform::windows::PlatformClient;
        let (listener, port) = crate::platform::windows::tests::listen();
        let proxy: crate::ProxyUrl = format!("http://127.0.0.1:{port}").parse().expect("proxy");
        let options = crate::ClientOptions {
            proxy: crate::ProxyOptions::Custom(crate::CustomProxy {
                http: Some(proxy),
                https: None,
                bypass: Vec::new(),
            }),
            ..Default::default()
        };
        let client = PlatformClient::new(Arc::new(options)).expect("client");
        let shared = &client.native.shared;
        let url = "http://example.test/a".to_owned();
        let req = crate::platform::Prepared {
            method: http::Method::GET,
            uri: url.parse().expect("uri"),
            url,
            headers: http::HeaderMap::new(),
            body: None,
            redirects: crate::Redirects::default(),
            timeouts: crate::Timeouts::default().into(),
            use_cookies: false,
            decompress: false,
            h3: false,
        };
        let origin = super::Origin::require(&req).expect("origin");
        let flow = super::Flow::default();
        let link = rt::run(shared.link(&origin, &req, &flow));
        let _peer = listener.accept().expect("the proxy got the connection");
        let Ok(super::Link::H1(conn, false)) = link else {
            panic!("a new connection");
        };
        assert_eq!(conn.forward.map(|p| p.port), Some(port), "forwarded via the proxy");
        assert_eq!(shared.selects.load(Ordering::Relaxed), 1, "one route selection");
    }

    /// A request that goes away while an HTTP/3 handshake is in progress
    /// leaves it to the other requests waiting on it: they keep waiting
    /// for the budget rather than failing (and falling back) at once.
    #[test]
    fn a_cancelled_waiter_leaves_the_shared_handshake() {
        use std::sync::Arc;

        use futures_util::future::join;

        use crate::platform::windows::PlatformClient;
        use crate::reactor::BodyControl as _;
        // Nobody answers on this port: the handshake runs out its budget.
        let hole = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        let port = hole.local_addr().expect("addr").port();
        let client = PlatformClient::new(Arc::default()).expect("client");
        let shared = &client.native.shared;
        let req = h3_request(port, Duration::from_millis(1600));
        let origin = super::Origin::require(&req).expect("origin");
        let budget = super::quic_handshake_budget(req.timeouts.connect);
        let (a, b) = (super::Flow::default(), super::Flow::default());
        let start = std::time::Instant::now();
        let (gone, waited) = rt::run(async {
            let cancel = async {
                rt::sleep(Duration::from_millis(50)).await;
                a.cancel();
            };
            let other = async {
                rt::sleep(Duration::from_millis(10)).await;
                let r = shared.h3_link(&origin, &req, &b).await;
                (r, start.elapsed())
            };
            let ((gone, ()), waited) =
                join(join(shared.h3_link(&origin, &req, &a), cancel), other).await;
            (gone, waited)
        });
        assert!(matches!(gone, Err(crate::NetError::Cancelled)), "{gone:?}");
        let (r, at) = waited;
        assert!(
            matches!(r, Err(crate::NetError::Timeout { .. })),
            "the other waiter's own budget ends it: {r:?}"
        );
        assert!(at >= budget, "waited {at:?} of {budget:?}");
    }

    /// A requester whose budget is shorter than the dialer's falls back
    /// alone when it runs out: the handshake goes on for the dialer.
    #[test]
    fn a_short_waiter_leaves_the_handshake_to_the_dialer() {
        use std::sync::Arc;

        use futures_util::future::join;

        use crate::platform::windows::PlatformClient;
        let hole = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        let port = hole.local_addr().expect("addr").port();
        let client = PlatformClient::new(Arc::default()).expect("client");
        let shared = &client.native.shared;
        let (long, short) = (
            h3_request(port, Duration::from_millis(1600)),
            h3_request(port, Duration::from_millis(400)),
        );
        let origin = super::Origin::require(&long).expect("origin");
        let budget = super::quic_handshake_budget(long.timeouts.connect);
        let (a, b) = (super::Flow::default(), super::Flow::default());
        let start = std::time::Instant::now();
        let (dialer, waiter) = rt::run(async {
            let dialer = async {
                let r = shared.h3_link(&origin, &long, &a).await;
                (r, start.elapsed())
            };
            let waiter = async {
                rt::sleep(Duration::from_millis(10)).await;
                let r = shared.h3_link(&origin, &short, &b).await;
                (r, start.elapsed())
            };
            join(dialer, waiter).await
        });
        assert_eq!(waiter.0.err(), Some(crate::NetError::timeout(crate::TimeoutPhase::Connect)));
        assert!(waiter.1 < budget, "the short waiter ended first: {:?}", waiter.1);
        assert_eq!(dialer.0.err(), Some(crate::NetError::timeout(crate::TimeoutPhase::Connect)));
        assert!(dialer.1 >= budget, "the dialer waited out its budget: {:?}", dialer.1);
    }

    /// The handshake deadline is the connection's: it fails by itself,
    /// with nobody's timer running.
    #[test]
    fn the_connection_owns_its_handshake_deadline() {
        use std::future::poll_fn;
        use std::sync::Arc;

        let hole = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        let addr = hole.local_addr().expect("addr");
        let cred = Arc::new(super::quic::Credential::new(super::tls::Verify::Skip).expect("credential"));
        let start = std::time::Instant::now();
        let r = rt::run(async move {
            let conn = super::quic::H3Conn::connect(cred, "localhost", addr, start + Duration::from_millis(300))
                .expect("dial");
            poll_fn(|cx| conn.poll_ready(cx)).await
        });
        assert_eq!(r, Err(crate::NetError::timeout(crate::TimeoutPhase::Connect)));
        let took = start.elapsed();
        assert!(
            (Duration::from_millis(300)..Duration::from_secs(2)).contains(&took),
            "{took:?}"
        );
    }
}
