//! How a new connection reaches its origin: directly, or through an HTTP
//! proxy ([`ProxyOptions`]: an explicit one with its bypass list, or the
//! system's per-origin route with failover across its hops).
//!
//! Through a proxy, TLS and WebSocket origins get a `CONNECT` tunnel
//! (answering `407` challenges with `Negotiate` / `NTLM`, see [`auth`]);
//! plain `http://` requests are forwarded in absolute form, as `WinHTTP`,
//! curl and browsers do (proxies commonly refuse `CONNECT` to port 80).
//! `https://` proxies (TLS to the proxy itself) are not supported, as on
//! `WinHTTP`.
//!
//! [`auth`]: super::auth

use std::sync::Arc;

use http::header;

use super::super::Origin;
use super::super::proxy::{self, Hop, ProxyCache};
use super::auth::Handshake;
use super::stream::Conn;
use super::tcp::{self, Socket};
use super::tls::Alpn;
use super::{Flow, IdleTimer, Shared, cancellable, discard_body, h1, read_head};
use crate::error::{NetError, TimeoutPhase};
use crate::platform::Prepared;
use crate::policy::{ProxyOptions, ProxyScheme, ProxyUrl};

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A proxy as the origin of its own (plain) connection.
fn proxy_origin(p: &ProxyUrl) -> Result<Origin, NetError> {
    if p.scheme() == ProxyScheme::Https {
        return Err(NetError::Unsupported("https:// proxies"));
    }
    Ok(Origin {
        secure: false,
        host: p.host().to_ascii_lowercase(),
        port: p.port(),
    })
}

/// A system hop's `http://host:port` server string.
fn hop_origin(server: &[u16]) -> Result<Origin, NetError> {
    let s = String::from_utf16_lossy(server.strip_suffix(&[0]).unwrap_or(server));
    proxy_origin(&s.parse()?)
}

/// The route selected for a request: one hop (`None`: direct), or the
/// system's list (tried in order, [`failover`]). A plain-http request
/// selects it once, before its pool lookup, and its connect takes it along.
pub(super) enum Selected {
    Hop(Option<Origin>),
    System(Arc<proxy::Route>),
}

impl Shared {
    /// The route `req` to `origin` takes (custom rules, or the system route
    /// from the proxy cache, resolved once per URL there).
    async fn select(&self, origin: &Origin, req: &Prepared) -> Result<Selected, NetError> {
        #[cfg(test)]
        self.selects.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Selected::Hop(match &self.options.proxy {
            _ if is_loopback(&origin.host) => None,
            ProxyOptions::None => None,
            ProxyOptions::Custom(c) => c
                .for_target(&req.uri)
                .filter(|_| !c.bypasses(&origin.host))
                .map(proxy_origin)
                .transpose()?,
            ProxyOptions::System => {
                let session = self.winhttp.session()?;
                let (tx, rx) = rt::sync::oneshot::channel();
                session.proxies.route(session, origin, &req.uri, move |r| {
                    let _ = tx.complete(r);
                });
                return Ok(Selected::System(rx.await.map_err(|_| NetError::Cancelled)?));
            }
        }))
    }

    /// A connection along the route: `selected` by the caller (plain http:
    /// its pool lookup's), or selected here.
    async fn connect_route(
        &self,
        origin: &Origin,
        req: &Prepared,
        selected: Option<&Selected>,
    ) -> Result<(Socket, Option<Origin>), NetError> {
        let selected = match selected {
            Some(Selected::Hop(p)) => Selected::Hop(p.clone()),
            Some(Selected::System(r)) => Selected::System(Arc::clone(r)),
            None => self.select(origin, req).await?,
        };
        match selected {
            Selected::Hop(proxy) => connect_hop(origin, proxy).await,
            Selected::System(route) => failover(&self.winhttp.session()?.proxies, &route, origin).await,
        }
    }

    /// The proxy a plain-http request to `origin` is forwarded through
    /// (`None`: direct), as [`Self::connect`] would pick it first: the pool
    /// keys reusable connections by it, and a new connection takes it along
    /// (one selection per request).
    pub(super) async fn forward_hop(
        &self,
        origin: &Origin,
        req: &Prepared,
    ) -> Result<(Option<Origin>, Selected), NetError> {
        let selected = self.select(origin, req).await?;
        let hop = match &selected {
            Selected::Hop(proxy) => proxy.clone(),
            Selected::System(route) => {
                match self.winhttp.session()?.proxies.pick(route, 0).map(|i| route.hop(i)) {
                    Some(Hop::Proxy(server)) => Some(hop_origin(server)?),
                    Some(Hop::Direct) | None => None,
                }
            }
        };
        Ok((hop, selected))
    }

    /// A new connection to `origin` (through its route: `picked`, the hop
    /// the caller selected, or selected here), within the connect timeout:
    /// TCP, any proxy tunnel, then TLS offering `offer`.
    pub(super) async fn connect(
        &self,
        origin: &Origin,
        req: &Prepared,
        flow: &Flow,
        offer: Alpn,
        selected: Option<&Selected>,
    ) -> Result<Conn, NetError> {
        // A zero budget is spent before anything starts: fail at once, not
        // only if the connect happens not to finish on its first poll (the
        // timeout polls the connect before its timer).
        if req.timeouts.connect.is_zero() {
            return Err(NetError::timeout(TimeoutPhase::Connect));
        }
        let connect = async {
            let (sock, proxy) = self.connect_route(origin, req, selected).await?;
            if self.options.network_qos == qos::Qos::Background {
                sock.yield_link();
            }
            let mut conn = Conn::plain(sock);
            let websocket = matches!(req.uri.scheme_str(), Some("ws" | "wss"));
            match proxy {
                Some(p) if origin.secure || websocket => {
                    self.tunnel(&mut conn, &p, origin, flow).await?;
                }
                Some(p) => {
                    conn.forward = Some(p);
                    return Ok(conn);
                }
                None => {}
            }
            if origin.secure {
                conn.start_tls(self.cred()?, &origin.host, offer).await?;
            }
            Ok(conn)
        };
        cancellable(flow, rt::timeout(req.timeouts.connect, connect))
            .await?
            .map_err(|_| NetError::timeout(TimeoutPhase::Connect))?
    }

    /// `CONNECT` `origin` through `proxy` on `conn`.
    async fn tunnel(
        &self,
        conn: &mut Conn,
        proxy: &Origin,
        origin: &Origin,
        flow: &Flow,
    ) -> Result<(), NetError> {
        let authority = h1::host_header(&origin.host, origin.port, 0);
        let mut timer = IdleTimer::new(None);
        let mut logon: Option<Handshake> = None;
        let mut answer = self.preauth(proxy, &header::PROXY_AUTHENTICATE, &mut logon);
        loop {
            let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
            if let Some(a) = &answer {
                head.push_str("Proxy-Authorization: ");
                head.push_str(a.value.to_str().unwrap_or_default());
                head.push_str("\r\n");
            }
            head.push_str("\r\n");
            conn.queue(head.as_bytes())?;
            cancellable(flow, conn.flush()).await??;
            let resp = read_head(conn, flow, &mut timer, false)
                .await
                .map_err(|f| f.err)?;
            match resp.status {
                200..=299 if conn.rx.is_empty() => return Ok(()),
                200..=299 => {
                    return Err(NetError::Protocol(
                        "proxy sent data into a new tunnel".into(),
                    ));
                }
                407 => {
                    let framing = h1::framing(&http::Method::CONNECT, 407, &resp.headers)?;
                    answer = self
                        .challenged(
                            proxy,
                            &mut logon,
                            &resp.headers,
                            &header::PROXY_AUTHENTICATE,
                        )
                        .filter(|_| h1::keep_alive(resp.version, &resp.headers));
                    if answer.is_none() || !discard_body(conn, framing, flow, &mut timer).await? {
                        return Err(NetError::Connect(format!(
                            "proxy {}:{} requires authentication (407)",
                            proxy.host, proxy.port
                        )));
                    }
                }
                s => {
                    return Err(NetError::Connect(format!(
                        "proxy CONNECT {authority}: status {s}"
                    )));
                }
            }
        }
    }
}

async fn connect_hop(
    origin: &Origin,
    proxy: Option<Origin>,
) -> Result<(Socket, Option<Origin>), NetError> {
    let peer = proxy.as_ref().unwrap_or(origin);
    let socket = tcp::connect(&peer.host, peer.port).await?;
    Ok((socket, proxy))
}

/// Connect to the first system hop that accepts a TCP connection, marking
/// the ones that refuse it (the cache then prefers the rest for a while).
async fn failover(
    cache: &ProxyCache,
    route: &Arc<proxy::Route>,
    origin: &Origin,
) -> Result<(Socket, Option<Origin>), NetError> {
    let mut at = cache.pick(route, 0);
    let mut last = None;
    while let Some(i) = at {
        let proxy = match route.hop(i) {
            Hop::Direct => Ok(None),
            Hop::Proxy(server) => hop_origin(server).map(Some),
        };
        match proxy {
            Ok(p) => match connect_hop(origin, p).await {
                Ok(connected) => return Ok(connected),
                Err(e) => last = Some(e),
            },
            Err(e) => last = Some(e),
        }
        cache.failed(origin, route, i);
        at = cache.pick(route, i + 1);
    }
    Err(last.unwrap_or_else(|| NetError::Connect("no usable proxy".into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_hops_parse() {
        let w: Vec<u16> = "http://Proxy.Corp:3128\0".encode_utf16().collect();
        let o = hop_origin(&w).expect("hop");
        assert_eq!(
            (o.host.as_str(), o.port, o.secure),
            ("proxy.corp", 3128, false)
        );
        let w: Vec<u16> = "https://p:443\0".encode_utf16().collect();
        assert!(matches!(hop_origin(&w), Err(NetError::Unsupported(_))));
    }
}
