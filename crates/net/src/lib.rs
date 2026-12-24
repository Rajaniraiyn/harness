//! HTTP client on the OS network stack, plus a pluggable
//! [`transport::Transport`] for simulation.
//!
//! Backends: libcurl loaded at run time (Linux), `NSURLSession` (Apple),
//! `WinHTTP` (Windows). DNS, TLS, HTTP/2–3, proxies and cookies come from
//! the OS; this crate ships no TLS or HTTP implementation of its own.
//!
//! The crate is a functional core around a thin shell:
//!
//! - pure, sans-IO parts (no clock, no I/O): the URL / redirect / length
//!   policies, the Alt-Svc table.
//!   Their properties live in `verify.rs` and run as unit tests, bolero
//!   property tests / fuzz targets and Kani proofs;
//! - the exchange bridge between a backend and the consumer (head, body
//!   queue, backpressure, cancellation);
//! - the backends, behind [`transport::Transport`].
//!
//! [`Client`] is `Clone + Send + Sync`; `send` futures are `Send`.
//! Dropping a `send` future, a [`Response`] or its [`BodyStream`]
//! before the end cancels the transfer.
#![cfg_attr(
    kani,
    allow(dead_code, reason = "Kani builds the pure core without the backends")
)]
#![forbid(unsafe_op_in_unsafe_fn)]

mod altsvc;
mod error;
mod exchange;
pub mod http;
mod network;
mod options;
mod platform;
mod policy;
mod request;
mod response;
pub mod transport;
mod url;
mod util;

#[cfg(any(all(test, not(loom)), kani))]
mod verify;

#[cfg(all(test, not(any(kani, loom))))]
mod dst;

pub use error::{IoError, NetError, TimeoutPhase};
pub use exchange::BodyStream;
pub use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version, header};
pub use options::ClientOptions;
pub use request::Request;
pub use response::Response;
pub use url::Url;

/// `body` compressed for this `Content-Encoding` (`gzip`, `zstd`), if the OS
/// has a library for it. Takes milliseconds for a megabyte.
pub fn pack(body: &[u8], encoding: &str) -> Option<Vec<u8>> {
    platform::pack(body, encoding)
}

use std::sync::Arc;
use std::time::Duration;

use crate::altsvc::AltSvcCache;
use crate::transport::{Prepared, Transport};

/// An HTTP client. Cheap to [`Clone`] (one `Arc`); concurrent
/// requests share one OS session (connection reuse and multiplexing are the
/// stack's).
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

struct Inner {
    transport: Arc<dyn Transport>,
    /// Sent unless the request has its own.
    user_agent: Option<HeaderValue>,
    /// The longest a request may go without progress.
    idle: Option<Duration>,
    alt_svc: AltSvcCache,
}

impl Client {
    /// The options builder; finish with [`ClientOptions::build`].
    pub fn builder() -> ClientOptions {
        ClientOptions::default()
    }

    fn with_options(options: ClientOptions) -> Result<Self, NetError> {
        let user_agent =
            match options.user_agent.as_deref() {
                Some(ua) => Some(HeaderValue::try_from(ua).map_err(|_| {
                    NetError::Invalid(format!("user agent {}", ua.escape_default()))
                })?),
                None => None,
            };
        let transport = options
            .transport
            .map_or_else(platform::open, |custom| custom.0);
        let alt_svc = AltSvcCache::new(transport.learns_alt_svc(), options.alt_svc_dir.as_deref());
        Ok(Self {
            inner: Arc::new(Inner {
                transport,
                user_agent,
                idle: options.idle,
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
        drop(rt::spawn_blocking(move || transport.warm_up()));
    }

    /// Perform an HTTP request. Resolves at the final status and headers;
    /// the body streams through [`Response::body`].
    ///
    /// # Errors
    /// Invalid request (before any I/O), transport failure, or no progress.
    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let inner = &*self.inner;
        let prepared = self.prepare(req)?;
        let learns = inner.alt_svc.learns();
        let request_url = learns.then(|| prepared.url.clone());
        let attempt = (learns && prepared.h3).then(AltSvcCache::attempt);
        let (tx, mut body) = BodyStream::channel(&prepared.method);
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

    /// URL validation, the `User-Agent`, the HTTP/3 decision.
    fn prepare(&self, req: Request) -> Result<Prepared, NetError> {
        let inner = &*self.inner;
        let Request {
            method,
            url,
            mut headers,
            body,
        } = req;
        let url = url::checked(&url)?;
        if let Some(ua) = &inner.user_agent
            && !headers.contains_key(header::USER_AGENT)
        {
            headers.append(header::USER_AGENT, ua.clone());
        }
        let body =
            body.filter(|b| !b.is_empty() && method != Method::GET && method != Method::HEAD);
        let h3 = inner.alt_svc.knows_h3(&url);
        Ok(Prepared {
            decompress: !headers.contains_key(header::ACCEPT_ENCODING),
            method,
            url,
            headers,
            body,
            idle: inner.idle,
            h3,
        })
    }
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<Client>();
    send_sync::<Response>();
    send_sync::<BodyStream>();
    send_sync::<NetError>();
};

#[cfg(test)]
fn _assert_send_futures(client: &Client, req: Request) {
    fn send<T: Send>(_: &T) {}
    send(&client.send(req));
}

#[cfg(test)]
pub(crate) mod fake;

#[cfg(test)]
mod tests {
    use super::*;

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
        let resp = rt::run(client.send(Request::get("https://h3.example/"))).unwrap();
        assert_eq!(&*rt::run(resp.text()).unwrap(), "hi");
        assert!(!server.join().unwrap().h3, "nothing known yet");
        let next = client
            .prepare(Request::get("https://h3.example/x"))
            .unwrap();
        assert!(next.h3, "learned from Alt-Svc");
    }

    #[test]
    fn a_request_is_prepared() {
        let client = Client::builder()
            .user_agent("ua/1")
            .idle_timeout(Duration::from_secs(5))
            .transport(fake::Fake::new())
            .build()
            .unwrap();
        let req = Request::get("https://api.example/items#frag")
            .header("accept-encoding", "identity")
            .unwrap()
            .body(&b"ignored for GET"[..]);
        let p = client.prepare(req).unwrap();
        assert_eq!(p.url, "https://api.example/items");
        assert_eq!(p.idle, Some(Duration::from_secs(5)));
        assert!(p.body.is_none());
        assert!(!p.decompress, "the caller chose an encoding");
        assert_eq!(p.headers.get("user-agent").unwrap(), "ua/1");
        assert!(client.prepare(Request::get("ftp://x/")).is_err());
        let mine = Request::get("https://h/").header("user-agent", "mine");
        let p = client.prepare(mine.unwrap()).unwrap();
        assert!(p.headers.get_all("user-agent").eq(["mine"]));
        let bad = Client::builder().user_agent("a\nb");
        assert!(matches!(bad.build(), Err(NetError::Invalid(_))));
    }
}
