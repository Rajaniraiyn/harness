//! OS backends — cfg-selected concrete types (no `dyn` transport).
//!
//! | Target | Primitive |
//! |--------|-----------|
//! | Apple | `NSURLSession` + serial delegate `NSOperationQueue` |
//! | Windows | WinHTTP (async callbacks) |
//! | Linux | `libcurl.so` via `dlopen` (one multi handle + reactor thread) |
//! | Android | JNI → `HttpEngine` `UrlRequest` (DEX shim) / `HttpURLConnection` |
//!
//! # Backend contract
//!
//! Each backend exports exactly this surface; `Client` does everything
//! shared once (URL resolution + validation, default headers incl.
//! `User-Agent`, effective policies, Alt-Svc, total deadline, awaiting the
//! head, building the `Response`, stripping decoded `Content-Encoding`):
//!
//! ```ignore
//! pub(crate) const ALWAYS_DECODES: bool;            // stack decodes even when the caller set Accept-Encoding
//! impl PlatformClient {
//!     pub(crate) fn new(options: Arc<ClientOptions>) -> Result<Self, NetError>;   // cheap; lazy OS session
//!     pub(crate) fn start(&self, req: Prepared, body: ChunkSender) -> Result<(), NetError>;
//!     pub(crate) async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError>;
//! }
//! impl PlatformWebSocket {     // Send + Sync; Drop closes / cancels the socket
//!     pub(crate) async fn send(&self, msg: WsMessage) -> Result<(), NetError>;  // never Close (core routes it)
//!     pub(crate) async fn recv(&self) -> Result<WsMessage, NetError>;
//!     pub(crate) async fn close(&self, code: u16, reason: &str) -> Result<(), NetError>; // validated
//! }
//! ```
//!
//! `start` hands the transfer to the OS and returns; the backend then calls
//! [`ChunkSender::respond`] with the final head, pushes body bytes, and
//! ends with `close` / `fail` (see `reactor.rs` for flow control and
//! cancellation). An `Err` from `start` means nothing was started.
//!
//! A backend reports what only it knows with `ChunkSender::respond_with`
//! and a `HeadInfo`: the effective URL when the stack followed redirects
//! (Alt-Svc is learned against it; required where `altsvc::LEARNS`), and
//! whether it decoded the body (`decoded`: `Some(false)` when its headers
//! already describe the delivered bytes, as `WinHTTP`'s do). The core then strips
//! `Content-Encoding` / `Content-Length` only for a decoded body and fails
//! a clean close that missed a remaining `Content-Length`, on every backend.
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
//! Redirects: curl < 8.13 keeps a custom method on 303 (no `GET` rewrite).
//! | `redirects` | delegate + [`crate::policy::redirect`] | `MAX_HTTP_AUTOMATIC_REDIRECTS` + policy | `MAXREDIRS` + `POSTREDIR`, auth stripped by curl | `onRedirectReceived` + `redirect` |
//! | `decompress` | always on (`decoded: Some(true)`) | `DECOMPRESSION` flags | `ACCEPT_ENCODING ""` (`decoded` = a coding this curl build handles) | `HttpEngine` always decodes (`Some(true)`); `HttpURLConnection` strips its own headers (`Some(false)`) |
//! | `h3` | `assumesHTTP3Capable`; else native discovery | `HTTP3` flag | `HTTP_VERSION_3` (h3 raced with TCP) | — (`Http3` = QUIC on, native discovery) |
//! | failed `h3` (penalty in `altsvc`) | `CFNetwork`'s own | any other version: QUIC is dialed per request | another version on a new connection (`HeadInfo::connection`) | `HttpEngine`'s own |
//! | default-network change ([`crate::network`]: ends penalties, retires Winsock pooled connections) | — | `NotifyUnicastIpAddressChange` add / delete or a resume from sleep, registered by the first penalty or Winsock connection | a new connection's local address differs | — |
//! | proxy | dictionary (`https://` proxy → `Unsupported`) | named proxy + bypass (`https://` proxy → `Unsupported`) | `PROXY` / `NOPROXY` (`https://` → `CURLPROXY_HTTPS` where curl has `HTTPS_PROXY`, else `Unsupported`) | `java.net.Proxy` on the fallback (`None` / `Custom` skip `HttpEngine`; `https://` → `Unsupported`) |
//! | `allows_expensive` / `allows_constrained` | session config | connectivity hint at start | — (no signal) | `ConnectivityManager` at start |
//! | version | task metrics `networkProtocolName` after the body (`set_version`) | head | `CURLINFO_HTTP_VERSION` | `getNegotiatedProtocol` (`HttpEngine`) / status line (fallback) |
//! | `network_qos` (`Default`: no hint, the caller's class) | `networkServiceType`, queue QoS | Background: `TCP_PRIORITY_HINT` / Winsock `SIO_SET_PRIORITY_HINT` (LEDBAT); CPU is `rt`'s | reactor thread QoS | `setPriority`, worker QoS |
//!
//! `unsafe` stays inside FFI. The public crate API is safe.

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
    pub timeouts: Deadlines,
    pub use_cookies: bool,
    /// Ask for compressed content and decode it (caller set no `Accept-Encoding`).
    pub decompress: bool,
    /// Attempt HTTP/3 for this origin (`Http3`, or core-learned Alt-Svc on
    /// Windows / Linux). `HttpEngine` has no per-request switch.
    #[cfg(not(target_os = "android"))]
    pub h3: bool,
}

/// [`Timeouts`] with the connect default applied once, in the core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Deadlines {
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

impl From<Timeouts> for Deadlines {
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

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::{ALWAYS_DECODES, PlatformClient, PlatformWebSocket};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{ALWAYS_DECODES, PlatformClient, PlatformWebSocket, watch_network};

#[cfg(all(target_os = "linux", not(target_os = "android")))]
mod linux;
#[cfg(all(target_os = "linux", not(target_os = "android")))]
pub(crate) use linux::{ALWAYS_DECODES, PlatformClient, PlatformWebSocket};

#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(target_os = "android")]
pub(crate) use android::{ALWAYS_DECODES, PlatformClient, PlatformWebSocket};

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android",
)))]
compile_error!("net: unsupported target");
