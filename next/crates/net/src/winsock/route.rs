//! Direct, forward-proxy and CONNECT routes for one HTTP hop.

use super::{
    State,
    auth::{self, Handshake},
    conn::{Wire, authority},
    dial,
    h1::{self, Decoder, Framing, ResponseHead, Step},
    h2,
    pool::{Key, Lookup},
};
use crate::{Autologon, Error, Headers, Kind, Method, Proxy, Url};
use bytes::Buf;
use std::{future::poll_fn, sync::Arc};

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
    Quic(std::sync::Arc<super::quic::Session>),
}

impl std::fmt::Debug for Raced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Tcp(_) => "Raced::Tcp",
            Self::Quic(_) => "Raced::Quic",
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
    use super::{Signal, lock};
    use std::{
        future::{Future, poll_fn},
        pin::pin,
        task::Poll,
        time::Instant,
    };

    let tcp = open(state, origin, hops, Mode::Request, proxy_auth);
    if !origin.scheme_is_https()
        || !matches!(hops.first(), Some(None))
        || body_len.is_some_and(|n| n > 1 << 20)
    {
        return tcp.await.map(Raced::Tcp);
    }
    let candidate = advertised(&lock(&state.alternatives), origin);
    let Some((alt, session)) = candidate else {
        return tcp.await.map(Raced::Tcp);
    };
    if let Some(session) = session {
        return Ok(Raced::Quic(session));
    }
    // One handshake per endpoint at a time: while one is pending its outcome decides, and this
    // request, which a warm connection would beat anyway, goes straight to TCP.
    if !lock(&state.alternatives).claim(origin, &alt) {
        return tcp.await.map(Raced::Tcp);
    }
    let mut dialing = Dialing {
        cache: Arc::clone(&state.alternatives),
        origin: origin.clone(),
        alt: alt.clone(),
        armed: true,
    };
    let qos = state.config.qos;
    let current = std::sync::Mutex::new(None);
    let mut udp = pin!(dial(state, origin, &alt, &current));
    let mut tcp = pin!(tcp);
    let deadline = Arc::new(Signal::default());
    let alarm = {
        let deadline = Arc::clone(&deadline);
        rt::Timer::new(qos, move || deadline.finish(())).ok()
    };
    let mut delay = Some(Instant::now() + std::time::Duration::from_millis(250));
    let mut udp_pending = true;
    let mut tcp_started = false;
    let mut tcp_error = None;
    poll_fn(|cx| {
        if udp_pending {
            match udp.as_mut().poll(cx) {
                Poll::Ready(Ok(session)) => {
                    dialing.armed = false;
                    let old = lock(&state.alternatives).park(origin, &alt, &session);
                    drop(old);
                    return Poll::Ready(Ok(Raced::Quic(session)));
                }
                Poll::Ready(Err(_)) => {
                    dialing.armed = false;
                    lock(&state.alternatives).broken(origin, &alt, Instant::now());
                    udp_pending = false;
                }
                Poll::Pending => {}
            }
        }
        if !tcp_started {
            tcp_started = !udp_pending
                || if let Some(alarm) = &alarm {
                    deadline.watch(cx.waker());
                    if let Some(at) = delay.take() {
                        alarm.set(at);
                    }
                    deadline.ready()
                } else {
                    true
                };
        }
        if tcp_started
            && tcp_error.is_none()
            && let Poll::Ready(result) = tcp.as_mut().poll(cx)
        {
            match result {
                Ok(route) => {
                    // Losing the race is no failure: the handshake finishes on its own
                    // completions, and its session serves the next request.
                    if udp_pending && let Some(session) = lock(&current).take() {
                        // The handshake now settles the claim.
                        dialing.armed = false;
                        finish_in_background(&state.alternatives, origin, &alt, &session);
                    }
                    return Poll::Ready(Ok(Raced::Tcp(route)));
                }
                Err(error) => tcp_error = Some(error),
            }
        }
        match (udp_pending, tcp_error) {
            (false, Some(error)) => Poll::Ready(Err(error)),
            _ => Poll::Pending,
        }
    })
    .await
}

/// Dials `alt` over QUIC; `current` holds the session being established, for a caller that
/// stops waiting for it.
async fn dial(
    state: &State,
    origin: &Url,
    alt: &super::quic::Alternative,
    current: &std::sync::Mutex<Option<Arc<super::quic::Session>>>,
) -> Result<Arc<super::quic::Session>, Error> {
    let credential = state
        .quic_credential
        .get_or_init(|| super::quic::Credential::new(&state.config).map(Arc::new))
        .as_ref()
        .map_err(|error| *error)?;
    let qos = state.config.qos;
    super::quic::Session::connect(
        Arc::clone(credential),
        origin,
        &alt.host,
        alt.port,
        qos,
        current,
    )
    .await
}

/// The alternative `origin` advertises and is not cooling down from, with its parked session.
fn advertised(
    cache: &super::quic::Cache,
    origin: &Url,
) -> Option<(super::quic::Alternative, Option<Arc<super::quic::Session>>)> {
    let alt = cache.get(origin, std::time::Instant::now())?;
    let session = cache.session(origin, &alt);
    Some((alt, session))
}

/// A claim on dialing an alternative, given up when the race is dropped before the dial's
/// outcome is known (a settled outcome, or a hand-off to the background, disarms it).
struct Dialing {
    cache: Arc<std::sync::Mutex<super::quic::Cache>>,
    origin: Url,
    alt: super::quic::Alternative,
    armed: bool,
}

impl Drop for Dialing {
    fn drop(&mut self) {
        if self.armed {
            super::lock(&self.cache).release(&self.origin, &self.alt);
        }
    }
}

/// Hands a QUIC handshake that lost the race to its own completions: success parks the session
/// for the origin's next request, a real failure marks the alternative broken.
fn finish_in_background(
    cache: &Arc<std::sync::Mutex<super::quic::Cache>>,
    origin: &Url,
    alt: &super::quic::Alternative,
    session: &Arc<super::quic::Session>,
) {
    let (cache, origin, alt) = (Arc::clone(cache), origin.clone(), alt.clone());
    session.finish_with(move |session, result| {
        let old = {
            let mut cache = super::lock(&cache);
            if result.is_ok() {
                cache.park(&origin, &alt, session)
            } else {
                cache.broken(&origin, &alt, std::time::Instant::now());
                None
            }
        };
        drop(old);
    });
}

pub(super) async fn open(
    state: &State,
    origin: &Url,
    hops: &[Option<Url>],
    mode: Mode,
    proxy_auth: Option<&str>,
) -> Result<Opened, Error> {
    let mut error = Error::new(Kind::Connect, "no usable proxy route");
    for proxy in hops {
        let key = Key::new(origin, proxy.clone());
        // An HTTPS origin may speak HTTP/2: one connection serves every request to it, and the
        // first dial settles what the origin speaks while the others wait for it.
        let claim = if origin.scheme_is_https() && !matches!(mode, Mode::WebSocket) {
            match poll_fn(|cx| state.pool.poll_h2(&key, mode, cx)).await {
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
        match fresh(state, origin, proxy.as_ref(), mode, proxy_auth, alpn).await {
            Ok(wire) if wire.is_h2() => {
                let conn = h2::Conn::start(wire);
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
