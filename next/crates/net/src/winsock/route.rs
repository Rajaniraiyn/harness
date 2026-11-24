//! Direct, forward-proxy and CONNECT routes for one HTTP hop.

use super::{
    State,
    auth::{self, Handshake},
    conn::{Wire, authority},
    dial,
    h1::{self, Decoder, Framing, ResponseHead, Step},
    h2,
    pool::{Key, Lookup},
    quic::ConnectionUse,
};
use crate::{Autologon, BoxFuture, Error, Headers, Kind, Method, Proxy, Url};
use bytes::Buf;
use std::{
    future::{Future, poll_fn},
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, Wake, Waker},
};

pub(super) async fn select(state: &State, origin: &Url) -> Result<Vec<Option<Url>>, Error> {
    Ok(match &state.config.proxy {
        Proxy::None => vec![None],
        Proxy::Url(url) => vec![Some(url.clone())],
        Proxy::System => {
            state
                .system_proxy
                .resolve(origin, state.config.autologon)
                .await?
        }
    })
}

pub(super) struct Route {
    pub(super) wire: Wire,
    pub(super) key: Key,
    pub(super) reused: bool,
    pub(super) proxy: Option<Url>,
}

/// What a route leads to: a socket for one HTTP/1.1 exchange, or a shared HTTP/2 connection.
pub(super) enum Opened {
    H1(Box<Route>),
    H2 { conn: h2::Conn, key: Key },
}

impl Opened {
    /// The HTTP/1.1 route, for a caller that offered nothing else.
    pub(super) fn into_h1(self) -> Result<Route, Error> {
        match self {
            Self::H1(route) => Ok(*route),
            Self::H2 { .. } => Err(Error::new(Kind::Protocol, "unexpected ALPN")),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Request,
    FreshRequest,
    WebSocket,
}

pub(super) enum Raced {
    Tcp(Opened),
    Quic(Arc<super::quic::Session>, ConnectionUse),
}

impl std::fmt::Debug for Raced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Tcp(_) => "Raced::Tcp",
            Self::Quic(..) => "Raced::Quic",
        })
    }
}

pub(super) async fn race(
    state: &State,
    origin: &Url,
    body_len: Option<u64>,
    hops: &[Option<Url>],
    proxy_auth: Option<&str>,
) -> Result<Raced, Error> {
    use super::{
        Signal, lock,
        quic::{Cache, Candidate},
    };
    use std::{pin::pin, time::Instant};

    let tcp = open(state, origin, hops, Mode::Request, proxy_auth);
    if !origin.scheme_is_https()
        || !matches!(hops.first(), Some(None))
        || body_len.is_some_and(|n| n > 1 << 20)
    {
        return tcp.await.map(Raced::Tcp);
    }
    let candidate = Cache::acquire(&state.alternatives, origin, Instant::now());
    let (alt, claim) = match candidate {
        Some(Candidate::Parked(session)) => return Ok(Raced::Quic(session, ConnectionUse::Parked)),
        Some(Candidate::Dial(alt, claim)) => (alt, claim),
        None => return tcp.await.map(Raced::Tcp),
    };
    let mut dialing = Dialing {
        cache: Arc::clone(&state.alternatives),
        claim: claim.clone(),
        armed: true,
    };
    let qos = state.config.qos;
    let mut udp = dial(state, origin.clone(), alt);
    let deadline = Arc::new(Signal::default());
    let at = Instant::now() + std::time::Duration::from_millis(250);
    let mut alarm = None;
    let cold = poll_fn(|cx| {
        deadline.watch(cx.waker());
        if deadline.ready() || Instant::now() >= at {
            return Poll::Ready(());
        }
        if alarm.is_none() {
            let elapsed = Arc::clone(&deadline);
            let Ok(timer) = rt::Timer::new(qos, move || elapsed.finish(())) else {
                return Poll::Ready(());
            };
            timer.set(at);
            alarm = Some(timer);
        }
        if deadline.ready() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    });
    let mut tcp = pin!(open_after(
        state,
        origin,
        hops,
        Mode::Request,
        proxy_auth,
        cold
    ));
    let mut udp_pending = true;
    let mut tcp_error = None;
    let winner = poll_fn(|cx| {
        if udp_pending {
            match udp.as_mut().poll(cx) {
                Poll::Ready(Ok(session)) => {
                    dialing.armed = false;
                    Cache::park(&state.alternatives, &claim, &session);
                    return Poll::Ready(Ok(Raced::Quic(session, ConnectionUse::Fresh)));
                }
                Poll::Ready(Err(_)) => {
                    dialing.armed = false;
                    lock(&state.alternatives).broken(&claim, Instant::now());
                    udp_pending = false;
                    deadline.finish(());
                }
                Poll::Pending => {}
            }
        }
        if tcp_error.is_none()
            && let Poll::Ready(result) = tcp.as_mut().poll(cx)
        {
            match result {
                Ok(route) => return Poll::Ready(Ok(Raced::Tcp(route))),
                Err(error) => tcp_error = Some(error),
            }
        }
        match (udp_pending, tcp_error) {
            (false, Some(error)) => Poll::Ready(Err(error)),
            _ => Poll::Pending,
        }
    })
    .await;
    if matches!(winner, Ok(Raced::Tcp(_))) && udp_pending {
        dialing.armed = false;
        DialJob::start(&state.alternatives, claim, udp);
    }
    winner
}

type QuicDial = BoxFuture<'static, Result<Arc<super::quic::Session>, Error>>;

fn dial(state: &State, origin: Url, alt: super::quic::Alternative) -> QuicDial {
    let credential = state
        .quic_credential
        .get_or_init(|| super::quic::Credential::new(&state.config).map(Arc::new))
        .clone();
    let qos = state.config.qos;
    Box::pin(async move { super::quic::Session::connect(credential?, origin, alt, qos).await })
}

/// A claim on dialing an alternative, given up when the race is dropped before the dial's
/// outcome is known (a settled outcome, or a hand-off to the background, disarms it).
struct Dialing {
    cache: Arc<std::sync::Mutex<super::quic::Cache>>,
    claim: super::quic::Claim,
    armed: bool,
}

impl Drop for Dialing {
    fn drop(&mut self) {
        if self.armed {
            super::lock(&self.cache).release(&self.claim);
        }
    }
}

/// A handshake that lost to TCP, driven by its own I/O completions while the
/// alternative still owns it. Its callback waker and cache reference are weak.
pub(super) struct DialJob {
    cache: Weak<Mutex<super::quic::Cache>>,
    claim: super::quic::Claim,
    state: Mutex<DialState>,
}

impl std::fmt::Debug for DialJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialJob").finish_non_exhaustive()
    }
}

struct DialState {
    dial: Option<QuicDial>,
    notified: bool,
}

struct DialWake(Weak<DialJob>);

impl Wake for DialWake {
    fn wake(self: Arc<Self>) {
        if let Some(job) = self.0.upgrade() {
            job.drive();
        }
    }
}

impl DialJob {
    fn start(cache: &Arc<Mutex<super::quic::Cache>>, claim: super::quic::Claim, dial: QuicDial) {
        let job = Arc::new(Self {
            cache: Arc::downgrade(cache),
            claim,
            state: Mutex::new(DialState {
                dial: Some(dial),
                notified: false,
            }),
        });
        if super::lock(cache).continue_dial(&job.claim, &job) {
            job.drive();
        }
    }

    fn drive(self: &Arc<Self>) {
        let mut dial = {
            let mut state = super::lock(&self.state);
            let Some(dial) = state.dial.take() else {
                state.notified = true;
                return;
            };
            dial
        };
        let waker = Waker::from(Arc::new(DialWake(Arc::downgrade(self))));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(result) = dial.as_mut().poll(&mut cx) {
                if let Some(cache) = self.cache.upgrade() {
                    match result {
                        Ok(session) => super::quic::Cache::park(&cache, &self.claim, &session),
                        Err(_) => {
                            super::lock(&cache).broken(&self.claim, std::time::Instant::now());
                        }
                    }
                }
                return;
            }
            let mut state = super::lock(&self.state);
            if !std::mem::take(&mut state.notified) {
                state.dial = Some(dial);
                return;
            }
        }
    }
}

pub(super) async fn open(
    state: &State,
    origin: &Url,
    hops: &[Option<Url>],
    mode: Mode,
    proxy_auth: Option<&str>,
) -> Result<Opened, Error> {
    open_after(
        state,
        origin,
        hops,
        mode,
        proxy_auth,
        std::future::ready(()),
    )
    .await
}

async fn open_after(
    state: &State,
    origin: &Url,
    hops: &[Option<Url>],
    mode: Mode,
    proxy_auth: Option<&str>,
    cold: impl std::future::Future<Output = ()>,
) -> Result<Opened, Error> {
    let mut cold = Some(cold);
    let mut error = Error::new(Kind::Connect, "no usable proxy route");
    for proxy in hops {
        let key = Key::new(origin, proxy.clone());
        // An HTTPS origin may speak HTTP/2: one connection serves every request to it, and the
        // first dial settles what the origin speaks while the others wait for it.
        let claim = if origin.scheme_is_https() && !matches!(mode, Mode::WebSocket) {
            match poll_fn(|cx| state.pool.poll_h2(&key, cx)).await {
                Lookup::Conn(conn) => return Ok(Opened::H2 { conn, key }),
                Lookup::Dial(claim) => Some(claim),
                Lookup::H1 => None,
            }
        } else {
            None
        };
        if matches!(mode, Mode::Request)
            && let Some(wire) = state.pool.take(&key)
        {
            return Ok(Opened::H1(Box::new(Route {
                wire,
                key,
                reused: true,
                proxy: proxy.clone(),
            })));
        }
        let alpn: &[&[u8]] = if claim.is_some() {
            &[b"h2", b"http/1.1"]
        } else {
            &[b"http/1.1"]
        };
        if let Some(cold) = cold.take() {
            cold.await;
        }
        match fresh(state, origin, proxy.as_ref(), mode, proxy_auth, alpn).await {
            Ok(wire) if wire.is_h2() => {
                let conn = h2::Conn::start(wire, state.config.qos);
                if let Some(claim) = claim {
                    claim.ready(&conn);
                }
                return Ok(Opened::H2 { conn, key });
            }
            Ok(wire) => {
                if let Some(claim) = claim {
                    claim.h1();
                }
                return Ok(Opened::H1(Box::new(Route {
                    wire,
                    key,
                    reused: false,
                    proxy: proxy.clone(),
                })));
            }
            Err(e) => error = e,
        }
    }
    Err(error)
}

async fn fresh(
    state: &State,
    origin: &Url,
    proxy: Option<&Url>,
    mode: Mode,
    proxy_auth: Option<&str>,
    alpn: &[&[u8]],
) -> Result<Wire, Error> {
    let peer = proxy.unwrap_or(origin);
    if proxy.is_some_and(Url::scheme_is_https) {
        return Err(Error::new(Kind::Unsupported, "HTTPS proxy"));
    }
    let mut wire = Wire::new(dial::connect(peer.host(), peer.port(), state.config.qos).await?);
    if let Some(proxy) = proxy {
        if origin.scheme_is_https() || matches!(mode, Mode::WebSocket) {
            tunnel(state, &mut wire, proxy, origin, proxy_auth).await?;
        } else {
            wire.proxy_form = true;
        }
    }
    if origin.scheme_is_https() {
        wire.handshake(state.credential()?, origin.host(), state.config.qos, alpn)
            .await?;
    }
    Ok(wire)
}

async fn tunnel(
    state: &State,
    wire: &mut Wire,
    proxy: &Url,
    origin: &Url,
    supplied: Option<&str>,
) -> Result<(), Error> {
    let authority = authority(origin);
    let mut auth = Auth::new(proxy, state.config.autologon);
    let mut answer = supplied.map(str::to_owned);
    loop {
        let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
        if let Some(answer) = &answer {
            head.push_str("Proxy-Authorization: ");
            head.push_str(answer);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        wire.queue(head.into_bytes().into())?;
        wire.flush().await?;
        let response = wire.head().await?;
        if response.status.is_success() && wire.input.is_empty() {
            return Ok(());
        }
        if response.status.get() != 407 || supplied.is_some() || !h1::keep_alive(&response) {
            return Err(Error::new(Kind::Connect, "proxy CONNECT rejected"));
        }
        let Some(next) = auth.answer(&response.headers, "proxy-authenticate")? else {
            return Err(Error::new(Kind::Connect, "proxy CONNECT authentication"));
        };
        drain(wire, &response, Method::Get).await?;
        answer = Some(next.value);
    }
}

pub(super) async fn drain(
    wire: &mut Wire,
    head: &ResponseHead,
    method: Method,
) -> Result<(), Error> {
    let framing = h1::framing(method, head)?;
    if matches!(framing, Framing::CloseDelimited) {
        return Err(Error::new(
            Kind::Protocol,
            "authentication response closed the connection",
        ));
    }
    let mut decoder = Decoder::new(framing);
    loop {
        let (step, used) = decoder.step(&wire.input)?;
        wire.input.advance(used);
        match step {
            Step::Done if wire.input.is_empty() => return Ok(()),
            Step::Done => {
                return Err(Error::new(
                    Kind::Protocol,
                    "bytes after authentication response",
                ));
            }
            Step::Data(_) => {}
            Step::Need => {
                if !std::future::poll_fn(|cx| wire.poll_read(cx)).await? {
                    return Err(Error::new(Kind::Protocol, "short authentication response"));
                }
            }
        }
    }
}

pub(super) struct Auth<'a> {
    peer: &'a Url,
    policy: Autologon,
    handshake: Option<Handshake>,
    rounds: u8,
}

impl<'a> Auth<'a> {
    pub(super) fn new(peer: &'a Url, policy: Autologon) -> Self {
        Self {
            peer,
            policy,
            handshake: None,
            rounds: 0,
        }
    }

    pub(super) fn answer(
        &mut self,
        headers: &Headers,
        field: &str,
    ) -> Result<Option<auth::Answer>, Error> {
        if self.rounds == 5 || !autologon(self.policy, self.peer.host(), field) {
            return Ok(None);
        }
        let Some((scheme, token)) = auth::challenge(headers, field) else {
            return Ok(None);
        };
        match &mut self.handshake {
            Some(current) if current.scheme() == scheme => {}
            Some(current) => *current = current.switch(scheme, self.peer.host())?,
            None => self.handshake = Some(Handshake::new(scheme, self.peer.host())?),
        }
        self.rounds += 1;
        Ok(self.handshake.as_mut().and_then(|state| state.step(&token)))
    }
}

fn autologon(policy: Autologon, host: &str, field: &str) -> bool {
    match policy {
        Autologon::Never => false,
        Autologon::Intranet => {
            field == "proxy-authenticate"
                || !host.contains(['.', ':'])
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        Autologon::Always => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::winsock::quic::{Cache, Candidate};
    use std::time::Instant;

    #[test]
    fn a_warm_tcp_route_does_not_wait_for_the_cold_dial_gate() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = Url::try_from(format!("http://127.0.0.1:{port}/").as_str()).unwrap();
        let state = super::super::transport(&crate::Config::default())
            .unwrap()
            .0;
        let wire =
            Wire::new(rt::block_on(dial::connect(origin.host(), port, state.config.qos)).unwrap());
        let key = Key::new(&origin, None);
        state.pool.park(key, wire);
        let route = std::pin::pin!(open_after(
            &state,
            &origin,
            &[None],
            Mode::Request,
            None,
            std::future::pending(),
        ));
        assert!(matches!(
            route.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(Opened::H1(route))) if route.reused
        ));
    }

    #[test]
    fn dropping_the_cache_cancels_an_unfinished_background_dial() {
        let cache = Arc::new(Mutex::new(Cache::default()));
        let origin = Url::try_from("https://example.test/").unwrap();
        let mut headers = Headers::new();
        headers.append("alt-svc", "h3=\":443\"").unwrap();
        let now = Instant::now();
        Cache::observe(&cache, &origin, &headers, now);
        let Some(Candidate::Dial(_, claim)) = Cache::acquire(&cache, &origin, now) else {
            panic!("expected a dial");
        };
        let lease = Arc::new(());
        let reserved = Arc::clone(&lease);
        DialJob::start(
            &cache,
            claim,
            Box::pin(async move {
                let result = std::future::pending().await;
                drop(reserved);
                result
            }),
        );
        assert_eq!(Arc::strong_count(&lease), 2);
        drop(cache);
        assert_eq!(Arc::strong_count(&lease), 1);
    }
}
