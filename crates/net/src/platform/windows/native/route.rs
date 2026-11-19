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

use super::super::proxy::{self, Hop};
use super::super::{Origin, Session};
use super::auth::Handshake;
use super::stream::Conn;
use super::tls::Alpn;
use super::{Flow, IdleTimer, Shared, cancellable, discard_body, h1, read_head};
use crate::error::{NetError, TimeoutPhase};
use crate::platform::Prepared;
use crate::policy::{CustomProxy, ProxyOptions, ProxyUrl};

/// Where a new connection goes first.
enum Route {
    Direct,
    Proxy(Origin),
    /// The system's ordered hops (with failover).
    System(Arc<Session>, Arc<proxy::Route>),
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// `host` matches an explicit bypass entry: `host`, `*.domain` (any
/// subdomain), `<local>` (single-label names), `*`.
fn bypassed(bypass: &[Box<str>], host: &str) -> bool {
    bypass.iter().any(|p| match &**p {
        "*" => true,
        "<local>" => !host.contains(['.', ':']),
        p => p.strip_prefix("*.").map_or(host == p, |d| {
            host.strip_suffix(d)
                .is_some_and(|sub| sub.ends_with('.') && sub.len() > 1)
        }),
    })
}

/// A proxy as the origin of its own (plain) connection.
fn proxy_origin(p: &ProxyUrl) -> Result<Origin, NetError> {
    if p.tls {
        return Err(NetError::Unsupported("https:// proxies"));
    }
    Ok(Origin {
        secure: false,
        host: p.host.to_ascii_lowercase(),
        port: p.port,
    })
}

/// A system hop's `http://host:port` server string.
fn hop_origin(server: &[u16]) -> Result<Origin, NetError> {
    let s = String::from_utf16_lossy(server.strip_suffix(&[0]).unwrap_or(server));
    proxy_origin(&s.parse()?)
}

impl Shared {
    async fn route(&self, origin: &Origin, req: &Prepared) -> Result<Route, NetError> {
        if is_loopback(&origin.host) {
            return Ok(Route::Direct);
        }
        match &self.options.proxy {
            ProxyOptions::None => Ok(Route::Direct),
            ProxyOptions::Custom(c) => custom(c, origin, req),
            ProxyOptions::System => {
                let session = self.winhttp.session()?;
                let Some(proxies) = &session.proxies else {
                    return Ok(Route::Direct);
                };
                let (tx, rx) = rt::sync::oneshot::channel();
                proxies.route(session, origin, move |r| {
                    let _ = tx.complete(r);
                });
                let route = rx.await.map_err(|_| NetError::Cancelled)?;
                Ok(Route::System(Arc::clone(session), route))
            }
        }
    }

    /// A new connection to `origin` (through its route), within the connect
    /// timeout: TCP, any proxy tunnel, then TLS offering `offer`.
    pub(super) async fn connect(
        &self,
        origin: &Origin,
        req: &Prepared,
        flow: &Flow,
        offer: Alpn,
    ) -> Result<Conn, NetError> {
        let connect = async {
            let (sock, proxy) = match self.route(origin, req).await? {
                Route::Direct => (super::tcp::connect(&origin.host, origin.port).await?, None),
                Route::Proxy(p) => (super::tcp::connect(&p.host, p.port).await?, Some(p)),
                Route::System(session, route) => failover(&session, &route, origin).await?,
            };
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
        let mut answer = self.preauth(proxy, &mut logon);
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

fn custom(c: &CustomProxy, origin: &Origin, req: &Prepared) -> Result<Route, NetError> {
    match c.for_target(&req.uri) {
        Some(p) if !bypassed(&c.bypass, &origin.host) => Ok(Route::Proxy(proxy_origin(p)?)),
        _ => Ok(Route::Direct),
    }
}

/// Connect to the first system hop that accepts a TCP connection, marking
/// the ones that refuse it (the cache then prefers the rest for a while).
async fn failover(
    session: &Session,
    route: &Arc<proxy::Route>,
    origin: &Origin,
) -> Result<(super::tcp::Socket, Option<Origin>), NetError> {
    let Some(cache) = &session.proxies else {
        return Err(NetError::Connect("no proxy route".into()));
    };
    let mut at = cache.pick(route, 0);
    let mut last = NetError::Connect("no usable proxy".into());
    while let Some(i) = at {
        let proxy = match route.hop(i) {
            Hop::Direct => Ok(None),
            Hop::Proxy(server) => hop_origin(server).map(Some),
        };
        let r = match &proxy {
            Ok(p) => {
                let (host, port) = p
                    .as_ref()
                    .map_or((&origin.host, origin.port), |p| (&p.host, p.port));
                super::tcp::connect(host, port).await
            }
            Err(e) => Err(e.clone()),
        };
        match (r, proxy) {
            (Ok(sock), Ok(p)) => return Ok((sock, p)),
            (Err(e), _) | (Ok(_), Err(e)) => last = e,
        }
        cache.failed(origin, route, i);
        at = cache.pick(route, i + 1);
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_patterns() {
        let b: Vec<Box<str>> = ["corp.example", "*.internal", "<local>"]
            .into_iter()
            .map(Into::into)
            .collect();
        assert!(bypassed(&b, "corp.example"));
        assert!(!bypassed(&b, "www.corp.example"));
        assert!(bypassed(&b, "a.b.internal"));
        assert!(!bypassed(&b, "internal.example"));
        assert!(!bypassed(&b, "xinternal.example"));
        assert!(bypassed(&b, "intranet"));
        assert!(!bypassed(&b, "example.com"));
        assert!(bypassed(&["*".into()], "anything.com"));
    }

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
