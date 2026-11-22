//! OS backends — cfg-selected concrete types (no `dyn` transport).
//!
//! | Target | Primitive |
//! |--------|-----------|
//! | Apple | `NSURLSession` + serial delegate `NSOperationQueue` |
//! | Windows | WinHTTP (async callbacks); `winsock-transport`: own HTTP/1.1, HTTP/2 and WebSocket over Winsock + `SChannel`, HTTP/3 over own QUIC (`windows/native`) |
//! | Linux | `libcurl.so` via `dlopen` (one multi handle + reactor thread) |
//! | Android | JNI → `HttpEngine` `UrlRequest` (DEX shim) / `HttpURLConnection` |
//!
//! # Backend contract
//!
//! `Client` prepares the request, enforces the total deadline and builds the
//! response. A `PlatformWebSocket` is `Send + Sync` and
//! closes on drop. The core routes close frames through `close` and validates
//! the code and reason.
//!
//! `start` hands off the transfer and returns. The backend delivers the
//! final head, pushes body bytes and ends with `close` or `fail`. An `Err`
//! from `start` means nothing was started. See `reactor.rs` for flow control
//! and cancellation.
//!
//! Use [`ChunkSender::respond_with`] to report the effective URL after native
//! redirects where `altsvc::LEARNS` and whether the body was decoded. Set
//! `decoded` to `false` if the OS already normalized the headers, as
//! WinHTTP does. The core strips encoding and length headers for decoded
//! bodies and checks any remaining `Content-Length` on clean close.
//!
//! # Policy mapping (one definition in `policy.rs`, native mechanism here)
//!
//! | Policy | Apple | WinHTTP | curl | Android |
//! |---|---|---|---|---|
//! | `timeouts.total` | core `rt` timer on the exchange (fires unpolled, cancels) | core | core | core |
//! | `timeouts.connect` | — (no connect-phase knob) | `rt` timer until the request head is written (resolve, proxy, TCP, TLS, a free connection; `WinHTTP` can leave a request on a closing kept-alive connection unreported) | `CONNECTTIMEOUT_MS` | `setConnectTimeout` (fallback only) |
//! | `timeouts.idle` | `timeoutInterval` | `rt` timer per receive wait (`WinHTTP`'s own timeouts tick at 4 s), also the send timeout for the handshake | `LOW_SPEED_*` (< 1 B/s for the period) | `setReadTimeout` (fallback only) |
//!
//! Timeouts: `total` is the portable guarantee (identical everywhere, from
//! `send` until the body ends). `connect` and `idle` are native
//! approximations of "handshake" and "no progress" (`connect: None` =
//! [`DEFAULT_CONNECT`], 60 s, resolved once by the core; Apple has no
//! connect phase to bound; `idle: None` = no limit everywhere). WinHTTP also counts the TLS handshake (within `connect`), the whole
//! upload and the whole response head (not just the gap between its bytes) against `idle`,
//! and reports a send timeout on an established connection as `Idle`, not
//! `Connect`; curl measures `idle` as a speed below 1 byte/s over the period.
//!
//! Redirects: every backend applies `policy::redirect` (method rewrite,
//! hop limit, credentials kept on their origin); curl and Winsock follow
//! in the core, one request per hop.
//!
//! | Policy | Apple | WinHTTP | curl | Android |
//! |---|---|---|---|---|
//! | `redirects` | delegate + `policy::redirect` | `MAX_HTTP_AUTOMATIC_REDIRECTS` + policy | core: `policy::next_hop`, a new easy per hop (proxy route decided per hop) | `onRedirectReceived` + `redirect` |
//! | `decompress` | always on (`decoded: true`) | `DECOMPRESSION` flags | `ACCEPT_ENCODING ""` (`decoded` = a coding this curl build handles) | `HttpEngine` always decodes (`true`); `HttpURLConnection` strips its own headers (`false`) |
//! | `h3` | `assumesHTTP3Capable`; else native discovery | `HTTP3` flag (Winsock: own QUIC connection per origin) | `HTTP_VERSION_3` (h3 raced with TCP; curl ≥ 7.88, `https` only) | — (`Http3` = QUIC on, native discovery) |
//! | failed `h3` (penalty in `altsvc`) | `CFNetwork`'s own | any other version: QUIC is dialed per request | another version on a new connection (`HeadInfo::connection`) | `HttpEngine`'s own |
//! | default-network change ([`crate::network`]: ends penalties, retires Winsock pooled connections) | — | `NotifyUnicastIpAddressChange` add / delete or a resume from sleep, registered by the first penalty or Winsock connection | a new connection's local address differs | — |
//! | proxy | dictionary (`https://` proxy → `Unsupported`) | named proxy + bypass (`https://` proxy → `Unsupported`) | `PROXY` / `NOPROXY` (`https://` → `CURLPROXY_HTTPS` where curl has `HTTPS_PROXY`, else `Unsupported`) | `java.net.Proxy` on the fallback (`None` / `Custom` skip `HttpEngine`; `https://` → `Unsupported`) |
//! | `allows_expensive` / `constrained_networks` | session config | connectivity hint at start | — (no signal) | `ConnectivityManager` at start |
//! | version | task metrics `networkProtocolName` after the body (`set_version`) | head | `CURLINFO_HTTP_VERSION` | `getNegotiatedProtocol` (`HttpEngine`) / status line (fallback) |
//! | `network_qos` (`Default`: no hint, the caller's class) | `networkServiceType`, queue QoS | Background: `TCP_PRIORITY_HINT` / Winsock `SIO_SET_PRIORITY_HINT` (LEDBAT); CPU is `rt`'s | reactor thread QoS | `setPriority`, worker QoS |

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Method, Uri};

use crate::policy::{Redirects, Timeouts};
#[cfg(doc)]
use crate::reactor::ChunkSender;

/// A request after core preparation; all policies are effective values.
#[derive(Debug, Clone)]
pub(crate) struct Prepared {
    pub method: Method,
    /// Absolute URL (`http(s)` for `start`, `ws(s)` for `connect_ws`), no fragment.
    pub url: String,
    /// `url`, parsed.
    pub uri: Uri,
    /// Request headers merged with client defaults (`User-Agent` included).
    pub headers: HeaderMap,
    /// Non-empty body for methods that carry one.
    pub body: Option<Bytes>,
    pub redirects: Redirects,
    pub timeouts: EffectiveTimeouts,
    #[cfg_attr(
        all(windows, feature = "winsock-transport", not(test)),
        expect(dead_code, reason = "the Winsock stack keeps no cookie store")
    )]
    pub use_cookies: bool,
    /// Ask for compressed content and decode it (caller set no `Accept-Encoding`).
    /// Apple and Android decide per client: `CFNetwork` and `HttpEngine`
    /// always decode, `HttpURLConnection` follows [`crate::ClientOptions::decompress`].
    #[cfg(not(any(target_vendor = "apple", target_os = "android")))]
    pub decompress: bool,
    /// Attempt HTTP/3 for this origin (`Http3`, or core-learned Alt-Svc on
    /// Windows / Linux). `HttpEngine` has no per-request switch.
    #[cfg(not(target_os = "android"))]
    pub h3: bool,
}

/// [`Timeouts`] with the connect default applied once, in the core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EffectiveTimeouts {
    /// Core-enforced; `None` = no limit.
    pub total: Option<Duration>,
    /// [`Timeouts::connect`], or [`DEFAULT_CONNECT`] (unused on Apple: no
    /// connect-phase timeout there).
    pub connect: Duration,
    /// `None` = no limit.
    pub idle: Option<Duration>,
}

/// Connect budget when none is given (`WinHTTP`'s own default), so a dead
/// route fails alike on every backend that has a connect phase.
pub(crate) const DEFAULT_CONNECT: Duration = Duration::from_secs(60);

impl From<Timeouts> for EffectiveTimeouts {
    fn from(t: Timeouts) -> Self {
        Self {
            total: t.total,
            connect: t.connect.unwrap_or(DEFAULT_CONNECT),
            idle: t.idle,
        }
    }
}

/// HTTP version of a negotiated ALPN protocol id (`h3-29`-style drafts and
/// Cronet's `quic/…` names count as HTTP/3).
#[cfg(any(target_vendor = "apple", target_os = "android"))]
pub(crate) fn alpn_version(id: &str) -> Option<http::Version> {
    match id {
        "http/1.0" => Some(http::Version::HTTP_10),
        "http/1.1" => Some(http::Version::HTTP_11),
        "h2" => Some(http::Version::HTTP_2),
        p if p.starts_with("h3") || p.starts_with("quic") => Some(http::Version::HTTP_3),
        _ => None,
    }
}

/// Clamp a duration to whole milliseconds in `1..=max` (curl / JNI take ms;
/// `NSURLSession` takes seconds, WinHTTP clamps itself).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn millis(d: Duration, max: u64) -> u64 {
    u64::try_from(d.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(1, max)
}

#[cfg(not(any(target_os = "linux", feature = "winsock-transport")))]
fn require_plaintext_proxy(
    proxy: &crate::ProxyOptions,
    reason: &'static str,
) -> Result<(), crate::NetError> {
    if let crate::ProxyOptions::Custom(c) = proxy
        && c.http
            .iter()
            .chain(&c.https)
            .any(|p| p.scheme() == crate::ProxyScheme::Https)
    {
        return Err(crate::NetError::Unsupported(reason));
    }
    Ok(())
}

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::{PlatformClient, PlatformWebSocket};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{PlatformClient, PlatformWebSocket, watch_network};

#[cfg(any(target_os = "linux", test))]
mod curl_gate;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{PlatformClient, PlatformWebSocket};

#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(target_os = "android")]
pub(crate) use android::{PlatformClient, PlatformWebSocket};

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android",
)))]
compile_error!("net: unsupported target");
