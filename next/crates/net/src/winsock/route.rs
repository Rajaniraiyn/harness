//! Direct, forward-proxy and CONNECT routes for one HTTP hop.

use super::{
    State,
    auth::{self, Handshake, Scheme},
    conn::{Wire, authority},
    dial,
    h1::{self, Decoder, Framing, ResponseHead, Step},
    pool::Key,
};
use crate::{Autologon, Error, Headers, Kind, Method, Proxy, Url};
use bytes::Buf;

pub(super) async fn select(state: &State, origin: &Url) -> Result<Vec<Option<Url>>, Error> {
    Ok(match &state.config.proxy {
        Proxy::None => vec![None],
        Proxy::Url(url) => vec![Some(url.clone())],
        Proxy::System
            if origin.host().eq_ignore_ascii_case("localhost")
                || origin
                    .host()
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()) =>
        {
            vec![None]
        }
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

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Request,
    FreshRequest,
    WebSocket,
}

pub(super) async fn open(
    state: &State,
    origin: &Url,
    hops: &[Option<Url>],
    mode: Mode,
    proxy_auth: Option<&str>,
) -> Result<Route, Error> {
    let mut error = Error::new(Kind::Connect, "no usable proxy route");
    for proxy in hops {
        let key = Key::new(origin, proxy.clone());
        if matches!(mode, Mode::Request)
            && let Some(wire) = state.pool.take(&key)
        {
            return Ok(Route {
                wire,
                key,
                reused: true,
                proxy: proxy.clone(),
            });
        }
        match fresh(state, origin, proxy.as_ref(), mode, proxy_auth).await {
            Ok(wire) => {
                return Ok(Route {
                    wire,
                    key,
                    reused: false,
                    proxy: proxy.clone(),
                });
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
        wire.handshake(state.credential()?, origin.host(), state.config.qos)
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
        answer = Some(next);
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
            Step::Done { .. } if wire.input.is_empty() => return Ok(()),
            Step::Done { .. } => {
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
    handshake: Option<(std::mem::Discriminant<Scheme>, Handshake)>,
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
    ) -> Result<Option<String>, Error> {
        if self.rounds == 5 || !autologon(self.policy, self.peer.host(), field) {
            return Ok(None);
        }
        let Some((scheme, token)) = auth::challenge(headers, field) else {
            return Ok(None);
        };
        if matches!(scheme, Scheme::Basic) {
            return Ok(None);
        }
        if self
            .handshake
            .as_ref()
            .is_none_or(|(current, _)| *current != std::mem::discriminant(&scheme))
        {
            self.handshake = Some((
                std::mem::discriminant(&scheme),
                Handshake::new(scheme, self.peer.host())?,
            ));
        }
        self.rounds += 1;
        Ok(self
            .handshake
            .as_mut()
            .and_then(|(_, state)| state.step(&token))
            .map(|answer| answer.value))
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
