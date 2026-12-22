//! HTTP, SSE and `WebSocket` client on the OS network stack, plus a
//! pluggable [`transport::Transport`] for simulation.
//!
//! Backends: libcurl loaded at run time (Linux), `NSURLSession` (Apple),
//! `WinHTTP` (Windows). DNS, TLS, HTTP/2–3, proxies and cookies come from
//! the OS; this crate ships no TLS or HTTP implementation of its own.
//!
//! The crate is a functional core around a thin shell:
//!
//! - pure, sans-IO parts (no clock, no I/O): [`SseDecoder`],
//!   [`LineDecoder`], the URL / redirect / length / proxy policies, the
//!   Alt-Svc table, `WebSocket` close validation, [`Text`] and the codecs.
//!   Their properties live in `verify.rs` and run as unit tests, bolero
//!   property tests / fuzz targets and Kani proofs;
//! - the exchange bridge between a backend and the consumer (head, body
//!   queue, backpressure, cancellation, total deadline on `rt` timers);
//! - the backends, behind [`transport::Transport`].
//!
//! [`Client`] is `Clone + Send + Sync`; `send` / `connect_ws` futures are
//! `Send`. Dropping a `send` future, a [`Response`] or its [`BodyStream`]
//! before the end cancels the transfer. Every deadline uses `rt` timers, so
//! under `rt::sim` they run on virtual time.
#![cfg_attr(
    kani,
    allow(dead_code, reason = "Kani builds the pure core without the backends")
)]
#![forbid(unsafe_op_in_unsafe_fn)]

mod altsvc;
mod codec;
mod error;
mod exchange;
mod frames;
pub mod http;
mod network;
mod options;
mod platform;
mod policy;
mod request;
mod response;
mod rtx;
mod sse;
pub mod transport;
mod url;
mod util;
#[cfg(feature = "ws")]
mod waiters;
#[cfg(feature = "ws")]
mod ws;

#[cfg(all(test, not(feature = "ws")))]
compile_error!("net's tests need its default features");

// Not when another crate's proofs build this one without WebSockets.
#[cfg(any(all(test, not(loom)), all(kani, feature = "ws")))]
mod verify;

#[cfg(all(test, not(any(kani, loom))))]
mod dst;

pub use codec::{Decode, Encode, Text};
pub use error::{IoError, NetError, TimeoutPhase};
pub use exchange::BodyStream;
pub use frames::{DEFAULT_MAX_LINE_BYTES, FrameDecoder, Frames, LineDecoder};
pub use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version};
pub use options::{
    ClientOptions, ConstrainedNetworks, CookiePolicy, HttpVersionPref, RequestOptions,
};
pub use policy::{CustomProxy, ProxyOptions, ProxyScheme, ProxyUrl, Redirects, Timeouts};
pub use request::Request;
pub use response::Response;
pub use sse::{DEFAULT_MAX_EVENT_BYTES, SseDecoder, SseEvent, SseStream, parse_sse_bytes};
pub use url::Url;
#[cfg(feature = "ws")]
pub use ws::{WsConnection, WsMessage};

/// Apple-only API: the `NSURLSession` options with no portable counterpart.
#[cfg(target_vendor = "apple")]
pub mod apple {
    pub use crate::options::apple::ClientOptionsExt;
}

/// Windows-only API: the options with no portable counterpart.
#[cfg(windows)]
pub mod windows {
    pub use crate::options::windows::{Autologon, ClientOptionsExt};
}

use std::sync::Arc;

use crate::altsvc::AltSvcCache;
use crate::transport::{Prepared, Transport};
use crate::url::Kind;

/// `User-Agent` sent when [`ClientOptions::user_agent`] is unset.
pub const DEFAULT_USER_AGENT: &str = concat!("net/", env!("CARGO_PKG_VERSION"));

/// An HTTP / `WebSocket` client. Cheap to [`Clone`] (one `Arc`); concurrent
/// requests share one OS session (connection reuse and multiplexing are the
/// stack's).
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("options", &self.inner.options)
            .finish_non_exhaustive()
    }
}

struct Inner {
    transport: Arc<dyn Transport>,
    options: Arc<ClientOptions>,
    /// Validated `User-Agent` + default headers.
    defaults: HeaderMap,
    alt_svc: AltSvcCache,
}

impl Client {
    /// A client with default options.
    ///
    /// # Errors
    /// The platform backend cannot honour the options.
    pub fn new() -> Result<Self, NetError> {
        Self::with_options(ClientOptions::default())
    }

    /// The options builder; finish with [`ClientOptions::build`].
    pub fn builder() -> ClientOptions {
        ClientOptions::default()
    }

    fn with_options(mut options: ClientOptions) -> Result<Self, NetError> {
        let defaults = default_headers(&options)?;
        options.default_headers = options::DefaultHeaders::default();
        if let Some(base) = &options.base_url {
            url::check_base(base)?;
        }
        let custom = options.transport.take();
        let options = Arc::new(options);
        let transport = match custom {
            Some(t) => t.0,
            None => platform::open(&options)?,
        };
        let alt_svc = AltSvcCache::new(transport.learns_alt_svc(), options.alt_svc_dir.as_deref());
        Ok(Self {
            inner: Arc::new(Inner {
                transport,
                options,
                defaults,
                alt_svc,
            }),
        })
    }

    /// Load the OS stack on `rt`'s blocking lane now instead of inside the
    /// first request (on Linux: `dlopen` of libcurl and its TLS libraries,
    /// several milliseconds). Optional; never fails: the first request
    /// reports a missing stack.
    pub fn warm_up(&self) {
        let transport = Arc::clone(&self.inner.transport);
        drop(rtx::spawn_blocking(move || transport.warm_up()));
    }

    /// Perform an HTTP request. Resolves at the final status and headers;
    /// the body streams through [`Response::body`].
    ///
    /// # Errors
    /// Invalid request (before any I/O), transport failure, or a deadline.
    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let inner = &*self.inner;
        let prepared = self.prepare(req, Kind::Http)?;
        let learns = inner.alt_svc.learns();
        let request_url = learns.then(|| prepared.url.clone());
        let attempt = (learns && prepared.h3).then(AltSvcCache::attempt);
        let (tx, mut body) = BodyStream::channel(&prepared.method);
        if let Some(at) = prepared
            .timeouts
            .total
            .and_then(|t| rtx::now().checked_add(t))
        {
            body.set_deadline(at);
        }
        inner.transport.start(prepared, tx)?;
        let head = body.head().await?;
        if let Some(url) = request_url {
            let answered = body.take_url();
            // The version is the last hop's: evidence about this origin only
            // when no redirect was followed.
            if let (Some(started), None, Some(version)) = (attempt, &answered, head.version) {
                if version == Version::Http3 {
                    inner.alt_svc.h3_worked(&url, started);
                } else if body.connection() == transport::Connection::Dialed {
                    inner.alt_svc.h3_failed(&url, started);
                }
            }
            inner
                .alt_svc
                .observe(answered.as_ref().unwrap_or(&url), &head.headers);
        }
        Ok(Response {
            status: head.status,
            headers: head.headers,
            body,
        })
    }

    /// Open a `WebSocket` (`ws://`, `wss://`; `http(s)://` is mapped). The
    /// total timeout bounds the handshake.
    ///
    /// # Errors
    /// Invalid URL, handshake failure, timeout, or no `WebSocket` support.
    #[cfg(feature = "ws")]
    pub async fn connect_ws(&self, req: Request) -> Result<WsConnection, NetError> {
        let prepared = self.prepare(req, Kind::WebSocket)?;
        let total = prepared.timeouts.total;
        let connect = self.inner.transport.connect_ws(prepared);
        let socket = rtx::timeout(total, connect)
            .await
            .map_err(|_| NetError::timeout(TimeoutPhase::Total))??;
        Ok(WsConnection::new(socket))
    }

    /// URL resolution and validation, defaults, effective policies, the
    /// HTTP/3 decision.
    fn prepare(&self, req: Request, kind: Kind) -> Result<Prepared, NetError> {
        let inner = &*self.inner;
        let opts = &*inner.options;
        let Request {
            method,
            url,
            mut headers,
            body,
            options: req_opts,
        } = req;
        let url = url::resolve(opts.base_url.as_deref(), url, kind)?;
        for name in inner.defaults.keys() {
            if !headers.contains_key(name) {
                for v in inner.defaults.get_all(name) {
                    headers.append(name.clone(), v.clone());
                }
            }
        }
        let body =
            body.filter(|b| !b.is_empty() && method != Method::GET && method != Method::HEAD);
        let h3 = match opts.http_version {
            HttpVersionPref::Http3 => !inner.alt_svc.h3_penalized(&url),
            HttpVersionPref::Auto => inner.alt_svc.knows_h3(&url),
            _ => false,
        };
        Ok(Prepared {
            decompress: opts.decompress
                && !headers.contains_key(crate::http::header::ACCEPT_ENCODING),
            method,
            url,
            headers,
            body,
            redirects: req_opts.redirects.unwrap_or(opts.redirects),
            timeouts: req_opts.timeouts.or(opts.timeouts).into(),
            use_cookies: opts.use_cookies && req_opts.cookies == CookiePolicy::Inherit,
            h3,
            max_ws_message: opts.max_ws_message,
        })
    }
}

fn default_headers(options: &ClientOptions) -> Result<HeaderMap, NetError> {
    let mut map = HeaderMap::new();
    let ua = options.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
    let v =
        HeaderValue::try_from(ua).map_err(|_| NetError::Invalid(format!("user agent {ua:?}")))?;
    map.insert(crate::http::header::USER_AGENT, v);
    for (name, value) in &options.default_headers.0 {
        let n = HeaderName::try_from(name.as_str())
            .map_err(|_| NetError::Invalid(format!("default header name {name:?}")))?;
        let mut v = HeaderValue::try_from(value.as_str())
            .map_err(|_| NetError::Invalid(format!("default header value for {name:?}")))?;
        v.set_sensitive(policy::CREDENTIAL_HEADERS.contains(&n));
        map.append(n, v);
    }
    Ok(map)
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<Client>();
    send_sync::<Response>();
    send_sync::<BodyStream>();
    #[cfg(feature = "ws")]
    send_sync::<WsConnection>();
    send_sync::<NetError>();
};

#[cfg(test)]
fn _assert_send_futures(client: &Client, req: Request) {
    fn send<T: Send>(_: &T) {}
    send(&client.send(req.clone()));
    send(&client.connect_ws(req));
}

#[cfg(test)]
pub(crate) mod fake;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_credentials_hidden_from_debug() {
        let options = ClientOptions::default()
            .default_header("authorization", "Bearer s3cret")
            .default_header("x-keep", "visible");
        let shown = format!("{options:?}");
        assert!(
            !shown.contains("s3cret") && shown.contains("authorization"),
            "{shown}"
        );
        let map = default_headers(&options).unwrap();
        assert!(
            map.get(crate::http::header::AUTHORIZATION)
                .unwrap()
                .is_sensitive()
        );
        assert!(!map.get("x-keep").unwrap().is_sensitive());
    }

    #[test]
    fn default_headers_validated() {
        let ok = ClientOptions::default()
            .user_agent("ua/1")
            .default_header("x-a", "1")
            .default_header("x-a", "2");
        let map = default_headers(&ok).unwrap();
        assert_eq!(map.get_all("x-a").count(), 2);
        assert_eq!(map.get(crate::http::header::USER_AGENT).unwrap(), "ua/1");
        let map = default_headers(&ClientOptions::default()).unwrap();
        assert_eq!(
            map.get(crate::http::header::USER_AGENT).unwrap(),
            DEFAULT_USER_AGENT
        );
        let bad = ClientOptions::default().default_header("bad name", "1");
        assert!(matches!(default_headers(&bad), Err(NetError::Invalid(_))));
        let bad = ClientOptions::default().user_agent("a\nb");
        assert!(matches!(default_headers(&bad), Err(NetError::Invalid(_))));
    }

    #[test]
    fn send_streams_through_the_transport_and_learns_h3() {
        let fake = fake::Fake::learning();
        let client = Client::builder()
            .transport(Arc::clone(&fake) as Arc<dyn Transport>)
            .build()
            .unwrap();
        let server = std::thread::spawn(move || {
            let (req, tx) = loop {
                if let Some(x) = fake.take() {
                    break x;
                }
                std::thread::yield_now();
            };
            let mut h = crate::http::HeaderMap::new();
            h.insert(
                crate::http::HeaderName::from_static("alt-svc"),
                crate::http::HeaderValue::from_static("h3=\":443\"; ma=60"),
            );
            tx.respond(transport::Head::with_status(StatusCode::OK, h, None));
            tx.push(&b"hi"[..]);
            tx.close();
            req
        });
        let resp = rtx::run(client.send(Request::get("https://h3.example/"))).unwrap();
        assert_eq!(&*rtx::run(resp.text()).unwrap(), "hi");
        assert!(!server.join().unwrap().h3, "nothing known yet");
        let next = client
            .prepare(Request::get("https://h3.example/x"), Kind::Http)
            .unwrap();
        assert!(next.h3, "learned from Alt-Svc");
    }

    #[test]
    fn prepare_resolves_policies() {
        let fake = fake::Fake::new();
        let client = Client::builder()
            .base_url("https://api.example/v1/")
            .timeout(std::time::Duration::from_secs(5))
            .use_cookies(false)
            .transport(fake)
            .build()
            .unwrap();
        let req = Request::get("items#frag")
            .header("accept-encoding", "identity")
            .unwrap()
            .body(&b"ignored for GET"[..])
            .options(RequestOptions::new().redirects(Redirects::NONE));
        let p = client.prepare(req, Kind::Http).unwrap();
        assert_eq!(p.url, "https://api.example/v1/items");
        assert_eq!(p.redirects, Redirects::NONE);
        assert_eq!(p.timeouts.total, Some(std::time::Duration::from_secs(5)));
        assert!(!p.use_cookies && p.body.is_none());
        assert!(!p.decompress, "the caller chose an encoding");
        assert_eq!(p.headers.get("user-agent").unwrap(), DEFAULT_USER_AGENT);
        assert!(
            client
                .prepare(Request::get("ftp://x/"), Kind::Http)
                .is_err()
        );
        let p = client
            .prepare(Request::get("https://h/ws"), Kind::WebSocket)
            .unwrap();
        assert_eq!(p.url, "wss://h/ws");
        let p = client
            .prepare(
                Request::get("https://h/")
                    .header("user-agent", "mine")
                    .unwrap(),
                Kind::Http,
            )
            .unwrap();
        assert_eq!(
            p.headers.get_all("user-agent").count(),
            1,
            "request headers win per name"
        );
        assert!(matches!(
            Client::builder()
                .base_url("ftp://x")
                .transport(fake::Fake::new())
                .build(),
            Err(NetError::Invalid(_))
        ));
    }
}
