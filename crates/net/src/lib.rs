//! OS-native HTTP / WebSocket client.
//!
//! The default backends use `NSURLSession`, WinHTTP, dynamically loaded
//! libcurl, or Android `HttpEngine`. On Windows, `winsock-transport` uses
//! Winsock and `SChannel` for HTTP/1.1, HTTP/2 and `WebSockets`, and its own
//! QUIC for HTTP/3; WinHTTP then only resolves system proxies.
//!
//! Futures and streams work with any executor. Deadlines use `rt` timers.
//! Backends map the shared [`Timeouts`], [`Redirects`] and [`HttpVersionPref`]
//! policies onto their native APIs. Options with no portable counterpart
//! are set through `ClientOptionsExt` in `windows`, `apple` or `android`
//! (`use net::windows::ClientOptionsExt as _`), so the crate root is the
//! same on every target. A consumer's wire format (JSON, …) plugs in through [`Encode`] /
//! [`Decode`]; this crate has no serialization dependency. Read
//! SSE with [`Response::events`].
//!
//! [`Client`] is `Clone + Send + Sync`; `send` / `connect_ws` futures are
//! `Send`. Dropping a `send` future, a [`Response`] or its [`BodyStream`]
//! before the end cancels the OS transfer.

#![forbid(unsafe_op_in_unsafe_fn)]

mod altsvc;
mod codec;
mod error;
mod frames;
#[cfg(any(not(target_os = "android"), test))]
mod network;
mod options;
mod platform;
mod policy;
mod reactor;
mod request;
mod response;
mod sse;
mod util;
mod ws;

pub use codec::{Decode, Encode, Text};
pub use error::{IoError, NetError, TimeoutPhase};
pub use frames::{DEFAULT_MAX_LINE_BYTES, FrameDecoder, Frames, LineDecoder};
pub use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version};
pub use options::{
    ClientOptions, ConstrainedNetworks, CookiePolicy, HttpVersionPref, RequestOptions,
};
pub use policy::{CustomProxy, ProxyOptions, ProxyScheme, ProxyUrl, Redirects, Timeouts};
pub use reactor::BodyStream;
pub use request::Request;
pub use response::Response;
pub use sse::{DEFAULT_MAX_EVENT_BYTES, SseDecoder, SseEvent, SseStream, parse_sse_bytes};
pub use ws::{WsConnection, WsMessage};

/// Android-only API: supplying the Java VM and app `Context`, and the
/// options with no portable counterpart.
#[cfg(target_os = "android")]
pub mod android {
    pub use crate::options::android::ClientOptionsExt;
    pub use crate::platform::android::{clear_runtime, register_runtime};
}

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

use std::future::poll_fn;
use std::sync::Arc;
use std::time::Instant;

use http::Uri;

use crate::altsvc::AltSvcCache;
use crate::platform::{PlatformClient, Prepared};

/// `User-Agent` sent when [`ClientOptions::user_agent`] is unset.
pub(crate) const DEFAULT_USER_AGENT: &str = concat!("net/", env!("CARGO_PKG_VERSION"));

/// Cross-platform HTTP / WebSocket client.
///
/// Cheap to [`Clone`] (one `Arc`). Concurrent `send` calls share one OS
/// session (`NSURLSession` / WinHTTP / curl multi / `HttpEngine`) — connection
/// reuse and HTTP/2–3 multiplexing are handled by the stack (with
/// `winsock-transport`, by this crate's own connection pool).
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

/// What a request is prepared for.
#[derive(Clone, Copy)]
enum Kind {
    Http,
    WebSocket,
}

struct Inner {
    backend: PlatformClient,
    options: Arc<ClientOptions>,
    /// Validated `User-Agent` + default headers.
    defaults: HeaderMap,
    alt_svc: AltSvcCache,
}

impl Client {
    /// Client with default options.
    ///
    /// # Errors
    /// The OS backend is unavailable (e.g. no libcurl).
    pub fn new() -> Result<Self, NetError> {
        Self::with_options(ClientOptions::default())
    }

    /// Options builder; finish with [`ClientOptions::build`]. Stored
    /// [`ClientOptions`] build the same way.
    #[inline]
    pub fn builder() -> ClientOptions {
        ClientOptions::default()
    }

    /// Validate `options` (headers, base URL) and create the client.
    fn with_options(mut options: ClientOptions) -> Result<Self, NetError> {
        let defaults = default_headers(&options)?;
        // Only the validated map is used from here on.
        options.default_headers = options::DefaultHeaders::default();
        if let Some(base) = &options.base_url {
            check_base_url(base)?;
        }
        let options = Arc::new(options);
        Ok(Self {
            inner: Arc::new(Inner {
                backend: PlatformClient::new(Arc::clone(&options))?,
                alt_svc: AltSvcCache::new(&options),
                options,
                defaults,
            }),
        })
    }

    /// Perform an HTTP request; the body streams via [`Response::body`].
    ///
    /// Resolves once the final status + headers arrive. Dropping the future
    /// (or the returned [`Response`] / [`BodyStream`]) cancels the transfer.
    ///
    /// # Errors
    /// Invalid request, transport failure, or a deadline (see [`NetError`]).
    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let inner = &*self.inner;
        let prepared = self.prepare(req, Kind::Http)?;
        // `Uri` clones share its buffer; Alt-Svc is learned against the
        // origin that actually answered (after redirects).
        let request_uri = altsvc::LEARNS.then(|| prepared.uri.clone());
        // An HTTP/3 attempt, and the network it starts on.
        #[cfg(not(target_os = "android"))]
        let h3_attempt = (altsvc::LEARNS && prepared.h3).then(altsvc::Attempt::start);
        let (tx, mut body) = BodyStream::pair_for(&prepared.method);
        if let Some(at) = prepared
            .timeouts
            .total
            .and_then(|t| Instant::now().checked_add(t))
        {
            body.set_deadline(at);
        }
        inner.backend.start(prepared, tx)?;
        let head = poll_fn(|cx| body.poll_head(cx)).await?;
        if let Some(uri) = request_uri {
            let answered = body.take_url();
            // The version is the last hop's: it tells how the attempt to
            // this origin ended only when no redirect was followed.
            #[cfg(not(target_os = "android"))]
            if let (Some(started), None, Some(version)) = (h3_attempt, &answered, head.version) {
                #[cfg(target_os = "linux")]
                let dialed = body.connection() == reactor::Connection::Dialed;
                #[cfg(not(target_os = "linux"))]
                let dialed = true;
                if version == http::Version::HTTP_3 {
                    inner.alt_svc.h3_worked(&uri, started);
                } else if dialed {
                    inner.alt_svc.h3_failed(&uri, started);
                }
            }
            inner
                .alt_svc
                .observe(answered.as_ref().unwrap_or(&uri), &head.headers);
        }
        Ok(Response {
            status: head.status,
            headers: head.headers,
            body,
        })
    }

    /// Open a WebSocket (`ws://`, `wss://`; `http(s)://` is mapped). The
    /// total timeout bounds the handshake.
    ///
    /// # Errors
    /// Invalid URL, handshake failure, timeout, or no OS WebSocket (Android).
    pub async fn connect_ws(&self, req: Request) -> Result<WsConnection, NetError> {
        let prepared = self.prepare(req, Kind::WebSocket)?;
        let total = prepared.timeouts.total;
        let connect = self.inner.backend.connect_ws(prepared);
        let socket = rt::timeout(total, connect)
            .await
            .map_err(|_| NetError::timeout(TimeoutPhase::Total))??;
        Ok(WsConnection::new(socket))
    }

    /// Shared request preparation: URL resolution + validation, defaults,
    /// effective policies, Alt-Svc lookup.
    fn prepare(&self, req: Request, kind: Kind) -> Result<Prepared, NetError> {
        let inner = &*self.inner;
        let opts = &*inner.options;
        let Request {
            method,
            mut url,
            mut headers,
            body,
            options: req_opts,
            ..
        } = req;
        if let Some(base) = &opts.base_url
            && !has_scheme(&url)
        {
            let path = url;
            url = String::with_capacity(base.len() + path.len() + 1);
            url.push_str(base.trim_end_matches('/'));
            if !path.starts_with('/') {
                url.push('/');
            }
            url.push_str(&path);
        }
        if let Some(i) = url.find('#') {
            url.truncate(i); // fragments never go on the wire
        }
        let url = normalize_scheme(url, kind)?;
        let uri: Uri = url
            .parse()
            .map_err(|e| NetError::Invalid(format!("url {url:?}: {e}")))?;
        for name in inner.defaults.keys() {
            if !headers.contains_key(name) {
                for v in inner.defaults.get_all(name) {
                    headers
                        .try_append(name.clone(), v.clone())
                        .map_err(|_| NetError::Invalid("too many request headers".into()))?;
                }
            }
        }
        let body =
            body.filter(|b| !b.is_empty() && method != Method::GET && method != Method::HEAD);
        #[cfg(not(target_os = "android"))]
        let h3 = match opts.http_version {
            HttpVersionPref::Http3 => !inner.alt_svc.h3_penalized(&uri),
            HttpVersionPref::Auto => inner.alt_svc.knows_h3(&uri),
            _ => false,
        };
        Ok(Prepared {
            #[cfg(not(any(target_vendor = "apple", target_os = "android")))]
            decompress: opts.decompress && !headers.contains_key(http::header::ACCEPT_ENCODING),
            method,
            url,
            uri,
            headers,
            body,
            redirects: req_opts.redirects.unwrap_or(opts.redirects),
            timeouts: req_opts.timeouts.or(opts.timeouts).into(),
            use_cookies: opts.use_cookies && req_opts.cookies == options::CookiePolicy::Inherit,
            #[cfg(not(target_os = "android"))]
            h3,
        })
    }
}

/// HTTP requests need `http(s)`; WebSocket requests get `ws(s)` (`http(s)` mapped).
fn normalize_scheme(url: String, kind: Kind) -> Result<String, NetError> {
    let (scheme, rest) = url.split_once("://").unwrap_or_default();
    let http = scheme.eq_ignore_ascii_case("http");
    let https = scheme.eq_ignore_ascii_case("https");
    let want = match kind {
        Kind::Http if http || https => return Ok(url),
        Kind::WebSocket if http => return Ok(format!("ws://{rest}")),
        Kind::WebSocket if https => return Ok(format!("wss://{rest}")),
        Kind::WebSocket
            if scheme.eq_ignore_ascii_case("ws") || scheme.eq_ignore_ascii_case("wss") =>
        {
            return Ok(url);
        }
        Kind::Http => "http(s)://",
        Kind::WebSocket => "ws(s):// or http(s)://",
    };
    Err(NetError::Invalid(format!("url {url:?} must be {want}")))
}

/// `scheme://…` per RFC 3986 (`ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`).
/// A base URL is a path prefix ([`ClientOptions::base_url`]): an absolute
/// `http(s)` / `ws(s)` URL with a host, and no query or fragment the
/// appended path would land in (or be cut off with).
fn check_base_url(base: &str) -> Result<(), NetError> {
    let uri = base
        .parse::<Uri>()
        .ok()
        .filter(|_| !base.contains(['?', '#']));
    let scheme = uri.as_ref().and_then(Uri::scheme_str).unwrap_or_default();
    let host = uri.as_ref().and_then(Uri::host).unwrap_or_default();
    if !host.is_empty()
        && ["http", "https", "ws", "wss"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
    {
        return Ok(());
    }
    Err(NetError::Invalid(format!(
        "base_url {base:?} must be an absolute http(s) / ws(s) URL with no query or fragment"
    )))
}

pub(crate) fn has_scheme(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let mut bytes = scheme.bytes();
    rest.starts_with("//")
        && bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<Client>();
    send_sync::<Response>();
    send_sync::<BodyStream>();
    send_sync::<WsConnection>();
    send_sync::<NetError>();
};

#[cfg(test)]
fn _assert_send_futures(client: &Client, req: Request) {
    fn send<T: Send>(_: &T) {}
    send(&client.send(req.clone()));
    send(&client.connect_ws(req));
}

fn default_headers(options: &ClientOptions) -> Result<HeaderMap, NetError> {
    let mut map = HeaderMap::new();
    let ua = options.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
    let v =
        HeaderValue::try_from(ua).map_err(|_| NetError::Invalid(format!("user agent {ua:?}")))?;
    map.insert(http::header::USER_AGENT, v);
    for (name, value) in &options.default_headers.0 {
        let n = HeaderName::try_from(name.as_str())
            .map_err(|_| NetError::Invalid(format!("default header name {name:?}")))?;
        let mut v = HeaderValue::try_from(value.as_str())
            .map_err(|_| NetError::Invalid(format!("default header value for {name:?}")))?;
        // As `Request::header`: `Debug` hides it, redirects keep it home.
        v.set_sensitive(policy::CREDENTIAL_HEADERS.contains(&n));
        map.try_append(n, v)
            .map_err(|_| NetError::Invalid("too many default headers".into()))?;
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_detection() {
        assert!(has_scheme("https://a/b"));
        assert!(has_scheme("wss://a"));
        assert!(has_scheme("svn+ssh://a"));
        assert!(!has_scheme("/path"));
        assert!(!has_scheme("localhost:8080/x"));
        assert!(!has_scheme("a/b?u=http://x"));
        assert!(!has_scheme("://x"));
    }

    #[test]
    fn scheme_normalization() {
        let n =
            |u: &str, ws| normalize_scheme(u.into(), if ws { Kind::WebSocket } else { Kind::Http });
        assert_eq!(n("https://a/b", true).unwrap(), "wss://a/b");
        assert_eq!(n("HTTP://a", true).unwrap(), "ws://a");
        assert_eq!(n("ws://a", true).unwrap(), "ws://a");
        assert!(n("ftp://a", true).is_err());
        assert!(n("ws://a", false).is_err());
        assert_eq!(n("https://a", false).unwrap(), "https://a");
    }

    /// Default credentials never reach a log line: not through the
    /// options, nor through the validated map a request inherits.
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
        assert!(map.get(http::header::AUTHORIZATION).unwrap().is_sensitive());
        assert!(!map.get("x-keep").unwrap().is_sensitive());
    }

    #[test]
    fn default_headers_validated() {
        let ok = ClientOptions::default()
            .user_agent("ua/1")
            .default_header("x-a", "1")
            .default_header("x-a", "2");
        let map = default_headers(&ok).unwrap();
        assert_eq!(map.get_all("x-a").iter().count(), 2);
        assert_eq!(map.get(http::header::USER_AGENT).unwrap(), "ua/1");
        let map = default_headers(&ClientOptions::default()).unwrap();
        assert_eq!(
            map.get(http::header::USER_AGENT).unwrap(),
            DEFAULT_USER_AGENT
        );

        let bad = ClientOptions::default().default_header("bad name", "1");
        assert!(matches!(default_headers(&bad), Err(NetError::Invalid(_))));
        let bad = ClientOptions::default().user_agent("a\nb");
        assert!(matches!(default_headers(&bad), Err(NetError::Invalid(_))));
    }

    #[test]
    fn prepare_resolves_policies() {
        let client = Client::builder()
            .base_url("https://api.example/v1/")
            .timeout(std::time::Duration::from_secs(5))
            .use_cookies(false)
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
        #[cfg(not(any(target_vendor = "apple", target_os = "android")))]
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
    }
}
