//! Windows uses one lazy async `WinHTTP` session per client. With
//! `winsock-transport`, the native stack handles HTTP/1.1, HTTP/2, HTTP/3
//! (its own QUIC) and WebSocket, and uses `WinHTTP` only for system proxy
//! resolution.
//!
//! `WinHTTP` rewrites redirect methods like browsers and forwards credentials
//! across origins. The `REDIRECT` callback strips those credentials. See
//! `platform/mod.rs` for the backend policy mapping.

#[cfg(not(feature = "winsock-transport"))]
mod dial;
mod ffi;
#[cfg(feature = "winsock-transport")]
mod native;
#[cfg(feature = "winsock-transport")]
mod proxy;
#[cfg(not(feature = "winsock-transport"))]
mod transfer;
#[cfg(feature = "winsock-transport")]
mod vecmap;
#[cfg(not(feature = "winsock-transport"))]
mod ws;

use std::ptr;
use std::sync::{Arc, OnceLock};

use http::Uri;
use windows_sys::Win32::Networking::WinHttp as wh;

use self::ffi::Handle;
#[cfg(not(feature = "winsock-transport"))]
use self::ffi::Hinternet;
use super::Prepared;
use crate::error::NetError;
#[cfg(not(feature = "winsock-transport"))]
use crate::options::HttpVersionPref;
use crate::options::{ClientOptions, NetworkAccess};
use crate::policy;
#[cfg(not(feature = "winsock-transport"))]
use crate::policy::ProxyOptions;
use crate::reactor::ChunkSender;
use crate::windows::Autologon;

#[cfg(feature = "winsock-transport")]
pub(crate) use self::native::NativeWebSocket as PlatformWebSocket;
/// A WebSocket on `WinHTTP`, or on the native transport.
#[cfg(not(feature = "winsock-transport"))]
pub(crate) use self::ws::PlatformWebSocket;

/// How long one QUIC handshake may take before a request falls back to TCP
/// (WinHTTP's QUIC, or the Winsock build's own): a quarter of the connect
/// deadline, at most 2 s. A handshake is one round trip plus a retransmit or
/// two, so 2 s covers ~600 ms RTT paths and keeps a UDP-hostile network's
/// cost small, leaving the rest of the deadline to the TCP fallback.
/// `WinHTTP` keeps no memory of a failed one: every request that allows
/// HTTP/3 dials QUIC first and waits this long (measured 2.04 s per request
/// against a host without UDP 443, 4.09 s once, also with an HTTP/2
/// connection to it pooled). The broken-alternative penalty in `altsvc` is
/// what bounds that to once per penalty.
pub(super) fn quic_handshake_budget(connect: std::time::Duration) -> std::time::Duration {
    (connect / 4).min(std::time::Duration::from_secs(2))
}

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
    #[cfg(not(feature = "winsock-transport"))]
    h3: bool,
    /// One QUIC dial per origin at a time.
    #[cfg(not(feature = "winsock-transport"))]
    dials: dial::Dials,
    /// System-proxy answers for the native stack, the only thing it opens
    /// a session for (`ProxyOptions::System`).
    #[cfg(feature = "winsock-transport")]
    proxies: proxy::ProxyCache,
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
    /// `WinHttpOpen` deferred until the first `start` / `connect_ws`. A
    /// failure is not kept: the next request tries again.
    session: OnceLock<Arc<Session>>,
    /// Its proxy configuration, validated when the client is created.
    access: Access,
    options: Arc<ClientOptions>,
}

/// `WinHttpOpen`'s access type, named proxy list and bypass list.
#[derive(Debug)]
struct Access {
    kind: u32,
    proxy: Option<Vec<u16>>,
    bypass: Option<Vec<u16>>,
}

impl PlatformClient {
    /// Cheap: the OS session opens on first use; options that cannot work
    /// fail here.
    pub(crate) fn new(options: Arc<ClientOptions>) -> Result<Self, NetError> {
        let winhttp = WinHttp {
            session: OnceLock::new(),
            access: access(&options)?,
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

    #[cfg(all(test, not(feature = "winsock-transport")))]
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
        if let Some(session) = self.session.get() {
            return Ok(session);
        }
        let session = Arc::new(open_session(&self.options, &self.access)?);
        // A racing first request's session, if it won, is the one kept.
        Ok(self.session.get_or_init(|| session))
    }

    /// Hand the request to `WinHTTP`; head and body arrive through `body`.
    #[cfg(not(feature = "winsock-transport"))]
    fn start(&self, req: Prepared, body: ChunkSender) -> Result<(), NetError> {
        transfer::start(self.session()?, &self.options, req, body)
    }

    #[cfg(not(feature = "winsock-transport"))]
    async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError> {
        ws::connect(self.session()?, &self.options, req).await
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

/// The session's proxy configuration for `options`.
#[cfg(feature = "winsock-transport")]
#[expect(clippy::unnecessary_wraps, reason = "one signature for both stacks")]
fn access(_: &ClientOptions) -> Result<Access, NetError> {
    // The native stack routes custom and no-proxy itself and opens a
    // session only to resolve the system proxy.
    Ok(Access {
        kind: wh::WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        proxy: None,
        bypass: None,
    })
}

/// The session's proxy configuration for `options`.
#[cfg(not(feature = "winsock-transport"))]
fn access(options: &ClientOptions) -> Result<Access, NetError> {
    let ProxyOptions::Custom(c) = &options.proxy else {
        let kind = if matches!(options.proxy, ProxyOptions::None) {
            wh::WINHTTP_ACCESS_TYPE_NO_PROXY
        } else {
            wh::WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        };
        return Ok(Access {
            kind,
            proxy: None,
            bypass: None,
        });
    };
    // WinHTTP speaks plaintext HTTP to a named proxy.
    super::require_plaintext_proxy(&options.proxy, "https:// proxies on WinHTTP")?;
    let list = proxy_list(c)
        .ok_or_else(|| NetError::Invalid("custom proxy needs http or https".into()))?;
    Ok(Access {
        kind: wh::WINHTTP_ACCESS_TYPE_NAMED_PROXY,
        proxy: Some(ffi::wide(&list)),
        bypass: (!c.bypass.is_empty()).then(|| ffi::wide(&c.bypass.join(";"))),
    })
}

/// `WinHTTP`'s named-proxy list routing as [`policy::CustomProxy::for_target`]
/// does: a bare entry serves both schemes, so an `https`-only proxy is
/// named for `https` (plain `http` goes direct, as on every other OS),
/// and an `http`-only one serves `https` too.
#[cfg(not(feature = "winsock-transport"))]
fn proxy_list(c: &policy::CustomProxy) -> Option<String> {
    Some(match (&c.http, &c.https) {
        (Some(h), Some(s)) if h != s => format!("http={h};https={s}"),
        (Some(p), _) => p.to_string(),
        (None, Some(s)) => format!("https={s}"),
        (None, None) => return None,
    })
}

fn open_session(options: &ClientOptions, access: &Access) -> Result<Session, NetError> {
    let ptr_of = |w: &Option<Vec<u16>>| w.as_ref().map_or(ptr::null(), Vec::as_ptr);
    // No agent string: every request carries the core's `User-Agent` header.
    // SAFETY: NUL-terminated strings (or null) that outlive the call.
    let raw = unsafe {
        wh::WinHttpOpen(
            ptr::null(),
            access.kind,
            ptr_of(&access.proxy),
            ptr_of(&access.bypass),
            wh::WINHTTP_FLAG_ASYNC,
        )
    };
    let handle = Handle::new(raw, "WinHttpOpen")?;
    let h = handle.raw();
    // The native stack only resolves proxies through this session.
    #[cfg(not(feature = "winsock-transport"))]
    let h3 = enable_protocols(h, options.http_version);
    #[cfg(not(feature = "winsock-transport"))]
    if h3 {
        // Session-only option.
        let budget =
            quic_handshake_budget(options.timeouts.connect.unwrap_or(super::DEFAULT_CONNECT));
        let ms = u32::try_from(budget.as_millis()).unwrap_or(u32::MAX);
        ffi::tune(h, wh::WINHTTP_OPTION_HTTP3_HANDSHAKE_TIMEOUT, ms.max(1));
    }
    let session = Session {
        handle,
        #[cfg(not(feature = "winsock-transport"))]
        h3,
        #[cfg(not(feature = "winsock-transport"))]
        dials: dial::Dials::default(),
        #[cfg(feature = "winsock-transport")]
        proxies: proxy::ProxyCache::default(),
    };

    let autologon = match options.autologon {
        Autologon::Never => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
        Autologon::Always => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_LOW,
        _ => wh::WINHTTP_AUTOLOGON_SECURITY_LEVEL_MEDIUM,
    };
    // Also governs credentials for a PAC download, so the native stack keeps it.
    ffi::tune(h, wh::WINHTTP_OPTION_AUTOLOGON_POLICY, autologon);
    #[cfg(not(feature = "winsock-transport"))]
    tune_transfers(h, options);
    // Our callbacks only flip atomics, take uncontended locks, issue async
    // WinHTTP calls (a resolved proxy route starts its waiting requests) and
    // wake wakers: let WinHTTP run them inline on its I/O threads. That is
    // an assumption about the caller's executor, not something this crate
    // enforces: its wakers must not block — true for `rt` (a
    // `SubmitThreadpoolWork`) and the common executors.
    ffi::tune(h, wh::WINHTTP_OPTION_ASSURED_NON_BLOCKING_CALLBACKS, 1u32);
    Ok(session)
}

/// Session options for WinHTTP's own connections (not the native stack's). They
/// go on before the session's first `WinHttpConnect`: several fail after it
/// (measured: `DISABLE_GLOBAL_POOLING`, `USE_SESSION_SCH_CRED`, `USE_LOOKASIDE`).
#[cfg(not(feature = "winsock-transport"))]
fn tune_transfers(h: ffi::Hinternet, options: &ClientOptions) {
    if let Some(n) = options.max_connections_per_host {
        let n = u32::try_from(n.get()).unwrap_or(u32::MAX);
        ffi::tune(h, wh::WINHTTP_OPTION_MAX_CONNS_PER_SERVER, n);
        ffi::tune(h, wh::WINHTTP_OPTION_MAX_CONNS_PER_1_0_SERVER, n);
    }
    // Latency knobs; each is ignored (ERROR_WINHTTP_INVALID_OPTION) on builds
    // that predate it. BOOL-typed options take a 4-byte TRUE. No TCP Fast
    // Open: it saves a round trip only to servers that support it, and cost
    // new TLS connections 37% of their rate (210 vs 334/s), 33% more CPU
    // and a 25 ms p99 (vs 5 ms) in our measurements.
    ffi::tune(h, wh::WINHTTP_OPTION_IPV6_FAST_FALLBACK, 1u32);
    ffi::tune(h, wh::WINHTTP_OPTION_TLS_FALSE_START, 1u32);
    // Unverified TLS (test builds) skips the server chain build too, as the
    // Winsock stack's `Verify::Skip` does. The first build in a process loads
    // the chain engine: measured, a process's first request (h1 / h2) 23 ->
    // 12 ms and 55M -> 27M cycles, its first h3 connect 17.4 -> 6.6 ms.
    if options.accepts_invalid_certs() {
        ffi::tune(h, wh::WINHTTP_OPTION_DISABLE_CERT_CHAIN_BUILDING, 1u32);
    }
    // Deferrable traffic yields to everything else on the link (the socket
    // `VeryLow` priority hint, i.e. LEDBAT-style background transport).
    if options.network_qos == qos::Qos::Background {
        ffi::tune(
            h,
            wh::WINHTTP_OPTION_TCP_PRIORITY_HINT,
            SOCKET_PRIORITY_HINT_VERY_LOW,
        );
    }
}

/// `SocketPriorityHintVeryLow` (ws2def.h), the value WinHTTP passes to `SIO_PRIORITY_HINT`.
#[cfg(not(feature = "winsock-transport"))]
const SOCKET_PRIORITY_HINT_VERY_LOW: u32 = 0;

/// Session `ENABLE_HTTP_PROTOCOL` for `pref`; `true` when the build has
/// HTTP/3 (it rejects a mask naming it otherwise). The session mask keeps
/// HTTP/2 only: HTTP/3 is per request (`Prepared::h3`), so a penalized
/// origin stays on TCP under `Http3` too.
#[cfg(not(feature = "winsock-transport"))]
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
#[cfg(not(feature = "winsock-transport"))]
const INSECURE_FLAGS: u32 = wh::SECURITY_FLAG_IGNORE_UNKNOWN_CA
    | wh::SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
    | wh::SECURITY_FLAG_IGNORE_CERT_CN_INVALID
    | wh::SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;

/// An opened, fully configured request (callback and context not yet set).
#[cfg(not(feature = "winsock-transport"))]
struct Opened {
    /// Declared first, so dropped first: a child handle closes before its
    /// parent.
    request: Handle,
    /// Connect handle: must outlive `request`.
    connect: Handle,
    /// The credentials a redirect off the origin removes (`None`: none).
    strip: Option<Strip>,
}

#[cfg(not(feature = "winsock-transport"))]
impl Opened {
    /// Status callback flags: `base`, plus `REDIRECT` when credentials may
    /// need stripping.
    fn callback_flags(&self, base: u32) -> u32 {
        if self.strip.is_some() {
            base | wh::WINHTTP_CALLBACK_FLAG_REDIRECT
        } else {
            base
        }
    }
}

/// Open + configure a request on a fresh connect handle (`WinHttpConnect`
/// does no I/O; `WinHTTP` pools and reuses connections per session, so
/// back-to-back requests to one origin skip TCP + TLS).
#[cfg(not(feature = "winsock-transport"))]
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
    Ok(Opened {
        connect,
        request,
        strip: Strip::of(req, origin),
    })
}

/// Per-request policy mapping (before the callback / context exist).
#[cfg(not(feature = "winsock-transport"))]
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

/// [`policy::Origin`] owned, with the host lowercased: a map key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Origin {
    secure: bool,
    host: String,
    port: u16,
}

impl Origin {
    fn of(uri: &Uri) -> Option<Self> {
        let policy::Origin { secure, host, port } = policy::Origin::of(uri)?;
        Some(Self {
            secure,
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    /// [`Self::of`] the request URL, or [`NetError::Invalid`].
    fn require(req: &Prepared) -> Result<Self, NetError> {
        Self::of(&req.uri).ok_or_else(|| NetError::Invalid(format!("URL has no host: {}", req.url)))
    }
}

/// The credential headers of a request `WinHTTP` follows redirects for
/// (it carries every caller header across hops), and the origin they
/// belong to.
#[cfg(not(feature = "winsock-transport"))]
#[derive(Debug)]
struct Strip {
    origin: Origin,
    /// Bit `i`: [`policy::CREDENTIAL_HEADERS`]`[i]` is present.
    listed: u8,
    /// Other names with a value marked sensitive (rare: no allocation
    /// otherwise).
    marked: Vec<http::HeaderName>,
}

#[cfg(not(feature = "winsock-transport"))]
impl Strip {
    fn of(req: &Prepared, origin: Origin) -> Option<Self> {
        if !req.redirects.follows() {
            return None;
        }
        let listed = (policy::CREDENTIAL_HEADERS.iter().enumerate())
            .filter(|(_, n)| req.headers.contains_key(*n))
            .fold(0u8, |bits, (i, _)| bits | 1 << i);
        let mut marked = Vec::new();
        for (name, value) in &req.headers {
            if value.is_sensitive()
                && !policy::CREDENTIAL_HEADERS.contains(name)
                && !marked.contains(name)
            {
                marked.push(name.clone());
            }
        }
        (listed != 0 || !marked.is_empty()).then_some(Self {
            origin,
            listed,
            marked,
        })
    }

    /// `REDIRECT` callback: remove the credentials when the next hop
    /// (`next`, unparsable = foreign) leaves the origin. Once stripped they
    /// stay stripped, as in fetch.
    ///
    /// # Errors
    /// A header could not be removed: the redirect must not proceed.
    fn on_redirect(&self, gate: &ffi::Gate, next: Option<&Uri>) -> Result<(), NetError> {
        let this = policy::Origin {
            secure: self.origin.secure,
            host: &self.origin.host,
            port: self.origin.port,
        };
        if next.and_then(policy::Origin::of) == Some(this) {
            return Ok(());
        }
        let listed = (policy::CREDENTIAL_HEADERS.iter().enumerate())
            .filter(|(i, _)| self.listed & 1 << i != 0)
            .map(|(_, n)| n);
        let names = listed.chain(&self.marked);
        // A closed request sends nothing more.
        gate.call(|h| ffi::remove_headers(h, names))
            .unwrap_or(Ok(()))
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PlatformClient>();
    assert_send_sync::<PlatformWebSocket>();
};

/// Live transfers / `WebSocket`s of either stack (`WinHTTP` contexts, native
/// exchanges and sockets): proves they are reclaimed.
#[cfg(test)]
static LIVE_TRANSFERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static LIVE_WS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// One count of a `LIVE_*` counter, held for a native exchange's or
/// socket's life (the WinHTTP contexts count in their own `Drop`).
#[cfg(all(test, feature = "winsock-transport"))]
#[derive(Debug)]
struct Live(&'static std::sync::atomic::AtomicUsize);

#[cfg(all(test, feature = "winsock-transport"))]
impl Live {
    fn new(counter: &'static std::sync::atomic::AtomicUsize) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(counter)
    }
}

#[cfg(all(test, feature = "winsock-transport"))]
impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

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

#[cfg(all(test, not(feature = "winsock-transport")))]
mod proxy_tests {
    use super::proxy_list;
    use crate::policy::CustomProxy;

    /// The named-proxy list routes each scheme as `CustomProxy::for_target`
    /// does on every other backend.
    #[test]
    fn named_proxy_list_matches_for_target() {
        let p = |http: Option<&str>, https: Option<&str>| {
            proxy_list(&CustomProxy {
                http: http.map(|h| h.parse().unwrap()),
                https: https.map(|h| h.parse().unwrap()),
                bypass: Vec::new(),
            })
        };
        assert_eq!(
            p(Some("h:1"), Some("s:2")).as_deref(),
            Some("http=h:1;https=s:2")
        );
        assert_eq!(p(Some("h:1"), Some("h:1")).as_deref(), Some("h:1"));
        assert_eq!(
            p(Some("h:1"), None).as_deref(),
            Some("h:1"),
            "https falls back to http"
        );
        assert_eq!(
            p(None, Some("s:2")).as_deref(),
            Some("https=s:2"),
            "http goes direct"
        );
        assert_eq!(p(None, None), None);
    }
}
