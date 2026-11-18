//! Windows backend. Without the `winsock-transport` cargo feature it is
//! `WinHTTP`: one lazily opened async session per client; every request and
//! WebSocket is driven by `WinHTTP`'s own callbacks (no threads). With the
//! feature, [`native`] (HTTP/1.1, HTTP/2, WebSocket over Winsock) is the
//! stack, and hands `WinHTTP` only what it does not serve (HTTP/3, explicit
//! or resolved system proxies, `Negotiate` / `NTLM`).
//!
//! - [`transfer`] — request / response / streamed body with backpressure + cancel.
//! - [`ws`] — async WebSocket on the same session.
//! - [`ffi`] — handles, close gate, contexts, option setters, headers, errors.
//! - [`proxy`] — opt-in per-origin system-proxy cache.
//!
//! Policy mapping (see `platform/mod.rs`): connect / idle timeouts →
//! `WinHttpSetTimeouts` (idle `None` = infinite, so quiet streams survive);
//! redirects → `MAX_HTTP_AUTOMATIC_REDIRECTS` / `REDIRECT_POLICY` (`WinHTTP`
//! rewrites methods like browsers, but forwards credentials cross-origin, so
//! the `REDIRECT` callback strips them); decompression →
//! `WINHTTP_OPTION_DECOMPRESSION` (`WinHTTP` drops `Content-Encoding` /
//! `Content-Length` itself); HTTP/2 per session, HTTP/3 per request only
//! for `Prepared::h3` origins — the QUIC flag on a host without HTTP/3
//! costs ~10 s per request on build 26340 even with a short handshake timeout.

mod ffi;
#[cfg(feature = "winsock-transport")]
mod native;
mod proxy;
mod transfer;
mod ws;

use std::ptr;
use std::sync::{Arc, OnceLock};

use http::Uri;
use windows_sys::Win32::Networking::WinHttp as wh;

use self::ffi::{Handle, Hinternet};
use self::proxy::{Hop, ProxyCache, Route};
use super::Prepared;
use crate::error::NetError;
use crate::options::{Autologon, ClientOptions, HttpVersionPref, NetworkAccess, ProxyResolution};
use crate::policy::{CREDENTIAL_HEADERS, ProxyOptions};
use crate::reactor::ChunkSender;

use self::ws::PlatformWebSocket as WinHttpWebSocket;

/// A WebSocket on `WinHTTP` or on the native transport.
#[derive(Debug)]
pub(crate) enum PlatformWebSocket {
    WinHttp(WinHttpWebSocket),
    #[cfg(feature = "winsock-transport")]
    Native(Box<native::NativeWebSocket>),
}

impl PlatformWebSocket {
    pub(crate) async fn send(&self, msg: crate::ws::WsMessage) -> Result<(), NetError> {
        match self {
            Self::WinHttp(w) => w.send(msg).await,
            #[cfg(feature = "winsock-transport")]
            Self::Native(n) => n.send(msg).await,
        }
    }

    pub(crate) async fn recv(&self) -> Result<crate::ws::WsMessage, NetError> {
        match self {
            Self::WinHttp(w) => w.recv().await,
            #[cfg(feature = "winsock-transport")]
            Self::Native(n) => n.recv().await,
        }
    }

    pub(crate) async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        match self {
            Self::WinHttp(w) => w.close(code, reason).await,
            #[cfg(feature = "winsock-transport")]
            Self::Native(n) => n.close(code, reason).await,
        }
    }
    /// Receive tasks parked on the socket (tests).
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        match self {
            Self::WinHttp(w) => w.waiting(),
            #[cfg(feature = "winsock-transport")]
            Self::Native(n) => n.waiting(),
        }
    }
}

/// `WinHTTP` decodes only when we enable `WINHTTP_OPTION_DECOMPRESSION`.
pub(crate) const ALWAYS_DECODES: bool = false;

/// The `WinHTTP` session handle. Each transfer holds an `Arc`, so the session
/// outlives every request even if the client is dropped mid-transfer.
#[derive(Debug)]
pub(super) struct Session {
    handle: Handle,
    /// Routes for a no-proxy session under [`ProxyResolution::PerOrigin`].
    proxies: Option<ProxyCache>,
}

/// Windows client: `WinHTTP`, under the native stack when the build
/// selects it (see the module docs).
#[derive(Debug)]
pub(crate) struct PlatformClient {
    winhttp: Arc<WinHttp>,
    #[cfg(feature = "winsock-transport")]
    native: native::Native,
}

/// `WinHTTP` client: options + the lazily opened session.
#[derive(Debug)]
pub(super) struct WinHttp {
    /// `WinHttpOpen` deferred until the first `start` / `connect_ws`.
    session: OnceLock<Result<Arc<Session>, NetError>>,
    options: Arc<ClientOptions>,
}

impl PlatformClient {
    /// Cheap: the OS session opens on first use.
    #[expect(clippy::unnecessary_wraps, reason = "uniform backend constructor")]
    pub(crate) fn new(options: Arc<ClientOptions>) -> Result<Self, NetError> {
        let winhttp = Arc::new(WinHttp {
            session: OnceLock::new(),
            options,
        });
        Ok(Self {
            #[cfg(feature = "winsock-transport")]
            native: native::Native::new(Arc::clone(&winhttp.options), Arc::clone(&winhttp)),
            winhttp,
        })
    }

    #[cfg(test)]
    fn session(&self) -> Result<&Arc<Session>, NetError> {
        self.winhttp.session()
    }

    /// Start a request (head and body arrive through `body`).
    pub(crate) fn start(&self, req: Prepared, body: ChunkSender) -> Result<(), NetError> {
        check_network(self.winhttp.options.network_access())?;
        #[cfg(feature = "winsock-transport")]
        let stack = &self.native;
        #[cfg(not(feature = "winsock-transport"))]
        let stack = &*self.winhttp;
        stack.start(req, body)
    }

    /// WebSocket upgrade (on `WinHTTP`: the first usable hop, no failover).
    pub(crate) async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError> {
        check_network(self.winhttp.options.network_access())?;
        #[cfg(feature = "winsock-transport")]
        let stack = &self.native;
        #[cfg(not(feature = "winsock-transport"))]
        let stack = &*self.winhttp;
        stack.connect_ws(req).await
    }
}

impl WinHttp {
    fn session(&self) -> Result<&Arc<Session>, NetError> {
        self.session
            .get_or_init(|| open_session(&self.options).map(Arc::new))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Hand the request to `WinHTTP`; head and body arrive through `body`.
    fn start(&self, req: Prepared, body: ChunkSender) -> Result<(), NetError> {
        let session = self.session()?;
        let Some(proxies) = &session.proxies else {
            return transfer::start(session, &self.options, req, body, None);
        };
        let origin = Origin::require(&req)?;
        let (s, options) = (Arc::clone(session), Arc::clone(&self.options));
        proxies.route(session, &origin, move |route| {
            transfer::start_via(&s, &options, req, &body, route, 0);
        });
        Ok(())
    }

    async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError> {
        let session = self.session()?;
        let route = match &session.proxies {
            Some(proxies) => {
                let (tx, rx) = rt::sync::oneshot::channel();
                proxies.route(session, &Origin::require(&req)?, move |r| {
                    let _ = tx.complete(r);
                });
                Some(rx.await.map_err(|_| NetError::Cancelled)?)
            }
            None => None,
        };
        let hop = route.as_ref().and_then(|r| {
            let proxies = session.proxies.as_ref()?;
            Some(r.hop(proxies.pick(r, 0)?))
        });
        ws::connect(session, &self.options, req, hop)
            .await
            .map(PlatformWebSocket::WinHttp)
    }
}

/// Data-cost policy: fail fast when the preferred interface is one `access`
/// denies. Free while nothing is denied; otherwise one connectivity-hint
/// query (no polling, no notification registration). Unknown = allowed.
fn check_network(access: NetworkAccess) -> Result<(), NetError> {
    if access.all() {
        return Ok(());
    }
    match ffi::connectivity_hint().and_then(|hint| denied(access, hint)) {
        Some(why) => Err(NetError::Connect(why.into())),
        None => Ok(()),
    }
}

/// Why `access` rules out the network `hint` describes.
fn denied(access: NetworkAccess, hint: ffi::ConnectivityHint) -> Option<&'static str> {
    let constrained = hint.approaching_data_limit != 0 || hint.over_data_limit != 0;
    // NetworkConnectivityCostHintFixed / Variable = metered.
    let expensive = matches!(hint.cost, 2 | 3) || hint.roaming != 0;
    if !access.constrained && constrained {
        Some("network is near its data limit (allows_constrained = false)")
    } else if !access.expensive && expensive {
        Some("network is metered or roaming (allows_expensive = false)")
    } else {
        None
    }
}

/// System proxies resolved once per origin: [`ProxyResolution::PerOrigin`],
/// and by design with the `winsock-transport` stack, which picks itself or
/// `WinHTTP` per origin from that route (documented on [`ProxyResolution`]).
fn per_origin_proxy(options: &ClientOptions) -> bool {
    cfg!(feature = "winsock-transport") || options.proxy_resolution == ProxyResolution::PerOrigin
}

/// QUIC handshake budget whenever HTTP/3 is attempted (`Http3` for every
/// origin, `Auto` for known-h3 ones): a UDP-hostile path falls back to TCP
/// after this instead of WinHTTP's much longer default.
const H3_HANDSHAKE_TIMEOUT_MS: u32 = 2_000;

fn open_session(options: &ClientOptions) -> Result<Session, NetError> {
    let (access, proxy, bypass) = match &options.proxy {
        ProxyOptions::Custom(c) => {
            if c.http.iter().chain(&c.https).any(|p| p.tls) {
                // WinHTTP speaks plaintext HTTP to a named proxy.
                return Err(NetError::Unsupported("https:// proxies on WinHTTP"));
            }
            let list = match (&c.http, &c.https) {
                (Some(h), Some(s)) if h != s => format!("http={h};https={s}"),
                (Some(p), _) | (None, Some(p)) => p.to_string(),
                (None, None) => {
                    return Err(NetError::Invalid("custom proxy needs http or https".into()));
                }
            };
            let bypass = (!c.bypass.is_empty()).then(|| ffi::wide(&c.bypass.join(";")));
            (
                wh::WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                Some(ffi::wide(&list)),
                bypass,
            )
        }
        ProxyOptions::None => (wh::WINHTTP_ACCESS_TYPE_NO_PROXY, None, None),
        _ if per_origin_proxy(options) => (wh::WINHTTP_ACCESS_TYPE_NO_PROXY, None, None),
        _ => (wh::WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None),
    };
    let proxies = (matches!(options.proxy, ProxyOptions::System) && per_origin_proxy(options))
        .then(ProxyCache::default);
    let ptr_of = |w: &Option<Vec<u16>>| w.as_ref().map_or(ptr::null(), Vec::as_ptr);
    // No agent string: every request carries the core's `User-Agent` header.
    // SAFETY: NUL-terminated strings (or null) that outlive the call.
    let raw = unsafe {
        wh::WinHttpOpen(
            ptr::null(),
            access,
            ptr_of(&proxy),
            ptr_of(&bypass),
            wh::WINHTTP_FLAG_ASYNC,
        )
    };
    let session = Session {
        handle: Handle::new(raw, "WinHttpOpen")?,
        proxies,
    };
    let h = session.handle.raw();

    let protocols = match options.http_version {
        HttpVersionPref::Http1 => 0,
        HttpVersionPref::Http3 => wh::WINHTTP_PROTOCOL_FLAG_HTTP2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3,
        _ => wh::WINHTTP_PROTOCOL_FLAG_HTTP2,
    };
    if protocols != 0 {
        // Session-wide, so it also covers `Auto` requests promoted to h3
        // one by one (`Prepared::h3`); only QUIC attempts read it.
        ffi::tune(
            h,
            wh::WINHTTP_OPTION_HTTP3_HANDSHAKE_TIMEOUT,
            H3_HANDSHAKE_TIMEOUT_MS,
        );
    }
    enable_protocols(h, protocols);

    let autologon = match options.autologon {
        Autologon::Never => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
        Autologon::Always => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_LOW,
        _ => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_MEDIUM,
    };
    ffi::tune(h, wh::WINHTTP_OPTION_AUTOLOGON_POLICY, autologon);
    if let Some(n) = options.max_connections_per_host {
        let n = u32::try_from(n.get()).unwrap_or(u32::MAX);
        ffi::tune(h, wh::WINHTTP_OPTION_MAX_CONNS_PER_SERVER, n);
        ffi::tune(h, wh::WINHTTP_OPTION_MAX_CONNS_PER_1_0_SERVER, n);
    }
    // Latency knobs; each is ignored (ERROR_WINHTTP_INVALID_OPTION) on builds
    // that predate it. BOOL-typed options take a 4-byte TRUE.
    ffi::tune(h, wh::WINHTTP_OPTION_IPV6_FAST_FALLBACK, 1u32);
    ffi::tune(h, wh::WINHTTP_OPTION_TCP_FAST_OPEN, 1u32);
    ffi::tune(h, wh::WINHTTP_OPTION_TLS_FALSE_START, 1u32);
    // Deferrable traffic yields to everything else on the link (the socket
    // `VeryLow` priority hint, i.e. LEDBAT-style background transport).
    if options.network_qos == qos::Qos::Background {
        ffi::tune(
            h,
            wh::WINHTTP_OPTION_TCP_PRIORITY_HINT,
            SOCKET_PRIORITY_HINT_VERY_LOW,
        );
    }
    // Our callbacks only flip atomics, take uncontended locks, issue async
    // WinHTTP calls (a resolved proxy route starts its waiting requests) and
    // wake wakers: let WinHTTP run them inline on its I/O threads. That
    // assumes wakers do not block — true for `rt` (a `SubmitThreadpoolWork`)
    // and the common executors; a panicking one is contained at the
    // callback boundary. Measured (paired bench, 10 rounds): dropping the
    // option bought nothing on bulk / SSE rows.
    ffi::tune(h, wh::WINHTTP_OPTION_ASSURED_NON_BLOCKING_CALLBACKS, 1u32);
    Ok(session)
}

/// `SocketPriorityHintVeryLow` (ws2def.h), the value WinHTTP passes to `SIO_PRIORITY_HINT`.
const SOCKET_PRIORITY_HINT_VERY_LOW: u32 = 0;

/// `ENABLE_HTTP_PROTOCOL` (session or request). Builds without HTTP/3 reject
/// the whole mask: retry with HTTP/2 alone.
fn enable_protocols(h: Hinternet, protocols: u32) {
    if protocols != 0
        && ffi::set_option(h, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, &protocols).is_err()
        && protocols & wh::WINHTTP_PROTOCOL_FLAG_HTTP3 != 0
    {
        ffi::tune(
            h,
            wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
            wh::WINHTTP_PROTOCOL_FLAG_HTTP2,
        );
    }
}

/// Security flags for `insecure_skip_verify`.
const INSECURE_FLAGS: u32 = wh::SECURITY_FLAG_IGNORE_UNKNOWN_CA
    | wh::SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
    | wh::SECURITY_FLAG_IGNORE_CERT_CN_INVALID
    | wh::SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;

/// Who follows a request's redirects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirectMode {
    /// `WinHTTP` (the `REDIRECT` callback reports each hop).
    Native,
    /// The caller: every 3xx is returned (e.g. to pick the next origin's
    /// proxy route first).
    Manual,
}

/// An opened, fully configured request (callback and context not yet set).
struct Opened {
    /// Connect handle — must outlive `request`.
    connect: Handle,
    request: Handle,
    /// Origin of the request when credential headers must be stripped on a
    /// cross-origin redirect.
    strip_origin: Option<Origin>,
    /// `WinHTTP` follows redirects itself (the `REDIRECT` callback then
    /// reports each next URL).
    native_follow: bool,
}

impl Opened {
    /// Status callback flags: `base`, plus `REDIRECT` when credentials may
    /// need stripping.
    fn callback_flags(&self, base: u32) -> u32 {
        if self.strip_origin.is_some() {
            base | wh::WINHTTP_CALLBACK_FLAG_REDIRECT
        } else {
            base
        }
    }
}

/// Open + configure a request on a fresh connect handle (`WinHttpConnect`
/// does no I/O; `WinHTTP` pools and reuses connections per session, so
/// back-to-back requests to one origin skip TCP + TLS).
fn open_request(
    session: &Session,
    req: &Prepared,
    options: &ClientOptions,
    hop: Option<&Hop>,
    redirects: RedirectMode,
) -> Result<Opened, NetError> {
    let origin = Origin::require(req)?;
    let path = req
        .uri
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    // Host + NUL + path + NUL in one buffer.
    let mut target: Vec<u16> = Vec::with_capacity(origin.host.len() + path.len() + 2);
    target.extend(origin.host.encode_utf16());
    target.push(0);
    let path_at = target.len();
    target.extend(path.encode_utf16());
    target.push(0);

    // SAFETY: valid session handle; NUL-terminated host.
    let connect = Handle::new(
        unsafe { wh::WinHttpConnect(session.handle.raw(), target.as_ptr(), origin.port, 0) },
        "WinHttpConnect",
    )?;
    let method = ffi::method_wide(&req.method);
    // SAFETY: valid connect handle; NUL-terminated strings.
    let request = Handle::new(
        unsafe {
            wh::WinHttpOpenRequest(
                connect.raw(),
                method.as_ptr(),
                target[path_at..].as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                if origin.secure {
                    wh::WINHTTP_FLAG_SECURE
                } else {
                    0
                },
            )
        },
        "WinHttpOpenRequest",
    )?;
    configure(request.raw(), req, options, redirects)?;
    if let Some(Hop::Proxy(server)) = hop {
        ffi::set_proxy(request.raw(), server)?;
    }
    let credentials = CREDENTIAL_HEADERS
        .iter()
        .any(|n| req.headers.contains_key(n));
    let native_follow = redirects == RedirectMode::Native && req.redirects.follows();
    Ok(Opened {
        connect,
        request,
        strip_origin: (credentials && native_follow).then_some(origin),
        native_follow,
    })
}

/// Per-request policy mapping (before the callback / context exist).
fn configure(
    h: Hinternet,
    req: &Prepared,
    options: &ClientOptions,
    redirects: RedirectMode,
) -> Result<(), NetError> {
    use wh::{
        WINHTTP_OPTION_REDIRECT_POLICY as REDIRECT_POLICY, WINHTTP_PROTOCOL_FLAG_HTTP2 as H2,
    };
    if req.h3 {
        enable_protocols(h, H2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3);
    }
    if req.decompress {
        let all = wh::WINHTTP_DECOMPRESSION_FLAG_GZIP | wh::WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
        ffi::require(h, wh::WINHTTP_OPTION_DECOMPRESSION, all)?;
    }
    if redirects == RedirectMode::Native && req.redirects.follows() {
        // Like curl / NSURLSession: https → http hops are followed too.
        ffi::require(
            h,
            REDIRECT_POLICY,
            wh::WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
        )?;
        let max = u32::from(req.redirects.max);
        ffi::require(h, wh::WINHTTP_OPTION_MAX_HTTP_AUTOMATIC_REDIRECTS, max)?;
    } else {
        // `max = 0` would fail with REDIRECT_FAILED; NEVER returns the 3xx.
        ffi::require(h, REDIRECT_POLICY, wh::WINHTTP_OPTION_REDIRECT_POLICY_NEVER)?;
    }
    if !req.use_cookies {
        ffi::require(
            h,
            wh::WINHTTP_OPTION_DISABLE_FEATURE,
            wh::WINHTTP_DISABLE_COOKIES,
        )?;
    }
    if options.insecure_skip_verify {
        ffi::require(h, wh::WINHTTP_OPTION_SECURITY_FLAGS, INSECURE_FLAGS)?;
    }
    ffi::set_timeouts(h, req.timeouts.connect, req.timeouts.idle)?;
    ffi::add_request_headers(h, &req.headers)
}

/// `(secure, host, port)` of a URL, `ws(s)` folded onto `http(s)`, host
/// lowercase without IPv6 brackets.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Origin {
    secure: bool,
    host: String,
    port: u16,
}

impl Origin {
    /// The scheme's default port (443 / 80).
    #[cfg(feature = "winsock-transport")]
    fn default_port(&self) -> u16 {
        if self.secure { 443 } else { 80 }
    }

    fn of(uri: &Uri) -> Option<Self> {
        let secure = matches!(
            uri.scheme_str()?.to_ascii_lowercase().as_str(),
            "https" | "wss"
        );
        let host = uri.host().filter(|h| !h.is_empty())?;
        Some(Self {
            secure,
            host: host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_ascii_lowercase(),
            port: uri.port_u16().unwrap_or(if secure { 443 } else { 80 }),
        })
    }

    /// [`Self::of`] the request URL, or [`NetError::Invalid`].
    fn require(req: &Prepared) -> Result<Self, NetError> {
        Self::of(&req.uri).ok_or_else(|| NetError::Invalid(format!("URL has no host: {}", req.url)))
    }

    /// `REDIRECT` callback: drop credential headers when the next hop
    /// (`next`, unparsable = foreign) leaves this origin. Once stripped they
    /// stay stripped, as in fetch.
    fn on_redirect(&self, gate: &ffi::Gate, next: Option<&Uri>) {
        if next.and_then(Self::of).as_ref() != Some(self) {
            gate.call(ffi::remove_credential_headers);
        }
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PlatformClient>();
    assert_send_sync::<PlatformWebSocket>();
};

/// Live [`transfer::Transfer`] / WebSocket contexts — proves contexts are reclaimed.
#[cfg(test)]
static LIVE_TRANSFERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static LIVE_WS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cost_tests {
    use super::{NetworkAccess, denied, ffi::ConnectivityHint};

    #[test]
    fn data_cost_policy() {
        let unmetered = ConnectivityHint {
            cost: 1,
            ..ConnectivityHint::default()
        };
        let metered = ConnectivityHint {
            cost: 3,
            ..unmetered
        };
        let near_limit = ConnectivityHint {
            approaching_data_limit: 1,
            ..metered
        };
        let deny_all = NetworkAccess {
            expensive: false,
            constrained: false,
        };
        let background = NetworkAccess {
            expensive: true,
            constrained: false,
        };
        assert_eq!(denied(deny_all, unmetered), None);
        assert!(denied(deny_all, metered).is_some());
        assert_eq!(
            denied(background, metered),
            None,
            "metered is not constrained"
        );
        assert!(denied(background, near_limit).is_some());
        assert_eq!(
            denied(
                NetworkAccess {
                    expensive: true,
                    constrained: true
                },
                near_limit
            ),
            None
        );
        // Resolved at run time (None before Windows 10 2004); must not crash.
        let _ = super::ffi::connectivity_hint();
    }
}
