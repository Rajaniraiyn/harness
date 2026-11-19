//! Windows backend. Without the `winsock-transport` cargo feature it is
//! `WinHTTP`: one lazily opened async session per client; every request and
//! WebSocket is driven by `WinHTTP`'s own callbacks (no threads). With the
//! feature, [`native`] (HTTP/1.1, HTTP/2, WebSocket over Winsock, proxies,
//! `Negotiate` / `NTLM`) is the stack, and hands `WinHTTP` only HTTP/3 (and
//! system proxy resolution).
//!
//! - [`transfer`] — request / response / streamed body with backpressure + cancel.
//! - [`ws`] — async WebSocket on the same session.
//! - [`ffi`] — handles, close gate, contexts, option setters, headers, errors.
//! - [`proxy`] — (`winsock-transport`) which origins the system proxy
//!   configuration sends `DIRECT`.
//!
//! Policy mapping (see `platform/mod.rs`): system proxies →
//! `WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY` (per URL, `WinHTTP`'s own PAC /
//! WPAD and failover); connect / idle timeouts → `WinHttpSetTimeouts` plus one `rt` timer per transfer, for the connect phase and receive waits (idle
//! `None` = infinite, so quiet streams survive); redirects →
//! `MAX_HTTP_AUTOMATIC_REDIRECTS` / `REDIRECT_POLICY` (`WinHTTP` rewrites
//! methods like browsers, but forwards credentials cross-origin, so the
//! `REDIRECT` callback strips them); decompression →
//! `WINHTTP_OPTION_DECOMPRESSION` (`WinHTTP` drops `Content-Encoding` /
//! `Content-Length` itself); HTTP/2 per session, HTTP/3 per request only
//! for `Prepared::h3` origins (a QUIC attempt on a host without HTTP/3 is
//! paid per request), and only where the build has it (probed once).

mod ffi;
#[cfg(feature = "winsock-transport")]
mod native;
#[cfg(feature = "winsock-transport")]
mod proxy;
mod transfer;
#[cfg(not(feature = "winsock-transport"))]
mod ws;

use std::ptr;
use std::sync::{Arc, OnceLock};

use http::Uri;
use windows_sys::Win32::Networking::WinHttp as wh;

use self::ffi::{Handle, Hinternet};
use super::Prepared;
use crate::error::NetError;
use crate::options::{Autologon, ClientOptions, HttpVersionPref, NetworkAccess};
use crate::policy::{CREDENTIAL_HEADERS, ProxyOptions};
use crate::reactor::ChunkSender;

#[cfg(not(feature = "winsock-transport"))]
use self::ws::PlatformWebSocket as WinHttpWebSocket;

/// A WebSocket on `WinHTTP` or on the native transport.
#[derive(Debug)]
pub(crate) enum PlatformWebSocket {
    #[cfg(not(feature = "winsock-transport"))]
    WinHttp(WinHttpWebSocket),
    #[cfg(feature = "winsock-transport")]
    Native(Box<native::NativeWebSocket>),
}

impl PlatformWebSocket {
    pub(crate) async fn send(&self, msg: crate::ws::WsMessage) -> Result<(), NetError> {
        match self {
            #[cfg(not(feature = "winsock-transport"))]
            Self::WinHttp(w) => w.send(msg).await,
            #[cfg(feature = "winsock-transport")]
            Self::Native(n) => n.send(msg).await,
        }
    }

    pub(crate) async fn recv(&self) -> Result<crate::ws::WsMessage, NetError> {
        match self {
            #[cfg(not(feature = "winsock-transport"))]
            Self::WinHttp(w) => w.recv().await,
            #[cfg(feature = "winsock-transport")]
            Self::Native(n) => n.recv().await,
        }
    }

    pub(crate) async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        match self {
            #[cfg(not(feature = "winsock-transport"))]
            Self::WinHttp(w) => w.close(code, reason).await,
            #[cfg(feature = "winsock-transport")]
            Self::Native(n) => n.close(code, reason).await,
        }
    }
    /// Receive tasks parked on the socket (tests).
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        match self {
            #[cfg(not(feature = "winsock-transport"))]
            Self::WinHttp(w) => w.waiting(),
            #[cfg(feature = "winsock-transport")]
            Self::Native(n) => n.waiting(),
        }
    }
}

/// `WinHTTP` decodes only when we enable `WINHTTP_OPTION_DECOMPRESSION`.
pub(crate) const ALWAYS_DECODES: bool = false;

/// Upper bound on one QUIC handshake before `WinHTTP` falls back to TCP.
/// `WinHTTP` keeps no memory of a failed one: every request that allows
/// HTTP/3 dials QUIC first and waits this long (measured 2.04 s per request
/// against a host without UDP 443, 4.09 s once, also with an HTTP/2
/// connection to it pooled). The broken-alternative penalty in `altsvc` is
/// what bounds that to once per penalty.
const QUIC_HANDSHAKE: std::time::Duration = std::time::Duration::from_secs(2);

/// Advance [`crate::network`] when the default network may have changed:
/// joining or leaving a network (Wi-Fi, dock, VPN, tether) adds or removes a
/// unicast address, and a resume from sleep may wake on another network or
/// find the old flows dropped. One registration per process, made by the
/// first state that depends on the network (an HTTP/3 penalty, a native
/// pooled connection); both callbacks fire only on events.
pub(crate) fn watch_network() {
    unsafe extern "system" fn address(
        _context: *const std::ffi::c_void,
        _row: *const std::ffi::c_void,
        kind: i32,
    ) {
        if kind == ffi::MIB_ADD_INSTANCE || kind == ffi::MIB_DELETE_INSTANCE {
            crate::network::changed();
        }
    }
    unsafe extern "system" fn power(
        _context: *const std::ffi::c_void,
        event: u32,
        _setting: *const std::ffi::c_void,
    ) -> u32 {
        if event == ffi::PBT_APMRESUMEAUTOMATIC {
            crate::network::changed();
        }
        0
    }
    static WATCH: std::sync::Once = std::sync::Once::new();
    WATCH.call_once(|| {
        ffi::notify_address_change(address);
        ffi::notify_power_event(power);
    });
}

/// The `WinHTTP` session handle. Each transfer holds an `Arc`, so the session
/// outlives every request even if the client is dropped mid-transfer.
#[derive(Debug)]
pub(super) struct Session {
    handle: Handle,
    /// This `winhttp.dll` speaks HTTP/3 (probed once at open).
    h3: bool,
    /// System-proxy answers for the native stack ([`ProxyOptions::System`]).
    #[cfg(feature = "winsock-transport")]
    proxies: Option<proxy::ProxyCache>,
}

/// Windows client: `WinHTTP`, under the native stack when the build
/// selects it (see the module docs).
#[derive(Debug)]
pub(crate) struct PlatformClient {
    #[cfg(not(feature = "winsock-transport"))]
    winhttp: WinHttp,
    #[cfg(feature = "winsock-transport")]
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
        let winhttp = WinHttp {
            session: OnceLock::new(),
            options,
        };
        #[cfg(feature = "winsock-transport")]
        let winhttp = Arc::new(winhttp);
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
        let stack = &self.winhttp;
        stack.start(req, body)
    }

    /// WebSocket upgrade.
    pub(crate) async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError> {
        check_network(self.winhttp.options.network_access())?;
        #[cfg(feature = "winsock-transport")]
        let stack = &self.native;
        #[cfg(not(feature = "winsock-transport"))]
        let stack = &self.winhttp;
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
        transfer::start(self.session()?, &self.options, req, body)
    }

    #[cfg(not(feature = "winsock-transport"))]
    async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError> {
        ws::connect(self.session()?, &self.options, req)
            .await
            .map(PlatformWebSocket::WinHttp)
    }
}

/// Data-cost policy ([`NetworkAccess::deny`]): free while nothing is
/// denied; otherwise one connectivity-hint query (no polling, no
/// notification registration).
fn check_network(access: NetworkAccess) -> Result<(), NetError> {
    if access.all() {
        return Ok(());
    }
    let unknown = NetworkAccess {
        expensive: false,
        constrained: false,
    };
    access
        .deny(ffi::connectivity_hint().map_or(unknown, cost))
        .map_or(Ok(()), |why| Err(NetError::Connect(why.into())))
}

/// Cost of the network `hint` describes.
fn cost(hint: ffi::ConnectivityHint) -> NetworkAccess {
    NetworkAccess {
        // NetworkConnectivityCostHintFixed / Variable = metered.
        expensive: matches!(hint.cost, 2 | 3) || hint.roaming != 0,
        constrained: hint.approaching_data_limit != 0 || hint.over_data_limit != 0,
    }
}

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
        _ => (wh::WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None),
    };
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
    let handle = Handle::new(raw, "WinHttpOpen")?;
    let h = handle.raw();
    let h3 = enable_protocols(h, options.http_version);
    if h3 {
        // Session-only option. A QUIC handshake is one round trip plus a
        // retransmit or two: `QUIC_HANDSHAKE` covers ~600 ms RTT paths and
        // keeps a UDP-hostile network's one-time cost small (the origin is
        // then marked broken, see `altsvc`); never more than a quarter of
        // the connect deadline, leaving the rest to the TCP fallback.
        let connect = super::Deadlines::from(options.timeouts).connect;
        let budget = (connect / 4).min(QUIC_HANDSHAKE);
        let ms = u32::try_from(budget.as_millis()).unwrap_or(u32::MAX);
        ffi::tune(h, wh::WINHTTP_OPTION_HTTP3_HANDSHAKE_TIMEOUT, ms.max(1));
    }
    let session = Session {
        handle,
        h3,
        #[cfg(feature = "winsock-transport")]
        proxies: matches!(options.proxy, ProxyOptions::System).then(proxy::ProxyCache::default),
    };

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
    // callback boundary.
    ffi::tune(h, wh::WINHTTP_OPTION_ASSURED_NON_BLOCKING_CALLBACKS, 1u32);
    Ok(session)
}

/// `SocketPriorityHintVeryLow` (ws2def.h), the value WinHTTP passes to `SIO_PRIORITY_HINT`.
const SOCKET_PRIORITY_HINT_VERY_LOW: u32 = 0;

/// Session `ENABLE_HTTP_PROTOCOL` for `pref`; `true` when the build has
/// HTTP/3 (it rejects a mask naming it otherwise). The session mask keeps
/// HTTP/2 only: HTTP/3 is per request (`Prepared::h3`), so a penalized
/// origin stays on TCP under `Http3` too.
fn enable_protocols(h: Hinternet, pref: HttpVersionPref) -> bool {
    use wh::{WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL as ENABLE, WINHTTP_PROTOCOL_FLAG_HTTP2 as H2};
    if pref == HttpVersionPref::Http1 {
        return false;
    }
    let h3 = ffi::set_option(h, ENABLE, &(H2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3)).is_ok();
    ffi::tune(h, ENABLE, H2);
    h3
}

/// Security flags for `accept_invalid_certs`.
const INSECURE_FLAGS: u32 = wh::SECURITY_FLAG_IGNORE_UNKNOWN_CA
    | wh::SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
    | wh::SECURITY_FLAG_IGNORE_CERT_CN_INVALID
    | wh::SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;

/// An opened, fully configured request (callback and context not yet set).
struct Opened {
    /// Connect handle — must outlive `request`.
    connect: Handle,
    request: Handle,
    /// Origin of the request when credential headers must be stripped on a
    /// cross-origin redirect.
    strip_origin: Option<Origin>,
}

impl Opened {
    /// Status callback flags: `base`, plus `REDIRECT` when credentials may
    /// need stripping.
    #[cfg(not(feature = "winsock-transport"))]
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
    configure(request.raw(), session, req, options)?;
    let credentials = CREDENTIAL_HEADERS
        .iter()
        .any(|n| req.headers.contains_key(n));
    Ok(Opened {
        connect,
        request,
        strip_origin: (credentials && req.redirects.follows()).then_some(origin),
    })
}

/// Per-request policy mapping (before the callback / context exist).
fn configure(
    h: Hinternet,
    session: &Session,
    req: &Prepared,
    options: &ClientOptions,
) -> Result<(), NetError> {
    use wh::WINHTTP_OPTION_REDIRECT_POLICY as REDIRECT_POLICY;
    if req.h3 && session.h3 {
        let h3 = wh::WINHTTP_PROTOCOL_FLAG_HTTP2 | wh::WINHTTP_PROTOCOL_FLAG_HTTP3;
        ffi::require(h, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, h3)?;
    }
    if req.decompress {
        let all = wh::WINHTTP_DECOMPRESSION_FLAG_GZIP | wh::WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
        ffi::require(h, wh::WINHTTP_OPTION_DECOMPRESSION, all)?;
    }
    if req.redirects.follows() {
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
    if options.accepts_invalid_certs() {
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
    use super::{NetworkAccess, cost, ffi::ConnectivityHint};

    fn denied(access: NetworkAccess, hint: ConnectivityHint) -> Option<&'static str> {
        access.deny(cost(hint))
    }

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
